//! The thread that reads the desired state and reports, every 15 seconds, and
//! reports at once when the engine's state or health, the administrator's
//! password or the certificate changes. After a failure it backs off from 1 second to 60, with jitter.

use super::api::{DesiredState, Health, Report};
use super::client::{Client, Failure};
use super::timings::Timings;
use crate::backup::{ArchiveReport, BackupReport, BackupState};
use crate::engine::RunState;
use crate::measure::Measurements;
use crate::restore::{RestoreReport, RestoreState};
use crate::restore_test::{TestReport, TestState};
use crate::time;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

/// What a report says of a running engine besides its state.
#[derive(Debug, Clone, Default)]
pub struct Details {
    pub version: Option<String>,
    pub pending_restart: Vec<String>,
    /// The engine could not be asked.
    pub failed: bool,
}

/// Where the reporter learns how the engine is.
pub trait Source: Send {
    /// Cheap: asked every second.
    fn state(&mut self) -> RunState;
    /// Asked for a report of a running engine.
    fn details(&mut self) -> Details;
    /// The archive of the log, for the report being sent. Must not wait.
    fn archive(&mut self) -> Option<ArchiveReport> {
        None
    }
    /// The base backups asked for. Cheap, asked every second: a change of one's
    /// state is reported at once.
    fn backups(&mut self) -> Option<Vec<BackupReport>> {
        None
    }
    /// The restore asked for. Cheap, asked every second: a change of its state
    /// is reported at once.
    fn restore(&mut self) -> Option<RestoreReport> {
        None
    }
    /// A restore is asked for that did not make this database.
    fn restore_not_made(&mut self) -> bool {
        false
    }
    /// The restore test asked for. Cheap, asked every second: a change of its
    /// state is reported at once. With one, a report says nothing else but how
    /// the engine is.
    fn restore_test(&mut self) -> Option<TestReport> {
        None
    }
    /// Takes in a desired state for this engine, as soon as it is read: the
    /// report that follows already knows what it asks for.
    fn read(&mut self, _desired: &DesiredState) {}
    /// Asked for ahead of a report: measurements are wanted for it. Must not
    /// wait.
    fn request_measurements(&mut self) {}
    /// What has been measured by now, for the report being sent. Must not wait.
    fn take_measurements(&mut self) -> Option<Measurements> {
        None
    }
}

/// The largest report the service takes.
const MAX_REPORT: usize = 16 * 1024;

#[derive(Default)]
struct Shared {
    /// The last desired state read, and how many have been read.
    desired: Mutex<(u64, Option<Arc<DesiredState>>)>,
    /// The engine is not as desired.
    degraded: AtomicBool,
    /// The version of the administrator's password set since the agent started.
    admin_version: Mutex<Option<String>>,
    /// The expiry of the certificate the engine serves, as the service wrote it.
    certificate: Mutex<Option<String>>,
    finish: AtomicBool,
    finished: AtomicBool,
}

