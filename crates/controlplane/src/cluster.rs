//! Cluster Raft apply machine (membership, namespace list, roles blob, exclusive-data).
//!
//! ## Kafka ingest rows (T073 / 009)
//!
//! [`ClusterState::kafka_ingests`] and [`ClusterOp::UpsertKafkaIngest`] /
//! [`ClusterOp::DeleteKafkaIngest`] are an **additive cluster-log payload**:
//! ingest declarations are cluster-scoped live objects (009), not namespace
//! schemas/definitions (which MUST stay on the namespace Raft group per FR-003).
//! Keeping them on the cluster membership store preserves live 009 apply on every
//! ready node without inventing a parallel catalog. They are not 006 membership
//! or namespace-store content beyond that additive payload.
//!
//! ## Placement replica health (004 T099)
//!
//! [`ClusterOp::PlacementEvent`] carries `004` [`spacestorage_placement::PlacementEvent`]
//! (today: `ReplicaHealth`). It updates [`ClusterState::replica_describe`] so every
//! node resolves the same health/lag. Schemas and container definitions MUST NOT
//! appear here (FR-003 / data-model §17).
//!
//! ## Data jobs (010 T061)
//!
//! [`ClusterState::data_jobs`] / [`ClusterOp::UpsertDataJob`] hold `JobRecord` JSON for
//! cluster-scoped migrate/backup jobs (cross-namespace, placement, multi-ns backup).
//! Same-namespace transform/copy MAY instead append to the namespace Raft group; the
//! in-memory `JobStore` hydrates from both. Never schemas/definitions here.
//!
//! ## Later catalogs (L0, legal hold, CDC, composition)
//!
//! [`ClusterOp::UpsertL0Container`], [`ClusterOp::UpsertLegalHold`] /
//! [`ClusterOp::ReleaseLegalHold`], [`ClusterOp::UpsertCdcStream`], and
//! [`ClusterOp::UpsertComposition`] are additive catalog rows. Creating one
//! appends the row; every voter applies it, so a survivor's
//! [`ClusterState`] still lists the object after the leader process is gone.
//! Schemas and container definitions stay on the namespace log (FR-003).

use crate::group::GroupId;
use crate::membership::VoterSet;
use serde::{Deserialize, Serialize};
use spacestorage_clocks::HlcStamp;
use spacestorage_placement::{DescribeSnapshot, PlacementEvent, apply_placement_event};
use spacestorage_query::distributed::{DdlTaskStatus, DistributedDdlTaskView, ReplicatedPart};
use spacestorage_tenancy::roles::{Role, RoleBinding};
use spacestorage_tenancy::{NamespaceRecord, TenancyOp};
use std::collections::BTreeMap;
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MemberStatus {
    Joining,
    Ready,
    Draining,
    Dead,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MemberRecord {
    pub node_id: Uuid,
    pub node_name: String,
    pub status: MemberStatus,
    pub labels: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct NamespaceListEntry {
    pub id: Uuid,
    pub name: String,
    pub group_id: GroupId,
}

/// Member-published drive inventory (FR-003); schemas/definitions stay off this log.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct DriveInventory {
    pub drive_id: String,
    pub path: String,
    pub bytes_total: u64,
    pub bytes_free: u64,
}

/// Member-published memory inventory pointer (FR-003).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct MemoryInventory {
    pub bytes_total: u64,
    pub bytes_available: u64,
}

/// One replica endpoint of one shard, declared in the control plane
/// (`025` W4 `FR-CH-134`). Health is not stored here: it is read live from
/// [`ClusterState::members`] when the topology is resolved.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ClusterReplicaRecord {
    pub node_id: Uuid,
    pub node_name: String,
    pub address: String,
}

/// One shard: a stable id, a weight for sharding-key routing and its replicas.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ClusterShardRecord {
    pub shard: u32,
    #[serde(default = "default_shard_weight")]
    pub weight: u32,
    pub replicas: Vec<ClusterReplicaRecord>,
}

fn default_shard_weight() -> u32 {
    1
}

