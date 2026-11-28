//! Brute-force exact index — `exact=true`, `full_scan_threshold`, ground truth (020 T035).

use crate::index::{score_all, IndexEntry, VectorIndex};
use crate::model::named_vector::IndexKind;
use spacestorage_types::VectorMetric;

/// Brute-force top-`k` `(id, score)` for `query`, best-first under `metric`
/// (FR-040). This is the exact path for `exact=true`, the `full_scan_threshold`
/// fallback, and the in-repo ground truth (FR-151).
pub fn brute_force_topk(
    entries: &[IndexEntry],
    query: &[f32],
    metric: VectorMetric,
    k: usize,
) -> Vec<(String, f32)> {
    let mut scored = score_all(entries, query, metric);
    scored.truncate(k);
    scored
}

/// The exact index: always correct, never approximate (FR-040).
#[derive(Debug, Clone)]
pub struct PlainIndex {
    entries: Vec<IndexEntry>,
    metric: VectorMetric,
}

impl PlainIndex {
    pub fn build(entries: Vec<IndexEntry>, metric: VectorMetric) -> Self {
        Self { entries, metric }
    }
}

impl VectorIndex for PlainIndex {
    fn kind(&self) -> IndexKind {
        IndexKind::Plain
    }

    fn metric(&self) -> VectorMetric {
        self.metric
    }

    fn len(&self) -> usize {
        self.entries.len()
    }

    fn search(&self, query: &[f32], k: usize) -> Vec<(String, f32)> {
        brute_force_topk(&self.entries, query, self.metric, k)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entries() -> Vec<IndexEntry> {
        vec![
            IndexEntry { id: "a".into(), vector: vec![1.0, 0.0] },
            IndexEntry { id: "b".into(), vector: vec![0.9, 0.1] },
            IndexEntry { id: "c".into(), vector: vec![0.0, 1.0] },
        ]
    }

    #[test]
    fn brute_force_is_exact_and_metric_ordered() {
        let top = brute_force_topk(&entries(), &[1.0, 0.0], VectorMetric::Cosine, 2);
        assert_eq!(top[0].0, "a");
        assert_eq!(top[1].0, "b");
    }

    #[test]
    fn plain_index_implements_the_trait() {
        let idx = PlainIndex::build(entries(), VectorMetric::Euclid);
        assert_eq!(idx.kind(), IndexKind::Plain);
        assert_eq!(idx.len(), 3);
        assert_eq!(idx.search(&[1.0, 0.0], 1)[0].0, "a");
    }
}
