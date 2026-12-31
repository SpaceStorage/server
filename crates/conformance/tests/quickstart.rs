//! Quickstart command set (T051) — SC-001–SC-003 / SC-006 executable gate.
//!
//! Mirrors [specs/016-mvp-and-nongoals/quickstart.md](../../../specs/016-mvp-and-nongoals/quickstart.md)
//! against in-process nodes so the operator path stays CI-runnable without a
//! loopback binary install.

mod support;

use spacestorage_compat::DialectProfile;
use spacestorage_conformance::{
    boot_one_node, boot_three_node, quorum_two_write, scrape_metrics, tcp_bound, validate_fixture,
};
use spacestorage_handler_redis::{RedisReply, dispatch_async};
use spacestorage_node::handler::Handler;
use spacestorage_types::L3Model;
use support::lab_session::redis_session;
use support::wal_reboot::commit_container;
use tempfile::tempdir;

#[test]
fn quickstart_step2_validate_rejects() {
    use spacestorage_config::{ValidateOptions, parse_validate};
    use spacestorage_conformance::fixtures_dir;
    use spacestorage_node::HANDLER_NAMES;
    let path = fixtures_dir().join("invalid/unknown-handler-cassandra.conf");
    let text = std::fs::read_to_string(&path)
        .unwrap()
        .replace("handler cassandra;", "handler telnet;");
    let unknown = parse_validate(
        &text,
        &path,
        &[],
        HANDLER_NAMES,
        ValidateOptions {
            check_secrets_readable: false,
            ..ValidateOptions::complete_product()
        },
    )
    .unwrap_err();
    assert!(
        unknown
            .iter()
            .any(|e| e.code == "entrypoint_unknown_handler")
    );
    let transport = validate_fixture("invalid/omitted-transport.conf").unwrap_err();
    assert!(transport.iter().any(|e| e.code == "transport_undeclared"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn quickstart_steps_3_to_7_in_process() {
    // §3 one-node start (write ONE) + metrics
    let dir = tempdir().unwrap();
    let lab = boot_one_node(dir.path()).await;
    assert_eq!(lab.write_quorum(), "ONE");
    assert!(tcp_bound(lab.ports.internode).await);
    assert!(tcp_bound(lab.ports.replication).await);
    let m = scrape_metrics(lab.ports.admin_http).await;
    assert!(m.contains("200") || m.contains("#"), "metrics: {m}");

    // §4 PostgreSQL on the booted node (complete-product), not execute_sql(FirstBinary).
    {
        let handlers = lab.node.handlers.read().expect("handlers");
        for name in [
            "postgresql",
            "cassandra",
            "elasticsearch",
            "clickhouse",
            "clickhouse-http",
            "s3",
            "webdav",
        ] {
            let handler = handlers
                .get(name)
                .unwrap_or_else(|| panic!("missing {name}"));
            assert_eq!(
                Handler::dialect(handler.as_ref()),
                Some(DialectProfile::CompleteProduct),
                "{name}"
            );
        }
        let pg = handlers.get("postgresql").expect("postgresql");
        let session = "qs-pg";
        for sql in ["BEGIN", "COMMIT", "BEGIN", "ROLLBACK"] {
            Handler::try_exec_sql(pg.as_ref(), session, sql)
                .expect("postgresql sql")
                .unwrap_or_else(|err| panic!("{sql} → {err:?}"));
        }
        Handler::try_exec_sql(pg.as_ref(), session, "CREATE TABLE t (id text, v text)")
            .expect("postgresql sql")
            .unwrap_or_else(|err| panic!("CREATE → {err:?}"));
        Handler::try_exec_sql(pg.as_ref(), session, "COPY t FROM STDIN")
            .expect("postgresql sql")
            .unwrap_or_else(|err| panic!("COPY → {err:?}"));
    }

    // §5 Redis MUST + HGET/JSON.GET error (SC-006) on a committed persistent K/V.
    commit_container(&lab, "demo", "redis", "kv_store").await;
    let mut s = redis_session(&lab, "redis");
    assert!(matches!(
        dispatch_async(&mut s, "AUTH", &["demo", "demo"]).await,
        RedisReply::Ok
    ));
    assert!(matches!(
        dispatch_async(&mut s, "SET", &["k", "v"]).await,
        RedisReply::Ok
    ));
    assert!(matches!(
        dispatch_async(&mut s, "GET", &["k"]).await,
        RedisReply::Bulk(Some(_))
    ));
    assert!(matches!(
        dispatch_async(&mut s, "HGET", &["k", "f"]).await,
        RedisReply::Error(_)
    ));
    assert!(matches!(
        dispatch_async(&mut s, "JSON.GET", &["k"]).await,
        RedisReply::Error(_)
    ));

    // §5b Document Store committed definition + canonical blob
    commit_container(&lab, "demo", "docs", "document_store").await;
    let mut docs = redis_session(&lab, "docs");
    assert!(matches!(
        dispatch_async(&mut docs, "AUTH", &["demo", "demo"]).await,
        RedisReply::Ok
    ));
    assert_eq!(docs.container, "docs");
    assert_eq!(
        lab.node
            .catalog
            .read()
            .unwrap()
            .describe("demo", "docs")
            .unwrap()
            .model,
        L3Model::DocumentStore
    );
    assert!(matches!(
        dispatch_async(&mut docs, "SET", &["d", r#"{"x":1}"#]).await,
        RedisReply::Ok
    ));
    assert!(matches!(
        dispatch_async(&mut docs, "GET", &["d"]).await,
        RedisReply::Bulk(Some(_))
    ));
    assert!(matches!(
        dispatch_async(&mut docs, "JSON.GET", &["d"]).await,
        RedisReply::Error(_)
    ));

    lab.shutdown().await;

    // §6–§7 three-node + kill-one write TWO
    let dir3 = tempdir().unwrap();
    let (a, b, c) = boot_three_node(dir3.path()).await;
    assert_eq!(a.write_quorum(), "TWO");
    let secret = a.join_secret_bytes().await;
    let replicas = vec![
        ("127.0.0.1".into(), a.ports.replication),
        ("127.0.0.1".into(), b.ports.replication),
        ("127.0.0.1".into(), c.ports.replication),
    ];
    assert!(
        quorum_two_write(&replicas, &secret, b"qs-1")
            .await
            .expect("TWO")
            >= 2
    );
    c.shutdown().await;
    let replicas2 = vec![
        ("127.0.0.1".into(), a.ports.replication),
        ("127.0.0.1".into(), b.ports.replication),
    ];
    assert!(
        quorum_two_write(&replicas2, &secret, b"qs-2")
            .await
            .expect("TWO after kill-one")
            >= 2
    );
    a.shutdown().await;
    b.shutdown().await;
}

/// Full v1 operator path: 3-node + Redis protocol + live Raft TCP + L0 later surface.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn quickstart_full_v1_three_node_raft_and_l0() {
    use openraft::BasicNode;
    use spacestorage_controlplane::{
        PeerRaftRegistry, RegistryRaftHandler, bootstrap_multi_voter, start_raft_peered_with_secret,
    };
    use spacestorage_internode::{RaftPeerHandler, RaftRpcKind};
    use spacestorage_types::StorageModeChoice;
    use std::collections::BTreeMap;
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use uuid::Uuid;

    let dir3 = tempdir().unwrap();
    let (a, b, c) = boot_three_node(dir3.path()).await;
    assert_eq!(a.write_quorum(), "TWO");

    // One HC-capable protocol path (Redis is always on; Cassandra available under complete-product).
    commit_container(&a, "demo", "redis", "kv_store").await;
    let mut s = redis_session(&a, "redis");
    assert!(matches!(
        dispatch_async(&mut s, "AUTH", &["demo", "demo"]).await,
        RedisReply::Ok
    ));
    assert!(matches!(
        dispatch_async(&mut s, "SET", &["full-v1", "ok"]).await,
        RedisReply::Ok
    ));

    // Later surface on the live node.
    let id = a
        .node
        .later
        .create_l0("acme", "ht", "hash_table", StorageModeChoice::Memory)
        .expect("l0 create");
    assert!(!id.is_nil());

    // Live multi-node Raft over real TCP (control-plane fabric path).
    let registry = Arc::new(PeerRaftRegistry::new());
    let secret = Arc::new(a.join_secret_bytes().await);
    if secret.is_empty() {
        // Lab fixtures may use empty fabric secret; still prove dial path with shared bytes.
    }
    let secret = if secret.is_empty() {
        Arc::new(b"full-v1-raft-secret-0123456789".to_vec())
    } else {
        secret
    };

    async fn spawn_tcp(
        registry: Arc<PeerRaftRegistry>,
        secret: Arc<Vec<u8>>,
    ) -> (
        Uuid,
        String,
        spacestorage_controlplane::ControlRaft,
        tokio::task::JoinHandle<()>,
        tokio_util::sync::CancellationToken,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let dial = format!("{}:{}", addr.ip(), addr.port());
        let id = Uuid::now_v7();
        let raft = start_raft_peered_with_secret(
            id,
            Arc::clone(&registry),
            Arc::clone(&secret),
            None,
            None,
        )
        .await
        .unwrap();
        registry.register(id, raft.clone());
        let handler = Arc::new(RegistryRaftHandler {
            registry: Arc::clone(&registry),
            local_id: id,
        });
        let secret_accept = Arc::clone(&secret);
        let accept_cancel = tokio_util::sync::CancellationToken::new();
        let accept_loop_cancel = accept_cancel.clone();
        let accept = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = accept_loop_cancel.cancelled() => break,
                    acc = listener.accept() => {
                let Ok((mut stream, _)) = acc else {
                    break;
                };
                let h = Arc::clone(&handler);
                let s = Arc::clone(&secret_accept);
                tokio::spawn(async move {
                    use spacestorage_internode::{decode_frame, encode_frame, registry as reg};
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 8192];
                    let mut authed = false;
                    loop {
                        let n = match stream.read(&mut tmp).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => n,
                        };
                        buf.extend_from_slice(&tmp[..n]);
                        while let Ok((frame, consumed)) = decode_frame(&buf) {
                            buf.drain(..consumed);
                            if !authed {
                                if frame.payload.as_slice() != s.as_slice() {
                                    return;
                                }
                                authed = true;
                                let _ = stream
                                    .write_all(&encode_frame(reg::MSG_ACK, br#"{"ok":true}"#))
                                    .await;
                                continue;
                            }
                            let Some(kind) = RaftRpcKind::from_msg_type(frame.msg_type) else {
                                continue;
                            };
                            if let Ok(body) = h.handle_raft(kind, &frame.payload).await {
                                let _ = stream.write_all(&encode_frame(reg::MSG_ACK, &body)).await;
                            }
                        }
                    }
                });
                    }
                }
            }
        });
        (id, dial, raft, accept, accept_cancel)
    }

    let n1 = spawn_tcp(Arc::clone(&registry), Arc::clone(&secret)).await;
    let n2 = spawn_tcp(Arc::clone(&registry), Arc::clone(&secret)).await;
    let n3 = spawn_tcp(Arc::clone(&registry), Arc::clone(&secret)).await;
    let mut members = BTreeMap::new();
    members.insert(n1.0, BasicNode::new(n1.1.clone()));
    members.insert(n2.0, BasicNode::new(n2.1.clone()));
    members.insert(n3.0, BasicNode::new(n3.1.clone()));
    bootstrap_multi_voter(&n1.2, members).await.unwrap();

    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    let mut leader = None;
    while tokio::time::Instant::now() < deadline {
        for (id, _, raft, _, _) in [&n1, &n2, &n3] {
            if raft.is_leader() {
                leader = Some(*id);
                break;
            }
        }
        if leader.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    assert!(leader.is_some(), "full v1 raft elected a leader over TCP");

    n1.4.cancel();
    n2.4.cancel();
    n3.4.cancel();
    for accept in [n1.3, n2.3, n3.3] {
        let _ = tokio::time::timeout(Duration::from_secs(2), accept).await;
    }
    a.shutdown().await;
    b.shutdown().await;
    c.shutdown().await;
}
