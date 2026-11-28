//! Recommendation, discovery, and context queries (020 T119; FR-071).
//!
//! These are **thin compositions** over the metric vocabulary the core nearest
//! path already uses ([`crate::metric::similarity`]) — no parallel search engine
//! and no second metric model. Every strategy combines example similarities in
//! the metric's native order (larger-is-better) and excludes the example ids
//! (US6.1). The documented combinations:
//!
//! - `average_vector`: search with `mean(positive) − mean(negative)`;
//! - `best_score`: `max_positive sim − max_negative sim`;
//! - `sum_scores`: `Σ_positive sim − Σ_negative sim`.
//!
//! `discover` ranks by the same positive/negative context combination as
//! `best_score`; `context` folds ordered `(positive, negative)` pairs into a
//! base relevance term.

use crate::error::VectorError;
use crate::metric::similarity;
use crate::model::point::Point;
use crate::query::nearest::ScoredPoint;
use serde_json::Value;
use spacestorage_types::VectorMetric;
use std::collections::{BTreeMap, BTreeSet};

/// The documented `recommend` score-combination strategies (US6.1; FR-071).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecommendStrategy {
    /// Search with the averaged example vectors (positives minus negatives).
    AverageVector,
    /// Per-candidate best of the positive/negative scores.
    BestScore,
    /// Sum the positive-example similarities, minus the negative.
    SumScores,
}

impl RecommendStrategy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::AverageVector => "average_vector",
            Self::BestScore => "best_score",
            Self::SumScores => "sum_scores",
        }
    }

    /// Parse a canonical name (FR-071).
    pub fn parse(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "average_vector" | "average" => Some(Self::AverageVector),
            "best_score" | "best" => Some(Self::BestScore),
            "sum_scores" | "sum" => Some(Self::SumScores),
            _ => None,
        }
    }
}

/// A `recommend` request: positive/negative example ids and a strategy (FR-071).
#[derive(Debug, Clone, PartialEq)]
pub struct RecommendRequest {
    pub vector_name: String,
    pub positive: Vec<String>,
    pub negative: Vec<String>,
    pub strategy: RecommendStrategy,
    pub limit: usize,
    pub with_payload: bool,
}

impl RecommendRequest {
    pub fn new(
        vector_name: &str,
        strategy: RecommendStrategy,
        positive: &[&str],
        negative: &[&str],
        limit: usize,
    ) -> Self {
        Self {
            vector_name: vector_name.to_string(),
            positive: positive.iter().map(|s| (*s).to_string()).collect(),
            negative: negative.iter().map(|s| (*s).to_string()).collect(),
            strategy,
            limit,
            with_payload: true,
        }
    }
}

/// A `discover` request: a positive + negative context (FR-071).
#[derive(Debug, Clone, PartialEq)]
pub struct DiscoverRequest {
    pub vector_name: String,
    pub positive: Vec<String>,
    pub negative: Vec<String>,
    pub limit: usize,
    pub with_payload: bool,
}

impl DiscoverRequest {
    pub fn new(vector_name: &str, positive: &[&str], negative: &[&str], limit: usize) -> Self {
        Self {
            vector_name: vector_name.to_string(),
            positive: positive.iter().map(|s| (*s).to_string()).collect(),
            negative: negative.iter().map(|s| (*s).to_string()).collect(),
            limit,
            with_payload: true,
        }
    }
}

/// A `context` request: ordered `(positive, negative)` pairs plus an optional
/// target vector (FR-071).
#[derive(Debug, Clone, PartialEq)]
pub struct ContextRequest {
    pub vector_name: String,
    pub pairs: Vec<(String, String)>,
    pub target: Option<Vec<f32>>,
    pub limit: usize,
    pub with_payload: bool,
}

impl ContextRequest {
    pub fn new(
        vector_name: &str,
        pairs: &[(&str, &str)],
        target: Option<Vec<f32>>,
        limit: usize,
    ) -> Self {
        Self {
            vector_name: vector_name.to_string(),
            pairs: pairs
                .iter()
                .map(|(p, n)| ((*p).to_string(), (*n).to_string()))
                .collect(),
            target,
            limit,
            with_payload: true,
        }
    }
}

