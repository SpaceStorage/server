//! `_data_stream/*`, `_rollover/*`, `_plugins/_ism/*` and `_ilm/*`
//! (`T160`; FR-OS-1001, 1005, 1007).
//!
//! A handler only parses the route parameters and calls the engine; it never
//! invents state. Every response is the engine's real data-stream/policy view.

use serde_json::Value;

use crate::http::errors::HttpError;
use crate::routes::{RouteContext, RouteReply};

/// `PUT|POST /_data_stream/{name}`.
pub async fn create_data_stream(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&[])?;
    let name = context
        .params
        .get("name")
        .ok_or_else(|| HttpError::bad_request("the route has no {name} capture"))?
        .clone();
    let body = context.json_body(false)?;
    let value = context
        .engine
        .create_data_stream(&name, &body)
        .await
        .map_err(HttpError::from)?;
    Ok(RouteReply::json(200, value))
}

/// `GET|HEAD /_data_stream[/{name}]`.
pub fn get_data_stream(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&[])?;
    let value = context
        .engine
        .data_streams_json(context.params.get("name").map(String::as_str))
        .map_err(HttpError::from)?;
    Ok(RouteReply::json(200, value))
}

/// `DELETE /_data_stream/{name}`.
pub fn delete_data_stream(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&[])?;
    let name = context
        .params
        .get("name")
        .ok_or_else(|| HttpError::bad_request("the route has no {name} capture"))?
        .clone();
    let value = context
        .engine
        .delete_data_stream(&name)
        .map_err(HttpError::from)?;
    Ok(RouteReply::json(200, value))
}

/// `POST /{index}/_rollover[/{new_index}]`.
pub async fn rollover(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&["dry_run", "wait_for_active_shards"])?;
    let target = context.index()?.to_string();
    let new_index = context.params.get("new_index").map(String::as_str);
    let body = context.json_body(false)?;
    let dry_run = context.query.boolean("dry_run")?.unwrap_or(false);
    let value = if dry_run {
        // A dry run reports the real conditions without creating an index.
        context
            .engine
            .rollover_dry_run(&target, &body)
            .map_err(HttpError::from)?
    } else {
        context
            .engine
            .rollover(&target, &body, new_index)
            .await
            .map_err(HttpError::from)?
    };
    Ok(RouteReply::json(200, value))
}

/// `POST /_data_stream/{name}/_rollover`.
pub async fn data_stream_rollover(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&["dry_run", "wait_for_active_shards"])?;
    let name = context
        .params
        .get("name")
        .ok_or_else(|| HttpError::bad_request("the route has no {name} capture"))?
        .clone();
    let body = context.json_body(false)?;
    let dry_run = context.query.boolean("dry_run")?.unwrap_or(false);
    let value = context
        .engine
        .data_stream_rollover(&name, &body, dry_run)
        .await
        .map_err(HttpError::from)?;
    Ok(RouteReply::json(200, value))
}

/// `GET /_data_stream[/{name}]/_stats`.
pub fn data_stream_stats(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&[])?;
    let value = context
        .engine
        .data_stream_stats_json(context.params.get("name").map(String::as_str))
        .map_err(HttpError::from)?;
    Ok(RouteReply::json(200, value))
}

/// `PUT|POST /_plugins/_ism/policies/{id}`.
pub fn put_ism_policy(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&[])?;
    let id = context
        .params
        .get("id")
        .ok_or_else(|| HttpError::bad_request("the route has no {id} capture"))?;
    let body = context.json_body(true)?;
    let value = context
        .engine
        .put_ism_policy(id, &body)
        .map_err(HttpError::from)?;
    Ok(RouteReply::json(200, value))
}

/// `GET /_plugins/_ism/policies[/{id}]`.
pub fn get_ism_policy(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&[])?;
    let value = context
        .engine
        .ism_policies_json(context.params.get("id").map(String::as_str))
        .map_err(HttpError::from)?;
    Ok(RouteReply::json(200, value))
}

