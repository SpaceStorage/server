pub mod apply;
pub mod cluster;
pub mod election_metrics;
pub mod error;
pub mod group;
pub mod lease;
pub mod membership;
pub mod metrics_agg;
pub mod namespace;
pub mod openraft_adapter;
pub mod openraft_store;
pub mod ops;
pub mod raft_net;
pub mod raft_store;
pub mod read;
pub mod restore;
pub mod topology;

// In-process Raft group + ControlPlane live in this module file below.

use crate::apply::ApplyEngine;
use crate::error::{ControlPlaneError, Result};
use crate::group::GroupId;
use crate::lease::fence_ordered_append;
use crate::membership::{MembershipOp, VoterSet};
use crate::metrics_agg::MetricsAggregator;
use crate::openraft_adapter::{
    RaftAppRequest, app_request_to_record, client_write_registered, forward_cluster_client_write,
    map_client_write_error,
};
use crate::openraft_store::SharedApplyEngine;
use crate::raft_net::{InProcessRaftNet, RaftAppend, RaftRpc, RaftVote};
use crate::raft_store::{RaftBody, RaftLogRecord, RaftStore};
use crate::read::ReadIndex;
use crate::restore::RestorePlan;
use openraft::ServerState;
use openraft::type_config::async_runtime::watch::WatchReceiver;
use parking_lot::Mutex as SyncMutex;
use spacestorage_clocks::HlcStamp;
use spacestorage_observability::Metrics;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::Mutex;
use uuid::Uuid;

pub use crate::cluster::{
    ClusterOp, ClusterReplicaRecord, ClusterShardRecord, ClusterState, ClusterTopologyRecord,
    ContainerPlacement, ContainerPlan, DrainReplicaPhase, DriveInventory, KeyLease, MemberRecord,
    MemberStatus, MemoryInventory, RebalanceReplicaPhase, ReplicaCommitError,
    ReplicationGroupMemberRecord, ReplicationGroupRecord,
};
pub use crate::election_metrics::record_election;
pub use crate::error::{ControlPlaneError as Error, Result as CpResult};
pub use crate::lease::LeadershipLease;
pub use crate::openraft_adapter::{
    ControlRaft, OPENRAFT_ACTIVE_PIN, PeerNetworkFactory, PeerRaftRegistry, RegistryRaftHandler,
    bootstrap_multi_voter, bootstrap_single_voter, dispatch_peer_rpc, mount_raft_handler_on_fabric,
    start_raft, start_raft_peered, start_raft_peered_with_secret, wait_for_leader,
};
pub use crate::raft_store::RAFT_FORMAT_VERSION;
pub use crate::topology::ControlPlaneTopology;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RaftRole {
    Follower,
    Candidate,
    Leader,
}

/// One Raft group: openraft runtime (`Raft::new`) owns elections/commit; [`RaftStore`]
/// keeps the SpaceStorage on-disk format for restore / read-index.
pub struct RaftGroup {
    pub group: GroupId,
    pub node_id: Uuid,
    pub store: RaftStore,
    /// Openraft 0.10 runtime (spawned via [`start_raft_peered_with_secret`]).
    pub raft: ControlRaft,
    pub role: RaftRole,
    pub leader: Option<Uuid>,
    pub voter_set: VoterSet,
    /// `host:port` stored on this node's [`openraft::BasicNode`] at initialize.
    pub local_addr: String,
    match_index: BTreeMap<Uuid, u64>,
    pub elections_total: AtomicU64,
}

impl RaftGroup {
    pub async fn open(
        data_dir: &Path,
        group: GroupId,
        node_id: Uuid,
        voter_set: VoterSet,
        registry: Arc<PeerRaftRegistry>,
        join_secret: Arc<Vec<u8>>,
        local_addr: String,
        apply: Option<SharedApplyEngine>,
    ) -> Result<Self> {
        let store = RaftStore::open(data_dir, group).await?;
        let persist = group.raft_dir(data_dir);
        let raft =
            start_raft_peered_with_secret(node_id, registry, join_secret, Some(persist), apply)
                .await?;
        Ok(Self {
            group,
            node_id,
            store,
            raft,
            role: RaftRole::Follower,
            leader: None,
            voter_set,
            local_addr,
            match_index: BTreeMap::new(),
            elections_total: AtomicU64::new(0),
        })
    }

    /// Live openraft leadership check. Never consult cached harness fields:
    /// after a step-down an ex-leader MUST stop authorizing metadata writes.
    pub fn is_leader(&self) -> bool {
        self.raft.is_leader()
    }

    /// Live role from openraft's published metrics.
    pub fn live_role(&self) -> RaftRole {
        let metrics = self.raft.metrics();
        let m = metrics.borrow_watched();
        match m.state {
            ServerState::Leader => RaftRole::Leader,
            ServerState::Candidate => RaftRole::Candidate,
            _ => RaftRole::Follower,
        }
    }

    /// Live leader id from openraft's published metrics.
    pub fn live_leader(&self) -> Option<Uuid> {
        let metrics = self.raft.metrics();
        metrics.borrow_watched().current_leader
    }

    /// Live term from openraft's published metrics.
    pub fn live_term(&self) -> u64 {
        let metrics = self.raft.metrics();
        metrics.borrow_watched().current_term
    }

    /// Live last-applied index from openraft's published metrics.
    pub fn live_applied_index(&self) -> u64 {
        let metrics = self.raft.metrics();
        let m = metrics.borrow_watched();
        m.last_applied.map(|id| id.index()).unwrap_or(0)
    }

    pub fn read_index(&self) -> ReadIndex {
        ReadIndex {
            group: self.group,
            applied_index: self.store.commit_index,
            commit_index: self.store.commit_index,
            leader: self.live_leader(),
            is_leader: self.is_leader(),
        }
    }

    /// Bootstrap openraft membership `{self}` and mark this node Leader (single-voter path).
    pub async fn become_leader(&mut self) -> Result<()> {
        let started = Instant::now();
        bootstrap_single_voter(&self.raft, self.node_id, self.local_addr.clone()).await?;
        let m = self.raft.metrics().borrow_watched().clone();
        self.role = match m.state {
            ServerState::Leader => RaftRole::Leader,
            ServerState::Candidate => RaftRole::Candidate,
            _ => RaftRole::Follower,
        };
        self.leader = m.current_leader;
        self.store.current_term = m.current_term.max(1);
        self.elections_total.fetch_add(1, Ordering::Relaxed);
        let _ = started;
        for v in &self.voter_set.voters {
            self.match_index.insert(*v, self.store.commit_index);
        }
        Ok(())
    }

