//! `_tasks`, `_tasks/{id}` and `_tasks/{id}/_cancel` (`T186`; `FR-OS-1307/1315`).
//!
//! The registry is the engine's real in-process task table: [`route_http`]
//! registers a handle before the route runs and drops it after, so a listed task
//! is work that is really in flight. Cancellation flips the handle's
//! [`spacestorage_query::CancelToken`], which `_cluster/health`'s
//! `wait_for_status` polls.
//!
//! [`route_http`]: crate::router::route_http

use crate::http::errors::HttpError;
use crate::routes::{RouteContext, RouteReply};

/// `GET /_tasks[?actions=...]`.
pub fn list(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&["actions", "detailed", "group_by", "parent_task_id"])?;
    let actions = context.query.get("actions");
    let rows = context.engine.tasks().list(actions);
    let document = context.engine.tasks().document(rows);
    Ok(RouteReply::json(200, document))
}

/// `GET /_tasks/{id}`.
pub fn get(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&[])?;
    let id = context
        .params
        .get("id")
        .ok_or_else(|| HttpError::bad_request("the route has no {id} capture"))?;
    match context.engine.tasks().get(id) {
        Some(row) => Ok(RouteReply::json(200, context.engine.tasks().document(vec![row]))),
        None => Err(HttpError::resource_not_found("task", id)),
    }
}

/// `POST /_tasks/{id}/_cancel`.
pub fn cancel(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&["actions", "nodes", "parent_task_id", "wait_for_completion"])?;
    let id = context
        .params
        .get("id")
        .ok_or_else(|| HttpError::bad_request("the route has no {id} capture"))?;
    match context.engine.tasks().cancel(id) {
        Some(row) => Ok(RouteReply::json(200, context.engine.tasks().document(vec![row]))),
        None => Err(HttpError::resource_not_found("task", id)),
    }
}
