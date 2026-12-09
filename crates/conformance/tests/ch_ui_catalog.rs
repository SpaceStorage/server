//! `025` T204 gate: the catalog panel reads real `system.*` state through the
//! same session a SQL statement runs on.

#![cfg(feature = "ch-ui")]

mod support;

use axum::http::StatusCode;
use support::ch_ui::{self, Harness};

#[tokio::test]
async fn catalog_lists_the_tenants_real_databases_tables_and_columns() {
    let principal = ch_ui::cluster_admin();
    let harness = Harness::demo(principal.clone()).await;
    ch_ui::seed_table(&harness, &principal).await;

    let databases = harness.get("/v1/ch/catalog/databases?database=demo").await;
    assert!(databases.ok(), "{:?}", databases.body);
    let demo = databases
        .rows()
        .iter()
        .find(|row| row["name"] == "demo")
        .unwrap_or_else(|| panic!("demo is not in {}", databases.body));
    assert_eq!(
        demo["engine"], "ColumnarCatalog",
        "the engine's own database row"
    );
    assert!(
        demo["tables"].as_u64().unwrap_or(0) >= 1,
        "system.databases reports the real table count: {demo}"
    );

    let tables = harness.get("/v1/ch/catalog/tables?database=demo").await;
    assert!(tables.ok(), "{:?}", tables.body);
    let sales = tables
        .rows()
        .iter()
        .find(|row| row["name"] == "sales")
        .unwrap_or_else(|| panic!("sales is not in {}", tables.body));
    assert_eq!(sales["engine"], "MergeTree");

    let detail = harness
        .get("/v1/ch/catalog/table?database=demo&table=sales")
        .await;
    assert!(detail.ok(), "{:?}", detail.body);
    assert_eq!(detail.body["database"], "demo");
    assert_eq!(detail.body["table"], "sales");
    let columns = detail.body["columns"].as_array().unwrap();
    let names: Vec<&str> = columns
        .iter()
        .map(|column| column["name"].as_str().unwrap_or_default())
        .collect();
    assert_eq!(names, vec!["d", "id", "s", "amount"]);
    assert_eq!(columns[1]["type"], "UInt64", "engine-reported column type");
    assert_eq!(detail.body["descriptor"]["name"], "sales");
}

#[tokio::test]
async fn catalog_names_an_unknown_table_instead_of_inventing_one() {
    let principal = ch_ui::cluster_admin();
    let harness = Harness::demo(principal).await;
    let reply = harness
        .get("/v1/ch/catalog/table?database=demo&table=absent")
        .await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND, "{:?}", reply.body);
    assert_eq!(reply.code(), Some("not_found"));
    assert!(
        reply.message().contains("absent"),
        "the refusal names the object: {}",
        reply.body
    );
}

#[tokio::test]
async fn catalog_requires_a_database_name() {
    let principal = ch_ui::cluster_admin();
    let harness = Harness::demo(principal).await;
    let reply = harness.get("/v1/ch/catalog/tables").await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{:?}", reply.body);
    assert_eq!(reply.code(), Some("invalid"));
}

#[tokio::test]
async fn clickhouse_section_is_cluster_scope_only() {
    use spacestorage_admin_ui::shell::{section_allowed_for_scope, ShellSection};
    assert!(section_allowed_for_scope(
        ShellSection::ClickHouse,
        "cluster"
    ));
    assert!(
        !section_allowed_for_scope(ShellSection::ClickHouse, "namespace"),
        "a namespace session gets the same refusal a SQL client gets, not a UI side door"
    );
}
