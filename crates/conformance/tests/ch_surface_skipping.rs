//! `025` T199 gate: data-skipping indexes are stored as part metadata and the
//! read path **consults** them.
//!
//! `CREATE INDEX … ON t (column) TYPE … GRANULARITY n` declares an index. Every
//! live part gets its `.sidx` sidecar built under the one admission/scheduler
//! (`FR-CH-238/241`), a new part builds it on insert, and `system.databases`
//! reports the real per-part footprint. A query with an equality predicate on the
//! indexed column proves an absent value from the index (`granules_read = 0`)
//! while a present value still reads its granule and returns its row. A type the
//! read path does not consult is refused by name (`48`) and nothing is declared:
//! there is no stored-but-ignored index.
//!
//! `FR-CH-083`, `FR-CH-238`, `FR-CH-241`.

#![cfg(feature = "ch-surface")]

mod support;

use support::ch;

use std::sync::Arc;

use spacestorage_columnar::engine::{ColumnarEngine, ColumnarEngineConfig};
use spacestorage_columnar::system;
use spacestorage_query::capability::ColumnarResult;
use spacestorage_query::columnar_ir::{ColumnarTableInfo, SystemTable};
use spacestorage_query::relational::LiteralValue;
use spacestorage_query::{CancelToken, ExecError};

fn live_descriptor(engine: &Arc<ColumnarEngine>, table: &str) -> ColumnarTableInfo {
    engine
        .catalog()
        .lookup("default", Some("default"), table)
        .unwrap()
}

async fn create(engine: &Arc<ColumnarEngine>, sql: &str, name: &str) {
    let plan = ch::plan_for(sql, &ch::stub(name), "default", "default").unwrap();
    ch::run(engine, plan).await.unwrap();
}

async fn insert(engine: &Arc<ColumnarEngine>, table: &str, sql: &str) {
    let descriptor = live_descriptor(engine, table);
    let plan = ch::plan_for(sql, &descriptor, "default", "default").unwrap();
    ch::run(engine, plan).await.unwrap();
}

async fn create_index(
    engine: &Arc<ColumnarEngine>,
    sql: &str,
    table: &str,
) -> Result<ColumnarResult, ExecError> {
    let descriptor = live_descriptor(engine, table);
    let plan = ch::plan_for(sql, &descriptor, "default", "default").unwrap();
    ch::run(engine, plan).await
}

async fn select(engine: &Arc<ColumnarEngine>, table: &str, sql: &str) -> ColumnarResult {
    let descriptor = live_descriptor(engine, table);
    let plan = ch::plan_for(sql, &descriptor, "default", "default").unwrap();
    ch::run(engine, plan).await.unwrap()
}

async fn skipping_indices(engine: &Arc<ColumnarEngine>) -> Vec<Vec<LiteralValue>> {
    let descriptor = system::descriptor(SystemTable::DataSkippingIndices);
    let plan = ch::plan_for(
        "SELECT database, table, name, type, column, granularity, parts, bytes \
         FROM system.data_skipping_indices",
        &descriptor,
        "default",
        "system",
    )
    .unwrap();
    let result = ch::run(engine, plan).await.unwrap();
    ch::result_rows(&result)
}

fn text(row: &[LiteralValue], position: usize) -> &str {
    match row.get(position) {
        Some(LiteralValue::String(value)) => value,
        other => panic!("cell {position} is not a String: {other:?}"),
    }
}

fn number(row: &[LiteralValue], position: usize) -> u64 {
    match row.get(position) {
        Some(LiteralValue::UInt(value)) => *value,
        Some(LiteralValue::Int(value)) => *value as u64,
        Some(LiteralValue::Float(value)) => *value as u64,
        other => panic!("cell {position} is not numeric: {other:?}"),
    }
}