    /// Record an election outcome against the `08` series when metrics are available.
    pub fn record_election_metric(
        &self,
        metrics: Option<&Metrics>,
        node_name: &str,
        ok: bool,
        duration: Duration,
    ) {
        if let Some(m) = metrics {
            crate::election_metrics::record_election(
                m,
                node_name,
                &self.group.to_string(),
                ok,
                duration,
            );
        }
    }

    pub async fn append_as_leader(
        &mut self,
        body: RaftBody,
        hlc: HlcStamp,
        net: Option<&InProcessRaftNet>,
    ) -> Result<u64> {
        if !self.is_leader() {
            return Err(ControlPlaneError::NotLeader {
                group: self.group,
                leader: self.live_leader(),
            });
        }
        if !self.voter_set.is_voter(&self.node_id) {
            return Err(ControlPlaneError::NotMember);
        }

        // Production path (no harness net): openraft client_write, including
        // multi-voter sets. Quorum is the openraft membership, replicated
        // through PeerNetwork. The in-process net stays the harness path.
        if net.is_none() {
            let req = RaftAppRequest {
                group: self.group,
                body: body.clone(),
                hlc: hlc.clone(),
            };
            let resp = self
                .raft
                .client_write(req.clone())
                .await
                .map_err(|e| map_client_write_error(self.group, e))?;
            let index = resp.log_id.index();
            let term = self.store.current_term.max(1);
            let rec = app_request_to_record(self.group, term, index, req, hlc);
            self.store.append_records(&[rec]).await?;
            self.store.commit_index = index;
            self.store.persist_meta().await?;
            self.match_index.insert(self.node_id, index);
            return Ok(index);
        }

        let index = self.store.last_index() + 1;
        let term = self.store.current_term;
        let rec = RaftLogRecord {
            group: self.group,
            term,
            index,
            hlc,
            body,
        };
        self.store.append_records(&[rec.clone()]).await?;
        self.match_index.insert(self.node_id, index);

        // Replicate to other voters via in-process net when provided (harness path).
        if let Some(net) = net {
            for peer in self.voter_set.voters.iter().copied() {
                if peer == self.node_id {
                    continue;
                }
                net.send(
                    self.node_id,
                    peer,
                    RaftRpc::Append(RaftAppend {
                        group: self.group,
                        term,
                        leader_id: self.node_id,
                        prev_log_index: index.saturating_sub(1),
                        prev_log_term: if index > 1 { term } else { 0 },
                        entries: vec![rec.clone()],
                        leader_commit: self.store.commit_index,
                        success: false,
                        match_index: 0,
                    }),
                );
            }
        }

        // Harness net is present: record the local append as committed.
        // Production quorum lives in the client_write path above.
        self.store.commit_index = index;
        self.store.persist_meta().await?;
        Ok(index)
    }

    pub async fn handle_rpc(&mut self, from: Uuid, rpc: RaftRpc) -> Result<Option<RaftRpc>> {
        match rpc {
            RaftRpc::Vote(mut v) => {
                if !self.voter_set.is_voter(&self.node_id) {
                    return Err(ControlPlaneError::NotMember);
                }
                if v.term > self.store.current_term {
                    self.store.current_term = v.term;
                    self.store.voted_for = None;
                    self.role = RaftRole::Follower;
                }
                let grant = v.term >= self.store.current_term
                    && (self.store.voted_for.is_none()
                        || self.store.voted_for == Some(v.candidate_id))
                    && v.last_log_index >= self.store.last_index();
                if grant {
                    self.store.voted_for = Some(v.candidate_id);
                    self.store.persist_meta().await?;
                }
                v.vote_granted = grant;
                Ok(Some(RaftRpc::Vote(v)))
            }
            RaftRpc::Append(mut a) => {
                if a.term >= self.store.current_term {
                    self.store.current_term = a.term;
                    self.role = RaftRole::Follower;
                    self.leader = Some(a.leader_id);
                }
                if a.term < self.store.current_term {
                    a.success = false;
                    return Ok(Some(RaftRpc::Append(a)));
                }
                if !a.entries.is_empty() {
                    let first = a.entries[0].index;
                    self.store.truncate_from(first);
                    self.store.append_records(&a.entries).await?;
                }
                if a.leader_commit > self.store.commit_index {
                    self.store.commit_index = a.leader_commit.min(self.store.last_index());
                    self.store.persist_meta().await?;
                }
                a.success = true;
                a.match_index = self.store.last_index();
                let _ = from;
                Ok(Some(RaftRpc::Append(a)))
            }
            other => Ok(Some(other)),
        }
    }

    /// Start an election; with in-process net, collect votes from peer groups.
    pub async fn campaign(&mut self, peers: &BTreeMap<Uuid, Arc<Mutex<RaftGroup>>>) -> Result<()> {
        if !self.voter_set.is_voter(&self.node_id) {
            return Err(ControlPlaneError::NotMember);
        }
        self.role = RaftRole::Candidate;
        self.store.current_term = self.store.current_term.saturating_add(1);
        self.store.voted_for = Some(self.node_id);
        self.store.persist_meta().await?;
        let mut votes = 1usize;
        let req = RaftVote {
            group: self.group,
            term: self.store.current_term,
            candidate_id: self.node_id,
            last_log_index: self.store.last_index(),
            last_log_term: self.store.last_term(),
            vote_granted: false,
        };
        let peer_ids: Vec<Uuid> = self
            .voter_set
            .voters
            .iter()
            .copied()
            .filter(|id| *id != self.node_id)
            .collect();
        for peer in peer_ids {
            if let Some(g) = peers.get(&peer) {
                let mut other = g.lock().await;
                if let Ok(Some(RaftRpc::Vote(resp))) = other
                    .handle_rpc(self.node_id, RaftRpc::Vote(req.clone()))
                    .await
                {
                    if resp.vote_granted {
                        votes += 1;
                    }
                }
            }
        }
        if votes >= self.voter_set.majority() {
            // Harness path: mark leader locally without re-running openraft initialize.
            self.role = RaftRole::Leader;
            self.leader = Some(self.node_id);
            self.elections_total.fetch_add(1, Ordering::Relaxed);
            for v in &self.voter_set.voters {
                self.match_index.insert(*v, self.store.commit_index);
            }
            Ok(())
        } else {
            self.role = RaftRole::Follower;
            Err(ControlPlaneError::Minority { group: self.group })
        }
    }
}

fn append_forward_retryable(error: &ControlPlaneError) -> bool {
    let message = error.to_string();
    message.contains("has to forward request")
        || message.contains("ForwardToLeader")
        || message.contains("not_leader")
        || message.contains("LeaderChanged")
}

