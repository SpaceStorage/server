//! `025` W4 T183 gate: `ReplicatedMergeTree(path, replica)` validation
//! (`FR-CH-104/154`, `FR-CH-139–142/152`).
//!
//! The declaration is parsed, spelled back exactly, expanded through the live
//! control-plane topology, and stored in the catalog. Every conflict is a
//! `36 BAD_ARGUMENTS` refusal naming the specific conflict at DDL time; a path
//! is never interpreted as a filesystem or Keeper path.

#![cfg(feature = "ch-cluster")]

mod support;

use support::ch_cluster::{assert_ok, exception, rows, ClusterLab};

use spacestorage_controlplane::cluster::{
    ClusterOp, MemberRecord, ReplicationGroupMemberRecord, ReplicationGroupRecord,
};
use spacestorage_controlplane::cluster::MemberStatus;
use spacestorage_query::relational::LiteralValue;
use uuid::Uuid;

// No column may be named `ts`: a `MergeTree` statement mentioning a `ts`
// token is routed to the `021` time-series subset, not this engine.
const SCHEMA: &str = "(id UInt64, v Int64, sign Int8, ver UInt64, stamp DateTime)";

async fn replicated_lab() -> ClusterLab {
    let lab = ClusterLab::boot(2).await;
    // Both nodes are replicas of shard 0, the normal replicated-table shape.
    lab.declare_shards("lab", &[vec![0, 1]]).await;
    lab
}

fn text(row: &[LiteralValue], position: usize) -> &str {
    match &row[position] {
        LiteralValue::String(text) => text,
        other => panic!("expected a String at {position}, got {other:?}"),
    }
}

fn assert_refused_36(reply: spacestorage_handler_clickhouse::ClickHouseReply, name: &str) {
    let error = exception(reply);
    assert_eq!(error.code, 36, "expected 36 BAD_ARGUMENTS: {error:?}");
    assert!(
        error.message.contains(name),
        "expected the message to name {name}: {error:?}"
    );
}

/// Every replicated family name parses, is stored, and is spelled back exactly
/// by `SHOW CREATE`; `system.tables` reports the same engine name.
#[tokio::test]
async fn every_replicated_variant_parses_spells_and_lists_exactly() {
    let lab = replicated_lab().await;
    let cases: [(&str, &str, &str); 7] = [
        ("ReplicatedMergeTree", "rmt", ""),
        ("ReplicatedReplacingMergeTree", "rrp", ", ver"),
        ("ReplicatedSummingMergeTree", "rsm", ", v"),
        ("ReplicatedAggregatingMergeTree", "ram", ""),
        ("ReplicatedCollapsingMergeTree", "rcm", ", sign"),
        ("ReplicatedVersionedCollapsingMergeTree", "rvcm", ", sign, ver"),
        ("ReplicatedGraphiteMergeTree", "rgm", ", 'graphite'"),
    ];
    for (engine, table, extra) in cases {
        let path = format!("/clickhouse/tables/{{shard}}/{table}");
        let sql = format!(
            "CREATE TABLE {table} {SCHEMA} ENGINE = {engine}('{path}', 'n0'{extra}) ORDER BY id"
        );
        assert_ok(lab.exec(0, &sql).await);

        let show = rows(lab.exec(0, &format!("SHOW CREATE TABLE {table}")).await);
        assert_eq!(show.len(), 1);
        let rendered = format!("ENGINE = {engine}('{path}', 'n0'{extra})");
        assert!(
            text(&show[0], 0).contains(&rendered),
            "SHOW CREATE must spell {rendered}, got {}",
            text(&show[0], 0)
        );

        let listed = rows(lab.exec(0, "SELECT name, engine FROM system.tables").await);
        let row = listed
            .iter()
            .find(|row| text(row, 0) == table)
            .unwrap_or_else(|| panic!("{table} is missing from system.tables"));
        assert_eq!(text(row, 1), engine);
    }
}

