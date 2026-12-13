// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Regis Boudinot

//! End-to-end MCP tests: a real rmcp client talks to the server over an in-memory
//! duplex pipe, so the wire format, schemas and tool results are all exercised.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use rmcp::ServiceExt;
use rmcp::model::{
    CallToolRequestParams, CallToolResult, ReadResourceRequestParams, ResourceContents,
};
use rmcp::service::{RoleClient, RunningService};
use serde_json::{Value, json};
use zimz_mcp::ZimServer;
use zimz_search::{Library, LibraryConfig};

const CLIMATE: &str = "wikipedia_en_climate_change";

fn fixture(name: &str) -> PathBuf {
    let p = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures/zim-testing-suite/data")
        .join(name);
    assert!(
        p.is_file(),
        "fixture missing: {} (run scripts/fetch-fixtures.sh)",
        p.display()
    );
    p
}

fn library() -> Arc<Library> {
    Arc::new(
        Library::scan(LibraryConfig {
            files: vec![
                fixture("withns/wikipedia_en_climate_change_mini_2024-06.zim"),
                fixture("nons/small.zim"),
            ],
            ..LibraryConfig::default()
        })
        .unwrap(),
    )
}

async fn connect() -> RunningService<RoleClient, ()> {
    let (client_io, server_io) = tokio::io::duplex(1 << 20);
    let (sr, sw) = tokio::io::split(server_io);
    let (cr, cw) = tokio::io::split(client_io);
    // `serve` completes the initialize handshake, so the server must run in its own
    // task before the client starts talking.
    let server = ZimServer::new(library());
    tokio::spawn(async move {
        let running = server.serve((sr, sw)).await.expect("server start");
        let _ = running.waiting().await;
    });
    ().serve((cr, cw)).await.expect("client start")
}

async fn call(client: &RunningService<RoleClient, ()>, name: &str, args: Value) -> CallToolResult {
    let arguments = args.as_object().cloned().unwrap_or_default();
    client
        .call_tool(CallToolRequestParams::new(name.to_string()).with_arguments(arguments))
        .await
        .unwrap_or_else(|e| panic!("{name}: {e}"))
}

fn text_of(r: &CallToolResult) -> String {
    r.content
        .iter()
        .filter_map(|c| c.as_text().map(|t| t.text.clone()))
        .collect::<Vec<_>>()
        .join("\n")
}

#[tokio::test]
async fn initialize_advertises_tools_resources_and_instructions() {
    let client = connect().await;
    let info = client.peer_info().expect("server info");
    assert_eq!(info.server_info.as_ref().unwrap().name, "zimz");
    assert!(info.capabilities.tools.is_some());
    assert!(info.capabilities.resources.is_some());
    assert!(
        info.instructions
            .as_deref()
            .unwrap()
            .contains("read_article")
    );
    client.cancel().await.unwrap();
}

#[tokio::test]
async fn tool_list_is_complete_annotated_and_matches_snapshot() {
    let client = connect().await;
    let tools = client.list_all_tools().await.unwrap();
    let mut names: Vec<&str> = tools.iter().map(|t| t.name.as_ref()).collect();
    names.sort_unstable();
    assert_eq!(
        names,
        vec![
            "archive_health",
            "context",
            "find_in_article",
            "links",
            "list_archives",
            "outline",
            "read_article",
            "read_image",
            "search",
            "suggest",
        ]
    );
    for t in &tools {
        let a = t
            .annotations
            .as_ref()
            .unwrap_or_else(|| panic!("{} has no annotations", t.name));
        assert_eq!(a.read_only_hint, Some(true), "{}", t.name);
        assert_eq!(a.idempotent_hint, Some(true), "{}", t.name);
        assert_eq!(a.open_world_hint, Some(false), "{}", t.name);
        assert!(t.output_schema.is_some(), "{} has no output schema", t.name);
        assert!(
            t.description.as_ref().is_some_and(|d| d.len() > 40),
            "{}",
            t.name
        );
        assert_eq!(
            t.input_schema.get("type").and_then(Value::as_str),
            Some("object"),
            "{}",
            t.name
        );
    }
    // Field docs reach the schema so agents see what parameters mean.
    let search = tools.iter().find(|t| t.name == "search").unwrap();
    let props = search.input_schema.get("properties").unwrap();
    assert!(props.get("query").is_some());
    assert!(
        props["snippet_chars"]["description"]
            .as_str()
            .unwrap()
            .contains("snippet")
    );

    let mut sorted = tools.clone();
    sorted.sort_by(|a, b| a.name.cmp(&b.name));
    let rendered = serde_json::to_string_pretty(&sorted).unwrap();
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/snapshots/tools.json");
    zimz_testkit::snapshot::assert_matches(&path, &rendered, "tool schemas");
    client.cancel().await.unwrap();
}