/// Control-plane handle: cluster + namespace groups; implements ClusterStore semantics.
pub struct ControlPlane {
    pub data_dir: PathBuf,
    pub node_id: Uuid,
    /// Shared with the openraft state machine so followers fold the same catalog.
    pub apply: SharedApplyEngine,
    pub cluster_group: Mutex<Option<RaftGroup>>,
    pub namespace_groups: Mutex<BTreeMap<Uuid, RaftGroup>>,
    pub elections_total: AtomicU64,
    /// When false, process must not vote (restore / join pending).
    pub is_member: SyncMutex<bool>,
    /// Shared-datatype metric aggregators keyed by namespace (namespace primary only).
    pub metrics_aggs: SyncMutex<BTreeMap<Uuid, MetricsAggregator>>,
    /// Optional process metrics for FR-016 election series.
    pub metrics: SyncMutex<Option<Arc<Metrics>>>,
    pub node_name: SyncMutex<String>,
    /// Raft peer registry for internodes mount (T061).
    pub raft_registry: Arc<PeerRaftRegistry>,
    /// Join secret presented on outbound Raft TCP dials.
    pub join_secret: Arc<Vec<u8>>,
    /// This node's internode `host:port`, stored on its openraft `BasicNode`.
    pub local_addr: String,
    /// Type catalog used for pre-append container definition validation (`030`).
    pub validation_types: SyncMutex<spacestorage_types::TypeCatalog>,
    /// Product version used for the `015` `type_too_new` pre-append gate.
    pub validation_version: SyncMutex<spacestorage_compat::ProductVersion>,
}

impl ControlPlane {
    fn empty_shell(
        data_dir: PathBuf,
        node_id: Uuid,
        node_name: String,
        apply: SharedApplyEngine,
        is_member: bool,
        raft_registry: Arc<PeerRaftRegistry>,
        join_secret: Arc<Vec<u8>>,
        local_addr: String,
    ) -> Self {
        Self {
            data_dir,
            node_id,
            apply,
            cluster_group: Mutex::new(None),
            namespace_groups: Mutex::new(BTreeMap::new()),
            elections_total: AtomicU64::new(0),
            is_member: SyncMutex::new(is_member),
            metrics_aggs: SyncMutex::new(BTreeMap::new()),
            metrics: SyncMutex::new(None),
            node_name: SyncMutex::new(node_name),
            raft_registry,
            join_secret,
            local_addr,
            validation_types: SyncMutex::new(spacestorage_types::TypeCatalog::complete_product()),
            validation_version: SyncMutex::new(
                spacestorage_compat::ProductVersion::COMPLETE_PRODUCT,
            ),
        }
    }

    pub async fn bootstrap(
        data_dir: impl Into<PathBuf>,
        node_id: Uuid,
        node_name: impl Into<String>,
        cluster_uuid: Uuid,
        cluster_name: impl Into<String>,
        join_secret: Arc<Vec<u8>>,
        local_addr: impl Into<String>,
    ) -> Result<Self> {
        let data_dir = data_dir.into();
        let node_name = node_name.into();
        let local_addr = local_addr.into();
        let registry = Arc::new(PeerRaftRegistry::new());
        let mut cluster =
            ClusterState::bootstrap(cluster_uuid, cluster_name, node_id, node_name.clone());
        if !local_addr.is_empty() {
            if let Some(m) = cluster.members.get_mut(&node_id) {
                m.labels
                    .insert("internodes_address".into(), local_addr.clone());
            }
        }
        let voter_set = cluster.voter_set.clone();
        let apply: SharedApplyEngine = Arc::new(SyncMutex::new(ApplyEngine::new(cluster)));
        let mut group = RaftGroup::open(
            &data_dir,
            GroupId::Cluster,
            node_id,
            voter_set,
            Arc::clone(&registry),
            Arc::clone(&join_secret),
            local_addr.clone(),
            Some(Arc::clone(&apply)),
        )
        .await?;
        let started = Instant::now();
        group.become_leader().await?;
        let cp = Self::empty_shell(
            data_dir,
            node_id,
            node_name.clone(),
            apply,
            true,
            registry,
            join_secret,
            local_addr,
        );
        cp.elections_total.store(1, Ordering::Relaxed);
        group.record_election_metric(None, &node_name, true, started.elapsed());
        *cp.cluster_group.lock().await = Some(group);
        Ok(cp)
    }

    /// Open existing raft directories without re-bootstrapping (restart / join catch-up).
    ///
    /// Bootstrap of the cluster group MUST only run on the `011` bootstrap path
    /// (`ControlPlane::bootstrap`), never on every membership start (T061).
    pub async fn open_existing(
        data_dir: impl Into<PathBuf>,
        node_id: Uuid,
        node_name: impl Into<String>,
        is_member: bool,
        join_secret: Arc<Vec<u8>>,
        local_addr: impl Into<String>,
    ) -> Result<Self> {
        let data_dir = data_dir.into();
        let node_name = node_name.into();
        let local_addr = local_addr.into();
        let registry = Arc::new(PeerRaftRegistry::new());
        let plan = RestorePlan::discover(&data_dir).await?;
        let stores = plan.open_stores(&data_dir).await?;
        let mut eng = ApplyEngine::new(ClusterState::bootstrap(
            Uuid::nil(),
            "reopen",
            node_id,
            &node_name,
        ));
        // Replay cluster + namespace log bodies into apply state when present.
        for store in &stores {
            for rec in &store.records {
                let _ = eng.apply_record(rec);
            }
        }
        let voter_set = eng.cluster.voter_set.clone();
        let apply: SharedApplyEngine = Arc::new(SyncMutex::new(eng));
        let group = RaftGroup::open(
            &data_dir,
            GroupId::Cluster,
            node_id,
            voter_set,
            Arc::clone(&registry),
            Arc::clone(&join_secret),
            local_addr.clone(),
            Some(Arc::clone(&apply)),
        )
        .await?;
        // Do NOT call become_leader / initialize — existing openraft dir / election owns role.
        let cp = Self::empty_shell(
            data_dir.clone(),
            node_id,
            node_name,
            apply,
            is_member,
            registry,
            join_secret,
            local_addr,
        );
        *cp.cluster_group.lock().await = Some(group);
        // Re-open namespace groups discovered on disk without bootstrap.
        for g in plan.groups {
            if let GroupId::Namespace(id) = g {
                let vs = {
                    let a = cp.apply.lock();
                    a.namespaces
                        .get(&id)
                        .and_then(|n| n.voter_set.clone())
                        .unwrap_or_else(|| {
                            let mut v = a.cluster.voter_set.clone();
                            v.group = GroupId::Namespace(id);
                            v
                        })
                };
                let ng = RaftGroup::open(
                    &data_dir,
                    GroupId::Namespace(id),
                    node_id,
                    vs,
                    Arc::clone(&cp.raft_registry),
                    Arc::clone(&cp.join_secret),
                    cp.local_addr.clone(),
                    Some(Arc::clone(&cp.apply)),
                )
                .await?;
                cp.namespace_groups.lock().await.insert(id, ng);
            }
        }
        Ok(cp)
    }

