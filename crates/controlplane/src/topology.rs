//! `025` W4: the control-plane-backed [`TopologySource`] for `Distributed`
//! (`FR-CH-101/134`).
//!
//! The topology is read from the applied [`ClusterState`] on every resolve, so a
//! cluster declaration or a member health change is visible without a node
//! restart. Health is the live `ClusterState::members` status: a replica whose
//! node is `Ready` is usable, and every other status (including a replica that
//! names a node absent from the member map) is `Down`/`Unknown`. Nothing here
//! duplicates the declaration in a config file or a hardcoded list.

use std::sync::Arc;

use spacestorage_query::ExecError;
use spacestorage_query::distributed::{
    ClusterReplica, ClusterShard, ClusterTopology, DistributedDdlShardUpdate,
    DistributedDdlTaskView, ReplicaPartUpdate, ReplicaStatus, ReplicationDeclaration,
    ReplicationGroupMember, ReplicationGroupView, ReplicationTarget, TopologySource,
    distributed_ddl_refusal, expand_replication_path, replication_refusal, unknown_cluster,
};

use crate::ControlPlane;
use crate::cluster::{
    ClusterState, ClusterTopologyRecord, MemberStatus, ReplicationGroupMemberRecord,
    ReplicationGroupRecord,
};

/// A live topology source over one control-plane handle. The handle may be
/// shared by in-process nodes (the conformance harness), exactly like the
/// replicated cluster state every production node applies independently.
#[derive(Clone)]
pub struct ControlPlaneTopology {
    control: Arc<ControlPlane>,
}

impl ControlPlaneTopology {
    pub fn new(control: Arc<ControlPlane>) -> Self {
        Self { control }
    }

    pub fn control(&self) -> &Arc<ControlPlane> {
        &self.control
    }

    fn resolve(
        &self,
        record: &ClusterTopologyRecord,
        members: &std::collections::BTreeMap<uuid::Uuid, crate::cluster::MemberRecord>,
    ) -> ClusterTopology {
        ClusterTopology {
            cluster: record.cluster.clone(),
            shards: record
                .shards
                .iter()
                .map(|shard| ClusterShard {
                    shard: shard.shard,
                    weight: shard.weight.max(1),
                    replicas: shard
                        .replicas
                        .iter()
                        .map(|replica| {
                            let status =
                                match members.get(&replica.node_id).map(|member| &member.status) {
                                    Some(MemberStatus::Ready) => ReplicaStatus::Ready,
                                    Some(MemberStatus::Draining) => ReplicaStatus::Draining,
                                    Some(MemberStatus::Dead) => ReplicaStatus::Dead,
                                    Some(MemberStatus::Joining) | None => ReplicaStatus::Unknown,
                                };
                            ClusterReplica {
                                node_id: replica.node_id,
                                node_name: replica.node_name.clone(),
                                address: replica.address.clone(),
                                status,
                            }
                        })
                        .collect(),
                })
                .collect(),
        }
    }
}

#[async_trait::async_trait]
impl TopologySource for ControlPlaneTopology {
    fn topology(&self, cluster: &str) -> Result<ClusterTopology, ExecError> {
        let state = self.control.cluster_snapshot();
        let record = state
            .cluster_topologies
            .get(cluster)
            .ok_or_else(|| unknown_cluster(cluster))?;
        if record.shards.is_empty() {
            return Err(unknown_cluster(cluster));
        }
        Ok(self.resolve(record, &state.members))
    }

    fn plan_replication(
        &self,
        path: &str,
        replica: &str,
        database: &str,
        table: &str,
    ) -> Result<ReplicationTarget, ExecError> {
        let state = self.control.cluster_snapshot();
        let (target, _) = resolve_replication(&state, path, replica, database, table)?;
        Ok(target)
    }

    fn replication_groups(&self) -> Vec<ReplicationGroupView> {
        replication_groups(&self.control.cluster_snapshot())
    }

    fn cluster_topologies(&self) -> Vec<ClusterTopology> {
        let state = self.control.cluster_snapshot();
        let mut topologies: Vec<ClusterTopology> = state
            .cluster_topologies
            .values()
            .map(|record| self.resolve(record, &state.members))
            .collect();
        topologies.sort_by(|left, right| left.cluster.cmp(&right.cluster));
        topologies
    }

    fn distributed_ddl_tasks(&self) -> Vec<DistributedDdlTaskView> {
        let state = self.control.cluster_snapshot();
        let mut tasks: Vec<DistributedDdlTaskView> =
            state.distributed_ddl.values().cloned().collect();
        tasks.sort_by(|left, right| {
            left.query_create_time_ms
                .cmp(&right.query_create_time_ms)
                .then_with(|| left.task_id.cmp(&right.task_id))
        });
        tasks
    }

