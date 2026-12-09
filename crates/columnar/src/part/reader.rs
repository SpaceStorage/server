//! `CLP1` part reader (`contracts/part-format.md` §10, §12.2).
//!
//! [`PartReader::open`] validates the header, footer, granule table, sparse key
//! index, mark bounds and summaries exactly in the documented order; every
//! failure is a named [`ColumnarError::Quarantine`], never a best-effort read.
//! Block framing (`SSB1` magic, encoding, CRC and payload length) is validated
//! lazily, per *projected* mark, so the reader never touches a column the plan
//! did not ask for.
//!
//! Counters are real: `granules_read`, `rows_read` and `bytes_read` move only
//! when a block is actually sliced and decoded. `parts_read` counts opened parts.

use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use spacestorage_codec::block::BASE_HEADER_LEN;
use spacestorage_codec::{BlockHeader, Encoding};
use spacestorage_query::capability::{ColumnBatch, EncodedColumn};
use spacestorage_types::ValueDomain;

use crate::error::{ColumnarError, QuarantineReason};
use crate::index::sparse::{SparseEntry, SparseIndex};
use crate::part::crypto::SharedPartCipher;
use crate::part::footer::{decode_footer, PartFooter, PartHeader};
use crate::part::{ColumnSummary, Mark};
use crate::plain::{decode_column_data, fixed_row_width};

/// Largest `SSB1` payload the reader will allocate for (contract §8, §13).
pub const MAX_BLOCK_BYTES: u64 = 64 * 1024 * 1024;

/// One mark-table entry: offset(8) + block_len(4) + compressed_len(4) +
/// uncompressed_len(4) (`contracts/part-format.md` §8).
pub const MARK_ENTRY_LEN: usize = 8 + 4 + 4 + 4;

/// Counters asserted by the read path (`contracts/part-format.md` §12.2).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PartCounters {
    pub parts_read: u64,
    pub granules_read: u64,
    pub rows_read: u64,
    pub bytes_read: u64,
}

/// One row-range entry from the granule table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GranuleRow {
    pub first_row: u64,
    pub rows: u32,
}

#[derive(Debug, Default)]
struct Counters {
    parts_read: AtomicU64,
    granules_read: AtomicU64,
    rows_read: AtomicU64,
    bytes_read: AtomicU64,
}

impl Counters {
    fn snapshot(&self) -> PartCounters {
        PartCounters {
            parts_read: self.parts_read.load(Ordering::Relaxed),
            granules_read: self.granules_read.load(Ordering::Relaxed),
            rows_read: self.rows_read.load(Ordering::Relaxed),
            bytes_read: self.bytes_read.load(Ordering::Relaxed),
        }
    }

    fn reset(&self) {
        self.parts_read.store(0, Ordering::Relaxed);
        self.granules_read.store(0, Ordering::Relaxed);
        self.rows_read.store(0, Ordering::Relaxed);
        self.bytes_read.store(0, Ordering::Relaxed);
    }
}

/// A validated, immutable part opened for reading.
#[derive(Debug)]
pub struct PartReader {
    label: String,
    header: PartHeader,
    footer: PartFooter,
    bytes: Vec<u8>,
    granules: Vec<GranuleRow>,
    key_index: SparseIndex,
    marks: Vec<Mark>,
    summaries: Vec<ColumnSummary>,
    counters: Counters,
    /// `025` W7 `T219`: the table's cipher, when the part is encrypted. `None`
    /// makes an encrypted block a named refusal, never a cleartext read.
    cipher: Option<SharedPartCipher>,
}

impl PartReader {
    /// Read and validate a part file.
    pub fn open(path: &Path) -> Result<Self, ColumnarError> {
        let bytes = std::fs::read(path)?;
        Self::from_bytes(bytes)
    }

    /// Read a part with the table's cipher. A cleartext part is unaffected; an
    /// encrypted part is decrypted per block.
    pub fn open_with_cipher(
        path: &Path,
        cipher: Option<&SharedPartCipher>,
    ) -> Result<Self, ColumnarError> {
        let bytes = std::fs::read(path)?;
        Self::from_bytes_with_cipher(bytes, cipher)
    }

    /// Validate an in-memory part image (used by recovery and tests).
    pub fn from_bytes(bytes: Vec<u8>) -> Result<Self, ColumnarError> {
        Self::from_bytes_with_cipher(bytes, None)
    }

