//! `db_hnsw_*` series, per-collection counters, recall gate (020 T146–T148).
//!
//! The declared `db_hnsw_*` names are **already frozen** in
//! `crates/observability/src/catalog.rs` (`008` FR-013); this module only
//! *emits* them with the `008` label set and adds per-collection series
//! (FR-140/FR-141). Emission is a per-[`VectorEngine`] registry the engine
//! records into during a search workload; [`VectorObservability::snapshot`]
//! returns every series so a scrape can assert that no declared series is
//! silent (SC-004).
//!
//! The recall/quality gate ([`run_recall_gate`]) compares the ANN path to the
//! exact (brute-force) path at defined `ef` values and **fails with the
//! measured recall** when the threshold is not met (FR-142; SC-005) — it never
//! passes unmeasured and never only logs.

use crate::error::VectorError;
use crate::query::nearest::SearchRequest;
use crate::VectorEngine;
use spacestorage_observability::{help_for, LabelSet, Registry, SeriesSnapshot, DURATION_BUCKETS};
use std::sync::Arc;

/// The `003` type name every per-collection vector series is labelled with
/// (FR-141 / `003` FR-044).
pub const VECTOR_COLLECTION_TYPE: &str = "vector_collection";
/// The `003` level of the vector collection container (L2 abstraction).
pub const VECTOR_COLLECTION_LEVEL: &str = "L2";

/// Declared `db_hnsw_*` series (names frozen in the observability catalog).
pub const DB_HNSW_NODES: &str = "db_hnsw_nodes";
pub const DB_HNSW_EDGES: &str = "db_hnsw_edges";
pub const DB_HNSW_SEARCH_DURATION: &str = "db_hnsw_search_duration_seconds";
pub const DB_HNSW_SEARCH_EF: &str = "db_hnsw_search_ef";

/// Every declared ANN series that MUST emit during a search workload (SC-004).
pub const DECLARED_HNSW_SERIES: &[&str] = &[
    DB_HNSW_NODES,
    DB_HNSW_EDGES,
    DB_HNSW_SEARCH_DURATION,
    DB_HNSW_SEARCH_EF,
];

/// Per-collection access count (FR-141).
pub const VECTOR_ACCESS_TOTAL: &str = "spacestorage_vector_access_total";
/// Per-collection hit count (results returned).
pub const VECTOR_HITS_TOTAL: &str = "spacestorage_vector_hits_total";
/// Per-collection miss count (searches returning no result).
pub const VECTOR_MISSES_TOTAL: &str = "spacestorage_vector_misses_total";
/// Per-collection operation duration histogram (FR-141).
pub const VECTOR_OPERATION_DURATION: &str = "spacestorage_vector_operation_duration_seconds";
/// Optimizer: data segments pending a merge (FR-094/FR-141).
pub const VECTOR_SEGMENTS: &str = "spacestorage_vector_segments";
/// Optimizer: points covered by the built index.
pub const VECTOR_INDEXED_POINTS: &str = "spacestorage_vector_indexed_points";
/// Optimizer: tombstones pending a vacuum.
pub const VECTOR_DELETED_POINTS: &str = "spacestorage_vector_deleted_points";

const HELP_ACCESS: &str = "Vector collection accesses, per type/namespace/collection.";
const HELP_HITS: &str = "Vector collection search hits (results returned).";
const HELP_MISSES: &str = "Vector collection search misses (searches returning nothing).";
const HELP_OP_DURATION: &str = "Vector collection operation duration.";
const HELP_SEGMENTS: &str = "Vector collection data segments pending a merge.";
const HELP_INDEXED: &str = "Vector collection points covered by the built index.";
const HELP_DELETED: &str = "Vector collection tombstones pending a vacuum.";

/// The `008` label set every per-collection vector series carries: the type
/// name, level, namespace, and collection (`003` FR-044).
pub fn collection_labels(namespace: &str, collection: &str) -> LabelSet {
    let mut labels = LabelSet::new();
    // All values are known by construction; a failure here would be a bug.
    let _ = labels.insert("type", VECTOR_COLLECTION_TYPE);
    let _ = labels.insert("level", VECTOR_COLLECTION_LEVEL);
    let _ = labels.insert("namespace", namespace);
    let _ = labels.insert("collection", collection);
    labels
}

/// The per-engine vector observability registry.
///
/// It is `Arc`-shared by every clone of a [`VectorEngine`], so a search on any
/// clone contributes to the same series.
#[derive(Debug, Clone)]
pub struct VectorObservability {
    registry: Arc<Registry>,
}

impl Default for VectorObservability {
    fn default() -> Self {
        Self::new()
    }
}

impl VectorObservability {
    /// A fresh, empty observability registry.
    pub fn new() -> Self {
        Self {
            registry: Arc::new(Registry::new()),
        }
    }

