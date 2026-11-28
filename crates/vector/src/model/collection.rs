//! `VectorCollection` + describe / default-vs-explicit provenance (020 T034/T064/T065).

use crate::datatype::{dims_in_range, DenseVector};
use crate::error::VectorError;
use crate::filter::Filter;
use crate::index::plain::brute_force_topk;
use crate::index::IndexEntry;
use crate::lifecycle::{DeleteByVector, OpOutcome, PointOp, PointStore};
use crate::model::config::{
    ConfigKey, HnswConfig, OptimizerConfig, QuantizationConfig, SparseConfig, StrictMode, WalConfig,
};
use crate::model::named_vector::{NamedVector, QuantizationMode, QuantizationSetting};
use crate::model::payload::PayloadOp;
use crate::model::point::{Point, PointInput};
use crate::optimizer::OptimizerState;
use crate::payload_index::{PayloadIndexKind, PayloadIndexRegistry};
use crate::persistence::StorageTier;
use crate::snapshot::{CollectionSnapshot, PayloadIndexSpec, SnapshotPoint};
use serde_json::{json, Value};
use spacestorage_types::{VectorDatatype, VectorMetric};
use std::collections::{BTreeMap, BTreeSet};

/// The request to create a collection: a namespace, a name, and one or more
/// named vectors (FR-020).
#[derive(Debug, Clone, PartialEq)]
pub struct CollectionSpec {
    pub namespace: String,
    pub name: String,
    pub vectors: Vec<NamedVector>,
    pub hnsw_config: HnswConfig,
    pub optimizer_config: OptimizerConfig,
    pub wal_config: WalConfig,
    pub quantization_config: QuantizationConfig,
    pub sparse_config: SparseConfig,
    pub strict_mode: StrictMode,
    /// The `003` storage tier (FR-123): memory / persistent / hybrid.
    pub tier: StorageTier,
}

impl CollectionSpec {
    pub fn new(namespace: &str, name: &str) -> Self {
        Self {
            namespace: namespace.to_string(),
            name: name.to_string(),
            vectors: Vec::new(),
            hnsw_config: HnswConfig::default(),
            optimizer_config: OptimizerConfig::default(),
            wal_config: WalConfig::default(),
            quantization_config: QuantizationConfig::default(),
            sparse_config: SparseConfig::default(),
            strict_mode: StrictMode::default(),
            tier: StorageTier::Persistent,
        }
    }

    /// Set the collection's `003` storage tier (FR-123).
    pub fn with_tier(mut self, tier: StorageTier) -> Self {
        self.tier = tier;
        self
    }

    /// Add a dense named vector (FR-021).
    pub fn with_vector(
        mut self,
        name: &str,
        dimension: u32,
        metric: VectorMetric,
        datatype: VectorDatatype,
        index: crate::model::named_vector::IndexKind,
    ) -> Self {
        self.vectors.push(NamedVector {
            name: name.to_string(),
            dimension,
            metric,
            datatype,
            index,
            quantization: None,
            cosine_preprocessing: metric == VectorMetric::Cosine,
        });
        self
    }

    /// Add pre-built named vectors.
    pub fn with_named_vectors(mut self, vectors: Vec<NamedVector>) -> Self {
        self.vectors = vectors;
        self
    }
}

/// The described form of one named vector, with string forms for canonical
/// emission (FR-005/FR-031).
#[derive(Debug, Clone, PartialEq)]
pub struct VectorDescription {
    pub name: String,
    pub dimension: u32,
    pub metric: String,
    pub datatype: String,
    pub index: String,
    pub score_order: String,
    pub cosine_preprocessing: bool,
}

/// The described form of a collection: its named vectors and config (FR-006/FR-090).
#[derive(Debug, Clone, PartialEq)]
pub struct CollectionDescription {
    pub namespace: String,
    pub name: String,
    pub vectors: Vec<VectorDescription>,
    pub hnsw_config: HnswConfig,
    pub optimizer_config: OptimizerConfig,
    pub wal_config: WalConfig,
    pub quantization_config: QuantizationConfig,
    pub sparse_config: SparseConfig,
    pub strict_mode: bool,
    /// Every documented config key → its effective value (FR-090).
    pub config: BTreeMap<String, Value>,
    /// Every documented config key → `default` | `explicit` (FR-090).
    pub config_provenance: BTreeMap<String, String>,
}

