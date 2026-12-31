//! `031` Prometheus, ClickHouse, and internode TLS transport tests.
#![cfg(unix)]

#[path = "support/mod.rs"]
mod support;

use support::cluster::{
    free_port, roster_members, Cluster, NodePlan,
    ProtocolLimitLabOptions, TransportLabOptions,
};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::process::Command;
use std::time::{Duration, Instant};

use support::redis;

static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn kill_stray_daemons_for_cluster_root(root: &std::path::Path) {
    let marker = root.display().to_string();
    let _ = Command::new("pkill")
        .args(["-9", "-f", &format!("spacestoraged --config {marker}")])
        .status();
    std::thread::sleep(Duration::from_millis(400));
}

fn boot_three_with_tls(root: &tempfile::TempDir, with_prometheus: bool) -> Cluster {
    boot_three_with_tls_opts(root, with_prometheus, false, [String::new(), String::new(), String::new()])
}

fn boot_three_with_tls_opts(
    root: &tempfile::TempDir,
    with_prometheus: bool,
    tenant_tls: bool,
    extras: [String; 3],
) -> Cluster {
    let (cert, key) = support::cluster::gen_self_signed_tls(root.path());
    let tls = Some((cert, key));
    let transport = |with_prometheus: bool| TransportLabOptions {
        internode_tls: tls.clone(),
        tenant_tls: if tenant_tls { tls.clone() } else { None },
        with_prometheus,
        ..TransportLabOptions::default()
    };
    let mut cluster = Cluster::create(root.path());
    let plans = vec![
        NodePlan {
            name: "tls-a".into(),
            az: "a".into(),
            bootstrap: true,
            seed: None,
            join_token: None,
            production_profile: true,
            transport: transport(with_prometheus),
            limit_lab: support::cluster::ProtocolLimitLabOptions {
                extra_entrypoints: extras[0].clone(),
                ..support::cluster::ProtocolLimitLabOptions::default()
            },
        },
        NodePlan {
            name: "tls-b".into(),
            az: "b".into(),
            bootstrap: false,
            seed: Some("tls-a".into()),
            join_token: None,
            production_profile: true,
            transport: transport(with_prometheus),
            limit_lab: support::cluster::ProtocolLimitLabOptions {
                extra_entrypoints: extras[1].clone(),
                ..support::cluster::ProtocolLimitLabOptions::default()
            },
        },
        NodePlan {
            name: "tls-c".into(),
            az: "c".into(),
            bootstrap: false,
            seed: Some("tls-a".into()),
            join_token: None,
            production_profile: true,
            transport: transport(with_prometheus),
            limit_lab: support::cluster::ProtocolLimitLabOptions {
                extra_entrypoints: extras[2].clone(),
                ..support::cluster::ProtocolLimitLabOptions::default()
            },
        },
    ];
    let leader = cluster.spawn(&plans[0]);
    cluster.wait_ready(leader);
    let admin = cluster.admin(leader);
    let mut joiners = Vec::new();
    for plan in &plans[1..] {
        joiners.push(NodePlan {
            join_token: Some(admin.mint_join_token(&plan.name)),
            ..plan.clone()
        });
    }
    for index in cluster.spawn_all(&joiners) {
        cluster.wait_ready(index);
    }
    let members = roster_members(&admin.membership());
    let id = |name: &str| -> String {
        members
            .iter()
            .find(|(node_name, _, _)| node_name == name)
            .map(|(_, node_id, _)| node_id.clone())
            .unwrap_or_else(|| panic!("{name} missing from {members:?}"))
    };
    admin.admit_member(
        &id("tls-b"),
        "tls-b",
        &cluster.internode_address(cluster.index_of("tls-b")),
        &cluster.replication_address(cluster.index_of("tls-b")),
        "lab",
    );
    admin.admit_member(
        &id("tls-c"),
        "tls-c",
        &cluster.internode_address(cluster.index_of("tls-c")),
        &cluster.replication_address(cluster.index_of("tls-c")),
        "lab",
    );
    admin.set_voters(&[id("tls-a"), id("tls-b"), id("tls-c")]);
    for index in 1..3 {
        cluster.wait_ready(index);
    }
    cluster
}

fn http_post_prom(
    addr: std::net::SocketAddr,
    path: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> (u16, String) {
    let mut head = format!(
        "POST {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: {}\r\n",
        body.len()
    );
    for (k, v) in headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("Connection: close\r\n\r\n");
    let mut stream = TcpStream::connect(addr).expect("connect prometheus");
    stream.write_all(head.as_bytes()).expect("write head");
    stream.write_all(body).expect("write body");
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).expect("read response");
    let text = String::from_utf8_lossy(&buf).into_owned();
    let status = text
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok())
        .unwrap_or(0);
    (status, text)
}

fn http_get_prom(
    addr: std::net::SocketAddr,
    path: &str,
    headers: &[(&str, &str)],
) -> (u16, String) {
    let mut head = format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\n");
    for (k, v) in headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("Connection: close\r\n\r\n");
    let mut stream = TcpStream::connect(addr).expect("connect prometheus");
    stream.write_all(head.as_bytes()).expect("write head");
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).expect("read response");
    let text = String::from_utf8_lossy(&buf).into_owned();
    let status = text
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok())
        .unwrap_or(0);
    (status, text)
}

