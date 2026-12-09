//! HTTP surface of the ClickHouse console (`/v1/ch/*`) and the shell mount
//! (`/ui/ch`).
//!
//! The router is state-free from axum's point of view: the node's admin router
//! owns `Arc<Node>` as its state, so a console router that demanded its own
//! `State` could not be merged into it. Instead a [`ChUiState`] is captured in
//! each handler closure. Authentication is a node-supplied
//! [`ChUiAuthenticator`] — the shipped node resolves it through the existing
//! `014` session path (`require_ui_session`), tests supply their own.
//!
//! A node without a ClickHouse engine does not build this router at all, so
//! `/ui/ch` and `/v1/ch/*` are absent rather than empty (`FR-CH-233`).

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use axum::body::Bytes;
use axum::extract::{Path, Query};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::Value;

use super::{
    BrowseRequest, CancelQueryRequest, ChUiError, ChUiScope, ChUiService, CompletionRequest,
    ExportRequest, InsertRequest, ObjectActionRequest, PartActionRequest,
};
use spacestorage_admin_ui::UiPrincipal;

/// Resolve a console request to a principal, or answer it. The shipped node
/// implements this over [`crate::UiPrincipal`] and its `014` session store.
#[async_trait]
pub trait ChUiAuthenticator: Send + Sync + 'static {
    async fn authenticate(&self, headers: &HeaderMap) -> Result<UiPrincipal, Response>;
}

/// What a console router needs: the service over the real engine and the
/// node's session resolver.
#[derive(Clone)]
pub struct ChUiState {
    pub service: ChUiService,
    pub auth: Arc<dyn ChUiAuthenticator>,
}

impl ChUiState {
    pub fn new(service: ChUiService, auth: Arc<dyn ChUiAuthenticator>) -> Self {
        Self { service, auth }
    }
}

/// Every route the console serves. The same list is what a node checks before
/// mounting, so a documented URL can never be a 404 in one build and a panel in
/// another.
pub const CH_UI_PATHS: &[(&str, &str)] = &[
    ("GET", "/v1/ch/catalog/databases"),
    ("GET", "/v1/ch/catalog/tables"),
    ("GET", "/v1/ch/catalog/table"),
    ("GET", "/v1/ch/completion"),
    ("POST", "/v1/ch/query"),
    ("POST", "/v1/ch/explain"),
    ("GET", "/v1/ch/history"),
    ("GET", "/v1/ch/history/{query_id}"),
    ("POST", "/v1/ch/browse"),
    ("POST", "/v1/ch/insert"),
    ("POST", "/v1/ch/export"),
    ("GET", "/v1/ch/parts"),
    ("POST", "/v1/ch/parts/action"),
    ("GET", "/v1/ch/views"),
    ("GET", "/v1/ch/dictionaries"),
    ("POST", "/v1/ch/objects/action"),
    ("GET", "/v1/ch/operations/cluster"),
    ("GET", "/v1/ch/operations/activity"),
    ("POST", "/v1/ch/operations/cancel"),
    ("GET", "/v1/ch/system"),
    ("GET", "/v1/ch/permissions"),
];

#[derive(Debug, Clone, Deserialize)]
struct SqlBody {
    sql: String,
}

fn scope_of(query: &HashMap<String, String>) -> ChUiScope {
    ChUiScope {
        database: query
            .get("database")
            .map(|name| name.trim().to_string())
            .filter(|name| !name.is_empty()),
    }
}

fn json_ok<T: serde::Serialize>(value: T) -> Response {
    (StatusCode::OK, Json(value)).into_response()
}

fn failure(error: ChUiError) -> Response {
    (error.status(), Json(error.body())).into_response()
}

fn parse_body<T: serde::de::DeserializeOwned>(body: &Bytes) -> Result<T, ChUiError> {
    serde_json::from_slice(body).map_err(|error| {
        ChUiError::Invalid(format!("the request body is not valid JSON: {error}"))
    })
}

fn databases_route<S>(service: ChUiService, auth: Arc<dyn ChUiAuthenticator>) -> axum::routing::MethodRouter<S>
where
    S: Clone + Send + Sync + 'static,
{
    get(
        move |headers: HeaderMap, Query(query): Query<HashMap<String, String>>| {
            let service = service.clone();
            let auth = Arc::clone(&auth);
            async move {
                let principal = match auth.authenticate(&headers).await {
                    Ok(principal) => principal,
                    Err(response) => return response,
                };
                match service.catalog_databases(&principal, &scope_of(&query)).await {
                    Ok(rows) => json_ok(rows),
                    Err(error) => failure(error),
                }
            }
        },
    )
}