    /// Validate an in-memory part image, decrypting with `cipher` when needed.
    pub fn from_bytes_with_cipher(
        bytes: Vec<u8>,
        cipher: Option<&SharedPartCipher>,
    ) -> Result<Self, ColumnarError> {
        let header = PartHeader::decode(&bytes)?;
        let label = header.part_name.clone();
        let footer = decode_footer(&bytes, &header, &label)?;

        let granules = parse_granules(&bytes, &footer, &label)?;
        let key_index = parse_key_index(&bytes, &footer, &granules, &label)?;
        let marks = parse_marks(&bytes, &footer, &granules, &key_index, &label)?;
        let summaries = parse_summaries(&bytes, &footer, &label)?;

        let counters = Counters::default();
        counters.parts_read.store(1, Ordering::Relaxed);

        Ok(Self {
            label,
            header,
            footer,
            bytes,
            granules,
            key_index,
            marks,
            summaries,
            counters,
            cipher: cipher.cloned(),
        })
    }

    pub fn header(&self) -> &PartHeader {
        &self.header
    }

    pub fn footer(&self) -> &PartFooter {
        &self.footer
    }

    pub fn label(&self) -> &str {
        &self.label
    }

    pub fn row_count(&self) -> u64 {
        self.footer.row_count
    }

    pub fn granule_count(&self) -> usize {
        self.granules.len()
    }

    pub fn column_count(&self) -> u16 {
        self.footer.column_count
    }

    pub fn granules(&self) -> &[GranuleRow] {
        &self.granules
    }

    pub fn key_index(&self) -> &SparseIndex {
        &self.key_index
    }

    pub fn marks(&self) -> &[Mark] {
        &self.marks
    }

    pub fn summaries(&self) -> &[ColumnSummary] {
        &self.summaries
    }

    pub fn counters(&self) -> PartCounters {
        self.counters.snapshot()
    }

    pub fn reset_counters(&self) {
        self.counters.reset();
    }

    /// The mark for `(granule, column)`, if both are in range.
    pub fn mark(&self, granule: usize, column: u16) -> Option<&Mark> {
        if granule >= self.granules.len() || column >= self.footer.column_count {
            return None;
        }
        self.marks
            .get(granule * self.footer.column_count as usize + column as usize)
    }

    /// The summary for `(granule, column)`.
    pub fn summary(&self, granule: usize, column: u16) -> Option<&ColumnSummary> {
        if granule >= self.granules.len() || column >= self.footer.column_count {
            return None;
        }
        self.summaries
            .get(granule * self.footer.column_count as usize + column as usize)
    }

    /// The codec recorded in one block header. `TTL … RECOMPRESS` uses this to
    /// recognize a part it has already rewritten instead of rewriting forever.
    pub fn mark_codec(&self, granule: usize, column: u16) -> Option<spacestorage_codec::Codec> {
        let mark = self.mark(granule, column)?;
        let end = (mark.offset as usize).checked_add(mark.block_len as usize)?;
        let block = self.bytes.get(mark.offset as usize..end)?;
        let (header, _) = spacestorage_codec::BlockHeader::parse(block).ok()?;
        Some(header.codec)
    }

    /// Decode exactly one granule for the projected ordinals.
    pub fn read_granule(
        &self,
        granule: u32,
        projection: &[u16],
        domains: &[ValueDomain],
    ) -> Result<ColumnBatch, ColumnarError> {
        let index = granule as usize;
        let row = *self.granules.get(index).ok_or_else(|| {
            ColumnarError::bad_argument(
                "granule",
                format!("granule={granule} count={}", self.granules.len()),
            )
        })?;

        let mut columns = Vec::with_capacity(projection.len());
        for ordinal in projection {
            let domain = domains.get(*ordinal as usize).cloned().ok_or_else(|| {
                ColumnarError::bad_argument(
                    "domains",
                    format!("no domain for ordinal {ordinal}"),
                )
            })?;
            let mark = self.mark(index, *ordinal).ok_or_else(|| {
                ColumnarError::bad_argument(
                    "projection",
                    format!("ordinal {ordinal} outside {} columns", self.footer.column_count),
                )
            })?;
            let codec = self.footer.column_codec(*ordinal).map(str::to_string);
            let (plain, nulls) =
                self.decode_block(index, mark, row.rows, domain.clone(), codec.as_deref())?;
            columns.push(EncodedColumn {
                ordinal: *ordinal,
                domain: domain.clone(),
                plain,
                nulls,
            });
        }

        self.counters.granules_read.fetch_add(1, Ordering::Relaxed);
        self.counters
            .rows_read
            .fetch_add(u64::from(row.rows), Ordering::Relaxed);

        Ok(ColumnBatch {
            rows: row.rows,
            columns,
        })
    }

