//! Type level / kind / descriptor (003 foundational subset), plus the additive
//! vector capability-descriptor seam (`OperationSpec`, ANN descriptors) used by
//! 020. The metadata lives here so `crates/query` can answer capability queries
//! without a query → vector dependency cycle.

pub use spacestorage_compat::ProductVersion;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    L0,
    L1,
    L2,
    L3,
    L4,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    DataStructure,
    StoragePrimitive,
    StorageLayout,
    SharedCapability,
    Abstraction,
    StorageModel,
    Composition,
}

impl Kind {
    pub fn creatable(self) -> bool {
        matches!(
            self,
            Self::DataStructure | Self::Abstraction | Self::StorageModel | Self::Composition
        )
    }
}

/// ANN-capability descriptor for L0 primitives (`hnsw`/`scann`/`kd_tree`/`vector`).
/// Carries the ANN operation set and its parameters so a capability query is
/// answered from metadata without reading data (020 FR-006/FR-008).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnnDescriptor {
    /// Primitive kind: `hnsw` | `scann` | `kd_tree` | `vector`.
    pub kind: &'static str,
    /// Registered ANN operation set (build/search/insert/…).
    pub operations: Vec<&'static str>,
    /// ANN build/search parameters (e.g. `m`, `ef_construct`, `full_scan_threshold`).
    pub params: Vec<&'static str>,
}

/// Operation kind for an `OperationSpec` (020 FR-006).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpKind {
    Read,
    Write,
    Admin,
}

/// Result ordering guarantee a vector operation carries (020 FR-006/FR-031).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ordering {
    /// No ordering guarantee.
    None,
    /// Ordered by score in the metric's native order (`by_score`).
    ByScore,
    /// Ordered by timestamp ascending (`021` additive `by_time`).
    ByTime,
}

/// Relative cost class for planner index selection (020 FR-006).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CostClass {
    Cheap,
    Linear,
    Log,
    Ann,
}

/// Capability descriptor for one operation. Answered from metadata without
/// reading data (020 FR-006 / `003` FR-045).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OperationSpec {
    pub name: &'static str,
    pub kind: OpKind,
    pub inputs: &'static [&'static str],
    pub outputs: &'static [&'static str],
    /// Handled natively by the engine (no dialect translation required).
    pub native: bool,
    pub ordering: Ordering,
    /// Whether the op accepts a payload filter.
    pub filtering: bool,
    pub cost_class: CostClass,
}

/// The three internal vector operations (020 contracts/vector-operations.md §1).
pub const VECTOR_OPERATIONS: &[&str] = &["nearest", "filtered_knn", "knn"];

/// Capability descriptors for the vector operations (FR-006). `nearest` ≡ `knn`
/// with no filter; `filtered_knn` ≡ `knn` with a filter. Distinct descriptors so
/// the planner/capability table can express exactly which ordering/filtering
/// guarantee each carries.
pub const VECTOR_OPERATION_SPECS: &[OperationSpec] = &[
    OperationSpec {
        name: "nearest",
        kind: OpKind::Read,
        inputs: &["vector_search/knn_args"],
        outputs: &["vector_search/result"],
        native: true,
        ordering: Ordering::ByScore,
        filtering: false,
        cost_class: CostClass::Ann,
    },
    OperationSpec {
        name: "filtered_knn",
        kind: OpKind::Read,
        inputs: &["vector_search/knn_args", "filter"],
        outputs: &["vector_search/result"],
        native: true,
        ordering: Ordering::ByScore,
        filtering: true,
        cost_class: CostClass::Ann,
    },
    OperationSpec {
        name: "knn",
        kind: OpKind::Read,
        inputs: &["vector_search/knn_args"],
        outputs: &["vector_search/result"],
        native: true,
        ordering: Ordering::ByScore,
        filtering: true,
        cost_class: CostClass::Ann,
    },
];

/// Look up a vector operation's capability descriptor without reading data.
pub fn vector_operation_spec(name: &str) -> Option<&'static OperationSpec> {
    VECTOR_OPERATION_SPECS
        .iter()
        .find(|s| s.name.eq_ignore_ascii_case(name))
}

#[derive(Debug, Clone)]
pub struct TypeDescriptor {
    pub name: String,
    pub display_name: String,
    pub level: Level,
    pub kind: Kind,
    /// FR-024b: default off; ordered/log types forced off.
    pub multi_active: bool,
    pub schema_required: bool,
    /// FR-006 / 015: SNAPSHOT isolation allowed when true.
    /// Relational Table + Document Store default true; K/V Store and new types false.
    pub snapshot_capable: bool,
    /// Product major that introduced this type (015 R13). Default 1 for first-binary types.
    pub introduced_in: ProductVersion,
    /// Registered operation set (`003` FR-045 extension metadata). Empty for
    /// baseline descriptors; populated for registered extensions such as
    /// `hyperloglog` (`017`). Never changes a baseline descriptor.
    pub operations: Vec<&'static str>,
    /// Documented standard error for approximate types (`1.04/sqrt(2^precision)`
    /// for `hyperloglog`). `None` for exact types.
    pub standard_error: Option<&'static str>,
    /// Canonical representation version (`003` FR-045); defaults to 1.
    pub canonical_version: u32,
    /// Additive ANN-capability descriptor for vector primitives (020 FR-008).
    /// `None` for every baseline descriptor.
    pub ann: Option<AnnDescriptor>,
}

impl TypeDescriptor {
    pub fn l3_model(name: &str, display: &str, schema_required: bool) -> Self {
        let snapshot_capable = matches!(name, "relational_table" | "document_store");
        Self {
            name: name.into(),
            display_name: display.into(),
            level: Level::L3,
            kind: Kind::StorageModel,
            multi_active: false,
            schema_required,
            snapshot_capable,
            introduced_in: ProductVersion::FIRST_BINARY,
            operations: Vec::new(),
            standard_error: None,
            canonical_version: 1,
            ann: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vector_operation_specs_are_complete_and_metadata_only() {
        assert_eq!(VECTOR_OPERATIONS, &["nearest", "filtered_knn", "knn"]);
        for name in VECTOR_OPERATIONS {
            let spec = vector_operation_spec(name).unwrap_or_else(|| panic!("{name} spec"));
            assert_eq!(spec.kind, OpKind::Read);
            assert!(spec.native);
            assert_eq!(spec.ordering, Ordering::ByScore);
            assert!(!spec.inputs.is_empty());
            assert!(!spec.outputs.is_empty());
        }
        assert!(!vector_operation_spec("nearest").unwrap().filtering);
        assert!(vector_operation_spec("filtered_knn").unwrap().filtering);
        assert!(vector_operation_spec("knn").unwrap().filtering);
        assert!(vector_operation_spec("nope").is_none());
    }

    #[test]
    fn ordering_by_time_is_additive_beside_by_score() {
        // The baseline variants keep their meaning; `ByTime` is a new variant.
        assert_ne!(Ordering::ByTime, Ordering::ByScore);
        assert_ne!(Ordering::ByTime, Ordering::None);
        assert_eq!(Ordering::ByScore, Ordering::ByScore);
        // A baseline descriptor is unaffected by the additive variant.
        for spec in VECTOR_OPERATION_SPECS {
            assert_eq!(spec.ordering, Ordering::ByScore);
        }
    }
}
