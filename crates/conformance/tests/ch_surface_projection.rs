//! `025` W5 T200 gate: a projection is real part data and the optimizer selects
//! it by cost.
//!
//! `CREATE TABLE … PROJECTION` declares the projection on the durable descriptor.
//! `ALTER … MATERIALIZE PROJECTION` writes one `<base part>.<name>.proj` part per
//! live base part through the normal part writer/fsync path, under one admission
//! token. A statement whose predicate makes the projection cheaper reads those
//! parts, and `EXPLAIN` names the choice. `system.projections` reports the real
//! declared/materialized footprint, `CLEAR` removes the parts, `DROP` removes the
//! declaration, and a restart keeps the state. A projection the read path cannot
//! consult (aggregate/expression/wildcard/foreign `FROM`) is refused by name and
//! declares nothing.
//!
//! `FR-CH-084`, `FR-CH-238`, `FR-CH-241`.

#![cfg(feature = "ch-surface")]

mod support;

use support::ch;

use std::path::PathBuf;
use std::sync::Arc;

use spacestorage_columnar::engine::{ColumnarEngine, ColumnarEngineConfig};
use spacestorage_columnar::part::reader::PartReader;
use spacestorage_columnar::system;
use spacestorage_query::capability::ColumnarReadCounters;
use spacestorage_query::columnar_ir::{ColumnarTableInfo, SystemTable};
use spacestorage_query::relational::LiteralValue;

const NOT_IMPLEMENTED: u32 = 48;
const BAD_ARGUMENTS: u32 = 36;

fn live(engine: &Arc<ColumnarEngine>, table: &str) -> ColumnarTableInfo {
    engine
        .catalog()
        .lookup("default", Some("default"), table)
        .unwrap()
}

async fn create(engine: &Arc<ColumnarEngine>, sql: &str, name: &str) -> ColumnarTableInfo {
    let plan = ch::plan_for(sql, &ch::stub(name), "default", "default").unwrap();
    ch::run(engine, plan).await.unwrap();
    live(engine, name)
}

async fn insert(engine: &Arc<ColumnarEngine>, table: &str, values: &str) {
    let descriptor = live(engine, table);
    let plan = ch::plan_for(
        &format!("INSERT INTO {table} VALUES {values}"),
        &descriptor,
        "default",
        "default",
    )
    .unwrap();
    ch::run(engine, plan).await.unwrap();
}

async fn alter(engine: &Arc<ColumnarEngine>, table: &str, sql: &str) {
    let descriptor = live(engine, table);
    let plan = ch::plan_for(sql, &descriptor, "default", "default").unwrap();
    ch::run(engine, plan).await.unwrap();
}

async fn select(engine: &Arc<ColumnarEngine>, table: &str, sql: &str) -> Vec<Vec<LiteralValue>> {
    let descriptor = live(engine, table);
    let plan = ch::plan_for(sql, &descriptor, "default", "default").unwrap();
    ch::result_rows(&ch::run(engine, plan).await.unwrap())
}

/// Rows plus the real read counters, so a test can prove *which* parts the scan
/// touched rather than trusting `EXPLAIN`.
async fn select_counted(
    engine: &Arc<ColumnarEngine>,
    table: &str,
    sql: &str,
) -> (Vec<Vec<LiteralValue>>, ColumnarReadCounters) {
    let descriptor = live(engine, table);
    let plan = ch::plan_for(sql, &descriptor, "default", "default").unwrap();
    let result = ch::run(engine, plan).await.unwrap();
    (ch::result_rows(&result), result.counters)
}

async fn explain(engine: &Arc<ColumnarEngine>, table: &str, sql: &str) -> String {
    let descriptor = live(engine, table);
    let plan = ch::plan_for(
        &format!("EXPLAIN PLAN {sql}"),
        &descriptor,
        "default",
        "default",
    )
    .unwrap();
    let rows = ch::result_rows(&ch::run(engine, plan).await.unwrap());
    match rows.into_iter().next().and_then(|row| row.into_iter().next()) {
        Some(LiteralValue::String(text)) => text,
        other => panic!("EXPLAIN returned {other:?}"),
    }
}

async fn projections(engine: &Arc<ColumnarEngine>) -> Vec<Vec<LiteralValue>> {
    let descriptor = system::descriptor(SystemTable::Projections);
    let plan = ch::plan_for(
        "SELECT database, table, name, type, query, sorting_key, parts, rows, bytes \
         FROM system.projections",
        &descriptor,
        "default",
        "system",
    )
    .unwrap();
    ch::result_rows(&ch::run(engine, plan).await.unwrap())
}