/// A named cluster (`system.clusters` semantics) as applied to the cluster log.
/// This is additive metadata, not a schema/definition (`FR-003`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ClusterTopologyRecord {
    pub cluster: String,
    pub shards: Vec<ClusterShardRecord>,
}

/// One replica of a `025` W4 replication group (`FR-CH-104/154`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ReplicationGroupMemberRecord {
    pub replica: String,
    pub node_id: Uuid,
    pub shard: u32,
    /// Ownership epoch of this replica identity (`FR-CH-150`). A publish that
    /// presents an older epoch is refused before it is appended.
    #[serde(default)]
    pub epoch: u64,
    /// The group high-water part sequence this replica reported applying.
    #[serde(default)]
    pub applied_position: u64,
    /// The immutable parts this replica reported publishing.
    #[serde(default)]
    pub parts: Vec<ReplicatedPart>,
}

/// The control-plane authority for one expanded replication path. The path is
/// an identifier (macros already expanded), never a filesystem or Keeper path.
/// This is additive cluster metadata, not a schema/definition (`FR-003`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ReplicationGroupRecord {
    /// Expanded path (the group id).
    pub group: String,
    /// The declared path with macros retained.
    pub path: String,
    pub database: String,
    pub table: String,
    pub members: Vec<ReplicationGroupMemberRecord>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClusterState {
    pub cluster_uuid: Uuid,
    pub cluster_name: String,
    pub members: BTreeMap<Uuid, MemberRecord>,
    pub namespaces: BTreeMap<Uuid, NamespaceListEntry>,
    /// Typed `007` applied state. Reads use these maps and never namespace Raft.
    #[serde(default)]
    pub tenancy_namespaces: BTreeMap<Uuid, NamespaceRecord>,
    #[serde(default)]
    pub tenancy_roles: BTreeMap<String, Role>,
    #[serde(default)]
    pub tenancy_bindings: BTreeMap<Uuid, RoleBinding>,
    /// Legacy opaque role payload retained for on-disk compatibility.
    pub roles: serde_json::Value,
    /// Additive cluster-log payload for 009 Kafka ingest (see module docs / T073).
    #[serde(default)]
    pub kafka_ingests: BTreeMap<Uuid, serde_json::Value>,
    /// Additive cluster-log payload for 010 data_* JobRecord JSON (T061).
    #[serde(default)]
    pub data_jobs: BTreeMap<Uuid, serde_json::Value>,
    /// L0 container catalog rows (`id`, namespace, name, type, mode).
    #[serde(default)]
    pub l0_containers: BTreeMap<Uuid, serde_json::Value>,
    /// Legal-hold catalog rows. Release removes the id.
    #[serde(default)]
    pub legal_holds: BTreeMap<Uuid, serde_json::Value>,
    /// Named CDC stream catalog rows.
    #[serde(default)]
    pub cdc_streams: BTreeMap<Uuid, serde_json::Value>,
    /// L4 composition catalog rows.
    #[serde(default)]
    pub compositions: BTreeMap<Uuid, serde_json::Value>,
    /// Per-member drive inventory published into the cluster log (FR-003 / T065).
    #[serde(default)]
    pub drives: BTreeMap<Uuid, Vec<DriveInventory>>,
    /// Per-member memory inventory (FR-003 / T065).
    #[serde(default)]
    pub memory: BTreeMap<Uuid, MemoryInventory>,
    /// Applied `004` replica describe (health + lag); never schemas/definitions.
    #[serde(default)]
    pub replica_describe: DescribeSnapshot,
    /// Declared cluster topologies for `025` W4 `Distributed` (`FR-CH-134`).
    /// Additive cluster-log metadata; the topology is never duplicated in a
    /// handler or a hardcoded list.
    #[serde(default)]
    pub cluster_topologies: BTreeMap<String, ClusterTopologyRecord>,
    /// `025` W4 `FR-CH-104/154`: expanded replication path → group. Additive
    /// cluster-log metadata; the row semantics stay with the base engine.
    #[serde(default)]
    pub replication_groups: BTreeMap<String, ReplicationGroupRecord>,
    /// `025` W4 `FR-CH-135/136/211`: durable `ON CLUSTER` DDL tasks keyed by
    /// task id. The control plane is the authority every node reads for
    /// `system.distributed_ddl_queue`; a restart replays the queue instead of
    /// losing per-shard outcomes.
    #[serde(default)]
    pub distributed_ddl: BTreeMap<Uuid, DistributedDdlTaskView>,
    pub voter_set: VoterSet,
    pub exclusive_data: bool,
    pub hlc: HlcStamp,
}

