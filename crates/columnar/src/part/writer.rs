//! `CLP1` part writer (`contracts/part-format.md` §12.1).
//!
//! The whole write path is synchronous and must be called through
//! `spacestorage_storage::blocking::offload`; it never touches the async worker
//! pool. One `SSB1` block per column per granule, plain encoding, no codec
//! (`Codec::None`) in W1.
//!
//! Rows are stably sorted by the key tuple before encoding, so a part always
//! satisfies the "sorted by `ORDER BY`" invariant and a merge or insert cannot
//! publish an unsorted part. A `Float64` key is refused (`36`).

use std::collections::BTreeMap;
use std::fs::File;
use std::io::Write;
use std::path::Path;
use std::sync::Arc;

use spacestorage_codec::{BlockFlags, BlockHeader, Codec, Encoding};
use spacestorage_query::columnar_ir::encode_key;
use spacestorage_query::relational::LiteralValue;
use spacestorage_types::ValueDomain;
use uuid::Uuid;

use crate::error::ColumnarError;
use crate::index::minmax::build_summary;
use crate::part::footer::{PartFooter, PartHeader};
use crate::part::{ColumnSummary, GranuleMeta, Mark, PartMeta};
use crate::plain::{BlockColumn, decode_column, encode_column};

/// The encryption seam. W1 accepts only `None`; enabling a cipher is W7 work.
pub trait PartCipher: Send + Sync {
    /// The AEAD algorithm id the `SSB1` encryption header would carry.
    fn algorithm_id(&self) -> u16;
}

pub type SharedPartCipher = Arc<dyn PartCipher>;

/// Writer knobs. `cipher` exists from day one so enabling encryption is a
/// config change, not a format rewrite.
#[derive(Clone, Default)]
pub struct PartWriterConfig {
    pub cipher: Option<SharedPartCipher>,
    /// Largest `SSB1` payload a granule column may produce (default 64 MiB).
    pub max_block_bytes: usize,
}

impl std::fmt::Debug for PartWriterConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PartWriterConfig")
            .field("cipher", &self.cipher.is_some())
            .field("max_block_bytes", &self.max_block_bytes)
            .finish()
    }
}

impl PartWriterConfig {
    pub fn default_with_max_block_bytes(max_block_bytes: usize) -> Self {
        Self {
            cipher: None,
            max_block_bytes,
        }
    }

    fn max_block_bytes(&self) -> usize {
        if self.max_block_bytes == 0 {
            64 * 1024 * 1024
        } else {
            self.max_block_bytes
        }
    }
}

/// Everything needed to write one immutable part.
#[derive(Debug, Clone)]
pub struct PartWriteRequest {
    pub table_id: Uuid,
    pub part_name: String,
    pub partition_id: String,
    pub level: u8,
    pub seq: u64,
    pub schema_version: u64,
    pub flushed_lsn: u64,
    pub index_granularity: u32,
    /// `ORDER BY` column ordinals.
    pub key_columns: Vec<u16>,
    pub row_count: u32,
    /// Full columns, keyed by ordinal.
    pub columns: BTreeMap<u16, BlockColumn>,
    pub min_ts: Option<i64>,
    pub max_ts: Option<i64>,
}

/// Write `<path>.tmp`, fsync it, rename it to `path`, then fsync the directory.
pub fn write_part(path: &Path, request: &PartWriteRequest) -> Result<PartMeta, ColumnarError> {
    write_part_with(path, request, &PartWriterConfig::default())
}

