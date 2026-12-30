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
use std::path::Path;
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

/// A failed call at the backup location.
#[derive(Debug)]
pub struct Failure {
    pub reason: Reason,
    /// What the log says beside the reason. No text of the engine's.
    detail: String,
    /// The end of WAL-G's error output, for the log alone; see `excerpt`.
    said: Option<String>,
}

impl Failure {
    pub fn new(reason: Reason, detail: impl Into<String>) -> Self {
        Failure {
            reason,
            detail: detail.into(),
            said: None,
        }
    }
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} ({})", self.reason, self.detail)?;
        match &self.said {
            Some(said) => write!(f, ", wal-g said: {said}"),
            None => Ok(()),
        }
    }
}

/// Archives the segment or history file `file` under `log/`. One that is there
/// with the same content counts as archived; over another object WAL-G does not
/// write, which is a `log_conflict`.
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

/// Uploads `file` under `log/` over what is there. Only for an object that
/// holds nothing the upload does not.
pub fn replace_segment(
    settings: &Settings,
    config: &Config,
    location: &Location,
    file: &str,
    deadline: &mut dyn FnMut() -> Instant,
) -> std::result::Result<(), Failure> {
    let mut cmd = log_command(settings, config, location);
    cmd.env("WALG_PREVENT_WAL_OVERWRITE", "false")
        .args(["wal-push", file]);
    call(cmd, deadline).map(drop)
}

/// Writes below the directory `to` what `push_segment` uploads for `file`,
/// under the names it has in `log/`.
pub fn write_segment(
    settings: &Settings,
    to: &Path,
    file: &str,
    deadline: &mut dyn FnMut() -> Instant,
) -> std::result::Result<(), Failure> {
    let mut cmd = bare_command(settings);
    cmd.env("WALG_FILE_PREFIX", to)
        .env("WALG_UPLOAD_CONCURRENCY", "1")
        .env("TOTAL_BG_UPLOADED_LIMIT", "0")
        .args(["wal-push", file]);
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
            .stdout
            .lines()
            .any(|line| line.starts_with("obj ") || line.starts_with("dir "))
    })
}

/// One object as a listing names it.
#[derive(Debug, PartialEq, Eq)]
pub struct Object {
    /// Below the prefix.
    pub name: String,
    pub size: u64,
}

/// One prefix of the location, a WAL-G prefix of its own.
pub struct Store<'a> {
    settings: &'a Settings,
    config: &'a Config,
    location: &'a Location,
    prefix: String,
}

impl<'a> Store<'a> {
    pub fn new(
        settings: &'a Settings,
        config: &'a Config,
        location: &'a Location,
        prefix: impl Into<String>,
    ) -> Self {
        Store {
            settings,
            config,
            location,
            prefix: prefix.into(),
        }
    }

    fn command(&self) -> Command {
        location_command(self.settings, self.config, self.location, &self.prefix)
    }

    /// The text of `object`; `None` when there is none.
    pub fn read(
        &self,
        object: &str,
        deadline: &mut dyn FnMut() -> Instant,
    ) -> std::result::Result<Option<String>, Failure> {
        let mut cmd = self.command();
        cmd.args(["st", "cat", object]);
        found(call(cmd, deadline))
    }

    /// Whether `object` is there.
    pub fn holds(
        &self,
        object: &str,
        deadline: &mut dyn FnMut() -> Instant,
    ) -> std::result::Result<bool, Failure> {
        let mut cmd = self.command();
        cmd.args(["st", "stat", object]);
        found(call(cmd, deadline)).map(|stat| stat.is_some())
    }

    /// Downloads `object` as it is stored; `false` when there is none.
    pub fn get(
        &self,
        object: &str,
        file: &Path,
        deadline: &mut dyn FnMut() -> Instant,
    ) -> std::result::Result<bool, Failure> {
        let mut cmd = self.command();
        cmd.args(["st", "get", "--no-decompress", "--no-decrypt", object])
            .arg(file);
        found(call(cmd, deadline)).map(|done| done.is_some())
    }

