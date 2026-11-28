//! Maximal-marginal-relevance and relevance feedback (020 T122; FR-073).
//!
//! `mmr` selects results successively, trading relevance against dissimilarity
//! to the already-selected set:
//!
//! ```text
//! score(d) = λ · relevance(d) − (1 − λ) · max_{s ∈ S} similarity(d, s)
//! ```
//!
//! `λ = 1` is pure relevance; `λ = 0` is pure diversity. `feedback` re-weights
//! the query with the mean relevant/irrelevant example vectors:
//! `q' = q + α·mean(relevant) − β·mean(irrelevant)`, then ranks by similarity to
//! `q'`. Speed is O(limit · |candidates|·(1 + |selected|)) over the stored
//! points — a thin composition over [`crate::metric::similarity`].

use crate::error::VectorError;
use crate::metric::similarity;
use crate::model::point::Point;
use crate::query::nearest::ScoredPoint;
use crate::query::QueryView;
use serde_json::Value;
use std::collections::BTreeMap;

/// An `mmr` request: a query vector, the diversity parameter `lambda`, and a
/// `limit` (FR-073).
#[derive(Debug, Clone, PartialEq)]
pub struct MmrRequest {
    pub vector_name: String,
    pub query: Vec<f32>,
    pub lambda: f32,
    pub limit: usize,
    pub with_payload: bool,
}

impl MmrRequest {
    pub fn new(vector_name: &str, query: Vec<f32>, lambda: f32, limit: usize) -> Self {
        Self {
            vector_name: vector_name.to_string(),
            query,
            lambda,
            limit,
            with_payload: true,
        }
    }
}

/// A `feedback` request: a query vector, relevant/irrelevant example ids, the
/// re-weighting coefficients `alpha`/`beta`, and a `limit` (FR-073).
#[derive(Debug, Clone, PartialEq)]
pub struct FeedbackRequest {
    pub vector_name: String,
    pub query: Vec<f32>,
    pub relevant: Vec<String>,
    pub irrelevant: Vec<String>,
    pub alpha: f32,
    pub beta: f32,
    pub limit: usize,
    pub with_payload: bool,
}

impl FeedbackRequest {
    pub fn new(
        vector_name: &str,
        query: Vec<f32>,
        relevant: &[&str],
        irrelevant: &[&str],
        alpha: f32,
        beta: f32,
        limit: usize,
    ) -> Self {
        Self {
            vector_name: vector_name.to_string(),
            query,
            relevant: relevant.iter().map(|s| (*s).to_string()).collect(),
            irrelevant: irrelevant.iter().map(|s| (*s).to_string()).collect(),
            alpha,
            beta,
            limit,
            with_payload: true,
        }
    }
}

/// Assemble the top hits from `(id, score)` descending, tie-broken by id (FR-073).
fn assemble(
    view: &QueryView,
    mut scored: Vec<(String, f32)>,
    limit: usize,
    with_payload: bool,
) -> Vec<ScoredPoint> {
    let payloads: BTreeMap<&str, Option<Value>> = view
        .points
        .iter()
        .map(|p| (p.id.as_str(), p.payload.clone()))
        .collect();
    scored.sort_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.0.cmp(&b.0))
    });
    scored
        .into_iter()
        .take(limit.max(1))
        .map(|(id, score)| ScoredPoint {
            payload: if with_payload {
                payloads.get(id.as_str()).and_then(|p| p.clone())
            } else {
                None
            },
            vector: None,
            id,
            score,
        })
        .collect()
}

/// Run an `mmr` query (FR-073). Lambda=1 is pure relevance, lambda=0 pure
/// diversity; the first pick is the most relevant candidate.
pub fn mmr(view: &QueryView, req: &MmrRequest) -> Result<Vec<ScoredPoint>, VectorError> {
    let metric = view.metric(&req.vector_name)?;
    // Candidates carrying the named vector, id-sorted for a deterministic
    // tie-break.
    let mut candidates: Vec<(&Point, &Vec<f32>)> = view
        .points
        .iter()
        .filter_map(|p| p.vectors.get(&req.vector_name).map(|v| (p, v)))
        .collect();
    candidates.sort_by(|a, b| a.0.id.cmp(&b.0.id));

    let relevance: Vec<f32> = candidates
        .iter()
        .map(|(_, v)| similarity(metric, v, &req.query))
        .collect();

    let mut selected: Vec<usize> = Vec::with_capacity(req.limit);
    let mut taken = vec![false; candidates.len()];
    let target = req.limit.min(candidates.len());
    while selected.len() < target {
        let mut best: Option<(usize, f32)> = None;
        for i in 0..candidates.len() {
            if taken[i] {
                continue;
            }
            let diversity = if selected.is_empty() {
                0.0
            } else {
                selected
                    .iter()
                    .map(|&j| similarity(metric, candidates[i].1, candidates[j].1))
                    .fold(f32::NEG_INFINITY, f32::max)
            };
            let score = req.lambda * relevance[i] - (1.0 - req.lambda) * diversity;
            match best {
                Some((_, best_score)) if score <= best_score => {}
                _ => best = Some((i, score)),
            }
        }
        let Some((index, _)) = best else {
            break;
        };
        taken[index] = true;
        selected.push(index);
    }

    let scored: Vec<(String, f32)> = selected
        .into_iter()
        .map(|i| (candidates[i].0.id.clone(), relevance[i]))
        .collect();
    Ok(assemble(view, scored, req.limit, req.with_payload))
}

