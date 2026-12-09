//! `025` T149 gate: window execution over a real table.
//!
//! Every case runs through the real columnar engine: `PARTITION BY`/`ORDER BY`,
//! `ROWS` and peer-based `RANGE` frames, the documented function set, the
//! bounded-memory refusal and cancellation. The expectations are the SQL
//! semantics of the fixture, not the executor's internals.

mod support;

use support::ch;

use spacestorage_columnar::engine::ColumnarEngineConfig;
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

/// `id` ascending in the scan; `g` splits two partitions; `b` repeats `7` so
/// `rank`/`sum` have a real peer group to prove `RANGE` semantics.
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
        "INSERT INTO t VALUES (1, 'a', 10), (2, 'a', 10), (3, 'a', 4), \
         (4, 'b', 7), (5, 'b', 7), (6, 'b', 1)",
    )
    .await;
    (engine, dir, descriptor)
}

fn uint(value: u64) -> LiteralValue {
    LiteralValue::UInt(value)
}

fn int(value: i64) -> LiteralValue {
    LiteralValue::Int(value)
}

/// T149: `row_number` numbers each partition independently in the window order.
#[tokio::test]
async fn row_number_partitions_and_orders_independently() {
    let (engine, _dir, descriptor) = fixture().await;
    let result = select(
        &engine,
        &descriptor,
        "SELECT id, row_number() OVER (PARTITION BY g ORDER BY v, id) AS rn \
         FROM t ORDER BY id",
    )
    .await;

    // `a`: v order is (3,4), (1,10), (2,10); `b`: (6,1), (4,7), (5,7).
    assert_eq!(
        ch::result_rows(&result),
        vec![
            vec![uint(1), uint(2)],
            vec![uint(2), uint(3)],
            vec![uint(3), uint(1)],
            vec![uint(4), uint(2)],
            vec![uint(5), uint(3)],
            vec![uint(6), uint(1)],
        ]
    );
}

/// T149: `rank` repeats a peer rank and `dense_rank` does not leave a hole.
#[tokio::test]
async fn rank_and_dense_rank_share_peer_groups() {
    let (engine, _dir, descriptor) = fixture().await;
    let result = select(
        &engine,
        &descriptor,
        "SELECT id, rank() OVER (PARTITION BY g ORDER BY v) AS r, \
         dense_rank() OVER (PARTITION BY g ORDER BY v) AS dr FROM t ORDER BY id",
    )
    .await;

    assert_eq!(
        ch::result_rows(&result),
        vec![
            vec![uint(1), uint(2), uint(2)],
            vec![uint(2), uint(2), uint(2)],
            vec![uint(3), uint(1), uint(1)],
            vec![uint(4), uint(2), uint(2)],
            vec![uint(5), uint(2), uint(2)],
            vec![uint(6), uint(1), uint(1)],
        ]
    );
}

/// T149: `percent_rank` and `cume_dist` are computed from peer boundaries.
#[tokio::test]
async fn percent_rank_and_cume_dist_use_peer_boundaries() {
    let (engine, _dir, descriptor) = fixture().await;
    let result = select(
        &engine,
        &descriptor,
        "SELECT id, percent_rank() OVER (PARTITION BY g ORDER BY v) AS pr, \
         cume_dist() OVER (PARTITION BY g ORDER BY v) AS cd FROM t ORDER BY id",
    )
    .await;

    let rows = ch::result_rows(&result);
    let expected = [
        (0.5, 1.0),
        (0.5, 1.0),
        (0.0, 1.0 / 3.0),
        (0.5, 1.0),
        (0.5, 1.0),
        (0.0, 1.0 / 3.0),
    ];
    assert_eq!(rows.len(), expected.len());
    for (row, (pr, cd)) in rows.iter().zip(expected) {
        assert_eq!(row[1], LiteralValue::Float(pr), "{rows:?}");
        assert_eq!(row[2], LiteralValue::Float(cd), "{rows:?}");
    }
}