    /// Uploads `file` as `object`, as it is.
    pub fn put(
        &self,
        file: &Path,
        object: &str,
        deadline: &mut dyn FnMut() -> Instant,
    ) -> std::result::Result<(), Failure> {
        let mut cmd = self.command();
        cmd.args(["st", "put", "-f", "--no-compress"])
            .arg(file)
            .arg(object);
        call(cmd, deadline).map(drop)
    }

    /// Every object under the prefix.
    pub fn list(
        &self,
        deadline: &mut dyn FnMut() -> Instant,
    ) -> std::result::Result<Vec<Object>, Failure> {
        let mut cmd = self.command();
        cmd.args(["st", "ls", "-r"]);
        call(cmd, deadline).map(|listing| objects(&listing.stdout))
    }

    /// Fetches the base backup `name` into the empty directory `data`.
    pub fn backup_fetch(
        &self,
        data: &Path,
        name: &str,
        deadline: &mut dyn FnMut() -> Instant,
    ) -> std::result::Result<(), Failure> {
        let mut cmd = self.command();
        cmd.env("WALG_DOWNLOAD_CONCURRENCY", "4")
            .arg("backup-fetch")
            .arg(data)
            .arg(name);
        call(cmd, deadline).map(drop)
    }

    /// Fetches the file `file` of the log to `to`; `false` when the prefix has
    /// none, which is the one failure WAL-G ends with 74.
    pub fn wal_fetch(
        &self,
        file: &str,
        to: &Path,
        deadline: &mut dyn FnMut() -> Instant,
    ) -> std::result::Result<bool, Failure> {
        let mut cmd = self.command();
        // Nothing fetched ahead: a process of its own would outlive the call.
        cmd.env("WALG_DOWNLOAD_CONCURRENCY", "1")
            .arg("wal-fetch")
            .arg(file)
            .arg(to);
        match proc::run_group(cmd, deadline) {
            Ok(Some(out)) if out.status.code() == Some(NO_SUCH_FILE) => Ok(false),
            other => answered(other, &self.location.bucket).map(|_| true),
        }
    }

    /// A full base backup of the data directory `data`, into the prefix.
    /// `engine` is what WAL-G needs to reach the engine. Returns WAL-G's name
    /// for the backup.
    pub fn backup_push(
        &self,
        data: &Path,
        engine: &[(&str, String)],
        deadline: &mut dyn FnMut() -> Instant,
    ) -> std::result::Result<String, Failure> {
        let mut cmd = self.command();
        cmd.envs(engine.iter().map(|(name, value)| (name, value)))
            // Enough for an instance's disk, and little of its memory.
            .env("WALG_UPLOAD_CONCURRENCY", "4")
            .args(["backup-push", "--full"])
            .arg(data);
        let out = call(cmd, deadline)?;
        pushed_name(&out.stderr)
            .ok_or_else(|| Failure::new(Reason::Incomplete, "wal-g named no backup it wrote"))
    }
}

/// The name in WAL-G's line "Wrote backup with name <name> to storage ..".
fn pushed_name(stderr: &str) -> Option<String> {
    let after = stderr.rsplit_once("Wrote backup with name ")?.1;
    let name = after.split_whitespace().next()?;
    name.bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_')
        .then(|| name.to_owned())
}

/// The objects of `st ls`: a type, a size, the time in four words, the name.
fn objects(listing: &str) -> Vec<Object> {
    listing
        .lines()
        .filter_map(|line| {
            let mut words = line.split_whitespace();
            if words.next()? != "obj" {
                return None;
            }
            let size = words.next()?.parse().ok()?;
            let name = words.nth(4)?.to_owned();
            Some(Object { name, size })
        })
        .collect()
}

/// `None` for a call that failed because the object is not there, which is
/// no failure of the storage.
fn found(
    result: std::result::Result<Said, Failure>,
) -> std::result::Result<Option<String>, Failure> {
    match result {
        Ok(said) => Ok(Some(said.stdout)),
        Err(e) if e.detail == NOT_FOUND => Ok(None),
        Err(e) => Err(e),
    }
}

