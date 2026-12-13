//! Leaderless durable quorum for catalog protocol writes.
//!
//! The coordinator runs on the async handler task. It never dials from the
//! synchronous catalog `durable_put` hook.

use std::sync::{Arc, Weak};
use std::time::Duration;

use async_trait::async_trait;
use spacestorage_clocks::HlcStamp;
use spacestorage_clocks::stamp::wall_micros;
use spacestorage_handler_redis::{PersistentMutation, PersistentRead, ReadDecision, WriteQuorum};
use spacestorage_placement::QuorumLevel;
use spacestorage_controlplane::{ClusterOp, ContainerPlacement};
use spacestorage_replication::{
    ApplyError, ApplyOutcome, DurableAccept, QuorumError, ReplicaAck, ReplicaTarget,
    ReplicationApply, ReplicationFrame, VersionedValue, apply_record, coordinate_read_pinned,
    coordinate_write_pinned, dial_replica,
};
use spacestorage_types::container_id_for;
use spacestorage_storage::StoredVersion;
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

/// Redis SET/DEL/GET bridge. Local apply does not update the catalog; the
/// command path does that after the quorum succeeds, with the canonical blob.
pub struct RedisWriteQuorum {
    pub node: Weak<Node>,
}

#[async_trait]
impl WriteQuorum for RedisWriteQuorum {
    async fn replicate(&self, write: PersistentMutation) -> Result<(), String> {
        let Some(node) = self.node.upgrade() else {
            return Err("node dropped".into());
        };
        if node.storage.read().await.is_none() {
            return Ok(());
        }
        let (replicas, domain, generation, node_id) =
            pin_replicas(&node, write.container_id).await?;
        // RF >= 3 writes TWO (2 durable acks), including when Quorum would
        // also be 2 on a three-replica set. ONE stays local on a single node.
        let (level, _) = spacestorage_placement::product_defaults(replicas.len() as u32);
        let hlc = tick_hlc(&node, &domain, node_id).await;
        let op_id = Uuid::now_v7();
        let frame = match write.value {
            Some(value) => ReplicationFrame::Put {
                op_id,
                container_id: write.container_id,
                key: write.key.into_bytes(),
                value,
                hlc,
                storage_mode: StorageModeChoice::Persistent,
                domain: domain.clone(),
                placement_generation: generation,
            },
            None => ReplicationFrame::Delete {
                op_id,
                container_id: write.container_id,
                key: write.key.into_bytes(),
                hlc,
                storage_mode: StorageModeChoice::Persistent,
                domain: domain.clone(),
                placement_generation: generation,
            },
        };
        let secret = node.fabric.join_secret_bytes();
        let timeout = Duration::from_secs(2);
        let weak = Arc::downgrade(&node);
        let read_gen = {
            let weak = Arc::downgrade(&node);
            let container_id = write.container_id;
            move || applied_placement_generation(&weak, container_id)
        };
        coordinate_write_pinned(
            timeout,
            &frame,
            &replicas,
            level,
            &domain,
            generation,
            read_gen,
            move |frame| {
                let weak = weak.clone();
                async move {
                    let node = weak.upgrade().ok_or_else(|| "node dropped".to_string())?;
                    let bytes = apply_on_node(&node, &frame, false).await?;
                    serde_json::from_slice(&bytes).map_err(|e| e.to_string())
                }
            },
            move |target, frame| {
                let secret = secret.clone();
                async move { dial_replica(&target.address, &secret, &frame, timeout).await }
            },
        )
        .await
        .map(|_| ())
        .map_err(quorum_err_string)
    }

