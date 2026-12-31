//! `031` safety fences (pinned quorum, generation, leadership, rename).
#![cfg(unix)]

#[path = "support/mod.rs"]
mod support;

use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};

use bson::{Bson, doc};
use support::cluster::{Admin, Cluster, CommitFailpointGate, NodePlan, roster_members};
use support::mongodb;
use support::redis;

static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// `031` INV-003 / FR-002 / SC-001: the pinned denominator is the full pin
/// (3), never the live/admitted count. Control: ALL succeeds on three healthy
/// pins reporting `required=3 durable_acks=3`. With one pin killed, ALL must
/// fail naming `quorum_unsatisfiable` with `required:3` (not a shrunken
/// `required:2`), while `TWO` still succeeds (see the next test).
#[test]
fn pinned_quorum_all_level_fails_when_one_pin_killed() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let root = tempfile::tempdir().expect("temp root");
    let mut cluster = boot_three(&root);
    let control = redis::set_with_write_quorum_report(
        cluster.redis_addr(0),
        "pin-all-control",
        "v",
        "all",
    )
    .unwrap_or_else(|e| cluster.panic_with_logs(&format!("ALL control on healthy pins: {e}")));
    assert!(
        control.contains("durable_acks=3") && control.contains("required=3"),
        "ALL control must count all three pins: {control}"
    );
    cluster.sigkill(1);
    let err = redis::set_with_write_quorum(cluster.redis_addr(0), "pin-all", "v", "all")
        .expect_err("ALL write with one pin down must not succeed");
    // SIGKILL leaves the membership record admitted, so the coordinator either
    // dials and misses (`quorum_miss`) or refuses up front (`quorum_unsatisfiable`);
    // either way the denominator must still be the full three pins.
    assert!(
        (err.contains("quorum_miss") || err.contains("quorum_unsatisfiable"))
            && err.contains("required:3")
            && !err.contains("required:2"),
        "expected full-cardinality refusal naming required:3, got: {err}"
    );
}

