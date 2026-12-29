//! The checks of a restore test, on the recovered data where it was fetched.
//! The restored data is judged by itself and by what the agent recorded.
//!
//! Nothing of the customer's runs: no event trigger, subscription or
//! autovacuum, and no setting stored for a role or a database. The sessions
//! are the superuser's in the customer's databases, so they find functions and
//! operators in `pg_catalog` alone, and read a customer's table without the
//! planner, which would run what its indexes are made of. No text of the
//! engine's and no name of an object leaves this module.

use super::client::{AGENT_DATABASE, Client, Readiness};
use super::recovery::{EngineOutput, stop_restored};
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

/// Over the agent's usual settings and whatever is stored for the role: what
/// would run something of the data's, hide damage, or read a table by other
/// than all of its pages.
const SESSION: &str = "-c search_path=pg_catalog -c event_triggers=off -c ignore_checksum_failure=off \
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
    /// As the bytes it is: a name may hold any but zero.
    name: Vec<u8>,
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
    /// The rows of `sql` in `database`. A failure has `reason`, unless the
    /// engine's error code says otherwise; `what` is all that is said of it.
    fn ask(
        &mut self,
        database: &[u8],
        sql: &str,
        reason: Reason,
        what: &str,
    ) -> Result<Rows, Failure> {
        let deadline = &mut *self.deadline;
        // For the error's code. Its text may name what was read, and none of
        // it is kept.
        let sql = format!("\\set VERBOSITY verbose\n{sql}");
        match self
            .client
            .rows_until(database, &sql, &mut || deadline(Call::BaseBackup))
        {
            Ok(Some(rows)) => Ok(rows),
            Ok(None) => Err(failure(Reason::TimedOut, what)),
            Err(_) if self.client.ready() != Readiness::Ready => {
                Err(failure(Reason::EngineUnavailable, what))
            }
            Err(e) => {
                let message = e.to_string();
                let found = failed_for(reason, &message);
                let code = error_code(&message).unwrap_or("none");
                Err(failure(found, &format!("{what}, error code {code}")))
            }
        }
    }
}

/// The SQLSTATE in what `psql` said, when the engine refused a statement.
fn error_code(message: &str) -> Option<&str> {
    let code = message.split_once("ERROR:  ")?.1.get(..5)?;
    code.bytes()
        .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
        .then_some(code)
}

/// Why a statement failed, of which `expected` is what it says of the backup.
/// Only an error that is the data's says that it is damaged, which is final:
/// a lack of memory or space, or a session that could not be opened, says
/// nothing of the backup and is tried again.
fn failed_for(expected: Reason, message: &str) -> Reason {
    match error_code(message) {
        // A write that fails is tried again whatever it failed for.
        _ if expected == Reason::WriteFailed => expected,
        // A healthy value can be too large to be written out, which the engine
        // calls an internal error.
        _ if message.contains("invalid memory alloc request size") => Reason::Internal,
        Some("58P01") => Reason::FilesMissing,
        // Internal errors and corruption, a value that is none, a failed read.
        Some(code) if code.starts_with("XX") || code.starts_with("22") || code == "58030" => {
            expected
        }
        _ if expected != Reason::DataDamaged => expected,
        Some(_) => Reason::Internal,
        None => Reason::EngineUnavailable,
    }
}

impl PostgresEngine {
    pub(super) fn recover_to_check(
        &mut self,
        until: Option<&str>,
        deadline: &mut Deadline,
    ) -> Result<(), Failure> {
        self.replay(until, QUIET, EngineOutput::Withheld, deadline, |_| Ok(()))
    }

