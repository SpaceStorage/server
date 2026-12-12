//! Same-origin bridge for the `023` search-console UI (`T207`–`T213`).
//!
//! The browser must not talk to the OpenSearch port directly: the admin shell
//! and the search surface are different origins and ports. This module takes a
//! `/v1/ui/os/...` request, checks it against an explicit method+path allow
//! list, and runs the *existing* router against a [`SessionState`] built from
//! the node's one search engine. The OpenSearch JSON, including every refusal,
//! is returned byte-for-byte with an `ETag` so the keyed poller can revalidate.
//!
//! No new OpenSearch capability is introduced here: every pair on the list is a
//! route the handler really serves, and a refusal (for example the named
//! `_cluster/reroute` validation error) is passed through unchanged so the UI
//! can print the server's own reason instead of inventing one.

use std::hash::{Hash, Hasher};
use std::sync::Arc;

use axum::body::Bytes;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde_json::json;

use spacestorage_handler_elasticsearch::SessionState;
use spacestorage_handler_elasticsearch::http::ParsedRequest;
use spacestorage_handler_elasticsearch::http::response::Body;
use spacestorage_handler_elasticsearch::router::route_http;

use crate::Node;

/// The URL prefix the shell's poller reads (`keyed.js` `baseUrl`).
pub const BRIDGE_PREFIX: &str = "/v1/ui/os";

/// Explicit allow list. Everything else is refused before the router runs, so a
/// page cannot reach a route the console was not designed against.
///
/// The list is written against the real route table in
/// `crates/handler-elasticsearch/src/router.rs`: a pair is exposed only when the
/// handler serves that method and path. `_cluster/reroute` and
/// `_cluster/allocation/explain` were probes before the Convergence phase made
/// them real; they are now served routes like the rest.
pub fn bridge_allowed(method: &str, path: &str) -> bool {
    let Some(rest) = path.strip_prefix(BRIDGE_PREFIX) else {
        return false;
    };
    let rest = rest.split('?').next().unwrap_or(rest);
    let segments: Vec<&str> = rest.split('/').filter(|part| !part.is_empty()).collect();
    // A concrete index, alias, data stream or document id — never a reserved
    // `_`-prefixed API segment.
    let named = |s: &str| !s.is_empty() && !s.starts_with('_');
    match (method, segments.as_slice()) {
        // Cluster state and settings (`T207`–`T213`, `T219`).
        ("GET", ["_cluster", "health" | "stats" | "state" | "settings", ..]) => true,
        ("PUT", ["_cluster", "settings"]) => true,
        ("GET", ["_tasks", ..]) => true,
        ("GET", ["_nodes", ..]) => true,
        ("GET", ["_cat", ..]) => true,
        // Cluster operations (`T240`): the handler validates the command list and
        // answers a named `illegal_argument_exception` on an empty request.
        ("POST", ["_cluster", "reroute"]) => true,
        ("GET", ["_cluster", "allocation", "explain"]) => true,
        // Indices (`T212`).
        ("GET", [index]) if named(index) => true,
        ("GET", [index, "_stats" | "_segments"]) if named(index) => true,
        ("PUT", [index]) if named(index) => true,
        ("DELETE", [index]) if named(index) => true,
        (
            "POST",
            [
                index,
                "_close" | "_open" | "_refresh" | "_flush" | "_forcemerge",
            ],
        ) if named(index) => true,
        // Search, field capabilities and the document API (`T215`–`T218`).
        ("POST" | "GET", ["_search"]) => true,
        ("POST" | "GET", [index, "_search"]) if named(index) => true,
        ("POST" | "GET", ["_field_caps"]) => true,
        ("POST" | "GET", [index, "_field_caps"]) if named(index) => true,
        ("POST", [index, "_doc"]) if named(index) => true,
        ("PUT" | "POST" | "GET" | "DELETE", [index, "_doc", _id]) if named(index) => true,
        // SQL and PPL (`T215`).
        (
            "POST",
            ["_plugins", "_sql" | "_ppl"]
            | ["_plugins", "_sql" | "_ppl", "_explain"]
            | ["_plugins", "_sql", "close"],
        ) => true,
        // Index and component templates (`T214`).
        ("GET", ["_index_template"]) => true,
        ("GET" | "PUT" | "POST" | "DELETE", ["_index_template", name]) if named(name) => true,
        ("GET", ["_component_template"]) => true,
        ("GET" | "PUT" | "POST" | "DELETE", ["_component_template", name]) if named(name) => true,
        // Aliases (`T214`). `_cat/aliases` lists them; `_aliases` takes an action
        // body and no page sends one, so it is deliberately absent.
        ("PUT" | "POST" | "DELETE", [index, "_alias", name]) if named(index) && named(name) => true,
        // Data streams and rollover (`T214`).
        ("GET", ["_data_stream"]) => true,
        ("GET" | "PUT" | "POST" | "DELETE", ["_data_stream", name]) if named(name) => true,
        ("POST", [index, "_rollover"]) if named(index) => true,
        ("POST", [index, "_rollover", new_index]) if named(index) && named(new_index) => true,
        // ISM and ILM (`T214`).
        ("GET", ["_plugins", "_ism", "policies"]) => true,
        ("GET" | "PUT" | "POST" | "DELETE", ["_plugins", "_ism", "policies", id]) if named(id) => {
            true
        }
        ("POST", ["_plugins", "_ism", "add" | "remove", index]) if named(index) => true,
        ("GET", ["_plugins", "_ism", "explain"]) => true,
        ("GET", ["_ilm", "policy"]) => true,
        ("GET" | "PUT" | "POST" | "DELETE", ["_ilm", "policy", name]) if named(name) => true,
        ("GET", ["_ilm", "explain"]) => true,
        // Ingest pipelines (`T214`).
        ("GET", ["_ingest", "pipeline"]) => true,
        ("POST", ["_ingest", "pipeline", "_simulate"]) => true,
        ("GET" | "HEAD" | "PUT" | "POST" | "DELETE", ["_ingest", "pipeline", id]) if named(id) => {
            true
        }
        ("POST", ["_ingest", "pipeline", id, "_simulate"]) if named(id) => true,
        // Snapshots (`T219`).
        ("GET" | "PUT" | "DELETE", ["_snapshot", repository]) if named(repository) => true,
        ("GET", ["_snapshot", repository, "_all"]) if named(repository) => true,
        ("GET" | "PUT" | "DELETE", ["_snapshot", repository, snapshot])
            if named(repository) && named(snapshot) =>
        {
            true
        }
        ("POST", ["_snapshot", repository, snapshot, "_restore"])
            if named(repository) && named(snapshot) =>
        {
            true
        }
        // Security: the read-only pages only (`T219`).
        (
            "GET",
            [
                "_plugins",
                "_security",
                "api",
                "roles" | "rolesmapping" | "internalusers" | "account" | "audit",
            ],
        ) => true,
        ("GET", ["_plugins", "_security", "authinfo"]) => true,
        ("GET", ["_security", "_authenticate"]) => true,
        _ => false,
    }
}