#[tokio::test]
async fn list_archives_and_search_return_text_and_structured_content() {
    let client = connect().await;
    let r = call(&client, "list_archives", json!({})).await;
    assert_eq!(r.is_error, Some(false));
    let s = r.structured_content.as_ref().unwrap();
    assert_eq!(s["count"], 2);
    assert!(text_of(&r).contains(CLIMATE));

    let r = call(&client, "list_archives", json!({"filter": "climate"})).await;
    assert_eq!(r.structured_content.unwrap()["count"], 1);

    let r = call(
        &client,
        "search",
        json!({"query": "greenhouse gas emissions", "archives": [CLIMATE], "limit": 3}),
    )
    .await;
    assert_eq!(r.is_error, Some(false));
    let s = r.structured_content.as_ref().unwrap();
    assert_eq!(s["hits"].as_array().unwrap().len(), 3);
    assert_eq!(s["hits"][0]["title"], "Greenhouse gas emissions");
    assert!(s["hits"][0]["uri"].as_str().unwrap().starts_with("zim://"));
    // Diagnostics stay out of the structured result.
    assert!(s["hits"][0].get("mode").is_none() && s["hits"][0].get("rank").is_none());
    assert!(s.get("elapsed_ms").is_none() && s["hits"][0].get("partial").is_none());
    assert!(s["next_cursor"].is_string());
    let text = text_of(&r);
    assert!(text.contains("1. Greenhouse gas emissions"), "{text}");
    assert!(text.contains("next_cursor:"), "{text}");
    client.cancel().await.unwrap();
}

#[tokio::test]
async fn read_article_outline_links_suggest_and_health() {
    let client = connect().await;
    let r = call(
        &client,
        "read_article",
        json!({"archive": CLIMATE, "path": "Carbon dioxide", "max_chars": 400}),
    )
    .await;
    assert_eq!(r.is_error, Some(false));
    let s = r.structured_content.as_ref().unwrap();
    assert_eq!(s["title"], "Carbon dioxide");
    assert_eq!(s["truncated"], true);
    assert_eq!(s["content"].as_str().unwrap().chars().count(), 400);
    assert!(s["outline"].as_array().is_some_and(|o| !o.is_empty()));
    let text = text_of(&r);
    assert!(text.starts_with("# Carbon dioxide"), "{text}");
    assert!(text.contains("pick a section"), "{text}");

    let r = call(
        &client,
        "outline",
        json!({"archive": CLIMATE, "path": "A/Carbon_dioxide"}),
    )
    .await;
    let s = r.structured_content.as_ref().unwrap();
    let sections = s["sections"].as_array().unwrap();
    let empty: Vec<Value> = Vec::new();
    assert_ne!(sections, &empty);

    let r = call(
        &client,
        "read_article",
        json!({"archive": CLIMATE, "path": "A/Carbon_dioxide", "section": "0"}),
    )
    .await;
    assert_eq!(r.is_error, Some(false));
    assert!(r.structured_content.unwrap()["section"].is_string());

    let r = call(
        &client,
        "links",
        json!({"archive": CLIMATE, "path": "A/Carbon_dioxide", "limit": 5}),
    )
    .await;
    let s = r.structured_content.as_ref().unwrap();
    assert_eq!(s["links"].as_array().unwrap().len(), 5);
    assert!(text_of(&r).contains("internal link(s)"));

    let r = call(
        &client,
        "suggest",
        json!({"prefix": "carbon d", "limit": 5}),
    )
    .await;
    let s = r.structured_content.as_ref().unwrap();
    let first = s["suggestions"][0]["title"]
        .as_str()
        .unwrap()
        .to_lowercase();
    assert!(first.starts_with("carbon d"), "{first}");

    let r = call(
        &client,
        "archive_health",
        json!({"archive": "small", "verify": "quick"}),
    )
    .await;
    let s = r.structured_content.as_ref().unwrap();
    assert_eq!(s["archives"].as_array().unwrap().len(), 1);
    assert_eq!(s["archives"][0]["problems"].as_array().unwrap().len(), 0);
    client.cancel().await.unwrap();
}

