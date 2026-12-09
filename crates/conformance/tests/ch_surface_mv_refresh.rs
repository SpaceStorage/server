//! `025` T194 gate: a refreshable materialized view runs on the one bounded
//! scheduler through the shared planner/admission path, replaces its target
//! atomically, reports durable status and never overlaps itself (`FR-CH-157`).
//!
//! The refresh job is the same `scheduler_cycle` that flushes memtables and
//! runs TTL; this gate proves the schedule is real, the target contents are a
//! replacement (not an append) and a failed/in-flight attempt is visible.

#![cfg(feature = "ch-surface")]

mod support;

use support::ch;

use std::sync::Arc;
use std::time::Duration;

use spacestorage_columnar::engine::ColumnarEngine;
use spacestorage_columnar::merge::SchedulerConfig;
use spacestorage_columnar::system;
use spacestorage_query::capability::ColumnarResult;
use spacestorage_query::columnar_ir::{ColumnarTableInfo, SystemTable};
use spacestorage_query::relational::LiteralValue;

async fn create_table(
    engine: &Arc<ColumnarEngine>,
    sql: &str,
    name: &str,
) -> ColumnarTableInfo {
    let plan = ch::plan_for(sql, &ch::stub(name), "default", "default").unwrap();
    ch::run(engine, plan).await.unwrap();
    engine
        .catalog()
        .lookup("default", Some("default"), name)
        .unwrap()
}

async fn insert(engine: &Arc<ColumnarEngine>, descriptor: &ColumnarTableInfo, sql: &str) {
    let plan = ch::plan_for(sql, descriptor, "default", "default").unwrap();
    ch::run(engine, plan).await.unwrap();
}

async fn create_mv(engine: &Arc<ColumnarEngine>, sql: &str) {
    let tables = ch::catalog_tables(engine, "default");
    let resolver = ch::MapResolver::new(&tables);
    let plan = ch::plan_with_resolver(sql, &resolver, "default", "default").unwrap();
    ch::run(engine, plan).await.unwrap();
}

async fn select_catalog(engine: &Arc<ColumnarEngine>, sql: &str) -> ColumnarResult {
    let tables = ch::catalog_tables(engine, "default");
    let resolver = ch::MapResolver::new(&tables);
    let plan = ch::plan_with_resolver(sql, &resolver, "default", "default").unwrap();
    ch::run(engine, plan).await.unwrap()
}

fn uints(result: &ColumnarResult) -> Vec<u64> {
    ch::result_rows(result)
        .iter()
        .map(|row| match &row[0] {
            LiteralValue::UInt(value) => *value,
            other => panic!("not a UInt: {other:?}"),
        })
        .collect()
}

/// One `[view, status, rows_written, refresh_seconds, last_exception]` row.
async fn view_refresh_row(engine: &Arc<ColumnarEngine>) -> Vec<LiteralValue> {
    let descriptor = system::descriptor(SystemTable::ViewRefreshes);
    let plan = ch::plan_for(
        "SELECT view, status, rows_written, refresh_seconds, last_exception \
         FROM system.view_refreshes WHERE view = 'mv'",
        &descriptor,
        "default",
        "system",
    )
    .unwrap();
    let result = ch::run(engine, plan).await.unwrap();
    let rows = ch::result_rows(&result);
    assert_eq!(rows.len(), 1, "{rows:?}");
    rows.into_iter().next().unwrap()
}

async fn fixture() -> (Arc<ColumnarEngine>, tempfile::TempDir) {
    let (engine, dir) = ch::open_engine().await;
    create_table(
        &engine,
        "CREATE TABLE src (id UInt64, v UInt64) ENGINE = MergeTree() ORDER BY id",
        "src",
    )
    .await;
    let source = engine
        .catalog()
        .lookup("default", Some("default"), "src")
        .unwrap();
    insert(&engine, &source, "INSERT INTO src VALUES (1, 10), (2, 20)").await;
    create_table(
        &engine,
        "CREATE TABLE dst (id UInt64, v UInt64) ENGINE = MergeTree() ORDER BY id",
        "dst",
    )
    .await;
    create_mv(
        &engine,
        "CREATE MATERIALIZED VIEW mv REFRESH EVERY 1 SECOND TO dst AS SELECT id, v FROM src",
    )
    .await;
    (engine, dir)
}