pub fn write_part_with(
    path: &Path,
    request: &PartWriteRequest,
    config: &PartWriterConfig,
) -> Result<PartMeta, ColumnarError> {
    if config.cipher.is_some() {
        return Err(ColumnarError::not_implemented(
            "part_encryption",
            "W1 writes cleartext parts; encryption is the W7 seam",
        ));
    }
    if request.row_count == 0 {
        return Err(ColumnarError::bad_argument("row_count", "a part must have rows"));
    }
    if request.index_granularity == 0 {
        return Err(ColumnarError::bad_argument("index_granularity", "must be > 0"));
    }
    let column_count = u16::try_from(request.columns.len()).map_err(|_| {
        ColumnarError::bad_argument("column_count", "more than 65535 columns")
    })?;
    if column_count == 0 {
        return Err(ColumnarError::bad_argument("column_count", "no columns"));
    }
    for ordinal in 0..column_count {
        if !request.columns.contains_key(&ordinal) {
            return Err(ColumnarError::bad_argument(
                "column_ordinals",
                format!("missing ordinal {ordinal}"),
            ));
        }
    }

    // Decode every column once. Values are needed for sorting and summaries.
    let rows = request.row_count as usize;
    let mut values: BTreeMap<u16, Vec<LiteralValue>> = BTreeMap::new();
    for (ordinal, column) in &request.columns {
        if column.column_id != *ordinal {
            return Err(ColumnarError::bad_argument(
                "column_ordinal",
                format!("id={} ordinal={ordinal}", column.column_id),
            ));
        }
        // A fixed-width block has exactly `width * rows` bytes. A short or
        // overlong value is a bad argument at write time (36), never a silently
        // truncated/padded file.
        if let Some(width) = crate::plain::fixed_row_width(column.domain) {
            let expected = width.checked_mul(rows).ok_or_else(|| {
                ColumnarError::bad_argument("column_width", "fixwidth size overflow")
            })?;
            if column.plain.len() != expected {
                return Err(ColumnarError::bad_argument(
                    "column_width",
                    format!(
                        "ordinal={ordinal} domain={} rows={rows} width={width} bytes={} expected={expected}",
                        column.domain.report_name(),
                        column.plain.len()
                    ),
                ));
            }
        }
        let decoded = decode_column(column.domain, &column.plain, rows)?;
        values.insert(*ordinal, decoded);
    }

    // Key tuples per row, in `ORDER BY` order.
    if request.key_columns.is_empty() {
        return Err(ColumnarError::bad_argument("order_by", "empty key"));
    }
    let mut row_keys: Vec<Vec<u8>> = Vec::with_capacity(rows);
    for row in 0..rows {
        let mut key = Vec::new();
        for ordinal in &request.key_columns {
            let column = request.columns.get(ordinal).ok_or_else(|| {
                ColumnarError::bad_argument("order_by", format!("unknown column {ordinal}"))
            })?;
            if column.domain == ValueDomain::Float64 || column.domain == ValueDomain::Float32 {
                return Err(ColumnarError::bad_argument(
                    "float_sorting_key",
                    format!("column {ordinal} ({}) is not a legal sorting key", column.domain.report_name()),
                ));
            }
            let value = &values[ordinal][row];
            let encoded = encode_key(column.domain, value).ok_or_else(|| {
                ColumnarError::bad_argument(
                    "order_by",
                    format!("column {ordinal} has no key encoding"),
                )
            })?;
            key.extend_from_slice(&encoded);
        }
        row_keys.push(key);
    }

    // Stable sort by key; equal keys keep their input order.
    let mut order: Vec<u32> = (0..request.row_count).collect();
    order.sort_by(|left, right| {
        row_keys[*left as usize]
            .cmp(&row_keys[*right as usize])
            .then(left.cmp(right))
    });

    let granularity = request.index_granularity as usize;
    let granule_count = rows.div_ceil(granularity);
    if granule_count > u32::MAX as usize {
        return Err(ColumnarError::bad_argument("granule_count", "too many granules"));
    }

    let header = PartHeader::new(
        request.table_id,
        request.part_name.clone(),
        request.partition_id.clone(),
        request.level,
        request.seq,
        request.schema_version,
    );
    let mut file = header.encode();
    let blocks_offset = file.len() as u64;

    let mut marks: Vec<Mark> = Vec::with_capacity(granule_count * column_count as usize);
    let mut summaries: Vec<ColumnSummary> = Vec::with_capacity(granule_count * column_count as usize);
    let mut granules: Vec<GranuleMeta> = Vec::with_capacity(granule_count);
    let mut key_entries: Vec<crate::index::sparse::SparseEntry> = Vec::with_capacity(granule_count);

    for granule in 0..granule_count {
        let first_row = granule * granularity;
        let count = (rows - first_row).min(granularity);
        let data_offset = file.len() as u64;
        let key = row_keys[order[first_row] as usize].clone();
        key_entries.push(crate::index::sparse::SparseEntry {
            key: key.clone(),
            data_offset,
        });
        let mut granule_marks = Vec::with_capacity(column_count as usize);
        let mut granule_summaries = Vec::with_capacity(column_count as usize);

        for ordinal in 0..column_count {
            let column = &request.columns[&ordinal];
            let domain = column.domain;
            let ordered: Vec<LiteralValue> = order[first_row..first_row + count]
                .iter()
                .map(|row| values[&ordinal][*row as usize].clone())
                .collect();

            let encoded = encode_column(domain, &ordered)?;
            if encoded.len() > config.max_block_bytes() {
                return Err(ColumnarError::quota(
                    "max_block_bytes",
                    encoded.len() as u64,
                    config.max_block_bytes() as u64,
                ));
            }
            let mut payload = Vec::with_capacity(8 + encoded.len());
            payload.extend_from_slice(&(count as u32).to_le_bytes());
            payload.extend_from_slice(&0u32.to_le_bytes()); // null_len (W1)
            payload.extend_from_slice(&encoded);

            let block_header = BlockHeader::new(
                Encoding::Plain,
                Codec::None,
                payload.len() as u32,
                &payload,
                BlockFlags::NONE,
            );
            let block_header_bytes = block_header.assemble();
            let offset = file.len() as u64;
            file.extend_from_slice(&block_header_bytes);
            file.extend_from_slice(&payload);
            let block_len = (block_header_bytes.len() + payload.len()) as u32;
            granule_marks.push(Mark {
                column: ordinal,
                offset,
                block_len,
                compressed_len: payload.len() as u32,
                uncompressed_len: payload.len() as u32,
            });
            granule_summaries.push(build_summary(ordinal, domain, &ordered));
        }

        // A composite key is the concatenation of every key column's first row.
        let mut composite = Vec::new();
        for ordinal in &request.key_columns {
            let column = &request.columns[ordinal];
            let value = &values[ordinal][order[first_row] as usize];
            composite.extend_from_slice(&encode_key(column.domain, value).unwrap_or_default());
        }
        granules.push(GranuleMeta {
            granule: granule as u32,
            first_row: first_row as u64,
            rows: count as u32,
            data_offset,
            marks: granule_marks,
            key: composite,
            summaries: granule_summaries,
        });
        marks.extend_from_slice(&granules[granule].marks);
        summaries.extend_from_slice(&granules[granule].summaries);
    }

    let granules_offset = file.len() as u64;
    for granule in &granules {
        file.extend_from_slice(&granule.first_row.to_le_bytes());
        file.extend_from_slice(&granule.rows.to_le_bytes());
    }

    let key_index_offset = file.len() as u64;
    for entry in &key_entries {
        file.extend_from_slice(&(entry.key.len() as u32).to_le_bytes());
        file.extend_from_slice(&entry.key);
        file.extend_from_slice(&entry.data_offset.to_le_bytes());
    }

    let marks_offset = file.len() as u64;
    for mark in &marks {
        file.extend_from_slice(&mark.offset.to_le_bytes());
        file.extend_from_slice(&mark.block_len.to_le_bytes());
        file.extend_from_slice(&mark.compressed_len.to_le_bytes());
        file.extend_from_slice(&mark.uncompressed_len.to_le_bytes());
    }

    let summaries_offset = file.len() as u64;
    for summary in &summaries {
        file.push(u8::from(summary.present));
        let min = summary.min.as_deref().unwrap_or_default();
        let max = summary.max.as_deref().unwrap_or_default();
        file.extend_from_slice(&(min.len() as u32).to_le_bytes());
        file.extend_from_slice(min);
        file.extend_from_slice(&(max.len() as u32).to_le_bytes());
        file.extend_from_slice(max);
    }

    let mut footer = PartFooter {
        part_format_version: crate::part::footer::FORMAT_VERSION,
        table_id: request.table_id,
        column_count,
        granule_count: granule_count as u32,
        index_granularity: request.index_granularity,
        row_count: request.row_count as u64,
        schema_version: request.schema_version,
        flushed_lsn: request.flushed_lsn,
        level: request.level,
        seq: request.seq,
        partition_id: request.partition_id.clone(),
        min_ts: request.min_ts.unwrap_or(i64::MIN),
        max_ts: request.max_ts.unwrap_or(i64::MAX),
        blocks_offset,
        granules_offset,
        key_index_offset,
        marks_offset,
        summaries_offset,
        parts_count: 1,
        footer_crc32: 0,
    };
    footer.seal();
    let footer_bytes = footer.encode();
    file.extend_from_slice(&footer_bytes);
    let footer_crc32 = footer.footer_crc32;

    // Write + fsync + rename + directory fsync.
    let tmp = path.with_extension("part.tmp");
    {
        let mut handle = File::create(&tmp)?;
        handle.write_all(&file)?;
        // S5: the part bytes are in the tmp file but not fsynced; the manifest
        // still lists only the previous parts and recovery reaps the orphan.
        if crate::failpoint::hit(crate::failpoint::site::S5_PART_WRITE) {
            return Err(ColumnarError::Cancelled);
        }
        handle.sync_all()?;
    }
    std::fs::rename(&tmp, path)?;
    if let Some(parent) = path.parent() {
        if let Ok(dir) = File::open(parent) {
            let _ = dir.sync_all();
        }
    }

    let min_key = granules.first().map(|granule| granule.key.clone());
    // The last granule's first key is not the part's upper bound: a single
    // granule holding rows 1..=6 would otherwise advertise max_key = 1 and a
    // `> 2` predicate would prune the whole part.
    let max_key = (rows > 0).then(|| row_keys[order[rows - 1] as usize].clone());

    Ok(PartMeta {
        part_name: request.part_name.clone(),
        table_id: request.table_id,
        partition_id: request.partition_id.clone(),
        level: request.level,
        seq: request.seq,
        rows: request.row_count as u64,
        bytes: file.len() as u64,
        min_key,
        max_key,
        min_ts: request.min_ts,
        max_ts: request.max_ts,
        flushed_lsn: request.flushed_lsn,
        footer_crc32,
        granules,
    })
}

