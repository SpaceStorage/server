//! `031` credentials and durable identity process tests.
#![cfg(unix)]

#[path = "support/mod.rs"]
mod support;

use support::cluster::{
    lab_transport_for_production_profile, Cluster, NodePlan, ProtocolLimitLabOptions,
    TransportLabOptions,
};
use spacestorage_handler_mongodb::bson::{doc, Bson};

static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());
use support::redis;

fn boot_three_production(root: &tempfile::TempDir) -> Cluster {
    boot_three_production_with_extras(root, [String::new(), String::new(), String::new()])
}

fn boot_three_production_with_extras(
    root: &tempfile::TempDir,
    extras: [String; 3],
) -> Cluster {
    let mut cluster = Cluster::create(root.path());
    let plans = vec![
        NodePlan {
            name: "cred-a".into(),
            az: "a".into(),
            bootstrap: true,
            seed: None,
            join_token: None,
            production_profile: true,
            transport: lab_transport_for_production_profile(true),
            limit_lab: support::cluster::ProtocolLimitLabOptions {
                extra_entrypoints: extras[0].clone(),
                ..support::cluster::ProtocolLimitLabOptions::default()
            },
        },
        NodePlan {
            name: "cred-b".into(),
            az: "b".into(),
            bootstrap: false,
            seed: Some("cred-a".into()),
            join_token: None,
            production_profile: true,
            transport: lab_transport_for_production_profile(true),
            limit_lab: support::cluster::ProtocolLimitLabOptions {
                extra_entrypoints: extras[1].clone(),
                ..support::cluster::ProtocolLimitLabOptions::default()
            },
        },
        NodePlan {
            name: "cred-c".into(),
            az: "c".into(),
            bootstrap: false,
            seed: Some("cred-a".into()),
            join_token: None,
            production_profile: true,
            transport: lab_transport_for_production_profile(true),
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
    let roster = admin.membership();
    let members = support::cluster::roster_members(&roster);
    let id = |name: &str| -> String {
        members
            .iter()
            .find(|(node_name, _, _)| node_name == name)
            .map(|(_, node_id, _)| node_id.clone())
            .unwrap_or_else(|| panic!("{name} missing from {members:?}"))
    };
    admin.admit_member(
        &id("cred-b"),
        "cred-b",
        &cluster.internode_address(cluster.index_of("cred-b")),
        &cluster.replication_address(cluster.index_of("cred-b")),
        "lab",
    );
    admin.admit_member(
        &id("cred-c"),
        "cred-c",
        &cluster.internode_address(cluster.index_of("cred-c")),
        &cluster.replication_address(cluster.index_of("cred-c")),
        "lab",
    );
    admin.set_voters(&[id("cred-a"), id("cred-b"), id("cred-c")]);
    for index in 1..3 {
        cluster.wait_ready(index);
    }
    cluster.create_committed_container("demo", "redis", "kv", &[0, 1, 2]);
    cluster.create_committed_container("demo", "obj", "object_collection", &[0, 1, 2]);
    cluster
}

#[test]
fn production_profile_provisions_redis_survivor_after_leader_kill() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let root = tempfile::tempdir().expect("temp root");
    let mut cluster = boot_three_production(&root);
    let leader = 0usize;
    let survivor = 2usize;
    let admin = cluster.admin(leader);

    for index in 0..3 {
        let err = redis::auth_only(cluster.redis_addr(index), "demo", "demo")
            .unwrap_err();
        assert!(
            err.contains("WRONGPASS") || err.contains("invalid"),
            "lab login must fail on node {index}: {err}"
        );
    }

    admin.provision_tenant_principal_via_admin("tenantredis", "s3cret-redis", "demo");
    cluster.sigkill(leader);
    cluster.wait_ready(survivor);

    redis::wait_auth_only(
        cluster.redis_addr(survivor),
        "tenantredis",
        "s3cret-redis",
        std::time::Duration::from_secs(30),
    )
    .expect("provisioned AUTH on survivor after leader SIGKILL");
    redis::set_with_user(
        cluster.redis_addr(survivor),
        "tenantredis",
        "s3cret-redis",
        "cred-survivor-key",
        "ok",
    )
    .expect("SET after survivor auth");
}

#[test]
fn production_profile_s3_or_webdav_unprovisioned_namespace_refused() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let root = tempfile::tempdir().expect("temp root");
    let mut cluster = boot_three_production(&root);
    let leader = 0usize;
    let survivor = 2usize;
    let admin = cluster.admin(leader);

    admin.provision_tenant_principal_via_admin("tenantwd", "s3cret-wd", "demo");
    // Registered namespace with a projected access key but no enabled tenant
    // principal: S3 must refuse before any data path. Provision a principal
    // bound to `other`, create its key, then disable the principal so the
    // namespace has zero enabled tenant principals while the key remains.
    admin.op(&serde_json::json!({"op": "namespace_create", "name": "other"}));
    admin.provision_tenant_principal_via_admin("tenantother", "s3cret-other", "other");
    let token = cluster.admin_token().to_string();
    let unprovisioned_key = serde_json::json!({
        "login": "tenantother",
        "namespace": "other",
        "access_key_id": "AKIA031UNPROV",
        "secret": "s3-unprov-secret",
    });
    let created = admin.post_with_bearer(
        "/v1/access-keys",
        &token,
        &serde_json::to_vec(&unprovisioned_key).unwrap(),
    );
    assert!(
        (200..300).contains(&created.status),
        "create unprovisioned-namespace key → {} {}",
        created.status,
        created.text()
    );
    let disable = admin.post_with_bearer(
        "/v1/principals",
        &token,
        &serde_json::to_vec(&serde_json::json!({
            "login": "tenantother",
            "password": "s3cret-other",
            "namespace": "other",
            "enabled": false,
        }))
        .unwrap(),
    );
    assert!(
        (200..300).contains(&disable.status),
        "disable other-namespace principal → {} {}",
        disable.status,
        disable.text()
    );
    cluster.sigkill(leader);
    cluster.wait_ready(survivor);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let ok = loop {
        match support::webdav::basic_put_provisioned(
            cluster.webdav_addr(survivor),
            "tenantwd",
            "s3cret-wd",
            "obj/cred-wd",
            b"ok",
        ) {
            Ok(resp) if (200..300).contains(&resp.status) => break resp,
            Ok(resp) => {
                if std::time::Instant::now() > deadline {
                    panic!(
                        "provisioned webdav not ready: status {}",
                        resp.status
                    );
                }
                std::thread::sleep(std::time::Duration::from_millis(200));
            }
            Err(err) => {
                if std::time::Instant::now() > deadline {
                    panic!("provisioned webdav not ready: {err}");
                }
                std::thread::sleep(std::time::Duration::from_millis(200));
            }
        }
    };
    assert!(
        (200..300).contains(&ok.status),
        "provisioned namespace succeeds: {}",
        ok.status
    );

    // Production WebDAV refuses the lab `demo`/`demo` credential outright.
    let lab = support::webdav::basic_put_provisioned(
        cluster.webdav_addr(survivor),
        "demo",
        "demo",
        "obj/cred-wd-lab",
        b"no",
    )
    .expect("lab webdav request");
    assert_eq!(
        lab.status, 401,
        "production WebDAV must refuse lab demo/demo: {}",
        lab.status
    );

    // S3 leg: the key is valid and bound to a registered namespace, but that
    // namespace has no provisioned tenant principal, so data access is denied.
    let s3_deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        match support::s3::signed_get_object(
            cluster.s3_addr(survivor),
            "obj",
            "cred-s3-unprov",
            "AKIA031UNPROV",
            "s3-unprov-secret",
        ) {
            Ok(resp) if resp.status == 403 => {
                let body = String::from_utf8_lossy(resp.body()).into_owned();
                assert!(
                    body.contains("no provisioned tenant principal")
                        || body.contains("principal disabled"),
                    "unprovisioned or disabled namespace refusal names the cause: {body}"
                );
                break;
            }
            Ok(resp) if std::time::Instant::now() > s3_deadline => {
                panic!(
                    "unprovisioned namespace must be refused: {} {}",
                    resp.status,
                    String::from_utf8_lossy(resp.body())
                )
            }
            Err(err) if std::time::Instant::now() > s3_deadline => {
                panic!("S3 unprovisioned namespace check failed: {err}")
            }
            _ => std::thread::sleep(std::time::Duration::from_millis(200)),
        }
    }
}

