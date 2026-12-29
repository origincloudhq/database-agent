//! The agent's connection to the engine: `psql` as the superuser, over the
//! container's local socket, with the SQL on its standard input.
//!
//! What the agent sends never reaches a log or a statistics view, even a
//! password verifier: nothing its sessions do is written to the server's log,
//! and they are not in the activity view or `pg_stat_statements`. The agent
//! reports their errors itself. The customer's settings that would stop them
//! working (read-only transactions, timeouts) do not apply to them.

use crate::error::{Error, Result};
use crate::proc;
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};

/// The database of the agent's own, where its sessions and the backup's are.
pub const AGENT_DATABASE: &str = "origin_agent";

const FIELD: char = '\u{1f}';
const RECORD: char = '\u{1e}';

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Readiness {
    Ready,
    /// Starting up or in recovery.
    Starting,
    Down,
}

#[derive(Clone)]
pub struct Client {
    pub bin_dir: PathBuf,
    pub socket_dir: PathBuf,
    pub home: PathBuf,
    /// The cluster's data directory.
    pub data_dir: PathBuf,
    /// Settings of its sessions beside the agent's usual ones, each `-c a=b`.
    pub options: &'static str,
}

impl Client {
    pub fn command(&self, program: &str) -> Command {
        let mut cmd = Command::new(self.bin_dir.join(program));
        cmd.env_clear()
            .env(
                "PATH",
                format!("{}:/usr/local/bin:/usr/bin:/bin", self.bin_dir.display()),
            )
            .env("LANG", "C.UTF-8")
            .env("HOME", &self.home)
            .current_dir(&self.home);
        cmd
    }

    /// As `command`, working in the data directory: the engine's processes
    /// are found there.
    pub fn engine_command(&self) -> Command {
        let mut cmd = self.command("postgres");
        cmd.current_dir(&self.data_dir);
        cmd
    }

    /// The file that says that the cluster has the agent's database.
    pub fn agent_database_marker(&self) -> PathBuf {
        self.data_dir.join("origin-agent-database")
    }

    /// Where the agent's sessions are. A cluster that lacks the agent's
    /// database gets it at its start, before the run begins.
    pub fn database(&self) -> &'static str {
        if self.agent_database_marker().exists() {
            AGENT_DATABASE
        } else {
            "postgres"
        }
    }

    pub fn ready(&self) -> Readiness {
        let mut cmd = self.command("pg_isready");
        cmd.args(["-q", "-h"]).arg(&self.socket_dir).args([
            "-U",
            "postgres",
            "-d",
            self.database(),
        ]);
        match proc::run(cmd, None, Duration::from_secs(10)).map(|o| o.status.code()) {
            Ok(Some(0)) => Readiness::Ready,
            Ok(Some(1)) => Readiness::Starting,
            _ => Readiness::Down,
        }
    }

    /// Runs `sql` in `database`. When it fails, the error holds psql's first
    /// line, unless `secret`: then the SQL holds a secret and nothing of
    /// psql's text is kept.
    pub fn exec_in(
        &self,
        database: &str,
        sql: &str,
        secret: bool,
        timeout: Duration,
    ) -> Result<String> {
        let out = proc::run(self.psql(database), Some(sql.as_bytes()), timeout)?;
        answer(out, secret)
    }

    /// As `exec_in`, in a database whose name is anyone's choice and until the
    /// time `deadline` gives, which is asked again while it runs. `None` when
    /// it ran out. The rows are split into fields, so no value asked for may
    /// hold a name as it is.
    pub fn rows_until(
        &self,
        database: &[u8],
        sql: &str,
        deadline: &mut dyn FnMut() -> Instant,
    ) -> Result<Option<Vec<Vec<String>>>> {
        // As a connection string: `psql` would take a name with `=` for one.
        let mut connection = b"dbname='".to_vec();
        for &byte in database {
            if matches!(byte, b'\\' | b'\'') {
                connection.push(b'\\');
            }
            connection.push(byte);
        }
        connection.push(b'\'');
        let psql = self.psql(OsStr::from_bytes(&connection));
        proc::run_group_with_input(psql, Some(sql.as_bytes()), deadline)?
            .map(|out| answer(out, false).map(|text| split(&text)))
            .transpose()
    }

    /// `psql` with the agent's settings, reading its SQL from its standard input.
    fn psql(&self, database: impl AsRef<OsStr>) -> Command {
        let mut cmd = self.command("psql");
        cmd.args([
            "-X",
            "-q",
            "-A",
            "-t",
            "-v",
            "ON_ERROR_STOP=1",
            "-v",
            "VERBOSITY=terse",
        ])
        .args(["-F", &FIELD.to_string(), "-R", &RECORD.to_string()])
        .arg("-h")
        .arg(&self.socket_dir)
        .args(["-U", "postgres", "-f", "-", "-d"])
        .arg(database)
        .env("PGCONNECT_TIMEOUT", "5")
        .env(
            "PGOPTIONS",
            [
                // Nothing from these sessions reaches the server's log...
                "-c log_min_messages=panic",
                "-c log_min_error_statement=panic",
                // ...and what would write a statement there is off as well.
                "-c log_statement=none",
                "-c log_transaction_sample_rate=0",
                "-c debug_print_parse=off",
                "-c debug_print_rewritten=off",
                "-c debug_print_plan=off",
                "-c log_min_duration_statement=-1",
                "-c log_min_duration_sample=-1",
                "-c track_activities=off",
                "-c pg_stat_statements.track=none",
                // The customer's settings must not stop the agent's own work.
                "-c default_transaction_read_only=off",
                // The backslash keeps the value's space in one option.
                "-c default_transaction_isolation=read\\ committed",
                "-c statement_timeout=0",
                "-c lock_timeout=0",
                "-c transaction_timeout=0",
                "-c idle_in_transaction_session_timeout=0",
                "-c idle_session_timeout=0",
                "-c search_path=public",
                "-c standard_conforming_strings=on",
                "-c application_name=origin-database-agent",
                self.options,
            ]
            .join(" "),
        );
        cmd
    }

    pub fn exec(&self, sql: &str, timeout: Duration) -> Result<String> {
        self.exec_in(self.database(), sql, false, timeout)
    }

    /// Runs a query and splits its rows into fields.
    pub fn rows(&self, sql: &str, timeout: Duration) -> Result<Vec<Vec<String>>> {
        self.exec(sql, timeout).map(|out| split(&out))
    }
}

/// What `psql` printed, or why it failed.
fn answer(out: proc::Output, secret: bool) -> Result<String> {
    if out.status.success() {
        return Ok(out.stdout);
    }
    if secret {
        return Err(Error::Engine(
            "the engine refused the statement; its text is not logged because it holds a secret"
                .into(),
        ));
    }
    let first = out
        .stderr
        .lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("psql failed without a message");
    Err(Error::Engine(first.trim().to_owned()))
}

fn split(out: &str) -> Vec<Vec<String>> {
    let out = out.trim_end_matches('\n');
    if out.is_empty() {
        return Vec::new();
    }
    out.split(RECORD)
        .map(|r| r.split(FIELD).map(str::to_owned).collect())
        .collect()
}

/// `name` as an identifier of SQL.
pub fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// `value` as a string literal of SQL (with `standard_conforming_strings`, which is the default).
pub fn quote_literal(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quoting() {
        assert_eq!(quote_ident("ad\"min"), "\"ad\"\"min\"");
        assert_eq!(quote_literal("it's"), "'it''s'");
    }
}