/// Sort row indices by the key tuple. Exposed for the merge path, which merges
/// already-encoded columns and must produce the same order as the writer.
pub fn sort_order(
    key_columns: &[u16],
    columns: &BTreeMap<u16, BlockColumn>,
    row_count: u32,
) -> Result<Vec<u32>, ColumnarError> {
    let mut decoded: BTreeMap<u16, Vec<LiteralValue>> = BTreeMap::new();
    for ordinal in key_columns {
        let column = columns.get(ordinal).ok_or_else(|| {
            ColumnarError::bad_argument("order_by", format!("unknown column {ordinal}"))
        })?;
        decoded.insert(
            *ordinal,
            decode_column(column.domain, &column.plain, row_count as usize)?,
        );
    }
    let mut keys: Vec<Vec<u8>> = Vec::with_capacity(row_count as usize);
    for row in 0..row_count as usize {
        let mut key = Vec::new();
        for ordinal in key_columns {
            let domain = columns[ordinal].domain;
            key.extend_from_slice(
                &encode_key(domain, &decoded[ordinal][row]).ok_or_else(|| {
                    ColumnarError::bad_argument(
                        "order_by",
                        format!("column {ordinal} has no key encoding"),
                    )
                })?,
            );
        }
        keys.push(key);
    }
    let mut order: Vec<u32> = (0..row_count).collect();
    order.sort_by(|left, right| {
        keys[*left as usize]
            .cmp(&keys[*right as usize])
            .then(left.cmp(right))
    });
    Ok(order)
}

