// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Regis Boudinot

//! Archive and cache diagnostics.

use serde::{Deserialize, Serialize};
use zimz_core::integrity::{self, Check};

use crate::library::{ExtractCacheStats, Library, ScanFailure};
use crate::{Error, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub enum Verify {
    /// Report what is known without reading the archive (default).
    #[default]
    None,
    /// Structural checks: pointer tables, ordering, title index, MIME types (reads
    /// every directory entry; seconds on very large archives).
    Quick,
    /// Quick checks plus the MD5 checksum and decoding of every cluster (reads the whole
    /// file; minutes for a 100 GB archive).
    Full,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct HealthRequest {
    /// One archive (name, uuid, file stem or glob); omit for every archive.
    #[serde(default)]
    pub archive: Option<String>,
    /// `none` (default): report indexes and caches only. `quick`: also check structure
    /// (seconds). `full`: also checksum the whole file (minutes; refused over HTTP).
    #[serde(default)]
    pub verify: Verify,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct CacheStats {
    /// Lookups answered from the cache.
    pub hits: u64,
    /// Lookups that were not in the cache.
    pub misses: u64,
    /// Entries held now.
    pub entries: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ArchiveHealth {
    pub name: String,
    pub file: String,
    pub uuid: String,
    pub size_bytes: u64,
    /// Milliseconds spent opening and probing the archive at startup.
    pub open_ms: f64,
    pub article_count: u32,
    pub has_fulltext_index: bool,
    pub fulltext_docs: Option<u32>,
    /// `fulltext_docs / html_count` (or `/ article_count` when the archive has no
    /// `Counter` metadata); well below 1.0 means many pages are not searchable by
    /// body text (typical for app-style archives and book collections).
    pub fulltext_coverage: Option<f64>,
    pub has_title_index: bool,
    pub title_docs: Option<u32>,
    pub has_title_listing: bool,
    /// `ok`, `mismatch`, `none` (archive has no checksum) or `skipped`.
    pub checksum: String,
    /// Problems found by the requested verification.
    pub problems: Vec<String>,
    /// Decoded-cluster cache: lookups since the archive was opened.
    pub cluster_cache: CacheStats,
    /// Bytes held by the cluster cache now.
    pub cluster_cache_bytes: usize,
    /// Clusters decoded in full since the archive was opened.
    pub cluster_decodes: u64,
    /// Parsed directory-entry cache.
    pub dirent_cache: CacheStats,
}

/// The decoded-cluster cache all archives share.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ClusterPoolStats {
    pub budget_bytes: usize,
    pub bytes: usize,
    pub clusters: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct HealthResponse {
    pub archives: Vec<ArchiveHealth>,
    /// Cluster cache shared by every archive; per-archive shares are on each archive.
    pub cluster_pool: ClusterPoolStats,
    /// Files that failed to open during the scan.
    pub failures: Vec<ScanFailure>,
    pub extract_cache: ExtractCacheStats,
    pub scan_ms: f64,
}

impl Library {
    #[allow(clippy::cast_precision_loss)]
    pub fn health(&self, req: &HealthRequest) -> Result<HealthResponse> {
        let selection = match &req.archive {
            Some(a) if !a.trim().is_empty() => self.select(std::slice::from_ref(a))?,
            _ => (0..self.len()).collect(),
        };
        if selection.is_empty() {
            return Err(Error::Empty);
        }
        let mut archives = Vec::with_capacity(selection.len());
        for i in selection {
            let slot = &self.slots()[i];
            let archive = slot.archive();
            let info = &slot.info;
            let mut problems = Vec::new();
            let mut checksum = "skipped".to_string();
            match req.verify {
                Verify::None => {}
                Verify::Quick => {
                    for p in integrity::run(archive, &Check::QUICK) {
                        problems.push(format!("{:?}: {}", p.check, p.message));
                    }
                }
                Verify::Full => {
                    let mut checks = Check::QUICK.to_vec();
                    checks.push(Check::Clusters);
                    for p in integrity::run(archive, &checks) {
                        problems.push(format!("{:?}: {}", p.check, p.message));
                    }
                    checksum = match archive.verify_checksum() {
                        Ok(true) => "ok".into(),
                        Ok(false) => {
                            problems.push("Checksum: MD5 mismatch".into());
                            "mismatch".into()
                        }
                        Err(zimz_core::Error::NoChecksum) => "none".into(),
                        Err(e) => {
                            problems.push(format!("Checksum: {e}"));
                            "error".into()
                        }
                    };
                }
            }
            let stats = archive.stats();
            let denominator = info.html_count.unwrap_or(u64::from(info.article_count));
            let coverage = info
                .fulltext_docs
                .filter(|_| denominator > 0)
                .map(|d| (f64::from(d) / denominator as f64).min(1.0));
            archives.push(ArchiveHealth {
                name: info.name.clone(),
                file: info.file.clone(),
                uuid: info.uuid.clone(),
                size_bytes: info.size_bytes,
                open_ms: slot.open_time().as_secs_f64() * 1000.0,
                article_count: info.article_count,
                has_fulltext_index: info.has_fulltext_index,
                fulltext_docs: info.fulltext_docs,
                fulltext_coverage: coverage.map(|c| (c * 1000.0).round() / 1000.0),
                has_title_index: info.has_title_index,
                title_docs: info.title_docs,
                has_title_listing: slot.has_listing(),
                checksum,
                problems,
                cluster_cache: CacheStats {
                    hits: stats.cluster_hits,
                    misses: stats.cluster_misses,
                    entries: stats.cached_clusters,
                },
                cluster_cache_bytes: stats.cached_bytes,
                cluster_decodes: stats.cluster_decodes,
                dirent_cache: CacheStats {
                    hits: stats.dirent_hits,
                    misses: stats.dirent_misses,
                    entries: stats.cached_dirents,
                },
            });
        }
        let pool = self.cluster_pool();
        Ok(HealthResponse {
            archives,
            cluster_pool: ClusterPoolStats {
                budget_bytes: pool.budget(),
                bytes: pool.bytes(),
                clusters: pool.len(),
            },
            failures: self.failures().to_vec(),
            extract_cache: self.extract_cache_stats(),
            scan_ms: self.scan_time().as_secs_f64() * 1000.0,
        })
    }
}
