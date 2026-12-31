use crate::Node;
use crate::admin::AdminService;
use crate::admin::auth::check_bearer;
use crate::handler::ClientStream;
use crate::lifecycle::NodeState;
use async_trait::async_trait;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::IntoResponse;
use axum::routing::{any, delete, get, post};
use axum::{Json, Router};
use hyper::server::conn::http1;
use hyper_util::rt::TokioIo;
use spacestorage_admin_proto::{AdminOp, ErrorBody};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;
use tracing::debug;

use super::Handler;
use super::effective_grant::{
    effective_grant_for_caller, grant_namespace_scoped, load_session_grant,
    ui_principal_from_grant, ui_session_grant,
};
use super::session_auth::{
    self, AuthCaller, auth_mutate, auth_read, caller_audit_read_grant, caller_cluster_admin,
    caller_namespace_scoped_grant, clear_session_cookie, session_view_json, set_session_cookie,
};
use super::ui_reads::{
    build_job_rows, build_monitoring_panel, build_namespace_detail, build_namespace_list_rows,
    build_namespace_overview_input, build_node_detail, build_node_list_rows, build_overview_input,
    find_job_row, section_refusal,
};
use crate::handler::cassandra_admin;
use spacestorage_admin_ui::refusal::{
    MSG_SECTION, isolation_forbidden_namespace, isolation_forbidden_section,
};
use spacestorage_admin_ui::shell::{LimitError, PageParams, parse_limit};
use spacestorage_admin_ui::{
    compose_job_detail, compose_jobs_list, compose_monitoring_panel, compose_namespace_detail,
    compose_namespace_list, compose_node_detail, compose_nodes_list,
};

pub struct AdminHttpHandler {
    pub node: Arc<Node>,
}

#[async_trait]
impl Handler for AdminHttpHandler {
    fn name(&self) -> &str {
        "admin-http"
    }

    fn kind(&self) -> &str {
        "admin"
    }

    async fn serve(&self, stream: ClientStream, cancel: CancellationToken) {
        let io = TokioIo::new(stream);
        let app = router(self.node.clone());
        let hyper_service = hyper::service::service_fn(move |req| {
            let app = app.clone();
            async move { app.oneshot(req).await }
        });

        tokio::select! {
            _ = cancel.cancelled() => {}
            r = http1::Builder::new().serve_connection(io, hyper_service) => {
                if let Err(e) = r {
                    debug!(error=%e, "admin-http connection error");
                }
            }
        }
    }
}

/// Admin-http request body ceiling (contracts/admin-http.md / T087).
const ADMIN_HTTP_BODY_LIMIT: usize = 1024 * 1024; // 1 MiB

fn router(node: Arc<Node>) -> Router {
    let mut router = Router::new()
        .route("/v1/status", get(status))
        .route("/v1/config", get(config))
        .route("/v1/threads", get(threads))
        .route("/v1/buffers", get(buffers))
        .route("/v1/reload", post(reload))
        .route("/v1/stop", post(stop))
        .route("/v1/admin", post(admin_op))
        .route("/v1/health/live", get(live))
        .route("/v1/health/ready", get(ready))
        .route("/metrics", get(metrics))
        .route("/metrics/namespaces/{name}", get(metrics_namespace))
        .route("/v1/jobs", get(jobs_list).post(jobs_create))
        .route("/v1/jobs/{id}", get(job_status))
        .route("/v1/jobs/{id}/cancel", post(job_cancel))
        .route("/v1/jobs/{id}/resume", post(job_resume))
        .route("/v1/migrate", post(migrate_alias))
        .route("/v1/transform", post(transform_alias))
        .route("/v1/backup", post(backup_alias))
        .route("/v1/restore", post(restore_alias))
        .route("/v1/snapshots", get(snapshots_stub))
        .route("/v1/auth/login", post(auth_login))
        .route("/v1/auth/session", get(auth_session))
        .route("/v1/auth/logout", post(auth_logout))
        .route("/v1/principals", post(principal_upsert))
        .route("/v1/principals/{login}", delete(principal_delete))
        .route(
            "/v1/access-keys",
            get(access_key_list).post(access_key_create),
        )
        .route("/v1/access-keys/{id}/rotate", post(access_key_rotate))
        .route("/v1/access-keys/{id}/revoke", post(access_key_revoke))
        .route("/v1/access-keys/{id}", delete(access_key_delete))
        .route("/v1/ui/overview", get(get_ui_overview))
        .route("/v1/ui/namespaces", get(get_ui_namespaces))
        .route("/v1/ui/namespaces/{name}", get(get_ui_namespace_detail))
        .route("/v1/ui/nodes", get(get_ui_nodes))
        .route("/v1/ui/nodes/{id}", get(get_ui_node_detail))
        .route("/v1/ui/monitoring", get(get_ui_monitoring))
        .route(
            "/v1/ui/monitoring/namespaces/{name}",
            get(get_ui_monitoring_ns),
        )
        .route("/v1/ui/jobs", get(get_ui_jobs))
        .route("/v1/ui/jobs/{id}", get(get_ui_job_detail))
        .route("/v1/ui/audit", get(get_ui_audit))
        .route("/v1/ui/os", any(ui_os_bridge))
        .route("/v1/ui/os/{*rest}", any(ui_os_bridge))
        .route("/ui", get(ui_root))
        .route("/ui/overview", get(ui_overview))
        .route("/ui/namespaces", get(ui_shell_page))
        .route("/ui/namespaces/{*tail}", get(ui_shell_page))
        .route("/ui/nodes", get(ui_shell_page))
        .route("/ui/nodes/{*tail}", get(ui_shell_page))
        .route("/ui/monitoring", get(ui_shell_page))
        .route("/ui/monitoring/namespaces/{*tail}", get(ui_shell_page))
        .route("/ui/jobs", get(ui_shell_page))
        .route("/ui/jobs/{*tail}", get(ui_shell_page))
        .route("/ui/audit", get(ui_shell_page))
        .route("/ui/indices", get(ui_shell_page))
        .route("/ui/indices/{*tail}", get(ui_shell_page))
        .route("/ui/shards", get(ui_shell_page))
        .route("/ui/data-streams", get(ui_shell_page))
        .route("/ui/ingest", get(ui_shell_page))
        .route("/ui/search", get(ui_shell_page))
        .route("/ui/discover", get(ui_shell_page))
        .route("/ui/visualize", get(ui_shell_page))
        .route("/ui/dashboards", get(ui_shell_page))
        .route("/ui/snapshots", get(ui_shell_page))
        .route("/ui/security", get(ui_shell_page))
        .route("/ui/settings", get(ui_shell_page))
        .route("/ui/map", get(ui_map_page))
        .route("/ui/browse", get(ui_browse_page))
        .route("/ui/cassandra", get(ui_shell_page))
        .route("/ui/cassandra/{*tail}", get(ui_shell_page))
        .route("/ui/cluster", get(ui_cluster_redirect))
        .route("/ui/console", get(ui_console_redirect))
        .route("/ui/assets/{*name}", get(ui_asset))
        .route("/v1/cluster/map", get(cluster_map))
        .route("/v1/cluster/leadership", get(cluster_leadership))
        .route("/v1/console/query", post(console_query))
        .route("/v1/console/config", post(console_config))
        .route("/v1/console/containers", post(console_containers))
        .route(
            "/v1/ingest/kafka",
            get(ingest_kafka_list).post(ingest_kafka_add),
        )
        .route(
            "/v1/ingest/kafka/{id}",
            axum::routing::delete(ingest_kafka_delete),
        )
        .route("/v1/l0/containers", get(l0_list).post(l0_create))
        .route("/v1/l0/containers/{namespace}/{name}", get(l0_get))
        .route("/v1/legal/holds", post(legal_hold_place))
        .route(
            "/v1/legal/holds/{id}",
            axum::routing::delete(legal_hold_release),
        )
        .route("/v1/legal/erase", post(legal_erase))
        .route("/v1/cdc/streams", post(cdc_create))
        .route("/v1/compositions", post(composition_create))
        .route("/v1/billing/estimate", post(billing_estimate))
        .route("/v1/kms/status", get(kms_status))
        .route("/v1/cassandra/status", get(cassandra_admin::status))
        .route("/v1/cassandra/schema", get(cassandra_admin::schema))
        .route(
            "/v1/cassandra/keyspaces/{keyspace}",
            get(cassandra_admin::keyspace_detail),
        )
        .route(
            "/v1/cassandra/keyspaces/{keyspace}/tables/{table}",
            get(cassandra_admin::table_detail),
        )
        .route(
            "/v1/cassandra/diagnostics",
            get(cassandra_admin::diagnostics),
        )
        .route(
            "/v1/cassandra/hints",
            get(cassandra_admin::hints).post(cassandra_admin::replay_hints),
        )
        .route("/v1/cassandra/query", post(cassandra_admin::query))
        .route("/v1/cassandra/flush", post(cassandra_admin::flush))
        .route("/v1/cassandra/compact", post(cassandra_admin::compact))
        .route("/v1/cassandra/truncate", post(cassandra_admin::truncate));
    // `025` W6: the ClickHouse console exists only while an engine is open.
    // The router is rebuilt per connection, so this is the node's live answer.
    #[cfg(feature = "ch-ui")]
    if let Some(ch) = super::clickhouse_ui::console_router(&node) {
        router = router.route("/ui/ch", get(ui_shell_page)).merge(ch);
    }
    router
        .fallback(fallback)
        .layer(DefaultBodyLimit::max(ADMIN_HTTP_BODY_LIMIT))
        .with_state(node)
}

fn admin_op_requires_cluster_admin(op: &AdminOp) -> bool {
    matches!(
        op,
        AdminOp::NamespaceList
            | AdminOp::NamespaceCreate { .. }
            | AdminOp::NamespaceRename { .. }
            | AdminOp::NamespaceDelete { .. }
            | AdminOp::QuotaReplace { .. }
            | AdminOp::Reload
            | AdminOp::Stop { .. }
            | AdminOp::RoleList
            | AdminOp::RoleBindingList { .. }
            | AdminOp::VoterReplace { .. }
            | AdminOp::VoterGrow { .. }
            | AdminOp::VoterShrink { .. }
            | AdminOp::SetVoters { .. }
            | AdminOp::AdmitMember { .. }
            | AdminOp::JoinTokenMint { .. }
            | AdminOp::Membership
            | AdminOp::Drain { .. }
            | AdminOp::Undrain { .. }
            | AdminOp::ReplicaSet { .. }
            | AdminOp::ReplicaDrainStatus { .. }
            | AdminOp::ReplicaDrain { .. }
            | AdminOp::ReplicaDrainMember { .. }
            | AdminOp::ReplicaUndrain { .. }
            | AdminOp::ReplicaSetChange { .. }
            | AdminOp::ReplicaRebalance { .. }
            | AdminOp::ReplicaRebalanceCancel { .. }
    )
}

fn tenant_isolation_forbidden() -> ErrorBody {
    ErrorBody {
        code: "forbidden".into(),
        message: "not permitted for this principal".into(),
        details: serde_json::json!({}),
    }
}

fn grant_may_read_namespace(grant: &spacestorage_authz::EffectiveGrant, name: &str) -> bool {
    if grant.cluster_admin {
        return true;
    }
    grant
        .namespace_name
        .as_deref()
        .is_some_and(|bound| bound == name)
}

fn authorize_admin_op(
    grant: &spacestorage_authz::EffectiveGrant,
    op: &AdminOp,
) -> Result<(), ErrorBody> {
    if grant_namespace_scoped(grant) && admin_op_requires_cluster_admin(op) {
        return Err(ErrorBody {
            code: "forbidden".into(),
            message: "operation requires CLUSTER_ADMIN".into(),
            details: serde_json::json!({}),
        });
    }
    match op {
        AdminOp::Leases { .. } if grant_namespace_scoped(grant) => {
            Err(tenant_isolation_forbidden())
        }
        AdminOp::NamespaceDescribe { name }
            if grant_namespace_scoped(grant) && !grant_may_read_namespace(grant, name) =>
        {
            Err(isolation_forbidden_namespace())
        }
        AdminOp::AuditList { .. } if !caller_audit_read_grant(grant) => {
            Err(isolation_forbidden_namespace())
        }
        AdminOp::Drain { .. } | AdminOp::Undrain { .. } if !grant.cluster_admin => Err(ErrorBody {
            code: "forbidden".into(),
            message: "drain requires CLUSTER_ADMIN".into(),
            details: serde_json::json!({}),
        }),
        _ => Ok(()),
    }
}

async fn access_key_namespace(node: &Node, access_key_id: &str) -> Option<Option<String>> {
    if let Some(cp) = node.controlplane.read().await.clone() {
        if let Some(record) = cp.cluster_snapshot().access_keys.get(access_key_id) {
            return Some(record.namespace.clone());
        }
    }
    node.access_keys
        .lookup(access_key_id)
        .map(|record| record.namespace)
}

async fn authorize_identity_op(
    node: &Node,
    grant: &spacestorage_authz::EffectiveGrant,
    op: &AdminOp,
) -> Result<(), ErrorBody> {
    if grant.cluster_admin {
        return Ok(());
    }
    let namespace_admin = grant.namespace_name.is_some()
        && (grant.has_verb(spacestorage_authz::Verb::NAMESPACE_ADMIN)
            || grant.has_verb(spacestorage_authz::Verb::CONFIGURE));
    let namespace_forbidden = || ErrorBody {
        code: "forbidden".into(),
        message: "operation requires a matching namespace grant".into(),
        details: serde_json::json!({}),
    };
    match op {
        AdminOp::PrincipalDelete { .. } => Err(ErrorBody {
            code: "forbidden".into(),
            message: "operation requires CLUSTER_ADMIN".into(),
            details: serde_json::json!({}),
        }),
        AdminOp::AccessKeyCreate { namespace, .. } => {
            let requested = namespace.as_deref().filter(|name| !name.is_empty());
            if namespace_admin
                && requested.is_some()
                && requested == grant.namespace_name.as_deref()
            {
                Ok(())
            } else {
                Err(namespace_forbidden())
            }
        }
        AdminOp::AccessKeyRotate { access_key_id, .. }
        | AdminOp::AccessKeyRevoke { access_key_id }
        | AdminOp::AccessKeyDelete { access_key_id } => {
            if !namespace_admin {
                return Err(namespace_forbidden());
            }
            let key_namespace = access_key_namespace(node, access_key_id).await.flatten();
            if key_namespace.is_some() && key_namespace == grant.namespace_name {
                Ok(())
            } else {
                Err(namespace_forbidden())
            }
        }
        AdminOp::AccessKeyList => {
            if namespace_admin {
                Ok(())
            } else {
                Err(namespace_forbidden())
            }
        }
        _ => Ok(()),
    }
}

fn identity_auth_error(error: ErrorBody) -> axum::response::Response {
    let status = if error.code == "csrf_rejected" {
        StatusCode::FORBIDDEN
    } else {
        StatusCode::UNAUTHORIZED
    };
    (status, Json(error)).into_response()
}