#[test]
fn durable_identity_restart_logout_revocation() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let root = tempfile::tempdir().expect("temp root");
    let mut cluster = boot_three_production(&root);
    let leader = 0usize;
    let peer = 1usize;
    let survivor = 2usize;
    cluster.admin(leader).provision_tenant_principal_via_admin("tenantdur", "s3cret-dur", "demo");
    cluster.sigkill(leader);
    cluster.wait_ready(survivor);
    redis::wait_auth_only(
        cluster.redis_addr(survivor),
        "tenantdur",
        "s3cret-dur",
        std::time::Duration::from_secs(30),
    )
    .expect("provisioned on survivor after leader loss");

    cluster.restart(survivor);
    cluster.wait_ready(survivor);
    redis::auth_only(cluster.redis_addr(survivor), "tenantdur", "s3cret-dur")
        .expect("provisioned after process restart");

    let body = serde_json::json!({
        "login": "tenantdur",
        "password": "unused",
        "namespace": "demo",
        "enabled": false,
    });
    let raw = serde_json::to_vec(&body).expect("json");
    let disable_timeout = std::time::Duration::from_secs(5);
    let disable_deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let mut disable = None;
    while disable.is_none() && std::time::Instant::now() < disable_deadline {
        for index in [peer, survivor] {
            let reply = cluster
                .admin(index)
                .try_post("/v1/principals", &raw, disable_timeout)
                .expect("disable principal post");
            if (200..300).contains(&reply.status) {
                disable = Some(reply);
                break;
            }
            if reply.status != 409 {
                panic!(
                    "disable principal → {} {}",
                    reply.status,
                    reply.text()
                );
            }
        }
        if disable.is_none() {
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
    }
    let disable = disable.expect("disable principal: no raft leader accepted op within 30s");
    assert!(
        (200..300).contains(&disable.status),
        "disable principal → {} {}",
        disable.status,
        disable.text()
    );
    cluster.wait_ready(survivor);
    let err = redis::auth_only(cluster.redis_addr(survivor), "tenantdur", "s3cret-dur")
        .unwrap_err();
    assert!(
        err.contains("WRONGPASS") || err.contains("invalid"),
        "disabled principal refused: {err}"
    );

    let (cookie, csrf) = cluster.admin(survivor).login_session_with_csrf();
    let session = cookie.clone();
    assert!(
        session.starts_with("ss1.") || !session.is_empty(),
        "session cookie minted"
    );
    let ok = cluster
        .admin(peer)
        .get_with_bearer("/v1/auth/session", &session);
    assert!(
        (200..300).contains(&ok.status),
        "peer accepts session before logout: {} {}",
        ok.status,
        ok.text()
    );

    let logout_deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let mut logout = None;
    while logout.is_none() && std::time::Instant::now() < logout_deadline {
        for index in [survivor, peer] {
            let reply = cluster.admin(index).logout_session_cookie(&cookie, &csrf);
            if reply.status == 204 {
                logout = Some(reply);
                break;
            }
            if reply.status != 409 {
                panic!("logout → {} {}", reply.status, reply.text());
            }
        }
        if logout.is_none() {
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
    }
    let logout = logout.expect("logout on raft leader within 30s");
    assert_eq!(logout.status, 204);

    cluster.wait_ready(peer);
    let refused = cluster
        .admin(peer)
        .get_with_bearer("/v1/auth/session", &session);
    assert_eq!(
        refused.status, 401,
        "peer must refuse revoked session: {} {}",
        refused.status,
        refused.text()
    );
}
#[test]
fn production_profile_postgresql_provisioned_scram_and_refusals() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let root = tempfile::tempdir().expect("temp root");
    let mut cluster = boot_three_production(&root);
    let leader = 0usize;
    let survivor = 2usize;
    let admin = cluster.admin(leader);

    for index in 0..3 {
        let err = support::postgresql::query_as(
            cluster.postgresql_addr(index),
            "demo",
            "demo",
            "demo",
            "SELECT 1",
        )
        .expect_err("lab demo/demo login must be refused in production");
        assert!(
            err.contains("28P01") || err.to_ascii_lowercase().contains("password")
                || err.to_ascii_lowercase().contains("unknown"),
            "lab login must fail on node {index}: {err}"
        );
    }

    admin.provision_tenant_principal_via_admin("tenantpg", "s3cret-pg", "demo");
    cluster.sigkill(leader);
    cluster.wait_ready(survivor);

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        match support::postgresql::query_as(
            cluster.postgresql_addr(survivor),
            "tenantpg",
            "s3cret-pg",
            "demo",
            "SELECT 1",
        ) {
            Ok(result) if result.error.is_none() => break,
            Ok(result) => {
                if std::time::Instant::now() > deadline {
                    panic!("provisioned SCRAM login failed on survivor: {}", result.error_text());
                }
            }
            Err(err) => {
                if std::time::Instant::now() > deadline {
                    panic!("provisioned SCRAM login failed on survivor: {err}");
                }
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }

    let refused = support::postgresql::query_as(
        cluster.postgresql_addr(survivor),
        "tenantpg",
        "s3cret-pg",
        "other-ns",
        "SELECT 1",
    )
    .expect_err("bound principal must be refused on another namespace database");
    assert!(
        refused.contains("42501") || refused.contains("AccessDenied") || refused.contains("unprovisioned"),
        "one-namespace refusal on survivor: {refused}"
    );
}

#[test]
fn production_profile_cassandra_provisioned_and_lab_refused() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let root = tempfile::tempdir().expect("temp root");
    let mut cluster = boot_three_production(&root);
    let leader = 0usize;
    let survivor = 2usize;
    let admin = cluster.admin(leader);

    for index in 0..3 {
        for (user, pass) in [("demo", "demo"), ("cassandra", "cassandra")] {
            let err = support::cassandra::CqlClient::connect_as(
                cluster.cassandra_addr(index),
                user,
                pass,
                None,
            )
            .err()
            .unwrap_or_else(|| panic!("lab login {user}/{pass} must fail on node {index}"));
            assert!(
                err.contains("credentials") || err.contains("Provided") || err.contains("incorrect"),
                "lab login {user}/{pass} refused on node {index}: {err}"
            );
        }
    }

    admin.provision_tenant_principal_via_admin("tenantcass", "s3cret-cass", "demo");
    admin.op(&serde_json::json!({"op": "namespace_create", "name": "adminns"}));
    admin.provision_tenant_principal_via_admin("admin", "s3cret-tenant-admin", "adminns");
    cluster.sigkill(leader);
    cluster.wait_ready(survivor);

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let mut provisioned = None;
    while std::time::Instant::now() < deadline {
        match support::cassandra::CqlClient::connect_as(
            cluster.cassandra_addr(survivor),
            "tenantcass",
            "s3cret-cass",
            Some("demo"),
        ) {
            Ok(client) => {
                provisioned = Some(client);
                break;
            }
            Err(_) => std::thread::sleep(std::time::Duration::from_millis(200)),
        }
    }
    let mut provisioned = provisioned.expect("provisioned CQL login on survivor");

    let use_err = provisioned
        .query("USE other_ns", 1)
        .expect_err("bound principal must be refused another keyspace");
    assert!(
        use_err.contains("AccessDenied") || use_err.contains("NamespaceNotFound"),
        "one-namespace refusal on survivor: {use_err}"
    );

    let ddl_err = provisioned
        .query(
            "CREATE KEYSPACE evil WITH replication = {'class': 'SimpleStrategy', 'replication_factor': 1}",
            1,
        )
        .expect_err("tenant must not create keyspaces");
    assert!(
        ddl_err.contains("NotClusterAdmin") || ddl_err.contains("no permission"),
        "tenant keyspace DDL refusal: {ddl_err}"
    );
    let cross_err = provisioned
        .query("SELECT * FROM other_ns.t", 1)
        .expect_err("bound principal must not address another keyspace explicitly");
    assert!(
        cross_err.contains("AccessDenied") || cross_err.contains("no permission"),
        "explicit other-keyspace refusal: {cross_err}"
    );

    // A tenant whose login is literally `admin` is still not cluster admin.
    let mut named_admin = None;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while std::time::Instant::now() < deadline {
        match support::cassandra::CqlClient::connect_as(
            cluster.cassandra_addr(survivor),
            "admin",
            "s3cret-tenant-admin",
            Some("adminns"),
        ) {
            Ok(client) => {
                named_admin = Some(client);
                break;
            }
            Err(_) => std::thread::sleep(std::time::Duration::from_millis(200)),
        }
    }
    let mut named_admin = named_admin.expect("tenant login named admin connects");
    let named_admin_err = named_admin
        .query(
            "CREATE KEYSPACE evil2 WITH replication = {'class': 'SimpleStrategy', 'replication_factor': 1}",
            1,
        )
        .expect_err("tenant named admin must not create keyspaces");
    assert!(
        named_admin_err.contains("NotClusterAdmin") || named_admin_err.contains("no permission"),
        "tenant named admin keyspace DDL refusal: {named_admin_err}"
    );
    let named_admin_use = named_admin
        .query("USE other_ns", 1)
        .expect_err("tenant named admin must not switch keyspace");
    assert!(
        named_admin_use.contains("AccessDenied") || named_admin_use.contains("NamespaceNotFound"),
        "tenant named admin USE refusal: {named_admin_use}"
    );

    let refusal = support::cassandra::CqlClient::connect_as(
        cluster.cassandra_addr(survivor),
        "tenantcass",
        "s3cret-cass",
        Some("other_ns"),
    )
    .err()
    .expect("unprovisioned namespace must be refused at auth");
    assert!(
        refusal.contains("AccessDenied") || refusal.contains("NamespaceNotFound"),
        "unprovisioned namespace refusal: {refusal}"
    );
}

#[test]
fn admin_identity_and_access_key_routes_crud_authz_and_follower_not_leader() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let root = tempfile::tempdir().expect("temp root");
    let mut cluster = boot_three_production(&root);
    let leader = 0usize;
    let admin = cluster.admin(leader);
    let token = cluster.admin_token().to_string();
    admin.provision_tenant_principal_via_admin("tenantkeys", "s3cret-keys", "demo");

    // Create + list.
    let create_body = serde_json::json!({
        "login": "tenantkeys",
        "namespace": "demo",
        "access_key_id": "AKIAT103CREATE",
        "secret": "secret-one",
        "grants": 0x000c,
    });
    let created = admin.post_with_bearer(
        "/v1/access-keys",
        &token,
        &serde_json::to_vec(&create_body).unwrap(),
    );
    assert!(
        (200..300).contains(&created.status),
        "create access key → {} {}",
        created.status,
        created.text()
    );
    assert_eq!(created.json()["secret"], "secret-one");
    let listed = admin.get_with_bearer("/v1/access-keys", &token);
    assert_eq!(listed.status, 200, "list → {}", listed.text());
    let listed_json = listed.json();
    assert!(
        listed_json["access_keys"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["access_key_id"] == "AKIAT103CREATE" && row["namespace"] == "demo"),
        "created key must be listed: {listed_json}"
    );

    // Rotate.
    let rotated = admin.post_with_bearer(
        "/v1/access-keys/AKIAT103CREATE/rotate",
        &token,
        br#"{"secret":"secret-two"}"#,
    );
    assert_eq!(rotated.status, 200, "rotate → {}", rotated.text());
    assert_eq!(rotated.json()["secret"], "secret-two");

    // Revoke removes it from the projection.
    let revoked = admin.post_with_bearer(
        "/v1/access-keys/AKIAT103CREATE/revoke",
        &token,
        b"",
    );
    assert_eq!(revoked.status, 200, "revoke → {}", revoked.text());
    let listed = admin.get_with_bearer("/v1/access-keys", &token).json();
    assert!(
        !listed["access_keys"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["access_key_id"] == "AKIAT103CREATE"),
        "revoked key must disappear: {listed}"
    );

    // Delete lifecycle for a second key.
    let second_body = serde_json::json!({
        "login": "tenantkeys",
        "namespace": "demo",
        "access_key_id": "AKIAT103DELETE",
        "secret": "secret-three",
    });
    let second = admin.post_with_bearer(
        "/v1/access-keys",
        &token,
        &serde_json::to_vec(&second_body).unwrap(),
    );
    assert!((200..300).contains(&second.status), "second create → {}", second.text());
    let deleted = admin.delete_with_bearer("/v1/access-keys/AKIAT103DELETE", &token);
    assert_eq!(deleted.status, 200, "delete key → {}", deleted.text());

    // Authz denial for a provisioned non-admin principal without a namespace grant.
    let (cookie, csrf) = admin
        .password_login_with_csrf("tenantkeys", "s3cret-keys")
        .expect("tenant session login");
    let denied_create = admin.post_with_session(
        "/v1/access-keys",
        &cookie,
        &csrf,
        &serde_json::to_vec(&second_body).unwrap(),
    );
    assert_eq!(
        denied_create.status, 403,
        "tenant without grant must be denied: {} {}",
        denied_create.status,
        denied_create.text()
    );
    let denied_delete = admin.delete_with_session("/v1/principals/tenantkeys", &cookie, &csrf);
    assert_eq!(
        denied_delete.status, 403,
        "tenant principal delete must be denied: {} {}",
        denied_delete.status,
        denied_delete.text()
    );
    let denied_upsert_body = serde_json::to_vec(&serde_json::json!({
        "login": "tenantkeys",
        "password": "rotated-by-tenant",
        "namespace": "demo",
        "enabled": true,
    }))
    .unwrap();
    let denied_upsert = admin.post_with_session(
        "/v1/principals",
        &cookie,
        &csrf,
        &denied_upsert_body,
    );
    assert_eq!(
        denied_upsert.status, 403,
        "tenant principal create/rotate must be denied: {} {}",
        denied_upsert.status,
        denied_upsert.text()
    );
    let denied_disable_body = serde_json::to_vec(&serde_json::json!({
        "login": "tenantkeys",
        "password": "s3cret-keys",
        "namespace": "demo",
        "enabled": false,
    }))
    .unwrap();
    let denied_disable = admin.post_with_session(
        "/v1/principals",
        &cookie,
        &csrf,
        &denied_disable_body,
    );
    assert_eq!(
        denied_disable.status, 403,
        "tenant principal disable must be denied: {} {}",
        denied_disable.status,
        denied_disable.text()
    );

    // Follower returns 409 not_leader for identity/key mutations.
    let follower = (0..cluster.len())
        .find(|index| cluster.admin(*index).raft_status()["role"].as_str() != Some("Leader"))
        .expect("non-leader node");
    let follower_admin = cluster.admin(follower);
    let follower_create = follower_admin.post_with_bearer(
        "/v1/access-keys",
        &token,
        &serde_json::to_vec(&create_body).unwrap(),
    );
    assert_eq!(
        follower_create.status, 409,
        "follower access key create → {} {}",
        follower_create.status,
        follower_create.text()
    );
    assert_eq!(follower_create.json()["code"], "not_leader");
    let follower_delete = follower_admin.delete_with_bearer("/v1/principals/tenantkeys", &token);
    assert_eq!(
        follower_delete.status, 409,
        "follower principal delete → {} {}",
        follower_delete.status,
        follower_delete.text()
    );
    assert_eq!(follower_delete.json()["code"], "not_leader");

    // Principal delete cascades its access keys.
    let cascade_body = serde_json::json!({
        "login": "tenantkeys",
        "namespace": "demo",
        "access_key_id": "AKIAT103CASCADE",
        "secret": "secret-four",
    });
    let cascade = admin.post_with_bearer(
        "/v1/access-keys",
        &token,
        &serde_json::to_vec(&cascade_body).unwrap(),
    );
    assert!((200..300).contains(&cascade.status), "cascade create → {}", cascade.text());
    let deleted_principal = admin.delete_with_bearer("/v1/principals/tenantkeys", &token);
    assert_eq!(
        deleted_principal.status, 200,
        "delete principal → {} {}",
        deleted_principal.status,
        deleted_principal.text()
    );
    let listed = admin.get_with_bearer("/v1/access-keys", &token).json();
    assert!(
        !listed["access_keys"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["login"] == "tenantkeys"),
        "principal delete must cascade keys: {listed}"
    );
    let login_after_delete = admin
        .password_login_with_csrf("tenantkeys", "s3cret-keys")
        .err()
        .unwrap_or_else(|| "deleted principal login must fail".to_string());
    assert!(
        login_after_delete.contains("401") || login_after_delete.to_ascii_lowercase().contains("invalid"),
        "deleted principal login refused: {login_after_delete}"
    );
}

