//! `025` T143/T144 gate: hash aggregation over stored parts.
//!
//! Every case creates a real table, inserts through the SQL front end and reads
//! through `ColumnarEngine::execute_relational`; there is no mock accumulator.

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

async fn create_named(
    engine: &spacestorage_columnar::engine::ColumnarEngine,
    name: &str,
    sql: &str,
) -> ColumnarTableInfo {
    ch::run(engine, plan(sql, &ch::stub(name))).await.unwrap();
    engine
        .catalog()
        .lookup("default", Some("default"), name)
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

fn u(values: &[u64]) -> Vec<LiteralValue> {
    values.iter().copied().map(LiteralValue::UInt).collect()
}

fn i(values: &[i64]) -> Vec<LiteralValue> {
    values.iter().copied().map(LiteralValue::Int).collect()
}

/// T143: the aggregate function set produces real values per group.
#[tokio::test]
async fn aggregate_functions_produce_real_group_values() {
    let (engine, _dir) = ch::open_engine().await;
    let descriptor = create(
        &engine,
        "CREATE TABLE t (id UInt64, g String, v Int64) ENGINE = MergeTree() ORDER BY id",
    )
    .await;
    insert(
        &engine,
        &descriptor,
        "INSERT INTO t VALUES (1, 'a', 10), (2, 'a', 20), (3, 'b', 4), (4, 'b', 8), (5, 'a', -6)",
    )
    .await;

    let result = select(
        &engine,
        &descriptor,
        "SELECT g, count(*), sum(v), avg(v), min(v), max(v), any(v), anyLast(v), \
         uniq(v), uniqExact(v), argMin(id, v), argMax(id, v), quantile(v), median(v), \
         stddevPop(v), varPop(v) \
         FROM t GROUP BY g ORDER BY g",
    )
    .await;
    let columns = ch::result_columns(&result);
    let names: Vec<&str> = columns.iter().map(|(name, _, _)| name.as_str()).collect();
    assert_eq!(
        names,
        vec![
            "g",
            "count",
            "sum",
            "avg",
            "min",
            "max",
            "any",
            "anyLast",
            "uniq",
            "uniqExact",
            "argMin",
            "argMax",
            "quantile",
            "median",
            "stddevPop",
            "varPop",
        ]
    );

    let rows = ch::result_rows(&result);
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0][0], LiteralValue::String("a".into()));
    assert_eq!(rows[0][1], LiteralValue::UInt(3));
    assert_eq!(rows[0][2], LiteralValue::Int(24));
    assert_eq!(rows[0][3], LiteralValue::Float(8.0));
    assert_eq!(rows[0][4], LiteralValue::Int(-6));
    assert_eq!(rows[0][5], LiteralValue::Int(20));
    assert_eq!(rows[0][6], LiteralValue::Int(10));
    assert_eq!(rows[0][7], LiteralValue::Int(-6));
    assert_eq!(rows[0][8], LiteralValue::UInt(3));
    assert_eq!(rows[0][9], LiteralValue::UInt(3));
    assert_eq!(rows[0][10], LiteralValue::UInt(5));
    assert_eq!(rows[0][11], LiteralValue::UInt(2));
    assert_eq!(rows[0][12], LiteralValue::Float(10.0));
    assert_eq!(rows[0][13], LiteralValue::Float(10.0));

    assert_eq!(rows[1][0], LiteralValue::String("b".into()));
    assert_eq!(rows[1][1], LiteralValue::UInt(2));
    assert_eq!(rows[1][2], LiteralValue::Int(12));
    assert_eq!(rows[1][3], LiteralValue::Float(6.0));
    assert_eq!(rows[1][4], LiteralValue::Int(4));
    assert_eq!(rows[1][5], LiteralValue::Int(8));
}

