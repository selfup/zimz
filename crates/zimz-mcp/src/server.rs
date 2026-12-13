// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Regis Boudinot

//! The MCP handler: ten read-only tools and the `zim://` resources.

use std::fmt::Write as _;
use std::future::Future;
use std::sync::Arc;

use base64::Engine as _;
use rmcp::handler::server::common::schema_for_output;
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{
    CallToolResult, ContentBlock, Implementation, ListResourceTemplatesResult, ListResourcesResult,
    PaginatedRequestParams, ReadResourceRequestParams, ReadResourceResponse, ReadResourceResult,
    Resource, ResourceContents, ResourceTemplate, ServerCapabilities, ServerConfig,
};
use rmcp::service::RequestContext;
use rmcp::{ErrorData as McpError, RoleServer, ServerHandler, tool, tool_handler, tool_router};
use serde::{Deserialize, Serialize};
use zimz_search::{
    ArchiveInfo, ArticleRequest, ContextRequest, Error, FindRequest, Format, HealthRequest,
    ImageKind, ImageRequest, ImageResponse, Library, LinksRequest, ScanFailure, SearchRequest,
    SuggestRequest,
};

use crate::{dto, render};

/// Shown to the client at `initialize`; tells the agent how to use the tools. Each tool
/// description repeats its own routing advice, because not every client shows this text.
pub const INSTRUCTIONS: &str = "zimz serves offline ZIM archives (Wikipedia, DevDocs, \
Gutenberg, LibreTexts, ...). For a question call `context` first: it returns the most relevant \
excerpts with `zim://archive/path#Section` citations. Use `search` for a ranked list or paging, \
`suggest` when you know the start of a title, `find_in_article` to locate words inside one long \
document, and `outline` plus `read_article` (with `section`) to read it; pass a citation unchanged as `path`. \
Article Markdown links each image as `![alt](zim://archive/path)`: call `read_image` with that \
destination only when you need to see the picture. Narrow with `archives` (names or globs \
such as `devdocs_*`), `language` or `category` to save time. Output is truncated at limits and says how to continue. \
Cite sources by their `zim://` URI.";

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ListArchivesParams {
    /// Case-insensitive substring matched against name, title, description, creator,
    /// flavour, language, category and tags, e.g. `rust` or `wikipedia`. Omit to list
    /// everything.
    #[serde(default)]
    pub filter: Option<String>,
    /// Only archives in this ISO 639-3 language, e.g. `eng` or `fra`.
    #[serde(default)]
    pub language: Option<String>,
    /// Only archives of this category, e.g. `wikipedia`, `devdocs`, `gutenberg`.
    #[serde(default)]
    pub category: Option<String>,
    /// `brief` (default): name, title, language, category, date, article count, size,
    /// search mode and a short description. `full`: also file path, uuid, index sizes,
    /// main page and other catalogue fields (several times larger).
    #[serde(default)]
    pub detail: Detail,
}

/// How much of each archive `list_archives` returns.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum Detail {
    /// Fields an agent needs to choose archives (default).
    #[default]
    Brief,
    /// Every catalogue field.
    Full,
}

