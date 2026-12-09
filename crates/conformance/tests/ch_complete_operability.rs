//! `025` T219 gate: degraded modes, health/readiness, authorized runbook hooks
//! and encryption-at-rest (`FR-CH-254/255/258/089`).
//!
//! The mode bits are not labels: every assertion below flips a mode through the
//! public API and observes the *refusal* the client receives, the `system.metrics`
//! / `system.events` row derived from the same bit, and the audit record. A hook
//! cannot run without an authorization token issued by `authorize_runbook`.

#![cfg(all(feature = "ch-surface", unix))]

mod support;

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;

use support::ch;

use spacestorage_columnar::engine::{ColumnarEngine, ColumnarEngineConfig};
use spacestorage_columnar::operability::DegradedMode;
use spacestorage_columnar::part::crypto::{AeadPartCipher, SharedPartCipher};
use spacestorage_columnar::system;
use spacestorage_query::columnar_ir::SystemTable;
use spacestorage_query::relational::{LiteralValue, RelationalPlan};
use spacestorage_query::{CancelToken, ExecError};

const DDL: &str = "CREATE TABLE t (id UInt64, v UInt64) ENGINE = MergeTree() ORDER BY id";
const ENC_DDL: &str =
    "CREATE TABLE e (id UInt64) ENGINE = MergeTree() ORDER BY id \
     SETTINGS SPACESTORAGE_ENCRYPTED = 1";

async fn open(root: &Path, config: ColumnarEngineConfig) -> Arc<ColumnarEngine> {
    ColumnarEngine::open(root.to_path_buf(), config).await.unwrap()
}

async fn create(engine: &Arc<ColumnarEngine>, sql: &str, name: &str) {
    let plan = ch::plan_for(sql, &ch::stub(name), "default", "default").unwrap();
    ch::run(engine, plan).await.unwrap();
}

async fn insert(engine: &Arc<ColumnarEngine>, table: &str, sql: &str) -> Result<(), ExecError> {
    let descriptor = engine
        .catalog()
        .lookup("default", Some("default"), table)
        .unwrap();
    let plan = ch::plan_for(sql, &descriptor, "default", "default").unwrap();
    ch::run(engine, plan).await.map(|_| ())
}

async fn select(
    engine: &Arc<ColumnarEngine>,
    table: &str,
    sql: &str,
) -> Result<Vec<Vec<LiteralValue>>, ExecError> {
    let descriptor = engine
        .catalog()
        .lookup("default", Some("default"), table)
        .unwrap();
    let plan = ch::plan_for(sql, &descriptor, "default", "default").unwrap();
    ch::run(engine, plan).await.map(|result| ch::result_rows(&result))
}

fn system_plan(sql: &str, table: SystemTable) -> RelationalPlan {
    ch::plan_for(sql, &system::descriptor(table), "default", "system").unwrap()
}

async fn system_rows(
    engine: &Arc<ColumnarEngine>,
    sql: &str,
    table: SystemTable,
) -> Vec<Vec<LiteralValue>> {
    let plan = system_plan(sql, table);
    let result = engine
        .execute_relational("default", plan, CancelToken::new())
        .await
        .unwrap();
    ch::result_rows(&result)
}

fn number(row: &[LiteralValue], column: usize) -> f64 {
    match &row[column] {
        LiteralValue::Float(value) => *value,
        LiteralValue::UInt(value) => *value as f64,
        other => panic!("expected a number, got {other:?}"),
    }
}

fn cipher(byte: u8) -> SharedPartCipher {
    Arc::new(AeadPartCipher::new([byte; 32], 1))
}

/// Read-only and disk-low are real refusals on the write path; reads keep
/// working and the derived health/metrics rows agree with the refusal.
#[tokio::test]
async fn degraded_modes_refuse_writes_and_are_visible_in_health_metrics_and_events() {
    let root = tempfile::tempdir().unwrap();
    let engine = open(root.path(), ColumnarEngineConfig::default()).await;
    create(&engine, DDL, "t").await;
    insert(&engine, "t", "INSERT INTO t VALUES (1, 10)").await.unwrap();

    // Healthy by default.
    let health = engine.health();
    assert!(health.ready && !health.degraded, "{health:?}");
    assert!(health.modes.is_empty());

    engine.set_degraded(DegradedMode::ReadOnly, true);
    let health = engine.health();
    assert!(!health.ready && health.degraded);
    assert_eq!(health.modes, vec![DegradedMode::ReadOnly]);

    let error = insert(&engine, "t", "INSERT INTO t VALUES (2, 20)")
        .await
        .unwrap_err();
    assert!(
        format!("{error}").contains("clickhouse_code=164"),
        "read_only refuses 164: {error}"
    );
    // Reads still serve the already-acknowledged row.
    assert_eq!(
        select(&engine, "t", "SELECT id FROM t").await.unwrap(),
        vec![vec![LiteralValue::UInt(1)]]
    );

    let metrics = system_rows(
        &engine,
        "SELECT metric, value FROM system.metrics WHERE metric = 'ReadonlyNode'",
        SystemTable::Metrics,
    )
    .await;
    assert_eq!(number(&metrics[0], 1), 1.0, "ReadonlyNode = 1");
    let ready = system_rows(
        &engine,
        "SELECT metric, value FROM system.metrics WHERE metric = 'Ready'",
        SystemTable::Metrics,
    )
    .await;
    assert_eq!(number(&ready[0], 1), 0.0, "Ready = 0 while read_only");
    let refused = system_rows(
        &engine,
        "SELECT event, value FROM system.events WHERE event = 'WriteRefused'",
        SystemTable::Events,
    )
    .await;
    assert!(number(&refused[0], 1) >= 1.0, "the refusal is counted");

    engine.set_degraded(DegradedMode::ReadOnly, false);
    insert(&engine, "t", "INSERT INTO t VALUES (2, 20)").await.unwrap();

    engine.set_degraded(DegradedMode::DiskLow, true);
    let error = insert(&engine, "t", "INSERT INTO t VALUES (3, 30)")
        .await
        .unwrap_err();
    assert!(
        format!("{error}").contains("clickhouse_code=243"),
        "disk_low refuses 243: {error}"
    );
    let health = engine.health();
    assert_eq!(health.modes, vec![DegradedMode::DiskLow]);
    engine.set_degraded(DegradedMode::DiskLow, false);
}

