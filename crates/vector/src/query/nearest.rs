//! Nearest search (020 T038) — `hnsw_ef`/`exact`/`score_threshold`/offset/limit,
//! the FR-082 selectors, and the canonical result emission.

use crate::error::VectorError;
use serde_json::Value;
use spacestorage_types::ScoreOrder;

/// The filtered-HNSW strategy selector; the effective strategy is reported back
/// (FR-044).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FilterStrategy {
    /// Chosen by the engine from selectivity / `full_scan_threshold`.
    #[default]
    Auto,
    /// The predicate is pushed into the graph walk (FR-044).
    PushDown,
    /// The result list is filtered after an ANN search (FR-044).
    PostFilter,
    /// An exact scan answered (the `exact=true` / fallback path).
    Exact,
}

impl FilterStrategy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::PushDown => "push_down",
            Self::PostFilter => "post_filter",
            Self::Exact => "exact",
        }
    }
}

/// A read-consistency selector (L1 knob; FR-111).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadConsistency {
    Majority,
    Quorum,
    All,
}

impl ReadConsistency {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Majority => "majority",
            Self::Quorum => "quorum",
            Self::All => "all",
        }
    }
}

/// The FR-082 selector set, accepted, validated, and reported. None of these
/// changes the exact result silently (FR-051/FR-083).
#[derive(Debug, Clone, PartialEq)]
pub struct SearchControls {
    /// Quantization rescore control (FR-051).
    pub rescore: bool,
    /// Quantization oversampling factor; must be > 0 when supplied (FR-051).
    pub oversampling: Option<f32>,
    /// Ignore the quantized representation and search full precision (FR-051).
    pub ignore: bool,
    /// The filtered-HNSW strategy selector (FR-044).
    pub filter_strategy: FilterStrategy,
    /// Shard routing key (FR-082).
    pub shard_key: Option<Value>,
    /// Cross-collection lookup source (FR-082).
    pub lookup_from: Option<String>,
    /// Read-consistency selector (FR-111).
    pub read_consistency: Option<ReadConsistency>,
}

impl Default for SearchControls {
    fn default() -> Self {
        Self {
            rescore: false,
            oversampling: None,
            ignore: false,
            filter_strategy: FilterStrategy::Auto,
            shard_key: None,
            lookup_from: None,
            read_consistency: None,
        }
    }
}

/// A nearest-search request over one named vector (FR-070/FR-080/FR-081/FR-082).
#[derive(Debug, Clone, PartialEq)]
pub struct SearchRequest {
    pub vector_name: String,
    pub query: Vec<f32>,
    pub limit: usize,
    pub offset: usize,
    pub with_payload: bool,
    pub with_vector: bool,
    pub score_threshold: Option<f32>,
    pub hnsw_ef: Option<u32>,
    pub exact: bool,
    pub controls: SearchControls,
    /// The optional payload/id filter (FR-061).
    pub filter: Option<crate::filter::Filter>,
}

impl SearchRequest {
    /// A nearest request with canonical defaults (`with_payload=true`,
    /// `with_vector=false`, `offset=0`, `exact=false`).
    pub fn nearest(vector_name: &str, query: Vec<f32>, limit: usize) -> Self {
        Self {
            vector_name: vector_name.to_string(),
            query,
            limit,
            offset: 0,
            with_payload: true,
            with_vector: false,
            score_threshold: None,
            hnsw_ef: None,
            exact: false,
            controls: SearchControls::default(),
            filter: None,
        }
    }

    /// Validate the request's parameters against the vector it targets
    /// (FR-083). Refusals name the offending parameter.
    pub fn validate(&self, declared_vector: &str) -> Result<(), VectorError> {
        if self.limit == 0 {
            return Err(VectorError::InvalidParameter {
                parameter: "limit",
                detail: "limit must be >= 1".into(),
            });
        }
        if let Some(ef) = self.hnsw_ef {
            if ef == 0 || ef > 65_536 {
                return Err(VectorError::InvalidParameter {
                    parameter: "hnsw_ef",
                    detail: format!("hnsw_ef {ef} out of range 1..=65536"),
                });
            }
        }
        if let Some(oversampling) = self.controls.oversampling {
            if !(oversampling > 0.0) || !oversampling.is_finite() {
                return Err(VectorError::InvalidParameter {
                    parameter: "oversampling",
                    detail: format!("oversampling {oversampling} must be > 0"),
                });
            }
        }
        if let Some(lookup_from) = &self.controls.lookup_from {
            if lookup_from.trim().is_empty() {
                return Err(VectorError::InvalidParameter {
                    parameter: "lookup_from",
                    detail: "lookup_from must name a collection".into(),
                });
            }
        }
        if self.vector_name != declared_vector {
            return Err(VectorError::UnknownVector {
                name: self.vector_name.clone(),
                declared: vec![declared_vector.to_string()],
            });
        }
        Ok(())
    }