#[derive(Debug, Serialize, schemars::JsonSchema)]
pub struct ListArchivesResponse {
    pub archives: Vec<ArchiveInfo>,
    pub count: usize,
    /// Files that could not be opened when the library was scanned.
    pub failures: Vec<ScanFailure>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct EntryParams {
    /// Archive name from `list_archives` or a search hit. Optional when `path` is a
    /// `zim://` citation; if both are given they must name the same archive.
    #[serde(default)]
    pub archive: String,
    /// A `zim://archive/Path#Section` citation from a search, context or links result, a
    /// path such as `Carbon_dioxide`, or an exact article title.
    pub path: String,
}

/// Per-transport policy.
#[derive(Debug, Clone)]
pub struct ServerOptions {
    /// Allow `archive_health` with `verify: full` (reads whole archives; minutes on
    /// Wikipedia). On by default for stdio, off for HTTP.
    pub allow_full_verify: bool,
    /// Tool calls that may run at once; the rest wait their turn. Every running call can
    /// decode a cluster (megabytes) and the cluster cache is only one part of the memory
    /// in use, so unbounded concurrency means unbounded memory under load. Defaults to
    /// the number of CPU cores (at least 2): calls are CPU and I/O bound, so more of them
    /// at once would only compete.
    pub max_concurrent_calls: usize,
}

impl Default for ServerOptions {
    fn default() -> Self {
        Self {
            allow_full_verify: true,
            max_concurrent_calls: std::thread::available_parallelism()
                .map_or(4, |n| n.get().max(2)),
        }
    }
}

/// An MCP server over one [`Library`]. Cheap to clone (shares the library).
#[derive(Clone)]
pub struct ZimServer {
    library: Arc<Library>,
    options: ServerOptions,
    /// Admission control for tool calls; shared by clones (one per HTTP session).
    slots: Arc<tokio::sync::Semaphore>,
    tool_router: ToolRouter<Self>,
}

impl std::fmt::Debug for ZimServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ZimServer")
            .field("archives", &self.library.len())
            .finish_non_exhaustive()
    }
}

/// A tool result carrying both a text rendering and the structured JSON. Library errors
/// (already turned into guidance by [`guide`]) become tool-level errors (`isError`) so the
/// model can read and correct them.
fn respond<T: Serialize>(
    result: Result<T, String>,
    text: impl FnOnce(&T) -> String,
) -> Result<CallToolResult, McpError> {
    match result {
        Ok(v) => {
            let rendered = text(&v);
            let value = serde_json::to_value(&v)
                .map_err(|e| McpError::internal_error(format!("serialising result: {e}"), None))?;
            let mut r = CallToolResult::structured(value);
            r.content = vec![ContentBlock::text(rendered)];
            Ok(r)
        }
        Err(msg) => Ok(CallToolResult::error(vec![ContentBlock::text(format!(
            "error: {msg}"
        ))])),
    }
}

/// Like [`respond`], with the structured content slimmed to `dto(&result)`.
fn respond_with<T, D: Serialize>(
    result: Result<T, String>,
    text: impl FnOnce(&T) -> String,
    dto: impl FnOnce(&T) -> D,
) -> Result<CallToolResult, McpError> {
    match result {
        Ok(v) => {
            let rendered = text(&v);
            let value = serde_json::to_value(dto(&v))
                .map_err(|e| McpError::internal_error(format!("serialising result: {e}"), None))?;
            let mut r = CallToolResult::structured(value);
            r.content = vec![ContentBlock::text(rendered)];
            Ok(r)
        }
        Err(msg) => Ok(CallToolResult::error(vec![ContentBlock::text(format!(
            "error: {msg}"
        ))])),
    }
}

/// The content block that carries an image: a raster image as base64 with its media type,
/// SVG as its markup (text a model can read).
fn image_block(image: &ImageResponse) -> ContentBlock {
    match image.kind {
        ImageKind::Raster => ContentBlock::image(
            base64::engine::general_purpose::STANDARD.encode(&image.data),
            image.mime.clone(),
        ),
        ImageKind::Svg => ContentBlock::text(String::from_utf8_lossy(&image.data).into_owned()),
    }
}

/// Append `resource_link` blocks (one per distinct citation) so a client can fetch the
/// source with `resources/read` without a tool call. The text and structured content
/// already carry everything the model needs; the links are for the client.
fn with_links(
    result: Result<CallToolResult, McpError>,
    links: Vec<(String, String)>,
) -> Result<CallToolResult, McpError> {
    let mut result = result?;
    if result.is_error == Some(true) {
        return Ok(result);
    }
    let mut seen = std::collections::HashSet::new();
    for (uri, title) in links {
        if seen.insert(uri.clone()) {
            result.content.push(ContentBlock::resource_link(
                Resource::new(uri, title).with_mime_type("text/markdown"),
            ));
        }
    }
    Ok(result)
}