#[test]
fn principal_and_access_key_lifecycle_replicates_survivor_and_survives_restart() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let root = tempfile::tempdir().expect("temp root");
    let mut cluster = boot_three_production(&root);
    let leader = 0usize;
    let survivor = 2usize;
    let admin = cluster.admin(leader);
    let token = cluster.admin_token().to_string();
    let login = "tenantt102";
    let password = "s3cret-t102";
    let key_id = "AKIAT102LIFE";
    let secret_one = "t102-secret-one";
    let secret_two = "t102-secret-two";

    admin.provision_tenant_principal_via_admin(login, password, "demo");
    let create_body = serde_json::json!({
        "login": login,
        "namespace": "demo",
        "access_key_id": key_id,
        "secret": secret_one,
    });
    let created = admin.post_with_bearer(
        "/v1/access-keys",
        &token,
        &serde_json::to_vec(&create_body).unwrap(),
    );
    assert!(
        (200..300).contains(&created.status),
        "create key → {} {}",
        created.status,
        created.text()
    );

    // The provisioned principal and key replicate to the survivor process.
    redis::wait_auth_only(
        cluster.redis_addr(survivor),
        login,
        password,
        std::time::Duration::from_secs(30),
    )
    .unwrap_or_else(|error| {
        cluster.panic_with_logs(&format!("survivor principal projection missing: {error}"))
    });
    let list_deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        let listed = cluster.admin(survivor).get_with_bearer("/v1/access-keys", &token);
        let json = listed.json();
        if listed.status == 200
            && json["access_keys"]
                .as_array()
                .is_some_and(|rows| rows.iter().any(|row| row["access_key_id"] == key_id))
        {
            break;
        }
        if std::time::Instant::now() > list_deadline {
            panic!("access key did not replicate to survivor: {} {}", listed.status, listed.text());
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }

    // The projected key authenticates S3 SigV4 on the survivor.
    let s3_deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        match support::s3::signed_put_object(
            cluster.s3_addr(survivor),
            "obj",
            "cred-t102",
            b"v1",
            key_id,
            secret_one,
        ) {
            Ok(resp) if (200..300).contains(&resp.status) => break,
            Ok(resp) if std::time::Instant::now() > s3_deadline => {
                panic!("provisioned key did not authenticate on survivor: {} {}", resp.status, String::from_utf8_lossy(resp.body()))
            }
            Err(error) if std::time::Instant::now() > s3_deadline => {
                panic!("survivor S3 unreachable: {error}")
            }
            _ => std::thread::sleep(std::time::Duration::from_millis(200)),
        }
    }

    // Rotate on the leader; the survivor observes old refusal and new acceptance.
    let rotated = admin.post_with_bearer(
        &format!("/v1/access-keys/{key_id}/rotate"),
        &token,
        format!("{{\"secret\":\"{secret_two}\"}}").as_bytes(),
    );
    assert_eq!(rotated.status, 200, "rotate → {}", rotated.text());
    let rotate_deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        let old = support::s3::signed_put_object(
            cluster.s3_addr(survivor),
            "obj",
            "cred-t102",
            b"old",
            key_id,
            secret_one,
        )
        .expect("old secret request");
        let new = support::s3::signed_put_object(
            cluster.s3_addr(survivor),
            "obj",
            "cred-t102",
            b"new",
            key_id,
            secret_two,
        )
        .expect("new secret request");
        if old.status == 403 && (200..300).contains(&new.status) {
            break;
        }
        if std::time::Instant::now() > rotate_deadline {
            panic!(
                "rotation did not replicate to survivor: old={} new={}",
                old.status, new.status
            );
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }

    // Kill the leader and restart the survivor: principal and rotated key
    // survive restart from durable cluster state.
    cluster.sigkill(leader);
    cluster.wait_ready(survivor);
    cluster.restart(survivor);
    cluster.wait_ready(survivor);
    redis::wait_auth_only(
        cluster.redis_addr(survivor),
        login,
        password,
        std::time::Duration::from_secs(30),
    )
    .unwrap_or_else(|error| {
        cluster.panic_with_logs(&format!("principal did not survive restart: {error}"))
    });
    let s3_after_restart = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        let new = support::s3::signed_put_object(
            cluster.s3_addr(survivor),
            "obj",
            "cred-t102",
            b"after-restart",
            key_id,
            secret_two,
        )
        .expect("rotated key after restart");
        let old = support::s3::signed_put_object(
            cluster.s3_addr(survivor),
            "obj",
            "cred-t102",
            b"after-restart-old",
            key_id,
            secret_one,
        )
        .expect("old key after restart");
        if (200..300).contains(&new.status) && old.status == 403 {
            break;
        }
        if std::time::Instant::now() > s3_after_restart {
            panic!(
                "rotated key did not survive restart: new={} old={}",
                new.status, old.status
            );
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    let listed = cluster.admin(survivor).get_with_bearer("/v1/access-keys", &token);
    assert!(
        listed.json()["access_keys"]
            .as_array()
            .is_some_and(|rows| rows.iter().any(|row| row["access_key_id"] == key_id)),
        "key must still be listed after restart: {} {}",
        listed.status,
        listed.text()
    );

    // Delete the principal through the current leader; deletion and key
    // cascade replicate to the survivor and projected auth is removed.
    let delete_deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        let mut deleted = false;
        for index in [1usize, 2] {
            let reply = cluster
                .admin(index)
                .delete_with_bearer(&format!("/v1/principals/{login}"), &token);
            if (200..300).contains(&reply.status) {
                deleted = true;
                break;
            }
            if reply.status != 409 {
                panic!("delete principal → {} {}", reply.status, reply.text());
            }
        }
        if deleted {
            break;
        }
        if std::time::Instant::now() > delete_deadline {
            panic!("no surviving leader accepted principal delete");
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    for index in [1usize, 2] {
        let cascade_deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        loop {
            let listed = cluster.admin(index).get_with_bearer("/v1/access-keys", &token);
            let key_gone = listed.status == 200
                && !listed.json()["access_keys"]
                    .as_array()
                    .is_some_and(|rows| rows.iter().any(|row| row["login"] == login));
            let auth = redis::auth_only(cluster.redis_addr(index), login, password);
            if key_gone {
                if let Err(error) = &auth {
                    assert!(
                        error.contains("WRONGPASS") || error.contains("invalid"),
                        "deleted principal auth refusal on node {index}: {error}"
                    );
                    break;
                }
            }
            if std::time::Instant::now() > cascade_deadline {
                panic!(
                    "principal delete did not replicate to node {index}: listed={} auth={:?}",
                    listed.text(),
                    auth
                );
            }
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
    }
    let survivor_delete_deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        match support::s3::signed_put_object(
            cluster.s3_addr(survivor),
            "obj",
            "cred-t102",
            b"after-delete",
            key_id,
            secret_two,
        ) {
            Ok(resp) if resp.status == 403 => break,
            Ok(resp) if std::time::Instant::now() > survivor_delete_deadline => {
                panic!("deleted key still authenticates on survivor: {}", resp.status)
            }
            Err(_) if std::time::Instant::now() > survivor_delete_deadline => {
                cluster.panic_with_logs("survivor S3 unreachable after principal delete")
            }
            _ => std::thread::sleep(std::time::Duration::from_millis(200)),
        }
    }
}

fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] =
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((n >> 6) & 63) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(n & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

fn es_request(
    addr: std::net::SocketAddr,
    method: &str,
    path: &str,
    authorization: Option<&str>,
) -> std::io::Result<(u16, String)> {
    use std::io::{Read, Write};
    let mut stream = std::net::TcpStream::connect_timeout(&addr, std::time::Duration::from_secs(5))?;
    stream.set_read_timeout(Some(std::time::Duration::from_secs(5)))?;
    let auth_line = authorization
        .map(|value| format!("Authorization: {value}\r\n"))
        .unwrap_or_default();
    let head = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\n{auth_line}Content-Length: 0\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(head.as_bytes())?;
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw)?;
    let text = String::from_utf8_lossy(&raw).into_owned();
    let status = text
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok())
        .unwrap_or(0);
    let body = text
        .split_once("\r\n\r\n")
        .map(|(_, body)| body.to_string())
        .unwrap_or_default();
    Ok((status, body))
}

#[cfg(feature = "clickhouse")]
fn clickhouse_http_request(
    addr: std::net::SocketAddr,
    path: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> std::io::Result<(u16, String)> {
    use std::io::{Read, Write};
    let mut stream =
        std::net::TcpStream::connect_timeout(&addr, std::time::Duration::from_secs(5))?;
    stream.set_read_timeout(Some(std::time::Duration::from_secs(10)))?;
    stream.set_write_timeout(Some(std::time::Duration::from_secs(10)))?;
    let mut head = format!(
        "POST {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    for (key, value) in headers {
        head.push_str(&format!("{key}: {value}\r\n"));
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes())?;
    stream.write_all(body)?;
    stream.flush()?;
    // ClickHouse HTTP replies keep-alive even for `Connection: close`; half-close
    // the write side so the handler observes EOF after replying and ends.
    let _ = stream.shutdown(std::net::Shutdown::Write);
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw)?;
    let text = String::from_utf8_lossy(&raw).into_owned();
    let status = text
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok())
        .unwrap_or(0);
    Ok((status, text))
}

#[cfg(feature = "clickhouse")]
fn write_ch_var_uint(out: &mut Vec<u8>, mut value: u64) {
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

#[cfg(feature = "clickhouse")]
fn write_ch_string(out: &mut Vec<u8>, value: &str) {
    write_ch_var_uint(out, value.len() as u64);
    out.extend_from_slice(value.as_bytes());
}

/// Speak one simplified ClickHouse native Hello and return the first reply
/// frame. A server Hello begins with `0`; an auth/namespace refusal is an
/// exception frame beginning with `2`.
#[cfg(feature = "clickhouse")]
fn clickhouse_native_hello(
    addr: std::net::SocketAddr,
    database: &str,
    user: &str,
    password: &str,
) -> std::io::Result<Vec<u8>> {
    use std::io::{Read, Write};
    let mut hello = Vec::new();
    write_ch_var_uint(&mut hello, 0);
    write_ch_string(&mut hello, "click");
    for version in [24u64, 8, 54460] {
        write_ch_var_uint(&mut hello, version);
    }
    write_ch_var_uint(&mut hello, 1);
    write_ch_string(&mut hello, database);
    write_ch_string(&mut hello, user);
    write_ch_string(&mut hello, password);
    let mut stream =
        std::net::TcpStream::connect_timeout(&addr, std::time::Duration::from_secs(5))?;
    stream.set_read_timeout(Some(std::time::Duration::from_secs(5)))?;
    stream.set_write_timeout(Some(std::time::Duration::from_secs(5)))?;
    stream.write_all(&hello)?;
    stream.flush()?;
    let mut buf = [0u8; 512];
    let n = stream.read(&mut buf)?;
    Ok(buf[..n].to_vec())
}

#[cfg(feature = "clickhouse")]
fn clickhouse_native_open(
    addr: std::net::SocketAddr,
    database: &str,
    user: &str,
    password: &str,
) -> std::io::Result<std::net::TcpStream> {
    use std::io::{Read, Write};
    let mut hello = Vec::new();
    write_ch_var_uint(&mut hello, 0);
    write_ch_string(&mut hello, "click");
    for version in [24u64, 8, 54460] {
        write_ch_var_uint(&mut hello, version);
    }
    write_ch_var_uint(&mut hello, 1);
    write_ch_string(&mut hello, database);
    write_ch_string(&mut hello, user);
    write_ch_string(&mut hello, password);
    let mut stream =
        std::net::TcpStream::connect_timeout(&addr, std::time::Duration::from_secs(5))?;
    stream.set_read_timeout(Some(std::time::Duration::from_secs(5)))?;
    stream.set_write_timeout(Some(std::time::Duration::from_secs(5)))?;
    stream.write_all(&hello)?;
    stream.flush()?;
    let mut buf = [0u8; 512];
    let n = stream.read(&mut buf)?;
    if n == 0 || buf[0] != 0 {
        return Err(std::io::Error::other(format!(
            "native hello refused: {:?}",
            &buf[..n]
        )));
    }
    Ok(stream)
}

#[cfg(feature = "clickhouse")]
fn clickhouse_native_query(
    stream: &mut std::net::TcpStream,
    sql: &str,
) -> std::io::Result<Vec<u8>> {
    use std::io::{Read, Write};
    let mut packet = Vec::new();
    write_ch_var_uint(&mut packet, 1);
    write_ch_string(&mut packet, sql);
    stream.write_all(&packet)?;
    stream.flush()?;
    let mut buf = [0u8; 1024];
    let n = stream.read(&mut buf)?;
    Ok(buf[..n].to_vec())
}

#[cfg(feature = "clickhouse")]
fn clickhouse_native_query_with_parameters(
    stream: &mut std::net::TcpStream,
    sql: &str,
) -> std::io::Result<Vec<u8>> {
    use std::io::{Read, Write};
    let mut packet = Vec::new();
    write_ch_var_uint(&mut packet, 5);
    write_ch_string(&mut packet, sql);
    write_ch_var_uint(&mut packet, 0);
    stream.write_all(&packet)?;
    stream.flush()?;
    let mut buf = [0u8; 1024];
    let n = stream.read(&mut buf)?;
    Ok(buf[..n].to_vec())
}

#[cfg(feature = "clickhouse")]
#[test]
fn production_profile_clickhouse_provisioned_native_http_and_refusals() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let root = tempfile::tempdir().expect("temp root");
    let ports: Vec<(u16, u16)> = (0..3)
        .map(|_| {
            (
                support::cluster::free_port(),
                support::cluster::free_port(),
            )
        })
        .collect();
    let extras = std::array::from_fn(|index| {
        let (native, http) = ports[index];
        format!(
            "entrypoint clickhouse {{ address 127.0.0.1; port {native}; handler clickhouse; plaintext; }}\n\
             entrypoint clickhouse-http {{ address 127.0.0.1; port {http}; handler clickhouse-http; plaintext; }}\n"
        )
    });
    let mut cluster = boot_three_production_with_extras(&root, extras);
    let leader = 0usize;
    let survivor = 2usize;
    let admin = cluster.admin(leader);
    let demo_auth = format!("Basic {}", base64_encode(b"demo:demo"));

    // Lab demo/demo and empty passwords are refused on every process, both
    // transports, before any namespace work.
    for index in 0..3 {
        let (native_port, http_port) = ports[index];
        let http_addr = std::net::SocketAddr::from(([127, 0, 0, 1], http_port));
        let (status, body) = clickhouse_http_request(
            http_addr,
            "/?database=demo",
            &[
                ("Authorization", demo_auth.as_str()),
                ("Content-Type", "text/plain"),
            ],
            b"SELECT 1",
        )
        .expect("clickhouse http request");
        assert_eq!(status, 403, "demo/demo HTTP refused on node {index}: {body}");
        assert!(body.contains("AUTHENTICATION_FAILED"), "named refusal: {body}");

        let native_addr = std::net::SocketAddr::from(([127, 0, 0, 1], native_port));
        let reply = clickhouse_native_hello(native_addr, "demo", "demo", "demo")
            .expect("clickhouse native hello");
        assert_eq!(reply.first(), Some(&2), "demo/demo native refused on node {index}");
        let text = String::from_utf8_lossy(&reply);
        assert!(text.contains("AUTHENTICATION_FAILED"), "named refusal: {text}");
    }

    admin.provision_tenant_principal_via_admin("tenantch", "s3cret-ch", "demo");
    cluster.sigkill(leader);
    cluster.wait_ready(survivor);

    let (native_port, http_port) = ports[survivor];
    let http_addr = std::net::SocketAddr::from(([127, 0, 0, 1], http_port));
    let native_addr = std::net::SocketAddr::from(([127, 0, 0, 1], native_port));
    let provisioned_basic = format!("Basic {}", base64_encode(b"tenantch:s3cret-ch"));

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        let http_ok = clickhouse_http_request(
            http_addr,
            "/?database=demo&query=SELECT%201",
            &[
                ("Authorization", provisioned_basic.as_str()),
                ("Content-Type", "text/plain"),
            ],
            b"",
        );
        let native_ok =
            clickhouse_native_hello(native_addr, "demo", "tenantch", "s3cret-ch");
        match (http_ok, native_ok) {
            (Ok((200, _)), Ok(reply)) if reply.first() == Some(&0) => break,
            (http_ok, native_ok)
                if std::time::Instant::now() > deadline =>
            {
                panic!(
                    "provisioned ClickHouse login failed on survivor: http={http_ok:?} native={native_ok:?}"
                )
            }
            _ => std::thread::sleep(std::time::Duration::from_millis(200)),
        }
    }

    // Provisioned login with an empty password is refused `401` on both.
    let (status, body) = clickhouse_http_request(
        http_addr,
        "/?database=demo&user=tenantch&password=",
        &[("Content-Type", "text/plain")],
        b"SELECT 1",
    )
    .expect("empty password HTTP");
    assert_eq!(status, 401, "empty password refused: {body}");
    assert!(body.contains("authentication_required"), "named refusal: {body}");
    let reply = clickhouse_native_hello(native_addr, "demo", "tenantch", "")
        .expect("empty password native");
    assert_eq!(reply.first(), Some(&2), "empty password native refused");
    let text = String::from_utf8_lossy(&reply);
    assert!(
        text.contains("AUTHENTICATION_FAILED") || text.contains("credentials"),
        "named refusal: {text}"
    );

    // A bound principal cannot address another namespace on either transport.
    let (status, body) = clickhouse_http_request(
        http_addr,
        "/?database=other-ns&query=SELECT%201",
        &[
            ("Authorization", provisioned_basic.as_str()),
            ("Content-Type", "text/plain"),
        ],
        b"",
    )
    .expect("namespace refusal HTTP");
    assert!(
        (status == 500 || status == 403) && body.contains("ACCESS_DENIED"),
        "foreign namespace HTTP refused: {status} {body}"
    );
    let reply = clickhouse_native_hello(native_addr, "other-ns", "tenantch", "s3cret-ch")
        .expect("namespace refusal native");
    assert_eq!(reply.first(), Some(&2), "foreign namespace native refused");
    let text = String::from_utf8_lossy(&reply);
    assert!(
        text.contains("ACCESS_DENIED") || text.contains("namespace"),
        "named namespace refusal: {text}"
    );
}

