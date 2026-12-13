// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Regis Boudinot

//! Title suggestions over the title index (`X/title/xapian`), reproducing libzim's
//! `SuggestionSearcher` (`src/suggestion.cpp`):
//!
//! ```text
//! xquery   = AND(Z-stems of all words, last word as OR(SYNONYM(prefix*), Z-stem))
//! phrase   = PHRASE(unstemmed words, window = n)
//! anchored = PHRASE("0posanchor", unstemmed words, window = n + 1)
//! query    = OR(xquery, phrase, anchored)
//! ```
//!
//! weighted with `BM25(k1 = 0.001, b = 1)`, sorted by weight then title, and collapsed on
//! the redirect target (value slot `targetPath`).

use std::collections::{BinaryHeap, HashSet};

use unicode_general_category::{GeneralCategory as Cat, get_general_category};

use crate::analyzer::{Analyzer, is_wordchar};
use crate::db::GlassDb;
use crate::position::PositionReader;
use crate::postlist::PostList;
use crate::search::{Bm25, or_termfreq_estimate};
use crate::{Error, Result};

/// libzim's `ANCHOR_TERM` (without the trailing space).
pub const ANCHOR_TERM: &str = "0posanchor";
/// Xapian's default `max_partial_expansion` with `WILDCARD_LIMIT_MOST_FREQUENT`.
pub const MAX_PARTIAL_EXPANSION: usize = 100;

/// BM25 term weight with libzim's suggestion parameters.
fn term_weight(n: u32, tf: u32) -> f64 {
    Bm25::SUGGEST.term_weight(n, tf, 1)
}

fn doc_part(term_weight: f64, wdf: u32, doc_len: u32, len_factor: f64) -> f64 {
    Bm25::SUGGEST.doc_part(term_weight, wdf, doc_len, len_factor)
}

/// Xapian's `should_stem`: only terms starting with a letter are stemmed.
fn should_stem(term: &str) -> bool {
    term.chars().next().is_some_and(|c| {
        matches!(
            get_general_category(c),
            Cat::LowercaseLetter | Cat::TitlecaseLetter | Cat::ModifierLetter | Cat::OtherLetter
        )
    })
}

