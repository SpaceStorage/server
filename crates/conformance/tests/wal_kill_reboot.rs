//! Kill → reboot → re-read client content from WAL (Redis baseline + edge cases).
//!
//! Baseline: persistent Redis SET survives reboot. Edges: memory-mode content
//! must not survive; every durable-acked multi-key write must survive.

mod support;

use spacestorage_handler_redis::{RedisReply, dispatch_async};
use spacestorage_types::StorageModeChoice;
use support::lab_session::redis_session;
use support::wal_reboot::{
    boot_with_storage, commit_container, commit_container_with_mode, reboot_with_storage,
};
use tempfile::tempdir;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn wal_kill_reboot_reread_redis_content() {
    let dir = tempdir().unwrap();
    let work = dir.path();

    let lab = boot_with_storage(work).await;
    commit_container(&lab, "demo", "redis", "kv_store").await;
    {
        let mut s = redis_session(&lab, "redis");
        assert!(matches!(
            dispatch_async(&mut s, "AUTH", &["demo", "demo"]).await,
            RedisReply::Ok
        ));
        assert!(matches!(
            dispatch_async(&mut s, "SET", &["durable-key", "wal-payload-v1"]).await,
            RedisReply::Ok
        ));
        match dispatch_async(&mut s, "GET", &["durable-key"]).await {
            RedisReply::Bulk(Some(v)) => assert_eq!(v, b"wal-payload-v1"),
            other => panic!("pre-kill GET: {other:?}"),
        }
    }
    let lab = reboot_with_storage(lab).await;
    {
        let mut s = redis_session(&lab, "redis");
        assert!(matches!(
            dispatch_async(&mut s, "AUTH", &["demo", "demo"]).await,
            RedisReply::Ok
        ));
        match dispatch_async(&mut s, "GET", &["durable-key"]).await {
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

    commit_container_with_mode(&lab, "demo", "memkv", "kv_store", StorageModeChoice::Memory).await;
    // Memory-mode K/V acknowledges through commit but is not crash-durable.
    {
        let mut s = redis_session(&lab, "memkv");
        assert!(matches!(
            dispatch_async(&mut s, "AUTH", &["demo", "demo"]).await,
            RedisReply::Ok
        ));
        assert!(matches!(
            dispatch_async(&mut s, "SET", &["ephemeral", "must-vanish"]).await,
            RedisReply::Ok
        ));
        match dispatch_async(&mut s, "GET", &["ephemeral"]).await {
            RedisReply::Bulk(Some(v)) => assert_eq!(v, b"must-vanish"),
            other => panic!("pre-kill memory GET: {other:?}"),
        }
    }

    let lab = reboot_with_storage(lab).await;
    {
        let mut s = redis_session(&lab, "memkv");
        assert!(matches!(
            dispatch_async(&mut s, "AUTH", &["demo", "demo"]).await,
            RedisReply::Ok
        ));
        match dispatch_async(&mut s, "GET", &["ephemeral"]).await {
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
        let mut s = redis_session(&lab, "redis");
        assert!(matches!(
            dispatch_async(&mut s, "AUTH", &["demo", "demo"]).await,
            RedisReply::Ok
        ));
        for (k, v) in [("k1", "v1"), ("k2", "v2"), ("k3", "v3")] {
            assert!(
                matches!(dispatch_async(&mut s, "SET", &[k, v]).await, RedisReply::Ok),
                "SET {k}"
            );
        }
        for (k, v) in [("k1", b"v1"), ("k2", b"v2"), ("k3", b"v3")] {
            match dispatch_async(&mut s, "GET", &[k]).await {
                RedisReply::Bulk(Some(got)) => assert_eq!(got.as_slice(), v),
                other => panic!("pre-kill GET {k}: {other:?}"),
            }
        }
    }

    let lab = reboot_with_storage(lab).await;
    {
        let mut s = redis_session(&lab, "redis");
        assert!(matches!(
            dispatch_async(&mut s, "AUTH", &["demo", "demo"]).await,
            RedisReply::Ok
        ));
        for (k, v) in [("k1", b"v1"), ("k2", b"v2"), ("k3", b"v3")] {
            match dispatch_async(&mut s, "GET", &[k]).await {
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