//! A restored base backup made this database's own: the source's log replayed to
//! the target, the source's configuration and the administrator's password gone,
//! and, last, the rename that makes it the cluster.
//!
//! ```text
//! <data root>/<major>/restore/data/    the fetched backup, in recovery
//! <data root>/<major>/restore/...      what is known of it
//! ```

use super::client::{Client, Readiness, quote_literal};
use super::{
    EXTENSIONS_ROLE, Output, PostgresEngine, SQL_TIMEOUT, agent_program, defaults, lockfile,
    params, validate_admin_user,
};
use crate::backup::{self, Reason};
use crate::engine::{Call, Deadline, RestoreTarget};
use crate::error::{Error, Result};
use crate::files;
use crate::log;
use crate::settings::Settings;
use crate::walg::Failure;
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

/// The file in a cluster that says which restore made it.
pub const MARKER: &str = "origin-restore.json";
/// How long the engine may take to stop after the recovery: its checkpoint
/// writes what was replayed.
const STOP_TIMEOUT: Duration = Duration::from_secs(600);
/// What is left of that once the agent is asked to stop.
const STOP_TIMEOUT_AT_A_STOP: Duration = Duration::from_secs(15);

/// What the source's control file records of its settings, under the names of
/// the parameters: with less the engine does not replay its log.
const RECORDED: &[(&str, &str)] = &[
    ("max_connections", "max_connections setting"),
    ("max_worker_processes", "max_worker_processes setting"),
    ("max_wal_senders", "max_wal_senders setting"),
    ("max_prepared_transactions", "max_prepared_xacts setting"),
    ("max_locks_per_transaction", "max_locks_per_xact setting"),
    ("track_commit_timestamp", "track_commit_timestamp setting"),
    ("wal_level", "wal_level setting"),
];

#[derive(Serialize, Deserialize)]
struct Marker {
    id: String,
}

/// Where the output of an engine on restored data goes.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum EngineOutput {
    /// To the agent's log: the data is the new database's.
    PassedOn,
    /// Nowhere: a test's, which can quote the data it restored.
    Withheld,
}

/// The directory of the restore on the volume, beside the data directory.
pub struct RestoreDir(PathBuf);

impl RestoreDir {
    pub fn of(settings: &Settings) -> Self {
        RestoreDir(
            settings
                .data_root
                .join(settings.major.to_string())
                .join("restore"),
        )
    }

    pub fn data(&self) -> PathBuf {
        self.0.join("data")
    }

    /// What says that `data` is a complete fetch, and of what.
    pub fn state(&self) -> PathBuf {
        self.0.join("state.json")
    }

    /// Where the log comes from.
    pub fn source(&self) -> PathBuf {
        self.0.join("source.json")
    }

    pub fn fetched(&self) -> PathBuf {
        self.0.join("fetched")
    }

    pub fn reason(&self) -> PathBuf {
        self.0.join("reason")
    }

    /// The `backup.json` of the backup that was fetched.
    pub fn record(&self) -> PathBuf {
        self.0.join("backup.json")
    }

    /// The recovery has been begun.
    pub fn recovering(&self) -> PathBuf {
        self.0.join("recovering")
    }

    /// The recovery has ended, at its target.
    pub fn recovered(&self) -> PathBuf {
        self.0.join("recovered")
    }

    pub fn exists(&self) -> bool {
        self.0.exists()
    }

    /// Removes all of it.
    pub fn clear(&self) -> Result<()> {
        // First what says that the rest is whole.
        for file in [self.state(), self.recovering(), self.recovered()] {
            match fs::remove_file(&file) {
                Err(e) if e.kind() != ErrorKind::NotFound => {
                    return Err(Error::io(format!("remove {}", file.display()))(e));
                }
                _ => {}
            }
        }
        match fs::remove_dir_all(&self.0) {
            Err(e) if e.kind() != ErrorKind::NotFound => {
                Err(Error::io(format!("remove {}", self.0.display()))(e))
            }
            _ => Ok(()),
        }
    }

