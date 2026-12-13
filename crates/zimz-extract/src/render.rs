// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Regis Boudinot

//! DOM → Markdown or plain text, recording headings and links on the way.

use std::borrow::Cow;
use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::{Arc, LazyLock, RwLock};

use scraper::node::Node;
use scraper::{ElementRef, Html, Selector};

use crate::document::{Link, Section};
use crate::links::{LinkTarget, resolve_href, uri_component};

#[derive(Debug, Clone)]
pub struct RenderOptions<'a> {
    /// Namespace and path of the entry being rendered (for relative links).
    pub base_namespace: u8,
    pub base_path: &'a str,
    pub new_scheme: bool,
    /// Prefix for internal link targets, e.g. `zim://wikipedia/`; `None` keeps bare paths.
    pub link_prefix: Option<&'a str>,
    /// Emit `![alt](<link_prefix>path)` instead of `![alt]` for images stored in the
    /// archive, so a reader can fetch them. Has no effect without `link_prefix`; images
    /// from elsewhere (`http:`, `data:`) never get a destination.
    pub image_sources: bool,
}

#[derive(Debug, Default, Clone)]
pub struct Rendered {
    pub output: String,
    pub sections: Vec<Section>,
    pub links: Vec<Link>,
}

/// Elements that carry no readable content. A `match` on the name compiles to a few
/// comparisons; this runs for every element of every document.
fn is_skipped(name: &str) -> bool {
    matches!(
        name,
        "script"
            | "style"
            | "noscript"
            | "template"
            | "head"
            | "title"
            | "link"
            | "meta"
            | "iframe"
            | "object"
            | "embed"
            | "svg"
            | "canvas"
            | "button"
            | "input"
            | "select"
            | "textarea"
            | "audio"
            | "video"
            | "source"
            | "track"
            | "map"
            | "area"
            | "dialog"
            | "menu"
    )
}

fn is_block(name: &str) -> bool {
    matches!(
        name,
        "p" | "div"
            | "section"
            | "article"
            | "main"
            | "aside"
            | "header"
            | "footer"
            | "nav"
            | "address"
            | "figure"
            | "center"
            | "fieldset"
            | "details"
            | "body"
            | "html"
            | "hgroup"
            | "form"
    )
}

struct Renderer<'o> {
    md: bool,
    /// Record headings and links. The plain-text pass of a document does not: only the
    /// Markdown pass's sections and links are kept.
    record: bool,
    opts: &'o RenderOptions<'o>,
    out: String,
    sections: Vec<Section>,
    links: Vec<Link>,
    list_stack: Vec<Option<u32>>, // None = bullet, Some(n) = next number
    blockquote_depth: usize,
    /// Reused by `push_text`.
    scratch: String,
}

fn attr<'a>(el: &ElementRef<'a>, name: &str) -> Option<&'a str> {
    el.value().attr(name)
}

fn has_class(el: &ElementRef<'_>, class: &str) -> bool {
    el.value().classes().any(|c| c == class)
}

fn math_tex(el: ElementRef<'_>) -> Option<String> {
    static ANNOTATION: LazyLock<Selector> =
        LazyLock::new(|| Selector::parse("annotation").unwrap());
    attr(&el, "alttext")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            el.select(&ANNOTATION)
                .map(|a| a.text().collect::<String>())
                .find(|s| !s.trim().is_empty())
        })
}

fn is_math_fallback_image(el: ElementRef<'_>) -> bool {
    el.value()
        .classes()
        .any(|c| c.starts_with("mwe-math-fallback-image-"))
}

fn redundant_math_image(el: ElementRef<'_>, is_math_fallback: bool) -> bool {
    static MATH: LazyLock<Selector> = LazyLock::new(|| Selector::parse("math").unwrap());
    if !is_math_fallback {
        return false;
    }
    el.ancestors()
        .filter_map(ElementRef::wrap)
        .find(|p| has_class(p, "mwe-math-element"))
        .is_some_and(|wrapper| {
            wrapper.select(&MATH).any(|math| {
                let hidden = std::iter::once(math)
                    .chain(math.ancestors().filter_map(ElementRef::wrap))
                    .take_while(|el| *el != wrapper)
                    .any(|el| attr(&el, "hidden").is_some() || is_skipped(el.value().name()));
                !hidden && math_tex(math).is_some()
            })
        })
}

