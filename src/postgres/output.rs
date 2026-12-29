//! The engine's log on its way to the agent's standard error, or no further
//! than the agent in a restore test. The agent reads it for two things: whether a start failed on the certificate or its key, and
//! how many logins failed. It keeps nothing of a line.

use std::io::{BufRead, BufReader, Read, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::Duration;

use super::logs;

/// How long the rest of a stopped engine's log is waited for.
const DRAIN: Duration = Duration::from_secs(2);
/// A longer line is passed on in pieces.
const LINE: u64 = 64 * 1024;
/// How the messages begin with which PostgreSQL gives up on loading them.
const REFUSALS: &[&str] = &[
    "could not load server certificate file",
    "could not load private key file",
    "could not access private key file",
    "private key file \"",
    "check of private key failed",
];

/// How the messages begin with which PostgreSQL gives up on a recovery because
/// its log does not reach far enough.
const MISSED: &[&str] = &[
    // A segment at the backup's start is missing, also when a recovery is
    // gone on with.
    "could not locate required checkpoint record",
    "could not find redo location",
    "could not locate a valid checkpoint record",
    "WAL ends before consistent recovery point",
    "recovery ended before configured recovery target was reached",
    "WAL ends before end of online backup",
    "requested recovery stop point is before consistent recovery point",
    "requested timeline ",
];

pub struct Output {
    refused: Arc<AtomicBool>,
    missed: Arc<AtomicBool>,
    /// Disconnected once the log has ended.
    ended: Receiver<()>,
}

impl Output {
    /// Passes `log` on until it ends, and counts the failed logins in `failed`.
    pub fn forward(log: impl Read + Send + 'static, failed: Arc<AtomicU64>) -> Self {
        Self::read(log, failed, true)
    }

    /// As `forward`, and no line leaves the agent: for an engine whose log can
    /// quote data that is not to leave the instance.
    pub fn withhold(log: impl Read + Send + 'static, failed: Arc<AtomicU64>) -> Self {
        Self::read(log, failed, false)
    }

    fn read(log: impl Read + Send + 'static, failed: Arc<AtomicU64>, pass_on: bool) -> Self {
        let refused = Arc::new(AtomicBool::new(false));
        let said = refused.clone();
        let missed = Arc::new(AtomicBool::new(false));
        let short = missed.clone();
        let (end, ended) = mpsc::channel::<()>();
        thread::spawn(move || {
            let _end = end;
            let mut log = BufReader::new(log);
            let mut line = Vec::new();
            let mut logins = logs::Counter::new(failed);
            while (&mut log)
                .take(LINE)
                .read_until(b'\n', &mut line)
                .is_ok_and(|read| read > 0)
            {
                logins.feed(&line);
                let text = String::from_utf8_lossy(&line);
                if refuses_certificate(&text) {
                    said.store(true, Ordering::SeqCst);
                }
                if gives_up(&text, MISSED) {
                    short.store(true, Ordering::SeqCst);
                }
                // The log is read to its end also when it cannot be written:
                // an engine must not wait for that.
                if pass_on {
                    let _ = std::io::stderr().write_all(&line);
                }
                line.clear();
            }
        });
        Self {
            refused,
            missed,
            ended,
        }
    }

    /// Waits for what an exited engine has still to say.
    pub fn drain(&self) {
        let _ = self.ended.recv_timeout(DRAIN);
    }

    /// Whether the engine said that a recovery cannot reach its target.
    pub fn target_missed(&self) -> bool {
        self.missed.load(Ordering::SeqCst)
    }

    /// Whether the engine said that it cannot load the certificate or its key.
    pub fn certificate_refused(&self) -> bool {
        self.refused.load(Ordering::SeqCst)
    }
}

fn refuses_certificate(line: &str) -> bool {
    gives_up(line, REFUSALS)
}

/// Whether the line is a `FATAL` or a `PANIC` whose message begins with one of
/// `messages`.
fn gives_up(line: &str, messages: &[&str]) -> bool {
    ["FATAL:", "PANIC:"]
        .iter()
        .find_map(|level| line.split_once(level))
        .is_some_and(|(_, message)| {
            let message = message.trim_start();
            messages.iter().any(|m| message.starts_with(m))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_log_that_does_not_reach_far_enough_is_recognised() {
        let line = |message: &str| format!("2027-01-01 00:00:00.000 UTC [1] {message}\n");
        for short in [
            "FATAL:  could not locate required checkpoint record at 0/5000080",
            "FATAL:  could not find redo location 0/5000028 referenced by checkpoint record at 0/6000080",
            "PANIC:  could not locate a valid checkpoint record at 0/5000080",
            "FATAL:  WAL ends before consistent recovery point",
            "FATAL:  recovery ended before configured recovery target was reached",
        ] {
            assert!(gives_up(&line(short), MISSED), "{short}");
        }
        for other in [
            "LOG:  invalid checkpoint record",
            "FATAL:  could not map anonymous shared memory: Cannot allocate memory",
        ] {
            assert!(!gives_up(&line(other), MISSED), "{other}");
        }
    }

    #[test]
    fn only_a_certificate_or_key_that_cannot_be_loaded_is_a_refusal() {
        let line = |message: &str| format!("2027-01-01 00:00:00.000 UTC [1] {message}\n");
        for refusal in [
            r#"FATAL:  could not load server certificate file "/x": bad base64 decode"#,
            r#"FATAL:  could not load private key file "/x": key values mismatch"#,
            r#"FATAL:  private key file "/x" has group or world access"#,
            "FATAL:  check of private key failed: key values mismatch",
        ] {
            assert!(refuses_certificate(&line(refusal)), "{refusal}");
        }
        for other in [
            "FATAL:  could not map anonymous shared memory: Cannot allocate memory",
            r#"FATAL:  database "private key file" does not exist"#,
            r#"LOG:  could not load server certificate file "/x""#,
        ] {
            assert!(!refuses_certificate(&line(other)), "{other}");
        }
    }
}
