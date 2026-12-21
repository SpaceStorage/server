//! `_cluster/state`, `_cluster/stats` and durable `_cluster/settings`
//! (`T184`; `FR-OS-1302/1303/1304/1315`).
//!
//! The routed state is rendered from the same shard table `_cluster/health`
//! reads, so the two documents cannot disagree: a shard that health counts as
//! unassigned is `UNASSIGNED` in the routing table with no node.
//!
//! Settings are rows in the reserved `.os-cluster` container (the same durable
//! mechanism as `.os-scripts` / `.os-ingest`): `settings/persistent/<key>`.
//! Persistent rows survive a restart; transient settings are process state and
//! are kept in memory only, exactly like OpenSearch. Only settings this build
//! actually applies are accepted; an unknown key and a static key are refused
//! by name.

use std::collections::BTreeMap;

use serde_json::{json, Map, Value};
use uuid::Uuid;

use crate::error::SearchError;
use crate::index::{map_type_error, IndexEngine};

use super::health::{self, HealthLevel};

/// The reserved catalog container holding cluster settings rows.
pub const CLUSTER_CONTAINER: &str = ".os-cluster";
const PERSISTENT_PREFIX: &str = "settings/persistent/";

/// Settings whose change is applied to requests that follow it.
const DYNAMIC_SETTINGS: &[&str] = &[
    "search.max_buckets",
    "search.max_open_scroll_context",
    "index.max_result_window",
    "cluster.blocks.read_only",
    "cluster.max_shards_per_node",
    "index.search.slowlog.threshold.warn",
    "index.search.slowlog.threshold.info",
    "index.search.slowlog.threshold.debug",
    "index.search.slowlog.threshold.trace",
    "index.indexing.slowlog.threshold.warn",
    "index.indexing.slowlog.threshold.info",
    "index.indexing.slowlog.threshold.debug",
    "index.indexing.slowlog.threshold.trace",
];

/// Settings whose value is fixed for the life of the process.
const STATIC_SETTINGS: &[&str] = &["cluster.name", "node.name"];

/// The `_cluster/state` components this build can render.
const STATE_METRICS: &[&str] = &[
    "cluster_name",
    "cluster_uuid",
    "version",
    "master_node",
    "nodes",
    "metadata",
    "routing_table",
    "routing_nodes",
    "blocks",
];

/// Persistent and transient settings, with transient taking precedence.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ClusterSettings {
    pub persistent: BTreeMap<String, Value>,
    pub transient: BTreeMap<String, Value>,
}

impl ClusterSettings {
    /// The effective value of one setting (transient wins over persistent).
    pub fn effective(&self, key: &str) -> Option<&Value> {
        self.transient.get(key).or_else(|| self.persistent.get(key))
    }

    fn effective_u64(&self, key: &str) -> Option<u64> {
        self.effective(key).and_then(Value::as_u64)
    }

    fn effective_bool(&self, key: &str) -> Option<bool> {
        self.effective(key).and_then(Value::as_bool)
    }

    /// `search.max_buckets` override, when set.
    pub fn max_buckets(&self) -> Option<usize> {
        self.effective_u64("search.max_buckets")
            .map(|value| value as usize)
    }

    /// `search.max_open_scroll_context` override, when set.
    pub fn max_open_scroll_context(&self) -> Option<usize> {
        self.effective_u64("search.max_open_scroll_context")
            .map(|value| value as usize)
    }

    /// `index.max_result_window` default override for new indices.
    pub fn max_result_window(&self) -> Option<usize> {
        self.effective_u64("index.max_result_window")
            .map(|value| value as usize)
    }

    /// `cluster.blocks.read_only` — writes are refused while set.
    pub fn read_only(&self) -> bool {
        self.effective_bool("cluster.blocks.read_only")
            .unwrap_or(false)
    }

    /// `cluster.max_shards_per_node` — creation refuses past the limit.
    pub fn max_shards_per_node(&self) -> Option<usize> {
        self.effective_u64("cluster.max_shards_per_node")
            .map(|value| value as usize)
    }
}