#[test]
fn prometheus_remote_write_requires_namespace_credential() {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let root = tempfile::tempdir().expect("temp");
    kill_stray_daemons_for_cluster_root(root.path());
    let mut cluster = boot_three_with_tls(&root, true);
    let addr = cluster.prometheus_addr(0);
    let admin = cluster.admin(0);
    let token = cluster.admin_token().to_string();
    admin.provision_tenant_principal_via_admin("promuser", "prom-secret", "demo");
    admin.op(&serde_json::json!({"op": "namespace_create", "name": "other"}));
    admin.provision_tenant_principal_via_admin("otherprom", "other-secret", "other");
    for key in [
        serde_json::json!({
            "login": "promuser",
            "namespace": "demo",
            "access_key_id": "AKIAPROMDEMO",
            "secret": "prom-key-secret",
        }),
        serde_json::json!({
            "login": "otherprom",
            "namespace": "other",
            "access_key_id": "AKIAPROMOTHER",
            "secret": "other-key-secret",
        }),
        serde_json::json!({
            "login": "promuser",
            "namespace": "",
            "access_key_id": "AKIAPROMADMIN",
            "secret": "admin-key-secret",
            "grants": 1,
        }),
    ] {
        let reply = admin.post_with_bearer(
            "/v1/access-keys",
            &token,
            &serde_json::to_vec(&key).expect("key json"),
        );
        assert!(
            (200..300).contains(&reply.status),
            "provision access key → {} {}",
            reply.status,
            reply.text()
        );
    }

    let (status, body) = http_post_prom(
        addr,
        "/api/v1/write",
        &[("Content-Type", "application/x-protobuf")],
        b"x",
    );
    assert_eq!(status, 401, "unauthenticated remote write: {body}");
    assert!(
        body.contains("authentication_required"),
        "body must name refusal: {body}"
    );

    // Public key ids / session tokens without the secret never authenticate.
    for (label, token) in [
        ("bare access key id", "AKIAPROMDEMO"),
        ("wrong secret", "AKIAPROMDEMO:wrong-secret"),
        ("empty secret", "AKIAPROMDEMO:"),
        ("session token", "prom-session"),
    ] {
        let header = format!("Bearer {token}");
        let (status, body) = http_post_prom(
            addr,
            "/api/v1/write",
            &[
                ("Authorization", &header),
                ("Content-Type", "application/x-protobuf"),
            ],
            b"x",
        );
        assert_eq!(status, 401, "{label} must be refused: {body}");
        assert!(
            body.contains("authentication_required"),
            "{label} refusal must name authentication_required: {body}"
        );
    }

    let (unknown_status, unknown_body) = http_post_prom(
        addr,
        "/api/v1/write",
        &[
            ("Authorization", "Bearer AKIAUNKNOWNKEY:whatever"),
            ("Content-Type", "application/x-protobuf"),
        ],
        b"x",
    );
    assert_eq!(unknown_status, 401, "unknown key must be refused: {unknown_body}");
    assert!(
        unknown_body.contains("authentication_required"),
        "unknown key refusal must name authentication_required: {unknown_body}"
    );

    // A valid remote-write body: snappy block for the empty WriteRequest
    // (metadata-only / no samples). This proves the credential is accepted
    // through the wire codec, not merely that auth runs before body parsing.
    let empty_write = [0u8];
    let (ok_status, ok_body) = http_post_prom(
        addr,
        "/api/v1/write",
        &[
            ("Authorization", "Bearer AKIAPROMDEMO:prom-key-secret"),
            ("Content-Type", "application/x-protobuf"),
        ],
        &empty_write,
    );
    assert_eq!(
        ok_status, 204,
        "provisioned access key must be accepted for its bound namespace: {ok_body}"
    );

    let (header_ok_status, header_ok_body) = http_post_prom(
        addr,
        "/api/v1/write",
        &[
            ("X-SpaceStorage-Access-Key", "AKIAPROMDEMO:prom-key-secret"),
            ("Content-Type", "application/x-protobuf"),
        ],
        &empty_write,
    );
    assert_eq!(
        header_ok_status, 204,
        "X-SpaceStorage-Access-Key with id:secret must authenticate and write: {header_ok_body}"
    );

    // Remote read and query API share the credential gate.
    let (read_anon_status, read_anon_body) = http_post_prom(
        addr,
        "/api/v1/read",
        &[("Content-Type", "application/x-protobuf")],
        &empty_write,
    );
    assert_eq!(
        read_anon_status, 401,
        "unauthenticated remote read must be refused: {read_anon_body}"
    );
    assert!(
        read_anon_body.contains("authentication_required"),
        "remote read refusal must name authentication_required: {read_anon_body}"
    );
    let (read_auth_status, read_auth_body) = http_post_prom(
        addr,
        "/api/v1/read",
        &[
            ("Authorization", "Bearer AKIAPROMDEMO:prom-key-secret"),
            ("Content-Type", "application/x-protobuf"),
        ],
        &empty_write,
    );
    assert!(
        read_auth_status != 401 && read_auth_status != 403,
        "provisioned credential must pass remote-read auth gate: {read_auth_status} {read_auth_body}"
    );
    assert!(
        !read_auth_body.contains("authentication_required")
            && !read_auth_body.contains("namespace_mismatch"),
        "authenticated remote read must not be refused by auth: {read_auth_body}"
    );
    let (query_anon_status, query_anon_body) = http_get_prom(
        addr,
        "/api/v1/query?query=up&time=1700000000",
        &[],
    );
    assert_eq!(
        query_anon_status, 401,
        "unauthenticated query API must be refused: {query_anon_body}"
    );
    assert!(
        query_anon_body.contains("authentication_required"),
        "query refusal must name authentication_required: {query_anon_body}"
    );
    let (query_auth_status, query_auth_body) = http_get_prom(
        addr,
        "/api/v1/query?query=up&time=1700000000",
        &[("Authorization", "Bearer AKIAPROMDEMO:prom-key-secret")],
    );
    assert!(
        query_auth_status != 401 && query_auth_status != 403,
        "provisioned credential must pass query auth gate: {query_auth_status} {query_auth_body}"
    );
    assert!(
        !query_auth_body.contains("authentication_required")
            && !query_auth_body.contains("namespace_mismatch"),
        "query must not be refused by auth for its bound namespace: {query_auth_body}"
    );

    // A key bound to another namespace is refused with 403 namespace_mismatch.
    let (cross_status, cross_body) = http_post_prom(
        addr,
        "/api/v1/write",
        &[
            ("Authorization", "Bearer AKIAPROMOTHER:other-key-secret"),
            ("Content-Type", "application/x-protobuf"),
        ],
        b"x",
    );
    assert_eq!(
        cross_status, 403,
        "cross-namespace key must be refused: {cross_body}"
    );
    assert!(
        cross_body.contains("namespace_mismatch"),
        "refusal must name namespace_mismatch: {cross_body}"
    );

    // The demo key is accepted only for its bound namespace: presenting
    // another namespace in the query or header is refused before the body path.
    let (ns_status, ns_body) = http_post_prom(
        addr,
        "/api/v1/write?namespace=other",
        &[
            ("Authorization", "Bearer AKIAPROMDEMO:prom-key-secret"),
            ("Content-Type", "application/x-protobuf"),
        ],
        b"x",
    );
    assert_eq!(ns_status, 400, "presented namespace must be refused: {ns_body}");
    assert!(
        ns_body.to_ascii_lowercase().contains("namespace"),
        "refusal must name namespace binding: {ns_body}"
    );
    let (header_status, header_body) = http_post_prom(
        addr,
        "/api/v1/write",
        &[
            ("Authorization", "Bearer AKIAPROMDEMO:prom-key-secret"),
            ("X-SpaceStorage-Namespace", "other"),
            ("Content-Type", "application/x-protobuf"),
        ],
        b"x",
    );
    assert_eq!(
        header_status, 400,
        "presented namespace header must be refused: {header_body}"
    );
    assert!(
        header_body.to_ascii_lowercase().contains("namespace"),
        "refusal must name namespace binding: {header_body}"
    );

    // Admin TSDB paths are also credential-gated: unauthenticated refuses 401,
    // a tenant-grant credential refuses 403 naming the missing cluster-admin
    // right, and a CLUSTER_ADMIN credential passes the auth gate.
    let (admin_anon_status, admin_anon_body) = http_post_prom(
        addr,
        "/api/v1/admin/tsdb/delete_series",
        &[("Content-Type", "application/x-www-form-urlencoded")],
        b"match[]=up",
    );
    assert_eq!(
        admin_anon_status, 401,
        "unauthenticated admin TSDB must be refused: {admin_anon_body}"
    );
    assert!(
        admin_anon_body.contains("authentication_required"),
        "admin TSDB refusal must name authentication_required: {admin_anon_body}"
    );
    let (admin_tenant_status, admin_tenant_body) = http_post_prom(
        addr,
        "/api/v1/admin/tsdb/delete_series",
        &[
            ("Authorization", "Bearer AKIAPROMDEMO:prom-key-secret"),
            ("Content-Type", "application/x-www-form-urlencoded"),
        ],
        b"match[]=up",
    );
    assert_eq!(
        admin_tenant_status, 403,
        "tenant credential must not reach admin TSDB: {admin_tenant_body}"
    );
    assert!(
        admin_tenant_body.contains("admin_right_missing")
            && admin_tenant_body.contains("container_admin"),
        "admin refusal must name the missing right: {admin_tenant_body}"
    );
    let (admin_ok_status, admin_ok_body) = http_post_prom(
        addr,
        "/api/v1/admin/tsdb/delete_series",
        &[
            ("Authorization", "Bearer AKIAPROMADMIN:admin-key-secret"),
            ("Content-Type", "application/x-www-form-urlencoded"),
        ],
        b"match[]=up",
    );
    assert!(
        admin_ok_status != 401 && admin_ok_status != 403,
        "cluster-admin credential must pass admin auth gate: {admin_ok_status} {admin_ok_body}"
    );
    assert!(
        !admin_ok_body.contains("authentication_required")
            && !admin_ok_body.contains("admin_right_missing")
            && !admin_ok_body.contains("namespace_mismatch"),
        "cluster-admin credential must not be refused by auth: {admin_ok_body}"
    );

    // /metrics scrape stays unauthenticated (no Authorization header is sent).
    let scrape = admin.metrics_text();
    assert!(
        scrape.contains("# HELP") || scrape.contains("# TYPE"),
        "unauthenticated /metrics must return Prometheus exposition: {scrape:.200}"
    );

    // Revoking the projected key refuses subsequent tenant requests with 401.
    let revoked = admin.post_with_bearer(
        "/v1/access-keys/AKIAPROMDEMO/revoke",
        &token,
        b"",
    );
    assert!(
        (200..300).contains(&revoked.status),
        "revoke access key → {} {}",
        revoked.status,
        revoked.text()
    );
    let (revoked_status, revoked_body) = http_post_prom(
        addr,
        "/api/v1/write",
        &[
            ("Authorization", "Bearer AKIAPROMDEMO:prom-key-secret"),
            ("Content-Type", "application/x-protobuf"),
        ],
        b"x",
    );
    assert_eq!(
        revoked_status, 401,
        "revoked key must be refused: {revoked_body}"
    );
    assert!(
        revoked_body.contains("authentication_required"),
        "revoked key refusal must name authentication_required: {revoked_body}"
    );

    drop(cluster);
}