    /// The underlying `008` registry (for embedding into a node scrape).
    pub fn registry(&self) -> &Arc<Registry> {
        &self.registry
    }

    /// Every emitted series, for scraping.
    pub fn snapshot(&self) -> Vec<SeriesSnapshot> {
        self.registry.snapshot()
    }

    /// Record one search: access, hits/misses, operation and HNSW durations,
    /// and the HNSW graph/`ef` gauges (FR-140/FR-141).
    #[allow(clippy::too_many_arguments)]
    pub fn record_search(
        &self,
        namespace: &str,
        collection: &str,
        nodes: u64,
        edges: u64,
        ef: u64,
        duration_seconds: f64,
        hits: u64,
        misses: u64,
    ) {
        let labels = collection_labels(namespace, collection);
        self.registry
            .inc(VECTOR_ACCESS_TOTAL, labels.clone(), HELP_ACCESS, 1);
        self.registry
            .inc(VECTOR_HITS_TOTAL, labels.clone(), HELP_HITS, hits);
        self.registry
            .inc(VECTOR_MISSES_TOTAL, labels.clone(), HELP_MISSES, misses);
        self.registry.observe(
            VECTOR_OPERATION_DURATION,
            labels.clone(),
            HELP_OP_DURATION,
            DURATION_BUCKETS,
            duration_seconds,
        );
        // The declared `db_hnsw_*` series (names unchanged in the catalog).
        self.registry.set_gauge(
            DB_HNSW_NODES,
            labels.clone(),
            help_for(DB_HNSW_NODES),
            nodes as f64,
        );
        self.registry.set_gauge(
            DB_HNSW_EDGES,
            labels.clone(),
            help_for(DB_HNSW_EDGES),
            edges as f64,
        );
        self.registry.set_gauge(
            DB_HNSW_SEARCH_EF,
            labels.clone(),
            help_for(DB_HNSW_SEARCH_EF),
            ef as f64,
        );
        self.registry.observe(
            DB_HNSW_SEARCH_DURATION,
            labels,
            help_for(DB_HNSW_SEARCH_DURATION),
            DURATION_BUCKETS,
            duration_seconds,
        );
    }

    /// Publish the optimizer's per-collection segment/indexed/deleted counts
    /// (FR-094/FR-141).
    pub fn publish_optimizer(
        &self,
        namespace: &str,
        collection: &str,
        segments: usize,
        indexed_points: usize,
        deleted_points: usize,
    ) {
        let labels = collection_labels(namespace, collection);
        self.registry.set_gauge(
            VECTOR_SEGMENTS,
            labels.clone(),
            HELP_SEGMENTS,
            segments as f64,
        );
        self.registry.set_gauge(
            VECTOR_INDEXED_POINTS,
            labels.clone(),
            HELP_INDEXED,
            indexed_points as f64,
        );
        self.registry.set_gauge(
            VECTOR_DELETED_POINTS,
            labels,
            HELP_DELETED,
            deleted_points as f64,
        );
    }
}

/// One gated `ef`'s measured recall (FR-142; SC-005).
#[derive(Debug, Clone, PartialEq)]
pub struct RecallGateReport {
    /// The search-time beam width the gate was run at.
    pub ef: u32,
    /// The `k` recall was measured at.
    pub k: usize,
    /// The number of queries averaged.
    pub queries: usize,
    /// The measured mean recall@k.
    pub recall: f64,
}

/// A measured recall below the gate threshold (FR-142; SC-005). The measured
/// value is carried so the failure is never a silent or unmeasured pass.
#[derive(Debug, Clone, PartialEq)]
pub struct RecallGateFailure {
    /// The `ef` the gate failed at.
    pub ef: u32,
    /// The `k` recall was measured at.
    pub k: usize,
    /// The measured mean recall@k.
    pub recall: f64,
    /// The required threshold.
    pub threshold: f64,
}

impl std::fmt::Display for RecallGateFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "recall gate failed at ef={}: measured recall@{} = {:.4} < threshold {:.4}",
            self.ef, self.k, self.recall, self.threshold
        )
    }
}

impl std::error::Error for RecallGateFailure {}

/// A recall-gate run error: either the engine refused a search, or the measured
/// recall fell below the threshold.
#[derive(Debug)]
pub enum RecallGateError {
    /// The engine refused one of the gate's searches.
    Query { ef: u32, source: VectorError },
    /// The measured recall fell below the threshold (SC-005).
    BelowThreshold(RecallGateFailure),
}

impl RecallGateError {
    /// The measured recall, when the failure is a below-threshold one.
    pub fn measured_recall(&self) -> Option<f64> {
        match self {
            Self::BelowThreshold(failure) => Some(failure.recall),
            Self::Query { .. } => None,
        }
    }

    /// The below-threshold failure, when this is one.
    pub fn failure(&self) -> Option<&RecallGateFailure> {
        match self {
            Self::BelowThreshold(failure) => Some(failure),
            Self::Query { .. } => None,
        }
    }
}

