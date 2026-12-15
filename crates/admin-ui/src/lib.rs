//! Cerebro-like cluster map and Kibana-like console (009).

pub mod audit;
#[cfg(feature = "ch-ui")]
pub mod clickhouse;
pub mod cluster_ops;
pub mod console;
pub mod dashboards;
pub mod data_management;
pub mod discover;
pub mod jobs_view;
pub mod map;
pub mod monitoring;
pub mod namespaces;
pub mod nodes;
pub mod overview;
pub mod pages;
pub mod refusal;
pub mod search_index;
pub mod security;
pub mod shards;
pub mod shell;
pub mod ui_components;
pub mod ui_time;
pub mod visualize;
pub mod workbench;

use axum::http::{StatusCode, header};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::json;
use shell::ShellSection;
use std::collections::BTreeMap;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

pub use audit::merge_audit_page;
pub use console::{
    ConsoleAuthz, ConsoleBackend, ConsoleConfigRequest, ConsoleCreateContainer, ConsoleError,
    ConsoleQueryRequest, ConsoleService, MAX_PAGE_BYTES, MAX_PAGE_ROWS,
};
pub use jobs_view::{JobRow, compose_job_detail, compose_jobs_list};
pub use map::{
    ClusterMapView, ContainerMapEntry, MapAuthz, MapComposer, MapScope, MigrationProgress,
    NodeMapEntry, ReplicaMapEntry, ShardMapEntry, TopologySnapshot,
};
pub use monitoring::compose_monitoring_panel;
pub use namespaces::{
    DescriptorScanBudget, NamespaceContainerRow, NamespaceListRow, compose_namespace_detail,
    compose_namespace_list,
};
pub use nodes::{NodeDetailView, NodeListRow, compose_node_detail, compose_nodes_list};
pub use overview::{
    LagLine, MemberLine, NamespaceOverviewInput, OverviewComposeInput, compose_namespace_overview,
    compose_overview, filter_overview_for_namespaces,
};

/// Error code when UI is requested on first-binary / slice-11 off.
pub const UI_INGEST_SLICE11_REQUIRED: &str = "UiIngestSlice11Required";

// ---------------------------------------------------------------------------
// `opensearch_ui_*` metrics (`023` T221, `FR-OS-1624`)
// ---------------------------------------------------------------------------

/// How a `opensearch_ui_*` series is exposed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MetricKind {
    Counter,
    Gauge,
}

/// One `opensearch_ui_*` series, ready for the node's `/metrics` renderer.
#[derive(Debug, Clone, PartialEq)]
pub struct SearchUiSeries {
    pub name: &'static str,
    pub labels: Vec<(&'static str, String)>,
    pub help: &'static str,
    pub kind: MetricKind,
    pub value: f64,
}

/// Process-local counters for the search console. Page views are recorded when
/// the shell document is rendered for a section; request latency and errors are
/// recorded by the `/v1/ui/os` bridge for every allow-listed call. The node
/// appends [`search_ui_series`] to its own scrape, so these are real process
/// metrics, not a second endpoint the browser polls.
#[derive(Debug, Default)]
pub struct SearchUiMetrics {
    page_views: parking_lot::Mutex<BTreeMap<&'static str, u64>>,
    bridge_requests: AtomicU64,
    bridge_errors: AtomicU64,
    bridge_latency_us_total: AtomicU64,
    bridge_latency_us_max: AtomicU64,
}

impl SearchUiMetrics {
    /// One rendered search-console page view.
    pub fn record_page_view(&self, section: &'static str) {
        *self.page_views.lock().entry(section).or_insert(0) += 1;
    }

    /// One `/v1/ui/os` bridge call: its wall time and whether the handler
    /// answered with a success status.
    pub fn record_bridge(&self, elapsed: Duration, ok: bool) {
        let micros = u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX);
        self.bridge_requests.fetch_add(1, Ordering::Relaxed);
        if !ok {
            self.bridge_errors.fetch_add(1, Ordering::Relaxed);
        }
        self.bridge_latency_us_total
            .fetch_add(micros, Ordering::Relaxed);
        self.bridge_latency_us_max
            .fetch_max(micros, Ordering::Relaxed);
    }

