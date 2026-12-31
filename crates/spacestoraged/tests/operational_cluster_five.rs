//! Five-process replica rebalance and voter proof (029 SC-002+).

#![cfg(unix)]

#[path = "support/mod.rs"]
mod support;

use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use support::cluster::{Admin, BOOT_TIMEOUT, Cluster, NodePlan, roster_members};
use support::redis;

static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

struct FiveIds {
    a: String,
    b: String,
    c: String,
    d: String,
    e: String,
}

#[test]
fn five_process_rebalance_swap_interleaved_quorum() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let root = tempfile::tempdir().expect("temp root");
    let (cluster, ids) = boot_five_rf3_before_learners(&root);
    let admin = cluster.admin(0);

    redis::set(cluster.redis_addr(0), "rebalance-key", "baseline")
        .unwrap_or_else(|e| cluster.panic_with_logs(&format!("baseline SET: {e}")));

    let status = admin
        .replica_drain_status("demo", "redis")
        .unwrap_or_else(|e| cluster.panic_with_logs(&e));
    assert_eq!(status["replicas"].as_array().map(|a| a.len()), Some(3));
    let replicas_before = replica_id_set(&status);
    assert!(replicas_before.contains(&ids.a));
    assert!(replicas_before.contains(&ids.b));
    assert!(replicas_before.contains(&ids.c));
    assert!(!replicas_before.contains(&ids.d));

    let target = vec![ids.a.clone(), ids.b.clone(), ids.d.clone()];
    let start = admin
        .replica_rebalance("demo", "redis", &target)
        .unwrap_or_else(|e| cluster.panic_with_logs(&e));
    assert_eq!(start["plan"]["kind"].as_str(), Some("rebalance"));
    assert_eq!(start["plan"]["replica_phase"].as_str(), Some("copying"));

    let deadline = Instant::now() + Duration::from_secs(120);
    let mut write_seq = 0u32;
    while Instant::now() < deadline {
        let st = admin
            .replica_drain_status("demo", "redis")
            .unwrap_or_else(|e| cluster.panic_with_logs(&e));
        if st["plan"].is_null() {
            break;
        }
        if write_seq < 8 {
            write_seq += 1;
            let val = format!("during-{write_seq}");
            redis::set(cluster.redis_addr(1), "rebalance-key", &val)
                .unwrap_or_else(|e| cluster.panic_with_logs(&format!("interleaved SET: {e}")));
            let mut last = String::new();
            let read_deadline = Instant::now() + Duration::from_secs(10);
            while Instant::now() < read_deadline {
                match redis::get_with_consistency(cluster.redis_addr(2), "rebalance-key", "quorum")
                {
                    Ok(Some(v)) if v == val => break,
                    Ok(other) => last = format!("got {other:?}"),
                    Err(e) => last = e,
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            if Instant::now() >= read_deadline {
                cluster.panic_with_logs(&format!("QUORUM read during rebalance lagged: {last}"));
            }
        }
        std::thread::sleep(Duration::from_millis(250));
    }

    let final_st = admin
        .replica_drain_status("demo", "redis")
        .unwrap_or_else(|e| cluster.panic_with_logs(&e));
    if !final_st["plan"].is_null() {
        cluster.panic_with_logs(&format!("plan still active: {final_st}"));
    }
    let final_replicas = replica_id_set(&final_st);
    assert_eq!(
        final_replicas,
        BTreeSet::from_iter(target.iter().cloned()),
        "final replica set"
    );
    assert!(!final_replicas.contains(&ids.c));

    match redis::get_with_consistency(cluster.redis_addr(0), "rebalance-key", "quorum") {
        Ok(Some(v)) if v.starts_with("during-") || v == "baseline" => {}
        other => cluster.panic_with_logs(&format!("post-rebalance QUORUM read: {other:?}")),
    }
}

#[test]
fn second_rebalance_returns_placement_plan_conflict() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let root = tempfile::tempdir().expect("temp root");
    let (cluster, ids) = boot_five_rf3_before_learners(&root);
    let admin = cluster.admin(0);
    redis::set(cluster.redis_addr(0), "k", "v").expect("set");
    let target = vec![ids.a.clone(), ids.b.clone(), ids.d.clone()];
    admin
        .replica_rebalance("demo", "redis", &target)
        .expect("first rebalance");
    let err = admin
        .try_op(&serde_json::json!({
            "op": "replica_rebalance",
            "namespace": "demo",
            "container": "redis",
            "target": target,
        }))
        .expect("second rebalance");
    assert_eq!(err.status, 409, "{}", err.text());
    assert_eq!(err.json()["code"].as_str(), Some("placement_plan_conflict"));
    assert_eq!(
        err.json()["details"]["active_plan"].as_str(),
        Some("rebalance")
    );
}

