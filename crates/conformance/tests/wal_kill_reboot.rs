//! Kill → reboot → re-read client content from WAL (Redis baseline + edge cases).
//!
//! Baseline: persistent Redis SET survives reboot. Edges: memory-mode content
//! must not survive; every durable-acked multi-key write must survive.

mod support;

use spacestorage_handler_redis::{RedisReply, SessionState, dispatch};
use spacestorage_types::{L3Model, StorageModeChoice};
use std::sync::Arc;
use support::wal_reboot::{boot_with_storage, commit_container, reboot_with_storage};
use tempfile::tempdir;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn wal_kill_reboot_reread_redis_content() {
    let dir = tempdir().unwrap();
    let work = dir.path();

    let lab = boot_with_storage(work).await;
    commit_container(&lab, "demo", "redis", "kv_store").await;
    {
        let mut s = SessionState::demo(Arc::clone(&lab.node.catalog));
        assert!(matches!(
            dispatch(&mut s, "AUTH", &["demo", "demo"]),
            RedisReply::Ok
        ));
        assert!(matches!(
            dispatch(&mut s, "SET", &["durable-key", "wal-payload-v1"]),
            RedisReply::Ok
        ));
        match dispatch(&mut s, "GET", &["durable-key"]) {
            RedisReply::Bulk(Some(v)) => assert_eq!(v, b"wal-payload-v1"),
            other => panic!("pre-kill GET: {other:?}"),
        }
    }
    let lab = reboot_with_storage(lab).await;
    {
        let mut s = SessionState::demo(Arc::clone(&lab.node.catalog));
        assert!(matches!(
            dispatch(&mut s, "AUTH", &["demo", "demo"]),
            RedisReply::Ok
        ));
        match dispatch(&mut s, "GET", &["durable-key"]) {
            RedisReply::Bulk(Some(v)) => assert_eq!(
                v, b"wal-payload-v1",
                "client content must survive kill→reboot via WAL"
            ),
            other => panic!("post-reboot GET: {other:?}"),
        }
    }
    lab.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn wal_kill_reboot_memory_mode_does_not_survive() {
    let dir = tempdir().unwrap();
    let lab = boot_with_storage(dir.path()).await;

    {
        let mut cat = lab.node.catalog.write().expect("catalog");
        cat.create(
            "demo",
            "memkv",
            L3Model::KvStore,
            false,
            None,
            StorageModeChoice::Memory,
        )
        .expect("admin-create memory K/V");
    }
    {
        let mut s = SessionState::demo(Arc::clone(&lab.node.catalog));
        s.container = "memkv".into();
        assert!(matches!(
            dispatch(&mut s, "AUTH", &["demo", "demo"]),
            RedisReply::Ok
        ));
        assert!(matches!(
            dispatch(&mut s, "SET", &["ephemeral", "must-vanish"]),
            RedisReply::Ok
        ));
        match dispatch(&mut s, "GET", &["ephemeral"]) {
            RedisReply::Bulk(Some(v)) => assert_eq!(v, b"must-vanish"),
            other => panic!("pre-kill memory GET: {other:?}"),
        }
    }

    let lab = reboot_with_storage(lab).await;
    {
        let mut s = SessionState::demo(Arc::clone(&lab.node.catalog));
        s.container = "memkv".into();
        assert!(matches!(
            dispatch(&mut s, "AUTH", &["demo", "demo"]),
            RedisReply::Ok
        ));
        match dispatch(&mut s, "GET", &["ephemeral"]) {
            RedisReply::Bulk(None) => {}
            other => panic!("memory-mode content must not survive reboot: {other:?}"),
        }
    }
    lab.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn wal_kill_reboot_multi_key_only_acked_survive() {
    let dir = tempdir().unwrap();
    let lab = boot_with_storage(dir.path()).await;
    commit_container(&lab, "demo", "redis", "kv_store").await;

    {
        let mut s = SessionState::demo(Arc::clone(&lab.node.catalog));
        assert!(matches!(
            dispatch(&mut s, "AUTH", &["demo", "demo"]),
            RedisReply::Ok
        ));
        // Successive SETs (each acked) — FirstBinary dispatch has no MSET path here.
        for (k, v) in [("k1", "v1"), ("k2", "v2"), ("k3", "v3")] {
            assert!(
                matches!(dispatch(&mut s, "SET", &[k, v]), RedisReply::Ok),
                "SET {k}"
            );
        }
        for (k, v) in [("k1", b"v1"), ("k2", b"v2"), ("k3", b"v3")] {
            match dispatch(&mut s, "GET", &[k]) {
                RedisReply::Bulk(Some(got)) => assert_eq!(got.as_slice(), v),
                other => panic!("pre-kill GET {k}: {other:?}"),
            }
        }
    }

    let lab = reboot_with_storage(lab).await;
    {
        let mut s = SessionState::demo(Arc::clone(&lab.node.catalog));
        assert!(matches!(
            dispatch(&mut s, "AUTH", &["demo", "demo"]),
            RedisReply::Ok
        ));
        for (k, v) in [("k1", b"v1"), ("k2", b"v2"), ("k3", b"v3")] {
            match dispatch(&mut s, "GET", &[k]) {
                RedisReply::Bulk(Some(got)) => assert_eq!(
                    got.as_slice(),
                    v,
                    "durable-acked multi-key {k} must survive reboot"
                ),
                other => panic!("post-reboot GET {k}: {other:?}"),
            }
        }
    }
    lab.shutdown().await;
}
