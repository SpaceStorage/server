#![cfg(feature = "complete-product")]
//! Persistence / durability conformance (US4) (020 T135-T137; FR-120-FR-123/
//! FR-155).
//!
//! Every case boots the **live** [`VectorEngine`] over a real directory through
//! `open_persistent`, mutates it, drops it, and reopens the same directory:
//! recovery is proven by the restart, never asserted in place.

use serde_json::json;
use spacestorage_types::{VectorDatatype, VectorMetric};
use spacestorage_vector::model::named_vector::IndexKind;
use spacestorage_vector::model::payload::PayloadOp;
use spacestorage_vector::{
    AckKind, CollectionSpec, CommitHook, IndexStatus, PointInput, StorageTier, VectorEngine,
    WriteOrdering,
};
use std::sync::Arc;

fn spec(namespace: &str, name: &str, tier: StorageTier) -> CollectionSpec {
    CollectionSpec::new(namespace, name)
        .with_vector(
            "dense",
            2,
            VectorMetric::Cosine,
            VectorDatatype::Float32,
            IndexKind::Plain,
        )
        .with_tier(tier)
}

fn point(id: &str, vector: Vec<f32>, payload: Option<serde_json::Value>) -> PointInput {
    let mut input = PointInput::new(id, "dense", vector);
    if let Some(payload) = payload {
        input = input.with_payload(payload);
    }
    input
}

/// T135 (US4.6; FR-120/FR-155; SC-006): after a node restart every durably
/// acknowledged point/vector mutation is recovered by WAL replay with versions
/// intact.
#[tokio::test]
async fn acknowledged_mutations_survive_a_restart_with_versions_intact() {
    let dir = tempfile::tempdir().unwrap();
    let p1_version;
    let p3_version;
    {
        let engine = VectorEngine::open_persistent(dir.path()).await.unwrap();
        assert!(engine.is_persistent());
        engine
            .create_collection(spec("v", "embeddings", StorageTier::Persistent))
            .await
            .unwrap();

        // Durable ordered writes: every ack is fsynced (`Durable`, waited).
        let acks = engine
            .upsert_ordered(
                "v",
                "embeddings",
                vec![
                    point("p1", vec![1.0, 0.0], Some(json!({"g": "a"}))),
                    point("p2", vec![0.0, 1.0], None),
                    point("p3", vec![1.0, 1.0], None),
                ],
                WriteOrdering::Strong,
            )
            .await
            .unwrap();
        assert_eq!(acks.len(), 3);
        for ack in &acks {
            assert_eq!(ack.ack, AckKind::Durable, "{ack:?}");
            assert!(ack.durability_waited, "{ack:?}");
            assert!(!ack.durability_deferred, "{ack:?}");
        }

        // A durable payload update, a durable vector update, and a durable delete.
        let updated = engine
            .update_payload_ordered(
                "v",
                "embeddings",
                "p1",
                PayloadOp::set(json!({"g": "b"})),
                None,
                WriteOrdering::Strong,
            )
            .await
            .unwrap();
        assert_eq!(updated.ack, AckKind::Durable, "{updated:?}");
        let vectors = engine
            .update_vectors_ordered(
                "v",
                "embeddings",
                "p3",
                "dense",
                vec![2.0, 1.0],
                None,
                WriteOrdering::Strong,
            )
            .await
            .unwrap();
        assert_eq!(vectors.ack, AckKind::Durable, "{vectors:?}");
        let deleted = engine
            .delete_ordered("v", "embeddings", "p2", None, WriteOrdering::Strong)
            .await
            .unwrap();
        assert_eq!(deleted.ack, AckKind::Durable, "{deleted:?}");
        assert!(deleted.notes.iter().any(|n| n == "deleted"), "{deleted:?}");

        // Record the versions the acknowledged writes produced.
        p1_version = engine
            .retrieve("v", "embeddings", &["p1".to_string()])
            .unwrap()[0]
            .version;
        p3_version = engine
            .retrieve("v", "embeddings", &["p3".to_string()])
            .unwrap()[0]
            .version;
        assert_eq!(engine.point_count("v", "embeddings"), 2);
        assert!(engine.durable_lsn() > 0, "the durable WAL advanced");
    }

    // Restart: the same directory reopens with every acknowledged mutation.
    let engine = VectorEngine::open_persistent(dir.path()).await.unwrap();
    assert!(engine.describe_collection("v", "embeddings").is_some());
    assert_eq!(
        engine.point_count("v", "embeddings"),
        2,
        "no acknowledged point lost"
    );

    let p1 = engine
        .retrieve("v", "embeddings", &["p1".to_string()])
        .unwrap();
    assert_eq!(p1.len(), 1);
    assert_eq!(p1[0].version, p1_version, "version recovered exactly");
    assert_eq!(
        p1[0].payload,
        Some(json!({"g": "b"})),
        "durable payload update recovered"
    );
    assert_eq!(p1[0].vectors["dense"], vec![1.0, 0.0]);

    let p3 = engine
        .retrieve("v", "embeddings", &["p3".to_string()])
        .unwrap();
    assert_eq!(p3.len(), 1);
    assert_eq!(p3[0].version, p3_version, "version recovered exactly");
    assert_eq!(
        p3[0].vectors["dense"],
        vec![2.0, 1.0],
        "durable vector update recovered"
    );

    // p2 was durably deleted and does not come back.
    assert!(engine
        .retrieve("v", "embeddings", &["p2".to_string()])
        .unwrap()
        .is_empty());
    assert!(engine.tombstone("v", "embeddings", "p2").is_some());
    // The collection tier survived the restart (FR-123).
    assert_eq!(
        engine.collection_tier("v", "embeddings"),
        Some(StorageTier::Persistent)
    );
}

