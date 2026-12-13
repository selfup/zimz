// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Regis Boudinot

//! The structured results the tools return. The `zimz-search` response types are also the
//! CLI's `--json` contract and carry diagnostics (ranks, timings, adapters) that help a
//! human but cost an agent tokens on every call, so the MCP layer slims them here. The
//! text renderings still use the library types.

use serde::Serialize;
use zimz_search::{
    ArchiveInfo, ArticleResponse, ContextResponse, FindResponse, LinksResponse,
    ListArchivesResponse, Mode, OutlineResponse, Passage, SearchResponse, SuggestResponse,
};

#[allow(clippy::trivially_copy_pass_by_ref)] // serde's `skip_serializing_if` signature
fn is_false(b: &bool) -> bool {
    !*b
}

/// Scores are fractions; three decimals is plenty and saves tokens.
fn round3(x: f64) -> f64 {
    (x * 1000.0).round() / 1000.0
}

/// Longest `description` in a brief archive entry.
const BRIEF_DESCRIPTION_CHARS: usize = 160;

fn truncated(s: String, max: usize) -> String {
    if s.chars().count() <= max {
        return s;
    }
    let cut: String = s.chars().take(max.saturating_sub(1)).collect();
    format!("{}…", cut.trim_end())
}

// ---- list_archives -------------------------------------------------------------------

/// One archive. The first block is always present; the rest only with `detail: full`.
#[derive(Debug, Serialize, schemars::JsonSchema)]
pub struct ArchiveOut {
    /// Use as `archives` entry or `archive` argument in other tools.
    pub name: String,
    pub title: Option<String>,
    /// ISO 639-3 code(s), e.g. `eng` or `fra,eng`.
    pub language: Option<String>,
    /// e.g. `wikipedia`, `devdocs`, `gutenberg`.
    pub category: Option<String>,
    /// `YYYY-MM-DD`.
    pub date: Option<String>,
    pub article_count: u32,
    pub size_bytes: u64,
    /// How `search` queries it: `fulltext`, `title` or `listing`; absent when it cannot be
    /// searched.
    pub search_mode: Option<Mode>,
    /// Cut to 160 characters in brief mode.
    pub description: Option<String>,
    // ---- detail: full ----
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub uuid: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub creator: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub publisher: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub flavour: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scraper: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tags: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub entry_count: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub media_count: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub html_count: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub has_fulltext_index: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub has_title_index: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fulltext_docs: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title_docs: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub priority: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub main_page: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub zim_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub adapter: Option<String>,
}

impl ArchiveOut {
    fn new(a: ArchiveInfo, full: bool) -> Self {
        let ArchiveInfo {
            name,
            file,
            uuid,
            title,
            description,
            language,
            creator,
            publisher,
            date,
            flavour,
            scraper,
            category,
            tags,
            entry_count,
            article_count,
            media_count,
            html_count,
            size_bytes,
            has_fulltext_index,
            has_title_index,
            fulltext_docs,
            title_docs,
            search_mode,
            priority,
            main_page,
            zim_version,
            adapter,
        } = a;
        let description = description.map(|d| {
            if full {
                d
            } else {
                truncated(d, BRIEF_DESCRIPTION_CHARS)
            }
        });
        Self {
            name,
            title,
            language,
            category,
            date,
            article_count,
            size_bytes,
            search_mode,
            description,
            file: full.then_some(file),
            uuid: full.then_some(uuid),
            creator: full.then_some(creator).flatten(),
            publisher: full.then_some(publisher).flatten(),
            flavour: full.then_some(flavour).flatten(),
            scraper: full.then_some(scraper).flatten(),
            tags: full.then_some(tags),
            entry_count: full.then_some(entry_count),
            media_count: full.then_some(media_count),
            html_count: full.then_some(html_count).flatten(),
            has_fulltext_index: full.then_some(has_fulltext_index),
            has_title_index: full.then_some(has_title_index),
            fulltext_docs: full.then_some(fulltext_docs).flatten(),
            title_docs: full.then_some(title_docs).flatten(),
            priority: full.then_some(priority),
            main_page: full.then_some(main_page).flatten(),
            zim_version: full.then_some(zim_version),
            adapter: full.then_some(adapter),
        }
    }
}

#[derive(Debug, Serialize, schemars::JsonSchema)]
pub struct ListArchivesOut {
    pub archives: Vec<ArchiveOut>,
    pub count: usize,
    /// Files that could not be opened when the library was scanned.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub failures: Vec<zimz_search::ScanFailure>,
}

impl ListArchivesOut {
    pub fn new(r: ListArchivesResponse, full: bool) -> Self {
        Self {
            archives: r
                .archives
                .into_iter()
                .map(|a| ArchiveOut::new(a, full))
                .collect(),
            count: r.count,
            failures: r.failures,
        }
    }
}

