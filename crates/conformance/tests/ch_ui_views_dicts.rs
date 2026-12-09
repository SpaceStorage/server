//! `025` T209 gate: views and dictionaries are read from the engine's own
//! `system.tables` / `system.view_refreshes` / `system.dictionaries`, and their
//! management actions are real `DROP VIEW` / `DROP DICTIONARY` /
//! `SYSTEM RELOAD DICTIONARY` statements through the SQL gate (`FR-CH-228`).
//!
//! Creation stays in the editor: the panel composes a statement and executes it
//! on a real session, exactly as a client would. Nothing is cached and no row is
//! fabricated; a view/dictionary that the engine does not hold is absent.

#![cfg(feature = "ch-ui")]

mod support;

use axum::http::StatusCode;
use serde_json::{Value, json};
use support::ch_ui::{self, Harness};
use spacestorage_admin_ui::UiPrincipal;

const DICTIONARY_SQL: &str = "CREATE DICTIONARY d (\
    id UInt64, name String DEFAULT 'unknown', parent UInt64 HIERARCHICAL\
) PRIMARY KEY id \
SOURCE(CLICKHOUSE(TABLE 'demo.dsrc')) \
LAYOUT(FLAT()) LIFETIME(MIN 1 MAX 2)";

async fn execute_ok(harness: &Harness, principal: &UiPrincipal, sql: &str) {
    use spacestorage_node::handler::clickhouse_ui::EditorReply;
    match harness.service.execute(principal, &Default::default(), sql).await {
        Ok(EditorReply::Ok { .. }) | Ok(EditorReply::Batch { .. }) => {}
        Ok(other) => panic!("{sql}: unexpected {other:?}"),
        Err(error) => panic!("{sql}: {error:?}"),
    }
}

async fn fixture() -> (Harness, UiPrincipal) {
    let principal = ch_ui::cluster_admin();
    let harness = Harness::demo(principal.clone()).await;
    for sql in [
        "CREATE TABLE dsrc (id UInt64, name String, parent UInt64) \
         ENGINE = MergeTree() ORDER BY id",
        "INSERT INTO dsrc VALUES (1, 'one', 0), (2, 'two', 1), (3, 'three', 2)",
        "CREATE TABLE dst (id UInt64) ENGINE = MergeTree() ORDER BY id",
        "CREATE VIEW v AS SELECT id, name FROM dsrc WHERE id > 1",
        "CREATE MATERIALIZED VIEW mv REFRESH EVERY 1 SECOND TO dst AS SELECT id FROM dsrc",
        DICTIONARY_SQL,
    ] {
        execute_ok(&harness, &principal, sql).await;
    }
    (harness, principal)
}

fn names(value: &Value) -> Vec<&str> {
    value
        .as_array()
        .unwrap_or_else(|| panic!("expected an array, got {value}"))
        .iter()
        .map(|row| row["name"].as_str().unwrap_or_default())
        .collect()
}

#[tokio::test]
async fn views_panel_lists_stored_views_and_the_live_refresh_schedule() {
    let (harness, _principal) = fixture().await;

    let reply = harness.get("/v1/ch/views?database=demo").await;
    assert!(reply.ok(), "{:?}", reply.body);
    let views = reply.body["views"].as_array().unwrap();
    assert_eq!(names(&reply.body["views"]), vec!["mv", "v"]);

    let view = views.iter().find(|row| row["name"] == "v").unwrap();
    assert_eq!(view["database"], "demo");
    assert_eq!(view["engine"], "View");
    assert!(
        view["create_table_query"]
            .as_str()
            .unwrap()
            .contains("CREATE VIEW demo.v"),
        "the engine's own definition is shown: {view}"
    );

    let materialized = views.iter().find(|row| row["name"] == "mv").unwrap();
    assert_eq!(materialized["engine"], "MaterializedView");

    // The refresh row is the engine's live schedule/status, not a placeholder.
    let refreshes = reply.body["refreshes"].as_array().unwrap();
    assert_eq!(refreshes.len(), 1, "{refreshes:?}");
    assert_eq!(refreshes[0]["database"], "demo");
    assert_eq!(refreshes[0]["view"], "mv");
    assert_eq!(refreshes[0]["refresh_seconds"], 1);
    assert_eq!(refreshes[0]["status"], "scheduled");

    assert_eq!(reply.body["actions"], json!(["drop"]));
    assert!(reply.body["create_note"]
        .as_str()
        .unwrap()
        .contains("SQL editor"));
}

#[tokio::test]
async fn dictionaries_panel_reports_the_live_definition_and_load_status() {
    let (harness, _principal) = fixture().await;

    let reply = harness.get("/v1/ch/dictionaries?database=demo").await;
    assert!(reply.ok(), "{:?}", reply.body);
    let rows = reply.body["dictionaries"].as_array().unwrap();
    assert_eq!(names(&reply.body["dictionaries"]), vec!["d"]);
    let dictionary = &rows[0];
    assert_eq!(dictionary["database"], "demo");
    assert_eq!(dictionary["status"], "loaded");
    assert_eq!(dictionary["key_names"], "id");
    assert_eq!(dictionary["attribute_names"], "name, parent");
    assert_eq!(dictionary["source"], "demo.dsrc");
    assert_eq!(dictionary["layout"], "Flat");
    assert_eq!(dictionary["lifetime_min"], 1);
    assert_eq!(dictionary["lifetime_max"], 2);
    assert_eq!(
        dictionary["element_count"], 3,
        "the load counted the real source rows: {dictionary}"
    );
    assert_eq!(reply.body["actions"], json!(["reload", "drop"]));
}

