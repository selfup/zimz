// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Regis Boudinot

//! The library: every archive found under the configured directories, opened once and
//! shared, plus the caches that make repeated agent calls cheap.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use lru::LruCache;
use percent_encoding::percent_decode_str;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use zimz_core::{Archive, ClusterPool, Dirent, OpenConfig};
use zimz_extract::{Adapter, Document};
use zimz_glass::{Analyzer, GlassDb};

use crate::catalog::{ArchiveInfo, Mode, file_stem_name};
use crate::{Error, Result};

/// Where to look and how much memory to spend.
#[derive(Debug, Clone)]
pub struct LibraryConfig {
    /// Directories scanned for `*.zim` (and split `*.zimaa`) files.
    pub dirs: Vec<PathBuf>,
    /// Individual files added on top of the directory scan.
    pub files: Vec<PathBuf>,
    /// Descend into subdirectories.
    pub recursive: bool,
    /// Total byte budget for decoded clusters, one pool shared by every archive: a busy
    /// archive may use what the idle ones are not.
    pub cluster_cache_bytes: usize,
    /// Byte budget for extracted documents (Markdown + text), shared by all archives.
    pub extract_cache_bytes: usize,
    /// `(glob, weight)` ranking priorities matched against archive names; first match
    /// wins, unmatched archives get 1.0.
    pub priorities: Vec<(String, f64)>,
    /// Snippets and context excerpts are extracted from at most this many bytes of an
    /// item (whole Gutenberg books are tens of MB); `read_article` is not capped.
    pub max_snippet_source_bytes: usize,
}

/// Default shared cluster-cache budget in MiB.
pub const DEFAULT_CLUSTER_CACHE_MB: usize = 256;
/// Default extracted-document cache budget in MiB.
pub const DEFAULT_EXTRACT_CACHE_MB: usize = 64;

impl Default for LibraryConfig {
    fn default() -> Self {
        Self {
            dirs: Vec::new(),
            files: Vec::new(),
            recursive: true,
            cluster_cache_bytes: DEFAULT_CLUSTER_CACHE_MB << 20,
            extract_cache_bytes: DEFAULT_EXTRACT_CACHE_MB << 20,
            priorities: Vec::new(),
            max_snippet_source_bytes: 4 << 20,
        }
    }
}

/// An archive that could not be opened during the scan.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ScanFailure {
    pub file: String,
    pub error: String,
}

/// Catalogue of archives matching optional substring, language, and category filters.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ListArchivesResponse {
    pub archives: Vec<ArchiveInfo>,
    pub count: usize,
    pub failures: Vec<ScanFailure>,
}

/// The media type without parameters, lowercased (`image/svg+xml; charset=utf-8` -> `image/svg+xml`).
pub(crate) fn mime_essence(mime: &str) -> String {
    mime.split(';').next().unwrap_or("").trim().to_lowercase()
}

/// One hit returned by a title-index or title-listing search on a single [`Slot`].
pub(crate) struct TitleCandidate {
    pub path: String,
    pub title: String,
    pub weight: f64,
    pub title_boost: f64,
}

/// Location and layout of one embedded Xapian database.
#[derive(Debug, Clone)]
pub(crate) struct IndexRef {
    pub offset: u64,
    pub len: u64,
    pub doc_count: u32,
    pub title_slot: u32,
    pub wordcount_slot: Option<u32>,
    pub language: Option<String>,
}

impl IndexRef {
    fn probe(archive: &Archive, da: zimz_core::DirectAccess) -> Result<Self> {
        let bytes = archive.source().slice(da.offset, da.len as usize)?;
        let db = GlassDb::open(&bytes)?;
        let map = db.valuesmap().unwrap_or_default();
        Ok(Self {
            offset: da.offset,
            len: da.len,
            doc_count: db.doc_count(),
            title_slot: map.get("title").copied().unwrap_or(0),
            wordcount_slot: map.get("wordcount").copied(),
            language: db.metadata_string("language").ok().flatten(),
        })
    }
}

/// One opened archive with everything derived from it once.
pub struct Slot {
    pub info: ArchiveInfo,
    archive: Arc<Archive>,
    analyzer: Analyzer,
    adapter: Adapter,
    fulltext: Option<IndexRef>,
    title_index: Option<IndexRef>,
    open_time: Duration,
}

impl std::fmt::Debug for Slot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Slot")
            .field("name", &self.info.name)
            .field("file", &self.info.file)
            .finish_non_exhaustive()
    }
}

