#![cfg(feature = "complete-product")]
//! Advanced Query API conformance (US6) — 020 T113–T118; FR-071–FR-076.
//!
//! Every query kind is a thin composition over the core nearest/filter paths and
//! is asserted against its documented result shape/order on a crafted fixture:
//! recommend strategies + example exclusion (US6.1), RRF/DBSF fusion formula and
//! monotonicity (US6.2), MMR diversity + relevance feedback (US6.3), sample /
//! order_by / formula / discover / context (US6.4), grouped + search-matrix
//! (US6.5/6), text/BM25 fused via hybrid (US6.7), and batch composition with an
//! explicit not-supported answer naming the element (FR-075/FR-076).

mod support;

use serde_json::json;
use spacestorage_vector::model::named_vector::IndexKind;
use spacestorage_vector::payload_index::PayloadIndexKind;
use spacestorage_vector::query::{dbsf, rrf};
use spacestorage_vector::{
    ContextRequest, Direction, DiscoverRequest, FeedbackRequest, Formula, FormulaRequest,
    FormulaTerm, Fusion, GroupedRequest, HybridRequest, MatrixRequest, MmrRequest, OrderByRequest,
    QueryOp, RankList, RecommendRequest, RecommendStrategy, SampleRequest, TextRequest,
};
use support::vector_live::{EngineLab, FixturePoint};

fn approx(a: f32, b: f32) -> bool {
    (a - b).abs() < 1e-4
}

/// T113 (US6.1; FR-071): recommend follows the documented score combination and
/// excludes the example ids, for all three strategies.
#[tokio::test]
async fn recommend_strategies_follow_the_documented_combination_and_exclude_examples() {
    let lab = EngineLab::boot().await;
    lab.create_dense("rec", "v", 2, "cosine", "float32", IndexKind::Plain)
        .await;
    lab.upsert(
        "rec",
        "v",
        &[
            FixturePoint::new("pos1", vec![1.0, 0.0]),
            FixturePoint::new("pos2", vec![0.9, 0.1]),
            FixturePoint::new("neg1", vec![-1.0, 0.0]),
            FixturePoint::new("near_pos", vec![1.0, 0.1]),
            FixturePoint::new("near_neg", vec![-1.0, 0.1]),
            FixturePoint::new("middle", vec![0.0, 1.0]),
        ],
    )
    .await;

    for strategy in [
        RecommendStrategy::AverageVector,
        RecommendStrategy::BestScore,
        RecommendStrategy::SumScores,
    ] {
        let req = RecommendRequest::new("v", strategy, &["pos1", "pos2"], &["neg1"], 3);
        let out = lab
            .engine
            .recommend(&lab.namespace, "rec", req)
            .await
            .unwrap_or_else(|e| panic!("{strategy:?}: {e}"));
        let ids: Vec<String> = out.results.iter().map(|r| r.id.clone()).collect();
        assert_eq!(
            ids.first().map(String::as_str),
            Some("near_pos"),
            "{strategy:?} ordering {ids:?}"
        );
        for excluded in ["pos1", "pos2", "neg1"] {
            assert!(
                !ids.iter().any(|i| i == excluded),
                "{strategy:?} must exclude the example id {excluded}: {ids:?}"
            );
        }
        assert!(out.excluded.contains(&"pos1".to_string()));
        assert!(out.excluded.contains(&"neg1".to_string()));
    }
}

