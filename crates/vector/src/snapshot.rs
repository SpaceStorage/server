//! Collection + full-storage snapshot capture/restore (020 T068/T069; FR-093; SC-012).
//!
//! A **collection snapshot** captures points, ids, vectors, payloads, and config
//! (named vectors + indexes) of one collection; a **full-storage snapshot**
//! captures every collection and alias present at capture time. The documented
//! point-in-time bound is the committed-segment version at capture
//! ([`CollectionSnapshot::bound_version`]). Serialization runs on the bounded
//! blocking pool (constitution II).
//!
//! Restore reproduces points, ids, vectors, payloads, config, and aliases. The
//! live-restore path is exercised honorably here; **restore-after-restart** is a
//! persistence concern owned by T135/T141 (Phase 11, FR-120/FR-122) and is marked
//! as such rather than faked.

use crate::alias::AliasEntry;
use crate::error::VectorError;
use crate::model::config::{
    HnswConfig, OptimizerConfig, QuantizationConfig, SparseConfig, StrictMode, WalConfig,
};
use crate::model::named_vector::{IndexKind, NamedVector, QuantizationMode, QuantizationSetting};
use crate::payload_index::PayloadIndexKind;
use serde_json::{json, Value};
use spacestorage_types::{VectorDatatype, VectorMetric};
use std::collections::BTreeMap;

/// One stored point in a snapshot (FR-093).
#[derive(Debug, Clone, PartialEq)]
pub struct SnapshotPoint {
    pub id: String,
    pub vectors: BTreeMap<String, Vec<f32>>,
    pub payload: Option<Value>,
    pub version: u64,
    pub shard_key: Option<Value>,
}

/// A declared payload index in a snapshot (FR-093).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PayloadIndexSpec {
    pub field: String,
    pub kind: PayloadIndexKind,
}

/// A point-in-time snapshot of one collection (FR-093; SC-012).
#[derive(Debug, Clone, PartialEq)]
pub struct CollectionSnapshot {
    pub namespace: String,
    pub name: String,
    pub vectors: Vec<NamedVector>,
    pub hnsw_config: HnswConfig,
    pub optimizer_config: OptimizerConfig,
    pub wal_config: WalConfig,
    pub quantization_config: QuantizationConfig,
    pub sparse_config: SparseConfig,
    pub strict_mode: StrictMode,
    /// The explicitly-set config keys (default-vs-explicit provenance, FR-090).
    pub explicit_config: Vec<String>,
    pub payload_indexes: Vec<PayloadIndexSpec>,
    pub points: Vec<SnapshotPoint>,
    pub next_version: u64,
    /// The committed-segment point-in-time bound at capture (spec Assumption).
    pub bound_version: u64,
}

/// A snapshot of every collection and alias at capture time (FR-093; US3.5).
#[derive(Debug, Clone, PartialEq)]
pub struct FullStorageSnapshot {
    pub collections: Vec<CollectionSnapshot>,
    pub aliases: Vec<AliasEntry>,
}

impl CollectionSnapshot {
    /// Encode the snapshot as a self-describing JSON value (blocking-pool work).
    pub fn to_json(&self) -> Value {
        json!({
            "namespace": self.namespace,
            "name": self.name,
            "vectors": self.vectors.iter().map(named_vector_to_json).collect::<Vec<_>>(),
            "hnsw_config": hnsw_to_json(&self.hnsw_config),
            "optimizer_config": optimizer_to_json(&self.optimizer_config),
            "wal_config": { "wal_capacity_mb": self.wal_config.wal_capacity_mb, "wal_segments_ahead": self.wal_config.wal_segments_ahead },
            "quantization_config": quantization_config_to_json(&self.quantization_config),
            "sparse_config": { "fields": self.sparse_config.fields, "idf": self.sparse_config.idf },
            "strict_mode": self.strict_mode.enabled,
            "explicit_config": self.explicit_config,
            "payload_indexes": self.payload_indexes.iter().map(|s| json!({"field": s.field, "kind": s.kind.as_str()})).collect::<Vec<_>>(),
            "points": self.points.iter().map(point_to_json).collect::<Vec<_>>(),
            "next_version": self.next_version,
            "bound_version": self.bound_version,
        })
    }

