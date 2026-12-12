// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Regis Boudinot

//! Isolated integration test with a tracking `#[global_allocator]`, so unit tests in
//! `zimz-core` do not pay allocator-wrapper overhead or get locked out of defining their
//! own allocator.
//!
//! Verifies that a tiny compressed cluster claiming a huge offset table does not reserve
//! that table up front in either `Archive::item_data` or `Archive::item_size`.

#![cfg(any(feature = "zstd-c", feature = "zstd-pure"))]

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use zimz_core::header::{HEADER_SIZE, MAGIC};
use zimz_core::source::MemorySource;
use zimz_core::{Archive, Error, OpenConfig};

struct Tracking;

thread_local! {
    static LARGEST: Cell<usize> = const { Cell::new(0) };
}

// SAFETY: forwards every call to the system allocator unchanged.
unsafe impl GlobalAlloc for Tracking {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let _ = LARGEST.try_with(|l| l.set(l.get().max(layout.size())));
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let _ = LARGEST.try_with(|l| l.set(l.get().max(layout.size())));
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let _ = LARGEST.try_with(|l| l.set(l.get().max(new_size)));
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static ALLOCATOR: Tracking = Tracking;

/// Build a minimal valid ZIM with `entry_count` directory pointers (all pointing to one
/// content entry at cluster 0, blob 0) whose cluster 0 is `cluster_bytes`.
fn archive_with_cluster(entry_count: u32, cluster_bytes: &[u8]) -> Vec<u8> {
    let mime_list_pos = HEADER_SIZE as u64;
    let mimes = b"text/plain\0\0";

    let dirent_pos = mime_list_pos + mimes.len() as u64;
    // Content dirent: mime(u16)=0, param_len(u8)=0, ns(u8)='C', rev(u32)=0,
    // cluster(u32)=0, blob(u32)=0, path="a\0", title="\0"
    let mut dirent = Vec::new();
    dirent.extend_from_slice(&0u16.to_le_bytes());
    dirent.push(0);
    dirent.push(b'C');
    dirent.extend_from_slice(&0u32.to_le_bytes());
    dirent.extend_from_slice(&0u32.to_le_bytes());
    dirent.extend_from_slice(&0u32.to_le_bytes());
    dirent.extend_from_slice(b"a\0\0");

    let path_ptr_pos = dirent_pos + dirent.len() as u64;
    let cluster_ptr_pos = path_ptr_pos + 8 * u64::from(entry_count);
    let cluster_pos = cluster_ptr_pos + 8;
    let checksum_pos = cluster_pos + cluster_bytes.len() as u64;

    let mut out = Vec::with_capacity(checksum_pos as usize + 16);
    out.extend_from_slice(&MAGIC.to_le_bytes());
    out.extend_from_slice(&6u16.to_le_bytes()); // major
    out.extend_from_slice(&1u16.to_le_bytes()); // minor
    out.extend_from_slice(&[0u8; 16]); // uuid
    out.extend_from_slice(&entry_count.to_le_bytes());
    out.extend_from_slice(&1u32.to_le_bytes()); // cluster_count
    out.extend_from_slice(&path_ptr_pos.to_le_bytes());
    out.extend_from_slice(&u64::MAX.to_le_bytes()); // title_ptr_pos (absent)
    out.extend_from_slice(&cluster_ptr_pos.to_le_bytes());
    out.extend_from_slice(&mime_list_pos.to_le_bytes());
    out.extend_from_slice(&u32::MAX.to_le_bytes()); // main_page
    out.extend_from_slice(&u32::MAX.to_le_bytes()); // layout_page
    out.extend_from_slice(&checksum_pos.to_le_bytes());
    assert_eq!(out.len(), HEADER_SIZE);

    out.extend_from_slice(mimes);
    out.extend_from_slice(&dirent);
    for _ in 0..entry_count {
        out.extend_from_slice(&dirent_pos.to_le_bytes());
    }
    out.extend_from_slice(&cluster_pos.to_le_bytes());
    out.extend_from_slice(cluster_bytes);
    out.extend_from_slice(&[0u8; 16]);
    out
}

#[test]
fn a_huge_claimed_table_does_not_allocate_before_the_data_arrives() {
    // Extended zstd cluster (info = 0x15) whose 24-byte decompressed payload starts with
    // u64::from(8_000_000) (1_000_000 entries × 8 bytes = 8 MiB claimed offset table).
    const BAD_EXT_ZSTD: &[u8] = &[
        21, 40, 181, 47, 253, 32, 24, 85, 0, 0, 32, 0, 18, 122, 0, 1, 0, 52, 32, 2,
    ];
    let zim = archive_with_cluster(1_000_000, BAD_EXT_ZSTD);
    let archive =
        Archive::from_source_with(Box::new(MemorySource::new(zim)), OpenConfig::default()).unwrap();
    let entry = archive.entry(0).unwrap();

    LARGEST.with(|l| l.set(0));
    let data_res = archive.item_data(&entry);
    let largest_data = LARGEST.with(Cell::get);
    assert!(
        matches!(data_res, Err(Error::Corrupt(_))),
        "expected Corrupt for short cluster, got {data_res:?}"
    );
    assert!(
        largest_data < 1 << 20,
        "item_data reserved {largest_data} bytes for a 20-byte cluster"
    );

    LARGEST.with(|l| l.set(0));
    let size_res = archive.item_size(&entry);
    let largest_size = LARGEST.with(Cell::get);
    assert!(
        matches!(size_res, Err(Error::Corrupt(_))),
        "expected Corrupt for short cluster, got {size_res:?}"
    );
    assert!(
        largest_size < 1 << 20,
        "item_size reserved {largest_size} bytes for a 20-byte cluster"
    );
}
