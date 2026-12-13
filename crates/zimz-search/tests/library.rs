// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Regis Boudinot

//! End-to-end tests over the zim-testing-suite fixtures: a library mixing an
//! old-scheme archive with both Xapian indexes, new-scheme archives with only a title
//! index, an archive with no index at all, duplicate names and a corrupt file.
#![allow(clippy::many_single_char_names)]

use std::path::Path;
use std::sync::OnceLock;

use zimz_search::{
    ArticleRequest, ContextRequest, Error, FindRequest, Format, HealthRequest, ImageKind,
    ImageRequest, Library, LibraryConfig, LinksRequest, Mode, ModeSelect, SearchRequest,
    SuggestRequest, Verify,
};
use zimz_testkit::fixtures;

const CLIMATE: &str = "wikipedia_en_climate_change";

/// A temp directory of symlinks so file names can differ from the originals.
struct Fixture {
    _dir: tempfile::TempDir,
    library: Library,
}

fn link(dir: &Path, name: &str, target: &Path) {
    std::os::unix::fs::symlink(target, dir.join(name)).expect("symlink");
}

fn build(config: impl FnOnce(&mut LibraryConfig)) -> Option<Fixture> {
    let climate = fixtures::file("withns/wikipedia_en_climate_change_mini_2024-06.zim")?;
    let small = fixtures::file("nons/small.zim")?;
    let small_withns = fixtures::file("withns/small.zim")?;
    let wikibooks_new = fixtures::file("nons/wikibooks_be_all_nopic_2017-02.zim")?;
    let wikibooks_old = fixtures::file("withns/wikibooks_be_all_nopic_2017-02.zim")?;
    let broken = fixtures::file("nons/invalid.smaller_than_header.zim")?;
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    link(d, "climate.zim", &climate);
    link(d, "small.zim", &small);
    link(d, "small_withns.zim", &small_withns);
    link(d, "wikibooks_new.zim", &wikibooks_new);
    link(d, "notes.txt", &small);
    std::fs::create_dir(d.join("sub")).unwrap();
    link(&d.join("sub"), "wikibooks_old.zim", &wikibooks_old);
    link(&d.join("sub"), "broken.zim", &broken);
    let mut cfg = LibraryConfig {
        dirs: vec![d.to_path_buf()],
        ..LibraryConfig::default()
    };
    config(&mut cfg);
    let library = Library::scan(cfg).expect("scan");
    Some(Fixture { _dir: dir, library })
}

fn lib() -> Option<&'static Fixture> {
    static SHARED: OnceLock<Option<Fixture>> = OnceLock::new();
    SHARED.get_or_init(|| build(|_| {})).as_ref()
}

#[test]
fn scan_builds_a_catalogue_with_unique_names() {
    let Some(f) = lib() else {
        return;
    };
    let lib = &f.library;
    let mut names: Vec<&str> = lib.archives().map(|a| a.name.as_str()).collect();
    names.sort_unstable();
    assert_eq!(
        names,
        vec![
            "kiwix.wikibooks_be_all",
            "small",
            "small_withns",
            "wikibooks_new",
            CLIMATE,
        ],
        "metadata names first (scan order), file stems for missing or duplicate names"
    );
    assert_eq!(lib.failures().len(), 1);
    assert!(lib.failures()[0].file.ends_with("broken.zim"));

    let c = lib.get(CLIMATE).unwrap();
    let info = &c.info;
    assert_eq!(info.language.as_deref(), Some("eng"));
    assert_eq!(info.title.as_deref(), Some("Climate change by Wikipedia"));
    assert!(info.has_fulltext_index && info.has_title_index);
    assert_eq!(info.search_mode, Some(Mode::Fulltext));
    assert_eq!(info.article_count, 3821);
    assert!(
        info.fulltext_docs.unwrap() > 3000,
        "{:?}",
        info.fulltext_docs
    );
    assert_eq!(info.adapter, "MwOffliner");
    assert_eq!(info.main_page.as_deref(), Some("A/index"));
    assert_eq!(info.zim_version, "5.0");
    assert!(info.size_bytes > 10 << 20);

    assert_eq!(
        lib.get("small").unwrap().info.search_mode,
        Some(Mode::Title)
    );
    assert_eq!(
        lib.get("wikibooks_new").unwrap().info.search_mode,
        Some(Mode::Title)
    );
    assert_eq!(
        lib.get("kiwix.wikibooks_be_all").unwrap().info.search_mode,
        Some(Mode::Listing),
        "sub/wikibooks_old.zim scans first and takes the metadata name"
    );
    assert_eq!(
        lib.get("small_withns").unwrap().info.search_mode,
        Some(Mode::Fulltext)
    );
    // uuid and file stem also resolve
    assert!(lib.get(&info.uuid.clone()).is_ok());
    assert!(lib.get("climate").is_ok());
    assert!(matches!(lib.get("nope"), Err(Error::NoSuchArchive(_))));
}

#[test]
fn non_recursive_scan_skips_subdirectories() {
    let Some(f) = build(|c| c.recursive = false) else {
        return;
    };
    assert_eq!(f.library.len(), 4);
    assert!(f.library.failures().is_empty());
}

#[test]
fn explicit_files_and_priorities() {
    let Some(climate) = fixtures::file("withns/wikipedia_en_climate_change_mini_2024-06.zim")
    else {
        return;
    };
    let lib = Library::scan(LibraryConfig {
        files: vec![climate],
        priorities: vec![("wikipedia_*".into(), 2.5)],
        ..LibraryConfig::default()
    })
    .unwrap();
    assert_eq!(lib.len(), 1);
    assert!((lib.get(CLIMATE).unwrap().info.priority - 2.5).abs() < 1e-9);
}

