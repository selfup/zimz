// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Regis Boudinot

mod archive_cmds;
mod cli;
mod library_cmds;

use clap::Parser;

use crate::cli::{Cli, Cmd};
use crate::library_cmds::DirSearch;

fn main() -> anyhow::Result<()> {
    match run() {
        // `zimz … | head` closes the pipe early; that is not an error worth reporting.
        Err(e)
            if e.root_cause()
                .downcast_ref::<std::io::Error>()
                .is_some_and(|io| io.kind() == std::io::ErrorKind::BrokenPipe) =>
        {
            Ok(())
        }
        other => other,
    }
}

fn run() -> anyhow::Result<()> {
    let cli = Cli::parse();
    match cli.cmd {
        Cmd::Info { zim } => archive_cmds::info(&zim),
        Cmd::Ls {
            zim,
            ns,
            title,
            prefix,
            limit,
        } => archive_cmds::ls(&zim, ns, title, prefix.as_deref(), limit),
        Cmd::Cat {
            zim,
            path,
            no_follow,
        } => archive_cmds::cat(&zim, &path, !no_follow),
        Cmd::Check {
            zim,
            checksum,
            clusters,
        } => archive_cmds::check(&zim, checksum, clusters),
        Cmd::Search {
            zim,
            query,
            limit,
            offset,
            any,
            archives,
            cursor,
            snippet_chars,
            json,
            time,
        } => {
            if zim.is_dir() {
                let opts = DirSearch {
                    limit,
                    archives,
                    cursor,
                    snippet_chars,
                    json,
                    time,
                };
                library_cmds::library_search(&zim, &query, opts)
            } else {
                archive_cmds::search(&zim, &query, limit, offset, any, time)
            }
        }
        Cmd::Suggest {
            zim,
            prefix,
            limit,
            json,
            time,
        } => library_cmds::suggest_any(&zim, &prefix, limit, json, time),
        Cmd::Context {
            zim,
            query,
            budget,
            per_hit,
            max_hits,
            archives,
            json,
        } => library_cmds::context_cmd(&zim, &query, budget, per_hit, max_hits, archives, json),
        Cmd::Archives { lib, filter, json } => {
            library_cmds::archives_cmd(&lib, filter.as_deref(), json)
        }
        Cmd::Mcp {
            lib,
            http,
            token,
            allowed_hosts,
            allowed_origins,
            max_concurrent_calls,
        } => {
            let opts = http.map(|bind| zimz_mcp::HttpOptions {
                bind,
                token,
                allowed_hosts,
                allowed_origins,
                ..zimz_mcp::HttpOptions::default()
            });
            library_cmds::mcp_cmd(&lib, opts.as_ref(), max_concurrent_calls)
        }
        Cmd::Extract {
            zim,
            path,
            text,
            outline,
            section,
            link_prefix,
        } => archive_cmds::extract_cmd(
            &zim,
            &path,
            text,
            outline,
            section.as_deref(),
            link_prefix.as_deref(),
        ),
        Cmd::DumpIndex { zim, kind, output } => archive_cmds::dump_index(&zim, &kind, &output),
    }
}
