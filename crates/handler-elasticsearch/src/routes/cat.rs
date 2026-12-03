//! `_cat` route help and `_cat/indices` (`T061`, `T185`; `contracts/…` §2).
//!
//! `_cat/indices` keeps the Increment-1 index resolution (`expand_wildcards`,
//! an unknown name is a `404`) and renders through the shared
//! [`spacestorage_search::cluster::cat`] renderer, so all eight tables support
//! the same `?format=json|yaml|text`, `?h=`, `?v` and `?help` contract.

use serde_json::Value;

use spacestorage_search::cluster::cat::{self as cat_render, CatKind, CatOutput, CatTable};
use spacestorage_search::index::resolve::{ExpandOptions, ExpandWildcards};

use crate::http::errors::HttpError;
use crate::routes::{RouteContext, RouteReply};

/// The documented `_cat/indices` column order.
const INDICES_COLUMNS: &[&str] = &[
    "health",
    "status",
    "index",
    "uuid",
    "pri",
    "rep",
    "docs.count",
    "docs.deleted",
    "store.size",
    "pri.store.size",
    "hidden",
];

/// `GET|HEAD /_cat` — route help. The body is text, never a fabricated index.
pub fn cat(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&["help", "format"])?;
    if let Some(format) = context.query.get("format") {
        if format != "text" && format != "json" {
            return Err(HttpError::unsupported_operation(format!(
                "parameter [format] accepts text|json, got [{format}]"
            )));
        }
        if format == "json" {
            return Ok(RouteReply::json(
                200,
                serde_json::json!([{ "route": "/_cat", "help": "Use /_cat/indices for index rows" }]),
            ));
        }
    }
    Ok(RouteReply::text(
        200,
        "/_cat/indices\n/_cat/indices/{index}\n/_cluster/health\n/_nodes\n/_plugins\n",
    ))
}

/// `GET /_cat/indices[/{index}]`.
pub fn cat_indices(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&[
        "format",
        "h",
        "v",
        "help",
        "bytes",
        "time",
        "s",
        "expand_wildcards",
    ])?;
    let flags = ExpandWildcards::parse(context.query.get("expand_wildcards").unwrap_or("open"))
        .map_err(HttpError::from)?;
    let rows: Vec<Value> = match context.params.get("index") {
        Some(expression) => {
            // Resolve the expression first: a wildcard lists every match, while
            // an unknown name keeps the documented `404` instead of a silent
            // empty table.
            let names = context
                .engine
                .resolve_names(
                    expression,
                    ExpandOptions {
                        expand_wildcards: flags,
                        ignore_unavailable: false,
                        allow_no_indices: false,
                    },
                )
                .map_err(HttpError::from)?;
            let mut rows = Vec::new();
            for name in names {
                rows.push(
                    context
                        .engine
                        .index_stats(&name)
                        .map_err(HttpError::from)?
                        .to_json(),
                );
            }
            rows
        }
        None => {
            let mut rows = Vec::new();
            for name in spacestorage_search::lifecycle::hidden::visible_names(context.engine.as_ref(), flags) {
                rows.push(
                    context
                        .engine
                        .index_stats(&name)
                        .map_err(HttpError::from)?
                        .to_json(),
                );
            }
            rows
        }
    };

    let table = CatTable {
        kind: CatKind::Indices,
        columns: INDICES_COLUMNS,
        rows,
    };
    let output = cat_render::render(
        &table,
        context.query.get("format"),
        context.query.get("h"),
        boolean(context.query.get("v")),
        boolean(context.query.get("help")),
    )
    .map_err(HttpError::from)?;
    Ok(match output {
        CatOutput::Json(value) => RouteReply::json(200, value),
        CatOutput::Text(text) => RouteReply::text(200, text),
    })
}

fn boolean(raw: Option<&str>) -> bool {
    match raw {
        None => false,
        Some("false" | "0") => false,
        Some(_) => true,
    }
}
