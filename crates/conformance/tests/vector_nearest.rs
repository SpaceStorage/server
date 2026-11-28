#![cfg(feature = "complete-product")]
//! Nearest-neighbour search conformance (US1) — 020 T025–T027/T062/T085–T094.

mod support;

use support::vector_live::{brute_force_topk, EngineLab, FixturePoint};
use spacestorage_vector::model::named_vector::IndexKind;
use spacestorage_vector::{PointInput, SearchRequest};

/// T025 (US1.1/US1.3; SC-002): create a named dense `cosine` vector, describe it,
/// upsert a fixture, and run top-k — exactly `k` results with ids/scores/payloads
/// in larger-better order, matching the in-test brute-force ground truth.
#[tokio::test]
async fn create_describe_upsert_and_topk_ordered_by_score() {
    let lab = EngineLab::boot().await;
    let desc = lab
        .create_dense("embeddings", "dense", 4, "cosine", "float32", IndexKind::Plain)
        .await;
    assert_eq!(desc.vectors.len(), 1);
    let v = &desc.vectors[0];
    assert_eq!(v.name, "dense");
    assert_eq!(v.dimension, 4);
    assert_eq!(v.metric, "cosine");
    assert_eq!(v.datatype, "float32");
    assert_eq!(v.index, "plain");
    assert_eq!(v.score_order, "larger_better");

    let fixture = vec![
        FixturePoint::new("a", vec![1.0, 0.0, 0.0, 0.0]).with_payload(serde_json::json!({"g": "a"})),
        FixturePoint::new("b", vec![0.9, 0.1, 0.0, 0.0]).with_payload(serde_json::json!({"g": "b"})),
        FixturePoint::new("c", vec![0.0, 1.0, 0.0, 0.0]).with_payload(serde_json::json!({"g": "c"})),
        FixturePoint::new("d", vec![0.0, 0.0, 1.0, 0.0]).with_payload(serde_json::json!({"g": "d"})),
        FixturePoint::new("e", vec![-1.0, 0.0, 0.0, 0.0]).with_payload(serde_json::json!({"g": "e"})),
    ];
    lab.upsert("embeddings", "dense", &fixture).await;

    let query = [1.0_f32, 0.0, 0.0, 0.0];
    let res = lab.search("embeddings", "dense", &query, 3, false).await;
    assert_eq!(res.results.len(), 3);
    assert_eq!(res.score_order, "larger_better");
    let scores: Vec<f32> = res.results.iter().map(|r| r.score).collect();
    assert!(scores.windows(2).all(|w| w[0] >= w[1]), "{scores:?}");
    assert!(res.results.iter().all(|r| r.payload.is_some()));

    let truth = brute_force_topk(&fixture, &query, "cosine", 3);
    let ids: Vec<String> = res.results.iter().map(|r| r.id.clone()).collect();
    assert_eq!(ids, truth);
}

/// T026 (US1.4/US1.6; SC-002): `exact=true` matches the in-test brute force exactly
/// (0 mismatches); `with_payload=false` + `with_vector=false` returns ids+scores only.
#[tokio::test]
async fn exact_matches_brute_force_and_projection_is_ids_scores_only() {
    let lab = EngineLab::boot().await;
    lab.create_dense("embeddings", "dense", 3, "euclid", "float32", IndexKind::Hnsw)
        .await;
    let fixture: Vec<FixturePoint> = (0..40)
        .map(|i| {
            FixturePoint::new(
                format!("p{i}"),
                vec![(i % 11) as f32, (i % 7) as f32, (i % 5) as f32],
            )
            .with_payload(serde_json::json!({"i": i}))
        })
        .collect();
    lab.upsert("embeddings", "dense", &fixture).await;

    let query = [3.0_f32, 2.0, 1.0];
    let mut req = SearchRequest::nearest("dense", query.to_vec(), 5);
    req.exact = true;
    req.with_payload = false;
    req.with_vector = false;
    let res = lab.search_req("embeddings", req).await.unwrap();
    assert!(res.exact);
    assert!(res.results.iter().all(|r| r.payload.is_none() && r.vector.is_none()));

    let truth = brute_force_topk(&fixture, &query, "euclid", 5);
    let ids: Vec<String> = res.results.iter().map(|r| r.id.clone()).collect();
    assert_eq!(ids, truth, "exact=true must match brute force with 0 mismatches");
}

