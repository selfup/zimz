// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Regis Boudinot

use std::io::Write;
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use anyhow::{Context, bail};
use zimz_core::integrity::{self, Check};
use zimz_core::{Archive, Dirent, DirentKind, TitleIndex};
use zimz_glass::search::{Op, Query};
use zimz_mcp::render::human_bytes;

fn open(path: &Path) -> anyhow::Result<Archive> {
    Archive::open(path).with_context(|| format!("opening {}", path.display()))
}

fn resolve_entry_arg(archive: &Archive, entry_path: &str) -> anyhow::Result<Arc<Dirent>> {
    match archive.entry_by_long_path(entry_path)? {
        Some(e) => Ok(e),
        None => archive
            .entry_by_path_compat(entry_path)?
            .with_context(|| format!("entry not found: {entry_path}")),
    }
}

fn human(bytes: u64) -> String {
    human_bytes(bytes, 2)
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes
        .iter()
        .fold(String::with_capacity(bytes.len() * 2), |mut s, b| {
            let _ = write!(s, "{b:02x}");
            s
        })
}

pub(crate) fn info(path: &Path) -> anyhow::Result<()> {
    let archive = open(path)?;
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    info_summary(&archive, &mut out)?;
    info_metadata(&archive, &mut out)
}

fn info_summary(archive: &Archive, out: &mut impl Write) -> anyhow::Result<()> {
    let header = archive.header();
    writeln!(out, "file:        {}", archive.describe())?;
    writeln!(
        out,
        "size:        {} ({} bytes)",
        human(archive.size()),
        archive.size()
    )?;
    writeln!(
        out,
        "zim version: {}.{}  ({} namespace scheme)",
        header.major,
        header.minor,
        if archive.uses_new_namespace_scheme() {
            "new C/M/W/X"
        } else {
            "old A/I/M/-"
        }
    )?;
    writeln!(out, "uuid:        {}", archive.uuid())?;
    writeln!(
        out,
        "entries:     {}   clusters: {}   mime types: {}",
        header.entry_count,
        header.cluster_count,
        archive.mime_list().len()
    )?;
    let namespaces: Vec<String> = archive
        .namespaces()?
        .iter()
        .map(|&n| (n as char).to_string())
        .collect();
    writeln!(out, "namespaces:  {}", namespaces.join(" "))?;
    let title_index = match archive.title_index() {
        TitleIndex::None => "none".to_string(),
        TitleIndex::Header { count, .. } => {
            format!("header title pointer list, {count} entries (all namespaces)")
        }
        TitleIndex::FrontArticles { count, .. } => {
            format!("X/listing/titleOrdered/v1, {count} front articles")
        }
    };
    writeln!(out, "title index: {title_index}")?;
    writeln!(out, "articles:    {}", archive.article_count()?)?;
    match archive.main_entry()? {
        Some(entry) => {
            let target = archive.resolve(&entry)?;
            writeln!(
                out,
                "main page:   {} -> {} [{}]",
                entry.full_path(),
                target.full_path(),
                target.title()
            )?;
        }
        None => writeln!(out, "main page:   none")?,
    }
    match archive.fulltext_index()? {
        Some(da) => writeln!(
            out,
            "fulltext idx: {} at offset {}",
            human(da.len),
            da.offset
        )?,
        None => writeln!(out, "fulltext idx: none")?,
    }
    match archive.title_xapian_index()? {
        Some(da) => writeln!(
            out,
            "title idx:    {} at offset {}",
            human(da.len),
            da.offset
        )?,
        None => writeln!(out, "title idx:    none")?,
    }
    match archive.stored_checksum() {
        Ok(sum) => writeln!(out, "checksum:    {}", hex(&sum))?,
        Err(_) => writeln!(out, "checksum:    none")?,
    }
    Ok(())
}

fn info_metadata(archive: &Archive, out: &mut impl Write) -> anyhow::Result<()> {
    writeln!(out, "metadata:")?;
    for key in archive.metadata_keys()? {
        let value = archive.metadata(&key)?.unwrap_or_default();
        if key.starts_with("Illustration") || value.iter().any(|&b| b < 9) {
            writeln!(out, "  {key:<18} <{} bytes binary>", value.len())?;
        } else {
            let text = String::from_utf8_lossy(&value).replace('\n', " ");
            let shown: String = text.chars().take(100).collect();
            let ellipsis = if text.chars().count() > 100 {
                "…"
            } else {
                ""
            };
            writeln!(out, "  {key:<18} {shown}{ellipsis}")?;
        }
    }
    let mut counter = archive.counter()?;
    if !counter.is_empty() {
        counter.sort_by_key(|entry| std::cmp::Reverse(entry.1));
        let top: Vec<String> = counter
            .iter()
            .take(6)
            .map(|(m, n)| format!("{m}={n}"))
            .collect();
        writeln!(out, "counter (top): {}", top.join("  "))?;
    }
    Ok(())
}

