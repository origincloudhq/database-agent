//! The PostgreSQL implementation of `Engine`.
//!
//! Layout on the volume, which is mounted at the data root:
//!
//! ```text
//! <data root>/<major>/data/                 the cluster
//! <data root>/<major>/data.initializing/    initdb's work, until it is complete
//! ```
//!
//! A cluster is only ever *renamed* into `data`, so `data` holds a complete
//! cluster or does not exist. Everything else the agent writes (configuration,
//! the admin role, the extensions) is rewritten or checked on every start, so a
//! kill at any point is made good by the next start.

mod backup_push;
mod check;
mod client;
mod defaults;
mod lockfile;
mod logs;
mod mark;
mod output;
mod params;
mod recovery;
mod statistics;
mod tls;

use crate::backup;
use crate::certificate::Certificate;
use crate::engine::{
    ApplyOutcome, BaseBackup, Deadline, Engine, Expected, Parameters, RestoreTarget, Role,
    RunState, Status,
};
use crate::error::{Error, Result};
use crate::files;
use crate::instance::Instance;
use crate::log;
use crate::measure::EngineReading;
use crate::scram::ScramVerifier;
use crate::settings::Settings;
use crate::walg::{Failure, Store};
pub use client::AGENT_DATABASE;
use client::{Client, Readiness, quote_ident, quote_literal};
use output::Output;
pub use recovery::{MARKER as RESTORE_MARKER, RestoreDir};
use statistics::FLUSH_STATISTICS;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

const SQL_TIMEOUT: Duration = Duration::from_secs(30);

/// The extensions created in every database, and so in every new one.
const PRELOADED_EXTENSIONS: &[&str] = &["pg_stat_statements"];

/// The extensions every database has from `initdb`. They stay the superuser's.
const BUILTIN_EXTENSIONS: &[&str] = &["plpgsql"];

/// Marks a refusal in the engine's words, until `without_values` replaces them.
const ENGINE_REFUSED: &str = "engine: ";

/// Says which of `parameters` the engine's message names, and nothing else of it.
fn without_values(message: &str, parameters: &Parameters) -> String {
    let named: Vec<&str> = parameters
        .keys()
        .filter(|name| message.contains(&format!("\"{name}\"")))
        .map(String::as_str)
        .collect();
    if named.is_empty() {
        "the engine refuses these parameters".to_owned()
    } else {
        format!("the engine refuses the parameter {}", named.join(", "))
    }
}

/// The role whose members supautils lets create the allowlisted extensions,
/// as the superuser. The admin is its one member.
const EXTENSIONS_ROLE: &str = "origin_extensions";

/// The schema every extension is installed in: the superuser's, so that the
/// scripts run nothing someone else put there. images/supautils/ holds it too.
const EXTENSIONS_SCHEMA: &str = "extensions";

/// The extensions the images offer, the one list of them. The image build reads
/// the same file.
const ALLOWLIST: &str = include_str!("../../images/extensions.allowlist");

fn allowlisted_extensions() -> impl Iterator<Item = &'static str> {
    ALLOWLIST
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
}

/// The extensions the admin may create, update and drop: the allowlist, less
/// those the agent manages itself and the engine's own, which it leaves alone.
fn privileged_extensions() -> Vec<&'static str> {
    allowlisted_extensions()
        .filter(|e| !PRELOADED_EXTENSIONS.contains(e) && !BUILTIN_EXTENSIONS.contains(e))
        .collect()
}

/// TLS 1.2 with authenticated encryption only, for the agent's ECDSA key. TLS
/// 1.3, which has nothing else, is not set by this.
const TLS12_CIPHERS: &str =
    "ECDHE-ECDSA-AES128-GCM-SHA256:ECDHE-ECDSA-AES256-GCM-SHA384:ECDHE-ECDSA-CHACHA20-POLY1305";

/// The path of the running agent, which the engine calls to archive the log.
fn agent_program() -> String {
    std::env::current_exe().map_or_else(
        |_| "/usr/local/bin/origin-database-agent".to_owned(),
        |path| path.to_string_lossy().into_owned(),
    )
}

/// The message of the line the engine refused with, without its time and process id.
fn refusal(stderr: &str) -> String {
    let lines = || stderr.lines().filter(|l| !l.trim().is_empty());
    let line = lines()
        .find(|l| l.contains("FATAL:") || l.contains("ERROR:"))
        .or_else(|| lines().next())
        .unwrap_or("the engine refused the configuration");
    let message = ["FATAL:", "ERROR:", "LOG:"]
        .iter()
        .find_map(|level| line.split_once(level))
        .map_or(line, |(_, message)| message);
    message.trim().to_owned()
}

