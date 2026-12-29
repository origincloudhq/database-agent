//! Running a program to completion, with a deadline.

use crate::error::{Error, Result};
use std::io::{Read, Write};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Mutex, MutexGuard, PoisonError, RwLock, RwLockReadGuard};
use std::thread;
use std::time::{Duration, Instant};

/// Held for reading while a program this module started has not been waited
/// for. As process 1 the agent reaps orphans only while it holds this for
/// writing: otherwise it would take the status of a program another thread runs.
pub static CHILDREN: RwLock<()> = RwLock::new(());

fn running() -> RwLockReadGuard<'static, ()> {
    CHILDREN.read().unwrap_or_else(PoisonError::into_inner)
}

/// The leaders of the groups not yet waited for. A call of `run_group` may take
/// hours, so it does not hold `CHILDREN`: the reaper leaves these alone instead.
static GROUPS: Mutex<Vec<u32>> = Mutex::new(Vec::new());

fn groups() -> MutexGuard<'static, Vec<u32>> {
    GROUPS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A group's leader, listed until it has been waited for.
struct Listed(u32);

impl Drop for Listed {
    fn drop(&mut self) {
        groups().retain(|pid| *pid != self.0);
    }
}

/// As process 1: takes the status of the orphans that have ended. A program this
/// module still waits for keeps its own.
pub fn reap_orphans() {
    // Another thread runs a program: its status is not ours to take. Next time.
    let Ok(_none_running) = CHILDREN.try_write() else {
        return;
    };
    let groups = groups();
    loop {
        // SAFETY: a zeroed siginfo_t is a valid one.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        // SAFETY: a valid out pointer; WNOWAIT only looks.
        let found = unsafe {
            libc::waitid(
                libc::P_ALL,
                0,
                &mut info,
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            )
        };
        // SAFETY: waitid filled it, or left it zeroed.
        let pid = unsafe { info.si_pid() };
        // A listed one is taken by its own waiter soon; the rest next time.
        if found != 0 || pid == 0 || groups.contains(&(pid as u32)) {
            return;
        }
        let mut status = 0;
        // SAFETY: waitpid with WNOHANG and a valid out pointer.
        unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) };
    }
}

/// As process 1: kills every other process of the container and takes its
/// status. For an agent that runs nothing but what it then starts anew.
pub fn end_all_others() {
    // SAFETY: getpid cannot fail.
    if unsafe { libc::getpid() } != 1 {
        return;
    }
    let _none_running = CHILDREN.write().unwrap_or_else(PoisonError::into_inner);
    // SAFETY: for process 1, -1 is every process but itself.
    unsafe { libc::kill(-1, libc::SIGKILL) };
    // SAFETY: waitpid takes a null status pointer. It ends with no child left.
    while unsafe { libc::waitpid(-1, std::ptr::null_mut(), 0) } > 0 {}
}

pub struct Output {
    pub status: ExitStatus,
    pub stdout: String,
    pub stderr: String,
}

/// Runs `cmd` with `stdin` on its standard input, collects its output, and kills
/// it when it takes longer than `timeout`.
pub fn run(cmd: Command, stdin: Option<&[u8]>, timeout: Duration) -> Result<Output> {
    let name = cmd.get_program().to_string_lossy().into_owned();
    let deadline = Instant::now() + timeout;
    wait(cmd, stdin, false, &mut || deadline)?.ok_or_else(|| {
        Error::Engine(format!(
            "{name} did not finish within {}s",
            timeout.as_secs()
        ))
    })
}

/// Runs `cmd` in a process group of its own, until the time `deadline` gives,
/// which is asked again while it runs. `None` when it ran out. Either way no
/// process the program started is left, and none is left when this one is
/// killed.
pub fn run_group(cmd: Command, deadline: &mut dyn FnMut() -> Instant) -> Result<Option<Output>> {
    run_group_with_input(cmd, None, deadline)
}

