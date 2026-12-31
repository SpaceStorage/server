//! Cassandra admin JSON + console shell (`/v1/cassandra/*`, `/ui/cassandra`).

use spacestorage_conformance::{boot_one_node, LAB_ADMIN_TOKEN};

async fn http_raw(port: u16, req: &str) -> (u16, String) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;
    let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    stream.write_all(req.as_bytes()).await.unwrap();
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).await.unwrap();
    let text = String::from_utf8_lossy(&buf).into_owned();
    let status = text
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok())
        .unwrap_or(0);
    (status, text)
}

fn body_json(text: &str) -> serde_json::Value {
    serde_json::from_str(text.split("\r\n\r\n").nth(1).unwrap_or("{}")).unwrap_or_default()
}

async fn login_session(port: u16) -> (String, String, String) {
    let host = format!("127.0.0.1:{port}");
    let login = format!(
        "POST /v1/auth/login HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\nContent-Type: application/json\r\nAuthorization: Bearer {LAB_ADMIN_TOKEN}\r\nContent-Length: 2\r\n\r\n{{}}"
    );
    let (status, text) = http_raw(port, &login).await;
    assert_eq!(status, 200);
    let header_end = text.find("\r\n\r\n").unwrap();
    let cookie = text[..header_end]
        .lines()
        .find(|line| line.to_ascii_lowercase().starts_with("set-cookie:"))
        .map(|line| line.splitn(2, ':').nth(1).unwrap_or("").trim().to_string())
        .unwrap();
    let session = format!(
        "GET /v1/auth/session HTTP/1.1\r\nHost: {host}\r\nCookie: {cookie}\r\nConnection: close\r\n\r\n"
    );
    let (status, text) = http_raw(port, &session).await;
    assert_eq!(status, 200);
    let csrf = body_json(&text)
        .get("csrf_token")
        .and_then(|v| v.as_str())
        .unwrap()
        .to_string();
    (host, cookie, csrf)
}

async fn get_json(port: u16, host: &str, cookie: &str, path: &str) -> (u16, serde_json::Value) {
    let req = format!(
        "GET {path} HTTP/1.1\r\nHost: {host}\r\nCookie: {cookie}\r\nConnection: close\r\n\r\n"
    );
    let (status, text) = http_raw(port, &req).await;
    (status, body_json(&text))
}