fn is_blockish(name: &str) -> bool {
    matches!(
        name,
        "h1" | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "p"
            | "div"
            | "section"
            | "article"
            | "ul"
            | "ol"
            | "li"
            | "table"
            | "pre"
            | "blockquote"
            | "dl"
            | "hr"
            | "figure"
            | "details"
    )
}

/// Inline wrappers (`<a>`, `<b>`, `<summary>`, …) around block content are rendered as
/// plain containers so headings and lists inside them keep their structure.
fn contains_block(el: ElementRef<'_>) -> bool {
    el.descendants()
        .filter_map(ElementRef::wrap)
        .any(|d| is_blockish(d.value().name()))
}

/// `s.trim()` without a second allocation.
fn trim_in_place(s: &mut String) {
    s.truncate(s.trim_end().len());
    let lead = s.len() - s.trim_start().len();
    if lead > 0 {
        s.drain(..lead);
    }
}

/// The words of `s` joined by single spaces.
fn collapse_whitespace(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for word in s.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
    }
    out
}

/// Like [`collapse_whitespace`] directly over text chunks, avoiding an intermediate `String`.
fn collapse_text<'a>(chunks: impl Iterator<Item = &'a str>) -> String {
    let mut out = String::new();
    let mut pending_space = false;
    for chunk in chunks {
        for c in chunk.chars() {
            if c.is_whitespace() {
                pending_space = !out.is_empty();
            } else {
                if pending_space {
                    out.push(' ');
                    pending_space = false;
                }
                out.push(c);
            }
        }
    }
    out
}

/// Markdown for a picture the renderer linked without alt text: `![](destination)`.
const BARE_IMAGE: &str = "![](";

/// `md` without its alt-less image links (`![](zim://archive/path)`), for readers that
/// count characters and have no use for a link to an unnamed picture, such as budgeted
/// excerpts. Spaces and blank lines the links stood in are tidied; nothing else changes.
/// Only links the renderer wrote are recognised: destinations are percent-encoded, so one
/// never contains `)`.
pub fn strip_bare_images(md: &str) -> Cow<'_, str> {
    if !md.contains(BARE_IMAGE) {
        return Cow::Borrowed(md);
    }
    let mut out = String::with_capacity(md.len());
    let mut rest = md;
    while let Some(at) = rest.find(BARE_IMAGE) {
        let after = &rest[at + BARE_IMAGE.len()..];
        // an unclosed link on its line is ordinary text
        let Some(close) = after
            .find([')', '\n'])
            .filter(|&i| after.as_bytes()[i] == b')')
        else {
            out.push_str(&rest[..at + BARE_IMAGE.len()]);
            rest = after;
            continue;
        };
        out.push_str(&rest[..at]);
        rest = &after[close + 1..];
        if out.ends_with(' ') && rest.starts_with(' ') {
            rest = &rest[1..];
        } else if (out.is_empty() || out.ends_with('\n')) && rest.starts_with('\n') {
            // the link was alone on its line: close the gap it left
            rest = rest.trim_start_matches('\n');
        }
    }
    out.push_str(rest);
    Cow::Owned(out)
}

/// Bullets, flags and other pictures too small to be content (by their declared size).
fn is_icon(el: ElementRef<'_>) -> bool {
    ["width", "height"]
        .iter()
        .filter_map(|a| attr(&el, a)?.trim().parse::<u32>().ok())
        .any(|px| px < 32)
}

/// Append `s`, writing spaces as `%20` (Markdown link destinations cannot hold them).
fn push_destination(out: &mut String, s: &str) {
    for (i, part) in s.split(' ').enumerate() {
        if i > 0 {
            out.push_str("%20");
        }
        out.push_str(part);
    }
}