/// T143: `-If` combinators and `HAVING` see the same aggregate results.
#[tokio::test]
async fn aggregate_if_combinators_and_having() {
    let (engine, _dir) = ch::open_engine().await;
    let descriptor = create(
        &engine,
        "CREATE TABLE t (id UInt64, v Int64) ENGINE = MergeTree() ORDER BY id",
    )
    .await;
    insert(
        &engine,
        &descriptor,
        "INSERT INTO t VALUES (1, 5), (2, -3), (3, 7), (4, 0)",
    )
    .await;

    let result = select(
        &engine,
        &descriptor,
        "SELECT countIf(v > 0), sumIf(v, v > 0), avgIf(v, v > 0), minIf(v, v > 0), \
         maxIf(v, v > 0), uniqIf(v, v > 0) FROM t",
    )
    .await;
    assert_eq!(
        ch::result_rows(&result),
        vec![vec![
            LiteralValue::UInt(2),
            LiteralValue::Int(12),
            LiteralValue::Float(6.0),
            LiteralValue::Int(5),
            LiteralValue::Int(7),
            LiteralValue::UInt(2),
        ]]
    );

    let result = select(
        &engine,
        &descriptor,
        "SELECT v, count(*) FROM t GROUP BY v HAVING count(*) >= 1 ORDER BY v",
    )
    .await;
    assert_eq!(
        ch::result_rows(&result),
        vec![
            vec![LiteralValue::Int(-3), LiteralValue::UInt(1)],
            vec![LiteralValue::Int(0), LiteralValue::UInt(1)],
            vec![LiteralValue::Int(5), LiteralValue::UInt(1)],
            vec![LiteralValue::Int(7), LiteralValue::UInt(1)],
        ]
    );

    let result = select(
        &engine,
        &descriptor,
        "SELECT count(*) FROM t HAVING count(*) > 100",
    )
    .await;
    assert_eq!(ch::result_rows(&result), Vec::<Vec<LiteralValue>>::new());
}

/// T143: `DISTINCT`, composite keys and an empty global group are real plans.
#[tokio::test]
async fn distinct_composite_and_global_groups() {
    let (engine, _dir) = ch::open_engine().await;
    let descriptor = create(
        &engine,
        "CREATE TABLE t (id UInt64, g String, v Int64) ENGINE = MergeTree() ORDER BY id",
    )
    .await;
    insert(
        &engine,
        &descriptor,
        "INSERT INTO t VALUES (1, 'a', 1), (2, 'a', 1), (3, 'b', 2), (4, 'b', 2)",
    )
    .await;

    let result = select(&engine, &descriptor, "SELECT DISTINCT g FROM t ORDER BY g").await;
    assert_eq!(
        ch::result_rows(&result),
        vec![
            vec![LiteralValue::String("a".into())],
            vec![LiteralValue::String("b".into())],
        ]
    );

    let result = select(
        &engine,
        &descriptor,
        "SELECT g, v, count(*) FROM t GROUP BY g, v ORDER BY g, v",
    )
    .await;
    assert_eq!(
        ch::result_rows(&result),
        vec![
            vec![LiteralValue::String("a".into()), LiteralValue::Int(1), LiteralValue::UInt(2)],
            vec![LiteralValue::String("b".into()), LiteralValue::Int(2), LiteralValue::UInt(2)],
        ]
    );

    let result = select(
        &engine,
        &descriptor,
        "SELECT count(*), sum(v), avg(v) FROM t",
    )
    .await;
    assert_eq!(
        ch::result_rows(&result),
        vec![vec![
            LiteralValue::UInt(4),
            LiteralValue::Int(6),
            LiteralValue::Float(1.5),
        ]]
    );
}