impl Shared {
    fn desired(&self) -> MutexGuard<'_, (u64, Option<Arc<DesiredState>>)> {
        lock(&self.desired)
    }

    fn admin_version(&self) -> Option<String> {
        lock(&self.admin_version).clone()
    }

    fn certificate(&self) -> Option<String> {
        lock(&self.certificate).clone()
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Drops the verifier of a password that is set: it is not kept longer than it
/// is needed.
fn forget_verifier(desired: &mut DesiredState, set: Option<&str>) {
    if let Some(admin) = &mut desired.admin
        && Some(admin.password_version.as_str()) == set
    {
        admin.password_verifier = None;
    }
}

/// The rest of the agent's side of the thread.
pub struct Handle {
    shared: Arc<Shared>,
}

impl Handle {
    /// The desired state, when one was read since the call that last saw `seen`.
    pub fn newer_than(&self, seen: &mut u64) -> Option<Arc<DesiredState>> {
        let desired = self.shared.desired();
        if desired.0 == *seen {
            return None;
        }
        *seen = desired.0;
        desired.1.clone()
    }

    /// Whether the engine is as desired, for the reports' health.
    pub fn set_degraded(&self, degraded: bool) {
        self.shared.degraded.store(degraded, Ordering::SeqCst);
    }

    /// The engine has committed the password of this version.
    pub fn set_admin_password_version(&self, version: &str) {
        *lock(&self.shared.admin_version) = Some(version.to_owned());
        if let Some(desired) = &mut self.shared.desired().1 {
            forget_verifier(Arc::make_mut(desired), Some(version));
        }
    }

    /// The engine serves a certificate that expires at `expires_at`, or none.
    pub fn set_certificate(&self, expires_at: Option<&str>) {
        *lock(&self.shared.certificate) = expires_at.map(str::to_owned);
    }

    /// Reports the engine's last state and ends the thread, waiting at most `limit`.
    pub fn finish(&self, limit: Duration) {
        self.shared.finish.store(true, Ordering::SeqCst);
        let deadline = Instant::now() + limit;
        while !self.shared.finished.load(Ordering::SeqCst) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
    }
}

/// Starts the thread. `stopping` says that the agent was asked to stop: an
/// engine that then accepts no connections is stopped, not starting. `engine`
/// names the image's: a desired state for another is neither acted on nor
/// reported to.
pub fn spawn(
    client: Client,
    source: Box<dyn Source>,
    engine: (String, u32),
    stopping: Arc<AtomicBool>,
    timings: Timings,
    log: Box<dyn Fn(&str) + Send>,
) -> Handle {
    let shared = Arc::new(Shared::default());
    let reporter = Reporter {
        client,
        source,
        engine,
        stopping,
        timings,
        log,
        shared: shared.clone(),
        other_engine: false,
        wanted_admin: None,
        refused: None,
        attempted: None,
    };
    thread::spawn(move || reporter.run());
    Handle { shared }
}

/// The state, the health, the password's version, the certificate's expiry and
/// the states of the backups, of the restore and of the restore test.
type Seen = (
    RunState,
    Health,
    Option<String>,
    Option<String>,
    Vec<(String, BackupState)>,
    Option<(String, RestoreState)>,
    Option<(String, TestState)>,
);

struct Reporter {
    client: Client,
    source: Box<dyn Source>,
    engine: (String, u32),
    stopping: Arc<AtomicBool>,
    timings: Timings,
    log: Box<dyn Fn(&str) + Send>,
    shared: Arc<Shared>,
    /// The desired state is another engine's.
    other_engine: bool,
    /// The version of the administrator's password the service names.
    wanted_admin: Option<String>,
    /// A report the service refused: not sent again unchanged.
    refused: Option<Report>,
    /// What of the last report, sent or tried, makes a change worth another.
    attempted: Option<Seen>,
}

impl Reporter {
    fn run(mut self) {
        let mut due = Instant::now();
        let mut hold = due;
        let mut reported = due;
        let mut failures = 0u32;
        // The report the last measurements were asked for.
        let mut measured_for = None;
        while !self.shared.finish.load(Ordering::SeqCst) {
            let state = self.state();
            let now = Instant::now();
            let changed = Some(self.seen(state)) != self.attempted;
            let poll = now >= due;
            if measured_for != Some(due) && now + self.timings.measure_lead >= due {
                measured_for = Some(due);
                self.source.request_measurements();
            }
            if now >= hold && (poll || (changed && now >= reported + self.timings.change_gap)) {
                reported = now;
                match self.round(state, poll) {
                    Ok(()) => {
                        if poll {
                            if failures > 0 {
                                (self.log)("the database service answers again");
                            }
                            failures = 0;
                            due = now + self.timings.interval;
                        }
                    }
                    Err(failure) => {
                        failures = failures.saturating_add(1);
                        let wait = match failure {
                            Failure::TooManyRequests(wait) => wait,
                            Failure::Unavailable(wait) => wait + self.timings.backoff(failures),
                            _ => self.timings.backoff(failures),
                        };
                        (self.log)(&format!("the database service: {failure}"));
                        hold = Instant::now() + wait;
                        due = hold;
                    }
                }
            }
            self.pause();
        }
        // The last word, unless the service asked to be left alone.
        if Instant::now() >= hold {
            let state = self.state();
            if let Err(failure) = self.round(state, false) {
                (self.log)(&format!("the database service: {failure}"));
            }
        }
        self.shared.finished.store(true, Ordering::SeqCst);
    }

    /// Sleeps until the next look at the state, or the end.
    fn pause(&self) {
        let until = Instant::now() + self.timings.tick;
        while Instant::now() < until && !self.shared.finish.load(Ordering::SeqCst) {
            thread::sleep(Duration::from_millis(20).min(self.timings.tick));
        }
    }

    fn state(&mut self) -> RunState {
        match self.source.state() {
            RunState::Starting if self.stopping.load(Ordering::SeqCst) => RunState::Stopped,
            state => state,
        }
    }

    /// Whether the engine is not as desired: parameters it refused, a password
    /// that is not set, a restore that did not make it, or no certificate that
    /// is valid.
    fn degraded(&mut self) -> bool {
        let password_waits =
            self.wanted_admin.is_some() && self.wanted_admin != self.shared.admin_version();
        let certified = self
            .shared
            .certificate()
            .and_then(|at| time::parse_utc(&at))
            .is_some_and(|at| at > SystemTime::now());
        self.shared.degraded.load(Ordering::SeqCst)
            || password_waits
            || !certified
            || self.source.restore_not_made()
    }

    fn seen(&mut self, state: RunState) -> Seen {
        let degraded = self.degraded();
        let health = Report::new(self.engine.1, state, degraded, None, Vec::new()).health;
        (
            state,
            health,
            self.shared.admin_version(),
            self.shared.certificate(),
            self.source
                .backups()
                .unwrap_or_default()
                .into_iter()
                .map(|b| (b.id, b.state))
                .collect(),
            self.source.restore().map(|r| (r.id, r.state)),
            self.source.restore_test().map(|t| (t.id, t.state)),
        )
    }

    /// Reads the desired state, when `poll`, and reports.
    fn round(&mut self, state: RunState, poll: bool) -> Result<(), Failure> {
        let mut failed = None;
        if poll {
            let set = self.shared.admin_version();
            match self.client.desired_state(set.as_deref()) {
                Ok(mut desired) => {
                    let other = desired.engine != self.engine.0;
                    if other && !self.other_engine {
                        (self.log)(
                            "the desired state is another engine's: nothing is changed or reported",
                        );
                    }
                    self.other_engine = other;
                    self.wanted_admin = desired.admin.as_ref().map(|a| a.password_version.clone());
                    forget_verifier(&mut desired, set.as_deref());
                    if !other {
                        self.source.read(&desired);
                    }
                    let mut slot = self.shared.desired();
                    *slot = (slot.0 + 1, Some(Arc::new(desired)));
                }
                Err(e) if e.ends_the_round() => return Err(e),
                Err(e) => failed = Some(e),
            }
        }
        if !self.other_engine {
            self.send(state, poll)?;
        }
        failed.map_or(Ok(()), Err)
    }

    /// With `measure`, the report takes what has been measured.
    fn send(&mut self, state: RunState, measure: bool) -> Result<(), Failure> {
        if let Some(test) = self.source.restore_test() {
            return self.send_test(state, test);
        }
        let details = if state == RunState::Running {
            self.source.details()
        } else {
            Details::default()
        };
        let degraded = details.failed || self.degraded();
        let mut report = Report::new(
            self.engine.1,
            state,
            degraded,
            details.version.as_deref(),
            details.pending_restart,
        );
        self.attempted = Some(self.seen(state));
        report.admin_password_version = self.shared.admin_version();
        // An engine that accepts no connections serves none.
        report.certificate_expires_at = self
            .shared
            .certificate()
            .filter(|_| state == RunState::Running);
        report.archive = self.source.archive();
        report.backups = self.source.backups();
        report.restore = self.source.restore();
        // Without the measurements, which differ from report to report.
        if self.refused.as_ref() == Some(&report) {
            return Ok(());
        }
        let unmeasured = report.clone();
        if measure {
            report.measurements = self.source.take_measurements().and_then(|mut m| {
                if state != RunState::Running {
                    m.leave_out_the_engines();
                }
                (!m.is_empty()).then_some(m)
            });
            if serde_json::to_vec(&report).is_ok_and(|body| body.len() > MAX_REPORT) {
                report.measurements = None;
            }
        }
        self.post(&report, unmeasured)
    }

    /// The report of a restore test, in which the engine is never running.
    fn send_test(&mut self, state: RunState, test: TestReport) -> Result<(), Failure> {
        // A database that was running until the test was asked for.
        let state = match state {
            RunState::Running => RunState::Starting,
            state => state,
        };
        self.attempted = Some(self.seen(state));
        let mut report = Report::new(self.engine.1, state, false, None, Vec::new());
        report.restore_test = Some(test);
        if self.refused.as_ref() == Some(&report) {
            return Ok(());
        }
        self.post(&report, report.clone())
    }

    /// Sends `report`, which without its measurements is `unmeasured`.
    fn post(&mut self, report: &Report, unmeasured: Report) -> Result<(), Failure> {
        match self.client.report(report) {
            Ok(()) => self.refused = None,
            Err(Failure::Refused(why)) => {
                (self.log)(&format!("the database service refused the report: {why}"));
                self.refused = Some(unmeasured);
            }
            Err(e) => return Err(e),
        }
        Ok(())
    }
}
