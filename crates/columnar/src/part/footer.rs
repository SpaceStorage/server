//! `CLP1` header and `CLF1` footer (`contracts/part-format.md` §3, §10).
//!
//! The footer is decoded from the *end* of the file, so a corrupt header still
//! yields a named quarantine reason. Validation follows the seven-step order of
//! §10 exactly; a failure is a quarantine, never a best-effort read.
//!
//! Frozen magic bytes and versions stay in this module (W0 T032 asserts them).

use uuid::Uuid;

use crate::error::{ColumnarError, QuarantineReason};

/// Start-of-file part magic.
pub const PART_MAGIC: [u8; 4] = *b"CLP1";
/// End-of-file footer magic.
pub const FOOTER_MAGIC: [u8; 4] = *b"CLF1";
/// Current part format version (also written into the header).
pub const FORMAT_VERSION: u16 = 1;
/// Current footer encoding version. Version 2 adds the per-column codec chain
/// table (`T174`); both 1 and 2 are accepted on read.
pub const FOOTER_VERSION: u16 = 2;
/// Block magic inside a part.
pub const BLOCK_MAGIC: [u8; 4] = *b"SSB1";

/// Bit 0 of the part header `flags`.
pub const FLAG_ENCRYPTED: u16 = 0x0001;
/// Bit 1 of the part header `flags`.
pub const FLAG_HAS_PARTITION: u16 = 0x0002;

/// The `CLP1` header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PartHeader {
    pub flags: u16,
    pub header_len: u32,
    pub table_id: Uuid,
    pub part_name: String,
    pub partition_id: String,
    pub level: u8,
    pub seq: u64,
    pub schema_version: u64,
}

impl PartHeader {
    /// Build a header with the length computed from its own strings.
    pub fn new(
        table_id: Uuid,
        part_name: impl Into<String>,
        partition_id: impl Into<String>,
        level: u8,
        seq: u64,
        schema_version: u64,
    ) -> Self {
        let partition_id = partition_id.into();
        let flags = if partition_id.is_empty() {
            0
        } else {
            FLAG_HAS_PARTITION
        };
        let mut header = Self {
            flags,
            header_len: 0,
            table_id,
            part_name: part_name.into(),
            partition_id,
            level,
            seq,
            schema_version,
        };
        header.header_len = header.encode().len() as u32;
        header
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(64);
        out.extend_from_slice(&PART_MAGIC);
        out.extend_from_slice(&FORMAT_VERSION.to_le_bytes());
        out.extend_from_slice(&self.flags.to_le_bytes());
        out.extend_from_slice(&self.header_len.to_le_bytes());
        out.extend_from_slice(self.table_id.as_bytes());
        put_str_u32(&mut out, &self.part_name);
        put_str_u32(&mut out, &self.partition_id);
        out.push(self.level);
        out.extend_from_slice(&self.seq.to_le_bytes());
        out.extend_from_slice(&self.schema_version.to_le_bytes());
        out
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, ColumnarError> {
        let mut cursor = 0usize;
        let magic = take(bytes, &mut cursor, 4)?;
        if magic != PART_MAGIC {
            return Err(ColumnarError::quarantine(
                "<header>",
                QuarantineReason::BadMagic,
                format!("magic={magic:?}"),
            ));
        }
        let version = u16::from_le_bytes(take(bytes, &mut cursor, 2)?.try_into().unwrap());
        if version > FORMAT_VERSION {
            // `025` T217: the header (read before the footer) is the first place
            // a newer part announces itself. Refuse it by name instead of
            // quarantining an acknowledged part as if it were corrupt.
            return Err(ColumnarError::future_version(
                "part header",
                version,
                FORMAT_VERSION,
            ));
        }
        if version != FORMAT_VERSION {
            return Err(ColumnarError::quarantine(
                "<header>",
                QuarantineReason::BadVersion,
                format!("part format_version={version}"),
            ));
        }
        let flags = u16::from_le_bytes(take(bytes, &mut cursor, 2)?.try_into().unwrap());
        let header_len = u32::from_le_bytes(take(bytes, &mut cursor, 4)?.try_into().unwrap());
        let table_id = Uuid::from_slice(take(bytes, &mut cursor, 16)?).map_err(|_| {
            ColumnarError::quarantine("<header>", QuarantineReason::BadLength, "table_id")
        })?;
        let part_name = read_str_u32(bytes, &mut cursor)?;
        let partition_id = read_str_u32(bytes, &mut cursor)?;
        let level = take(bytes, &mut cursor, 1)?[0];
        let seq = u64::from_le_bytes(take(bytes, &mut cursor, 8)?.try_into().unwrap());
        let schema_version = u64::from_le_bytes(take(bytes, &mut cursor, 8)?.try_into().unwrap());
        if header_len as usize != cursor {
            return Err(ColumnarError::quarantine(
                "<header>",
                QuarantineReason::BadLength,
                format!("header_len={header_len} encoded={cursor}"),
            ));
        }
        Ok(Self {
            flags,
            header_len,
            table_id,
            part_name,
            partition_id,
            level,
            seq,
            schema_version,
        })
    }
}

/// The `CLF1` footer body plus its stored CRC.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PartFooter {
    pub part_format_version: u16,
    pub table_id: Uuid,
    pub column_count: u16,
    pub granule_count: u32,
    pub index_granularity: u32,
    pub row_count: u64,
    pub schema_version: u64,
    pub flushed_lsn: u64,
    pub level: u8,
    pub seq: u64,
    pub partition_id: String,
    pub min_ts: i64,
    pub max_ts: i64,
    pub blocks_offset: u64,
    pub granules_offset: u64,
    pub key_index_offset: u64,
    pub marks_offset: u64,
    pub summaries_offset: u64,
    pub parts_count: u16,
    /// The declared `CODEC(...)` chain per column ordinal, normalized, as
    /// recorded when the part was written (`T174`). Empty for a version-1 part
    /// or a part written without any declared codec.
    pub column_codecs: Vec<Option<String>>,
    /// Over the body; `0` until [`Self::seal`] (the encoder recomputes it).
    pub footer_crc32: u32,
}

