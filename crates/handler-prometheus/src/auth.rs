//! Credential checks for Prometheus remote, query, and admin TSDB paths
//! (`031` FR-016).
//!
//! Armed Prometheus listeners authenticate against the projected durable
//! access-key store (`031` T110). The presented credential is secret-bearing
//! (`<access_key_id>:<secret>`) and the secret is compared in constant time:
//! the public access-key id or a session token alone never authenticates. The
//! key's one-namespace binding must match the handler's credential-bound
//! namespace for tenant paths, and admin TSDB paths additionally require a
//! credential carrying `Verb::CLUSTER_ADMIN`.

use std::sync::Arc;

use spacestorage_authz::{AccessKeyRecord, AccessKeyStore, PrincipalStore, Verb};
use subtle::ConstantTimeEq;

use crate::errors::PrometheusError;
use crate::handler::HttpRequest;

const ACCESS_KEY_HEADER: &str = "x-spacestorage-access-key";

fn authentication_required() -> PrometheusError {
    PrometheusError::internal("authentication_required").with_status(401)
}

fn namespace_mismatch() -> PrometheusError {
    PrometheusError::internal("namespace_mismatch").with_status(403)
}

fn extract_bearer_token(request: &HttpRequest) -> Option<String> {
    let auth = request.header("authorization")?;
    let token = auth.strip_prefix("Bearer ").or_else(|| {
        auth.get(..7)
            .filter(|p| p.eq_ignore_ascii_case("bearer "))
            .map(|_| &auth[7..])
    })?;
    let token = token.trim();
    if token.is_empty() {
        return None;
    }
    Some(token.to_string())
}

fn extract_access_key(request: &HttpRequest) -> Option<String> {
    request
        .header(ACCESS_KEY_HEADER)
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_string)
}

fn extract_credential(request: &HttpRequest) -> Option<String> {
    extract_bearer_token(request).or_else(|| extract_access_key(request))
}

/// Resolve and verify one secret-bearing credential (`<id>:<secret>`).
fn authenticate(
    access_keys: Option<&Arc<AccessKeyStore>>,
    principals: Option<&PrincipalStore>,
    request: &HttpRequest,
) -> Result<AccessKeyRecord, PrometheusError> {
    let access_keys = access_keys.ok_or_else(authentication_required)?;
    let token = extract_credential(request).ok_or_else(authentication_required)?;
    let (access_key_id, presented_secret) = token
        .split_once(':')
        .ok_or_else(authentication_required)?;
    if access_key_id.is_empty() || presented_secret.is_empty() {
        return Err(authentication_required());
    }
    let record = access_keys
        .lookup(access_key_id)
        .ok_or_else(authentication_required)?;
    let expected = record.secret.as_bytes();
    let presented = presented_secret.as_bytes();
    if expected.len() != presented.len() || expected.ct_eq(presented).unwrap_u8() != 1 {
        return Err(authentication_required());
    }
    if let Some(store) = principals {
        match store.get(&record.login) {
            Some(owner) if owner.enabled => {}
            _ => return Err(authentication_required()),
        }
    }
    Ok(record)
}

/// Paths that require a namespace-bound tenant credential when tenant auth is armed.
pub fn path_requires_tenant_auth(path: &str) -> bool {
    matches!(
        path,
        crate::remote::WRITE_PATH
            | crate::remote::READ_PATH
            | crate::query_api::QUERY_PATH
            | crate::query_api::QUERY_RANGE_PATH
            | crate::query_api::SERIES_PATH
            | crate::query_api::LABELS_PATH
            | crate::query_api::METADATA_PATH
    ) || path.starts_with("/api/v1/label/")
}

/// Verify tenant credentials for armed handlers; no-op when `tenant_auth` is false.
pub fn authorize_tenant_request(
    tenant_auth: bool,
    access_keys: Option<&Arc<AccessKeyStore>>,
    principals: Option<&PrincipalStore>,
    bound_namespace: &str,
    request: &HttpRequest,
    path: &str,
) -> Result<(), PrometheusError> {
    if !tenant_auth || !path_requires_tenant_auth(path) {
        return Ok(());
    }
    let record = authenticate(access_keys, principals, request)?;
    let Some(namespace) = record.namespace.as_deref() else {
        return Err(namespace_mismatch());
    };
    if namespace != bound_namespace {
        return Err(namespace_mismatch());
    }
    Ok(())
}

