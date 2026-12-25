//! The agent starts as root, because the volume's mount point belongs to root
//! on a first start. It makes the directories the engine needs, then becomes
//! the service user for good: the engine, and everything the agent does
//! afterwards, run unprivileged.

use crate::error::{Error, Result};
use crate::settings::Settings;
use std::ffi::CString;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;

struct Account {
    uid: libc::uid_t,
    gid: libc::gid_t,
}

fn lookup(user: &str) -> Result<Account> {
    let name = CString::new(user)
        .map_err(|_| Error::Config("the service user's name holds a NUL".into()))?;
    // SAFETY: getpwnam reads `name`, and returns null or a pointer into static
    // storage that is read at once, before any other call.
    let entry = unsafe { libc::getpwnam(name.as_ptr()) };
    if entry.is_null() {
        return Err(Error::Config(format!(
            "the service user {user} does not exist"
        )));
    }
    // SAFETY: not null, see above.
    Ok(unsafe {
        Account {
            uid: (*entry).pw_uid,
            gid: (*entry).pw_gid,
        }
    })
}

fn is_root() -> bool {
    // SAFETY: geteuid cannot fail.
    unsafe { libc::geteuid() == 0 }
}

/// As root: makes the data root and the socket directory, owned by the service
/// user. Only these two directories are changed, never what the volume holds.
pub fn prepare_directories(settings: &Settings) -> Result<()> {
    if !is_root() {
        for dir in [&settings.data_root, &settings.run_dir] {
            fs::create_dir_all(dir).map_err(Error::io(format!("create {}", dir.display())))?;
        }
        return Ok(());
    }
    let account = lookup(&settings.service_user)?;
    for (dir, mode) in [(&settings.data_root, 0o755), (&settings.run_dir, 0o755)] {
        fs::create_dir_all(dir).map_err(Error::io(format!("create {}", dir.display())))?;
        chown(dir, &account)?;
        fs::set_permissions(dir, fs::Permissions::from_mode(mode))
            .map_err(Error::io(format!("chmod {}", dir.display())))?;
    }
    Ok(())
}

fn chown(path: &Path, account: &Account) -> Result<()> {
    let meta = fs::metadata(path).map_err(Error::io(format!("stat {}", path.display())))?;
    if meta.uid() == account.uid && meta.gid() == account.gid {
        return Ok(());
    }
    let c = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| Error::Config("a path holds a NUL".into()))?;
    // SAFETY: `c` is a valid C string.
    if unsafe { libc::chown(c.as_ptr(), account.uid, account.gid) } != 0 {
        return Err(Error::io(format!("chown {}", path.display()))(
            std::io::Error::last_os_error(),
        ));
    }
    Ok(())
}

/// Becomes the service user, when running as root; there is no way back.
pub fn drop_root(settings: &Settings) -> Result<()> {
    if !is_root() {
        return Ok(());
    }
    let account = lookup(&settings.service_user)?;
    let fail = |what: &str| Error::io(what.to_owned())(std::io::Error::last_os_error());
    // SAFETY: plain system calls, in the order that works: groups, gid, uid.
    unsafe {
        if libc::setgroups(0, std::ptr::null()) != 0 {
            return Err(fail("setgroups"));
        }
        if libc::setgid(account.gid) != 0 {
            return Err(fail("setgid"));
        }
        if libc::setuid(account.uid) != 0 {
            return Err(fail("setuid"));
        }
        if libc::setuid(0) == 0 {
            return Err(Error::Engine(
                "the agent could still become root after dropping it".into(),
            ));
        }
    }
    Ok(())
}