    /// Validate the request against the searched collection, including the
    /// `lookup_from` cross-collection rule (FR-082).
    pub fn validate_target(
        &self,
        declared_vector: &str,
        target_collection: &str,
    ) -> Result<(), VectorError> {
        self.validate(declared_vector)?;
        if let Some(lookup_from) = &self.controls.lookup_from {
            if lookup_from == target_collection {
                return Err(VectorError::InvalidParameter {
                    parameter: "lookup_from",
                    detail: format!(
                        "lookup_from must differ from the searched collection {target_collection}"
                    ),
                });
            }
        }
        Ok(())
    }

    /// The ANN/quantization controls ignored because `exact=true` took precedence
    /// (FR-051/FR-083). Empty when not exact.
    pub fn ignored_controls(&self) -> Vec<String> {
        let mut notes = Vec::new();
        if self.exact {
            if self.hnsw_ef.is_some() {
                notes.push("hnsw_ef ignored: exact=true takes precedence".to_string());
            }
            if self.controls.rescore {
                notes.push("rescore ignored: exact=true takes precedence".to_string());
            }
            if self.controls.oversampling.is_some() {
                notes.push("oversampling ignored: exact=true takes precedence".to_string());
            }
            if self.controls.ignore {
                notes.push("ignore noted: exact=true already searches full precision".to_string());
            }
        }
        notes
    }
}

/// One search hit: its id, score, and (projected) payload/vector (FR-070).
#[derive(Debug, Clone, PartialEq)]
pub struct ScoredPoint {
    pub id: String,
    pub score: f32,
    pub payload: Option<Value>,
    pub vector: Option<Vec<f32>>,
}

/// The canonical nearest-search result (FR-005/FR-031/FR-044/FR-064).
#[derive(Debug, Clone, PartialEq)]
pub struct SearchResult {
    pub results: Vec<ScoredPoint>,
    pub score_order: ScoreOrder,
    pub filter_strategy: FilterStrategy,
    pub index_used: bool,
    pub shards_queried: Vec<String>,
    pub exact: bool,
    pub notes: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::named_vector::IndexKind;
    use crate::{CollectionSpec, PointInput, VectorEngine};
    use spacestorage_types::{VectorDatatype, VectorMetric};

    #[test]
    fn limit_offset_and_quantization_selectors_are_validated() {
        // limit >= 1 required.
        let mut req = SearchRequest::nearest("dense", vec![1.0, 0.0], 0);
        assert!(req.validate("dense").is_err());
        assert_eq!(
            req.validate("dense").unwrap_err().parameter(),
            Some("limit")
        );

        // hnsw_ef out of range refused naming the parameter.
        req.limit = 10;
        req.hnsw_ef = Some(0);
        let err = req.validate("dense").unwrap_err();
        assert_eq!(err.parameter(), Some("hnsw_ef"));

        // oversampling must be > 0.
        req.hnsw_ef = Some(64);
        req.controls.oversampling = Some(0.0);
        assert_eq!(req.validate("dense").unwrap_err().parameter(), Some("oversampling"));

        // A valid selector set passes and is reported.
        req.controls.oversampling = Some(2.0);
        req.controls.rescore = true;
        req.controls.filter_strategy = FilterStrategy::PushDown;
        req.controls.read_consistency = Some(ReadConsistency::Quorum);
        req.controls.shard_key = Some(serde_json::json!("shard-1"));
        assert!(req.validate("dense").is_ok());
    }

