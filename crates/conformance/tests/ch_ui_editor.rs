//! `025` T205 gate: the SQL editor executes real statements, explains real
//! plans, completes from real schema objects and keeps the `497` cross-tenant
//! refusal of the client path.

#![cfg(feature = "ch-ui")]

mod support;

use axum::http::StatusCode;
use serde_json::json;
use support::ch_ui::{self, Harness};

#[tokio::test]
async fn editor_runs_a_statement_and_returns_the_engines_rows() {
    let principal = ch_ui::cluster_admin();
    let harness = Harness::demo(principal.clone()).await;
    ch_ui::seed_table(&harness, &principal).await;

    let reply = harness
        .post(
            "/v1/ch/query?database=demo",
            json!({ "sql": "SELECT id, s FROM sales ORDER BY id" }),
        )
        .await;
    assert!(reply.ok(), "{:?}", reply.body);
    assert_eq!(reply.body["kind"], "rows");
    assert_eq!(reply.body["rows_count"], 3);
    let rows = reply.body["rows"].as_array().unwrap();
    assert_eq!(rows[0]["id"], 1);
    assert_eq!(rows[0]["s"], "alpha");
    assert_eq!(rows[2]["s"], "gamma");
    let columns = reply.body["columns"].as_array().unwrap();
    assert_eq!(columns[0]["name"], "id");
    assert_eq!(columns[0]["type"], "UInt64");
}

#[tokio::test]
async fn editor_runs_a_multi_statement_script_as_a_batch() {
    let principal = ch_ui::cluster_admin();
    let harness = Harness::demo(principal.clone()).await;
    ch_ui::seed_table(&harness, &principal).await;

    let reply = harness
        .post(
            "/v1/ch/query?database=demo",
            json!({ "sql": "SELECT count() FROM sales; SELECT max(id) FROM sales" }),
        )
        .await;
    assert!(reply.ok(), "{:?}", reply.body);
    assert_eq!(reply.body["kind"], "batch");
    let statements = reply.body["statements"].as_array().unwrap();
    assert_eq!(statements.len(), 2);
    assert_eq!(statements[0]["kind"], "rows");
    assert_eq!(statements[1]["kind"], "rows");
}

#[tokio::test]
async fn editor_plan_is_the_engines_own_explain() {
    let principal = ch_ui::cluster_admin();
    let harness = Harness::demo(principal.clone()).await;
    ch_ui::seed_table(&harness, &principal).await;

    let reply = harness
        .post(
            "/v1/ch/explain?database=demo",
            json!({ "sql": "SELECT id FROM sales WHERE id = 1" }),
        )
        .await;
    assert!(reply.ok(), "{:?}", reply.body);
    let rows = reply.body["rows"].as_array().unwrap();
    assert!(!rows.is_empty(), "EXPLAIN returns the engine plan");
}

#[tokio::test]
async fn editor_completion_reads_real_schema_objects() {
    let principal = ch_ui::cluster_admin();
    let harness = Harness::demo(principal.clone()).await;
    ch_ui::seed_table(&harness, &principal).await;

    let reply = harness
        .get("/v1/ch/completion?database=demo&prefix=sal")
        .await;
    assert!(reply.ok(), "{:?}", reply.body);
    let candidates = reply.rows();
    assert!(
        candidates.iter().any(|candidate| candidate["text"] == "sales"),
        "the real table is offered: {}",
        reply.body
    );
    assert!(
        candidates
            .iter()
            .all(|candidate| candidate["kind"] != "table" || candidate["text"] == "sales"),
        "no invented table: {}",
        reply.body
    );

    let columns = harness
        .get("/v1/ch/completion?database=demo&table=sales&prefix=am")
        .await;
    assert!(columns.ok(), "{:?}", columns.body);
    assert!(columns
        .rows()
        .iter()
        .any(|candidate| candidate["text"] == "amount"));
}

#[tokio::test]
async fn editor_engine_refusals_keep_their_code() {
    let principal = ch_ui::cluster_admin();
    let harness = Harness::demo(principal).await;
    let reply = harness
        .post(
            "/v1/ch/query?database=demo",
            json!({ "sql": "SELECT id FROM absent_table" }),
        )
        .await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND, "{:?}", reply.body);
    assert_eq!(reply.body["code"], 60, "{:?}", reply.body);
    assert_eq!(reply.body["name"], "UNKNOWN_TABLE");
}

#[tokio::test]
async fn editor_refuses_a_foreign_tenant_with_497_like_the_sql_path() {
    let (harness, _auth) = ch_ui::two_tenant(ch_ui::tenant("alice")).await;
    // bob owns beta and creates a table there.
    let bob = ch_ui::tenant("bob");
    use spacestorage_node::handler::clickhouse_ui::EditorReply;
    let scope = spacestorage_node::handler::clickhouse_ui::ChUiScope {
        database: Some("beta".into()),
    };
    match harness
        .service
        .execute(
            &bob,
            &scope,
            "CREATE TABLE secret (id UInt64, s String) ENGINE = MergeTree() ORDER BY id",
        )
        .await
    {
        Ok(EditorReply::Ok { .. }) => {}
        other => panic!("bob's own CREATE: {other:?}"),
    }

    let alice = ch_ui::tenant("alice");
    let foreign = spacestorage_node::handler::clickhouse_ui::ChUiScope {
        database: Some("beta".into()),
    };
    let error = harness
        .service
        .catalog_tables(&alice, &foreign, "beta")
        .await
        .expect_err("alice may not address beta");
    assert_eq!(
        error.status(),
        StatusCode::FORBIDDEN,
        "cross-tenant is a forbidden, not a not-found: {error:?}"
    );
    let body = error.body();
    assert_eq!(body["code"], 497, "the engine's own ACCESS_DENIED code");
    assert_eq!(body["name"], "ACCESS_DENIED");
    assert!(body["message"].as_str().unwrap().contains("beta"));
}

#[tokio::test]
async fn editor_refuses_the_reserved_cluster_login_for_a_non_admin() {
    let (harness, _auth) = ch_ui::two_tenant(ch_ui::tenant("admin")).await;
    let principal = ch_ui::tenant("admin");
    let scope = Default::default();
    let error = harness
        .service
        .catalog_databases(&principal, &scope)
        .await
        .expect_err("a non-admin may not borrow the cluster login");
    let body = error.body();
    assert_eq!(body["code"], "forbidden");
    assert!(body["message"]
        .as_str()
        .unwrap()
        .contains("reserved cluster login"));
}
