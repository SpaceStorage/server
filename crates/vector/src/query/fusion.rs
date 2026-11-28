//! Hybrid fusion — RRF and DBSF (020 T120; FR-072).
//!
//! Fusion operates over **rank lists** built from the same core scoring paths
//! (per-vector nearest lists and the BM25 text list). The documented formulas:
//!
//! - **RRF**: `score(d) = Σ_i 1 / (k + rank_i(d))`, `rank` 1-based, `k` the
//!   smoothing constant (default [`RRF_K`]). A better rank strictly increases the
//!   contribution, so the fused order is monotone in rank.
//! - **DBSF**: distribution-based score fusion — each list's scores are min-max
//!   normalised to `[0, 1]` (a degenerate list scores every entry `0.5`) and the
//!   normalised scores are summed across lists.
//!
//! No parallel search engine: a [`RankList`] is just an already-ranked `(id,
//! score)` sequence produced by the core path.

use crate::error::VectorError;
use crate::query::text::TextQuery;
use crate::query::QueryView;
use std::collections::BTreeMap;

/// The fusion algorithm (FR-072).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fusion {
    /// Reciprocal-rank fusion.
    Rrf,
    /// Distribution-based score fusion.
    Dbsf,
}

impl Fusion {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Rrf => "rrf",
            Self::Dbsf => "dbsf",
        }
    }

    /// Parse a canonical name or alias (FR-072).
    pub fn parse(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "rrf" | "reciprocal_rank_fusion" => Some(Self::Rrf),
            "dbsf" | "distribution_based_score_fusion" => Some(Self::Dbsf),
            _ => None,
        }
    }
}

/// The RRF smoothing constant `k` (FR-072).
pub const RRF_K: f32 = 60.0;

/// One ranked list produced by a scoring path (a vector's nearest list or a BM25
/// list). `source` records which path produced it.
#[derive(Debug, Clone, PartialEq)]
pub struct RankList {
    pub source: String,
    pub hits: Vec<(String, f32)>,
}

impl RankList {
    pub fn new(source: &str, hits: Vec<(String, f32)>) -> Self {
        Self {
            source: source.to_string(),
            hits,
        }
    }
}

/// Order a fused score map descending, tie-broken by id for determinism.
fn ordered(scores: BTreeMap<String, f32>) -> Vec<(String, f32)> {
    let mut out: Vec<(String, f32)> = scores.into_iter().collect();
    out.sort_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.0.cmp(&b.0))
    });
    out
}

/// Reciprocal-rank fusion: `Σ 1/(k + rank_i)`, `rank` 1-based (FR-072).
pub fn rrf(lists: &[RankList], k: f32) -> Vec<(String, f32)> {
    let mut scores: BTreeMap<String, f32> = BTreeMap::new();
    for list in lists {
        for (rank, (id, _)) in list.hits.iter().enumerate() {
            *scores.entry(id.clone()).or_insert(0.0) += 1.0 / (k + (rank as f32 + 1.0));
        }
    }
    ordered(scores)
}

/// Distribution-based score fusion: min-max normalise each list to `[0, 1]`
/// (degenerate → `0.5`) and sum across lists (FR-072).
pub fn dbsf(lists: &[RankList]) -> Vec<(String, f32)> {
    let mut scores: BTreeMap<String, f32> = BTreeMap::new();
    for list in lists {
        let scores_in_list: Vec<f32> = list.hits.iter().map(|(_, s)| *s).collect();
        let min = scores_in_list.iter().copied().fold(f32::INFINITY, f32::min);
        let max = scores_in_list.iter().copied().fold(f32::NEG_INFINITY, f32::max);
        for (id, score) in &list.hits {
            let norm = if !min.is_finite() || max == min {
                0.5
            } else {
                (*score - min) / (max - min)
            };
            *scores.entry(id.clone()).or_insert(0.0) += norm;
        }
    }
    ordered(scores)
}

/// Fuse rank lists with the chosen algorithm (FR-072).
pub fn fuse(lists: &[RankList], fusion: Fusion) -> Vec<(String, f32)> {
    match fusion {
        Fusion::Rrf => rrf(lists, RRF_K),
        Fusion::Dbsf => dbsf(lists),
    }
}

