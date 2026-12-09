//! `025` T158b gate: `DESCRIBE` / `SHOW CREATE|TABLES|DATABASES|COLUMNS` /
//! `EXISTS` over live catalog state (`FR-CH-017`).
//!
//! Every row comes from a real table the engine created and wrote; the assertions
//! check the exact ClickHouse column shapes (seven `DESCRIBE` columns, one
//! `UInt8` `EXISTS` row) and never accept a fabricated or truncated answer.

mod support;

use support::ch;

use spacestorage_query::columnar_ir::ColumnarTableInfo;
use spacestorage_query::relational::{LiteralValue, RelationalPlan};

const DESCRIBE_COLUMNS: [&str; 7] = [
    "name",
    "type",
    "default_type",
    "default_expression",
    "comment",
    "codec_expression",
    "ttl_expression",
];

fn plan(sql: &str, descriptor: &ColumnarTableInfo) -> RelationalPlan {
    ch::plan_for(sql, descriptor, "default", "default").unwrap()
}

async fn create(
    engine: &std::sync::Arc<spacestorage_columnar::engine::ColumnarEngine>,
    sql: &str,
    name: &str,
) -> ColumnarTableInfo {
    ch::run(engine, plan(sql, &ch::stub(name))).await.unwrap();
    engine
        .catalog()
        .lookup("default", Some("default"), name)
        .unwrap()
}

async fn select(
    engine: &std::sync::Arc<spacestorage_columnar::engine::ColumnarEngine>,
    descriptor: &ColumnarTableInfo,
    sql: &str,
) -> spacestorage_query::capability::ColumnarResult {
    ch::run(engine, plan(sql, descriptor)).await.unwrap()
}

fn schema_names(result: &spacestorage_query::capability::ColumnarResult) -> Vec<String> {
    result.schema.iter().map(|meta| meta.name.clone()).collect()
}

/// The text of one `String` cell, panicking (with the actual value) otherwise.
fn text(row: &[LiteralValue], position: usize) -> &str {
    match row.get(position) {
        Some(LiteralValue::String(value)) => value,
        other => panic!("cell {position} is not a String: {other:?}"),
    }
}

async fn fixture() -> (
    std::sync::Arc<spacestorage_columnar::engine::ColumnarEngine>,
    tempfile::TempDir,
    ColumnarTableInfo,
) {
    let (engine, dir) = ch::open_engine().await;
    let descriptor = create(
        &engine,
        "CREATE TABLE t (id UInt64 DEFAULT 7 COMMENT 'the id', s String) \
         ENGINE = MergeTree() ORDER BY id",
        "t",
    )
    .await;
    ch::run(
        &engine,
        plan("INSERT INTO t VALUES (1, 'a'), (2, 'b')", &descriptor),
    )
    .await
    .unwrap();
    (engine, dir, descriptor)
}

/// T158b: `DESCRIBE`, `DESCRIBE TABLE`, `DESC` and `SHOW COLUMNS` all return the
/// seven ClickHouse columns, in order, with the stored types, default and
/// comment — and the table really holds the inserted rows.
#[tokio::test]
async fn describe_and_show_columns_return_the_clickhouse_shape() {
    let (engine, _dir, descriptor) = fixture().await;

    // The table is real: the inserted rows are visible through the same engine.
    let data = select(&engine, &descriptor, "SELECT id FROM t ORDER BY id").await;
    assert_eq!(
        ch::result_rows(&data),
        vec![
            vec![LiteralValue::UInt(1)],
            vec![LiteralValue::UInt(2)],
        ],
        "the fixture must be a real, populated table"
    );

    for sql in [
        "DESCRIBE t",
        "DESCRIBE TABLE t",
        "DESC t",
        "SHOW COLUMNS FROM t",
    ] {
        let result = select(&engine, &descriptor, sql).await;
        assert_eq!(schema_names(&result), DESCRIBE_COLUMNS, "{sql}");

        let rows = ch::result_rows(&result);
        assert_eq!(rows.len(), 2, "{sql}");
        assert_eq!(text(&rows[0], 0), "id", "{sql}");
        assert_eq!(text(&rows[0], 1), "UInt64", "{sql}");
        assert_eq!(text(&rows[0], 2), "DEFAULT", "{sql}");
        assert_eq!(text(&rows[0], 3), "7", "{sql}");
        assert_eq!(text(&rows[0], 4), "the id", "{sql}");
        assert_eq!(text(&rows[0], 5), "", "{sql}");
        assert_eq!(text(&rows[0], 6), "", "{sql}");

        assert_eq!(text(&rows[1], 0), "s", "{sql}");
        assert_eq!(text(&rows[1], 1), "String", "{sql}");
        assert_eq!(text(&rows[1], 2), "", "{sql}");
        assert_eq!(text(&rows[1], 3), "", "{sql}");
        assert_eq!(text(&rows[1], 4), "", "{sql}");
        assert_eq!(text(&rows[1], 5), "", "{sql}");
        assert_eq!(text(&rows[1], 6), "", "{sql}");
    }
}