impl Renderer<'_> {
    /// Write an internal archive destination directly into `self.out` without allocating
    /// an intermediate path or destination `String`.
    fn write_internal_destination(&mut self, namespace: u8, path: &str, fragment: Option<&str>) {
        push_destination(&mut self.out, self.opts.link_prefix.unwrap_or(""));
        if !self.opts.new_scheme {
            let mut ns_buf = [0u8; 4];
            let ns = (namespace as char).encode_utf8(&mut ns_buf);
            let _ = write!(self.out, "{}/", uri_component(ns));
        }
        // percent-encoded: it holds no space
        let _ = write!(self.out, "{}", uri_component(path));
        if let Some(f) = fragment {
            self.out.push('#');
            let _ = write!(self.out, "{}", uri_component(f));
        }
    }

    /// Resolve an `<img>` stored in the archive when image sources are on.
    fn image_target(&self, el: ElementRef<'_>, is_math_fallback: bool) -> Option<(u8, String)> {
        // A formula's picture adds nothing to its TeX alt text.
        if !self.opts.image_sources || is_math_fallback || self.opts.link_prefix.is_none() {
            return None;
        }
        let src = attr(&el, "src")?;
        match resolve_href(self.opts.base_namespace, self.opts.base_path, src)? {
            LinkTarget::Internal {
                namespace, path, ..
            } => Some((namespace, path)),
            _ => None,
        }
    }

    fn at_line_start(&self) -> bool {
        self.out.is_empty() || self.out.ends_with('\n')
    }

    fn ensure_newline(&mut self) {
        if !self.at_line_start() {
            self.out.push('\n');
        }
    }

    fn ensure_blank_line(&mut self) {
        self.ensure_newline();
        if !(self.out.is_empty() || self.out.ends_with("\n\n")) {
            self.out.push('\n');
        }
    }

    fn line_prefix(&self) -> String {
        let mut p = String::new();
        for _ in 0..self.blockquote_depth {
            p.push_str("> ");
        }
        p
    }

    fn start_line(&mut self) {
        if self.at_line_start() {
            for _ in 0..self.blockquote_depth {
                self.out.push_str("> ");
            }
        }
    }

    fn push_text(&mut self, text: &str) {
        // a scratch buffer kept between calls: most text nodes are short and numerous
        let mut collapsed = std::mem::take(&mut self.scratch);
        collapsed.clear();
        let mut last_space = self.at_line_start() || self.out.ends_with(' ');
        for c in text.chars() {
            if c.is_whitespace() {
                if !last_space {
                    collapsed.push(' ');
                    last_space = true;
                }
            } else {
                collapsed.push(c);
                last_space = false;
            }
        }
        if !(collapsed.is_empty() || (self.at_line_start() && collapsed == " ")) {
            if self.at_line_start() {
                self.start_line();
                self.out.push_str(collapsed.trim_start());
            } else {
                self.out.push_str(&collapsed);
            }
        }
        self.scratch = collapsed;
    }

    fn render_children(&mut self, el: ElementRef<'_>) {
        for child in el.children() {
            match child.value() {
                Node::Text(t) => self.push_text(t),
                Node::Element(_) => {
                    if let Some(e) = ElementRef::wrap(child) {
                        self.render_element(e);
                    }
                }
                _ => {}
            }
        }
    }

    /// Render children into a separate buffer (for wrappers like `[…](…)` and `**…**`).
    fn capture(&mut self, el: ElementRef<'_>) -> String {
        let saved = std::mem::take(&mut self.out);
        let depth = std::mem::take(&mut self.blockquote_depth);
        self.render_children(el);
        self.blockquote_depth = depth;
        let mut inner = std::mem::replace(&mut self.out, saved);
        trim_in_place(&mut inner);
        inner
    }

    /// Whitespace-collapsed plain text of an element.
    fn plain_text(el: ElementRef<'_>) -> String {
        collapse_text(el.text())
    }

    fn inline_wrap(&mut self, el: ElementRef<'_>, open: &str, close: &str) {
        if contains_block(el) {
            self.render_children(el);
            return;
        }
        let inner = self.capture(el);
        if inner.is_empty() {
            return;
        }
        self.start_line();
        if self.md {
            // markdown emphasis cannot span whitespace at the edges
            self.out.push_str(open);
            self.out.push_str(&inner);
            self.out.push_str(close);
        } else {
            self.out.push_str(&inner);
        }
    }

    #[allow(clippy::too_many_lines)]
    fn render_element(&mut self, el: ElementRef<'_>) {
        let name = el.value().name();
        if is_skipped(name) || attr(&el, "hidden").is_some() {
            return;
        }
        match name {
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                let level = name.as_bytes()[1] - b'0';
                let title = self.capture(el);
                if title.is_empty() {
                    return;
                }
                self.ensure_blank_line();
                let start = self.out.len();
                self.start_line();
                if self.md {
                    for _ in 0..level {
                        self.out.push('#');
                    }
                    self.out.push(' ');
                }
                self.out.push_str(&title);
                self.out.push('\n');
                if !self.md {
                    self.out.push('\n');
                }
                if self.record {
                    self.sections.push(Section {
                        level,
                        title,
                        anchor: attr(&el, "id")
                            .filter(|id| !id.is_empty())
                            .or_else(|| {
                                el.descendants()
                                    .filter_map(ElementRef::wrap)
                                    .find(|e| has_class(e, "mw-headline"))
                                    .and_then(|e| attr(&e, "id"))
                            })
                            .unwrap_or_default()
                            .to_owned(),
                        start,
                        end: 0,
                    });
                }
            }
            "br" => self.out.push('\n'),
            "hr" => {
                self.ensure_blank_line();
                if self.md {
                    self.start_line();
                    self.out.push_str("---\n\n");
                }
            }
            "pre" => {
                let text = el.text().collect::<String>();
                let text = text.trim_matches('\n');
                if text.trim().is_empty() {
                    return;
                }
                let lang = el
                    .select(code_selector())
                    .next()
                    .and_then(|c| {
                        c.value()
                            .classes()
                            .find(|c| c.starts_with("language-"))
                            .map(|c| c["language-".len()..].to_string())
                    })
                    .or_else(|| {
                        el.value()
                            .classes()
                            .find(|c| c.starts_with("language-"))
                            .map(|c| c["language-".len()..].to_string())
                    })
                    .unwrap_or_default();
                self.ensure_blank_line();
                let prefix = self.line_prefix();
                if self.md {
                    self.out.push_str(&prefix);
                    self.out.push_str("```");
                    self.out.push_str(&lang);
                    self.out.push('\n');
                }
                for line in text.lines() {
                    self.out.push_str(&prefix);
                    self.out.push_str(line.trim_end());
                    self.out.push('\n');
                }
                if self.md {
                    self.out.push_str(&prefix);
                    self.out.push_str("```\n");
                }
                self.out.push('\n');
            }
            "blockquote" => {
                self.ensure_blank_line();
                self.blockquote_depth += 1;
                self.render_children(el);
                self.blockquote_depth -= 1;
                self.ensure_blank_line();
            }
            "ul" | "ol" => {
                if self.list_stack.is_empty() {
                    self.ensure_blank_line();
                } else {
                    self.ensure_newline();
                }
                let start: u32 = attr(&el, "start").and_then(|s| s.parse().ok()).unwrap_or(1);
                self.list_stack
                    .push(if name == "ol" { Some(start) } else { None });
                for child in el.children() {
                    if let Some(li) = ElementRef::wrap(child) {
                        if li.value().name() == "li" {
                            self.render_list_item(li);
                        } else {
                            self.render_element(li);
                        }
                    }
                }
                self.list_stack.pop();
                if self.list_stack.is_empty() {
                    self.ensure_blank_line();
                }
            }
            "li" => self.render_list_item(el),
            "dl" => {
                self.ensure_blank_line();
                self.render_children(el);
                self.ensure_blank_line();
            }
            "dt" => {
                let inner = self.capture(el);
                if inner.is_empty() {
                    return;
                }
                self.ensure_newline();
                self.start_line();
                if self.md {
                    self.out.push_str("**");
                    self.out.push_str(&inner);
                    self.out.push_str("**\n");
                } else {
                    self.out.push_str(&inner);
                    self.out.push('\n');
                }
            }
            "dd" => {
                let inner = self.capture(el);
                if inner.is_empty() {
                    return;
                }
                self.ensure_newline();
                self.start_line();
                for (i, line) in inner.lines().enumerate() {
                    if i > 0 {
                        self.out.push('\n');
                        self.start_line();
                    }
                    if self.md {
                        self.out.push_str("  ");
                    }
                    self.out.push_str(line);
                }
                self.out.push('\n');
            }
            "table" => self.render_table(el),
            "img" => {
                let alt = attr(&el, "alt").map_or("", str::trim);
                let is_math_fallback = is_math_fallback_image(el);
                // Plain text has no destinations; Markdown links the pictures it can.
                let target = if self.md {
                    self.image_target(el, is_math_fallback)
                } else {
                    None
                };
                // A picture without alt text is still worth a link when it can be
                // fetched: captions and surrounding text rarely say what it shows.
                let linkable = target.is_some() && !is_icon(el);
                if (alt.is_empty() && !linkable) || redundant_math_image(el, is_math_fallback) {
                    return;
                }
                self.start_line();
                if self.md {
                    self.out.push_str("![");
                    self.out.push_str(alt);
                    self.out.push(']');
                    if let Some((namespace, path)) = target {
                        self.out.push('(');
                        self.write_internal_destination(namespace, &path, None);
                        self.out.push(')');
                    }
                } else {
                    self.out.push_str(alt);
                }
            }
            "a" => {
                let target = attr(&el, "href")
                    .and_then(|h| resolve_href(self.opts.base_namespace, self.opts.base_path, h));
                if contains_block(el) {
                    if self.record
                        && let Some(t) = target
                    {
                        self.links.push(Link {
                            text: Self::plain_text(el),
                            target: t,
                        });
                    }
                    self.render_children(el);
                    return;
                }
                let inner = self.capture(el);
                if inner.is_empty() {
                    return;
                }
                self.start_line();
                match (&target, self.md) {
                    (Some(t), true) => {
                        self.out.push('[');
                        self.out.push_str(&inner);
                        self.out.push_str("](");
                        match t {
                            LinkTarget::Internal {
                                namespace,
                                path,
                                fragment,
                            } => {
                                self.write_internal_destination(
                                    *namespace,
                                    path,
                                    fragment.as_deref(),
                                );
                            }
                            LinkTarget::External(u) => push_destination(&mut self.out, u),
                            LinkTarget::Anchor(f) => {
                                self.out.push('#');
                                let _ = write!(self.out, "{}", uri_component(f));
                            }
                        }
                        self.out.push(')');
                    }
                    _ => self.out.push_str(&inner),
                }
                if self.record
                    && let Some(t) = target
                {
                    self.links.push(Link {
                        text: Self::plain_text(el),
                        target: t,
                    });
                }
            }
            "strong" | "b" => self.inline_wrap(el, "**", "**"),
            "em" | "i" | "cite" | "dfn" | "var" => self.inline_wrap(el, "*", "*"),
            "s" | "del" | "strike" => self.inline_wrap(el, "~~", "~~"),
            "code" | "kbd" | "samp" | "tt" => self.inline_wrap(el, "`", "`"),
            "math" => {
                if let Some(t) = math_tex(el) {
                    let t = t.trim();
                    self.start_line();
                    if self.md {
                        self.out.push('$');
                        self.out.push_str(t);
                        self.out.push('$');
                    } else {
                        self.out.push_str(t);
                    }
                }
            }
            "summary" => {
                if contains_block(el) {
                    self.render_children(el);
                    return;
                }
                let inner = self.capture(el);
                if !inner.is_empty() {
                    self.ensure_blank_line();
                    self.start_line();
                    if self.md {
                        self.out.push_str("**");
                        self.out.push_str(&inner);
                        self.out.push_str("**\n\n");
                    } else {
                        self.out.push_str(&inner);
                        self.out.push_str("\n\n");
                    }
                }
            }
            "figcaption" | "caption" => {
                let inner = self.capture(el);
                if !inner.is_empty() {
                    self.ensure_blank_line();
                    self.start_line();
                    if self.md {
                        self.out.push('*');
                        self.out.push_str(&inner);
                        self.out.push_str("*\n\n");
                    } else {
                        self.out.push_str(&inner);
                        self.out.push_str("\n\n");
                    }
                }
            }
            "tr" | "td" | "th" | "thead" | "tbody" | "tfoot" => {
                // stray table parts outside a table: render inline
                self.render_children(el);
            }
            n if is_block(n) => {
                self.ensure_blank_line();
                self.render_children(el);
                self.ensure_blank_line();
            }
            _ => self.render_children(el),
        }
    }

    fn render_list_item(&mut self, li: ElementRef<'_>) {
        let depth = self.list_stack.len().saturating_sub(1);
        let marker = match self.list_stack.last_mut() {
            Some(Some(n)) => {
                let m = format!("{n}. ");
                *n += 1;
                m
            }
            _ => "- ".to_string(),
        };
        self.ensure_newline();
        self.start_line();
        for _ in 0..depth {
            self.out.push_str("  ");
        }
        if self.md || depth > 0 {
            self.out.push_str(&marker);
        } else {
            self.out.push_str("- ");
        }
        let before = self.out.len();
        self.render_children(li);
        if self.out.len() == before {
            // empty item
            self.out.truncate(before);
            self.out.truncate(
                self.out
                    .trim_end_matches(|c: char| {
                        c == ' ' || c == '-' || c == '.' || c.is_ascii_digit()
                    })
                    .len(),
            );
        }
        self.ensure_newline();
    }

    fn cell_text(&mut self, cell: ElementRef<'_>) -> String {
        let inner = self.capture(cell);
        collapse_whitespace(&inner).replace('|', "\\|")
    }

    fn render_table(&mut self, table: ElementRef<'_>) {
        let rows: Vec<ElementRef<'_>> = table
            .select(row_selector())
            .filter(|r| {
                r.ancestors()
                    .filter_map(ElementRef::wrap)
                    .find(|a| a.value().name() == "table")
                    .is_some_and(|t| t.id() == table.id())
            })
            .collect();
        if rows.is_empty() {
            self.render_children(table);
            return;
        }
        self.ensure_blank_line();
        if let Some(cap) = table.select(caption_selector()).next() {
            let c = self.capture(cap);
            if !c.is_empty() {
                self.start_line();
                if self.md {
                    let _ = write!(self.out, "*{c}*\n\n");
                } else {
                    let _ = write!(self.out, "{c}\n\n");
                }
            }
        }
        // infobox-style tables (one label + one value per row) read better as a list
        let infobox = has_class(&table, "infobox")
            || has_class(&table, "wikitable-infobox")
            || attr(&table, "class").is_some_and(|c| c.contains("infobox"));
        let mut header_done = false;
        for row in rows {
            let cells: Vec<ElementRef<'_>> = row
                .children()
                .filter_map(ElementRef::wrap)
                .filter(|c| matches!(c.value().name(), "td" | "th"))
                .collect();
            if cells.is_empty() {
                continue;
            }
            let texts: Vec<String> = cells.iter().map(|c| self.cell_text(*c)).collect();
            if texts.iter().all(String::is_empty) {
                continue;
            }
            if infobox {
                self.start_line();
                if texts.len() == 2 && cells.first().is_some_and(|c| c.value().name() == "th") {
                    if self.md {
                        let _ = writeln!(self.out, "- **{}:** {}", texts[0], texts[1]);
                    } else {
                        let _ = writeln!(self.out, "{}: {}", texts[0], texts[1]);
                    }
                } else {
                    let joined = texts
                        .iter()
                        .filter(|t| !t.is_empty())
                        .cloned()
                        .collect::<Vec<_>>()
                        .join(" — ");
                    if self.md {
                        let _ = writeln!(self.out, "- {joined}");
                    } else {
                        let _ = writeln!(self.out, "{joined}");
                    }
                }
                continue;
            }
            self.start_line();
            if self.md {
                self.out.push_str("| ");
                self.out.push_str(&texts.join(" | "));
                self.out.push_str(" |\n");
                if !header_done {
                    self.start_line();
                    self.out.push('|');
                    for _ in &texts {
                        self.out.push_str("---|");
                    }
                    self.out.push('\n');
                }
            } else {
                self.out.push_str(&texts.join(" | "));
                self.out.push('\n');
            }
            header_done = true;
        }
        self.out.push('\n');
    }
}

