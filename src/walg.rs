//! WAL-G, the backup tool. Every call is bounded and its failure reported: left
//! alone, WAL-G retries without a word where it cannot reach its storage.

use crate::config::BackupConfig;
use crate::error::{Error, Result};
use crate::proc;
use crate::settings::Settings;
use std::fs;
use std::process::Command;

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

/// WAL-G with the backup's settings and nothing else of the agent's environment.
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
    let mut cmd = Command::new(&settings.walg);
    cmd.env_clear()
        .env("PATH", "/usr/local/bin:/usr/bin:/bin")
        .env("HOME", &settings.data_root)
        // A backup's sessions are in the agent's database, so that they are in
        // none of the customer's counts.
        .env("PGDATABASE", crate::postgres::AGENT_DATABASE)
        .envs(&backup.environment)
        .env(prefix, &backup.location);
    Ok(cmd)
}

fn run(settings: &Settings, backup: &BackupConfig, cmd: Command) -> Result<()> {
    let out = proc::run(cmd, None, settings.walg_timeout)?;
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
    fn a_location_is_a_bucket_or_a_directory() {
        let settings = settings("location", "true");
        assert!(through_sh(&settings, &backup("/var/backups")).is_ok());
        assert!(command(&settings, &backup("bucket")).is_err());
    }
}