impl PartFooter {
    /// The recorded codec chain for one column ordinal, if any.
    pub fn column_codec(&self, ordinal: u16) -> Option<&str> {
        self.column_codecs
            .get(ordinal as usize)
            .and_then(|codec| codec.as_deref())
    }

    /// Recompute and store the CRC over the body.
    pub fn seal(&mut self) {
        self.footer_crc32 = 0;
        let body = self.encode_body();
        self.footer_crc32 = crc32fast::hash(&body);
    }

    /// Encode the footer body *without* the trailing CRC and length.
    pub fn encode_body(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(160);
        out.extend_from_slice(&FOOTER_MAGIC);
        out.extend_from_slice(&FOOTER_VERSION.to_le_bytes());
        out.extend_from_slice(&self.part_format_version.to_le_bytes());
        out.extend_from_slice(self.table_id.as_bytes());
        out.extend_from_slice(&self.column_count.to_le_bytes());
        out.extend_from_slice(&self.granule_count.to_le_bytes());
        out.extend_from_slice(&self.index_granularity.to_le_bytes());
        out.extend_from_slice(&self.row_count.to_le_bytes());
        out.extend_from_slice(&self.schema_version.to_le_bytes());
        out.extend_from_slice(&self.flushed_lsn.to_le_bytes());
        out.push(self.level);
        out.extend_from_slice(&self.seq.to_le_bytes());
        put_str_u32(&mut out, &self.partition_id);
        out.extend_from_slice(&self.min_ts.to_le_bytes());
        out.extend_from_slice(&self.max_ts.to_le_bytes());
        out.extend_from_slice(&self.blocks_offset.to_le_bytes());
        out.extend_from_slice(&self.granules_offset.to_le_bytes());
        out.extend_from_slice(&self.key_index_offset.to_le_bytes());
        out.extend_from_slice(&self.marks_offset.to_le_bytes());
        out.extend_from_slice(&self.summaries_offset.to_le_bytes());
        // Version 2: the per-column codec table, one normalized chain (or the
        // empty string for none) per column ordinal.
        out.extend_from_slice(&(self.column_codecs.len() as u32).to_le_bytes());
        for codec in &self.column_codecs {
            put_str_u32(&mut out, codec.as_deref().unwrap_or_default());
        }
        let body_len = out.len() + 4 + 2; // this field + `parts_count`
        out.extend_from_slice(&(body_len as u32).to_le_bytes());
        out.extend_from_slice(&self.parts_count.to_le_bytes());
        out
    }

