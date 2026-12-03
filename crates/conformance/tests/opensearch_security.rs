//! `023` T194: authentication, authorization, the security pages and the audit
//! trail (`Increment 10`).
//!
//! The endpoint is booted with a real [`SecurityModel`]: Basic credentials are
//! verified by the shared `014` `PrincipalStore`, bearer tokens and API keys by
//! the shared `AccessKeyStore`, and every route is authorized centrally by the
//! handler. There is no hardcoded credential on this surface — `demo:demo` is
//! refused — and no case asserts a fabricated identity.

#![cfg(feature = "opensearch")]

mod support;

use std::sync::Arc;

use serde_json::{json, Value};
use spacestorage_authz::Verb;
use spacestorage_search::security::{AuditDomain, SecurityModel};

use support::os_live::{basic_token, OsLab, Reply, AUTH};

const ADMIN: &str = "admin-secret";
const READER: &str = "reader-secret";

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// The one model the lab shares: an `all_access` administrator and a
/// `read_all` + `cluster_monitor` reader, both provisioned in the shared store.
fn model() -> Arc<SecurityModel> {
    let model = SecurityModel::new();
    model.provision_basic("admin", ADMIN);
    model.roles().map_role("admin", "all_access");
    model.provision_basic("reader", READER);
    model.roles().map_role("reader", "read_all");
    model.roles().map_role("reader", "cluster_monitor");
    Arc::new(model)
}

async fn admin(lab: &OsLab, method: &str, path: &str) -> Reply {
    lab.request_auth(method, path, "Basic", &basic_token("admin", ADMIN))
        .await
}

async fn admin_json(lab: &OsLab, method: &str, path: &str, body: &Value) -> Reply {
    lab.json_auth(method, path, "Basic", &basic_token("admin", ADMIN), body)
        .await
}

async fn reader(lab: &OsLab, method: &str, path: &str) -> Reply {
    lab.request_auth(method, path, "Basic", &basic_token("reader", READER))
        .await
}

fn assert_denied(reply: &Reply, privilege: &str, resource: &str) {
    assert_eq!(reply.status, 403, "{}", reply.text());
    assert_eq!(reply.error_type(), "security_exception", "{}", reply.text());
    let reason = reply.error_reason();
    assert!(
        reason.contains(privilege),
        "denial must name [{privilege}]: {reason}"
    );
    assert!(
        reason.contains(&format!("resource [{resource}]")),
        "denial must name resource [{resource}]: {reason}"
    );
}

// ---------------------------------------------------------------------------
// T187/T188 — a denial on every route class
// ---------------------------------------------------------------------------

#[tokio::test]
async fn os_security_denial_on_every_route_class() {
    let lab = OsLab::boot_with_security(model()).await;
    assert_eq!(admin(&lab, "PUT", "/audited").await.status, 200);
    assert_eq!(admin(&lab, "PUT", "/deletable").await.status, 200);

    // `cluster:monitor/*` is granted: the reader really can read health.
    let health = reader(&lab, "GET", "/_cluster/health").await;
    assert_eq!(health.status, 200, "{}", health.text());
    assert_eq!(health.json()["status"], "green");

    // `indices:data/read/*` is granted on the pattern `*`.
    let mapping = reader(&lab, "GET", "/audited/_mapping").await;
    assert_eq!(mapping.status, 200, "{}", mapping.text());
    let search = reader(&lab, "GET", "/audited/_search").await;
    assert_eq!(search.status, 200, "{}", search.text());

    // Every remaining privilege class is a real 403 naming what is missing.
    let cluster_admin = reader(&lab, "PUT", "/_cluster/settings").await;
    assert_denied(&cluster_admin, "cluster:admin/*", "*");

    let create = reader(&lab, "PUT", "/reader-made").await;
    assert_denied(&create, "indices:admin/create", "reader-made");

    let write = reader(&lab, "PUT", "/audited/_doc/1").await;
    assert_denied(&write, "indices:data/write/*", "audited");

    let delete = reader(&lab, "DELETE", "/deletable").await;
    assert_denied(&delete, "indices:admin/delete", "deletable");

    let indices_admin = reader(&lab, "PUT", "/audited/_mapping").await;
    assert_denied(&indices_admin, "indices:admin/*", "audited");

    let security_read = reader(&lab, "GET", "/_plugins/_security/api/roles").await;
    assert_denied(&security_read, "cluster:admin/security/read", "*");

    let audit_read = reader(&lab, "GET", "/_plugins/_security/api/audit").await;
    assert_denied(&audit_read, "cluster:admin/audit/read", "*");

    // `all_access` really grants those same classes.
    let allowed = admin_json(
        &lab,
        "PUT",
        "/audited/_mapping",
        &json!({ "properties": { "n": { "type": "long" } } }),
    )
    .await;
    assert_eq!(allowed.status, 200, "{}", allowed.text());

    // Each refusal is in the authorization domain, naming its privilege.
    let audit = admin(&lab, "GET", "/_plugins/_security/api/audit?domain=authorization").await;
    assert_eq!(audit.status, 200, "{}", audit.text());
    let denied: Vec<String> = audit.json()["events"]
        .as_array()
        .expect("events")
        .iter()
        .filter(|event| event["outcome"] == "denied")
        .map(|event| event["action"].as_str().unwrap_or_default().to_string())
        .collect();
    for privilege in [
        "cluster:admin/*",
        "indices:admin/create",
        "indices:data/write/*",
        "indices:admin/delete",
        "indices:admin/*",
        "cluster:admin/security/read",
        "cluster:admin/audit/read",
    ] {
        assert!(
            denied.iter().any(|action| action == privilege),
            "no authorization event for [{privilege}]: {denied:?}"
        );
    }
    for event in audit.json()["events"].as_array().expect("events") {
        assert_eq!(event["domain"], "authorization");
        assert_eq!(event["principal"], "reader");
    }
}