    /// Makes the empty directory a backup is fetched into.
    pub fn create(&self) -> Result<()> {
        let data = self.data();
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&data)
            .map_err(Error::io(format!("create {}", data.display())))
    }

    /// Checks what was fetched, and drops what says that another restore made
    /// the source.
    pub fn take_over(&self, major: u32) -> Result<()> {
        let data = self.data();
        let version = data.join("PG_VERSION");
        let found = fs::read_to_string(&version)
            .map_err(Error::io(format!("read {}", version.display())))?;
        if found.trim() != major.to_string() {
            return Err(Error::Invalid(
                "the fetched cluster is of another version".into(),
            ));
        }
        fs::set_permissions(&data, fs::Permissions::from_mode(0o700))
            .map_err(Error::io("set the fetched cluster's permissions"))?;
        remove_if_there(&data.join(MARKER))
    }
}

fn remove_if_there(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != ErrorKind::NotFound => {
            Err(Error::io(format!("remove {}", path.display()))(e))
        }
        _ => Ok(()),
    }
}

fn internal(e: impl std::fmt::Display) -> Failure {
    Failure::new(Reason::Internal, e.to_string())
}

impl PostgresEngine {
    pub fn restore_dir(&self) -> RestoreDir {
        RestoreDir::of(&self.settings)
    }

    /// The restore that made the cluster.
    pub fn restored_by(&self) -> Option<String> {
        let text = fs::read(self.data_dir().join(MARKER)).ok()?;
        serde_json::from_slice::<Marker>(&text).ok().map(|m| m.id)
    }

    /// The socket of the engine in recovery: not the one the agent and the
    /// reports ask at.
    pub(super) fn recovery_socket_dir(&self) -> PathBuf {
        self.settings.run_dir.join("restore")
    }

    pub(super) fn recovery_client(&self) -> Client {
        Client {
            socket_dir: self.recovery_socket_dir(),
            data_dir: self.restore_dir().data(),
            ..self.client()
        }
    }

    /// Steps 4 to 6 of a restore, on the fetched backup. The engine listens on a
    /// local socket alone and archives nothing.
    pub(super) fn recover(
        &mut self,
        target: &RestoreTarget,
        deadline: &mut Deadline,
    ) -> std::result::Result<(), Failure> {
        let output = EngineOutput::PassedOn;
        self.replay(target.until.as_deref(), &[], output, deadline, |engine| {
            engine.make_own(target.admin.as_deref()).map_err(internal)?;
            log::step("restore-own");
            Ok(())
        })?;
        self.commit_restore(&target.id).map_err(internal)
    }

    /// Replays the log of the fetched backup to `until`, or to its end, in an
    /// engine with `quiet` settings, does `at_end` in it and stops it cleanly.
    pub(super) fn replay(
        &mut self,
        until: Option<&str>,
        quiet: &[(&str, &str)],
        engine_output: EngineOutput,
        deadline: &mut Deadline,
        at_end: impl FnOnce(&Self) -> std::result::Result<(), Failure>,
    ) -> std::result::Result<(), Failure> {
        let dir = self.restore_dir();
        let data = dir.data();
        let ended = dir.recovered().exists();
        let signal = data.join("recovery.signal");
        // The engine removes it shortly before the recovery has ended: without
        // it and without the end, what is there may replay past the target.
        if !ended && dir.recovering().exists() && !signal.exists() {
            dir.clear().map_err(internal)?;
            return Err(internal(
                "the recovery was cut short at its end: it begins again",
            ));
        }
        let mut settings: Vec<(&str, String)> = vec![
            ("restore_command", restore_command()),
            // There is always a target: the source's log goes on past it.
            ("recovery_target_action", "promote".into()),
            ("recovery_target_timeline", "latest".into()),
            match until {
                Some(until) => ("recovery_target_time", target_time(until)),
                None => ("recovery_target", "immediate".into()),
            },
        ];
        settings.extend(quiet.iter().map(|(name, value)| (*name, (*value).into())));
        self.write_restored_configuration(settings)
            .map_err(internal)?;
        if !ended {
            fs::write(&signal, "").map_err(internal)?;
            files::write_atomic(&dir.recovering(), "").map_err(internal)?;
        }
        log::step("restore-recover");
        let (mut child, output) = self.start_restored(engine_output).map_err(internal)?;
        let recovered = self
            .await_recovery(&mut child, &output, until, deadline)
            .and_then(|()| {
                files::write_atomic(&dir.recovered(), "").map_err(internal)?;
                log::step("restore-recovered");
                at_end(self)
            });
        let stopped = stop_restored(&mut child, &self.interrupt);
        output.drain();
        recovered?;
        if !stopped {
            return Err(Failure::new(
                Reason::EngineUnavailable,
                "the engine did not stop cleanly after the recovery",
            ));
        }
        Ok(())
    }

