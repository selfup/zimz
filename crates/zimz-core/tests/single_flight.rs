// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Regis Boudinot

//! Threads that miss the cluster cache on the same cluster at once share one decode.
//!
//! A source that stalls (and, when told to, fails) the first read of one cluster keeps the
//! leader busy long enough for every other thread to arrive, so the tests are
//! deterministic without depending on timing luck: the number of reads that reached the
//! cluster is counted at the source, independent of the archive's own counters.

mod common;

use std::borrow::Cow;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Barrier};
use std::time::Duration;

use common::builder::ZimBuilder;
use zimz_core::source::{MemorySource, Source};
use zimz_core::{Archive, OpenConfig};

#[derive(Default)]
struct Gate {
    /// Offset of the cluster being watched (`u64::MAX` = none).
    watch: AtomicU64,
    /// Reads of the first byte of that cluster, i.e. decodes started.
    reads: AtomicU64,
    /// Fail the next such read.
    fail_next: AtomicBool,
}

struct GatedSource {
    inner: MemorySource,
    gate: Arc<Gate>,
}

impl Source for GatedSource {
    fn len(&self) -> u64 {
        self.inner.len()
    }

    fn slice(&self, offset: u64, len: usize) -> zimz_core::Result<Cow<'_, [u8]>> {
        if len == 1 && offset == self.gate.watch.load(Ordering::SeqCst) {
            self.gate.reads.fetch_add(1, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(150));
            if self.gate.fail_next.swap(false, Ordering::SeqCst) {
                return Err(std::io::Error::other("injected read failure").into());
            }
        }
        self.inner.slice(offset, len)
    }

    fn contiguous_tail(&self, offset: u64) -> Option<&[u8]> {
        self.inner.contiguous_tail(offset)
    }

    fn describe(&self) -> String {
        "gated".into()
    }
}

/// An archive with one article, the gate watching that article's cluster, the article's
/// `(cluster, blob)`, and how many clusters opening the archive already decoded.
fn archive() -> (Arc<Archive>, Arc<Gate>, u32, u32, u64) {
    // a tiny cluster limit puts the article in a cluster of its own, which nothing
    // touches while the archive is opened
    let mut builder = ZimBuilder::new_scheme().html("A", "A", &"x".repeat(500));
    builder.cluster_limit = 1;
    let bytes = builder.build();
    let gate = Arc::new(Gate::default());
    gate.watch.store(u64::MAX, Ordering::SeqCst);
    let source = GatedSource {
        inner: MemorySource::new(bytes),
        gate: gate.clone(),
    };
    let archive = Archive::from_source_with(Box::new(source), OpenConfig::default()).expect("open");
    let entry = archive.entry_by_path(b'C', "A").unwrap().unwrap();
    let (cluster, blob) = entry.location().expect("an item");
    gate.watch
        .store(archive.cluster_offset(cluster).unwrap(), Ordering::SeqCst);
    let decoded = archive.stats().cluster_decodes;
    (Arc::new(archive), gate, cluster, blob, decoded)
}

/// Run `f` on `n` threads released together; returns what each returned.
fn together<T: Send + 'static>(n: usize, f: impl Fn() -> T + Send + Sync + 'static) -> Vec<T> {
    let f = Arc::new(f);
    let start = Arc::new(Barrier::new(n));
    let threads: Vec<_> = (0..n)
        .map(|_| {
            let (f, start) = (f.clone(), start.clone());
            std::thread::spawn(move || {
                start.wait();
                f()
            })
        })
        .collect();
    threads.into_iter().map(|t| t.join().unwrap()).collect()
}

#[test]
fn concurrent_cluster_reads_decode_once() {
    let (archive, gate, cluster, _, decoded) = archive();
    let a = archive.clone();
    let got = together(12, move || a.cluster(cluster).unwrap());

    assert_eq!(
        gate.reads.load(Ordering::SeqCst),
        1,
        "one decode reached the source"
    );
    let s = archive.stats();
    assert_eq!(s.cluster_decodes - decoded, 1, "{s:?}");
    assert!(s.cluster_coalesced >= 1, "{s:?}");
    assert!(
        got.iter().all(|c| Arc::ptr_eq(c, &got[0])),
        "every thread got the same cluster"
    );
}

