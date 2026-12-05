//! Mark-driven scan with partition, key-range and min/max pruning (T084/T089).

use spacestorage_types::ValueDomain;

use crate::error::ColumnarError;
use crate::part::reader::PartReader;

use super::{literal_bytes, DataSet, ReadContext, ResultBudget, ScanCounters};

/// Decode only `projection` from the parts the prune allows.
///
/// `T237`: every decoded granule is charged to `budget` as soon as it lands in
/// the result, so the buffer cannot grow past the statement's declared budget
/// (or the node's admission cap) without a `241` refusal.
pub fn scan(
    ctx: &ReadContext<'_>,
    projection: &[u16],
    stop_after: Option<usize>,
    budget: &mut ResultBudget,
) -> Result<DataSet, ColumnarError> {
    if matches!(
        ctx.descriptor.source,
        spacestorage_query::columnar_ir::TableSource::System(_)
    ) {
        let Some(rows) = ctx.system else {
            return Err(ColumnarError::not_implemented(
                "system_scan",
                format!("no live source for system.{}", ctx.descriptor.name),
            ));
        };
        let data = rows.scan(projection, stop_after)?;
        let bytes: u64 = data
            .columns
            .values()
            .flat_map(|values| values.iter())
            .map(literal_bytes)
            .sum();
        budget.charge(bytes)?;
        return Ok(data);
    }

    let mut domains: Vec<ValueDomain> = Vec::new();
    for column in &ctx.descriptor.columns {
        let index = column.ordinal as usize;
        if domains.len() <= index {
            domains.resize(index + 1, ValueDomain::Uint64);
        }
        domains[index] = column.domain;
    }

    let mut data = DataSet::default();
    let mut counters = ScanCounters::default();
    let mut rows_seen = 0usize;
    // Even an empty scan has the projected columns, so a later project stage can
    // resolve them and emit an empty batch/schema.
    for ordinal in projection {
        let index = *ordinal as usize;
        let domain = domains.get(index).copied().ok_or_else(|| {
            ColumnarError::bad_argument(
                "scan_projection",
                format!("ordinal {ordinal} is not in the descriptor"),
            )
        })?;
        data.domains.insert(index, domain);
        data.columns.entry(*ordinal).or_default();
    }

    for part in &ctx.snapshot.manifest.parts {
        if ctx.prune.partition_pruned
            && !ctx
                .prune
                .partitions
                .iter()
                .any(|candidate| candidate == &part.partition_id)
        {
            continue;
        }
        if part_pruned(part.min_key.as_deref(), part.max_key.as_deref(), ctx) {
            continue;
        }

        let path = ctx.snapshot.dir.join(&part.part_name);
        let reader = PartReader::open(&path)?;
        counters.parts_read += 1;
        for granule in 0..reader.granule_count() {
            if ctx.cancel.is_cancelled() {
                return Err(ColumnarError::Cancelled);
            }
            if granule_pruned(&reader, granule, ctx) {
                continue;
            }
            reader.reset_counters();
            let batch = reader.read_granule(granule as u32, projection, &domains)?;
            let read = reader.counters();
            counters.granules_read += 1;
            counters.rows_read += batch.rows as u64;
            counters.bytes_read += read.bytes_read;
            rows_seen += batch.rows as usize;

            let mut granule_bytes = 0u64;
            for column in batch.columns {
                data.domains
                    .entry(column.ordinal as usize)
                    .or_insert(column.domain);
                let values =
                    crate::plain::decode_column(column.domain, &column.plain, batch.rows as usize)?;
                granule_bytes += values.iter().map(literal_bytes).sum::<u64>();
                data.columns
                    .entry(column.ordinal)
                    .or_default()
                    .extend(values);
            }
            budget.charge(granule_bytes)?;
            if let Some(limit) = stop_after {
                if rows_seen >= limit {
                    data.rows = rows_seen;
                    data.counters = counters;
                    return Ok(data);
                }
            }
        }
    }
    data.rows = rows_seen;
    data.counters = counters;
    Ok(data)
}