#[tokio::test]
async fn context_packs_cited_excerpts() {
    let client = connect().await;
    let r = call(
        &client,
        "context",
        json!({"query": "carbon dioxide atmosphere", "budget_chars": 2500, "per_hit_chars": 500, "max_hits": 3}),
    )
    .await;
    assert_eq!(r.is_error, Some(false));
    let s = r.structured_content.as_ref().unwrap();
    let excerpts = s["excerpts"].as_array().unwrap();
    assert!(!excerpts.is_empty() && excerpts.len() <= 3);
    assert!(s["chars_used"].as_u64().unwrap() <= 2500);
    assert!(excerpts[0]["uri"].as_str().unwrap().starts_with("zim://"));
    let text = text_of(&r);
    assert!(text.contains("Source: zim://"), "{text}");
    assert!(text.contains("excerpt(s)"), "{text}");
    let cited = excerpts
        .iter()
        .find(|e| e["section"].is_string())
        .expect("a section citation");
    let uri = cited["uri"].as_str().unwrap();
    let read = call(&client, "read_article", json!({"path": uri})).await;
    let article = read.structured_content.unwrap();
    assert_eq!(article["uri"], uri);
    assert_eq!(article["section"], cited["section"]);
    let resource = client
        .read_resource(ReadResourceRequestParams::new(uri.to_owned()))
        .await
        .unwrap();
    let ResourceContents::TextResourceContents { text, .. } = &resource.contents[0] else {
        panic!("expected text")
    };
    assert!(text.starts_with(article["content"].as_str().unwrap()));
    client.cancel().await.unwrap();
}

#[tokio::test]
async fn errors_are_tool_errors_not_protocol_errors() {
    let client = connect().await;
    let r = call(
        &client,
        "read_article",
        json!({"archive": "nope", "path": "x"}),
    )
    .await;
    assert_eq!(r.is_error, Some(true));
    assert!(
        text_of(&r).contains("no archive matches"),
        "{}",
        text_of(&r)
    );
    let r = call(
        &client,
        "read_article",
        json!({"archive": CLIMATE, "path": "Definitely_missing"}),
    )
    .await;
    assert_eq!(r.is_error, Some(true));
    assert!(text_of(&r).contains("not found"));
    let r = call(&client, "search", json!({"query": "   "})).await;
    assert_eq!(r.is_error, Some(true));
    // Schema violations are reported as tool errors too (rmcp turns them into isError).
    let r = call(&client, "search", json!({"limit": 3})).await;
    assert_eq!(r.is_error, Some(true));
    client.cancel().await.unwrap();
}

#[tokio::test]
async fn resources_list_and_read() {
    let client = connect().await;
    let list = client.list_resources(None).await.unwrap();
    let uris: Vec<&str> = list.resources.iter().map(|r| r.uri.as_str()).collect();
    assert!(
        uris.contains(&format!("zim://{CLIMATE}").as_str()),
        "{uris:?}"
    );
    let templates = client.list_resource_templates(None).await.unwrap();
    assert!(
        templates
            .resource_templates
            .iter()
            .any(|t| t.uri_template == "zim://{archive}/{path}{?format,offset,max_chars}")
    );

    let r = client
        .read_resource(ReadResourceRequestParams::new(format!(
            "zim://{CLIMATE}/A/Carbon_dioxide"
        )))
        .await
        .unwrap();
    let ResourceContents::TextResourceContents {
        text, mime_type, ..
    } = &r.contents[0]
    else {
        panic!("expected text");
    };
    assert_eq!(mime_type.as_deref(), Some("text/markdown"));
    assert!(text.contains("Carbon dioxide"));
    assert!(text.len() > 2000);

    let r = client
        .read_resource(ReadResourceRequestParams::new(format!(
            "zim://{CLIMATE}/Carbon_dioxide?format=html"
        )))
        .await
        .unwrap();
    let ResourceContents::TextResourceContents {
        text, mime_type, ..
    } = &r.contents[0]
    else {
        panic!("expected text");
    };
    assert_eq!(mime_type.as_deref(), Some("text/html"));
    assert!(text.contains('<'));

    let r = client
        .read_resource(ReadResourceRequestParams::new(format!("zim://{CLIMATE}")))
        .await
        .unwrap();
    let ResourceContents::TextResourceContents { text, .. } = &r.contents[0] else {
        panic!("expected text");
    };
    let v: Value = serde_json::from_str(text).unwrap();
    assert_eq!(v["name"], CLIMATE);

    assert!(
        client
            .read_resource(ReadResourceRequestParams::new("zim://nope/x"))
            .await
            .is_err()
    );
    assert!(
        client
            .read_resource(ReadResourceRequestParams::new("http://example.com"))
            .await
            .is_err()
    );
    client.cancel().await.unwrap();
}

