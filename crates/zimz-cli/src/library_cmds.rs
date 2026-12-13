// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Regis Boudinot

use std::io::Write;
use std::path::Path;
use std::time::Instant;

use crate::archive_cmds;
use crate::cli::LibraryArgs;

pub(crate) fn suggest_any(
    zim: &Path,
    prefix: &str,
    limit: usize,
    json: bool,
    time: bool,
) -> anyhow::Result<()> {
    if zim.is_dir() {
        library_suggest(zim, prefix, limit, json, time)
    } else {
        archive_cmds::suggest_cmd(zim, prefix, limit, time)
    }
}

pub(crate) fn mcp_cmd(
    lib: &LibraryArgs,
    http: Option<&zimz_mcp::HttpOptions>,
    max_concurrent_calls: Option<std::num::NonZeroUsize>,
) -> anyhow::Result<()> {
    let max_concurrent_calls = max_concurrent_calls.map(std::num::NonZeroUsize::get);
    zimz_mcp::init_logging();
    let library = lib.open()?;
    match http {
        Some(opts) => zimz_mcp::run_http(library, opts, max_concurrent_calls),
        None => zimz_mcp::run_stdio(library, max_concurrent_calls),
    }
    .map_err(|e| anyhow::anyhow!("{e}"))
}

fn print_response<T: serde::Serialize>(
    value: &T,
    json: bool,
    text: impl FnOnce(&T) -> String,
) -> anyhow::Result<()> {
    let out = std::io::stdout();
    let mut w = out.lock();
    if json {
        serde_json::to_writer_pretty(&mut w, value)?;
        writeln!(w)?;
    } else {
        w.write_all(text(value).as_bytes())?;
    }
    Ok(())
}

pub(crate) struct DirSearch {
    pub(crate) limit: usize,
    pub(crate) archives: Vec<String>,
    pub(crate) cursor: Option<String>,
    pub(crate) snippet_chars: usize,
    pub(crate) json: bool,
    pub(crate) time: bool,
}

pub(crate) fn library_search(dir: &Path, query: &str, opts: DirSearch) -> anyhow::Result<()> {
    let DirSearch {
        limit,
        archives,
        cursor,
        snippet_chars,
        json,
        time,
    } = opts;
    let t0 = Instant::now();
    let library = LibraryArgs::from_path(dir).open()?;
    let t1 = Instant::now();
    let mut req = zimz_search::SearchRequest::new(query);
    req.limit = limit;
    req.archives = archives;
    req.cursor = cursor;
    req.snippet_chars = snippet_chars;
    let res = library.search(&req)?;
    if time {
        eprintln!(
            "scan {} archives {:.1?}, search {:.1?}",
            library.len(),
            t1 - t0,
            t1.elapsed()
        );
    }
    print_response(&res, json, zimz_mcp::render::search)
}

fn library_suggest(
    dir: &Path,
    prefix: &str,
    limit: usize,
    json: bool,
    time: bool,
) -> anyhow::Result<()> {
    let t0 = Instant::now();
    let library = LibraryArgs::from_path(dir).open()?;
    let t1 = Instant::now();
    let res = library.suggest(&zimz_search::SuggestRequest {
        prefix: prefix.to_string(),
        archives: Vec::new(),
        language: None,
        category: None,
        limit,
    })?;
    if time {
        eprintln!(
            "scan {} archives {:.1?}, suggest {:.1?}",
            library.len(),
            t1 - t0,
            t1.elapsed()
        );
    }
    print_response(&res, json, zimz_mcp::render::suggest)
}

pub(crate) fn context_cmd(
    path: &Path,
    query: &str,
    budget: usize,
    per_hit: usize,
    max_hits: usize,
    archives: Vec<String>,
    json: bool,
) -> anyhow::Result<()> {
    let library = LibraryArgs::from_path(path).open()?;
    let mut req = zimz_search::ContextRequest::new(query);
    req.budget_chars = budget;
    req.per_hit_chars = per_hit;
    req.max_hits = max_hits;
    req.archives = archives;
    let res = library.context(&req)?;
    print_response(&res, json, zimz_mcp::render::context)
}

pub(crate) fn archives_cmd(
    lib: &LibraryArgs,
    filter: Option<&str>,
    json: bool,
) -> anyhow::Result<()> {
    let library = lib.open()?;
    let res = library.list_archives(filter, None, None);
    print_response(&res, json, zimz_mcp::render::archives)
}