    /// The series the node appends to `/metrics`.
    pub fn series(&self) -> Vec<SearchUiSeries> {
        let mut out = Vec::new();
        for (section, count) in self.page_views.lock().iter() {
            out.push(SearchUiSeries {
                name: "opensearch_ui_page_views_total",
                labels: vec![("section", (*section).to_string())],
                help: "Search-console pages rendered, by section.",
                kind: MetricKind::Counter,
                value: *count as f64,
            });
        }
        out.push(SearchUiSeries {
            name: "opensearch_ui_bridge_requests_total",
            labels: Vec::new(),
            help: "Search-console bridge requests served.",
            kind: MetricKind::Counter,
            value: self.bridge_requests.load(Ordering::Relaxed) as f64,
        });
        out.push(SearchUiSeries {
            name: "opensearch_ui_bridge_errors_total",
            labels: Vec::new(),
            help: "Search-console bridge requests the handler answered with an error status.",
            kind: MetricKind::Counter,
            value: self.bridge_errors.load(Ordering::Relaxed) as f64,
        });
        out.push(SearchUiSeries {
            name: "opensearch_ui_bridge_latency_microseconds_total",
            labels: Vec::new(),
            help: "Cumulative bridge latency in microseconds.",
            kind: MetricKind::Counter,
            value: self.bridge_latency_us_total.load(Ordering::Relaxed) as f64,
        });
        out.push(SearchUiSeries {
            name: "opensearch_ui_bridge_latency_microseconds_max",
            labels: Vec::new(),
            help: "Largest observed bridge latency in microseconds.",
            kind: MetricKind::Gauge,
            value: self.bridge_latency_us_max.load(Ordering::Relaxed) as f64,
        });
        out
    }

    /// Prometheus text exposition, used by the unit test and by a deployment
    /// that scrapes this crate without the node.
    pub fn prometheus(&self) -> String {
        let mut out = String::new();
        let mut seen: Vec<&'static str> = Vec::new();
        for series in self.series() {
            if !seen.contains(&series.name) {
                out.push_str(&format!("# HELP {} {}\n", series.name, series.help));
                out.push_str(&format!(
                    "# TYPE {} {}\n",
                    series.name,
                    match series.kind {
                        MetricKind::Counter => "counter",
                        MetricKind::Gauge => "gauge",
                    }
                ));
                seen.push(series.name);
            }
            let labels = if series.labels.is_empty() {
                String::new()
            } else {
                format!(
                    "{{{}}}",
                    series
                        .labels
                        .iter()
                        .map(|(name, value)| format!("{name}=\"{}\"", value.replace('"', "")))
                        .collect::<Vec<_>>()
                        .join(",")
                )
            };
            out.push_str(&format!("{}{} {}\n", series.name, labels, series.value));
        }
        out
    }
}

/// The process-wide search-console metrics.
pub fn search_ui_metrics() -> &'static SearchUiMetrics {
    static METRICS: OnceLock<SearchUiMetrics> = OnceLock::new();
    METRICS.get_or_init(SearchUiMetrics::default)
}

/// The series the node appends to its scrape (`FR-OS-1624`).
pub fn search_ui_series() -> Vec<SearchUiSeries> {
    search_ui_metrics().series()
}

/// Application name for `005`/`008` labels.
pub const APPLICATION_UI: &str = "spacestorage-ui";

/// Interim UI auth: bearer token principal roles (until full `014` session).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UiPrincipal {
    pub id: String,
    pub cluster_admin: bool,
    pub metrics_read_cluster: bool,
    /// Namespaces where this principal is `NAMESPACE_ADMIN`.
    pub namespace_admin: Vec<String>,
    /// Containers with `WRITE` (ns/container pairs as "ns/container").
    pub write_containers: Vec<String>,
    /// Containers with `READ`.
    pub read_containers: Vec<String>,
    /// Containers with `CREATE` in namespace (namespace names).
    pub create_namespaces: Vec<String>,
}

