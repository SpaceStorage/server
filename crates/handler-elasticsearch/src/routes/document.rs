//! Document CRUD, `_mget`, `_bulk`, `_search`, `_count`, `_refresh`, `_flush`
//! and `_by_query` (`T063`, `T063a`, `T063b`).

use serde_json::{json, Value};
use spacestorage_search::index::by_query::{ByQueryParams, Conflicts};
use spacestorage_search::index::{OpType, RefreshPolicy};
use spacestorage_search::query::{parse_query, QueryNode, SourceFilter};

use crate::http::errors::HttpError;
use crate::router::QueryParams;
use crate::routes::{bad_argument, RouteContext, RouteReply};

// ---------------------------------------------------------------------------
// Single-document writes
// ---------------------------------------------------------------------------

/// `PUT|POST /{index}/_doc/{id}` and `POST /{index}/_doc`.
pub async fn index_doc(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    let params = context.write_params()?;
    let index = context.engine.resolve_write_target(context.index()?)
        .map_err(HttpError::from)?;
    let body = context.json_body(true)?;
    let id = context.params.get("id").map(String::as_str);
    let result = context
        .engine
        .index_document(&index, id, &body, &params)
        .await
        .map_err(HttpError::from)?;
    // `201` on create, `200` on update — the OpenSearch status contract.
    Ok(RouteReply::json(result.status(), result.to_json()))
}

/// `PUT|POST /{index}/_create/{id}` — create only (`409` when the id exists).
pub async fn create_doc(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    let mut params = context.write_params()?;
    params.op_type = OpType::Create;
    let index = context.engine.resolve_write_target(context.index()?)
        .map_err(HttpError::from)?;
    let id = context.id()?;
    let body = context.json_body(true)?;
    let result = context
        .engine
        .index_document(&index, Some(id), &body, &params)
        .await
        .map_err(HttpError::from)?;
    Ok(RouteReply::json(result.status(), result.to_json()))
}

/// `GET|HEAD /{index}/_doc/{id}`.
pub fn get_doc(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&["routing", "_source", "_source_includes", "_source_excludes"])?;
    let index = context.index()?;
    let id = context.id()?;
    let filter = source_filter(context.query)?;
    let result = context
        .engine
        .get_document(index, id, context.query.get("routing"))
        .map_err(HttpError::from)?;
    let status = if result.found { 200 } else { 404 };
    Ok(RouteReply::json(
        status,
        filter_source(result.to_json(), &filter),
    ))
}

/// `DELETE /{index}/_doc/{id}`.
pub async fn delete_doc(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    let params = context.write_params()?;
    let index = context.engine.resolve_write_target(context.index()?)
        .map_err(HttpError::from)?;
    let id = context.id()?;
    let result = context
        .engine
        .delete_document(&index, id, &params)
        .await
        .map_err(HttpError::from)?;
    Ok(RouteReply::json(result.status(), result.to_json()))
}

/// `POST /{index}/_update/{id}` — `doc`/`doc_as_upsert`/`detect_noop` only.
pub async fn update_doc(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    let params = context.write_params_with(&["retry_on_conflict"])?;
    let index = context.engine.resolve_write_target(context.index()?)
        .map_err(HttpError::from)?;
    let id = context.id()?;
    let body = context.json_body(true)?;
    let result = context
        .engine
        .update_document(&index, id, &body, &params)
        .await
        .map_err(HttpError::from)?;
    let status = match result.result {
        "created" => 201,
        "noop" | "updated" => 200,
        _ => result.status(),
    };
    Ok(RouteReply::json(status, result.to_json()))
}

// ---------------------------------------------------------------------------
// `_mget`
// ---------------------------------------------------------------------------