async fn post_json(
    port: u16,
    host: &str,
    cookie: &str,
    csrf: &str,
    path: &str,
    body: serde_json::Value,
) -> (u16, serde_json::Value) {
    let body = body.to_string();
    let req = format!(
        "POST {path} HTTP/1.1\r\nHost: {host}\r\nCookie: {cookie}\r\nOrigin: http://{host}\r\nX-SpaceStorage-CSRF: {csrf}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let (status, text) = http_raw(port, &req).await;
    (status, body_json(&text))
}

async fn cql(
    port: u16,
    host: &str,
    cookie: &str,
    csrf: &str,
    keyspace: Option<&str>,
    query: &str,
) -> (u16, serde_json::Value) {
    post_json(
        port,
        host,
        cookie,
        csrf,
        "/v1/cassandra/query",
        serde_json::json!({ "keyspace": keyspace, "query": query }),
    )
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cassandra_admin_round_trip() {
    let tmp = tempfile::tempdir().unwrap();
    let lab = boot_one_node(tmp.path()).await;
    let port = lab.ports.admin_http;
    let (host, cookie, csrf) = login_session(port).await;

    let (status, body) = get_json(port, &host, &cookie, "/v1/cassandra/status").await;
    assert_eq!(status, 200, "status: {body}");
    assert_eq!(
        body.get("partitioner").and_then(|v| v.as_str()),
        Some("org.apache.cassandra.dht.Murmur3Partitioner")
    );
    let cluster_name = body
        .get("cluster_name")
        .and_then(|v| v.as_str())
        .unwrap()
        .to_string();
    assert!(!cluster_name.is_empty());

    let (status, body) = cql(
        port,
        &host,
        &cookie,
        &csrf,
        None,
        "CREATE KEYSPACE IF NOT EXISTS admin_ks WITH replication = {'class': 'SimpleStrategy', 'replication_factor': 1}",
    )
    .await;
    assert_eq!(status, 200, "create keyspace: {body}");
    assert_eq!(
        body.get("kind").and_then(|v| v.as_str()),
        Some("schema_change")
    );

    let (status, body) = cql(
        port,
        &host,
        &cookie,
        &csrf,
        Some("admin_ks"),
        "CREATE TABLE IF NOT EXISTS events (id int PRIMARY KEY, name text, score double)",
    )
    .await;
    assert_eq!(status, 200, "create table: {body}");

    let (status, body) = cql(
        port,
        &host,
        &cookie,
        &csrf,
        Some("admin_ks"),
        "INSERT INTO events (id, name, score) VALUES (1, 'alpha', 1.5)",
    )
    .await;
    assert_eq!(status, 200, "insert: {body}");

    let (status, body) = cql(
        port,
        &host,
        &cookie,
        &csrf,
        Some("admin_ks"),
        "SELECT id, name, score FROM events",
    )
    .await;
    assert_eq!(status, 200, "select: {body}");
    assert_eq!(body.get("kind").and_then(|v| v.as_str()), Some("rows"));
    assert_eq!(body.get("row_count").and_then(|v| v.as_u64()), Some(1));
    let row = &body["rows"][0];
    assert_eq!(row.get("id").and_then(|v| v.as_i64()), Some(1));
    assert_eq!(row.get("name").and_then(|v| v.as_str()), Some("alpha"));
    assert_eq!(row.get("score").and_then(|v| v.as_f64()), Some(1.5));

    let (status, body) = get_json(port, &host, &cookie, "/v1/cassandra/schema").await;
    assert_eq!(status, 200);
    let keyspaces = body
        .get("keyspaces")
        .and_then(|v| v.as_array())
        .expect("keyspaces");
    let admin = keyspaces
        .iter()
        .find(|k| k.get("name").and_then(|v| v.as_str()) == Some("admin_ks"))
        .expect("admin_ks in schema");
    assert_eq!(
        admin["tables"][0]["columns"][0]["type"]
            .as_str()
            .map(|s| !s.is_empty()),
        Some(true)
    );

    let (status, body) = get_json(
        port,
        &host,
        &cookie,
        "/v1/cassandra/keyspaces/admin_ks/tables/events",
    )
    .await;
    assert_eq!(status, 200, "table detail: {body}");
    assert!(body["cql"].as_str().unwrap_or("").contains("CREATE TABLE"));
    assert!(body.get("stats").map(|s| !s.is_null()).unwrap_or(false));

    let (status, body) = post_json(
        port,
        &host,
        &cookie,
        &csrf,
        "/v1/cassandra/flush",
        serde_json::json!({ "keyspace": "admin_ks", "table": "events" }),
    )
    .await;
    assert_eq!(status, 200, "flush: {body}");
    assert_eq!(body.get("flushed").and_then(|v| v.as_bool()), Some(true));

    let (status, body) = post_json(
        port,
        &host,
        &cookie,
        &csrf,
        "/v1/cassandra/compact",
        serde_json::json!({ "keyspace": "admin_ks", "table": "events" }),
    )
    .await;
    assert_eq!(status, 200, "compact: {body}");

    let (status, body) = get_json(port, &host, &cookie, "/v1/cassandra/diagnostics").await;
    assert_eq!(status, 200);
    assert!(body.get("host_id").and_then(|v| v.as_str()).is_some());
    assert!(body.get("ring").and_then(|v| v.as_array()).is_some());

    let (status, body) = get_json(port, &host, &cookie, "/v1/cassandra/hints").await;
    assert_eq!(status, 200);
    assert_eq!(body.get("pending").and_then(|v| v.as_u64()), Some(0));

    let (status, body) = post_json(
        port,
        &host,
        &cookie,
        &csrf,
        "/v1/cassandra/truncate",
        serde_json::json!({ "keyspace": "admin_ks", "table": "events" }),
    )
    .await;
    assert_eq!(status, 200, "truncate: {body}");

    let (status, body) = cql(
        port,
        &host,
        &cookie,
        &csrf,
        Some("admin_ks"),
        "SELECT id FROM events",
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(body.get("row_count").and_then(|v| v.as_u64()), Some(0));

    lab.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cassandra_admin_rejects_unauthenticated_and_scoped_sessions() {
    let tmp = tempfile::tempdir().unwrap();
    let lab = boot_one_node(tmp.path()).await;
    let port = lab.ports.admin_http;

    let (status, _) = http_raw(
        port,
        "GET /v1/cassandra/status HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(status, 401);

    // A namespace-scoped session cannot read cluster-wide Cassandra state.
    let principal_id = uuid::Uuid::new_v4();
    spacestorage_conformance::seed_session_principal(&lab.node, principal_id, "ns_admin", 0).await;
    let mut store = lab.node.sessions.write().unwrap();
    let (hex, record) = store.issue(
        principal_id,
        "ns_admin",
        false,
        0,
        std::time::Duration::from_secs(3600),
    );
    store.set_namespace_scopes(&record.token_hash, vec!["acme".to_string()]);
    drop(store);
    let cookie = format!("ss_session={hex}");
    let host = format!("127.0.0.1:{port}");
    let (status, body) = get_json(port, &host, &cookie, "/v1/cassandra/status").await;
    assert_eq!(status, 403, "scoped status: {body}");
    assert_eq!(body.get("code").and_then(|v| v.as_str()), Some("forbidden"));

    lab.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cassandra_console_shell_and_assets_are_served() {
    let tmp = tempfile::tempdir().unwrap();
    let lab = boot_one_node(tmp.path()).await;
    let port = lab.ports.admin_http;

    let (status, text) = http_raw(
        port,
        "GET /ui/cassandra HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(status, 200);
    let body = text.split("\r\n\r\n").nth(1).unwrap_or("");
    assert!(body.contains("id=\"cassandra-mount\""), "mount missing");
    assert!(body.contains("/ui/assets/cassandra-ui.js"), "script missing");
    assert!(body.contains("/ui/assets/cassandra-ui.css"), "style missing");
    assert!(body.contains("Cassandra"), "nav label missing");

    let (status, text) = http_raw(
        port,
        "GET /ui/assets/cassandra-ui.js HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(status, 200);
    assert!(text.contains("v1/cassandra/status"));
    assert!(text.to_ascii_lowercase().contains("content-type: application/javascript"));

    lab.shutdown().await;
}
