//! Kill → reboot → re-read Cassandra client content from WAL.

mod support;

use spacestorage_handler_cassandra::{CassandraReply, SessionState, dispatch};
use std::sync::Arc;
use support::wal_reboot::{boot_with_storage, commit_container, reboot_with_storage};
use tempfile::tempdir;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn wal_kill_reboot_reread_cassandra_content() {
    let dir = tempdir().unwrap();
    let lab = boot_with_storage(dir.path()).await;
    commit_container(&lab, "demo", "wal_cql", "kv_store").await;

    {
        let mut s = SessionState::demo(Arc::clone(&lab.node.catalog));
        assert!(matches!(
            dispatch(&mut s, "CREATE", &["TABLE", "wal_cql"]),
            CassandraReply::Ok
        ));
        assert!(matches!(
            dispatch(&mut s, "INSERT", &["wal_cql", "k1", "wal-cql-payload"]),
            CassandraReply::Ok
        ));
        match dispatch(&mut s, "SELECT", &["wal_cql", "k1"]) {
            CassandraReply::Rows(r) => assert_eq!(r[0].1, "wal-cql-payload"),
            other => panic!("pre-kill SELECT: {other:?}"),
        }
    }

    let lab = reboot_with_storage(lab).await;
    {
        let mut s = SessionState::demo(Arc::clone(&lab.node.catalog));
        match dispatch(&mut s, "SELECT", &["wal_cql", "k1"]) {
            CassandraReply::Rows(r) => {
                assert_eq!(r.len(), 1, "CQL row must survive kill→reboot");
                assert_eq!(r[0].1, "wal-cql-payload");
            }
            other => panic!("post-reboot SELECT: {other:?}"),
        }
    }
    lab.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn wal_kill_reboot_cassandra_multi_key_acked_survive() {
    let dir = tempdir().unwrap();
    let lab = boot_with_storage(dir.path()).await;
    commit_container(&lab, "demo", "wal_multi", "kv_store").await;

    {
        let mut s = SessionState::demo(Arc::clone(&lab.node.catalog));
        assert!(matches!(
            dispatch(&mut s, "CREATE", &["TABLE", "wal_multi"]),
            CassandraReply::Ok
        ));
        for (k, v) in [("a", "1"), ("b", "2"), ("c", "3")] {
            assert!(matches!(
                dispatch(&mut s, "INSERT", &["wal_multi", k, v]),
                CassandraReply::Ok
            ));
        }
    }

    let lab = reboot_with_storage(lab).await;
    {
        let mut s = SessionState::demo(Arc::clone(&lab.node.catalog));
        for (k, v) in [("a", "1"), ("b", "2"), ("c", "3")] {
            match dispatch(&mut s, "SELECT", &["wal_multi", k]) {
                CassandraReply::Rows(r) => {
                    assert_eq!(r[0].1, v, "durable-acked CQL key {k} must survive reboot")
                }
                other => panic!("post-reboot SELECT {k}: {other:?}"),
            }
        }
    }
    lab.shutdown().await;
}
