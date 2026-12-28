//! The base backups the service asks for, one after another on a thread of its
//! own. Nothing of them is kept on the instance: `backup.json` in the bucket
//! says that one is complete.

use super::archive::Archive;
use super::attempt::{Attempt, Kind, Record};
use super::reason::Reason;
use crate::config::Config;
use crate::engine::{Call, RunState};
use crate::log;
use crate::postgres::PostgresEngine;
use crate::settings::Settings;
use crate::time;
use crate::walg::Failure;
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

/// The most the service asks for at a time.
const AT_MOST: usize = 8;
const RETRY_MIN: Duration = Duration::from_secs(1);
const RETRY_MAX: Duration = Duration::from_secs(60);
/// A `give_up_at` further away than this is as good as this.
const FAR: Duration = Duration::from_secs(365 * 86_400);

/// One of the desired state's `backups`.
#[derive(Debug, Clone, Deserialize)]
pub struct DesiredBackup {
    pub id: String,
    pub kind: String,
    pub give_up_at: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BackupState {
    Waiting,
    Running,
    Complete,
    Failed,
}

/// One of a report's `backups`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BackupReport {
    pub id: String,
    pub state: BackupState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub restorable_from: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub completed_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<Reason>,
}

/// Why the earlier attempts failed, and how many there were.
#[derive(Debug, Clone, Copy, Default)]
struct Failed {
    reason: Option<Reason>,
    times: u32,
}

enum Phase {
    Waiting { failed: Failed, not_before: Instant },
    Running { started: SystemTime, failed: Failed },
    Complete(Box<Record>),
    Failed(Reason),
}

struct Job {
    id: String,
    /// `None` for a backup the agent cannot take: it is `failed`.
    kind: Option<Kind>,
    give_up_at: SystemTime,
    phase: Phase,
}

impl Job {
    fn new(desired: &DesiredBackup) -> Self {
        let kind = match desired.kind.as_str() {
            "scheduled" => Some(Kind::Scheduled),
            "on_demand" => Some(Kind::OnDemand),
            _ => None,
        }
        // It becomes part of a prefix.
        .filter(|_| is_an_id(&desired.id));
        Job {
            id: desired.id.clone(),
            kind,
            give_up_at: SystemTime::UNIX_EPOCH,
            phase: match kind {
                Some(_) => Phase::Waiting {
                    failed: Failed::default(),
                    not_before: Instant::now(),
                },
                None => Phase::Failed(Reason::Unsupported),
            },
        }
    }

    fn is_open(&self) -> bool {
        matches!(self.phase, Phase::Waiting { .. } | Phase::Running { .. })
    }

    fn report(&self) -> BackupReport {
        let mut report = BackupReport {
            id: self.id.clone(),
            state: BackupState::Waiting,
            started_at: None,
            restorable_from: None,
            completed_at: None,
            size_bytes: None,
            reason: None,
        };
        match &self.phase {
            Phase::Waiting { failed, .. } => report.reason = failed.reason,
            Phase::Running { started, .. } => {
                report.state = BackupState::Running;
                report.started_at = Some(time::format_utc(*started));
            }
            Phase::Complete(record) => {
                report.state = BackupState::Complete;
                report.started_at = Some(record.started_at.clone());
                report.restorable_from = Some(record.restorable_from.clone());
                report.completed_at = Some(record.completed_at.clone());
                report.size_bytes = Some(record.size_bytes);
            }
            Phase::Failed(reason) => {
                report.state = BackupState::Failed;
                report.reason = Some(*reason);
            }
        }
        report
    }
}