/// An in-memory collection: named vectors, stored points, and per-vector index
/// state (FR-020/FR-024).
#[derive(Debug, Clone)]
pub struct VectorCollection {
    pub namespace: String,
    pub name: String,
    pub vectors: Vec<NamedVector>,
    pub store: PointStore,
    pub payload_indexes: PayloadIndexRegistry,
    pub hnsw_config: HnswConfig,
    pub optimizer_config: OptimizerConfig,
    pub wal_config: WalConfig,
    pub quantization_config: QuantizationConfig,
    pub sparse_config: SparseConfig,
    pub strict_mode: StrictMode,
    pub optimizer_state: OptimizerState,
    /// The `003` storage tier (FR-123).
    pub tier: StorageTier,
    /// The config keys that were explicitly set (FR-090 provenance).
    explicit_config: BTreeSet<String>,
}

impl VectorCollection {
    /// Build a collection from its spec, validating the named-vector set
    /// (FR-021/FR-024).
    pub fn from_spec(spec: CollectionSpec) -> Result<Self, VectorError> {
        if spec.vectors.is_empty() {
            return Err(VectorError::InvalidParameter {
                parameter: "vectors",
                detail: "a collection needs at least one named vector".into(),
            });
        }
        let mut seen: Vec<String> = Vec::new();
        for v in &spec.vectors {
            if !dims_in_range(v.dimension) {
                return Err(VectorError::DimensionOutOfRange {
                    vector_name: v.name.clone(),
                    dims: v.dimension,
                });
            }
            if seen.contains(&v.name) {
                return Err(VectorError::InvalidParameter {
                    parameter: "vectors",
                    detail: format!("duplicate named vector {}", v.name),
                });
            }
            seen.push(v.name.clone());
        }
        Ok(Self {
            namespace: spec.namespace,
            name: spec.name,
            vectors: spec.vectors,
            store: PointStore::new(),
            payload_indexes: PayloadIndexRegistry::new(),
            hnsw_config: spec.hnsw_config,
            optimizer_config: spec.optimizer_config,
            wal_config: spec.wal_config,
            quantization_config: spec.quantization_config,
            sparse_config: spec.sparse_config,
            strict_mode: spec.strict_mode,
            optimizer_state: OptimizerState::new(),
            tier: spec.tier,
            explicit_config: BTreeSet::new(),
        })
    }

    /// Rebuild a collection from a snapshot (FR-093). Points and payload indexes
    /// are restored exactly; the optimizer state starts clean.
    pub fn from_snapshot(snapshot: &CollectionSnapshot, name: String) -> Result<Self, VectorError> {
        if snapshot.vectors.is_empty() {
            return Err(VectorError::InvalidParameter {
                parameter: "vectors",
                detail: "a snapshot needs at least one named vector".into(),
            });
        }
        let mut coll = Self {
            namespace: snapshot.namespace.clone(),
            name,
            vectors: snapshot.vectors.clone(),
            store: PointStore::new(),
            payload_indexes: PayloadIndexRegistry::new(),
            hnsw_config: snapshot.hnsw_config.clone(),
            optimizer_config: snapshot.optimizer_config.clone(),
            wal_config: snapshot.wal_config.clone(),
            quantization_config: snapshot.quantization_config.clone(),
            sparse_config: snapshot.sparse_config.clone(),
            strict_mode: snapshot.strict_mode,
            optimizer_state: OptimizerState::new(),
            tier: StorageTier::Persistent,
            explicit_config: snapshot.explicit_config.iter().cloned().collect(),
        };
        let specs: Vec<(String, PayloadIndexKind)> = snapshot
            .payload_indexes
            .iter()
            .map(|s| (s.field.clone(), s.kind))
            .collect();
        coll.payload_indexes.restore(&specs);
        let points: Vec<Point> = snapshot
            .points
            .iter()
            .map(|p| Point {
                id: p.id.clone(),
                vectors: p.vectors.clone(),
                payload: p.payload.clone(),
                version: p.version,
                shard_key: p.shard_key.clone(),
            })
            .collect();
        coll.store.restore(points, snapshot.next_version);
        for p in &snapshot.points {
            coll.payload_indexes
                .index_point(&p.id, p.payload.as_ref(), p.version);
        }
        Ok(coll)
    }

