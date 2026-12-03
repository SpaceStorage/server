//! The implemented `_cat` set (`T185`; `FR-OS-1308/1309`).
//!
//! Eight endpoints — `indices`, `shards`, `nodes`, `health`, `aliases`,
//! `templates`, `count`, `segments` — all read from the same accessors the JSON
//! APIs use, so a row can never be a constant. Each table supports
//! `?format=json|yaml|text`, `?h=`, `?v` and `?help`; an unknown column is
//! refused by name.

use serde_json::{json, Map, Value};

use crate::error::SearchError;
use crate::index::IndexEngine;

use super::health::{self, HealthLevel};

/// The rendered body a route frames.
#[derive(Debug, Clone, PartialEq)]
pub enum CatOutput {
    Json(Value),
    Text(String),
}

/// The eight implemented `_cat` endpoints.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CatKind {
    Indices,
    Shards,
    Nodes,
    Health,
    Aliases,
    Templates,
    Count,
    Segments,
    Allocation,
    Fielddata,
    Master,
    NodeAttrs,
    PendingTasks,
    Plugins,
    Recovery,
    Repositories,
    Snapshots,
    ThreadPool,
}

impl CatKind {
    /// Every implemented endpoint, in the documented order.
    pub const ALL: &'static [CatKind] = &[
        CatKind::Indices,
        CatKind::Shards,
        CatKind::Nodes,
        CatKind::Health,
        CatKind::Aliases,
        CatKind::Templates,
        CatKind::Count,
        CatKind::Segments,
        CatKind::Allocation,
        CatKind::Fielddata,
        CatKind::Master,
        CatKind::NodeAttrs,
        CatKind::PendingTasks,
        CatKind::Plugins,
        CatKind::Recovery,
        CatKind::Repositories,
        CatKind::Snapshots,
        CatKind::ThreadPool,
    ];

    /// Parse the path segment after `_cat`.
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "indices" => Some(Self::Indices),
            "shards" => Some(Self::Shards),
            "nodes" => Some(Self::Nodes),
            "health" => Some(Self::Health),
            "aliases" => Some(Self::Aliases),
            "templates" => Some(Self::Templates),
            "count" => Some(Self::Count),
            "segments" => Some(Self::Segments),
            "allocation" => Some(Self::Allocation),
            "fielddata" => Some(Self::Fielddata),
            "master" => Some(Self::Master),
            "nodeattrs" => Some(Self::NodeAttrs),
            "pending_tasks" => Some(Self::PendingTasks),
            "plugins" => Some(Self::Plugins),
            "recovery" => Some(Self::Recovery),
            "repositories" => Some(Self::Repositories),
            "snapshots" => Some(Self::Snapshots),
            "thread_pool" => Some(Self::ThreadPool),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Indices => "indices",
            Self::Shards => "shards",
            Self::Nodes => "nodes",
            Self::Health => "health",
            Self::Aliases => "aliases",
            Self::Templates => "templates",
            Self::Count => "count",
            Self::Segments => "segments",
            Self::Allocation => "allocation",
            Self::Fielddata => "fielddata",
            Self::Master => "master",
            Self::NodeAttrs => "nodeattrs",
            Self::PendingTasks => "pending_tasks",
            Self::Plugins => "plugins",
            Self::Recovery => "recovery",
            Self::Repositories => "repositories",
            Self::Snapshots => "snapshots",
            Self::ThreadPool => "thread_pool",
        }
    }
}

