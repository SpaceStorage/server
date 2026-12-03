//! Index lifecycle and mapping routes (`T062`, `T062a`).

use serde_json::json;
use spacestorage_search::SearchError;

use crate::http::errors::HttpError;
use crate::routes::{RouteContext, RouteReply};

/// `PUT /{index}` — validate, create and open the single shard.
pub async fn create(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&[])?;
    let index = context.index()?;
    let body = context.json_body(false)?;
    context
        .engine
        .create_index(index, &body)
        .await
        .map_err(mapping_error)?;
    // The 002 wire conformance asserts `200 OK` for `PUT /{index}`; the create
    // body still carries the acknowledged flags, so no information is lost.
    Ok(RouteReply::json(
        200,
        json!({ "acknowledged": true, "shards_acknowledged": true, "index": index }),
    ))
}

/// `GET|HEAD /{index}` — settings, mappings, aliases. Accepts an index
/// expression (`FR-OS-102`).
pub fn get(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&[
        "flat_settings",
        "ignore_unavailable",
        "allow_no_indices",
        "expand_wildcards",
    ])?;
    super::index_admin::get_indices(context)
}

/// `DELETE /{index}`.
pub fn delete(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&[
        "ignore_unavailable",
        "allow_no_indices",
        "expand_wildcards",
        "timeout",
        "master_timeout",
    ])?;
    match super::index_admin::delete_indices(context) {
        Ok(reply) => Ok(reply),
        Err(error) if error.status == 404 && context.query.boolean("ignore_unavailable")?.unwrap_or(false) => {
            Ok(RouteReply::json(200, json!({ "acknowledged": true })))
        }
        Err(error) => Err(error),
    }
}

/// `GET /{index}/_mapping`.
pub fn mapping_get(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&[])?;
    let index = context.index()?;
    let metadata = context.engine.index(index).map_err(HttpError::from)?.metadata();
    Ok(RouteReply::json(
        200,
        json!({ index: { "mappings": metadata.mapping.to_json() } }),
    ))
}

/// `PUT|POST /{index}/_mapping` — additive merge.
pub fn mapping_put(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&[])?;
    let index = context.index()?;
    let body = context.json_body(true)?;
    let result = context
        .engine
        .put_mapping(index, &body)
        .map_err(mapping_error)?;
    Ok(RouteReply::json(200, result))
}

/// Append the matrix row to a mapping refusal when the refused type/parameter is
/// a documented capability with its own row.
fn mapping_error(error: SearchError) -> HttpError {
    let capability = match &error {
        SearchError::UnknownFieldType { ty, .. } => match ty.as_str() {
            "sparse_vector" => Some((ty.clone(), "OS-D8-002")),
            _ => None,
        },
        _ => None,
    };
    let mut http = HttpError::from(error);
    if let Some((name, row)) = capability {
        http.reason = format!(
            "{}; [{name}] is not implemented in this build; see the capability matrix row {row}",
            http.reason
        );
    }
    http
}

/// `GET /{index}/_mapping/field/{field}` — `404` names an unmapped field.
pub fn mapping_field(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&[])?;
    let index = context.index()?;
    let field = context.field()?;
    let metadata = context.engine.index(index).map_err(HttpError::from)?.metadata();
    let Some((effective, mapper)) = metadata.mapping.effective_field(field) else {
        return Err(HttpError::not_found(format!(
            "field [{field}] is not mapped in index [{index}]"
        )));
    };
    Ok(RouteReply::json(
        200,
        json!({ index: { "mappings": { effective: mapper.to_json() } } }),
    ))
}
