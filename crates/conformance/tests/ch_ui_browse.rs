//! `025` T207 gate: the data browser pages, filters and sorts with one bounded
//! `SELECT`, inserts through the handler, and exports a real result — never a
//! fabricated row or a silently clamped bound.

#![cfg(feature = "ch-ui")]

mod support;

use axum::http::StatusCode;
use serde_json::json;
use support::ch_ui::{self, Harness};

fn browse_body(page_size: u64, page_offset: u64) -> serde_json::Value {
    json!({
        "database": "demo",
        "table": "sales",
        "columns": ["id", "s"],
        "sort": { "column": "id", "direction": "asc" },
        "page_size": page_size,
        "page_offset": page_offset,
    })
}

#[tokio::test]
async fn browse_pages_through_one_real_select() {
    let principal = ch_ui::cluster_admin();
    let harness = Harness::demo(principal.clone()).await;
    ch_ui::seed_table(&harness, &principal).await;

    let first = harness.post("/v1/ch/browse", browse_body(2, 0)).await;
    assert!(first.ok(), "{:?}", first.body);
    assert_eq!(first.body["page_size"], 2);
    assert_eq!(first.body["page_offset"], 0);
    assert_eq!(first.body["rows_count"], 2);
    assert_eq!(first.body["rows"][0]["id"], 1);
    assert_eq!(first.body["rows"][1]["id"], 2);
    assert!(
        first.body["sql"].as_str().unwrap().contains("LIMIT 2"),
        "the panel shows the bounded statement it ran: {}",
        first.body["sql"]
    );

    let second = harness.post("/v1/ch/browse", browse_body(2, 2)).await;
    assert!(second.ok(), "{:?}", second.body);
    assert_eq!(second.body["rows_count"], 1);
    assert_eq!(second.body["rows"][0]["id"], 3);
}

#[tokio::test]
async fn browse_filters_and_sorts_with_the_tables_real_types() {
    let principal = ch_ui::cluster_admin();
    let harness = Harness::demo(principal.clone()).await;
    ch_ui::seed_table(&harness, &principal).await;

    let reply = harness
        .post(
            "/v1/ch/browse",
            json!({
                "database": "demo",
                "table": "sales",
                "columns": ["id", "amount"],
                "filters": [{ "column": "amount", "op": "gt", "value": 15 }],
                "sort": { "column": "id", "direction": "desc" },
                "page_size": 10,
            }),
        )
        .await;
    assert!(reply.ok(), "{:?}", reply.body);
    let rows = reply.body["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["id"], 3);
    assert_eq!(rows[1]["id"], 2);
}

#[tokio::test]
async fn browse_refuses_a_page_past_the_declared_bound_by_name() {
    let principal = ch_ui::cluster_admin();
    let harness = Harness::demo(principal.clone()).await;
    ch_ui::seed_table(&harness, &principal).await;
    let reply = harness.post("/v1/ch/browse", browse_body(1001, 0)).await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{:?}", reply.body);
    assert_eq!(reply.code(), Some("bound_exceeded"));
    assert_eq!(reply.body["what"], "browse page rows");
    assert_eq!(reply.body["max"], 1000);
}

#[tokio::test]
async fn browse_inserts_rows_through_the_same_statement_path() {
    let principal = ch_ui::cluster_admin();
    let harness = Harness::demo(principal.clone()).await;
    ch_ui::seed_table(&harness, &principal).await;

    let inserted = harness
        .post(
            "/v1/ch/insert",
            json!({
                "database": "demo",
                "table": "sales",
                "columns": ["d", "id", "s", "amount"],
                "values": [["2026-03-01", 4, "delta", 40]],
            }),
        )
        .await;
    assert!(inserted.ok(), "{:?}", inserted.body);
    assert_eq!(inserted.body["inserted_rows"], 1);
    assert!(inserted.body["sql"]
        .as_str()
        .unwrap()
        .starts_with("INSERT INTO `demo`.`sales`"));

    let all = harness
        .post(
            "/v1/ch/browse",
            json!({ "database": "demo", "table": "sales", "columns": ["id"], "page_size": 10 }),
        )
        .await;
    assert_eq!(all.body["rows_count"], 4, "{:?}", all.body);
}

#[tokio::test]
async fn browse_export_renders_real_formats_and_refuses_unknown_ones() {
    let principal = ch_ui::cluster_admin();
    let harness = Harness::demo(principal.clone()).await;
    ch_ui::seed_table(&harness, &principal).await;

    let csv = harness
        .post(
            "/v1/ch/export",
            json!({
                "database": "demo",
                "table": "sales",
                "columns": ["id", "s"],
                "sort": { "column": "id", "direction": "asc" },
                "format": "csv",
                "limit": 10,
            }),
        )
        .await;
    assert!(csv.ok(), "{:?}", csv.body);
    let text = String::from_utf8_lossy(&csv.raw);
    assert!(text.contains("alpha") && text.contains("gamma"), "{text}");
    assert_eq!(
        text.lines().filter(|line| !line.trim().is_empty()).count(),
        3,
        "the engine renders one CSV line per row: {text}"
    );

    let jsonl = harness
        .post(
            "/v1/ch/export",
            json!({
                "database": "demo",
                "table": "sales",
                "columns": ["id"],
                "format": "jsonl",
                "limit": 1,
            }),
        )
        .await;
    assert!(jsonl.ok(), "{:?}", jsonl.body);
    let text = String::from_utf8_lossy(&jsonl.raw).to_string();
    let lines: Vec<&str> = text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect();
    assert_eq!(lines.len(), 1, "the limit bounds the export");
    assert!(lines[0].contains("\"id\""), "{lines:?}");

    let refused = harness
        .post(
            "/v1/ch/export",
            json!({
                "database": "demo",
                "table": "sales",
                "format": "parquet",
            }),
        )
        .await;
    assert_eq!(refused.status, StatusCode::BAD_REQUEST, "{:?}", refused.body);
    assert!(
        refused.message().contains("parquet") && refused.message().contains("csv"),
        "the refusal names the format and the supported set: {}",
        refused.body
    );
}

#[tokio::test]
async fn browse_export_refuses_a_limit_past_the_declared_bound() {
    let principal = ch_ui::cluster_admin();
    let harness = Harness::demo(principal.clone()).await;
    ch_ui::seed_table(&harness, &principal).await;
    let reply = harness
        .post(
            "/v1/ch/export",
            json!({
                "database": "demo",
                "table": "sales",
                "format": "csv",
                "limit": 100_001,
            }),
        )
        .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{:?}", reply.body);
    assert_eq!(reply.code(), Some("bound_exceeded"));
    assert_eq!(reply.body["max"], 100_000);
}
