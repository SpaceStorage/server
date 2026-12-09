//! `025` T158 gate: `system.query_log`, `system.part_log` and
//! `system.processes` are real bounded logs of real events (`FR-CH-212/213/214`).
//!
//! Every row is produced by the engine's own lifecycle: a statement registers a
//! live `processes` row and appends one finish/exception `query_log` row; a
//! flush publishes `NewPart`; a merge publishes `MergeParts` and the `RemovePart`
//! events for its inputs. The logs are in memory only: a reopened engine starts
//! empty, which this gate also asserts instead of pretending history survived.

mod support;

use support::ch;

use spacestorage_columnar::engine::ColumnarEngine;
use spacestorage_columnar::logs::{
    PartLogRow, QueryLogRow, LOG_RETENTION_MS, PART_LOG_MAX_ROWS, PART_TYPE_DOWNLOAD,
    PART_TYPE_MERGE, PART_TYPE_MUTATE, PART_TYPE_NEW, PART_TYPE_REMOVE, QUERY_LOG_MAX_ROWS,
    QUERY_TYPE_EXCEPTION_WHILE_PROCESSING, QUERY_TYPE_FINISH, now_ms,
};
use spacestorage_columnar::system;
use spacestorage_query::columnar_ir::{ColumnarTableInfo, SystemTable};
use spacestorage_query::relational::{LiteralValue, RelationalPlan};

fn system_plan(sql: &str, table: SystemTable) -> RelationalPlan {
    let descriptor = system::descriptor(table);
    ch::plan_for(sql, &descriptor, "default", "system").unwrap()
}

async fn rows_for(
    engine: &ColumnarEngine,
    sql: &str,
    table: SystemTable,
) -> Vec<Vec<LiteralValue>> {
    let plan = system_plan(sql, table);
    let result = ch::run(engine, plan).await.unwrap();
    ch::result_rows(&result)
}

fn uint(value: &LiteralValue) -> u64 {
    match value {
        LiteralValue::UInt(value) => *value,
        other => panic!("expected UInt, got {other:?}"),
    }
}

fn text(value: &LiteralValue) -> &str {
    match value {
        LiteralValue::String(value) => value,
        other => panic!("expected String, got {other:?}"),
    }
}

async fn create_and_insert(
    engine: &ColumnarEngine,
    sql: &str,
    rows: &str,
) -> ColumnarTableInfo {
    ch::run(
        engine,
        ch::plan_for(sql, &ch::stub("t"), "default", "default").unwrap(),
    )
    .await
    .unwrap();
    let descriptor = engine
        .catalog()
        .lookup("default", Some("default"), "t")
        .unwrap();
    ch::run(
        engine,
        ch::plan_for(rows, &descriptor, "default", "default").unwrap(),
    )
    .await
    .unwrap();
    descriptor
}

/// T158: a successful statement appears exactly once in `system.query_log`
/// with `type = 2`, zero exception, the real query/user/tenant and row count.
/// The live `processes` row exists while it runs and is empty afterwards.
#[tokio::test]
async fn successful_statement_lands_once_in_query_log_and_processes_end() {
    let (engine, _dir) = ch::open_engine().await;
    let descriptor = create_and_insert(
        &engine,
        "CREATE TABLE t (id UInt64) ENGINE = MergeTree() ORDER BY id",
        "INSERT INTO t VALUES (1), (2), (3)",
    )
    .await;

    let select = "SELECT id FROM t";
    let plan = ch::plan_for(select, &descriptor, "default", "default").unwrap();
    let result = ch::run_with_query(&engine, plan, select, "alice")
        .await
        .unwrap();
    assert_eq!(result.rows, 3);

    let snapshot = engine.logs().snapshot();
    let matches: Vec<&QueryLogRow> = snapshot
        .query_log
        .iter()
        .filter(|row| row.query == select)
        .collect();
    assert_eq!(matches.len(), 1, "one finish row per statement: {matches:?}");
    let row = matches[0];
    assert_eq!(row.kind, QUERY_TYPE_FINISH);
    assert_eq!(row.exception_code, 0);
    assert!(row.exception.is_empty());
    assert_eq!(row.user, "alice");
    assert_eq!(row.tenant, "default");
    assert_eq!(row.result_rows, 3);
    assert_eq!(row.cancelled, 0);
    assert!(row.query_start_time > 0 && row.event_time >= row.query_start_time);

    // Visible through the SQL surface as well, with the same single row.
    let visible =
        rows_for(&engine, "SELECT query, type, exception_code FROM system.query_log", SystemTable::QueryLog)
            .await;
    assert!(visible
        .iter()
        .any(|row| text(&row[0]) == select
            && uint(&row[1]) == QUERY_TYPE_FINISH as u64
            && uint(&row[2]) == 0));

    // `system.processes` is live only for the duration of a statement.
    assert_eq!(engine.logs().process_count(), 0);
    let live = rows_for(
        &engine,
        "SELECT query_id, query FROM system.processes",
        SystemTable::Processes,
    )
    .await;
    assert_eq!(live.len(), 1, "the running statement sees itself: {live:?}");
    assert!(!text(&live[0][0]).is_empty());
    assert_eq!(engine.logs().process_count(), 0, "process row removed on finish");
}

