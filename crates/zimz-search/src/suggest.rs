// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Regis Boudinot

//! Federated title suggestions (type-ahead).

use std::time::Instant;

use rayon::prelude::*;
use serde::{Deserialize, Serialize};

use crate::catalog::Mode;
use crate::fusion::fuse;
use crate::library::{Library, Slot, TitleCandidate};
use crate::{Error, Result};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct SuggestRequest {
    /// Beginning of a title, one or more words (the last may be partial), e.g.
    /// `Carbon d`.
    pub prefix: String,
    /// Limit to these archives: names from `list_archives`, uuids, file stems or globs
    /// such as `devdocs_*`. Empty = every archive.
    #[serde(default)]
    pub archives: Vec<String>,
    /// Only archives in this ISO 639-3 language, e.g. `eng`.
    #[serde(default)]
    pub language: Option<String>,
    /// Only archives of this category, e.g. `wikipedia`, `devdocs`.
    #[serde(default)]
    pub category: Option<String>,
    /// Suggestions to return.
    #[serde(default = "default_limit")]
    #[cfg_attr(feature = "schema", schemars(range(min = 1, max = 50)))]
    pub limit: usize,
}

fn default_limit() -> usize {
    10
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct SuggestionHit {
    pub archive: String,
    pub path: String,
    pub title: String,
    pub uri: String,
    pub mode: Mode,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct SuggestResponse {
    pub prefix: String,
    pub suggestions: Vec<SuggestionHit>,
    pub total_estimate: u64,
    /// Number of archives that were searched.
    pub archives_searched: usize,
    pub warnings: Vec<String>,
    pub elapsed_ms: u64,
}

type Run = (Mode, u64, Vec<TitleCandidate>);
type Tagged = (usize, Mode, TitleCandidate);

fn run(slot: &Slot, prefix: &str, limit: usize) -> Result<Run> {
    if let Some((total, cands)) = slot.search_title_index(prefix, limit)? {
        return Ok((Mode::Title, total, cands));
    }
    let (total, cands) = slot.scan_title_listing(prefix, limit)?;
    Ok((Mode::Listing, total, cands))
}

impl Library {
    pub fn suggest(&self, req: &SuggestRequest) -> Result<SuggestResponse> {
        let t0 = Instant::now();
        let prefix = req.prefix.trim();
        if prefix.is_empty() {
            return Err(Error::Invalid(
                "prefix is empty; pass the first letters of a title, e.g. \"Photosyn\"".into(),
            ));
        }
        let limit = req.limit.clamp(1, 50);
        let selection = self.select_filtered(
            &req.archives,
            req.language.as_deref(),
            req.category.as_deref(),
        )?;
        let results: Vec<(usize, Result<Run>)> = selection
            .par_iter()
            .map(|&i| (i, run(&self.slots()[i], prefix, limit)))
            .collect();
        let mut warnings = Vec::new();
        let mut runs = Vec::new();
        for (i, r) in results {
            match r {
                Ok(v) => runs.push((i, v)),
                Err(e) => warnings.push(format!("{}: {e}", self.slots()[i].name())),
            }
        }
        let archives_searched = runs.len();
        let total_estimate = runs.iter().map(|(_, (_, t, _))| *t).sum();
        let lists: Vec<(f64, Vec<Tagged>)> = runs
            .into_iter()
            .map(|(i, (mode, _, cands))| {
                let w = self.slots()[i].info.priority;
                (w, cands.into_iter().map(|c| (i, mode, c)).collect())
            })
            .collect();
        let fused = fuse(lists, |(_, _, c)| c.title_boost);
        let suggestions = fused
            .into_iter()
            .take(limit)
            .map(|f| {
                let (i, mode, c) = f.item;
                let slot = &self.slots()[i];
                SuggestionHit {
                    archive: slot.name().to_string(),
                    uri: slot.uri(&c.path),
                    path: c.path,
                    title: c.title,
                    mode,
                }
            })
            .collect();
        Ok(SuggestResponse {
            prefix: prefix.to_string(),
            suggestions,
            total_estimate,
            archives_searched,
            warnings,
            elapsed_ms: t0.elapsed().as_millis() as u64,
        })
    }
}
