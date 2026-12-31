//! `_search`, `_count`, `_msearch` and `_field_caps` (`T095`–`T097`).
//!
//! A search reads the last published generation and never refreshes on its own
//! (`FR-OS-604`): visibility is exactly what `?refresh` on the write (or
//! `POST /{index}/_refresh`) published. A documented body capability the engine
//! refuses (`profile`, `suggest`, `collapse`, …) is refused by name with its
//! capability-matrix row instead of being ignored.

use serde_json::{json, Value};
use spacestorage_search::index::IndexEngine;
use spacestorage_search::query::scroll::parse_keep_alive;
use spacestorage_search::query::{
    parse_search_request, Missing, SearchRequest, SortKind, SortMode, SortOrder, SortSpec,
    TrackTotal,
};

use crate::http::errors::HttpError;
use crate::router::{classify_search, gate, unsupported_search_row, QueryParams};
use crate::routes::document::source_filter;
use crate::routes::{RouteContext, RouteReply};

const SEARCH_PARAMS: [&str; 11] = [
    "from",
    "size",
    "sort",
    "_source",
    "_source_includes",
    "_source_excludes",
    "track_total_hits",
    "terminate_after",
    "search_pipeline",
    "explain",
    "scroll",
];

/// `GET|POST /{index}/_search` and `/_search`.
pub async fn search(context: &mut RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&SEARCH_PARAMS)?;
    let body = context.json_body(false)?;
    gate_search(context, &body)?;

    // A top-level `knn` clause is answered by the real `020` engine projection
    // (`T132`), not the legacy dispatched op: parse, resolve and execute on the
    // same pinned generation.
    let mut request = parse_search_request("", &body).map_err(HttpError::from)?;
    apply_search_params(context.query, &mut request)?;

    // `T239`: a `pit` body searches the pinned generation, not the current one.
    // The pinned set already carries the mapping/analysis it was opened with.
    if request.pit.is_some() {
        let response = context
            .engine
            .search_with_pit(&request)
            .map_err(HttpError::from)?;
        return Ok(RouteReply::json(200, response.into_json()));
    }

    // `T200`: a `cluster:index` capture is a cross-cluster expression, not a
    // local index name, so it is executed before the local resolver (which
    // refuses a `namespace:` prefix as cross-namespace).
    if let Some(expression) = expression_target(context.params.get("index")) {
        let response = context
            .engine
            .search_cross_cluster(expression, &request)
            .await
            .map_err(HttpError::from)?;
        return Ok(RouteReply::json(200, response));
    }

    // `T239`: `?scroll=…` opens a bounded scroll context over one generation and
    // returns the first page plus its `_scroll_id`.
    if let Some(raw) = context.query.get("scroll") {
        let keep_alive = parse_keep_alive(raw).map_err(HttpError::from)?;
        let index = match context.params.get("index") {
            Some(index) => context
                .engine
                .resolve_search_target(index)
                .map_err(HttpError::from)?,
            None => context.engine.single_index().map_err(HttpError::from)?,
        };
        let (response, _id) = context
            .engine
            .open_scroll(&index, &request, keep_alive)
            .map_err(HttpError::from)?;
        return Ok(RouteReply::json(200, response.into_json()));
    }

    let index = match context.params.get("index") {
        Some(index) => context
            .engine
            .resolve_search_target(index)
            .map_err(HttpError::from)?,
        None => context.engine.single_index().map_err(HttpError::from)?,
    };

    // A TSDS aggregation is projected onto the native `021` engine (`T147`).
    if has_aggregations(&body)
        && context
            .engine
            .is_time_series(&index)
            .map_err(HttpError::from)?
    {
        let response = context
            .engine
            .search_time_series(&index, &body)
            .await
            .map_err(HttpError::from)?;
        return Ok(RouteReply::json(200, response));
    }

    let response = context
        .engine
        .search_pipelined(&index, &request)
        .await
        .map_err(HttpError::from)?;
    Ok(RouteReply::json(200, response.into_json()))
}