/// T158/FR-CH-214: a failed statement records the real ClickHouse code and
/// message, and no `processes` row survives the failure.
#[tokio::test]
async fn failed_statement_records_the_real_exception_code() {
    let (engine, _dir) = ch::open_engine().await;
    let missing = "SELECT * FROM missing";
    let plan = ch::plan_for(missing, &ch::stub("missing"), "default", "default").unwrap();
    let error = ch::run_with_query(&engine, plan, missing, "bob")
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("clickhouse_code=60"),
        "{error}"
    );

    let snapshot = engine.logs().snapshot();
    let row = snapshot
        .query_log
        .iter()
        .find(|row| row.query == missing)
        .expect("the failed statement is in query_log");
    assert_eq!(row.kind, QUERY_TYPE_EXCEPTION_WHILE_PROCESSING);
    assert_eq!(row.exception_code, 60, "UNKNOWN_TABLE: {row:?}");
    assert!(row.exception.contains("clickhouse_code=60"), "{row:?}");
    assert_eq!(row.user, "bob");
    assert_eq!(row.cancelled, 0);
    assert_eq!(engine.logs().process_count(), 0);

    let visible = rows_for(
        &engine,
        "SELECT type, exception_code, exception FROM system.query_log",
        SystemTable::QueryLog,
    )
    .await;
    assert!(visible.iter().any(|row| {
        uint(&row[0]) == QUERY_TYPE_EXCEPTION_WHILE_PROCESSING as u64
            && uint(&row[1]) == 60
            && text(&row[2]).contains("clickhouse_code=60")
    }));
}