/// The server's own roles are not the admin's to be. A longer name than 63
/// bytes would be cut short by the server, and `$` could end the `DO` block the
/// role is made in.
fn validate_admin_user(user: &str) -> Result<()> {
    if user.is_empty()
        || user.len() > 63
        || matches!(user, "postgres" | "public" | "none" | EXTENSIONS_ROLE)
        || user.starts_with("pg_")
        || user.chars().any(|c| c == '$' || c.is_control())
    {
        // Without the name: what was put there by mistake may be a secret.
        return Err(Error::Invalid(
            "admin.user is not a name the admin can have".into(),
        ));
    }
    Ok(())
}

pub struct PostgresEngine {
    settings: Settings,
    instance: Instance,
    admin_user: String,
    child: Option<Child>,
    /// The log of the postmaster started last.
    output: Option<Output>,
    /// The failed logins the engine's log has held.
    failed_logins: Arc<AtomicU64>,
    /// Set when the agent was asked to stop: waits end early.
    interrupt: Arc<AtomicBool>,
}

impl PostgresEngine {
    pub fn new(settings: Settings, instance: Instance) -> Self {
        Self {
            settings,
            instance,
            admin_user: "admin".into(),
            child: None,
            output: None,
            failed_logins: Arc::default(),
            interrupt: Arc::default(),
        }
    }

    pub fn with_admin_user(mut self, user: &str) -> Self {
        self.admin_user = user.to_owned();
        self
    }

    /// The role `set_admin_hash` sets from now on.
    pub fn set_admin_user(&mut self, user: &str) {
        self.admin_user = user.to_owned();
    }

    pub fn with_interrupt(mut self, flag: Arc<AtomicBool>) -> Self {
        self.interrupt = flag;
        self
    }

    /// The count of the failed logins, as the log is read.
    pub fn failed_logins(&self) -> Arc<AtomicU64> {
        self.failed_logins.clone()
    }

    /// Whether the agent runs the engine itself.
    pub fn is_child_alive(&mut self) -> Result<bool> {
        let alive = self.child_runs()?;
        if !alive {
            // Its last words, before the agent may leave.
            self.drain_log();
        }
        Ok(alive)
    }

    fn drain_log(&self) {
        if let Some(output) = &self.output {
            output.drain();
        }
    }

    fn child_runs(&mut self) -> Result<bool> {
        match self.child.as_mut().map(Child::try_wait) {
            None => Ok(false),
            Some(Ok(status)) => Ok(status.is_none()),
            // Reaped by the agent's sweep for orphans as process 1: gone.
            Some(Err(e)) if e.raw_os_error() == Some(libc::ECHILD) => Ok(false),
            Some(Err(e)) => Err(Error::io("wait for postgres")(e)),
        }
    }

    fn service_admin_path(&self) -> PathBuf {
        self.settings.data_root.join("admin-from-service")
    }

    /// Whether the database service's password has been set on this volume.
    pub fn has_service_admin(&self) -> bool {
        self.service_admin_path().exists()
    }

    /// From now on the configuration file's password is not the one to set,
    /// also at a start that cannot reach the service. Holds no verifier.
    pub fn record_service_admin(&self) -> Result<()> {
        files::write_atomic(
            &self.service_admin_path(),
            "The administrator's password is the database service's.\n",
        )
    }

    /// Whether the volume holds a cluster of this image's version.
    pub fn has_cluster(&self) -> bool {
        self.data_dir().join("PG_VERSION").exists()
    }

    /// Where the engine's log is.
    pub fn wal_dir(&self) -> PathBuf {
        self.data_dir().join("pg_wal")
    }

    /// Commits a transaction of the agent's own and closes the segment of the
    /// log it is in. Returns the last full second before the commit, in seconds
    /// since 1970, and that segment's name.
    pub fn close_log_segment(&self) -> Result<(u64, String)> {
        let first = |sql: &str| -> Result<String> {
            self.client()
                .rows(sql, SQL_TIMEOUT)?
                .into_iter()
                .next()
                .and_then(|row| row.into_iter().next())
                .ok_or_else(|| Error::Engine("closing a segment returned nothing".into()))
        };
        let before = first("SELECT ceil(extract(epoch FROM clock_timestamp()))::bigint - 1")?
            .parse()
            .map_err(|_| Error::Engine("the engine's time is not a number".into()))?;
        // The transaction leaves the mark. Without a database of the agent's
        // own it is a message: its commit is in the log, with a time, and in
        // no database of the customer's.
        if !self.leave_mark()? {
            first("SELECT pg_logical_emit_message(true, 'origin-database-agent', '')")?;
        }
        // The segment the log is in now holds the commit, or comes after it.
        let segment =
            first("SELECT pg_walfile_name(pg_current_wal_insert_lsn()), pg_switch_wal()")?;
        Ok((before, segment))
    }

    /// The engine's state alone, cheaper than `status`.
    pub fn run_state(&self) -> Result<RunState> {
        Ok(match self.client().ready() {
            Readiness::Ready => RunState::Running,
            Readiness::Starting => RunState::Starting,
            Readiness::Down if self.postmaster_runs()? => RunState::Starting,
            Readiness::Down => RunState::Stopped,
        })
    }