    /// Decode every granule, one [`ColumnBatch`] per granule. `None` projects
    /// every column; a slice projects exactly those ordinals, in order.
    pub fn read_all(
        &self,
        domains: &[ValueDomain],
        projection: Option<&[u16]>,
    ) -> Result<Vec<ColumnBatch>, ColumnarError> {
        let all: Vec<u16> = (0..self.footer.column_count).collect();
        let projection = projection.unwrap_or(&all);
        self.read_granules(0, self.granules.len(), projection, domains)
    }

    /// Decode the half-open granule range `[start, end_exclusive)`.
    pub fn read_granules(
        &self,
        start: usize,
        end_exclusive: usize,
        projection: &[u16],
        domains: &[ValueDomain],
    ) -> Result<Vec<ColumnBatch>, ColumnarError> {
        if start > end_exclusive || end_exclusive > self.granules.len() {
            return Err(ColumnarError::bad_argument(
                "granule_range",
                format!(
                    "start={start} end={end_exclusive} count={}",
                    self.granules.len()
                ),
            ));
        }
        let mut batches = Vec::with_capacity(end_exclusive.saturating_sub(start));
        for granule in start..end_exclusive {
            batches.push(self.read_granule(granule as u32, projection, domains)?);
        }
        Ok(batches)
    }

    // -- internals ---------------------------------------------------------

    fn quarantine(&self, reason: QuarantineReason, detail: impl Into<String>) -> ColumnarError {
        ColumnarError::quarantine(self.label.clone(), reason, detail)
    }