    /// Capture this collection as a point-in-time snapshot (FR-093). The bound
    /// is the committed-segment version at capture.
    pub fn snapshot(&self) -> CollectionSnapshot {
        let current = self.store.current_version();
        CollectionSnapshot {
            namespace: self.namespace.clone(),
            name: self.name.clone(),
            vectors: self.vectors.clone(),
            hnsw_config: self.hnsw_config.clone(),
            optimizer_config: self.optimizer_config.clone(),
            wal_config: self.wal_config.clone(),
            quantization_config: self.quantization_config.clone(),
            sparse_config: self.sparse_config.clone(),
            strict_mode: self.strict_mode,
            explicit_config: self.explicit_config.iter().cloned().collect(),
            payload_indexes: self
                .payload_indexes
                .specs()
                .into_iter()
                .map(|(field, kind)| PayloadIndexSpec { field, kind })
                .collect(),
            points: self
                .store
                .iter()
                .map(|p| SnapshotPoint {
                    id: p.id.clone(),
                    vectors: p.vectors.clone(),
                    payload: p.payload.clone(),
                    version: p.version,
                    shard_key: p.shard_key.clone(),
                })
                .collect(),
            next_version: current,
            bound_version: current.saturating_sub(1),
        }
    }

    /// The named vector with `name`, if declared.
    pub fn named_vector(&self, name: &str) -> Option<&NamedVector> {
        self.vectors.iter().find(|v| v.name == name)
    }

    /// The declared named-vector names.
    pub fn declared_names(&self) -> Vec<String> {
        self.vectors.iter().map(|v| v.name.clone()).collect()
    }

    /// Validate one write contribution against its named vector (FR-024/FR-025/FR-091).
    ///
    /// * an unknown vector name is refused under strict mode; with strict mode
    ///   off it is permissively ignored (`Ok(None)`);
    /// * a dimension mismatch is refused always (FR-004);
    /// * an unrepresentable element is refused naming the element.
    pub fn validate_input(&self, input: &PointInput) -> Result<Option<DenseVector>, VectorError> {
        let Some(nv) = self.named_vector(&input.vector_name) else {
            if self.strict_mode.enabled {
                return Err(VectorError::StrictViolation {
                    rule: "unknown_vector",
                    detail: format!(
                        "upsert names undeclared vector {}, declared: {:?}",
                        input.vector_name,
                        self.declared_names()
                    ),
                });
            }
            return Ok(None);
        };
        if input.vector.len() != nv.dimension as usize {
            return Err(VectorError::DimensionMismatch {
                vector_name: nv.name.clone(),
                expected: nv.dimension,
                got: input.vector.len(),
            });
        }
        Ok(Some(DenseVector::new(&nv.name, nv.datatype, input.vector.clone())?))
    }

    /// Apply a validated write contribution: last-write-wins per supplied vector,
    /// advancing the monotonic version (FR-100/FR-101). Payload writes after an
    /// index was created keep that index current (forward-only, FR-060). Returns
    /// the version the write produced.
    pub fn apply_input(&mut self, input: PointInput, value: DenseVector) -> u64 {
        let version = self.store.upsert_vector(
            &input.id,
            &input.vector_name,
            value.elements,
            input.payload,
        );
        let payload = self.store.get(&input.id).and_then(|p| p.payload.clone());
        self.payload_indexes
            .index_point(&input.id, payload.as_ref(), version);
        version
    }

