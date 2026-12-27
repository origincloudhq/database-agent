//! The thread that gets the engine's certificate: as soon as the agent has
//! none, and again from the time the service named with the last one. Each
//! request has a new key. What it gets it hands to the agent's main loop, which
//! alone changes the engine, and waits to hear what became of it.

use super::client::{Client, Failure};
use super::timings::Timings;
use crate::certificate::{Certificate, Request};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

enum Stage {
    /// To ask from this time on; at once without one.
    Waiting(Option<SystemTime>),
    /// Got, and not yet taken.
    Offered(Box<Certificate>),
    /// Taken: the main loop is putting it in place.
    Taken,
}

struct State {
    stage: Stage,
    /// No request before this.
    hold: Instant,
    failures: u32,
}

/// The rest of the agent's side of the thread.
pub struct Certifier {
    state: Arc<Mutex<State>>,
    timings: Timings,
}

fn lock(state: &Mutex<State>) -> MutexGuard<'_, State> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Certifier {
    /// A new certificate, once.
    pub fn take(&self) -> Option<Certificate> {
        let mut state = lock(&self.state);
        match std::mem::replace(&mut state.stage, Stage::Taken) {
            Stage::Offered(certificate) => Some(*certificate),
            other => {
                state.stage = other;
                None
            }
        }
    }

    /// The one taken is in place: the next is asked for from `renew_after` on.
    pub fn accepted(&self, renew_after: SystemTime) {
        let mut state = lock(&self.state);
        state.stage = Stage::Waiting(Some(renew_after));
        state.failures = 0;
        // Whatever the service says: not one request after the other.
        state.hold = Instant::now() + self.timings.backoff_max;
    }

    /// The one taken, or the one in place, does not work: ask again, backing off.
    pub fn rejected(&self) {
        let mut state = lock(&self.state);
        state.stage = Stage::Waiting(None);
        state.failures = state.failures.saturating_add(1);
        state.hold = Instant::now() + self.timings.backoff(state.failures);
    }
}

/// Starts the thread. `renew_after` is that of the certificate the agent has.
pub fn spawn_certifier(
    client: Client,
    renew_after: Option<SystemTime>,
    timings: Timings,
    log: Box<dyn Fn(&str) + Send>,
) -> Certifier {
    let state = Arc::new(Mutex::new(State {
        stage: Stage::Waiting(renew_after),
        hold: Instant::now(),
        failures: 0,
    }));
    let shared = state.clone();
    thread::spawn(move || run(client, &shared, timings, log));
    Certifier { state, timings }
}

fn run(mut client: Client, state: &Mutex<State>, timings: Timings, log: Box<dyn Fn(&str) + Send>) {
    // What was logged last: a service that stays as it is is not logged each time.
    let mut said = String::new();
    loop {
        let due = {
            let state = lock(state);
            matches!(state.stage, Stage::Waiting(at) if at.is_none_or(|at| SystemTime::now() >= at))
                && Instant::now() >= state.hold
        };
        if due {
            let asked = request(&mut client);
            let mut state = lock(state);
            match asked {
                Ok(certificate) => {
                    state.stage = Stage::Offered(Box::new(certificate));
                    said.clear();
                }
                Err((why, failure)) => {
                    state.failures = state.failures.saturating_add(1);
                    state.hold = Instant::now() + wait(&timings, state.failures, failure);
                    if why != said {
                        log(&format!("no certificate: {why}"));
                        said = why;
                    }
                }
            }
        }
        thread::sleep(timings.tick);
    }
}

/// How long to wait after a request that brought none.
fn wait(timings: &Timings, failures: u32, failure: Option<Failure>) -> Duration {
    match failure {
        Some(Failure::TooManyRequests(wait)) => wait,
        Some(Failure::Unavailable(wait)) => wait + timings.backoff(failures),
        _ => timings.backoff(failures),
    }
}

/// An error says why, and how the service failed when it was the service.
fn request(client: &mut Client) -> Result<Certificate, (String, Option<Failure>)> {
    let made = Request::generate().map_err(|e| (e.to_string(), None))?;
    let issued = client
        .certificate(&made.request)
        .map_err(|e| (e.to_string(), Some(e)))?;
    Certificate::new(
        &made.key,
        &issued.certificate_chain,
        &issued.renew_after,
        &issued.expires_at,
    )
    .map_err(|e| (e.to_string(), None))
}