    /// Slice, verify and decode one `SSB1` block.
    fn decode_block(
        &self,
        granule: usize,
        mark: &Mark,
        rows: u32,
        domain: ValueDomain,
        column_codec: Option<&str>,
    ) -> Result<(Vec<u8>, Option<Vec<u8>>), ColumnarError> {
        let file_len = self.bytes.len() as u64;
        let end = mark.offset.checked_add(u64::from(mark.block_len)).ok_or_else(|| {
            self.quarantine(QuarantineReason::BadOffsets, "mark offset overflow")
        })?;
        if end > file_len || mark.offset < self.footer.blocks_offset {
            return Err(self.quarantine(
                QuarantineReason::BadOffsets,
                format!(
                    "mark offset={} len={} file_len={file_len} blocks_offset={}",
                    mark.offset, mark.block_len, self.footer.blocks_offset
                ),
            ));
        }
        if u64::from(mark.uncompressed_len) > MAX_BLOCK_BYTES {
            return Err(self.quarantine(
                QuarantineReason::BadLength,
                format!("uncompressed_len={} max={MAX_BLOCK_BYTES}", mark.uncompressed_len),
            ));
        }

        let block = &self.bytes[mark.offset as usize..end as usize];
        let (header, header_len) = BlockHeader::parse(block).map_err(|error| {
            map_codec_error(&self.label, &error)
        })?;
        let part_encrypted =
            self.header.flags & crate::part::footer::FLAG_ENCRYPTED != 0;
        if part_encrypted != header.is_encrypted() {
            // `contracts/part-format.md` §11: a mixed part is invalid. Reading
            // the cleartext blocks of a "partially encrypted" file would let a
            // writer silently drop the seal.
            return Err(self.quarantine(
                QuarantineReason::UnknownEncoding,
                format!(
                    "part encrypted={part_encrypted} but block at {} encrypted={}",
                    mark.offset,
                    header.is_encrypted()
                ),
            ));
        }
        if header.encoding != Encoding::Plain {
            return Err(self.quarantine(
                QuarantineReason::UnknownEncoding,
                format!(
                    "encoding_id={} is not readable in W1",
                    header.encoding.id()
                ),
            ));
        }
        if header.payload_len != mark.compressed_len {
            return Err(self.quarantine(
                QuarantineReason::BadLength,
                format!(
                    "header payload_len={} mark compressed_len={}",
                    header.payload_len, mark.compressed_len
                ),
            ));
        }
        let payload_start = header_len;
        let payload_end = payload_start
            .checked_add(header.payload_len as usize)
            .ok_or_else(|| self.quarantine(QuarantineReason::BadLength, "payload overflow"))?;
        if payload_end > block.len() {
            return Err(self.quarantine(
                QuarantineReason::BadLength,
                format!(
                    "payload_end={payload_end} block_len={}",
                    block.len()
                ),
            ));
        }
        let stored_payload = &block[payload_start..payload_end];
        // `025` W7 `T219`: a sealed block is decrypted before the CRC is
        // checked, because the CRC is over the pre-encryption bytes. No cipher
        // and a wrong key are named refusals; neither ever yields plaintext.
        let decrypted: Option<Vec<u8>>;
        let payload: &[u8] = if header.is_encrypted() {
            let Some(cipher) = &self.cipher else {
                return Err(ColumnarError::refused(
                    1000,
                    "decryption_unavailable",
                    format!(
                        "part={} granule={granule} column={} is encrypted and this engine has no key",
                        self.label, mark.column
                    ),
                ));
            };
            let Some(encryption) = header.encryption else {
                return Err(self.quarantine(
                    QuarantineReason::UnknownEncoding,
                    format!(
                        "block at {} is flagged encrypted but carries no AEAD header",
                        mark.offset
                    ),
                ));
            };
            decrypted = Some(cipher.open(
                &encryption,
                stored_payload,
                self.footer.table_id,
                &self.label,
                granule as u32,
                mark.column,
            )?);
            decrypted.as_deref().unwrap_or_default()
        } else {
            stored_payload
        };
        if crc32fast::hash(payload) != header.crc32 {
            return Err(self.quarantine(
                QuarantineReason::BadCrc,
                format!(
                    "block at {} crc32={} expected={}",
                    mark.offset,
                    crc32fast::hash(payload),
                    header.crc32
                ),
            ));
        }

        // `Codec::None` is the only codec W1 writes; `decompress` still checks
        // the declared length for a forward block that used compression.
        let uncompressed = if header.codec == spacestorage_codec::Codec::None {
            if header.uncompressed_len as usize != payload.len() {
                return Err(self.quarantine(
                    QuarantineReason::BadLength,
                    format!(
                        "uncompressed_len={} payload={}",
                        header.uncompressed_len,
                        payload.len()
                    ),
                ));
            }
            payload.to_vec()
        } else {
            spacestorage_codec::decompress(
                header.codec,
                payload,
                header.uncompressed_len as usize,
            )
            .map_err(|error| map_codec_error(&self.label, &error))?
        };

        if uncompressed.len() < 8 {
            return Err(self.quarantine(
                QuarantineReason::BadLength,
                format!("block payload={} < 8", uncompressed.len()),
            ));
        }
        let block_rows = u32::from_le_bytes(uncompressed[0..4].try_into().unwrap());
        let null_len = u32::from_le_bytes(uncompressed[4..8].try_into().unwrap()) as usize;
        if block_rows != rows {
            return Err(self.quarantine(
                QuarantineReason::BadRows,
                format!("block row_count={block_rows} granule rows={rows}"),
            ));
        }
        let bitmap_end = 8usize.checked_add(null_len).ok_or_else(|| {
            self.quarantine(QuarantineReason::BadLength, "null bitmap overflow")
        })?;
        if bitmap_end > uncompressed.len() {
            return Err(self.quarantine(
                QuarantineReason::BadLength,
                format!("null_len={null_len} payload={}", uncompressed.len()),
            ));
        }
        if null_len != 0 && null_len != rows as usize {
            return Err(self.quarantine(
                QuarantineReason::BadLength,
                format!("null_len={null_len} rows={rows}; bitmap is one byte per row"),
            ));
        }
        if null_len != 0 && !domain.is_nullable() {
            return Err(self.quarantine(
                QuarantineReason::BadLength,
                format!(
                    "null_len={null_len} on non-nullable domain={}",
                    domain.report_name()
                ),
            ));
        }
        let nulls = (null_len != 0).then(|| uncompressed[8..bitmap_end].to_vec());
        let encoded = &uncompressed[bitmap_end..];
        let encoded = match column_codec {
            Some(text) => {
                let chain =
                    spacestorage_query::codecs::CodecChain::parse(text).map_err(|error| {
                        self.quarantine(
                            QuarantineReason::BadLength,
                            format!("recorded codec {:?}: {}", text, error.message()),
                        )
                    })?;
                spacestorage_query::codecs::revert_transforms(
                    &chain,
                    &domain,
                    encoded,
                    rows as usize,
                )
                .map_err(|detail| self.quarantine(QuarantineReason::BadLength, detail))?
            }
            None => encoded.to_vec(),
        };

        // A payload whose length disagrees with the domain/row count is a format
        // error, never a truncated read (contract §4.1).
        if let Some(width) = fixed_row_width(domain.clone()) {
            let expected = width * rows as usize;
            if encoded.len() != expected {
                return Err(self.quarantine(
                    QuarantineReason::BadLength,
                    format!(
                        "domain={} rows={rows} expected={expected} got={}",
                        domain.clone().report_name(),
                        encoded.len()
                    ),
                ));
            }
        }
        decode_column_data(&domain, &encoded, nulls.as_deref(), rows as usize)
            .map_err(|error| self.quarantine(QuarantineReason::BadLength, error.to_string()))?;

        self.counters
            .bytes_read
            .fetch_add(u64::from(mark.block_len), Ordering::Relaxed);
        Ok((encoded, nulls))
    }
}