/// T027 (US1.2/US1.5; SC-003): a `d±1`-dim (or non-numeric-element) upsert is
/// refused naming the constraint with nothing stored; two named vectors of
/// different dims/metrics validate per name; a search targets only one vector.
#[tokio::test]
async fn dimension_mismatch_refused_before_storage_and_named_vectors_validate_per_name() {
    let lab = EngineLab::boot().await;
    lab.create(
        "embeddings",
        vec![
            spacestorage_vector::model::named_vector::NamedVector::dense("a", 3, "cosine"),
            spacestorage_vector::model::named_vector::NamedVector::dense("b", 2, "euclid"),
        ],
    )
    .await;

    // Wrong dimension: refused naming the constraint, nothing stored.
    let err = lab
        .upsert_points("embeddings", vec![PointInput::new("x", "a", vec![1.0, 2.0])])
        .await
        .unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("a") && msg.contains("3") && msg.contains("2"), "{msg}");
    assert_eq!(lab.point_count("embeddings").await, 0, "nothing stored");

    // Non-numeric element (NaN) refused naming the offending element.
    let err = lab
        .upsert_points("embeddings", vec![PointInput::new("y", "a", vec![1.0, f32::NAN, 3.0])])
        .await
        .unwrap_err();
    assert!(matches!(
        err,
        spacestorage_vector::VectorError::DatatypeElement { element_index: 1, .. }
    ));

    // Each named vector validated against its own params: p1 carries "a", p2 "b".
    lab.upsert_points("embeddings", vec![PointInput::new("p1", "a", vec![1.0, 0.0, 0.0])])
        .await
        .unwrap();
    lab.upsert_points("embeddings", vec![PointInput::new("p2", "b", vec![1.0, 0.0])])
        .await
        .unwrap();
    assert_eq!(lab.point_count("embeddings").await, 2);

    // Searching "a" consults only points carrying "a".
    let res = lab.search("embeddings", "a", &[1.0, 0.0, 0.0], 10, false).await;
    let ids: Vec<String> = res.results.iter().map(|r| r.id.clone()).collect();
    assert_eq!(ids, vec!["p1".to_string()]);
}

/// T062 (US3; FR-020/FR-075; SC-013): named-vector + batch forms — a batch
/// upsert/delete reports per-operation outcomes, and a point carrying several
/// named vectors validates each against its own params.
#[tokio::test]
async fn named_and_batch_forms_report_per_operation_outcomes() {
    let lab = EngineLab::boot().await;
    lab.create(
        "embeddings",
        vec![
            spacestorage_vector::model::named_vector::NamedVector::dense("a", 2, "cosine"),
            spacestorage_vector::model::named_vector::NamedVector::dense("b", 3, "euclid"),
        ],
    )
    .await;

    // Batch upsert: p1 carries both named vectors (each validated on its own);
    // one operation with a wrong dimension fails alone, the rest succeed.
    let batch = vec![
        PointInput::new("p1", "a", vec![1.0, 0.0]),
        PointInput::new("p1", "b", vec![1.0, 0.0, 0.0]),
        PointInput::new("p2", "a", vec![0.0, 1.0]),
        PointInput::new("bad", "a", vec![1.0]),
    ];
    let outcome = lab
        .engine
        .upsert_batch(&lab.namespace, "embeddings", batch)
        .await
        .unwrap();
    assert_eq!(outcome.operations.len(), 4);
    assert!(outcome.operations[0].ok && outcome.operations[1].ok && outcome.operations[2].ok);
    assert!(!outcome.operations[3].ok, "the wrong-dim op fails alone");
    assert_eq!(outcome.succeeded, 3);
    assert_eq!(outcome.failed, 1);

    // The point carries both named vectors.
    let p1 = lab
        .engine
        .retrieve(&lab.namespace, "embeddings", &["p1".to_string()])
        .unwrap();
    assert_eq!(p1.len(), 1);
    assert_eq!(p1[0].vectors.len(), 2);
    assert!(p1[0].has_vector("a") && p1[0].has_vector("b"));

    // Batch delete reports per-operation outcomes.
    let del = lab
        .engine
        .delete_batch(&lab.namespace, "embeddings", vec!["p2".to_string(), "nope".to_string()])
        .await
        .unwrap();
    assert_eq!(del.operations.len(), 2);
    assert!(del.operations[0].ok);
    assert!(!del.operations[1].ok);
    assert_eq!(lab.engine.point_count(&lab.namespace, "embeddings"), 1);
}

