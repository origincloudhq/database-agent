//! Writing files so that a kill never leaves half of one.

use crate::error::{Error, Result};
use std::fs::{self, File};
use std::io::Write;
use std::path::Path;

/// Writes `contents` to a temporary file next to `path`, syncs it, renames it
/// over `path` and syncs the directory.
pub fn write_atomic(path: &Path, contents: &str) -> Result<()> {
    let dir = path
        .parent()
        .ok_or_else(|| Error::Engine(format!("{} has no directory", path.display())))?;
    // A name of this process's own: a command may write while a reload does.
    let tmp = path.with_extension(format!("agent-tmp-{}", std::process::id()));
    let write = || -> std::io::Result<()> {
        let mut f = File::create(&tmp)?;
        f.write_all(contents.as_bytes())?;
        f.sync_all()?;
        fs::rename(&tmp, path)?;
        sync_dir(dir)
    };
    write().map_err(Error::io(format!("write {}", path.display())))
}

pub fn sync_dir(dir: &Path) -> std::io::Result<()> {
    File::open(dir)?.sync_all()
}