/// The outcome of a `recommend`/`discover`/`context` query (FR-071). `excluded`
/// names the example ids removed from the candidate set (US6.1).
#[derive(Debug, Clone, PartialEq)]
pub struct RecommendResult {
    pub results: Vec<ScoredPoint>,
    pub strategy: RecommendStrategy,
    pub excluded: Vec<String>,
}

/// The mean of a set of vectors (empty → `None`).
fn mean(vectors: &[&Vec<f32>]) -> Option<Vec<f32>> {
    if vectors.is_empty() {
        return None;
    }
    let dim = vectors[0].len();
    let mut out = vec![0.0f32; dim];
    for v in vectors {
        for (i, x) in v.iter().enumerate().take(dim) {
            out[i] += x;
        }
    }
    let n = vectors.len() as f32;
    for x in &mut out {
        *x /= n;
    }
    Some(out)
}

/// Resolve one example id to a point's vector for `vector_name`, refusing a
/// missing point/vector naming the id and the parameter (FR-071).
fn example_vector(
    by_id: &BTreeMap<&str, &Point>,
    vector_name: &str,
    id: &str,
    parameter: &'static str,
) -> Result<Vec<f32>, VectorError> {
    let point = by_id.get(id).ok_or_else(|| VectorError::InvalidParameter {
        parameter,
        detail: format!("example id {id} does not exist"),
    })?;
    point
        .vectors
        .get(vector_name)
        .cloned()
        .ok_or_else(|| VectorError::InvalidParameter {
            parameter,
            detail: format!("example id {id} carries no vector {vector_name}"),
        })
}

fn resolve_examples(
    points: &[Point],
    vector_name: &str,
    pos: &[String],
    neg: &[String],
) -> Result<(Vec<Vec<f32>>, Vec<Vec<f32>>), VectorError> {
    let by_id: BTreeMap<&str, &Point> = points.iter().map(|p| (p.id.as_str(), p)).collect();
    let mut positives = Vec::with_capacity(pos.len());
    for id in pos {
        positives.push(example_vector(&by_id, vector_name, id, "positive")?);
    }
    let mut negatives = Vec::with_capacity(neg.len());
    for id in neg {
        negatives.push(example_vector(&by_id, vector_name, id, "negative")?);
    }
    Ok((positives, negatives))
}

/// Candidates carrying `vector_name`, excluding the example ids, with their
/// projection payload.
fn candidates<'a>(
    points: &'a [Point],
    vector_name: &str,
    excluded: &BTreeSet<&str>,
) -> Vec<(&'a str, &'a Vec<f32>, Option<&'a Value>)> {
    points
        .iter()
        .filter(|p| !excluded.contains(p.id.as_str()))
        .filter_map(|p| {
            p.vectors
                .get(vector_name)
                .map(|v| (p.id.as_str(), v, p.payload.as_ref()))
        })
        .collect()
}

/// Assemble the top-`limit` scored results in descending score order, tie-broken
/// by id so the output is deterministic.
fn rank(
    mut scored: Vec<(&str, f32, Option<&Value>)>,
    limit: usize,
    with_payload: bool,
) -> Vec<ScoredPoint> {
    scored.sort_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.0.cmp(b.0))
    });
    scored
        .into_iter()
        .take(limit)
        .map(|(id, score, payload)| ScoredPoint {
            id: id.to_string(),
            score,
            payload: if with_payload { payload.cloned() } else { None },
            vector: None,
        })
        .collect()
}

/// The example-id set (positive ∪ negative), preserved in request order for the
/// `excluded` report (US6.1).
fn excluded_ids(pos: &[String], neg: &[String]) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for id in pos.iter().chain(neg.iter()) {
        if seen.insert(id.clone()) {
            out.push(id.clone());
        }
    }
    out
}

