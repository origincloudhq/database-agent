//! One base backup at the location: whether it is there already, and the taking
//! of it with every check, `backup.json` last.

use super::archive::Archive;
use super::location::Location;
use super::reason::Reason;
use crate::config::Config;
use crate::engine::{Call, Deadline, Engine};
use crate::files;
use crate::settings::Settings;
use crate::time;
use crate::walg::{Failure, Store};
use serde::{Deserialize, Serialize};
use std::fs;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const RECORD: &str = "backup.json";
/// How often a segment that waits to be archived is looked at again.
const LOOK: Duration = Duration::from_millis(200);
/// Segments of 16 MB in one of the log's 4 GB.
const SEGMENTS_PER_LOG: u64 = 0x100;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Kind {
    Scheduled,
    OnDemand,
}

impl Kind {
    /// The contract's name of a kind; `None` for one the agent does not know.
    pub fn of(name: &str) -> Option<Self> {
        match name {
            "scheduled" => Some(Kind::Scheduled),
            "on_demand" => Some(Kind::OnDemand),
            _ => None,
        }
    }

    pub fn prefix(self, id: &str) -> String {
        match self {
            Kind::Scheduled => format!("scheduled/{id}"),
            Kind::OnDemand => format!("on-demand/{id}"),
        }
    }
}

/// `backup.json`: a prefix without it holds no backup.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Record {
    pub id: String,
    pub kind: Kind,
    pub engine: String,
    pub engine_version: String,
    pub name: String,
    pub log_from: String,
    pub log_to: String,
    pub started_at: String,
    pub restorable_from: String,
    pub completed_at: String,
    pub size_bytes: u64,
    pub data_bytes: u64,
    /// The engine's name for its cluster; a backup of an earlier version has
    /// none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cluster: Option<String>,
    /// The newest mark when the engine began the backup.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mark: Option<String>,
}

pub(super) struct Attempt<'a> {
    pub settings: &'a Settings,
    pub config: &'a Config,
    pub location: &'a Location,
    pub archive: &'a Archive,
    pub id: &'a str,
    pub kind: Kind,
}

impl Attempt<'_> {
    fn store(&self, prefix: impl Into<String>) -> Store<'_> {
        Store::new(self.settings, self.config, self.location, prefix)
    }

    fn own(&self) -> Store<'_> {
        self.store(self.kind.prefix(self.id))
    }

    /// The backup of this id, when it is complete.
    pub fn existing(&self, deadline: &mut Deadline) -> Result<Option<Record>, Failure> {
        let Some(text) = self.own().read(RECORD, &mut || deadline(Call::Small))? else {
            return Ok(None);
        };
        serde_json::from_str(&text)
            .map(Some)
            .map_err(|_| Failure::new(Reason::Internal, "backup.json cannot be read"))
    }

    /// Takes the backup. Only after `existing` found none.
    pub fn take(
        &self,
        engine: &mut dyn Engine,
        started: SystemTime,
        deadline: &mut Deadline,
    ) -> Result<Record, Failure> {
        // A location that cannot be reached is found in seconds.
        let check = "origin-database-agent\n";
        self.put_text(check, &self.store("agent"), "check", deadline)?;
        let own = self.own();
        let base = engine.backup(&own, deadline)?;
        let segments = segments(&base.log_from, &base.log_to)
            .ok_or_else(|| Failure::new(Reason::Incomplete, "its log has no range"))?;
        let mut size_bytes = base.size_bytes;
        match self.kind {
            Kind::Scheduled => self.check_log(&segments, deadline)?,
            Kind::OnDemand => size_bytes += self.copy_log(&segments, deadline)?,
        }
        let stamp = |seconds| time::format_utc(UNIX_EPOCH + Duration::from_secs(seconds));
        let record = Record {
            id: self.id.to_owned(),
            kind: self.kind,
            engine: self.settings.engine.clone(),
            engine_version: self.settings.major.to_string(),
            name: base.name,
            log_from: base.log_from,
            log_to: base.log_to,
            started_at: time::format_utc(started),
            restorable_from: stamp(base.restorable_from),
            completed_at: time::format_utc(SystemTime::now()),
            size_bytes,
            data_bytes: base.data_bytes,
            cluster: Some(base.cluster),
            mark: base.mark,
        };
        let text = serde_json::to_string(&record).expect("plain data");
        self.put_text(&text, &own, RECORD, deadline)?;
        if self.existing(deadline)?.as_ref() != Some(&record) {
            return Err(Failure::new(
                Reason::Incomplete,
                "backup.json is not read back as written",
            ));
        }
        Ok(record)
    }

    fn put_text(
        &self,
        text: &str,
        store: &Store,
        object: &str,
        deadline: &mut Deadline,
    ) -> Result<(), Failure> {
        let file = self.settings.run_dir.join("backup-upload");
        files::write_atomic(&file, text)
            .map_err(|e| Failure::new(Reason::Internal, e.to_string()))?;
        let put = store.put(&file, object, &mut || deadline(Call::Small));
        let _ = fs::remove_file(file);
        put
    }

    /// Returns when the engine has archived `segment`, which the backup has
    /// closed; its `archive_command` may still be at it.
    fn wait_archived(&self, segment: &str, deadline: &mut Deadline) -> Result<(), Failure> {
        while self.archive.awaits(segment) {
            if deadline(Call::BaseBackup) <= Instant::now() {
                return Err(Failure::new(
                    Reason::LogMissing,
                    "a segment is not archived",
                ));
            }
            thread::sleep(LOOK);
        }
        Ok(())
    }

    /// Every segment the backup needs is in `log/`.
    fn check_log(&self, segments: &[String], deadline: &mut Deadline) -> Result<(), Failure> {
        let log = self.store("log");
        for segment in segments {
            self.wait_archived(segment, deadline)?;
            if !log.holds(&object(segment), &mut || deadline(Call::Small))? {
                return Err(missing());
            }
        }
        Ok(())
    }

    /// Copies the segments the backup needs, and the history of their timeline,
    /// into its own prefix. Returns what they take up there.
    fn copy_log(&self, segments: &[String], deadline: &mut Deadline) -> Result<u64, Failure> {
        let (log, own) = (self.store("log"), self.own());
        let mut wanted: Vec<String> = Vec::new();
        // The first timeline has no history.
        if let Some(timeline) = segments.first().and_then(|s| s.get(..8))
            && timeline != "00000001"
        {
            wanted.push(object(&format!("{timeline}.history")));
        }
        for segment in segments {
            self.wait_archived(segment, deadline)?;
            wanted.push(object(segment));
        }
        let file = self.settings.run_dir.join("backup-segment");
        for object in &wanted {
            // WAL-G does not write over a file that is there.
            let _ = fs::remove_file(&file);
            let copied = log
                .get(object, &file, &mut || deadline(Call::Segment))
                .and_then(|found| {
                    if !found {
                        return Err(missing());
                    }
                    own.put(&file, object, &mut || deadline(Call::Segment))
                });
            let _ = fs::remove_file(&file);
            copied?;
        }
        let listed = own.list(&mut || deadline(Call::Small))?;
        wanted.iter().try_fold(0, |sum, object| {
            listed
                .iter()
                .find(|o| &o.name == object && o.size > 0)
                .map(|o| sum + o.size)
                .ok_or_else(missing)
        })
    }
}