#[test]
fn select_by_name_glob_and_list() {
    let Some(f) = lib() else {
        return;
    };
    let lib = &f.library;
    let all = lib.select(&[]).unwrap();
    assert_eq!(all.len(), 5);
    let wiki = lib.select(&["wiki*".into()]).unwrap();
    assert_eq!(
        wiki.len(),
        3,
        "climate, wikibooks_new and the file stem wikibooks_old"
    );
    let two = lib
        .select(&["small, kiwix.wikibooks_be_all".into()])
        .unwrap();
    assert_eq!(two.len(), 2);
    assert!(matches!(lib.select(&["zzz".into()]), Err(Error::NoSuchArchive(p)) if p == "zzz"));
    assert_eq!(lib.list(Some("climate")).len(), 1);
    assert_eq!(lib.list(Some("bel")).len(), 2, "language filter");
    assert_eq!(lib.list(None).len(), 5);
}

#[test]
fn fulltext_search_ranks_exact_title_first_and_snippets() {
    let Some(f) = lib() else {
        return;
    };
    let mut req = SearchRequest::new("greenhouse gas emissions");
    req.archives = vec![CLIMATE.into()];
    let res = f.library.search(&req).unwrap();
    assert!(res.total_estimate > 400, "{}", res.total_estimate);
    assert_eq!(res.hits.len(), 10);
    assert!(!res.fallback_used);
    assert_eq!(res.archives_searched, 1);
    let top = &res.hits[0];
    assert_eq!(
        top.title, "Greenhouse gas emissions",
        "exact title match is boosted to the top"
    );
    assert_eq!(top.path, "A/Greenhouse_gas_emissions");
    assert_eq!(
        top.uri,
        format!("zim://{CLIMATE}/A/Greenhouse_gas_emissions")
    );
    assert_eq!(top.mode, Mode::Fulltext);
    assert!((top.score - 1.0).abs() < 1e-9);
    assert!(top.percent >= 90);
    assert!(top.word_count.unwrap() > 100);
    assert!(!top.partial);
    let snippet = top.snippet.as_deref().unwrap();
    assert!(snippet.to_lowercase().contains("**greenhouse"), "{snippet}");
    assert!(
        snippet.chars().count() <= 300,
        "{}",
        snippet.chars().count()
    );
    for w in res.hits.windows(2) {
        assert!(w[0].score >= w[1].score);
        assert_eq!(w[1].rank, w[0].rank + 1);
    }
}

#[test]
fn search_without_snippets_is_cheap_and_searches_everything() {
    let Some(f) = lib() else {
        return;
    };
    let mut req = SearchRequest::new("methane");
    req.snippet_chars = 0;
    let res = f.library.search(&req).unwrap();
    assert_eq!(res.archives_searched, 5);
    assert!(res.hits.iter().all(|h| h.snippet.is_none()));
    assert!(res.hits.iter().all(|h| h.archive == CLIMATE));
    assert!(res.hits[0].title.to_lowercase().contains("methane"));
}

#[test]
fn pagination_is_stable_and_cursor_is_validated() {
    let Some(f) = lib() else {
        return;
    };
    let mut req = SearchRequest::new("carbon dioxide");
    req.limit = 5;
    req.snippet_chars = 0;
    let p1 = f.library.search(&req).unwrap();
    assert_eq!(p1.hits.len(), 5);
    let cursor = p1.next_cursor.clone().expect("more pages");
    req.cursor = Some(cursor.clone());
    let p2 = f.library.search(&req).unwrap();
    assert_eq!(p2.hits.len(), 5);
    assert_eq!(p2.hits[0].rank, 6);
    let p1_paths: Vec<&str> = p1.hits.iter().map(|h| h.path.as_str()).collect();
    assert!(p2.hits.iter().all(|h| !p1_paths.contains(&h.path.as_str())));
    // A ten-hit page equals the two five-hit pages.
    let mut ten = SearchRequest::new("carbon dioxide");
    ten.snippet_chars = 0;
    let all = f.library.search(&ten).unwrap();
    let joined: Vec<&str> = p1
        .hits
        .iter()
        .chain(&p2.hits)
        .map(|h| h.path.as_str())
        .collect();
    let direct: Vec<&str> = all.hits.iter().map(|h| h.path.as_str()).collect();
    assert_eq!(joined, direct);
    // Cursor from a different query is rejected.
    let mut other = SearchRequest::new("methane");
    other.cursor = Some(cursor);
    assert!(matches!(f.library.search(&other), Err(Error::BadCursor)));
}

#[test]
fn or_fallback_marks_partial_hits() {
    let Some(f) = lib() else {
        return;
    };
    let mut req = SearchRequest::new("methane zzzzqqqx");
    req.snippet_chars = 0;
    let res = f.library.search(&req).unwrap();
    assert!(res.fallback_used);
    assert!(!res.hits.is_empty());
    assert!(res.hits.iter().all(|h| h.partial));
    assert!(res.hits[0].score <= 1.0);
    req.or_fallback = false;
    let strict = f.library.search(&req).unwrap();
    assert!(strict.hits.is_empty());
    assert!(!strict.fallback_used);
    // AND hits come first, OR-only hits after them with lower scores.
    let mut mixed = SearchRequest::new("methane clathrate");
    mixed.snippet_chars = 0;
    mixed.limit = 50;
    let res = f.library.search(&mixed).unwrap();
    let first_partial = res.hits.iter().position(|h| h.partial);
    if let Some(p) = first_partial {
        assert!(res.hits[..p].iter().all(|h| !h.partial));
        assert!(res.hits[p..].iter().all(|h| h.partial));
        assert!(res.hits[p].score <= 0.5);
    }
}

