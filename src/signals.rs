//! The signals the agent reacts to, collected by one thread.
//!
//! `SIGTERM` and `SIGINT` ask for a planned stop; the container runtime sends
//! `SIGTERM`. `SIGHUP` asks to read the configuration again.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Clone, Default)]
pub struct Signals {
    stop: Arc<AtomicBool>,
    reload: Arc<AtomicBool>,
}

impl Signals {
    /// Blocks the signals in the calling thread, which must be the first one
    /// (threads started later inherit the mask), and starts the thread that
    /// waits for them. Programs the agent starts inherit the mask: PostgreSQL's
    /// unblock what they need, and one that overruns is ended with `SIGKILL`,
    /// which no mask holds back.
    pub fn install() -> Self {
        let signals = Self::default();
        // SAFETY: sigset operations on a local set; the mask is set before any
        // other thread exists.
        let set = unsafe {
            let mut set: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut set);
            for s in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
                libc::sigaddset(&mut set, s);
            }
            libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
            set
        };
        let me = signals.clone();
        std::thread::spawn(move || {
            loop {
                let mut sig: libc::c_int = 0;
                // SAFETY: `set` is initialised, `sig` is a valid out pointer.
                if unsafe { libc::sigwait(&set, &mut sig) } != 0 {
                    continue;
                }
                match sig {
                    libc::SIGHUP => me.reload.store(true, Ordering::SeqCst),
                    _ => me.stop.store(true, Ordering::SeqCst),
                }
            }
        });
        signals
    }

    /// The flag `stop_requested` reads, for code that waits on it.
    pub fn stop_flag(&self) -> Arc<AtomicBool> {
        self.stop.clone()
    }

    /// A planned stop was asked for.
    pub fn stop_requested(&self) -> bool {
        self.stop.load(Ordering::SeqCst)
    }

    /// Whether a reload was asked for since the last call.
    pub fn take_reload(&self) -> bool {
        self.reload.swap(false, Ordering::SeqCst)
    }

    /// For tests of code that polls for a stop.
    pub fn request_stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}