#[test]
fn production_profile_s3_sigv4_projected_keys_rotation_revocation_and_unbound_refusal() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let root = tempfile::tempdir().expect("temp root");
    let mut cluster = boot_three_production(&root);
    let leader = 0usize;
    let survivor = 2usize;
    let admin = cluster.admin(leader);
    let token = cluster.admin_token().to_string();
    // Lab `demo`/`demo` SigV4 credential is refused by every process.
    for index in 0..3 {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        loop {
            match support::s3::signed_get_object(
                cluster.s3_addr(index),
                "obj",
                "cred-s3-key",
                "demo",
                "demo",
            ) {
                Ok(resp) if resp.status == 403 => break,
                Ok(resp) if std::time::Instant::now() > deadline => {
                    panic!(
                        "lab demo/demo S3 credential must be refused on node {index}: {} {}",
                        resp.status,
                        String::from_utf8_lossy(resp.body())
                    )
                }
                Ok(_) => std::thread::sleep(std::time::Duration::from_millis(200)),
                Err(error) if std::time::Instant::now() > deadline => {
                    panic!("S3 node {index} did not become reachable: {error}")
                }
                Err(_) => std::thread::sleep(std::time::Duration::from_millis(200)),
            }
        }
    }
    admin.provision_tenant_principal_via_admin("tenants3", "s3cret-s3", "demo");
    let create_body = serde_json::json!({
        "login": "tenants3",
        "namespace": "demo",
        "access_key_id": "AKIAT104DEMO",
        "secret": "s3-secret-one",
    });
    let created = admin.post_with_bearer(
        "/v1/access-keys",
        &token,
        &serde_json::to_vec(&create_body).unwrap(),
    );
    assert!(
        (200..300).contains(&created.status),
        "create S3 key → {} {}",
        created.status,
        created.text()
    );
    let unbound_body = serde_json::json!({
        "login": "tenants3",
        "namespace": "",
        "access_key_id": "AKIAT104UNBOUND",
        "secret": "s3-unbound-secret",
    });
    let unbound = admin.post_with_bearer(
        "/v1/access-keys",
        &token,
        &serde_json::to_vec(&unbound_body).unwrap(),
    );
    assert!(
        (200..300).contains(&unbound.status),
        "create unbound S3 key → {} {}",
        unbound.status,
        unbound.text()
    );

    cluster.sigkill(leader);
    cluster.wait_ready(survivor);
    let s3_addr = cluster.s3_addr(survivor);

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        match support::s3::signed_put_object(
            s3_addr,
            "obj",
            "cred-s3-key",
            b"v1",
            "AKIAT104DEMO",
            "s3-secret-one",
        ) {
            Ok(resp) if (200..300).contains(&resp.status) => break,
            Ok(resp) if std::time::Instant::now() > deadline => {
                panic!(
                    "provisioned SigV4 PUT failed on survivor: {} {}",
                    resp.status,
                    String::from_utf8_lossy(resp.body())
                )
            }
            Err(error) if std::time::Instant::now() > deadline => {
                panic!("provisioned SigV4 PUT failed on survivor: {error}")
            }
            _ => std::thread::sleep(std::time::Duration::from_millis(200)),
        }
    }
    let got = support::s3::signed_get_object(
        s3_addr,
        "obj",
        "cred-s3-key",
        "AKIAT104DEMO",
        "s3-secret-one",
    )
    .expect("signed GET");
    assert!(
        (200..300).contains(&got.status),
        "provisioned SigV4 GET on survivor: {} {}",
        got.status,
        String::from_utf8_lossy(got.body())
    );
    assert_eq!(
        support::s3::decode_object_body(got.body()),
        b"v1",
        "provisioned GET returns stored object"
    );

    let wrong = support::s3::signed_get_object(
        s3_addr,
        "obj",
        "cred-s3-key",
        "AKIAT104DEMO",
        "wrong-secret",
    )
    .expect("wrong secret request");
    assert_eq!(wrong.status, 403, "wrong secret must be refused");

    let unbound_resp = support::s3::signed_get_object(
        s3_addr,
        "obj",
        "cred-s3-key",
        "AKIAT104UNBOUND",
        "s3-unbound-secret",
    )
    .expect("unbound key request");
    assert_eq!(
        unbound_resp.status, 403,
        "unbound key must be refused: {}",
        String::from_utf8_lossy(unbound_resp.body())
    );
    let unbound_text = String::from_utf8_lossy(unbound_resp.body()).to_string();
    assert!(
        unbound_text.contains("AccessDenied") || unbound_text.contains("unbound"),
        "unbound key refusal names the cause: {unbound_text}"
    );

    // Rotate the secret through the admin API (leader may be either survivor).
    let rotate_deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        let mut done = false;
        for index in [1usize, 2] {
            let reply = cluster.admin(index).post_with_bearer(
                "/v1/access-keys/AKIAT104DEMO/rotate",
                &token,
                br#"{"secret":"s3-secret-two"}"#,
            );
            if (200..300).contains(&reply.status) {
                done = true;
                break;
            }
            if reply.status != 409 {
                panic!(
                    "rotate S3 key → {} {}",
                    reply.status,
                    reply.text()
                );
            }
        }
        if done {
            break;
        }
        if std::time::Instant::now() > rotate_deadline {
            panic!("no leader accepted rotate within 30s");
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }

    let rotate_wait = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        let old = support::s3::signed_get_object(
            s3_addr,
            "obj",
            "cred-s3-key",
            "AKIAT104DEMO",
            "s3-secret-one",
        )
        .expect("old secret GET");
        let new = support::s3::signed_get_object(
            s3_addr,
            "obj",
            "cred-s3-key",
            "AKIAT104DEMO",
            "s3-secret-two",
        )
        .expect("new secret GET");
        if old.status == 403 && (200..300).contains(&new.status) {
            break;
        }
        if std::time::Instant::now() > rotate_wait {
            panic!(
                "rotated secret did not project to survivor: old={} new={}",
                old.status, new.status
            );
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }

    // Revoke the key; survivor must stop resolving it.
    let revoke_deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        let mut done = false;
        for index in [1usize, 2] {
            let reply = cluster
                .admin(index)
                .post_with_bearer("/v1/access-keys/AKIAT104DEMO/revoke", &token, b"");
            if (200..300).contains(&reply.status) {
                done = true;
                break;
            }
            if reply.status != 409 {
                panic!("revoke S3 key → {} {}", reply.status, reply.text());
            }
        }
        if done {
            break;
        }
        if std::time::Instant::now() > revoke_deadline {
            panic!("no leader accepted revoke within 30s");
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    let revoke_wait = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        let revoked = support::s3::signed_get_object(
            s3_addr,
            "obj",
            "cred-s3-key",
            "AKIAT104DEMO",
            "s3-secret-two",
        )
        .expect("revoked key GET");
        if revoked.status == 403 {
            let body = String::from_utf8_lossy(revoked.body()).to_string();
            assert!(
                body.contains("InvalidAccessKeyId") || body.contains("Unknown access key"),
                "revoked key refusal names the cause: {body}"
            );
            break;
        }
        if std::time::Instant::now() > revoke_wait {
            panic!(
                "revoked key still accepted on survivor: {}",
                revoked.status
            );
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
}

#[test]
fn production_profile_opensearch_basic_bearer_and_refusals() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let root = tempfile::tempdir().expect("temp root");
    let ports: Vec<u16> = (0..3)
        .map(|_| support::cluster::free_port())
        .collect();
    let extras = [
        format!(
            "entrypoint opensearch {{ address 127.0.0.1; port {}; handler elasticsearch; plaintext; }}\n",
            ports[0]
        ),
        format!(
            "entrypoint opensearch {{ address 127.0.0.1; port {}; handler elasticsearch; plaintext; }}\n",
            ports[1]
        ),
        format!(
            "entrypoint opensearch {{ address 127.0.0.1; port {}; handler elasticsearch; plaintext; }}\n",
            ports[2]
        ),
    ];
    let mut cluster = boot_three_production_with_extras(&root, extras);
    let leader = 0usize;
    let survivor = 2usize;
    let admin = cluster.admin(leader);
    let token = cluster.admin_token().to_string();
    let demo = format!("Basic {}", base64_encode(b"demo:demo"));
    // Lab `demo:demo` is refused by every process before any namespace work.
    for index in 0..3 {
        let addr = std::net::SocketAddr::from(([127, 0, 0, 1], ports[index]));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        loop {
            match es_request(addr, "GET", "/", Some(&demo)) {
                Ok((401, _)) => break,
                Ok((status, body)) if std::time::Instant::now() > deadline => {
                    panic!("demo:demo must be refused on node {index}: {status} {body}")
                }
                Err(error) if std::time::Instant::now() > deadline => {
                    panic!("OpenSearch node {index} did not become reachable: {error}")
                }
                _ => std::thread::sleep(std::time::Duration::from_millis(200)),
            }
        }
    }
    admin.provision_tenant_principal_via_admin("tenantos", "s3cret-os", "demo");
    let key_body = serde_json::json!({
        "login": "tenantos",
        "namespace": "demo",
        "access_key_id": "AKIAOSBEARER",
        "secret": "os-secret",
        "session_token": "os-bearer-token",
    });
    let created = admin.post_with_bearer(
        "/v1/access-keys",
        &token,
        &serde_json::to_vec(&key_body).unwrap(),
    );
    assert!((200..300).contains(&created.status), "create key → {}", created.text());
    let unbound_body = serde_json::json!({
        "login": "tenantos",
        "namespace": "",
        "access_key_id": "AKIAOSUNBOUND",
        "secret": "os-unbound-secret",
        "session_token": "os-unbound-token",
    });
    let unbound = admin.post_with_bearer(
        "/v1/access-keys",
        &token,
        &serde_json::to_vec(&unbound_body).unwrap(),
    );
    assert!((200..300).contains(&unbound.status), "create unbound key → {}", unbound.text());

    // A principal bound to another namespace is refused by the demo engine.
    admin.op(&serde_json::json!({"op": "namespace_create", "name": "other"}));
    admin.provision_tenant_principal_via_admin("otheruser", "s3cret-other", "other");
    let rotated = admin.post_with_bearer(
        "/v1/access-keys/AKIAOSBEARER/rotate",
        &token,
        &serde_json::to_vec(&serde_json::json!({"secret": "os-secret-rotated"})).unwrap(),
    );
    assert_eq!(rotated.status, 200, "rotate OpenSearch key → {}", rotated.text());
    let new_bearer = rotated.json()["session_token"]
        .as_str()
        .expect("rotated session_token")
        .to_string();
    assert_ne!(new_bearer, "os-bearer-token", "rotate must replace session_token");

    cluster.sigkill(leader);
    cluster.wait_ready(survivor);
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], ports[survivor]));
    let basic_ok = format!(
        "Basic {}",
        base64_encode(b"tenantos:s3cret-os")
    );
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        match es_request(addr, "GET", "/", Some(&basic_ok)) {
            Ok((200, _)) => break,
            Ok((status, body)) if std::time::Instant::now() > deadline => {
                panic!("provisioned Basic auth failed on survivor: {status} {body}")
            }
            Err(error) if std::time::Instant::now() > deadline => {
                panic!("provisioned Basic auth failed on survivor: {error}")
            }
            _ => std::thread::sleep(std::time::Duration::from_millis(200)),
        }
    }
    let rotate_deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        match es_request(addr, "GET", "/", Some("Bearer os-bearer-token")) {
            Ok((401, _)) | Ok((403, _)) => break,
            Ok((status, body)) if std::time::Instant::now() > rotate_deadline => {
                panic!("old OpenSearch Bearer must fail after secret rotation: {status} {body}")
            }
            Err(error) if std::time::Instant::now() > rotate_deadline => {
                panic!("old OpenSearch Bearer check failed: {error}")
            }
            _ => std::thread::sleep(std::time::Duration::from_millis(200)),
        }
    }
    let (status, body) = es_request(
        addr,
        "GET",
        "/",
        Some(&format!("Bearer {new_bearer}")),
    )
    .unwrap();
    assert_eq!(status, 200, "rotated OpenSearch Bearer must succeed: {body}");
    let (status, _) = es_request(addr, "GET", "/", Some("Bearer os-unbound-token")).unwrap();
    assert_eq!(status, 403, "unbound access key must be refused");
    let (status, body) = es_request(addr, "GET", "/", Some(&demo)).unwrap();
    assert_eq!(status, 401, "demo:demo must be refused: {body}");

    let other = format!("Basic {}", base64_encode(b"otheruser:s3cret-other"));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        match es_request(addr, "GET", "/", Some(&other)) {
            Ok((403, _)) => break,
            Ok((status, body)) if std::time::Instant::now() > deadline => {
                panic!("cross-namespace principal must be refused: {status} {body}")
            }
            Err(error) if std::time::Instant::now() > deadline => {
                panic!("cross-namespace principal check failed: {error}")
            }
            _ => std::thread::sleep(std::time::Duration::from_millis(200)),
        }
    }
}