    pub fn set_metrics(&self, metrics: Arc<Metrics>) {
        *self.metrics.lock() = Some(metrics);
    }

    fn next_hlc(&self) -> HlcStamp {
        let mut a = self.apply.lock();
        let wall = spacestorage_clocks::stamp::wall_micros();
        let next = a.cluster.hlc.tick(wall, self.node_id);
        a.cluster.hlc = next.clone();
        next
    }

    pub fn cluster_snapshot(&self) -> ClusterState {
        let apply = self.apply.lock();
        let mut state = apply.cluster.clone();
        state.projection_generation = apply.cluster_generation;
        state
    }

    pub async fn controllers_view(&self) -> ControllersView {
        let g = self.cluster_group.lock().await;
        let (primary, term, commit) = if let Some(ref cg) = *g {
            let metrics = cg.raft.metrics();
            let m = metrics.borrow_watched();
            (
                m.current_leader,
                m.current_term.max(cg.store.current_term),
                m.last_applied
                    .map(|id| id.index())
                    .unwrap_or(0)
                    .max(cg.store.commit_index),
            )
        } else {
            (None, 0, 0)
        };
        drop(g);
        let apply = self.apply.lock();
        let secondaries: Vec<Uuid> = apply
            .cluster
            .voter_set
            .voters
            .iter()
            .copied()
            .filter(|id| Some(*id) != primary)
            .collect();
        ControllersView {
            cluster_primary: primary,
            cluster_secondaries: secondaries,
            term,
            commit_index: commit,
            namespaces: apply
                .cluster
                .namespaces
                .values()
                .map(|n| NamespaceControllerView {
                    namespace_id: n.id,
                    name: n.name.clone(),
                    primary,
                })
                .collect(),
        }
    }

    /// Publish one replica's applied part set and position (`025` W4
    /// `FR-CH-143/144/150`). Validation happens against the applied snapshot
    /// before the append, so a stale epoch, a foreign node claiming the replica,
    /// or a different identity for an existing part name never reaches the log.
    pub async fn publish_replica_parts(
        &self,
        group: &str,
        replica: &str,
        node_id: Uuid,
        epoch: u64,
        applied_position: u64,
        parts: Vec<spacestorage_query::distributed::ReplicatedPart>,
    ) -> Result<u64> {
        {
            let state = self.apply.lock().cluster.clone();
            let record = state.replication_groups.get(group).ok_or_else(|| {
                ControlPlaneError::Msg(format!("unknown replication group {group}"))
            })?;
            let member = record
                .members
                .iter()
                .find(|member| member.replica == replica)
                .ok_or_else(|| ControlPlaneError::ReplicaIdentityConflict {
                    group: group.to_string(),
                    replica: replica.to_string(),
                })?;
            if member.node_id != node_id {
                return Err(ControlPlaneError::ReplicaIdentityConflict {
                    group: group.to_string(),
                    replica: replica.to_string(),
                });
            }
            if member.epoch != epoch {
                return Err(ControlPlaneError::StaleEpoch {
                    have: epoch,
                    need: member.epoch,
                });
            }
            for part in &parts {
                if let Some(existing) = member
                    .parts
                    .iter()
                    .find(|existing| existing.part_name == part.part_name)
                {
                    if existing != part {
                        return Err(ControlPlaneError::ReplicaPartConflict {
                            group: group.to_string(),
                            replica: replica.to_string(),
                            part_name: part.part_name.clone(),
                        });
                    }
                }
            }
        }
        self.append_cluster(ClusterOp::PublishReplicaParts {
            group: group.to_string(),
            replica: replica.to_string(),
            node_id,
            epoch,
            applied_position,
            parts,
        })
        .await
    }

    fn validate_cluster_op(&self, op: &ClusterOp) -> Result<()> {
        let snapshot = self.cluster_snapshot();
        match op {
            ClusterOp::SetReplicaList {
                container_id,
                generation,
                replicas,
                ..
            } => {
                if let Some(existing) = snapshot.placements.get(container_id) {
                    if existing.generation == *generation && existing.replicas == *replicas {
                        return Ok(());
                    }
                    if *generation != existing.generation + 1 {
                        return Err(ControlPlaneError::Msg(
                            "placement_generation_changed".into(),
                        ));
                    }
                } else if *generation != 1 {
                    return Err(ControlPlaneError::Msg(
                        "placement_generation_changed".into(),
                    ));
                }
                Ok(())
            }
            ClusterOp::UpsertContainer { definition, .. } => {
                let expected =
                    spacestorage_types::container_id_for(&definition.namespace, &definition.name);
                if definition.container_id != expected {
                    return Err(ControlPlaneError::Msg("container_id_mismatch".into()));
                }
                if matches!(
                    definition.mode(),
                    spacestorage_types::StorageModeChoice::Memory
                ) {
                    if let Some(enc) = definition.encryption() {
                        if matches!(enc.scope, spacestorage_types::EncryptionScope::Drives) {
                            return Err(ControlPlaneError::Msg(
                                "EncryptionScopeInvalid{mode=memory, scope=drives}".into(),
                            ));
                        }
                    }
                }
                let types = self.validation_types.lock();
                let version = *self.validation_version.lock();
                let descriptor = types
                    .describe(&definition.type_name)
                    .map_err(|e| ControlPlaneError::Msg(e.to_string()))?;
                spacestorage_compat::refuse_type_too_new(
                    version,
                    &descriptor.name,
                    descriptor.introduced_in,
                )
                .map_err(|e| ControlPlaneError::Msg(e.to_string()))?;
                spacestorage_types::validate_definition(&types, &definition.definition)
                    .map_err(|e| ControlPlaneError::Msg(e.to_string()))?;
                Ok(())
            }
            ClusterOp::DropContainer { .. } => Ok(()),
            ClusterOp::AcquireKeyLease {
                container_id,
                key,
                holder,
                term,
                ..
            } => {
                let Some(existing) = snapshot.key_leases.get(&(*container_id, key.clone())) else {
                    return Ok(());
                };
                let ok = if existing.holder == *holder {
                    *term >= existing.term
                } else {
                    *term == existing.term + 1
                };
                if !ok {
                    return Err(ControlPlaneError::Msg("key_lease_conflict".into()));
                }
                Ok(())
            }
            ClusterOp::ReleaseKeyLease { .. } => Ok(()),
            ClusterOp::UpsertPrincipal { record } => {
                if record.cluster_admin && record.namespace_binding.is_some() {
                    return Err(ControlPlaneError::Msg(
                        "cluster_admin cannot carry namespace_binding".into(),
                    ));
                }
                if let Some(ns) = record.namespace_binding {
                    for (existing_id, existing) in &snapshot.principals {
                        if *existing_id == record.id {
                            continue;
                        }
                        if existing.enabled
                            && !existing.cluster_admin
                            && existing.namespace_binding == Some(ns)
                        {
                            return Err(ControlPlaneError::Msg(
                                "namespace_binding_conflict".into(),
                            ));
                        }
                    }
                }
                Ok(())
            }
            ClusterOp::DisablePrincipal { .. } | ClusterOp::RevokeSession { .. } => Ok(()),
            ClusterOp::DeletePrincipal { .. } => Ok(()),
            ClusterOp::UpsertAccessKey { record } => {
                if record.access_key_id.is_empty() {
                    return Err(ControlPlaneError::Msg("access_key_id_required".into()));
                }
                if record.secret.is_empty() {
                    return Err(ControlPlaneError::Msg("access_key_secret_required".into()));
                }
                if record.login.is_empty() {
                    return Err(ControlPlaneError::Msg("access_key_login_required".into()));
                }
                Ok(())
            }
            ClusterOp::RevokeAccessKey { .. } | ClusterOp::DeleteAccessKey { .. } => Ok(()),
            _ => Ok(()),
        }
    }

