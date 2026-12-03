//! Node roster/detail composers — `GET /v1/ui/nodes*`.
//!
//! `023` T211 adds the search-console node explorer: `os_nodes_panel` for the
//! roster and `os_node_detail_panel` for one node. Both are filled by
//! `search-ui.js` from `_nodes`, `_nodes/stats`, `_cat/shards` and `_tasks`; the
//! `_nodes/hot_threads` region is filled with the server's own refusal, because
//! the route is a documented `not_applicable` boundary (`OS-D13-012`).

use crate::shell::{self, PageParams};
use crate::ui_components::{panel, skeleton, text_field};
use crate::ui_time::rfc3339_now;
use maud::{html, Markup};
use serde::Serialize;

#[derive(Debug, Clone, Serialize)]
pub struct NodeListRow {
    pub node_id: String,
    pub node_name: String,
    pub readiness: String,
    pub controller_role: Option<String>,
}

fn page_start(cursor: &Option<String>, sort_keys: &[String]) -> usize {
    let Some(c) = cursor.as_ref().and_then(|c| shell::decode_cursor(c)) else {
        return 0;
    };
    sort_keys
        .iter()
        .position(|k| k.as_str() > c.as_str())
        .unwrap_or(sort_keys.len())
}

#[derive(Debug, Clone, Serialize)]
pub struct NodeDetailView {
    pub node_id: String,
    pub node_name: String,
    pub readiness: String,
    pub controller_role: Option<String>,
    pub state: Option<String>,
    pub worker_threads: Option<serde_json::Value>,
    pub buffers: Option<serde_json::Value>,
    pub labels: Option<serde_json::Value>,
    pub reported_by: Option<String>,
}

pub fn compose_node_detail(row: &NodeListRow, detail: &NodeDetailView) -> serde_json::Value {
    serde_json::json!({
        "generated_at": rfc3339_now(),
        "node_id": row.node_id,
        "node_name": row.node_name,
        "readiness": row.readiness,
        "controller_role": row.controller_role,
        "state": detail.state,
        "worker_threads": detail.worker_threads,
        "buffers": detail.buffers,
        "labels": detail.labels,
        "reported_by": detail.reported_by,
    })
}

pub fn compose_nodes_list(
    params: &PageParams,
    source: &str,
    mut rows: Vec<NodeListRow>,
) -> serde_json::Value {
    rows.sort_by(|a, b| a.node_name.cmp(&b.node_name));
    let keys: Vec<String> = rows.iter().map(|r| r.node_name.clone()).collect();
    let start = page_start(&params.cursor, &keys);
    let limit = params.limit as usize;
    let mut page: Vec<NodeListRow> = rows.into_iter().skip(start).take(limit + 1).collect();
    let has_more = page.len() > limit;
    if has_more {
        page.truncate(limit);
    }
    let mut sort_keys: Vec<String> = page.iter().map(|r| r.node_name.clone()).collect();
    let next_cursor = shell::page_close_on_byte_budget(&mut page, &mut sort_keys, |r| {
        serde_json::json!({
            "node_id": r.node_id,
            "node_name": r.node_name,
            "readiness": r.readiness,
            "controller_role": r.controller_role,
        })
    })
    .or_else(|| {
        if has_more {
            page.last().map(|r| shell::encode_cursor(&r.node_name))
        } else {
            None
        }
    });
    serde_json::json!({
        "generated_at": rfc3339_now(),
        "source": source,
        "limit": params.limit,
        "next_cursor": next_cursor,
        "nodes": page,
    })
}

/// Search-console node roster (`023` T211, `FR-OS-1604`).
pub fn os_nodes_panel() -> Markup {
    html! {
        section class="ss-panel" id="os-nodes-panel" aria-labelledby="os-nodes-title" {
            div class="ss-panel-head" {
                h2 id="os-nodes-title" { "Search nodes" }
                p class="ss-fresh" id="os-nodes-fresh" role="status" aria-live="polite" { "not loaded yet" }
            }
            p class="hint" {
                "Roles, topology labels and resources come from "
                code { "_nodes" }
                " and "
                code { "_nodes/stats" }
                "; hosted shard counts come from "
                code { "_cat/shards" }
                "."
            }
            div class="row" {
                (text_field("os-nodes-q", "Filter by name, role or label", "", None))
                button type="button" class="secondary" id="os-nodes-refresh" { "Refresh" }
                button type="button" class="secondary" id="os-pause" aria-pressed="false" { "Pause refresh" }
            }
            div class="ss-error" id="os-nodes-error" role="alert" hidden {}
            div id="os-nodes-body" data-ss-scroll="1" { (skeleton("os-nodes-skeleton", 4)) }
        }
    }
}

/// Search-console node detail (`023` T211).
pub fn os_node_detail_panel(node_id: &str) -> Markup {
    html! {
        div class="ss-stack" id="os-node-detail" data-node-id=(node_id) {
            div class="ss-error" id="os-node-error" role="alert" hidden {}
            (panel("os-node-facts", "Node", html! {
                div id="os-node-facts-body" { (skeleton("os-node-facts-skeleton", 4)) }
            }))
            (panel("os-node-shards", "Hosted shards", html! {
                p class="hint" { "Shards this node holds, from " code { "_cat/shards" } "." }
                div id="os-node-shards-body" data-ss-scroll="1" { (skeleton("os-node-shards-skeleton", 3)) }
            }))
            (panel("os-node-metrics", "Resources and thread pools", html! {
                div id="os-node-metrics-body" { (skeleton("os-node-metrics-skeleton", 4)) }
            }))
            (panel("os-node-threads", "Thread and task state", html! {
                p class="hint" {
                    "Everything this node is doing right now, from "
                    code { "_nodes/stats" }
                    " and "
                    code { "_tasks" }
                    ". A JVM thread dump is not part of this runtime: "
                    code { "_nodes/hot_threads" }
                    " is refused by the server and the refusal is shown verbatim."
                }
                div id="os-node-threads-body" { (skeleton("os-node-threads-skeleton", 2)) }
                div id="os-node-hot-threads" class="ss-unavailable" hidden {}
            }))
            p { a href="/ui/nodes" { "Back to the node roster" } }
        }
    }
}

/// Breadcrumb tail for a node detail link.
pub fn os_node_href(node_id: &str) -> String {
    format!("/ui/nodes/{}", shell::encode_cursor(node_id))
}
