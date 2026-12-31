//! Browser session cookie + CSRF for admin-http (018 session-cookie.md).

use axum::Json;
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::IntoResponse;
use spacestorage_admin_proto::ErrorBody;
use spacestorage_authz::{
    EffectiveGrant, SessionToken, SessionTokenStore, affordances_for_grant, csrf_tokens_equal,
};

pub const SESSION_COOKIE: &str = "ss_session";
pub const CSRF_HEADER: &str = "x-spacestorage-csrf";

#[derive(Debug, Clone)]
pub enum AuthCaller {
    AdminToken,
    Session(SessionToken),
}

pub fn parse_ss_session_cookie(headers: &HeaderMap) -> Option<String> {
    let cookie = headers.get(axum::http::header::COOKIE)?.to_str().ok()?;
    for part in cookie.split(';') {
        let part = part.trim();
        if let Some(v) = part.strip_prefix(&format!("{SESSION_COOKIE}=")) {
            let val = v.trim();
            if !val.is_empty() {
                return Some(val.to_string());
            }
        }
    }
    None
}

pub fn resolve_session(store: &SessionTokenStore, headers: &HeaderMap) -> Option<SessionToken> {
    let cookie = parse_ss_session_cookie(headers)?;
    store.resolve_cookie(&cookie)
}

fn bearer_token(headers: &HeaderMap) -> &str {
    headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .strip_prefix("Bearer ")
        .unwrap_or("")
}

/// Project cluster-committed session revocations into the local session store.
///
/// A follower's supervisor loop also projects these on its periodic tick, but
/// authorization must not accept a session that is already revoked in the
/// committed cluster snapshot while waiting for that tick.
async fn refresh_session_revocations(node: &crate::Node) {
    let cp = node.controlplane.read().await.clone();
    let Some(cp) = cp else {
        return;
    };
    let snapshot = cp.cluster_snapshot();
    if snapshot.session_revocations.is_empty() {
        return;
    }
    if let Ok(mut store) = node.sessions.write() {
        for hash in snapshot.session_revocations.keys() {
            store.revoke_hash(hash);
        }
    }
}

pub async fn auth_read(
    headers: &HeaderMap,
    node: &crate::Node,
    admin_token: &str,
) -> Result<AuthCaller, ErrorBody> {
    crate::lifecycle::refresh_projected_identity(node).await;
    let sessions = &node.sessions;
    let token = bearer_token(headers);
    if !token.is_empty() {
        if crate::admin::auth::check_bearer(token, admin_token) {
            return Ok(AuthCaller::AdminToken);
        }
        refresh_session_revocations(node).await;
        // HMAC `ss1.` bearers validate from the master key alone, so a survivor
        // accepts a session minted on a killed leader without a shared store.
        if let Some(rec) = sessions.read().ok().and_then(|s| s.resolve(token)) {
            return session_still_authorized(node, rec);
        }
        return Err(ErrorBody {
            code: "unauthorized".into(),
            message: "invalid token".into(),
            details: serde_json::json!({}),
        });
    }
    refresh_session_revocations(node).await;
    if let Ok(store) = sessions.read() {
        if let Some(rec) = resolve_session(&store, headers) {
            return session_still_authorized(node, rec);
        }
    }
    Err(ErrorBody {
        code: "session_invalid".into(),
        message: "session expired or unknown".into(),
        details: serde_json::json!({}),
    })
}