/// Characters of an article `resources/read` returns when the URI names no `max_chars`:
/// a whole book would otherwise land in one response.
const DEFAULT_RESOURCE_CHARS: usize = 40_000;
/// Most characters one `resources/read` may ask for.
const MAX_RESOURCE_CHARS: usize = 200_000;

/// The `?format=…&offset=…&max_chars=…` part of an article resource URI. Unknown keys and
/// unparsable numbers are ignored; `max_chars` is clamped to `1..=MAX_RESOURCE_CHARS`.
fn resource_query(query: &str) -> (Format, usize, usize) {
    let (mut format, mut offset, mut max_chars) = (Format::Markdown, 0, DEFAULT_RESOURCE_CHARS);
    for (key, value) in query.split('&').filter_map(|kv| kv.split_once('=')) {
        match key {
            "format" => {
                format = match value {
                    "text" => Format::Text,
                    "html" => Format::Html,
                    _ => Format::Markdown,
                };
            }
            "offset" => offset = value.parse().unwrap_or(0),
            "max_chars" => {
                max_chars = value.parse().map_or(DEFAULT_RESOURCE_CHARS, |n: usize| {
                    n.clamp(1, MAX_RESOURCE_CHARS)
                });
            }
            _ => {}
        }
    }
    (format, offset, max_chars)
}

/// The URI that continues a truncated resource read at `next`.
fn resource_continuation(base: &str, query: &str, fragment: &str, next: usize) -> String {
    let kept: Vec<&str> = query
        .split('&')
        .filter(|kv| !kv.is_empty() && !kv.starts_with("offset="))
        .collect();
    let mut uri = format!("{base}?");
    for kv in kept {
        uri.push_str(kv);
        uri.push('&');
    }
    let _ = write!(uri, "offset={next}");
    if !fragment.is_empty() {
        uri.push('#');
        uri.push_str(fragment);
    }
    uri
}

/// Turn a library error into text an agent can act on: what failed plus the next step,
/// with candidates when the library can supply them. Runs on the blocking pool because
/// the title lookup reads archives.
fn guide(lib: &Library, e: &Error) -> String {
    match e {
        Error::NoSuchArchive(name) => {
            let needle = name.to_lowercase();
            let near: Vec<&str> = lib
                .archives()
                .map(|a| a.name.as_str())
                .filter(|n| !needle.is_empty() && n.to_lowercase().contains(&needle))
                .take(8)
                .collect();
            let total = lib.len();
            if near.is_empty() {
                format!("{e}. Call list_archives to see the {total} available archive name(s)")
            } else {
                format!(
                    "{e}. Archive names containing that text: {}. Call list_archives for all {total}",
                    near.join(", ")
                )
            }
        }
        Error::NoSuchEntry { archive, path } => {
            let similar = similar_titles(lib, archive, path);
            if similar.is_empty() {
                format!(
                    "{e}. Find the right title with suggest (prefix) or search (restricted to \
                     this archive)"
                )
            } else {
                format!(
                    "{e}. Similar titles: {}. Use suggest or search to find the right path",
                    similar.join(", ")
                )
            }
        }
        _ => e.to_string(),
    }
}

/// Up to five titles in `archive` that start like `path` (a typo in the tail is common,
/// so retry with the first word and its first four letters).
fn similar_titles(lib: &Library, archive: &str, path: &str) -> Vec<String> {
    let tail = path.rsplit('/').next().unwrap_or(path);
    let words = tail.replace('_', " ");
    let first = words.split_whitespace().next().unwrap_or_default();
    let stub: String = first.chars().take(4).collect();
    for prefix in [words.trim(), first, &stub] {
        if prefix.is_empty() {
            continue;
        }
        let req = SuggestRequest {
            prefix: prefix.to_string(),
            archives: vec![archive.to_string()],
            language: None,
            category: None,
            limit: 5,
        };
        if let Ok(r) = lib.suggest(&req)
            && !r.suggestions.is_empty()
        {
            return r.suggestions.into_iter().map(|s| s.title).collect();
        }
    }
    Vec::new()
}

