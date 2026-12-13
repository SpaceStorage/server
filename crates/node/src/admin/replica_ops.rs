//! Replica drain / replica-set admin ops (`029`).

use crate::replica_plan;
use crate::Node;
use spacestorage_admin_proto::ErrorBody;
use spacestorage_controlplane::{
    ClusterOp, ContainerPlan, DrainReplicaPhase, RebalanceReplicaPhase,
};
use spacestorage_placement::{propose_replica_set_change, propose_replica_set_removal};
use spacestorage_types::container_id_for;
use std::collections::BTreeSet;
use std::sync::Arc;
use uuid::Uuid;

pub async fn replica_set(
    node: &Arc<Node>,
    namespace: String,
    container: String,
) -> Result<serde_json::Value, ErrorBody> {
    let status = replica_status(node, &namespace, &container).await?;
    Ok(status)
}

pub async fn replica_drain_status(
    node: &Arc<Node>,
    namespace: String,
    container: String,
) -> Result<serde_json::Value, ErrorBody> {
    replica_status(node, &namespace, &container).await
}

pub async fn replica_drain(
    node: &Arc<Node>,
    namespace: String,
    container: String,
    node_id: Uuid,
) -> Result<serde_json::Value, ErrorBody> {
    let container_id = resolve_container(node, &namespace, &container).await?;
    let cp = super::require_cp(node).await?;
    let snapshot = cp.cluster_snapshot();
    let placement = snapshot
        .placements
        .get(&container_id)
        .ok_or(not_found())?;
    if snapshot.plans.contains_key(&container_id) {
        return Err(plan_conflict(&snapshot.plans[&container_id]));
    }
    if !placement.replicas.contains(&node_id) {
        return Err(ErrorBody {
            code: "invalid_argument".into(),
            message: "member not in replica list".into(),
            details: serde_json::json!({ "container_id": container_id }),
        });
    }
    let op = ClusterOp::UpsertPlan {
        container_id,
        plan: ContainerPlan::Drain {
            member_id: node_id,
            replica_phase: DrainReplicaPhase::Copying,
            keys_total: 0,
            keys_copied: 0,
        },
    };
    cp.append_cluster(op).await.map_err(cp_replica_err)?;
    replica_plan::wake_supervisor(Arc::clone(node));
    replica_status(node, &namespace, &container).await
}

pub async fn replica_drain_member(
    node: &Arc<Node>,
    node_id: Uuid,
) -> Result<serde_json::Value, ErrorBody> {
    let cp = super::require_cp(node).await?;
    let snapshot = cp.cluster_snapshot();
    let mut targets: Vec<Uuid> = Vec::new();
    for (cid, placement) in &snapshot.placements {
        if placement.replicas.contains(&node_id) {
            if snapshot.plans.contains_key(cid) {
                return Err(plan_conflict(snapshot.plans.get(cid).unwrap()));
            }
            targets.push(*cid);
        }
    }
    if targets.is_empty() {
        return Ok(serde_json::json!({ "node_id": node_id, "containers": [] }));
    }
    for cid in &targets {
        let placement = snapshot.placements.get(cid).unwrap();
        let op = ClusterOp::UpsertPlan {
            container_id: *cid,
            plan: ContainerPlan::Drain {
                member_id: node_id,
                replica_phase: DrainReplicaPhase::Copying,
                keys_total: 0,
                keys_copied: 0,
            },
        };
        cp.append_cluster(op).await.map_err(cp_replica_err)?;
        let _ = placement;
    }
    replica_plan::wake_supervisor(Arc::clone(node));
    let snapshot = cp.cluster_snapshot();
    let mut containers = Vec::new();
    for cid in targets {
        let p = snapshot.placements.get(&cid).unwrap();
        containers.push(replica_status(node, &p.namespace, &p.container).await?);
    }
    Ok(serde_json::json!({ "node_id": node_id, "containers": containers }))
}

pub async fn replica_undrain(
    node: &Arc<Node>,
    namespace: String,
    container: String,
    node_id: Uuid,
) -> Result<serde_json::Value, ErrorBody> {
    let container_id = resolve_container(node, &namespace, &container).await?;
    let cp = super::require_cp(node).await?;
    let snapshot = cp.cluster_snapshot();
    let placement = snapshot
        .placements
        .get(&container_id)
        .ok_or(not_found())?;
    if !placement.replicas.contains(&node_id) {
        return Err(ErrorBody {
            code: "replica_undrain_refused".into(),
            message: "replica_undrain_refused".into(),
            details: serde_json::json!({ "container_id": container_id }),
        });
    }
    let Some(ContainerPlan::Drain { member_id, .. }) = snapshot.plans.get(&container_id) else {
        return replica_status(node, &namespace, &container).await;
    };
    if *member_id != node_id {
        return replica_status(node, &namespace, &container).await;
    }
    cp.append_cluster(ClusterOp::ClearPlan { container_id })
        .await
        .map_err(cp_replica_err)?;
    replica_plan::wake_supervisor(Arc::clone(node));
    replica_status(node, &namespace, &container).await
}

