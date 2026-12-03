//! Cassandra schema: keyspaces, tables, columns, indexes, views and UDTs.
//!
//! The schema is the authoritative CQL metadata. It is persisted next to the
//! engine's commit log as JSON (one file per node) and every change produces a
//! new schema version UUID, which is what `system.local.schema_version` and the
//! protocol's `SCHEMA_CHANGE` events report.
//!
//! Column domains are [`spacestorage_types::CqlType`] — the product's common CQL
//! type system — so there is exactly one type hierarchy.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use spacestorage_types::{CqlType, CqlTypeError, CqlValue};
use uuid::Uuid;

/// Clustering order for a clustering column.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ClusteringOrder {
    Asc,
    Desc,
}

impl ClusteringOrder {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_uppercase().as_str() {
            "ASC" => Some(Self::Asc),
            "DESC" => Some(Self::Desc),
            _ => None,
        }
    }
}

/// Column role inside a table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ColumnKind {
    PartitionKey,
    Clustering,
    Regular,
    Static,
}

impl ColumnKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::PartitionKey => "partition_key",
            Self::Clustering => "clustering",
            Self::Regular => "regular",
            Self::Static => "static",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Column {
    pub name: String,
    pub ty: CqlType,
    pub kind: ColumnKind,
    /// Position in the partition key or clustering key (0-based).
    #[serde(default)]
    pub position: i32,
}

impl Column {
    pub fn is_primary_key(&self) -> bool {
        matches!(
            self.kind,
            ColumnKind::PartitionKey | ColumnKind::Clustering
        )
    }
}

/// Compaction strategy declared on a table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompactionStrategy {
    SizeTiered,
    Leveled,
    TimeWindow,
    /// `org.apache.cassandra.db.compaction.SizeTieredCompactionStrategy` and
    /// friends are accepted by name; the engine implements size-tiered.
    Map(BTreeMap<String, String>),
}

impl Default for CompactionStrategy {
    fn default() -> Self {
        Self::SizeTiered
    }
}