    /// The source's configuration, replaced whole: a restored engine's own,
    /// with `further` settings.
    pub(super) fn write_restored_configuration(&self, further: Vec<(&str, String)>) -> Result<()> {
        let data = self.restore_dir().data();
        let socket = self.recovery_socket_dir();
        // The lock of a socket that was killed with its engine names a process
        // id that another may have by now.
        match fs::remove_dir_all(&socket) {
            Err(e) if e.kind() != ErrorKind::NotFound => {
                return Err(Error::io(format!("remove {}", socket.display()))(e));
            }
            _ => {}
        }
        fs::create_dir_all(&socket)
            .and_then(|()| fs::set_permissions(&socket, fs::Permissions::from_mode(0o700)))
            .map_err(Error::io(format!("create {}", socket.display())))?;
        for name in ["conf.d", "pg_log"] {
            match fs::remove_dir_all(data.join(name)) {
                Err(e) if e.kind() != ErrorKind::NotFound => {
                    return Err(Error::io("remove the source's configuration")(e));
                }
                _ => {}
            }
        }
        remove_if_there(&data.join("standby.signal"))?;
        // The source's own, or what a recovery that was killed left.
        lockfile::clear_stale(&data, &socket, &self.interrupt)?;

        let mut settings: Vec<(&str, String)> = vec![
            ("listen_addresses", String::new()),
            (
                "unix_socket_directories",
                socket.to_string_lossy().into_owned(),
            ),
            ("dynamic_shared_memory_type", "mmap".into()),
            ("hot_standby", "off".into()),
            ("archive_mode", "off".into()),
            ("ssl", "off".into()),
            ("logging_collector", "off".into()),
            ("log_destination", "stderr".into()),
            ("lc_messages", "C".into()),
            ("log_min_error_statement", "panic".into()),
            ("log_error_verbosity", "terse".into()),
        ];
        settings.extend(further);
        settings.extend(
            defaults::derive(self.instance)
                .into_iter()
                .filter(|(name, _)| *name == "shared_buffers"),
        );
        let mut text = String::from("# Written by origin-database-agent for a restore.\n");
        for (name, value) in settings {
            text.push_str(&format!("{name} = {}\n", params::quote(&value)));
        }
        // Last, so that nothing above is less than the source had.
        for (name, value) in self.recorded_settings(&data)? {
            text.push_str(&format!("{name} = {}\n", params::quote(&value)));
        }
        files::write_atomic(&data.join("postgresql.conf"), &text)?;
        files::write_atomic(&data.join("postgresql.auto.conf"), "")?;
        files::write_atomic(&data.join("pg_hba.conf"), "local all postgres peer\n")?;
        files::write_atomic(&data.join("pg_ident.conf"), "# Not used.\n")
    }

    fn recorded_settings(&self, data: &Path) -> Result<Vec<(&'static str, String)>> {
        let mut cmd = self.client().command("pg_controldata");
        cmd.arg("-D").arg(data);
        let out = crate::proc::run(cmd, None, Duration::from_secs(30))?;
        let found = recorded(&out.stdout);
        if !out.status.success() || found.len() != RECORDED.len() {
            return Err(Error::Engine(
                "the control file of the fetched cluster cannot be read".into(),
            ));
        }
        Ok(found)
    }