/// Render `root` (an element) to Markdown (`markdown = true`) or plain text.
pub fn render(root: ElementRef<'_>, opts: &RenderOptions<'_>, markdown: bool) -> Rendered {
    render_with(root, opts, markdown, true)
}

/// Like [`render`] for the plain-text rendering of a document whose sections and links
/// come from its Markdown: they are not recorded, and the result has none.
pub fn render_text(root: ElementRef<'_>, opts: &RenderOptions<'_>) -> Rendered {
    render_with(root, opts, false, false)
}

fn render_with(
    root: ElementRef<'_>,
    opts: &RenderOptions<'_>,
    markdown: bool,
    record: bool,
) -> Rendered {
    let mut r = Renderer {
        md: markdown,
        record,
        opts,
        out: String::new(),
        sections: Vec::new(),
        links: Vec::new(),
        list_stack: Vec::new(),
        blockquote_depth: 0,
        scratch: String::new(),
    };
    r.render_element(root);
    let raw = r.out;
    // collapse runs of blank lines and trailing whitespace per line
    let mut cleaned = String::with_capacity(raw.len());
    let mut blank = 0;
    for line in raw.lines() {
        let line = line.trim_end();
        if line.is_empty() {
            blank += 1;
            if blank > 1 {
                continue;
            }
        } else {
            blank = 0;
        }
        cleaned.push_str(line);
        cleaned.push('\n');
    }
    trim_in_place(&mut cleaned);
    cleaned.push('\n');
    let output = cleaned;
    // section ranges: re-locate headings in the cleaned output by walking heading lines
    let mut sections = r.sections;
    relocate_sections(&mut sections, &output, markdown);
    if markdown {
        crate::document::assign_anchors(&mut sections);
    }
    Rendered {
        output,
        sections,
        links: r.links,
    }
}

