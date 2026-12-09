//! `025` W4 T182 gate: partial-shard failure (`FR-CH-131`).
//!
//! By default one failed shard fails the whole statement with a named `159` that
//! lists the shard. With `spacestorage_skip_unavailable_shards = 1` inside the
//! declared failed-shard budget the statement returns an **explicitly marked**
//! partial result and records `distributed_partial_result=1` in the query log; a
//! silent truncation is never returned.

#![cfg(feature = "ch-cluster")]

mod support;

use support::ch::{plan_for_tables, run_with_query_cancel};
use support::ch_cluster::{assert_ok, exception, ClusterLab};

use spacestorage_handler_clickhouse::ClickHouseReply;
use spacestorage_query::capability::ColumnarCatalog;
use spacestorage_query::relational::LiteralValue;
use spacestorage_query::CancelToken;

const CREATE_EVENTS: &str =
    "CREATE TABLE events (id UInt64, v Int64) ENGINE = MergeTree() ORDER BY id";
const CREATE_DIST: &str = "CREATE TABLE dist (id UInt64, v Int64) \
     ENGINE = Distributed('lab', 'default', 'events')";
const SKIP: &str = "spacestorage_skip_unavailable_shards";
const BUDGET: &str = "spacestorage_max_unavailable_shards";

async fn two_shards() -> ClusterLab {
    let lab = ClusterLab::boot(2).await;
    lab.create_on_all(CREATE_EVENTS).await;
    assert_ok(lab.exec(0, "INSERT INTO events VALUES (1, 10)").await);
    assert_ok(lab.exec(1, "INSERT INTO events VALUES (2, 20)").await);
    assert_ok(lab.exec(0, CREATE_DIST).await);
    lab
}

fn plan(lab: &ClusterLab, sql: &str) -> spacestorage_query::relational::RelationalPlan {
    let descriptor = lab
        .coordinator()
        .engine
        .table_info("default", Some("default"), "dist")
        .unwrap();
    plan_for_tables(sql, std::slice::from_ref(&descriptor), "default", "default").unwrap()
}

fn ids(result: &spacestorage_query::capability::ColumnarResult) -> Vec<u64> {
    support::ch::result_rows(result)
        .iter()
        .map(|row| match &row[0] {
            LiteralValue::UInt(value) => *value,
            other => panic!("expected a UInt id, got {other:?}"),
        })
        .collect()
}

/// Default (`skip = 0`): a failed shard fails the whole statement, naming the
/// shard, and no rows are returned.
#[tokio::test]
async fn failed_shard_fails_the_statement_by_default() {
    let lab = two_shards().await;
    lab.fabric.detach(lab.nodes[1].id);

    let refusal = exception(lab.exec(0, "SELECT id FROM dist").await);
    assert_eq!(refusal.code, 159, "{refusal:?}");
    assert!(
        refusal.message.contains("shard_unavailable")
            || refusal.message.contains("distributed_shard_failure"),
        "the refusal is named: {:?}",
        refusal.message
    );
    assert!(
        refusal.message.contains("shard 1") || refusal.message.contains("\"1\""),
        "the refusal names the failed shard: {:?}",
        refusal.message
    );
}

/// Opt-in: the reachable shard's rows come back, the result is explicitly marked
/// partial and the query log carries the same marker.
#[tokio::test]
async fn opt_in_partial_result_is_marked_and_logged() {
    let lab = two_shards().await;
    // Shard 1 has no ready replica at plan time, so it contributes no fragment.
    lab.set_member_status(
        1,
        spacestorage_controlplane::cluster::MemberStatus::Dead,
    )
    .await;

    let engine = lab.coordinator().engine.clone();
    let mut query = plan(&lab, "SELECT id FROM dist");
    query.settings.insert(SKIP.into(), "1".into());
    query.settings.insert(BUDGET.into(), "1".into());
    let result = run_with_query_cancel(
        &engine,
        query,
        "SELECT id FROM dist",
        "alice",
        CancelToken::new(),
    )
    .await
    .expect("a single failed shard is inside the declared budget");

    assert_eq!(
        result.tag, "select_partial",
        "a partial answer is never tagged as a complete select"
    );
    assert_eq!(ids(&result), vec![1], "only the reachable shard's rows");

    let snapshot = engine.logs().snapshot();
    let row = snapshot
        .query_log
        .iter()
        .find(|row| row.query == "SELECT id FROM dist")
        .expect("the statement has a finish row");
    assert_eq!(row.exception_code, 0, "{row:?}");
    assert_eq!(row.result_rows, 1);
    assert!(
        row.settings.contains("distributed_partial_result=1"),
        "the query log records the partial marker: {:?}",
        row.settings
    );
}

