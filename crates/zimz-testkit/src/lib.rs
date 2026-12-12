// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Regis Boudinot

//! Test support shared by the workspace crates (a dev-dependency only).
//!
//! * [`fixtures`]: where the openZIM test fixtures live, and what a test does when they
//!   are missing: skip locally, fail when `ZIMZ_REQUIRE_FIXTURES` is set (CI sets it).
//! * [`snapshot`]: golden-file checks that never silently create the golden in CI.
//! * [`alloc`]: a counting `#[global_allocator]` for allocation budgets.

pub mod alloc;
pub mod fixtures;
pub mod snapshot;

/// Whether an environment variable is set to something other than empty or `0`.
pub(crate) fn flag(name: &str) -> bool {
    std::env::var_os(name).is_some_and(|v| !v.is_empty() && v != "0")
}
