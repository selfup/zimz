// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Regis Boudinot

use std::collections::{HashMap, VecDeque};
use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};

use lru::LruCache;

use crate::cluster::ClusterData;
use crate::dirent::Dirent;

struct PoolState {
    map: LruCache<(u64, u32), Arc<ClusterData>>,
    bytes: usize,
    budget: usize,
    /// `(clusters, bytes)` held for each archive, for per-archive statistics.
    per: HashMap<u64, (usize, usize)>,
}

struct PoolInner {
    state: Mutex<PoolState>,
    next_id: AtomicU64,
}

/// A byte-budgeted LRU of decoded clusters, which any number of archives can share.
///
/// Give every archive of a library the same pool (through
/// [`OpenConfig::cluster_pool`](crate::OpenConfig::cluster_pool)) and the budget bounds
/// their clusters together: a busy archive can use what an idle one is not, instead of
/// each getting a fixed slice. An archive opened without a pool gets a private one sized
/// by `cluster_cache_bytes`.
#[derive(Clone)]
pub struct ClusterPool {
    inner: Arc<PoolInner>,
}

impl std::fmt::Debug for ClusterPool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClusterPool")
            .field("budget", &self.budget())
            .field("bytes", &self.bytes())
            .finish()
    }
}

impl ClusterPool {
    pub fn new(budget_bytes: usize) -> Self {
        Self {
            inner: Arc::new(PoolInner {
                state: Mutex::new(PoolState {
                    map: LruCache::unbounded(),
                    bytes: 0,
                    budget: budget_bytes,
                    per: HashMap::new(),
                }),
                next_id: AtomicU64::new(0),
            }),
        }
    }

    /// The byte budget the clusters of all archives in the pool share.
    pub fn budget(&self) -> usize {
        self.state().budget
    }

    /// Bytes held by clusters of all archives now.
    pub fn bytes(&self) -> usize {
        self.state().bytes
    }

