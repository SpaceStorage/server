//! Three-process replica drain + drop proof (029 SC-001).

#![cfg(unix)]

#[path = "support/mod.rs"]
mod support;

use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use support::cluster::{Admin, BOOT_TIMEOUT, Cluster, NodePlan, roster_members};
use support::redis;

static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[test]
fn three_process_replica_drain_drop_and_quorum_read() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let root = tempfile::tempdir().expect("temp root");
    let (cluster, ids) = boot_three(&root);
    let admin = cluster.admin(0);

    redis::set(cluster.redis_addr(0), "drain-key", "before-drain")
        .unwrap_or_else(|e| cluster.panic_with_logs(&format!("baseline SET: {e}")));

    let status_before = admin
        .replica_drain_status("demo", "redis")
        .unwrap_or_else(|e| cluster.panic_with_logs(&e));
    let gen_before = status_before["generation"].as_u64().unwrap_or(0);
    let replicas_before: BTreeSet<String> = replica_id_set(&status_before);

    let drop_two = vec![ids.a.clone(), ids.b.clone()];
    let err = admin
        .try_op(&serde_json::json!({
            "op": "replica_set_change",
            "namespace": "demo",
            "container": "redis",
            "replicas": drop_two,
        }))
        .expect("drop request");
    assert_eq!(err.status, 409, "undrained drop: {}", err.text());
    assert_eq!(err.json()["code"].as_str(), Some("replica_drain_required"));
    let after_refuse = admin
        .replica_drain_status("demo", "redis")
        .unwrap_or_else(|e| cluster.panic_with_logs(&e));
    assert_eq!(replica_id_set(&after_refuse), replicas_before);

    admin
        .replica_drain("demo", "redis", &ids.c)
        .unwrap_or_else(|e| cluster.panic_with_logs(&e));

    let full_set = vec![ids.a.clone(), ids.b.clone(), ids.c.clone()];
    admin
        .replica_set_change("demo", "redis", &full_set)
        .unwrap_or_else(|e| cluster.panic_with_logs(&e));

    let complete = poll_drain_complete(&admin, &cluster, Duration::from_secs(120));
    assert_eq!(complete["plan"]["replica_phase"].as_str(), Some("complete"));

    admin
        .replica_set_change("demo", "redis", &drop_two)
        .unwrap_or_else(|e| cluster.panic_with_logs(&e));

    let after_drop = admin
        .replica_drain_status("demo", "redis")
        .unwrap_or_else(|e| cluster.panic_with_logs(&e));
    assert!(after_drop["generation"].as_u64().unwrap_or(0) > gen_before);
    let replicas_after = replica_id_set(&after_drop);
    assert!(!replicas_after.contains(&ids.c));
    assert_eq!(replicas_after.len(), 2);
    assert!(after_drop["plan"].is_null());

    let deadline = Instant::now() + Duration::from_secs(45);
    let mut last = String::new();
    loop {
        match redis::get_with_consistency(cluster.redis_addr(1), "drain-key", "quorum") {
            Ok(Some(v)) if v == "before-drain" => break,
            Ok(other) => last = format!("got {other:?}"),
            Err(e) => last = e,
        }
        if Instant::now() > deadline {
            cluster.panic_with_logs(&format!("QUORUM read after drop failed: {last}"));
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

#[test]
fn replica_undrain_before_drop_clears_plan() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let root = tempfile::tempdir().expect("temp root");
    let (cluster, ids) = boot_three(&root);
    let admin = cluster.admin(0);
    redis::set(cluster.redis_addr(0), "k", "v").expect("set");
    admin.replica_drain("demo", "redis", &ids.c).expect("drain");
    admin
        .replica_undrain("demo", "redis", &ids.c)
        .expect("undrain");
    let st = admin.replica_drain_status("demo", "redis").expect("status");
    assert!(st["plan"].is_null());
}

#[test]
fn replica_undrain_refused_after_drop() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let root = tempfile::tempdir().expect("temp root");
    let (cluster, ids) = boot_three(&root);
    let admin = cluster.admin(0);
    redis::set(cluster.redis_addr(0), "k", "v").expect("set");
    admin.replica_drain("demo", "redis", &ids.c).expect("drain");
    poll_drain_complete(&admin, &cluster, Duration::from_secs(120));
    admin
        .replica_set_change("demo", "redis", &[ids.a.clone(), ids.b.clone()])
        .expect("drop");
    let err = admin
        .try_op(&serde_json::json!({
            "op": "replica_undrain",
            "namespace": "demo",
            "container": "redis",
            "node_id": ids.c,
        }))
        .expect("undrain");
    assert_eq!(err.status, 409);
    assert_eq!(err.json()["code"].as_str(), Some("replica_undrain_refused"));
}

