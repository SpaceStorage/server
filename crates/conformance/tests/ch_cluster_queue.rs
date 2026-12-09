//! `025` W4 T185 gate: durable replication queue, real
//! `system.replication_queue` rows, lag measurement and catch-up
//! (`FR-CH-143/144/145/210`).
//!
//! The queue is not a test double: a real `ColumnarEngine` replica records an
//! `enqueue` journal record before it pulls, the failed attempt is durable, the
//! entry survives a process restart, and a completed part is tombstoned so it is
//! never pulled twice. Every row asserted here comes through the SQL surface
//! from that journal and from the control-plane applied positions.

#![cfg(feature = "ch-cluster")]

mod support;

use std::sync::Arc;

use support::ch_cluster::{assert_ok, rows, ClusterLab};

use spacestorage_columnar::part_transfer::{
    pull_part, PartPullOptions, PartPullResult, PartTransferEndpoint,
};
use spacestorage_query::relational::LiteralValue;

/// A two-replica shard: `n0` and `n1` are replicas of shard 0, so a part
/// published by `n0` is a committed part `n1` is missing.
async fn replicated_lab() -> ClusterLab {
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
    lab
}

/// Insert on `n0`, flush one immutable part and publish the position through the
/// control plane, so `n1` is genuinely behind.
async fn insert_and_publish(lab: &ClusterLab, values: &str) {
    assert_ok(
        lab.exec(0, &format!("INSERT INTO events (id, v) VALUES {values}"))
            .await,
    );
    lab.nodes[0].engine.flush("default", Some("default"), "events").await.unwrap();
    lab.tick(0).await;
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

fn float(row: &[LiteralValue], position: usize) -> f64 {
    match &row[position] {
        LiteralValue::Float(value) => *value,
        other => panic!("expected a Float at {position}, got {other:?}"),
    }
}

fn detach_source(lab: &ClusterLab) {
    lab.part_fabric.detach(lab.nodes[0].id);
}

fn attach_source(lab: &ClusterLab) {
    let endpoint: Arc<dyn PartTransferEndpoint> = lab.nodes[0].part_endpoint.clone();
    lab.part_fabric.attach(lab.nodes[0].id, endpoint);
}

/// The group high-water position of the published part set.
fn position_of(parts: &[spacestorage_columnar::part_transfer::PartIdentity]) -> u64 {
    parts
        .iter()
        .map(|part| part.seq.saturating_add(1))
        .max()
        .unwrap_or(0)
}

/// A failed pull is a real durable `GET_PART` row naming the source and the
/// exception; lag is measured against the committed position; a successful
/// catch-up drains the queue and makes the part sets identical.
#[tokio::test]
async fn queue_reports_pending_rows_and_lag_until_catch_up() {
    let lab = replicated_lab().await;
    insert_and_publish(&lab, "(1, 10), (2, 20)").await;
    let parts = lab.parts(0, "default", "events").await;
    assert_eq!(parts.len(), 1);
    let committed = position_of(&parts);

    // The source is unreachable, so the catch-up pass must enqueue and fail.
    detach_source(&lab);
    let failed = lab.tick(1).await;
    assert_eq!(failed.enqueued, 1, "{failed:?}");
    assert_eq!(failed.failed, 1, "{failed:?}");
    assert_eq!(failed.pulled, 0, "{failed:?}");
    assert!(lab.parts(1, "default", "events").await.is_empty());

    let queue = rows(
        lab.exec(
            1,
            "SELECT type, part_name, source_replica, num_tries, last_exception, \
             is_currently_executing FROM system.replication_queue",
        )
        .await,
    );
    assert_eq!(queue.len(), 1, "one real pending entry: {queue:?}");
    assert_eq!(text(&queue[0], 0), "GET_PART");
    assert_eq!(text(&queue[0], 1), parts[0].part_name);
    assert_eq!(text(&queue[0], 2), "n0");
    assert!(uint(&queue[0], 3) >= 1, "the attempt is counted");
    assert!(
        text(&queue[0], 4).contains("part_transfer_source_down"),
        "the exception names the cause: {:?}",
        text(&queue[0], 4)
    );
    assert_eq!(uint(&queue[0], 5), 0, "the failed attempt is not in flight");

    // Lag is the committed position minus the replica's applied position.
    let replicas = rows(
        lab.exec(
            0,
            "SELECT replica_name, is_leader, is_readonly, absolute_delay, \
             log_max_index, log_pointer, active_replicas FROM system.replicas",
        )
        .await,
    );
    assert_eq!(replicas.len(), 2, "{replicas:?}");
    let leader = replicas
        .iter()
        .find(|row| text(row, 0) == "n0")
        .expect("n0 is a replica");
    assert_eq!(uint(leader, 1), 1, "n0 is the first ready replica");
    assert_eq!(uint(leader, 2), 0);
    assert_eq!(float(leader, 3), 0.0);
    assert_eq!(uint(leader, 4), committed);
    assert_eq!(uint(leader, 5), committed);
    let behind = replicas
        .iter()
        .find(|row| text(row, 0) == "n1")
        .expect("n1 is a replica");
    assert!(
        float(behind, 3) > 0.0,
        "n1 must report real lag: {behind:?}"
    );
    assert_eq!(uint(behind, 4), committed, "log_max_index is the group tip");
    assert_eq!(uint(behind, 5), 0, "n1 has applied nothing yet");
    assert_eq!(uint(behind, 6), 2, "both replicas are active");

    // Catch-up: the same pass pulls the missing part, the queue drains and the
    // two replicas now hold the identical immutable set.
    attach_source(&lab);
    let caught_up = lab.tick(1).await;
    assert_eq!(caught_up.pulled, 1, "{caught_up:?}");
    assert_eq!(caught_up.failed, 0, "{caught_up:?}");
    assert_eq!(lab.parts(1, "default", "events").await, parts);
    assert!(
        rows(
            lab.exec(1, "SELECT part_name FROM system.replication_queue")
                .await
        )
        .is_empty(),
        "a completed entry is gone from the queue"
    );
    let replicas = rows(
        lab.exec(
            0,
            "SELECT replica_name, absolute_delay, log_pointer FROM system.replicas",
        )
        .await,
    );
    let behind = replicas
        .iter()
        .find(|row| text(row, 0) == "n1")
        .expect("n1 is a replica");
    assert_eq!(float(behind, 1), 0.0, "lag returns to zero: {behind:?}");
    assert_eq!(uint(behind, 2), committed);
}

/// The pending entry is durable: a process restart replays the journal, keeps
/// the entry, retries it with the still-unreachable source, and never loses the
/// acknowledgement boundary.
#[tokio::test]
async fn pending_queue_entry_survives_a_restart() {
    let mut lab = replicated_lab().await;
    insert_and_publish(&lab, "(1, 10), (2, 20)").await;
    let parts = lab.parts(0, "default", "events").await;
    detach_source(&lab);
    let started = lab.tick(1).await;
    assert_eq!(started.failed, 1, "{started:?}");

    let before = rows(
        lab.exec(1, "SELECT part_name, num_tries FROM system.replication_queue")
            .await,
    );
    assert_eq!(before.len(), 1);

    lab.restart_node(1).await;
    let after = rows(
        lab.exec(1, "SELECT part_name, num_tries FROM system.replication_queue")
            .await,
    );
    assert_eq!(after.len(), 1, "the durable entry is replayed: {after:?}");
    assert_eq!(text(&after[0], 0), parts[0].part_name);
    assert!(
        uint(&after[0], 1) >= uint(&before[0], 1),
        "startup retries the entry: before={before:?} after={after:?}"
    );

    // The source returns; startup's queue is drained and the part is published.
    attach_source(&lab);
    let caught_up = lab.tick(1).await;
    assert_eq!(caught_up.pulled, 1, "{caught_up:?}");
    assert_eq!(lab.parts(1, "default", "events").await, parts);
    assert!(
        rows(
            lab.exec(1, "SELECT part_name FROM system.replication_queue")
                .await
        )
        .is_empty()
    );

    // A second pass enqueues nothing and repeats no completed part.
    let idle = lab.tick(1).await;
    assert_eq!(idle.enqueued, 0, "{idle:?}");
    assert_eq!(idle.pulled, 0, "{idle:?}");
    assert_eq!(lab.parts(1, "default", "events").await, parts);
}

/// A crash between the durable part publish and the queue `complete` leaves the
/// entry behind; the retried pull recognises the already-published immutable
/// part by identity, completes the entry and publishes nothing a second time.
#[tokio::test]
async fn retry_after_publish_before_complete_recognises_the_part() {
    let lab = replicated_lab().await;
    insert_and_publish(&lab, "(1, 10), (2, 20)").await;
    let parts = lab.parts(0, "default", "events").await;

    detach_source(&lab);
    lab.tick(1).await;
    attach_source(&lab);

    // The part transfer finished durably, but the queue tombstone did not land.
    let pulled = pull_part(
        &lab.part_fabric,
        lab.nodes[0].id,
        &lab.nodes[1].engine,
        "default",
        "default",
        "events",
        &parts[0],
        &PartPullOptions::default(),
    )
    .await
    .unwrap();
    assert!(matches!(pulled, PartPullResult::Complete(_)), "{pulled:?}");
    assert_eq!(lab.parts(1, "default", "events").await, parts);
    assert_eq!(
        rows(
            lab.exec(1, "SELECT part_name FROM system.replication_queue")
                .await
        )
        .len(),
        1,
        "the entry is still pending after the crash"
    );

    let tick = lab.tick(1).await;
    assert_eq!(tick.pulled, 1, "the retry completes the entry: {tick:?}");
    assert!(
        rows(
            lab.exec(1, "SELECT part_name FROM system.replication_queue")
                .await
        )
        .is_empty()
    );
    assert_eq!(lab.parts(1, "default", "events").await, parts);
    let mut ids: Vec<u64> = rows(lab.exec(1, "SELECT id FROM events").await)
        .into_iter()
        .map(|row| uint(&row, 0))
        .collect();
    ids.sort_unstable();
    assert_eq!(ids, vec![1, 2], "no row was duplicated by the retry");
}

/// `system.replication_queue` is filtered per session namespace: the same
/// journal viewed from another tenant resolves to nothing.
#[tokio::test]
async fn queue_rows_are_filtered_per_namespace() {
    let lab = replicated_lab().await;
    insert_and_publish(&lab, "(1, 10)").await;
    detach_source(&lab);
    lab.tick(1).await;

    let visible = rows(
        lab.exec(1, "SELECT part_name FROM system.replication_queue")
            .await,
    );
    assert_eq!(visible.len(), 1);

    let mut other = lab.session_as(1, "alice", "other");
    let hidden = rows(
        spacestorage_handler_clickhouse::execute_sql_async(
            &mut other,
            "SELECT part_name FROM system.replication_queue",
        )
        .await,
    );
    assert!(
        hidden.is_empty(),
        "another namespace must not see the entry: {hidden:?}"
    );

    let replicas = rows(
        spacestorage_handler_clickhouse::execute_sql_async(
            &mut other,
            "SELECT replica_name FROM system.replicas",
        )
        .await,
    );
    assert!(
        replicas.is_empty(),
        "another namespace owns no table, so no replica row: {replicas:?}"
    );
}