/// WAL-G at the location's `log/`.
fn log_command(settings: &Settings, config: &Config, location: &Location) -> Command {
    let mut cmd = location_command(settings, config, location, "log");
    cmd.env("WALG_PREVENT_WAL_OVERWRITE", "true")
        // Only the file the engine asks for: its own marks say what is
        // archived.
        .env("WALG_UPLOAD_CONCURRENCY", "1")
        .env("TOTAL_BG_UPLOADED_LIMIT", "0");
    cmd
}

/// WAL-G at a prefix of the location. It gets no credential: it asks the
/// metadata service for the instance's own.
fn location_command(
    settings: &Settings,
    config: &Config,
    location: &Location,
    prefix: &str,
) -> Command {
    let mut cmd = bare_command(settings);
    cmd.env(
        "WALG_S3_PREFIX",
        format!("s3://{}/{prefix}", location.bucket),
    )
    .env("AWS_ENDPOINT", &location.endpoint)
    .env("AWS_REGION", &location.region)
    .env("AWS_S3_FORCE_PATH_STYLE", "true")
    // Object storage that is S3's in the rest need not take the SDK's
    // checksums, which change what is uploaded.
    .env("AWS_REQUEST_CHECKSUM_CALCULATION", "when_required")
    .env("AWS_RESPONSE_CHECKSUM_VALIDATION", "when_required")
    // Little of the bounded time goes into repeats: the failure says why.
    .env("S3_MAX_RETRIES", "2");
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

/// What a call that succeeded printed.
struct Said {
    stdout: String,
    stderr: String,
}

/// `wal-fetch`'s exit status for a file the archive does not have.
const NO_SUCH_FILE: i32 = 74;

const NOT_FOUND: &str = "there is no such object";

/// Runs a call at the location and returns what it printed.
fn call(cmd: Command, deadline: &mut dyn FnMut() -> Instant) -> std::result::Result<Said, Failure> {
    let bucket = bucket_of(&cmd);
    answered(proc::run_group(cmd, deadline), &bucket)
}

/// The bucket `location_command` gave WAL-G.
fn bucket_of(cmd: &Command) -> String {
    cmd.get_envs()
        .find(|(name, _)| *name == "WALG_S3_PREFIX")
        .and_then(|(_, value)| value?.to_str()?.strip_prefix("s3://"))
        .and_then(|prefix| prefix.split('/').next())
        .unwrap_or_default()
        .to_owned()
}

/// What a call's end says.
fn answered(
    ended: Result<Option<proc::Output>>,
    bucket: &str,
) -> std::result::Result<Said, Failure> {
    match ended {
        Ok(Some(out)) if out.status.success() => Ok(Said {
            stdout: out.stdout,
            stderr: out.stderr,
        }),
        Ok(Some(out)) if out.stderr.contains("' not found in storage") => {
            Err(Failure::new(Reason::Internal, NOT_FOUND))
        }
        Ok(Some(out)) => Err(Failure {
            said: excerpt(&out.stderr, bucket),
            ..Failure::new(
                reason_of(&out.stderr),
                format!("wal-g ended with {}", out.status),
            )
        }),
        Ok(None) => Err(Failure::new(
            Reason::StorageUnreachable,
            "wal-g did not finish in time",
        )),
        Err(e) => Err(Failure::new(Reason::Internal, e.to_string())),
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
    } else if says(&["whether there is an overwrite attempt"]) && says(&["unexpected EOF", "lz4:"])
    {
        // The object under the segment's name cannot be read back, so it is not
        // the segment. A download cut off says the same, until the next try.
        Reason::LogConflict
    } else {
        Reason::Internal
    }
}

/// How much of WAL-G's error output the log takes.
const SAID_LINES: usize = 5;
const SAID_CHARS: usize = 1000;

/// The last lines of WAL-G's error output, on one line and bounded, without the
/// bucket's name and without what looks like a credential. The agent gives
/// WAL-G none, but WAL-G gets the instance's own and may quote a request.
fn excerpt(stderr: &str, bucket: &str) -> Option<String> {
    let mut lines: Vec<&str> = stderr
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .rev()
        .take(SAID_LINES)
        .collect();
    lines.reverse();
    let mut text = lines.join(" | ");
    if !bucket.is_empty() {
        text = text.replace(bucket, "<bucket>");
    }
    let text = without_credentials(&text);
    // The end says the most.
    let skip = text.chars().count().saturating_sub(SAID_CHARS);
    (!text.is_empty()).then(|| text.chars().skip(skip).collect())
}

/// `text` with the word after one that names a credential replaced, and every
/// word that carries one in a URL or a header.
fn without_credentials(text: &str) -> String {
    const NAMES: [&str; 7] = [
        "accesskey",
        "secret",
        "token",
        "password",
        "signature",
        "credential=",
        "authorization",
    ];
    let mut hide_next = false;
    text.split(' ')
        .map(|word| {
            let lower = word.to_ascii_lowercase().replace(['_', '-'], "");
            let named = NAMES.iter().any(|name| lower.contains(name));
            // `name: value` and `Bearer value` leave the value in a later word.
            let value_follows = (named && word.ends_with([':', '=']))
                || (hide_next && ["Bearer", "Basic", "AWS4-HMAC-SHA256"].contains(&word));
            let carries = named && word.contains(['=', ':']) && !word.ends_with([':', '=']);
            let hidden = carries || (hide_next && !value_follows);
            hide_next = value_follows;
            if hidden { ".." } else { word }
        })
        .collect::<Vec<_>>()
        .join(" ")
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
    fn the_log_gets_the_end_of_what_walg_said_without_bucket_or_credentials() {
        let stderr = format!(
            "{}INFO: first\n\n\
             ERROR: s3://my-bucket/log: GET https://s/my-bucket?X-Amz-Security-Token=abc123 failed\n\
             ERROR: AWS_SECRET_ACCESS_KEY: hunter2 Authorization: AWS4-HMAC-SHA256 Credential=AKID/x, Signature=beef\n",
            "INFO: noise\n".repeat(100)
        );
        let said = excerpt(&stderr, "my-bucket").unwrap();
        assert!(said.contains("ERROR: s3://<bucket>/log: GET"), "{said}");
        for secret in ["my-bucket", "abc123", "hunter2", "AKID", "beef"] {
            assert!(!said.contains(secret), "{said}");
        }
        assert!(said.matches('|').count() < SAID_LINES, "{said}");
        assert_eq!(excerpt(&"x".repeat(5000), "").unwrap().len(), SAID_CHARS);
        assert_eq!(excerpt("\n", "b"), None);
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
            (
                "Couldn't check whether there is an overwrite attempt due to inner error: unexpected EOF",
                Reason::LogConflict,
            ),
            (
                "Couldn't check whether there is an overwrite attempt due to inner error: \
                 StatusCode: 503",
                Reason::StorageUnreachable,
            ),
            ("lz4: bad magic number", Reason::Internal),
        ] {
            assert_eq!(reason_of(message), reason, "{message}");
        }
    }

    #[test]
    fn a_listing_and_the_name_of_a_backup_are_read() {
        let listing = "type size last modified name\n\
             obj  476  2026-12-28 20:47:15.123104262 +0000 UTC basebackups_005/base_1.json  \n\
             obj  8    2026-12-28 20:49:28 +0000 UTC backup.json  \n\
             dir  0    0001-01-01 00:00:00 +0000 UTC /base_1/ \n";
        let names: Vec<(String, u64)> = objects(listing)
            .into_iter()
            .map(|o| (o.name, o.size))
            .collect();
        assert_eq!(
            names,
            [
                ("basebackups_005/base_1.json".into(), 476),
                ("backup.json".into(), 8),
            ]
        );
        assert_eq!(
            pushed_name("INFO: 2026 Wrote backup with name base_03 to storage default\n"),
            Some("base_03".into())
        );
        assert_eq!(pushed_name("INFO: nothing\n"), None);
    }

    #[test]
    fn a_location_is_a_bucket_or_a_directory() {
        let settings = settings("location", "true");
        assert!(through_sh(&settings, &backup("/var/backups")).is_ok());
        assert!(command(&settings, &backup("bucket")).is_err());
    }
}
