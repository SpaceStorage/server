//! `025` T148 gate: decorrelated subqueries over stored parts.
//!
//! Scalar and `EXISTS` subqueries execute once and their value is substituted
//! into the plan; `IN (SELECT …)` decorrelates into a semi/anti join. A
//! correlated subquery is refused by name, never silently mis-executed.

mod support;

use support::ch;

use spacestorage_query::columnar_ir::ColumnarTableInfo;
use spacestorage_query::relational::{LiteralValue, RelationalPlan};

fn plan(sql: &str, tables: &[ColumnarTableInfo]) -> RelationalPlan {
    ch::plan_for_tables(sql, tables, "default", "default").unwrap()
}

async fn create(
    engine: &std::sync::Arc<spacestorage_columnar::engine::ColumnarEngine>,
    sql: &str,
    name: &str,
) -> ColumnarTableInfo {
    ch::run(engine, ch::plan_for(sql, &ch::stub(name), "default", "default").unwrap())
        .await
        .unwrap();
    engine
        .catalog()
        .lookup("default", Some("default"), name)
        .unwrap()
}

async fn insert(
    engine: &std::sync::Arc<spacestorage_columnar::engine::ColumnarEngine>,
    descriptor: &ColumnarTableInfo,
    sql: &str,
) {
    let plan = ch::plan_for(sql, descriptor, "default", "default").unwrap();
    ch::run(engine, plan).await.unwrap();
}

async fn fixture() -> (
    std::sync::Arc<spacestorage_columnar::engine::ColumnarEngine>,
    tempfile::TempDir,
    ColumnarTableInfo,
    ColumnarTableInfo,
) {
    let (engine, dir) = ch::open_engine().await;
    let left = create(
        &engine,
        "CREATE TABLE l (id UInt64, v Int64) ENGINE = MergeTree() ORDER BY id",
        "l",
    )
    .await;
    insert(&engine, &left, "INSERT INTO l VALUES (1, 10), (2, 20), (3, 30)").await;
    let right = create(
        &engine,
        "CREATE TABLE r (id UInt64, w Int64) ENGINE = MergeTree() ORDER BY id",
        "r",
    )
    .await;
    insert(&engine, &right, "INSERT INTO r VALUES (2, 200), (3, 300), (4, 400)").await;
    (engine, dir, left, right)
}

async fn select(
    engine: &std::sync::Arc<spacestorage_columnar::engine::ColumnarEngine>,
    tables: &[ColumnarTableInfo],
    sql: &str,
) -> spacestorage_query::capability::ColumnarResult {
    ch::run(engine, plan(sql, tables)).await.unwrap()
}

fn u(values: &[u64]) -> Vec<LiteralValue> {
    values.iter().copied().map(LiteralValue::UInt).collect()
}

/// T148: an uncorrelated scalar subquery is a real single-value plan, evaluated
/// once and reused for every outer row.
#[tokio::test]
async fn scalar_subquery_is_evaluated_once() {
    let (engine, _dir, left, right) = fixture().await;
    let result = select(
        &engine,
        &[left, right],
        "SELECT id, (SELECT max(w) FROM r) FROM l ORDER BY id",
    )
    .await;
    let rows = ch::result_rows(&result);
    assert_eq!(rows.len(), 3, "{rows:?}");
    for (position, row) in rows.iter().enumerate() {
        assert_eq!(row[0], LiteralValue::UInt(position as u64 + 1));
        assert_eq!(row[1], LiteralValue::Int(400), "{rows:?}");
    }
}

/// T148: `IN (SELECT …)` decorrelates to a semi join; `NOT IN` to an anti join.
#[tokio::test]
async fn in_and_not_in_become_semi_and_anti_joins() {
    let (engine, _dir, left, right) = fixture().await;

    let result = select(
        &engine,
        &[left.clone(), right.clone()],
        "SELECT id FROM l WHERE id IN (SELECT id FROM r) ORDER BY id",
    )
    .await;
    assert_eq!(ch::result_rows(&result), vec![u(&[2]), u(&[3])]);

    let result = select(
        &engine,
        &[left, right],
        "SELECT id FROM l WHERE id NOT IN (SELECT id FROM r) ORDER BY id",
    )
    .await;
    assert_eq!(ch::result_rows(&result), vec![u(&[1])]);
}

/// T148: a constant `EXISTS`/`NOT EXISTS` is evaluated once and filters every
/// row or none of them, depending on the subquery result.
#[tokio::test]
async fn exists_and_not_exists_are_constant_predicates() {
    let (engine, _dir, left, right) = fixture().await;

    let result = select(
        &engine,
        &[left.clone(), right.clone()],
        "SELECT id FROM l WHERE EXISTS (SELECT 1 FROM r WHERE w > 250) ORDER BY id",
    )
    .await;
    assert_eq!(ch::result_rows(&result), vec![u(&[1]), u(&[2]), u(&[3])]);

    let result = select(
        &engine,
        &[left.clone(), right.clone()],
        "SELECT id FROM l WHERE EXISTS (SELECT 1 FROM r WHERE w > 1000) ORDER BY id",
    )
    .await;
    assert!(ch::result_rows(&result).is_empty());

    let result = select(
        &engine,
        &[left, right],
        "SELECT id FROM l WHERE NOT EXISTS (SELECT 1 FROM r WHERE w > 1000) ORDER BY id",
    )
    .await;
    assert_eq!(ch::result_rows(&result), vec![u(&[1]), u(&[2]), u(&[3])]);
}

/// T148: a correlated subquery cannot be decorrelated in this wave; it is a
/// named `NOT_IMPLEMENTED` (`48`), not a wrong answer.
#[tokio::test]
async fn correlated_subqueries_are_refused_by_name() {
    let (_engine, _dir, left, right) = fixture().await;

    let error = ch::plan_for_tables(
        "SELECT id FROM l WHERE id IN (SELECT id FROM r WHERE r.id = l.id)",
        &[left.clone(), right.clone()],
        "default",
        "default",
    )
    .unwrap_err();
    assert_eq!(error.code, 48, "{error}");
    assert!(
        error
            .message
            .to_ascii_lowercase()
            .contains("correlated subquery"),
        "{error}"
    );

    let error = ch::plan_for_tables(
        "SELECT id FROM l WHERE EXISTS (SELECT 1 FROM r WHERE r.id = l.id)",
        &[left, right],
        "default",
        "default",
    )
    .unwrap_err();
    assert_eq!(error.code, 48, "{error}");
    assert!(
        error
            .message
            .to_ascii_lowercase()
            .contains("correlated subquery"),
        "{error}"
    );
}

/// T148: a scalar subquery returning more than one row is a named refusal at
/// execution time, never an arbitrary first row.
#[tokio::test]
async fn multi_row_scalar_subquery_is_refused() {
    let (engine, _dir, left, right) = fixture().await;
    let plan = plan(
        "SELECT id, (SELECT w FROM r) FROM l ORDER BY id",
        &[left, right],
    );
    let error = ch::run(&engine, plan).await.unwrap_err();
    let message = error.to_string().to_ascii_lowercase();
    assert!(message.contains("scalar subquery"), "{error}");
}
