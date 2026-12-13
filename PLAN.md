# zimz — Plan

Open work only. Phases P0–P4 (core reader, glass reader, extraction, search + MCP), the
streamable HTTP transport, quoted-phrase search and the first optimization rounds (zero-copy
and reused buffers in suggest, galloping seeks, single-flight cluster decode, early-stop and
exactly sized cluster decode, extraction speedups, streaming prefix expansions, value-chunk
reuse, MaxScore for OR queries, the `find_in_article` tool) are done; their notes and
measurements are in `docs/`.

---

## 1. Out of scope

- Writing ZIM files.
- Serving kiwix-serve's HTTP API or UI (MCP + CLI only).
- Public internet exposure: the HTTP transport is for local and LAN use with a bearer
  token (no TLS, no OAuth; put a reverse proxy in front if needed).
- Video understanding, and running a vision model inside zimz: images are served over
  MCP and the harness agent's own multimodal model does the understanding (see the
  Library items).

---

## 2. Open items from finished phases

**Performance**
- Everything below was measured with deterministic counters (descents, allocations,
  documents scored) and byte-identical outputs on the fixtures; no wall-clock numbers
  exist from a large archive yet. To do, on a machine with Wikipedia and iFixit:
  - time suggestions (`"climate"`, one-letter prefixes, `offset 1000`) against the 20 ms
    target, and OR-fallback searches with and without MaxScore;
  - re-run `scripts/bench.sh` to confirm that the 10–20 % cold-read gap against libzim
    (`docs/bench-vs-python-libzim.md`) is closed, then update that document;
  - re-run the byte-identical extraction check over the large archive's articles.
- Suggestions: lazy position verification (read positions only for candidates that can
  still reach the k-th weight) and `select_nth` instead of a full sort. Matters for one-
  and two-letter prefixes with many candidates. Needs a differential test against the
  current implementation and a `position_reads` counter with a budget.
- `madvise(RANDOM)` on index regions of large archives; measure `blocks_touched` locally,
  the effect only on the large machine.
- Possible after measuring on a large archive: a block-max sidecar for posting lists, an
  FST for term lookup, resumable decode, an allocator swap.

**Library**
- Lazy open plus a hot-archive LRU (`Library::scan` currently opens every archive up
  front), or the opposite: `Archive::warm()` during the scan so the first query does not
  pay for building the lookup grid (about 0.5 s, an estimate). Pick one after measuring.
- A cluster-ordered item iterator with uncached parallel decode, so a full pass decodes
  each cluster once (`decodes == clusters`, same result on 1 and 4 threads).
- Images over MCP: a tool (and `zim://` resource) that returns an archive's image entry
  as an MCP image content block, so the agent can look at diagrams, charts, maps and
  photos in an article. Needs: article Markdown that links each image by its archive path
  with its alt text (the extraction `image_sources` option exists and is off today);
  a MIME allowlist (png, jpeg, gif, webp; SVG as text), a size limit with a clear error
  or a downscale for oversize images, reads through the cluster cache, and schema
  snapshot and end-to-end tests.
- `random_article` tool and MCP prompts/completions.
- Directory watch and hot reload (`notify`); today new or changed files need a restart.

**Ranking**
- Small penalty for very short articles (tiny word counts) in the federation fusion.

**Extraction**
- Tables ignore `rowspan`/`colspan`.
- A Readability port for zimit pages if the generic main-container heuristics prove too
  weak.
- PDF and EPUB text (nautilus, Gutenberg), e.g. via `pdf-extract`.

**Testing and benchmarks**
- Run the `fuzz/` targets for 1 h (needs a nightly toolchain and `cargo-fuzz`).
- Tokenizer/normaliser golden tests generated from Xapian for en/fr/de/es and a CJK sample
  (today's analyzer tests are hand-written).
- criterion benchmarks: the reader hot paths (open, entry/path/title lookup, cold and
  cached item reads, cold cluster decode by size and codec) are covered by
  `cargo bench -p zimz-core --bench reader`, and extraction and snippets by
  `cargo bench -p zimz-extract --bench extract`. Query benches (`zimz-glass`,
  `zimz-search`) still only have the `scripts/bench.sh` harness.
- Instruction-count regression suite (Gungraun on Linux CI) and a synthetic Glass writer
  for larger test indexes; baselines recorded on the large machine.
- CI hygiene: committed fuzz seeds with a weekly nightly job, Dependabot groups,
  `deny.toml`, an MSRV job, criterion 0.8.
- Optional: spot-check ranking against kiwix-serve in Docker
  (`ghcr.io/kiwix/kiwix-tools`, `/search?format=xml`).

---

## 3. P5 — `zimz-index` built tier (tantivy) — deferred

Deferred: the embedded indexes cover every HTML page of the wiki-style archives. Worth
building when JSON-app ZIMs (LibreTexts, YouTube, nautilus, whose embedded full-text
indexes are near-empty) or real phrase/fuzzy/boolean search become a priority.

- Schema: `archive` (facet/str, fast), `path` (str, stored), `title` (text, boost 3,
  stored), `body` (text, not stored), `word_count` (u64 fast), `section_headings` (text).
  Tokenizer per archive language (Snowball + lowercase + ascii-fold; jieba/lindera for
  CJK), default fallback `simple`.
- One tantivy index **per ZIM** in `--index-dir/<uuid>/`, with a manifest (zim path, size,
  mtime, schema version). The builder streams front articles through the extraction
  adapters on a rayon pool; resumable in cluster order; memory budget flag; progress and
  ETA in the CLI.
- Query: tantivy `QueryParser` on `title, body` with phrase/fuzzy/boolean; snippets from
  the extraction cache, not from stored bodies (keeps indexes small).
- Tier selection per archive per query: built index if present and healthy, else embedded
  full text, else title-listing prefix scan; the `built` mode joins `search`'s `mode`.
  CLI: `zimz index build|status|rm`.
- Acceptance: devdocs set < 10 s total; wikispecies (3.4 GB) < 5 min; Wikipedia en build
  time and size recorded (budget ≈ 1–2 h and 8–12 GB on an M-series laptop); phrase query
  tests; RRF across mixed tiers; built-index query < 20 ms plus snippets.
- Risk: Wikipedia build cost. Mitigation: opt-in per archive, resumable, measured and
  documented; the glass tier already covers Wikipedia well.

---

## 4. Later, not scheduled

- Spelling correction (symspell over the title index terms) and query-time synonym
  expansion.
- Semantic/hybrid retrieval: planned as a separate system built on zimz's section-level
  `zim://` citations, not inside zimz.

---

## 5. Open risks

| Risk | Impact | Mitigation |
|---|---|---|
| Stemmer/tokenizer drift vs Xapian's Snowball snapshot → silent recall loss | Medium | Golden tests from Xapian (open item above); on zero postings for a stem, probe alternates (unstemmed, other Snowball revision); tier 2 as the escape hatch |
| MCP spec churn | Low | rmcp handles version negotiation; keep the tool surface small and schema-snapshotted |
| ZIM spec evolves (minor 4, new listings) | Low | Feature detection by dirent presence, not version numbers; follow testing-suite updates |
