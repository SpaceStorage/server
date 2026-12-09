//! `025` T147 gate: real join execution over stored parts.
//!
//! Every case creates two tables, inserts through the SQL front end and reads
//! through `ColumnarEngine::execute_relational`. The hash, sort-merge, nested
//! loop and ASOF paths all run against decoded columns; nothing is mocked.

mod support;

use support::ch;

use spacestorage_columnar::exec::join::{algorithm, JoinAlgorithm};
use spacestorage_query::columnar_ir::ColumnarTableInfo;
use spacestorage_query::relational::{LiteralValue, RelationalPlan};
use spacestorage_query::request::JoinKind;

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

/// Two small tables with a shared key, an unmatched key on each side and a
/// duplicate-free order key.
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

/// T147: the algorithm really depends on which side is the build side: a small/// right side hashes, a large one merge-joins, `CROSS` is nested loop and
/// `ASOF` has its own ordered path.
#[test]
fn algorithm_choice_follows_sides_and_kind() {
    assert_eq!(algorithm(JoinKind::Inner, 10, 100), JoinAlgorithm::Hash);
    assert_eq!(
        algorithm(JoinKind::Inner, 100, 10),
        JoinAlgorithm::SortMerge
    );
    assert_eq!(algorithm(JoinKind::Left, 10, 100), JoinAlgorithm::Hash);
    assert_eq!(algorithm(JoinKind::Full, 100, 10), JoinAlgorithm::SortMerge);
    assert_eq!(algorithm(JoinKind::Cross, 0, 0), JoinAlgorithm::NestedLoop);
    assert_eq!(algorithm(JoinKind::Asof, 0, 0), JoinAlgorithm::Asof);
}

/// T147: an inner equality join returns exactly the matching pairs, with both
/// sides' values, and no synthesized rows.
#[tokio::test]
async fn inner_join_returns_matching_pairs() {
    let (engine, _dir, left, right) = fixture().await;
    let result = select(
        &engine,
        &[left, right],
        "SELECT l.id, l.v, r.w FROM l INNER JOIN r ON l.id = r.id ORDER BY l.id",
    )
    .await;
    let rows = ch::result_rows(&result);
    assert_eq!(
        rows,
        vec![
            vec![LiteralValue::UInt(2), LiteralValue::Int(20), LiteralValue::Int(200)],
            vec![LiteralValue::UInt(3), LiteralValue::Int(30), LiteralValue::Int(300)],
        ]
    );
}

/// T147: `LEFT`/`RIGHT`/`FULL` outer joins fill the missing side with the
/// ClickHouse default (`join_use_nulls=0`), never a fabricated NULL.
#[tokio::test]
async fn outer_joins_emit_clickhouse_defaults() {
    let (engine, _dir, left, right) = fixture().await;

    let result = select(
        &engine,
        &[left.clone(), right.clone()],
        "SELECT l.id, l.v, r.id, r.w FROM l LEFT JOIN r ON l.id = r.id ORDER BY l.id",
    )
    .await;
    let rows = ch::result_rows(&result);
    assert_eq!(rows.len(), 3, "{rows:?}");
    assert_eq!(rows[0], vec![LiteralValue::UInt(1), LiteralValue::Int(10), LiteralValue::UInt(0), LiteralValue::Int(0)]);
    assert_eq!(rows[1], vec![LiteralValue::UInt(2), LiteralValue::Int(20), LiteralValue::UInt(2), LiteralValue::Int(200)]);
    assert_eq!(rows[2], vec![LiteralValue::UInt(3), LiteralValue::Int(30), LiteralValue::UInt(3), LiteralValue::Int(300)]);

    let result = select(
        &engine,
        &[left.clone(), right.clone()],
        "SELECT l.id, l.v, r.id, r.w FROM l RIGHT JOIN r ON l.id = r.id ORDER BY r.id",
    )
    .await;
    let rows = ch::result_rows(&result);
    assert_eq!(rows.len(), 3, "{rows:?}");
    assert_eq!(rows[0], vec![LiteralValue::UInt(2), LiteralValue::Int(20), LiteralValue::UInt(2), LiteralValue::Int(200)]);
    assert_eq!(rows[1], vec![LiteralValue::UInt(3), LiteralValue::Int(30), LiteralValue::UInt(3), LiteralValue::Int(300)]);
    assert_eq!(rows[2], vec![LiteralValue::UInt(0), LiteralValue::Int(0), LiteralValue::UInt(4), LiteralValue::Int(400)]);

    let result = select(
        &engine,
        &[left, right],
        "SELECT l.id, r.id FROM l FULL JOIN r ON l.id = r.id ORDER BY l.id, r.id",
    )
    .await;
    let rows = ch::result_rows(&result);
    assert_eq!(rows.len(), 4, "{rows:?}");
    assert_eq!(rows[0], vec![LiteralValue::UInt(0), LiteralValue::UInt(4)]);
    assert_eq!(rows[1], vec![LiteralValue::UInt(1), LiteralValue::UInt(0)]);
    assert_eq!(rows[2], vec![LiteralValue::UInt(2), LiteralValue::UInt(2)]);
    assert_eq!(rows[3], vec![LiteralValue::UInt(3), LiteralValue::UInt(3)]);
}