/// 1 to 64 letters, digits and hyphens.
fn is_an_id(id: &str) -> bool {
    (1..=64).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// What the desired state asks for, and how far each is.
pub struct Backups {
    archive: Arc<Archive>,
    jobs: Mutex<Vec<Job>>,
}

/// The job to work on next.
struct Next {
    id: String,
    kind: Kind,
    /// Its `give_up_at` has passed: it is only looked up.
    over: bool,
}

impl Backups {
    pub fn new(archive: Arc<Archive>) -> Arc<Self> {
        Arc::new(Self {
            archive,
            jobs: Mutex::default(),
        })
    }

    fn jobs(&self) -> MutexGuard<'_, Vec<Job>> {
        self.jobs.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Takes in the backups of a desired state. One left out is forgotten, and
    /// its attempt ended.
    pub fn desire(&self, desired: &[DesiredBackup]) {
        let mut jobs = self.jobs();
        let mut before = std::mem::take(&mut *jobs);
        for wanted in desired.iter().take(AT_MOST) {
            let known = before.iter().position(|job| job.id == wanted.id);
            let mut job = known.map_or_else(|| Job::new(wanted), |i| before.remove(i));
            // The service may move it. One that cannot be read has passed.
            job.give_up_at = time::parse_utc(&wanted.give_up_at).unwrap_or(SystemTime::UNIX_EPOCH);
            jobs.push(job);
        }
        drop(jobs);
        self.settle();
    }

    /// Why no backup that is asked for can be had, while that holds.
    fn condition(&self) -> Option<Reason> {
        if self.archive.is_data_missing() {
            Some(Reason::DataMissing)
        } else if self.archive.has_other_bucket() {
            Some(Reason::LocationChanged)
        } else {
            None
        }
    }

    /// Fails what waits or runs while a condition holds, for good: the service
    /// takes the first `failed` as final.
    fn settle(&self) {
        if let Some(reason) = self.condition() {
            for job in self.jobs().iter_mut().filter(|job| job.is_open()) {
                job.phase = Phase::Failed(reason);
            }
        }
    }

    /// The reports' `backups`; nothing without a location or a backup asked for.
    pub fn report(&self) -> Option<Vec<BackupReport>> {
        self.archive.location()?;
        self.settle();
        let condition = self.condition();
        let reports: Vec<BackupReport> = self
            .jobs()
            .iter()
            .map(|job| match condition {
                // Also a complete one: the service would look for it elsewhere.
                Some(reason) => BackupReport {
                    state: BackupState::Failed,
                    started_at: None,
                    restorable_from: None,
                    completed_at: None,
                    size_bytes: None,
                    reason: Some(reason),
                    ..job.report()
                },
                None => job.report(),
            })
            .collect();
        (!reports.is_empty()).then_some(reports)
    }

    /// The first in the order given that is not done, once its wait is over.
    /// One whose time is up does not wait for those before it.
    fn next(&self) -> Option<Next> {
        let jobs = self.jobs();
        let now = SystemTime::now();
        let over = jobs.iter().find(|j| j.is_open() && j.give_up_at <= now);
        let job = over.or_else(|| jobs.iter().find(|j| j.is_open()))?;
        if let Phase::Waiting { not_before, .. } = job.phase
            && over.is_none()
            && not_before > Instant::now()
        {
            return None;
        }
        Some(Next {
            id: job.id.clone(),
            kind: job.kind?,
            over: over.is_some(),
        })
    }

    fn change(&self, id: &str, change: impl FnOnce(&mut Job)) {
        if let Some(job) = self.jobs().iter_mut().find(|j| j.id == id && j.is_open()) {
            change(job);
        }
    }

    /// Until when the work on `id` may go on: not at all once it is withdrawn or
    /// failed. One that is only looked up has the time of its calls.
    fn until(&self, id: &str, over: bool) -> Instant {
        let now = Instant::now();
        if self.condition().is_some() {
            return now;
        }
        let jobs = self.jobs();
        let Some(job) = jobs.iter().find(|j| j.id == id && j.is_open()) else {
            return now;
        };
        if over {
            return now + FAR;
        }
        let left = job
            .give_up_at
            .duration_since(SystemTime::now())
            .unwrap_or_default();
        now + left.min(FAR)
    }

    /// An attempt begins.
    fn start(&self, id: &str, started: SystemTime) {
        self.change(id, |job| {
            if let Phase::Waiting { failed, .. } = job.phase {
                job.phase = Phase::Running { started, failed };
            }
        });
    }

    fn complete(&self, id: &str, record: Record) {
        self.change(id, |job| job.phase = Phase::Complete(Box::new(record)));
    }

    /// An attempt failed, or one whose time is up found no backup.
    fn fail(&self, id: &str, reason: Reason) {
        self.change(id, |job| {
            let failed = match job.phase {
                Phase::Waiting { failed, .. } | Phase::Running { failed, .. } => failed,
                _ => Failed::default(),
            };
            if job.give_up_at <= SystemTime::now() {
                // What an ended attempt says is that its time ran out.
                job.phase = Phase::Failed(failed.reason.unwrap_or(reason));
                return;
            }
            let wait = RETRY_MIN
                .saturating_mul(1 << failed.times.min(6))
                .min(RETRY_MAX);
            job.phase = Phase::Waiting {
                failed: Failed {
                    reason: Some(reason),
                    times: failed.times + 1,
                },
                not_before: Instant::now() + wait,
            };
        });
    }
}

struct Worker {
    backups: Arc<Backups>,
    settings: Settings,
    config: Config,
    engine: PostgresEngine,
    stopping: Arc<AtomicBool>,
}

impl Worker {
    /// One step on one job. No two attempts run at once: all are on this
    /// thread, and a call ends with every process it started.
    fn step(&mut self) {
        self.backups.settle();
        let Some(location) = self.backups.archive.location() else {
            return;
        };
        let Some(next) = self.backups.next() else {
            return;
        };
        let (backups, stopping) = (self.backups.clone(), self.stopping.clone());
        let attempt = Attempt {
            settings: &self.settings,
            config: &self.config,
            location: &location,
            archive: &backups.archive,
            id: &next.id,
            kind: next.kind,
        };
        let (small, segment) = (
            self.settings.walg_timeout,
            self.settings.walg_segment_timeout,
        );
        let mut deadline = |call: Call| {
            let now = Instant::now();
            if stopping.load(Ordering::SeqCst) {
                return now;
            }
            let until = backups.until(&next.id, next.over);
            match call {
                Call::Small => until.min(now + small),
                Call::Segment => until.min(now + segment),
                Call::BaseBackup => until,
            }
        };
        let taken = match attempt.existing(&mut deadline) {
            Ok(Some(record)) => Ok(record),
            Ok(None) if next.over => Err(Failure::new(Reason::TimedOut, "give_up_at passed")),
            // Also one not known to run: its start just failed.
            Ok(None) if !matches!(self.engine.run_state(), Ok(RunState::Running)) => Err(
                Failure::new(Reason::EngineUnavailable, "the engine does not run"),
            ),
            Ok(None) => {
                let started = SystemTime::now();
                backups.start(&next.id, started);
                log::info(&format!("the base backup {} is taken", next.id));
                attempt.take(&mut self.engine, started, &mut deadline)
            }
            Err(e) => Err(e),
        };
        // A stop ends the attempt, which says nothing of the backup.
        if stopping.load(Ordering::SeqCst) {
            return;
        }
        match taken {
            Ok(record) => {
                log::info(&format!("the base backup {} is complete", next.id));
                backups.complete(&next.id, record);
            }
            Err(mut failure) => {
                // A call ended at `give_up_at` says nothing of the storage.
                if failure.reason == Reason::StorageUnreachable
                    && backups.until(&next.id, next.over) <= Instant::now()
                {
                    failure.reason = Reason::TimedOut;
                }
                log::info(&format!("the base backup {} failed: {failure}", next.id));
                backups.fail(&next.id, failure.reason);
            }
        }
    }
}

/// Takes what is asked for, from now on, on a thread of its own.
pub fn take_backups(
    backups: Arc<Backups>,
    settings: Settings,
    config: Config,
    engine: PostgresEngine,
    stopping: Arc<AtomicBool>,
) {
    let mut worker = Worker {
        backups,
        settings,
        config,
        engine,
        stopping,
    };
    thread::spawn(move || {
        while !worker.stopping.load(Ordering::SeqCst) {
            worker.step();
            thread::sleep(Duration::from_millis(200));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backup::Location;
    use std::fs;
    use std::path::PathBuf;

    /// Backups of a database with a location.
    fn backups(name: &str) -> (Arc<Backups>, Arc<Archive>) {
        let dir = std::env::temp_dir().join(format!("odb-jobs-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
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
        let archive = Archive::open(&settings, dir.join("pg_wal")).unwrap();
        archive.desire(Some(&location("first")));
        (Backups::new(archive.clone()), archive)
    }

    fn location(bucket: &str) -> Location {
        Location {
            endpoint: "https://storage.example".into(),
            region: "r1".into(),
            bucket: bucket.into(),
        }
    }

    fn wanted(id: &str, give_up_at: &str) -> DesiredBackup {
        DesiredBackup {
            id: id.into(),
            kind: "scheduled".into(),
            give_up_at: give_up_at.into(),
        }
    }

    const LATER: &str = "2099-01-01T00:00:00Z";
    const PAST: &str = "2000-01-01T00:00:00Z";

    fn states(backups: &Backups) -> Vec<(String, BackupState, Option<Reason>)> {
        backups
            .report()
            .unwrap_or_default()
            .into_iter()
            .map(|b| (b.id, b.state, b.reason))
            .collect()
    }

    #[test]
    fn they_are_taken_in_the_order_given_and_a_withdrawn_one_is_ended() {
        let (backups, _) = backups("order");
        backups.desire(&[wanted("a", LATER), wanted("b", LATER)]);
        assert_eq!(backups.next().unwrap().id, "a");
        backups.start("a", SystemTime::now());
        assert!(backups.until("a", false) > Instant::now() + Duration::from_secs(60));
        backups.desire(&[wanted("b", LATER)]);
        assert!(backups.until("a", false) <= Instant::now());
        assert_eq!(backups.next().unwrap().id, "b");
        backups.desire(&[]);
        assert!(backups.next().is_none());
        assert_eq!(backups.report(), None);
    }

    #[test]
    fn a_failed_attempt_is_repeated_until_give_up_at() {
        let (backups, _) = backups("retry");
        backups.desire(&[wanted("a", LATER), wanted("b", LATER)]);
        backups.start("a", SystemTime::now());
        backups.fail("a", Reason::StorageRefused);
        assert_eq!(
            states(&backups)[0],
            (
                "a".into(),
                BackupState::Waiting,
                Some(Reason::StorageRefused)
            )
        );
        // It waits, and the one after it with it.
        assert!(backups.next().is_none());
        backups.desire(&[wanted("a", PAST), wanted("b", LATER)]);
        assert!(backups.next().unwrap().over);
        backups.fail("a", Reason::TimedOut);
        assert_eq!(
            states(&backups)[0],
            (
                "a".into(),
                BackupState::Failed,
                Some(Reason::StorageRefused)
            )
        );
        // Final, whatever the service says next.
        backups.desire(&[wanted("a", LATER)]);
        assert_eq!(states(&backups)[0].1, BackupState::Failed);
        backups.desire(&[wanted("c", PAST)]);
        backups.fail("c", Reason::TimedOut);
        assert_eq!(states(&backups)[0].2, Some(Reason::TimedOut));
    }

    #[test]
    fn what_cannot_be_taken_is_failed_at_once() {
        let (backups, archive) = backups("at-once");
        let mut unknown = wanted("a", LATER);
        unknown.kind = "differential".into();
        backups.desire(&[unknown, wanted("b/c", LATER), wanted("d", LATER)]);
        let unsupported = Some(Reason::Unsupported);
        assert_eq!(states(&backups)[0].2, unsupported);
        assert_eq!(states(&backups)[1].2, unsupported);
        assert_eq!(backups.next().unwrap().id, "d");

        archive.desire(Some(&location("second")));
        let changed = Some(Reason::LocationChanged);
        assert!(states(&backups).iter().all(|s| s.2 == changed));
        assert!(backups.next().is_none());
        // Also after the condition has passed.
        archive.desire(Some(&location("first")));
        assert_eq!(states(&backups)[2].1, BackupState::Failed);
    }
}
