//! The lock files an engine that is killed leaves behind: `postmaster.pid` in
//! its data directory, and one next to its socket.
//!
//! The engine takes such a file for another one's when any process has the PID
//! in it. In a new container the PIDs begin again, so that may be the agent's.
//! The agent therefore removes the files when no engine runs on the data
//! directory. Two things tell it:
//!
//! - An advisory lock (`flock`) on a file in the data directory, which the
//!   agent takes before it looks and before it removes anything, and which the
//!   engine inherits when it is started: every process of the engine holds it
//!   for as long as it runs, and the kernel releases it when the last of them
//!   ends. This holds across containers and PID namespaces, which the second
//!   one cannot see into. When another process holds it, the agent waits
//!   `LOCK_WAIT` for it, as the processes of an engine that was just killed
//!   take a moment to end. If it is still held then, the agent removes nothing
//!   and does not start an engine. It says whether an engine of its own
//!   container holds it, as far as the scan below tells.
//! - A scan of `/proc` for a `postgres` process that works in the data
//!   directory, which catches an engine that started without the lock (one of
//!   an older agent) in the agent's own namespace.
//!
//! What this does not protect: a file system on which `flock` is not shared
//! between the hosts that mount it (some network and FUSE file systems keep it
//! local to one client); there, only the scan is left. Fencing the volume
//! itself is the orchestrator's.

use crate::error::{Error, Result};
use crate::log;
use std::fs::{self, File, OpenOptions};
use std::io::ErrorKind;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

/// The lock file of the socket, for the port every engine of the agent has.
const SOCKET_LOCK: &str = ".s.PGSQL.5432.lock";

/// The file in the data directory that carries the `flock`.
const DATA_LOCK: &str = "origin-agent.lock";

/// How long a held lock is waited for before its holder is taken to stay.
const LOCK_WAIT: Duration = Duration::from_secs(10);

/// The agent's hold on a data directory: no other process holds it while this
/// lives. An engine started with `inherit_into` keeps it after this is dropped.
pub(super) struct DataLock {
    /// `None` when the data directory does not exist: there is nothing to hold.
    file: Option<File>,
    /// Whether an engine was given the lock, which then has to outlive this.
    inherited: bool,
}

impl Drop for DataLock {
    fn drop(&mut self) {
        // Closing alone is not enough: a program another thread is starting
        // has a copy of the descriptor until it runs, and would keep the lock.
        if let Some(file) = self.file.as_ref().filter(|_| !self.inherited) {
            // SAFETY: the descriptor is open for as long as `file` is.
            unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_UN) };
        }
    }
}

impl DataLock {
    /// Takes the lock on `data`, or fails when another process still holds it
    /// after `LOCK_WAIT`. `Error::Interrupted` when `stop` is set while waiting.
    pub(super) fn acquire(data: &Path, stop: &AtomicBool) -> Result<Self> {
        Self::acquire_within(data, LOCK_WAIT, stop)
    }