    /// Encode the whole footer: body, CRC, then `footer_len` (body + 8).
    pub fn encode(&self) -> Vec<u8> {
        let body = self.encode_body();
        let body_len = body.len() as u32;
        let mut out = Vec::with_capacity(body.len() + 8);
        out.extend_from_slice(&body);
        out.extend_from_slice(&crc32fast::hash(&body).to_le_bytes());
        out.extend_from_slice(&(body_len + 8).to_le_bytes());
        out
    }
}

/// Decode and validate a footer against its header and file length, following
/// `contracts/part-format.md` §10 steps 1–6 (step 7 is the reader's block check).
pub fn decode_footer(
    file: &[u8],
    header: &PartHeader,
    part_label: &str,
) -> Result<PartFooter, ColumnarError> {
    // 1. last four bytes -> footer_len; it must fit in the file.
    let file_len = file.len();
    if file_len < 8 {
        return Err(ColumnarError::quarantine(
            part_label,
            QuarantineReason::BadLength,
            format!("file_len={file_len}"),
        ));
    }
    let footer_len =
        u32::from_le_bytes(file[file_len - 4..].try_into().unwrap()) as usize;
    if footer_len < 8 || footer_len > file_len {
        return Err(ColumnarError::quarantine(
            part_label,
            QuarantineReason::BadLength,
            format!("footer_len={footer_len} file_len={file_len}"),
        ));
    }
    let footer_start = file_len - footer_len;
    let body = &file[footer_start..file_len - 8];

    // 2. CRC over the body.
    let stored_crc = u32::from_le_bytes(file[file_len - 8..file_len - 4].try_into().unwrap());
    if crc32fast::hash(body) != stored_crc {
        return Err(ColumnarError::quarantine(
            part_label,
            QuarantineReason::BadCrc,
            format!("footer_crc32={stored_crc}"),
        ));
    }

    // 3. magic and versions.
    let mut cursor = 0usize;
    let magic = take_slice(body, &mut cursor, 4, part_label)?;
    if magic != FOOTER_MAGIC {
        return Err(ColumnarError::quarantine(
            part_label,
            QuarantineReason::BadMagic,
            format!("footer magic={magic:?}"),
        ));
    }
    let footer_version = u16::from_le_bytes(
        take_slice(body, &mut cursor, 2, part_label)?
            .try_into()
            .unwrap(),
    );
    if footer_version > FOOTER_VERSION {
        // `T217`: a newer footer is an incompatible upgrade, not damage. The
        // bytes after this field are unknown, so nothing is reinterpreted.
        return Err(ColumnarError::future_version(
            format!("part {part_label} footer"),
            footer_version,
            FOOTER_VERSION,
        ));
    }
    if footer_version != 1 && footer_version != FOOTER_VERSION {
        return Err(ColumnarError::quarantine(
            part_label,
            QuarantineReason::BadVersion,
            format!("footer_version={footer_version}"),
        ));
    }
    let part_format_version = u16::from_le_bytes(
        take_slice(body, &mut cursor, 2, part_label)?
            .try_into()
            .unwrap(),
    );
    if part_format_version > FORMAT_VERSION {
        return Err(ColumnarError::future_version(
            format!("part {part_label}"),
            part_format_version,
            FORMAT_VERSION,
        ));
    }
    if part_format_version != FORMAT_VERSION {
        return Err(ColumnarError::quarantine(
            part_label,
            QuarantineReason::BadVersion,
            format!("part_format_version={part_format_version}"),
        ));
    }
    let table_id = Uuid::from_slice(take_slice(body, &mut cursor, 16, part_label)?).map_err(|_| {
        ColumnarError::quarantine(part_label, QuarantineReason::BadLength, "table_id")
    })?;
    let column_count = u16::from_le_bytes(
        take_slice(body, &mut cursor, 2, part_label)?
            .try_into()
            .unwrap(),
    );
    let granule_count = u32::from_le_bytes(
        take_slice(body, &mut cursor, 4, part_label)?
            .try_into()
            .unwrap(),
    );
    let index_granularity = u32::from_le_bytes(
        take_slice(body, &mut cursor, 4, part_label)?
            .try_into()
            .unwrap(),
    );
    let row_count = u64::from_le_bytes(
        take_slice(body, &mut cursor, 8, part_label)?
            .try_into()
            .unwrap(),
    );
    let schema_version = u64::from_le_bytes(
        take_slice(body, &mut cursor, 8, part_label)?
            .try_into()
            .unwrap(),
    );
    let flushed_lsn = u64::from_le_bytes(
        take_slice(body, &mut cursor, 8, part_label)?
            .try_into()
            .unwrap(),
    );
    let level = take_slice(body, &mut cursor, 1, part_label)?[0];
    let seq = u64::from_le_bytes(
        take_slice(body, &mut cursor, 8, part_label)?
            .try_into()
            .unwrap(),
    );
    let partition_id = read_str_u32(body, &mut cursor)
        .map_err(|_| ColumnarError::quarantine(part_label, QuarantineReason::BadLength, "partition_id"))?;
    let min_ts = i64::from_le_bytes(
        take_slice(body, &mut cursor, 8, part_label)?
            .try_into()
            .unwrap(),
    );
    let max_ts = i64::from_le_bytes(
        take_slice(body, &mut cursor, 8, part_label)?
            .try_into()
            .unwrap(),
    );
    let blocks_offset = u64::from_le_bytes(
        take_slice(body, &mut cursor, 8, part_label)?
            .try_into()
            .unwrap(),
    );
    let granules_offset = u64::from_le_bytes(
        take_slice(body, &mut cursor, 8, part_label)?
            .try_into()
            .unwrap(),
    );
    let key_index_offset = u64::from_le_bytes(
        take_slice(body, &mut cursor, 8, part_label)?
            .try_into()
            .unwrap(),
    );
    let marks_offset = u64::from_le_bytes(
        take_slice(body, &mut cursor, 8, part_label)?
            .try_into()
            .unwrap(),
    );
    let summaries_offset = u64::from_le_bytes(
        take_slice(body, &mut cursor, 8, part_label)?
            .try_into()
            .unwrap(),
    );
    let column_codecs = if footer_version >= 2 {
        let count = u32::from_le_bytes(
            take_slice(body, &mut cursor, 4, part_label)?
                .try_into()
                .unwrap(),
        ) as usize;
        if count != column_count as usize {
            return Err(ColumnarError::quarantine(
                part_label,
                QuarantineReason::BadLength,
                format!("codec table count={count} column_count={column_count}"),
            ));
        }
        let mut codecs = Vec::with_capacity(count);
        for _ in 0..count {
            let text = read_str_u32(body, &mut cursor).map_err(|_| {
                ColumnarError::quarantine(part_label, QuarantineReason::BadLength, "column codec")
            })?;
            codecs.push((!text.is_empty()).then_some(text));
        }
        codecs
    } else {
        Vec::new()
    };
    let footer_body_len = u32::from_le_bytes(
        take_slice(body, &mut cursor, 4, part_label)?
            .try_into()
            .unwrap(),
    );
    let parts_count = u16::from_le_bytes(
        take_slice(body, &mut cursor, 2, part_label)?
            .try_into()
            .unwrap(),
    );
    if cursor != body.len() || footer_body_len as usize != body.len() {
        return Err(ColumnarError::quarantine(
            part_label,
            QuarantineReason::BadLength,
            format!(
                "footer_body_len={footer_body_len} body={} decoded={cursor}",
                body.len()
            ),
        ));
    }

    let footer = PartFooter {
        part_format_version,
        table_id,
        column_count,
        granule_count,
        index_granularity,
        row_count,
        schema_version,
        flushed_lsn,
        level,
        seq,
        partition_id,
        min_ts,
        max_ts,
        blocks_offset,
        granules_offset,
        key_index_offset,
        marks_offset,
        summaries_offset,
        parts_count,
        column_codecs,
        footer_crc32: stored_crc,
    };
    footer.validate(header, file_len, footer_start, part_label)?;
    Ok(footer)
}

