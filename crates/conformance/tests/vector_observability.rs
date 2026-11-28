#![cfg(feature = "complete-product")]
//! Vector observability + recall gate conformance (US8) (020 T143–T145; FR-150).
//!
//! The quantization-controls acceptance (T076, FR-051/FR-052) lands here per the
//! tasks.md judgement call: quantization is a shared US1/US4 capability, and its
//! acceptance lives with the phase that implements it (T081–T084). This module
//! also stays wired for the US8 `db_hnsw_*` / recall-gate cases.

mod support;

use serde_json::json;
use spacestorage_observability::SeriesSnapshot;
use spacestorage_vector::model::named_vector::IndexKind;
use spacestorage_vector::observability::{
    run_recall_gate, DB_HNSW_EDGES, DB_HNSW_NODES, DB_HNSW_SEARCH_DURATION, DB_HNSW_SEARCH_EF,
    VECTOR_ACCESS_TOTAL, VECTOR_DELETED_POINTS, VECTOR_HITS_TOTAL, VECTOR_INDEXED_POINTS,
    VECTOR_MISSES_TOTAL, VECTOR_OPERATION_DURATION, VECTOR_SEGMENTS,
};
use spacestorage_vector::{SearchRequest, SearchResult};
use support::vector_live::{brute_force_topk, EngineLab, FixturePoint};

/// Every series emitted under `name`.
fn series<'a>(snaps: &'a [SeriesSnapshot], name: &str) -> Vec<&'a SeriesSnapshot> {
    snaps.iter().filter(|s| s.name == name).collect()
}

/// Whether a series carries the whole `008` / `003` FR-044 label set for a
/// vector collection (type name, level, namespace, collection).
fn has_collection_labels(s: &SeriesSnapshot, namespace: &str, collection: &str) -> bool {
    s.labels.get("type") == Some("vector_collection")
        && s.labels.get("level") == Some("L2")
        && s.labels.get("namespace") == Some(namespace)
        && s.labels.get("collection") == Some(collection)
}

/// A well-separated euclid fixture on the x-axis: point `p{i}` sits at `[i,0,0,0]`,
/// so the nearest neighbours of the origin are unambiguous and ordered.
fn line_fixture(n: usize) -> Vec<FixturePoint> {
    (0..n)
        .map(|i| FixturePoint::new(format!("p{i:02}"), vec![i as f32, 0.0, 0.0, 0.0]))
        .collect()
}

/// A well-separated fixture so an approximate index can recover the true top-k.
fn fixture() -> Vec<FixturePoint> {
    vec![
        FixturePoint::new("a", vec![1.0, 0.0, 0.0, 0.0]).with_payload(json!({"g": "a"})),
        FixturePoint::new("b", vec![0.95, 0.05, 0.0, 0.0]).with_payload(json!({"g": "b"})),
        FixturePoint::new("c", vec![0.0, 1.0, 0.0, 0.0]).with_payload(json!({"g": "c"})),
        FixturePoint::new("d", vec![0.0, 0.0, 1.0, 0.0]).with_payload(json!({"g": "d"})),
        FixturePoint::new("e", vec![-1.0, 0.0, 0.0, 0.0]).with_payload(json!({"g": "e"})),
    ]
}

fn ids(res: &SearchResult) -> Vec<String> {
    res.results.iter().map(|r| r.id.clone()).collect()
}

