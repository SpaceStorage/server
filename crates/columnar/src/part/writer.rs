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
use spacestorage_query::codecs::{apply_transforms, CodecChain, CodecKind};
use spacestorage_query::columnar_ir::encode_key;
use spacestorage_query::relational::LiteralValue;
use spacestorage_types::ValueDomain;
use uuid::Uuid;

use crate::error::ColumnarError;
use crate::index::minmax::build_summary;
use crate::part::footer::{PartFooter, PartHeader};
use crate::part::{ColumnSummary, GranuleMeta, Mark, PartMeta};
use crate::plain::{BlockColumn, decode_column, decode_column_data, encode_column, encode_column_data};

/// The encryption seam. W1 refused a configured cipher; W7 (`T219`) seals every
/// block of a table that declares `SETTINGS encrypted = 1`. See
/// [`crate::part::crypto`].
pub use crate::part::crypto::{PartCipher, SharedPartCipher};

/// Writer knobs. `cipher` exists from day one so enabling encryption is a
/// config change, not a format rewrite.
#[derive(Clone, Default)]
pub struct PartWriterConfig {
    pub cipher: Option<SharedPartCipher>,
    /// Largest `SSB1` payload a granule column may produce (default 64 MiB).
    pub max_block_bytes: usize,
    /// Block codec. `None` keeps the W1 `Codec::None` bytes; `T156` selects a
    /// codec for `TTL … RECOMPRESS CODEC`.
    pub codec: Option<Codec>,
}

impl std::fmt::Debug for PartWriterConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PartWriterConfig")
            .field("cipher", &self.cipher.is_some())
            .field("max_block_bytes", &self.max_block_bytes)
            .field("codec", &self.codec)
            .finish()
    }
}

