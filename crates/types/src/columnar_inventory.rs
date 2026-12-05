//! Columnar extension inventory (`025`) registered through the `003` extension
//! path. Like the vector and time-series extensions, registration is additive:
//! `columnar_table` is inserted and the existing `mergetree` L0 StorageLayout is
//! reused, so no baseline descriptor changes and `TypeCatalog::first_binary()`
//! stays byte-identical (`025` contract §1.5).

use crate::descriptor::{Kind, Level, ProductVersion, TypeDescriptor};
use crate::timeseries_inventory::{MERGETREE_TYPE, mergetree_descriptor};

/// Canonical machine name of the L3 columnar storage model.
pub const COLUMNAR_TABLE_TYPE: &str = "columnar_table";

/// The `columnar_table` L3 StorageModel descriptor. Operation coverage lives in
/// `crates/columnar`, so the descriptor itself owns the scan/insert entry points
/// the front end routes to.
pub fn columnar_table_descriptor() -> TypeDescriptor {
    TypeDescriptor {
        name: COLUMNAR_TABLE_TYPE.into(),
        display_name: "Columnar Table".into(),
        level: Level::L3,
        kind: Kind::StorageModel,
        multi_active: false,
        schema_required: true,
        snapshot_capable: true,
        introduced_in: ProductVersion::COMPLETE_PRODUCT,
        operations: vec!["scan".into(), "insert".into()],
        standard_error: None,
        canonical_version: 1,
        ann: None,
    }
}

/// Every descriptor the columnar extension registers, in a stable order. The
/// `mergetree` layout is the same descriptor the time-series extension uses, so
/// a catalog carrying both registers it once.
pub fn columnar_descriptors() -> [TypeDescriptor; 2] {
    [columnar_table_descriptor(), mergetree_descriptor()]
}

/// The `mergetree` name is part of the columnar inventory contract; keep the
/// import explicit so a future rename is a compile error.
pub const COLUMNAR_LAYOUT_TYPE: &str = MERGETREE_TYPE;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::{ContainerCatalog, TypeCatalog};

    /// T026: registering the extension inserts `columnar_table`, reuses the
    /// `mergetree` L0 descriptor, is idempotent, and leaves the first-binary
    /// baseline untouched.
    #[test]
    fn register_columnar_extension_is_additive() {
        let baseline = TypeCatalog::first_binary();
        let baseline_names = baseline.names();

        let mut catalog = ContainerCatalog::new();
        assert_eq!(catalog.types.names(), baseline_names);
        let before = catalog.types.len();

        catalog.register_columnar_extension();
        let table = catalog
            .types
            .get(COLUMNAR_TABLE_TYPE)
            .expect("columnar_table registered");
        assert_eq!(table.level, Level::L3);
        assert_eq!(table.kind, Kind::StorageModel);
        assert!(table.schema_required);
        assert!(table.snapshot_capable);
        assert!(
            catalog.types.get(MERGETREE_TYPE).is_some(),
            "the mergetree L0 layout is reused"
        );
        // One new L3 descriptor plus the L0 layout when it was absent.
        assert_eq!(catalog.types.len(), before + 2);

        // Re-registration is a no-op.
        let registered = catalog.types.len();
        catalog.register_columnar_extension();
        assert_eq!(catalog.types.len(), registered);

        // The baseline remains identical to a fresh first-binary catalog.
        assert_eq!(TypeCatalog::first_binary().names(), baseline_names);
        assert!(
            !TypeCatalog::first_binary()
                .names()
                .iter()
                .any(|name| name == COLUMNAR_TABLE_TYPE),
            "columnar_table is not first-binary"
        );
    }
}
