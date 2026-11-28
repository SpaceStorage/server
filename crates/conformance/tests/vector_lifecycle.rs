#![cfg(feature = "complete-product")]
//! Point lifecycle / versions / write ordering conformance (US4) (020 T071–T075;
//! FR-100–FR-103).
//!
//! Every case drives the live in-process `VectorEngine` through the shared
//! [`EngineLab`]. Durability across a restart is owned by T135/T141 and marked
//! with an explicit reason here (never silently skipped).

mod support;

use serde_json::json;
use spacestorage_vector::filter::{Filter, FilterLeaf};
use spacestorage_vector::model::named_vector::IndexKind;
use spacestorage_vector::model::payload::PayloadOp;
use spacestorage_vector::{
    AckKind, DurabilitySink, PointInput, PointOp, VectorEngine, VectorError, WriteOrdering,
};
use std::sync::Arc;
use support::vector_live::{EngineLab, FixturePoint};

/// T071 (US4.1; FR-100/FR-101): `update payload` `set`/`delete`/`overwrite`/
/// `clear` reflects exactly the requested transform and advances the version.
#[tokio::test]
async fn update_payload_transforms_exactly_and_advances_the_version() {
    let lab = EngineLab::boot().await;
    lab.create_dense("embeddings", "dense", 2, "cosine", "float32", IndexKind::Plain)
        .await;
    lab.upsert(
        "embeddings",
        "dense",
        &[FixturePoint::new("p1", vec![1.0, 0.0]).with_payload(json!({"a": 1}))],
    )
    .await;

    let v1 = lab.retrieve("embeddings", &["p1".to_string()])[0].version;

    // `set` with a nested path creates intermediate objects and merges.
    let v2 = lab
        .update_payload("embeddings", "p1", PayloadOp::set(json!({"b.c": 2, "a": 9})))
        .unwrap();
    assert!(v2 > v1);
    let p = &lab.retrieve("embeddings", &["p1".to_string()])[0];
    assert_eq!(p.payload, Some(json!({"a": 9, "b": {"c": 2}})));
    assert_eq!(p.version, v2);

    // `delete` removes a nested path.
    let v3 = lab
        .update_payload("embeddings", "p1", PayloadOp::delete(vec!["b.c"]))
        .unwrap();
    assert!(v3 > v2);
    assert_eq!(
        lab.retrieve("embeddings", &["p1".to_string()])[0].payload,
        Some(json!({"a": 9, "b": {}}))
    );

    // `overwrite` replaces the whole payload.
    let v4 = lab
        .update_payload("embeddings", "p1", PayloadOp::overwrite(json!({"z": true})))
        .unwrap();
    assert!(v4 > v3);
    assert_eq!(
        lab.retrieve("embeddings", &["p1".to_string()])[0].payload,
        Some(json!({"z": true}))
    );

    // `clear` removes the payload entirely; the version still advanced.
    let v5 = lab
        .update_payload("embeddings", "p1", PayloadOp::clear())
        .unwrap();
    assert!(v5 > v4);
    let p = &lab.retrieve("embeddings", &["p1".to_string()])[0];
    assert_eq!(p.payload, None);
    assert_eq!(p.version, v5);
}

/// T072 (US4.2; FR-100/FR-103): delete by filter, by id, and by vector remove
/// exactly the intended points; a later count/scroll reflects the deletion.
#[tokio::test]
async fn delete_by_filter_id_and_vector_remove_exactly_the_intended_points() {
    let lab = EngineLab::boot().await;
    lab.create_dense("embeddings", "dense", 4, "euclid", "float32", IndexKind::Plain)
        .await;
    let fixture = vec![
        FixturePoint::new("a", vec![1.0, 0.0, 0.0, 0.0]).with_payload(json!({"g": "keep"})),
        FixturePoint::new("b", vec![0.0, 1.0, 0.0, 0.0]).with_payload(json!({"g": "drop"})),
        FixturePoint::new("c", vec![0.0, 0.0, 1.0, 0.0]).with_payload(json!({"g": "drop"})),
        FixturePoint::new("d", vec![0.0, 0.0, 0.0, 1.0]).with_payload(json!({"g": "keep"})),
    ];
    lab.upsert("embeddings", "dense", &fixture).await;
    assert_eq!(lab.point_count("embeddings").await, 4);

    // delete-by-filter removes exactly the matching points.
    let filter = Filter::leaf(FilterLeaf::match_value("g", "drop"));
    let mut removed = lab.delete_by_filter("embeddings", &filter);
    removed.sort();
    assert_eq!(removed, vec!["b".to_string(), "c".to_string()]);
    assert_eq!(lab.point_count("embeddings").await, 2);

    // delete-by-id removes the point and reports absence on a repeat.
    assert!(lab.delete_point("embeddings", "d"));
    assert!(!lab.delete_point("embeddings", "d"));
    assert_eq!(lab.point_count("embeddings").await, 1);

    // delete-by-vector removes the nearest point under the metric.
    let removed = lab.delete_by_vector("embeddings", "dense", vec![1.0, 0.0, 0.0, 0.0], 1);
    assert_eq!(removed, vec!["a".to_string()]);
    assert_eq!(lab.point_count("embeddings").await, 0);

    // A later count/scroll reflects the deletion exactly.
    assert_eq!(lab.engine.count(&lab.namespace, "embeddings").unwrap(), 0);
    let page = lab
        .engine
        .scroll(&lab.namespace, "embeddings", 0, 10)
        .unwrap();
    assert!(page.is_empty());
}