    /// Clusters held now.
    pub fn len(&self) -> usize {
        self.state().map.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn state(&self) -> std::sync::MutexGuard<'_, PoolState> {
        self.inner
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

/// One archive's view of a [`ClusterPool`].
pub(crate) struct ClusterCache {
    pool: ClusterPool,
    id: u64,
    hits: AtomicU64,
    misses: AtomicU64,
}

impl ClusterCache {
    /// A cache of its own with the given byte budget.
    pub fn new(budget: usize) -> Self {
        Self::in_pool(&ClusterPool::new(budget))
    }

    pub fn in_pool(pool: &ClusterPool) -> Self {
        Self {
            id: pool.inner.next_id.fetch_add(1, Ordering::Relaxed),
            pool: pool.clone(),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
        }
    }

    /// Look a cluster up, counting the lookup as a hit or a miss.
    pub fn get(&self, index: u32) -> Option<Arc<ClusterData>> {
        let found = self.pool.state().map.get(&(self.id, index)).cloned();
        let counter = if found.is_some() {
            &self.hits
        } else {
            &self.misses
        };
        counter.fetch_add(1, Ordering::Relaxed);
        found
    }

    /// Look a cluster up without counting it as a hit or a miss (a second look after
    /// waiting for another thread's decode).
    pub fn peek(&self, index: u32) -> Option<Arc<ClusterData>> {
        self.pool.state().map.peek(&(self.id, index)).cloned()
    }

    /// `(hits, misses)` of [`ClusterCache::get`] so far.
    pub fn lookups(&self) -> (u64, u64) {
        (
            self.hits.load(Ordering::Relaxed),
            self.misses.load(Ordering::Relaxed),
        )
    }

    pub fn insert(&self, index: u32, data: Arc<ClusterData>) {
        let fp = data.memory_footprint();
        let mut s = self.pool.state();
        if let Some((_, old)) = s.map.push((self.id, index), data) {
            // the same cluster decoded twice: replace, don't double count
            let old = old.memory_footprint();
            s.bytes = s.bytes.saturating_sub(old);
            let mine = s.per.entry(self.id).or_default();
            mine.0 -= 1;
            mine.1 = mine.1.saturating_sub(old);
        }
        s.bytes += fp;
        let mine = s.per.entry(self.id).or_default();
        mine.0 += 1;
        mine.1 += fp;
        // the budget is global: evict the least recently used cluster of any archive, but
        // always keep the one just inserted
        while s.bytes > s.budget && s.map.len() > 1 {
            let Some(((owner, _), evicted)) = s.map.pop_lru() else {
                break;
            };
            let size = evicted.memory_footprint();
            s.bytes = s.bytes.saturating_sub(size);
            if let Some(theirs) = s.per.get_mut(&owner) {
                theirs.0 = theirs.0.saturating_sub(1);
                theirs.1 = theirs.1.saturating_sub(size);
            }
        }
    }

    /// `(clusters, bytes)` held for this archive.
    pub fn stats(&self) -> (usize, usize) {
        self.pool
            .state()
            .per
            .get(&self.id)
            .copied()
            .unwrap_or((0, 0))
    }
}

impl Drop for ClusterCache {
    /// An archive that goes away takes its clusters with it.
    fn drop(&mut self) {
        let mut s = self.pool.state();
        let mine: Vec<(u64, u32)> = s
            .map
            .iter()
            .map(|(k, _)| *k)
            .filter(|(owner, _)| *owner == self.id)
            .collect();
        for key in mine {
            if let Some(data) = s.map.pop(&key) {
                s.bytes = s.bytes.saturating_sub(data.memory_footprint());
            }
        }
        s.per.remove(&self.id);
    }
}

/// One decode in progress; followers wait on it.
pub(crate) struct Flight {
    done: Mutex<bool>,
    finished: Condvar,
}

impl Flight {
    /// Block until the leader is done (successfully or not).
    pub fn wait(&self) {
        let mut done = self.done.lock().unwrap_or_else(PoisonError::into_inner);
        while !*done {
            done = self
                .finished
                .wait(done)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }
}

/// The decodes in progress, by cluster. When several threads miss the cache on the same
/// cluster at once, one decodes it and the others wait for the result instead of each
/// decoding (and holding the memory for) their own copy. Nothing is remembered once the
/// leader is done, so a failed decode is retried by the next caller, never cached.
pub(crate) struct Flights {
    active: Mutex<HashMap<u32, Arc<Flight>>>,
}

/// What [`Flights::enter`] decided for the caller.
pub(crate) enum Entry<'a> {
    /// Nobody is decoding this cluster: the caller is. Dropping the guard (also on error
    /// or panic) wakes everyone waiting.
    Lead(LeadGuard<'a>),
    /// Someone else is decoding it: [`Flight::wait`] for them, then look in the cache.
    Follow(Arc<Flight>),
}

pub(crate) struct LeadGuard<'a> {
    flights: &'a Flights,
    index: u32,
    flight: Arc<Flight>,
}

impl Flights {
    pub fn new() -> Self {
        Self {
            active: Mutex::new(HashMap::new()),
        }
    }

    pub fn enter(&self, index: u32) -> Entry<'_> {
        let mut active = self.active.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(flight) = active.get(&index) {
            return Entry::Follow(flight.clone());
        }
        let flight = Arc::new(Flight {
            done: Mutex::new(false),
            finished: Condvar::new(),
        });
        active.insert(index, flight.clone());
        Entry::Lead(LeadGuard {
            flights: self,
            index,
            flight,
        })
    }
}

impl Drop for LeadGuard<'_> {
    fn drop(&mut self) {
        // leave the map first, so a woken thread that misses the cache leads a retry
        self.flights
            .active
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.index);
        *self
            .flight
            .done
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = true;
        self.flight.finished.notify_all();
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
    fn archives_in_one_pool_share_its_budget() {
        let footprint = cluster(0, 10).memory_footprint();
        let pool = ClusterPool::new(footprint * 3 + 1);
        let (a, b) = (ClusterCache::in_pool(&pool), ClusterCache::in_pool(&pool));
        a.insert(0, cluster(0, 10));
        a.insert(1, cluster(1, 10));
        b.insert(0, cluster(0, 10)); // the same index in another archive is another cluster
        assert_eq!((a.stats(), b.stats()), ((2, footprint * 2), (1, footprint)));
        assert_eq!(pool.bytes(), footprint * 3);

        // the pool is full: a fourth cluster evicts the least recently used one, wherever
        // it lives (a's cluster 0, the oldest)
        b.insert(1, cluster(1, 10));
        assert!(a.peek(0).is_none() && a.peek(1).is_some());
        assert!(b.peek(0).is_some() && b.peek(1).is_some());
        assert_eq!((a.stats().0, b.stats().0), (1, 2));
        assert_eq!(pool.bytes(), footprint * 3);

        // lookups are counted per archive, not per pool
        assert!(a.get(1).is_some() && a.get(0).is_none());
        assert_eq!(a.lookups(), (1, 1));
        assert_eq!(b.lookups(), (0, 0));

        // an archive that goes away takes its clusters with it
        drop(a);
        assert_eq!((pool.len(), pool.bytes()), (2, footprint * 2));
        assert_eq!(b.stats(), (2, footprint * 2));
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