/// An execute-time failure (the endpoint is gone although the topology said
/// ready) is also eligible for the marked partial result inside the budget.
#[tokio::test]
async fn execute_time_shard_failure_can_be_partial_within_budget() {
    let lab = two_shards().await;
    lab.fabric.detach(lab.nodes[1].id);
    let engine = lab.coordinator().engine.clone();
    let mut query = plan(&lab, "SELECT id FROM dist");
    query.settings.insert(SKIP.into(), "1".into());
    query.settings.insert(BUDGET.into(), "1".into());

    let result = run_with_query_cancel(
        &engine,
        query,
        "SELECT id FROM dist",
        "alice",
        CancelToken::new(),
    )
    .await
    .expect("the failed shard is within the budget");
    assert_eq!(result.tag, "select_partial");
    assert_eq!(ids(&result), vec![1]);
}

/// The opt-in is still bounded: a failure above `spacestorage_max_unavailable_shards`
/// is a named `159` and no rows are returned.
#[tokio::test]
async fn partial_result_above_the_budget_is_refused() {
    let lab = two_shards().await;
    lab.set_member_status(
        1,
        spacestorage_controlplane::cluster::MemberStatus::Dead,
    )
    .await;

    let engine = lab.coordinator().engine.clone();
    let mut query = plan(&lab, "SELECT id FROM dist");
    query.settings.insert(SKIP.into(), "1".into());
    query.settings.insert(BUDGET.into(), "0".into());
    let error = run_with_query_cancel(
        &engine,
        query,
        "SELECT id FROM dist",
        "alice",
        CancelToken::new(),
    )
    .await
    .expect_err("a zero budget refuses any failed shard");
    let message = error.to_string();
    assert!(message.contains("clickhouse_code=159"), "{message}");
    assert!(
        message.contains("partial_shard_budget_exceeded"),
        "the refusal is named: {message}"
    );
}

/// No path returns a silently truncated complete-looking result: with the
/// default settings a detached shard is an exception, never a short `select`.
#[tokio::test]
async fn there_is_no_silent_truncation() {
    let lab = two_shards().await;
    lab.fabric.detach(lab.nodes[1].id);
    match lab.exec(0, "SELECT id FROM dist").await {
        ClickHouseReply::Exception(exception) => {
            assert_eq!(exception.code, 159, "{exception:?}");
        }
        ClickHouseReply::Columnar { result, .. } => {
            panic!(
                "a failed shard must not return a complete-tagged result, got tag {} rows {}",
                result.tag, result.rows
            );
        }
        other => panic!("expected an exception, got {other:?}"),
    }
}

/// A marked partial result has the expected row shape; the helper still decodes
/// the reachable shard through the shared row decoder.
#[tokio::test]
async fn partial_rows_are_decoded_through_the_shared_helper() {
    let lab = two_shards().await;
    lab.set_member_status(
        1,
        spacestorage_controlplane::cluster::MemberStatus::Dead,
    )
    .await;
    let engine = lab.coordinator().engine.clone();
    let mut query = plan(&lab, "SELECT id, v FROM dist");
    query.settings.insert(SKIP.into(), "1".into());
    query.settings.insert(BUDGET.into(), "1".into());
    let result = run_with_query_cancel(
        &engine,
        query,
        "SELECT id, v FROM dist",
        "alice",
        CancelToken::new(),
    )
    .await
    .unwrap();
    let got = support::ch::result_rows(&result);
    assert_eq!(got, vec![vec![LiteralValue::UInt(1), LiteralValue::Int(10)]]);
}