/// Verify admin TSDB credentials for armed handlers; no-op when `tenant_auth`
/// is false. Armed admin paths require a valid credential carrying
/// `Verb::CLUSTER_ADMIN`; an authenticated credential without that grant is
/// refused naming the missing right, never allowed by the handler's default.
pub fn authorize_admin_request(
    tenant_auth: bool,
    access_keys: Option<&Arc<AccessKeyStore>>,
    principals: Option<&PrincipalStore>,
    bound_namespace: &str,
    request: &HttpRequest,
    path: &str,
) -> Result<(), PrometheusError> {
    if !tenant_auth || !crate::admin::is_admin_path(path) {
        return Ok(());
    }
    let record = authenticate(access_keys, principals, request)?;
    if let Some(namespace) = record.namespace.as_deref() {
        if namespace != bound_namespace {
            return Err(namespace_mismatch());
        }
    }
    if !record.grants.contains(Verb::CLUSTER_ADMIN) {
        let operation = crate::admin::operation_for_path(path).unwrap_or("admin_tsdb");
        return Err(crate::admin::missing_right(operation));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use spacestorage_authz::{AccessKeyRecord, Verb};

    fn request(headers: &[(&str, &str)]) -> HttpRequest {
        HttpRequest {
            method: "POST".into(),
            path: "/api/v1/write".into(),
            query: None,
            headers: headers
                .iter()
                .map(|(name, value)| ((*name).to_string(), (*value).to_string()))
                .collect(),
            body: vec![],
        }
    }

    fn store() -> Arc<AccessKeyStore> {
        let store = Arc::new(AccessKeyStore::new());
        store.insert(AccessKeyRecord {
            access_key_id: "AKIADEMO".into(),
            secret: "demo-secret".into(),
            namespace: Some("demo".into()),
            session_token: Some("demo-session".into()),
            grants: Verb::IMPLICIT_TENANT,
            login: "tenant".into(),
        });
        store.insert(AccessKeyRecord {
            access_key_id: "AKIAOTHER".into(),
            secret: "other-secret".into(),
            namespace: Some("other".into()),
            session_token: None,
            grants: Verb::IMPLICIT_TENANT,
            login: "other".into(),
        });
        store.insert(AccessKeyRecord {
            access_key_id: "AKIAUNBOUND".into(),
            secret: "unbound-secret".into(),
            namespace: None,
            session_token: None,
            grants: Verb::IMPLICIT_TENANT,
            login: "unbound".into(),
        });
        store.insert(AccessKeyRecord {
            access_key_id: "AKIAADMIN".into(),
            secret: "admin-secret".into(),
            namespace: None,
            session_token: None,
            grants: Verb::CLUSTER_ADMIN,
            login: "admin".into(),
        });
        store
    }

    fn bearer(token: &str) -> Vec<(&'static str, String)> {
        vec![("authorization", format!("Bearer {token}"))]
    }

    #[test]
    fn tenant_paths_are_only_remote_and_query_surfaces() {
        assert!(path_requires_tenant_auth("/api/v1/write"));
        assert!(path_requires_tenant_auth("/api/v1/query"));
        assert!(path_requires_tenant_auth("/api/v1/metadata"));
        assert!(!path_requires_tenant_auth(
            crate::admin::DELETE_SERIES_PATH
        ));
    }

    #[test]
    fn missing_credentials_maps_to_authentication_required() {
        let err = authorize_tenant_request(
            true,
            None,
            None,
            "demo",
            &request(&[]),
            "/api/v1/write",
        )
        .expect_err("must refuse");
        assert_eq!(err.status(), 401);
        assert!(err.message().contains("authentication_required"));
    }

    #[test]
    fn bare_access_key_id_and_session_token_do_not_authenticate() {
        let keys = store();
        for token in ["AKIADEMO", "demo-session", "AKIADEMO:", ":demo-secret"] {
            let err = authorize_tenant_request(
                true,
                Some(&keys),
                None,
                "demo",
                &request(&[("authorization", boxed(&bearer(token)[0].1))]),
                "/api/v1/write",
            )
            .expect_err("must refuse credential without verified secret");
            assert_eq!(err.status(), 401, "token {token}");
            assert!(err.message().contains("authentication_required"));
        }
    }

    fn boxed(value: &String) -> &str {
        value.as_str()
    }

    #[test]
    fn projected_secret_credential_accepts_bound_namespace_and_refuses_cross_namespace() {
        let keys = store();
        for headers in [
            vec![("authorization", "Bearer AKIADEMO:demo-secret".to_string())],
            vec![("x-spacestorage-access-key", "AKIADEMO:demo-secret".to_string())],
        ] {
            let req = HttpRequest {
                method: "POST".into(),
                path: "/api/v1/write".into(),
                query: None,
                headers: headers
                    .into_iter()
                    .map(|(n, v)| (n.to_string(), v))
                    .collect(),
                body: vec![],
            };
            authorize_tenant_request(true, Some(&keys), None, "demo", &req, "/api/v1/write")
                .expect("bound key must authenticate");
        }

        let wrong = bearer("AKIADEMO:wrong-secret");
        let err = authorize_tenant_request(
            true,
            Some(&keys),
            None,
            "demo",
            &request(&borrow(&wrong)),
            "/api/v1/write",
        )
        .expect_err("wrong secret must be refused");
        assert_eq!(err.status(), 401);

        let cross = bearer("AKIAOTHER:other-secret");
        let err = authorize_tenant_request(
            true,
            Some(&keys),
            None,
            "demo",
            &request(&borrow(&cross)),
            "/api/v1/write",
        )
        .expect_err("cross-namespace key must be refused");
        assert_eq!(err.status(), 403);
        assert!(err.message().contains("namespace_mismatch"));

        let unbound = bearer("AKIAUNBOUND:unbound-secret");
        let err = authorize_tenant_request(
            true,
            Some(&keys),
            None,
            "demo",
            &request(&borrow(&unbound)),
            "/api/v1/write",
        )
        .expect_err("unbound key must be refused");
        assert_eq!(err.status(), 403);
        assert!(err.message().contains("namespace_mismatch"));
    }

    fn borrow<'a>(headers: &'a [(&'static str, String)]) -> Vec<(&'a str, &'a str)> {
        headers
            .iter()
            .map(|(name, value)| (*name, value.as_str()))
            .collect()
    }

    #[test]
    fn unknown_and_revoked_keys_map_to_authentication_required() {
        let keys = store();
        let unknown = bearer("AKIAUNKNOWN:whatever");
        let err = authorize_tenant_request(
            true,
            Some(&keys),
            None,
            "demo",
            &request(&borrow(&unknown)),
            "/api/v1/write",
        )
        .expect_err("unknown key must be refused");
        assert_eq!(err.status(), 401);
        assert!(err.message().contains("authentication_required"));

        keys.revoke("AKIADEMO");
        let revoked = bearer("AKIADEMO:demo-secret");
        let err = authorize_tenant_request(
            true,
            Some(&keys),
            None,
            "demo",
            &request(&borrow(&revoked)),
            "/api/v1/write",
        )
        .expect_err("revoked key must be refused");
        assert_eq!(err.status(), 401);
        assert!(err.message().contains("authentication_required"));
    }

    #[test]
    fn admin_paths_require_cluster_admin_credential_when_armed() {
        let keys = store();
        let path = crate::admin::DELETE_SERIES_PATH;
        let err = authorize_admin_request(true, Some(&keys), None, "demo", &request(&[]), path)
            .expect_err("unauthenticated admin path must be refused");
        assert_eq!(err.status(), 401);

        let tenant = bearer("AKIADEMO:demo-secret");
        let err = authorize_admin_request(
            true,
            Some(&keys),
            None,
            "demo",
            &request(&borrow(&tenant)),
            path,
        )
        .expect_err("tenant grant must not reach admin TSDB");
        assert_eq!(err.status(), 403);
        assert!(err.message().contains("admin_right_missing"));
        assert!(err.message().contains("container_admin"));

        let admin = bearer("AKIAADMIN:admin-secret");
        authorize_admin_request(
            true,
            Some(&keys),
            None,
            "demo",
            &request(&borrow(&admin)),
            path,
        )
        .expect("cluster-admin credential must reach admin TSDB");
    }
}
