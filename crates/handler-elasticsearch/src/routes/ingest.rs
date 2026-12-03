//! Ingest pipeline routes (`T170`; `FR-OS-1101`, `FR-OS-1103`, `FR-OS-1105`,
//! `FR-OS-1107`).
//!
//! Every route reads or writes the real pipeline registry in `IndexEngine`;
//! `_simulate` calls the same executor a write uses, so its `_source` is what
//! ingest would store. An unknown pipeline is a `404` naming it, never an empty
//! success body.

use serde_json::{json, Map, Value};
use spacestorage_search::ingest::processor::{EXTERNAL_PROCESSORS, PROCESSORS};

use crate::http::errors::HttpError;
use crate::routes::{RouteContext, RouteReply};

/// `GET /_ingest/pipeline`
pub fn list(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&[])?;
    let mut body = Map::new();
    for pipeline in context.engine.list_pipelines() {
        body.insert(pipeline.name.clone(), pipeline.to_json());
    }
    Ok(RouteReply::json(200, Value::Object(body)))
}

/// `GET /_ingest/pipeline/{id}`
pub fn get(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&[])?;
    let id = context.id()?;
    let pipeline = context.engine.get_pipeline(id).ok_or_else(|| {
        HttpError::not_found(format!("pipeline [{id}] does not exist"))
    })?;
    Ok(RouteReply::json(200, pipeline.to_json()))
}

/// `PUT|POST /_ingest/pipeline/{id}`
pub fn put(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&[])?;
    let id = context.id()?;
    let body = context.json_body(true)?;
    let acknowledged = context
        .engine
        .put_pipeline(id, &body)
        .map_err(HttpError::from)?;
    Ok(RouteReply::json(200, acknowledged))
}

/// `DELETE /_ingest/pipeline/{id}`
pub fn delete(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&[])?;
    let id = context.id()?;
    if !context.engine.delete_pipeline(id).map_err(HttpError::from)? {
        return Err(HttpError::not_found(format!(
            "pipeline [{id}] does not exist"
        )));
    }
    Ok(RouteReply::json(200, json!({ "acknowledged": true })))
}

/// `POST /_ingest/pipeline/_simulate` and
/// `POST /_ingest/pipeline/{id}/_simulate`.
///
/// `verbose: true` (body member or `?verbose`) adds the per-processor trace.
/// The simulated `_source` is produced by the same executor an index/bulk/
/// reindex write calls (`FR-OS-1107`, `SC-004`).
pub fn simulate(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&["verbose"])?;
    let body = context.json_body(true)?;
    let verbose = match body.get("verbose") {
        Some(Value::Bool(flag)) => *flag,
        Some(_) => {
            return Err(HttpError::parsing("[verbose] must be a boolean"));
        }
        None => context.query.boolean("verbose")?.unwrap_or(false),
    };
    let docs = body
        .get("docs")
        .ok_or_else(|| HttpError::parsing("_simulate needs a [docs] array"))?;
    let response = match context.params.get("id") {
        Some(id) => context
            .engine
            .simulate_stored_pipeline(id, docs, verbose)
            .map_err(HttpError::from)?,
        None => {
            let pipeline = body.get("pipeline").ok_or_else(|| {
                HttpError::parsing(
                    "_simulate needs a [pipeline] body or a /{id}/_simulate path",
                )
            })?;
            context
                .engine
                .simulate_inline_pipeline(pipeline, docs, verbose)
                .map_err(HttpError::from)?
        }
    };
    Ok(RouteReply::json(200, response))
}

/// `GET /_nodes/ingest` — the processor types and pipelines this node executes
/// (`FR-OS-1105`). Both lists come from the registry, not a constant.
pub fn nodes_ingest(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&[])?;
    let engine = &context.engine;
    let node_id = engine.node_id();
    let mut pipelines = Map::new();
    for pipeline in engine.list_pipelines() {
        let definition = pipeline.to_json();
        let processors = definition
            .get("processors")
            .cloned()
            .unwrap_or_else(|| json!([]));
        pipelines.insert(pipeline.name.clone(), processors);
    }
    // The map value is the processor list, matching the documented shape.
    let mut processors: Vec<Value> = PROCESSORS
        .iter()
        .map(|kind| json!({ "type": kind }))
        .collect();
    processors.extend(
        EXTERNAL_PROCESSORS
            .iter()
            .map(|kind| json!({ "type": kind, "unavailable": true })),
    );
    let node = json!({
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
        "ingest": {
            "processors": processors,
            "pipelines": pipelines,
        },
    });
    let mut nodes = Map::new();
    nodes.insert(node_id.to_string(), node);
    Ok(RouteReply::json(
        200,
        json!({
            "_nodes": { "total": 1, "successful": 1, "failed": 0 },
            "cluster_name": "spacestorage",
            "nodes": nodes,
        }),
    ))
}
