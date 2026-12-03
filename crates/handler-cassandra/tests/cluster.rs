//! Multi-node cluster behaviour: replication fan-out, consistency levels,
//! hinted handoff and read repair.
//!
//! The "cluster" here is two real engines attached in-process. Each has its own
//! data directory, commit log and token ring, exactly like two nodes would; only
//! the network transport is replaced by a direct handle.

use std::sync::Arc;

use spacestorage_handler_cassandra::engine::{
    CassandraEngine, Consistency, EngineConfig, EngineSession, NodeIdentity, PeerInfo,
};
use spacestorage_handler_cassandra::error::codes;
use spacestorage_handler_cassandra::exec::{ExecResult, SelectOptions};
use spacestorage_handler_cassandra::parser;
use uuid::Uuid;

struct Setup {
    a: Arc<CassandraEngine>,
    b: Arc<CassandraEngine>,
    _dir_a: tempfile::TempDir,
    _dir_b: tempfile::TempDir,
}

fn identity(host_id: Uuid, token: i64) -> NodeIdentity {
    NodeIdentity {
        host_id,
        address: "127.0.0.1".parse().unwrap(),
        datacenter: "datacenter1".into(),
        rack: "rack1".into(),
        tokens: vec![token],
    }
}

fn peer(identity: &NodeIdentity) -> PeerInfo {
    PeerInfo {
        host_id: identity.host_id,
        address: identity.address,
        datacenter: identity.datacenter.clone(),
        rack: identity.rack.clone(),
        tokens: identity.tokens.clone(),
    }
}

/// Open two nodes that know each other, but do not attach them yet.
async fn nodes() -> Setup {
    let dir_a = tempfile::tempdir().unwrap();
    let dir_b = tempfile::tempdir().unwrap();
    let id_a = identity(Uuid::new_v4(), 0);
    let id_b = identity(Uuid::new_v4(), i64::MIN);

    let mut config_a = EngineConfig::new(dir_a.path());
    config_a.cluster_name = "cluster-test".into();
    config_a.node = id_a.clone();
    config_a.peers = vec![peer(&id_b)];

    let mut config_b = EngineConfig::new(dir_b.path());
    config_b.cluster_name = "cluster-test".into();
    config_b.node = id_b.clone();
    config_b.peers = vec![peer(&id_a)];

    let a = CassandraEngine::open(config_a).await.unwrap();
    let b = CassandraEngine::open(config_b).await.unwrap();
    for engine in [&a, &b] {
        let mut session = EngineSession::new("");
        run(
            engine,
            &mut session,
            "CREATE KEYSPACE ks WITH replication = {'class': 'SimpleStrategy', 'replication_factor': 2}",
            Consistency::One,
        )
        .await;
        run(engine, &mut session, "USE ks", Consistency::One).await;
        run(
            engine,
            &mut session,
            "CREATE TABLE t (id int PRIMARY KEY, v text)",
            Consistency::One,
        )
        .await;
    }
    Setup {
        a,
        b,
        _dir_a: dir_a,
        _dir_b: dir_b,
    }
}

async fn run(
    engine: &Arc<CassandraEngine>,
    session: &mut EngineSession,
    cql: &str,
    consistency: Consistency,
) -> ExecResult {
    session.consistency = consistency;
    let statement = parser::parse(cql).unwrap_or_else(|e| panic!("parse {cql}: {e}"));
    engine
        .execute(session, &statement, &[], &SelectOptions::default())
        .await
        .unwrap_or_else(|e| panic!("execute {cql}: {e}"))
}

async fn try_run(
    engine: &Arc<CassandraEngine>,
    session: &mut EngineSession,
    cql: &str,
    consistency: Consistency,
) -> spacestorage_handler_cassandra::error::Result<ExecResult> {
    session.consistency = consistency;
    let statement = parser::parse(cql).unwrap_or_else(|e| panic!("parse {cql}: {e}"));
    engine
        .execute(session, &statement, &[], &SelectOptions::default())
        .await
}

fn row_count(result: ExecResult) -> usize {
    match result {
        ExecResult::Rows(rows) => rows.rows.len(),
        other => panic!("expected rows, got {other:?}"),
    }
}