const INDICES_COLUMNS: &[&str] = &[
    "health",
    "status",
    "index",
    "uuid",
    "pri",
    "rep",
    "docs.count",
    "docs.deleted",
    "store.size",
    "pri.store.size",
    "segments.count",
    "hidden",
];
const SHARDS_COLUMNS: &[&str] = &[
    "index",
    "shard",
    "prirep",
    "state",
    "docs",
    "store",
    "node",
    "unassigned.reason",
];
const NODES_COLUMNS: &[&str] = &[
    "id",
    "name",
    "ip",
    "port",
    "version",
    "node.role",
    "master",
    "shards",
    "docs",
    "store",
];
const HEALTH_COLUMNS: &[&str] = &[
    "status",
    "node.total",
    "node.data",
    "shards",
    "pri",
    "relo",
    "init",
    "unassign",
    "pending_tasks",
    "active_shards_percent",
];
const ALIASES_COLUMNS: &[&str] = &[
    "alias",
    "index",
    "filter",
    "routing.index",
    "routing.search",
    "is_write_index",
];
const TEMPLATES_COLUMNS: &[&str] = &["name", "index_patterns", "order", "version", "composed_of"];
const COUNT_COLUMNS: &[&str] = &["count", "epoch", "timestamp"];
const SEGMENTS_COLUMNS: &[&str] = &[
    "index",
    "shard",
    "prirep",
    "segment",
    "generation",
    "docs.count",
    "docs.deleted",
    "size",
    "committed",
];
const ALLOCATION_COLUMNS: &[&str] = &[
    "shards",
    "shards.undesired",
    "write_load",
    "disk.indices",
    "disk.used",
    "disk.avail",
    "disk.total",
    "disk.percent",
    "host",
    "ip",
    "node",
];
const FIELDDATA_COLUMNS: &[&str] = &["id", "host", "ip", "node", "field", "size"];
const MASTER_COLUMNS: &[&str] = &["id", "host", "ip", "node"];
const NODEATTRS_COLUMNS: &[&str] = &[
    "node",
    "id",
    "pid",
    "host",
    "ip",
    "port",
    "attr",
    "value",
];
const PENDING_TASKS_COLUMNS: &[&str] = &[
    "insert_order",
    "priority",
    "source",
    "time_in_queue",
    "executing",
];
const PLUGINS_COLUMNS: &[&str] = &["name", "component", "version", "description"];
const RECOVERY_COLUMNS: &[&str] = &[
    "index",
    "shard",
    "time",
    "type",
    "stage",
    "source_host",
    "source_node",
    "target_host",
    "target_node",
    "repository",
    "snapshot",
    "files",
    "files_recovered",
    "files_percent",
    "files_total",
    "bytes",
    "bytes_recovered",
    "bytes_percent",
    "bytes_total",
    "translog_ops",
    "translog_ops_recovered",
    "translog_ops_percent",
];
const REPOSITORIES_COLUMNS: &[&str] = &["id", "type"];
const SNAPSHOTS_COLUMNS: &[&str] = &[
    "id",
    "repository",
    "status",
    "start_epoch",
    "start_time",
    "end_epoch",
    "end_time",
    "duration",
    "indices",
    "successful_shards",
    "failed_shards",
    "total_shards",
];
const THREAD_POOL_COLUMNS: &[&str] = &["node_name", "name", "active", "queue", "rejected"];

/// The columns and rows one `_cat` call produces.
#[derive(Debug, Clone, PartialEq)]
pub struct CatTable {
    pub kind: CatKind,
    pub columns: &'static [&'static str],
    pub rows: Vec<Value>,
}

impl CatTable {
    pub fn new(kind: CatKind) -> Self {
        let columns = match kind {
            CatKind::Indices => INDICES_COLUMNS,
            CatKind::Shards => SHARDS_COLUMNS,
            CatKind::Nodes => NODES_COLUMNS,
            CatKind::Health => HEALTH_COLUMNS,
            CatKind::Aliases => ALIASES_COLUMNS,
            CatKind::Templates => TEMPLATES_COLUMNS,
            CatKind::Count => COUNT_COLUMNS,
            CatKind::Segments => SEGMENTS_COLUMNS,
            CatKind::Allocation => ALLOCATION_COLUMNS,
            CatKind::Fielddata => FIELDDATA_COLUMNS,
            CatKind::Master => MASTER_COLUMNS,
            CatKind::NodeAttrs => NODEATTRS_COLUMNS,
            CatKind::PendingTasks => PENDING_TASKS_COLUMNS,
            CatKind::Plugins => PLUGINS_COLUMNS,
            CatKind::Recovery => RECOVERY_COLUMNS,
            CatKind::Repositories => REPOSITORIES_COLUMNS,
            CatKind::Snapshots => SNAPSHOTS_COLUMNS,
            CatKind::ThreadPool => THREAD_POOL_COLUMNS,
        };
        Self {
            kind,
            columns,
            rows: Vec::new(),
        }
    }