/// `GET|POST /_mget` and `/{index}/_mget`.
pub fn mget(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&["routing", "_source", "_source_includes", "_source_excludes"])?;
    let body = context.json_body(true)?;
    let object = body
        .as_object()
        .ok_or_else(|| HttpError::parsing("an _mget body must be an object"))?;
    let default_index = context.params.get("index").map(String::as_str);
    let default_routing = context.query.get("routing");
    let default_filter = source_filter(context.query)?;

    let mut docs = Vec::new();
    if let Some(ids) = object.get("ids") {
        let index = default_index.ok_or_else(|| {
            HttpError::bad_request("an _mget by [ids] needs /{index}/_mget or a body [index]")
        })?;
        let ids = ids
            .as_array()
            .ok_or_else(|| HttpError::parsing("[ids] must be an array"))?;
        for id in ids {
            let id = id
                .as_str()
                .ok_or_else(|| HttpError::parsing("[ids] entries must be strings"))?;
            docs.push(fetch_entry(
                context,
                index,
                id,
                default_routing,
                &default_filter,
            ));
        }
    } else if let Some(entries) = object.get("docs") {
        let entries = entries
            .as_array()
            .ok_or_else(|| HttpError::parsing("[docs] must be an array"))?;
        for entry in entries {
            let entry = entry
                .as_object()
                .ok_or_else(|| HttpError::parsing("each [docs] entry must be an object"))?;
            let index = entry
                .get("_index")
                .and_then(Value::as_str)
                .or(default_index)
                .ok_or_else(|| {
                    HttpError::bad_request(
                        "each [docs] entry needs [_index] or the route must name one",
                    )
                })?;
            let id = entry
                .get("_id")
                .and_then(Value::as_str)
                .ok_or_else(|| HttpError::bad_request("each [docs] entry needs [_id]"))?;
            let routing = entry
                .get("routing")
                .or_else(|| entry.get("_routing"))
                .and_then(Value::as_str)
                .or(default_routing);
            let filter = match entry.get("_source") {
                Some(value) => SourceFilter::from_json("/_source", value)
                    .map_err(HttpError::from)?,
                None => default_filter.clone(),
            };
            docs.push(fetch_entry(context, index, id, routing, &filter));
        }
    } else {
        return Err(HttpError::parsing(
            "an _mget body needs [ids] or [docs]",
        ));
    }

    Ok(RouteReply::json(200, json!({ "docs": docs })))
}

fn fetch_entry(
    context: &RouteContext<'_>,
    index: &str,
    id: &str,
    routing: Option<&str>,
    filter: &SourceFilter,
) -> Value {
    match context.engine.get_document(index, id, routing) {
        Ok(result) => filter_source(result.to_json(), filter),
        Err(error) => json!({
            "_index": index,
            "_id": id,
            "found": false,
            "error": {
                "type": error.code(),
                "reason": error.to_string(),
            }
        }),
    }
}

// ---------------------------------------------------------------------------
// `_bulk`
// ---------------------------------------------------------------------------

/// `POST|PUT /_bulk` and `/{index}/_bulk`.
pub async fn bulk(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&["refresh", "pipeline"])?;
    let refresh = context.refresh_policy()?;
    let pipeline = context.query.get("pipeline");
    let default_index = context.params.get("index").map(String::as_str);
    let response = context
        .engine
        .bulk(default_index, context.body, refresh, pipeline)
        .await
        .map_err(HttpError::from)?;
    Ok(RouteReply::json(200, response.to_json()))
}

// ---------------------------------------------------------------------------
// `_search` and `_count`
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// `_refresh`, `_flush`
// ---------------------------------------------------------------------------

/// `GET|POST /{index}/_refresh`.
pub async fn refresh(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&[])?;
    let index = context.index()?;
    let shards = context
        .engine
        .index(index)
        .map_err(HttpError::from)?
        .metadata()
        .settings
        .number_of_shards;
    let generation = context
        .engine
        .refresh_index(index)
        .await
        .map_err(HttpError::from)?;
    Ok(RouteReply::json(
        200,
        json!({
            "_shards": { "total": shards, "successful": shards, "failed": 0 },
            "generation": generation,
        }),
    ))
}

/// `GET|POST /{index}/_flush`.
pub async fn flush(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&[])?;
    let index = context.index()?;
    let shards = context
        .engine
        .index(index)
        .map_err(HttpError::from)?
        .metadata()
        .settings
        .number_of_shards as usize;
    let report = context
        .engine
        .flush_index(index)
        .await
        .map_err(HttpError::from)?;
    Ok(RouteReply::json(
        200,
        spacestorage_search::index::flush::flush_json(index, shards, &report),
    ))
}

/// `GET|POST /_refresh` — every open index at once (`T243`; FR-OS-219/1314).
pub async fn refresh_all(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&["ignore_unavailable", "allow_no_indices", "expand_wildcards"])?;
    let names = open_names(context)?;
    let mut total = 0u64;
    for name in &names {
        total += context
            .engine
            .index(name)
            .map_err(HttpError::from)?
            .metadata()
            .settings
            .number_of_shards as u64;
        context
            .engine
            .refresh_index(name)
            .await
            .map_err(HttpError::from)?;
    }
    Ok(RouteReply::json(
        200,
        json!({ "_shards": { "total": total, "successful": total, "failed": 0 } }),
    ))
}

