// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Regis Boudinot

use zimz_testkit::alloc::{CountingAlloc, measure};

#[global_allocator]
static ALLOC: CountingAlloc = CountingAlloc;

#[test]
fn counts_allocations_bytes_and_peak() {
    let ((), stats) = measure(|| {
        let a = vec![0u8; 1000];
        let b = vec![0u8; 3000];
        drop(a);
        let c = vec![0u8; 500];
        std::hint::black_box((&b, &c));
    });
    assert_eq!(stats.allocs, 3, "{stats:?}");
    assert_eq!(stats.frees, 3, "{stats:?}");
    assert_eq!(stats.bytes, 4500, "{stats:?}");
    assert_eq!(stats.max_single, 3000, "{stats:?}");
    assert_eq!(stats.peak_live, 4000, "{stats:?}");
}

#[test]
fn nothing_is_counted_outside_a_window_or_on_other_threads() {
    let before = vec![0u8; 100];
    let ((), stats) = measure(|| {
        std::thread::spawn(|| std::hint::black_box(vec![0u8; 10_000]).len())
            .join()
            .unwrap();
    });
    assert!(stats.max_single < 10_000, "{stats:?}");
    drop(before);
    let ((), idle) = measure(|| ());
    assert_eq!(idle.allocs, 0);
}

#[test]
fn realloc_counts_once_at_the_new_size() {
    let ((), stats) = measure(|| {
        let mut v: Vec<u8> = Vec::with_capacity(16);
        v.extend_from_slice(&[1; 16]);
        v.reserve_exact(4096);
        std::hint::black_box(&v);
    });
    assert_eq!(stats.allocs, 2, "{stats:?}");
    assert_eq!(stats.max_single, 16 + 4096, "{stats:?}");
}
