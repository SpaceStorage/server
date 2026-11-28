//! Vector extension inventory (020) registered through the `003` extension path
//! (`003` FR-045–FR-049). Additive: registering these items never mutates a
//! baseline descriptor or the baseline type count (FR-154 / SC-008).
//!
//! The two containers (`vector_collection` L2 Abstraction, `vector_search` L3
//! StorageModel) are inserted into the `TypeCatalog` by
//! [`crate::catalog::TypeCatalog::register_vector_extension`]. The datatype /
//! metric / quantization / payload-index / query-op / optimizer-knob registries
//! are published here as the engine's canonical inventory (read by conformance
//! and the capability-table generator) without inflating the type-descriptor
//! count.

use crate::descriptor::{Kind, Level, OperationSpec, TypeDescriptor, VECTOR_OPERATION_SPECS};

/// Canonical machine name of the vector collection container (L2 Abstraction).
pub const VECTOR_COLLECTION_TYPE: &str = "vector_collection";
/// Canonical machine name of the vector search storage model (L3).
pub const VECTOR_SEARCH_TYPE: &str = "vector_search";

/// Registered vector datatypes (FR-021). `packed` is an index representation (R32).
pub const VECTOR_DATATYPES: &[&str] = &["float32", "float16", "uint8"];
/// Registered distance metrics (FR-030). Aliases `l2`/`inner_product`/`l1` normalise.
pub const VECTOR_METRICS: &[&str] = &["cosine", "euclid", "dot", "manhattan"];
/// Registered quantization modes (FR-050).
pub const VECTOR_QUANTIZATION_MODES: &[&str] = &["scalar_int8", "product", "binary", "packed"];
/// Registered payload-index kinds (FR-060).
pub const VECTOR_PAYLOAD_INDEX_KINDS: &[&str] = &[
    "keyword",
    "integer",
    "float",
    "geo",
    "datetime",
    "fulltext_bm25",
    "bool",
    "uuid",
    "null",
    "facet",
];
/// Registered vector query operations (FR-070–FR-075). The internal three are
/// already carried by [`VECTOR_OPERATION_SPECS`]; the Query-API surface is
/// additive from Phase 9.
pub const VECTOR_QUERY_OPERATIONS: &[&str] = &[
    "nearest",
    "filtered_knn",
    "knn",
    "scroll",
    "count",
    "retrieve",
    "facet",
];
/// Registered optimizer knobs (FR-094).
pub const VECTOR_OPTIMIZER_KNOBS: &[&str] = &[
    "indexing_threshold",
    "memmap_threshold",
    "deleted_threshold",
    "max_segment_size",
    "max_segment_count",
    "vacuum",
];

/// The vector extension's registered inventory, answered without reading data.
#[derive(Debug, Clone, Copy)]
pub struct VectorRegistry {
    pub datatypes: &'static [&'static str],
    pub metrics: &'static [&'static str],
    pub quantization_modes: &'static [&'static str],
    pub payload_index_kinds: &'static [&'static str],
    pub query_operations: &'static [&'static str],
    pub optimizer_knobs: &'static [&'static str],
    pub operations: &'static [OperationSpec],
}

impl VectorRegistry {
    pub const fn canonical() -> Self {
        Self {
            datatypes: VECTOR_DATATYPES,
            metrics: VECTOR_METRICS,
            quantization_modes: VECTOR_QUANTIZATION_MODES,
            payload_index_kinds: VECTOR_PAYLOAD_INDEX_KINDS,
            query_operations: VECTOR_QUERY_OPERATIONS,
            optimizer_knobs: VECTOR_OPTIMIZER_KNOBS,
            operations: VECTOR_OPERATION_SPECS,
        }
    }
}

impl Default for VectorRegistry {
    fn default() -> Self {
        Self::canonical()
    }
}

/// The `vector_collection` container descriptor (L2 Abstraction). Carries the
/// registered vector operation set so `crates/query` can dispatch by container
/// type without a query → vector cycle.
pub fn vector_collection_descriptor() -> TypeDescriptor {
    TypeDescriptor {
        name: VECTOR_COLLECTION_TYPE.into(),
        display_name: "Vector Collection".into(),
        level: Level::L2,
        kind: Kind::Abstraction,
        multi_active: false,
        schema_required: false,
        snapshot_capable: false,
        introduced_in: crate::descriptor::ProductVersion::FIRST_BINARY,
        operations: VECTOR_OPERATION_SPECS.iter().map(|s| s.name).collect(),
        standard_error: None,
        canonical_version: 1,
        ann: None,
    }
}

/// The `vector_search` storage-model descriptor (L3). `schema_required = true`,
/// `snapshot_capable = true` (contract §1).
pub fn vector_search_descriptor() -> TypeDescriptor {
    TypeDescriptor {
        name: VECTOR_SEARCH_TYPE.into(),
        display_name: "Vector Search".into(),
        level: Level::L3,
        kind: Kind::StorageModel,
        multi_active: false,
        schema_required: true,
        snapshot_capable: true,
        introduced_in: crate::descriptor::ProductVersion::FIRST_BINARY,
        operations: VECTOR_OPERATION_SPECS.iter().map(|s| s.name).collect(),
        standard_error: None,
        canonical_version: 1,
        ann: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_lists_every_declared_inventory_family() {
        let r = VectorRegistry::canonical();
        assert_eq!(r.datatypes, VECTOR_DATATYPES);
        assert_eq!(r.metrics, VECTOR_METRICS);
        assert_eq!(r.quantization_modes, VECTOR_QUANTIZATION_MODES);
        assert_eq!(r.payload_index_kinds.len(), 10);
        assert!(r.query_operations.contains(&"nearest"));
        assert!(r.optimizer_knobs.contains(&"vacuum"));
        assert_eq!(r.operations.len(), 3);
    }

    #[test]
    fn container_descriptors_match_the_contract() {
        let c = vector_collection_descriptor();
        assert_eq!(c.level, Level::L2);
        assert_eq!(c.kind, Kind::Abstraction);
        assert!(!c.schema_required);
        assert_eq!(c.operations, vec!["nearest", "filtered_knn", "knn"]);

        let s = vector_search_descriptor();
        assert_eq!(s.level, Level::L3);
        assert_eq!(s.kind, Kind::StorageModel);
        assert!(s.schema_required);
        assert!(s.snapshot_capable);
    }
}