/// T143 (US8.1; FR-140; SC-004): after a search workload over a populated HNSW
/// index, all four declared `db_hnsw_*` series emit with the `008`/`003` label
/// set and non-degenerate values — 0 declared-but-silent series.
#[tokio::test]
async fn declared_hnsw_series_emit_with_labels_and_non_degenerate_values() {
    let lab = EngineLab::boot().await;
    lab.create_dense(
        "embeddings",
        "dense",
        4,
        "euclid",
        "float32",
        IndexKind::Hnsw,
    )
    .await;
    lab.upsert("embeddings", "dense", &line_fixture(48)).await;
    lab.rebuild_index("embeddings").await;

    // A search workload at each gated `ef`, plus one default-`ef` search.
    for ef in [64u32, 128, 256] {
        let mut req = SearchRequest::nearest("dense", vec![0.0, 0.0, 0.0, 0.0], 10);
        req.hnsw_ef = Some(ef);
        let res = lab.search_req("embeddings", req).await.expect("ann search");
        assert_eq!(res.results.len(), 10);
    }
    lab.search("embeddings", "dense", &[4.0, 0.0, 0.0, 0.0], 10, false)
        .await;

    let snaps = lab.engine.observability().snapshot();
    for name in [
        DB_HNSW_NODES,
        DB_HNSW_EDGES,
        DB_HNSW_SEARCH_DURATION,
        DB_HNSW_SEARCH_EF,
    ] {
        let emitted = series(&snaps, name);
        assert!(!emitted.is_empty(), "declared series {name} is silent");
        assert!(
            emitted.iter().all(|s| has_collection_labels(s, "vector", "embeddings")),
            "{name} is missing the 008/FR-044 label set: {:?}",
            emitted.iter().map(|s| s.labels.inner()).collect::<Vec<_>>()
        );
    }

    // Non-degenerate values: the graph has nodes and edges, a real `ef`, and a
    // recorded search duration.
    assert!(
        series(&snaps, DB_HNSW_NODES)
            .iter()
            .any(|s| s.gauge.unwrap_or(0.0) >= 1.0),
        "db_hnsw_nodes is degenerate"
    );
    assert!(
        series(&snaps, DB_HNSW_EDGES)
            .iter()
            .any(|s| s.gauge.unwrap_or(0.0) >= 1.0),
        "db_hnsw_edges is degenerate (a built graph must carry edges)"
    );
    assert!(
        series(&snaps, DB_HNSW_SEARCH_EF)
            .iter()
            .any(|s| s.gauge.unwrap_or(0.0) >= 64.0),
        "db_hnsw_search_ef is degenerate"
    );
    assert!(
        series(&snaps, DB_HNSW_SEARCH_DURATION)
            .iter()
            .any(|s| s.hist_count.unwrap_or(0) >= 1),
        "db_hnsw_search_duration_seconds recorded no observation"
    );
}

/// T144 (US8.2; FR-142; SC-005): the recall gate compares ANN to exact at
/// `ef ∈ {64,128,256}`, requires `recall@10 >= 0.95`, and — when it cannot meet
/// the threshold — **fails carrying the measured recall** (never a silent pass).
#[tokio::test]
async fn recall_gate_meets_threshold_and_fails_with_the_measured_recall() {
    // A well-separated fixture: the ANN path recovers the exact top-10 at every
    // gated `ef`, so the gate passes with a measured recall.
    let lab = EngineLab::boot().await;
    lab.create_dense(
        "embeddings",
        "dense",
        4,
        "euclid",
        "float32",
        IndexKind::Hnsw,
    )
    .await;
    lab.upsert("embeddings", "dense", &line_fixture(48)).await;
    lab.rebuild_index("embeddings").await;

    let queries = vec![
        vec![0.0, 0.0, 0.0, 0.0],
        vec![12.0, 0.0, 0.0, 0.0],
        vec![46.0, 0.0, 0.0, 0.0],
    ];
    let reports = run_recall_gate(
        &lab.engine,
        "vector",
        "embeddings",
        "dense",
        &queries,
        10,
        &[64, 128, 256],
        0.95,
    )
    .await
    .expect("recall gate meets the threshold on a separable fixture");
    assert_eq!(reports.len(), 3, "one report per gated ef");
    for r in &reports {
        assert!(
            r.recall >= 0.95,
            "gate reported recall {} below threshold at ef {}",
            r.recall,
            r.ef
        );
    }

    // A stale index (built before the truly-nearest points were written) makes
    // the ANN path miss them while exact finds them: the gate must fail and
    // report the measured recall, not pass silently.
    let stale = EngineLab::boot().await;
    stale
        .create_dense(
            "embeddings",
            "dense",
            4,
            "euclid",
            "float32",
            IndexKind::Hnsw,
        )
        .await;
    let far: Vec<FixturePoint> = (0..40)
        .map(|i| FixturePoint::new(format!("o{i:02}"), vec![100.0 + i as f32, 0.0, 0.0, 0.0]))
        .collect();
    stale.upsert("embeddings", "dense", &far).await;
    stale.rebuild_index("embeddings").await; // index covers only the far points
    let near: Vec<FixturePoint> = (0..10)
        .map(|i| FixturePoint::new(format!("n{i:02}"), vec![i as f32 * 0.001, 0.0, 0.0, 0.0]))
        .collect();
    stale.upsert("embeddings", "dense", &near).await; // not reindexed

    let err = run_recall_gate(
        &stale.engine,
        "vector",
        "embeddings",
        "dense",
        &[vec![0.0, 0.0, 0.0, 0.0]],
        10,
        &[64, 128, 256],
        0.95,
    )
    .await
    .expect_err("gate must fail when ANN cannot meet the threshold");
    let measured = err
        .measured_recall()
        .expect("the failure must carry the measured recall");
    assert!(
        measured < 0.95,
        "the measured recall {measured} must be below the threshold: {err}"
    );
}