/// T158/FR-CH-214: flush records one `NewPart` per published part, a merge adds
/// a `MergeParts` row naming its real inputs, and each input is recorded as
/// removed. Every field comes from the manifest/part metadata.
#[tokio::test]
async fn part_log_records_new_merge_and_remove_with_real_metadata() {
    let (engine, _dir) = ch::open_engine().await;
    create_and_insert(
        &engine,
        "CREATE TABLE t (id UInt64) ENGINE = MergeTree() ORDER BY id",
        "INSERT INTO t VALUES (1), (2)",
    )
    .await;
    let descriptor = engine
        .catalog()
        .lookup("default", Some("default"), "t")
        .unwrap();
    for _ in 0..3 {
        ch::run(
            &engine,
            ch::plan_for(
                "INSERT INTO t VALUES (3), (4)",
                &descriptor,
                "default",
                "default",
            )
            .unwrap(),
        )
        .await
        .unwrap();
    }

    let before_merge = engine.logs().snapshot().part_log;
    assert_eq!(
        before_merge
            .iter()
            .filter(|row| row.kind == PART_TYPE_NEW)
            .count(),
        4,
        "one NewPart per insert flush: {before_merge:?}"
    );
    for row in &before_merge {
        assert_eq!(row.database, "default");
        assert_eq!(row.table, "t");
        assert_eq!(row.rows, 2);
        assert!(row.size_in_bytes > 0);
        assert!(row.part_name.ends_with(".part"));
    }

    assert!(engine.merge_once("default", "t").await.unwrap());
    let after_merge = engine.logs().snapshot().part_log;
    let merges: Vec<&PartLogRow> = after_merge
        .iter()
        .filter(|row| row.kind == PART_TYPE_MERGE)
        .collect();
    assert_eq!(merges.len(), 1, "{after_merge:?}");
    let merge = merges[0];
    assert_eq!(merge.rows, 8, "all four inserts, two rows each");
    assert!(merge.size_in_bytes > 0);
    assert_eq!(
        merge.merged_from.split(", ").filter(|name| !name.is_empty()).count(),
        4
    );
    assert_eq!(
        after_merge
            .iter()
            .filter(|row| row.kind == PART_TYPE_REMOVE)
            .count(),
        4
    );
    assert_eq!(after_merge.len(), 4 + 1 + 4);

    let visible = rows_for(
        &engine,
        "SELECT event_type, part_name, rows, merged_from FROM system.part_log",
        SystemTable::PartLog,
    )
    .await;
    assert_eq!(visible.len(), after_merge.len());
    assert!(visible.iter().any(|row| {
        uint(&row[0]) == PART_TYPE_MERGE as u64
            && uint(&row[2]) == 8
            && !text(&row[3]).is_empty()
    }));
}

/// T158/FR-CH-213: both logs are bounded by the declared row caps and drop
/// rows past the declared retention; nothing grows without limit.
#[tokio::test]
async fn logs_are_bounded_by_the_declared_caps_and_retention() {
    let (engine, _dir) = ch::open_engine().await;

    for index in 0..(QUERY_LOG_MAX_ROWS + 17) {
        engine.logs().record_query(QueryLogRow::started(
            now_ms() + index as u64,
            format!("q{index}"),
            "SELECT 1".into(),
            "u".into(),
            "n".into(),
            String::new(),
        ));
    }
    for index in 0..(PART_LOG_MAX_ROWS + 9) {
        engine.logs().record_part(PartLogRow::removed(
            now_ms() + index as u64,
            "db".into(),
            "t".into(),
            format!("0-{index}.part"),
            "p".into(),
            1,
            1,
        ));
    }
    assert_eq!(engine.logs().query_log_len(), QUERY_LOG_MAX_ROWS);
    assert_eq!(engine.logs().part_log_len(), PART_LOG_MAX_ROWS);

    let old = now_ms();
    let (retention, _retention_dir) = ch::open_engine().await;
    retention.logs().record_query(QueryLogRow::started(
        old - LOG_RETENTION_MS - 1,
        "old".into(),
        "SELECT old".into(),
        "u".into(),
        "n".into(),
        String::new(),
    ));
    retention.logs().record_query(QueryLogRow::started(
        old,
        "fresh".into(),
        "SELECT fresh".into(),
        "u".into(),
        "n".into(),
        String::new(),
    ));
    let snapshot = retention.logs().snapshot();
    assert!(
        snapshot.query_log.iter().all(|row| row.query_id != "old"),
        "a row past the declared retention is dropped"
    );
    assert!(snapshot
        .query_log
        .iter()
        .any(|row| row.query_id == "fresh"));
}