fn tables_route<S>(service: ChUiService, auth: Arc<dyn ChUiAuthenticator>) -> axum::routing::MethodRouter<S>
where
    S: Clone + Send + Sync + 'static,
{
    get(
        move |headers: HeaderMap, Query(query): Query<HashMap<String, String>>| {
            let service = service.clone();
            let auth = Arc::clone(&auth);
            async move {
                let principal = match auth.authenticate(&headers).await {
                    Ok(principal) => principal,
                    Err(response) => return response,
                };
                let Some(database) = query.get("database").map(String::as_str) else {
                    return failure(ChUiError::Invalid("a database name is required".into()));
                };
                match service
                    .catalog_tables(&principal, &scope_of(&query), database)
                    .await
                {
                    Ok(rows) => json_ok(rows),
                    Err(error) => failure(error),
                }
            }
        },
    )
}

fn table_route<S>(service: ChUiService, auth: Arc<dyn ChUiAuthenticator>) -> axum::routing::MethodRouter<S>
where
    S: Clone + Send + Sync + 'static,
{
    get(
        move |headers: HeaderMap, Query(query): Query<HashMap<String, String>>| {
            let service = service.clone();
            let auth = Arc::clone(&auth);
            async move {
                let principal = match auth.authenticate(&headers).await {
                    Ok(principal) => principal,
                    Err(response) => return response,
                };
                let Some(database) = query.get("database").map(String::as_str) else {
                    return failure(ChUiError::Invalid("a database name is required".into()));
                };
                let Some(table) = query.get("table").map(String::as_str) else {
                    return failure(ChUiError::Invalid("a table name is required".into()));
                };
                match service
                    .catalog_table(&principal, &scope_of(&query), database, table)
                    .await
                {
                    Ok(value) => json_ok(value),
                    Err(error) => failure(error),
                }
            }
        },
    )
}

fn completion_route<S>(service: ChUiService, auth: Arc<dyn ChUiAuthenticator>) -> axum::routing::MethodRouter<S>
where
    S: Clone + Send + Sync + 'static,
{
    get(
        move |headers: HeaderMap, Query(query): Query<HashMap<String, String>>| {
            let service = service.clone();
            let auth = Arc::clone(&auth);
            async move {
                let principal = match auth.authenticate(&headers).await {
                    Ok(principal) => principal,
                    Err(response) => return response,
                };
                let request = CompletionRequest {
                    database: query.get("database").cloned(),
                    table: query.get("table").cloned(),
                    prefix: query.get("prefix").cloned().unwrap_or_default(),
                };
                match service
                    .complete(&principal, &scope_of(&query), &request)
                    .await
                {
                    Ok(candidates) => json_ok(candidates),
                    Err(error) => failure(error),
                }
            }
        },
    )
}

fn query_route<S>(service: ChUiService, auth: Arc<dyn ChUiAuthenticator>) -> axum::routing::MethodRouter<S>
where
    S: Clone + Send + Sync + 'static,
{
    post(
        move |headers: HeaderMap,
              Query(query): Query<HashMap<String, String>>,
              body: Bytes| {
            let service = service.clone();
            let auth = Arc::clone(&auth);
            async move {
                let principal = match auth.authenticate(&headers).await {
                    Ok(principal) => principal,
                    Err(response) => return response,
                };
                let body: SqlBody = match parse_body(&body) {
                    Ok(body) => body,
                    Err(error) => return failure(error),
                };
                match service
                    .execute(&principal, &scope_of(&query), &body.sql)
                    .await
                {
                    Ok(reply) => json_ok(reply),
                    Err(error) => failure(error),
                }
            }
        },
    )
}

fn explain_route<S>(service: ChUiService, auth: Arc<dyn ChUiAuthenticator>) -> axum::routing::MethodRouter<S>
where
    S: Clone + Send + Sync + 'static,
{
    post(
        move |headers: HeaderMap,
              Query(query): Query<HashMap<String, String>>,
              body: Bytes| {
            let service = service.clone();
            let auth = Arc::clone(&auth);
            async move {
                let principal = match auth.authenticate(&headers).await {
                    Ok(principal) => principal,
                    Err(response) => return response,
                };
                let body: SqlBody = match parse_body(&body) {
                    Ok(body) => body,
                    Err(error) => return failure(error),
                };
                match service
                    .explain(&principal, &scope_of(&query), &body.sql)
                    .await
                {
                    Ok(rows) => json_ok(rows),
                    Err(error) => failure(error),
                }
            }
        },
    )
}

