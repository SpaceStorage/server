//! `025` W4 T176–T178 shared lab: a **real** control plane, **real**
//! `ColumnarEngine` nodes and **real** `crates/internode` framing.
//!
//! Nothing here is a mock of the distributed path. Every node owns its own
//! engine and tempdir, the topology is applied to the control-plane log and
//! resolved live by [`ControlPlaneTopology`], and the coordinator reaches each
//! shard through a [`LocalShardEndpoint`] that decodes the same frame a TCP
//! transport would carry and runs the fragment through the one engine path.
//!
//! The lab exists so the three W4 gates (`ch_cluster_distributed`,
//! `ch_cluster_fragments`, `ch_cluster_remote_read`) drive one shipped
//! implementation rather than three test doubles.

#![allow(dead_code)]

use std::sync::{Arc, RwLock};

use spacestorage_columnar::distributed::{ClusterFabric, LocalShardEndpoint, ShardEndpoint};
use spacestorage_columnar::engine::{ColumnarEngine, ColumnarEngineConfig};
use spacestorage_columnar::part_transfer::{
    LocalPartEndpoint, PartIdentity, PartTransferEndpoint, PartTransferFabric,
};
use spacestorage_controlplane::cluster::{
    ClusterOp, ClusterReplicaRecord, ClusterShardRecord, ClusterTopologyRecord, MemberRecord,
    MemberStatus,
};
use spacestorage_controlplane::{ControlPlane, ControlPlaneTopology};
use spacestorage_handler_clickhouse::{ClickHouseReply, SessionState};
use spacestorage_query::capability::SharedColumnarOps;
use spacestorage_query::relational::LiteralValue;
use spacestorage_types::ContainerCatalog;
use uuid::Uuid;

/// One in-process node: a real engine, its shard endpoint and a handler session
/// bound to that engine.
pub struct ClusterNode {
    pub id: Uuid,
    pub name: String,
    pub engine: Arc<ColumnarEngine>,
    pub endpoint: Arc<LocalShardEndpoint>,
    pub part_endpoint: Arc<LocalPartEndpoint>,
    _dir: tempfile::TempDir,
}

/// A control plane plus N real columnar nodes and the shared internode fabric.
pub struct ClusterLab {
    pub control: Arc<ControlPlane>,
    pub topology: Arc<ControlPlaneTopology>,
    pub fabric: ClusterFabric,
    pub part_fabric: PartTransferFabric,
    pub nodes: Vec<ClusterNode>,
    _control_dir: tempfile::TempDir,
}

impl ClusterLab {
    /// Boot `shards` real nodes, one per shard of cluster `lab`. Node 0 is the
    /// default coordinator.
    pub async fn boot(shards: usize) -> Self {
        assert!(shards >= 1, "a cluster needs at least one shard");
        let control_dir = tempfile::tempdir().unwrap();
        let cluster_uuid = Uuid::now_v7();
        let ids: Vec<Uuid> = (0..shards).map(|_| Uuid::now_v7()).collect();
        let names: Vec<String> = (0..shards).map(|i| format!("n{i}")).collect();

        let control = Arc::new(
            ControlPlane::bootstrap(
                control_dir.path(),
                ids[0],
                &names[0],
                cluster_uuid,
                "lab",
                std::sync::Arc::new(Vec::new()),
                "inproc://local",
            )
            .await
            .unwrap(),
        );
        // Node 0 is already a `Ready` member from `bootstrap`; admit the rest.
        for (id, name) in ids.iter().zip(&names).skip(1) {
            control
                .append_cluster(ClusterOp::AdmitMember {
                    record: member(*id, name, MemberStatus::Ready),
                })
                .await
                .unwrap();
        }

        let topology = Arc::new(ControlPlaneTopology::new(Arc::clone(&control)));
        let fabric = ClusterFabric::new();
        let part_fabric = PartTransferFabric::new();
        let mut nodes = Vec::with_capacity(shards);
        for (index, (id, name)) in ids.iter().zip(&names).enumerate() {
            let dir = tempfile::tempdir().unwrap();
            let engine =
                ColumnarEngine::open(dir.path().to_path_buf(), ColumnarEngineConfig::default())
                    .await
                    .unwrap();
            // One shared topology source and one shared fabric, exactly as a
            // production node would hold the cluster handle and the transport.
            engine.set_topology(topology.clone());
            engine.set_fabric(fabric.clone());
            engine.set_node_id(*id);
            engine.set_part_fabric(part_fabric.clone());
            let endpoint = Arc::new(LocalShardEndpoint::new(
                Arc::clone(&engine),
                "default",
                name.clone(),
            ));
            let endpoint_dyn: Arc<dyn ShardEndpoint> = endpoint.clone();
            fabric.attach(*id, endpoint_dyn);
            let part_endpoint = Arc::new(LocalPartEndpoint::new(Arc::clone(&engine), "default"));
            let part_endpoint_dyn: Arc<dyn PartTransferEndpoint> = part_endpoint.clone();
            part_fabric.attach(*id, part_endpoint_dyn);

            nodes.push(ClusterNode {
                id: *id,
                name: name.clone(),
                engine,
                endpoint,
                part_endpoint,
                _dir: dir,
            });
            let _ = index;
        }

        let lab = Self {
            control,
            topology,
            fabric,
            part_fabric,
            nodes,
            _control_dir: control_dir,
        };
        lab.declare_cluster("lab").await;
        lab
    }