pub async fn replica_set_change(
    node: &Arc<Node>,
    namespace: String,
    container: String,
    replicas: Vec<Uuid>,
) -> Result<serde_json::Value, ErrorBody> {
    let container_id = resolve_container(node, &namespace, &container).await?;
    let cp = super::require_cp(node).await?;
    let snapshot = cp.cluster_snapshot();
    let placement = snapshot
        .placements
        .get(&container_id)
        .ok_or(not_found())?;
    let proposed: BTreeSet<Uuid> = replicas.into_iter().collect();
    if proposed.len() != proposed.iter().count() {
        return Err(ErrorBody {
            code: "invalid_argument".into(),
            message: "duplicate replica ids".into(),
            details: serde_json::json!({}),
        });
    }
    let current_strings: BTreeSet<String> = placement
        .replicas
        .iter()
        .map(|id| id.to_string())
        .collect();
    let proposed_strings: BTreeSet<String> =
        proposed.iter().map(|id| id.to_string()).collect();
    if current_strings == proposed_strings {
        return replica_status(node, &namespace, &container).await;
    }
    if propose_replica_set_change(&current_strings, &proposed_strings).is_ok() {
        let generation = placement.generation + 1;
        let op = ClusterOp::CommitReplicaList {
            container_id,
            namespace: placement.namespace.clone(),
            container: placement.container.clone(),
            quorum_domain: placement.quorum_domain.clone(),
            replication_factor: placement.replication_factor,
            generation,
            replicas: proposed,
        };
        cp.append_cluster(op).await.map_err(cp_replica_err)?;
        return replica_status(node, &namespace, &container).await;
    }
    let mut completed = BTreeSet::new();
    if let Some(ContainerPlan::Drain {
        member_id,
        replica_phase: DrainReplicaPhase::Complete,
        ..
    }) = snapshot.plans.get(&container_id)
    {
        completed.insert(*member_id);
    }
    if propose_replica_set_removal(&placement.replicas, &proposed, &completed).is_err() {
        return Err(ErrorBody {
            code: "replica_drain_required".into(),
            message: "replica_drain_required".into(),
            details: serde_json::json!({ "container_id": container_id }),
        });
    }
    let generation = placement.generation + 1;
    let op = ClusterOp::CommitRemoval {
        container_id,
        generation,
        proposed,
        rebalance_retire: false,
    };
    cp.append_cluster(op).await.map_err(cp_replica_err)?;
    replica_plan::scrub_container_if_retired(node, container_id).await;
    replica_status(node, &namespace, &container).await
}

pub async fn replica_rebalance(
    node: &Arc<Node>,
    namespace: String,
    container: String,
    target: Vec<Uuid>,
) -> Result<serde_json::Value, ErrorBody> {
    let container_id = resolve_container(node, &namespace, &container).await?;
    let cp = super::require_cp(node).await?;
    let snapshot = cp.cluster_snapshot();
    let placement = snapshot
        .placements
        .get(&container_id)
        .ok_or(not_found())?;
    if snapshot.plans.contains_key(&container_id) {
        return Err(plan_conflict(snapshot.plans.get(&container_id).unwrap()));
    }
    let target_set: BTreeSet<Uuid> = target.into_iter().collect();
    if target_set.len() != placement.replication_factor as usize {
        return Err(placement_unsatisfiable("target size must equal replication_factor"));
    }
    let current = &placement.replicas;
    let leavers: BTreeSet<Uuid> = current.difference(&target_set).cloned().collect();
    let enterers: BTreeSet<Uuid> = target_set.difference(current).cloned().collect();
    if leavers.len() != 1 || enterers.len() != 1 {
        return Err(placement_unsatisfiable(
            "rebalance requires exactly one leaver and one entering member",
        ));
    }
    let leaver = *leavers.iter().next().unwrap();
    let reserved = snapshot.replicas_reserved_by_plans();
    for id in &target_set {
        if reserved.contains(id) {
            return Err(placement_unsatisfiable("target member reserved by another plan"));
        }
        if !snapshot
            .eligible_durable_members(&placement.quorum_domain)
            .iter()
            .any(|e| e == id)
        {
            return Err(placement_unsatisfiable("target member not eligible"));
        }
    }
    let op = ClusterOp::UpsertPlan {
        container_id,
        plan: ContainerPlan::Rebalance {
            target: target_set,
            replica_phase: RebalanceReplicaPhase::Copying,
            leaver: Some(leaver),
            keys_total: 0,
            keys_copied: 0,
        },
    };
    cp.append_cluster(op).await.map_err(cp_replica_err)?;
    replica_plan::wake_supervisor(Arc::clone(node));
    replica_status(node, &namespace, &container).await
}