/// Flatten a nested setting body into dotted keys. A `null` leaf stays a value
/// so the reset path can delete the row rather than silently ignore it.
fn flatten_settings(prefix: &str, value: &Value, out: &mut BTreeMap<String, Value>) {
    match value {
        Value::Object(map) => {
            for (key, child) in map {
                let path = if prefix.is_empty() {
                    key.clone()
                } else {
                    format!("{prefix}.{key}")
                };
                flatten_settings(&path, child, out);
            }
        }
        other => {
            out.insert(prefix.to_string(), other.clone());
        }
    }
}

/// Nest dotted keys back into the documented `flat_settings=false` shape.
fn nest_settings(rows: &BTreeMap<String, Value>) -> Value {
    let mut root = Map::new();
    for (key, value) in rows {
        let mut cursor = &mut root;
        let parts: Vec<&str> = key.split('.').collect();
        for part in &parts[..parts.len().saturating_sub(1)] {
            cursor = cursor
                .entry((*part).to_string())
                .or_insert_with(|| Value::Object(Map::new()))
                .as_object_mut()
                .expect("dotted setting path stays an object");
        }
        if let Some(last) = parts.last() {
            cursor.insert((*last).to_string(), value.clone());
        }
    }
    Value::Object(root)
}

/// Validate one accepted setting value.
fn validate_setting(key: &str, value: &Value) -> Result<(), SearchError> {
    if STATIC_SETTINGS.contains(&key) {
        return Err(SearchError::IllegalArgument {
            reason: format!("static setting [{key}] can not be updated at runtime"),
        });
    }
    if let Some(rest) = key.strip_prefix("cluster.remote.") {
        let names_seeds = rest
            .strip_suffix(".seeds")
            .is_some_and(|name| !name.is_empty() && !name.contains('.'));
        if !names_seeds {
            return Err(SearchError::IllegalArgument {
                reason: format!(
                    "unknown setting [{key}]; this build supports [cluster.remote.<name>.seeds]"
                ),
            });
        }
        if value.is_null() {
            return Ok(());
        }
        return crate::federation::validate_remote_seeds(key, value);
    }
    if !DYNAMIC_SETTINGS.contains(&key) {
        return Err(SearchError::IllegalArgument {
            reason: format!(
                "unknown setting [{key}]; this build supports [{}]",
                DYNAMIC_SETTINGS.join(", ")
            ),
        });
    }
    match key {
        "search.max_buckets"
        | "search.max_open_scroll_context"
        | "index.max_result_window"
        | "cluster.max_shards_per_node" => {
            match value.as_u64() {
                Some(number) if number > 0 => Ok(()),
                _ => Err(SearchError::IllegalArgument {
                    reason: format!("setting [{key}] must be a positive integer, got [{value}]"),
                }),
            }
        }
        "cluster.blocks.read_only" => match value.as_bool() {
            Some(_) => Ok(()),
            None => Err(SearchError::IllegalArgument {
                reason: format!("setting [{key}] must be true or false, got [{value}]"),
            }),
        },
        other if crate::index::slowlog::is_slowlog_setting(other) => {
            crate::index::slowlog::parse_threshold(value).map(|_| ())
        }
        _ => Ok(()),
    }
}

/// Parse `(scope, body)` pairs into validated dotted rows.
fn parse_scope(
    scope: &str,
    body: &Value,
) -> Result<BTreeMap<String, Value>, SearchError> {
    let object = body.as_object().ok_or_else(|| SearchError::IllegalArgument {
        reason: format!("_cluster/settings [{scope}] must be an object"),
    })?;
    let mut flat = BTreeMap::new();
    flatten_settings("", &Value::Object(object.clone()), &mut flat);
    let mut rows = BTreeMap::new();
    for (key, value) in flat {
        if key.is_empty() {
            return Err(SearchError::IllegalArgument {
                reason: format!("_cluster/settings [{scope}] has an empty key"),
            });
        }
        if value.is_null() {
            rows.insert(key, Value::Null);
        } else {
            validate_setting(&key, &value)?;
            rows.insert(key, value);
        }
    }
    Ok(rows)
}

