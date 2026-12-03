//! Index administration routes (`T109`; FR-OS-204/206/212/216/217/219).
//!
//! `_aliases`, `_alias`, `_settings`, `_open`, `_close`, `_forcemerge`,
//! `_stats`, `_segments`, `_recovery` and `_resolve/index`. Every handler
//! resolves an index expression through the one resolver and reports only
//! state the engine actually has.

use serde_json::Value;
use spacestorage_search::index::forcemerge::ForceMergeOptions;
use spacestorage_search::index::resolve::{ExpandOptions, ExpandWildcards};

use crate::http::errors::HttpError;
use crate::routes::{RouteContext, RouteReply};

fn expand_options(context: &RouteContext<'_>) -> Result<ExpandOptions, HttpError> {
    let expand_wildcards = match context.query.get("expand_wildcards") {
        Some(raw) => ExpandWildcards::parse(raw).map_err(HttpError::from)?,
        None => ExpandWildcards::OPEN,
    };
    Ok(ExpandOptions {
        expand_wildcards,
        ignore_unavailable: context
            .query
            .boolean("ignore_unavailable")?
            .unwrap_or(false),
        allow_no_indices: context
            .query
            .boolean("allow_no_indices")?
            .unwrap_or(true),
    })
}

fn resolved(context: &RouteContext<'_>, expression: Option<&str>) -> Result<Vec<String>, HttpError> {
    match expression {
        Some(expression) => context
            .engine
            .resolve_names(expression, expand_options(context)?)
            .map_err(HttpError::from),
        None => Ok(context.engine.index_names()),
    }
}

fn index_param<'a>(context: &'a RouteContext<'_>) -> Option<&'a str> {
    context.params.get("index").map(String::as_str)
}

/// `POST /_aliases`.
pub fn aliases(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&[])?;
    let body = context.json_body(true)?;
    let reply = context
        .engine
        .apply_alias_actions(&body)
        .map_err(HttpError::from)?;
    Ok(RouteReply::json(200, reply))
}

/// `GET /_alias[/{name}]` and `GET /{index}/_alias[/{name}]`.
pub fn alias_get(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&["ignore_unavailable", "allow_no_indices", "expand_wildcards"])?;
    let index = index_param(context);
    let alias = context.params.get("name").map(String::as_str);
    let body = context
        .engine
        .aliases_json(index, alias)
        .map_err(HttpError::from)?;
    Ok(RouteReply::json(200, body))
}

/// `PUT|POST /{index}/_alias/{name}`.
pub fn alias_put(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&[])?;
    let index = context.index()?;
    let name = context
        .params
        .get("name")
        .map(String::as_str)
        .ok_or_else(|| HttpError::bad_request("the route has no {name} capture"))?;
    let body = context.json_body(false)?;
    let reply = context
        .engine
        .put_alias(index, name, &body)
        .map_err(HttpError::from)?;
    Ok(RouteReply::json(200, reply))
}

/// `DELETE /{index}/_alias/{name}`.
pub fn alias_delete(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&[])?;
    let index = context.index()?;
    let name = context
        .params
        .get("name")
        .map(String::as_str)
        .ok_or_else(|| HttpError::bad_request("the route has no {name} capture"))?;
    let reply = context
        .engine
        .delete_alias(index, name)
        .map_err(HttpError::from)?;
    Ok(RouteReply::json(200, reply))
}

/// `GET /{index}/_settings` and `GET /_settings`.
pub fn settings_get(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&[
        "include_defaults",
        "flat_settings",
        "ignore_unavailable",
        "allow_no_indices",
        "expand_wildcards",
    ])?;
    let include_defaults = context
        .query
        .boolean("include_defaults")?
        .unwrap_or(false);
    let names = resolved(context, index_param(context))?;
    let body = context
        .engine
        .settings_json_for(&names, include_defaults)
        .map_err(HttpError::from)?;
    // The engine returns `{"indices":{name:{"settings":…}}}`; the wire shape is
    // the bare index map.
    let body = body.get("indices").cloned().unwrap_or(body);
    Ok(RouteReply::json(200, body))
}

/// `PUT /{index}/_settings`.
pub async fn settings_put(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&[
        "preserve_existing",
        "ignore_unavailable",
        "allow_no_indices",
        "expand_wildcards",
    ])?;
    let names = resolved(context, index_param(context))?;
    let body = context.json_body(true)?;
    for name in &names {
        context
            .engine
            .update_settings(name, &body)
            .await
            .map_err(HttpError::from)?;
    }
    Ok(RouteReply::json(200, serde_json::json!({ "acknowledged": true })))
}

