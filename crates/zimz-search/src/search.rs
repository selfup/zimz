// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Regis Boudinot

//! Federated search: fan out to every selected archive, fuse the rankings, fall back
//! to OR when AND is too strict, then compute snippets for the requested page only.

use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::time::Instant;

use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use zimz_glass::Analyzer;
use zimz_glass::search::{Exactness, Op, Query};

use crate::catalog::Mode;
use crate::fusion::{Fused, fuse};
use crate::library::{Library, Slot};
use crate::{Error, Result};

/// Which tier to use per archive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub enum ModeSelect {
    /// Full-text index when present, else the title index, else the title listing.
    #[default]
    Auto,
    Fulltext,
    Title,
    Listing,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct SearchRequest {
    /// Words to search for (all must match, stemmed). Quote a phrase (`"borrow checker"`)
    /// to require those words in that order; phrases are verified in the article text.
    /// No boolean operators or wildcards.
    pub query: String,
    /// Limit to these archives: names from `list_archives`, uuids, file stems or globs
    /// such as `devdocs_*`. Empty = every archive. Narrowing is faster and keeps large
    /// encyclopedias from swamping technical sources.
    #[serde(default)]
    pub archives: Vec<String>,
    /// Only archives in this ISO 639-3 language, e.g. `eng` or `fra` (see `list_archives`).
    /// Combined with `archives` and `category` (all must match).
    #[serde(default)]
    pub language: Option<String>,
    /// Only archives of this category, e.g. `wikipedia`, `devdocs`, `gutenberg`.
    #[serde(default)]
    pub category: Option<String>,
    /// Index to use: `auto` (default) picks the best per archive (full-text, then title
    /// index, then title listing). Rarely needs changing.
    #[serde(default)]
    pub mode: ModeSelect,
    /// Hits per page.
    #[serde(default = "default_limit")]
    #[cfg_attr(feature = "schema", schemars(range(min = 1, max = 50)))]
    pub limit: usize,
    /// `next_cursor` from the previous response to fetch the next page. Repeat `query`,
    /// `archives`, `language`, `category`, `mode`, `or_fallback` and `min_score` unchanged (`limit` and
    /// `snippet_chars` may change), or omit the cursor to start over.
    #[serde(default)]
    pub cursor: Option<String>,
    /// Maximum characters per snippet; 0 disables snippets (cheapest).
    #[serde(default = "default_snippet_chars")]
    #[cfg_attr(feature = "schema", schemars(range(min = 0, max = 2000)))]
    pub snippet_chars: usize,
    /// Drop hits whose normalised score (1.0 = best hit) is below this; 0.3 is typical.
    #[serde(default)]
    #[cfg_attr(feature = "schema", schemars(range(min = 0.0, max = 1.0)))]
    pub min_score: Option<f64>,
    /// When an AND query fills less than a page, add OR matches after the AND hits,
    /// flagged `partial`. Set false for strict AND.
    #[serde(default = "default_true")]
    pub or_fallback: bool,
}

fn default_limit() -> usize {
    10
}
fn default_snippet_chars() -> usize {
    300
}
fn default_true() -> bool {
    true
}

impl Default for SearchRequest {
    fn default() -> Self {
        Self {
            query: String::new(),
            archives: Vec::new(),
            language: None,
            category: None,
            mode: ModeSelect::Auto,
            limit: default_limit(),
            cursor: None,
            snippet_chars: default_snippet_chars(),
            min_score: None,
            or_fallback: true,
        }
    }
}