#[test]
fn disable_principal_refuses_next_prometheus_request() {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let root = tempfile::tempdir().expect("temp");
    kill_stray_daemons_for_cluster_root(root.path());
    let mut cluster = boot_three_with_tls(&root, true);
    let addr = cluster.prometheus_addr(0);
    let admin = cluster.admin(0);
    let token = cluster.admin_token().to_string();
    admin.provision_tenant_principal_via_admin("promdisa", "pw-pa", "demo");
    admin.op(&serde_json::json!({"op": "namespace_create", "name": "otherpromdis"}));
    admin.provision_tenant_principal_via_admin("promdisb", "pw-pb", "otherpromdis");
    for key in [
        serde_json::json!({
            "login": "promdisa",
            "namespace": "demo",
            "access_key_id": "AKIAPROMDISA",
            "secret": "prom-dis-a",
        }),
        serde_json::json!({
            "login": "promdisb",
            "namespace": "otherpromdis",
            "access_key_id": "AKIAPROMDISB",
            "secret": "prom-dis-b",
        }),
    ] {
        let reply = admin.post_with_bearer(
            "/v1/access-keys",
            &token,
            &serde_json::to_vec(&key).expect("key json"),
        );
        assert!(
            (200..300).contains(&reply.status),
            "provision access key → {} {}",
            reply.status,
            reply.text()
        );
    }

    let empty_write = [0u8];
    let write = |bearer: &str| {
        http_post_prom(
            addr,
            "/api/v1/write",
            &[
                ("Authorization", bearer),
                ("Content-Type", "application/x-protobuf"),
            ],
            &empty_write,
        )
    };
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let (status, body) = write("Bearer AKIAPROMDISA:prom-dis-a");
        if status == 204 {
            break;
        }
        if Instant::now() > deadline {
            panic!("prometheus auth before disable: {status} {body}");
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    let other_before = support::webdav::basic_put_provisioned(
        cluster.webdav_addr(0),
        "promdisb",
        "pw-pb",
        "obj/prom-other",
        b"b",
    )
    .expect("unrelated webdav before disable");
    assert!(
        (200..300).contains(&other_before.status),
        "unrelated principal before disable: {}",
        other_before.status
    );

    let disable = serde_json::json!({
        "login": "promdisa",
        "password": "pw-pa",
        "namespace": "demo",
        "enabled": false,
    });
    let raw = serde_json::to_vec(&disable).expect("disable json");
    let disable_deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let mut accepted = false;
        for index in 0..3 {
            let reply = cluster
                .admin(index)
                .try_post("/v1/principals", &raw, Duration::from_secs(5))
                .expect("disable post");
            if (200..300).contains(&reply.status) {
                accepted = true;
                break;
            }
            if reply.status != 409 {
                panic!("disable promdisa → {} {}", reply.status, reply.text());
            }
        }
        if accepted {
            break;
        }
        if Instant::now() > disable_deadline {
            panic!("disable promdisa: no leader accepted");
        }
        std::thread::sleep(Duration::from_millis(200));
    }

    let (denied, denied_body) = write("Bearer AKIAPROMDISA:prom-dis-a");
    assert_eq!(
        denied, 401,
        "disabled Prometheus principal must fail on the next request: {denied_body}"
    );
    let (meta_denied, meta_body) = http_get_prom(
        addr,
        "/api/v1/metadata",
        &[("Authorization", "Bearer AKIAPROMDISA:prom-dis-a")],
    );
    assert_eq!(
        meta_denied, 401,
        "disabled Prometheus principal must not read metadata: {meta_body}"
    );
    let (meta_anon, meta_anon_body) = http_get_prom(addr, "/api/v1/metadata", &[]);
    assert_eq!(
        meta_anon, 401,
        "unauthenticated metadata must be refused when tenant auth is armed: {meta_anon_body}"
    );
    assert!(
        denied_body.contains("authentication_required"),
        "disabled Prometheus refusal must name authentication_required: {denied_body}"
    );
    let other_after = support::webdav::basic_put_provisioned(
        cluster.webdav_addr(0),
        "promdisb",
        "pw-pb",
        "obj/prom-other-2",
        b"b",
    )
    .expect("unrelated webdav after disable");
    assert!(
        (200..300).contains(&other_after.status),
        "unrelated principal must remain usable: {}",
        other_after.status
    );
    drop(cluster);
}

#[test]
#[cfg(feature = "clickhouse")]
fn clickhouse_hello_empty_password_refused() {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let root = tempfile::tempdir().expect("temp");
    kill_stray_daemons_for_cluster_root(root.path());
    let ports: Vec<(u16, u16)> = (0..3).map(|_| (free_port(), free_port())).collect();
    let extras: [String; 3] = std::array::from_fn(|index| {
        let (native, http) = ports[index];
        format!(
            "entrypoint clickhouse {{ address 127.0.0.1; port {native}; handler clickhouse; plaintext; }}\n\
             entrypoint clickhouse-http {{ address 127.0.0.1; port {http}; handler clickhouse-http; plaintext; }}\n"
        )
    });
    let mut cluster = Cluster::create(root.path());
    let transport = support::cluster::lab_transport_for_production_profile(true);
    let plans = ["ch-a", "ch-b", "ch-c"]
        .into_iter()
        .enumerate()
        .map(|(index, name)| NodePlan {
            name: name.into(),
            az: ["a", "b", "c"][index].into(),
            bootstrap: index == 0,
            seed: if index == 0 { None } else { Some("ch-a".into()) },
            join_token: None,
            production_profile: true,
            transport: transport.clone(),
            limit_lab: ProtocolLimitLabOptions {
                extra_entrypoints: extras[index].clone(),
                ..ProtocolLimitLabOptions::default()
            },
        })
        .collect::<Vec<_>>();
    let leader = cluster.spawn(&plans[0]);
    cluster.wait_ready(leader);
    let admin = cluster.admin(leader);
    let joiners = plans[1..]
        .iter()
        .map(|plan| NodePlan {
            join_token: Some(admin.mint_join_token(&plan.name)),
            ..plan.clone()
        })
        .collect::<Vec<_>>();
    for index in cluster.spawn_all(&joiners) {
        cluster.wait_ready(index);
    }
    let members = roster_members(&admin.membership());
    let id = |name: &str| -> String {
        members
            .iter()
            .find(|(node_name, _, _)| node_name == name)
            .map(|(_, node_id, _)| node_id.clone())
            .unwrap_or_else(|| panic!("{name} missing from {members:?}"))
    };
    admin.admit_member(
        &id("ch-b"),
        "ch-b",
        &cluster.internode_address(cluster.index_of("ch-b")),
        &cluster.replication_address(cluster.index_of("ch-b")),
        "lab",
    );
    admin.admit_member(
        &id("ch-c"),
        "ch-c",
        &cluster.internode_address(cluster.index_of("ch-c")),
        &cluster.replication_address(cluster.index_of("ch-c")),
        "lab",
    );
    admin.provision_tenant_principal_via_admin("tenantch", "s3cret-ch", "demo");

    let assert_empty_refused = |cluster: &Cluster, index: usize| {
        let http = std::net::SocketAddr::from(([127, 0, 0, 1], ports[index].1));
        let native = std::net::SocketAddr::from(([127, 0, 0, 1], ports[index].0));
        let (status, body) = http_post_prom(
            http,
            "/?database=demo&user=tenantch&password=",
            &[("Content-Type", "text/plain")],
            b"SELECT 1",
        );
        assert_eq!(
            status, 401,
            "empty password HTTP must be refused on node {index}: {body}"
        );
        assert!(
            body.contains("authentication_required"),
            "named refusal: {body}"
        );
        let reply = clickhouse_native_hello_plain(native, "demo", "tenantch", "")
            .unwrap_or_else(|error| cluster.panic_with_logs(&format!("native hello: {error}")));
        assert_eq!(
            reply.first(),
            Some(&2),
            "empty password native must be refused on node {index}"
        );
    };
    for index in 0..3 {
        assert_empty_refused(&cluster, index);
    }
    cluster.sigkill(leader);
    cluster.wait_ready(2);
    assert_empty_refused(&cluster, 2);
}

#[cfg(feature = "clickhouse")]
fn clickhouse_native_hello_plain(
    addr: std::net::SocketAddr,
    database: &str,
    user: &str,
    password: &str,
) -> std::io::Result<Vec<u8>> {
    let mut hello = Vec::new();
    fn write_var_uint(out: &mut Vec<u8>, mut value: u64) {
        loop {
            let byte = (value & 0x7f) as u8;
            value >>= 7;
            if value == 0 {
                out.push(byte);
                return;
            }
            out.push(byte | 0x80);
        }
    }
    fn write_string(out: &mut Vec<u8>, value: &str) {
        write_var_uint(out, value.len() as u64);
        out.extend_from_slice(value.as_bytes());
    }
    write_var_uint(&mut hello, 0);
    write_string(&mut hello, "click");
    for version in [24u64, 8, 54460] {
        write_var_uint(&mut hello, version);
    }
    write_var_uint(&mut hello, 1);
    write_string(&mut hello, database);
    write_string(&mut hello, user);
    write_string(&mut hello, password);
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(5))?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    stream.write_all(&hello)?;
    stream.flush()?;
    let mut buf = [0u8; 512];
    let n = stream.read(&mut buf)?;
    Ok(buf[..n].to_vec())
}