#[test]
fn production_profile_mongodb_provisioned_and_lab_refused() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let root = tempfile::tempdir().expect("temp root");
    let mut cluster = boot_three_production(&root);
    let leader = 0usize;
    let survivor = 2usize;
    let admin = cluster.admin(leader);
    cluster.create_committed_container("demo", "probe", "document_store", &[0, 1, 2]);

    // Lab `demo`/`demo` is refused by every process.
    for index in 0..3 {
        match support::mongodb::authenticate_result(
            cluster.mongodb_addr(index),
            support::mongodb::MongoCreds::LAB,
        ) {
            Ok(()) => panic!("lab demo/demo MongoDB login succeeded on node {index}"),
            Err(refusal) => assert!(
                refusal.contains("AuthenticationFailed")
                    || refusal.contains("18")
                    || refusal.to_ascii_lowercase().contains("authentication"),
                "lab login refusal must name authentication failure on node {index}: {refusal}"
            ),
        }
    }

    admin.provision_tenant_principal_via_admin("tenantmongo", "s3cret-mongo", "demo");
    cluster.sigkill(leader);
    cluster.wait_ready(survivor);

    let creds = support::mongodb::MongoCreds {
        login: "tenantmongo",
        password: "s3cret-mongo",
        auth_source: "demo",
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        match support::mongodb::authenticate_result(cluster.mongodb_addr(survivor), creds) {
            Ok(()) => break,
            Err(refusal) if std::time::Instant::now() > deadline => {
                panic!("provisioned MongoDB SCRAM login failed on survivor: {refusal}")
            }
            Err(_) => std::thread::sleep(std::time::Duration::from_millis(200)),
        }
    }

    let id = Bson::String("cred-mongo".into());
    let payload = Bson::String("ok".into());
    let insert = support::mongodb::insert_with_write_concern_as(
        cluster.mongodb_addr(survivor),
        "demo",
        "probe",
        doc! { "_id": id.clone(), "payload": payload.clone() },
        doc! { "w": 1i32 },
        creds,
    )
    .expect("provisioned insert on survivor");
    assert_eq!(
        insert.get_f64("ok").unwrap_or(0.0),
        1.0,
        "provisioned insert reply: {insert:?}"
    );
    let found = support::mongodb::find_by_id_as(
        cluster.mongodb_addr(survivor),
        "demo",
        "probe",
        id,
        None,
        creds,
    )
    .expect("provisioned find on survivor");
    assert_eq!(
        found.get_f64("ok").unwrap_or(0.0),
        1.0,
        "provisioned find reply: {found:?}"
    );
    assert_eq!(
        support::mongodb::first_batch_document(&found)
            .and_then(|document| document.get("payload").cloned()),
        Some(payload),
        "provisioned find returns inserted document: {found:?}"
    );

    // The principal is bound to `demo`; an unprovisioned authSource is refused.
    let other = support::mongodb::MongoCreds {
        login: "tenantmongo",
        password: "s3cret-mongo",
        auth_source: "other-ns",
    };
    match support::mongodb::authenticate_result(cluster.mongodb_addr(survivor), other) {
        Ok(()) => panic!("principal bound to demo must be refused on another authSource"),
        Err(refusal) => assert!(
            refusal.contains("AuthenticationFailed")
                || refusal.contains("18")
                || refusal.to_ascii_lowercase().contains("authentication"),
            "unprovisioned namespace refusal must name authentication failure: {refusal}"
        ),
    }
}

fn redis_roundtrip(stream: &mut std::net::TcpStream, parts: &[&str]) -> Result<String, String> {
    use std::io::{Read, Write};
    let mut payload = format!("*{}\r\n", parts.len());
    for part in parts {
        payload.push_str(&format!("${}\r\n{part}\r\n", part.len()));
    }
    stream
        .write_all(payload.as_bytes())
        .map_err(|e| format!("redis write: {e}"))?;
    stream.flush().map_err(|e| format!("redis flush: {e}"))?;
    let mut raw = Vec::new();
    let mut buf = [0u8; 1024];
    loop {
        let n = stream
            .read(&mut buf)
            .map_err(|e| format!("redis read: {e}"))?;
        if n == 0 {
            break;
        }
        raw.extend_from_slice(&buf[..n]);
        if raw.windows(2).any(|pair| pair == b"\r\n") {
            break;
        }
    }
    String::from_utf8(raw).map_err(|e| format!("redis utf8: {e}"))
}

fn disable_principal(cluster: &Cluster, login: &str, password: &str, namespace: &str) {
    let body = serde_json::json!({
        "login": login,
        "password": password,
        "namespace": namespace,
        "enabled": false,
    });
    let raw = serde_json::to_vec(&body).expect("disable json");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        for index in 0..3 {
            let reply = cluster
                .admin(index)
                .try_post("/v1/principals", &raw, std::time::Duration::from_secs(5))
                .expect("disable post");
            if (200..300).contains(&reply.status) {
                return;
            }
            if reply.status != 409 {
                panic!("disable {login} → {} {}", reply.status, reply.text());
            }
        }
        if std::time::Instant::now() > deadline {
            panic!("disable {login}: no leader accepted within 30s");
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
}

fn create_access_key(cluster: &Cluster, login: &str, namespace: &str, key_id: &str, secret: &str) {
    let token = cluster.admin_token().to_string();
    let body = serde_json::json!({
        "login": login,
        "namespace": namespace,
        "access_key_id": key_id,
        "secret": secret,
    });
    let reply = cluster.admin(0).post_with_bearer(
        "/v1/access-keys",
        &token,
        &serde_json::to_vec(&body).unwrap(),
    );
    assert!(
        (200..300).contains(&reply.status),
        "create key {key_id} → {} {}",
        reply.status,
        reply.text()
    );
}

#[test]
fn production_demo_header_refused_even_when_credential_exists() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let root = tempfile::tempdir().expect("temp root");
    let mut cluster = boot_three_production(&root);
    let admin = cluster.admin(0);
    admin.provision_tenant_principal_via_admin("tenanthdr", "s3cret-hdr", "demo");
    create_access_key(&cluster, "tenanthdr", "demo", "AKIA031HEADER", "header-secret");

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        match support::s3::signed_put_object(
            cluster.s3_addr(0),
            "demo",
            "hdr-ok",
            b"ok",
            "AKIA031HEADER",
            "header-secret",
        ) {
            Ok(resp) if (200..300).contains(&resp.status) => break,
            Ok(resp) if std::time::Instant::now() > deadline => {
                panic!("SigV4 must succeed: {} {}", resp.status, String::from_utf8_lossy(resp.body()))
            }
            Err(err) if std::time::Instant::now() > deadline => panic!("SigV4 put: {err}"),
            _ => std::thread::sleep(std::time::Duration::from_millis(200)),
        }
    }

    let demo_s3 = format!(
        "PUT /demo/hdr-demo HTTP/1.1\r\nHost: 127.0.0.1\r\nx-spacestorage-demo-auth: AKIA031HEADER\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok"
    );
    let refused = support::s3::http_roundtrip(cluster.s3_addr(0), &demo_s3, b"").expect("demo header");
    let refused_body = String::from_utf8_lossy(refused.body());
    assert_eq!(
        refused.status, 403,
        "production S3 must refuse demo header for an existing key: {} {refused_body}",
        refused.status
    );
    assert!(
        refused_body.contains("demo auth is not enabled in production"),
        "production S3 demo-header refusal must name the production rule: {refused_body}"
    );
    let stored = support::s3::signed_get_object(
        cluster.s3_addr(0),
        "demo",
        "hdr-demo",
        "AKIA031HEADER",
        "header-secret",
    )
    .expect("demo header must not store the object");
    assert!(
        !(200..300).contains(&stored.status),
        "demo-header PUT must not create hdr-demo: {}",
        stored.status
    );

    let basic = support::webdav::basic_put_provisioned(
        cluster.webdav_addr(0),
        "tenanthdr",
        "s3cret-hdr",
        "obj/hdr-wd",
        b"ok",
    )
    .expect("basic put");
    assert!(
        (200..300).contains(&basic.status),
        "Basic must succeed: {}",
        basic.status
    );
    let demo_wd = "PUT /obj/hdr-wd-demo HTTP/1.1\r\nHost: 127.0.0.1\r\nx-spacestorage-demo-auth: tenanthdr\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok";
    let refused_wd = support::s3::http_roundtrip(cluster.webdav_addr(0), demo_wd, b"").expect("webdav demo");
    assert_eq!(
        refused_wd.status, 401,
        "production WebDAV must refuse demo header for an existing login: {}",
        refused_wd.status
    );
}