#[tokio::test]
async fn every_input_property_is_described_and_limits_are_bounded() {
    let client = connect().await;
    let tools = client.list_all_tools().await.unwrap();
    for t in &tools {
        assert!(t.title.is_some(), "{} has no top-level title", t.name);
        let props = t.input_schema["properties"].as_object().unwrap();
        for (name, schema) in props {
            assert!(
                schema
                    .get("description")
                    .and_then(Value::as_str)
                    .is_some_and(|d| !d.is_empty()),
                "{}.{name} has no description",
                t.name
            );
        }
    }
    // Limits the server enforces are visible to the model as schema bounds.
    let bounds = [
        ("search", "limit", 50),
        ("search", "snippet_chars", 2000),
        ("suggest", "limit", 50),
        ("read_article", "max_chars", 50_000),
        ("context", "budget_chars", 60_000),
        ("context", "per_hit_chars", 20_000),
        ("context", "max_hits", 20),
        ("links", "limit", 500),
        ("find_in_article", "max_matches", 20),
        ("find_in_article", "context_chars", 2000),
        ("read_image", "max_bytes", 10_485_760),
    ];
    for (tool, field, max) in bounds {
        let t = tools.iter().find(|t| t.name == tool).unwrap();
        assert_eq!(
            t.input_schema["properties"][field]["maximum"], max,
            "{tool}.{field}"
        );
    }
    client.cancel().await.unwrap();
}

#[tokio::test]
async fn section_accepts_an_outline_index_and_citations_work_without_archive() {
    let client = connect().await;
    let r = call(
        &client,
        "read_article",
        json!({"archive": CLIMATE, "path": "A/Carbon_dioxide", "section": 0}),
    )
    .await;
    assert_eq!(r.is_error, Some(false), "{}", text_of(&r));
    assert!(r.structured_content.unwrap()["section"].is_string());
    let r = call(
        &client,
        "read_article",
        json!({"archive": CLIMATE, "path": "A/Carbon_dioxide", "sections": [0, "Carbon dioxide"]}),
    )
    .await;
    assert_eq!(r.is_error, Some(false), "{}", text_of(&r));

    let citation = format!("zim://{CLIMATE}/A/Carbon_dioxide");
    let r = call(&client, "outline", json!({"path": citation})).await;
    assert_eq!(r.is_error, Some(false), "{}", text_of(&r));
    assert_eq!(r.structured_content.unwrap()["archive"], CLIMATE);
    let r = call(&client, "links", json!({"path": citation, "limit": 3})).await;
    assert_eq!(r.is_error, Some(false), "{}", text_of(&r));
    assert_eq!(
        r.structured_content.unwrap()["links"]
            .as_array()
            .unwrap()
            .len(),
        3
    );

    // A citation and an archive that disagree are an error, not a silent pick.
    let r = call(
        &client,
        "outline",
        json!({"archive": "small", "path": citation}),
    )
    .await;
    assert_eq!(r.is_error, Some(true));
    assert!(
        text_of(&r).contains("differs from the citation"),
        "{}",
        text_of(&r)
    );
    // Without a citation the archive is required, and the error says so.
    let r = call(&client, "links", json!({"path": "A/Carbon_dioxide"})).await;
    assert_eq!(r.is_error, Some(true));
    assert!(
        text_of(&r).contains("archive is required"),
        "{}",
        text_of(&r)
    );
    client.cancel().await.unwrap();
}

#[tokio::test]
async fn errors_carry_candidates_and_next_steps() {
    let client = connect().await;
    // A fragment of a real name lists the archives that contain it.
    let r = call(
        &client,
        "read_article",
        json!({"archive": "clim", "path": "x"}),
    )
    .await;
    // `clim` is a valid unique prefix or stem match only if the library resolves it; either
    // way the error must name real archives or point at list_archives.
    if r.is_error == Some(true) {
        let t = text_of(&r);
        assert!(t.contains(CLIMATE) || t.contains("list_archives"), "{t}");
    }
    let r = call(
        &client,
        "read_article",
        json!({"archive": "no_such_archive", "path": "x"}),
    )
    .await;
    assert_eq!(r.is_error, Some(true));
    let t = text_of(&r);
    assert!(
        t.contains("no archive matches") && t.contains("list_archives"),
        "{t}"
    );

    // A mistyped title lists similar titles from that archive.
    let r = call(
        &client,
        "read_article",
        json!({"archive": CLIMATE, "path": "Carbon_dioxid"}),
    )
    .await;
    assert_eq!(r.is_error, Some(true));
    let t = text_of(&r);
    assert!(
        t.contains("not found") && t.contains("Similar titles"),
        "{t}"
    );
    assert!(t.contains("Carbon dioxide"), "{t}");

    let r = call(
        &client,
        "search",
        json!({"query": "carbon", "cursor": "bogus"}),
    )
    .await;
    assert_eq!(r.is_error, Some(true));
    assert!(text_of(&r).contains("omit cursor"), "{}", text_of(&r));
    client.cancel().await.unwrap();
}