/// T149: `lag`/`lead` skip the requested offset and use the third argument at
/// the partition edge.
#[tokio::test]
async fn lag_and_lead_offsets_and_defaults() {
    let (engine, _dir, descriptor) = fixture().await;
    let result = select(
        &engine,
        &descriptor,
        "SELECT id, lag(v, 1, -1) OVER (PARTITION BY g ORDER BY id) AS prev, \
         lead(v, 2, -1) OVER (PARTITION BY g ORDER BY id) AS ahead \
         FROM t ORDER BY id",
    )
    .await;

    assert_eq!(
        ch::result_rows(&result),
        vec![
            vec![uint(1), int(-1), int(4)],
            vec![uint(2), int(10), int(-1)],
            vec![uint(3), int(10), int(-1)],
            vec![uint(4), int(-1), int(1)],
            vec![uint(5), int(7), int(-1)],
            vec![uint(6), int(7), int(-1)],
        ]
    );
}

/// T149: `ntile` splits each partition into the requested buckets.
#[tokio::test]
async fn ntile_splits_each_partition() {
    let (engine, _dir, descriptor) = fixture().await;
    let result = select(
        &engine,
        &descriptor,
        "SELECT id, ntile(2) OVER (PARTITION BY g ORDER BY id) AS bucket \
         FROM t ORDER BY id",
    )
    .await;

    assert_eq!(
        ch::result_rows(&result),
        vec![
            vec![uint(1), uint(1)],
            vec![uint(2), uint(1)],
            vec![uint(3), uint(2)],
            vec![uint(4), uint(1)],
            vec![uint(5), uint(1)],
            vec![uint(6), uint(2)],
        ]
    );
}

/// T149: a `ROWS` frame excludes later rows; the running sum is per partition.
#[tokio::test]
async fn rows_frame_is_a_running_sum() {
    let (engine, _dir, descriptor) = fixture().await;
    let result = select(
        &engine,
        &descriptor,
        "SELECT id, sum(v) OVER (PARTITION BY g ORDER BY id \
         ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW) AS running \
         FROM t ORDER BY id",
    )
    .await;

    assert_eq!(
        ch::result_rows(&result),
        vec![
            vec![uint(1), int(10)],
            vec![uint(2), int(20)],
            vec![uint(3), int(24)],
            vec![uint(4), int(7)],
            vec![uint(5), int(14)],
            vec![uint(6), int(15)],
        ]
    );
}

/// T149: the default `RANGE` frame is peer-based, so tied rows share the sum.
#[tokio::test]
async fn range_frame_shares_the_sum_across_peers() {
    let (engine, _dir, descriptor) = fixture().await;
    let result = select(
        &engine,
        &descriptor,
        "SELECT id, sum(v) OVER (ORDER BY v \
         RANGE BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW) AS running \
         FROM t ORDER BY id",
    )
    .await;

    // v order: 1 (id 6) → 1; 4 (id 3) → 5; 7 (ids 4,5) → 19; 10 (ids 1,2) → 39.
    // `RANGE … CURRENT ROW` includes the whole peer group at the frame end.
    assert_eq!(
        ch::result_rows(&result),
        vec![
            vec![uint(1), int(39)],
            vec![uint(2), int(39)],
            vec![uint(3), int(5)],
            vec![uint(4), int(19)],
            vec![uint(5), int(19)],
            vec![uint(6), int(1)],
        ]
    );
}

/// T149: `first_value`/`last_value`/`nth_value` read the frame the query names.
#[tokio::test]
async fn first_last_and_nth_value_follow_the_frame() {
    let (engine, _dir, descriptor) = fixture().await;
    let result = select(
        &engine,
        &descriptor,
        "SELECT id, \
         first_value(v) OVER (PARTITION BY g ORDER BY id \
           ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING) AS f, \
         last_value(v) OVER (PARTITION BY g ORDER BY id \
           ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING) AS l, \
         nth_value(v, 2) OVER (PARTITION BY g ORDER BY id \
           ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING) AS n \
         FROM t ORDER BY id",
    )
    .await;

    assert_eq!(
        ch::result_rows(&result),
        vec![
            vec![uint(1), int(10), int(4), int(10)],
            vec![uint(2), int(10), int(4), int(10)],
            vec![uint(3), int(10), int(4), int(10)],
            vec![uint(4), int(7), int(1), int(7)],
            vec![uint(5), int(7), int(1), int(7)],
            vec![uint(6), int(7), int(1), int(7)],
        ]
    );
}

