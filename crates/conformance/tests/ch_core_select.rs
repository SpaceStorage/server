//! `025` T083: the W1 `SELECT` front end over stored parts.
//!
//! Each test creates a real table, inserts through the same front end, and
//! reads through `ColumnarEngine::execute_relational`; there is no second
//! executor or hand-built part.

mod support;

use support::ch;

use spacestorage_query::columnar_ir::ColumnarTableInfo;
use spacestorage_query::relational::{LiteralValue, RelationalPlan};
use spacestorage_types::ValueDomain;

fn plan(sql: &str, descriptor: &ColumnarTableInfo) -> RelationalPlan {
    ch::plan_for(sql, descriptor, "default", "default").unwrap()
}

async fn create(
    engine: &spacestorage_columnar::engine::ColumnarEngine,
    sql: &str,
) -> ColumnarTableInfo {
    ch::run(engine, plan(sql, &ch::stub("t"))).await.unwrap();
    engine
        .catalog()
        .lookup("default", Some("default"), "t")
        .unwrap()
}

async fn insert(
    engine: &spacestorage_columnar::engine::ColumnarEngine,
    descriptor: &ColumnarTableInfo,
    sql: &str,
) {
    ch::run(engine, plan(sql, descriptor)).await.unwrap();
}

async fn select(
    engine: &spacestorage_columnar::engine::ColumnarEngine,
    descriptor: &ColumnarTableInfo,
    sql: &str,
) -> spacestorage_query::capability::ColumnarResult {
    ch::run(engine, plan(sql, descriptor)).await.unwrap()
}

fn ints(values: &[u64]) -> Vec<LiteralValue> {
    values.iter().copied().map(LiteralValue::UInt).collect()
}

/// T083: projection keeps the SELECT order, aliases rename the schema entry,
/// and a column may be selected twice under different names.
#[tokio::test]
async fn select_projection_order_and_aliases() {
    let (engine, _dir) = ch::open_engine().await;
    let descriptor = create(
        &engine,
        "CREATE TABLE t (id UInt64, s String, f Float64) ENGINE = MergeTree() ORDER BY id",
    )
    .await;
    insert(
        &engine,
        &descriptor,
        "INSERT INTO t VALUES (1, 'c', 1.5), (2, 'b', 2.5), (3, 'a', 3.5)",
    )
    .await;

    let result = select(&engine, &descriptor, "SELECT s, id AS x, s AS y FROM t ORDER BY id").await;
    let columns = ch::result_columns(&result);
    assert_eq!(
        columns
            .iter()
            .map(|(name, domain, _)| (name.as_str(), domain.clone()))
            .collect::<Vec<_>>(),
        vec![
            ("s", ValueDomain::Utf8),
            ("x", ValueDomain::Uint64),
            ("y", ValueDomain::Utf8),
        ]
    );
    assert_eq!(
        ch::result_rows(&result),
        vec![
            vec![
                LiteralValue::String("c".into()),
                LiteralValue::UInt(1),
                LiteralValue::String("c".into()),
            ],
            vec![
                LiteralValue::String("b".into()),
                LiteralValue::UInt(2),
                LiteralValue::String("b".into()),
            ],
            vec![
                LiteralValue::String("a".into()),
                LiteralValue::UInt(3),
                LiteralValue::String("a".into()),
            ],
        ]
    );
}