    /// The version of the engine's program, which needs no running engine.
    pub fn program_version(&self) -> Result<String> {
        let mut cmd = self.client().command("postgres");
        cmd.arg("--version");
        let out = crate::proc::run(cmd, None, Duration::from_secs(10))?;
        // "postgres (PostgreSQL) 18.4 (Debian ...)"
        out.stdout
            .split_whitespace()
            .nth(2)
            .map(str::to_owned)
            .ok_or_else(|| Error::Engine("postgres --version did not name a version".into()))
    }

    fn version_dir(&self) -> PathBuf {
        self.settings
            .data_root
            .join(self.settings.major.to_string())
    }

    fn data_dir(&self) -> PathBuf {
        self.version_dir().join("data")
    }

    fn staging_dir(&self) -> PathBuf {
        self.version_dir().join("data.initializing")
    }

    fn client(&self) -> Client {
        Client {
            bin_dir: self.settings.bin_dir.clone(),
            socket_dir: self.settings.run_dir.clone(),
            home: self.settings.data_root.clone(),
            data_dir: self.data_dir(),
            options: "",
        }
    }

    fn step(&self, name: &str) -> Result<()> {
        log::step(name);
        if self.interrupt.load(Ordering::SeqCst) {
            Err(Error::Interrupted)
        } else {
            Ok(())
        }
    }

    fn run_tool(&self, mut cmd: std::process::Command, what: &str) -> Result<()> {
        cmd.stdout(Stdio::null());
        let out = crate::proc::run(cmd, None, Duration::from_secs(300))?;
        if out.status.success() {
            return Ok(());
        }
        let detail: Vec<&str> = out
            .stderr
            .lines()
            .filter(|l| !l.trim().is_empty())
            .take(5)
            .collect();
        Err(Error::Engine(format!(
            "{what} failed ({}): {}",
            out.status,
            detail.join("; ")
        )))
    }

    /// A volume with another major's cluster holds the customer's data: a new,
    /// empty cluster next to it would be served in its place. Moving it to this
    /// major is `upgrade_major`.
    pub fn refuse_other_majors(&self) -> Result<()> {
        let root = &self.settings.data_root;
        let read = || Error::io(format!("read {}", root.display()));
        for entry in fs::read_dir(root).map_err(read())? {
            let entry = entry.map_err(read())?;
            let Some(major) = entry
                .file_name()
                .to_str()
                .and_then(|n| n.parse::<u32>().ok())
            else {
                continue;
            };
            let version = entry.path().join("data").join("PG_VERSION");
            if major != self.settings.major && version.try_exists().map_err(read())? {
                return Err(Error::Engine(format!(
                    "the volume holds a cluster of version {major}, this image runs {}: the agent does not make a new one",
                    self.settings.major
                )));
            }
        }
        Ok(())
    }

    /// `initdb` into the staging directory, then the rename that makes it the cluster.
    fn create_cluster(&self) -> Result<()> {
        let data = self.data_dir();
        let staging = self.staging_dir();
        match fs::remove_dir_all(&staging) {
            Ok(()) => log::info("removed the unfinished cluster of an earlier start"),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(Error::io(format!("remove {}", staging.display()))(e)),
        }

        self.step("initdb")?;
        let mut cmd = self.client().command("initdb");
        cmd.arg("-D").arg(&staging).args([
            "--username=postgres",
            "--auth-local=peer",
            "--auth-host=scram-sha-256",
            "--encoding=UTF8",
            "--locale=C.UTF-8",
            "--no-instructions",
        ]);
        self.run_tool(cmd, "initdb")?;

        self.step("commit")?;
        fs::rename(&staging, &data).map_err(Error::io(format!(
            "rename {} to {}",
            staging.display(),
            data.display()
        )))?;
        files::sync_dir(&self.version_dir()).map_err(Error::io("sync the data directory's parent"))
    }