impl SearchRequest {
    pub fn new(query: impl Into<String>) -> Self {
        Self {
            query: query.into(),
            ..Self::default()
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct SearchHit {
    /// 1-based position across the whole result list.
    pub rank: usize,
    pub archive: String,
    /// Path to pass to `read_article` (canonical, redirects resolved when known).
    pub path: String,
    pub title: String,
    /// `zim://archive/path`.
    pub uri: String,
    /// Fused score normalised so the best hit is 1.0.
    pub score: f64,
    /// Xapian's relevance percentage within the archive (100 = best in that archive).
    pub percent: u8,
    pub mode: Mode,
    /// Best window of the article text around the query terms (`**term**` marks
    /// matches), when requested and extractable.
    pub snippet: Option<String>,
    pub word_count: Option<u32>,
    /// True when the hit matched only some of the query terms (OR fallback).
    pub partial: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct SearchResponse {
    pub query: String,
    pub hits: Vec<SearchHit>,
    /// Sum of per-archive match counts (before fusion and de-duplication).
    pub total_estimate: u64,
    /// Pass back as `cursor` to get the next page; absent on the last page.
    pub next_cursor: Option<String>,
    /// Quoted phrases that every hit was verified to contain.
    pub phrases: Vec<String>,
    /// OR matches were appended because AND matched fewer than a page.
    pub fallback_used: bool,
    /// Number of archives that were searched (see `list_archives` for names).
    pub archives_searched: usize,
    /// Archives that were selected but skipped (no usable index) or failed.
    pub warnings: Vec<String>,
    pub elapsed_ms: u64,
}

/// One per-archive result before fusion.
#[derive(Debug, Clone)]
pub(crate) struct Candidate {
    pub path: String,
    pub title: String,
    pub percent: u8,
    pub word_count: Option<u32>,
    /// 1.0 exact title match, 0.5 all query stems in the title, else 0.
    pub title_boost: f64,
    /// Raw BM25 weight (full-text mode) used to compare hits across archives.
    pub weight: f64,
    /// Match strength relative to the best hit of the whole federation, 0..=1.
    pub strength: f64,
}

#[derive(Debug)]
pub(crate) struct ArchiveRun {
    pub slot: usize,
    pub mode: Mode,
    pub total: u64,
    pub candidates: Vec<Candidate>,
}

/// Split `"quoted phrases"` out of a query: words outside quotes (plus any single-word
/// quoted tokens) and the multi-word phrases. Straight and curly quotes are accepted; an
/// unbalanced quote is ignored.
pub(crate) fn split_phrases_parts(text: &str) -> (String, Vec<String>) {
    const QUOTES: [char; 4] = ['"', '\u{201c}', '\u{201d}', '\u{201e}'];
    let mut phrases = Vec::new();
    let mut outside = String::new();
    let mut rest = text;
    while let Some(start) = rest.find(QUOTES) {
        outside.push_str(&rest[..start]);
        let after = &rest[start + rest[start..].chars().next().map_or(1, char::len_utf8)..];
        let Some(end) = after.find(QUOTES) else {
            outside.push(' ');
            outside.push_str(after);
            rest = "";
            break;
        };
        let phrase = after[..end].trim();
        if !phrase.is_empty() {
            if phrase.split_whitespace().count() >= 2 {
                phrases.push(phrase.split_whitespace().collect::<Vec<_>>().join(" "));
                outside.push(' ');
            } else {
                outside.push(' ');
                outside.push_str(phrase);
                outside.push(' ');
            }
        }
        rest = &after[end + after[end..].chars().next().map_or(1, char::len_utf8)..];
    }
    outside.push_str(rest);
    (
        outside.split_whitespace().collect::<Vec<_>>().join(" "),
        phrases,
    )
}

/// Split `"quoted phrases"` out of a query: the plain text (quotes removed, every word
/// kept for the term query) and the phrases of two or more words.
pub(crate) fn split_phrases(text: &str) -> (String, Vec<String>) {
    const QUOTES: [char; 4] = ['"', '\u{201c}', '\u{201d}', '\u{201e}'];
    let mut phrases = Vec::new();
    let mut plain = String::new();
    let mut rest = text;
    while let Some(start) = rest.find(QUOTES) {
        plain.push_str(&rest[..start]);
        let after = &rest[start + rest[start..].chars().next().map_or(1, char::len_utf8)..];
        let Some(end) = after.find(QUOTES) else {
            plain.push(' ');
            plain.push_str(after);
            rest = "";
            break;
        };
        let phrase = after[..end].trim();
        if !phrase.is_empty() {
            plain.push(' ');
            plain.push_str(phrase);
            plain.push(' ');
            if phrase.split_whitespace().count() >= 2 {
                phrases.push(phrase.split_whitespace().collect::<Vec<_>>().join(" "));
            }
        }
        rest = &after[end + after[end..].chars().next().map_or(1, char::len_utf8)..];
    }
    plain.push_str(rest);
    (
        plain.split_whitespace().collect::<Vec<_>>().join(" "),
        phrases,
    )
}

/// Maps stemmed words to their query-term index (`0..distinct_stems`).
pub(crate) struct StemMatcher<'a> {
    analyzer: &'a Analyzer,
    stems: HashMap<String, usize>,
}

impl<'a> StemMatcher<'a> {
    pub fn new(analyzer: &'a Analyzer, query: &str) -> Self {
        let mut stems = HashMap::new();
        for stem in analyzer.terms(query) {
            let next = stems.len();
            stems.entry(stem).or_insert(next);
        }
        Self { analyzer, stems }
    }

    pub fn match_word(&self, word: &str) -> Option<usize> {
        let s = self.analyzer.terms(word);
        s.first().and_then(|w| self.stems.get(w).copied())
    }

    pub fn matched_terms(&self, text: &str) -> HashSet<usize> {
        text.split(|c: char| !(c.is_alphanumeric() || c == '_' || c == '\''))
            .filter(|word| !word.is_empty())
            .filter_map(|word| self.match_word(word))
            .collect()
    }
}

/// Does the stem sequence `tokens` contain `phrase` as consecutive stems?
pub(crate) fn contains_phrase(tokens: &[String], phrase: &[String]) -> bool {
    phrase.is_empty() || tokens.windows(phrase.len()).any(|w| w == phrase)
}

/// Collapse whitespace, lowercase, strip accents: the key used for exact title matches.
pub(crate) fn normalise(text: &str) -> String {
    Analyzer::remove_accents(text)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

pub(crate) fn title_boost(
    analyzer: &Analyzer,
    query_norm: &str,
    query_stems: &[String],
    title: &str,
) -> f64 {
    if query_norm.is_empty() {
        return 0.0;
    }
    if normalise(title) == query_norm {
        return 1.0;
    }
    if query_stems.is_empty() {
        return 0.0;
    }
    let title_stems = analyzer.terms(title);
    if query_stems.iter().all(|q| title_stems.contains(q)) {
        0.5
    } else {
        0.0
    }
}

#[allow(clippy::cast_sign_loss)]
fn percent_of(weight: f64, best: f64) -> u8 {
    if best <= 0.0 || weight <= 0.0 {
        return 0;
    }
    ((weight / best) * 100.0).clamp(1.0, 100.0) as u8
}

/// Run one archive with one operator. Errors are turned into a warning by the caller.
pub(crate) fn run_archive(
    slot: &Slot,
    mode: Mode,
    query: &str,
    op: Op,
    depth: usize,
) -> Result<ArchiveRun> {
    let analyzer = slot.analyzer();
    let q_norm = normalise(query);
    let q_stems = analyzer.terms(query);
    let boost = |title: &str| title_boost(analyzer, &q_norm, &q_stems, title);
    let (total, candidates) = match mode {
        Mode::Fulltext => slot
            .with_fulltext(|db, ix| {
                let q = Query::parse(analyzer, query, op);
                if q.is_empty() {
                    return Ok((0, Vec::new()));
                }
                // only the top `depth` hits and an estimate of the count are used, so
                // an OR run may skip the documents that cannot reach them
                let exactness = match op {
                    Op::Or => Exactness::Estimate,
                    Op::And => Exactness::Exact,
                };
                let res = zimz_glass::search::search_with(db, &q, 0, depth, exactness)?;
                let mut out = Vec::with_capacity(res.hits.len());
                for h in &res.hits {
                    let data = db.docdata_string(h.docid)?.unwrap_or_default();
                    let path = slot.user_path_from_index(&data);
                    let title = db
                        .value_string(h.docid, ix.title_slot)?
                        .filter(|t| !t.is_empty())
                        .unwrap_or_else(|| path.clone());
                    let word_count = ix
                        .wordcount_slot
                        .and_then(|s| db.value_string(h.docid, s).ok().flatten())
                        .and_then(|v| v.trim().parse().ok());
                    out.push(Candidate {
                        title_boost: boost(&title),
                        path,
                        title,
                        percent: h.percent,
                        word_count,
                        weight: h.weight,
                        strength: 0.0,
                    });
                }
                Ok((u64::from(res.total), out))
            })?
            .unwrap_or((0, Vec::new())),
        Mode::Title => {
            slot.search_title_index(query, depth)?
                .map_or((0, Vec::new()), |(total, hits)| {
                    let best = hits.first().map_or(0.0, |h| h.weight);
                    let out = hits
                        .into_iter()
                        .map(|c| {
                            let percent = percent_of(c.weight, best);
                            Candidate {
                                title_boost: c.title_boost,
                                path: c.path,
                                title: c.title,
                                percent,
                                word_count: None,
                                weight: 0.0,
                                // title-index hits: half strength, scaled by rank within
                                // the archive (their BM25 is not comparable to full text)
                                strength: 0.5 * f64::from(percent) / 100.0,
                            }
                        })
                        .collect();
                    (total, out)
                })
        }
        Mode::Listing => {
            let (total, hits) = slot.scan_title_listing(query, depth)?;
            let out = hits
                .into_iter()
                .map(|c| Candidate {
                    title_boost: c.title_boost,
                    path: c.path,
                    title: c.title,
                    percent: 100,
                    word_count: None,
                    weight: 0.0,
                    strength: 0.25,
                })
                .collect();
            (total, out)
        }
    };
    Ok(ArchiveRun {
        slot: 0,
        mode,
        total,
        candidates,
    })
}

fn cursor_hash(req: &SearchRequest) -> u64 {
    let norm_opt = |s: Option<&str>| {
        s.map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_lowercase)
    };
    let mut h = std::collections::hash_map::DefaultHasher::new();
    req.query.trim().hash(&mut h);
    let mut archives = req.archives.clone();
    archives.sort();
    archives.hash(&mut h);
    norm_opt(req.language.as_deref()).hash(&mut h);
    norm_opt(req.category.as_deref()).hash(&mut h);
    (req.mode as u8).hash(&mut h);
    req.or_fallback.hash(&mut h);
    req.min_score.map(f64::to_bits).hash(&mut h);
    h.finish()
}

pub(crate) fn encode_cursor(hash: u64, offset: usize) -> String {
    format!("{hash:016x}:{offset}")
}

pub(crate) fn decode_cursor(cursor: &str, hash: u64) -> Result<usize> {
    let (h, off) = cursor.trim().split_once(':').ok_or(Error::BadCursor)?;
    let h = u64::from_str_radix(h, 16).map_err(|_| Error::BadCursor)?;
    if h != hash {
        return Err(Error::BadCursor);
    }
    off.parse().map_err(|_| Error::BadCursor)
}

struct CandRef {
    run: usize,
    idx: usize,
}

/// Fused, page-sliced hits before snippets.
struct Ranked {
    run: usize,
    idx: usize,
    score: f64,
    partial: bool,
}

/// Weight of the match-strength term in the fused score, in rank-1 units: a hit with
/// the strongest BM25 weight of the whole federation gets three quarters of a rank-1
/// vote on top of its rank, so a rank-1 hit from an archive that matched weakly does
/// not tie with a rank-1 hit that matched strongly.
const STRENGTH_WEIGHT: f64 = 0.75;

/// Fill `strength` from the raw BM25 weights: relative to the largest weight across
/// all full-text runs. Title/listing candidates keep the constants set when built.
fn assign_strength(runs: &mut [ArchiveRun]) {
    let max = runs
        .iter()
        .filter(|r| r.mode == Mode::Fulltext)
        .flat_map(|r| r.candidates.iter().map(|c| c.weight))
        .fold(0.0_f64, f64::max);
    if max <= 0.0 {
        return;
    }
    for r in runs.iter_mut().filter(|r| r.mode == Mode::Fulltext) {
        for c in &mut r.candidates {
            c.strength = (c.weight / max).clamp(0.0, 1.0);
        }
    }
}

fn fuse_runs(runs: &[ArchiveRun], library: &Library) -> Vec<Fused<CandRef>> {
    let lists: Vec<(f64, Vec<CandRef>)> = runs
        .iter()
        .enumerate()
        .map(|(run, r)| {
            let weight = library.slots()[r.slot].info.priority;
            let items = (0..r.candidates.len())
                .map(|idx| CandRef { run, idx })
                .collect();
            (weight, items)
        })
        .collect();
    fuse(lists, |c| {
        let cand = &runs[c.run].candidates[c.idx];
        cand.title_boost + STRENGTH_WEIGHT * cand.strength
    })
}

struct RunSet {
    and: Vec<ArchiveRun>,
    or: Vec<ArchiveRun>,
}

impl RunSet {
    fn get(&self, r: &Ranked) -> (&ArchiveRun, &Candidate) {
        let runs = if r.partial { &self.or } else { &self.and };
        let run = &runs[r.run];
        (run, &run.candidates[r.idx])
    }
}

/// Normalise AND and OR-only fused scores into one ranked list and apply `min_score`.
fn rank_fused(
    fused_and: &[Fused<CandRef>],
    fused_or: &[Fused<CandRef>],
    min_score: Option<f64>,
) -> Vec<Ranked> {
    let and_max = fused_and.first().map_or(0.0, |f| f.score);
    let or_max = fused_or.first().map_or(0.0, |f| f.score);
    let mut ranked: Vec<Ranked> = Vec::with_capacity(fused_and.len() + fused_or.len());
    for f in fused_and {
        ranked.push(Ranked {
            run: f.item.run,
            idx: f.item.idx,
            score: if and_max > 0.0 {
                f.score / and_max
            } else {
                0.0
            },
            partial: false,
        });
    }
    let or_scale = if and_max > 0.0 { 0.5 } else { 1.0 };
    for f in fused_or {
        ranked.push(Ranked {
            run: f.item.run,
            idx: f.item.idx,
            score: if or_max > 0.0 {
                or_scale * f.score / or_max
            } else {
                0.0
            },
            partial: true,
        });
    }
    if let Some(min) = min_score {
        ranked.retain(|r| r.score >= min);
    }
    ranked
}

impl Library {
    fn plan_modes(
        &self,
        selection: &[usize],
        mode: ModeSelect,
    ) -> (Vec<(usize, Mode)>, Vec<String>) {
        let mut plan = Vec::new();
        let mut warnings = Vec::new();
        for &i in selection {
            match self.slots()[i].mode_for(mode) {
                Some(m) => plan.push((i, m)),
                None => warnings.push(format!(
                    "{}: no {} index, skipped",
                    self.slots()[i].name(),
                    match mode {
                        ModeSelect::Auto => "search",
                        ModeSelect::Fulltext => "fulltext",
                        ModeSelect::Title => "title",
                        ModeSelect::Listing => "listing",
                    }
                )),
            }
        }
        (plan, warnings)
    }

    fn execute_runs(
        &self,
        plan: &[(usize, Mode)],
        query: &str,
        op: Op,
        depth: usize,
        only_fulltext: bool,
    ) -> (Vec<ArchiveRun>, Vec<String>) {
        let results: Vec<(usize, Result<ArchiveRun>)> = plan
            .par_iter()
            .filter(|(_, m)| !only_fulltext || *m == Mode::Fulltext)
            .map(|&(i, m)| (i, run_archive(&self.slots()[i], m, query, op, depth)))
            .collect();
        let mut runs = Vec::new();
        let mut warns = Vec::new();
        for (i, r) in results {
            match r {
                Ok(mut run) => {
                    run.slot = i;
                    runs.push(run);
                }
                Err(e) => warns.push(format!("{}: {e}", self.slots()[i].name())),
            }
        }
        (runs, warns)
    }

    fn run_or_fallback(
        &self,
        plan: &[(usize, Mode)],
        and_runs: &[ArchiveRun],
        query: &str,
        depth: usize,
        total_estimate: &mut u64,
        warnings: &mut Vec<String>,
    ) -> (Vec<ArchiveRun>, Vec<Fused<CandRef>>) {
        let (runs, w) = self.execute_runs(plan, query, Op::Or, depth, true);
        warnings.extend(w);
        let seen: HashSet<(usize, &str)> = and_runs
            .iter()
            .flat_map(|r| r.candidates.iter().map(move |c| (r.slot, c.path.as_str())))
            .collect();
        let mut filtered = Vec::new();
        for mut run in runs {
            let and_total = and_runs
                .iter()
                .find(|r| r.slot == run.slot)
                .map_or(0, |r| r.total);
            *total_estimate += run.total.saturating_sub(and_total);
            run.candidates
                .retain(|c| !seen.contains(&(run.slot, c.path.as_str())));
            filtered.push(run);
        }
        assign_strength(&mut filtered);
        let fused_or = fuse_runs(&filtered, self);
        (filtered, fused_or)
    }

    fn materialize_hits(
        &self,
        page: &[&Ranked],
        runs: &RunSet,
        offset: usize,
        query: &str,
        snippet_chars: usize,
    ) -> Vec<SearchHit> {
        page.par_iter()
            .enumerate()
            .map(|(i, r)| {
                let (run, cand) = runs.get(r);
                let slot = &self.slots()[run.slot];
                let (snippet, word_count) = if snippet_chars > 0 {
                    self.snippet(run.slot, &cand.path, query, snippet_chars)
                } else {
                    (None, None)
                };
                // The index stores a normalised (often lowercased) title; show the
                // real one for the hits on this page.
                let title = slot
                    .entry_title(&cand.path)
                    .unwrap_or_else(|| cand.title.clone());
                SearchHit {
                    rank: offset + i + 1,
                    archive: slot.name().to_string(),
                    uri: slot.uri(&cand.path),
                    path: cand.path.clone(),
                    title,
                    score: (r.score * 10_000.0).round() / 10_000.0,
                    percent: cand.percent,
                    mode: run.mode,
                    snippet,
                    word_count: cand.word_count.or(word_count),
                    partial: r.partial,
                }
            })
            .collect()
    }

    /// Federated search over the selected archives.
    pub fn search(&self, req: &SearchRequest) -> Result<SearchResponse> {
        let t0 = Instant::now();
        let (plain, phrases) = split_phrases(req.query.trim());
        let query = plain.as_str();
        if query.is_empty() {
            return Err(Error::Invalid(
                "query is empty; pass the words to search for, e.g. \"photosynthesis\"".into(),
            ));
        }
        if req.min_score.is_some_and(|m| !m.is_finite()) {
            return Err(Error::Invalid(
                "min_score must be a finite number between 0.0 and 1.0".into(),
            ));
        }
        let limit = req.limit.clamp(1, 50);
        let hash = cursor_hash(req);
        let offset = match &req.cursor {
            Some(c) if !c.trim().is_empty() => decode_cursor(c, hash)?,
            _ => 0,
        };
        let selection = self.select_filtered(
            &req.archives,
            req.language.as_deref(),
            req.category.as_deref(),
        )?;
        let depth = (offset + limit).clamp(10, 500);
        let (plan, mut warnings) = self.plan_modes(&selection, req.mode);

        let (mut and_runs, w) = self.execute_runs(&plan, query, Op::And, depth, false);
        warnings.extend(w);
        assign_strength(&mut and_runs);
        let archives_searched = and_runs.len();
        let fused_and = fuse_runs(&and_runs, self);
        let mut total_estimate: u64 = and_runs.iter().map(|r| r.total).sum();

        // OR fallback: only meaningful for multi-word queries on full-text archives.
        let multi_word = query.split_whitespace().count() >= 2;
        let (or_runs, fused_or) =
            if req.or_fallback && multi_word && fused_and.len() < offset + limit {
                self.run_or_fallback(
                    &plan,
                    &and_runs,
                    query,
                    depth,
                    &mut total_estimate,
                    &mut warnings,
                )
            } else {
                (Vec::new(), Vec::new())
            };
        let fallback_used = !fused_or.is_empty();

        let ranked = rank_fused(&fused_and, &fused_or, req.min_score);
        let runs = RunSet {
            and: and_runs,
            or: or_runs,
        };

        // The cursor offset indexes the fused list; with phrases, a page holds the
        // verified candidates found from that offset on.
        let (page, next_offset) = if phrases.is_empty() {
            let end = (offset + limit).min(ranked.len());
            let page: Vec<&Ranked> = ranked
                .get(offset..end)
                .map_or_default(|s| s.iter().collect());
            (page, (ranked.len() > end).then_some(end))
        } else {
            self.verified_page(&ranked, offset, limit, &phrases, &runs, &mut warnings)
        };
        let next_cursor = next_offset.map(|o| encode_cursor(hash, o));
        let hits = self.materialize_hits(&page, &runs, offset, query, req.snippet_chars);

        Ok(SearchResponse {
            query: req.query.trim().to_string(),
            hits,
            total_estimate,
            next_cursor,
            phrases,
            fallback_used,
            archives_searched,
            warnings,
            elapsed_ms: t0.elapsed().as_millis() as u64,
        })
    }

    /// Walk the fused list from `offset`, verifying candidates against the phrases in
    /// parallel batches, until `limit` hits are found or the examination budget runs
    /// out. Returns the page and the offset to continue from.
    fn verified_page<'r>(
        &self,
        ranked: &'r [Ranked],
        offset: usize,
        limit: usize,
        phrases: &[String],
        runs: &RunSet,
        warnings: &mut Vec<String>,
    ) -> (Vec<&'r Ranked>, Option<usize>) {
        let max_examine = (limit * 10).clamp(20, 200);
        let mut page = Vec::new();
        let mut pos = offset.min(ranked.len());
        let mut examined = 0usize;
        while page.len() < limit && pos < ranked.len() && examined < max_examine {
            let batch_end = (pos + 2 * limit)
                .min(ranked.len())
                .min(pos + (max_examine - examined));
            let verdicts: Vec<bool> = ranked[pos..batch_end]
                .par_iter()
                .map(|r| {
                    let (run, cand) = runs.get(r);
                    self.phrase_hit(run.slot, &cand.path, phrases)
                })
                .collect();
            for (r, ok) in ranked[pos..batch_end].iter().zip(verdicts) {
                pos += 1;
                examined += 1;
                if ok {
                    page.push(r);
                    if page.len() == limit {
                        break;
                    }
                }
            }
        }
        if page.len() < limit && pos < ranked.len() {
            warnings.push(format!(
                "phrase check stopped after {examined} candidates; pass the cursor to continue"
            ));
        }
        (page, (pos < ranked.len()).then_some(pos))
    }

    /// Does the article at `path` contain every phrase (as consecutive stems, in its
    /// title or text)? Unreadable articles do not qualify.
    pub(crate) fn phrase_hit(&self, slot_idx: usize, path: &str, phrases: &[String]) -> bool {
        let slot = &self.slots()[slot_idx];
        let Ok(resolved) = slot.resolve_entry(path) else {
            return false;
        };
        let Ok(doc) = self.document_for_snippet(slot_idx, &resolved.dirent) else {
            return false;
        };
        let analyzer = slot.analyzer();
        let tokens = analyzer.terms(&format!("{}\n{}", doc.title, doc.text));
        phrases.iter().all(|p| {
            let stems = analyzer.terms(p);
            contains_phrase(&tokens, &stems)
        })
    }

    /// Best text window for `query` in the article at `path`, and the article's word
    /// count. Extraction failures yield `(None, None)`: a hit without a snippet is
    /// still a hit.
    pub(crate) fn snippet(
        &self,
        slot_idx: usize,
        path: &str,
        query: &str,
        max_chars: usize,
    ) -> (Option<String>, Option<u32>) {
        let slot = &self.slots()[slot_idx];
        let Ok(resolved) = slot.resolve_entry(path) else {
            return (None, None);
        };
        let Ok(doc) = self.document_for_snippet(slot_idx, &resolved.dirent) else {
            return (None, None);
        };
        let matcher = StemMatcher::new(slot.analyzer(), query);
        let snip = zimz_extract::best_snippet(
            &doc.text,
            |word| matcher.match_word(word),
            max_chars,
            Some(("**", "**")),
        );
        let text = snip.text.split_whitespace().collect::<Vec<_>>().join(" ");
        let word_count = u32::try_from(doc.word_count).ok();
        ((!text.is_empty()).then_some(text), word_count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_round_trip_and_validation() {
        let req = SearchRequest::new("carbon dioxide");
        let h = cursor_hash(&req);
        let c = encode_cursor(h, 20);
        assert_eq!(decode_cursor(&c, h).unwrap(), 20);
        let other = cursor_hash(&SearchRequest::new("methane"));
        assert!(matches!(decode_cursor(&c, other), Err(Error::BadCursor)));
        assert!(matches!(decode_cursor("garbage", h), Err(Error::BadCursor)));
        assert!(matches!(decode_cursor("zz:1", h), Err(Error::BadCursor)));
    }

    #[test]
    fn cursor_ignores_archive_order_but_not_mode() {
        let mut a = SearchRequest::new("x");
        a.archives = vec!["b".into(), "a".into()];
        let mut b = SearchRequest::new("x");
        b.archives = vec!["a".into(), "b".into()];
        assert_eq!(cursor_hash(&a), cursor_hash(&b));
        b.mode = ModeSelect::Title;
        assert_ne!(cursor_hash(&a), cursor_hash(&b));
    }

    #[test]
    fn title_boost_levels() {
        let an = Analyzer::new(Some("eng"));
        let q = normalise("Carbon dioxide");
        let stems = an.terms("Carbon dioxide");
        assert!((title_boost(&an, &q, &stems, "Carbon  Dioxide") - 1.0).abs() < 1e-9);
        assert!((title_boost(&an, &q, &stems, "Carbon dioxide removal") - 0.5).abs() < 1e-9);
        assert!((title_boost(&an, &q, &stems, "Methane") - 0.0).abs() < 1e-9);
        assert!((title_boost(&an, "", &[], "Methane") - 0.0).abs() < 1e-9);
    }

    #[test]
    fn phrases_are_split_and_kept_in_the_term_query() {
        let (plain, phrases) = split_phrases(r#"rust "borrow checker" lifetimes"#);
        assert_eq!(plain, "rust borrow checker lifetimes");
        assert_eq!(phrases, vec!["borrow checker"]);
        let (plain, phrases) = split_phrases("\u{201c}carbon  dioxide\u{201d} \"x\"");
        assert_eq!(plain, "carbon dioxide x");
        assert_eq!(
            phrases,
            vec!["carbon dioxide"],
            "single-word quotes are plain terms"
        );
        let (plain, phrases) = split_phrases(r#"unbalanced "quote here"#);
        assert_eq!(plain, "unbalanced quote here");
        assert_eq!(phrases, [] as [String; 0]);
        let (plain, phrases) = split_phrases("\"\" empty");
        assert_eq!(plain, "empty");
        assert_eq!(phrases, [] as [String; 0]);
    }

    #[test]
    fn phrase_containment_is_consecutive() {
        let t = |s: &str| s.split(' ').map(str::to_string).collect::<Vec<_>>();
        assert!(contains_phrase(&t("a b c d"), &t("b c")));
        assert!(!contains_phrase(&t("a b x c"), &t("b c")));
        assert!(!contains_phrase(&t("b"), &t("b c")));
        assert!(contains_phrase(&t("a"), &[]));
    }

    #[test]
    fn percent_scaling() {
        assert_eq!(percent_of(2.0, 2.0), 100);
        assert_eq!(percent_of(1.0, 2.0), 50);
        assert_eq!(percent_of(0.001, 2.0), 1);
        assert_eq!(percent_of(0.0, 2.0), 0);
        assert_eq!(percent_of(1.0, 0.0), 0);
    }
}