    /// Append a cluster op via the leader path, or `client_write` when this node is not leader
    /// (used for the first `CommitReplicaList` from any coordinator, Principle VI).
    /// Block until the cluster openraft state machine has applied at least `index`.
    ///
    /// `append_cluster_forward` may return as soon as the entry is committed while
    /// `cluster_snapshot()` still reflects a pre-apply view on followers.
    pub async fn wait_cluster_applied_at_least(&self, index: u64) -> Result<()> {
        const MAX_POLLS: u32 = 200;
        let step = Duration::from_millis(10);
        for _ in 0..MAX_POLLS {
            let applied = {
                let g = self.cluster_group.lock().await;
                let cg = g.as_ref().ok_or_else(|| {
                    ControlPlaneError::Msg("cluster group not started".into())
                })?;
                let metrics = cg.raft.metrics();
                let m = metrics.borrow_watched();
                m.last_applied.map(|id| id.index()).unwrap_or(0)
            };
            if applied >= index {
                return Ok(());
            }
            tokio::time::sleep(step).await;
        }
        Err(ControlPlaneError::Msg(format!(
            "cluster state machine did not apply index {index} locally"
        )))
    }

    pub async fn append_cluster_forward(&self, op: ClusterOp) -> Result<u64> {
        self.validate_cluster_op(&op)?;
        const MAX_ATTEMPTS: u32 = 80;
        let step = Duration::from_millis(25);
        for _ in 0..MAX_ATTEMPTS {
            match self.append_cluster(op.clone()).await {
                Ok(index) => return Ok(index),
                Err(ControlPlaneError::NotLeader { leader, .. }) => {
                    let req = self.cluster_app_request(&op)?;
                    match self.submit_cluster_app_write(leader, req).await {
                        Ok(index) => return Ok(index),
                        Err(ControlPlaneError::NotLeader { .. }) => {
                            tokio::time::sleep(step).await;
                        }
                        Err(error) if append_forward_retryable(&error) => {
                            tokio::time::sleep(step).await;
                        }
                        Err(other) => return Err(other),
                    }
                }
                Err(other) => return Err(other),
            }
        }
        Err(ControlPlaneError::Msg("append_cluster_forward_timeout".into()))
    }

    fn cluster_app_request(&self, op: &ClusterOp) -> Result<RaftAppRequest> {
        let hlc = self.next_hlc();
        let body = RaftBody::Cluster(
            serde_json::to_value(op).map_err(|e| ControlPlaneError::Msg(e.to_string()))?,
        );
        Ok(RaftAppRequest {
            group: GroupId::Cluster,
            body,
            hlc,
        })
    }

    async fn cluster_raft_leader(&self) -> Option<Uuid> {
        let g = self.cluster_group.lock().await;
        let cg = g.as_ref()?;
        let metrics = cg.raft.metrics();
        metrics.borrow_watched().current_leader
    }

    async fn leader_internode_addr(&self, leader_id: Uuid) -> Option<String> {
        let g = self.cluster_group.lock().await;
        let cg = g.as_ref()?;
        let m = cg.raft.metrics().borrow_watched().clone();
        for (node_id, node) in m.membership_config.membership().nodes() {
            if *node_id == leader_id {
                return spacestorage_internode::tcp_dial_addr(&node.addr);
            }
        }
        None
    }

    async fn submit_cluster_app_write(
        &self,
        hinted_leader: Option<Uuid>,
        req: RaftAppRequest,
    ) -> Result<u64> {
        let leader = match hinted_leader.or(self.cluster_raft_leader().await) {
            Some(id) => id,
            None => return Err(ControlPlaneError::NotLeader {
                group: GroupId::Cluster,
                leader: None,
            }),
        };
        if leader == self.node_id {
            let mut g = self.cluster_group.lock().await;
            let cg = g
                .as_mut()
                .ok_or_else(|| ControlPlaneError::Msg("cluster group not started".into()))?;
            let resp = cg
                .raft
                .client_write(req)
                .await
                .map_err(|e| map_client_write_error(GroupId::Cluster, e))?;
            return Ok(resp.log_id.index());
        }
        if self.raft_registry.get(leader).is_some() {
            return client_write_registered(&self.raft_registry, leader, req).await;
        }
        if let Some(addr) = self.leader_internode_addr(leader).await {
            return forward_cluster_client_write(
                &addr,
                self.join_secret.as_slice(),
                &req,
            )
            .await;
        }
        Err(ControlPlaneError::NotLeader {
            group: GroupId::Cluster,
            leader: Some(leader),
        })
    }