/// T114 (US6.2; FR-072): RRF and DBSF follow their documented formulas, and a
/// better rank never lowers the fused contribution (fusion-score monotonicity).
#[test]
fn rrf_and_dbsf_follow_the_documented_formula() {
    let list1 = RankList::new("dense", vec![("a".into(), 0.9), ("b".into(), 0.8), ("c".into(), 0.7)]);
    let list2 = RankList::new("text", vec![("c".into(), 5.0), ("a".into(), 4.0)]);
    let k = 60.0_f32;
    let fused = rrf(&[list1.clone(), list2.clone()], k);
    let score = |id: &str| fused.iter().find(|(i, _)| i == id).map(|(_, s)| *s).unwrap();
    // Σ 1/(k + rank_i), rank 1-based.
    assert!(approx(score("a"), 1.0 / (k + 1.0) + 1.0 / (k + 2.0)), "{}", score("a"));
    assert!(approx(score("c"), 1.0 / (k + 3.0) + 1.0 / (k + 1.0)), "{}", score("c"));
    assert!(approx(score("b"), 1.0 / (k + 2.0)), "{}", score("b"));
    // a (1/61+1/62) > c (1/61+1/63) > b (1/62).
    assert!(score("a") > score("c") && score("c") > score("b"));
    assert!(fused.windows(2).all(|w| w[0].1 >= w[1].1), "must be descending");

    // DBSF: per-list min-max normalised score, summed across lists.
    let dbsf_fused = dbsf(&[list1, list2]);
    let d = |id: &str| dbsf_fused.iter().find(|(i, _)| i == id).map(|(_, s)| *s).unwrap();
    assert!(approx(d("a"), 1.0), "{}", d("a")); // list1 a=1.0, list2 a=0.0
    assert!(approx(d("b"), 0.5), "{}", d("b")); // list1 b=0.5
    assert!(approx(d("c"), 1.0), "{}", d("c")); // list1 c=0.0, list2 c=1.0
    assert!(dbsf_fused.windows(2).all(|w| w[0].1 >= w[1].1));

    // Monotonicity: adding a list where d is rank 1 can only raise d.
    let before = { let f = rrf(&[RankList::new("x", vec![("z".into(), 1.0), ("d".into(), 0.5)])], k); f.iter().find(|(i,_)| i=="d").unwrap().1 };
    let after = { let f = rrf(&[RankList::new("x", vec![("z".into(), 1.0), ("d".into(), 0.5)]), RankList::new("y", vec![("d".into(), 9.0)])], k); f.iter().find(|(i,_)| i=="d").unwrap().1 };
    assert!(after > before, "RRF contribution must increase: {before} -> {after}");
}

/// T114/T118 (US6.2/US6.7; FR-072/FR-074): a live hybrid fuses a vector rank list
/// with a BM25 rank list and the fused order matches RRF over those lists.
#[tokio::test]
async fn hybrid_fuses_vector_and_bm25_lists_by_the_documented_formula() {
    let lab = EngineLab::boot().await;
    lab.create_dense("hyb", "v", 2, "cosine", "float32", IndexKind::Plain)
        .await;
    lab.create_payload_index("hyb", "text", PayloadIndexKind::FulltextBm25)
        .await;
    lab.upsert(
        "hyb",
        "v",
        &[
            FixturePoint::new("d1", vec![1.0, 0.0]).with_payload(json!({"text": "quick brown fox"})),
            FixturePoint::new("d2", vec![0.2, 0.98]).with_payload(json!({"text": "quick brown"})),
            FixturePoint::new("d3", vec![0.0, 1.0]).with_payload(json!({"text": "lazy dog"})),
        ],
    )
    .await;

    let req = HybridRequest::new(Fusion::Rrf, 3)
        .with_vector("v", vec![1.0, 0.0])
        .with_text("text", "fox quick");
    let result = lab
        .engine
        .hybrid(&lab.namespace, "hyb", req)
        .await
        .unwrap();
    let ids: Vec<&str> = result.results.iter().map(|r| r.id.as_str()).collect();
    // vector list [d1,d2,d3]; BM25 list [d1,d2] → d1 = 2/61 > d2 = 2/62 > d3 = 1/63.
    assert_eq!(ids, vec!["d1", "d2", "d3"], "{ids:?}");
    let fused = rrf(
        &[
            RankList::new("vector", vec![("d1".into(), 1.0), ("d2".into(), 0.2), ("d3".into(), 0.0)]),
            RankList::new("text", vec![("d1".into(), 2.0), ("d2".into(), 1.0)]),
        ],
        60.0,
    );
    let expect = fused.iter().find(|(i, _)| i == "d1").unwrap().1;
    assert!(approx(result.results[0].score, expect), "{} vs {expect}", result.results[0].score);
}

