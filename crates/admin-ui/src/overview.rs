//! Cluster overview snapshot composer — `GET /v1/ui/overview`.
//! Contract: `specs/018-admin-ui-modernization/contracts/ui-read-models.md`.
//!
//! `023` T210 adds the search-console overview below: every number on that page
//! is rendered from `_cluster/health`, `_cluster/stats` and `_cluster/state` by
//! `assets/search-ui.js`. The markup here contains no value at all — a static
//! number in this file would be a fabricated metric (`FR-OS-1603`,
//! `FR-OS-1615`).

use crate::ui_components::{panel, skeleton};
use crate::ui_time::rfc3339_now;
use maud::{Markup, html};
use serde::{Deserialize, Serialize};

pub const DEGRADED_CAP: usize = 20;
pub const REPLICA_NAMED_CAP: usize = 20;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemberLine {
    pub node_id: String,
    pub node_name: String,
    pub readiness: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LagLine {
    pub namespace: String,
    pub container: String,
    pub replica: String,
    pub lag_ms: u64,
}

#[derive(Debug, Clone, Default)]
pub struct OverviewComposeInput {
    pub source: &'static str,
    pub cluster_ready: bool,
    pub members_ready: u32,
    pub members_not_ready: u32,
    pub members_pending: u32,
    pub members_unknown: u32,
    pub degraded: Vec<MemberLine>,
    pub controller_available: bool,
    pub raft: &'static str,
    pub namespace_count: u32,
    pub container_count: u32,
    pub container_count_complete: bool,
    pub replicas_healthy: u64,
    pub replicas_degraded: u64,
    pub replicas_lagging: u64,
    pub lagging_named: Vec<LagLine>,
    pub jobs_active: u32,
    pub jobs_failed: u32,
    pub jobs_recently_completed: u32,
}

/// Inputs for namespace overview (`027`); filled from `007` on the node.
#[derive(Debug, Clone, Default)]
pub struct NamespaceOverviewInput {
    pub namespace: String,
    /// False when the grant lacks `READ`, `NAMESPACE_ADMIN`, and `METRICS_READ`.
    pub panels_available: bool,
    pub logical_bytes: Option<u64>,
    pub objects: Option<u64>,
    pub quota_bytes: Option<u64>,
    pub container_count: u32,
    pub container_count_complete: bool,
    pub health: &'static str,
}

/// Namespace overview (`027`); no cluster membership or topology fields.
pub fn compose_namespace_overview(input: &NamespaceOverviewInput) -> serde_json::Value {
    let usage = if !input.panels_available {
        serde_json::json!({ "status": "unavailable", "reason": "usage unavailable" })
    } else if let (Some(logical_bytes), Some(objects)) = (input.logical_bytes, input.objects) {
        serde_json::json!({
            "status": "ok",
            "logical_bytes": logical_bytes,
            "objects": objects,
        })
    } else {
        serde_json::json!({ "status": "unavailable", "reason": "usage unavailable" })
    };
    let quota = if !input.panels_available {
        serde_json::Value::Null
    } else if let Some(bytes) = input.quota_bytes {
        serde_json::json!({ "status": "ok", "bytes": bytes })
    } else {
        serde_json::Value::Null
    };
    let containers = if !input.panels_available {
        serde_json::json!({
            "status": "unavailable",
            "reason": "usage unavailable",
        })
    } else {
        serde_json::json!({
            "status": "ok",
            "count": input.container_count,
            "container_count_complete": input.container_count_complete,
        })
    };
    serde_json::json!({
        "generated_at": rfc3339_now(),
        "scope": "namespace",
        "namespace": input.namespace,
        "health": { "status": "ok", "value": input.health },
        "usage": usage,
        "quota": quota,
        "containers": containers,
    })
}

pub fn compose_overview(input: &OverviewComposeInput) -> serde_json::Value {
    let (degraded, degraded_omitted) = cap_lines(&input.degraded, DEGRADED_CAP);
    let (named, named_omitted) = cap_lag(&input.lagging_named, REPLICA_NAMED_CAP);
    let readiness = if input.cluster_ready {
        "ready"
    } else {
        "not_ready"
    };
    serde_json::json!({
        "generated_at": rfc3339_now(),
        "source": input.source,
        "readiness": { "status": "ok", "value": readiness },
        "members": {
            "status": "ok",
            "ready": input.members_ready,
            "not_ready": input.members_not_ready,
            "pending": input.members_pending,
            "unknown": input.members_unknown,
            "degraded": degraded,
            "degraded_omitted": degraded_omitted,
        },
        "controller": {
            "status": "ok",
            "available": input.controller_available,
            "raft": input.raft,
        },
        "counts": {
            "status": "ok",
            "namespaces": input.namespace_count,
            "containers": input.container_count,
            "container_count_complete": input.container_count_complete,
        },
        "replicas": {
            "status": "ok",
            "healthy": input.replicas_healthy,
            "degraded": input.replicas_degraded,
            "lagging": input.replicas_lagging,
            "named": named,
            "named_omitted": named_omitted,
        },
        "jobs": {
            "status": "ok",
            "active": input.jobs_active,
            "failed": input.jobs_failed,
            "recently_completed": input.jobs_recently_completed,
        },
    })
}

fn cap_lines(rows: &[MemberLine], cap: usize) -> (Vec<serde_json::Value>, u32) {
    let omitted = rows.len().saturating_sub(cap) as u32;
    let slice: Vec<_> = rows
        .iter()
        .take(cap)
        .map(|m| {
            serde_json::json!({
                "node_id": m.node_id,
                "node_name": m.node_name,
                "readiness": m.readiness,
            })
        })
        .collect();
    (slice, omitted)
}

fn cap_lag(rows: &[LagLine], cap: usize) -> (Vec<serde_json::Value>, u32) {
    let omitted = rows.len().saturating_sub(cap) as u32;
    let slice: Vec<_> = rows
        .iter()
        .take(cap)
        .map(|r| {
            serde_json::json!({
                "namespace": r.namespace,
                "container": r.container,
                "replica": r.replica,
                "lag_ms": r.lag_ms,
            })
        })
        .collect();
    (slice, omitted)
}

/// Trim overview panels after compose-time namespace filtering (legacy guard).
pub fn filter_overview_for_namespaces(input: &mut OverviewComposeInput, allowed: &[String]) {
    if allowed.is_empty() {
        return;
    }
    input
        .lagging_named
        .retain(|r| allowed.iter().any(|n| n == &r.namespace));
    input.replicas_lagging = input.lagging_named.len() as u64;
}

/// Search-console cluster overview (`023` T210, `FR-OS-1603`).
///
/// Every region below is filled by `search-ui.js` from a real cluster endpoint:
/// `health` ← `_cluster/health?level=shards`, `counts`/`capacity` ←
/// `_cluster/stats`, `topology` ← `_cluster/state`. Nothing is pre-rendered.
pub fn search_overview_panel() -> Markup {
    html! {
        div class="ss-stack" id="os-overview" {
            div class="ss-error" id="os-overview-error" role="alert" hidden {}
            (panel("os-overview-health", "Health", html! {
                div id="os-overview-health-body" { (skeleton("os-overview-health-skeleton", 2)) }
            }))
            (panel("os-overview-counts", "Nodes, indices and shards", html! {
                div id="os-overview-counts-body" { (skeleton("os-overview-counts-skeleton", 3)) }
            }))
            (panel("os-overview-capacity", "Capacity", html! {
                div id="os-overview-capacity-body" { (skeleton("os-overview-capacity-skeleton", 3)) }
            }))
            (panel("os-overview-topology", "Topology", html! {
                p class="hint" {
                    "Nodes and their routing position, from "
                    code { "_cluster/state" }
                    " (placement/membership), not a drawing."
                }
                div id="os-overview-topology-body" data-ss-scroll="1" { (skeleton("os-overview-topology-skeleton", 3)) }
            }))
        }
    }
}
