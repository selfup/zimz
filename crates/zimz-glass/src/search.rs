// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Regis Boudinot

//! Query evaluation with Xapian's BM25 (`weight/bm25weight.cc`, default parameters)
//! and result ordering (weight descending, then docid ascending).

use std::cmp::Ordering;
use std::collections::BinaryHeap;

use crate::analyzer::Analyzer;
use crate::db::GlassDb;
use crate::postlist::PostList;
use crate::{Error, Result};

/// BM25 weighting parameters (`weight/bm25weight.cc`).
#[derive(Debug, Clone, Copy)]
pub(crate) struct Bm25 {
    pub k1: f64,
    pub k3: f64,
    pub b: f64,
    pub min_normlen: f64,
}

impl Bm25 {
    /// Xapian's default full-text parameters.
    pub const DEFAULT: Self = Self {
        k1: 1.0,
        k3: 1.0,
        b: 0.5,
        min_normlen: 0.5,
    };

    /// libzim's title-suggestion parameters.
    pub const SUGGEST: Self = Self {
        k1: 0.001,
        k3: 1.0,
        b: 1.0,
        min_normlen: 0.5,
    };

    /// BM25 term weight, including the `(k1 + 1)` factor and `wqf` scaling.
    #[allow(clippy::cast_precision_loss)]
    pub fn term_weight(self, collection_size: u32, term_freq: u32, wqf: u32) -> f64 {
        let mut tw = (f64::from(collection_size) - f64::from(term_freq) + 0.5)
            / (f64::from(term_freq) + 0.5);
        if tw < 2.0 {
            tw = tw * 0.5 + 1.0;
        }
        let mut w = tw.ln();
        if self.k3 != 0.0 && wqf != 1 {
            let wqf = f64::from(wqf);
            w *= (self.k3 + 1.0) * wqf / (self.k3 + wqf);
        }
        w * (self.k1 + 1.0)
    }

    /// One document's contribution for one term.
    pub fn doc_part(self, term_weight: f64, wdf: u32, doc_len: u32, len_factor: f64) -> f64 {
        let normlen = (f64::from(doc_len) * len_factor).max(self.min_normlen);
        let wdf = f64::from(wdf);
        let denom = self.k1 * (normlen * self.b + (1.0 - self.b)) + wdf;
        term_weight * (wdf / denom)
    }
}