impl Slot {
    fn open(file: &Path, pool: &ClusterPool) -> Result<Self> {
        let t0 = Instant::now();
        let config = OpenConfig {
            cluster_pool: Some(pool.clone()),
            ..OpenConfig::default()
        };
        let archive = Archive::open_with(file, config)?;
        let adapter = zimz_extract::detect_adapter(&archive);
        let mut info = ArchiveInfo::read(&archive, file, &format!("{adapter:?}"))?;
        let fulltext = match archive.fulltext_index()? {
            Some(da) => Some(IndexRef::probe(&archive, da)?),
            None => None,
        };
        let title_index = match archive.title_xapian_index()? {
            Some(da) => Some(IndexRef::probe(&archive, da)?),
            None => None,
        };
        info.fulltext_docs = fulltext.as_ref().map(|i| i.doc_count);
        info.title_docs = title_index.as_ref().map(|i| i.doc_count);
        let language = fulltext
            .as_ref()
            .or(title_index.as_ref())
            .and_then(|i| i.language.clone())
            .or_else(|| info.language.clone());
        // Multi-language archives list `eng,fra`; the indexer used the first.
        let first_lang = language
            .as_deref()
            .map(|l| l.split(',').next().unwrap_or(l).trim().to_string());
        Ok(Self {
            info,
            archive: Arc::new(archive),
            analyzer: Analyzer::new(first_lang.as_deref()),
            adapter,
            fulltext,
            title_index,
            open_time: t0.elapsed(),
        })
    }

    pub fn name(&self) -> &str {
        &self.info.name
    }

    pub fn archive(&self) -> &Arc<Archive> {
        &self.archive
    }

    pub fn analyzer(&self) -> &Analyzer {
        &self.analyzer
    }

    pub fn adapter(&self) -> Adapter {
        self.adapter
    }

    /// Time spent opening and probing the archive during the scan.
    pub fn open_time(&self) -> Duration {
        self.open_time
    }

    pub fn has_fulltext(&self) -> bool {
        self.fulltext.is_some()
    }

    pub fn has_title_index(&self) -> bool {
        self.title_index.is_some()
    }

    pub fn has_listing(&self) -> bool {
        !matches!(self.archive.title_index(), zimz_core::TitleIndex::None)
    }

    /// `zim://name/path`.
    pub fn uri(&self, path: &str) -> String {
        format!(
            "zim://{}/{}",
            self.info.name,
            zimz_extract::links::uri_component(path)
        )
    }

    /// The prefix given to `zimz-extract` so Markdown links become `zim://` URIs.
    pub fn link_prefix(&self) -> String {
        format!("zim://{}/", self.info.name)
    }

    /// The title stored in the directory for a user path (the title index sometimes
    /// stores a lowercased copy).
    pub fn entry_title(&self, path: &str) -> Option<String> {
        let d = self.archive.entry_by_path_compat(path).ok().flatten()?;
        let t = d.title();
        (!t.is_empty()).then(|| t.to_string())
    }

    /// The user-facing path for a document-data string of the embedded index
    /// (`C/Foo` → `Foo` under the new scheme; `A/Foo` stays as is under the old one).
    pub fn user_path_from_index(&self, data: &str) -> String {
        if self.archive.uses_new_namespace_scheme() {
            data.strip_prefix("C/").unwrap_or(data).to_string()
        } else {
            data.to_string()
        }
    }