/// T144: an input larger than one partial batch still merges to one exact state.
#[tokio::test]
async fn two_stage_partial_states_merge_exactly() {
    let (engine, _dir) = ch::open_engine().await;
    let descriptor = create(
        &engine,
        "CREATE TABLE t (id UInt64, g String, v Int64) ENGINE = MergeTree() ORDER BY id",
    )
    .await;
    // 5000 rows = two partial batches (4096 + 904).
    let mut sql = String::from("INSERT INTO t VALUES ");
    for id in 0..5000u64 {
        if id > 0 {
            sql.push(',');
        }
        let group = if id % 2 == 0 { "a" } else { "b" };
        sql.push_str(&format!("({id}, '{group}', {})", id % 100));
    }
    insert(&engine, &descriptor, &sql).await;

    let result = select(
        &engine,
        &descriptor,
        "SELECT g, count(*), avg(v), uniqExact(v), quantile(v) \
         FROM t GROUP BY g ORDER BY g",
    )
    .await;
    let rows = ch::result_rows(&result);
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0][0], LiteralValue::String("a".into()));
    assert_eq!(rows[0][1], LiteralValue::UInt(2500));
    assert_eq!(rows[0][2], LiteralValue::Float(49.0));
    assert_eq!(rows[0][3], LiteralValue::UInt(50));
    match rows[0][4] {
        LiteralValue::Float(value) => assert!((48.0..=51.0).contains(&value), "{value}"),
        ref other => panic!("quantile is not float: {other:?}"),
    }
    assert_eq!(rows[1][0], LiteralValue::String("b".into()));
    assert_eq!(rows[1][1], LiteralValue::UInt(2500));
    assert_eq!(rows[1][2], LiteralValue::Float(50.0));
    assert_eq!(rows[1][3], LiteralValue::UInt(50));
    match rows[1][4] {
        LiteralValue::Float(value) => assert!((48.0..=51.0).contains(&value), "{value}"),
        ref other => panic!("quantile is not float: {other:?}"),
    }
}

/// T144/T168: the same parallel partitions merge `AggregateFunction` state
/// values through the state-producing and state-consuming spellings, so a
/// two-stage local plan keeps exact `sum`, `avg` and `uniqExact` answers.
#[tokio::test]
async fn aggregate_function_states_merge_across_partitions() {
    let (engine, _dir) = ch::open_engine().await;
    let descriptor = create(
        &engine,
        "CREATE TABLE t (id UInt64, g String, v Int64) ENGINE = MergeTree() ORDER BY id",
    )
    .await;
    for block in 0..4u64 {
        let mut sql = String::from("INSERT INTO t VALUES ");
        for offset in 0..5000u64 {
            let id = block * 5000 + offset;
            if offset > 0 {
                sql.push(',');
            }
            let group = if id % 2 == 0 { "a" } else { "b" };
            sql.push_str(&format!("({id}, '{group}', {})", id % 100));
        }
        insert(&engine, &descriptor, &sql).await;
    }

    let states = create_named(
        &engine,
        "st",
        "CREATE TABLE st (\
             g String, \
             s AggregateFunction(sum, Int64), \
             a AggregateFunction(avg, Int64), \
             u AggregateFunction(uniqExact, Int64)\
         ) ENGINE = AggregatingMergeTree() ORDER BY g",
    )
    .await;
    ch::run(
        &engine,
        ch::plan_for_tables(
            "INSERT INTO st SELECT g, sumState(v), avgState(v), uniqExactState(v) \
             FROM t GROUP BY g",
            &[states.clone(), descriptor.clone()],
            "default",
            "default",
        )
        .unwrap(),
    )
    .await
    .unwrap();
    let result = select(
        &engine,
        &states,
        "SELECT g, sumMerge(s), avgMerge(a), uniqExactMerge(u) FROM st GROUP BY g ORDER BY g",
    )
    .await;
    assert_eq!(
        ch::result_rows(&result),
        vec![
            vec![
                LiteralValue::String("a".into()),
                LiteralValue::Int(490_000),
                LiteralValue::Float(49.0),
                LiteralValue::UInt(50),
            ],
            vec![
                LiteralValue::String("b".into()),
                LiteralValue::Int(500_000),
                LiteralValue::Float(50.0),
                LiteralValue::UInt(50),
            ],
        ]
    );
}