pub(crate) fn ls(
    path: &Path,
    ns: Option<char>,
    by_title: bool,
    prefix: Option<&str>,
    limit: usize,
) -> anyhow::Result<()> {
    let a = open(path)?;
    let out = std::io::stdout();
    let mut w = std::io::BufWriter::new(out.lock());
    let max = if limit == 0 { usize::MAX } else { limit };
    let describe = |d: &Dirent| -> String {
        match d.kind {
            DirentKind::Item { cluster, blob } => {
                format!("{} c{cluster}/b{blob}", a.mime_type(d).unwrap_or("?"))
            }
            DirentKind::Redirect { target } => format!("-> #{target}"),
            DirentKind::LinkTarget => "linktarget".into(),
            DirentKind::Deleted => "deleted".into(),
        }
    };
    if by_title {
        let ns = ns.map_or(a.content_namespace(), |c| c as u8);
        let range = a.find_title_prefix(ns, prefix.unwrap_or(""))?;
        for pos in range.take(max) {
            let d = a.entry_by_title_position(pos)?;
            writeln!(w, "{}\t{}\t{}", d.full_path(), d.title(), describe(&d))?;
        }
        return Ok(());
    }
    let range = match ns {
        Some(c) => a.namespace_range(c as u8)?,
        None => 0..a.entry_count(),
    };
    let mut printed = 0;
    for d in a.entries_in(range) {
        let d = d?;
        if let Some(p) = prefix
            && !d.path.starts_with(p)
        {
            continue;
        }
        writeln!(w, "{}\t{}\t{}", d.full_path(), d.title(), describe(&d))?;
        printed += 1;
        if printed >= max {
            break;
        }
    }
    Ok(())
}

pub(crate) fn cat(path: &Path, entry_path: &str, follow: bool) -> anyhow::Result<()> {
    let a = open(path)?;
    let d = resolve_entry_arg(&a, entry_path)?;
    let d = if follow { a.resolve(&d)? } else { d };
    if !d.is_item() {
        bail!(
            "{} is a redirect to #{}",
            d.full_path(),
            d.redirect_target().unwrap_or(0)
        );
    }
    let data = a.item_data(&d)?;
    let out = std::io::stdout();
    let mut w = out.lock();
    w.write_all(&data)?;
    w.flush()?;
    Ok(())
}

pub(crate) fn check(path: &Path, checksum: bool, clusters: bool) -> anyhow::Result<()> {
    let a = open(path)?;
    let mut checks: Vec<Check> = Check::QUICK.to_vec();
    if clusters {
        checks.push(Check::Clusters);
    }
    if checksum {
        checks.push(Check::Checksum);
    }
    let problems = integrity::run(&a, &checks);
    if problems.is_empty() {
        println!("ok: {} ({} checks)", a.describe(), checks.len());
        return Ok(());
    }
    for p in &problems {
        println!("{:?}: {}", p.check, p.message);
    }
    bail!("{} problem(s) found", problems.len());
}

pub(crate) fn extract_cmd(
    path: &Path,
    entry_path: &str,
    text: bool,
    outline: bool,
    section: Option<&str>,
    link_prefix: Option<&str>,
) -> anyhow::Result<()> {
    let archive = open(path)?;
    let entry = resolve_entry_arg(&archive, entry_path)?;
    let adapter = zimz_extract::detect_adapter(&archive);
    let doc = zimz_extract::extract(&archive, &entry, adapter, link_prefix)?;
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    if outline {
        writeln!(
            out,
            "{} ({:?}, {} words, {} links, from {})",
            doc.title,
            doc.adapter,
            doc.word_count,
            doc.links.len(),
            doc.source_path
        )?;
        for o in doc.outline() {
            writeln!(
                out,
                "{:>3}. {}{} ({} chars)",
                o.index,
                "  ".repeat(usize::from(o.level.saturating_sub(1))),
                o.title,
                o.chars
            )?;
        }
        return Ok(());
    }
    let body = match section {
        Some(name) => {
            let idx = doc
                .find_section(name)
                .with_context(|| format!("no section matching {name:?}"))?;
            doc.section_markdown(idx).unwrap_or_default()
        }
        None if text => &doc.text,
        None => &doc.markdown,
    };
    out.write_all(body.as_bytes())?;
    out.flush()?;
    Ok(())
}