/// Run a `recommend` query (FR-071). The score combination follows
/// [`RecommendStrategy`]; the example ids are always excluded.
pub fn recommend(
    points: &[Point],
    metric: VectorMetric,
    req: &RecommendRequest,
) -> Result<RecommendResult, VectorError> {
    if req.positive.is_empty() {
        return Err(VectorError::InvalidParameter {
            parameter: "positive",
            detail: "recommend needs at least one positive example".into(),
        });
    }
    let (positives, negatives) = resolve_examples(points, &req.vector_name, &req.positive, &req.negative)?;
    let excluded = excluded_ids(&req.positive, &req.negative);
    let excluded_set: BTreeSet<&str> = excluded.iter().map(String::as_str).collect();
    let cands = candidates(points, &req.vector_name, &excluded_set);

    let scored: Vec<(&str, f32, Option<&Value>)> = match req.strategy {
        RecommendStrategy::AverageVector => {
            let mut query = mean(&positives.iter().collect::<Vec<_>>()).expect("non-empty");
            if let Some(neg_mean) = mean(&negatives.iter().collect::<Vec<_>>()) {
                for (i, x) in neg_mean.iter().enumerate().take(query.len()) {
                    query[i] -= x;
                }
            }
            cands
                .into_iter()
                .map(|(id, v, p)| (id, similarity(metric, &query, v), p))
                .collect()
        }
        RecommendStrategy::BestScore => cands
            .into_iter()
            .map(|(id, v, p)| {
                let best_pos = positives
                    .iter()
                    .map(|e| similarity(metric, v, e))
                    .fold(f32::NEG_INFINITY, f32::max);
                let best_neg = negatives
                    .iter()
                    .map(|e| similarity(metric, v, e))
                    .fold(f32::NEG_INFINITY, f32::max);
                let best_neg = if negatives.is_empty() { 0.0 } else { best_neg };
                (id, best_pos - best_neg, p)
            })
            .collect(),
        RecommendStrategy::SumScores => cands
            .into_iter()
            .map(|(id, v, p)| {
                let pos_sum: f32 = positives.iter().map(|e| similarity(metric, v, e)).sum();
                let neg_sum: f32 = negatives.iter().map(|e| similarity(metric, v, e)).sum();
                (id, pos_sum - neg_sum, p)
            })
            .collect(),
    };

    Ok(RecommendResult {
        results: rank(scored, req.limit, req.with_payload),
        strategy: req.strategy,
        excluded,
    })
}

/// Run a `discover` query: rank by `max_positive − max_negative` context
/// similarity, excluding the context ids (FR-071).
pub fn discover(
    points: &[Point],
    metric: VectorMetric,
    req: &DiscoverRequest,
) -> Result<RecommendResult, VectorError> {
    if req.positive.is_empty() {
        return Err(VectorError::InvalidParameter {
            parameter: "positive",
            detail: "discover needs at least one positive context".into(),
        });
    }
    let (positives, negatives) = resolve_examples(points, &req.vector_name, &req.positive, &req.negative)?;
    let excluded = excluded_ids(&req.positive, &req.negative);
    let excluded_set: BTreeSet<&str> = excluded.iter().map(String::as_str).collect();
    let cands = candidates(points, &req.vector_name, &excluded_set);
    let scored: Vec<(&str, f32, Option<&Value>)> = cands
        .into_iter()
        .map(|(id, v, p)| {
            let best_pos = positives
                .iter()
                .map(|e| similarity(metric, v, e))
                .fold(f32::NEG_INFINITY, f32::max);
            let best_neg = if negatives.is_empty() {
                0.0
            } else {
                negatives
                    .iter()
                    .map(|e| similarity(metric, v, e))
                    .fold(f32::NEG_INFINITY, f32::max)
            };
            (id, best_pos - best_neg, p)
        })
        .collect();
    Ok(RecommendResult {
        results: rank(scored, req.limit, req.with_payload),
        strategy: RecommendStrategy::BestScore,
        excluded,
    })
}

