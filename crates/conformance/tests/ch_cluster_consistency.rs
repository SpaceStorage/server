//! `025` W4 T186 gate: read consistency levels `local|quorum|current_replica`
//! mapped to the product quorum, with an unsatisfiable read refused `159` and
//! never downgraded (`FR-CH-148`).
//!
//! The lab is two real replicas of one shard. `n0` publishes a part; `n1` is
//! genuinely behind. `local` and `current_replica` serve the stale local state
//! immediately, `quorum` waits, pulls the committed part and then serves it, and
//! a quorum read whose source is unreachable is a named `159` — never a silent
//! fallback to the stale replica. The same behaviour is exercised directly, via
//! the `select_sequential_consistency` alias, through a connection-level
//! setting, and through a `Distributed` read that dispatches to `n1`.

#![cfg(feature = "ch-cluster")]

mod support;

use support::ch_cluster::{assert_ok, exception, rows, ClusterLab};

use spacestorage_query::columnar_ir::ReadConsistency;
use spacestorage_query::relational::LiteralValue;

/// Two replicas of shard 0, created on both nodes. `order` is the replica order
/// the cluster topology declares, which is also the order a `Distributed` read
/// prefers.
async fn replicated_lab(order: [usize; 2]) -> ClusterLab {
    let lab = ClusterLab::boot(2).await;
    lab.declare_shards("lab", &[order.to_vec()]).await;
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

/// Insert on `n0`, flush one immutable part and publish it, leaving `n1` behind.
async fn publish_one_part(lab: &ClusterLab) {
    assert_ok(
        lab.exec(0, "INSERT INTO events (id, v) VALUES (1, 10), (2, 20)")
            .await,
    );
    lab.nodes[0].engine.flush("default", Some("default"), "events").await.unwrap();
    lab.tick(0).await;
}

fn ids(rows: Vec<Vec<LiteralValue>>) -> Vec<u64> {
    rows.into_iter()
        .map(|row| match &row[0] {
            LiteralValue::UInt(value) => *value,
            other => panic!("expected a UInt id, got {other:?}"),
        })
        .collect()
}

fn detach_source(lab: &ClusterLab) {
    lab.part_fabric.detach(lab.nodes[0].id);
}

/// `local` (the default) and `current_replica` serve the replica's own applied
/// state at once: they neither wait nor pull the missing committed part.
#[tokio::test]
async fn local_and_current_replica_serve_the_stale_local_state() {
    let lab = replicated_lab([0, 1]).await;
    publish_one_part(&lab).await;
    assert!(
        lab.parts(1, "default", "events").await.is_empty(),
        "n1 has not caught up"
    );

    let local = rows(lab.exec(1, "SELECT id FROM events ORDER BY id").await);
    assert!(local.is_empty(), "local serves what n1 has: {local:?}");

    let current = rows(
        lab.exec(
            1,
            "SELECT id FROM events ORDER BY id \
             SETTINGS spacestorage_read_consistency = 'current_replica'",
        )
        .await,
    );
    assert!(
        current.is_empty(),
        "current_replica is the local applied state: {current:?}"
    );
    assert!(
        lab.parts(1, "default", "events").await.is_empty(),
        "neither level pulled anything"
    );
}

/// `quorum` waits for the group position, pulls the committed part and serves
/// it. The wait is real work, not a downgrade: the replica catches up.
#[tokio::test]
async fn quorum_waits_pulls_and_serves_the_committed_rows() {
    let lab = replicated_lab([0, 1]).await;
    publish_one_part(&lab).await;

    let quorum = rows(
        lab.exec(
            1,
            "SELECT id FROM events ORDER BY id \
             SETTINGS spacestorage_read_consistency = 'quorum', \
             spacestorage_read_consistency_timeout_ms = 5000",
        )
        .await,
    );
    assert_eq!(ids(quorum), vec![1, 2]);
    assert_eq!(
        lab.parts(1, "default", "events").await,
        lab.parts(0, "default", "events").await,
        "the quorum read pulled the committed part"
    );
}

/// An unsatisfiable quorum read is `159 read_consistency_unsatisfied`; it never
/// returns the stale local rows as a fallback.
#[tokio::test]
async fn unsatisfiable_quorum_is_159_and_never_downgrades() {
    let lab = replicated_lab([0, 1]).await;
    publish_one_part(&lab).await;
    detach_source(&lab);

    let refusal = exception(
        lab.exec(
            1,
            "SELECT id FROM events ORDER BY id \
             SETTINGS spacestorage_read_consistency = 'quorum', \
             spacestorage_read_consistency_timeout_ms = 50",
        )
        .await,
    );
    assert_eq!(refusal.code, 159, "{refusal:?}");
    assert!(
        refusal.message.contains("read_consistency_unsatisfied"),
        "the refusal is named: {refusal:?}"
    );
    assert!(
        refusal.message.contains("committed_position="),
        "the refusal carries the positions: {refusal:?}"
    );

    // The rows the engine would have served on a downgrade are still absent;
    // the refusal was a refusal, not a stale success.
    assert!(lab.parts(1, "default", "events").await.is_empty());
    let local = rows(lab.exec(1, "SELECT id FROM events ORDER BY id").await);
    assert!(local.is_empty(), "{local:?}");
}

/// `select_sequential_consistency` is an alias for the product vocabulary:
/// `0` is local, `1` is quorum, an unknown value is `36`.
#[tokio::test]
async fn select_sequential_consistency_alias_maps_to_quorum() {
    let lab = replicated_lab([0, 1]).await;
    publish_one_part(&lab).await;

    let local = rows(
        lab.exec(
            1,
            "SELECT id FROM events ORDER BY id SETTINGS select_sequential_consistency = 0",
        )
        .await,
    );
    assert!(local.is_empty(), "0 is the local level: {local:?}");

    let quorum = rows(
        lab.exec(
            1,
            "SELECT id FROM events ORDER BY id \
             SETTINGS select_sequential_consistency = 1, \
             spacestorage_read_consistency_timeout_ms = 5000",
        )
        .await,
    );
    assert_eq!(ids(quorum), vec![1, 2]);

    let refusal = exception(
        lab.exec(
            1,
            "SELECT id FROM events ORDER BY id SETTINGS select_sequential_consistency = 2",
        )
        .await,
    );
    assert_eq!(refusal.code, 36, "{refusal:?}");
    assert!(
        refusal.message.contains("select_sequential_consistency"),
        "{refusal:?}"
    );
}

/// A connection-level `read_consistency` applies when the statement carries no
/// override, so a driver can pin a session to quorum.
#[tokio::test]
async fn connection_level_read_consistency_is_honoured() {
    let lab = replicated_lab([0, 1]).await;
    publish_one_part(&lab).await;

    let mut session = lab.session(1);
    session.read_consistency = Some(ReadConsistency::Quorum);
    let quorum = rows(
        spacestorage_handler_clickhouse::execute_sql_async(
            &mut session,
            "SELECT id FROM events ORDER BY id",
        )
        .await,
    );
    assert_eq!(ids(quorum), vec![1, 2]);
    assert_eq!(
        lab.parts(1, "default", "events").await,
        lab.parts(0, "default", "events").await
    );
}

/// A `Distributed` read dispatches to the preferred ready replica (`n1` here).
/// A local read of that replica is stale; a quorum read enforces the level on
/// the shard itself and pulls before serving.
#[tokio::test]
async fn distributed_read_enforces_consistency_on_the_selected_replica() {
    let lab = replicated_lab([1, 0]).await;
    assert_ok(
        lab.exec(
            0,
            "CREATE TABLE dist (id UInt64, v Int64) \
             ENGINE = Distributed('lab', 'default', 'events')",
        )
        .await,
    );
    publish_one_part(&lab).await;

    let stale = rows(lab.exec(0, "SELECT id FROM dist ORDER BY id").await);
    assert!(
        stale.is_empty(),
        "the preferred replica is stale and local serves it: {stale:?}"
    );

    let executions = lab.endpoint(1).executions();
    let quorum = rows(
        lab.exec(
            0,
            "SELECT id FROM dist ORDER BY id \
             SETTINGS spacestorage_read_consistency = 'quorum', \
             spacestorage_read_consistency_timeout_ms = 5000",
        )
        .await,
    );
    assert_eq!(ids(quorum), vec![1, 2]);
    assert!(
        lab.endpoint(1).executions() > executions,
        "the fragment and its catch-up ran on n1"
    );
    assert_eq!(
        lab.parts(1, "default", "events").await,
        lab.parts(0, "default", "events").await
    );
}