    /// The effective quantization setting for a named vector: the per-vector
    /// setting overrides the collection config (FR-050/FR-090).
    pub fn quantization_for(&self, vector_name: &str) -> Option<QuantizationSetting> {
        let named = self.named_vector(vector_name)?;
        crate::quantize::effective_quantization(named, &self.quantization_config)
    }

    /// Update one named vector of an existing point, validating the dimension
    /// against the named vector and gating on an expected version (FR-004/FR-100/
    /// FR-101). A missing point is refused naming the id; a stale expected version
    /// is refused with nothing stored.
    pub fn update_vectors(
        &mut self,
        id: &str,
        vector_name: &str,
        vector: Vec<f32>,
        expected: Option<u64>,
    ) -> Result<u64, VectorError> {
        let Some(named) = self.named_vector(vector_name) else {
            return Err(VectorError::UnknownVector {
                name: vector_name.to_string(),
                declared: self.declared_names(),
            });
        };
        if vector.len() != named.dimension as usize {
            return Err(VectorError::DimensionMismatch {
                vector_name: named.name.clone(),
                expected: named.dimension,
                got: vector.len(),
            });
        }
        let value = DenseVector::new(&named.name, named.datatype, vector)?;
        self.store
            .update_vector(id, vector_name, value.elements, expected)
    }

    /// Apply one point-lifecycle operation with per-op outcome semantics
    /// (FR-100/FR-101/FR-075). A refusal is a named error; a permissive ignore
    /// (unknown vector under strict-off) is `ok=true` with no version.
    pub fn apply_op(&mut self, op: PointOp) -> Result<OpOutcome, VectorError> {
        match op {
            PointOp::Upsert { input, expected } => {
                let Some(value) = self.validate_input(&input)? else {
                    return Ok(OpOutcome {
                        ok: true,
                        version: None,
                    });
                };
                let version = self.store.upsert_vector_expected(
                    &input.id,
                    &input.vector_name,
                    value.elements,
                    input.payload,
                    expected,
                )?;
                let payload = self.store.get(&input.id).and_then(|p| p.payload.clone());
                self.payload_indexes
                    .index_point(&input.id, payload.as_ref(), version);
                Ok(OpOutcome {
                    ok: true,
                    version: Some(version),
                })
            }
            PointOp::UpdateVectors {
                id,
                vector_name,
                vector,
                expected,
            } => {
                let version = self.update_vectors(&id, &vector_name, vector, expected)?;
                Ok(OpOutcome {
                    ok: true,
                    version: Some(version),
                })
            }
            PointOp::UpdatePayload { id, op, expected } => {
                self.store.check_version(&id, expected)?;
                let version = self.update_payload(&id, op)?;
                Ok(OpOutcome {
                    ok: true,
                    version: Some(version),
                })
            }
            PointOp::Delete { id, expected } => {
                self.store.check_version(&id, expected)?;
                let removed = self.delete_point(&id);
                let version = removed.then(|| self.store.tombstone(&id)).flatten();
                Ok(OpOutcome {
                    ok: removed,
                    version,
                })
            }
        }
    }

    /// Delete every point matching a filter, dropping each from the payload
    /// indexes (FR-100). Returns the removed ids.
    pub fn delete_by_filter(&mut self, filter: &Filter) -> Vec<String> {
        let (ids, _index_used) = self.payload_indexes.matching_ids(filter, &self.store);
        let mut removed = Vec::new();
        for id in ids {
            if self.delete_point(&id) {
                removed.push(id);
            }
        }
        removed
    }

    /// Delete the `limit` points nearest `query` on `req.vector_name` under that
    /// named vector's metric (FR-100). Returns the removed ids.
    pub fn delete_by_vector(&mut self, req: &DeleteByVector) -> Vec<String> {
        let Some(named) = self.named_vector(&req.vector_name) else {
            return Vec::new();
        };
        let metric = named.metric;
        let entries: Vec<IndexEntry> = self
            .store
            .iter()
            .filter_map(|p| {
                p.vectors.get(&req.vector_name).map(|v| IndexEntry {
                    id: p.id.clone(),
                    vector: v.clone(),
                })
            })
            .collect();
        let nearest = brute_force_topk(&entries, &req.query, metric, req.limit);
        let mut removed = Vec::new();
        for (id, _score) in nearest {
            if self.delete_point(&id) {
                removed.push(id);
            }
        }
        removed
    }

