//! `025` T168 gate: `AggregateFunction` and `SimpleAggregateFunction` state
//! columns (`FR-CH-054`) are storable, mergeable and readable by the matching
//! aggregate function; a mismatched function is refused by name.

mod support;

use support::ch;

use spacestorage_query::capability::ColumnarResult;
use spacestorage_query::columnar_ir::ColumnarTableInfo;
use spacestorage_query::relational::LiteralValue;

async fn create_named(
    engine: &spacestorage_columnar::engine::ColumnarEngine,
    name: &str,
    sql: &str,
) -> ColumnarTableInfo {
    ch::run(
        engine,
        ch::plan_for(sql, &ch::stub(name), "default", "default").unwrap(),
    )
    .await
    .unwrap();
    engine
        .catalog()
        .lookup("default", Some("default"), name)
        .unwrap()
}

async fn run_tables(
    engine: &spacestorage_columnar::engine::ColumnarEngine,
    tables: &[ColumnarTableInfo],
    sql: &str,
) -> ColumnarResult {
    ch::run(
        engine,
        ch::plan_for_tables(sql, tables, "default", "default").unwrap(),
    )
    .await
    .unwrap()
}

async fn run_one(
    engine: &spacestorage_columnar::engine::ColumnarEngine,
    table: &ColumnarTableInfo,
    sql: &str,
) -> ColumnarResult {
    ch::run(
        engine,
        ch::plan_for(sql, table, "default", "default").unwrap(),
    )
    .await
    .unwrap()
}

const STATE_DDL: &str = "CREATE TABLE t (\
    id UInt64, \
    s AggregateFunction(sum, UInt64), \
    a AggregateFunction(avg, UInt64), \
    c AggregateFunction(count), \
    sa SimpleAggregateFunction(sum, UInt64), \
    smin SimpleAggregateFunction(min, UInt64)\
) ENGINE = AggregatingMergeTree() ORDER BY id";

const SOURCE_DDL: &str = "CREATE TABLE src (id UInt64, v UInt64) ENGINE = MergeTree() ORDER BY id";

/// Insert plain source rows, then build aggregate states from them into the
/// state table. The source is a different table, resolved by the multi-table
/// binder exactly as the handler resolves an `INSERT ... SELECT`.
async fn seed(
    engine: &spacestorage_columnar::engine::ColumnarEngine,
    t: &ColumnarTableInfo,
    src: &ColumnarTableInfo,
) {
    run_tables(
        engine,
        &[t.clone(), src.clone()],
        "INSERT INTO src VALUES (1, 10), (1, 20), (2, 5)",
    )
    .await;
    run_tables(
        engine,
        &[t.clone(), src.clone()],
        "INSERT INTO t SELECT id, sumState(v), avgState(v), countState(), sum(v), min(v) \
         FROM src GROUP BY id",
    )
    .await;
}

/// T168/FR-CH-054: `DESCRIBE` and `system.columns` spell both state types
/// exactly, including the base function and its argument types.
#[tokio::test]
async fn state_types_spell_exactly() {
    let (engine, _dir) = ch::open_engine().await;
    let test = create_named(&engine, "t", STATE_DDL).await;
    let expected = [
        ("id", "UInt64"),
        ("s", "AggregateFunction(sum, UInt64)"),
        ("a", "AggregateFunction(avg, UInt64)"),
        ("c", "AggregateFunction(count)"),
        ("sa", "SimpleAggregateFunction(sum, UInt64)"),
        ("smin", "SimpleAggregateFunction(min, UInt64)"),
    ];
    let rows = ch::result_rows(&run_one(&engine, &test, "DESCRIBE t").await);
    for (position, (name, ty)) in expected.iter().enumerate() {
        assert_eq!(rows[position][0], LiteralValue::String((*name).into()));
        assert_eq!(rows[position][1], LiteralValue::String((*ty).into()));
    }
}