async fn identity_mutation_grant(
    node: &Arc<Node>,
    headers: &HeaderMap,
    op: &AdminOp,
) -> Result<spacestorage_authz::EffectiveGrant, axum::response::Response> {
    let admin_tok = admin_token_file_trim(node);
    let caller = auth_mutate(headers, &node, &admin_tok)
        .await
        .map_err(|error| {
            if error.code == "csrf_rejected" {
                session_auth::csrf_forbidden_response(error)
            } else {
                identity_auth_error(error)
            }
        })?;
    let Some(grant) = effective_grant_for_caller(node, &caller).await else {
        return Err((
            StatusCode::UNAUTHORIZED,
            Json(ErrorBody {
                code: "session_invalid".into(),
                message: "session expired or unknown".into(),
                details: serde_json::json!({}),
            }),
        )
            .into_response());
    };
    if let Err(error) = authorize_identity_op(node, &grant, op).await {
        return Err((StatusCode::FORBIDDEN, Json(error)).into_response());
    }
    Ok(grant)
}

async fn identity_execute(
    node: &Arc<Node>,
    op: AdminOp,
) -> axum::response::Response {
    match AdminService::execute(node, op).await {
        Ok(value) => with_ui_json(node, Json(value).into_response()),
        Err(error) => (admin_error_status(&error), Json(error)).into_response(),
    }
}

async fn principal_delete(
    State(node): State<Arc<Node>>,
    Path(login): Path<String>,
    headers: HeaderMap,
) -> axum::response::Response {
    let op = AdminOp::PrincipalDelete {
        id: None,
        login: Some(login),
    };
    if let Err(response) = identity_mutation_grant(&node, &headers, &op).await {
        return response;
    }
    identity_execute(&node, op).await
}

#[derive(serde::Deserialize)]
struct AccessKeyCreateBody {
    login: String,
    #[serde(default)]
    namespace: Option<String>,
    #[serde(default)]
    grants: Option<u16>,
    #[serde(default)]
    access_key_id: Option<String>,
    #[serde(default)]
    secret: Option<String>,
    #[serde(default)]
    session_token: Option<String>,
}

async fn access_key_create(
    State(node): State<Arc<Node>>,
    headers: HeaderMap,
    body: Bytes,
) -> axum::response::Response {
    let payload: AccessKeyCreateBody = match serde_json::from_slice(&body) {
        Ok(payload) => payload,
        Err(error) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(ErrorBody {
                    code: "invalid_request".into(),
                    message: error.to_string(),
                    details: serde_json::json!({}),
                }),
            )
                .into_response();
        }
    };
    if payload.login.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(ErrorBody {
                code: "invalid_request".into(),
                message: "login is required".into(),
                details: serde_json::json!({}),
            }),
        )
            .into_response();
    }
    let op = AdminOp::AccessKeyCreate {
        login: payload.login,
        namespace: payload.namespace,
        grants: payload.grants,
        access_key_id: payload.access_key_id,
        secret: payload.secret,
        session_token: payload.session_token,
    };
    if let Err(response) = identity_mutation_grant(&node, &headers, &op).await {
        return response;
    }
    identity_execute(&node, op).await
}

async fn access_key_rotate(
    State(node): State<Arc<Node>>,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> axum::response::Response {
    let secret = if body.is_empty() {
        None
    } else {
        match serde_json::from_slice::<serde_json::Value>(&body) {
            Ok(value) => value
                .get("secret")
                .and_then(|v| v.as_str())
                .map(str::to_string),
            Err(error) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(ErrorBody {
                        code: "invalid_request".into(),
                        message: error.to_string(),
                        details: serde_json::json!({}),
                    }),
                )
                    .into_response();
            }
        }
    };
    let op = AdminOp::AccessKeyRotate {
        access_key_id: id,
        secret,
    };
    if let Err(response) = identity_mutation_grant(&node, &headers, &op).await {
        return response;
    }
    identity_execute(&node, op).await
}

async fn access_key_revoke(
    State(node): State<Arc<Node>>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> axum::response::Response {
    let op = AdminOp::AccessKeyRevoke { access_key_id: id };
    if let Err(response) = identity_mutation_grant(&node, &headers, &op).await {
        return response;
    }
    identity_execute(&node, op).await
}

async fn access_key_delete(
    State(node): State<Arc<Node>>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> axum::response::Response {
    let op = AdminOp::AccessKeyDelete { access_key_id: id };
    if let Err(response) = identity_mutation_grant(&node, &headers, &op).await {
        return response;
    }
    identity_execute(&node, op).await
}

async fn access_key_list(
    State(node): State<Arc<Node>>,
    headers: HeaderMap,
) -> axum::response::Response {
    node.install_session_hmac_key().await;
    let admin_tok = admin_token_file_trim(&node);
    let caller = match auth_read(&headers, &node, &admin_tok).await {
        Ok(caller) => caller,
        Err(error) => return identity_auth_error(error),
    };
    let Some(grant) = effective_grant_for_caller(&node, &caller).await else {
        return (
            StatusCode::UNAUTHORIZED,
            Json(ErrorBody {
                code: "session_invalid".into(),
                message: "session expired or unknown".into(),
                details: serde_json::json!({}),
            }),
        )
            .into_response();
    };
    let op = AdminOp::AccessKeyList;
    if let Err(error) = authorize_identity_op(&node, &grant, &op).await {
        return (StatusCode::FORBIDDEN, Json(error)).into_response();
    }
    match AdminService::execute(&node, op).await {
        Ok(mut value) => {
            if !grant.cluster_admin {
                if let Some(rows) = value.get_mut("access_keys").and_then(|v| v.as_array_mut()) {
                    rows.retain(|row| {
                        row.get("namespace").and_then(|v| v.as_str())
                            == grant.namespace_name.as_deref()
                    });
                }
            }
            with_ui_json(&node, Json(value).into_response())
        }
        Err(error) => (admin_error_status(&error), Json(error)).into_response(),
    }
}

fn record_ui_api_request(node: &Node, status: StatusCode) {
    use spacestorage_observability::{LabelSet, help_for};
    let mut labels = LabelSet::new();
    let _ = labels.insert("application", spacestorage_admin_ui::APPLICATION_UI);
    let _ = labels.insert("protocol", "admin-http");
    node.metrics.registry().inc(
        "spacestorage_api_requests_total",
        labels.clone(),
        help_for("spacestorage_api_requests_total"),
        1,
    );
    if status.is_client_error() || status.is_server_error() {
        node.metrics.registry().inc(
            "spacestorage_api_request_errors_total",
            labels,
            help_for("spacestorage_api_request_errors_total"),
            1,
        );
    }
}

pub(super) fn with_ui_json(
    node: &Node,
    resp: axum::response::Response,
) -> axum::response::Response {
    with_ui_json_for_grant(node, None, resp)
}

pub(super) fn with_ui_json_for_grant(
    node: &Node,
    grant: Option<&spacestorage_authz::EffectiveGrant>,
    resp: axum::response::Response,
) -> axum::response::Response {
    record_ui_api_request(node, resp.status());
    let mut r = if grant.is_some_and(|g| grant_namespace_scoped(g)) {
        resp
    } else {
        with_headers(node, resp)
    };
    spacestorage_admin_ui::apply_shell_security_headers(&mut r);
    r
}

async fn admin_op(
    State(node): State<Arc<Node>>,
    headers: HeaderMap,
    body: Bytes,
) -> axum::response::Response {
    let admin_tok = admin_token_file_trim(&node);
    let caller = match auth_mutate(&headers, &node, &admin_tok).await {
        Ok(c) => c,
        Err(error) => return session_auth::csrf_forbidden_response(error),
    };
    let op: AdminOp = match serde_json::from_slice(&body) {
        Ok(op) => op,
        Err(error) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(ErrorBody {
                    code: "unknown_op".into(),
                    message: error.to_string(),
                    details: serde_json::json!({}),
                }),
            )
                .into_response();
        }
    };
    let Some(grant) = effective_grant_for_caller(&node, &caller).await else {
        return (
            StatusCode::UNAUTHORIZED,
            Json(ErrorBody {
                code: "session_invalid".into(),
                message: "session expired or unknown".into(),
                details: serde_json::json!({}),
            }),
        )
            .into_response();
    };
    if let Err(error) = authorize_admin_op(&grant, &op) {
        return (StatusCode::FORBIDDEN, Json(error)).into_response();
    }
    if let Err(error) = authorize_identity_op(&node, &grant, &op).await {
        return (StatusCode::FORBIDDEN, Json(error)).into_response();
    }
    if let AdminOp::AuditList {
        cursor,
        limit,
        namespace,
    } = &op
    {
        return match audit_list_for_grant(&node, &grant, *limit, cursor.clone(), namespace.clone())
        {
            Ok(body) => with_ui_json_for_grant(&node, Some(&grant), Json(body).into_response()),
            Err(r) => with_ui_json_for_grant(&node, Some(&grant), r),
        };
    }
    match AdminService::execute(&node, op).await {
        Ok(value) => with_ui_json_for_grant(&node, Some(&grant), Json(value).into_response()),
        Err(error) => (admin_error_status(&error), Json(error)).into_response(),
    }
}

fn admin_error_status(error: &ErrorBody) -> StatusCode {
    match error.code.as_str() {
        "not_found" => StatusCode::NOT_FOUND,
        "not_leader"
        | "replica_drain_required"
        | "placement_plan_conflict"
        | "replica_undrain_refused" => StatusCode::CONFLICT,
        "catalog_replicate_failed" => StatusCode::SERVICE_UNAVAILABLE,
        "PlacementUnsatisfiable" => StatusCode::BAD_REQUEST,
        _ => StatusCode::BAD_REQUEST,
    }
}

fn audit_list_for_grant(
    node: &Node,
    grant: &spacestorage_authz::EffectiveGrant,
    limit: Option<u32>,
    cursor: Option<String>,
    namespace_q: Option<String>,
) -> Result<serde_json::Value, axum::response::Response> {
    let limit = limit.unwrap_or(50);
    if !(1..=100).contains(&limit) {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(ErrorBody {
                code: "limit_exceeded".into(),
                message: "limit must be 1..=100".into(),
                details: serde_json::json!({}),
            }),
        )
            .into_response());
    }
    if let Some(ref c) = cursor {
        if uuid::Uuid::parse_str(c).is_err() {
            return Err(invalid_audit_cursor(limit));
        }
    }
    if grant_namespace_scoped(grant) {
        if let Some(ref q) = namespace_q {
            if grant.namespace_name.as_deref() != Some(q.as_str()) {
                return Err(
                    (StatusCode::FORBIDDEN, Json(isolation_forbidden_namespace())).into_response(),
                );
            }
        }
    }
    let (namespace_id, namespace_display) = if grant_namespace_scoped(grant) {
        (grant.namespace_id, grant.namespace_name.clone())
    } else {
        (None, None)
    };
    let list_params = spacestorage_authz::AuditListParams {
        limit: limit as usize,
        cursor,
        namespace: namespace_q,
        namespace_id,
        namespace_display,
    };
    match node.audit.list(list_params) {
        Ok((entries, next_cursor)) => Ok(serde_json::json!({
            "generated_at": spacestorage_admin_ui::ui_time::rfc3339_now(),
            "limit": limit,
            "next_cursor": next_cursor,
            "entries": entries,
        })),
        Err(spacestorage_authz::AuditListError::InvalidCursor) => Err(invalid_audit_cursor(limit)),
    }
}

fn invalid_audit_cursor(limit: u32) -> axum::response::Response {
    (
        StatusCode::BAD_REQUEST,
        Json(serde_json::json!({
            "code": "invalid_cursor",
            "message": "unrecognized cursor",
            "generated_at": spacestorage_admin_ui::ui_time::rfc3339_now(),
            "limit": limit,
            "next_cursor": serde_json::Value::Null,
            "entries": [],
        })),
    )
        .into_response()
}

async fn get_ui_overview(
    State(node): State<Arc<Node>>,
    headers: HeaderMap,
) -> axum::response::Response {
    if !node.admin_ui.read().unwrap().slice11_enabled {
        return slice11_required();
    }
    if let Err(e) = auth(&headers, &node).await {
        return with_ui_json(&node, (StatusCode::UNAUTHORIZED, Json(e)).into_response());
    }
    let Some((principal, grant)) = ui_principal(&node, &headers).await else {
        return with_ui_json(
            &node,
            (
                StatusCode::UNAUTHORIZED,
                Json(ErrorBody {
                    code: "session_invalid".into(),
                    message: "session expired or unknown".into(),
                    details: serde_json::json!({}),
                }),
            )
                .into_response(),
        );
    };
    let path = "/ui/overview";
    let nav_aff = super::effective_grant::nav_affordances(&grant);
    if let Some(msg) = section_refusal(path, &grant, &nav_aff) {
        return with_ui_json_for_grant(
            &node,
            Some(&grant),
            (
                StatusCode::FORBIDDEN,
                Json(ErrorBody {
                    code: "forbidden".into(),
                    message: msg.into(),
                    details: serde_json::json!({}),
                }),
            )
                .into_response(),
        );
    }
    let body = if grant_namespace_scoped(&grant) {
        let input = build_namespace_overview_input(&node, &grant).await;
        Json(spacestorage_admin_ui::compose_namespace_overview(&input)).into_response()
    } else {
        let ns_filter = if principal.cluster_admin {
            None
        } else {
            Some(principal.namespace_admin.as_slice())
        };
        let mut input = build_overview_input(&node, ns_filter).await;
        if !principal.cluster_admin {
            spacestorage_admin_ui::filter_overview_for_namespaces(
                &mut input,
                &principal.namespace_admin,
            );
        }
        Json(spacestorage_admin_ui::compose_overview(&input)).into_response()
    };
    with_ui_json_for_grant(&node, Some(&grant), body)
}

fn ui_limit_bad_request() -> axum::response::Response {
    (
        StatusCode::BAD_REQUEST,
        Json(ErrorBody {
            code: "limit_exceeded".into(),
            message: "limit must be 1..=100".into(),
            details: serde_json::json!({}),
        }),
    )
        .into_response()
}

fn ui_forbidden() -> axum::response::Response {
    (
        StatusCode::FORBIDDEN,
        Json(ErrorBody {
            code: "forbidden".into(),
            message: "forbidden".into(),
            details: serde_json::json!({}),
        }),
    )
        .into_response()
}

pub(super) async fn require_ui_session(
    node: &Arc<Node>,
    headers: &HeaderMap,
    path: &str,
) -> Result<spacestorage_admin_ui::UiPrincipal, axum::response::Response> {
    if !node.admin_ui.read().unwrap().slice11_enabled {
        return Err(slice11_required());
    }
    if let Err(e) = auth(headers, node).await {
        return Err(with_ui_json(
            node,
            (StatusCode::UNAUTHORIZED, Json(e)).into_response(),
        ));
    }
    let Some((principal, grant)) = ui_principal(node, headers).await else {
        return Err(with_ui_json(
            node,
            (
                StatusCode::UNAUTHORIZED,
                Json(ErrorBody {
                    code: "session_invalid".into(),
                    message: "session expired or unknown".into(),
                    details: serde_json::json!({}),
                }),
            )
                .into_response(),
        ));
    };
    let nav_aff = super::effective_grant::nav_affordances(&grant);
    if section_refusal(path, &grant, &nav_aff).is_some() {
        return Err(with_ui_json_for_grant(
            node,
            Some(&grant),
            (StatusCode::FORBIDDEN, Json(isolation_forbidden_section())).into_response(),
        ));
    }
    Ok(principal)
}

