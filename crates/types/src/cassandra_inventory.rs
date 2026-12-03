//! Cassandra extension inventory (`003` FR-045–FR-049).
//!
//! Registered additively into the one type catalog, exactly like the `020`
//! vector, `021` time-series and `023` search extensions. Nothing baseline is
//! changed and no baseline count moves.
//!
//! * `cassandra_keyspace` — L2 abstraction. A CQL keyspace is the product
//!   namespace with CQL replication metadata; it is declared here so it is
//!   discoverable through the catalog and the administration API.
//! * `cassandra_table` — L3 storage model. CQL tables are product containers
//!   whose column domains come from [`crate::cql`]; the engine owns their SSTable
//!   data, never the generic row map.

use crate::descriptor::{Kind, Level, ProductVersion, TypeDescriptor};

/// Canonical machine name of the L3 CQL table model.
pub const CASSANDRA_TABLE_TYPE: &str = "cassandra_table";
/// Canonical machine name of the L2 CQL keyspace abstraction.
pub const CASSANDRA_KEYSPACE_TYPE: &str = "cassandra_keyspace";

/// Operation set declared for a CQL table.
pub const CASSANDRA_TABLE_OPERATIONS: &[&str] = &[
    "select",
    "insert",
    "update",
    "delete",
    "truncate",
    "alter",
    "index",
];

/// Operation set declared for a CQL keyspace.
pub const CASSANDRA_KEYSPACE_OPERATIONS: &[&str] = &["create", "alter", "drop", "describe"];

pub fn cassandra_table_descriptor() -> TypeDescriptor {
    TypeDescriptor {
        name: CASSANDRA_TABLE_TYPE.into(),
        display_name: "CQL Table".into(),
        level: Level::L3,
        kind: Kind::StorageModel,
        multi_active: false,
        schema_required: true,
        snapshot_capable: true,
        introduced_in: ProductVersion::COMPLETE_PRODUCT,
        operations: CASSANDRA_TABLE_OPERATIONS.to_vec(),
        standard_error: None,
        canonical_version: 1,
        ann: None,
    }
}

pub fn cassandra_keyspace_descriptor() -> TypeDescriptor {
    TypeDescriptor {
        name: CASSANDRA_KEYSPACE_TYPE.into(),
        display_name: "CQL Keyspace".into(),
        level: Level::L2,
        kind: Kind::Abstraction,
        multi_active: false,
        schema_required: false,
        snapshot_capable: true,
        introduced_in: ProductVersion::COMPLETE_PRODUCT,
        operations: CASSANDRA_KEYSPACE_OPERATIONS.to_vec(),
        standard_error: None,
        canonical_version: 1,
        ann: None,
    }
}

/// Every descriptor the Cassandra extension registers, in a stable order.
pub fn cassandra_descriptors() -> Vec<TypeDescriptor> {
    vec![cassandra_keyspace_descriptor(), cassandra_table_descriptor()]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::TypeCatalog;

    #[test]
    fn registration_is_additive() {
        let baseline = TypeCatalog::complete_product_base();
        let mut extended = TypeCatalog::complete_product_base();
        extended.register_cassandra_extension();
        assert_eq!(extended.len(), baseline.len() + 2);
        for name in baseline.names() {
            assert!(extended.get(&name).is_some(), "{name} must survive");
        }
        let table = extended.get(CASSANDRA_TABLE_TYPE).unwrap();
        assert_eq!(table.level, Level::L3);
        assert!(table.schema_required);
        let ks = extended.get(CASSANDRA_KEYSPACE_TYPE).unwrap();
        assert_eq!(ks.level, Level::L2);
    }

    #[test]
    fn complete_product_registers_cassandra() {
        let cat = TypeCatalog::complete_product();
        assert!(cat.get(CASSANDRA_TABLE_TYPE).is_some());
        assert!(cat.get(CASSANDRA_KEYSPACE_TYPE).is_some());
    }
}
