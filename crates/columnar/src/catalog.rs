//! Table descriptor registry over the `003` type catalog (`025` T103).
//!
//! This is the one catalog the columnar engine reads: a namespace-scoped map of
//! `ColumnarTableInfo`. It registers the additive `columnar_table` extension in
//! the shared [`TypeCatalog`], and it never invents a second type hierarchy.
//!
//! Tenant scoping is structural: the lookup key is `(namespace, database,
//! table)`, so a descriptor that belongs to another tenant is indistinguishable
//! from "not found" (`60`), never a `forbidden` disclosure.

use std::collections::BTreeMap;
use std::sync::Arc;

use parking_lot::RwLock;
use spacestorage_query::capability::ColumnarCatalog;
use spacestorage_query::columnar_ir::ColumnarTableInfo;
use spacestorage_query::ExecError;
use spacestorage_types::catalog::TypeCatalog;
use uuid::Uuid;

use crate::error::ColumnarError;

/// `(namespace, database, table)`.
type Key = (String, String, String);

fn key(namespace: &str, database: Option<&str>, table: &str) -> Key {
    (
        namespace.to_string(),
        database.filter(|db| !db.is_empty()).unwrap_or("default").to_string(),
        table.to_string(),
    )
}

#[derive(Debug)]
struct CatalogState {
    tables: BTreeMap<Key, ColumnarTableInfo>,
    ids: BTreeMap<Uuid, Key>,
}

/// The live descriptor registry. Cloneable handle, one instance per node.
#[derive(Debug)]
pub struct DescriptorCatalog {
    state: RwLock<CatalogState>,
    /// The shared `003` type catalog, with the columnar extension registered.
    types: Arc<RwLock<TypeCatalog>>,
}

impl Default for DescriptorCatalog {
    fn default() -> Self {
        Self::new()
    }
}

impl DescriptorCatalog {
    pub fn new() -> Self {
        let mut types = TypeCatalog::complete_product();
        types.register_columnar_extension();
        Self {
            state: RwLock::new(CatalogState {
                tables: BTreeMap::new(),
                ids: BTreeMap::new(),
            }),
            types: Arc::new(RwLock::new(types)),
        }
    }

    /// The shared type catalog carrying `columnar_table`.
    pub fn types(&self) -> Arc<RwLock<TypeCatalog>> {
        Arc::clone(&self.types)
    }

    /// Register a descriptor. Returns `false` when the name already exists in
    /// this tenant (the caller decides `IF NOT EXISTS`); the existing schema is
    /// never replaced.
    pub fn create(
        &self,
        namespace: &str,
        info: ColumnarTableInfo,
    ) -> Result<bool, ColumnarError> {
        let key = key(namespace, Some(&info.database), &info.name);
        if self.state.read().tables.contains_key(&key) {
            return Ok(false);
        }
        let mut state = self.state.write();
        if state.tables.contains_key(&key) {
            return Ok(false);
        }
        state.ids.insert(info.table_id, key.clone());
        state.tables.insert(key, info);
        Ok(true)
    }

    /// Remove a descriptor and return it. `None` means it was not there.
    pub fn drop_table(
        &self,
        namespace: &str,
        database: Option<&str>,
        table: &str,
    ) -> Option<ColumnarTableInfo> {
        let key = key(namespace, database, table);
        let mut state = self.state.write();
        let removed = state.tables.remove(&key);
        if let Some(info) = &removed {
            state.ids.remove(&info.table_id);
        }
        removed
    }

    pub fn contains(&self, namespace: &str, database: Option<&str>, table: &str) -> bool {
        self.state
            .read()
            .tables
            .contains_key(&key(namespace, database, table))
    }

    /// Tenant-scoped lookup. A foreign descriptor is `60`, exactly like a
    /// missing one.
    pub fn lookup(
        &self,
        namespace: &str,
        database: Option<&str>,
        table: &str,
    ) -> Result<ColumnarTableInfo, ColumnarError> {
        self.state
            .read()
            .tables
            .get(&key(namespace, database, table))
            .cloned()
            .ok_or_else(|| ColumnarError::unknown_table(table))
    }

