// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Regis Boudinot

//! Locating the openZIM testing-suite fixtures (`scripts/fetch-fixtures.sh`).
//!
//! The fixtures are downloaded, not committed, so a fresh checkout has none. Locally a
//! test that needs them is skipped with a message; that is convenient but dangerous in CI,
//! where a failed download would turn every such test into a silent pass. Setting
//! `ZIMZ_REQUIRE_FIXTURES` (to anything but empty or `0`) turns the skip into a failure.

use std::path::{Path, PathBuf};

/// Environment variable that makes missing fixtures a test failure.
pub const REQUIRE_ENV: &str = "ZIMZ_REQUIRE_FIXTURES";

/// Whether missing fixtures must fail tests instead of skipping them.
pub fn required() -> bool {
    crate::flag(REQUIRE_ENV)
}

/// `fixtures/zim-testing-suite/data` of the workspace.
pub fn data_dir_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/zim-testing-suite/data")
}

/// What to do about something a test needs that is absent: panic when fixtures are
/// required, otherwise print `skipping: ...` and let the caller return early.
///
/// # Panics
/// When [`required`] is true.
pub fn missing(what: &str) {
    assert!(
        !required(),
        "{what} is missing and {REQUIRE_ENV} is set (run scripts/fetch-fixtures.sh)"
    );
    eprintln!("skipping: {what} is missing (run scripts/fetch-fixtures.sh)");
}

/// The fixture data directory, or `None` (after [`missing`]) when it was not fetched.
pub fn data_dir() -> Option<PathBuf> {
    let dir = data_dir_path();
    if dir.is_dir() {
        Some(dir)
    } else {
        missing(&format!("fixtures at {}", dir.display()));
        None
    }
}

/// One fixture file relative to the data directory (e.g. `nons/small.zim`), or `None`
/// (after [`missing`]).
pub fn file(relative: &str) -> Option<PathBuf> {
    let path = data_dir_path().join(relative);
    if path.is_file() {
        Some(path)
    } else {
        missing(&format!("fixture {}", path.display()));
        None
    }
}

/// Optional real-world ZIM directory set via `ZIMZ_TEST_ZIM_DIR` (local soak tests;
/// always optional even under [`REQUIRE_ENV`]).
pub fn local_library() -> Option<PathBuf> {
    let Some(raw) = std::env::var_os("ZIMZ_TEST_ZIM_DIR") else {
        eprintln!("skipping: ZIMZ_TEST_ZIM_DIR not set");
        return None;
    };
    let dir = PathBuf::from(raw);
    if dir.is_dir() {
        Some(dir)
    } else {
        eprintln!(
            "skipping: ZIMZ_TEST_ZIM_DIR={} is not a directory",
            dir.display()
        );
        None
    }
}