    /// Number of live tombstones in this collection (FR-103).
    pub fn tombstone_count(&self) -> usize {
        self.store.tombstone_count()
    }

    /// Drop tombstones once no longer required (FR-094/FR-103).
    pub fn vacuum_tombstones(&mut self) -> usize {
        self.store.vacuum_tombstones()
    }

    /// Create a forward-only payload index on `field` (FR-060).
    pub fn create_payload_index(
        &mut self,
        field: &str,
        kind: PayloadIndexKind,
    ) -> Result<(), VectorError> {
        let created_at = self.store.current_version();
        self.payload_indexes.create(field, kind, created_at)
    }

    /// Apply a payload mutation, advancing the version and keeping the forward
    /// indexes current (FR-065/FR-101/FR-060).
    pub fn update_payload(&mut self, id: &str, op: PayloadOp) -> Result<u64, VectorError> {
        let version = self.store.update_payload(id, op)?;
        let payload = self.store.get(id).and_then(|p| p.payload.clone());
        self.payload_indexes.index_point(id, payload.as_ref(), version);
        Ok(version)
    }

    /// Delete a point and drop it from every payload index (FR-100/FR-103).
    pub fn delete_point(&mut self, id: &str) -> bool {
        let removed = self.store.delete(id);
        if removed {
            self.payload_indexes.remove_point(id);
            self.optimizer_state.note_delete();
        }
        removed
    }

    /// Note a write batch of `distinct_points` contributions for the optimizer
    /// (FR-094).
    pub fn note_write_batch(&mut self, distinct_points: usize) {
        self.optimizer_state.note_write_batch(distinct_points);
    }

    /// The payload fields a filter targets that have no covering payload index
    /// (the strict-mode filter rule, FR-091).
    pub fn unindexed_filter_fields(&self, filter: &crate::filter::Filter) -> Vec<String> {
        filter
            .fields()
            .into_iter()
            .filter(|field| self.payload_indexes.get(field).is_none())
            .collect()
    }

