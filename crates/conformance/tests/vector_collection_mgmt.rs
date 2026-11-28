#![cfg(feature = "complete-product")]
//! Collection management / optimizers / aliases / snapshots conformance (US3) — 020 T057–T061 (FR-150).
//!
//! Every case drives the live in-process `VectorEngine` (never a mock) — the
//! config groups, strict mode, `arc-swap` alias repoint, collection/full-storage
//! snapshot round-trip, and an observable optimizer pass.

mod support;

use serde_json::json;
use spacestorage_vector::filter::{Filter, FilterLeaf};
use spacestorage_vector::model::named_vector::IndexKind;
use spacestorage_vector::payload_index::PayloadIndexKind;
use spacestorage_vector::{PointInput, SearchRequest, VectorError};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use support::vector_live::{EngineLab, FixturePoint};

fn ids(result: &spacestorage_vector::SearchResult) -> Vec<String> {
    result.results.iter().map(|r| r.id.clone()).collect()
}

/// T057 (US3.1; FR-090): every config group is updatable, the description
/// reports each value, and it marks default versus explicit provenance. An
/// in-place vector dimension change is refused pointing at `010`; an unknown
/// config key is refused naming the key.
#[tokio::test]
async fn config_groups_report_value_and_provenance() {
    let lab = EngineLab::boot().await;
    lab.create_dense("embeddings", "dense", 4, "cosine", "float32", IndexKind::Plain)
        .await;

    let desc = lab
        .engine
        .describe_collection(&lab.namespace, "embeddings")
        .expect("described");
    for key in [
        "hnsw.m",
        "hnsw.ef_construct",
        "hnsw.full_scan_threshold",
        "hnsw.max_indexing_threads",
        "hnsw.on_disk",
        "hnsw.payload_m",
        "optimizer.indexing_threshold",
        "optimizer.memmap_threshold",
        "optimizer.deleted_threshold",
        "optimizer.max_segment_size",
        "optimizer.max_segment_count",
        "optimizer.vacuum",
        "wal.capacity_mb",
        "wal.segments_ahead",
        "quantization.mode",
        "quantization.rescore",
        "quantization.oversampling",
        "quantization.ignore",
        "strict_mode",
        "sparse.idf",
        "sparse.fields",
    ] {
        assert!(desc.config.contains_key(key), "config key {key} missing");
        assert_eq!(
            desc.config_provenance.get(key).map(String::as_str),
            Some("default"),
            "config key {key} should start as a default"
        );
    }
    assert_eq!(desc.config["hnsw.m"], json!(16));

    // Update every group (vector params aside — those are frozen, FR-004).
    lab.engine
        .update_collection_config(&lab.namespace, "embeddings", "hnsw.m", &json!(32))
        .unwrap();
    lab.engine
        .update_collection_config(
            &lab.namespace,
            "embeddings",
            "optimizer.indexing_threshold",
            &json!(2),
        )
        .unwrap();
    lab.engine
        .update_collection_config(&lab.namespace, "embeddings", "wal.capacity_mb", &json!(64))
        .unwrap();
    lab.engine
        .update_collection_config(
            &lab.namespace,
            "embeddings",
            "quantization.mode",
            &json!("scalar_int8"),
        )
        .unwrap();
    lab.engine
        .update_collection_config(&lab.namespace, "embeddings", "strict_mode", &json!(true))
        .unwrap();
    lab.engine
        .update_collection_config(&lab.namespace, "embeddings", "sparse.fields", &json!(["tags"]))
        .unwrap();
    lab.engine
        .update_collection_config(&lab.namespace, "embeddings", "sparse.idf", &json!(true))
        .unwrap();

    let desc = lab
        .engine
        .describe_collection(&lab.namespace, "embeddings")
        .expect("described");
    assert_eq!(desc.config["hnsw.m"], json!(32));
    assert_eq!(desc.config["optimizer.indexing_threshold"], json!(2));
    assert_eq!(desc.config["wal.capacity_mb"], json!(64));
    assert_eq!(desc.config["quantization.mode"], json!("scalar_int8"));
    assert_eq!(desc.config["strict_mode"], json!(true));
    assert_eq!(desc.config["sparse.fields"], json!(["tags"]));
    assert_eq!(desc.config["sparse.idf"], json!(true));
    for key in [
        "hnsw.m",
        "optimizer.indexing_threshold",
        "wal.capacity_mb",
        "quantization.mode",
        "strict_mode",
        "sparse.fields",
        "sparse.idf",
    ] {
        assert_eq!(
            desc.config_provenance.get(key).map(String::as_str),
            Some("explicit"),
            "config key {key} was explicitly set"
        );
    }
    assert_eq!(
        desc.config_provenance.get("hnsw.ef_construct").map(String::as_str),
        Some("default")
    );
    assert!(desc.strict_mode, "strict mode flag reported true");

    // In-place dimension change refused, pointing at the 010 transform.
    let err = lab
        .engine
        .update_collection_config(&lab.namespace, "embeddings", "vector.dense.dimension", &json!(8))
        .unwrap_err();
    assert!(matches!(err, VectorError::FieldChangeRefused { .. }), "{err:?}");
    assert!(err.to_string().contains("010"), "{err}");

    // Unknown key refused naming the key (no silent acceptance).
    let err = lab
        .engine
        .update_collection_config(&lab.namespace, "embeddings", "experimental.magic", &json!(1))
        .unwrap_err();
    assert!(err.to_string().contains("experimental.magic"), "{err}");
}