fn part_pruned(min_key: Option<&[u8]>, max_key: Option<&[u8]>, ctx: &ReadContext<'_>) -> bool {
    for range in &ctx.prune.key_ranges {
        if let (Some(lower), Some(max_key)) = (&range.lower, max_key) {
            let before = max_key < lower.encoded.as_slice();
            if before {
                return true;
            }
        }
        if let (Some(upper), Some(min_key)) = (&range.upper, min_key) {
            let after = min_key > upper.encoded.as_slice();
            if after {
                return true;
            }
        }
    }
    false
}

fn granule_pruned(reader: &PartReader, granule: usize, ctx: &ReadContext<'_>) -> bool {
    for range in &ctx.prune.key_ranges {
        let Some(summary) = reader.summary(granule, range.column) else {
            continue;
        };
        if !summary.present {
            continue;
        }
        if let (Some(lower), Some(max)) = (&range.lower, &summary.max) {
            if max.as_slice() < lower.encoded.as_slice() {
                return true;
            }
        }
        if let (Some(upper), Some(min)) = (&range.upper, &summary.min) {
            if min.as_slice() > upper.encoded.as_slice() {
                return true;
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::{ManifestFile, ManifestPart, MANIFEST_VERSION};
    use crate::part::writer::{write_part, PartWriteRequest};
    use crate::plain::{encode_column, BlockColumn};
    use spacestorage_query::cancel::CancelToken;
    use spacestorage_query::columnar_ir::{ColumnDef, ColumnarPrune, ColumnarTableInfo, PartitionSpec, PredicateRange, SystemTable, TableSource};
    use spacestorage_query::relational::{ColumnRef, LiteralValue};
    use std::collections::BTreeMap;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use uuid::Uuid;

    fn descriptor() -> ColumnarTableInfo {
        ColumnarTableInfo {
            table_id: Uuid::from_u128(1),
            namespace: "n".into(),
            database: "db".into(),
            name: "t".into(),
            engine: "MergeTree".into(),
            columns: vec![
                ColumnDef { name: "d".into(), ordinal: 0, domain: ValueDomain::Uint64, nullable: false, default: None, comment: None },
                ColumnDef { name: "id".into(), ordinal: 1, domain: ValueDomain::Uint64, nullable: false, default: None, comment: None },
            ],
            order_by: vec!["id".into()],
            primary_key: vec!["id".into()],
            partition_by: PartitionSpec::Column { column: "d".into() },
            schema_version: 1,
            index_granularity: 2,
            settings: BTreeMap::new(),
            create_query: String::new(),
            source: TableSource::User { database: "db".into(), table: "t".into() },
        }
    }

    fn write_part_file(dir: &Path, name: &str, partition: &str, ids: &[u64]) -> (PathBuf, ManifestPart) {
        let values: Vec<LiteralValue> = ids.iter().copied().map(LiteralValue::UInt).collect();
        let request = PartWriteRequest {
            table_id: Uuid::from_u128(1),
            part_name: name.into(),
            partition_id: partition.into(),
            level: 0,
            seq: 1,
            schema_version: 1,
            flushed_lsn: 10,
            index_granularity: 2,
            key_columns: vec![1],
            row_count: ids.len() as u32,
            columns: BTreeMap::from([
                (0, BlockColumn { column_id: 0, domain: ValueDomain::Uint64, plain: encode_column(ValueDomain::Uint64, &values).unwrap() }),
                (1, BlockColumn { column_id: 1, domain: ValueDomain::Uint64, plain: encode_column(ValueDomain::Uint64, &values).unwrap() }),
            ]),
            min_ts: None,
            max_ts: None,
        };
        let path = dir.join(name);
        let meta = write_part(&path, &request).unwrap();
        (
            path,
            ManifestPart {
                part_name: name.into(),
                partition_id: partition.into(),
                level: 0,
                seq: 1,
                rows: meta.rows,
                bytes: meta.bytes,
                min_key: meta.min_key,
                max_key: meta.max_key,
                min_ts: None,
                max_ts: None,
                flushed_lsn: 10,
                footer_crc32: meta.footer_crc32,
            },
        )
    }

    fn context<'a>(
        snapshot: &'a super::super::ReadSnapshot,
        descriptor: &'a ColumnarTableInfo,
        prune: &'a ColumnarPrune,
        cancel: &'a CancelToken,
    ) -> ReadContext<'a> {
        ReadContext { snapshot, descriptor, prune, cancel, system: None }
    }

    fn prune(partitions: Vec<&str>, ranges: Vec<PredicateRange>) -> ColumnarPrune {
        ColumnarPrune {
            table: "t".into(),
            partitions: partitions.into_iter().map(str::to_string).collect(),
            partition_pruned: true,
            key_ranges: ranges,
            projected_columns: vec![1],
            limit_hint: None,
            read_columns: 1,
            source: TableSource::User { database: "db".into(), table: "t".into() },
        }
    }

    /// T084: partition, key-range and granule pruning happen, and the counters
    /// are real.
    #[test]
    fn scan_prunes_partitions_granules_and_minmax_and_reports_counters() {
        let dir = tempfile::tempdir().unwrap();
        let (_, kept) = write_part_file(dir.path(), "a.part", "202601", &[1, 2, 3, 4]);
        let (_, other) = write_part_file(dir.path(), "b.part", "202602", &[9, 10]);
        let manifest = ManifestFile {
            version: MANIFEST_VERSION,
            generation: 1,
            table_id: Uuid::from_u128(1),
            schema_version: 1,
            next_part_seq: 3,
            next_block_seq: 1,
            flushed_lsn: 10,
            parts: vec![kept, other],
        };
        let snapshot = super::super::ReadSnapshot { manifest: Arc::new(manifest), dir: dir.path().to_path_buf() };
        let descriptor = descriptor();
        // Keep 202601 and prune granules above id=2 (the part has 2 granules).
        let prune = prune(
            vec!["202601"],
            vec![PredicateRange {
                column: 1,
                lower: None,
                upper: Some(spacestorage_query::columnar_ir::Bound {
                    domain: ValueDomain::Uint64,
                    encoded: 2u64.to_be_bytes().to_vec(),
                }),
                lower_inclusive: true,
                upper_inclusive: true,
            }],
        );
        let cancel = CancelToken::new();
        let ctx = context(&snapshot, &descriptor, &prune, &cancel);
        let data = scan(&ctx, &[1], None, &mut ResultBudget::unbounded()).unwrap();
        assert_eq!(data.counters.parts_read, 1);
        assert_eq!(data.counters.granules_read, 1);
        assert_eq!(data.counters.rows_read, 2);
        assert!(data.counters.bytes_read > 0);
        assert_eq!(data.rows, 2);
    }

    /// T237: the scan charges each decoded granule and refuses `241` once the
    /// result would cross the declared budget, instead of buffering every row.
    #[test]
    fn scan_refuses_241_when_the_result_crosses_its_declared_budget() {
        let dir = tempfile::tempdir().unwrap();
        let (_, part) = write_part_file(dir.path(), "a.part", "202601", &[1, 2, 3, 4]);
        let manifest = ManifestFile {
            version: MANIFEST_VERSION,
            generation: 1,
            table_id: Uuid::from_u128(1),
            schema_version: 1,
            next_part_seq: 2,
            next_block_seq: 1,
            flushed_lsn: 10,
            parts: vec![part],
        };
        let snapshot = super::super::ReadSnapshot {
            manifest: Arc::new(manifest),
            dir: dir.path().to_path_buf(),
        };
        let descriptor = descriptor();
        let prune = ColumnarPrune {
            table: "t".into(),
            partitions: Vec::new(),
            partition_pruned: false,
            key_ranges: Vec::new(),
            projected_columns: vec![1],
            limit_hint: None,
            read_columns: 1,
            source: TableSource::User {
                database: "db".into(),
                table: "t".into(),
            },
        };
        let cancel = CancelToken::new();
        let ctx = context(&snapshot, &descriptor, &prune, &cancel);

        // Two rows per granule at 24 bytes each: the first granule (48) fits a
        // 60-byte budget, the second does not.
        let mut budget = ResultBudget::new(None, 60);
        let error = scan(&ctx, &[1], None, &mut budget).unwrap_err();
        assert_eq!(error.code(), 241, "{error:?}");
        assert_eq!(error.name(), "memory_limit_exceeded");
        assert!(budget.charged() <= 60, "no granule was charged past the cap");
        match &error {
            ColumnarError::Quota {
                what,
                observed,
                limit,
            } => {
                assert_eq!(what, "read_result");
                assert!(*observed > *limit, "{error:?}");
                assert_eq!(*limit, 60);
            }
            other => panic!("{other:?}"),
        }
    }

    /// T084: only the projected column is decoded.
    #[test]
    fn scan_decodes_only_projected_columns() {
        let dir = tempfile::tempdir().unwrap();
        let (_, part) = write_part_file(dir.path(), "a.part", "202601", &[1, 2]);
        let manifest = ManifestFile {
            version: MANIFEST_VERSION,
            generation: 1,
            table_id: Uuid::from_u128(1),
            schema_version: 1,
            next_part_seq: 2,
            next_block_seq: 1,
            flushed_lsn: 10,
            parts: vec![part],
        };
        let snapshot = super::super::ReadSnapshot { manifest: Arc::new(manifest), dir: dir.path().to_path_buf() };
        let descriptor = descriptor();
        let prune = ColumnarPrune {
            table: "t".into(),
            partitions: Vec::new(),
            partition_pruned: false,
            key_ranges: Vec::new(),
            projected_columns: vec![1],
            limit_hint: None,
            read_columns: 1,
            source: TableSource::User { database: "db".into(), table: "t".into() },
        };
        let cancel = CancelToken::new();
        let ctx = context(&snapshot, &descriptor, &prune, &cancel);
        let one = scan(&ctx, &[1], None, &mut ResultBudget::unbounded()).unwrap();
        assert_eq!(one.columns.len(), 1);
        assert!(one.columns.contains_key(&1));
        let both = scan(&ctx, &[0, 1], None, &mut ResultBudget::unbounded()).unwrap();
        assert_eq!(both.columns.len(), 2);
        assert!(both.counters.bytes_read > one.counters.bytes_read);
        let _ = LiteralValue::UInt(0);
        let _ = ColumnRef { relation: None, name: "id".into(), ordinal: 1 };
    }

    /// T106: `TableSource::System` travels the same scan and counter path.
    #[test]
    fn system_scan_uses_the_same_prune_and_counter_path() {
        let mut rows = crate::system::RowSet {
            granularity: 4,
            ..crate::system::RowSet::default()
        };
        rows.columns.insert(
            0,
            (0..5)
                .map(|_| LiteralValue::String("default".into()))
                .collect(),
        );
        rows.columns.insert(
            1,
            (0..5)
                .map(|row| LiteralValue::String(format!("t{row}")))
                .collect(),
        );
        rows.rows = 5;

        let descriptor = crate::system::descriptor(SystemTable::Tables);
        let prune = ColumnarPrune {
            table: "tables".into(),
            partitions: Vec::new(),
            partition_pruned: false,
            key_ranges: Vec::new(),
            projected_columns: vec![0, 1],
            limit_hint: None,
            read_columns: 2,
            source: TableSource::System(SystemTable::Tables),
        };
        let snapshot = super::super::ReadSnapshot {
            manifest: Arc::new(ManifestFile {
                version: MANIFEST_VERSION,
                generation: 1,
                table_id: descriptor.table_id,
                schema_version: 1,
                next_part_seq: 1,
                next_block_seq: 1,
                flushed_lsn: 0,
                parts: Vec::new(),
            }),
            dir: PathBuf::new(),
        };
        let cancel = CancelToken::new();
        let ctx = ReadContext {
            snapshot: &snapshot,
            descriptor: &descriptor,
            prune: &prune,
            cancel: &cancel,
            system: Some(&rows),
        };
        let data = scan(&ctx, &[0, 1], None, &mut ResultBudget::unbounded()).unwrap();
        assert_eq!(data.rows, 5);
        assert_eq!(data.counters.parts_read, 1);
        assert_eq!(data.counters.granules_read, 2);
        assert_eq!(data.counters.rows_read, 5);
        assert!(data.counters.bytes_read > 0);
        assert_eq!(data.columns[&1].len(), 5);
    }
}