/// `DELETE /_plugins/_ism/policies/{id}`.
pub fn delete_ism_policy(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&[])?;
    let id = context
        .params
        .get("id")
        .ok_or_else(|| HttpError::bad_request("the route has no {id} capture"))?;
    let value = context
        .engine
        .delete_ism_policy(id)
        .map_err(HttpError::from)?;
    Ok(RouteReply::json(200, value))
}

/// `POST /_plugins/_ism/add/{index}`.
pub fn attach_ism_policy(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&[])?;
    let index = context.index()?.to_string();
    let body = context.json_body(true)?;
    let policy_id = body
        .get("policy_id")
        .and_then(Value::as_str)
        .ok_or_else(|| HttpError::bad_request("the body has no [policy_id] string"))?;
    let value = context
        .engine
        .attach_ism_policy(&index, policy_id)
        .map_err(HttpError::from)?;
    Ok(RouteReply::json(200, value))
}

/// `POST /_plugins/_ism/remove/{index}`.
pub fn remove_ism_policy(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&[])?;
    let index = context.index()?.to_string();
    let value = context
        .engine
        .remove_ism_policy(&index)
        .map_err(HttpError::from)?;
    Ok(RouteReply::json(200, value))
}

/// `GET /_plugins/_ism/explain[/{index}]`.
pub fn ism_explain(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&["local"])?;
    let value = context
        .engine
        .ism_explain(context.params.get("index").map(String::as_str))
        .map_err(HttpError::from)?;
    Ok(RouteReply::json(200, value))
}

/// `PUT|POST /_ilm/policy/{name}`.
pub fn put_ilm_policy(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&[])?;
    let name = context
        .params
        .get("name")
        .ok_or_else(|| HttpError::bad_request("the route has no {name} capture"))?;
    let body = context.json_body(true)?;
    let value = context
        .engine
        .put_ilm_policy(name, &body)
        .map_err(HttpError::from)?;
    Ok(RouteReply::json(200, value))
}

/// `GET /_ilm/policy[/{name}]`.
pub fn get_ilm_policy(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&[])?;
    let value = context
        .engine
        .ilm_policies_json(context.params.get("name").map(String::as_str))
        .map_err(HttpError::from)?;
    Ok(RouteReply::json(200, value))
}

/// `DELETE /_ilm/policy/{name}`.
pub fn delete_ilm_policy(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&[])?;
    let name = context
        .params
        .get("name")
        .ok_or_else(|| HttpError::bad_request("the route has no {name} capture"))?;
    let value = context
        .engine
        .delete_ilm_policy(name)
        .map_err(HttpError::from)?;
    Ok(RouteReply::json(200, value))
}

/// `GET /_ilm/explain` and `GET /{index}/_ilm/explain`.
pub fn ilm_explain(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&["only_managed"])?;
    let value = context
        .engine
        .ilm_explain(context.params.get("index").map(String::as_str))
        .map_err(HttpError::from)?;
    Ok(RouteReply::json(200, value))
}

/// `GET /_ilm/status`.
pub fn ilm_status(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&[])?;
    Ok(RouteReply::json(200, context.engine.ilm_status()))
}

/// `POST /_ilm/start`.
pub fn ilm_start(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&[])?;
    let value = context
        .engine
        .set_ilm_operation_mode(spacestorage_search::lifecycle::ILM_MODE_RUNNING)
        .map_err(HttpError::from)?;
    Ok(RouteReply::json(200, value))
}

/// `POST /_ilm/stop`.
pub fn ilm_stop(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&[])?;
    let value = context
        .engine
        .set_ilm_operation_mode(spacestorage_search::lifecycle::ILM_MODE_STOPPED)
        .map_err(HttpError::from)?;
    Ok(RouteReply::json(200, value))
}

/// `POST /_plugins/_ism/_retry[/{index}]`.
pub async fn ism_retry(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&[])?;
    let body = context.json_body(false)?;
    let index = match context.params.get("index") {
        Some(index) => Some(index.clone()),
        None => body
            .get("index")
            .and_then(Value::as_str)
            .map(str::to_string),
    };
    let value = context
        .engine
        .retry_ism_step(index.as_deref())
        .await
        .map_err(HttpError::from)?;
    Ok(RouteReply::json(200, value))
}