#[test]
fn lab_demo_header_refused_on_shipped_daemon() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let root = tempfile::tempdir().expect("temp root");
    let mut cluster = Cluster::create(root.path());
    let idx = cluster.spawn(&NodePlan {
        name: "lab-demo".into(),
        az: "a".into(),
        bootstrap: true,
        seed: None,
        join_token: None,
        production_profile: false,
        transport: TransportLabOptions::default(),
        limit_lab: ProtocolLimitLabOptions::default(),
    });
    cluster.wait_ready(idx);

    let signed = support::s3::signed_put_object(
        cluster.s3_addr(idx),
        "demo",
        "lab-ok",
        b"ok",
        "demo",
        "demo",
    )
    .expect("lab SigV4");
    assert!(
        (200..300).contains(&signed.status),
        "lab SigV4 must succeed: {} {}",
        signed.status,
        String::from_utf8_lossy(signed.body())
    );

    let demo_s3 = "PUT /demo/lab-hdr HTTP/1.1\r\nHost: 127.0.0.1\r\nx-spacestorage-demo-auth: demo\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok";
    let refused = support::s3::http_roundtrip(cluster.s3_addr(idx), demo_s3, b"").expect("lab demo header");
    let refused_body = String::from_utf8_lossy(refused.body());
    assert_eq!(
        refused.status, 403,
        "shipped lab daemon must refuse passwordless demo auth: {} {refused_body}",
        refused.status
    );
    assert!(
        refused_body.contains("demo auth is not enabled in this build"),
        "lab S3 refusal must name the build rule: {refused_body}"
    );

    let basic = support::webdav::put_resource(cluster.webdav_addr(idx), "obj/lab-wd", b"ok", "ONE")
        .expect("lab Basic");
    assert!(
        (200..300).contains(&basic.status),
        "lab Basic must succeed: {} {}",
        basic.status,
        String::from_utf8_lossy(basic.body())
    );
    let demo_wd = "PUT /obj/lab-wd-demo HTTP/1.1\r\nHost: 127.0.0.1\r\nx-spacestorage-demo-auth: demo\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok";
    let refused_wd =
        support::s3::http_roundtrip(cluster.webdav_addr(idx), demo_wd, b"").expect("lab webdav demo");
    assert_eq!(
        refused_wd.status, 401,
        "shipped lab daemon must refuse WebDAV demo header: {}",
        refused_wd.status
    );
}

#[test]
fn disable_principal_refuses_next_request_on_shipped_listeners() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let root = tempfile::tempdir().expect("temp root");
    let search_ports: Vec<u16> = (0..3).map(|_| support::cluster::free_port()).collect();
    let extras = [
        format!(
            "entrypoint opensearch {{ address 127.0.0.1; port {}; handler elasticsearch; plaintext; }}\n",
            search_ports[0]
        ),
        format!(
            "entrypoint opensearch {{ address 127.0.0.1; port {}; handler elasticsearch; plaintext; }}\n",
            search_ports[1]
        ),
        format!(
            "entrypoint opensearch {{ address 127.0.0.1; port {}; handler elasticsearch; plaintext; }}\n",
            search_ports[2]
        ),
    ];
    let mut cluster = boot_three_production_with_extras(&root, extras);
    let admin = cluster.admin(0);
    admin.provision_tenant_principal_via_admin("t031a", "pw-a", "demo");
    // One enabled tenant principal per namespace (`namespace_binding_conflict`).
    admin.op(&serde_json::json!({"op": "namespace_create", "name": "otherdis"}));
    admin.provision_tenant_principal_via_admin("t031b", "pw-b", "otherdis");
    create_access_key(&cluster, "t031a", "demo", "AKIA031DISA", "secret-a");
    create_access_key(&cluster, "t031b", "otherdis", "AKIA031DISB", "secret-b");

    let s3 = cluster.s3_addr(0);
    let wait = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        match support::s3::signed_put_object(s3, "demo", "dis-a", b"a", "AKIA031DISA", "secret-a") {
            Ok(resp) if (200..300).contains(&resp.status) => break,
            _ if std::time::Instant::now() > wait => panic!("S3 provisioned put never succeeded"),
            _ => std::thread::sleep(std::time::Duration::from_millis(200)),
        }
    }
    support::redis::auth_only(cluster.redis_addr(0), "t031a", "pw-a").expect("redis auth");
    support::postgresql::query_as(cluster.postgresql_addr(0), "t031a", "pw-a", "demo", "SELECT 1")
        .expect("pg auth");
    support::cassandra::CqlClient::connect_as(cluster.cassandra_addr(0), "t031a", "pw-a", Some("demo"))
        .expect("cql auth");
    support::mongodb::authenticate_result(
        cluster.mongodb_addr(0),
        support::mongodb::MongoCreds {
            login: "t031a",
            password: "pw-a",
            auth_source: "demo",
        },
    )
    .expect("mongo auth");

    // Keep the authenticated sessions open. Disable must refuse the next
    // command on the same connection, without a daemon restart.
    let mut redis_live = std::net::TcpStream::connect(cluster.redis_addr(0)).expect("redis live");
    redis_live
        .set_read_timeout(Some(std::time::Duration::from_secs(5)))
        .ok();
    redis_roundtrip(&mut redis_live, &["AUTH", "t031a", "pw-a"]).expect("redis live auth");
    redis_roundtrip(&mut redis_live, &["GET", "dis-live"]).expect("redis live get");
    let mut pg_live = support::postgresql::PgClient::connect_as(
        cluster.postgresql_addr(0),
        "t031a",
        "pw-a",
        "demo",
    )
    .expect("pg live");
    let pg_before = pg_live.query("SELECT 1").expect("pg live query");
    assert!(pg_before.error.is_none(), "pg before disable: {:?}", pg_before.error);
    let mut cql_live = support::cassandra::CqlClient::connect_as(
        cluster.cassandra_addr(0),
        "t031a",
        "pw-a",
        Some("demo"),
    )
    .expect("cql live");
    cql_live
        .query(
            "CREATE TABLE IF NOT EXISTS demo.dislive (id text PRIMARY KEY)",
            1,
        )
        .expect("cql live create");
    cql_live
        .query("SELECT id FROM demo.dislive", 1)
        .expect("cql live query");
    let mut mongo_live = support::mongodb::MongoSession::connect_as(
        cluster.mongodb_addr(0),
        support::mongodb::MongoCreds {
            login: "t031a",
            password: "pw-a",
            auth_source: "demo",
        },
    )
    .expect("mongo live");
    let mongo_before = mongo_live.command("demo", doc! { "ping": 1i32 });
    assert_eq!(mongo_before.get_f64("ok").unwrap_or(0.0), 1.0, "mongo ping before disable");
    let wd = support::webdav::basic_put_provisioned(
        cluster.webdav_addr(0),
        "t031a",
        "pw-a",
        "obj/dis-wd",
        b"a",
    )
    .expect("webdav");
    assert!((200..300).contains(&wd.status), "webdav before disable {}", wd.status);
    let basic_a = format!("Basic {}", base64_encode(b"t031a:pw-a"));
    let (os_status, os_body) = es_request(
        std::net::SocketAddr::from(([127, 0, 0, 1], search_ports[0])),
        "GET",
        "/",
        Some(&basic_a),
    )
    .expect("opensearch");
    assert_eq!(os_status, 200, "opensearch before disable: {os_body}");

    disable_principal(&cluster, "t031a", "pw-a", "demo");

    let redis_denied = redis_roundtrip(&mut redis_live, &["GET", "dis-live"]).expect("redis mid-session");
    assert!(
        redis_denied.contains("NOAUTH"),
        "disabled Redis session must refuse the next command: {redis_denied}"
    );
    let pg_denied = pg_live.query("SELECT 1");
    assert!(
        pg_denied.as_ref().err().is_some()
            || pg_denied.as_ref().ok().is_some_and(|result| result.error.is_some()),
        "disabled PostgreSQL session must refuse the next query: {pg_denied:?}"
    );
    assert!(
        cql_live
            .query("SELECT id FROM demo.dislive", 1)
            .is_err(),
        "disabled Cassandra session must refuse the next query"
    );
    let mongo_denied = mongo_live.command("demo", doc! { "ping": 1i32 });
    assert_ne!(
        mongo_denied.get_f64("ok").unwrap_or(0.0),
        1.0,
        "disabled MongoDB session must refuse the next command: {mongo_denied:?}"
    );
    let mongo_list = mongo_live.command("demo", doc! { "listDatabases": 1i32 });
    assert_ne!(
        mongo_list.get_f64("ok").unwrap_or(0.0),
        1.0,
        "disabled MongoDB session must refuse listDatabases: {mongo_list:?}"
    );

    let s3_denied = support::s3::signed_get_object(s3, "demo", "dis-a", "AKIA031DISA", "secret-a")
        .expect("s3 retry");
    let s3_denied_body = String::from_utf8_lossy(s3_denied.body());
    assert_eq!(
        s3_denied.status, 403,
        "disabled S3 key must fail on next request: {} {s3_denied_body}",
        s3_denied.status
    );
    assert!(
        s3_denied_body.contains("principal disabled"),
        "disabled S3 refusal must name the disabled principal: {s3_denied_body}"
    );
    assert!(support::redis::auth_only(cluster.redis_addr(0), "t031a", "pw-a").is_err());
    assert!(
        support::postgresql::query_as(cluster.postgresql_addr(0), "t031a", "pw-a", "demo", "SELECT 1")
            .is_err()
    );
    assert!(
        support::cassandra::CqlClient::connect_as(
            cluster.cassandra_addr(0),
            "t031a",
            "pw-a",
            Some("demo")
        )
        .is_err()
    );
    assert!(
        support::mongodb::authenticate_result(
            cluster.mongodb_addr(0),
            support::mongodb::MongoCreds {
                login: "t031a",
                password: "pw-a",
                auth_source: "demo",
            },
        )
        .is_err()
    );
    let wd_denied = support::webdav::basic_put_provisioned(
        cluster.webdav_addr(0),
        "t031a",
        "pw-a",
        "obj/dis-wd-2",
        b"a",
    )
    .expect("webdav retry");
    assert_eq!(wd_denied.status, 401, "disabled WebDAV login");
    let (os_denied, _) = es_request(
        std::net::SocketAddr::from(([127, 0, 0, 1], search_ports[0])),
        "GET",
        "/",
        Some(&basic_a),
    )
    .expect("opensearch retry");
    assert_eq!(os_denied, 401, "disabled OpenSearch principal");

    let other_s3 = support::s3::signed_put_object(s3, "otherdis", "dis-b", b"b", "AKIA031DISB", "secret-b")
        .expect("other s3");
    assert!(
        (200..300).contains(&other_s3.status),
        "unrelated S3 principal must remain usable: {}",
        other_s3.status
    );
    let other_wd = support::webdav::basic_put_provisioned(
        cluster.webdav_addr(0),
        "t031b",
        "pw-b",
        "obj/dis-wd-b",
        b"b",
    )
    .expect("other webdav");
    assert!(
        (200..300).contains(&other_wd.status),
        "unrelated WebDAV principal must remain usable: {}",
        other_wd.status
    );

    // Follower listeners must refuse the same credentials once the disable has
    // applied. Leader apply does not wait for follower apply, so retry briefly
    // without restarting the daemon.
    let follower_deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let s3_follower = support::s3::signed_get_object(
            cluster.s3_addr(1),
            "demo",
            "dis-a",
            "AKIA031DISA",
            "secret-a",
        )
        .expect("follower s3");
        let wd_follower = support::webdav::basic_put_provisioned(
            cluster.webdav_addr(1),
            "t031a",
            "pw-a",
            "obj/dis-wd-follower",
            b"a",
        )
        .expect("follower webdav");
        let redis_follower = support::redis::auth_only(cluster.redis_addr(1), "t031a", "pw-a");
        if !(200..300).contains(&s3_follower.status)
            && wd_follower.status == 401
            && redis_follower.is_err()
        {
            break;
        }
        if std::time::Instant::now() > follower_deadline {
            panic!(
                "follower still accepted disabled principal: s3={} webdav={} redis={redis_follower:?}",
                s3_follower.status, wd_follower.status
            );
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    let other_follower = support::s3::signed_put_object(
        cluster.s3_addr(1),
        "otherdis",
        "dis-b-follower",
        b"b",
        "AKIA031DISB",
        "secret-b",
    )
    .expect("follower other s3");
    assert!(
        (200..300).contains(&other_follower.status),
        "unrelated principal must remain usable on the follower: {}",
        other_follower.status
    );
}