    /// Steps 3 and 4 of a restore test.
    pub(super) fn check(
        &mut self,
        expected: &Expected,
        data_until: &mut Option<String>,
        deadline: &mut Deadline,
        checked: &mut dyn FnMut(),
    ) -> Result<(), Failure> {
        // The source's configuration replaced, and a clean stop. What the
        // write check of an earlier attempt left goes first.
        self.with_restored(deadline, |session| {
            let database = session.client.database().as_bytes();
            session.ask(
                database,
                &format!("DROP TABLE IF EXISTS {WRITTEN}"),
                Reason::EngineUnavailable,
                "an earlier write check cannot be removed",
            )?;
            Ok(())
        })?;
        log::step("restore-test-check");
        self.check_checksums(deadline)?;
        checked();
        self.with_restored(deadline, |session| {
            check_contents(session, expected, data_until, checked)?;
            log::step("restore-test-write");
            let database = session.client.database().as_bytes();
            session.ask(
                database,
                &format!(
                    "CREATE TABLE {WRITTEN} (written integer);\n\
                     INSERT INTO {WRITTEN} VALUES (1);"
                ),
                Reason::WriteFailed,
                "no table can be written",
            )?;
            log::step("restore-test-written");
            Ok(())
        })?;
        self.with_restored(deadline, |session| {
            let database = session.client.database().as_bytes();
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
            .start_restored(EngineOutput::Withheld)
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
            Ok(Some(out)) if says_damaged(&out.stderr) => {
                Err(failure(Reason::DataDamaged, "a page is damaged"))
            }
            Ok(Some(_)) => Err(failure(Reason::Internal, "the checksums cannot be checked")),
            Ok(None) => Err(failure(Reason::TimedOut, "the checksums are not checked")),
            Err(e) => Err(failure(Reason::Internal, &e.to_string())),
        }
    }
}

/// Whether what `pg_checksums` wrote finds fault with a page: a checksum that
/// is wrong, or a file that ends within one. Any other failure says nothing of
/// the data.
fn says_damaged(stderr: &str) -> bool {
    stderr.lines().any(|line| {
        line.contains("checksum verification failed")
            || (line.contains("could not read block") && line.contains(": read "))
    })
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
    let agent = session.client.database() == AGENT_DATABASE;
    let own = session.client.database().as_bytes();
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

    if agent {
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
    let own = session.client.database().as_bytes();
    let what = "the databases cannot be listed";
    let listed = session.ask(
        own,
        &format!(
            "SELECT oid, dattablespace, datallowconn, encode(namesend(datname), 'hex') \
             FROM pg_database WHERE datconnlimit <> {INVALID_LIMIT} ORDER BY oid"
        ),
        Reason::DataDamaged,
        what,
    )?;
    let mut databases = Vec::with_capacity(listed.len());
    for row in listed {
        let unreadable = || failure(Reason::DataDamaged, what);
        let [oid, tablespace, allows, name] =
            <[String; 4]>::try_from(row).map_err(|_| unreadable())?;
        let name = from_hex(&name).ok_or_else(unreadable)?;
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
                    "SELECT format('ALTER DATABASE %I ALLOW_CONNECTIONS true', datname) \
                     FROM pg_database WHERE oid = {} \\gexec",
                    database.oid
                ),
                Reason::EngineUnavailable,
                "a database cannot be opened",
            )?;
        }
        databases.push(database);
    }
    Ok(databases)
}

fn from_hex(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(text.get(at..at + 2)?, 16).ok())
        .collect()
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
            "SELECT c.oid, c.relkind FROM pg_class c WHERE {STORED} \
             AND c.relkind IN ('r', 'm', 't') AND c.relispopulated ORDER BY c.oid"
        ),
        Reason::DataDamaged,
        what,
    )?;
    for table in tables {
        let [oid, kind] =
            <[String; 2]>::try_from(table).map_err(|_| failure(Reason::DataDamaged, what))?;
        if kind == "t" {
            // `COPY` takes no TOAST table, which has nothing of the customer's
            // that the planner could run.
            session.ask(
                &database.name,
                &format!(
                    "SELECT format('SELECT count(*) FROM ONLY %I.%I', n.nspname, c.relname) \
                     FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
                     WHERE c.oid = {oid} \\gexec"
                ),
                Reason::DataDamaged,
                what,
            )?;
        } else {
            read_rows(session, &database.name, &oid)?;
        }
        checked();
    }
    Ok(())
}