    pub(crate) fn with_fulltext<R>(
        &self,
        f: impl FnOnce(&GlassDb<'_>, &IndexRef) -> Result<R>,
    ) -> Result<Option<R>> {
        self.with_index(self.fulltext.as_ref(), f)
    }

    pub(crate) fn with_title_index<R>(
        &self,
        f: impl FnOnce(&GlassDb<'_>, &IndexRef) -> Result<R>,
    ) -> Result<Option<R>> {
        self.with_index(self.title_index.as_ref(), f)
    }

    fn with_index<R>(
        &self,
        index: Option<&IndexRef>,
        f: impl FnOnce(&GlassDb<'_>, &IndexRef) -> Result<R>,
    ) -> Result<Option<R>> {
        let Some(ix) = index else {
            return Ok(None);
        };
        let bytes: Cow<'_, [u8]> = self.archive.source().slice(ix.offset, ix.len as usize)?;
        let db = GlassDb::open(&bytes)?;
        f(&db, ix).map(Some)
    }

    /// Resolve an agent-supplied path: `zim://name/path`, `C/path`, `A/path`, a bare
    /// path (percent-encoded or not, `_` or spaces), or a title. Redirects are followed.
    pub fn resolve_entry(&self, path: &str) -> Result<Resolved> {
        let raw = strip_uri(path.trim());
        let raw = raw.split('#').next().unwrap_or(raw);
        let raw = raw.trim_start_matches('/');
        if raw.is_empty()
            && let Some(main) = self.archive.main_entry()?
        {
            return self.finish(&main);
        }
        let decoded = percent_decode_str(raw).decode_utf8_lossy().into_owned();
        let mut candidates: Vec<String> = vec![raw.to_string()];
        if decoded != raw {
            if path.trim().starts_with("zim://") {
                candidates.insert(0, decoded.clone());
            } else {
                candidates.push(decoded.clone());
            }
        }
        let underscored = decoded.replace(' ', "_");
        if underscored != decoded {
            candidates.push(underscored);
        }
        for c in &candidates {
            if let Some(d) = self.archive.entry_by_path_compat(c)? {
                return self.finish(&d);
            }
            if let Some(d) = self.archive.entry_by_long_path(c)? {
                return self.finish(&d);
            }
        }
        for c in &candidates {
            if let Some(d) = self.archive.entry_by_title(c)? {
                return self.finish(&d);
            }
            let spaced = c.replace('_', " ");
            if spaced != *c
                && let Some(d) = self.archive.entry_by_title(&spaced)?
            {
                return self.finish(&d);
            }
        }
        Err(Error::NoSuchEntry {
            archive: self.info.name.clone(),
            path: path.to_string(),
        })
    }

    fn finish(&self, found: &Arc<Dirent>) -> Result<Resolved> {
        let target = self.archive.resolve(found)?;
        let redirected_from = (target.index != found.index).then(|| self.archive.user_path(found));
        let path = self.archive.user_path(&target);
        Ok(Resolved {
            dirent: target,
            path,
            redirected_from,
        })
    }

    /// Search this archive's title Xapian index (`None` when it has none).
    pub(crate) fn search_title_index(
        &self,
        query: &str,
        limit: usize,
    ) -> Result<Option<(u64, Vec<TitleCandidate>)>> {
        let analyzer = self.analyzer();
        let q_norm = crate::search::normalise(query);
        let q_stems = analyzer.terms(query);
        self.with_title_index(|db, _ix| {
            let res = zimz_glass::suggest::suggest(db, analyzer, query, 0, limit)?;
            let out = res
                .hits
                .iter()
                .map(|s| {
                    let path =
                        self.user_path_from_index(s.target_path.as_deref().unwrap_or(&s.path));
                    // The matched entry may be a redirect ("Photosynthesis" → "Synthesis"):
                    // show its own title, cased as the directory has it, with the target path.
                    let matched = self.user_path_from_index(&s.path);
                    let title = self
                        .entry_title(&matched)
                        .unwrap_or_else(|| s.title.clone());
                    TitleCandidate {
                        title_boost: crate::search::title_boost(
                            analyzer, &q_norm, &q_stems, &title,
                        ),
                        path,
                        title,
                        weight: s.weight,
                    }
                })
                .collect();
            Ok((u64::from(res.total), out))
        })
    }

    /// Prefix scan of this archive's title listing (as typed, then capitalised).
    pub(crate) fn scan_title_listing(
        &self,
        query: &str,
        limit: usize,
    ) -> Result<(u64, Vec<TitleCandidate>)> {
        let query = query.trim();
        if query.is_empty() || !self.has_listing() {
            return Ok((0, Vec::new()));
        }
        let analyzer = self.analyzer();
        let q_norm = crate::search::normalise(query);
        let q_stems = analyzer.terms(query);
        let archive = self.archive();
        let ns = archive.content_namespace();
        let mut variants = vec![query.to_string()];
        let mut chars = query.chars();
        if let Some(first) = chars.next() {
            let cap: String = first.to_uppercase().chain(chars).collect();
            if cap != query {
                variants.push(cap);
            }
        }
        let mut seen = std::collections::HashSet::new();
        let mut out = Vec::new();
        let mut total = 0u64;
        for v in &variants {
            let range = archive.find_title_prefix(ns, v)?;
            total += u64::from(range.end.saturating_sub(range.start));
            for pos in range {
                if out.len() >= limit {
                    break;
                }
                let d = archive.entry_by_title_position(pos)?;
                let target = archive.resolve(&d)?;
                if !target.is_item() || !seen.insert(target.index) {
                    continue;
                }
                let title = d.title().to_string();
                out.push(TitleCandidate {
                    title_boost: crate::search::title_boost(analyzer, &q_norm, &q_stems, &title),
                    path: archive.user_path(&target),
                    title,
                    weight: 0.0,
                });
            }
        }
        Ok((total, out))
    }

    /// The search mode that `select` maps to for this archive, if any.
    pub fn mode_for(&self, select: crate::search::ModeSelect) -> Option<Mode> {
        use crate::search::ModeSelect;
        match select {
            ModeSelect::Auto => self.info.search_mode,
            ModeSelect::Fulltext => self.has_fulltext().then_some(Mode::Fulltext),
            ModeSelect::Title => self.has_title_index().then_some(Mode::Title),
            ModeSelect::Listing => self.has_listing().then_some(Mode::Listing),
        }
    }
}

fn strip_uri(path: &str) -> &str {
    match path.strip_prefix("zim://") {
        Some(rest) => rest.split_once('/').map_or("", |(_, p)| p),
        None => path,
    }
}

/// A resolved entry: the item itself (redirects followed) and its canonical user path.
#[derive(Debug, Clone)]
pub struct Resolved {
    pub dirent: Arc<Dirent>,
    pub path: String,
    pub redirected_from: Option<String>,
}

/// A resolved entry together with its slot and canonical `zim://` URI.
pub(crate) struct ResolvedTarget<'a> {
    pub idx: usize,
    pub slot: &'a Slot,
    pub resolved: Resolved,
    pub uri: String,
    pub is_citation: bool,
}

/// An extracted article document with its resolved target and non-empty fallback title.
pub(crate) struct OpenedArticle<'a> {
    pub target: ResolvedTarget<'a>,
    pub doc: Arc<Document>,
    pub title: String,
}

fn clean_opt(s: Option<&str>) -> Option<&str> {
    s.map(str::trim).filter(|v| !v.is_empty())
}

fn matches_facets(info: &ArchiveInfo, language: Option<&str>, category: Option<&str>) -> bool {
    language.is_none_or(|l| info.matches_language(l))
        && category.is_none_or(|c| info.matches_category(c))
}

struct CacheInner {
    map: LruCache<(usize, u32, bool), Arc<Document>>,
    bytes: usize,
    hits: u64,
    misses: u64,
}

/// LRU of extracted documents, bounded by bytes of Markdown + text.
struct ExtractCache {
    inner: Mutex<CacheInner>,
    budget: usize,
}

fn document_bytes(doc: &Document) -> usize {
    let sections = doc
        .sections
        .iter()
        .map(|s| size_of::<zimz_extract::Section>() + s.title.len() + s.anchor.len())
        .sum::<usize>();
    doc.markdown.len() + doc.text.len() + doc.links.len() * 64 + sections + 256
}

impl ExtractCache {
    fn new(budget: usize) -> Self {
        Self {
            inner: Mutex::new(CacheInner {
                map: LruCache::unbounded(),
                bytes: 0,
                hits: 0,
                misses: 0,
            }),
            budget,
        }
    }