#[test]
fn leader_sigkill_during_rebalance_copy_resumes() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let root = tempfile::tempdir().expect("temp root");
    let (mut cluster, ids) = boot_five_rf3_before_learners(&root);
    let admin = cluster.admin(0);
    redis::set(cluster.redis_addr(0), "resume-key", "v0").expect("set");
    let target = vec![ids.a.clone(), ids.b.clone(), ids.d.clone()];
    admin
        .replica_rebalance("demo", "redis", &target)
        .expect("rebalance");

    let leader = leader_index(&cluster);
    std::thread::sleep(Duration::from_millis(400));
    cluster.sigkill(leader);
    let survivor = (0..cluster.len())
        .find(|i| *i != leader && cluster.is_alive(*i))
        .expect("survivor process");
    std::thread::sleep(Duration::from_millis(800));
    cluster.restart(leader);
    cluster.wait_ready(leader);

    let deadline = Instant::now() + Duration::from_secs(120);
    let mut last = String::new();
    while Instant::now() < deadline {
        let st = cluster
            .admin(survivor)
            .replica_drain_status("demo", "redis")
            .unwrap_or_else(|e| cluster.panic_with_logs(&e));
        if st["plan"].is_null() {
            let reps = replica_id_set(&st);
            if reps == BTreeSet::from_iter(target.iter().cloned()) {
                let v = redis::get_with_consistency(cluster.redis_addr(1), "resume-key", "quorum")
                    .unwrap_or_else(|e| cluster.panic_with_logs(&e));
                assert_eq!(v.as_deref(), Some("v0"));
                return;
            }
        }
        last = st.to_string();
        std::thread::sleep(Duration::from_millis(300));
    }
    cluster.panic_with_logs(&format!(
        "rebalance did not finish after leader kill (survivor should resume): {last}"
    ));
}

#[test]
fn five_process_three_voters_two_learners_before_grow_five() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let root = tempfile::tempdir().expect("temp root");
    let (cluster, ids) = boot_five_rf3_before_learners(&root);
    let admin = cluster.admin(0);
    let (voters, non_voters) = admin.membership_voter_counts();
    assert_eq!(voters, 3, "expected three voter:true members");
    assert_eq!(non_voters, 2, "expected two learner members");
    let cp_voters: BTreeSet<_> = admin.voter_ids().into_iter().collect();
    assert_eq!(
        cp_voters,
        BTreeSet::from([ids.a.clone(), ids.b.clone(), ids.c.clone()])
    );
    let learners: BTreeSet<_> = admin.learner_ids().into_iter().collect();
    assert!(learners.contains(&ids.d));
    assert!(learners.contains(&ids.e));
    assert_eq!(learners.len(), 2);
}

#[test]
fn set_voters_five_leaves_container_placement_unchanged() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let root = tempfile::tempdir().expect("temp root");
    let (cluster, ids) = boot_five_rf3_before_learners(&root);
    let admin = cluster.admin(0);
    redis::set(cluster.redis_addr(0), "voter-grow-key", "baseline")
        .unwrap_or_else(|e| cluster.panic_with_logs(&format!("baseline SET: {e}")));
    let before = admin
        .replica_drain_status("demo", "redis")
        .unwrap_or_else(|e| cluster.panic_with_logs(&e));
    let replicas_before = replica_id_set(&before);
    let generation_before = before["generation"].as_u64().expect("generation");

    let all_five = vec![
        ids.a.clone(),
        ids.b.clone(),
        ids.c.clone(),
        ids.d.clone(),
        ids.e.clone(),
    ];
    admin.set_voters(&all_five);
    let cp_voters: BTreeSet<_> = admin.voter_ids().into_iter().collect();
    assert_eq!(
        cp_voters,
        BTreeSet::from_iter(all_five.iter().cloned()),
        "SetVoters must install five voters"
    );

    let after = admin
        .replica_drain_status("demo", "redis")
        .unwrap_or_else(|e| cluster.panic_with_logs(&e));
    assert_eq!(replica_id_set(&after), replicas_before);
    assert_eq!(after["generation"].as_u64(), Some(generation_before));
}

