//! `025` T206 gate: history, plan and profile come from the engine's own
//! `system.query_log`, filtered to the console login and bounded by a declared
//! limit.

#![cfg(feature = "ch-ui")]

mod support;

use axum::http::StatusCode;
use serde_json::json;
use support::ch_ui::{self, Harness};

#[tokio::test]
async fn history_lists_only_the_callers_recorded_statements() {
    let principal = ch_ui::cluster_admin();
    let harness = Harness::demo(principal.clone()).await;
    ch_ui::seed_table(&harness, &principal).await;

    let marker = "SELECT s FROM sales WHERE id = 3";
    let ran = harness
        .post("/v1/ch/query?database=demo", json!({ "sql": marker }))
        .await;
    assert!(ran.ok(), "{:?}", ran.body);

    let history = harness.get("/v1/ch/history?database=demo&limit=20").await;
    assert!(history.ok(), "{:?}", history.body);
    let rows = history.rows();
    let recorded = rows
        .iter()
        .find(|row| row["query"] == marker)
        .unwrap_or_else(|| panic!("the executed statement is not in {}", history.body));
    assert_eq!(recorded["user"], "admin", "the console login is recorded");
    assert_eq!(recorded["exception_code"], 0);
    assert!(recorded["query_duration_ms"].is_u64());
    assert!(
        rows.iter().all(|row| row["user"] == "admin"),
        "no other login's statement is shown: {}",
        history.body
    );

    let query_id = recorded["query_id"].as_str().unwrap();
    let entry = harness
        .get(&format!("/v1/ch/history/{query_id}?database=demo"))
        .await;
    assert!(entry.ok(), "{:?}", entry.body);
    assert_eq!(entry.body["query_id"], query_id);
    assert_eq!(entry.body["entry"]["query"], marker);
}

#[tokio::test]
async fn history_refuses_a_limit_past_the_declared_bound() {
    let principal = ch_ui::cluster_admin();
    let harness = Harness::demo(principal).await;
    let reply = harness.get("/v1/ch/history?database=demo&limit=501").await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{:?}", reply.body);
    assert_eq!(reply.code(), Some("bound_exceeded"));
    assert_eq!(reply.body["max"], 500);
}

#[tokio::test]
async fn history_names_an_entry_that_is_not_the_callers() {
    let principal = ch_ui::cluster_admin();
    let harness = Harness::demo(principal).await;
    let reply = harness
        .get("/v1/ch/history/not-a-real-query-id?database=demo")
        .await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND, "{:?}", reply.body);
    assert_eq!(reply.code(), Some("not_found"));
}

#[tokio::test]
async fn history_for_a_tenant_principal_is_its_own_live_query_log() {
    let (harness, _auth) = ch_ui::two_tenant(ch_ui::tenant("alice")).await;
    let alice = ch_ui::tenant("alice");
    let beta = spacestorage_node::handler::clickhouse_ui::ChUiScope {
        database: Some("beta".into()),
    };
    let alpha = spacestorage_node::handler::clickhouse_ui::ChUiScope {
        database: Some("alpha".into()),
    };
    use spacestorage_node::handler::clickhouse_ui::EditorReply;
    let marker = "SELECT name FROM system.settings LIMIT 1";
    let bob = ch_ui::tenant("bob");
    match harness.service.execute(&bob, &beta, marker).await {
        Ok(EditorReply::Rows { .. }) => {}
        other => panic!("bob's SELECT: {other:?}"),
    }
    match harness.service.execute(&alice, &alpha, marker).await {
        Ok(EditorReply::Rows { .. }) => {}
        other => panic!("alice's SELECT: {other:?}"),
    }
    let bob_rows = harness
        .service
        .history(&bob, &beta, Some(20))
        .await
        .expect("bob reads his own query log");
    assert!(
        bob_rows
            .iter()
            .any(|row| row["user"] == "bob" && row["query"].as_str() == Some(marker)),
        "bob's statement is really recorded: {bob_rows:?}"
    );

    // `system.query_log` is a virtual table: the engine already filters it to
    // the session's tenant, and the panel filters that live set to the caller's
    // own login. A tenant therefore reads its own history, never another
    // tenant's — and never another login's row inside the same tenant.
    let rows = harness
        .service
        .history(&alice, &alpha, Some(20))
        .await
        .expect("alice reads her own query log");
    assert!(!rows.is_empty(), "alice's finished statement is recorded");
    assert!(
        rows.iter().all(|row| row["user"] == "alice"),
        "only the caller's login: {rows:?}"
    );
    assert!(
        rows.iter().all(|row| row["tenant"] == "alpha"),
        "only the caller's tenant: {rows:?}"
    );
    assert!(
        !rows.iter().any(|row| row["user"] == "bob"),
        "bob's recorded statement never leaks into alice's history: {rows:?}"
    );

    let own = rows
        .iter()
        .find(|row| row["query"].as_str() == Some(marker))
        .unwrap_or_else(|| panic!("alice's own statement is missing: {rows:?}"));
    let entry = harness
        .service
        .history_entry(&alice, &alpha, own["query_id"].as_str().unwrap())
        .await
        .expect("the caller's own entry resolves");
    assert_eq!(entry["entry"]["user"], "alice");
}