    pub(super) fn start_restored(&self, output: EngineOutput) -> Result<(Child, Output)> {
        let mut cmd = self.recovery_client().engine_command();
        cmd.arg("-D")
            .arg(self.restore_dir().data())
            .stdin(Stdio::null())
            .stderr(Stdio::piped());
        if output == EngineOutput::Withheld {
            cmd.stdout(Stdio::null());
        }
        // The restore command is the agent's, and reads the same settings.
        cmd.envs(self.settings.environment());
        let data = self.restore_dir().data();
        let mut lock = lockfile::DataLock::acquire(&data, &self.interrupt)?;
        lock.clear_stale(&data, &self.recovery_socket_dir())?;
        lock.inherit_into(&mut cmd);
        backup::resume(&self.settings.run_dir)?;
        let mut child = cmd.spawn().map_err(Error::io("start postgres"))?;
        let log = child
            .stderr
            .take()
            .ok_or_else(|| Error::Engine("the engine has no log".into()))?;
        let read = match output {
            EngineOutput::PassedOn => Output::forward,
            EngineOutput::Withheld => Output::withhold,
        };
        Ok((child, read(log, self.failed_logins.clone())))
    }

    /// Returns once the recovery has ended: without hot standby the engine takes
    /// no connection before that.
    fn await_recovery(
        &self,
        child: &mut Child,
        output: &Output,
        until: Option<&str>,
        deadline: &mut Deadline,
    ) -> std::result::Result<(), Failure> {
        let client = self.recovery_client();
        loop {
            if !matches!(child.try_wait(), Ok(None)) {
                output.drain();
                return Err(match (output.target_missed(), until) {
                    (true, Some(_)) => Failure::new(
                        Reason::TargetUnreachable,
                        "the archived log does not reach until",
                    ),
                    (true, None) => Failure::new(
                        Reason::LogMissing,
                        "the archived log does not reach the backup's end",
                    ),
                    (false, _) => Failure::new(
                        Reason::EngineUnavailable,
                        "the engine stopped during the recovery",
                    ),
                });
            }
            if client.ready() == Readiness::Ready {
                return Ok(());
            }
            if deadline(Call::BaseBackup) <= Instant::now() {
                return Err(Failure::new(
                    Reason::StorageUnreachable,
                    "the recovery did not end in time",
                ));
            }
            thread::sleep(Duration::from_millis(100));
        }
    }

    /// Removes the source's password of the administrator, so that it never
    /// opens this database: of every member of the role the agent gives its
    /// administrator, whatever its name.
    fn make_own(&self, admin: Option<&str>) -> Result<()> {
        let client = self.recovery_client();
        let named = admin
            .filter(|name| validate_admin_user(name).is_ok())
            .map_or_else(|| "NULL".to_owned(), quote_literal);
        let sql = format!(
            "DO $do$ DECLARE r name; BEGIN FOR r IN \
               SELECT m.rolname FROM pg_auth_members a \
                 JOIN pg_roles g ON g.oid = a.roleid JOIN pg_roles m ON m.oid = a.member \
                 WHERE g.rolname = {group} AND NOT m.rolsuper \
               UNION SELECT rolname FROM pg_roles WHERE rolname = {named} AND NOT rolsuper \
             LOOP EXECUTE format('ALTER ROLE %I PASSWORD NULL', r); END LOOP; END $do$;",
            group = quote_literal(EXTENSIONS_ROLE),
        );
        client.exec_in(client.database(), &sql, false, SQL_TIMEOUT)?;
        Ok(())
    }