/// Re-encode a column in `order`, used by merge to build a new part.
pub fn reorder_column(
    domain: ValueDomain,
    plain: &[u8],
    row_count: u32,
    order: &[u32],
) -> Result<Vec<u8>, ColumnarError> {
    let values = decode_column(domain, plain, row_count as usize)?;
    let ordered: Vec<LiteralValue> = order.iter().map(|row| values[*row as usize].clone()).collect();
    encode_column(domain, &ordered)
}

/// Validate a fixed-width block's payload length without decoding every row.
pub fn expect_payload(
    domain: ValueDomain,
    rows: u32,
) -> Option<usize> {
    crate::plain::fixed_row_width(domain).map(|width| width * rows as usize)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::part::reader::PartReader;
    use std::path::PathBuf;

    const DOMAINS: [ValueDomain; 13] = [
        ValueDomain::Uint8,
        ValueDomain::Uint16,
        ValueDomain::Uint32,
        ValueDomain::Uint64,
        ValueDomain::Int8,
        ValueDomain::Int16,
        ValueDomain::Int32,
        ValueDomain::Int64,
        ValueDomain::Float64,
        ValueDomain::Utf8,
        ValueDomain::FixedString { len: 4 },
        ValueDomain::Date,
        ValueDomain::DateTime,
    ];

    fn rows_for(domain: ValueDomain, rows: u32) -> Vec<LiteralValue> {
        (0..rows)
            .map(|row| match domain {
                ValueDomain::Uint8 => LiteralValue::UInt(row as u64 % 256),
                ValueDomain::Uint16 => LiteralValue::UInt(row as u64),
                ValueDomain::Uint32 => LiteralValue::UInt(row as u64),
                ValueDomain::Uint64 => LiteralValue::UInt(row as u64),
                ValueDomain::Int8 => LiteralValue::Int(row as i64 - 2),
                ValueDomain::Int16 => LiteralValue::Int(row as i64 - 2),
                ValueDomain::Int32 => LiteralValue::Int(row as i64 - 2),
                ValueDomain::Int64 => LiteralValue::Int(row as i64 - 2),
                ValueDomain::Float64 => LiteralValue::Float(row as f64 + 0.5),
                ValueDomain::Utf8 => LiteralValue::String(format!("row-{row}")),
                ValueDomain::FixedString { len } => {
                    let raw = format!("r{row}").into_bytes();
                    let mut value = vec![0u8; len as usize];
                    let width = raw.len().min(len as usize);
                    value[..width].copy_from_slice(&raw[..width]);
                    LiteralValue::FixedString(value)
                }
                ValueDomain::Date => LiteralValue::Date(row as i32),
                ValueDomain::DateTime => LiteralValue::DateTime(row as i64 * 86_400),
                _ => unreachable!(),
            })
            .collect()
    }

    fn request(domain: ValueDomain, rows: u32, granularity: u32) -> PartWriteRequest {
        let key_values: Vec<LiteralValue> = (0..rows).map(|row| LiteralValue::UInt(row as u64)).collect();
        let mut columns = BTreeMap::new();
        columns.insert(
            0,
            BlockColumn {
                column_id: 0,
                domain: ValueDomain::Uint64,
                plain: encode_column(ValueDomain::Uint64, &key_values).unwrap(),
            },
        );
        columns.insert(
            1,
            BlockColumn {
                column_id: 1,
                domain,
                plain: encode_column(domain, &rows_for(domain, rows)).unwrap(),
            },
        );
        PartWriteRequest {
            table_id: Uuid::from_u128(9),
            part_name: "0-1.part".into(),
            partition_id: String::new(),
            level: 0,
            seq: 1,
            schema_version: 1,
            flushed_lsn: 1,
            index_granularity: granularity,
            key_columns: vec![0],
            row_count: rows,
            columns,
            min_ts: None,
            max_ts: None,
        }
    }

    fn temp_path() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("0-1.part");
        (dir, path)
    }

    /// T048: every W1 domain round-trips at `1`, `G-1`, `G`, `G+1` rows.
    #[test]
    fn part_round_trips_every_w1_domain_at_granule_boundaries() {
        const G: u32 = 4;
        for domain in DOMAINS {
            for rows in [1u32, G - 1, G, G + 1] {
                let (_dir, path) = temp_path();
                let request = request(domain, rows, G);
                let meta = write_part(&path, &request).unwrap();
                assert_eq!(meta.rows, rows as u64, "{domain:?} rows={rows}");
                let reader = PartReader::open(&path).unwrap();
                assert_eq!(reader.footer().row_count, rows as u64);
                let domains = [ValueDomain::Uint64, domain];
                let batches = reader.read_all(&domains, None).unwrap();
                let mut decoded = Vec::new();
                for batch in batches {
                    let column = batch
                        .columns
                        .iter()
                        .find(|column| column.ordinal == 1)
                        .unwrap();
                    let values = decode_column(
                        domain,
                        &column.plain,
                        batch.rows as usize,
                    )
                    .unwrap();
                    decoded.extend(values);
                }
                assert_eq!(decoded, rows_for(domain, rows), "{domain:?} rows={rows}");
            }
        }
    }

    /// T048: golden bytes are frozen intentionally; a format change breaks it.
    #[test]
    fn golden_two_granule_part_bytes() {
        let (_dir, path) = temp_path();
        let request = PartWriteRequest {
            table_id: Uuid::from_u128(1),
            part_name: "0-1.part".into(),
            partition_id: String::new(),
            level: 0,
            seq: 1,
            schema_version: 1,
            flushed_lsn: 7,
            index_granularity: 2,
            key_columns: vec![0],
            row_count: 4,
            columns: BTreeMap::from([
                (
                    0,
                    BlockColumn {
                        column_id: 0,
                        domain: ValueDomain::Uint64,
                        plain: encode_column(
                            ValueDomain::Uint64,
                            &[1, 2, 3, 4].map(LiteralValue::UInt),
                        )
                        .unwrap(),
                    },
                ),
                (
                    1,
                    BlockColumn {
                        column_id: 1,
                        domain: ValueDomain::Utf8,
                        plain: encode_column(
                            ValueDomain::Utf8,
                            &["a", "b", "c", "d"].map(|value| LiteralValue::String(value.into())),
                        )
                        .unwrap(),
                    },
                ),
            ]),
            min_ts: None,
            max_ts: None,
        };
        write_part(&path, &request).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        let hex = bytes.iter().map(|byte| format!("{byte:02x}")).collect::<String>();
        assert_eq!(hex, include_str!("../../tests/fixtures/golden_part.hex").trim());
    }

    /// T048: a `Float64` sorting key is refused `36`.
    #[test]
    fn writer_refuses_float64_as_a_sorting_key() {
        let (_dir, path) = temp_path();
        let mut request = request(ValueDomain::Uint64, 2, 2);
        request.columns.insert(
            0,
            BlockColumn {
                column_id: 0,
                domain: ValueDomain::Float64,
                plain: encode_column(
                    ValueDomain::Float64,
                    &[LiteralValue::Float(1.0), LiteralValue::Float(2.0)],
                )
                .unwrap(),
            },
        );
        let error = write_part(&path, &request).unwrap_err();
        assert_eq!(error.code(), 36);
    }

    /// T048: a block above `max_block_bytes` is refused before the part exists.
    #[test]
    fn writer_refuses_a_block_over_max_block_bytes() {
        let (_dir, path) = temp_path();
        let request = request(ValueDomain::Utf8, 4, 4);
        let config = PartWriterConfig::default_with_max_block_bytes(8);
        let error = write_part_with(&path, &request, &config).unwrap_err();
        assert_eq!(error.code(), 241);
        assert!(!path.exists());
    }

    /// T048: `FixedString` is zero-padded and an overlong value is refused.
    #[test]
    fn writer_zero_pads_fixedstring_and_refuses_an_overlong_value() {
        let (dir, path) = temp_path();
        let mut request = request(ValueDomain::FixedString { len: 4 }, 2, 2);
        request.columns.insert(
            1,
            BlockColumn {
                column_id: 1,
                domain: ValueDomain::FixedString { len: 4 },
                plain: encode_column(
                    ValueDomain::FixedString { len: 4 },
                    &[
                        LiteralValue::FixedString(b"a".to_vec()),
                        LiteralValue::FixedString(b"abcd".to_vec()),
                    ],
                )
                .unwrap(),
            },
        );
        write_part(&path, &request).unwrap();
        let reader = PartReader::open(&path).unwrap();
        let batches = reader
            .read_all(&[ValueDomain::Uint64, ValueDomain::FixedString { len: 4 }], None)
            .unwrap();
        let column = &batches[0].columns[1];
        let values = decode_column(
            ValueDomain::FixedString { len: 4 },
            &column.plain,
            batches[0].rows as usize,
        )
        .unwrap();
        assert_eq!(
            values,
            vec![
                LiteralValue::FixedString(b"a\0\0\0".to_vec()),
                LiteralValue::FixedString(b"abcd".to_vec()),
            ]
        );

        // An overlong value is refused by the shared codec the writer uses (36).
        let error = encode_column(
            ValueDomain::FixedString { len: 2 },
            &[LiteralValue::FixedString(b"abc".to_vec())],
        )
        .unwrap_err();
        assert_eq!(error.code(), 36);

        // A raw block whose width disagrees with the row count is a bad
        // argument before any file exists.
        request.columns.insert(
            1,
            BlockColumn {
                column_id: 1,
                domain: ValueDomain::FixedString { len: 2 },
                plain: b"abc".to_vec(),
            },
        );
        let refused = dir.path().join("bad.part");
        let error = write_part(&refused, &request).unwrap_err();
        assert_eq!(error.code(), 36);
        assert!(!refused.exists());
    }

    /// T053: the writer's `PartWriterConfig` has the cipher seam and W1 refuses it.
    #[test]
    fn writer_cipher_seam_is_present_and_refused_in_w1() {
        struct TestCipher;
        impl PartCipher for TestCipher {
            fn algorithm_id(&self) -> u16 {
                1
            }
        }
        let (_dir, path) = temp_path();
        let request = request(ValueDomain::Uint64, 1, 1);
        let config = PartWriterConfig {
            cipher: Some(Arc::new(TestCipher)),
            max_block_bytes: 0,
        };
        let error = write_part_with(&path, &request, &config).unwrap_err();
        assert_eq!(error.code(), 48);
        assert_eq!(
            error.quarantine_reason(),
            None,
            "encryption refusal is not a quarantine"
        );
    }
}
