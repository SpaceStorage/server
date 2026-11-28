//! Sparse inverted index + IDF modifier (020 T090; FR-022/FR-043; research R10).
//!
//! A sparse vector is sorted `(index, value)` pairs. Duplicate indices are
//! **summed** per the documented rule; an empty sparse vector is refused naming
//! the vector. The index is an in-house **inverted index** — term (`u32` index)
//! → postings (point id + weight) — with an optional **IDF modifier**. Sparse
//! scoring is the sparse dot product, which is larger-better for every declared
//! dense metric (a sparse vector has no metric-native order of its own).

use crate::error::VectorError;
use crate::index::order_scored;
use crate::model::named_vector::IndexKind;
use crate::index::VectorIndex;
use spacestorage_types::VectorMetric;
use std::collections::{BTreeMap, HashMap};

/// A sparse vector: sorted `(index, value)` pairs with duplicate indices summed
/// (FR-022).
#[derive(Debug, Clone, PartialEq)]
pub struct SparseVector {
    pairs: Vec<(u32, f32)>,
}

impl SparseVector {
    /// Build from raw `(index, value)` pairs: indices are sorted ascending and
    /// duplicate indices summed. An empty result is refused naming the vector
    /// (FR-022).
    pub fn new(
        vector_name: &str,
        pairs: impl IntoIterator<Item = (u32, f32)>,
    ) -> Result<Self, VectorError> {
        let mut map: BTreeMap<u32, f32> = BTreeMap::new();
        for (index, value) in pairs {
            *map.entry(index).or_insert(0.0) += value;
        }
        if map.is_empty() {
            return Err(VectorError::EmptyVector {
                vector_name: vector_name.to_string(),
            });
        }
        Ok(Self {
            pairs: map.into_iter().collect(),
        })
    }

    /// Build from a dense slice: the non-zero positions become the sparse pairs.
    /// An all-zero slice has no non-zero term and is refused (FR-022).
    pub fn from_dense(vector_name: &str, dense: &[f32]) -> Result<Self, VectorError> {
        Self::new(
            vector_name,
            dense
                .iter()
                .enumerate()
                .filter(|(_, v)| **v != 0.0)
                .map(|(i, v)| (i as u32, *v)),
        )
    }

    /// The sorted, de-duplicated `(index, value)` pairs.
    pub fn pairs(&self) -> &[(u32, f32)] {
        &self.pairs
    }

    /// Number of non-zero terms.
    pub fn len(&self) -> usize {
        self.pairs.len()
    }

    /// Whether the vector has no terms (never true for a constructed vector).
    pub fn is_empty(&self) -> bool {
        self.pairs.is_empty()
    }

    /// Sparse dot product over the shared indices (larger is better). The pairs
    /// are sorted, so this is a merge join (FR-022).
    pub fn dot(&self, other: &SparseVector) -> f32 {
        let (mut i, mut j, mut acc) = (0usize, 0usize, 0.0f32);
        while i < self.pairs.len() && j < other.pairs.len() {
            let (a, b) = (self.pairs[i].0, other.pairs[j].0);
            match a.cmp(&b) {
                std::cmp::Ordering::Equal => {
                    acc += self.pairs[i].1 * other.pairs[j].1;
                    i += 1;
                    j += 1;
                }
                std::cmp::Ordering::Less => i += 1,
                std::cmp::Ordering::Greater => j += 1,
            }
        }
        acc
    }
}

/// One posting: a point id and its weight for a term (FR-043).
#[derive(Debug, Clone, PartialEq)]
pub struct Posting {
    pub id: String,
    pub weight: f32,
}

/// An in-house sparse inverted index: term (`u32` index) → postings, with an
/// optional IDF modifier (FR-043; R10). Search accumulates a dot-product score
/// over the query's terms.
#[derive(Debug, Clone, Default)]
pub struct SparseInvertedIndex {
    terms: BTreeMap<u32, Vec<Posting>>,
    idf: BTreeMap<u32, f32>,
    use_idf: bool,
    doc_count: usize,
}