/// T158: the logs are in-memory only. A reopened engine on the same directory
/// has empty logs, even though its tables and parts recovered.
#[tokio::test]
async fn reopened_engine_starts_with_empty_logs() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().to_path_buf();
    {
        let engine = ColumnarEngine::open(
            path.clone(),
            spacestorage_columnar::engine::ColumnarEngineConfig::default(),
        )
        .await
        .unwrap();
        let descriptor = create_and_insert(
            &engine,
            "CREATE TABLE t (id UInt64) ENGINE = MergeTree() ORDER BY id",
            "INSERT INTO t VALUES (7)",
        )
        .await;
        ch::run(
            &engine,
            ch::plan_for("SELECT id FROM t", &descriptor, "default", "default").unwrap(),
        )
        .await
        .unwrap();
        assert!(engine.logs().query_log_len() > 0);
        assert!(engine.logs().part_log_len() > 0);
    }

    let reopened = ColumnarEngine::open(
        path,
        spacestorage_columnar::engine::ColumnarEngineConfig::default(),
    )
    .await
    .unwrap();
    assert_eq!(reopened.logs().query_log_len(), 0, "restart loss is declared");
    assert_eq!(reopened.logs().part_log_len(), 0);
    assert_eq!(reopened.logs().process_count(), 0);
    let visible = rows_for(
        &reopened,
        "SELECT type FROM system.query_log",
        SystemTable::QueryLog,
    )
    .await;
    assert!(visible.is_empty());

    // The recovered table still answers, proving only the logs were lost.
    let descriptor = reopened
        .catalog()
        .lookup("default", Some("default"), "t")
        .unwrap();
    let result = ch::run(
        &reopened,
        ch::plan_for("SELECT id FROM t", &descriptor, "default", "default").unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(result.rows, 1);
}

/// T260/FR-CH-214: `system.part_log.event_type` uses ClickHouse's documented
/// ordinals, so a removal is `RemovePart = 4`, never the old `DownloadPart = 3`.
#[test]
fn part_log_event_type_ordinals_match_clickhouse() {
    assert_eq!(PART_TYPE_NEW, 1, "NewPart");
    assert_eq!(PART_TYPE_MERGE, 2, "MergeParts");
    assert_eq!(PART_TYPE_DOWNLOAD, 3, "DownloadPart");
    assert_eq!(PART_TYPE_REMOVE, 4, "RemovePart");
    assert_eq!(PART_TYPE_MUTATE, 5, "MutatePart");
}

/// T260: a mutation records `MutatePart` for the rewritten output and
/// `RemovePart` for each input it replaces, visible through `system.part_log`.
#[tokio::test]
async fn mutation_records_mutate_and_remove_part_rows() {
    let (engine, _dir) = ch::open_engine().await;
    let descriptor = create_and_insert(
        &engine,
        "CREATE TABLE t (id UInt64, v Int64) ENGINE = MergeTree() ORDER BY id",
        "INSERT INTO t VALUES (1, 10), (2, 20)",
    )
    .await;

    let before = engine.logs().snapshot().part_log.len();
    let update = "ALTER TABLE t UPDATE v = v + 1 WHERE id >= 1";
    ch::run(
        &engine,
        ch::plan_for(update, &descriptor, "default", "default").unwrap(),
    )
    .await
    .unwrap();

    let part_log = engine.logs().snapshot().part_log;
    let produced: Vec<&PartLogRow> = part_log
        .iter()
        .skip(before)
        .filter(|row| row.kind == PART_TYPE_MUTATE)
        .collect();
    assert_eq!(produced.len(), 1, "one MutatePart output: {part_log:?}");
    assert_eq!(produced[0].database, "default");
    assert_eq!(produced[0].table, "t");
    assert_eq!(produced[0].rows, 2);
    assert!(produced[0].size_in_bytes > 0);
    assert!(produced[0].part_name.ends_with(".part"));

    let removed: Vec<&PartLogRow> = part_log
        .iter()
        .skip(before)
        .filter(|row| row.kind == PART_TYPE_REMOVE)
        .collect();
    assert_eq!(removed.len(), 1, "one RemovePart input: {part_log:?}");
    assert_eq!(removed[0].rows, 2);
    assert!(
        removed[0].part_name.ends_with(".part"),
        "removal names the replaced input: {removed:?}"
    );
    assert_ne!(
        removed[0].part_name, produced[0].part_name,
        "a mutation rewrites the input into a new part"
    );

    let visible = rows_for(
        &engine,
        "SELECT event_type, part_name FROM system.part_log",
        SystemTable::PartLog,
    )
    .await;
    assert!(visible
        .iter()
        .any(|row| uint(&row[0]) == PART_TYPE_MUTATE as u64), "no MutatePart row visible: {visible:?}");
    assert!(visible
        .iter()
        .any(|row| uint(&row[0]) == PART_TYPE_REMOVE as u64), "no RemovePart row visible: {visible:?}");
}