impl ZimServer {
    pub fn new(library: Arc<Library>) -> Self {
        Self::with_options(library, ServerOptions::default())
    }

    pub fn with_options(library: Arc<Library>, options: ServerOptions) -> Self {
        Self {
            library,
            slots: Arc::new(tokio::sync::Semaphore::new(
                options.max_concurrent_calls.max(1),
            )),
            options,
            tool_router: Self::tool_router(),
        }
    }

    pub fn options(&self) -> &ServerOptions {
        &self.options
    }

    pub fn library(&self) -> &Arc<Library> {
        &self.library
    }

    /// Library calls block on I/O and decompression; keep them off the async runtime, and
    /// let at most [`ServerOptions::max_concurrent_calls`] run at once.
    async fn blocking<T: Send + 'static>(
        &self,
        f: impl FnOnce(&Library) -> T + Send + 'static,
    ) -> Result<T, McpError> {
        let permit =
            self.slots.clone().acquire_owned().await.map_err(|e| {
                McpError::internal_error(format!("server is shutting down: {e}"), None)
            })?;
        let library = self.library.clone();
        tokio::task::spawn_blocking(move || {
            let out = f(&library);
            drop(permit);
            out
        })
        .await
        .map_err(|e| McpError::internal_error(format!("worker failed: {e}"), None))
    }

    fn list_archives_response(library: &Library, p: &ListArchivesParams) -> ListArchivesResponse {
        let language = p
            .language
            .as_deref()
            .map(str::trim)
            .filter(|l| !l.is_empty());
        let category = p
            .category
            .as_deref()
            .map(str::trim)
            .filter(|c| !c.is_empty());
        let archives: Vec<ArchiveInfo> = library
            .list(p.filter.as_deref())
            .into_iter()
            .filter(|a| language.is_none_or(|l| a.matches_language(l)))
            .filter(|a| category.is_none_or(|c| a.matches_category(c)))
            .cloned()
            .collect();
        ListArchivesResponse {
            count: archives.len(),
            archives,
            failures: library.failures().to_vec(),
        }
    }
}

/// Largest `read_article.max_chars` a tool call may request (the schema states it).
const MAX_ARTICLE_CHARS: usize = 50_000;
/// Largest `context.budget_chars` a tool call may request (the schema states it).
const MAX_CONTEXT_CHARS: usize = 60_000;
/// Largest `search.snippet_chars` a tool call may request (the schema states it).
const MAX_SNIPPET_CHARS: usize = 2_000;