fn map_codec_error(label: &str, error: &spacestorage_codec::CodecError) -> ColumnarError {
    use spacestorage_codec::CodecError;
    let detail = error.to_string();
    let reason = match error {
        CodecError::BadMagic { .. } => QuarantineReason::BadMagic,
        CodecError::UnknownEncodingId { .. } | CodecError::UnknownCodecId { .. } => {
            QuarantineReason::UnknownEncoding
        }
        CodecError::UnsupportedFormatVersion { .. } => QuarantineReason::BadVersion,
        CodecError::LevelOutOfRange { .. }
        | CodecError::EncodingNotApplicable { .. }
        | CodecError::Corrupt { .. }
        | CodecError::Truncated { .. }
        | CodecError::CodecFailure { .. }
        | CodecError::LengthMismatch { .. } => QuarantineReason::BadLength,
    };
    ColumnarError::quarantine(label, reason, detail)
}

// -- section parsing --------------------------------------------------------

fn take<'a>(
    bytes: &'a [u8],
    cursor: &mut usize,
    len: usize,
    label: &str,
    what: &str,
) -> Result<&'a [u8], ColumnarError> {
    let end = cursor
        .checked_add(len)
        .ok_or_else(|| ColumnarError::quarantine(label, QuarantineReason::BadLength, "offset overflow"))?;
    if end > bytes.len() {
        return Err(ColumnarError::quarantine(
            label,
            QuarantineReason::BadLength,
            format!("{what}: short read at {cursor}: need {len}, have {}", bytes.len()),
        ));
    }
    let out = &bytes[*cursor..end];
    *cursor = end;
    Ok(out)
}

fn u32_at<'a>(bytes: &'a [u8], cursor: &mut usize, label: &str, what: &str) -> Result<u32, ColumnarError> {
    Ok(u32::from_le_bytes(
        take(bytes, cursor, 4, label, what)?.try_into().unwrap(),
    ))
}

fn u64_at<'a>(bytes: &'a [u8], cursor: &mut usize, label: &str, what: &str) -> Result<u64, ColumnarError> {
    Ok(u64::from_le_bytes(
        take(bytes, cursor, 8, label, what)?.try_into().unwrap(),
    ))
}

fn section<'a>(
    bytes: &'a [u8],
    start: u64,
    end: u64,
    label: &str,
    what: &str,
) -> Result<&'a [u8], ColumnarError> {
    let start = usize::try_from(start).map_err(|_| {
        ColumnarError::quarantine(label, QuarantineReason::BadOffsets, format!("{what} start"))
    })?;
    let end = usize::try_from(end).map_err(|_| {
        ColumnarError::quarantine(label, QuarantineReason::BadOffsets, format!("{what} end"))
    })?;
    if start > end || end > bytes.len() {
        return Err(ColumnarError::quarantine(
            label,
            QuarantineReason::BadOffsets,
            format!("{what}: start={start} end={end} file_len={}", bytes.len()),
        ));
    }
    Ok(&bytes[start..end])
}

fn parse_granules(
    bytes: &[u8],
    footer: &PartFooter,
    label: &str,
) -> Result<Vec<GranuleRow>, ColumnarError> {
    let count = footer.granule_count as usize;
    let expected = count.checked_mul(12).ok_or_else(|| {
        ColumnarError::quarantine(label, QuarantineReason::BadRows, "granule table overflow")
    })?;
    let data = section(
        bytes,
        footer.granules_offset,
        footer.key_index_offset,
        label,
        "granule_table",
    )?;
    if data.len() != expected {
        return Err(ColumnarError::quarantine(
            label,
            QuarantineReason::BadLength,
            format!("granule_table len={} expected={expected}", data.len()),
        ));
    }

    let mut cursor = 0usize;
    let mut out = Vec::with_capacity(count);
    let mut next_row = 0u64;
    for granule in 0..count {
        let first_row = u64_at(data, &mut cursor, label, "granule.first_row")?;
        let rows = u32_at(data, &mut cursor, label, "granule.rows")?;
        if first_row != next_row {
            return Err(ColumnarError::quarantine(
                label,
                QuarantineReason::BadRows,
                format!(
                    "granule {granule} first_row={first_row} expected={next_row}"
                ),
            ));
        }
        if rows == 0 || rows > footer.index_granularity {
            return Err(ColumnarError::quarantine(
                label,
                QuarantineReason::BadRows,
                format!(
                    "granule {granule} rows={rows} granularity={}",
                    footer.index_granularity
                ),
            ));
        }
        next_row = next_row.checked_add(u64::from(rows)).ok_or_else(|| {
            ColumnarError::quarantine(label, QuarantineReason::BadRows, "row count overflow")
        })?;
        out.push(GranuleRow { first_row, rows });
    }
    if next_row != footer.row_count {
        return Err(ColumnarError::quarantine(
            label,
            QuarantineReason::BadRows,
            format!("granule rows sum={next_row} row_count={}", footer.row_count),
        ));
    }
    Ok(out)
}

