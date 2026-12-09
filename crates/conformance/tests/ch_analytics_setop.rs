//! `025` T150 gate: `WITH` CTEs and `UNION` set operations over stored parts.
//!
//! CTEs are inlined as ordinary derived sources, so a CTE arm is executed by the
//! same scan/join/project path as any other relation. `UNION ALL` keeps the
//! multiset; `UNION` deduplicates. A recursive CTE is refused by name.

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
    insert(&engine, &right, "INSERT INTO r VALUES (3, 300), (4, 400)").await;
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

/// T150: `UNION ALL` concatenates both arms, keeping duplicates.
#[tokio::test]
async fn union_all_keeps_every_row() {
    let (engine, _dir, left, right) = fixture().await;
    let result = select(
        &engine,
        &[left, right],
        "SELECT id FROM l UNION ALL SELECT id FROM r ORDER BY id",
    )
    .await;
    assert_eq!(
        ch::result_rows(&result),
        vec![u(&[1]), u(&[2]), u(&[3]), u(&[3]), u(&[4])]
    );
}

/// T150: `UNION` (and its explicit `UNION DISTINCT` spelling) is a set: the
/// shared key appears once.
#[tokio::test]
async fn union_deduplicates_rows() {
    let (engine, _dir, left, right) = fixture().await;
    let result = select(
        &engine,
        &[left.clone(), right.clone()],
        "SELECT id FROM l UNION SELECT id FROM r ORDER BY id",
    )
    .await;
    assert_eq!(
        ch::result_rows(&result),
        vec![u(&[1]), u(&[2]), u(&[3]), u(&[4])]
    );

    let result = select(
        &engine,
        &[left, right],
        "SELECT id FROM l UNION DISTINCT SELECT id FROM r ORDER BY id",
    )
    .await;
    assert_eq!(
        ch::result_rows(&result),
        vec![u(&[1]), u(&[2]), u(&[3]), u(&[4])]
    );
}

/// T150: a `WITH` CTE is an inlined derived source, so a filter and a join over
/// it execute through the ordinary relational path.
#[tokio::test]
async fn cte_is_inlined_as_a_derived_source() {
    let (engine, _dir, left, right) = fixture().await;

    let result = select(
        &engine,
        &[left.clone(), right.clone()],
        "WITH a AS (SELECT id, v FROM l WHERE v > 10) SELECT id, v FROM a ORDER BY id",
    )
    .await;
    assert_eq!(
        ch::result_rows(&result),
        vec![
            vec![LiteralValue::UInt(2), LiteralValue::Int(20)],
            vec![LiteralValue::UInt(3), LiteralValue::Int(30)],
        ]
    );

    let result = select(
        &engine,
        &[left, right],
        "WITH a AS (SELECT id FROM l WHERE v > 10) \
         SELECT a.id FROM a JOIN r ON a.id = r.id ORDER BY a.id",
    )
    .await;
    assert_eq!(ch::result_rows(&result), vec![u(&[3])]);
}

/// T150: a recursive CTE is refused by name (`48`), never treated as a plain
/// CTE or an empty result.
#[test]
fn recursive_cte_is_refused_by_name() {
    let error = ch::plan_for_tables(
        "WITH RECURSIVE a AS (SELECT 1 AS id) SELECT id FROM a",
        &[],
        "default",
        "default",
    )
    .unwrap_err();
    assert_eq!(error.code, 48, "{error}");
    assert!(
        error.message.to_ascii_lowercase().contains("recursive"),
        "{error}"
    );
}

/// T150: a set operation whose arms have different widths is a type error, not
/// a silent truncation.
#[tokio::test]
async fn union_arm_width_mismatch_is_refused() {
    let (engine, _dir, left, right) = fixture().await;
    let plan = plan(
        "SELECT id, v FROM l UNION ALL SELECT id FROM r",
        &[left, right],
    );
    let error = ch::run(&engine, plan).await.unwrap_err();
    assert!(error.to_string().to_ascii_lowercase().contains("width"), "{error}");
}
