//! Vector operation descriptors (020 T013/T019; FR-006).
//!
//! The capability metadata itself lives in `spacestorage_types::descriptor`
//! (shared with `crates/query`, which must answer capability queries without a
//! query → vector dependency cycle). This module re-exports it and adds the
//! engine-facing accessors: every vector op's `OperationSpec` is answered from
//! metadata **without reading data**.

pub use spacestorage_types::descriptor::{
    vector_operation_spec, CostClass, OpKind, OperationSpec, Ordering, VECTOR_OPERATION_SPECS,
    VECTOR_OPERATIONS,
};

/// All vector operation descriptors (nearest / filtered_knn / knn).
pub fn vector_operations() -> &'static [OperationSpec] {
    VECTOR_OPERATION_SPECS
}

/// Describe one vector op by name (case-insensitive); `None` when unknown.
pub fn describe_operation(name: &str) -> Option<&'static OperationSpec> {
    vector_operation_spec(name)
}

/// Whether a named operation is registered on the vector collection.
pub fn is_vector_operation(name: &str) -> bool {
    VECTOR_OPERATIONS
        .iter()
        .any(|op| op.eq_ignore_ascii_case(name))
}

/// The registered operation names, in registration order.
pub fn vector_operation_names() -> Vec<&'static str> {
    VECTOR_OPERATION_SPECS.iter().map(|s| s.name).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// T013 (FR-006): each vector op's `OperationSpec` is answered from metadata
    /// alone — name/kind/inputs/outputs/native/ordering/filtering/cost_class.
    #[test]
    fn each_vector_operation_spec_is_metadata_only() {
        assert_eq!(vector_operation_names(), vec!["nearest", "filtered_knn", "knn"]);
        for spec in vector_operations() {
            assert_eq!(spec.kind, OpKind::Read);
            assert!(spec.native, "{} native", spec.name);
            assert_eq!(spec.ordering, Ordering::ByScore, "{} ordering", spec.name);
            assert!(!spec.inputs.is_empty(), "{} inputs", spec.name);
            assert!(!spec.outputs.is_empty(), "{} outputs", spec.name);
            assert_eq!(spec.cost_class, CostClass::Ann, "{} cost", spec.name);
        }
        assert!(!describe_operation("nearest").unwrap().filtering);
        assert!(describe_operation("filtered_knn").unwrap().filtering);
        assert!(describe_operation("knn").unwrap().filtering);
        assert!(describe_operation("does_not_exist").is_none());
    }

    #[test]
    fn operation_lookup_is_case_insensitive_and_registry_is_stable() {
        assert!(is_vector_operation("NEAREST"));
        assert!(describe_operation("KNN").is_some());
        assert!(!is_vector_operation("listen"));
    }
}