    async fn create_distributed_ddl(&self, task: DistributedDdlTaskView) -> Result<(), ExecError> {
        self.control
            .append_cluster(crate::ClusterOp::CreateDistributedDdl { task })
            .await
            .map_err(|error| {
                distributed_ddl_refusal(
                    "distributed_ddl_queue",
                    format!("control-plane DDL queue append failed: {error}"),
                )
            })?;
        Ok(())
    }

    async fn update_distributed_ddl_shard(
        &self,
        update: DistributedDdlShardUpdate,
    ) -> Result<(), ExecError> {
        self.control
            .append_cluster(crate::ClusterOp::UpdateDistributedDdlShard {
                task_id: update.task_id,
                entry: update.entry,
                status: update.status,
                exception_code: update.exception_code,
                exception_text: update.exception_text,
                query_duration_ms: update.query_duration_ms,
            })
            .await
            .map_err(|error| {
                distributed_ddl_refusal(
                    "distributed_ddl_queue",
                    format!("control-plane DDL queue update failed: {error}"),
                )
            })?;
        Ok(())
    }

    async fn publish_replica_parts(&self, update: ReplicaPartUpdate) -> Result<(), ExecError> {
        self.control
            .publish_replica_parts(
                &update.group,
                &update.replica,
                update.node_id,
                update.epoch,
                update.applied_position,
                update.parts,
            )
            .await
            .map_err(|error| match error {
                crate::error::ControlPlaneError::StaleEpoch { have, need } => {
                    spacestorage_query::distributed::replica_epoch_conflict(
                        &update.group,
                        &update.replica,
                        have,
                        &format!("current epoch is {need}"),
                    )
                }
                crate::error::ControlPlaneError::ReplicaIdentityConflict { .. } => {
                    spacestorage_query::distributed::replica_identity_conflict(
                        &update.group,
                        &update.replica,
                        &format!("node {} does not own this replica identity", update.node_id),
                    )
                }
                crate::error::ControlPlaneError::ReplicaPartConflict { part_name, .. } => {
                    spacestorage_query::distributed::replica_part_conflict(
                        &update.group,
                        &update.replica,
                        &part_name,
                    )
                }
                other => spacestorage_query::distributed::replica_epoch_conflict(
                    &update.group,
                    &update.replica,
                    update.epoch,
                    &other.to_string(),
                ),
            })?;
        Ok(())
    }

    async fn register_replication(
        &self,
        declaration: &ReplicationDeclaration,
        database: &str,
        table: &str,
    ) -> Result<ReplicationTarget, ExecError> {
        let state = self.control.cluster_snapshot();
        let (target, record) = resolve_replication(
            &state,
            &declaration.path,
            &declaration.replica,
            database,
            table,
        )?;
        self.control
            .append_cluster(crate::ClusterOp::UpsertReplicationGroup { group: record })
            .await
            .map_err(|error| {
                replication_refusal(
                    "replication_registry",
                    format!("control-plane replication registration failed: {error}"),
                )
            })?;
        Ok(target)
    }
}

/// Validate one declaration against applied membership/topology/groups and
/// return both the target and the group record to persist.
fn resolve_replication(
    state: &ClusterState,
    path: &str,
    replica: &str,
    database: &str,
    table: &str,
) -> Result<(ReplicationTarget, ReplicationGroupRecord), ExecError> {
    if replica.trim().is_empty() {
        return Err(replication_refusal(
            "replication_replica",
            "replica name must not be empty",
        ));
    }
    // The replica must be an admitted membership node (`FR-CH-141/154`).
    let member = state
        .members
        .values()
        .find(|member| member.node_name == replica)
        .ok_or_else(|| {
            replication_refusal(
                "replica_unknown",
                format!("replica {replica} is not an admitted membership node"),
            )
        })?;
    // A `{shard}` macro needs the shard this replica serves. The declared
    // topologies are the only authority; a node absent from every topology is
    // not a replication replica even if it is a member.
    let mut matches: Vec<(String, u32)> = Vec::new();
    for topology in state.cluster_topologies.values() {
        for shard in &topology.shards {
            if shard
                .replicas
                .iter()
                .any(|candidate| candidate.node_id == member.node_id)
            {
                matches.push((topology.cluster.clone(), shard.shard));
            }
        }
    }
    matches.sort();
    let (_, shard) = matches.first().cloned().ok_or_else(|| {
        replication_refusal(
            "replica_shard_unknown",
            format!("replica {replica} is not in any declared cluster topology"),
        )
    })?;
    let group = expand_replication_path(path, shard, replica, database, table)?;

    let mut members: Vec<ReplicationGroupMemberRecord> = Vec::new();
    if let Some(existing) = state.replication_groups.get(&group) {
        if existing.path != path || existing.database != database || existing.table != table {
            return Err(replication_refusal(
                "replication_path_conflict",
                format!(
                    "replication path {group} already belongs to {}.{}",
                    existing.database, existing.table
                ),
            ));
        }
        members = existing.members.clone();
        if let Some(previous) = members
            .iter()
            .find(|candidate| candidate.replica == replica)
        {
            if previous.node_id != member.node_id {
                return Err(replication_refusal(
                    "replica_conflict",
                    format!("replica {replica} is already bound to another node in group {group}"),
                ));
            }
        }
    }
    // One table identity belongs to exactly one group (`FR-CH-154`).
    if let Some(other) = state.replication_groups.values().find(|candidate| {
        candidate.database == database && candidate.table == table && candidate.group != group
    }) {
        return Err(replication_refusal(
            "replication_table_conflict",
            format!(
                "{database}.{table} is already declared in replication group {}",
                other.group
            ),
        ));
    }
    if !members.iter().any(|candidate| candidate.replica == replica) {
        members.push(ReplicationGroupMemberRecord {
            replica: replica.to_string(),
            node_id: member.node_id,
            shard,
            // The first admission starts the replica's ownership epoch at 1.
            // A later promotion bumps it through the same applied log (`T187`).
            epoch: 1,
            applied_position: 0,
            parts: Vec::new(),
        });
    }
    // Deterministic member order: replica name, then node id.
    members.sort_by(|left, right| {
        left.replica
            .cmp(&right.replica)
            .then_with(|| left.node_id.cmp(&right.node_id))
    });
    let record = ReplicationGroupRecord {
        group: group.clone(),
        path: path.to_string(),
        database: database.to_string(),
        table: table.to_string(),
        members,
    };
    Ok((
        ReplicationTarget {
            group,
            path: path.to_string(),
            database: database.to_string(),
            table: table.to_string(),
            replica: replica.to_string(),
            node_id: member.node_id,
            shard,
        },
        record,
    ))
}

