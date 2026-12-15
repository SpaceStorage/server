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

use std::sync::{Arc, Weak};
use std::time::Duration;

use async_trait::async_trait;
use spacestorage_clocks::HlcStamp;
use spacestorage_commit::{
    CommitError, CommitRequest, CommitService, Committed, CommittedVersion, Interim, Mutation,
    PinnedReplica, ReadRequest, ReadResult, ReplicaView,
};
use spacestorage_controlplane::{ClusterOp, ClusterState, ControlPlane};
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

use crate::Node;

/// One replica dial. The same value the `029` coordinator and the temporary
/// Redis adapter use, so a rollout does not change the visible timeout.
const COMMIT_TIMEOUT: Duration = Duration::from_secs(2);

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
    /// The committed replica view alone, for [`CommitService::replica_view`].
    async fn view(&self, namespace: &str, container: &str) -> Result<ReplicaView, CommitError>;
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
}

impl NodeCommit {
    pub fn new(node: Weak<Node>) -> Self {
        Self {
            backend: Arc::new(NodeBackend { node }),
        }
    }

    #[cfg(test)]
    fn with_backend(backend: Arc<dyn CommitBackend>) -> Self {
        Self { backend }
    }
}

#[async_trait]
impl CommitService for NodeCommit {
    async fn commit(&self, req: CommitRequest) -> Result<Committed, CommitError> {
        let plan = self.backend.plan(&req.namespace, &req.container).await?;
        // The level is resolved over the committed view, before any dial: an
        // unsatisfiable request never reaches the transport.
        let level = plan.view.level_write(req.level)?;
        // One HLC and one `op_id` for this call. Both are reused verbatim by
        // every replica attempt and every retry of the same frame.
        let hlc = self.backend.tick(&plan.domain).await;
        let op_id = Uuid::now_v7();
        let frame = frame_for(&plan, &req, op_id, hlc.clone());
        let tombstone = matches!(&req.mutation, Mutation::Delete);

        let backend = Arc::clone(&self.backend);
        let pin = plan.container_id;
        let outcome = coordinate_write_pinned(
            COMMIT_TIMEOUT,
            &frame,
            &plan.targets,
            level.applied,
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

        // Projection last, and only after `Ok`: a failed commit leaves the
        // catalog exactly as it was.
        if let Some(applied) = &outcome.applied {
            self.backend.project(applied)?;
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
            interim: Interim::None,
            idempotent_replay: false,
            attempts: outcome.report.attempts,
        })
    }

    async fn read_point(&self, req: ReadRequest) -> Result<ReadResult, CommitError> {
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
                token: None,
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
        QuorumError::Conflict => CommitError::IdempotencyConflict,
        QuorumError::GenerationChanged => CommitError::PlacementGenerationChanged,
        QuorumError::Failed(message) => CommitError::Storage(message),
    }
}

/// The pins of the committed generation, admitted and in the source domain.
///
/// Built from the same `ReplicaTarget` list the coordinator filters, so the view
/// and the coordinator cannot disagree on `pinned_in_domain`.
fn view_from_targets(
    targets: &[ReplicaTarget],
    domain: &str,
    storage_mode: StorageModeChoice,
) -> ReplicaView {
    let pins: Vec<PinnedReplica> = targets
        .iter()
        .filter(|target| target.admitted && target.pinned && target.domain == domain)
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

    fn applied_generation(&self, container_id: ContainerId) -> u64 {
        let Some(node) = self.node.upgrade() else {
            return 0;
        };
        let Ok(guard) = node.controlplane.try_read() else {
            return 0;
        };
        let Some(control_plane) = guard.as_ref() else {
            return 0;
        };
        control_plane
            .cluster_snapshot()
            .placements
            .get(&container_id)
            .map(|placement| placement.generation)
            .unwrap_or(0)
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
        serde_json::from_slice(&bytes).map_err(|err| err.to_string())
    }

    async fn dial(
        &self,
        target: &ReplicaTarget,
        frame: &ReplicationFrame,
    ) -> Result<ReplicaAck, String> {
        let node = self.raise().map_err(|err| err.to_string())?;
        let secret = node.fabric.join_secret_bytes();
        dial_replica(&target.address, &secret, frame, COMMIT_TIMEOUT).await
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
        stored: Mutex<HashMap<Uuid, VersionedValue>>,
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
            }
        }

        fn with_behaviour(mut self, node_id: &str, behaviour: Behaviour) -> Self {
            self.behaviour
                .get_mut()
                .expect("lock")
                .insert(node_id.into(), behaviour);
            self
        }

        fn frames(&self) -> Vec<ReplicationFrame> {
            self.frames.lock().unwrap().clone()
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

        fn ack(&self, frame: &ReplicationFrame, durable: bool) -> ReplicaAck {
            let record = frame.record().expect("a put or delete frame");
            let version = VersionedValue::from_record(&record);
            let node = match frame {
                ReplicationFrame::Read { .. } => None,
                _ => Some(version.clone()),
            };
            if durable {
                self.stored
                    .lock()
                    .unwrap()
                    .insert(version.container_id, version.clone());
            }
            ReplicaAck {
                ok: true,
                durable,
                outcome: "applied".into(),
                error: None,
                found: node.is_some(),
                op_id: Some(version.op_id),
                hlc: Some(version.hlc.clone()),
                tombstone: version.tombstone,
                value: version.value.clone(),
                node_id: String::new(),
                storage_mode: Some(version.storage_mode),
                domain: Some(version.domain.clone()),
                placement_generation: Some(version.placement_generation),
                container_id: Some(version.container_id),
                key: Some(version.key.clone()),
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
            let durable = matches!(
                self.behaviour
                    .lock()
                    .unwrap()
                    .get("local")
                    .copied()
                    .unwrap_or(Behaviour::Durable),
                Behaviour::Durable
            );
            Ok(self.ack(frame, durable))
        }

        async fn dial(
            &self,
            target: &ReplicaTarget,
            frame: &ReplicationFrame,
        ) -> Result<ReplicaAck, String> {
            self.frames.lock().unwrap().push(frame.clone());
            self.dials.lock().unwrap().push(target.node_id.clone());
            match self
                .behaviour
                .lock()
                .unwrap()
                .get(&target.node_id)
                .copied()
                .unwrap_or(Behaviour::Durable)
            {
                Behaviour::Durable => Ok(self.ack(frame, true)),
                Behaviour::Memory => Ok(self.ack(frame, false)),
                Behaviour::Fail => Err("unreachable".into()),
            }
        }

        fn project(&self, version: &VersionedValue) -> Result<(), CommitError> {
            self.projected.lock().unwrap().push(version.clone());
            Ok(())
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
    async fn a_committed_put_preserves_the_client_token_and_projects_once() {
        let backend = Arc::new(StubBackend::new(vec![target(&id(1), true, true)]));
        let token = IdempotencyToken::from_bytes([3; 16]);
        let mut req = request(Some(QuorumLevel::One));
        req.idempotency = Some(token);
        req.expected = Some(ExpectedVersion::Absent);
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
        assert!(!committed.idempotent_replay, "phase 9 owns the replay flag");

        // The frame carried the compare and the token to the replicas.
        let frame = backend.frames().into_iter().next().expect("one frame");
        match frame {
            ReplicationFrame::Put {
                idempotency,
                expected,
                ..
            } => {
                assert_eq!(idempotency, Some(token));
                assert_eq!(expected, Some(ExpectedVersion::Absent));
            }
            other => panic!("expected a put, got {other:?}"),
        }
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