#[tokio::test]
async fn list_archives_is_brief_by_default_and_filters_by_language_and_category() {
    let client = connect().await;
    let r = call(&client, "list_archives", json!({"filter": "climate"})).await;
    let brief = &r.structured_content.as_ref().unwrap()["archives"][0];
    assert_eq!(brief["name"], CLIMATE);
    for field in [
        "file",
        "uuid",
        "adapter",
        "zim_version",
        "has_fulltext_index",
    ] {
        assert!(brief.get(field).is_none(), "brief entry has {field}");
    }
    assert!(brief["search_mode"].is_string());

    let r = call(
        &client,
        "list_archives",
        json!({"filter": "climate", "detail": "full"}),
    )
    .await;
    let full = &r.structured_content.as_ref().unwrap()["archives"][0];
    for field in [
        "file",
        "uuid",
        "adapter",
        "zim_version",
        "has_fulltext_index",
    ] {
        assert!(full.get(field).is_some(), "full entry lacks {field}");
    }

    // A language that exists keeps the archive; one that does not lists what exists.
    let language = full["language"].as_str().unwrap().to_string();
    let first = language.split(',').next().unwrap().to_string();
    let r = call(&client, "list_archives", json!({"language": first})).await;
    let names: Vec<&str> = r.structured_content.as_ref().unwrap()["archives"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["name"].as_str().unwrap())
        .collect();
    assert!(names.contains(&CLIMATE), "{names:?}");
    let r = call(&client, "list_archives", json!({"language": "zzz"})).await;
    assert_eq!(r.is_error, Some(false));
    assert_eq!(r.structured_content.as_ref().unwrap()["count"], 0);
    assert!(text_of(&r).contains("languages present"), "{}", text_of(&r));
    let r = call(&client, "list_archives", json!({"category": "no-such"})).await;
    assert_eq!(r.structured_content.as_ref().unwrap()["count"], 0);
    client.cancel().await.unwrap();
}

#[tokio::test]
async fn retrieval_tools_filter_by_language_and_category() {
    let client = connect().await;
    let r = call(
        &client,
        "search",
        json!({"query": "carbon dioxide", "language": "zzz"}),
    )
    .await;
    assert_eq!(r.is_error, Some(true));
    assert!(text_of(&r).contains("languages present"), "{}", text_of(&r));
    for (tool, args) in [
        (
            "suggest",
            json!({"prefix": "carbon", "category": "no-such"}),
        ),
        ("context", json!({"query": "carbon", "language": "zzz"})),
    ] {
        let r = call(&client, tool, args).await;
        assert_eq!(r.is_error, Some(true), "{tool}");
    }

    // A matching language keeps working, and a cursor is tied to the filters it came from.
    let info = call(&client, "list_archives", json!({"filter": "climate"})).await;
    let lang = info.structured_content.unwrap()["archives"][0]["language"]
        .as_str()
        .unwrap()
        .split(',')
        .next()
        .unwrap()
        .to_string();
    let args = json!({"query": "greenhouse gas emissions", "archives": [CLIMATE], "limit": 2});
    let r = call(&client, "search", args.clone()).await;
    let cursor = r.structured_content.unwrap()["next_cursor"]
        .as_str()
        .unwrap()
        .to_string();
    let mut filtered = args;
    filtered["language"] = json!(lang);
    let r = call(&client, "search", filtered.clone()).await;
    assert_eq!(r.is_error, Some(false), "{}", text_of(&r));
    filtered["cursor"] = json!(cursor);
    let r = call(&client, "search", filtered).await;
    assert_eq!(r.is_error, Some(true));
    assert!(text_of(&r).contains("omit cursor"), "{}", text_of(&r));
    client.cancel().await.unwrap();
}