fn history_route<S>(service: ChUiService, auth: Arc<dyn ChUiAuthenticator>) -> axum::routing::MethodRouter<S>
where
    S: Clone + Send + Sync + 'static,
{
    get(
        move |headers: HeaderMap, Query(query): Query<HashMap<String, String>>| {
            let service = service.clone();
            let auth = Arc::clone(&auth);
            async move {
                let principal = match auth.authenticate(&headers).await {
                    Ok(principal) => principal,
                    Err(response) => return response,
                };
                let limit = match query.get("limit").map(|raw| raw.parse::<usize>()) {
                    None => None,
                    Some(Ok(limit)) => Some(limit),
                    Some(Err(_)) => {
                        return failure(ChUiError::Invalid(
                            "limit must be a positive integer".into(),
                        ))
                    }
                };
                match service
                    .history(&principal, &scope_of(&query), limit)
                    .await
                {
                    Ok(rows) => json_ok(rows),
                    Err(error) => failure(error),
                }
            }
        },
    )
}

fn history_entry_route<S>(service: ChUiService, auth: Arc<dyn ChUiAuthenticator>) -> axum::routing::MethodRouter<S>
where
    S: Clone + Send + Sync + 'static,
{
    get(
        move |headers: HeaderMap,
              Path(query_id): Path<String>,
              Query(query): Query<HashMap<String, String>>| {
            let service = service.clone();
            let auth = Arc::clone(&auth);
            async move {
                let principal = match auth.authenticate(&headers).await {
                    Ok(principal) => principal,
                    Err(response) => return response,
                };
                match service
                    .history_entry(&principal, &scope_of(&query), &query_id)
                    .await
                {
                    Ok(entry) => json_ok(entry),
                    Err(error) => failure(error),
                }
            }
        },
    )
}

fn browse_route<S>(service: ChUiService, auth: Arc<dyn ChUiAuthenticator>) -> axum::routing::MethodRouter<S>
where
    S: Clone + Send + Sync + 'static,
{
    post(
        move |headers: HeaderMap,
              Query(query): Query<HashMap<String, String>>,
              body: Bytes| {
            let service = service.clone();
            let auth = Arc::clone(&auth);
            async move {
                let principal = match auth.authenticate(&headers).await {
                    Ok(principal) => principal,
                    Err(response) => return response,
                };
                let mut request: BrowseRequest = match parse_body(&body) {
                    Ok(request) => request,
                    Err(error) => return failure(error),
                };
                if request.database.trim().is_empty() {
                    request.database = query.get("database").cloned().unwrap_or_default();
                }
                match service.browse(&principal, &request).await {
                    Ok(page) => json_ok(page),
                    Err(error) => failure(error),
                }
            }
        },
    )
}

fn insert_route<S>(service: ChUiService, auth: Arc<dyn ChUiAuthenticator>) -> axum::routing::MethodRouter<S>
where
    S: Clone + Send + Sync + 'static,
{
    post(
        move |headers: HeaderMap, body: Bytes| {
            let service = service.clone();
            let auth = Arc::clone(&auth);
            async move {
                let principal = match auth.authenticate(&headers).await {
                    Ok(principal) => principal,
                    Err(response) => return response,
                };
                let request: InsertRequest = match parse_body(&body) {
                    Ok(request) => request,
                    Err(error) => return failure(error),
                };
                match service.insert(&principal, &request).await {
                    Ok(outcome) => json_ok(outcome),
                    Err(error) => failure(error),
                }
            }
        },
    )
}

fn export_route<S>(service: ChUiService, auth: Arc<dyn ChUiAuthenticator>) -> axum::routing::MethodRouter<S>
where
    S: Clone + Send + Sync + 'static,
{
    post(
        move |headers: HeaderMap, body: Bytes| {
            let service = service.clone();
            let auth = Arc::clone(&auth);
            async move {
                let principal = match auth.authenticate(&headers).await {
                    Ok(principal) => principal,
                    Err(response) => return response,
                };
                let request: ExportRequest = match parse_body(&body) {
                    Ok(request) => request,
                    Err(error) => return failure(error),
                };
                match service.export(&principal, &request).await {
                    Ok(body) => (
                        StatusCode::OK,
                        [
                            (header::CONTENT_TYPE, body.content_type),
                            (
                                header::CONTENT_DISPOSITION,
                                format!("attachment; filename=\"{}\"", body.filename),
                            ),
                        ],
                        body.bytes,
                    )
                        .into_response(),
                    Err(error) => failure(error),
                }
            }
        },
    )
}

