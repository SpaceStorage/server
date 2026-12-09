//! `025` W4 T190 gate: distributed admission, accounting and backpressure
//! (`FR-CH-137/138/153`).
//!
//! Distributed work is billed once: only the coordinator's initial statement is
//! an `is_initial_query = 1` row, and its counters already sum every shard. A
//! shard fragment is diagnostic detail (`is_initial_query = 0`). The coordinator
//! bounds in-flight shard requests, so one paused shard holds a real slot while
//! the same node keeps answering other statements; a per-shard timeout is the
//! named `159`, a full node budget is `202`, and a result over the declared row
//! cap is `241`.

#![cfg(feature = "ch-cluster")]

mod support;

use support::ch::plan_for_tables;
use support::ch_cluster::{assert_ok, exception, rows, ClusterLab};

use spacestorage_handler_clickhouse::ClickHouseReply;
use spacestorage_query::capability::{ColumnarCatalog, ColumnarResult};
use spacestorage_query::relational::{LiteralValue, RelationalPlan};
use spacestorage_query::{CancelToken, ExecError};

const CREATE_EVENTS: &str =
    "CREATE TABLE events (id UInt64, v Int64) ENGINE = MergeTree() ORDER BY id";
const CREATE_DIST: &str = "CREATE TABLE dist (id UInt64, v Int64) \
     ENGINE = Distributed('lab', 'default', 'events')";
const SELECT_DIST: &str = "SELECT id, v FROM dist ORDER BY id";

/// Two shards, one row per shard behind the `Distributed` table.
async fn two_shards() -> ClusterLab {
    let lab = ClusterLab::boot(2).await;
    lab.create_on_all(CREATE_EVENTS).await;
    assert_ok(lab.exec(0, "INSERT INTO events VALUES (1, 10)").await);
    assert_ok(lab.exec(1, "INSERT INTO events VALUES (2, 20)").await);
    assert_ok(lab.exec(0, CREATE_DIST).await);
    lab
}

fn plan(lab: &ClusterLab, sql: &str) -> RelationalPlan {
    let descriptor = lab
        .coordinator()
        .engine
        .table_info("default", Some("default"), "dist")
        .unwrap();
    plan_for_tables(sql, std::slice::from_ref(&descriptor), "default", "default").unwrap()
}

fn columnar(reply: ClickHouseReply) -> ColumnarResult {
    match reply {
        ClickHouseReply::Columnar { result, .. } => result,
        other => panic!("expected a columnar result, got {other:?}"),
    }
}

fn text(row: &[LiteralValue], position: usize) -> &str {
    match &row[position] {
        LiteralValue::String(text) => text,
        other => panic!("expected a String at {position}, got {other:?}"),
    }
}

fn uint(row: &[LiteralValue], position: usize) -> u64 {
    match &row[position] {
        LiteralValue::UInt(value) => *value,
        other => panic!("expected a UInt at {position}, got {other:?}"),
    }
}

async fn query_log(lab: &ClusterLab, index: usize) -> Vec<Vec<LiteralValue>> {
    rows(lab.exec(index, "SELECT is_initial_query, read_rows, query FROM system.query_log").await)
}

/// Only the coordinator's initial statement is billable; its counters already
/// sum the shards, so the same rows are never counted twice.
#[tokio::test]
async fn a_distributed_select_is_billed_once_and_counters_sum_the_shards() {
    let lab = two_shards().await;

    let result = columnar(lab.exec(0, SELECT_DIST).await);
    assert_eq!(result.rows, 2, "both shard rows are merged");
    assert_eq!(
        result.counters.rows_read, 2,
        "the coordinator counter sums one read row per shard"
    );

    // Coordinator query log: exactly one initial row for the user statement,
    // carrying the merged `read_rows`.
    let coordinator = query_log(&lab, 0).await;
    let initial: Vec<&Vec<LiteralValue>> = coordinator
        .iter()
        .filter(|row| uint(row, 0) == 1 && text(row, 2) == SELECT_DIST)
        .collect();
    assert_eq!(
        initial.len(),
        1,
        "one initial row for one statement: {coordinator:?}"
    );
    assert_eq!(uint(initial[0], 1), 2, "the billed row sums both shards");

    // The coordinator's own shard fragment is detail, not a second bill.
    let fragment: Vec<&Vec<LiteralValue>> = coordinator
        .iter()
        .filter(|row| uint(row, 0) == 0 && text(row, 2).starts_with("distributed fragment"))
        .collect();
    assert_eq!(fragment.len(), 1, "{coordinator:?}");
    assert_eq!(uint(fragment[0], 1), 1, "shard 0 read its one row");

    // The remote shard logs the same kind of non-billable detail and never an
    // initial row for the coordinator's statement.
    let remote = query_log(&lab, 1).await;
    assert!(
        remote
            .iter()
            .all(|row| !(uint(row, 0) == 1 && text(row, 2) == SELECT_DIST)),
        "the non-coordinating shard never owns the initial row: {remote:?}"
    );
    let remote_fragment: Vec<&Vec<LiteralValue>> = remote
        .iter()
        .filter(|row| uint(row, 0) == 0 && text(row, 2).starts_with("distributed fragment"))
        .collect();
    assert_eq!(remote_fragment.len(), 1, "{remote:?}");
    assert_eq!(uint(remote_fragment[0], 1), 1, "shard 1 read its one row");

    // Every admission token is released once the statement finishes.
    for index in 0..2 {
        assert_eq!(
            lab.nodes[index].engine.admission().in_flight(),
            0,
            "node {index} released its slots"
        );
    }
}