fn relocate_sections(sections: &mut Vec<Section>, output: &str, markdown: bool) {
    let mut pos = 0usize;
    let mut i = 0usize;
    let mut needle = String::new();
    while i < sections.len() {
        let s = &sections[i];
        needle.clear();
        if markdown {
            needle.extend(std::iter::repeat_n('#', usize::from(s.level)));
            needle.push(' ');
        }
        needle.push_str(&s.title);
        needle.push('\n');
        let line_start = output[pos..]
            .find(&needle)
            .map(|off| pos + off)
            .and_then(|p| (p == 0 || output.as_bytes()[p - 1] == b'\n').then_some(p));
        match line_start {
            Some(p) => {
                sections[i].start = p;
                pos = p + needle.len();
                i += 1;
            }
            None => {
                sections.remove(i);
            }
        }
    }
    let n = sections.len();
    for i in 0..n {
        let level = sections[i].level;
        let end = sections[i + 1..]
            .iter()
            .find(|s| s.level <= level)
            .map_or(output.len(), |s| s.start);
        sections[i].end = end;
    }
}

/// Parsed selectors, by the text they were parsed from (`None`: it does not parse). Parsing
/// a CSS selector is far from free and the same few lists are used for every document.
static SELECTORS: LazyLock<RwLock<HashMap<String, Option<Arc<Selector>>>>> =
    LazyLock::new(|| RwLock::new(HashMap::new()));