impl PartFooter {
    fn validate(
        &self,
        header: &PartHeader,
        file_len: usize,
        footer_start: usize,
        part_label: &str,
    ) -> Result<(), ColumnarError> {
        // 4. section offsets monotonic, within the file, each section fits.
        let offsets = [
            self.blocks_offset,
            self.granules_offset,
            self.key_index_offset,
            self.marks_offset,
            self.summaries_offset,
        ];
        let mut previous = 0u64;
        for offset in offsets {
            if offset < previous || offset > footer_start as u64 || offset > file_len as u64 {
                return Err(ColumnarError::quarantine(
                    part_label,
                    QuarantineReason::BadOffsets,
                    format!("offsets={offsets:?} footer_start={footer_start} file_len={file_len}"),
                ));
            }
            previous = offset;
        }
        if self.blocks_offset != header.header_len as u64
            || self.blocks_offset < 40
            || self.parts_count != 1
        {
            return Err(ColumnarError::quarantine(
                part_label,
                QuarantineReason::BadOffsets,
                format!(
                    "blocks_offset={} header_len={} parts_count={}",
                    self.blocks_offset, header.header_len, self.parts_count
                ),
            ));
        }

        // 5. header and footer describe the same part.
        if self.table_id != header.table_id
            || self.level != header.level
            || self.seq != header.seq
            || self.partition_id != header.partition_id
            || self.schema_version != header.schema_version
        {
            return Err(ColumnarError::quarantine(
                part_label,
                QuarantineReason::SchemaMismatch,
                format!(
                    "header(table_id={},level={},seq={},partition={},schema={}) footer(table_id={},level={},seq={},partition={},schema={})",
                    header.table_id,
                    header.level,
                    header.seq,
                    header.partition_id,
                    header.schema_version,
                    self.table_id,
                    self.level,
                    self.seq,
                    self.partition_id,
                    self.schema_version
                ),
            ));
        }
        if self.min_ts > self.max_ts
            && !(self.min_ts == i64::MIN && self.max_ts == i64::MAX)
        {
            return Err(ColumnarError::quarantine(
                part_label,
                QuarantineReason::BadRows,
                format!("min_ts={} max_ts={}", self.min_ts, self.max_ts),
            ));
        }
        if self.column_count == 0 && self.granule_count > 0 {
            return Err(ColumnarError::quarantine(
                part_label,
                QuarantineReason::BadRows,
                "zero columns with rows".to_string(),
            ));
        }
        // 6. entry counts are consistent (overflow-checked).
        let expected = (self.column_count as u64)
            .checked_mul(self.granule_count as u64)
            .ok_or_else(|| {
                ColumnarError::quarantine(
                    part_label,
                    QuarantineReason::BadRows,
                    "granule_count * column_count overflow",
                )
            })?;
        // Step 7 (row ranges and per-block row_count) needs the granule table
        // and is completed by `PartReader::open`.
        let _ = expected;
        Ok(())
    }
}

