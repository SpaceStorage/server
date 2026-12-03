//! Search pipelines, transforms and federation reporting (`T195`–`T202`;
//! `FR-OS-1501`–`FR-OS-1508`).
//!
//! Every route here is a thin projection of the engine: pipeline and transform
//! CRUD read and write the durable rows, `_remote/info` and `_clusters` report
//! the configured `cluster.remote.*` settings. Nothing is cached in the handler,
//! so a row written by one request is visible to the next.

use serde_json::{json, Map, Value};

use crate::http::errors::HttpError;
use crate::routes::{RouteContext, RouteReply};

/// `GET /_search/pipeline` — every stored pipeline, keyed by id.
pub fn search_pipeline_list(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&[])?;
    let mut body = Map::new();
    for pipeline in context.engine.list_search_pipelines() {
        body.insert(pipeline.name.clone(), pipeline.raw.clone());
    }
    Ok(RouteReply::json(200, Value::Object(body)))
}

/// `GET /_search/pipeline/{id}`.
pub fn search_pipeline_get(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&[])?;
    let id = context.id()?;
    let pipeline = context.engine.get_search_pipeline(id).ok_or_else(|| {
        HttpError::from(spacestorage_search::error::SearchError::ResourceNotFound {
            kind: "search pipeline".into(),
            name: id.to_string(),
        })
    })?;
    Ok(RouteReply::json(200, pipeline.raw.clone()))
}

/// `PUT /_search/pipeline/{id}`.
pub fn search_pipeline_put(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&[])?;
    let id = context.id()?;
    let body = context.json_body(true)?;
    let reply = context
        .engine
        .put_search_pipeline(id, &body)
        .map_err(HttpError::from)?;
    Ok(RouteReply::json(200, reply))
}

/// `DELETE /_search/pipeline/{id}`.
pub fn search_pipeline_delete(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&[])?;
    let id = context.id()?;
    let existed = context
        .engine
        .delete_search_pipeline(id)
        .map_err(HttpError::from)?;
    Ok(RouteReply::json(200, json!({ "acknowledged": existed })))
}

/// `GET /_plugins/_transform`.
pub fn transform_list(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&[])?;
    Ok(RouteReply::json(
        200,
        json!({
            "transforms": context
                .engine
                .list_transforms()
                .iter()
                .map(|definition| definition.to_response())
                .collect::<Vec<_>>(),
        }),
    ))
}

/// `GET /_plugins/_transform/{id}`.
pub fn transform_get(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&[])?;
    let id = context.id()?;
    let definition = context
        .engine
        .get_transform(id)
        .ok_or_else(|| transform_missing(id))?;
    Ok(RouteReply::json(200, definition.to_response()))
}

/// `PUT /_plugins/_transform/{id}`.
pub async fn transform_put(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&[])?;
    let id = context.id()?;
    let body = context.json_body(true)?;
    let reply = context
        .engine
        .put_transform(id, &body)
        .await
        .map_err(HttpError::from)?;
    Ok(RouteReply::json(200, reply))
}

/// `DELETE /_plugins/_transform/{id}`.
pub fn transform_delete(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&[])?;
    let id = context.id()?;
    let existed = context
        .engine
        .delete_transform(id)
        .map_err(HttpError::from)?;
    Ok(RouteReply::json(200, json!({ "acknowledged": existed })))
}

/// `POST /_plugins/_transform/{id}/_start`.
pub fn transform_start(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&[])?;
    let id = context.id()?;
    let reply = context
        .engine
        .start_transform(id)
        .map_err(HttpError::from)?;
    Ok(RouteReply::json(200, reply))
}

/// `POST /_plugins/_transform/{id}/_stop`.
pub fn transform_stop(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&[])?;
    let id = context.id()?;
    let reply = context.engine.stop_transform(id).map_err(HttpError::from)?;
    Ok(RouteReply::json(200, reply))
}

/// `GET /_plugins/_transform/{id}/_explain`.
pub fn transform_explain(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&[])?;
    let id = context.id()?;
    let reply = context
        .engine
        .explain_transform(id)
        .map_err(HttpError::from)?;
    Ok(RouteReply::json(200, reply))
}

/// `GET /_plugins/_transform/{id}/_stats`.
pub fn transform_stats(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&[])?;
    let id = context.id()?;
    let reply = context
        .engine
        .transform_stats(id)
        .map_err(HttpError::from)?;
    Ok(RouteReply::json(200, reply))
}

/// `GET /_plugins/_transform/_stats`.
pub fn transform_stats_all(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&[])?;
    Ok(RouteReply::json(200, context.engine.all_transform_stats()))
}

/// `GET /_remote/info`.
pub fn remote_info(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&[])?;
    Ok(RouteReply::json(200, context.engine.remote_info()))
}

/// `GET /_clusters`.
pub fn clusters(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&[])?;
    Ok(RouteReply::json(200, context.engine.clusters()))
}

fn transform_missing(id: &str) -> HttpError {
    HttpError::from(spacestorage_search::error::SearchError::ResourceNotFound {
        kind: "transform".into(),
        name: id.to_string(),
    })
}
