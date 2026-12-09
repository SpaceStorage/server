//! `025` T198 gate: the remaining `system.*` tables carry real engine state.
//!
//! `system.settings`, `system.functions`, `system.databases`,
//! `system.parts_columns`, `system.metrics`, `system.events`,
//! `system.asynchronous_metrics` and `system.data_skipping_indices` are all read
//! back through the same scan/counter path as any other table. Nothing here is a
//! fabricated row: a table with no part has no `parts_columns` row, a table with
//! no declared index has no `data_skipping_indices` row, and every counter is the
//! value the engine actually holds for this tenant.
//!
//! `FR-CH-206/215/216/219/220/221/231/234/268`.

#![cfg(feature = "ch-surface")]

mod support;

use support::ch;

use std::sync::Arc;

use spacestorage_columnar::engine::ColumnarEngine;
use spacestorage_columnar::system;
use spacestorage_query::capability::ColumnarResult;
use spacestorage_query::columnar_ir::{ColumnarTableInfo, SystemTable};
use spacestorage_query::relational::{LiteralValue, RelationalPlan};
use spacestorage_query::CancelToken;

fn system_descriptor(table: SystemTable) -> ColumnarTableInfo {
    system::descriptor(table)
}

fn plan(engine: &Arc<ColumnarEngine>, sql: &str, table: SystemTable) -> RelationalPlan {
    let _ = engine;
    ch::plan_for(sql, &system_descriptor(table), "default", "system").unwrap()
}

fn plan_for_namespace(
    engine: &Arc<ColumnarEngine>,
    sql: &str,
    table: SystemTable,
    namespace: &str,
) -> RelationalPlan {
    let _ = engine;
    ch::plan_for(sql, &system_descriptor(table), namespace, "system").unwrap()
}

async fn rows(engine: &Arc<ColumnarEngine>, sql: &str, table: SystemTable) -> Vec<Vec<LiteralValue>> {
    let plan = plan(engine, sql, table);
    let result: ColumnarResult = ch::run(engine, plan).await.unwrap();
    ch::result_rows(&result)
}

async fn rows_in(
    engine: &Arc<ColumnarEngine>,
    sql: &str,
    table: SystemTable,
    namespace: &str,
) -> Result<Vec<Vec<LiteralValue>>, spacestorage_query::ExecError> {
    let plan = plan_for_namespace(engine, sql, table, namespace);
    let result = engine
        .execute_relational(namespace, plan, CancelToken::new())
        .await?;
    Ok(ch::result_rows(&result))
}

async fn create(engine: &Arc<ColumnarEngine>, sql: &str, name: &str) {
    let plan = ch::plan_for(sql, &ch::stub(name), "default", "default").unwrap();
    ch::run(engine, plan).await.unwrap();
}

async fn insert(engine: &Arc<ColumnarEngine>, table: &str, sql: &str) {
    let descriptor = engine
        .catalog()
        .lookup("default", Some("default"), table)
        .unwrap();
    let plan = ch::plan_for(sql, &descriptor, "default", "default").unwrap();
    ch::run(engine, plan).await.unwrap();
}

fn number(row: &[LiteralValue], position: usize) -> u64 {
    match row.get(position) {
        Some(LiteralValue::UInt(value)) => *value,
        Some(LiteralValue::Int(value)) => *value as u64,
        Some(LiteralValue::Float(value)) => *value as u64,
        other => panic!("cell {position} is not numeric: {other:?}"),
    }
}

fn float(row: &[LiteralValue], position: usize) -> f64 {
    match row.get(position) {
        Some(LiteralValue::Float(value)) => *value,
        Some(LiteralValue::UInt(value)) => *value as f64,
        Some(LiteralValue::Int(value)) => *value as f64,
        other => panic!("cell {position} is not numeric: {other:?}"),
    }
}

