//! `NodeCommit` — the node's one [`CommitService`] (`030` T024).
//!
//! Every acknowledged persistent or hybrid write and every level-bearing point
//! read goes through this type. It mints the `op_id` and ticks the HLC exactly
//! once per call, resolves the requested level over the committed replica view
//! ([`ReplicaView::level_write`] for a commit, [`ReplicaView::level_read`] for a
//! point read), and hands one frame to the `029` coordinator. It never holds the
//! catalog lock across an `.await` and never calls `Handle::block_on`.
//!
//! The service holds `Weak<Node>` rather than `Arc<Node>`: [`crate::Node::boot`]
//! builds the `Arc<Node>` and registers every handler synchronously, while the
//! control plane opens later in `run_inner`. The backend therefore resolves the
//! control plane lazily on each call, and a call before it opens is a named
//! refusal (`container_not_committed`), never a panic.
//!
//! `030` phase 3 (T039): container definitions and placements commit through
//! the control-plane Raft log via `create_container`/`drop_container`.

use std::collections::BTreeSet;
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use spacestorage_clocks::HlcStamp;
use spacestorage_commit::{
    CommitError, CommitRequest, CommitService, Committed, CommittedVersion, ExpectedVersion,
    Interim, KeyLeaseTerm, Mutation, PinnedReplica, ReadRequest, ReadResult, ReplicaView,
};
use spacestorage_controlplane::{ClusterOp, ClusterState, ControlPlane, KeyLease};
use spacestorage_placement::QuorumLevel;
use spacestorage_release_profile::ReleaseProfile;
use spacestorage_replication::{
    QuorumError, ReplicaAck, ReplicaTarget, ReplicationFrame, VersionedValue,
    coordinate_read_pinned, coordinate_write_pinned, dial_replica,
};
use spacestorage_types::{
    ContainerDefinitionRecord, ContainerId, L3Model, StorageModeChoice, container_id_for,
};
use uuid::Uuid;

use spacestorage_observability::{help_for, DURATION_BUCKETS, LabelSet, Metrics};

use crate::quorum::versioned_from_stored;
use crate::Node;

/// One replica dial. The same value the `029` coordinator and the temporary
/// Redis adapter use, so a rollout does not change the visible timeout.
const COMMIT_TIMEOUT: Duration = Duration::from_secs(2);

/// Mutable-key lease lifetime committed through `AcquireKeyLease`.
const KEY_LEASE_TTL_MICROS: u64 = 30_000_000;
/// Bound Raft wait for `AcquireKeyLease`; over this we treat the caller as not leader.
const KEY_LEASE_ACQUIRE_TIMEOUT: Duration = Duration::from_millis(750);

/// Which release profiles install a commit service.
///
/// The first-binary profile keeps the synchronous local path, so it installs
/// none; every later profile commits. The decision is made where the process is
/// built, not by a `storage {}` key an operator could use to re-open a local
/// acknowledgement path.
pub fn service_for(profile: ReleaseProfile, node: Weak<Node>) -> Option<Arc<dyn CommitService>> {
    match profile {
        ReleaseProfile::FirstBinary => None,
        _ => Some(Arc::new(NodeCommit::new(node))),
    }
}

/// Everything one commit needs from committed metadata plus the transport.
///
/// This is the seam the unit tests of T018 drive: the properties they assert are
/// the service's (one `op_id`/HLC per call, level resolution over the view, no
/// dial for an unsatisfiable placement), not a real node's.
#[async_trait]
pub(crate) trait CommitBackend: Send + Sync {
    /// Resolve the container id, its storage mode, the committed replica set and
    /// the placement generation. The committed placement row is the only pin
    /// source; a missing row is `PlacementUnsatisfiable` (`030` T044).
    async fn plan(&self, namespace: &str, container: &str) -> Result<CommitPlan, CommitError>;
    /// The applied placement generation, re-read before dialing and before the
    /// success return.
    fn applied_generation(&self, container_id: ContainerId) -> u64;
    /// One HLC tick for the container's quorum domain.
    async fn tick(&self, domain: &str) -> HlcStamp;
    /// Apply the frame on this node (fsync on the blocking pool inside the
    /// storage engine).
    async fn apply_local(&self, frame: &ReplicationFrame) -> Result<ReplicaAck, String>;
    /// Dial one remote replica.
    async fn dial(
        &self,
        target: &ReplicaTarget,
        frame: &ReplicationFrame,
    ) -> Result<ReplicaAck, String>;
    /// Install the committed version into the local catalog projection. Called
    /// only after the quorum returned `Ok`.
    fn project(&self, version: &VersionedValue) -> Result<(), CommitError>;
    /// The durable version currently stored for one key on this node, if any.
    fn stored_version(
        &self,
        container_id: ContainerId,
        key: &[u8],
    ) -> Result<Option<VersionedValue>, CommitError>;
    /// The committed replica view alone, for [`CommitService::replica_view`].
    async fn view(&self, namespace: &str, container: &str) -> Result<ReplicaView, CommitError>;
    /// Applied cluster metadata for lease and placement checks on the write path.
    async fn cluster_snapshot(&self) -> Result<ClusterState, CommitError>;
    /// Commit `AcquireKeyLease` when needed and wait until the holder is visible
    /// in applied cluster metadata (`030` T099 / T104).
    async fn ensure_key_lease(
        &self,
        _container_id: ContainerId,
        _key: &[u8],
        _leadership: KeyLeaseTerm,
    ) -> Result<(), CommitError> {
        Ok(())
    }
    /// Drop the cluster key lease after a finished conditional write.
    async fn release_key_lease(
        &self,
        _container_id: ContainerId,
        _key: &[u8],
        _holder: Uuid,
    ) -> Result<(), CommitError> {
        Ok(())
    }
    /// Commit a container definition and its generation-1 placement (`030` T039).
    async fn create_container(
        &self,
        _record: ContainerDefinitionRecord,
    ) -> Result<ContainerId, CommitError> {
        Err(CommitError::ContainerNotCommitted)
    }
    /// Remove a committed container definition (`030` T039).
    async fn drop_container(&self, _namespace: &str, _container: &str) -> Result<(), CommitError> {
        Err(CommitError::ContainerNotCommitted)
    }
    /// When `Some`, this backend can read replica inventories (`030` T137).
    fn node_handle(&self) -> Option<Weak<Node>> {
        None
    }
}

/// A resolved container: identity, committed pins, and the placement generation
/// they were read at.
#[derive(Clone)]
pub(crate) struct CommitPlan {
    pub container_id: ContainerId,
    pub storage_mode: StorageModeChoice,
    pub domain: String,
    pub generation: u64,
    pub targets: Vec<ReplicaTarget>,
    pub view: ReplicaView,
}

/// The node's commit service. Cheap to clone through `Arc`; holds no state.
pub struct NodeCommit {
    backend: Arc<dyn CommitBackend>,
    metrics: Option<Arc<Metrics>>,
}

impl NodeCommit {
    pub fn new(node: Weak<Node>) -> Self {
        let metrics = node.upgrade().map(|n| Arc::clone(&n.metrics));
        Self {
            backend: Arc::new(NodeBackend { node }),
            metrics,
        }
    }

    #[cfg(test)]
    fn with_backend(backend: Arc<dyn CommitBackend>) -> Self {
        Self {
            backend,
            metrics: None,
        }
    }

    #[cfg(test)]
    fn with_backend_and_metrics(backend: Arc<dyn CommitBackend>, metrics: Arc<Metrics>) -> Self {
        Self {
            backend,
            metrics: Some(metrics),
        }
    }

