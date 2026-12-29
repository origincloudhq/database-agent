//! The checks of a restore test, on the recovered data where it was fetched.
//! The restored data is judged by itself and by what the agent recorded.
//!
//! Nothing of the customer's runs: no event trigger, subscription or
//! autovacuum, and no setting stored for a role or a database. No text of the
//! engine's and no name of an object leaves this module.

use super::client::{AGENT_DATABASE, Client, Readiness, quote_ident};
use super::recovery::stop_restored;
use super::{PostgresEngine, mark};
use crate::backup::Reason;
use crate::engine::{Call, Deadline, Expected};
use crate::log;
use crate::proc;
use crate::time;
use crate::walg::Failure;
use std::process::Child;
use std::thread;
use std::time::{Duration, Instant};

/// The settings of every engine of a test, also of its recovery.
const QUIET: &[(&str, &str)] = &[
    ("shared_preload_libraries", ""),
    ("event_triggers", "off"),
    // No worker, so no subscription connects anywhere.
    ("max_logical_replication_workers", "0"),
    ("autovacuum", "off"),
    // The engine vacuums for these also when autovacuum is off.
    ("autovacuum_freeze_max_age", "2000000000"),
    ("autovacuum_multixact_freeze_max_age", "2000000000"),
];

/// Over whatever is stored for the role: what would run something of the
/// data's, hide damage, or read a table by other than all of its pages.
const SESSION: &str = "-c event_triggers=off -c ignore_checksum_failure=off \
     -c zero_damaged_pages=off -c ignore_system_indexes=off -c session_replication_role=origin \
     -c session_preload_libraries= -c local_preload_libraries= -c temp_tablespaces= \
     -c enable_indexscan=off -c enable_indexonlyscan=off -c enable_bitmapscan=off \
     -c max_parallel_workers_per_gather=0 -c jit=off";

/// The table of the write check, in the agent's database.
const WRITTEN: &str = "public.restore_test_write";

/// A database that was dropped half-way: it takes no connection, and its files
/// may be gone.
const INVALID_LIMIT: &str = "-2";
/// The tablespace whose databases are under `base/`.
const DEFAULT_TABLESPACE: &str = "1663";

/// What has storage of its own and is in a backup: no temporary relation.
const STORED: &str = "c.relkind IN ('r', 'i', 'm', 't', 'S') AND c.relpersistence <> 't'";

struct Database {
    oid: String,
    name: String,
}

type Rows = Vec<Vec<String>>;

/// The one value of an answer of one row.
fn value(rows: &Rows) -> Option<&str> {
    rows.first()?.first().map(String::as_str)
}

fn failure(reason: Reason, what: &str) -> Failure {
    Failure::new(reason, what)
}

/// An engine of the test, and the time it has.
struct Session<'a, 'd> {
    client: Client,
    deadline: &'a mut Deadline<'d>,
}

impl Session<'_, '_> {
    /// The rows of `sql` in `database`. A failure has `reason`, unless it says
    /// more; `what` is all that is said of it.
    fn ask(
        &mut self,
        database: &str,
        sql: &str,
        reason: Reason,
        what: &str,
    ) -> Result<Rows, Failure> {
        let deadline = &mut *self.deadline;
        match self
            .client
            .rows_until(database, sql, &mut || deadline(Call::BaseBackup))
        {
            Ok(Some(rows)) => Ok(rows),
            Ok(None) => Err(failure(Reason::TimedOut, what)),
            Err(_) if self.client.ready() != Readiness::Ready => {
                Err(failure(Reason::EngineUnavailable, what))
            }
            // The message is not kept: it names what it read.
            Err(e) if e.to_string().contains("could not open file") => {
                Err(failure(Reason::FilesMissing, what))
            }
            Err(_) => Err(failure(reason, what)),
        }
    }
}

impl PostgresEngine {
    pub(super) fn recover_to_check(
        &mut self,
        until: Option<&str>,
        deadline: &mut Deadline,
    ) -> Result<(), Failure> {
        self.replay(until, QUIET, deadline, |_| Ok(()))
    }