/// T115 (US6.3; FR-073): MMR's diversity parameter trades relevance for
/// dissimilarity, and relevance feedback re-weights the ranking.
#[tokio::test]
async fn mmr_trades_relevance_for_diversity_and_feedback_reweights() {
    let lab = EngineLab::boot().await;
    lab.create_dense("mmr", "v", 2, "cosine", "float32", IndexKind::Plain)
        .await;
    lab.upsert(
        "mmr",
        "v",
        &[
            FixturePoint::new("a", vec![1.0, 0.0]),
            FixturePoint::new("a2", vec![0.9, 0.1]),
            FixturePoint::new("b", vec![0.0, 1.0]),
            FixturePoint::new("c", vec![-1.0, 0.0]),
        ],
    )
    .await;

    // lambda=1 → pure relevance: [a, a2].
    let relevant = lab
        .engine
        .mmr(&lab.namespace, "mmr", MmrRequest::new("v", vec![1.0, 0.0], 1.0, 2))
        .await
        .unwrap();
    assert_eq!(relevant.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(), vec!["a", "a2"]);
    // lambda=0 → maximise dissimilarity from the first pick: [a, c].
    let diverse = lab
        .engine
        .mmr(&lab.namespace, "mmr", MmrRequest::new("v", vec![1.0, 0.0], 0.0, 2))
        .await
        .unwrap();
    assert_eq!(diverse.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(), vec!["a", "c"]);

    // Relevance feedback re-weights the query: with query [0.8,0.2] the near-x
    // `a2` ranks first; marking the near-y `b` relevant and the near-x `a`
    // irrelevant re-weights the query so `b` becomes first.
    let before = lab
        .engine
        .mmr(&lab.namespace, "mmr", MmrRequest::new("v", vec![0.8, 0.2], 1.0, 1))
        .await
        .unwrap();
    assert_eq!(before[0].id, "a2");
    let after = lab
        .engine
        .feedback(
            &lab.namespace,
            "mmr",
            FeedbackRequest::new("v", vec![0.8, 0.2], &["b"], &["a"], 1.0, 1.0, 1),
        )
        .await
        .unwrap();
    assert_eq!(after[0].id, "b");
}

/// T116 (US6.4; FR-071/FR-073): sample, order_by, formula, discover, and context
/// each return the documented set/order.
#[tokio::test]
async fn sample_order_by_formula_discover_and_context_follow_the_documented_shapes() {
    let lab = EngineLab::boot().await;
    lab.create_dense("q", "v", 2, "cosine", "float32", IndexKind::Plain)
        .await;
    lab.upsert(
        "q",
        "v",
        &[
            FixturePoint::new("pos", vec![1.0, 0.0]).with_payload(json!({"n": 3})),
            FixturePoint::new("neg", vec![-1.0, 0.0]).with_payload(json!({"n": 1})),
            FixturePoint::new("near_pos", vec![1.0, 0.1]).with_payload(json!({"n": 4})),
            FixturePoint::new("near_neg", vec![-1.0, 0.1]).with_payload(json!({"n": 2})),
            FixturePoint::new("mid", vec![0.0, 1.0]).with_payload(json!({"n": 0})),
        ],
    )
    .await;

    // sample: exactly `limit` distinct ids; deterministic for a seed.
    let s1 = lab
        .engine
        .sample(&lab.namespace, "q", SampleRequest::new(3, 42))
        .await
        .unwrap();
    assert_eq!(s1.len(), 3);
    let s1b = lab
        .engine
        .sample(&lab.namespace, "q", SampleRequest::new(3, 42))
        .await
        .unwrap();
    assert_eq!(
        s1.iter().map(|p| &p.id).collect::<Vec<_>>(),
        s1b.iter().map(|p| &p.id).collect::<Vec<_>>()
    );
    assert!(s1.iter().all(|p| p.vectors.contains_key("v")));

    // order_by: numeric field, ascending then descending (missing keys last).
    let asc = lab
        .engine
        .order_by(&lab.namespace, "q", OrderByRequest::new("n", Direction::Asc, 10))
        .await
        .unwrap();
    assert_eq!(
        asc.iter().map(|p| p.id.as_str()).collect::<Vec<_>>(),
        vec!["mid", "neg", "near_neg", "pos", "near_pos"]
    );
    let desc = lab
        .engine
        .order_by(&lab.namespace, "q", OrderByRequest::new("n", Direction::Desc, 10))
        .await
        .unwrap();
    assert_eq!(desc[0].id, "near_pos");

    // formula: weighted vector similarity + numeric field term.
    let formula = Formula::new()
        .term(FormulaTerm::VectorSimilarity {
            vector_name: "v".into(),
            query: vec![1.0, 0.0],
            weight: 1.0,
        })
        .term(FormulaTerm::Field {
            field: "n".into(),
            weight: 0.1,
        });
    let scored = lab
        .engine
        .formula(&lab.namespace, "q", FormulaRequest::new(formula, 10))
        .await
        .unwrap();
    let ids: Vec<&str> = scored.results.iter().map(|r| r.id.as_str()).collect();
    // vector similarity dominates; the numeric field term (weight 0.1) breaks
    // the near-ties (near_pos n=4 vs pos n=3; near_neg n=2 vs neg n=1).
    assert_eq!(ids, vec!["near_pos", "pos", "mid", "near_neg", "neg"], "{ids:?}");
    let pos = scored.results.iter().find(|r| r.id == "pos").unwrap();
    assert!(approx(pos.score, 1.0 + 0.1 * 3.0), "{}", pos.score);

    // discover: max positive-context similarity minus max negative-context.
    let disc = lab
        .engine
        .discover(
            &lab.namespace,
            "q",
            DiscoverRequest::new("v", &["pos"], &["neg"], 3),
        )
        .await
        .unwrap();
    assert_eq!(disc.results[0].id, "near_pos");
    assert!(!disc.results.iter().any(|r| r.id == "pos" || r.id == "neg"));

    // context: ordered (positive, negative) pairs folded into the score.
    let ctx = lab
        .engine
        .context(
            &lab.namespace,
            "q",
            ContextRequest::new("v", &[("pos", "neg")], Some(vec![1.0, 0.0]), 3),
        )
        .await
        .unwrap();
    assert_eq!(ctx.results[0].id, "near_pos");
}