/// A full node budget refuses the distributed statement by name `202`; every
/// held slot is returned afterwards.
#[tokio::test]
async fn a_full_node_admission_budget_refuses_202() {
    let lab = two_shards().await;
    let engine = lab.coordinator().engine.clone();
    // The node budget is larger than one namespace's budget, so fill it with
    // whole namespaces and leave `default` room to reach the node-level cap.
    let mut held = Vec::new();
    let mut filler = 0u32;
    while (held.len() as u32) < spacestorage_query::admission::DEFAULT_MAX_CONCURRENT_PER_NODE {
        let namespace = format!("filler-{filler}");
        for _ in 0..spacestorage_query::admission::DEFAULT_MAX_CONCURRENT_PER_NAMESPACE {
            held.push(engine.admission().try_acquire(&namespace, 0).unwrap());
        }
        filler += 1;
    }
    assert_eq!(
        engine.admission().in_flight(),
        spacestorage_query::admission::DEFAULT_MAX_CONCURRENT_PER_NODE,
        "the node budget is full"
    );

    let refusal = exception(lab.exec(0, SELECT_DIST).await);
    assert_eq!(refusal.code, 202, "{refusal:?}");
    assert_eq!(refusal.name, "TOO_MANY_SIMULTANEOUS_QUERIES", "{refusal:?}");
    assert!(
        refusal.message.contains("concurrent_queries"),
        "the refusal names the limit: {refusal:?}"
    );

    drop(held);
    assert_eq!(engine.admission().in_flight(), 0);
    // The budget is usable again.
    assert_eq!(rows(lab.exec(0, "SELECT id FROM dist").await).len(), 2);
}

/// A result over the declared row cap is the named `241 MEMORY_LIMIT_EXCEEDED`;
/// the node budget is what refuses it, not a silent truncation.
#[tokio::test]
async fn a_result_over_the_row_cap_refuses_241() {
    let lab = ClusterLab::boot(1).await;
    assert_ok(lab.exec(0, CREATE_EVENTS).await);
    assert_ok(
        lab.exec(0, "INSERT INTO events VALUES (1, 10), (2, 20)")
            .await,
    );

    let refusal = exception(
        lab.exec(
            0,
            "SELECT id FROM events SETTINGS spacestorage_max_result_rows = 1",
        )
        .await,
    );
    assert_eq!(refusal.code, 241, "{refusal:?}");
    assert_eq!(refusal.name, "MEMORY_LIMIT_EXCEEDED", "{refusal:?}");
    assert!(
        refusal.message.contains("max_result_rows"),
        "the refusal names the cap: {refusal:?}"
    );
}

