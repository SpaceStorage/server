//! Live `system.tables|columns|parts|merges` sources (`025` Phase 16).
//!
//! Every row is computed from live state — the catalog registry, the pinned
//! manifest, the memtable counters and the merge registry. Nothing is
//! synthesized: a table with no manifest reports `parts = 0` rather than a fake
//! part, a quarantined part is reported as `active = 0`, and a merge
//! disappears from `system.merges` when it ends.
//!
//! The scan itself travels the same `exec::execute_plan` path: [`RowSet`] is
//! decoded into the same `DataSet` and counted by the same counters.

use std::collections::BTreeMap;

use spacestorage_query::capability::ColumnMeta;
use spacestorage_query::columnar_ir::{
    ColumnDef, ColumnarTableInfo, PartitionSpec, SystemTable, TableSource,
};
use spacestorage_query::distributed::DistributedDdlTaskView;
use spacestorage_query::relational::LiteralValue;
use spacestorage_types::ValueDomain;
use uuid::Uuid;

use crate::error::ColumnarError;
use crate::logs::{PartLogRow, ProcessRow, QueryLogRow};
use crate::manifest::{ManifestFile, ManifestPart};
use crate::plain::{encode_column, clickhouse_type_name};

/// The four W1 system tables. Anything else is `48` or `60`, never an empty
/// success.
pub const W1_SYSTEM_TABLES: [&str; 4] = ["tables", "columns", "parts", "merges"];

/// Known-but-unbuilt names from `contracts/wire-refusals.md` §6.2 (`48`).
const UNBUILT_SYSTEM_TABLES: [&str; 15] = [
    "zookeeper",
    "disks",
    "storage_policies",
    "users",
    "roles",
    "grants",
    "quotas",
    "quota_usage",
    "settings_profiles",
    "row_policies",
    "errors",
    "stack_trace",
    "text_log",
    "trace_log",
    "filesystem_cache",
];

/// Resolve a `system.<name>` request: a built table, `48` for a known-but-unbuilt
/// name, `60` for anything unknown.
pub fn resolve(name: &str) -> Result<SystemTable, ColumnarError> {
    match name {
        "tables" => Ok(SystemTable::Tables),
        "columns" => Ok(SystemTable::Columns),
        "parts" => Ok(SystemTable::Parts),
        "merges" => Ok(SystemTable::Merges),
        "settings" => Ok(SystemTable::Settings),
        "query_log" => Ok(SystemTable::QueryLog),
        "part_log" => Ok(SystemTable::PartLog),
        "processes" => Ok(SystemTable::Processes),
        "mutations" => Ok(SystemTable::Mutations),
        "functions" => Ok(SystemTable::Functions),
        "replicas" => Ok(SystemTable::Replicas),
        "replication_queue" => Ok(SystemTable::ReplicationQueue),
        "clusters" => Ok(SystemTable::Clusters),
        "distributed_ddl_queue" => Ok(SystemTable::DistributedDdlQueue),
        "dictionaries" => Ok(SystemTable::Dictionaries),
        "view_refreshes" => Ok(SystemTable::ViewRefreshes),
        "databases" => Ok(SystemTable::Databases),
        "parts_columns" => Ok(SystemTable::PartsColumns),
        "data_skipping_indices" => Ok(SystemTable::DataSkippingIndices),
        "projections" => Ok(SystemTable::Projections),
        "metrics" => Ok(SystemTable::Metrics),
        "events" => Ok(SystemTable::Events),
        "asynchronous_metrics" => Ok(SystemTable::AsynchronousMetrics),
        other if UNBUILT_SYSTEM_TABLES.contains(&other) => Err(ColumnarError::not_implemented(
            "system_table",
            format!("system.{other} is not built in W1"),
        )),
        other => Err(ColumnarError::unknown_table(format!("system.{other}"))),
    }
}

fn col(name: &str, ordinal: u16, domain: ValueDomain) -> ColumnDef {
    ColumnDef {
        name: name.into(),
        ordinal,
        domain,
        nullable: false,
        default: None,
        comment: None,
        codec: None,
    }
}

