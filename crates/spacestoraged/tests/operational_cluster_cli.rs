//! Milestone 3: CLI-facing catalogs on Raft and HMAC admin sessions.
//!
//! Run: `cargo test -p spacestoraged --test operational_cluster_cli`

#![cfg(unix)]

#[path = "support/mod.rs"]
mod support;

use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use support::cluster::{roster_members, Cluster, NodePlan, BOOT_TIMEOUT};

static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[test]
fn three_process_l0_survives_leader_sigkill() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let root = tempfile::tempdir().expect("temp root");
    let mut cluster = boot_three(&root);

    let leader = 0usize;
    cluster.admin(leader).l0_create("demo", "counters", "hyperloglog");

    cluster.sigkill(leader);

    let survivor = 1usize;
    let deadline = Instant::now() + Duration::from_secs(45);
    let mut last = String::new();
    loop {
        match cluster.admin(survivor).l0_get("demo", "counters") {
            Ok(body) if body.get("name").and_then(|v| v.as_str()) == Some("counters") => {
                return;
            }
            Ok(body) => last = format!("got {body}"),
            Err(error) => last = error,
        }
        if Instant::now() > deadline {
            cluster.panic_with_logs(&format!(
                "survivor {} must read Raft L0 counters after leader kill: {last}",
                cluster.name(survivor)
            ));
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

#[test]
fn hmac_session_validates_on_survivor_after_leader_kill() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let root = tempfile::tempdir().expect("temp root");
    let mut cluster = boot_three(&root);

    let leader = 0usize;
    let session = cluster.admin(leader).login_session();
    assert!(
        session.starts_with("ss1."),
        "login must mint an HMAC ss1. bearer, got {session}"
    );

    // Session authorizes the issuer before the kill.
    let ok = cluster
        .admin(leader)
        .get_with_bearer("/v1/auth/session", &session);
    assert!(
        (200..300).contains(&ok.status),
        "issuer session check → {} {}",
        ok.status,
        ok.text()
    );

    cluster.sigkill(leader);

    let survivor = 1usize;
    let deadline = Instant::now() + BOOT_TIMEOUT;
    let mut last = String::new();
    loop {
        let reply = cluster
            .admin(survivor)
            .get_with_bearer("/v1/auth/session", &session);
        if (200..300).contains(&reply.status) {
            let body = reply.json();
            assert_eq!(body.get("principal").and_then(|v| v.as_str()), Some("admin"));
            return;
        }
        last = format!("{} {}", reply.status, reply.text());
        if Instant::now() > deadline {
            cluster.panic_with_logs(&format!(
                "survivor {} must accept HMAC session minted on killed leader: {last}",
                cluster.name(survivor)
            ));
        }
        std::thread::sleep(Duration::from_millis(200));
    }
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
    cluster
}
