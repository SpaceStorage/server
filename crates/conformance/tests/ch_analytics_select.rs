//! `025` T152 gate: `FINAL`, `SAMPLE BY`, `DISTINCT`, grouping sets
//! (`ROLLUP`/`CUBE`/`TOTALS`), wildcard modifiers (`* EXCEPT` / `* REPLACE`),
//! `COLUMNS(...)` and the general `SELECT`/`ORDER BY` forms over a real table.
//!
//! Every case runs through the real columnar engine and asserts the rows and
//! the projection shape the SQL semantics require.

mod support;

use support::ch;

use spacestorage_query::columnar_ir::ColumnarTableInfo;
use spacestorage_query::relational::{LiteralValue, RelationalPlan};

fn plan(sql: &str, descriptor: &ColumnarTableInfo) -> RelationalPlan {
    ch::plan_for(sql, descriptor, "default", "default").unwrap()
}

async fn create(
    engine: &std::sync::Arc<spacestorage_columnar::engine::ColumnarEngine>,
    sql: &str,
) -> ColumnarTableInfo {
    ch::run(engine, plan(sql, &ch::stub("t"))).await.unwrap();
    engine
        .catalog()
        .lookup("default", Some("default"), "t")
        .unwrap()
}

async fn insert(
    engine: &std::sync::Arc<spacestorage_columnar::engine::ColumnarEngine>,
    descriptor: &ColumnarTableInfo,
    sql: &str,
) {
    ch::run(engine, plan(sql, descriptor)).await.unwrap();
}

async fn select(
    engine: &std::sync::Arc<spacestorage_columnar::engine::ColumnarEngine>,
    descriptor: &ColumnarTableInfo,
    sql: &str,
) -> spacestorage_query::capability::ColumnarResult {
    ch::run(engine, plan(sql, descriptor)).await.unwrap()
}

async fn fixture() -> (
    std::sync::Arc<spacestorage_columnar::engine::ColumnarEngine>,
    tempfile::TempDir,
    ColumnarTableInfo,
) {
    let (engine, dir) = ch::open_engine().await;
    let descriptor = create(
        &engine,
        "CREATE TABLE t (id UInt64, g String, v Int64) ENGINE = MergeTree() ORDER BY id",
    )
    .await;
    insert(
        &engine,
        &descriptor,
        "INSERT INTO t VALUES (1, 'a', 10), (2, 'a', 10), (3, 'b', 4)",
    )
    .await;
    (engine, dir, descriptor)
}

fn strings(values: &[&str]) -> Vec<LiteralValue> {
    values
        .iter()
        .map(|value| LiteralValue::String((*value).into()))
        .collect()
}

/// T152: `DISTINCT` drops duplicate projected rows and keeps the real values.
#[tokio::test]
async fn distinct_keeps_one_row_per_projected_value() {
    let (engine, _dir, descriptor) = fixture().await;
    let result = select(
        &engine,
        &descriptor,
        "SELECT DISTINCT g, v FROM t ORDER BY g, v",
    )
    .await;

    let rows = ch::result_rows(&result);
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert_eq!(rows[0], vec![LiteralValue::String("a".into()), LiteralValue::Int(10)]);
    assert_eq!(rows[1], vec![LiteralValue::String("b".into()), LiteralValue::Int(4)]);
}

/// T152: `GROUP BY ... WITH ROLLUP` emits the prefix chain plus the totals row,
/// with the declared default value in the omitted key.
#[tokio::test]
async fn rollup_emits_prefix_groups_and_the_total() {
    let (engine, _dir, descriptor) = fixture().await;
    let result = select(
        &engine,
        &descriptor,
        "SELECT g, count(*) FROM t GROUP BY g WITH ROLLUP ORDER BY g",
    )
    .await;

    let rows = ch::result_rows(&result);
    let groups: Vec<&LiteralValue> = rows.iter().map(|row| &row[0]).collect();
    assert_eq!(
        groups,
        strings(&["", "a", "b"]).iter().collect::<Vec<_>>(),
        "{rows:?}"
    );
    assert_eq!(rows[0][1], LiteralValue::UInt(3), "total row: {rows:?}");
    assert_eq!(rows[1][1], LiteralValue::UInt(2), "group a: {rows:?}");
    assert_eq!(rows[2][1], LiteralValue::UInt(1), "group b: {rows:?}");
}

