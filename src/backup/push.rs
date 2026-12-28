//! `archive-segment`, PostgreSQL's `archive_command`: one segment of the log to
//! `log/`. It succeeds without doing anything while there is no location.

use super::location::Location;
use super::reason::Reason;
use crate::config::Config;
use crate::error::{Error, Result};
use crate::files;
use crate::log;
use crate::settings::Settings;
use crate::walg;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// The file that says until when a push may take, while the engine stops.
fn stop_path(run_dir: &Path) -> PathBuf {
    run_dir.join("archive-stop")
}

/// How the last attempt went, for the running agent's reports.
fn result_path(settings: &Settings) -> PathBuf {
    settings.run_dir.join("archive-result")
}

/// The engine is stopping: no push, also not one that runs, goes on for longer
/// than `limit`, so that storage that hangs does not hold up the stop.
pub fn stop_by(run_dir: &Path, limit: Duration) {
    let at = (since_epoch() + limit).as_millis().to_string();
    if let Err(e) = files::write_atomic(&stop_path(run_dir), &at) {
        log::info(&format!("a push of the log may hold up the stop: {e}"));
    }
}

/// The engine starts: pushes take their time again.
pub fn resume(run_dir: &Path) -> Result<()> {
    match fs::remove_file(stop_path(run_dir)) {
        Err(e) if e.kind() != ErrorKind::NotFound => {
            Err(Error::io("remove the mark of the stop")(e))
        }
        _ => Ok(()),
    }
}

fn since_epoch() -> Duration {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
}

/// What is left of a stop's time, when the engine is stopping.
fn left_of_the_stop(run_dir: &Path) -> Option<Duration> {
    let text = fs::read_to_string(stop_path(run_dir)).ok()?;
    let at = Duration::from_millis(text.parse().ok()?);
    Some(at.saturating_sub(since_epoch()))
}

/// Keeps how an attempt went; `None` when it succeeded.
pub(super) fn record(settings: &Settings, reason: Option<Reason>) {
    let text = serde_json::to_string(&reason).expect("plain data");
    if let Err(e) = files::write_atomic(&result_path(settings), &text) {
        log::info(&format!(
            "the result of archiving cannot be kept for the reports: {e}"
        ));
    }
}

pub(super) fn last_reason(settings: &Settings) -> Option<Reason> {
    let text = fs::read_to_string(result_path(settings)).ok()?;
    serde_json::from_str(&text).ok().flatten()
}

/// `false` when the file is not archived: the engine keeps it and asks again.
pub fn archive_segment(settings: &Settings, file: &str) -> Result<bool> {
    let Some(location) = Location::load(settings)? else {
        return Ok(true);
    };
    let limit = Instant::now() + settings.walg_segment_timeout;
    // Asked again while WAL-G runs: the engine may begin to stop meanwhile.
    let mut deadline = || {
        left_of_the_stop(&settings.run_dir).map_or(limit, |left| limit.min(Instant::now() + left))
    };
    // Out of the stop's time: nothing is tried, so there is nothing to say.
    if deadline() <= Instant::now() {
        return Ok(false);
    }
    // Only the metadata service's address is wanted of the configuration: an
    // unreadable one does not stop the archive.
    let config = Config::load(&settings.config_path).unwrap_or_default();
    match walg::push_segment(settings, &config, &location, file, &mut deadline) {
        Ok(()) => {
            record(settings, None);
            Ok(true)
        }
        Err(failure) => {
            // The engine tries again and again: each reason is said once.
            if last_reason(settings) != Some(failure.reason) {
                log::info(&format!("archiving the log fails: {failure}"));
            }
            record(settings, Some(failure.reason));
            Ok(false)
        }
    }
}