/// The descriptor for one system table, with the exact W1 columns (`§6.1`).
pub fn descriptor(table: SystemTable) -> ColumnarTableInfo {
    let columns = match table {
        SystemTable::Tables => vec![
            col("database", 0, ValueDomain::Utf8),
            col("name", 1, ValueDomain::Utf8),
            col("engine", 2, ValueDomain::Utf8),
            col("is_temporary", 3, ValueDomain::Uint8),
            col("create_table_query", 4, ValueDomain::Utf8),
            col("total_rows", 5, ValueDomain::Uint64),
            col("total_bytes", 6, ValueDomain::Uint64),
            col("parts", 7, ValueDomain::Uint64),
            col("active_parts", 8, ValueDomain::Uint64),
            col("sorting_key", 9, ValueDomain::Utf8),
            col("partition_key", 10, ValueDomain::Utf8),
            col("primary_key", 11, ValueDomain::Utf8),
        ],
        SystemTable::Columns => vec![
            col("database", 0, ValueDomain::Utf8),
            col("table", 1, ValueDomain::Utf8),
            col("name", 2, ValueDomain::Utf8),
            col("type", 3, ValueDomain::Utf8),
            col("position", 4, ValueDomain::Uint64),
            col("default_kind", 5, ValueDomain::Utf8),
            col("default_expression", 6, ValueDomain::Utf8),
            col("compression_codec", 7, ValueDomain::Utf8),
        ],
        SystemTable::Parts => vec![
            col("database", 0, ValueDomain::Utf8),
            col("table", 1, ValueDomain::Utf8),
            col("part_name", 2, ValueDomain::Utf8),
            col("partition_id", 3, ValueDomain::Utf8),
            col("level", 4, ValueDomain::Uint64),
            col("rows", 5, ValueDomain::Uint64),
            col("bytes_on_disk", 6, ValueDomain::Uint64),
            col("active", 7, ValueDomain::Uint8),
            col("modification_time", 8, ValueDomain::Uint64),
            col("checksum", 9, ValueDomain::Uint32),
            col("min_key", 10, ValueDomain::Utf8),
            col("max_key", 11, ValueDomain::Utf8),
        ],
        SystemTable::Merges => vec![
            col("database", 0, ValueDomain::Utf8),
            col("table", 1, ValueDomain::Utf8),
            col("elapsed", 2, ValueDomain::Float64),
            col("progress", 3, ValueDomain::Float64),
            col("num_parts", 4, ValueDomain::Uint64),
            col("source_part_names", 5, ValueDomain::Utf8),
            col("result_part_name", 6, ValueDomain::Utf8),
            col("is_mutation", 7, ValueDomain::Uint8),
            col("memory_usage", 8, ValueDomain::Uint64),
        ],
        SystemTable::Settings => spacestorage_query::clickhouse_settings::settings_columns()
            .into_iter()
            .enumerate()
            .map(|(ordinal, (name, domain))| col(&name, ordinal as u16, domain))
            .collect(),
        SystemTable::QueryLog => vec![
            col("type", 0, ValueDomain::Uint8),
            col("event_date", 1, ValueDomain::Date),
            col("event_time", 2, ValueDomain::DateTime),
            col("query_start_time", 3, ValueDomain::DateTime),
            col("query_duration_ms", 4, ValueDomain::Uint64),
            col("query_id", 5, ValueDomain::Utf8),
            col("query", 6, ValueDomain::Utf8),
            col("user", 7, ValueDomain::Utf8),
            col("tenant", 8, ValueDomain::Utf8),
            col("is_initial_query", 9, ValueDomain::Uint8),
            col("read_rows", 10, ValueDomain::Uint64),
            col("read_bytes", 11, ValueDomain::Uint64),
            col("written_rows", 12, ValueDomain::Uint64),
            col("result_rows", 13, ValueDomain::Uint64),
            col("memory_usage", 14, ValueDomain::Uint64),
            col("exception_code", 15, ValueDomain::Uint32),
            col("exception", 16, ValueDomain::Utf8),
            col("settings", 17, ValueDomain::Utf8),
            col("cancelled", 18, ValueDomain::Uint8),
        ],
        SystemTable::PartLog => vec![
            col("event_type", 0, ValueDomain::Uint8),
            col("event_date", 1, ValueDomain::Date),
            col("event_time", 2, ValueDomain::DateTime),
            col("duration_ms", 3, ValueDomain::Uint64),
            col("database", 4, ValueDomain::Utf8),
            col("table", 5, ValueDomain::Utf8),
            col("part_name", 6, ValueDomain::Utf8),
            col("partition_id", 7, ValueDomain::Utf8),
            col("rows", 8, ValueDomain::Uint64),
            col("size_in_bytes", 9, ValueDomain::Uint64),
            col("merged_from", 10, ValueDomain::Utf8),
            col("error", 11, ValueDomain::Utf8),
        ],
        SystemTable::Processes => vec![
            col("query_id", 0, ValueDomain::Utf8),
            col("user", 1, ValueDomain::Utf8),
            col("tenant", 2, ValueDomain::Utf8),
            col("address", 3, ValueDomain::Utf8),
            col("elapsed", 4, ValueDomain::Float64),
            col("read_rows", 5, ValueDomain::Uint64),
            col("read_bytes", 6, ValueDomain::Uint64),
            col("memory_usage", 7, ValueDomain::Uint64),
            col("is_cancelled", 8, ValueDomain::Uint8),
            col("query", 9, ValueDomain::Utf8),
        ],
        SystemTable::Mutations => vec![
            col("database", 0, ValueDomain::Utf8),
            col("table", 1, ValueDomain::Utf8),
            col("mutation_id", 2, ValueDomain::Utf8),
            col("command", 3, ValueDomain::Utf8),
            col("create_time", 4, ValueDomain::DateTime),
            col("parts_to_do", 5, ValueDomain::Uint64),
            col("parts_to_do_names", 6, ValueDomain::Utf8),
            col("is_done", 7, ValueDomain::Uint8),
            col("latest_failed_part", 8, ValueDomain::Utf8),
            col("latest_fail_time", 9, ValueDomain::DateTime),
            col("latest_fail_reason", 10, ValueDomain::Utf8),
        ],
        SystemTable::Functions => vec![
            col("name", 0, ValueDomain::Utf8),
            col("is_aggregate", 1, ValueDomain::Uint8),
            col("case_insensitive", 2, ValueDomain::Uint8),
            col("alias_to", 3, ValueDomain::Utf8),
        ],
        SystemTable::Replicas => vec![
            col("database", 0, ValueDomain::Utf8),
            col("table", 1, ValueDomain::Utf8),
            col("engine", 2, ValueDomain::Utf8),
            col("replica_name", 3, ValueDomain::Utf8),
            col("is_leader", 4, ValueDomain::Uint8),
            col("is_readonly", 5, ValueDomain::Uint8),
            col("is_session_expired", 6, ValueDomain::Uint8),
            col("queue_size", 7, ValueDomain::Uint64),
            col("absolute_delay", 8, ValueDomain::Float64),
            col("total_replicas", 9, ValueDomain::Uint64),
            col("active_replicas", 10, ValueDomain::Uint64),
            col("log_max_index", 11, ValueDomain::Uint64),
            col("log_pointer", 12, ValueDomain::Uint64),
            col("insert_quorum", 13, ValueDomain::Uint64),
        ],
        SystemTable::ReplicationQueue => vec![
            col("database", 0, ValueDomain::Utf8),
            col("table", 1, ValueDomain::Utf8),
            col("type", 2, ValueDomain::Utf8),
            col("part_name", 3, ValueDomain::Utf8),
            col("source_replica", 4, ValueDomain::Utf8),
            col("num_tries", 5, ValueDomain::Uint64),
            col("last_exception", 6, ValueDomain::Utf8),
            col("postpone_reason", 7, ValueDomain::Utf8),
            col("create_time", 8, ValueDomain::DateTime),
            col("last_attempt_time", 9, ValueDomain::DateTime),
            col("is_currently_executing", 10, ValueDomain::Uint8),
        ],
        SystemTable::Clusters => vec![
            col("cluster", 0, ValueDomain::Utf8),
            col("shard_num", 1, ValueDomain::Uint32),
            col("shard_weight", 2, ValueDomain::Uint32),
            col("replica_num", 3, ValueDomain::Uint32),
            col("host_name", 4, ValueDomain::Utf8),
            col("host_address", 5, ValueDomain::Utf8),
            col("port", 6, ValueDomain::Uint16),
            col("is_local", 7, ValueDomain::Uint8),
            col("default_database", 8, ValueDomain::Utf8),
            col("errors_count", 9, ValueDomain::Uint32),
            col("slowdowns_count", 10, ValueDomain::Uint32),
            col("estimated_recovery_time", 11, ValueDomain::Uint32),
        ],
        SystemTable::DistributedDdlQueue => vec![
            col("entry", 0, ValueDomain::Utf8),
            col("entry_version", 1, ValueDomain::Uint64),
            col("initiator_host", 2, ValueDomain::Utf8),
            col("cluster", 3, ValueDomain::Utf8),
            col("query", 4, ValueDomain::Utf8),
            col("query_create_time", 5, ValueDomain::DateTime),
            col("host", 6, ValueDomain::Utf8),
            col("shard", 7, ValueDomain::Uint32),
            col("replica", 8, ValueDomain::Utf8),
            col("status", 9, ValueDomain::Utf8),
            col("exception_code", 10, ValueDomain::Uint32),
            col("exception_text", 11, ValueDomain::Utf8),
            col("query_duration_ms", 12, ValueDomain::Uint64),
        ],
        SystemTable::Dictionaries => vec![
            col("database", 0, ValueDomain::Utf8),
            col("name", 1, ValueDomain::Utf8),
            col("status", 2, ValueDomain::Utf8),
            col("origin", 3, ValueDomain::Utf8),
            col("key_names", 4, ValueDomain::Utf8),
            col("attribute_names", 5, ValueDomain::Utf8),
            col("source", 6, ValueDomain::Utf8),
            col("layout", 7, ValueDomain::Utf8),
            col("lifetime_min", 8, ValueDomain::Uint64),
            col("lifetime_max", 9, ValueDomain::Uint64),
            col("element_count", 10, ValueDomain::Uint64),
            col("last_success_time", 11, ValueDomain::DateTime),
            col("last_attempt_time", 12, ValueDomain::DateTime),
            col("last_exception", 13, ValueDomain::Utf8),
        ],
        SystemTable::ViewRefreshes => vec![
            col("database", 0, ValueDomain::Utf8),
            col("view", 1, ValueDomain::Utf8),
            col("status", 2, ValueDomain::Utf8),
            col("refresh_seconds", 3, ValueDomain::Uint64),
            col("last_success_time", 4, ValueDomain::DateTime),
            col("last_attempt_time", 5, ValueDomain::DateTime),
            col("rows_written", 6, ValueDomain::Uint64),
            col("elapsed_ms", 7, ValueDomain::Uint64),
            col("last_exception", 8, ValueDomain::Utf8),
        ],
        SystemTable::Databases => vec![
            col("name", 0, ValueDomain::Utf8),
            col("engine", 1, ValueDomain::Utf8),
            col("data_path", 2, ValueDomain::Utf8),
            col("tables", 3, ValueDomain::Uint64),
            col("bytes", 4, ValueDomain::Uint64),
        ],
        SystemTable::PartsColumns => vec![
            col("database", 0, ValueDomain::Utf8),
            col("table", 1, ValueDomain::Utf8),
            col("part_name", 2, ValueDomain::Utf8),
            col("partition_id", 3, ValueDomain::Utf8),
            col("column", 4, ValueDomain::Utf8),
            col("type", 5, ValueDomain::Utf8),
            col("rows", 6, ValueDomain::Uint64),
            col("bytes_on_disk", 7, ValueDomain::Uint64),
            col("active", 8, ValueDomain::Uint8),
        ],
        SystemTable::DataSkippingIndices => vec![
            col("database", 0, ValueDomain::Utf8),
            col("table", 1, ValueDomain::Utf8),
            col("name", 2, ValueDomain::Utf8),
            col("type", 3, ValueDomain::Utf8),
            col("column", 4, ValueDomain::Utf8),
            col("granularity", 5, ValueDomain::Uint64),
            col("parts", 6, ValueDomain::Uint64),
            col("bytes", 7, ValueDomain::Uint64),
        ],
        SystemTable::Projections => vec![
            col("database", 0, ValueDomain::Utf8),
            col("table", 1, ValueDomain::Utf8),
            col("name", 2, ValueDomain::Utf8),
            col("type", 3, ValueDomain::Utf8),
            col("query", 4, ValueDomain::Utf8),
            col("sorting_key", 5, ValueDomain::Utf8),
            col("parts", 6, ValueDomain::Uint64),
            col("rows", 7, ValueDomain::Uint64),
            col("bytes", 8, ValueDomain::Uint64),
        ],
        SystemTable::Metrics | SystemTable::AsynchronousMetrics => vec![
            col("metric", 0, ValueDomain::Utf8),
            col("value", 1, ValueDomain::Float64),
            col("description", 2, ValueDomain::Utf8),
        ],
        SystemTable::Events => vec![
            col("event", 0, ValueDomain::Utf8),
            col("value", 1, ValueDomain::Float64),
            col("description", 2, ValueDomain::Utf8),
        ],
    };
    ColumnarTableInfo {
        table_id: Uuid::from_u128(0x0255_0000_0000_0000 + table as u128),
        namespace: String::new(),
        database: "system".into(),
        name: system_name(table).into(),
        engine: "SystemTable".into(),
        columns,
        order_by: Vec::new(),
        primary_key: Vec::new(),
        partition_by: PartitionSpec::None,
        schema_version: 1,
        index_granularity: 8192,
        settings: BTreeMap::new(),
        create_query: String::new(),
        sample_by: None,
        source: TableSource::System(table),
    }
}

