//! Leader-side drain / rebalance copy workers (`029`).

use crate::Node;
use crate::quorum;
use spacestorage_controlplane::{
    ClusterOp, ContainerPlacement, ContainerPlan, DrainReplicaPhase, RebalanceReplicaPhase,
};
use spacestorage_placement::QuorumLevel;
use spacestorage_replication::{
    InventoryResponse, InventoryRow, QuorumError, ReplicationFrame, coordinate_read_pinned,
    dial_replica, dial_replica_raw,
};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tokio::sync::Notify;
use uuid::Uuid;

static WAKE: OnceLock<Notify> = OnceLock::new();
static ACTIVE: OnceLock<Mutex<HashSet<Uuid>>> = OnceLock::new();

fn wake() -> &'static Notify {
    WAKE.get_or_init(Notify::new)
}

fn active_set() -> &'static Mutex<HashSet<Uuid>> {
    ACTIVE.get_or_init(|| Mutex::new(HashSet::new()))
}

struct ActiveGuard(Uuid);

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        active_set()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.0);
    }
}

pub fn spawn_supervisor(node: Arc<Node>) {
    static STARTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if STARTED
        .compare_exchange(
            false,
            true,
            std::sync::atomic::Ordering::SeqCst,
            std::sync::atomic::Ordering::SeqCst,
        )
        .is_err()
    {
        return;
    }
    tokio::spawn(supervisor_loop(Arc::clone(&node)));
    tokio::spawn(leader_watch_loop(node));
}

async fn leader_watch_loop(node: Arc<Node>) {
    let mut was_leader = false;
    loop {
        let is_leader = node
            .controlplane
            .read()
            .await
            .as_ref()
            .and_then(|cp| cp.cluster_group.try_lock().ok())
            .and_then(|g| g.as_ref().map(|cg| cg.is_leader()))
            .unwrap_or(false);
        if is_leader && !was_leader {
            wake().notify_waiters();
        }
        was_leader = is_leader;
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

pub fn wake_supervisor(_node: Arc<Node>) {
    wake().notify_waiters();
}

async fn supervisor_loop(node: Arc<Node>) {
    loop {
        if let Some(cp) = node.controlplane.read().await.clone() {
            let _ = crate::lifecycle::sync_from_cluster(&node, &cp.cluster_snapshot());
        }
        let _ = reconcile_workers(&node).await;
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_millis(250)) => {}
            _ = wake().notified() => {}
        }
    }
}

async fn reconcile_workers(node: &Arc<Node>) -> Result<(), ()> {
    let cp = node.controlplane.read().await.clone().ok_or(())?;
    let is_leader = cp
        .cluster_group
        .lock()
        .await
        .as_ref()
        .is_some_and(|cg| cg.is_leader());
    if !is_leader {
        return Ok(());
    }
    let snapshot = cp.cluster_snapshot();
    enum WorkerKind {
        DrainCopy,
        RebalanceCopy,
        RebalanceJoined,
    }
    let mut want: HashMap<Uuid, WorkerKind> = HashMap::new();
    for (cid, plan) in &snapshot.plans {
        match plan {
            ContainerPlan::Drain {
                replica_phase: DrainReplicaPhase::Copying,
                ..
            } => {
                want.insert(*cid, WorkerKind::DrainCopy);
            }
            ContainerPlan::Rebalance {
                replica_phase: RebalanceReplicaPhase::Copying,
                ..
            } => {
                want.insert(*cid, WorkerKind::RebalanceCopy);
            }
            ContainerPlan::Rebalance {
                replica_phase: RebalanceReplicaPhase::Joined,
                ..
            } => {
                want.insert(*cid, WorkerKind::RebalanceJoined);
            }
            _ => {}
        }
    }
    let mut running = active_set().lock().unwrap_or_else(|e| e.into_inner());
    running.retain(|cid| want.contains_key(cid));
    for (cid, kind) in want {
        if running.contains(&cid) {
            continue;
        }
        running.insert(cid);
        let node = Arc::clone(node);
        tokio::spawn(async move {
            let _guard = ActiveGuard(cid);
            match kind {
                WorkerKind::DrainCopy => run_drain_worker(&node, cid).await,
                WorkerKind::RebalanceCopy => run_rebalance_copy_worker(&node, cid).await,
                WorkerKind::RebalanceJoined => run_rebalance_joined_worker(&node, cid).await,
            }
        });
    }
    Ok(())
}