impl ClusterState {
    pub fn bootstrap(
        cluster_uuid: Uuid,
        cluster_name: impl Into<String>,
        self_id: Uuid,
        self_name: impl Into<String>,
    ) -> Self {
        let mut members = BTreeMap::new();
        members.insert(
            self_id,
            MemberRecord {
                node_id: self_id,
                node_name: self_name.into(),
                status: MemberStatus::Ready,
                labels: BTreeMap::new(),
            },
        );
        let voter_set = VoterSet::singleton(GroupId::Cluster, self_id).expect("singleton odd");
        Self {
            cluster_uuid,
            cluster_name: cluster_name.into(),
            members,
            namespaces: BTreeMap::new(),
            tenancy_namespaces: BTreeMap::new(),
            tenancy_roles: BTreeMap::new(),
            tenancy_bindings: BTreeMap::new(),
            roles: serde_json::json!({}),
            kafka_ingests: BTreeMap::new(),
            data_jobs: BTreeMap::new(),
            l0_containers: BTreeMap::new(),
            legal_holds: BTreeMap::new(),
            cdc_streams: BTreeMap::new(),
            compositions: BTreeMap::new(),
            drives: BTreeMap::new(),
            memory: BTreeMap::new(),
            replica_describe: DescribeSnapshot::default(),
            cluster_topologies: BTreeMap::new(),
            replication_groups: BTreeMap::new(),
            distributed_ddl: BTreeMap::new(),
            voter_set,
            exclusive_data: false,
            hlc: HlcStamp {
                domain_id: "cluster".into(),
                physical_micros: spacestorage_clocks::stamp::wall_micros(),
                logical: 0,
                node_id: self_id,
            },
        }
    }