#[tokio::test]
async fn view_and_dictionary_actions_run_the_documented_statements() {
    let (harness, _principal) = fixture().await;

    let dropped = harness
        .post(
            "/v1/ch/objects/action?database=demo",
            json!({
                "database": "demo",
                "name": "v",
                "kind": "view",
                "action": "drop",
            }),
        )
        .await;
    assert!(dropped.ok(), "{:?}", dropped.body);
    assert!(dropped.body["sql"]
        .as_str()
        .unwrap()
        .contains("DROP VIEW `demo`.`v`"));
    let after = harness.get("/v1/ch/views?database=demo").await;
    assert_eq!(names(&after.body["views"]), vec!["mv"]);
    assert!(
        after.body["refreshes"]
            .as_array()
            .unwrap()
            .iter()
            .all(|row| row["view"] != "v"),
        "the dropped view has no refresh row"
    );

    let reloaded = harness
        .post(
            "/v1/ch/objects/action?database=demo",
            json!({
                "database": "demo",
                "name": "d",
                "kind": "dictionary",
                "action": "reload",
            }),
        )
        .await;
    assert!(reloaded.ok(), "{:?}", reloaded.body);
    assert!(reloaded.body["sql"]
        .as_str()
        .unwrap()
        .contains("SYSTEM RELOAD DICTIONARY `demo`.`d`"));
    let after = harness.get("/v1/ch/dictionaries?database=demo").await;
    assert_eq!(names(&after.body["dictionaries"]), vec!["d"]);
    assert_eq!(after.body["dictionaries"][0]["element_count"], 3);

    let dropped = harness
        .post(
            "/v1/ch/objects/action?database=demo",
            json!({
                "database": "demo",
                "name": "d",
                "kind": "dictionary",
                "action": "drop",
            }),
        )
        .await;
    assert!(dropped.ok(), "{:?}", dropped.body);
    let after = harness.get("/v1/ch/dictionaries?database=demo").await;
    assert!(after.body["dictionaries"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn object_actions_refuse_unknown_kinds_actions_and_objects_by_name() {
    let (harness, _principal) = fixture().await;

    let view_reload = harness
        .post(
            "/v1/ch/objects/action?database=demo",
            json!({
                "database": "demo",
                "name": "v",
                "kind": "view",
                "action": "reload",
            }),
        )
        .await;
    assert_eq!(view_reload.status, StatusCode::BAD_REQUEST, "{:?}", view_reload.body);
    assert_eq!(view_reload.code(), Some("invalid"));
    assert!(
        view_reload.message().contains("drop"),
        "the refusal names the supported action: {}",
        view_reload.body
    );

    let dictionary_action = harness
        .post(
            "/v1/ch/objects/action?database=demo",
            json!({
                "database": "demo",
                "name": "d",
                "kind": "dictionary",
                "action": "truncate",
            }),
        )
        .await;
    assert_eq!(
        dictionary_action.status,
        StatusCode::BAD_REQUEST,
        "{:?}",
        dictionary_action.body
    );
    assert!(
        dictionary_action.message().contains("reload")
            && dictionary_action.message().contains("drop"),
        "the refusal names reload/drop: {}",
        dictionary_action.body
    );

    let kind = harness
        .post(
            "/v1/ch/objects/action?database=demo",
            json!({
                "database": "demo",
                "name": "sales",
                "kind": "table",
                "action": "drop",
            }),
        )
        .await;
    assert_eq!(kind.status, StatusCode::BAD_REQUEST, "{:?}", kind.body);
    assert!(
        kind.message().contains("view") && kind.message().contains("dictionary"),
        "the refusal names the supported kinds: {}",
        kind.body
    );

    // A real statement against a missing view is the engine's `60`, named.
    let absent = harness
        .post(
            "/v1/ch/objects/action?database=demo",
            json!({
                "database": "demo",
                "name": "ghost",
                "kind": "view",
                "action": "drop",
            }),
        )
        .await;
    assert_eq!(absent.status, StatusCode::NOT_FOUND, "{:?}", absent.body);
    assert_eq!(absent.body["code"], 60, "{:?}", absent.body);
    assert_eq!(absent.body["name"], "UNKNOWN_TABLE");
    assert!(
        absent.message().contains("ghost"),
        "the engine names the object: {}",
        absent.body
    );

    // Nothing was dropped by the refusals.
    let views = harness.get("/v1/ch/views?database=demo").await;
    assert_eq!(names(&views.body["views"]), vec!["mv", "v"]);
    let dictionaries = harness.get("/v1/ch/dictionaries?database=demo").await;
    assert_eq!(names(&dictionaries.body["dictionaries"]), vec!["d"]);
}