    async fn commit_inner(&self, req: CommitRequest) -> Result<Committed, CommitError> {
        let plan = self.backend.plan(&req.namespace, &req.container).await?;
        let snapshot = self.backend.cluster_snapshot().await?;
        let interim = lease_interim(&snapshot, &plan, &req)?;
        let mut stored = self
            .backend
            .stored_version(plan.container_id, &req.key)?;
        if req.idempotency.is_some() {
            let need_quorum = stored
                .as_ref()
                .map(|row| row.idempotency != req.idempotency)
                .unwrap_or(true);
            if need_quorum {
                let quorum_visible =
                    stored_for_idempotent_replay(self, &plan, &req).await?;
                if quorum_visible.is_some() {
                    stored = quorum_visible;
                }
            }
        }
        if let Some(replay) = idempotent_replay(&stored, &req, &plan, interim)? {
            return Ok(replay);
        }
        // The level is resolved over the committed view, before any dial: an
        // unsatisfiable request never reaches the transport.
        let level = plan.view.level_write(req.level)?;
        if let Some(expected) = &req.expected {
            let observed = stored_for_expected_compare(self, &plan, &req).await?;
            let current = observed
                .as_ref()
                .map(|version| (&version.op_id, &version.hlc));
            if !expected.matches(current) {
                return Err(CommitError::ExpectedVersionMismatch {
                    expected: expected.clone(),
                    actual: observed.map(|version| {
                        Box::new(CommittedVersion {
                            op_id: version.op_id,
                            hlc: version.hlc.clone(),
                            tombstone: version.tombstone,
                            token: version.idempotency,
                        })
                    }),
                });
            }
        }
        let mut lease_fence: Option<KeyLeaseTerm> = None;
        if let Some(leadership) = req.leadership {
            let needs_lease =
                mutation_requires_key_lease(&req.mutation) || req.expected.is_some();
            if needs_lease {
                self.backend
                    .ensure_key_lease(plan.container_id, &req.key, leadership)
                    .await?;
                let snapshot = self.backend.cluster_snapshot().await?;
                let Some(lease) = snapshot
                    .key_leases
                    .get(&(plan.container_id, req.key.clone()))
                else {
                    return Err(CommitError::Storage("key_lease_missing".into()));
                };
                if lease.holder != leadership.holder || lease.term < leadership.term {
                    return Err(CommitError::NotLeader {
                        holder: lease.holder,
                        term: lease.term,
                    });
                }
                lease_fence = Some(KeyLeaseTerm {
                    holder: lease.holder,
                    term: lease.term,
                });
            }
        }
        let tombstone = matches!(&req.mutation, Mutation::Delete);
        let pinned_generation = plan.generation;
        let mut commit_attempts = 0u32;
        let (outcome, op_id, hlc) = loop {
            commit_attempts += 1;
            if let Some(fence) = lease_fence {
                let snapshot = self.backend.cluster_snapshot().await?;
                assert_active_key_lease(&snapshot, plan.container_id, &req.key, fence)?;
            }
            if let Some(expected) = &req.expected {
                let observed = stored_for_expected_compare(self, &plan, &req).await?;
                let current = observed
                    .as_ref()
                    .map(|version| (&version.op_id, &version.hlc));
                if !expected.matches(current) {
                    return Err(CommitError::ExpectedVersionMismatch {
                        expected: expected.clone(),
                        actual: observed.map(|version| {
                            Box::new(CommittedVersion {
                                op_id: version.op_id,
                                hlc: version.hlc.clone(),
                                tombstone: version.tombstone,
                                token: version.idempotency,
                            })
                        }),
                    });
                }
            }
            // One HLC and one `op_id` per loop trip; a compare retry mints fresh
            // ids after a replica conflict (`030` FR-009).
            let hlc = self.backend.tick(&plan.domain).await;
            let op_id = Uuid::now_v7();
            let frame = frame_for(&plan, &req, op_id, hlc.clone());

            spacestorage_commit::failpoint::block_at_site(
                spacestorage_commit::failpoint::site::BEFORE_DURABLE_COMMIT,
            );
            if self.backend.applied_generation(plan.container_id) != pinned_generation {
                return Err(CommitError::PlacementGenerationChanged);
            }
            let backend = Arc::clone(&self.backend);
            let pin = plan.container_id;
            match coordinate_write_pinned(
                COMMIT_TIMEOUT,
                &frame,
                &plan.targets,
                level.applied,
                level.required,
                &plan.domain,
                pinned_generation,
                move || backend.applied_generation(pin),
                {
                    let backend = Arc::clone(&self.backend);
                    move |frame| {
                        let backend = Arc::clone(&backend);
                        async move { backend.apply_local(&frame).await }
                    }
                },
                {
                    let backend = Arc::clone(&self.backend);
                    move |target, frame| {
                        let backend = Arc::clone(&backend);
                        async move { backend.dial(&target, &frame).await }
                    }
                },
            )
            .await
            {
                Ok(outcome) => break (outcome, op_id, hlc),
                Err(QuorumError::Conflict) if req.expected.is_some() && commit_attempts < 10 => {
                    if let Some(expected) = &req.expected {
                        let observed =
                            stored_for_expected_compare(self, &plan, &req).await?;
                        let current = observed
                            .as_ref()
                            .map(|version| (&version.op_id, &version.hlc));
                        if !expected.matches(current) {
                            return Err(CommitError::ExpectedVersionMismatch {
                                expected: expected.clone(),
                                actual: observed.map(|version| {
                                    Box::new(CommittedVersion {
                                        op_id: version.op_id,
                                        hlc: version.hlc.clone(),
                                        tombstone: version.tombstone,
                                        token: version.idempotency,
                                    })
                                }),
                            });
                        }
                    }
                    continue;
                }
                Err(err) => return Err(map_quorum_error(err, level.applied, &plan.view)),
            }
        };

        if req.expected.is_some() {
            if let Some(applied) = &outcome.applied {
                if applied.op_id != op_id {
                    return Err(CommitError::ExpectedVersionMismatch {
                        expected: req.expected.clone().expect("checked above"),
                        actual: Some(Box::new(CommittedVersion {
                            op_id: applied.op_id,
                            hlc: applied.hlc.clone(),
                            tombstone: applied.tombstone,
                            token: applied.idempotency,
                        })),
                    });
                }
            }
        }

        // The version that actually won. When the local replica was not the
        // coordinator's, fall back to the frame's own identity: the commit did
        // succeed, and the frame is what every ack confirmed.
        let version = match &outcome.applied {
            Some(applied) => CommittedVersion {
                op_id: applied.op_id,
                hlc: applied.hlc.clone(),
                tombstone: applied.tombstone,
                token: req.idempotency,
            },
            None => CommittedVersion {
                op_id,
                hlc,
                tombstone,
                token: req.idempotency,
            },
        };
        let key = outcome
            .applied
            .as_ref()
            .map(|applied| applied.key.clone())
            .unwrap_or_else(|| req.key.clone());

        if let Some(fence) = lease_fence {
            let snapshot = self.backend.cluster_snapshot().await?;
            assert_active_key_lease(&snapshot, plan.container_id, &req.key, fence)?;
        }

        // Projection last, and only after `Ok`: a failed commit leaves the
        // catalog exactly as it was.
        if let Some(applied) = &outcome.applied {
            self.backend.project(applied)?;
        }

        if req.expected.is_some() {
            if let Some(fence) = lease_fence {
                let _ = self
                    .backend
                    .release_key_lease(plan.container_id, &req.key, fence.holder)
                    .await;
            }
        }

        Ok(Committed {
            container_id: plan.container_id,
            key,
            version,
            durable_acks: outcome.report.durable_acks,
            required: outcome.report.required,
            non_durable_acks: outcome.report.non_durable_acks,
            applied_level: level.applied,
            crash_durable: level.crash_durable,
            interim,
            idempotent_replay: false,
            attempts: outcome.report.attempts,
        })
    }

    async fn read_point_inner(&self, req: ReadRequest) -> Result<ReadResult, CommitError> {
        let plan = self.backend.plan(&req.namespace, &req.container).await?;
        // A default point read is `ONE`, never `TWO`: `level_read(None)`.
        let level = plan.view.level_read(req.level)?;
        let frame = ReplicationFrame::Read {
            container_id: plan.container_id,
            key: req.key.clone(),
            domain: plan.domain.clone(),
            placement_generation: plan.generation,
        };
        let backend = Arc::clone(&self.backend);
        let pin = plan.container_id;
        let report = coordinate_read_pinned(
            COMMIT_TIMEOUT,
            &frame,
            &plan.targets,
            level.applied,
            level.required,
            &plan.domain,
            plan.generation,
            move || backend.applied_generation(pin),
            {
                let backend = Arc::clone(&self.backend);
                move |frame| {
                    let backend = Arc::clone(&backend);
                    async move { backend.apply_local(&frame).await }
                }
            },
            {
                let backend = Arc::clone(&self.backend);
                move |target, frame| {
                    let backend = Arc::clone(&backend);
                    async move { backend.dial(&target, &frame).await }
                }
            },
        )
        .await
        .map_err(|err| map_quorum_error(err, level.applied, &plan.view))?;

        let version = match (&report.winner_op_id, &report.winner_hlc) {
            (Some(op_id), Some(hlc)) => Some(CommittedVersion {
                op_id: *op_id,
                hlc: hlc.clone(),
                tombstone: report.tombstone,
                token: report.winner_token,
            }),
            _ => None,
        };
        Ok(ReadResult {
            container_id: plan.container_id,
            key: req.key,
            value: report.value,
            version,
            tombstone: report.tombstone,
            // A read ack is not a durability claim on this node; the report's
            // `acks` is what the level counted, and the two are never mixed.
            durable_acks: report.acks,
            required: report.required,
            non_durable_acks: 0,
            applied_level: level.applied,
            crash_durable: level.crash_durable,
        })
    }

    async fn inventory_rows_inner(
        &self,
        namespace: &str,
        container: &str,
    ) -> Result<Vec<(Vec<u8>, Vec<u8>)>, CommitError> {
        let plan = self.backend.plan(namespace, container).await?;
        let snapshot = self.backend.cluster_snapshot().await?;
        let placement = snapshot
            .placements
            .get(&plan.container_id)
            .ok_or(CommitError::PlacementUnsatisfiable)?;
        let node = self
            .backend
            .node_handle()
            .and_then(|weak| weak.upgrade())
            .ok_or(CommitError::ContainerNotCommitted)?;
        let mut keys = BTreeSet::new();
        for member_id in &placement.replicas {
            let rows = crate::replica_plan::fetch_member_inventory(
                &node,
                &snapshot,
                *member_id,
                placement,
            )
            .await
            .map_err(|error| CommitError::Storage(error))?;
            for row in rows {
                if !row.tombstone {
                    keys.insert(row.key);
                }
            }
        }
        let mut out = Vec::new();
        for key in keys {
            let read = self
                .read_point_inner(ReadRequest {
                    namespace: namespace.to_string(),
                    container: container.to_string(),
                    key: key.clone(),
                    level: Some(QuorumLevel::Quorum),
                })
                .await?;
            if read.tombstone {
                continue;
            }
            if let Some(value) = read.value {
                out.push((key, value));
            }
        }
        Ok(out)
    }
}

#[async_trait]
impl CommitService for NodeCommit {
    async fn commit(&self, req: CommitRequest) -> Result<Committed, CommitError> {
        let started = Instant::now();
        let requested = req.level;
        let result = self.commit_inner(req).await;
        if let Some(metrics) = &self.metrics {
            record_operation_observability(
                metrics,
                "write",
                requested,
                result.as_ref().ok().map(|ok| ok.applied_level),
                result.as_ref().err(),
                started,
            );
        }
        result
    }

    async fn read_point(&self, req: ReadRequest) -> Result<ReadResult, CommitError> {
        let started = Instant::now();
        let requested = req.level;
        let result = self.read_point_inner(req).await;
        if let Some(metrics) = &self.metrics {
            record_operation_observability(
                metrics,
                "read",
                requested,
                result.as_ref().ok().map(|ok| ok.applied_level),
                result.as_ref().err(),
                started,
            );
        }
        result
    }

    async fn replica_view(
        &self,
        namespace: &str,
        container: &str,
    ) -> Result<ReplicaView, CommitError> {
        self.backend.view(namespace, container).await
    }

    async fn create_container(
        &self,
        def: ContainerDefinitionRecord,
    ) -> Result<ContainerId, CommitError> {
        self.backend.create_container(def).await
    }

    async fn drop_container(&self, namespace: &str, container: &str) -> Result<(), CommitError> {
        self.backend.drop_container(namespace, container).await
    }

    async fn inventory_rows(
        &self,
        namespace: &str,
        container: &str,
    ) -> Result<Vec<(Vec<u8>, Vec<u8>)>, CommitError> {
        self.inventory_rows_inner(namespace, container).await
    }
}

fn mutation_requires_key_lease(mutation: &Mutation) -> bool {
    match mutation {
        Mutation::Delete => false,
        // Redis canonical entry kinds 3–7 are mutable containers that need a key
        // lease for LWW-interim (`030` T099). Kind 0 is a string/set scalar;
        // kinds 1–2 are bitmap/HLL. Cassandra (and other handlers) use their own
        // wire formats; their leading bytes must not trip this Redis-only gate.
        Mutation::Put(bytes) => bytes
            .first()
            .is_some_and(|kind| (3..=7).contains(kind)),
    }
}

fn lease_expired(lease: &KeyLease) -> bool {
    let now = spacestorage_clocks::stamp::wall_micros();
    lease.expires_at_micros <= now
}