/// T157 (FR-075/FR-076; zero mandatory skips): the batch *query* composition
/// (T124) reports per-operation outcomes, and an unexpressible operation is
/// refused per operation without aborting the batch. This replaces the previous
/// placeholder `#[ignore]` so the suite has zero mandatory skips.
#[tokio::test]
async fn batch_query_composition_reports_per_operation_outcomes() {
    let lab = EngineLab::boot().await;
    lab.create_dense("embeddings", "dense", 2, "cosine", "float32", IndexKind::Plain)
        .await;
    lab.upsert(
        "embeddings",
        "dense",
        &[
            FixturePoint::new("a", vec![1.0, 0.0]).with_payload(serde_json::json!({"body": "quick brown"})),
            FixturePoint::new("b", vec![0.0, 1.0]).with_payload(serde_json::json!({"body": "lazy dog"})),
        ],
    )
    .await;

    let ops = vec![
        spacestorage_vector::QueryOp::Mmr(spacestorage_vector::MmrRequest::new(
            "dense",
            vec![1.0, 0.0],
            1.0,
            2,
        )),
        spacestorage_vector::QueryOp::Unsupported {
            element: "geo_shape_query".into(),
            detail: "no wire form for a polygon shape query".into(),
        },
    ];
    let outcome = lab
        .engine
        .query_batch(&lab.namespace, "embeddings", ops)
        .await
        .expect("query batch");
    assert_eq!(outcome.operations.len(), 2);
    assert!(outcome.operations[0].ok, "{:?}", outcome.operations[0]);
    assert_eq!(outcome.operations[0].kind, "mmr");
    assert!(!outcome.operations[1].ok, "the unexpressible op fails alone");
    assert!(
        outcome.operations[1]
            .error
            .as_deref()
            .unwrap()
            .contains("geo_shape_query"),
        "{:?}",
        outcome.operations[1].error
    );
    assert_eq!(outcome.succeeded, 1);
    assert_eq!(outcome.failed, 1);
}

// ---------------------------------------------------------------------------
// Phase 7 — index primitives (T085–T094; FR-040–FR-043/FR-121/FR-153).
// ---------------------------------------------------------------------------