/// As `run_group`, with `stdin` on the program's standard input.
pub fn run_group_with_input(
    mut cmd: Command,
    stdin: Option<&[u8]>,
    deadline: &mut dyn FnMut() -> Instant,
) -> Result<Option<Output>> {
    cmd.process_group(0);
    // SAFETY: prctl is safe between fork and exec.
    unsafe {
        cmd.pre_exec(|| {
            // Sent when the thread that waits for the program ends.
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    wait(cmd, stdin, true, deadline)
}

/// Whether the child has ended; it is not reaped, so its group is still its own.
fn ended(child: &Child) -> bool {
    // SAFETY: a zeroed siginfo_t is a valid one.
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    // SAFETY: a valid out pointer; WNOWAIT leaves the child to be waited for.
    let found = unsafe {
        libc::waitid(
            libc::P_PID,
            child.id(),
            &mut info,
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        )
    };
    // SAFETY: waitid filled it, or left it zeroed.
    found != 0 || unsafe { info.si_pid() } != 0
}

fn wait(
    mut cmd: Command,
    stdin: Option<&[u8]>,
    group: bool,
    deadline: &mut dyn FnMut() -> Instant,
) -> Result<Option<Output>> {
    let name = cmd.get_program().to_string_lossy().into_owned();
    cmd.stdin(if stdin.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    })
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());
    let _running = (!group).then(running);
    let (mut child, _listed) = {
        // Listed before the reaper can see that it has ended.
        let mut groups = group.then(groups);
        let child = cmd.spawn().map_err(Error::io(format!("start {name}")))?;
        let listed = groups.as_mut().map(|groups| {
            groups.push(child.id());
            Listed(child.id())
        });
        (child, listed)
    };

    if let (Some(bytes), Some(mut pipe)) = (stdin, child.stdin.take()) {
        // The program may exit before it has read everything: its status tells.
        let _ = pipe.write_all(bytes);
    }
    let reader = |mut pipe: Box<dyn Read + Send>| {
        thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = pipe.read_to_end(&mut buf);
            String::from_utf8_lossy(&buf).into_owned()
        })
    };
    let out = reader(Box::new(child.stdout.take().expect("piped")));
    let err = reader(Box::new(child.stderr.take().expect("piped")));

    let timed_out = loop {
        let done = if group {
            ended(&child)
        } else {
            child
                .try_wait()
                .map_err(Error::io(format!("wait for {name}")))?
                .is_some()
        };
        if done {
            break false;
        }
        // The deadline first: one that is "now" has to be past.
        let until = deadline();
        if Instant::now() >= until {
            break true;
        }
        thread::sleep(Duration::from_millis(10));
    };
    if group {
        // What it started and left behind goes with it.
        // SAFETY: the group's leader has not been waited for.
        unsafe { libc::kill(-(child.id() as libc::pid_t), libc::SIGKILL) };
    }
    if timed_out {
        let _ = child.kill();
        let _ = child.wait();
        return Ok(None);
    }
    let status = child
        .wait()
        .map_err(Error::io(format!("wait for {name}")))?;
    Ok(Some(Output {
        status,
        stdout: out.join().unwrap_or_default(),
        stderr: err.join().unwrap_or_default(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gone(pid: &str) -> bool {
        // Killed and not yet reaped counts as gone.
        std::fs::read_to_string(format!("/proc/{pid}/stat")).map_or(true, |stat| {
            stat.rsplit(')').next().unwrap().trim().starts_with('Z')
        })
    }

    #[test]
    fn a_deadline_that_becomes_now_ends_the_call() {
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", "exec sleep 30"]);
        let started = Instant::now();
        // As when a stop is asked for while the program runs.
        let out = run_group(cmd, &mut || {
            let now = Instant::now();
            if now - started < Duration::from_millis(100) {
                now + Duration::from_secs(20)
            } else {
                now
            }
        })
        .unwrap();
        assert!(out.is_none());
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn a_call_that_runs_out_leaves_no_process() {
        let file = std::env::temp_dir().join(format!("odb-group-{}", std::process::id()));
        for end in ["wait", "exit 0"] {
            let mut cmd = Command::new("/bin/sh");
            cmd.args([
                "-c",
                &format!("sleep 30 & echo $! > {}; {end}", file.display()),
            ]);
            let started = Instant::now();
            let deadline = started + Duration::from_secs(2);
            let out = run_group(cmd, &mut || deadline).unwrap();
            assert_eq!(out.is_none(), end == "wait");
            assert!(started.elapsed() < Duration::from_secs(10));
            let pid = std::fs::read_to_string(&file).unwrap();
            let until = Instant::now() + Duration::from_secs(5);
            while !gone(pid.trim()) {
                assert!(Instant::now() < until, "a process is left");
                thread::sleep(Duration::from_millis(10));
            }
        }
        let _ = std::fs::remove_file(file);
    }
}