impl IndexEngine {
    fn cluster_container_id(&self) -> Result<Uuid, SearchError> {
        if let Ok(container) = self
            .catalog
            .read()
            .unwrap_or_else(|poison| poison.into_inner())
            .describe(&self.namespace, CLUSTER_CONTAINER)
        {
            return Ok(container.id);
        }
        let mut catalog = self
            .catalog
            .write()
            .unwrap_or_else(|poison| poison.into_inner());
        match catalog.create_from_definition(
            &self.namespace,
            CLUSTER_CONTAINER,
            &crate::index::definition(),
        ) {
            Ok(id) => Ok(id),
            Err(spacestorage_types::TypeError::AlreadyExists) => catalog
                .describe(&self.namespace, CLUSTER_CONTAINER)
                .map(|container| container.id)
                .map_err(|error| SearchError::IllegalArgument {
                    reason: format!(
                        "cluster settings container [{CLUSTER_CONTAINER}] is unavailable: {error}"
                    ),
                }),
            Err(error) => Err(SearchError::IllegalArgument {
                reason: format!(
                    "catalog refused cluster settings container [{CLUSTER_CONTAINER}]: {error}"
                ),
            }),
        }
    }

    /// Load `.os-cluster` rows into the in-memory view. Called by
    /// `load_from_catalog` before any index opens.
    pub(crate) fn load_cluster_settings(&self) -> Result<(), SearchError> {
        let container = match self
            .catalog
            .read()
            .unwrap_or_else(|poison| poison.into_inner())
            .describe(&self.namespace, CLUSTER_CONTAINER)
        {
            Ok(container) => container.id,
            Err(spacestorage_types::TypeError::NotFound) => return Ok(()),
            Err(error) => {
                return Err(SearchError::IllegalArgument {
                    reason: format!("cluster settings container lookup failed: {error}"),
                })
            }
        };
        let rows: Vec<(String, Vec<u8>)> = {
            let catalog = self
                .catalog
                .read()
                .unwrap_or_else(|poison| poison.into_inner());
            let mut rows = Vec::new();
            for key in catalog.keys(container).map_err(map_type_error)? {
                if key.starts_with(PERSISTENT_PREFIX) {
                    if let Some(bytes) = catalog.get(container, &key).map_err(map_type_error)? {
                        rows.push((key, bytes.to_vec()));
                    }
                }
            }
            rows
        };
        let mut settings = ClusterSettings::default();
        for (row_key, bytes) in rows {
            let value: Value = serde_json::from_slice(&bytes).map_err(|error| {
                SearchError::CorruptSegment {
                    section: "cluster_settings".into(),
                    detail: format!("row [{row_key}] is not JSON: {error}"),
                }
            })?;
            if let Some(key) = row_key.strip_prefix(PERSISTENT_PREFIX) {
                settings.persistent.insert(key.to_string(), value);
            }
        }
        *self.cluster_settings.write() = settings;
        Ok(())
    }

    /// The current durable settings view.
    pub fn cluster_settings(&self) -> ClusterSettings {
        self.cluster_settings.read().clone()
    }

