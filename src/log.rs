//! The agent's log: lines on stderr, which the container runtime collects
//! together with the engine's own.
//!
//! `step=<name>` marks the start of each step of the agent's work. The tests
//! read the marks to kill the agent in the middle of a step.
//!
//! Nothing here takes a secret: callers never pass the admin password hash.

pub fn info(message: &str) {
    eprintln!("origin-database-agent: {message}");
}

pub fn step(name: &str) {
    eprintln!("origin-database-agent: step={name}");
    pause_for_test(name);
}

/// A hook for the tests that kill the agent at a given step: with
/// `ORIGIN_DB_AGENT_PAUSE_AT=<step>` the agent waits there until it is killed,
/// or until a test makes the file `/tmp/origin-agent-resume`. No image sets it.
fn pause_for_test(name: &str) {
    if std::env::var("ORIGIN_DB_AGENT_PAUSE_AT").is_ok_and(|at| at == name) {
        eprintln!("origin-database-agent: paused at step={name} (ORIGIN_DB_AGENT_PAUSE_AT)");
        while !std::path::Path::new("/tmp/origin-agent-resume").exists() {
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    }
}
