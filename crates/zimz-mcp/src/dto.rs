// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Regis Boudinot

//! The structured results the tools return. The `zimz-search` response types are also the
//! CLI's `--json` contract and carry diagnostics (ranks, timings, adapters) that help a
//! human but cost an agent tokens on every call, so the MCP layer slims them here. The
//! text renderings still use the library types.

use serde::Serialize;
use zimz_search::{
    ArchiveInfo, ArticleResponse, ContextResponse, FindResponse, LinksResponse, Mode,
    OutlineResponse, Passage, SearchResponse, SuggestResponse,
};

use crate::server::ListArchivesResponse;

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

fn truncated(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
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
    fn new(a: &ArchiveInfo, full: bool) -> Self {
        let mut out = Self {
            name: a.name.clone(),
            title: a.title.clone(),
            language: a.language.clone(),
            category: a.category.clone(),
            date: a.date.clone(),
            article_count: a.article_count,
            size_bytes: a.size_bytes,
            search_mode: a.search_mode,
            description: a.description.as_ref().map(|d| {
                if full {
                    d.clone()
                } else {
                    truncated(d, BRIEF_DESCRIPTION_CHARS)
                }
            }),
            file: None,
            uuid: None,
            creator: None,
            publisher: None,
            flavour: None,
            scraper: None,
            tags: None,
            entry_count: None,
            media_count: None,
            html_count: None,
            has_fulltext_index: None,
            has_title_index: None,
            fulltext_docs: None,
            title_docs: None,
            priority: None,
            main_page: None,
            zim_version: None,
            adapter: None,
        };
        if full {
            out.file = Some(a.file.clone());
            out.uuid = Some(a.uuid.clone());
            out.creator.clone_from(&a.creator);
            out.publisher.clone_from(&a.publisher);
            out.flavour.clone_from(&a.flavour);
            out.scraper.clone_from(&a.scraper);
            out.tags = Some(a.tags.clone());
            out.entry_count = Some(a.entry_count);
            out.media_count = Some(a.media_count);
            out.html_count = a.html_count;
            out.has_fulltext_index = Some(a.has_fulltext_index);
            out.has_title_index = Some(a.has_title_index);
            out.fulltext_docs = a.fulltext_docs;
            out.title_docs = a.title_docs;
            out.priority = Some(a.priority);
            out.main_page.clone_from(&a.main_page);
            out.zim_version = Some(a.zim_version.clone());
            out.adapter = Some(a.adapter.clone());
        }
        out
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
    pub fn new(r: &ListArchivesResponse, full: bool) -> Self {
        Self {
            archives: r
                .archives
                .iter()
                .map(|a| ArchiveOut::new(a, full))
                .collect(),
            count: r.count,
            failures: r.failures.clone(),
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

impl From<&SearchResponse> for SearchOut {
    fn from(r: &SearchResponse) -> Self {
        Self {
            query: r.query.clone(),
            hits: r
                .hits
                .iter()
                .map(|h| HitOut {
                    title: h.title.clone(),
                    uri: h.uri.clone(),
                    archive: h.archive.clone(),
                    score: round3(h.score),
                    snippet: h.snippet.clone(),
                    words: h.word_count,
                    partial: h.partial,
                })
                .collect(),
            approx_matches: r.total_estimate,
            next_cursor: r.next_cursor.clone(),
            phrases: r.phrases.clone(),
            warnings: r.warnings.clone(),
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

impl From<&SuggestResponse> for SuggestOut {
    fn from(r: &SuggestResponse) -> Self {
        Self {
            suggestions: r
                .suggestions
                .iter()
                .map(|s| SuggestionOut {
                    title: s.title.clone(),
                    uri: s.uri.clone(),
                    archive: s.archive.clone(),
                })
                .collect(),
            approx_matches: r.total_estimate,
            warnings: r.warnings.clone(),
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

impl From<&ContextResponse> for ContextOut {
    fn from(r: &ContextResponse) -> Self {
        Self {
            excerpts: r
                .excerpts
                .iter()
                .map(|e| ExcerptOut {
                    title: e.title.clone(),
                    uri: e.uri.clone(),
                    archive: e.archive.clone(),
                    section: e.section.clone(),
                    score: round3(e.score),
                    text: e.text.clone(),
                })
                .collect(),
            chars_used: r.chars_used,
            more_available: r.more_available,
            warnings: r.warnings.clone(),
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

fn sections(items: &[zimz_search::OutlineItem]) -> Vec<SectionOut> {
    items
        .iter()
        .map(|s| SectionOut {
            index: s.index,
            level: s.level,
            title: s.title.clone(),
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

impl From<&ArticleResponse> for ArticleOut {
    fn from(r: &ArticleResponse) -> Self {
        Self {
            title: r.title.clone(),
            uri: r.uri.clone(),
            archive: r.archive.clone(),
            format: r.format,
            content: r.content.clone(),
            passages: r.passages.clone(),
            offset: r.offset,
            next_offset: r.next_offset,
            total_chars: r.total_chars,
            truncated: r.truncated,
            outline: r.outline.as_deref().map(sections),
            section: r.section.clone(),
            redirected_from: r.redirected_from.clone(),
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

impl From<&OutlineResponse> for OutlineOut {
    fn from(r: &OutlineResponse) -> Self {
        Self {
            title: r.title.clone(),
            uri: r.uri.clone(),
            archive: r.archive.clone(),
            total_chars: r.total_chars,
            sections: sections(&r.sections),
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

impl From<&LinksResponse> for LinksOut {
    fn from(r: &LinksResponse) -> Self {
        Self {
            title: r.title.clone(),
            archive: r.archive.clone(),
            links: r
                .links
                .iter()
                .map(|l| LinkOut {
                    text: l.text.clone(),
                    title: l.title.clone(),
                    uri: l.uri.clone(),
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

impl From<&FindResponse> for FindOut {
    fn from(r: &FindResponse) -> Self {
        Self {
            title: r.title.clone(),
            uri: r.uri.clone(),
            archive: r.archive.clone(),
            total_chars: r.total_chars,
            occurrences: r.occurrences,
            matches: r
                .matches
                .iter()
                .map(|m| FoundOut {
                    section: m.section.clone(),
                    uri: m.uri.clone(),
                    offset: m.offset,
                    text: m.text.clone(),
                })
                .collect(),
            more_available: r.more_available,
        }
    }
}
