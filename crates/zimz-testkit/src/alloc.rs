// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Regis Boudinot

//! A counting global allocator for allocation budgets.
//!
//! Install it once per integration-test binary, then wrap the code under test in
//! [`measure`]:
//!
//! ```ignore
//! #[global_allocator]
//! static ALLOC: zimz_testkit::alloc::CountingAlloc = zimz_testkit::alloc::CountingAlloc;
//!
//! let (result, stats) = zimz_testkit::alloc::measure(|| work());
//! assert!(stats.allocs <= 1_000, "{stats:?}");
//! ```
//!
//! Counting is per thread: only allocations made by the thread that called [`measure`]
//! are recorded, so tests running in parallel do not disturb each other. Work handed to
//! other threads (rayon, spawned threads) is not counted. A `realloc` counts as one
//! allocation of the new size.

// Layout sizes never exceed `isize::MAX`, so the `usize` -> `i64` casts cannot wrap.
#![allow(clippy::cast_possible_wrap)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

/// What happened between the start and the end of a [`measure`] call.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Stats {
    /// Allocation calls (`alloc`, `alloc_zeroed` and `realloc`).
    pub allocs: u64,
    /// Deallocation calls.
    pub frees: u64,
    /// Total bytes requested by allocation calls.
    pub bytes: u64,
    /// High-water mark of bytes allocated minus bytes freed during the window (memory
    /// that was live before the window and freed inside it lowers the balance).
    pub peak_live: u64,
    /// Largest single allocation (or reallocation target) requested.
    pub max_single: usize,
}

#[derive(Clone, Copy)]
struct State {
    active: bool,
    stats: Stats,
    live: i64,
}

const IDLE: State = State {
    active: false,
    stats: Stats {
        allocs: 0,
        frees: 0,
        bytes: 0,
        peak_live: 0,
        max_single: 0,
    },
    live: 0,
};

thread_local! {
    static STATE: Cell<State> = const { Cell::new(IDLE) };
}

fn update(f: impl FnOnce(&mut State)) {
    // `try_with`: allocations can happen while the thread is being torn down.
    let _ = STATE.try_with(|cell| {
        let mut s = cell.get();
        if s.active {
            f(&mut s);
            cell.set(s);
        }
    });
}

fn record_alloc(size: usize, replaced: usize) {
    update(|s| {
        s.stats.allocs += 1;
        s.stats.bytes += size as u64;
        s.stats.max_single = s.stats.max_single.max(size);
        s.live += size as i64 - replaced as i64;
        s.stats.peak_live = s.stats.peak_live.max(u64::try_from(s.live).unwrap_or(0));
    });
}

/// The allocator to register with `#[global_allocator]`. It forwards to the system
/// allocator and counts while a [`measure`] call is running on the calling thread.
#[derive(Debug, Clone, Copy, Default)]
pub struct CountingAlloc;

// SAFETY: every call is forwarded unchanged to the system allocator; the bookkeeping
// only touches thread-local `Cell`s that never allocate.
unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        record_alloc(layout.size(), 0);
        // SAFETY: same contract as the caller's.
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        record_alloc(layout.size(), 0);
        // SAFETY: same contract as the caller's.
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        update(|s| {
            s.stats.frees += 1;
            s.live -= layout.size() as i64;
        });
        // SAFETY: same contract as the caller's.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        record_alloc(new_size, layout.size());
        // SAFETY: same contract as the caller's.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

struct Window;

impl Drop for Window {
    fn drop(&mut self) {
        let _ = STATE.try_with(|cell| {
            let mut s = cell.get();
            s.active = false;
            cell.set(s);
        });
    }
}

/// Run `f` and report the allocations the current thread made meanwhile. The result is
/// returned alive: dropping it afterwards is not counted.
///
/// Requires [`CountingAlloc`] to be the global allocator of the test binary; without it
/// every count is zero.
///
/// # Panics
/// When called while another `measure` is running on the same thread.
pub fn measure<R>(f: impl FnOnce() -> R) -> (R, Stats) {
    STATE.with(|cell| {
        assert!(!cell.get().active, "measure() does not nest");
        cell.set(State {
            active: true,
            ..IDLE
        });
    });
    let guard = Window;
    let result = f();
    drop(guard);
    let stats = STATE.with(|cell| {
        let s = cell.get().stats;
        cell.set(IDLE);
        s
    });
    (result, stats)
}
