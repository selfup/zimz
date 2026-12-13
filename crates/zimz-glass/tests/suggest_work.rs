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
use zimz_glass::work::{self, Work};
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
    zimz_testkit::fixtures::data_dir()
}

fn snapshot_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/snapshots/suggest_climate.json")
}

struct Measured {
    flavour: &'static str,
    query: &'static str,
    offset: usize,
    limit: usize,
    total: u32,
    work: Work,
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
            let (r, used) =
                work::measure(|| suggest(&db, &analyzer, query, offset, limit).unwrap());
            work.push(Measured {
                flavour,
                query,
                offset,
                limit,
                total: r.total,
                work: used,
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
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    zimz_testkit::snapshot::assert_matches(&path, &rendered, "suggestions");
}

/// Descents a query may cost:
/// - a fixed part: opening up to `MAX_PARTIAL_EXPANSION` posting lists for the last
///   word, plus the stems, document lengths and metadata;
/// - for every word and for the anchor term, which each read a position list per
///   candidate, one descent per eight matches. Candidates are visited in docid order and
///   position keys sort by term then docid, so lookups for one term land in the same leaf
///   blocks and must not each descend from the root;
/// - the ranking reads each hit's title and redirect target through value readers that
///   walk a value chunk once and only look up the next chunk when a document is past its
///   end, so a window of hits costs a fraction of a descent per hit, plus one descent for
///   the document data of each hit that is returned.
fn budget(query: &str, total: u32, offset: usize, limit: usize) -> u64 {
    let words = query.split_whitespace().count().max(1) as u64;
    128 + (words + 1) * u64::from(total) / 8 + (offset + limit) as u64 / 2 + 2 * limit as u64
}

fn work_json(w: Work) -> Value {
    json!({
        "descents": w.descents,
        "seeks": w.seeks,
        "seeks_in_leaf": w.seeks_in_leaf,
        "compares": w.compares,
        "blocks": w.blocks,
        "steps": w.steps,
        "chunks": w.chunks,
        "position_lists": w.position_lists,
    })
}

fn work_from_json(v: &Value) -> Work {
    let n = |k: &str| {
        v[k].as_u64()
            .unwrap_or_else(|| panic!("baseline lacks {k}"))
    };
    Work {
        descents: n("descents"),
        seeks: n("seeks"),
        seeks_in_leaf: n("seeks_in_leaf"),
        compares: n("compares"),
        blocks: n("blocks"),
        steps: n("steps"),
        chunks: n("chunks"),
        position_lists: n("position_lists"),
    }
}

fn fields(w: Work) -> [(&'static str, u64); 8] {
    [
        ("descents", w.descents),
        ("seeks", w.seeks),
        ("seeks_in_leaf", w.seeks_in_leaf),
        ("compares", w.compares),
        ("blocks", w.blocks),
        ("steps", w.steps),
        ("chunks", w.chunks),
        ("position_lists", w.position_lists),
    ]
}

/// Checks the descent budget and prints the table when run with `-- --nocapture`.
#[test]
fn work_grows_slowly_with_the_number_of_matches() {
    let Some(dir) = fixtures_dir() else { return };
    let (_, work) = run_all(&dir);
    let mut out = String::new();
    let mut over = Vec::new();
    for m in &work {
        writeln!(
            out,
            "{:<18} {:<18} matches {:>5}  descents {:>6}  blocks {:>7}  chunks {:>5}  positions {:>5}",
            m.flavour,
            format!("{:?}", m.query),
            m.total,
            m.work.descents,
            m.work.blocks,
            m.work.chunks,
            m.work.position_lists,
        )
        .unwrap();
        let allowed = budget(m.query, m.total, m.offset, m.limit);
        if m.work.descents > allowed {
            over.push(format!(
                "{} {:?} (offset {}, limit {}): {} matches took {} descents, budget {allowed}",
                m.flavour, m.query, m.offset, m.limit, m.total, m.work.descents
            ));
        }
    }
    eprintln!("{out}");
    assert!(over.is_empty(), "over budget:\n{}", over.join("\n"));
}

/// A ratchet on every work counter: a query may do less work than the recorded baseline
/// but never more. When it does less, the test says so; run with `ZIMZ_UPDATE_SNAPSHOTS=1`
/// to lock the improvement in. The counters are deterministic, so unlike a timing
/// threshold this has no noise margin: any increase is a real change in what is read.
#[test]
fn work_does_not_exceed_the_baseline() {
    let Some(dir) = fixtures_dir() else { return };
    let (_, measured) = run_all(&dir);
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/snapshots/suggest_work.json");

    let mut doc = serde_json::Map::new();
    for m in &measured {
        let key = format!("{} {:?} {}+{}", m.flavour, m.query, m.offset, m.limit);
        doc.insert(key, work_json(m.work));
    }
    if zimz_testkit::snapshot::write_requested(&path) {
        let rendered = serde_json::to_string_pretty(&Value::Object(doc.clone())).unwrap();
        std::fs::write(&path, format!("{rendered}\n")).unwrap();
    }
    let baseline: Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap_or_else(|e| {
            panic!(
                "baseline {} is missing ({e}); regenerate it with ZIMZ_UPDATE_SNAPSHOTS=1",
                path.display()
            )
        }))
        .unwrap();

    let (mut worse, mut better) = (Vec::new(), Vec::new());
    for (key, now) in &doc {
        let Some(base) = baseline.get(key) else {
            worse.push(format!("{key}: not in the baseline"));
            continue;
        };
        let (now, base) = (work_from_json(now), work_from_json(base));
        for ((name, n), (_, b)) in fields(now).into_iter().zip(fields(base)) {
            match n.cmp(&b) {
                std::cmp::Ordering::Greater => worse.push(format!("{key}: {name} {b} -> {n}")),
                std::cmp::Ordering::Less => better.push(format!("{key}: {name} {b} -> {n}")),
                std::cmp::Ordering::Equal => {}
            }
        }
    }
    for key in baseline.as_object().into_iter().flat_map(|o| o.keys()) {
        if !doc.contains_key(key) {
            worse.push(format!("{key}: in the baseline but no longer measured"));
        }
    }
    if !better.is_empty() {
        eprintln!(
            "{} counters improved; rerun with ZIMZ_UPDATE_SNAPSHOTS=1 to lock them in:\n{}",
            better.len(),
            better.join("\n")
        );
    }
    assert!(
        worse.is_empty(),
        "queries do more work than the baseline (or ZIMZ_UPDATE_SNAPSHOTS=1 to accept):\n{}",
        worse.join("\n")
    );
}