/// A shard that overruns the per-shard timeout fails the statement with the
/// named `159` and receives a cancel frame before the failure returns.
#[tokio::test]
async fn a_slow_shard_times_out_as_named_159() {
    let lab = two_shards().await;
    let engine = lab.coordinator().engine.clone();
    let mut query = plan(&lab, SELECT_DIST);
    query.settings.insert(
        "spacestorage_distributed_shard_timeout_ms".into(),
        "10".into(),
    );
    let shard = lab.endpoint(0);
    let pause = shard.pause_next_execution();

    let task = tokio::spawn({
        let engine = engine.clone();
        async move {
            support::ch::run_with_query_cancel(
                &engine,
                query,
                SELECT_DIST,
                "alice",
                CancelToken::new(),
            )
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
    assert!(message.contains("shard_timeout"), "named timeout: {message}");
    assert!(
        shard.cancels() >= 1,
        "the timed-out shard received a cancel frame"
    );
    assert_eq!(shard.executions(), 0, "the paused shard never completed");
}

/// `max_in_flight = 1` keeps the second shard from starting while the first is
/// paused; the same coordinator still serves another query, and the paused
/// statement can be cancelled without waiting for the slow shard.
#[tokio::test]
async fn backpressure_bounds_in_flight_shards_and_the_coordinator_stays_live() {
    let lab = two_shards().await;
    let engine = lab.coordinator().engine.clone();
    let mut query = plan(&lab, SELECT_DIST);
    query.settings.insert(
        "spacestorage_distributed_max_in_flight_shards".into(),
        "1".into(),
    );
    let cancel = CancelToken::new();
    let shard0 = lab.endpoint(0);
    let pause = shard0.pause_next_execution();

    let slow = tokio::spawn({
        let engine = engine.clone();
        let cancel = cancel.clone();
        async move {
            support::ch::run_with_query_cancel(&engine, query, SELECT_DIST, "alice", cancel)
                .await
        }
    });
    pause.started().await;
    // The one permit is held by the paused fragment, so the second shard never
    // receives a frame.
    for _ in 0..32 {
        tokio::task::yield_now().await;
    }
    assert_eq!(
        lab.endpoint(1).executions(),
        0,
        "only one shard request is in flight"
    );
    assert!(!slow.is_finished(), "the first statement is still paused");

    // Another statement is served by the same coordinator while the slow one
    // holds its slot.
    let served = rows(lab.exec(0, SELECT_DIST).await);
    assert_eq!(served.len(), 2, "the coordinator still answers other queries");
    assert!(!slow.is_finished(), "the paused statement is unaffected");

    // Cancel the slow statement: it returns `Cancelled` promptly and the
    // paused shard receives the cancel frame.
    cancel.cancel();
    let outcome = slow.await.unwrap();
    assert!(
        matches!(outcome, Err(ExecError::Cancelled)),
        "expected Cancelled, got {outcome:?}"
    );
    assert!(shard0.cancels() >= 1, "the stuck shard was cancelled");
    assert_eq!(
        engine.admission().in_flight(),
        0,
        "the cancelled statement released its admission slot"
    );
}

/// Replicated state is accounted once per node: a caught-up replica holds the
/// same part set as the source and the transfer is never billed as a second
/// initial statement.
#[tokio::test]
async fn replication_transfer_is_accounted_once_and_not_rebilled() {
    let lab = ClusterLab::boot(2).await;
    lab.declare_shards("lab", &[vec![0, 1]]).await;
    for index in 0..2 {
        assert_ok(
            lab.exec(
                index,
                &format!(
                    "CREATE TABLE events (id UInt64, v Int64) \
                     ENGINE = ReplicatedMergeTree('/clickhouse/tables/{{shard}}/events', 'n{index}') \
                     ORDER BY id"
                ),
            )
            .await,
        );
    }
    assert_ok(lab.exec(0, "INSERT INTO events (id, v) VALUES (1, 10)").await);
    lab.nodes[0].engine.flush("default", Some("default"), "events").await.unwrap();
    lab.tick(0).await;

    // A failed pull leaves a durable queue entry; the retry drains it.
    lab.part_fabric.detach(lab.nodes[0].id);
    let failed = lab.tick(1).await;
    assert_eq!(failed.failed, 1, "{failed:?}");
    let source: std::sync::Arc<dyn spacestorage_columnar::part_transfer::PartTransferEndpoint> =
        lab.nodes[0].part_endpoint.clone();
    lab.part_fabric.attach(lab.nodes[0].id, source);
    let caught_up = lab.tick(1).await;
    assert_eq!(caught_up.pulled, 1, "{caught_up:?}");

    assert_eq!(
        lab.parts(1, "default", "events").await,
        lab.parts(0, "default", "events").await,
        "the replica holds the identical part set, counted once"
    );

    // The transfer is engine-internal: no initial query row was created for it
    // on the replica that pulled.
    let logs = query_log(&lab, 1).await;
    let pull_initial = logs
        .iter()
        .filter(|row| {
            uint(row, 0) == 1
                && (text(row, 2).to_ascii_lowercase().contains("pull")
                    || text(row, 2).to_ascii_lowercase().contains("replication"))
        })
        .count();
    assert_eq!(
        pull_initial, 0,
        "replication traffic is not billed as an initial statement: {logs:?}"
    );
    for index in 0..2 {
        assert_eq!(
            lab.nodes[index].engine.admission().in_flight(),
            0,
            "node {index} holds no admission slot after catch-up"
        );
    }
}