/// A type the read path does not consult is a `48` naming the type, and the
/// refusal happens before any state change: the catalog declares no index.
#[tokio::test]
async fn an_unconsulted_type_is_refused_by_name_and_nothing_is_declared() {
    let (engine, _dir) = ch::open_engine().await;
    create(
        &engine,
        "CREATE TABLE u (id UInt64, s String) ENGINE = MergeTree() ORDER BY id",
        "u",
    )
    .await;
    insert(&engine, "u", "INSERT INTO u VALUES (1, 'a'), (2, 'b')").await;

    let error = create_index(
        &engine,
        "CREATE INDEX bad ON u (s) TYPE hyperspace GRANULARITY 1",
        "u",
    )
    .await
    .unwrap_err();
    let message = format!("{error}");
    assert!(
        message.contains("clickhouse_code=48"),
        "an unconsulted index type is 48: {message}"
    );
    assert!(
        message.contains("hyperspace"),
        "the refusal names the type: {message}"
    );

    assert!(
        live_descriptor(&engine, "u").skip_indexes().is_empty(),
        "a refused CREATE INDEX must not declare anything"
    );
    assert!(
        skipping_indices(&engine).await.is_empty(),
        "a refused index has no system row"
    );
}

/// A text index on a non-string column would build an empty filter and prune
/// every probe. It is refused at declaration, never stored.
#[tokio::test]
async fn a_text_index_on_a_non_string_column_is_refused() {
    let (engine, _dir) = ch::open_engine().await;
    create(
        &engine,
        "CREATE TABLE nums (id UInt64) ENGINE = MergeTree() ORDER BY id",
        "nums",
    )
    .await;
    insert(&engine, "nums", "INSERT INTO nums VALUES (1), (2)").await;

    for index_type in ["tokenbf_v1(1024, 2, 0)", "ngrambf_v1(3, 1024, 2, 0)"] {
        let error = create_index(
            &engine,
            &format!("CREATE INDEX bad_text ON nums (id) TYPE {index_type} GRANULARITY 1"),
            "nums",
        )
        .await
        .unwrap_err();
        let message = format!("{error}");
        assert!(
            message.contains("clickhouse_code=48"),
            "{index_type} on UInt64 is refused: {message}"
        );
        assert!(
            message.contains("String"),
            "{index_type} names the required type: {message}"
        );
    }
    assert!(
        live_descriptor(&engine, "nums").skip_indexes().is_empty(),
        "a refused text index is not declared"
    );
}

/// A declared index is durable catalog state and `system.data_skipping_indices`
/// reports the real parts and bytes the parts carry, not a placeholder row.
#[tokio::test]
async fn a_declared_index_is_listed_with_real_part_metadata() {
    let (engine, _dir) = ch::open_engine().await;
    create(
        &engine,
        "CREATE TABLE listed (id UInt64, s String) ENGINE = MergeTree() ORDER BY id",
        "listed",
    )
    .await;
    insert(
        &engine,
        "listed",
        "INSERT INTO listed VALUES (1, 'alpha'), (2, 'beta')",
    )
    .await;

    create_index(
        &engine,
        "CREATE INDEX idx_set ON listed (s) TYPE set(100) GRANULARITY 1",
        "listed",
    )
    .await
    .unwrap();

    let rows = skipping_indices(&engine).await;
    assert_eq!(rows.len(), 1, "one declared index, one row: {rows:?}");
    let row = &rows[0];
    assert_eq!(text(row, 0), "default");
    assert_eq!(text(row, 1), "listed");
    assert_eq!(text(row, 2), "idx_set");
    assert_eq!(text(row, 3), "set(100)", "the canonical declared type");
    assert_eq!(text(row, 4), "s", "the indexed column");
    assert_eq!(number(row, 5), 1, "GRANULARITY 1");
    assert_eq!(number(row, 6), 1, "the one live part carries the index");
    assert!(
        number(row, 7) > 0,
        "the sidecar has real bytes: {row:?}"
    );
}

