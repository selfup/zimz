// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Regis Boudinot

use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use clap::{Parser, Subcommand};
use zimz_search::{DEFAULT_CLUSTER_CACHE_MB, DEFAULT_EXTRACT_CACHE_MB, Library, LibraryConfig};

#[derive(Parser)]
#[command(
    name = "zimz",
    version,
    about = "Inspect, search and extract ZIM archives; serve a directory of them over MCP"
)]
pub(crate) struct Cli {
    #[command(subcommand)]
    pub(crate) cmd: Cmd,
}

#[derive(Subcommand)]
pub(crate) enum Cmd {
    /// Show header, metadata, listings and embedded-index information
    Info { zim: PathBuf },
    /// List entries (path order by default)
    Ls {
        zim: PathBuf,
        /// Restrict to one namespace (e.g. C, M, W, X, A)
        #[arg(long)]
        ns: Option<char>,
        /// Walk the title-ordered listing instead of path order
        #[arg(long)]
        title: bool,
        /// Only entries whose path (or title, with --title) starts with this prefix
        #[arg(long)]
        prefix: Option<String>,
        /// Maximum number of entries to print (0 = all)
        #[arg(long, default_value_t = 50)]
        limit: usize,
    },
    /// Write an entry's content to stdout
    Cat {
        zim: PathBuf,
        /// Entry path: `C/foo`, `A/foo`, or a bare path resolved like libzim does
        path: String,
        /// Do not follow redirects
        #[arg(long)]
        no_follow: bool,
    },
    /// Check structure and optionally the checksum / every cluster
    Check {
        zim: PathBuf,
        /// Also verify the MD5 checksum (reads the whole file)
        #[arg(long)]
        checksum: bool,
        /// Also decode every cluster
        #[arg(long)]
        clusters: bool,
    },
    /// Extract an entry as Markdown (default), plain text, or an outline
    Extract {
        zim: PathBuf,
        path: String,
        /// Plain text instead of Markdown
        #[arg(long)]
        text: bool,
        /// Print the heading outline only
        #[arg(long)]
        outline: bool,
        /// Print one section (index or title prefix)
        #[arg(long)]
        section: Option<String>,
        /// Prefix for internal links, e.g. `zim://wikipedia/`
        #[arg(long)]
        link_prefix: Option<String>,
    },
    /// Full-text search: one archive's embedded index, or federated over a directory
    Search {
        /// A `.zim` file or a directory of them
        zim: PathBuf,
        query: String,
        /// Number of results
        #[arg(short = 'n', long, default_value_t = 10)]
        limit: usize,
        /// Skip this many results (single archive only)
        #[arg(long, default_value_t = 0)]
        offset: usize,
        /// Match any term instead of all terms (single archive only)
        #[arg(long)]
        any: bool,
        /// Restrict to archives matching these names or globs (directory only)
        #[arg(long = "archive", value_name = "NAME")]
        archives: Vec<String>,
        /// Cursor from a previous run to fetch the next page (directory only)
        #[arg(long)]
        cursor: Option<String>,
        /// Snippet length in characters, 0 to disable (directory only)
        #[arg(long, default_value_t = 300)]
        snippet_chars: usize,
        /// Print the response as JSON (directory only)
        #[arg(long)]
        json: bool,
        /// Print timings to stderr
        #[arg(long)]
        time: bool,
    },
    /// Title suggestions (type-ahead): one archive, or federated over a directory
    Suggest {
        /// A `.zim` file or a directory of them
        zim: PathBuf,
        prefix: String,
        #[arg(short = 'n', long, default_value_t = 10)]
        limit: usize,
        /// Print the response as JSON (directory only)
        #[arg(long)]
        json: bool,
        /// Print timings to stderr
        #[arg(long)]
        time: bool,
    },
    /// Search a directory and pack the best excerpts under a character budget
    Context {
        /// A directory of `.zim` files (or one file)
        zim: PathBuf,
        query: String,
        #[arg(long, default_value_t = 12_000)]
        budget: usize,
        #[arg(long, default_value_t = 1_500)]
        per_hit: usize,
        #[arg(long, default_value_t = 6)]
        max_hits: usize,
        #[arg(long = "archive", value_name = "NAME")]
        archives: Vec<String>,
        #[arg(long)]
        json: bool,
    },
    /// List the archives of a directory as the MCP server sees them
    Archives {
        #[command(flatten)]
        lib: LibraryArgs,
        /// Substring filter over name, title, description, language, tags
        #[arg(long)]
        filter: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Serve the library to AI agents over MCP (stdio by default, or HTTP with --http)
    Mcp {
        #[command(flatten)]
        lib: LibraryArgs,
        /// Serve streamable HTTP at ADDR instead of stdio (default 127.0.0.1:8765;
        /// bind 0.0.0.0:8765 for the LAN, which requires --token)
        #[arg(long, value_name = "ADDR", num_args = 0..=1, default_missing_value = "127.0.0.1:8765")]
        http: Option<std::net::SocketAddr>,
        /// Bearer token HTTP clients must send (`Authorization: Bearer …`)
        #[arg(long, env = "ZIMZ_TOKEN", hide_env_values = true)]
        token: Option<String>,
        /// Extra Host header values to accept over HTTP (repeatable)
        #[arg(long = "allowed-host", value_name = "HOST")]
        allowed_hosts: Vec<String>,
        /// Browser origins allowed to call the HTTP endpoint (repeatable)
        #[arg(long = "allowed-origin", value_name = "ORIGIN")]
        allowed_origins: Vec<String>,
        /// Tool calls to run at once; more wait their turn (default: one per CPU core).
        /// Bounds memory under load: each running call may decode a cluster.
        #[arg(long, value_name = "N")]
        max_concurrent_calls: Option<std::num::NonZeroUsize>,
    },
    /// Write an embedded Xapian index blob to a file
    DumpIndex {
        zim: PathBuf,
        /// `fulltext` or `title`
        #[arg(long, default_value = "fulltext")]
        kind: String,
        #[arg(short, long)]
        output: PathBuf,
    },
}

/// Where the MCP server and the directory-level commands find archives.
#[derive(clap::Args)]
pub(crate) struct LibraryArgs {
    /// Directory of ZIM files (repeatable; scanned recursively unless --no-recursive)
    #[arg(long = "zim-dir", value_name = "DIR")]
    pub(crate) zim_dirs: Vec<PathBuf>,
    /// Single ZIM file (repeatable)
    #[arg(long = "zim", value_name = "FILE")]
    pub(crate) zims: Vec<PathBuf>,
    /// Do not descend into subdirectories
    #[arg(long)]
    pub(crate) no_recursive: bool,
    /// Total budget for decoded clusters; one pool for all archives
    #[arg(long, default_value_t = DEFAULT_CLUSTER_CACHE_MB, value_name = "MB")]
    pub(crate) cluster_cache_mb: usize,
    /// Budget for extracted articles (Markdown + text)
    #[arg(long, default_value_t = DEFAULT_EXTRACT_CACHE_MB, value_name = "MB")]
    pub(crate) extract_cache_mb: usize,
    /// Ranking weight for archives matching a glob, e.g. `wikipedia_*=2` (repeatable)
    #[arg(long = "priority", value_name = "GLOB=WEIGHT")]
    pub(crate) priorities: Vec<String>,
}

impl LibraryArgs {
    pub(crate) fn from_path(path: &Path) -> Self {
        let (zim_dirs, zims) = if path.is_dir() {
            (vec![path.to_path_buf()], Vec::new())
        } else {
            (Vec::new(), vec![path.to_path_buf()])
        };
        Self {
            zim_dirs,
            zims,
            no_recursive: false,
            cluster_cache_mb: DEFAULT_CLUSTER_CACHE_MB,
            extract_cache_mb: DEFAULT_EXTRACT_CACHE_MB,
            priorities: Vec::new(),
        }
    }