/// `031` US1 AC2 / FR-002 / INV-003 / SC-001: with one of three pinned
/// replicas killed, write `TWO` still succeeds on the two surviving pinned
/// members, reports exactly two durable acks, and both survivors hold the row.
/// (Full-cardinality refusal with the same missing pin is covered by
/// `pinned_quorum_all_level_fails_when_one_pin_killed`.)
#[test]
fn pinned_quorum_two_succeeds_with_denominator_three() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let root = tempfile::tempdir().expect("temp root");
    let mut cluster = boot_three(&root);
    cluster.sigkill(1);
    let report = redis::set_with_commit_report(cluster.redis_addr(0), "pin-two", "v", "two")
        .unwrap_or_else(|e| cluster.panic_with_logs(&format!("SET TWO with one pin dead: {e}")));
    assert!(
        report.contains("durable_acks=2"),
        "write TWO with one pin dead must carry two distinct durable acks: {report}"
    );
    assert!(
        report.contains("required=2"),
        "write TWO must still report its required ack count: {report}"
    );
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut last = String::new();
    loop {
        let left = redis::get_with_consistency(cluster.redis_addr(0), "pin-two", "quorum");
        let right = redis::get_with_consistency(cluster.redis_addr(2), "pin-two", "quorum");
        match (left, right) {
            (Ok(Some(a)), Ok(Some(b))) if a == "v" && b == "v" => return,
            (left, right) => last = format!("survivor reads: left={left:?} right={right:?}"),
        }
        if Instant::now() > deadline {
            cluster.panic_with_logs(&format!(
                "both surviving pinned members must hold the TWO row: {last}"
            ));
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

#[test]
fn stale_generation_apply_and_inflight_fence() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let root = tempfile::tempdir().expect("temp root");
    let gate = CommitFailpointGate::new(root.path());
    let mut cluster = boot_three(&root);
    let writer = 0usize;
    let coordinator = 1usize;
    let writer_admin = cluster.admin(writer);
    let members = roster_members(&writer_admin.membership());
    let node_id = |name: &str| -> String {
        members
            .iter()
            .find(|(node_name, _, _)| node_name == name)
            .map(|(_, id, _)| id.clone())
            .unwrap_or_else(|| panic!("{name} missing from {members:?}"))
    };
    let id_c = node_id("sf-c");
    let id_a = node_id("sf-a");
    let id_b = node_id("sf-b");

    gate.arm_node(
        &mut cluster,
        coordinator,
        CommitFailpointGate::before_durable_commit(),
    );
    cluster.restart(coordinator);
    cluster.wait_ready(coordinator);

    let key = "gen-fence";
    let addr = cluster.redis_addr(coordinator);
    let set_thread = std::thread::spawn(move || {
        redis::set_with_consistency(addr, key, "v", "two")
    });
    let seam_deadline = Instant::now() + Duration::from_secs(90);
    while !gate.hit_path().is_file() {
        if Instant::now() > seam_deadline {
            let early = set_thread.join().expect("join set at seam timeout");
            cluster.panic_with_logs(&format!(
                "commit seam not reached; SET finished with {early:?}"
            ));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let mut release = gate.wait_until_seam();

    let gen_before = writer_admin
        .replica_drain_status("demo", "redis")
        .expect("status")["generation"]
        .as_u64()
        .unwrap_or(1);
    writer_admin
        .replica_drain("demo", "redis", &id_c)
        .unwrap_or_else(|e| cluster.panic_with_logs(&format!("drain sf-c at seam: {e}")));
    poll_drain_complete(&writer_admin, &cluster, Duration::from_secs(120));
    writer_admin
        .replica_set_change("demo", "redis", &[id_a.clone(), id_b.clone()])
        .unwrap_or_else(|e| cluster.panic_with_logs(&format!("drop sf-c at seam: {e}")));
    let gen_after = writer_admin
        .replica_drain_status("demo", "redis")
        .expect("status")["generation"]
        .as_u64()
        .unwrap_or(0);
    assert!(gen_after > gen_before, "generation must advance at seam");

    assert_eq!(
        writer_admin
            .replica_drain_status("demo", "redis")
            .ok()
            .and_then(|s| s["generation"].as_u64()),
        Some(gen_after),
        "leader must observe bumped generation before releasing the failpoint"
    );
    std::thread::sleep(Duration::from_secs(2));

    release
        .write_all(&[0])
        .expect("release commit failpoint fifo");
    drop(release);

    let set_result = set_thread.join().expect("join set");
    let err = set_result.expect_err("in-flight write must fail after generation bump");
    assert!(
        err.contains("placement_generation_changed"),
        "expected placement_generation_changed, got: {err}"
    );
    for index in 0..cluster.len() {
        assert!(
            redis::get_with_consistency(cluster.redis_addr(index), key, "one")
                .unwrap()
                .is_none(),
            "node {index} must not retain the rejected in-flight write"
        );
    }
}

fn test_frame(msg_type: u16, payload: &[u8]) -> Vec<u8> {
    let len = (1 + 2 + payload.len()) as u32;
    let mut out = Vec::with_capacity(4 + len as usize);
    out.extend_from_slice(&len.to_le_bytes());
    out.push(1);
    out.extend_from_slice(&msg_type.to_le_bytes());
    out.extend_from_slice(payload);
    out
}

fn read_test_frame(stream: &mut TcpStream) -> (u16, Vec<u8>) {
    let mut header = [0u8; 4];
    stream.read_exact(&mut header).expect("read frame length");
    let len = u32::from_le_bytes(header) as usize;
    let mut body = vec![0u8; len];
    stream.read_exact(&mut body).expect("read frame body");
    assert!(len >= 3, "frame length {len} too short");
    assert_eq!(body[0], 1, "unexpected frame version");
    let msg_type = u16::from_le_bytes([body[1], body[2]]);
    (msg_type, body[3..].to_vec())
}

fn send_replication_payload(addr: &str, secret: &[u8], payload: &[u8]) -> serde_json::Value {
    let addr: std::net::SocketAddr = addr.parse().expect("replication socket address");
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(5))
        .unwrap_or_else(|e| panic!("connect replication {addr}: {e}"));
    stream.set_read_timeout(Some(Duration::from_secs(10))).ok();
    stream.set_write_timeout(Some(Duration::from_secs(10))).ok();
    stream.write_all(&test_frame(0, secret)).expect("send auth frame");
    let (auth_kind, auth_body) = read_test_frame(&mut stream);
    assert_eq!(auth_kind, 2, "auth ack frame kind");
    assert_eq!(auth_body, br#"{"ok":true}"#, "auth ack body");
    stream
        .write_all(&test_frame(3, payload))
        .expect("send replication payload frame");
    let (ack_kind, ack_body) = read_test_frame(&mut stream);
    assert_eq!(ack_kind, 2, "replication ack frame kind");
    serde_json::from_slice(&ack_body)
        .unwrap_or_else(|e| panic!("decode replication ack {:?}: {e}", String::from_utf8_lossy(&ack_body)))
}

/// `031` INV-001 / FR-001 / SC-002: a stale-generation replication apply sent
/// to a live daemon is refused with `placement_generation_changed` and leaves
/// catalog/storage unmutated on every node.
#[test]
fn stale_generation_replication_apply_refuses_without_catalog_mutation() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let root = tempfile::tempdir().expect("temp root");
    let cluster = boot_three(&root);
    let target = 2usize;
    let status = cluster
        .admin(0)
        .replica_drain_status("demo", "redis")
        .unwrap_or_else(|e| cluster.panic_with_logs(&format!("replica status: {e}")));
    let generation = status["generation"]
        .as_u64()
        .unwrap_or_else(|| cluster.panic_with_logs(&format!("missing generation: {status}")));
    assert!(
        generation >= 1,
        "committed container placement must have a non-zero generation: {status}"
    );
    let container_id = spacestorage_types::container_id_for("demo", "redis");
    let key = "stale-generation-apply";
    let frame = serde_json::json!({
        "kind": "put",
        "op_id": uuid::Uuid::now_v7().to_string(),
        "container_id": container_id.to_string(),
        "key": key.as_bytes(),
        "value": b"stale-write".to_vec(),
        "hlc": {
            "domain_id": "lab",
            "physical_micros": 1u64,
            "logical": 0u32,
            "node_id": uuid::Uuid::now_v7().to_string(),
        },
        "storage_mode": "Persistent",
        "domain": "lab",
        "placement_generation": generation - 1,
        "idempotency": null,
        "expected": null,
    });
    let payload = serde_json::to_vec(&frame).expect("encode stale frame");
    let ack = send_replication_payload(
        &cluster.replication_address(target),
        &cluster.join_secret(),
        &payload,
    );
    assert_eq!(ack["ok"], serde_json::Value::Bool(false), "{ack}");
    assert_eq!(
        ack["error"].as_str(),
        Some("placement_generation_changed"),
        "stale generation apply must refuse by name: {ack}"
    );
    for index in 0..cluster.len() {
        assert_eq!(
            redis::get_with_consistency(cluster.redis_addr(index), key, "one")
                .unwrap_or_else(|e| cluster.panic_with_logs(&format!("GET node {index}: {e}"))),
            None,
            "stale generation apply must not mutate node {index}"
        );
    }
}

/// `031` INV-001 / FR-001 / FR-029 / SC-002: after the container is dropped,
/// a delayed Put with the pre-drop generation is refused and does not
/// recreate catalog or storage rows.
#[test]
fn delayed_apply_after_drop_refuses_without_catalog_mutation() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let root = tempfile::tempdir().expect("temp root");
    let mut cluster = boot_three(&root);
    cluster.create_committed_container("demo", "dropme", "document_store", &[0, 1, 2]);
    let inserted = mongodb::insert_with_write_concern(
        cluster.mongodb_addr(0),
        "demo",
        "dropme",
        doc! { "_id": "1", "v": "before-drop" },
        doc! { "w": "majority" },
    )
    .unwrap_or_else(|e| cluster.panic_with_logs(&format!("seed insert: {e}")));
    assert_eq!(inserted.get_f64("ok").unwrap_or(0.0), 1.0, "{inserted:?}");
    let status = cluster
        .admin(0)
        .replica_drain_status("demo", "dropme")
        .unwrap_or_else(|e| cluster.panic_with_logs(&format!("replica status: {e}")));
    let generation = status["generation"]
        .as_u64()
        .unwrap_or_else(|| cluster.panic_with_logs(&format!("missing generation: {status}")));
    let dropped = mongodb::drop_collection(cluster.mongodb_addr(0), "demo", "dropme")
        .unwrap_or_else(|e| cluster.panic_with_logs(&format!("drop: {e}")));
    assert_eq!(dropped.get_f64("ok").unwrap_or(0.0), 1.0, "{dropped:?}");
    for index in 0..cluster.len() {
        cluster.wait_container_absent(index, "demo", "dropme");
    }
    let container_id = spacestorage_types::container_id_for("demo", "dropme");
    let key = "1";
    let frame = serde_json::json!({
        "kind": "put",
        "op_id": uuid::Uuid::now_v7().to_string(),
        "container_id": container_id.to_string(),
        "key": key.as_bytes(),
        "value": b"after-drop".to_vec(),
        "hlc": {
            "domain_id": "lab",
            "physical_micros": 1u64,
            "logical": 0u32,
            "node_id": uuid::Uuid::now_v7().to_string(),
        },
        "storage_mode": "Persistent",
        "domain": "lab",
        "placement_generation": generation,
        "idempotency": null,
        "expected": null,
    });
    let payload = serde_json::to_vec(&frame).expect("encode delayed frame");
    let ack = send_replication_payload(
        &cluster.replication_address(2),
        &cluster.join_secret(),
        &payload,
    );
    assert_eq!(ack["ok"], serde_json::Value::Bool(false), "{ack}");
    assert_eq!(
        ack["error"].as_str(),
        Some("placement_generation_changed"),
        "apply after drop must refuse by name: {ack}"
    );
    let inventory = serde_json::json!({
        "kind": "inventory",
        "container_id": container_id.to_string(),
        "domain": "lab",
        "placement_generation": generation,
    });
    let inventory_ack = send_replication_payload(
        &cluster.replication_address(2),
        &cluster.join_secret(),
        &serde_json::to_vec(&inventory).expect("encode inventory"),
    );
    assert_eq!(
        inventory_ack["ok"],
        serde_json::Value::Bool(false),
        "inventory after drop must refuse: {inventory_ack}"
    );
    assert_eq!(
        inventory_ack["error"].as_str(),
        Some("placement_generation_changed"),
        "inventory after drop must refuse by name: {inventory_ack}"
    );
    let read = serde_json::json!({
        "kind": "read",
        "container_id": container_id.to_string(),
        "key": key.as_bytes(),
        "domain": "lab",
        "placement_generation": generation,
    });
    let read_ack = send_replication_payload(
        &cluster.replication_address(2),
        &cluster.join_secret(),
        &serde_json::to_vec(&read).expect("encode read"),
    );
    assert_eq!(
        read_ack["ok"],
        serde_json::Value::Bool(false),
        "read after drop must refuse: {read_ack}"
    );
    assert_eq!(
        read_ack["error"].as_str(),
        Some("placement_generation_changed"),
        "read after drop must refuse by name: {read_ack}"
    );
    for index in 0..cluster.len() {
        cluster.wait_container_absent(index, "demo", "dropme");
    }
}

#[test]
fn leadership_matches_raft_after_leader_sigkill() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let root = tempfile::tempdir().expect("temp root");
    let mut cluster = boot_three(&root);
    let old_leader = leader_index(&cluster);
    let old_leader_id = cluster.admin(old_leader).raft_status()["leader"]
        .as_str()
        .map(str::to_string)
        .or_else(|| {
            cluster.admin(old_leader).leadership().ok().and_then(|v| {
                v.get("holder")
                    .and_then(|h| h.as_str())
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
            })
        })
        .unwrap_or_else(|| {
            cluster.panic_with_logs("could not resolve leader id before kill")
        });

    cluster.sigkill(old_leader);
    let new_leader = wait_leader(&cluster, Some(old_leader));
    let deadline = Instant::now() + Duration::from_secs(45);
    let mut leader_view = serde_json::Value::Null;
    while Instant::now() < deadline {
        if let Ok(view) = cluster.admin(new_leader).leadership() {
            if view.get("leader").and_then(|v| v.as_bool()) == Some(true) {
                leader_view = view;
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    if leader_view.is_null() {
        cluster.panic_with_logs("new leader never reported leader=true on /v1/cluster/leadership");
    }
    let holder = leader_view["holder"].as_str().unwrap_or("");
    assert!(
        !holder.is_empty(),
        "leader holder must name current leader node id, got {leader_view}"
    );
    assert_ne!(
        holder,
        old_leader_id.as_str(),
        "after failover holder must not remain the killed leader"
    );

    cluster.restart(old_leader);
    cluster.wait_ready(old_leader);
    let ex_leader_view = cluster
        .admin(old_leader)
        .leadership()
        .unwrap_or_else(|e| cluster.panic_with_logs(&format!("ex-leader leadership GET: {e}")));
    assert_eq!(
        ex_leader_view.get("leader").and_then(|v| v.as_bool()),
        Some(false),
        "restarted former leader must report non-leader: {ex_leader_view}"
    );
    assert_eq!(
        ex_leader_view.get("holder").and_then(|v| v.as_str()),
        Some(holder),
        "holder must match elected leader: ex={ex_leader_view} leader={leader_view}"
    );

    let ns = format!(
        "fence_{}",
        uuid::Uuid::now_v7().simple().to_string()
    );
    let reply = cluster
        .admin(old_leader)
        .try_namespace_create(&ns)
        .unwrap_or_else(|e| cluster.panic_with_logs(&format!("namespace_create: {e}")));
    assert_eq!(reply.status, 409, "metadata write on follower → 409, got {}", reply.text());
    let err: serde_json::Value = reply.json();
    assert_eq!(
        err.get("code").and_then(|v| v.as_str()),
        Some("not_leader"),
        "expected not_leader, got {err}"
    );
}

/// `031` INV-002 / FR-004 / SC-006: a former leader that is paused (SIGSTOP)
/// rather than killed keeps its in-memory state across failover. After SIGCONT
/// it must report the live non-leader role and refuse metadata writes with
/// `not_leader`; a cached `role`/`leader` field must not mask the step-down.
#[test]
fn leadership_matches_raft_after_leader_sigstop_resume() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let root = tempfile::tempdir().expect("temp root");
    let mut cluster = boot_three(&root);
    let old_leader = leader_index(&cluster);
    let old_pid = cluster.daemon_pid(old_leader);
    let old_leader_id = cluster.admin(old_leader).raft_status()["leader"]
        .as_str()
        .map(str::to_string)
        .or_else(|| {
            cluster.admin(old_leader).leadership().ok().and_then(|v| {
                v.get("holder")
                    .and_then(|h| h.as_str())
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
            })
        })
        .unwrap_or_else(|| {
            cluster.panic_with_logs("could not resolve leader id before SIGSTOP")
        });

    cluster.sigstop(old_leader);
    let new_leader = wait_leader(&cluster, Some(old_leader));
    let deadline = Instant::now() + Duration::from_secs(45);
    let mut leader_view = serde_json::Value::Null;
    while Instant::now() < deadline {
        if let Ok(view) = cluster.admin(new_leader).leadership() {
            if view.get("leader").and_then(|v| v.as_bool()) == Some(true) {
                leader_view = view;
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    if leader_view.is_null() {
        cluster.panic_with_logs("new leader never reported leader=true while old leader paused");
    }
    let holder = leader_view["holder"].as_str().unwrap_or("");
    assert!(!holder.is_empty(), "leader holder must name current leader, got {leader_view}");
    assert_ne!(
        holder,
        old_leader_id.as_str(),
        "failover holder must not remain the paused leader"
    );

    // Resume the same process (same pid, no restart) and require it to observe
    // the higher-term leader instead of continuing to serve its cached role.
    cluster.sigcont(old_leader);
    assert_eq!(
        cluster.daemon_pid(old_leader),
        old_pid,
        "SIGSTOP/SIGCONT must preserve the process (no restart)"
    );
    let deadline = Instant::now() + Duration::from_secs(45);
    let mut ex_leader_view = serde_json::Value::Null;
    while Instant::now() < deadline {
        if let Ok(view) = cluster.admin(old_leader).leadership() {
            if view.get("leader").and_then(|v| v.as_bool()) == Some(false)
                && view.get("holder").and_then(|v| v.as_str()) == Some(holder)
            {
                ex_leader_view = view;
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    if ex_leader_view.is_null() {
        let latest = cluster.admin(old_leader).leadership();
        cluster.panic_with_logs(&format!(
            "resumed former leader never reported leader=false holder={holder}: {latest:?}"
        ));
    }

    let ns = format!(
        "fence_stop_{}",
        uuid::Uuid::now_v7().simple().to_string()
    );
    let reply = cluster
        .admin(old_leader)
        .try_namespace_create(&ns)
        .unwrap_or_else(|e| cluster.panic_with_logs(&format!("namespace_create: {e}")));
    assert_eq!(
        reply.status,
        409,
        "metadata write on resumed former leader → 409, got {}",
        reply.text()
    );
    let err: serde_json::Value = reply.json();
    assert_eq!(
        err.get("code").and_then(|v| v.as_str()),
        Some("not_leader"),
        "expected not_leader, got {err}"
    );
}

/// `031` INV-004 / FR-006 / FR-007 / SC-004: production-profile cluster with
/// the armed commit path provisions credentials explicitly, inventories
/// replica-visible rows, and survives one pinned replica being killed while
/// rename is mid-recommit; a survivor still serves a QUORUM read under the new
/// collection name, and no local-catalog fallback is involved.
#[test]
fn mongodb_rename_replica_visible_inventory_production() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let root = tempfile::tempdir().expect("temp root");
    let gate = CommitFailpointGate::new(root.path());
    let mut cluster = boot_three_production(&root);
    let writer = 0usize;
    let renamer = 1usize;
    let survivor = 2usize;
    cluster
        .admin(writer)
        .provision_tenant_principal_via_admin("tenantmongo", "s3cret-mongo", "demo");
    let mongo = mongodb::MongoCreds {
        login: "tenantmongo",
        password: "s3cret-mongo",
        auth_source: "demo",
    };
    let id = Bson::String("prod-rename".into());
    let payload = Bson::String("inventory".into());
    let insert = mongodb::insert_with_write_concern_as(
        cluster.mongodb_addr(writer),
        "demo",
        "probe",
        doc! { "_id": id.clone(), "payload": payload.clone() },
        doc! { "w": 2i32 },
        mongo,
    )
    .expect("w:2 insert before rename");
    assert_eq!(insert.get_f64("ok").unwrap_or(0.0), 1.0);
    let created_index = mongodb::command_as(
        cluster.mongodb_addr(writer),
        "demo",
        doc! {
            "createIndexes": "probe",
            "indexes": [ doc! { "key": { "payload": 1i32 }, "name": "payload_1" } ],
        },
        mongo,
    )
    .expect("create payload_1 index before rename");
    assert_eq!(
        created_index.get_f64("ok").unwrap_or(0.0),
        1.0,
        "index sidecar must exist before rename: {created_index:?}"
    );

    gate.arm_node(&mut cluster, renamer, CommitFailpointGate::before_durable_commit());
    cluster.restart(renamer);
    cluster.wait_ready(renamer);
    let rename_addr = cluster.mongodb_addr(renamer);
    let rename_thread = std::thread::spawn(move || {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            mongodb::rename_collection_as(
                rename_addr,
                "demo.probe",
                "demo.renamed_probe",
                false,
                mongo,
            )
        }))
    });
    let mut release = gate.wait_until_seam();
    assert!(
        gate.hit_path().is_file(),
        "rename recommit must reach durable seam: {:?}",
        gate.hit_path()
    );
    cluster.sigkill(writer);
    // Let the surviving Raft quorum elect a leader before the paused rename
    // resumes and performs its metadata/commit writes.
    let _new_leader = wait_leader(&cluster, Some(writer));
    release.write_all(&[0]).expect("release commit failpoint fifo");
    drop(release);

    let joined = rename_thread.join().expect("join rename thread");
    let renamed = joined
        .expect("rename thread panicked")
        .unwrap_or_else(|e| cluster.panic_with_logs(&format!("production rename failed: {e}")));
    assert_eq!(
        renamed.get_f64("ok").unwrap_or(0.0),
        1.0,
        "production rename must succeed with one pinned replica killed: {renamed:?}"
    );
    mongodb::wait_find_by_id_as(
        cluster.mongodb_addr(survivor),
        "demo",
        "renamed_probe",
        id,
        Some(doc! { "level": "majority" }),
        "payload",
        &payload,
        Duration::from_secs(60),
        mongo,
    )
    .expect("survivor QUORUM read under new name");

    // Replica-visible inventory: source collection and sidecar are gone, and
    // the index definition moved to the renamed collection (`INV-004`).
    let collections = mongodb::command_as(
        cluster.mongodb_addr(survivor),
        "demo",
        doc! { "listCollections": 1i32, "nameOnly": true },
        mongo,
    )
    .expect("listCollections after rename");
    let names: Vec<String> = collections
        .get_document("cursor")
        .ok()
        .and_then(|cursor| cursor.get_array("firstBatch").ok())
        .map(|batch| {
            batch
                .iter()
                .filter_map(|entry| entry.as_document())
                .filter_map(|entry| entry.get_str("name").ok().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    assert!(
        names.iter().any(|name| name == "renamed_probe"),
        "renamed collection must be visible on survivor: {names:?}"
    );
    assert!(
        !names.iter().any(|name| name == "probe"),
        "source collection must be gone on survivor: {names:?}"
    );
    let renamed_indexes = mongodb::command_as(
        cluster.mongodb_addr(survivor),
        "demo",
        doc! { "listIndexes": "renamed_probe" },
        mongo,
    )
    .expect("listIndexes renamed_probe");
    assert_eq!(
        renamed_indexes.get_f64("ok").unwrap_or(0.0),
        1.0,
        "listIndexes renamed_probe: {renamed_indexes:?}"
    );
    let index_names: Vec<String> = renamed_indexes
        .get_document("cursor")
        .ok()
        .and_then(|cursor| cursor.get_array("firstBatch").ok())
        .map(|batch| {
            batch
                .iter()
                .filter_map(|entry| entry.as_document())
                .filter_map(|entry| entry.get_str("name").ok().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    assert!(
        index_names.iter().any(|name| name == "payload_1"),
        "index sidecar definition must migrate with rename: {index_names:?}"
    );
    let missing_source = mongodb::command_as(
        cluster.mongodb_addr(survivor),
        "demo",
        doc! { "listIndexes": "probe" },
        mongo,
    )
    .expect("listIndexes source probe");
    assert_ne!(
        missing_source.get_f64("ok").unwrap_or(0.0),
        1.0,
        "source collection indexes must be gone: {missing_source:?}"
    );
}

fn boot_three(root: &tempfile::TempDir) -> Cluster {
    boot_three_profile(root, false, "kv")
}

fn boot_three_production(root: &tempfile::TempDir) -> Cluster {
    boot_three_profile(root, true, "document_store")
}

fn boot_three_profile(root: &tempfile::TempDir, production_profile: bool, container_type: &str) -> Cluster {
    let transport = support::cluster::lab_transport_for_production_profile(production_profile);
    let mut cluster = Cluster::create(root.path());
    let plans = vec![
        NodePlan {
            name: "sf-a".into(),
            az: "a".into(),
            bootstrap: true,
            seed: None,
            join_token: None,
            production_profile,
            transport: transport.clone(),
        limit_lab: support::cluster::ProtocolLimitLabOptions::default(),
        },
        NodePlan {
            name: "sf-b".into(),
            az: "b".into(),
            bootstrap: false,
            seed: Some("sf-a".into()),
            join_token: None,
            production_profile,
            transport: transport.clone(),
        limit_lab: support::cluster::ProtocolLimitLabOptions::default(),
        },
        NodePlan {
            name: "sf-c".into(),
            az: "c".into(),
            bootstrap: false,
            seed: Some("sf-a".into()),
            join_token: None,
            production_profile,
            transport,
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
            ..plan.clone()
        });
    }
    let mut join_indices = Vec::new();
    for index in cluster.spawn_all(&joiners) {
        cluster.wait_ready(index);
        join_indices.push(index);
    }
    let members = roster_members(&admin_a.membership());
    let node_id = |name: &str| -> String {
        members
            .iter()
            .find(|(node_name, _, _)| node_name == name)
            .map(|(_, id, _)| id.clone())
            .unwrap_or_else(|| panic!("{name} missing from {members:?}"))
    };
    let voter_ids = [
        node_id("sf-a"),
        node_id("sf-b"),
        node_id("sf-c"),
    ];
    let indices = std::iter::once(a).chain(join_indices.iter().copied());
    for (plan, index) in plans.iter().zip(indices) {
        admin_a.admit_member(
            &node_id(&plan.name),
            &plan.name,
            &cluster.internode_address(index),
            &cluster.replication_address(index),
            "lab",
        );
    }
    admin_a.set_voters(&voter_ids);
    for index in join_indices {
        cluster.wait_ready(index);
    }
    let (container, type_name) = if container_type == "document_store" {
        ("probe", "document_store")
    } else {
        ("redis", "kv")
    };
    cluster.create_committed_container("demo", container, type_name, &[0, 1, 2]);
    cluster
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
    cluster.panic_with_logs("no node reports Raft role Leader");
}

fn wait_leader(cluster: &Cluster, dead: Option<usize>) -> usize {
    let deadline = Instant::now() + Duration::from_secs(45);
    let mut last = String::new();
    loop {
        for index in 0..cluster.len() {
            if dead == Some(index) || !cluster.is_alive(index) {
                continue;
            }
            let status = cluster.admin(index).raft_status();
            if status["role"].as_str() == Some("Leader") {
                return index;
            }
            last = format!("index {index} role {:?}", status["role"]);
        }
        if Instant::now() > deadline {
            cluster.panic_with_logs(&format!("no leader elected after kill; last: {last}"));
        }
        std::thread::sleep(Duration::from_millis(200));
    }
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