/// Every consulted type proves an absent equality from the part metadata (zero
/// granules read) and never hides a value the part holds.
#[tokio::test]
async fn every_consulted_type_prunes_an_absent_equality_and_never_a_present_one() {
    struct Case {
        name: &'static str,
        index_type: &'static str,
        rows: &'static str,
        absent: &'static str,
        present: &'static str,
    }

    let cases = [
        Case {
            name: "i_minmax",
            index_type: "minmax",
            rows: "(1, 'aaa'), (2, 'bbb')",
            absent: "zzz",
            present: "aaa",
        },
        Case {
            name: "i_set",
            index_type: "set(100)",
            rows: "(1, 'aaa'), (2, 'bbb')",
            absent: "mmm",
            present: "bbb",
        },
        Case {
            name: "i_bloom",
            index_type: "bloom_filter(0.01)",
            rows: "(1, 'aaa'), (2, 'bbb')",
            absent: "mmm",
            present: "bbb",
        },
        Case {
            name: "i_token",
            index_type: "tokenbf_v1(1024, 2, 0)",
            rows: "(1, 'hello world'), (2, 'good bye')",
            absent: "absenttoken",
            present: "hello world",
        },
        Case {
            name: "i_ngram",
            index_type: "ngrambf_v1(3, 1024, 2, 0)",
            rows: "(1, 'abcdef'), (2, 'ghijkl')",
            absent: "zzzzzz",
            present: "abcdef",
        },
    ];

    let (engine, _dir) = ch::open_engine().await;
    for case in cases {
        let table = case.name;
        create(
            &engine,
            &format!(
                "CREATE TABLE {table} (id UInt64, s String) ENGINE = MergeTree() ORDER BY id"
            ),
            table,
        )
        .await;
        insert(
            &engine,
            table,
            &format!("INSERT INTO {table} VALUES {}", case.rows),
        )
        .await;
        create_index(
            &engine,
            &format!(
                "CREATE INDEX {} ON {table} (s) TYPE {} GRANULARITY 1",
                case.name, case.index_type
            ),
            table,
        )
        .await
        .unwrap_or_else(|error| panic!("{}: {error}", case.index_type));

        let absent = select(
            &engine,
            table,
            &format!("SELECT s FROM {table} WHERE s = '{}'", case.absent),
        )
        .await;
        assert_eq!(
            absent.rows, 0,
            "{}: the filter yields no row for an absent value",
            case.index_type
        );
        assert_eq!(
            absent.counters.granules_read, 0,
            "{}: the index proves the value absent, no granule is read",
            case.index_type
        );

        let present = select(
            &engine,
            table,
            &format!("SELECT s FROM {table} WHERE s = '{}'", case.present),
        )
        .await;
        assert!(
            present.counters.granules_read >= 1,
            "{}: a present value is never pruned by the index",
            case.index_type
        );
        assert_eq!(present.rows, 1, "{}: the row is returned", case.index_type);
        let rows = ch::result_rows(&present);
        assert_eq!(text(&rows[0], 0), case.present, "{}", case.index_type);
    }
}

