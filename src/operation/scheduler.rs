// SPDX-License-Identifier: GPL-3.0-only

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, LazyLock, Mutex};
use tokio::sync::{Mutex as TokioMutex, OwnedMutexGuard};

pub static DEVICE_SCHEDULER: LazyLock<DeviceScheduler> = LazyLock::new(DeviceScheduler::new);

/// Serializes concurrent file transfers targeting the same rotational HDD
/// while allowing SSD/NVMe and distinct-drive transfers to run in parallel.
#[derive(Debug, Default)]
pub struct DeviceScheduler {
    locks: Mutex<HashMap<u64, Arc<TokioMutex<()>>>>,
}

impl DeviceScheduler {
    pub fn new() -> Self {
        Self::default()
    }

    /// Acquire per-device locks (in sorted device-ID order to prevent deadlocks)
    /// for any rotational block devices involved in `paths`.
    pub async fn acquire_for_paths(&self, paths: &[&Path]) -> Vec<OwnedMutexGuard<()>> {
        let mut devs: Vec<u64> = paths
            .iter()
            .filter_map(|p| device_id_for_path(p))
            .filter(|&dev| is_rotational_device(dev))
            .collect();
        devs.sort_unstable();
        devs.dedup();

        let mutexes: Vec<Arc<TokioMutex<()>>> = {
            let mut map = self.locks.lock().unwrap_or_else(|e| e.into_inner());
            devs.into_iter()
                .map(|dev| {
                    map.entry(dev)
                        .or_insert_with(|| Arc::new(TokioMutex::new(())))
                        .clone()
                })
                .collect()
        };

        let mut guards = Vec::with_capacity(mutexes.len());
        for m in mutexes {
            guards.push(m.lock_owned().await);
        }
        guards
    }
}

/// Resolve `st_dev` for `path`, walking up to the nearest existing ancestor if `path`
/// does not exist yet (e.g., a destination file/folder before creation).
pub fn device_id_for_path(path: &Path) -> Option<u64> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let mut cur = Some(path);
        while let Some(p) = cur {
            if let Ok(meta) = std::fs::metadata(p) {
                return Some(meta.dev());
            }
            cur = p.parent();
        }
        None
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        None
    }
}

/// Returns `true` if Linux sysfs reports `queue/rotational == 1` for `dev`.
pub fn is_rotational_device(dev: u64) -> bool {
    #[cfg(target_os = "linux")]
    {
        let major = libc::major(dev);
        let minor = libc::minor(dev);
        let sysfs = format!("/sys/dev/block/{major}:{minor}/queue/rotational");
        std::fs::read_to_string(sysfs)
            .map(|s| s.trim() == "1")
            .unwrap_or(false)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = dev;
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn scheduler_acquires_without_deadlock_on_duplicate_paths() {
        let sched = DeviceScheduler::new();
        let tmp = std::env::temp_dir();
        let guards = sched.acquire_for_paths(&[&tmp, &tmp]).await;
        drop(guards);
    }
}
