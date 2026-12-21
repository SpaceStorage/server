//! Leaderless durable quorum for catalog protocol writes.
//!
//! The coordinator runs on the async handler task. It never dials from the
//! synchronous catalog `durable_put` hook.

use std::collections::HashMap;
use std::sync::{Arc, OnceLock, Weak};

use async_trait::async_trait;
use tokio::sync::{Mutex, OwnedMutexGuard};
use spacestorage_clocks::HlcStamp;
use spacestorage_clocks::stamp::wall_micros;
use spacestorage_controlplane::ContainerPlacement;
use spacestorage_placement::QuorumLevel;
use spacestorage_replication::{
    ApplyError, ApplyOutcome, DurableAccept, ReplicaAck, ReplicaTarget, ReplicationApply,
    ReplicationFrame, VersionedValue, apply_record,
};
use spacestorage_storage::{ConditionalCommit, StoredVersion};
use spacestorage_types::StorageModeChoice;
use uuid::Uuid;

use crate::Node;

/// Replication-port apply: decode already happened; fsync on the blocking pool
/// inside [`spacestorage_storage::StorageEngine::commit_version`].
pub struct NodeReplicationApply {
    pub node: Weak<Node>,
}

#[async_trait]
impl ReplicationApply for NodeReplicationApply {
    async fn handle(&self, frame: &ReplicationFrame) -> Result<Vec<u8>, String> {
        let Some(node) = self.node.upgrade() else {
            return Err("node dropped".into());
        };
        apply_on_node(&node, frame, true).await
    }
}

/// Apply one replication frame on this node (inventory, put, delete, read).
pub(crate) async fn local_replication_identity(node: &Arc<Node>) -> (Uuid, String, String) {
    let cfg = node.config.load();
    let local_addr = cfg
        .entrypoints
        .iter()
        .find(|ep| ep.handler == "replication")
        .map(|ep| format!("{}:{}", ep.address, ep.port))
        .unwrap_or_default();
    let local_name = cfg.node_name.clone();
    let mut node_id = Uuid::new_v5(&Uuid::NAMESPACE_OID, local_name.as_bytes());
    if let Some(svc) = node.membership.read().await.as_ref() {
        if let Some(id) = svc.node_id() {
            node_id = id;
        }
    }
    (node_id, local_name, local_addr)
}

pub async fn apply_replication_frame(
    node: &Arc<Node>,
    frame: &ReplicationFrame,
) -> Result<Vec<u8>, String> {
    apply_on_node(node, frame, false).await
}

pub fn install_replication_apply(node: &Arc<Node>, durable: &DurableAccept) {
    durable.set_apply(Arc::new(NodeReplicationApply {
        node: Arc::downgrade(node),
    }));
}

pub(crate) async fn pin_replicas(
    node: &Arc<Node>,
    container_id: Uuid,
) -> Result<(Vec<ReplicaTarget>, String, u64, Uuid), spacestorage_commit::CommitError> {
    let cfg = node.config.load();
    let domain = cfg
        .cluster
        .quorum_domain
        .clone()
        .unwrap_or_else(|| "default".into());
    let local_addr = cfg
        .entrypoints
        .iter()
        .find(|ep| ep.handler == "replication")
        .map(|ep| format!("{}:{}", ep.address, ep.port))
        .unwrap_or_default();
    let local_name = cfg.node_name.clone();
    let mut node_id = Uuid::new_v5(&Uuid::NAMESPACE_OID, local_name.as_bytes());
    if let Some(svc) = node.membership.read().await.as_ref() {
        if let Some(id) = svc.node_id() {
            node_id = id;
        }
    }

    let cp = node.controlplane.read().await.clone();
    let Some(cp) = cp else {
        return Err(spacestorage_commit::CommitError::ContainerNotCommitted);
    };

    let snapshot = cp.cluster_snapshot();
    // `030` T044: a committed placement is the only pin source. There is no
    // starter-namespace or container-name fabrication branch and no append; a
    // missing row is `PlacementUnsatisfiable` by name.
    let placement = snapshot
        .placements
        .get(&container_id)
        .cloned()
        .ok_or(spacestorage_commit::CommitError::PlacementUnsatisfiable)?;
    let targets = replica_targets_for_placement(
        &snapshot,
        &placement,
        node_id,
        &local_name,
        &local_addr,
        &domain,
    );
    Ok((
        targets,
        placement.quorum_domain.clone(),
        placement.generation,
        node_id,
    ))
}

