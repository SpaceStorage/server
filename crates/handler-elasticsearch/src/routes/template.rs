//! Index/component template routes (`T110`; FR-OS-207/208/209).
//!
//! The route path selects the operation; the engine owns validation,
//! composition, persistence and the same-priority conflict refusal. Simulation
//! returns exactly the body a create would apply.

use crate::http::errors::HttpError;
use crate::routes::{RouteContext, RouteReply};

fn name_param<'a>(context: &'a RouteContext<'_>) -> Option<&'a str> {
    context.params.get("name").map(String::as_str)
}

/// `PUT /_index_template/{name}` and `POST /_index_template/{name}`.
pub fn put_index_template(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&["cause", "master_timeout", "timeout"])?;
    let name = name_param(context)
        .ok_or_else(|| HttpError::bad_request("the route has no {name} capture"))?;
    let body = context.json_body(true)?;
    let reply = context
        .engine
        .put_index_template(name, &body)
        .map_err(HttpError::from)?;
    Ok(RouteReply::json(200, reply))
}

/// `GET /_index_template[/{name}]`.
pub fn get_index_template(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&["local", "master_timeout"])?;
    let body = context
        .engine
        .index_templates_json(name_param(context))
        .map_err(HttpError::from)?;
    Ok(RouteReply::json(200, body))
}

/// `DELETE /_index_template/{name}`.
pub fn delete_index_template(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&["master_timeout", "timeout"])?;
    let name = name_param(context)
        .ok_or_else(|| HttpError::bad_request("the route has no {name} capture"))?;
    let reply = context
        .engine
        .delete_index_template(name)
        .map_err(HttpError::from)?;
    Ok(RouteReply::json(200, reply))
}

/// `POST /_index_template/_simulate` and `POST /_index_template/{name}/_simulate`.
pub fn simulate(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&["cause", "create", "master_timeout", "include_defaults"])?;
    let name = name_param(context).filter(|name| *name != "_simulate");
    let body = context.json_body(false)?;
    let reply = context
        .engine
        .simulate_template(name, &body)
        .map_err(HttpError::from)?;
    Ok(RouteReply::json(200, reply))
}

/// `POST /_index_template/_simulate_index/{index}`.
pub fn simulate_index(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&["cause", "create", "master_timeout", "include_defaults"])?;
    let index = context.index()?;
    let body = context.json_body(false)?;
    let reply = context
        .engine
        .simulate_index(index, &body)
        .map_err(HttpError::from)?;
    Ok(RouteReply::json(200, reply))
}

/// `PUT /_component_template/{name}` and `POST /_component_template/{name}`.
pub fn put_component_template(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&["cause", "master_timeout", "timeout"])?;
    let name = name_param(context)
        .ok_or_else(|| HttpError::bad_request("the route has no {name} capture"))?;
    let body = context.json_body(true)?;
    let reply = context
        .engine
        .put_component_template(name, &body)
        .map_err(HttpError::from)?;
    Ok(RouteReply::json(200, reply))
}

/// `GET /_component_template[/{name}]`.
pub fn get_component_template(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&["local", "master_timeout"])?;
    let body = context
        .engine
        .component_templates_json(name_param(context))
        .map_err(HttpError::from)?;
    Ok(RouteReply::json(200, body))
}

/// `DELETE /_component_template/{name}`.
pub fn delete_component_template(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&["master_timeout", "timeout"])?;
    let name = name_param(context)
        .ok_or_else(|| HttpError::bad_request("the route has no {name} capture"))?;
    let reply = context
        .engine
        .delete_component_template(name)
        .map_err(HttpError::from)?;
    Ok(RouteReply::json(200, reply))
}