async fn run_drain_worker(node: &Arc<Node>, container_id: Uuid) {
    loop {
        let cp = match node.controlplane.read().await.clone() {
            Some(cp) => cp,
            None => return,
        };
        if !cp
            .cluster_group
            .lock()
            .await
            .as_ref()
            .is_some_and(|g| g.is_leader())
        {
            return;
        }
        let snapshot = cp.cluster_snapshot();
        let Some(placement) = snapshot.placements.get(&container_id).cloned() else {
            return;
        };
        let Some(ContainerPlan::Drain {
            member_id,
            replica_phase: DrainReplicaPhase::Copying,
            ..
        }) = snapshot.plans.get(&container_id).cloned()
        else {
            return;
        };
        let keys_worked = match drain_copy_pass(node, &snapshot, &placement, member_id).await {
            Ok(n) => n,
            Err(_) => {
                tokio::time::sleep(Duration::from_millis(500)).await;
                continue;
            }
        };
        if keys_worked == 0 {
            let rows = match fetch_member_inventory(node, &snapshot, member_id, &placement).await {
                Ok(rows) => rows,
                Err(_) => {
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    continue;
                }
            };
            let op = ClusterOp::UpsertPlan {
                container_id,
                plan: ContainerPlan::Drain {
                    member_id,
                    replica_phase: DrainReplicaPhase::Complete,
                    keys_total: rows.len() as u64,
                    keys_copied: rows.len() as u64,
                },
            };
            let _ = cp.append_cluster(op).await;
            return;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

async fn run_rebalance_copy_worker(node: &Arc<Node>, container_id: Uuid) {
    loop {
        let cp = match node.controlplane.read().await.clone() {
            Some(cp) => cp,
            None => return,
        };
        if !cp
            .cluster_group
            .lock()
            .await
            .as_ref()
            .is_some_and(|g| g.is_leader())
        {
            return;
        }
        let snapshot = cp.cluster_snapshot();
        let Some(placement) = snapshot.placements.get(&container_id).cloned() else {
            return;
        };
        let Some(ContainerPlan::Rebalance {
            target,
            replica_phase: RebalanceReplicaPhase::Copying,
            leaver,
            ..
        }) = snapshot.plans.get(&container_id).cloned()
        else {
            return;
        };
        let entering: BTreeSet<Uuid> = target.difference(&placement.replicas).cloned().collect();
        let keys_worked = match rebalance_copy_pass(node, &snapshot, &placement, &entering).await {
            Ok(n) => n,
            Err(_) => {
                tokio::time::sleep(Duration::from_millis(500)).await;
                continue;
            }
        };
        if keys_worked == 0 {
            let rows = match union_inventories(node, &snapshot, &placement).await {
                Ok(rows) => rows,
                Err(_) => {
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    continue;
                }
            };
            let op = ClusterOp::UpsertPlan {
                container_id,
                plan: ContainerPlan::Rebalance {
                    target: target.clone(),
                    replica_phase: RebalanceReplicaPhase::Joined,
                    leaver: leaver
                        .or_else(|| placement.replicas.difference(&target).next().copied()),
                    keys_total: rows.len() as u64,
                    keys_copied: rows.len() as u64,
                },
            };
            match cp.append_cluster(op).await {
                Ok(_) => return,
                Err(_) => {
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    continue;
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

async fn run_rebalance_joined_worker(node: &Arc<Node>, container_id: Uuid) {
    let mut clean_passes = 0u32;
    loop {
        let cp = match node.controlplane.read().await.clone() {
            Some(cp) => cp,
            None => return,
        };
        if !cp
            .cluster_group
            .lock()
            .await
            .as_ref()
            .is_some_and(|g| g.is_leader())
        {
            return;
        }
        let snapshot = cp.cluster_snapshot();
        let Some(placement) = snapshot.placements.get(&container_id).cloned() else {
            return;
        };
        let Some(ContainerPlan::Rebalance {
            target,
            replica_phase: RebalanceReplicaPhase::Joined,
            leaver,
            ..
        }) = snapshot.plans.get(&container_id).cloned()
        else {
            return;
        };
        let leaver = leaver.or_else(|| placement.replicas.difference(&target).next().copied());
        let Some(leaver) = leaver else {
            tokio::time::sleep(Duration::from_millis(500)).await;
            continue;
        };
        let keys_worked =
            match rebalance_retire_pass(node, &snapshot, &placement, leaver, &target).await {
                Ok(n) => n,
                Err(error) => {
                    tracing::debug!(
                        %container_id,
                        %leaver,
                        %error,
                        "rebalance retire pass failed; retrying"
                    );
                    clean_passes = 0;
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    continue;
                }
            };
        if keys_worked == 0 {
            clean_passes = clean_passes.saturating_add(1);
        } else {
            clean_passes = 0;
        }
        if clean_passes >= 1 {
            let placement = cp
                .cluster_snapshot()
                .placements
                .get(&container_id)
                .cloned()
                .unwrap_or(placement);
            let generation = placement.generation + 1;
            let op = ClusterOp::CommitRemoval {
                container_id,
                generation,
                proposed: target.clone(),
                rebalance_retire: true,
            };
            match cp.append_cluster(op).await {
                Ok(index) => {
                    let applied = cp.cluster_snapshot().plans.get(&container_id).is_none();
                    if applied {
                        scrub_container_if_retired(node, container_id).await;
                        return;
                    }
                    tracing::warn!(
                        %container_id,
                        %leaver,
                        index,
                        "rebalance retire commit applied without clearing plan"
                    );
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    continue;
                }
                Err(error) => {
                    tracing::debug!(
                        %container_id,
                        %leaver,
                        %error,
                        "rebalance retire commit failed; retrying"
                    );
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    continue;
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

async fn rebalance_copy_pass(
    node: &Arc<Node>,
    snapshot: &spacestorage_controlplane::ClusterState,
    placement: &ContainerPlacement,
    entering: &BTreeSet<Uuid>,
) -> Result<u32, String> {
    if entering.is_empty() {
        return Ok(0);
    }
    let keys = union_inventories(node, snapshot, placement).await?;
    if keys.is_empty() {
        return Ok(0);
    }
    let (local_id, local_name, local_addr) = quorum::local_replication_identity(node).await;
    let targets = quorum::replica_targets_for_placement(
        snapshot,
        placement,
        local_id,
        &local_name,
        &local_addr,
        &placement.quorum_domain,
    );
    let secret = node.fabric.join_secret_bytes();
    let timeout = Duration::from_secs(2);
    let weak = Arc::downgrade(node);
    let mut keys_needing_work = 0u32;
    for row in keys {
        if !plan_still_copying(node, placement.container_id).await {
            return Err("plan cleared".into());
        }
        let frame = match quorum_read_frame(
            node,
            placement,
            &targets,
            &row.key,
            local_id,
            &local_name,
            &local_addr,
            &weak,
            &secret,
            timeout,
        )
        .await?
        {
            Some(f) => stamp_generation(f, placement.generation),
            None => continue,
        };
        let mut key_fully_durable = true;
        for target_id in entering {
            let durable = if *target_id == local_id {
                forward_local(node, &frame, Some("rebalance")).await?
            } else if let Some(target) =
                replica_target(snapshot, *target_id, &placement.quorum_domain)
            {
                forward_remote(
                    node,
                    &target.address,
                    &secret,
                    &frame,
                    timeout,
                    Some("rebalance"),
                )
                .await?
            } else {
                return Err("no replication address".into());
            };
            if !durable {
                key_fully_durable = false;
            }
        }
        if !key_fully_durable {
            keys_needing_work += 1;
        }
    }
    Ok(keys_needing_work)
}

async fn rebalance_retire_pass(
    node: &Arc<Node>,
    snapshot: &spacestorage_controlplane::ClusterState,
    placement: &ContainerPlacement,
    leaver: Uuid,
    remainder: &BTreeSet<Uuid>,
) -> Result<u32, String> {
    let rows = fetch_member_inventory(node, snapshot, leaver, placement).await?;
    copy_rows_to_remainder(node, snapshot, placement, &rows, remainder, "rebalance").await
}

async fn union_inventories(
    node: &Arc<Node>,
    snapshot: &spacestorage_controlplane::ClusterState,
    placement: &ContainerPlacement,
) -> Result<Vec<InventoryRow>, String> {
    let mut by_key: HashMap<Vec<u8>, InventoryRow> = HashMap::new();
    for member_id in &placement.replicas {
        let rows = fetch_member_inventory(node, snapshot, *member_id, placement).await?;
        for row in rows {
            by_key.entry(row.key.clone()).or_insert(row);
        }
    }
    Ok(by_key.into_values().collect())
}

async fn quorum_read_frame(
    node: &Arc<Node>,
    placement: &ContainerPlacement,
    targets: &[spacestorage_replication::ReplicaTarget],
    key: &[u8],
    local_id: Uuid,
    local_name: &str,
    local_addr: &str,
    weak: &std::sync::Weak<Node>,
    secret: &[u8],
    timeout: Duration,
) -> Result<Option<ReplicationFrame>, String> {
    let generation = placement.generation;
    let frame = ReplicationFrame::Read {
        container_id: placement.container_id,
        key: key.to_vec(),
        domain: placement.quorum_domain.clone(),
        placement_generation: generation,
    };
    let container_id = placement.container_id;
    let read_gen = {
        let weak = weak.clone();
        move || applied_generation(&weak, container_id)
    };
    let weak_apply = weak.clone();
    let weak_dial = weak.clone();
    let local_name = local_name.to_string();
    let local_addr = local_addr.to_string();
    let domain = placement.quorum_domain.clone();
    let pinned_in_domain = targets
        .iter()
        .filter(|t| t.pinned && t.domain == domain)
        .count() as u32;
    let required = QuorumLevel::Quorum.required_acks(pinned_in_domain);
    let report = coordinate_read_pinned(
        timeout,
        &frame,
        targets,
        QuorumLevel::Quorum,
        required,
        &domain,
        generation,
        read_gen,
        move |frame| {
            let weak = weak_apply.clone();
            async move {
                let node = weak.upgrade().ok_or_else(|| "node dropped".to_string())?;
                let bytes = quorum::apply_replication_frame(&node, &frame).await?;
                serde_json::from_slice(&bytes).map_err(|e| e.to_string())
            }
        },
        move |target, frame| {
            let secret = secret.to_vec();
            let weak = weak_dial.clone();
            let local_id = local_id;
            let local_name = local_name.clone();
            let local_addr = local_addr.clone();
            async move {
                if target.local {
                    let node = weak.upgrade().ok_or_else(|| "node dropped".to_string())?;
                    let bytes = quorum::apply_replication_frame(&node, &frame).await?;
                    serde_json::from_slice(&bytes).map_err(|e| e.to_string())
                } else {
                    dial_replica(&target.address, &secret, &frame, timeout).await
                }
            }
        },
    )
    .await
    .map_err(|e| match e {
        QuorumError::GenerationChanged => "placement_generation_changed".into(),
        other => other.to_string(),
    })?;
    Ok(report.winner_frame)
}

async fn plan_still_copying(node: &Arc<Node>, container_id: Uuid) -> bool {
    let Some(cp) = node.controlplane.read().await.clone() else {
        return false;
    };
    let snapshot = cp.cluster_snapshot();
    matches!(
        snapshot.plans.get(&container_id),
        Some(ContainerPlan::Rebalance {
            replica_phase: RebalanceReplicaPhase::Copying,
            ..
        }) | Some(ContainerPlan::Drain {
            replica_phase: DrainReplicaPhase::Copying,
            ..
        })
    )
}

fn applied_generation(weak: &std::sync::Weak<Node>, container_id: Uuid) -> u64 {
    let Some(node) = weak.upgrade() else {
        return 0;
    };
    let read = || {
        node.controlplane
            .blocking_read()
            .as_ref()
            .map(|c| c.cluster_snapshot())
    };
    let snapshot = if tokio::runtime::Handle::try_current().is_ok() {
        tokio::task::block_in_place(read)
    } else {
        read()
    };
    snapshot
        .and_then(|s| s.placements.get(&container_id).map(|p| p.generation))
        .unwrap_or(u64::MAX)
}

async fn drain_copy_pass(
    node: &Arc<Node>,
    snapshot: &spacestorage_controlplane::ClusterState,
    placement: &spacestorage_controlplane::ContainerPlacement,
    draining: Uuid,
) -> Result<u32, String> {
    let remainder: BTreeSet<Uuid> = placement
        .replicas
        .iter()
        .copied()
        .filter(|id| *id != draining)
        .collect();
    let rows = fetch_member_inventory(node, snapshot, draining, placement).await?;
    copy_rows_to_remainder(node, snapshot, placement, &rows, &remainder, "drain").await
}

async fn copy_rows_to_remainder(
    node: &Arc<Node>,
    snapshot: &spacestorage_controlplane::ClusterState,
    placement: &spacestorage_controlplane::ContainerPlacement,
    rows: &[InventoryRow],
    remainder: &BTreeSet<Uuid>,
    copy_op: &'static str,
) -> Result<u32, String> {
    if rows.is_empty() {
        return Ok(0);
    }
    let secret = node.fabric.join_secret_bytes();
    let timeout = Duration::from_secs(2);
    let local_id = node_id(node).await;
    let mut keys_needing_work = 0u32;
    for row in rows {
        let frame = match row_to_frame(placement.container_id, placement.generation, row) {
            Ok(f) => f,
            Err(_) => continue,
        };
        let mut key_fully_durable = true;
        for target_id in remainder {
            let durable = if *target_id == local_id {
                forward_local(node, &frame, Some(copy_op)).await?
            } else if let Some(target) =
                replica_target(snapshot, *target_id, &placement.quorum_domain)
            {
                forward_remote(
                    node,
                    &target.address,
                    &secret,
                    &frame,
                    timeout,
                    Some(copy_op),
                )
                .await?
            } else {
                return Err("no replication address".into());
            };
            if !durable {
                key_fully_durable = false;
            }
        }
        if !key_fully_durable {
            keys_needing_work += 1;
        }
    }
    Ok(keys_needing_work)
}

fn record_copy_key(node: &Arc<Node>, op: &str, result: &str) {
    use spacestorage_observability::{LabelSet, help_for};
    let mut labels = LabelSet::new();
    let _ = labels.insert("op", op);
    let _ = labels.insert("result", result);
    node.metrics.registry().inc(
        "spacestorage_placement_copy_keys_total",
        labels,
        help_for("spacestorage_placement_copy_keys_total"),
        1,
    );
}

fn durable_copy_ack(outcome: &str) -> bool {
    matches!(outcome, "applied" | "duplicate" | "stale")
}

fn record_ack(node: &Arc<Node>, op: Option<&str>, outcome: &str) {
    let Some(op) = op else {
        return;
    };
    match outcome {
        "applied" => record_copy_key(node, op, "applied"),
        "duplicate" | "stale" => record_copy_key(node, op, "duplicate"),
        _ => {}
    }
}

async fn forward_local(
    node: &Arc<Node>,
    frame: &ReplicationFrame,
    copy_op: Option<&str>,
) -> Result<bool, String> {
    let bytes = quorum::apply_replication_frame(node, frame)
        .await
        .map_err(|e| e.to_string())?;
    let ack: spacestorage_replication::ReplicaAck =
        serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
    record_ack(node, copy_op, &ack.outcome);
    let durable = durable_copy_ack(&ack.outcome);
    if !durable {
        tracing::debug!(
            op = copy_op.unwrap_or("copy"),
            outcome = %ack.outcome,
            error = ?ack.error,
            "local copy ack not durable; retrying"
        );
    }
    Ok(durable)
}

async fn forward_remote(
    node: &Arc<Node>,
    addr: &str,
    secret: &[u8],
    frame: &ReplicationFrame,
    timeout: Duration,
    copy_op: Option<&str>,
) -> Result<bool, String> {
    let ack = dial_replica(addr, secret, frame, timeout)
        .await
        .map_err(|e| e.to_string())?;
    record_ack(node, copy_op, &ack.outcome);
    let durable = durable_copy_ack(&ack.outcome);
    if !durable {
        tracing::debug!(
            op = copy_op.unwrap_or("copy"),
            addr = %addr,
            outcome = %ack.outcome,
            error = ?ack.error,
            "remote copy ack not durable; retrying"
        );
    }
    Ok(durable)
}

pub(crate) async fn fetch_member_inventory(
    node: &Arc<Node>,
    snapshot: &spacestorage_controlplane::ClusterState,
    member_id: Uuid,
    placement: &spacestorage_controlplane::ContainerPlacement,
) -> Result<Vec<InventoryRow>, String> {
    let frame = ReplicationFrame::Inventory {
        container_id: placement.container_id,
        domain: placement.quorum_domain.clone(),
        placement_generation: placement.generation,
    };
    let local_id = node_id(node).await;
    let body = if member_id == local_id {
        quorum::apply_replication_frame(node, &frame).await?
    } else {
        let target = replica_target(snapshot, member_id, &placement.quorum_domain)
            .ok_or("no replication address")?;
        let secret = node.fabric.join_secret_bytes();
        dial_replica_raw(&target.address, &secret, &frame, Duration::from_secs(2)).await?
    };
    let resp: InventoryResponse = serde_json::from_slice(&body).map_err(|e| e.to_string())?;
    if resp.error.as_deref() == Some("placement_generation_changed") {
        return Err("placement_generation_changed".into());
    }
    if !resp.ok {
        return Err(resp.error.unwrap_or_else(|| "inventory failed".into()));
    }
    Ok(resp.rows)
}

fn row_to_frame(
    container_id: Uuid,
    generation: u64,
    row: &InventoryRow,
) -> Result<ReplicationFrame, String> {
    if row.tombstone {
        Ok(ReplicationFrame::Delete {
            op_id: row.op_id,
            container_id,
            key: row.key.clone(),
            hlc: row.hlc.clone(),
            storage_mode: row.storage_mode,
            domain: row.domain.clone(),
            placement_generation: generation,
            idempotency: None,
            expected: None,
        })
    } else {
        Ok(ReplicationFrame::Put {
            op_id: row.op_id,
            container_id,
            key: row.key.clone(),
            value: row.value.clone(),
            hlc: row.hlc.clone(),
            storage_mode: row.storage_mode,
            domain: row.domain.clone(),
            placement_generation: generation,
            idempotency: None,
            expected: None,
        })
    }
}

/// Re-stamp a row copied by a drain/rebalance plan under the plan's current
/// placement generation. The copy is authorized by the live plan; a stale
/// client frame must still be refused by `apply_on_node` (INV-001).
fn stamp_generation(frame: ReplicationFrame, generation: u64) -> ReplicationFrame {
    match frame {
        ReplicationFrame::Put {
            op_id,
            container_id,
            key,
            value,
            hlc,
            storage_mode,
            domain,
            idempotency,
            expected,
            ..
        } => ReplicationFrame::Put {
            op_id,
            container_id,
            key,
            value,
            hlc,
            storage_mode,
            domain,
            placement_generation: generation,
            idempotency,
            expected,
        },
        ReplicationFrame::Delete {
            op_id,
            container_id,
            key,
            hlc,
            storage_mode,
            domain,
            idempotency,
            expected,
            ..
        } => ReplicationFrame::Delete {
            op_id,
            container_id,
            key,
            hlc,
            storage_mode,
            domain,
            placement_generation: generation,
            idempotency,
            expected,
        },
        other => other,
    }
}

fn replica_target(
    snapshot: &spacestorage_controlplane::ClusterState,
    member_id: Uuid,
    default_domain: &str,
) -> Option<spacestorage_replication::ReplicaTarget> {
    let member = snapshot.members.get(&member_id)?;
    let address = member.labels.get("replication_address")?.clone();
    if address.is_empty() {
        return None;
    }
    let domain = member
        .labels
        .get("quorum_domain")
        .cloned()
        .unwrap_or_else(|| default_domain.to_string());
    let memory = member
        .labels
        .get("storage_mode")
        .is_some_and(|m| m.eq_ignore_ascii_case("memory"));
    Some(spacestorage_replication::ReplicaTarget {
        node_id: member_id.to_string(),
        address,
        local: false,
        admitted: matches!(
            member.status,
            spacestorage_controlplane::MemberStatus::Ready
                | spacestorage_controlplane::MemberStatus::Draining
        ),
        domain,
        pinned: true,
        durable_eligible: !memory,
    })
}

async fn node_id(node: &Arc<Node>) -> Uuid {
    if let Some(svc) = node.membership.read().await.as_ref() {
        if let Some(id) = svc.node_id() {
            return id;
        }
    }
    Uuid::new_v5(
        &Uuid::NAMESPACE_OID,
        node.config.load().node_name.as_bytes(),
    )
}

pub async fn scrub_container_if_retired(node: &Arc<Node>, container_id: Uuid) {
    let local_id = node_id(node).await;
    let cp = match node.controlplane.read().await.clone() {
        Some(cp) => cp,
        None => return,
    };
    let snapshot = cp.cluster_snapshot();
    let Some(placement) = snapshot.placements.get(&container_id) else {
        return;
    };
    if placement.replicas.contains(&local_id) {
        return;
    }
    let storage = node.storage.read().await;
    let Some(engine) = storage.as_ref() else {
        return;
    };
    let rows = engine.inventory_for_container(container_id);
    if rows.is_empty() {
        return;
    }
    let (local_name, local_addr) = {
        let cfg = node.config.load();
        let local_addr = cfg
            .entrypoints
            .iter()
            .find(|ep| ep.handler == "replication")
            .map(|ep| format!("{}:{}", ep.address, ep.port))
            .unwrap_or_default();
        (cfg.node_name.clone(), local_addr)
    };
    let targets = quorum::replica_targets_for_placement(
        &snapshot,
        placement,
        local_id,
        &local_name,
        &local_addr,
        &placement.quorum_domain,
    );
    let secret = node.fabric.join_secret_bytes();
    let timeout = Duration::from_secs(2);
    let weak = Arc::downgrade(node);
    for row in rows {
        let read = quorum_read_frame(
            node,
            placement,
            &targets,
            &row.key,
            local_id,
            &local_name,
            &local_addr,
            &weak,
            &secret,
            timeout,
        )
        .await;
        if let Ok(Some(frame)) = read {
            let dominated = match &frame {
                ReplicationFrame::Put { hlc, .. } | ReplicationFrame::Delete { hlc, .. } => {
                    (hlc.physical_micros, hlc.logical, hlc.node_id)
                        >= (row.physical_micros, row.logical, row.node_id)
                }
                _ => false,
            };
            if dominated {
                engine.drop_local_version_if_present(container_id, &row.key);
            }
        }
    }
}
