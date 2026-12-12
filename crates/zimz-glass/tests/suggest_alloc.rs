// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Regis Boudinot

//! Allocation budgets for title suggestions. Allocation counts are deterministic, so
//! unlike timings they can be asserted on any machine; they track the cost of a query
//! closely (every allocation is a copy, a growth or a short-lived buffer).
//!
//! Run with `-- --nocapture` to see the table.

use zimz_glass::suggest::suggest;
use zimz_glass::{Analyzer, GlassDb};
use zimz_testkit::alloc::{CountingAlloc, measure};

#[global_allocator]
static ALLOCATOR: CountingAlloc = CountingAlloc;

const FIXTURE: &str = "wikipedia_en_climate_change_mini_2024-06.zim";

/// A query and the most it may allocate: calls, total bytes and the high-water mark of
/// live bytes. About 20% above what the implementation needs today, so ordinary changes
/// pass and a lost optimisation (a per-candidate copy, a buffer that is no longer reused)
/// does not. Lower a ceiling when you make a query cheaper.
struct Budget {
    query: &'static str,
    allocs: u64,
    bytes: u64,
    peak: u64,
}

const fn budget(query: &'static str, allocs: u64, bytes: u64, peak: u64) -> Budget {
    Budget {
        query,
        allocs,
        bytes,
        peak,
    }
}

const BUDGETS: &[Budget] = &[
    budget("c", 60_000, 29_200_000, 320_000),
    budget("carbon", 6_800, 720_000, 45_000),
    budget("climate", 31_000, 2_450_000, 150_000),
    budget("climate change", 20_000, 1_120_000, 82_000),
    budget("climate change in", 18_600, 5_700_000, 90_000),
    budget("sea l", 3_100, 715_000, 64_000),
    budget("the", 12_500, 940_000, 70_000),
    budget("xyzzy", 32, 512, 512),
];

#[test]
fn suggestions_stay_within_their_allocation_budget() {
    let Some(dir) = zimz_testkit::fixtures::data_dir() else {
        return;
    };
    let archive = zimz_core::Archive::open(dir.join("withns").join(FIXTURE)).unwrap();
    let da = archive.title_xapian_index().unwrap().expect("title index");
    let bytes = archive.source().slice(da.offset, da.len as usize).unwrap();
    let db = GlassDb::open(&bytes).unwrap();
    let analyzer = Analyzer::new(db.metadata_string("language").unwrap().as_deref());

    let mut over = Vec::new();
    for b in BUDGETS {
        let (r, stats) = measure(|| suggest(&db, &analyzer, b.query, 0, 10).unwrap());
        eprintln!(
            "{:<20} matches {:>5}  allocs {:>6}  bytes {:>9}  peak {:>9}  largest {:>8}",
            b.query, r.total, stats.allocs, stats.bytes, stats.peak_live, stats.max_single
        );
        for (what, used, allowed) in [
            ("allocs", stats.allocs, b.allocs),
            ("bytes", stats.bytes, b.bytes),
            ("peak live bytes", stats.peak_live, b.peak),
        ] {
            if used > allowed {
                over.push(format!("{:?}: {what} {used} > budget {allowed}", b.query));
            }
        }
    }
    assert!(over.is_empty(), "over budget:\n{}", over.join("\n"));
}