/// T168/FR-CH-054: a state column stores the versioned state literal, and the
/// matching `-Merge` / `finalizeAggregation` reads it; a mismatch or a
/// non-state argument is a named `48`.
#[tokio::test]
async fn states_store_merge_and_finalize() {
    let (engine, _dir) = ch::open_engine().await;
    let test = create_named(&engine, "t", STATE_DDL).await;
    let src = create_named(&engine, "src", SOURCE_DDL).await;
    seed(&engine, &test, &src).await;

    let raw = run_one(&engine, &test, "SELECT id, s, a, c FROM t ORDER BY id").await;
    let rows = ch::result_rows(&raw);
    assert_eq!(
        rows[0][1],
        LiteralValue::AggregateState {
            function: "sum".into(),
            version: spacestorage_types::AGGREGATE_STATE_CODEC_VERSION,
            values: vec![LiteralValue::UInt(30)],
        }
    );
    assert_eq!(
        rows[0][2],
        LiteralValue::AggregateState {
            function: "avg".into(),
            version: spacestorage_types::AGGREGATE_STATE_CODEC_VERSION,
            values: vec![LiteralValue::Float(30.0), LiteralValue::UInt(2)],
        }
    );
    assert_eq!(
        rows[0][3],
        LiteralValue::AggregateState {
            function: "count".into(),
            version: spacestorage_types::AGGREGATE_STATE_CODEC_VERSION,
            values: vec![LiteralValue::UInt(2)],
        }
    );

    let merged = run_one(
        &engine,
        &test,
        "SELECT id, sumMerge(s), avgMerge(a), countMerge(c), finalizeAggregation(s), \
         sum(sa), min(smin) FROM t GROUP BY id ORDER BY id",
    )
    .await;
    assert_eq!(
        ch::result_rows(&merged),
        vec![
            vec![
                LiteralValue::UInt(1),
                LiteralValue::UInt(30),
                LiteralValue::Float(15.0),
                LiteralValue::UInt(2),
                LiteralValue::UInt(30),
                LiteralValue::UInt(30),
                LiteralValue::UInt(10),
            ],
            vec![
                LiteralValue::UInt(2),
                LiteralValue::UInt(5),
                LiteralValue::Float(5.0),
                LiteralValue::UInt(1),
                LiteralValue::UInt(5),
                LiteralValue::UInt(5),
                LiteralValue::UInt(5),
            ],
        ]
    );

    for (sql, needle) in [
        ("SELECT avgMerge(s) FROM t", "sum"),
        ("SELECT sumMerge(v) FROM src", "UInt64"),
    ] {
        let error = ch::plan_for_tables(sql, &[test.clone(), src.clone()], "default", "default")
            .unwrap_err();
        assert_eq!(error.code, 48, "{sql}: {error}");
        assert!(
            error.message.contains(needle),
            "{sql}: {:?} does not name {needle}",
            error.message
        );
    }
}

/// T168/FR-CH-054: `AggregatingMergeTree` merges `AggregateFunction` states and
/// `SimpleAggregateFunction` values, and a reopened engine reads the merged
/// states and their `-Merge` results.
#[tokio::test]
async fn aggregating_merge_and_restart_survive() {
    let (engine, dir) = ch::open_engine().await;
    let test = create_named(&engine, "t", STATE_DDL).await;
    let src = create_named(&engine, "src", SOURCE_DDL).await;
    seed(&engine, &test, &src).await;
    // A second identical batch gives every key two rows for the engine to merge.
    run_tables(
        &engine,
        &[test.clone(), src.clone()],
        "INSERT INTO t SELECT id, sumState(v), avgState(v), countState(), sum(v), min(v) \
         FROM src GROUP BY id",
    )
    .await;

    let _ = engine.merge_once("default", "t").await.unwrap();
    let merged = run_one(
        &engine,
        &test,
        "SELECT id, sumMerge(s), avgMerge(a), countMerge(c), sum(sa), min(smin) \
         FROM t GROUP BY id ORDER BY id",
    )
    .await;
    let expected = vec![
        vec![
            LiteralValue::UInt(1),
            LiteralValue::UInt(60),
            LiteralValue::Float(15.0),
            LiteralValue::UInt(4),
            LiteralValue::UInt(60),
            LiteralValue::UInt(10),
        ],
        vec![
            LiteralValue::UInt(2),
            LiteralValue::UInt(10),
            LiteralValue::Float(5.0),
            LiteralValue::UInt(2),
            LiteralValue::UInt(10),
            LiteralValue::UInt(5),
        ],
    ];
    assert_eq!(ch::result_rows(&merged), expected);

    let root = dir.path().to_path_buf();
    drop(engine);
    let reopened = spacestorage_columnar::engine::ColumnarEngine::open(
        root,
        spacestorage_columnar::engine::ColumnarEngineConfig::default(),
    )
    .await
    .unwrap();
    let test = reopened
        .catalog()
        .lookup("default", Some("default"), "t")
        .unwrap();
    let again = run_one(
        &reopened,
        &test,
        "SELECT id, sumMerge(s), avgMerge(a), countMerge(c), sum(sa), min(smin) \
         FROM t GROUP BY id ORDER BY id",
    )
    .await;
    assert_eq!(ch::result_rows(&again), expected);
}

/// T168/FR-CH-054: an unsupported state function is refused `48` by name at
/// DDL, and a state type used with the wrong aggregate function is refused.
#[tokio::test]
async fn unsupported_state_functions_are_named() {
    ch::assert_refusal(
        "CREATE TABLE x (id UInt64, a AggregateFunction(groupBitmap, UInt64)) \
         ENGINE = MergeTree() ORDER BY id",
        48,
        "groupBitmap",
    );
    ch::assert_refusal(
        "CREATE TABLE x (id UInt64, a SimpleAggregateFunction(avg, UInt64)) \
         ENGINE = MergeTree() ORDER BY id",
        48,
        "avg",
    );
}