/// The refusal envelope for a path the bridge does not expose.
pub fn refused(method: &str, path: &str) -> Response {
    (
        StatusCode::FORBIDDEN,
        axum::Json(json!({
            "error": {
                "type": "ui_bridge_refused",
                "reason": format!(
                    "the search-console bridge does not expose {method} {path}; it mirrors the Increment-1 OpenSearch routes only"
                ),
            },
            "status": 403,
        })),
    )
        .into_response()
}

fn etag(body: &[u8]) -> String {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    body.hash(&mut hasher);
    format!("\"{:016x}\"", hasher.finish())
}

/// Run one allow-listed request through the real router.
pub async fn bridge(
    node: &Arc<Node>,
    method: &str,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    body: Bytes,
) -> Response {
    let Some(engine) = node.search.as_ref() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            axum::Json(json!({
                "error": {
                    "type": "search_engine_unavailable",
                    "reason": node
                        .search_refusal
                        .clone()
                        .unwrap_or_else(|| "this node was built without a search engine".into()),
                },
                "status": 503,
            })),
        )
            .into_response();
    };

    let rest = path.strip_prefix(BRIDGE_PREFIX).unwrap_or(path);
    let target = match query {
        Some(q) if !q.is_empty() => format!("{rest}?{q}"),
        _ => rest.to_string(),
    };
    let request = ParsedRequest {
        method: method.to_string(),
        target: target.clone(),
        path: rest.to_string(),
        query: query.map(|value| value.to_string()),
        headers: vec![("content-type".into(), "application/json".into())],
        body: body.to_vec(),
        http_10: false,
    };

    let mut session = SessionState::demo(Arc::clone(&node.catalog)).with_search(Arc::clone(engine));
    // The bridge speaks for the node's own client dialect. `SessionState::demo`
    // defaults to `HandlersComplete`, which would refuse every complete-product
    // verb (data streams, ILM, snapshots, security, SQL/PPL) the pages call — a
    // refusal that says nothing true about this node.
    session.profile = super::client_dialect();
    let reply = route_http(&mut session, &request).await;

    let (content_type, bytes) = match reply.body {
        Body::Json(value) => (
            "application/json",
            serde_json::to_vec(&value).unwrap_or_else(|_| b"{}".to_vec()),
        ),
        Body::Text(text) => ("text/plain; charset=utf-8", text.into_bytes()),
    };
    let tag = etag(&bytes);
    if headers
        .get(header::IF_NONE_MATCH)
        .and_then(|value| value.to_str().ok())
        .map(|value| value.trim() == tag || value.trim() == "*")
        .unwrap_or(false)
    {
        let mut response = StatusCode::NOT_MODIFIED.into_response();
        if let Ok(value) = tag.parse() {
            response.headers_mut().insert(header::ETAG, value);
        }
        return response;
    }

    let status = StatusCode::from_u16(reply.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let mut response = (status, bytes).into_response();
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static(content_type),
    );
    if let Ok(value) = tag.parse() {
        response.headers_mut().insert(header::ETAG, value);
    }
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allow_list_covers_the_pages_and_nothing_else() {
        for (method, path) in [
            // `T207`–`T213`.
            ("GET", "/v1/ui/os/_cluster/health"),
            ("GET", "/v1/ui/os/_cluster/state?metric=routing_table"),
            ("GET", "/v1/ui/os/_cluster/settings?include_defaults=false"),
            ("PUT", "/v1/ui/os/_cluster/settings"),
            ("GET", "/v1/ui/os/_nodes"),
            ("GET", "/v1/ui/os/_nodes/n-1/stats"),
            ("GET", "/v1/ui/os/_nodes/ingest"),
            ("GET", "/v1/ui/os/_nodes/hot_threads"),
            ("GET", "/v1/ui/os/_cat/indices"),
            ("GET", "/v1/ui/os/_cat/shards"),
            ("GET", "/v1/ui/os/_cat/aliases"),
            ("GET", "/v1/ui/os/orders"),
            ("GET", "/v1/ui/os/orders/_stats"),
            ("GET", "/v1/ui/os/orders/_segments"),
            ("PUT", "/v1/ui/os/orders"),
            ("DELETE", "/v1/ui/os/orders"),
            ("POST", "/v1/ui/os/orders/_close"),
            ("POST", "/v1/ui/os/orders/_forcemerge"),
            // Honest probes.
            ("POST", "/v1/ui/os/_cluster/reroute"),
            ("GET", "/v1/ui/os/_cluster/allocation/explain?index=orders"),
            // `T214` templates, aliases, data streams, lifecycle, ingest.
            ("GET", "/v1/ui/os/_index_template"),
            ("GET", "/v1/ui/os/_index_template/logs"),
            ("PUT", "/v1/ui/os/_index_template/logs"),
            ("DELETE", "/v1/ui/os/_index_template/logs"),
            ("GET", "/v1/ui/os/_component_template"),
            ("PUT", "/v1/ui/os/_component_template/base"),
            ("PUT", "/v1/ui/os/orders/_alias/current"),
            ("DELETE", "/v1/ui/os/orders/_alias/current"),
            ("GET", "/v1/ui/os/_data_stream"),
            ("GET", "/v1/ui/os/_data_stream/logs"),
            ("PUT", "/v1/ui/os/_data_stream/logs"),
            ("DELETE", "/v1/ui/os/_data_stream/logs"),
            ("POST", "/v1/ui/os/logs/_rollover"),
            ("POST", "/v1/ui/os/logs/_rollover/logs-000002"),
            ("GET", "/v1/ui/os/_plugins/_ism/policies"),
            ("PUT", "/v1/ui/os/_plugins/_ism/policies/hot"),
            ("DELETE", "/v1/ui/os/_plugins/_ism/policies/hot"),
            ("POST", "/v1/ui/os/_plugins/_ism/add/logs"),
            ("POST", "/v1/ui/os/_plugins/_ism/remove/logs"),
            ("GET", "/v1/ui/os/_plugins/_ism/explain"),
            ("GET", "/v1/ui/os/_ilm/policy"),
            ("PUT", "/v1/ui/os/_ilm/policy/hot"),
            ("GET", "/v1/ui/os/_ilm/explain"),
            ("GET", "/v1/ui/os/_ingest/pipeline"),
            ("GET", "/v1/ui/os/_ingest/pipeline/p1"),
            ("PUT", "/v1/ui/os/_ingest/pipeline/p1"),
            ("DELETE", "/v1/ui/os/_ingest/pipeline/p1"),
            ("POST", "/v1/ui/os/_ingest/pipeline/_simulate"),
            ("POST", "/v1/ui/os/_ingest/pipeline/p1/_simulate"),
            // `T215` – `T218` search, field caps, documents, SQL/PPL.
            ("POST", "/v1/ui/os/_search"),
            ("POST", "/v1/ui/os/orders/_search"),
            ("GET", "/v1/ui/os/_field_caps?fields=*"),
            ("GET", "/v1/ui/os/orders/_field_caps"),
            ("PUT", "/v1/ui/os/ss-dashboards/_doc/dash-1"),
            ("GET", "/v1/ui/os/ss-dashboards/_doc/dash-1"),
            ("DELETE", "/v1/ui/os/ss-dashboards/_doc/dash-1"),
            ("POST", "/v1/ui/os/_plugins/_sql"),
            ("POST", "/v1/ui/os/_plugins/_sql/_explain"),
            ("POST", "/v1/ui/os/_plugins/_ppl"),
            ("POST", "/v1/ui/os/_plugins/_ppl/_explain"),
            // `T219` snapshots and security.
            ("PUT", "/v1/ui/os/_snapshot/primary"),
            ("GET", "/v1/ui/os/_snapshot/primary"),
            ("GET", "/v1/ui/os/_snapshot/primary/_all"),
            ("GET", "/v1/ui/os/_snapshot/primary/snap-1"),
            ("PUT", "/v1/ui/os/_snapshot/primary/snap-1"),
            ("DELETE", "/v1/ui/os/_snapshot/primary/snap-1"),
            ("POST", "/v1/ui/os/_snapshot/primary/snap-1/_restore"),
            ("GET", "/v1/ui/os/_plugins/_security/api/roles"),
            ("GET", "/v1/ui/os/_plugins/_security/api/rolesmapping"),
            ("GET", "/v1/ui/os/_plugins/_security/api/internalusers"),
            ("GET", "/v1/ui/os/_plugins/_security/api/account"),
            ("GET", "/v1/ui/os/_plugins/_security/api/audit"),
            ("GET", "/v1/ui/os/_plugins/_security/authinfo"),
            ("GET", "/v1/ui/os/_security/_authenticate"),
        ] {
            assert!(bridge_allowed(method, path), "{method} {path}");
        }
        for (method, path) in [
            // Not a route, not a page, or a mutation the read-only page never sends.
            ("POST", "/v1/ui/os/_bulk"),
            ("POST", "/v1/ui/os/orders/_bulk"),
            ("GET", "/v1/ui/os/_aliases"),
            ("POST", "/v1/ui/os/_aliases"),
            ("GET", "/v1/ui/os/_alias"),
            ("GET", "/v1/ui/os/_alias/current"),
            ("GET", "/v1/ui/os/_ilm/status"),
            ("GET", "/v1/ui/os/_plugins/_ism/explain/logs"),
            ("POST", "/v1/ui/os/_index_template/_simulate"),
            ("PUT", "/v1/ui/os/_plugins/_security/api/roles/hot"),
            (
                "DELETE",
                "/v1/ui/os/_plugins/_security/api/internalusers/bob",
            ),
            ("GET", "/v1/ui/os/_slm/policy"),
            ("PUT", "/v1/ui/os/_slm/policy/nightly"),
            ("GET", "/v1/ui/os/_snapshot"),
            ("POST", "/v1/ui/os/_data_stream"),
            ("GET", "/v1/ui/os/_cluster/allocation"),
            ("GET", "/v1/ui/os/_plugins/_transform/t1"),
            ("GET", "/v1/ui/os"),
        ] {
            assert!(!bridge_allowed(method, path), "{method} {path}");
        }
    }
}