/// Run a `context` query: a base target relevance plus, for each ordered
/// `(positive, negative)` pair, `sim(point, positive) − sim(point, negative)`
/// (FR-071).
pub fn context(
    points: &[Point],
    metric: VectorMetric,
    req: &ContextRequest,
) -> Result<RecommendResult, VectorError> {
    if req.pairs.is_empty() && req.target.is_none() {
        return Err(VectorError::InvalidParameter {
            parameter: "context",
            detail: "context needs at least one pair or a target".into(),
        });
    }
    let by_id: BTreeMap<&str, &Point> = points.iter().map(|p| (p.id.as_str(), p)).collect();
    let mut excluded: Vec<String> = Vec::new();
    let mut pairs = Vec::with_capacity(req.pairs.len());
    for (pos, neg) in &req.pairs {
        let pv = example_vector(&by_id, &req.vector_name, pos, "context")?;
        let nv = example_vector(&by_id, &req.vector_name, neg, "context")?;
        pairs.push((pv, nv));
        excluded.push(pos.clone());
        excluded.push(neg.clone());
    }
    let excluded_set: BTreeSet<&str> = excluded.iter().map(String::as_str).collect();
    let cands = candidates(points, &req.vector_name, &excluded_set);
    let scored: Vec<(&str, f32, Option<&Value>)> = cands
        .into_iter()
        .map(|(id, v, p)| {
            let mut score = match &req.target {
                Some(target) => similarity(metric, v, target),
                None => 0.0,
            };
            for (pos, neg) in &pairs {
                score += similarity(metric, v, pos) - similarity(metric, v, neg);
            }
            (id, score, p)
        })
        .collect();
    Ok(RecommendResult {
        results: rank(scored, req.limit, req.with_payload),
        strategy: RecommendStrategy::BestScore,
        excluded,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::point::Point;

    fn point(id: &str, vector: [f32; 2]) -> Point {
        let mut p = Point::new(id);
        p.vectors.insert("v".into(), vector.to_vec());
        p
    }

    /// T119 (FR-071): the three strategies combine example scores as documented
    /// and exclude the example ids.
    #[test]
    fn strategies_combine_and_exclude_examples() {
        let points = vec![
            point("pos1", [1.0, 0.0]),
            point("pos2", [0.9, 0.1]),
            point("neg1", [-1.0, 0.0]),
            point("near_pos", [1.0, 0.1]),
            point("near_neg", [-1.0, 0.1]),
        ];
        for strategy in [
            RecommendStrategy::AverageVector,
            RecommendStrategy::BestScore,
            RecommendStrategy::SumScores,
        ] {
            let req = RecommendRequest::new("v", strategy, &["pos1", "pos2"], &["neg1"], 3);
            let out = recommend(&points, VectorMetric::Cosine, &req).unwrap();
            assert_eq!(out.results[0].id, "near_pos", "{strategy:?}");
            assert!(out.results.iter().all(|r| !["pos1", "pos2", "neg1"].contains(&r.id.as_str())));
        }
    }

    /// T119 (FR-071): a missing example id is refused naming the parameter.
    #[test]
    fn a_missing_example_is_refused() {
        let points = vec![point("a", [1.0, 0.0])];
        let req = RecommendRequest::new("v", RecommendStrategy::SumScores, &["ghost"], &[], 3);
        let err = recommend(&points, VectorMetric::Cosine, &req).unwrap_err();
        assert_eq!(err.parameter(), Some("positive"));
        assert!(err.to_string().contains("ghost"));
    }

    /// T119 (FR-071): discover and context fold their context into the score.
    #[test]
    fn discover_and_context_rank_by_context() {
        let points = vec![
            point("pos", [1.0, 0.0]),
            point("neg", [-1.0, 0.0]),
            point("near_pos", [1.0, 0.1]),
            point("near_neg", [-1.0, 0.1]),
        ];
        let disc = discover(
            &points,
            VectorMetric::Cosine,
            &DiscoverRequest::new("v", &["pos"], &["neg"], 3),
        )
        .unwrap();
        assert_eq!(disc.results[0].id, "near_pos");

        let ctx = context(
            &points,
            VectorMetric::Cosine,
            &ContextRequest::new("v", &[("pos", "neg")], Some(vec![1.0, 0.0]), 3),
        )
        .unwrap();
        assert_eq!(ctx.results[0].id, "near_pos");
    }
}