#[test]
fn sigkill_voter_during_set_voters_three_to_five_recovers() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let root = tempfile::tempdir().expect("temp root");
    let (mut cluster, ids) = boot_five_rf3_before_learners(&root);
    let admin = cluster.admin(0);
    redis::set(cluster.redis_addr(0), "joint-key", "v0").expect("set");
    let before = admin
        .replica_drain_status("demo", "redis")
        .unwrap_or_else(|e| cluster.panic_with_logs(&e));
    let replicas_before = replica_id_set(&before);
    let three = vec![ids.a.clone(), ids.b.clone(), ids.c.clone()];
    let five = vec![
        ids.a.clone(),
        ids.b.clone(),
        ids.c.clone(),
        ids.d.clone(),
        ids.e.clone(),
    ];

    let leader = leader_index(&cluster);
    let leader_admin = cluster.admin(leader);
    let five_clone = five.clone();
    let grow = std::thread::spawn(move || {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            leader_admin.set_voters(&five_clone);
        }));
    });
    std::thread::sleep(Duration::from_millis(80));
    let victim = [cluster.index_of("db-b"), cluster.index_of("db-c")]
        .into_iter()
        .find(|i| *i != leader)
        .expect("follower voter");
    cluster.sigkill(victim);
    let _ = grow.join();

    std::thread::sleep(Duration::from_millis(800));
    cluster.restart(victim);
    cluster.wait_ready(victim);

    let deadline = Instant::now() + Duration::from_secs(60);
    let mut last_voters = String::new();
    while Instant::now() < deadline {
        let idx = wait_for_leader(&cluster, Duration::from_secs(5));
        let voters: BTreeSet<_> = cluster.admin(idx).voter_ids().into_iter().collect();
        let odd = voters.len() % 2 == 1;
        let ok_set = voters == BTreeSet::from_iter(three.iter().cloned())
            || voters == BTreeSet::from_iter(five.iter().cloned());
        if odd && ok_set && (voters.len() == 3 || voters.len() == 5) {
            let st = cluster
                .admin(idx)
                .replica_drain_status("demo", "redis")
                .unwrap_or_else(|e| cluster.panic_with_logs(&e));
            if replica_id_set(&st) == replicas_before {
                return;
            }
        }
        last_voters = format!("{voters:?}");
        std::thread::sleep(Duration::from_millis(300));
    }
    cluster.panic_with_logs(&format!(
        "voter set did not recover to 3 or 5 with unchanged replicas (last voters {last_voters})"
    ));
}