    fn acquire_within(data: &Path, wait: Duration, stop: &AtomicBool) -> Result<Self> {
        let mut lock = Self {
            file: None,
            inherited: false,
        };
        let path = data.join(DATA_LOCK);
        let file = match OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .open(&path)
        {
            Ok(file) => file,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(lock),
            Err(e) => return Err(Error::io(format!("open {}", path.display()))(e)),
        };
        let deadline = Instant::now() + wait;
        // SAFETY: the descriptor is open for as long as `file` is.
        while unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            let e = std::io::Error::last_os_error();
            if e.kind() != ErrorKind::WouldBlock {
                return Err(Error::io(format!("lock {}", path.display()))(e));
            }
            if stop.load(Ordering::SeqCst) {
                return Err(Error::Interrupted);
            }
            if Instant::now() >= deadline {
                // A scan that fails finds no engine: the lock is held either way.
                let holder = match engine_runs_in(data) {
                    Ok(Some(pid)) => format!(
                        "an engine of its own still runs on it, process {pid}: stop that one"
                    ),
                    _ => "an engine may run on it, in another container".to_owned(),
                };
                let said = format!(
                    "{} is locked by another process: {holder}. Its lock files are left as \
                     they are",
                    data.display()
                );
                log::info(&said);
                return Err(Error::Engine(said));
            }
            thread::sleep(Duration::from_millis(50));
        }
        lock.file = Some(file);
        Ok(lock)
    }

    /// Makes `cmd`'s process, and so every process it starts, hold the lock.
    pub(super) fn inherit_into(&mut self, cmd: &mut Command) {
        let Some(fd) = self.file.as_ref().map(AsRawFd::as_raw_fd) else {
            return;
        };
        self.inherited = true;
        // SAFETY: only `fcntl`, which is async-signal-safe, runs between the
        // fork and the exec.
        unsafe {
            cmd.pre_exec(move || {
                // Rust opens files close-on-exec.
                if libc::fcntl(fd, libc::F_SETFD, 0) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }

    /// Removes the lock files of the engine on `data` with its socket in
    /// `socket_dir`, unless a process of it still runs: then they are left to
    /// the engine, which refuses a second one on the data directory.
    pub(super) fn clear_stale(&self, data: &Path, socket_dir: &Path) -> Result<()> {
        let running = engine_runs_in(data).map_err(Error::io("look for a running engine"))?;
        if running.is_some() {
            return Ok(());
        }
        for file in [data.join("postmaster.pid"), socket_dir.join(SOCKET_LOCK)] {
            match fs::remove_file(&file) {
                Ok(()) => log::info(&format!(
                    "removed the lock file of an engine that no longer runs: {}",
                    file.display()
                )),
                Err(e) if e.kind() == ErrorKind::NotFound => {}
                Err(e) => return Err(Error::io(format!("remove {}", file.display()))(e)),
            }
        }
        Ok(())
    }
}

/// Removes the stale lock files of the engine on `data`, as `DataLock` does,
/// while holding its lock. Fails, and removes nothing, when another process
/// holds it.
pub(super) fn clear_stale(data: &Path, socket_dir: &Path, stop: &AtomicBool) -> Result<()> {
    DataLock::acquire(data, stop)?.clear_stale(data, socket_dir)
}

/// The process of the engine that works in `data`, if one does: the postmaster,
/// or else one it started, which may outlive it. All of them have it as their
/// directory.
fn engine_runs_in(data: &Path) -> std::io::Result<Option<u32>> {
    let data = match fs::metadata(data) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        data => data?,
    };
    // Each with its parent.
    let mut found: Vec<(u32, u32)> = Vec::new();
    for entry in fs::read_dir("/proc")? {
        let process = entry?.path();
        // Not a process, or one that has ended since.
        let Ok(stat) = fs::read_to_string(process.join("stat")) else {
            continue;
        };
        let Some((pid, state)) = stat.split_once(" (postgres) ") else {
            continue;
        };
        // One that has ended and waits to be reaped does nothing any more.
        if state.starts_with(['Z', 'X']) {
            continue;
        }
        let parent = state.split(' ').nth(1);
        let (Ok(pid), Some(Ok(parent))) = (pid.parse(), parent.map(str::parse)) else {
            continue;
        };
        match fs::metadata(process.join("cwd")) {
            Ok(cwd) if (cwd.dev(), cwd.ino()) == (data.dev(), data.ino()) => {
                found.push((pid, parent));
            }
            Ok(_) => {}
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            // Another user's engine cannot work in this one's data directory.
            Err(e) => {
                if fs::metadata(&process).is_ok_and(|p| p.uid() == data.uid()) {
                    return Err(e);
                }
            }
        }
    }
    // The postmaster's parent is none of them.
    let postmaster = found
        .iter()
        .find(|(_, parent)| found.iter().all(|(pid, _)| pid != parent));
    Ok(postmaster.map(|(pid, _)| *pid))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use std::path::PathBuf;
    use std::process::{Child, Command, Stdio};

    static RUNNING: AtomicBool = AtomicBool::new(false);

    /// A data directory and a socket directory with their lock files, which
    /// name a live process that is no engine: this one.
    struct Locked {
        root: PathBuf,
    }

    impl Locked {
        fn new(name: &str) -> Self {
            let root = std::env::temp_dir().join(format!("odb-lock-{}-{name}", std::process::id()));
            let _ = fs::remove_dir_all(&root);
            fs::create_dir_all(root.join("data")).unwrap();
            fs::create_dir_all(root.join("elsewhere")).unwrap();
            // A shell under the engine's name.
            symlink("/bin/sh", root.join("postgres")).unwrap();
            let locked = Self { root };
            for file in locked.files() {
                fs::write(file, format!("{}\n", std::process::id())).unwrap();
            }
            locked
        }

        fn files(&self) -> [PathBuf; 2] {
            [
                self.root.join("data").join("postmaster.pid"),
                self.root.join(SOCKET_LOCK),
            ]
        }

        /// A process named `postgres` in `dir`, until its input is closed.
        fn engine_in(&self, dir: &str) -> Child {
            running(
                Command::new(self.root.join("postgres"))
                    .args(["-c", "echo up; read line"])
                    .current_dir(self.root.join(dir)),
            )
        }

        fn clear(&self) {
            clear_stale(&self.root.join("data"), &self.root, &RUNNING).unwrap();
        }
    }

    impl Drop for Locked {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    fn end(mut engine: Child) {
        drop(engine.stdin.take());
        engine.wait().unwrap();
    }

    /// The child of `cmd`, once it has said something: a spawn may return
    /// before the program is seen under its name.
    fn running(cmd: &mut Command) -> Child {
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut said = String::new();
        std::io::BufRead::read_line(
            &mut std::io::BufReader::new(child.stdout.as_mut().unwrap()),
            &mut said,
        )
        .unwrap();
        assert_eq!(said.trim(), "up");
        child
    }

    /// A process that holds the data directory's lock, as an engine of
    /// another container does, until its input is closed.
    fn holder(locked: &Locked) -> Child {
        let path = locked.root.join("data").join(DATA_LOCK);
        running(Command::new("flock").arg("--exclusive").arg(&path).args([
            "sh",
            "-c",
            "echo up; read line",
        ]))
    }

    #[test]
    fn nothing_is_removed_while_another_process_holds_the_lock() {
        let locked = Locked::new("held");
        let holder = holder(&locked);
        let data = locked.root.join("data");
        let wait = Duration::from_millis(300);
        let started = Instant::now();
        let kept = DataLock::acquire_within(&data, wait, &RUNNING)
            .and_then(|lock| lock.clear_stale(&data, &locked.root));
        assert!(started.elapsed() >= wait);
        let said = kept.unwrap_err().to_string();
        assert!(said.contains("in another container"), "{said}");
        for file in locked.files() {
            assert!(file.exists(), "{}", file.display());
        }
        end(holder);
        // Released with its holder.
        locked.clear();
        for file in locked.files() {
            assert!(!file.exists(), "{}", file.display());
        }
    }

    #[test]
    fn a_held_lock_with_an_engine_here_names_that_engine() {
        let locked = Locked::new("own");
        let holder = holder(&locked);
        // The postmaster, and a process it started.
        let postmaster = running(
            Command::new(locked.root.join("postgres"))
                .args([
                    "-c",
                    "exec 3<&0; \"$0\" -c 'read line' <&3 & echo up; read line",
                ])
                .arg(locked.root.join("postgres"))
                .current_dir(locked.root.join("data")),
        );
        let refused = DataLock::acquire_within(&locked.root.join("data"), Duration::ZERO, &RUNNING);
        let said = refused.map(drop).unwrap_err().to_string();
        let expected = format!(
            "an engine of its own still runs on it, process {}: stop that one",
            postmaster.id()
        );
        assert!(said.contains(&expected), "{said}");
        assert!(!said.contains("another container"), "{said}");
        end(postmaster);
        end(holder);
    }

    #[test]
    fn a_lock_that_is_released_within_the_wait_is_taken() {
        let locked = Locked::new("released");
        let holder = holder(&locked);
        let data = locked.root.join("data");
        thread::scope(|scope| {
            scope.spawn(|| {
                thread::sleep(Duration::from_millis(200));
                end(holder);
            });
            DataLock::acquire(&data, &RUNNING).map(drop).unwrap();
        });
    }

    #[test]
    fn a_stop_ends_the_wait_for_the_lock() {
        let locked = Locked::new("stopped");
        let holder = holder(&locked);
        let stop = AtomicBool::new(true);
        let waited = DataLock::acquire(&locked.root.join("data"), &stop);
        end(holder);
        assert!(matches!(waited, Err(Error::Interrupted)));
    }

    #[test]
    fn a_program_another_thread_starts_does_not_keep_a_released_lock() {
        let locked = Locked::new("spawning");
        let data = locked.root.join("data");
        let done = AtomicBool::new(false);
        let refused = std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    while !done.load(Ordering::SeqCst) {
                        Command::new("true").status().unwrap();
                    }
                });
            }
            let refused = (0..5000)
                .filter(|_| DataLock::acquire_within(&data, Duration::ZERO, &RUNNING).is_err())
                .count();
            done.store(true, Ordering::SeqCst);
            refused
        });
        assert_eq!(refused, 0);
    }

    #[test]
    fn an_engine_started_with_the_lock_keeps_it_when_the_agent_lets_go() {
        let locked = Locked::new("inherited");
        let data = locked.root.join("data");
        let mut lock = DataLock::acquire(&data, &RUNNING).unwrap();
        assert!(DataLock::acquire_within(&data, Duration::ZERO, &RUNNING).is_err());
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", "read line"]).stdin(Stdio::piped());
        lock.inherit_into(&mut cmd);
        let engine = cmd.spawn().unwrap();
        drop(lock);
        assert!(DataLock::acquire_within(&data, Duration::ZERO, &RUNNING).is_err());
        end(engine);
        assert!(DataLock::acquire(&data, &RUNNING).is_ok());
    }

    #[test]
    fn a_file_that_names_a_live_process_which_is_no_engine_is_removed() {
        let locked = Locked::new("stale");
        // An engine of another data directory does not hold these.
        let other = locked.engine_in("elsewhere");
        locked.clear();
        end(other);
        for file in locked.files() {
            assert!(!file.exists(), "{}", file.display());
        }
    }

    #[test]
    fn the_files_of_an_engine_that_runs_stay() {
        let locked = Locked::new("running");
        let engine = locked.engine_in("data");
        locked.clear();
        for file in locked.files() {
            assert!(file.exists(), "{}", file.display());
        }
        // Ended and not yet reaped, it holds nothing.
        let mut engine = engine;
        drop(engine.stdin.take());
        // SAFETY: a zeroed siginfo_t is a valid one.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        // SAFETY: a valid out pointer; WNOWAIT leaves the child to be waited for.
        let found = unsafe {
            libc::waitid(
                libc::P_PID,
                engine.id(),
                &mut info,
                libc::WEXITED | libc::WNOWAIT,
            )
        };
        assert_eq!(found, 0);
        locked.clear();
        engine.wait().unwrap();
        for file in locked.files() {
            assert!(!file.exists(), "{}", file.display());
        }
    }
}