#[test]
fn quoted_phrases_are_verified_in_the_text() {
    let Some(f) = lib() else {
        return;
    };
    // Plain AND finds articles mentioning all three words anywhere; the phrase requires
    // them adjacent and in order (punctuation ignored, like Xapian positions), which
    // "removal dioxide carbon" never is.
    let mut and = SearchRequest::new("removal dioxide carbon");
    and.snippet_chars = 0;
    assert!(!f.library.search(&and).unwrap().hits.is_empty());
    let mut reversed = SearchRequest::new("\"removal dioxide carbon\"");
    reversed.snippet_chars = 0;
    let res = f.library.search(&reversed).unwrap();
    assert!(res.hits.is_empty(), "{:?}", res.hits);
    assert_eq!(res.phrases, vec!["removal dioxide carbon"]);
    // The budget warning appears exactly when candidates were left unexamined.
    assert_eq!(
        res.next_cursor.is_some(),
        res.warnings.iter().any(|w| w.contains("phrase check")),
        "{:?}",
        res.warnings
    );

    let mut req = SearchRequest::new("\"carbon dioxide removal\"");
    req.limit = 5;
    let res = f.library.search(&req).unwrap();
    assert_eq!(res.phrases, vec!["carbon dioxide removal"]);
    assert_eq!(res.hits.len(), 5);
    assert_eq!(res.hits[0].title, "Carbon dioxide removal");
    for h in &res.hits {
        let mut a = article(CLIMATE, &h.path);
        a.format = Format::Text;
        a.max_chars = 1 << 22;
        let text = f.library.read_article(&a).unwrap().content.to_lowercase();
        let title = h.title.to_lowercase();
        assert!(
            text.contains("carbon dioxide removal") || title.contains("carbon dioxide removal"),
            "{} lacks the phrase",
            h.path
        );
    }
    // Pagination keeps verifying from where the previous page stopped.
    let cursor = res.next_cursor.clone().expect("more");
    req.cursor = Some(cursor);
    let page2 = f.library.search(&req).unwrap();
    assert!(!page2.hits.is_empty());
    let p1: Vec<&str> = res.hits.iter().map(|h| h.path.as_str()).collect();
    assert!(page2.hits.iter().all(|h| !p1.contains(&h.path.as_str())));
    assert!(page2.hits[0].rank > 5);
    // Curly quotes and mixed plain terms work too, and context inherits phrases.
    let mut mixed = SearchRequest::new("\u{201c}greenhouse gas\u{201d} agriculture");
    mixed.snippet_chars = 0;
    let res = f.library.search(&mixed).unwrap();
    assert_eq!(res.phrases, vec!["greenhouse gas"]);
    assert!(!res.hits.is_empty());
    let ctx = f
        .library
        .context(&ContextRequest::new("\"greenhouse gas emissions\""))
        .unwrap();
    assert!(!ctx.excerpts.is_empty());
}

#[test]
fn min_score_filters_and_empty_query_is_rejected() {
    let Some(f) = lib() else {
        return;
    };
    let mut req = SearchRequest::new("carbon");
    req.snippet_chars = 0;
    req.min_score = Some(0.99);
    let res = f.library.search(&req).unwrap();
    assert!(res.hits.iter().all(|h| h.score >= 0.99));
    assert!(res.hits.len() < 10);
    assert!(matches!(
        f.library.search(&SearchRequest::new("   ")),
        Err(Error::Invalid(_))
    ));
    let mut nan = SearchRequest::new("carbon");
    nan.min_score = Some(f64::NAN);
    assert!(matches!(f.library.search(&nan), Err(Error::Invalid(_))));
}

#[test]
fn title_and_listing_modes_serve_archives_without_fulltext() {
    let Some(f) = lib() else {
        return;
    };
    let mut req = SearchRequest::new("Test");
    req.archives = vec!["small".into()];
    let res = f.library.search(&req).unwrap();
    assert_eq!(res.hits.len(), 1);
    assert_eq!(res.hits[0].mode, Mode::Title);
    assert_eq!(res.hits[0].path, "main.html");
    assert_eq!(res.hits[0].title, "Test ZIM file");
    assert!(res.hits[0].snippet.is_some());

    let mut req = SearchRequest::new("італьянская");
    req.archives = vec!["kiwix.wikibooks_be_all".into()];
    let res = f.library.search(&req).unwrap();
    assert!(
        !res.hits.is_empty(),
        "capitalised prefix scan of the listing"
    );
    assert!(res.hits.iter().all(|h| h.mode == Mode::Listing));
    assert!(res.hits[0].title.starts_with("Італьянская"));

    // Forcing a mode an archive cannot serve yields a warning, not an error.
    let mut req = SearchRequest::new("Test");
    req.mode = ModeSelect::Fulltext;
    req.archives = vec!["small".into()];
    let res = f.library.search(&req).unwrap();
    assert!(res.hits.is_empty());
    assert!(
        res.warnings
            .iter()
            .any(|w| w.contains("small") && w.contains("fulltext"))
    );
}