// ---------------------------------------------------------------------------
// T187 — Basic, bearer and API-key credentials resolve through the `014` stores
// ---------------------------------------------------------------------------

#[tokio::test]
async fn os_security_basic_and_bearer_resolve_through_authz() {
    let security = model();
    let bearer = security.issue_bearer("admin", "admin-session-token");
    security.keys().issue(
        "admin-key",
        "admin-key-secret",
        None,
        None,
        Verb::READ,
        "admin",
    );
    let lab = OsLab::boot_with_security(Arc::clone(&security)).await;

    // Basic → the shared principal store.
    let basic = admin(&lab, "GET", "/_security/_authenticate").await;
    assert_eq!(basic.status, 200, "{}", basic.text());
    assert_eq!(basic.json()["user_name"], "admin");
    assert_eq!(basic.json()["credential"], "basic");
    assert_eq!(basic.json()["roles"], json!(["all_access"]));
    assert!(basic.json()["cluster_permissions"]
        .as_array()
        .unwrap()
        .iter()
        .any(|entry| entry == "cluster:admin/*"));

    // Bearer → the shared access-key registry.
    let bearer_reply = lab
        .request_auth(
            "GET",
            "/_plugins/_security/authinfo",
            "Bearer",
            "admin-session-token",
        )
        .await;
    assert_eq!(bearer_reply.status, 200, "{}", bearer_reply.text());
    assert_eq!(bearer_reply.json()["user_name"], "admin");
    assert_eq!(bearer_reply.json()["credential"], "bearer");
    let roles = bearer_reply.json()["roles"].clone();
    assert!(roles.as_array().unwrap().iter().any(|role| role == "all_access"));

    // API key → the same registry, with the id returned by the store.
    let key = lab
        .request_auth(
            "GET",
            "/_plugins/_security/api/account",
            "ApiKey",
            &basic_token("admin-key", "admin-key-secret"),
        )
        .await;
    assert_eq!(key.status, 200, "{}", key.text());
    assert_eq!(key.json()["user_name"], "admin");
    assert_eq!(key.json()["credential"], "api_key");

    // The registry is the authority: a wrong secret and an unknown token fail.
    let wrong = lab
        .request_auth(
            "GET",
            "/_security/_authenticate",
            "Basic",
            &basic_token("reader", "wrong"),
        )
        .await;
    assert_eq!(wrong.status, 401, "{}", wrong.text());
    assert_eq!(wrong.error_type(), "security_exception");
    let unknown = lab
        .request_auth("GET", "/_security/_authenticate", "Bearer", "no-such-token")
        .await;
    assert_eq!(unknown.status, 401, "{}", unknown.text());
    let malformed = lab
        .request_auth("GET", "/_security/_authenticate", "Basic", "not-base64!!")
        .await;
    assert_eq!(malformed.status, 401, "{}", malformed.text());

    // Revoking the key in the shared store takes effect on the next request.
    assert!(security.keys().revoke(&bearer.access_key_id));
    let revoked = lab
        .request_auth(
            "GET",
            "/_security/_authenticate",
            "Bearer",
            "admin-session-token",
        )
        .await;
    assert_eq!(revoked.status, 401, "{}", revoked.text());

    // `internalusers` is the same principal store, not a second one.
    let users = admin(&lab, "GET", "/_plugins/_security/api/internalusers").await;
    assert_eq!(users.status, 200, "{}", users.text());
    let users = users.json();
    assert_eq!(users["admin"]["enabled"], true);
    assert_eq!(users["admin"]["opendistro_security_roles"], json!(["all_access"]));
    assert_eq!(users["reader"]["opendistro_security_roles"], json!(["cluster_monitor", "read_all"]));

    let mappings = admin(&lab, "GET", "/_plugins/_security/api/rolesmapping").await;
    assert_eq!(mappings.status, 200, "{}", mappings.text());
    assert_eq!(mappings.json()["all_access"]["users"], json!(["admin"]));
}