pub async fn replica_rebalance_cancel(
    node: &Arc<Node>,
    namespace: String,
    container: String,
) -> Result<serde_json::Value, ErrorBody> {
    let container_id = resolve_container(node, &namespace, &container).await?;
    let cp = super::require_cp(node).await?;
    let snapshot = cp.cluster_snapshot();
    let Some(ContainerPlan::Rebalance { .. }) = snapshot.plans.get(&container_id) else {
        return replica_status(node, &namespace, &container).await;
    };
    cp.append_cluster(ClusterOp::ClearPlan { container_id })
        .await
        .map_err(cp_replica_err)?;
    replica_plan::wake_supervisor(Arc::clone(node));
    replica_status(node, &namespace, &container).await
}

async fn replica_status(
    node: &Arc<Node>,
    namespace: &str,
    container: &str,
) -> Result<serde_json::Value, ErrorBody> {
    let container_id = resolve_container(node, namespace, container).await?;
    let cp = super::require_cp(node).await?;
    let snapshot = cp.cluster_snapshot();
    let Some(placement) = snapshot.placements.get(&container_id) else {
        return Err(not_found());
    };
    let plan = snapshot.plans.get(&container_id).map(plan_json);
    let replicas: Vec<String> = placement
        .replicas
        .iter()
        .map(|id| id.to_string())
        .collect();
    Ok(serde_json::json!({
        "namespace": placement.namespace,
        "container": placement.container,
        "container_id": container_id.to_string(),
        "quorum_domain": placement.quorum_domain,
        "replication_factor": placement.replication_factor,
        "generation": placement.generation,
        "replicas": replicas,
        "plan": plan,
    }))
}

fn plan_json(plan: &ContainerPlan) -> serde_json::Value {
    match plan {
        ContainerPlan::Drain {
            member_id,
            replica_phase,
            keys_total,
            keys_copied,
        } => serde_json::json!({
            "kind": "drain",
            "member_id": member_id.to_string(),
            "replica_phase": phase_name_drain(*replica_phase),
            "keys_total": keys_total,
            "keys_copied": keys_copied,
        }),
        ContainerPlan::Rebalance {
            target,
            replica_phase,
            leaver,
            keys_total,
            keys_copied,
        } => {
            let target: Vec<_> = target.iter().map(|id| id.to_string()).collect();
            serde_json::json!({
                "kind": "rebalance",
                "target": target,
                "replica_phase": phase_name_rebalance(*replica_phase),
                "leaver": leaver.map(|id| id.to_string()),
                "keys_total": keys_total,
                "keys_copied": keys_copied,
            })
        }
    }
}

fn phase_name_drain(p: DrainReplicaPhase) -> &'static str {
    match p {
        DrainReplicaPhase::Copying => "copying",
        DrainReplicaPhase::Complete => "complete",
    }
}

fn phase_name_rebalance(p: spacestorage_controlplane::RebalanceReplicaPhase) -> &'static str {
    match p {
        spacestorage_controlplane::RebalanceReplicaPhase::Copying => "copying",
        spacestorage_controlplane::RebalanceReplicaPhase::Joined => "joined",
    }
}

async fn resolve_container(
    node: &Arc<Node>,
    namespace: &str,
    container: &str,
) -> Result<Uuid, ErrorBody> {
    let cp = super::require_cp(node).await?;
    if cp.tenancy_namespace_by_name(namespace).is_none() {
        return Err(not_found());
    }
    Ok(container_id_for(namespace, container))
}

fn not_found() -> ErrorBody {
    ErrorBody {
        code: "not_found".into(),
        message: "not_found".into(),
        details: serde_json::json!({}),
    }
}

fn placement_unsatisfiable(message: &str) -> ErrorBody {
    ErrorBody {
        code: "PlacementUnsatisfiable".into(),
        message: message.into(),
        details: serde_json::json!({}),
    }
}

fn plan_conflict(plan: &ContainerPlan) -> ErrorBody {
    let active = match plan {
        ContainerPlan::Drain { .. } => "drain",
        ContainerPlan::Rebalance { .. } => "rebalance",
    };
    ErrorBody {
        code: "placement_plan_conflict".into(),
        message: "placement_plan_conflict".into(),
        details: serde_json::json!({ "active_plan": active }),
    }
}

fn cp_replica_err(e: spacestorage_controlplane::Error) -> ErrorBody {
    match &e {
        spacestorage_controlplane::Error::NotLeader { .. } => ErrorBody {
            code: "catalog_replicate_failed".into(),
            message: "catalog_replicate_failed".into(),
            details: serde_json::json!({}),
        },
        spacestorage_controlplane::Error::Msg(msg)
            if msg == "placement_generation_changed" =>
        {
            ErrorBody {
                code: "placement_generation_changed".into(),
                message: "placement_generation_changed".into(),
                details: serde_json::json!({}),
            }
        }
        _ => super::cp_err(e),
    }
}