/// `{shard}`/`{replica}` expand deterministically from live membership and
/// topology; two replicas of the same shard merge into one group.
#[tokio::test]
async fn path_macros_expand_and_replicas_join_one_group() {
    let lab = replicated_lab().await;
    let base = "CREATE TABLE events (id UInt64, v Int64)";
    let path = "/clickhouse/tables/{shard}/events";
    assert_ok(
        lab.exec(
            0,
            &format!("{base} ENGINE = ReplicatedMergeTree('{path}', 'n0') ORDER BY id"),
        )
        .await,
    );
    assert_ok(
        lab.exec(
            1,
            &format!("{base} ENGINE = ReplicatedMergeTree('{path}', 'n1') ORDER BY id"),
        )
        .await,
    );

    let state = lab.control.cluster_snapshot();
    let group = state
        .replication_groups
        .get("/clickhouse/tables/0/events")
        .expect("the expanded path is the group id");
    assert_eq!(group.database, "default");
    assert_eq!(group.table, "events");
    let replicas: Vec<&str> = group
        .members
        .iter()
        .map(|member| member.replica.as_str())
        .collect();
    assert_eq!(replicas, vec!["n0", "n1"]);
    assert!(group.members.iter().all(|member| member.shard == 0));
}

/// A valid replicated declaration keeps the base engine's merge semantics: a
/// `ReplicatedReplacingMergeTree` folds by version on `FINAL` and on merge.
#[tokio::test]
async fn replicated_replacing_keeps_the_base_engine_semantics() {
    let lab = replicated_lab().await;
    assert_ok(
        lab.exec(
            0,
            "CREATE TABLE repl (id UInt64, v Int64, ver UInt64) \
             ENGINE = ReplicatedReplacingMergeTree('/clickhouse/tables/{shard}/repl', 'n0', ver) \
             ORDER BY id",
        )
        .await,
    );
    assert_ok(
        lab.exec(
            0,
            "INSERT INTO repl (id, v, ver) VALUES (1, 10, 1), (1, 20, 2), (2, 30, 1)",
        )
        .await,
    );
    let folded = rows(lab.exec(0, "SELECT id, v FROM repl FINAL ORDER BY id").await);
    assert_eq!(folded.len(), 2);
    assert_eq!(folded[0][1], LiteralValue::Int(20));
    assert_eq!(folded[1][1], LiteralValue::Int(30));

    let engine = lab.nodes[0].engine.clone();
    engine.flush("default", Some("default"), "repl").await.unwrap();
    for _ in 0..4 {
        engine.merge_once("default", "repl").await.unwrap();
    }
    let after = rows(lab.exec(0, "SELECT id, v FROM repl ORDER BY id").await);
    assert_eq!(after.len(), 2);
    assert_eq!(after[0][1], LiteralValue::Int(20));
    let parts = lab.parts(0, "default", "repl").await;
    assert!(
        parts.iter().all(|part| part.rows <= 2),
        "the merge folded the parts: {parts:?}"
    );
}

/// A path already owned by another table identity is `36` naming the conflict.
#[tokio::test]
async fn same_path_for_another_table_is_refused() {
    let lab = replicated_lab().await;
    let create = |table: &str| {
        format!(
            "CREATE TABLE {table} (id UInt64) \
             ENGINE = ReplicatedMergeTree('/clickhouse/tables/{{shard}}/shared', 'n0') ORDER BY id"
        )
    };
    assert_ok(lab.exec(0, &create("first")).await);
    assert_refused_36(
        lab.exec(0, &create("second")).await,
        "replication_path_conflict",
    );
}

/// A replica name already bound to another node in the same group is `36`.
#[tokio::test]
async fn duplicate_replica_bound_to_another_node_is_refused() {
    let lab = replicated_lab().await;
    lab.control
        .append_cluster(ClusterOp::UpsertReplicationGroup {
            group: ReplicationGroupRecord {
                group: "/forged/0".into(),
                path: "/forged/{shard}".into(),
                database: "default".into(),
                table: "forged".into(),
                members: vec![ReplicationGroupMemberRecord {
                    replica: "n0".into(),
                    node_id: Uuid::now_v7(),
                    shard: 0,
                    epoch: 1,
                    applied_position: 0,
                    parts: Vec::new(),
                }],
            },
        })
        .await
        .unwrap();
    assert_refused_36(
        lab.exec(
            0,
            "CREATE TABLE forged (id UInt64) \
             ENGINE = ReplicatedMergeTree('/forged/{shard}', 'n0') ORDER BY id",
        )
        .await,
        "replica_conflict",
    );
}

