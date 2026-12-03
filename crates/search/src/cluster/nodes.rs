//! `_nodes`, `_nodes/{id}`, `_nodes/stats` and `_nodes/{id}/stats`
//! (`T183`; `FR-OS-1303/1309`).
//!
//! The build has one real node per process, so the documents describe exactly
//! that process: its id and version band, `std::process::id()`, the OS processor
//! count and the real blocking-pool counters from [`crate::store::blocking`].
//! A JVM section is never written — there is no JVM, and `_nodes/stats/jvm` is a
//! named `not_applicable` boundary rather than an empty object.

use serde_json::{json, Map, Value};

use crate::error::SearchError;
use crate::index::IndexEngine;

use super::state::pool_json;

/// Metrics `_nodes/stats` can serve from real process state.
const NODE_STAT_METRICS: &[&str] = &["process", "os", "thread_pool", "indices", "transport"];

/// The one node's identity document.
pub fn node_document(engine: &IndexEngine) -> Value {
    let node_id = engine.node_id();
    json!({
        "name": node_id,
        "transport_address": "127.0.0.1:9300",
        "host": "127.0.0.1",
        "ip": "127.0.0.1",
        "version": engine.version_band().version_object(),
        "roles": ["data", "ingest", "master"],
        "attributes": {
            "entrypoints": "elasticsearch",
            "namespace": engine.namespace(),
        },
    })
}

/// Resolve a `_nodes/{id}` selection. An absent/`_all` selection is this node.
fn selected(engine: &IndexEngine, ids: Option<&str>) -> bool {
    let Some(ids) = ids else {
        return true;
    };
    let mut matched = false;
    for id in ids.split(',') {
        let id = id.trim();
        if id.is_empty() {
            continue;
        }
        if matches!(id, "_all" | "*" | "_local") || id == engine.node_id() {
            matched = true;
        }
    }
    matched
}

/// Validate the `?metric=` selection, refusing `jvm` by name.
fn parse_metrics(metric: Option<&str>) -> Result<Vec<&'static str>, SearchError> {
    let Some(metric) = metric else {
        return Ok(NODE_STAT_METRICS.to_vec());
    };
    let mut selected = Vec::new();
    for part in metric.split(',') {
        let part = part.trim();
        if part.is_empty() || part == "_all" {
            return Ok(NODE_STAT_METRICS.to_vec());
        }
        if part == "jvm" {
            return Err(SearchError::UnsupportedOperation {
                clause: "jvm".into(),
                detail: "JVM metrics are not applicable: SpaceStorage runs on a Rust runtime \
                         without a JVM (capability matrix row OS-D13-009)"
                    .into(),
            });
        }
        match NODE_STAT_METRICS.iter().find(|known| **known == part) {
            Some(name) => selected.push(*name),
            None => {
                return Err(SearchError::IllegalArgument {
                    reason: format!(
                        "_nodes/stats metric [{part}] is unknown; known metrics are [{}]",
                        NODE_STAT_METRICS.join(", ")
                    ),
                })
            }
        }
    }
    if selected.is_empty() {
        return Err(SearchError::IllegalArgument {
            reason: "_nodes/stats [metric] is empty".into(),
        });
    }
    Ok(selected)
}

/// `GET /_nodes` and `GET /_nodes/{id}` (`FR-OS-1309`).
pub fn nodes_info(engine: &IndexEngine, ids: Option<&str>) -> Result<Value, SearchError> {
    let mut nodes = Map::new();
    if selected(engine, ids) {
        nodes.insert(
            engine.node_id().to_string(),
            node_document(engine),
        );
    }
    let total = nodes.len();
    Ok(json!({
        "cluster_name": super::cluster_name(),
        "_nodes": { "total": total, "successful": total, "failed": 0 },
        "nodes": nodes,
    }))
}