/// T149: aggregate windows over a whole partition without an `ORDER BY`.
#[tokio::test]
async fn aggregate_windows_cover_the_whole_partition() {
    let (engine, _dir, descriptor) = fixture().await;
    let result = select(
        &engine,
        &descriptor,
        "SELECT id, count() OVER (PARTITION BY g) AS c, \
         min(v) OVER (PARTITION BY g) AS mn, max(v) OVER (PARTITION BY g) AS mx, \
         avg(v) OVER (PARTITION BY g) AS av, any(v) OVER (PARTITION BY g) AS a1, \
         anyLast(v) OVER (PARTITION BY g) AS a2 FROM t ORDER BY id",
    )
    .await;

    let rows = ch::result_rows(&result);
    let expected = [
        (3u64, 4i64, 10i64, 8.0, 10i64, 4i64),
        (3, 4, 10, 8.0, 10, 4),
        (3, 4, 10, 8.0, 10, 4),
        (3, 1, 7, 5.0, 7, 1),
        (3, 1, 7, 5.0, 7, 1),
        (3, 1, 7, 5.0, 7, 1),
    ];
    assert_eq!(rows.len(), expected.len());
    for (row, (count, min, max, avg, any, any_last)) in rows.iter().zip(expected) {
        assert_eq!(row[1], uint(count), "{rows:?}");
        assert_eq!(row[2], int(min), "{rows:?}");
        assert_eq!(row[3], int(max), "{rows:?}");
        assert_eq!(row[4], LiteralValue::Float(avg), "{rows:?}");
        assert_eq!(row[5], int(any), "{rows:?}");
        assert_eq!(row[6], int(any_last), "{rows:?}");
    }
}

/// T149/FR-CH-179: a numeric `RANGE` offset is refused before execution.
#[test]
fn numeric_range_offset_is_refused_48() {
    let error = ch::plan_for(
        "SELECT id, sum(v) OVER (ORDER BY id RANGE BETWEEN 1 PRECEDING AND CURRENT ROW) FROM t",
        &ch::stub("t"),
        "default",
        "default",
    )
    .expect_err("a numeric RANGE offset must refuse");
    assert_eq!(error.code, 48, "{error}");
    assert!(
        error.message.to_ascii_lowercase().contains("range"),
        "{error}"
    );
}

/// T149/NFR-CH-002: past the declared sort budget the window stage refuses `241`
/// instead of buffering without a limit.
#[tokio::test]
async fn window_budget_refuses_241() {
    let mut config = ColumnarEngineConfig::default();
    config.sort_max_bytes = 64;
    let (engine, _dir) = ch::open_engine_with(config).await;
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

    let error = ch::run(
        &engine,
        plan(
            "SELECT id, sum(v) OVER (PARTITION BY g ORDER BY id) FROM t",
            &descriptor,
        ),
    )
    .await
    .expect_err("a window past the budget must refuse");
    let rendered = format!("{error:?}");
    assert!(rendered.contains("clickhouse_code=241"), "{rendered}");
    assert!(rendered.to_ascii_lowercase().contains("window"), "{rendered}");
}

/// T149: a cancelled token stops the window stage before it returns rows.
#[tokio::test]
async fn cancelled_window_stops() {
    use spacestorage_query::error::ExecError;

    let (engine, _dir, descriptor) = fixture().await;
    let cancel = spacestorage_query::CancelToken::new();
    cancel.cancel();
    let error = engine
        .execute_relational(
            "default",
            plan(
                "SELECT id, row_number() OVER (PARTITION BY g ORDER BY id) FROM t",
                &descriptor,
            ),
            cancel,
        )
        .await
        .expect_err("a cancelled window query must not return rows");
    assert_eq!(error, ExecError::Cancelled, "{error}");
}