    pub async fn append_cluster(&self, op: ClusterOp) -> Result<u64> {
        if !*self.is_member.lock() {
            return Err(ControlPlaneError::NotMember);
        }
        self.validate_cluster_op(&op)?;
        {
            let g = self.cluster_group.lock().await;
            let cg = g
                .as_ref()
                .ok_or_else(|| ControlPlaneError::Msg("cluster group not started".into()))?;
            if !cg.is_leader() {
                return Err(ControlPlaneError::NotLeader {
                    group: GroupId::Cluster,
                    leader: cg.live_leader(),
                });
            }
        }
        let hlc = self.next_hlc();
        let body = RaftBody::Cluster(
            serde_json::to_value(&op).map_err(|e| ControlPlaneError::Msg(e.to_string()))?,
        );
        let index = {
            let mut g = self.cluster_group.lock().await;
            let cg = g
                .as_mut()
                .ok_or_else(|| ControlPlaneError::Msg("cluster group not started".into()))?;
            cg.append_as_leader(body, hlc.clone(), None).await?
        };
        let created_ns = match &op {
            ClusterOp::CreateNamespace { id, .. } => Some(*id),
            ClusterOp::Tenancy {
                tenancy_op: spacestorage_tenancy::TenancyOp::NamespaceCreate { .. },
                assigned_id,
            } => *assigned_id,
            _ => None,
        };
        let deleted_ns = match &op {
            ClusterOp::DeleteNamespace { id } => Some(*id),
            ClusterOp::Tenancy {
                tenancy_op: spacestorage_tenancy::TenancyOp::NamespaceDelete { id, .. },
                ..
            } => Some(*id),
            _ => None,
        };
        {
            let mut apply = self.apply.lock();
            apply.cluster.apply(op.clone(), hlc);
            apply.note_cluster_mutation();
            if let Some(id) = created_ns {
                let mut vs = apply.cluster.voter_set.clone();
                vs.group = GroupId::Namespace(id);
                // Other members (non-voters) are learners on the namespace group.
                for mid in apply.cluster.members.keys() {
                    if !vs.voters.contains(mid) {
                        vs.learners.insert(*mid);
                    }
                }
                apply
                    .namespaces
                    .insert(id, crate::namespace::NamespaceState::new(id, vs));
            }
            if let Some(id) = deleted_ns {
                apply.namespaces.remove(&id);
            }
            // AdmitMember adds a member only. Voters change through SetVoters.
        };
        // T062: start namespace Raft group with cluster voter set (+ learners).
        if let Some(id) = created_ns {
            self.start_namespace_group(id).await?;
        }
        if let Some(id) = deleted_ns {
            self.namespace_groups.lock().await.remove(&id);
            self.metrics_aggs.lock().remove(&id);
        }
        Ok(index)
    }

    /// Append a typed `007` operation to the cluster group. The applied maps are
    /// changed only after `append_cluster` has committed on a voter majority.
    pub async fn append_tenancy(&self, op: spacestorage_tenancy::TenancyOp) -> Result<u64> {
        let assigned_id = match &op {
            spacestorage_tenancy::TenancyOp::NamespaceCreate { name } => {
                spacestorage_tenancy::name::validate_namespace_name(name)
                    .map_err(|error| ControlPlaneError::Msg(error.to_string()))?;
                if self.tenancy_namespace_by_name(name).is_some() {
                    return Err(ControlPlaneError::Msg(format!(
                        "NamespaceExists{{name={name}}}"
                    )));
                }
                Some(Uuid::now_v7())
            }
            spacestorage_tenancy::TenancyOp::NamespaceRename { id, new_name } => {
                spacestorage_tenancy::name::validate_namespace_name(new_name)
                    .map_err(|error| ControlPlaneError::Msg(error.to_string()))?;
                if self.tenancy_namespace_by_name(new_name).is_some() {
                    return Err(ControlPlaneError::Msg(format!(
                        "NamespaceExists{{name={new_name}}}"
                    )));
                }
                if !self
                    .apply
                    .lock()
                    .cluster
                    .tenancy_namespaces
                    .contains_key(id)
                {
                    return Err(ControlPlaneError::Msg(format!(
                        "NamespaceNotFound{{name={id}}}"
                    )));
                }
                None
            }
            _ => None,
        };
        self.append_cluster(ClusterOp::Tenancy {
            tenancy_op: op,
            assigned_id,
        })
        .await
    }

    /// Cluster-applied tenancy read; does not contact a namespace group.
    pub fn tenancy_namespace_by_name(
        &self,
        name: &str,
    ) -> Option<spacestorage_tenancy::NamespaceRecord> {
        self.apply
            .lock()
            .cluster
            .tenancy_namespaces
            .values()
            .find(|record| record.name == name)
            .cloned()
    }

    pub fn tenancy_namespaces(&self) -> Vec<spacestorage_tenancy::NamespaceRecord> {
        self.apply
            .lock()
            .cluster
            .tenancy_namespaces
            .values()
            .cloned()
            .collect()
    }

    /// Start `GroupId::Namespace` in `namespace_groups` (T062).
    pub async fn start_namespace_group(&self, namespace_id: Uuid) -> Result<()> {
        let vs = {
            let apply = self.apply.lock();
            apply
                .namespaces
                .get(&namespace_id)
                .and_then(|n| n.voter_set.clone())
                .ok_or_else(|| {
                    ControlPlaneError::Msg(format!("namespace {namespace_id} state missing"))
                })?
        };
        let mut ng = RaftGroup::open(
            &self.data_dir,
            GroupId::Namespace(namespace_id),
            self.node_id,
            vs,
            Arc::clone(&self.raft_registry),
            Arc::clone(&self.join_secret),
            self.local_addr.clone(),
            Some(Arc::clone(&self.apply)),
        )
        .await?;
        // Single-voter first-binary: become leader locally when we are the sole voter.
        if ng.voter_set.voters.len() == 1 && ng.voter_set.is_voter(&self.node_id) {
            let started = Instant::now();
            ng.become_leader().await?;
            let name = self.node_name.lock().clone();
            let metrics = self.metrics.lock().clone();
            ng.record_election_metric(metrics.as_deref(), &name, true, started.elapsed());
            self.elections_total.fetch_add(1, Ordering::Relaxed);
        }
        self.namespace_groups.lock().await.insert(namespace_id, ng);
        // Metrics aggregator lives only on the namespace primary (FR-013 / T068).
        let hb = Duration::from_millis(500);
        self.metrics_aggs
            .lock()
            .insert(namespace_id, MetricsAggregator::new(namespace_id, hb));
        Ok(())
    }