fn md5_hex(input: &str) -> String {
    use md5::{Digest, Md5};
    Md5::digest(input.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn digest_get(addr: std::net::SocketAddr, login: &str, password: &str, path: &str) -> (u16, String) {
    use std::io::{Read, Write};
    let mut stream = std::net::TcpStream::connect(addr).expect("digest connect");
    stream
        .set_read_timeout(Some(std::time::Duration::from_secs(10)))
        .expect("digest timeout");
    stream
        .write_all(
            format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: keep-alive\r\n\r\n")
                .as_bytes(),
        )
        .expect("challenge write");
    let challenge = read_http_headers(&mut stream);
    let nonce = challenge
        .lines()
        .find(|line| line.to_ascii_lowercase().contains("digest") && line.contains("nonce="))
        .and_then(|line| line.split("nonce=\"").nth(1))
        .and_then(|rest| rest.split('"').next())
        .unwrap_or_else(|| panic!("digest challenge missing nonce: {challenge}"))
        .to_string();
    let realm = challenge
        .lines()
        .find(|line| line.contains("realm=\""))
        .and_then(|line| line.split("realm=\"").nth(1))
        .and_then(|rest| rest.split('"').next())
        .unwrap_or("SpaceStorage")
        .to_string();
    let nc = "00000001";
    let cnonce = "c031";
    let ha1 = md5_hex(&format!("{login}:{realm}:{password}"));
    let ha2 = md5_hex(&format!("GET:{path}"));
    let response = md5_hex(&format!("{ha1}:{nonce}:{nc}:{cnonce}:auth:{ha2}"));
    let auth = format!(
        r#"Digest username="{login}", realm="{realm}", nonce="{nonce}", uri="{path}", response="{response}", qop=auth, nc={nc}, cnonce="{cnonce}""#
    );
    stream
        .write_all(
            format!(
                "GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: {auth}\r\nConnection: close\r\n\r\n"
            )
            .as_bytes(),
        )
        .expect("digest write");
    let text = read_http_message(&mut stream);
    let status = text
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok())
        .unwrap_or(0);
    (status, text)
}

fn read_http_message(stream: &mut std::net::TcpStream) -> String {
    use std::io::Read;
    let mut raw = Vec::new();
    let mut buf = [0u8; 2048];
    loop {
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => raw.extend_from_slice(&buf[..n]),
            Err(err)
                if err.kind() == std::io::ErrorKind::WouldBlock
                    || err.kind() == std::io::ErrorKind::TimedOut =>
            {
                break;
            }
            Err(err) => panic!("digest read: {err}"),
        }
        if let Some(end) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            let headers = String::from_utf8_lossy(&raw[..end]);
            let length = headers.lines().find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().ok())
                    .flatten()
            });
            if let Some(length) = length {
                if raw.len() >= end + 4 + length {
                    break;
                }
            }
        }
    }
    String::from_utf8_lossy(&raw).into_owned()
}

fn read_http_headers(stream: &mut std::net::TcpStream) -> String {
    use std::io::Read;
    let mut raw = Vec::new();
    let mut buf = [0u8; 1024];
    loop {
        let n = stream.read(&mut buf).expect("header read");
        if n == 0 {
            break;
        }
        raw.extend_from_slice(&buf[..n]);
        if let Some(end) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            let headers = String::from_utf8_lossy(&raw[..end + 4]).into_owned();
            let length = headers.lines().find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().ok())
                    .flatten()
            });
            if let Some(length) = length {
                let mut body_have = raw.len().saturating_sub(end + 4);
                while body_have < length {
                    let n = stream.read(&mut buf).expect("challenge body");
                    if n == 0 {
                        break;
                    }
                    body_have += n;
                }
            }
            return headers;
        }
    }
    String::from_utf8_lossy(&raw).into_owned()
}

fn presigned_get(
    addr: std::net::SocketAddr,
    bucket: &str,
    key: &str,
    access_key: &str,
    secret: &str,
) -> support::s3::HttpResponse {
    let (amz_date, credential_date) = spacestorage_handler_s3::amz_now();
    let path = format!("/{bucket}/{key}");
    let query = spacestorage_handler_s3::sign_presigned_query(
        secret,
        access_key,
        "GET",
        &path,
        "",
        "127.0.0.1",
        &amz_date,
        &credential_date,
        "us-east-1",
        60,
        None,
    );
    support::s3::http_roundtrip(
        addr,
        &format!("GET {path}?{query} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n"),
        b"",
    )
    .expect("presigned get")
}

fn session_get(addr: std::net::SocketAddr, cookie: &str) -> (u16, String) {
    use std::io::{Read, Write};
    let mut stream = std::net::TcpStream::connect(addr).expect("session connect");
    let req = format!(
        "GET /v1/auth/session HTTP/1.1\r\nHost: 127.0.0.1\r\nCookie: ss_session={cookie}\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(req.as_bytes()).expect("session write");
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).expect("session read");
    let text = String::from_utf8_lossy(&raw).into_owned();
    let status = text
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok())
        .unwrap_or(0);
    (status, text)
}

#[test]
fn presigned_s3_refused_after_disable() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let root = tempfile::tempdir().expect("temp root");
    let mut cluster = boot_three_production(&root);
    let admin = cluster.admin(0);
    admin.provision_tenant_principal_via_admin("presigna", "pw-pre", "demo");
    create_access_key(&cluster, "presigna", "demo", "AKIAPRE031", "secret-pre");
    let s3 = cluster.s3_addr(0);
    let wait = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        match support::s3::signed_put_object(s3, "demo", "pre-obj", b"v", "AKIAPRE031", "secret-pre") {
            Ok(resp) if (200..300).contains(&resp.status) => break,
            _ if std::time::Instant::now() > wait => panic!("presign fixture put never succeeded"),
            _ => std::thread::sleep(std::time::Duration::from_millis(200)),
        }
    }
    let before = presigned_get(s3, "demo", "pre-obj", "AKIAPRE031", "secret-pre");
    assert!(
        (200..300).contains(&before.status),
        "presigned GET before disable: {} {}",
        before.status,
        String::from_utf8_lossy(before.body())
    );
    disable_principal(&cluster, "presigna", "pw-pre", "demo");
    let after = presigned_get(cluster.s3_addr(1), "demo", "pre-obj", "AKIAPRE031", "secret-pre");
    let body = String::from_utf8_lossy(after.body());
    assert!(
        after.status == 403 || after.status == 401,
        "presigned GET after disable must be refused: {} {body}",
        after.status
    );
}

#[test]
fn webdav_digest_refused_after_disable() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let root = tempfile::tempdir().expect("temp root");
    let mut cluster = boot_three_production(&root);
    cluster
        .admin(0)
        .provision_tenant_principal_via_admin("digesta", "pw-dig", "demo");
    let put = support::webdav::basic_put_provisioned(
        cluster.webdav_addr(0),
        "digesta",
        "pw-dig",
        "obj/dig",
        b"v",
    )
    .expect("digest fixture");
    assert!((200..300).contains(&put.status), "digest fixture put {}", put.status);
    let (before, before_body) = digest_get(cluster.webdav_addr(0), "digesta", "pw-dig", "/obj/dig");
    assert_eq!(before, 200, "Digest GET before disable: {before_body}");
    disable_principal(&cluster, "digesta", "pw-dig", "demo");
    let (after, body) = digest_get(cluster.webdav_addr(1), "digesta", "pw-dig", "/obj/dig");
    assert_eq!(after, 401, "Digest GET after disable must be refused: {body}");
}

#[test]
fn admin_session_refused_after_principal_disable() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let root = tempfile::tempdir().expect("temp root");
    let mut cluster = boot_three_production(&root);
    cluster
        .admin(0)
        .provision_tenant_principal_via_admin("sessdis", "pw-sess", "demo");
    let (cookie, _csrf) = cluster
        .admin(0)
        .password_login_with_csrf("sessdis", "pw-sess")
        .expect("tenant session login");
    let (before, before_body) = session_get(cluster.admin_addr(0), &cookie);
    assert_eq!(before, 200, "session before disable: {before_body}");
    disable_principal(&cluster, "sessdis", "pw-sess", "demo");
    let (after, after_body) = session_get(cluster.admin_addr(1), &cookie);
    assert!(
        after == 401 || after == 403,
        "disabled principal session must be refused on survivor: {after} {after_body}"
    );
}

#[test]
fn absent_principal_refused_on_survivor() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let root = tempfile::tempdir().expect("temp root");
    let mut cluster = boot_three_production(&root);
    cluster
        .admin(0)
        .provision_tenant_principal_via_admin("gone031", "pw-gone", "demo");
    let wait = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        match support::redis::auth_only(cluster.redis_addr(1), "gone031", "pw-gone") {
            Ok(()) => break,
            Err(_) if std::time::Instant::now() > wait => {
                panic!("survivor never accepted provisioned principal")
            }
            Err(_) => std::thread::sleep(std::time::Duration::from_millis(200)),
        }
    }
    let token = cluster.admin_token().to_string();
    let deleted = cluster
        .admin(0)
        .delete_with_bearer("/v1/principals/gone031", &token);
    assert!(
        (200..300).contains(&deleted.status),
        "delete principal → {} {}",
        deleted.status,
        deleted.text()
    );
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        if support::redis::auth_only(cluster.redis_addr(1), "gone031", "pw-gone").is_err() {
            break;
        }
        if std::time::Instant::now() > deadline {
            panic!("survivor still accepted a principal absent from cluster state");
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
}

fn rotate_principal_password(cluster: &Cluster, login: &str, password: &str, namespace: &str) {
    let body = serde_json::json!({
        "login": login,
        "password": password,
        "namespace": namespace,
        "enabled": true,
    });
    let raw = serde_json::to_vec(&body).expect("rotate json");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        for index in 0..3 {
            let reply = cluster
                .admin(index)
                .try_post("/v1/principals", &raw, std::time::Duration::from_secs(5))
                .expect("rotate post");
            if (200..300).contains(&reply.status) {
                return;
            }
            if reply.status != 409 {
                panic!("rotate {login} → {} {}", reply.status, reply.text());
            }
        }
        if std::time::Instant::now() > deadline {
            panic!("rotate {login}: no leader accepted within 30s");
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
}

/// `031` edge / `014` FR-016: password rotation refuses the next request on an
/// already-authenticated session, without a daemon restart.
#[test]
fn password_rotation_refuses_next_session_request() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let root = tempfile::tempdir().expect("temp root");
    let mut cluster = boot_three_production(&root);
    let admin = cluster.admin(0);
    admin.provision_tenant_principal_via_admin("rot031a", "pw-old", "demo");
    admin.op(&serde_json::json!({"op": "namespace_create", "name": "otherrot"}));
    admin.provision_tenant_principal_via_admin("rot031b", "pw-b", "otherrot");

    let wait = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        match support::redis::auth_only(cluster.redis_addr(0), "rot031a", "pw-old") {
            Ok(()) => break,
            Err(err) if std::time::Instant::now() > wait => panic!("redis auth before rotate: {err}"),
            Err(_) => std::thread::sleep(std::time::Duration::from_millis(200)),
        }
    }

    let mut redis_live = std::net::TcpStream::connect(cluster.redis_addr(0)).expect("redis");
    redis_live
        .set_read_timeout(Some(std::time::Duration::from_secs(5)))
        .ok();
    redis_roundtrip(&mut redis_live, &["AUTH", "rot031a", "pw-old"]).expect("redis auth");
    let pushed = redis_roundtrip(&mut redis_live, &["LPUSH", "rot-block", "v"]).expect("lpush");
    assert!(pushed.contains('1') || pushed.starts_with(':'), "lpush: {pushed}");
    let mut pg_live = support::postgresql::PgClient::connect_as(
        cluster.postgresql_addr(0),
        "rot031a",
        "pw-old",
        "demo",
    )
    .expect("pg");
    assert!(pg_live.query("SELECT 1").expect("pg query").error.is_none());
    let mut cql_live = support::cassandra::CqlClient::connect_as(
        cluster.cassandra_addr(0),
        "rot031a",
        "pw-old",
        Some("demo"),
    )
    .expect("cql");
    cql_live
        .query("SELECT keyspace_name FROM system_schema.keyspaces", 1)
        .expect("cql query");
    let mut mongo_live = support::mongodb::MongoSession::connect_as(
        cluster.mongodb_addr(0),
        support::mongodb::MongoCreds {
            login: "rot031a",
            password: "pw-old",
            auth_source: "demo",
        },
    )
    .expect("mongo");
    assert_eq!(
        mongo_live.command("demo", doc! { "ping": 1i32 }).get_f64("ok").unwrap_or(0.0),
        1.0
    );

    rotate_principal_password(&cluster, "rot031a", "pw-new", "demo");

    let redis_denied = redis_roundtrip(&mut redis_live, &["GET", "rot-block"]).expect("redis after rotate");
    assert!(
        redis_denied.contains("NOAUTH"),
        "rotated Redis session must refuse the next command: {redis_denied}"
    );
    let block_denied = redis_roundtrip(&mut redis_live, &["BLPOP", "rot-block", "1"]).expect("blpop after rotate");
    assert!(
        block_denied.contains("NOAUTH"),
        "rotated Redis session must not run BLPOP: {block_denied}"
    );
    let pg_denied = pg_live.query("SELECT 1");
    assert!(
        pg_denied.as_ref().err().is_some()
            || pg_denied.as_ref().ok().is_some_and(|result| result.error.is_some()),
        "rotated PostgreSQL session must refuse the next query: {pg_denied:?}"
    );
    assert!(
        cql_live
            .query("SELECT keyspace_name FROM system_schema.keyspaces", 1)
            .is_err(),
        "rotated Cassandra session must refuse the next query"
    );
    let mongo_denied = mongo_live.command("demo", doc! { "ping": 1i32 });
    assert_ne!(
        mongo_denied.get_f64("ok").unwrap_or(0.0),
        1.0,
        "rotated MongoDB session must refuse the next command: {mongo_denied:?}"
    );

    support::redis::auth_only(cluster.redis_addr(0), "rot031a", "pw-new").expect("new password");
    assert!(
        support::redis::auth_only(cluster.redis_addr(0), "rot031a", "pw-old").is_err(),
        "old password must not authenticate"
    );
    let other = support::webdav::basic_put_provisioned(
        cluster.webdav_addr(0),
        "rot031b",
        "pw-b",
        "obj/rot-other",
        b"b",
    )
    .expect("other");
    assert!(
        (200..300).contains(&other.status),
        "unrelated principal must remain usable after rotation: {}",
        other.status
    );
}