    /// `postgresql.conf`: the agent's own settings, then what `includes` names.
    fn main_configuration(&self, includes: &str) -> String {
        format!(
            "# Written by origin-database-agent at every start: changes are overwritten.\n\
             # The customer's parameters are in conf.d/20-parameters.conf.\n\
             listen_addresses = '*'\n\
             port = 5432\n\
             unix_socket_directories = {socket}\n\
             # The container's /dev/shm is 64 MiB.\n\
             dynamic_shared_memory_type = mmap\n\
             shared_preload_libraries = 'supautils, pg_stat_statements'\n\
             # The admin creates the images' extensions through supautils.\n\
             supautils.privileged_role = '{EXTENSIONS_ROLE}'\n\
             supautils.privileged_extensions = {extensions}\n\
             # Where supautils installs the extensions (images/supautils/).\n\
             search_path = '\"$user\", public, {EXTENSIONS_SCHEMA}'\n\
             password_encryption = 'scram-sha-256'\n\
             # The agent archives the log, once it has a backup location. On from\n\
             # the start: a change of archive_mode needs a restart.\n\
             archive_mode = on\n\
             archive_command = {archive_command}\n\
             # Network connections use TLS (pg_hba.conf); conf.d/30-tls.conf turns it on.\n\
             ssl_min_protocol_version = 'TLSv1.2'\n\
             ssl_ciphers = '{TLS12_CIPHERS}'\n\
             logging_collector = off\n\
             log_destination = 'stderr'\n\
             # The SQLSTATE and, in a session, what it is doing come before what a\n\
             # client chose: the agent counts failed logins by them.\n\
             log_line_prefix = '%m [%p] %e %q[%i] %u@%d '\n\
             # Without it, %i is empty.\n\
             update_process_title = on\n\
             # An error's message stays in the log, the statement that failed does not: a\n\
             # failed ALTER ROLE ... PASSWORD would write the password there.\n\
             log_min_error_statement = panic\n\
             # Also no statement in an error's CONTEXT, QUERY or DETAIL lines.\n\
             log_error_verbosity = terse\n\
             {includes}\n",
            archive_command = params::quote(&format!(
                "\"{}\" archive-segment \"%p\"",
                agent_program().replace('%', "%%")
            )),
            socket = params::quote(&self.settings.run_dir.to_string_lossy()),
            extensions = params::quote(&privileged_extensions().join(",")),
        )
    }

    /// The agent's files in the cluster, written again on every start.
    fn write_configuration(&self) -> Result<()> {
        let data = self.data_dir();
        let conf_d = data.join("conf.d");
        fs::create_dir_all(&conf_d).map_err(Error::io(format!("create {}", conf_d.display())))?;

        let main = self.main_configuration("include_dir = 'conf.d'");
        files::write_atomic(&data.join("postgresql.conf"), &main)?;

        // The superuser: the local socket only. Everyone else: TLS and a
        // password. Without TLS no one comes in over the network.
        let hba = "# Written by origin-database-agent at every start.\n\
                   local     all postgres peer\n\
                   hostssl   all postgres 0.0.0.0/0 reject\n\
                   hostssl   all postgres ::/0      reject\n\
                   hostssl   all all      0.0.0.0/0 scram-sha-256\n\
                   hostssl   all all      ::/0      scram-sha-256\n\
                   hostnossl all all      0.0.0.0/0 reject\n\
                   hostnossl all all      ::/0      reject\n";
        files::write_atomic(&data.join("pg_hba.conf"), hba)?;
        files::write_atomic(&data.join("pg_ident.conf"), "# Not used.\n")?;

        let mut text = String::from(
            "# Derived from the instance's memory and vCPUs by origin-database-agent.\n",
        );
        for (name, value) in defaults::derive(self.instance) {
            text.push_str(&format!("{name} = {}\n", params::quote(&value)));
        }
        files::write_atomic(&conf_d.join("10-defaults.conf"), &text)?;
        self.write_tls_configuration(self.stored_certificate().is_some())?;

        self.write_user_parameters()
    }

    /// Makes the file of the customer's parameters if there is none, and drops
    /// from it what is not on the allowlist: the engine never starts with such a
    /// parameter, whoever accepted it.
    fn write_user_parameters(&self) -> Result<()> {
        let allowlist = params::Allowlist::of(self.settings.major)?;
        let mut parameters = self.read_user_parameters()?;
        parameters.retain(|name, _| {
            let allowed = allowlist.allows(name);
            if !allowed {
                log::info(&format!(
                    "the parameter {name:?} is not on the allowlist: it is removed"
                ));
            }
            allowed
        });
        files::write_atomic(&self.user_parameters_path(), &params::render(&parameters))
    }

    fn user_parameters_path(&self) -> PathBuf {
        self.data_dir().join("conf.d").join("20-parameters.conf")
    }

    fn read_user_parameters(&self) -> Result<Parameters> {
        let path = self.user_parameters_path();
        match fs::read_to_string(&path) {
            Ok(t) => Ok(params::parse(&t)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Parameters::new()),
            Err(e) => Err(Error::io(format!("read {}", path.display()))(e)),
        }
    }

    fn ensure_extensions(&self) -> Result<()> {
        let client = self.client();
        let schema = quote_ident(EXTENSIONS_SCHEMA);
        for ext in PRELOADED_EXTENSIONS {
            let ext = quote_ident(ext);
            // template1 first: every database made from now on has them.
            for db in ["template1", "postgres"] {
                // The last statement moves what an earlier version made in `public`.
                client.exec_in(
                    db,
                    &format!(
                        "CREATE SCHEMA IF NOT EXISTS {schema};\n\
                         GRANT USAGE ON SCHEMA {schema} TO PUBLIC;\n\
                         CREATE EXTENSION IF NOT EXISTS {ext} SCHEMA {schema};\n\
                         ALTER EXTENSION {ext} SET SCHEMA {schema};\n\
                         {FLUSH_STATISTICS}"
                    ),
                    false,
                    SQL_TIMEOUT,
                )?;
            }
        }
        Ok(())
    }