/// T145 (US8.3; FR-141; `003` FR-044): access counts, hit/miss, and operation
/// duration are labelled with type name, namespace, and collection; T148: the
/// optimizer segment/indexed/deleted counts emit as per-collection series.
#[tokio::test]
async fn per_collection_access_hit_duration_and_optimizer_counts_are_labelled() {
    let lab = EngineLab::boot().await;
    lab.create_dense(
        "embeddings",
        "dense",
        4,
        "euclid",
        "float32",
        IndexKind::Hnsw,
    )
    .await;
    lab.upsert("embeddings", "dense", &line_fixture(24)).await;
    lab.rebuild_index("embeddings").await;

    for _ in 0..3 {
        lab.search("embeddings", "dense", &[0.0, 0.0, 0.0, 0.0], 5, false)
            .await;
    }

    let snaps = lab.engine.observability().snapshot();
    for name in [
        VECTOR_ACCESS_TOTAL,
        VECTOR_HITS_TOTAL,
        VECTOR_MISSES_TOTAL,
        VECTOR_OPERATION_DURATION,
    ] {
        let emitted = series(&snaps, name);
        assert!(!emitted.is_empty(), "{name} not emitted");
        assert!(
            emitted.iter().all(|s| has_collection_labels(s, "vector", "embeddings")),
            "{name} lacks the type/namespace/collection labels"
        );
    }
    assert!(
        series(&snaps, VECTOR_ACCESS_TOTAL)
            .iter()
            .any(|s| s.counter.unwrap_or(0) >= 3),
        "access count did not accumulate the search workload"
    );
    assert!(
        series(&snaps, VECTOR_OPERATION_DURATION)
            .iter()
            .any(|s| s.hist_count.unwrap_or(0) >= 3),
        "operation duration recorded no observations"
    );
    assert!(
        series(&snaps, VECTOR_HITS_TOTAL)
            .iter()
            .any(|s| s.counter.unwrap_or(0) >= 3),
        "hit count did not accumulate"
    );

    // Optimizer observability: a forced pass publishes the per-collection
    // segment/indexed/deleted counts (FR-094/FR-141).
    lab.engine
        .run_optimizer("vector", "embeddings", true)
        .await
        .expect("optimizer pass");
    let snaps = lab.engine.observability().snapshot();
    for name in [VECTOR_SEGMENTS, VECTOR_INDEXED_POINTS, VECTOR_DELETED_POINTS] {
        let emitted = series(&snaps, name);
        assert!(!emitted.is_empty(), "{name} not emitted");
        assert!(
            emitted.iter().all(|s| has_collection_labels(s, "vector", "embeddings")),
            "{name} lacks the type/namespace/collection labels"
        );
    }
    assert!(
        series(&snaps, VECTOR_INDEXED_POINTS)
            .iter()
            .any(|s| s.gauge.unwrap_or(0.0) >= 1.0),
        "optimizer indexed-points count is degenerate"
    );
}

