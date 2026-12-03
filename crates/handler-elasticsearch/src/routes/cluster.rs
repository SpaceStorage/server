//! `_cluster/*`, `_nodes/*`, `_cat/*` and `_plugins` (`T183`–`T185`, `T190`;
//! `FR-OS-1301…1309/1317`).
//!
//! Every value comes from the real engine state through
//! [`spacestorage_search::cluster`]: health aggregates the shard table, state and
//! stats read the published segment generations, node stats read the process and
//! blocking-pool counters, and each `_cat` row is a projection of the same
//! accessors the JSON APIs use.

use std::time::Duration;

use serde_json::{json, Value};
use spacestorage_search::cluster::cat::{self, CatOutput};
pub use spacestorage_search::cluster::cat::CatKind;
use spacestorage_search::cluster::health::{
    self, ClusterHealth, HealthLevel, HealthStatus, DEFAULT_TIMEOUT,
};
use spacestorage_search::cluster::{nodes, state};

use crate::http::errors::HttpError;
use crate::routes::{RouteContext, RouteReply};

fn parse_level(context: &RouteContext<'_>) -> Result<HealthLevel, HttpError> {
    let raw = context.query.get("level").unwrap_or("cluster");
    HealthLevel::parse(raw).ok_or_else(|| {
        HttpError::bad_request(format!(
            "parameter [level] accepts cluster|indices|shards, got [{raw}]"
        ))
    })
}

fn parse_timeout(raw: Option<&str>) -> Result<Duration, HttpError> {
    let Some(raw) = raw else {
        return Ok(DEFAULT_TIMEOUT);
    };
    let (digits, multiplier) = if let Some(value) = raw.strip_suffix("ms") {
        (value, 1u64)
    } else if let Some(value) = raw.strip_suffix('s') {
        (value, 1_000)
    } else if let Some(value) = raw.strip_suffix('m') {
        (value, 60_000)
    } else {
        (raw, 1)
    };
    let millis: u64 = digits.parse().map_err(|_| {
        HttpError::bad_request(format!(
            "parameter [timeout] accepts a duration like [30s] or [500ms], got [{raw}]"
        ))
    })?;
    Ok(Duration::from_millis(millis.saturating_mul(multiplier)))
}

fn index_expression(context: &RouteContext<'_>) -> Result<Vec<String>, HttpError> {
    let Some(expression) = context.params.get("index") else {
        return Ok(context.engine.index_names());
    };
    context
        .engine
        .resolve_names(
            expression,
            spacestorage_search::index::resolve::ExpandOptions {
                expand_wildcards: spacestorage_search::index::resolve::ExpandWildcards::ALL,
                ignore_unavailable: false,
                allow_no_indices: false,
            },
        )
        .map_err(HttpError::from)
}

/// `GET /_cluster/health[/{index}]` (`FR-OS-1301/1317`). Status is derived from
/// each index's real shard table, never a constant. `wait_for_status` polls the
/// same derivation with a deadline and honours task cancellation.
pub async fn health(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&["level", "wait_for_status", "timeout", "local", "master_timeout"])?;
    let level = parse_level(context)?;
    let names = index_expression(context)?;
    if context.params.contains_key("index") && names.is_empty() {
        return Err(HttpError::not_found("no index matches the health expression"));
    }
    let health: ClusterHealth = match context.query.get("wait_for_status") {
        Some(raw) => {
            let requested = HealthStatus::parse(raw).ok_or_else(|| {
                HttpError::bad_request(format!(
                    "parameter [wait_for_status] accepts green|yellow|red, got [{raw}]"
                ))
            })?;
            let timeout = parse_timeout(context.query.get("timeout"))?;
            health::wait_for_status(
                &context.engine,
                &names,
                level,
                requested,
                timeout,
                context.cancel,
            )
            .await
        }
        None => health::compute(&context.engine, &names, level),
    }
    .map_err(HttpError::from)?;
    Ok(RouteReply::json(200, health.body))
}

