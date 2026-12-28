//! WAL-G, the backup tool. Every call is bounded and its failure reported: left
//! alone, WAL-G retries without a word where it cannot reach its storage. A call
//! leaves no process behind.

use crate::backup::{Location, Reason};
use crate::config::{BackupConfig, Config};
use crate::error::{Error, Result};
use crate::proc;
use crate::settings::Settings;
use std::fmt;
use std::fs;
use std::process::Command;
use std::time::Instant;

/// The object the start-up check uploads, under the backup location.
const CHECK_OBJECT: &str = "origin-database-agent/start-up-check";

/// Uploads one small object to the backup location.
pub fn check(settings: &Settings, backup: &BackupConfig) -> Result<()> {
    let file = settings.run_dir.join("start-up-check");
    fs::write(&file, "origin-database-agent\n")
        .map_err(Error::io(format!("write {}", file.display())))?;
    let mut cmd = command(settings, backup)?;
    cmd.args(["st", "put", "-f", "--no-compress"])
        .arg(&file)
        .arg(CHECK_OBJECT);
    run(settings, backup, cmd)
}

/// A failed call at the backup location. It holds nothing of WAL-G's text,
/// which names the bucket.
#[derive(Debug)]
pub struct Failure {
    pub reason: Reason,
    /// What the log says beside the reason.
    detail: String,
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} ({})", self.reason, self.detail)
    }
}

/// Archives the segment or history file `file` under `log/`. One that is there
/// with the same content counts as archived; one with other content is never
/// overwritten.
pub fn push_segment(
    settings: &Settings,
    config: &Config,
    location: &Location,
    file: &str,
    deadline: &mut dyn FnMut() -> Instant,
) -> std::result::Result<(), Failure> {
    let mut cmd = log_command(settings, config, location);
    cmd.args(["wal-push", file]);
    call(cmd, deadline).map(drop)
}

/// Whether `log/` holds anything.
pub fn log_holds_something(
    settings: &Settings,
    config: &Config,
    location: &Location,
    deadline: &mut dyn FnMut() -> Instant,
) -> std::result::Result<bool, Failure> {
    let mut cmd = log_command(settings, config, location);
    cmd.args(["st", "ls"]);
    // A heading, then a line for each object and directory.
    call(cmd, deadline).map(|listing| {
        listing
            .lines()
            .any(|line| line.starts_with("obj ") || line.starts_with("dir "))
    })
}

/// WAL-G at the location's `log/`. It gets no credential: it asks the metadata
/// service for the instance's own.
fn log_command(settings: &Settings, config: &Config, location: &Location) -> Command {
    let mut cmd = bare_command(settings);
    cmd.env("WALG_S3_PREFIX", format!("s3://{}/log", location.bucket))
        .env("AWS_ENDPOINT", &location.endpoint)
        .env("AWS_REGION", &location.region)
        .env("AWS_S3_FORCE_PATH_STYLE", "true")
        // Object storage that is S3's in the rest need not take the SDK's
        // checksums, which change what is uploaded.
        .env("AWS_REQUEST_CHECKSUM_CALCULATION", "when_required")
        .env("AWS_RESPONSE_CHECKSUM_VALIDATION", "when_required")
        // Little of the bounded time goes into repeats: the failure says why.
        .env("S3_MAX_RETRIES", "2")
        .env("WALG_PREVENT_WAL_OVERWRITE", "true")
        // Only the file the engine asks for: its own marks say what is
        // archived.
        .env("WALG_UPLOAD_CONCURRENCY", "1")
        .env("TOTAL_BG_UPLOADED_LIMIT", "0");
    if let Some(service) = &config.service {
        cmd.env(
            "AWS_EC2_METADATA_SERVICE_ENDPOINT",
            &service.metadata_endpoint,
        );
    }
    // The trusted certificates, where they are not the system's.
    if let Some(file) = std::env::var_os("SSL_CERT_FILE") {
        cmd.env("SSL_CERT_FILE", file);
    }
    cmd
}

/// Runs a call at the location and returns what it printed.
fn call(
    cmd: Command,
    deadline: &mut dyn FnMut() -> Instant,
) -> std::result::Result<String, Failure> {
    let failure = |reason, detail: String| Failure { reason, detail };
    match proc::run_group(cmd, deadline) {
        Ok(Some(out)) if out.status.success() => Ok(out.stdout),
        Ok(Some(out)) => Err(failure(
            reason_of(&out.stderr),
            format!("wal-g ended with {}", out.status),
        )),
        Ok(None) => Err(failure(
            Reason::StorageUnreachable,
            "wal-g did not finish in time".into(),
        )),
        Err(e) => Err(failure(Reason::Internal, e.to_string())),
    }
}

/// What WAL-G's message says went wrong.
fn reason_of(stderr: &str) -> Reason {
    let says = |texts: &[&str]| texts.iter().any(|text| stderr.contains(text));
    if says(&["already archived, contents differ"]) {
        Reason::LogConflict
    } else if says(&[
        "StatusCode: 403",
        // The metadata service gave none.
        "failed to refresh cached credentials",
        "get credentials",
    ]) {
        Reason::StorageRefused
    } else if says(&["request send failed", "StatusCode: 0", "StatusCode: 5"]) {
        Reason::StorageUnreachable
    } else {
        Reason::Internal
    }
}