/// T117 (US6.5/US6.6; FR-075): grouped returns per-group hits + size/score, and
/// search-matrix returns one result set per requested pair/offset.
#[tokio::test]
async fn grouped_has_per_group_hits_and_matrix_has_one_set_per_pair_offset() {
    let lab = EngineLab::boot().await;
    lab.create_dense("g", "v", 2, "cosine", "float32", IndexKind::Plain)
        .await;
    lab.upsert(
        "g",
        "v",
        &[
            FixturePoint::new("a1", vec![1.0, 0.0]).with_payload(json!({"grp": "x"})),
            FixturePoint::new("a2", vec![0.9, 0.1]).with_payload(json!({"grp": "x"})),
            FixturePoint::new("c1", vec![-1.0, 0.0]).with_payload(json!({"grp": "x"})),
            FixturePoint::new("b1", vec![0.0, 1.0]).with_payload(json!({"grp": "y"})),
            FixturePoint::new("b2", vec![0.1, 0.9]).with_payload(json!({"grp": "y"})),
        ],
    )
    .await;

    let groups = lab
        .engine
        .grouped(
            &lab.namespace,
            "g",
            GroupedRequest::new("v", vec![1.0, 0.0], "grp", 2, 3),
        )
        .await
        .unwrap();
    assert_eq!(groups.len(), 2);
    assert_eq!(groups[0].key, json!("x"));
    assert_eq!(groups[0].size, 3);
    assert_eq!(groups[0].hits.len(), 2);
    assert_eq!(groups[0].hits[0].id, "a1");
    assert!(approx(groups[0].score, 1.0), "{}", groups[0].score);
    assert_eq!(groups[1].key, json!("y"));
    assert_eq!(groups[1].size, 2);
    assert_eq!(groups[1].hits[0].id, "b2");

    // search-matrix: 2 pairs × 2 offsets = 4 result sets.
    let matrix = lab
        .engine
        .search_matrix(
            &lab.namespace,
            "g",
            MatrixRequest::new(1)
                .pair("v", vec![1.0, 0.0])
                .pair("v", vec![0.0, 1.0])
                .offset(0)
                .offset(1),
        )
        .await
        .unwrap();
    assert_eq!(matrix.len(), 4);
    let at = |pair: usize, off: usize| {
        matrix
            .iter()
            .find(|m| m.pair_index == pair && m.offset == off)
            .unwrap()
    };
    assert_eq!(at(0, 0).results[0].id, "a1");
    assert_eq!(at(0, 1).results[0].id, "a2");
    assert_eq!(at(1, 0).results[0].id, "b1");
}