/// T152: `CUBE` covers every subset of the two keys; the empty subset is the
/// grand total, so it must not be counted twice by `WITH TOTALS`.
#[tokio::test]
async fn cube_emits_every_key_subset_once() {
    let (engine, _dir, descriptor) = fixture().await;
    let counted = select(
        &engine,
        &descriptor,
        "SELECT g, v, count(*) FROM t GROUP BY g, v WITH CUBE",
    )
    .await;
    let rows = ch::result_rows(&counted);
    // 2 `(g, v)` groups + 2 `g` subsets + 2 `v` subsets + 1 grand total.
    assert_eq!(rows.len(), 7, "{rows:?}");

    let total = rows
        .iter()
        .find(|row| row[0] == LiteralValue::String(String::new()) && row[1] == LiteralValue::Int(0))
        .unwrap_or_else(|| panic!("grand total row missing: {rows:?}"));
    assert_eq!(total[2], LiteralValue::UInt(3), "{rows:?}");

    let with_totals = select(
        &engine,
        &descriptor,
        "SELECT g, v, count(*) FROM t GROUP BY g, v WITH CUBE WITH TOTALS",
    )
    .await;
    assert_eq!(
        ch::result_rows(&with_totals).len(),
        7,
        "CUBE already contains the empty set, so TOTALS must dedupe it"
    );
}

/// T152: `WITH TOTALS` on a plain `GROUP BY` adds exactly one default-key row.
#[tokio::test]
async fn totals_adds_one_grand_total_row() {
    let (engine, _dir, descriptor) = fixture().await;
    let result = select(
        &engine,
        &descriptor,
        "SELECT g, count(*) FROM t GROUP BY g WITH TOTALS ORDER BY g",
    )
    .await;

    let rows = ch::result_rows(&result);
    assert_eq!(rows.len(), 3, "{rows:?}");
    assert_eq!(rows[0][0], LiteralValue::String(String::new()));
    assert_eq!(rows[0][1], LiteralValue::UInt(3));
}

/// T152: `* EXCEPT` removes only the named columns, in table order.
#[tokio::test]
async fn wildcard_except_drops_named_columns() {
    let (engine, _dir, descriptor) = fixture().await;
    let result = select(&engine, &descriptor, "SELECT * EXCEPT (v) FROM t ORDER BY id").await;

    let columns = ch::result_columns(&result);
    let names: Vec<&str> = columns.iter().map(|(name, _, _)| name.as_str()).collect();
    assert_eq!(names, vec!["id", "g"], "{names:?}");

    let rows = ch::result_rows(&result);
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0], vec![LiteralValue::UInt(1), LiteralValue::String("a".into())]);
}

/// T152: `* REPLACE` substitutes the named column while keeping every other
/// column untouched. The replacement is an evaluated expression, not a column
/// alias.
#[tokio::test]
async fn wildcard_replace_rewrites_the_named_column() {
    let (engine, _dir, descriptor) = fixture().await;
    let result = select(
        &engine,
        &descriptor,
        "SELECT * REPLACE (7 AS v) FROM t ORDER BY id",
    )
    .await;

    let columns = ch::result_columns(&result);
    let names: Vec<&str> = columns.iter().map(|(name, _, _)| name.as_str()).collect();
    assert_eq!(names, vec!["id", "g", "v"], "{names:?}");

    let rows = ch::result_rows(&result);
    let values: Vec<&LiteralValue> = rows.iter().map(|row| &row[2]).collect();
    assert_eq!(
        values,
        vec![
            &LiteralValue::Int(7),
            &LiteralValue::Int(7),
            &LiteralValue::Int(7)
        ],
        "{rows:?}"
    );
}

