//! How often the agent asks the service, and how it backs off.

use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::time::Duration;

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
    /// How long before a report its measurements are asked for.
    pub measure_lead: Duration,
}

impl Default for Timings {
    fn default() -> Self {
        Self {
            interval: Duration::from_secs(15),
            tick: Duration::from_secs(1),
            backoff_first: Duration::from_secs(1),
            backoff_max: Duration::from_secs(60),
            change_gap: Duration::from_secs(2),
            measure_lead: Duration::from_secs(5),
        }
    }
}

impl Timings {
    /// Doubles from the first to the longest wait; of it, at least half, and a
    /// random share of the rest.
    pub(super) fn backoff(&self, failures: u32) -> Duration {
        let full = self
            .backoff_first
            .saturating_mul(1 << failures.saturating_sub(1).min(16))
            .min(self.backoff_max);
        // The standard library's per-instance hashing keys: random enough for jitter.
        let random = RandomState::new().build_hasher().finish() % 1000;
        full / 2 + full / 2 * random as u32 / 1000
    }
}