fn parts_route<S>(service: ChUiService, auth: Arc<dyn ChUiAuthenticator>) -> axum::routing::MethodRouter<S>
where
    S: Clone + Send + Sync + 'static,
{
    get(
        move |headers: HeaderMap, Query(query): Query<HashMap<String, String>>| {
            let service = service.clone();
            let auth = Arc::clone(&auth);
            async move {
                let principal = match auth.authenticate(&headers).await {
                    Ok(principal) => principal,
                    Err(response) => return response,
                };
                let database = query.get("database").map(String::as_str).unwrap_or("");
                let table = query.get("table").map(String::as_str).unwrap_or("");
                match service
                    .parts(&principal, &scope_of(&query), database, table)
                    .await
                {
                    Ok(value) => json_ok(value),
                    Err(error) => failure(error),
                }
            }
        },
    )
}

fn part_action_route<S>(service: ChUiService, auth: Arc<dyn ChUiAuthenticator>) -> axum::routing::MethodRouter<S>
where
    S: Clone + Send + Sync + 'static,
{
    post(
        move |headers: HeaderMap, body: Bytes| {
            let service = service.clone();
            let auth = Arc::clone(&auth);
            async move {
                let principal = match auth.authenticate(&headers).await {
                    Ok(principal) => principal,
                    Err(response) => return response,
                };
                let request: PartActionRequest = match parse_body(&body) {
                    Ok(request) => request,
                    Err(error) => return failure(error),
                };
                match service.part_action(&principal, &request).await {
                    Ok(value) => json_ok(value),
                    Err(error) => failure(error),
                }
            }
        },
    )
}

/// The console's JSON router. A node merges this into its admin router only
/// when a ClickHouse engine is present.
///
/// The mount loops over [`CH_UI_PATHS`] and panics for a declared path without
/// a handler: a documented URL can never be a silent `404`, and a handler can
/// never exist outside the list the node advertises.
pub fn ch_ui_router<S>(state: ChUiState) -> Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    let ChUiState { service, auth } = state;
    let mut router: Router<S> = Router::new();
    for (method, path) in CH_UI_PATHS {
        let route = match (*method, *path) {
            ("GET", "/v1/ch/catalog/databases") => {
                databases_route(service.clone(), Arc::clone(&auth))
            }
            ("GET", "/v1/ch/catalog/tables") => tables_route(service.clone(), Arc::clone(&auth)),
            ("GET", "/v1/ch/catalog/table") => table_route(service.clone(), Arc::clone(&auth)),
            ("GET", "/v1/ch/completion") => completion_route(service.clone(), Arc::clone(&auth)),
            ("POST", "/v1/ch/query") => query_route(service.clone(), Arc::clone(&auth)),
            ("POST", "/v1/ch/explain") => explain_route(service.clone(), Arc::clone(&auth)),
            ("GET", "/v1/ch/history") => history_route(service.clone(), Arc::clone(&auth)),
            ("GET", "/v1/ch/history/{query_id}") => {
                history_entry_route(service.clone(), Arc::clone(&auth))
            }
            ("POST", "/v1/ch/browse") => browse_route(service.clone(), Arc::clone(&auth)),
            ("POST", "/v1/ch/insert") => insert_route(service.clone(), Arc::clone(&auth)),
            ("POST", "/v1/ch/export") => export_route(service.clone(), Arc::clone(&auth)),
            ("GET", "/v1/ch/parts") => parts_route(service.clone(), Arc::clone(&auth)),
            ("POST", "/v1/ch/parts/action") => {
                part_action_route(service.clone(), Arc::clone(&auth))
            }
            ("GET", "/v1/ch/views") => views_route(service.clone(), Arc::clone(&auth)),
            ("GET", "/v1/ch/dictionaries") => {
                dictionaries_route(service.clone(), Arc::clone(&auth))
            }
            ("POST", "/v1/ch/objects/action") => {
                object_action_route(service.clone(), Arc::clone(&auth))
            }
            ("GET", "/v1/ch/operations/cluster") => cluster_route(service.clone(), Arc::clone(&auth)),
            ("GET", "/v1/ch/operations/activity") => {
                activity_route(service.clone(), Arc::clone(&auth))
            }
            ("POST", "/v1/ch/operations/cancel") => {
                cancel_route(service.clone(), Arc::clone(&auth))
            }
            ("GET", "/v1/ch/system") => system_route(service.clone(), Arc::clone(&auth)),
            ("GET", "/v1/ch/permissions") => {
                permissions_route(service.clone(), Arc::clone(&auth))
            }
            (method, path) => panic!("{method} {path} is declared in CH_UI_PATHS with no handler"),
        };
        router = router.route(path, route);
    }
    router
}