/// `GET|POST|DELETE /_search/scroll`.
///
/// `POST`/`GET` return the next page of a scroll opened by
/// `_search?scroll=…`; `DELETE` releases one or more contexts (or every
/// context with `_all`). The body carries `scroll_id` and optionally `scroll`.
pub async fn search_scroll(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&["scroll", "scroll_id"])?;
    gate(context.session.profile, "SEARCH")?;
    let body = context.json_body(false)?;
    let ids = scroll_ids(&body, context.query)?;

    if context.method == "DELETE" {
        return Ok(RouteReply::json(
            200,
            context.engine.clear_search_contexts(&ids),
        ));
    }

    let id = ids.first().ok_or_else(|| {
        HttpError::bad_request("parameter [scroll_id] is required to fetch the next scroll page")
    })?;
    let keep_alive = scroll_keep_alive(&body, context.query)?;
    let response = context
        .engine
        .scroll_next(id, keep_alive)
        .map_err(HttpError::from)?;
    Ok(RouteReply::json(200, response.into_json()))
}

/// `POST /_pit` and `POST /{index}/_pit`: open a point-in-time with a real
/// `keep_alive` deadline and return its id.
pub async fn pit_open(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&["keep_alive"])?;
    gate(context.session.profile, "SEARCH")?;
    let body = context.json_body(false)?;
    let raw = context
        .query
        .get("keep_alive")
        .or_else(|| body.get("keep_alive").and_then(Value::as_str))
        .ok_or_else(|| {
            HttpError::bad_request(
                "parameter [keep_alive] is required to open a point-in-time",
            )
        })?;
    let keep_alive = parse_keep_alive(raw).map_err(HttpError::from)?;
    let index = match context.params.get("index") {
        Some(index) if !index.is_empty() => index.clone(),
        _ => pit_body_index(&body)?,
    };
    let reply = context
        .engine
        .open_pit(&index, keep_alive)
        .map_err(HttpError::from)?;
    Ok(RouteReply::json(200, reply))
}

/// `DELETE /_pit`: release a pinned point-in-time by `id`/`pit_id`.
pub async fn pit_close(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&[])?;
    gate(context.session.profile, "SEARCH")?;
    let body = context.json_body(false)?;
    let ids = pit_ids(&body)?;
    if ids.is_empty() {
        return Err(HttpError::bad_request(
            "parameter [id] or [pit_id] is required to close a point-in-time",
        ));
    }
    Ok(RouteReply::json(
        200,
        context.engine.clear_search_contexts(&ids),
    ))
}

fn scroll_ids(body: &Value, query: &QueryParams) -> Result<Vec<String>, HttpError> {
    let mut ids = string_or_array(body.get("scroll_id"), "scroll_id")?;
    if let Some(raw) = query.get("scroll_id") {
        if !raw.is_empty() {
            ids.push(raw.to_string());
        }
    }
    Ok(ids)
}

fn pit_ids(body: &Value) -> Result<Vec<String>, HttpError> {
    let mut ids = string_or_array(body.get("id"), "id")?;
    ids.extend(string_or_array(body.get("pit_id"), "pit_id")?);
    Ok(ids)
}

fn pit_body_index(body: &Value) -> Result<String, HttpError> {
    let indexes = string_or_array(body.get("index"), "index")?;
    match indexes.as_slice() {
        [only] => Ok(only.clone()),
        [] => Err(HttpError::bad_request(
            "a [pit] body needs the [index] it pins",
        )),
        _ => Err(HttpError::bad_request(
            "a [pit] body pins exactly one index in this build",
        )),
    }
}

fn scroll_keep_alive(
    body: &Value,
    query: &QueryParams,
) -> Result<Option<std::time::Duration>, HttpError> {
    let raw = query
        .get("scroll")
        .or_else(|| body.get("scroll").and_then(Value::as_str));
    match raw {
        Some(raw) => parse_keep_alive(raw).map(Some).map_err(HttpError::from),
        None => Ok(None),
    }
}

fn string_or_array(value: Option<&Value>, field: &str) -> Result<Vec<String>, HttpError> {
    match value {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::String(text)) => Ok(vec![text.clone()]),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| {
                item.as_str().map(str::to_string).ok_or_else(|| {
                    HttpError::parsing(format!("[{field}] must be a string or an array of strings"))
                })
            })
            .collect(),
        Some(_) => Err(HttpError::parsing(format!(
            "[{field}] must be a string or an array of strings"
        ))),
    }
}

/// True when the captured target is a cross-cluster expression rather than a
/// local index name (a local index can never contain `:`).
fn expression_target(target: Option<&String>) -> Option<&str> {
    target.map(String::as_str).filter(|target| target.contains(':'))
}

/// The one (or only) index a request at this route targets.
fn resolved_target(context: &RouteContext<'_>) -> Result<String, HttpError> {
    match context.params.get("index") {
        Some(index) => context
            .engine
            .resolve_search_target(index)
            .map_err(HttpError::from),
        None => context.engine.single_index().map_err(HttpError::from),
    }
}

