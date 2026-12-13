// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Regis Boudinot

//! Renderer behaviour on small HTML snippets shaped like each scraper's output.

use zimz_extract::render::RenderOptions;
use zimz_extract::{Adapter, LinkTarget, extract_html};

fn opts() -> RenderOptions<'static> {
    RenderOptions {
        base_namespace: b'C',
        base_path: "Page",
        new_scheme: true,
        link_prefix: Some("zim://wiki/"),
        image_sources: false,
    }
}

#[test]
fn headings_paragraphs_and_sections() {
    let html = "<html><head><title>T</title></head><body><h1>Title</h1><p>Intro   text\n  here.</p><h2>Alpha</h2><p>A1</p><h3>Sub</h3><p>S1</p><h2>Beta</h2><p>B1</p></body></html>";
    let d = extract_html(html, Adapter::Generic, None, &opts());
    assert_eq!(d.title, "T");
    assert_eq!(
        d.markdown,
        "# Title\n\nIntro text here.\n\n## Alpha\n\nA1\n\n### Sub\n\nS1\n\n## Beta\n\nB1\n"
    );
    let titles: Vec<(u8, &str)> = d
        .sections
        .iter()
        .map(|s| (s.level, s.title.as_str()))
        .collect();
    assert_eq!(
        titles,
        vec![(1, "Title"), (2, "Alpha"), (3, "Sub"), (2, "Beta")]
    );
    assert_eq!(
        d.section_markdown(1),
        Some("## Alpha\n\nA1\n\n### Sub\n\nS1\n\n"),
        "a section runs until the next heading of its level or higher"
    );
    assert_eq!(d.section_markdown(2), Some("### Sub\n\nS1\n\n"));
    assert_eq!(d.section_markdown(3), Some("## Beta\n\nB1\n"));
    assert_eq!(d.find_section("beta"), Some(3));
    assert_eq!(d.find_section("2"), Some(2));
    assert_eq!(d.find_section("nope"), None);
    assert_eq!(
        d.text,
        "Title\n\nIntro text here.\n\nAlpha\n\nA1\n\nSub\n\nS1\n\nBeta\n\nB1\n"
    );
    assert_eq!(d.word_count, 10);
    let outline = d.outline();
    assert_eq!(
        outline[1].chars,
        d.section_markdown(1).unwrap().chars().count()
    );
}

#[test]
fn inline_markup_links_and_images() {
    let html = r##"<body><p>See <a href="Other_Page">the <b>other</b> page</a>, <a href="https://x.org/">x.org</a>, <a href="#Sec">below</a> and <em>this</em> <code>code</code> <s>gone</s>.</p><p><img src="a.png" alt="An image"> <img src="b.png" alt=""></p><p><a href="javascript:void(0)">js</a> <a href="Enc%C3%B3ded#frag">enc</a></p></body>"##;
    let d = extract_html(html, Adapter::Generic, None, &opts());
    assert_eq!(
        d.markdown,
        "See [the **other** page](zim://wiki/Other_Page), [x.org](https://x.org/), [below](#Sec) and *this* `code` ~~gone~~.\n\n![An image]\n\njs [enc](zim://wiki/Enc%C3%B3ded#frag)\n"
    );
    assert_eq!(
        d.text,
        "See the other page, x.org, below and this code gone.\n\nAn image\n\njs enc\n"
    );
    assert_eq!(d.links.len(), 4);
    assert_eq!(
        d.links[0].target,
        LinkTarget::Internal {
            namespace: b'C',
            path: "Other_Page".into(),
            fragment: None
        }
    );
    assert_eq!(
        d.links[1].target,
        LinkTarget::External("https://x.org/".into())
    );
    assert_eq!(d.links[2].target, LinkTarget::Anchor("Sec".into()));
    assert_eq!(
        d.internal_links(true),
        vec![
            ("the other page".to_string(), "Other_Page".to_string()),
            ("enc".to_string(), "Encóded".to_string())
        ]
    );
}

#[test]
fn lists_nested_and_ordered() {
    let html = "<body><ul><li>one</li><li>two<ul><li>two.a</li><li>two.b</li></ul></li></ul><ol start=\"3\"><li>three</li><li>four</li></ol></body>";
    let d = extract_html(html, Adapter::Generic, None, &opts());
    assert_eq!(
        d.markdown,
        "- one\n- two\n  - two.a\n  - two.b\n\n3. three\n4. four\n"
    );
}