/// T073 (US4.3; FR-101): an expected-version write at the current version
/// succeeds and advances the version; a stale expected version is refused as a
/// conflict with nothing stored.
#[tokio::test]
async fn expected_version_write_succeeds_then_a_stale_one_is_refused() {
    let lab = EngineLab::boot().await;
    lab.create_dense("embeddings", "dense", 2, "cosine", "float32", IndexKind::Plain)
        .await;
    lab.upsert("embeddings", "dense", &[FixturePoint::new("p1", vec![1.0, 0.0])])
        .await;
    let v1 = lab.retrieve("embeddings", &["p1".to_string()])[0].version;

    // The current version succeeds and advances.
    let v2 = lab
        .update_vectors("embeddings", "p1", "dense", vec![0.0, 1.0], Some(v1))
        .unwrap();
    assert!(v2 > v1);

    // The now-stale version is refused as a conflict with nothing stored.
    let err = lab
        .update_vectors("embeddings", "p1", "dense", vec![1.0, 1.0], Some(v1))
        .unwrap_err();
    assert!(
        matches!(err, VectorError::VersionConflict { .. }),
        "expected a version conflict, got {err:?}"
    );
    let p = &lab.retrieve("embeddings", &["p1".to_string()])[0];
    assert_eq!(p.vectors["dense"], vec![0.0, 1.0], "nothing stored");
    assert_eq!(p.version, v2);
}

/// A durability sink that claims a durable (`013`) acknowledgement.
struct DurableSink;

impl DurabilitySink for DurableSink {
    fn confirm(&self, _ordering: WriteOrdering) -> AckKind {
        AckKind::Durable
    }
}

/// T074 (US4.4; FR-102): `strong` is observably stronger than `weak`. The
/// default sink is memory-only, so `strong` honestly reports a deferred
/// durability wait on the blocking pool; an attached durable sink turns the same
/// `strong` ack durable. (`medium` maps onto the same contract.)
#[tokio::test]
async fn strong_write_ordering_is_observably_stronger_than_weak() {
    let lab = EngineLab::boot().await;
    lab.create_dense("embeddings", "dense", 2, "cosine", "float32", IndexKind::Plain)
        .await;

    // weak: acknowledged on the in-memory write, no durability wait.
    let weak = lab
        .upsert_ordered(
            "embeddings",
            vec![PointInput::new("w", "dense", vec![1.0, 0.0])],
            WriteOrdering::Weak,
        )
        .await
        .unwrap();
    assert_eq!(weak.len(), 1);
    assert_eq!(weak[0].ack, AckKind::Memory);
    assert!(!weak[0].durability_waited);
    assert!(!weak[0].durability_deferred);

    // strong: the ack waited on the durability path; the default (memory) sink
    // means durability is honestly deferred to the persistent-WAL story.
    let strong = lab
        .upsert_ordered(
            "embeddings",
            vec![PointInput::new("s", "dense", vec![0.0, 1.0])],
            WriteOrdering::Strong,
        )
        .await
        .unwrap();
    assert_eq!(strong[0].ack, AckKind::Memory);
    assert!(strong[0].durability_waited, "strong must wait on durability");
    assert!(
        strong[0].durability_deferred,
        "no WAL in this phase — strong must not claim durability"
    );
    assert!(
        strong[0].version > weak[0].version,
        "strong is a later write"
    );
    // The durability wait ran on the bounded blocking pool (constitution II).
    assert!(lab.engine.last_durability_thread().is_some());
}