    /// Apply (or replace) the `lab` topology from the current node list: shard
    /// `i` is served by node `i` with weight 1.
    pub async fn declare_cluster(&self, cluster: &str) {
        let shards = self
            .nodes
            .iter()
            .enumerate()
            .map(|(index, node)| ClusterShardRecord {
                shard: index as u32,
                weight: 1,
                replicas: vec![ClusterReplicaRecord {
                    node_id: node.id,
                    node_name: node.name.clone(),
                    address: format!("inproc://{}", node.name),
                }],
            })
            .collect();
        self.control
            .append_cluster(ClusterOp::UpsertClusterTopology {
                topology: ClusterTopologyRecord {
                    cluster: cluster.into(),
                    shards,
                },
            })
            .await
            .unwrap();
    }

    /// Mark one node's member status, which is what the live topology reads for
    /// replica health (`FR-CH-134`).
    pub async fn set_member_status(&self, index: usize, status: MemberStatus) {
        let node = &self.nodes[index];
        self.control
            .append_cluster(ClusterOp::AdmitMember {
                record: member(node.id, &node.name, status),
            })
            .await
            .unwrap();
    }

    pub fn coordinator(&self) -> &ClusterNode {
        &self.nodes[0]
    }

    /// A fresh handler session bound to node `index`, in `default` as
    /// principal `alice`, so the propagated auth context is observable.
    pub fn session(&self, index: usize) -> SessionState {
        self.session_as(index, "alice", "default")
    }

    /// A session with an explicit principal and namespace.
    pub fn session_as(&self, index: usize, principal: &str, namespace: &str) -> SessionState {
        let ops: SharedColumnarOps = self.nodes[index].engine.clone();
        let mut session = SessionState::demo_http(Arc::new(RwLock::new(ContainerCatalog::new())))
            .with_columnar(ops);
        session.namespace = namespace.into();
        // `031` FR-017: the lab session carries an explicit identity store and
        // a principal bound to the addressed namespace.
        session.auth = Some(Arc::new(
            spacestorage_handler_clickhouse::ClickHouseAuth::bootstrap(
                principal, "demo", namespace,
            ),
        ));
        session.principal = Some(principal.into());
        session
    }

    /// The shard endpoint with concrete type, for the execution counters and the
    /// last forwarded request.
    pub fn endpoint(&self, index: usize) -> &Arc<LocalShardEndpoint> {
        &self.nodes[index].endpoint
    }

    /// Total requests that reached any shard's execution step.
    pub fn total_executions(&self) -> u64 {
        self.nodes
            .iter()
            .map(|node| node.endpoint.executions())
            .sum()
    }

    /// Replace the `cluster` topology with explicit shard → node membership.
    /// Shard `i` owns the nodes in `shards[i]` (in replica order), so a gate can
    /// build a replicated shard or a single-replica shard from the same lab.
    pub async fn declare_shards(&self, cluster: &str, shards: &[Vec<usize>]) {
        let shards = shards
            .iter()
            .enumerate()
            .map(|(shard, members)| ClusterShardRecord {
                shard: shard as u32,
                weight: 1,
                replicas: members
                    .iter()
                    .map(|index| {
                        let node = &self.nodes[*index];
                        ClusterReplicaRecord {
                            node_id: node.id,
                            node_name: node.name.clone(),
                            address: format!("inproc://{}", node.name),
                        }
                    })
                    .collect(),
            })
            .collect();
        self.control
            .append_cluster(ClusterOp::UpsertClusterTopology {
                topology: ClusterTopologyRecord {
                    cluster: cluster.into(),
                    shards,
                },
            })
            .await
            .unwrap();
    }

    /// Run `sql` through node `index`'s handler session (`alice`/`default`).
    pub async fn exec(&self, index: usize, sql: &str) -> ClickHouseReply {
        let mut session = self.session(index);
        spacestorage_handler_clickhouse::execute_sql_async(&mut session, sql).await
    }