/// T144: a 20 000-row input spans several worker partitions; `avg`, `uniq*`,
/// quantile and the order-sensitive accumulators still merge to the exact
/// sequential answer.
#[tokio::test]
async fn parallel_partitions_merge_exact_states() {
    let (engine, _dir) = ch::open_engine().await;
    let descriptor = create(
        &engine,
        "CREATE TABLE t (id UInt64, g String, v Int64) ENGINE = MergeTree() ORDER BY id",
    )
    .await;
    // Five partial batches: the executor partitions this input across workers.
    for block in 0..4u64 {
        let mut sql = String::from("INSERT INTO t VALUES ");
        for offset in 0..5000u64 {
            let id = block * 5000 + offset;
            if offset > 0 {
                sql.push(',');
            }
            let group = if id % 2 == 0 { "a" } else { "b" };
            sql.push_str(&format!("({id}, '{group}', {})", id % 100));
        }
        insert(&engine, &descriptor, &sql).await;
    }

    let result = select(
        &engine,
        &descriptor,
        "SELECT g, count(*), sum(v), avg(v), uniqExact(v), min(v), max(v), quantile(v) \
         FROM t GROUP BY g ORDER BY g",
    )
    .await;
    assert_eq!(
        ch::result_rows(&result),
        vec![
            vec![
                LiteralValue::String("a".into()),
                LiteralValue::UInt(10_000),
                LiteralValue::Int(490_000),
                LiteralValue::Float(49.0),
                LiteralValue::UInt(50),
                LiteralValue::Int(0),
                LiteralValue::Int(98),
                LiteralValue::Float(49.0),
            ],
            vec![
                LiteralValue::String("b".into()),
                LiteralValue::UInt(10_000),
                LiteralValue::Int(500_000),
                LiteralValue::Float(50.0),
                LiteralValue::UInt(50),
                LiteralValue::Int(1),
                LiteralValue::Int(99),
                LiteralValue::Float(50.0),
            ],
        ]
    );

    // A second run over the same pinned data must produce the same rows: the
    // merge order is fixed by partition index, not by thread scheduling.
    let again = select(
        &engine,
        &descriptor,
        "SELECT g, count(*), sum(v), avg(v), uniqExact(v), min(v), max(v), quantile(v) \
         FROM t GROUP BY g ORDER BY g",
    )
    .await;
    assert_eq!(ch::result_rows(&result), ch::result_rows(&again));
}

/// T143: a domain mismatch in an aggregate argument is a named refusal, never a
/// silent coercion.
#[tokio::test]
async fn aggregate_domain_mismatch_is_named() {
    let (engine, _dir) = ch::open_engine().await;
    let descriptor = create(
        &engine,
        "CREATE TABLE t (id UInt64, s String) ENGINE = MergeTree() ORDER BY id",
    )
    .await;
    insert(&engine, &descriptor, "INSERT INTO t VALUES (1, 'x')").await;
    let error = ch::run(
        &engine,
        plan("SELECT sum(s) FROM t", &descriptor),
    )
    .await
    .unwrap_err();
    let text = format!("{error:?}");
    assert!(text.contains("53") || text.contains("type_mismatch"), "{text}");
    assert_eq!(
        select(&engine, &descriptor, "SELECT min(s), max(s) FROM t").await.rows,
        1
    );
}

/// T143: the aggregate output schema keeps the SELECT order and domains.
#[tokio::test]
async fn aggregate_schema_names_and_domains() {
    let (engine, _dir) = ch::open_engine().await;
    let descriptor = create(
        &engine,
        "CREATE TABLE t (id UInt64, s String) ENGINE = MergeTree() ORDER BY id",
    )
    .await;
    insert(&engine, &descriptor, "INSERT INTO t VALUES (1, 'x'), (2, 'y')").await;
    let result = select(
        &engine,
        &descriptor,
        "SELECT s AS grp, count(*) AS n FROM t GROUP BY s ORDER BY grp",
    )
    .await;
    let columns = ch::result_columns(&result);
    assert_eq!(columns[0].0, "grp");
    assert_eq!(columns[0].1, ValueDomain::Utf8);
    assert_eq!(columns[1].0, "n");
    assert_eq!(columns[1].1, ValueDomain::Uint64);
    assert_eq!(ch::result_rows(&result)[0], vec![LiteralValue::String("x".into()), LiteralValue::UInt(1)]);
}