    /// `GET /_cluster/settings`.
    pub fn get_cluster_settings(&self, flat_settings: bool) -> Value {
        let settings = self.cluster_settings.read();
        let render = |rows: &BTreeMap<String, Value>| {
            if flat_settings {
                Value::Object(rows.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
            } else {
                nest_settings(rows)
            }
        };
        json!({
            "persistent": render(&settings.persistent),
            "transient": render(&settings.transient),
        })
    }

    /// `PUT /_cluster/settings` — validate, persist, then apply.
    pub fn put_cluster_settings(&self, body: &Value) -> Result<Value, SearchError> {
        let object = body.as_object().ok_or_else(|| SearchError::IllegalArgument {
            reason: "_cluster/settings body must be an object".into(),
        })?;
        for key in object.keys() {
            if !matches!(
                key.as_str(),
                "persistent" | "transient" | "flat_settings"
            ) {
                return Err(SearchError::IllegalArgument {
                    reason: format!(
                        "unknown _cluster/settings member [{key}]; expected persistent, transient \
                         or flat_settings"
                    ),
                });
            }
        }
        let persistent = match object.get("persistent") {
            Some(body) => parse_scope("persistent", body)?,
            None => BTreeMap::new(),
        };
        let transient = match object.get("transient") {
            Some(body) => parse_scope("transient", body)?,
            None => BTreeMap::new(),
        };

        let container = self.cluster_container_id()?;
        {
            let mut catalog = self
                .catalog
                .write()
                .unwrap_or_else(|poison| poison.into_inner());
            for (key, value) in &persistent {
                let row = format!("{PERSISTENT_PREFIX}{key}");
                if value.is_null() {
                    crate::catalog_projection::delete_row(&mut catalog, container, &row)
                        .map_err(map_type_error)?;
                } else {
                    let bytes = serde_json::to_vec(value).map_err(|error| {
                        SearchError::CorruptSegment {
                            section: "cluster_settings".into(),
                            detail: error.to_string(),
                        }
                    })?;
                    crate::catalog_projection::put_row(&mut catalog, container, &row, bytes)
                        .map_err(map_type_error)?;
                }
            }
        }

        {
            let mut settings = self.cluster_settings.write();
            for (key, value) in persistent {
                if value.is_null() {
                    settings.persistent.remove(&key);
                } else {
                    settings.persistent.insert(key, value);
                }
            }
            for (key, value) in transient {
                if value.is_null() {
                    settings.transient.remove(&key);
                } else {
                    settings.transient.insert(key, value);
                }
            }
        }

        Ok(json!({
            "acknowledged": true,
            "persistent": self.get_cluster_settings(true)["persistent"].clone(),
            "transient": self.get_cluster_settings(true)["transient"].clone(),
        }))
    }

    /// Effective `search.max_buckets` (cluster override, else the boot value).
    pub fn effective_max_buckets(&self) -> usize {
        self.cluster_settings
            .read()
            .max_buckets()
            .unwrap_or(self.options.max_buckets)
    }

    /// Effective `index.max_result_window` default for a new index.
    pub fn effective_max_result_window(&self) -> usize {
        self.cluster_settings
            .read()
            .max_result_window()
            .unwrap_or(self.options.max_result_window)
    }

    /// Whether `cluster.blocks.read_only` currently blocks writes.
    pub fn read_only_block(&self) -> bool {
        self.cluster_settings.read().read_only()
    }

    /// The `cluster.max_shards_per_node` limit, when configured.
    pub fn max_shards_per_node(&self) -> Option<usize> {
        self.cluster_settings.read().max_shards_per_node()
    }

    /// Total shards (primary copies) across every open index.
    pub fn total_primary_shards(&self) -> usize {
        self.index_names()
            .iter()
            .filter_map(|name| self.index_stats(name).ok())
            .map(|stats| stats.primary_shards as usize)
            .sum()
    }
}

/// Resolve the `?metric=` selection or refuse an unknown component by name.
pub fn parse_state_metrics(metric: Option<&str>) -> Result<Vec<&'static str>, SearchError> {
    let Some(metric) = metric else {
        return Ok(STATE_METRICS.to_vec());
    };
    let mut selected = Vec::new();
    for part in metric.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let found = STATE_METRICS.iter().find(|known| **known == part);
        match found {
            Some(name) => selected.push(*name),
            None => {
                return Err(SearchError::IllegalArgument {
                    reason: format!(
                        "_cluster/state metric [{part}] is unknown; known metrics are [{}]",
                        STATE_METRICS.join(", ")
                    ),
                })
            }
        }
    }
    if selected.is_empty() {
        return Err(SearchError::IllegalArgument {
            reason: "_cluster/state [metric] is empty".into(),
        });
    }
    Ok(selected)
}

