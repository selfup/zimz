// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Regis Boudinot

//! `zimz-mcp` serves a [`zimz_search::Library`] over the Model Context Protocol (stdio
//! or streamable HTTP) so agents can search a directory of ZIM archives and read articles
//! from them.
#![allow(clippy::doc_markdown)]

pub mod dto;
pub mod http;
pub mod render;
pub mod server;

use std::sync::Arc;

pub use http::HttpOptions;
use rmcp::ServiceExt;
pub use server::{INSTRUCTIONS, ServerOptions, ZimServer};
use zimz_search::Library;

pub type BoxError = Box<dyn std::error::Error + Send + Sync + 'static>;

/// Log to stderr (stdout carries the protocol). Level from `ZIMZ_LOG`, then
/// `RUST_LOG`, default `info`.
pub fn init_logging() {
    use tracing_subscriber::EnvFilter;
    let filter = EnvFilter::try_from_env("ZIMZ_LOG")
        .or_else(|_| EnvFilter::try_from_default_env())
        .unwrap_or_else(|_| EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .with_target(false)
        .try_init();
}

fn build_runtime() -> Result<tokio::runtime::Runtime, BoxError> {
    Ok(tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?)
}

fn log_ready(server: &ZimServer, message: &'static str) {
    tracing::info!(
        archives = server.library().len(),
        failures = server.library().failures().len(),
        "{message}"
    );
}

/// Serve `library` over streamable HTTP until Ctrl-C. Full archive verification is
/// disabled on this transport (it reads whole archives on request).
///
/// `max_concurrent_calls` caps tool calls running at once (default: one per CPU core).
pub fn run_http(
    library: Library,
    opts: &HttpOptions,
    max_concurrent_calls: Option<usize>,
) -> Result<(), BoxError> {
    let server = ZimServer::with_options(
        Arc::new(library),
        ServerOptions {
            allow_full_verify: false,
            ..server_options(max_concurrent_calls)
        },
    );
    log_ready(&server, "library scanned");
    build_runtime()?.block_on(http::serve(server, opts))
}

fn server_options(max_concurrent_calls: Option<usize>) -> ServerOptions {
    let defaults = ServerOptions::default();
    ServerOptions {
        max_concurrent_calls: max_concurrent_calls.unwrap_or(defaults.max_concurrent_calls),
        ..defaults
    }
}

/// Serve `library` on stdin/stdout until the client disconnects.
///
/// `max_concurrent_calls` caps tool calls running at once (default: one per CPU core).
pub fn run_stdio(library: Library, max_concurrent_calls: Option<usize>) -> Result<(), BoxError> {
    build_runtime()?.block_on(async move {
        let server =
            ZimServer::with_options(Arc::new(library), server_options(max_concurrent_calls));
        log_ready(&server, "zimz MCP server ready on stdio");
        let running = server.serve(rmcp::transport::stdio()).await?;
        let reason = running.waiting().await?;
        tracing::info!(?reason, "zimz MCP server stopped");
        Ok(())
    })
}
