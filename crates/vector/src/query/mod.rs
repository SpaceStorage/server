//! Nearest/scroll/count/retrieve/facet + Query API compositions (020 T038/T039,
//! Phase 9). Every Query API operation is a thin composition over the core
//! scoring/filter paths — no parallel search engine.

pub mod batch;
pub mod count;
pub mod facet;
pub mod fusion;
pub mod grouped;
pub mod matrix;
pub mod mmr;
pub mod multivector;
pub mod nearest;
pub mod recommend;
pub mod reshape;
pub mod retrieve;
pub mod scroll;
pub mod text;

pub use batch::{QueryBatchOutcome, QueryOp, QueryOpOutcome, QueryValue};
pub use fusion::{dbsf, fuse, rrf, Fusion, HybridRequest, RankList, RRF_K};
pub use grouped::{grouped, Group, GroupedRequest};
pub use matrix::{search_matrix, MatrixRequest, MatrixResult};
pub use mmr::{feedback, mmr, FeedbackRequest, MmrRequest};
pub use nearest::{
    FilterStrategy, ReadConsistency, ScoredPoint, SearchControls, SearchRequest, SearchResult,
};
pub use recommend::{
    context, discover, recommend, ContextRequest, DiscoverRequest, RecommendRequest,
    RecommendResult, RecommendStrategy,
};
pub use reshape::{
    formula, order_by, sample, Direction, Formula, FormulaRequest, FormulaResult, FormulaTerm,
    OrderByRequest, SampleRequest,
};
pub use text::{bm25_hits, bm25_scores, text_search, TextHit, TextQuery, TextRequest};

use crate::error::VectorError;
use crate::model::point::Point;
use spacestorage_types::VectorMetric;
use std::collections::{BTreeMap, BTreeSet};

/// A read-only projection of a collection gathered under the engine lock for a
/// Query API composition (FR-071–FR-075). Owned, so no lock is held while the
/// scoring runs.
#[derive(Debug, Clone, Default)]
pub struct QueryView {
    /// Every live point, in store order.
    pub points: Vec<Point>,
    /// `vector_name → metric` for the collection's declared named vectors.
    pub metrics: BTreeMap<String, VectorMetric>,
    /// The fields carrying a `fulltext_bm25` payload index (FR-074).
    pub fulltext_fields: BTreeSet<String>,
}

impl QueryView {
    /// The metric of a declared named vector, or a named refusal (FR-071).
    pub fn metric(&self, vector_name: &str) -> Result<VectorMetric, VectorError> {
        self.metrics
            .get(vector_name)
            .copied()
            .ok_or_else(|| VectorError::UnknownVector {
                name: vector_name.to_string(),
                declared: self.metrics.keys().cloned().collect(),
            })
    }

    /// Whether `field` carries a full-text (`fulltext_bm25`) index (FR-074).
    pub fn has_fulltext(&self, field: &str) -> bool {
        self.fulltext_fields.contains(field)
    }
}