/// `GET /_cluster/state[/{metric}[/{index}]]` (`FR-OS-1302`). The document is
/// the same metadata/routing table `_cluster/health` reads, so the two agree.
pub fn state(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&["local", "master_timeout", "flat_settings"])?;
    let metric = context.params.get("metric").map(String::as_str);
    let index = context.params.get("index").map(String::as_str);
    let body = state::state(&context.engine, metric, index).map_err(HttpError::from)?;
    Ok(RouteReply::json(200, body))
}

/// `GET /_cluster/stats` (`FR-OS-1303`). Real index, document, segment and store
/// counters; the JVM section is absent rather than fabricated.
pub fn stats(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&["human", "level"])?;
    let body = state::cluster_stats(&context.engine).map_err(HttpError::from)?;
    Ok(RouteReply::json(200, body))
}

/// `POST /_cluster/reroute` (`FR-OS-1305/1606/1607`). The `010` placement
/// planner decides each command; `allocate_empty_primary` is applied for real,
/// and a command this single-node build cannot perform is a named `400`.
pub async fn reroute(context: &mut RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&["dry_run", "explain", "master_timeout", "timeout"])?;
    let body = context.json_body(true)?;
    let dry_run = match context.query.boolean("dry_run")? {
        Some(value) => value,
        None => body
            .get("dry_run")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    };
    let response = context
        .engine
        .reroute(&body, dry_run)
        .await
        .map_err(HttpError::from)?;
    Ok(RouteReply::json(200, response))
}

/// `GET|POST /_cluster/allocation/explain` (`FR-OS-1306/1615`). The deciders are
/// the real `010` planner plus the shard manifest, never a canned string.
pub fn allocation_explain(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&["include_yes_decisions", "include_disk_info"])?;
    let body = context.json_body(false)?;
    let response = context
        .engine
        .allocation_explain(&body)
        .map_err(HttpError::from)?;
    Ok(RouteReply::json(200, response))
}

fn flat_settings(context: &RouteContext<'_>) -> Result<bool, HttpError> {
    match context.query.get("flat_settings") {
        None => Ok(false),
        Some("true" | "") => Ok(true),
        Some("false") => Ok(false),
        Some(other) => Err(HttpError::bad_request(format!(
            "parameter [flat_settings] accepts true|false, got [{other}]"
        ))),
    }
}

/// `GET /_cluster/settings` (`FR-OS-1304`).
pub fn settings_get(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&["flat_settings", "master_timeout", "timeout", "include_defaults"])?;
    let flat = flat_settings(context)?;
    Ok(RouteReply::json(
        200,
        context.engine.get_cluster_settings(flat),
    ))
}

/// `PUT /_cluster/settings` (`FR-OS-1304`). Persistent and transient scopes,
/// `null` reset and validation of every dynamic key; static and unknown keys are
/// refused by name.
pub fn settings_put(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&["flat_settings", "master_timeout", "timeout"])?;
    let body = context.json_body(true)?;
    let response = context
        .engine
        .put_cluster_settings(&body)
        .map_err(HttpError::from)?;
    Ok(RouteReply::json(200, response))
}

/// `GET /_nodes[/{id}]` (`FR-OS-1309`).
pub fn nodes(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&["filter_path", "pretty"])?;
    let ids = context.params.get("id").map(String::as_str);
    let body = nodes::nodes_info(&context.engine, ids).map_err(HttpError::from)?;
    Ok(RouteReply::json(200, body))
}

/// `GET /_nodes/stats[/{id}/stats]` (`FR-OS-1303/1309`). Process, OS, thread-pool
/// and index counters mapped from the real runtime; no JVM section.
pub fn nodes_stats(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&["metric", "level", "types", "timeout"])?;
    let ids = context.params.get("id").map(String::as_str);
    let metric = context.query.get("metric");
    let body = nodes::nodes_stats(&context.engine, ids, metric).map_err(HttpError::from)?;
    Ok(RouteReply::json(200, body))
}