fn parse_key_index(
    bytes: &[u8],
    footer: &PartFooter,
    granules: &[GranuleRow],
    label: &str,
) -> Result<SparseIndex, ColumnarError> {
    let data = section(
        bytes,
        footer.key_index_offset,
        footer.marks_offset,
        label,
        "key_index",
    )?;
    let mut cursor = 0usize;
    let mut entries = Vec::with_capacity(granules.len());
    for _ in granules {
        let key_len = u32_at(data, &mut cursor, label, "key_index.key_len")? as usize;
        let key = take(data, &mut cursor, key_len, label, "key_index.key")?.to_vec();
        let data_offset = u64_at(data, &mut cursor, label, "key_index.data_offset")?;
        entries.push(SparseEntry { key, data_offset });
    }
    if cursor != data.len() {
        return Err(ColumnarError::quarantine(
            label,
            QuarantineReason::BadLength,
            format!("key_index consumed={cursor} len={}", data.len()),
        ));
    }
    SparseIndex::new(entries).map_err(|error| {
        ColumnarError::quarantine(label, QuarantineReason::BadOffsets, error.to_string())
    })
}

fn parse_marks(
    bytes: &[u8],
    footer: &PartFooter,
    granules: &[GranuleRow],
    key_index: &SparseIndex,
    label: &str,
) -> Result<Vec<Mark>, ColumnarError> {
    let columns = footer.column_count as usize;
    let count = granules.len().checked_mul(columns).ok_or_else(|| {
        ColumnarError::quarantine(label, QuarantineReason::BadRows, "mark count overflow")
    })?;
    let expected = count.checked_mul(MARK_ENTRY_LEN).ok_or_else(|| {
        ColumnarError::quarantine(label, QuarantineReason::BadRows, "mark bytes overflow")
    })?;
    let data = section(
        bytes,
        footer.marks_offset,
        footer.summaries_offset,
        label,
        "mark_table",
    )?;
    if data.len() != expected {
        return Err(ColumnarError::quarantine(
            label,
            QuarantineReason::BadLength,
            format!("mark_table len={} expected={expected}", data.len()),
        ));
    }

    let mut cursor = 0usize;
    let mut marks = Vec::with_capacity(count);
    let mut previous_offset = 0u64;
    for entry in 0..count {
        let offset = u64_at(data, &mut cursor, label, "mark.offset")?;
        let block_len = u32_at(data, &mut cursor, label, "mark.block_len")?;
        let compressed_len = u32_at(data, &mut cursor, label, "mark.compressed_len")?;
        let uncompressed_len = u32_at(data, &mut cursor, label, "mark.uncompressed_len")?;

        let end = offset.checked_add(u64::from(block_len)).ok_or_else(|| {
            ColumnarError::quarantine(label, QuarantineReason::BadOffsets, "mark end overflow")
        })?;
        if offset < footer.blocks_offset
            || end > footer.summaries_offset
            || end > bytes.len() as u64
            || (entry > 0 && offset < previous_offset)
            || block_len < BASE_HEADER_LEN as u32
            || compressed_len > block_len
            || u64::from(uncompressed_len) > MAX_BLOCK_BYTES
        {
            return Err(ColumnarError::quarantine(
                label,
                QuarantineReason::BadOffsets,
                format!(
                    "mark {entry}: offset={offset} block_len={block_len} compressed={compressed_len} uncompressed={uncompressed_len} blocks_offset={} summaries_offset={}",
                    footer.blocks_offset, footer.summaries_offset
                ),
            ));
        }
        previous_offset = offset;
        marks.push(Mark {
            column: (entry % columns) as u16,
            offset,
            block_len,
            compressed_len,
            uncompressed_len,
        });
    }

    // The key index's `data_offset` must equal granule g's column-0 mark.
    for (granule, _) in granules.iter().enumerate() {
        let mark = &marks[granule * columns];
        let key_offset = key_index.entries()[granule].data_offset;
        if key_offset != mark.offset {
            return Err(ColumnarError::quarantine(
                label,
                QuarantineReason::BadOffsets,
                format!(
                    "key index granule {granule} offset={key_offset} mark={}",
                    mark.offset
                ),
            ));
        }
    }

    Ok(marks)
}

