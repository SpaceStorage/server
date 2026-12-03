//! `GET|HEAD /` — cluster info (`T061`; FR-OS-012).
//!
//! The version block is the configured band and the UUID is derived from the
//! engine's real node identity. There is no hardcoded `8.15.0`, no `"demo"`
//! UUID and no invented `lucene_version`.

use serde_json::json;

use crate::http::errors::HttpError;
use crate::routes::{RouteContext, RouteReply};

pub fn info(context: &RouteContext<'_>) -> Result<RouteReply, HttpError> {
    context.ensure_known(&[])?;
    let engine = &context.engine;
    Ok(RouteReply::json(
        200,
        json!({
            "name": engine.node_id(),
            "cluster_name": "spacestorage",
            "cluster_uuid": engine.cluster_uuid().to_string(),
            "version": engine.version_band().version_object(),
            "tagline": "You Know, for Search",
        }),
    ))
}
