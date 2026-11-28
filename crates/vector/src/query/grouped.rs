//! `grouped` search/query — per-group hits + group size/score (020 T124; FR-075).
//!
//! A thin composition over the core scoring path: every point carrying the
//! named vector is scored by [`crate::metric::similarity`], bucketed by the
//! `group_by` payload field, and each bucket reports its total size, its best
//! hit score, and its top-`group_size` hits. Groups are ordered by score.

use crate::error::VectorError;
use crate::metric::similarity;
use crate::model::payload::resolve_path;
use crate::query::nearest::ScoredPoint;
use crate::query::QueryView;
use serde_json::Value;
use std::collections::BTreeMap;

/// A `grouped` request: a query vector, a `group_by` field, `group_size`, and a
/// `limit` on the number of groups (FR-075).
#[derive(Debug, Clone, PartialEq)]
pub struct GroupedRequest {
    pub vector_name: String,
    pub query: Vec<f32>,
    pub group_by: String,
    pub group_size: usize,
    pub limit: usize,
    pub with_payload: bool,
}

impl GroupedRequest {
    pub fn new(
        vector_name: &str,
        query: Vec<f32>,
        group_by: &str,
        group_size: usize,
        limit: usize,
    ) -> Self {
        Self {
            vector_name: vector_name.to_string(),
            query,
            group_by: group_by.to_string(),
            group_size,
            limit,
            with_payload: true,
        }
    }
}

/// One group: its key, the number of points in it, its best hit score, and its
/// top hits (FR-075).
#[derive(Debug, Clone, PartialEq)]
pub struct Group {
    pub key: Value,
    pub size: usize,
    pub score: f32,
    pub hits: Vec<ScoredPoint>,
}

/// A bucket accumulated while scanning the points.
struct Bucket {
    key: Value,
    size: usize,
    best: f32,
    hits: Vec<(String, f32, Option<Value>)>,
}

/// Run a `grouped` query (FR-075). Groups are ordered by best-hit score, and
/// each group's hits by score; ties are broken by id/key so the output is
/// deterministic.
pub fn grouped(view: &QueryView, req: &GroupedRequest) -> Result<Vec<Group>, VectorError> {
    let metric = view.metric(&req.vector_name)?;
    // Key the map by the JSON-string form of the group value so the bucket order
    // is deterministic without requiring `Value: Ord`.
    let mut buckets: BTreeMap<String, Bucket> = BTreeMap::new();
    for point in &view.points {
        let Some(vector) = point.vectors.get(&req.vector_name) else {
            continue;
        };
        let Some(key) = point
            .payload
            .as_ref()
            .and_then(|p| resolve_path(p, &req.group_by))
            .cloned()
        else {
            continue;
        };
        let score = similarity(metric, vector, &req.query);
        let bucket = buckets.entry(key.to_string()).or_insert_with(|| Bucket {
            key: key.clone(),
            size: 0,
            best: f32::NEG_INFINITY,
            hits: Vec::new(),
        });
        bucket.size += 1;
        bucket.best = bucket.best.max(score);
        bucket.hits.push((point.id.clone(), score, point.payload.clone()));
    }

    let mut groups: Vec<Group> = buckets
        .into_values()
        .map(|mut bucket| {
            bucket.hits.sort_by(|a, b| {
                b.1.partial_cmp(&a.1)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then_with(|| a.0.cmp(&b.0))
            });
            bucket.hits.truncate(req.group_size.max(1));
            Group {
                key: bucket.key,
                size: bucket.size,
                score: bucket.best,
                hits: bucket
                    .hits
                    .into_iter()
                    .map(|(id, score, payload)| ScoredPoint {
                        id,
                        score,
                        payload: if req.with_payload { payload } else { None },
                        vector: None,
                    })
                    .collect(),
            }
        })
        .collect();
    groups.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.key.to_string().cmp(&b.key.to_string()))
    });
    groups.truncate(req.limit.max(1));
    Ok(groups)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query::QueryView;
    use spacestorage_types::VectorMetric;
    use std::collections::{BTreeMap, BTreeSet};

    fn point(id: &str, vector: [f32; 2], group: &str) -> crate::model::point::Point {
        let mut p = crate::model::point::Point::new(id);
        p.vectors.insert("v".into(), vector.to_vec());
        p.payload = Some(serde_json::json!({ "grp": group }));
        p
    }

    /// T124 (FR-075): per-group hits + group size/score, groups ordered by score.
    #[test]
    fn groups_report_hits_size_and_score() {
        let mut metrics = BTreeMap::new();
        metrics.insert("v".to_string(), VectorMetric::Cosine);
        let view = QueryView {
            points: vec![
                point("a1", [1.0, 0.0], "x"),
                point("a2", [0.9, 0.1], "x"),
                point("c1", [-1.0, 0.0], "x"),
                point("b1", [0.0, 1.0], "y"),
                point("b2", [0.1, 0.9], "y"),
            ],
            metrics,
            fulltext_fields: BTreeSet::new(),
        };
        let groups = grouped(
            &view,
            &GroupedRequest::new("v", vec![1.0, 0.0], "grp", 2, 3),
        )
        .unwrap();
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].key, serde_json::json!("x"));
        assert_eq!(groups[0].size, 3);
        assert_eq!(groups[0].hits.len(), 2);
        assert_eq!(groups[0].hits[0].id, "a1");
        assert_eq!(groups[1].key, serde_json::json!("y"));
        assert_eq!(groups[1].size, 2);
        assert_eq!(groups[1].hits[0].id, "b2");
    }
}
