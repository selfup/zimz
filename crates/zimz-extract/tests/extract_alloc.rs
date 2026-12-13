// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Regis Boudinot

//! Isolated integration test with a tracking `#[global_allocator]`: how many allocations
//! extracting one article costs. The count is deterministic, so a change that makes the
//! renderer allocate per element, per link or per selector again fails here.

use zimz_core::Archive;
use zimz_extract::{Adapter, extract};
use zimz_testkit::alloc::{CountingAlloc, measure};

#[global_allocator]
static ALLOCATOR: CountingAlloc = CountingAlloc;

#[test]
fn extraction_allocates_little_per_article() {
    let Some(path) =
        zimz_testkit::fixtures::file("nons/wikipedia_en_climate_change_mini_2024-06.zim")
    else {
        return;
    };
    let archive = Archive::open(&path).unwrap();
    let entry = archive
        .entry_by_path(b'C', "Carbon_dioxide")
        .unwrap()
        .expect("article");
    // the first extraction pays for the selector cache and the archive's cluster; measure
    // the second, which is every extraction after the start
    let _ = extract(&archive, &entry, Adapter::MwOffliner, Some("zim://x/")).unwrap();
    let (doc, stats) =
        measure(|| extract(&archive, &entry, Adapter::MwOffliner, Some("zim://x/")).unwrap());
    eprintln!(
        "{} links, {} chars of Markdown: {stats:?}",
        doc.links.len(),
        doc.markdown.len()
    );
    assert!(doc.links.len() > 20);
    assert!(
        stats.allocs <= BUDGET,
        "extraction made {} allocations ({} bytes), budget {BUDGET}",
        stats.allocs,
        stats.bytes
    );
}

/// 3 900 now (5 800 before the renderer stopped copying strings it only needed to read
/// and recording links and headings in the plain-text pass), with a margin for
/// dependency updates; most of what remains is the HTML parser's.
const BUDGET: u64 = 4_300;
