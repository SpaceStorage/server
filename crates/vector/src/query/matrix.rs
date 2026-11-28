//! `search-matrix` — one result set per requested pair/offset (020 T124; FR-075).
//!
//! A thin composition over the core scoring path: for each `(vector_name,
//! query)` pair and each `offset`, the points carrying the named vector are
//! ranked by [`crate::metric::similarity`] and the `limit` window at that offset
//! is returned as its own [`MatrixResult`].

use crate::error::VectorError;
use crate::metric::similarity;
use crate::query::nearest::ScoredPoint;
use crate::query::QueryView;
use serde_json::Value;

/// A `search-matrix` request: query pairs and offsets (FR-075).
#[derive(Debug, Clone, PartialEq)]
pub struct MatrixRequest {
    /// `(vector_name, query_vector)` pairs.
    pub pairs: Vec<(String, Vec<f32>)>,
    /// The offsets, one result set per offset per pair.
    pub offsets: Vec<usize>,
    pub limit: usize,
    pub with_payload: bool,
}

impl MatrixRequest {
    pub fn new(limit: usize) -> Self {
        Self {
            pairs: Vec::new(),
            offsets: Vec::new(),
            limit,
            with_payload: true,
        }
    }

    /// Add a `(vector_name, query)` pair.
    pub fn pair(mut self, vector_name: &str, query: Vec<f32>) -> Self {
        self.pairs.push((vector_name.to_string(), query));
        self
    }

    /// Add an offset.
    pub fn offset(mut self, offset: usize) -> Self {
        self.offsets.push(offset);
        self
    }
}

/// One result set of a `search-matrix`: the pair/offset it answers (FR-075).
#[derive(Debug, Clone, PartialEq)]
pub struct MatrixResult {
    pub pair_index: usize,
    pub offset: usize,
    pub results: Vec<ScoredPoint>,
}

/// Run a `search-matrix` query (FR-075). One [`MatrixResult`] per
/// `(pair, offset)` in request order.
pub fn search_matrix(
    view: &QueryView,
    req: &MatrixRequest,
) -> Result<Vec<MatrixResult>, VectorError> {
    let mut out = Vec::new();
    for (pair_index, (vector_name, query)) in req.pairs.iter().enumerate() {
        let metric = view.metric(vector_name)?;
        let mut scored: Vec<(String, f32, Option<Value>)> = view
            .points
            .iter()
            .filter_map(|p| {
                p.vectors
                    .get(vector_name)
                    .map(|v| (p.id.clone(), similarity(metric, v, query), p.payload.clone()))
            })
            .collect();
        scored.sort_by(|a, b| {
            b.1.partial_cmp(&a.1)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.0.cmp(&b.0))
        });
        let offsets: &[usize] = if req.offsets.is_empty() {
            &[0]
        } else {
            &req.offsets
        };
        for &offset in offsets {
            let results: Vec<ScoredPoint> = scored
                .iter()
                .skip(offset)
                .take(req.limit.max(1))
                .map(|(id, score, payload)| ScoredPoint {
                    id: id.clone(),
                    score: *score,
                    payload: if req.with_payload { payload.clone() } else { None },
                    vector: None,
                })
                .collect();
            out.push(MatrixResult {
                pair_index,
                offset,
                results,
            });
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query::QueryView;
    use spacestorage_types::VectorMetric;
    use std::collections::{BTreeMap, BTreeSet};

    fn point(id: &str, vector: [f32; 2]) -> crate::model::point::Point {
        let mut p = crate::model::point::Point::new(id);
        p.vectors.insert("v".into(), vector.to_vec());
        p
    }

    /// T124 (FR-075): one result set per pair/offset, each with its own window.
    #[test]
    fn one_result_set_per_pair_and_offset() {
        let mut metrics = BTreeMap::new();
        metrics.insert("v".to_string(), VectorMetric::Cosine);
        let view = QueryView {
            points: vec![
                point("a", [1.0, 0.0]),
                point("b", [0.9, 0.1]),
                point("c", [-1.0, 0.0]),
            ],
            metrics,
            fulltext_fields: BTreeSet::new(),
        };
        let matrix = search_matrix(
            &view,
            &MatrixRequest::new(1)
                .pair("v", vec![1.0, 0.0])
                .offset(0)
                .offset(1),
        )
        .unwrap();
        assert_eq!(matrix.len(), 2);
        assert_eq!(matrix[0].results[0].id, "a");
        assert_eq!(matrix[1].results[0].id, "b");
    }
}