pub(crate) fn replica_targets_for_placement(
    snapshot: &spacestorage_controlplane::ClusterState,
    placement: &ContainerPlacement,
    local_id: Uuid,
    local_name: &str,
    local_addr: &str,
    default_domain: &str,
) -> Vec<ReplicaTarget> {
    let mut replicas = Vec::new();
    for member_id in &placement.replicas {
        if *member_id == local_id {
            replicas.push(ReplicaTarget {
                node_id: local_id.to_string(),
                address: local_addr.to_string(),
                local: true,
                admitted: true,
                domain: default_domain.to_string(),
                pinned: true,
                durable_eligible: true,
            });
            continue;
        }
        let Some(member) = snapshot.members.get(member_id) else {
            continue;
        };
        let admitted = matches!(
            member.status,
            spacestorage_controlplane::MemberStatus::Ready
                | spacestorage_controlplane::MemberStatus::Draining
        );
        let address = member
            .labels
            .get("replication_address")
            .cloned()
            .unwrap_or_default();
        let member_domain = member
            .labels
            .get("quorum_domain")
            .cloned()
            .unwrap_or_else(|| default_domain.to_string());
        let memory = member
            .labels
            .get("storage_mode")
            .is_some_and(|mode| mode.eq_ignore_ascii_case("memory"));
        replicas.push(ReplicaTarget {
            node_id: member_id.to_string(),
            address,
            local: false,
            admitted,
            domain: member_domain,
            pinned: true,
            durable_eligible: !memory,
        });
    }
    let _ = local_name;
    replicas
}

pub(crate) async fn tick_hlc(node: &Node, domain: &str, node_id: Uuid) -> HlcStamp {
    if let Some(clock) = node.domain_clock.read().await.clone() {
        if clock.domain_id() == domain {
            return clock.tick(wall_micros());
        }
    }
    HlcStamp {
        domain_id: domain.to_string(),
        physical_micros: wall_micros(),
        logical: 0,
        node_id,
    }
}

fn conditional_apply_locks(
) -> &'static Mutex<HashMap<(Uuid, Vec<u8>), Arc<Mutex<()>>>> {
    static LOCKS: OnceLock<Mutex<HashMap<(Uuid, Vec<u8>), Arc<Mutex<()>>>>> = OnceLock::new();
    LOCKS.get_or_init(|| Mutex::new(HashMap::new()))
}

async fn lock_conditional_key(
    container_id: Uuid,
    key: &[u8],
) -> OwnedMutexGuard<()> {
    let key_owned = key.to_vec();
    let per_key = {
        let mut map = conditional_apply_locks().lock().await;
        map.entry((container_id, key_owned))
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    };
    per_key.lock_owned().await
}

