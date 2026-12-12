// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Regis Boudinot

//! Deterministic work counters for tests and profiling.
//!
//! Wall-clock time varies from machine to machine, but the amount of work a query
//! causes does not: the same query on the same database always descends the same B-trees,
//! reads the same blocks and walks the same posting-list chunks. Tests assert on these
//! counts (see `tests/suggest_work.rs`), so a change that makes a query touch more of
//! the database fails everywhere, not just on a slow machine.
//!
//! Counters are per thread, so tests running in parallel never see each other's work.
//! Each counter is one thread-local increment.

use std::cell::Cell;

/// What a stretch of reading cost. All fields count events on the current thread.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Work {
    /// Root-to-leaf descents ([`crate::table::Cursor::find_entry`] calls).
    pub descents: u64,
    /// `Cursor::seek` calls, whether or not they needed a descent.
    pub seeks: u64,
    /// `seek` calls answered inside the leaf block the cursor was already on.
    pub seeks_in_leaf: u64,
    /// Key comparisons made while searching blocks.
    pub compares: u64,
    /// B-tree blocks read and validated.
    pub blocks: u64,
    /// Items stepped over with `next`.
    pub steps: u64,
    /// Posting-list chunk headers decoded.
    pub chunks: u64,
    /// Position lists fetched.
    pub position_lists: u64,
}

impl Work {
    /// What happened between `earlier` and `self`.
    #[must_use]
    pub fn since(self, earlier: Work) -> Work {
        Work {
            descents: self.descents.wrapping_sub(earlier.descents),
            seeks: self.seeks.wrapping_sub(earlier.seeks),
            seeks_in_leaf: self.seeks_in_leaf.wrapping_sub(earlier.seeks_in_leaf),
            compares: self.compares.wrapping_sub(earlier.compares),
            blocks: self.blocks.wrapping_sub(earlier.blocks),
            steps: self.steps.wrapping_sub(earlier.steps),
            chunks: self.chunks.wrapping_sub(earlier.chunks),
            position_lists: self.position_lists.wrapping_sub(earlier.position_lists),
        }
    }
}

macro_rules! counters {
    ($($name:ident),* $(,)?) => {
        thread_local! {
            $(static $name: Cell<u64> = const { Cell::new(0) };)*
        }
    };
}

counters!(
    DESCENTS,
    SEEKS,
    SEEKS_IN_LEAF,
    COMPARES,
    BLOCKS,
    STEPS,
    CHUNKS,
    POSITION_LISTS
);

#[inline]
fn bump(counter: &'static std::thread::LocalKey<Cell<u64>>) {
    counter.with(|c| c.set(c.get().wrapping_add(1)));
}

#[inline]
pub(crate) fn descent() {
    bump(&DESCENTS);
}
#[inline]
pub(crate) fn seek() {
    bump(&SEEKS);
}
#[inline]
pub(crate) fn seek_in_leaf() {
    bump(&SEEKS_IN_LEAF);
}
#[inline]
pub(crate) fn compare() {
    bump(&COMPARES);
}
#[inline]
pub(crate) fn block() {
    bump(&BLOCKS);
}
#[inline]
pub(crate) fn step() {
    bump(&STEPS);
}
#[inline]
pub(crate) fn chunk() {
    bump(&CHUNKS);
}
#[inline]
pub(crate) fn position_list() {
    bump(&POSITION_LISTS);
}

/// The counters of the current thread, since the thread started.
#[must_use]
pub fn now() -> Work {
    Work {
        descents: DESCENTS.with(Cell::get),
        seeks: SEEKS.with(Cell::get),
        seeks_in_leaf: SEEKS_IN_LEAF.with(Cell::get),
        compares: COMPARES.with(Cell::get),
        blocks: BLOCKS.with(Cell::get),
        steps: STEPS.with(Cell::get),
        chunks: CHUNKS.with(Cell::get),
        position_lists: POSITION_LISTS.with(Cell::get),
    }
}

/// Run `f` and report the work the current thread did inside it.
pub fn measure<R>(f: impl FnOnce() -> R) -> (R, Work) {
    let before = now();
    let out = f();
    (out, now().since(before))
}
