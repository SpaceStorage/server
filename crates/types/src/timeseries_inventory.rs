//! Time-series extension inventory (021) registered through the `003` extension
//! path (`003` FR-045–FR-049, `021` FR-001/FR-002/FR-114).
//!
//! The three names — `timeseries` (L3 StorageModel), `timeseries_segment` (L2
//! Abstraction) and `mergetree` (L0 StorageLayout) — are inserted into the
//! `TypeCatalog` by
//! [`crate::catalog::TypeCatalog::register_timeseries_extension`]. Registration
//! is additive: no baseline descriptor changes and the baseline type count is
//! untouched (`021` FR-114 / SC-007). `mergetree` is a layout, not an op owner,
//! and is deliberately absent from both L0 name lists, so it can never be
//! created through the L0 path.

use crate::descriptor::{Kind, Level, ProductVersion, TypeDescriptor};

/// Canonical machine name of the L3 time-series storage model.
pub const TIMESERIES_TYPE: &str = "timeseries";
/// Canonical machine name of the L2 time-series segment abstraction.
pub const TIMESERIES_SEGMENT_TYPE: &str = "timeseries_segment";
/// Canonical machine name of the L0 MergeTree storage layout.
pub const MERGETREE_TYPE: &str = "mergetree";

/// The `timeseries` operation set (`021` contract §1), in declared order.
pub const TIMESERIES_OPERATIONS: &[&str] = &[
    "append",
    "range",
    "aggregate_window",
    "downsample",
    "retention_apply",
    "last",
];

/// The `timeseries_segment` operation set: no rollup scheduling or admin TSDB
/// surface on a bounded segment.
pub const TIMESERIES_SEGMENT_OPERATIONS: &[&str] =
    &["append", "range", "downsample", "last", "compact"];

/// The `timeseries` L3 StorageModel descriptor (`021` contract §3).
pub fn timeseries_descriptor() -> TypeDescriptor {
    TypeDescriptor {
        name: TIMESERIES_TYPE.into(),
        display_name: "Time Series".into(),
        level: Level::L3,
        kind: Kind::StorageModel,
        multi_active: false,
        schema_required: true,
        snapshot_capable: true,
        introduced_in: ProductVersion::COMPLETE_PRODUCT,
        operations: TIMESERIES_OPERATIONS.to_vec(),
        standard_error: None,
        canonical_version: 1,
        ann: None,
    }
}

/// The `timeseries_segment` L2 Abstraction descriptor (`021` contract §3).
pub fn timeseries_segment_descriptor() -> TypeDescriptor {
    TypeDescriptor {
        name: TIMESERIES_SEGMENT_TYPE.into(),
        display_name: "Time Series Segment".into(),
        level: Level::L2,
        kind: Kind::Abstraction,
        multi_active: false,
        schema_required: true,
        snapshot_capable: false,
        introduced_in: ProductVersion::COMPLETE_PRODUCT,
        operations: TIMESERIES_SEGMENT_OPERATIONS.to_vec(),
        standard_error: None,
        canonical_version: 1,
        ann: None,
    }
}

/// The `mergetree` L0 StorageLayout descriptor. A layout owns no operations and
/// is never creatable, so it is absent from both L0 name lists.
pub fn mergetree_descriptor() -> TypeDescriptor {
    TypeDescriptor {
        name: MERGETREE_TYPE.into(),
        display_name: "MergeTree".into(),
        level: Level::L0,
        kind: Kind::StorageLayout,
        multi_active: false,
        schema_required: false,
        snapshot_capable: false,
        introduced_in: ProductVersion::COMPLETE_PRODUCT,
        operations: Vec::new(),
        standard_error: None,
        canonical_version: 1,
        ann: None,
    }
}