#[test]
fn suggestions_are_federated_and_exact_titles_first() {
    let Some(f) = lib() else {
        return;
    };
    let res = f
        .library
        .suggest(&SuggestRequest {
            prefix: "carbon".into(),
            archives: vec![],
            language: None,
            category: None,
            limit: 8,
        })
        .unwrap();
    assert_eq!(res.suggestions.len(), 8);
    assert!(
        res.suggestions
            .iter()
            .all(|s| s.archive == CLIMATE && s.mode == Mode::Title)
    );
    assert!(
        res.suggestions
            .iter()
            .all(|s| s.title.to_lowercase().contains("carbon"))
    );
    assert_eq!(res.archives_searched, 5);

    let res = f
        .library
        .suggest(&SuggestRequest {
            prefix: "blue carbon".into(),
            archives: vec![CLIMATE.into()],
            language: None,
            category: None,
            limit: 5,
        })
        .unwrap();
    assert_eq!(res.suggestions[0].title.to_lowercase(), "blue carbon");

    let res = f
        .library
        .suggest(&SuggestRequest {
            prefix: "Італ".into(),
            archives: vec!["kiwix.wikibooks_be_all".into()],
            language: None,
            category: None,
            limit: 5,
        })
        .unwrap();
    assert!(!res.suggestions.is_empty());
    assert_eq!(res.suggestions[0].mode, Mode::Listing);
    assert!(
        f.library
            .suggest(&SuggestRequest {
                prefix: " ".into(),
                archives: vec![],
                language: None,
                category: None,
                limit: 5
            })
            .is_err()
    );
}

fn article(archive: &str, path: &str) -> ArticleRequest {
    ArticleRequest {
        archive: archive.into(),
        path: path.into(),
        format: Format::Markdown,
        max_chars: 8000,
        offset: 0,
        section: None,
        sections: Vec::new(),
    }
}

#[test]
fn read_article_windows_sections_and_path_forms() {
    let Some(f) = lib() else {
        return;
    };
    let lib = &f.library;
    let mut req = article(CLIMATE, "A/Carbon_dioxide");
    req.max_chars = 500;
    let r = lib.read_article(&req).unwrap();
    assert_eq!(r.title, "Carbon dioxide");
    assert_eq!(r.path, "A/Carbon_dioxide");
    assert!(r.truncated);
    assert_eq!(r.content.chars().count(), 500);
    assert_eq!(r.next_offset, Some(500));
    assert!(r.total_chars > 500);
    assert!(
        r.outline.as_ref().is_some_and(|o| !o.is_empty()),
        "outline comes with truncation"
    );
    assert!(r.word_count.unwrap() > 100);
    assert!(r.links_count.unwrap() > 0);
    assert_eq!(r.adapter, "MwOffliner");

    req.offset = 500;
    let r2 = lib.read_article(&req).unwrap();
    assert_eq!(r2.offset, 500);
    assert_ne!(r2.content, "");
    assert_ne!(r2.content, r.content);

    // Whole article in one go: no outline, no next offset.
    let mut big = article(CLIMATE, "A/Carbon_dioxide");
    big.max_chars = 1 << 20;
    let whole = lib.read_article(&big).unwrap();
    assert!(!whole.truncated && whole.outline.is_none() && whole.next_offset.is_none());
    assert_eq!(whole.total_chars, whole.content.chars().count());

    // Plain text and HTML formats.
    let mut t = article(CLIMATE, "A/Carbon_dioxide");
    t.format = Format::Text;
    let t = lib.read_article(&t).unwrap();
    assert!(!t.content.contains("](zim://"));
    let mut h = article(CLIMATE, "A/Carbon_dioxide");
    h.format = Format::Html;
    let h = lib.read_article(&h).unwrap();
    assert!(h.content.contains('<'));
    assert!(h.word_count.is_none());

    // Sections by index and by title prefix ("mini" archives keep only the lead
    // section, so there is exactly one).
    let outline = lib.outline(CLIMATE, "Carbon_dioxide").unwrap();
    assert!(!outline.sections.is_empty(), "{:?}", outline.sections);
    assert_eq!(outline.sections[0].title, "Carbon dioxide");
    assert!(outline.sections[0].chars > 1000);
    let first = &outline.sections[0];
    let mut s = article(CLIMATE, "Carbon_dioxide");
    s.section = Some(first.index.to_string());
    let by_index = lib.read_article(&s).unwrap();
    assert_eq!(by_index.section.as_deref(), Some(first.title.as_str()));
    assert!(by_index.content.starts_with("# Carbon dioxide"));
    s.section = Some("carbon dio".into());
    let by_title = lib.read_article(&s).unwrap();
    assert_eq!(by_title.content, by_index.content);
    s.section = Some("no such heading".into());
    match lib.read_article(&s) {
        Err(Error::Invalid(msg)) => assert!(msg.contains("0=\"Carbon dioxide\""), "{msg}"),
        other => panic!("expected an Invalid error, got {other:?}"),
    }

    // Path forms: bare, URI, title with spaces, percent-encoded, redirect.
    for p in [
        "Carbon_dioxide",
        "A/Carbon_dioxide",
        &format!("zim://{CLIMATE}/A/Carbon_dioxide"),
        "Carbon dioxide",
        "Carbon%20dioxide",
        "A/Carbon_dioxide#Uses",
    ] {
        let r = lib
            .read_article(&article(CLIMATE, p))
            .unwrap_or_else(|e| panic!("{p}: {e}"));
        assert_eq!(r.path, "A/Carbon_dioxide", "{p}");
        assert!(r.redirected_from.is_none(), "{p}");
    }
    let r = lib
        .read_article(&article(CLIMATE, "A/Carbon-neutral"))
        .unwrap();
    assert_eq!(r.redirected_from.as_deref(), Some("A/Carbon-neutral"));
    assert_ne!(r.path, "A/Carbon-neutral");
    assert!(matches!(
        lib.read_article(&article(CLIMATE, "Definitely_missing_page")),
        Err(Error::NoSuchEntry { .. })
    ));
    assert!(matches!(
        lib.read_article(&article("nope", "x")),
        Err(Error::NoSuchArchive(_))
    ));
    // Empty path → main page.
    let main = lib.read_article(&article("small", "")).unwrap();
    assert_eq!(main.path, "main.html");
}