impl PartWriterConfig {
    pub fn default_with_max_block_bytes(max_block_bytes: usize) -> Self {
        Self {
            cipher: None,
            max_block_bytes,
            codec: None,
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
    /// The declared codec chain per column ordinal (`T174`). An empty vector
    /// means every column is `NONE`; otherwise it must have one entry per
    /// ordinal. The writer records the normalized chain in the footer and
    /// applies the transforms before the general-purpose codec.
    pub column_codecs: Vec<Option<String>>,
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
    write_part_with_specs(path, request, config, &[])
}

/// Write one part and, when `skip_specs` is non-empty, build and persist its
/// data-skipping index sidecar (`025` W5 `T199`). The index entries are built
/// from the same sorted granule values the part stores, so a consulted entry
/// always describes the bytes that were written.
pub fn write_part_with_specs(
    path: &Path,
    request: &PartWriteRequest,
    config: &PartWriterConfig,
    skip_specs: &[crate::index::skip::SkipIndexSpec],
) -> Result<PartMeta, ColumnarError> {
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
    if !request.column_codecs.is_empty() && request.column_codecs.len() != column_count as usize {
        return Err(ColumnarError::bad_argument(
            "column_codecs",
            format!(
                "{} codec entries for {column_count} columns",
                request.column_codecs.len()
            ),
        ));
    }

    // Parse and validate every declared chain once.
    let mut chains: BTreeMap<u16, CodecChain> = BTreeMap::new();
    for ordinal in 0..column_count {
        let domain = &request.columns[&ordinal].domain;
        let chain = match request
            .column_codecs
            .get(ordinal as usize)
            .and_then(|codec| codec.as_deref())
        {
            Some(text) => CodecChain::parse(text).map_err(|error| {
                let detail = error.message();
                if error.not_implemented() {
                    ColumnarError::not_implemented("codec", detail)
                } else {
                    ColumnarError::bad_argument("codec", detail)
                }
            })?,
            None => CodecChain::default(),
        };
        chain.validate_for_domain(domain).map_err(|error| {
            let detail = error.message();
            if error.not_implemented() {
                ColumnarError::not_implemented("codec", detail)
            } else {
                ColumnarError::bad_argument("codec", detail)
            }
        })?;
        chains.insert(ordinal, chain);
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
        if let Some(width) = crate::plain::fixed_row_width(column.domain.clone()) {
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
        let decoded = decode_column_data(
            &column.domain,
            &column.plain,
            column.nulls.as_deref(),
            rows,
        )?;
        values.insert(*ordinal, decoded);
    }

    // Key tuples per row, in `ORDER BY` order. A no-sort engine (`Log`,
    // `TinyLog`, `StripeLog`) declares no key: the writer keeps insertion order.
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
            let encoded = encode_key(column.domain.clone(), value).ok_or_else(|| {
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

    let mut header = PartHeader::new(
        request.table_id,
        request.part_name.clone(),
        request.partition_id.clone(),
        request.level,
        request.seq,
        request.schema_version,
    );
    if config.cipher.is_some() {
        // `025` W7 `T219`: every block of an encrypted part carries an AEAD
        // header, so the part itself announces encryption.
        header.flags |= crate::part::footer::FLAG_ENCRYPTED;
    }
    let mut file = header.encode();
    let blocks_offset = file.len() as u64;

    let mut marks: Vec<Mark> = Vec::with_capacity(granule_count * column_count as usize);
    let mut summaries: Vec<ColumnSummary> = Vec::with_capacity(granule_count * column_count as usize);
    let mut granules: Vec<GranuleMeta> = Vec::with_capacity(granule_count);
    let mut key_entries: Vec<crate::index::sparse::SparseEntry> = Vec::with_capacity(granule_count);
    // `025` W5 `T199`: capture the sorted per-granule values of every indexed
    // column so the sidecar is built from exactly the bytes the part stores.
    let spec_columns: std::collections::BTreeSet<u16> =
        skip_specs.iter().map(|spec| spec.column).collect();
    let mut granule_column_values: Vec<BTreeMap<u16, Vec<LiteralValue>>> = if spec_columns.is_empty()
    {
        Vec::new()
    } else {
        vec![BTreeMap::new(); granule_count]
    };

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
            let domain = column.domain.clone();
            let ordered: Vec<LiteralValue> = order[first_row..first_row + count]
                .iter()
                .map(|row| values[&ordinal][*row as usize].clone())
                .collect();
            if spec_columns.contains(&ordinal) {
                granule_column_values[granule].insert(ordinal, ordered.clone());
            }

            let encoded = encode_column_data(&domain, &ordered)?;
            if encoded.plain.len() > config.max_block_bytes() {
                return Err(ColumnarError::quota(
                    "max_block_bytes",
                    encoded.plain.len() as u64,
                    config.max_block_bytes() as u64,
                ));
            }
            let chain = &chains[&ordinal];
            let transformed = apply_transforms(chain, &domain, &encoded.plain, count)
                .map_err(|detail| ColumnarError::bad_argument("codec", detail))?;
            let null_bitmap = encoded.nulls.unwrap_or_default();
            if null_bitmap.len() > u32::MAX as usize {
                return Err(ColumnarError::bad_argument(
                    "null_bitmap",
                    "bitmap length overflow",
                ));
            }
            let mut payload = Vec::with_capacity(8 + null_bitmap.len() + transformed.len());
            payload.extend_from_slice(&(count as u32).to_le_bytes());
            payload.extend_from_slice(&(null_bitmap.len() as u32).to_le_bytes());
            payload.extend_from_slice(&null_bitmap);
            payload.extend_from_slice(&transformed);

            let (chain_codec, chain_level) = chain_block_codec(chain);
            let (codec, level) = match config.codec {
                Some(codec) => (codec, None),
                None => (chain_codec, chain_level),
            };
            let stored = if codec == Codec::None {
                payload.clone()
            } else {
                spacestorage_codec::compress(codec, level, &payload)
                    .map_err(|error| ColumnarError::bad_argument("codec", error.to_string()))?
            };
            let mut block_header = BlockHeader::new(
                Encoding::Plain,
                codec,
                payload.len() as u32,
                &stored,
                BlockFlags::NONE,
            );
            // `025` W7 `T219`: the block payload is sealed *after* compression,
            // and the CRC stays over the pre-encryption bytes, so a wrong key is
            // distinguishable from a corrupt block without any key material.
            let stored = match &config.cipher {
                Some(cipher) => {
                    let (encryption, sealed) = cipher.seal(
                        &stored,
                        request.table_id,
                        &request.part_name,
                        granule as u32,
                        ordinal,
                    )?;
                    block_header = block_header.with_encryption(encryption);
                    block_header.payload_len = sealed.len() as u32;
                    sealed
                }
                None => stored,
            };
            let block_header_bytes = block_header.assemble();
            let offset = file.len() as u64;
            file.extend_from_slice(&block_header_bytes);
            file.extend_from_slice(&stored);
            let block_len = (block_header_bytes.len() + stored.len()) as u32;
            granule_marks.push(Mark {
                column: ordinal,
                offset,
                block_len,
                compressed_len: stored.len() as u32,
                uncompressed_len: payload.len() as u32,
            });
            granule_summaries.push(build_summary(ordinal, domain.clone(), &ordered));
        }

        // A composite key is the concatenation of every key column's first row.
        let mut composite = Vec::new();
        for ordinal in &request.key_columns {
            let column = &request.columns[ordinal];
            let value = &values[ordinal][order[first_row] as usize];
            composite.extend_from_slice(&encode_key(column.domain.clone(), value).unwrap_or_default());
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

    let column_codecs: Vec<Option<String>> = (0..column_count)
        .map(|ordinal| {
            let chain = &chains[&ordinal];
            if chain.is_empty() {
                None
            } else {
                Some(chain.display())
            }
        })
        .collect();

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
        column_codecs,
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

    // `025` W5 `T199`: the part is durable; now persist its index sidecar.
    // A sidecar write failure degrades to "no index data" (the scan falls back
    // to the min/max summary), so it never fails an otherwise durable part.
    if !skip_specs.is_empty() {
        let domains: BTreeMap<u16, ValueDomain> = request
            .columns
            .iter()
            .map(|(ordinal, column)| (*ordinal, column.domain.clone()))
            .collect();
        let entries =
            crate::index::skip::build_part_entries(skip_specs, &domains, &granule_column_values);
        // `025` W7 `T219`: an encrypted table's sidecar is sealed with the same
        // key and part identity, so a min/max or set payload never lands in
        // cleartext next to the encrypted blocks.
        let sealed = match &config.cipher {
            Some(cipher) => crate::index::skip::write_sidecar_with_cipher(
                path,
                &entries,
                Some((cipher.as_ref(), request.table_id)),
            ),
            None => crate::index::skip::write_sidecar(path, &entries),
        };
        if sealed.is_err() {
            crate::index::skip::remove_sidecar(path);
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

/// Map a chain's general-purpose element to the block codec plus its level.
fn chain_block_codec(chain: &CodecChain) -> (Codec, Option<i32>) {
    match chain.compression() {
        Some(element) => match element.codec {
            CodecKind::Lz4 => (Codec::Lz4, None),
            CodecKind::Zstd => (Codec::Zstd, element.level),
            CodecKind::Snappy => (Codec::Snappy, None),
            _ => (Codec::None, None),
        },
        None => (Codec::None, None),
    }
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
            decode_column_data(
                &column.domain,
                &column.plain,
                column.nulls.as_deref(),
                row_count as usize,
            )?,
        );
    }
    let mut keys: Vec<Vec<u8>> = Vec::with_capacity(row_count as usize);
    for row in 0..row_count as usize {
        let mut key = Vec::new();
        for ordinal in key_columns {
            let domain = columns[ordinal].domain.clone();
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
    let values = decode_column(domain.clone(), plain, row_count as usize)?;
    let ordered: Vec<LiteralValue> = order.iter().map(|row| values[*row as usize].clone()).collect();
    encode_column(domain.clone(), &ordered)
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
                nulls: None,
            },
        );
        columns.insert(
            1,
            BlockColumn {
                column_id: 1,
                domain: domain.clone(),
                plain: encode_column(domain.clone(), &rows_for(domain.clone(), rows)).unwrap(),
                nulls: None,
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
            column_codecs: vec![],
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
                let request = request(domain.clone(), rows, G);
                let meta = write_part(&path, &request).unwrap();
                assert_eq!(meta.rows, rows as u64, "{domain:?} rows={rows}");
                let reader = PartReader::open(&path).unwrap();
                assert_eq!(reader.footer().row_count, rows as u64);
                let domains = [ValueDomain::Uint64, domain.clone()];
                let batches = reader.read_all(&domains, None).unwrap();
                let mut decoded = Vec::new();
                for batch in batches {
                    let column = batch
                        .columns
                        .iter()
                        .find(|column| column.ordinal == 1)
                        .unwrap();
                    let values = decode_column(
                        domain.clone(),
                        &column.plain,
                        batch.rows as usize,
                    )
                    .unwrap();
                    decoded.extend(values);
                }
                assert_eq!(decoded, rows_for(domain.clone(), rows), "{domain:?} rows={rows}");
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
                        nulls: None,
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
                        nulls: None,
                    },
                ),
            ]),
            column_codecs: vec![],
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
                nulls: None,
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
                nulls: None,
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
                nulls: None,
            },
        );
        let refused = dir.path().join("bad.part");
        let error = write_part(&refused, &request).unwrap_err();
        assert_eq!(error.code(), 36);
        assert!(!refused.exists());
    }

    /// `025` W7 `T219`: the writer seals the part, a missing cipher refuses at
    /// read, and the wrong key is a named decryption failure with no plaintext.
    #[test]
    fn writer_cipher_seals_the_part_and_a_wrong_key_never_yields_plaintext() {
        use crate::part::crypto::AeadPartCipher;
        let cipher: SharedPartCipher = Arc::new(AeadPartCipher::new([7u8; 32], 1));
        let (_dir, path) = temp_path();
        let request = request(ValueDomain::Utf8, 4, 2);
        let config = PartWriterConfig {
            cipher: Some(Arc::clone(&cipher)),
            max_block_bytes: 0,
            codec: None,
        };
        let meta = write_part_with(&path, &request, &config).unwrap();
        assert_eq!(meta.rows, 4);
        let reader = PartReader::open(&path).unwrap();
        let footer = reader.footer();
        let bytes = std::fs::read(&path).unwrap();
        let blocks = &bytes[footer.blocks_offset as usize..footer.granules_offset as usize];
        assert!(
            blocks.windows(5).all(|window| window != b"row-0"),
            "the sealed block payload must not carry plaintext values"
        );

        let reader = PartReader::open_with_cipher(&path, Some(&cipher)).unwrap();
        assert_ne!(
            reader.header().flags & crate::part::footer::FLAG_ENCRYPTED,
            0,
            "the part announces encryption"
        );
        let domains = [ValueDomain::Uint64, ValueDomain::Utf8];
        assert_eq!(reader.read_all(&domains, None).unwrap().len(), 2);

        // No cipher: the block is refused by name, never returned as plaintext.
        let reader = PartReader::open(&path).unwrap();
        let error = reader.read_all(&domains, None).unwrap_err();
        assert_eq!(error.name(), "decryption_unavailable");

        // Wrong key: authentication fails; still no rows.
        let wrong: SharedPartCipher = Arc::new(AeadPartCipher::new([9u8; 32], 1));
        let reader = PartReader::open_with_cipher(&path, Some(&wrong)).unwrap();
        let error = reader.read_all(&domains, None).unwrap_err();
        assert_eq!(error.name(), "decryption_failed");
    }
}
