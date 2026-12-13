// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Regis Boudinot

//! Extraction output, entry by entry, over the fixture archives: every field of every
//! document is folded into one digest per archive and adapter, so a change that alters a
//! single byte of Markdown, text, a section range, a link, a title or a snippet shows up
//! as a changed line. Speed-ups of the extractor must leave this file as it is.
//!
//! Update on purpose with `ZIMZ_UPDATE_SNAPSHOTS=1`.

use std::fmt::Write as _;
use std::path::Path;

use zimz_core::Archive;
use zimz_extract::{Adapter, Document, best_snippet, extract};

/// FNV-1a, 64 bit: enough to notice any difference, and stable across platforms.
struct Digest(u64);

impl Digest {
    fn new() -> Self {
        Self(0xcbf2_9ce4_8422_2325)
    }

    fn bytes(&mut self, b: &[u8]) {
        for &x in b {
            self.0 ^= u64::from(x);
            self.0 = self.0.wrapping_mul(0x0100_0000_01b3);
        }
        // a separator no field can run into
        self.0 ^= 0xff;
        self.0 = self.0.wrapping_mul(0x0100_0000_01b3);
    }

    fn str(&mut self, s: &str) {
        self.bytes(s.as_bytes());
    }

    fn num(&mut self, n: usize) {
        self.bytes(&(n as u64).to_le_bytes());
    }
}

fn fold(d: &mut Digest, doc: &Document) {
    d.str(&doc.title);
    d.str(&doc.markdown);
    d.str(&doc.text);
    d.num(doc.word_count);
    d.str(&doc.source_path);
    for s in &doc.sections {
        d.num(usize::from(s.level));
        d.str(&s.title);
        d.str(&s.anchor);
        d.num(s.start);
        d.num(s.end);
    }
    d.num(doc.links.len());
    for l in &doc.links {
        d.str(&l.text);
        d.str(&format!("{:?}", l.target));
    }
    // snippets, with and without highlighting, at two sizes
    let term = |w: &str| {
        ["climate", "change", "the", "and"]
            .iter()
            .position(|t| t.eq_ignore_ascii_case(w))
    };
    for max in [80, 300] {
        let s = best_snippet(&doc.text, term, max, Some(("**", "**")));
        d.str(&s.text);
        d.num(s.start);
        d.num(s.end);
        d.num(s.matched_terms);
        d.str(&best_snippet(&doc.markdown, term, max, None).text);
    }
}

/// `(entries extracted, entries that failed, digest)` of one archive under one adapter.
fn run(archive: &Archive, adapter: Adapter, prefix: Option<&str>) -> (usize, usize, u64) {
    let mut d = Digest::new();
    let (mut ok, mut failed) = (0, 0);
    for entry in archive.entries() {
        let entry = entry.unwrap();
        if !entry.is_item() {
            continue;
        }
        d.str(&entry.full_path());
        match extract(archive, &entry, adapter, prefix) {
            Ok(doc) => {
                ok += 1;
                fold(&mut d, &doc);
            }
            Err(e) => {
                failed += 1;
                d.str(&e.to_string());
            }
        }
    }
    (ok, failed, d.0)
}

#[test]
fn extraction_output_is_unchanged() {
    // (archive, adapter, link prefix): the big archives under the adapter that matters
    // for them, the small ones under every adapter whose prune list differs
    let cases: [(&str, Adapter, Option<&str>); 9] = [
        (
            "nons/wikipedia_en_climate_change_mini_2024-06.zim",
            Adapter::MwOffliner,
            None,
        ),
        (
            "nons/wikipedia_en_climate_change_mini_2024-06.zim",
            Adapter::MwOffliner,
            Some("zim://x/"),
        ),
        (
            "nons/wikipedia_en_climate_change_mini_2024-06.zim",
            Adapter::Generic,
            Some("zim://x/"),
        ),
        (
            "withns/wikipedia_en_climate_change_mini_2024-06.zim",
            Adapter::MwOffliner,
            Some("zim://x/"),
        ),
        (
            "nons/wikibooks_be_all_nopic_2017-02.zim",
            Adapter::Generic,
            None,
        ),
        (
            "nons/wikibooks_be_all_nopic_2017-02.zim",
            Adapter::DevDocs,
            Some("zim://x/"),
        ),
        (
            "nons/wikibooks_be_all_nopic_2017-02.zim",
            Adapter::MwOffliner,
            Some("zim://x/"),
        ),
        ("nons/small.zim", Adapter::Generic, None),
        ("nons/small.zim", Adapter::MwOffliner, Some("zim://x/")),
    ];
    let mut rendered = String::new();
    let mut archives: Vec<(&str, Archive)> = Vec::new();
    for (file, adapter, prefix) in cases {
        if !archives.iter().any(|(f, _)| *f == file) {
            let Some(path) = zimz_testkit::fixtures::file(file) else {
                return;
            };
            archives.push((file, Archive::open(&path).unwrap()));
        }
        let archive = &archives.iter().find(|(f, _)| *f == file).unwrap().1;
        let (ok, failed, digest) = run(archive, adapter, prefix);
        let _ = writeln!(
            rendered,
            "{file} {adapter:?} prefix={} extracted={ok} failed={failed} digest={digest:016x}",
            prefix.is_some()
        );
    }
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/snapshots/extraction.txt");
    zimz_testkit::snapshot::assert_matches(&path, &rendered, "extraction digests");
}
