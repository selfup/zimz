// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Regis Boudinot

//! Reading one image entry, for an agent whose model can look at it.

use serde::{Deserialize, Serialize};

use crate::library::Library;
use crate::{Error, Result};

/// Bytes `read_image` returns when the request names no `max_bytes`.
pub const DEFAULT_MAX_IMAGE_BYTES: usize = 2 << 20;
/// Most bytes one image read may ask for (the schema states it).
pub const MAX_IMAGE_BYTES: usize = 10 << 20;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ImageRequest {
    /// Archive name. Optional when `path` is a `zim://` citation; if both are given they
    /// must name the same archive.
    #[serde(default)]
    pub archive: String,
    /// The image: the `zim://archive/path` destination of an `![alt](...)` in an article,
    /// or an entry path.
    pub path: String,
    /// Largest image to return, in bytes (default 2 MiB, at most 10 MiB). A larger image
    /// is not sent; the error says its size.
    #[serde(default = "default_max_bytes")]
    #[cfg_attr(feature = "schema", schemars(range(min = 1, max = 10_485_760)))]
    pub max_bytes: usize,
}

fn default_max_bytes() -> usize {
    DEFAULT_MAX_IMAGE_BYTES
}

/// How a client receives the bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "lowercase")]
pub enum ImageKind {
    /// A raster image (PNG, JPEG, GIF or WebP) for an image content block.
    Raster,
    /// SVG, which is text: a model can read the markup.
    Svg,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ImageResponse {
    pub archive: String,
    /// Canonical path of the image (redirects resolved).
    pub path: String,
    pub uri: String,
    /// Media type without parameters, e.g. `image/webp`.
    pub mime: String,
    pub kind: ImageKind,
    /// Size of the image in bytes.
    pub bytes: usize,
    /// The image itself. Not part of the structured result: clients receive it as a
    /// content block.
    #[serde(skip)]
    #[cfg_attr(feature = "schema", schemars(skip))]
    pub data: Vec<u8>,
}

/// The media type of an entry without its parameters: `image/svg+xml; charset=utf-8; …`
/// becomes `image/svg+xml`.
fn essence(mime: &str) -> String {
    mime.split(';').next().unwrap_or("").trim().to_lowercase()
}

/// What `read_image` can hand to a model, by media type.
fn kind_of(mime: &str) -> Option<ImageKind> {
    match mime {
        "image/png" | "image/jpeg" | "image/gif" | "image/webp" => Some(ImageKind::Raster),
        "image/svg+xml" => Some(ImageKind::Svg),
        _ => None,
    }
}

/// The byte limit a request gets: what it asked for, kept within `1..=MAX_IMAGE_BYTES`.
fn effective_limit(requested: usize) -> usize {
    requested.clamp(1, MAX_IMAGE_BYTES)
}

/// Why an entry of this media type is not served.
fn unsupported(path: &str, mime: &str) -> Error {
    Error::Invalid(if mime.starts_with("image/") {
        format!(
            "{path} is {mime}, which models cannot read; read_image returns PNG, JPEG, GIF, \
             WebP and SVG"
        )
    } else if mime.is_empty() {
        format!("{path} is not an image; use read_article for pages")
    } else {
        format!("{path} is {mime}, not an image; use read_article for pages")
    })
}

/// Why an image of `size` bytes is not served under `limit`.
fn too_large(path: &str, size: u64, limit: usize) -> Error {
    let way_out = if size > MAX_IMAGE_BYTES as u64 {
        format!("it is over the {MAX_IMAGE_BYTES} byte limit of this tool")
    } else {
        "raise max_bytes to fetch it".to_string()
    };
    Error::Invalid(format!(
        "{path} is {size} bytes, above max_bytes {limit}; {way_out}"
    ))
}

impl Library {
    pub fn read_image(&self, req: &ImageRequest) -> Result<ImageResponse> {
        let (idx, _) = self.target_slot(&req.archive, &req.path)?;
        let slot = &self.slots()[idx];
        let resolved = slot.resolve_entry(&req.path)?;
        let archive = slot.archive();
        let mime = essence(archive.mime_type(&resolved.dirent).unwrap_or(""));
        let kind = kind_of(&mime).ok_or_else(|| unsupported(&resolved.path, &mime))?;
        // The size is known without decoding the cluster, so an oversize image costs
        // nothing.
        let size = archive.item_size(&resolved.dirent)?;
        let limit = effective_limit(req.max_bytes);
        if size > limit as u64 {
            return Err(too_large(&resolved.path, size, limit));
        }
        let data = archive.item_data(&resolved.dirent)?.to_vec();
        Ok(ImageResponse {
            archive: slot.name().to_string(),
            uri: slot.uri(&resolved.path),
            path: resolved.path,
            mime,
            kind,
            bytes: data.len(),
            data,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn media_types_lose_their_parameters_and_case() {
        assert_eq!(
            essence("image/svg+xml; charset=utf-8; profile=\"https://x\""),
            "image/svg+xml"
        );
        assert_eq!(essence("Image/WebP"), "image/webp");
        assert_eq!(essence(""), "");
    }

    #[test]
    fn only_formats_a_model_can_read_are_served() {
        for m in ["image/png", "image/jpeg", "image/gif", "image/webp"] {
            assert_eq!(kind_of(m), Some(ImageKind::Raster), "{m}");
        }
        assert_eq!(kind_of("image/svg+xml"), Some(ImageKind::Svg));
        for m in ["image/avif", "image/bmp", "image/tiff", "text/html", ""] {
            assert_eq!(kind_of(m), None, "{m}");
        }
    }

    #[test]
    fn limits_are_kept_within_what_the_tool_allows() {
        assert_eq!(effective_limit(0), 1);
        assert_eq!(effective_limit(500), 500);
        assert_eq!(effective_limit(MAX_IMAGE_BYTES), MAX_IMAGE_BYTES);
        assert_eq!(effective_limit(usize::MAX), MAX_IMAGE_BYTES);
        assert_eq!(
            effective_limit(DEFAULT_MAX_IMAGE_BYTES),
            DEFAULT_MAX_IMAGE_BYTES
        );
    }

    #[test]
    fn refusals_say_what_the_entry_is_and_what_to_do() {
        let msg = |e: Error| e.to_string();
        let t = msg(unsupported("I/a.avif", "image/avif"));
        assert!(
            t.contains("I/a.avif is image/avif") && t.contains("PNG, JPEG"),
            "{t}"
        );
        let t = msg(unsupported("Page", "text/html"));
        assert!(
            t.contains("text/html, not an image") && t.contains("read_article"),
            "{t}"
        );
        let t = msg(unsupported("Page", ""));
        assert_eq!(t, "Page is not an image; use read_article for pages");

        let t = msg(too_large("I/a.png", 3_000_000, 2_097_152));
        assert_eq!(
            t,
            "I/a.png is 3000000 bytes, above max_bytes 2097152; raise max_bytes to fetch it"
        );
        let t = msg(too_large("I/a.png", 20_000_000, 10_485_760));
        assert!(
            t.contains("20000000 bytes") && t.contains("over the 10485760 byte limit"),
            "{t}"
        );
        assert!(
            !t.contains("raise max_bytes"),
            "raising it cannot help: {t}"
        );
    }
}