    /// Apply a per-collection config update, validating the value and refusing
    /// an unknown key or a frozen vector param (FR-090/FR-004).
    pub fn set_config(&mut self, key: &str, value: &Value) -> Result<(), VectorError> {
        let parsed = ConfigKey::parse(key)?;
        match &parsed {
            ConfigKey::VectorDimension(name) | ConfigKey::VectorMetric(name) => {
                return Err(VectorError::FieldChangeRefused {
                    field: name.clone(),
                    kind: if matches!(parsed, ConfigKey::VectorDimension(_)) {
                        "dimension"
                    } else {
                        "metric"
                    },
                });
            }
            ConfigKey::HnswM => self.hnsw_config.m = as_usize(value, key)?,
            ConfigKey::HnswEfConstruct => self.hnsw_config.ef_construct = as_usize(value, key)?,
            ConfigKey::HnswFullScanThreshold => {
                self.hnsw_config.full_scan_threshold = as_usize(value, key)?
            }
            ConfigKey::HnswMaxIndexingThreads => {
                self.hnsw_config.max_indexing_threads = as_usize(value, key)?
            }
            ConfigKey::HnswOnDisk => self.hnsw_config.on_disk = as_bool(value, key)?,
            ConfigKey::HnswPayloadM => self.hnsw_config.payload_m = optional_usize(value, key)?,
            ConfigKey::OptimizerIndexingThreshold => {
                self.optimizer_config.indexing_threshold = as_usize(value, key)?
            }
            ConfigKey::OptimizerMemmapThreshold => {
                self.optimizer_config.memmap_threshold = as_usize(value, key)?
            }
            ConfigKey::OptimizerDeletedThreshold => {
                let ratio = as_f64(value, key)?;
                if !(0.0..=1.0).contains(&ratio) {
                    return Err(config_value(key, "deleted_threshold must be within 0.0..=1.0"));
                }
                self.optimizer_config.deleted_threshold = ratio as f32;
            }
            ConfigKey::OptimizerMaxSegmentSize => {
                self.optimizer_config.max_segment_size = optional_usize(value, key)?
            }
            ConfigKey::OptimizerMaxSegmentCount => {
                self.optimizer_config.max_segment_count = optional_usize(value, key)?
            }
            ConfigKey::OptimizerVacuum => self.optimizer_config.vacuum = as_bool(value, key)?,
            ConfigKey::WalCapacityMb => self.wal_config.wal_capacity_mb = as_usize(value, key)?,
            ConfigKey::WalSegmentsAhead => {
                self.wal_config.wal_segments_ahead = as_usize(value, key)?
            }
            ConfigKey::QuantizationMode => {
                self.quantization_config.mode = if value.is_null() {
                    None
                } else {
                    let name = value.as_str().ok_or_else(|| {
                        config_value(key, "quantization.mode expects a mode name or null")
                    })?;
                    Some(QuantizationMode::parse(name).ok_or_else(|| {
                        config_value(key, &format!("unknown quantization mode {name}"))
                    })?)
                };
            }
            ConfigKey::QuantizationRescore => {
                self.quantization_config.rescore = as_bool(value, key)?
            }
            ConfigKey::QuantizationOversampling => {
                let factor = as_f64(value, key)?;
                if !(factor > 0.0) || !factor.is_finite() {
                    return Err(config_value(key, "oversampling must be > 0"));
                }
                self.quantization_config.oversampling = factor as f32;
            }
            ConfigKey::QuantizationIgnore => {
                self.quantization_config.ignore = as_bool(value, key)?
            }
            ConfigKey::StrictMode => self.strict_mode.enabled = as_bool(value, key)?,
            ConfigKey::SparseIdf => self.sparse_config.idf = as_bool(value, key)?,
            ConfigKey::SparseFields => {
                let fields = value.as_array().ok_or_else(|| {
                    config_value(key, "sparse.fields expects an array of field names")
                })?;
                self.sparse_config.fields = fields
                    .iter()
                    .map(|f| {
                        f.as_str()
                            .map(str::to_string)
                            .ok_or_else(|| config_value(key, "sparse.fields entries must be strings"))
                    })
                    .collect::<Result<_, _>>()?;
            }
        }
        self.explicit_config.insert(parsed.canonical());
        Ok(())
    }