/// A replica that is not an admitted member is `36`, distinct from a member
/// that is not in any declared cluster topology.
#[tokio::test]
async fn unknown_replica_and_member_without_topology_are_refused() {
    let lab = replicated_lab().await;
    assert_refused_36(
        lab.exec(
            0,
            "CREATE TABLE ghost (id UInt64) \
             ENGINE = ReplicatedMergeTree('/ghost/{shard}', 'ghost') ORDER BY id",
        )
        .await,
        "replica_unknown",
    );

    let orphan = Uuid::now_v7();
    lab.control
        .append_cluster(ClusterOp::AdmitMember {
            record: MemberRecord {
                node_id: orphan,
                node_name: "n9".into(),
                status: MemberStatus::Ready,
                labels: Default::default(),
            },
        })
        .await
        .unwrap();
    assert_refused_36(
        lab.exec(
            0,
            "CREATE TABLE notopology (id UInt64) \
             ENGINE = ReplicatedMergeTree('/notopology/{shard}', 'n9') ORDER BY id",
        )
        .await,
        "replica_shard_unknown",
    );
}

/// Empty, relative, traversing and unknown-macro paths are `36` by name; no
/// filesystem or Keeper path is ever touched.
#[tokio::test]
async fn malformed_paths_and_macros_are_refused_by_name() {
    let lab = replicated_lab().await;
    let cases: [(&str, &str); 5] = [
        ("", "replication_path"),
        ("relative/path", "replication_path"),
        ("/a/../b", "replication_path"),
        ("/a/{unknown}/b", "replication_path"),
        ("/unterminated/{shard", "replication_path"),
    ];
    for (index, (path, name)) in cases.iter().enumerate() {
        let sql = format!(
            "CREATE TABLE bad{index} (id UInt64) \
             ENGINE = ReplicatedMergeTree('{path}', 'n0') ORDER BY id"
        );
        assert_refused_36(lab.exec(0, &sql).await, name);
    }
}

/// A table identity already declared in another group is `36`.
#[tokio::test]
async fn table_identity_already_in_another_group_is_refused() {
    let lab = replicated_lab().await;
    lab.control
        .append_cluster(ClusterOp::UpsertReplicationGroup {
            group: ReplicationGroupRecord {
                group: "/old/0".into(),
                path: "/old/{shard}".into(),
                database: "default".into(),
                table: "claimed".into(),
                members: vec![ReplicationGroupMemberRecord {
                    replica: "n0".into(),
                    node_id: lab.nodes[0].id,
                    shard: 0,
                    epoch: 1,
                    applied_position: 0,
                    parts: Vec::new(),
                }],
            },
        })
        .await
        .unwrap();
    assert_refused_36(
        lab.exec(
            0,
            "CREATE TABLE claimed (id UInt64) \
             ENGINE = ReplicatedMergeTree('/new/{shard}', 'n0') ORDER BY id",
        )
        .await,
        "replication_table_conflict",
    );
}

/// The declaration survives a node restart: the catalog/WAL restores the exact
/// engine, its arguments, and the control-plane group still names the replica.
#[tokio::test]
async fn declaration_survives_a_restart() {
    let mut lab = replicated_lab().await;
    assert_ok(
        lab.exec(
            0,
            "CREATE TABLE durable (id UInt64) \
             ENGINE = ReplicatedMergeTree('/durable/{shard}', 'n0') ORDER BY id",
        )
        .await,
    );
    lab.restart_node(0).await;
    let show = rows(lab.exec(0, "SHOW CREATE TABLE durable").await);
    let statement = text(&show[0], 0);
    assert!(
        statement.contains("ENGINE = ReplicatedMergeTree('/durable/{shard}', 'n0')"),
        "{statement}"
    );
    let state = lab.control.cluster_snapshot();
    assert!(state.replication_groups.contains_key("/durable/0"));
}