/// T058 (US3.2; FR-091): strict mode ON refuses an unknown-vector upsert / wrong
/// dimension / strict-filter violation naming the constraint; strict OFF applies
/// the documented permissive behaviour (unknown vector ignored, fallback scan).
#[tokio::test]
async fn strict_mode_on_refuses_and_off_is_permissive() {
    let lab = EngineLab::boot().await;
    lab.create_dense("embeddings", "dense", 3, "cosine", "float32", IndexKind::Plain)
        .await;

    // Strict OFF (default): an upsert naming an undeclared vector is permissively
    // ignored (nothing stored); a declared write with a payload lands.
    lab.upsert_points(
        "embeddings",
        vec![PointInput::new("ghost-point", "ghost", vec![1.0, 2.0, 3.0])],
    )
    .await
    .unwrap();
    assert_eq!(lab.point_count("embeddings").await, 0, "permissive: unknown vector ignored");

    lab.upsert_points(
        "embeddings",
        vec![PointInput::new("p1", "dense", vec![1.0, 0.0, 0.0])
            .with_payload(json!({"g": "a"}))],
    )
    .await
    .unwrap();

    // Strict OFF: a filter over a field with no payload index falls back and is
    // still correct, reporting `index_used=false` (FR-064).
    let mut req = SearchRequest::nearest("dense", vec![1.0, 0.0, 0.0], 5);
    req.filter = Some(Filter::leaf(FilterLeaf::match_value("g", "a")));
    let res = lab.search_req("embeddings", req.clone()).await.unwrap();
    assert_eq!(ids(&res), vec!["p1".to_string()]);
    assert!(!res.index_used, "no index → fallback reports index_used=false");

    // Turn strict mode ON.
    lab.engine
        .update_collection_config(&lab.namespace, "embeddings", "strict_mode", &json!(true))
        .unwrap();

    // Unknown-vector upsert refused naming the vector and the declared set.
    let err = lab
        .upsert_points("embeddings", vec![PointInput::new("p2", "ghost", vec![1.0, 2.0, 3.0])])
        .await
        .unwrap_err();
    assert!(
        matches!(err, VectorError::StrictViolation { rule: "unknown_vector", .. }),
        "{err:?}"
    );
    let msg = err.to_string();
    assert!(msg.contains("ghost") && msg.contains("dense"), "{msg}");

    // Wrong dimension refused always (FR-004), even with strict on.
    let err = lab
        .upsert_points("embeddings", vec![PointInput::new("p3", "dense", vec![1.0])])
        .await
        .unwrap_err();
    assert!(matches!(err, VectorError::DimensionMismatch { .. }), "{err:?}");

    // Strict filter rule: a query on a field with no index is refused naming it.
    let err = lab.search_req("embeddings", req.clone()).await.unwrap_err();
    assert!(
        matches!(err, VectorError::StrictViolation { rule: "unindexed_filter", .. }),
        "{err:?}"
    );
    assert!(err.to_string().contains('g'), "{err}");

    // Creating the index satisfies the strict-filter rule.
    lab.create_payload_index("embeddings", "g", PayloadIndexKind::Keyword).await;
    let res = lab.search_req("embeddings", req).await.unwrap();
    assert_eq!(ids(&res), vec!["p1".to_string()]);
}