/// T076 (FR-051/FR-052): quantization controls `rescore`/`oversampling`/`ignore`
/// behave per contract; `ignore=true` or `exact=true` does **not** change the
/// exact result versus brute force; a full-precision value is recoverable with
/// `with_vector=true`.
#[tokio::test]
async fn quantization_controls_never_change_the_exact_result() {
    let lab = EngineLab::boot().await;
    lab.create_dense("embeddings", "dense", 4, "cosine", "float32", IndexKind::Plain)
        .await;
    let fixture = fixture();
    lab.upsert("embeddings", "dense", &fixture).await;
    let query = [1.0_f32, 0.0, 0.0, 0.0];
    let truth = brute_force_topk(&fixture, &query, "cosine", 3);

    // The exact path matches brute force.
    let exact = lab.search("embeddings", "dense", &query, 3, true).await;
    assert!(exact.exact);
    assert_eq!(ids(&exact), truth);

    // Turn on quantization and rebuild; training runs on the blocking pool.
    lab.set_config("embeddings", "quantization.mode", json!("scalar_int8"))
        .unwrap();
    lab.set_config("embeddings", "quantization.rescore", json!(true))
        .unwrap();
    lab.set_config("embeddings", "quantization.oversampling", json!(4.0))
        .unwrap();
    lab.rebuild_index("embeddings").await;
    assert!(lab.engine.last_quantize_thread().is_some());

    // ignore=true bypasses quantization: the exact result is unchanged.
    let mut req = SearchRequest::nearest("dense", query.to_vec(), 3);
    req.controls.ignore = true;
    let ignored = lab.search_req("embeddings", req).await.unwrap();
    assert_eq!(ids(&ignored), truth, "ignore must not change the exact result");

    // The active quantized path reports exact=false; rescore+oversampling
    // recovers the exact result from the full-precision candidate set.
    let active = lab.search("embeddings", "dense", &query, 3, false).await;
    assert!(!active.exact);
    assert_eq!(ids(&active), truth, "rescore restores the exact top-k");

    // Full precision is recoverable with with_vector=true (FR-052).
    let mut req = SearchRequest::nearest("dense", query.to_vec(), 1);
    req.with_vector = true;
    let with_vec = lab.search_req("embeddings", req).await.unwrap();
    assert_eq!(
        with_vec.results[0].vector.as_deref(),
        Some(&[1.0_f32, 0.0, 0.0, 0.0][..]),
        "the canonical full-precision vector is recoverable"
    );
}

/// T076 follow-on (FR-050/FR-051): every quantization mode (scalar int8, PQ,
/// binary, packed) builds and, under `exact`/`ignore`, returns the brute-force
/// result; the active path still recovers the nearest point.
#[tokio::test]
async fn every_quantization_mode_builds_and_keeps_the_exact_path() {
    for mode in ["scalar_int8", "product", "binary", "packed"] {
        let lab = EngineLab::boot().await;
        lab.create_dense("embeddings", "dense", 4, "cosine", "float32", IndexKind::Plain)
            .await;
        let fixture = fixture();
        lab.upsert("embeddings", "dense", &fixture).await;
        let query = [1.0_f32, 0.0, 0.0, 0.0];
        let truth = brute_force_topk(&fixture, &query, "cosine", 2);

        lab.set_config("embeddings", "quantization.mode", json!(mode))
            .unwrap();
        lab.rebuild_index("embeddings").await;

        // exact and ignore both return the brute-force result, for every mode.
        let exact = lab.search("embeddings", "dense", &query, 2, true).await;
        assert_eq!(ids(&exact), truth, "{mode}: exact path");

        let mut req = SearchRequest::nearest("dense", query.to_vec(), 2);
        req.controls.ignore = true;
        let ignored = lab.search_req("embeddings", req).await.unwrap();
        assert_eq!(ids(&ignored), truth, "{mode}: ignore path");

        // The active quantized path answers and recovers the nearest point.
        let active = lab.search("embeddings", "dense", &query, 2, false).await;
        assert_eq!(active.results.len(), 2, "{mode}");
        assert_eq!(active.results[0].id, "a", "{mode}: nearest recovered");
        assert!(!active.exact, "{mode}: the active path is approximate");
    }
}
