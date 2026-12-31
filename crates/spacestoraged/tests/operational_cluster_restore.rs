//! SC-006: acknowledged durable writes restore onto a fresh data directory (`030` T110).

#![cfg(unix)]

#[path = "support/mod.rs"]
mod support;

use std::sync::Mutex;

use support::cluster::{Cluster, NodePlan, roster_members};
use support::postgresql::PgClient;
use support::redis;
use support::s3;

static SERIAL: Mutex<()> = Mutex::new(());

/// Writes at `TWO` through Redis, PostgreSQL, and S3, snapshots durable media,
/// then boots a **new** process on an empty `tempfile::tempdir()` and asserts
/// every acknowledged value is readable with exact bytes.
#[test]
fn restore_acknowledged_values_onto_fresh_data_directory() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let source_root = tempfile::tempdir().expect("source cluster root");
    let mut cluster = boot_three_surfaces(&source_root);

    let redis_key = "restore-redis";
    let redis_val = "redis-bytes";
    redis::set_with_consistency(cluster.redis_addr(0), redis_key, redis_val, "two")
        .unwrap_or_else(|e| cluster.panic_with_logs(&format!("redis TWO: {e}")));

    let mut pg = PgClient::connect(cluster.postgresql_addr(0))
        .unwrap_or_else(|e| cluster.panic_with_logs(&e));
    let created = pg
        .query("CREATE TABLE IF NOT EXISTS demo.t (id text PRIMARY KEY, v text)")
        .unwrap_or_else(|e| cluster.panic_with_logs(&e));
    assert!(
        created.error.is_none(),
        "postgres CREATE TABLE error: {}",
        created.error_text()
    );
    let inserted = pg
        .query("INSERT INTO demo.t (id, v) VALUES ('1', 'pg-row')")
        .unwrap_or_else(|e| cluster.panic_with_logs(&e));
    assert!(
        inserted.error.is_none(),
        "postgres INSERT error: {}",
        inserted.error_text()
    );
    assert_eq!(inserted.tag, "INSERT 0 1", "postgres INSERT must ack");

    let s3_key = "restore-object";
    let s3_body = b"s3-payload";
    let put = s3::put_object(cluster.s3_addr(0), "obj", s3_key, s3_body, "TWO")
        .unwrap_or_else(|e| cluster.panic_with_logs(&e));
    assert_eq!(put.status, 200, "S3 PUT must acknowledge");

    cluster.create_committed_container_with_mode("demo", "scratch", "kv", Some("memory"), &[0, 1, 2]);

    let snapshot = cluster.data_dir(0).to_path_buf();
    let restore_root = tempfile::tempdir().expect("fresh restore target");
    let mut restored = Cluster::create(restore_root.path());
    // Match the snapshot source node's identity so membership + raft state align.
    let solo = restored.spawn_with_prefilled_data(
        &NodePlan {
            name: "restore-a".into(),
            az: "a".into(),
            bootstrap: true,
            seed: None,
            join_token: None,
            production_profile: false,
            transport: support::cluster::TransportLabOptions::default(),
        limit_lab: support::cluster::ProtocolLimitLabOptions::default(),
        },
        &snapshot,
    );
    restored.wait_ready(solo);

    assert_eq!(
        redis::get_with_consistency(restored.redis_addr(solo), redis_key, "quorum")
            .unwrap_or_else(|e| restored.panic_with_logs(&e)),
        Some(redis_val.into()),
        "restored redis must match acknowledged bytes"
    );

    let mut pg = PgClient::connect(restored.postgresql_addr(solo))
        .unwrap_or_else(|e| restored.panic_with_logs(&e));
    let row = pg
        .query("SELECT v FROM demo.t WHERE id = '1'")
        .unwrap_or_else(|e| restored.panic_with_logs(&e));
    assert!(
        row.rows.iter().any(|cols| cols.iter().any(|c| c.as_deref() == Some("pg-row"))),
        "restored postgres row missing: {row:?}"
    );

    let got = s3::get_object(restored.s3_addr(solo), "obj", s3_key, "QUORUM")
        .unwrap_or_else(|e| restored.panic_with_logs(&e));
    assert_eq!(got.status, 200);
    assert_eq!(got.body(), s3_body);
}