    /// Whether the postmaster runs, whether or not it answers.
    fn postmaster_runs(&self) -> Result<bool> {
        if !self.data_dir().join("PG_VERSION").exists() {
            return Ok(false);
        }
        let mut cmd = self.client().command("pg_ctl");
        cmd.args(["status", "-D"]).arg(self.data_dir());
        let out = crate::proc::run(cmd, None, Duration::from_secs(30))?;
        match out.status.code() {
            Some(0) => Ok(true),
            Some(3) => Ok(false),
            _ => Err(Error::Engine(format!(
                "pg_ctl status failed ({}): {}",
                out.status,
                out.stderr.trim()
            ))),
        }
    }

    fn reload_engine(&self) -> Result<()> {
        let mut cmd = self.client().command("pg_ctl");
        cmd.args(["reload", "-D"]).arg(self.data_dir());
        self.run_tool(cmd, "pg_ctl reload")
    }

    /// The names of `names` whose change needs a restart.
    fn needing_restart(&self, names: &[String]) -> Result<Vec<String>> {
        if names.is_empty() {
            return Ok(Vec::new());
        }
        let list = names
            .iter()
            .map(|n| quote_literal(n))
            .collect::<Vec<_>>()
            .join(",");
        let rows = self.client().rows(&format!("SELECT name FROM pg_settings WHERE context = 'postmaster' AND name IN ({list}) ORDER BY name"), SQL_TIMEOUT)?;
        Ok(rows.into_iter().map(|r| r[0].clone()).collect())
    }

    /// Checks the configuration with `parameters` the way a start would read it,
    /// without starting, and before it becomes the live one. `postgres -C` refuses a wrong name or value; what a start
    /// refuses only later, the agent checks on the values `-C` reports.
    ///
    /// `-C` computes the shared memory only where no engine runs, so it gets a
    /// scratch data directory with the cluster's control file, and there a copy
    /// of the configuration that includes `parameters` in place of the live ones.
    fn check_configuration(&self, parameters: &Parameters) -> Result<()> {
        let scratch = self
            .settings
            .run_dir
            .join(format!("config-check-{}", std::process::id()));
        let checked = self.make_scratch(&scratch, parameters).and_then(|()| {
            let value = |name: &str| self.configured(&scratch, name);
            let shared = value("shared_memory_size")?;
            let connections = value("max_connections")?;
            let reserved =
                value("superuser_reserved_connections")? + value("reserved_connections")?;
            // No value of a parameter is in an error.
            if reserved >= connections {
                return Err(Error::Invalid(
                    "max_connections must be more than the reserved connections".into(),
                ));
            }
            // The rest is for the sessions' own memory and the system.
            let limit = self.instance.memory_mib * 8 / 10;
            if shared > limit {
                return Err(Error::Invalid(format!(
                    "these settings need more shared memory than the {limit} MB this instance allows"
                )));
            }
            Ok(())
        });
        let _ = fs::remove_dir_all(&scratch);
        checked.map_err(|e| match e {
            // The engine's message can quote a value: only the names are kept.
            Error::Invalid(m) if m.starts_with(ENGINE_REFUSED) => {
                Error::Invalid(without_values(&m, parameters))
            }
            e => e,
        })
    }

    fn make_scratch(&self, scratch: &Path, parameters: &Parameters) -> Result<()> {
        let data = self.data_dir();
        let _ = fs::remove_dir_all(scratch);
        let candidate = scratch.join("parameters.conf");
        let include = |path: &Path| format!("include = {}", params::quote(&path.to_string_lossy()));
        let main = self.main_configuration(&format!(
            "{}\n{}",
            include(&data.join("conf.d").join("10-defaults.conf")),
            include(&candidate),
        ));
        let make = || -> std::io::Result<()> {
            fs::create_dir_all(scratch.join("global"))?;
            fs::set_permissions(scratch, fs::Permissions::from_mode(0o700))?;
            for file in ["PG_VERSION", "global/pg_control"] {
                fs::copy(data.join(file), scratch.join(file))?;
            }
            fs::write(scratch.join("postgresql.auto.conf"), "")?;
            fs::write(scratch.join("postgresql.conf"), &main)?;
            fs::write(&candidate, params::render(parameters))
        };
        make().map_err(Error::io(format!("create {}", scratch.display())))
    }

    /// The number the configuration gives `name`.
    fn configured(&self, scratch: &Path, name: &str) -> Result<u64> {
        let config = scratch.join("postgresql.conf");
        let mut cmd = self.client().command("postgres");
        cmd.arg("-D")
            .arg(scratch)
            .arg("-c")
            .arg(format!("config_file={}", config.display()))
            .args(["-C", name]);
        let out = crate::proc::run(cmd, None, Duration::from_secs(60))?;
        if out.status.success() {
            return out.stdout.trim().parse().map_err(|_| {
                Error::Engine(format!("postgres -C {name} did not answer with a number"))
            });
        }
        Err(Error::Invalid(format!(
            "{ENGINE_REFUSED}{}",
            refusal(&out.stderr)
        )))
    }