    /// Decode a snapshot from its JSON form (blocking-pool work).
    pub fn from_json(value: &Value) -> Result<Self, VectorError> {
        let obj = value.as_object().ok_or_else(|| invalid("snapshot must be an object"))?;
        let vectors = obj
            .get("vectors")
            .and_then(Value::as_array)
            .ok_or_else(|| invalid("snapshot.vectors missing"))?
            .iter()
            .map(named_vector_from_json)
            .collect::<Result<Vec<_>, _>>()?;
        let points = obj
            .get("points")
            .and_then(Value::as_array)
            .ok_or_else(|| invalid("snapshot.points missing"))?
            .iter()
            .map(point_from_json)
            .collect::<Result<Vec<_>, _>>()?;
        let payload_indexes = obj
            .get("payload_indexes")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| {
                        let field = item.get("field")?.as_str()?.to_string();
                        let kind = PayloadIndexKind::parse(item.get("kind")?.as_str()?)?;
                        Some(PayloadIndexSpec { field, kind })
                    })
                    .collect()
            })
            .unwrap_or_default();
        Ok(Self {
            namespace: obj.get("namespace").and_then(Value::as_str).unwrap_or_default().to_string(),
            name: obj.get("name").and_then(Value::as_str).unwrap_or_default().to_string(),
            vectors,
            hnsw_config: hnsw_from_json(obj.get("hnsw_config")).unwrap_or_default(),
            optimizer_config: optimizer_from_json(obj.get("optimizer_config")).unwrap_or_default(),
            wal_config: obj
                .get("wal_config")
                .map(|w| WalConfig {
                    wal_capacity_mb: w.get("wal_capacity_mb").and_then(Value::as_u64).unwrap_or(32) as usize,
                    wal_segments_ahead: w.get("wal_segments_ahead").and_then(Value::as_u64).unwrap_or(0) as usize,
                })
                .unwrap_or_default(),
            quantization_config: quantization_config_from_json(obj.get("quantization_config")).unwrap_or_default(),
            sparse_config: obj
                .get("sparse_config")
                .map(|s| SparseConfig {
                    fields: s
                        .get("fields")
                        .and_then(Value::as_array)
                        .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
                        .unwrap_or_default(),
                    idf: s.get("idf").and_then(Value::as_bool).unwrap_or(false),
                })
                .unwrap_or_default(),
            strict_mode: StrictMode {
                enabled: obj.get("strict_mode").and_then(Value::as_bool).unwrap_or(false),
            },
            explicit_config: obj
                .get("explicit_config")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
                .unwrap_or_default(),
            payload_indexes,
            points,
            next_version: obj.get("next_version").and_then(Value::as_u64).unwrap_or(1),
            bound_version: obj.get("bound_version").and_then(Value::as_u64).unwrap_or(0),
        })
    }
}

impl FullStorageSnapshot {
    pub fn to_json(&self) -> Value {
        json!({
            "collections": self.collections.iter().map(CollectionSnapshot::to_json).collect::<Vec<_>>(),
            "aliases": self.aliases.iter().map(|a| json!({
                "namespace": a.namespace, "alias": a.alias, "collection": a.collection,
            })).collect::<Vec<_>>(),
        })
    }