#[tool_router]
impl ZimServer {
    #[tool(
        name = "list_archives",
        title = "List archives",
        description = "List the offline ZIM archives with name, title, language, size, article counts and search mode. Call it when you need an exact archive `name` (for the `archives` filter of other tools, or `archive` of read_article), or to see what topics are available. Not needed for an ordinary question: `context` and `search` already cover every archive.",
        annotations(title = "List archives", read_only_hint = true, idempotent_hint = true, open_world_hint = false),
        output_schema = schema_for_output::<dto::ListArchivesOut>()
    )]
    async fn list_archives(
        &self,
        Parameters(p): Parameters<ListArchivesParams>,
    ) -> Result<CallToolResult, McpError> {
        let detail = p.detail;
        let (r, hint) = self
            .blocking(move |lib| {
                let r = Self::list_archives_response(lib, &p);
                let hint = (r.count == 0).then(|| lib.facets_hint());
                (r, hint)
            })
            .await?;
        respond_with(
            Ok(r),
            |r| {
                let mut text = render::archives(r);
                if let Some(hint) = &hint {
                    let _ = writeln!(text, "No archive matches the filters; {hint}.");
                }
                text
            },
            |r| dto::ListArchivesOut::new(r, detail == Detail::Full),
        )
    }

    #[tool(
        name = "search",
        title = "Search archives",
        description = "Ranked full-text search that returns a list of hits (title, `zim://` citation, snippet) to choose from, with `next_cursor` for more. Use it for \"find pages about X\", comparing sources or paging; to answer a question prefer `context`, which returns the text itself; for a known title `suggest` is cheaper. Words are ANDed and stemmed; quote a phrase (\"borrow checker\") to require that word order. When fewer than a page match every word, partial matches are appended and flagged `partial`. Pass a hit's `uri` as `path` of read_article.",
        annotations(title = "Search archives", read_only_hint = true, idempotent_hint = true, open_world_hint = false),
        output_schema = schema_for_output::<dto::SearchOut>()
    )]
    async fn search(
        &self,
        Parameters(mut req): Parameters<SearchRequest>,
    ) -> Result<CallToolResult, McpError> {
        req.snippet_chars = req.snippet_chars.min(MAX_SNIPPET_CHARS);
        let r = self
            .blocking(move |lib| lib.search(&req).map_err(|e| guide(lib, &e)))
            .await?;
        let links = r.as_ref().ok().map(|r| {
            r.hits
                .iter()
                .map(|h| (h.uri.clone(), h.title.clone()))
                .collect::<Vec<_>>()
        });
        with_links(
            respond_with(r, render::search, |r| dto::SearchOut::from(r)),
            links.unwrap_or_default(),
        )
    }

    #[tool(
        name = "read_article",
        title = "Read article",
        description = "Read one article as Markdown (default), plain text or raw HTML. Pass a `zim://` citation from a search, context or links result as `path` (no `archive` needed), or give `archive` plus a path or exact title. Output is cut at `max_chars` (default 8000) and reports `next_offset`: continue with `offset`, or read only what you need with `section` (an `outline` index or heading) or `sections` (several headings sharing one budget). For long documents call `outline` first, or `find_in_article` to jump to the words you need.",
        annotations(title = "Read article", read_only_hint = true, idempotent_hint = true, open_world_hint = false),
        output_schema = schema_for_output::<dto::ArticleOut>()
    )]
    async fn read_article(
        &self,
        Parameters(mut req): Parameters<ArticleRequest>,
    ) -> Result<CallToolResult, McpError> {
        req.max_chars = req.max_chars.clamp(1, MAX_ARTICLE_CHARS);
        let r = self
            .blocking(move |lib| lib.read_article(&req).map_err(|e| guide(lib, &e)))
            .await?;
        respond_with(r, render::article, |r| dto::ArticleOut::from(r))
    }

    #[tool(
        name = "find_in_article",
        title = "Find in article",
        description = "Locate words or a \"quoted phrase\" inside ONE article, however long (a 20 MB book included), and get the best passages with their section citation and character `offset`. Use it when you know which document but not where in it: after `search`/`context` points at a book or long article, or when `read_article` was `truncated`. Words are stemmed and the passage holding the most (and rarest) of them ranks first; a quoted phrase must match word for word. Continue from a passage with `read_article` `offset`. Takes the same `path`/`archive` as read_article. To find which articles mention something, use `search` instead.",
        annotations(title = "Find in article", read_only_hint = true, idempotent_hint = true, open_world_hint = false),
        output_schema = schema_for_output::<dto::FindOut>()
    )]
    async fn find_in_article(
        &self,
        Parameters(req): Parameters<FindRequest>,
    ) -> Result<CallToolResult, McpError> {
        let r = self
            .blocking(move |lib| lib.find_in_article(&req).map_err(|e| guide(lib, &e)))
            .await?;
        respond_with(r, render::find, |r| dto::FindOut::from(r))
    }

    #[tool(
        name = "outline",
        title = "Article outline",
        description = "Heading tree of one article with the size of each section and a citation per section, without the text. Use it before read_article on anything long (a read was `truncated`, or it is a book) to choose a `section`. Takes the same `path`/`archive` as read_article: a `zim://` citation alone is enough.",
        annotations(title = "Article outline", read_only_hint = true, idempotent_hint = true, open_world_hint = false),
        output_schema = schema_for_output::<dto::OutlineOut>()
    )]
    async fn outline(
        &self,
        Parameters(p): Parameters<EntryParams>,
    ) -> Result<CallToolResult, McpError> {
        let r = self
            .blocking(move |lib| lib.outline(&p.archive, &p.path).map_err(|e| guide(lib, &e)))
            .await?;
        respond_with(r, render::outline, |r| dto::OutlineOut::from(r))
    }

    #[tool(
        name = "read_image",
        title = "Read image",
        description = "Fetch one image from an archive so you can look at it. Articles reference images as `![alt](zim://archive/path)`; pass that destination as `path` (no `archive` needed). Returns PNG, JPEG, GIF or WebP as an image, and SVG as its markup. Call it only when the picture matters (a chart, diagram, map or photo the text does not describe); the alt text and surrounding article often suffice. Images over `max_bytes` (default 2 MiB, at most 10 MiB) are refused with their size.",
        annotations(title = "Read image", read_only_hint = true, idempotent_hint = true, open_world_hint = false),
        output_schema = schema_for_output::<zimz_search::ImageResponse>()
    )]
    async fn read_image(
        &self,
        Parameters(req): Parameters<ImageRequest>,
    ) -> Result<CallToolResult, McpError> {
        // Encoding a multi-megabyte image is work for the blocking pool, not the runtime.
        let r = self
            .blocking(move |lib| {
                let image = lib.read_image(&req).map_err(|e| guide(lib, &e))?;
                let block = image_block(&image);
                Ok::<_, String>((image, block))
            })
            .await?;
        match r {
            Ok((image, block)) => {
                let mut result = respond(Ok(image), render::image)?;
                result.content.push(block);
                Ok(result)
            }
            Err(msg) => respond::<ImageResponse>(Err(msg), render::image),
        }
    }

    #[tool(
        name = "suggest",
        title = "Suggest titles",
        description = "Type-ahead over article titles: give the beginning of a title (\"Carbon d\") and get matching titles with their paths across the archives. Cheapest way to find an exact article when you know or can guess its name; use `search` for topics and `context` for questions. Matches word prefixes of titles only; there are no snippets.",
        annotations(title = "Suggest titles", read_only_hint = true, idempotent_hint = true, open_world_hint = false),
        output_schema = schema_for_output::<dto::SuggestOut>()
    )]
    async fn suggest(
        &self,
        Parameters(req): Parameters<SuggestRequest>,
    ) -> Result<CallToolResult, McpError> {
        let r = self
            .blocking(move |lib| lib.suggest(&req).map_err(|e| guide(lib, &e)))
            .await?;
        respond_with(r, render::suggest, |r| dto::SuggestOut::from(r))
    }

    #[tool(
        name = "context",
        title = "Gather context",
        description = "Best first call for a question or topic. Searches the archives, takes the most relevant section of each top hit and returns the excerpts together, each with a `zim://archive/path#Section` citation to quote. Typical response is about 3000 tokens; lower `budget_chars` to save tokens. Use `read_article` on a citation to read more of one source (or `find_in_article` to locate words in it), and `search` for a ranked list or paging.",
        annotations(title = "Gather context", read_only_hint = true, idempotent_hint = true, open_world_hint = false),
        output_schema = schema_for_output::<dto::ContextOut>()
    )]
    async fn context(
        &self,
        Parameters(mut req): Parameters<ContextRequest>,
    ) -> Result<CallToolResult, McpError> {
        req.budget_chars = req.budget_chars.clamp(1, MAX_CONTEXT_CHARS);
        let r = self
            .blocking(move |lib| lib.context(&req).map_err(|e| guide(lib, &e)))
            .await?;
        let links = r.as_ref().ok().map(|r| {
            r.excerpts
                .iter()
                .map(|e| (e.uri.clone(), e.title.clone()))
                .collect::<Vec<_>>()
        });
        with_links(
            respond_with(r, render::context, |r| dto::ContextOut::from(r)),
            links.unwrap_or_default(),
        )
    }

    #[tool(
        name = "links",
        title = "Article links",
        description = "Outgoing internal links of one article: anchor text, target title and citation, and whether the target exists in the archive. Use it to follow related pages from an article you already know; for topic discovery use `search`. Articles can have hundreds of links, so page with `limit` and `offset`. Takes the same `path`/`archive` as read_article.",
        annotations(title = "Article links", read_only_hint = true, idempotent_hint = true, open_world_hint = false),
        output_schema = schema_for_output::<dto::LinksOut>()
    )]
    async fn links(
        &self,
        Parameters(req): Parameters<LinksRequest>,
    ) -> Result<CallToolResult, McpError> {
        let r = self
            .blocking(move |lib| lib.links(&req).map_err(|e| guide(lib, &e)))
            .await?;
        respond_with(r, render::links, |r| dto::LinksOut::from(r))
    }

    #[tool(
        name = "archive_health",
        title = "Archive diagnostics",
        description = "Maintenance diagnostics, not needed to answer questions. Use when searches unexpectedly return nothing for an archive, to see whether it has a full-text index and how much of it is indexed, or to verify file integrity (`quick` checks structure in seconds; `full` checksums the whole file, takes minutes and is refused over HTTP).",
        annotations(title = "Archive diagnostics", read_only_hint = true, idempotent_hint = true, open_world_hint = false),
        output_schema = schema_for_output::<zimz_search::HealthResponse>()
    )]
    async fn archive_health(
        &self,
        Parameters(req): Parameters<HealthRequest>,
    ) -> Result<CallToolResult, McpError> {
        if req.verify == zimz_search::Verify::Full && !self.options.allow_full_verify {
            return Ok(CallToolResult::error(vec![ContentBlock::text(
                "error: `verify: full` is disabled on this transport (it reads whole archives); use `verify: quick`",
            )]));
        }
        let r = self
            .blocking(move |lib| lib.health(&req).map_err(|e| guide(lib, &e)))
            .await?;
        respond(r, render::health)
    }
}