#[test]
fn three_process_tls_internode_join_plaintext_startup_refused() {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let root = tempfile::tempdir().expect("temp");
    kill_stray_daemons_for_cluster_root(root.path());
    let mut cluster = boot_three_with_tls(&root, false);

    // Replicated state: the leader's roster reports all three admitted members.
    // (Followers keep a local membership view; the replicated-state proof for
    // every process is the committed container, projected principal, and data
    // below, plus raft status.)
    let members = roster_members(&cluster.admin(0).membership());
    assert_eq!(
        members.len(),
        3,
        "leader must see all three members: {members:?}"
    );
    for index in 0..3 {
        let voters = cluster.admin(index).voter_ids();
        assert_eq!(
            voters.len(),
            3,
            "node {index} raft must report three voters: {voters:?}"
        );
    }

    // Replicated data across the three TLS processes.
    cluster.create_committed_container("demo", "redis", "kv", &[0, 1, 2]);
    cluster
        .admin(0)
        .provision_tenant_principal_via_admin("tlsuser", "tls-secret", "demo");
    for index in 1..3 {
        redis::wait_auth_only(
            cluster.redis_addr(index),
            "tlsuser",
            "tls-secret",
            Duration::from_secs(30),
        )
        .unwrap_or_else(|error| {
            cluster.panic_with_logs(&format!("TLS node {index} principal not projected: {error}"))
        });
    }
    redis::set_with_user_and_quorum(
        cluster.redis_addr(0),
        "tlsuser",
        "tls-secret",
        "tls-replicated",
        "v1",
        Some("all"),
    )
    .unwrap_or_else(|error| cluster.panic_with_logs(&format!("TLS SET failed: {error}")));
    for index in 0..3 {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            match redis::get_with_user(
                cluster.redis_addr(index),
                "tlsuser",
                "tls-secret",
                "tls-replicated",
            ) {
                Ok(Some(value)) if value == "v1" => break,
                Ok(other) if Instant::now() > deadline => {
                    cluster.panic_with_logs(&format!(
                        "TLS node {index} replicated GET mismatch: {other:?}"
                    ));
                }
                Err(error) if Instant::now() > deadline => {
                    cluster.panic_with_logs(&format!(
                        "TLS node {index} replicated GET failed: {error}"
                    ));
                }
                _ => std::thread::sleep(Duration::from_millis(200)),
            }
        }
    }

    // A plaintext client dialing either TLS fabric port with the real join
    // secret must still be refused at the TLS handshake (no plaintext fallback,
    // FR-018 / FR-020 / SC-010).
    let secret_text = std::fs::read_to_string(root.path().join("join.secret"))
        .expect("read join secret");
    let secret_trim = secret_text.trim();
    let secret = decode_hex(secret_trim)
        .unwrap_or_else(|| secret_trim.as_bytes().to_vec());
    let mut plaintext_frame = Vec::new();
    let len = (1 + 2 + secret.len()) as u32;
    plaintext_frame.extend_from_slice(&len.to_le_bytes());
    plaintext_frame.push(1);
    plaintext_frame.extend_from_slice(&0u16.to_le_bytes());
    plaintext_frame.extend_from_slice(&secret);
    assert_plaintext_fabric_dial_refused(&cluster, 0, &cluster.internode_address(0), &plaintext_frame, "internode");
    assert_plaintext_fabric_dial_refused(&cluster, 0, &cluster.replication_address(0), &plaintext_frame, "replication");

    drop(cluster);

    let admin_token = root.path().join("admin.token");
    std::fs::write(&admin_token, "operational-cluster-admin-token\n").expect("token");
    let join_secret = root.path().join("join.secret");
    std::fs::write(&join_secret, b"join-secret-bytes\n").expect("join");
    let master_key = root.path().join("master.key");
    let cert = root.path().join("fabric-cert.pem");
    let key = root.path().join("fabric-key.pem");

    assert_production_plaintext_startup_refused(
        root.path(),
        "plaintext-refused-both",
        &admin_token,
        &join_secret,
        &master_key,
        None,
        None,
    );
    assert_production_plaintext_startup_refused(
        root.path(),
        "plaintext-refused-replication",
        &admin_token,
        &join_secret,
        &master_key,
        Some((cert.to_str().unwrap(), key.to_str().unwrap())),
        None,
    );
    // Third combination: TLS replication with plaintext internode must also be
    // refused (the fence checks every fabric entrypoint, not just the first).
    assert_production_plaintext_startup_refused(
        root.path(),
        "plaintext-refused-internode",
        &admin_token,
        &join_secret,
        &master_key,
        None,
        Some((cert.to_str().unwrap(), key.to_str().unwrap())),
    );
}

/// Plaintext dial to a TLS-declared internode/replication listener must fail at
/// the handshake, never return an auth ACK, and log the handshake refusal for
/// that entrypoint (`FR-018`, `FR-020`, `SC-010`).
fn assert_plaintext_fabric_dial_refused(
    cluster: &Cluster,
    node: usize,
    addr: &str,
    frame: &[u8],
    entrypoint: &str,
) {
    let port: u16 = addr
        .rsplit(':')
        .next()
        .and_then(|port| port.parse().ok())
        .unwrap_or_else(|| panic!("fabric address missing port: {addr}"));
    let mut plain = TcpStream::connect_timeout(
        &std::net::SocketAddr::from(([127, 0, 0, 1], port)),
        Duration::from_secs(5),
    )
    .unwrap_or_else(|e| panic!("connect plaintext to TLS {entrypoint} port: {e}"));
    plain.set_read_timeout(Some(Duration::from_secs(5))).ok();
    plain.set_write_timeout(Some(Duration::from_secs(5))).ok();
    plain
        .write_all(frame)
        .unwrap_or_else(|e| panic!("write plaintext {entrypoint} auth frame: {e}"));
    plain.flush().ok();
    let mut reply = Vec::new();
    match plain.read_to_end(&mut reply) {
        Ok(_) => {}
        Err(error) => assert!(
            matches!(
                error.kind(),
                std::io::ErrorKind::ConnectionReset
                    | std::io::ErrorKind::BrokenPipe
                    | std::io::ErrorKind::UnexpectedEof
            ),
            "plaintext {entrypoint} dial must be refused, got {error}"
        ),
    }
    assert!(
        !reply
            .windows(b"\"ok\":true".len())
            .any(|window| window == b"\"ok\":true"),
        "plaintext {entrypoint} dial must never receive an auth ACK: {:?}",
        String::from_utf8_lossy(&reply)
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let log = strip_ansi(&cluster.log_text(node));
        if log.lines().any(|line| {
            line.contains("tls handshake failed")
                && line.contains(&format!("entrypoint={entrypoint}"))
        }) {
            break;
        }
        if Instant::now() > deadline {
            cluster.panic_with_logs(&format!(
                "TLS {entrypoint} port did not log a refused plaintext handshake"
            ));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            if chars.peek() == Some(&'[') {
                chars.next();
                for next in chars.by_ref() {
                    if ('@'..='~').contains(&next) {
                        break;
                    }
                }
            }
            continue;
        }
        out.push(c);
    }
    out
}

