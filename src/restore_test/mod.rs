//! A restore test: a backup restored only to check it, in an instance that has
//! no database, and the verdict.
//!
//! This is what the desired state asks for and what the reports say of it;
//! `run` takes the steps and the engine does the checks. It shares the fetch and
//! the recovery with a restore. On the volume, outside the engine's data:
//!
//! ```text
//! <data root>/restore-test.json           whose volume this is
//! <data root>/restore-test-progress.json  how far it has come
//! <data root>/restore-test-verdict.json   the verdict, which is final
//! <data root>/<major>/restore/            the restored data, never a database's
//! ```

mod run;

pub use run::run;

use crate::backup::Reason;
use crate::engine::RunState;
use crate::error::Result;
use crate::files;
use crate::log;
use crate::restore::{Asked, DesiredRestore, Reached};
use crate::time;
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TestState {
    Fetching,
    Recovering,
    Checking,
    Passed,
    Failed,
}

impl TestState {
    fn is_verdict(self) -> bool {
        matches!(self, TestState::Passed | TestState::Failed)
    }
}

/// The report's `restore_test`, and as it is the verdict on the volume.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TestReport {
    pub id: String,
    pub state: TestState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub progress_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recovered_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub completed_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data_until: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<Reason>,
}

impl TestReport {
    fn new(id: &str) -> Self {
        TestReport {
            id: id.to_owned(),
            state: TestState::Fetching,
            started_at: None,
            progress_at: None,
            recovered_at: None,
            completed_at: None,
            data_until: None,
            data_bytes: None,
            reason: None,
        }
    }
}

/// Whose test the volume is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Note {
    id: String,
    started_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    recovered_at: Option<String>,
}

const NOTE: &str = "restore-test.json";
const VERDICT: &str = "restore-test-verdict.json";
const PROGRESS: &str = "restore-test-progress.json";

/// The furthest any attempt has got, and when: what an attempt after it repeats
/// is no progress.
#[derive(Serialize, Deserialize)]
struct Progress {
    reached: Reached,
    at: String,
}

/// Progress is written down at most this often: getting on can be every table.
const KEPT_EVERY: Duration = Duration::from_secs(1);

/// What a database leaves on a volume beside the directories of its versions.
const OF_A_DATABASE: &[&str] = &[
    "admin-from-service",
    "backup-location.json",
    "restore-failed.json",
];

fn now() -> String {
    time::format_utc(SystemTime::now())
}

#[derive(Default)]
struct State {
    desired: Option<DesiredRestore>,
    /// Of the test that was last worked on.
    current: Option<TestReport>,
    /// As it is written down.
    reached: Option<Reached>,
    kept: Option<Instant>,
}

pub struct RestoreTest {
    root: PathBuf,
    state: Mutex<State>,
}

impl RestoreTest {
    /// With the verdict the volume in `data_root` holds.
    pub fn new(data_root: &Path) -> Arc<Self> {
        let test = RestoreTest {
            root: data_root.to_owned(),
            state: Mutex::default(),
        };
        test.state().current = test.verdict();
        Arc::new(test)
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn desire(&self, desired: Option<&DesiredRestore>) {
        self.state().desired = desired.cloned();
    }

    /// The volume is a test's: it never gets a database, whatever the desired
    /// state says.
    pub fn holds_the_volume(&self) -> bool {
        // A note that cannot be looked at may be there.
        self.root.join(NOTE).try_exists().unwrap_or(true)
    }

    /// The report's, while a test is asked for.
    pub fn report(&self) -> Option<TestReport> {
        let state = self.state();
        let id = &state.desired.as_ref()?.id;
        Some(
            state
                .current
                .clone()
                .filter(|current| &current.id == id)
                .unwrap_or_else(|| TestReport::new(id)),
        )
    }

    /// The report's `state` in an instance of a test, which is never `running`.
    /// `None` in any other.
    pub fn run_state(&self) -> Option<RunState> {
        match self.report() {
            Some(report) if report.state.is_verdict() => Some(RunState::Stopped),
            Some(_) => Some(RunState::Starting),
            None => self.holds_the_volume().then_some(RunState::Stopped),
        }
    }

    fn read<T: for<'a> Deserialize<'a>>(&self, name: &str) -> Option<T> {
        serde_json::from_slice(&fs::read(self.root.join(name)).ok()?).ok()
    }

    fn verdict(&self) -> Option<TestReport> {
        self.read(VERDICT)
    }

    fn write<T: Serialize>(&self, name: &str, value: &T) -> Result<()> {
        let text = serde_json::to_string(value).expect("plain data");
        files::write_atomic(&self.root.join(name), &text)
    }

    /// Step 1: the note of the test `id`, made on an empty volume. `None` when
    /// the volume is not empty, or another test's.
    fn claim(&self, id: &str) -> std::io::Result<Option<Note>> {
        if self.holds_the_volume() {
            // One that cannot be read is no other test's note.
            let note = fs::read(self.root.join(NOTE))?;
            let note: Note = serde_json::from_slice(&note)?;
            return Ok((note.id == id).then_some(note));
        }
        if !is_empty(&self.root)? {
            return Ok(None);
        }
        let note = Note {
            id: id.to_owned(),
            started_at: now(),
            recovered_at: None,
        };
        self.write(NOTE, &note).map_err(std::io::Error::other)?;
        Ok(Some(note))
    }

    /// The test of `note` is gone on with, from what the volume says of it.
    fn take_up(&self, note: &Note) {
        let progress: Option<Progress> = self.read(PROGRESS);
        let mut report = TestReport::new(&note.id);
        report.started_at = Some(note.started_at.clone());
        report.recovered_at = note.recovered_at.clone();
        report.progress_at = progress.as_ref().map(|p| p.at.clone());
        let mut state = self.state();
        state.current = Some(report);
        state.reached = progress.map(|p| p.reached);
        state.kept = None;
    }

    fn set(&self, report: TestReport) {
        self.state().current = Some(report);
    }

    fn change(&self, id: &str, change: impl FnOnce(&mut TestReport)) {
        if let Some(current) = &mut self.state().current
            && current.id == id
        {
            change(current);
        }
    }
}

impl Asked for RestoreTest {
    fn desired(&self) -> Option<DesiredRestore> {
        self.state().desired.clone()
    }