    async fn read_key(&self, read: PersistentRead) -> Result<ReadDecision, String> {
        let Some(node) = self.node.upgrade() else {
            return Err("node dropped".into());
        };
        if node.storage.read().await.is_none() {
            return Ok(ReadDecision::Local);
        }
        let (replicas, domain, generation, _) =
            pin_replicas(&node, read.container_id).await?;
        if replicas.len() <= 1 {
            return Ok(ReadDecision::Local);
        }
        let (_, default_read) = spacestorage_placement::product_defaults(replicas.len() as u32);
        let level = match read.consistency.to_ascii_lowercase().as_str() {
            "quorum" => QuorumLevel::Quorum,
            "two" => QuorumLevel::Two,
            "all" => QuorumLevel::All,
            _ => default_read,
        };
        let frame = ReplicationFrame::Read {
            container_id: read.container_id,
            key: read.key.into_bytes(),
            domain: domain.clone(),
            placement_generation: generation,
        };
        let secret = node.fabric.join_secret_bytes();
        let timeout = Duration::from_secs(2);
        let weak = Arc::downgrade(&node);
        let read_gen = {
            let weak = Arc::downgrade(&node);
            let container_id = read.container_id;
            move || applied_placement_generation(&weak, container_id)
        };
        let report = coordinate_read_pinned(
            timeout,
            &frame,
            &replicas,
            level,
            &domain,
            generation,
            read_gen,
            move |frame| {
                let weak = weak.clone();
                async move {
                    let node = weak.upgrade().ok_or_else(|| "node dropped".to_string())?;
                    let bytes = apply_on_node(&node, &frame, false).await?;
                    serde_json::from_slice(&bytes).map_err(|e| e.to_string())
                }
            },
            move |target, frame| {
                let secret = secret.clone();
                async move { dial_replica(&target.address, &secret, &frame, timeout).await }
            },
        )
        .await
        .map_err(quorum_err_string)?;
        Ok(ReadDecision::Value(report.value))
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

pub async fn apply_replication_frame(node: &Arc<Node>, frame: &ReplicationFrame) -> Result<Vec<u8>, String> {
    apply_on_node(node, frame, false).await
}

pub fn install_replication_apply(node: &Arc<Node>, durable: &DurableAccept) {
    durable.set_apply(Arc::new(NodeReplicationApply {
        node: Arc::downgrade(node),
    }));
}

fn quorum_err_string(err: QuorumError) -> String {
    err.to_string()
}

fn applied_placement_generation(node: &std::sync::Weak<Node>, container_id: Uuid) -> u64 {
    let Some(node) = node.upgrade() else {
        return 0;
    };
    let Ok(cp_guard) = node.controlplane.try_read() else {
        return 0;
    };
    let Some(cp) = cp_guard.as_ref() else {
        return 0;
    };
    cp.cluster_snapshot()
        .placements
        .get(&container_id)
        .map(|p| p.generation)
        .unwrap_or(0)
}

async fn pin_replicas(
    node: &Arc<Node>,
    container_id: Uuid,
) -> Result<(Vec<ReplicaTarget>, String, u64, Uuid), String> {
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
        return Err("control plane not open".into());
    };

    let mut snapshot = cp.cluster_snapshot();
    let mut placement = snapshot.placements.get(&container_id).cloned();
    if placement.is_none() {
        let (rf, replicas) = snapshot
            .initial_replica_list(&domain)
            .map_err(|e| e.to_string())?;
        let demo_id = container_id_for("demo", "redis");
        let (namespace, container) = if container_id == demo_id {
            ("demo".to_string(), "redis".to_string())
        } else {
            (
                cfg.cluster.starter_namespace.clone().unwrap_or_else(|| "demo".into()),
                "redis".into(),
            )
        };
        let op = ClusterOp::CommitReplicaList {
            container_id,
            namespace,
            container,
            quorum_domain: domain.clone(),
            replication_factor: rf,
            generation: 1,
            replicas,
        };
        cp.append_cluster_forward(op)
            .await
            .map_err(|e| e.to_string())?;
        snapshot = cp.cluster_snapshot();
        placement = snapshot.placements.get(&container_id).cloned();
    }

    let placement = placement.ok_or_else(|| "placement row missing after commit".to_string())?;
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

async fn tick_hlc(node: &Node, domain: &str, node_id: Uuid) -> HlcStamp {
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

async fn apply_on_node(
    node: &Node,
    frame: &ReplicationFrame,
    update_catalog: bool,
) -> Result<Vec<u8>, String> {
    let Some(engine) = node.storage.read().await.clone() else {
        return Err("storage not open".into());
    };
    if let Some(record) = frame.record() {
        let stored = engine
            .stored_version(record.container_id(), record.key())
            .map(|v| versioned_from_stored(&v));
        let outcome = apply_record(stored.as_ref(), &record).map_err(|err| match err {
            ApplyError::CrossDomain => "cross_domain".to_string(),
        })?;
        let durable_mode = matches!(
            record.storage_mode(),
            StorageModeChoice::Persistent | StorageModeChoice::Hybrid
        );
        let (outcome_name, version, durable) = match outcome {
            ApplyOutcome::Applied(version) => {
                let durable = engine
                    .commit_version(stored_from_versioned(&version))
                    .await
                    .map_err(|e| e.to_string())?;
                if update_catalog {
                    note_catalog(node, &version);
                }
                observe_clock(node, &version.hlc).await;
                ("applied", Some(version), durable)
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
            .and_then(|cp| cp.cluster_snapshot().placements.get(container_id).map(|p| p.generation))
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
        },
    }
}

fn versioned_from_stored(v: &StoredVersion) -> VersionedValue {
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
    }
}
