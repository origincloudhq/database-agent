//! What the node has used: CPU time, and the traffic and use of the data
//! volume. A container sees the node's own `/proc/stat` and `/proc/diskstats`.

use super::{Counter, Sample};
use std::ffi::CString;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

/// The sectors of `/proc/diskstats`, whatever the device's own are.
const SECTOR: u64 = 512;

fn sample(counter: Counter, value: u64) -> Sample {
    Sample {
        counter,
        source: String::new(),
        value,
        epoch: String::new(),
    }
}

/// The CPU time the node used, summed over its CPUs.
pub fn cpu() -> Option<Vec<Sample>> {
    // SAFETY: sysconf only reads.
    let hz = u64::try_from(unsafe { libc::sysconf(libc::_SC_CLK_TCK) }).ok()?;
    let stat = fs::read_to_string("/proc/stat").ok()?;
    Some(vec![sample(
        Counter::CpuMilliseconds,
        busy_ticks(&stat)?.saturating_mul(1000).checked_div(hz)?,
    )])
}

/// `user + nice + system + irq + softirq` of the line `cpu`: not idle, not
/// waiting for a disk, not time the host gave to others.
fn busy_ticks(stat: &str) -> Option<u64> {
    let fields: Vec<&str> = stat
        .lines()
        .find(|l| l.split_whitespace().next() == Some("cpu"))?
        .split_whitespace()
        .skip(1)
        .collect();
    [0, 1, 2, 5, 6]
        .iter()
        .map(|&i| fields.get(i)?.parse::<u64>().ok())
        .sum()
}

/// What was read from and written to the device `volume` is mounted from. None
/// for a file system without one of its own, such as `tmpfs`.
pub fn disk(volume: &Path) -> Option<Vec<Sample>> {
    let device = fs::metadata(volume).ok()?.dev();
    let stats = fs::read_to_string("/proc/diskstats").ok()?;
    let (read, written) = device_bytes(&stats, libc::major(device), libc::minor(device))?;
    Some(vec![
        sample(Counter::DiskReadBytes, read),
        sample(Counter::DiskWriteBytes, written),
    ])
}

fn device_bytes(stats: &str, major: u32, minor: u32) -> Option<(u64, u64)> {
    stats.lines().find_map(|line| {
        let fields: Vec<&str> = line.split_whitespace().collect();
        let number = |i: usize| fields.get(i)?.parse::<u64>().ok();
        if number(0)? != u64::from(major) || number(1)? != u64::from(minor) {
            return None;
        }
        Some((
            number(5)?.saturating_mul(SECTOR),
            number(9)?.saturating_mul(SECTOR),
        ))
    })
}

/// What is in use on the file system of `volume`.
pub fn storage_used(volume: &Path) -> Option<u64> {
    let path = CString::new(volume.as_os_str().as_bytes()).ok()?;
    // SAFETY: `path` is a valid C string and `stat` a valid out pointer.
    let stat = unsafe {
        let mut stat: libc::statvfs = std::mem::zeroed();
        if libc::statvfs(path.as_ptr(), &mut stat) != 0 {
            return None;
        }
        stat
    };
    stat.f_blocks
        .checked_sub(stat.f_bfree)?
        .checked_mul(stat.f_frsize)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn busy_cpu_time_leaves_out_idle_waiting_and_stolen() {
        let stat = "cpu  10 20 30 1000 2000 40 50 3000 0 0\ncpu0 1 1 1 1 1 1 1 1\n";
        assert_eq!(busy_ticks(stat), Some(150));
        assert_eq!(busy_ticks("intr 1\n"), None);
    }

    #[test]
    fn a_devices_sectors_are_512_bytes() {
        let stats = " 259 0 nvme0n1 1 0 7 0 1 0 9 0\n 259 1 nvme0n1p1 5 0 100 3 6 0 200 4 0 0 0\n";
        assert_eq!(device_bytes(stats, 259, 1), Some((51_200, 102_400)));
        assert_eq!(device_bytes(stats, 0, 45), None);
    }

    #[test]
    fn this_machine_can_be_measured() {
        assert!(cpu().is_some());
        assert!(storage_used(Path::new("/")).is_some_and(|b| b > 0));
    }
}