/// T152: `FINAL` returns the merged table state in the declared `ORDER BY`
/// order, independent of the order the parts were written in.
#[tokio::test]
async fn final_state_sorts_rows_in_table_order() {
    let (engine, _dir) = ch::open_engine().await;
    let descriptor = create(
        &engine,
        "CREATE TABLE t (id UInt64, g String, v Int64) ENGINE = MergeTree() ORDER BY id",
    )
    .await;
    // Deliberately out of `ORDER BY` order, one part per insert.
    insert(&engine, &descriptor, "INSERT INTO t VALUES (5, 'c', 1)").await;
    insert(&engine, &descriptor, "INSERT INTO t VALUES (1, 'a', 2)").await;
    insert(&engine, &descriptor, "INSERT INTO t VALUES (3, 'b', 3)").await;

    let plain = select(&engine, &descriptor, "SELECT id FROM t").await;
    let mut plain_ids: Vec<LiteralValue> = ch::result_rows(&plain)
        .into_iter()
        .map(|row| row[0].clone())
        .collect();
    plain_ids.sort_by(|left, right| format!("{left:?}").cmp(&format!("{right:?}")));

    let result = select(&engine, &descriptor, "SELECT id FROM t FINAL").await;
    assert_eq!(
        ch::result_rows(&result),
        vec![
            vec![LiteralValue::UInt(1)],
            vec![LiteralValue::UInt(3)],
            vec![LiteralValue::UInt(5)],
        ]
    );

    // The same rows, only ordered differently by the scan transform.
    let mut final_ids: Vec<LiteralValue> = ch::result_rows(&result)
        .into_iter()
        .map(|row| row[0].clone())
        .collect();
    final_ids.sort_by(|left, right| format!("{left:?}").cmp(&format!("{right:?}")));
    assert_eq!(final_ids, plain_ids);

    let descending = select(&engine, &descriptor, "SELECT id FROM t FINAL ORDER BY id DESC").await;
    assert_eq!(
        ch::result_rows(&descending),
        vec![
            vec![LiteralValue::UInt(5)],
            vec![LiteralValue::UInt(3)],
            vec![LiteralValue::UInt(1)],
        ]
    );
}

/// T152/FR-CH-118: `SAMPLE BY` is stored by `CREATE TABLE`, and `SAMPLE p`
/// keeps the deterministic fraction the documented hash rule selects.
#[tokio::test]
async fn sample_by_fraction_returns_a_deterministic_subset() {
    let (engine, _dir) = ch::open_engine().await;
    let descriptor = create(
        &engine,
        "CREATE TABLE t (id UInt64, v Int64) ENGINE = MergeTree() ORDER BY id SAMPLE BY id",
    )
    .await;
    assert_eq!(descriptor.sample_by.as_deref(), Some("id"));

    let mut sql = String::from("INSERT INTO t VALUES ");
    for id in 0..8u64 {
        if id > 0 {
            sql.push(',');
        }
        sql.push_str(&format!("({id}, {id})"));
    }
    insert(&engine, &descriptor, &sql).await;

    let whole = select(&engine, &descriptor, "SELECT id FROM t SAMPLE 1").await;
    assert_eq!(ch::result_rows(&whole).len(), 8, "SAMPLE 1 keeps every row");

    let half = select(&engine, &descriptor, "SELECT id FROM t SAMPLE 0.5 ORDER BY id").await;
    let expected: Vec<Vec<LiteralValue>> = [4u64, 5, 6, 7]
        .into_iter()
        .map(|id| vec![LiteralValue::UInt(id)])
        .collect();
    assert_eq!(ch::result_rows(&half), expected, "FNV-1a-64 threshold sample");

    // A second run is identical: the sample is a function of the key, not luck.
    let again = select(&engine, &descriptor, "SELECT id FROM t SAMPLE 0.5 ORDER BY id").await;
    assert_eq!(ch::result_rows(&again), expected);
}

/// T152: `SAMPLE` without a declared sampling key refuses by name instead of
/// silently returning the whole table.
#[test]
fn sample_without_a_key_is_refused() {
    let error = ch::plan_for(
        "SELECT id FROM t SAMPLE 0.1",
        &ch::stub("t"),
        "default",
        "default",
    )
    .expect_err("SAMPLE needs a SAMPLE BY key");
    assert_eq!(error.code, spacestorage_chsql::refusal::NOT_IMPLEMENTED, "{error}");
    assert!(
        error.message.to_ascii_lowercase().contains("sample by"),
        "{error}"
    );
}

/// T152: `SAMPLE BY` must name an `ORDER BY` column, so the sampler hashes the
/// declared sort key rather than an arbitrary column.
#[test]
fn create_with_sample_by_outside_order_by_is_refused() {
    let error = ch::plan_for(
        "CREATE TABLE t2 (id UInt64, v Int64) ENGINE = MergeTree() ORDER BY id SAMPLE BY v",
        &ch::stub("t2"),
        "default",
        "default",
    )
    .expect_err("a SAMPLE BY column outside ORDER BY must refuse");
    assert_eq!(error.code, spacestorage_chsql::refusal::BAD_ARGUMENTS, "{error}");
    assert!(
        error.message.to_ascii_lowercase().contains("sample by"),
        "{error}"
    );
}