    /// Commit schema / definition / shared-datatype metadata through the namespace majority.
    pub async fn append_namespace(
        &self,
        namespace_id: Uuid,
        body_value: serde_json::Value,
    ) -> Result<u64> {
        if !*self.is_member.lock() {
            return Err(ControlPlaneError::NotMember);
        }
        let hlc = self.next_hlc();
        let body = RaftBody::Namespace(body_value.clone());
        let index = {
            let mut groups = self.namespace_groups.lock().await;
            let ng = groups.get_mut(&namespace_id).ok_or_else(|| {
                ControlPlaneError::Msg(format!("namespace group {namespace_id} not started"))
            })?;
            if !ng.is_leader() {
                return Err(ControlPlaneError::NotLeader {
                    group: GroupId::Namespace(namespace_id),
                    leader: ng.live_leader(),
                });
            }
            ng.append_as_leader(body, hlc.clone(), None).await?
        };
        {
            let mut apply = self.apply.lock();
            let rec = RaftLogRecord {
                group: GroupId::Namespace(namespace_id),
                term: 1,
                index,
                hlc,
                body: RaftBody::Namespace(body_value),
            };
            apply.apply_record(&rec)?;
        }
        Ok(index)
    }

    /// Epoch fence for ordered appends (T063). Leaderless types → `LeaseForbidden`.
    pub fn fence_ordered_append(
        &self,
        namespace_id: Uuid,
        container_id: Uuid,
        presented_epoch: u64,
        type_name: &str,
    ) -> Result<u64> {
        let apply = self.apply.lock();
        let ns = apply
            .namespaces
            .get(&namespace_id)
            .ok_or_else(|| ControlPlaneError::Msg(format!("unknown namespace {namespace_id}")))?;
        fence_ordered_append(&ns.leases, container_id, presented_epoch, type_name)
    }

    pub fn put_lease(
        &self,
        namespace_id: Uuid,
        lease: crate::lease::LeadershipLease,
    ) -> Result<()> {
        let hlc = self.next_hlc();
        let mut apply = self.apply.lock();
        let ns = apply
            .namespaces
            .get_mut(&namespace_id)
            .ok_or_else(|| ControlPlaneError::Msg(format!("unknown namespace {namespace_id}")))?;
        ns.put_lease(lease, hlc);
        Ok(())
    }

    pub async fn publish_inventory(
        &self,
        drives: Vec<crate::cluster::DriveInventory>,
        memory: crate::cluster::MemoryInventory,
    ) -> Result<()> {
        self.append_cluster(ClusterOp::PublishDrives {
            node_id: self.node_id,
            drives,
        })
        .await?;
        self.append_cluster(ClusterOp::PublishMemory {
            node_id: self.node_id,
            memory,
        })
        .await?;
        Ok(())
    }

    /// Append a `004` [`spacestorage_placement::PlacementEvent`] via the cluster Raft group
    /// (`ReplicaHealth` updates the shared describe snapshot). Never carries schemas or
    /// container definitions (FR-003 / T099).
    pub async fn append_placement_event(
        &self,
        event: spacestorage_placement::PlacementEvent,
    ) -> Result<u64> {
        self.append_cluster(ClusterOp::PlacementEvent { event })
            .await
    }

    /// Membership roster for `apply_controlplane_roster` (T061).
    pub fn membership_roster(&self) -> Vec<spacestorage_membership::MemberRecord> {
        let apply = self.apply.lock();
        apply
            .cluster
            .members
            .values()
            .map(|m| spacestorage_membership::MemberRecord {
                node_id: m.node_id,
                node_name: m.node_name.clone(),
                status: match m.status {
                    MemberStatus::Draining => spacestorage_membership::MemberStatus::Draining,
                    MemberStatus::Joining | MemberStatus::Ready | MemberStatus::Dead => {
                        spacestorage_membership::MemberStatus::Ready
                    }
                },
                incarnation: 1,
                quorum_domain: m
                    .labels
                    .get("quorum_domain")
                    .cloned()
                    .unwrap_or_else(|| "default".into()),
                voter: apply.cluster.voter_set.is_voter(&m.node_id),
                labels: m.labels.clone(),
            })
            .collect()
    }

    pub async fn raft_status(&self, group: GroupId) -> Result<RaftStatusView> {
        match group {
            GroupId::Cluster => {
                let g = self.cluster_group.lock().await;
                let cg = g
                    .as_ref()
                    .ok_or_else(|| ControlPlaneError::Msg("cluster group not started".into()))?;
                let metrics = cg.raft.metrics();
                let m = metrics.borrow_watched().clone();
                let role = match m.state {
                    ServerState::Leader => "Leader",
                    ServerState::Candidate => "Candidate",
                    ServerState::Follower => "Follower",
                    ServerState::Learner => "Learner",
                    _ => "Follower",
                };
                let voter_set = self.apply.lock().cluster.voter_set.clone();
                Ok(RaftStatusView {
                    group,
                    term: m.current_term.max(cg.store.current_term),
                    commit_index: m
                        .last_applied
                        .map(|id| id.index())
                        .unwrap_or(0)
                        .max(cg.store.commit_index),
                    role: role.to_string(),
                    leader: m.current_leader,
                    voters: voter_set.voters.iter().copied().collect(),
                    learners: voter_set.learners.iter().copied().collect(),
                })
            }
            GroupId::Namespace(id) => {
                let g = self.namespace_groups.lock().await;
                let ng = g.get(&id).ok_or_else(|| {
                    ControlPlaneError::Msg(format!("namespace group {id} missing"))
                })?;
                let metrics = ng.raft.metrics();
                let m = metrics.borrow_watched().clone();
                let role = match m.state {
                    ServerState::Leader => "Leader",
                    ServerState::Candidate => "Candidate",
                    ServerState::Follower => "Follower",
                    ServerState::Learner => "Learner",
                    _ => "Follower",
                };
                Ok(RaftStatusView {
                    group,
                    term: m.current_term.max(ng.store.current_term),
                    commit_index: m
                        .last_applied
                        .map(|id| id.index())
                        .unwrap_or(0)
                        .max(ng.store.commit_index),
                    role: role.to_string(),
                    leader: m.current_leader,
                    voters: ng.voter_set.voters.iter().copied().collect(),
                    learners: ng.voter_set.learners.iter().copied().collect(),
                })
            }
        }
    }

    pub fn leases_view(&self, namespace_id: Uuid) -> Result<Vec<crate::lease::LeadershipLease>> {
        let apply = self.apply.lock();
        let ns = apply
            .namespaces
            .get(&namespace_id)
            .ok_or_else(|| ControlPlaneError::Msg(format!("unknown namespace {namespace_id}")))?;
        Ok(ns.leases.values().cloned().collect())
    }

    /// Namespace-primary scrape path for shared-datatype merge (T068).
    pub fn namespace_metrics_snapshot(
        &self,
        namespace_id: Uuid,
    ) -> Option<crate::metrics_agg::SharedMetricAggregate> {
        // Only when this node is namespace primary.
        let is_primary = self
            .namespace_groups
            .try_lock()
            .ok()
            .and_then(|g| g.get(&namespace_id).map(|n| n.is_leader()))
            .unwrap_or(false);
        if !is_primary {
            return None;
        }
        self.metrics_aggs
            .lock()
            .get(&namespace_id)
            .map(|a| a.snapshot())
    }

