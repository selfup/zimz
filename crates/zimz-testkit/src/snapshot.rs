// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Regis Boudinot

//! Golden-file checks. A missing golden file is only created on a developer machine:
//! under `CI` (or `ZIMZ_REQUIRE_FIXTURES`) it is a failure, so deleting a snapshot cannot
//! turn its test into a pass that checks nothing.

use std::path::Path;

/// Set to regenerate goldens deliberately.
pub const UPDATE_ENV: &str = "ZIMZ_UPDATE_SNAPSHOTS";

/// Whether a missing snapshot may be created (not in CI).
pub fn may_create() -> bool {
    !crate::flag("CI") && !crate::fixtures::required()
}

/// Whether the golden at `path` should be (re)written now: on request, or when it is
/// missing and may be created.
pub fn write_requested(path: &Path) -> bool {
    std::env::var_os(UPDATE_ENV).is_some() || (!path.exists() && may_create())
}

/// Compare `rendered` with the golden file at `path` (trailing whitespace ignored).
///
/// With [`UPDATE_ENV`] set the file is rewritten; when it does not exist it is created
/// where [`may_create`] allows.
///
/// # Panics
/// When the golden differs, or is missing and may not be created.
pub fn assert_matches(path: &Path, rendered: &str, what: &str) {
    if write_requested(path) {
        std::fs::write(path, format!("{}\n", rendered.trim_end())).expect("write snapshot");
    }
    let expected = std::fs::read_to_string(path).unwrap_or_else(|e| {
        panic!(
            "snapshot {} is missing ({e}); regenerate it with {UPDATE_ENV}=1 and commit it",
            path.display()
        )
    });
    assert_eq!(
        expected.trim_end(),
        rendered.trim_end(),
        "{what} changed; rerun with {UPDATE_ENV}=1 to accept"
    );
}
