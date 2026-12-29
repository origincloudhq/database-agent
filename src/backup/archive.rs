//! The running agent's side of the archive: the location it keeps, the segment
//! it closes every minute, and what the reports say.

use super::location::Location;
use super::push;
use super::reason::Reason;
use crate::error::Result;
use crate::log;
use crate::postgres::PostgresEngine;
use crate::settings::Settings;
use crate::time;
use serde::Serialize;
use std::collections::VecDeque;
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// A segment is closed at least every 60 seconds; this leaves room for the
/// commit and the switch.
const CLOSE_EVERY: Duration = Duration::from_secs(55);
const RETRY: Duration = Duration::from_secs(5);
/// PostgreSQL's segments, where a file does not say.
const SEGMENT_BYTES: u64 = 16 * 1024 * 1024;

/// `archive` of a report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ArchiveReport {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub restorable_until: Option<String>,
    /// The closed segments that are not archived yet.
    pub backlog_bytes: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backlog_since: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<Reason>,
}

#[derive(Default)]
struct State {
    location: Option<Location>,
    /// The desired state names another bucket.
    other_bucket: bool,
    /// The desired location cannot be used, said once.
    unusable: bool,
    data_missing: bool,
    /// The agent's own transactions that are not known to be archived: the
    /// segment each is in, and the last full second before it.
    marks: VecDeque<(String, u64)>,
    restorable_until: Option<u64>,
}

pub struct Archive {
    settings: Settings,
    /// The engine's `pg_wal`.
    wal_dir: PathBuf,
    state: Mutex<State>,
}

