// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Regis Boudinot

//! The streaming prefix expansion, the continuation-chunk skip in `TermIter` and the
//! value reader each replace a simpler, slower way of doing the same thing. These tests
//! keep that simpler way as the reference and require identical answers on the real
//! tables of the openZIM fixtures, then check the saving with the work counters.

use std::collections::BTreeSet;

use zimz_glass::GlassDb;
use zimz_glass::db::TermEntry;
use zimz_glass::pack::{Reader, push_uint, push_uint_preserving_sort};
use zimz_glass::postlist::parse_key;
use zimz_glass::version::TableKind;
use zimz_glass::work;

const FIXTURE: &str = "wikipedia_en_climate_change_mini_2024-06.zim";

/// Bytes of an embedded index: `("withns" | "nons", "title" | "fulltext")`.
fn index(flavour: &str, kind: &str) -> Option<Vec<u8>> {
    let dir = zimz_testkit::fixtures::data_dir()?;
    let archive = zimz_core::Archive::open(dir.join(flavour).join(FIXTURE)).unwrap();
    let da = match kind {
        "fulltext" => archive.fulltext_index().unwrap(),
        _ => archive.title_xapian_index().unwrap(),
    }
    .unwrap_or_else(|| panic!("{flavour}: no {kind} index"));
    Some(
        archive
            .source()
            .slice(da.offset, da.len as usize)
            .unwrap()
            .into_owned(),
    )
}