#[tokio::test]
async fn structured_results_are_slim_and_context_reports_more() {
    let client = connect().await;
    let r = call(
        &client,
        "context",
        json!({"query": "carbon dioxide atmosphere", "max_hits": 1}),
    )
    .await;
    let s = r.structured_content.as_ref().unwrap();
    assert_eq!(s["excerpts"].as_array().unwrap().len(), 1);
    assert_eq!(s["more_available"], true);
    let e = &s["excerpts"][0];
    for gone in ["path", "chars", "matched_terms"] {
        assert!(e.get(gone).is_none(), "excerpt still has {gone}");
    }
    for gone in ["hits_considered", "fallback_used", "elapsed_ms", "query"] {
        assert!(s.get(gone).is_none(), "context still has {gone}");
    }
    assert!(
        text_of(&r).contains("more matching articles exist"),
        "{}",
        text_of(&r)
    );

    let r = call(
        &client,
        "read_article",
        json!({"archive": CLIMATE, "path": "Carbon dioxide", "max_chars": 300}),
    )
    .await;
    let s = r.structured_content.as_ref().unwrap();
    for gone in ["path", "adapter", "links_count", "word_count"] {
        assert!(s.get(gone).is_none(), "article still has {gone}");
    }
    assert!(s["outline"][0].get("uri").is_none());
    assert!(s["next_offset"].is_u64() && s["truncated"] == true);

    let r = call(
        &client,
        "outline",
        json!({"archive": CLIMATE, "path": "Carbon dioxide"}),
    )
    .await;
    let s = r.structured_content.as_ref().unwrap();
    assert!(s.get("path").is_none() && s.get("word_count").is_none());
    assert!(s["sections"][0].get("uri").is_none());

    let r = call(
        &client,
        "links",
        json!({"archive": CLIMATE, "path": "Carbon dioxide", "limit": 2}),
    )
    .await;
    let l = &r.structured_content.as_ref().unwrap()["links"][0];
    assert!(l.get("path").is_none() && l.get("exists").is_none());
    assert!(l["uri"].as_str().unwrap().starts_with("zim://"));

    let r = call(
        &client,
        "suggest",
        json!({"prefix": "carbon d", "limit": 2}),
    )
    .await;
    let s = r.structured_content.as_ref().unwrap();
    assert!(s["suggestions"][0].get("mode").is_none());
    assert!(s["approx_matches"].is_u64() && s.get("elapsed_ms").is_none());
    client.cancel().await.unwrap();
}

#[tokio::test]
async fn zero_results_explain_what_to_try() {
    let client = connect().await;
    let r = call(&client, "search", json!({"query": "zzqqxxnotaword"})).await;
    assert_eq!(r.is_error, Some(false));
    assert!(text_of(&r).contains("No hits."), "{}", text_of(&r));
    let r = call(&client, "suggest", json!({"prefix": "zzqqxxnotaword"})).await;
    assert!(
        text_of(&r).contains("No titles start with"),
        "{}",
        text_of(&r)
    );
    let r = call(&client, "context", json!({"query": "zzqqxxnotaword"})).await;
    assert!(text_of(&r).contains("No excerpts found"), "{}", text_of(&r));
    client.cancel().await.unwrap();
}