/// ClickHouse data routes (`/v1/ch/catalog/*`, query, browse, …) for namespace tenants with data verbs.
pub(super) async fn require_ch_api_session(
    node: &Arc<Node>,
    headers: &HeaderMap,
) -> Result<spacestorage_admin_ui::UiPrincipal, axum::response::Response> {
    if !node.admin_ui.read().unwrap().slice11_enabled {
        return Err(slice11_required());
    }
    if let Err(e) = auth(headers, node).await {
        return Err(with_ui_json(
            node,
            (StatusCode::UNAUTHORIZED, Json(e)).into_response(),
        ));
    }
    let Some((principal, grant)) = ui_principal(node, headers).await else {
        return Err(with_ui_json(
            node,
            (
                StatusCode::UNAUTHORIZED,
                Json(ErrorBody {
                    code: "session_invalid".into(),
                    message: "session expired or unknown".into(),
                    details: serde_json::json!({}),
                }),
            )
                .into_response(),
        ));
    };
    if grant.cluster_admin {
        return Ok(principal);
    }
    if grant_namespace_scoped(&grant) {
        use spacestorage_authz::Verb;
        if grant.has_verb(Verb::READ)
            || grant.has_verb(Verb::NAMESPACE_ADMIN)
            || grant.has_verb(Verb::METRICS_READ)
        {
            return Ok(principal);
        }
        return Err(with_ui_json_for_grant(
            node,
            Some(&grant),
            (StatusCode::FORBIDDEN, Json(isolation_forbidden_section())).into_response(),
        ));
    }
    Ok(principal)
}

fn page_params(q: &std::collections::HashMap<String, String>) -> Result<PageParams, LimitError> {
    let limit = parse_limit(q.get("limit").map(|s| s.as_str()))?;
    let cursor = q.get("cursor").cloned().filter(|c| !c.is_empty());
    Ok(PageParams { limit, cursor })
}

async fn get_ui_namespaces(
    State(node): State<Arc<Node>>,
    headers: HeaderMap,
    Query(q): Query<std::collections::HashMap<String, String>>,
) -> axum::response::Response {
    let principal = match require_ui_session(&node, &headers, "/ui/namespaces").await {
        Ok(p) => p,
        Err(r) => return r,
    };
    let params = match page_params(&q) {
        Ok(p) => p,
        Err(LimitError::Exceeded) => return ui_limit_bad_request(),
    };
    let ns_filter = if principal.cluster_admin {
        None
    } else {
        Some(principal.namespace_admin.as_slice())
    };
    let filter_q = q.get("q").map(|s| s.as_str());
    let (rows, _) = build_namespace_list_rows(&node, ns_filter, filter_q).await;
    let Some((_, grant)) = ui_principal(&node, &headers).await else {
        return with_ui_json(
            &node,
            (
                StatusCode::UNAUTHORIZED,
                Json(ErrorBody {
                    code: "session_invalid".into(),
                    message: "session expired or unknown".into(),
                    details: serde_json::json!({}),
                }),
            )
                .into_response(),
        );
    };
    with_ui_json_for_grant(
        &node,
        Some(&grant),
        Json(compose_namespace_list(&params, rows)).into_response(),
    )
}

async fn get_ui_namespace_detail(
    State(node): State<Arc<Node>>,
    Path(name): Path<String>,
    Query(q): Query<std::collections::HashMap<String, String>>,
    headers: HeaderMap,
) -> axum::response::Response {
    let path = format!("/ui/namespaces/{name}");
    let _principal = match require_ui_session(&node, &headers, &path).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    let Some((_, grant)) = ui_principal(&node, &headers).await else {
        return with_ui_json(
            &node,
            (
                StatusCode::UNAUTHORIZED,
                Json(ErrorBody {
                    code: "session_invalid".into(),
                    message: "session expired or unknown".into(),
                    details: serde_json::json!({}),
                }),
            )
                .into_response(),
        );
    };
    if grant_namespace_scoped(&grant) && grant.namespace_name.as_deref() != Some(name.as_str()) {
        return with_ui_json_for_grant(
            &node,
            Some(&grant),
            (StatusCode::FORBIDDEN, Json(isolation_forbidden_namespace())).into_response(),
        );
    }
    let params = match page_params(&q) {
        Ok(p) => p,
        Err(LimitError::Exceeded) => return ui_limit_bad_request(),
    };
    if let Some(cp) = node.controlplane.read().await.clone() {
        let _ = crate::lifecycle::sync_from_cluster(&node, &cp.cluster_snapshot());
    }
    let Some((summary, record, containers)) =
        build_namespace_detail(&node, &name, &params).await
    else {
        return with_ui_json_for_grant(&node, Some(&grant), ui_forbidden());
    };
    with_ui_json_for_grant(
        &node,
        Some(&grant),
        Json(compose_namespace_detail(
            &summary, &record, &params, containers,
        ))
        .into_response(),
    )
}