fn parse_summaries(
    bytes: &[u8],
    footer: &PartFooter,
    label: &str,
) -> Result<Vec<ColumnSummary>, ColumnarError> {
    let columns = footer.column_count as usize;
    let count = (footer.granule_count as usize).checked_mul(columns).ok_or_else(|| {
        ColumnarError::quarantine(label, QuarantineReason::BadRows, "summary count overflow")
    })?;
    if footer.summaries_offset > bytes.len() as u64 {
        return Err(ColumnarError::quarantine(
            label,
            QuarantineReason::BadOffsets,
            format!("summaries_offset={}", footer.summaries_offset),
        ));
    }
    let end = footer_start(bytes, label)?;
    if footer.summaries_offset as usize > end {
        return Err(ColumnarError::quarantine(
            label,
            QuarantineReason::BadOffsets,
            format!(
                "summaries_offset={} footer_start={end}",
                footer.summaries_offset
            ),
        ));
    }
    let data = &bytes[footer.summaries_offset as usize..end];

    let mut cursor = 0usize;
    let mut summaries = Vec::with_capacity(count);
    for entry in 0..count {
        let present = take(data, &mut cursor, 1, label, "summary.present")?[0];
        if present > 1 {
            return Err(ColumnarError::quarantine(
                label,
                QuarantineReason::BadLength,
                format!("summary {entry} present={present}"),
            ));
        }
        let min_len = u32_at(data, &mut cursor, label, "summary.min_len")? as usize;
        let min = take(data, &mut cursor, min_len, label, "summary.min")?.to_vec();
        let max_len = u32_at(data, &mut cursor, label, "summary.max_len")? as usize;
        let max = take(data, &mut cursor, max_len, label, "summary.max")?.to_vec();
        if present == 0 && (min_len != 0 || max_len != 0) {
            return Err(ColumnarError::quarantine(
                label,
                QuarantineReason::BadLength,
                format!("summary {entry} absent but carries bytes"),
            ));
        }
        summaries.push(ColumnSummary {
            column: (entry % columns) as u16,
            min: (present == 1).then_some(min),
            max: (present == 1).then_some(max),
            present: present == 1,
        });
    }
    if cursor != data.len() {
        return Err(ColumnarError::quarantine(
            label,
            QuarantineReason::BadLength,
            format!("summaries consumed={cursor} len={}", data.len()),
        ));
    }
    Ok(summaries)
}