    pub(crate) fn config(&self) -> anyhow::Result<LibraryConfig> {
        if self.zim_dirs.is_empty() && self.zims.is_empty() {
            bail!("give at least one --zim-dir or --zim");
        }
        let mut priorities = Vec::new();
        for p in &self.priorities {
            let (glob, weight) = p
                .split_once('=')
                .with_context(|| format!("--priority {p:?}: expected GLOB=WEIGHT"))?;
            let weight: f64 = weight
                .parse()
                .with_context(|| format!("--priority {p:?}: bad weight"))?;
            priorities.push((glob.to_string(), weight));
        }
        Ok(LibraryConfig {
            dirs: self.zim_dirs.clone(),
            files: self.zims.clone(),
            recursive: !self.no_recursive,
            cluster_cache_bytes: self.cluster_cache_mb.saturating_mul(1 << 20),
            extract_cache_bytes: self.extract_cache_mb.saturating_mul(1 << 20),
            priorities,
            ..LibraryConfig::default()
        })
    }

    pub(crate) fn open(&self) -> anyhow::Result<Library> {
        let library = Library::scan(self.config()?).context("scanning the library")?;
        for f in library.failures() {
            eprintln!("warning: {}: {}", f.file, f.error);
        }
        if library.is_empty() {
            bail!("no archives found");
        }
        Ok(library)
    }
}