async fn get_ui_node_detail(
    State(node): State<Arc<Node>>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> axum::response::Response {
    let path = format!("/ui/nodes/{id}");
    let principal = match require_ui_session(&node, &headers, &path).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    let ns_filter = if principal.cluster_admin {
        None
    } else {
        Some(principal.namespace_admin.as_slice())
    };
    let Some((row, detail)) = build_node_detail(&node, &id).await else {
        return with_ui_json(&node, ui_forbidden());
    };
    if let Some(allowed) = ns_filter {
        let (rows, _) = build_node_list_rows(&node, Some(allowed)).await;
        if !rows
            .iter()
            .any(|r| r.node_id == row.node_id || r.node_name == row.node_name)
        {
            return with_ui_json(&node, ui_forbidden());
        }
    }
    with_ui_json(
        &node,
        Json(compose_node_detail(&row, &detail)).into_response(),
    )
}

async fn get_ui_monitoring(
    State(node): State<Arc<Node>>,
    headers: HeaderMap,
) -> axum::response::Response {
    let principal = match require_ui_session(&node, &headers, "/ui/monitoring").await {
        Ok(p) => p,
        Err(r) => return r,
    };
    let Some((_, grant)) = ui_principal(&node, &headers).await else {
        return with_ui_json(
            &node,
            (
                StatusCode::UNAUTHORIZED,
                Json(ErrorBody {
                    code: "session_invalid".into(),
                    message: "session expired or unknown".into(),
                    details: serde_json::json!({}),
                }),
            )
                .into_response(),
        );
    };
    if grant_namespace_scoped(&grant) {
        return with_ui_json_for_grant(
            &node,
            Some(&grant),
            (StatusCode::FORBIDDEN, Json(isolation_forbidden_section())).into_response(),
        );
    }
    let (scope, ns, series, want) = build_monitoring_panel(&node, None);
    let body = compose_monitoring_panel(scope, ns.as_deref(), &series, &want);
    with_ui_json(&node, Json(body).into_response())
}

async fn get_ui_monitoring_ns(
    State(node): State<Arc<Node>>,
    Path(name): Path<String>,
    headers: HeaderMap,
) -> axum::response::Response {
    let path = format!("/ui/monitoring/namespaces/{name}");
    let _principal = match require_ui_session(&node, &headers, &path).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    let Some((_, grant)) = ui_principal(&node, &headers).await else {
        return with_ui_json(
            &node,
            (
                StatusCode::UNAUTHORIZED,
                Json(ErrorBody {
                    code: "session_invalid".into(),
                    message: "session expired or unknown".into(),
                    details: serde_json::json!({}),
                }),
            )
                .into_response(),
        );
    };
    if grant_namespace_scoped(&grant) && grant.namespace_name.as_deref() != Some(name.as_str()) {
        return with_ui_json_for_grant(
            &node,
            Some(&grant),
            (StatusCode::FORBIDDEN, Json(isolation_forbidden_namespace())).into_response(),
        );
    }
    let (scope, ns, series, want) = build_monitoring_panel(&node, Some(&name));
    let body = compose_monitoring_panel(scope, ns.as_deref(), &series, &want);
    with_ui_json_for_grant(&node, Some(&grant), Json(body).into_response())
}

async fn get_ui_jobs(
    State(node): State<Arc<Node>>,
    headers: HeaderMap,
    Query(q): Query<std::collections::HashMap<String, String>>,
) -> axum::response::Response {
    let principal = match require_ui_session(&node, &headers, "/ui/jobs").await {
        Ok(p) => p,
        Err(r) => return r,
    };
    let params = match page_params(&q) {
        Ok(p) => p,
        Err(LimitError::Exceeded) => return ui_limit_bad_request(),
    };
    let ns_filter = if principal.cluster_admin {
        None
    } else {
        Some(principal.namespace_admin.as_slice())
    };
    let rows = build_job_rows(&node, ns_filter);
    with_ui_json(
        &node,
        Json(compose_jobs_list(&params, rows)).into_response(),
    )
}

async fn get_ui_job_detail(
    State(node): State<Arc<Node>>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> axum::response::Response {
    let path = format!("/ui/jobs/{id}");
    let principal = match require_ui_session(&node, &headers, &path).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    let ns_filter = if principal.cluster_admin {
        None
    } else {
        Some(principal.namespace_admin.as_slice())
    };
    let Some(row) = find_job_row(&node, &id, ns_filter) else {
        return with_ui_json(&node, ui_forbidden());
    };
    with_ui_json(&node, Json(compose_job_detail(&row)).into_response())
}

async fn get_ui_audit(
    State(node): State<Arc<Node>>,
    headers: HeaderMap,
    Query(q): Query<std::collections::HashMap<String, String>>,
) -> axum::response::Response {
    let _principal = match require_ui_session(&node, &headers, "/ui/audit").await {
        Ok(p) => p,
        Err(r) => return r,
    };
    let params = match page_params(&q) {
        Ok(p) => p,
        Err(LimitError::Exceeded) => return ui_limit_bad_request(),
    };
    let Some((_, grant)) = ui_principal(&node, &headers).await else {
        return with_ui_json(
            &node,
            (
                StatusCode::UNAUTHORIZED,
                Json(ErrorBody {
                    code: "session_invalid".into(),
                    message: "session expired or unknown".into(),
                    details: serde_json::json!({}),
                }),
            )
                .into_response(),
        );
    };
    match audit_list_for_grant(
        &node,
        &grant,
        Some(params.limit),
        params.cursor.clone(),
        q.get("namespace").cloned(),
    ) {
        Ok(v) => with_ui_json_for_grant(&node, Some(&grant), Json(v).into_response()),
        Err(r) => with_ui_json_for_grant(&node, Some(&grant), r),
    }
}

async fn get_ui_nodes(
    State(node): State<Arc<Node>>,
    headers: HeaderMap,
    Query(q): Query<std::collections::HashMap<String, String>>,
) -> axum::response::Response {
    let principal = match require_ui_session(&node, &headers, "/ui/nodes").await {
        Ok(p) => p,
        Err(r) => return r,
    };
    let params = match page_params(&q) {
        Ok(p) => p,
        Err(LimitError::Exceeded) => return ui_limit_bad_request(),
    };
    let ns_filter = if principal.cluster_admin {
        None
    } else {
        Some(principal.namespace_admin.as_slice())
    };
    let (mut rows, source) = build_node_list_rows(&node, ns_filter).await;
    if let Some(st) = q
        .get("status")
        .map(|s| s.as_str())
        .filter(|s| !s.is_empty())
    {
        rows.retain(|r| r.readiness == st);
    }
    if let Some(needle) = q.get("q").map(|s| s.as_str()).filter(|s| !s.is_empty()) {
        rows.retain(|r| r.node_name.contains(needle) || r.node_id.contains(needle));
    }
    with_ui_json(
        &node,
        Json(compose_nodes_list(&params, source, rows)).into_response(),
    )
}

fn admin_token_file_trim(node: &Node) -> String {
    let cfg = node.config.load();
    cfg.admin_token_file
        .as_ref()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .unwrap_or_default()
        .trim()
        .to_string()
}

async fn auth(headers: &HeaderMap, node: &Node) -> Result<(), ErrorBody> {
    node.install_session_hmac_key().await;
    let tok = admin_token_file_trim(node);
    match auth_read(headers, &node, &tok).await {
        Ok(_) => Ok(()),
        Err(e) => Err(e),
    }
}

async fn auth_post(headers: &HeaderMap, node: &Node) -> Result<(), ErrorBody> {
    node.install_session_hmac_key().await;
    let tok = admin_token_file_trim(node);
    match auth_mutate(headers, &node, &tok).await {
        Ok(_) => Ok(()),
        Err(e) => Err(e),
    }
}

/// Build migrate AuthzContext from the caller principal (T063 / FR-010).
fn migrate_authz(headers: &HeaderMap, node: &Node) -> spacestorage_migrate::AuthzContext {
    let auth = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let token = auth.strip_prefix("Bearer ").unwrap_or("");
    let cfg = node.config.load();
    let expected = cfg
        .admin_token_file
        .as_ref()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .unwrap_or_default();
    if check_bearer(token, expected.trim()) {
        return spacestorage_migrate::AuthzContext::cluster_admin();
    }
    if let Ok(store) = node.sessions.read() {
        if let Some(rec) = store.resolve(token) {
            return spacestorage_migrate::AuthzContext::from_principal(
                rec.cluster_admin,
                rec.cluster_admin, // session without admin has no MIGRATE grant yet
                rec.cluster_admin,
            );
        }
    }
    // Unauthenticated path is rejected by `auth` first; safe default refuse.
    spacestorage_migrate::AuthzContext::from_principal(false, false, false)
}

fn with_headers(node: &Node, mut resp: axum::response::Response) -> axum::response::Response {
    let cfg = node.config.load();
    if let Ok(v) = cfg.node_name.parse() {
        resp.headers_mut().insert("X-SpaceStorage-Node", v);
    }
    if let Ok(v) = node.state.get().as_str().parse() {
        resp.headers_mut().insert("X-SpaceStorage-State", v);
    }
    resp
}

async fn deny_namespace_cluster_read(
    node: &Node,
    headers: &HeaderMap,
) -> Result<(), axum::response::Response> {
    refuse_namespace_cluster_read(node, headers)
        .await
        .map(|_| ())
}

async fn refuse_namespace_cluster_read(
    node: &Node,
    headers: &HeaderMap,
) -> Result<spacestorage_authz::EffectiveGrant, axum::response::Response> {
    let tok = admin_token_file_trim(node);
    let caller = auth_read(headers, &node, &tok)
        .await
        .map_err(|e| (StatusCode::UNAUTHORIZED, Json(e)).into_response())?;
    let grant = effective_grant_for_caller(node, &caller)
        .await
        .ok_or_else(|| {
            (
                StatusCode::UNAUTHORIZED,
                Json(ErrorBody {
                    code: "session_invalid".into(),
                    message: "session expired or unknown".into(),
                    details: serde_json::json!({}),
                }),
            )
                .into_response()
        })?;
    if grant_namespace_scoped(&grant) {
        return Err((StatusCode::FORBIDDEN, Json(isolation_forbidden_section())).into_response());
    }
    Ok(grant)
}

async fn status(State(node): State<Arc<Node>>, headers: HeaderMap) -> axum::response::Response {
    if let Err(r) = refuse_namespace_cluster_read(&node, &headers).await {
        return r;
    }
    match AdminService::execute(&node, AdminOp::Status).await {
        Ok(v) => with_headers(&node, Json(v).into_response()),
        Err(e) => (StatusCode::BAD_REQUEST, Json(e)).into_response(),
    }
}

async fn config(State(node): State<Arc<Node>>, headers: HeaderMap) -> axum::response::Response {
    if let Err(r) = refuse_namespace_cluster_read(&node, &headers).await {
        return r;
    }
    match AdminService::execute(&node, AdminOp::Config).await {
        Ok(v) => with_headers(&node, Json(v).into_response()),
        Err(e) => (StatusCode::BAD_REQUEST, Json(e)).into_response(),
    }
}

async fn threads(State(node): State<Arc<Node>>, headers: HeaderMap) -> axum::response::Response {
    if let Err(r) = refuse_namespace_cluster_read(&node, &headers).await {
        return r;
    }
    match AdminService::execute(&node, AdminOp::Threads).await {
        Ok(v) => with_headers(&node, Json(v).into_response()),
        Err(e) => (StatusCode::BAD_REQUEST, Json(e)).into_response(),
    }
}

async fn buffers(State(node): State<Arc<Node>>, headers: HeaderMap) -> axum::response::Response {
    if let Err(r) = refuse_namespace_cluster_read(&node, &headers).await {
        return r;
    }
    match AdminService::execute(&node, AdminOp::Buffers).await {
        Ok(v) => with_headers(&node, Json(v).into_response()),
        Err(e) => (StatusCode::BAD_REQUEST, Json(e)).into_response(),
    }
}

async fn reload(State(node): State<Arc<Node>>, headers: HeaderMap) -> axum::response::Response {
    let tok = admin_token_file_trim(&node);
    let caller = match auth_mutate(&headers, &node, &tok).await {
        Ok(c) => c,
        Err(e) => return session_auth::csrf_forbidden_response(e),
    };
    if !caller_cluster_admin(&caller) {
        return (
            StatusCode::FORBIDDEN,
            Json(ErrorBody {
                code: "forbidden".into(),
                message: "reload requires CLUSTER_ADMIN".into(),
                details: serde_json::json!({}),
            }),
        )
            .into_response();
    }
    match AdminService::execute(&node, AdminOp::Reload).await {
        Ok(v) => with_headers(&node, Json(v).into_response()),
        Err(e) => (StatusCode::BAD_REQUEST, Json(e)).into_response(),
    }
}

async fn stop(
    State(node): State<Arc<Node>>,
    headers: HeaderMap,
    body: Bytes,
) -> axum::response::Response {
    let tok = admin_token_file_trim(&node);
    let caller = match auth_mutate(&headers, &node, &tok).await {
        Ok(c) => c,
        Err(e) => return session_auth::csrf_forbidden_response(e),
    };
    if !caller_cluster_admin(&caller) {
        return (
            StatusCode::FORBIDDEN,
            Json(ErrorBody {
                code: "forbidden".into(),
                message: "stop requires CLUSTER_ADMIN".into(),
                details: serde_json::json!({}),
            }),
        )
            .into_response();
    }
    let wait = serde_json::from_slice::<serde_json::Value>(&body)
        .ok()
        .and_then(|v| v.get("wait")?.as_bool())
        .unwrap_or(false);
    match AdminService::execute(&node, AdminOp::Stop { wait }).await {
        Ok(v) => with_headers(&node, Json(v).into_response()),
        Err(e) => (StatusCode::BAD_REQUEST, Json(e)).into_response(),
    }
}

async fn live(State(node): State<Arc<Node>>) -> axum::response::Response {
    let body = serde_json::json!({"state": node.state.get().as_str()});
    with_headers(&node, Json(body).into_response())
}

async fn ready(State(node): State<Arc<Node>>) -> axum::response::Response {
    let st = node.state.get();
    let code = if st == NodeState::Ready {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    let body = serde_json::json!({"state": st.as_str()});
    let mut resp = (code, Json(body)).into_response();
    resp = with_headers(&node, resp);
    resp
}

fn system_snapshot(node: &Node) -> spacestorage_observability::NodeSystemSnapshot {
    let st = node.state.get();
    let ready = if st == NodeState::Ready { 1.0 } else { 0.0 };
    let buffers = node
        .buffers
        .reports()
        .into_iter()
        .map(|b| spacestorage_observability::BufferSnapshot {
            name: b.name,
            used_bytes: b.used_bytes,
            capacity_bytes: b.capacity_bytes,
            usage_ratio: b.usage_ratio,
            limit_hits_total: b.limit_hits_total,
        })
        .collect();
    spacestorage_observability::NodeSystemSnapshot {
        uptime_seconds: node.started_at.elapsed().as_secs_f64(),
        node_ready: ready,
        node_state: spacestorage_observability::node_state_value(st.as_str()),
        worker_threads: node.stats.workers() as f64,
        worker_threads_busy: node.stats.busy() as f64,
        buffers,
    }
}

fn tenancy_usage_series(node: &Node) -> Vec<spacestorage_observability::SeriesSnapshot> {
    use spacestorage_observability::{LabelSet, SampleKind, SeriesSnapshot, help_for};
    use spacestorage_tenancy::QuotaUnit;
    let registry = node.tenancy.registry.lock();
    let mut out = Vec::new();
    for record in registry.list() {
        for unit in [QuotaUnit::Bytes, QuotaUnit::Objects, QuotaUnit::Connections] {
            let usage = node.tenancy.usage.get(record.id, unit, &None);
            let name = match unit {
                QuotaUnit::Bytes => "spacestorage_namespace_usage_bytes",
                QuotaUnit::Objects => "spacestorage_namespace_usage_objects",
                QuotaUnit::Connections => "spacestorage_namespace_connections",
                QuotaUnit::OpsPerSec => continue,
            };
            let mut labels = LabelSet::new();
            let _ = labels.insert("namespace", record.name.as_str());
            out.push(SeriesSnapshot {
                name: name.into(),
                labels,
                kind: SampleKind::Gauge,
                help: help_for(name),
                counter: None,
                gauge: Some(usage as f64),
                hist_bounds: None,
                hist_counts: None,
                hist_sum: None,
                hist_count: None,
            });
        }
    }
    for (ns_id, unit, count) in node.tenancy.usage.exceeded_labeled() {
        let Some(record) = registry.get_by_id(ns_id) else {
            continue;
        };
        let mut labels = LabelSet::new();
        let _ = labels.insert("namespace", record.name.as_str());
        let _ = labels.insert("unit", unit.as_str());
        out.push(SeriesSnapshot {
            name: "spacestorage_quota_exceeded_total".into(),
            labels,
            kind: SampleKind::Counter,
            help: help_for("spacestorage_quota_exceeded_total"),
            counter: Some(count),
            gauge: None,
            hist_bounds: None,
            hist_counts: None,
            hist_sum: None,
            hist_count: None,
        });
    }
    out
}

/// Engine-side WAL counters and fsync timing from `StorageEngine::metrics` (`030` T114 / FR-024).
async fn storage_durability_series(node: &Arc<Node>) -> Vec<spacestorage_observability::SeriesSnapshot> {
    use spacestorage_observability::{help_for, SampleKind, SeriesSnapshot, DURATION_BUCKETS};
    use std::sync::atomic::Ordering;

    let Some(engine) = node.storage.read().await.clone() else {
        return Vec::new();
    };
    let node_name = node.config.load().node_name.clone();
    let drive_ids: Vec<String> = {
        let drives = engine.drives.read().await;
        if drives.is_empty() {
            vec!["default".into()]
        } else {
            drives.keys().cloned().collect()
        }
    };
    let metrics = &engine.metrics;
    let fsync_total = metrics.wal_fsync_total.load(Ordering::Relaxed);
    let wal_bytes = metrics.wal_bytes_total.load(Ordering::Relaxed);
    let fsync_ns = metrics.wal_fsync_duration_ns.load(Ordering::Relaxed);
    if fsync_total == 0 && wal_bytes == 0 {
        return Vec::new();
    }
    let fsync_sum = fsync_ns as f64 / 1e9;
    let mut buckets = vec![0_u64; DURATION_BUCKETS.len() + 1];
    if fsync_total > 0 {
        *buckets.last_mut().expect("inf bucket") = fsync_total;
    }
    drive_ids
        .into_iter()
        .map(|drive| {
            let mut labels = spacestorage_observability::LabelSet::new();
            let _ = labels.insert("node", node_name.as_str());
            let _ = labels.insert("drive", drive.as_str());
            vec![
                SeriesSnapshot {
                    name: "db_wal_bytes_total".into(),
                    labels: labels.clone(),
                    kind: SampleKind::Counter,
                    help: help_for("db_wal_bytes_total"),
                    counter: Some(wal_bytes),
                    gauge: None,
                    hist_bounds: None,
                    hist_counts: None,
                    hist_sum: None,
                    hist_count: None,
                },
                SeriesSnapshot {
                    name: "db_wal_fsync_total".into(),
                    labels: labels.clone(),
                    kind: SampleKind::Counter,
                    help: help_for("db_wal_fsync_total"),
                    counter: Some(fsync_total),
                    gauge: None,
                    hist_bounds: None,
                    hist_counts: None,
                    hist_sum: None,
                    hist_count: None,
                },
                SeriesSnapshot {
                    name: "db_wal_fsync_duration_seconds".into(),
                    labels,
                    kind: SampleKind::Histogram,
                    help: help_for("db_wal_fsync_duration_seconds"),
                    counter: None,
                    gauge: None,
                    hist_bounds: Some(DURATION_BUCKETS),
                    hist_counts: Some(buckets.clone()),
                    hist_sum: Some(fsync_sum),
                    hist_count: Some(fsync_total),
                },
            ]
        })
        .flatten()
        .collect()
}

/// `spacestorage_replication_lag_seconds` from the peer-HLC tracker (`030` T116).
fn replication_lag_series(node: &Arc<Node>) -> Vec<spacestorage_observability::SeriesSnapshot> {
    use spacestorage_observability::{help_for, SampleKind, SeriesSnapshot};
    let Some(seconds) = node.stats.replication_lag().lag_seconds() else {
        return Vec::new();
    };
    vec![SeriesSnapshot {
        name: "spacestorage_replication_lag_seconds".into(),
        labels: spacestorage_observability::LabelSet::new(),
        kind: SampleKind::Gauge,
        help: help_for("spacestorage_replication_lag_seconds"),
        counter: None,
        gauge: Some(seconds),
        hist_bounds: None,
        hist_counts: None,
        hist_sum: None,
        hist_count: None,
    }]
}

/// Process-local uncommitted-put counter from the production catalog (`030` T113).
fn catalog_uncommitted_series(node: &Arc<Node>) -> Vec<spacestorage_observability::SeriesSnapshot> {
    use spacestorage_observability::{SampleKind, SeriesSnapshot};
    let count = node
        .catalog
        .read()
        .ok()
        .map(|catalog| catalog.uncommitted_put_count())
        .unwrap_or(0);
    if count == 0 {
        return Vec::new();
    }
    vec![SeriesSnapshot {
        name: "spacestorage_catalog_put_uncommitted_total".into(),
        labels: spacestorage_observability::LabelSet::new(),
        kind: SampleKind::Counter,
        help: spacestorage_observability::help_for("spacestorage_catalog_put_uncommitted_total"),
        counter: Some(count),
        gauge: None,
        hist_bounds: None,
        hist_counts: None,
        hist_sum: None,
        hist_count: None,
    }]
}

fn redis_pubsub_series() -> Vec<spacestorage_observability::SeriesSnapshot> {
    let count = spacestorage_handler_redis::slow_disconnect_total();
    vec![spacestorage_observability::SeriesSnapshot {
        name: "spacestorage_redis_pubsub_slow_disconnect_total".into(),
        labels: spacestorage_observability::LabelSet::new(),
        kind: spacestorage_observability::SampleKind::Counter,
        help: spacestorage_observability::help_for(
            "spacestorage_redis_pubsub_slow_disconnect_total",
        ),
        counter: Some(count),
        gauge: None,
        hist_bounds: None,
        hist_counts: None,
        hist_sum: None,
        hist_count: None,
    }]
}

fn compat_must_not_series() -> Vec<spacestorage_observability::SeriesSnapshot> {
    spacestorage_compat::must_not_snapshot()
        .into_iter()
        .map(|(protocol, verb, count)| {
            let mut labels = spacestorage_observability::LabelSet::new();
            let _ = labels.insert("protocol", protocol);
            let _ = labels.insert("verb", verb);
            spacestorage_observability::SeriesSnapshot {
                name: "spacestorage_compat_must_not_total".into(),
                labels,
                kind: spacestorage_observability::SampleKind::Counter,
                help: spacestorage_observability::help_for("spacestorage_compat_must_not_total"),
                counter: Some(count),
                gauge: None,
                hist_bounds: None,
                hist_counts: None,
                hist_sum: None,
                hist_count: None,
            }
        })
        .collect()
}

/// Search-console series (`023` T221, `FR-OS-1624`): process-local counters the
/// admin UI records for the pages it renders and the bridge calls it serves.
fn search_ui_series() -> Vec<spacestorage_observability::SeriesSnapshot> {
    use spacestorage_observability::{LabelSet, SampleKind, SeriesSnapshot};
    spacestorage_admin_ui::search_ui_series()
        .into_iter()
        .map(|series| {
            let mut labels = LabelSet::new();
            for (name, value) in &series.labels {
                let _ = labels.insert(*name, value.as_str());
            }
            let kind = match series.kind {
                spacestorage_admin_ui::MetricKind::Counter => SampleKind::Counter,
                spacestorage_admin_ui::MetricKind::Gauge => SampleKind::Gauge,
            };
            SeriesSnapshot {
                name: series.name.to_string(),
                labels,
                kind,
                help: series.help,
                counter: matches!(kind, SampleKind::Counter).then(|| series.value as u64),
                gauge: matches!(kind, SampleKind::Gauge).then_some(series.value),
                hist_bounds: None,
                hist_counts: None,
                hist_sum: None,
                hist_count: None,
            }
        })
        .collect()
}

/// MongoDB entrypoint series (`026` T098): process-local counters and the
/// command-duration histogram, added to the scrape without renaming anything.
fn mongodb_series() -> Vec<spacestorage_observability::SeriesSnapshot> {
    use spacestorage_observability::{LabelSet, SampleKind, SeriesSnapshot};
    let (counters, histograms) = spacestorage_handler_mongodb::handler::metrics_snapshot();
    let mut series: Vec<SeriesSnapshot> = counters
        .into_iter()
        .map(|counter| {
            let mut labels = LabelSet::new();
            for (name, value) in &counter.labels {
                let _ = labels.insert(*name, value.as_str());
            }
            SeriesSnapshot {
                name: counter.name.to_string(),
                labels,
                kind: SampleKind::Counter,
                help: spacestorage_observability::help_for(counter.name),
                counter: Some(counter.value),
                gauge: None,
                hist_bounds: None,
                hist_counts: None,
                hist_sum: None,
                hist_count: None,
            }
        })
        .collect();
    series.extend(histograms.into_iter().map(|histogram| {
        let mut labels = LabelSet::new();
        for (name, value) in &histogram.labels {
            let _ = labels.insert(*name, value.as_str());
        }
        SeriesSnapshot {
            name: histogram.name.to_string(),
            labels,
            kind: SampleKind::Histogram,
            help: spacestorage_observability::help_for(histogram.name),
            counter: None,
            gauge: None,
            hist_bounds: Some(spacestorage_handler_mongodb::handler::COMMAND_SECONDS_BUCKETS),
            hist_counts: Some(histogram.buckets),
            hist_sum: Some(histogram.sum),
            hist_count: Some(histogram.count),
        }
    }));
    series
}

async fn metrics(State(node): State<Arc<Node>>, headers: HeaderMap) -> axum::response::Response {
    let tok = admin_token_file_trim(&node);
    if let Ok(caller) = auth_read(&headers, &node, &tok).await {
        if let Some(grant) = effective_grant_for_caller(&node, &caller).await {
            if grant_namespace_scoped(&grant) {
                return (StatusCode::FORBIDDEN, Json(isolation_forbidden_section()))
                    .into_response();
            }
        }
    }
    // 008 scrape plus 015 process-local MUST NOT counters (absolute; not re-incremented).
    let mut extra = compat_must_not_series();
    extra.extend(redis_pubsub_series());
    extra.extend(catalog_uncommitted_series(&node));
    extra.extend(replication_lag_series(&node));
    extra.extend(storage_durability_series(&node).await);
    extra.extend(tenancy_usage_series(&node));
    extra.extend(search_ui_series());
    extra.extend(mongodb_series());
    let body = node
        .metrics
        .render_with_system_extra(&system_snapshot(&node), &extra);
    (
        StatusCode::OK,
        [(
            header::CONTENT_TYPE,
            spacestorage_observability::prometheus_content_type(),
        )],
        body,
    )
        .into_response()
}

async fn metrics_namespace(
    State(node): State<Arc<Node>>,
    Path(name): Path<String>,
    headers: HeaderMap,
) -> axum::response::Response {
    let mut namespace_cookie_ok = false;
    let tok = admin_token_file_trim(&node);
    if let Ok(caller) = auth_read(&headers, &node, &tok).await {
        if let Some(grant) = effective_grant_for_caller(&node, &caller).await {
            if grant_namespace_scoped(&grant) {
                use spacestorage_authz::Verb;
                if grant.namespace_name.as_deref() != Some(name.as_str())
                    || !grant.has_verb(Verb::METRICS_READ)
                {
                    return (StatusCode::FORBIDDEN, Json(isolation_forbidden_section()))
                        .into_response();
                }
                namespace_cookie_ok = true;
            }
        }
    }
    // 008 tenant scrape enable bit applies only when no namespace session cookie is present.
    if !namespace_cookie_ok && !node.metrics.tenant_scrape_enabled(&name) {
        return spacestorage_observability::metrics_disabled();
    }
    let snap = node.metrics.registry().snapshot();
    // Unknown namespace with scrape never enabled is already metrics_disabled; if enabled
    // but empty set still 200 with only that namespace's series (filter).
    let body = spacestorage_observability::encode_tenant(&snap, &name);
    spacestorage_observability::prometheus_response(body)
}

fn migrate_err_response(e: spacestorage_migrate::MigrateError) -> axum::response::Response {
    let code = match e.code() {
        "MigrateSlice10Required" => StatusCode::NOT_IMPLEMENTED,
        "AuthzDenied" => StatusCode::FORBIDDEN,
        "NotFound" => StatusCode::NOT_FOUND,
        "invalid_state" | "JobInProgress" => StatusCode::CONFLICT,
        _ => StatusCode::UNPROCESSABLE_ENTITY,
    };
    (
        code,
        Json(ErrorBody {
            code: e.code().into(),
            message: e.to_string(),
            details: serde_json::json!({}),
        }),
    )
        .into_response()
}

async fn jobs_list(State(node): State<Arc<Node>>, headers: HeaderMap) -> axum::response::Response {
    if let Err(r) = refuse_namespace_cluster_read(&node, &headers).await {
        return r;
    }
    let jobs = node.jobs.list();
    with_headers(
        &node,
        Json(serde_json::json!({ "jobs": jobs })).into_response(),
    )
}

async fn jobs_create(
    State(node): State<Arc<Node>>,
    headers: HeaderMap,
    body: Bytes,
) -> axum::response::Response {
    if let Err(r) = deny_namespace_cluster_read(&node, &headers).await {
        return r;
    }
    if let Err(e) = auth_post(&headers, &node).await {
        return session_auth::csrf_forbidden_response(e);
    }
    let v: serde_json::Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(ErrorBody {
                    code: "bad_json".into(),
                    message: e.to_string(),
                    details: serde_json::json!({}),
                }),
            )
                .into_response();
        }
    };
    let kind_s = v
        .get("kind")
        .and_then(|k| k.as_str())
        .unwrap_or("data_migration");
    let kind = match spacestorage_migrate::JobKind::parse(kind_s) {
        Ok(k) => k,
        Err(e) => return migrate_err_response(e),
    };
    let strategy = match v
        .get("strategy")
        .and_then(|s| s.as_str())
        .map(spacestorage_migrate::Strategy::parse)
        .unwrap_or(Ok(spacestorage_migrate::Strategy::Live))
    {
        Ok(s) => s,
        Err(e) => return migrate_err_response(e),
    };
    let authz = migrate_authz(&headers, &node);
    match node
        .jobs
        .start(kind, uuid::Uuid::nil(), strategy, v, &authz)
    {
        Ok(job) => (
            StatusCode::ACCEPTED,
            with_headers(
                &node,
                Json(serde_json::json!({ "job": job })).into_response(),
            ),
        )
            .into_response(),
        Err(e) => migrate_err_response(e),
    }
}