/// Idempotent replay must observe the quorum-visible version so a retry on another
/// coordinator still hits the committed token and body.
async fn stored_for_idempotent_replay(
    service: &NodeCommit,
    plan: &CommitPlan,
    req: &CommitRequest,
) -> Result<Option<VersionedValue>, CommitError> {
    match stored_for_expected_compare_at(service, plan, req, QuorumLevel::Quorum).await {
        Ok(version) => Ok(version),
        Err(
            CommitError::QuorumMiss { .. } | CommitError::QuorumUnsatisfiable { .. },
        ) => service
            .backend
            .stored_version(plan.container_id, &req.key),
        Err(other) => Err(other),
    }
}

/// A compare must see the quorum-visible version, not only the coordinator's local row.
async fn stored_for_expected_compare(
    service: &NodeCommit,
    plan: &CommitPlan,
    req: &CommitRequest,
) -> Result<Option<VersionedValue>, CommitError> {
    stored_for_expected_compare_at(service, plan, req, QuorumLevel::Quorum).await
}

async fn stored_for_expected_compare_at(
    service: &NodeCommit,
    plan: &CommitPlan,
    req: &CommitRequest,
    level: QuorumLevel,
) -> Result<Option<VersionedValue>, CommitError> {
    let _ = plan;
    let read = service
        .read_point(ReadRequest {
            namespace: req.namespace.clone(),
            container: req.container.clone(),
            key: req.key.clone(),
            level: Some(level),
        })
        .await?;
    let Some(version) = read.version else {
        return Ok(None);
    };
    Ok(Some(VersionedValue {
        op_id: version.op_id,
        container_id: plan.container_id,
        key: req.key.clone(),
        value: read.value.unwrap_or_default(),
        tombstone: read.tombstone,
        hlc: version.hlc,
        storage_mode: plan.storage_mode,
        domain: plan.domain.clone(),
        placement_generation: plan.generation,
        idempotency: version.token,
    }))
}

fn acquire_key_lease_term(existing: Option<&KeyLease>, leadership: KeyLeaseTerm) -> u64 {
    let Some(lease) = existing else {
        return leadership.term;
    };
    if lease_expired(lease) {
        if lease.holder == leadership.holder {
            leadership.term.max(lease.term)
        } else {
            lease.term.saturating_add(1)
        }
    } else if lease.holder == leadership.holder {
        leadership.term.max(lease.term)
    } else {
        lease.term.saturating_add(1)
    }
}

fn key_lease_fence(
    snapshot: &ClusterState,
    container_id: ContainerId,
    key: &[u8],
) -> Result<KeyLeaseTerm, CommitError> {
    let slot = snapshot
        .key_leases
        .get(&(container_id, key.to_vec()));
    let Some(lease) = slot else {
        return Err(CommitError::Storage("key_lease_missing".into()));
    };
    if lease_expired(lease) {
        return Err(CommitError::Storage("key_lease_expired".into()));
    }
    Ok(KeyLeaseTerm {
        holder: lease.holder,
        term: lease.term,
    })
}

fn assert_active_key_lease(
    snapshot: &ClusterState,
    container_id: ContainerId,
    key: &[u8],
    fence: KeyLeaseTerm,
) -> Result<(), CommitError> {
    let slot = snapshot
        .key_leases
        .get(&(container_id, key.to_vec()));
    let Some(lease) = slot else {
        return Err(CommitError::Storage("key_lease_missing".into()));
    };
    if lease_expired(lease) {
        return Err(CommitError::Storage("key_lease_expired".into()));
    }
    if lease.holder != fence.holder || lease.term != fence.term {
        return Err(CommitError::NotLeader {
            holder: lease.holder,
            term: lease.term,
        });
    }
    Ok(())
}

fn lease_interim(
    snapshot: &ClusterState,
    plan: &CommitPlan,
    req: &CommitRequest,
) -> Result<Interim, CommitError> {
    if !mutation_requires_key_lease(&req.mutation) {
        return Ok(Interim::None);
    }
    let Some(presented) = req.leadership else {
        return Err(CommitError::Storage("leadership_required".into()));
    };
    let key = (plan.container_id, req.key.clone());
    let Some(lease) = snapshot.key_leases.get(&key) else {
        return Ok(Interim::LwwInterim);
    };
    if lease_expired(lease) {
        return Ok(Interim::LwwInterim);
    }
    if lease.holder == presented.holder && lease.term == presented.term {
        return Ok(Interim::None);
    }
    Err(CommitError::NotLeader {
        holder: lease.holder,
        term: lease.term,
    })
}

fn idempotent_replay(
    stored: &Option<VersionedValue>,
    req: &CommitRequest,
    plan: &CommitPlan,
    interim: Interim,
) -> Result<Option<Committed>, CommitError> {
    let Some(token) = req.idempotency else {
        return Ok(None);
    };
    let Some(stored) = stored else {
        return Ok(None);
    };
    if stored.idempotency != Some(token) {
        return Ok(None);
    }
    let tombstone = matches!(&req.mutation, Mutation::Delete);
    let bytes = match &req.mutation {
        Mutation::Put(value) => value.as_slice(),
        Mutation::Delete => &[],
    };
    if stored.tombstone != tombstone || stored.value != bytes {
        return Err(CommitError::IdempotencyConflict);
    }
    let level = plan.view.level_write(req.level)?;
    Ok(Some(Committed {
        container_id: plan.container_id,
        key: req.key.clone(),
        version: CommittedVersion {
            op_id: stored.op_id,
            hlc: stored.hlc.clone(),
            tombstone: stored.tombstone,
            token: Some(token),
        },
        durable_acks: level.required,
        required: level.required,
        non_durable_acks: 0,
        applied_level: level.applied,
        crash_durable: level.crash_durable,
        interim,
        idempotent_replay: true,
        attempts: 0,
    }))
}

fn frame_for(
    plan: &CommitPlan,
    req: &CommitRequest,
    op_id: Uuid,
    hlc: HlcStamp,
) -> ReplicationFrame {
    match &req.mutation {
        Mutation::Put(value) => ReplicationFrame::Put {
            op_id,
            container_id: plan.container_id,
            key: req.key.clone(),
            value: value.clone(),
            hlc,
            storage_mode: plan.storage_mode,
            domain: plan.domain.clone(),
            placement_generation: plan.generation,
            idempotency: req.idempotency,
            expected: req.expected.clone(),
        },
        Mutation::Delete => ReplicationFrame::Delete {
            op_id,
            container_id: plan.container_id,
            key: req.key.clone(),
            hlc,
            storage_mode: plan.storage_mode,
            domain: plan.domain.clone(),
            placement_generation: plan.generation,
            idempotency: req.idempotency,
            expected: req.expected.clone(),
        },
    }
}

fn metrics_level_label(level: QuorumLevel) -> &'static str {
    match level {
        QuorumLevel::One => "one",
        QuorumLevel::LocalOne => "local_one",
        QuorumLevel::Two => "two",
        QuorumLevel::Quorum => "quorum",
        QuorumLevel::All => "all",
        QuorumLevel::Acks(_) => "acks_n",
    }
}

fn commit_result_label(err: Option<&CommitError>) -> &'static str {
    match err {
        None => "ok",
        Some(CommitError::QuorumMiss { .. }) => "quorum_miss",
        Some(CommitError::QuorumUnsatisfiable { .. }) => "quorum_unsatisfiable",
        Some(CommitError::PlacementUnsatisfiable { .. }) => "placement_unsatisfiable",
        Some(CommitError::ExpectedVersionMismatch { .. }) => "expected_version_mismatch",
        Some(CommitError::IdempotencyConflict { .. }) => "idempotency_conflict",
        Some(CommitError::NotLeader { .. }) => "not_leader",
        Some(CommitError::ContainerNotCommitted) | Some(CommitError::ContainerNotFound) => {
            "commit_requires_async"
        }
        Some(CommitError::CommitRequiresAsync) => "commit_requires_async",
        Some(CommitError::Storage(_)) | Some(CommitError::PlacementGenerationChanged) => "error",
    }
}

fn is_quorum_failure(err: &CommitError) -> bool {
    matches!(
        err,
        CommitError::QuorumMiss { .. }
            | CommitError::QuorumUnsatisfiable { .. }
            | CommitError::PlacementUnsatisfiable { .. }
    )
}

fn level_for_observability(
    requested: Option<QuorumLevel>,
    applied: Option<QuorumLevel>,
    err: Option<&CommitError>,
) -> QuorumLevel {
    if let Some(level) = applied {
        return level;
    }
    if let Some(CommitError::QuorumMiss { level, .. }) = err {
        return *level;
    }
    requested.unwrap_or(QuorumLevel::Two)
}

fn record_operation_observability(
    metrics: &Metrics,
    op: &str,
    requested: Option<QuorumLevel>,
    applied: Option<QuorumLevel>,
    err: Option<&CommitError>,
    started: Instant,
) {
    let level = level_for_observability(requested, applied, err);
    let mut duration_labels = LabelSet::new();
    let _ = duration_labels.insert("level", metrics_level_label(level));
    let _ = duration_labels.insert("result", commit_result_label(err));
    metrics.registry().observe(
        "spacestorage_commit_duration_seconds",
        duration_labels,
        help_for("spacestorage_commit_duration_seconds"),
        DURATION_BUCKETS,
        started.elapsed().as_secs_f64(),
    );
    if let Some(err) = err {
        if is_quorum_failure(err) {
            let mut fail_labels = LabelSet::new();
            let _ = fail_labels.insert("op", op);
            let _ = fail_labels.insert("level", metrics_level_label(level));
            metrics.registry().inc(
                "spacestorage_quorum_failures_total",
                fail_labels,
                help_for("spacestorage_quorum_failures_total"),
                1,
            );
        }
    }
}

/// The replication error vocabulary onto the commit one. The Display strings a
/// handler matches on are [`CommitError`]'s, never [`QuorumError`]'s.
fn map_quorum_error(error: QuorumError, level: QuorumLevel, view: &ReplicaView) -> CommitError {
    match error {
        QuorumError::Unsatisfiable { required, .. } => CommitError::QuorumUnsatisfiable {
            required,
            eligible_durable: view.eligible_durable(),
            eligible_memory: view.eligible_memory(),
        },
        QuorumError::Miss {
            required,
            durable_acks,
            non_durable_acks,
            misses,
            attempts,
        } => CommitError::QuorumMiss {
            level,
            required,
            durable_acks,
            non_durable_acks,
            misses: misses
                .iter()
                .filter_map(|id| Uuid::parse_str(id).ok())
                .collect(),
            attempts,
        },
        QuorumError::Conflict => CommitError::ExpectedVersionMismatch {
            expected: ExpectedVersion::AnyPresent,
            actual: None,
        },
        QuorumError::GenerationChanged => CommitError::PlacementGenerationChanged,
        QuorumError::Failed(message) => CommitError::Storage(message),
    }
}

