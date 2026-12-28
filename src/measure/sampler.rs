//! The thread that measures, so that no measurement holds up a report: the
//! reporter asks for one ahead of its next report, and takes what is there when
//! it sends it.

use super::{Counter, EngineReading, Level, Measurements, Run, node};
use crate::error::Result;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

/// How long one measurement may take.
const TIMEOUT: Duration = Duration::from_secs(5);
/// Between the starts of two measurements, at least.
const GAP: Duration = Duration::from_secs(10);
/// Between two tries of the engine's first read.
const FIRST_READ_RETRY: Duration = Duration::from_secs(1);
/// An older measurement is not reported: it would be an older value again.
const MAX_AGE: Duration = Duration::from_secs(8);

/// Reads the engine's counters and connections within the given time.
pub type ReadEngine = Box<dyn FnMut(Duration) -> Result<EngineReading> + Send>;

type Slot = Arc<Mutex<Option<(Instant, Measurements)>>>;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The reporter's side of the thread.
pub struct Sampler {
    requests: SyncSender<()>,
    slot: Slot,
}

impl Sampler {
    /// Starts the run. `ready` is set once the agent has done what it does in
    /// the engine at its start: the engine is read from then on.
    /// `failed_logins` is the count from the engine's log, which the agent
    /// starts again at 0 when it sets `ready`.
    pub fn start(
        volume: PathBuf,
        read_engine: ReadEngine,
        ready: Arc<AtomicBool>,
        failed_logins: Arc<AtomicU64>,
    ) -> std::io::Result<Self> {
        let (requests, asked) = mpsc::sync_channel(1);
        let slot = Slot::default();
        let mut worker = Worker {
            run: Run::new()?,
            volume,
            read_engine,
            ready,
            failed_logins,
            storage: None,
            slot: slot.clone(),
            engine_read: false,
        };
        thread::spawn(move || worker.run(&asked));
        Ok(Self { requests, slot })
    }

    /// Asks for a measurement. Does not wait.
    pub fn request(&self) {
        let _ = self.requests.try_send(());
    }

    /// What has been measured by now, once.
    pub fn take(&self) -> Option<Measurements> {
        lock(&self.slot)
            .take()
            .filter(|(at, m)| at.elapsed() <= MAX_AGE && !m.is_empty())
            .map(|(_, m)| m)
    }
}

struct Worker {
    run: Run,
    volume: PathBuf,
    read_engine: ReadEngine,
    ready: Arc<AtomicBool>,
    failed_logins: Arc<AtomicU64>,
    /// The answer of a `statvfs` that has not returned yet: a hung volume
    /// holds its own thread, not the measuring.
    storage: Option<Receiver<Option<u64>>>,
    slot: Slot,
    engine_read: bool,
}

impl Worker {
    fn run(&mut self, asked: &Receiver<()>) {
        // Where the node's counters count from.
        self.measure_node(&mut self.run.measurements());
        let mut last: Option<Instant> = None;
        let mut first_read = Instant::now();
        loop {
            match asked.recv_timeout(Duration::from_millis(100)) {
                Ok(()) if last.is_none_or(|at| at.elapsed() >= GAP) => {
                    last = Some(Instant::now());
                    self.measure();
                }
                // Too soon after the last: not measured again.
                Ok(()) => {}
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return,
            }
            // Where the engine's counters count from, as soon as it can be read.
            if !self.engine_read
                && self.ready.load(Ordering::SeqCst)
                && Instant::now() >= first_read
            {
                first_read = Instant::now() + FIRST_READ_RETRY;
                self.measure_engine(&mut self.run.measurements(), TIMEOUT);
            }
        }
    }

    /// Puts each part in the slot as soon as it is there.
    fn measure(&mut self) {
        let started = Instant::now();
        let mut measured = self.run.measurements();
        self.measure_node(&mut measured);
        self.put(started, &measured);
        if self.ready.load(Ordering::SeqCst) {
            measured.set_counter(
                Counter::FailedLogins,
                self.failed_logins.load(Ordering::SeqCst),
            );
            self.put(started, &measured);
            self.measure_engine(&mut measured, TIMEOUT.saturating_sub(started.elapsed()));
            self.put(started, &measured);
        }
        if let Some(used) = self.storage_used(TIMEOUT.saturating_sub(started.elapsed())) {
            measured.set_level(Level::StorageUsedBytes, used);
            self.put(started, &measured);
        }
    }

    fn put(&self, started: Instant, measured: &Measurements) {
        *lock(&self.slot) = Some((started, measured.clone()));
    }

    fn measure_node(&mut self, into: &mut Measurements) {
        let run = &mut self.run;
        if let Some(samples) = node::cpu() {
            Run::count(&mut run.cpu, &mut run.totals, samples, into);
        }
        if let Some(samples) = node::disk(&self.volume) {
            Run::count(&mut run.disk, &mut run.totals, samples, into);
        }
    }

    fn measure_engine(&mut self, into: &mut Measurements, timeout: Duration) {
        let Ok(reading) = (self.read_engine)(timeout) else {
            return;
        };
        self.engine_read = true;
        let run = &mut self.run;
        Run::count(&mut run.engine, &mut run.totals, reading.samples, into);
        if let Some(open) = reading.open_connections {
            into.set_level(Level::OpenConnections, open);
        }
    }

    fn storage_used(&mut self, timeout: Duration) -> Option<u64> {
        // A late answer is an older value: dropped.
        if let Some(late) = &self.storage {
            late.try_recv().ok()?;
            self.storage = None;
        }
        let (answer, used) = mpsc::sync_channel(1);
        let volume = self.volume.clone();
        thread::spawn(move || answer.send(node::storage_used(&volume)));
        match used.recv_timeout(timeout) {
            Ok(used) => used,
            Err(_) => {
                self.storage = Some(used);
                None
            }
        }
    }
}