    /// Steps 3 and 4 of a restore test.
    pub(super) fn check(
        &mut self,
        expected: &Expected,
        data_until: &mut Option<String>,
        deadline: &mut Deadline,
        checked: &mut dyn FnMut(),
    ) -> Result<(), Failure> {
        // The source's configuration replaced, and a clean stop.
        self.with_restored(deadline, |_| Ok(()))?;
        log::step("restore-test-check");
        self.check_checksums(deadline)?;
        checked();
        self.with_restored(deadline, |session| {
            check_contents(session, expected, data_until, checked)?;
            log::step("restore-test-write");
            let database = session.client.database();
            session.ask(
                database,
                &format!(
                    "DROP TABLE IF EXISTS {WRITTEN};\n\
                     CREATE TABLE {WRITTEN} (written integer);\n\
                     INSERT INTO {WRITTEN} VALUES (1);"
                ),
                Reason::WriteFailed,
                "no table can be written",
            )?;
            Ok(())
        })?;
        self.with_restored(deadline, |session| {
            let database = session.client.database();
            let read = session.ask(
                database,
                &format!("SELECT count(*) FROM {WRITTEN}"),
                Reason::WriteFailed,
                "what was written cannot be read",
            )?;
            if value(&read) != Some("1") {
                return Err(failure(Reason::WriteFailed, "what was written is gone"));
            }
            Ok(())
        })?;
        checked();
        Ok(())
    }

    /// Starts an engine on the restored data, does `body` with it and stops it
    /// cleanly.
    fn with_restored(
        &mut self,
        deadline: &mut Deadline,
        body: impl FnOnce(&mut Session) -> Result<(), Failure>,
    ) -> Result<(), Failure> {
        let unavailable = |what: &str| failure(Reason::EngineUnavailable, what);
        let quiet = QUIET
            .iter()
            .map(|(name, value)| (*name, (*value).into()))
            .collect();
        self.write_restored_configuration(quiet)
            .map_err(|e| unavailable(&e.to_string()))?;
        let (mut child, output) = self
            .start_restored()
            .map_err(|e| unavailable(&e.to_string()))?;
        let client = Client {
            options: SESSION,
            ..self.recovery_client()
        };
        let done = await_ready(&mut child, &client, deadline)
            .and_then(|()| body(&mut Session { client, deadline }));
        let stopped = stop_restored(&mut child, &self.interrupt);
        output.drain();
        done?;
        if !stopped {
            return Err(unavailable("the engine did not stop cleanly"));
        }
        Ok(())
    }

    /// Every page of the stopped cluster has the right checksum, where the
    /// cluster has them.
    fn check_checksums(&self, deadline: &mut Deadline) -> Result<(), Failure> {
        let data = self.restore_dir().data();
        let unavailable = |what: &str| failure(Reason::EngineUnavailable, what);
        let mut cmd = self.client().command("pg_controldata");
        cmd.arg("-D").arg(&data);
        let control = proc::run(cmd, None, Duration::from_secs(30))
            .ok()
            .filter(|out| out.status.success())
            .ok_or_else(|| unavailable("the control file cannot be read"))?;
        let none = control.stdout.lines().any(|line| {
            line.strip_prefix("Data page checksum version:")
                .is_some_and(|version| version.trim() == "0")
        });
        if none {
            return Ok(());
        }
        let mut cmd = self.client().command("pg_checksums");
        cmd.args(["--check", "-D"]).arg(&data);
        // Its output names files of the data: none of it is kept.
        match proc::run_group(cmd, &mut || deadline(Call::BaseBackup)) {
            Ok(Some(out)) if out.status.success() => Ok(()),
            Ok(Some(_)) => Err(failure(Reason::DataDamaged, "a checksum is wrong")),
            Ok(None) => Err(failure(Reason::TimedOut, "the checksums are not checked")),
            Err(e) => Err(failure(Reason::Internal, &e.to_string())),
        }
    }
}

fn await_ready(child: &mut Child, client: &Client, deadline: &mut Deadline) -> Result<(), Failure> {
    let unavailable = |what: &str| failure(Reason::EngineUnavailable, what);
    loop {
        if !matches!(child.try_wait(), Ok(None)) {
            return Err(unavailable(
                "the engine does not start on the restored data",
            ));
        }
        if client.ready() == Readiness::Ready {
            return Ok(());
        }
        if deadline(Call::BaseBackup) <= Instant::now() {
            return Err(failure(
                Reason::TimedOut,
                "the engine did not start in time",
            ));
        }
        thread::sleep(Duration::from_millis(100));
    }
}

