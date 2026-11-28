//! `VectorIndex` trait + exact-fallback contract and index modules (020 T035).

pub mod hnsw;
pub mod kdtree;
pub mod ondisk;
pub mod plain;
pub mod scann;
pub mod sparse;

use crate::metric::{larger_better, score};
use crate::model::named_vector::IndexKind;
use spacestorage_types::VectorMetric;

/// One indexable entry: a point id and the vector for one named vector.
#[derive(Debug, Clone, PartialEq)]
pub struct IndexEntry {
    pub id: String,
    pub vector: Vec<f32>,
}

/// Order `scored` best-first under `metric`, tie-breaking by id ascending so the
/// ANN and exact paths share one deterministic ordering (FR-031).
pub fn order_scored(scored: &mut [(String, f32)], metric: VectorMetric) {
    if larger_better(metric) {
        scored.sort_by(|a, b| {
            b.1.partial_cmp(&a.1)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.0.cmp(&b.0))
        });
    } else {
        scored.sort_by(|a, b| {
            a.1.partial_cmp(&b.1)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.0.cmp(&b.0))
        });
    }
}

/// Score every entry against `query` and order best-first (FR-040).
pub fn score_all(entries: &[IndexEntry], query: &[f32], metric: VectorMetric) -> Vec<(String, f32)> {
    let mut scored: Vec<(String, f32)> = entries
        .iter()
        .map(|e| (e.id.clone(), score(metric, &e.vector, query)))
        .collect();
    order_scored(&mut scored, metric);
    scored
}

/// The index primitive contract (FR-040/FR-042). A missing/unsuitable index
/// degrades to the exact [`crate::index::plain::PlainIndex`] path.
pub trait VectorIndex: Send + Sync {
    /// The primitive kind.
    fn kind(&self) -> IndexKind;
    /// The metric this index was built for.
    fn metric(&self) -> VectorMetric;
    /// Number of indexed entries.
    fn len(&self) -> usize;
    /// Whether the index is empty.
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
    /// Top-`k` `(id, score)` best-first under the metric.
    fn search(&self, query: &[f32], k: usize) -> Vec<(String, f32)>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn order_scored_is_metric_native_then_id_deterministic() {
        let mut larger = vec![
            ("b".to_string(), 0.5),
            ("a".to_string(), 0.5),
            ("c".to_string(), 0.9),
        ];
        order_scored(&mut larger, VectorMetric::Cosine);
        assert_eq!(
            larger.iter().map(|(id, _)| id.as_str()).collect::<Vec<_>>(),
            vec!["c", "a", "b"]
        );

        let mut smaller = vec![("b".to_string(), 2.0), ("a".to_string(), 1.0)];
        order_scored(&mut smaller, VectorMetric::Euclid);
        assert_eq!(
            smaller.iter().map(|(id, _)| id.as_str()).collect::<Vec<_>>(),
            vec!["a", "b"]
        );
    }
}