#[test]
fn second_replica_drain_returns_placement_plan_conflict() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let root = tempfile::tempdir().expect("temp root");
    let (cluster, ids) = boot_three(&root);
    let admin = cluster.admin(0);
    redis::set(cluster.redis_addr(0), "k", "v").expect("set");
    admin
        .replica_drain("demo", "redis", &ids.c)
        .expect("first drain");
    let err = admin
        .try_op(&serde_json::json!({
            "op": "replica_drain",
            "namespace": "demo",
            "container": "redis",
            "node_id": ids.c,
        }))
        .expect("second drain");
    assert_eq!(err.status, 409, "{}", err.text());
    let body = err.json();
    assert_eq!(body["code"].as_str(), Some("placement_plan_conflict"));
    assert_eq!(body["details"]["active_plan"].as_str(), Some("drain"));
}

struct NodeIds {
    a: String,
    b: String,
    c: String,
}

fn boot_three(root: &tempfile::TempDir) -> (Cluster, NodeIds) {
    let mut cluster = Cluster::create(root.path());
    let bootstrap = NodePlan {
        name: "db-a".into(),
        az: "a".into(),
        bootstrap: true,
        seed: None,
        join_token: None,
        production_profile: false,
            transport: support::cluster::TransportLabOptions::default(),
    limit_lab: support::cluster::ProtocolLimitLabOptions::default(),
    };
    let a = cluster.spawn(&bootstrap);
    cluster.wait_ready(a);
    let admin_a = cluster.admin(a);
    for index in cluster.spawn_all(&[
        NodePlan {
            name: "db-b".into(),
            az: "b".into(),
            bootstrap: false,
            seed: Some("db-a".into()),
            join_token: Some(admin_a.mint_join_token("db-b")),
        production_profile: false,
            transport: support::cluster::TransportLabOptions::default(),
        limit_lab: support::cluster::ProtocolLimitLabOptions::default(),
        },
        NodePlan {
            name: "db-c".into(),
            az: "c".into(),
            bootstrap: false,
            seed: Some("db-a".into()),
            join_token: Some(admin_a.mint_join_token("db-c")),
        production_profile: false,
            transport: support::cluster::TransportLabOptions::default(),
        limit_lab: support::cluster::ProtocolLimitLabOptions::default(),
        },
    ]) {
        cluster.wait_ready(index);
    }
    let members = roster_members(&admin_a.membership());
    let id = |name: &str| -> String {
        members
            .iter()
            .find(|(n, _, _)| n == name)
            .map(|(_, uuid, _)| uuid.clone())
            .unwrap_or_else(|| panic!("{name} missing"))
    };
    let id_a = id("db-a");
    let id_b = id("db-b");
    let id_c = id("db-c");
    admin_a.admit_member(
        &id_b,
        "db-b",
        &cluster.internode_address(cluster.index_of("db-b")),
        &cluster.replication_address(cluster.index_of("db-b")),
        "lab",
    );
    admin_a.admit_member(
        &id_c,
        "db-c",
        &cluster.internode_address(cluster.index_of("db-c")),
        &cluster.replication_address(cluster.index_of("db-c")),
        "lab",
    );
    admin_a.set_voters(&[id_a.clone(), id_b.clone(), id_c.clone()]);
    // `030` phase 3: committed destination container + generation-1 placement.
    cluster.create_committed_container("demo", "redis", "kv", &[0, 1, 2]);
    (
        cluster,
        NodeIds {
            a: id_a,
            b: id_b,
            c: id_c,
        },
    )
}

fn replica_id_set(status: &serde_json::Value) -> BTreeSet<String> {
    status["replicas"]
        .as_array()
        .unwrap_or(&Vec::new())
        .iter()
        .filter_map(|v| v.as_str().map(str::to_string))
        .collect()
}

fn poll_drain_complete(admin: &Admin, cluster: &Cluster, timeout: Duration) -> serde_json::Value {
    let deadline = Instant::now() + timeout;
    let mut last = String::new();
    loop {
        match admin.replica_drain_status("demo", "redis") {
            Ok(st) => {
                if st["plan"]["replica_phase"].as_str() == Some("complete") {
                    return st;
                }
                last = st.to_string();
            }
            Err(e) => last = e,
        }
        if Instant::now() > deadline {
            cluster.panic_with_logs(&format!("drain did not reach complete; last: {last}"));
        }
        std::thread::sleep(Duration::from_millis(300));
    }
}