impl UiPrincipal {
    pub fn cluster_admin(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            cluster_admin: true,
            metrics_read_cluster: true,
            namespace_admin: vec![],
            write_containers: vec![],
            read_containers: vec![],
            create_namespaces: vec![],
        }
    }

    pub fn namespace_admin(id: impl Into<String>, ns: impl Into<String>) -> Self {
        let ns = ns.into();
        Self {
            id: id.into(),
            cluster_admin: false,
            metrics_read_cluster: false,
            namespace_admin: vec![ns.clone()],
            write_containers: vec![],
            read_containers: vec![],
            create_namespaces: vec![ns],
        }
    }

    pub fn unprivileged(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            cluster_admin: false,
            metrics_read_cluster: false,
            namespace_admin: vec![],
            write_containers: vec![],
            read_containers: vec![],
            create_namespaces: vec![],
        }
    }

    pub fn map_authz(&self) -> MapAuthz {
        if self.cluster_admin || self.metrics_read_cluster {
            MapAuthz::Cluster
        } else {
            MapAuthz::Forbidden
        }
    }

    pub fn console_authz(&self) -> ConsoleAuthz {
        ConsoleAuthz {
            principal: self.id.clone(),
            cluster_admin: self.cluster_admin,
            namespace_admin: self.namespace_admin.clone(),
            write_containers: self.write_containers.clone(),
            read_containers: self.read_containers.clone(),
            create_namespaces: self.create_namespaces.clone(),
            verb_bits: 0,
        }
    }
}

/// Shared state for mounted UI routes.
#[derive(Clone)]
pub struct AdminUiState {
    pub slice11_enabled: bool,
    pub map: MapComposer,
    pub console: ConsoleService,
    /// Resolve bearer → principal. Callers inject node token / authz.
    pub resolve_principal: std::sync::Arc<dyn Fn(&str) -> Option<UiPrincipal> + Send + Sync>,
}

impl AdminUiState {
    pub fn disabled() -> Self {
        Self {
            slice11_enabled: false,
            map: MapComposer::empty(),
            console: ConsoleService::new(false),
            resolve_principal: std::sync::Arc::new(|_| None),
        }
    }

    pub fn with_token(token: impl Into<String>, principal: UiPrincipal) -> Self {
        let expected = token.into();
        let p = principal;
        Self {
            slice11_enabled: true,
            map: MapComposer::empty(),
            console: ConsoleService::new(true),
            resolve_principal: std::sync::Arc::new(move |t| {
                if t.trim() == expected.trim() {
                    Some(p.clone())
                } else {
                    None
                }
            }),
        }
    }
}

fn slice11_required() -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(json!({ "code": UI_INGEST_SLICE11_REQUIRED })),
    )
        .into_response()
}

fn unauthorized() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        Json(json!({ "code": "unauthorized", "message": "invalid token" })),
    )
        .into_response()
}

fn forbidden() -> Response {
    (StatusCode::FORBIDDEN,).into_response()
}

fn bearer(headers: &axum::http::HeaderMap) -> &str {
    headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .strip_prefix("Bearer ")
        .unwrap_or("")
}

