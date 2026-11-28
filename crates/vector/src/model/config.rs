//! Collection config groups — Hnsw/Optimizer/Wal/Quantization/Sparse/StrictMode (020 T063; FR-090).
//!
//! Phase 3 owns the HNSW parameters (FR-041); this module owns the full
//! per-collection config surface, the default-vs-explicit provenance, and the
//! dotted `ConfigKey` parser that refuses an unknown key by name (FR-090).

use crate::error::VectorError;
use crate::model::named_vector::QuantizationMode;

/// HNSW index parameters (FR-041). `m` and `ef_construct` govern graph build,
/// `full_scan_threshold` the exact fallback, `max_indexing_threads` the build
/// parallelism bound, `on_disk` the mmap/chunked variant, and `payload_m` the
/// payload-filtered graph degree.
#[derive(Debug, Clone, PartialEq)]
pub struct HnswConfig {
    pub m: usize,
    pub ef_construct: usize,
    pub full_scan_threshold: usize,
    pub max_indexing_threads: usize,
    pub on_disk: bool,
    pub payload_m: Option<usize>,
}

impl Default for HnswConfig {
    fn default() -> Self {
        Self {
            m: 16,
            ef_construct: 100,
            full_scan_threshold: 10_000,
            max_indexing_threads: 0,
            on_disk: false,
            payload_m: None,
        }
    }
}

/// Optimizer thresholds (FR-094). Owned by the collection-management story.
#[derive(Debug, Clone, PartialEq)]
pub struct OptimizerConfig {
    pub indexing_threshold: usize,
    pub memmap_threshold: usize,
    pub deleted_threshold: f32,
    pub max_segment_size: Option<usize>,
    pub max_segment_count: Option<usize>,
    pub vacuum: bool,
}

impl Default for OptimizerConfig {
    fn default() -> Self {
        Self {
            indexing_threshold: 20_000,
            memmap_threshold: 50_000,
            deleted_threshold: 0.2,
            max_segment_size: None,
            max_segment_count: Some(16),
            vacuum: true,
        }
    }
}

/// WAL knobs (governed by `013`); defaults reported per collection.
#[derive(Debug, Clone, PartialEq)]
pub struct WalConfig {
    pub wal_capacity_mb: usize,
    pub wal_segments_ahead: usize,
}

impl Default for WalConfig {
    fn default() -> Self {
        Self {
            wal_capacity_mb: 32,
            wal_segments_ahead: 0,
        }
    }
}

/// Collection-level quantization config (FR-090). The mode is reported only when
/// set (a per-named-vector setting overrides it); `rescore`/`oversampling`/
/// `ignore` are the search-time controls (FR-051).
#[derive(Debug, Clone, PartialEq)]
pub struct QuantizationConfig {
    pub mode: Option<QuantizationMode>,
    pub rescore: bool,
    pub oversampling: f32,
    pub ignore: bool,
}

impl Default for QuantizationConfig {
    fn default() -> Self {
        Self {
            mode: None,
            rescore: false,
            oversampling: 1.0,
            ignore: false,
        }
    }
}

/// Sparse-vectors config (FR-090): the declared sparse fields and an optional
/// IDF modifier.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct SparseConfig {
    pub fields: Vec<String>,
    pub idf: bool,
}

/// Strict-mode flag: refuses constraint-violating upserts/queries (FR-091).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct StrictMode {
    pub enabled: bool,
}

/// A parsed per-collection config key. `parse` refuses an unknown key by name
/// (FR-090); `canonical` yields the stable dotted name used by the description
/// and the provenance map.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigKey {
    HnswM,
    HnswEfConstruct,
    HnswFullScanThreshold,
    HnswMaxIndexingThreads,
    HnswOnDisk,
    HnswPayloadM,
    OptimizerIndexingThreshold,
    OptimizerMemmapThreshold,
    OptimizerDeletedThreshold,
    OptimizerMaxSegmentSize,
    OptimizerMaxSegmentCount,
    OptimizerVacuum,
    WalCapacityMb,
    WalSegmentsAhead,
    QuantizationMode,
    QuantizationRescore,
    QuantizationOversampling,
    QuantizationIgnore,
    StrictMode,
    SparseIdf,
    SparseFields,
    /// A per-named-vector parameter change — always refused in place (FR-004)
    /// and pointed at the `010` transform.
    VectorDimension(String),
    VectorMetric(String),
}