pub fn system_name(table: SystemTable) -> &'static str {
    match table {
        SystemTable::Tables => "tables",
        SystemTable::Columns => "columns",
        SystemTable::Parts => "parts",
        SystemTable::Merges => "merges",
        SystemTable::Settings => "settings",
        SystemTable::QueryLog => "query_log",
        SystemTable::PartLog => "part_log",
        SystemTable::Processes => "processes",
        SystemTable::Mutations => "mutations",
        SystemTable::Functions => "functions",
        SystemTable::Replicas => "replicas",
        SystemTable::ReplicationQueue => "replication_queue",
        SystemTable::Clusters => "clusters",
        SystemTable::DistributedDdlQueue => "distributed_ddl_queue",
        SystemTable::Dictionaries => "dictionaries",
        SystemTable::ViewRefreshes => "view_refreshes",
        SystemTable::Databases => "databases",
        SystemTable::PartsColumns => "parts_columns",
        SystemTable::DataSkippingIndices => "data_skipping_indices",
        SystemTable::Projections => "projections",
        SystemTable::Metrics => "metrics",
        SystemTable::Events => "events",
        SystemTable::AsynchronousMetrics => "asynchronous_metrics",
    }
}

/// One table's live view, assembled by the engine.
#[derive(Debug, Clone)]
pub struct TableView {
    pub info: ColumnarTableInfo,
    pub manifest: Option<ManifestFile>,
    pub quarantined: Vec<ManifestPart>,
}

/// One running merge. `None` means the scheduler has no live job.
#[derive(Debug, Clone)]
pub struct MergeView {
    pub job_id: Uuid,
    pub database: String,
    pub table: String,
    pub elapsed: f64,
    pub progress: f64,
    pub num_parts: u64,
    pub source_part_names: Vec<String>,
    pub result_part_name: String,
    pub memory_usage: u64,
}

#[derive(Debug, Clone, Default)]
pub struct SystemInput {
    pub namespace: String,
    pub tables: Vec<TableView>,
    pub merges: Vec<MergeView>,
    pub mutations: Vec<crate::mutation::MutationState>,
    pub query_log: Vec<QueryLogRow>,
    pub part_log: Vec<PartLogRow>,
    pub processes: Vec<ProcessRow>,
    /// One row per replica of every group visible to this node (`FR-CH-149`).
    pub replicas: Vec<ReplicaView>,
    /// The live durable queue (`FR-CH-143/210`).
    pub replication_queue: Vec<QueueView>,
    /// Every declared cluster topology (`FR-CH-217`). Cluster metadata is
    /// shared across tenants and names no tenant object.
    pub clusters: Vec<ClusterView>,
    /// Durable `ON CLUSTER` DDL tasks, already filtered to this namespace
    /// (`FR-CH-136/211`).
    pub distributed_ddl_queue: Vec<DistributedDdlTaskView>,
    /// Every dictionary visible to this namespace with its last refresh status
    /// (`FR-CH-163/218`).
    pub dictionaries: Vec<DictionaryView>,
    /// Every refreshable materialized view with its live refresh status
    /// (`FR-CH-157`).
    pub view_refreshes: Vec<ViewRefreshView>,
    /// The engine data directory, so `system.databases.data_path` names the real
    /// location instead of a synthesized string (`FR-CH-215`).
    pub data_dir: String,
    /// One row per stored column of every live part, assembled by opening the
    /// parts off the worker pool (`FR-CH-219`). Only `system.parts_columns`
    /// reads it; the other tables never pay for it.
    pub part_columns: Vec<PartColumnView>,
    /// Every declared data-skipping index with its per-part footprint
    /// (`FR-CH-220`).
    pub skipping_indices: Vec<SkipIndexView>,
    /// Every declared projection with its real materialized-part footprint
    /// (`025` W5 `T200`, `FR-CH-084`).
    pub projections: Vec<ProjectionView>,
    /// `025` W7 `T219` (`FR-CH-254`): the node's readiness/degraded view,
    /// derived from the same mode bits the write path reads.
    pub health: crate::operability::NodeHealth,
    /// Writes refused by a degraded mode since start (`system.events`).
    pub refused_writes: u64,
}

/// One `system.databases` row, computed from the live catalog.
#[derive(Debug, Clone)]
pub struct DatabaseView {
    pub name: String,
    pub engine: String,
    pub data_path: String,
    pub tables: u64,
    pub bytes: u64,
}

/// One `system.parts_columns` row: a real column of a real part.
#[derive(Debug, Clone)]
pub struct PartColumnView {
    pub database: String,
    pub table: String,
    pub part_name: String,
    pub partition_id: String,
    pub column: String,
    pub domain: ValueDomain,
    pub rows: u64,
    pub bytes_on_disk: u64,
    pub active: bool,
}

/// One `system.data_skipping_indices` row, computed from the declared index and
/// the index data the parts actually carry.
#[derive(Debug, Clone)]
pub struct SkipIndexView {
    pub database: String,
    pub table: String,
    pub name: String,
    pub kind: String,
    pub column: String,
    pub granularity: u64,
    pub parts: u64,
    pub bytes: u64,
}