fn parse_limit(
    query: &HashMap<String, String>,
    what: &str,
) -> Result<Option<usize>, ChUiError> {
    match query.get("limit").map(|raw| raw.parse::<usize>()) {
        None => Ok(None),
        Some(Ok(limit)) => Ok(Some(limit)),
        Some(Err(_)) => Err(ChUiError::Invalid(format!(
            "{what} limit must be a positive integer"
        ))),
    }
}

fn views_route<S>(
    service: ChUiService,
    auth: Arc<dyn ChUiAuthenticator>,
) -> axum::routing::MethodRouter<S>
where
    S: Clone + Send + Sync + 'static,
{
    get(
        move |headers: HeaderMap, Query(query): Query<HashMap<String, String>>| {
            let service = service.clone();
            let auth = Arc::clone(&auth);
            async move {
                let principal = match auth.authenticate(&headers).await {
                    Ok(principal) => principal,
                    Err(response) => return response,
                };
                match service.views(&principal, &scope_of(&query)).await {
                    Ok(value) => json_ok(value),
                    Err(error) => failure(error),
                }
            }
        },
    )
}

fn dictionaries_route<S>(
    service: ChUiService,
    auth: Arc<dyn ChUiAuthenticator>,
) -> axum::routing::MethodRouter<S>
where
    S: Clone + Send + Sync + 'static,
{
    get(
        move |headers: HeaderMap, Query(query): Query<HashMap<String, String>>| {
            let service = service.clone();
            let auth = Arc::clone(&auth);
            async move {
                let principal = match auth.authenticate(&headers).await {
                    Ok(principal) => principal,
                    Err(response) => return response,
                };
                match service.dictionaries(&principal, &scope_of(&query)).await {
                    Ok(value) => json_ok(value),
                    Err(error) => failure(error),
                }
            }
        },
    )
}

fn object_action_route<S>(
    service: ChUiService,
    auth: Arc<dyn ChUiAuthenticator>,
) -> axum::routing::MethodRouter<S>
where
    S: Clone + Send + Sync + 'static,
{
    post(
        move |headers: HeaderMap,
              Query(query): Query<HashMap<String, String>>,
              body: Bytes| {
            let service = service.clone();
            let auth = Arc::clone(&auth);
            async move {
                let principal = match auth.authenticate(&headers).await {
                    Ok(principal) => principal,
                    Err(response) => return response,
                };
                let request: ObjectActionRequest = match parse_body(&body) {
                    Ok(request) => request,
                    Err(error) => return failure(error),
                };
                match service
                    .object_action(&principal, &scope_of(&query), &request)
                    .await
                {
                    Ok(value) => json_ok(value),
                    Err(error) => failure(error),
                }
            }
        },
    )
}

fn cluster_route<S>(
    service: ChUiService,
    auth: Arc<dyn ChUiAuthenticator>,
) -> axum::routing::MethodRouter<S>
where
    S: Clone + Send + Sync + 'static,
{
    get(
        move |headers: HeaderMap, Query(query): Query<HashMap<String, String>>| {
            let service = service.clone();
            let auth = Arc::clone(&auth);
            async move {
                let principal = match auth.authenticate(&headers).await {
                    Ok(principal) => principal,
                    Err(response) => return response,
                };
                match service.cluster(&principal, &scope_of(&query)).await {
                    Ok(value) => json_ok(value),
                    Err(error) => failure(error),
                }
            }
        },
    )
}