/// T147: `LEFT SEMI` keeps left rows with a match; `LEFT ANTI` keeps the rest.
#[tokio::test]
async fn semi_and_anti_joins_filter_the_left_side() {
    let (engine, _dir, left, right) = fixture().await;

    let result = select(
        &engine,
        &[left.clone(), right.clone()],
        "SELECT l.id FROM l LEFT SEMI JOIN r ON l.id = r.id ORDER BY l.id",
    )
    .await;
    assert_eq!(
        ch::result_rows(&result),
        vec![vec![LiteralValue::UInt(2)], vec![LiteralValue::UInt(3)]]
    );

    let result = select(
        &engine,
        &[left, right],
        "SELECT l.id FROM l LEFT ANTI JOIN r ON l.id = r.id ORDER BY l.id",
    )
    .await;
    assert_eq!(ch::result_rows(&result), vec![vec![LiteralValue::UInt(1)]]);
}

/// T147: `CROSS JOIN` is a real nested loop over every pair.
#[tokio::test]
async fn cross_join_is_the_full_product() {
    let (engine, _dir, left, right) = fixture().await;
    let built = plan(
        "SELECT l.id, r.id FROM l CROSS JOIN r ORDER BY l.id, r.id",
        &[left.clone(), right.clone()],
    );
    let result = ch::run(&engine, built).await.unwrap();
    let rows = ch::result_rows(&result);
    assert_eq!(rows.len(), 9, "{rows:?}");
    assert_eq!(rows[0], vec![LiteralValue::UInt(1), LiteralValue::UInt(2)]);
    assert_eq!(rows[8], vec![LiteralValue::UInt(3), LiteralValue::UInt(4)]);
}

/// T147: `GLOBAL` joins execute in one namespace with identical results.
#[tokio::test]
async fn global_join_matches_the_local_join() {
    let (engine, _dir, left, right) = fixture().await;
    let local = select(
        &engine,
        &[left.clone(), right.clone()],
        "SELECT l.id, r.w FROM l LEFT JOIN r ON l.id = r.id ORDER BY l.id",
    )
    .await;
    let global = select(
        &engine,
        &[left, right],
        "SELECT l.id, r.w FROM l GLOBAL LEFT JOIN r ON l.id = r.id ORDER BY l.id",
    )
    .await;
    assert_eq!(ch::result_rows(&local), ch::result_rows(&global));
    assert_eq!(ch::result_rows(&global).len(), 3);
}

/// T147: `ASOF JOIN` matches each left row to the greatest right ordered key
/// that is not greater than the left one, per equality key.
#[tokio::test]
async fn asof_join_picks_the_nearest_preceding_row() {
    let (engine, _dir) = ch::open_engine().await;
    let left = create(
        &engine,
        "CREATE TABLE l2 (id UInt64, ts UInt64, v Int64) ENGINE = MergeTree() ORDER BY id",
        "l2",
    )
    .await;
    insert(
        &engine,
        &left,
        "INSERT INTO l2 VALUES (1, 10, 5), (1, 12, 7)",
    )
    .await;
    let right = create(
        &engine,
        "CREATE TABLE r2 (id UInt64, ts UInt64, w Int64) ENGINE = MergeTree() ORDER BY id",
        "r2",
    )
    .await;
    insert(
        &engine,
        &right,
        "INSERT INTO r2 VALUES (1, 9, 100), (1, 11, 200)",
    )
    .await;

    let result = select(
        &engine,
        &[left, right],
        "SELECT l2.ts, r2.w FROM l2 ASOF JOIN r2 ON l2.id = r2.id AND l2.ts >= r2.ts ORDER BY l2.ts",
    )
    .await;
    let rows = ch::result_rows(&result);
    assert_eq!(
        rows,
        vec![
            vec![LiteralValue::UInt(10), LiteralValue::Int(100)],
            vec![LiteralValue::UInt(12), LiteralValue::Int(200)],
        ]
    );
}

/// T147: both physical algorithms run real data. A right side smaller than the
/// left hashes; one much larger than the left sorts both sides and merges.
#[tokio::test]
async fn both_hash_and_sort_merge_produce_the_same_pairs() {
    let (engine, _dir) = ch::open_engine().await;
    let left = create(
        &engine,
        "CREATE TABLE small (id UInt64, v Int64) ENGINE = MergeTree() ORDER BY id",
        "small",
    )
    .await;
    insert(&engine, &left, "INSERT INTO small VALUES (1, 10), (2, 20)").await;
    let big = create(
        &engine,
        "CREATE TABLE big (id UInt64, w Int64) ENGINE = MergeTree() ORDER BY id",
        "big",
    )
    .await;
    let mut values = String::new();
    for id in 0..64u64 {
        if id > 0 {
            values.push(',');
        }
        values.push_str(&format!("({id}, {})", id * 10));
    }
    insert(&engine, &big, &format!("INSERT INTO big VALUES {values}")).await;

    let hash_side = select(
        &engine,
        &[left.clone(), big.clone()],
        "SELECT small.id, big.w FROM big JOIN small ON big.id = small.id ORDER BY small.id",
    )
    .await;
    // `big` is the larger build side, so the executor merge-joins; the same SQL
    // with the small table as the build side hashes.
    let hash_result = select(
        &engine,
        &[left, big],
        "SELECT big.id, big.w FROM small JOIN big ON small.id = big.id ORDER BY big.id",
    )
    .await;
    assert_eq!(ch::result_rows(&hash_side), ch::result_rows(&hash_result));
    assert_eq!(
        ch::result_rows(&hash_side),
        vec![
            vec![LiteralValue::UInt(1), LiteralValue::Int(10)],
            vec![LiteralValue::UInt(2), LiteralValue::Int(20)],
        ]
    );
}