fn text(row: &[LiteralValue], index: usize) -> &str {
    match &row[index] {
        LiteralValue::String(text) => text,
        other => panic!("column {index} is not a string: {other:?}"),
    }
}

fn number(row: &[LiteralValue], index: usize) -> u64 {
    match &row[index] {
        LiteralValue::UInt(value) => *value,
        LiteralValue::Int(value) => u64::try_from(*value).unwrap(),
        other => panic!("column {index} is not an integer: {other:?}"),
    }
}

fn table_dir(root: &std::path::Path, info: &ColumnarTableInfo) -> PathBuf {
    root.join("tables").join(info.table_id.to_string())
}

fn projection_files(root: &std::path::Path, info: &ColumnarTableInfo, name: &str) -> Vec<PathBuf> {
    let suffix = format!(".{name}.proj");
    std::fs::read_dir(table_dir(root, info))
        .unwrap()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.ends_with(&suffix))
        })
        .collect()
}

/// An inline projection is declared, materialized into a real `CLP1` part, and
/// then read by a query whose predicate makes it cheaper.
#[tokio::test]
async fn a_projection_is_real_part_data_and_the_engine_reads_it() {
    let (engine, dir) = ch::open_engine().await;
    let info = create(
        &engine,
        "CREATE TABLE events (id UInt64, v UInt64) ENGINE = MergeTree() ORDER BY v \
         PROJECTION p_id (SELECT id, v ORDER BY id) SETTINGS index_granularity = 2",
        "events",
    )
    .await;
    let declared = info.projections();
    assert_eq!(declared.len(), 1, "one declared projection: {declared:?}");
    assert_eq!(declared[0].0, "p_id");
    assert!(
        declared[0].1.contains("SELECT id, v"),
        "the canonical body is stored: {}",
        declared[0].1
    );

    insert(&engine, "events", "(1, 1), (10, 2), (2, 3), (9, 4), (3, 5), (8, 6), (4, 7), (7, 8), (5, 9), (6, 10)")
        .await;
    alter(&engine, "events", "ALTER TABLE events MATERIALIZE PROJECTION p_id").await;

    // The projection is a real part file, not an in-memory alias.
    let files = projection_files(dir.path(), &info, "p_id");
    assert_eq!(files.len(), 1, "one base part, one projection part: {files:?}");
    let reader = PartReader::open(&files[0]).unwrap();
    assert_eq!(reader.row_count(), 10, "the projection stores every base row");
    assert_eq!(
        reader.footer().column_count,
        2,
        "the projection stores its declared columns"
    );

    // A range on the projection ORDER BY prunes; the engine must use it.
    let plan = explain(&engine, "events", "SELECT id FROM events WHERE id >= 8").await;
    assert!(
        plan.contains("projection: p_id"),
        "EXPLAIN must name the chosen projection: {plan}"
    );
    let (rows, counters) = select_counted(
        &engine,
        "events",
        "SELECT id FROM events WHERE id >= 8 ORDER BY id",
    )
    .await;
    assert_eq!(
        rows,
        vec![
            vec![LiteralValue::UInt(8)],
            vec![LiteralValue::UInt(9)],
            vec![LiteralValue::UInt(10)],
        ],
        "the projection read returns the same rows as the base parts"
    );
    assert_eq!(
        counters.granules_read, 2,
        "the scan read the projection's two surviving granules, not the base part"
    );

    // Without a pruning predicate the base parts are no more expensive, so the
    // planner keeps them instead of reading the projection for no gain.
    let full = explain(&engine, "events", "SELECT id FROM events").await;
    assert!(
        full.contains("projection: none"),
        "an unqualified full scan stays on the base parts: {full}"
    );
    let all = select(&engine, "events", "SELECT id FROM events ORDER BY id").await;
    assert_eq!(all.len(), 10);
}

