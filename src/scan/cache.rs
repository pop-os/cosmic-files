// SPDX-License-Identifier: GPL-3.0-only

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use crate::config::IconSizes;
use crate::item::Item;

/// Global hot-directory listing cache for instant back/forward & tab switching on slow HDDs.
pub static DIR_CACHE: LazyLock<Mutex<DirCache>> =
    LazyLock::new(|| Mutex::new(DirCache::new(64, Duration::from_secs(30))));

#[derive(Clone)]
struct CacheEntry {
    key: (PathBuf, IconSizes),
    items: Vec<Item>,
    inserted_at: Instant,
}

/// Bounded LRU directory listing cache invalidated by `notify` filesystem events.
pub struct DirCache {
    entries: VecDeque<CacheEntry>,
    max_entries: usize,
    ttl: Duration,
}

impl DirCache {
    pub fn new(max_entries: usize, ttl: Duration) -> Self {
        Self {
            entries: VecDeque::with_capacity(max_entries),
            max_entries: max_entries.max(1),
            ttl,
        }
    }

    pub fn get(&mut self, path: &Path, sizes: IconSizes) -> Option<Vec<Item>> {
        let now = Instant::now();
        let pos = self
            .entries
            .iter()
            .position(|e| e.key.0 == path && e.key.1 == sizes)?;

        if now.duration_since(self.entries[pos].inserted_at) > self.ttl {
            self.entries.remove(pos);
            return None;
        }

        let entry = self.entries.remove(pos)?;
        let items = entry.items.clone();
        self.entries.push_back(entry);
        Some(items)
    }

    pub fn insert(&mut self, path: PathBuf, sizes: IconSizes, items: Vec<Item>) {
        self.entries
            .retain(|e| !(e.key.0 == path && e.key.1 == sizes));
        while self.entries.len() >= self.max_entries {
            self.entries.pop_front();
        }
        self.entries.push_back(CacheEntry {
            key: (path, sizes),
            items,
            inserted_at: Instant::now(),
        });
    }

    /// Invalidate any cached directory matching `path` or its parent directory.
    pub fn invalidate_path(&mut self, path: &Path) {
        let parent = path.parent();
        self.entries
            .retain(|e| e.key.0 != path && parent != Some(e.key.0.as_path()));
    }

    pub fn clear(&mut self) {
        self.entries.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dir_cache_evicts_lru_and_invalidates_parent() {
        let mut cache = DirCache::new(2, Duration::from_secs(60));
        let sizes = IconSizes::default();
        let a = PathBuf::from("/tmp/a");
        let b = PathBuf::from("/tmp/b");
        let c = PathBuf::from("/tmp/c");

        cache.insert(a.clone(), sizes, Vec::new());
        cache.insert(b.clone(), sizes, Vec::new());
        // Touch `a` so `b` becomes LRU
        assert!(cache.get(&a, sizes).is_some());
        cache.insert(c.clone(), sizes, Vec::new());
        assert!(cache.get(&b, sizes).is_none());
        assert!(cache.get(&a, sizes).is_some());

        // Invalidating child `/tmp/a/file.txt` invalidates `/tmp/a`
        cache.invalidate_path(Path::new("/tmp/a/file.txt"));
        assert!(cache.get(&a, sizes).is_none());
    }
}