    pub fn push(&mut self, row: Value) {
        self.rows.push(row);
    }
}

/// Resolve the `?h=` selection and refuse an unknown column naming the set.
fn selected_columns<'a>(
    table: &'a CatTable,
    h: Option<&str>,
) -> Result<Vec<&'a str>, SearchError> {
    let Some(h) = h else {
        return Ok(table.columns.to_vec());
    };
    let mut selected = Vec::new();
    for raw in h.split(',') {
        let raw = raw.trim();
        if raw.is_empty() {
            continue;
        }
        match table.columns.iter().find(|column| **column == raw) {
            Some(column) => selected.push(*column),
            None => {
                return Err(SearchError::IllegalArgument {
                    reason: format!(
                        "column [{raw}] is not in the _cat/{} set [{}]",
                        table.kind.name(),
                        table.columns.join(", ")
                    ),
                })
            }
        }
    }
    if selected.is_empty() {
        return Err(SearchError::IllegalArgument {
            reason: format!("_cat/{} [h] selected no columns", table.kind.name()),
        });
    }
    Ok(selected)
}

/// One cell as text (`null` is empty, like the real `_cat` output).
pub fn cell(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string(),
    }
}

/// Render YAML by hand: one mapping per row, columns in `?h=` order.
fn render_yaml(table: &CatTable, columns: &[&str]) -> String {
    let mut out = String::new();
    for row in &table.rows {
        for (index, column) in columns.iter().enumerate() {
            let prefix = if index == 0 { "- " } else { "  " };
            let value = match row.get(*column) {
                Some(Value::String(text)) => text.clone(),
                Some(Value::Null) | None => "null".to_string(),
                Some(other) => other.to_string(),
            };
            out.push_str(&format!("{prefix}{column}: {value}\n"));
        }
    }
    if out.is_empty() {
        out.push_str("[]\n");
    }
    out
}

fn render_text(table: &CatTable, columns: &[&str], verbose: bool) -> String {
    let mut out = String::new();
    if verbose {
        out.push_str(&columns.join(" "));
        out.push('\n');
    }
    for row in &table.rows {
        let line: Vec<String> = columns
            .iter()
            .map(|column| cell(row.get(*column)))
            .collect();
        out.push_str(&line.join(" "));
        out.push('\n');
    }
    out
}

/// Render a built table under the documented `?format=`, `?h=`, `?v` and
/// `?help` parameters.
pub fn render(
    table: &CatTable,
    format: Option<&str>,
    h: Option<&str>,
    verbose: bool,
    help: bool,
) -> Result<CatOutput, SearchError> {
    let format = format.unwrap_or("text");
    if !matches!(format, "json" | "yaml" | "text") {
        return Err(SearchError::UnsupportedOperation {
            clause: "format".into(),
            detail: format!("_cat/{} [format] accepts json|yaml|text, got [{format}]", table.kind.name()),
        });
    }
    if help {
        if format == "json" {
            let rows: Vec<Value> = table
                .columns
                .iter()
                .map(|column| json!({ "name": column }))
                .collect();
            return Ok(CatOutput::Json(Value::Array(rows)));
        }
        let text: String = table
            .columns
            .iter()
            .map(|column| format!("{column}\n"))
            .collect();
        return Ok(CatOutput::Text(text));
    }
    let columns = selected_columns(table, h)?;
    match format {
        "json" => {
            let rows: Vec<Value> = table
                .rows
                .iter()
                .map(|row| {
                    let mut object = Map::new();
                    for column in &columns {
                        object.insert(
                            (*column).to_string(),
                            row.get(*column).cloned().unwrap_or(Value::Null),
                        );
                    }
                    Value::Object(object)
                })
                .collect();
            Ok(CatOutput::Json(Value::Array(rows)))
        }
        "yaml" => Ok(CatOutput::Text(render_yaml(table, &columns))),
        _ => Ok(CatOutput::Text(render_text(table, &columns, verbose))),
    }
}