#[test]
fn tables_code_quotes_and_definitions() {
    let html = r#"<body><table><tr><th>Name</th><th>Value|x</th></tr><tr><td>a</td><td>1</td></tr><tr><td>b</td><td>2</td></tr></table>
<pre><code class="language-rust">fn main() {
    println!("hi");
}</code></pre><blockquote><p>quoted <b>bold</b></p><p>second</p></blockquote><dl><dt>Term</dt><dd>Definition one</dd><dd>Definition two</dd></dl><hr><p>after</p></body>"#;
    let d = extract_html(html, Adapter::Generic, None, &opts());
    assert_eq!(
        d.markdown,
        "| Name | Value\\|x |\n|---|---|\n| a | 1 |\n| b | 2 |\n\n```rust\nfn main() {\n    println!(\"hi\");\n}\n```\n\n> quoted **bold**\n\n> second\n\n**Term**\n  Definition one\n  Definition two\n\n---\n\nafter\n"
    );
    assert!(
        d.text.contains("Name | Value\\|x")
            && d.text.contains("fn main() {")
            && !d.text.contains("```")
    );
}

#[test]
fn skips_scripts_styles_and_hidden_and_collapses_whitespace() {
    let html = "<body><script>var x = 1;</script><style>p{}</style><div hidden>secret</div><noscript>ns</noscript><p>  visible \n\n text  </p><p></p><p>   </p><div><div><div>deep</div></div></div></body>";
    let d = extract_html(html, Adapter::Generic, None, &opts());
    assert_eq!(d.markdown, "visible text\n\ndeep\n");
}

#[test]
fn mwoffliner_boilerplate_is_pruned_and_infobox_becomes_a_list() {
    let html = r##"<html><head><title>Zstd</title></head><body><div id="mw-content-text"><div class="mw-parser-output">
<div class="hatnote">Not to be confused with Z.</div>
<table class="infobox"><tbody><tr><th>Developer</th><td>Yann Collet</td></tr><tr><th>Initial release</th><td>2015</td></tr></tbody></table>
<p><b>Zstandard</b> is a compression algorithm.<sup class="reference" id="cite_ref-1"><a href="#cite_note-1">[1]</a></sup> See <a href="LZ4">LZ4</a>.</p>
<div class="mw-heading mw-heading2"><h2 id="Features">Features<span class="mw-editsection">[edit]</span></h2></div>
<p>Fast.</p>
<div class="mw-heading mw-heading2"><h2 id="References">References</h2></div>
<div class="reflist"><ol class="references"><li id="cite_note-1">Ref one</li></ol></div>
<div class="navbox"><table><tr><td><a href="Other">navigation</a></td></tr></table></div>
</div></div><div class="zim-footer">footer</div></body></html>"##;
    let d = extract_html(html, Adapter::MwOffliner, None, &opts());
    assert_eq!(d.title, "Zstd");
    assert!(!d.markdown.contains("Not to be confused"), "hatnote pruned");
    assert!(
        !d.markdown.contains("[1]") && !d.markdown.contains("Ref one"),
        "references pruned"
    );
    assert!(
        !d.markdown.contains("navigation")
            && !d.markdown.contains("footer")
            && !d.markdown.contains("[edit]")
    );
    assert_eq!(
        d.markdown,
        "- **Developer:** Yann Collet\n- **Initial release:** 2015\n\n**Zstandard** is a compression algorithm. See [LZ4](zim://wiki/LZ4).\n\n## Features\n\nFast.\n",
        "the empty References section goes with its reflist"
    );
    assert_eq!(d.links.len(), 1);
    assert_eq!(
        d.sections
            .iter()
            .map(|s| s.title.as_str())
            .collect::<Vec<_>>(),
        vec!["Features"]
    );
}

#[test]
fn old_scheme_links_resolve_namespaces() {
    let html = r#"<body><div id="mw-content-text"><p><a href="STEMI">STEMI</a> <a href="../I/m/x.png">img</a></p></div></body>"#;
    let o = RenderOptions {
        base_namespace: b'A',
        base_path: "Acute_chest_pain",
        new_scheme: false,
        link_prefix: Some("zim://wikem/"),
        image_sources: false,
    };
    let d = extract_html(html, Adapter::MwOffliner, None, &o);
    assert_eq!(
        d.markdown,
        "[STEMI](zim://wikem/A/STEMI) [img](zim://wikem/I/m/x.png)\n"
    );
}

#[test]
fn zimit_and_devdocs_content_roots() {
    let html = r#"<body><nav id="menu">menu</nav><header>hdr</header><main><h2>Synopsis</h2><p>cat [OPTION]</p></main><footer>ftr</footer><script src="../_zim_static/wombat.js"></script></body>"#;
    let d = extract_html(html, Adapter::Zimit, None, &opts());
    assert_eq!(d.markdown, "## Synopsis\n\ncat [OPTION]\n");
    let html = r#"<body><div class="_app"><devdocs-navbar>nav</devdocs-navbar><div class="_page _git"><h1>git rebase</h1><p>Reapply commits</p><div class="_attribution">© license</div></div></div></body>"#;
    let d = extract_html(html, Adapter::DevDocs, None, &opts());
    assert_eq!(d.markdown, "# git rebase\n\nReapply commits\n");
    assert_eq!(d.title, "git rebase");
}