#[test]
fn links_resolve_targets_and_paginate() {
    let Some(f) = lib() else {
        return;
    };
    let r = f
        .library
        .links(&LinksRequest {
            archive: CLIMATE.into(),
            path: "Carbon_dioxide".into(),
            limit: 5,
            offset: 0,
        })
        .unwrap();
    assert!(r.total > 5, "{}", r.total);
    assert_eq!(r.links.len(), 5);
    assert_eq!(r.next_offset, Some(5));
    assert!(
        r.links
            .iter()
            .all(|l| l.uri.starts_with(&format!("zim://{CLIMATE}/")))
    );
    let existing = r.links.iter().filter(|l| l.exists).count();
    assert!(existing >= 4, "{:?}", r.links);
    assert!(
        r.links
            .iter()
            .filter(|l| l.exists)
            .all(|l| l.title.is_some())
    );
    // Every existing link target is readable by the path we hand out.
    for l in r.links.iter().filter(|l| l.exists) {
        f.library.read_article(&article(CLIMATE, &l.path)).unwrap();
    }
}

#[test]
fn context_packs_excerpts_under_budget_with_citations() {
    let Some(f) = lib() else {
        return;
    };
    let mut req = ContextRequest::new("greenhouse gas emissions agriculture");
    req.budget_chars = 3000;
    req.per_hit_chars = 600;
    req.max_hits = 4;
    let r = f.library.context(&req).unwrap();
    assert!(!r.excerpts.is_empty());
    assert!(r.excerpts.len() <= 4);
    assert!(r.chars_used <= 3000, "{}", r.chars_used);
    assert_eq!(
        r.chars_used,
        r.excerpts.iter().map(|e| e.chars).sum::<usize>()
    );
    for e in &r.excerpts {
        assert!(e.chars <= 600, "{}", e.chars);
        assert!(e.uri.starts_with(&format!("zim://{CLIMATE}/")));
        assert!(e.matched_terms >= 1, "{e:?}");
        assert!(e.score > 0.0 && e.score <= 1.0);
    }
    assert_eq!(
        r.excerpts[0].title,
        "Greenhouse gas emissions from agriculture"
    );
    let md = zimz_search::render_markdown(&r);
    assert!(md.contains("Source: zim://"));
    assert!(md.contains("## Greenhouse gas emissions from agriculture"));
    // A section-level citation carries the heading as a fragment.
    if let Some(e) = r.excerpts.iter().find(|e| e.section.is_some()) {
        assert!(e.uri.contains('#'));
    }
    assert!(r.elapsed_ms < 5_000);
}

#[test]
fn context_budget_stops_packing() {
    let Some(f) = lib() else {
        return;
    };
    let mut req = ContextRequest::new("carbon");
    req.budget_chars = 700;
    req.per_hit_chars = 600;
    req.max_hits = 6;
    let r = f.library.context(&req).unwrap();
    assert!(r.chars_used <= 700);
    assert!(r.excerpts.len() <= 2);
    for cap in [0, 1, 80] {
        req.budget_chars = cap;
        let r = f.library.context(&req).unwrap();
        assert_eq!(r.budget_chars, cap);
        assert!(r.chars_used <= cap);
        assert_eq!(r.excerpts.is_empty(), cap == 0);
    }
}

#[test]
fn health_reports_indexes_caches_and_failures() {
    // Uses a fresh library so cache-counter equality checks cannot race with
    // concurrent tests sharing the process-wide fixture.
    let Some(f) = build(|_| {}) else {
        return;
    };
    let lib = &f.library;
    let r = lib
        .health(&HealthRequest {
            archive: None,
            verify: Verify::None,
        })
        .unwrap();
    assert_eq!(r.archives.len(), 5);
    assert_eq!(r.failures.len(), 1);
    let c = r.archives.iter().find(|a| a.name == CLIMATE).unwrap();
    assert_eq!(c.checksum, "skipped");
    assert!(
        c.fulltext_coverage.unwrap() > 0.8,
        "{:?}",
        c.fulltext_coverage
    );
    assert!(c.fulltext_coverage.unwrap() <= 1.0);
    assert!(lib.get(CLIMATE).unwrap().info.html_count.unwrap() > 3000);
    assert!(c.open_ms >= 0.0);
    // Reading an article twice hits the extract cache.
    lib.read_article(&article(CLIMATE, "Carbon_dioxide"))
        .unwrap();
    lib.read_article(&article(CLIMATE, "Carbon_dioxide"))
        .unwrap();
    let r = lib
        .health(&HealthRequest {
            archive: Some(CLIMATE.into()),
            verify: Verify::Quick,
        })
        .unwrap();
    assert_eq!(r.archives.len(), 1);
    assert!(
        r.archives[0].problems.is_empty(),
        "{:?}",
        r.archives[0].problems
    );
    assert!(r.extract_cache.hits >= 1);
    assert!(r.extract_cache.entries >= 1);
    // the cache counters are real lookup counts, not cache sizes: the climate archive
    // has been read, so there were lookups; every full decode followed a miss; and a
    // cluster in the cache got there by being decoded
    let a = &r.archives[0];
    let live = lib.get(CLIMATE).unwrap().archive().stats();
    assert_eq!(a.cluster_cache.hits, live.cluster_hits);
    assert_eq!(a.cluster_cache.misses, live.cluster_misses);
    assert!(a.cluster_cache.hits + a.cluster_cache.misses > 0, "{a:?}");
    assert!(a.cluster_decodes <= a.cluster_cache.misses, "{a:?}");
    assert!(a.cluster_cache.entries as u64 <= a.cluster_decodes, "{a:?}");
    assert!(a.dirent_cache.misses > 0, "{a:?}");
    // one cluster pool serves every archive: its budget is the configured total, and what
    // it holds is exactly what the archives report holding
    let held: usize = lib
        .slots()
        .iter()
        .map(|s| s.archive().stats().cached_bytes)
        .sum();
    assert_eq!(r.cluster_pool.bytes, held, "{:?}", r.cluster_pool);
    assert_eq!(
        r.cluster_pool.budget_bytes,
        lib.config().cluster_cache_bytes
    );
    assert!(r.cluster_pool.bytes <= r.cluster_pool.budget_bytes);
    assert!(r.cluster_pool.clusters >= a.cluster_cache.entries);
    assert!(
        a.dirent_cache.entries as u64 <= a.dirent_cache.misses,
        "{a:?}"
    );
    let full = lib
        .health(&HealthRequest {
            archive: Some("small".into()),
            verify: Verify::Full,
        })
        .unwrap();
    assert_eq!(full.archives[0].checksum, "ok");
    assert_eq!(full.archives[0].problems, [] as [String; 0]);
}

