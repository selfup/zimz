# zimz

<p align="center">
  <img src="https://gitlab.com/-/project/86917340/uploads/4d10d1691a03afaa9e33cc22dea7e26c/zimz_banner.png" alt="zimz banner" width="300" height="300">
</p>

Native Rust tools for [ZIM](https://wiki.openzim.org/wiki/ZIM_file_format) archives
(Wikipedia, DevDocs, Gutenberg, LibreTexts, … as packaged by Kiwix), without libzim or
Xapian: a reader, a search engine over the indexes embedded in every archive, a
Markdown extractor, and an [MCP](https://modelcontextprotocol.io) server that lets AI
agents search a whole directory of archives and read from them.

Status: phases P0–P4 are implemented; notes with measurements are in [docs/](docs/),
open work in [PLAN.md](PLAN.md). GPL-3.0-or-later, © Regis Boudinot. The Xapian glass
reader and the ZIM format handling are derived from xapian-core and libzim
(GPL-2.0-or-later); see [COPYRIGHT](COPYRIGHT) for the preserved notices.

## Crates

| Crate | What it does |
|---|---|
| `zimz-core` | ZIM reader: header, MIME list, directory entries, clusters (none / zstd / xz), title listings, metadata, checksum, split and embedded archives. |
| `zimz-glass` | Reads the Xapian "glass" databases embedded in ZIMs and runs libzim-identical full-text search (BM25) and title suggestions. |
| `zimz-extract` | HTML/JSON entries → Markdown or plain text with an outline, resolved links, per-scraper boilerplate pruning, snippets. |
| `zimz-search` | A directory of archives as one library: catalogue, federated search with rank fusion, articles, links, budgeted context excerpts, health. |
| `zimz-mcp` | MCP server (stdio, or streamable HTTP with a bearer token) over a library: `list_archives`, `search`, `read_article`, `read_image`, `find_in_article`, `outline`, `suggest`, `context`, `links`, `archive_health`; `zim://` resources. |
| `zimz-cli` | The `zimz` binary. |

## Use with Claude Code (or any MCP client)

```sh
cargo install --path crates/zimz-cli # installs `zimz`
claude mcp add zimz -- zimz mcp --zim-dir ~/zims
```

or in `.mcp.json`:

```json
{
  "mcpServers": {
    "zimz": { "command": "zimz", "args": ["mcp", "--zim-dir", "/Users/you/zims"] }
  }
}
```

Options: `--zim-dir` (repeatable, recursive; `--no-recursive` to stay flat), `--zim FILE`,
`--cluster-cache-mb` (default 256: one pool for all archives, so a busy archive can use what the idle ones are not),
`--extract-cache-mb` (64), `--max-concurrent-calls` (default: one per CPU core; further tool calls wait their turn, which bounds memory under load),
`--priority 'wikipedia_*=2'` (ranking weight per archive glob). Logs go to stderr;
`ZIMZ_LOG=debug` for more.

### One shared server over HTTP (local or LAN)

```sh
zimz mcp --zim-dir ~/zims --http # 127.0.0.1:8765, this machine only
zimz mcp --zim-dir ~/zims --http 0.0.0.0:8765 --token "$(openssl rand -hex 24)" # LAN
claude mcp add --transport http zimz http://127.0.0.1:8765/mcp --header "Authorization: Bearer <token>"
```

One warm process (one mmap of the library, shared caches) serves every client. A
non-loopback bind refuses to start without `--token` (or `ZIMZ_TOKEN`); with a token,
requests must carry `Authorization: Bearer <token>`. `GET /healthz` is open. Put TLS in
front with a reverse proxy if the network is not trusted. `archive_health` with
`verify: full` is disabled on HTTP because it reads whole archives.

### Other agents

Every client below starts the same command, `zimz mcp --zim-dir <dir>`, over stdio. Use
the absolute path of the binary (`which zimz`; `cargo install` puts it in
`~/.cargo/bin`) for apps that do not inherit your shell's `PATH`, such as the Cursor and
ChatGPT desktop apps. Replace `/Users/you/zims` with your archive directory. To talk to
the shared HTTP server above instead, use each client's HTTP form, noted below it.

**Grok Build**

```sh
grok mcp add zimz -- zimz mcp --zim-dir ~/zims # add --scope project for ./.grok/config.toml
grok mcp doctor zimz # checks the configuration and the connection
```

or in `~/.grok/config.toml`:

```toml
[mcp_servers.zimz]
command = "zimz"
args = ["mcp", "--zim-dir", "/Users/you/zims"]
```

HTTP: `grok mcp add --transport http zimz http://127.0.0.1:8765/mcp --header "Authorization: Bearer ${ZIMZ_TOKEN}"`.

**Cursor**: `~/.cursor/mcp.json` (all projects) or `.cursor/mcp.json` (one project):

```json
{
  "mcpServers": {
    "zimz": { "command": "zimz", "args": ["mcp", "--zim-dir", "/Users/you/zims"] }
  }
}
```

HTTP: `"zimz": { "url": "http://127.0.0.1:8765/mcp", "headers": { "Authorization": "Bearer ${env:ZIMZ_TOKEN}" } }`.

**OpenAI (Codex CLI, and the ChatGPT desktop app, which shares its configuration)**

```sh
codex mcp add zimz -- zimz mcp --zim-dir ~/zims
codex mcp list
```

or in `~/.codex/config.toml` (`.codex/config.toml` for one trusted project):

```toml
[mcp_servers.zimz]
command = "zimz"
args = ["mcp", "--zim-dir", "/Users/you/zims"]
```

HTTP: `codex mcp add zimz --url http://127.0.0.1:8765/mcp`, then give the token with
`bearer_token_env_var = "ZIMZ_TOKEN"` in that table. The OpenAI API (the Responses API
`mcp` tool, the Agents SDK's hosted MCP tool) calls servers from OpenAI's side, so it
needs an HTTPS URL they can reach; run `zimz mcp --http` behind a TLS proxy with
`--token`, and never expose it without one. A stdio server on your machine only works
with the clients above.

**Hermes Agent**: `~/.hermes/config.yaml`, then start `hermes chat`:

```yaml
mcp_servers:
  zimz:
    command: "zimz"
    args: ["mcp", "--zim-dir", "/Users/you/zims"]
    timeout: 120
```

HTTP: `url: "http://127.0.0.1:8765/mcp"` with `headers: { Authorization: "Bearer ${ZIMZ_TOKEN}" }`
(put `ZIMZ_TOKEN` in `~/.hermes/.env`) in place of `command` and `args`.

**Pi** (pi-agent): Pi 0.99 and later reads `~/.pi/agent/mcp.json` (all projects) and
`.pi/mcp.json` (one project, after you trust it):

```json
{
  "mcpServers": {
    "zimz": { "command": "zimz", "args": ["mcp", "--zim-dir", "/Users/you/zims"] }
  }
}
```

HTTP: `"zimz": { "url": "http://127.0.0.1:8765/mcp", "headers": { "Authorization": "Bearer <token>" } }`.
On an older Pi, install the adapter with `pi install npm:pi-mcp-adapter` and put the same
`mcpServers` block in `.mcp.json` or `~/.config/mcp/mcp.json`; it also reads the files
above.

After adding it, ask the agent to list the archives (the `list_archives` tool) to
confirm the connection, then start with `context` as described below.

Queries can quote phrases: `"borrow checker" lifetimes` requires the two words in that
order somewhere in the article (verified in the extracted text, on top of the usual
stemmed AND search).

Start with `context`. To expand a passage, pass its citation unchanged as the
`path` of `read_article`. To compare passages in one article, use its path with
`sections`, for example `["First incompleteness theorem", "Second incompleteness theorem"]`.
Each passage has its own citation and continuation offset.

## Tools

Every tool is read-only and idempotent, returns structured JSON plus a text rendering,
and reports library errors (unknown archive, missing article, bad cursor) as tool errors
the model can read and correct.

| Tool | Parameters | Behaviour |
|---|---|---|
| `list_archives` | `filter`, `language`, `category`, `detail` | Catalogue: name (use it in every other tool), title, language, category, date, size, article count, `search_mode` (`fulltext`, `title` or `listing`) and a short description. `detail: full` adds the file path, uuid, index sizes, main page and the other catalogue fields. `filter` is a substring over the descriptive fields; `language` (ISO 639-3) and `category` match exactly. |
| `search` | `query`, `archives`, `language`, `category`, `mode`, `limit` (≤ 50), `cursor`, `snippet_chars`, `min_score`, `or_fallback` | Stemmed AND of the words per archive language; `"quoted phrases"` are verified in the article text. Rankings are fused across archives (reciprocal rank fusion with exact-title and match-strength boosts, weighted by `--priority`), scores normalised to 1.0 for the best hit. When AND fills less than a page, OR matches follow the AND hits flagged `partial` (`or_fallback: false` disables). `archives` takes names, uuids, file stems or globs (`devdocs_*`); `mode` forces `fulltext`, `title` or `listing` (`auto` picks the best available). Pages continue with `next_cursor`; `min_score` drops weak hits. |
| `read_article` | `archive`, `path`, `format`, `max_chars`, `offset`, `section`, `sections` | Supply a full citation or an archive plus a path or title. Whole articles support Markdown, plain text and raw HTML. Select one Markdown section by index (a number from `outline`) or heading, or request several in order under one shared character budget. `max_chars` is capped at 50 000. The `passages` array carries their text. Resume a passage with its URI and `next_offset`. |
| `read_image` | `archive`, `path`, `max_bytes` (≤ 10 MiB, default 2 MiB) | Fetch one image so a multimodal model can look at it. Article Markdown links each picture as `![alt](zim://archive/path)`; pass that destination as `path`. PNG, JPEG, GIF and WebP come back as an MCP image content block, SVG as its markup; anything else, or an image over `max_bytes`, is refused with a clear error. Call it only when the picture matters; the alt text and article usually suffice. |
| `find_in_article` | `archive`, `path`, `query`, `max_matches` (≤ 20), `context_chars` (50–2000) | Locate words or a `"quoted phrase"` inside one article of any length (it reads the whole document, unlike a search snippet, which stops at 4 MiB). Words are stemmed; the passage holding the most and rarest distinct words ranks first, passages never overlap. Each match has its section citation and a character `offset` to continue with `read_article`. |
| `outline` | `archive`, `path` | Heading tree with a citation and character count for each section. `archive` is optional when `path` is a citation (as for `links`). |
| `links` | `archive`, `path`, `limit`, `offset` | Internal links with anchor text, canonical target path, title and whether the target exists. |
| `suggest` | `prefix`, `archives`, `language`, `category`, `limit` | Title completion across the title indexes (listing prefix scan when an archive has none), exact titles first. |
| `context` | `query`, `archives`, `language`, `category`, `mode`, `budget_chars`, `per_hit_chars`, `max_hits` | One call: search, pick the best section of each top hit, pack excerpts under the budget, cite each as `zim://archive/path#Section`. Phrases and `archives` work as in `search`. `budget_chars` is capped at 60 000. Excerpts leave out links to pictures without alt text (`read_article` keeps them). `more_available` says when more articles matched than fit. |
| `archive_health` | `archive`, `verify` | Index presence and coverage (full-text docs over HTML items), open time, cache statistics, scan failures; `verify: quick` runs structural checks, `full` adds the checksum and every cluster (slow; refused over HTTP). |

Read `zim://{archive}` for catalogue metadata, `zim://{archive}/{path}` for an article,
or its section citation for the cited Markdown passage. Article reads are windowed: 40 000
characters by default, `?offset=` and `?max_chars=` (≤ 200 000) page through longer ones, and a
cut read ends with the URI that continues it. Whole articles also accept `?format=text` or
`?format=html`. `search` and `context` results include a `resource_link` block per cited
source, so a client can fetch it without another tool call.

Tool descriptions carry their own routing advice (start with `context`, `suggest` for known
titles, `outline` before long reads), every input field is described, and the limits the
server enforces appear as `maximum` in the input schemas. Structured results carry only what an agent acts on (no ranks, timings or adapters; the
citation `uri` replaces separate `path` fields), and zero-result replies say what to try next.
Errors are text with a next step:
unknown archives name close matches, a missing article lists similar titles, a stale cursor
says what must stay unchanged.

## Command line

```sh
zimz archives --zim-dir ~/zims # the catalogue
zimz search ~/zims "carbon capture" --archive 'wikipedia_*'
zimz context ~/zims "how does git rebase --onto work"
zimz suggest ~/zims "photosyn"
zimz info file.zim # header, metadata, indexes
zimz ls file.zim --ns C --prefix Carb
zimz cat file.zim Carbon_dioxide # raw entry
zimz extract file.zim Carbon_dioxide --outline # Markdown / text / sections
zimz search file.zim "carbon dioxide" -n 5 # one archive's embedded index
zimz check file.zim --checksum
```

## Development

```sh
scripts/fetch-fixtures.sh # openzim/zim-testing-suite samples (gitignored; needs uv)
cargo test --workspace # unit, fixture, property, CLI and MCP end-to-end tests
ZIMZ_TEST_ZIM_DIR=~/zims cargo test --workspace # also the local-library tests
ZIMZ_REQUIRE_FIXTURES=1 cargo test --workspace # missing fixtures fail instead of skipping (CI sets this)
ZIMZ_UPDATE_SNAPSHOTS=1 cargo test --workspace # accept new golden files / work baselines
uv run scripts/search_parity.py … # python-libzim oracles (see docs/P2-glass-reader.md)
scripts/bench.sh ~/zims # all three bench harnesses -> docs/bench-<date>.md
cargo bench -p zimz-core # criterion micro-benches (self-contained, no fixtures)
```

`cargo clippy --workspace --all-targets -- -D warnings` must stay clean.
The bench harnesses themselves are `crates/zimz-core/examples/bench.rs`,
`crates/zimz-search/examples/profile.rs` and `scripts/bench_compare.py`; `bench.sh` runs
all three and writes a dated report (see `docs/bench-2026-10-01.md`).
`crates/zimz-core/benches/reader.rs` adds criterion micro-benches over an archive built
in memory by the test builder, so `cargo bench` needs neither fixtures nor `~/zims`.