impl ConfigKey {
    /// Parse a dotted config key, refusing an unknown one naming it (FR-090).
    pub fn parse(key: &str) -> Result<Self, VectorError> {
        let key = key.trim();
        let unknown = || VectorError::InvalidParameter {
            parameter: "config_key",
            detail: format!("unknown config key {key}"),
        };
        if let Some(rest) = key.strip_prefix("vector.") {
            // `vector.<name>.<field>` — dimension/metric change refused (FR-004).
            if let Some(name) = rest.strip_suffix(".dimension") {
                return Ok(Self::VectorDimension(name.to_string()));
            }
            if let Some(name) = rest.strip_suffix(".metric") {
                return Ok(Self::VectorMetric(name.to_string()));
            }
            return Err(unknown());
        }
        Ok(match key {
            "hnsw.m" => Self::HnswM,
            "hnsw.ef_construct" => Self::HnswEfConstruct,
            "hnsw.full_scan_threshold" => Self::HnswFullScanThreshold,
            "hnsw.max_indexing_threads" => Self::HnswMaxIndexingThreads,
            "hnsw.on_disk" => Self::HnswOnDisk,
            "hnsw.payload_m" => Self::HnswPayloadM,
            "optimizer.indexing_threshold" => Self::OptimizerIndexingThreshold,
            "optimizer.memmap_threshold" => Self::OptimizerMemmapThreshold,
            "optimizer.deleted_threshold" => Self::OptimizerDeletedThreshold,
            "optimizer.max_segment_size" => Self::OptimizerMaxSegmentSize,
            "optimizer.max_segment_count" => Self::OptimizerMaxSegmentCount,
            "optimizer.vacuum" => Self::OptimizerVacuum,
            "wal.capacity_mb" => Self::WalCapacityMb,
            "wal.segments_ahead" => Self::WalSegmentsAhead,
            "quantization.mode" => Self::QuantizationMode,
            "quantization.rescore" => Self::QuantizationRescore,
            "quantization.oversampling" => Self::QuantizationOversampling,
            "quantization.ignore" => Self::QuantizationIgnore,
            "strict_mode" => Self::StrictMode,
            "sparse.idf" => Self::SparseIdf,
            "sparse.fields" => Self::SparseFields,
            _ => return Err(unknown()),
        })
    }

    /// The stable dotted key this parsed key corresponds to.
    pub fn canonical(&self) -> String {
        match self {
            Self::HnswM => "hnsw.m".into(),
            Self::HnswEfConstruct => "hnsw.ef_construct".into(),
            Self::HnswFullScanThreshold => "hnsw.full_scan_threshold".into(),
            Self::HnswMaxIndexingThreads => "hnsw.max_indexing_threads".into(),
            Self::HnswOnDisk => "hnsw.on_disk".into(),
            Self::HnswPayloadM => "hnsw.payload_m".into(),
            Self::OptimizerIndexingThreshold => "optimizer.indexing_threshold".into(),
            Self::OptimizerMemmapThreshold => "optimizer.memmap_threshold".into(),
            Self::OptimizerDeletedThreshold => "optimizer.deleted_threshold".into(),
            Self::OptimizerMaxSegmentSize => "optimizer.max_segment_size".into(),
            Self::OptimizerMaxSegmentCount => "optimizer.max_segment_count".into(),
            Self::OptimizerVacuum => "optimizer.vacuum".into(),
            Self::WalCapacityMb => "wal.capacity_mb".into(),
            Self::WalSegmentsAhead => "wal.segments_ahead".into(),
            Self::QuantizationMode => "quantization.mode".into(),
            Self::QuantizationRescore => "quantization.rescore".into(),
            Self::QuantizationOversampling => "quantization.oversampling".into(),
            Self::QuantizationIgnore => "quantization.ignore".into(),
            Self::StrictMode => "strict_mode".into(),
            Self::SparseIdf => "sparse.idf".into(),
            Self::SparseFields => "sparse.fields".into(),
            Self::VectorDimension(name) => format!("vector.{name}.dimension"),
            Self::VectorMetric(name) => format!("vector.{name}.metric"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hnsw_default_is_the_documented_baseline() {
        let c = HnswConfig::default();
        assert_eq!(c.m, 16);
        assert_eq!(c.ef_construct, 100);
        assert!(!c.on_disk);
    }

    /// T063 (FR-090): the dotted key parser round-trips the documented group set
    /// and refuses an unknown key by name.
    #[test]
    fn config_keys_round_trip_and_refuse_unknown() {
        for key in [
            "hnsw.m",
            "hnsw.ef_construct",
            "hnsw.full_scan_threshold",
            "hnsw.max_indexing_threads",
            "hnsw.on_disk",
            "hnsw.payload_m",
            "optimizer.indexing_threshold",
            "optimizer.memmap_threshold",
            "optimizer.deleted_threshold",
            "optimizer.max_segment_size",
            "optimizer.max_segment_count",
            "optimizer.vacuum",
            "wal.capacity_mb",
            "wal.segments_ahead",
            "quantization.mode",
            "quantization.rescore",
            "quantization.oversampling",
            "quantization.ignore",
            "strict_mode",
            "sparse.idf",
            "sparse.fields",
        ] {
            assert_eq!(ConfigKey::parse(key).unwrap().canonical(), key);
        }
        assert_eq!(
            ConfigKey::parse("vector.dense.dimension").unwrap(),
            ConfigKey::VectorDimension("dense".into())
        );
        let err = ConfigKey::parse("nope.whatever").unwrap_err();
        assert!(err.to_string().contains("nope.whatever"), "{err}");
    }
}
