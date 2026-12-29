//! `restore-segment`, PostgreSQL's `restore_command` during a restore: one file
//! of the source's log.
//!
//! An object that is not there ends the log, and only that one does: the command
//! then fails, which the engine takes as the end. A file that cannot be read now
//! is tried again, for as long as the engine lets the command run; the agent
//! stops the engine at `give_up_at`.

use crate::backup::{Location, Reason};
use crate::config::Config;
use crate::error::{Error, Result};
use crate::files;
use crate::log;
use crate::postgres::RestoreDir;
use crate::settings::Settings;
use crate::walg::Store;
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::ErrorKind;
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

const RETRY_MIN: Duration = Duration::from_secs(1);
const RETRY_MAX: Duration = Duration::from_secs(10);

/// Where the log comes from, as the agent keeps it beside the files it fetched.
/// It names the bucket, so it is not printed.
#[derive(Serialize, Deserialize)]
pub(super) struct Source {
    pub location: Location,
    pub prefix: String,
}

impl Source {
    pub fn store(&self, dir: &RestoreDir) -> Result<()> {
        // What an earlier attempt said is of no interest any more.
        match fs::remove_file(dir.reason()) {
            Err(e) if e.kind() != ErrorKind::NotFound => {
                return Err(Error::io("remove the reason of an earlier attempt")(e));
            }
            _ => {}
        }
        let text = serde_json::to_string(self).expect("plain data");
        files::write_atomic(&dir.source(), &text)
    }

    fn load(dir: &RestoreDir) -> Option<Self> {
        serde_json::from_slice(&fs::read(dir.source()).ok()?).ok()
    }
}

/// The name of the file fetched last: another one is progress.
pub(super) fn fetched(dir: &RestoreDir) -> Option<String> {
    fs::read_to_string(dir.fetched()).ok()
}

/// Why the file that is being fetched cannot be had.
pub(super) fn last_reason(dir: &RestoreDir) -> Option<Reason> {
    serde_json::from_str(&fs::read_to_string(dir.reason()).ok()?).ok()
}

/// Fetches `file` of the source's log to `to`. `false` when the source has no
/// such file. An error is no answer to that question: the engine must not take
/// it for one.
pub fn restore_segment(settings: &Settings, file: &str, to: &str) -> Result<bool> {
    // Where the engine that asks has its data, whose parent is the restore's.
    let dir = RestoreDir::of(settings);
    let config = Config::load(&settings.config_path).unwrap_or_default();
    let mut retry = RETRY_MIN;
    let mut said = None;
    loop {
        let source = Source::load(&dir)
            .ok_or_else(|| Error::Config("the source of the restore cannot be read".into()))?;
        // What a failed try left there.
        let _ = fs::remove_file(to);
        let store = Store::new(settings, &config, &source.location, &source.prefix);
        let deadline = Instant::now() + settings.walg_segment_timeout;
        match store.wal_fetch(file, Path::new(to), &mut || deadline) {
            Ok(found) => {
                let _ = fs::remove_file(dir.reason());
                if found {
                    files::write_atomic(&dir.fetched(), file)?;
                }
                return Ok(found);
            }
            Err(failure) => {
                if said != Some(failure.reason) {
                    log::info(&format!("fetching the log fails: {failure}"));
                    said = Some(failure.reason);
                }
                let text = serde_json::to_string(&failure.reason).expect("plain data");
                files::write_atomic(&dir.reason(), &text)?;
            }
        }
        thread::sleep(retry);
        retry = (retry * 2).min(RETRY_MAX);
    }
}