#[test]
fn math_and_summary() {
    let html = r#"<body><p>Let <math alttext="a^2+b^2=c^2"><mi>a</mi></math> hold.</p><details><summary>More</summary><p>hidden text</p></details></body>"#;
    let d = extract_html(html, Adapter::Generic, None, &opts());
    assert_eq!(
        d.markdown,
        "Let $a^2+b^2=c^2$ hold.\n\n**More**\n\nhidden text\n"
    );
}

#[test]
fn wiki_math_keeps_one_representation_and_preserves_image_only_formulas() {
    let html = r#"<p><span class="mwe-math-element"><span><math alttext="x+y"></math></span><img class="mwe-math-fallback-image-inline" alt="x+y"></span> then <span class="mwe-math-element"><math alttext=" "></math><img class="mwe-math-fallback-image-inline" alt="z"></span></p>"#;
    let d = extract_html(html, Adapter::MwOffliner, None, &opts());
    assert_eq!(d.markdown.trim(), "$x+y$ then ![z]");
    assert_eq!(d.text.trim(), "x+y then z");
}

#[test]
fn section_anchors_preserve_source_ids_and_distinguish_duplicates() {
    let html = r#"<h2>Examples</h2><h2 id="Examples">Second</h2><h2>Examples</h2><h2><span class="mw-headline" id="Real_ID">Other heading</span></h2>"#;
    let d = extract_html(html, Adapter::Generic, None, &opts());
    let anchors: Vec<_> = d.sections.iter().map(|s| s.anchor.as_str()).collect();
    assert_eq!(anchors, ["Examples_2", "Examples", "Examples_3", "Real_ID"]);
    for (i, anchor) in anchors.iter().enumerate() {
        assert_eq!(d.find_anchor(anchor), Some(i));
    }
    assert_eq!(d.find_anchor("Other_heading"), Some(3));
}

#[test]
fn libretexts_chapter_titles_link_to_archived_pages() {
    let html = r##"<ul><li data-page-id="9714"><dl><dt><a href="#/Bookshelves/Logic/Introduction">Introduction</a></dt><dd><a href="#note">Note</a></dd></dl></li></ul>"##;
    let d = extract_html(html, Adapter::LibreTexts, None, &opts());
    assert!(
        d.markdown
            .contains("[Introduction](zim://wiki/index/page_9714)")
    );
    assert!(d.markdown.contains("[Note](#note)"));
    assert_eq!(
        d.internal_links(true),
        vec![("Introduction".into(), "index/page_9714".into())]
    );
}

#[test]
fn headings_inside_links_and_summaries_keep_their_structure() {
    let html = r##"<body><a href="#Synopsis"><h2 id="Synopsis">Synopsis</h2></a><p>text</p><details><summary><h2 class="section-heading">Clinical Features</h2></summary><p>body</p></details><b><p>bold block</p></b></body>"##;
    let d = extract_html(html, Adapter::Zimit, None, &opts());
    assert_eq!(
        d.markdown,
        "## Synopsis\n\ntext\n\n## Clinical Features\n\nbody\n\nbold block\n"
    );
    assert_eq!(
        d.sections
            .iter()
            .map(|s| s.title.as_str())
            .collect::<Vec<_>>(),
        vec!["Synopsis", "Clinical Features"]
    );
    assert_eq!(d.links.len(), 1, "the block link is still recorded");
}

#[test]
fn old_mwoffliner_reference_markers_are_pruned() {
    let html = r##"<body><div id="mw-content-text"><p>Chest pain<sup class="mw-ref" id="cite_ref-1"><a href="#cite_note-1"><span class="mw-reflink-text">[1]</span></a></sup> radiating.</p><div class="mw-references-wrap"><ol class="mw-references references"><li id="cite_note-1">Ref</li></ol></div></div></body>"##;
    let d = extract_html(html, Adapter::MwOffliner, None, &opts());
    assert_eq!(d.markdown, "Chest pain radiating.\n");
}