/// `Xapian::QueryParser::STEM_SOME` term for a query word.
fn stem_some(analyzer: &Analyzer, word: &str) -> String {
    if analyzer.algorithm().is_some() && should_stem(word) {
        format!("Z{}", analyzer.stem(word))
    } else {
        word.to_string()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Suggestion {
    pub docid: u32,
    pub weight: f64,
    /// Original title (value slot `title`).
    pub title: String,
    /// Document data, i.e. the entry's full path (`C/…`).
    pub path: String,
    /// Redirect target (value slot `targetPath`), when the index stores one.
    pub target_path: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct SuggestionResults {
    pub hits: Vec<Suggestion>,
    /// Matching documents before collapsing redirects onto their targets.
    pub total: u32,
}

/// Merged posting stream over the expansions of a wildcard, weighted as one synonym.
struct Union<'a> {
    lists: Vec<PostList<'a>>,
    heap: BinaryHeap<std::cmp::Reverse<(u32, usize)>>,
    /// Lists positioned on the current docid (taken out of the heap until advanced).
    members: Vec<usize>,
    docid: u32,
    wdf: u32,
    at_end: bool,
}

impl<'a> Union<'a> {
    fn new(lists: Vec<PostList<'a>>) -> Self {
        let mut u = Self {
            heap: BinaryHeap::new(),
            lists,
            members: Vec::new(),
            docid: 0,
            wdf: 0,
            at_end: true,
        };
        for (i, l) in u.lists.iter().enumerate() {
            if !l.at_end() {
                u.heap.push(std::cmp::Reverse((l.docid(), i)));
            }
        }
        u.settle();
        u
    }

    /// Position on the smallest current docid, summing the wdf of every list at it.
    fn settle(&mut self) {
        let Some(std::cmp::Reverse((did, _))) = self.heap.peek().copied() else {
            self.at_end = true;
            return;
        };
        self.at_end = false;
        self.docid = did;
        self.wdf = 0;
        self.members.clear();
        while let Some(std::cmp::Reverse((d, i))) = self.heap.peek().copied() {
            if d != did {
                break;
            }
            self.heap.pop();
            self.wdf = self.wdf.saturating_add(self.lists[i].wdf());
            // kept out of the heap until advanced
            self.members.push(i);
        }
    }
}

impl Union<'_> {
    fn skip_to(&mut self, target: u32) -> Result<bool> {
        if self.at_end {
            return Ok(false);
        }
        if self.docid >= target {
            return Ok(true);
        }
        for &i in &self.members {
            if self.lists[i].skip_to(target)? {
                self.heap
                    .push(std::cmp::Reverse((self.lists[i].docid(), i)));
            }
        }
        self.members.clear();
        // lists still in the heap may also be below the target; the heap is ordered by
        // docid, so only the ones at the top need advancing
        while let Some(std::cmp::Reverse((d, i))) = self.heap.peek().copied() {
            if d >= target {
                break;
            }
            self.heap.pop();
            if self.lists[i].skip_to(target)? {
                self.heap
                    .push(std::cmp::Reverse((self.lists[i].docid(), i)));
            }
        }
        self.settle();
        Ok(!self.at_end)
    }
}

/// `PhrasePostList::test_doc` over already-decoded position lists.
fn phrase_matches(poslists: &[Vec<u32>], window: u32) -> bool {
    let n = poslists.len();
    if n == 0 || poslists[0].is_empty() {
        return false;
    }
    let window = u64::from(window);
    let mut idx0 = 0usize;
    loop {
        let base = u64::from(poslists[0][idx0]);
        let mut pos = poslists[0][idx0];
        let mut i = 0usize;
        let b;
        loop {
            i += 1;
            if i == n {
                return true;
            }
            let Some(&p) = poslists[i].iter().find(|&&p| p > pos) else {
                return false;
            };
            pos = p;
            let projected = u64::from(pos) + (n - i) as u64;
            if projected - base > window {
                b = projected;
                break;
            }
        }
        let Ok(target) = u32::try_from(b - window) else {
            return false;
        };
        match poslists[0].iter().position(|&p| p >= target) {
            Some(j) if j > idx0 => idx0 = j,
            Some(j) => idx0 = j + 1,
            None => return false,
        }
        if idx0 >= poslists[0].len() {
            return false;
        }
    }
}

struct Scored {
    docid: u32,
    weight: f64,
}

/// A hit that made it into the ranking, before its document data is read.
struct Picked {
    docid: u32,
    weight: f64,
    title: Vec<u8>,
    target: Option<Vec<u8>>,
}

/// Candidate stream and base score for libzim's `xquery` (fixed stems intersected with
/// the partial-word branch).
struct XQuery<'a> {
    fixed: Vec<(PostList<'a>, f64)>,
    synonym: Option<(Union<'a>, f64)>,
    alt: Option<(PostList<'a>, f64)>,
    prev: Option<u32>,
}

impl<'a> XQuery<'a> {
    fn open(
        db: &GlassDb<'a>,
        analyzer: &Analyzer,
        words: &[String],
        partial: bool,
        n_docs: u32,
    ) -> Result<Option<Self>> {
        let (fixed_words, partial_word) = if partial {
            (&words[..words.len() - 1], Some(&words[words.len() - 1]))
        } else {
            (words, None)
        };
        let mut fixed: Vec<(PostList<'a>, f64)> = Vec::new();
        for w in fixed_words {
            let term = stem_some(analyzer, w);
            let Some(pl) = db.postlist(&term)? else {
                return Ok(None);
            };
            let weight = term_weight(n_docs, pl.term_freq());
            fixed.push((pl, weight));
        }
        fixed.sort_by_key(|(pl, _)| pl.term_freq());

        let mut synonym: Option<(Union<'a>, f64)> = None;
        let mut alt: Option<(PostList<'a>, f64)> = None;
        if let Some(p) = partial_word {
            let expansions = db.top_terms(p.as_bytes(), MAX_PARTIAL_EXPANSION)?;
            if !expansions.is_empty() {
                let freqs: Vec<u32> = expansions.iter().map(|e| e.term_freq).collect();
                let est = or_termfreq_estimate(&freqs, n_docs);
                let mut lists = Vec::with_capacity(expansions.len());
                for e in &expansions {
                    if let Some(pl) = db.postlist_bytes(&e.term)? {
                        lists.push(pl);
                    }
                }
                synonym = Some((Union::new(lists), term_weight(n_docs, est)));
            }
            let stem = stem_some(analyzer, p);
            if let Some(pl) = db.postlist(&stem)? {
                let weight = term_weight(n_docs, pl.term_freq());
                alt = Some((pl, weight));
            }
            if synonym.is_none() && alt.is_none() {
                return Ok(None);
            }
        }
        Ok(Some(Self {
            fixed,
            synonym,
            alt,
            prev: None,
        }))
    }

    fn next_doc(&mut self) -> Result<Option<u32>> {
        let Some(mut target) = self.prev.map_or(Some(1), |p| p.checked_add(1)) else {
            return Ok(None);
        };
        let has_fixed = !self.fixed.is_empty();
        'outer: loop {
            if has_fixed {
                let mut i = 0;
                while i < self.fixed.len() {
                    if !self.fixed[i].0.skip_to(target)? {
                        return Ok(None);
                    }
                    let d = self.fixed[i].0.docid();
                    if d != target {
                        target = d;
                        i = 0;
                        continue;
                    }
                    i += 1;
                }
            }
            if self.synonym.is_some() || self.alt.is_some() {
                let mut branch_min: Option<u32> = None;
                if let Some((u, _)) = self.synonym.as_mut()
                    && u.skip_to(target)?
                {
                    branch_min = Some(u.docid);
                }
                if let Some((pl, _)) = self.alt.as_mut()
                    && pl.skip_to(target)?
                {
                    branch_min = Some(branch_min.map_or(pl.docid(), |m| m.min(pl.docid())));
                }
                match branch_min {
                    None => return Ok(None),
                    Some(d) if d == target => {}
                    Some(d) => {
                        target = d;
                        if has_fixed {
                            continue 'outer;
                        }
                    }
                }
            } else if !has_fixed {
                return Ok(None);
            }
            self.prev = Some(target);
            return Ok(Some(target));
        }
    }

    fn score(&self, did: u32, len: u32, len_factor: f64) -> f64 {
        let mut weight = 0.0;
        for (pl, w) in &self.fixed {
            weight += doc_part(*w, pl.wdf(), len, len_factor);
        }
        if let Some((u, w)) = &self.synonym
            && !u.at_end
            && u.docid == did
        {
            weight += doc_part(*w, u.wdf.min(len), len, len_factor);
        }
        if let Some((pl, w)) = &self.alt
            && !pl.at_end()
            && pl.docid() == did
        {
            weight += doc_part(*w, pl.wdf(), len, len_factor);
        }
        weight
    }
}

struct PhraseWord<'a> {
    pl: PostList<'a>,
    weight: f64,
    positions: PositionReader<'a>,
}

/// Evaluates the unstemmed phrase and anchored-phrase boosts for each candidate.
struct PhraseScorer<'a> {
    words: Vec<PhraseWord<'a>>,
    anchor: Option<(f64, PositionReader<'a>)>,
    wdfs: Vec<u32>,
    /// Position lists reused across candidates; slot 0 is reserved for `ANCHOR_TERM`.
    poslists: Vec<Vec<u32>>,
}

impl<'a> PhraseScorer<'a> {
    fn open(db: &GlassDb<'a>, words: &[String], n_docs: u32) -> Result<Option<Self>> {
        let mut phrase_words: Vec<PhraseWord<'a>> = Vec::with_capacity(words.len());
        for w in words {
            let Some(pl) = db.postlist(w)? else {
                return Ok(None);
            };
            let weight = term_weight(n_docs, pl.term_freq());
            phrase_words.push(PhraseWord {
                pl,
                weight,
                positions: db.position_reader(w),
            });
        }
        let anchor = db.postlist(ANCHOR_TERM)?.map(|pl| {
            (
                term_weight(n_docs, pl.term_freq()),
                db.position_reader(ANCHOR_TERM),
            )
        });
        Ok(Some(Self {
            wdfs: Vec::with_capacity(phrase_words.len()),
            poslists: vec![Vec::new(); words.len() + 1],
            words: phrase_words,
            anchor,
        }))
    }

    fn add_boost(&mut self, did: u32, len: u32, len_factor: f64, weight: &mut f64) -> Result<()> {
        self.wdfs.clear();
        for pw in &mut self.words {
            if pw.pl.jump_to(did)? {
                self.wdfs.push(pw.pl.wdf());
            } else {
                return Ok(());
            }
        }
        for (pw, list) in self.words.iter_mut().zip(&mut self.poslists[1..]) {
            if !pw.positions.get_into(did, list)? || list.is_empty() {
                return Ok(());
            }
        }
        let n = self.words.len() as u32;
        if !phrase_matches(&self.poslists[1..], n) {
            return Ok(());
        }
        let phrase_weight: f64 = self
            .words
            .iter()
            .zip(&self.wdfs)
            .map(|(pw, &wdf)| doc_part(pw.weight, wdf, len, len_factor))
            .sum();
        *weight += phrase_weight;
        // Anchored phrase requires the same words consecutively right after ANCHOR_TERM
        // (window = n + 1), which is impossible if phrase failed.
        if let Some((aw, ap)) = self.anchor.as_mut()
            && ap.get_into(did, &mut self.poslists[0])?
            && phrase_matches(&self.poslists, n + 1)
        {
            *weight += phrase_weight + doc_part(*aw, 1, len, len_factor);
        }
        Ok(())
    }
}

/// Sort candidates by weight then title, collapse redirects on `targetPath`, and load
/// document data only for the requested `offset..offset + limit` window.
fn rank_and_collapse(
    db: &GlassDb<'_>,
    mut matches: Vec<Scored>,
    offset: usize,
    limit: usize,
) -> Result<SuggestionResults> {
    let total = matches.len() as u32;
    matches.sort_by(|a, b| b.weight.total_cmp(&a.weight).then(a.docid.cmp(&b.docid)));
    // one metadata read for both slots
    let slots = db.valuesmap()?;
    let mut titles = db.value_reader(slots.get("title").copied().unwrap_or(0));
    let mut targets = slots.get("targetPath").map(|&slot| db.value_reader(slot));
    let want = offset.saturating_add(limit);
    let mut picked: Vec<Picked> = Vec::new();
    let mut group: Vec<Picked> = Vec::new();
    let mut seen: HashSet<Vec<u8>> = HashSet::new();
    let mut i = 0usize;
    while i < matches.len() && picked.len() < want {
        let mut j = i + 1;
        while j < matches.len() && matches[j].weight.to_bits() == matches[i].weight.to_bits() {
            j += 1;
        }
        // within a tie group the candidates are in docid order, which is the order the
        // value readers are cheap in; the group is put in title order afterwards
        group.clear();
        for m in &matches[i..j] {
            group.push(Picked {
                docid: m.docid,
                weight: m.weight,
                title: titles.get(m.docid)?.map_or_default(<[u8]>::to_vec),
                target: match targets.as_mut() {
                    Some(reader) => reader.get(m.docid)?.map(<[u8]>::to_vec),
                    None => None,
                },
            });
        }
        group.sort_by(|a, b| a.title.cmp(&b.title).then(a.docid.cmp(&b.docid)));
        for p in group.drain(..) {
            if picked.len() >= want {
                break;
            }
            if let Some(t) = &p.target
                && !t.is_empty()
                && !seen.insert(t.clone())
            {
                continue;
            }
            picked.push(p);
        }
        i = j;
    }
    let hits = picked
        .into_iter()
        .skip(offset)
        .take(limit)
        .map(|p| {
            Ok(Suggestion {
                docid: p.docid,
                weight: p.weight,
                title: String::from_utf8_lossy(&p.title).into_owned(),
                path: db.docdata_string(p.docid)?.unwrap_or_default(),
                target_path: p.target.map(|t| String::from_utf8_lossy(&t).into_owned()),
            })
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(SuggestionResults { hits, total })
}

/// libzim-compatible title suggestions for `text`.
pub fn suggest(
    db: &GlassDb<'_>,
    analyzer: &Analyzer,
    text: &str,
    offset: usize,
    limit: usize,
) -> Result<SuggestionResults> {
    let n_docs = db.doc_count();
    let avg = db.avg_doclen();
    let len_factor = if avg > 0.0 { 1.0 / avg } else { 0.0 };
    let query = Analyzer::remove_accents(text);
    let words = analyzer.tokenize(&query);
    if words.is_empty() {
        return Ok(SuggestionResults::default());
    }
    let partial = query.chars().last().is_some_and(is_wordchar);
    let Some(mut xquery) = XQuery::open(db, analyzer, &words, partial, n_docs)? else {
        return Ok(SuggestionResults::default());
    };
    let mut phrase = PhraseScorer::open(db, &words, n_docs)?;
    let mut doclens = db
        .doc_lengths()?
        .ok_or_else(|| Error::corrupt("title index has no document lengths"))?;
    let mut matches: Vec<Scored> = Vec::new();
    while let Some(did) = xquery.next_doc()? {
        let len = if doclens.jump_to(did)? {
            doclens.wdf()
        } else {
            0
        };
        let mut weight = xquery.score(did, len, len_factor);
        if let Some(phrase) = phrase.as_mut() {
            phrase.add_boost(did, len, len_factor, &mut weight)?;
        }
        matches.push(Scored { docid: did, weight });
    }
    rank_and_collapse(db, matches, offset, limit)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phrase_matching() {
        assert!(phrase_matches(&[vec![1], vec![2]], 2));
        assert!(phrase_matches(&[vec![5, 9], vec![10]], 2));
        assert!(!phrase_matches(&[vec![1], vec![3]], 2), "gap of one");
        assert!(
            phrase_matches(&[vec![1], vec![3]], 3),
            "allowed with a wider window"
        );
        assert!(!phrase_matches(&[vec![2], vec![1]], 2), "order matters");
        assert!(phrase_matches(&[vec![1], vec![2], vec![3]], 3));
        assert!(!phrase_matches(&[vec![1], vec![2], vec![5]], 3));
        assert!(phrase_matches(&[vec![1, 7], vec![8], vec![9]], 3));
        assert!(!phrase_matches(&[vec![], vec![1]], 2));
        assert!(phrase_matches(&[vec![4]], 1), "single term");
    }

    #[test]
    fn phrase_matching_survives_positions_near_the_limit() {
        // positions come from the file, so a hostile index can put them anywhere
        let max = u32::MAX;
        assert!(phrase_matches(&[vec![max - 1], vec![max]], 2));
        assert!(phrase_matches(
            &[vec![max - 2], vec![max - 1], vec![max]],
            3
        ));
        assert!(
            !phrase_matches(&[vec![max - 2], vec![max - 1], vec![max]], 2),
            "3 words cannot fit in a window of 2 even near u32::MAX"
        );
        assert!(!phrase_matches(&[vec![0], vec![max]], 2));
        assert!(!phrase_matches(&[vec![max], vec![max]], 2), "same position");
    }

    #[test]
    fn synonym_estimate() {
        assert_eq!(or_termfreq_estimate(&[], 100), 0);
        assert_eq!(or_termfreq_estimate(&[10], 0), 0);
        assert_eq!(or_termfreq_estimate(&[10], 100), 10);
        // 10 + 20 - 10*20/100 = 28
        assert_eq!(or_termfreq_estimate(&[10, 20], 100), 28);
        // merges the two smallest first: (5,10)->14.5->15 (rounded), then (15,20)->32
        assert_eq!(or_termfreq_estimate(&[20, 5, 10], 100), 32);
    }

    #[test]
    fn stemming_rules() {
        let a = Analyzer::new(Some("eng"));
        assert_eq!(stem_some(&a, "running"), "Zrun");
        assert_eq!(
            stem_some(&a, "42nd"),
            "42nd",
            "digit-initial terms are not stemmed"
        );
        assert!(!should_stem("0posanchor"));
        let none = Analyzer::new(None);
        assert_eq!(stem_some(&none, "running"), "running");
    }
}