/// T152: `COLUMNS('regex')` and `COLUMNS(a, b)` expand to the matching columns
/// in table order, and the projection keeps their names.
#[tokio::test]
async fn columns_matcher_expands_to_matching_columns() {
    let (engine, _dir, descriptor) = fixture().await;

    let regex = select(&engine, &descriptor, "SELECT COLUMNS('^(id|v)$') FROM t ORDER BY id").await;
    let columns = ch::result_columns(&regex);
    let names: Vec<&str> = columns.iter().map(|(name, _, _)| name.as_str()).collect();
    assert_eq!(names, vec!["id", "v"], "{names:?}");
    assert_eq!(
        ch::result_rows(&regex),
        vec![
            vec![LiteralValue::UInt(1), LiteralValue::Int(10)],
            vec![LiteralValue::UInt(2), LiteralValue::Int(10)],
            vec![LiteralValue::UInt(3), LiteralValue::Int(4)],
        ]
    );

    let listed = select(&engine, &descriptor, "SELECT COLUMNS(g, id) FROM t ORDER BY id").await;
    let columns = ch::result_columns(&listed);
    let names: Vec<&str> = columns.iter().map(|(name, _, _)| name.as_str()).collect();
    // `COLUMNS(...)` expands in table order, not in the order the names are listed.
    assert_eq!(names, vec!["id", "g"], "{names:?}");
    assert_eq!(
        ch::result_rows(&listed),
        vec![
            vec![LiteralValue::UInt(1), LiteralValue::String("a".into())],
            vec![LiteralValue::UInt(2), LiteralValue::String("a".into())],
            vec![LiteralValue::UInt(3), LiteralValue::String("b".into())],
        ]
    );
}

/// T152/FR-CH-010: `ORDER BY` takes an expression that is not projected, so the
/// hidden key is computed, sorted on, then dropped from the output.
#[tokio::test]
async fn order_by_expression_uses_a_hidden_key() {
    let (engine, _dir, descriptor) = fixture().await;
    let result = select(&engine, &descriptor, "SELECT id FROM t ORDER BY v * -1, id DESC").await;

    let columns = ch::result_columns(&result);
    assert_eq!(columns.len(), 1, "the hidden sort key is not in the output");
    assert_eq!(
        ch::result_rows(&result),
        vec![
            vec![LiteralValue::UInt(2)],
            vec![LiteralValue::UInt(1)],
            vec![LiteralValue::UInt(3)],
        ]
    );
}

/// T152/FR-CH-010: `ORDER BY` also resolves ordinals and output aliases.
#[tokio::test]
async fn order_by_ordinal_and_alias() {
    let (engine, _dir, descriptor) = fixture().await;

    let by_ordinal = select(&engine, &descriptor, "SELECT g, v FROM t ORDER BY 2, 1").await;
    assert_eq!(
        ch::result_rows(&by_ordinal),
        vec![
            vec![LiteralValue::String("b".into()), LiteralValue::Int(4)],
            vec![LiteralValue::String("a".into()), LiteralValue::Int(10)],
            vec![LiteralValue::String("a".into()), LiteralValue::Int(10)],
        ]
    );

    let by_alias = select(&engine, &descriptor, "SELECT v AS x FROM t ORDER BY x DESC").await;
    assert_eq!(
        ch::result_rows(&by_alias),
        vec![
            vec![LiteralValue::Int(10)],
            vec![LiteralValue::Int(10)],
            vec![LiteralValue::Int(4)],
        ]
    );
}

/// T152: `* REPLACE` evaluates an arithmetic replacement expression.
#[tokio::test]
async fn wildcard_replace_with_arithmetic_expression() {
    let (engine, _dir, descriptor) = fixture().await;
    let result = select(
        &engine,
        &descriptor,
        "SELECT * REPLACE (v * 2 AS v) FROM t ORDER BY id",
    )
    .await;

    let columns = ch::result_columns(&result);
    let names: Vec<&str> = columns.iter().map(|(name, _, _)| name.as_str()).collect();
    assert_eq!(names, vec!["id", "g", "v"], "{names:?}");
    let rows = ch::result_rows(&result);
    let values: Vec<&LiteralValue> = rows.iter().map(|row| &row[2]).collect();
    assert_eq!(
        values,
        vec![
            &LiteralValue::Int(20),
            &LiteralValue::Int(20),
            &LiteralValue::Int(8),
        ]
    );
}