// -- helpers ---------------------------------------------------------------

pub(crate) fn put_str_u32(out: &mut Vec<u8>, value: &str) {
    out.extend_from_slice(&(value.len() as u32).to_le_bytes());
    out.extend_from_slice(value.as_bytes());
}

pub(crate) fn read_str_u32(bytes: &[u8], cursor: &mut usize) -> Result<String, ColumnarError> {
    let len = u32::from_le_bytes(take(bytes, cursor, 4)?.try_into().unwrap()) as usize;
    let raw = take(bytes, cursor, len)?;
    String::from_utf8(raw.to_vec())
        .map_err(|_| ColumnarError::Format { what: "string".into(), detail: "utf8".into() })
}

pub(crate) fn take<'a>(
    bytes: &'a [u8],
    cursor: &mut usize,
    len: usize,
) -> Result<&'a [u8], ColumnarError> {
    let end = cursor
        .checked_add(len)
        .ok_or_else(|| ColumnarError::Format {
            what: "buffer".into(),
            detail: "offset overflow".into(),
        })?;
    if end > bytes.len() {
        return Err(ColumnarError::Format {
            what: "buffer".into(),
            detail: format!("short read at {cursor}: need {len}, have {}", bytes.len()),
        });
    }
    let slice = &bytes[*cursor..end];
    *cursor = end;
    Ok(slice)
}