/// `GET|POST /{index}/_validate/query` (`T244`; FR-OS-613).
///
/// The body is parsed and lowered against the real mapping exactly as a search
/// would, but nothing is executed. A body a search would refuse is reported as
/// `valid: false` with the same reason, so the statement and the execution agree.
pub async fn validate_query(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&["explain", "rewrite", "all_shards", "q", "ignore_unavailable", "allow_no_indices", "expand_wildcards"])?;
    let body = context.json_body(false)?;
    let index = resolved_target(context)?;
    let handle = context.engine.index(&index).map_err(HttpError::from)?;
    let mapping = handle.metadata().mapping;
    let verdict = parse_search_request("", &body).and_then(|request| {
        request.query.lower_strings(&mapping)?;
        Ok(())
    });
    let (valid, explanation) = match verdict {
        Ok(()) => (
            true,
            "the query parses and lowers against the index mapping".to_string(),
        ),
        Err(error) => (false, error.to_string()),
    };
    let mut entry = json!({
        "index": index,
        "shard": 0,
        "valid": valid,
        "explanation": explanation,
    });
    if !valid {
        entry["error"] = json!(explanation);
    }
    Ok(RouteReply::json(
        200,
        json!({
            "valid": valid,
            "_shards": { "total": 1, "successful": 1, "failed": 0 },
            "explanations": [entry],
        }),
    ))
}

/// `GET /_search_shards` and `GET /{index}/_search_shards` (`T244`; FR-OS-615).
///
/// The shard set is the real shard table: one `STARTED` copy for every local
/// primary and one `UNASSIGNED` copy per configured replica.
pub async fn search_shards(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&["preference", "routing", "local", "ignore_unavailable", "allow_no_indices", "expand_wildcards"])?;
    let index = resolved_target(context)?;
    let handle = context.engine.index(&index).map_err(HttpError::from)?;
    let metadata = handle.metadata();
    let node = context.engine.node_id();
    let mut shards = Vec::new();
    let mut indices = serde_json::Map::new();
    indices.insert(index.clone(), json!({}));
    for entry in handle.shard_table() {
        let mut copies = vec![json!({
            "state": "STARTED",
            "primary": true,
            "node": node,
            "relocating_node": Value::Null,
            "shard": entry.shard_id,
            "index": index,
            "allocation_id": { "id": format!("{}:{}", metadata.uuid, entry.shard_id) },
        })];
        for _ in 0..metadata.settings.number_of_replicas {
            copies.push(json!({
                "state": "UNASSIGNED",
                "primary": false,
                "node": Value::Null,
                "relocating_node": Value::Null,
                "shard": entry.shard_id,
                "index": index,
                "allocation_id": Value::Null,
            }));
        }
        shards.push(Value::Array(copies));
    }
    let mut nodes = serde_json::Map::new();
    nodes.insert(
        node.to_string(),
        json!({
            "name": node,
            "transport_address": "127.0.0.1:9300",
            "attributes": { "entrypoints": "elasticsearch" },
        }),
    );
    Ok(RouteReply::json(
        200,
        json!({ "nodes": nodes, "indices": indices, "shards": shards }),
    ))
}

/// `GET|POST /{index}/_count`.
pub async fn count(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&SEARCH_PARAMS)?;
    let body = context.json_body(false)?;
    gate_search_body(context, &body)?;
    let index = context
        .engine
        .resolve_search_target(context.index()?)
        .map_err(HttpError::from)?;
    let request = parse_search_request("", &body).map_err(HttpError::from)?;
    let count = context
        .engine
        .count(&index, &request)
        .map_err(HttpError::from)?;
    Ok(RouteReply::json(
        200,
        json!({
            "count": count,
            "_shards": { "total": 1, "successful": 1, "skipped": 0, "failed": 0 },
        }),
    ))
}