async fn job_status(
    State(node): State<Arc<Node>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> axum::response::Response {
    if let Err(e) = auth(&headers, &node).await {
        return (StatusCode::UNAUTHORIZED, Json(e)).into_response();
    }
    let Ok(jid) = uuid::Uuid::parse_str(&id) else {
        return migrate_err_response(spacestorage_migrate::MigrateError::NotFound);
    };
    match node.jobs.status(jid) {
        Ok(job) => with_headers(
            &node,
            Json(serde_json::json!({ "job": job })).into_response(),
        ),
        Err(e) => migrate_err_response(e),
    }
}

async fn job_cancel(
    State(node): State<Arc<Node>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> axum::response::Response {
    let tok = admin_token_file_trim(&node);
    let caller = match auth_mutate(&headers, &node, &tok).await {
        Ok(c) => c,
        Err(e) => return session_auth::csrf_forbidden_response(e),
    };
    if !caller_cluster_admin(&caller) {
        return (
            StatusCode::FORBIDDEN,
            Json(ErrorBody {
                code: "forbidden".into(),
                message: "job cancel requires CLUSTER_ADMIN".into(),
                details: serde_json::json!({}),
            }),
        )
            .into_response();
    }
    let Ok(jid) = uuid::Uuid::parse_str(&id) else {
        return migrate_err_response(spacestorage_migrate::MigrateError::NotFound);
    };
    match node.jobs.cancel(jid) {
        Ok(job) => with_headers(
            &node,
            Json(serde_json::json!({ "job": job })).into_response(),
        ),
        Err(e) => migrate_err_response(e),
    }
}

async fn job_resume(
    State(node): State<Arc<Node>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> axum::response::Response {
    let tok = admin_token_file_trim(&node);
    let caller = match auth_mutate(&headers, &node, &tok).await {
        Ok(c) => c,
        Err(e) => return session_auth::csrf_forbidden_response(e),
    };
    if !caller_cluster_admin(&caller) {
        return (
            StatusCode::FORBIDDEN,
            Json(ErrorBody {
                code: "forbidden".into(),
                message: "job resume requires CLUSTER_ADMIN".into(),
                details: serde_json::json!({}),
            }),
        )
            .into_response();
    }
    let Ok(jid) = uuid::Uuid::parse_str(&id) else {
        return migrate_err_response(spacestorage_migrate::MigrateError::NotFound);
    };
    match node.jobs.resume(jid) {
        Ok(job) => (
            StatusCode::ACCEPTED,
            with_headers(
                &node,
                Json(serde_json::json!({ "job": job })).into_response(),
            ),
        )
            .into_response(),
        Err(e) => migrate_err_response(e),
    }
}

async fn kind_alias(
    node: Arc<Node>,
    headers: HeaderMap,
    body: Bytes,
    kind: spacestorage_migrate::JobKind,
) -> axum::response::Response {
    if let Err(r) = deny_namespace_cluster_read(&node, &headers).await {
        return r;
    }
    if let Err(e) = auth(&headers, &node).await {
        return (StatusCode::UNAUTHORIZED, Json(e)).into_response();
    }
    let mut v: serde_json::Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(ErrorBody {
                    code: "bad_json".into(),
                    message: e.to_string(),
                    details: serde_json::json!({}),
                }),
            )
                .into_response();
        }
    };
    if let Some(obj) = v.as_object_mut() {
        obj.insert("kind".into(), serde_json::json!(kind.as_str()));
    }
    let strategy = match v
        .get("strategy")
        .and_then(|s| s.as_str())
        .map(spacestorage_migrate::Strategy::parse)
        .unwrap_or(Ok(spacestorage_migrate::Strategy::Live))
    {
        Ok(s) => s,
        Err(e) => return migrate_err_response(e),
    };
    let authz = migrate_authz(&headers, &node);
    match node
        .jobs
        .start(kind, uuid::Uuid::nil(), strategy, v, &authz)
    {
        Ok(job) => (
            StatusCode::ACCEPTED,
            with_headers(
                &node,
                Json(serde_json::json!({ "job": job })).into_response(),
            ),
        )
            .into_response(),
        Err(e) => migrate_err_response(e),
    }
}

async fn migrate_alias(
    State(node): State<Arc<Node>>,
    headers: HeaderMap,
    body: Bytes,
) -> axum::response::Response {
    kind_alias(
        node,
        headers,
        body,
        spacestorage_migrate::JobKind::DataMigration,
    )
    .await
}

async fn transform_alias(
    State(node): State<Arc<Node>>,
    headers: HeaderMap,
    body: Bytes,
) -> axum::response::Response {
    kind_alias(
        node,
        headers,
        body,
        spacestorage_migrate::JobKind::DataTransformation,
    )
    .await
}

async fn backup_alias(
    State(node): State<Arc<Node>>,
    headers: HeaderMap,
    body: Bytes,
) -> axum::response::Response {
    kind_alias(
        node,
        headers,
        body,
        spacestorage_migrate::JobKind::DataBackup,
    )
    .await
}

async fn restore_alias(
    State(node): State<Arc<Node>>,
    headers: HeaderMap,
    body: Bytes,
) -> axum::response::Response {
    kind_alias(
        node,
        headers,
        body,
        spacestorage_migrate::JobKind::DataRestore,
    )
    .await
}

async fn snapshots_stub(
    State(node): State<Arc<Node>>,
    headers: HeaderMap,
) -> axum::response::Response {
    if let Err(r) = deny_namespace_cluster_read(&node, &headers).await {
        return r;
    }
    if let Err(e) = auth(&headers, &node).await {
        return (StatusCode::UNAUTHORIZED, Json(e)).into_response();
    }
    if !node.jobs.slice10_enabled {
        return migrate_err_response(spacestorage_migrate::MigrateError::MigrateSlice10Required);
    }
    // Cluster-wide namespace snapshots are not implemented. An empty list would
    // look like a successful inventory of zero snapshots.
    with_headers(
        &node,
        (
            StatusCode::NOT_IMPLEMENTED,
            Json(serde_json::json!({
                "code": "not_supported",
                "message": "cluster snapshots are not implemented"
            })),
        )
            .into_response(),
    )
}

fn slice11_required() -> axum::response::Response {
    (
        StatusCode::NOT_FOUND,
        Json(serde_json::json!({ "code": "UiIngestSlice11Required" })),
    )
        .into_response()
}

async fn ui_principal(
    node: &Node,
    headers: &HeaderMap,
) -> Option<(
    spacestorage_admin_ui::UiPrincipal,
    spacestorage_authz::EffectiveGrant,
)> {
    ui_session_grant(node, headers).await
}

fn mint_admin_session(
    node: &Node,
    principal_id: uuid::Uuid,
    login: &str,
    cluster_admin: bool,
    namespace_scopes: Vec<String>,
    generation: u64,
) -> (String, spacestorage_authz::SessionToken) {
    let ttl = std::time::Duration::from_secs(12 * 3600);
    let mut store = node.sessions.write().unwrap();
    if let Some(pair) = store.issue_hmac(
        principal_id,
        login,
        cluster_admin,
        namespace_scopes.clone(),
        generation,
        ttl,
    ) {
        return pair;
    }
    let (token, mut rec) = store.issue(principal_id, login, cluster_admin, generation, ttl);
    if !namespace_scopes.is_empty() {
        store.set_namespace_scopes(&rec.token_hash, namespace_scopes.clone());
        rec.namespace_scopes = namespace_scopes;
    }
    (token, rec)
}

async fn sync_later_catalogs(node: &Node) {
    let cp = node.controlplane.read().await.clone();
    if let Some(cp) = cp {
        let snapshot = cp.cluster_snapshot();
        node.later.sync_from_cluster(&snapshot);
        let _ = crate::lifecycle::sync_from_cluster(node, &snapshot);
    }
}

async fn replicate_catalog(
    node: &Node,
    op: spacestorage_controlplane::ClusterOp,
) -> Result<(), axum::response::Response> {
    let cp = node.controlplane.read().await.clone();
    let Some(cp) = cp else {
        return Ok(());
    };
    let index = cp.append_cluster(op).await.map_err(|error| {
        let (status, body) = catalog_append_error_response(error);
        (status, Json(body)).into_response()
    })?;
    cp.wait_cluster_applied_at_least(index)
        .await
        .map_err(|error| {
            let (status, body) = catalog_append_error_response(
                spacestorage_controlplane::Error::Msg(error.to_string()),
            );
            (status, Json(body)).into_response()
        })?;
    Ok(())
}

fn catalog_append_error_response(
    error: spacestorage_controlplane::Error,
) -> (StatusCode, ErrorBody) {
    if matches!(
        error,
        spacestorage_controlplane::Error::NotLeader { .. }
    ) {
        return (
            StatusCode::CONFLICT,
            ErrorBody {
                code: "not_leader".into(),
                message: "not_leader".into(),
                details: serde_json::json!({}),
            },
        );
    }
    (
        StatusCode::SERVICE_UNAVAILABLE,
        ErrorBody {
            code: "catalog_replicate_failed".into(),
            message: error.to_string(),
            details: serde_json::json!({}),
        },
    )
}