/// `system.projections` reports the declaration and the real materialized
/// footprint, not an empty success or a placeholder row.
#[tokio::test]
async fn system_projections_reports_real_state() {
    let (engine, dir) = ch::open_engine().await;
    let info = create(
        &engine,
        "CREATE TABLE listed (id UInt64, v UInt64) ENGINE = MergeTree() ORDER BY id \
         PROJECTION p_id (SELECT id, v ORDER BY id) SETTINGS index_granularity = 1",
        "listed",
    )
    .await;
    insert(&engine, "listed", "(1, 10), (2, 20), (3, 30)").await;

    let before = projections(&engine).await;
    assert_eq!(before.len(), 1, "a declared projection is listed: {before:?}");
    assert_eq!(number(&before[0], 6), 0, "nothing is materialized yet");

    alter(&engine, "listed", "ALTER TABLE listed MATERIALIZE PROJECTION p_id").await;
    let after = projections(&engine).await;
    assert_eq!(after.len(), 1);
    let row = &after[0];
    assert_eq!(text(row, 0), "default");
    assert_eq!(text(row, 1), "listed");
    assert_eq!(text(row, 2), "p_id");
    assert_eq!(text(row, 3), "normal", "a normal projection");
    assert!(text(row, 4).contains("SELECT id, v"), "query: {:?}", text(row, 4));
    assert_eq!(text(row, 5), "id", "the projection sort key");
    assert_eq!(number(row, 6), 1, "one live base part carries the projection");
    assert_eq!(number(row, 7), 3, "the projection covers every base row");
    assert!(number(row, 8) > 0, "the projection part has real bytes");

    assert_eq!(
        projection_files(dir.path(), &info, "p_id").len(),
        1,
        "system.projections reports the file the writer produced"
    );
}

/// ADD/MATERIALIZE/CLEAR/DROP are real, and the state survives a restart in the
/// same data directory.
#[tokio::test]
async fn projection_lifecycle_is_durable_across_restart() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    let engine = Arc::new(
        ColumnarEngine::open(root.clone(), ColumnarEngineConfig::default())
            .await
            .unwrap(),
    );
    let info = create(
        &engine,
        "CREATE TABLE durable (id UInt64, v UInt64) ENGINE = MergeTree() ORDER BY v \
         SETTINGS index_granularity = 1",
        "durable",
    )
    .await;
    insert(&engine, "durable", "(1, 1), (5, 2), (2, 3), (4, 4), (3, 5)").await;
    assert!(info.projections().is_empty());

    alter(
        &engine,
        "durable",
        "ALTER TABLE durable ADD PROJECTION by_id (SELECT id ORDER BY id)",
    )
    .await;
    assert_eq!(live(&engine, "durable").projections().len(), 1);
    assert_eq!(number(&projections(&engine).await[0], 6), 0);

    alter(&engine, "durable", "ALTER TABLE durable MATERIALIZE PROJECTION by_id").await;
    assert_eq!(number(&projections(&engine).await[0], 6), 1);
    let plan = explain(&engine, "durable", "SELECT id FROM durable WHERE id >= 4").await;
    assert!(plan.contains("projection: by_id"), "{plan}");

    // Restart on the same directory: catalog + parts are recovered.
    drop(engine);
    let engine = Arc::new(
        ColumnarEngine::open(root.clone(), ColumnarEngineConfig::default())
            .await
            .unwrap(),
    );
    assert_eq!(
        live(&engine, "durable").projections().len(),
        1,
        "the declaration survives restart"
    );
    assert_eq!(number(&projections(&engine).await[0], 6), 1);
    let plan = explain(&engine, "durable", "SELECT id FROM durable WHERE id >= 4").await;
    assert!(plan.contains("projection: by_id"), "{plan}");
    let rows = select(&engine, "durable", "SELECT id FROM durable WHERE id >= 4 ORDER BY id").await;
    assert_eq!(
        rows,
        vec![
            vec![LiteralValue::UInt(4)],
            vec![LiteralValue::UInt(5)],
        ]
    );

    // CLEAR deletes the parts but keeps the declaration; reads fall back.
    alter(&engine, "durable", "ALTER TABLE durable CLEAR PROJECTION by_id").await;
    assert_eq!(live(&engine, "durable").projections().len(), 1);
    assert_eq!(number(&projections(&engine).await[0], 6), 0);
    assert!(projection_files(&root, &live(&engine, "durable"), "by_id").is_empty());
    let plan = explain(&engine, "durable", "SELECT id FROM durable WHERE id >= 4").await;
    assert!(plan.contains("projection: none"), "{plan}");
    let rows = select(&engine, "durable", "SELECT id FROM durable WHERE id >= 4 ORDER BY id").await;
    assert_eq!(rows.len(), 2);

    // DROP removes the declaration.
    alter(&engine, "durable", "ALTER TABLE durable DROP PROJECTION by_id").await;
    assert!(live(&engine, "durable").projections().is_empty());
    assert!(projections(&engine).await.is_empty());
}

