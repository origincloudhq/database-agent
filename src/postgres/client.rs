//! The agent's connection to the engine: `psql` as the superuser, over the
//! container's local socket, with the SQL on its standard input.
//!
//! What the agent sends never reaches a log or a statistics view, even a
//! password verifier: its sessions turn off statement logging, the logging of
//! a failed statement, the activity view and `pg_stat_statements`.

use crate::error::{Error, Result};
use crate::proc;
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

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

    pub fn ready(&self) -> Readiness {
        let mut cmd = self.command("pg_isready");
        cmd.args(["-q", "-h"])
            .arg(&self.socket_dir)
            .args(["-U", "postgres", "-d", "postgres"]);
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
        .args(["-U", "postgres", "-d", database, "-f", "-"])
        .env("PGCONNECT_TIMEOUT", "5")
        .env(
            "PGOPTIONS",
            [
                "-c log_statement=none",
                "-c log_min_error_statement=panic",
                "-c log_min_duration_statement=-1",
                "-c log_min_duration_sample=-1",
                "-c track_activities=off",
                "-c pg_stat_statements.track=none",
                "-c application_name=origin-database-agent",
            ]
            .join(" "),
        );
        let out = proc::run(cmd, Some(sql.as_bytes()), timeout)?;
        if out.status.success() {
            return Ok(out.stdout);
        }
        if secret {
            return Err(Error::Engine("the engine refused the statement; its text is not logged because it holds a secret".into()));
        }
        let first = out
            .stderr
            .lines()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("psql failed without a message");
        Err(Error::Engine(first.trim().to_owned()))
    }

    pub fn exec(&self, sql: &str, timeout: Duration) -> Result<String> {
        self.exec_in("postgres", sql, false, timeout)
    }

    /// Runs a query and splits its rows into fields.
    pub fn rows(&self, sql: &str, timeout: Duration) -> Result<Vec<Vec<String>>> {
        let out = self.exec(sql, timeout)?;
        let out = out.trim_end_matches('\n');
        if out.is_empty() {
            return Ok(Vec::new());
        }
        Ok(out
            .split(RECORD)
            .map(|r| r.split(FIELD).map(str::to_owned).collect())
            .collect())
    }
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