    fn get(&self, key: (usize, u32, bool)) -> Option<Arc<Document>> {
        let mut g = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(d) = g.map.get(&key).cloned() {
            g.hits += 1;
            Some(d)
        } else {
            g.misses += 1;
            None
        }
    }

    /// Look up a full cached document first, then a capped one, recording one hit or miss.
    fn get_full_or_capped(&self, slot_idx: usize, dirent_idx: u32) -> Option<Arc<Document>> {
        let mut g = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let hit = g
            .map
            .get(&(slot_idx, dirent_idx, false))
            .cloned()
            .or_else(|| g.map.get(&(slot_idx, dirent_idx, true)).cloned());
        if let Some(d) = hit {
            g.hits += 1;
            Some(d)
        } else {
            g.misses += 1;
            None
        }
    }

    fn insert(&self, key: (usize, u32, bool), doc: Arc<Document>) {
        let size = document_bytes(&doc);
        if size > self.budget {
            return;
        }
        let mut g = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(old) = g.map.put(key, doc) {
            g.bytes = g.bytes.saturating_sub(document_bytes(&old));
        }
        g.bytes += size;
        while g.bytes > self.budget {
            match g.map.pop_lru() {
                Some((_, old)) => g.bytes = g.bytes.saturating_sub(document_bytes(&old)),
                None => break,
            }
        }
    }

