//! `LIMIT`/`OFFSET` (T093).

use crate::error::ColumnarError;

use super::DataSet;

/// Keep `[offset, offset + limit)` rows. The scan may already have stopped early
/// when the plan proved that no filter precedes the limit.
pub fn apply(data: &mut DataSet, limit: u64, offset: u64) -> Result<(), ColumnarError> {
    let start = usize::try_from(offset)
        .map_err(|_| ColumnarError::bad_argument("limit_offset", "offset too large"))?
        .min(data.rows);
    let take = usize::try_from(limit)
        .map_err(|_| ColumnarError::bad_argument("limit_limit", "limit too large"))?;
    let end = start.saturating_add(take).min(data.rows);
    let keep: Vec<usize> = (start..end).collect();
    data.select_rows(&keep);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::{ManifestFile, ManifestPart, MANIFEST_VERSION};
    use crate::part::writer::{write_part, PartWriteRequest};
    use crate::plain::{encode_column, BlockColumn};
    use crate::exec::scan::scan;
    use crate::exec::{ReadContext, ReadSnapshot};
    use spacestorage_query::cancel::CancelToken;
    use spacestorage_query::columnar_ir::{ColumnDef, ColumnarPrune, ColumnarTableInfo, PartitionSpec, TableSource};
    use spacestorage_query::relational::LiteralValue;
    use spacestorage_types::ValueDomain;
    use std::collections::BTreeMap;
    use std::sync::Arc;
    use uuid::Uuid;

    fn make_data(values: &[u64]) -> DataSet {
        let mut data = DataSet::default();
        data.rows = values.len();
        data.columns
            .insert(0, values.iter().copied().map(LiteralValue::UInt).collect());
        data.domains.insert(0, ValueDomain::Uint64);
        data
    }

    #[test]
    fn limit_and_offset_keep_the_requested_window() {
        let mut data = make_data(&[1, 2, 3, 4, 5]);
        apply(&mut data, 2, 1).unwrap();
        assert_eq!(
            data.columns[&0],
            vec![LiteralValue::UInt(2), LiteralValue::UInt(3)]
        );
        let mut empty = make_data(&[1]);
        apply(&mut empty, 0, 0).unwrap();
        assert_eq!(empty.rows, 0);
    }

    /// T093: a limit hint stops the scan before the last granule.
    #[test]
    fn limit_stops_the_scan_before_the_last_granule() {
        let dir = tempfile::tempdir().unwrap();
        let values: Vec<LiteralValue> = (0..6).map(LiteralValue::UInt).collect();
        let request = PartWriteRequest {
            table_id: Uuid::from_u128(1),
            part_name: "0-1.part".into(),
            partition_id: String::new(),
            level: 0,
            seq: 1,
            schema_version: 1,
            flushed_lsn: 6,
            index_granularity: 2,
            key_columns: vec![0],
            row_count: 6,
            columns: BTreeMap::from([(
                0,
                BlockColumn {
                    column_id: 0,
                    domain: ValueDomain::Uint64,
                    plain: encode_column(ValueDomain::Uint64, &values).unwrap(),
                    nulls: None,
                },
            )]),
            column_codecs: vec![],
            min_ts: None,
            max_ts: None,
        };
        let meta = write_part(&dir.path().join("0-1.part"), &request).unwrap();
        let manifest = ManifestFile {
            version: MANIFEST_VERSION,
            generation: 1,
            table_id: Uuid::from_u128(1),
            schema_version: 1,
            next_part_seq: 2,
            next_block_seq: 1,
            flushed_lsn: 6,
            parts: vec![ManifestPart {
                part_name: "0-1.part".into(),
                partition_id: String::new(),
                level: 0,
                seq: 1,
                rows: meta.rows,
                bytes: meta.bytes,
                min_key: meta.min_key,
                max_key: meta.max_key,
                min_ts: None,
                max_ts: None,
                flushed_lsn: 6,
                footer_crc32: meta.footer_crc32,
            }],
        };
        let snapshot = ReadSnapshot {
            manifest: Arc::new(manifest),
            dir: dir.path().to_path_buf(),
            cipher: None,
        };
        let descriptor = ColumnarTableInfo {
            table_id: Uuid::from_u128(1),
            namespace: "n".into(),
            database: "db".into(),
            name: "t".into(),
            engine: "MergeTree".into(),
            columns: vec![ColumnDef {
                name: "id".into(),
                ordinal: 0,
                domain: ValueDomain::Uint64,
                nullable: false,
                default: None,
                comment: None,
                codec: None,
            }],
            order_by: vec!["id".into()],
            primary_key: vec!["id".into()],
            partition_by: PartitionSpec::None,
            schema_version: 1,
            index_granularity: 2,
            settings: BTreeMap::new(),
            create_query: String::new(),
            sample_by: None,
            source: TableSource::User {
                database: "db".into(),
                table: "t".into(),
            },
        };
        let prune = ColumnarPrune {
            table: "t".into(),
            partitions: Vec::new(),
            partition_pruned: false,
            key_ranges: Vec::new(),
            skip_probes: Vec::new(),
            filter_ranges: Vec::new(),
            projected_columns: vec![0],
            limit_hint: Some(2),
            read_columns: 1,
            projection: None,
            source: TableSource::User {
                database: "db".into(),
                table: "t".into(),
            },
        };
        let cancel = CancelToken::new();
        let ctx = ReadContext {
            snapshot: &snapshot,
            descriptor: &descriptor,
            prune: &prune,
            cancel: &cancel,
            system: None,
            sources: &[],
            join_max_bytes: 0,
            progress: None,
            inline: None,
            dictionaries: None,
            settings: None,
        };
        let mut data = scan(&ctx, &[0], Some(2), &mut crate::exec::ResultBudget::unbounded()).unwrap();
        assert!(data.counters.granules_read < 3, "read all granules");
        apply(&mut data, 2, 0).unwrap();
        assert_eq!(data.rows, 2);
    }
}