/// T074 follow-on (FR-102): with an attached durable sink, `strong` meets the
/// `013` durable contract and is not deferred.
#[tokio::test]
async fn a_durable_sink_turns_a_strong_ack_durable() {
    let mut lab = EngineLab::boot().await;
    lab.engine = VectorEngine::with_durability(Arc::new(DurableSink));
    lab.create_dense("embeddings", "dense", 2, "cosine", "float32", IndexKind::Plain)
        .await;

    let strong = lab
        .upsert_ordered(
            "embeddings",
            vec![PointInput::new("s", "dense", vec![1.0, 0.0])],
            WriteOrdering::Strong,
        )
        .await
        .unwrap();
    assert_eq!(strong[0].ack, AckKind::Durable);
    assert!(strong[0].durability_waited);
    assert!(!strong[0].durability_deferred);

    // A weak write stays observably weaker even with a durable sink attached.
    let weak = lab
        .upsert_ordered(
            "embeddings",
            vec![PointInput::new("w", "dense", vec![0.0, 1.0])],
            WriteOrdering::Weak,
        )
        .await
        .unwrap();
    assert_eq!(weak[0].ack, AckKind::Memory);
    assert!(!weak[0].durability_waited);
}

/// T075 (US4.5; FR-100/FR-075): a batch of mixed upserts/updates/deletes applies
/// each per its contract and reports per-operation outcomes.
#[tokio::test]
async fn a_mixed_batch_reports_per_operation_outcomes() {
    let lab = EngineLab::boot().await;
    lab.create_dense("embeddings", "dense", 2, "cosine", "float32", IndexKind::Plain)
        .await;
    lab.upsert(
        "embeddings",
        "dense",
        &[FixturePoint::new("exist", vec![1.0, 0.0]).with_payload(json!({"g": 1}))],
    )
    .await;

    let ops = vec![
        PointOp::upsert(PointInput::new("new", "dense", vec![0.0, 1.0])),
        PointOp::update_vectors("exist", "dense", vec![0.5, 0.5]),
        PointOp::update_payload("exist", PayloadOp::set(json!({"g": 3}))),
        PointOp::delete("exist"),
        // A missing point is refused alone.
        PointOp::update_vectors("missing", "dense", vec![1.0, 1.0]),
        // A wrong dimension is refused alone.
        PointOp::upsert(PointInput::new("bad", "dense", vec![1.0])),
    ];
    let outcome = lab.apply_batch("embeddings", ops).await.unwrap();
    assert_eq!(outcome.operations.len(), 6);
    assert!(outcome.operations[0].ok, "upsert applies");
    assert!(outcome.operations[1].ok, "update vectors applies");
    assert!(outcome.operations[2].ok, "update payload applies");
    assert!(outcome.operations[3].ok, "delete applies");
    assert!(!outcome.operations[4].ok, "missing point refused alone");
    assert!(!outcome.operations[5].ok, "wrong dimension refused alone");
    assert_eq!(outcome.succeeded, 4);
    assert_eq!(outcome.failed, 2);
    // Every applied op reports the version it produced.
    assert!(outcome.operations[0].version.is_some());
    assert!(outcome.operations[3].version.is_some());

    // The batch applied each contract: "new" exists, "exist" is gone.
    assert_eq!(lab.point_count("embeddings").await, 1);
    let ids: Vec<String> = lab
        .engine
        .scroll(&lab.namespace, "embeddings", 0, 10)
        .unwrap()
        .into_iter()
        .map(|p| p.id)
        .collect();
    assert_eq!(ids, vec!["new".to_string()]);
}

/// T135/T141 (FR-120/FR-155): a durably acknowledged write is recovered across a
/// restart (WAL replay) with the point and its version intact. Completed here as
/// the Phase 6 hold-out the spec named for T135.
#[tokio::test]
async fn restart_durability_is_t135() {
    use spacestorage_types::{VectorDatatype, VectorMetric};
    use spacestorage_vector::{CollectionSpec, StorageTier};

    let dir = tempfile::tempdir().unwrap();
    let expected_version;
    {
        let engine = VectorEngine::open_persistent(dir.path()).await.unwrap();
        let spec = CollectionSpec::new("v", "embeddings")
            .with_vector(
                "dense",
                2,
                VectorMetric::Cosine,
                VectorDatatype::Float32,
                IndexKind::Plain,
            )
            .with_tier(StorageTier::Persistent);
        engine.create_collection(spec).await.unwrap();
        engine
            .upsert_ordered(
                "v",
                "embeddings",
                vec![PointInput::new("p1", "dense", vec![1.0, 0.0])
                    .with_payload(json!({"g": "a"}))],
                WriteOrdering::Strong,
            )
            .await
            .unwrap();
        expected_version = engine
            .retrieve("v", "embeddings", &["p1".to_string()])
            .unwrap()[0]
            .version;
    }

    let engine = VectorEngine::open_persistent(dir.path()).await.unwrap();
    let recovered = engine
        .retrieve("v", "embeddings", &["p1".to_string()])
        .unwrap();
    assert_eq!(recovered.len(), 1, "an acknowledged point is recovered");
    assert_eq!(recovered[0].version, expected_version, "version intact");
    assert_eq!(recovered[0].payload, Some(json!({"g": "a"})));
    assert_eq!(recovered[0].vectors["dense"], vec![1.0, 0.0]);
}
