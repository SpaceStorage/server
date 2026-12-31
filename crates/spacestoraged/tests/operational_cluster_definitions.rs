//! Committed container definitions and placement (030 phase 3 / SC-005).
//!
//! Run: `cargo test -p spacestoraged --test operational_cluster_definitions`

#![cfg(unix)]

#[path = "support/mod.rs"]
mod support;

use std::collections::BTreeSet;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use support::cluster::{Cluster, NodePlan, boot_two_eligible, roster_members};
use support::redis;

static SERIAL: Mutex<()> = Mutex::new(());

fn serial() -> std::sync::MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(|poison| poison.into_inner())
}

fn container_described(body: &serde_json::Value, name: &str) -> bool {
    body["containers"]
        .as_array()
        .is_some_and(|rows| rows.iter().any(|row| row["name"].as_str() == Some(name)))
}

#[test]
fn case_1_create_on_a_describe_write_and_read_survive_sigkill() {
    let _guard = serial();
    let root = tempfile::tempdir().expect("temp root");
    let mut cluster = boot_three(&root);
    let admin_a = cluster.admin(0);

    // Create on A through the committed console/ensure path. B and C only know
    // the container after the committed definition reaches their cluster state
    // and is projected into their local catalog.
    admin_a.console_create("demo", "redis", "kv");
    cluster.wait_container_described(1, "demo", "redis");
    cluster.wait_container_described(2, "demo", "redis");

    // Write a row through the committed container at the configured TWO.
    redis::set_with_consistency(cluster.redis_addr(0), "sc005-key", "sc005-value", "two")
        .unwrap_or_else(|e| cluster.panic_with_logs(&format!("SET at TWO on A: {e}")));

    // Kill the creating process: the committed definition and the row must be
    // readable on a survivor before any restart.
    cluster.sigkill(0);
    let body = cluster.admin(1).namespace_describe("demo");
    assert!(
        container_described(&body, "redis"),
        "B must describe committed demo/redis after A is killed: {body}"
    );
    wait_for_quorum_read(&mut cluster, 1, "sc005-key", "sc005-value");

    // The generation-1 placement from creation is the pin the write used.
    let status = cluster
        .admin(1)
        .replica_drain_status("demo", "redis")
        .unwrap_or_else(|e| cluster.panic_with_logs(&format!("replica status on B: {e}")));
    assert_eq!(status["generation"].as_u64(), Some(1));
    assert_eq!(status["replicas"].as_array().map(Vec::len), Some(3));

    // Restart A, then read again on both A and B. The cluster log is the
    // authority for both the definition and its placement.
    cluster.restart(0);
    cluster.wait_ready(0);
    let restarted = cluster.admin(0).namespace_describe("demo");
    assert!(
        container_described(&restarted, "redis"),
        "restarted A must describe committed demo/redis: {restarted}"
    );
    assert!(container_described(
        &cluster.admin(1).namespace_describe("demo"),
        "redis"
    ));
    wait_for_quorum_read(&mut cluster, 1, "sc005-key", "sc005-value");
    wait_for_quorum_read(&mut cluster, 0, "sc005-key", "sc005-value");
}

#[test]
fn case_2_unsatisfiable_placement_refused_without_fallback_row() {
    let _guard = serial();
    let root = tempfile::tempdir().expect("temp root");
    let (cluster, _ids) = boot_two_eligible(root.path(), "defu");
    let admin = cluster.admin(0);

    // Two eligible durable members leave no RF 1/RF 3 initial placement. The
    // commit of the container identity must be refused by name, with no
    // fallback placement row and no SetReplicaList appended.
    let commit_before = admin.commit_index();
    let log_before = cluster.raft_log_text(0);
    let reply = admin
        .try_console_create("demo", "redis", "kv")
        .unwrap_or_else(|e| cluster.panic_with_logs(&e));
    assert_eq!(reply.status, 422, "create refusal: {}", reply.text());
    let body = reply.json();
    assert_eq!(body["code"].as_str(), Some("invalid"));
    assert!(
        body["message"]
            .as_str()
            .unwrap_or("")
            .contains("placement_unsatisfiable"),
        "refusal must name PlacementUnsatisfiable: {body}"
    );
    assert_eq!(
        admin.commit_index(),
        commit_before,
        "a refused placement commitment appends no Raft entry"
    );
    let log_after = cluster.raft_log_text(0);
    assert_eq!(log_after, log_before, "Raft log must be unchanged");
    assert!(!log_after.contains("upsert_container"));
    assert!(!log_after.contains("set_replica_list"));
    assert!(
        admin.replica_drain_status("demo", "redis").is_err(),
        "no committed placement row may be fabricated for the refused identity"
    );
    assert!(
        !container_described(&admin.namespace_describe("demo"), "redis"),
        "no committed container definition may appear after refusal"
    );
}