/// The declaration and the sidecars survive a restart, and a part written after
/// the declaration carries the index too.
#[tokio::test]
async fn an_index_survives_a_restart_and_a_later_insert() {
    let dir = tempfile::tempdir().unwrap();
    let engine = ColumnarEngine::open(dir.path().to_path_buf(), ColumnarEngineConfig::default())
        .await
        .unwrap();
    create(
        &engine,
        "CREATE TABLE durable (id UInt64, s String) ENGINE = MergeTree() ORDER BY id",
        "durable",
    )
    .await;
    insert(&engine, "durable", "INSERT INTO durable VALUES (1, 'keep'), (2, 'other')").await;
    create_index(
        &engine,
        "CREATE INDEX i_durable ON durable (s) TYPE set(100) GRANULARITY 1",
        "durable",
    )
    .await
    .unwrap();

    drop(engine);
    let engine = ColumnarEngine::open(dir.path().to_path_buf(), ColumnarEngineConfig::default())
        .await
        .unwrap();

    // The declaration is restored and the pre-restart part keeps its sidecar.
    let rows = skipping_indices(&engine).await;
    assert_eq!(rows.len(), 1, "the declaration survives a restart: {rows:?}");
    assert_eq!(number(&rows[0], 6), 1, "the restored part carries the index");

    let absent = select(&engine, "durable", "SELECT s FROM durable WHERE s = 'missing'").await;
    assert_eq!(absent.counters.granules_read, 0, "restart keeps the sidecar");
    assert_eq!(absent.rows, 0);

    // A part written after the restart builds the index from the declaration.
    insert(&engine, "durable", "INSERT INTO durable VALUES (3, 'later')").await;
    let later = select(&engine, "durable", "SELECT s FROM durable WHERE s = 'later'").await;
    assert_eq!(later.rows, 1, "a later part is indexed and returns its row");
    assert!(later.counters.granules_read >= 1);

    let absent_after = select(&engine, "durable", "SELECT s FROM durable WHERE s = 'nowhere'").await;
    assert_eq!(
        absent_after.counters.granules_read, 0,
        "both parts prove the value absent"
    );
}

/// A second declaration with the same name is `57`; `IF NOT EXISTS` is
/// idempotent and keeps the first definition.
#[tokio::test]
async fn a_duplicate_index_name_is_refused_and_if_not_exists_is_idempotent() {
    let (engine, _dir) = ch::open_engine().await;
    create(
        &engine,
        "CREATE TABLE dup (id UInt64, s String) ENGINE = MergeTree() ORDER BY id",
        "dup",
    )
    .await;
    insert(&engine, "dup", "INSERT INTO dup VALUES (1, 'a')").await;
    create_index(
        &engine,
        "CREATE INDEX i_dup ON dup (s) TYPE set(10) GRANULARITY 1",
        "dup",
    )
    .await
    .unwrap();

    let error = create_index(
        &engine,
        "CREATE INDEX i_dup ON dup (s) TYPE minmax GRANULARITY 1",
        "dup",
    )
    .await
    .unwrap_err();
    let message = format!("{error}");
    assert!(
        message.contains("clickhouse_code=57"),
        "a duplicate index name is 57: {message}"
    );
    assert!(message.contains("i_dup"), "the refusal names the index: {message}");

    create_index(
        &engine,
        "CREATE INDEX IF NOT EXISTS i_dup ON dup (s) TYPE minmax GRANULARITY 1",
        "dup",
    )
    .await
    .unwrap();
    let rows = skipping_indices(&engine).await;
    assert_eq!(rows.len(), 1, "still one declaration: {rows:?}");
    assert_eq!(text(&rows[0], 3), "set(10)", "the first definition is kept");
}

/// A tenant never sees another tenant's index in `system.data_skipping_indices`.
#[tokio::test]
async fn a_declared_index_is_filtered_per_tenant() {
    let (engine, _dir) = ch::open_engine().await;
    create(
        &engine,
        "CREATE TABLE mine (id UInt64, s String) ENGINE = MergeTree() ORDER BY id",
        "mine",
    )
    .await;
    insert(&engine, "mine", "INSERT INTO mine VALUES (1, 'a')").await;
    create_index(
        &engine,
        "CREATE INDEX i_mine ON mine (s) TYPE minmax GRANULARITY 1",
        "mine",
    )
    .await
    .unwrap();

    let descriptor = system::descriptor(SystemTable::DataSkippingIndices);
    let plan = ch::plan_for(
        "SELECT name FROM system.data_skipping_indices",
        &descriptor,
        "other",
        "system",
    )
    .unwrap();
    let result = engine
        .execute_relational("other", plan, CancelToken::new())
        .await
        .unwrap();
    assert!(
        ch::result_rows(&result).is_empty(),
        "another tenant's index is not visible"
    );
}
