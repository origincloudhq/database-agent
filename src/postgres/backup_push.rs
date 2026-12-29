//! A base backup with WAL-G's `backup-push`, and the checks of what it wrote.

use super::PostgresEngine;
use crate::backup::Reason;
use crate::engine::{BaseBackup, Call, Deadline};
use crate::time;
use crate::walg::{Failure, Object, Store};
use serde::Deserialize;
use serde::de::IgnoredAny;
use std::collections::BTreeMap;
use std::time::{Duration, UNIX_EPOCH};

/// The customer's settings must not stop the backup's session.
const SESSION: &str = "-c statement_timeout=0 -c lock_timeout=0 -c transaction_timeout=0 \
                       -c idle_in_transaction_session_timeout=0 -c idle_session_timeout=0 \
                       -c default_transaction_read_only=off";

/// WAL-G's sentinel, of what is read of it.
#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Sentinel {
    start_wal_file_name: String,
    end_wal_file_name: String,
    system_identifier: u64,
    finish_time: String,
    uncompressed_size: u64,
    data_catalog_size: Option<u64>,
    /// Set for a backup that builds on an earlier one.
    delta_from: Option<IgnoredAny>,
}

/// WAL-G's list of the files of a backup: each part with the files in it.
#[derive(Deserialize)]
struct FileList {
    #[serde(rename = "TarFileSets")]
    parts: BTreeMap<String, IgnoredAny>,
}

fn incomplete(what: &str) -> Failure {
    Failure::new(Reason::Incomplete, what)
}

fn parsed<'a, T: Deserialize<'a>>(text: &'a Option<String>, what: &str) -> Result<T, Failure> {
    let text = text
        .as_deref()
        .ok_or_else(|| incomplete(&format!("{what} is missing")))?;
    // Without the parser's message, which quotes the text.
    serde_json::from_str(text).map_err(|_| incomplete(&format!("{what} cannot be read")))
}

/// Every part is there and not empty, those the list of files names and those it
/// leaves out. Returns what the backup's objects take up.
fn check_parts(name: &str, files: &FileList, listed: &[Object]) -> Result<u64, Failure> {
    let sizes: BTreeMap<&str, u64> = listed.iter().map(|o| (o.name.as_str(), o.size)).collect();
    let base = format!("basebackups_005/{name}");
    if files.parts.is_empty() {
        return Err(incomplete("the list of files names no part"));
    }
    let needed = files
        .parts
        .keys()
        .map(String::as_str)
        .chain(["pg_control.tar.lz4"])
        .map(|part| format!("{base}/tar_partitions/{part}"))
        .chain([
            format!("{base}_backup_stop_sentinel.json"),
            format!("{base}/files_metadata.json"),
            format!("{base}/metadata.json"),
        ]);
    for object in needed {
        if sizes.get(object.as_str()).is_none_or(|&size| size == 0) {
            return Err(incomplete("a part is missing or empty"));
        }
    }
    let own = |object: &str| {
        object
            .strip_prefix(&base)
            .is_some_and(|rest| rest.starts_with('/') || rest.starts_with("_backup_stop"))
            || object == format!("backup_reservations/{base}.json")
    };
    Ok(listed.iter().filter(|o| own(&o.name)).map(|o| o.size).sum())
}

impl PostgresEngine {
    pub(super) fn base_backup(
        &self,
        store: &Store,
        deadline: &mut Deadline,
    ) -> Result<BaseBackup, Failure> {
        let unavailable = || Failure::new(Reason::EngineUnavailable, "the engine cannot be asked");
        let cluster: u64 = self
            .client()
            .rows(
                "SELECT system_identifier FROM pg_control_system()",
                super::SQL_TIMEOUT,
            )
            .ok()
            .and_then(|rows| rows.first()?.first()?.parse().ok())
            .ok_or_else(unavailable)?;
        // One asked for before the first minute has passed leaves the mark.
        let mark = match self.mark() {
            Ok(None) => self.leave_mark().and_then(|_| self.mark()),
            found => found,
        }
        .map_err(|_| unavailable())?;
        let engine = [
            (
                "PGHOST",
                self.settings.run_dir.to_string_lossy().into_owned(),
            ),
            ("PGUSER", "postgres".to_owned()),
            // A backup's sessions are in the agent's database, so that they are
            // in none of the customer's counts.
            ("PGDATABASE", self.client().database().to_owned()),
            ("PGOPTIONS", SESSION.to_owned()),
        ];
        let name = store.backup_push(&self.data_dir(), &engine, &mut || {
            deadline(Call::BaseBackup)
        })?;

        let mut small = || deadline(Call::Small);
        let base = format!("basebackups_005/{name}");
        let sentinel = store.read(&format!("{base}_backup_stop_sentinel.json"), &mut small)?;
        let sentinel: Sentinel = parsed(&sentinel, "the sentinel")?;
        // A delta's name holds what it builds on.
        if sentinel.delta_from.is_some() || name.contains("_D_") {
            return Err(incomplete("the backup is not a full one"));
        }
        if sentinel.system_identifier != cluster {
            return Err(incomplete("the backup is of another cluster"));
        }
        let files = store.read(&format!("{base}/files_metadata.json"), &mut small)?;
        let files: FileList = parsed(&files, "the list of files")?;
        let size_bytes = check_parts(&name, &files, &store.list(&mut small)?)?;

        let finished = time::parse_utc(&sentinel.finish_time)
            .and_then(|at| at.duration_since(UNIX_EPOCH).ok())
            .ok_or_else(|| incomplete("the sentinel has no time of its end"))?;
        Ok(BaseBackup {
            name,
            log_from: sentinel.start_wal_file_name,
            log_to: sentinel.end_wal_file_name,
            restorable_from: (finished + Duration::from_nanos(999_999_999)).as_secs(),
            cluster: cluster.to_string(),
            mark,
            size_bytes,
            data_bytes: sentinel
                .data_catalog_size
                .unwrap_or(sentinel.uncompressed_size),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn listed() -> Vec<Object> {
        [
            "basebackups_005/base_01/tar_partitions/part_001.tar.lz4",
            "basebackups_005/base_01/tar_partitions/pg_control.tar.lz4",
            "basebackups_005/base_01/files_metadata.json",
            "basebackups_005/base_01/metadata.json",
            "basebackups_005/base_01_backup_stop_sentinel.json",
            "backup_reservations/basebackups_005/base_01.json",
            // Of an earlier attempt: no part of this one.
            "basebackups_005/base_011/metadata.json",
        ]
        .into_iter()
        .map(|name| Object {
            name: name.into(),
            size: 10,
        })
        .collect()
    }

    #[test]
    fn every_part_is_there_and_not_empty() {
        let files: FileList =
            serde_json::from_str(r#"{"TarFileSets":{"part_001.tar.lz4":["/"]},"Files":{}}"#)
                .unwrap();
        assert_eq!(check_parts("base_01", &files, &listed()).unwrap(), 60);
        for i in 0..5 {
            let mut without = listed();
            without.remove(i);
            assert!(check_parts("base_01", &files, &without).is_err(), "{i}");
            let mut empty = listed();
            empty[i].size = 0;
            assert!(check_parts("base_01", &files, &empty).is_err(), "{i}");
        }
        let none: FileList = serde_json::from_str(r#"{"TarFileSets":{}}"#).unwrap();
        assert!(check_parts("base_01", &none, &listed()).is_err());
    }
}