#[tokio::test]
async fn writes_replicate_to_the_second_replica() {
    let setup = nodes().await;
    setup.a.attach_peer(&setup.b);

    let mut session = EngineSession::new("ks");
    run(
        &setup.a,
        &mut session,
        "INSERT INTO t (id, v) VALUES (7, 'seven')",
        Consistency::Quorum,
    )
    .await;

    // The replica holds the row even though the client only talked to A.
    let mut on_b = EngineSession::new("ks");
    let rows = run(
        &setup.b,
        &mut on_b,
        "SELECT v FROM t WHERE id = 7",
        Consistency::One,
    )
    .await;
    assert_eq!(row_count(rows), 1);
    assert_eq!(setup.a.pending_hints(), 0);
    assert_eq!(setup.a.ring().nodes.len(), 2);
}

#[tokio::test]
async fn consistency_all_fails_when_a_replica_is_down() {
    let setup = nodes().await;
    // No attach_peer: B is known to the ring but unreachable.

    let mut session = EngineSession::new("ks");
    let error = try_run(
        &setup.a,
        &mut session,
        "INSERT INTO t (id, v) VALUES (1, 'one')",
        Consistency::All,
    )
    .await
    .expect_err("ALL with one live replica must fail");
    assert_eq!(error.code(), codes::UNAVAILABLE);
    assert_eq!(error.to_string().contains("ALL"), true);

    // The write was still applied locally and the missing replica gets a hint.
    let mut read = EngineSession::new("ks");
    let rows = run(
        &setup.a,
        &mut read,
        "SELECT v FROM t WHERE id = 1",
        Consistency::One,
    )
    .await;
    assert_eq!(row_count(rows), 1);
    assert_eq!(setup.a.pending_hints(), 1);
}

#[tokio::test]
async fn hints_are_replayed_when_the_replica_returns() {
    let setup = nodes().await;
    let mut session = EngineSession::new("ks");
    run(
        &setup.a,
        &mut session,
        "INSERT INTO t (id, v) VALUES (2, 'two')",
        Consistency::One,
    )
    .await;
    assert_eq!(setup.a.pending_hints(), 1);

    setup.a.attach_peer(&setup.b);
    let replayed = setup.a.replay_all_hints().await;
    assert_eq!(replayed, 1);
    assert_eq!(setup.a.pending_hints(), 0);

    let mut on_b = EngineSession::new("ks");
    let rows = run(
        &setup.b,
        &mut on_b,
        "SELECT v FROM t WHERE id = 2",
        Consistency::One,
    )
    .await;
    assert_eq!(row_count(rows), 1);
}

#[tokio::test]
async fn read_repair_restores_a_stale_replica() {
    let setup = nodes().await;
    setup.a.attach_peer(&setup.b);

    let mut session = EngineSession::new("ks");
    run(
        &setup.a,
        &mut session,
        "INSERT INTO t (id, v) VALUES (3, 'three')",
        Consistency::Quorum,
    )
    .await;

    // Simulate a lost replica write.
    setup.b.truncate_table("ks", "t").unwrap();
    let mut stale = EngineSession::new("ks");
    let rows = run(
        &setup.b,
        &mut stale,
        "SELECT v FROM t WHERE id = 3",
        Consistency::One,
    )
    .await;
    assert_eq!(row_count(rows), 0);

    // A quorum read on A schedules read repair for the stale replica.
    let mut reader = EngineSession::new("ks");
    let rows = run(
        &setup.a,
        &mut reader,
        "SELECT v FROM t WHERE id = 3",
        Consistency::Quorum,
    )
    .await;
    assert_eq!(row_count(rows), 1);

    for _ in 0..50 {
        if setup.a.read_repair_count() > 0 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(setup.a.read_repair_count() > 0, "read repair did not run");

    let mut repaired = EngineSession::new("ks");
    let rows = run(
        &setup.b,
        &mut repaired,
        "SELECT v FROM t WHERE id = 3",
        Consistency::One,
    )
    .await;
    assert_eq!(row_count(rows), 1);
}

#[tokio::test]
async fn cluster_status_reports_ring_and_replication() {
    let setup = nodes().await;
    setup.a.attach_peer(&setup.b);
    let status = setup.a.cluster_status();
    assert_eq!(status.cluster_name, "cluster-test");
    assert_eq!(status.nodes.len(), 2);
    assert_eq!(status.nodes.iter().filter(|n| n.up).count(), 2);
    let ks = status
        .keyspaces
        .iter()
        .find(|k| k.keyspace == "ks")
        .expect("ks present");
    assert!(ks.replication.contains("replication_factor"));
    assert_eq!(ks.tables, 1);
    assert!(status
        .tables
        .iter()
        .any(|t| t.keyspace == "ks" && t.table == "t"));
}