/// Blocking Redis verbs skip the normal dispatcher. Disable must still refuse
/// the next `BLPOP` without returning list data.
#[test]
fn disable_principal_refuses_next_redis_blocking_command() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let root = tempfile::tempdir().expect("temp root");
    let mut cluster = boot_three_production(&root);
    cluster
        .admin(0)
        .provision_tenant_principal_via_admin("blk031", "pw-blk", "demo");
    let wait = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        match support::redis::auth_only(cluster.redis_addr(0), "blk031", "pw-blk") {
            Ok(()) => break,
            Err(err) if std::time::Instant::now() > wait => panic!("redis auth: {err}"),
            Err(_) => std::thread::sleep(std::time::Duration::from_millis(200)),
        }
    }
    let mut redis_live = std::net::TcpStream::connect(cluster.redis_addr(0)).expect("redis");
    redis_live
        .set_read_timeout(Some(std::time::Duration::from_secs(5)))
        .ok();
    redis_roundtrip(&mut redis_live, &["AUTH", "blk031", "pw-blk"]).expect("auth");
    redis_roundtrip(&mut redis_live, &["LPUSH", "blk-list", "secret"]).expect("lpush");
    disable_principal(&cluster, "blk031", "pw-blk", "demo");
    let ping = redis_roundtrip(&mut redis_live, &["PING"]).expect("ping after disable");
    assert!(
        ping.contains("NOAUTH"),
        "disabled Redis session must refuse PING: {ping}"
    );
    let denied = redis_roundtrip(&mut redis_live, &["BLPOP", "blk-list", "1"]).expect("blpop");
    assert!(
        denied.contains("NOAUTH"),
        "disabled Redis session must refuse BLPOP: {denied}"
    );
    assert!(
        !denied.contains("secret"),
        "disabled BLPOP must not return list data: {denied}"
    );
}

#[cfg(feature = "clickhouse")]
fn clickhouse_native_reply_ok(reply: &[u8], context: &str) {
    assert_ne!(
        reply.first(),
        Some(&2),
        "{context}: native exception packet: {reply:?}"
    );
    let text = String::from_utf8_lossy(reply);
    assert!(
        !text.contains("not found"),
        "{context}: must not scan a missing implicit table: {text}"
    );
}

#[cfg(feature = "clickhouse")]
#[test]
fn production_profile_clickhouse_constant_select_survives_new_connections() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let root = tempfile::tempdir().expect("temp root");
    let ports: Vec<(u16, u16)> = (0..3)
        .map(|_| {
            (
                support::cluster::free_port(),
                support::cluster::free_port(),
            )
        })
        .collect();
    let extras = std::array::from_fn(|index| {
        let (native, http) = ports[index];
        format!(
            "entrypoint clickhouse {{ address 127.0.0.1; port {native}; handler clickhouse; plaintext; }}\n\
             entrypoint clickhouse-http {{ address 127.0.0.1; port {http}; handler clickhouse-http; plaintext; }}\n"
        )
    });
    let cluster = boot_three_production_with_extras(&root, extras);
    cluster
        .admin(0)
        .provision_tenant_principal_via_admin("chsel031", "pw-chsel", "demo");
    let http_addr = std::net::SocketAddr::from(([127, 0, 0, 1], ports[0].1));
    let native_addr = std::net::SocketAddr::from(([127, 0, 0, 1], ports[0].0));
    let basic = format!("Basic {}", base64_encode(b"chsel031:pw-chsel"));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let mut native_live = None;
    loop {
        let http_ok = clickhouse_http_request(
            http_addr,
            "/?database=demo&query=SELECT%201",
            &[("Authorization", basic.as_str())],
            b"",
        );
        let native_ok = clickhouse_native_hello(native_addr, "demo", "chsel031", "pw-chsel");
        if native_live.is_none() {
            if let Ok(stream) = clickhouse_native_open(native_addr, "demo", "chsel031", "pw-chsel")
            {
                native_live = Some(stream);
            }
        }
        let qwp_ok = native_live.as_mut().and_then(|stream| {
            clickhouse_native_query_with_parameters(stream, "SELECT 1")
                .ok()
                .filter(|reply| reply.first() != Some(&2))
        });
        match (http_ok, native_ok, qwp_ok) {
            (Ok((200, body)), Ok(reply), Some(_)) if reply.first() == Some(&0) => {
                assert!(
                    body.trim() == "1" || body.contains('1'),
                    "HTTP SELECT 1 body: {body}"
                );
                break;
            }
            (http_ok, native_ok, qwp_ok) if std::time::Instant::now() > deadline => {
                panic!(
                    "clickhouse constant SELECT readiness: http={http_ok:?} native={native_ok:?} qwp={qwp_ok:?}"
                )
            }
            _ => std::thread::sleep(std::time::Duration::from_millis(200)),
        }
    }
    let mut native_live = native_live.expect("native live");
    for round in 0..24 {
        let _extra_native = clickhouse_native_open(native_addr, "demo", "chsel031", "pw-chsel")
            .unwrap_or_else(|error| panic!("extra native connection {round}: {error}"));
        let (status, body) = clickhouse_http_request(
            http_addr,
            "/?database=demo&query=SELECT%201",
            &[("Authorization", basic.as_str())],
            b"",
        )
        .unwrap_or_else(|error| panic!("http SELECT 1 round {round}: {error}"));
        assert_eq!(status, 200, "http round {round}: {body}");
        assert!(
            body.trim() == "1" || body.contains('1'),
            "http round {round} body: {body}"
        );
        for (label, reply) in [
            (
                "query",
                clickhouse_native_query(&mut native_live, "SELECT 1")
                    .unwrap_or_else(|e| panic!("native query round {round}: {e}")),
            ),
            (
                "query_with_parameters",
                clickhouse_native_query_with_parameters(&mut native_live, "SELECT 1").unwrap_or_else(
                    |e| panic!("native QueryWithParameters round {round}: {e}"),
                ),
            ),
        ] {
            clickhouse_native_reply_ok(&reply, &format!("{label} round {round}"));
        }
    }
}

#[cfg(feature = "clickhouse")]
#[test]
fn disable_principal_refuses_next_clickhouse_request() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let root = tempfile::tempdir().expect("temp root");
    let ports: Vec<(u16, u16)> = (0..3)
        .map(|_| {
            (
                support::cluster::free_port(),
                support::cluster::free_port(),
            )
        })
        .collect();
    let extras = std::array::from_fn(|index| {
        let (native, http) = ports[index];
        format!(
            "entrypoint clickhouse {{ address 127.0.0.1; port {native}; handler clickhouse; plaintext; }}\n\
             entrypoint clickhouse-http {{ address 127.0.0.1; port {http}; handler clickhouse-http; plaintext; }}\n"
        )
    });
    let mut cluster = boot_three_production_with_extras(&root, extras);
    let admin = cluster.admin(0);
    admin.provision_tenant_principal_via_admin("chdisa", "pw-cha", "demo");
    admin.op(&serde_json::json!({"op": "namespace_create", "name": "otherch"}));
    admin.provision_tenant_principal_via_admin("chdisb", "pw-chb", "otherch");
    let http_addr = std::net::SocketAddr::from(([127, 0, 0, 1], ports[0].1));
    let native_addr = std::net::SocketAddr::from(([127, 0, 0, 1], ports[0].0));
    let basic_a = format!("Basic {}", base64_encode(b"chdisa:pw-cha"));
    let basic_b = format!("Basic {}", base64_encode(b"chdisb:pw-chb"));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        let http_ok = clickhouse_http_request(
            http_addr,
            "/?database=demo&query=SELECT%201",
            &[("Authorization", basic_a.as_str())],
            b"",
        );
        let native_ok = clickhouse_native_hello(native_addr, "demo", "chdisa", "pw-cha");
        let mut probe =
            clickhouse_native_open(native_addr, "demo", "chdisa", "pw-cha").ok();
        let qwp_ok = probe.as_mut().and_then(|stream| {
            clickhouse_native_query_with_parameters(stream, "SELECT 1")
                .ok()
                .filter(|reply| reply.first() != Some(&2))
        });
        match (http_ok, native_ok, qwp_ok) {
            (Ok((200, _)), Ok(reply), Some(_)) if reply.first() == Some(&0) => break,
            (http_ok, native_ok, qwp_ok) if std::time::Instant::now() > deadline => {
                panic!(
                    "clickhouse auth before disable: http={http_ok:?} native={native_ok:?} qwp={qwp_ok:?}"
                )
            }
            _ => std::thread::sleep(std::time::Duration::from_millis(200)),
        }
    }
    let mut native_live =
        clickhouse_native_open(native_addr, "demo", "chdisa", "pw-cha").expect("native live");
    {
        use std::io::{Read, Write};
        native_live.write_all(&[4]).expect("native ping before disable");
        native_live.flush().expect("flush ping");
        let mut ping_buf = [0u8; 8];
        let ping_n = native_live.read(&mut ping_buf).expect("pong before disable");
        assert!(
            ping_n > 0 && ping_buf[0] == 4,
            "native Ping must succeed before disable: {:?}",
            &ping_buf[..ping_n]
        );
    }
    let before = clickhouse_native_query_with_parameters(&mut native_live, "SELECT 1")
        .expect("native query before disable");
    assert_ne!(
        before.first(),
        Some(&2),
        "parameterized native query must succeed before disable: {before:?}"
    );
    disable_principal(&cluster, "chdisa", "pw-cha", "demo");
    {
        use std::io::{Read, Write};
        let _ = native_live.write_all(&[4]);
        let _ = native_live.flush();
        let mut ping_buf = [0u8; 64];
        let ping_n = native_live.read(&mut ping_buf).unwrap_or(0);
        assert!(
            ping_n == 0 || ping_buf[0] != 4,
            "disabled principal must not receive Pong: {:?}",
            &ping_buf[..ping_n]
        );
    }
    // Disable closes the native session after the refused Ping. A following
    // QueryWithParameters must not succeed: closed socket, empty reply, or exception.
    match clickhouse_native_query_with_parameters(&mut native_live, "SELECT 1") {
        Ok(after) => assert!(
            after.is_empty() || after.first() == Some(&2),
            "disabled principal must not execute QueryWithParameters on the open session: {after:?}"
        ),
        Err(error) => assert!(
            matches!(
                error.kind(),
                std::io::ErrorKind::UnexpectedEof
                    | std::io::ErrorKind::ConnectionReset
                    | std::io::ErrorKind::BrokenPipe
                    | std::io::ErrorKind::TimedOut
            ),
            "disabled native session read failed unexpectedly: {error}"
        ),
    }
    // QueryWithParameters already refused and the handler closes the session.
    // A following Query must not succeed: either the socket is closed or the
    // next packet is an exception.
    match clickhouse_native_query(&mut native_live, "SELECT 1") {
        Ok(plain) => assert!(
            plain.is_empty() || plain.first() == Some(&2),
            "disabled principal must not execute Query on the open session: {plain:?}"
        ),
        Err(error) => assert!(
            matches!(
                error.kind(),
                std::io::ErrorKind::UnexpectedEof
                    | std::io::ErrorKind::ConnectionReset
                    | std::io::ErrorKind::BrokenPipe
                    | std::io::ErrorKind::TimedOut
            ),
            "disabled native session read failed unexpectedly: {error}"
        ),
    }
    let (status, body) = clickhouse_http_request(
        http_addr,
        "/?database=demo&query=SELECT%201",
        &[("Authorization", basic_a.as_str())],
        b"",
    )
    .expect("clickhouse http retry");
    assert!(
        status == 401 || status == 403,
        "disabled ClickHouse HTTP principal must be refused: {status} {body}"
    );
    let native = clickhouse_native_hello(native_addr, "demo", "chdisa", "pw-cha")
        .expect("clickhouse native retry");
    assert_ne!(
        native.first(),
        Some(&0),
        "disabled ClickHouse native principal must not receive a server hello"
    );
    // ClickHouse and Redis listeners are bound to the starter namespace, and
    // only one enabled tenant principal may bind that namespace. The unrelated
    // principal stays usable on WebDAV, which binds the credential namespace.
    let _ = basic_b;
    let other = support::webdav::basic_put_provisioned(
        cluster.webdav_addr(0),
        "chdisb",
        "pw-chb",
        "obj/ch-other",
        b"b",
    )
    .expect("other webdav");
    assert!(
        (200..300).contains(&other.status),
        "unrelated principal must remain usable: {}",
        other.status
    );
}