    /// Starts the postmaster and returns when it accepts connections.
    fn start_postgres(&mut self) -> Result<()> {
        // In the data directory, where the scan for a running engine looks.
        let mut cmd = self.client().engine_command();
        cmd.arg("-D")
            .arg(self.data_dir())
            .stdin(Stdio::null())
            .stderr(Stdio::piped());
        // The archive command is the agent's, and reads the same settings.
        cmd.envs(self.settings.environment());
        // The engine's processes hold it as long as they run.
        let mut lock = lockfile::DataLock::acquire(&self.data_dir(), &self.interrupt)?;
        lock.clear_stale(&self.data_dir(), &self.settings.run_dir)?;
        lock.inherit_into(&mut cmd);
        backup::resume(&self.settings.run_dir)?;
        let mut child = cmd.spawn().map_err(Error::io("start postgres"))?;
        let failed = &self.failed_logins;
        self.output = child
            .stderr
            .take()
            .map(|log| Output::forward(log, failed.clone()));
        self.child = Some(child);

        self.step("ready")?;
        loop {
            if let Some(st) = self
                .child
                .as_mut()
                .and_then(|c| c.try_wait().ok().flatten())
            {
                self.child = None;
                self.drain_log();
                return Err(Error::Engine(format!(
                    "postgres exited while starting: {st}"
                )));
            }
            match self.client().ready() {
                Readiness::Ready => break,
                _ if self.interrupt.load(Ordering::SeqCst) => return Err(Error::Interrupted),
                _ => thread::sleep(Duration::from_millis(100)),
            }
        }
        Ok(())
    }

    fn wait_exit(child: &mut Child, limit: Duration) -> Result<Option<std::process::ExitStatus>> {
        let deadline = Instant::now() + limit;
        loop {
            if let Some(st) = child.try_wait().map_err(Error::io("wait for postgres"))? {
                return Ok(Some(st));
            }
            if Instant::now() >= deadline {
                return Ok(None);
            }
            thread::sleep(Duration::from_millis(50));
        }
    }

    fn signal(child: &Child, sig: libc::c_int) {
        // SAFETY: the pid is of a child that has not been waited for.
        unsafe { libc::kill(child.id() as libc::pid_t, sig) };
    }
}

impl PostgresEngine {
    fn apply(&mut self, parameters: &Parameters) -> Result<ApplyOutcome> {
        params::Allowlist::of(self.settings.major)?.validate(parameters)?;
        let old = self.read_user_parameters()?;
        let changed = params::changed(&old, parameters);
        if changed.is_empty() {
            return Ok(ApplyOutcome::default());
        }
        // A configuration the engine refuses never becomes the live one: the next start would fail on it.
        self.check_configuration(parameters)?;
        let path = self.user_parameters_path();
        files::write_atomic(&path, &params::render(parameters))?;

        let waits = |changed| {
            Ok(ApplyOutcome {
                on_next_start: changed,
                ..Default::default()
            })
        };
        if !self.postmaster_runs()? {
            return waits(changed);
        }
        // Through a signal, not a session, and whether or not the engine
        // answers: it takes the file up even when no one can connect, so that it
        // never runs on what the file no longer holds, and a change that locked
        // everyone out can be undone.
        if let Err(e) = self.reload_engine() {
            let _ = files::write_atomic(&path, &params::render(&old));
            return Err(e);
        }
        // Starting up or not answering: it has the signal, but cannot be asked.
        if self.client().ready() != Readiness::Ready {
            return waits(changed);
        }
        let restart_required = self.needing_restart(&changed)?;
        let reloaded = changed
            .iter()
            .filter(|n| !restart_required.contains(n))
            .cloned()
            .collect();
        Ok(ApplyOutcome {
            reloaded,
            restart_required,
            on_next_start: Vec::new(),
        })
    }

    fn set_admin(&mut self, hash: &ScramVerifier) -> Result<()> {
        let role = quote_ident(&self.admin_user);
        let name = quote_literal(&self.admin_user);
        validate_admin_user(&self.admin_user)?;
        // No superuser: the admin creates roles and databases and reads statistics.
        let attributes = "LOGIN CREATEROLE CREATEDB NOSUPERUSER NOREPLICATION NOBYPASSRLS";
        // In the agent's database: this is also done during a run.
        let database = self.client().database();
        let create = format!(
            "DO $do$ BEGIN IF NOT EXISTS (SELECT FROM pg_roles WHERE rolname = {name}) THEN CREATE ROLE {role} {attributes}; END IF; END $do$;\n"
        );
        self.client()
            .exec_in(database, &create, false, SQL_TIMEOUT)?;
        let group = quote_ident(EXTENSIONS_ROLE);
        let group_name = quote_literal(EXTENSIONS_ROLE);
        // Without SET ROLE to it and without the ADMIN option: the admin cannot
        // make anyone else a member.
        let membership = format!(
            "DO $do$ BEGIN IF NOT EXISTS (SELECT FROM pg_roles WHERE rolname = {group_name}) THEN CREATE ROLE {group} NOLOGIN; END IF; END $do$;\n\
             GRANT {group} TO {role} WITH INHERIT TRUE, SET FALSE;\n"
        );
        self.client()
            .exec_in(database, &membership, false, SQL_TIMEOUT)?;
        // Apart, and as a secret: an error of this statement says nothing of its text.
        let password = format!(
            "ALTER ROLE {role} {attributes} PASSWORD {};\nGRANT pg_monitor TO {role};\n",
            hash.sql_literal()
        );
        self.client()
            .exec_in(database, &password, true, SQL_TIMEOUT)?;
        Ok(())
    }
}