/// `GET /_nodes/stats` and `GET /_nodes/{id}/stats` (`FR-OS-1303`).
pub fn nodes_stats(
    engine: &IndexEngine,
    ids: Option<&str>,
    metric: Option<&str>,
) -> Result<Value, SearchError> {
    let metrics = parse_metrics(metric)?;
    let wanted = |name: &str| metrics.contains(&name);
    let mut nodes = Map::new();
    if selected(engine, ids) {
        let mut node = Map::new();
        node.insert("name".into(), json!(engine.node_id()));
        node.insert("transport_address".into(), json!("127.0.0.1:9300"));
        node.insert("host".into(), json!("127.0.0.1"));
        node.insert("ip".into(), json!("127.0.0.1"));
        node.insert("roles".into(), json!(["data", "ingest", "master"]));
        node.insert(
            "attributes".into(),
            json!({
                "entrypoints": "elasticsearch",
                "namespace": engine.namespace(),
            }),
        );
        node.insert("timestamp".into(), json!(super::epoch_millis()));

        if wanted("indices") {
            let stats = engine.stats_json(&[])?;
            node.insert(
                "indices".into(),
                json!({
                    "docs": stats["_all"]["total"]["docs"].clone(),
                    "store": stats["_all"]["total"]["store"].clone(),
                    "segments": stats["_all"]["total"]["segments"].clone(),
                }),
            );
        }
        if wanted("os") {
            let processors = std::thread::available_parallelism()
                .map(|value| value.get() as u64)
                .unwrap_or(1);
            node.insert(
                "os".into(),
                json!({
                    "timestamp": super::epoch_millis(),
                    "available_processors": processors,
                    "allocated_processors": processors,
                    "name": std::env::consts::OS,
                    "arch": std::env::consts::ARCH,
                }),
            );
        }
        if wanted("process") {
            node.insert(
                "process".into(),
                json!({
                    "timestamp": super::epoch_millis(),
                    "pid": std::process::id(),
                    "uptime_in_millis": engine.uptime_millis(),
                }),
            );
        }
        if wanted("thread_pool") {
            let pool = crate::store::blocking::pool_stats();
            node.insert(
                "thread_pool".into(),
                json!({ "search": pool_json(&pool) }),
            );
        }
        // `transport` is reported only when real counters exist. This build has
        // no transport listener counters wired to the engine, so the section is
        // the honest empty object rather than invented request totals.
        if wanted("transport") {
            node.insert("transport".into(), json!({}));
        }
        nodes.insert(engine.node_id().to_string(), Value::Object(node));
    }
    let total = nodes.len();
    Ok(json!({
        "cluster_name": super::cluster_name(),
        "_nodes": { "total": total, "successful": total, "failed": 0 },
        "nodes": nodes,
    }))
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, RwLock};

    use serde_json::json;
    use tempfile::TempDir;

    use spacestorage_storage::SyncMode;
    use spacestorage_types::ContainerCatalog;

    use crate::index::IndexEngine;
    use crate::SearchOptions;

    use super::*;

    async fn engine() -> (TempDir, IndexEngine) {
        let dir = tempfile::tempdir().expect("tempdir");
        let engine = IndexEngine::open(
            SearchOptions::rooted_at(dir.path()),
            Arc::new(RwLock::new(ContainerCatalog::complete_product())),
            "testns",
            "node-nodes",
            SyncMode::Fdatasync,
        )
        .await
        .expect("engine opens");
        (dir, engine)
    }

    #[tokio::test]
    async fn identity_and_selection_use_the_real_node_id() {
        let (_dir, engine) = engine().await;
        let all = nodes_info(&engine, None).expect("nodes");
        assert_eq!(all["_nodes"]["total"], 1);
        assert_eq!(all["nodes"]["node-nodes"]["name"], "node-nodes");
        assert_eq!(all["nodes"]["node-nodes"]["version"]["distribution"], "opensearch");

        let other = nodes_info(&engine, Some("missing-node")).expect("nodes");
        assert_eq!(other["_nodes"]["total"], 0);
        assert!(other["nodes"].as_object().unwrap().is_empty());
    }

    #[tokio::test]
    async fn stats_report_real_process_counters_and_no_jvm_section() {
        let (_dir, engine) = engine().await;
        let stats = nodes_stats(&engine, None, None).expect("stats");
        let node = &stats["nodes"]["node-nodes"];
        assert_eq!(node["process"]["pid"], std::process::id());
        assert!(node["process"]["uptime_in_millis"].as_u64().is_some());
        assert!(node["os"]["available_processors"].as_u64().unwrap() >= 1);
        assert!(node["thread_pool"]["search"]["max"].as_u64().unwrap() > 0);
        assert!(node.get("jvm").is_none(), "no JVM section is fabricated");
    }

    #[tokio::test]
    async fn jvm_metric_is_a_named_boundary_and_unknown_metrics_are_named() {
        let (_dir, engine) = engine().await;
        let jvm = nodes_stats(&engine, None, Some("jvm")).unwrap_err();
        assert!(jvm.to_string().contains("JVM"));
        assert!(jvm.to_string().contains("OS-D13-009"));
        let unknown = nodes_stats(&engine, None, Some("bogus")).unwrap_err();
        assert!(unknown.to_string().contains("bogus"));
    }

    #[tokio::test]
    async fn metric_selection_limits_the_sections_it_returns() {
        let (_dir, engine) = engine().await;
        let stats = nodes_stats(&engine, None, Some("process")).expect("stats");
        let node = &stats["nodes"]["node-nodes"];
        assert!(node.get("process").is_some());
        assert!(node.get("os").is_none());
        assert!(node.get("thread_pool").is_none());
        assert_eq!(json!(null), node.get("jvm").cloned().unwrap_or(json!(null)));
    }
}
