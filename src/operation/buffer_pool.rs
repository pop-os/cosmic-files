// SPDX-License-Identifier: GPL-3.0-only

use std::sync::{Arc, Mutex};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::config::TransferCacheConfig;

/// Bounded, reusable RAM slab pool for pipelined file transfers.
///
/// Enforces a global memory ceiling across concurrent operations via a `Semaphore`
/// and recycles `Vec<u8>` slabs to avoid repeated large allocations.
#[derive(Debug)]
pub struct RamSlabPool {
    semaphore: Arc<Semaphore>,
    free_slabs: Arc<Mutex<Vec<Vec<u8>>>>,
    chunk_size: usize,
    max_slabs: usize,
}

impl RamSlabPool {
    /// Create a new slab pool from `TransferCacheConfig`.
    pub fn from_config(cfg: &TransferCacheConfig) -> Self {
        let chunk_size = cfg.effective_chunk_size_bytes();
        let budget = cfg.effective_ram_budget_bytes();
        let max_slabs = if budget == 0 {
            1
        } else {
            (budget / chunk_size).max(1)
        };
        Self::new(chunk_size, max_slabs)
    }

    /// Create a new slab pool with explicit `chunk_size` (bytes) and `max_slabs` count.
    pub fn new(chunk_size: usize, max_slabs: usize) -> Self {
        let chunk_size = chunk_size.max(TransferCacheConfig::LEGACY_CHUNK_BYTES);
        let max_slabs = max_slabs.max(1);
        Self {
            semaphore: Arc::new(Semaphore::new(max_slabs)),
            free_slabs: Arc::new(Mutex::new(Vec::with_capacity(max_slabs.min(64)))),
            chunk_size,
            max_slabs,
        }
    }

    pub const fn chunk_size(&self) -> usize {
        self.chunk_size
    }

    pub const fn max_slabs(&self) -> usize {
        self.max_slabs
    }

    /// Acquire a RAM slab, waiting asynchronously if the global budget is currently saturated.
    pub async fn acquire(&self) -> Option<RamSlab> {
        let permit = self.semaphore.clone().acquire_owned().await.ok()?;
        let mut buf = {
            let mut free = self.free_slabs.lock().ok()?;
            free.pop()
        }
        .unwrap_or_else(|| vec![0u8; self.chunk_size]);

        if buf.len() != self.chunk_size {
            buf.resize(self.chunk_size, 0);
        }

        Some(RamSlab {
            buf: Some(buf),
            free_slabs: self.free_slabs.clone(),
            _permit: permit,
        })
    }
}

/// RAII guard for a borrowed RAM slab. Returns the buffer to the pool on drop.
#[derive(Debug)]
pub struct RamSlab {
    buf: Option<Vec<u8>>,
    free_slabs: Arc<Mutex<Vec<Vec<u8>>>>,
    _permit: OwnedSemaphorePermit,
}

impl RamSlab {
    /// Take ownership of the underlying `Vec<u8>` (e.g. for `compio` `IoBuf` kernel transfer).
    pub fn take_buf(&mut self) -> Vec<u8> {
        self.buf.take().unwrap_or_default()
    }

    /// Restore ownership of the `Vec<u8>` after `compio` I/O completes.
    pub fn put_buf(&mut self, buf: Vec<u8>) {
        self.buf = Some(buf);
    }
}

impl Drop for RamSlab {
    fn drop(&mut self) {
        if let Some(buf) = self.buf.take()
            && !buf.is_empty()
            && let Ok(mut free) = self.free_slabs.lock()
        {
            free.push(buf);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_zero_budget_uses_128k_single_slab() {
        let cfg = TransferCacheConfig {
            ram_budget_mb: 0,
            ..Default::default()
        };
        let pool = RamSlabPool::from_config(&cfg);
        assert_eq!(pool.chunk_size(), TransferCacheConfig::LEGACY_CHUNK_BYTES);
        assert_eq!(pool.max_slabs(), 1);
    }

    #[tokio::test]
    async fn slab_is_recycled_on_drop() {
        let pool = RamSlabPool::new(128 * 1024, 2);
        {
            let mut s1 = pool.acquire().await.expect("slab 1");
            let buf = s1.take_buf();
            assert_eq!(buf.len(), 128 * 1024);
            s1.put_buf(buf);
        }
        let free_count = pool.free_slabs.lock().unwrap().len();
        assert_eq!(free_count, 1);
    }
}