/// Production profile must refuse startup when either `internode` or
/// `replication` declares `plaintext;` without the explicit lab override
/// (`FR-019`). `internode_tls` supplies the TLS cert/key paths for the
/// entrypoint that is expected to be valid.
fn assert_production_plaintext_startup_refused(
    root: &std::path::Path,
    node_name: &str,
    admin_token: &std::path::Path,
    join_secret: &std::path::Path,
    master_key: &std::path::Path,
    internode_tls: Option<(&str, &str)>,
    replication_tls: Option<(&str, &str)>,
) {
    let transport = |tls: Option<(&str, &str)>| -> String {
        match tls {
            Some((cert, key)) => format!(
                "  tls {{\n    certificate \"{cert}\";\n    key \"{key}\";\n  }}\n"
            ),
            None => "  plaintext;\n".into(),
        }
    };
    let node_root = root.join(node_name);
    std::fs::create_dir_all(&node_root).expect("mkdir");
    let data = node_root.join("data");
    std::fs::create_dir_all(&data).expect("data");
    let admin_port = free_port();
    let internode_port = free_port();
    let replication_port = free_port();
    let config = format!(
        "node {{ name {node_name}; labels {{ az a; }} }}\n\
         runtime {{ threads 2; drain_timeout 5s; }}\n\
         log {{ level info; format text; }}\n\
         admin {{ token_file {}; }}\n\
         disable admin;\n\
         cluster {{\n  name demo;\n  bootstrap;\n  starter_namespace demo;\n  topology_ladder az;\n  quorum_domain lab;\n  token_file {};\n  production_profile on;\n}}\n\
         keys {{ master_key_file {}; create_master_if_absent on; }}\n\
         entrypoint admin-http {{ address 127.0.0.1; port {admin_port}; handler admin-http; plaintext; }}\n\
         entrypoint internode {{ address 127.0.0.1; port {internode_port}; handler internode;\n{}}}\n\
         entrypoint replication {{ address 127.0.0.1; port {replication_port}; handler replication;\n{}}}\n\
         storage {{ data_dir {}; sync fdatasync; }}\n",
        admin_token.display(),
        join_secret.display(),
        master_key.display(),
        transport(internode_tls),
        transport(replication_tls),
        data.display(),
    );
    let conf = node_root.join("node.conf");
    std::fs::write(&conf, config).expect("write config");
    let log = node_root.join("daemon.log");
    let log_file = std::fs::File::create(&log).expect("log");
    let status = Command::new(env!("CARGO_BIN_EXE_spacestoraged"))
        .arg("--config")
        .arg(&conf)
        .stdout(log_file.try_clone().expect("clone"))
        .stderr(log_file)
        .status()
        .expect("spawn");
    assert!(!status.success(), "{node_name}: plaintext fabric must fail startup");
    let text = std::fs::read_to_string(&log).unwrap_or_default();
    assert!(
        text.contains("plaintext_internode_refused"),
        "{node_name}: log must name refusal: {text}"
    );
}
/// `031` T127: provisioned tenant credentials authenticate on TLS client
/// listeners; lab defaults and plaintext clients are refused; disable takes
/// effect on the next TLS request.
#[test]
fn production_profile_tls_tenant_listeners_provisioned_credentials() {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let root = tempfile::tempdir().expect("temp");
    kill_stray_daemons_for_cluster_root(root.path());
    let os_ports: Vec<u16> = (0..3).map(|_| free_port()).collect();
    let extras = [
        format!(
            "entrypoint opensearch {{ address 127.0.0.1; port {}; handler elasticsearch; tls {{\n    certificate \"{}\";\n    key \"{}\";\n  }}\n}}\n",
            os_ports[0],
            root.path().join("fabric-cert.pem").display(),
            root.path().join("fabric-key.pem").display(),
        ),
        format!(
            "entrypoint opensearch {{ address 127.0.0.1; port {}; handler elasticsearch; tls {{\n    certificate \"{}\";\n    key \"{}\";\n  }}\n}}\n",
            os_ports[1],
            root.path().join("fabric-cert.pem").display(),
            root.path().join("fabric-key.pem").display(),
        ),
        format!(
            "entrypoint opensearch {{ address 127.0.0.1; port {}; handler elasticsearch; tls {{\n    certificate \"{}\";\n    key \"{}\";\n  }}\n}}\n",
            os_ports[2],
            root.path().join("fabric-cert.pem").display(),
            root.path().join("fabric-key.pem").display(),
        ),
    ];
    let mut cluster = boot_three_with_tls_opts(&root, true, true, extras);
    let cert = root.path().join("fabric-cert.pem");
    let cert = cert.to_str().expect("cert path");
    cluster.create_committed_container("demo", "redis", "kv", &[0, 1, 2]);
    cluster.create_committed_container("demo", "obj", "object_collection", &[0, 1, 2]);
    let admin = cluster.admin(0);
    let token = cluster.admin_token().to_string();
    admin.provision_tenant_principal_via_admin("tlstenant", "tls-tenant-secret", "demo");
    let created = admin.post_with_bearer(
        "/v1/access-keys",
        &token,
        &serde_json::to_vec(&serde_json::json!({
            "login": "tlstenant",
            "namespace": "demo",
            "access_key_id": "AKIATLSTENANT",
            "secret": "tls-s3-secret",
        }))
        .expect("key json"),
    );
    assert!(
        (200..300).contains(&created.status),
        "provision TLS S3 key → {} {}",
        created.status,
        created.text()
    );
    let prom_key = admin.post_with_bearer(
        "/v1/access-keys",
        &token,
        &serde_json::to_vec(&serde_json::json!({
            "login": "tlstenant",
            "namespace": "demo",
            "access_key_id": "AKIATLSPROM",
            "secret": "tls-prom-secret",
        }))
        .expect("prom key json"),
    );
    assert!(
        (200..300).contains(&prom_key.status),
        "provision TLS Prometheus key → {} {}",
        prom_key.status,
        prom_key.text()
    );

    let redis = cluster.redis_addr(1);
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        match support::tls::redis_auth(redis, cert, "tlstenant", "tls-tenant-secret") {
            Ok(()) => break,
            Err(error) if Instant::now() > deadline => {
                cluster.panic_with_logs(&format!("TLS Redis provisioned AUTH failed: {error}"))
            }
            Err(_) => std::thread::sleep(Duration::from_millis(200)),
        }
    }
    support::tls::redis_set(
        redis,
        cert,
        "tlstenant",
        "tls-tenant-secret",
        "tls-tenant-key",
        "ok",
    )
    .unwrap_or_else(|error| cluster.panic_with_logs(&format!("TLS Redis SET failed: {error}")));
    let lab = support::tls::redis_auth(redis, cert, "demo", "demo");
    assert!(
        lab.is_err(),
        "lab demo/demo must be refused on TLS Redis: {lab:?}"
    );
    support::tls::plaintext_handshake_refused(
        redis,
        b"*2\r\n$4\r\nAUTH\r\n$9\r\ntlstenant\r\n",
    )
    .unwrap_or_else(|error| panic!("plaintext Redis against TLS listener: {error}"));

    let s3 = cluster.s3_addr(1);
    let put = support::tls::signed_s3_put(
        s3,
        cert,
        "obj",
        "tls-obj",
        b"tls-body",
        "AKIATLSTENANT",
        "tls-s3-secret",
    )
    .unwrap_or_else(|error| cluster.panic_with_logs(&format!("TLS S3 PUT failed: {error}")));
    assert!(
        (200..300).contains(&put.status),
        "provisioned TLS S3 PUT: {} {}",
        put.status,
        String::from_utf8_lossy(put.body())
    );
    let get = support::tls::signed_s3_get(s3, cert, "obj", "tls-obj", "AKIATLSTENANT", "tls-s3-secret")
        .expect("TLS S3 GET");
    assert_eq!(get.status, 200, "TLS S3 GET: {}", String::from_utf8_lossy(get.body()));
    assert_eq!(get.body(), b"tls-body");
    let lab_s3 = support::tls::signed_s3_put(s3, cert, "obj", "lab", b"x", "demo", "demo")
        .expect("lab TLS S3");
    assert!(
        lab_s3.status == 403 || lab_s3.status == 401,
        "lab S3 credentials must be refused on TLS: {}",
        lab_s3.status
    );

    let webdav = cluster.webdav_addr(1);
    let basic = {
        let raw = base64_basic("tlstenant", "tls-tenant-secret");
        format!("Authorization: Basic {raw}\r\n")
    };
    let wd_put = support::tls::http_roundtrip(
        webdav,
        cert,
        &format!(
            "PUT /obj/tls-wd HTTP/1.1\r\nHost: 127.0.0.1\r\n{basic}Content-Length: 4\r\nConnection: close\r\n\r\n"
        ),
        b"wdok",
    )
    .expect("TLS WebDAV PUT");
    assert!(
        (200..300).contains(&wd_put.status),
        "provisioned TLS WebDAV PUT: {} {}",
        wd_put.status,
        String::from_utf8_lossy(wd_put.body())
    );
    let lab_wd = support::tls::http_roundtrip(
        webdav,
        cert,
        "PUT /obj/lab-wd HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Basic ZGVtbzpkZW1v\r\nContent-Length: 1\r\nConnection: close\r\n\r\n",
        b"x",
    )
    .expect("lab TLS WebDAV");
    assert!(
        lab_wd.status == 401 || lab_wd.status == 403,
        "lab WebDAV must be refused on TLS: {}",
        lab_wd.status
    );

    let os_addr = std::net::SocketAddr::from(([127, 0, 0, 1], os_ports[1]));
    let os_ok = support::tls::http_roundtrip(
        os_addr,
        cert,
        &format!(
            "GET / HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Basic {}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            base64_basic("tlstenant", "tls-tenant-secret")
        ),
        b"",
    )
    .expect("TLS OpenSearch");
    assert_eq!(
        os_ok.status, 200,
        "provisioned TLS OpenSearch: {}",
        String::from_utf8_lossy(os_ok.body())
    );
    let os_lab = support::tls::http_roundtrip(
        os_addr,
        cert,
        "GET / HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Basic ZGVtbzpkZW1v\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        b"",
    )
    .expect("lab TLS OpenSearch");
    assert_eq!(os_lab.status, 401, "lab OpenSearch must be refused on TLS");

    let prom = cluster.prometheus_addr(1);
    let (prom_status, prom_body) = {
        let reply = support::tls::http_roundtrip(
            prom,
            cert,
            "POST /api/v1/write HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer AKIATLSPROM:tls-prom-secret\r\nContent-Type: application/x-protobuf\r\nContent-Encoding: snappy\r\nContent-Length: 1\r\nConnection: close\r\n\r\n",
            &[0u8],
        )
        .expect("TLS Prometheus write");
        (reply.status, String::from_utf8_lossy(reply.body()).into_owned())
    };
    assert_eq!(prom_status, 204, "provisioned TLS Prometheus write: {prom_body}");
    let anon = support::tls::http_roundtrip(
        prom,
        cert,
        "POST /api/v1/write HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/x-protobuf\r\nContent-Encoding: snappy\r\nContent-Length: 1\r\nConnection: close\r\n\r\n",
        &[0u8],
    )
    .expect("anon TLS Prometheus");
    assert_eq!(anon.status, 401, "unauthenticated TLS Prometheus must be refused");

    let disable = serde_json::json!({
        "login": "tlstenant",
        "password": "tls-tenant-secret",
        "namespace": "demo",
        "enabled": false,
    });
    let disabled = admin.post_with_bearer(
        "/v1/principals",
        &token,
        &serde_json::to_vec(&disable).expect("disable json"),
    );
    assert!(
        (200..300).contains(&disabled.status),
        "disable TLS principal → {} {}",
        disabled.status,
        disabled.text()
    );
    let after = support::tls::redis_auth(redis, cert, "tlstenant", "tls-tenant-secret");
    assert!(
        after.is_err(),
        "disabled principal must be refused on the next TLS Redis request: {after:?}"
    );
    let after_s3 = support::tls::signed_s3_get(
        s3,
        cert,
        "obj",
        "tls-obj",
        "AKIATLSTENANT",
        "tls-s3-secret",
    )
    .expect("disabled TLS S3");
    assert!(
        after_s3.status == 403 || after_s3.status == 401,
        "disabled principal must be refused on the next TLS S3 request: {}",
        after_s3.status
    );
}

