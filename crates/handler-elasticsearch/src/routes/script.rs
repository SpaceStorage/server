//! Stored script routes (`T173`; `FR-OS-1208`, `FR-OS-1909`, `FR-OS-1911`).
//!
//! `_scripts/{id}` stores a bounded-expression script compiled at `PUT` time, so
//! a body that would not compile can never be read back and executed.
//! `_scripts/painless/_execute` is refused by name: executing arbitrary
//! Painless outside a query context is not part of the bounded language, and a
//! refusal is the honest answer (`FR-OS-1911`).

use serde_json::json;
use spacestorage_search::script::store::context_from_query;

use crate::http::errors::HttpError;
use crate::routes::{RouteContext, RouteReply};

/// `PUT|POST /_scripts/{id}` (`?context=query|aggregation|ingest|update`).
pub fn put(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&["context"])?;
    let id = context.id()?;
    let body = context.json_body(true)?;
    if body.get("script").is_none() {
        return Err(HttpError::parsing(
            "a stored script body needs a [script] member",
        ));
    }
    let script_context = context_from_query(context.query.get("context"))
        .map_err(HttpError::from)?;
    let acknowledged = context
        .engine
        .put_script(id, &body, script_context)
        .map_err(HttpError::from)?;
    Ok(RouteReply::json(200, acknowledged))
}

/// `GET|HEAD /_scripts/{id}`.
pub fn get(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&[])?;
    let id = context.id()?;
    match context.engine.get_script(id) {
        Some(script) => {
            let script = script.get("script").cloned().unwrap_or(script);
            Ok(RouteReply::json(
                200,
                json!({ "_id": id, "found": true, "script": script }),
            ))
        }
        None => Ok(RouteReply::json(
            404,
            json!({ "_id": id, "found": false }),
        )),
    }
}

/// `DELETE /_scripts/{id}`.
pub fn delete(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&[])?;
    let id = context.id()?;
    if !context.engine.delete_script(id).map_err(HttpError::from)? {
        return Err(HttpError::not_found(format!("script [{id}] does not exist")));
    }
    Ok(RouteReply::json(200, json!({ "acknowledged": true })))
}

/// `POST /_scripts/painless/_execute` — refused by name (`OS-D14-005`).
pub fn execute_refused(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&[])?;
    Err(HttpError::unsupported_operation(
        "route [POST /_scripts/painless/_execute] is not implemented in this build; arbitrary \
         Painless execution outside a query/aggregation/ingest/update context is refused; see the \
         capability matrix row OS-D14-005",
    ))
}