// ---- search / suggest / context ------------------------------------------------------

#[derive(Debug, Serialize, schemars::JsonSchema)]
pub struct HitOut {
    pub title: String,
    /// Citation `zim://archive/path`: pass it as `path` to `read_article`, `outline` or
    /// `links`.
    pub uri: String,
    pub archive: String,
    /// Relevance, 1.0 = best hit of this result list.
    pub score: f64,
    /// Text around the query words (`**word**` marks matches); absent when
    /// `snippet_chars` is 0 or no text could be extracted.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snippet: Option<String>,
    /// Words in the article, when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub words: Option<u32>,
    /// Present (true) when the hit matched only some of the query words.
    #[serde(skip_serializing_if = "is_false")]
    pub partial: bool,
}

#[derive(Debug, Serialize, schemars::JsonSchema)]
pub struct SearchOut {
    pub query: String,
    pub hits: Vec<HitOut>,
    /// Per-archive match counts summed, before de-duplication: a rough size of the result
    /// set, not a count of distinct pages.
    pub approx_matches: u64,
    /// Pass back as `cursor` (with the same query and filters) for the next page; absent
    /// on the last page.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
    /// Quoted phrases that every hit was verified to contain.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub phrases: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

impl From<SearchResponse> for SearchOut {
    fn from(r: SearchResponse) -> Self {
        Self {
            query: r.query,
            hits: r
                .hits
                .into_iter()
                .map(|h| HitOut {
                    title: h.title,
                    uri: h.uri,
                    archive: h.archive,
                    score: round3(h.score),
                    snippet: h.snippet,
                    words: h.word_count,
                    partial: h.partial,
                })
                .collect(),
            approx_matches: r.total_estimate,
            next_cursor: r.next_cursor,
            phrases: r.phrases,
            warnings: r.warnings,
        }
    }
}

#[derive(Debug, Serialize, schemars::JsonSchema)]
pub struct SuggestionOut {
    pub title: String,
    /// Citation `zim://archive/path`: pass it as `path` to `read_article`.
    pub uri: String,
    pub archive: String,
}

#[derive(Debug, Serialize, schemars::JsonSchema)]
pub struct SuggestOut {
    pub suggestions: Vec<SuggestionOut>,
    /// Matching titles across the archives, before the `limit` cut.
    pub approx_matches: u64,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

impl From<SuggestResponse> for SuggestOut {
    fn from(r: SuggestResponse) -> Self {
        Self {
            suggestions: r
                .suggestions
                .into_iter()
                .map(|s| SuggestionOut {
                    title: s.title,
                    uri: s.uri,
                    archive: s.archive,
                })
                .collect(),
            approx_matches: r.total_estimate,
            warnings: r.warnings,
        }
    }
}

#[derive(Debug, Serialize, schemars::JsonSchema)]
pub struct ExcerptOut {
    pub title: String,
    /// Citation `zim://archive/path#Section`: quote it, or pass it as `path` to
    /// `read_article` for more of this source.
    pub uri: String,
    pub archive: String,
    /// Heading the excerpt comes from; absent for a lead or whole-article excerpt.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub section: Option<String>,
    /// Relevance of the article, 1.0 = best hit.
    pub score: f64,
    /// Markdown excerpt.
    pub text: String,
}

#[derive(Debug, Serialize, schemars::JsonSchema)]
pub struct ContextOut {
    pub excerpts: Vec<ExcerptOut>,
    /// Characters of excerpt text returned (of `budget_chars`).
    pub chars_used: usize,
    /// More matching articles exist than were returned: raise `max_hits` or
    /// `budget_chars`, or use `search` for the list.
    pub more_available: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

impl From<ContextResponse> for ContextOut {
    fn from(r: ContextResponse) -> Self {
        Self {
            excerpts: r
                .excerpts
                .into_iter()
                .map(|e| ExcerptOut {
                    title: e.title,
                    uri: e.uri,
                    archive: e.archive,
                    section: e.section,
                    score: round3(e.score),
                    text: e.text,
                })
                .collect(),
            chars_used: r.chars_used,
            more_available: r.more_available,
            warnings: r.warnings,
        }
    }
}

// ---- read_article / outline / links --------------------------------------------------

#[derive(Debug, Serialize, schemars::JsonSchema)]
pub struct SectionOut {
    /// Pass as `section` to `read_article`.
    pub index: usize,
    /// Heading level (1 = top).
    pub level: u8,
    pub title: String,
    /// Characters of Markdown in the section, subsections included.
    pub chars: usize,
}

fn sections(items: Vec<zimz_search::OutlineItem>) -> Vec<SectionOut> {
    items
        .into_iter()
        .map(|s| SectionOut {
            index: s.index,
            level: s.level,
            title: s.title,
            chars: s.chars,
        })
        .collect()
}

#[derive(Debug, Serialize, schemars::JsonSchema)]
pub struct ArticleOut {
    pub title: String,
    /// Citation of what was read (`zim://archive/path`, with `#Section` when one section
    /// was selected).
    pub uri: String,
    pub archive: String,
    pub format: zimz_search::Format,
    /// The requested window of the article (empty when `passages` carry the text).
    pub content: String,
    /// With `sections`: one passage per section, each resumable at its `uri` with its
    /// `next_offset`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub passages: Vec<Passage>,
    /// Character offset of `content` within the document (or section).
    pub offset: usize,
    /// Offset to continue from; absent when the end was reached.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_offset: Option<usize>,
    /// Characters in the whole document (or selected section).
    pub total_chars: usize,
    pub truncated: bool,
    /// Section headings, present when the content was cut and no section was selected.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outline: Option<Vec<SectionOut>>,
    /// Title of the selected section.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub section: Option<String>,
    /// The path that was requested, when it was a redirect.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub redirected_from: Option<String>,
}

impl From<ArticleResponse> for ArticleOut {
    fn from(r: ArticleResponse) -> Self {
        Self {
            title: r.title,
            uri: r.uri,
            archive: r.archive,
            format: r.format,
            content: r.content,
            passages: r.passages,
            offset: r.offset,
            next_offset: r.next_offset,
            total_chars: r.total_chars,
            truncated: r.truncated,
            outline: r.outline.map(sections),
            section: r.section,
            redirected_from: r.redirected_from,
        }
    }
}

#[derive(Debug, Serialize, schemars::JsonSchema)]
pub struct OutlineOut {
    pub title: String,
    pub uri: String,
    pub archive: String,
    pub total_chars: usize,
    pub sections: Vec<SectionOut>,
}

impl From<OutlineResponse> for OutlineOut {
    fn from(r: OutlineResponse) -> Self {
        Self {
            title: r.title,
            uri: r.uri,
            archive: r.archive,
            total_chars: r.total_chars,
            sections: sections(r.sections),
        }
    }
}

#[derive(Debug, Serialize, schemars::JsonSchema)]
pub struct LinkOut {
    /// Anchor text in the article.
    pub text: String,
    /// Title of the target, when it exists in the archive.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Citation of the target: pass it as `path` to `read_article`.
    pub uri: String,
    /// Present (true) when the target is not in the archive.
    #[serde(skip_serializing_if = "is_false")]
    pub missing: bool,
}

#[derive(Debug, Serialize, schemars::JsonSchema)]
pub struct LinksOut {
    /// Title of the article the links come from.
    pub title: String,
    pub archive: String,
    pub links: Vec<LinkOut>,
    /// Distinct internal links in the article.
    pub total: usize,
    /// Pass as `offset` for the next page; absent on the last page.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_offset: Option<usize>,
}

impl From<LinksResponse> for LinksOut {
    fn from(r: LinksResponse) -> Self {
        Self {
            title: r.title,
            archive: r.archive,
            links: r
                .links
                .into_iter()
                .map(|l| LinkOut {
                    text: l.text,
                    title: l.title,
                    uri: l.uri,
                    missing: !l.exists,
                })
                .collect(),
            total: r.total,
            next_offset: r.next_offset,
        }
    }
}

#[derive(Debug, Serialize, schemars::JsonSchema)]
pub struct FoundOut {
    /// Heading of the section the passage is in (absent: before the first heading).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub section: Option<String>,
    /// Citation of the passage (`zim://archive/path#Section`).
    pub uri: String,
    /// Character offset of `text` in the whole article: pass it as `offset` to
    /// `read_article` to read on from here.
    pub offset: usize,
    pub text: String,
}

#[derive(Debug, Serialize, schemars::JsonSchema)]
pub struct FindOut {
    pub title: String,
    /// Citation of the whole article.
    pub uri: String,
    pub archive: String,
    /// Characters in the article.
    pub total_chars: usize,
    /// Occurrences of the query's words (or phrase) in the article.
    pub occurrences: usize,
    /// Best passage first.
    pub matches: Vec<FoundOut>,
    /// Present (true) when more passages exist beyond `max_matches`.
    #[serde(skip_serializing_if = "is_false")]
    pub more_available: bool,
}

impl From<FindResponse> for FindOut {
    fn from(r: FindResponse) -> Self {
        Self {
            title: r.title,
            uri: r.uri,
            archive: r.archive,
            total_chars: r.total_chars,
            occurrences: r.occurrences,
            matches: r
                .matches
                .into_iter()
                .map(|m| FoundOut {
                    section: m.section,
                    uri: m.uri,
                    offset: m.offset,
                    text: m.text,
                })
                .collect(),
            more_available: r.more_available,
        }
    }
}
