//! `025` W4 T176 gate: a `Distributed` table is declared from the **live**
//! control-plane topology, not a hardcoded shard list (`FR-CH-101/125/134`).
//!
//! Every assertion goes through the real handler front end and the real
//! columnar engine. The cluster topology is applied to a real control plane and
//! resolved through [`ControlPlaneTopology`]; an unknown cluster is refused
//! before the table becomes durable.

#![cfg(feature = "ch-cluster")]

mod support;

use support::ch_cluster::{assert_ok, exception, ClusterLab};

use spacestorage_controlplane::cluster::{ClusterOp, ClusterReplicaRecord, ClusterShardRecord, ClusterTopologyRecord};
use spacestorage_controlplane::ControlPlaneTopology;
use spacestorage_handler_clickhouse::execute_sql_async;
use spacestorage_query::capability::ColumnarCatalog;
use spacestorage_query::distributed::TopologySource;

const CREATE_DIST: &str = "CREATE TABLE dist (id UInt64, v Int64) \
     ENGINE = Distributed('lab', 'default', 'events')";

/// A real 2-node lab: the topology resolves two shards from the control plane,
/// and the `Distributed` descriptor persists exactly the declared arguments.
#[tokio::test]
async fn distributed_create_resolves_topology_and_persists_engine_args() {
    let lab = ClusterLab::boot(2).await;
    let node = lab.coordinator();

    // The topology is live before the CREATE.
    let topology = node.engine.cluster_topology("lab").unwrap();
    assert_eq!(topology.cluster, "lab");
    assert_eq!(topology.shards.len(), 2);
    assert!(topology.shards.iter().all(|shard| shard.replicas.len() == 1));

    let mut session = lab.session(0);
    assert_ok(execute_sql_async(&mut session, CREATE_DIST).await);

    let descriptor = node
        .engine
        .table_info("default", Some("default"), "dist")
        .expect("the Distributed descriptor is durable");
    assert_eq!(descriptor.engine, "Distributed");
    let declaration = spacestorage_query::distributed::DistributedDeclaration::from_engine_args(
        &descriptor.engine_args(),
    )
    .expect("the persisted arguments round-trip as a declaration");
    assert_eq!(declaration.cluster, "lab");
    assert_eq!(declaration.database, "default");
    assert_eq!(declaration.table, "events");
    assert_eq!(
        declaration.sharding_key, None,
        "the declaration keeps the shard-local target, not a resolved plan"
    );
}

/// An unknown cluster is a named `36 BAD_ARGUMENTS` refusal, and the table is
/// never durable.
#[tokio::test]
async fn unknown_cluster_is_refused_before_the_table_is_durable() {
    let lab = ClusterLab::boot(2).await;
    let mut session = lab.session(0);

    let refusal = exception(
        execute_sql_async(
            &mut session,
            "CREATE TABLE ghost (id UInt64) ENGINE = Distributed('missing', 'default', 'events')",
        )
        .await,
    );
    assert_eq!(refusal.code, 36, "{refusal:?}");
    assert_eq!(refusal.name, "BAD_ARGUMENTS", "{refusal:?}");
    assert!(
        refusal.message.contains("missing"),
        "the refusal names the cluster: {:?}",
        refusal.message
    );
    assert!(
        lab.coordinator()
            .engine
            .table_info("default", Some("default"), "ghost")
            .is_err(),
        "an unknown cluster must not create a durable table"
    );
}

/// The shard set is whatever the control plane returns at resolve time: adding
/// a shard to the log is visible to the next resolve without a node restart.
#[tokio::test]
async fn topology_changes_are_visible_without_a_restart() {
    let lab = ClusterLab::boot(2).await;
    let node = lab.coordinator();
    assert_eq!(node.engine.cluster_topology("lab").unwrap().shards.len(), 2);

    // Append a third shard that reuses node 1 as its replica. Nothing on the
    // node is restarted; the same source resolves the new declaration.
    let replica = ClusterReplicaRecord {
        node_id: lab.nodes[1].id,
        node_name: lab.nodes[1].name.clone(),
        address: "inproc://n1".into(),
    };
    lab.control
        .append_cluster(ClusterOp::UpsertClusterTopology {
            topology: ClusterTopologyRecord {
                cluster: "lab".into(),
                shards: vec![
                    ClusterShardRecord {
                        shard: 0,
                        weight: 1,
                        replicas: vec![ClusterReplicaRecord {
                            node_id: lab.nodes[0].id,
                            node_name: lab.nodes[0].name.clone(),
                            address: "inproc://n0".into(),
                        }],
                    },
                    ClusterShardRecord {
                        shard: 1,
                        weight: 1,
                        replicas: vec![replica.clone()],
                    },
                    ClusterShardRecord {
                        shard: 2,
                        weight: 2,
                        replicas: vec![replica],
                    },
                ],
            },
        })
        .await
        .unwrap();

    let resolved = node.engine.cluster_topology("lab").unwrap();
    assert_eq!(resolved.shards.len(), 3);
    assert_eq!(resolved.total_weight(), 4);
    assert_eq!(
        resolved.shards[2].replicas[0].node_id,
        lab.nodes[1].id,
        "the third shard points at the configured replica, not a guess"
    );
}

/// `INSERT … SELECT` into a `Distributed` table needs the replicated write
/// identity (`T183`); W4 refuses it by name so a SELECT is never replayed once
/// per shard without dedup.
#[tokio::test]
async fn insert_select_into_distributed_is_refused_by_name() {
    let lab = ClusterLab::boot(2).await;
    let mut session = lab.session(0);
    assert_ok(
        execute_sql_async(
            &mut session,
            "CREATE TABLE dist_ins (id UInt64, v Int64) ENGINE = Distributed('lab', 'default', 'events')",
        )
        .await,
    );
    let refusal = exception(
        execute_sql_async(&mut session, "INSERT INTO dist_ins SELECT id, v FROM dist_ins").await,
    );
    assert_eq!(refusal.code, 48, "{refusal:?}");
    assert!(
        refusal.message.contains("distributed_insert"),
        "the refusal names the construct: {:?}",
        refusal.message
    );
}

/// The control-plane topology source is the same one the handler uses; a
/// cluster that was never declared is a named refusal, never an empty success.
#[tokio::test]
async fn undeclared_cluster_refuses_through_the_topology_source() {
    let lab = ClusterLab::boot(1).await;
    let source = ControlPlaneTopology::new(lab.control.clone());
    let error = source.topology("absent").unwrap_err();
    assert!(
        error.to_string().contains("unknown_cluster"),
        "expected a named unknown_cluster refusal, got {error}"
    );
}
