//! The thread that reads the desired state and reports, every 15 seconds, and
//! reports at once when the engine's state or health changes. After a failure
//! it backs off from 1 second to 60, with jitter.

use super::api::{DesiredState, Health, Report};
use super::client::{Client, Failure};
use crate::engine::RunState;
use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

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
}

#[derive(Debug, Clone, Copy)]
pub struct Timings {
    /// Between two rounds of reading and reporting.
    pub interval: Duration,
    /// How often the state is looked at.
    pub tick: Duration,
    pub backoff_first: Duration,
    pub backoff_max: Duration,
    /// Between two reports for a change: the service takes 30 requests a minute.
    pub change_gap: Duration,
}

impl Default for Timings {
    fn default() -> Self {
        Self {
            interval: Duration::from_secs(15),
            tick: Duration::from_secs(1),
            backoff_first: Duration::from_secs(1),
            backoff_max: Duration::from_secs(60),
            change_gap: Duration::from_secs(2),
        }
    }
}

#[derive(Default)]
struct Shared {
    /// The last desired state read, and how many have been read.
    desired: Mutex<(u64, Option<Arc<DesiredState>>)>,
    /// The engine is not as desired.
    degraded: AtomicBool,
    finish: AtomicBool,
    finished: AtomicBool,
}

impl Shared {
    fn desired(&self) -> MutexGuard<'_, (u64, Option<Arc<DesiredState>>)> {
        self.desired.lock().unwrap_or_else(PoisonError::into_inner)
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
        refused: None,
        attempted: None,
    };
    thread::spawn(move || reporter.run());
    Handle { shared }
}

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
    /// A report the service refused: not sent again unchanged.
    refused: Option<Report>,
    /// The state and health last reported, or tried to.
    attempted: Option<(RunState, Health)>,
}

impl Reporter {
    fn run(mut self) {
        let mut due = Instant::now();
        let mut hold = due;
        let mut reported = due;
        let mut failures = 0u32;
        while !self.shared.finish.load(Ordering::SeqCst) {
            let state = self.state();
            let now = Instant::now();
            let changed = self.attempted != Some((state, self.health(state)));
            let poll = now >= due;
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
                            Failure::Unavailable(wait) => wait + self.backoff(failures),
                            _ => self.backoff(failures),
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

    fn health(&self, state: RunState) -> Health {
        Report::new(
            self.engine.1,
            state,
            self.shared.degraded.load(Ordering::SeqCst),
            None,
            Vec::new(),
        )
        .health
    }

    /// Reads the desired state, when `poll`, and reports.
    fn round(&mut self, state: RunState, poll: bool) -> Result<(), Failure> {
        let mut failed = None;
        if poll {
            match self.client.desired_state() {
                Ok(desired) => {
                    let other = desired.engine != self.engine.0;
                    if other && !self.other_engine {
                        (self.log)(
                            "the desired state is another engine's: nothing is changed or reported",
                        );
                    }
                    self.other_engine = other;
                    let mut slot = self.shared.desired();
                    *slot = (slot.0 + 1, Some(Arc::new(desired)));
                }
                Err(e) if e.ends_the_round() => return Err(e),
                Err(e) => failed = Some(e),
            }
        }
        if !self.other_engine {
            self.send(state)?;
        }
        failed.map_or(Ok(()), Err)
    }

    fn send(&mut self, state: RunState) -> Result<(), Failure> {
        let details = if state == RunState::Running {
            self.source.details()
        } else {
            Details::default()
        };
        let report = Report::new(
            self.engine.1,
            state,
            details.failed || self.shared.degraded.load(Ordering::SeqCst),
            details.version.as_deref(),
            details.pending_restart,
        );
        self.attempted = Some((state, self.health(state)));
        if self.refused.as_ref() == Some(&report) {
            return Ok(());
        }
        match self.client.report(&report) {
            Ok(()) => self.refused = None,
            Err(Failure::Refused(why)) => {
                (self.log)(&format!("the database service refused the report: {why}"));
                self.refused = Some(report);
            }
            Err(e) => return Err(e),
        }
        Ok(())
    }

    /// Doubles from the first to the longest wait; of it, at least half, and a
    /// random share of the rest.
    fn backoff(&self, failures: u32) -> Duration {
        let full = self
            .timings
            .backoff_first
            .saturating_mul(1 << failures.saturating_sub(1).min(16))
            .min(self.timings.backoff_max);
        // The standard library's per-instance hashing keys: random enough for jitter.
        let random = RandomState::new().build_hasher().finish() % 1000;
        full / 2 + full / 2 * random as u32 / 1000
    }
}
