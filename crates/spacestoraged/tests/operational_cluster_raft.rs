//! Three-process Raft acceptance: bootstrap, join, `SetVoters`, kill the leader.
//!
//! The helper in [`support::cluster`] takes a list of [`NodePlan`]s. This suite
//! passes three. Default features are enough: the test does not enable
//! ClickHouse.
//!
//! Run: `cargo test -p spacestoraged --test operational_cluster_raft`

#![cfg(unix)]

#[path = "support/mod.rs"]
mod support;

use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use support::cluster::{roster_members, Cluster, NodePlan, BOOT_TIMEOUT};

const NAMESPACE: &str = "survives";

static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[test]
fn three_process_namespace_survives_leader_sigkill() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let root = tempfile::tempdir().expect("temp root");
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
    let started = cluster.spawn_all(&joiners);
    assert_eq!(cluster.len(), 3, "the suite runs three processes");
    assert_eq!(started.len(), joiners.len());
    for index in &started {
        cluster.wait_ready(*index);
    }

    let roster = admin_a.membership();
    let members = roster_members(&roster);
    for name in ["db-a", "db-b", "db-c"] {
        let member = members.iter().find(|(node_name, _, _)| node_name == name);
        let Some((_, _, status)) = member else {
            cluster.panic_with_logs(&format!(
                "{name} is not in the membership roster after join: {roster}"
            ));
        };
        assert_eq!(status, "ready", "{name} must be admitted: {roster}");
    }
    let pending = roster["pending"].as_array().map(|rows| rows.len()).unwrap_or(0);
    assert_eq!(pending, 0, "admitted joiners must not stay pending: {roster}");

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

    // Join-token admit updates membership only. Control-plane voters stay the
    // bootstrap singleton until SetVoters, including after AdmitMember.
    let voters = admin_a.voter_ids();
    assert_eq!(
        BTreeSet::from_iter(voters.iter().cloned()),
        BTreeSet::from([id_a.clone()]),
        "CP voters before AdmitMember must be the bootstrap singleton: {voters:?}"
    );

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

    let voters = admin_a.voter_ids();
    assert_eq!(
        BTreeSet::from_iter(voters.iter().cloned()),
        BTreeSet::from([id_a.clone()]),
        "AdmitMember must not change CP voters: {voters:?}"
    );

    let three = vec![id_a.clone(), id_b.clone(), id_c.clone()];
    admin_a.set_voters(&three);
    let voters = admin_a.voter_ids();
    assert_eq!(
        BTreeSet::from_iter(voters),
        BTreeSet::from([id_a, id_b, id_c]),
        "SetVoters must install the three node ids"
    );

    admin_a.namespace_create(NAMESPACE);
    let create_index = admin_a.commit_index();
    assert!(create_index >= 1, "namespace create must commit, index {create_index}");

    let log_path = cluster.openraft_log(a);
    let log_bytes = std::fs::read(&log_path).unwrap_or_else(|error| {
        cluster.panic_with_logs(&format!("openraft log {} missing after create: {error}", log_path.display()))
    });
    let parsed: serde_json::Value = serde_json::from_slice(&log_bytes).unwrap_or_else(|error| {
        cluster.panic_with_logs(&format!("openraft log is not JSON: {error}"))
    });
    let entries = parsed.as_array().cloned().unwrap_or_default();
    assert!(!entries.is_empty(), "openraft log must contain the create entry");

    let leader = leader_index(&cluster);
    cluster.sigkill(leader);

    let survivor = (0..cluster.len())
        .find(|index| *index != leader)
        .expect("a survivor");
    match wait_namespace(&cluster, survivor, NAMESPACE, Duration::from_secs(45)) {
        Ok(names) => assert!(
            names.iter().any(|name| name == NAMESPACE),
            "survivor namespace list: {names:?}"
        ),
        Err(error) => cluster.panic_with_logs(&format!(
            "survivor {} namespace list must include {NAMESPACE} after the leader is killed: {error}",
            cluster.name(survivor)
        )),
    }

    cluster.restart(leader);
    cluster.wait_ready(leader);
    let restarted_log = cluster.log_text(leader);
    assert!(
        restarted_log.contains("opening existing raft directory"),
        "restart must open the existing raft directory (that loads openraft_log.json)\n{restarted_log}"
    );
    assert!(
        !restarted_log.contains("openraft persist reload failed"),
        "restart must load the openraft log\n{restarted_log}"
    );
    match wait_namespace(&cluster, leader, NAMESPACE, BOOT_TIMEOUT) {
        Ok(_) => {}
        Err(error) => cluster.panic_with_logs(&format!(
            "restarted {} must still serve {NAMESPACE}: {error}",
            cluster.name(leader)
        )),
    }
    let commit = cluster.admin(leader).commit_index();
    assert!(
        commit >= create_index,
        "restarted commit index {commit} must be >= create index {create_index}"
    );
}

fn leader_index(cluster: &Cluster) -> usize {
    for index in 0..cluster.len() {
        let status = cluster.admin(index).raft_status();
        if status["role"].as_str() == Some("Leader") {
            return index;
        }
    }
    cluster.panic_with_logs("no node reports Raft role Leader");
}

fn wait_namespace(
    cluster: &Cluster,
    index: usize,
    name: &str,
    timeout: Duration,
) -> Result<Vec<String>, String> {
    let deadline = Instant::now() + timeout;
    let admin = cluster.admin(index);
    let mut last;
    loop {
        match admin.try_namespace_names() {
            Ok(names) if names.iter().any(|candidate| candidate == name) => return Ok(names),
            Ok(names) => last = format!("list {names:?}"),
            Err(error) => last = error,
        }
        if Instant::now() > deadline {
            return Err(last);
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}