    pub fn by_id(&self, table_id: Uuid) -> Option<ColumnarTableInfo> {
        let state = self.state.read();
        let key = state.ids.get(&table_id)?;
        state.tables.get(key).cloned()
    }

    /// Every descriptor this tenant owns, in name order.
    pub fn list(&self, namespace: &str) -> Vec<ColumnarTableInfo> {
        self.state
            .read()
            .tables
            .iter()
            .filter(|((owner, _, _), _)| owner == namespace)
            .map(|(_, info)| info.clone())
            .collect()
    }

    /// Replace a descriptor in place (schema evolution is W3; this exists so
    /// recovery can restore a durable definition).
    pub fn restore(&self, namespace: &str, info: ColumnarTableInfo) {
        let key = key(namespace, Some(&info.database), &info.name);
        let mut state = self.state.write();
        if let Some(old_id) = state.tables.get(&key).map(|old| old.table_id) {
            state.ids.remove(&old_id);
        }
        state.ids.insert(info.table_id, key.clone());
        state.tables.insert(key, info);
    }
}

impl ColumnarCatalog for DescriptorCatalog {
    fn table_info(
        &self,
        namespace: &str,
        database: Option<&str>,
        table: &str,
    ) -> Result<ColumnarTableInfo, ExecError> {
        self.lookup(namespace, database, table).map_err(Into::into)
    }

    fn list_tables(&self, namespace: &str) -> Result<Vec<ColumnarTableInfo>, ExecError> {
        Ok(self.list(namespace))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use spacestorage_query::columnar_ir::{ColumnDef, PartitionSpec, TableSource};
    use spacestorage_types::ValueDomain;

    fn info(namespace: &str, table: &str, id: u128) -> ColumnarTableInfo {
        ColumnarTableInfo {
            table_id: Uuid::from_u128(id),
            namespace: namespace.into(),
            database: "default".into(),
            name: table.into(),
            engine: "MergeTree".into(),
            columns: vec![ColumnDef {
                name: "id".into(),
                ordinal: 0,
                domain: ValueDomain::Uint64,
                nullable: false,
                default: None,
                comment: None,
            }],
            order_by: vec!["id".into()],
            primary_key: vec!["id".into()],
            partition_by: PartitionSpec::None,
            schema_version: 1,
            index_granularity: 8192,
            settings: BTreeMap::new(),
            create_query: String::new(),
            source: TableSource::User {
                database: "default".into(),
                table: table.into(),
            },
        }
    }

    /// T103: the registry is over the shared type catalog, and the columnar
    /// extension is registered there exactly once.
    #[test]
    fn catalog_registers_the_columnar_type_extension() {
        let catalog = DescriptorCatalog::new();
        let types = catalog.types();
        let types = types.read();
        assert!(types.get("columnar_table").is_some());
        assert!(types.get("mergetree").is_some());
    }

    /// T103: a cross-tenant descriptor is unknown (`60`), never `forbidden`.
    #[test]
    fn cross_tenant_descriptor_is_unknown_not_forbidden() {
        let catalog = DescriptorCatalog::new();
        assert!(catalog.create("tenant-a", info("tenant-a", "t", 1)).unwrap());
        // The owner sees it.
        assert!(catalog.lookup("tenant-a", None, "t").is_ok());
        // Another tenant gets the "not found" refusal, not a disclosure.
        let error = catalog.lookup("tenant-b", None, "t").unwrap_err();
        assert_eq!(error.code(), 60);
        assert_eq!(error.name(), "unknown_table");
        // And listing another tenant's namespace is empty, not a leak.
        assert!(catalog.list("tenant-b").is_empty());
    }

    /// T103: create keeps the first schema; it never replaces a descriptor.
    #[test]
    fn create_never_replaces_an_existing_descriptor() {
        let catalog = DescriptorCatalog::new();
        assert!(catalog.create("n", info("n", "t", 1)).unwrap());
        let mut second = info("n", "t", 2);
        second.columns[0].name = "other".into();
        assert!(!catalog.create("n", second).unwrap());
        let kept = catalog.lookup("n", None, "t").unwrap();
        assert_eq!(kept.table_id, Uuid::from_u128(1));
        assert_eq!(kept.columns[0].name, "id");
    }
}