/// One `system.projections` row, computed from the durable definition and the
/// projection parts the base parts actually carry.
#[derive(Debug, Clone)]
pub struct ProjectionView {
    pub database: String,
    pub table: String,
    pub name: String,
    pub kind: String,
    pub query: String,
    pub sorting_key: String,
    pub parts: u64,
    pub rows: u64,
    pub bytes: u64,
}

/// One `system.dictionaries` row, computed from the durable descriptor.
#[derive(Debug, Clone)]
pub struct DictionaryView {
    pub database: String,
    pub name: String,
    pub status: String,
    pub key_names: String,
    pub attribute_names: String,
    pub source: String,
    pub layout: String,
    pub lifetime_min: u64,
    pub lifetime_max: u64,
    pub element_count: u64,
    pub last_success_time: i64,
    pub last_attempt_time: i64,
    pub last_exception: String,
}

/// One `system.view_refreshes` row for a schedule-driven materialized view.
#[derive(Debug, Clone)]
pub struct ViewRefreshView {
    pub database: String,
    pub view: String,
    pub status: String,
    pub refresh_seconds: u64,
    pub last_success_time: i64,
    pub last_attempt_time: i64,
    pub rows_written: u64,
    pub elapsed_ms: u64,
    pub last_exception: String,
}

/// One `system.clusters` row: one replica of one shard.
#[derive(Debug, Clone)]
pub struct ClusterView {
    pub cluster: String,
    pub shard_num: u32,
    pub shard_weight: u32,
    pub replica_num: u32,
    pub host_name: String,
    pub host_address: String,
    pub port: u16,
    pub is_local: bool,
    pub default_database: String,
    pub errors_count: u32,
    pub slowdowns_count: u32,
    pub estimated_recovery_time: u32,
}

/// One replica's live health and lag for `system.replicas`.
#[derive(Debug, Clone)]
pub struct ReplicaView {
    pub database: String,
    pub table: String,
    pub engine: String,
    pub replica_name: String,
    pub is_leader: bool,
    pub is_readonly: bool,
    pub is_session_expired: bool,
    pub queue_size: u64,
    /// Committed group position minus this replica's applied position. Never
    /// negative (a replica ahead of the last report is simply not behind).
    pub absolute_delay: f64,
    pub total_replicas: u64,
    pub active_replicas: u64,
    pub log_max_index: u64,
    pub log_pointer: u64,
    pub insert_quorum: u64,
}

/// One pending part pull for `system.replication_queue`.
#[derive(Debug, Clone)]
pub struct QueueView {
    pub database: String,
    pub table: String,
    pub kind: String,
    pub part_name: String,
    pub source_replica: String,
    pub num_tries: u64,
    pub last_exception: String,
    pub postpone_reason: String,
    pub create_time: i64,
    pub last_attempt_time: i64,
    pub is_currently_executing: bool,
}

/// Decoded rows in the descriptor's ordinal space.
#[derive(Debug, Clone, Default)]
pub struct RowSet {
    pub columns: BTreeMap<u16, Vec<LiteralValue>>,
    pub rows: usize,
    pub granularity: u32,
}

impl RowSet {
    fn push(&mut self, ordinal: u16, value: LiteralValue) {
        self.columns.entry(ordinal).or_default().push(value);
    }

    /// Project the rows into the executor's `DataSet` shape and count them like
    /// a scan: one source read, whole-row granules, real encoded bytes.
    pub fn scan(
        &self,
        projection: &[u16],
        stop_after: Option<usize>,
    ) -> Result<crate::exec::DataSet, ColumnarError> {
        let mut data = crate::exec::DataSet::default();
        let mut rows = self.rows;
        for ordinal in projection {
            let values = self
                .columns
                .get(ordinal)
                .cloned()
                .ok_or_else(|| {
                    ColumnarError::bad_argument(
                        "system_projection",
                        format!("ordinal {ordinal} is not in the system row set"),
                    )
                })?;
            if let Some(limit) = stop_after {
                rows = rows.min(limit);
            }
            data.domains.entry(*ordinal as usize).or_insert(
                infer_domain(&values).unwrap_or(ValueDomain::Utf8),
            );
            data.columns.insert(*ordinal, values.into_iter().take(rows).collect());
        }
        data.rows = rows;
        let mut bytes = 0u64;
        for values in data.columns.values() {
            let domain = infer_domain(values).unwrap_or(ValueDomain::Utf8);
            bytes += encode_column(domain, values).map(|b| b.len() as u64).unwrap_or(0);
        }
        let granularity = self.granularity.max(1) as u64;
        data.counters = crate::exec::ScanCounters {
            parts_read: 1,
            granules_read: (rows as u64).div_ceil(granularity),
            rows_read: rows as u64,
            bytes_read: bytes,
        };
        Ok(data)
    }
}

fn infer_domain(values: &[LiteralValue]) -> Option<ValueDomain> {
    values.first().map(LiteralValue::domain)
}

/// Build the live row set for one system table from `input`.
pub fn build(input: &SystemInput, table: SystemTable) -> RowSet {
    build_with_settings(input, table, &BTreeMap::new())
}