impl std::fmt::Display for RecallGateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Query { ef, source } => {
                write!(f, "recall gate search failed at ef={ef}: {source}")
            }
            Self::BelowThreshold(failure) => write!(f, "{failure}"),
        }
    }
}

impl std::error::Error for RecallGateError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Query { source, .. } => Some(source),
            Self::BelowThreshold(_) => None,
        }
    }
}

/// `recall@k` of an ANN result list against the exact (ground-truth) list:
/// the fraction of the exact top-`k` that the ANN top-`k` recovered.
pub fn recall_at_k(ann: &[String], exact: &[String], k: usize) -> f64 {
    let relevant = k.min(exact.len());
    if relevant == 0 {
        // Nothing to recover — vacuously perfect, never a fabricated 0.
        return 1.0;
    }
    let retrieved: std::collections::BTreeSet<&str> = ann.iter().take(k).map(|s| s.as_str()).collect();
    let recovered = exact
        .iter()
        .take(k)
        .filter(|id| retrieved.contains(id.as_str()))
        .count();
    recovered as f64 / relevant as f64
}

/// Run the recall/quality gate across `efs`, comparing the ANN path to the exact
/// path at `k` for each query (FR-142; SC-005).
///
/// Each `ef` is measured independently (the mean recall@k over `queries`); the
/// first `ef` whose measured recall is below `threshold` fails the whole gate
/// with that measured value. A gate that cannot be measured does not pass.
#[allow(clippy::too_many_arguments)]
pub async fn run_recall_gate(
    engine: &VectorEngine,
    namespace: &str,
    collection: &str,
    vector_name: &str,
    queries: &[Vec<f32>],
    k: usize,
    efs: &[u32],
    threshold: f64,
) -> Result<Vec<RecallGateReport>, RecallGateError> {
    let k = k.max(1);
    let mut reports = Vec::with_capacity(efs.len());
    for &ef in efs {
        let mut sum = 0.0f64;
        let mut measured = 0usize;
        for query in queries {
            let mut ann_req = SearchRequest::nearest(vector_name, query.clone(), k);
            ann_req.hnsw_ef = Some(ef);
            let ann = engine
                .search(namespace, collection, ann_req)
                .await
                .map_err(|source| RecallGateError::Query { ef, source })?;
            let mut exact_req = SearchRequest::nearest(vector_name, query.clone(), k);
            exact_req.exact = true;
            let exact = engine
                .search(namespace, collection, exact_req)
                .await
                .map_err(|source| RecallGateError::Query { ef, source })?;
            let ann_ids: Vec<String> = ann.results.into_iter().map(|r| r.id).collect();
            let exact_ids: Vec<String> = exact.results.into_iter().map(|r| r.id).collect();
            sum += recall_at_k(&ann_ids, &exact_ids, k);
            measured += 1;
        }
        // No query means nothing was measured: fail rather than pass unmeasured.
        let recall = if measured == 0 { 0.0 } else { sum / measured as f64 };
        if measured == 0 || recall < threshold {
            return Err(RecallGateError::BelowThreshold(RecallGateFailure {
                ef,
                k,
                recall,
                threshold,
            }));
        }
        reports.push(RecallGateReport {
            ef,
            k,
            queries: measured,
            recall,
        });
    }
    Ok(reports)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recall_at_k_counts_recovered_exact_ids() {
        let ann = vec!["a".to_string(), "b".to_string(), "x".to_string()];
        let exact = vec!["a".to_string(), "b".to_string(), "c".to_string()];
        assert_eq!(recall_at_k(&ann, &exact, 3), 2.0 / 3.0);
        assert_eq!(recall_at_k(&ann, &exact, 2), 1.0);
        // Fewer exact results than k uses the smaller denominator.
        assert_eq!(recall_at_k(&ann, &exact[..1], 3), 1.0);
        // An empty truth set is vacuously perfect.
        assert_eq!(recall_at_k(&ann, &[], 3), 1.0);
    }

    #[test]
    fn below_threshold_failure_carries_the_measured_recall() {
        let failure = RecallGateFailure {
            ef: 64,
            k: 10,
            recall: 0.9,
            threshold: 0.95,
        };
        let err = RecallGateError::BelowThreshold(failure);
        assert_eq!(err.measured_recall(), Some(0.9));
        assert!(err.to_string().contains("0.9000"));
        assert!(err.failure().is_some());
    }

    #[test]
    fn collection_labels_carry_type_level_namespace_collection() {
        let labels = collection_labels("acme", "embeddings");
        assert_eq!(labels.get("type"), Some("vector_collection"));
        assert_eq!(labels.get("level"), Some("L2"));
        assert_eq!(labels.get("namespace"), Some("acme"));
        assert_eq!(labels.get("collection"), Some("embeddings"));
    }
}