/// `GET /_cluster/state[/{metric}[/{index}]]` (`FR-OS-1302`).
pub fn state(
    engine: &IndexEngine,
    metric: Option<&str>,
    index_expression: Option<&str>,
) -> Result<Value, SearchError> {
    let selected = parse_state_metrics(metric)?;
    let index_names: Vec<String> = match index_expression {
        Some(expression) => engine.resolve_names(
            expression,
            crate::index::resolve::ExpandOptions {
                expand_wildcards: crate::index::resolve::ExpandWildcards::ALL,
                ignore_unavailable: false,
                allow_no_indices: false,
            },
        )?,
        None => engine.index_names(),
    };
    let wanted = |name: &str| selected.contains(&name);

    let mut body = Map::new();
    if wanted("cluster_name") {
        body.insert("cluster_name".into(), json!(super::cluster_name()));
    }
    if wanted("cluster_uuid") {
        body.insert("cluster_uuid".into(), json!(engine.cluster_uuid().to_string()));
    }
    if wanted("master_node") {
        body.insert("master_node".into(), json!(engine.node_id()));
    }

    // A real mutation counter: the sum of every index metadata generation.
    let mut version = 0u64;
    let mut metadata = Map::new();
    let mut routing_indices = Map::new();
    let mut assigned: Vec<Value> = Vec::new();
    let mut unassigned: Vec<Value> = Vec::new();
    for name in &index_names {
        let handle = engine.index(name)?;
        version = version.saturating_add(handle.metadata().generation);

        if wanted("metadata") {
            let public = engine.get_index(name)?;
            let mut row = public;
            row["state"] = json!(match handle.metadata().state {
                crate::index::IndexState::Open => "open",
                crate::index::IndexState::Closed => "close",
            });
            if let Some(stream) = handle.metadata().data_stream {
                row["data_stream"] = json!(stream);
            }
            metadata.insert(name.clone(), row);
        }

        if wanted("routing_table") || wanted("routing_nodes") {
            let replicas = handle.metadata().settings.number_of_replicas;
            let mut shards = Map::new();
            for shard in engine.shard_table(name)? {
                let started = shard.state == "STARTED";
                let primary = json!({
                    "state": shard.state,
                    "primary": true,
                    "node": if started { json!(engine.node_id()) } else { Value::Null },
                    "relocating_node": Value::Null,
                    "shard": shard.shard_id,
                    "index": name,
                });
                if started {
                    assigned.push(primary.clone());
                } else {
                    let mut row = primary.clone();
                    if let Some(reason) = shard.unassigned_reason {
                        row["unassigned_reason"] = json!(reason);
                    }
                    unassigned.push(row);
                }
                let mut copies = vec![primary];
                for ordinal in 0..replicas {
                    let replica = json!({
                        "state": "UNASSIGNED",
                        "primary": false,
                        "node": Value::Null,
                        "relocating_node": Value::Null,
                        "shard": shard.shard_id,
                        "index": name,
                        "replica_ordinal": ordinal,
                        "unassigned_reason": "REPLICA_NOT_ALLOCATED",
                    });
                    unassigned.push(replica.clone());
                    copies.push(replica);
                }
                shards.insert(shard.shard_id.to_string(), Value::Array(copies));
            }
            routing_indices.insert(name.clone(), json!({ "shards": shards }));
        }
    }
    if wanted("version") {
        body.insert("version".into(), json!(version));
    }
    if wanted("metadata") {
        body.insert("metadata".into(), json!({ "indices": metadata }));
    }
    if wanted("routing_table") {
        body.insert("routing_table".into(), json!({ "indices": routing_indices }));
    }
    if wanted("nodes") {
        let mut nodes = Map::new();
        nodes.insert(
            engine.node_id().to_string(),
            super::nodes::node_document(engine),
        );
        body.insert("nodes".into(), Value::Object(nodes));
    }
    if wanted("routing_nodes") {
        let mut nodes = Map::new();
        if !assigned.is_empty() {
            nodes.insert(engine.node_id().to_string(), Value::Array(assigned));
        }
        body.insert(
            "routing_nodes".into(),
            json!({ "nodes": nodes, "unassigned": unassigned }),
        );
    }
    if wanted("blocks") {
        body.insert("blocks".into(), json!({}));
    }
    Ok(Value::Object(body))
}

