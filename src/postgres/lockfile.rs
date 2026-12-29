//! The lock files an engine that is killed leaves behind: `postmaster.pid` in
//! its data directory, and one next to its socket.
//!
//! The engine takes such a file for another one's when any process has the PID
//! in it. In a new container the PIDs begin again, so that may be the agent's.
//! The agent therefore looks for the engine itself, and removes the files when
//! there is none. It cannot see into another container: the volume is one
//! container's at a time.

use crate::error::{Error, Result};
use crate::log;
use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

/// The lock file of the socket, for the port every engine of the agent has.
const SOCKET_LOCK: &str = ".s.PGSQL.5432.lock";

/// Removes the lock files of the engine on `data` with its socket in
/// `socket_dir`, unless a process of it still runs: then they are left to the
/// engine, which refuses a second one on the data directory.
pub(super) fn clear_stale(data: &Path, socket_dir: &Path) -> Result<()> {
    if engine_runs_in(data).map_err(Error::io("look for a running engine"))? {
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

/// Whether a process of the engine works in `data`: the postmaster, or one it
/// started, which may outlive it. All of them have it as their directory.
fn engine_runs_in(data: &Path) -> std::io::Result<bool> {
    let data = match fs::metadata(data) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(false),
        data => data?,
    };
    for entry in fs::read_dir("/proc")? {
        let process = entry?.path();
        // Not a process, or one that has ended since.
        let Ok(stat) = fs::read_to_string(process.join("stat")) else {
            continue;
        };
        // One that has ended and waits to be reaped does nothing any more.
        let live = stat
            .split_once(" (postgres) ")
            .is_some_and(|(_, state)| !state.starts_with(['Z', 'X']));
        if !live {
            continue;
        }
        match fs::metadata(process.join("cwd")) {
            Ok(cwd) if (cwd.dev(), cwd.ino()) == (data.dev(), data.ino()) => return Ok(true),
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
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use std::path::PathBuf;
    use std::process::{Child, Command, Stdio};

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
            Command::new(self.root.join("postgres"))
                .args(["-c", "read line"])
                .current_dir(self.root.join(dir))
                .stdin(Stdio::piped())
                .spawn()
                .unwrap()
        }

        fn clear(&self) {
            clear_stale(&self.root.join("data"), &self.root).unwrap();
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