/// A hybrid request: one or more per-vector nearest lists and/or a BM25 list,
/// fused with RRF or DBSF (FR-072).
#[derive(Debug, Clone, PartialEq)]
pub struct HybridRequest {
    /// `(vector_name, query_vector)` pairs producing per-vector rank lists.
    pub vectors: Vec<(String, Vec<f32>)>,
    /// An optional text/BM25 rank list.
    pub text: Option<TextQuery>,
    pub fusion: Fusion,
    pub limit: usize,
    pub with_payload: bool,
}

impl HybridRequest {
    pub fn new(fusion: Fusion, limit: usize) -> Self {
        Self {
            vectors: Vec::new(),
            text: None,
            fusion,
            limit,
            with_payload: true,
        }
    }

    pub fn with_vector(mut self, vector_name: &str, query: Vec<f32>) -> Self {
        self.vectors.push((vector_name.to_string(), query));
        self
    }

    pub fn with_text(mut self, field: &str, query: &str) -> Self {
        self.text = Some(TextQuery::new(field, query));
        self
    }
}

/// Build the rank lists a [`HybridRequest`] names: one nearest list per vector
/// (metric-native order, larger-better) and the BM25 text list. This is the thin
/// composition over the core scoring paths (FR-072/FR-074).
pub fn build_rank_lists(
    view: &QueryView,
    req: &HybridRequest,
) -> Result<Vec<RankList>, VectorError> {
    let mut lists = Vec::new();
    for (vector_name, query) in &req.vectors {
        let metric = view.metric(vector_name)?;
        let mut hits: Vec<(String, f32)> = view
            .points
            .iter()
            .filter_map(|p| {
                p.vectors
                    .get(vector_name)
                    .map(|v| (p.id.clone(), crate::metric::similarity(metric, v, query)))
            })
            .collect();
        hits.sort_by(|a, b| {
            b.1.partial_cmp(&a.1)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.0.cmp(&b.0))
        });
        lists.push(RankList::new(&format!("vector:{vector_name}"), hits));
    }
    if let Some(text) = &req.text {
        let hits = crate::query::text::bm25_hits(view, &text.field, &text.query)?;
        lists.push(RankList::new("text", hits));
    }
    if lists.is_empty() {
        return Err(VectorError::InvalidParameter {
            parameter: "hybrid",
            detail: "hybrid needs at least one vector or a text list".into(),
        });
    }
    Ok(lists)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// T120 (FR-072): RRF follows `Σ 1/(k + rank)` and is monotone in rank.
    #[test]
    fn rrf_follows_the_formula_and_is_monotone() {
        let l1 = RankList::new("a", vec![("x".into(), 0.9), ("y".into(), 0.8), ("z".into(), 0.7)]);
        let l2 = RankList::new("b", vec![("z".into(), 5.0), ("x".into(), 4.0)]);
        let fused = rrf(&[l1, l2], 60.0);
        let score = |id: &str| fused.iter().find(|(i, _)| i == id).unwrap().1;
        assert!((score("x") - (1.0 / 61.0 + 1.0 / 62.0)).abs() < 1e-6);
        assert!((score("z") - (1.0 / 63.0 + 1.0 / 61.0)).abs() < 1e-6);
        assert!(score("x") > score("z") && score("z") > score("y"));
        assert!(fused.windows(2).all(|w| w[0].1 >= w[1].1));
    }

    /// T120 (FR-072): DBSF min-max normalises per list and sums.
    #[test]
    fn dbsf_normalises_and_sums() {
        let l1 = RankList::new("a", vec![("x".into(), 0.9), ("y".into(), 0.8), ("z".into(), 0.7)]);
        let l2 = RankList::new("b", vec![("z".into(), 5.0), ("x".into(), 4.0)]);
        let fused = dbsf(&[l1, l2]);
        let score = |id: &str| fused.iter().find(|(i, _)| i == id).unwrap().1;
        assert!((score("x") - 1.0).abs() < 1e-6);
        assert!((score("y") - 0.5).abs() < 1e-6);
        assert!((score("z") - 1.0).abs() < 1e-6);
    }
}
