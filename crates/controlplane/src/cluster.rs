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
use spacestorage_authz::{AccessKeyRecord, PrincipalRecord};
use spacestorage_tenancy::roles::{Role, RoleBinding};
use spacestorage_tenancy::{NamespaceRecord, TenancyOp};
use spacestorage_types::ContainerDefinitionRecord;
use std::collections::{BTreeMap, BTreeSet};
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

/// Key-level leadership lease for a mutable collection key (`030`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct KeyLease {
    pub holder: Uuid,
    pub term: u64,
    pub expires_at_micros: u64,
}

/// Committed replica pin for one catalog container (`029`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ContainerPlacement {
    pub container_id: Uuid,
    pub namespace: String,
    pub container: String,
    pub quorum_domain: String,
    pub replication_factor: u32,
    pub generation: u64,
    pub replicas: BTreeSet<Uuid>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DrainReplicaPhase {
    Copying,
    Complete,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RebalanceReplicaPhase {
    Copying,
    Joined,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ContainerPlan {
    Drain {
        member_id: Uuid,
        replica_phase: DrainReplicaPhase,
        keys_total: u64,
        keys_copied: u64,
    },
    Rebalance {
        target: BTreeSet<Uuid>,
        replica_phase: RebalanceReplicaPhase,
        #[serde(default)]
        leaver: Option<Uuid>,
        keys_total: u64,
        keys_copied: u64,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReplicaCommitError {
    PlacementPlanConflict,
    PlacementGenerationChanged,
    NoPlacement,
    InvalidTransition,
    RemovalRefused,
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
    /// Not part of the durable cluster document. `cluster_snapshot` stamps the
    /// apply generation so a later identity projection can reject a stale copy.
    #[serde(skip, default)]
    pub projection_generation: u64,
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
    /// Committed container definitions keyed by container id (`030`).
    #[serde(default)]
    pub containers: BTreeMap<Uuid, ContainerDefinitionRecord>,
    /// Per-container committed replica lists (`029`).
    #[serde(default)]
    pub placements: BTreeMap<Uuid, ContainerPlacement>,
    /// Key-level leadership leases keyed by container id + key (`030`).
    #[serde(default)]
    pub key_leases: BTreeMap<(Uuid, Vec<u8>), KeyLease>,
    /// At most one active drain/rebalance plan per container (`029`).
    #[serde(default)]
    pub plans: BTreeMap<Uuid, ContainerPlan>,
    /// Durable tenant and admin principals (`031` US5).
    #[serde(default)]
    pub principals: BTreeMap<Uuid, PrincipalRecord>,
    /// Cluster-visible admin session revocations (`031` FR-014).
    #[serde(default)]
    pub session_revocations: BTreeMap<[u8; 32], u64>,
    /// Durable protocol access keys projected into S3/OpenSearch (`031` FR-012).
    #[serde(default)]
    pub access_keys: BTreeMap<String, AccessKeyRecord>,
    pub voter_set: VoterSet,
    pub exclusive_data: bool,
    pub hlc: HlcStamp,
}

impl ClusterState {
    /// Non-voters admitted in the cluster log are Raft learners in admin views.
    fn sync_learners_with_members(&mut self) {
        self.voter_set.learners = self
            .members
            .keys()
            .filter(|id| !self.voter_set.voters.contains(id))
            .copied()
            .collect();
        let _ = self.voter_set.validate();
    }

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
            projection_generation: 0,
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
            containers: BTreeMap::new(),
            placements: BTreeMap::new(),
            key_leases: BTreeMap::new(),
            plans: BTreeMap::new(),
            voter_set,
            exclusive_data: false,
            principals: BTreeMap::new(),
            session_revocations: BTreeMap::new(),
            access_keys: BTreeMap::new(),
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

    /// Sorted eligible durable `Ready` members in one quorum domain (`029`).
    pub fn eligible_durable_members(&self, quorum_domain: &str) -> Vec<Uuid> {
        let reserved = self.replicas_reserved_by_plans();
        let mut eligible: Vec<Uuid> = self
            .members
            .iter()
            .filter_map(|(id, m)| {
                if reserved.contains(id) {
                    return None;
                }
                if !matches!(m.status, MemberStatus::Ready) {
                    return None;
                }
                let domain = m
                    .labels
                    .get("quorum_domain")
                    .map(|s| s.as_str())
                    .unwrap_or("default");
                if domain != quorum_domain {
                    return None;
                }
                if m.labels
                    .get("storage_mode")
                    .is_some_and(|s| s.eq_ignore_ascii_case("memory"))
                {
                    return None;
                }
                Some((*id, m.node_id))
            })
            .map(|(id, _)| id)
            .collect();
        eligible.sort_by_key(|id| self.members.get(id).map(|m| m.node_id).unwrap_or(*id));
        eligible
    }

    /// Initial RF and replica ids for a first `CommitReplicaList` (`029`).
    pub fn initial_replica_list(
        &self,
        quorum_domain: &str,
    ) -> Result<(u32, BTreeSet<Uuid>), &'static str> {
        let eligible = self.eligible_durable_members(quorum_domain);
        let n = eligible.len();
        let rf = if n >= 3 {
            3
        } else if n == 1 {
            1
        } else {
            return Err("PlacementUnsatisfiable");
        };
        let replicas: BTreeSet<Uuid> = eligible.into_iter().take(rf as usize).collect();
        Ok((rf, replicas))
    }

    /// Members blocked from other containers' pins while draining (`029` FR-003).
    pub fn replicas_reserved_by_plans(&self) -> BTreeSet<Uuid> {
        let mut reserved = BTreeSet::new();
        for plan in self.plans.values() {
            match plan {
                ContainerPlan::Drain { member_id, .. } => {
                    reserved.insert(*member_id);
                }
                ContainerPlan::Rebalance {
                    target,
                    replica_phase,
                    ..
                } => {
                    if matches!(
                        replica_phase,
                        RebalanceReplicaPhase::Copying | RebalanceReplicaPhase::Joined
                    ) {
                        reserved.extend(target.iter().copied());
                    }
                }
            }
        }
        reserved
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
    /// Create or replace one container definition and, on create, its
    /// generation-1 replica list in the same fold (`030`).
    UpsertContainer {
        definition: ContainerDefinitionRecord,
        initial_replicas: BTreeSet<Uuid>,
        replication_factor: u32,
        quorum_domain: String,
    },
    /// Remove one container definition, its placement row and its key leases.
    DropContainer {
        container_id: Uuid,
    },
    /// Commit or bump the container replica list (`029`), renamed in `030`.
    /// The `029` name remains a serde alias so old logs decode.
    #[serde(alias = "commit_replica_list")]
    SetReplicaList {
        container_id: Uuid,
        namespace: String,
        container: String,
        quorum_domain: String,
        replication_factor: u32,
        generation: u64,
        replicas: BTreeSet<Uuid>,
    },
    /// Take key-level leadership for a mutable collection key.
    AcquireKeyLease {
        container_id: Uuid,
        key: Vec<u8>,
        holder: Uuid,
        term: u64,
        expires_at_micros: u64,
    },
    /// Give up key-level leadership.
    ReleaseKeyLease {
        container_id: Uuid,
        key: Vec<u8>,
        holder: Uuid,
    },
    UpsertPlan {
        container_id: Uuid,
        plan: ContainerPlan,
    },
    ClearPlan {
        container_id: Uuid,
    },
    CommitRemoval {
        container_id: Uuid,
        generation: u64,
        proposed: BTreeSet<Uuid>,
        /// When true, rebalance in-plan retire (phase `joined`, scan finished).
        #[serde(default)]
        rebalance_retire: bool,
    },
    UpsertPrincipal {
        record: PrincipalRecord,
    },
    DisablePrincipal {
        id: Uuid,
    },
    RevokeSession {
        token_hash: [u8; 32],
        revoked_at_micros: u64,
    },
    /// Delete a principal and its protocol access keys (`031` FR-008).
    DeletePrincipal {
        id: Uuid,
    },
    /// Create or rotate a durable protocol access key (`031` FR-012).
    UpsertAccessKey {
        record: AccessKeyRecord,
    },
    /// Revoke one protocol access key; it disappears from the projection.
    RevokeAccessKey {
        access_key_id: String,
    },
    /// Delete one protocol access key (same durable removal as revoke).
    DeleteAccessKey {
        access_key_id: String,
    },
}

fn is_replica_commit_op(op: &ClusterOp) -> bool {
    matches!(
        op,
        ClusterOp::SetReplicaList { .. }
            | ClusterOp::UpsertPlan { .. }
            | ClusterOp::ClearPlan { .. }
            | ClusterOp::CommitRemoval { .. }
    )
}

fn json_record_id(v: &serde_json::Value) -> Option<Uuid> {
    v.get("id").and_then(|id| match id {
        serde_json::Value::String(s) => Uuid::parse_str(s).ok(),
        other => serde_json::from_value::<Uuid>(other.clone()).ok(),
    })
}

impl ClusterState {
    /// Apply with replica-commit validation surfaced (unit tests).
    pub fn try_apply(&mut self, op: ClusterOp, hlc: HlcStamp) -> Result<(), ReplicaCommitError> {
        if is_replica_commit_op(&op) {
            self.apply_replica_commit(&op)?;
            self.hlc = hlc;
            return Ok(());
        }
        self.apply(op, hlc);
        Ok(())
    }

    fn apply_replica_commit(&mut self, op: &ClusterOp) -> Result<(), ReplicaCommitError> {
        match op {
            ClusterOp::SetReplicaList {
                container_id,
                namespace,
                container,
                quorum_domain,
                replication_factor,
                generation,
                replicas,
            } => {
                if let Some(existing) = self.placements.get(container_id) {
                    if existing.generation == *generation && existing.replicas == *replicas {
                        return Ok(());
                    }
                    if *generation != existing.generation + 1 {
                        return Err(ReplicaCommitError::PlacementGenerationChanged);
                    }
                } else if *generation != 1 {
                    return Err(ReplicaCommitError::PlacementGenerationChanged);
                }
                self.placements.insert(
                    *container_id,
                    ContainerPlacement {
                        container_id: *container_id,
                        namespace: namespace.clone(),
                        container: container.clone(),
                        quorum_domain: quorum_domain.clone(),
                        replication_factor: *replication_factor,
                        generation: *generation,
                        replicas: replicas.clone(),
                    },
                );
                Ok(())
            }
            ClusterOp::UpsertPlan { container_id, plan } => {
                let placement = self
                    .placements
                    .get(container_id)
                    .ok_or(ReplicaCommitError::NoPlacement)?;
                if let Some(existing) = self.plans.get(container_id) {
                    let same_kind = match (existing, plan) {
                        (ContainerPlan::Drain { .. }, ContainerPlan::Drain { .. }) => true,
                        (ContainerPlan::Rebalance { .. }, ContainerPlan::Rebalance { .. }) => true,
                        _ => false,
                    };
                    if !same_kind {
                        return Err(ReplicaCommitError::PlacementPlanConflict);
                    }
                    match (existing, plan) {
                        (
                            ContainerPlan::Drain {
                                replica_phase: DrainReplicaPhase::Copying,
                                ..
                            },
                            ContainerPlan::Drain {
                                replica_phase: DrainReplicaPhase::Complete,
                                keys_total,
                                keys_copied,
                                member_id,
                                ..
                            },
                        ) => {
                            self.plans.insert(
                                *container_id,
                                ContainerPlan::Drain {
                                    member_id: *member_id,
                                    replica_phase: DrainReplicaPhase::Complete,
                                    keys_total: *keys_total,
                                    keys_copied: *keys_copied,
                                },
                            );
                            Ok(())
                        }
                        (
                            ContainerPlan::Rebalance {
                                target: old_target,
                                replica_phase: RebalanceReplicaPhase::Copying,
                                leaver: old_leaver,
                                ..
                            },
                            ContainerPlan::Rebalance {
                                target,
                                replica_phase: RebalanceReplicaPhase::Joined,
                                leaver,
                                keys_total,
                                keys_copied,
                            },
                        ) if target == old_target => {
                            let mut superset = placement.replicas.clone();
                            superset.extend(target.iter().copied());
                            let generation = placement.generation + 1;
                            self.placements.insert(
                                *container_id,
                                ContainerPlacement {
                                    generation,
                                    replicas: superset,
                                    ..placement.clone()
                                },
                            );
                            self.plans.insert(
                                *container_id,
                                ContainerPlan::Rebalance {
                                    target: target.clone(),
                                    replica_phase: RebalanceReplicaPhase::Joined,
                                    leaver: leaver.or(*old_leaver),
                                    keys_total: *keys_total,
                                    keys_copied: *keys_copied,
                                },
                            );
                            Ok(())
                        }
                        _ if std::mem::discriminant(existing) == std::mem::discriminant(plan) => {
                            self.plans.insert(*container_id, plan.clone());
                            Ok(())
                        }
                        _ => Err(ReplicaCommitError::InvalidTransition),
                    }
                } else {
                    // Fresh plan insert (operator start validated before append).
                    self.plans.insert(*container_id, plan.clone());
                    Ok(())
                }
            }
            ClusterOp::ClearPlan { container_id } => {
                self.plans.remove(container_id);
                Ok(())
            }
            ClusterOp::CommitRemoval {
                container_id,
                generation,
                proposed,
                rebalance_retire,
            } => {
                let placement = self
                    .placements
                    .get(container_id)
                    .ok_or(ReplicaCommitError::NoPlacement)?;
                if *generation != placement.generation + 1 {
                    return Err(ReplicaCommitError::PlacementGenerationChanged);
                }
                let completed: BTreeSet<Uuid> = match self.plans.get(container_id) {
                    Some(ContainerPlan::Drain {
                        member_id,
                        replica_phase: DrainReplicaPhase::Complete,
                        ..
                    }) => BTreeSet::from([*member_id]),
                    Some(ContainerPlan::Rebalance {
                        target,
                        replica_phase: RebalanceReplicaPhase::Joined,
                        leaver: Some(leaver),
                        ..
                    }) if *rebalance_retire => {
                        if proposed != target {
                            return Err(ReplicaCommitError::RemovalRefused);
                        }
                        BTreeSet::from([*leaver])
                    }
                    Some(_) if *rebalance_retire => {
                        return Err(ReplicaCommitError::RemovalRefused);
                    }
                    _ => BTreeSet::new(),
                };
                use spacestorage_placement::propose_replica_set_removal;
                if propose_replica_set_removal(&placement.replicas, proposed, &completed).is_err() {
                    return Err(ReplicaCommitError::RemovalRefused);
                }
                self.placements.insert(
                    *container_id,
                    ContainerPlacement {
                        generation: *generation,
                        replicas: proposed.clone(),
                        ..placement.clone()
                    },
                );
                self.plans.remove(container_id);
                Ok(())
            }
            _ => Ok(()),
        }
    }

    pub fn apply(&mut self, op: ClusterOp, hlc: HlcStamp) {
        if is_replica_commit_op(&op) {
            let _ = self.apply_replica_commit(&op);
            self.hlc = hlc;
            return;
        }
        match op {
            ClusterOp::AdmitMember { record } => {
                self.members.insert(record.node_id, record);
                self.sync_learners_with_members();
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
            ClusterOp::UpsertContainer {
                definition,
                initial_replicas,
                replication_factor,
                quorum_domain,
            } => {
                let container_id = definition.container_id;
                self.containers.insert(container_id, definition);
                if !self.placements.contains_key(&container_id) {
                    let record = self.containers.get(&container_id).expect("just inserted");
                    self.placements.insert(
                        container_id,
                        ContainerPlacement {
                            container_id,
                            namespace: record.namespace.clone(),
                            container: record.name.clone(),
                            quorum_domain,
                            replication_factor,
                            generation: 1,
                            replicas: initial_replicas,
                        },
                    );
                }
            }
            ClusterOp::DropContainer { container_id } => {
                self.containers.remove(&container_id);
                self.placements.remove(&container_id);
                self.key_leases.retain(|(id, _), _| *id != container_id);
            }
            ClusterOp::AcquireKeyLease {
                container_id,
                key,
                holder,
                term,
                expires_at_micros,
            } => {
                let slot = self
                    .key_leases
                    .entry((container_id, key))
                    .or_insert(KeyLease {
                        holder,
                        term,
                        expires_at_micros,
                    });
                let accept = if slot.holder == holder {
                    term >= slot.term
                } else {
                    term == slot.term + 1
                };
                if accept && (slot.holder != holder || term > slot.term) {
                    slot.holder = holder;
                    slot.term = term;
                    slot.expires_at_micros = expires_at_micros;
                } else if accept && slot.holder == holder && term == slot.term {
                    // Same renewal: keep term, refresh expiry if later.
                    slot.expires_at_micros = slot.expires_at_micros.max(expires_at_micros);
                }
            }
            ClusterOp::ReleaseKeyLease {
                container_id,
                key,
                holder,
            } => {
                if self
                    .key_leases
                    .get(&(container_id, key.clone()))
                    .is_some_and(|lease| lease.holder == holder)
                {
                    self.key_leases.remove(&(container_id, key));
                }
            }
            ClusterOp::UpsertPrincipal { record } => {
                self.principals.insert(record.id, record);
            }
            ClusterOp::DisablePrincipal { id } => {
                if let Some(record) = self.principals.get_mut(&id) {
                    record.enabled = false;
                }
            }
            ClusterOp::RevokeSession {
                token_hash,
                revoked_at_micros,
            } => {
                self.session_revocations
                    .insert(token_hash, revoked_at_micros);
            }
            ClusterOp::DeletePrincipal { id } => {
                if let Some(removed) = self.principals.remove(&id) {
                    let login = removed.login.as_str();
                    self.access_keys.retain(|_, key| key.login != login);
                }
            }
            ClusterOp::UpsertAccessKey { record } => {
                self.access_keys
                    .insert(record.access_key_id.clone(), record);
            }
            ClusterOp::RevokeAccessKey { access_key_id }
            | ClusterOp::DeleteAccessKey { access_key_id } => {
                self.access_keys.remove(&access_key_id);
            }
            ClusterOp::SetReplicaList { .. }
            | ClusterOp::UpsertPlan { .. }
            | ClusterOp::ClearPlan { .. }
            | ClusterOp::CommitRemoval { .. } => {}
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

    fn test_hlc(self_id: Uuid) -> HlcStamp {
        HlcStamp {
            domain_id: "cluster".into(),
            physical_micros: 1,
            logical: 0,
            node_id: self_id,
        }
    }

    fn seed_placement(st: &mut ClusterState, cid: Uuid) {
        let a = Uuid::from_u128(10);
        let b = Uuid::from_u128(11);
        let c = Uuid::from_u128(12);
        let mut replicas = BTreeSet::new();
        replicas.insert(a);
        replicas.insert(b);
        replicas.insert(c);
        st.placements.insert(
            cid,
            ContainerPlacement {
                container_id: cid,
                namespace: "demo".into(),
                container: "redis".into(),
                quorum_domain: "default".into(),
                replication_factor: 3,
                generation: 1,
                replicas,
            },
        );
    }

    #[test]
    fn upsert_plan_rejects_cross_kind_conflict() {
        let self_id = Uuid::nil();
        let mut st = ClusterState::bootstrap(Uuid::nil(), "c", self_id, "n1");
        let cid = Uuid::from_u128(42);
        seed_placement(&mut st, cid);
        let hlc = test_hlc(self_id);
        st.try_apply(
            ClusterOp::UpsertPlan {
                container_id: cid,
                plan: ContainerPlan::Drain {
                    member_id: Uuid::from_u128(10),
                    replica_phase: DrainReplicaPhase::Copying,
                    keys_total: 0,
                    keys_copied: 0,
                },
            },
            hlc.clone(),
        )
        .unwrap();
        let err = st
            .try_apply(
                ClusterOp::UpsertPlan {
                    container_id: cid,
                    plan: ContainerPlan::Rebalance {
                        target: BTreeSet::new(),
                        replica_phase: RebalanceReplicaPhase::Copying,
                        leaver: None,
                        keys_total: 0,
                        keys_copied: 0,
                    },
                },
                hlc,
            )
            .unwrap_err();
        assert_eq!(err, ReplicaCommitError::PlacementPlanConflict);
    }

    #[test]
    fn upsert_plan_drain_copying_to_complete() {
        let self_id = Uuid::nil();
        let mut st = ClusterState::bootstrap(Uuid::nil(), "c", self_id, "n1");
        let cid = Uuid::from_u128(42);
        seed_placement(&mut st, cid);
        let member = Uuid::from_u128(10);
        let hlc = test_hlc(self_id);
        st.try_apply(
            ClusterOp::UpsertPlan {
                container_id: cid,
                plan: ContainerPlan::Drain {
                    member_id: member,
                    replica_phase: DrainReplicaPhase::Copying,
                    keys_total: 5,
                    keys_copied: 0,
                },
            },
            hlc.clone(),
        )
        .unwrap();
        st.try_apply(
            ClusterOp::UpsertPlan {
                container_id: cid,
                plan: ContainerPlan::Drain {
                    member_id: member,
                    replica_phase: DrainReplicaPhase::Complete,
                    keys_total: 5,
                    keys_copied: 5,
                },
            },
            hlc,
        )
        .unwrap();
        match st.plans.get(&cid) {
            Some(ContainerPlan::Drain {
                replica_phase: DrainReplicaPhase::Complete,
                keys_copied: 5,
                ..
            }) => {}
            other => panic!("expected complete drain plan, got {other:?}"),
        }
    }

    #[test]
    fn upsert_plan_rebalance_copying_to_joined_commits_superset() {
        let self_id = Uuid::nil();
        let mut st = ClusterState::bootstrap(Uuid::nil(), "c", self_id, "n1");
        let cid = Uuid::from_u128(42);
        seed_placement(&mut st, cid);
        let d = Uuid::from_u128(13);
        let mut target = st.placements.get(&cid).unwrap().replicas.clone();
        target.remove(&Uuid::from_u128(12));
        target.insert(d);
        let hlc = test_hlc(self_id);
        st.try_apply(
            ClusterOp::UpsertPlan {
                container_id: cid,
                plan: ContainerPlan::Rebalance {
                    target: target.clone(),
                    replica_phase: RebalanceReplicaPhase::Copying,
                    leaver: Some(Uuid::from_u128(12)),
                    keys_total: 1,
                    keys_copied: 0,
                },
            },
            hlc.clone(),
        )
        .unwrap();
        st.try_apply(
            ClusterOp::UpsertPlan {
                container_id: cid,
                plan: ContainerPlan::Rebalance {
                    target: target.clone(),
                    replica_phase: RebalanceReplicaPhase::Joined,
                    leaver: Some(Uuid::from_u128(12)),
                    keys_total: 1,
                    keys_copied: 1,
                },
            },
            hlc,
        )
        .unwrap();
        let placement = st.placements.get(&cid).unwrap();
        assert_eq!(placement.generation, 2);
        assert!(placement.replicas.contains(&d));
        assert_eq!(placement.replicas.len(), 4);
    }

    #[test]
    fn commit_removal_rebalance_retire_clears_plan() {
        let self_id = Uuid::nil();
        let mut st = ClusterState::bootstrap(Uuid::nil(), "c", self_id, "n1");
        let cid = Uuid::from_u128(42);
        seed_placement(&mut st, cid);
        let leaver = Uuid::from_u128(12);
        let d = Uuid::from_u128(13);
        let mut target = st.placements.get(&cid).unwrap().replicas.clone();
        target.remove(&leaver);
        target.insert(d);
        let hlc = test_hlc(self_id);
        st.try_apply(
            ClusterOp::UpsertPlan {
                container_id: cid,
                plan: ContainerPlan::Rebalance {
                    target: target.clone(),
                    replica_phase: RebalanceReplicaPhase::Copying,
                    leaver: Some(leaver),
                    keys_total: 0,
                    keys_copied: 0,
                },
            },
            hlc.clone(),
        )
        .unwrap();
        st.try_apply(
            ClusterOp::UpsertPlan {
                container_id: cid,
                plan: ContainerPlan::Rebalance {
                    target: target.clone(),
                    replica_phase: RebalanceReplicaPhase::Joined,
                    leaver: Some(leaver),
                    keys_total: 1,
                    keys_copied: 1,
                },
            },
            hlc.clone(),
        )
        .unwrap();
        st.try_apply(
            ClusterOp::CommitRemoval {
                container_id: cid,
                generation: 3,
                proposed: target.clone(),
                rebalance_retire: true,
            },
            hlc,
        )
        .unwrap();
        let placement = st.placements.get(&cid).unwrap();
        assert_eq!(placement.generation, 3);
        assert_eq!(placement.replicas, target);
        assert!(!st.plans.contains_key(&cid));
    }
    fn sample_definition(ns: &str, name: &str) -> spacestorage_types::ContainerDefinitionRecord {
        use spacestorage_types::{ContainerDefinition, StorageModeChoice, container_id_for};
        spacestorage_types::ContainerDefinitionRecord::new(
            ns,
            name,
            container_id_for(ns, name),
            ContainerDefinition {
                type_name: "kv_store".into(),
                mode: StorageModeChoice::Persistent,
                multi_active: false,
                schema: None,
                encryption: None,
            },
            "lab",
        )
    }

    #[test]
    fn upsert_container_writes_definition_and_generation_one_placement_in_one_fold() {
        let self_id = Uuid::nil();
        let mut st = ClusterState::bootstrap(Uuid::nil(), "c", self_id, "n1");
        let def = sample_definition("demo", "kv");
        let replicas = BTreeSet::from([Uuid::from_u128(1), Uuid::from_u128(2)]);
        st.try_apply(
            ClusterOp::UpsertContainer {
                definition: def.clone(),
                initial_replicas: replicas.clone(),
                replication_factor: 2,
                quorum_domain: "lab".into(),
            },
            test_hlc(self_id),
        )
        .unwrap();
        assert_eq!(st.containers.get(&def.container_id), Some(&def));
        let placement = st.placements.get(&def.container_id).unwrap();
        assert_eq!(placement.generation, 1);
        assert_eq!(placement.replicas, replicas);
        assert_eq!(placement.replication_factor, 2);
        assert_eq!(placement.quorum_domain, "lab");
        assert_eq!(placement.namespace, "demo");
        assert_eq!(placement.container, "kv");
    }

    #[test]
    fn second_upsert_with_same_set_is_noop_and_differing_set_does_not_change_placement() {
        let self_id = Uuid::nil();
        let mut st = ClusterState::bootstrap(Uuid::nil(), "c", self_id, "n1");
        let def = sample_definition("demo", "kv");
        let replicas = BTreeSet::from([Uuid::from_u128(1)]);
        st.apply(
            ClusterOp::UpsertContainer {
                definition: def.clone(),
                initial_replicas: replicas.clone(),
                replication_factor: 1,
                quorum_domain: "lab".into(),
            },
            test_hlc(self_id),
        );
        let before = st.placements.get(&def.container_id).cloned().unwrap();
        st.apply(
            ClusterOp::UpsertContainer {
                definition: def.clone(),
                initial_replicas: replicas,
                replication_factor: 1,
                quorum_domain: "lab".into(),
            },
            test_hlc(self_id),
        );
        assert_eq!(st.placements.get(&def.container_id), Some(&before));
        let different = BTreeSet::from([Uuid::from_u128(9)]);
        st.apply(
            ClusterOp::UpsertContainer {
                definition: def.clone(),
                initial_replicas: different,
                replication_factor: 3,
                quorum_domain: "lab".into(),
            },
            test_hlc(self_id),
        );
        let after = st.placements.get(&def.container_id).unwrap();
        assert_eq!(after.generation, 1);
        assert_eq!(after.replicas, before.replicas);
        assert_eq!(after.replication_factor, before.replication_factor);
    }

    #[test]
    fn drop_container_removes_definition_placement_and_all_key_leases() {
        let self_id = Uuid::nil();
        let mut st = ClusterState::bootstrap(Uuid::nil(), "c", self_id, "n1");
        let def = sample_definition("demo", "kv");
        let cid = def.container_id;
        st.apply(
            ClusterOp::UpsertContainer {
                definition: def,
                initial_replicas: BTreeSet::from([Uuid::from_u128(1)]),
                replication_factor: 1,
                quorum_domain: "lab".into(),
            },
            test_hlc(self_id),
        );
        for key in [b"a".to_vec(), b"b".to_vec()] {
            st.apply(
                ClusterOp::AcquireKeyLease {
                    container_id: cid,
                    key,
                    holder: Uuid::from_u128(5),
                    term: 1,
                    expires_at_micros: 10,
                },
                test_hlc(self_id),
            );
        }
        st.key_leases.insert(
            (Uuid::from_u128(99), b"other".to_vec()),
            KeyLease {
                holder: Uuid::from_u128(5),
                term: 1,
                expires_at_micros: 10,
            },
        );
        st.apply(
            ClusterOp::DropContainer { container_id: cid },
            test_hlc(self_id),
        );
        assert!(!st.containers.contains_key(&cid));
        assert!(!st.placements.contains_key(&cid));
        assert!(st.key_leases.keys().all(|(id, _)| *id != cid));
        assert!(
            st.key_leases
                .contains_key(&(Uuid::from_u128(99), b"other".to_vec()))
        );
    }

    #[test]
    fn set_replica_list_keeps_029_generation_rules_and_routes_through_apply_replica_commit() {
        let self_id = Uuid::nil();
        let mut st = ClusterState::bootstrap(Uuid::nil(), "c", self_id, "n1");
        let cid = Uuid::from_u128(42);
        let op = ClusterOp::SetReplicaList {
            container_id: cid,
            namespace: "demo".into(),
            container: "redis".into(),
            quorum_domain: "lab".into(),
            replication_factor: 1,
            generation: 1,
            replicas: BTreeSet::from([Uuid::from_u128(1)]),
        };
        assert!(is_replica_commit_op(&op));
        st.try_apply(op.clone(), test_hlc(self_id)).unwrap();
        assert_eq!(st.placements.get(&cid).unwrap().generation, 1);
        // Same generation and same replica set is a no-op.
        st.try_apply(op, test_hlc(self_id)).unwrap();
        // Skipping a generation is PlacementGenerationChanged.
        let skip = ClusterOp::SetReplicaList {
            container_id: cid,
            namespace: "demo".into(),
            container: "redis".into(),
            quorum_domain: "lab".into(),
            replication_factor: 1,
            generation: 3,
            replicas: BTreeSet::from([Uuid::from_u128(2)]),
        };
        assert_eq!(
            st.try_apply(skip, test_hlc(self_id)).unwrap_err(),
            ReplicaCommitError::PlacementGenerationChanged
        );
        let next = ClusterOp::SetReplicaList {
            container_id: cid,
            namespace: "demo".into(),
            container: "redis".into(),
            quorum_domain: "lab".into(),
            replication_factor: 1,
            generation: 2,
            replicas: BTreeSet::from([Uuid::from_u128(2)]),
        };
        st.try_apply(next, test_hlc(self_id)).unwrap();
        assert_eq!(st.placements.get(&cid).unwrap().generation, 2);
    }

    #[test]
    fn serde_decodes_legacy_commit_replica_list_into_set_replica_list() {
        let value = serde_json::json!({
            "op": "commit_replica_list",
            "container_id": Uuid::nil(),
            "namespace": "demo",
            "container": "redis",
            "quorum_domain": "lab",
            "replication_factor": 1,
            "generation": 1,
            "replicas": [Uuid::from_u128(1)],
        });
        let op: ClusterOp = serde_json::from_value(value).unwrap();
        assert!(matches!(op, ClusterOp::SetReplicaList { .. }));
    }

    #[test]
    fn acquire_key_lease_accepts_renewal_and_next_holder_only() {
        let self_id = Uuid::nil();
        let mut st = ClusterState::bootstrap(Uuid::nil(), "c", self_id, "n1");
        let cid = Uuid::from_u128(1);
        let p = Uuid::from_u128(2);
        let q = Uuid::from_u128(3);
        let acquire = |holder: Uuid, term: u64| ClusterOp::AcquireKeyLease {
            container_id: cid,
            key: b"k".to_vec(),
            holder,
            term,
            expires_at_micros: 100,
        };
        st.apply(acquire(p, 1), test_hlc(self_id));
        assert_eq!(st.key_leases.get(&(cid, b"k".to_vec())).unwrap().holder, p);
        // Same holder renewal with term >= existing.
        st.apply(acquire(p, 2), test_hlc(self_id));
        assert_eq!(st.key_leases.get(&(cid, b"k".to_vec())).unwrap().term, 2);
        // Lower term rejected: state unchanged.
        st.apply(acquire(p, 1), test_hlc(self_id));
        assert_eq!(st.key_leases.get(&(cid, b"k".to_vec())).unwrap().term, 2);
        // Different holder at same term rejected.
        st.apply(acquire(q, 2), test_hlc(self_id));
        assert_eq!(st.key_leases.get(&(cid, b"k".to_vec())).unwrap().holder, p);
        // Different holder skipping a term rejected.
        st.apply(acquire(q, 4), test_hlc(self_id));
        assert_eq!(st.key_leases.get(&(cid, b"k".to_vec())).unwrap().holder, p);
        // Holder change only with existing + 1.
        st.apply(acquire(q, 3), test_hlc(self_id));
        assert_eq!(st.key_leases.get(&(cid, b"k".to_vec())).unwrap().holder, q);
        assert_eq!(st.key_leases.get(&(cid, b"k".to_vec())).unwrap().term, 3);
    }

    #[test]
    fn release_key_lease_with_mismatched_holder_is_noop() {
        let self_id = Uuid::nil();
        let mut st = ClusterState::bootstrap(Uuid::nil(), "c", self_id, "n1");
        let cid = Uuid::from_u128(1);
        st.apply(
            ClusterOp::AcquireKeyLease {
                container_id: cid,
                key: b"k".to_vec(),
                holder: Uuid::from_u128(2),
                term: 1,
                expires_at_micros: 100,
            },
            test_hlc(self_id),
        );
        st.apply(
            ClusterOp::ReleaseKeyLease {
                container_id: cid,
                key: b"k".to_vec(),
                holder: Uuid::from_u128(3),
            },
            test_hlc(self_id),
        );
        assert!(st.key_leases.contains_key(&(cid, b"k".to_vec())));
        st.apply(
            ClusterOp::ReleaseKeyLease {
                container_id: cid,
                key: b"k".to_vec(),
                holder: Uuid::from_u128(2),
            },
            test_hlc(self_id),
        );
        assert!(!st.key_leases.contains_key(&(cid, b"k".to_vec())));
    }

    #[test]
    fn old_cluster_state_without_new_maps_decodes_into_empty_maps() {
        let mut value =
            serde_json::to_value(ClusterState::bootstrap(Uuid::nil(), "c", Uuid::nil(), "n1"))
                .unwrap();
        let obj = value.as_object_mut().unwrap();
        obj.remove("containers");
        obj.remove("key_leases");
        let decoded: ClusterState = serde_json::from_value(value).unwrap();
        assert!(decoded.containers.is_empty());
        assert!(decoded.key_leases.is_empty());
    }

    #[test]
    fn old_cluster_state_without_principal_maps_decodes_into_empty_maps() {
        let mut value =
            serde_json::to_value(ClusterState::bootstrap(Uuid::nil(), "c", Uuid::nil(), "n1"))
                .unwrap();
        let obj = value.as_object_mut().unwrap();
        obj.remove("principals");
        obj.remove("session_revocations");
        obj.remove("access_keys");
        let decoded: ClusterState = serde_json::from_value(value).unwrap();
        assert!(decoded.principals.is_empty());
        assert!(decoded.session_revocations.is_empty());
        assert!(decoded.access_keys.is_empty());
    }

    fn sample_principal(id: Uuid, login: &str, ns: Option<Uuid>) -> PrincipalRecord {
        use spacestorage_authz::LoginName;
        PrincipalRecord {
            id,
            login: LoginName::parse(login).unwrap(),
            scram: spacestorage_authz::principal::ScramVerifier {
                salt: vec![1],
                iterations: 4096,
                stored_key: vec![2; 32],
                server_key: vec![3; 32],
            },
            basic: None,
            digest_ha1: Default::default(),
            credential_generation: 1,
            enabled: true,
            bootstrap: false,
            namespace_binding: ns,
            cluster_admin: false,
        }
    }

    #[test]
    fn principal_upsert_disable_revoke_ordering() {
        let self_id = Uuid::nil();
        let mut st = ClusterState::bootstrap(Uuid::nil(), "c", self_id, "n1");
        let hlc = test_hlc(self_id);
        let pid = Uuid::from_u128(42);
        let ns = Uuid::from_u128(99);
        let record = sample_principal(pid, "tenant1", Some(ns));
        st.apply(ClusterOp::UpsertPrincipal { record: record.clone() }, hlc.clone());
        assert_eq!(st.principals.get(&pid).unwrap().enabled, true);

        st.apply(ClusterOp::DisablePrincipal { id: pid }, hlc.clone());
        assert_eq!(st.principals.get(&pid).unwrap().enabled, false);

        let mut rotated = record.clone();
        rotated.credential_generation = 2;
        rotated.enabled = true;
        st.apply(ClusterOp::UpsertPrincipal { record: rotated }, hlc.clone());
        assert_eq!(st.principals.get(&pid).unwrap().credential_generation, 2);

        let hash = [7u8; 32];
        st.apply(
            ClusterOp::RevokeSession {
                token_hash: hash,
                revoked_at_micros: 123,
            },
            hlc.clone(),
        );
        assert_eq!(st.session_revocations.get(&hash), Some(&123));

        let key = |secret: &str| spacestorage_authz::AccessKeyRecord {
            access_key_id: "AKIA123".into(),
            secret: secret.into(),
            namespace: Some("demo".into()),
            session_token: None,
            grants: spacestorage_authz::Verb::READ,
            login: "tenant1".into(),
        };
        st.apply(
            ClusterOp::UpsertAccessKey { record: key("first-secret") },
            hlc.clone(),
        );
        assert_eq!(st.access_keys.get("AKIA123").unwrap().secret, "first-secret");
        st.apply(
            ClusterOp::UpsertAccessKey { record: key("rotated-secret") },
            hlc.clone(),
        );
        assert_eq!(st.access_keys.get("AKIA123").unwrap().secret, "rotated-secret");
        st.apply(
            ClusterOp::RevokeAccessKey { access_key_id: "AKIA123".into() },
            hlc.clone(),
        );
        assert!(st.access_keys.is_empty());
        st.apply(
            ClusterOp::UpsertAccessKey { record: key("deletable") },
            hlc.clone(),
        );
        st.apply(
            ClusterOp::DeleteAccessKey { access_key_id: "AKIA123".into() },
            hlc.clone(),
        );
        assert!(st.access_keys.is_empty());
        st.apply(
            ClusterOp::UpsertAccessKey { record: key("bound-to-principal") },
            hlc.clone(),
        );
        st.apply(ClusterOp::DeletePrincipal { id: pid }, hlc);
        assert!(!st.principals.contains_key(&pid));
        assert!(st.access_keys.is_empty());
    }
}
