//! Writing files so that a kill never leaves half of one.

use crate::error::{Error, Result};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

/// Writes `contents` to a temporary file next to `path`, syncs it, renames it
/// over `path` and syncs the directory.
pub fn write_atomic(path: &Path, contents: &str) -> Result<()> {
    write(path, contents, 0o666)
}

/// As `write_atomic`, for a file only its owner may read, from its first byte on.
pub fn write_private(path: &Path, contents: &str) -> Result<()> {
    write(path, contents, 0o600)
}

/// `mode` is the file's, before the umask.
fn write(path: &Path, contents: &str, mode: u32) -> Result<()> {
    let dir = path
        .parent()
        .ok_or_else(|| Error::Engine(format!("{} has no directory", path.display())))?;
    // A name of this process's own: a command may write while a reload does.
    let tmp = path.with_extension(format!("agent-tmp-{}", std::process::id()));
    let replace = || -> std::io::Result<()> {
        // One left by a kill would keep its mode.
        match fs::remove_file(&tmp) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode)
            .open(&tmp)?;
        f.write_all(contents.as_bytes())?;
        f.sync_all()?;
        fs::rename(&tmp, path)?;
        sync_dir(dir)
    };
    replace().map_err(Error::io(format!("write {}", path.display())))
}

/// Writes everything of the filesystem `dir` is on to the disk.
pub fn sync_filesystem(dir: &Path) -> std::io::Result<()> {
    let dir = File::open(dir)?;
    // SAFETY: a file descriptor that is open.
    match unsafe { libc::syncfs(dir.as_raw_fd()) } {
        0 => Ok(()),
        _ => Err(std::io::Error::last_os_error()),
    }
}

/// What a user without privileges can still write on the filesystem of `dir`.
pub fn free_bytes(dir: &Path) -> std::io::Result<u64> {
    let dir = File::open(dir)?;
    // SAFETY: a zeroed statvfs is a valid one.
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: an open file descriptor and a valid out pointer.
    if unsafe { libc::fstatvfs(dir.as_raw_fd(), &mut stat) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(stat.f_bavail.saturating_mul(stat.f_frsize))
}

pub fn sync_dir(dir: &Path) -> std::io::Result<()> {
    File::open(dir)?.sync_all()
}