#[tokio::test]
async fn find_in_article_returns_cited_passages_and_guides_errors() {
    let client = connect().await;
    let r = call(
        &client,
        "find_in_article",
        json!({"path": format!("zim://{CLIMATE}/A/Carbon_dioxide"), "query": "atmosphere", "max_matches": 3, "context_chars": 200}),
    )
    .await;
    assert_ne!(r.is_error, Some(true), "{}", text_of(&r));
    let v = r.structured_content.clone().expect("structured");
    assert_eq!(v["title"], "Carbon dioxide");
    let matches = v["matches"].as_array().unwrap();
    assert!(!matches.is_empty() && matches.len() <= 3);
    assert!(v["total_chars"].as_u64().unwrap() > 1000);
    assert!(v["occurrences"].as_u64().unwrap() >= matches.len() as u64);
    for m in matches {
        assert!(m["uri"].as_str().unwrap().starts_with("zim://"));
        assert!(m["text"].as_str().unwrap().chars().count() <= 260);
        assert!(m["offset"].is_u64());
        assert!(m.get("matched_terms").is_none(), "slim: {m}");
    }
    let text = text_of(&r);
    assert!(
        text.contains("offset") && text.contains("read_article"),
        "{text}"
    );

    // the reported offset continues in read_article
    let first = &matches[0];
    let read = call(
        &client,
        "read_article",
        json!({"path": v["uri"], "offset": first["offset"], "max_chars": 50}),
    )
    .await;
    let content = read.structured_content.unwrap()["content"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(
        first["text"]
            .as_str()
            .unwrap()
            .starts_with(content.trim_end()),
        "{content}"
    );

    // unknown article: a tool error with candidates, not a protocol error
    let missing = call(
        &client,
        "find_in_article",
        json!({"archive": CLIMATE, "path": "A/Carbon_dioxid", "query": "x"}),
    )
    .await;
    assert_eq!(missing.is_error, Some(true));
    assert!(
        text_of(&missing).contains("Similar titles"),
        "{}",
        text_of(&missing)
    );
    let empty = call(
        &client,
        "find_in_article",
        json!({"archive": CLIMATE, "path": "A/Carbon_dioxide", "query": " "}),
    )
    .await;
    assert_eq!(empty.is_error, Some(true));
    client.cancel().await.unwrap();
}

#[tokio::test]
async fn search_and_context_add_resource_links_for_their_citations() {
    let client = connect().await;
    for (tool, args) in [
        ("search", json!({"query": "carbon dioxide", "limit": 4})),
        ("context", json!({"query": "carbon dioxide", "max_hits": 3})),
    ] {
        let r = call(&client, tool, args).await;
        let links: Vec<_> = r
            .content
            .iter()
            .filter_map(|c| c.as_resource_link())
            .collect();
        assert!(!links.is_empty(), "{tool} has no resource links");
        let uris: Vec<&str> = links.iter().map(|l| l.uri.as_str()).collect();
        let mut unique = uris.clone();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(unique.len(), uris.len(), "{tool}: duplicates {uris:?}");
        for l in &links {
            assert!(l.uri.starts_with("zim://"), "{}", l.uri);
            assert_eq!(l.mime_type.as_deref(), Some("text/markdown"));
            assert_ne!(l.name, "");
        }
        // each link is readable through resources/read
        let read = client
            .read_resource(ReadResourceRequestParams::new(links[0].uri.clone()))
            .await
            .unwrap();
        assert_eq!(read.contents.len(), 1);
    }
    // an error result carries no links
    let bad = call(
        &client,
        "search",
        json!({"query": "x", "archives": ["nope"]}),
    )
    .await;
    if bad.is_error == Some(true) {
        assert!(bad.content.iter().all(|c| c.as_resource_link().is_none()));
    }
    client.cancel().await.unwrap();
}

#[tokio::test]
async fn resource_reads_are_windowed_and_say_how_to_continue() {
    let client = connect().await;
    let uri = format!("zim://{CLIMATE}/A/Carbon_dioxide");
    let read = |uri: String| {
        let client = &client;
        async move {
            let r = client
                .read_resource(ReadResourceRequestParams::new(uri))
                .await
                .unwrap();
            let ResourceContents::TextResourceContents { text, .. } = &r.contents[0] else {
                panic!("expected text");
            };
            text.clone()
        }
    };
    let whole = read(uri.clone()).await;
    assert!(!whole.contains("[truncated:"), "fits the default window");

    // a small window is cut, bounded, and names the URI that continues it
    let first = read(format!("{uri}?max_chars=500")).await;
    let (body, trailer) = first.split_once("\n\n[truncated:").expect("trailer");
    assert_eq!(body.chars().count(), 500);
    let next = trailer
        .split("read on at ")
        .nth(1)
        .unwrap()
        .trim_end_matches(']');
    assert_eq!(next, format!("{uri}?max_chars=500&offset=500"));

    // following it returns the next window, and the pieces rebuild the article
    let second = read(next.to_string()).await;
    let second_body = second.split("\n\n[truncated:").next().unwrap();
    assert!(whole.starts_with(&format!("{body}{second_body}")));

    // the last window has no trailer; format and fragment survive; limits clamp
    let tail = read(format!("{uri}?offset=100000000")).await;
    assert!(!tail.contains("[truncated:"));
    let text = read(format!("{uri}?format=text&max_chars=300")).await;
    assert!(
        text.contains("?format=text&max_chars=300&offset=300"),
        "{text}"
    );
    let huge = read(format!("{uri}?max_chars=99999999999")).await;
    assert!(huge.len() <= 200_000 * 4 + 400);
    client.cancel().await.unwrap();
}

#[tokio::test]
async fn read_image_returns_image_blocks_svg_markup_and_guides_errors() {
    use base64::Engine as _;
    let client = connect().await;

    // A raster image: an image content block, with the facts as structured content.
    let r = call(
        &client,
        "read_image",
        json!({"path": format!("zim://{CLIMATE}/I/Nokia_Battery.jpg.webp")}),
    )
    .await;
    assert_eq!(r.is_error, Some(false), "{}", text_of(&r));
    let s = r.structured_content.as_ref().unwrap();
    assert_eq!(s["mime"], "image/webp");
    assert_eq!(s["kind"], "raster");
    assert_eq!(s["path"], "I/Nokia_Battery.jpg.webp");
    assert_eq!(
        s["uri"],
        format!("zim://{CLIMATE}/I/Nokia_Battery.jpg.webp")
    );
    assert!(s.get("data").is_none(), "bytes travel as a content block");
    let image = r.content.iter().find_map(|c| c.as_image()).expect("image");
    assert_eq!(image.mime_type, "image/webp");
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(&image.data)
        .unwrap();
    assert_eq!(bytes.len() as u64, s["bytes"].as_u64().unwrap());
    assert!(bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WEBP");
    assert!(text_of(&r).contains("the image follows"), "{}", text_of(&r));

    // The destination an article shows is accepted as written, percent-encoding included.
    let r = call(
        &client,
        "read_image",
        json!({"path": format!(
            "zim://{CLIMATE}/I/Antarctica_%28orthographic_projection%29.svg.png.webp"
        )}),
    )
    .await;
    assert_eq!(r.is_error, Some(false), "{}", text_of(&r));
    assert_eq!(
        r.structured_content.as_ref().unwrap()["path"],
        "I/Antarctica_(orthographic_projection).svg.png.webp"
    );

    // `archive` plus a path works like for articles, and PNG keeps its media type.
    let r = call(
        &client,
        "read_image",
        json!({"archive": CLIMATE, "path": "-/favicon"}),
    )
    .await;
    assert_eq!(r.is_error, Some(false), "{}", text_of(&r));
    assert_eq!(r.structured_content.as_ref().unwrap()["mime"], "image/png");

    // SVG is text a model can read: no image block, the markup instead.
    let r = call(
        &client,
        "read_image",
        json!({"archive": CLIMATE, "path": "I/1588998cfcc19dfa85d415410c1b29380d61de79.svg"}),
    )
    .await;
    assert_eq!(r.is_error, Some(false), "{}", text_of(&r));
    assert!(r.content.iter().all(|c| c.as_image().is_none()));
    let s = r.structured_content.as_ref().unwrap();
    assert_eq!(s["mime"], "image/svg+xml", "parameters are dropped");
    assert_eq!(s["kind"], "svg");
    assert!(text_of(&r).contains("<svg"), "{}", text_of(&r));

    // Too large: refused with the size and the way out; no bytes are sent.
    let r = call(
        &client,
        "read_image",
        json!({"archive": CLIMATE, "path": "I/Nokia_Battery.jpg.webp", "max_bytes": 100}),
    )
    .await;
    assert_eq!(r.is_error, Some(true));
    assert!(r.content.iter().all(|c| c.as_image().is_none()));
    let t = text_of(&r);
    assert!(
        t.contains("above max_bytes 100") && t.contains("raise max_bytes"),
        "{t}"
    );

    // An article is not an image; the error names the tool to use.
    let r = call(
        &client,
        "read_image",
        json!({"archive": CLIMATE, "path": "Carbon dioxide"}),
    )
    .await;
    assert_eq!(r.is_error, Some(true));
    assert!(text_of(&r).contains("use read_article"), "{}", text_of(&r));

    // And the other way round: read_article sends an image to read_image.
    let r = call(
        &client,
        "read_article",
        json!({"archive": CLIMATE, "path": "I/Nokia_Battery.jpg.webp"}),
    )
    .await;
    assert_eq!(r.is_error, Some(true));
    assert!(text_of(&r).contains("use read_image"), "{}", text_of(&r));

    // Missing entries get the same candidate guidance as the other tools.
    let r = call(
        &client,
        "read_image",
        json!({"archive": CLIMATE, "path": "I/missing.webp"}),
    )
    .await;
    assert_eq!(r.is_error, Some(true));
    assert!(text_of(&r).contains("not found"), "{}", text_of(&r));
    client.cancel().await.unwrap();
}

#[tokio::test]
async fn zero_char_limits_clamp_to_minimum_one() {
    let client = connect().await;
    let r = call(
        &client,
        "read_article",
        json!({"archive": CLIMATE, "path": "Carbon dioxide", "max_chars": 0}),
    )
    .await;
    assert_eq!(r.is_error, Some(false), "{}", text_of(&r));
    let s = r.structured_content.unwrap();
    assert_eq!(s["content"].as_str().unwrap().chars().count(), 1);
    assert_eq!(s["next_offset"], 1);

    let r = call(
        &client,
        "context",
        json!({"query": "carbon", "budget_chars": 0}),
    )
    .await;
    assert_eq!(r.is_error, Some(false), "{}", text_of(&r));
    let t = text_of(&r);
    assert!(t.contains("of 1 chars"), "{t}");
    let s = r.structured_content.unwrap();
    assert_eq!(s["excerpts"].as_array().unwrap().len(), 1);
    client.cancel().await.unwrap();
}