/// Build the live row set, using the plan's effective `settings` for
/// `system.settings`/`SHOW SETTINGS`. Other tables ignore it.
pub fn build_with_settings(
    input: &SystemInput,
    table: SystemTable,
    settings: &BTreeMap<String, String>,
) -> RowSet {
    let info = descriptor(table);
    let mut set = RowSet {
        granularity: info.index_granularity,
        columns: info
            .columns
            .iter()
            .map(|column| (column.ordinal, Vec::new()))
            .collect(),
        ..RowSet::default()
    };
    match table {
        SystemTable::Tables => {
            for view in &input.tables {
                let table_info = &view.info;
                let parts = view.manifest.as_ref().map(|m| m.parts.len()).unwrap_or(0);
                let total_rows: u64 = view
                    .manifest
                    .as_ref()
                    .map(|m| m.parts.iter().map(|p| p.rows).sum())
                    .unwrap_or(0);
                let total_bytes: u64 = view
                    .manifest
                    .as_ref()
                    .map(|m| m.parts.iter().map(|p| p.bytes).sum())
                    .unwrap_or(0);
                let active_parts: u64 = view
                    .manifest
                    .as_ref()
                    .map(|m| m.parts.len() as u64)
                    .unwrap_or(0);
                push_row(
                    &mut set,
                    vec![
                        LiteralValue::String(table_info.database.clone()),
                        LiteralValue::String(table_info.name.clone()),
                        LiteralValue::String(table_info.engine.clone()),
                        LiteralValue::UInt(0),
                        LiteralValue::String(table_info.create_query.clone()),
                        LiteralValue::UInt(total_rows),
                        LiteralValue::UInt(total_bytes),
                        LiteralValue::UInt(parts as u64),
                        LiteralValue::UInt(active_parts),
                        LiteralValue::String(table_info.order_by.join(", ")),
                        LiteralValue::String(partition_key_text(&table_info.partition_by)),
                        LiteralValue::String(table_info.primary_key.join(", ")),
                    ],
                );
            }
        }
        SystemTable::Columns => {
            for view in &input.tables {
                for column in &view.info.columns {
                    push_row(
                        &mut set,
                        vec![
                            LiteralValue::String(view.info.database.clone()),
                            LiteralValue::String(view.info.name.clone()),
                            LiteralValue::String(column.name.clone()),
                            LiteralValue::String(clickhouse_type_name(column.domain.clone())),
                            LiteralValue::UInt(column.ordinal as u64 + 1),
                            LiteralValue::String(
                                if column.default.is_some() { "DEFAULT".into() } else { String::new() },
                            ),
                            LiteralValue::String(column.default.clone().unwrap_or_default()),
                            LiteralValue::String(column.codec_sql()),
                        ],
                    );
                }
            }
        }
        SystemTable::Parts => {
            for view in &input.tables {
                if let Some(manifest) = &view.manifest {
                    for part in &manifest.parts {
                        push_part_row(&mut set, &view.info, part, 1);
                    }
                }
                // A quarantined part is reported with `active = 0`; it is a real
                // event recovery observed, not a fabricated part.
                for part in &view.quarantined {
                    push_part_row(&mut set, &view.info, part, 0);
                }
            }
        }
        SystemTable::Merges => {
            for merge in &input.merges {
                push_row(
                    &mut set,
                    vec![
                        LiteralValue::String(merge.database.clone()),
                        LiteralValue::String(merge.table.clone()),
                        LiteralValue::Float(merge.elapsed),
                        LiteralValue::Float(merge.progress),
                        LiteralValue::UInt(merge.num_parts),
                        LiteralValue::String(merge.source_part_names.join(", ")),
                        LiteralValue::String(merge.result_part_name.clone()),
                        LiteralValue::UInt(0),
                        LiteralValue::UInt(merge.memory_usage),
                    ],
                );
            }
        }
        SystemTable::Settings => {
            for row in spacestorage_query::clickhouse_settings::settings_rows(settings) {
                push_row(&mut set, row);
            }
        }
        SystemTable::Functions => {
            for (name, is_aggregate, case_insensitive, alias_to) in
                spacestorage_query::functions::system_rows()
            {
                push_row(
                    &mut set,
                    vec![
                        LiteralValue::String(name),
                        LiteralValue::UInt(u64::from(is_aggregate)),
                        LiteralValue::UInt(u64::from(case_insensitive)),
                        LiteralValue::String(alias_to),
                    ],
                );
            }
        }
        SystemTable::Replicas => {
            for view in &input.replicas {
                push_row(
                    &mut set,
                    vec![
                        LiteralValue::String(view.database.clone()),
                        LiteralValue::String(view.table.clone()),
                        LiteralValue::String(view.engine.clone()),
                        LiteralValue::String(view.replica_name.clone()),
                        LiteralValue::UInt(u64::from(view.is_leader)),
                        LiteralValue::UInt(u64::from(view.is_readonly)),
                        LiteralValue::UInt(u64::from(view.is_session_expired)),
                        LiteralValue::UInt(view.queue_size),
                        LiteralValue::Float(view.absolute_delay),
                        LiteralValue::UInt(view.total_replicas),
                        LiteralValue::UInt(view.active_replicas),
                        LiteralValue::UInt(view.log_max_index),
                        LiteralValue::UInt(view.log_pointer),
                        LiteralValue::UInt(view.insert_quorum),
                    ],
                );
            }
        }
        SystemTable::ReplicationQueue => {
            for view in &input.replication_queue {
                push_row(
                    &mut set,
                    vec![
                        LiteralValue::String(view.database.clone()),
                        LiteralValue::String(view.table.clone()),
                        LiteralValue::String(view.kind.clone()),
                        LiteralValue::String(view.part_name.clone()),
                        LiteralValue::String(view.source_replica.clone()),
                        LiteralValue::UInt(view.num_tries),
                        LiteralValue::String(view.last_exception.clone()),
                        LiteralValue::String(view.postpone_reason.clone()),
                        LiteralValue::DateTime(view.create_time),
                        LiteralValue::DateTime(view.last_attempt_time),
                        LiteralValue::UInt(u64::from(view.is_currently_executing)),
                    ],
                );
            }
        }
        SystemTable::Clusters => {
            for view in &input.clusters {
                push_row(
                    &mut set,
                    vec![
                        LiteralValue::String(view.cluster.clone()),
                        LiteralValue::UInt(u64::from(view.shard_num)),
                        LiteralValue::UInt(u64::from(view.shard_weight)),
                        LiteralValue::UInt(u64::from(view.replica_num)),
                        LiteralValue::String(view.host_name.clone()),
                        LiteralValue::String(view.host_address.clone()),
                        LiteralValue::UInt(u64::from(view.port)),
                        LiteralValue::UInt(u64::from(view.is_local)),
                        LiteralValue::String(view.default_database.clone()),
                        LiteralValue::UInt(u64::from(view.errors_count)),
                        LiteralValue::UInt(u64::from(view.slowdowns_count)),
                        LiteralValue::UInt(u64::from(view.estimated_recovery_time)),
                    ],
                );
            }
        }
        SystemTable::DistributedDdlQueue => {
            for task in &input.distributed_ddl_queue {
                for shard in &task.shards {
                    push_row(
                        &mut set,
                        vec![
                            LiteralValue::String(format!("{}-{}", task.task_id, shard.entry)),
                            LiteralValue::UInt(shard.entry),
                            LiteralValue::String(task.initiator_host.clone()),
                            LiteralValue::String(task.cluster.clone()),
                            LiteralValue::String(task.query.clone()),
                            LiteralValue::DateTime(
                                (task.query_create_time_ms / 1000) as i64,
                            ),
                            LiteralValue::String(shard.host.clone()),
                            LiteralValue::UInt(u64::from(shard.shard)),
                            LiteralValue::String(shard.replica.clone()),
                            LiteralValue::String(shard.status.as_str().to_string()),
                            LiteralValue::UInt(u64::from(shard.exception_code)),
                            LiteralValue::String(shard.exception_text.clone()),
                            LiteralValue::UInt(shard.query_duration_ms),
                        ],
                    );
                }
            }
        }
        SystemTable::Dictionaries => {
            for view in &input.dictionaries {
                push_row(
                    &mut set,
                    vec![
                        LiteralValue::String(view.database.clone()),
                        LiteralValue::String(view.name.clone()),
                        LiteralValue::String(view.status.clone()),
                        LiteralValue::String("ClickHouse".into()),
                        LiteralValue::String(view.key_names.clone()),
                        LiteralValue::String(view.attribute_names.clone()),
                        LiteralValue::String(view.source.clone()),
                        LiteralValue::String(view.layout.clone()),
                        LiteralValue::UInt(view.lifetime_min),
                        LiteralValue::UInt(view.lifetime_max),
                        LiteralValue::UInt(view.element_count),
                        LiteralValue::DateTime(view.last_success_time),
                        LiteralValue::DateTime(view.last_attempt_time),
                        LiteralValue::String(view.last_exception.clone()),
                    ],
                );
            }
        }
        SystemTable::ViewRefreshes => {
            for view in &input.view_refreshes {
                push_row(
                    &mut set,
                    vec![
                        LiteralValue::String(view.database.clone()),
                        LiteralValue::String(view.view.clone()),
                        LiteralValue::String(view.status.clone()),
                        LiteralValue::UInt(view.refresh_seconds),
                        LiteralValue::DateTime(view.last_success_time),
                        LiteralValue::DateTime(view.last_attempt_time),
                        LiteralValue::UInt(view.rows_written),
                        LiteralValue::UInt(view.elapsed_ms),
                        LiteralValue::String(view.last_exception.clone()),
                    ],
                );
            }
        }
        SystemTable::Databases => {
            // One row per database that holds an object in this tenant. The
            // table count and byte total are the live manifest totals, so an
            // empty database is not invented and a dropped table disappears.
            let mut databases: BTreeMap<String, (u64, u64)> = BTreeMap::new();
            for view in &input.tables {
                let bytes = view
                    .manifest
                    .as_ref()
                    .map(|manifest| manifest.parts.iter().map(|part| part.bytes).sum::<u64>())
                    .unwrap_or(0);
                let entry = databases
                    .entry(view.info.database.clone())
                    .or_insert((0, 0));
                entry.0 += 1;
                entry.1 += bytes;
            }
            for (name, (tables, bytes)) in databases {
                push_row(
                    &mut set,
                    vec![
                        LiteralValue::String(name.clone()),
                        LiteralValue::String("ColumnarCatalog".into()),
                        LiteralValue::String(format!(
                            "{}/{}",
                            input.data_dir.trim_end_matches('/'),
                            name
                        )),
                        LiteralValue::UInt(tables),
                        LiteralValue::UInt(bytes),
                    ],
                );
            }
        }
        SystemTable::PartsColumns => {
            for view in &input.part_columns {
                push_row(
                    &mut set,
                    vec![
                        LiteralValue::String(view.database.clone()),
                        LiteralValue::String(view.table.clone()),
                        LiteralValue::String(view.part_name.clone()),
                        LiteralValue::String(view.partition_id.clone()),
                        LiteralValue::String(view.column.clone()),
                        LiteralValue::String(clickhouse_type_name(view.domain.clone())),
                        LiteralValue::UInt(view.rows),
                        LiteralValue::UInt(view.bytes_on_disk),
                        LiteralValue::UInt(u64::from(view.active)),
                    ],
                );
            }
        }
        SystemTable::DataSkippingIndices => {
            for view in &input.skipping_indices {
                push_row(
                    &mut set,
                    vec![
                        LiteralValue::String(view.database.clone()),
                        LiteralValue::String(view.table.clone()),
                        LiteralValue::String(view.name.clone()),
                        LiteralValue::String(view.kind.clone()),
                        LiteralValue::String(view.column.clone()),
                        LiteralValue::UInt(view.granularity),
                        LiteralValue::UInt(view.parts),
                        LiteralValue::UInt(view.bytes),
                    ],
                );
            }
        }
        SystemTable::Projections => {
            for view in &input.projections {
                push_row(
                    &mut set,
                    vec![
                        LiteralValue::String(view.database.clone()),
                        LiteralValue::String(view.table.clone()),
                        LiteralValue::String(view.name.clone()),
                        LiteralValue::String(view.kind.clone()),
                        LiteralValue::String(view.query.clone()),
                        LiteralValue::String(view.sorting_key.clone()),
                        LiteralValue::UInt(view.parts),
                        LiteralValue::UInt(view.rows),
                        LiteralValue::UInt(view.bytes),
                    ],
                );
            }
        }
        SystemTable::Metrics => {
            let parts: u64 = input
                .tables
                .iter()
                .map(|view| view.manifest.as_ref().map(|m| m.parts.len() as u64).unwrap_or(0))
                .sum();
            let rows: u64 = input
                .tables
                .iter()
                .map(|view| {
                    view.manifest
                        .as_ref()
                        .map(|m| m.parts.iter().map(|part| part.rows).sum::<u64>())
                        .unwrap_or(0)
                })
                .sum();
            let bytes: u64 = input
                .tables
                .iter()
                .map(|view| {
                    view.manifest
                        .as_ref()
                        .map(|m| m.parts.iter().map(|part| part.bytes).sum::<u64>())
                        .unwrap_or(0)
                })
                .sum();
            let metrics = [
                ("Tables", input.tables.len() as u64, "Number of tables in this tenant"),
                ("Parts", parts, "Number of active parts in this tenant"),
                ("Rows", rows, "Rows stored in active parts"),
                ("Bytes", bytes, "Bytes stored in active parts"),
                ("Merges", input.merges.len() as u64, "Merges running on this node"),
                ("Dictionaries", input.dictionaries.len() as u64, "Declared dictionaries"),
                ("ViewRefreshes", input.view_refreshes.len() as u64, "Refreshable materialized views"),
                ("QueryLogRows", input.query_log.len() as u64, "Rows in the bounded query log"),
                ("PartLogRows", input.part_log.len() as u64, "Rows in the bounded part log"),
                ("Processes", input.processes.len() as u64, "Statements executing now"),
                ("Replicas", input.replicas.len() as u64, "Replicas visible to this tenant"),
                (
                    "EncryptedTables",
                    input.health.encrypted_tables,
                    "Tables declared with SETTINGS encrypted = 1",
                ),
                (
                    "Ready",
                    u64::from(input.health.ready),
                    "1 when the node can honour its write path",
                ),
                (
                    "ReadonlyNode",
                    u64::from(input.health.modes.contains(&crate::operability::DegradedMode::ReadOnly)),
                    "1 when read_only mode is active",
                ),
                (
                    "ReplicationPaused",
                    u64::from(input.health.modes.contains(&crate::operability::DegradedMode::ReplicationPaused)),
                    "1 when replication pulling is paused",
                ),
                (
                    "DiskLow",
                    u64::from(input.health.modes.contains(&crate::operability::DegradedMode::DiskLow)),
                    "1 when disk_low mode refuses writes",
                ),
            ];
            for (metric, value, description) in metrics {
                push_row(
                    &mut set,
                    vec![
                        LiteralValue::String(metric.into()),
                        LiteralValue::Float(value as f64),
                        LiteralValue::String(description.into()),
                    ],
                );
            }
        }
        SystemTable::Events => {
            // Every event is an accumulated count the logs observed; an event
            // that never happened is a zero, not an omitted row.
            let mut inserted_rows = 0u64;
            for row in &input.query_log {
                inserted_rows += row.written_rows;
            }
            let mut created = 0u64;
            let mut merged = 0u64;
            let mut removed = 0u64;
            for row in &input.part_log {
                match crate::logs::part_event_name(row.kind) {
                    "NewPart" => created += 1,
                    "MergeParts" => merged += 1,
                    "RemovePart" => removed += 1,
                    _ => {}
                }
            }
            let events = [
                ("Query", input.query_log.len() as u64, "Statements that reached the log"),
                ("InsertedRows", inserted_rows, "Rows written by finished inserts"),
                ("CreatedParts", created, "Parts created in the log window"),
                ("MergedParts", merged, "Merge results created in the log window"),
                ("RemovedParts", removed, "Parts removed in the log window"),
                ("Mutations", input.mutations.len() as u64, "Mutation commands observed"),
                (
                    "WriteRefused",
                    input.refused_writes,
                    "Writes refused by a degraded mode",
                ),
                (
                    "MergesPaused",
                    u64::from(input.health.merges_paused),
                    "1 when merge execution is paused by an operator hook",
                ),
            ];
            for (event, value, description) in events {
                push_row(
                    &mut set,
                    vec![
                        LiteralValue::String(event.into()),
                        LiteralValue::Float(value as f64),
                        LiteralValue::String(description.into()),
                    ],
                );
            }
        }
        SystemTable::AsynchronousMetrics => {
            let parts: u64 = input
                .tables
                .iter()
                .map(|view| view.manifest.as_ref().map(|m| m.parts.len() as u64).unwrap_or(0))
                .sum();
            let rows: u64 = input
                .tables
                .iter()
                .map(|view| {
                    view.manifest
                        .as_ref()
                        .map(|m| m.parts.iter().map(|part| part.rows).sum::<u64>())
                        .unwrap_or(0)
                })
                .sum();
            let bytes: u64 = input
                .tables
                .iter()
                .map(|view| {
                    view.manifest
                        .as_ref()
                        .map(|m| m.parts.iter().map(|part| part.bytes).sum::<u64>())
                        .unwrap_or(0)
                })
                .sum();
            let metrics = [
                ("NumberOfTables", input.tables.len() as u64, "Tables in this tenant"),
                ("NumberOfParts", parts, "Active parts in this tenant"),
                ("TotalRows", rows, "Rows in active parts"),
                ("TotalBytes", bytes, "Bytes in active parts"),
                ("NumberOfDictionaries", input.dictionaries.len() as u64, "Declared dictionaries"),
                ("NumberOfReplicas", input.replicas.len() as u64, "Replicas visible to this tenant"),
                ("NumberOfClusters", input.clusters.len() as u64, "Cluster replicas visible to this node"),
                (
                    "NumberOfEncryptedTables",
                    input.health.encrypted_tables,
                    "Tables declared with SETTINGS encrypted = 1",
                ),
                (
                    "NodeReady",
                    u64::from(input.health.ready),
                    "1 when the node can honour its write path",
                ),
            ];
            for (metric, value, description) in metrics {
                push_row(
                    &mut set,
                    vec![
                        LiteralValue::String(metric.into()),
                        LiteralValue::Float(value as f64),
                        LiteralValue::String(description.into()),
                    ],
                );
            }
        }
        SystemTable::QueryLog => {
            for row in &input.query_log {
                push_row(
                    &mut set,
                    vec![
                        LiteralValue::UInt(row.kind as u64),
                        LiteralValue::Date(row.event_date),
                        LiteralValue::DateTime(row.event_time as i64 / 1000),
                        LiteralValue::DateTime(row.query_start_time as i64 / 1000),
                        LiteralValue::UInt(row.query_duration_ms),
                        LiteralValue::String(row.query_id.clone()),
                        LiteralValue::String(row.query.clone()),
                        LiteralValue::String(row.user.clone()),
                        LiteralValue::String(row.tenant.clone()),
                        LiteralValue::UInt(row.is_initial_query as u64),
                        LiteralValue::UInt(row.read_rows),
                        LiteralValue::UInt(row.read_bytes),
                        LiteralValue::UInt(row.written_rows),
                        LiteralValue::UInt(row.result_rows),
                        LiteralValue::UInt(row.memory_usage),
                        LiteralValue::UInt(row.exception_code as u64),
                        LiteralValue::String(row.exception.clone()),
                        LiteralValue::String(row.settings.clone()),
                        LiteralValue::UInt(row.cancelled as u64),
                    ],
                );
            }
        }
        SystemTable::PartLog => {
            for row in &input.part_log {
                push_row(
                    &mut set,
                    vec![
                        LiteralValue::UInt(row.kind as u64),
                        LiteralValue::Date(row.event_date),
                        LiteralValue::DateTime(row.event_time as i64 / 1000),
                        LiteralValue::UInt(row.duration_ms),
                        LiteralValue::String(row.database.clone()),
                        LiteralValue::String(row.table.clone()),
                        LiteralValue::String(row.part_name.clone()),
                        LiteralValue::String(row.partition_id.clone()),
                        LiteralValue::UInt(row.rows),
                        LiteralValue::UInt(row.size_in_bytes),
                        LiteralValue::String(row.merged_from.clone()),
                        LiteralValue::String(row.error.clone()),
                    ],
                );
            }
        }
        SystemTable::Processes => {
            for row in &input.processes {
                push_row(
                    &mut set,
                    vec![
                        LiteralValue::String(row.query_id.clone()),
                        LiteralValue::String(row.user.clone()),
                        LiteralValue::String(row.tenant.clone()),
                        LiteralValue::String(row.address.clone()),
                        LiteralValue::Float(row.elapsed),
                        LiteralValue::UInt(row.read_rows),
                        LiteralValue::UInt(row.read_bytes),
                        LiteralValue::UInt(row.memory_usage),
                        LiteralValue::UInt(row.is_cancelled as u64),
                        LiteralValue::String(row.query.clone()),
                    ],
                );
            }
        }
        SystemTable::Mutations => {
            for state in &input.mutations {
                let reason = state.failure_reason().unwrap_or_default();
                push_row(
                    &mut set,
                    vec![
                        LiteralValue::String(state.database.clone()),
                        LiteralValue::String(state.table.clone()),
                        LiteralValue::String(state.command.mutation_id.to_string()),
                        LiteralValue::String(state.command.command.clone()),
                        LiteralValue::DateTime((state.command.create_time_ms / 1000) as i64),
                        LiteralValue::UInt(state.parts_to_do.len() as u64),
                        LiteralValue::String(state.parts_to_do.join(", ")),
                        LiteralValue::UInt(u64::from(state.is_done())),
                        LiteralValue::String(
                            state
                                .parts_to_do
                                .first()
                                .cloned()
                                .unwrap_or_default(),
                        ),
                        LiteralValue::DateTime(
                            (state.failed_at_ms.unwrap_or(0) / 1000) as i64,
                        ),
                        LiteralValue::String(reason.to_string()),
                    ],
                );
            }
        }
    }
    set.rows = set.columns.values().map(Vec::len).max().unwrap_or(0);
    set
}