// ---------------------------------------------------------------------------
// T189 — one real event in each of the fourteen domains
// ---------------------------------------------------------------------------

#[tokio::test]
async fn os_audit_events_per_domain() {
    let lab = OsLab::boot_with_security(model()).await;

    // authentication (admin success) and authorization (reader denial)
    assert_eq!(admin(&lab, "GET", "/_cluster/health").await.status, 200);
    assert_eq!(
        reader(&lab, "PUT", "/_cluster/settings").await.status,
        403
    );

    // cluster + settings change
    assert_eq!(admin(&lab, "GET", "/_cluster/state").await.status, 200);
    let settings = admin_json(
        &lab,
        "PUT",
        "/_cluster/settings",
        &json!({ "persistent": { "search.max_buckets": 12345 } }),
    )
    .await;
    assert_eq!(settings.status, 200, "{}", settings.text());

    // node, task and cat
    assert_eq!(admin(&lab, "GET", "/_nodes/stats").await.status, 200);
    assert_eq!(admin(&lab, "GET", "/_tasks").await.status, 200);
    assert_eq!(admin(&lab, "GET", "/_cat/indices").await.status, 200);

    // index + document mutation, then search
    assert_eq!(admin(&lab, "PUT", "/audit-index").await.status, 200);
    let doc = admin_json(&lab, "PUT", "/audit-index/_doc/1", &json!({ "n": 1 })).await;
    assert_eq!(doc.status, 201, "{}", doc.text());
    let search = admin_json(&lab, "POST", "/audit-index/_search", &json!({})).await;
    assert_eq!(search.status, 200, "{}", search.text());

    // ingest, snapshot and lifecycle
    let pipeline = admin_json(
        &lab,
        "PUT",
        "/_ingest/pipeline/audit-pipeline",
        &json!({ "processors": [{ "set": { "field": "seen", "value": true } }] }),
    )
    .await;
    assert_eq!(pipeline.status, 200, "{}", pipeline.text());
    let repository = admin_json(
        &lab,
        "PUT",
        "/_snapshot/audit-repo",
        &json!({ "type": "fs", "settings": { "location": "audit-snapshots" } }),
    )
    .await;
    assert_eq!(repository.status, 200, "{}", repository.text());
    assert_eq!(admin(&lab, "GET", "/_data_stream").await.status, 200);

    // security pages and the plugin/access surface
    assert_eq!(
        admin(&lab, "GET", "/_plugins/_security/api/roles").await.status,
        200
    );
    assert_eq!(admin(&lab, "GET", "/_plugins").await.status, 200);

    // Read the trail back through the documented endpoint.
    let audit = admin(&lab, "GET", "/_plugins/_security/api/audit").await;
    assert_eq!(audit.status, 200, "{}", audit.text());
    let body = audit.json();
    let domains: Vec<String> = body["domains"]
        .as_array()
        .expect("domains")
        .iter()
        .map(|domain| domain["name"].as_str().unwrap_or_default().to_string())
        .collect();
    assert_eq!(domains.len(), 14);
    let events = body["events"].as_array().expect("events").clone();
    let present: std::collections::BTreeSet<&str> = events
        .iter()
        .filter_map(|event| event["domain"].as_str())
        .collect();
    for domain in AuditDomain::ALL {
        assert!(
            present.contains(domain.name()),
            "no audit event in domain [{}]: {present:?}",
            domain.name()
        );
    }

    // The four mandated categories really fired, with their real action.
    assert!(events.iter().any(|event| {
        event["domain"] == "authentication" && event["outcome"] == "success"
    }));
    assert!(events.iter().any(|event| {
        event["domain"] == "authorization"
            && event["outcome"] == "denied"
            && event["action"] == "cluster:admin/*"
    }));
    assert!(events.iter().any(|event| {
        event["domain"] == "index" && event["action"] == "PUT CREATE_INDEX"
    }));
    assert!(events.iter().any(|event| {
        event["domain"] == "document" && event["action"] == "PUT INDEX"
    }));
    assert!(events.iter().any(|event| {
        event["domain"] == "cluster" && event["action"] == "PUT CLUSTER/SETTINGS"
    }));

    // The domain filter and its validation.
    let security_only = admin(
        &lab,
        "GET",
        "/_plugins/_security/api/audit?domain=security",
    )
    .await;
    assert_eq!(security_only.status, 200, "{}", security_only.text());
    for event in security_only.json()["events"].as_array().expect("events") {
        assert_eq!(event["domain"], "security");
    }
    let bad = admin(&lab, "GET", "/_plugins/_security/api/audit?domain=nope").await;
    assert_eq!(bad.status, 400, "{}", bad.text());
    assert!(bad.error_reason().contains("nope"), "{}", bad.text());
}