    fn progressed(&self, id: &str, reached: Reached) {
        {
            let state = self.state();
            if state.current.as_ref().is_none_or(|c| c.id != id)
                || state.reached.as_ref() >= Some(&reached)
                || state.kept.is_some_and(|at| at.elapsed() < KEPT_EVERY)
            {
                return;
            }
        }
        // Written before it is said, and outside the lock that a report takes.
        let progress = Progress { reached, at: now() };
        if let Err(e) = self.write(PROGRESS, &progress) {
            log::info(&format!("how far the restore test is cannot be kept: {e}"));
            return;
        }
        let mut state = self.state();
        state.reached = Some(progress.reached);
        state.kept = Some(Instant::now());
        if let Some(report) = state.current.as_mut().filter(|c| c.id == id) {
            report.progress_at = Some(progress.at);
            report.reason = None;
        }
    }

    fn set_reason(&self, id: &str, reason: Reason) {
        self.change(id, |report| report.reason = Some(reason));
    }
}

/// Whether no database has been on the volume in `root`.
fn is_empty(root: &Path) -> std::io::Result<bool> {
    for entry in fs::read_dir(root)? {
        let name = entry?.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if OF_A_DATABASE.contains(&name) {
            return Ok(false);
        }
        if name.parse::<u32>().is_ok() {
            match fs::read_dir(root.join(name)) {
                Ok(mut inside) => {
                    if inside.next().is_some() {
                        return Ok(false);
                    }
                }
                Err(e) if e.kind() == ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backup::Location;
    use crate::restore::SourceBackup;

    fn volume(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("odb-test-of-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn wanted(id: &str) -> DesiredRestore {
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
            give_up_at: "2099-01-01T00:00:00Z".into(),
        }
    }

    #[test]
    fn only_an_empty_volume_is_claimed_and_by_one_test() {
        let dir = volume("claim");
        // As a new volume, and what the agent makes on it at every start.
        fs::create_dir_all(dir.join("lost+found")).unwrap();
        fs::create_dir_all(dir.join("18")).unwrap();
        let test = RestoreTest::new(&dir);
        assert!(!test.holds_the_volume());
        let note = test.claim("a").unwrap().unwrap();
        assert!(test.holds_the_volume());
        assert_eq!(test.claim("a").unwrap(), Some(note));
        assert_eq!(test.claim("other").unwrap(), None);

        for database in ["17/data", "backup-location.json", "restore-failed.json"] {
            let dir = volume("used");
            fs::create_dir_all(dir.join(database)).unwrap();
            let test = RestoreTest::new(&dir);
            assert_eq!(test.claim("a").unwrap(), None, "{database}");
            assert!(!test.holds_the_volume());
        }
    }

    #[test]
    fn what_an_earlier_attempt_had_done_is_no_progress() {
        let dir = volume("progress");
        let said = |test: &RestoreTest| test.report().unwrap().progress_at;
        let taken_up = || {
            let test = RestoreTest::new(&dir);
            test.desire(Some(&wanted("a")));
            let note = test.claim("a").unwrap().unwrap();
            test.take_up(&note);
            test
        };
        let segment = |n: u32| Reached::Replayed(format!("{n:024X}"));
        let test = taken_up();
        assert_eq!(said(&test), None);
        test.progressed("a", segment(2));
        let first = said(&test);
        assert!(first.is_some());

        // The next agent: its attempt fetches and replays what was had.
        let test = taken_up();
        assert_eq!(said(&test), first);
        for repeated in [Reached::Fetched(u64::MAX), segment(1), segment(2)] {
            test.set_reason("a", Reason::Internal);
            test.progressed("a", repeated);
            assert_eq!(test.report().unwrap().reason, Some(Reason::Internal));
        }
        test.progressed("a", Reached::Checked(1));
        assert_eq!(test.report().unwrap().reason, None);
    }

    #[test]
    fn a_test_is_never_running_and_its_verdict_stays() {
        let dir = volume("verdict");
        let test = RestoreTest::new(&dir);
        assert_eq!((test.report(), test.run_state()), (None, None));
        test.desire(Some(&wanted("a")));
        assert_eq!(
            serde_json::to_string(&test.report()).unwrap(),
            r#"{"id":"a","state":"fetching"}"#
        );
        assert_eq!(test.run_state(), Some(RunState::Starting));
        test.claim("a").unwrap();
        let mut verdict = TestReport::new("a");
        verdict.state = TestState::Passed;
        verdict.data_bytes = Some(1);
        test.write(VERDICT, &verdict).unwrap();

        // For the agent that starts next.
        let test = RestoreTest::new(&dir);
        assert_eq!(test.run_state(), Some(RunState::Stopped));
        test.desire(Some(&wanted("a")));
        assert_eq!(test.report(), Some(verdict));
        assert_eq!(test.run_state(), Some(RunState::Stopped));
        test.desire(None);
        assert_eq!(test.report(), None);
        assert_eq!(test.run_state(), Some(RunState::Stopped));
    }
}
