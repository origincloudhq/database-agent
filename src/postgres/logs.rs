//! The failed logins in the engine's log.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

/// As much of a line as says whether it is a failed login: all of it comes
/// before the names a client chose.
const HEAD: usize = 128;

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

/// Whether a line is a refusal at login with an `SQLSTATE` of class 28. The
/// prefix is `%m [%p] %e %q[%i] %u@%d `: the time, the process, the state, what
/// the session is doing, and only then the names a client chose. A session that
/// is logging in shows `authentication` or `startup`, where an error is always
/// `FATAL`; one that runs a customer's statements shows their command tag or
/// `idle`, so what a customer raises is not counted. The severity is not looked
/// for: it follows the names, which could hold one. A further line of a message
/// begins with a tab. A name with a line break in it can forge a line.
fn is_failed_login(line: &[u8]) -> bool {
    const LOGGING_IN: [&[u8]; 2] = [b" [authentication] ", b" [startup] "];
    let dated = line.len() > 10
        && line[..10].iter().enumerate().all(|(i, b)| match i {
            4 | 7 => *b == b'-',
            _ => b.is_ascii_digit(),
        });
    if !dated {
        return false;
    }
    let Some(process) = line.windows(2).position(|w| w == b" [") else {
        return false;
    };
    let rest = &line[process + 2..];
    let digits = rest.iter().take_while(|b| b.is_ascii_digit()).count();
    let Some(state) = rest[digits..].strip_prefix(b"] ") else {
        return false;
    };
    digits > 0
        && state.len() > 5
        && state.starts_with(b"28")
        && LOGGING_IN.iter().any(|tag| state[5..].starts_with(tag))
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
    fn a_failed_login_is_a_refusal_at_login_of_class_28() {
        let log = format!(
            "{START} 28P01 [authentication] app@appdb FATAL:  password authentication failed\n\
             {START} 28000 [authentication] app@appdb FATAL:  no pg_hba.conf entry\n\
             {START} 28000 [startup] nl@appdb FATAL:  role \"nl\" is not permitted to log in\n\
             {START} 3D000 [startup] app@nope FATAL:  database \"nope\" does not exist\n\
             {START} 53300 [startup] app@appdb FATAL:  sorry, too many clients already\n\
             {START} 00000 LOG:  database system is ready\n"
        );
        for chunk in [1, 7, 4096] {
            assert_eq!(counted(&log, chunk), 3, "{chunk}");
        }
    }

    #[test]
    fn a_name_with_a_severity_in_it_hides_no_failed_login() {
        for severity in [
            "DEBUG", "LOG", "INFO", "NOTICE", "WARNING", "ERROR", "FATAL", "PANIC",
        ] {
            for names in [
                format!("{severity}:  x@postgres"),
                format!("app@{severity}:  "),
            ] {
                let log =
                    format!("{START} 28P01 [authentication] {names} FATAL:  password failed\n");
                assert_eq!(counted(&log, 4096), 1, "{names}");
            }
        }
    }

    #[test]
    fn what_a_customer_raises_is_not_counted() {
        let log = format!(
            "{START} 28P01 [DO] app@appdb ERROR:  FATAL:  made up\n\
             \t{START} 28P01 [authentication] app@appdb FATAL:  made up\n\
             {START} 28000 [SELECT] app@appdb WARNING:  made up\n\
             {START} 28000 [idle] [startup]@[authentication]  LOG:  made up\n\
             {START} 00000 [DO] app@appdb ERROR:  x\n\
             \tFATAL:  {START} 28P01 [authentication] \n"
        );
        assert_eq!(counted(&log, 4096), 0);
    }

    #[test]
    fn a_long_line_is_counted_once() {
        let line = format!("{START} 28P01 [authentication] a@b FATAL:  ");
        let log = format!("{line}{}\n{line}x\n", "y".repeat(200 * 1024));
        assert_eq!(counted(&log, 4096), 2);
    }
}