/// `GET|POST /_msearch` and `/{index}/_msearch` (NDJSON request/response).
pub async fn msearch(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&["search_pipeline"])?;
    let pipeline = context
        .query
        .get("search_pipeline")
        .filter(|raw| !(raw.is_empty() || *raw == "_none"))
        .map(str::to_string);
    if context.body.is_empty() {
        return Err(HttpError::parsing("_msearch needs a newline-delimited body"));
    }
    let text = std::str::from_utf8(context.body)
        .map_err(|_| HttpError::parsing("_msearch body is not UTF-8"))?;
    let lines: Vec<&str> = text
        .split('\n')
        .map(str::trim_end)
        .filter(|line| !line.trim().is_empty())
        .collect();
    if lines.len() % 2 != 0 {
        return Err(HttpError::parsing(
            "_msearch needs a header line and a body line for every request",
        ));
    }
    let path_index = context.params.get("index").cloned();
    let mut responses = Vec::with_capacity(lines.len() / 2);
    for pair in lines.chunks_exact(2) {
        let header: Value = serde_json::from_str(pair[0])
            .map_err(|error| HttpError::parsing(format!("_msearch header: {error}")))?;
        let body: Value = serde_json::from_str(pair[1])
            .map_err(|error| HttpError::parsing(format!("_msearch body: {error}")))?;
        let index = match (header.get("index"), path_index.as_deref()) {
            (Some(Value::String(name)), _) => name.clone(),
            (Some(other), _) => {
                return Err(HttpError::parsing(format!(
                    "_msearch header [index] must be a string, got {other}"
                )))
            }
            (None, Some(name)) => name.to_string(),
            (None, None) => context.engine.single_index().map_err(HttpError::from)?,
        };
        responses.push(run_one(context.engine.as_ref(), &index, &body, pipeline.as_deref()).await);
    }
    Ok(RouteReply::json(
        200,
        json!({ "took": 0, "responses": responses }),
    ))
}

fn has_aggregations(body: &Value) -> bool {
    body.get("aggs").is_some() || body.get("aggregations").is_some()
}

async fn run_one(
    engine: &IndexEngine,
    index: &str,
    body: &Value,
    pipeline: Option<&str>,
) -> Value {
    if has_aggregations(body) && matches!(engine.is_time_series(index), Ok(true)) {
        return match engine.search_time_series(index, body).await {
            Ok(response) => response,
            Err(error) => HttpError::from(error).envelope(false),
        };
    }
    let mut parsed = match parse_search_request("", body) {
        Ok(request) => request,
        Err(error) => return HttpError::from(error).envelope(false),
    };
    if let Some(id) = pipeline {
        parsed.search_pipeline = Some(id.to_string());
    }
    if index.contains(':') {
        return match engine.search_cross_cluster(index, &parsed).await {
            Ok(response) => response,
            Err(error) => HttpError::from(error).envelope(false),
        };
    }
    match engine.search_pipelined(index, &parsed).await {
        Ok(response) => response.into_json(),
        Err(error) => HttpError::from(error).envelope(false),
    }
}

/// `GET|POST /_field_caps` and `/{index}/_field_caps`.
pub async fn field_caps(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&["fields", "index"])?;
    let body = context.json_body(false)?;
    let requested = requested_fields(context.query, &body)?;
    let names: Vec<String> = match context.params.get("index") {
        Some(index) => vec![index.clone()],
        None => context.engine.index_names(),
    };
    let mut merged: std::collections::BTreeMap<String, Value> =
        std::collections::BTreeMap::new();
    for name in &names {
        let handle = context.engine.index(name).map_err(HttpError::from)?;
        let mapping = handle.metadata().mapping;
        for path in mapping.leaf_paths() {
            if !requested.is_empty() && !requested.iter().any(|field| field == &path) {
                continue;
            }
            let Some(mapper) = mapping.get(&path) else {
                continue;
            };
            let capabilities = mapper.field_type.capabilities();
            let mut entry = json!({
                "type": capabilities.name,
                "searchable": capabilities.searchable,
                "aggregatable": capabilities.aggregatable,
            });
            if capabilities.doc_values {
                entry
                    .as_object_mut()
                    .expect("object")
                    .insert("doc_values".into(), Value::Bool(true));
            }
            if let Some(vector) = &mapper.vector {
                entry.as_object_mut().expect("object").insert(
                    "dimension".into(),
                    Value::from(vector.dimension),
                );
                entry.as_object_mut().expect("object").insert(
                    "space_type".into(),
                    Value::String(vector.space_type.as_str().into()),
                );
                entry.as_object_mut().expect("object").insert(
                    "index".into(),
                    Value::Bool(true),
                );
            }
            merged
                .entry(path)
                .or_insert_with(|| Value::Object(serde_json::Map::new()))
                .as_object_mut()
                .expect("object")
                .insert(capabilities.name.to_string(), entry);
        }
    }
    Ok(RouteReply::json(
        200,
        json!({ "indices": names, "fields": merged }),
    ))
}