#[test]
fn concurrent_blob_reads_decode_once() {
    let (archive, gate, cluster, blob, decoded) = archive();
    let a = archive.clone();
    let got = together(12, move || a.blob(cluster, blob).unwrap().to_vec());

    // one decode: `blob` peeks at the info byte, then `read_cluster` reads it again
    assert_eq!(gate.reads.load(Ordering::SeqCst), 2);
    assert_eq!(archive.stats().cluster_decodes - decoded, 1);
    assert!(got.iter().all(|b| b == &got[0] && !b.is_empty()));
}

#[test]
fn a_failed_decode_is_not_cached() {
    let (archive, gate, cluster, _, decoded) = archive();
    gate.fail_next.store(true, Ordering::SeqCst);
    assert!(archive.cluster(cluster).is_err());
    assert_eq!(archive.stats().cluster_decodes - decoded, 0);

    assert!(archive.cluster(cluster).is_ok(), "the next call retries");
    assert_eq!(gate.reads.load(Ordering::SeqCst), 2);
    assert_eq!(archive.stats().cluster_decodes - decoded, 1);
}

/// The leader fails while others wait: exactly one of them takes over, and the rest
/// share its result.
#[test]
fn waiters_retry_when_the_leader_fails() {
    let (archive, gate, cluster, _, decoded) = archive();
    gate.fail_next.store(true, Ordering::SeqCst);
    let a = archive.clone();
    let results = together(6, move || a.cluster(cluster).is_ok());

    assert_eq!(results.iter().filter(|ok| !**ok).count(), 1, "{results:?}");
    assert_eq!(
        gate.reads.load(Ordering::SeqCst),
        2,
        "one failure, one retry"
    );
    assert_eq!(archive.stats().cluster_decodes - decoded, 1);
    assert_eq!(
        archive.stats().cluster_coalesced,
        4,
        "only waiters that saw the cached retry are counted as coalesced"
    );
}

#[test]
fn blob_waiters_retry_under_single_flight_when_leader_fails() {
    let (archive, gate, cluster, blob, decoded) = archive();
    gate.fail_next.store(true, Ordering::SeqCst);
    let a = archive.clone();
    let results = together(6, move || a.blob(cluster, blob).is_ok());

    assert_eq!(results.iter().filter(|ok| !**ok).count(), 1, "{results:?}");
    assert_eq!(archive.stats().cluster_decodes - decoded, 1);
    assert_eq!(
        archive.stats().cluster_coalesced,
        4,
        "only the waiters that coalesced onto the cached retry are counted"
    );
}

#[cfg(feature = "zstd-c")]
#[test]
fn concurrent_compressed_blob_reads_promote_once() {
    use common::builder::Codec;

    let mut builder = ZimBuilder::new_scheme();
    builder.codec = Codec::Zstd;
    builder.cluster_limit = 1 << 20;
    for i in 0..4 {
        builder = builder.html(&format!("P{i}"), &format!("P{i}"), &"x".repeat(500));
    }
    let bytes = builder.build();
    let gate = Arc::new(Gate::default());
    gate.watch.store(u64::MAX, Ordering::SeqCst);
    let source = GatedSource {
        inner: MemorySource::new(bytes),
        gate: gate.clone(),
    };
    let archive =
        Arc::new(Archive::from_source_with(Box::new(source), OpenConfig::default()).expect("open"));
    let entry = archive.entry_by_path(b'C', "P0").unwrap().unwrap();
    let (cluster, blob) = entry.location().expect("an item");
    assert_eq!(blob, 0, "P0 is in the first half so the first read streams");
    gate.watch
        .store(archive.cluster_offset(cluster).unwrap(), Ordering::SeqCst);
    let decoded = archive.stats().cluster_decodes;
    let streams = archive.stats().blob_streams;

    let a = archive.clone();
    let got = together(6, move || a.blob(cluster, blob).unwrap().to_vec());

    assert!(got.iter().all(|b| b == &got[0] && !b.is_empty()));
    assert_eq!(
        gate.reads.load(Ordering::SeqCst),
        2,
        "one streamed read, then one single-flight full decode"
    );
    let s = archive.stats();
    assert_eq!(s.blob_streams - streams, 1, "{s:?}");
    assert_eq!(s.cluster_decodes - decoded, 1, "{s:?}");
    assert_eq!(s.cluster_coalesced, 4, "{s:?}");
}