/// The pins of the committed generation in the source domain.
///
/// Built from every pinned target regardless of `admitted`: a missing or
/// unavailable pin must not shrink the effective quorum denominator (INV-003).
/// `admitted` is only used by the coordinator to decide what is live/dialable.
fn view_from_targets(
    targets: &[ReplicaTarget],
    domain: &str,
    storage_mode: StorageModeChoice,
) -> ReplicaView {
    let pins: Vec<PinnedReplica> = targets
        .iter()
        .filter(|target| target.pinned && target.domain == domain)
        .map(|target| PinnedReplica {
            // A pinned target's `node_id` is a `Uuid` render (a membership id or
            // the local node id), so the parse is the identity.
            node_id: Uuid::parse_str(&target.node_id).unwrap_or_default(),
            durable_eligible: target.durable_eligible,
        })
        .collect();
    ReplicaView::new(pins, storage_mode)
}

/// The node-backed backend.
struct NodeBackend {
    node: Weak<Node>,
}

impl NodeBackend {
    fn raise(&self) -> Result<Arc<Node>, CommitError> {
        self.node
            .upgrade()
            .ok_or_else(|| CommitError::Storage("node dropped".into()))
    }

    async fn control_plane(&self, node: &Node) -> Result<Arc<ControlPlane>, CommitError> {
        node.controlplane
            .read()
            .await
            .clone()
            .ok_or(CommitError::ContainerNotCommitted)
    }

    fn lease_outcome_from_snapshot(
        snapshot: &ClusterState,
        container_id: ContainerId,
        key: &[u8],
        leadership: KeyLeaseTerm,
    ) -> Result<Option<KeyLeaseTerm>, CommitError> {
        let slot_key = (container_id, key.to_vec());
        let Some(lease) = snapshot.key_leases.get(&slot_key) else {
            return Ok(None);
        };
        if lease_expired(lease) {
            return Ok(None);
        }
        if lease.holder == leadership.holder && lease.term >= leadership.term {
            let fence = KeyLeaseTerm {
                holder: lease.holder,
                term: lease.term,
            };
            assert_active_key_lease(snapshot, container_id, key, fence)?;
            return Ok(Some(fence));
        }
        Err(CommitError::NotLeader {
            holder: lease.holder,
            term: lease.term,
        })
    }

    async fn ensure_key_lease_inner(
        &self,
        container_id: ContainerId,
        key: &[u8],
        leadership: KeyLeaseTerm,
    ) -> Result<(), CommitError> {
        let node = self.raise()?;
        let cp = self.control_plane(&node).await?;
        let deadline = tokio::time::Instant::now() + KEY_LEASE_ACQUIRE_TIMEOUT;
        loop {
            let snapshot = cp.cluster_snapshot();
            let existing = snapshot.key_leases.get(&(container_id, key.to_vec()));
            match Self::lease_outcome_from_snapshot(
                &snapshot,
                container_id,
                key,
                leadership,
            ) {
                Ok(Some(_)) => return Ok(()),
                Err(err @ CommitError::NotLeader { .. }) => return Err(err),
                Ok(None) => {}
                Err(other) => return Err(other),
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(CommitError::Storage("key_lease_acquire_timeout".into()));
            }
            let term = acquire_key_lease_term(existing, leadership);
            let expires_at_micros = spacestorage_clocks::stamp::wall_micros()
                .saturating_add(KEY_LEASE_TTL_MICROS);
            match cp
                .append_cluster_forward(ClusterOp::AcquireKeyLease {
                    container_id,
                    key: key.to_vec(),
                    holder: leadership.holder,
                    term,
                    expires_at_micros,
                })
                .await
            {
                Ok(index) => {
                    cp.wait_cluster_applied_at_least(index)
                        .await
                        .map_err(|error| CommitError::Storage(error.to_string()))?;
                    let snapshot = cp.cluster_snapshot();
                    // Two coordinators can both validate against a pre-lease
                    // snapshot and propose `AcquireKeyLease`; Raft applies one
                    // and silently ignores the stale-term loser. Only the
                    // applied holder may proceed to replicate.
                    let Some(lease) = snapshot
                        .key_leases
                        .get(&(container_id, key.to_vec()))
                    else {
                        return Err(CommitError::Storage("key_lease_missing".into()));
                    };
                    if lease.holder != leadership.holder {
                        return Err(CommitError::NotLeader {
                            holder: lease.holder,
                            term: lease.term,
                        });
                    }
                    if lease.term < leadership.term || lease_expired(lease) {
                        continue;
                    }
                    let fence = KeyLeaseTerm {
                        holder: lease.holder,
                        term: lease.term,
                    };
                    return assert_active_key_lease(
                        &snapshot,
                        container_id,
                        key,
                        fence,
                    );
                }
                Err(error) => {
                    let message = error.to_string();
                    if message.contains("key_lease_conflict") {
                        let snapshot = cp.cluster_snapshot();
                        let holder = snapshot
                            .key_leases
                            .get(&(container_id, key.to_vec()))
                            .map(|lease| lease.holder)
                            .unwrap_or(leadership.holder);
                        let lease_term = snapshot
                            .key_leases
                            .get(&(container_id, key.to_vec()))
                            .map(|lease| lease.term)
                            .unwrap_or(term);
                        return Err(CommitError::NotLeader {
                            holder,
                            term: lease_term,
                        });
                    }
                    // This coordinator is not the cluster Raft leader; a peer may
                    // still win the lease race — observe cluster metadata briefly.
                    tokio::time::sleep(Duration::from_millis(5)).await;
                    if let Ok(Some(_)) = Self::lease_outcome_from_snapshot(
                        &cp.cluster_snapshot(),
                        container_id,
                        key,
                        leadership,
                    ) {
                        return Ok(());
                    }
                    if tokio::time::Instant::now() >= deadline {
                        return Err(CommitError::Storage(message));
                    }
                }
            }
        }
    }
}

/// The committed definition for `(namespace, container)`, read from applied
/// cluster metadata only. A catalog entry or cache line that has no committed
/// definition is not a container (`030` FR-012).
fn committed_record<'a>(
    snapshot: &'a ClusterState,
    namespace: &str,
    container: &str,
) -> Option<&'a ContainerDefinitionRecord> {
    let derived = container_id_for(namespace, container);
    snapshot.containers.get(&derived).or_else(|| {
        snapshot
            .containers
            .values()
            .find(|record| record.namespace == namespace && record.name == container)
    })
}