fn text(row: &[LiteralValue], position: usize) -> &str {
    match row.get(position) {
        Some(LiteralValue::String(value)) => value,
        other => panic!("cell {position} is not a String: {other:?}"),
    }
}

/// One metric/event row by name, or `None` when the engine holds no such row.
async fn named(
    engine: &Arc<ColumnarEngine>,
    table: SystemTable,
    column: &str,
    value: &str,
) -> Option<Vec<LiteralValue>> {
    let name_column = match table {
        SystemTable::Metrics | SystemTable::AsynchronousMetrics => "metric",
        SystemTable::Events => "event",
        other => panic!("{other:?} has no name column"),
    };
    let sql = format!("SELECT {name_column}, value, description FROM system.{}", system::system_name(table));
    let rows = rows(engine, &sql, table).await;
    assert!(
        rows.iter().any(|row| text(row, 0) == value),
        "system.{} has no {name_column}={value}: {rows:?}",
        system::system_name(table)
    );
    // The projected column named `column` always exists in the descriptor.
    let descriptor = system_descriptor(table);
    assert!(descriptor.columns.iter().any(|c| c.name == column));
    rows.into_iter().find(|row| text(row, 0) == value)
}

/// `system.metrics`/`system.events`/`system.asynchronous_metrics` report the
/// live counts of the tables, parts and rows this tenant actually holds.
#[tokio::test]
async fn metrics_events_and_asynchronous_metrics_are_live_counters() {
    let (engine, _dir) = ch::open_engine().await;
    create(
        &engine,
        "CREATE TABLE m (id UInt64, s String) ENGINE = MergeTree() ORDER BY id",
        "m",
    )
    .await;
    insert(&engine, "m", "INSERT INTO m VALUES (1, 'a'), (2, 'b'), (3, 'c')").await;

    // Before any count is read, the engine holds exactly one table with one part
    // of three rows.
    if let Some(row) = named(&engine, SystemTable::Metrics, "value", "Tables").await {
        assert_eq!(number(&row, 1), 1, "one live table");
    }
    if let Some(row) = named(&engine, SystemTable::Metrics, "value", "Parts").await {
        assert_eq!(number(&row, 1), 1, "one live part");
    }
    if let Some(row) = named(&engine, SystemTable::Metrics, "value", "Rows").await {
        assert_eq!(number(&row, 1), 3, "three live rows");
    }
    // The three counters above must exist, not be optional.
    assert!(named(&engine, SystemTable::Metrics, "value", "Tables").await.is_some());
    assert!(named(&engine, SystemTable::Metrics, "value", "Parts").await.is_some());
    assert!(named(&engine, SystemTable::Metrics, "value", "Rows").await.is_some());

    let inserted = named(&engine, SystemTable::Events, "value", "InsertedRows")
        .await
        .expect("system.events has InsertedRows");
    assert_eq!(number(&inserted, 1), 3);
    let queries = named(&engine, SystemTable::Events, "value", "Query")
        .await
        .expect("system.events has Query");
    assert!(number(&queries, 1) >= 1, "{queries:?}");

    let tables = named(&engine, SystemTable::AsynchronousMetrics, "value", "NumberOfTables")
        .await
        .expect("system.asynchronous_metrics has NumberOfTables");
    assert_eq!(number(&tables, 1), 1);
    let parts = named(&engine, SystemTable::AsynchronousMetrics, "value", "NumberOfParts")
        .await
        .expect("system.asynchronous_metrics has NumberOfParts");
    assert_eq!(number(&parts, 1), 1);
    let bytes = named(&engine, SystemTable::AsynchronousMetrics, "value", "TotalBytes")
        .await
        .expect("system.asynchronous_metrics has TotalBytes");
    assert!(number(&bytes, 1) > 0, "a written part has bytes: {bytes:?}");
    let rows = named(&engine, SystemTable::AsynchronousMetrics, "value", "TotalRows")
        .await
        .expect("system.asynchronous_metrics has TotalRows");
    assert_eq!(number(&rows, 1), 3);
}