/// T085/T090 (FR-022/FR-043; R10): the sparse inverted index returns the same
/// top-k as a brute-force sparse dot product; duplicate indices are summed and
/// an empty sparse vector is refused. The IDF modifier is a documented reweight.
#[test]
fn sparse_inverted_index_matches_brute_force_dot_product() {
    use spacestorage_vector::index::sparse::{SparseInvertedIndex, SparseVector};

    let docs: Vec<(String, SparseVector)> = vec![
        ("a", vec![(0u32, 1.0f32), (3, 0.5)]),
        ("b", vec![(0, 0.2), (1, 2.0)]),
        ("c", vec![(2, 3.0), (3, 3.0)]),
        ("d", vec![(0, 0.9), (5, 1.0)]),
    ]
    .into_iter()
    .map(|(id, pairs)| (id.to_string(), SparseVector::new(id, pairs).unwrap()))
    .collect();

    let query = SparseVector::new("q", vec![(0, 1.0), (3, 1.0)]).unwrap();
    let index = SparseInvertedIndex::build(&docs, false);
    let top: Vec<String> = index.search(&query, 4).into_iter().map(|(id, _)| id).collect();

    // Brute-force dot-product ground truth, larger-better tie-broken by id.
    let mut truth: Vec<(String, f32)> = docs
        .iter()
        .map(|(id, v)| (id.clone(), v.dot(&query)))
        .collect();
    truth.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap().then_with(|| a.0.cmp(&b.0)));
    let truth: Vec<String> = truth.into_iter().map(|(id, _)| id).collect();
    assert_eq!(top, truth, "sparse top-k must match brute-force dot product");

    // Duplicate indices are summed (1.0 + 2.0 = 3.0), so `b` outranks `a`.
    let dup = SparseVector::new("q", vec![(1, 1.0), (1, 2.0)]).unwrap();
    assert_eq!(dup.pairs(), &[(1, 3.0)]);
    assert_eq!(index.search(&dup, 1)[0].0, "b");

    // An empty sparse vector is refused naming the vector.
    assert!(matches!(
        SparseVector::new("empty", Vec::<(u32, f32)>::new()),
        Err(spacestorage_vector::VectorError::EmptyVector { .. })
    ));

    // The IDF modifier builds and still answers (a reweight, not a reorder here).
    let idf = SparseInvertedIndex::build(&docs, true);
    assert_eq!(idf.search(&query, 1)[0].0, "c");
}

/// T086/T091 (FR-023; R11): MaxSim over a multivector; unequal query/point token
/// counts are not an error.
#[test]
fn multivector_maxsim_handles_unequal_token_counts() {
    use spacestorage_vector::query::multivector::{maxsim, Multivector};
    use spacestorage_types::VectorMetric;

    let query = Multivector::new(vec![vec![1.0, 0.0], vec![0.0, 1.0], vec![1.0, 1.0]]);
    let point = Multivector::new(vec![vec![1.0, 0.0], vec![0.0, 1.0]]);
    // For each query token the max cosine over point tokens is summed.
    // [1,0]→1, [0,1]→1, [1,1]→~0.707 → ~2.707.
    let score = maxsim(VectorMetric::Cosine, &query, &point);
    assert!((score - (2.0 + std::f32::consts::FRAC_1_SQRT_2)).abs() < 1e-4, "{score}");

    // Unequal counts are fine in both directions.
    let short = Multivector::new(vec![vec![1.0, 0.0]]);
    assert!(maxsim(VectorMetric::Cosine, &short, &query) > 0.0);
    assert!(maxsim(VectorMetric::Cosine, &query, &short) > 0.0);
}

/// T087/T092 (FR-043; R5): the `kiddo`-backed KD-tree primitive returns the same
/// nearest set as brute force on a low-dim fixture.
#[tokio::test]
async fn kdtree_primitive_matches_brute_force() {
    let lab = EngineLab::boot().await;
    lab.create_dense("embeddings", "dense", 2, "euclid", "float32", IndexKind::KdTree)
        .await;
    let fixture: Vec<FixturePoint> = (0..40)
        .map(|i| FixturePoint::new(format!("p{i:02}"), vec![(i % 13) as f32, (i % 7) as f32]))
        .collect();
    lab.upsert("embeddings", "dense", &fixture).await;
    lab.rebuild_index("embeddings").await;

    let query = [3.0_f32, 2.0];
    let res = lab.search("embeddings", "dense", &query, 5, false).await;
    assert_eq!(res.results.len(), 5);
    let ids: Vec<String> = res.results.iter().map(|r| r.id.clone()).collect();
    let truth = brute_force_topk(&fixture, &query, "euclid", 5);
    assert_eq!(ids, truth, "KD-tree k-NN must equal brute force on a low-dim fixture");
}

