//! Filling a new database from another database's location: the base backup the
//! service chose, and the log up to its end or to a point in time.
//!
//! This is what the desired state asks for and what the reports say of it;
//! `run` takes the steps, the engine does the recovery, and `segment` is the
//! `restore_command` that fetches the log. Nothing here writes to the source.

mod run;
mod segment;

pub use run::{Context, run};
pub use segment::restore_segment;

use crate::backup::{Archive, Location, Reason};
use crate::engine::RunState;
use crate::time;
use serde::{Deserialize, Serialize};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::SystemTime;

/// The desired state's `restore`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct DesiredRestore {
    pub id: String,
    /// The source's location.
    pub from: Location,
    pub backup: SourceBackup,
    pub until: Option<String>,
    pub give_up_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceBackup {
    pub id: String,
    pub kind: String,
}

impl DesiredRestore {
    /// Whether `other` asks for the same data: `give_up_at` and where the
    /// source is reached may move.
    fn is_same(&self, other: &Self) -> bool {
        self.id == other.id && self.backup == other.backup && self.until == other.until
    }

    /// Its time is up. One that cannot be read has passed.
    fn is_over(&self) -> bool {
        time::parse_utc(&self.give_up_at).is_none_or(|at| at <= SystemTime::now())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RestoreState {
    Fetching,
    Recovering,
    Complete,
    Failed,
}

/// The report's `restore`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RestoreReport {
    pub id: String,
    pub state: RestoreState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub progress_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<Reason>,
}

/// How far the restore of one id is, while there is no data directory.
struct Progress {
    id: String,
    state: RestoreState,
    progress_at: Option<SystemTime>,
    reason: Option<Reason>,
}

#[derive(Default)]
struct State {
    desired: Option<DesiredRestore>,
    /// The administrator's name, which is the source's.
    admin: Option<String>,
    progress: Option<Progress>,
    /// There is a data directory.
    has_data: bool,
    /// The restore that made it.
    made_by: Option<String>,
    /// The engine has started on it since the agent did.
    started: bool,
}

impl State {
    /// The progress of `id`, from its beginning when none was made.
    fn progress_of(&mut self, id: &str) -> &mut Progress {
        if self.progress.as_ref().is_none_or(|p| p.id != id) {
            self.progress = None;
        }
        self.progress.get_or_insert_with(|| Progress {
            id: id.to_owned(),
            state: RestoreState::Fetching,
            progress_at: None,
            reason: None,
        })
    }
}

pub struct Restore {
    archive: Arc<Archive>,
    state: Mutex<State>,
}

impl Restore {
    /// With whether there is a data directory, and the restore that made it.
    pub fn new(archive: Arc<Archive>, has_data: bool, made_by: Option<String>) -> Arc<Self> {
        Arc::new(Self {
            archive,
            state: Mutex::new(State {
                has_data,
                made_by,
                ..State::default()
            }),
        })
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn desire(&self, desired: Option<&DesiredRestore>) {
        self.state().desired = desired.cloned();
    }

    pub fn desire_admin(&self, user: Option<&str>) {
        self.state().admin = user.map(str::to_owned);
    }

    fn admin(&self) -> Option<String> {
        self.state().admin.clone()
    }

    pub fn desired(&self) -> Option<DesiredRestore> {
        self.state().desired.clone()
    }

    /// The engine has started on the data directory and takes writes.
    pub fn started(&self) {
        let mut state = self.state();
        state.has_data = true;
        state.started = true;
    }

    /// The restore `id` has made the data directory.
    fn made(&self, id: &str) {
        let mut state = self.state();
        state.has_data = true;
        state.made_by = Some(id.to_owned());
    }

    fn enter(&self, id: &str, entered: RestoreState) {
        self.state().progress_of(id).state = entered;
    }

    /// It got on: more of the base backup, or another segment of the log.
    fn progressed(&self, id: &str) {
        let mut state = self.state();
        let progress = state.progress_of(id);
        progress.progress_at = Some(SystemTime::now());
        progress.reason = None;
    }

    /// Why the last attempt failed, while it goes on.
    fn set_reason(&self, id: &str, reason: Reason) {
        self.state().progress_of(id).reason = Some(reason);
    }

    fn reason(&self, id: &str) -> Option<Reason> {
        self.state().progress_of(id).reason
    }

    /// For good: the service takes the first `failed` as final.
    fn fail(&self, id: &str, reason: Reason) {
        let mut state = self.state();
        let progress = state.progress_of(id);
        progress.state = RestoreState::Failed;
        progress.reason = Some(reason);
    }

    fn has_failed(&self, id: &str) -> bool {
        self.state().progress_of(id).state == RestoreState::Failed
    }

    /// The history of the database cannot be seen yet, for `reason`: a restore
    /// that is asked for waits for it until its `give_up_at`.
    pub fn waits_for_the_archive(&self, reason: Reason) {
        let Some(desired) = self.desired() else {
            return;
        };
        if self.has_failed(&desired.id) {
            return;
        }
        if desired.is_over() {
            self.fail(&desired.id, reason);
        } else {
            self.set_reason(&desired.id, reason);
        }
    }

    pub fn report(&self) -> Option<RestoreReport> {
        let data_missing = self.archive.is_data_missing();
        let mut state = self.state();
        let id = state.desired.as_ref()?.id.clone();
        let report = |entered, progress_at: Option<SystemTime>, reason| {
            Some(RestoreReport {
                id: id.clone(),
                state: entered,
                progress_at: progress_at.map(time::format_utc),
                reason,
            })
        };
        if state.has_data {
            // Only a data directory that this restore made is complete.
            if state.made_by.as_ref() != Some(&id) {
                return None;
            }
            let entered = if state.started {
                RestoreState::Complete
            } else {
                RestoreState::Recovering
            };
            return report(entered, None, None);
        }
        if data_missing {
            return report(RestoreState::Failed, None, Some(Reason::DataMissing));
        }
        let progress = state.progress_of(&id);
        report(progress.state, progress.progress_at, progress.reason)
    }

    /// What the report's `state` is while there is no data directory and a
    /// restore is asked for.
    pub fn run_state(&self) -> Option<RunState> {
        if self.state().has_data {
            return None;
        }
        self.report().map(|r| match r.state {
            RestoreState::Failed => RunState::Stopped,
            _ => RunState::Starting,
        })
    }

    /// A restore is asked for of a database that another, or none, has made.
    pub fn is_not_made(&self) -> bool {
        let state = self.state();
        state.has_data
            && state
                .desired
                .as_ref()
                .is_some_and(|d| state.made_by.as_ref() != Some(&d.id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::Settings;
    use std::path::PathBuf;
    use std::time::Duration;

    fn archive(name: &str) -> Arc<Archive> {
        let dir = std::env::temp_dir().join(format!("odb-restore-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let settings = Settings {
            engine: "postgresql".into(),
            major: 18,
            bin_dir: PathBuf::new(),
            data_root: dir.clone(),
            run_dir: dir.clone(),
            service_user: "postgres".into(),
            config_path: PathBuf::new(),
            stop_grace: Duration::from_secs(25),
            walg: PathBuf::new(),
            walg_timeout: Duration::from_secs(1),
            walg_segment_timeout: Duration::from_secs(1),
        };
        Archive::open(&settings, dir.join("pg_wal")).unwrap()
    }

    fn wanted(id: &str, give_up_at: &str) -> DesiredRestore {
        DesiredRestore {
            id: id.into(),
            from: Location {
                endpoint: "https://storage.example".into(),
                region: "r1".into(),
                bucket: "source".into(),
            },
            backup: SourceBackup {
                id: "b".into(),
                kind: "scheduled".into(),
            },
            until: None,
            give_up_at: give_up_at.into(),
        }
    }

    fn state(restore: &Restore) -> Option<(RestoreState, Option<Reason>)> {
        restore.report().map(|r| (r.state, r.reason))
    }

    #[test]
    fn it_is_complete_only_for_the_data_it_made_and_once_the_engine_started() {
        let restore = Restore::new(archive("made"), false, None);
        assert_eq!(restore.report(), None);
        assert_eq!(restore.run_state(), None);
        restore.desire(Some(&wanted("a", "2099-01-01T00:00:00Z")));
        assert_eq!(state(&restore), Some((RestoreState::Fetching, None)));
        assert_eq!(restore.run_state(), Some(RunState::Starting));
        restore.made("a");
        assert_eq!(state(&restore), Some((RestoreState::Recovering, None)));
        restore.started();
        assert_eq!(state(&restore), Some((RestoreState::Complete, None)));
        assert!(!restore.is_not_made());
        restore.desire(Some(&wanted("c", "2099-01-01T00:00:00Z")));
        assert_eq!(restore.report(), None);
        assert!(restore.is_not_made());
    }

    #[test]
    fn a_failure_is_final_for_its_id() {
        let restore = Restore::new(archive("failed"), false, None);
        restore.desire(Some(&wanted("a", "2099-01-01T00:00:00Z")));
        restore.waits_for_the_archive(Reason::StorageRefused);
        assert_eq!(
            state(&restore),
            Some((RestoreState::Fetching, Some(Reason::StorageRefused)))
        );
        restore.desire(Some(&wanted("a", "2000-01-01T00:00:00Z")));
        restore.waits_for_the_archive(Reason::StorageUnreachable);
        let failed = Some((RestoreState::Failed, Some(Reason::StorageUnreachable)));
        assert_eq!(state(&restore), failed);
        assert_eq!(restore.run_state(), Some(RunState::Stopped));
        restore.desire(Some(&wanted("a", "2099-01-01T00:00:00Z")));
        restore.waits_for_the_archive(Reason::Internal);
        assert_eq!(state(&restore), failed);
        restore.desire(Some(&wanted("new", "2099-01-01T00:00:00Z")));
        assert_eq!(state(&restore), Some((RestoreState::Fetching, None)));
    }
}
