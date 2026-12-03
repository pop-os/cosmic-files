// SPDX-License-Identifier: GPL-3.0-only

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Minimum file size (16 MiB) for `.cosmicpart` resumable checkpointing.
pub const RESUMABLE_THRESHOLD_BYTES: u64 = 16 * 1024 * 1024;

/// Exponential moving average speed & ETA tracker for smooth UI progress.
#[derive(Debug, Clone)]
pub struct SpeedSmoother {
    ema_bps: f64,
    last_bytes: u64,
    last_tick: std::time::Instant,
}

impl Default for SpeedSmoother {
    fn default() -> Self {
        Self::new()
    }
}

impl SpeedSmoother {
    pub fn new() -> Self {
        Self {
            ema_bps: 0.0,
            last_bytes: 0,
            last_tick: std::time::Instant::now(),
        }
    }

    /// Update the EMA speed estimate from cumulative `total_bytes_transferred`.
    /// Returns the smoothed speed in bytes/sec.
    pub fn update(&mut self, total_bytes_transferred: u64) -> u64 {
        let now = std::time::Instant::now();
        let dt = now.duration_since(self.last_tick).as_secs_f64();
        if dt < 0.05 {
            return self.ema_bps as u64;
        }
        let delta = total_bytes_transferred.saturating_sub(self.last_bytes);
        let instant_bps = delta as f64 / dt;
        const ALPHA: f64 = 0.25;
        if self.ema_bps <= 0.0 {
            self.ema_bps = instant_bps;
        } else {
            self.ema_bps = ALPHA * instant_bps + (1.0 - ALPHA) * self.ema_bps;
        }
        self.last_bytes = total_bytes_transferred;
        self.last_tick = now;
        self.ema_bps as u64
    }

    pub fn eta_seconds(&self, remaining_bytes: u64) -> Option<Duration> {
        if self.ema_bps < 1.0 {
            return None;
        }
        Some(Duration::from_secs_f64(
            remaining_bytes as f64 / self.ema_bps,
        ))
    }
}

/// On-disk checkpoint sidecar for resumable large file transfers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TransferCheckpoint {
    pub src_len: u64,
    pub src_mtime_nanos: u128,
    pub completed_bytes: u64,
}

impl TransferCheckpoint {
    pub fn part_path(dest: &Path) -> PathBuf {
        let mut s = dest.as_os_str().to_os_string();
        s.push(".cosmicpart");
        PathBuf::from(s)
    }

    pub fn state_path(dest: &Path) -> PathBuf {
        let mut s = dest.as_os_str().to_os_string();
        s.push(".cosmicpart.state");
        PathBuf::from(s)
    }

    pub fn mtime_nanos(meta: &fs::Metadata) -> u128 {
        meta.modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    }

    /// Load a checkpoint if both `.cosmicpart` and `.cosmicpart.state` exist and match `src_meta`.
    pub fn load_valid(dest: &Path, src_len: u64, src_mtime_nanos: u128) -> Option<Self> {
        let part = Self::part_path(dest);
        let state = Self::state_path(dest);
        let part_len = fs::metadata(&part).ok()?.len();
        let raw = fs::read_to_string(&state).ok()?;
        let mut parts = raw.trim().split(':');
        let saved_len: u64 = parts.next()?.parse().ok()?;
        let saved_mtime: u128 = parts.next()?.parse().ok()?;
        let completed: u64 = parts.next()?.parse().ok()?;

        if saved_len == src_len
            && saved_mtime == src_mtime_nanos
            && completed > 0
            && completed <= src_len
            && completed <= part_len
        {
            Some(Self {
                src_len: saved_len,
                src_mtime_nanos: saved_mtime,
                completed_bytes: completed,
            })
        } else {
            None
        }
    }

    pub fn save(&self, dest: &Path) -> io::Result<()> {
        let state = Self::state_path(dest);
        let payload = format!(
            "{}:{}:{}",
            self.src_len, self.src_mtime_nanos, self.completed_bytes
        );
        fs::write(state, payload)
    }

    pub fn cleanup(dest: &Path) {
        let _ = fs::remove_file(Self::state_path(dest));
        let _ = fs::remove_file(Self::part_path(dest));
    }

    pub fn cleanup_state_only(dest: &Path) {
        let _ = fs::remove_file(Self::state_path(dest));
    }
}

/// Helper to compute `SystemTime` mtime nanos safely.
pub fn system_time_nanos(t: SystemTime) -> u128 {
    t.duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checkpoint_roundtrip_and_invalidation() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("big.iso");
        let part = TransferCheckpoint::part_path(&dest);
        fs::write(&part, vec![0xAAu8; 4096]).unwrap();

        let cp = TransferCheckpoint {
            src_len: 8192,
            src_mtime_nanos: 123456789,
            completed_bytes: 4096,
        };
        cp.save(&dest).unwrap();

        let loaded = TransferCheckpoint::load_valid(&dest, 8192, 123456789).unwrap();
        assert_eq!(loaded, cp);

        // Mismatched mtime invalidates checkpoint
        assert!(TransferCheckpoint::load_valid(&dest, 8192, 999).is_none());

        TransferCheckpoint::cleanup(&dest);
        assert!(!part.exists());
        assert!(!TransferCheckpoint::state_path(&dest).exists());
    }

    #[test]
    fn speed_smoother_computes_eta() {
        let mut s = SpeedSmoother {
            ema_bps: 100_000_000.0,
            last_bytes: 0,
            last_tick: std::time::Instant::now(),
        };
        let eta = s.eta_seconds(500_000_000).unwrap();
        assert_eq!(eta.as_secs(), 5);
        // Immediate update within <50ms returns current EMA
        assert_eq!(s.update(1024), 100_000_000);
    }
}