/// Resolve an optional `{index}` expression (`None` means every index).
fn resolve(engine: &IndexEngine, index: Option<&str>) -> Result<Vec<String>, SearchError> {
    match index {
        Some(expression) => engine.resolve_names(
            expression,
            crate::index::resolve::ExpandOptions {
                expand_wildcards: crate::index::resolve::ExpandWildcards::ALL,
                ignore_unavailable: false,
                allow_no_indices: false,
            },
        ),
        None => Ok(engine.index_names()),
    }
}

/// Build the table for one endpoint.
pub fn table(
    engine: &IndexEngine,
    kind: CatKind,
    index: Option<&str>,
) -> Result<CatTable, SearchError> {
    let mut table = CatTable::new(kind);
    match kind {
        CatKind::Indices => {
            for name in resolve(engine, index)? {
                table.push(engine.index_stats(&name)?.to_json());
            }
        }
        CatKind::Shards => {
            for name in resolve(engine, index)? {
                let stats = engine.index_stats(&name)?;
                for shard in &stats.shards {
                    let (state, node) = match shard.state {
                        "active" => ("STARTED", engine.node_id().to_string()),
                        "red" => ("UNASSIGNED", String::new()),
                        _ => ("CLOSED", String::new()),
                    };
                    table.push(json!({
                        "index": name,
                        "shard": shard.shard_id,
                        "prirep": "p",
                        "state": state,
                        "docs": shard.docs,
                        "store": shard.store_bytes,
                        "node": node,
                        "unassigned.reason": if state == "UNASSIGNED" {
                            json!("NODE_LEFT")
                        } else {
                            Value::Null
                        },
                    }));
                    for _ in 0..stats.replicas {
                        table.push(json!({
                            "index": name,
                            "shard": shard.shard_id,
                            "prirep": "r",
                            "state": "UNASSIGNED",
                            "docs": 0,
                            "store": 0,
                            "node": "",
                            "unassigned.reason": "REPLICA_NOT_ALLOCATED",
                        }));
                    }
                }
            }
        }
        CatKind::Nodes => {
            let total = engine.stats_json(&[])?;
            table.push(json!({
                "id": engine.node_id(),
                "name": engine.node_id(),
                "ip": "127.0.0.1",
                "port": "9300",
                "version": engine.version_band().version_object()["number"],
                "node.role": "dim",
                "master": "*",
                "shards": total["_shards"]["total"],
                "docs": total["_all"]["total"]["docs"]["count"],
                "store": total["_all"]["total"]["store"]["size_in_bytes"],
            }));
        }
        CatKind::Health => {
            let names = resolve(engine, index)?;
            let health = health::compute(engine, &names, HealthLevel::Cluster)?;
            let status = health.status.as_str();
            let body = &health.body;
            table.push(json!({
                "status": status,
                "node.total": body["number_of_nodes"],
                "node.data": body["number_of_data_nodes"],
                "shards": body["active_shards"],
                "pri": body["active_primary_shards"],
                "relo": body["relocating_shards"],
                "init": body["initializing_shards"],
                "unassign": body["unassigned_shards"],
                "pending_tasks": body["number_of_pending_tasks"],
                "active_shards_percent": body["active_shards_percent_as_number"],
            }));
        }
        CatKind::Aliases => {
            for name in resolve(engine, index)? {
                let metadata = engine.index(&name)?.metadata();
                for (alias, body) in &metadata.aliases {
                    table.push(json!({
                        "alias": alias,
                        "index": name,
                        "filter": body.get("filter").cloned().unwrap_or(Value::Null),
                        "routing.index": body.get("routing").cloned().unwrap_or(Value::Null),
                        "routing.search": body.get("routing").cloned().unwrap_or(Value::Null),
                        "is_write_index": body.get("is_write_index").cloned().unwrap_or(Value::Null),
                    }));
                }
            }
        }
        CatKind::Templates => {
            let response = engine.index_templates_json(None)?;
            if let Some(rows) = response.get("index_templates").and_then(Value::as_array) {
                for row in rows {
                    let template = &row["index_template"];
                    table.push(json!({
                        "name": row["name"],
                        "index_patterns": template["index_patterns"],
                        "order": template["priority"],
                        "version": template.get("version").cloned().unwrap_or(Value::Null),
                        "composed_of": template.get("composed_of").cloned().unwrap_or_else(|| json!([])),
                    }));
                }
            }
        }
        CatKind::Count => {
            let names = resolve(engine, index)?;
            let mut count = 0u64;
            for name in &names {
                count += engine.index_stats(name)?.docs;
            }
            let now = super::epoch_millis();
            table.push(json!({
                "count": count,
                "epoch": now / 1000,
                "timestamp": format!("{}.{:03}Z", now / 1000, now % 1000),
            }));
        }
        CatKind::Segments => {
            let names = resolve(engine, index)?;
            let response = engine.segments_json(&names)?;
            if let Some(indices) = response.get("indices").and_then(Value::as_object) {
                for (index, body) in indices {
                    let Some(shards) = body.get("shards").and_then(Value::as_object) else {
                        continue;
                    };
                    for (shard, rows) in shards {
                        let Some(row) = rows.get(0) else { continue };
                        let Some(segments) = row.get("segments").and_then(Value::as_object) else {
                            continue;
                        };
                        for (segment, detail) in segments {
                            table.push(json!({
                                "index": index,
                                "shard": shard,
                                "prirep": "p",
                                "segment": segment,
                                "generation": detail["generation"],
                                "docs.count": detail["num_docs"],
                                "docs.deleted": detail["deleted_docs"],
                                "size": detail["size_in_bytes"],
                                "committed": detail["committed"],
                            }));
                        }
                    }
                }
            }
        }
        CatKind::Allocation => {
            // One row for the one process. `disk.used`/`disk.avail`/`disk.total`
            // describe the host filesystem, which this runtime does not sample,
            // so they stay `null` rather than inventing a capacity; `disk.indices`
            // is the real store byte count from the shard table.
            let names = resolve(engine, index)?;
            let mut shards = 0u64;
            let mut bytes = 0u64;
            for name in &names {
                let stats = engine.index_stats(name)?;
                shards += stats.shards.len() as u64;
                bytes = bytes.saturating_add(stats.store_bytes);
            }
            table.push(json!({
                "shards": shards,
                "shards.undesired": 0,
                "write_load": Value::Null,
                "disk.indices": bytes,
                "disk.used": Value::Null,
                "disk.avail": Value::Null,
                "disk.total": Value::Null,
                "disk.percent": Value::Null,
                "host": "127.0.0.1",
                "ip": "127.0.0.1",
                "node": engine.node_id(),
            }));
        }
        CatKind::Fielddata => {
            // This engine keeps no fielddata cache: every aggregation reads the
            // segment dictionaries per request. There is therefore no field to
            // report a resident size for, and the table is honestly empty.
        }
        CatKind::Master => {
            table.push(json!({
                "id": engine.node_id(),
                "host": "127.0.0.1",
                "ip": "127.0.0.1",
                "node": engine.node_id(),
            }));
        }
        CatKind::NodeAttrs => {
            // No custom node attributes are configured; the documented
            // `entrypoints`/`namespace` attributes are reported by
            // `GET /_nodes` and are not `nodeattr` rows.
        }
        CatKind::PendingTasks => {
            // The cluster is one process with no separate master election, so
            // there is no pending-task queue to drain (`OS-D13-016`).
        }
        CatKind::Plugins => {
            // No plugin ZIPs are installed; `GET /_nodes/plugins` reports the
            // same empty set and the native subsystems are modules, not plugins.
        }
        CatKind::Recovery => {
            let names = resolve(engine, index)?;
            let response = engine.recovery_json(&names)?;
            let mut index_sizes = std::collections::BTreeMap::new();
            for name in &names {
                let stats = engine.index_stats(name)?;
                for shard in &stats.shards {
                    index_sizes.insert(
                        (name.clone(), shard.shard_id),
                        shard.store_bytes,
                    );
                }
            }
            if let Some(indices) = response.get("indices").and_then(Value::as_object) {
                for (index, body) in indices {
                    let Some(shards) = body.get("shards").and_then(Value::as_object) else {
                        continue;
                    };
                    for (shard, rows) in shards {
                        let Some(row) = rows.get(0) else { continue };
                        let shard_id = row["id"].as_u64().unwrap_or(0) as u32;
                        let bytes = index_sizes
                            .get(&(index.clone(), shard_id))
                            .copied()
                            .unwrap_or(0);
                        let files = row["files"]["total"].as_u64().unwrap_or(0);
                        table.push(json!({
                            "index": index,
                            "shard": shard,
                            "time": format!("{}ms", row["time_in_millis"].as_u64().unwrap_or(0)),
                            "type": row["type"],
                            "stage": row["stage"],
                            "source_host": Value::Null,
                            "source_node": Value::Null,
                            "target_host": "127.0.0.1",
                            "target_node": engine.node_id(),
                            "repository": Value::Null,
                            "snapshot": Value::Null,
                            "files": files,
                            "files_recovered": row["files"]["recovered"],
                            "files_percent": "100.0%",
                            "files_total": files,
                            "bytes": bytes,
                            "bytes_recovered": bytes,
                            "bytes_percent": "100.0%",
                            "bytes_total": bytes,
                            "translog_ops": row["recovered_records"],
                            "translog_ops_recovered": row["recovered_records"],
                            "translog_ops_percent": "100.0%",
                        }));
                    }
                }
            }
        }
        CatKind::Repositories => {
            let response = engine.repositories_json(None)?;
            if let Some(repositories) = response.as_object() {
                for (name, body) in repositories {
                    table.push(json!({
                        "id": name,
                        "type": body["type"],
                    }));
                }
            }
        }
        CatKind::Snapshots => {
            let response = engine.repositories_json(None)?;
            let Some(repositories) = response.as_object() else {
                return Ok(table);
            };
            if let Some(filter) = index {
                // `_cat/snapshots/{repository}` names one repository; an unknown
                // name keeps the documented `404` instead of an empty table.
                if !repositories.contains_key(filter) {
                    return Err(SearchError::ResourceNotFound {
                        kind: "repository".into(),
                        name: filter.to_string(),
                    });
                }
            }
            for name in repositories.keys() {
                if index.is_some_and(|filter| filter != name) {
                    continue;
                }
                let listed = engine
                    .snapshot_json(name, None)?
                    .get("snapshots")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                for snapshot in listed {
                    let start = snapshot["start_time_in_millis"].as_u64().unwrap_or(0);
                    let end = snapshot["end_time_in_millis"].as_u64().unwrap_or(0);
                    let indices: Vec<String> = snapshot["indices"]
                        .as_array()
                        .map(|rows| {
                            rows.iter()
                                .filter_map(|row| row.as_str().map(str::to_string))
                                .collect()
                        })
                        .unwrap_or_default();
                    table.push(json!({
                        "id": snapshot["snapshot"],
                        "repository": name,
                        "status": snapshot["state"],
                        "start_epoch": start / 1000,
                        "start_time": super::format_epoch(start),
                        "end_epoch": end / 1000,
                        "end_time": super::format_epoch(end),
                        "duration": format!(
                            "{}ms",
                            snapshot["duration_in_millis"].as_u64().unwrap_or(0)
                        ),
                        "indices": indices.join(","),
                        "successful_shards": snapshot["shards"]["successful"],
                        "failed_shards": snapshot["shards"]["failed"],
                        "total_shards": snapshot["shards"]["total"],
                    }));
                }
            }
        }
        CatKind::ThreadPool => {
            // The one real pool is the bounded shard-IO seam; its counters are
            // the same ones `_nodes/stats/thread_pool` reports.
            let pool = crate::store::blocking::pool_stats();
            table.push(json!({
                "node_name": engine.node_id(),
                "name": "search",
                "active": pool.in_flight,
                "queue": pool.queued,
                "rejected": pool.rejected,
            }));
        }
    }
    Ok(table)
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
            "node-cat",
            SyncMode::Fdatasync,
        )
        .await
        .expect("engine opens");
        (dir, engine)
    }

    #[tokio::test]
    async fn json_text_and_yaml_carry_the_same_cells() {
        let (_dir, engine) = engine().await;
        engine
            .create_index("cat", &json!({ "settings": { "number_of_replicas": 1 } }))
            .await
            .expect("create");
        let table = table(&engine, CatKind::Health, None).expect("table");

        let json = render(&table, Some("json"), None, false, false).expect("json");
        let CatOutput::Json(rows) = json else { panic!("json format") };
        assert_eq!(rows[0]["status"], "yellow");

        let text = render(&table, Some("text"), None, true, false).expect("text");
        let CatOutput::Text(text) = text else { panic!("text format") };
        assert!(text.starts_with("status "), "{text}");
        assert!(text.lines().nth(1).unwrap().starts_with("yellow "));

        let yaml = render(&table, Some("yaml"), Some("status,shards"), false, false).expect("yaml");
        let CatOutput::Text(yaml) = yaml else { panic!("yaml format") };
        assert!(yaml.starts_with("- status: yellow\n  shards: 1\n"), "{yaml}");
    }

    #[tokio::test]
    async fn h_selects_columns_and_unknown_columns_are_named() {
        let (_dir, engine) = engine().await;
        let table = table(&engine, CatKind::Indices, None).expect("table");
        let error = render(&table, Some("json"), Some("nope"), false, false).unwrap_err();
        assert!(error.to_string().contains("nope"));
        let help = render(&table, Some("json"), None, false, true).expect("help");
        let CatOutput::Json(rows) = help else { panic!() };
        assert!(rows.as_array().unwrap().len() > 3);
    }

    #[tokio::test]
    async fn shard_rows_carry_primary_and_unassigned_replica_rows() {
        let (_dir, engine) = engine().await;
        engine
            .create_index("sharded", &json!({ "settings": { "number_of_replicas": 1 } }))
            .await
            .expect("create");
        let table = table(&engine, CatKind::Shards, None).expect("table");
        assert_eq!(table.rows.len(), 2);
        assert_eq!(table.rows[0]["prirep"], "p");
        assert_eq!(table.rows[0]["state"], "STARTED");
        assert_eq!(table.rows[1]["prirep"], "r");
        assert_eq!(table.rows[1]["state"], "UNASSIGNED");
        assert_eq!(table.rows[1]["unassigned.reason"], "REPLICA_NOT_ALLOCATED");
    }

    #[tokio::test]
    async fn the_ten_new_tables_come_from_real_accessors() {
        let (dir, engine) = engine().await;
        engine
            .create_index("tabled", &json!({ "settings": { "number_of_replicas": 1 } }))
            .await
            .expect("create");
        engine
            .index_document(
                "tabled",
                Some("1"),
                &json!({ "n": 1 }),
                &crate::index::WriteParams {
                    refresh: crate::index::RefreshPolicy::True,
                    ..crate::index::WriteParams::default()
                },
            )
            .await
            .expect("index doc");

        let master = table(&engine, CatKind::Master, None).expect("master");
        assert_eq!(master.rows.len(), 1);
        assert_eq!(master.rows[0]["node"], engine.node_id());

        // Tables whose surface genuinely has no rows in this product.
        for kind in [
            CatKind::Fielddata,
            CatKind::NodeAttrs,
            CatKind::PendingTasks,
            CatKind::Plugins,
        ] {
            let empty = table(&engine, kind, None).expect("empty table");
            assert!(
                empty.rows.is_empty(),
                "{} must be honestly empty",
                kind.name()
            );
        }

        let allocation = table(&engine, CatKind::Allocation, None).expect("allocation");
        assert_eq!(allocation.rows.len(), 1);
        assert_eq!(allocation.rows[0]["shards"], 1);
        assert!(allocation.rows[0]["disk.indices"].as_u64().unwrap() > 0);
        // A capacity this runtime does not sample stays null, not invented.
        assert_eq!(allocation.rows[0]["disk.total"], Value::Null);

        let threads = table(&engine, CatKind::ThreadPool, None).expect("thread_pool");
        assert_eq!(threads.rows.len(), 1);
        assert_eq!(threads.rows[0]["name"], "search");
        assert!(threads.rows[0]["active"].is_number());
        assert!(threads.rows[0]["rejected"].is_number());

        let recovery = table(&engine, CatKind::Recovery, None).expect("recovery");
        assert_eq!(recovery.rows.len(), 1);
        assert_eq!(recovery.rows[0]["index"], "tabled");
        assert_eq!(recovery.rows[0]["stage"], "DONE");
        assert_eq!(recovery.rows[0]["files"], 1);

        let repositories = table(&engine, CatKind::Repositories, None).expect("repositories");
        assert!(repositories.rows.is_empty(), "no repository is registered yet");

        let location = dir.path().join("repo");
        std::fs::create_dir_all(&location).expect("repo dir");
        engine
            .put_repository(
                "primary",
                &json!({ "type": "fs", "settings": { "location": location } }),
            )
            .await
            .expect("repository");
        engine
            .create_snapshot("primary", "snap-1", None)
            .await
            .expect("snapshot");

        let repositories = table(&engine, CatKind::Repositories, None).expect("repositories");
        assert_eq!(repositories.rows.len(), 1);
        assert_eq!(repositories.rows[0]["id"], "primary");
        assert_eq!(repositories.rows[0]["type"], "fs");

        let snapshots = table(&engine, CatKind::Snapshots, None).expect("snapshots");
        assert_eq!(snapshots.rows.len(), 1);
        assert_eq!(snapshots.rows[0]["id"], "snap-1");
        assert_eq!(snapshots.rows[0]["repository"], "primary");
        assert_eq!(snapshots.rows[0]["status"], "SUCCESS");
        assert_eq!(snapshots.rows[0]["indices"], "tabled");
        assert_eq!(snapshots.rows[0]["total_shards"], 1);

        let scoped = table(&engine, CatKind::Snapshots, Some("primary")).expect("scoped");
        assert_eq!(scoped.rows.len(), 1);
        let missing = table(&engine, CatKind::Snapshots, Some("nope")).unwrap_err();
        assert!(missing.to_string().contains("nope"), "{missing}");
    }

    #[tokio::test]
    async fn count_and_segments_come_from_the_real_counters() {
        let (_dir, engine) = engine().await;
        engine
            .create_index("counted", &json!({}))
            .await
            .expect("create");
        engine
            .index_document(
                "counted",
                Some("1"),
                &json!({ "n": 1 }),
                &crate::index::WriteParams {
                    refresh: crate::index::RefreshPolicy::True,
                    ..crate::index::WriteParams::default()
                },
            )
            .await
            .expect("index doc");
        let count = table(&engine, CatKind::Count, None).expect("count");
        assert_eq!(count.rows[0]["count"], 1);
        let segments = table(&engine, CatKind::Segments, None).expect("segments");
        assert!(!segments.rows.is_empty());
        assert_eq!(segments.rows[0]["docs.count"], 1);
    }
}