/// T059 (US3.3; FR-092): alias `products → A` repointed atomically to B while a
/// reader keeps resolving — no window where the alias is missing; an alias to a
/// deleted collection fails with a named error, never silently retargets.
#[tokio::test]
async fn alias_repoint_is_atomic_and_window_free() {
    let lab = EngineLab::boot().await;
    lab.create_dense("a", "dense", 2, "cosine", "float32", IndexKind::Plain).await;
    lab.create_dense("b", "dense", 2, "cosine", "float32", IndexKind::Plain).await;
    lab.upsert("a", "dense", &[FixturePoint::new("a1", vec![1.0, 0.0])]).await;
    lab.upsert("b", "dense", &[FixturePoint::new("b1", vec![1.0, 0.0])]).await;

    lab.engine.create_alias(&lab.namespace, "products", "a").unwrap();
    assert_eq!(lab.engine.resolve_alias(&lab.namespace, "products").unwrap(), "a");
    let res = lab.search("products", "dense", &[1.0, 0.0], 5, false).await;
    assert_eq!(ids(&res), vec!["a1".to_string()], "reader through the alias sees A");

    // A concurrent reader must never see a missing (or errored) alias while the
    // main thread repoints. `arc-swap` replaces the map atomically.
    let engine = lab.engine.clone();
    let stop = Arc::new(AtomicBool::new(false));
    let reader = {
        let engine = engine.clone();
        let stop = Arc::clone(&stop);
        std::thread::spawn(move || {
            let (mut seen_a, mut seen_b, mut missing) = (false, false, false);
            while !stop.load(Ordering::Relaxed) {
                match engine.resolve_alias("vector", "products") {
                    Ok(target) if target == "a" => seen_a = true,
                    Ok(target) if target == "b" => seen_b = true,
                    Ok(_) => {}
                    Err(_) => missing = true,
                }
            }
            (missing, seen_a, seen_b)
        })
    };
    for _ in 0..2_000 {
        lab.engine.repoint_alias(&lab.namespace, "products", "b").unwrap();
        lab.engine.repoint_alias(&lab.namespace, "products", "a").unwrap();
    }
    lab.engine.repoint_alias(&lab.namespace, "products", "b").unwrap();
    stop.store(true, Ordering::Relaxed);
    let (missing, seen_a, seen_b) = reader.join().unwrap();
    assert!(!missing, "no reader observed a missing alias during repoint");
    assert!(seen_a && seen_b, "the reader observed both targets");

    // The alias now resolves to B.
    assert_eq!(lab.engine.resolve_alias(&lab.namespace, "products").unwrap(), "b");
    let res = lab.search("products", "dense", &[1.0, 0.0], 5, false).await;
    assert_eq!(ids(&res), vec!["b1".to_string()]);

    // Dropping B makes alias resolution fail with a named error — never a silent
    // retarget back to A.
    lab.engine.drop_collection(&lab.namespace, "b").unwrap();
    let err = lab
        .search_req("products", SearchRequest::nearest("dense", vec![1.0, 0.0], 5))
        .await
        .unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("products") && msg.contains('b'), "{msg}");
    assert!(lab.engine.resolve_alias(&lab.namespace, "products").is_err());
}

