//! `025` T208 gate: parts, partitions and skipping indexes are read from the
//! engine's own `system.parts` / `system.data_skipping_indices`, and partition
//! actions run as real `ALTER TABLE … PARTITION` statements through the gate.

#![cfg(feature = "ch-ui")]

mod support;

use axum::http::StatusCode;
use serde_json::json;
use support::ch_ui::{self, Harness};

fn partition_ids(reply: &support::ch_ui::ConsoleReply) -> Vec<String> {
    reply.body["partitions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|partition| partition["partition_id"].as_str().unwrap().to_string())
        .collect()
}

#[tokio::test]
async fn parts_lists_the_real_partitions_and_part_rows() {
    let principal = ch_ui::cluster_admin();
    let harness = Harness::demo_in(principal.clone(), "default").await;
    ch_ui::seed_table(&harness, &principal).await;

    let reply = harness.get("/v1/ch/parts?database=default&table=sales").await;
    assert!(reply.ok(), "{:?}", reply.body);
    assert_eq!(partition_ids(&reply), vec!["202601", "202602"]);
    let partitions = reply.body["partitions"].as_array().unwrap();
    assert_eq!(partitions[0]["rows"], 2, "January holds two rows");
    assert_eq!(partitions[1]["rows"], 1, "February holds one row");

    let parts = reply.body["parts"].as_array().unwrap();
    assert!(!parts.is_empty(), "system.parts rows are shown");
    assert!(parts.iter().all(|part| part["part_name"].is_string()));
    assert_eq!(reply.body["index_actions"], json!([]));
    assert!(reply.body["index_note"]
        .as_str()
        .unwrap()
        .contains("inspect-only"));
}

#[tokio::test]
async fn parts_detach_attach_and_drop_are_real_partition_statements() {
    let principal = ch_ui::cluster_admin();
    let harness = Harness::demo_in(principal.clone(), "default").await;
    ch_ui::seed_table(&harness, &principal).await;

    let detached = harness
        .post(
            "/v1/ch/parts/action",
            json!({
                "database": "default",
                "table": "sales",
                "action": "detach",
                "partition_id": "202601",
            }),
        )
        .await;
    assert!(detached.ok(), "{:?}", detached.body);
    assert_eq!(detached.body["action"], "detach");
    assert!(detached.body["sql"]
        .as_str()
        .unwrap()
        .contains("DETACH PARTITION ID '202601'"));
    let after_detach = harness.get("/v1/ch/parts?database=default&table=sales").await;
    assert_eq!(partition_ids(&after_detach), vec!["202602"]);

    let attached = harness
        .post(
            "/v1/ch/parts/action",
            json!({
                "database": "default",
                "table": "sales",
                "action": "attach",
                "partition_id": "202601",
            }),
        )
        .await;
    assert!(attached.ok(), "{:?}", attached.body);
    let after_attach = harness.get("/v1/ch/parts?database=default&table=sales").await;
    assert_eq!(partition_ids(&after_attach), vec!["202601", "202602"]);

    let dropped = harness
        .post(
            "/v1/ch/parts/action",
            json!({
                "database": "default",
                "table": "sales",
                "action": "drop",
                "partition_id": "202602",
            }),
        )
        .await;
    assert!(dropped.ok(), "{:?}", dropped.body);
    let after_drop = harness.get("/v1/ch/parts?database=default&table=sales").await;
    assert_eq!(partition_ids(&after_drop), vec!["202601"]);
}

#[tokio::test]
async fn parts_names_an_unknown_table_and_refuses_an_unknown_action() {
    let principal = ch_ui::cluster_admin();
    let harness = Harness::demo_in(principal.clone(), "default").await;
    ch_ui::seed_table(&harness, &principal).await;

    let absent = harness
        .get("/v1/ch/parts?database=demo&table=absent")
        .await;
    assert_eq!(absent.status, StatusCode::NOT_FOUND, "{:?}", absent.body);
    assert!(absent.message().contains("absent"));

    let refused = harness
        .post(
            "/v1/ch/parts/action",
            json!({
                "database": "default",
                "table": "sales",
                "action": "reindex",
                "partition_id": "202601",
            }),
        )
        .await;
    assert_eq!(refused.status, StatusCode::BAD_REQUEST, "{:?}", refused.body);
    assert!(
        refused.message().contains("detach") && refused.message().contains("attach"),
        "the refusal names the supported actions: {}",
        refused.body
    );
}

/// T208/T212 regression: a partition action on a table outside `default` uses
/// the table's own database when it flushes the memtable, and the detached /
/// attached state survives a process restart. Before the `flush` fix the action
/// answered `60 UNKNOWN_TABLE` because the flush looked in `default`.
#[tokio::test]
async fn partition_actions_work_outside_default_and_survive_a_restart() {
    let principal = ch_ui::cluster_admin();
    let mut harness = Harness::demo(principal.clone()).await;
    ch_ui::seed_table(&harness, &principal).await;

    let detached = harness
        .post(
            "/v1/ch/parts/action",
            json!({
                "database": "demo",
                "table": "sales",
                "action": "detach",
                "partition_id": "202601",
            }),
        )
        .await;
    assert!(detached.ok(), "detach outside default: {:?}", detached.body);
    let after_detach = harness.get("/v1/ch/parts?database=demo&table=sales").await;
    assert_eq!(partition_ids(&after_detach), vec!["202602"]);

    harness.restart().await;
    let after_restart = harness.get("/v1/ch/parts?database=demo&table=sales").await;
    assert_eq!(
        partition_ids(&after_restart),
        vec!["202602"],
        "the detached partition stays detached across the restart"
    );

    let attached = harness
        .post(
            "/v1/ch/parts/action",
            json!({
                "database": "demo",
                "table": "sales",
                "action": "attach",
                "partition_id": "202601",
            }),
        )
        .await;
    assert!(attached.ok(), "attach outside default: {:?}", attached.body);

    harness.restart().await;
    let after_attach = harness.get("/v1/ch/parts?database=demo&table=sales").await;
    assert_eq!(
        partition_ids(&after_attach),
        vec!["202601", "202602"],
        "the attached partition survives the restart"
    );
}