impl Engine for PostgresEngine {
    fn initialize(&mut self) -> Result<()> {
        self.step("prepare")?;
        let version_dir = self.version_dir();
        fs::create_dir_all(&version_dir)
            .map_err(Error::io(format!("create {}", version_dir.display())))?;
        files::sync_dir(&self.settings.data_root).map_err(Error::io("sync the data root"))?;

        let data = self.data_dir();
        let pg_version = data.join("PG_VERSION");
        if pg_version.exists() {
            let found = fs::read_to_string(&pg_version)
                .map_err(Error::io(format!("read {}", pg_version.display())))?;
            if found.trim() != self.settings.major.to_string() {
                return Err(Error::Engine(format!(
                    "{} is a cluster of version {}, this image runs {}",
                    data.display(),
                    found.trim(),
                    self.settings.major
                )));
            }
            log::info("the cluster exists: it is not initialized again");
            // Before `pg_ctl` is asked whether the engine runs: it believes them.
            lockfile::clear_stale(&data, &self.settings.run_dir, &self.interrupt)?;
        } else if data.exists() {
            // Not ours to remove: a cluster is renamed into place, so this was not made by an interrupted initialization.
            return Err(Error::Engine(format!(
                "{} exists but is not a cluster; the agent does not touch it",
                data.display()
            )));
        } else {
            self.refuse_other_majors()?;
            self.create_cluster()?;
        }
        self.step("configure")?;
        self.write_configuration()
    }

    fn start(&mut self) -> Result<()> {
        if self.is_child_alive()? {
            return Ok(());
        }
        self.step("start")?;
        if let Err(e) = self.start_postgres() {
            if matches!(e, Error::Interrupted) || self.is_child_alive()? {
                return Err(e);
            }
            self.start_without_certificate(e)?;
        }
        self.step("extensions")?;
        self.ensure_agent_database()?;
        self.ensure_extensions()
    }

    fn stop(&mut self) -> Result<()> {
        let Some(mut child) = self.child.take() else {
            return Ok(());
        };
        if child
            .try_wait()
            .map_err(Error::io("wait for postgres"))?
            .is_some()
        {
            return Ok(());
        }
        let started = Instant::now();
        let grace = self.settings.stop_grace;

        // The shutdown waits for the log to be archived: a push ends in time.
        backup::stop_by(
            &self.settings.run_dir,
            grace.saturating_sub(Duration::from_secs(5)).max(grace / 2),
        );

        // Little is left to write at the shutdown, within the grace period.
        self.step_unchecked("checkpoint");
        if let Err(e) = self.client().exec("CHECKPOINT", grace / 2) {
            log::info(&format!(
                "the checkpoint before the stop failed, the shutdown writes it: {e}"
            ));
        }

        // SIGINT is a fast shutdown: sessions are ended, so an open connection does not hold it up.
        self.step_unchecked("shutdown");
        Self::signal(&child, libc::SIGINT);
        let left = grace.saturating_sub(started.elapsed());
        let exited = Self::wait_exit(&mut child, left)?;
        if exited.is_some() {
            self.drain_log();
        }
        match exited {
            Some(st) if st.success() => {
                log::info("the engine shut down cleanly");
                Ok(())
            }
            Some(st) => Err(Error::Engine(format!(
                "postgres exited with {st} while stopping"
            ))),
            None => {
                log::info(
                    "the shutdown did not finish within the grace period: immediate shutdown, the next start recovers",
                );
                Self::signal(&child, libc::SIGQUIT);
                if Self::wait_exit(&mut child, Duration::from_secs(3))?.is_none() {
                    let _ = child.kill();
                    let _ = child.wait();
                }
                self.drain_log();
                Err(Error::Engine(
                    "the engine did not shut down within the grace period".into(),
                ))
            }
        }
    }

    fn apply_parameters(&mut self, parameters: &Parameters) -> Result<ApplyOutcome> {
        self.apply(parameters)
    }

    fn set_admin_hash(&mut self, hash: &ScramVerifier) -> Result<()> {
        self.set_admin(hash)
    }

    fn set_certificate(&mut self, certificate: &Certificate) -> Result<bool> {
        self.replace_certificate(certificate)
    }

    fn serves_certificate(&mut self, certificate: &Certificate) -> Option<bool> {
        self.serves(certificate)
    }

