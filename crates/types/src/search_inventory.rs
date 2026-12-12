//! Search extension inventory (023) registered through the `003` extension path
//! (`003` FR-045–FR-049, `023` FR-OS-002/FR-OS-006, `research.md` R13).
//!
//! R13 is authoritative for the Increment-1 op split: `search_index` (L3
//! StorageModel) declares exactly `search|mget|bulk|update_by_query|delete_by_query`
//! and `document_index` (L2 Abstraction) declares exactly `read|write|delete`.
//! Per-document CRUD lives in the engine/route layer, not in these descriptors.
//! Registration is additive: no baseline descriptor changes and the baseline type
//! count is untouched.

use crate::descriptor::{Kind, Level, ProductVersion, TypeDescriptor};

/// Canonical machine name of the L3 search-index model.
pub const SEARCH_INDEX_TYPE: &str = "search_index";
/// Canonical machine name of the L2 document-index abstraction.
pub const DOCUMENT_INDEX_TYPE: &str = "document_index";

/// The `search_index` operation set (`research.md` R13), in declared order.
pub const SEARCH_INDEX_OPERATIONS: &[&str] = &[
    "search",
    "mget",
    "bulk",
    "update_by_query",
    "delete_by_query",
];

/// The `document_index` operation set (`research.md` R13).
pub const DOCUMENT_INDEX_OPERATIONS: &[&str] = &["read", "write", "delete"];

/// The `search_index` L3 StorageModel descriptor.
pub fn search_index_descriptor() -> TypeDescriptor {
    TypeDescriptor {
        name: SEARCH_INDEX_TYPE.into(),
        display_name: "Search Index".into(),
        level: Level::L3,
        kind: Kind::StorageModel,
        multi_active: false,
        schema_required: true,
        snapshot_capable: true,
        introduced_in: ProductVersion::COMPLETE_PRODUCT,
        operations: SEARCH_INDEX_OPERATIONS.to_vec(),
        standard_error: None,
        canonical_version: 1,
        ann: None,
    }
}

/// The `document_index` L2 Abstraction descriptor.
pub fn document_index_descriptor() -> TypeDescriptor {
    TypeDescriptor {
        name: DOCUMENT_INDEX_TYPE.into(),
        display_name: "Document Index".into(),
        level: Level::L2,
        kind: Kind::Abstraction,
        multi_active: false,
        schema_required: false,
        snapshot_capable: true,
        introduced_in: ProductVersion::COMPLETE_PRODUCT,
        operations: DOCUMENT_INDEX_OPERATIONS.to_vec(),
        standard_error: None,
        canonical_version: 1,
        ann: None,
    }
}

/// Every descriptor the search extension registers, in a stable order.
pub fn search_descriptors() -> [TypeDescriptor; 2] {
    [search_index_descriptor(), document_index_descriptor()]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::TypeCatalog;
    use crate::descriptor::{Kind, Level, ProductVersion};

    /// T007: both descriptors carry exactly R13's level, kind, flags and ops.
    #[test]
    fn descriptors_match_r13() {
        let search = search_index_descriptor();
        assert_eq!(search.name, "search_index");
        assert_eq!(search.level, Level::L3);
        assert_eq!(search.kind, Kind::StorageModel);
        assert!(search.schema_required);
        assert!(search.snapshot_capable);
        assert_eq!(search.introduced_in, ProductVersion::COMPLETE_PRODUCT);
        assert_eq!(
            search.operations,
            vec![
                "search",
                "mget",
                "bulk",
                "update_by_query",
                "delete_by_query"
            ]
        );
        assert_eq!(search.canonical_version, 1);

        let document = document_index_descriptor();
        assert_eq!(document.name, "document_index");
        assert_eq!(document.level, Level::L2);
        assert_eq!(document.kind, Kind::Abstraction);
        assert!(!document.schema_required);
        assert!(document.snapshot_capable);
        assert_eq!(document.introduced_in, ProductVersion::COMPLETE_PRODUCT);
        assert_eq!(document.operations, vec!["read", "write", "delete"]);
        assert_eq!(document.canonical_version, 1);
    }

    /// T007: the descriptors are not part of the first-binary catalog.
    #[test]
    fn first_binary_does_not_register_search() {
        let first = TypeCatalog::first_binary();
        assert!(first.get("search_index").is_none());
        assert!(first.get("document_index").is_none());
        assert!(
            TypeCatalog::complete_product_base()
                .get("search_index")
                .is_none()
        );
    }

    /// T008: the registry contains exactly the two search descriptors.
    #[test]
    fn search_registry_is_exactly_the_two_descriptors() {
        let registry = TypeCatalog::search_registry();
        assert_eq!(registry.len(), 2);
        assert!(registry.get("search_index").is_some());
        assert!(registry.get("document_index").is_some());
    }
}