async fn get_cluster_map(
    axum::extract::State(state): axum::extract::State<AdminUiState>,
    headers: axum::http::HeaderMap,
    axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> Response {
    if !state.slice11_enabled {
        return slice11_required();
    }
    let Some(principal) = (state.resolve_principal)(bearer(&headers)) else {
        return unauthorized();
    };
    let authz = principal.map_authz();
    if matches!(authz, MapAuthz::Forbidden) {
        return forbidden();
    }
    let ns_filter = q.get("namespace").map(|s| s.as_str());
    match state.map.compose(&authz, ns_filter) {
        Ok(view) => Json(view).into_response(),
        Err(_) => forbidden(),
    }
}

async fn post_console_query(
    axum::extract::State(state): axum::extract::State<AdminUiState>,
    headers: axum::http::HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    if !state.slice11_enabled {
        return slice11_required();
    }
    let Some(principal) = (state.resolve_principal)(bearer(&headers)) else {
        return unauthorized();
    };
    match state.console.query(&principal.console_authz(), &body) {
        Ok(v) => Json(v).into_response(),
        Err(e) => console_err(e),
    }
}

async fn post_console_config(
    axum::extract::State(state): axum::extract::State<AdminUiState>,
    headers: axum::http::HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    if !state.slice11_enabled {
        return slice11_required();
    }
    let Some(principal) = (state.resolve_principal)(bearer(&headers)) else {
        return unauthorized();
    };
    match state.console.config(&principal.console_authz(), &body) {
        Ok(v) => Json(v).into_response(),
        Err(e) => console_err(e),
    }
}

async fn post_console_containers(
    axum::extract::State(state): axum::extract::State<AdminUiState>,
    headers: axum::http::HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    if !state.slice11_enabled {
        return slice11_required();
    }
    let Some(principal) = (state.resolve_principal)(bearer(&headers)) else {
        return unauthorized();
    };
    match state
        .console
        .create_container(&principal.console_authz(), &body)
        .await
    {
        Ok(v) => (StatusCode::CREATED, Json(v)).into_response(),
        Err(e) => console_err(e),
    }
}

fn console_err(e: console::ConsoleError) -> Response {
    let status = match e.code() {
        "forbidden" => StatusCode::FORBIDDEN,
        "payload_too_large" => StatusCode::PAYLOAD_TOO_LARGE,
        "unauthorized" => StatusCode::UNAUTHORIZED,
        _ => StatusCode::UNPROCESSABLE_ENTITY,
    };
    (
        status,
        Json(json!({ "code": e.code(), "message": e.to_string() })),
    )
        .into_response()
}

async fn ui_cluster(
    axum::extract::State(state): axum::extract::State<AdminUiState>,
    axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> Response {
    // HTML shell is public; JSON under `/v1/*` still requires SessionToken.
    if !state.slice11_enabled {
        return slice11_required();
    }
    let interval = q
        .get("interval")
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(2)
        .clamp(1, 10);
    Html(pages::cluster_map_html(interval)).into_response()
}

async fn ui_console(axum::extract::State(state): axum::extract::State<AdminUiState>) -> Response {
    // HTML shell is public; JSON under `/v1/console/*` still requires SessionToken.
    if !state.slice11_enabled {
        return slice11_required();
    }
    Html(pages::console_html()).into_response()
}

pub fn apply_shell_security_headers(resp: &mut Response) {
    let h = resp.headers_mut();
    let _ = h.insert(
        header::CONTENT_SECURITY_POLICY,
        "default-src 'self'; script-src 'self'; style-src 'self'; img-src 'self'; connect-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'self'"
            .parse()
            .unwrap(),
    );
    let _ = h.insert(
        header::HeaderName::from_static("x-content-type-options"),
        "nosniff".parse().unwrap(),
    );
    let _ = h.insert(
        header::HeaderName::from_static("referrer-policy"),
        "same-origin".parse().unwrap(),
    );
}

fn shell_html_resp(path: &str, section: ShellSection) -> Response {
    let mut resp = Html(pages::shell_html(path, section)).into_response();
    apply_shell_security_headers(&mut resp);
    resp
}

async fn ui_root(axum::extract::State(state): axum::extract::State<AdminUiState>) -> Response {
    if !state.slice11_enabled {
        return slice11_required();
    }
    Redirect::permanent("/ui/overview").into_response()
}

async fn ui_overview(axum::extract::State(state): axum::extract::State<AdminUiState>) -> Response {
    if !state.slice11_enabled {
        return slice11_required();
    }
    shell_html_resp("/ui/overview", ShellSection::Overview)
}

async fn ui_section(
    axum::extract::State(state): axum::extract::State<AdminUiState>,
    uri: axum::http::Uri,
) -> Response {
    if !state.slice11_enabled {
        return slice11_required();
    }
    let path = uri.path();
    let section = ShellSection::from_path(path).unwrap_or(ShellSection::Overview);
    shell_html_resp(path, section)
}

async fn ui_map_shell(axum::extract::State(state): axum::extract::State<AdminUiState>) -> Response {
    if !state.slice11_enabled {
        return slice11_required();
    }
    shell_html_resp("/ui/map", ShellSection::Map)
}

async fn ui_browse_shell(
    axum::extract::State(state): axum::extract::State<AdminUiState>,
) -> Response {
    if !state.slice11_enabled {
        return slice11_required();
    }
    shell_html_resp("/ui/browse", ShellSection::Browse)
}

async fn ui_cluster_redirect(
    axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> Response {
    let qs = q
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("&");
    let loc = if qs.is_empty() {
        "/ui/map".into()
    } else {
        format!("/ui/map?{qs}")
    };
    Redirect::permanent(&loc).into_response()
}

async fn ui_console_redirect(
    axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> Response {
    let qs = q
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("&");
    let loc = if qs.is_empty() {
        "/ui/browse".into()
    } else {
        format!("/ui/browse?{qs}")
    };
    Redirect::permanent(&loc).into_response()
}

async fn ui_asset(axum::extract::Path(name): axum::extract::Path<String>) -> Response {
    let mut resp = match name.as_str() {
        "shell.js" => (
            [(header::CONTENT_TYPE, "application/javascript")],
            pages::SHELL_JS,
        )
            .into_response(),
        "shell.css" => ([(header::CONTENT_TYPE, "text/css")], pages::SHELL_CSS).into_response(),
        "cluster-map.js" => (
            [(header::CONTENT_TYPE, "application/javascript")],
            include_str!("assets/cluster-map.js"),
        )
            .into_response(),
        "console.js" => (
            [(header::CONTENT_TYPE, "application/javascript")],
            include_str!("assets/console.js"),
        )
            .into_response(),
        "console.css" => (
            [(header::CONTENT_TYPE, "text/css")],
            include_str!("assets/console.css"),
        )
            .into_response(),
        "ui.css" => (
            [(header::CONTENT_TYPE, "text/css")],
            include_str!("assets/ui.css"),
        )
            .into_response(),
        "keyed.js" => (
            [(header::CONTENT_TYPE, "application/javascript")],
            include_str!("assets/keyed.js"),
        )
            .into_response(),
        "search-ui.js" => (
            [(header::CONTENT_TYPE, "application/javascript")],
            include_str!("assets/search-ui.js"),
        )
            .into_response(),
        "search-ui.css" => (
            [(header::CONTENT_TYPE, "text/css")],
            include_str!("assets/search-ui.css"),
        )
            .into_response(),
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    apply_shell_security_headers(&mut resp);
    resp
}

/// Shell HTML routes and assets (`018` contracts/shell-http.md).
pub fn ui_shell_router(state: AdminUiState) -> Router {
    Router::new()
        .route("/ui", get(ui_root))
        .route("/ui/overview", get(ui_overview))
        .route("/ui/namespaces", get(ui_section))
        .route("/ui/namespaces/{*tail}", get(ui_section))
        .route("/ui/nodes", get(ui_section))
        .route("/ui/nodes/{*tail}", get(ui_section))
        .route("/ui/monitoring", get(ui_section))
        .route("/ui/monitoring/namespaces/{*tail}", get(ui_section))
        .route("/ui/jobs", get(ui_section))
        .route("/ui/jobs/{*tail}", get(ui_section))
        .route("/ui/audit", get(ui_section))
        .route("/ui/indices", get(ui_section))
        .route("/ui/indices/{*tail}", get(ui_section))
        .route("/ui/shards", get(ui_section))
        .route("/ui/data-streams", get(ui_section))
        .route("/ui/ingest", get(ui_section))
        .route("/ui/search", get(ui_section))
        .route("/ui/discover", get(ui_section))
        .route("/ui/visualize", get(ui_section))
        .route("/ui/dashboards", get(ui_section))
        .route("/ui/snapshots", get(ui_section))
        .route("/ui/security", get(ui_section))
        .route("/ui/settings", get(ui_section))
        .route("/ui/map", get(ui_map_shell))
        .route("/ui/browse", get(ui_browse_shell))
        .route("/ui/cluster", get(ui_cluster_redirect))
        .route("/ui/console", get(ui_console_redirect))
        .route("/ui/assets/{*name}", get(ui_asset))
        .with_state(state)
}

/// Nested router for merge into node admin-http (same paths, own state).
pub fn ui_router(state: AdminUiState) -> Router {
    ui_shell_router(state.clone()).merge(
        Router::new()
            .route("/v1/cluster/map", get(get_cluster_map))
            .route("/v1/console/query", post(post_console_query))
            .route("/v1/console/config", post(post_console_config))
            .route("/v1/console/containers", post(post_console_containers))
            .with_state(state),
    )
}

/// CLI hint text for `spacestorage ui`.
pub fn ui_cli_hint(admin_http_base: &str) -> String {
    format!(
        "admin-http: {admin_http_base}\n  map:     {admin_http_base}/ui/cluster\n  console: {admin_http_base}/ui/console\n"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cluster_admin_map_authz() {
        assert!(matches!(
            UiPrincipal::cluster_admin("a").map_authz(),
            MapAuthz::Cluster
        ));
    }

    #[test]
    fn unprivileged_forbidden() {
        assert!(matches!(
            UiPrincipal::unprivileged("x").map_authz(),
            MapAuthz::Forbidden
        ));
    }
}