/// The mean vector of the example ids for `vector_name`, refusing a missing
/// point/vector naming the id (FR-071/FR-073).
fn mean_examples(
    by_id: &BTreeMap<&str, &Point>,
    vector_name: &str,
    ids: &[String],
) -> Result<Option<Vec<f32>>, VectorError> {
    if ids.is_empty() {
        return Ok(None);
    }
    let mut dim = 0usize;
    let mut sum: Vec<f32> = Vec::new();
    for id in ids {
        let point = by_id.get(id.as_str()).ok_or_else(|| VectorError::InvalidParameter {
            parameter: "feedback",
            detail: format!("feedback example id {id} does not exist"),
        })?;
        let vector = point
            .vectors
            .get(vector_name)
            .ok_or_else(|| VectorError::InvalidParameter {
                parameter: "feedback",
                detail: format!("feedback example id {id} carries no vector {vector_name}"),
            })?;
        if sum.is_empty() {
            dim = vector.len();
            sum = vec![0.0f32; dim];
        }
        for (i, x) in vector.iter().enumerate().take(dim) {
            sum[i] += x;
        }
    }
    if sum.is_empty() {
        return Ok(None);
    }
    let n = ids.len() as f32;
    for x in &mut sum {
        *x /= n;
    }
    Ok(Some(sum))
}

/// Run a `feedback` query (FR-073). The query is re-weighted toward the relevant
/// examples and away from the irrelevant ones, then ranked by similarity.
pub fn feedback(view: &QueryView, req: &FeedbackRequest) -> Result<Vec<ScoredPoint>, VectorError> {
    let metric = view.metric(&req.vector_name)?;
    let by_id: BTreeMap<&str, &Point> = view.points.iter().map(|p| (p.id.as_str(), p)).collect();
    let mut query = req.query.clone();
    if let Some(mean) = mean_examples(&by_id, &req.vector_name, &req.relevant)? {
        for (i, x) in mean.iter().enumerate().take(query.len()) {
            query[i] += req.alpha * x;
        }
    }
    if let Some(mean) = mean_examples(&by_id, &req.vector_name, &req.irrelevant)? {
        for (i, x) in mean.iter().enumerate().take(query.len()) {
            query[i] -= req.beta * x;
        }
    }
    let scored: Vec<(String, f32)> = view
        .points
        .iter()
        .filter_map(|p| {
            p.vectors
                .get(&req.vector_name)
                .map(|v| (p.id.clone(), similarity(metric, v, &query)))
        })
        .collect();
    Ok(assemble(view, scored, req.limit, req.with_payload))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query::QueryView;
    use spacestorage_types::VectorMetric;
    use std::collections::{BTreeMap, BTreeSet};

    fn point(id: &str, vector: [f32; 2]) -> Point {
        let mut p = Point::new(id);
        p.vectors.insert("v".into(), vector.to_vec());
        p
    }

    fn view(points: Vec<Point>) -> QueryView {
        let mut metrics = BTreeMap::new();
        metrics.insert("v".to_string(), VectorMetric::Cosine);
        QueryView {
            points,
            metrics,
            fulltext_fields: BTreeSet::new(),
        }
    }

    /// T122 (FR-073): lambda trades relevance for diversity; feedback reweights.
    #[test]
    fn lambda_trades_relevance_for_diversity_and_feedback_reweights() {
        let v = view(vec![
            point("a", [1.0, 0.0]),
            point("a2", [0.9, 0.1]),
            point("b", [0.0, 1.0]),
            point("c", [-1.0, 0.0]),
        ]);
        let relevant = mmr(&v, &MmrRequest::new("v", vec![1.0, 0.0], 1.0, 2)).unwrap();
        assert_eq!(
            relevant.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
            vec!["a", "a2"]
        );
        let diverse = mmr(&v, &MmrRequest::new("v", vec![1.0, 0.0], 0.0, 2)).unwrap();
        assert_eq!(
            diverse.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
            vec!["a", "c"]
        );

        let before = mmr(&v, &MmrRequest::new("v", vec![0.8, 0.2], 1.0, 1)).unwrap();
        assert_eq!(before[0].id, "a2");
        let after = feedback(
            &v,
            &FeedbackRequest::new("v", vec![0.8, 0.2], &["b"], &["a"], 1.0, 1.0, 1),
        )
        .unwrap();
        assert_eq!(after[0].id, "b");
    }
}