    /// Restart one node over the same on-disk directory: the catalog/WAL and
    /// published parts must survive. The control plane stays live, exactly as a
    /// process restart on a running cluster.
    pub async fn restart_node(&mut self, index: usize) {
        let node = &self.nodes[index];
        let dir = node._dir.path().to_path_buf();
        let engine = ColumnarEngine::open(dir, ColumnarEngineConfig::default())
            .await
            .unwrap();
        engine.set_topology(self.topology.clone());
        engine.set_fabric(self.fabric.clone());
        engine.set_node_id(node.id);
        engine.set_part_fabric(self.part_fabric.clone());
        let endpoint = Arc::new(LocalShardEndpoint::new(
            Arc::clone(&engine),
            "default",
            node.name.clone(),
        ));
        let part_endpoint = Arc::new(LocalPartEndpoint::new(Arc::clone(&engine), "default"));
        self.fabric.detach(node.id);
        self.part_fabric.detach(node.id);
        let endpoint_dyn: Arc<dyn ShardEndpoint> = endpoint.clone();
        self.fabric.attach(node.id, endpoint_dyn);
        let part_dyn: Arc<dyn PartTransferEndpoint> = part_endpoint.clone();
        self.part_fabric.attach(node.id, part_dyn);
        // Startup catch-up (`FR-CH-145`): the node replays its durable queue and
        // pulls whatever it missed while it was down. A node with nothing queued
        // and nothing missing does no I/O.
        engine.replication_startup().await.unwrap();
        let node = &mut self.nodes[index];
        node.engine = engine;
        node.endpoint = endpoint;
        node.part_endpoint = part_endpoint;
    }

    /// Run one catch-up pass on node `index` for namespace `default`.
    pub async fn tick(&self, index: usize) -> spacestorage_columnar::engine::ReplicationTick {
        self.nodes[index]
            .engine
            .replication_tick("default", true)
            .await
            .unwrap()
    }

    /// One replication round over every node in boot order. Node 0 publishes
    /// first, so later nodes see its committed parts; the pass is idempotent, so
    /// a second round enqueues nothing.
    pub async fn replicate_all(&self) {
        for index in 0..self.nodes.len() {
            self.tick(index).await;
        }
    }

    /// The published parts of `table` on node `index`.
    pub async fn parts(&self, index: usize, database: &str, table: &str) -> Vec<PartIdentity> {
        self.nodes[index]
            .engine
            .published_parts("default", database, table)
            .await
            .unwrap()
    }

    /// The on-disk directory of node `index` (kept alive by the lab).
    pub fn node_dir(&self, index: usize) -> &std::path::Path {
        self.nodes[index]._dir.path()
    }

    /// Create the same shard-local table on every node, so each shard owns the
    /// rows a fragment reads or writes.
    pub async fn create_on_all(&self, sql: &str) {
        for index in 0..self.nodes.len() {
            assert_ok(self.exec(index, sql).await);
        }
    }
}

fn member(id: Uuid, name: &str, status: MemberStatus) -> MemberRecord {
    MemberRecord {
        node_id: id,
        node_name: name.into(),
        status,
        labels: Default::default(),
    }
}

/// The reply's typed rows, panicking on a non-columnar reply.
pub fn rows(reply: ClickHouseReply) -> Vec<Vec<LiteralValue>> {
    match reply {
        ClickHouseReply::Columnar { result, .. } => {
            spacestorage_conformance_support_result_rows(&result)
        }
        other => panic!("expected a columnar result, got {other:?}"),
    }
}

/// Decode a real result into typed rows (the shared `ch` helper, kept local so
/// this module does not depend on the module name ordering).
fn spacestorage_conformance_support_result_rows(
    result: &spacestorage_query::capability::ColumnarResult,
) -> Vec<Vec<LiteralValue>> {
    let mut columns: Vec<Vec<LiteralValue>> = Vec::new();
    for batch in &result.batches {
        for (position, column) in batch.columns.iter().enumerate() {
            let values =
                spacestorage_columnar::format::decode_batch_column(column, batch.rows as usize)
                    .unwrap();
            match columns.get_mut(position) {
                Some(existing) => existing.extend(values),
                None => columns.push(values),
            }
        }
    }
    let rows = columns.first().map(Vec::len).unwrap_or(0);
    (0..rows)
        .map(|row| columns.iter().map(|column| column[row].clone()).collect())
        .collect()
}

/// The exception a reply carries, panicking on anything else.
pub fn exception(reply: ClickHouseReply) -> spacestorage_handler_clickhouse::WireException {
    match reply {
        ClickHouseReply::Exception(exception) => exception,
        other => panic!("expected an exception, got {other:?}"),
    }
}

/// Assert a reply is the plain `Ok` a DDL/INSERT returns.
pub fn assert_ok(reply: ClickHouseReply) {
    match reply {
        ClickHouseReply::Ok => {}
        other => panic!("expected OK, got {other:?}"),
    }
}
