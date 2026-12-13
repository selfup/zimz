// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Regis Boudinot

//! Criterion benchmarks for extraction and snippets, over the Wikipedia fixture.
//!
//! Run: `cargo bench -p zimz-extract --bench extract` (needs `scripts/fetch-fixtures.sh`;
//! without the fixture the benchmarks are skipped).

use std::hint::black_box;

use criterion::{Criterion, criterion_group, criterion_main};
use zimz_core::Archive;
use zimz_extract::{Adapter, best_snippet, extract};

fn bench_extract(c: &mut Criterion) {
    let Some(path) =
        zimz_testkit::fixtures::file("nons/wikipedia_en_climate_change_mini_2024-06.zim")
    else {
        return;
    };
    let archive = Archive::open(&path).unwrap();
    let mut group = c.benchmark_group("extract");
    for (label, article) in [("long", "Climate_change"), ("medium", "Carbon_dioxide")] {
        let Some(entry) = archive.entry_by_path(b'C', article).unwrap() else {
            continue;
        };
        group.bench_function(label, |b| {
            b.iter(|| {
                let doc = extract(
                    &archive,
                    &entry,
                    Adapter::MwOffliner,
                    Some("zim://wikipedia/"),
                )
                .unwrap();
                black_box(doc.markdown.len() + doc.text.len() + doc.links.len())
            });
        });
    }
    group.finish();

    // snippets over a long text: the window search is linear in the words, or it is not
    let Some(entry) = archive.entry_by_path(b'C', "Climate_change").unwrap() else {
        return;
    };
    let doc = extract(&archive, &entry, Adapter::MwOffliner, None).unwrap();
    let text = doc.text.repeat(8);
    let terms = ["climate", "change", "carbon", "emissions"];
    let term = |w: &str| terms.iter().position(|t| t.eq_ignore_ascii_case(w));
    let mut group = c.benchmark_group("snippet");
    group.bench_function("300_chars_in_long_text", |b| {
        b.iter(|| {
            black_box(
                best_snippet(&text, term, 300, Some(("**", "**")))
                    .text
                    .len(),
            )
        });
    });
    group.finish();
}

criterion_group!(benches, bench_extract);
criterion_main!(benches);