/// T060 (US3.4/US3.5; FR-093; SC-012): a collection snapshot restored under a new
/// name matches the source (point count, ids, vectors, payloads, config); a
/// full-storage snapshot restores every collection + alias present at capture.
#[tokio::test]
async fn collection_and_full_storage_snapshots_restore_to_source() {
    let lab = EngineLab::boot().await;
    lab.create_dense("src", "dense", 3, "cosine", "float32", IndexKind::Plain).await;
    let fixture: Vec<FixturePoint> = (0..6)
        .map(|i| {
            FixturePoint::new(
                format!("p{i}"),
                vec![(i % 3) as f32, (i % 2) as f32, 1.0],
            )
            .with_payload(json!({"g": format!("g{}", i % 2), "n": i}))
        })
        .collect();
    lab.upsert("src", "dense", &fixture).await;
    lab.create_payload_index("src", "g", PayloadIndexKind::Keyword).await;
    lab.engine
        .update_collection_config(&lab.namespace, "src", "hnsw.m", &json!(24))
        .unwrap();
    lab.engine.create_alias(&lab.namespace, "products", "src").unwrap();

    let query = [1.0_f32, 0.0, 1.0];

    let snap = lab.engine.snapshot_collection(&lab.namespace, "src").await.unwrap();
    lab.engine.restore_collection(&snap, Some("copy")).unwrap();

    // Source equivalence: point count, ids, vectors, payloads, config.
    assert_eq!(
        lab.engine.point_count(&lab.namespace, "copy"),
        lab.engine.point_count(&lab.namespace, "src")
    );
    let src_points = lab.engine.scroll(&lab.namespace, "src", 0, 100).unwrap();
    let copy_points = lab.engine.scroll(&lab.namespace, "copy", 0, 100).unwrap();
    assert_eq!(src_points, copy_points, "points (ids/vectors/payloads/versions) match");

    let sd = lab.engine.describe_collection(&lab.namespace, "src").unwrap();
    let cd = lab.engine.describe_collection(&lab.namespace, "copy").unwrap();
    assert_eq!(sd.vectors, cd.vectors, "named-vector config matches");
    assert_eq!(sd.config, cd.config, "effective config matches");
    assert_eq!(sd.config_provenance, cd.config_provenance, "provenance matches");

    let a = lab.search("src", "dense", &query, 3, true).await;
    let b = lab.search("copy", "dense", &query, 3, true).await;
    assert_eq!(ids(&a), ids(&b), "search equivalence");

    // Bytes round-trip (serialization on the blocking pool) restores too.
    let bytes = lab.engine.snapshot_collection_bytes(&lab.namespace, "src").await.unwrap();
    lab.engine.restore_collection_bytes(&bytes, Some("copy2")).await.unwrap();
    assert_eq!(
        lab.engine.point_count(&lab.namespace, "copy2"),
        fixture.len(),
        "bytes round-trip restores every point"
    );
    let copy2 = lab.engine.scroll(&lab.namespace, "copy2", 0, 100).unwrap();
    assert_eq!(src_points, copy2);

    // Full-storage snapshot: every collection + alias captured.
    let full = lab.engine.snapshot_full_storage();
    let fresh = EngineLab::boot().await;
    fresh.engine.restore_full_storage(&full).unwrap();
    assert!(fresh.engine.describe_collection(&lab.namespace, "src").is_some());
    assert!(fresh.engine.describe_collection(&lab.namespace, "copy").is_some());
    assert_eq!(
        fresh.engine.resolve_alias(&lab.namespace, "products").unwrap(),
        "src"
    );
    assert_eq!(fresh.engine.point_count(&lab.namespace, "src"), fixture.len());
}