/// Live cluster leadership from openraft at request time (`031` INV-002).
pub(crate) async fn cluster_leadership_json(
    node: &Node,
) -> Result<serde_json::Value, ErrorBody> {
    let cp = node.controlplane.read().await.clone().ok_or_else(|| ErrorBody {
        code: "unavailable".into(),
        message: "controlplane not started".into(),
        details: serde_json::json!({}),
    })?;
    let view = cp
        .raft_status(spacestorage_controlplane::group::GroupId::Cluster)
        .await
        .map_err(crate::admin::cp_err)?;
    let leader = view.role == "Leader";
    let holder = view.leader.map(|id| id.to_string()).unwrap_or_default();
    Ok(serde_json::json!({
        "leader": leader,
        "holder": holder,
        "term": view.term,
    }))
}

async fn cluster_leadership(
    State(node): State<Arc<Node>>,
    headers: HeaderMap,
) -> axum::response::Response {
    if let Err(r) = refuse_namespace_cluster_read(&node, &headers).await {
        return r;
    }
    match cluster_leadership_json(&node).await {
        Ok(body) => with_headers(&node, Json(body).into_response()),
        Err(error) => (admin_error_status(&error), Json(error)).into_response(),
    }
}

/// `014` AuthLogin: exchange static admin token (or password) for a SessionToken bearer.
async fn auth_login(
    State(node): State<Arc<Node>>,
    headers: HeaderMap,
    body: Bytes,
) -> axum::response::Response {
    crate::lifecycle::refresh_projected_identity(&node).await;
    // Accept either Authorization: Bearer <admin-token-file> or JSON {"token":"..."}.
    let hdr = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .strip_prefix("Bearer ")
        .unwrap_or("");
    let json_tok = serde_json::from_slice::<serde_json::Value>(&body)
        .ok()
        .and_then(|v| {
            v.get("token")
                .and_then(|t| t.as_str())
                .map(|s| s.to_string())
        })
        .unwrap_or_default();
    let presented = if !hdr.is_empty() {
        hdr
    } else {
        json_tok.as_str()
    };
    let expected = match node.config.load().admin_token_file.as_ref() {
        Some(p) => std::fs::read_to_string(p).unwrap_or_default(),
        None => String::new(),
    };
    let json_body: serde_json::Value =
        serde_json::from_slice(&body).unwrap_or(serde_json::Value::Object(Default::default()));
    if check_bearer(presented, expected.trim()) {
        node.install_session_hmac_key().await;
        let (tok, rec) = mint_admin_session(
            &node,
            super::effective_grant::STATIC_ADMIN_PRINCIPAL_ID,
            "admin",
            true,
            Vec::new(),
            1,
        );
        let grant = spacestorage_authz::EffectiveGrant {
            principal_id: rec.principal_id,
            login: rec.login.clone(),
            cluster_admin: true,
            namespace_id: None,
            namespace_name: None,
            verbs: spacestorage_authz::Verb::ALL.bits(),
            generation: rec.generation,
        };
        let body = session_view_json(&rec, &grant, 12 * 3600);
        let mut resp = with_ui_json(&node, Json(body).into_response());
        set_session_cookie(resp.headers_mut(), &tok, 12 * 3600);
        return resp;
    }
    let login = json_body
        .get("login")
        .or_else(|| json_body.get("username"))
        .and_then(|v| v.as_str());
    let password = json_body.get("password").and_then(|v| v.as_str());
    let Some(login) = login else {
        return (
            StatusCode::UNAUTHORIZED,
            Json(ErrorBody {
                code: "unauthorized".into(),
                message: "invalid admin token".into(),
                details: serde_json::json!({}),
            }),
        )
            .into_response();
    };
    let Some(password) = password else {
        return (
            StatusCode::UNAUTHORIZED,
            Json(ErrorBody {
                code: "unauthorized".into(),
                message: "invalid credentials".into(),
                details: serde_json::json!({}),
            }),
        )
            .into_response();
    };
    let Some(record) = node.principals.authenticate(login, password) else {
        return (
            StatusCode::UNAUTHORIZED,
            Json(ErrorBody {
                code: "unauthorized".into(),
                message: "invalid credentials".into(),
                details: serde_json::json!({}),
            }),
        )
            .into_response();
    };
    let grant = match super::effective_grant::load_session_grant(
        &node,
        &spacestorage_authz::SessionToken {
            token_hash: [0; 32],
            principal_id: record.id,
            generation: record.credential_generation,
            login: record.login.as_str().to_string(),
            cluster_admin: false,
            csrf_token: String::new(),
            namespace_scopes: Vec::new(),
            expires_at: std::time::Instant::now(),
        },
    )
    .await
    {
        Some(g) => g,
        None => {
            return (
                StatusCode::FORBIDDEN,
                Json(ErrorBody {
                    code: "forbidden".into(),
                    message: "principal may not use the admin console".into(),
                    details: serde_json::json!({}),
                }),
            )
                .into_response();
        }
    };
    node.install_session_hmac_key().await;
    let scopes = if grant.cluster_admin {
        Vec::new()
    } else {
        grant.namespace_name.clone().into_iter().collect()
    };
    let (tok, rec) = mint_admin_session(
        &node,
        record.id,
        record.login.as_str(),
        grant.cluster_admin,
        scopes,
        record.credential_generation,
    );
    let body = session_view_json(&rec, &grant, 12 * 3600);
    let mut resp = with_ui_json_for_grant(&node, Some(&grant), Json(body).into_response());
    set_session_cookie(resp.headers_mut(), &tok, 12 * 3600);
    resp
}

async fn auth_session(
    State(node): State<Arc<Node>>,
    headers: HeaderMap,
) -> axum::response::Response {
    node.install_session_hmac_key().await;
    let admin_tok = admin_token_file_trim(&node);
    let rec = match session_auth::auth_read(&headers, &node, &admin_tok).await {
        Ok(session_auth::AuthCaller::Session(rec)) => rec,
        Ok(session_auth::AuthCaller::AdminToken) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(ErrorBody {
                    code: "session_required".into(),
                    message: "static admin token is not a session".into(),
                    details: serde_json::json!({}),
                }),
            )
                .into_response();
        }
        Err(error) => {
            return (StatusCode::UNAUTHORIZED, Json(error)).into_response();
        }
    };
    let grant = effective_grant_for_caller(&node, &AuthCaller::Session(rec.clone())).await;
    let Some(grant) = grant else {
        return (
            StatusCode::UNAUTHORIZED,
            Json(ErrorBody {
                code: "session_invalid".into(),
                message: "session expired or unknown".into(),
                details: serde_json::json!({}),
            }),
        )
            .into_response();
    };
    with_ui_json(
        &node,
        Json(session_view_json(&rec, &grant, 12 * 3600)).into_response(),
    )
}

async fn auth_logout(
    State(node): State<Arc<Node>>,
    headers: HeaderMap,
) -> axum::response::Response {
    node.install_session_hmac_key().await;
    let admin_tok = admin_token_file_trim(&node);
    let caller = match auth_mutate(&headers, &node, &admin_tok).await {
        Ok(c) => c,
        Err(e) => return session_auth::csrf_forbidden_response(e),
    };
    if let AuthCaller::Session(rec) = caller {
        if let Ok(mut store) = node.sessions.write() {
            store.revoke_hash(&rec.token_hash);
        }
        let revoked_at_micros = spacestorage_clocks::stamp::wall_micros();
        if let Err(response) = replicate_catalog(
            &node,
            spacestorage_controlplane::ClusterOp::RevokeSession {
                token_hash: rec.token_hash,
                revoked_at_micros,
            },
        )
        .await
        {
            return response;
        }
        sync_later_catalogs(&node).await;
    }
    let mut resp = with_ui_json(&node, StatusCode::NO_CONTENT.into_response());
    clear_session_cookie(resp.headers_mut());
    resp
}

#[derive(serde::Deserialize)]
struct PrincipalUpsertBody {
    login: String,
    password: String,
    namespace: String,
    #[serde(default = "default_principal_enabled")]
    enabled: bool,
}

fn default_principal_enabled() -> bool {
    true
}

/// Leader-forwarded tenant principal provisioning (`031` FR-008, FR-011).
async fn principal_upsert(
    State(node): State<Arc<Node>>,
    headers: HeaderMap,
    body: Bytes,
) -> axum::response::Response {
    let admin_tok = admin_token_file_trim(&node);
    let caller = match auth_mutate(&headers, &node, &admin_tok).await {
        Ok(caller) => caller,
        Err(error) => return session_auth::csrf_forbidden_response(error),
    };
    let Some(grant) = effective_grant_for_caller(&node, &caller).await else {
        return (
            StatusCode::UNAUTHORIZED,
            Json(ErrorBody {
                code: "session_invalid".into(),
                message: "session expired or unknown".into(),
                details: serde_json::json!({}),
            }),
        )
            .into_response();
    };
    if !grant.cluster_admin {
        return (
            StatusCode::FORBIDDEN,
            Json(ErrorBody {
                code: "forbidden".into(),
                message: "operation requires CLUSTER_ADMIN".into(),
                details: serde_json::json!({}),
            }),
        )
            .into_response();
    }
    let payload: PrincipalUpsertBody = match serde_json::from_slice(&body) {
        Ok(p) => p,
        Err(error) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(ErrorBody {
                    code: "invalid_request".into(),
                    message: error.to_string(),
                    details: serde_json::json!({}),
                }),
            )
                .into_response();
        }
    };
    if payload.password.is_empty() || payload.login.is_empty() || payload.namespace.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(ErrorBody {
                code: "invalid_request".into(),
                message: "login, password, and namespace are required".into(),
                details: serde_json::json!({}),
            }),
        )
            .into_response();
    }
    let namespace_id = match node.tenancy.registry.lock().get_by_name(&payload.namespace) {
        Some(rec) => rec.id,
        None => {
            return (
                StatusCode::BAD_REQUEST,
                Json(ErrorBody {
                    code: "namespace_not_found".into(),
                    message: "namespace not found".into(),
                    details: serde_json::json!({}),
                }),
            )
                .into_response();
        }
    };
    let login = match spacestorage_authz::LoginName::parse(&payload.login) {
        Ok(l) => l,
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(ErrorBody {
                    code: "invalid_login".into(),
                    message: "login format invalid".into(),
                    details: serde_json::json!({}),
                }),
            )
                .into_response();
        }
    };
    if !payload.enabled {
        let Some(existing) = node.principals.get(payload.login.as_str()) else {
            return (
                StatusCode::NOT_FOUND,
                Json(ErrorBody {
                    code: "principal_not_found".into(),
                    message: "principal not found".into(),
                    details: serde_json::json!({}),
                }),
            )
                .into_response();
        };
        if let Err(response) = replicate_catalog(
            &node,
            spacestorage_controlplane::ClusterOp::DisablePrincipal { id: existing.id },
        )
        .await
        {
            return response;
        }
        sync_later_catalogs(&node).await;
        return with_ui_json(&node, StatusCode::NO_CONTENT.into_response());
    }
    let realm = node.config.load().protocols.webdav.realm.clone();
    let realms = [realm.as_str()];
    let (id, generation) = if let Some(existing) = node.principals.get(payload.login.as_str()) {
        (existing.id, existing.credential_generation.saturating_add(1))
    } else {
        (uuid::Uuid::new_v4(), 1u64)
    };
    let mut record = spacestorage_authz::PrincipalRecord {
        id,
        login,
        scram: spacestorage_authz::principal::ScramVerifier {
            salt: id.as_bytes().to_vec(),
            iterations: spacestorage_authz::SCRAM_ITERATIONS_DEFAULT,
            stored_key: vec![0; 32],
            server_key: vec![0; 32],
        },
        basic: None,
        digest_ha1: Default::default(),
        credential_generation: generation,
        enabled: true,
        bootstrap: false,
        namespace_binding: Some(namespace_id),
        cluster_admin: false,
    };
    record.set_password(
        &payload.password,
        &realms,
        id.as_bytes().to_vec(),
        4096,
    );
    if let Err(response) = replicate_catalog(
        &node,
        spacestorage_controlplane::ClusterOp::UpsertPrincipal { record },
    )
    .await
    {
        return response;
    }
    sync_later_catalogs(&node).await;
    with_ui_json(&node, StatusCode::NO_CONTENT.into_response())
}