/// Qualified `schema.table` SQL must commit under the table container identity,
/// not the first identifier segment, so boot restore projects rows onto `demo/t`.
#[test]
fn postgresql_qualified_table_row_survives_two_restarts() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let root = tempfile::tempdir().expect("temp root");
    let mut cluster = boot_three_surfaces(&root);
    let node = 0usize;

    let mut pg = PgClient::connect(cluster.postgresql_addr(node))
        .unwrap_or_else(|e| cluster.panic_with_logs(&e));
    pg.query("CREATE TABLE IF NOT EXISTS demo.t (id text PRIMARY KEY, v text)")
        .unwrap_or_else(|e| cluster.panic_with_logs(&e));
    pg.query("INSERT INTO demo.t (id, v) VALUES ('1', 'pg-row')")
        .unwrap_or_else(|e| cluster.panic_with_logs(&e));

    let table_id = spacestorage_types::container_id_for("demo", "t");
    let versions = std::fs::read_to_string(
        cluster
            .data_dir(node)
            .join("replication")
            .join("versions.jsonl"),
    )
    .expect("version log after INSERT");
    assert!(
        versions.contains(&table_id.to_string()),
        "INSERT must commit under demo/t id, not a mis-parsed name: {versions}"
    );
    let stray_id = spacestorage_types::container_id_for("demo", "demo");
    assert_ne!(
        table_id, stray_id,
        "test must detect the historical mis-parse container name"
    );

    let assert_row = |cluster: &Cluster, index: usize, label: &str| {
        let mut pg = PgClient::connect(cluster.postgresql_addr(index))
            .unwrap_or_else(|e| cluster.panic_with_logs(&e));
        let all = pg
            .query("SELECT id, v FROM demo.t")
            .unwrap_or_else(|e| cluster.panic_with_logs(&e));
        let row = pg
            .query("SELECT v FROM demo.t WHERE id = '1'")
            .unwrap_or_else(|e| cluster.panic_with_logs(&e));
        if !row
            .rows
            .iter()
            .any(|cols| cols.iter().any(|c| c.as_deref() == Some("pg-row")))
        {
            cluster.panic_with_logs(&format!(
                "{label}: qualified demo.t row missing (all={all:?}, filter={row:?})"
            ));
        }
    };

    assert_row(&cluster, node, "before first restart");
    cluster.restart(node);
    cluster.wait_ready(node);
    assert_row(&cluster, node, "after first restart");

    cluster.restart(node);
    cluster.wait_ready(node);
    assert_row(&cluster, node, "after second restart");
}

fn boot_three_surfaces(root: &tempfile::TempDir) -> Cluster {
    let mut cluster = Cluster::create(root.path());
    let plans = [
        NodePlan {
            name: "restore-a".into(),
            az: "a".into(),
            bootstrap: true,
            seed: None,
            join_token: None,
            production_profile: false,
            transport: support::cluster::TransportLabOptions::default(),
        limit_lab: support::cluster::ProtocolLimitLabOptions::default(),
        },
        NodePlan {
            name: "restore-b".into(),
            az: "b".into(),
            bootstrap: false,
            seed: Some("restore-a".into()),
            join_token: None,
            production_profile: false,
            transport: support::cluster::TransportLabOptions::default(),
        limit_lab: support::cluster::ProtocolLimitLabOptions::default(),
        },
        NodePlan {
            name: "restore-c".into(),
            az: "c".into(),
            bootstrap: false,
            seed: Some("restore-a".into()),
            join_token: None,
            production_profile: false,
            transport: support::cluster::TransportLabOptions::default(),
        limit_lab: support::cluster::ProtocolLimitLabOptions::default(),
        },
    ];
    let a = cluster.spawn(&plans[0]);
    cluster.wait_ready(a);
    let admin = cluster.admin(a);
    for plan in &plans[1..] {
        let join = NodePlan {
            join_token: Some(admin.mint_join_token(&plan.name)),
            production_profile: false,
            transport: support::cluster::TransportLabOptions::default(),
            limit_lab: support::cluster::ProtocolLimitLabOptions::default(),
            ..plan.clone()
        };
        let index = cluster.spawn(&join);
        cluster.wait_ready(index);
        let members = roster_members(&admin.membership());
        let node_id = members
            .iter()
            .find(|(name, _, _)| name == &plan.name)
            .map(|(_, id, _)| id.clone())
            .expect("joined member");
        admin.admit_member(
            &node_id,
            &plan.name,
            &cluster.internode_address(index).to_string(),
            &cluster.replication_address(index).to_string(),
            "lab",
        );
    }
    cluster.create_committed_container("demo", "redis", "kv", &[0, 1, 2]);
    cluster.create_committed_container("demo", "t", "table", &[0, 1, 2]);
    cluster.create_committed_container("demo", "obj", "bucket", &[0, 1, 2]);
    cluster
}