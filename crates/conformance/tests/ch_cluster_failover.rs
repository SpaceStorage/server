//! `025` W4 T187 gate: replica health and failover through
//! membership/consensus, with split-brain surfaced and never resolved by
//! last-writer-wins on immutable parts (`FR-CH-149/150/151`).
//!
//! Health is the live control-plane member status. A non-ready replica never
//! acknowledges a write and a read routes to a ready replica instead. A publish
//! from a foreign node, at a stale ownership epoch, or carrying a different
//! identity for an existing part name is a named `159`; the committed part is
//! never replaced. A replica that was behind catches up on restart and keeps the
//! bytes it already had.

#![cfg(feature = "ch-cluster")]

mod support;

use std::path::PathBuf;

use support::ch_cluster::{assert_ok, exception, rows, ClusterLab};

use spacestorage_controlplane::cluster::{ClusterOp, MemberStatus};
use spacestorage_query::distributed::{ReplicatedPart, TopologySource};
use spacestorage_query::relational::LiteralValue;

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

async fn insert_flush_publish(lab: &ClusterLab, values: &str) {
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

fn ids(rows: Vec<Vec<LiteralValue>>) -> Vec<u64> {
    rows.into_iter()
        .map(|row| uint(&row, 0))
        .collect()
}

fn group_id(lab: &ClusterLab) -> String {
    let groups = lab.topology.replication_groups();
    assert_eq!(groups.len(), 1, "{groups:?}");
    groups[0].group.clone()
}

fn error_names(error: &spacestorage_query::ExecError, name: &str) {
    let text = format!("{error}");
    assert!(text.contains(name), "expected {name}, got {text}");
}

fn part_path(
    lab: &ClusterLab,
    index: usize,
    identity: &spacestorage_columnar::part_transfer::PartIdentity,
) -> PathBuf {
    PathBuf::from(lab.node_dir(index))
        .join("tables")
        .join(identity.table_id.to_string())
        .join(&identity.part_name)
}

/// A dead or draining replica is readonly, is not the leader, never
/// acknowledges its own write, and a `Distributed` read fails over to the ready
/// replica.
#[tokio::test]
async fn non_ready_member_never_acknowledges_and_reads_fail_over() {
    for status in [MemberStatus::Draining, MemberStatus::Dead] {
        let lab = replicated_lab().await;
        assert_ok(
            lab.exec(
                0,
                "CREATE TABLE dist (id UInt64, v Int64) \
                 ENGINE = Distributed('lab', 'default', 'events')",
            )
            .await,
        );
        insert_flush_publish(&lab, "(1, 10), (2, 20)").await;
        // The ready replica has the committed rows, so a failover read can serve.
        let caught_up = lab.tick(1).await;
        assert_eq!(caught_up.pulled, 1, "{caught_up:?}");

        lab.set_member_status(0, status.clone()).await;

        // A write on the non-ready replica is refused by name, never acked.
        let refusal = exception(
            lab.exec(0, "INSERT INTO events (id, v) VALUES (3, 30)")
                .await,
        );
        assert_eq!(refusal.code, 159, "{status:?}: {refusal:?}");
        assert!(
            refusal.message.contains("replica_readonly"),
            "{status:?}: {refusal:?}"
        );

        // The ready replica still accepts the write.
        assert_ok(lab.exec(1, "INSERT INTO events (id, v) VALUES (3, 30)").await);

        // A read that prefers the non-ready replica routes to the ready one.
        let executions = lab.endpoint(1).executions();
        let mut found = ids(rows(lab.exec(0, "SELECT id FROM dist ORDER BY id").await));
        found.sort_unstable();
        assert_eq!(found, vec![1, 2, 3], "{status:?}");
        assert!(
            lab.endpoint(1).executions() > executions,
            "{status:?}: the read ran on the ready replica"
        );

        let replicas = rows(
            lab.exec(
                1,
                "SELECT replica_name, is_leader, is_readonly, is_session_expired, \
                 active_replicas FROM system.replicas ORDER BY replica_name",
            )
            .await,
        );
        assert_eq!(replicas.len(), 2, "{replicas:?}");
        let leader = replicas
            .iter()
            .find(|row| text(row, 0) == "n0")
            .expect("n0 is a replica");
        assert_eq!(uint(leader, 1), 0, "{status:?}: n0 is not ready");
        assert_eq!(uint(leader, 2), 1, "{status:?}: n0 is readonly");
        assert_eq!(
            uint(leader, 3),
            u64::from(matches!(status, MemberStatus::Dead)),
            "{status:?}: only Dead expires the session"
        );
        let ready = replicas
            .iter()
            .find(|row| text(row, 0) == "n1")
            .expect("n1 is a replica");
        assert_eq!(uint(ready, 1), 1, "{status:?}: n1 is the leader");
        assert_eq!(uint(ready, 4), 1, "{status:?}: one active replica");
        lab.set_member_status(0, MemberStatus::Ready).await;
    }
}

/// A publish from a node that does not own the replica identity is refused by
/// name; the control-plane part set is untouched.
#[tokio::test]
async fn foreign_node_publish_is_refused() {
    let lab = replicated_lab().await;
    insert_flush_publish(&lab, "(1, 10)").await;
    let group = group_id(&lab);
    let state = lab.control.cluster_snapshot();
    let record = state
        .replication_groups
        .get(&group)
        .expect("the group exists");
    let member = record
        .members
        .iter()
        .find(|member| member.replica == "n0")
        .expect("n0 is a member");
    assert_eq!(member.node_id, lab.nodes[0].id);
    let original_parts = member.parts.clone();

    let error = lab.nodes[0]
        .engine
        .replication_publish(
            &group,
            "n0",
            lab.nodes[1].id,
            member.epoch,
            member.applied_position,
            member.parts.clone(),
        )
        .await
        .unwrap_err();
    error_names(&error, "replica_identity_conflict");

    let after = lab.control.cluster_snapshot();
    let member = after
        .replication_groups
        .get(&group)
        .expect("the group exists")
        .members
        .iter()
        .find(|member| member.replica == "n0")
        .expect("n0 is a member");
    assert_eq!(member.node_id, lab.nodes[0].id);
    assert_eq!(member.parts, original_parts);
}

/// A different immutable identity for an existing part name is refused by name
/// and never becomes last-writer-wins.
#[tokio::test]
async fn conflicting_part_identity_is_refused() {
    let lab = replicated_lab().await;
    insert_flush_publish(&lab, "(1, 10)").await;
    let group = group_id(&lab);
    let state = lab.control.cluster_snapshot();
    let member = state
        .replication_groups
        .get(&group)
        .expect("the group exists")
        .members
        .iter()
        .find(|member| member.replica == "n0")
        .expect("n0 is a member")
        .clone();
    assert_eq!(member.parts.len(), 1);
    let mut forged: ReplicatedPart = member.parts[0].clone();
    forged.footer_crc32 ^= 0xdead_beef;

    let error = lab.nodes[0]
        .engine
        .replication_publish(
            &group,
            "n0",
            lab.nodes[0].id,
            member.epoch,
            member.applied_position,
            vec![forged],
        )
        .await
        .unwrap_err();
    error_names(&error, "replica_part_conflict");

    let after = lab.control.cluster_snapshot();
    let member_after = after
        .replication_groups
        .get(&group)
        .expect("the group exists")
        .members
        .iter()
        .find(|member| member.replica == "n0")
        .expect("n0 is a member");
    assert_eq!(
        member_after.parts, member.parts,
        "the immutable part identity is preserved"
    );
}

/// A publish at an ownership epoch older than the recorded one is refused: the
/// split-brain owner cannot advance the record.
#[tokio::test]
async fn stale_epoch_publish_is_refused() {
    let lab = replicated_lab().await;
    insert_flush_publish(&lab, "(1, 10)").await;
    let group = group_id(&lab);

    // Re-grant the replica identity with a newer epoch, exactly as a failover
    // would. The old owner still presents epoch 1.
    let mut record = lab
        .control
        .cluster_snapshot()
        .replication_groups
        .get(&group)
        .expect("the group exists")
        .clone();
    let member = record
        .members
        .iter_mut()
        .find(|member| member.replica == "n0")
        .expect("n0 is a member");
    let old_epoch = member.epoch;
    member.epoch = old_epoch + 1;
    let parts = member.parts.clone();
    let position = member.applied_position;
    lab.control
        .append_cluster(ClusterOp::UpsertReplicationGroup { group: record })
        .await
        .unwrap();

    let error = lab.nodes[0]
        .engine
        .replication_publish(
            &group,
            "n0",
            lab.nodes[0].id,
            old_epoch,
            position,
            parts,
        )
        .await
        .unwrap_err();
    error_names(&error, "replica_epoch_conflict");
    assert!(
        format!("{error}").contains(&format!("current epoch is {}", old_epoch + 1)),
        "{error}"
    );

    // The current epoch still works, so the fence is an epoch, not a lockout.
    let current = lab
        .control
        .cluster_snapshot()
        .replication_groups
        .get(&group)
        .expect("the group exists")
        .members
        .iter()
        .find(|member| member.replica == "n0")
        .expect("n0 is a member")
        .clone();
    lab.nodes[0]
        .engine
        .replication_publish(
            &group,
            "n0",
            current.node_id,
            current.epoch,
            current.applied_position,
            current.parts.clone(),
        )
        .await
        .expect("the current epoch publishes");
}

/// A replica that missed a part while it was down catches up on restart. The
/// part it already held keeps its exact bytes; nothing is overwritten.
#[tokio::test]
async fn recovered_replica_catches_up_without_overwriting() {
    let mut lab = replicated_lab().await;
    insert_flush_publish(&lab, "(1, 10), (2, 20)").await;
    let caught_up = lab.tick(1).await;
    assert_eq!(caught_up.pulled, 1, "{caught_up:?}");
    let first = lab.parts(0, "default", "events").await;
    assert_eq!(first.len(), 1);
    assert_eq!(lab.parts(1, "default", "events").await, first);
    let first_bytes = std::fs::read(part_path(&lab, 1, &first[0])).unwrap();

    // While n1 is down, n0 publishes a second part.
    insert_flush_publish(&lab, "(3, 30), (4, 40)").await;
    let ahead = lab.parts(0, "default", "events").await;
    assert_eq!(ahead.len(), 2);
    assert_eq!(
        lab.parts(1, "default", "events").await,
        first,
        "n1 is still behind before the restart"
    );

    // Restart replays the durable queue and pulls only the missing part.
    lab.restart_node(1).await;
    assert_eq!(lab.parts(1, "default", "events").await, ahead);
    assert_eq!(
        std::fs::read(part_path(&lab, 1, &first[0])).unwrap(),
        first_bytes,
        "the part n1 already held is byte-identical, never rewritten"
    );
    let mut found = ids(rows(lab.exec(1, "SELECT id FROM events").await));
    found.sort_unstable();
    assert_eq!(found, vec![1, 2, 3, 4]);
}