fn requested_fields(query: &QueryParams, body: &Value) -> Result<Vec<String>, HttpError> {
    let mut fields = Vec::new();
    if let Some(raw) = query.get("fields") {
        fields.extend(
            raw.split(',')
                .map(str::trim)
                .filter(|field| !field.is_empty())
                .map(str::to_string),
        );
    }
    if let Some(value) = body.get("fields") {
        let list = value
            .as_array()
            .ok_or_else(|| HttpError::parsing("[fields] must be an array of strings"))?;
        for field in list {
            let text = field
                .as_str()
                .ok_or_else(|| HttpError::parsing("[fields] must be an array of strings"))?;
            fields.push(text.to_string());
        }
    }
    Ok(fields)
}

fn gate_search(context: &RouteContext<'_>, body: &Value) -> Result<(), HttpError> {
    gate_search_body(context, body)
}

fn gate_search_body(context: &RouteContext<'_>, body: &Value) -> Result<(), HttpError> {
    // A documented body capability the engine refuses is refused by name and
    // cites its matrix row instead of being ignored or reported as a generic
    // must-not.
    if let Some((capability, row)) = unsupported_search_row(body) {
        return Err(HttpError::bad_request(format!(
            "[{capability}] is not implemented in this build; see the capability matrix row {row}"
        )));
    }
    let has_knn = body.get("knn").is_some();
    let has_query = matches!(body.get("query"), Some(value) if !value.is_null());
    let has_aggs = body.get("aggs").is_some() || body.get("aggregations").is_some();
    if has_knn {
        return gate(context.session.profile, "KNN_SEARCH");
    }
    if has_aggs {
        // The aggregation registry refuses an unknown family by name; the
        // matrix gate only decides whether aggregations exist in this profile.
        return gate(context.session.profile, "AGG");
    }
    if !has_query {
        return gate(context.session.profile, "SEARCH");
    }
    let (verb, _) = classify_search(context.body, None);
    gate(context.session.profile, &verb)
}

fn apply_search_params(
    query: &QueryParams,
    request: &mut SearchRequest,
) -> Result<(), HttpError> {
    if let Some(from) = query.u32_param("from")? {
        request.from = from;
    }
    if let Some(size) = query.u32_param("size")? {
        request.size = size;
        request.size_explicit = true;
    }
    if let Some(explain) = query.boolean("explain")? {
        request.explain = explain;
    }
    if let Some(raw) = query.get("track_total_hits") {
        request.track_total_hits = match raw {
            "" | "true" => TrackTotal::Exact,
            "false" => TrackTotal::Disabled,
            other => TrackTotal::Cap(other.parse::<u32>().map_err(|_| {
                HttpError::unsupported_operation(format!(
                    "parameter [track_total_hits] accepts true|false or an integer, got [{other}]"
                ))
            })?),
        };
    }
    if let Some(limit) = query.u32_param("terminate_after")? {
        if limit == 0 {
            return Err(HttpError::bad_request(
                "parameter [terminate_after] must be greater than zero",
            ));
        }
        request.terminate_after = Some(limit);
    }
    if let Some(raw) = query.get("search_pipeline") {
        if raw.is_empty() || raw == "_none" {
            request.search_pipeline = None;
        } else {
            request.search_pipeline = Some(raw.to_string());
        }
    }
    if let Some(raw) = query.get("sort") {
        request.sort = parse_sort(raw)?;
    }
    let has_source_param = query.get("_source").is_some()
        || query.get("_source_includes").is_some()
        || query.get("_source_excludes").is_some();
    if has_source_param {
        request.source = source_filter(query)?;
    }
    Ok(())
}

fn parse_sort(raw: &str) -> Result<Vec<SortSpec>, HttpError> {
    let mut specs = Vec::new();
    for part in raw.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let (field, order) = match part.split_once(':') {
            Some((field, order)) => (field.trim(), order.trim()),
            None => (part, "asc"),
        };
        let order = match order {
            "asc" => SortOrder::Asc,
            "desc" => SortOrder::Desc,
            other => {
                return Err(HttpError::unsupported_operation(format!(
                    "sort order [{other}] is not asc|desc"
                )))
            }
        };
        let kind = match field {
            "_score" => SortKind::Score,
            "_doc" => SortKind::Doc,
            "" => return Err(HttpError::bad_request("sort has an empty field")),
            other => SortKind::Field(other.to_string()),
        };
        specs.push(SortSpec {
            kind,
            order,
            missing: Missing::Last,
            mode: SortMode::Min,
        });
    }
    if specs.is_empty() {
        return Err(HttpError::bad_request("sort has no fields"));
    }
    Ok(specs)
}