/// Separates the members of a selector list in a cache key; no selector holds it.
const LIST_SEPARATOR: &str = "\u{1f}";

fn cached_selector(key: &str, build: impl FnOnce() -> Option<Selector>) -> Option<Arc<Selector>> {
    if let Some(found) = SELECTORS.read().ok().and_then(|m| m.get(key).cloned()) {
        return found;
    }
    let built = build().map(Arc::new);
    if let Ok(mut m) = SELECTORS.write() {
        m.insert(key.to_owned(), built.clone());
    }
    built
}

/// One selector, parsed once; `None` when it is not valid CSS.
fn parsed(sel: &str) -> Option<Arc<Selector>> {
    cached_selector(sel, || Selector::parse(sel).ok())
}

/// Compile the union of the valid selectors of `list` (as `a, b, c`).
pub(crate) fn compile_union(list: &[&str]) -> Option<Selector> {
    if list.is_empty() {
        return None;
    }
    let valid: Vec<&str> = list
        .iter()
        .copied()
        .filter(|s| Selector::parse(s).is_ok())
        .collect();
    if valid.is_empty() {
        return None;
    }
    Selector::parse(&valid.join(", ")).ok()
}

/// The union of the selectors of `list` that parse (as `a, b, c`), parsed once, so that
/// matching them is one walk of the document instead of one per selector.
fn parsed_union(list: &[&str]) -> Option<Arc<Selector>> {
    if list.is_empty() {
        return None;
    }
    let key = list.join(LIST_SEPARATOR);
    cached_selector(&key, || compile_union(list))
}

