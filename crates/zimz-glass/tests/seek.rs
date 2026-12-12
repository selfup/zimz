// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Regis Boudinot

//! `Cursor::seek` must land exactly where `Cursor::find_entry` does, whatever the order
//! of the lookups, while descending from the root far less often when keys are close
//! together. Run against the real tables of the openZIM fixtures.

use std::path::PathBuf;

use zimz_glass::GlassDb;
use zimz_glass::table::{Cursor, descents};
use zimz_glass::version::TableKind;
use zimz_glass::work;

const FIXTURE: &str = "wikipedia_en_climate_change_mini_2024-06.zim";

fn fixture_index(flavour: &str) -> Option<Vec<u8>> {
    let dir = zimz_testkit::fixtures::data_dir()?;
    let path: PathBuf = dir.join(flavour).join(FIXTURE);
    let archive = zimz_core::Archive::open(path).unwrap();
    let da = archive.title_xapian_index().unwrap().expect("title index");
    Some(
        archive
            .source()
            .slice(da.offset, da.len as usize)
            .unwrap()
            .into_owned(),
    )
}

/// Every entry key of a table, in order.
fn all_keys(mut c: Cursor<'_>) -> Vec<Vec<u8>> {
    assert!(c.find_entry(b"").unwrap() || !c.after_end());
    let mut keys = vec![c.key().unwrap().to_vec()];
    while c.next_entry().unwrap() {
        keys.push(c.key().unwrap().to_vec());
    }
    keys
}

/// Probe keys around an existing key: itself, a little before and after, truncated,
/// extended.
fn probes(key: &[u8]) -> Vec<Vec<u8>> {
    let mut out = vec![key.to_vec()];
    let mut before = key.to_vec();
    if let Some(last) = before.last_mut() {
        *last = last.wrapping_sub(1);
    }
    out.push(before);
    let mut after = key.to_vec();
    after.push(0);
    out.push(after);
    let mut bumped = key.to_vec();
    if let Some(last) = bumped.last_mut() {
        *last = last.wrapping_add(1);
    }
    out.push(bumped);
    out.push(key[..key.len().saturating_sub(1)].to_vec());
    out
}

/// What `find_entry` and `seek` expose after a lookup.
fn state(c: &mut Cursor<'_>, exact: bool) -> (bool, bool, Option<Vec<u8>>, Option<Vec<u8>>) {
    if c.after_end() {
        return (exact, true, None, None);
    }
    (
        exact,
        false,
        Some(c.key().unwrap().to_vec()),
        Some(c.tag().unwrap().into_owned()),
    )
}

#[test]
fn seek_agrees_with_find_entry_in_any_order() {
    for flavour in ["withns", "nons"] {
        let Some(bytes) = fixture_index(flavour) else {
            return;
        };
        let db = GlassDb::open(&bytes).unwrap();
        for kind in [TableKind::Position, TableKind::PostList, TableKind::DocData] {
            let keys = all_keys(db.cursor(kind));
            let mut lookups: Vec<Vec<u8>> =
                keys.iter().step_by(3).flat_map(|k| probes(k)).collect();
            lookups.push(Vec::new());
            lookups.push(vec![0xff; 10]);
            lookups.push(vec![0xff; 300]);

            // ascending, descending, and a fixed pseudo-random shuffle
            let ascending = lookups.clone();
            let mut sorted = lookups.clone();
            sorted.sort();
            let mut descending = sorted.clone();
            descending.reverse();
            let mut shuffled = lookups.clone();
            let mut state_ = 0x9e37_79b9_7f4a_7c15u64;
            for i in (1..shuffled.len()).rev() {
                state_ ^= state_ << 13;
                state_ ^= state_ >> 7;
                state_ ^= state_ << 17;
                shuffled.swap(i, (state_ % (i as u64 + 1)) as usize);
            }

            for (name, order) in [
                ("as generated", ascending),
                ("sorted", sorted),
                ("descending", descending),
                ("shuffled", shuffled),
            ] {
                let mut seeker = db.cursor(kind);
                for key in &order {
                    let mut fresh = db.cursor(kind);
                    let want = fresh.find_entry(key).unwrap();
                    let want = state(&mut fresh, want);
                    let got = seeker.seek(key).unwrap();
                    let got = state(&mut seeker, got);
                    assert_eq!(got, want, "{flavour} {kind:?} {name}: key {key:02x?}");
                }
            }
        }
    }
}

#[test]
fn seeking_nearby_keys_does_not_descend_every_time() {
    let Some(bytes) = fixture_index("withns") else {
        return;
    };
    let db = GlassDb::open(&bytes).unwrap();
    let keys = all_keys(db.cursor(TableKind::Position));
    assert!(
        keys.len() > 1000,
        "fixture has {} position keys",
        keys.len()
    );

    let mut c = db.cursor(TableKind::Position);
    let before = descents();
    let ((), seek_work) = work::measure(|| {
        for k in &keys {
            assert!(c.seek(k).unwrap());
        }
    });
    let seek_descents = descents() - before;

    let before = descents();
    let ((), find_work) = work::measure(|| {
        for k in &keys {
            assert!(db.cursor(TableKind::Position).find_entry(k).unwrap());
        }
    });
    let find_descents = descents() - before;

    // galloping from the cursor's position: the next key is a step or two away, so a
    // sequential scan needs a handful of comparisons per key where a descent needs a
    // bisection at every level
    assert!(
        seek_work.compares * 3 < find_work.compares,
        "{} comparisons for {} sequential keys (find_entry: {})",
        seek_work.compares,
        keys.len(),
        find_work.compares
    );
    assert!(
        seek_work.compares < 6 * keys.len() as u64,
        "{} comparisons for {} sequential keys",
        seek_work.compares,
        keys.len()
    );

    assert_eq!(find_descents, keys.len() as u64);
    assert!(
        seek_descents * 10 < find_descents,
        "{seek_descents} descents for {} sequential keys (find_entry: {find_descents})",
        keys.len()
    );
}
