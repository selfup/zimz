// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Regis Boudinot

//! Suggestions on the title indexes of the openZIM fixtures: a golden snapshot of the
//! results (so a faster implementation must return exactly the same hits, in the same
//! order, with bit-identical weights) and a bound on the work done per query, counted in
//! B-tree descents rather than time so it holds on any machine.
//!
//! The snapshot records this implementation's output; `scripts/suggest_parity.py`
//! separately checks the ranking against python-libzim. Regenerate the snapshot with
//! `ZIMZ_UPDATE_SNAPSHOTS=1 cargo test -p zimz-glass --test suggest_work`.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use zimz_glass::suggest::suggest;
use zimz_glass::table::descents;
use zimz_glass::{Analyzer, GlassDb};

const FLAVOURS: [&str; 3] = ["withns", "nons", "noTitleListingV0"];
const FIXTURE: &str = "wikipedia_en_climate_change_mini_2024-06.zim";

/// (query, offset, limit)
const QUERIES: &[(&str, usize, usize)] = &[
    ("a", 0, 10),
    ("c", 0, 10),
    ("ca", 0, 10),
    ("carbon", 0, 10),
    ("carbon", 5, 5),
    ("climate", 0, 10),
    ("climate ch", 0, 10),
    ("climate change", 0, 10),
    ("climate change in", 0, 10),
    ("climate change in ", 0, 10),
    ("sea l", 0, 10),
    ("glacier", 0, 10),
    ("ice", 0, 10),
    ("green", 0, 10),
    ("temperature", 0, 20),
    ("el ni", 0, 10),
    ("paris", 0, 10),
    ("coral", 0, 10),
    ("effects of", 0, 10),
    ("list of", 0, 10),
    ("global w", 0, 10),
    ("solar", 0, 10),
    ("Climate", 0, 10),
    ("CLIMATE CH", 0, 10),
    ("climàte", 0, 10),
    ("the", 0, 10),
    ("of", 0, 10),
    ("xyzzy", 0, 10),
    ("climate xyzzy", 0, 10),
    ("", 0, 10),
    ("   ", 0, 10),
    ("climate", 1000, 10),
];

fn fixtures_dir() -> Option<PathBuf> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/zim-testing-suite/data");
    if dir.is_dir() {
        Some(dir)
    } else {
        eprintln!("skipping: fixtures not found (run scripts/fetch-fixtures.sh)");
        None
    }
}

fn snapshot_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/snapshots/suggest_climate.json")
}

struct Measured {
    flavour: &'static str,
    query: &'static str,
    total: u32,
    descents: u64,
}

/// Run every query on every flavour; returns the snapshot document and the work done.
fn run_all(dir: &Path) -> (Value, Vec<Measured>) {
    let mut doc = serde_json::Map::new();
    let mut work = Vec::new();
    for flavour in FLAVOURS {
        let archive = zimz_core::Archive::open(dir.join(flavour).join(FIXTURE)).unwrap();
        let da = archive.title_xapian_index().unwrap().expect("title index");
        let bytes = archive.source().slice(da.offset, da.len as usize).unwrap();
        let db = GlassDb::open(&bytes).unwrap();
        let language = db
            .metadata_string("language")
            .unwrap()
            .or_else(|| archive.metadata_string("Language").unwrap());
        let analyzer = Analyzer::new(language.as_deref());

        let mut cases = Vec::new();
        for &(query, offset, limit) in QUERIES {
            let before = descents();
            let r = suggest(&db, &analyzer, query, offset, limit).unwrap();
            let used = descents() - before;
            work.push(Measured {
                flavour,
                query,
                total: r.total,
                descents: used,
            });
            let hits: Vec<Value> = r
                .hits
                .iter()
                .map(|h| {
                    json!({
                        "docid": h.docid,
                        "weight": format!("{:016x}", h.weight.to_bits()),
                        "title": h.title,
                        "path": h.path,
                        "target": h.target_path,
                    })
                })
                .collect();
            cases.push(json!({
                "query": query,
                "offset": offset,
                "limit": limit,
                "total": r.total,
                "hits": hits,
            }));
        }
        doc.insert(flavour.to_string(), Value::Array(cases));
    }
    (Value::Object(doc), work)
}

#[test]
fn suggestions_are_unchanged() {
    let Some(dir) = fixtures_dir() else { return };
    let (doc, _) = run_all(&dir);
    let rendered = serde_json::to_string_pretty(&doc).unwrap();
    let path = snapshot_path();
    if std::env::var_os("ZIMZ_UPDATE_SNAPSHOTS").is_some() || !path.exists() {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, format!("{rendered}\n")).unwrap();
    }
    let expected = std::fs::read_to_string(&path).unwrap();
    assert!(
        expected.trim_end() == rendered,
        "suggestions changed; if intended, rerun with ZIMZ_UPDATE_SNAPSHOTS=1 to accept"
    );
}

/// Descents a query may cost:
/// - a fixed part: opening up to `MAX_PARTIAL_EXPANSION` posting lists for the last
///   word, plus the stems, document lengths and metadata;
/// - for every word and for the anchor term, which each read a position list per
///   candidate, one descent per eight matches. Candidates are visited in docid order and
///   position keys sort by term then docid, so lookups for one term land in the same leaf
///   blocks and must not each descend from the root;
/// - three per returned hit (title, redirect target, document data).
fn budget(query: &str, total: u32, offset: usize, limit: usize) -> u64 {
    let words = query.split_whitespace().count().max(1) as u64;
    128 + (words + 1) * u64::from(total) / 8 + 3 * (offset + limit) as u64
}

#[test]
fn work_grows_slowly_with_the_number_of_matches() {
    let Some(dir) = fixtures_dir() else { return };
    let (_, work) = run_all(&dir);
    let mut over = Vec::new();
    for (m, &(_, offset, limit)) in work.iter().zip(QUERIES.iter().cycle()) {
        let allowed = budget(m.query, m.total, offset, limit);
        if m.descents > allowed {
            over.push(format!(
                "{} {:?} (offset {offset}, limit {limit}): {} matches took {} descents, budget {allowed}",
                m.flavour, m.query, m.total, m.descents
            ));
        }
    }
    assert!(over.is_empty(), "over budget:\n{}", over.join("\n"));
}

/// Prints the table the bound above is checked against (`-- --nocapture`).
#[test]
fn report_work_per_query() {
    let Some(dir) = fixtures_dir() else { return };
    let (_, work) = run_all(&dir);
    let mut out = String::new();
    for m in &work {
        writeln!(
            out,
            "{:<18} {:<18} matches {:>5}  descents {:>6}",
            m.flavour,
            format!("{:?}", m.query),
            m.total,
            m.descents
        )
        .unwrap();
    }
    eprintln!("{out}");
}