fn not_found(msg: impl Into<String>) -> McpError {
    McpError::resource_not_found(msg.into(), None)
}

// The generated `list_tools` is an `async fn` without awaits; that is the SDK's shape.
#[allow(clippy::unused_async_trait_impl)]
#[tool_handler(router = self.tool_router)]
impl ServerHandler for ZimServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(
            ServerCapabilities::builder()
                .enable_tools()
                .enable_resources()
                .build(),
        )
        .with_server_info(
            Implementation::new("zimz", env!("CARGO_PKG_VERSION"))
                .with_title("zimz ZIM library")
                .with_description("Search and read offline ZIM archives"),
        )
        .with_instructions(INSTRUCTIONS)
    }

    fn list_resources(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<ListResourcesResult, McpError>> + Send + '_ {
        let resources = self
            .library
            .archives()
            .map(|a| {
                let mut r = Resource::new(format!("zim://{}", a.name), a.name.clone())
                    .with_mime_type("application/json");
                if let Some(t) = &a.title {
                    r = r.with_title(t.clone());
                }
                if let Some(d) = &a.description {
                    r = r.with_description(d.clone());
                }
                r
            })
            .collect();
        std::future::ready(Ok(ListResourcesResult::with_all_items(resources)))
    }

    fn list_resource_templates(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<ListResourceTemplatesResult, McpError>> + Send + '_ {
        let templates = vec![
            ResourceTemplate::new(
                "zim://{archive}/{path}{?format,offset,max_chars}",
                "article",
            )
            .with_title("Article as Markdown")
            .with_description(
                "Read an article as Markdown or follow a #section citation. Reads are \
                     windowed (40000 characters by default; ?offset= and ?max_chars= page \
                     through longer ones, and a cut read names the URI that continues it). \
                     ?format=text or ?format=html for plain text or raw HTML. Paths and \
                     titles are supported.",
            )
            .with_mime_type("text/markdown"),
            ResourceTemplate::new("zim://{archive}", "archive")
                .with_title("Archive metadata")
                .with_description("Catalogue entry of one archive as JSON.")
                .with_mime_type("application/json"),
        ];
        std::future::ready(Ok(ListResourceTemplatesResult::with_all_items(templates)))
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResponse, McpError> {
        let uri = request.uri.clone();
        let rest = uri.strip_prefix("zim://").ok_or_else(|| {
            not_found(format!(
                "unsupported URI {uri} (expected zim://archive/path)"
            ))
        })?;
        let (archive, path_and_query) = match rest.split_once('/') {
            Some((a, p)) => (a.to_string(), Some(p.to_string())),
            None => (rest.to_string(), None),
        };
        let uri_out = uri.clone();
        let contents = self
            .blocking(move |lib| -> zimz_search::Result<ResourceContents> {
                let slot = lib.get(&archive)?;
                match path_and_query {
                    None => {
                        let json = serde_json::to_string_pretty(&slot.info)
                            .unwrap_or_else(|e| format!("{{\"error\":\"{e}\"}}"));
                        Ok(
                            ResourceContents::text(json, uri_out)
                                .with_mime_type("application/json"),
                        )
                    }
                    Some(pq) => {
                        let (before_fragment, fragment) = pq.split_once('#').unwrap_or((&pq, ""));
                        let (path, query) = before_fragment
                            .split_once('?')
                            .unwrap_or((before_fragment, ""));
                        let (format, offset, max_chars) = resource_query(query);
                        let mut citation = format!("zim://{archive}/{path}");
                        if !fragment.is_empty() {
                            citation.push('#');
                            citation.push_str(fragment);
                        }
                        let article = lib.read_article(&ArticleRequest {
                            archive: slot.name().to_string(),
                            path: citation,
                            format,
                            max_chars,
                            offset,
                            section: None,
                            sections: Vec::new(),
                        })?;
                        let mime = match article.format {
                            Format::Markdown => "text/markdown",
                            Format::Text => "text/plain",
                            Format::Html => "text/html",
                        };
                        let mut text = article.content;
                        if let Some(next) = article.next_offset.filter(|_| article.truncated) {
                            let base = format!("zim://{archive}/{path}");
                            let _ = write!(
                                text,
                                "\n\n[truncated: characters {}..{next} of {}; read on at {}]",
                                article.offset,
                                article.total_chars,
                                resource_continuation(&base, query, fragment, next)
                            );
                        }
                        Ok(ResourceContents::text(text, uri_out).with_mime_type(mime))
                    }
                }
            })
            .await?
            .map_err(|e| not_found(format!("{uri}: {e}")))?;
        Ok(ReadResourceResult::new(vec![contents]).into())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use zimz_search::LibraryConfig;

    use super::*;

    /// However many calls arrive at once, only `max_concurrent_calls` run; the rest wait
    /// and still complete.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn tool_calls_run_at_most_max_concurrent_at_once() {
        let library = Library::scan(LibraryConfig::default()).unwrap();
        let server = ZimServer::with_options(
            Arc::new(library),
            ServerOptions {
                max_concurrent_calls: 2,
                ..ServerOptions::default()
            },
        );
        let (running, peak) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let mut calls = tokio::task::JoinSet::new();
        for i in 0..10 {
            let (server, running, peak) = (server.clone(), running.clone(), peak.clone());
            calls.spawn(async move {
                server
                    .blocking(move |_| {
                        let now = running.fetch_add(1, Ordering::SeqCst) + 1;
                        peak.fetch_max(now, Ordering::SeqCst);
                        std::thread::sleep(Duration::from_millis(30));
                        running.fetch_sub(1, Ordering::SeqCst);
                        i
                    })
                    .await
                    .unwrap()
            });
        }
        let mut done = Vec::new();
        while let Some(i) = calls.join_next().await {
            done.push(i.unwrap());
        }
        done.sort_unstable();
        assert_eq!(done, (0..10).collect::<Vec<_>>());
        assert_eq!(peak.load(Ordering::SeqCst), 2, "two at a time, no more");
    }

    #[test]
    fn the_default_limit_is_at_least_two() {
        assert!(ServerOptions::default().max_concurrent_calls >= 2);
    }
}