fn assert_tls_production_profile(cluster: &Cluster, index: usize) {
    let conf = std::fs::read_to_string(
        cluster
            .data_dir(index)
            .parent()
            .expect("node root")
            .join("node.conf"),
    )
    .expect("read node.conf");
    assert!(
        conf.contains("production_profile on"),
        "TLS tenant matrix must run production_profile: {conf}"
    );
    assert!(
        !conf.contains("allow_plaintext_internode_lab_override"),
        "TLS tenant matrix must not enable the lab plaintext override"
    );
    assert!(
        conf.contains("tls {"),
        "tenant listeners must declare tls: {conf}"
    );
}

/// Client-to-tenant-listener TLS plus provisioned tenant authentication for
/// PostgreSQL SCRAM, Cassandra SASL, and MongoDB SCRAM. Internode TLS is also
/// on, but every assertion below speaks TLS to the tenant ports themselves.
#[test]
fn production_profile_tls_tenant_auth_pg_cassandra_mongodb() {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let root = tempfile::tempdir().expect("temp");
    kill_stray_daemons_for_cluster_root(root.path());
    let mut cluster = boot_three_with_tls_opts(
        &root,
        false,
        true,
        [String::new(), String::new(), String::new()],
    );
    assert_tls_production_profile(&cluster, 1);
    let cert = root.path().join("fabric-cert.pem");
    let cert = cert.to_str().expect("cert path");
    let admin = cluster.admin(0);
    let pg = cluster.postgresql_addr(1);
    let cql = cluster.cassandra_addr(1);
    let mongo = cluster.mongodb_addr(1);

    support::tls::connect_tls(pg, cert).expect("postgresql TLS handshake");
    support::tls::connect_untrusted(pg).expect("postgresql untrusted cert must fail");
    support::tls::plaintext_handshake_refused(pg, b"\0\0\0\x08\x04\xd2\x16\x2f")
        .expect("plaintext PostgreSQL client must fail on the TLS tenant port");
    support::tls::connect_tls(cql, cert).expect("cassandra TLS handshake");
    support::tls::connect_untrusted(cql).expect("cassandra untrusted cert must fail");
    support::tls::plaintext_handshake_refused(cql, &[0x04, 0x00, 0x00, 0x00, 0x05, 0, 0, 0, 0])
        .expect("plaintext Cassandra client must fail on the TLS tenant port");
    support::tls::connect_tls(mongo, cert).expect("mongodb TLS handshake");
    support::tls::connect_untrusted(mongo).expect("mongodb untrusted cert must fail");
    support::tls::plaintext_handshake_refused(mongo, &[16, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0xdd, 0x07, 0, 0])
        .expect("plaintext MongoDB client must fail on the TLS tenant port");

    assert!(
        support::postgresql::PgClient::connect_tls_as(pg, "tlspg", "tls-pg-secret", "demo", cert)
            .is_err(),
        "absent PostgreSQL principal must be refused over TLS"
    );
    assert!(
        support::cassandra::CqlClient::connect_tls_as(cql, "tlspg", "tls-pg-secret", None, cert)
            .is_err(),
        "absent Cassandra principal must be refused over TLS"
    );
    assert!(
        support::mongodb::authenticate_tls_result(
            mongo,
            support::mongodb::MongoCreds {
                login: "tlspg",
                password: "tls-pg-secret",
                auth_source: "demo",
            },
            cert,
        )
        .is_err(),
        "absent MongoDB principal must be refused over TLS"
    );

    admin.provision_tenant_principal_via_admin("tlspg", "tls-pg-secret", "demo");

    let mut pg_live =
        support::postgresql::PgClient::connect_tls_as(pg, "tlspg", "tls-pg-secret", "demo", cert)
            .unwrap_or_else(|error| {
                cluster.panic_with_logs(&format!("TLS PostgreSQL auth: {error}"))
            });
    let pg_ok = pg_live.query("SELECT 1").expect("TLS PostgreSQL query");
    assert!(pg_ok.error.is_none(), "TLS PostgreSQL query: {}", pg_ok.error_text());
    assert!(
        support::postgresql::PgClient::connect_tls_as(pg, "tlspg", "wrong", "demo", cert).is_err(),
        "invalid PostgreSQL password must be refused over TLS"
    );
    assert!(
        support::postgresql::PgClient::connect_tls_as(pg, "demo", "demo", "demo", cert).is_err(),
        "lab PostgreSQL login must be refused over TLS"
    );

    let mut cql_live =
        support::cassandra::CqlClient::connect_tls_as(cql, "tlspg", "tls-pg-secret", None, cert)
            .unwrap_or_else(|error| {
                cluster.panic_with_logs(&format!("TLS Cassandra auth: {error}"))
            });
    assert!(
        support::cassandra::CqlClient::connect_tls_as(cql, "tlspg", "wrong", None, cert).is_err(),
        "invalid Cassandra password must be refused over TLS"
    );
    assert!(
        support::cassandra::CqlClient::connect_tls_as(cql, "cassandra", "cassandra", None, cert)
            .is_err(),
        "lab Cassandra login must be refused over TLS"
    );

    let mut mongo_live = support::mongodb::authenticate_tls_session(
        mongo,
        support::mongodb::MongoCreds {
            login: "tlspg",
            password: "tls-pg-secret",
            auth_source: "demo",
        },
        cert,
    )
    .unwrap_or_else(|error| cluster.panic_with_logs(&format!("TLS MongoDB auth: {error}")));
    let mongo_ping = support::mongodb::mongo_tls_ping(&mut mongo_live, "demo")
        .unwrap_or_else(|error| cluster.panic_with_logs(&format!("TLS MongoDB ping: {error}")));
    assert_eq!(mongo_ping.get_f64("ok").unwrap_or(0.0), 1.0, "{mongo_ping:?}");
    assert!(
        support::mongodb::authenticate_tls_result(
            mongo,
            support::mongodb::MongoCreds {
                login: "tlspg",
                password: "wrong",
                auth_source: "demo",
            },
            cert,
        )
        .is_err(),
        "invalid MongoDB password must be refused over TLS"
    );
    assert!(
        support::mongodb::authenticate_tls_result(
            mongo,
            support::mongodb::MongoCreds {
                login: "demo",
                password: "demo",
                auth_source: "demo",
            },
            cert,
        )
        .is_err(),
        "lab MongoDB login must be refused over TLS"
    );

    let disable = serde_json::json!({
        "login": "tlspg",
        "password": "tls-pg-secret",
        "namespace": "demo",
        "enabled": false,
    });
    let disabled = admin.post_with_bearer(
        "/v1/principals",
        cluster.admin_token(),
        &serde_json::to_vec(&disable).expect("disable json"),
    );
    assert!(
        (200..300).contains(&disabled.status),
        "disable TLS principal → {} {}",
        disabled.status,
        disabled.text()
    );
    let pg_after = pg_live.query("SELECT 1");
    assert!(
        pg_after.is_err() || pg_after.as_ref().ok().is_some_and(|result| result.error.is_some()),
        "disabled principal must be refused on the next TLS PostgreSQL command"
    );
    assert!(
        cql_live.query("SELECT now() FROM system.local", 1).is_err(),
        "disabled principal must be refused on the next TLS Cassandra command"
    );
    assert!(
        support::postgresql::PgClient::connect_tls_as(pg, "tlspg", "tls-pg-secret", "demo", cert)
            .is_err(),
        "disabled principal must be refused on the next TLS PostgreSQL login"
    );
    assert!(
        support::cassandra::CqlClient::connect_tls_as(cql, "tlspg", "tls-pg-secret", None, cert)
            .is_err(),
        "disabled principal must be refused on the next TLS Cassandra login"
    );
    assert!(
        support::mongodb::authenticate_tls_result(
            mongo,
            support::mongodb::MongoCreds {
                login: "tlspg",
                password: "tls-pg-secret",
                auth_source: "demo",
            },
            cert,
        )
        .is_err(),
        "disabled principal must be refused on the next TLS MongoDB login"
    );
    let mongo_after = support::mongodb::mongo_tls_ping(&mut mongo_live, "demo");
    assert!(
        mongo_after.is_err()
            || mongo_after
                .as_ref()
                .ok()
                .is_some_and(|reply| reply.get_f64("ok").unwrap_or(0.0) != 1.0),
        "disabled principal must be refused on the next TLS MongoDB command: {mongo_after:?}"
    );

    cluster.restart(1);
    cluster.wait_ready(1);
    admin.provision_tenant_principal_via_admin("tlsrestart", "tls-restart-secret", "demo");
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let pg_ready = support::postgresql::PgClient::connect_tls_as(
            cluster.postgresql_addr(1),
            "tlsrestart",
            "tls-restart-secret",
            "demo",
            cert,
        )
        .is_ok();
        let cql_ready = support::cassandra::CqlClient::connect_tls_as(
            cluster.cassandra_addr(1),
            "tlsrestart",
            "tls-restart-secret",
            None,
            cert,
        )
        .is_ok();
        let mongo_ready = support::mongodb::authenticate_tls_result(
            cluster.mongodb_addr(1),
            support::mongodb::MongoCreds {
                login: "tlsrestart",
                password: "tls-restart-secret",
                auth_source: "demo",
            },
            cert,
        )
        .is_ok();
        if pg_ready && cql_ready && mongo_ready {
            break;
        }
        if Instant::now() > deadline {
            cluster.panic_with_logs(&format!(
                "TLS tenant auth after follower restart: pg={pg_ready} cql={cql_ready} mongo={mongo_ready}"
            ));
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

#[cfg(feature = "clickhouse")]
#[test]
fn production_profile_tls_tenant_auth_clickhouse() {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let root = tempfile::tempdir().expect("temp");
    kill_stray_daemons_for_cluster_root(root.path());
    let ports: Vec<(u16, u16)> = (0..3)
        .map(|_| (free_port(), free_port()))
        .collect();
    let extras = std::array::from_fn(|index| {
        let (native, http) = ports[index];
        format!(
            "entrypoint clickhouse {{ address 127.0.0.1; port {native}; handler clickhouse; tls {{\n    certificate \"{}\";\n    key \"{}\";\n  }}\n}}\n\
             entrypoint clickhouse-http {{ address 127.0.0.1; port {http}; handler clickhouse-http; tls {{\n    certificate \"{}\";\n    key \"{}\";\n  }}\n}}\n",
            root.path().join("fabric-cert.pem").display(),
            root.path().join("fabric-key.pem").display(),
            root.path().join("fabric-cert.pem").display(),
            root.path().join("fabric-key.pem").display(),
        )
    });
    let mut cluster = boot_three_with_tls_opts(&root, false, true, extras);
    assert_tls_production_profile(&cluster, 1);
    let cert = root.path().join("fabric-cert.pem");
    let cert = cert.to_str().expect("cert path");
    let admin = cluster.admin(0);
    let native = std::net::SocketAddr::from(([127, 0, 0, 1], ports[1].0));
    let http = std::net::SocketAddr::from(([127, 0, 0, 1], ports[1].1));
    support::tls::connect_tls(native, cert).expect("clickhouse native TLS handshake");
    support::tls::connect_untrusted(native).expect("clickhouse native untrusted cert must fail");
    support::tls::plaintext_handshake_refused(native, b"click")
        .expect("plaintext ClickHouse native client must fail on the TLS tenant port");
    support::tls::connect_tls(http, cert).expect("clickhouse http TLS handshake");
    support::tls::connect_untrusted(http).expect("clickhouse http untrusted cert must fail");
    support::tls::plaintext_handshake_refused(
        http,
        b"POST /?database=demo HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 8\r\n\r\nSELECT 1",
    )
    .expect("plaintext ClickHouse HTTP client must fail on the TLS tenant port");

    let absent = clickhouse_native_hello_tls(native, cert, "demo", "tlsch", "tls-ch-secret")
        .expect("absent native hello");
    assert_ne!(
        absent.first(),
        Some(&0),
        "absent native principal must not receive a server hello"
    );
    let absent_http = support::tls::http_roundtrip(
        http,
        cert,
        "POST /?database=demo HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 8\r\nConnection: close\r\n\r\n",
        b"SELECT 1",
    )
    .expect("absent ClickHouse HTTP TLS");
    assert!(
        absent_http.status == 401 || absent_http.status == 403,
        "absent ClickHouse HTTP principal must be refused over TLS: {}",
        absent_http.status
    );

    admin.provision_tenant_principal_via_admin("tlsch", "tls-ch-secret", "demo");
    let mut native_live = clickhouse_native_open_tls(native, cert, "demo", "tlsch", "tls-ch-secret")
        .expect("TLS ClickHouse native hello");
    let hello = clickhouse_native_read(&mut native_live).expect("native hello reply");
    assert_eq!(hello.first(), Some(&0), "provisioned native Hello must succeed: {hello:?}");
    let bad = clickhouse_native_hello_tls(native, cert, "demo", "tlsch", "wrong")
        .expect("bad native hello");
    assert_eq!(bad.first(), Some(&2), "invalid native password must be refused");
    let lab = clickhouse_native_hello_tls(native, cert, "demo", "demo", "demo")
        .expect("lab native hello");
    assert_ne!(lab.first(), Some(&0), "lab native login must be refused over TLS");

    let basic = format!("Basic {}", base64_basic("tlsch", "tls-ch-secret"));
    let empty = support::tls::http_roundtrip(
        http,
        cert,
        "POST /?database=demo&user=tlsch&password= HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 8\r\nConnection: close\r\n\r\n",
        b"SELECT 1",
    )
    .expect("empty password ClickHouse HTTP TLS");
    assert_eq!(
        empty.status, 401,
        "empty ClickHouse HTTP password must be refused over TLS: {}",
        empty.status
    );
    let deadline = Instant::now() + Duration::from_secs(30);
    let ok = loop {
        match support::tls::http_roundtrip(
            http,
            cert,
            &format!(
                "POST /?database=demo HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: {basic}\r\nContent-Length: 8\r\nConnection: close\r\n\r\n"
            ),
            b"SELECT 1",
        ) {
            Ok(reply) if reply.status == 200 => break reply,
            Ok(reply) if Instant::now() > deadline => cluster.panic_with_logs(&format!(
                "provisioned ClickHouse HTTP over TLS: {} {}",
                reply.status,
                String::from_utf8_lossy(reply.body())
            )),
            Err(error) if Instant::now() > deadline => {
                cluster.panic_with_logs(&format!("TLS ClickHouse HTTP: {error}"))
            }
            _ => std::thread::sleep(Duration::from_millis(200)),
        }
    };
    assert_eq!(
        ok.status,
        200,
        "provisioned ClickHouse HTTP over TLS: {}",
        String::from_utf8_lossy(ok.body())
    );
    let bad_http = support::tls::http_roundtrip(
        http,
        cert,
        &format!(
            "POST /?database=demo HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Basic {}\r\nContent-Length: 8\r\nConnection: close\r\n\r\n",
            base64_basic("tlsch", "wrong")
        ),
        b"SELECT 1",
    )
    .expect("invalid ClickHouse HTTP TLS");
    assert!(
        bad_http.status == 401 || bad_http.status == 403,
        "invalid ClickHouse HTTP password must be refused over TLS: {}",
        bad_http.status
    );
    let denied = support::tls::http_roundtrip(
        http,
        cert,
        "POST /?database=demo HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Basic ZGVtbzpkZW1v\r\nContent-Length: 8\r\nConnection: close\r\n\r\n",
        b"SELECT 1",
    )
    .expect("lab ClickHouse HTTP TLS");
    assert!(
        denied.status == 401 || denied.status == 403,
        "lab ClickHouse HTTP must be refused over TLS: {}",
        denied.status
    );

    let disable = serde_json::json!({
        "login": "tlsch",
        "password": "tls-ch-secret",
        "namespace": "demo",
        "enabled": false,
    });
    let disabled = admin.post_with_bearer(
        "/v1/principals",
        cluster.admin_token(),
        &serde_json::to_vec(&disable).expect("disable json"),
    );
    assert!((200..300).contains(&disabled.status), "disable ClickHouse principal");
    let after = clickhouse_native_hello_tls(native, cert, "demo", "tlsch", "tls-ch-secret")
        .expect("disabled native hello");
    assert_ne!(after.first(), Some(&0), "disabled native principal must not receive a server hello");
    let ping_after = clickhouse_native_ping(&mut native_live);
    assert!(
        ping_after.is_err() || ping_after.as_ref().ok().and_then(|reply| reply.first().copied()) != Some(4),
        "disabled native principal must be refused on the next Ping: {ping_after:?}"
    );
    let after_http = support::tls::http_roundtrip(
        http,
        cert,
        &format!(
            "POST /?database=demo HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: {basic}\r\nContent-Length: 8\r\nConnection: close\r\n\r\n"
        ),
        b"SELECT 1",
    )
    .expect("disabled ClickHouse HTTP TLS");
    assert!(
        after_http.status == 401 || after_http.status == 403,
        "disabled ClickHouse HTTP principal must be refused on the next request: {}",
        after_http.status
    );

    cluster.restart(1);
    cluster.wait_ready(1);
    admin.provision_tenant_principal_via_admin("tlschrestart", "tls-ch-restart", "demo");
    let restart_basic = format!("Basic {}", base64_basic("tlschrestart", "tls-ch-restart"));
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let native_addr = std::net::SocketAddr::from(([127, 0, 0, 1], ports[1].0));
        let http_addr = std::net::SocketAddr::from(([127, 0, 0, 1], ports[1].1));
        let native_ok = clickhouse_native_hello_tls(
            native_addr,
            cert,
            "demo",
            "tlschrestart",
            "tls-ch-restart",
        )
        .ok()
        .and_then(|hello| hello.first().copied())
            == Some(0);
        let http_ok = support::tls::http_roundtrip(
            http_addr,
            cert,
            &format!(
                "POST /?database=demo HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: {restart_basic}\r\nContent-Length: 8\r\nConnection: close\r\n\r\n"
            ),
            b"SELECT 1",
        )
        .ok()
        .is_some_and(|reply| reply.status == 200);
        if native_ok && http_ok {
            break;
        }
        if Instant::now() > deadline {
            cluster.panic_with_logs(&format!(
                "TLS ClickHouse auth after follower restart: native={native_ok} http={http_ok}"
            ));
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

#[cfg(feature = "clickhouse")]
fn clickhouse_native_hello_tls(
    addr: std::net::SocketAddr,
    ca_pem: &str,
    database: &str,
    user: &str,
    password: &str,
) -> std::io::Result<Vec<u8>> {
    use std::io::{Read, Write};
    fn write_var_uint(out: &mut Vec<u8>, mut value: u64) {
        loop {
            let byte = (value & 0x7f) as u8;
            value >>= 7;
            if value == 0 {
                out.push(byte);
                return;
            }
            out.push(byte | 0x80);
        }
    }
    fn write_string(out: &mut Vec<u8>, value: &str) {
        write_var_uint(out, value.len() as u64);
        out.extend_from_slice(value.as_bytes());
    }
    let mut hello = Vec::new();
    write_var_uint(&mut hello, 0);
    write_string(&mut hello, "click");
    for version in [24u64, 8, 54460] {
        write_var_uint(&mut hello, version);
    }
    write_var_uint(&mut hello, 1);
    write_string(&mut hello, database);
    write_string(&mut hello, user);
    write_string(&mut hello, password);
    let mut stream = support::tls::connect(addr, ca_pem).map_err(std::io::Error::other)?;
    stream.write_all(&hello)?;
    stream.flush()?;
    let mut buf = [0u8; 512];
    let n = stream.read(&mut buf)?;
    Ok(buf[..n].to_vec())
}

#[cfg(feature = "clickhouse")]
fn clickhouse_native_open_tls(
    addr: std::net::SocketAddr,
    ca_pem: &str,
    database: &str,
    user: &str,
    password: &str,
) -> std::io::Result<support::tls::TlsClientStream> {
    fn write_var_uint(out: &mut Vec<u8>, mut value: u64) {
        loop {
            let byte = (value & 0x7f) as u8;
            value >>= 7;
            if value == 0 {
                out.push(byte);
                return;
            }
            out.push(byte | 0x80);
        }
    }
    fn write_string(out: &mut Vec<u8>, value: &str) {
        write_var_uint(out, value.len() as u64);
        out.extend_from_slice(value.as_bytes());
    }
    let mut hello = Vec::new();
    write_var_uint(&mut hello, 0);
    write_string(&mut hello, "click");
    for version in [24u64, 8, 54460] {
        write_var_uint(&mut hello, version);
    }
    write_var_uint(&mut hello, 1);
    write_string(&mut hello, database);
    write_string(&mut hello, user);
    write_string(&mut hello, password);
    let mut stream = support::tls::connect(addr, ca_pem).map_err(std::io::Error::other)?;
    stream.write_all(&hello)?;
    stream.flush()?;
    Ok(stream)
}

#[cfg(feature = "clickhouse")]
fn clickhouse_native_read(
    stream: &mut support::tls::TlsClientStream,
) -> std::io::Result<Vec<u8>> {
    let mut buf = [0u8; 512];
    let n = stream.read(&mut buf)?;
    Ok(buf[..n].to_vec())
}

#[cfg(feature = "clickhouse")]
fn clickhouse_native_ping(
    stream: &mut support::tls::TlsClientStream,
) -> std::io::Result<Vec<u8>> {
    stream.write_all(&[4])?;
    stream.flush()?;
    clickhouse_native_read(stream)
}

fn base64_basic(user: &str, password: &str) -> String {
    const TABLE: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let raw = format!("{user}:{password}");
    let bytes = raw.as_bytes();
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 63) as usize] as char);
        out.push(TABLE[((triple >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((triple >> 6) & 63) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(triple & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

fn decode_hex(text: &str) -> Option<Vec<u8>> {
    if text.len() % 2 != 0 {
        return None;
    }
    let mut out = Vec::with_capacity(text.len() / 2);
    for pair in text.as_bytes().chunks(2) {
        let hi = (pair[0] as char).to_digit(16)?;
        let lo = (pair[1] as char).to_digit(16)?;
        out.push(((hi << 4) | lo) as u8);
    }
    Some(out)
}