    /// Every documented config key → its effective value (FR-090).
    pub fn config_map(&self) -> BTreeMap<String, Value> {
        let mut m = BTreeMap::new();
        m.insert("hnsw.m".into(), json!(self.hnsw_config.m));
        m.insert("hnsw.ef_construct".into(), json!(self.hnsw_config.ef_construct));
        m.insert(
            "hnsw.full_scan_threshold".into(),
            json!(self.hnsw_config.full_scan_threshold),
        );
        m.insert(
            "hnsw.max_indexing_threads".into(),
            json!(self.hnsw_config.max_indexing_threads),
        );
        m.insert("hnsw.on_disk".into(), json!(self.hnsw_config.on_disk));
        m.insert(
            "hnsw.payload_m".into(),
            self.hnsw_config.payload_m.map_or(Value::Null, |n| json!(n)),
        );
        m.insert(
            "optimizer.indexing_threshold".into(),
            json!(self.optimizer_config.indexing_threshold),
        );
        m.insert(
            "optimizer.memmap_threshold".into(),
            json!(self.optimizer_config.memmap_threshold),
        );
        m.insert(
            "optimizer.deleted_threshold".into(),
            json!(self.optimizer_config.deleted_threshold),
        );
        m.insert(
            "optimizer.max_segment_size".into(),
            self.optimizer_config
                .max_segment_size
                .map_or(Value::Null, |n| json!(n)),
        );
        m.insert(
            "optimizer.max_segment_count".into(),
            self.optimizer_config
                .max_segment_count
                .map_or(Value::Null, |n| json!(n)),
        );
        m.insert("optimizer.vacuum".into(), json!(self.optimizer_config.vacuum));
        m.insert("wal.capacity_mb".into(), json!(self.wal_config.wal_capacity_mb));
        m.insert(
            "wal.segments_ahead".into(),
            json!(self.wal_config.wal_segments_ahead),
        );
        m.insert(
            "quantization.mode".into(),
            self.quantization_config
                .mode
                .map_or(Value::Null, |mode| json!(mode.as_str())),
        );
        m.insert(
            "quantization.rescore".into(),
            json!(self.quantization_config.rescore),
        );
        m.insert(
            "quantization.oversampling".into(),
            json!(self.quantization_config.oversampling),
        );
        m.insert(
            "quantization.ignore".into(),
            json!(self.quantization_config.ignore),
        );
        m.insert("strict_mode".into(), json!(self.strict_mode.enabled));
        m.insert("sparse.idf".into(), json!(self.sparse_config.idf));
        m.insert("sparse.fields".into(), json!(self.sparse_config.fields));
        for v in &self.vectors {
            m.insert(format!("vector.{}.dimension", v.name), json!(v.dimension));
            m.insert(
                format!("vector.{}.metric", v.name),
                json!(v.metric.canonical()),
            );
        }
        m
    }

    /// `default` | `explicit` provenance per config key (FR-090).
    pub fn config_provenance(&self) -> BTreeMap<String, String> {
        self.config_map()
            .keys()
            .map(|key| {
                let provenance = if self.explicit_config.contains(key) {
                    "explicit"
                } else {
                    "default"
                };
                (key.clone(), provenance.to_string())
            })
            .collect()
    }

    /// Describe the collection (FR-006/FR-090).
    pub fn describe(&self) -> CollectionDescription {
        CollectionDescription {
            namespace: self.namespace.clone(),
            name: self.name.clone(),
            vectors: self
                .vectors
                .iter()
                .map(|v| VectorDescription {
                    name: v.name.clone(),
                    dimension: v.dimension,
                    metric: v.metric.canonical().to_string(),
                    datatype: v.datatype.canonical().to_string(),
                    index: v.index.as_str().to_string(),
                    score_order: v.score_order().canonical().to_string(),
                    cosine_preprocessing: v.cosine_preprocessing,
                })
                .collect(),
            hnsw_config: self.hnsw_config.clone(),
            optimizer_config: self.optimizer_config.clone(),
            wal_config: self.wal_config.clone(),
            quantization_config: self.quantization_config.clone(),
            sparse_config: self.sparse_config.clone(),
            strict_mode: self.strict_mode.enabled,
            config: self.config_map(),
            config_provenance: self.config_provenance(),
        }
    }
}

fn config_value(key: &str, detail: &str) -> VectorError {
    VectorError::InvalidParameter {
        parameter: "config_value",
        detail: format!("{key}: {detail}"),
    }
}

fn as_usize(value: &Value, key: &str) -> Result<usize, VectorError> {
    value
        .as_u64()
        .map(|n| n as usize)
        .ok_or_else(|| config_value(key, "expects a non-negative integer"))
}

fn optional_usize(value: &Value, key: &str) -> Result<Option<usize>, VectorError> {
    if value.is_null() {
        Ok(None)
    } else {
        as_usize(value, key).map(Some)
    }
}

fn as_bool(value: &Value, key: &str) -> Result<bool, VectorError> {
    value
        .as_bool()
        .ok_or_else(|| config_value(key, "expects a boolean"))
}