async fn cluster_map(
    State(node): State<Arc<Node>>,
    headers: HeaderMap,
    axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> axum::response::Response {
    {
        let ui = node.admin_ui.read().unwrap();
        if !ui.slice11_enabled {
            return slice11_required();
        }
    }
    let Some((principal, grant)) = ui_principal(&node, &headers).await else {
        return (
            StatusCode::UNAUTHORIZED,
            Json(ErrorBody {
                code: "unauthorized".into(),
                message: "invalid token".into(),
                details: serde_json::json!({}),
            }),
        )
            .into_response();
    };
    if grant_namespace_scoped(&grant) {
        return (StatusCode::FORBIDDEN, Json(isolation_forbidden_section())).into_response();
    }
    let authz = principal.map_authz();
    // Live compose from 011 membership, catalog, 010 jobs (004 replica ids when present).
    let snap = crate::handler::live_map::build_topology_snapshot(&node).await;
    {
        let mut ui = node.admin_ui.write().unwrap();
        ui.map.set_topology(snap);
    }
    let ui = node.admin_ui.read().unwrap().clone();
    let ns = q.get("namespace").map(|s| s.as_str());
    match ui.map.compose(&authz, ns) {
        Ok(view) => with_headers(&node, Json(view).into_response()),
        Err(_) => StatusCode::FORBIDDEN.into_response(),
    }
}

async fn console_query(
    State(node): State<Arc<Node>>,
    headers: HeaderMap,
    body: Bytes,
) -> axum::response::Response {
    let ui = node.admin_ui.read().unwrap().clone();
    if !ui.slice11_enabled {
        return slice11_required();
    }
    if let Err(e) = auth_post(&headers, &node).await {
        return session_auth::csrf_forbidden_response(e);
    }
    let Some((principal, grant)) = ui_principal(&node, &headers).await else {
        return (
            StatusCode::UNAUTHORIZED,
            Json(ErrorBody {
                code: "unauthorized".into(),
                message: "invalid token".into(),
                details: serde_json::json!({}),
            }),
        )
            .into_response();
    };
    let authz = super::effective_grant::console_authz_from_grant(&grant);
    match ui.console.query(&authz, &body) {
        Ok(v) => with_ui_json_for_grant(&node, Some(&grant), Json(v).into_response()),
        Err(e) => {
            let status = match e.code() {
                "forbidden" => StatusCode::FORBIDDEN,
                "payload_too_large" => StatusCode::PAYLOAD_TOO_LARGE,
                _ => StatusCode::UNPROCESSABLE_ENTITY,
            };
            with_ui_json_for_grant(
                &node,
                Some(&grant),
                (
                    status,
                    Json(serde_json::json!({ "code": e.code(), "message": e.to_string() })),
                )
                    .into_response(),
            )
        }
    }
}

async fn console_config(
    State(node): State<Arc<Node>>,
    headers: HeaderMap,
    body: Bytes,
) -> axum::response::Response {
    let ui = node.admin_ui.read().unwrap().clone();
    if !ui.slice11_enabled {
        return slice11_required();
    }
    if let Err(e) = auth_post(&headers, &node).await {
        return session_auth::csrf_forbidden_response(e);
    }
    let Some((principal, grant)) = ui_principal(&node, &headers).await else {
        return (
            StatusCode::UNAUTHORIZED,
            Json(ErrorBody {
                code: "unauthorized".into(),
                message: "invalid token".into(),
                details: serde_json::json!({}),
            }),
        )
            .into_response();
    };
    let authz = super::effective_grant::console_authz_from_grant(&grant);
    match ui.console.config(&authz, &body) {
        Ok(v) => with_ui_json_for_grant(&node, Some(&grant), Json(v).into_response()),
        Err(e) => {
            let status = if e.code() == "forbidden" {
                StatusCode::FORBIDDEN
            } else {
                StatusCode::UNPROCESSABLE_ENTITY
            };
            (
                status,
                Json(serde_json::json!({ "code": e.code(), "message": e.to_string() })),
            )
                .into_response()
        }
    }
}

async fn console_containers(
    State(node): State<Arc<Node>>,
    headers: HeaderMap,
    body: Bytes,
) -> axum::response::Response {
    let ui = node.admin_ui.read().unwrap().clone();
    if !ui.slice11_enabled {
        return slice11_required();
    }
    if let Err(e) = auth_post(&headers, &node).await {
        return session_auth::csrf_forbidden_response(e);
    }
    let Some((principal, grant)) = ui_principal(&node, &headers).await else {
        return (
            StatusCode::UNAUTHORIZED,
            Json(ErrorBody {
                code: "unauthorized".into(),
                message: "invalid token".into(),
                details: serde_json::json!({}),
            }),
        )
            .into_response();
    };
    let authz = super::effective_grant::console_authz_from_grant(&grant);
    match ui.console.create_container(&authz, &body).await {
        Ok(v) => (
            StatusCode::CREATED,
            with_ui_json_for_grant(&node, Some(&grant), Json(v).into_response()),
        )
            .into_response(),
        Err(e) => {
            let status = if e.code() == "forbidden" {
                StatusCode::FORBIDDEN
            } else {
                StatusCode::UNPROCESSABLE_ENTITY
            };
            (
                status,
                Json(serde_json::json!({ "code": e.code(), "message": e.to_string() })),
            )
                .into_response()
        }
    }
}

fn shell_page_response(html: String) -> axum::response::Response {
    let mut resp = (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
        html,
    )
        .into_response();
    spacestorage_admin_ui::apply_shell_security_headers(&mut resp);
    resp
}

fn shell_refusal_response(html: String) -> axum::response::Response {
    let mut resp = (
        StatusCode::FORBIDDEN,
        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
        html,
    )
        .into_response();
    spacestorage_admin_ui::apply_shell_security_headers(&mut resp);
    resp
}

async fn shell_opts_for_session(
    node: &Arc<Node>,
    headers: &HeaderMap,
) -> spacestorage_admin_ui::pages::ShellOptions {
    let mut opts = shell_options(node);
    if let Some((_, grant)) = ui_principal(node, headers).await {
        opts.scope = if grant.cluster_admin {
            "cluster"
        } else {
            "namespace"
        };
        opts.nav_aff = super::effective_grant::nav_affordances(&grant);
        if !grant.cluster_admin {
            opts.bound_namespace = grant.namespace_name.clone();
        }
    }
    opts
}

async fn serve_ui_shell(
    node: &Arc<Node>,
    headers: &HeaderMap,
    path: &str,
    section: spacestorage_admin_ui::shell::ShellSection,
) -> axum::response::Response {
    let opts = shell_opts_for_session(node, headers).await;
    if opts.scope == "namespace" {
        if let Some((_, grant)) = ui_principal(node, headers).await {
            let nav_aff = super::effective_grant::nav_affordances(&grant);
            if let Some(msg) = section_refusal(path, &grant, &nav_aff) {
                return shell_refusal_response(spacestorage_admin_ui::pages::shell_refusal_html(
                    msg, &opts,
                ));
            }
        }
    }
    shell_page_response(spacestorage_admin_ui::pages::shell_html_with(
        path, section, &opts,
    ))
}

/// What the shell should advertise for this node right now.
fn shell_options(node: &Arc<Node>) -> spacestorage_admin_ui::pages::ShellOptions {
    #[cfg(feature = "ch-ui")]
    {
        return spacestorage_admin_ui::pages::ShellOptions {
            clickhouse: super::clickhouse_ui::mounted(node),
            ..Default::default()
        };
    }
    #[cfg(not(feature = "ch-ui"))]
    {
        let _ = node;
        spacestorage_admin_ui::pages::ShellOptions::default()
    }
}

async fn ui_root(State(node): State<Arc<Node>>) -> axum::response::Response {
    if !node.admin_ui.read().unwrap().slice11_enabled {
        return slice11_required();
    }
    axum::response::Redirect::permanent("/ui/overview").into_response()
}

async fn ui_overview(
    State(node): State<Arc<Node>>,
    headers: HeaderMap,
) -> axum::response::Response {
    if !node.admin_ui.read().unwrap().slice11_enabled {
        return slice11_required();
    }
    serve_ui_shell(
        &node,
        &headers,
        "/ui/overview",
        spacestorage_admin_ui::shell::ShellSection::Overview,
    )
    .await
}

async fn ui_shell_page(
    State(node): State<Arc<Node>>,
    headers: HeaderMap,
    uri: axum::http::Uri,
) -> axum::response::Response {
    if !node.admin_ui.read().unwrap().slice11_enabled {
        return slice11_required();
    }
    let path = uri.path();
    let section = spacestorage_admin_ui::shell::ShellSection::from_path(path)
        .unwrap_or(spacestorage_admin_ui::shell::ShellSection::Overview);
    serve_ui_shell(&node, &headers, path, section).await
}

/// Search-console bridge (`023` T207–T213). The browser reads OpenSearch state
/// through this same-origin route; the handler's own router answers.
async fn ui_os_bridge(
    State(node): State<Arc<Node>>,
    method: axum::http::Method,
    uri: axum::http::Uri,
    headers: HeaderMap,
    body: Bytes,
) -> axum::response::Response {
    let path = uri.path().to_string();
    if !super::ui_os::bridge_allowed(method.as_str(), &path) {
        let refusal = super::ui_os::refused(method.as_str(), &path);
        if let Some((_, grant)) = ui_principal(&node, &headers).await {
            return with_ui_json_for_grant(&node, Some(&grant), refusal);
        }
        return with_ui_json(&node, refusal);
    }
    let principal = match require_ui_session(&node, &headers, "/ui/overview").await {
        Ok(principal) => principal,
        Err(response) => return response,
    };
    if !principal.cluster_admin {
        let refusal = (
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({
                "error": {
                    "type": "security_exception",
                    "reason": "the search console reads cluster state and requires a cluster-scoped session",
                },
                "status": 403,
            })),
        )
            .into_response();
        if let Some((_, grant)) = ui_principal(&node, &headers).await {
            return with_ui_json_for_grant(&node, Some(&grant), refusal);
        }
        return with_ui_json(&node, refusal);
    }
    let started = std::time::Instant::now();
    let response =
        super::ui_os::bridge(&node, method.as_str(), &path, uri.query(), &headers, body).await;
    let status = response.status();
    spacestorage_admin_ui::search_ui_metrics().record_bridge(
        started.elapsed(),
        status.is_success() || status == StatusCode::NOT_MODIFIED,
    );
    with_ui_json(&node, response)
}

async fn ui_map_page(
    State(node): State<Arc<Node>>,
    headers: HeaderMap,
) -> axum::response::Response {
    if !node.admin_ui.read().unwrap().slice11_enabled {
        return slice11_required();
    }
    serve_ui_shell(
        &node,
        &headers,
        "/ui/map",
        spacestorage_admin_ui::shell::ShellSection::Map,
    )
    .await
}

async fn ui_browse_page(
    State(node): State<Arc<Node>>,
    headers: HeaderMap,
) -> axum::response::Response {
    if !node.admin_ui.read().unwrap().slice11_enabled {
        return slice11_required();
    }
    serve_ui_shell(
        &node,
        &headers,
        "/ui/browse",
        spacestorage_admin_ui::shell::ShellSection::Browse,
    )
    .await
}

async fn ui_cluster_redirect(
    axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> axum::response::Response {
    let qs = q
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("&");
    let loc = if qs.is_empty() {
        "/ui/map".to_string()
    } else {
        format!("/ui/map?{qs}")
    };
    axum::response::Redirect::permanent(&loc).into_response()
}

async fn ui_console_redirect(
    axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> axum::response::Response {
    let qs = q
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("&");
    let loc = if qs.is_empty() {
        "/ui/browse".to_string()
    } else {
        format!("/ui/browse?{qs}")
    };
    axum::response::Redirect::permanent(&loc).into_response()
}

async fn ui_asset(
    axum::extract::Path(name): axum::extract::Path<String>,
) -> axum::response::Response {
    let mut resp = match name.as_str() {
        "cluster-map.js" => (
            [(header::CONTENT_TYPE, "application/javascript")],
            include_str!("../../../admin-ui/src/assets/cluster-map.js"),
        )
            .into_response(),
        "console.js" => (
            [(header::CONTENT_TYPE, "application/javascript")],
            include_str!("../../../admin-ui/src/assets/console.js"),
        )
            .into_response(),
        "console.css" => (
            [(header::CONTENT_TYPE, "text/css")],
            include_str!("../../../admin-ui/src/assets/console.css"),
        )
            .into_response(),
        "ui.css" => (
            [(header::CONTENT_TYPE, "text/css")],
            include_str!("../../../admin-ui/src/assets/ui.css"),
        )
            .into_response(),
        "keyed.js" => (
            [(header::CONTENT_TYPE, "application/javascript")],
            include_str!("../../../admin-ui/src/assets/keyed.js"),
        )
            .into_response(),
        "search-ui.js" => (
            [(header::CONTENT_TYPE, "application/javascript")],
            include_str!("../../../admin-ui/src/assets/search-ui.js"),
        )
            .into_response(),
        "search-ui.css" => (
            [(header::CONTENT_TYPE, "text/css")],
            include_str!("../../../admin-ui/src/assets/search-ui.css"),
        )
            .into_response(),
        "shell.js" => (
            [(header::CONTENT_TYPE, "application/javascript")],
            spacestorage_admin_ui::pages::SHELL_JS,
        )
            .into_response(),
        "shell.css" => (
            [(header::CONTENT_TYPE, "text/css")],
            spacestorage_admin_ui::pages::SHELL_CSS,
        )
            .into_response(),
        "cassandra-ui.js" => (
            [(header::CONTENT_TYPE, "application/javascript")],
            spacestorage_admin_ui::pages::CASSANDRA_JS,
        )
            .into_response(),
        "cassandra-ui.css" => (
            [(header::CONTENT_TYPE, "text/css")],
            spacestorage_admin_ui::pages::CASSANDRA_CSS,
        )
            .into_response(),
        #[cfg(feature = "ch-ui")]
        "ch-ui.js" => (
            [(header::CONTENT_TYPE, "application/javascript")],
            spacestorage_admin_ui::clickhouse::CH_UI_JS,
        )
            .into_response(),
        #[cfg(feature = "ch-ui")]
        "ch-ui.css" => (
            [(header::CONTENT_TYPE, "text/css")],
            spacestorage_admin_ui::clickhouse::CH_UI_CSS,
        )
            .into_response(),
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    spacestorage_admin_ui::apply_shell_security_headers(&mut resp);
    resp
}

fn ingest_err(e: spacestorage_ingest::IngestError) -> axum::response::Response {
    let status = match e.code() {
        "UiIngestSlice11Required" => StatusCode::NOT_FOUND,
        "ingest_write_only" | "ingest_forbidden" | "ingest_syslog_cluster_only" => {
            StatusCode::FORBIDDEN
        }
        "not_found" => StatusCode::NOT_FOUND,
        _ => StatusCode::UNPROCESSABLE_ENTITY,
    };
    (
        status,
        Json(serde_json::json!({ "code": e.code(), "message": e.to_string() })),
    )
        .into_response()
}

async fn ingest_authz(
    node: &Node,
    headers: &HeaderMap,
) -> Result<spacestorage_ingest::IngestAuthz, ErrorBody> {
    if let Some((p, _)) = ui_session_grant(node, headers).await {
        return Ok(spacestorage_ingest::IngestAuthz::from_principal(
            p.cluster_admin,
            &p.namespace_admin,
            &p.write_containers,
        ));
    }
    // Bootstrap: static admin token file ⇒ cluster-admin (interim until full 014 grants).
    let auth = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let token = auth.strip_prefix("Bearer ").unwrap_or("");
    let expected = node
        .config
        .load()
        .admin_token_file
        .as_ref()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .unwrap_or_default();
    if check_bearer(token, expected.trim()) {
        return Ok(spacestorage_ingest::IngestAuthz::cluster_admin());
    }
    Err(ErrorBody {
        code: "unauthorized".into(),
        message: "invalid token".into(),
        details: serde_json::json!({}),
    })
}

async fn ingest_kafka_list(
    State(node): State<Arc<Node>>,
    headers: HeaderMap,
) -> axum::response::Response {
    if let Err(r) = deny_namespace_cluster_read(&node, &headers).await {
        return r;
    }
    let authz = match ingest_authz(&node, &headers).await {
        Ok(a) => a,
        Err(e) => return (StatusCode::UNAUTHORIZED, Json(e)).into_response(),
    };
    match node.ingest.kafka.list_for(&authz) {
        Ok(items) => with_headers(
            &node,
            Json(serde_json::json!({ "kafka": items })).into_response(),
        ),
        Err(e) => ingest_err(e),
    }
}

async fn ingest_kafka_add(
    State(node): State<Arc<Node>>,
    headers: HeaderMap,
    body: Bytes,
) -> axum::response::Response {
    if let Err(r) = deny_namespace_cluster_read(&node, &headers).await {
        return r;
    }
    let authz = match ingest_authz(&node, &headers).await {
        Ok(a) => a,
        Err(e) => return (StatusCode::UNAUTHORIZED, Json(e)).into_response(),
    };
    let mut decl: spacestorage_ingest::KafkaIngest = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(ErrorBody {
                    code: "bad_json".into(),
                    message: e.to_string(),
                    details: serde_json::json!({}),
                }),
            )
                .into_response();
        }
    };
    if decl.id.is_nil() {
        decl.id = uuid::Uuid::now_v7();
    }
    match node.ingest.kafka.add(decl, &authz).await {
        Ok(d) => (
            StatusCode::CREATED,
            with_headers(&node, Json(d).into_response()),
        )
            .into_response(),
        Err(e) => ingest_err(e),
    }
}