fn activity_route<S>(
    service: ChUiService,
    auth: Arc<dyn ChUiAuthenticator>,
) -> axum::routing::MethodRouter<S>
where
    S: Clone + Send + Sync + 'static,
{
    get(
        move |headers: HeaderMap, Query(query): Query<HashMap<String, String>>| {
            let service = service.clone();
            let auth = Arc::clone(&auth);
            async move {
                let principal = match auth.authenticate(&headers).await {
                    Ok(principal) => principal,
                    Err(response) => return response,
                };
                let limit = match parse_limit(&query, "activity") {
                    Ok(limit) => limit,
                    Err(error) => return failure(error),
                };
                match service
                    .activity(&principal, &scope_of(&query), limit)
                    .await
                {
                    Ok(value) => json_ok(value),
                    Err(error) => failure(error),
                }
            }
        },
    )
}

fn cancel_route<S>(
    service: ChUiService,
    auth: Arc<dyn ChUiAuthenticator>,
) -> axum::routing::MethodRouter<S>
where
    S: Clone + Send + Sync + 'static,
{
    post(
        move |headers: HeaderMap,
              Query(query): Query<HashMap<String, String>>,
              body: Bytes| {
            let service = service.clone();
            let auth = Arc::clone(&auth);
            async move {
                let principal = match auth.authenticate(&headers).await {
                    Ok(principal) => principal,
                    Err(response) => return response,
                };
                let request: CancelQueryRequest = match parse_body(&body) {
                    Ok(request) => request,
                    Err(error) => return failure(error),
                };
                match service
                    .cancel_query(&principal, &scope_of(&query), &request)
                    .await
                {
                    Ok(value) => json_ok(value),
                    Err(error) => failure(error),
                }
            }
        },
    )
}

fn system_route<S>(
    service: ChUiService,
    auth: Arc<dyn ChUiAuthenticator>,
) -> axum::routing::MethodRouter<S>
where
    S: Clone + Send + Sync + 'static,
{
    get(
        move |headers: HeaderMap, Query(query): Query<HashMap<String, String>>| {
            let service = service.clone();
            let auth = Arc::clone(&auth);
            async move {
                let principal = match auth.authenticate(&headers).await {
                    Ok(principal) => principal,
                    Err(response) => return response,
                };
                let table = query.get("table").map(String::as_str).unwrap_or("");
                let limit = match parse_limit(&query, "system table") {
                    Ok(limit) => limit,
                    Err(error) => return failure(error),
                };
                match service
                    .system_table(&principal, &scope_of(&query), table, limit)
                    .await
                {
                    Ok(value) => json_ok(value),
                    Err(error) => failure(error),
                }
            }
        },
    )
}

fn permissions_route<S>(
    service: ChUiService,
    auth: Arc<dyn ChUiAuthenticator>,
) -> axum::routing::MethodRouter<S>
where
    S: Clone + Send + Sync + 'static,
{
    get(
        move |headers: HeaderMap, Query(query): Query<HashMap<String, String>>| {
            let service = service.clone();
            let auth = Arc::clone(&auth);
            async move {
                let principal = match auth.authenticate(&headers).await {
                    Ok(principal) => principal,
                    Err(response) => return response,
                };
                match service.permissions(&principal, &scope_of(&query)).await {
                    Ok(value) => json_ok(value),
                    Err(error) => failure(error),
                }
            }
        },
    )
}

/// One JSON value route the panel uses to discover what this build offers; it
/// never invents an option, it names the declared bounds.
pub fn ch_ui_limits() -> Value {
    serde_json::json!({
        "max_page_rows": super::CH_UI_MAX_PAGE_ROWS,
        "default_page_rows": super::CH_UI_DEFAULT_PAGE_ROWS,
        "max_export_rows": super::CH_UI_MAX_EXPORT_ROWS,
        "default_export_rows": super::CH_UI_DEFAULT_EXPORT_ROWS,
        "max_insert_rows": super::CH_UI_MAX_INSERT_ROWS,
        "max_history_rows": super::CH_UI_MAX_HISTORY_ROWS,
        "default_history_rows": super::CH_UI_DEFAULT_HISTORY_ROWS,
        "max_completions": super::CH_UI_MAX_COMPLETIONS,
        "max_system_rows": super::CH_UI_MAX_SYSTEM_ROWS,
        "default_system_rows": super::CH_UI_DEFAULT_SYSTEM_ROWS,
        "max_activity_rows": super::CH_UI_MAX_ACTIVITY_ROWS,
        "default_activity_rows": super::CH_UI_DEFAULT_ACTIVITY_ROWS,
        "export_formats": ["csv", "tsv", "jsonl"],
        "part_actions": ["detach", "attach", "drop"],
        "view_actions": ["drop"],
        "dictionary_actions": ["reload", "drop"],
        "activity_actions": ["cancel"],
    })
}