fn as_f64(value: &Value, key: &str) -> Result<f64, VectorError> {
    value
        .as_f64()
        .ok_or_else(|| config_value(key, "expects a number"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::named_vector::IndexKind;

    fn spec() -> CollectionSpec {
        CollectionSpec::new("ns", "coll").with_vector(
            "dense",
            4,
            VectorMetric::Cosine,
            VectorDatatype::Float32,
            IndexKind::Plain,
        )
    }

    #[test]
    fn describe_reports_canonical_string_forms() {
        let coll = VectorCollection::from_spec(spec()).unwrap();
        let d = coll.describe();
        assert_eq!(d.vectors.len(), 1);
        let v = &d.vectors[0];
        assert_eq!(v.name, "dense");
        assert_eq!(v.dimension, 4);
        assert_eq!(v.metric, "cosine");
        assert_eq!(v.datatype, "float32");
        assert_eq!(v.index, "plain");
        assert_eq!(v.score_order, "larger_better");
    }

    #[test]
    fn a_dimension_mismatch_is_refused_before_storage() {
        let coll = VectorCollection::from_spec(spec()).unwrap();
        let bad = PointInput::new("x", "dense", vec![1.0, 2.0]);
        let err = coll.validate_input(&bad).unwrap_err();
        assert!(matches!(err, VectorError::DimensionMismatch { .. }));
        assert!(coll.store.is_empty());
    }

    #[test]
    fn a_collection_needs_at_least_one_named_vector() {
        assert!(VectorCollection::from_spec(CollectionSpec::new("ns", "empty")).is_err());
    }

    /// T064 (FR-090): describe reports value + default/explicit provenance; an
    /// unknown key is refused naming the key.
    #[test]
    fn describe_marks_default_vs_explicit() {
        let mut coll = VectorCollection::from_spec(spec()).unwrap();
        let d = coll.describe();
        assert_eq!(d.config["hnsw.m"], json!(16));
        assert_eq!(d.config_provenance["hnsw.m"], "default");

        coll.set_config("hnsw.m", &json!(48)).unwrap();
        let d = coll.describe();
        assert_eq!(d.config["hnsw.m"], json!(48));
        assert_eq!(d.config_provenance["hnsw.m"], "explicit");
        assert_eq!(d.config_provenance["hnsw.ef_construct"], "default");

        let err = coll.set_config("hnsw.bogus", &json!(1)).unwrap_err();
        assert!(err.to_string().contains("hnsw.bogus"), "{err}");
        // A frozen vector param is refused pointing at 010.
        let err = coll.set_config("vector.dense.dimension", &json!(8)).unwrap_err();
        assert!(matches!(err, VectorError::FieldChangeRefused { .. }));
    }

    /// T065 (FR-091): strict mode gates the unknown-vector rule.
    #[test]
    fn strict_mode_gates_unknown_vector_upsert() {
        let mut coll = VectorCollection::from_spec(spec()).unwrap();
        // Strict off: an unknown vector is permissively ignored.
        let input = PointInput::new("p", "ghost", vec![1.0, 2.0, 3.0, 4.0]);
        assert!(coll.validate_input(&input).unwrap().is_none());
        // Strict on: refused naming the constraint.
        coll.strict_mode.enabled = true;
        let err = coll.validate_input(&input).unwrap_err();
        assert!(matches!(err, VectorError::StrictViolation { rule: "unknown_vector", .. }));
    }

    #[test]
    fn snapshot_round_trips_through_a_new_collection() {
        let mut coll = VectorCollection::from_spec(spec()).unwrap();
        coll.set_config("hnsw.m", &json!(20)).unwrap();
        let inputs = vec![
            PointInput::new("p1", "dense", vec![1.0, 0.0, 0.0, 0.0]).with_payload(json!({"g": "a"})),
            PointInput::new("p2", "dense", vec![0.0, 1.0, 0.0, 0.0]),
        ];
        for input in inputs {
            let value = coll.validate_input(&input).unwrap().unwrap();
            coll.apply_input(input, value);
        }
        let snap = coll.snapshot();
        let restored = VectorCollection::from_snapshot(&snap, "copy".into()).unwrap();
        assert_eq!(restored.store.len(), coll.store.len());
        assert_eq!(restored.describe().config, coll.describe().config);
        assert_eq!(restored.describe().config_provenance, coll.describe().config_provenance);
    }
}
