//! Three-process durable quorum: write TWO, kill the coordinator, QUORUM read.
//!
//! Run: `cargo test -p spacestoraged --test operational_cluster_data`

#![cfg(unix)]

#[path = "support/mod.rs"]
mod support;

use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use support::cluster::{BOOT_TIMEOUT, Cluster, NodePlan, roster_members};
use support::redis;

static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[test]
fn three_process_quorum_set_survives_coordinator_sigkill() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let root = tempfile::tempdir().expect("temp root");
    let mut cluster = boot_three(&root);

    let writer = 0usize;
    let redis_w = cluster.redis_addr(writer);
    redis::set(redis_w, "k", "v1")
        .unwrap_or_else(|e| cluster.panic_with_logs(&format!("SET: {e}")));

    // Kill the coordinator that accepted the write.
    cluster.sigkill(writer);

    let survivor = 1usize;
    let deadline = Instant::now() + Duration::from_secs(45);
    let mut last = String::new();
    loop {
        match redis::get_with_consistency(cluster.redis_addr(survivor), "k", "quorum") {
            Ok(Some(v)) if v == "v1" => break,
            Ok(other) => last = format!("got {other:?}"),
            Err(e) => last = e,
        }
        if Instant::now() > deadline {
            cluster.panic_with_logs(&format!(
                "survivor {} must QUORUM-read v1 after coordinator kill: {last}",
                cluster.name(survivor)
            ));
        }
        std::thread::sleep(Duration::from_millis(200));
    }

    cluster.restart(writer);
    cluster.wait_ready(writer);
    let deadline = Instant::now() + BOOT_TIMEOUT;
    loop {
        match redis::get_with_consistency(cluster.redis_addr(writer), "k", "quorum") {
            Ok(Some(v)) if v == "v1" => return,
            Ok(other) => last = format!("got {other:?}"),
            Err(e) => last = e,
        }
        if Instant::now() > deadline {
            cluster.panic_with_logs(&format!("restarted coordinator must still read v1: {last}"));
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

#[test]
fn three_process_two_fails_with_one_replica() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let root = tempfile::tempdir().expect("temp root");
    let mut cluster = boot_three(&root);

    redis::set(cluster.redis_addr(0), "keep", "yes")
        .unwrap_or_else(|e| cluster.panic_with_logs(&format!("baseline SET: {e}")));

    cluster.sigkill(1);
    cluster.sigkill(2);

    // With one process left, write TWO cannot be satisfied.
    let err = redis::set(cluster.redis_addr(0), "new", "no")
        .expect_err("SET at TWO with one replica must fail");
    assert!(!err.is_empty(), "failed SET must surface an error: {err}");

    let kept = redis::get(cluster.redis_addr(0), "keep")
        .unwrap_or_else(|e| cluster.panic_with_logs(&format!("GET keep: {e}")));
    assert_eq!(kept.as_deref(), Some("yes"));
}

fn boot_three(root: &tempfile::TempDir) -> Cluster {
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

    let joiners = vec![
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
    ];
    for index in cluster.spawn_all(&joiners) {
        cluster.wait_ready(index);
    }

    let roster = admin_a.membership();
    let members = roster_members(&roster);
    let id = |name: &str| -> String {
        members
            .iter()
            .find(|(node_name, _, _)| node_name == name)
            .map(|(_, id, _)| id.clone())
            .unwrap_or_else(|| panic!("{name} missing from {members:?}"))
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
    let voters = admin_a.voter_ids();
    assert_eq!(
        BTreeSet::from_iter(voters),
        BTreeSet::from([id_a, id_b, id_c])
    );
    // `030` phase 3: the destination container and its placement are committed
    // metadata; there is no starter-namespace fabrication branch.
    cluster.create_committed_container("demo", "redis", "kv", &[0, 1, 2]);
    cluster
}