async fn apply_on_node(
    node: &Node,
    frame: &ReplicationFrame,
    update_catalog: bool,
) -> Result<Vec<u8>, String> {
    let Some(engine) = node.storage.read().await.clone() else {
        return Err("storage not open".into());
    };
    if let Some(record) = frame.record() {
        let expected_compare = match &record {
            spacestorage_replication::ReplicationRecord::Put { expected, .. }
            | spacestorage_replication::ReplicationRecord::Delete { expected, .. } => {
                expected.clone()
            }
        };
        let _conditional_guard = if expected_compare.is_some() {
            Some(
                lock_conditional_key(record.container_id(), record.key()).await,
            )
        } else {
            None
        };
        let stored = engine
            .stored_version(record.container_id(), record.key())
            .map(|v| versioned_from_stored(&v));
        if let Some(expected) = expected_compare.as_ref() {
            let current = stored
                .as_ref()
                .map(|version| (&version.op_id, &version.hlc));
            if !expected.matches(current) {
                let ack = ReplicaAck::conflict("expected_version_mismatch");
                return Ok(serde_json::to_vec(&ack)
                    .map_err(|error| error.to_string())?);
            }
        }
        let outcome = apply_record(stored.as_ref(), &record).map_err(|err| match err {
            ApplyError::CrossDomain => "cross_domain".to_string(),
        })?;
        let durable_mode = matches!(
            record.storage_mode(),
            StorageModeChoice::Persistent | StorageModeChoice::Hybrid
        );
        let (outcome_name, version, durable) = match outcome {
            ApplyOutcome::Applied(version) => {
                let stored_row = stored_from_versioned(&version);
                let durable = if expected_compare.is_some() {
                    match engine
                        .commit_version_checked(expected_compare.as_ref(), stored_row)
                        .await
                        .map_err(|e| e.to_string())?
                    {
                        ConditionalCommit::Applied { durable } => durable,
                        ConditionalCommit::ExpectedMismatch => {
                            let ack = ReplicaAck::conflict("expected_version_mismatch");
                            return Ok(serde_json::to_vec(&ack)
                                .map_err(|error| error.to_string())?);
                        }
                    }
                } else {
                    engine
                        .commit_version(stored_row)
                        .await
                        .map_err(|e| e.to_string())?
                };
                if update_catalog {
                    note_catalog(node, &version);
                }
                observe_clock(node, &version.hlc).await;
                ("applied", Some(version), durable)
            }
            ApplyOutcome::Duplicate | ApplyOutcome::StaleNoop
                if expected_compare.is_some() =>
            {
                let ack = ReplicaAck::conflict("expected_version_mismatch");
                return Ok(serde_json::to_vec(&ack).map_err(|error| error.to_string())?);
            }
            ApplyOutcome::Duplicate => (
                "duplicate",
                stored.clone(),
                durable_mode && stored.is_some(),
            ),
            ApplyOutcome::StaleNoop => ("stale", stored.clone(), durable_mode && stored.is_some()),
            ApplyOutcome::RejectedConflict => {
                let ack = ReplicaAck::conflict("");
                return Ok(serde_json::to_vec(&ack)
                    .unwrap_or_else(|_| br#"{"ok":false,"error":"op_id_conflict"}"#.to_vec()));
            }
            ApplyOutcome::IdempotencyConflict => {
                let ack = ReplicaAck::conflict("idempotency_conflict");
                return Ok(serde_json::to_vec(&ack).map_err(|e| e.to_string())?);
            }
        };
        let ack = ack_for(outcome_name, durable, version);
        return Ok(serde_json::to_vec(&ack).map_err(|e| e.to_string())?);
    }
    if let ReplicationFrame::Inventory {
        container_id,
        domain,
        placement_generation,
    } = frame
    {
        let applied = node
            .controlplane
            .read()
            .await
            .as_ref()
            .and_then(|cp| {
                cp.cluster_snapshot()
                    .placements
                    .get(container_id)
                    .map(|p| p.generation)
            })
            .unwrap_or(0);
        if applied != *placement_generation {
            let resp = spacestorage_replication::InventoryResponse {
                ok: false,
                error: Some("placement_generation_changed".into()),
                rows: Vec::new(),
            };
            return serde_json::to_vec(&resp).map_err(|e| e.to_string());
        }
        let rows = engine
            .inventory_for_container(*container_id)
            .into_iter()
            .map(|v| spacestorage_replication::InventoryRow {
                op_id: v.op_id,
                key: v.key,
                value: v.value,
                tombstone: v.tombstone,
                hlc: spacestorage_clocks::HlcStamp {
                    domain_id: v.domain_id.clone(),
                    physical_micros: v.physical_micros,
                    logical: v.logical,
                    node_id: v.node_id,
                },
                storage_mode: v.storage_mode,
                domain: v.domain_id,
                placement_generation: v.placement_generation,
            })
            .collect();
        let resp = spacestorage_replication::InventoryResponse {
            ok: true,
            error: None,
            rows,
        };
        return serde_json::to_vec(&resp).map_err(|e| e.to_string());
    }
    let ReplicationFrame::Read {
        container_id,
        key,
        domain,
        placement_generation,
    } = frame
    else {
        return Err("empty replication frame".into());
    };
    let stored = engine.stored_version(*container_id, key);
    let ack = match stored {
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
            node_id: node.config.load().node_name.clone(),
            storage_mode: Some(StorageModeChoice::Persistent),
            domain: Some(domain.clone()),
            placement_generation: Some(*placement_generation),
            container_id: Some(*container_id),
            key: Some(key.clone()),
            idempotency: None,
        },
        Some(v) => {
            let version = versioned_from_stored(&v);
            let mut ack = ack_for("read", true, Some(version));
            ack.found = true;
            ack.node_id = node.config.load().node_name.clone();
            ack
        }
    };
    serde_json::to_vec(&ack).map_err(|e| e.to_string())
}

/// Install a replica-applied version into the local catalog projection.
///
/// **Replica-apply projection insert, not a client write** (`030` T016). The
/// frame arrived from a coordinator, its durability was decided there, and
/// `apply_on_node` already ran `commit_version` on this node before this is
/// called, so `put_applied`/`delete_applied` are used and never `put` or
/// `put_committed`: a replica must not acknowledge a write it did not decide,
/// and a production catalog would refuse `put` here. `apply_on_node` is the only
/// caller (`update_catalog = true`).
fn note_catalog(node: &Node, version: &VersionedValue) {
    let Ok(key) = std::str::from_utf8(&version.key) else {
        return;
    };
    let Ok(mut catalog) = node.catalog.write() else {
        return;
    };
    if version.tombstone {
        catalog.delete_applied(version.container_id, key);
    } else {
        catalog.put_applied(version.container_id, key, version.value.clone());
    }
}

async fn observe_clock(node: &Node, hlc: &HlcStamp) {
    let cfg = node.config.load();
    let mut local_id = Uuid::new_v5(&Uuid::NAMESPACE_OID, cfg.node_name.as_bytes());
    if let Some(svc) = node.membership.read().await.as_ref() {
        if let Some(id) = svc.node_id() {
            local_id = id;
        }
    }
    node.stats.replication_lag().set_local_node_id(local_id);
    node.stats.replication_lag().observe_hlc(hlc);
    if let Some(clock) = node.domain_clock.read().await.clone() {
        let _ = clock.observe(hlc);
    }
}

fn ack_for(outcome: &str, durable: bool, version: Option<VersionedValue>) -> ReplicaAck {
    match version {
        None => ReplicaAck {
            ok: true,
            durable,
            outcome: outcome.into(),
            error: None,
            found: false,
            op_id: None,
            hlc: None,
            tombstone: false,
            value: Vec::new(),
            node_id: String::new(),
            storage_mode: None,
            domain: None,
            placement_generation: None,
            container_id: None,
            key: None,
            idempotency: None,
        },
        Some(v) => ReplicaAck {
            ok: true,
            durable,
            outcome: outcome.into(),
            error: None,
            found: true,
            op_id: Some(v.op_id),
            hlc: Some(v.hlc),
            tombstone: v.tombstone,
            value: v.value,
            node_id: String::new(),
            storage_mode: Some(v.storage_mode),
            domain: Some(v.domain),
            placement_generation: Some(v.placement_generation),
            container_id: Some(v.container_id),
            key: Some(v.key),
            idempotency: v.idempotency,
        },
    }
}

pub(crate) fn versioned_from_stored(v: &StoredVersion) -> VersionedValue {
    VersionedValue {
        op_id: v.op_id,
        container_id: v.container_id,
        key: v.key.clone(),
        value: v.value.clone(),
        tombstone: v.tombstone,
        hlc: HlcStamp {
            domain_id: v.domain_id.clone(),
            physical_micros: v.physical_micros,
            logical: v.logical,
            node_id: v.node_id,
        },
        storage_mode: v.storage_mode,
        domain: v.domain_id.clone(),
        placement_generation: v.placement_generation,
        idempotency: v.token,
    }
}

fn stored_from_versioned(v: &VersionedValue) -> StoredVersion {
    StoredVersion {
        op_id: v.op_id,
        container_id: v.container_id,
        key: v.key.clone(),
        value: v.value.clone(),
        tombstone: v.tombstone,
        domain_id: v.hlc.domain_id.clone(),
        physical_micros: v.hlc.physical_micros,
        logical: v.hlc.logical,
        node_id: v.hlc.node_id,
        storage_mode: v.storage_mode,
        placement_generation: v.placement_generation,
        token: v.idempotency,
        format_major: spacestorage_storage::version_log::VERSION_LOG_FORMAT_MAJOR,
    }
}