/// Every descriptor the time-series extension registers, in a stable order.
pub fn timeseries_descriptors() -> [TypeDescriptor; 3] {
    [
        timeseries_descriptor(),
        timeseries_segment_descriptor(),
        mergetree_descriptor(),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::{ContainerCatalog, TypeCatalog};
    use crate::definition::StorageModeChoice;
    use crate::descriptor::{Kind, Level, ProductVersion};
    use crate::schema::{ContainerSchema, Field, ValueDomain};

    fn timeseries_schema() -> ContainerSchema {
        ContainerSchema {
            fields: vec![
                Field {
                    name: "ts".into(),
                    domain: ValueDomain::Timestamp,
                    nullable: false,
                },
                Field {
                    name: "host".into(),
                    domain: ValueDomain::Utf8,
                    nullable: false,
                },
                Field {
                    name: "value".into(),
                    domain: ValueDomain::Float64,
                    nullable: false,
                },
            ],
        }
    }

    #[test]
    fn timeseries_descriptor_matches_the_contract() {
        let d = timeseries_descriptor();
        assert_eq!(d.name, "timeseries");
        assert_eq!(d.level, Level::L3);
        assert_eq!(d.kind, Kind::StorageModel);
        assert!(d.schema_required);
        assert!(d.snapshot_capable);
        assert_eq!(d.introduced_in, ProductVersion::COMPLETE_PRODUCT);
        assert_eq!(
            d.operations,
            vec![
                "append",
                "range",
                "aggregate_window",
                "downsample",
                "retention_apply",
                "last"
            ]
        );
        assert_eq!(d.canonical_version, 1);
        assert!(d.ann.is_none());
    }

    #[test]
    fn timeseries_segment_descriptor_matches_the_contract() {
        let d = timeseries_segment_descriptor();
        assert_eq!(d.name, "timeseries_segment");
        assert_eq!(d.level, Level::L2);
        assert_eq!(d.kind, Kind::Abstraction);
        assert!(d.schema_required);
        assert!(!d.snapshot_capable);
        assert_eq!(d.introduced_in, ProductVersion::COMPLETE_PRODUCT);
        assert_eq!(
            d.operations,
            vec!["append", "range", "downsample", "last", "compact"]
        );
        assert_eq!(d.canonical_version, 1);
        assert!(d.ann.is_none());
    }

    #[test]
    fn mergetree_is_a_non_creatable_layout_with_no_operations() {
        let d = mergetree_descriptor();
        assert_eq!(d.name, "mergetree");
        assert_eq!(d.level, Level::L0);
        assert_eq!(d.kind, Kind::StorageLayout);
        assert!(!d.schema_required);
        assert!(!d.snapshot_capable);
        assert_eq!(d.introduced_in, ProductVersion::COMPLETE_PRODUCT);
        assert!(d.operations.is_empty());
        assert_eq!(d.canonical_version, 1);
        assert!(d.ann.is_none());

        // A layout is never creatable and is in neither L0 list, so the
        // `creatable_count_is_16` / `L0_NOT_CREATABLE.len() == 5` assertions in
        // `l0.rs` are untouched.
        assert!(!Kind::StorageLayout.creatable());
        assert!(!crate::l0::L0_CREATABLE.contains(&"mergetree"));
        assert!(!crate::l0::L0_NOT_CREATABLE.contains(&"mergetree"));
        assert_eq!(crate::l0::L0_CREATABLE.len(), 16);
        assert_eq!(crate::l0::L0_NOT_CREATABLE.len(), 5);
    }

    #[test]
    fn registration_is_additive_over_the_baseline() {
        let base = TypeCatalog::complete_product_base();
        let base_names = base.names();
        let base_count = base.len();

        // Every baseline descriptor keeps `introduced_in == FIRST_BINARY`.
        for name in &base_names {
            let d = base.get(name).expect("baseline descriptor");
            assert_eq!(
                d.introduced_in,
                ProductVersion::FIRST_BINARY,
                "baseline descriptor {name} must stay first-binary"
            );
        }

        let mut extended = TypeCatalog::complete_product_base();
        extended.register_timeseries_extension();
        assert_eq!(extended.len(), base_count + 3);

        // Existing descriptors are byte-identical after registration.
        for name in &base_names {
            assert_eq!(
                format!("{:?}", extended.get(name)),
                format!("{:?}", base.get(name)),
                "baseline descriptor {name} changed"
            );
        }

        // The complete-product catalog is base + 2 vector + 3 time-series + 2 search
        // + 2 Cassandra.
        let complete = TypeCatalog::complete_product();
        assert_eq!(complete.len(), base_count + 9);
        for name in [
            "timeseries",
            "timeseries_segment",
            "mergetree",
            "vector_collection",
            "vector_search",
        ] {
            assert!(complete.get(name).is_some(), "{name} registered");
        }
        // `complete_product_base()` itself stays free of the extensions.
        assert!(base.get("timeseries").is_none());
        assert!(base.get("vector_search").is_none());
    }

    #[test]
    fn complete_product_container_catalog_reports_the_complete_version() {
        let mut c = ContainerCatalog::complete_product();
        assert_eq!(c.product_version(), ProductVersion::COMPLETE_PRODUCT);
        let id = c
            .create(
                "default",
                "metrics",
                crate::L3Model::TimeSeries,
                false,
                Some(timeseries_schema()),
                StorageModeChoice::Persistent,
            )
            .expect("complete-product node creates a timeseries container");
        let d = c.describe("default", "metrics").unwrap();
        assert_eq!(d.id, id);
        assert_eq!(d.model, crate::L3Model::TimeSeries);
        assert_eq!(d.model.machine_name(), "timeseries");
    }

    #[test]
    fn a_first_binary_node_refuses_the_new_type_before_creating() {
        // `first_binary()` does not register the extension at all.
        let mut c = ContainerCatalog::new();
        assert!(matches!(
            c.create(
                "default",
                "metrics",
                crate::L3Model::TimeSeries,
                false,
                Some(timeseries_schema()),
                StorageModeChoice::Persistent,
            ),
            Err(crate::TypeError::UnknownType)
        ));

        // With the descriptors registered but the node still at FIRST_BINARY,
        // the version gate is what refuses the create.
        c.types.register_timeseries_extension();
        let err = c
            .create(
                "default",
                "metrics",
                crate::L3Model::TimeSeries,
                false,
                Some(timeseries_schema()),
                StorageModeChoice::Persistent,
            )
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("type_too_new") && err.contains("timeseries"),
            "{err}"
        );
    }
}