    fn stats(&self) -> ExtractCacheStats {
        let g = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        ExtractCacheStats {
            entries: g.map.len(),
            bytes: g.bytes,
            budget_bytes: self.budget,
            hits: g.hits,
            misses: g.misses,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ExtractCacheStats {
    pub entries: usize,
    pub bytes: usize,
    pub budget_bytes: usize,
    pub hits: u64,
    pub misses: u64,
}

/// All archives of a library, opened and catalogued.
pub struct Library {
    slots: Vec<Slot>,
    by_name: HashMap<String, usize>,
    failures: Vec<ScanFailure>,
    extract_cache: ExtractCache,
    cluster_pool: ClusterPool,
    config: LibraryConfig,
    scan_time: Duration,
}

impl std::fmt::Debug for Library {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Library")
            .field("archives", &self.slots.len())
            .field("failures", &self.failures.len())
            .finish_non_exhaustive()
    }
}

/// `*.zim` files plus the first part (`*.zimaa`) of split archives, sorted.
pub fn discover_files(dirs: &[PathBuf], recursive: bool) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    for dir in dirs {
        walk(dir, recursive, &mut out)?;
    }
    out.sort();
    out.dedup();
    Ok(out)
}

fn is_archive_file(path: &Path) -> bool {
    let name = path
        .file_name()
        .map_or_default(|n| n.to_string_lossy().to_lowercase());
    std::path::Path::new(&name)
        .extension()
        .is_some_and(|ext| ext == "zim" || ext == "zimaa")
}

fn walk(dir: &Path, recursive: bool, out: &mut Vec<PathBuf>) -> Result<()> {
    let entries = std::fs::read_dir(dir)
        .map_err(|e| Error::Invalid(format!("cannot read directory {}: {e}", dir.display())))?;
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        let ty = entry.file_type()?;
        let is_dir = if ty.is_symlink() {
            path.is_dir()
        } else {
            ty.is_dir()
        };
        if is_dir {
            if recursive {
                walk(&path, recursive, out)?;
            }
        } else if is_archive_file(&path) {
            out.push(path);
        }
    }
    Ok(())
}

fn glob_ci(pattern: &str, value: &str) -> bool {
    glob_match::glob_match(&pattern.to_lowercase(), &value.to_lowercase())
}

impl Library {
    /// Scan the configured directories and open every archive. Archives that fail to
    /// open are recorded in [`Library::failures`] rather than aborting the scan.
    pub fn scan(config: LibraryConfig) -> Result<Self> {
        let t0 = Instant::now();
        let mut files = discover_files(&config.dirs, config.recursive)?;
        files.extend(config.files.iter().cloned());
        files.dedup();
        let pool = ClusterPool::new(config.cluster_cache_bytes);
        let opened: Vec<(PathBuf, Result<Slot>)> = files
            .par_iter()
            .map(|f| (f.clone(), Slot::open(f, &pool)))
            .collect();
        let mut slots = Vec::with_capacity(opened.len());
        let mut failures = Vec::new();
        let mut taken: HashSet<String> = HashSet::new();
        for (file, result) in opened {
            match result {
                Ok(mut slot) => {
                    let name = unique_name(&slot, &file, &mut taken);
                    slot.info.name = name;
                    slot.info.priority = priority_for(&config.priorities, &slot.info.name, &file);
                    slots.push(slot);
                }
                Err(e) => failures.push(ScanFailure {
                    file: file.display().to_string(),
                    error: e.to_string(),
                }),
            }
        }
        let by_name = slots
            .iter()
            .enumerate()
            .map(|(i, s)| (s.info.name.clone(), i))
            .collect();
        Ok(Self {
            slots,
            by_name,
            failures,
            extract_cache: ExtractCache::new(config.extract_cache_bytes),
            cluster_pool: pool,
            config,
            scan_time: t0.elapsed(),
        })
    }

    pub fn config(&self) -> &LibraryConfig {
        &self.config
    }

    pub fn scan_time(&self) -> Duration {
        self.scan_time
    }

    pub fn failures(&self) -> &[ScanFailure] {
        &self.failures
    }

    pub fn slots(&self) -> &[Slot] {
        &self.slots
    }

