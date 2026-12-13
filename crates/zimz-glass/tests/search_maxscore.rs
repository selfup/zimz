// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Regis Boudinot

//! `Exactness::Estimate` skips documents that cannot reach the hits of an OR query. The
//! hits must still be exactly those of the exhaustive evaluation: same documents, same
//! order, same weights bit for bit, same percentages and matched-term counts. This
//! checks that over many generated queries on the real full-text indexes of the openZIM
//! fixtures, and that the skipping saves work.

use zimz_glass::GlassDb;
use zimz_glass::search::{Exactness, Op, Query, SearchResults, search, search_with};

const FIXTURE: &str = "wikipedia_en_climate_change_mini_2024-06.zim";

fn fulltext(flavour: &str) -> Option<Vec<u8>> {
    let dir = zimz_testkit::fixtures::data_dir()?;
    let archive = zimz_core::Archive::open(dir.join(flavour).join(FIXTURE)).unwrap();
    let da = archive.fulltext_index().unwrap().expect("full-text index");
    Some(
        archive
            .source()
            .slice(da.offset, da.len as usize)
            .unwrap()
            .into_owned(),
    )
}

/// Deterministic generator (an LCG; the tests need no randomness crate).
struct Lcg(u64);

impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        self.0 >> 33
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

/// `(term, term frequency)` by decreasing frequency.
fn vocabulary(db: &GlassDb<'_>) -> Vec<(String, u32)> {
    let mut v: Vec<(String, u32)> = db
        .terms(b"")
        .map(|t| t.unwrap())
        .filter(|t| t.term.iter().all(u8::is_ascii_lowercase))
        .map(|t| (String::from_utf8(t.term).unwrap(), t.term_freq))
        .collect();
    v.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    v
}

/// Queries of two to six terms, each drawn from a common, middling or rare part of the
/// vocabulary, so that bounds differ a lot between the terms of one query.
fn queries(vocab: &[(String, u32)], count: usize, seed: u64) -> Vec<Query> {
    let mut rng = Lcg(seed);
    let bands = [
        0..vocab.len().min(40),
        vocab.len() / 20..vocab.len() / 5,
        vocab.len() / 2..vocab.len(),
    ];
    (0..count)
        .map(|_| {
            let n = 2 + rng.below(5);
            let terms: Vec<String> = (0..n)
                .map(|_| {
                    let band = &bands[rng.below(bands.len())];
                    vocab[band.start + rng.below(band.len())].0.clone()
                })
                .collect();
            Query::from_terms(terms, Op::Or)
        })
        .collect()
}

fn same_hits(a: &SearchResults, b: &SearchResults, what: &str) {
    assert_eq!(a.hits.len(), b.hits.len(), "{what}: number of hits");
    for (x, y) in a.hits.iter().zip(&b.hits) {
        assert_eq!(x.docid, y.docid, "{what}: docid");
        assert_eq!(x.weight.to_bits(), y.weight.to_bits(), "{what}: weight");
        assert_eq!(x.percent, y.percent, "{what}: percent of {}", x.docid);
        assert_eq!(x.matched_terms, y.matched_terms, "{what}: matched terms");
    }
    assert_eq!(
        a.max_weight.to_bits(),
        b.max_weight.to_bits(),
        "{what}: best weight"
    );
}

#[test]
#[allow(clippy::cast_precision_loss)]
fn estimate_returns_the_hits_of_the_exhaustive_evaluation() {
    let (mut exhaustive, mut estimated, mut skipped_queries, mut checked) = (0u64, 0u64, 0, 0);
    for flavour in ["withns", "nons"] {
        let Some(bytes) = fulltext(flavour) else {
            return;
        };
        let db = GlassDb::open(&bytes).unwrap();
        let vocab = vocabulary(&db);
        assert!(vocab.len() > 1000, "{flavour}: vocabulary too small");
        let n = db.doc_count();
        for (qi, q) in queries(&vocab, 250, 0x5eed_0001).iter().enumerate() {
            for (offset, limit) in [(0, 1), (0, 10), (0, 50), (3, 7), (20, 30)] {
                let what = format!(
                    "{flavour} query {qi} {:?} offset {offset} limit {limit}",
                    q.terms.iter().map(|t| &t.term).collect::<Vec<_>>()
                );
                let full = search(&db, q, offset, limit).unwrap();
                let fast = search_with(&db, q, offset, limit, Exactness::Estimate).unwrap();
                same_hits(&full, &fast, &what);
                assert!(!full.total_is_estimate && full.scored == full.total);
                assert!(fast.scored <= full.scored, "{what}: scored more");
                assert!(
                    fast.total >= fast.scored && fast.total <= n,
                    "{what}: total {} outside {}..={n}",
                    fast.total,
                    fast.scored
                );
                if fast.total_is_estimate {
                    skipped_queries += 1;
                } else {
                    assert_eq!(fast.total, full.total, "{what}: nothing skipped");
                }
                exhaustive += u64::from(full.scored);
                estimated += u64::from(fast.scored);
                checked += 1;
            }
        }
    }
    eprintln!(
        "{checked} searches ({skipped_queries} skipped documents); documents scored: \
         {exhaustive} exhaustive, {estimated} with MaxScore ({:.1}%)",
        100.0 * estimated as f64 / exhaustive as f64
    );
    assert!(
        estimated * 10 < exhaustive * 9,
        "MaxScore scored {estimated} of {exhaustive} documents: it should save more than 10%"
    );
}

#[test]
fn estimate_changes_nothing_for_and_queries_and_for_tiny_limits() {
    let Some(bytes) = fulltext("withns") else {
        return;
    };
    let db = GlassDb::open(&bytes).unwrap();
    let vocab = vocabulary(&db);
    for q in queries(&vocab, 40, 0x5eed_0002) {
        let and = Query::from_terms(q.terms.iter().map(|t| t.term.clone()), Op::And);
        assert_eq!(
            search(&db, &and, 0, 10).unwrap(),
            search_with(&db, &and, 0, 10, Exactness::Estimate).unwrap(),
            "AND is evaluated the same way either way"
        );
        // no hits wanted: nothing to prune against, so it is the exact count
        let none = search_with(&db, &q, 0, 0, Exactness::Estimate).unwrap();
        assert_eq!(none.total, search(&db, &q, 0, 0).unwrap().total);
        assert!(!none.total_is_estimate);
    }
}

#[test]
fn repeated_and_missing_terms_are_handled() {
    let Some(bytes) = fulltext("withns") else {
        return;
    };
    let db = GlassDb::open(&bytes).unwrap();
    let vocab = vocabulary(&db);
    let (common, rare) = (&vocab[0].0, &vocab[vocab.len() - 1].0);
    for terms in [
        vec![common.clone(), common.clone()],
        vec![common.clone(), "zzzzzzzzqq".to_string(), rare.clone()],
        vec![rare.clone()],
        vec![common.clone()],
    ] {
        let q = Query::from_terms(terms.clone(), Op::Or);
        for (offset, limit) in [(0, 5), (0, 100), (10, 5)] {
            same_hits(
                &search(&db, &q, offset, limit).unwrap(),
                &search_with(&db, &q, offset, limit, Exactness::Estimate).unwrap(),
                &format!("{terms:?} {offset}+{limit}"),
            );
        }
    }
}