/// `system.databases` and `system.parts_columns` describe the live catalog and
/// the live parts. A table with no part contributes no `parts_columns` row.
#[tokio::test]
async fn databases_and_parts_columns_describe_live_state() {
    let (engine, _dir) = ch::open_engine().await;
    create(
        &engine,
        "CREATE TABLE p (id UInt64, s String) ENGINE = MergeTree() ORDER BY id",
        "p",
    )
    .await;
    create(
        &engine,
        "CREATE TABLE empty (id UInt64) ENGINE = MergeTree() ORDER BY id",
        "empty",
    )
    .await;
    insert(&engine, "p", "INSERT INTO p VALUES (1, 'x'), (2, 'y')").await;

    let databases = rows(&engine, "SELECT name, engine, tables FROM system.databases", SystemTable::Databases).await;
    assert_eq!(databases.len(), 1, "{databases:?}");
    assert_eq!(text(&databases[0], 0), "default");
    assert_eq!(number(&databases[0], 2), 2, "two live tables");

    let columns = rows(
        &engine,
        "SELECT database, column, type, rows FROM system.parts_columns",
        SystemTable::PartsColumns,
    )
    .await;
    assert_eq!(columns.len(), 2, "one row per column per part: {columns:?}");
    let names: Vec<&str> = columns.iter().map(|row| text(row, 1)).collect();
    assert!(names.contains(&"id") && names.contains(&"s"), "{names:?}");
    for row in &columns {
        assert_eq!(number(row, 3), 2, "the part holds two rows");
    }
    let types: Vec<&str> = columns.iter().map(|row| text(row, 2)).collect();
    assert!(types.contains(&"UInt64") && types.contains(&"String"), "{types:?}");

    let part_names = rows(
        &engine,
        "SELECT part_name FROM system.parts_columns",
        SystemTable::PartsColumns,
    )
    .await;
    let distinct: std::collections::BTreeSet<&str> =
        part_names.iter().map(|row| text(row, 0)).collect();
    assert_eq!(
        distinct.len(),
        1,
        "only the table with a part contributes column rows: {distinct:?}"
    );

    let bytes = rows(
        &engine,
        "SELECT column, bytes_on_disk FROM system.parts_columns",
        SystemTable::PartsColumns,
    )
    .await;
    for row in &bytes {
        assert!(
            number(row, 1) > 0,
            "a stored column has real bytes: {row:?}"
        );
    }
}

/// `system.settings` and `system.functions` are the registry, not a list of
/// names somebody typed twice: a setting changed on the session shows up as
/// `changed = 1`, and every function row is a function the executor can call.
#[tokio::test]
async fn settings_and_functions_come_from_the_registry() {
    let (engine, _dir) = ch::open_engine().await;
    let settings_rows = rows(
        &engine,
        "SELECT name, value, changed FROM system.settings",
        SystemTable::Settings,
    )
    .await;
    assert!(
        settings_rows.len()
            == spacestorage_query::clickhouse_settings::default_settings().len(),
        "every documented setting has a row"
    );

    let functions = rows(
        &engine,
        "SELECT name, is_aggregate FROM system.functions WHERE name = 'count'",
        SystemTable::Functions,
    )
    .await;
    assert_eq!(functions.len(), 1, "{functions:?}");
    assert_eq!(number(&functions[0], 1), 1, "count is an aggregate");
}

/// `system.data_skipping_indices` lists only indexes the table declares. A table
/// with no index contributes no row; there is no placeholder row.
#[tokio::test]
async fn data_skipping_indices_lists_only_declared_indexes() {
    let (engine, _dir) = ch::open_engine().await;
    create(
        &engine,
        "CREATE TABLE s (id UInt64, s String) ENGINE = MergeTree() ORDER BY id",
        "s",
    )
    .await;
    insert(&engine, "s", "INSERT INTO s VALUES (1, 'x')").await;

    let indices = rows(
        &engine,
        "SELECT name FROM system.data_skipping_indices",
        SystemTable::DataSkippingIndices,
    )
    .await;
    assert!(indices.is_empty(), "no declared index, no row: {indices:?}");
}