/// WAL-G and nothing of the agent's environment.
fn bare_command(settings: &Settings) -> Command {
    let mut cmd = Command::new(&settings.walg);
    cmd.env_clear()
        .env("PATH", "/usr/local/bin:/usr/bin:/bin")
        .env("HOME", &settings.data_root);
    cmd
}

/// WAL-G with the configuration file's backup settings.
fn command(settings: &Settings, backup: &BackupConfig) -> Result<Command> {
    let prefix = if backup.location.starts_with("s3://") {
        "WALG_S3_PREFIX"
    } else if backup.location.starts_with('/') {
        "WALG_FILE_PREFIX"
    } else {
        return Err(Error::Config(
            "the backup location is neither an s3:// URL nor an absolute path".into(),
        ));
    };
    let mut cmd = bare_command(settings);
    cmd
        // A backup's sessions are in the agent's database, so that they are in
        // none of the customer's counts.
        .env("PGDATABASE", crate::postgres::AGENT_DATABASE)
        .envs(&backup.environment)
        .env(prefix, &backup.location);
    Ok(cmd)
}

fn run(settings: &Settings, backup: &BackupConfig, cmd: Command) -> Result<()> {
    let deadline = Instant::now() + settings.walg_timeout;
    let Some(out) = proc::run_group(cmd, &mut || deadline)? else {
        return Err(Error::Engine(format!(
            "wal-g did not finish within {}s",
            settings.walg_timeout.as_secs()
        )));
    };
    if out.status.success() {
        return Ok(());
    }
    let mut message = out
        .stderr
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("without a message")
        .trim()
        .to_owned();
    // Should WAL-G ever quote a setting, a credential does not go to the log.
    for (name, value) in &backup.environment {
        let secret = ["KEY", "SECRET", "TOKEN", "PASSWORD"]
            .iter()
            .any(|part| name.contains(part));
        if secret && !value.is_empty() {
            message = message.replace(value.as_str(), "..");
        }
    }
    Err(Error::Engine(format!(
        "wal-g failed ({}): {message}",
        out.status
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use std::time::{Duration, Instant};

    /// Settings whose WAL-G is the shell script `script`.
    fn settings(name: &str, script: &str) -> Settings {
        let dir = std::env::temp_dir().join(format!("odb-walg-{}-{name}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let walg = dir.join("wal-g");
        fs::write(&walg, format!("#!/bin/sh\n{script}\n")).unwrap();
        fs::set_permissions(&walg, fs::Permissions::from_mode(0o755)).unwrap();
        Settings {
            engine: "postgresql".into(),
            major: 18,
            bin_dir: PathBuf::new(),
            data_root: dir.clone(),
            run_dir: dir,
            service_user: "postgres".into(),
            config_path: PathBuf::new(),
            stop_grace: Duration::from_secs(25),
            walg,
            walg_timeout: Duration::from_secs(1),
            walg_segment_timeout: Duration::from_secs(1),
        }
    }

    fn backup(location: &str) -> BackupConfig {
        BackupConfig {
            location: location.into(),
            environment: [("AWS_SECRET_ACCESS_KEY".into(), "hunter2".into())].into(),
        }
    }

    // The scripts are run through `sh`, so that a test writing its own script
    // never makes another's exec fail with "text file busy".
    fn through_sh(settings: &Settings, backup: &BackupConfig) -> Result<()> {
        let mut cmd = Command::new("/bin/sh");
        let inner = command(settings, backup)?;
        cmd.arg(inner.get_program()).env_clear().envs(
            inner
                .get_envs()
                .filter_map(|(k, v)| v.map(|value| (k, value))),
        );
        run(settings, backup, cmd)
    }

    #[test]
    fn a_call_that_hangs_is_ended_and_reported() {
        let settings = settings("hangs", "exec sleep 30");
        let started = Instant::now();
        let e = through_sh(&settings, &backup("s3://bucket")).unwrap_err();
        assert!(e.to_string().contains("did not finish within 1s"), "{e}");
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn a_failure_is_reported_without_the_credentials() {
        let settings = settings(
            "fails",
            "echo \"ERROR: $WALG_S3_PREFIX refused $AWS_SECRET_ACCESS_KEY\" >&2; exit 1",
        );
        let e = through_sh(&settings, &backup("s3://bucket"))
            .unwrap_err()
            .to_string();
        assert!(e.contains("ERROR: s3://bucket refused .."), "{e}");
        assert!(!e.contains("hunter2"));
        assert!(!format!("{:?}", backup("s3://bucket")).contains("hunter2"));
    }

    #[test]
    fn a_failure_at_the_location_has_a_reason() {
        for (message, reason) in [
            (
                "WAL file 'pg_wal/1' already archived, contents differ, unable to overwrite",
                Reason::LogConflict,
            ),
            (
                "https response error StatusCode: 403, api error AccessDenied",
                Reason::StorageRefused,
            ),
            (
                "get identity: get credentials: failed to refresh cached credentials, StatusCode: 0",
                Reason::StorageRefused,
            ),
            (
                "StatusCode: 0, request send failed, dial tcp: connection refused",
                Reason::StorageUnreachable,
            ),
            ("StatusCode: 503", Reason::StorageUnreachable),
            ("lz4: bad magic number", Reason::Internal),
        ] {
            assert_eq!(reason_of(message), reason, "{message}");
        }
    }

    #[test]
    fn a_location_is_a_bucket_or_a_directory() {
        let settings = settings("location", "true");
        assert!(through_sh(&settings, &backup("/var/backups")).is_ok());
        assert!(command(&settings, &backup("bucket")).is_err());
    }
}