/// `POST /{index}/_close`.
pub fn close(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&[
        "ignore_unavailable",
        "allow_no_indices",
        "expand_wildcards",
        "wait_for_active_shards",
        "timeout",
        "master_timeout",
    ])?;
    let names = resolved(context, index_param(context))?;
    let body = context.engine.close_index(&names).map_err(HttpError::from)?;
    Ok(RouteReply::json(200, body))
}

/// `POST /{index}/_open`.
pub async fn open(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&[
        "ignore_unavailable",
        "allow_no_indices",
        "expand_wildcards",
        "wait_for_active_shards",
        "timeout",
        "master_timeout",
    ])?;
    let names = resolved(context, index_param(context))?;
    let body = context.engine.open_index(&names).await.map_err(HttpError::from)?;
    Ok(RouteReply::json(200, body))
}

/// `POST /{index}/_forcemerge` and `POST /_forcemerge`.
pub async fn forcemerge(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&[
        "max_num_segments",
        "only_expunge_deletes",
        "flush",
        "wait_for_completion",
        "ignore_unavailable",
        "allow_no_indices",
        "expand_wildcards",
    ])?;
    let names = resolved(context, index_param(context))?;
    let options = ForceMergeOptions {
        max_num_segments: context.query.u32_param("max_num_segments")?.unwrap_or(1),
        only_expunge_deletes: context
            .query
            .boolean("only_expunge_deletes")?
            .unwrap_or(false),
    };
    let body = context
        .engine
        .forcemerge(&names, options)
        .await
        .map_err(HttpError::from)?;
    Ok(RouteReply::json(200, body))
}

fn ensure_level(context: &RouteContext<'_>) -> Result<(), HttpError> {
    if let Some(level) = context.query.get("level") {
        if level != "indices" && level != "shards" {
            return Err(HttpError::bad_request(format!(
                "parameter [level] accepts indices|shards, got [{level}]"
            )));
        }
    }
    Ok(())
}

/// `GET /{index}/_stats` and `GET /_stats`.
pub fn stats(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&[
        "level",
        "ignore_unavailable",
        "allow_no_indices",
        "expand_wildcards",
    ])?;
    ensure_level(context)?;
    let names = resolved(context, index_param(context))?;
    let body = context.engine.stats_json(&names).map_err(HttpError::from)?;
    Ok(RouteReply::json(200, body))
}

/// `GET /{index}/_segments` and `GET /_segments`.
pub fn segments(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&[
        "level",
        "ignore_unavailable",
        "allow_no_indices",
        "expand_wildcards",
    ])?;
    ensure_level(context)?;
    let names = resolved(context, index_param(context))?;
    let body = context.engine.segments_json(&names).map_err(HttpError::from)?;
    Ok(RouteReply::json(200, body))
}

/// `GET /{index}/_recovery` and `GET /_recovery`.
pub fn recovery(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&[
        "level",
        "active_only",
        "detailed",
        "ignore_unavailable",
        "allow_no_indices",
        "expand_wildcards",
    ])?;
    ensure_level(context)?;
    let names = resolved(context, index_param(context))?;
    let body = context.engine.recovery_json(&names).map_err(HttpError::from)?;
    Ok(RouteReply::json(200, body))
}

/// `GET /_resolve/index/{index}`.
pub fn resolve_index(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&["expand_wildcards"])?;
    let expression = context.index()?;
    let body = context
        .engine
        .resolve_report(expression)
        .map_err(HttpError::from)?;
    Ok(RouteReply::json(200, body))
}

/// `DELETE /{index}` expression form: resolve first, then delete each.
pub fn delete_indices(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    let names = resolved(context, index_param(context))?;
    for name in &names {
        context.engine.delete_index(name).map_err(HttpError::from)?;
    }
    Ok(RouteReply::json(
        200,
        serde_json::json!({ "acknowledged": true }),
    ))
}

/// `GET /{index}` expression form.
pub fn get_indices(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    let names = resolved(context, index_param(context))?;
    if names.len() == 1 {
        if let Some(name) = names.first() {
            return Ok(RouteReply::json(
                200,
                context
                    .engine
                    .get_index(name)
                    .map_err(HttpError::from)?,
            ));
        }
    }
    let mut out = serde_json::Map::new();
    for name in names {
        out.insert(
            name.clone(),
            context.engine.get_index(&name).map_err(HttpError::from)?,
        );
    }
    Ok(RouteReply::json(200, Value::Object(out)))
}