/// That the running engine holds the data that is `expected`.
fn check_contents(
    session: &mut Session,
    expected: &Expected,
    data_until: &mut Option<String>,
    checked: &mut dyn FnMut(),
) -> Result<(), Failure> {
    let own = session.client.database();
    let cannot = "the engine cannot be asked";
    // Nothing that is stored is in the way of the sessions that follow.
    session.ask(
        own,
        "DELETE FROM pg_db_role_setting",
        Reason::EngineUnavailable,
        cannot,
    )?;

    let cluster = session.ask(
        own,
        "SELECT system_identifier FROM pg_control_system()",
        Reason::EngineUnavailable,
        cannot,
    )?;
    if expected
        .cluster
        .as_deref()
        .is_some_and(|source| value(&cluster) != Some(source))
    {
        return Err(failure(Reason::WrongData, "it is another cluster"));
    }

    if own == AGENT_DATABASE {
        let marks = session.ask(own, mark::NEWEST, Reason::DataDamaged, "the mark")?;
        *data_until = value(&marks).map(str::to_owned);
    }
    let wrong_time = match data_until.as_deref() {
        None => expected.mark_from.is_some(),
        Some(text) => time::parse_utc(text).is_none_or(|mark| {
            expected.mark_from.is_some_and(|from| mark < from) || mark > expected.mark_to
        }),
    };
    if wrong_time {
        return Err(failure(Reason::WrongData, "it is of another time"));
    }
    checked();

    let databases = databases(session)?;
    for database in &databases {
        let missing = session.ask(
            &database.name,
            // A relation the catalogs lack a file of has no size.
            &format!(
                "SELECT count(*) FROM pg_class c WHERE {STORED} \
                 AND (pg_stat_file(pg_relation_filepath(c.oid), true)).size IS NULL"
            ),
            Reason::DataDamaged,
            "a database's catalogs cannot be read",
        )?;
        if value(&missing) != Some("0") {
            return Err(failure(Reason::FilesMissing, "a relation has no file"));
        }
        checked();
    }

    for database in &databases {
        read_tables(session, database, checked)?;
    }
    Ok(())
}

/// Every database that takes connections, each with its directory, and able to
/// take the agent's.
fn databases(session: &mut Session) -> Result<Vec<Database>, Failure> {
    let own = session.client.database();
    let what = "the databases cannot be listed";
    let listed = session.ask(
        own,
        &format!(
            "SELECT oid, dattablespace, datallowconn, datname FROM pg_database \
             WHERE datconnlimit <> {INVALID_LIMIT} ORDER BY oid"
        ),
        Reason::DataDamaged,
        what,
    )?;
    let mut databases = Vec::with_capacity(listed.len());
    for row in listed {
        let [oid, tablespace, allows, name] =
            <[String; 4]>::try_from(row).map_err(|_| failure(Reason::DataDamaged, what))?;
        let database = Database { oid, name };
        if tablespace == DEFAULT_TABLESPACE {
            let there = session.ask(
                own,
                &format!("SELECT (pg_stat_file('base/{}', true)).isdir", database.oid),
                Reason::DataDamaged,
                what,
            )?;
            if value(&there) != Some("t") {
                return Err(failure(Reason::FilesMissing, "a database has no directory"));
            }
        }
        if allows != "t" {
            session.ask(
                own,
                &format!(
                    "ALTER DATABASE {} ALLOW_CONNECTIONS true",
                    quote_ident(&database.name)
                ),
                Reason::EngineUnavailable,
                "a database cannot be opened",
            )?;
        }
        databases.push(database);
    }
    Ok(databases)
}

/// Reads every table of `database` to its end.
fn read_tables(
    session: &mut Session,
    database: &Database,
    checked: &mut dyn FnMut(),
) -> Result<(), Failure> {
    let what = "a table cannot be read";
    // A transaction that was prepared may hold a table for itself for ever.
    session.ask(
        &database.name,
        "SELECT format('ROLLBACK PREPARED %L', gid) FROM pg_prepared_xacts \
         WHERE database = current_database() \\gexec",
        Reason::EngineUnavailable,
        "a prepared transaction cannot be ended",
    )?;
    // Views, partitioned and foreign tables have no storage, and a view that is
    // not populated cannot be read.
    let tables = session.ask(
        &database.name,
        &format!(
            "SELECT format('%I.%I', n.nspname, c.relname) FROM pg_class c \
             JOIN pg_namespace n ON n.oid = c.relnamespace \
             WHERE {STORED} AND c.relkind IN ('r', 'm', 't') AND c.relispopulated \
             ORDER BY c.oid"
        ),
        Reason::DataDamaged,
        what,
    )?;
    for table in tables {
        let Some(table) = table.first() else {
            continue;
        };
        session.ask(
            &database.name,
            &format!("SELECT count(*) FROM ONLY {table}"),
            Reason::DataDamaged,
            what,
        )?;
        checked();
    }
    Ok(())
}