    /// Writes down that the restore is done, and renames the cluster into place.
    fn commit_restore(&self, id: &str) -> Result<()> {
        let dir = self.restore_dir();
        let data = dir.data();
        // The history of the timeline the recovery began, which the new
        // database's archive needs: the engine archived nothing when it was made.
        let wal = data.join("pg_wal");
        let newest = fs::read_dir(&wal)
            .map_err(Error::io("read the fetched cluster's log"))?
            .flatten()
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|name| name.ends_with(".history"))
            .max();
        if let Some(history) = newest {
            files::write_atomic(
                &wal.join("archive_status").join(format!("{history}.ready")),
                "",
            )?;
        }
        let marker = Marker { id: id.to_owned() };
        let marker = serde_json::to_string(&marker).expect("plain data");
        files::write_atomic(&data.join(MARKER), &marker)?;
        files::sync_filesystem(&data).map_err(Error::io("sync the volume"))?;
        log::step("restore-commit");
        let into = self.data_dir();
        fs::rename(&data, &into).map_err(Error::io(format!(
            "rename {} to {}",
            data.display(),
            into.display()
        )))?;
        files::sync_dir(&self.version_dir())
            .map_err(Error::io("sync the data directory's parent"))?;
        log::step("restore-committed");
        dir.clear()
    }
}

/// A fast shutdown; `false` when it was not clean.
pub(super) fn stop_restored(child: &mut Child, stopping: &AtomicBool) -> bool {
    match child.try_wait() {
        Ok(None) => {}
        _ => return false,
    }
    PostgresEngine::signal(child, libc::SIGINT);
    let mut limit = Instant::now() + STOP_TIMEOUT;
    loop {
        if stopping.load(Ordering::SeqCst) {
            limit = limit.min(Instant::now() + STOP_TIMEOUT_AT_A_STOP);
        }
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) if Instant::now() < limit => thread::sleep(Duration::from_millis(50)),
            _ => break,
        }
    }
    PostgresEngine::signal(child, libc::SIGQUIT);
    if !matches!(
        PostgresEngine::wait_exit(child, Duration::from_secs(3)),
        Ok(Some(_))
    ) {
        let _ = child.kill();
        let _ = child.wait();
    }
    false
}

fn restore_command() -> String {
    format!(
        "\"{}\" restore-segment \"%f\" \"%p\"",
        agent_program().replace('%', "%%")
    )
}

/// The service's time, which is in UTC, as the engine reads it in its
/// configuration: there it knows no name of a time zone, `Z` neither.
fn target_time(until: &str) -> String {
    let time = until
        .strip_suffix('Z')
        .or_else(|| until.strip_suffix("+00:00"))
        .unwrap_or(until);
    format!("{}+00", time.replacen('T', " ", 1))
}

/// The settings of `pg_controldata`'s answer, under the parameters' names.
fn recorded(controldata: &str) -> Vec<(&'static str, String)> {
    RECORDED
        .iter()
        .filter_map(|(name, label)| {
            let value = controldata
                .lines()
                .find_map(|line| line.strip_prefix(label)?.strip_prefix(':'))?;
            Some((*name, value.trim().to_owned()))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_target_time_is_written_with_its_offset() {
        for (until, written) in [
            ("2026-12-29T09:30:00Z", "2026-12-29 09:30:00+00"),
            ("2026-12-29T09:30:00.25+00:00", "2026-12-29 09:30:00.25+00"),
        ] {
            assert_eq!(target_time(until), written);
        }
    }

    #[test]
    fn the_sources_settings_are_read_from_its_control_file() {
        let text = "pg_control version number:            1800\n\
                    wal_level setting:                    replica\n\
                    max_connections setting:              250\n\
                    max_worker_processes setting:         8\n\
                    max_wal_senders setting:              10\n\
                    max_prepared_xacts setting:           0\n\
                    max_locks_per_xact setting:           64\n\
                    track_commit_timestamp setting:       off\n";
        let found = recorded(text);
        assert_eq!(found.len(), RECORDED.len());
        assert_eq!(found[0], ("max_connections", "250".to_owned()));
        assert_eq!(found[5], ("track_commit_timestamp", "off".to_owned()));
    }
}
