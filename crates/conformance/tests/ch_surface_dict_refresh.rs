//! `025` T197 gate: dictionary refresh is durable and atomic, the last
//! success/error is visible in `system.dictionaries`, a failed load never clears
//! the last success, and a stale snapshot is never reported as fresh
//! (`FR-CH-163/218`).
//!
//! Every refresh path under test is the real one: `SYSTEM RELOAD DICTIONARY`
//! runs the same durable refresh the bounded scheduler uses, the contents land
//! in parts, and a restart rebuilds them from the durable definition/status.

#![cfg(feature = "ch-surface")]

mod support;

use support::ch;

use std::sync::Arc;

use spacestorage_columnar::engine::{ColumnarEngine, ColumnarEngineConfig};
use spacestorage_columnar::system;
use spacestorage_query::capability::ColumnarResult;
use spacestorage_query::columnar_ir::{ColumnarTableInfo, SystemTable};
use spacestorage_query::dictionary::DictionaryStatus;
use spacestorage_query::relational::LiteralValue;

async fn create_table(engine: &Arc<ColumnarEngine>, sql: &str, name: &str) -> ColumnarTableInfo {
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

fn plan_with(
    engine: &Arc<ColumnarEngine>,
    sql: &str,
) -> Result<spacestorage_query::relational::RelationalPlan, spacestorage_chsql::ClickHouseError> {
    let tables = ch::catalog_tables(engine, "default");
    let resolver = ch::MapResolver::new(&tables);
    ch::plan_with_resolver(sql, &resolver, "default", "default")
}

async fn create_dictionary(engine: &Arc<ColumnarEngine>) {
    let plan = plan_with(
        engine,
        "CREATE DICTIONARY d (\
            id UInt64, name String DEFAULT 'unknown', parent UInt64 HIERARCHICAL\
         ) PRIMARY KEY id \
         SOURCE(CLICKHOUSE(TABLE 'default.dsrc')) LAYOUT(FLAT()) LIFETIME(1)",
    )
    .unwrap();
    ch::run(engine, plan).await.unwrap();
}

async fn reload(engine: &Arc<ColumnarEngine>) {
    let plan = plan_with(engine, "SYSTEM RELOAD DICTIONARY default.d").unwrap();
    ch::run(engine, plan).await.unwrap();
}

async fn select(engine: &Arc<ColumnarEngine>, sql: &str) -> ColumnarResult {
    let plan = plan_with(engine, sql).unwrap();
    ch::run(engine, plan).await.unwrap()
}

fn one(result: &ColumnarResult) -> LiteralValue {
    let rows = ch::result_rows(result);
    assert_eq!(rows.len(), 1, "{rows:?}");
    rows[0][0].clone()
}

fn dictionary_status(engine: &Arc<ColumnarEngine>) -> DictionaryStatus {
    engine
        .catalog()
        .lookup("default", Some("default"), "d")
        .unwrap()
        .dictionary_status()
}

/// One `[status, element_count, last_success_time, last_attempt_time,
/// last_exception]` row from `system.dictionaries`.
async fn dictionary_row(engine: &Arc<ColumnarEngine>) -> Vec<LiteralValue> {
    let descriptor = system::descriptor(SystemTable::Dictionaries);
    let plan = ch::plan_for(
        "SELECT status, element_count, last_success_time, last_attempt_time, last_exception \
         FROM system.dictionaries WHERE name = 'd'",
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

fn text(row: &[LiteralValue], position: usize) -> &str {
    match row.get(position) {
        Some(LiteralValue::String(value)) => value,
        other => panic!("cell {position} is not a String: {other:?}"),
    }
}

async fn fixture() -> (Arc<ColumnarEngine>, tempfile::TempDir) {
    let (engine, dir) = ch::open_engine().await;
    create_table(
        &engine,
        "CREATE TABLE dsrc (id UInt64, name String, parent UInt64) \
         ENGINE = MergeTree() ORDER BY id",
        "dsrc",
    )
    .await;
    let source = engine
        .catalog()
        .lookup("default", Some("default"), "dsrc")
        .unwrap();
    insert(
        &engine,
        &source,
        "INSERT INTO dsrc VALUES (1, 'one', 0), (2, 'two', 1), (3, 'three', 2)",
    )
    .await;
    create_dictionary(&engine).await;
    (engine, dir)
}

/// T197: `SYSTEM RELOAD DICTIONARY` reloads real source data through the durable
/// refresh path and publishes the new load in `system.dictionaries`.
#[tokio::test]
async fn system_reload_refreshes_data_and_status() {
    let (engine, _dir) = fixture().await;

    let before = dictionary_status(&engine);
    assert_eq!(before.elements, 3);
    assert_eq!(before.status_name(), "loaded");
    let first_success = before.last_success_ms.unwrap();
    assert_eq!(
        one(&select(
            &engine,
            "SELECT dictGet('d', 'name', 4) FROM dsrc WHERE id = 1"
        )
        .await),
        LiteralValue::String("unknown".into()),
        "a key that is not in the source serves the declared default"
    );

    let source = engine
        .catalog()
        .lookup("default", Some("default"), "dsrc")
        .unwrap();
    insert(&engine, &source, "INSERT INTO dsrc VALUES (4, 'four', 3)").await;
    reload(&engine).await;

    let after = dictionary_status(&engine);
    assert_eq!(after.elements, 4);
    assert_eq!(after.last_error, None);
    assert_eq!(after.status_name(), "loaded");
    assert!(after.last_success_ms.unwrap() >= first_success);
    assert!(after.last_attempt_ms.unwrap() >= first_success);

    assert_eq!(
        one(&select(
            &engine,
            "SELECT dictGet('d', 'name', 4) FROM dsrc WHERE id = 1"
        )
        .await),
        LiteralValue::String("four".into())
    );

    let row = dictionary_row(&engine).await;
    assert_eq!(text(&row, 0), "loaded");
    assert_eq!(row[1], LiteralValue::UInt(4));
    assert_eq!(
        row[2],
        LiteralValue::DateTime(after.last_success_ms.unwrap() / 1000),
        "system.dictionaries reports the durable last success"
    );
    assert_eq!(text(&row, 4), "");
}

/// T197: a refresh replaces the dictionary's complete part set instead of
/// accumulating rows, so repeating it cannot multiply served data.
#[tokio::test]
async fn engine_refresh_replaces_dictionary_contents() {
    let (engine, _dir) = fixture().await;

    assert_eq!(
        engine
            .refresh_dictionary("default", Some("default"), "d")
            .await
            .unwrap(),
        3
    );
    let source = engine
        .catalog()
        .lookup("default", Some("default"), "dsrc")
        .unwrap();
    insert(&engine, &source, "INSERT INTO dsrc VALUES (4, 'four', 3)").await;
    assert_eq!(
        engine
            .refresh_dictionary("default", Some("default"), "d")
            .await
            .unwrap(),
        4
    );
    // A third refresh over unchanged source data must still serve four rows,
    // never eight: the earlier part set was replaced, not appended to.
    assert_eq!(
        engine
            .refresh_dictionary("default", Some("default"), "d")
            .await
            .unwrap(),
        4
    );

    let descriptor = system::descriptor(SystemTable::Parts);
    let plan = ch::plan_for(
        "SELECT rows FROM system.parts WHERE table = 'd'",
        &descriptor,
        "default",
        "system",
    )
    .unwrap();
    let parts = ch::result_rows(&ch::run(&engine, plan).await.unwrap());
    assert_eq!(parts.len(), 1, "one replacement part: {parts:?}");
    assert_eq!(parts[0][0], LiteralValue::UInt(4));

    assert_eq!(
        one(&select(
            &engine,
            "SELECT dictGet('d', 'name', 4) FROM dsrc WHERE id = 1"
        )
        .await),
        LiteralValue::String("four".into())
    );
}

/// T197: a failed refresh keeps the last success, records the error and never
/// reports the stale snapshot as fresh; a later successful reload clears it.
#[tokio::test]
async fn failed_refresh_keeps_last_success_and_never_reports_fresh() {
    let (engine, _dir) = fixture().await;
    let before = dictionary_status(&engine);
    let last_success = before.last_success_ms.unwrap();
    assert_eq!(before.elements, 3);

    // The source disappears: the declared dependency can no longer be read.
    engine
        .catalog()
        .drop_table("default", Some("default"), "dsrc");

    let error = engine
        .refresh_dictionary("default", Some("default"), "d")
        .await
        .unwrap_err();
    assert_eq!(error.code(), 60, "{error}");
    assert!(error.to_string().contains("dsrc"), "{error}");

    let failed = dictionary_status(&engine);
    assert_eq!(
        failed.last_success_ms,
        Some(last_success),
        "a failure must not clear the last success"
    );
    assert_eq!(failed.elements, 3, "the last successful load is preserved");
    assert_eq!(failed.status_name(), "failed");
    let message = failed.last_error.as_deref().unwrap();
    assert!(message.contains("dsrc"), "{message}");
    assert!(
        failed.last_attempt_ms.unwrap() >= last_success,
        "{failed:?}"
    );

    let row = dictionary_row(&engine).await;
    assert_eq!(text(&row, 0), "failed", "never `loaded` for stale data");
    assert_eq!(row[1], LiteralValue::UInt(3));
    assert_eq!(
        row[2],
        LiteralValue::DateTime(last_success / 1000),
        "last_success_time survives the failure"
    );
    assert!(text(&row, 4).contains("dsrc"), "{row:?}");

    // Restoring the source and reloading clears the error and loads the fresh
    // contents; the status returns to `loaded`.
    create_table(
        &engine,
        "CREATE TABLE dsrc (id UInt64, name String, parent UInt64) \
         ENGINE = MergeTree() ORDER BY id",
        "dsrc",
    )
    .await;
    let source = engine
        .catalog()
        .lookup("default", Some("default"), "dsrc")
        .unwrap();
    insert(
        &engine,
        &source,
        "INSERT INTO dsrc VALUES (1, 'one', 0), (2, 'two', 1), (3, 'three', 2), (4, 'four', 3)",
    )
    .await;
    reload(&engine).await;

    let recovered = dictionary_status(&engine);
    assert_eq!(recovered.last_error, None);
    assert_eq!(recovered.elements, 4);
    assert_eq!(recovered.status_name(), "loaded");
    assert_eq!(
        one(&select(
            &engine,
            "SELECT dictGet('d', 'name', 4) FROM dsrc WHERE id = 1"
        )
        .await),
        LiteralValue::String("four".into())
    );
}

/// T197: after a restart the dictionary serves its durable parts and status, and
/// a refresh still works against the durable definition.
#[tokio::test]
async fn dictionary_survives_restart_from_durable_parts() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();

    {
        let engine = ColumnarEngine::open(root.clone(), ColumnarEngineConfig::default())
            .await
            .unwrap();
        create_table(
            &engine,
            "CREATE TABLE dsrc (id UInt64, name String, parent UInt64) \
             ENGINE = MergeTree() ORDER BY id",
            "dsrc",
        )
        .await;
        let source = engine
            .catalog()
            .lookup("default", Some("default"), "dsrc")
            .unwrap();
        insert(
            &engine,
            &source,
            "INSERT INTO dsrc VALUES (1, 'one', 0), (2, 'two', 1), (3, 'three', 2)",
        )
        .await;
        create_dictionary(&engine).await;
        insert(&engine, &source, "INSERT INTO dsrc VALUES (4, 'four', 3)").await;
        reload(&engine).await;
        assert_eq!(dictionary_status(&engine).elements, 4);
    }

    let reopened = ColumnarEngine::open(root, ColumnarEngineConfig::default())
        .await
        .unwrap();
    let status = dictionary_status(&reopened);
    assert_eq!(status.elements, 4);
    assert_eq!(status.last_error, None);
    assert_eq!(status.status_name(), "loaded");
    assert!(status.last_success_ms.is_some());
    assert_eq!(
        one(&select(
            &reopened,
            "SELECT dictGet('d', 'name', 4) FROM dsrc WHERE id = 1"
        )
        .await),
        LiteralValue::String("four".into()),
        "the snapshot is rebuilt from the durable parts"
    );
    assert_eq!(
        reopened
            .refresh_dictionary("default", Some("default"), "d")
            .await
            .unwrap(),
        4
    );
}

/// T197: a refresh/reload of a plain table or a missing object is refused by
/// name instead of silently doing nothing.
#[tokio::test]
async fn reload_refuses_objects_that_are_not_dictionaries() {
    let (engine, _dir) = ch::open_engine().await;
    create_table(
        &engine,
        "CREATE TABLE plain (id UInt64) ENGINE = MergeTree() ORDER BY id",
        "plain",
    )
    .await;

    let error = plan_with(&engine, "SYSTEM RELOAD DICTIONARY default.plain").unwrap_err();
    assert_eq!(error.code, 48, "{error}");
    assert!(error.message.contains("plain"), "{}", error.message);

    let error = engine
        .refresh_dictionary("default", Some("default"), "plain")
        .await
        .unwrap_err();
    assert_eq!(error.code(), 48, "{error}");
    assert!(error.to_string().contains("plain"), "{error}");

    let error = plan_with(&engine, "SYSTEM RELOAD DICTIONARY default.missing").unwrap_err();
    assert_eq!(error.code, 60, "{error}");
    assert!(error.message.contains("missing"), "{}", error.message);

    let error = engine
        .refresh_dictionary("default", Some("default"), "missing")
        .await
        .unwrap_err();
    assert_eq!(error.code(), 60, "{error}");
}

/// T197: the bounded scheduler reloads a dictionary whose declared lifetime has
/// elapsed; no separate refresh thread is started.
#[tokio::test]
async fn bounded_scheduler_refreshes_a_due_dictionary() {
    let (engine, _dir) = fixture().await;
    let source = engine
        .catalog()
        .lookup("default", Some("default"), "dsrc")
        .unwrap();
    insert(&engine, &source, "INSERT INTO dsrc VALUES (4, 'four', 3)").await;
    assert_eq!(dictionary_status(&engine).elements, 3);

    let handle = engine.start_scheduler(spacestorage_columnar::merge::SchedulerConfig {
        interval: std::time::Duration::from_millis(50),
        shutdown_deadline: std::time::Duration::from_secs(5),
    });
    let mut elements = 0;
    for _ in 0..100 {
        elements = dictionary_status(&engine).elements;
        if elements == 4 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    handle.shutdown().await;
    assert_eq!(
        elements, 4,
        "the scheduler must have reloaded the dictionary"
    );

    let row = dictionary_row(&engine).await;
    assert_eq!(text(&row, 0), "loaded");
    assert_eq!(row[1], LiteralValue::UInt(4));
}