    pub fn len(&self) -> usize {
        self.slots.len()
    }

    pub fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    pub fn archives(&self) -> impl Iterator<Item = &ArchiveInfo> {
        self.slots.iter().map(|s| &s.info)
    }

    /// Catalogue entries matching `filter` (substring over name, title, description,
    /// language, category, tags), all of them when `filter` is `None`.
    pub fn list(&self, filter: Option<&str>) -> Vec<&ArchiveInfo> {
        self.archives()
            .filter(|a| filter.is_none_or(|f| a.matches_filter(f)))
            .collect()
    }

    /// Catalogue response narrowed by optional substring `filter`, ISO 639-3 `language`,
    /// and `category`.
    pub fn list_archives(
        &self,
        filter: Option<&str>,
        language: Option<&str>,
        category: Option<&str>,
    ) -> ListArchivesResponse {
        let filter = clean_opt(filter);
        let language = clean_opt(language);
        let category = clean_opt(category);
        let archives: Vec<ArchiveInfo> = self
            .list(filter)
            .into_iter()
            .filter(|a| matches_facets(a, language, category))
            .cloned()
            .collect();
        let count = archives.len();
        ListArchivesResponse {
            archives,
            count,
            failures: self.failures.clone(),
        }
    }

    pub fn slot_index(&self, name: &str) -> Option<usize> {
        let name = name.trim();
        if let Some(&i) = self.by_name.get(name) {
            return Some(i);
        }
        self.slots.iter().position(|s| {
            s.info.name.eq_ignore_ascii_case(name)
                || s.info.uuid == name
                || file_stem_name(Path::new(&s.info.file)).eq_ignore_ascii_case(name)
        })
    }

    pub fn slot(&self, name: &str) -> Option<&Slot> {
        self.slot_index(name).map(|i| &self.slots[i])
    }

    /// Look up one archive by name (or uuid, or file stem).
    pub fn get(&self, name: &str) -> Result<&Slot> {
        self.slot(name)
            .ok_or_else(|| Error::NoSuchArchive(name.to_string()))
    }

    /// Indexes of the archives selected by `patterns` (names, uuids, file stems or
    /// globs such as `devdocs_*`; comma-separated lists are accepted too). An empty
    /// list selects every archive. Unknown patterns are an error.
    pub fn select(&self, patterns: &[String]) -> Result<Vec<usize>> {
        if self.slots.is_empty() {
            return Err(Error::Empty);
        }
        let pats: Vec<&str> = patterns
            .iter()
            .flat_map(|p| p.split(','))
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .collect();
        if pats.is_empty() {
            return Ok((0..self.slots.len()).collect());
        }
        let mut picked: Vec<usize> = Vec::new();
        for pat in pats {
            let mut matched = false;
            if let Some(i) = self.slot_index(pat) {
                picked.push(i);
                matched = true;
            } else {
                for (i, s) in self.slots.iter().enumerate() {
                    if glob_ci(pat, &s.info.name)
                        || glob_ci(pat, &file_stem_name(Path::new(&s.info.file)))
                    {
                        picked.push(i);
                        matched = true;
                    }
                }
            }
            if !matched {
                return Err(Error::NoSuchArchive(pat.to_string()));
            }
        }
        picked.sort_unstable();
        picked.dedup();
        Ok(picked)
    }

    /// [`select`](Self::select) narrowed to archives in `language` (ISO 639-3) and of
    /// `category`. Empty filters select everything; filters that leave nothing are an
    /// error that names what the library does contain.
    pub fn select_filtered(
        &self,
        patterns: &[String],
        language: Option<&str>,
        category: Option<&str>,
    ) -> Result<Vec<usize>> {
        let language = clean_opt(language);
        let category = clean_opt(category);
        let mut picked = self.select(patterns)?;
        if language.is_none() && category.is_none() {
            return Ok(picked);
        }
        picked.retain(|&i| matches_facets(&self.slots[i].info, language, category));
        if picked.is_empty() {
            return Err(Error::Invalid(format!(
                "no selected archive matches language {} and category {}; {}",
                language.map_or("(any)".to_string(), |l| format!("{l:?}")),
                category.map_or("(any)".to_string(), |c| format!("{c:?}")),
                self.facets_hint(),
            )));
        }
        Ok(picked)
    }