fn each_index(mut f: impl FnMut(&str, &GlassDb<'_>)) {
    for flavour in ["withns", "nons"] {
        for kind in ["title", "fulltext"] {
            let Some(bytes) = index(flavour, kind) else {
                return;
            };
            let db = GlassDb::open(&bytes).unwrap();
            f(&format!("{flavour}/{kind}"), &db);
        }
    }
}

/// Every term with `prefix` by stepping over every entry of the table (the whole table,
/// whatever the prefix) and keeping the first chunk of each term: no skipping, no heap.
fn reference_terms(db: &GlassDb<'_>, prefix: &[u8]) -> Vec<TermEntry> {
    let mut c = db.cursor(TableKind::PostList);
    c.find_entry(b"").unwrap();
    let mut out = Vec::new();
    loop {
        if let Some((term, None)) = parse_key(c.key().unwrap()).unwrap()
            && !term.is_empty()
            && term.starts_with(prefix)
        {
            let tag = c.tag().unwrap();
            let mut r = Reader::new(&tag);
            out.push(TermEntry {
                term,
                term_freq: r.u32().unwrap(),
                coll_freq: r.uint().unwrap(),
            });
        }
        if !c.next_entry().unwrap() {
            return out;
        }
    }
}

/// The 1-3 byte prefixes that occur in the index, plus some that do not.
fn prefixes(db: &GlassDb<'_>) -> Vec<Vec<u8>> {
    let mut set: BTreeSet<Vec<u8>> = BTreeSet::new();
    set.insert(Vec::new());
    for t in db.terms(b"") {
        let t = t.unwrap();
        for n in 1..=3.min(t.term.len()) {
            set.insert(t.term[..n].to_vec());
        }
    }
    for absent in [&b"\xff"[..], b"zzzzzz", b"\x01", b"qqq"] {
        set.insert(absent.to_vec());
    }
    set.into_iter().collect()
}

#[test]
fn iterating_terms_is_the_same_with_and_without_stepping_over_every_chunk() {
    each_index(|name, db| {
        let everything = reference_terms(db, b"");
        for prefix in prefixes(db) {
            let ours: Vec<TermEntry> = db.terms(&prefix).map(Result::unwrap).collect();
            let expected: Vec<&TermEntry> = everything
                .iter()
                .filter(|t| t.term.starts_with(&prefix))
                .collect();
            assert!(
                ours.iter().eq(expected),
                "{name}: terms with prefix {prefix:?}"
            );
        }
    });
}

#[test]
fn skipping_continuation_chunks_saves_steps() {
    let mut saved = 0;
    each_index(|name, db| {
        let (ours, used) = work::measure(|| db.terms(b"").map(Result::unwrap).count());
        let (reference, stepped) = work::measure(|| reference_terms(db, b"").len());
        assert_eq!(ours, reference, "{name}");
        assert!(used.steps <= stepped.steps, "{name}: never more steps");
        saved += stepped.steps - used.steps;
        eprintln!(
            "{name}: {ours} terms, {} steps instead of {}",
            used.steps, stepped.steps
        );
    });
    // the fulltext indexes have terms with continuation chunks
    assert!(saved > 0, "no continuation chunks were skipped at all");
}

/// What `top_terms` replaced: collect everything, then sort and truncate when over `k`.
fn collect_sort_truncate(db: &GlassDb<'_>, prefix: &[u8], k: usize) -> Vec<TermEntry> {
    let mut all: Vec<TermEntry> = db.terms(prefix).map(Result::unwrap).collect();
    if all.len() > k {
        all.sort_by(|a, b| b.term_freq.cmp(&a.term_freq).then(a.term.cmp(&b.term)));
        all.truncate(k);
    }
    all
}

#[test]
fn top_terms_equal_collecting_sorting_and_truncating() {
    each_index(|name, db| {
        for prefix in prefixes(db) {
            // 0 and 1 are the edges, 3 and 7 truncate most prefixes, 100 is libzim's
            // limit, and the last is more than any prefix has
            for k in [0, 1, 3, 7, 100, usize::MAX] {
                assert_eq!(
                    db.top_terms(&prefix, k).unwrap(),
                    collect_sort_truncate(db, &prefix, k),
                    "{name}: top {k} terms with prefix {prefix:?}"
                );
            }
        }
    });
}

/// The value lookup before the reader: a descent from the root for every document.
fn reference_value(db: &GlassDb<'_>, did: u32, slot: u32) -> Option<Vec<u8>> {
    let mut key = b"\x00\xd8".to_vec();
    push_uint(&mut key, u64::from(slot));
    push_uint_preserving_sort(&mut key, u64::from(did));
    let mut cursor = db.cursor(TableKind::PostList);
    let exact = cursor.find_entry(&key).unwrap();
    if cursor.after_end() {
        return None;
    }
    let first_did = if exact {
        did
    } else {
        let k = cursor.key().unwrap();
        if k.len() < 2 || k[0] != 0 || k[1] != 0xd8 {
            return None;
        }
        let mut r = Reader { data: k, pos: 2 };
        if r.u32().unwrap() != slot {
            return None;
        }
        let fd = u32::try_from(r.uint_preserving_sort().unwrap()).unwrap();
        assert!(r.at_end());
        fd
    };
    let chunk = cursor.tag().unwrap();
    let mut r = Reader::new(&chunk);
    let mut cur = first_did;
    let mut value = r.string().unwrap();
    while cur < did {
        if r.at_end() {
            return None;
        }
        cur += r.u32().unwrap() + 1;
        value = r.string().unwrap();
    }
    (cur == did).then(|| value.to_vec())
}

/// Deterministic shuffle (an LCG; the tests need no randomness crate).
fn shuffled(mut v: Vec<u32>) -> Vec<u32> {
    let mut state = 0x9e37_79b9_7f4a_7c15_u64;
    for i in (1..v.len()).rev() {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        v.swap(i, (state >> 33) as usize % (i + 1));
    }
    v
}

#[test]
fn the_value_reader_agrees_with_a_fresh_lookup_in_any_order() {
    each_index(|name, db| {
        if !db.has_positions() {
            return; // the fulltext indexes carry no title values
        }
        let last = db.last_docid();
        let ascending: Vec<u32> = (0..=last + 2).collect();
        let descending: Vec<u32> = ascending.iter().rev().copied().collect();
        let orders = [
            ("ascending", ascending.clone()),
            ("descending", descending),
            ("shuffled", shuffled(ascending.clone())),
            // every other document, then the ones skipped: moves within a chunk and
            // across chunk boundaries in both directions
            (
                "interleaved",
                ascending
                    .iter()
                    .step_by(2)
                    .chain(ascending.iter().skip(1).step_by(2))
                    .copied()
                    .collect(),
            ),
        ];
        let mut slots: Vec<u32> = db.valuesmap().unwrap().values().copied().collect();
        slots.push(99); // no such slot
        for slot in slots {
            for (order, dids) in &orders {
                let mut reader = db.value_reader(slot);
                for &did in dids {
                    assert_eq!(
                        reader.get(did).unwrap().map(<[u8]>::to_vec),
                        reference_value(db, did, slot),
                        "{name}: slot {slot}, {order}, document {did}"
                    );
                }
            }
        }
    });
}

#[test]
fn reading_values_in_docid_order_barely_descends() {
    let mut checked = false;
    each_index(|name, db| {
        if !db.has_positions() {
            return;
        }
        let slot = db.value_slot("title").unwrap().unwrap();
        let dids: Vec<u32> = (1..=db.last_docid()).collect();
        let ((), fresh) = work::measure(|| {
            for &did in &dids {
                db.value(did, slot).unwrap();
            }
        });
        let ((), shared) = work::measure(|| {
            let mut reader = db.value_reader(slot);
            for &did in &dids {
                reader.get(did).unwrap();
            }
        });
        eprintln!(
            "{name}: {} documents, {} descents with a reader per lookup, {} with one reader",
            dids.len(),
            fresh.descents,
            shared.descents
        );
        assert!(
            shared.descents * 20 < fresh.descents,
            "{name}: a shared reader descended {} times for {} lookups",
            shared.descents,
            fresh.descents
        );
        checked = true;
    });
    assert!(checked, "no index with values was tested");
}

#[test]
fn repeated_tail_misses_do_not_reread_value_chunk() {
    let mut checked = false;
    each_index(|name, db| {
        let Some(slot) = db.value_slot("targetPath").unwrap() else {
            return;
        };
        let last = db.last_docid();
        let mut reader = db.value_reader(slot);
        // Prime the reader on the final chunk, then ask for 20 docids past the end.
        assert_eq!(reader.get(last + 1).unwrap(), None);
        let ((), repeated) = work::measure(|| {
            for offset in 2..=21 {
                assert_eq!(reader.get(last + offset).unwrap(), None);
            }
        });
        assert_eq!(
            repeated.descents, 0,
            "{name}: local seek stays at the same leaf"
        );
        // Each repeated miss does an in-leaf seek (1 block) + key check (1 block)
        // without re-reading the tag (which would add another 2+ block reads per miss).
        assert_eq!(
            repeated.blocks, 40,
            "{name}: expected 2 block reads per tail miss (seek + key, no tag), got {repeated:?}"
        );
        checked = true;
    });
    assert!(checked, "no index with targetPath slot was tested");
}
