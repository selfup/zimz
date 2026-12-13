// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Regis Boudinot

//! Isolated integration test with a tracking `#[global_allocator]`: decoding a cold
//! cluster must allocate what the cluster holds and not much more.
//!
//! The payload is sized from the offset table once that is read, so the buffer is
//! allocated once at its final size (no doubling and copying), and the compressed bytes
//! are handed to the decoder straight from the source instead of through another buffer.

#![cfg(any(feature = "zstd-c", feature = "xz-c"))]

mod common;

use common::builder::{Codec, ZimBuilder};
use zimz_core::source::MemorySource;
use zimz_core::{Archive, OpenConfig};
use zimz_testkit::alloc::{CountingAlloc, Stats, measure};

#[global_allocator]
static ALLOCATOR: CountingAlloc = CountingAlloc;

const BLOBS: usize = 8;
const BLOB_BYTES: usize = 256 << 10;

/// Text that compresses, but not to nothing, and differs per blob.
fn blob(seed: u64) -> Vec<u8> {
    let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    let mut out = Vec::with_capacity(BLOB_BYTES);
    while out.len() < BLOB_BYTES {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        out.extend_from_slice(format!("word{} ", x % 5000).as_bytes());
    }
    out.truncate(BLOB_BYTES);
    out
}

/// One cluster of `BLOBS` blobs of `BLOB_BYTES`, compressed with `codec`.
fn archive(codec: Codec) -> Archive {
    let mut b = ZimBuilder::new_scheme();
    b.codec = codec;
    b.cluster_limit = 4 << 20;
    for i in 0..BLOBS {
        b = b.item(
            b'C',
            &format!("blob{i}"),
            "",
            "application/octet-stream",
            blob(i as u64),
        );
    }
    Archive::from_source_with(
        Box::new(MemorySource::new(b.build())),
        OpenConfig::default(),
    )
    .unwrap()
}

/// Read blob `i` of a cold archive: `(content length, allocations made)`.
fn cold_read(codec: Codec, i: usize) -> (usize, Stats) {
    let archive = archive(codec);
    let entry = archive
        .entry_by_path(b'C', &format!("blob{i}"))
        .unwrap()
        .expect("entry exists");
    let (len, stats) = measure(|| archive.item_data(&entry).unwrap().len());
    (len, stats)
}

fn check(codec: Codec) {
    let payload = BLOBS * BLOB_BYTES + 4 * (BLOBS + 1);

    // a blob late in the cluster decodes the whole cluster and caches it
    let (len, late) = cold_read(codec, BLOBS - 1);
    assert_eq!(len, BLOB_BYTES);
    eprintln!("{codec:?} late: {late:?}");
    assert!(
        late.bytes < payload as u64 + (64 << 10),
        "{codec:?}: decoding a {payload}-byte cluster allocated {} bytes in {} calls",
        late.bytes,
        late.allocs
    );
    assert!(late.allocs <= 16, "{codec:?}: {late:?}");
    assert!(
        late.max_single <= payload + (64 << 10),
        "{codec:?}: one allocation of {} bytes for a {payload}-byte cluster",
        late.max_single
    );

    // a blob early in the cluster stops the decoder after the blob: the blob itself,
    // and nothing near the size of the cluster
    let (len, early) = cold_read(codec, 0);
    assert_eq!(len, BLOB_BYTES);
    eprintln!("{codec:?} early: {early:?}");
    assert!(
        early.bytes < (BLOB_BYTES as u64) * 5 / 4 + (512 << 10),
        "{codec:?}: streaming one {BLOB_BYTES}-byte blob allocated {} bytes in {} calls",
        early.bytes,
        early.allocs
    );
}

/// The second read of a cluster that was only streamed decodes and caches all of it.
fn check_second_read(codec: Codec) {
    let payload = BLOBS * BLOB_BYTES + 4 * (BLOBS + 1);
    let archive = archive(codec);
    let get = |i: usize| {
        archive
            .entry_by_path(b'C', &format!("blob{i}"))
            .unwrap()
            .expect("entry exists")
    };
    let (first, second) = (get(0), get(1));
    assert_eq!(archive.item_data(&first).unwrap().len(), BLOB_BYTES);
    let (len, stats) = measure(|| archive.item_data(&second).unwrap().len());
    assert_eq!(len, BLOB_BYTES);
    eprintln!("{codec:?} second: {stats:?}");
    assert!(
        stats.bytes < payload as u64 + (64 << 10),
        "{codec:?}: caching a {payload}-byte cluster allocated {} bytes in {} calls",
        stats.bytes,
        stats.allocs
    );
    assert!(stats.max_single <= payload + (64 << 10), "{codec:?}");
}

#[cfg(feature = "zstd-c")]
#[test]
fn a_cold_zstd_cluster_allocates_its_payload_once() {
    check(Codec::Zstd);
    check_second_read(Codec::Zstd);
}

#[cfg(feature = "xz-c")]
#[test]
fn a_cold_xz_cluster_allocates_its_payload_once() {
    check(Codec::Xz);
    check_second_read(Codec::Xz);
}