/// Xapian's OR-tree term-frequency estimate: repeatedly merge the two smallest with
/// `l + r - l·r/N`.
#[allow(
    clippy::cast_precision_loss,
    clippy::cast_sign_loss,
    clippy::cast_possible_truncation
)]
pub(crate) fn or_termfreq_estimate(freqs: &[u32], n: u32) -> u32 {
    if freqs.is_empty() || n == 0 {
        return 0;
    }
    let mut heap: BinaryHeap<std::cmp::Reverse<u64>> = freqs
        .iter()
        .map(|&f| std::cmp::Reverse(u64::from(f)))
        .collect();
    while heap.len() > 1 {
        let std::cmp::Reverse(r) = heap.pop().unwrap();
        let std::cmp::Reverse(l) = heap.pop().unwrap();
        let est = l as f64 + r as f64 - (l as f64 * r as f64 / f64::from(n));
        heap.push(std::cmp::Reverse((est + 0.5) as u64));
    }
    heap.pop().map_or(0, |std::cmp::Reverse(v)| {
        u32::try_from(v).unwrap_or(u32::MAX)
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Op {
    /// Every term must match (libzim's default).
    And,
    /// Any term may match.
    Or,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueryTerm {
    pub term: String,
    /// Within-query frequency.
    pub wqf: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Query {
    pub terms: Vec<QueryTerm>,
    pub op: Op,
}

impl Query {
    /// Analyse free text into stemmed terms (duplicates fold into `wqf`).
    pub fn parse(analyzer: &Analyzer, text: &str, op: Op) -> Self {
        let mut terms: Vec<QueryTerm> = Vec::new();
        for t in analyzer.terms(text) {
            match terms.iter_mut().find(|q| q.term == t) {
                Some(q) => q.wqf += 1,
                None => terms.push(QueryTerm { term: t, wqf: 1 }),
            }
        }
        Self { terms, op }
    }

    pub fn from_terms(terms: impl IntoIterator<Item = String>, op: Op) -> Self {
        Self {
            terms: terms
                .into_iter()
                .map(|term| QueryTerm { term, wqf: 1 })
                .collect(),
            op,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.terms.is_empty()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Hit {
    pub docid: u32,
    pub weight: f64,
    /// Xapian-style percentage relative to the best hit (1..=100).
    pub percent: u8,
    /// Query terms matching this document.
    pub matched_terms: u32,
}

/// How much of the matching set a search has to look at.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Exactness {
    /// Visit every matching document, so `total` is the exact number of matches.
    #[default]
    Exact,
    /// The hits are exactly what [`Exactness::Exact`] returns, but documents that cannot
    /// reach them are not visited, so for an OR query `total` is an estimate. Much
    /// cheaper when a query mixes rare and common terms.
    Estimate,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct SearchResults {
    /// Hits `offset..offset+limit`, best first.
    pub hits: Vec<Hit>,
    /// The number of matching documents: exact unless `total_is_estimate`.
    pub total: u32,
    /// `total` is an estimate (an [`Exactness::Estimate`] search skipped
    /// documents that could not reach the hits).
    pub total_is_estimate: bool,
    /// Documents whose score was computed. Equal to `total` for an exact search.
    pub scored: u32,
    pub max_weight: f64,
}

/// Xapian's BM25 term weight, including the `(k1 + 1)` factor and `wqf` scaling.
pub fn term_weight(collection_size: u32, term_freq: u32, wqf: u32) -> f64 {
    Bm25::DEFAULT.term_weight(collection_size, term_freq, wqf)
}

/// One document's contribution for one term.
pub fn doc_part(term_weight: f64, wdf: u32, doc_len: u32, len_factor: f64) -> f64 {
    Bm25::DEFAULT.doc_part(term_weight, wdf, doc_len, len_factor)
}

#[derive(Debug, Clone, Copy)]
struct Scored {
    docid: u32,
    weight: f64,
    matched: u32,
}

impl Scored {
    /// Xapian order: higher weight first, then lower docid first (`Greater` = better).
    fn cmp_rank(&self, other: &Self) -> Ordering {
        self.weight
            .total_cmp(&other.weight)
            .then(other.docid.cmp(&self.docid))
    }

    fn better_than(&self, other: &Self) -> bool {
        self.cmp_rank(other) == Ordering::Greater
    }
}

/// Min-heap of the best `k` by `better_than` (the worst kept entry is at the top).
struct TopK {
    k: usize,
    heap: BinaryHeap<HeapEntry>,
}

struct HeapEntry(Scored);

impl PartialEq for HeapEntry {
    fn eq(&self, other: &Self) -> bool {
        self.0.cmp_rank(&other.0) == Ordering::Equal
    }
}
impl Eq for HeapEntry {}
impl PartialOrd for HeapEntry {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for HeapEntry {
    // reversed so that the *worst* hit is the heap maximum
    fn cmp(&self, other: &Self) -> Ordering {
        other.0.cmp_rank(&self.0)
    }
}

impl TopK {
    fn new(k: usize) -> Self {
        Self {
            k,
            heap: BinaryHeap::with_capacity(k.min(1024)),
        }
    }

    fn push(&mut self, s: Scored) {
        if self.k == 0 {
            return;
        }
        if self.heap.len() < self.k {
            self.heap.push(HeapEntry(s));
        } else if let Some(mut worst) = self.heap.peek_mut()
            && s.better_than(&worst.0)
        {
            *worst = HeapEntry(s);
        }
    }

    /// The weight a document has to beat to enter the top `k`: the worst kept weight
    /// once `k` documents are kept, `None` before that.
    fn threshold(&self) -> Option<f64> {
        if self.k > 0 && self.heap.len() >= self.k {
            self.heap.peek().map(|worst| worst.0.weight)
        } else {
            None
        }
    }

    fn into_sorted(self) -> Vec<Scored> {
        let mut v: Vec<Scored> = self.heap.into_iter().map(|e| e.0).collect();
        v.sort_by(|a, b| b.cmp_rank(a));
        v
    }
}

struct TermList<'a> {
    pl: PostList<'a>,
    weight: f64,
}

/// Accumulates matches: exact count, best hit, and the top `offset + limit`.
struct Collector {
    top: TopK,
    total: u32,
    best: Option<Scored>,
}

impl Collector {
    fn record(&mut self, docid: u32, weight: f64, matched: u32) {
        self.total += 1;
        let s = Scored {
            docid,
            weight,
            matched,
        };
        if self.best.is_none_or(|b| s.better_than(&b)) {
            self.best = Some(s);
        }
        self.top.push(s);
    }
}

/// Leapfrog intersection over the lists (sorted by term frequency, rarest first).
fn eval_and(
    lists: &mut [TermList<'_>],
    doclens: &mut PostList<'_>,
    len_factor: f64,
    out: &mut Collector,
) -> Result<()> {
    lists.sort_by_key(|l| l.pl.term_freq());
    'outer: loop {
        if lists[0].pl.at_end() {
            break;
        }
        let mut cand = lists[0].pl.docid();
        let mut i = 1;
        while i < lists.len() {
            if !lists[i].pl.skip_to(cand)? {
                break 'outer;
            }
            let d = lists[i].pl.docid();
            if d != cand {
                cand = d;
                if !lists[0].pl.skip_to(cand)? {
                    break 'outer;
                }
                if lists[0].pl.docid() != cand {
                    cand = lists[0].pl.docid();
                }
                i = 1;
                continue;
            }
            i += 1;
        }
        let len = if doclens.jump_to(cand)? {
            doclens.wdf()
        } else {
            0
        };
        let weight: f64 = lists
            .iter()
            .map(|l| doc_part(l.weight, l.pl.wdf(), len, len_factor))
            .sum();
        out.record(cand, weight, lists.len() as u32);
        if !lists[0].pl.advance()? {
            break;
        }
    }
    Ok(())
}

/// Document-at-a-time union driven by a heap of the lists' current docids.
fn eval_or(
    lists: &mut [TermList<'_>],
    doclens: &mut PostList<'_>,
    len_factor: f64,
    out: &mut Collector,
) -> Result<()> {
    let mut heap: BinaryHeap<std::cmp::Reverse<(u32, usize)>> = BinaryHeap::new();
    for (i, l) in lists.iter().enumerate() {
        if !l.pl.at_end() {
            heap.push(std::cmp::Reverse((l.pl.docid(), i)));
        }
    }
    let mut members: Vec<usize> = Vec::with_capacity(lists.len());
    while let Some(std::cmp::Reverse((did, first))) = heap.pop() {
        members.clear();
        members.push(first);
        while let Some(std::cmp::Reverse((d, i))) = heap.peek().copied() {
            if d != did {
                break;
            }
            heap.pop();
            members.push(i);
        }
        let len = if doclens.jump_to(did)? {
            doclens.wdf()
        } else {
            0
        };
        let mut weight = 0.0;
        for &i in &members {
            let l = &mut lists[i];
            weight += doc_part(l.weight, l.pl.wdf(), len, len_factor);
            if l.pl.advance()? {
                heap.push(std::cmp::Reverse((l.pl.docid(), i)));
            }
        }
        out.record(did, weight, members.len() as u32);
    }
    Ok(())
}

/// Relative slack on every score bound. A bound is a sum of per-term maxima, a real score
/// a sum of per-term parts added in another order, so the two can differ in the last
/// bits of a float; a document is only skipped when its bound is below the threshold by
/// more than that.
const BOUND_SLACK: f64 = 1e-9;

/// The most a term can add to any document's score: its weight with the largest
/// within-document frequency the term can have and the shortest document possible. Every
/// part is non-negative, so these bound the sum.
fn max_part(list: &TermList<'_>, len_factor: f64) -> f64 {
    doc_part(list.weight, list.pl.wdf_upper_bound(), 0, len_factor)
}

/// [`eval_or`] for a search that only needs the top `k` (`MaxScore`). Once `k` documents
/// are kept, the terms that cannot lift a document above the worst of them even
/// together (the lowest bounds, summed) stop producing candidates; they are only looked
/// up in documents the other terms bring, and a document is dropped as soon as its
/// score plus what is left to find cannot reach the worst kept one.
///
/// Documents arrive in increasing docid order, and the ranking prefers the lower docid on
/// equal weights, so a document that can only tie the worst kept one never gets in. That
/// makes skipping a document whose bound is at most the threshold exact: the hits, their
/// weights (summed in the same order as `eval_or`, so bit for bit) and the matched-term
/// counts are those of the exhaustive evaluation. Only the count of matches is lost.
///
/// Returns whether any document may have been left out.
fn eval_or_top(
    lists: &mut [TermList<'_>],
    doclens: &mut PostList<'_>,
    len_factor: f64,
    out: &mut Collector,
) -> Result<bool> {
    use std::cmp::Reverse;
    let n = lists.len();
    let bounds: Vec<f64> = lists.iter().map(|l| max_part(l, len_factor)).collect();
    // lists by increasing bound, and the sums of the first j of them
    let mut order: Vec<usize> = (0..n).collect();
    order.sort_by(|&a, &b| bounds[a].total_cmp(&bounds[b]).then(a.cmp(&b)));
    let mut prefix = vec![0.0f64; n + 1];
    for (j, &i) in order.iter().enumerate() {
        prefix[j + 1] = prefix[j] + bounds[i];
    }
    // `order[..non_essential]` are the lists that no longer produce candidates
    let mut non_essential = 0usize;
    let mut essential = vec![true; n];

    let mut heap: BinaryHeap<Reverse<(u32, usize)>> = BinaryHeap::new();
    for (i, l) in lists.iter().enumerate() {
        if !l.pl.at_end() {
            heap.push(Reverse((l.pl.docid(), i)));
        }
    }
    let mut members: Vec<usize> = Vec::new();
    // score part of the current candidate in each list that has it
    let mut parts: Vec<Option<f64>> = vec![None; n];
    let mut skipped = false;
    while let Some(Reverse((did, first))) = heap.pop() {
        if !essential[first] {
            continue; // a list that stopped producing candidates
        }
        members.clear();
        members.push(first);
        while let Some(Reverse((d, i))) = heap.peek().copied() {
            if d != did {
                break;
            }
            heap.pop();
            if essential[i] {
                members.push(i);
            }
        }
        let threshold = out.top.threshold();
        let beatable = |ceiling: f64| threshold.is_none_or(|t| ceiling * (1.0 + BOUND_SLACK) > t);

        let mut ceiling = prefix[non_essential];
        for &i in &members {
            ceiling += bounds[i];
        }
        let mut weight_so_far = 0.0;
        let mut live = beatable(ceiling);
        if live {
            let len = if doclens.jump_to(did)? {
                doclens.wdf()
            } else {
                0
            };
            for &i in &members {
                let part = doc_part(lists[i].weight, lists[i].pl.wdf(), len, len_factor);
                parts[i] = Some(part);
                weight_so_far += part;
            }
            // the other lists, the ones that can add most first
            for t in (0..non_essential).rev() {
                if !beatable(weight_so_far + prefix[t + 1]) {
                    live = false;
                    break;
                }
                let i = order[t];
                let l = &mut lists[i];
                if l.pl.jump_to(did)? {
                    let part = doc_part(l.weight, l.pl.wdf(), len, len_factor);
                    parts[i] = Some(part);
                    weight_so_far += part;
                }
            }
            if live {
                // add the parts in list order, as `eval_or` does
                let mut weight = 0.0;
                let mut matched = 0u32;
                for part in parts.iter().flatten() {
                    weight += *part;
                    matched += 1;
                }
                out.record(did, weight, matched);
            }
            parts.fill(None);
        }
        skipped |= !live;
        for &i in &members {
            if lists[i].pl.advance()? {
                heap.push(Reverse((lists[i].pl.docid(), i)));
            }
        }
        // a higher threshold may retire more lists
        if let Some(t) = out.top.threshold() {
            while non_essential < n && prefix[non_essential + 1] * (1.0 + BOUND_SLACK) <= t {
                essential[order[non_essential]] = false;
                non_essential += 1;
            }
            if non_essential == n {
                break; // no document can reach the threshold any more
            }
        }
    }
    Ok(skipped || non_essential > 0)
}

/// Xapian's `convert_to_percent`: relative to the best hit, scaled by the fraction of
/// query terms the best hit matched.
#[allow(
    clippy::cast_precision_loss,
    clippy::cast_sign_loss,
    clippy::cast_possible_truncation
)]
fn percent_of(weight: f64, best: Option<Scored>, query_terms: usize) -> u8 {
    let factor = match best {
        Some(b) if b.weight > 0.0 => (f64::from(b.matched) / query_terms as f64) * 100.0 / b.weight,
        _ => return 100,
    };
    let v = weight * factor + 100.0 * f64::EPSILON;
    let mut p = v.clamp(0.0, 100.0) as u8;
    if p == 0 && weight > 0.0 {
        p = 1;
    }
    p
}

/// Evaluate `query` and return hits `offset..offset+limit` in Xapian order, with the
/// exact number of matches.
pub fn search(
    db: &GlassDb<'_>,
    query: &Query,
    offset: usize,
    limit: usize,
) -> Result<SearchResults> {
    search_with(db, query, offset, limit, Exactness::Exact)
}

/// [`search`], allowed to skip documents that cannot reach the hits when `exactness` is
/// [`Exactness::Estimate`]. The hits never differ; only `total` (and how much work it
/// takes) does, and only for OR queries.
pub fn search_with(
    db: &GlassDb<'_>,
    query: &Query,
    offset: usize,
    limit: usize,
    exactness: Exactness,
) -> Result<SearchResults> {
    if query.terms.is_empty() {
        return Ok(SearchResults::default());
    }
    let n = db.doc_count();
    let avg = db.avg_doclen();
    let len_factor = if avg > 0.0 { 1.0 / avg } else { 0.0 };
    let mut lists = Vec::with_capacity(query.terms.len());
    for qt in &query.terms {
        match db.postlist(&qt.term)? {
            Some(pl) => {
                let weight = term_weight(n, pl.term_freq(), qt.wqf);
                lists.push(TermList { pl, weight });
            }
            None if query.op == Op::And => return Ok(SearchResults::default()),
            None => {}
        }
    }
    if lists.is_empty() {
        return Ok(SearchResults::default());
    }
    let mut doclens = db
        .doc_lengths()?
        .ok_or_else(|| Error::corrupt("database has no document lengths"))?;
    let mut out = Collector {
        top: TopK::new(offset.saturating_add(limit)),
        total: 0,
        best: None,
    };
    let mut skipped = false;
    match query.op {
        Op::And => eval_and(&mut lists, &mut doclens, len_factor, &mut out)?,
        Op::Or if exactness == Exactness::Estimate && out.top.k > 0 => {
            skipped = eval_or_top(&mut lists, &mut doclens, len_factor, &mut out)?;
        }
        Op::Or => eval_or(&mut lists, &mut doclens, len_factor, &mut out)?,
    }
    let scored = out.total;
    let total = if skipped {
        let freqs: Vec<u32> = lists.iter().map(|l| l.pl.term_freq()).collect();
        let ceiling = freqs
            .iter()
            .fold(0u32, |a, &f| a.saturating_add(f))
            .min(n)
            .max(scored);
        or_termfreq_estimate(&freqs, n).clamp(scored, ceiling)
    } else {
        scored
    };
    let best = out.best;
    let max_weight = best.map_or(0.0, |b| b.weight);
    let hits = out
        .top
        .into_sorted()
        .into_iter()
        .skip(offset)
        .take(limit)
        .map(|s| Hit {
            docid: s.docid,
            weight: s.weight,
            percent: percent_of(s.weight, best, query.terms.len()),
            matched_terms: s.matched,
        })
        .collect();
    Ok(SearchResults {
        hits,
        total,
        total_is_estimate: skipped,
        scored,
        max_weight,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bm25_matches_xapian_formula() {
        // N = 205, tf = 10, wqf = 1: tw = (205-10+0.5)/(10.5) = 18.619; ln = 2.924; ×(k3+1)wqf/(k3+wqf) = ×1; ×(k1+1) = 5.848
        let w = term_weight(205, 10, 1);
        assert!((w - 2.0 * ((205.0 - 10.0 + 0.5f64) / 10.5).ln()).abs() < 1e-12);
        // very common term: tw < 2 → tw*0.5 + 1 keeps the weight positive
        let common = term_weight(100, 90, 1);
        assert!(common > 0.0 && common < w);
        // repeated query term is boosted: (k3+1)*2/(k3+2) = 4/3
        assert!((term_weight(205, 10, 2) / w - 4.0 / 3.0).abs() < 1e-12);
        // doc part: avg len 100, doc len 100 → normlen 1 → denom = k1*(0.5+0.5) + wdf
        let p = doc_part(w, 3, 100, 0.01);
        assert!((p - w * 3.0 / 4.0).abs() < 1e-12);
        // short docs are clamped at min_normlen
        assert!(
            (doc_part(w, 1, 1, 0.01) - w * 1.0 / (1.0 * (0.5 * 0.5 + 0.5) + 1.0)).abs() < 1e-12
        );
    }

    #[test]
    fn threshold_is_the_worst_kept_weight_once_full() {
        let hit = |docid, weight| Scored {
            docid,
            weight,
            matched: 1,
        };
        let mut t = TopK::new(2);
        assert_eq!(t.threshold(), None);
        t.push(hit(1, 3.0));
        assert_eq!(t.threshold(), None, "not full yet");
        t.push(hit(2, 1.0));
        assert_eq!(t.threshold(), Some(1.0));
        t.push(hit(3, 2.0));
        assert_eq!(t.threshold(), Some(2.0), "the worst of the kept two");
        t.push(hit(4, 2.0));
        assert_eq!(
            t.threshold(),
            Some(2.0),
            "a tie with a higher docid stays out"
        );
        assert_eq!(TopK::new(0).threshold(), None);
    }

    #[test]
    fn max_part_bounds_every_part_a_term_can_add() {
        let w = term_weight(1000, 20, 1);
        let bound = doc_part(w, 7, 0, 0.01);
        for wdf in 0..=7 {
            for len in [0, 1, 5, 100, 10_000] {
                assert!(doc_part(w, wdf, len, 0.01) <= bound, "wdf {wdf} len {len}");
            }
        }
    }

    #[test]
    fn top_k_keeps_best_with_xapian_tiebreak() {
        let mut t = TopK::new(2);
        t.push(Scored {
            docid: 5,
            weight: 1.0,
            matched: 1,
        });
        t.push(Scored {
            docid: 3,
            weight: 1.0,
            matched: 1,
        });
        t.push(Scored {
            docid: 9,
            weight: 2.0,
            matched: 1,
        });
        t.push(Scored {
            docid: 1,
            weight: 0.5,
            matched: 1,
        });
        let v: Vec<(u32, f64)> = t
            .into_sorted()
            .iter()
            .map(|s| (s.docid, s.weight))
            .collect();
        assert_eq!(
            v,
            vec![(9, 2.0), (3, 1.0)],
            "equal weights: lower docid first"
        );
        let mut z = TopK::new(0);
        z.push(Scored {
            docid: 1,
            weight: 1.0,
            matched: 1,
        });
        assert!(z.into_sorted().is_empty());

        let mut huge = TopK::new(usize::MAX);
        huge.push(Scored {
            docid: 1,
            weight: 1.0,
            matched: 1,
        });
        assert_eq!(huge.into_sorted().len(), 1);
    }
}