/// T118 (US6.7; FR-074): a text/BM25 query against a `fulltext_bm25` index
/// computes a lexical score; an indexed field is required and the score is
/// fusible via hybrid.
#[tokio::test]
async fn text_bm25_query_scores_and_refuses_a_field_without_an_index() {
    let lab = EngineLab::boot().await;
    lab.create_dense("t", "v", 2, "cosine", "float32", IndexKind::Plain)
        .await;
    lab.create_payload_index("t", "body", PayloadIndexKind::FulltextBm25)
        .await;
    lab.upsert(
        "t",
        "v",
        &[
            FixturePoint::new("d1", vec![1.0, 0.0]).with_payload(json!({"body": "quick brown fox"})),
            FixturePoint::new("d2", vec![0.0, 1.0]).with_payload(json!({"body": "quick brown"})),
            FixturePoint::new("d3", vec![-1.0, 0.0]).with_payload(json!({"body": "lazy dog"})),
        ],
    )
    .await;

    let hits = lab
        .engine
        .text_search(&lab.namespace, "t", TextRequest::new("body", "quick fox", 10))
        .await
        .unwrap();
    let ids: Vec<&str> = hits.iter().map(|h| h.id.as_str()).collect();
    // d1 has both terms (incl. the rare `fox`), d2 only `quick`; d3 no match.
    assert_eq!(ids, vec!["d1", "d2"], "{ids:?}");
    assert!(hits[0].score > hits[1].score && hits[1].score > 0.0);

    // The BM25 list fuses with a vector list via hybrid.
    let hybrid = lab
        .engine
        .hybrid(
            &lab.namespace,
            "t",
            HybridRequest::new(Fusion::Rrf, 3)
                .with_vector("v", vec![1.0, 0.0])
                .with_text("body", "quick fox"),
        )
        .await
        .unwrap();
    assert_eq!(hybrid.results[0].id, "d1");

    // An unexpressible text query — a field with no fulltext_bm25 index — is
    // refused naming the element (FR-076).
    let err = lab
        .engine
        .text_search(&lab.namespace, "t", TextRequest::new("title", "quick", 10))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("title"), "{err}");
}

/// T124 (FR-075/FR-076): a batch composes several query operations with
/// per-operation outcomes, and an unexpressible operation returns an explicit
/// not-supported answer naming the element — without aborting the rest.
#[tokio::test]
async fn batch_composes_operations_and_refuses_unexpressible_ones_by_name() {
    let lab = EngineLab::boot().await;
    lab.create_dense("b", "v", 2, "cosine", "float32", IndexKind::Plain)
        .await;
    lab.create_payload_index("b", "body", PayloadIndexKind::FulltextBm25)
        .await;
    lab.upsert(
        "b",
        "v",
        &[
            FixturePoint::new("a", vec![1.0, 0.0]).with_payload(json!({"body": "quick brown"})),
            FixturePoint::new("c", vec![0.0, 1.0]).with_payload(json!({"body": "lazy dog"})),
        ],
    )
    .await;

    let ops = vec![
        QueryOp::Text(TextRequest::new("body", "quick", 5)),
        QueryOp::Mmr(MmrRequest::new("v", vec![1.0, 0.0], 1.0, 2)),
        QueryOp::Unsupported {
            element: "geo_shape_query".into(),
            detail: "no wire form for a polygon shape query".into(),
        },
        // A non-unexpressible but failing op later in the batch must not abort it.
        QueryOp::Text(TextRequest::new("missing", "quick", 5)),
    ];
    let outcome = lab
        .engine
        .query_batch(&lab.namespace, "b", ops)
        .await
        .unwrap();
    assert_eq!(outcome.operations.len(), 4);
    assert!(outcome.operations[0].ok, "{:?}", outcome.operations[0]);
    assert!(outcome.operations[1].ok, "{:?}", outcome.operations[1]);
    assert!(!outcome.operations[2].ok);
    assert!(
        outcome.operations[2].error.as_deref().unwrap().contains("geo_shape_query"),
        "{:?}",
        outcome.operations[2].error
    );
    assert!(!outcome.operations[3].ok);
    assert!(outcome.operations[3].error.as_deref().unwrap().contains("missing"));
    assert_eq!(outcome.succeeded, 2);
    assert_eq!(outcome.failed, 2);
}