#[test]
fn image_sources_link_archive_images_by_citation() {
    let html = r#"<p><img src="../I/A b.jpg.webp" alt="A chart"> <img src="I/c%20d.png"> <img src="https://x.org/e.png" alt="Remote"> <img src="data:image/png;base64,AAAA" alt="Inline"> <img src="f.png" alt="" width="12"> <img src="g.png" width="640" height="480"></p>"#;
    let with = |image_sources, link_prefix| {
        let o = RenderOptions {
            base_namespace: b'C',
            base_path: "Dir/Page",
            new_scheme: true,
            link_prefix,
            image_sources,
        };
        extract_html(html, Adapter::Generic, None, &o)
    };

    // Archive images (named or not) become `![alt](zim://…)`; others keep only their alt.
    let d = with(true, Some("zim://wiki/"));
    assert_eq!(
        d.markdown.trim(),
        "![A chart](zim://wiki/I/A%20b.jpg.webp) ![](zim://wiki/Dir/I/c%20d.png) ![Remote] \
         ![Inline] ![](zim://wiki/Dir/g.png)"
    );
    // Without alt text a picture is not text: plain output shows only the alt texts.
    assert_eq!(d.text.trim(), "A chart Remote Inline");

    // Old archives name the namespace in the path: `../I/` from `A/Page` is `I/`.
    let o = RenderOptions {
        base_namespace: b'A',
        base_path: "Page",
        new_scheme: false,
        link_prefix: Some("zim://wiki/"),
        image_sources: true,
    };
    let d = extract_html(
        r#"<img src="../I/A b.jpg.webp" alt="A chart">"#,
        Adapter::Generic,
        None,
        &o,
    );
    assert_eq!(d.markdown.trim(), "![A chart](zim://wiki/I/A%20b.jpg.webp)");

    // No prefix or no option: the Markdown is what it was before images had sources.
    for d in [with(false, Some("zim://wiki/")), with(true, None)] {
        assert_eq!(d.markdown.trim(), "![A chart] ![Remote] ![Inline]");
    }
}

#[test]
fn math_images_never_get_a_destination() {
    let html =
        r#"<p><img class="mwe-math-fallback-image-inline tex" alt="e^x" src="m/5cff.png"></p>"#;
    let o = RenderOptions {
        image_sources: true,
        ..opts()
    };
    let d = extract_html(html, Adapter::MwOffliner, None, &o);
    assert_eq!(d.markdown.trim(), "![e^x]");
}

#[test]
fn only_pictures_of_content_size_are_linked_without_alt_text() {
    let linked = |attrs: &str| {
        let html = format!(r#"<p><img src="x.png" {attrs}></p>"#);
        let o = RenderOptions {
            image_sources: true,
            ..opts()
        };
        extract_html(&html, Adapter::Generic, None, &o)
            .markdown
            .contains("![](zim://wiki/x.png)")
    };
    assert!(linked(""), "no declared size: assume content");
    assert!(linked(r#"width="32" height="32""#));
    assert!(linked(r#"width="640""#));
    assert!(
        !linked(r#"width="31" height="640""#),
        "one small side is an icon"
    );
    assert!(!linked(r#"height="16""#));
    assert!(linked(r#"width="wide""#), "an unparsable size says nothing");
    // a named picture is linked whatever its size: the author chose to describe it
    let o = RenderOptions {
        image_sources: true,
        ..opts()
    };
    let d = extract_html(
        r#"<img src="x.png" alt="Dot" width="8">"#,
        Adapter::Generic,
        None,
        &o,
    );
    assert_eq!(d.markdown.trim(), "![Dot](zim://wiki/x.png)");
}

#[test]
fn strip_bare_images_removes_only_unnamed_links_and_tidies_around_them() {
    use zimz_extract::strip_bare_images as strip;
    // nothing to do: borrowed, identical
    let plain = "A ![named](zim://a/b) and [link](zim://a/c).";
    assert!(matches!(strip(plain), std::borrow::Cow::Borrowed(s) if s == plain));
    assert_eq!(strip("A ![](zim://a/x.png) B"), "A B");
    assert_eq!(strip("A![](zim://a/x.png)B"), "AB");
    assert_eq!(strip("End ![](zim://a/x.png)"), "End ");
    assert_eq!(strip("![](zim://a/x.png) start"), " start");
    assert_eq!(strip("![](zim://a/x%28y%29.png)![](zim://a/z.png)"), "");
    // a link alone on its line closes the gap it leaves
    assert_eq!(
        strip("Before\n\n![](zim://a/x.png)\n\nAfter"),
        "Before\n\nAfter"
    );
    assert_eq!(strip("![](zim://a/x.png)\n\nAfter"), "After");
    // an unclosed opener is text, and the rest of the line is kept
    assert_eq!(
        strip("Odd ![]( not a link\nnext ![](zim://a/y)"),
        "Odd ![]( not a link\nnext "
    );
    // the Markdown the renderer writes round-trips
    let o = RenderOptions {
        image_sources: true,
        ..opts()
    };
    let d = extract_html(
        r#"<p>One</p><p><img src="a.png"></p><p>Two <img src="b.png"> three</p>"#,
        Adapter::Generic,
        None,
        &o,
    );
    assert_eq!(strip(&d.markdown).trim(), "One\n\nTwo three");
}