#[test]
fn case_2_cache_only_definition_is_not_created_and_write_is_refused() {
    let _guard = serial();
    let root = tempfile::tempdir().expect("temp root");
    let mut cluster = boot_three(&root);

    // Seed definitions.jsonl on A and restart it. The cache has no authority:
    // the container must not appear and a write to it must be refused with
    // container_not_committed (FR-012).
    cluster.seed_cached_definition(0, "demo", "redis");
    cluster.restart(0);
    cluster.wait_ready(0);
    let admin = cluster.admin(0);
    let described = admin.namespace_describe("demo");
    assert!(
        !container_described(&described, "redis"),
        "cache-only definition must not create a container: {described}"
    );

    let commit_before = admin.commit_index();
    let log_before = cluster.raft_log_text(0);
    let err = redis::set_with_consistency(cluster.redis_addr(0), "cache-only", "v", "two")
        .expect_err("a write to a cache-only definition must be refused");
    assert!(
        err.contains("container_not_committed"),
        "write must be refused as container_not_committed, got: {err}"
    );
    assert_eq!(
        admin.commit_index(),
        commit_before,
        "a refused write appends no Raft entry"
    );
    let log_after = cluster.raft_log_text(0);
    assert_eq!(log_after, log_before, "Raft log must be unchanged");
    assert!(!log_after.contains("upsert_container"));
    assert!(!log_after.contains("set_replica_list"));
    assert!(
        admin.replica_drain_status("demo", "redis").is_err(),
        "cache-only definition must not gain a placement row"
    );
    // Redis still runs its synchronous local ensure path (Phase 4 moves it to
    // the unified commit path), so a refused write may seed a local catalog
    // projection on A. Authority stays with the unchanged Raft log and the
    // absent committed placement; no other node may learn the definition.
    assert!(
        !container_described(&cluster.admin(1).namespace_describe("demo"), "redis"),
        "refused write must not commit or propagate a definition to B"
    );
}

fn wait_for_quorum_read(cluster: &mut Cluster, node: usize, key: &str, expected: &str) {
    let deadline = Instant::now() + Duration::from_secs(45);
    let mut last;
    loop {
        match redis::get_with_consistency(cluster.redis_addr(node), key, "quorum") {
            Ok(Some(value)) if value == expected => return,
            Ok(other) => last = format!("got {other:?}"),
            Err(error) => last = error,
        }
        if Instant::now() > deadline {
            cluster.panic_with_logs(&format!(
                "{} must QUORUM-read {key}={expected} from the committed version: {last}",
                cluster.name(node)
            ));
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

fn boot_three(root: &tempfile::TempDir) -> Cluster {
    let mut cluster = Cluster::create(root.path());
    let plans = vec![
        NodePlan {
            name: "def-a".into(),
            az: "a".into(),
            bootstrap: true,
            seed: None,
            join_token: None,
        production_profile: false,
            transport: support::cluster::TransportLabOptions::default(),
        limit_lab: support::cluster::ProtocolLimitLabOptions::default(),
        },
        NodePlan {
            name: "def-b".into(),
            az: "b".into(),
            bootstrap: false,
            seed: Some("def-a".into()),
            join_token: None,
        production_profile: false,
            transport: support::cluster::TransportLabOptions::default(),
        limit_lab: support::cluster::ProtocolLimitLabOptions::default(),
        },
        NodePlan {
            name: "def-c".into(),
            az: "c".into(),
            bootstrap: false,
            seed: Some("def-a".into()),
            join_token: None,
        production_profile: false,
            transport: support::cluster::TransportLabOptions::default(),
        limit_lab: support::cluster::ProtocolLimitLabOptions::default(),
        },
    ];
    let a = cluster.spawn(&plans[0]);
    cluster.wait_ready(a);
    let admin_a = cluster.admin(a);

    let mut joiners = Vec::new();
    for plan in &plans[1..] {
        joiners.push(NodePlan {
            join_token: Some(admin_a.mint_join_token(&plan.name)),
        production_profile: false,
            transport: support::cluster::TransportLabOptions::default(),
            limit_lab: support::cluster::ProtocolLimitLabOptions::default(),
            ..plan.clone()
        });
    }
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
    let ids = [id("def-a"), id("def-b"), id("def-c")];
    for (index, plan) in plans.iter().enumerate() {
        admin_a.admit_member(
            &ids[index],
            &plan.name,
            &cluster.internode_address(index),
            &cluster.replication_address(index),
            "lab",
        );
    }
    admin_a.set_voters(&ids);
    assert_eq!(
        BTreeSet::from_iter(admin_a.voter_ids()),
        BTreeSet::from(ids),
        "the definitions cluster is three voters"
    );
    cluster
}