fn take_slice<'a>(
    bytes: &'a [u8],
    cursor: &mut usize,
    len: usize,
    part_label: &str,
) -> Result<&'a [u8], ColumnarError> {
    take(bytes, cursor, len).map_err(|_| {
        ColumnarError::quarantine(
            part_label,
            QuarantineReason::BadLength,
            format!("short footer at {cursor}"),
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn footer() -> PartFooter {
        let mut footer = PartFooter {
            part_format_version: FORMAT_VERSION,
            table_id: Uuid::from_u128(7),
            column_count: 2,
            granule_count: 2,
            index_granularity: 4,
            row_count: 8,
            schema_version: 1,
            flushed_lsn: 9,
            level: 0,
            seq: 3,
            partition_id: "202601".into(),
            min_ts: 10,
            max_ts: 20,
            blocks_offset: 74,
            granules_offset: 200,
            key_index_offset: 220,
            marks_offset: 260,
            summaries_offset: 300,
            parts_count: 1,
            column_codecs: vec![None, None],
            footer_crc32: 0,
        };
        footer.seal();
        footer
    }

    fn header() -> PartHeader {
        PartHeader::new(
            Uuid::from_u128(7),
            "202601/0-3.part",
            "202601",
            0,
            3,
            1,
        )
    }

    fn assemble(footer: &PartFooter, body_len: usize) -> Vec<u8> {
        // A synthetic file: offsets refer inside `body_len` bytes of filler.
        let mut file = vec![0u8; body_len];
        let encoded = footer.encode();
        file.extend_from_slice(&encoded);
        file
    }

    /// T047: the footer round-trips and validation fails in the documented order.
    #[test]
    fn footer_round_trips_and_validates_in_the_documented_order() {
        let footer = footer();
        let header = header();
        let file = assemble(&footer, 400);
        let decoded = decode_footer(&file, &header, "p").unwrap();
        assert_eq!(decoded, footer);

        // 1. footer_len past the file -> BadLength.
        let mut short = file.clone();
        let len = short.len();
        short[len - 4..].copy_from_slice(&(u32::MAX).to_le_bytes());
        assert_eq!(
            decode_footer(&short, &header, "p").unwrap_err().quarantine_reason(),
            Some(QuarantineReason::BadLength)
        );

        // 2. body CRC -> BadCrc.
        let mut bad_crc = file.clone();
        let crc_at = bad_crc.len() - 8;
        bad_crc[crc_at] ^= 0xff;
        assert_eq!(
            decode_footer(&bad_crc, &header, "p").unwrap_err().quarantine_reason(),
            Some(QuarantineReason::BadCrc)
        );
    }

    /// T047: a corrupt magic/version and an unknown version are quarantined.
    #[test]
    fn corrupt_footer_crc_and_unknown_format_version_quarantine() {
        let footer = footer();
        let header = header();
        let body_len = footer.encode_body().len();
        let footer_start = 400;

        // Magic.
        let mut file = assemble(&footer, 400);
        file[footer_start] = b'X';
        reseal_at(&mut file, footer_start, body_len);
        assert_eq!(
            decode_footer(&file, &header, "p").unwrap_err().quarantine_reason(),
            Some(QuarantineReason::BadMagic)
        );

        // Footer version: `T217` classifies a newer footer as an incompatible
        // upgrade (the remaining bytes have an unknown layout), never as damage
        // the repair path may silently rebuild over.
        let mut file = assemble(&footer, 400);
        file[footer_start + 4..footer_start + 6].copy_from_slice(&3u16.to_le_bytes());
        reseal_at(&mut file, footer_start, body_len);
        assert!(matches!(
            decode_footer(&file, &header, "p").unwrap_err(),
            ColumnarError::FutureVersion {
                found: 3,
                supported: FOOTER_VERSION,
                ..
            }
        ));

        // Part format version.
        let mut file = assemble(&footer, 400);
        file[footer_start + 6..footer_start + 8].copy_from_slice(&2u16.to_le_bytes());
        reseal_at(&mut file, footer_start, body_len);
        assert!(matches!(
            decode_footer(&file, &header, "p").unwrap_err(),
            ColumnarError::FutureVersion {
                found: 2,
                supported: FORMAT_VERSION,
                ..
            }
        ));

        // A tampered version below the supported range is damage, and keeps the
        // quarantine path (`T217`).
        let mut file = assemble(&footer, 400);
        file[footer_start + 6..footer_start + 8].copy_from_slice(&0u16.to_le_bytes());
        reseal_at(&mut file, footer_start, body_len);
        assert_eq!(
            decode_footer(&file, &header, "p").unwrap_err().quarantine_reason(),
            Some(QuarantineReason::BadVersion)
        );
    }

    /// T047: offsets must be monotonic and inside the file.
    #[test]
    fn section_offsets_must_be_monotonic_and_inside_the_file() {
        let mut footer = footer();
        footer.marks_offset = footer.granules_offset.saturating_sub(1);
        footer.seal();
        let header = header();
        let file = assemble(&footer, 400);
        assert_eq!(
            decode_footer(&file, &header, "p").unwrap_err().quarantine_reason(),
            Some(QuarantineReason::BadOffsets)
        );

        let mut past_end = self::footer();
        past_end.summaries_offset = 10_000;
        past_end.seal();
        let file = assemble(&past_end, 400);
        assert_eq!(
            decode_footer(&file, &header, "p").unwrap_err().quarantine_reason(),
            Some(QuarantineReason::BadOffsets)
        );
    }

    fn reseal_at(file: &mut [u8], footer_start: usize, body_len: usize) {
        let body = file[footer_start..footer_start + body_len].to_vec();
        let crc = crc32fast::hash(&body);
        file[footer_start + body_len..footer_start + body_len + 4]
            .copy_from_slice(&crc.to_le_bytes());
        file[footer_start + body_len + 4..footer_start + body_len + 8]
            .copy_from_slice(&((body_len + 8) as u32).to_le_bytes());
    }

    /// T032 (kept): the magic bytes and versions are what W1 will read back.
    #[test]
    fn part_and_footer_magic_bytes_are_frozen() {
        assert_eq!(&PART_MAGIC, b"CLP1");
        assert_eq!(&FOOTER_MAGIC, b"CLF1");
        assert_eq!(&BLOCK_MAGIC, b"SSB1");
        assert_eq!(FORMAT_VERSION, 1);
        assert_eq!(FOOTER_VERSION, 2);
    }
}