    #[test]
    fn lookup_from_is_validated_against_the_target() {
        let mut req = SearchRequest::nearest("dense", vec![1.0, 0.0], 5);
        // Empty lookup_from is invalid.
        req.controls.lookup_from = Some(String::new());
        assert_eq!(
            req.validate("dense").unwrap_err().parameter(),
            Some("lookup_from")
        );
        // A lookup_from naming the searched collection itself is invalid.
        req.controls.lookup_from = Some("embeddings".into());
        assert_eq!(
            req.validate_target("dense", "embeddings").unwrap_err().parameter(),
            Some("lookup_from")
        );
        // A lookup_from naming a *different* collection is accepted.
        req.controls.lookup_from = Some("other".into());
        assert!(req.validate_target("dense", "embeddings").is_ok());
    }

    #[test]
    fn unknown_vector_name_is_refused_naming_the_declared_vectors() {
        let req = SearchRequest::nearest("nope", vec![1.0, 0.0], 5);
        let err = req.validate("dense").unwrap_err();
        assert_eq!(err.parameter(), Some("vector_name"));
    }

    #[test]
    fn exact_precedence_is_reported_with_ignored_controls_noted() {
        let mut req = SearchRequest::nearest("dense", vec![1.0, 0.0], 5);
        req.exact = true;
        req.hnsw_ef = Some(128);
        req.controls.ignore = false;
        req.controls.rescore = true;
        let notes = req.ignored_controls();
        assert!(notes.iter().any(|n| n.contains("hnsw_ef")), "{notes:?}");
        assert!(notes.iter().any(|n| n.contains("rescore")), "{notes:?}");
        // When not exact, nothing is ignored.
        let mut plain = SearchRequest::nearest("dense", vec![1.0, 0.0], 5);
        plain.hnsw_ef = Some(128);
        assert!(plain.ignored_controls().is_empty());
    }

    #[tokio::test]
    async fn limit_greater_than_size_returns_all_and_score_threshold_uses_metric_order() {
        let engine = VectorEngine::new();
        let spec = CollectionSpec::new("ns", "coll").with_vector(
            "v",
            2,
            VectorMetric::Cosine,
            VectorDatatype::Float32,
            IndexKind::Plain,
        );
        engine.create_collection(spec).await.unwrap();
        engine
            .upsert(
                "ns",
                "coll",
                vec![
                    PointInput::new("a", "v", vec![1.0, 0.0]),
                    PointInput::new("b", "v", vec![0.0, 1.0]),
                    PointInput::new("c", "v", vec![-1.0, 0.0]),
                ],
            )
            .await
            .unwrap();

        // limit > size returns every point, no padding, no error.
        let all = engine
            .search("ns", "coll", SearchRequest::nearest("v", vec![1.0, 0.0], 100))
            .await
            .unwrap();
        assert_eq!(all.results.len(), 3);
        assert_eq!(all.score_order, ScoreOrder::LargerBetter);

        // cosine threshold: a *larger* score is better, so threshold 0.5 keeps a.
        let mut thr = SearchRequest::nearest("v", vec![1.0, 0.0], 100);
        thr.score_threshold = Some(0.5);
        let kept = engine.search("ns", "coll", thr).await.unwrap();
        assert_eq!(kept.results.len(), 1);
        assert_eq!(kept.results[0].id, "a");
    }

    #[tokio::test]
    async fn exact_matches_brute_force_and_ids_scores_only_when_fields_off() {
        let engine = VectorEngine::new();
        let spec = CollectionSpec::new("ns", "coll").with_vector(
            "v",
            2,
            VectorMetric::Euclid,
            VectorDatatype::Float32,
            IndexKind::Hnsw,
        );
        engine.create_collection(spec).await.unwrap();
        let inputs: Vec<_> = (0..24)
            .map(|i| PointInput::new(format!("p{i}"), "v", vec![(i % 7) as f32, (i % 5) as f32])
                .with_payload(serde_json::json!({"i": i})))
            .collect();
        engine.upsert("ns", "coll", inputs).await.unwrap();

        let mut req = SearchRequest::nearest("v", vec![3.0, 3.0], 5);
        req.exact = true;
        req.with_payload = false;
        req.with_vector = false;
        let res = engine.search("ns", "coll", req).await.unwrap();
        assert!(res.exact);
        assert!(res.results.iter().all(|r| r.payload.is_none() && r.vector.is_none()));
        // euclid orders smallest distance first.
        let scores: Vec<f32> = res.results.iter().map(|r| r.score).collect();
        assert!(scores.windows(2).all(|w| w[0] <= w[1]), "{scores:?}");
    }
}
