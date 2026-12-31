//! Namespace-scoped tenant admin isolation (`027` quickstart scenarios).
//!
//! Wire-protocol tenant isolation on PostgreSQL, Redis, and other client ports
//! remains owned by `014` (quickstart scenario 8); this file covers admin-http only.

use spacestorage_admin_proto::AdminOp;
use spacestorage_authz::{AuditEntry, Verb};
use spacestorage_conformance::{
    admin_tcp_json, boot_tenancy_one_node, namespace_id, reboot_lab, seed_namespace_binding,
    seed_namespace_role, seed_session_principal, LAB_ADMIN_TOKEN,
};
use std::time::Duration;
use uuid::Uuid;

async fn http_get(port: u16, host: &str, cookie: &str, path: &str) -> (u16, String) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;
    let req = format!(
        "GET {path} HTTP/1.1\r\nHost: {host}\r\nCookie: {cookie}\r\nConnection: close\r\n\r\n"
    );
    let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    s.write_all(req.as_bytes()).await.unwrap();
    let mut buf = Vec::new();
    s.read_to_end(&mut buf).await.unwrap();
    let text = String::from_utf8_lossy(&buf).into_owned();
    let st = text
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|c| c.parse().ok())
        .unwrap_or(0);
    (st, text)
}

async fn http_post_json(
    port: u16,
    host: &str,
    cookie: &str,
    csrf: &str,
    path: &str,
    body: &str,
) -> (u16, String) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;
    let req = format!(
        "POST {path} HTTP/1.1\r\nHost: {host}\r\nCookie: {cookie}\r\nOrigin: http://{host}\r\nX-SpaceStorage-CSRF: {csrf}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    );
    let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    s.write_all(req.as_bytes()).await.unwrap();
    let mut buf = Vec::new();
    s.read_to_end(&mut buf).await.unwrap();
    let text = String::from_utf8_lossy(&buf).into_owned();
    let st = text
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|c| c.parse().ok())
        .unwrap_or(0);
    (st, text)
}

fn body_json(text: &str) -> serde_json::Value {
    serde_json::from_str(text.split("\r\n\r\n").nth(1).unwrap_or("{}")).unwrap_or_default()
}

async fn mint_session(
    node: &std::sync::Arc<spacestorage_node::Node>,
    principal_id: Uuid,
) -> String {
    seed_session_principal(node, principal_id, "acme_admin", 0).await;
    let mut store = node.sessions.write().unwrap();
    let (hex, _) = store.issue(principal_id, "acme_admin", false, 0, Duration::from_secs(3600));
    format!("ss_session={hex}")
}