/// `GET /_cluster/stats` (`FR-OS-1303`). Real counters; no JVM section.
pub fn cluster_stats(engine: &IndexEngine) -> Result<Value, SearchError> {
    let names = engine.index_names();
    let health = health::compute(engine, &names, HealthLevel::Cluster)?;
    let mut primary_shards = 0u64;
    let mut total_shards = 0u64;
    let mut docs = 0u64;
    let mut deleted = 0u64;
    let mut store = 0u64;
    let mut segments = 0u64;
    let mut min_shards = u64::MAX;
    let mut max_shards = 0u64;
    for name in &names {
        let stats = engine.index_stats(name)?;
        primary_shards += u64::from(stats.primary_shards);
        total_shards += u64::from(stats.primary_shards) * (1 + u64::from(stats.replicas));
        docs += stats.docs;
        deleted += stats.deleted;
        store = store.saturating_add(stats.store_bytes);
        segments += stats.segments as u64;
        min_shards = min_shards.min(u64::from(stats.primary_shards));
        max_shards = max_shards.max(u64::from(stats.primary_shards));
    }
    let index_count = names.len() as u64;
    let average = if index_count == 0 {
        0.0
    } else {
        primary_shards as f64 / index_count as f64
    };
    if index_count == 0 {
        min_shards = 0;
    }
    let processors = std::thread::available_parallelism()
        .map(|value| value.get() as u64)
        .unwrap_or(1);
    let pool = crate::store::blocking::pool_stats();
    Ok(json!({
        "cluster_name": super::cluster_name(),
        "cluster_uuid": engine.cluster_uuid().to_string(),
        "timestamp": super::epoch_millis(),
        "status": health.status.as_str(),
        "indices": {
            "count": index_count,
            "shards": {
                "total": total_shards,
                "primaries": primary_shards,
                "replication": total_shards.saturating_sub(primary_shards),
                "index": {
                    "shards": {
                        "min": min_shards,
                        "max": max_shards,
                        "avg": average,
                    }
                },
            },
            "docs": { "count": docs, "deleted": deleted },
            "store": { "size_in_bytes": store },
            "segments": { "count": segments },
        },
        "nodes": {
            "count": { "total": 1, "data": 1, "master": 1 },
            "os": {
                "available_processors": processors,
                "allocated_processors": processors,
                "names": [{ "name": std::env::consts::OS, "count": 1 }],
                "architectures": [{ "arch": std::env::consts::ARCH, "count": 1 }],
            },
            "process": {
                "pid": std::process::id(),
                "uptime_in_millis": engine.uptime_millis(),
                "thread_pool": {
                    "search": pool_json(&pool),
                },
            },
        },
    }))
}