/// `GET|POST /_flush` — every open index at once (`T243`; FR-OS-219/1314).
pub async fn flush_all(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&["ignore_unavailable", "allow_no_indices", "expand_wildcards"])?;
    let names = open_names(context)?;
    let mut total = 0u64;
    let mut bytes = 0u64;
    let mut segments = 0u64;
    let mut trimmed = 0u64;
    let mut took = 0u64;
    for name in &names {
        let shards = context
            .engine
            .index(name)
            .map_err(HttpError::from)?
            .metadata()
            .settings
            .number_of_shards as u64;
        total += shards;
        let report = context
            .engine
            .flush_index(name)
            .await
            .map_err(HttpError::from)?;
        bytes = bytes.saturating_add(report.bytes);
        segments = segments.saturating_add(report.segments_fsynced as u64);
        trimmed = trimmed.saturating_add(report.wal_segments_trimmed as u64);
        took = took.saturating_add(report.duration_ms);
    }
    Ok(RouteReply::json(
        200,
        json!({
            "_shards": { "total": total, "successful": total, "failed": 0 },
            "segments_fsynced": segments,
            "bytes": bytes,
            "wal_segments_trimmed": trimmed,
            "took_ms": took,
        }),
    ))
}

/// The open index names a cluster-scope maintenance call touches.
fn open_names(context: &RouteContext<'_>) -> Result<Vec<String>, HttpError> {
    Ok(context
        .engine
        .index_names()
        .into_iter()
        .filter(|name| {
            context
                .engine
                .index(name)
                .map(|handle| handle.metadata().state == spacestorage_search::index::IndexState::Open)
                .unwrap_or(false)
        })
        .collect())
}

/// `GET|POST /{index}/_cache/clear` and the cluster-scope form (`T244`).
///
/// This build has no request/query cache — every search reads the pinned
/// generation — so the call acknowledges the real shard set that would have been
/// cleared instead of pretending to free memory.
pub async fn cache_clear(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&["fielddata", "query", "request", "fields", "ignore_unavailable", "allow_no_indices", "expand_wildcards"])?;
    let names: Vec<String> = match context.params.get("index") {
        Some(expression) => context
            .engine
            .resolve_names(
                expression,
                spacestorage_search::index::resolve::ExpandOptions {
                    expand_wildcards: spacestorage_search::index::resolve::ExpandWildcards::ALL,
                    ignore_unavailable: false,
                    allow_no_indices: false,
                },
            )
            .map_err(HttpError::from)?,
        None => context.engine.index_names(),
    };
    let mut total = 0u64;
    for name in &names {
        total += context
            .engine
            .index(name)
            .map_err(HttpError::from)?
            .metadata()
            .settings
            .number_of_shards as u64;
    }
    Ok(RouteReply::json(
        200,
        json!({
            "_shards": { "total": total, "successful": total, "failed": 0 },
        }),
    ))
}

// ---------------------------------------------------------------------------
// `_delete_by_query` / `_update_by_query`
// ---------------------------------------------------------------------------

/// `POST /{index}/_delete_by_query`.
pub async fn delete_by_query(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    let (query, params) = by_query_input(context)?;
    let index = context.index()?;
    let result = context
        .engine
        .delete_by_query(index, &query, &params)
        .await
        .map_err(HttpError::from)?;
    Ok(RouteReply::json(200, result.to_json()))
}

/// `POST /{index}/_update_by_query`.
pub async fn update_by_query(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    let (query, params) = by_query_input(context)?;
    let index = context.index()?;
    let result = context
        .engine
        .update_by_query(index, &query, &params)
        .await
        .map_err(HttpError::from)?;
    Ok(RouteReply::json(200, result.to_json()))
}