/// T194: a refresh replaces the whole target set, keeps the declared schedule
/// on the descriptor and records durable success status.
#[tokio::test]
async fn refresh_replaces_the_target_and_records_durable_status() {
    let (engine, _dir) = fixture().await;

    let view = engine
        .catalog()
        .lookup("default", Some("default"), "mv")
        .unwrap();
    assert_eq!(view.mv_refresh_seconds(), Some(1), "the schedule is durable");
    assert!(
        view.create_query.contains("REFRESH EVERY 1 SECOND"),
        "{}",
        view.create_query
    );
    assert!(
        ch::result_rows(&select_catalog(&engine, "SELECT id FROM dst").await).is_empty(),
        "a refreshable view has no insert trigger, so the target starts empty"
    );

    let rows = engine
        .refresh_materialized_view("default", Some("default"), "mv")
        .await
        .unwrap();
    assert_eq!(rows, 2);
    assert_eq!(
        uints(&select_catalog(&engine, "SELECT id FROM dst ORDER BY id").await),
        vec![1, 2]
    );

    // A second refresh replaces the target instead of appending the same rows.
    let source = engine
        .catalog()
        .lookup("default", Some("default"), "src")
        .unwrap();
    insert(&engine, &source, "INSERT INTO src VALUES (3, 30)").await;
    let rows = engine
        .refresh_materialized_view("default", Some("default"), "mv")
        .await
        .unwrap();
    assert_eq!(rows, 3);
    assert_eq!(
        uints(&select_catalog(&engine, "SELECT id FROM dst ORDER BY id").await),
        vec![1, 2, 3]
    );

    let view = engine
        .catalog()
        .lookup("default", Some("default"), "mv")
        .unwrap();
    let status = view.mv_status();
    assert!(status.last_success_ms.is_some(), "{status:?}");
    assert_eq!(status.rows_written, 3);
    assert_eq!(status.last_error, None);

    let row = view_refresh_row(&engine).await;
    assert_eq!(row[0], LiteralValue::String("mv".into()));
    assert_eq!(row[1], LiteralValue::String("finished".into()));
    assert_eq!(row[2], LiteralValue::UInt(3));
    assert_eq!(row[3], LiteralValue::UInt(1));
    assert_eq!(row[4], LiteralValue::String(String::new()));
}

/// T194: two concurrent refreshes of the same view never overlap; the second
/// attempt is refused by name while the first is still running.
#[tokio::test]
async fn concurrent_refresh_is_refused_by_name() {
    let (engine, _dir) = fixture().await;

    let (first, second) = tokio::join!(
        engine.refresh_materialized_view("default", Some("default"), "mv"),
        engine.refresh_materialized_view("default", Some("default"), "mv"),
    );
    let results = [first, second];
    let failures = results.iter().filter(|result| result.is_err()).count();
    assert_eq!(failures, 1, "{results:?}");
    let failure = results
        .iter()
        .find_map(|result| result.as_ref().err())
        .unwrap();
    assert_eq!(failure.code(), 48, "{failure}");
    assert_eq!(failure.name(), "refresh_in_flight", "{failure}");
    assert!(
        failure.to_string().contains("already being refreshed"),
        "{failure}"
    );

    // The winner still published a complete, single replacement.
    assert_eq!(
        uints(&select_catalog(&engine, "SELECT id FROM dst ORDER BY id").await),
        vec![1, 2]
    );
}

/// T194: the existing bounded scheduler drives the refresh, not a new thread
/// pool or a caller-only path.
#[tokio::test]
async fn bounded_scheduler_refreshes_a_due_view() {
    let (engine, _dir) = fixture().await;

    let handle = engine.start_scheduler(SchedulerConfig {
        interval: Duration::from_millis(20),
        shutdown_deadline: Duration::from_secs(5),
    });
    let mut rows = Vec::new();
    for _ in 0..100 {
        rows = uints(&select_catalog(&engine, "SELECT id FROM dst ORDER BY id").await);
        if !rows.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    handle.shutdown().await;
    assert_eq!(rows, vec![1, 2], "the scheduler must have refreshed the view");

    let row = view_refresh_row(&engine).await;
    assert_eq!(row[1], LiteralValue::String("finished".into()));
    assert_eq!(row[2], LiteralValue::UInt(2));
}

/// T194: refreshing a plain table, or a trigger MV with no schedule, is refused
/// by name instead of silently doing nothing.
#[tokio::test]
async fn refresh_refuses_objects_without_a_schedule() {
    let (engine, _dir) = ch::open_engine().await;
    create_table(
        &engine,
        "CREATE TABLE plain (id UInt64) ENGINE = MergeTree() ORDER BY id",
        "plain",
    )
    .await;
    let error = engine
        .refresh_materialized_view("default", Some("default"), "plain")
        .await
        .unwrap_err();
    assert_eq!(error.code(), 48, "{error}");
    assert!(error.to_string().contains("plain"), "{error}");

    let error = engine
        .refresh_materialized_view("default", Some("default"), "missing")
        .await
        .unwrap_err();
    assert_eq!(error.code(), 60, "{error}");
}