#[test]
fn coordinated_rebalance_quorum_monotonic_through_phases() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let root = tempfile::tempdir().expect("temp root");
    let (cluster, ids) = boot_five_rf3_before_learners(&root);
    let admin = cluster.admin(0);
    redis::set(cluster.redis_addr(0), "coord-key", "baseline")
        .unwrap_or_else(|e| cluster.panic_with_logs(&format!("baseline SET: {e}")));
    let mut latest = "baseline".to_string();
    let target = vec![ids.a.clone(), ids.b.clone(), ids.d.clone()];
    admin
        .replica_rebalance("demo", "redis", &target)
        .unwrap_or_else(|e| cluster.panic_with_logs(&e));

    let deadline = Instant::now() + Duration::from_secs(120);
    let mut saw_joined = false;
    let mut write_seq = 0u32;
    while Instant::now() < deadline {
        let st = admin
            .replica_drain_status("demo", "redis")
            .unwrap_or_else(|e| cluster.panic_with_logs(&e));
        if let Some(phase) = st["plan"]["replica_phase"].as_str() {
            if phase == "joined" && !saw_joined {
                saw_joined = true;
                assert_quorum_at_least(&cluster, "coord-key", &latest, "joined commit");
            }
        } else if st["plan"].is_null() {
            assert_quorum_at_least(&cluster, "coord-key", &latest, "plan cleared");
            let final_replicas = replica_id_set(&st);
            assert_eq!(
                final_replicas,
                BTreeSet::from_iter(target.iter().cloned()),
                "final replica set"
            );
            return;
        } else {
            assert_quorum_at_least(&cluster, "coord-key", &latest, "copying");
        }
        if write_seq < 6 {
            write_seq += 1;
            latest = format!("during-{write_seq}");
            redis::set(cluster.redis_addr(1), "coord-key", &latest)
                .unwrap_or_else(|e| cluster.panic_with_logs(&format!("interleaved SET: {e}")));
            assert_quorum_at_least(&cluster, "coord-key", &latest, "post-write");
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    cluster.panic_with_logs("coordinated rebalance did not finish within deadline");
}

fn assert_quorum_at_least(cluster: &Cluster, key: &str, min_value: &str, ctx: &str) {
    let read_deadline = Instant::now() + Duration::from_secs(12);
    let mut last = String::new();
    while Instant::now() < read_deadline {
        match redis::get_with_consistency(cluster.redis_addr(2), key, "quorum") {
            Ok(Some(v)) if value_at_least(&v, min_value) => return,
            Ok(Some(v)) => last = format!("got {v:?}, need >= {min_value}"),
            Ok(None) => last = "missing key".into(),
            Err(e) => last = e,
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    cluster.panic_with_logs(&format!("QUORUM read lagged ({ctx}): {last}"));
}

/// Lexicographic compare for `during-N` sequence and `baseline`.
fn value_at_least(read: &str, min_value: &str) -> bool {
    if read == min_value {
        return true;
    }
    if min_value == "baseline" {
        return read == "baseline" || read.starts_with("during-");
    }
    if let (Some(r), Some(m)) = (
        read.strip_prefix("during-"),
        min_value.strip_prefix("during-"),
    ) {
        if let (Ok(rv), Ok(mv)) = (r.parse::<u32>(), m.parse::<u32>()) {
            return rv >= mv;
        }
    }
    read >= min_value
}

fn boot_five_rf3_before_learners(root: &tempfile::TempDir) -> (Cluster, FiveIds) {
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

    let join_names = ["db-b", "db-c", "db-d", "db-e"];
    for name in join_names {
        let plan = NodePlan {
            name: name.into(),
            az: name.into(),
            bootstrap: false,
            seed: Some("db-a".into()),
            join_token: Some(admin_a.mint_join_token(name)),
        production_profile: false,
        transport: support::cluster::TransportLabOptions::default(),
        limit_lab: support::cluster::ProtocolLimitLabOptions::default(),
        };
        let idx = cluster.spawn(&plan);
        cluster.wait_ready(idx);
    }

    let members = roster_members(&admin_a.membership());
    let id = |name: &str| -> String {
        members
            .iter()
            .find(|(n, _, _)| n == name)
            .map(|(_, uuid, _)| uuid.clone())
            .unwrap_or_else(|| panic!("{name} missing"))
    };
    let ids = FiveIds {
        a: id("db-a"),
        b: id("db-b"),
        c: id("db-c"),
        d: id("db-d"),
        e: id("db-e"),
    };

    for (name, node_id) in [("db-b", &ids.b), ("db-c", &ids.c)] {
        admin_a.admit_member(
            node_id,
            name,
            &cluster.internode_address(cluster.index_of(name)),
            &cluster.replication_address(cluster.index_of(name)),
            "lab",
        );
    }
    admin_a.set_voters(&[ids.a.clone(), ids.b.clone(), ids.c.clone()]);

    // `030` phase 3: RF 3 placement over A/B/C is committed at creation, before
    // D/E are admitted as learners.
    cluster.create_committed_container("demo", "redis", "kv", &[0, 1, 2]);

    redis::set(cluster.redis_addr(0), "pin-key", "pin")
        .unwrap_or_else(|e| cluster.panic_with_logs(&format!("pin SET: {e}")));

    for (name, node_id) in [("db-d", &ids.d), ("db-e", &ids.e)] {
        admin_a.admit_member(
            node_id,
            name,
            &cluster.internode_address(cluster.index_of(name)),
            &cluster.replication_address(cluster.index_of(name)),
            "lab",
        );
    }

    (cluster, ids)
}

fn replica_id_set(status: &serde_json::Value) -> BTreeSet<String> {
    status["replicas"]
        .as_array()
        .unwrap_or(&Vec::new())
        .iter()
        .filter_map(|v| v.as_str().map(str::to_string))
        .collect()
}

fn leader_index(cluster: &Cluster) -> usize {
    for index in 0..cluster.len() {
        if !cluster.is_alive(index) {
            continue;
        }
        let status = cluster.admin(index).raft_status();
        if status["role"].as_str() == Some("Leader") {
            return index;
        }
    }
    cluster.panic_with_logs("no live node reports Raft role Leader");
}

fn wait_for_leader(cluster: &Cluster, timeout: Duration) -> usize {
    let deadline = Instant::now() + timeout;
    loop {
        for index in 0..cluster.len() {
            if !cluster.is_alive(index) {
                continue;
            }
            let status = cluster.admin(index).raft_status();
            if status["role"].as_str() == Some("Leader") {
                return index;
            }
        }
        if Instant::now() > deadline {
            cluster.panic_with_logs("timed out waiting for a leader after sigkill");
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}