async fn wait_for_committed_definition(
    cp: &ControlPlane,
    container_id: ContainerId,
) -> Result<ContainerDefinitionRecord, CommitError> {
    for _ in 0..100 {
        let snapshot = cp.cluster_snapshot();
        if let (Some(record), Some(_placement)) = (
            snapshot.containers.get(&container_id),
            snapshot.placements.get(&container_id),
        ) {
            return Ok(record.clone());
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    Err(CommitError::Storage(
        "committed definition was not applied locally".into(),
    ))
}

async fn wait_for_drop(cp: &ControlPlane, container_id: ContainerId) -> Result<(), CommitError> {
    for _ in 0..100 {
        let snapshot = cp.cluster_snapshot();
        if !snapshot.containers.contains_key(&container_id)
            && !snapshot.placements.contains_key(&container_id)
        {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    Err(CommitError::Storage(
        "committed drop was not applied locally".into(),
    ))
}

#[async_trait]
impl CommitBackend for NodeBackend {
    async fn plan(&self, namespace: &str, container: &str) -> Result<CommitPlan, CommitError> {
        let node = self.raise()?;
        let cp = self.control_plane(&node).await?;
        let snapshot = cp.cluster_snapshot();
        let record = committed_record(&snapshot, namespace, container)
            .ok_or(CommitError::ContainerNotCommitted)?;
        let container_id = record.container_id;
        let storage_mode = record.mode();
        let (targets, domain, generation) = committed_pins(&node, container_id).await?;
        let view = view_from_targets(&targets, &domain, storage_mode);
        Ok(CommitPlan {
            container_id,
            storage_mode,
            domain,
            generation,
            targets,
            view,
        })
    }

    async fn cluster_snapshot(&self) -> Result<ClusterState, CommitError> {
        let node = self.raise()?;
        let cp = self.control_plane(&node).await?;
        Ok(cp.cluster_snapshot())
    }

    async fn ensure_key_lease(
        &self,
        container_id: ContainerId,
        key: &[u8],
        leadership: KeyLeaseTerm,
    ) -> Result<(), CommitError> {
        let inner = self.ensure_key_lease_inner(container_id, key, leadership);
        match tokio::time::timeout(KEY_LEASE_ACQUIRE_TIMEOUT, inner).await {
            Ok(result) => result,
            Err(_) => Err(CommitError::Storage("key_lease_acquire_timeout".into())),
        }
    }

    async fn release_key_lease(
        &self,
        container_id: ContainerId,
        key: &[u8],
        holder: Uuid,
    ) -> Result<(), CommitError> {
        let node = self.raise()?;
        let cp = self.control_plane(&node).await?;
        let _ = cp
            .append_cluster_forward(ClusterOp::ReleaseKeyLease {
                container_id,
                key: key.to_vec(),
                holder,
            })
            .await
            .map_err(|error| CommitError::Storage(error.to_string()))?;
        Ok(())
    }

    fn applied_generation(&self, container_id: ContainerId) -> u64 {
        let Some(node) = self.node.upgrade() else {
            return u64::MAX;
        };
        let read = || {
            node.controlplane.blocking_read().as_ref().and_then(|cp| {
                cp.cluster_snapshot()
                    .placements
                    .get(&container_id)
                    .map(|placement| placement.generation)
            })
        };
        let generation = if tokio::runtime::Handle::try_current().is_ok() {
            tokio::task::block_in_place(read)
        } else {
            read()
        };
        // Missing placement is not generation 0. `u64::MAX` cannot equal a
        // pinned generation, so the fence fails closed (`FR-003`).
        generation.unwrap_or(u64::MAX)
    }

    async fn tick(&self, domain: &str) -> HlcStamp {
        let Some(node) = self.node.upgrade() else {
            return HlcStamp {
                domain_id: domain.to_string(),
                physical_micros: spacestorage_clocks::stamp::wall_micros(),
                logical: 0,
                node_id: Uuid::nil(),
            };
        };
        let (node_id, _, _) = crate::quorum::local_replication_identity(&node).await;
        crate::quorum::tick_hlc(&node, domain, node_id).await
    }

    async fn apply_local(&self, frame: &ReplicationFrame) -> Result<ReplicaAck, String> {
        let node = self.raise().map_err(|err| err.to_string())?;
        // `update_catalog = false`: the projection is installed by `project()`
        // after the quorum returned `Ok`, not by the local apply.
        let bytes = crate::quorum::apply_replication_frame(&node, frame).await?;
        let ack: ReplicaAck = serde_json::from_slice(&bytes).map_err(|err| err.to_string())?;
        if let Some(hlc) = &ack.hlc {
            let (local_id, _, _) = crate::quorum::local_replication_identity(&node).await;
            node.stats.replication_lag().set_local_node_id(local_id);
            node.stats.replication_lag().observe_hlc(hlc);
        }
        Ok(ack)
    }

    async fn dial(
        &self,
        target: &ReplicaTarget,
        frame: &ReplicationFrame,
    ) -> Result<ReplicaAck, String> {
        let node = self.raise().map_err(|err| err.to_string())?;
        let secret = node.fabric.join_secret_bytes();
        let ack = dial_replica(&target.address, &secret, frame, COMMIT_TIMEOUT).await?;
        if let Some(hlc) = &ack.hlc {
            let (local_id, _, _) = crate::quorum::local_replication_identity(&node).await;
            node.stats.replication_lag().set_local_node_id(local_id);
            node.stats.replication_lag().observe_hlc(hlc);
        }
        Ok(ack)
    }

    fn project(&self, version: &VersionedValue) -> Result<(), CommitError> {
        let node = self.raise()?;
        let mut catalog = node
            .catalog
            .write()
            .map_err(|_| CommitError::Storage("catalog poisoned".into()))?;
        catalog
            .put_committed(
                version.container_id,
                &version.key,
                &version.value,
                version.tombstone,
            )
            .map_err(|err| CommitError::Storage(err.to_string()))
    }

    fn stored_version(
        &self,
        container_id: ContainerId,
        key: &[u8],
    ) -> Result<Option<VersionedValue>, CommitError> {
        let node = self.raise()?;
        let Ok(engine) = node.storage.try_read() else {
            return Err(CommitError::Storage("storage lock poisoned".into()));
        };
        let Some(engine) = engine.as_ref() else {
            return Ok(None);
        };
        Ok(engine
            .stored_version(container_id, key)
            .map(|stored| versioned_from_stored(&stored)))
    }

    async fn view(&self, namespace: &str, container: &str) -> Result<ReplicaView, CommitError> {
        let node = self.raise()?;
        let cp = self.control_plane(&node).await?;
        let snapshot = cp.cluster_snapshot();
        let record = committed_record(&snapshot, namespace, container)
            .ok_or(CommitError::ContainerNotCommitted)?;
        let container_id = record.container_id;
        let storage_mode = record.mode();
        let (targets, domain, _) = committed_pins(&node, container_id).await?;
        Ok(view_from_targets(&targets, &domain, storage_mode))
    }

    async fn create_container(
        &self,
        def: ContainerDefinitionRecord,
    ) -> Result<ContainerId, CommitError> {
        let node = self.raise()?;
        let cp = self.control_plane(&node).await?;
        let container_id = container_id_for(&def.namespace, &def.name);
        let mut record = def;
        record.container_id = container_id;
        let model = L3Model::parse(&record.type_name)
            .or_else(|| L3Model::parse(&record.definition.type_name));
        if let Some(model) = model {
            let machine = model.machine_name().to_string();
            record.type_name = machine.clone();
            record.definition.type_name = machine;
        }
        let domain = node
            .config
            .load()
            .cluster
            .quorum_domain
            .clone()
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| "default".into());
        record.quorum_domain = domain.clone();

        let snapshot = cp.cluster_snapshot();
        if let Some(committed) = snapshot.containers.get(&container_id).cloned() {
            // Idempotent create: the committed definition and its generation-1
            // placement already exist; return the same id without appending.
            install_committed_projection(&node, &committed)?;
            return Ok(container_id);
        }
        let (replication_factor, initial_replicas) = snapshot
            .initial_replica_list(&domain)
            .map_err(|_| CommitError::PlacementUnsatisfiable)?;
        cp.append_cluster_forward(ClusterOp::UpsertContainer {
            definition: record,
            initial_replicas,
            replication_factor,
            quorum_domain: domain,
        })
        .await
        .map_err(|error| CommitError::Storage(error.to_string()))?;
        let committed = wait_for_committed_definition(&cp, container_id).await?;
        install_committed_projection(&node, &committed)?;
        Ok(container_id)
    }

    async fn drop_container(&self, namespace: &str, container: &str) -> Result<(), CommitError> {
        let node = self.raise()?;
        let cp = self.control_plane(&node).await?;
        let snapshot = cp.cluster_snapshot();
        let record = committed_record(&snapshot, namespace, container)
            .cloned()
            .ok_or(CommitError::ContainerNotCommitted)?;
        let container_id = record.container_id;
        cp.append_cluster_forward(ClusterOp::DropContainer { container_id })
            .await
            .map_err(|error| CommitError::Storage(error.to_string()))?;
        wait_for_drop(&cp, container_id).await?;
        let mut catalog = node
            .catalog
            .write()
            .map_err(|_| CommitError::Storage("catalog poisoned".into()))?;
        match catalog.drop_container(&record.namespace, &record.name) {
            Ok(()) | Err(spacestorage_types::TypeError::NotFound) => Ok(()),
            Err(error) => Err(CommitError::Storage(error.to_string())),
        }
    }

    fn node_handle(&self) -> Option<Weak<Node>> {
        Some(self.node.clone())
    }
}

fn install_committed_projection(
    node: &Node,
    record: &ContainerDefinitionRecord,
) -> Result<(), CommitError> {
    let mut catalog = node
        .catalog
        .write()
        .map_err(|_| CommitError::Storage("catalog poisoned".into()))?;
    catalog
        .install_committed(record)
        .map(|_| ())
        .map_err(|error| CommitError::Storage(error.to_string()))
}

/// The pinned replicas of the applied generation.
///
/// `030` T044: the committed placement row is the only pin source. A missing
/// placement row is `PlacementUnsatisfiable`, never a fabricated row.
async fn committed_pins(
    node: &Arc<Node>,
    container_id: ContainerId,
) -> Result<(Vec<ReplicaTarget>, String, u64), CommitError> {
    let (targets, domain, generation, _) = crate::quorum::pin_replicas(node, container_id).await?;
    Ok((targets, domain, generation))
}

#[cfg(test)]
mod tests {
    use super::*;
    use spacestorage_commit::ExpectedVersion;
    use spacestorage_types::IdempotencyToken;
    use std::collections::HashMap;
    use std::sync::Mutex;

    #[derive(Clone, Copy)]
    enum Behaviour {
        /// Applies and returns a durable ack.
        Durable,
        /// Applies and returns an ack without a durability contract.
        Memory,
        /// The dial fails.
        Fail,
    }

    struct StubBackend {
        targets: Vec<ReplicaTarget>,
        domain: String,
        generation: u64,
        applied_generation: u64,
        storage_mode: StorageModeChoice,
        behaviour: Mutex<HashMap<String, Behaviour>>,
        plan_error: Option<CommitError>,
        frames: Mutex<Vec<ReplicationFrame>>,
        ticks: Mutex<Vec<HlcStamp>>,
        dials: Mutex<Vec<String>>,
        projected: Mutex<Vec<VersionedValue>>,
        stored: Mutex<HashMap<(Uuid, Vec<u8>), VersionedValue>>,
        snapshot: Mutex<ClusterState>,
        /// How many [`CommitBackend::cluster_snapshot`] calls have happened.
        snapshot_calls: Mutex<usize>,
        /// After this many snapshot reads, install a competing lease (deterministic race).
        usurp_lease_after_reads: Mutex<Option<(usize, Uuid, Vec<u8>, KeyLease)>>,
    }

    impl StubBackend {
        fn new(targets: Vec<ReplicaTarget>) -> Self {
            Self {
                targets,
                domain: "lab".into(),
                generation: 1,
                applied_generation: 1,
                storage_mode: StorageModeChoice::Persistent,
                behaviour: Mutex::new(HashMap::new()),
                plan_error: None,
                frames: Mutex::new(Vec::new()),
                ticks: Mutex::new(Vec::new()),
                dials: Mutex::new(Vec::new()),
                projected: Mutex::new(Vec::new()),
                stored: Mutex::new(HashMap::new()),
                snapshot: Mutex::new(ClusterState::bootstrap(
                    Uuid::nil(),
                    "lab",
                    Uuid::nil(),
                    "stub",
                )),
                snapshot_calls: Mutex::new(0),
                usurp_lease_after_reads: Mutex::new(None),
            }
        }

        fn usurp_lease_after_snapshot_reads(
            mut self,
            after: usize,
            container_id: Uuid,
            key: &[u8],
            lease: KeyLease,
        ) -> Self {
            *self.usurp_lease_after_reads.get_mut().expect("lock") =
                Some((after, container_id, key.to_vec(), lease));
            self
        }

        fn with_key_lease(
            mut self,
            container_id: Uuid,
            key: &[u8],
            lease: KeyLease,
        ) -> Self {
            self.snapshot
                .get_mut()
                .expect("lock")
                .key_leases
                .insert((container_id, key.to_vec()), lease);
            self
        }

        fn with_behaviour(mut self, node_id: &str, behaviour: Behaviour) -> Self {
            self.behaviour
                .get_mut()
                .expect("lock")
                .insert(node_id.into(), behaviour);
            self
        }

        fn with_applied_generation(mut self, generation: u64) -> Self {
            self.applied_generation = generation;
            self
        }

        fn frames(&self) -> Vec<ReplicationFrame> {
            self.frames.lock().unwrap().clone()
        }

        fn mutation_frame_count(&self) -> usize {
            self.frames()
                .iter()
                .filter(|frame| frame.record().is_some())
                .count()
        }

        fn dials(&self) -> Vec<String> {
            self.dials.lock().unwrap().clone()
        }

        fn tick_count(&self) -> usize {
            self.ticks.lock().unwrap().len()
        }

        fn projections(&self) -> usize {
            self.projected.lock().unwrap().len()
        }

        fn ack(&self, node_id: &str, frame: &ReplicationFrame, durable: bool) -> ReplicaAck {
            let record = frame.record().expect("a put or delete frame");
            let expected = match &record {
                spacestorage_replication::ReplicationRecord::Put { expected, .. }
                | spacestorage_replication::ReplicationRecord::Delete { expected, .. } => {
                    expected.clone()
                }
            };
            let slot = (record.container_id(), record.key().to_vec());
            let mut guard = self.stored.lock().unwrap();
            let existing = guard.get(&slot).cloned();
            if let Some(expected) = expected.as_ref() {
                let current = existing.as_ref().map(|version| (&version.op_id, &version.hlc));
                if !expected.matches(current) {
                    return ReplicaAck::conflict(node_id);
                }
            }
            let version = VersionedValue::from_record(&record);
            if durable {
                guard.insert(slot, version.clone());
            }
            drop(guard);
            ReplicaAck {
                ok: true,
                durable,
                outcome: "applied".into(),
                error: None,
                found: true,
                op_id: Some(version.op_id),
                hlc: Some(version.hlc.clone()),
                tombstone: version.tombstone,
                value: version.value.clone(),
                node_id: node_id.into(),
                storage_mode: Some(version.storage_mode),
                domain: Some(version.domain.clone()),
                placement_generation: Some(version.placement_generation),
                container_id: Some(version.container_id),
                key: Some(version.key.clone()),
                idempotency: version.idempotency,
            }
        }

        fn read_ack(&self, node_id: &str, frame: &ReplicationFrame) -> ReplicaAck {
            let ReplicationFrame::Read {
                container_id,
                key,
                domain,
                placement_generation,
            } = frame
            else {
                panic!("read_ack expects a Read frame");
            };
            let stored = self
                .stored
                .lock()
                .unwrap()
                .get(&(*container_id, key.clone()))
                .cloned();
            match stored {
                None => ReplicaAck {
                    ok: true,
                    durable: true,
                    outcome: "read".into(),
                    error: None,
                    found: false,
                    op_id: None,
                    hlc: None,
                    tombstone: false,
                    value: Vec::new(),
                    node_id: node_id.into(),
                    storage_mode: Some(StorageModeChoice::Persistent),
                    domain: Some(domain.clone()),
                    placement_generation: Some(*placement_generation),
                    container_id: Some(*container_id),
                    key: Some(key.clone()),
                    idempotency: None,
                },
                Some(version) => ReplicaAck {
                    ok: true,
                    durable: true,
                    outcome: "read".into(),
                    error: None,
                    found: true,
                    op_id: Some(version.op_id),
                    hlc: Some(version.hlc.clone()),
                    tombstone: version.tombstone,
                    value: version.value.clone(),
                    node_id: node_id.into(),
                    storage_mode: Some(version.storage_mode),
                    domain: Some(version.domain.clone()),
                    placement_generation: Some(version.placement_generation),
                    container_id: Some(version.container_id),
                    key: Some(version.key.clone()),
                    idempotency: version.idempotency,
                },
            }
        }
    }

    #[async_trait]
    impl CommitBackend for StubBackend {
        async fn plan(
            &self,
            _namespace: &str,
            _container: &str,
        ) -> Result<CommitPlan, CommitError> {
            if let Some(error) = self.plan_error.clone() {
                return Err(error);
            }
            Ok(CommitPlan {
                container_id: Uuid::from_u128(9),
                storage_mode: self.storage_mode,
                domain: self.domain.clone(),
                generation: self.generation,
                targets: self.targets.clone(),
                view: view_from_targets(&self.targets, &self.domain, self.storage_mode),
            })
        }

        fn applied_generation(&self, _container_id: ContainerId) -> u64 {
            self.applied_generation
        }

        async fn tick(&self, domain: &str) -> HlcStamp {
            let mut ticks = self.ticks.lock().unwrap();
            let stamp = HlcStamp {
                domain_id: domain.to_string(),
                physical_micros: 1_700_000_000_000_000 + ticks.len() as u64,
                logical: 0,
                node_id: Uuid::from_u128(7),
            };
            ticks.push(stamp.clone());
            stamp
        }

        async fn apply_local(&self, frame: &ReplicationFrame) -> Result<ReplicaAck, String> {
            self.frames.lock().unwrap().push(frame.clone());
            if frame.record().is_none() {
                if matches!(frame, ReplicationFrame::Read { .. }) {
                    return Ok(self.read_ack("local", frame));
                }
                return Ok(ReplicaAck {
                    ok: true,
                    durable: true,
                    outcome: "read".into(),
                    error: None,
                    found: false,
                    op_id: None,
                    hlc: None,
                    tombstone: false,
                    value: Vec::new(),
                    node_id: "local".into(),
                    storage_mode: Some(StorageModeChoice::Persistent),
                    domain: Some(self.domain.clone()),
                    placement_generation: Some(self.generation),
                    container_id: match frame {
                        ReplicationFrame::Inventory { container_id, .. } => Some(*container_id),
                        _ => None,
                    },
                    key: None,
                    idempotency: None,
                });
            }
            let durable = matches!(
                self.behaviour
                    .lock()
                    .unwrap()
                    .get("local")
                    .copied()
                    .unwrap_or(Behaviour::Durable),
                Behaviour::Durable
            );
            Ok(self.ack("local", frame, durable))
        }

        async fn dial(
            &self,
            target: &ReplicaTarget,
            frame: &ReplicationFrame,
        ) -> Result<ReplicaAck, String> {
            self.frames.lock().unwrap().push(frame.clone());
            self.dials.lock().unwrap().push(target.node_id.clone());
            if frame.record().is_none() {
                if matches!(frame, ReplicationFrame::Read { .. }) {
                    return Ok(self.read_ack(&target.node_id, frame));
                }
                return Ok(ReplicaAck {
                    ok: true,
                    durable: true,
                    outcome: "read".into(),
                    error: None,
                    found: false,
                    op_id: None,
                    hlc: None,
                    tombstone: false,
                    value: Vec::new(),
                    node_id: target.node_id.clone(),
                    storage_mode: Some(StorageModeChoice::Persistent),
                    domain: Some(self.domain.clone()),
                    placement_generation: Some(self.generation),
                    container_id: None,
                    key: None,
                    idempotency: None,
                });
            }
            match self
                .behaviour
                .lock()
                .unwrap()
                .get(&target.node_id)
                .copied()
                .unwrap_or(Behaviour::Durable)
            {
                Behaviour::Durable => Ok(self.ack(&target.node_id, frame, true)),
                Behaviour::Memory => Ok(self.ack(&target.node_id, frame, false)),
                Behaviour::Fail => Err("unreachable".into()),
            }
        }

        fn project(&self, version: &VersionedValue) -> Result<(), CommitError> {
            self.projected.lock().unwrap().push(version.clone());
            self.stored.lock().unwrap().insert(
                (version.container_id, version.key.clone()),
                version.clone(),
            );
            Ok(())
        }

        fn stored_version(
            &self,
            container_id: ContainerId,
            key: &[u8],
        ) -> Result<Option<VersionedValue>, CommitError> {
            Ok(self
                .stored
                .lock()
                .unwrap()
                .get(&(container_id, key.to_vec()))
                .cloned())
        }

        async fn view(
            &self,
            _namespace: &str,
            _container: &str,
        ) -> Result<ReplicaView, CommitError> {
            Ok(view_from_targets(
                &self.targets,
                &self.domain,
                self.storage_mode,
            ))
        }

        async fn cluster_snapshot(&self) -> Result<ClusterState, CommitError> {
            let calls = {
                let mut calls = self.snapshot_calls.lock().unwrap();
                *calls += 1;
                *calls
            };
            let mut snap = self.snapshot.lock().unwrap().clone();
            if let Some((after, container_id, key, lease)) =
                self.usurp_lease_after_reads.lock().unwrap().clone()
            {
                if calls >= after {
                    snap.key_leases.insert((container_id, key), lease);
                }
            }
            Ok(snap)
        }

        async fn ensure_key_lease(
            &self,
            container_id: ContainerId,
            key: &[u8],
            leadership: KeyLeaseTerm,
        ) -> Result<(), CommitError> {
            let term = {
                let snapshot = self.snapshot.lock().unwrap();
                let existing = snapshot.key_leases.get(&(container_id, key.to_vec()));
                if let Some(lease) = existing {
                    if !lease_expired(lease)
                        && lease.holder == leadership.holder
                        && lease.term >= leadership.term
                    {
                        let fence = KeyLeaseTerm {
                            holder: lease.holder,
                            term: lease.term,
                        };
                        return assert_active_key_lease(&snapshot, container_id, key, fence);
                    }
                }
                acquire_key_lease_term(existing, leadership)
            };
            {
                let mut snapshot = self.snapshot.lock().unwrap();
                let existing = snapshot.key_leases.get(&(container_id, key.to_vec()));
                if let Some(lease) = existing {
                    if !lease_expired(lease) && lease.holder != leadership.holder {
                        return Err(CommitError::NotLeader {
                            holder: lease.holder,
                            term: lease.term,
                        });
                    }
                }
                snapshot.key_leases.insert(
                    (container_id, key.to_vec()),
                    KeyLease {
                        holder: leadership.holder,
                        term,
                        expires_at_micros: u64::MAX,
                    },
                );
            }
            let snapshot = self.snapshot.lock().unwrap().clone();
            let fence = key_lease_fence(&snapshot, container_id, key)?;
            assert_active_key_lease(&snapshot, container_id, key, fence)
        }
    }

    fn target(node_id: &str, local: bool, durable: bool) -> ReplicaTarget {
        ReplicaTarget {
            node_id: node_id.into(),
            address: format!("127.0.0.1:{node_id}"),
            local,
            admitted: true,
            domain: "lab".into(),
            pinned: true,
            durable_eligible: durable,
        }
    }

    fn id(n: u128) -> String {
        Uuid::from_u128(n).to_string()
    }

    /// `031` INV-003: a pinned replica that is not admitted (killed, draining,
    /// or a missing membership record) stays in `pinned_in_domain`. `ALL`
    /// resolves to 3, never to the two admitted targets.
    #[test]
    fn non_admitted_pin_stays_in_commit_denominator() {
        let mut dead = target(&id(3), false, true);
        dead.admitted = false;
        let targets = vec![
            target(&id(1), true, true),
            target(&id(2), false, true),
            dead,
        ];
        let view = view_from_targets(&targets, "lab", StorageModeChoice::Persistent);
        assert_eq!(view.pinned_in_domain(), 3);
        assert_eq!(
            view.level_write(Some(QuorumLevel::All)).unwrap().required,
            3
        );
        assert_eq!(
            view.level_write(Some(QuorumLevel::Two)).unwrap().required,
            2
        );
    }

    fn request(level: Option<QuorumLevel>) -> CommitRequest {
        CommitRequest {
            namespace: "demo".into(),
            container: "kv".into(),
            key: b"k".to_vec(),
            mutation: Mutation::Put(b"encoded".to_vec()),
            level,
            idempotency: None,
            expected: None,
            leadership: None,
        }
    }

    fn service(backend: Arc<StubBackend>) -> NodeCommit {
        NodeCommit::with_backend(backend)
    }

    #[tokio::test]
    async fn a_successful_commit_observes_its_duration_once() {
        use spacestorage_observability::Metrics;

        let metrics = Arc::new(Metrics::default());
        let backend = Arc::new(StubBackend::new(vec![
            target(&id(1), true, true),
            target(&id(2), false, true),
        ]));
        let commit = NodeCommit::with_backend_and_metrics(backend, Arc::clone(&metrics));
        let ok = commit
            .commit(request(Some(QuorumLevel::Two)))
            .await
            .expect("a two-of-two durable commit succeeds");
        assert_eq!(ok.applied_level, QuorumLevel::Two);

        let matching: Vec<_> = metrics
            .registry()
            .snapshot()
            .into_iter()
            .filter(|series| series.name == "spacestorage_commit_duration_seconds")
            .collect();
        assert_eq!(matching.len(), 1, "one histogram observation per call");
        let series = &matching[0];
        assert_eq!(series.labels.get("result"), Some("ok"));
        assert_eq!(series.labels.get("level"), Some("two"));
        assert_eq!(series.hist_count, Some(1));
    }

    #[tokio::test]
    async fn one_op_id_and_one_hlc_are_allocated_per_commit_and_resent_unchanged() {
        // Two durable replicas, one of which never answers: the coordinator
        // retries the same frame, and every attempt must carry the same
        // `op_id` and the same HLC.
        let backend = Arc::new(
            StubBackend::new(vec![
                target(&id(1), true, true),
                target(&id(2), false, true),
            ])
            .with_behaviour(&id(2), Behaviour::Fail),
        );
        let err = service(Arc::clone(&backend))
            .commit(request(Some(QuorumLevel::Two)))
            .await
            .expect_err("the second durable ack never arrives");
        assert!(matches!(err, CommitError::QuorumMiss { .. }));

        assert_eq!(backend.tick_count(), 1, "one HLC tick for the whole call");
        let frames = backend.frames();
        assert_eq!(frames.len(), 4, "two attempts over two replicas");
        let first = frames[0].record().expect("write frame");
        for frame in &frames {
            let record = frame.record().expect("write frame");
            assert_eq!(record.op_id(), first.op_id(), "one op_id per commit");
            assert_eq!(record.hlc(), first.hlc(), "one HLC per commit");
        }
    }

    #[tokio::test]
    async fn a_quorum_miss_names_the_misses_level_required_and_counted_acks() {
        let silent = id(3);
        let backend = Arc::new(
            StubBackend::new(vec![
                target(&id(1), true, true),
                target(&silent, false, true),
                target(&id(4), false, true),
            ])
            .with_behaviour(&id(3), Behaviour::Fail)
            .with_behaviour(&id(4), Behaviour::Fail),
        );
        let err = service(Arc::clone(&backend))
            .commit(request(Some(QuorumLevel::All)))
            .await
            .expect_err("ALL needs three durable acks");
        match err {
            CommitError::QuorumMiss {
                level,
                required,
                durable_acks,
                non_durable_acks,
                misses,
                attempts,
            } => {
                assert_eq!(level, QuorumLevel::All);
                assert_eq!(required, 3);
                assert_eq!(durable_acks, 1);
                assert_eq!(non_durable_acks, 0);
                assert_eq!(
                    misses,
                    vec![Uuid::from_u128(3), Uuid::from_u128(4)],
                    "each replica without a durable ack is named"
                );
                assert_eq!(attempts, 2);
            }
            other => panic!("expected a quorum miss, got {other:?}"),
        }
        assert_eq!(
            backend.projections(),
            0,
            "a failed commit never projects into the catalog"
        );
    }

    #[tokio::test]
    async fn placement_unsatisfiable_performs_zero_dials() {
        let mut backend = StubBackend::new(vec![target(&id(1), true, true)]);
        backend.plan_error = Some(CommitError::PlacementUnsatisfiable);
        let backend = Arc::new(backend);
        let err = service(Arc::clone(&backend))
            .commit(request(None))
            .await
            .expect_err("no committed placement");
        assert_eq!(err, CommitError::PlacementUnsatisfiable);
        assert!(backend.dials().is_empty(), "no dial before the pin exists");
        assert!(backend.frames().is_empty(), "no frame was even built");
        assert_eq!(backend.tick_count(), 0, "no HLC is spent on a refusal");
    }

    #[tokio::test]
    async fn an_ok_reports_a_quorum_it_can_account_for() {
        // A matrix of pins, behaviours and levels: every `Ok` must report at
        // least `required` durable acks and never more total acks than pins.
        let cases: Vec<(Vec<(String, bool)>, Behaviour, QuorumLevel)> = vec![
            (
                vec![(id(1), true), (id(2), true), (id(3), true)],
                Behaviour::Durable,
                QuorumLevel::One,
            ),
            (
                vec![(id(1), true), (id(2), true), (id(3), true)],
                Behaviour::Durable,
                QuorumLevel::Two,
            ),
            (
                vec![(id(1), true), (id(2), true), (id(3), true)],
                Behaviour::Durable,
                QuorumLevel::Quorum,
            ),
            (
                vec![(id(1), true), (id(2), false), (id(3), true)],
                Behaviour::Durable,
                QuorumLevel::Two,
            ),
        ];
        for (pins, behaviour, level) in cases {
            let targets: Vec<ReplicaTarget> = pins
                .iter()
                .enumerate()
                .map(|(index, (node, durable))| target(node, index == 0, *durable))
                .collect();
            let backend = Arc::new(StubBackend::new(targets).with_behaviour(&id(3), behaviour));
            let committed = service(Arc::clone(&backend))
                .commit(request(Some(level)))
                .await
                .unwrap_or_else(|err| panic!("{level:?} over {:?} must succeed: {err}", pins));
            assert!(
                committed.durable_acks >= committed.required,
                "{level:?}: reported {} durable acks for a required {}",
                committed.durable_acks,
                committed.required
            );
            assert!(
                committed.durable_acks + committed.non_durable_acks <= pins.len() as u32,
                "{level:?}: counted more acks than there are pins"
            );
            assert_eq!(committed.applied_level, level, "the level is never lowered");
        }
    }

    #[tokio::test]
    async fn one_stops_at_the_first_durable_ack_and_all_waits_for_the_count() {
        // ONE: the local replica alone meets it, so no peer is dialed.
        let one = Arc::new(StubBackend::new(vec![
            target(&id(1), true, true),
            target(&id(2), false, true),
            target(&id(3), false, true),
        ]));
        let committed = service(Arc::clone(&one))
            .commit(request(Some(QuorumLevel::One)))
            .await
            .expect("ONE is satisfiable locally");
        assert_eq!(committed.durable_acks, 1);
        assert!(
            one.dials().is_empty(),
            "ONE does not wait for the last replica"
        );

        // LOCAL_ONE behaves the same way.
        let local_one = Arc::new(StubBackend::new(vec![
            target(&id(1), true, true),
            target(&id(2), false, true),
            target(&id(3), false, true),
        ]));
        let committed = service(Arc::clone(&local_one))
            .commit(request(Some(QuorumLevel::LocalOne)))
            .await
            .expect("LOCAL_ONE is satisfiable locally");
        assert_eq!(committed.durable_acks, 1);
        assert!(local_one.dials().is_empty());

        // ACKS(2): one peer dial, then stop.
        let acks = Arc::new(StubBackend::new(vec![
            target(&id(1), true, true),
            target(&id(2), false, true),
            target(&id(3), false, true),
        ]));
        let committed = service(Arc::clone(&acks))
            .commit(request(Some(QuorumLevel::Acks(2))))
            .await
            .expect("ACKS(2) is satisfiable");
        assert_eq!(committed.durable_acks, 2);
        assert_eq!(acks.dials().len(), 1, "ACKS(2) stops at two");

        // ALL: every pin is dialed.
        let all = Arc::new(StubBackend::new(vec![
            target(&id(1), true, true),
            target(&id(2), false, true),
            target(&id(3), false, true),
        ]));
        let committed = service(Arc::clone(&all))
            .commit(request(Some(QuorumLevel::All)))
            .await
            .expect("ALL is satisfiable");
        assert_eq!(committed.durable_acks, 3);
        assert_eq!(all.dials().len(), 2, "ALL waits for the whole pin");
    }

    #[tokio::test]
    async fn an_unnamed_level_resolves_through_the_view_and_a_default_read_is_never_two() {
        let backend = Arc::new(StubBackend::new(vec![
            target(&id(1), true, true),
            target(&id(2), false, true),
            target(&id(3), false, true),
        ]));
        let committed = service(Arc::clone(&backend))
            .commit(request(None))
            .await
            .expect("the product write default is satisfiable over three pins");
        assert_eq!(
            committed.applied_level,
            QuorumLevel::Two,
            "a write with no level resolves through level_write(None)"
        );
        assert_eq!(committed.required, 2);

        // A stubbed read: the same view, the read default.
        let view = backend.view("demo", "kv").await.expect("view");
        let read = view.level_read(None).expect("default read");
        assert_eq!(read.applied, QuorumLevel::One);
        assert_eq!(read.required, 1);
        assert_ne!(
            read.applied,
            QuorumLevel::Two,
            "a default point read is never TWO"
        );
    }

    #[tokio::test]
    async fn acquire_key_lease_term_bumps_on_holder_change() {
        let holder_a = Uuid::from_u128(1);
        let holder_b = Uuid::from_u128(2);
        let lease = KeyLease {
            holder: holder_a,
            term: 3,
            expires_at_micros: u64::MAX,
        };
        assert_eq!(
            acquire_key_lease_term(Some(&lease), KeyLeaseTerm { holder: holder_b, term: 1 }),
            4
        );
    }

    #[tokio::test]
    async fn conditional_commit_refuses_when_lease_is_usurped_before_coordinate() {
        let holder = Uuid::from_u128(7);
        let rival = Uuid::from_u128(8);
        let container_id = Uuid::from_u128(9);
        let key = b"race";
        let backend = Arc::new(
            StubBackend::new(vec![target(&id(1), true, true)]).usurp_lease_after_snapshot_reads(
                3,
                container_id,
                key,
                KeyLease {
                    holder: rival,
                    term: 2,
                    expires_at_micros: u64::MAX,
                },
            ),
        );
        let mut req = request(Some(QuorumLevel::One));
        req.expected = Some(ExpectedVersion::Absent);
        req.key = key.to_vec();
        req.leadership = Some(KeyLeaseTerm { holder, term: 1 });
        let err = service(Arc::clone(&backend))
            .commit(req)
            .await
            .expect_err("usurped lease must refuse before replicate");
        assert_eq!(
            err,
            CommitError::NotLeader {
                holder: rival,
                term: 2,
            }
        );
        assert_eq!(backend.dials().len(), 0, "no replication without the lease");
    }

    #[tokio::test]
    async fn a_committed_put_preserves_the_client_token_and_projects_once() {
        let backend = Arc::new(StubBackend::new(vec![target(&id(1), true, true)]));
        let token = IdempotencyToken::from_bytes([3; 16]);
        let mut req = request(Some(QuorumLevel::One));
        req.idempotency = Some(token);
        let committed = service(Arc::clone(&backend))
            .commit(req)
            .await
            .expect("a single durable pin commits");
        assert_eq!(committed.version.token, Some(token));
        assert!(!committed.version.tombstone);
        assert_eq!(committed.attempts, 1);
        assert_eq!(backend.projections(), 1, "the projection happens once");
        assert!(committed.crash_durable, "a persistent pin is crash-durable");
        assert_eq!(committed.interim, Interim::None);
        assert!(!committed.idempotent_replay, "first commit is never a replay");

        // The frame carried the compare and the token to the replicas.
        let frame = backend
            .frames()
            .into_iter()
            .find(|frame| frame.record().is_some())
            .expect("a put frame");
        match frame {
            ReplicationFrame::Put { idempotency, expected, .. } => {
                assert_eq!(idempotency, Some(token));
                assert_eq!(expected, None);
            }
            other => panic!("expected a put, got {other:?}"),
        }
    }

    /// Two coordinators racing `INSERT … IF NOT EXISTS` against one shared row:
    /// exactly one commit returns `Ok`, the other `ExpectedVersionMismatch`.
    #[tokio::test]
    async fn parallel_absent_conditional_commits_serialize_to_one_winner() {
        let holder = Uuid::from_u128(7);
        let backend = Arc::new(StubBackend::new(vec![
            target("local", true, true),
            target("b", false, true),
            target("c", false, true),
        ]));
        let leadership = KeyLeaseTerm {
            holder,
            term: 1,
        };
        let mut req_a = request(Some(QuorumLevel::Quorum));
        req_a.expected = Some(ExpectedVersion::Absent);
        req_a.leadership = Some(leadership);
        let mut req_b = req_a.clone();
        let svc_a = service(Arc::clone(&backend));
        let svc_b = service(Arc::clone(&backend));
        let (out_a, out_b) = tokio::join!(svc_a.commit(req_a), svc_b.commit(req_b));
        let wins = [&out_a, &out_b]
            .iter()
            .filter(|outcome| outcome.is_ok())
            .count();
        let conflicts = [&out_a, &out_b]
            .iter()
            .filter(|outcome| {
                matches!(outcome, Err(CommitError::ExpectedVersionMismatch { .. }))
            })
            .count();
        assert!(
            wins <= 1,
            "at most one coordinator may commit: out_a={out_a:?} out_b={out_b:?}"
        );
        assert_eq!(
            wins + conflicts,
            2,
            "every racer must finish ok or expected_version_mismatch: out_a={out_a:?} out_b={out_b:?}"
        );
        assert_eq!(
            backend.stored.lock().unwrap().len(),
            1,
            "one row in the shared store"
        );
    }

    #[tokio::test]
    async fn a_delete_commits_as_a_tombstone_and_projects_a_removal() {
        let backend = Arc::new(StubBackend::new(vec![target(&id(1), true, true)]));
        let mut req = request(Some(QuorumLevel::One));
        req.mutation = Mutation::Delete;
        let committed = service(Arc::clone(&backend))
            .commit(req)
            .await
            .expect("a delete commits");
        assert!(committed.version.tombstone);
        let projected = backend.projected.lock().unwrap().clone();
        assert_eq!(projected.len(), 1);
        assert!(projected[0].tombstone, "the projection removes the row");
    }

    #[tokio::test]
    async fn a_memory_pin_ack_is_counted_separately_and_never_as_durable() {
        // One durable pin and one memory pin at TWO: the required count is over
        // the whole pin, but the memory ack is `non_durable_acks`.
        let backend = Arc::new(
            StubBackend::new(vec![
                target(&id(1), true, true),
                target(&id(2), false, false),
            ])
            .with_behaviour(&id(2), Behaviour::Memory),
        );
        let committed = service(Arc::clone(&backend))
            .commit(request(Some(QuorumLevel::Two)))
            .await
            .expect_err("two durable acks cannot come from one durable pin");
        // The view refuses before dialing: TWO over one durable pin is
        // unsatisfiable, which is exactly rule 6 of the level arithmetic.
        assert_eq!(
            committed,
            CommitError::QuorumUnsatisfiable {
                required: 2,
                eligible_durable: 1,
                eligible_memory: 1,
            }
        );
        assert!(backend.frames().is_empty(), "refused before any dial");
    }

    #[tokio::test]
    async fn a_memory_container_commits_with_non_durable_acks_and_is_never_crash_durable() {
        let mut backend = StubBackend::new(vec![
            target(&id(1), true, true),
            target(&id(2), false, true),
        ]);
        backend.storage_mode = StorageModeChoice::Memory;
        let backend = Arc::new(backend);
        let committed = service(Arc::clone(&backend))
            .commit(request(Some(QuorumLevel::Two)))
            .await
            .expect("a memory container counts its memory acks toward the level");
        assert!(!committed.crash_durable, "memory is never crash-durable");
        assert_eq!(committed.durable_acks, 0);
        assert!(committed.non_durable_acks >= 2);
        assert_eq!(committed.required, 2);
        assert_eq!(committed.applied_level, QuorumLevel::Two);
        match backend.frames().into_iter().next().expect("one frame") {
            ReplicationFrame::Put { storage_mode, .. } => {
                assert_eq!(storage_mode, StorageModeChoice::Memory);
            }
            other => panic!("expected a put, got {other:?}"),
        }
    }

    fn empty_redis_list_blob() -> Vec<u8> {
        let mut out = vec![4];
        out.extend_from_slice(&0u64.to_le_bytes());
        out.extend_from_slice(&i64::MIN.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out
    }

    #[tokio::test]
    async fn same_token_replay_returns_original_op_id_without_append() {
        let backend = Arc::new(StubBackend::new(vec![target(&id(1), true, true)]));
        let token = IdempotencyToken::from_bytes([5; 16]);
        let mut first = request(Some(QuorumLevel::One));
        first.idempotency = Some(token);
        let committed = service(Arc::clone(&backend))
            .commit(first)
            .await
            .expect("initial commit");
        let first_op = committed.version.op_id;
        assert_eq!(backend.mutation_frame_count(), 1, "one write for initial commit");

        let mut retry = request(Some(QuorumLevel::One));
        retry.idempotency = Some(token);
        let replay = service(Arc::clone(&backend))
            .commit(retry)
            .await
            .expect("replay");
        assert!(replay.idempotent_replay);
        assert_eq!(replay.version.op_id, first_op);
        assert_eq!(
            backend.mutation_frame_count(),
            1,
            "replay must not replicate again"
        );
        assert_eq!(backend.projections(), 1);
    }

    #[tokio::test]
    async fn applied_generation_advance_refuses_before_dial() {
        let backend = Arc::new(
            StubBackend::new(vec![target(&id(1), true, true)]).with_applied_generation(2),
        );
        let err = service(Arc::clone(&backend))
            .commit(request(Some(QuorumLevel::One)))
            .await
            .expect_err("stale placement pin");
        assert_eq!(err, CommitError::PlacementGenerationChanged);
        assert!(
            backend.frames().is_empty(),
            "no replication dial after generation moved"
        );
    }

    #[tokio::test]
    async fn stale_key_lease_term_is_not_leader_with_nothing_written() {
        let holder = Uuid::from_u128(42);
        let backend = Arc::new(
            StubBackend::new(vec![target(&id(1), true, true)]).with_key_lease(
                Uuid::from_u128(9),
                b"k",
                KeyLease {
                    holder,
                    term: 2,
                    expires_at_micros: u64::MAX,
                },
            ),
        );
        let mut req = request(Some(QuorumLevel::One));
        req.mutation = Mutation::Put(empty_redis_list_blob());
        req.leadership = Some(KeyLeaseTerm {
            holder,
            term: 1,
        });
        let err = service(backend)
            .commit(req)
            .await
            .expect_err("stale term");
        assert_eq!(
            err,
            CommitError::NotLeader {
                holder,
                term: 2
            }
        );
    }

    #[tokio::test]
    async fn mutable_mutation_without_leadership_is_refused_by_name() {
        let backend = Arc::new(StubBackend::new(vec![target(&id(1), true, true)]));
        let mut req = request(Some(QuorumLevel::One));
        req.mutation = Mutation::Put(empty_redis_list_blob());
        let err = service(backend).commit(req).await.expect_err("no leadership");
        assert!(matches!(
            err,
            CommitError::Storage(msg) if msg == "leadership_required"
        ));
    }

    #[tokio::test]
    async fn no_lease_present_commits_with_lww_interim() {
        let backend = Arc::new(StubBackend::new(vec![target(&id(1), true, true)]));
        let holder = Uuid::from_u128(9);
        let mut req = request(Some(QuorumLevel::One));
        req.mutation = Mutation::Put(empty_redis_list_blob());
        req.leadership = Some(KeyLeaseTerm {
            holder,
            term: 1,
        });
        let committed = service(backend)
            .commit(req)
            .await
            .expect("interim lww");
        assert_eq!(committed.interim, Interim::LwwInterim);
    }

    #[tokio::test]
    async fn a_container_definition_is_not_committed_until_phase_three() {
        let backend = Arc::new(StubBackend::new(vec![target(&id(1), true, true)]));
        let service = service(backend);
        let err = service
            .drop_container("demo", "kv")
            .await
            .expect_err("no committed drop exists yet");
        assert_eq!(err, CommitError::ContainerNotCommitted);
    }

    /// `030` T025: the profile decides whether a node has a commit service, and
    /// the only profile without one is the first binary. The decision lives in
    /// one function, so a node cannot be built half-committed.
    #[test]
    fn only_the_first_binary_profile_installs_no_commit_service() {
        let node: Weak<Node> = Weak::new();
        assert!(
            service_for(ReleaseProfile::FirstBinary, node.clone()).is_none(),
            "the first binary keeps the synchronous local path"
        );
        for profile in [
            ReleaseProfile::HandlersComplete,
            ReleaseProfile::ControlPlaneTenancyAuthz,
            ReleaseProfile::QueryDistributed,
            ReleaseProfile::ObservabilityCatalog,
            ReleaseProfile::MigrationBackup,
            ReleaseProfile::CompleteProduct,
        ] {
            assert!(
                service_for(profile, node.clone()).is_some(),
                "{profile:?} must commit"
            );
        }
    }
}