/// T088/T093 (FR-043; SC-005/FR-153; R5/R30): ScaNN returns a measured recall
/// against the `vicinity` dev oracle, and its descriptor under-claims (states
/// approximate, never exact) rather than over-claims.
#[tokio::test]
async fn scann_returns_measured_recall_and_under_claims() {
    let lab = EngineLab::boot().await;
    lab.create_dense("embeddings", "dense", 8, "euclid", "float32", IndexKind::Scann)
        .await;
    let fixture: Vec<FixturePoint> = (0..240)
        .map(|i| {
            let v: Vec<f32> = (0..8)
                .map(|d| (((i * 31 + d * 17) % 101) as f32) / 101.0)
                .collect();
            FixturePoint::new(format!("p{i:03}"), v)
        })
        .collect();
    lab.upsert("embeddings", "dense", &fixture).await;
    lab.rebuild_index("embeddings").await;

    let query = [0.31_f32, 0.17, 0.48, 0.02, 0.63, 0.29, 0.11, 0.77];
    let k = 10;
    let res = lab.search("embeddings", "dense", &query, k, false).await;
    assert!(!res.exact, "ScaNN is an approximate index");

    let got: Vec<String> = res.results.iter().map(|r| r.id.clone()).collect();
    let truth = brute_force_topk(&fixture, &query, "euclid", k);
    let hits = got.iter().filter(|id| truth.contains(id)).count();
    let recall = hits as f32 / k as f32;

    // The descriptor's recall floor must not exceed what we actually measure
    // (under-claim, FR-153).
    let descriptor = spacestorage_vector::index::scann::ScannIndex::descriptor_floor();
    assert!(!descriptor.exact, "ScaNN descriptor must not claim exactness");
    assert!(descriptor.approximate, "ScaNN descriptor must state approximate");
    assert!(
        recall >= descriptor.recall_claim,
        "descriptor over-claims: claimed {} but measured {recall}",
        descriptor.recall_claim
    );
    assert!(recall >= 0.8, "measured ScaNN recall too low: {recall}");
}

/// T089/T094 (FR-042/FR-121): an on-disk/mmap/chunked variant is searchable and
/// a missing/unsuitable index degrades to exact.
#[tokio::test]
async fn on_disk_variant_is_searchable_and_missing_index_degrades_to_exact() {
    let lab = EngineLab::boot().await;
    lab.create_dense("embeddings", "dense", 4, "cosine", "float32", IndexKind::Plain)
        .await;
    let fixture: Vec<FixturePoint> = (0..30)
        .map(|i| {
            FixturePoint::new(
                format!("p{i:02}"),
                vec![(i % 5) as f32, (i % 3) as f32, (i % 7) as f32, (i % 2) as f32 + 0.1],
            )
        })
        .collect();
    lab.upsert("embeddings", "dense", &fixture).await;

    // Before any rebuild the exact path answers (a missing index degrades to exact).
    let query = [1.0_f32, 0.2, 0.1, 0.9];
    let degraded = lab.search("embeddings", "dense", &query, 5, false).await;
    assert!(degraded.exact);
    assert_eq!(
        degraded.results.iter().map(|r| r.id.clone()).collect::<Vec<_>>(),
        brute_force_topk(&fixture, &query, "cosine", 5)
    );

    // Selecting the on-disk (mmap) variant is searchable and matches exact results.
    lab.set_config("embeddings", "hnsw.on_disk", serde_json::json!(true))
        .expect("enable on_disk");
    lab.rebuild_index("embeddings").await;
    let mmap_res = lab.search("embeddings", "dense", &query, 5, false).await;
    assert_eq!(
        mmap_res.results.iter().map(|r| r.id.clone()).collect::<Vec<_>>(),
        brute_force_topk(&fixture, &query, "cosine", 5)
    );

    // A truly missing index file is unsuitable: `open` refuses and the caller
    // can fall back to exact.
    let missing = std::env::temp_dir().join("spacestorage-vector-does-not-exist.idx");
    let _ = std::fs::remove_file(&missing);
    assert!(spacestorage_vector::index::ondisk::OnDiskIndex::open(
        &missing,
        spacestorage_types::VectorMetric::Cosine
    )
    .is_err());
}
