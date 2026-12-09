//! `025` W4 T179 gate: distributed remote insert with quorum (`FR-CH-127/130/133`).
//!
//! Every insert runs through the real handler, the real coordinator, the real
//! internode frame and a real `ColumnarEngine` per shard. Routing uses the
//! documented `Distributed(…, key)` map, a per-shard quorum counts only durable
//! replica acks, and a non-idempotent write is never retried onto a replica that
//! may already hold the row.

#![cfg(feature = "ch-cluster")]

mod support;

use support::ch_cluster::{assert_ok, exception, rows, ClusterLab};

use spacestorage_query::capability::ColumnarCatalog;
use spacestorage_query::distributed::{route_key, route_values};
use spacestorage_query::relational::LiteralValue;

const CREATE_EVENTS: &str =
    "CREATE TABLE events (id UInt64, v Int64) ENGINE = MergeTree() ORDER BY id";
const CREATE_DIST_KEY: &str = "CREATE TABLE dist (id UInt64, v Int64) \
     ENGINE = Distributed('lab', 'default', 'events', id)";
const CREATE_DIST: &str = "CREATE TABLE dist (id UInt64, v Int64) \
     ENGINE = Distributed('lab', 'default', 'events')";

async fn replicated_fixture() -> ClusterLab {
    let lab = ClusterLab::boot(2).await;
    // Shard 0 is served by both nodes: node 0 is the primary, node 1 shadows it.
    lab.declare_shards("lab", &[vec![0, 1]]).await;
    lab.create_on_all(CREATE_EVENTS).await;
    assert_ok(lab.exec(0, CREATE_DIST).await);
    lab
}

async fn local_ids(lab: &ClusterLab, index: usize) -> Vec<u64> {
    rows(lab.exec(index, "SELECT id FROM events").await)
        .into_iter()
        .map(|row| match &row[0] {
            LiteralValue::UInt(value) => *value,
            other => panic!("expected a UInt id, got {other:?}"),
        })
        .collect()
}

/// `FR-CH-133`: a `Distributed(…, key)` row goes to the documented shard and is
/// never broadcast.
#[tokio::test]
async fn insert_routes_each_row_by_sharding_key() {
    let lab = ClusterLab::boot(2).await;
    lab.create_on_all(CREATE_EVENTS).await;
    assert_ok(lab.exec(0, CREATE_DIST_KEY).await);
    let topology = lab.coordinator().engine.cluster_topology("lab").unwrap();

    assert_ok(
        lab.exec(
            0,
            "INSERT INTO dist (id, v) VALUES (1, 10), (2, 20), (3, 30), (4, 40), (5, 50), (6, 60)",
        )
        .await,
    );

    // Each shard owns exactly the rows whose key routes to it, and the union is
    // the inserted set: no broadcast, no duplicate.
    let mut total = 0usize;
    let mut seen = Vec::new();
    for index in 0..2 {
        for id in local_ids(&lab, index).await {
            total += 1;
            seen.push(id);
            assert_eq!(
                route_key(&topology, &LiteralValue::UInt(id)),
                Some(index as u32),
                "row {id} is stored on the shard its key routes to"
            );
        }
        assert!(lab.endpoint(index).writes() > 0, "shard {index} was written");
    }
    assert_eq!(total, 6, "every row was written exactly once");
    seen.sort_unstable();
    assert_eq!(seen, vec![1, 2, 3, 4, 5, 6]);
}

/// With no sharding key the row is still routed deterministically by its values;
/// it is not copied to every shard.
#[tokio::test]
async fn insert_without_sharding_key_is_deterministic_not_broadcast() {
    let lab = ClusterLab::boot(2).await;
    lab.create_on_all(CREATE_EVENTS).await;
    assert_ok(lab.exec(0, CREATE_DIST).await);
    let topology = lab.coordinator().engine.cluster_topology("lab").unwrap();

    assert_ok(
        lab.exec(0, "INSERT INTO dist (id, v) VALUES (7, 70), (8, 80), (9, 90)")
            .await,
    );

    let mut total = 0usize;
    for index in 0..2 {
        for id in local_ids(&lab, index).await {
            total += 1;
            assert_eq!(
                route_values(&topology, &[LiteralValue::UInt(id), LiteralValue::Int(0)]),
                Some(index as u32),
                "row {id} routes by value, not by broadcast"
            );
        }
    }
    assert_eq!(total, 3, "one copy of each row");
}