/// A hook is callable only through an issued authorization; a denial is audited.
/// Pauses stall the real schedulers instead of pretending to run.
#[tokio::test]
async fn runbook_hooks_require_authorization_and_pause_the_real_schedulers() {
    let root = tempfile::tempdir().unwrap();
    let engine = open(
        root.path(),
        ColumnarEngineConfig {
            operators: BTreeSet::from(["ops".to_string()]),
            ..Default::default()
        },
    )
    .await;
    create(&engine, DDL, "t").await;

    let error = engine.authorize_runbook("intruder").unwrap_err();
    assert!(
        format!("{error}").contains("clickhouse_code=497"),
        "non-operator refused 497: {error}"
    );
    assert!(engine
        .audit_events()
        .iter()
        .any(|event| event.principal == "intruder" && event.decision == "deny"));

    let authorization = engine.authorize_runbook("ops").unwrap();
    assert_eq!(authorization.principal(), "ops");

    // Merge pause: the scheduler observes it.
    insert(&engine, "t", "INSERT INTO t VALUES (1, 10)").await.unwrap();
    engine.flush("default", Some("default"), "t").await.unwrap();
    insert(&engine, "t", "INSERT INTO t VALUES (2, 20)").await.unwrap();
    engine.flush("default", Some("default"), "t").await.unwrap();
    engine.pause_merges(&authorization, true);
    assert!(engine.health().merges_paused);
    assert!(
        !engine.merge_once("default", "t").await.unwrap(),
        "a paused merge scheduler performs no merge"
    );
    let events = system_rows(
        &engine,
        "SELECT event, value FROM system.events WHERE event = 'MergesPaused'",
        SystemTable::Events,
    )
    .await;
    assert_eq!(number(&events[0], 1), 1.0);
    engine.pause_merges(&authorization, false);

    // Drain flushes the live memtable.
    insert(&engine, "t", "INSERT INTO t VALUES (3, 30)").await.unwrap();
    assert!(engine.drain(&authorization).await.unwrap() >= 1);
    let parts = system_rows(
        &engine,
        "SELECT part_name FROM system.parts",
        SystemTable::Parts,
    )
    .await;
    assert!(!parts.is_empty(), "drain published the live rows as parts");

    // Cancel-all with no live statement is a real zero, not an error.
    assert_eq!(engine.cancel_all(&authorization), 0);

    // Replication pause is a mode and does not clear read readiness.
    engine.pause_replication(&authorization, true);
    let health = engine.health();
    assert!(health
        .modes
        .contains(&DegradedMode::ReplicationPaused));
    assert!(health.ready, "a paused puller still serves reads/writes");
    engine.pause_replication(&authorization, false);

    // Every hook left an allow record.
    for action in ["drain", "pause_merges", "resume_merges", "pause_replication"] {
        assert!(
            engine
                .audit_events()
                .iter()
                .any(|event| event.principal == "ops" && event.object == action),
            "missing audit record for {action}"
        );
    }
}

/// Encrypted-table count is reported by the same health view the operator reads.
#[tokio::test]
async fn health_counts_encrypted_tables_and_a_no_cipher_node_refuses_the_definition() {
    let root = tempfile::tempdir().unwrap();
    let engine = open(
        root.path(),
        ColumnarEngineConfig {
            cipher: Some(cipher(3)),
            ..Default::default()
        },
    )
    .await;
    create(&engine, ENC_DDL, "e").await;
    assert_eq!(engine.health().encrypted_tables, 1);
    assert!(ColumnarEngine::is_encrypted_table(
        &engine.catalog().lookup("default", Some("default"), "e").unwrap()
    ));

    drop(engine);
    let bare = open(root.path(), ColumnarEngineConfig::default()).await;
    let fresh = ENC_DDL.replace("TABLE e ", "TABLE e2 ");
    let plan = ch::plan_for(&fresh, &ch::stub("e2"), "default", "default").unwrap();
    let error = ch::run(&bare, plan).await.unwrap_err();
    assert!(
        format!("{error}").contains("clickhouse_code=48"),
        "CREATE encrypted without a cipher refuses 48: {error}"
    );
    assert_eq!(bare.health().encrypted_tables, 1, "the existing table is still counted");
}
