// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Regis Boudinot

#![allow(dead_code)]

use std::sync::{Arc, OnceLock};

use rmcp::model::{ReadResourceRequestParams, ResourceContents};
use rmcp::service::{RoleClient, RunningService};
use zimz_search::{Library, LibraryConfig};
use zimz_testkit::fixtures;

pub fn library() -> Option<Arc<Library>> {
    static LIBRARY: OnceLock<Option<Arc<Library>>> = OnceLock::new();
    LIBRARY
        .get_or_init(|| {
            let climate = fixtures::file("withns/wikipedia_en_climate_change_mini_2024-06.zim")?;
            let small = fixtures::file("nons/small.zim")?;
            Some(Arc::new(
                Library::scan(LibraryConfig {
                    files: vec![climate, small],
                    ..LibraryConfig::default()
                })
                .unwrap(),
            ))
        })
        .clone()
}

pub async fn read_text_resource(
    client: &RunningService<RoleClient, ()>,
    uri: impl Into<String>,
) -> (String, Option<String>) {
    let resource = client
        .read_resource(ReadResourceRequestParams::new(uri.into()))
        .await
        .unwrap();
    let ResourceContents::TextResourceContents {
        text, mime_type, ..
    } = &resource.contents[0]
    else {
        panic!("expected text resource");
    };
    (text.clone(), mime_type.clone())
}