impl SparseInvertedIndex {
    /// Build the inverted index from `(id, SparseVector)` documents.
    pub fn build(docs: &[(String, SparseVector)], use_idf: bool) -> Self {
        let mut terms: BTreeMap<u32, Vec<Posting>> = BTreeMap::new();
        for (id, vector) in docs {
            for (term, weight) in vector.pairs() {
                terms.entry(*term).or_default().push(Posting {
                    id: id.clone(),
                    weight: *weight,
                });
            }
        }
        let doc_count = docs.len();
        let mut idf = BTreeMap::new();
        if use_idf {
            let n = doc_count as f32;
            for (term, postings) in &terms {
                let df = postings.len() as f32;
                // Smoothed inverse document frequency, always >= 0.
                idf.insert(*term, (1.0 + n / (1.0 + df)).ln());
            }
        }
        Self {
            terms,
            idf,
            use_idf,
            doc_count,
        }
    }

    /// Build from dense entries: non-zero positions are the terms. An all-zero
    /// entry contributes no terms (and no posting).
    pub fn from_dense(entries: &[crate::index::IndexEntry], use_idf: bool) -> Self {
        let docs: Vec<(String, SparseVector)> = entries
            .iter()
            .filter_map(|e| {
                SparseVector::from_dense(&e.id, &e.vector)
                    .ok()
                    .map(|v| (e.id.clone(), v))
            })
            .collect();
        Self::build(&docs, use_idf)
    }

    /// Number of documents indexed.
    pub fn len(&self) -> usize {
        self.doc_count
    }

    /// Whether the index holds no documents.
    pub fn is_empty(&self) -> bool {
        self.doc_count == 0
    }

    /// Number of distinct terms.
    pub fn term_count(&self) -> usize {
        self.terms.len()
    }

    /// Whether the IDF modifier is active.
    pub fn uses_idf(&self) -> bool {
        self.use_idf
    }

    /// The IDF weight of a term: `1.0` when the modifier is off, `0.0` when the
    /// term is unknown, else the smoothed `ln(1 + N/(1+df))`.
    pub fn idf(&self, term: u32) -> f32 {
        if !self.use_idf {
            return 1.0;
        }
        self.idf.get(&term).copied().unwrap_or(0.0)
    }

    /// Top-`k` `(id, score)` best-first by accumulated dot product, tie-broken by
    /// id ascending.
    pub fn search(&self, query: &SparseVector, k: usize) -> Vec<(String, f32)> {
        let mut acc: HashMap<&str, f32> = HashMap::new();
        for (term, query_weight) in query.pairs() {
            let Some(postings) = self.terms.get(term) else {
                continue;
            };
            let factor = if self.use_idf {
                self.idf.get(term).copied().unwrap_or(0.0)
            } else {
                1.0
            };
            let weighted_query = query_weight * factor;
            for posting in postings {
                *acc.entry(posting.id.as_str()).or_insert(0.0) +=
                    weighted_query * posting.weight;
            }
        }
        let mut scored: Vec<(String, f32)> = acc
            .into_iter()
            .map(|(id, score)| (id.to_string(), score))
            .collect();
        // Sparse scoring is larger-better; `order_scored(Dot)` gives that with a
        // deterministic id tie-break.
        order_scored(&mut scored, VectorMetric::Dot);
        scored.truncate(k);
        scored
    }
}

/// The sparse index is searchable through the shared [`VectorIndex`] trait only
/// when a dense query is projected onto its terms; the primitive's own
/// [`SparseInvertedIndex::search`] is the canonical entry point.
impl SparseIndex {
    /// Project a dense query onto the sparse terms and search.
    pub fn search_dense(&self, query: &[f32], k: usize) -> Vec<(String, f32)> {
        match SparseVector::from_dense("query", query) {
            Ok(q) => self.index.search(&q, k),
            Err(_) => Vec::new(),
        }
    }
}

/// A `VectorIndex` adapter over [`SparseInvertedIndex`] so the engine can treat
/// the sparse primitive like any other index.
#[derive(Debug, Clone)]
pub struct SparseIndex {
    index: SparseInvertedIndex,
    metric: VectorMetric,
    len: usize,
}

impl SparseIndex {
    /// Build the sparse primitive from dense entries (non-zero positions are
    /// terms), preserving the declared metric only for reporting.
    pub fn build(entries: &[crate::index::IndexEntry], metric: VectorMetric, use_idf: bool) -> Self {
        Self {
            index: SparseInvertedIndex::from_dense(entries, use_idf),
            metric,
            len: entries.len(),
        }
    }

    /// The underlying inverted index.
    pub fn inverted(&self) -> &SparseInvertedIndex {
        &self.index
    }
}

impl VectorIndex for SparseIndex {
    fn kind(&self) -> IndexKind {
        IndexKind::Sparse
    }

    fn metric(&self) -> VectorMetric {
        self.metric
    }