    /// Resolve the target slot for an entry-addressed call: `zim://archive/path` or explicit
    /// `archive`. Returns its slot index and whether `path` was a citation. A citation and
    /// an explicit `archive` must agree.
    pub(crate) fn target_slot(&self, archive: &str, path: &str) -> Result<(usize, bool)> {
        let cited = path
            .trim()
            .strip_prefix("zim://")
            .map(|s| s.split('/').next().unwrap_or(s));
        let name = match cited {
            Some(name) => name,
            None if archive.is_empty() => {
                return Err(Error::Invalid(
                    "archive is required unless path is a zim:// citation \
                     (take the archive name from list_archives or a search hit)"
                        .into(),
                ));
            }
            None => archive,
        };
        let idx = self
            .slot_index(name)
            .ok_or_else(|| Error::NoSuchArchive(name.to_string()))?;
        if cited.is_some() && !archive.is_empty() && self.slot_index(archive) != Some(idx) {
            return Err(Error::Invalid(format!(
                "archive {archive:?} differs from the citation's archive {name:?}; \
                 pass the citation alone or a matching archive"
            )));
        }
        Ok((idx, cited.is_some()))
    }

    /// Resolve an `(archive, path)` pair to its slot, canonical entry, and `zim://` URI.
    pub(crate) fn resolve_target(&self, archive: &str, path: &str) -> Result<ResolvedTarget<'_>> {
        let (idx, is_citation) = self.target_slot(archive, path)?;
        let slot = &self.slots[idx];
        let resolved = slot.resolve_entry(path)?;
        let uri = slot.uri(&resolved.path);
        Ok(ResolvedTarget {
            idx,
            slot,
            resolved,
            uri,
            is_citation,
        })
    }

    /// Resolve and extract an article, rejecting image entries uniformly and falling back
    /// to the directory entry title when the extracted document has none.
    pub(crate) fn open_article(&self, archive: &str, path: &str) -> Result<OpenedArticle<'_>> {
        let target = self.resolve_target(archive, path)?;
        self.open_resolved_article(target)
    }

    pub(crate) fn open_resolved_article<'a>(
        &self,
        target: ResolvedTarget<'a>,
    ) -> Result<OpenedArticle<'a>> {
        if let Some(raw_mime) = target.slot.archive().mime_type(&target.resolved.dirent) {
            let mime = mime_essence(raw_mime);
            if mime.starts_with("image/") {
                return Err(Error::Invalid(format!(
                    "{} is an image ({raw_mime}), not an article; use read_image to look at it",
                    target.resolved.path
                )));
            }
        }
        let doc = self.document(target.idx, &target.resolved.dirent)?;
        let title = if doc.title.is_empty() {
            target.resolved.dirent.title().to_string()
        } else {
            doc.title.clone()
        };
        Ok(OpenedArticle { target, doc, title })
    }

    /// `languages: eng, fra; categories: devdocs, wikipedia`, for error messages.
    pub fn facets_hint(&self) -> String {
        let mut languages = std::collections::BTreeSet::new();
        let mut categories = std::collections::BTreeSet::new();
        for a in self.archives() {
            for code in a.language.iter().flat_map(|l| l.split(',')) {
                languages.insert(code.trim().to_lowercase());
            }
            categories.extend(a.category.iter().map(|c| c.to_lowercase()));
        }
        format!(
            "languages present: {}; categories present: {}",
            languages.into_iter().collect::<Vec<_>>().join(", "),
            categories.into_iter().collect::<Vec<_>>().join(", ")
        )
    }

    /// Extract an entry (cached). Redirects must already be resolved.
    pub fn document(&self, slot_idx: usize, dirent: &Dirent) -> Result<Arc<Document>> {
        self.document_inner(slot_idx, dirent, None)
    }

    /// Like [`Library::document`], but very large items are extracted from their
    /// first `max_snippet_source_bytes` only: enough for a snippet, cheap enough for a
    /// search page.
    pub fn document_for_snippet(&self, slot_idx: usize, dirent: &Dirent) -> Result<Arc<Document>> {
        let cap = self.config.max_snippet_source_bytes;
        if cap == 0 {
            return self.document_inner(slot_idx, dirent, None);
        }
        // Check extract_cache before touching the archive: reuse a full document when
        // already cached, or a previously capped one.
        if let Some(doc) = self
            .extract_cache
            .get_full_or_capped(slot_idx, dirent.index)
        {
            return Ok(doc);
        }
        let slot = &self.slots[slot_idx];
        let size = slot.archive.item_size(dirent)?;
        let effective_cap = (size > cap as u64).then_some(cap);
        self.extract_and_cache(slot_idx, dirent, effective_cap)
    }

    fn document_inner(
        &self,
        slot_idx: usize,
        dirent: &Dirent,
        cap: Option<usize>,
    ) -> Result<Arc<Document>> {
        let key = (slot_idx, dirent.index, cap.is_some());
        if let Some(doc) = self.extract_cache.get(key) {
            return Ok(doc);
        }
        self.extract_and_cache(slot_idx, dirent, cap)
    }

    fn extract_and_cache(
        &self,
        slot_idx: usize,
        dirent: &Dirent,
        cap: Option<usize>,
    ) -> Result<Arc<Document>> {
        let key = (slot_idx, dirent.index, cap.is_some());
        let slot = &self.slots[slot_idx];
        let prefix = slot.link_prefix();
        let doc =
            zimz_extract::extract_capped(&slot.archive, dirent, slot.adapter, Some(&prefix), cap)?;
        let doc = Arc::new(doc);
        self.extract_cache.insert(key, doc.clone());
        Ok(doc)
    }

    pub fn extract_cache_stats(&self) -> ExtractCacheStats {
        self.extract_cache.stats()
    }

    /// The decoded-cluster cache shared by every archive of the library.
    pub fn cluster_pool(&self) -> &ClusterPool {
        &self.cluster_pool
    }
}