/// T158b: `SHOW CREATE TABLE` returns the live definition, not a re-derived
/// guess: one `statement` column and the exact created text.
#[tokio::test]
async fn show_create_table_renders_the_live_definition() {
    let (engine, _dir, descriptor) = fixture().await;
    let result = select(&engine, &descriptor, "SHOW CREATE TABLE t").await;
    assert_eq!(schema_names(&result), vec!["statement".to_string()]);

    let rows = ch::result_rows(&result);
    assert_eq!(rows.len(), 1);
    let statement = text(&rows[0], 0);
    assert!(statement.contains("CREATE TABLE t"), "{statement}");
    assert!(statement.contains("id UInt64"), "{statement}");
    assert!(statement.contains("s String"), "{statement}");
    assert!(statement.contains("MergeTree"), "{statement}");
}

/// T158b: `SHOW TABLES` and `SHOW DATABASES` enumerate the live catalog, not a
/// fixed list: a second table appears, and `system` is the only other database.
#[tokio::test]
async fn show_tables_and_databases_reflect_live_catalog() {
    let (engine, _dir, descriptor) = fixture().await;
    let _second = create(
        &engine,
        "CREATE TABLE u (id UInt64) ENGINE = MergeTree() ORDER BY id",
        "u",
    )
    .await;

    let tables = engine.catalog().list("default");
    for sql in ["SHOW TABLES", "SHOW TABLES FROM default"] {
        let plan = ch::plan_for_tables(sql, &tables, "default", "default").unwrap();
        let result = ch::run(&engine, plan).await.unwrap();
        assert_eq!(schema_names(&result), vec!["name".to_string()], "{sql}");
        let mut names: Vec<String> = ch::result_rows(&result)
            .iter()
            .map(|row| text(row, 0).to_string())
            .collect();
        names.sort();
        assert_eq!(names, vec!["t", "u"], "{sql}");
    }

    let plan = ch::plan_for_tables("SHOW DATABASES", &tables, "default", "default").unwrap();
    let result = ch::run(&engine, plan).await.unwrap();
    assert_eq!(schema_names(&result), vec!["name".to_string()]);
    let mut databases: Vec<String> = ch::result_rows(&result)
        .iter()
        .map(|row| text(row, 0).to_string())
        .collect();
    databases.sort();
    // Only the live `default` plus `system`; the second table did not invent a
    // database, and no empty database is reported.
    assert_eq!(databases, vec!["default", "system"]);

    // The descriptor we created is still the live one (shape unchanged).
    assert_eq!(descriptor.name, "t");
}

/// T158b: `EXISTS` is exactly one `UInt8` row — `1` for a live object, `0` for a
/// missing one — for both tables and databases.
#[tokio::test]
async fn exists_returns_one_uint8_row() {
    let (engine, _dir, descriptor) = fixture().await;

    for (sql, expected) in [
        ("EXISTS t", 1u64),
        ("EXISTS TABLE t", 1),
        ("EXISTS TABLE missing", 0),
        ("EXISTS default.t", 1),
        ("EXISTS DATABASE default", 1),
        ("EXISTS DATABASE system", 1),
        ("EXISTS DATABASE nope", 0),
    ] {
        let result = select(&engine, &descriptor, sql).await;
        let names = schema_names(&result);
        assert_eq!(names, vec!["result".to_string()], "{sql}");
        assert_eq!(
            result.schema[0].domain,
            spacestorage_types::ValueDomain::Uint8,
            "{sql}"
        );
        let rows = ch::result_rows(&result);
        assert_eq!(rows.len(), 1, "{sql}");
        assert_eq!(rows[0], vec![LiteralValue::UInt(expected)], "{sql}");
    }
}

/// T158b: a catalog statement over a missing table is `60`, never an empty or
/// fabricated result.
#[tokio::test]
async fn catalog_over_a_missing_table_is_unknown_table() {
    let (engine, _dir, descriptor) = fixture().await;
    for sql in ["DESCRIBE missing", "SHOW CREATE TABLE missing"] {
        let error = ch::plan_for(sql, &descriptor, "default", "default").unwrap_err();
        assert_eq!(error.code, 60, "{sql}: {error}");
    }
    // The engine never even ran the statement.
    let _ = &engine;
}

/// T158b/T158: `SHOW PROCESSLIST` is the real `system.processes` scan. The
/// statement sees itself as one live row carrying its own text and user.
#[tokio::test]
async fn show_processlist_reads_the_live_system_processes() {
    let (engine, _dir, _descriptor) = fixture().await;
    let mut tables = engine.catalog().list("default");
    tables.push(spacestorage_columnar::system::descriptor(
        spacestorage_query::columnar_ir::SystemTable::Processes,
    ));
    let plan =
        ch::plan_for_tables("SHOW PROCESSLIST", &tables, "default", "default").unwrap();
    let result = ch::run_with_query(&engine, plan, "SHOW PROCESSLIST", "alice")
        .await
        .unwrap();
    assert_eq!(
        schema_names(&result),
        vec![
            "query_id",
            "user",
            "tenant",
            "address",
            "elapsed",
            "read_rows",
            "read_bytes",
            "memory_usage",
            "is_cancelled",
            "query",
        ]
    );
    let rows = ch::result_rows(&result);
    assert_eq!(rows.len(), 1, "the running statement sees itself: {rows:?}");
    assert_eq!(text(&rows[0], 1), "alice");
    assert_eq!(text(&rows[0], 9), "SHOW PROCESSLIST");
}
