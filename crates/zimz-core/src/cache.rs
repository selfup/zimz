// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Regis Boudinot

use std::collections::VecDeque;
use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use lru::LruCache;

use crate::cluster::ClusterData;
use crate::dirent::Dirent;

struct ClusterInner {
    map: LruCache<u32, Arc<ClusterData>>,
    bytes: usize,
    budget: usize,
}

/// LRU of decoded clusters bounded by a byte budget.
pub(crate) struct ClusterCache {
    inner: Mutex<ClusterInner>,
    hits: AtomicU64,
    misses: AtomicU64,
}

impl ClusterCache {
    pub fn new(budget: usize) -> Self {
        Self {
            inner: Mutex::new(ClusterInner {
                map: LruCache::unbounded(),
                bytes: 0,
                budget,
            }),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
        }
    }

    /// Look a cluster up, counting the lookup as a hit or a miss.
    pub fn get(&self, index: u32) -> Option<Arc<ClusterData>> {
        let found = self
            .inner
            .lock()
            .ok()
            .and_then(|mut i| i.map.get(&index).cloned());
        let counter = if found.is_some() {
            &self.hits
        } else {
            &self.misses
        };
        counter.fetch_add(1, Ordering::Relaxed);
        found
    }

    /// `(hits, misses)` of [`ClusterCache::get`] so far.
    pub fn lookups(&self) -> (u64, u64) {
        (
            self.hits.load(Ordering::Relaxed),
            self.misses.load(Ordering::Relaxed),
        )
    }

    pub fn insert(&self, index: u32, data: Arc<ClusterData>) {
        let Ok(mut inner) = self.inner.lock() else {
            return;
        };
        let fp = data.memory_footprint();
        if let Some(old) = inner.map.push(index, data) {
            inner.bytes = inner.bytes.saturating_sub(old.1.memory_footprint());
        }
        inner.bytes += fp;
        while inner.bytes > inner.budget && inner.map.len() > 1 {
            if let Some((_, evicted)) = inner.map.pop_lru() {
                inner.bytes = inner.bytes.saturating_sub(evicted.memory_footprint());
            } else {
                break;
            }
        }
    }

    pub fn stats(&self) -> (usize, usize) {
        self.inner.lock().map_or((0, 0), |i| (i.map.len(), i.bytes))
    }
}

/// How many clusters are remembered as "one blob was already streamed out of it".
const STREAMED_MEMORY: usize = 64;

/// Clusters from which a single blob was recently decoded without keeping the cluster.
/// A second read from the same cluster is a sign of locality (a scan, an article and
/// its neighbours), so that one decodes and caches the whole cluster.
pub(crate) struct StreamedClusters {
    recent: Mutex<VecDeque<u32>>,
}

impl StreamedClusters {
    pub fn new() -> Self {
        Self {
            recent: Mutex::new(VecDeque::with_capacity(STREAMED_MEMORY)),
        }
    }

    /// Whether `index` was marked and not yet taken. Taking it forgets it: the caller is
    /// about to cache the whole cluster.
    pub fn take(&self, index: u32) -> bool {
        let Ok(mut recent) = self.recent.lock() else {
            return false;
        };
        match recent.iter().position(|&i| i == index) {
            Some(pos) => {
                recent.remove(pos);
                true
            }
            None => false,
        }
    }

    pub fn mark(&self, index: u32) {
        let Ok(mut recent) = self.recent.lock() else {
            return;
        };
        if recent.contains(&index) {
            return;
        }
        if recent.len() == STREAMED_MEMORY {
            recent.pop_front();
        }
        recent.push_back(index);
    }
}

/// LRU of parsed directory entries.
pub(crate) struct DirentCache {
    inner: Mutex<LruCache<u32, Arc<Dirent>>>,
    hits: AtomicU64,
    misses: AtomicU64,
}

impl DirentCache {
    pub fn new(entries: usize) -> Self {
        let cap = NonZeroUsize::new(entries.max(1)).expect("non-zero");
        Self {
            inner: Mutex::new(LruCache::new(cap)),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
        }
    }

    /// Look an entry up, counting the lookup as a hit or a miss.
    pub fn get(&self, index: u32) -> Option<Arc<Dirent>> {
        let found = self
            .inner
            .lock()
            .ok()
            .and_then(|mut m| m.get(&index).cloned());
        let counter = if found.is_some() {
            &self.hits
        } else {
            &self.misses
        };
        counter.fetch_add(1, Ordering::Relaxed);
        found
    }

    /// `(hits, misses, entries)`.
    pub fn stats(&self) -> (u64, u64, usize) {
        (
            self.hits.load(Ordering::Relaxed),
            self.misses.load(Ordering::Relaxed),
            self.inner.lock().map_or(0, |m| m.len()),
        )
    }

    pub fn insert(&self, index: u32, d: Arc<Dirent>) {
        if let Ok(mut m) = self.inner.lock() {
            m.put(index, d);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cluster::{ClusterReadConfig, read_cluster};
    use crate::dirent::DirentKind;
    use crate::source::MemorySource;

    fn cluster(index: u32, blobs: usize) -> Arc<ClusterData> {
        let mut c = vec![1u8];
        let width = 4;
        let base = ((blobs + 1) * width) as u32;
        for i in 0..=blobs {
            c.extend_from_slice(&(base + i as u32).to_le_bytes());
        }
        c.extend_from_slice(&vec![0u8; blobs]);
        let src = MemorySource::new(c);
        Arc::new(
            read_cluster(
                &src,
                index,
                0,
                &ClusterReadConfig {
                    max_decompressed: 1 << 20,
                    max_blobs: 1000,
                },
            )
            .unwrap(),
        )
    }

    #[test]
    fn cluster_cache_evicts_by_bytes_and_keeps_one() {
        let footprint = cluster(0, 10).memory_footprint();
        let cache = ClusterCache::new(footprint * 2 + 1);
        cache.insert(0, cluster(0, 10));
        cache.insert(1, cluster(1, 10));
        assert_eq!(cache.stats(), (2, footprint * 2));
        assert!(
            cache.get(0).is_some(),
            "touch 0 so 1 becomes least recently used"
        );
        cache.insert(2, cluster(2, 10));
        assert_eq!(cache.stats().0, 2);
        assert!(cache.get(1).is_none(), "1 was evicted");
        assert!(cache.get(0).is_some() && cache.get(2).is_some());
        let tiny = ClusterCache::new(1);
        tiny.insert(7, cluster(7, 50));
        assert_eq!(tiny.stats().0, 1, "always keeps the last inserted cluster");
        tiny.insert(7, cluster(7, 50));
        assert_eq!(
            tiny.stats().0,
            1,
            "re-inserting the same key does not double count"
        );
        assert_eq!(tiny.get(8).map(|c| c.index()), None);
    }

    #[test]
    fn dirent_cache_is_lru() {
        let mk = |i: u32| {
            Arc::new(Dirent {
                index: i,
                namespace: b'C',
                mime: 0,
                path: i.to_string(),
                title: String::new(),
                kind: DirentKind::LinkTarget,
            })
        };
        let cache = DirentCache::new(2);
        cache.insert(1, mk(1));
        cache.insert(2, mk(2));
        assert!(cache.get(1).is_some());
        cache.insert(3, mk(3));
        assert!(cache.get(2).is_none() && cache.get(1).is_some() && cache.get(3).is_some());
        let zero = DirentCache::new(0);
        zero.insert(1, mk(1));
        assert!(zero.get(1).is_some(), "capacity 0 is treated as 1");
    }
}