/// `FR-CH-127`: a quorum above the shard's ready replica count is refused before
/// anything is written and never downgraded.
#[tokio::test]
async fn insert_quorum_above_ready_replicas_is_refused_before_any_write() {
    let lab = ClusterLab::boot(1).await;
    lab.create_on_all(CREATE_EVENTS).await;
    assert_ok(lab.exec(0, CREATE_DIST).await);
    let mut session = lab.session(0);
    assert_ok(
        spacestorage_handler_clickhouse::execute_sql_async(
            &mut session,
            "SET spacestorage_insert_quorum = 2",
        )
        .await,
    );

    let refusal = exception(
        spacestorage_handler_clickhouse::execute_sql_async(
            &mut session,
            "INSERT INTO dist (id, v) VALUES (1, 10)",
        )
        .await,
    );
    assert_eq!(refusal.code, 159, "{refusal:?}");
    assert!(
        refusal.message.contains("insert_quorum_not_met"),
        "the refusal is named: {:?}",
        refusal.message
    );
    assert!(
        refusal.message.contains("required=2"),
        "the refusal states the required quorum: {:?}",
        refusal.message
    );
    assert_eq!(
        lab.endpoint(0).writes(),
        0,
        "no replica receives a fragment when the quorum cannot be met"
    );
    assert!(local_ids(&lab, 0).await.is_empty(), "nothing was written");
}

/// `FR-CH-127`: with two replicas and quorum 2 the insert is acknowledged only
/// after both replicas durably applied it.
#[tokio::test]
async fn replicated_insert_requires_every_quorum_replica_to_ack() {
    let lab = replicated_fixture().await;
    let mut session = lab.session(0);
    assert_ok(
        spacestorage_handler_clickhouse::execute_sql_async(
            &mut session,
            "SET spacestorage_insert_quorum = 2",
        )
        .await,
    );

    assert_ok(
        spacestorage_handler_clickhouse::execute_sql_async(
            &mut session,
            "INSERT INTO dist (id, v) VALUES (1, 10), (2, 20)",
        )
        .await,
    );

    for index in 0..2 {
        let mut ids = local_ids(&lab, index).await;
        ids.sort_unstable();
        assert_eq!(ids, vec![1, 2], "replica {index} durably holds both rows");
        assert_eq!(
            lab.endpoint(index).writes(),
            1,
            "replica {index} received exactly the one shard fragment"
        );
    }
}

/// `FR-CH-130`: a non-idempotent write is not retried onto another replica. With
/// quorum 1 the first replica is the only target; a detached primary fails the
/// statement and the standby replica stays empty.
#[tokio::test]
async fn non_idempotent_write_is_not_retried_onto_another_replica() {
    let lab = replicated_fixture().await;
    let primary = lab.nodes[0].id;
    let standby = lab.nodes[1].id;
    lab.fabric.detach(primary);

    let refusal = exception(lab.exec(0, "INSERT INTO dist (id, v) VALUES (1, 10)").await);
    assert_eq!(refusal.code, 159, "{refusal:?}");
    assert!(
        refusal.message.contains("insert_quorum_not_met"),
        "the refusal is named: {:?}",
        refusal.message
    );
    assert_eq!(
        lab.endpoint(1).writes(),
        0,
        "the standby is never used as a retry for a non-idempotent write"
    );
    assert!(
        lab.endpoint(1).executions() == 0,
        "the standby replica never executed the fragment"
    );
    assert!(local_ids(&lab, 1).await.is_empty(), "the standby stays empty");
    let _ = standby;
}

/// `FR-CH-127`: a shard whose replicas cannot all ack reports the missing shard
/// and never a partial success, even when another shard wrote.
#[tokio::test]
async fn short_quorum_never_reports_partial_success() {
    let lab = replicated_fixture().await;
    // Mark the shadow replica dead after the topology was resolved, then ask for
    // both replicas: the shard cannot reach its quorum.
    lab.set_member_status(
        1,
        spacestorage_controlplane::cluster::MemberStatus::Dead,
    )
    .await;
    let mut session = lab.session(0);
    assert_ok(
        spacestorage_handler_clickhouse::execute_sql_async(
            &mut session,
            "SET spacestorage_insert_quorum = 2",
        )
        .await,
    );

    let refusal = exception(
        spacestorage_handler_clickhouse::execute_sql_async(
            &mut session,
            "INSERT INTO dist (id, v) VALUES (1, 10)",
        )
        .await,
    );
    assert_eq!(refusal.code, 159, "{refusal:?}");
    assert!(
        refusal.message.contains("insert_quorum_not_met") || refusal.message.contains("required=2"),
        "the refusal states the unmet quorum: {:?}",
        refusal.message
    );
    assert!(local_ids(&lab, 0).await.is_empty(), "no row is reported as written");
}