    pub fn push_shared_metric(&self, namespace_id: Uuid, name: impl Into<String>, value: f64) {
        if let Some(agg) = self.metrics_aggs.lock().get_mut(&namespace_id) {
            agg.push_local(name, value);
        }
    }

    /// Admit a member. Voters stay unchanged until an explicit [`MembershipOp::SetVoters`].
    pub async fn admit_member(&self, node_id: Uuid, node_name: impl Into<String>) -> Result<()> {
        self.admit_member_with_labels(node_id, node_name, BTreeMap::new())
            .await
    }

    /// Admit a member with labels (must include `internodes_address` for peer dial).
    pub async fn admit_member_with_labels(
        &self,
        node_id: Uuid,
        node_name: impl Into<String>,
        labels: BTreeMap<String, String>,
    ) -> Result<()> {
        let addr = labels.get("internodes_address").cloned();
        self.append_cluster(ClusterOp::AdmitMember {
            record: MemberRecord {
                node_id,
                node_name: node_name.into(),
                status: MemberStatus::Ready,
                labels,
            },
        })
        .await?;
        // Register as an openraft learner so the leader can replicate before SetVoters.
        if let Some(addr) = addr {
            if let Some(cg) = self.cluster_group.lock().await.as_ref() {
                if cg.is_leader() {
                    let node = openraft::BasicNode::new(addr);
                    match cg.raft.add_learner(node_id, node, true).await {
                        Ok(_) => {}
                        Err(e) => {
                            let msg = e.to_string();
                            if !msg.contains("already") && !msg.contains("Exists") {
                                return Err(ControlPlaneError::Msg(format!(
                                    "add_learner {node_id}: {e}"
                                )));
                            }
                        }
                    }
                }
            }
        }
        Ok(())
    }

    pub fn tenant_replica_excluded(&self, node: Uuid) -> bool {
        let a = self.apply.lock();
        crate::ops::tenant_replica_excluded(
            node,
            a.cluster.exclusive_data,
            &a.cluster.voter_set.voters,
        )
    }

    pub async fn set_exclusive_data(&self, on: bool) -> Result<()> {
        #[cfg(not(feature = "controlplane-ops"))]
        {
            if on {
                return Err(ControlPlaneError::Slice7Required {
                    op: "controller_exclusive_data".into(),
                });
            }
        }
        self.append_cluster(ClusterOp::SetExclusiveData { on })
            .await?;
        Ok(())
    }

    pub async fn voter_op(&self, op: MembershipOp) -> Result<()> {
        let (vs, members, member_addrs) = {
            let a = self.apply.lock();
            let addrs: BTreeMap<Uuid, String> = a
                .cluster
                .members
                .iter()
                .filter_map(|(id, m)| {
                    m.labels
                        .get("internodes_address")
                        .cloned()
                        .map(|addr| (*id, addr))
                })
                .collect();
            (
                a.cluster.voter_set.clone(),
                a.cluster.members.keys().copied().collect::<BTreeSet<_>>(),
                addrs,
            )
        };
        let next = crate::ops::propose_membership_op(&vs, op, &members)?;
        // Ensure every new voter is an openraft learner with a dialable address
        // before the joint membership change.
        {
            let g = self.cluster_group.lock().await;
            let cg = g
                .as_ref()
                .ok_or_else(|| ControlPlaneError::Msg("cluster group not started".into()))?;
            if !cg.is_leader() {
                return Err(ControlPlaneError::NotLeader {
                    group: GroupId::Cluster,
                    leader: cg.live_leader(),
                });
            }
            for id in &next.voters {
                if *id == cg.node_id {
                    continue;
                }
                let addr = member_addrs.get(id).cloned().ok_or_else(|| {
                    ControlPlaneError::Msg(format!(
                        "SetVoters: member {id} has no internodes_address label"
                    ))
                })?;
                let node = openraft::BasicNode::new(addr);
                match cg.raft.add_learner(*id, node, true).await {
                    Ok(_) => {}
                    Err(e) => {
                        let msg = e.to_string();
                        if !msg.contains("already") && !msg.contains("Exists") {
                            return Err(ControlPlaneError::Msg(format!("add_learner {id}: {e}")));
                        }
                    }
                }
            }
            let voter_ids: BTreeSet<Uuid> = next.voters.iter().copied().collect();
            cg.raft
                .change_membership(voter_ids, false)
                .await
                .map_err(|e| ControlPlaneError::Msg(format!("change_membership: {e}")))?;
        }
        self.append_cluster(ClusterOp::SetVoterSet {
            voter_set: next.clone(),
        })
        .await?;
        if let Some(cg) = self.cluster_group.lock().await.as_mut() {
            cg.voter_set = next;
        }
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct ControllersView {
    pub cluster_primary: Option<Uuid>,
    pub cluster_secondaries: Vec<Uuid>,
    pub term: u64,
    pub commit_index: u64,
    pub namespaces: Vec<NamespaceControllerView>,
}

#[derive(Debug, Clone)]
pub struct NamespaceControllerView {
    pub namespace_id: Uuid,
    pub name: String,
    pub primary: Option<Uuid>,
}

#[derive(Debug, Clone)]
pub struct RaftStatusView {
    pub group: GroupId,
    pub term: u64,
    pub commit_index: u64,
    pub role: String,
    pub leader: Option<Uuid>,
    pub voters: Vec<Uuid>,
    pub learners: Vec<Uuid>,
}

/// `004` ClusterStore seam: append metadata via Raft majority.
#[async_trait::async_trait]
pub trait ClusterStore: Send + Sync {
    async fn append_cluster_op(&self, op: ClusterOp) -> Result<u64>;
    fn snapshot(&self) -> ClusterState;
    fn is_leader(&self) -> bool;
}

#[async_trait::async_trait]
impl ClusterStore for ControlPlane {
    async fn append_cluster_op(&self, op: ClusterOp) -> Result<u64> {
        self.append_cluster(op).await
    }

    fn snapshot(&self) -> ClusterState {
        self.cluster_snapshot()
    }

    fn is_leader(&self) -> bool {
        self.cluster_group
            .try_lock()
            .ok()
            .and_then(|g| g.as_ref().map(|x| x.is_leader()))
            .unwrap_or(false)
    }
}

/// Alias used by plan / wiring.
pub type RaftClusterStore = ControlPlane;