/// The real blocking-pool counters, named after the seam that runs shard IO.
pub fn pool_json(pool: &crate::store::blocking::PoolStats) -> Value {
    json!({
        "threads": pool.in_flight,
        "queue": pool.queued,
        "active": pool.in_flight,
        "largest": pool.max_in_flight,
        "completed": pool.completed,
        "rejected": pool.rejected,
        "max": pool.max_thread_count,
    })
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

    async fn engine() -> (TempDir, Arc<IndexEngine>) {
        let dir = tempfile::tempdir().expect("tempdir");
        let engine = IndexEngine::open(
            SearchOptions::rooted_at(dir.path()),
            Arc::new(RwLock::new(ContainerCatalog::complete_product())),
            "testns",
            "node-state",
            SyncMode::Fdatasync,
        )
        .await
        .expect("engine opens");
        (dir, Arc::new(engine))
    }

    #[tokio::test]
    async fn state_routing_table_agrees_with_health() {
        let (_dir, engine) = engine().await;
        engine
            .create_index("one", &json!({ "settings": { "number_of_replicas": 1 } }))
            .await
            .expect("create");
        let state = state(engine.as_ref(), None, None).expect("state");
        let health = health::compute(engine.as_ref(), &["one".to_string()], HealthLevel::Cluster)
            .expect("health");
        assert_eq!(state["cluster_uuid"], engine.cluster_uuid().to_string());
        assert_eq!(state["master_node"], "node-state");
        assert_eq!(
            state["routing_table"]["indices"]["one"]["shards"]["0"][0]["state"],
            "STARTED"
        );
        assert_eq!(
            state["routing_table"]["indices"]["one"]["shards"]["0"][1]["state"],
            "UNASSIGNED"
        );
        assert_eq!(
            state["routing_nodes"]["unassigned"].as_array().map(Vec::len),
            Some(health.body["unassigned_shards"].as_u64().unwrap() as usize),
            "routing nodes and health count the same unassigned copies"
        );
    }

    #[tokio::test]
    async fn state_metric_selection_is_validated_by_name() {
        let (_dir, engine) = engine().await;
        let selected = state(engine.as_ref(), Some("metadata,routing_table"), None).expect("state");
        assert!(selected.get("nodes").is_none());
        assert!(selected.get("routing_table").is_some());
        let error = state(engine.as_ref(), Some("unknown_metric"), None).unwrap_err();
        assert!(error.to_string().contains("unknown_metric"));
    }

    #[tokio::test]
    async fn settings_are_durable_and_reset_with_null() {
        let dir = tempfile::tempdir().expect("tempdir");
        let catalog = Arc::new(RwLock::new(ContainerCatalog::complete_product()));
        let first = IndexEngine::open(
            SearchOptions::rooted_at(dir.path()),
            Arc::clone(&catalog),
            "testns",
            "node-state",
            SyncMode::Fdatasync,
        )
        .await
        .expect("engine opens");
        first
            .put_cluster_settings(&json!({ "persistent": { "search.max_buckets": 4096 } }))
            .expect("put");
        assert_eq!(first.effective_max_buckets(), 4096);
        drop(first);

        let second = IndexEngine::open(
            SearchOptions::rooted_at(dir.path()),
            catalog,
            "testns",
            "node-state",
            SyncMode::Fdatasync,
        )
        .await
        .expect("reopen");
        assert_eq!(second.effective_max_buckets(), 4096);
        assert_eq!(
            second.get_cluster_settings(true)["persistent"]["search.max_buckets"],
            4096
        );
        second
            .put_cluster_settings(&json!({ "persistent": { "search.max_buckets": null } }))
            .expect("reset");
        assert_eq!(second.effective_max_buckets(), SearchOptions::default().max_buckets);
    }

    #[tokio::test]
    async fn unknown_and_static_settings_are_refused_by_name() {
        let (_dir, engine) = engine().await;
        let unknown = engine
            .put_cluster_settings(&json!({ "persistent": { "foo.bar": 1 } }))
            .unwrap_err();
        assert!(unknown.to_string().contains("foo.bar"));
        let static_key = engine
            .put_cluster_settings(&json!({ "persistent": { "cluster.name": "other" } }))
            .unwrap_err();
        assert!(static_key.to_string().contains("static"));
    }

    #[tokio::test]
    async fn nested_keys_flatten_and_nest_back() {
        let (_dir, engine) = engine().await;
        engine
            .put_cluster_settings(&json!({
                "persistent": { "cluster": { "blocks": { "read_only": true } } }
            }))
            .expect("put");
        assert!(engine.read_only_block());
        let flat = engine.get_cluster_settings(true);
        assert_eq!(flat["persistent"]["cluster.blocks.read_only"], true);
        let nested = engine.get_cluster_settings(false);
        assert_eq!(
            nested["persistent"]["cluster"]["blocks"]["read_only"],
            true
        );
    }

    #[tokio::test]
    async fn cluster_stats_reports_real_counters_and_no_jvm_section() {
        let (_dir, engine) = engine().await;
        engine
            .create_index("stat", &json!({ "settings": { "number_of_replicas": 0 } }))
            .await
            .expect("create");
        let stats = cluster_stats(engine.as_ref()).expect("stats");
        assert_eq!(stats["indices"]["count"], 1);
        assert_eq!(stats["indices"]["shards"]["primaries"], 1);
        assert!(stats["nodes"]["process"]["thread_pool"]["search"]["max"]
            .as_u64()
            .unwrap()
            > 0);
        assert!(
            stats.get("jvm").is_none(),
            "no JVM section is fabricated on a Rust runtime"
        );
    }
}