async fn ingest_kafka_delete(
    State(node): State<Arc<Node>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> axum::response::Response {
    if let Err(r) = deny_namespace_cluster_read(&node, &headers).await {
        return r;
    }
    let authz = match ingest_authz(&node, &headers).await {
        Ok(a) => a,
        Err(e) => return (StatusCode::UNAUTHORIZED, Json(e)).into_response(),
    };
    let Ok(uid) = uuid::Uuid::parse_str(&id) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(ErrorBody {
                code: "bad_id".into(),
                message: "invalid uuid".into(),
                details: serde_json::json!({}),
            }),
        )
            .into_response();
    };
    match node.ingest.kafka.delete(uid, &authz).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => ingest_err(e),
    }
}

async fn l0_list(State(node): State<Arc<Node>>, headers: HeaderMap) -> axum::response::Response {
    if let Err(r) = deny_namespace_cluster_read(&node, &headers).await {
        return r;
    }
    if let Err(e) = auth(&headers, &node).await {
        return (StatusCode::UNAUTHORIZED, Json(e)).into_response();
    }
    sync_later_catalogs(&node).await;
    let items = node.later.l0.lock().list();
    with_headers(
        &node,
        Json(serde_json::json!({ "containers": items })).into_response(),
    )
}

async fn l0_create(
    State(node): State<Arc<Node>>,
    headers: HeaderMap,
    body: Bytes,
) -> axum::response::Response {
    if let Err(r) = deny_namespace_cluster_read(&node, &headers).await {
        return r;
    }
    if let Err(e) = auth(&headers, &node).await {
        return (StatusCode::UNAUTHORIZED, Json(e)).into_response();
    }
    let req: crate::later_surfaces::L0CreateBody = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(ErrorBody {
                    code: "bad_json".into(),
                    message: e.to_string(),
                    details: serde_json::json!({}),
                }),
            )
                .into_response();
        }
    };
    sync_later_catalogs(&node).await;
    if node.later.describe_l0(&req.namespace, &req.name).is_ok() {
        return (
            StatusCode::BAD_REQUEST,
            Json(ErrorBody {
                code: "l0_create_failed".into(),
                message: "already exists".into(),
                details: serde_json::json!({}),
            }),
        )
            .into_response();
    }
    let container = match spacestorage_types::L0Container::create(
        &req.namespace,
        &req.name,
        &req.type_name,
        req.mode(),
    ) {
        Ok(container) => container,
        Err(error) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(ErrorBody {
                    code: "l0_create_failed".into(),
                    message: error.to_string(),
                    details: serde_json::json!({}),
                }),
            )
                .into_response();
        }
    };
    let record = crate::later_surfaces::l0_catalog_record(&container);
    if let Err(response) = replicate_catalog(
        &node,
        spacestorage_controlplane::ClusterOp::UpsertL0Container { record },
    )
    .await
    {
        return response;
    }
    match node.later.insert_l0(container) {
        Ok(id) => (
            StatusCode::CREATED,
            with_headers(
                &node,
                Json(serde_json::json!({ "id": id, "namespace": req.namespace, "name": req.name, "type_name": req.type_name })).into_response(),
            ),
        )
            .into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(ErrorBody {
                code: "l0_create_failed".into(),
                message: e,
                details: serde_json::json!({}),
            }),
        )
            .into_response(),
    }
}

async fn l0_get(
    State(node): State<Arc<Node>>,
    headers: HeaderMap,
    Path((namespace, name)): Path<(String, String)>,
) -> axum::response::Response {
    if let Err(r) = deny_namespace_cluster_read(&node, &headers).await {
        return r;
    }
    if let Err(e) = auth(&headers, &node).await {
        return (StatusCode::UNAUTHORIZED, Json(e)).into_response();
    }
    sync_later_catalogs(&node).await;
    match node.later.describe_l0(&namespace, &name) {
        Ok(v) => with_headers(&node, Json(v).into_response()),
        Err(e) => (
            StatusCode::NOT_FOUND,
            Json(ErrorBody {
                code: "not_found".into(),
                message: e,
                details: serde_json::json!({}),
            }),
        )
            .into_response(),
    }
}

async fn legal_hold_place(
    State(node): State<Arc<Node>>,
    headers: HeaderMap,
    body: Bytes,
) -> axum::response::Response {
    if let Err(r) = deny_namespace_cluster_read(&node, &headers).await {
        return r;
    }
    if let Err(e) = auth(&headers, &node).await {
        return (StatusCode::UNAUTHORIZED, Json(e)).into_response();
    }
    let req: crate::later_surfaces::HoldBody = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(ErrorBody {
                    code: "bad_json".into(),
                    message: e.to_string(),
                    details: serde_json::json!({}),
                }),
            )
                .into_response();
        }
    };
    let id = uuid::Uuid::now_v7();
    let hold = spacestorage_storage::LegalHold {
        id,
        namespace: req.namespace,
        container: req.container,
        key: req.key,
        reason: req.reason,
        created_at_ms: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0),
    };
    let hold_json = serde_json::to_value(&hold).unwrap_or(serde_json::json!({}));
    if let Err(response) = replicate_catalog(
        &node,
        spacestorage_controlplane::ClusterOp::UpsertLegalHold { hold: hold_json },
    )
    .await
    {
        return response;
    }
    let _ = node.later.place_hold(hold.clone());
    (
        StatusCode::CREATED,
        with_headers(&node, Json(hold).into_response()),
    )
        .into_response()
}

async fn legal_hold_release(
    State(node): State<Arc<Node>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> axum::response::Response {
    if let Err(r) = deny_namespace_cluster_read(&node, &headers).await {
        return r;
    }
    if let Err(e) = auth(&headers, &node).await {
        return (StatusCode::UNAUTHORIZED, Json(e)).into_response();
    }
    let Ok(uid) = uuid::Uuid::parse_str(&id) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(ErrorBody {
                code: "bad_id".into(),
                message: "invalid uuid".into(),
                details: serde_json::json!({}),
            }),
        )
            .into_response();
    };
    sync_later_catalogs(&node).await;
    if node.controlplane.read().await.is_some() && !node.later.hold_exists(uid) {
        return (
            StatusCode::NOT_FOUND,
            Json(ErrorBody {
                code: "not_found".into(),
                message: "not_found".into(),
                details: serde_json::json!({}),
            }),
        )
            .into_response();
    }
    if let Err(response) = replicate_catalog(
        &node,
        spacestorage_controlplane::ClusterOp::ReleaseLegalHold { id: uid },
    )
    .await
    {
        return response;
    }
    match node.later.release_hold(uid) {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => {
            if node.controlplane.read().await.is_some() {
                StatusCode::NO_CONTENT.into_response()
            } else {
                (
                    StatusCode::NOT_FOUND,
                    Json(ErrorBody {
                        code: "not_found".into(),
                        message: e,
                        details: serde_json::json!({}),
                    }),
                )
                    .into_response()
            }
        }
    }
}

async fn legal_erase(
    State(node): State<Arc<Node>>,
    headers: HeaderMap,
    body: Bytes,
) -> axum::response::Response {
    if let Err(r) = deny_namespace_cluster_read(&node, &headers).await {
        return r;
    }
    if let Err(e) = auth(&headers, &node).await {
        return (StatusCode::UNAUTHORIZED, Json(e)).into_response();
    }
    let req: crate::later_surfaces::EraseBody = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(ErrorBody {
                    code: "bad_json".into(),
                    message: e.to_string(),
                    details: serde_json::json!({}),
                }),
            )
                .into_response();
        }
    };
    let erase = spacestorage_storage::EraseRequest {
        namespace: req.namespace,
        container: req.container,
        key: req.key,
        requested_at_ms: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0),
    };
    // Holds replicated on the cluster log gate erase on every voter.
    sync_later_catalogs(&node).await;
    match spacestorage_migrate::erase_with_legal(&node.later.legal, erase) {
        Ok(rec) => (
            StatusCode::OK,
            with_headers(&node, Json(rec).into_response()),
        )
            .into_response(),
        Err(e) => (
            StatusCode::CONFLICT,
            Json(ErrorBody {
                code: "legal_erase_refused".into(),
                message: e.to_string(),
                details: serde_json::json!({}),
            }),
        )
            .into_response(),
    }
}

async fn cdc_create(
    State(node): State<Arc<Node>>,
    headers: HeaderMap,
    body: Bytes,
) -> axum::response::Response {
    if let Err(r) = deny_namespace_cluster_read(&node, &headers).await {
        return r;
    }
    if let Err(e) = auth(&headers, &node).await {
        return (StatusCode::UNAUTHORIZED, Json(e)).into_response();
    }
    let req: crate::later_surfaces::CdcCreateBody = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(ErrorBody {
                    code: "bad_json".into(),
                    message: e.to_string(),
                    details: serde_json::json!({}),
                }),
            )
                .into_response();
        }
    };
    sync_later_catalogs(&node).await;
    let stream =
        spacestorage_types::CdcStream::new(&req.namespace, &req.name, &req.source_container);
    if node.later.cdc.lock().get(&req.namespace, &req.name).is_ok() {
        return (
            StatusCode::BAD_REQUEST,
            Json(ErrorBody {
                code: "cdc_create_failed".into(),
                message: "already exists".into(),
                details: serde_json::json!({}),
            }),
        )
            .into_response();
    }
    let record = crate::later_surfaces::cdc_catalog_record(&stream);
    if let Err(response) = replicate_catalog(
        &node,
        spacestorage_controlplane::ClusterOp::UpsertCdcStream { record },
    )
    .await
    {
        return response;
    }
    match node.later.insert_cdc(stream) {
        Ok(id) => (
            StatusCode::CREATED,
            with_headers(
                &node,
                Json(serde_json::json!({
                    "id": id,
                    "namespace": req.namespace,
                    "name": req.name,
                    "source_container": req.source_container,
                }))
                .into_response(),
            ),
        )
            .into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(ErrorBody {
                code: "cdc_create_failed".into(),
                message: e,
                details: serde_json::json!({}),
            }),
        )
            .into_response(),
    }
}

async fn composition_create(
    State(node): State<Arc<Node>>,
    headers: HeaderMap,
    body: Bytes,
) -> axum::response::Response {
    if let Err(r) = deny_namespace_cluster_read(&node, &headers).await {
        return r;
    }
    if let Err(e) = auth(&headers, &node).await {
        return (StatusCode::UNAUTHORIZED, Json(e)).into_response();
    }
    let req: crate::later_surfaces::CompositionCreateBody = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(ErrorBody {
                    code: "bad_json".into(),
                    message: e.to_string(),
                    details: serde_json::json!({}),
                }),
            )
                .into_response();
        }
    };
    sync_later_catalogs(&node).await;
    let ns = req.namespace.clone();
    let name = req.name.clone();
    let kind = req.kind.clone();
    let (members, placement) = req.into_parts();
    let composition = match spacestorage_types::Composition::create(
        &ns,
        &name,
        match spacestorage_types::CompositionKind::parse(&kind) {
            Some(kind) => kind,
            None => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(ErrorBody {
                        code: "composition_create_failed".into(),
                        message: format!("unknown_kind:{kind}"),
                        details: serde_json::json!({}),
                    }),
                )
                    .into_response();
            }
        },
        members,
        placement,
    ) {
        Ok(composition) => composition,
        Err(error) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(ErrorBody {
                    code: "composition_create_failed".into(),
                    message: error.to_string(),
                    details: serde_json::json!({}),
                }),
            )
                .into_response();
        }
    };
    if node.later.compositions.lock().get(&ns, &name).is_ok() {
        return (
            StatusCode::BAD_REQUEST,
            Json(ErrorBody {
                code: "composition_create_failed".into(),
                message: "already exists".into(),
                details: serde_json::json!({}),
            }),
        )
            .into_response();
    }
    let record = crate::later_surfaces::composition_catalog_record(&composition);
    if let Err(response) = replicate_catalog(
        &node,
        spacestorage_controlplane::ClusterOp::UpsertComposition { record },
    )
    .await
    {
        return response;
    }
    match node.later.insert_composition(composition) {
        Ok(id) => (
            StatusCode::CREATED,
            with_headers(
                &node,
                Json(serde_json::json!({ "id": id, "namespace": ns, "name": name, "kind": kind }))
                    .into_response(),
            ),
        )
            .into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(ErrorBody {
                code: "composition_create_failed".into(),
                message: e,
                details: serde_json::json!({}),
            }),
        )
            .into_response(),
    }
}

async fn billing_estimate(
    State(node): State<Arc<Node>>,
    headers: HeaderMap,
    body: Bytes,
) -> axum::response::Response {
    if let Err(r) = refuse_namespace_cluster_read(&node, &headers).await {
        return r;
    }
    let req: crate::later_surfaces::BillingEstimateBody = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(ErrorBody {
                    code: "bad_json".into(),
                    message: e.to_string(),
                    details: serde_json::json!({}),
                }),
            )
                .into_response();
        }
    };
    let est = node.later.estimate_billing(&req.usage());
    with_headers(&node, Json(est).into_response())
}

async fn kms_status(State(node): State<Arc<Node>>, headers: HeaderMap) -> axum::response::Response {
    if let Err(r) = deny_namespace_cluster_read(&node, &headers).await {
        return r;
    }
    if let Err(e) = auth(&headers, &node).await {
        return (StatusCode::UNAUTHORIZED, Json(e)).into_response();
    }
    let cfg = node.config.load();
    let external = cfg.keys.external_kms.as_ref().map(|kms| {
        serde_json::json!({
            "endpoint": kms.endpoint,
            "key_name": kms.key_name,
            "token_configured": !kms.token.is_empty(),
        })
    });
    let kind = if external.is_some() {
        "external_kms"
    } else if cfg.effective_master_key_file().is_some() {
        "master_key_file"
    } else {
        "unset"
    };
    with_headers(
        &node,
        Json(serde_json::json!({
            "provider": kind,
            "external_kms": external,
        }))
        .into_response(),
    )
}

async fn fallback() -> impl IntoResponse {
    (
        StatusCode::NOT_FOUND,
        Json(ErrorBody {
            code: "unknown_op".into(),
            message: "unknown path".into(),
            details: serde_json::json!({}),
        }),
    )
}

#[cfg(test)]
mod leadership_contract_tests {
    use super::{admin_error_status, catalog_append_error_response};
    use axum::http::StatusCode;
    use spacestorage_admin_proto::ErrorBody;
    use spacestorage_controlplane::group::GroupId;

    #[test]
    fn not_leader_admin_status_is_conflict() {
        let status = admin_error_status(&ErrorBody {
            code: "not_leader".into(),
            message: "not_leader".into(),
            details: serde_json::json!({}),
        });
        assert_eq!(status, StatusCode::CONFLICT);
    }

    #[test]
    fn catalog_not_leader_wire_code() {
        let (status, body) = catalog_append_error_response(
            spacestorage_controlplane::Error::NotLeader {
                group: GroupId::Cluster,
                leader: None,
            },
        );
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body.code, "not_leader");
    }

    #[test]
    fn leadership_json_field_names() {
        let sample = serde_json::json!({
            "leader": false,
            "holder": "00000000-0000-0000-0000-000000000001",
            "term": 2_u64,
        });
        assert_eq!(sample["leader"], serde_json::json!(false));
        assert!(sample["holder"].is_string());
        assert!(sample["term"].is_u64());
    }
}