    pub fn member_ids_ordered(&self) -> Vec<Uuid> {
        let mut ids: Vec<Uuid> = self.members.keys().copied().collect();
        ids.sort();
        ids
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum ClusterOp {
    AdmitMember {
        record: MemberRecord,
    },
    CreateNamespace {
        id: Uuid,
        name: String,
    },
    RenameNamespace {
        id: Uuid,
        new_name: String,
    },
    DeleteNamespace {
        id: Uuid,
    },
    /// A tenancy operation with a leader-assigned id for deterministic create apply.
    Tenancy {
        tenancy_op: TenancyOp,
        #[serde(default)]
        assigned_id: Option<Uuid>,
    },
    SetRoles {
        roles: serde_json::Value,
    },
    SetExclusiveData {
        on: bool,
    },
    SetVoterSet {
        voter_set: VoterSet,
    },
    /// Publish member drive inventory (FR-003); never carries schemas/definitions.
    PublishDrives {
        node_id: Uuid,
        drives: Vec<DriveInventory>,
    },
    /// Publish member memory inventory (FR-003).
    PublishMemory {
        node_id: Uuid,
        memory: MemoryInventory,
    },
    /// Upsert Kafka ingest declaration (009) into the cluster log (additive T073).
    UpsertKafkaIngest {
        decl: serde_json::Value,
    },
    /// Delete Kafka ingest by id (009).
    DeleteKafkaIngest {
        id: Uuid,
    },
    /// Upsert 010 data_* JobRecord (cluster-scoped jobs; T061).
    UpsertDataJob {
        job: serde_json::Value,
    },
    /// Delete a finished/cancelled data job from the cluster log.
    DeleteDataJob {
        id: Uuid,
    },
    /// Upsert one L0 catalog row (operational cluster). JSON includes `id`.
    UpsertL0Container {
        record: serde_json::Value,
    },
    /// Upsert one legal hold. JSON includes `id`.
    UpsertLegalHold {
        hold: serde_json::Value,
    },
    /// Drop one legal hold from the cluster catalog.
    ReleaseLegalHold {
        id: Uuid,
    },
    /// Upsert one CDC stream catalog row. JSON includes `id`.
    UpsertCdcStream {
        record: serde_json::Value,
    },
    /// Upsert one composition catalog row. JSON includes `id`.
    UpsertComposition {
        record: serde_json::Value,
    },
    /// `004` placement event (`ReplicaHealth`, …). Never schemas or container definitions.
    PlacementEvent {
        event: PlacementEvent,
    },
    /// Declare or replace one named cluster topology (`025` W4 `FR-CH-134`).
    /// Additive metadata: it names members/replicas, never a schema.
    UpsertClusterTopology {
        topology: ClusterTopologyRecord,
    },
    /// Register/merge one `ReplicatedMergeTree` group (`025` W4
    /// `FR-CH-104/154`). Validation happens before the append; this apply is
    /// the applied-state merge every node sees.
    UpsertReplicationGroup {
        group: ReplicationGroupRecord,
    },
    /// Publish one replica's applied part set and position (`025` W4
    /// `FR-CH-143/144/150`). Identity, epoch and part immutability are validated
    /// before the append (`ControlPlane::publish_replica_parts`); this apply is
    /// the deterministic merge every node sees: a part name is never replaced
    /// by a different identity.
    PublishReplicaParts {
        group: String,
        replica: String,
        node_id: Uuid,
        epoch: u64,
        applied_position: u64,
        parts: Vec<ReplicatedPart>,
    },
    /// Record one durable `ON CLUSTER` DDL task before any shard is contacted
    /// (`025` W4 `FR-CH-135`). Applying the same task id twice is a no-op: the
    /// first record stands.
    CreateDistributedDdl {
        task: DistributedDdlTaskView,
    },
    /// Record one host's DDL outcome (`025` W4 `FR-CH-135/136/211`). The update
    /// is keyed by task id and entry, so it is idempotent and never creates a
    /// second row.
    UpdateDistributedDdlShard {
        task_id: Uuid,
        entry: u64,
        status: DdlTaskStatus,
        #[serde(default)]
        exception_code: u32,
        #[serde(default)]
        exception_text: String,
        #[serde(default)]
        query_duration_ms: u64,
    },
}

fn json_record_id(v: &serde_json::Value) -> Option<Uuid> {
    v.get("id").and_then(|id| match id {
        serde_json::Value::String(s) => Uuid::parse_str(s).ok(),
        other => serde_json::from_value::<Uuid>(other.clone()).ok(),
    })
}

impl ClusterState {
    pub fn apply(&mut self, op: ClusterOp, hlc: HlcStamp) {
        match op {
            ClusterOp::AdmitMember { record } => {
                self.members.insert(record.node_id, record);
            }
            ClusterOp::CreateNamespace { id, name } => {
                self.namespaces.insert(
                    id,
                    NamespaceListEntry {
                        id,
                        name,
                        group_id: GroupId::Namespace(id),
                    },
                );
            }
            ClusterOp::RenameNamespace { id, new_name } => {
                if let Some(e) = self.namespaces.get_mut(&id) {
                    e.name = new_name;
                }
            }
            ClusterOp::DeleteNamespace { id } => {
                self.namespaces.remove(&id);
            }
            ClusterOp::Tenancy {
                tenancy_op,
                assigned_id,
            } => {
                self.apply_tenancy(tenancy_op, assigned_id);
            }
            ClusterOp::SetRoles { roles } => {
                self.roles = roles;
            }
            ClusterOp::SetExclusiveData { on } => {
                self.exclusive_data = on;
            }
            ClusterOp::SetVoterSet { voter_set } => {
                self.voter_set = voter_set;
            }
            ClusterOp::PublishDrives { node_id, drives } => {
                self.drives.insert(node_id, drives);
            }
            ClusterOp::PublishMemory { node_id, memory } => {
                self.memory.insert(node_id, memory);
            }
            ClusterOp::UpsertKafkaIngest { decl } => {
                if let Some(id) = json_record_id(&decl) {
                    self.kafka_ingests.insert(id, decl);
                }
            }
            ClusterOp::DeleteKafkaIngest { id } => {
                self.kafka_ingests.remove(&id);
            }
            ClusterOp::UpsertDataJob { job } => {
                if let Some(id) = json_record_id(&job) {
                    self.data_jobs.insert(id, job);
                }
            }
            ClusterOp::DeleteDataJob { id } => {
                self.data_jobs.remove(&id);
            }
            ClusterOp::UpsertL0Container { record } => {
                if let Some(id) = json_record_id(&record) {
                    self.l0_containers.insert(id, record);
                }
            }
            ClusterOp::UpsertLegalHold { hold } => {
                if let Some(id) = json_record_id(&hold) {
                    self.legal_holds.insert(id, hold);
                }
            }
            ClusterOp::ReleaseLegalHold { id } => {
                self.legal_holds.remove(&id);
            }
            ClusterOp::UpsertCdcStream { record } => {
                if let Some(id) = json_record_id(&record) {
                    self.cdc_streams.insert(id, record);
                }
            }
            ClusterOp::UpsertComposition { record } => {
                if let Some(id) = json_record_id(&record) {
                    self.compositions.insert(id, record);
                }
            }
            ClusterOp::PlacementEvent { event } => {
                apply_placement_event(&mut self.replica_describe, &event);
            }
            ClusterOp::UpsertClusterTopology { topology } => {
                self.cluster_topologies
                    .insert(topology.cluster.clone(), topology);
            }
            ClusterOp::UpsertReplicationGroup { group } => {
                self.replication_groups.insert(group.group.clone(), group);
            }
            ClusterOp::CreateDistributedDdl { task } => {
                // Idempotent per task id: a replayed create never replaces the
                // record (and never resets a status a later op has advanced).
                self.distributed_ddl.entry(task.task_id).or_insert(task);
            }
            ClusterOp::UpdateDistributedDdlShard {
                task_id,
                entry,
                status,
                exception_code,
                exception_text,
                query_duration_ms,
            } => {
                if let Some(task) = self.distributed_ddl.get_mut(&task_id) {
                    if let Some(shard) = task.shards.iter_mut().find(|shard| shard.entry == entry) {
                        shard.status = status;
                        shard.exception_code = exception_code;
                        shard.exception_text = exception_text;
                        shard.query_duration_ms = query_duration_ms;
                    }
                }
            }
            ClusterOp::PublishReplicaParts {
                group,
                replica,
                node_id,
                epoch,
                applied_position,
                parts,
            } => {
                // Deterministic apply: only the owning node at the current epoch
                // advances the record; a conflicting part name keeps its first
                // immutable identity. The leader validated this op before the
                // append, so the same branch runs on every node.
                if let Some(record) = self.replication_groups.get_mut(&group) {
                    if let Some(member) = record
                        .members
                        .iter_mut()
                        .find(|member| member.replica == replica)
                    {
                        if member.node_id == node_id && member.epoch == epoch {
                            member.applied_position = member.applied_position.max(applied_position);
                            for part in parts {
                                if member
                                    .parts
                                    .iter()
                                    .any(|existing| existing.part_name == part.part_name)
                                {
                                    continue;
                                }
                                member.parts.push(part);
                            }
                            member.parts.sort_by(|left, right| {
                                (&left.partition_id, left.level, left.seq).cmp(&(
                                    &right.partition_id,
                                    right.level,
                                    right.seq,
                                ))
                            });
                        }
                    }
                }
            }
        }
        self.hlc = hlc;
    }

    fn apply_tenancy(&mut self, op: TenancyOp, assigned_id: Option<Uuid>) {
        match op {
            TenancyOp::NamespaceCreate { name } => {
                if let Some(id) = assigned_id {
                    if let Ok(record) = NamespaceRecord::with_id(id, name.clone()) {
                        self.namespaces.insert(
                            id,
                            NamespaceListEntry {
                                id,
                                name,
                                group_id: GroupId::Namespace(id),
                            },
                        );
                        self.tenancy_namespaces.insert(id, record);
                    }
                }
            }
            TenancyOp::NamespaceRename { id, new_name } => {
                if let Some(record) = self.tenancy_namespaces.get_mut(&id) {
                    record.name = new_name.clone();
                }
                if let Some(record) = self.namespaces.get_mut(&id) {
                    record.name = new_name;
                }
            }
            TenancyOp::NamespaceDelete { id, .. } => {
                self.tenancy_namespaces.remove(&id);
                self.namespaces.remove(&id);
            }
            TenancyOp::QuotaReplace { id, quotas } => {
                if let Some(record) = self.tenancy_namespaces.get_mut(&id) {
                    record.quotas = quotas;
                }
            }
            TenancyOp::PolicyReplace { id, policies } => {
                if let Some(record) = self.tenancy_namespaces.get_mut(&id) {
                    record.policies = policies;
                }
            }
            TenancyOp::RolePut { role } => {
                self.tenancy_roles.insert(role.name.clone(), role);
            }
            TenancyOp::RoleBindingPut { binding } => {
                self.tenancy_bindings.insert(binding.principal_id, binding);
            }
            TenancyOp::RoleBindingDelete { principal_id } => {
                self.tenancy_bindings.remove(&principal_id);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use spacestorage_placement::{ReplicaHealth, ReplicaLag};
    use std::time::Duration;

    #[test]
    fn placement_replica_health_updates_describe_not_schemas() {
        let self_id = Uuid::nil();
        let mut st = ClusterState::bootstrap(Uuid::nil(), "c", self_id, "n1");
        let event = PlacementEvent::ReplicaHealth {
            id: Uuid::nil(),
            origin: "n1".into(),
            namespace: "ns".into(),
            container: "kv".into(),
            node_name: "n2".into(),
            health: ReplicaHealth::Behind,
            lag: ReplicaLag::new(Duration::from_millis(3210), 4),
            replica_id: None,
        };
        st.apply(
            ClusterOp::PlacementEvent { event },
            HlcStamp {
                domain_id: "cluster".into(),
                physical_micros: 1,
                logical: 0,
                node_id: self_id,
            },
        );
        let rows = st.replica_describe.describe_container("ns", "kv");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].lag.duration_ms, 3210);
        assert_eq!(rows[0].health, ReplicaHealth::Behind);
        // Cluster log still has no schema/definition maps — only describe rows.
        assert!(st.namespaces.is_empty());
    }

    #[test]
    fn later_catalog_ops_survive_apply() {
        let self_id = Uuid::nil();
        let mut st = ClusterState::bootstrap(Uuid::nil(), "c", self_id, "n1");
        let hlc = HlcStamp {
            domain_id: "cluster".into(),
            physical_micros: 1,
            logical: 0,
            node_id: self_id,
        };
        let l0_id = Uuid::from_u128(1);
        let hold_id = Uuid::from_u128(2);
        let cdc_id = Uuid::from_u128(3);
        let comp_id = Uuid::from_u128(4);
        st.apply(
            ClusterOp::UpsertL0Container {
                record: serde_json::json!({"id": l0_id, "namespace": "acme", "name": "ht"}),
            },
            hlc.clone(),
        );
        st.apply(
            ClusterOp::UpsertLegalHold {
                hold: serde_json::json!({"id": hold_id, "namespace": "acme"}),
            },
            hlc.clone(),
        );
        st.apply(
            ClusterOp::UpsertCdcStream {
                record: serde_json::json!({"id": cdc_id, "name": "orders"}),
            },
            hlc.clone(),
        );
        st.apply(
            ClusterOp::UpsertComposition {
                record: serde_json::json!({"id": comp_id, "name": "fed"}),
            },
            hlc.clone(),
        );
        assert!(st.l0_containers.contains_key(&l0_id));
        assert!(st.legal_holds.contains_key(&hold_id));
        assert!(st.cdc_streams.contains_key(&cdc_id));
        assert!(st.compositions.contains_key(&comp_id));
        st.apply(ClusterOp::ReleaseLegalHold { id: hold_id }, hlc);
        assert!(!st.legal_holds.contains_key(&hold_id));
    }
}
