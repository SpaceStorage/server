//! `025` W4 T181 gate: distributed cancellation and retry policy
//! (`FR-CH-129/130`).
//!
//! A cancelled coordinator sends a cancel frame to every shard that may still be
//! running, a shard that overruns the declared timeout is cancelled before the
//! failure is returned, and a read retries the next ready replica while a
//! non-idempotent write is never retried.

#![cfg(feature = "ch-cluster")]

mod support;

use support::ch::{plan_for_tables, run_with_query_cancel};
use support::ch_cluster::{assert_ok, exception, rows, ClusterLab};

use spacestorage_query::capability::ColumnarCatalog;
use spacestorage_query::distributed::{
    retry_allowed, Idempotency, StatementClass,
};
use spacestorage_query::relational::LiteralValue;
use spacestorage_query::{CancelToken, ExecError};

const CREATE_EVENTS: &str =
    "CREATE TABLE events (id UInt64, v Int64) ENGINE = MergeTree() ORDER BY id";
const CREATE_DIST: &str = "CREATE TABLE dist (id UInt64, v Int64) \
     ENGINE = Distributed('lab', 'default', 'events')";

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

/// `FR-CH-130`: the one retry rule — reads retry, non-idempotent writes never do.
#[test]
fn retry_policy_is_per_statement_class() {
    assert!(retry_allowed(StatementClass::Read, Idempotency::NonIdempotent));
    assert!(!retry_allowed(
        StatementClass::Write,
        Idempotency::NonIdempotent
    ));
    assert!(retry_allowed(StatementClass::Write, Idempotency::Idempotent));
}

/// `FR-CH-129`: cancelling the statement sends a cancel frame to the shard that
/// is genuinely in flight and returns `Cancelled` instead of a partial answer.
#[tokio::test]
async fn cancelling_the_coordinator_cancels_an_in_flight_shard() {
    let lab = two_shards().await;
    let engine = lab.coordinator().engine.clone();
    let query = plan(&lab, "SELECT id FROM dist");
    let cancel = CancelToken::new();
    let shard = lab.endpoint(1);
    let pause = shard.pause_next_execution();

    let task = {
        let engine = engine.clone();
        let cancel = cancel.clone();
        tokio::spawn(async move {
            run_with_query_cancel(&engine, query, "SELECT id FROM dist", "alice", cancel).await
        })
    };

    // The fragment is paused *inside* the shard; cancel then proves the frame
    // reaches an execution that is really running.
    pause.started().await;
    cancel.cancel();
    let outcome = task.await.unwrap();

    assert!(
        matches!(outcome, Err(ExecError::Cancelled)),
        "expected Cancelled, got {outcome:?}"
    );
    assert!(
        shard.cancels() >= 1,
        "the paused shard received a cancel frame, got {}",
        shard.cancels()
    );
    assert_eq!(
        shard.executions(),
        0,
        "the cancelled fragment never completed an execution"
    );
}

/// `FR-CH-129`: a shard that overruns the declared timeout is cancelled before
/// the coordinator reports `159`.
#[tokio::test]
async fn timeout_cancels_the_shard_and_names_shard_timeout() {
    let lab = two_shards().await;
    let engine = lab.coordinator().engine.clone();
    let mut query = plan(&lab, "SELECT id FROM dist");
    query
        .settings
        .insert("spacestorage_distributed_shard_timeout_ms".into(), "10".into());
    let shard = lab.endpoint(0);
    let pause = shard.pause_next_execution();

    let task = tokio::spawn({
        let engine = engine.clone();
        async move {
            run_with_query_cancel(&engine, query, "SELECT id FROM dist", "alice", CancelToken::new())
                .await
        }
    });
    pause.started().await;
    let outcome = task.await.unwrap();

    let message = match outcome {
        Err(error) => error.to_string(),
        Ok(result) => panic!("expected a timeout, got {} rows", result.rows),
    };
    assert!(message.contains("clickhouse_code=159"), "{message}");
    assert!(
        message.contains("shard_timeout"),
        "the failure names the timeout: {message}"
    );
    assert!(
        shard.cancels() >= 1,
        "the timed-out shard received a cancel frame, got {}",
        shard.cancels()
    );
    // The pause was never released, so the shard did not finish a result.
    assert_eq!(shard.executions(), 0);
}

/// `FR-CH-130`: a read retries the next ready replica when the first cannot be
/// contacted, so one lost replica does not lose the shard.
#[tokio::test]
async fn read_retries_the_next_ready_replica() {
    let lab = ClusterLab::boot(2).await;
    // One shard, two replicas: node 0 primary, node 1 standby.
    lab.declare_shards("lab", &[vec![0, 1]]).await;
    lab.create_on_all(CREATE_EVENTS).await;
    // A replicated shard: both replicas hold the same rows.
    assert_ok(lab.exec(0, "INSERT INTO events VALUES (1, 10), (2, 20)").await);
    assert_ok(lab.exec(1, "INSERT INTO events VALUES (1, 10), (2, 20)").await);
    assert_ok(lab.exec(0, CREATE_DIST).await);

    // Detach the primary from the fabric; the standby still serves the shard.
    lab.fabric.detach(lab.nodes[0].id);
    let engine = lab.coordinator().engine.clone();
    let query = plan(&lab, "SELECT id FROM dist ORDER BY id");
    let result = run_with_query_cancel(&engine, query, "SELECT id FROM dist", "alice", CancelToken::new())
        .await
        .expect("the read retries the standby replica");
    let got = support::ch::result_rows(&result);
    let ids: Vec<u64> = got
        .iter()
        .map(|row| match &row[0] {
            LiteralValue::UInt(value) => *value,
            other => panic!("expected a UInt id, got {other:?}"),
        })
        .collect();
    assert_eq!(ids, vec![1, 2]);
    assert_eq!(
        lab.endpoint(1).executions(),
        1,
        "the standby executed the retried fragment"
    );
    assert_eq!(
        lab.endpoint(0).executions(),
        0,
        "the detached primary never executed"
    );
}

/// Without a replica to retry, the same failure is reported as a named `159`
/// rather than a silent partial read.
#[tokio::test]
async fn exhausted_retries_fail_the_statement() {
    let lab = ClusterLab::boot(2).await;
    lab.declare_shards("lab", &[vec![0, 1]]).await;
    lab.create_on_all(CREATE_EVENTS).await;
    assert_ok(lab.exec(0, "INSERT INTO events VALUES (1, 10)").await);
    assert_ok(lab.exec(0, CREATE_DIST).await);
    lab.fabric.detach(lab.nodes[0].id);
    lab.fabric.detach(lab.nodes[1].id);

    let refusal = exception(lab.exec(0, "SELECT id FROM dist").await);
    assert_eq!(refusal.code, 159, "{refusal:?}");
    assert!(
        refusal.message.contains("shard_unavailable")
            || refusal.message.contains("distributed_shard_failure"),
        "the failure is named: {:?}",
        refusal.message
    );
}

/// `rows` is re-exported for symmetry with the other cluster gates; keep the
/// import used on a small sanity read.
#[tokio::test]
async fn merged_rows_are_decoded_through_the_shared_helper() {
    let lab = two_shards().await;
    let got = rows(lab.exec(0, "SELECT id FROM dist ORDER BY id").await);
    assert_eq!(got.len(), 2, "{got:?}");
}