/// `GET|POST /_nodes/hot_threads` — a documented boundary. There is no JVM, so
/// there is no JVM thread dump to render (`OS-D13-012`).
pub fn hot_threads(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&["threads", "interval", "snapshots", "type", "ignore_idle_threads"])?;
    Err(HttpError::unsupported_operation(
        "_nodes/hot_threads is not applicable: this runtime is Tokio, not the JVM, and Tokio \
         does not expose a per-thread dump; the route is refused rather than fabricating one \
         (see capability matrix row OS-D13-012)",
    ))
}

/// `GET /_cat` — the implemented endpoint list (`T185`).
pub fn cat(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&["format", "h", "v", "help"])?;
    let rows: Vec<Value> = CatKind::ALL
        .iter()
        .map(|kind| json!({ "endpoint": format!("_cat/{}", kind.name()) }))
        .collect();
    match context.query.get("format").unwrap_or("json") {
        "json" => Ok(RouteReply::json(200, Value::Array(rows))),
        "text" | "yaml" => {
            let text: String = CatKind::ALL
                .iter()
                .map(|kind| format!("_cat/{}\n", kind.name()))
                .collect();
            Ok(RouteReply::text(200, text))
        }
        other => Err(HttpError::bad_request(format!(
            "parameter [format] accepts json|yaml|text, got [{other}]"
        ))),
    }
}

/// One of the eighteen `_cat` tables (`T185`, `T248`).
pub fn cat_kind(context: &RouteContext<'_>, kind: CatKind) -> Result<RouteReply, HttpError> {
    context.ensure_known(&["format", "h", "v", "help", "bytes", "time", "s"])?;
    // `_cat/snapshots/{repository}` scopes by repository; every other table
    // scopes by the `{index}` (or `{node}`/`{fields}`) segment, where a single
    // process has nothing to filter on.
    let index = match kind {
        CatKind::Snapshots => context.params.get("repository").map(String::as_str),
        _ => context.params.get("index").map(String::as_str),
    };
    let table = cat::table(&context.engine, kind, index).map_err(HttpError::from)?;
    let format = context.query.get("format");
    let h = context.query.get("h");
    let verbose = flag(context.query.get("v"));
    let help = flag(context.query.get("help"));
    let output =
        cat::render(&table, format, h, verbose, help).map_err(HttpError::from)?;
    Ok(match output {
        CatOutput::Json(value) => RouteReply::json(200, value),
        CatOutput::Text(text) => RouteReply::text(200, text),
    })
}

fn flag(raw: Option<&str>) -> bool {
    match raw {
        None => false,
        Some("false" | "0") => false,
        Some(_) => true,
    }
}

/// `GET /_plugins` — native subsystems only; no route is advertised that the
/// handler does not serve.
pub fn plugins(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&[])?;
    Ok(RouteReply::json(200, plugin_document()))
}

/// The native subsystem list, shared by `GET /_plugins` and
/// `GET /_nodes/plugins` (`T244`; FR-OS-112). A plugin is only listed when its
/// routes really exist, so the two documents cannot disagree.
fn plugin_document() -> Value {
    json!({
        "plugins": [],
        "modules": [
            { "name": "spacestorage-search", "native": true },
        ],
    })
}

/// `GET /_nodes/plugins` and `GET /_nodes/{id}/plugins` (`T244`; FR-OS-112).
pub fn nodes_plugins(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&["local", "master_timeout"])?;
    let node = context.engine.node_id();
    let ids = context.params.get("id").map(String::as_str);
    let selected = match ids {
        // `_all`, `*` and the one real node id all select the single node.
        None => true,
        Some("_all" | "*") => true,
        Some(id) => id == node,
    };
    let document = plugin_document();
    let mut nodes = serde_json::Map::new();
    if selected {
        nodes.insert(
            node.to_string(),
            json!({
                "name": node,
                "transport_address": "127.0.0.1:9300",
                "host": "127.0.0.1",
                "ip": "127.0.0.1",
                "plugins": document["plugins"],
                "modules": document["modules"],
            }),
        );
    }
    let total = nodes.len();
    Ok(RouteReply::json(
        200,
        json!({
            "cluster_name": spacestorage_search::cluster::cluster_name(),
            "_nodes": { "total": total, "successful": total, "failed": 0 },
            "nodes": nodes,
        }),
    ))
}