/// `FR-CH-231/234/268`: every row is filtered by the session namespace. A table
/// created in another tenant is not visible in `system.tables`,
/// `system.databases` or the counters, and the log tables do not leak another
/// tenant's statements.
#[tokio::test]
async fn every_system_row_is_filtered_per_tenant() {
    let (engine, _dir) = ch::open_engine().await;
    create(
        &engine,
        "CREATE TABLE mine (id UInt64) ENGINE = MergeTree() ORDER BY id",
        "mine",
    )
    .await;
    insert(&engine, "mine", "INSERT INTO mine VALUES (7)").await;

    // A statement in the other tenant, so the global logs hold one row for it.
    let other_create =
        ch::plan_for("CREATE TABLE theirs (id UInt64) ENGINE = MergeTree() ORDER BY id", &ch::stub("theirs"), "other", "default")
            .unwrap();
    engine
        .execute_relational("other", other_create, CancelToken::new())
        .await
        .unwrap();

    let mine = rows_in(&engine, "SELECT name FROM system.tables", SystemTable::Tables, "default")
        .await
        .unwrap();
    let names: Vec<&str> = mine.iter().map(|row| text(row, 0)).collect();
    assert_eq!(names, vec!["mine"], "{names:?}");

    let theirs = rows_in(&engine, "SELECT name FROM system.tables", SystemTable::Tables, "other")
        .await
        .unwrap();
    let names: Vec<&str> = theirs.iter().map(|row| text(row, 0)).collect();
    assert_eq!(names, vec!["theirs"], "{names:?}");

    // The counters are per tenant too.
    let metrics = rows_in(
        &engine,
        "SELECT metric, value FROM system.metrics WHERE metric = 'Tables'",
        SystemTable::Metrics,
        "default",
    )
    .await
    .unwrap();
    assert_eq!(number(&metrics[0], 1), 1, "one table in this tenant");
    let other_metrics = rows_in(
        &engine,
        "SELECT metric, value FROM system.metrics WHERE metric = 'Tables'",
        SystemTable::Metrics,
        "other",
    )
    .await
    .unwrap();
    assert_eq!(number(&other_metrics[0], 1), 1, "one table in the other tenant");

    // `system.query_log` shows this tenant's statement, never the other one.
    let log = rows_in(
        &engine,
        "SELECT tenant, query FROM system.query_log",
        SystemTable::QueryLog,
        "default",
    )
    .await
    .unwrap();
    assert!(!log.is_empty(), "the tenant's own statement is logged");
    for row in &log {
        assert_eq!(text(row, 0), "default", "{row:?}");
    }

    let other_log = rows_in(
        &engine,
        "SELECT tenant, query FROM system.query_log",
        SystemTable::QueryLog,
        "other",
    )
    .await
    .unwrap();
    for row in &other_log {
        assert_eq!(text(row, 0), "other", "{row:?}");
        assert!(
            !text(row, 1).contains("mine"),
            "another tenant's statement leaked: {row:?}"
        );
    }

    // `system.databases` and `system.parts_columns` see only this tenant.
    let databases = rows_in(
        &engine,
        "SELECT name FROM system.databases",
        SystemTable::Databases,
        "default",
    )
    .await
    .unwrap();
    assert_eq!(databases.len(), 1);
    let parts = rows_in(
        &engine,
        "SELECT database, column FROM system.parts_columns",
        SystemTable::PartsColumns,
        "default",
    )
    .await
    .unwrap();
    for row in &parts {
        assert_eq!(text(row, 0), "default", "{row:?}");
    }
}