/// T083: typed comparisons, AND/OR, BETWEEN (inclusive) and IN all evaluate
/// without coercing types.
#[tokio::test]
async fn where_comparisons_and_boolean_and_between_and_in() {
    let (engine, _dir) = ch::open_engine().await;
    let descriptor = create(
        &engine,
        "CREATE TABLE t (id UInt64, s String) ENGINE = MergeTree() ORDER BY id",
    )
    .await;
    insert(
        &engine,
        &descriptor,
        "INSERT INTO t VALUES (1, 'a'), (2, 'b'), (3, 'c'), (4, 'd'), (5, 'e'), (6, 'f')",
    )
    .await;

    let rows = ch::result_rows(
        &select(
            &engine,
            &descriptor,
            "SELECT id FROM t WHERE id > 2 AND id < 5 ORDER BY id",
        )
        .await,
    );
    assert_eq!(rows, vec![vec![LiteralValue::UInt(3)], vec![LiteralValue::UInt(4)]]);

    let rows = ch::result_rows(
        &select(
            &engine,
            &descriptor,
            "SELECT id FROM t WHERE id = 1 OR id = 6 ORDER BY id",
        )
        .await,
    );
    assert_eq!(rows, vec![vec![LiteralValue::UInt(1)], vec![LiteralValue::UInt(6)]]);

    let rows = ch::result_rows(
        &select(
            &engine,
            &descriptor,
            "SELECT id FROM t WHERE id BETWEEN 2 AND 4 ORDER BY id",
        )
        .await,
    );
    assert_eq!(
        rows,
        vec![
            vec![LiteralValue::UInt(2)],
            vec![LiteralValue::UInt(3)],
            vec![LiteralValue::UInt(4)],
        ]
    );

    let rows = ch::result_rows(
        &select(
            &engine,
            &descriptor,
            "SELECT id FROM t WHERE id IN (1, 4, 6) ORDER BY id",
        )
        .await,
    );
    assert_eq!(
        rows,
        vec![
            vec![LiteralValue::UInt(1)],
            vec![LiteralValue::UInt(4)],
            vec![LiteralValue::UInt(6)],
        ]
    );

    // A non-key typed string predicate uses the same equality path.
    let rows = ch::result_rows(
        &select(&engine, &descriptor, "SELECT id FROM t WHERE s = 'b' ORDER BY id").await,
    );
    assert_eq!(rows, vec![vec![LiteralValue::UInt(2)]]);

    let rows = ch::result_rows(
        &select(&engine, &descriptor, "SELECT id FROM t WHERE s >= 'e' ORDER BY id").await,
    );
    assert_eq!(rows, vec![vec![LiteralValue::UInt(5)], vec![LiteralValue::UInt(6)]]);
}

/// T083: ORDER BY asc/desc, and floats order by `total_cmp` (`-0.0` sorts
/// before `+0.0`), not by a lossy partial comparison.
#[tokio::test]
async fn order_by_asc_desc_and_float64_total_cmp() {
    let (engine, _dir) = ch::open_engine().await;
    let descriptor = create(
        &engine,
        "CREATE TABLE t (id UInt64, f Float64) ENGINE = MergeTree() ORDER BY id",
    )
    .await;
    insert(
        &engine,
        &descriptor,
        "INSERT INTO t VALUES (1, 3.5), (2, -0.0), (3, 0.0), (4, -2.5)",
    )
    .await;

    let rows = ch::result_rows(&select(&engine, &descriptor, "SELECT id FROM t ORDER BY id").await);
    assert_eq!(rows, vec![ints(&[1]), ints(&[2]), ints(&[3]), ints(&[4])]);

    let rows = ch::result_rows(
        &select(&engine, &descriptor, "SELECT id FROM t ORDER BY id DESC").await,
    );
    assert_eq!(rows, vec![ints(&[4]), ints(&[3]), ints(&[2]), ints(&[1])]);

    let ascending = ch::result_rows(&select(&engine, &descriptor, "SELECT id, f FROM t ORDER BY f").await);
    let ids: Vec<u64> = ascending
        .iter()
        .map(|row| match row[0] {
            LiteralValue::UInt(value) => value,
            ref other => panic!("unexpected id {other:?}"),
        })
        .collect();
    assert_eq!(ids, vec![4, 2, 3, 1], "total_cmp: -2.5, -0.0, +0.0, 3.5");
    // The sign bit proves the encoder/decoder did not normalise -0.0.
    match ascending[1][1] {
        LiteralValue::Float(value) => {
            assert_eq!(value.to_bits(), (-0.0f64).to_bits(), "-0.0 keeps its sign");
        }
        ref other => panic!("unexpected float {other:?}"),
    }
    match ascending[2][1] {
        LiteralValue::Float(value) => assert_eq!(value.to_bits(), 0.0f64.to_bits()),
        ref other => panic!("unexpected float {other:?}"),
    }

    let descending =
        ch::result_rows(&select(&engine, &descriptor, "SELECT id, f FROM t ORDER BY f DESC").await);
    let ids: Vec<u64> = descending
        .iter()
        .map(|row| match row[0] {
            LiteralValue::UInt(value) => value,
            ref other => panic!("unexpected id {other:?}"),
        })
        .collect();
    assert_eq!(ids, vec![1, 3, 2, 4]);
}