// ---------------------------------------------------------------------------
// T194 — no authenticated route accepts the hardcoded credential
// ---------------------------------------------------------------------------

#[tokio::test]
async fn os_probe_security() {
    let lab = OsLab::boot_with_security(model()).await;

    // `demo:demo` is the historical compatibility credential; with an identity
    // store wired it is not a principal and every route refuses it.
    for path in [
        "/_cluster/health",
        "/_cluster/state",
        "/_nodes/stats",
        "/_cat/indices",
        "/_tasks",
        "/_plugins/_security/api/roles",
        "/_plugins/_security/api/audit",
        "/_security/_authenticate",
        "/audited",
        "/audited/_search",
        "/_ingest/pipeline",
        "/_data_stream",
        "/_snapshot/audit-repo",
        "/_plugins",
    ] {
        let reply = lab
            .request_with("GET", path, &[("Authorization", AUTH)], &[])
            .await;
        assert_eq!(
            reply.status, 401,
            "GET {path} accepted the hardcoded credential: {}",
            reply.text()
        );
        assert_eq!(reply.error_type(), "security_exception", "{path}");
        // A body-less request still proves the credential, not the route.
        assert!(
            reply.header("www-authenticate").is_some(),
            "GET {path} must advertise the challenge"
        );
    }

    // `Bearer demo` and `ApiKey` with the same literal are refused too.
    for (scheme, credential) in [
        ("Bearer", "demo"),
        ("ApiKey", "ZGVtbzpkZW1v"),
    ] {
        let reply = lab
            .request_auth("GET", "/_cluster/health", scheme, credential)
            .await;
        assert_eq!(
            reply.status, 401,
            "{scheme} {credential} accepted: {}",
            reply.text()
        );
    }

    // Documented security pages with no native backing are refused by name,
    // never answered with an empty success.
    let admin_token = basic_token("admin", ADMIN);
    for (method, path) in [
        ("GET", "/_plugins/_security/api/securityconfig"),
        ("GET", "/_security/_authorize"),
        ("GET", "/_opendistro/_security/roles"),
        ("PUT", "/_plugins/_security/api/internalusers/bob"),
    ] {
        let reply = if method == "PUT" {
            lab.json_auth(
                method,
                path,
                "Basic",
                &admin_token,
                &json!({ "password": "x" }),
            )
            .await
        } else {
            lab.request_auth(method, path, "Basic", &admin_token).await
        };
        assert_eq!(reply.status, 400, "{method} {path}: {}", reply.text());
        assert_eq!(reply.error_type(), "unsupported_operation", "{path}");
        assert!(
            reply.error_reason().contains("OS-D13-002"),
            "{method} {path} must cite the matrix row: {}",
            reply.text()
        );
    }
}