/// The applied view of every replication group, for `system.replicas`-style
/// consumers and tests. Read-only over the same state the resolver uses.
pub fn replication_groups(state: &ClusterState) -> Vec<ReplicationGroupView> {
    state
        .replication_groups
        .values()
        .map(|record| ReplicationGroupView {
            group: record.group.clone(),
            path: record.path.clone(),
            database: record.database.clone(),
            table: record.table.clone(),
            members: record
                .members
                .iter()
                .map(|member| ReplicationGroupMember {
                    replica: member.replica.clone(),
                    node_id: member.node_id,
                    shard: member.shard,
                    status: match state
                        .members
                        .get(&member.node_id)
                        .map(|record| &record.status)
                    {
                        Some(MemberStatus::Ready) => ReplicaStatus::Ready,
                        Some(MemberStatus::Draining) => ReplicaStatus::Draining,
                        Some(MemberStatus::Dead) => ReplicaStatus::Dead,
                        Some(MemberStatus::Joining) | None => ReplicaStatus::Unknown,
                    },
                    epoch: member.epoch,
                    applied_position: member.applied_position,
                    parts: member.parts.clone(),
                })
                .collect(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cluster::{ClusterReplicaRecord, ClusterShardRecord};
    use crate::{ClusterOp, ControlPlane};
    use uuid::Uuid;

    #[tokio::test]
    async fn topology_comes_from_applied_cluster_state_and_health_is_live() {
        let dir = tempfile::tempdir().unwrap();
        let self_id = Uuid::now_v7();
        let cp = Arc::new(
            ControlPlane::bootstrap(
                dir.path(),
                self_id,
                "n0",
                Uuid::now_v7(),
                "lab",
                std::sync::Arc::new(Vec::new()),
                "inproc://local",
            )
            .await
            .unwrap(),
        );
        let peer = Uuid::now_v7();
        cp.append_cluster(ClusterOp::AdmitMember {
            record: crate::cluster::MemberRecord {
                node_id: peer,
                node_name: "n1".into(),
                status: MemberStatus::Ready,
                labels: Default::default(),
            },
        })
        .await
        .unwrap();
        cp.append_cluster(ClusterOp::UpsertClusterTopology {
            topology: ClusterTopologyRecord {
                cluster: "lab".into(),
                shards: vec![
                    ClusterShardRecord {
                        shard: 0,
                        weight: 2,
                        replicas: vec![ClusterReplicaRecord {
                            node_id: self_id,
                            node_name: "n0".into(),
                            address: "inproc://n0".into(),
                        }],
                    },
                    ClusterShardRecord {
                        shard: 1,
                        weight: 1,
                        replicas: vec![ClusterReplicaRecord {
                            node_id: peer,
                            node_name: "n1".into(),
                            address: "inproc://n1".into(),
                        }],
                    },
                ],
            },
        })
        .await
        .unwrap();

        let source = ControlPlaneTopology::new(Arc::clone(&cp));
        let topology = source.topology("lab").expect("declared cluster");
        assert_eq!(topology.shards.len(), 2);
        assert_eq!(topology.total_weight(), 3);
        assert_eq!(topology.shards[0].replicas[0].status, ReplicaStatus::Ready);
        assert_eq!(topology.shards[1].replicas[0].status, ReplicaStatus::Ready);
        assert!(source.topology("other").is_err());
    }
}