pub(crate) fn search(
    path: &Path,
    query: &str,
    limit: usize,
    offset: usize,
    any: bool,
    time: bool,
) -> anyhow::Result<()> {
    let t0 = Instant::now();
    let archive = open(path)?;
    let da = archive
        .fulltext_index()?
        .with_context(|| "archive has no fulltext index")?;
    let bytes = archive.source().slice(da.offset, da.len as usize)?;
    let db = zimz_glass::GlassDb::open(&bytes)?;
    let language = db
        .metadata_string("language")?
        .or(archive.metadata_string("Language")?);
    let analyzer = zimz_glass::Analyzer::new(language.as_deref());
    let q = Query::parse(&analyzer, query, if any { Op::Or } else { Op::And });
    let t1 = Instant::now();
    let results = zimz_glass::search::search(&db, &q, offset, limit)?;
    let t2 = Instant::now();
    let title_slot = db.value_slot("title")?.unwrap_or(0);
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    let terms: Vec<&str> = q.terms.iter().map(|t| t.term.as_str()).collect();
    writeln!(
        out,
        "{} matches for {:?} (terms: {})",
        results.total,
        query,
        terms.join(" ")
    )?;
    for (i, hit) in results.hits.iter().enumerate() {
        let data = db.docdata_string(hit.docid)?.unwrap_or_default();
        let entry_path = if archive.uses_new_namespace_scheme() {
            data.strip_prefix("C/").unwrap_or(&data).to_string()
        } else {
            data.clone()
        };
        let title = archive
            .entry_by_path_compat(&entry_path)?
            .map(|e| e.title().to_string())
            .or(db.value_string(hit.docid, title_slot)?)
            .unwrap_or_default();
        writeln!(
            out,
            "{:>3}. {:>3}%  {}  [{}]",
            offset + i + 1,
            hit.percent,
            title,
            entry_path
        )?;
    }
    if time {
        eprintln!(
            "open+parse {:.1?}, search {:.1?}, total {:.1?}",
            t1 - t0,
            t2 - t1,
            t0.elapsed()
        );
    }
    Ok(())
}

pub(crate) fn suggest_cmd(
    path: &Path,
    prefix: &str,
    limit: usize,
    time: bool,
) -> anyhow::Result<()> {
    let t0 = Instant::now();
    let archive = open(path)?;
    let da = archive
        .title_xapian_index()?
        .with_context(|| "archive has no title index")?;
    let bytes = archive.source().slice(da.offset, da.len as usize)?;
    let db = zimz_glass::GlassDb::open(&bytes)?;
    let language = db
        .metadata_string("language")?
        .or(archive.metadata_string("Language")?);
    let analyzer = zimz_glass::Analyzer::new(language.as_deref());
    let t1 = Instant::now();
    let results = zimz_glass::suggest::suggest(&db, &analyzer, prefix, 0, limit)?;
    let t2 = Instant::now();
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    writeln!(out, "{} matching titles for {prefix:?}", results.total)?;
    for (i, s) in results.hits.iter().enumerate() {
        let p = if archive.uses_new_namespace_scheme() {
            s.path.strip_prefix("C/").unwrap_or(&s.path)
        } else {
            &s.path
        };
        let target = s
            .target_path
            .as_deref()
            .filter(|t| *t != p)
            .map_or_default(|t| format!(" -> {t}"));
        writeln!(out, "{:>3}. {}  [{p}]{target}", i + 1, s.title)?;
    }
    if time {
        eprintln!(
            "open+parse {:.1?}, suggest {:.1?}, total {:.1?}",
            t1 - t0,
            t2 - t1,
            t0.elapsed()
        );
    }
    Ok(())
}

pub(crate) fn dump_index(path: &Path, kind: &str, output: &Path) -> anyhow::Result<()> {
    let a = open(path)?;
    let da = match kind {
        "fulltext" => a.fulltext_index()?,
        "title" => a.title_xapian_index()?,
        other => bail!("unknown index kind {other:?} (use fulltext or title)"),
    }
    .with_context(|| format!("archive has no {kind} index"))?;
    let mut f = std::fs::File::create(output)?;
    let mut pos = 0u64;
    while pos < da.len {
        let n = (da.len - pos).min(8 << 20) as usize;
        let chunk = a.source().slice(da.offset + pos, n)?;
        f.write_all(&chunk)?;
        pos += n as u64;
    }
    println!("wrote {} bytes to {}", da.len, output.display());
    Ok(())
}
