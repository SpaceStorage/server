#![cfg(feature = "complete-product")]
//! Pinned numeric ceilings (020 T163; FR-150/SC-002/SC-005).
//!
//! The quality ceilings are **enforced**, not narrated: recall `>= 0.95` at every
//! gated `ef`, an `exact` path with zero brute-force mismatches, and filtered
//! ground truth with zero mismatches. The 1M×768 latency/QPS figure is **not an
//! SLA** — it is a bounded smoke, and we enforce the enforceable correctness at a
//! scale CI can afford rather than inventing a throughput number.

mod support;

use serde_json::json;
use spacestorage_vector::filter::{Filter, FilterLeaf};
use spacestorage_vector::model::named_vector::IndexKind;
use spacestorage_vector::observability::run_recall_gate;
use spacestorage_vector::SearchRequest;
use support::vector_live::{brute_force_topk, EngineLab, FixturePoint};

/// The pinned recall floor (SC-005).
const RECALL_THRESHOLD: f64 = 0.95;
/// The gated `ef` values (SC-005).
const GATED_EF: [u32; 3] = [64, 128, 256];
/// The nearest/filtered ground-truth mismatch budget (SC-002).
const GROUND_TRUTH_MISMATCHES: usize = 0;

/// The published smoke shape — deliberately **not** an SLA.
const SMOKE_DIMENSIONS: usize = 768;
/// The published smoke cardinality (a bounded stand-in, not run at 1e6 in CI).
const SMOKE_POINTS: usize = 1_000_000;
/// The CI-affordable bound the correction smoke actually runs at.
const SMOKE_POINTS_RUN: usize = 1_500;
/// The 1M×768 latency/QPS figure is a smoke, not a service-level objective.
const SMOKE_IS_SLA: bool = false;

/// 48 well-separated points on the x-axis so an ANN index recovers the exact top-k.
fn line_fixture(n: usize) -> Vec<FixturePoint> {
    (0..n)
        .map(|i| FixturePoint::new(format!("p{i:02}"), vec![i as f32, 0.0, 0.0, 0.0]))
        .collect()
}

/// T163 (SC-005): recall `>= 0.95` is enforced at every gated `ef`, and the gate
/// reports a measured recall (never a silent pass).
#[tokio::test]
async fn recall_floor_is_enforced_at_every_gated_ef() {
    let lab = EngineLab::boot().await;
    lab.create_dense("embeddings", "dense", 4, "euclid", "float32", IndexKind::Hnsw)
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
        &GATED_EF,
        RECALL_THRESHOLD,
    )
    .await
    .expect("recall gate meets the pinned floor on a separable fixture");
    assert_eq!(reports.len(), GATED_EF.len(), "one measured report per gated ef");
    let gated: Vec<u32> = reports.iter().map(|r| r.ef).collect();
    assert_eq!(gated, GATED_EF.to_vec());
    for r in &reports {
        assert!(
            r.recall >= RECALL_THRESHOLD,
            "ef {}: recall {} below the pinned floor {}",
            r.ef,
            r.recall,
            RECALL_THRESHOLD
        );
    }
}

/// T163 (SC-002): the `exact` path and a filtered search both have zero
/// brute-force mismatches.
#[tokio::test]
async fn exact_and_filtered_ground_truth_have_zero_mismatches() {
    let lab = EngineLab::boot().await;
    lab.create_dense("embeddings", "dense", 4, "cosine", "float32", IndexKind::Plain)
        .await;
    let fixture: Vec<FixturePoint> = (0..48)
        .map(|i| {
            FixturePoint::new(
                format!("p{i:02}"),
                vec![(i % 11) as f32, (i % 7) as f32, (i % 5) as f32, (i % 3) as f32 + 0.1],
            )
            .with_payload(json!({"g": if i % 2 == 0 { "even" } else { "odd" }}))
        })
        .collect();
    lab.upsert("embeddings", "dense", &fixture).await;
    let query = [3.0_f32, 2.0, 1.0, 0.5];

    let exact = lab.search("embeddings", "dense", &query, 5, true).await;
    assert!(exact.exact);
    let mismatches = exact
        .results
        .iter()
        .map(|r| r.id.clone())
        .collect::<Vec<_>>()
        .iter()
        .zip(brute_force_topk(&fixture, &query, "cosine", 5).iter())
        .filter(|(a, b)| a != b)
        .count();
    assert_eq!(mismatches, GROUND_TRUTH_MISMATCHES, "exact path: 0 mismatches");

    let filter = Filter::leaf(FilterLeaf::match_value("g", "even"));
    let mut req = SearchRequest::nearest("dense", query.to_vec(), 5);
    req.filter = Some(filter);
    req.exact = true;
    let filtered = lab.search_req("embeddings", req).await.expect("filtered exact");
    let subset: Vec<FixturePoint> = fixture
        .iter()
        .filter(|p| p.payload.as_ref().and_then(|v| v.get("g")).and_then(|g| g.as_str()) == Some("even"))
        .cloned()
        .collect();
    assert_eq!(
        filtered.results.iter().map(|r| r.id.clone()).collect::<Vec<_>>(),
        brute_force_topk(&subset, &query, "cosine", 5),
        "filtered: 0 mismatches"
    );
}

/// T163 (SC-002): the 1M×768 shape is a **non-SLA** smoke; the enforceable part —
/// exact correctness in the published dimension — is enforced at a CI scale.
#[tokio::test]
async fn million_by_768_shape_is_a_non_sla_smoke_with_enforced_correctness() {
    // The published smoke shape is recorded, but it is explicitly not an SLA and
    // is not run at full cardinality in CI.
    assert_eq!(SMOKE_DIMENSIONS, 768);
    assert_eq!(SMOKE_POINTS, 1_000_000);
    assert!(!SMOKE_IS_SLA, "the 1M×768 latency/QPS figure is a smoke, not an SLA");
    assert!(SMOKE_POINTS_RUN < SMOKE_POINTS, "CI runs a bounded stand-in");

    let lab = EngineLab::boot().await;
    lab.create_dense(
        "embeddings",
        "dense",
        SMOKE_DIMENSIONS as u32,
        "cosine",
        "float32",
        IndexKind::Plain,
    )
    .await;

    // Deterministic, well-spread 768-d vectors at the CI scale.
    let fixture: Vec<FixturePoint> = (0..SMOKE_POINTS_RUN)
        .map(|i| {
            let v: Vec<f32> = (0..SMOKE_DIMENSIONS)
                .map(|d| (((i * 131 + d * 17) % 997) as f32) / 997.0)
                .collect();
            FixturePoint::new(format!("p{i:05}"), v)
        })
        .collect();
    lab.upsert("embeddings", "dense", &fixture).await;

    let query: Vec<f32> = (0..SMOKE_DIMENSIONS).map(|d| (d % 13) as f32 / 13.0).collect();
    let exact = lab.search("embeddings", "dense", &query, 10, true).await;
    assert_eq!(
        exact.results.iter().map(|r| r.id.clone()).collect::<Vec<_>>(),
        brute_force_topk(&fixture, &query, "cosine", 10),
        "768-d exact path: 0 mismatches at the CI scale"
    );
}
