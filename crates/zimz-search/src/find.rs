// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Regis Boudinot

//! Locate words or a phrase inside one long article and return the passages around them.
//!
//! `read_article` reads a window of a document and `context` picks one passage per
//! article, but neither can answer "where in this 20 MB book does it say X?". This does:
//! it scans the whole Markdown once, finds every occurrence of the query's stems (and of
//! quoted phrases, word for word), scores a window of text around each by the rarity of
//! the distinct terms it holds, and returns the best non-overlapping windows with their
//! section and character offset, so the caller can `read_article` from there.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use zimz_extract::Section;
use zimz_glass::Analyzer;

use crate::article::section_uri;
use crate::library::Library;
use crate::search::split_phrases;
use crate::{Error, Result};

/// Most passages one call returns.
pub const MAX_MATCHES: usize = 20;
/// Smallest and largest passage, in characters.
pub const MIN_CONTEXT_CHARS: usize = 50;
pub const MAX_CONTEXT_CHARS: usize = 2_000;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct FindRequest {
    /// Archive name. Optional when `path` is a `zim://` citation; if both are given they
    /// must name the same archive.
    #[serde(default)]
    pub archive: String,
    /// A `zim://archive/Path` citation, a path such as `Carbon_dioxide`, or an exact
    /// article title: the one document to look in.
    pub path: String,
    /// Words to find (every distinct word counts; the passage with the rarest words
    /// together wins) and/or a "quoted phrase" that must appear word for word.
    pub query: String,
    /// Passages to return (default 5, at most 20), best first.
    #[serde(default = "default_max_matches")]
    #[cfg_attr(feature = "schema", schemars(range(min = 1, max = 20)))]
    pub max_matches: usize,
    /// Characters of text per passage (default 300, 50 to 2000).
    #[serde(default = "default_context_chars")]
    #[cfg_attr(feature = "schema", schemars(range(min = 50, max = 2_000)))]
    pub context_chars: usize,
}

fn default_max_matches() -> usize {
    5
}
fn default_context_chars() -> usize {
    300
}

