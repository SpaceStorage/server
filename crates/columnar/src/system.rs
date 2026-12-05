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
use spacestorage_query::relational::LiteralValue;
use spacestorage_types::ValueDomain;
use uuid::Uuid;

use crate::error::ColumnarError;
use crate::manifest::{ManifestFile, ManifestPart};
use crate::plain::{encode_column, clickhouse_type_name};

/// The four W1 system tables. Anything else is `48` or `60`, never an empty
/// success.
pub const W1_SYSTEM_TABLES: [&str; 4] = ["tables", "columns", "parts", "merges"];

/// Known-but-unbuilt names from `contracts/wire-refusals.md` §6.2 (`48`).
const UNBUILT_SYSTEM_TABLES: [&str; 18] = [
    "databases",
    "parts_columns",
    "settings",
    "functions",
    "metrics",
    "events",
    "asynchronous_metrics",
    "processes",
    "query_log",
    "part_log",
    "mutations",
    "disks",
    "storage_policies",
    "replicas",
    "replication_queue",
    "distributed_ddl_queue",
    "clusters",
    "zookeeper",
];

/// Resolve a `system.<name>` request: a W1 table, `48` for a known-but-unbuilt
/// name, `60` for anything unknown.
pub fn resolve(name: &str) -> Result<SystemTable, ColumnarError> {
    match name {
        "tables" => Ok(SystemTable::Tables),
        "columns" => Ok(SystemTable::Columns),
        "parts" => Ok(SystemTable::Parts),
        "merges" => Ok(SystemTable::Merges),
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
        source: TableSource::System(table),
    }
}

pub fn system_name(table: SystemTable) -> &'static str {
    match table {
        SystemTable::Tables => "tables",
        SystemTable::Columns => "columns",
        SystemTable::Parts => "parts",
        SystemTable::Merges => "merges",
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
    match values.first()? {
        LiteralValue::UInt(_) => Some(ValueDomain::Uint64),
        LiteralValue::Int(_) => Some(ValueDomain::Int64),
        LiteralValue::Float(_) => Some(ValueDomain::Float64),
        LiteralValue::String(_) => Some(ValueDomain::Utf8),
        LiteralValue::FixedString(_) => Some(ValueDomain::FixedString { len: 4 }),
        LiteralValue::Date(_) => Some(ValueDomain::Date),
        LiteralValue::DateTime(_) => Some(ValueDomain::DateTime),
    }
}

/// Build the live row set for one system table from `input`.
pub fn build(input: &SystemInput, table: SystemTable) -> RowSet {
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
                            LiteralValue::String(clickhouse_type_name(column.domain)),
                            LiteralValue::UInt(column.ordinal as u64 + 1),
                            LiteralValue::String(
                                if column.default.is_some() { "DEFAULT".into() } else { String::new() },
                            ),
                            LiteralValue::String(column.default.clone().unwrap_or_default()),
                            LiteralValue::String(String::new()),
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