fn footer_start(bytes: &[u8], label: &str) -> Result<usize, ColumnarError> {
    if bytes.len() < 4 {
        return Err(ColumnarError::quarantine(
            label,
            QuarantineReason::BadLength,
            "file shorter than footer length",
        ));
    }
    let footer_len =
        u32::from_le_bytes(bytes[bytes.len() - 4..].try_into().unwrap()) as usize;
    if footer_len < 8 || footer_len > bytes.len() {
        return Err(ColumnarError::quarantine(
            label,
            QuarantineReason::BadLength,
            format!("footer_len={footer_len} file_len={}", bytes.len()),
        ));
    }
    Ok(bytes.len() - footer_len)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::part::writer::{write_part, PartWriteRequest};
    use crate::plain::encode_column;
    use spacestorage_query::relational::LiteralValue;
    use std::collections::BTreeMap;
    use uuid::Uuid;

    fn request() -> PartWriteRequest {
        let ids: Vec<LiteralValue> = (0..6).map(|row| LiteralValue::UInt(row)).collect();
        let names: Vec<LiteralValue> = (0..6)
            .map(|row| LiteralValue::String(format!("name-{row}")))
            .collect();
        PartWriteRequest {
            table_id: Uuid::from_u128(11),
            part_name: "0-1.part".into(),
            partition_id: String::new(),
            level: 0,
            seq: 1,
            schema_version: 1,
            flushed_lsn: 6,
            index_granularity: 2,
            key_columns: vec![0],
            row_count: 6,
            columns: BTreeMap::from([
                (
                    0,
                    crate::plain::BlockColumn {
                        column_id: 0,
                        domain: ValueDomain::Uint64,
                        plain: encode_column(ValueDomain::Uint64, &ids).unwrap(),
                        nulls: None,
                    },
                ),
                (
                    1,
                    crate::plain::BlockColumn {
                        column_id: 1,
                        domain: ValueDomain::Utf8,
                        plain: encode_column(ValueDomain::Utf8, &names).unwrap(),
                        nulls: None,
                    },
                ),
            ]),
            column_codecs: vec![],
            min_ts: None,
            max_ts: None,
        }
    }

    fn write(dir: &tempfile::TempDir) -> std::path::PathBuf {
        let path = dir.path().join("0-1.part");
        write_part(&path, &request()).unwrap();
        path
    }

    /// T049: only the projected column is sliced, and counters are real.
    #[test]
    fn reader_decodes_only_projected_columns_and_reports_counters() {
        let dir = tempfile::tempdir().unwrap();
        let path = write(&dir);
        let reader = PartReader::open(&path).unwrap();
        assert_eq!(reader.granule_count(), 3);
        assert_eq!(reader.row_count(), 6);

        let domains = [ValueDomain::Uint64, ValueDomain::Utf8];
        let batches = reader
            .read_all(&domains, Some(&[1]))
            .unwrap();
        assert_eq!(batches.len(), 3);
        assert!(batches.iter().all(|batch| batch.columns.len() == 1));
        assert_eq!(batches[0].columns[0].ordinal, 1);
        assert_eq!(batches[0].rows, 2);

        let counters = reader.counters();
        assert_eq!(counters.parts_read, 1);
        assert_eq!(counters.granules_read, 3);
        assert_eq!(counters.rows_read, 6);
        // Column 1 is smaller than column 0's full read plus the sections.
        assert!(counters.bytes_read > 0);
        assert!(counters.bytes_read < std::fs::metadata(&path).unwrap().len());

        // Reading only column 0 is a different byte count, proving the count is
        // per decoded mark rather than the whole file.
        reader.reset_counters();
        reader.read_all(&domains, Some(&[0])).unwrap();
        assert_ne!(reader.counters().bytes_read, counters.bytes_read);
    }

    /// T049: flipping a payload byte is a named CRC quarantine, not partial rows.
    #[test]
    fn corrupt_block_crc_quarantines_the_part_with_a_reason() {
        let dir = tempfile::tempdir().unwrap();
        let path = write(&dir);
        let reader = PartReader::open(&path).unwrap();
        let mark = reader.mark(0, 0).unwrap().clone();
        let mut bytes = std::fs::read(&path).unwrap();
        // Flip a payload byte, leaving the header CRC untouched.
        let at = (mark.offset as usize) + BASE_HEADER_LEN;
        bytes[at] ^= 0xff;
        let corrupted = dir.path().join("corrupt.part");
        std::fs::write(&corrupted, &bytes).unwrap();

        let reader = PartReader::from_bytes(bytes).unwrap();
        let error = reader
            .read_all(&[ValueDomain::Uint64, ValueDomain::Utf8], None)
            .unwrap_err();
        assert_eq!(
            error.quarantine_reason(),
            Some(QuarantineReason::BadCrc),
            "{error}"
        );
    }

    /// T049: an unknown encoding id is quarantined, never served partially.
    #[test]
    fn unknown_encoding_id_is_quarantined_never_partially_served() {
        let dir = tempfile::tempdir().unwrap();
        let path = write(&dir);
        let reader = PartReader::open(&path).unwrap();
        let mark = reader.mark(0, 0).unwrap().clone();
        let mut bytes = std::fs::read(&path).unwrap();
        let encoding_at = (mark.offset as usize) + 6;
        bytes[encoding_at..encoding_at + 2].copy_from_slice(&999u16.to_le_bytes());

        let reader = PartReader::from_bytes(bytes).unwrap();
        let error = reader
            .read_all(&[ValueDomain::Uint64, ValueDomain::Utf8], None)
            .unwrap_err();
        assert_eq!(
            error.quarantine_reason(),
            Some(QuarantineReason::UnknownEncoding),
            "{error}"
        );
    }

    /// T049: a mark beyond the file is refused at open, before allocation.
    #[test]
    fn mark_offset_and_length_beyond_the_file_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = write(&dir);
        let reader = PartReader::open(&path).unwrap();
        let first_mark = reader.mark(0, 0).unwrap().clone();
        let mut bytes = std::fs::read(&path).unwrap();
        let at = reader.footer().marks_offset as usize;
        // First mark is (granule 0, column 0): offset u64, block_len u32.
        bytes[at..at + 8].copy_from_slice(&(u64::MAX - 16).to_le_bytes());
        assert!(first_mark.offset < u64::MAX - 16);

        let error = PartReader::from_bytes(bytes).unwrap_err();
        assert_eq!(
            error.quarantine_reason(),
            Some(QuarantineReason::BadOffsets),
            "{error}"
        );
    }
}