/// Unused helper kept typed so a later T152 case can reuse it.
#[allow(dead_code)]
fn _ints() -> Vec<LiteralValue> {
    i(&[1, 2])
}

#[allow(dead_code)]
fn _uints() -> Vec<LiteralValue> {
    u(&[1, 2])
}

/// T143: `groupArray` and the `-Array` combinators execute over real stored
/// arrays, with `-If` stacking and the optional `groupArray(N)` cap.
#[tokio::test]
async fn array_aggregates_produce_real_values() {
    let (engine, _dir) = ch::open_engine().await;
    let descriptor = create(
        &engine,
        "CREATE TABLE t (id UInt64, a Array(Int64)) ENGINE = MergeTree() ORDER BY id",
    )
    .await;
    insert(
        &engine,
        &descriptor,
        "INSERT INTO t VALUES (1, [1, 2, 3]), (2, [4, 5])",
    )
    .await;

    let result = select(&engine, &descriptor, "SELECT groupArray(id) FROM t").await;
    assert_eq!(
        ch::result_rows(&result),
        vec![vec![LiteralValue::Array(vec![
            LiteralValue::UInt(1),
            LiteralValue::UInt(2),
        ])]]
    );

    let result = select(&engine, &descriptor, "SELECT groupArray(1)(id) FROM t").await;
    assert_eq!(
        ch::result_rows(&result),
        vec![vec![LiteralValue::Array(vec![LiteralValue::UInt(1)])]]
    );

    let result = select(
        &engine,
        &descriptor,
        "SELECT sumArray(a), avgArray(a), minArray(a), maxArray(a), anyArray(a), \
         anyLastArray(a), countArray(a), uniqArray(a) FROM t",
    )
    .await;
    assert_eq!(
        ch::result_rows(&result),
        vec![vec![
            LiteralValue::Int(15),
            LiteralValue::Float(3.0),
            LiteralValue::Int(1),
            LiteralValue::Int(5),
            LiteralValue::Int(1),
            LiteralValue::Int(5),
            LiteralValue::UInt(5),
            LiteralValue::UInt(5),
        ]]
    );

    let result = select(
        &engine,
        &descriptor,
        "SELECT sumArrayIf(a, id = 1), groupArrayIf(id, id = 2) FROM t",
    )
    .await;
    assert_eq!(
        ch::result_rows(&result),
        vec![vec![
            LiteralValue::Int(6),
            LiteralValue::Array(vec![LiteralValue::UInt(2)]),
        ]]
    );
}

/// T143: an `Array` column is a legal group key.
#[tokio::test]
async fn array_group_key_keeps_each_distinct_array() {
    let (engine, _dir) = ch::open_engine().await;
    let descriptor = create(
        &engine,
        "CREATE TABLE t (id UInt64, a Array(Int64)) ENGINE = MergeTree() ORDER BY id",
    )
    .await;
    insert(
        &engine,
        &descriptor,
        "INSERT INTO t VALUES (1, [1, 2]), (2, [1, 2]), (3, [3])",
    )
    .await;
    let result = select(
        &engine,
        &descriptor,
        "SELECT a, count(*) FROM t GROUP BY a ORDER BY a",
    )
    .await;
    assert_eq!(
        ch::result_rows(&result),
        vec![
            // ClickHouse compares arrays lexicographically (`1 < 3`), so the
            // two-element array sorts before `[3]` even though it is longer.
            vec![
                LiteralValue::Array(vec![LiteralValue::Int(1), LiteralValue::Int(2)]),
                LiteralValue::UInt(2),
            ],
            vec![
                LiteralValue::Array(vec![LiteralValue::Int(3)]),
                LiteralValue::UInt(1),
            ],
        ]
    );
}