    fn measure(&mut self, timeout: Duration) -> Result<EngineReading> {
        self.statistics(timeout)
    }

    fn backup(
        &mut self,
        store: &Store,
        deadline: &mut Deadline,
    ) -> std::result::Result<BaseBackup, Failure> {
        self.base_backup(store, deadline)
    }

    fn restore(
        &mut self,
        target: &RestoreTarget,
        deadline: &mut Deadline,
    ) -> std::result::Result<(), Failure> {
        self.recover(target, deadline)
    }

    fn recover_for_test(
        &mut self,
        until: Option<&str>,
        deadline: &mut Deadline,
    ) -> std::result::Result<(), Failure> {
        self.recover_to_check(until, deadline)
    }

    fn check_restored(
        &mut self,
        expected: &Expected,
        data_until: &mut Option<String>,
        deadline: &mut Deadline,
        checked: &mut dyn FnMut(),
    ) -> std::result::Result<(), Failure> {
        self.check(expected, data_until, deadline, checked)
    }

    fn status(&mut self) -> Result<Status> {
        let stopped = Status {
            state: RunState::Stopped,
            version: None,
            role: None,
            log_position: None,
            in_sync: None,
            pending_restart: Vec::new(),
        };
        match self.client().ready() {
            Readiness::Down if !self.postmaster_runs()? => Ok(stopped),
            Readiness::Down | Readiness::Starting => Ok(Status {
                state: RunState::Starting,
                ..stopped
            }),
            Readiness::Ready => {
                let rows = self.client().rows(
                    "SELECT pg_is_in_recovery(), \
                            CASE WHEN pg_is_in_recovery() THEN pg_last_wal_replay_lsn() ELSE pg_current_wal_lsn() END, \
                            current_setting('server_version'), \
                            (NOT pg_is_in_recovery()) OR coalesce(pg_last_wal_receive_lsn() = pg_last_wal_replay_lsn(), false)",
                    SQL_TIMEOUT,
                )?;
                let row = rows
                    .first()
                    .ok_or_else(|| Error::Engine("the status query returned nothing".into()))?;
                let pending = self.client().rows(
                    "SELECT name FROM pg_settings WHERE pending_restart ORDER BY name",
                    SQL_TIMEOUT,
                )?;
                Ok(Status {
                    state: RunState::Running,
                    // Without the package's suffix: "18.7 (Debian 18.7-1...)".
                    version: row[2].split_whitespace().next().map(str::to_owned),
                    role: Some(if row[0] == "t" {
                        Role::Standby
                    } else {
                        Role::Primary
                    }),
                    log_position: Some(row[1].clone()),
                    in_sync: Some(row[3] == "t"),
                    pending_restart: pending.into_iter().map(|r| r[0].clone()).collect(),
                })
            }
        }
    }
}

impl PostgresEngine {
    /// A step mark during a stop: a stop must go on when it is asked for again.
    fn step_unchecked(&self, name: &str) {
        log::step(name);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_refusal_is_the_message_alone() {
        let stderr = "2026-01-01 00:00:00 UTC [7] LOG:  skipping missing file\n\
                      2026-01-01 00:00:00 UTC [7] FATAL:  invalid value\n";
        assert_eq!(refusal(stderr), "invalid value");
        assert_eq!(refusal("postgres: oh no\n"), "postgres: oh no");
    }

    #[test]
    fn a_refusal_names_the_parameter_and_not_its_value() {
        let parameters: Parameters = [("work_mem".into(), "hunter2".into())].into();
        let said = without_values(
            r#"engine: invalid value for parameter "work_mem": "hunter2""#,
            &parameters,
        );
        assert_eq!(said, "the engine refuses the parameter work_mem");
        let said = without_values("engine: something about hunter2", &parameters);
        assert!(!said.contains("hunter2"), "{said}");
    }

    #[test]
    fn the_allowlist_is_read() {
        let names: Vec<&str> = allowlisted_extensions().collect();
        for must in ["vector", "postgis", "uuid-ossp", "plpgsql"] {
            assert!(names.contains(&must), "{must}");
        }
        assert!(names.iter().all(|n| {
            n.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-'))
        }));
    }

    #[test]
    fn the_agents_and_the_engines_extensions_are_not_the_admins() {
        let privileged = privileged_extensions();
        assert!(privileged.contains(&"vector"));
        for kept in ["pg_stat_statements", "plpgsql"] {
            assert!(!privileged.contains(&kept), "{kept}");
        }
    }

    #[test]
    fn admin_names() {
        assert!(validate_admin_user("app_owner").is_ok());
        assert!(validate_admin_user(&"a".repeat(63)).is_ok());
        for bad in [
            "",
            "postgres",
            "public",
            "none",
            "pg_monitor",
            "origin_extensions",
            "a$do$b",
            "a\nb",
            &"a".repeat(64),
        ] {
            assert!(validate_admin_user(bad).is_err(), "{bad:?}");
        }
    }
}