fn missing() -> Failure {
    Failure::new(
        Reason::LogMissing,
        "a segment the backup needs is not there",
    )
}

/// Where WAL-G keeps a file of the log under a prefix.
fn object(file: &str) -> String {
    format!("wal_005/{file}.lz4")
}

/// The names of the segments from `from` to `to`, both of one timeline.
fn segments(from: &str, to: &str) -> Option<Vec<String>> {
    let number = |name: &str| {
        if name.len() != 24 || !name.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let part = |at: usize| u64::from_str_radix(&name[at..at + 8], 16).ok();
        Some((part(0)?, part(8)? * SEGMENTS_PER_LOG + part(16)?))
    };
    let ((timeline, first), (other, last)) = (number(from)?, number(to)?);
    // A base backup that writes a petabyte of log is a mistake.
    if timeline != other || last < first || last - first > 1 << 26 {
        return None;
    }
    Some(
        (first..=last)
            .map(|n| {
                format!(
                    "{timeline:08X}{:08X}{:08X}",
                    n / SEGMENTS_PER_LOG,
                    n % SEGMENTS_PER_LOG
                )
            })
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_record_without_cluster_and_mark_reads_and_is_written_as_before() {
        let text = r#"{"id":"a","kind":"scheduled","engine":"postgresql","engine_version":"18","name":"base_01","log_from":"000000010000000000000001","log_to":"000000010000000000000001","started_at":"2026-12-29T02:15:00Z","restorable_from":"2026-12-29T02:16:00Z","completed_at":"2026-12-29T02:16:01Z","size_bytes":1,"data_bytes":2}"#;
        let record: Record = serde_json::from_str(text).unwrap();
        assert_eq!((&record.cluster, &record.mark), (&None, &None));
        assert_eq!(serde_json::to_string(&record).unwrap(), text);
    }

    #[test]
    fn the_segments_of_a_range_have_no_gap() {
        assert_eq!(
            segments("0000000200000000000000FF", "000000020000000100000001").unwrap(),
            [
                "0000000200000000000000FF",
                "000000020000000100000000",
                "000000020000000100000001"
            ]
        );
        let one = "000000010000000000000003";
        assert_eq!(segments(one, one).unwrap(), [one]);
        assert_eq!(segments(one, "000000010000000000000002"), None);
        assert_eq!(segments(one, "000000020000000000000004"), None);
        assert_eq!(segments(one, "4"), None);
    }
}