/// A base part without a materialized projection falls back to the base part, so
/// rows inserted after `MATERIALIZE` are neither lost nor duplicated.
#[tokio::test]
async fn a_part_without_a_projection_falls_back_to_the_base_part() {
    let (engine, _dir) = ch::open_engine().await;
    create(
        &engine,
        "CREATE TABLE mixed (id UInt64) ENGINE = MergeTree() ORDER BY id \
         PROJECTION by_id (SELECT id ORDER BY id) SETTINGS index_granularity = 1",
        "mixed",
    )
    .await;
    insert(&engine, "mixed", "(1), (2), (3), (4), (5)").await;
    alter(&engine, "mixed", "ALTER TABLE mixed MATERIALIZE PROJECTION by_id").await;
    insert(&engine, "mixed", "(6), (7), (8), (9), (10)").await;

    let rows = select(&engine, "mixed", "SELECT id FROM mixed WHERE id >= 1 ORDER BY id").await;
    let expected: Vec<Vec<LiteralValue>> =
        (1..=10).map(|value| vec![LiteralValue::UInt(value)]).collect();
    assert_eq!(rows, expected, "every part is read exactly once");
}

/// A projection the read path cannot consult is refused by name and leaves no
/// declaration behind.
#[tokio::test]
async fn unsupported_projections_are_refused_by_name() {
    let (engine, _dir) = ch::open_engine().await;

    let refused = [
        (
            "agg",
            "CREATE TABLE agg (id UInt64, v UInt64) ENGINE = MergeTree() ORDER BY id \
             PROJECTION p (SELECT sum(v) AS s ORDER BY s)",
        ),
        (
            "expr",
            "CREATE TABLE expr (id UInt64) ENGINE = MergeTree() ORDER BY id \
             PROJECTION p (SELECT id + 1 AS x ORDER BY x)",
        ),
        (
            "wild",
            "CREATE TABLE wild (id UInt64) ENGINE = MergeTree() ORDER BY id \
             PROJECTION p (SELECT * ORDER BY id)",
        ),
    ];
    for (table, sql) in refused {
        let error = ch::plan_for(sql, &ch::stub(table), "default", "default").unwrap_err();
        assert_eq!(error.code, NOT_IMPLEMENTED, "{sql}: {error}");
        assert!(
            error.message.to_ascii_uppercase().contains("PROJECTION"),
            "{sql} must name the clause: {}",
            error.message
        );
    }

    // A selected column set that cannot answer the projection ORDER BY is a bad
    // argument, still naming the projection.
    let error = ch::plan_for(
        "CREATE TABLE narrow (id UInt64, v UInt64) ENGINE = MergeTree() ORDER BY id \
         PROJECTION p (SELECT v ORDER BY id)",
        &ch::stub("narrow"),
        "default",
        "default",
    )
    .unwrap_err();
    assert_eq!(error.code, BAD_ARGUMENTS, "{error}");
    assert!(
        error.message.to_ascii_uppercase().contains("PROJECTION"),
        "{error}"
    );

    let error = ch::plan_for(
        "CREATE TABLE dup (id UInt64) ENGINE = MergeTree() ORDER BY id \
         PROJECTION p (SELECT id, id ORDER BY id)",
        &ch::stub("dup"),
        "default",
        "default",
    )
    .unwrap_err();
    assert_eq!(error.code, BAD_ARGUMENTS, "{error}");

    // A non-MergeTree engine has no per-part projection storage.
    let error = ch::plan_for(
        "CREATE TABLE mem (id UInt64) ENGINE = Memory() \
         PROJECTION p (SELECT id ORDER BY id)",
        &ch::stub("mem"),
        "default",
        "default",
    )
    .unwrap_err();
    assert_eq!(error.code, NOT_IMPLEMENTED, "{error}");
    assert!(error.message.to_ascii_uppercase().contains("PROJECTION"));

    assert!(
        ch::catalog_tables(&engine, "default").is_empty(),
        "every refused inline projection created no table"
    );

    // `MODIFY`/`REMOVE PROJECTION` have no product form and stay refused.
    let info = create(
        &engine,
        "CREATE TABLE live (id UInt64) ENGINE = MergeTree() ORDER BY id",
        "live",
    )
    .await;
    for sql in [
        "ALTER TABLE live MODIFY PROJECTION p (SELECT id ORDER BY id)",
        "ALTER TABLE live REMOVE PROJECTION p",
    ] {
        let error = ch::plan_for(sql, &info, "default", "default").unwrap_err();
        assert_eq!(error.code, NOT_IMPLEMENTED, "{sql}: {error}");
        assert!(error.message.to_ascii_uppercase().contains("PROJECTION"));
    }
    assert!(live(&engine, "live").projections().is_empty());
}