/// A selector the renderer itself uses, parsed on first use.
macro_rules! builtin_selector {
    ($name:ident, $css:literal) => {
        fn $name() -> &'static Selector {
            static SELECTOR: LazyLock<Selector> = LazyLock::new(|| Selector::parse($css).unwrap());
            &SELECTOR
        }
    };
}

builtin_selector!(code_selector, "code");
builtin_selector!(row_selector, "tr");
builtin_selector!(caption_selector, "caption");
builtin_selector!(body_selector, "body");
builtin_selector!(title_selector, "title");

/// Parse HTML and detach every element matching `prune`.
pub(crate) fn prepare_with_selector(html: &str, prune: Option<&Selector>) -> Html {
    let mut doc = Html::parse_document(html);
    if let Some(union) = prune {
        let to_remove: Vec<_> = doc.select(union).map(|e| e.id()).collect();
        for id in to_remove {
            if let Some(mut node) = doc.tree.get_mut(id) {
                node.detach();
            }
        }
    }
    doc
}

/// Parse HTML, remove `prune` selectors, and pick the first matching `content` selector.
pub fn prepare(html: &str, content: &[&str], prune: &[&str]) -> Html {
    let _ = content;
    let union = parsed_union(prune);
    prepare_with_selector(html, union.as_deref())
}

/// The element to render: first selector that matches, else `<body>`, else the root.
pub fn content_root<'a>(doc: &'a Html, content: &[&str]) -> ElementRef<'a> {
    for sel in content {
        if let Some(s) = parsed(sel)
            && let Some(el) = doc.select(&s).next()
        {
            return el;
        }
    }
    if let Some(el) = doc.select(body_selector()).next() {
        return el;
    }
    doc.root_element()
}

/// `<title>` text, if any.
pub fn html_title(doc: &Html) -> Option<String> {
    let t = collapse_text(doc.select(title_selector()).next()?.text());
    (!t.is_empty()).then_some(t)
}