/// T060 follow-on / T135/T141 (FR-093/FR-120/FR-122): a snapshot captured over a
/// durable collection restores **after a restart** to the source content, and the
/// source itself survives the restart with versions intact.
#[tokio::test]
async fn snapshot_restore_survives_restart_is_t135() {
    use spacestorage_types::{VectorDatatype, VectorMetric};
    use spacestorage_vector::{CollectionSpec, StorageTier, VectorEngine, WriteOrdering};

    let dir = tempfile::tempdir().unwrap();
    let mut expected = Vec::new();
    {
        let engine = VectorEngine::open_persistent(dir.path()).await.unwrap();
        let spec = CollectionSpec::new("v", "src")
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
                "src",
                vec![
                    PointInput::new("p1", "dense", vec![1.0, 0.0]).with_payload(json!({"g": "a"})),
                    PointInput::new("p2", "dense", vec![0.0, 1.0]),
                ],
                WriteOrdering::Strong,
            )
            .await
            .unwrap();
        expected = engine.scroll("v", "src", 0, 10).unwrap();
        assert_eq!(expected.len(), 2);
    }

    // The durable source survives the restart with identical content + versions.
    let engine = VectorEngine::open_persistent(dir.path()).await.unwrap();
    assert_eq!(
        engine.scroll("v", "src", 0, 10).unwrap(),
        expected,
        "the source survives the restart"
    );

    // A snapshot captured *after* the restart restores to the same content
    // (restore-after-restart, both the in-memory and serialized paths).
    let snapshot = engine.snapshot_collection("v", "src").await.unwrap();
    let bytes = engine
        .snapshot_collection_bytes("v", "src")
        .await
        .unwrap();
    engine.restore_collection(&snapshot, Some("copy")).unwrap();
    assert_eq!(engine.scroll("v", "copy", 0, 10).unwrap(), expected);
    engine
        .restore_collection_bytes(&bytes, Some("copy2"))
        .await
        .unwrap();
    assert_eq!(engine.scroll("v", "copy2", 0, 10).unwrap(), expected);
}

/// T061 (US3.6; FR-094): with unindexed/deleted surplus, an optimizer pass at the
/// configured thresholds indexes/merges/vacuums and the observable
/// segment/indexed/deleted state reflects the pass.
#[tokio::test]
async fn optimizer_pass_indexes_merges_and_vacuums_observably() {
    let lab = EngineLab::boot().await;
    lab.create_dense("embeddings", "dense", 2, "cosine", "float32", IndexKind::Hnsw)
        .await;
    lab.engine
        .update_collection_config(&lab.namespace, "embeddings", "optimizer.indexing_threshold", &json!(2))
        .unwrap();

    // Three write batches grow the segment count; one delete leaves a tombstone.
    lab.upsert("embeddings", "dense", &[FixturePoint::new("p1", vec![1.0, 0.0])]).await;
    lab.upsert("embeddings", "dense", &[FixturePoint::new("p2", vec![0.0, 1.0])]).await;
    lab.upsert("embeddings", "dense", &[FixturePoint::new("p3", vec![1.0, 1.0])]).await;
    assert!(lab
        .engine
        .delete_point(&lab.namespace, "embeddings", "p3")
        .unwrap());

    let before = lab
        .engine
        .optimizer_state(&lab.namespace, "embeddings")
        .unwrap();
    assert!(before.unindexed_points >= 2, "{before:?}");
    assert!(before.deleted_points >= 1, "{before:?}");
    assert!(before.segments >= 2, "{before:?}");

    let after = lab
        .engine
        .run_optimizer(&lab.namespace, "embeddings", false)
        .await
        .unwrap();
    assert_eq!(after.unindexed_points, 0, "indexed the surplus");
    assert_eq!(after.deleted_points, 0, "vacuumed tombstones");
    assert_eq!(after.indexed_points, 2, "indexed the live points");
    assert_eq!(after.segments, 1, "merged the segments");
    assert_eq!(after.passes, 1);

    // The pass ran on the blocking pool (constitution II).
    assert!(lab.engine.last_index_build_thread().is_some());
    // The collection stays queryable after the pass.
    let res = lab.search("embeddings", "dense", &[1.0, 0.0], 5, false).await;
    assert_eq!(ids(&res).len(), 2);
}