impl FindRequest {
    pub fn new(
        archive: impl Into<String>,
        path: impl Into<String>,
        query: impl Into<String>,
    ) -> Self {
        Self {
            archive: archive.into(),
            path: path.into(),
            query: query.into(),
            max_matches: default_max_matches(),
            context_chars: default_context_chars(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct FindMatch {
    /// Heading of the section the passage is in (absent: before the first heading).
    pub section: Option<String>,
    /// Citation of the passage: `zim://archive/path#Section`.
    pub uri: String,
    /// Character offset of `text` in the whole article's Markdown: pass it as `offset`
    /// to `read_article` (with the article's own citation, no `#Section`) to read on
    /// from here.
    pub offset: usize,
    /// The passage, as Markdown.
    pub text: String,
    /// Distinct query terms (and phrases) in the passage.
    pub matched_terms: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct FindResponse {
    pub archive: String,
    pub path: String,
    pub title: String,
    /// Citation of the whole article.
    pub uri: String,
    /// Characters in the article's Markdown.
    pub total_chars: usize,
    /// Occurrences of the query terms (and phrases) in the article.
    pub occurrences: usize,
    pub matches: Vec<FindMatch>,
    /// More passages exist beyond `max_matches`: raise it, or narrow the query.
    pub more_available: bool,
}

/// The passages found in one document, before they get citations.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Found {
    pub occurrences: usize,
    pub matches: Vec<RawMatch>,
    pub more_available: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct RawMatch {
    /// Index into the sections, of the one holding the first occurrence in the passage.
    pub section: Option<usize>,
    pub offset: usize,
    pub text: String,
    pub matched_terms: usize,
}

#[derive(Debug, Clone, Copy)]
struct Hit {
    term: usize,
    /// Position of the first word of the occurrence, in characters and bytes.
    char_pos: usize,
    byte_start: usize,
    /// End of the occurrence (a phrase ends at its last word).
    byte_end: usize,
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '\''
}

/// The words of `text` with their positions, skipping the targets of Markdown links
/// (`](zim://…)`), which are addresses, not prose.
fn words(text: &str) -> impl Iterator<Item = (usize, usize, usize)> + '_ {
    let mut chars = text.char_indices().peekable();
    let mut char_pos = 0usize;
    std::iter::from_fn(move || {
        loop {
            let (i, c) = chars.next()?;
            if c == ']' && chars.peek().is_some_and(|&(_, n)| n == '(') {
                // skip to the closing parenthesis of the link target
                char_pos += 1;
                for (_, d) in chars.by_ref() {
                    char_pos += 1;
                    if d == ')' {
                        break;
                    }
                }
                continue;
            }
            if !is_word_char(c) {
                char_pos += 1;
                continue;
            }
            let start = (i, char_pos);
            let mut end = i + c.len_utf8();
            char_pos += 1;
            while let Some(&(j, d)) = chars.peek() {
                if !is_word_char(d) {
                    break;
                }
                end = j + d.len_utf8();
                char_pos += 1;
                chars.next();
            }
            return Some((start.0, end, start.1));
        }
    })
}

/// A query as stems: the distinct plain words, then the phrases (their stems in order).
struct Query {
    vocab: HashMap<String, usize>,
    /// Vocabulary id of each plain term; term `i` is plain term `i`.
    plain: Vec<usize>,
    /// Vocabulary ids of each phrase; term `plain.len() + p` is phrase `p`.
    phrases: Vec<Vec<usize>>,
}

impl Query {
    fn parse(analyzer: &Analyzer, query: &str) -> Result<Self> {
        let (plain_text, phrase_texts) = split_phrases(query);
        let phrase_stems: Vec<String> = phrase_texts
            .iter()
            .flat_map(|p| analyzer.terms(p))
            .collect();
        let mut vocab: HashMap<String, usize> = HashMap::new();
        let mut plain: Vec<usize> = Vec::new();
        for stem in analyzer.terms(&plain_text) {
            if phrase_stems.contains(&stem) {
                continue; // the words of a phrase only count as part of the phrase
            }
            let next = vocab.len();
            let id = *vocab.entry(stem).or_insert(next);
            if !plain.contains(&id) {
                plain.push(id);
            }
        }
        let mut phrases: Vec<Vec<usize>> = Vec::new();
        for text in &phrase_texts {
            let ids: Vec<usize> = analyzer
                .terms(text)
                .into_iter()
                .map(|stem| {
                    let next = vocab.len();
                    *vocab.entry(stem).or_insert(next)
                })
                .collect();
            if ids.len() >= 2 {
                phrases.push(ids);
            }
        }
        if plain.is_empty() && phrases.is_empty() {
            return Err(Error::Invalid(
                "query has no searchable words; pass the words to look for, or a \
                 \"quoted phrase\""
                    .into(),
            ));
        }
        Ok(Self {
            vocab,
            plain,
            phrases,
        })
    }

    fn terms(&self) -> usize {
        self.plain.len() + self.phrases.len()
    }

    fn is_phrase(&self, term: usize) -> bool {
        term >= self.plain.len()
    }

    /// Every occurrence of a term in the document, in order, and the document's word count.
    fn scan(&self, markdown: &str, analyzer: &Analyzer) -> (Vec<Hit>, usize) {
        type Recent = (Option<usize>, usize, usize);
        let longest = self.phrases.iter().map(Vec::len).max().unwrap_or(0);
        let mut hits: Vec<Hit> = Vec::new();
        let mut memo: HashMap<&str, Option<usize>> = HashMap::new();
        let mut recent: std::collections::VecDeque<Recent> =
            std::collections::VecDeque::with_capacity(longest + 1);
        let mut n_words = 0usize;
        for (start, end, char_pos) in words(markdown) {
            n_words += 1;
            let word = &markdown[start..end];
            let id = *memo.entry(word).or_insert_with(|| {
                let stem = analyzer.terms(word).into_iter().next()?;
                self.vocab.get(&stem).copied()
            });
            if let Some(term) = id.and_then(|id| self.plain.iter().position(|&p| p == id)) {
                hits.push(Hit {
                    term,
                    char_pos,
                    byte_start: start,
                    byte_end: end,
                });
            }
            if longest == 0 {
                continue;
            }
            if recent.len() == longest {
                recent.pop_front();
            }
            recent.push_back((id, char_pos, start));
            for (p, ids) in self.phrases.iter().enumerate() {
                if recent.len() < ids.len() {
                    continue;
                }
                let mut tail = recent.iter().skip(recent.len() - ids.len());
                if tail.clone().map(|w| w.0).eq(ids.iter().map(|&i| Some(i))) {
                    let first = tail.next().expect("phrase has words");
                    hits.push(Hit {
                        term: self.plain.len() + p,
                        char_pos: first.1,
                        byte_start: first.2,
                        byte_end: end,
                    });
                }
            }
        }
        hits.sort_by_key(|h| (h.char_pos, h.term));
        (hits, n_words)
    }

    /// The window of `context_chars` characters starting at each hit, best first:
    /// `(score, first hit, end hit, distinct terms)`. A term is worth more the rarer it is
    /// in the document, so a passage with "photosynthesis" beats one with "the". With a
    /// phrase in the query only windows that start at, and hold, a phrase qualify.
    fn windows(
        &self,
        hits: &[Hit],
        n_words: usize,
        context_chars: usize,
    ) -> Vec<(f64, usize, usize, usize)> {
        let n_terms = self.terms();
        let mut count = vec![0usize; n_terms];
        for h in hits {
            count[h.term] += 1;
        }
        #[allow(clippy::cast_precision_loss)]
        let weight: Vec<f64> = count
            .iter()
            .map(|&c| ((n_words as f64 + 1.0) / (c as f64 + 0.5)).ln().max(0.1))
            .collect();
        let needs_phrase = !self.phrases.is_empty();

        let mut windows = Vec::new();
        let mut in_window = vec![0usize; n_terms];
        let (mut score, mut distinct, mut phrase_hits, mut j) = (0.0f64, 0usize, 0usize, 0usize);
        for i in 0..hits.len() {
            while j < hits.len() && hits[j].char_pos < hits[i].char_pos + context_chars {
                let t = hits[j].term;
                if in_window[t] == 0 {
                    score += weight[t];
                    distinct += 1;
                }
                in_window[t] += 1;
                phrase_hits += usize::from(self.is_phrase(t));
                j += 1;
            }
            if !needs_phrase || (self.is_phrase(hits[i].term) && phrase_hits > 0) {
                windows.push((score, i, j, distinct));
            }
            let t = hits[i].term;
            in_window[t] -= 1;
            if in_window[t] == 0 {
                score -= weight[t];
                distinct -= 1;
            }
            phrase_hits -= usize::from(self.is_phrase(t));
        }
        windows.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
        windows
    }
}

/// Find the best `max_matches` passages of `context_chars` characters for `query`.
pub(crate) fn find_passages(
    markdown: &str,
    sections: &[Section],
    analyzer: &Analyzer,
    query: &str,
    max_matches: usize,
    context_chars: usize,
) -> Result<Found> {
    let query = Query::parse(analyzer, query)?;
    let (hits, n_words) = query.scan(markdown, analyzer);
    let occurrences = hits.len();

    // best windows first, skipping any that overlap one already taken
    let mut taken: Vec<RawMatch> = Vec::new();
    let mut spans: Vec<(usize, usize)> = Vec::new(); // char ranges
    let mut more_available = false;
    for (_, first, end, distinct) in query.windows(&hits, n_words, context_chars) {
        let (text_start, text_end, offset, chars) =
            passage_bounds(markdown, &hits[first..end], context_chars);
        if spans.iter().any(|&(s, e)| offset < e && s < offset + chars) {
            continue;
        }
        if taken.len() == max_matches {
            more_available = true;
            break;
        }
        spans.push((offset, offset + chars));
        let raw = &markdown[text_start..text_end];
        // the offset is of the trimmed text, so a read from there starts on it
        let lead = raw.chars().take_while(|c| c.is_whitespace()).count();
        taken.push(RawMatch {
            section: section_at(sections, hits[first].byte_start),
            offset: offset + lead,
            text: raw.trim().to_string(),
            matched_terms: distinct,
        });
    }
    Ok(Found {
        occurrences,
        matches: taken,
        more_available,
    })
}

/// The text of a passage that holds `hits`, padded evenly to about `context_chars`
/// characters and trimmed to word boundaries: `(byte start, byte end, char offset, chars)`.
fn passage_bounds(
    markdown: &str,
    hits: &[Hit],
    context_chars: usize,
) -> (usize, usize, usize, usize) {
    let first = hits[0];
    let last_end = hits
        .iter()
        .map(|h| h.byte_end)
        .max()
        .unwrap_or(first.byte_end);
    let span = markdown[first.byte_start..last_end].chars().count();
    let pad = context_chars.saturating_sub(span) / 2;

    // back `pad` characters from the first hit, then forward to a word start
    let mut start = first.byte_start;
    let mut back = 0usize;
    for (i, _) in markdown[..first.byte_start].char_indices().rev().take(pad) {
        start = i;
        back += 1;
    }
    if start > 0 {
        // do not start mid-word: move up to the next word start, but not past the hit
        let head = &markdown[start..first.byte_start];
        if let Some((skip, ch)) = head.char_indices().find(|&(_, c)| c.is_whitespace()) {
            let next = skip + ch.len_utf8();
            let skipped = head[..next].chars().count();
            start += next;
            back -= skipped.min(back);
        }
    }
    // forward `pad` characters from the end, then back to a word end
    let mut end = last_end;
    for (i, c) in markdown[last_end..].char_indices().take(pad) {
        end = last_end + i + c.len_utf8();
    }
    if end < markdown.len() {
        let tail = &markdown[last_end..end];
        if let Some(cut) = tail.rfind(char::is_whitespace) {
            end = last_end + cut;
        }
    }
    let offset = first.char_pos - back;
    let chars = markdown[start..end].chars().count();
    (start, end, offset, chars)
}

/// The deepest section containing byte `pos` of the Markdown.
fn section_at(sections: &[Section], pos: usize) -> Option<usize> {
    let upto = sections.partition_point(|s| s.start <= pos);
    (0..upto).rev().find(|&i| pos < sections[i].end)
}

impl Library {
    /// Find passages for `req.query` inside one article. Unlike a search snippet, this
    /// reads the whole document, however long.
    pub fn find_in_article(&self, req: &FindRequest) -> Result<FindResponse> {
        if req.query.trim().is_empty() {
            return Err(Error::Invalid(
                "query is empty; pass the words to look for, or a \"quoted phrase\"".into(),
            ));
        }
        let (idx, _) = self.target_slot(&req.archive, &req.path)?;
        let slot = &self.slots()[idx];
        let resolved = slot.resolve_entry(&req.path)?;
        let doc = self.document(idx, &resolved.dirent)?;
        let uri = slot.uri(&resolved.path);
        let found = find_passages(
            &doc.markdown,
            &doc.sections,
            slot.analyzer(),
            &req.query,
            req.max_matches.clamp(1, MAX_MATCHES),
            req.context_chars
                .clamp(MIN_CONTEXT_CHARS, MAX_CONTEXT_CHARS),
        )?;
        let matches = found
            .matches
            .into_iter()
            .map(|m| {
                let section = m.section.map(|i| &doc.sections[i]);
                FindMatch {
                    uri: section.map_or_else(|| uri.clone(), |s| section_uri(&uri, &s.anchor)),
                    section: section.map(|s| s.title.clone()),
                    offset: m.offset,
                    text: m.text,
                    matched_terms: m.matched_terms,
                }
            })
            .collect();
        Ok(FindResponse {
            archive: slot.name().to_string(),
            path: resolved.path,
            title: if doc.title.is_empty() {
                resolved.dirent.title().to_string()
            } else {
                doc.title.clone()
            },
            uri,
            total_chars: doc.markdown.chars().count(),
            occurrences: found.occurrences,
            matches,
            more_available: found.more_available,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn analyzer() -> Analyzer {
        Analyzer::new(Some("en"))
    }

    fn sections(md: &str, headings: &[&str]) -> Vec<Section> {
        let mut out: Vec<Section> = headings
            .iter()
            .map(|h| {
                let start = md.find(&format!("## {h}\n")).expect("heading");
                Section {
                    level: 2,
                    title: (*h).to_string(),
                    anchor: (*h).to_string(),
                    start,
                    end: md.len(),
                }
            })
            .collect();
        for i in 0..out.len().saturating_sub(1) {
            out[i].end = out[i + 1].start;
        }
        out
    }

    fn filler(n: usize) -> String {
        "lorem ipsum dolor sit amet ".repeat(n)
    }

    #[test]
    fn finds_the_passage_with_the_rarest_words_together_and_its_section() {
        let md = format!(
            "Intro {}\n\n## Plants\n\n{}Photosynthesis turns light into sugar in the chloroplast.\n\n{}\n\n## Animals\n\n{}A cat sleeps. Light is dim.\n",
            filler(40),
            filler(40),
            filler(40),
            filler(40)
        );
        let secs = sections(&md, &["Plants", "Animals"]);
        let found = find_passages(&md, &secs, &analyzer(), "photosynthesis light", 3, 200).unwrap();
        let best = &found.matches[0];
        assert!(best.text.contains("Photosynthesis turns light"), "{best:?}");
        assert_eq!(best.matched_terms, 2);
        assert_eq!(best.section, Some(0), "inside the Plants section");
        // the offset is where the text starts in the whole document, in characters
        let at: String = md
            .chars()
            .skip(best.offset)
            .take(best.text.chars().count())
            .collect();
        assert_eq!(at, best.text);
        // "light" alone, in the Animals section, is a weaker second passage
        assert!(found.matches.len() >= 2);
        assert_eq!(found.matches[1].matched_terms, 1);
    }

    #[test]
    fn a_quoted_phrase_must_match_word_for_word() {
        let md = "The red fox ran. A fox that was red sat. The quick brown fox jumps over the dog.";
        let a = analyzer();
        let hit = find_passages(md, &[], &a, "\"brown fox\"", 5, 60).unwrap();
        assert_eq!(hit.matches.len(), 1);
        assert!(
            hit.matches[0].text.contains("quick brown fox jumps"),
            "{:?}",
            hit.matches
        );
        let miss = find_passages(md, &[], &a, "\"fox brown\"", 5, 60).unwrap();
        assert!(miss.matches.is_empty() && miss.occurrences == 0);
    }

    #[test]
    fn stems_match_other_forms_of_the_word() {
        let found = find_passages(
            "Plants grow where a plant is watered.",
            &[],
            &analyzer(),
            "growing",
            5,
            60,
        )
        .unwrap();
        assert_eq!(found.occurrences, 1, "grow matches growing");
    }

    #[test]
    fn passages_do_not_overlap_and_more_is_reported() {
        let md = format!(
            "{}needle {}needle {}needle",
            filler(30),
            filler(30),
            filler(30)
        );
        let found = find_passages(&md, &[], &analyzer(), "needle", 2, 100).unwrap();
        assert_eq!(found.matches.len(), 2, "{:?}", found.matches);
        assert!(found.more_available, "a third needle exists");
        assert_eq!(found.occurrences, 3);
        let (a, b) = (&found.matches[0], &found.matches[1]);
        assert!(
            a.offset + a.text.chars().count() <= b.offset
                || b.offset + b.text.chars().count() <= a.offset
        );
        let all = find_passages(&md, &[], &analyzer(), "needle", 5, 100).unwrap();
        assert_eq!((all.matches.len(), all.more_available), (3, false));
    }

    #[test]
    fn link_targets_are_not_prose() {
        let md = "See [the tree](zim://wiki/Oak_tree) for acorns.";
        let found = find_passages(md, &[], &analyzer(), "oak", 5, 60).unwrap();
        assert_eq!(found.occurrences, 0, "only the address says oak");
        let found = find_passages(md, &[], &analyzer(), "acorns tree", 5, 60).unwrap();
        assert_eq!(found.matches[0].matched_terms, 2);
    }

    #[test]
    fn offsets_count_characters_not_bytes() {
        let md = "Éléphant ünïcode mots. ".repeat(20) + "target word here. " + &"é".repeat(50);
        let found = find_passages(&md, &[], &analyzer(), "target", 1, 60).unwrap();
        let m = &found.matches[0];
        let at: String = md
            .chars()
            .skip(m.offset)
            .take(m.text.chars().count())
            .collect();
        assert_eq!(at, m.text);
    }

    #[test]
    fn no_searchable_words_is_an_error_and_no_hits_is_empty() {
        assert!(find_passages("text", &[], &analyzer(), "  ", 5, 60).is_err());
        let none = find_passages("nothing relevant", &[], &analyzer(), "zebra", 5, 60).unwrap();
        assert!(none.matches.is_empty() && !none.more_available);
    }

    #[test]
    fn section_lookup_finds_the_deepest_enclosing_heading() {
        let md = "lead\n\n## A\n\nbody a\n\n## B\n\nbody b\n";
        let secs = sections(md, &["A", "B"]);
        assert_eq!(section_at(&secs, 0), None);
        assert_eq!(section_at(&secs, md.find("body a").unwrap()), Some(0));
        assert_eq!(section_at(&secs, md.find("body b").unwrap()), Some(1));
    }

    #[test]
    fn multibyte_whitespace_in_passage_bounds_does_not_panic() {
        for ws in ['\u{00a0}', '\u{3000}'] {
            let md = format!(
                "{}prefix{ws}middle{ws}needle{ws}suffix{}",
                "a".repeat(80),
                "b".repeat(80)
            );
            let found = find_passages(&md, &[], &analyzer(), "needle", 1, 30).unwrap();
            assert_eq!(found.matches.len(), 1);
            let m = &found.matches[0];
            assert!(m.text.contains("needle"));
            let at: String = md
                .chars()
                .skip(m.offset)
                .take(m.text.chars().count())
                .collect();
            assert_eq!(at, m.text);
        }
    }
}
