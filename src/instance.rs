//! The size of the instance the engine runs on. The agent derives the
//! engine's defaults from it.

use std::fs;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Instance {
    pub memory_mib: u64,
    pub vcpus: u32,
}

impl Instance {
    /// What the container sees: the cgroup's memory limit when there is one,
    /// else the machine's memory; the CPUs this process may run on.
    pub fn detect() -> Self {
        let from_meminfo = fs::read_to_string("/proc/meminfo")
            .ok()
            .and_then(|s| {
                s.lines()
                    .find_map(|l| l.strip_prefix("MemTotal:"))
                    .and_then(|v| v.trim().trim_end_matches("kB").trim().parse::<u64>().ok())
            })
            .map(|kib| kib / 1024);
        let from_cgroup = fs::read_to_string("/sys/fs/cgroup/memory.max")
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .map(|b| b / (1024 * 1024));
        let memory_mib = match (from_cgroup, from_meminfo) {
            (Some(c), Some(m)) => c.min(m),
            (Some(v), None) | (None, Some(v)) => v,
            (None, None) => 1024,
        };
        let vcpus = std::thread::available_parallelism()
            .map(|n| n.get() as u32)
            .unwrap_or(1);
        Self {
            memory_mib: memory_mib.max(256),
            vcpus,
        }
    }
}