/// Reads every row of the table `oid`, with its large values. A healthy row or
/// value can be too large to be written out in one form and not in another, so
/// a table is not read only when no form reads it: as a whole, or else column
/// by column.
fn read_rows(session: &mut Session, database: &[u8], oid: &str) -> Result<(), Failure> {
    let Err(whole) = copy(session, database, oid, None) else {
        return Ok(());
    };
    if ends_the_reading(&whole) {
        return Err(whole);
    }
    // A generated column cannot be named. Its large values are in the TOAST
    // table, which is read as well.
    let columns = session.ask(
        database,
        &format!(
            "SELECT attnum FROM pg_attribute WHERE attrelid = {oid} AND attnum > 0 \
             AND NOT attisdropped AND attgenerated = '' ORDER BY attnum"
        ),
        Reason::DataDamaged,
        "a table cannot be read",
    )?;
    if columns.is_empty() {
        return Err(whole);
    }
    for column in columns.iter().filter_map(|row| row.first()) {
        copy(session, database, oid, Some(column))?;
    }
    Ok(())
}

/// Whether reading in another form would say nothing more.
fn ends_the_reading(failed: &Failure) -> bool {
    matches!(failed.reason, Reason::TimedOut | Reason::EngineUnavailable)
}

/// `COPY` of the table `oid`, or of one column of it, to nowhere: in binary,
/// which is no larger than what is stored for most types, and else as text,
/// which every type has. The statement is made and run in the engine, so that
/// no name comes here, and it does not ask the planner.
fn copy(
    session: &mut Session,
    database: &[u8],
    oid: &str,
    column: Option<&String>,
) -> Result<(), Failure> {
    let (list, name, join) = match column {
        Some(number) => (
            " (%I)",
            ", a.attname",
            format!("JOIN pg_attribute a ON a.attrelid = c.oid AND a.attnum = {number}"),
        ),
        None => ("", "", String::new()),
    };
    let mut read = |form: &str| {
        session.ask(
            database,
            &format!(
                "SELECT format('COPY %I.%I{list} TO ''/dev/null'' (FORMAT {form})', \
                 n.nspname, c.relname{name}) FROM pg_class c \
                 JOIN pg_namespace n ON n.oid = c.relnamespace {join} \
                 WHERE c.oid = {oid} \\gexec"
            ),
            Reason::DataDamaged,
            "a table cannot be read",
        )
    };
    match read("binary") {
        Err(failed) if !ends_the_reading(&failed) => read("text").map(drop),
        read => read.map(drop),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_error_of_the_data_says_that_it_is_damaged() {
        let found = |message: &str| failed_for(Reason::DataDamaged, message);
        for code in ["XX000", "XX001", "XX002", "22021", "58030"] {
            let message = format!("engine: psql:<stdin>:2: ERROR:  {code}");
            assert_eq!(found(&message), Reason::DataDamaged, "{code}");
        }
        assert_eq!(found("ERROR:  58P01"), Reason::FilesMissing);
        // No memory, no space, too many sessions, cancelled.
        for code in ["53200", "53100", "53300", "57014", "42501"] {
            assert_eq!(found(&format!("ERROR:  {code}")), Reason::Internal);
        }
        assert_eq!(
            found("psql: error: connection to server failed: FATAL:  out of memory"),
            Reason::EngineUnavailable
        );
        // A value too large to be written out, and a row.
        assert_eq!(
            found("ERROR:  XX000: invalid memory alloc request size 1200000003"),
            Reason::Internal
        );
        assert_eq!(found("ERROR:  54000: out of memory"), Reason::Internal);
        assert_eq!(
            failed_for(Reason::WriteFailed, "ERROR:  58P01"),
            Reason::WriteFailed
        );
    }

    #[test]
    fn pg_checksums_finds_damage_only_in_a_page() {
        assert!(says_damaged(
            "pg_checksums: error: checksum verification failed in file \"a\", block 0: \
             calculated checksum 1 but block contains 2"
        ));
        assert!(says_damaged(
            "pg_checksums: error: could not read block 3 in file \"a\": read 100 of 8192"
        ));
        for other in [
            "pg_checksums: error: could not read block 3 in file \"a\": Input/output error",
            "pg_checksums: error: could not open file \"a\": Too many open files",
            "pg_checksums: error: out of memory",
        ] {
            assert!(!says_damaged(other), "{other}");
        }
    }
}