fn unique_name(slot: &Slot, file: &Path, taken: &mut HashSet<String>) -> String {
    let stem = file_stem_name(file);
    let mut candidates = Vec::new();
    if let Some(n) = ArchiveInfo::metadata_name(&slot.archive) {
        candidates.push(n);
    }
    candidates.push(stem.clone());
    for c in &candidates {
        if taken.insert(c.clone()) {
            return c.clone();
        }
    }
    let base = candidates.last().cloned().unwrap_or(stem);
    let mut n = 2;
    loop {
        let c = format!("{base}~{n}");
        if taken.insert(c.clone()) {
            return c;
        }
        n += 1;
    }
}

fn priority_for(priorities: &[(String, f64)], name: &str, file: &Path) -> f64 {
    let stem = file_stem_name(file);
    priorities
        .iter()
        .find(|(pat, _)| glob_ci(pat, name) || glob_ci(pat, &stem))
        .map_or(1.0, |(_, w)| *w)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uri_stripping() {
        assert_eq!(strip_uri("zim://wiki/Foo/bar"), "Foo/bar");
        assert_eq!(strip_uri("zim://wiki"), "");
        assert_eq!(strip_uri("Foo"), "Foo");
    }

    #[test]
    fn glob_is_case_insensitive() {
        assert!(glob_ci("DevDocs_*", "devdocs_en_git_2026-04"));
        assert!(!glob_ci("wiki*", "devdocs"));
    }

    #[test]
    fn priorities_first_match_wins() {
        let p = vec![("wikipedia*".to_string(), 2.0), ("*".to_string(), 0.5)];
        assert!((priority_for(&p, "wikipedia_en", Path::new("x.zim")) - 2.0).abs() < 1e-9);
        assert!((priority_for(&p, "devdocs", Path::new("x.zim")) - 0.5).abs() < 1e-9);
        assert!((priority_for(&[], "devdocs", Path::new("x.zim")) - 1.0).abs() < 1e-9);
    }

    #[test]
    fn extract_cache_evicts_by_bytes() {
        let cache = ExtractCache::new(2000);
        let make = |n: usize| {
            Arc::new(Document {
                title: String::new(),
                markdown: "x".repeat(n),
                text: String::new(),
                sections: Vec::new(),
                links: Vec::new(),
                word_count: 0,
                adapter: Adapter::Generic,
                source_path: String::new(),
            })
        };
        cache.insert((0, 1, false), make(500));
        cache.insert((0, 2, false), make(500));
        cache.insert((0, 3, false), make(500));
        let s = cache.stats();
        assert!(s.bytes <= 2000, "{s:?}");
        assert!(cache.get((0, 3, false)).is_some());
        assert!(
            cache.get((0, 1, false)).is_none(),
            "oldest entry should be evicted"
        );
        assert!(document_bytes(&make(5000)) > 2000);
        cache.insert((0, 4, false), make(5000));
        assert!(
            cache.get((0, 4, false)).is_none(),
            "oversize documents are not cached"
        );
    }
}