/// T136 (FR-122): a crash during an index build returns to `absent`/`building`
/// — no partially built index is ever served as complete, and no acknowledged
/// point is lost.
#[tokio::test]
async fn a_crash_during_index_build_never_serves_a_partial_index() {
    let dir = tempfile::tempdir().unwrap();
    {
        let engine = VectorEngine::open_persistent(dir.path()).await.unwrap();
        engine
            .create_collection(spec("v", "embeddings", StorageTier::Persistent))
            .await
            .unwrap();
        engine
            .upsert_ordered(
                "v",
                "embeddings",
                vec![
                    point("p1", vec![1.0, 0.0], None),
                    point("p2", vec![0.0, 1.0], None),
                ],
                WriteOrdering::Strong,
            )
            .await
            .unwrap();

        // Inject a crash after the segment file is written and before the
        // manifest commit (the `building` marker is what survives).
        let hook: CommitHook = Arc::new(|_key| false);
        let err = engine
            .rebuild_index_with_hook("v", "embeddings", Some(hook))
            .await;
        assert!(err.is_err(), "the injected crash surfaces");
        assert_ne!(
            engine.index_status("v", "embeddings", "dense"),
            IndexStatus::Built
        );
        assert_eq!(
            engine.point_count("v", "embeddings"),
            2,
            "no acknowledged point lost"
        );
    }

    // Restart: the aborted build is not served as complete; the points are back.
    let engine = VectorEngine::open_persistent(dir.path()).await.unwrap();
    let status = engine.index_status("v", "embeddings", "dense");
    assert!(
        !status.is_served_complete(),
        "a partial index is never served: {status:?}"
    );
    assert_eq!(engine.point_count("v", "embeddings"), 2);

    // A successful rebuild commits the segment and is served complete.
    engine.rebuild_index("v", "embeddings").await.unwrap();
    assert_eq!(
        engine.index_status("v", "embeddings", "dense"),
        IndexStatus::Built
    );
}

/// T137 (FR-123): a memory-mode collection follows the `003` memory-tier rules —
/// its definition survives a restart, its content may not.
#[tokio::test]
async fn a_memory_tier_collection_keeps_its_definition_but_not_its_content() {
    let dir = tempfile::tempdir().unwrap();
    {
        let engine = VectorEngine::open_persistent(dir.path()).await.unwrap();
        engine
            .create_collection(spec("v", "cache", StorageTier::Memory))
            .await
            .unwrap();
        engine
            .upsert("v", "cache", vec![point("p1", vec![1.0, 0.0], None)])
            .await
            .unwrap();
        // Even a strong (fsynced) write does not make memory-tier content
        // durable: content is not WAL-logged for a memory tier (FR-123).
        engine
            .upsert_ordered(
                "v",
                "cache",
                vec![point("p2", vec![0.0, 1.0], None)],
                WriteOrdering::Strong,
            )
            .await
            .unwrap();
        assert_eq!(engine.point_count("v", "cache"), 2);
        assert_eq!(
            engine.collection_tier("v", "cache"),
            Some(StorageTier::Memory)
        );
    }

    let engine = VectorEngine::open_persistent(dir.path()).await.unwrap();
    assert!(
        engine.describe_collection("v", "cache").is_some(),
        "the definition survives"
    );
    assert_eq!(
        engine.collection_tier("v", "cache"),
        Some(StorageTier::Memory),
        "the tier survives"
    );
    assert_eq!(
        engine.point_count("v", "cache"),
        0,
        "content is not durable in memory mode"
    );
}
