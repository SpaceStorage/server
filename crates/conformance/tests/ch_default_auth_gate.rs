//! `031` FR-017 default-build regression gate for the `021` ClickHouse ports.
//!
//! `025` T254 originally kept the pre-`025` credential-less native Hello
//! working in a build without the `clickhouse` feature. `031` FR-017 supersedes
//! that: a listening ClickHouse port MUST refuse a Hello without a password on
//! every build, including the default one. The non-production node still wires
//! the explicit lab bootstrap store (`demo`/`demo` bound to `demo`); anonymous
//! wire access fails closed.
//!
//! This binary is compiled into the *default* conformance build (no `ch-core`),
//! so it drives exactly the node wiring a default `spacestoraged` links.

#![cfg(not(feature = "ch-core"))]

use std::collections::BTreeMap;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_util::sync::CancellationToken;

use spacestorage_config::model::{
    ClusterDecl, EffectiveLimits, NodeConfig, QueryDefaults,
};
use spacestorage_node::Node;

const REVISION: u64 = 54460;

fn varint(out: &mut Vec<u8>, mut value: u64) {
    while value >= 0x80 {
        out.push((value as u8) | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

fn wire_string(out: &mut Vec<u8>, value: &str) {
    varint(out, value.len() as u64);
    out.extend_from_slice(value.as_bytes());
}

/// The `021` client Hello, with no user/password fields after the database.
fn client_hello(database: &str) -> Vec<u8> {
    let mut out = vec![0];
    wire_string(&mut out, "t254-default-gate");
    varint(&mut out, 24);
    varint(&mut out, 8);
    varint(&mut out, REVISION);
    varint(&mut out, 1);
    wire_string(&mut out, database);
    out
}

fn client_hello_with(database: &str, user: &str, password: &str) -> Vec<u8> {
    let mut out = client_hello(database);
    wire_string(&mut out, user);
    wire_string(&mut out, password);
    out
}

/// Read what the server sent, stopping after a quiet period (the session stays
/// open, so there is no EOF to wait for).
async fn drain<R: AsyncReadExt + Unpin>(stream: &mut R) -> Vec<u8> {
    let mut out = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        match tokio::time::timeout(Duration::from_millis(250), stream.read(&mut buf)).await {
            Ok(Ok(0)) | Err(_) => break,
            Ok(Ok(n)) => out.extend_from_slice(&buf[..n]),
            Ok(Err(_)) => break,
        }
    }
    out
}

fn default_node_config(dir: &std::path::Path) -> NodeConfig {
    NodeConfig {
        node_name: "t254-default".into(),
        threads: Some(1),
        drain_timeout: Duration::from_secs(2),
        log_level: "info".into(),
        log_format: "text".into(),
        admin_token_file: None,
        disable_admin: true,
        disable_admin_http: true,
        clickhouse: Default::default(),
        mongodb: Default::default(),
        entrypoints: Vec::new(),
        buffers: BTreeMap::new(),
        cluster: ClusterDecl::default(),
        keys: Default::default(),
        query_defaults: QueryDefaults::default(),
        labels: BTreeMap::new(),
        storage_data_dir: Some(dir.join("data").display().to_string()),
        storage: Default::default(),
        limits: EffectiveLimits::built_in(),
        query: Default::default(),
        metrics: Default::default(),
        log_kafka: None,
        log_syslog: None,
        jobs: Default::default(),
        kafka_ingests: Vec::new(),
        namespaces: Vec::new(),
        protocols: Default::default(),
    }
}

#[tokio::test]
async fn default_build_refuses_credential_less_clickhouse_hello_and_accepts_explicit_lab_login() {
    let dir = tempfile::tempdir().unwrap();
    let config_path = dir.path().join("node.conf");
    std::fs::write(&config_path, "# T254 default-build gate\n").unwrap();
    let node = Node::boot(
        config_path,
        default_node_config(dir.path()),
        1,
        "t254-test".into(),
    );

    // Registration itself is unconditional; only the `014` wiring is gated.
    let names = node.handler_names();
    assert!(
        names.iter().any(|name| name == "clickhouse"),
        "the native ClickHouse port must stay registered by default: {names:?}"
    );
    assert!(
        names.iter().any(|name| name == "clickhouse-http"),
        "the HTTP ClickHouse port must stay registered by default: {names:?}"
    );

    let handler = node
        .handlers
        .read()
        .unwrap()
        .get("clickhouse")
        .expect("the default node registers the native ClickHouse adapter");

    // `031` FR-017: credential-less Hello is refused `516` on the default build.
    let (mut client, server) = tokio::io::duplex(64 * 1024);
    let cancel = CancellationToken::new();
    let serve = tokio::spawn(async move {
        handler.serve(Box::new(server), cancel).await;
    });
    client.write_all(&client_hello("")).await.unwrap();
    let refused = drain(&mut client).await;
    assert_eq!(
        refused.first(),
        Some(&2),
        "default build must refuse the credential-less Hello with an Exception packet: {refused:?}"
    );
    assert_eq!(
        i32::from_le_bytes(refused[1..5].try_into().unwrap()),
        516,
        "credential-less Hello is AUTHENTICATION_FAILED: {refused:?}"
    );
    drop(client);
    let _ = serve.await;

    // Explicit non-production lab credentials still complete the Hello.
    let handler = node
        .handlers
        .read()
        .unwrap()
        .get("clickhouse")
        .expect("the default node registers the native ClickHouse adapter");
    let (mut client, server) = tokio::io::duplex(64 * 1024);
    let cancel = CancellationToken::new();
    let serve = tokio::spawn(async move {
        handler.serve(Box::new(server), cancel).await;
    });
    client
        .write_all(&client_hello_with("demo", "demo", "demo"))
        .await
        .unwrap();
    let reply = drain(&mut client).await;
    assert_eq!(
        reply.first(),
        Some(&0),
        "explicit lab login must answer the `021` Hello with a server Hello: {reply:?}"
    );
    assert!(
        reply
            .windows(b"SpaceStorage".len())
            .any(|window| window == b"SpaceStorage"),
        "the server Hello is the documented `021` frame: {reply:?}"
    );
    drop(client);
    let _ = serve.await;

    // HTTP port: anonymous request is 403/516 on the default build too.
    let http = node
        .handlers
        .read()
        .unwrap()
        .get("clickhouse-http")
        .expect("the default node registers the HTTP ClickHouse adapter");
    let (mut client, server) = tokio::io::duplex(64 * 1024);
    let cancel = CancellationToken::new();
    let serve = tokio::spawn(async move {
        http.serve(Box::new(server), cancel).await;
    });
    let request = "POST /?database=demo HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
    client.write_all(request.as_bytes()).await.unwrap();
    let raw = drain(&mut client).await;
    let head = String::from_utf8_lossy(&raw);
    assert!(
        head.starts_with("HTTP/1.1 403"),
        "anonymous HTTP ClickHouse must fail closed: {head:?}"
    );
    assert!(
        head.to_ascii_lowercase()
            .contains("x-clickhouse-exception-code: 516"),
        "anonymous HTTP ClickHouse carries 516: {head:?}"
    );
    drop(client);
    let _ = serve.await;
}
