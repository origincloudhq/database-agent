//! The defaults the agent derives from the instance's memory and vCPUs.
//! The customer's parameters override them.

use crate::instance::Instance;

/// `(name, value)` in the engine's own names and units.
pub fn derive(instance: Instance) -> Vec<(&'static str, String)> {
    let mem = instance.memory_mib;
    let vcpus = u64::from(instance.vcpus);

    // A connection costs about 10 MiB with its work memory; keep room for the cache.
    let max_connections = (mem / 16).clamp(25, 500);
    let shared_buffers = (mem / 4).max(16);
    let effective_cache_size = mem * 3 / 4;
    let maintenance_work_mem = (mem / 16).clamp(16, 2048);
    // What is left after the shared buffers, shared by the connections, with
    // room for a few sort steps in one query.
    let work_kib = ((mem.saturating_sub(shared_buffers)) * 1024 / (max_connections * 3))
        .clamp(1024, 64 * 1024);
    let parallel = (vcpus / 2).min(4);
    let max_wal_size = (mem / 4).clamp(1024, 16 * 1024);

    vec![
        ("max_connections", max_connections.to_string()),
        ("shared_buffers", format!("{shared_buffers}MB")),
        ("effective_cache_size", format!("{effective_cache_size}MB")),
        ("maintenance_work_mem", format!("{maintenance_work_mem}MB")),
        ("work_mem", format!("{work_kib}kB")),
        ("max_worker_processes", vcpus.max(8).to_string()),
        ("max_parallel_workers", vcpus.max(1).to_string()),
        ("max_parallel_workers_per_gather", parallel.to_string()),
        ("max_parallel_maintenance_workers", parallel.to_string()),
        ("max_wal_size", format!("{max_wal_size}MB")),
        ("min_wal_size", format!("{}MB", max_wal_size / 4)),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn get(v: &[(&str, String)], k: &str) -> String {
        v.iter().find(|(n, _)| *n == k).unwrap().1.clone()
    }

    #[test]
    fn scales_with_the_instance() {
        let d = derive(Instance {
            memory_mib: 4096,
            vcpus: 4,
        });
        assert_eq!(get(&d, "shared_buffers"), "1024MB");
        assert_eq!(get(&d, "effective_cache_size"), "3072MB");
        assert_eq!(get(&d, "max_connections"), "256");
        assert_eq!(get(&d, "max_parallel_workers_per_gather"), "2");
        assert_eq!(get(&d, "max_worker_processes"), "8");
    }

    #[test]
    fn a_small_instance_stays_inside_the_limits() {
        let d = derive(Instance {
            memory_mib: 256,
            vcpus: 1,
        });
        assert_eq!(get(&d, "max_connections"), "25");
        assert_eq!(get(&d, "shared_buffers"), "64MB");
        assert_eq!(get(&d, "max_parallel_workers_per_gather"), "0");
        assert_eq!(get(&d, "work_mem"), "2621kB");
    }

    #[test]
    fn a_large_instance_is_capped() {
        let d = derive(Instance {
            memory_mib: 512 * 1024,
            vcpus: 64,
        });
        assert_eq!(get(&d, "max_connections"), "500");
        assert_eq!(get(&d, "maintenance_work_mem"), "2048MB");
        assert_eq!(get(&d, "max_parallel_workers_per_gather"), "4");
        assert_eq!(get(&d, "work_mem"), "65536kB");
    }
}