#[test]
fn serde_round_trip_of_requests() {
    let v: SearchRequest = serde_json::from_str(r#"{"query":"x"}"#).unwrap();
    assert_eq!(v.limit, 10);
    assert_eq!(v.snippet_chars, 300);
    assert!(v.or_fallback);
    let v: SearchRequest =
        serde_json::from_str(r#"{"query":"x","mode":"title","limit":3}"#).unwrap();
    assert_eq!(v.mode, ModeSelect::Title);
    let v: ArticleRequest =
        serde_json::from_str(r#"{"archive":"a","path":"p","format":"html"}"#).unwrap();
    assert_eq!(v.format, Format::Html);
    assert_eq!(v.max_chars, 8000);
    let v: ContextRequest = serde_json::from_str(r#"{"query":"q"}"#).unwrap();
    assert_eq!(
        (v.budget_chars, v.per_hit_chars, v.max_hits),
        (12_000, 1_500, 6)
    );
}

#[test]
fn document_for_snippet_checks_extract_cache_and_avoids_forced_cluster_cache() {
    let Some(src) = fixtures::file("nons/wikipedia_en_climate_change_mini_2024-06.zim") else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    link(dir.path(), "climate.zim", &src);
    let lib = Library::scan(LibraryConfig {
        dirs: vec![dir.path().to_path_buf()],
        ..LibraryConfig::default()
    })
    .unwrap();
    let idx = lib.slot_index(CLIMATE).unwrap();
    let slot = &lib.slots()[idx];
    let archive = slot.archive();

    // Pick a content item sitting in a compressed cluster (blob 0 is always in the first
    // half whenever a cluster holds more than two blobs).
    let dirent = archive
        .entries()
        .map(Result::unwrap)
        .find(|e| {
            e.namespace == b'C'
                && e.location().is_some_and(|(c, b)| {
                    b == 0
                        && archive
                            .cluster_compression(c)
                            .is_ok_and(zimz_core::cluster::Compression::is_compressed)
                })
        })
        .expect("compressed content item at blob 0");

    let before_clusters = archive.cluster_cache_stats().0;
    let before_misses = lib.extract_cache_stats().misses;
    let first = lib.document_for_snippet(idx, &dirent).unwrap();
    assert_eq!(
        archive.cluster_cache_stats().0,
        before_clusters,
        "snippet extraction of an early blob should stream without caching the full cluster"
    );
    assert_eq!(
        lib.extract_cache_stats().misses,
        before_misses + 1,
        "an uncached snippet extraction counts as one miss, not three"
    );

    // Repeat call hits extract_cache directly without touching the archive again.
    let before = lib.extract_cache_stats();
    let second = lib.document_for_snippet(idx, &dirent).unwrap();
    assert!(std::sync::Arc::ptr_eq(&first, &second));
    let after = lib.extract_cache_stats();
    assert_eq!(after.hits, before.hits + 1);
    assert_eq!(after.misses, before.misses);
}

#[test]
fn read_article_clamps_zero_max_chars_to_make_progress() {
    let Some(f) = lib() else {
        return;
    };
    let mut req = ArticleRequest {
        archive: CLIMATE.into(),
        path: "Carbon dioxide".into(),
        format: Format::Markdown,
        section: None,
        sections: Vec::new(),
        offset: 0,
        max_chars: 0,
    };
    let r = f.library.read_article(&req).unwrap();
    assert_eq!(r.content.chars().count(), 1);
    assert_eq!(r.next_offset, Some(1));
    req.format = Format::Html;
    let html = f.library.read_article(&req).unwrap();
    assert_eq!(html.content.chars().count(), 1);
    assert_eq!(html.next_offset, Some(1));
}

#[test]
fn archives_can_be_selected_by_language_and_category() {
    let Some(f) = lib() else {
        return;
    };
    let all = f.library.select(&[]).unwrap();
    // No filters is plain `select`.
    assert_eq!(f.library.select_filtered(&[], None, None).unwrap(), all);
    assert_eq!(
        f.library.select_filtered(&[], Some(" "), Some("")).unwrap(),
        all
    );

    let info = f.library.get(CLIMATE).unwrap().info.clone();
    let lang = info.language.clone().expect("fixture has a language");
    let first = lang.split(',').next().unwrap().to_uppercase();
    let picked = f
        .library
        .select_filtered(&[CLIMATE.into()], Some(&first), None)
        .unwrap();
    assert_eq!(picked.len(), 1, "language match is case-insensitive");
    if let Some(category) = &info.category {
        assert!(f.library.select_filtered(&[], None, Some(category)).is_ok());
    }

    let err = f
        .library
        .select_filtered(&[], Some("zzz"), None)
        .unwrap_err();
    let Error::Invalid(msg) = err else {
        panic!("expected Invalid, got {err:?}")
    };
    assert!(msg.contains("languages present"), "{msg}");
    // Filters narrow the explicit selection rather than replacing it.
    assert!(
        f.library
            .select_filtered(&[CLIMATE.into()], Some("zzz"), None)
            .is_err()
    );

    // The same filters apply to every retrieval call and are part of the cursor.
    let mut req = SearchRequest::new("greenhouse gas emissions");
    req.language = Some("zzz".into());
    assert!(f.library.search(&req).is_err());
    let mut page = SearchRequest::new("greenhouse gas emissions");
    page.archives = vec![CLIMATE.into()];
    page.limit = 2;
    let cursor = f.library.search(&page).unwrap().next_cursor.unwrap();
    page.cursor = Some(cursor);
    page.language = Some(first);
    assert!(matches!(f.library.search(&page), Err(Error::BadCursor)));
}

#[test]
fn find_in_article_locates_passages_that_read_article_can_continue_from() {
    let Some(f) = lib() else {
        return;
    };
    let lib = &f.library;
    let found = lib
        .find_in_article(&FindRequest::new(
            CLIMATE,
            "A/Carbon_dioxide",
            "atmosphere ocean",
        ))
        .unwrap();
    assert_eq!(found.title, "Carbon dioxide");
    assert_eq!(found.uri, format!("zim://{CLIMATE}/A/Carbon_dioxide"));
    assert!(!found.matches.is_empty() && found.matches.len() <= 5);
    assert!(found.occurrences >= found.matches.len());
    let whole = lib
        .read_article(&{
            let mut a = article(CLIMATE, "A/Carbon_dioxide");
            a.max_chars = 50_000;
            a
        })
        .unwrap();
    assert_eq!(found.total_chars, whole.total_chars);
    for m in &found.matches {
        assert!(m.uri.starts_with(&found.uri), "{}", m.uri);
        assert!(m.text.chars().count() <= 400, "bounded passage");
        // read_article at the reported offset returns the passage itself
        let mut at = article(CLIMATE, "A/Carbon_dioxide");
        at.offset = m.offset;
        at.max_chars = m.text.chars().count();
        let read = lib.read_article(&at).unwrap();
        assert_eq!(read.content, m.text, "offset {}", m.offset);
    }
    // best passage first: it holds at least as many distinct terms as any other
    let terms: Vec<usize> = found.matches.iter().map(|m| m.matched_terms).collect();
    assert!(terms[0] >= *terms.iter().min().unwrap());

    // a citation alone is enough; the phrase must appear verbatim
    let cited = lib
        .find_in_article(&FindRequest::new(
            "",
            format!("zim://{CLIMATE}/A/Carbon_dioxide"),
            "\"greenhouse gas\"",
        ))
        .unwrap();
    assert!(cited.occurrences > 0, "the phrase occurs");
    assert!(
        cited
            .matches
            .iter()
            .all(|m| m.text.to_lowercase().contains("greenhouse gas")),
        "{:?}",
        cited.matches
    );

    // nothing found is a normal answer; an empty query and a missing article are errors
    let none = lib
        .find_in_article(&FindRequest::new(CLIMATE, "A/Carbon_dioxide", "zzzzqqqq"))
        .unwrap();
    assert!(none.matches.is_empty() && none.occurrences == 0);
    assert!(
        lib.find_in_article(&FindRequest::new(CLIMATE, "A/Carbon_dioxide", "  "))
            .is_err()
    );
    assert!(
        lib.find_in_article(&FindRequest::new(CLIMATE, "A/No_such_article", "x"))
            .is_err()
    );
}

fn image(archive: &str, path: &str) -> ImageRequest {
    ImageRequest {
        archive: archive.into(),
        path: path.into(),
        max_bytes: 2 << 20,
    }
}

const WEBP: &str = "I/Nokia_Battery.jpg.webp";

#[test]
fn read_image_returns_the_stored_bytes_with_a_media_type_and_citation() {
    let Some(f) = lib() else {
        return;
    };
    let lib = &f.library;

    let r = lib.read_image(&image(CLIMATE, WEBP)).unwrap();
    assert_eq!((r.mime.as_str(), r.kind), ("image/webp", ImageKind::Raster));
    assert_eq!(r.path, WEBP);
    assert_eq!(r.uri, format!("zim://{CLIMATE}/{WEBP}"));
    assert_eq!(r.bytes, r.data.len());
    // exactly what the archive holds
    let archive = lib.get(CLIMATE).unwrap().archive().clone();
    let dirent = archive.entry_by_path_compat(WEBP).unwrap().unwrap();
    assert_eq!(r.data, &*archive.item_data(&dirent).unwrap());
    assert_eq!(r.bytes as u64, archive.item_size(&dirent).unwrap());

    // PNG; and SVG, whose media type loses its parameters
    let png = lib.read_image(&image(CLIMATE, "-/favicon")).unwrap();
    assert_eq!(
        (png.mime.as_str(), png.kind),
        ("image/png", ImageKind::Raster)
    );
    assert!(png.data.starts_with(b"\x89PNG"));
    let svg = lib
        .read_image(&image(
            CLIMATE,
            "I/1588998cfcc19dfa85d415410c1b29380d61de79.svg",
        ))
        .unwrap();
    assert_eq!(
        (svg.mime.as_str(), svg.kind),
        ("image/svg+xml", ImageKind::Svg)
    );
    assert!(String::from_utf8_lossy(&svg.data).contains("<svg"));

    // a citation needs no archive and may be percent-encoded; a clashing archive is refused
    let cited = lib
        .read_image(&image("", &format!("zim://{CLIMATE}/{WEBP}")))
        .unwrap();
    assert_eq!(cited.data, r.data);
    let encoded = lib
        .read_image(&image(
            "",
            &format!("zim://{CLIMATE}/I/Antarctica_%28orthographic_projection%29.svg.png.webp"),
        ))
        .unwrap();
    assert_eq!(
        encoded.path,
        "I/Antarctica_(orthographic_projection).svg.png.webp"
    );
    assert!(matches!(
        lib.read_image(&image("small", &format!("zim://{CLIMATE}/{WEBP}"))),
        Err(Error::Invalid(_))
    ));
}

/// The wikibooks archive holds GIFs, in both namespace schemes.
#[test]
fn read_image_serves_gifs_from_old_and_new_scheme_archives() {
    let Some(f) = lib() else {
        return;
    };
    let lib = &f.library;
    for (archive, path, canonical) in [
        ("wikibooks_new", "s/ajax-loader.gif", "s/ajax-loader.gif"),
        (
            "kiwix.wikibooks_be_all",
            "I/s/spinner.gif",
            "I/s/spinner.gif",
        ),
    ] {
        let r = lib.read_image(&image(archive, path)).unwrap();
        assert_eq!((r.mime.as_str(), r.kind), ("image/gif", ImageKind::Raster));
        assert_eq!(r.path, canonical);
        assert!(r.data.starts_with(b"GIF8"), "{archive}: {:?}", &r.data[..8]);
        assert_eq!(r.bytes, r.data.len());
    }
}

#[test]
fn read_image_enforces_the_size_limit_before_reading_the_image() {
    let Some(f) = lib() else {
        return;
    };
    let lib = &f.library;
    let size = lib.read_image(&image(CLIMATE, WEBP)).unwrap().bytes;
    assert!(
        size > 1000,
        "fixture image is a real picture ({size} bytes)"
    );

    let mut req = image(CLIMATE, WEBP);
    // exactly the size is allowed, one byte less is not
    req.max_bytes = size;
    assert!(lib.read_image(&req).is_ok());
    req.max_bytes = size - 1;
    let msg = lib.read_image(&req).unwrap_err().to_string();
    assert!(
        msg.contains(&format!("is {size} bytes, above max_bytes {}", size - 1))
            && msg.contains("raise max_bytes"),
        "{msg}"
    );
    // zero is not "no limit"; an absurd limit is the tool's own ceiling
    req.max_bytes = 0;
    assert!(
        lib.read_image(&req)
            .unwrap_err()
            .to_string()
            .contains("above max_bytes 1;")
    );
    req.max_bytes = usize::MAX;
    assert!(lib.read_image(&req).is_ok());
}

#[test]
fn read_image_refuses_what_is_not_an_image_and_read_article_points_to_it() {
    let Some(f) = lib() else {
        return;
    };
    let lib = &f.library;
    let err = lib
        .read_image(&image(CLIMATE, "A/Carbon_dioxide"))
        .unwrap_err();
    assert!(
        matches!(&err, Error::Invalid(m) if m.contains("text/html") && m.contains("read_article")),
        "{err}"
    );
    assert!(matches!(
        lib.read_image(&image(CLIMATE, "I/missing.webp")),
        Err(Error::NoSuchEntry { .. })
    ));
    assert!(matches!(
        lib.read_image(&image("nope", WEBP)),
        Err(Error::NoSuchArchive(_))
    ));
    // the reverse: an image is not an article
    let err = lib.read_article(&article(CLIMATE, WEBP)).unwrap_err();
    assert!(
        matches!(&err, Error::Invalid(m) if m.contains("is an image (image/webp)") && m.contains("read_image")),
        "{err}"
    );
}

/// The destinations an article's Markdown shows are exactly what `read_image` accepts.
#[test]
fn every_image_an_article_links_can_be_read() {
    let Some(f) = lib() else {
        return;
    };
    let lib = &f.library;
    let mut req = article(CLIMATE, "A/index");
    req.max_chars = 1 << 20;
    let page = lib.read_article(&req).unwrap().content;
    let prefix = format!("![](zim://{CLIMATE}/");
    let destinations: Vec<&str> = page
        .split(prefix.as_str())
        .skip(1)
        .map(|rest| rest.split_once(')').expect("link is closed").0)
        .collect();
    assert!(
        destinations.len() >= 10,
        "the home page shows pictures: {page}"
    );
    for d in destinations {
        let mut req = image("", &format!("zim://{CLIMATE}/{d}"));
        req.max_bytes = usize::MAX;
        let r = lib.read_image(&req).unwrap_or_else(|e| panic!("{d}: {e}"));
        assert!(!r.data.is_empty() && r.mime.starts_with("image/"), "{d}");
    }
    // Plain text carries no destinations.
    let mut text = req;
    text.format = Format::Text;
    assert!(
        !lib.read_article(&text)
            .unwrap()
            .content
            .contains("](zim://")
    );
}