pub fn origin_ok(headers: &HeaderMap) -> bool {
    let origin = match headers
        .get(axum::http::header::ORIGIN)
        .and_then(|v| v.to_str().ok())
    {
        Some(o) => o,
        None => return false,
    };
    let host = headers
        .get(axum::http::header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let Ok(origin_url) = url_parse(origin) else {
        return false;
    };
    let Ok(host_url) = url_parse(&format!("http://{host}")) else {
        return false;
    };
    if origin_url.0 != host_url.0 || origin_url.1 != host_url.1 {
        return false;
    }
    let scheme = origin_url.2.as_str();
    if scheme == "https" {
        return true;
    }
    scheme == "http" && matches!(origin_url.0.as_str(), "localhost" | "127.0.0.1")
}

fn url_parse(s: &str) -> Result<(String, Option<String>, String), ()> {
    let (scheme, rest) = if let Some(r) = s.strip_prefix("https://") {
        ("https", r)
    } else if let Some(r) = s.strip_prefix("http://") {
        ("http", r)
    } else {
        return Err(());
    };
    let (hostport, _) = rest.split_once('/').unwrap_or((rest, ""));
    let (host, port) = hostport
        .split_once(':')
        .map(|(h, p)| (h.to_string(), Some(p.to_string())))
        .unwrap_or((hostport.to_string(), None));
    Ok((host, port, scheme.to_string()))
}

pub async fn auth_mutate(
    headers: &HeaderMap,
    node: &crate::Node,
    admin_token: &str,
) -> Result<AuthCaller, ErrorBody> {
    crate::lifecycle::refresh_projected_identity(node).await;
    let sessions = &node.sessions;
    let token = bearer_token(headers);
    if !token.is_empty() {
        if crate::admin::auth::check_bearer(token, admin_token) {
            return Ok(AuthCaller::AdminToken);
        }
        // Mutating admin calls accept only the file admin token via Bearer;
        // browser sessions must use the cookie + CSRF headers.
        return Err(ErrorBody {
            code: "session_invalid".into(),
            message: "session expired or unknown".into(),
            details: serde_json::json!({}),
        });
    }
    refresh_session_revocations(node).await;
    let Ok(store) = sessions.read() else {
        return csrf_err();
    };
    let Some(rec) = resolve_session(&store, headers) else {
        return Err(ErrorBody {
            code: "session_invalid".into(),
            message: "session expired or unknown".into(),
            details: serde_json::json!({}),
        });
    };
    if !origin_ok(headers) {
        return csrf_err();
    }
    let presented = headers
        .get(CSRF_HEADER)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if !csrf_tokens_equal(&rec.csrf_token, presented) {
        return csrf_err();
    }
    session_still_authorized(node, rec)
}

/// `014` FR-016 / `031` edge: the next admin request re-checks enablement and
/// credential generation. A session minted before disable must not keep working
/// on routes that only call `auth()`.
fn session_still_authorized(
    node: &crate::Node,
    rec: SessionToken,
) -> Result<AuthCaller, ErrorBody> {
    if crate::handler::effective_grant::is_static_admin_session(&rec) {
        return Ok(AuthCaller::Session(rec));
    }
    let live = node.principals.get_by_id(rec.principal_id).is_some_and(|record| {
        record.enabled
            && record.login.as_str() == rec.login
            && record.credential_generation == rec.generation
    });
    if !live {
        return Err(ErrorBody {
            code: "unauthorized".into(),
            message: "principal disabled or credential changed".into(),
            details: serde_json::json!({}),
        });
    }
    Ok(AuthCaller::Session(rec))
}

fn csrf_err() -> Result<AuthCaller, ErrorBody> {
    Err(ErrorBody {
        code: "csrf_rejected".into(),
        message: "origin or csrf check failed".into(),
        details: serde_json::json!({}),
    })
}

pub fn session_view_json(
    rec: &SessionToken,
    grant: &EffectiveGrant,
    ttl_secs: u64,
) -> serde_json::Value {
    let aff = affordances_for_grant(grant);
    let scope = if grant.cluster_admin {
        "cluster"
    } else if grant.namespace_id.is_some() {
        "namespace"
    } else {
        "namespace"
    };
    let namespaces = if grant.cluster_admin {
        Vec::<String>::new()
    } else {
        grant.namespace_name.clone().into_iter().collect::<Vec<_>>()
    };
    serde_json::json!({
        "expires_in": ttl_secs,
        "expires_at": serde_json::Value::Null,
        "principal": rec.login,
        "principal_id": rec.principal_id,
        "scope": scope,
        "namespaces": namespaces,
        "csrf_token": rec.csrf_token,
        "affordances": aff,
    })
}

pub fn set_session_cookie(headers: &mut axum::http::HeaderMap, token_hex: &str, max_age: i64) {
    let cookie = format!(
        "{SESSION_COOKIE}={token_hex}; HttpOnly; Secure; SameSite=Strict; Path=/; Max-Age={max_age}"
    );
    if let Ok(v) = HeaderValue::from_str(&cookie) {
        headers.insert(axum::http::header::SET_COOKIE, v);
    }
}

pub fn clear_session_cookie(headers: &mut axum::http::HeaderMap) {
    let cookie = format!("{SESSION_COOKIE}=; HttpOnly; Secure; SameSite=Strict; Path=/; Max-Age=0");
    if let Ok(v) = HeaderValue::from_str(&cookie) {
        headers.insert(axum::http::header::SET_COOKIE, v);
    }
}

pub fn caller_cluster_admin(caller: &AuthCaller) -> bool {
    match caller {
        AuthCaller::AdminToken => true,
        AuthCaller::Session(s) => s.cluster_admin,
    }
}

/// Namespace-scoped grant (bound namespace id present).
pub fn caller_namespace_scoped_grant(grant: &EffectiveGrant) -> bool {
    grant.namespace_scoped()
}

/// Legacy: use [`caller_namespace_scoped_grant`] with a live grant.
pub fn caller_namespace_scoped(caller: &AuthCaller) -> bool {
    match caller {
        AuthCaller::AdminToken => false,
        AuthCaller::Session(s) => !s.cluster_admin,
    }
}

pub fn caller_audit_read_grant(grant: &EffectiveGrant) -> bool {
    grant.cluster_admin || grant.has_verb(spacestorage_authz::Verb::AUDIT_READ)
}

pub fn caller_audit_read(caller: &AuthCaller) -> bool {
    match caller {
        AuthCaller::AdminToken => true,
        AuthCaller::Session(s) => s.cluster_admin,
    }
}

pub fn caller_metrics_read_grant(grant: &EffectiveGrant) -> bool {
    grant.cluster_admin || grant.has_verb(spacestorage_authz::Verb::METRICS_READ)
}

pub fn csrf_forbidden_response(err: ErrorBody) -> axum::response::Response {
    let status = if err.code == "csrf_rejected" {
        StatusCode::FORBIDDEN
    } else if err.code == "session_invalid" {
        StatusCode::UNAUTHORIZED
    } else {
        StatusCode::UNAUTHORIZED
    };
    (status, Json(err)).into_response()
}