fn by_query_input(
    context: &RouteContext<'_>,
) -> Result<(QueryNode, ByQueryParams), HttpError> {
    context.ensure_known(&[
        "conflicts",
        "refresh",
        "max_docs",
        "_source",
        "_source_includes",
        "_source_excludes",
    ])?;
    let body = context.json_body(false)?;
    let mut params = ByQueryParams::default();
    let mut query = QueryNode::match_all();
    let mut source: Option<SourceFilter> = None;
    if let Some(object) = body.as_object() {
        for (key, value) in object {
            match key.as_str() {
                "query" => query = parse_query("/query", value).map_err(HttpError::from)?,
                "conflicts" => {
                    let text = value.as_str().ok_or_else(|| {
                        HttpError::parsing("[conflicts] must be a string")
                    })?;
                    params.conflicts = Conflicts::parse(text).map_err(bad_argument)?;
                }
                "refresh" => {
                    let text = value.as_str().ok_or_else(|| {
                        HttpError::parsing("[refresh] must be a string")
                    })?;
                    params.refresh = RefreshPolicy::parse(text).map_err(bad_argument)?;
                }
                "max_docs" => {
                    params.max_docs = Some(
                        value
                            .as_u64()
                            .and_then(|value| usize::try_from(value).ok())
                            .ok_or_else(|| {
                                HttpError::parsing("[max_docs] must be a non-negative integer")
                            })?,
                    );
                }
                "script" => {
                    // `contracts/http-surface-increment1.md` §2.1: scripts land
                    // in Phase 9, so the whole clause is refused by name.
                    return Err(HttpError::unsupported_operation(
                        "[script] is not implemented for _by_query in this build",
                    ));
                }
                "slices" => params.slices = Some(value.clone()),
                "_source" => {
                    let filter = SourceFilter::from_json(&format!("/{key}"), value)
                        .map_err(HttpError::from)?;
                    if !filter.enabled {
                        return Err(HttpError::unsupported_operation(
                            "[_source: false] is not implemented for _update_by_query; it would \
                             write an empty document",
                        ));
                    }
                    source = Some(filter);
                }
                "_source_includes" | "_source_excludes" => {
                    let parsed = SourceFilter::from_json(&format!("/{key}"), value)
                        .map_err(HttpError::from)?;
                    let mut filter = source.take().unwrap_or_else(SourceFilter::all);
                    if key == "_source_includes" {
                        filter.includes = parsed.includes;
                    } else {
                        filter.excludes = parsed.excludes;
                    }
                    source = Some(filter);
                }
                other => {
                    return Err(HttpError::unsupported_operation(format!(
                        "body field [{other}] is not implemented for _by_query in this build"
                    )))
                }
            }
        }
    } else if !body.is_null() {
        return Err(HttpError::parsing("a _by_query body must be an object"));
    }

    if let Some(raw) = context.query.get("conflicts") {
        params.conflicts = Conflicts::parse(raw).map_err(bad_argument)?;
    }
    if let Some(raw) = context.query.get("refresh") {
        params.refresh = RefreshPolicy::parse(raw).map_err(bad_argument)?;
    }
    if let Some(max) = context.query.u64_param("max_docs")? {
        params.max_docs = Some(max as usize);
    }
    if let Some(raw) = context.query.get("_source_includes") {
        let mut filter = source.take().unwrap_or_else(SourceFilter::all);
        filter.includes = split_fields(raw);
        source = Some(filter);
    }
    if let Some(raw) = context.query.get("_source_excludes") {
        let mut filter = source.take().unwrap_or_else(SourceFilter::all);
        filter.excludes = split_fields(raw);
        source = Some(filter);
    }
    params.source = source;
    Ok((query, params))
}

// ---------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------

fn split_fields(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(str::trim)
        .filter(|field| !field.is_empty())
        .map(str::to_string)
        .collect()
}

pub(crate) fn source_filter(query: &QueryParams) -> Result<SourceFilter, HttpError> {
    let mut filter = SourceFilter::all();
    if let Some(raw) = query.get("_source") {
        match raw {
            "" | "true" => {}
            "false" => filter.enabled = false,
            other => {
                filter.includes = other
                    .split(',')
                    .map(str::trim)
                    .filter(|field| !field.is_empty())
                    .map(str::to_string)
                    .collect();
            }
        }
    }
    if let Some(raw) = query.get("_source_includes") {
        filter.includes = raw
            .split(',')
            .map(str::trim)
            .filter(|field| !field.is_empty())
            .map(str::to_string)
            .collect();
    }
    if let Some(raw) = query.get("_source_excludes") {
        filter.excludes = raw
            .split(',')
            .map(str::trim)
            .filter(|field| !field.is_empty())
            .map(str::to_string)
            .collect();
    }
    Ok(filter)
}

fn filter_source(mut body: Value, filter: &SourceFilter) -> Value {
    let Some(source) = body.get("_source").cloned() else {
        return body;
    };
    let object = body.as_object_mut().expect("document body is an object");
    if !filter.enabled {
        object.remove("_source");
    } else {
        let filtered = spacestorage_search::query::source::filter_source(&source, filter);
        object.insert("_source".into(), filtered);
    }
    body
}