impl Archive {
    /// With the location the volume keeps.
    pub fn open(settings: &Settings, wal_dir: PathBuf) -> Result<Arc<Self>> {
        Ok(Arc::new(Self {
            state: Mutex::new(State {
                location: Location::load(settings)?,
                ..State::default()
            }),
            settings: settings.clone(),
            wal_dir,
        }))
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn location(&self) -> Option<Location> {
        self.state().location.clone()
    }

    /// Takes in the location of a desired state. A location once given stays:
    /// one left out changes nothing, and another bucket is not used.
    pub fn desire(&self, desired: Option<&Location>) {
        let mut state = self.state();
        let Some(desired) = desired else {
            state.other_bucket = false;
            return;
        };
        let other = state
            .location
            .as_ref()
            .is_some_and(|kept| kept.bucket != desired.bucket);
        if other && !state.other_bucket {
            log::info(
                "the desired state names another bucket for the backups: the one the database has is kept",
            );
        }
        state.other_bucket = other;
        if other || state.location.as_ref() == Some(desired) {
            return;
        }
        if !desired.is_usable() {
            if !state.unusable {
                log::info("the backup location of the desired state is not one that can be used");
            }
            state.unusable = true;
            return;
        }
        // Kept first: the archive command reads it from the volume.
        match desired.store(&self.settings) {
            Ok(()) => {
                log::info("the backup location is kept: the log is archived to it");
                state.location = Some(desired.clone());
                state.unusable = false;
            }
            Err(e) => log::info(&format!("the backup location cannot be kept yet: {e}")),
        }
    }

    /// The desired state names another bucket than the database's.
    pub(super) fn has_other_bucket(&self) -> bool {
        self.state().other_bucket
    }

    pub(crate) fn is_data_missing(&self) -> bool {
        self.state().data_missing
    }

    /// Whether the closed segment `name` is still to be archived: the engine
    /// archives in order, so one is as long as an older one waits.
    pub(super) fn awaits(&self, name: &str) -> bool {
        self.waiting().iter().any(|w| w.name.as_str() <= name)
    }

    /// The volume lacks the data of a database that has run.
    pub fn set_data_missing(&self) {
        self.state().data_missing = true;
    }

    /// Why the listing before the first start failed, or that it no longer does.
    pub fn record(&self, reason: Option<Reason>) {
        push::record(&self.settings, reason);
    }

    /// A transaction of the agent's own, in `segment`, which is closed.
    fn mark(&self, segment: String, before: u64) {
        self.state().marks.push_back((segment, before));
    }

    /// What a report says; nothing without a location.
    pub fn report(&self) -> Option<ArchiveReport> {
        let mut state = self.state();
        state.location.as_ref()?;
        let waiting = self.waiting();
        // The engine archives in order: what is older than the oldest segment
        // that waits is archived.
        let oldest = waiting.iter().map(|w| w.name.as_str()).min();
        while let Some((segment, before)) = state.marks.front() {
            if oldest.is_some_and(|oldest| oldest <= segment.as_str()) {
                break;
            }
            state.restorable_until = state.restorable_until.max(Some(*before));
            state.marks.pop_front();
        }
        let time = |seconds| time::format_utc(UNIX_EPOCH + Duration::from_secs(seconds));
        Some(ArchiveReport {
            restorable_until: state.restorable_until.map(time),
            backlog_bytes: waiting.iter().map(|w| w.bytes).sum(),
            backlog_since: waiting
                .iter()
                .filter_map(|w| w.closed)
                .min()
                .map(time::format_utc),
            // The two conditions are no failed attempts, and come first.
            reason: if state.data_missing {
                Some(Reason::DataMissing)
            } else if state.other_bucket {
                Some(Reason::LocationChanged)
            } else {
                push::last_reason(&self.settings)
            },
        })
    }

    /// The closed segments the engine has not archived.
    fn waiting(&self) -> Vec<Waiting> {
        let Ok(entries) = fs::read_dir(self.wal_dir.join("archive_status")) else {
            return Vec::new();
        };
        entries
            .flatten()
            .filter_map(|entry| {
                let file = entry.file_name();
                let name = file.to_str()?.strip_suffix(".ready")?;
                if !is_segment(name) {
                    return None;
                }
                Some(Waiting {
                    name: name.to_owned(),
                    bytes: fs::metadata(self.wal_dir.join(name)).map_or(SEGMENT_BYTES, |m| m.len()),
                    // The mark is made when the segment is closed.
                    closed: entry.metadata().and_then(|m| m.modified()).ok(),
                })
            })
            .collect()
    }
}

struct Waiting {
    name: String,
    bytes: u64,
    closed: Option<SystemTime>,
}

/// A segment's name, also of one a timeline ended in; not a history file's.
fn is_segment(name: &str) -> bool {
    let name = name.strip_suffix(".partial").unwrap_or(name);
    name.len() == 24 && name.bytes().all(|b| b.is_ascii_hexdigit())
}

/// From now on, while there is a location, commits a transaction of the agent's
/// own and closes the segment it is in, every minute, on a thread of its own.
pub fn close_segments(archive: Arc<Archive>, engine: PostgresEngine) {
    thread::spawn(move || {
        let mut failing = false;
        loop {
            if archive.location().is_none() {
                thread::sleep(Duration::from_secs(1));
                continue;
            }
            let wait = match engine.close_log_segment() {
                Ok((before, segment)) => {
                    archive.mark(segment, before);
                    failing = false;
                    CLOSE_EVERY
                }
                Err(e) => {
                    if !failing {
                        log::info(&format!("no segment of the log can be closed: {e}"));
                    }
                    failing = true;
                    RETRY
                }
            };
            thread::sleep(wait);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn settings(dir: &Path) -> Settings {
        Settings {
            engine: "postgresql".into(),
            major: 18,
            bin_dir: PathBuf::new(),
            data_root: dir.to_owned(),
            run_dir: dir.to_owned(),
            service_user: "postgres".into(),
            config_path: PathBuf::new(),
            stop_grace: Duration::from_secs(25),
            walg: PathBuf::new(),
            walg_timeout: Duration::from_secs(1),
            walg_segment_timeout: Duration::from_secs(1),
        }
    }

    fn location(bucket: &str, region: &str) -> Location {
        Location {
            endpoint: "https://storage.example".into(),
            region: region.into(),
            bucket: bucket.into(),
        }
    }

    fn directory(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("odb-archive-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("pg_wal/archive_status")).unwrap();
        dir
    }

    #[test]
    fn the_location_stays_and_takes_no_other_bucket() {
        let dir = directory("location");
        let settings = settings(&dir);
        let open = || Archive::open(&settings, dir.join("pg_wal")).unwrap();
        let archive = open();
        archive.desire(None);
        assert_eq!(archive.report(), None);
        archive.desire(Some(&location("first", "r1")));
        archive.desire(None);
        assert_eq!(open().location(), Some(location("first", "r1")));

        archive.desire(Some(&location("second", "r1")));
        assert_eq!(archive.location(), Some(location("first", "r1")));
        let report = archive.report().unwrap();
        assert_eq!(report.reason, Some(Reason::LocationChanged));

        archive.desire(Some(&location("first", "r2")));
        assert_eq!(open().location(), Some(location("first", "r2")));
        assert_eq!(archive.report().unwrap().reason, None);
    }

    #[test]
    fn restorable_until_waits_for_every_segment_before() {
        let dir = directory("marks");
        let archive = Archive::open(&settings(&dir), dir.join("pg_wal")).unwrap();
        archive.desire(Some(&location("first", "r1")));
        let segment = |n: u32| format!("0000000100000000000000{n:02X}");
        let ready = |n: u32| dir.join(format!("pg_wal/archive_status/{}.ready", segment(n)));
        fs::write(dir.join("pg_wal").join(segment(1)), [0; 100]).unwrap();
        fs::write(ready(1), "").unwrap();
        fs::write(dir.join("pg_wal/archive_status/00000002.history.ready"), "").unwrap();
        archive.mark(segment(2), 1000);

        let report = archive.report().unwrap();
        assert_eq!(report.restorable_until, None);
        assert_eq!(report.backlog_bytes, 100);
        assert!(report.backlog_since.is_some());

        fs::remove_file(ready(1)).unwrap();
        let report = archive.report().unwrap();
        assert_eq!(
            report.restorable_until.as_deref(),
            Some("1970-01-01T00:16:40Z")
        );
        assert_eq!(report.backlog_bytes, 0);
        assert_eq!(report.backlog_since, None);
    }
}