impl CompactionStrategy {
    pub fn class_name(&self) -> &'static str {
        match self {
            Self::SizeTiered | Self::Map(_) => {
                "org.apache.cassandra.db.compaction.SizeTieredCompactionStrategy"
            }
            Self::Leveled => "org.apache.cassandra.db.compaction.LeveledCompactionStrategy",
            Self::TimeWindow => "org.apache.cassandra.db.compaction.TimeWindowCompactionStrategy",
        }
    }

    /// Accept `{ 'class': '...', 'min_threshold': '4' }`.
    pub fn from_options(options: &BTreeMap<String, String>) -> Self {
        let class = options
            .get("class")
            .map(String::as_str)
            .unwrap_or("")
            .to_ascii_lowercase();
        if class.contains("leveled") {
            Self::Leveled
        } else if class.contains("timewindow") {
            Self::TimeWindow
        } else if class.is_empty() || class.contains("sizetiered") {
            Self::SizeTiered
        } else {
            Self::Map(options.clone())
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TableOptions {
    pub comment: String,
    pub gc_grace_seconds: u64,
    pub default_ttl: u64,
    pub bloom_filter_fp_chance: f64,
    pub compaction: CompactionStrategy,
    pub compression: String,
    pub caching: BTreeMap<String, String>,
    pub read_repair_chance: f64,
    pub dclocal_read_repair_chance: f64,
    pub speculative_retry: String,
    pub additional: BTreeMap<String, String>,
}

impl Default for TableOptions {
    fn default() -> Self {
        Self {
            comment: String::new(),
            gc_grace_seconds: 864_000,
            default_ttl: 0,
            bloom_filter_fp_chance: 0.01,
            compaction: CompactionStrategy::SizeTiered,
            compression: "{\"class\":\"org.apache.cassandra.io.compress.LZ4Compressor\"}".into(),
            caching: BTreeMap::new(),
            read_repair_chance: 0.0,
            dclocal_read_repair_chance: 0.1,
            speculative_retry: "99PERCENTILE".into(),
            additional: BTreeMap::new(),
        }
    }
}

impl TableOptions {
    /// Wire/UI form of the table options, as reported by `system_schema.tables`.
    pub fn to_options(&self) -> BTreeMap<String, String> {
        let mut options = BTreeMap::new();
        if !self.comment.is_empty() {
            options.insert("comment".into(), self.comment.clone());
        }
        options.insert(
            "gc_grace_seconds".into(),
            self.gc_grace_seconds.to_string(),
        );
        if self.default_ttl > 0 {
            options.insert("default_time_to_live".into(), self.default_ttl.to_string());
        }
        options.insert(
            "bloom_filter_fp_chance".into(),
            self.bloom_filter_fp_chance.to_string(),
        );
        options.insert(
            "compaction".into(),
            format!("{{'class': '{}'}}", self.compaction.class_name()),
        );
        options.insert("compression".into(), self.compression.clone());
        if !self.caching.is_empty() {
            let rendered = self
                .caching
                .iter()
                .map(|(key, value)| format!("'{key}': '{value}'"))
                .collect::<Vec<_>>()
                .join(", ");
            options.insert("caching".into(), format!("{{{rendered}}}"));
        }
        options.insert(
            "read_repair_chance".into(),
            self.read_repair_chance.to_string(),
        );
        options.insert(
            "dclocal_read_repair_chance".into(),
            self.dclocal_read_repair_chance.to_string(),
        );
        options.insert("speculative_retry".into(), self.speculative_retry.clone());
        for (key, value) in &self.additional {
            options.entry(key.clone()).or_insert_with(|| value.clone());
        }
        options
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Index {
    pub name: String,
    pub column: String,
    pub kind: String,
    pub options: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MaterializedView {
    pub name: String,
    pub base_table: String,
    /// Key columns of the view: partition key then clustering, in order.
    pub partition_key: Vec<String>,
    pub clustering_key: Vec<String>,
    /// Every selected column, including the base primary key.
    pub columns: Vec<String>,
    pub where_clause: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Udt {
    pub name: String,
    pub fields: Vec<(String, CqlType)>,
    pub frozen: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Table {
    pub keyspace: String,
    pub name: String,
    pub id: Uuid,
    pub columns: Vec<Column>,
    pub partition_key: Vec<String>,
    pub clustering_key: Vec<String>,
    pub clustering_order: BTreeMap<String, ClusteringOrder>,
    pub options: TableOptions,
    pub indexes: BTreeMap<String, Index>,
    pub views: BTreeMap<String, MaterializedView>,
    pub schema_version: Uuid,
    /// True for `CREATE TABLE ... WITH COMPACT STORAGE` (accepted, flagged).
    #[serde(default)]
    pub compact_storage: bool,
}

impl Table {
    pub fn column(&self, name: &str) -> Option<&Column> {
        self.columns.iter().find(|c| c.name == name)
    }

    pub fn column_type(&self, name: &str) -> Option<&CqlType> {
        self.column(name).map(|c| &c.ty)
    }

    pub fn primary_key_columns(&self) -> impl Iterator<Item = &Column> {
        self.columns.iter().filter(|c| c.is_primary_key())
    }

    /// `pk1, pk2, ck1` in declaration order (partition first).
    pub fn primary_key_names(&self) -> Vec<String> {
        let mut names = self.partition_key.clone();
        names.extend(self.clustering_key.iter().cloned());
        names
    }

    pub fn clustering_order(&self, name: &str) -> ClusteringOrder {
        self.clustering_order
            .get(name)
            .copied()
            .unwrap_or(ClusteringOrder::Asc)
    }

    pub fn has_counter(&self) -> bool {
        self.columns.iter().any(|c| c.ty.is_counter())
    }

    pub fn has_static(&self) -> bool {
        self.columns.iter().any(|c| c.kind == ColumnKind::Static)
    }

    pub fn primary_key_types(&self) -> Vec<(&str, &CqlType)> {
        self.primary_key_names()
            .into_iter()
            .filter_map(|n| self.column_type(&n).map(|t| (self.column(&n).unwrap().name.as_str(), t)))
            .collect()
    }

    /// `CREATE TABLE` text for the admin schema browser.
    pub fn describe(&self) -> String {
        let mut lines = Vec::with_capacity(self.columns.len() + 1);
        for column in &self.columns {
            lines.push(format!("    {} {}", column.name, column.ty.cql_name()));
        }
        let primary_key = if self.clustering_key.is_empty() {
            format!("PRIMARY KEY ({})", self.partition_key.join(", "))
        } else {
            format!(
                "PRIMARY KEY (({}), {})",
                self.partition_key.join(", "),
                self.clustering_key.join(", ")
            )
        };
        lines.push(format!("    {primary_key}"));
        let mut out = format!(
            "CREATE TABLE {}.{} (\n{}\n)",
            self.keyspace,
            self.name,
            lines.join(",\n")
        );
        let options = self.options.to_options();
        if !options.is_empty() {
            let rendered = options
                .iter()
                .map(|(key, value)| format!("{key} = {value}"))
                .collect::<Vec<_>>()
                .join(" AND ");
            out.push_str(&format!(" WITH {rendered}"));
        }
        out.push(';');
        out
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReplicationStrategy {
    Simple {
        replication_factor: u32,
    },
    NetworkTopology {
        datacenters: BTreeMap<String, u32>,
    },
    Local,
    /// A strategy name the engine does not implement. Creating a keyspace with
    /// it is refused; the variant exists so restored metadata is never silently
    /// reinterpreted.
    Unsupported {
        class: String,
    },
}

impl ReplicationStrategy {
    pub fn class_name(&self) -> &'static str {
        match self {
            Self::Simple { .. } => "org.apache.cassandra.locator.SimpleStrategy",
            Self::NetworkTopology { .. } => "org.apache.cassandra.locator.NetworkTopologyStrategy",
            Self::Local => "org.apache.cassandra.locator.LocalStrategy",
            Self::Unsupported { .. } => "org.apache.cassandra.locator.UnsupportedStrategy",
        }
    }

    /// Human/wire form: `{'class': 'SimpleStrategy', 'replication_factor': '3'}`.
    pub fn describe(&self) -> String {
        let options = self.to_options();
        let mut parts = Vec::with_capacity(options.len());
        for (key, value) in options {
            let value = if key == "class" {
                value.rsplit('.').next().unwrap_or(&value).to_string()
            } else {
                value
            };
            parts.push(format!("'{key}': '{value}'"));
        }
        format!("{{{}}}", parts.join(", "))
    }

    /// `{'class': 'SimpleStrategy', 'replication_factor': '3'}` for system_schema.
    pub fn to_options(&self) -> BTreeMap<String, String> {
        let mut m = BTreeMap::new();
        match self {
            Self::Simple {
                replication_factor,
            } => {
                m.insert("class".into(), "org.apache.cassandra.locator.SimpleStrategy".into());
                m.insert("replication_factor".into(), replication_factor.to_string());
            }
            Self::NetworkTopology { datacenters } => {
                m.insert(
                    "class".into(),
                    "org.apache.cassandra.locator.NetworkTopologyStrategy".into(),
                );
                for (dc, rf) in datacenters {
                    m.insert(dc.clone(), rf.to_string());
                }
            }
            Self::Local => {
                m.insert("class".into(), "org.apache.cassandra.locator.LocalStrategy".into());
            }
            Self::Unsupported { class } => {
                m.insert("class".into(), class.clone());
            }
        }
        m
    }

    pub fn parse(options: &BTreeMap<String, String>) -> Result<Self, SchemaError> {
        let class = options
            .get("class")
            .map(|s| s.trim().to_string())
            .unwrap_or_else(|| "SimpleStrategy".into());
        let short = class.rsplit('.').next().unwrap_or(&class).to_ascii_lowercase();
        match short.as_str() {
            "simplestrategy" => {
                let rf = options
                    .get("replication_factor")
                    .ok_or_else(|| SchemaError::Invalid("SimpleStrategy requires replication_factor".into()))?
                    .parse()
                    .map_err(|_| SchemaError::Invalid("replication_factor must be an integer".into()))?;
                if rf == 0 {
                    return Err(SchemaError::Invalid(
                        "replication_factor must be greater than zero".into(),
                    ));
                }
                Ok(Self::Simple {
                    replication_factor: rf,
                })
            }
            "networktopologystrategy" => {
                let mut datacenters = BTreeMap::new();
                for (k, v) in options {
                    if k == "class" {
                        continue;
                    }
                    let rf: u32 = v.parse().map_err(|_| {
                        SchemaError::Invalid(format!("replication factor for `{k}` must be an integer"))
                    })?;
                    if rf == 0 {
                        return Err(SchemaError::Invalid(format!(
                            "replication factor for `{k}` must be greater than zero"
                        )));
                    }
                    datacenters.insert(k.clone(), rf);
                }
                if datacenters.is_empty() {
                    return Err(SchemaError::Invalid(
                        "NetworkTopologyStrategy requires at least one datacenter".into(),
                    ));
                }
                Ok(Self::NetworkTopology { datacenters })
            }
            "localstrategy" => Ok(Self::Local),
            _ => Ok(Self::Unsupported { class }),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Keyspace {
    pub name: String,
    pub replication: ReplicationStrategy,
    pub durable_writes: bool,
    pub tables: BTreeMap<String, Table>,
    pub types: BTreeMap<String, Udt>,
    pub schema_version: Uuid,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SchemaError {
    KeyspaceExists(String),
    KeyspaceNotFound(String),
    TableExists(String, String),
    TableNotFound(String, String),
    ColumnNotFound(String),
    Invalid(String),
    Type(String),
    IndexExists(String),
    ViewExists(String),
}

impl std::fmt::Display for SchemaError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::KeyspaceExists(n) => write!(f, "Keyspace '{n}' already exists"),
            Self::KeyspaceNotFound(n) => write!(f, "Keyspace '{n}' does not exist"),
            Self::TableExists(k, t) => write!(f, "Table '{k}.{t}' already exists"),
            Self::TableNotFound(k, t) => write!(f, "Table '{k}.{t}' does not exist"),
            Self::ColumnNotFound(c) => write!(f, "Undefined column name {c}"),
            Self::Invalid(msg) => write!(f, "{msg}"),
            Self::Type(msg) => write!(f, "{msg}"),
            Self::IndexExists(n) => write!(f, "Index '{n}' already exists"),
            Self::ViewExists(n) => write!(f, "Materialized view '{n}' already exists"),
        }
    }
}

impl std::error::Error for SchemaError {}

impl From<CqlTypeError> for SchemaError {
    fn from(e: CqlTypeError) -> Self {
        Self::Type(e.to_string())
    }
}

/// Table creation request produced by the CQL parser.
#[derive(Debug, Clone)]
pub struct TableDefinition {
    pub keyspace: String,
    pub name: String,
    pub columns: Vec<Column>,
    pub partition_key: Vec<String>,
    pub clustering_key: Vec<String>,
    pub clustering_order: BTreeMap<String, ClusteringOrder>,
    pub options: TableOptions,
    pub compact_storage: bool,
}

impl TableDefinition {
    /// Validate the definition and assign ids/positions. This is where every
    /// structural CQL rule is enforced, before any data is written.
    pub fn validate(mut self, schema_version: Uuid) -> Result<Table, SchemaError> {
        if self.partition_key.is_empty() {
            return Err(SchemaError::Invalid(
                "No PRIMARY KEY specified (exactly one required)".into(),
            ));
        }
        let mut seen = std::collections::HashSet::new();
        for c in &self.columns {
            if !seen.insert(c.name.clone()) {
                return Err(SchemaError::Invalid(format!(
                    "Duplicate column name {}",
                    c.name
                )));
            }
        }
        let pk_set: std::collections::HashSet<&String> = self
            .partition_key
            .iter()
            .chain(self.clustering_key.iter())
            .collect();
        for name in &self.partition_key {
            let col = self
                .columns
                .iter()
                .find(|c| c.name == *name)
                .ok_or_else(|| SchemaError::ColumnNotFound(name.clone()))?;
            if !col.ty.is_primary_key_eligible() {
                return Err(SchemaError::Invalid(format!(
                    "Invalid PRIMARY KEY column {} of type {}",
                    name,
                    col.ty.cql_name()
                )));
            }
        }
        for name in &self.clustering_key {
            let col = self
                .columns
                .iter()
                .find(|c| c.name == *name)
                .ok_or_else(|| SchemaError::ColumnNotFound(name.clone()))?;
            if !col.ty.is_primary_key_eligible() {
                return Err(SchemaError::Invalid(format!(
                    "Invalid CLUSTERING column {} of type {}",
                    name,
                    col.ty.cql_name()
                )));
            }
            if !self.clustering_order.contains_key(name) {
                self.clustering_order
                    .insert(name.clone(), ClusteringOrder::Asc);
            }
        }
        // Assign roles and positions from the declared key layout.
        for col in self.columns.iter_mut() {
            if let Some(pos) = self.partition_key.iter().position(|n| *n == col.name) {
                col.kind = ColumnKind::PartitionKey;
                col.position = pos as i32;
            } else if let Some(pos) = self.clustering_key.iter().position(|n| *n == col.name) {
                col.kind = ColumnKind::Clustering;
                col.position = pos as i32;
            } else if col.kind == ColumnKind::PartitionKey
                || col.kind == ColumnKind::Clustering
            {
                col.kind = ColumnKind::Regular;
                col.position = -1;
            } else if col.position < 0 {
                col.position = -1;
            }
        }
        // A static column requires a clustering key and may not be part of the
        // primary key.
        if self
            .columns
            .iter()
            .any(|c| c.kind == ColumnKind::Static)
        {
            if self.clustering_key.is_empty() {
                return Err(SchemaError::Invalid(
                    "Static columns are only useful (and thus allowed) if the table has at least one clustering column".into(),
                ));
            }
        }
        let has_counter = self.columns.iter().any(|c| c.ty.is_counter());
        if has_counter {
            for col in &self.columns {
                if !pk_set.contains(&col.name) && !col.ty.is_counter() {
                    return Err(SchemaError::Invalid(format!(
                        "Cannot mix counter and non counter columns in the same table ({})",
                        col.name
                    )));
                }
            }
        }
        // Collections may not be part of the primary key (already covered by
        // is_primary_key_eligible) and container names are unique.
        let name = self.name.to_ascii_lowercase();
        let keyspace = self.keyspace.to_ascii_lowercase();
        Ok(Table {
            keyspace,
            name,
            id: Uuid::new_v4(),
            columns: self.columns,
            partition_key: self.partition_key,
            clustering_key: self.clustering_key,
            clustering_order: self.clustering_order,
            options: self.options,
            indexes: BTreeMap::new(),
            views: BTreeMap::new(),
            schema_version,
            compact_storage: self.compact_storage,
        })
    }
}

/// In-memory schema registry. Persisted by the engine after every change.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Schema {
    pub cluster_name: String,
    pub keyspaces: BTreeMap<String, Keyspace>,
    pub schema_version: Uuid,
}

impl Default for Schema {
    fn default() -> Self {
        Self::new("SpaceStorage Cluster")
    }
}

impl Schema {
    pub fn new(cluster_name: impl Into<String>) -> Self {
        Self {
            cluster_name: cluster_name.into(),
            keyspaces: BTreeMap::new(),
            schema_version: Uuid::new_v4(),
        }
    }

    /// Keyspaces every Cassandra node always has.
    pub fn with_system_keyspaces(mut self) -> Self {
        for name in ["system", "system_schema", "system_auth", "system_traces", "system_views", "system_distributed"] {
            self.keyspaces.entry(name.to_string()).or_insert_with(|| Keyspace {
                name: name.to_string(),
                replication: ReplicationStrategy::Simple {
                    replication_factor: 1,
                },
                durable_writes: true,
                tables: BTreeMap::new(),
                types: BTreeMap::new(),
                schema_version: self.schema_version,
            });
        }
        // The Cassandra keyspace holding the always-present user table used by
        // drivers' connectivity checks.
        self.keyspaces.insert(
            "system".into(),
            Keyspace {
                name: "system".into(),
                replication: ReplicationStrategy::Local,
                durable_writes: true,
                tables: BTreeMap::new(),
                types: BTreeMap::new(),
                schema_version: self.schema_version,
            },
        );
        self
    }

    pub fn bump(&mut self) -> Uuid {
        self.schema_version = Uuid::new_v4();
        self.schema_version
    }

    pub fn keyspace(&self, name: &str) -> Option<&Keyspace> {
        self.keyspaces.get(&name.to_ascii_lowercase())
    }

    pub fn keyspace_mut(&mut self, name: &str) -> Option<&mut Keyspace> {
        self.keyspaces.get_mut(&name.to_ascii_lowercase())
    }

    pub fn table(&self, keyspace: &str, table: &str) -> Option<&Table> {
        self.keyspace(keyspace)?.tables.get(&table.to_ascii_lowercase())
    }

    pub fn table_mut(&mut self, keyspace: &str, table: &str) -> Option<&mut Table> {
        self.keyspace_mut(keyspace)?.tables.get_mut(&table.to_ascii_lowercase())
    }

    pub fn all_tables(&self) -> impl Iterator<Item = (&Keyspace, &Table)> {
        self.keyspaces
            .values()
            .flat_map(|ks| ks.tables.values().map(move |t| (ks, t)))
    }

    pub fn keyspace_exists(&self, name: &str) -> bool {
        self.keyspaces.contains_key(&name.to_ascii_lowercase())
    }

    /// Resolve a user-defined type declared in `keyspace`.
    pub fn resolve_udt(&self, keyspace: &str, name: &str) -> Option<CqlType> {
        let udt = self.keyspace(keyspace)?.types.get(&name.to_ascii_lowercase())?;
        Some(CqlType::Udt {
            keyspace: keyspace.to_string(),
            name: udt.name.clone(),
            fields: udt.fields.clone(),
        })
    }

    /// Resolve a declared type string, including UDT references, in a keyspace.
    pub fn resolve_type(&self, keyspace: &str, declared: &str) -> Result<CqlType, SchemaError> {
        let parsed = CqlType::parse(declared)?;
        parsed
            .resolve_udts(&|name| self.resolve_udt(keyspace, name))
            .map_err(|e| SchemaError::Type(e.to_string()))
    }

    /// Columns whose values satisfy a `WHERE` restriction. Used by the planner
    /// and the data explorer to validate filters.
    pub fn validate_row_values(
        table: &Table,
        values: &BTreeMap<String, Option<CqlValue>>,
    ) -> Result<(), SchemaError> {
        for (name, value) in values {
            let col = table
                .column(name)
                .ok_or_else(|| SchemaError::ColumnNotFound(name.clone()))?;
            if let Some(v) = value {
                let mut v = v.clone();
                v.validate(&col.ty)
                    .map_err(|e| SchemaError::Type(format!("Invalid value for {name}: {e}")))?;
            } else if col.is_primary_key() {
                return Err(SchemaError::Invalid(format!(
                    "Invalid null value for primary key column {name}"
                )));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn column(name: &str, ty: &str) -> Column {
        Column {
            name: name.into(),
            ty: CqlType::parse(ty).unwrap(),
            kind: ColumnKind::Regular,
            position: -1,
        }
    }

    #[test]
    fn table_definition_assigns_roles_and_positions() {
        let def = TableDefinition {
            keyspace: "ks".into(),
            name: "events".into(),
            columns: vec![
                column("tenant", "text"),
                column("id", "uuid"),
                column("at", "timestamp"),
                column("payload", "text"),
            ],
            partition_key: vec!["tenant".into()],
            clustering_key: vec!["id".into(), "at".into()],
            clustering_order: BTreeMap::new(),
            options: TableOptions::default(),
            compact_storage: false,
        };
        let table = def.validate(Uuid::new_v4()).unwrap();
        assert_eq!(table.column("tenant").unwrap().kind, ColumnKind::PartitionKey);
        assert_eq!(table.column("id").unwrap().position, 0);
        assert_eq!(table.column("at").unwrap().position, 1);
        assert_eq!(table.clustering_order("at"), ClusteringOrder::Asc);
        assert_eq!(
            table.primary_key_names(),
            vec!["tenant".to_string(), "id".to_string(), "at".to_string()]
        );
    }

    #[test]
    fn rejects_invalid_schemas() {
        let base = TableDefinition {
            keyspace: "ks".into(),
            name: "t".into(),
            columns: vec![column("k", "text"), column("v", "text")],
            partition_key: vec!["k".into()],
            clustering_key: vec![],
            clustering_order: BTreeMap::new(),
            options: TableOptions::default(),
            compact_storage: false,
        };
        let mut missing = base.clone();
        missing.partition_key.clear();
        assert!(missing.validate(Uuid::new_v4()).is_err());

        let mut dup = base.clone();
        dup.columns.push(column("k", "text"));
        assert!(dup.validate(Uuid::new_v4()).is_err());

        let mut collection_pk = base.clone();
        collection_pk.columns = vec![column("k", "list<int>"), column("v", "text")];
        assert!(collection_pk.validate(Uuid::new_v4()).is_err());

        let mut counter_mix = base.clone();
        counter_mix.columns = vec![column("k", "text"), column("v", "counter"), column("w", "int")];
        assert!(counter_mix.validate(Uuid::new_v4()).is_err());

        let mut static_no_clustering = base;
        static_no_clustering.columns[1].kind = ColumnKind::Static;
        assert!(static_no_clustering.validate(Uuid::new_v4()).is_err());
    }

    #[test]
    fn replication_roundtrip() {
        let opts = BTreeMap::from([
            ("class".to_string(), "NetworkTopologyStrategy".to_string()),
            ("dc1".to_string(), "3".to_string()),
            ("dc2".to_string(), "1".to_string()),
        ]);
        let s = ReplicationStrategy::parse(&opts).unwrap();
        assert!(matches!(s, ReplicationStrategy::NetworkTopology { .. }));
        assert_eq!(s.to_options().get("dc1").unwrap(), "3");
        assert!(ReplicationStrategy::parse(&BTreeMap::new()).is_err());
    }

    #[test]
    fn system_keyspaces_exist() {
        let schema = Schema::new("c").with_system_keyspaces();
        for ks in ["system", "system_schema", "system_auth", "system_traces"] {
            assert!(schema.keyspace_exists(ks), "{ks}");
        }
    }

    #[test]
    fn table_describe_and_options_roundtrip() {
        let def = TableDefinition {
            keyspace: "ks".into(),
            name: "events".into(),
            columns: vec![column("tenant", "text"), column("id", "int")],
            partition_key: vec!["tenant".into()],
            clustering_key: vec!["id".into()],
            clustering_order: BTreeMap::new(),
            options: TableOptions {
                gc_grace_seconds: 3600,
                default_ttl: 60,
                ..TableOptions::default()
            },
            compact_storage: false,
        };
        let table = def.validate(Uuid::new_v4()).unwrap();
        let ddl = table.describe();
        assert!(ddl.starts_with("CREATE TABLE ks.events ("));
        assert!(ddl.contains("PRIMARY KEY ((tenant), id)"));
        assert!(ddl.contains("gc_grace_seconds = 3600"));
        assert!(ddl.contains("default_time_to_live = 60"));
        assert!(ddl.ends_with(';'));

        let options = table.options.to_options();
        assert_eq!(options.get("gc_grace_seconds").unwrap(), "3600");
        assert_eq!(options.get("default_time_to_live").unwrap(), "60");
        assert!(options
            .get("compaction")
            .unwrap()
            .contains("SizeTieredCompactionStrategy"));
        // The rendered compaction class parses back to the same strategy.
        let compaction = CompactionStrategy::from_options(&BTreeMap::from([(
            "class".to_string(),
            "SizeTieredCompactionStrategy".to_string(),
        )]));
        assert_eq!(compaction, CompactionStrategy::SizeTiered);
    }
}
