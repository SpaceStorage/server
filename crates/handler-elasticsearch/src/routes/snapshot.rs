//! Snapshot and repository routes (`T123`; FR-OS-1314; FR-OS-1910).
//!
//! `PUT|GET|DELETE _snapshot/{repository}`, `PUT|GET|DELETE
//! _snapshot/{repository}/{snapshot}`, `GET _snapshot/{repository}/_all` and
//! `POST _snapshot/{repository}/{snapshot}/_restore`. Every response carries real
//! shard/file/document counts from the engine; an `s3` repository or a missing
//! SLM policy is refused by name, never accepted and ignored.

use serde_json::Value;

use crate::http::errors::HttpError;
use crate::routes::{RouteContext, RouteReply};

fn repository<'a>(context: &'a RouteContext<'_>) -> Result<&'a str, HttpError> {
    context
        .params
        .get("repository")
        .map(String::as_str)
        .ok_or_else(|| HttpError::bad_request("the route has no {repository} capture"))
}

fn snapshot<'a>(context: &'a RouteContext<'_>) -> Result<&'a str, HttpError> {
    context
        .params
        .get("snapshot")
        .map(String::as_str)
        .ok_or_else(|| HttpError::bad_request("the route has no {snapshot} capture"))
}

/// `PUT /_snapshot/{repository}`.
pub async fn put_repository(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&[
        "verify",
        "master_timeout",
        "timeout",
        "wait_for_completion",
    ])?;
    let body = context.json_body(true)?;
    let reply = context
        .engine
        .put_repository(repository(context)?, &body)
        .await
        .map_err(HttpError::from)?;
    Ok(RouteReply::json(200, reply))
}

/// `GET /_snapshot` — every registered repository (`T244`).
pub fn get_all_repositories(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&["local", "master_timeout"])?;
    let body = context
        .engine
        .repositories_json(None)
        .map_err(HttpError::from)?;
    Ok(RouteReply::json(200, body))
}

/// `GET /_snapshot/{repository}`.
pub fn get_repository(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&["local", "master_timeout"])?;
    let body = context
        .engine
        .repositories_json(Some(repository(context)?))
        .map_err(HttpError::from)?;
    Ok(RouteReply::json(200, body))
}

/// `POST /_snapshot/{repository}/_verify` — re-run the writability probe.
pub async fn verify_repository(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&["local", "master_timeout", "timeout"])?;
    let body = context
        .engine
        .verify_repository(repository(context)?)
        .await
        .map_err(HttpError::from)?;
    Ok(RouteReply::json(200, body))
}

/// `DELETE /_snapshot/{repository}`.
pub fn delete_repository(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&["master_timeout", "timeout"])?;
    let reply = context
        .engine
        .delete_repository(repository(context)?)
        .map_err(HttpError::from)?;
    Ok(RouteReply::json(200, reply))
}

fn snapshot_indices(_context: &RouteContext<'_>, body: &Value) -> Result<Option<Vec<String>>, HttpError> {
    match body.get("indices") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(expression)) => Ok(Some(
            expression
                .split(',')
                .map(str::trim)
                .filter(|token| !token.is_empty())
                .map(str::to_string)
                .collect(),
        )),
        Some(Value::Array(values)) => values
            .iter()
            .map(|value| {
                value
                    .as_str()
                    .map(str::to_string)
                    .ok_or_else(|| HttpError::bad_request("[indices] entries must be strings"))
            })
            .collect::<Result<Vec<_>, _>>()
            .map(Some),
        Some(other) => Err(HttpError::bad_request(format!(
            "[indices] must be a string or an array, got {other}"
        ))),
    }
}

/// `PUT /_snapshot/{repository}/{snapshot}`.
pub async fn create(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&["wait_for_completion", "master_timeout", "timeout"])?;
    let body = context.json_body(false)?;
    let indices = snapshot_indices(context, &body)?;
    let reply = context
        .engine
        .create_snapshot(
            repository(context)?,
            snapshot(context)?,
            indices.as_deref(),
        )
        .await
        .map_err(HttpError::from)?;
    Ok(RouteReply::json(200, reply))
}

/// `GET /_snapshot/{repository}/{snapshot}`.
pub fn get(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&["ignore_unavailable", "verbose"])?;
    let body = context
        .engine
        .snapshot_json(repository(context)?, Some(snapshot(context)?))
        .map_err(HttpError::from)?;
    Ok(RouteReply::json(200, body))
}

/// `GET /_snapshot/{repository}/_all`.
pub fn get_all(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&["ignore_unavailable", "verbose"])?;
    let body = context
        .engine
        .snapshot_json(repository(context)?, Some("_all"))
        .map_err(HttpError::from)?;
    Ok(RouteReply::json(200, body))
}

/// `DELETE /_snapshot/{repository}/{snapshot}`.
pub fn delete(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&["master_timeout", "timeout"])?;
    let reply = context
        .engine
        .delete_snapshot(repository(context)?, snapshot(context)?)
        .map_err(HttpError::from)?;
    Ok(RouteReply::json(200, reply))
}

/// `POST /_snapshot/{repository}/{snapshot}/_restore`.
pub async fn restore(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&["wait_for_completion", "master_timeout", "timeout"])?;
    let body = context.json_body(false)?;
    let reply = context
        .engine
        .restore_snapshot(repository(context)?, snapshot(context)?, &body)
        .await
        .map_err(HttpError::from)?;
    Ok(RouteReply::json(200, reply))
}
