//! The failed logins in the engine's log.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

/// As much of a line as says whether it is a failed login: the prefix holds the
/// names of a user and a database, of 63 bytes each at most.
const HEAD: usize = 512;

/// Fed the log in pieces of any size.
pub(super) struct Counter {
    failed: Arc<AtomicU64>,
    /// The start of the line that is being read.
    head: Vec<u8>,
}

impl Counter {
    pub(super) fn new(failed: Arc<AtomicU64>) -> Self {
        Self {
            failed,
            head: Vec::with_capacity(HEAD),
        }
    }

    pub(super) fn feed(&mut self, bytes: &[u8]) {
        for part in bytes.split_inclusive(|&b| b == b'\n') {
            let room = HEAD - self.head.len();
            self.head.extend_from_slice(&part[..part.len().min(room)]);
            if part.ends_with(b"\n") {
                if is_failed_login(&self.head) {
                    self.failed.fetch_add(1, Ordering::SeqCst);
                }
                self.head.clear();
            }
        }
    }
}

/// Whether a line is of the severity `FATAL` with an `SQLSTATE` of class 28.
/// The prefix is `%m [%p] %e %q%u@%d `: the time, the process, the state, and
/// then what a client chose. A further line of a message begins with a tab. A
/// name with a line break in it can still forge or hide a line.
fn is_failed_login(line: &[u8]) -> bool {
    const SEVERITIES: [&[u8]; 8] = [
        b"DEBUG:  ",
        b"LOG:  ",
        b"INFO:  ",
        b"NOTICE:  ",
        b"WARNING:  ",
        b"ERROR:  ",
        b"FATAL:  ",
        b"PANIC:  ",
    ];
    let dated = line.len() > 10
        && line[..10].iter().enumerate().all(|(i, b)| match i {
            4 | 7 => *b == b'-',
            _ => b.is_ascii_digit(),
        });
    if !dated {
        return false;
    }
    let find = |from: &[u8], what: &[u8]| from.windows(what.len()).position(|w| w == what);
    let Some(process) = find(line, b" [") else {
        return false;
    };
    let rest = &line[process + 2..];
    let digits = rest.iter().take_while(|b| b.is_ascii_digit()).count();
    let Some(state) = rest[digits..].strip_prefix(b"] ") else {
        return false;
    };
    if digits == 0 || state.len() < 6 || !state.starts_with(b"28") || state[5] != b' ' {
        return false;
    }
    // The first severity is the line's: a message follows it.
    let message = &state[6..];
    SEVERITIES
        .iter()
        .filter_map(|s| find(message, s).map(|at| (at, *s)))
        .min_by_key(|(at, _)| *at)
        .is_some_and(|(_, severity)| severity == b"FATAL:  ")
}

#[cfg(test)]
mod tests {
    use super::*;

    const START: &str = "2026-12-28 08:43:35.172 UTC [82]";

    fn counted(log: &str, chunk: usize) -> u64 {
        let failed = Arc::new(AtomicU64::new(0));
        let mut counter = Counter::new(failed.clone());
        for part in log.as_bytes().chunks(chunk) {
            counter.feed(part);
        }
        failed.load(Ordering::SeqCst)
    }

    #[test]
    fn a_failed_login_is_fatal_of_class_28() {
        let log = format!(
            "{START} 28P01 app@appdb FATAL:  password authentication failed for user \"app\"\n\
             {START} 28000 app@appdb FATAL:  no pg_hba.conf entry\n\
             {START} 3D000 app@nope FATAL:  database \"nope\" does not exist\n\
             {START} 53300 app@appdb FATAL:  sorry, too many clients already\n\
             {START} 00000 LOG:  database system is ready\n"
        );
        for chunk in [1, 7, 4096] {
            assert_eq!(counted(&log, chunk), 2, "{chunk}");
        }
    }

    #[test]
    fn what_a_customer_raises_is_not_counted() {
        let log = format!(
            "{START} 28P01 app@appdb ERROR:  FATAL:  made up\n\
             \t{START} 28P01 app@appdb FATAL:  made up\n\
             {START} 28000 app@appdb WARNING:  FATAL:  made up\n\
             {START} 28000 app@appdb LOG:  FATAL:  made up\n\
             {START} 00000 app@appdb ERROR:  x\n\
             \tFATAL:  {START} 28P01 \n"
        );
        assert_eq!(counted(&log, 4096), 0);
    }

    #[test]
    fn a_long_line_is_counted_once() {
        let log = format!(
            "{START} 28P01 a@b FATAL:  {}\n{START} 28P01 a@b FATAL:  x\n",
            "y".repeat(200 * 1024)
        );
        assert_eq!(counted(&log, 4096), 2);
    }
}