    fn len(&self) -> usize {
        self.len
    }

    fn search(&self, query: &[f32], k: usize) -> Vec<(String, f32)> {
        self.search_dense(query, k)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn docs() -> Vec<(String, SparseVector)> {
        vec![
            ("a".to_string(), SparseVector::new("a", vec![(0u32, 1.0f32), (3, 0.5)]).unwrap()),
            ("b".to_string(), SparseVector::new("b", vec![(0, 0.2), (1, 2.0)]).unwrap()),
            ("c".to_string(), SparseVector::new("c", vec![(2, 3.0), (3, 3.0)]).unwrap()),
            ("d".to_string(), SparseVector::new("d", vec![(0, 0.9), (5, 1.0)]).unwrap()),
        ]
    }

    /// T085 (FR-022): pairs are sorted, duplicate indices summed, empty refused.
    #[test]
    fn pairs_are_sorted_deduped_and_empty_is_refused() {
        let v = SparseVector::new("v", vec![(5u32, 1.0f32), (1, 2.0), (5, 0.5), (1, 0.5)]).unwrap();
        assert_eq!(v.pairs(), &[(1, 2.5), (5, 1.5)]);
        assert_eq!(v.len(), 2);
        let err = SparseVector::new("v", Vec::<(u32, f32)>::new()).unwrap_err();
        assert!(matches!(err, VectorError::EmptyVector { .. }), "{err:?}");
        assert_eq!(err.code(), "vector_empty");
    }

    /// T085 (FR-043): the inverted index matches a brute-force sparse dot product.
    #[test]
    fn inverted_index_matches_brute_force_dot_product() {
        let docs = docs();
        let index = SparseInvertedIndex::build(&docs, false);
        assert_eq!(index.len(), 4);
        assert_eq!(index.term_count(), 5);
        assert_eq!(index.idf(0), 1.0);

        let query = SparseVector::new("q", vec![(0u32, 1.0f32), (3, 1.0)]).unwrap();
        let got: Vec<String> = index.search(&query, 4).into_iter().map(|(id, _)| id).collect();

        let mut truth: Vec<(String, f32)> = docs
            .iter()
            .map(|(id, v)| (id.clone(), v.dot(&query)))
            .collect();
        truth.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap().then_with(|| a.0.cmp(&b.0)));
        let truth: Vec<String> = truth.into_iter().map(|(id, _)| id).collect();
        assert_eq!(got, truth);
    }

    /// T085 (FR-022; R10): the IDF modifier reweights by rarity and never
    /// removes a matched document.
    #[test]
    fn idf_modifier_reweights_rare_terms() {
        let docs = docs();
        let plain = SparseInvertedIndex::build(&docs, false);
        let idf = SparseInvertedIndex::build(&docs, true);
        assert!(idf.uses_idf());
        // Term 0 appears in 3 docs → df=3; term 5 in 1 doc → df=1; the rarer term
        // carries the larger IDF weight.
        assert!(idf.idf(5) > idf.idf(0), "rare term must weigh more");
        assert!(idf.idf(5) > 0.0);
        // An unknown term has no weight under IDF.
        assert_eq!(idf.idf(999), 0.0);

        // The doc set is unchanged; only the ordering can move.
        let query = SparseVector::new("q", vec![(0u32, 1.0f32)]).unwrap();
        let mut plain_ids: Vec<String> = plain.search(&query, 10).into_iter().map(|(i, _)| i).collect();
        let mut idf_ids: Vec<String> = idf.search(&query, 10).into_iter().map(|(i, _)| i).collect();
        plain_ids.sort();
        idf_ids.sort();
        assert_eq!(plain_ids, idf_ids);
    }

    /// T085 (FR-043): the `VectorIndex` adapter is searchable from a dense query.
    #[test]
    fn sparse_index_adapter_searches_dense_queries() {
        let entries: Vec<crate::index::IndexEntry> = (0..6)
            .map(|i| crate::index::IndexEntry {
                id: format!("p{i}"),
                vector: vec![if i % 2 == 0 { 1.0 } else { 0.0 }, if i == 3 { 2.0 } else { 0.0 }],
            })
            .collect();
        let index = SparseIndex::build(&entries, VectorMetric::Dot, false);
        assert_eq!(index.kind(), IndexKind::Sparse);
        assert_eq!(index.len(), 6);
        let top = index.search(&[1.0, 0.0], 2);
        assert!(!top.is_empty());
    }
}
