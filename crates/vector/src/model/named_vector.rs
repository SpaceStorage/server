//! `NamedVector` — name/dim/metric/score_order/datatype/index/quantization (020 T034).

use crate::datatype::validate_dim;
use crate::error::VectorError;
use spacestorage_types::{ScoreOrder, VectorDatatype, VectorMetric};

/// The registered vector index primitives (FR-008/FR-043).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IndexKind {
    /// Brute-force / exact; the ground-truth path (FR-040).
    Plain,
    /// HNSW graph (FR-041).
    Hnsw,
    /// Sparse inverted index (FR-043).
    Sparse,
    /// KD-tree ANN primitive (FR-043).
    KdTree,
    /// ScaNN partitioning primitive (FR-043).
    Scann,
}

impl IndexKind {
    /// Canonical machine name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Plain => "plain",
            Self::Hnsw => "hnsw",
            Self::Sparse => "sparse",
            Self::KdTree => "kdtree",
            Self::Scann => "scann",
        }
    }

    /// Parse a canonical name or alias.
    pub fn parse(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "plain" | "brute_force" | "exact" => Some(Self::Plain),
            "hnsw" => Some(Self::Hnsw),
            "sparse" => Some(Self::Sparse),
            "kdtree" | "kd_tree" => Some(Self::KdTree),
            "scann" => Some(Self::Scann),
            _ => None,
        }
    }
}

/// Quantization mode (index/search representation only, never the stored value).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuantizationMode {
    ScalarInt8,
    Product,
    Binary,
    Packed,
}

impl QuantizationMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ScalarInt8 => "scalar_int8",
            Self::Product => "product",
            Self::Binary => "binary",
            Self::Packed => "packed",
        }
    }

    /// Parse a canonical name or alias (FR-090/FR-050).
    pub fn parse(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "scalar_int8" | "scalar" | "int8" => Some(Self::ScalarInt8),
            "product" | "pq" => Some(Self::Product),
            "binary" => Some(Self::Binary),
            "packed" | "turboquant" => Some(Self::Packed),
            _ => None,
        }
    }
}

/// An optional per-named-vector quantization setting (FR-050).
#[derive(Debug, Clone, PartialEq)]
pub struct QuantizationSetting {
    pub mode: QuantizationMode,
    pub rescore: bool,
    pub oversampling: f32,
    pub ignore: bool,
}

/// One vector field of a collection: its frozen dimension, metric, datatype,
/// index primitive, and `cosine` preprocessing (FR-021/FR-024/FR-032).
#[derive(Debug, Clone, PartialEq)]
pub struct NamedVector {
    pub name: String,
    pub dimension: u32,
    pub metric: VectorMetric,
    pub datatype: VectorDatatype,
    pub index: IndexKind,
    pub quantization: Option<QuantizationSetting>,
    pub cosine_preprocessing: bool,
}

impl NamedVector {
    /// A dense named vector at canonical defaults (float32, plain index), with
    /// `cosine` preprocessing enabled for the `cosine` metric (FR-032).
    pub fn dense(name: &str, dimension: u32, metric: &str) -> Self {
        let metric = VectorMetric::parse(metric).unwrap_or(VectorMetric::Cosine);
        Self {
            name: name.to_string(),
            dimension,
            metric,
            datatype: VectorDatatype::Float32,
            index: IndexKind::Plain,
            quantization: None,
            cosine_preprocessing: metric == VectorMetric::Cosine,
        }
    }

    /// Score ordering derived from the metric (FR-031).
    pub fn score_order(&self) -> ScoreOrder {
        self.metric.score_order()
    }

    /// Validate the frozen dimension (FR-021).
    pub fn validate(&self) -> Result<(), VectorError> {
        validate_dim(&self.name, self.dimension)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dense_defaults_and_score_order_follow_the_metric() {
        let v = NamedVector::dense("dense", 4, "l2");
        assert_eq!(v.metric, VectorMetric::Euclid);
        assert_eq!(v.datatype, VectorDatatype::Float32);
        assert_eq!(v.index, IndexKind::Plain);
        assert_eq!(v.score_order(), ScoreOrder::SmallerBetter);
        assert!(!v.cosine_preprocessing);
        assert!(v.validate().is_ok());

        let c = NamedVector::dense("c", 4, "cosine");
        assert_eq!(c.score_order(), ScoreOrder::LargerBetter);
        assert!(c.cosine_preprocessing);
    }

    #[test]
    fn index_kind_round_trips_and_refuses_unknown() {
        for k in [IndexKind::Plain, IndexKind::Hnsw, IndexKind::Sparse, IndexKind::KdTree, IndexKind::Scann] {
            assert_eq!(IndexKind::parse(k.as_str()), Some(k));
        }
        assert_eq!(IndexKind::parse("kd_tree"), Some(IndexKind::KdTree));
        assert_eq!(IndexKind::parse("nope"), None);
    }
}