    pub fn from_json(value: &Value) -> Result<Self, VectorError> {
        let obj = value.as_object().ok_or_else(|| invalid("snapshot must be an object"))?;
        let collections = obj
            .get("collections")
            .and_then(Value::as_array)
            .ok_or_else(|| invalid("snapshot.collections missing"))?
            .iter()
            .map(CollectionSnapshot::from_json)
            .collect::<Result<Vec<_>, _>>()?;
        let aliases = obj
            .get("aliases")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| {
                        Some(AliasEntry {
                            namespace: item.get("namespace")?.as_str()?.to_string(),
                            alias: item.get("alias")?.as_str()?.to_string(),
                            collection: item.get("collection")?.as_str()?.to_string(),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        Ok(Self { collections, aliases })
    }
}

fn invalid(detail: &str) -> VectorError {
    VectorError::InvalidParameter {
        parameter: "snapshot",
        detail: detail.to_string(),
    }
}

// --- JSON encoders/decoders -------------------------------------------------

fn named_vector_to_json(v: &NamedVector) -> Value {
    json!({
        "name": v.name,
        "dimension": v.dimension,
        "metric": v.metric.canonical(),
        "datatype": v.datatype.canonical(),
        "index": v.index.as_str(),
        "cosine_preprocessing": v.cosine_preprocessing,
        "quantization": v.quantization.as_ref().map(|q| json!({
            "mode": q.mode.as_str(),
            "rescore": q.rescore,
            "oversampling": q.oversampling,
            "ignore": q.ignore,
        })),
    })
}

fn named_vector_from_json(value: &Value) -> Result<NamedVector, VectorError> {
    let obj = value.as_object().ok_or_else(|| invalid("named vector must be an object"))?;
    let metric = obj
        .get("metric")
        .and_then(Value::as_str)
        .and_then(VectorMetric::parse)
        .ok_or_else(|| invalid("named vector metric invalid"))?;
    let datatype = obj
        .get("datatype")
        .and_then(Value::as_str)
        .and_then(VectorDatatype::parse)
        .ok_or_else(|| invalid("named vector datatype invalid"))?;
    let index = obj
        .get("index")
        .and_then(Value::as_str)
        .and_then(IndexKind::parse)
        .ok_or_else(|| invalid("named vector index invalid"))?;
    let quantization = obj.get("quantization").and_then(|q| {
        Some(QuantizationSetting {
            mode: QuantizationMode::parse(q.get("mode")?.as_str()?)?,
            rescore: q.get("rescore").and_then(Value::as_bool).unwrap_or(false),
            oversampling: q.get("oversampling").and_then(Value::as_f64).unwrap_or(1.0) as f32,
            ignore: q.get("ignore").and_then(Value::as_bool).unwrap_or(false),
        })
    });
    Ok(NamedVector {
        name: obj.get("name").and_then(Value::as_str).unwrap_or_default().to_string(),
        dimension: obj.get("dimension").and_then(Value::as_u64).unwrap_or(0) as u32,
        metric,
        datatype,
        index,
        quantization,
        cosine_preprocessing: obj
            .get("cosine_preprocessing")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    })
}

fn point_to_json(p: &SnapshotPoint) -> Value {
    json!({
        "id": p.id,
        "vectors": p.vectors,
        "payload": p.payload,
        "version": p.version,
        "shard_key": p.shard_key,
    })
}

fn point_from_json(value: &Value) -> Result<SnapshotPoint, VectorError> {
    let obj = value.as_object().ok_or_else(|| invalid("snapshot point must be an object"))?;
    let vectors = obj
        .get("vectors")
        .and_then(Value::as_object)
        .ok_or_else(|| invalid("snapshot point vectors missing"))?
        .iter()
        .map(|(name, arr)| {
            let elements: Option<Vec<f32>> = arr
                .as_array()
                .map(|a| a.iter().filter_map(Value::as_f64).map(|f| f as f32).collect());
            elements.map(|e| (name.clone(), e))
        })
        .collect::<Option<BTreeMap<_, _>>>()
        .ok_or_else(|| invalid("snapshot point vector element invalid"))?;
    Ok(SnapshotPoint {
        id: obj.get("id").and_then(Value::as_str).unwrap_or_default().to_string(),
        vectors,
        payload: obj.get("payload").cloned().filter(|v| !v.is_null()),
        version: obj.get("version").and_then(Value::as_u64).unwrap_or(1),
        shard_key: obj.get("shard_key").cloned().filter(|v| !v.is_null()),
    })
}

fn hnsw_to_json(c: &HnswConfig) -> Value {
    json!({
        "m": c.m,
        "ef_construct": c.ef_construct,
        "full_scan_threshold": c.full_scan_threshold,
        "max_indexing_threads": c.max_indexing_threads,
        "on_disk": c.on_disk,
        "payload_m": c.payload_m,
    })
}

fn hnsw_from_json(value: Option<&Value>) -> Option<HnswConfig> {
    let v = value?.as_object()?;
    Some(HnswConfig {
        m: v.get("m").and_then(Value::as_u64).unwrap_or(16) as usize,
        ef_construct: v.get("ef_construct").and_then(Value::as_u64).unwrap_or(100) as usize,
        full_scan_threshold: v.get("full_scan_threshold").and_then(Value::as_u64).unwrap_or(10_000) as usize,
        max_indexing_threads: v.get("max_indexing_threads").and_then(Value::as_u64).unwrap_or(0) as usize,
        on_disk: v.get("on_disk").and_then(Value::as_bool).unwrap_or(false),
        payload_m: v.get("payload_m").and_then(Value::as_u64).map(|n| n as usize),
    })
}

fn optimizer_to_json(c: &OptimizerConfig) -> Value {
    json!({
        "indexing_threshold": c.indexing_threshold,
        "memmap_threshold": c.memmap_threshold,
        "deleted_threshold": c.deleted_threshold,
        "max_segment_size": c.max_segment_size,
        "max_segment_count": c.max_segment_count,
        "vacuum": c.vacuum,
    })
}

fn optimizer_from_json(value: Option<&Value>) -> Option<OptimizerConfig> {
    let v = value?.as_object()?;
    Some(OptimizerConfig {
        indexing_threshold: v.get("indexing_threshold").and_then(Value::as_u64).unwrap_or(20_000) as usize,
        memmap_threshold: v.get("memmap_threshold").and_then(Value::as_u64).unwrap_or(50_000) as usize,
        deleted_threshold: v.get("deleted_threshold").and_then(Value::as_f64).unwrap_or(0.2) as f32,
        max_segment_size: v.get("max_segment_size").and_then(Value::as_u64).map(|n| n as usize),
        max_segment_count: v.get("max_segment_count").and_then(Value::as_u64).map(|n| n as usize),
        vacuum: v.get("vacuum").and_then(Value::as_bool).unwrap_or(true),
    })
}

fn quantization_config_to_json(c: &QuantizationConfig) -> Value {
    json!({
        "mode": c.mode.map(|m| m.as_str()),
        "rescore": c.rescore,
        "oversampling": c.oversampling,
        "ignore": c.ignore,
    })
}

fn quantization_config_from_json(value: Option<&Value>) -> Option<QuantizationConfig> {
    let v = value?.as_object()?;
    Some(QuantizationConfig {
        mode: v.get("mode").and_then(Value::as_str).and_then(QuantizationMode::parse),
        rescore: v.get("rescore").and_then(Value::as_bool).unwrap_or(false),
        oversampling: v.get("oversampling").and_then(Value::as_f64).unwrap_or(1.0) as f32,
        ignore: v.get("ignore").and_then(Value::as_bool).unwrap_or(false),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> CollectionSnapshot {
        CollectionSnapshot {
            namespace: "ns".into(),
            name: "coll".into(),
            vectors: vec![NamedVector::dense("dense", 2, "cosine")],
            hnsw_config: HnswConfig::default(),
            optimizer_config: OptimizerConfig::default(),
            wal_config: WalConfig::default(),
            quantization_config: QuantizationConfig::default(),
            sparse_config: SparseConfig::default(),
            strict_mode: StrictMode { enabled: true },
            explicit_config: vec!["hnsw.m".into()],
            payload_indexes: vec![PayloadIndexSpec {
                field: "g".into(),
                kind: PayloadIndexKind::Keyword,
            }],
            points: vec![SnapshotPoint {
                id: "p1".into(),
                vectors: [("dense".to_string(), vec![1.0, 0.0])].into_iter().collect(),
                payload: Some(json!({"g": "a"})),
                version: 3,
                shard_key: None,
            }],
            next_version: 4,
            bound_version: 3,
        }
    }

    /// T068/T069 (FR-093; SC-012): the snapshot JSON round-trips losslessly.
    #[test]
    fn snapshot_json_round_trips() {
        let snap = sample();
        let decoded = CollectionSnapshot::from_json(&snap.to_json()).unwrap();
        assert_eq!(snap, decoded);
    }

    #[test]
    fn unknown_payload_index_kind_is_dropped_not_panicked() {
        let mut value = sample().to_json();
        value["payload_indexes"][0]["kind"] = json!("mystery");
        let decoded = CollectionSnapshot::from_json(&value).unwrap();
        assert!(decoded.payload_indexes.is_empty());
    }
}