/// T083: LIMIT/OFFSET keep the requested window, and an empty match still has
/// the projected schema.
#[tokio::test]
async fn limit_offset_and_empty_result() {
    let (engine, _dir) = ch::open_engine().await;
    let descriptor = create(
        &engine,
        "CREATE TABLE t (id UInt64) ENGINE = MergeTree() ORDER BY id",
    )
    .await;
    insert(&engine, &descriptor, "INSERT INTO t VALUES (1), (2), (3), (4), (5)").await;

    let rows = ch::result_rows(
        &select(&engine, &descriptor, "SELECT id FROM t ORDER BY id LIMIT 2").await,
    );
    assert_eq!(rows, vec![ints(&[1]), ints(&[2])]);

    let rows = ch::result_rows(
        &select(
            &engine,
            &descriptor,
            "SELECT id FROM t ORDER BY id LIMIT 2 OFFSET 2",
        )
        .await,
    );
    assert_eq!(rows, vec![ints(&[3]), ints(&[4])]);

    let rows = ch::result_rows(
        &select(
            &engine,
            &descriptor,
            "SELECT id FROM t ORDER BY id LIMIT 10 OFFSET 4",
        )
        .await,
    );
    assert_eq!(rows, vec![ints(&[5])]);

    let empty = select(&engine, &descriptor, "SELECT id FROM t WHERE id > 100").await;
    assert_eq!(empty.rows, 0);
    // T239: one zero-row batch that still carries the schema column, never an
    // empty batch vector (a Native header block needs the shape).
    assert_eq!(empty.batches.len(), 1);
    assert_eq!(empty.batches[0].rows, 0);
    assert_eq!(empty.batches[0].columns.len(), 1);
    assert!(empty.batches[0].columns[0].plain.is_empty());
    let columns = ch::result_columns(&empty);
    assert_eq!(columns.len(), 1);
    assert_eq!(columns[0].0, "id");
    assert_eq!(columns[0].1, ValueDomain::Uint64);
    assert!(columns[0].2.is_empty());
}

/// T083: a filter on a non-key column reads every part/granule; the same shape
/// on the key column prunes. This is the counter proof, not a row-count guess.
#[tokio::test]
async fn filter_on_a_non_key_column_does_not_prune() {
    let (engine, _dir) = ch::open_engine().await;
    let descriptor = create(
        &engine,
        "CREATE TABLE t (id UInt64, s String) ENGINE = MergeTree() ORDER BY id",
    )
    .await;
    // Three statements → three durable parts, one granule each at the default
    // granularity for two rows.
    for sql in [
        "INSERT INTO t VALUES (1, 'x'), (2, 'y')",
        "INSERT INTO t VALUES (3, 'z'), (4, 'w')",
        "INSERT INTO t VALUES (5, 'v'), (6, 'u')",
    ] {
        insert(&engine, &descriptor, sql).await;
    }

    let non_key = select(&engine, &descriptor, "SELECT id FROM t WHERE s = 'nope'").await;
    assert_eq!(non_key.counters.parts_read, 3, "no part may be skipped");
    assert_eq!(non_key.counters.granules_read, 3);
    assert_eq!(non_key.rows, 0);

    let key = select(&engine, &descriptor, "SELECT id FROM t WHERE id = 3").await;
    assert_eq!(key.counters.parts_read, 1, "the key range prunes to one part");
    assert_eq!(ch::result_rows(&key), vec![ints(&[3])]);
    assert!(
        key.counters.granules_read <= non_key.counters.granules_read,
        "pruning reads no more granules than a full scan"
    );
}

/// T083: the result schema carries the ClickHouse spelling of every W1 domain.
#[tokio::test]
async fn result_type_names_match_clickhouse_spelling() {
    let (engine, _dir) = ch::open_engine().await;
    let descriptor = create(
        &engine,
        "CREATE TABLE t (id UInt64, d Date, s String, i8 Int8, i16 Int16, i32 Int32, \
         i64 Int64, u8 UInt8, u16 UInt16, u32 UInt32, f Float64, dt DateTime, fixed FixedString(4)) \
         ENGINE = MergeTree() ORDER BY id",
    )
    .await;
    insert(
        &engine,
        &descriptor,
        "INSERT INTO t VALUES (1, '2026-01-02', 'hello', -8, -1600, -32000, -64000, \
         8, 1600, 32000, 1.5, '2026-01-02 03:04:05', 'abcd')",
    )
    .await;

    let result = select(
        &engine,
        &descriptor,
        "SELECT id, d, s, i8, i16, i32, i64, u8, u16, u32, f, dt, fixed FROM t",
    )
    .await;
    let names: Vec<&str> = result.schema.iter().map(|meta| meta.name.as_str()).collect();
    assert_eq!(
        names,
        vec![
            "id", "d", "s", "i8", "i16", "i32", "i64", "u8", "u16", "u32", "f", "dt", "fixed",
        ]
    );
    let types: Vec<String> = result
        .schema
        .iter()
        .map(spacestorage_columnar::format::type_name)
        .collect();
    assert_eq!(
        types,
        vec![
            "UInt64",
            "Date",
            "String",
            "Int8",
            "Int16",
            "Int32",
            "Int64",
            "UInt8",
            "UInt16",
            "UInt32",
            "Float64",
            "DateTime",
            "FixedString(4)",
        ]
    );
    assert_eq!(ch::result_rows(&result).len(), 1);
}