fn push_row(set: &mut RowSet, values: Vec<LiteralValue>) {
    for (ordinal, value) in values.into_iter().enumerate() {
        set.push(ordinal as u16, value);
    }
}

fn push_part_row(
    set: &mut RowSet,
    info: &ColumnarTableInfo,
    part: &ManifestPart,
    active: u8,
) {
    let (level, seq) = parse_part_name(&part.part_name).unwrap_or((0, part.seq));
    let modification_time = 0;
    push_row(
        set,
        vec![
            LiteralValue::String(info.database.clone()),
            LiteralValue::String(info.name.clone()),
            LiteralValue::String(part.part_name.clone()),
            LiteralValue::String(part.partition_id.clone()),
            LiteralValue::UInt(level as u64),
            LiteralValue::UInt(part.rows),
            LiteralValue::UInt(part.bytes),
            LiteralValue::UInt(active as u64),
            LiteralValue::UInt(modification_time),
            LiteralValue::UInt(part.footer_crc32 as u64),
            LiteralValue::String(part.min_key.as_deref().map(hex).unwrap_or_default()),
            LiteralValue::String(part.max_key.as_deref().map(hex).unwrap_or_default()),
        ],
    );
    let _ = seq;
}

fn parse_part_name(name: &str) -> Option<(u8, u64)> {
    let file = name.rsplit('/').next()?.strip_suffix(".part")?;
    let (level, seq) = file.split_once('-')?;
    Some((level.parse().ok()?, seq.parse().ok()?))
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn partition_key_text(spec: &PartitionSpec) -> String {
    match spec {
        PartitionSpec::None => String::new(),
        PartitionSpec::ToYYYYMM { column } => format!("toYYYYMM({column})"),
        PartitionSpec::ToYYYYMMDD { column } => format!("toYYYYMMDD({column})"),
        PartitionSpec::Column { column } => column.clone(),
    }
}

/// The result column metas for a system table, in descriptor order.
pub fn schema(table: SystemTable) -> Vec<ColumnMeta> {
    descriptor(table)
        .columns
        .into_iter()
        .map(|column| ColumnMeta {
            name: column.name,
            domain: column.domain,
            nullable: false,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user_info() -> ColumnarTableInfo {
        ColumnarTableInfo {
            table_id: Uuid::from_u128(7),
            namespace: "n".into(),
            database: "default".into(),
            name: "events".into(),
            engine: "MergeTree".into(),
            columns: vec![
                col("id", 0, ValueDomain::Uint64),
                col("d", 1, ValueDomain::Date),
            ],
            order_by: vec!["d".into(), "id".into()],
            primary_key: vec!["d".into()],
            partition_by: PartitionSpec::ToYYYYMM {
                column: "d".into(),
            },
            schema_version: 1,
            index_granularity: 8192,
            settings: BTreeMap::new(),
            create_query: "CREATE TABLE events (id UInt64, d Date) ENGINE=MergeTree ORDER BY (d, id)".into(),
            sample_by: None,
            source: TableSource::User {
                database: "default".into(),
                table: "events".into(),
            },
        }
    }

    /// T094/T105: no manifest means `parts = 0`, not a fake part.
    #[test]
    fn system_parts_with_zero_parts_is_zero_not_a_fake_part() {
        let input = SystemInput {
            namespace: "n".into(),
            tables: vec![TableView {
                info: user_info(),
                manifest: None,
                quarantined: Vec::new(),
            }],
            merges: Vec::new(),
            ..SystemInput::default()
        };
        let parts = build(&input, SystemTable::Parts);
        assert_eq!(parts.rows, 0);
        let tables = build(&input, SystemTable::Tables);
        assert_eq!(tables.rows, 1);
        assert_eq!(tables.columns[&7], vec![LiteralValue::UInt(0)]);
        assert_eq!(tables.columns[&8], vec![LiteralValue::UInt(0)]);
    }

    /// T104: an unknown system name is `60`; a known-but-unbuilt one is `48`;
    /// neither is an empty success.
    #[test]
    fn unbacked_and_unknown_system_tables_refuse_48_60_never_an_empty_success() {
        let unbuilt = resolve("zookeeper").unwrap_err();
        assert_eq!(unbuilt.code(), 48);
        assert!(format!("{unbuilt}").contains("system.zookeeper"));
        let unknown = resolve("nonsense").unwrap_err();
        assert_eq!(unknown.code(), 60);
        assert!(format!("{unknown}").contains("system.nonsense"));
        assert!(resolve("tables").is_ok());
    }

    /// T104: a quarantined part shows as `active = 0` and the manifest part as
    /// `active = 1`.
    #[test]
    fn system_parts_reports_a_quarantined_row() {
        let manifest = ManifestFile {
            version: crate::manifest::MANIFEST_VERSION,
            generation: 1,
            table_id: Uuid::from_u128(7),
            schema_version: 1,
            next_part_seq: 3,
            next_block_seq: 1,
            flushed_lsn: 0,
            parts: vec![ManifestPart {
                part_name: "202601/0-1.part".into(),
                partition_id: "202601".into(),
                level: 0,
                seq: 1,
                rows: 5,
                bytes: 100,
                min_key: None,
                max_key: None,
                min_ts: None,
                max_ts: None,
                flushed_lsn: 0,
                footer_crc32: 1,
            }],
        };
        let input = SystemInput {
            namespace: "n".into(),
            tables: vec![TableView {
                info: user_info(),
                manifest: Some(manifest),
                quarantined: vec![ManifestPart {
                    part_name: "202601/0-2.part".into(),
                    partition_id: "202601".into(),
                    level: 0,
                    seq: 2,
                    rows: 0,
                    bytes: 0,
                    min_key: None,
                    max_key: None,
                    min_ts: None,
                    max_ts: None,
                    flushed_lsn: 0,
                    footer_crc32: 0,
                }],
            }],
            merges: Vec::new(),
            ..SystemInput::default()
        };
        let set = build(&input, SystemTable::Parts);
        assert_eq!(set.rows, 2);
        assert_eq!(
            set.columns[&7],
            vec![LiteralValue::UInt(1), LiteralValue::UInt(0)]
        );
        assert_eq!(
            set.columns[&2],
            vec![
                LiteralValue::String("202601/0-1.part".into()),
                LiteralValue::String("202601/0-2.part".into())
            ]
        );
    }

    /// T104: `system.tables` and `system.columns` are the live catalog.
    #[test]
    fn system_tables_and_columns_reflect_live_catalog() {
        let input = SystemInput {
            namespace: "n".into(),
            tables: vec![TableView {
                info: user_info(),
                manifest: None,
                quarantined: Vec::new(),
            }],
            merges: Vec::new(),
            ..SystemInput::default()
        };
        let tables = build(&input, SystemTable::Tables);
        assert_eq!(tables.rows, 1);
        assert_eq!(
            tables.columns[&1],
            vec![LiteralValue::String("events".into())]
        );
        assert_eq!(
            tables.columns[&9],
            vec![LiteralValue::String("d, id".into())]
        );
        let columns = build(&input, SystemTable::Columns);
        assert_eq!(columns.rows, 2);
        assert_eq!(
            columns.columns[&2],
            vec![
                LiteralValue::String("id".into()),
                LiteralValue::String("d".into())
            ]
        );
        assert_eq!(
            columns.columns[&3],
            vec![
                LiteralValue::String("UInt64".into()),
                LiteralValue::String("Date".into())
            ]
        );
    }

    /// T104: `system.parts` reflects the manifest; a part file on disk that the
    /// manifest does not name is not a row.
    #[test]
    fn system_parts_reflects_the_manifest_not_the_directory() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("orphan.part"), b"not a part").unwrap();
        let input = SystemInput {
            namespace: "n".into(),
            tables: vec![TableView {
                info: user_info(),
                manifest: Some(ManifestFile {
                    version: crate::manifest::MANIFEST_VERSION,
                    generation: 1,
                    table_id: Uuid::from_u128(7),
                    schema_version: 1,
                    next_part_seq: 1,
                    next_block_seq: 1,
                    flushed_lsn: 0,
                    parts: Vec::new(),
                }),
                quarantined: Vec::new(),
            }],
            merges: Vec::new(),
            ..SystemInput::default()
        };
        let parts = build(&input, SystemTable::Parts);
        assert_eq!(parts.rows, 0, "the orphan file is not in the manifest");
    }

    /// T104: a merge row exists only while the scheduler holds the job.
    #[tokio::test]
    async fn system_merges_removes_the_row_when_the_merge_ends() {
        use crate::engine::ColumnarEngine;
        let dir = tempfile::tempdir().unwrap();
        let engine = ColumnarEngine::open(
            dir.path().to_path_buf(),
            crate::engine::ColumnarEngineConfig::default(),
        )
        .await
        .unwrap();
        // The node-wide merge registry is filtered to tables this namespace owns
        // (`FR-CH-231/234`, `T210`), so the live registry test registers the
        // real table the merge names.
        engine.catalog().create("n", user_info()).unwrap();
        let job = Uuid::now_v7();
        engine.merge_started(
            job,
            MergeView {
                job_id: job,
                database: "default".into(),
                table: "events".into(),
                elapsed: 0.0,
                progress: 0.0,
                num_parts: 2,
                source_part_names: vec!["a".into(), "b".into()],
                result_part_name: "c".into(),
                memory_usage: 0,
            },
        );
        assert_eq!(build(&engine.system_input("n"), SystemTable::Merges).rows, 1);
        engine.merge_finished(job);
        assert_eq!(build(&engine.system_input("n"), SystemTable::Merges).rows, 0);
    }

    /// T104: a system scan decodes through the same DataSet shape and counters.
    #[test]
    fn system_rows_scan_through_the_same_dataset_and_counters() {
        let input = SystemInput {
            namespace: "n".into(),
            tables: vec![TableView {
                info: user_info(),
                manifest: None,
                quarantined: Vec::new(),
            }],
            merges: Vec::new(),
            ..SystemInput::default()
        };
        let set = build(&input, SystemTable::Tables);
        let data = set.scan(&[0, 1, 7], None).unwrap();
        assert_eq!(data.rows, 1);
        assert_eq!(data.counters.parts_read, 1);
        assert_eq!(data.counters.rows_read, 1);
        assert!(data.counters.granules_read >= 1);
        assert!(data.counters.bytes_read > 0);
        assert_eq!(data.columns[&1], vec![LiteralValue::String("events".into())]);
    }
}