fn assert_forbidden_json(raw: &str) {
    let j = body_json(raw);
    assert_eq!(j.get("code").and_then(|v| v.as_str()), Some("forbidden"));
    assert!(
        j.get("details")
            .and_then(|v| v.as_object())
            .is_some_and(|d| d.is_empty())
    );
    assert!(!raw.contains("node_name"));
    assert!(!raw.contains("beta"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scenario1_shell_and_cluster_urls_forbidden() {
    let tmp = tempfile::tempdir().unwrap();
    let lab = boot_tenancy_one_node(tmp.path()).await;
    admin_tcp_json(
        lab.ports.admin,
        LAB_ADMIN_TOKEN,
        AdminOp::NamespaceCreate {
            name: "beta".into(),
        },
    )
    .await;
    let principal_id = Uuid::new_v4();
    seed_namespace_binding(&lab.node, principal_id, "acme", "tenant").await;
    let port = lab.ports.admin_http;
    let host = format!("127.0.0.1:{port}");
    let cookie = mint_session(&lab.node, principal_id).await;

    let (st, body) = http_get(port, &host, &cookie, "/v1/auth/session").await;
    assert_eq!(st, 200);
    let sess = body_json(&body);
    assert_eq!(sess.get("scope").and_then(|v| v.as_str()), Some("namespace"));
    assert_eq!(
        sess.get("namespaces")
            .and_then(|v| v.as_array())
            .map(|a| a.len()),
        Some(1)
    );
    assert_eq!(
        sess.get("namespaces")
            .and_then(|v| v.as_array())
            .and_then(|a| a.first())
            .and_then(|v| v.as_str()),
        Some("acme")
    );
    assert_eq!(
        sess.get("affordances")
            .and_then(|a| a.get("map"))
            .and_then(|v| v.as_bool()),
        Some(false)
    );

    let (st, html) = http_get(port, &host, &cookie, "/ui/overview").await;
    assert_eq!(st, 200);
    assert!(!html.contains("href=\"/ui/nodes\""));
    assert!(!html.contains("href=\"/ui/map\""));
    assert!(!html.contains("beta"));

    let (st, overview) = http_get(port, &host, &cookie, "/v1/ui/overview").await;
    assert_eq!(st, 200);
    let ov = body_json(&overview);
    assert_eq!(ov.get("scope").and_then(|v| v.as_str()), Some("namespace"));
    assert_eq!(ov.get("namespace").and_then(|v| v.as_str()), Some("acme"));
    assert!(ov.get("members").is_none());
    assert!(ov.get("raft").is_none());
    assert!(!overview.contains("node_name"));
    assert!(!overview.contains("beta"));

    for path in ["/ui/nodes", "/ui/map"] {
        let (st, raw) = http_get(port, &host, &cookie, path).await;
        assert_eq!(st, 403, "path={path}");
        assert!(raw.contains("This section is not available for your scope."));
        assert!(!raw.contains("cluster-map.js"));
        assert!(!raw.contains("beta"));
    }

    for path in [
        "/v1/ui/nodes",
        "/v1/cluster/map",
        "/v1/jobs",
        "/v1/config",
    ] {
        let (st, raw) = http_get(port, &host, &cookie, path).await;
        assert_eq!(st, 403, "path={path}");
        assert_forbidden_json(&raw);
    }

    let csrf = sess
        .get("csrf_token")
        .and_then(|v| v.as_str())
        .unwrap()
        .to_string();
    let (st, billing) = http_post_json(
        port,
        &host,
        &cookie,
        &csrf,
        "/v1/billing/estimate",
        r#"{"usage":{"logical_bytes":1}}"#,
    )
    .await;
    assert_eq!(st, 403);
    assert_forbidden_json(&billing);
    assert!(!billing.contains("estimate"));
    assert!(!billing.contains("total"));

    lab.shutdown().await;
}

async fn http_post_admin(
    port: u16,
    host: &str,
    cookie: &str,
    csrf: &str,
    body: &str,
) -> (u16, String) {
    http_post_json(port, host, cookie, csrf, "/v1/admin", body).await
}

fn session_csrf(node: &std::sync::Arc<spacestorage_node::Node>, cookie: &str) -> String {
    let hex = cookie.strip_prefix("ss_session=").unwrap_or(cookie);
    let store = node.sessions.read().unwrap();
    let rec = store.resolve(hex).expect("session");
    rec.csrf_token.clone()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scenario4_audit_list_scope() {
    let tmp = tempfile::tempdir().unwrap();
    let lab = boot_tenancy_one_node(tmp.path()).await;
    admin_tcp_json(
        lab.ports.admin,
        LAB_ADMIN_TOKEN,
        AdminOp::NamespaceCreate {
            name: "beta".into(),
        },
    )
    .await;
    let acme_id = namespace_id(&lab.node, "acme").await;
    let beta_id = namespace_id(&lab.node, "beta").await;
    let auditor_verbs = Verb::READ.bits() | Verb::AUDIT_READ.bits();
    seed_namespace_role(&lab.node, "auditor", auditor_verbs).await;
    let principal_id = Uuid::new_v4();
    seed_namespace_binding(&lab.node, principal_id, "acme", "auditor").await;

    let cluster_row = Uuid::new_v4();
    let acme_row = Uuid::new_v4();
    let beta_row = Uuid::new_v4();
    lab.node.audit.append(AuditEntry {
        id: cluster_row,
        principal_id: None,
        login_at_event: Some("cluster-op".into()),
        action: "membership.drain".into(),
        target: "node".into(),
        namespace_id: None,
        time_hlc: vec![],
    });
    lab.node.audit.append(AuditEntry {
        id: acme_row,
        principal_id: Some(principal_id),
        login_at_event: Some("acme-op".into()),
        action: "console.write".into(),
        target: "orders".into(),
        namespace_id: Some(acme_id),
        time_hlc: vec![],
    });
    lab.node.audit.append(AuditEntry {
        id: beta_row,
        principal_id: Some(Uuid::new_v4()),
        login_at_event: Some("beta-op".into()),
        action: "console.write".into(),
        target: "secret".into(),
        namespace_id: Some(beta_id),
        time_hlc: vec![],
    });

    let port = lab.ports.admin_http;
    let host = format!("127.0.0.1:{port}");
    let cookie = mint_session(&lab.node, principal_id).await;
    let csrf = session_csrf(&lab.node, &cookie);

    let (st, raw) = http_get(port, &host, &cookie, "/v1/ui/audit").await;
    assert_eq!(st, 200);
    let page = body_json(&raw);
    let entries = page.get("entries").and_then(|e| e.as_array()).unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(
        entries[0].get("namespace").and_then(|v| v.as_str()),
        Some("acme")
    );
    assert!(entries.iter().all(|e| e.get("id").and_then(|v| v.as_str()) != Some(cluster_row.to_string().as_str())));

    let (st, forb) = http_get(port, &host, &cookie, "/v1/ui/audit?namespace=beta").await;
    assert_eq!(st, 403);
    assert_forbidden_json(&forb);
    assert!(!forb.contains("beta"));

    let (st, bad) = http_get(
        port,
        &host,
        &cookie,
        &format!("/v1/ui/audit?cursor={beta_row}"),
    )
    .await;
    assert_eq!(st, 400);
    let badj = body_json(&bad);
    assert_eq!(badj.get("code").and_then(|v| v.as_str()), Some("invalid_cursor"));
    assert_eq!(
        badj.get("entries").and_then(|e| e.as_array()).map(|a| a.len()),
        Some(0)
    );

    let op_body = format!(
        r#"{{"op":"audit_list","limit":50}}"#,
    );
    let (st, admin_list) = http_post_admin(port, &host, &cookie, &csrf, &op_body).await;
    assert_eq!(st, 200);
    let list = body_json(&admin_list);
    assert_eq!(
        list.get("entries").and_then(|e| e.as_array()).map(|a| a.len()),
        Some(1)
    );

    let cluster_list = admin_tcp_json(
        lab.ports.admin,
        LAB_ADMIN_TOKEN,
        AdminOp::AuditList {
            cursor: None,
            limit: Some(50),
            namespace: None,
        },
    )
    .await;
    let all = cluster_list
        .get("entries")
        .and_then(|e| e.as_array())
        .unwrap();
    assert!(all.iter().any(|e| {
        e.get("id").and_then(|v| v.as_str()) == Some(cluster_row.to_string().as_str())
    }));

    lab.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scenario4_audit_without_audit_read_forbidden() {
    let tmp = tempfile::tempdir().unwrap();
    let lab = boot_tenancy_one_node(tmp.path()).await;
    let principal_id = Uuid::new_v4();
    seed_namespace_binding(&lab.node, principal_id, "acme", "tenant").await;
    let port = lab.ports.admin_http;
    let host = format!("127.0.0.1:{port}");
    let cookie = mint_session(&lab.node, principal_id).await;

    let (st, raw) = http_get(port, &host, &cookie, "/v1/ui/audit").await;
    assert_eq!(st, 403);
    assert_forbidden_json(&raw);
    assert!(!raw.contains("\"entries\""));

    lab.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scenario2_cross_tenant_and_console_verbs() {
    let tmp = tempfile::tempdir().unwrap();
    let lab = boot_tenancy_one_node(tmp.path()).await;
    admin_tcp_json(
        lab.ports.admin,
        LAB_ADMIN_TOKEN,
        AdminOp::NamespaceCreate {
            name: "beta".into(),
        },
    )
    .await;
    seed_namespace_role(&lab.node, "reader", Verb::READ.bits()).await;
    let principal_id = Uuid::new_v4();
    seed_namespace_binding(&lab.node, principal_id, "acme", "reader").await;
    let port = lab.ports.admin_http;
    let host = format!("127.0.0.1:{port}");
    let cookie = mint_session(&lab.node, principal_id).await;
    let csrf = session_csrf(&lab.node, &cookie);

    let (st, raw) = http_get(port, &host, &cookie, "/v1/ui/namespaces/acme").await;
    assert_eq!(st, 200);
    assert!(raw.contains("acme"));

    let (st, forb) = http_get(port, &host, &cookie, "/v1/ui/namespaces/beta").await;
    assert_eq!(st, 403);
    assert_forbidden_json(&forb);
    assert!(!forb.contains("beta"));

    let scan = r#"{"namespace":"acme","sql":"SELECT 1","limit":5}"#;
    let (st, _) = http_post_json(
        port,
        &host,
        &cookie,
        &csrf,
        "/v1/console/query",
        scan,
    )
    .await;
    assert_eq!(st, 200);

    let insert = r#"{"namespace":"acme","sql":"INSERT INTO t (id) VALUES ('x')"}"#;
    let (st, ins) = http_post_json(
        port,
        &host,
        &cookie,
        &csrf,
        "/v1/console/query",
        insert,
    )
    .await;
    assert_eq!(st, 403);
    assert_eq!(body_json(&ins).get("code").and_then(|v| v.as_str()), Some("forbidden"));

    let foreign_q = r#"{"namespace":"beta","container":"events","limit":5}"#;
    let (st, fq) = http_post_json(
        port,
        &host,
        &cookie,
        &csrf,
        "/v1/console/query",
        foreign_q,
    )
    .await;
    assert_eq!(st, 403);
    assert!(!fq.contains("beta"));

    let acme_id_before = namespace_id(&lab.node, "acme").await;
    admin_tcp_json(
        lab.ports.admin,
        LAB_ADMIN_TOKEN,
        AdminOp::NamespaceRename {
            name: "acme".into(),
            new_name: "acme_renamed".into(),
        },
    )
    .await;
    assert_eq!(namespace_id(&lab.node, "acme_renamed").await, acme_id_before);

    let (st, detail) = http_get(
        port,
        &host,
        &cookie,
        "/v1/ui/namespaces/acme_renamed",
    )
    .await;
    assert_eq!(st, 200);
    assert!(detail.contains("acme_renamed"));
    assert!(!detail.contains("beta"));

    let (st, old) = http_get(port, &host, &cookie, "/v1/ui/namespaces/acme").await;
    assert_eq!(st, 403);
    assert_forbidden_json(&old);
    assert!(!old.contains("beta"));
    assert!(!old.contains("acme"));

    lab.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scenario3_monitoring_and_metrics_cookie() {
    let tmp = tempfile::tempdir().unwrap();
    let lab = boot_tenancy_one_node(tmp.path()).await;
    seed_namespace_role(&lab.node, "metrics", Verb::METRICS_READ.bits()).await;
    let principal_id = Uuid::new_v4();
    seed_namespace_binding(&lab.node, principal_id, "acme", "metrics").await;
    let port = lab.ports.admin_http;
    let host = format!("127.0.0.1:{port}");
    let cookie = mint_session(&lab.node, principal_id).await;

    let (st, _) = http_get(port, &host, &cookie, "/v1/ui/monitoring").await;
    assert_eq!(st, 403);

    let (st, forb) = http_get(port, &host, &cookie, "/v1/ui/monitoring/namespaces/beta").await;
    assert_eq!(st, 403);
    assert!(!forb.contains("beta"));

    let (st, prom) = http_get(port, &host, &cookie, "/metrics").await;
    assert_eq!(st, 403);
    assert!(!prom.contains("node_name"));

    let (st, _) = http_get(port, &host, "", "/metrics").await;
    assert_eq!(st, 200);

    let (st, mon_raw) = http_get(
        port,
        &host,
        &cookie,
        "/v1/ui/monitoring/namespaces/acme",
    )
    .await;
    assert_eq!(st, 200);
    let mon = body_json(&mon_raw);
    let series = mon.get("series").and_then(|s| s.as_array()).unwrap();
    let unavailable = mon.get("unavailable").and_then(|u| u.as_array()).unwrap();
    assert!(!unavailable.is_empty(), "missing families stay unavailable");
    for entry in unavailable {
        let name = entry.get("name").and_then(|v| v.as_str()).unwrap();
        assert!(
            !series
                .iter()
                .any(|s| s.get("name").and_then(|v| v.as_str()) == Some(name)),
            "family {name} must not be synthesized in series"
        );
    }

    let (st, _) = http_get(port, &host, &cookie, "/ui/browse").await;
    assert_eq!(st, 403);

    lab.shutdown().await;
}

async fn login_cluster_cookie(port: u16) -> (String, String) {
    let host = format!("127.0.0.1:{port}");
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;
    let login = format!(
        "POST /v1/auth/login HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\nContent-Type: application/json\r\nAuthorization: Bearer {LAB_ADMIN_TOKEN}\r\nContent-Length: 2\r\n\r\n{{}}"
    );
    let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    s.write_all(login.as_bytes()).await.unwrap();
    let mut buf = Vec::new();
    s.read_to_end(&mut buf).await.unwrap();
    let text = String::from_utf8_lossy(&buf).into_owned();
    let hdr_end = text.find("\r\n\r\n").unwrap();
    let cookie = text[..hdr_end]
        .lines()
        .find(|h| h.to_ascii_lowercase().starts_with("set-cookie:"))
        .map(|h| h.splitn(2, ':').nth(1).unwrap_or("").trim().to_string())
        .unwrap();
    (host, cookie)
}

fn response_has_header(raw: &str, name: &str) -> bool {
    let hdr_end = raw.find("\r\n\r\n").unwrap_or(raw.len());
    raw[..hdr_end]
        .lines()
        .any(|line| line.to_ascii_lowercase().starts_with(&format!("{}:", name.to_ascii_lowercase())))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scenario5_secondary_surfaces_forbidden() {
    let tmp = tempfile::tempdir().unwrap();
    let lab = boot_tenancy_one_node(tmp.path()).await;
    seed_namespace_role(&lab.node, "reader", Verb::READ.bits()).await;
    let principal_id = Uuid::new_v4();
    seed_namespace_binding(&lab.node, principal_id, "acme", "reader").await;
    let port = lab.ports.admin_http;
    let host = format!("127.0.0.1:{port}");
    let cookie = mint_session(&lab.node, principal_id).await;

    let (st, os) = http_get(port, &host, &cookie, "/v1/ui/os/_cluster/health").await;
    assert_eq!(st, 403);
    assert!(!os.contains("green"));
    assert!(!os.contains("beta"));

    for path in [
        "/v1/cassandra/schema",
        "/v1/cassandra/keyspaces/acme",
    ] {
        let (st, raw) = http_get(port, &host, &cookie, path).await;
        assert_eq!(st, 403, "path={path}");
        assert_forbidden_json(&raw);
    }

    #[cfg(feature = "ch-ui")]
    {
        let (st, raw) = http_get(port, &host, &cookie, "/v1/ch/operations/cluster").await;
        assert_eq!(st, 403);
        assert_eq!(body_json(&raw).get("code").and_then(|v| v.as_str()), Some("forbidden"));
        assert!(!raw.contains("replica"));

        let (st, raw) = http_get(port, &host, &cookie, "/v1/ch/catalog/databases").await;
        if st == 200 {
            let rows = body_json(&raw).as_array().unwrap();
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].get("name").and_then(|v| v.as_str()), Some("acme"));
            let (st, forb) = http_get(
                port,
                &host,
                &cookie,
                "/v1/ch/catalog/databases?database=beta",
            )
            .await;
            assert_eq!(st, 403);
            assert!(!forb.contains("beta"));
        }
    }

    lab.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scenario6_cluster_admin_regression() {
    let tmp = tempfile::tempdir().unwrap();
    let lab = boot_tenancy_one_node(tmp.path()).await;
    admin_tcp_json(
        lab.ports.admin,
        LAB_ADMIN_TOKEN,
        AdminOp::NamespaceCreate {
            name: "beta".into(),
        },
    )
    .await;
    let port = lab.ports.admin_http;
    let (host, cluster_cookie) = login_cluster_cookie(port).await;
    let ns_principal = Uuid::new_v4();
    seed_namespace_binding(&lab.node, ns_principal, "acme", "tenant").await;
    let ns_cookie = mint_session(&lab.node, ns_principal).await;

    let (st, html) = http_get(port, &host, &cluster_cookie, "/ui/overview").await;
    assert_eq!(st, 200);
    assert!(html.contains("href=\"/ui/nodes\""));
    assert!(html.contains("href=\"/ui/map\""));

    let (st, nodes) = http_get(port, &host, &cluster_cookie, "/v1/ui/nodes").await;
    assert_eq!(st, 200);
    assert!(body_json(&nodes).get("nodes").and_then(|n| n.as_array()).is_some());

    let (st, _) = http_get(port, &host, &cluster_cookie, "/v1/cluster/map").await;
    assert_eq!(st, 200);

    let (st, overview) = http_get(port, &host, &cluster_cookie, "/v1/ui/overview").await;
    assert_eq!(st, 200);
    assert!(body_json(&overview).get("members").is_some());

    let (st, list) = http_get(port, &host, &cluster_cookie, "/v1/ui/namespaces").await;
    assert_eq!(st, 200);
    let list_json = body_json(&list);
    let names: Vec<_> = list_json
        .get("namespaces")
        .and_then(|n| n.as_array())
        .unwrap()
        .iter()
        .filter_map(|row| row.get("name").and_then(|v| v.as_str()))
        .collect();
    assert!(names.contains(&"acme"));
    assert!(names.contains(&"beta"));

    let (st, clus_raw) = http_get(port, &host, &cluster_cookie, "/v1/ui/overview").await;
    assert_eq!(st, 200);
    assert!(response_has_header(&clus_raw, "x-spacestorage-node"));

    let (st, ns_raw) = http_get(port, &host, &ns_cookie, "/v1/ui/overview").await;
    assert_eq!(st, 200);
    assert!(!response_has_header(&ns_raw, "x-spacestorage-node"));

    lab.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scenario7_forged_scope_and_grant_reduction() {
    let tmp = tempfile::tempdir().unwrap();
    let lab = boot_tenancy_one_node(tmp.path()).await;
    admin_tcp_json(
        lab.ports.admin,
        LAB_ADMIN_TOKEN,
        AdminOp::NamespaceCreate {
            name: "beta".into(),
        },
    )
    .await;
    seed_namespace_role(&lab.node, "writer", Verb::READ.bits() | Verb::WRITE.bits()).await;
    let principal_id = Uuid::new_v4();
    seed_namespace_binding(&lab.node, principal_id, "acme", "writer").await;
    let port = lab.ports.admin_http;
    let host = format!("127.0.0.1:{port}");
    let cookie = mint_session(&lab.node, principal_id).await;
    let csrf = session_csrf(&lab.node, &cookie);

    for path in [
        "/v1/ui/namespaces/beta?namespace=beta",
        "/v1/ui/namespaces/beta",
    ] {
        let (st, raw) = http_get(port, &host, &cookie, path).await;
        assert_eq!(st, 403, "path={path}");
        assert!(!raw.contains("beta"));
    }

    let foreign_q = r#"{"namespace":"beta","sql":"SELECT 1","limit":5}"#;
    let (st, fq) = http_post_json(
        port,
        &host,
        &cookie,
        &csrf,
        "/v1/console/query",
        foreign_q,
    )
    .await;
    assert_eq!(st, 403);
    assert!(!fq.contains("beta"));

    seed_namespace_role(&lab.node, "writer", Verb::READ.bits()).await;
    let insert = r#"{"namespace":"acme","sql":"INSERT INTO t (id) VALUES ('x')"}"#;
    let (st, ins) = http_post_json(
        port,
        &host,
        &cookie,
        &csrf,
        "/v1/console/query",
        insert,
    )
    .await;
    assert_eq!(st, 403);
    assert_eq!(body_json(&ins).get("code").and_then(|v| v.as_str()), Some("forbidden"));

    let lab = reboot_lab(lab).await;
    let cookie = mint_session(&lab.node, principal_id).await;
    let (st, sess) = http_get(lab.ports.admin_http, &host, &cookie, "/v1/auth/session").await;
    assert_eq!(st, 200);
    assert_eq!(
        body_json(&sess).get("scope").and_then(|v| v.as_str()),
        Some("namespace")
    );

    let (_, cluster_cookie) = login_cluster_cookie(lab.ports.admin_http).await;
    let (st, overview) = http_get(
        lab.ports.admin_http,
        &host,
        &cluster_cookie,
        "/v1/ui/overview",
    )
    .await;
    assert_eq!(st, 200);
    assert!(body_json(&overview).get("members").is_some());

    lab.shutdown().await;
}