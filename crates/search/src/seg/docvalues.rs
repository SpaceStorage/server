//! Doc values: `DV_ORD`, `DV_NUM` and `DV_SORTED`
//! (`T036`; `contracts/segment-format-v1.md` §5.4–§5.6).
//!
//! - `DV_ORD` — dictionary ordinals per doc for `keyword`-shaped fields. Ordinal
//!   `0` is the reserved "missing" sentinel and is never returned by a query; a
//!   real term's ordinal is its dictionary position plus one.
//! - `DV_NUM` — doc-order fixed-width values plus an optional `roaring`
//!   presence bitmap for a sparse field.
//! - `DV_SORTED` — `(value, doc_id)` pairs ascending by value then doc, which is
//!   what numeric/date ranges and sorted aggregations read.
//!
//! Every column is split into 4 096-item blocks and each block is self
//! describing, so a reader can skip blocks without decoding them.

use roaring::RoaringBitmap;

use crate::seg::error::SegmentError;
use crate::seg::footer::{
    read_uvarint, read_zigzag, put_uvarint, put_zigzag, MAX_DOCS_PER_BLOCK,
};

/// Items per doc-value block.
pub const VALUES_PER_BLOCK: usize = MAX_DOCS_PER_BLOCK;

/// The ordinal encoding a writer selected (§5.4 `encoding_note`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OrdEncoding {
    /// First-order delta varints.
    #[default]
    Delta1 = 0,
    /// `(run_length, value)` pairs.
    Rle = 1,
}

impl OrdEncoding {
    pub fn id(self) -> u8 {
        self as u8
    }

    pub fn from_id(id: u8) -> Result<Self, SegmentError> {
        match id {
            0 => Ok(Self::Delta1),
            1 => Ok(Self::Rle),
            other => Err(SegmentError::corrupt(
                "DV_ORD",
                format!("unknown encoding note [{other}]"),
            )),
        }
    }
}

/// Keyword ordinals per doc (`DV_ORD`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DvOrd {
    /// Number of dictionary terms; ordinals are `0..=term_count`.
    pub term_count: u32,
    /// One ordinal per doc; `0` means missing.
    pub ordinals: Vec<u32>,
    pub encoding: OrdEncoding,
}

impl DvOrd {
    pub fn doc_count(&self) -> u32 {
        self.ordinals.len() as u32
    }

    /// Build from per-doc dictionary positions (`None` = missing), shifting every
    /// real ordinal by one so `0` stays the missing sentinel.
    pub fn from_positions(term_count: u32, positions: &[Option<u32>]) -> Result<Self, SegmentError> {
        let mut ordinals = Vec::with_capacity(positions.len());
        for position in positions {
            match position {
                None => ordinals.push(0),
                Some(position) if *position < term_count => ordinals.push(position + 1),
                Some(position) => {
                    return Err(SegmentError::invalid(format!(
                        "ordinal {position} is outside the {term_count}-term dictionary"
                    )))
                }
            }
        }
        let encoding = choose_encoding(&ordinals);
        Ok(Self {
            term_count,
            ordinals,
            encoding,
        })
    }

    /// The dictionary position of a doc, `None` when missing.
    pub fn position(&self, doc: u32) -> Option<u32> {
        self.ordinals
            .get(doc as usize)
            .copied()
            .filter(|ordinal| *ordinal != 0)
            .map(|ordinal| ordinal - 1)
    }

    /// Docs carrying one dictionary position.
    pub fn docs_for_position(&self, position: u32) -> Vec<u32> {
        let ordinal = position + 1;
        self.ordinals
            .iter()
            .enumerate()
            .filter(|(_, value)| **value == ordinal)
            .map(|(doc, _)| doc as u32)
            .collect()
    }

    pub fn encode(&self) -> Result<Vec<Vec<u8>>, SegmentError> {
        let mut blocks = Vec::new();
        for chunk in self.ordinals.chunks(VALUES_PER_BLOCK) {
            let mut out = Vec::new();
            out.extend_from_slice(&self.term_count.to_le_bytes());
            out.extend_from_slice(&(chunk.len() as u32).to_le_bytes());
            match self.encoding {
                OrdEncoding::Delta1 => {
                    let mut previous = 0i64;
                    for ordinal in chunk {
                        put_zigzag(&mut out, i64::from(*ordinal) - previous);
                        previous = i64::from(*ordinal);
                    }
                }
                OrdEncoding::Rle => {
                    let mut run_value = chunk[0];
                    let mut run_len = 0u64;
                    for ordinal in chunk {
                        if *ordinal == run_value {
                            run_len += 1;
                        } else {
                            put_uvarint(&mut out, run_len);
                            put_uvarint(&mut out, u64::from(run_value));
                            run_value = *ordinal;
                            run_len = 1;
                        }
                    }
                    put_uvarint(&mut out, run_len);
                    put_uvarint(&mut out, u64::from(run_value));
                }
            }
            out.push(self.encoding.id());
            blocks.push(out);
        }
        Ok(blocks)
    }

    pub fn decode(blocks: &[Vec<u8>]) -> Result<Self, SegmentError> {
        let mut term_count = 0u32;
        let mut ordinals = Vec::new();
        let mut encoding = OrdEncoding::Delta1;
        for block in blocks {
            let mut cursor = 0usize;
            let block_term_count = read_u32_fixed(block, &mut cursor, "DV_ORD")?;
            if term_count != 0 && block_term_count != term_count {
                return Err(SegmentError::corrupt(
                    "DV_ORD",
                    format!("block term_count {block_term_count} != {term_count}"),
                ));
            }
            term_count = block_term_count;
            let doc_count = read_u32_fixed(block, &mut cursor, "DV_ORD")? as usize;
            if doc_count > VALUES_PER_BLOCK {
                return Err(SegmentError::corrupt(
                    "DV_ORD",
                    format!("block doc_count {doc_count} exceeds {VALUES_PER_BLOCK}"),
                ));
            }
            let note = *block.get(block.len() - 1).ok_or_else(|| {
                SegmentError::Truncated {
                    section: "DV_ORD".into(),
                    need: 1,
                    have: 0,
                }
            })?;
            let block_encoding = OrdEncoding::from_id(note)?;
            if ordinals.is_empty() {
                encoding = block_encoding;
            } else if encoding != block_encoding {
                return Err(SegmentError::corrupt(
                    "DV_ORD",
                    "blocks mix two ordinal encodings",
                ));
            }
            let body = &block[..block.len() - 1];
            match block_encoding {
                OrdEncoding::Delta1 => {
                    let mut previous = 0i64;
                    for _ in 0..doc_count {
                        let delta = read_zigzag(body, &mut cursor, "DV_ORD")?;
                        let ordinal = previous + delta;
                        if ordinal < 0 || ordinal > i64::from(term_count) {
                            return Err(SegmentError::corrupt(
                                "DV_ORD",
                                format!("ordinal {ordinal} outside the dictionary"),
                            ));
                        }
                        previous = ordinal;
                        ordinals.push(ordinal as u32);
                    }
                }
                OrdEncoding::Rle => {
                    let mut produced = 0usize;
                    while produced < doc_count {
                        let run_len = read_uvarint(body, &mut cursor, "DV_ORD")? as usize;
                        let value = read_uvarint(body, &mut cursor, "DV_ORD")?;
                        if run_len == 0 || produced + run_len > doc_count {
                            return Err(SegmentError::corrupt(
                                "DV_ORD",
                                "run overflows the declared doc count",
                            ));
                        }
                        if value > u64::from(term_count) {
                            return Err(SegmentError::corrupt(
                                "DV_ORD",
                                format!("ordinal {value} outside the dictionary"),
                            ));
                        }
                        ordinals.extend(std::iter::repeat_n(value as u32, run_len));
                        produced += run_len;
                    }
                }
            }
            if cursor != body.len() {
                return Err(SegmentError::corrupt(
                    "DV_ORD",
                    format!("{} trailing block bytes", body.len() - cursor),
                ));
            }
        }
        Ok(Self {
            term_count,
            ordinals,
            encoding,
        })
    }
}

fn choose_encoding(ordinals: &[u32]) -> OrdEncoding {
    if ordinals.len() < 8 {
        return OrdEncoding::Delta1;
    }
    let mut runs = 1usize;
    for pair in ordinals.windows(2) {
        if pair[0] != pair[1] {
            runs += 1;
        }
    }
    // A run pair costs two varints; a delta costs one. RLE wins when the column
    // is mostly runs.
    if runs * 2 < ordinals.len() {
        OrdEncoding::Rle
    } else {
        OrdEncoding::Delta1
    }
}

fn read_u32_fixed(bytes: &[u8], cursor: &mut usize, section: &str) -> Result<u32, SegmentError> {
    let end = cursor
        .checked_add(4)
        .ok_or_else(|| SegmentError::corrupt(section, "u32 offset overflow"))?;
    if end > bytes.len() {
        return Err(SegmentError::Truncated {
            section: section.to_string(),
            need: end,
            have: bytes.len(),
        });
    }
    let word = u32::from_le_bytes([bytes[*cursor], bytes[*cursor + 1], bytes[*cursor + 2], bytes[*cursor + 3]]);
    *cursor = end;
    Ok(word)
}

/// Doc-order numeric values (`DV_NUM`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DvNum {
    /// `1|2|4|8|16` (§5.5).
    pub value_width: u8,
    /// One value per doc, zero-filled when missing.
    pub values: Vec<u64>,
    /// Set bits are docs that actually carry a value; `None` means dense.
    pub present: Option<RoaringBitmap>,
}

impl DvNum {
    pub fn new(value_width: u8, values: Vec<u64>, present: Option<RoaringBitmap>) -> Self {
        Self {
            value_width,
            values,
            present,
        }
    }

    /// Build from `Option` values, marking presence.
    pub fn from_optional(value_width: u8, values: &[Option<i64>]) -> Self {
        let mut column = Vec::with_capacity(values.len());
        let mut present = RoaringBitmap::new();
        let mut sparse = false;
        for (doc, value) in values.iter().enumerate() {
            match value {
                Some(value) => {
                    column.push(*value as u64);
                    present.insert(doc as u32);
                }
                None => {
                    column.push(0);
                    sparse = true;
                }
            }
        }
        let present = if sparse { Some(present) } else { None };
        Self {
            value_width,
            values: column,
            present,
        }
    }

    pub fn doc_count(&self) -> u32 {
        self.values.len() as u32
    }

    pub fn value(&self, doc: u32) -> Option<u64> {
        if let Some(present) = &self.present {
            if !present.contains(doc) {
                return None;
            }
        }
        self.values.get(doc as usize).copied()
    }

    pub fn encode(&self) -> Result<Vec<Vec<u8>>, SegmentError> {
        // `DV_NUM` carries a `u64` column. The 16-byte `ip` address is stored in
        // `DV_SORTED` (its contract row) and is refused here rather than
        // silently truncated.
        if !matches!(self.value_width, 1 | 2 | 4 | 8) {
            return Err(SegmentError::invalid(format!(
                "DV_NUM value_width {} is not 1|2|4|8",
                self.value_width
            )));
        }
        let width = self.value_width as usize;
        let mut blocks = Vec::new();
        for (block_index, chunk) in self.values.chunks(VALUES_PER_BLOCK).enumerate() {
            let mut out = Vec::with_capacity(5 + chunk.len() * width);
            out.push(self.value_width);
            out.extend_from_slice(&(chunk.len() as u32).to_le_bytes());
            let first_doc = (block_index * VALUES_PER_BLOCK) as u32;
            let present = self.present.as_ref().map(|bitmap| {
                let mut slice = RoaringBitmap::new();
                for doc in bitmap.iter() {
                    if doc >= first_doc && doc < first_doc + chunk.len() as u32 {
                        slice.insert(doc - first_doc);
                    }
                }
                slice
            });
            match present {
                Some(slice) => {
                    out.push(1);
                    let mut bytes = Vec::new();
                    slice.serialize_into(&mut bytes).map_err(|error| {
                        SegmentError::corrupt("DV_NUM", format!("roaring encode: {error}"))
                    })?;
                    out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
                    out.extend_from_slice(&bytes);
                }
                None => out.push(0),
            }
            for value in chunk {
                let bytes = value.to_le_bytes();
                out.extend_from_slice(&bytes[..width]);
            }
            blocks.push(out);
        }
        Ok(blocks)
    }

    pub fn decode(blocks: &[Vec<u8>]) -> Result<Self, SegmentError> {
        let mut value_width = 0u8;
        let mut values = Vec::new();
        let mut present: Option<RoaringBitmap> = None;
        for block in blocks {
            let mut cursor = 0usize;
            let width = *block.first().ok_or_else(|| SegmentError::Truncated {
                section: "DV_NUM".into(),
                need: 1,
                have: 0,
            })?;
            if !matches!(width, 1 | 2 | 4 | 8) {
                return Err(SegmentError::corrupt(
                    "DV_NUM",
                    format!("value_width {width} is not 1|2|4|8"),
                ));
            }
            if value_width != 0 && value_width != width {
                return Err(SegmentError::corrupt(
                    "DV_NUM",
                    format!("block width {width} != {value_width}"),
                ));
            }
            value_width = width;
            cursor += 1;
            let doc_count = read_u32_fixed(block, &mut cursor, "DV_NUM")? as usize;
            if doc_count > VALUES_PER_BLOCK {
                return Err(SegmentError::corrupt(
                    "DV_NUM",
                    format!("block doc_count {doc_count} exceeds {VALUES_PER_BLOCK}"),
                ));
            }
            let has_present = *block.get(cursor).ok_or_else(|| SegmentError::Truncated {
                section: "DV_NUM".into(),
                need: cursor + 1,
                have: block.len(),
            })?;
            cursor += 1;
            if has_present == 1 {
                let len = read_u32_fixed(block, &mut cursor, "DV_NUM")? as usize;
                let end = cursor
                    .checked_add(len)
                    .ok_or_else(|| SegmentError::corrupt("DV_NUM", "presence length overflow"))?;
                if end > block.len() {
                    return Err(SegmentError::Truncated {
                        section: "DV_NUM".into(),
                        need: end,
                        have: block.len(),
                    });
                }
                let slice = RoaringBitmap::deserialize_from(&block[cursor..end]).map_err(|error| {
                    SegmentError::corrupt("DV_NUM", format!("roaring decode: {error}"))
                })?;
                let base = values.len() as u32;
                let merged = present.get_or_insert_with(RoaringBitmap::new);
                for doc in slice.iter() {
                    merged.insert(base + doc);
                }
                cursor = end;
            }
            let width = width as usize;
            for _ in 0..doc_count {
                let end = cursor
                    .checked_add(width)
                    .ok_or_else(|| SegmentError::corrupt("DV_NUM", "value length overflow"))?;
                if end > block.len() {
                    return Err(SegmentError::Truncated {
                        section: "DV_NUM".into(),
                        need: end,
                        have: block.len(),
                    });
                }
                let mut word = [0u8; 8];
                word[..width].copy_from_slice(&block[cursor..end]);
                values.push(u64::from_le_bytes(word));
                cursor = end;
            }
            if cursor != block.len() {
                return Err(SegmentError::corrupt(
                    "DV_NUM",
                    format!("{} trailing block bytes", block.len() - cursor),
                ));
            }
        }
        Ok(Self {
            value_width,
            values,
            present,
        })
    }
}

/// One `(value, doc_id)` pair of `DV_SORTED`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SortedEntry {
    /// Fixed-width big-endian value bytes, so byte order is numeric order.
    pub value: Vec<u8>,
    pub doc: u32,
}

/// Value-order `(value, doc_id)` column (`DV_SORTED`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DvSorted {
    pub value_width: u8,
    /// Ascending by `value`, then `doc`.
    pub entries: Vec<SortedEntry>,
}

impl DvSorted {
    /// Build from per-doc values (`None` = no value); duplicates of the same
    /// `(value, doc)` are refused as [`SegmentError::SortedDuplicate`].
    pub fn from_optional(value_width: u8, values: &[Option<u64>]) -> Result<Self, SegmentError> {
        let entries = values
            .iter()
            .enumerate()
            .filter_map(|(doc, value)| {
                value.map(|value| (doc as u32, value))
            })
            .collect::<Vec<_>>();
        Self::from_values(value_width, entries)
    }

    /// Build from `(doc, value)` pairs.
    pub fn from_values(
        value_width: u8,
        values: impl IntoIterator<Item = (u32, u64)>,
    ) -> Result<Self, SegmentError> {
        if !matches!(value_width, 1 | 2 | 4 | 8 | 16) {
            return Err(SegmentError::invalid(format!(
                "DV_SORTED value_width {value_width} is not 1|2|4|8|16"
            )));
        }
        let mut entries: Vec<SortedEntry> = values
            .into_iter()
            .map(|(doc, value)| SortedEntry {
                value: encode_value(value_width, value),
                doc,
            })
            .collect();
        entries.sort_by(|left, right| {
            left.value
                .cmp(&right.value)
                .then_with(|| left.doc.cmp(&right.doc))
        });
        for pair in entries.windows(2) {
            if pair[0].value == pair[1].value && pair[0].doc == pair[1].doc {
                return Err(SegmentError::SortedDuplicate {
                    field: String::new(),
                    value: Self::value_of(&pair[0])
                        .map(|value| value.to_string())
                        .unwrap_or_else(|| "<wide>".into()),
                    doc: pair[0].doc,
                });
            }
        }
        Ok(Self {
            value_width,
            entries,
        })
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Decode a big-endian fixed-width value back to a `u64` (width ≤ 8).
    pub fn value_of(entry: &SortedEntry) -> Option<u64> {
        if entry.value.len() > 8 {
            return None;
        }
        let mut word = [0u8; 8];
        word[8 - entry.value.len()..].copy_from_slice(&entry.value);
        Some(u64::from_be_bytes(word))
    }

    /// Docs whose value lies in `[from, to]` (either bound optional), in value
    /// order.
    pub fn range(&self, from: Option<u64>, to: Option<u64>) -> Vec<u32> {
        let from_bytes = from.map(|value| encode_value(self.value_width, value));
        let to_bytes = to.map(|value| encode_value(self.value_width, value));
        self.entries
            .iter()
            .filter(|entry| {
                from_bytes
                    .as_ref()
                    .is_none_or(|from| &entry.value >= from)
                    && to_bytes.as_ref().is_none_or(|to| &entry.value <= to)
            })
            .map(|entry| entry.doc)
            .collect()
    }

    /// Encode into item blocks (§5.6).
    pub fn encode(&self) -> Vec<Vec<u8>> {
        let width = self.value_width as usize;
        let mut blocks = Vec::new();
        for chunk in self.entries.chunks(VALUES_PER_BLOCK) {
            let mut out = Vec::with_capacity(5 + chunk.len() * (width + 4));
            out.push(self.value_width);
            out.extend_from_slice(&(chunk.len() as u32).to_le_bytes());
            for entry in chunk {
                out.extend_from_slice(&entry.value);
                out.extend_from_slice(&entry.doc.to_le_bytes());
            }
            blocks.push(out);
        }
        blocks
    }

    pub fn decode(blocks: &[Vec<u8>]) -> Result<Self, SegmentError> {
        let mut value_width = 0u8;
        let mut entries = Vec::new();
        for block in blocks {
            let mut cursor = 0usize;
            let width = *block.first().ok_or_else(|| SegmentError::Truncated {
                section: "DV_SORTED".into(),
                need: 1,
                have: 0,
            })?;
            if !matches!(width, 1 | 2 | 4 | 8 | 16) {
                return Err(SegmentError::corrupt(
                    "DV_SORTED",
                    format!("value_width {width} is not 1|2|4|8|16"),
                ));
            }
            if value_width != 0 && value_width != width {
                return Err(SegmentError::corrupt(
                    "DV_SORTED",
                    format!("block width {width} != {value_width}"),
                ));
            }
            value_width = width;
            cursor += 1;
            let count = read_u32_fixed(block, &mut cursor, "DV_SORTED")? as usize;
            if count > VALUES_PER_BLOCK {
                return Err(SegmentError::corrupt(
                    "DV_SORTED",
                    format!("block item_count {count} exceeds {VALUES_PER_BLOCK}"),
                ));
            }
            let width = width as usize;
            for _ in 0..count {
                let end = cursor
                    .checked_add(width)
                    .ok_or_else(|| SegmentError::corrupt("DV_SORTED", "value overflow"))?;
                if end + 4 > block.len() {
                    return Err(SegmentError::Truncated {
                        section: "DV_SORTED".into(),
                        need: end + 4,
                        have: block.len(),
                    });
                }
                let value = block[cursor..end].to_vec();
                let doc = u32::from_le_bytes([
                    block[end],
                    block[end + 1],
                    block[end + 2],
                    block[end + 3],
                ]);
                cursor = end + 4;
                entries.push(SortedEntry { value, doc });
            }
            if cursor != block.len() {
                return Err(SegmentError::corrupt(
                    "DV_SORTED",
                    format!("{} trailing block bytes", block.len() - cursor),
                ));
            }
        }
        for pair in entries.windows(2) {
            if pair[0].value > pair[1].value
                || (pair[0].value == pair[1].value && pair[0].doc >= pair[1].doc)
            {
                return Err(SegmentError::corrupt(
                    "DV_SORTED",
                    "entries are not ascending by (value, doc)",
                ));
            }
        }
        Ok(Self {
            value_width,
            entries,
        })
    }
}

/// A nanosecond `DV_SORTED` column (`date_nanos`, `TypeId::DateNanos`).
///
/// The column reuses the millisecond `DV_SORTED` layout at width `8`; the only
/// difference is that the caller supplies epoch **nanoseconds**, so the
/// order-preserving bias is applied here instead of through the millisecond
/// `date` path. The `date` column is untouched: a `date_nanos` column never
/// changes the bytes the existing millisecond path writes (`FR-OS-908`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DvNanos {
    column: DvSorted,
}

impl DvNanos {
    /// The fixed value width of the column.
    pub const WIDTH: u8 = 8;

    /// Bias that maps `i64` nanoseconds into ascending `u64` order (the same
    /// value `crate::query::exec::encode_i64` produces).
    const BIAS: u64 = 1u64 << 63;

    /// Build from per-doc epoch nanoseconds (`None` = missing).
    pub fn from_nanos(values: &[Option<i64>]) -> Result<Self, SegmentError> {
        let encoded: Vec<Option<u64>> = values
            .iter()
            .map(|value| value.map(|nanos| (nanos as u64) ^ Self::BIAS))
            .collect();
        Ok(Self {
            column: DvSorted::from_optional(Self::WIDTH, &encoded)?,
        })
    }

    /// The underlying `DV_SORTED` column (the segment writer stores this).
    pub fn column(&self) -> &DvSorted {
        &self.column
    }

    /// Consume into the underlying `DV_SORTED` column.
    pub fn into_column(self) -> DvSorted {
        self.column
    }

    /// One document's raw epoch nanoseconds.
    ///
    /// Read through [`DvSorted::value_of`], never through `numeric_value`,
    /// which would round-trip through `f64` and lose precision.
    pub fn nanos(&self, doc: u32) -> Option<i64> {
        let entry = self.column.entries.iter().find(|entry| entry.doc == doc)?;
        let raw = DvSorted::value_of(entry)?;
        Some((raw ^ Self::BIAS) as i64)
    }

    /// Docs whose nanosecond value lies in `[from, to]`, in value order.
    pub fn range_nanos(&self, from: Option<i64>, to: Option<i64>) -> Vec<u32> {
        self.column.range(
            from.map(|nanos| (nanos as u64) ^ Self::BIAS),
            to.map(|nanos| (nanos as u64) ^ Self::BIAS),
        )
    }

    /// Encode into item blocks (identical layout to [`DvSorted`]).
    pub fn encode(&self) -> Vec<Vec<u8>> {
        self.column.encode()
    }

    /// Decode item blocks back into a nanos column.
    pub fn decode(blocks: &[Vec<u8>]) -> Result<Self, SegmentError> {
        Ok(Self {
            column: DvSorted::decode(blocks)?,
        })
    }
}

fn encode_value(width: u8, value: u64) -> Vec<u8> {
    if width == 16 {
        let mut bytes = vec![0u8; 16];
        bytes[8..].copy_from_slice(&value.to_be_bytes());
        bytes
    } else {
        value.to_be_bytes()[8 - width as usize..].to_vec()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dv_ord_roundtrips_in_both_encodings() {
        let positions: Vec<Option<u32>> = (0..20).map(|index| (index % 3 != 0).then_some(index % 3)).collect();
        let mut column = DvOrd::from_positions(3, &positions).unwrap();
        assert_eq!(column.position(0), None);
        assert_eq!(column.position(1), Some(1));
        assert_eq!(column.docs_for_position(1), vec![1, 4, 7, 10, 13, 16, 19]);
        let blocks = column.encode().unwrap();
        assert_eq!(DvOrd::decode(&blocks).unwrap(), column);

        column.encoding = OrdEncoding::Rle;
        let blocks = column.encode().unwrap();
        let decoded = DvOrd::decode(&blocks).unwrap();
        assert_eq!(decoded.ordinals, column.ordinals);
        assert_eq!(decoded.encoding, OrdEncoding::Rle);

        // A dense run chooses RLE automatically.
        let dense = DvOrd::from_positions(1, &vec![Some(0); 32]).unwrap();
        assert_eq!(dense.encoding, OrdEncoding::Rle);
    }

    #[test]
    fn dv_ord_refuses_a_corrupt_note_or_ordinal() {
        let column = DvOrd::from_positions(2, &[Some(0), Some(1), None]).unwrap();
        let mut blocks = column.encode().unwrap();
        let last = blocks[0].len() - 1;
        blocks[0][last] = 7;
        assert!(DvOrd::decode(&blocks).is_err());

        let mut blocks = column.encode().unwrap();
        // term_count = 2 but the first delta yields ordinal 9.
        let mut shifted = Vec::new();
        shifted.extend_from_slice(&2u32.to_le_bytes());
        shifted.extend_from_slice(&3u32.to_le_bytes());
        put_zigzag(&mut shifted, 9);
        put_zigzag(&mut shifted, 0);
        put_zigzag(&mut shifted, -1);
        shifted.push(0);
        blocks.push(shifted);
        assert!(DvOrd::decode(&blocks).is_err());
    }

    #[test]
    fn dv_num_roundtrips_dense_and_sparse() {
        let dense = DvNum::from_optional(8, &[Some(10), Some(-2), Some(30)]);
        assert_eq!(dense.present, None);
        assert_eq!(DvNum::decode(&dense.encode().unwrap()).unwrap(), dense);

        let sparse = DvNum::from_optional(8, &[Some(10), None, Some(30), None]);
        assert!(sparse.present.is_some());
        assert_eq!(sparse.value(1), None);
        assert_eq!(sparse.value(2), Some(30));
        let decoded = DvNum::decode(&sparse.encode().unwrap()).unwrap();
        assert_eq!(decoded.values, sparse.values);
        assert_eq!(decoded.present, sparse.present);

        let wide = DvNum::new(16, vec![7, 9], None);
        let error = wide.encode().unwrap_err();
        assert!(error.to_string().contains("is not 1|2|4|8"), "{error}");
        assert_eq!(DvNum::new(2, vec![7, 9], None).value_width, 2);
    }

    #[test]
    fn dv_num_refuses_a_bad_width_and_a_short_block() {
        let bad = DvNum::new(3, vec![1], None);
        assert!(bad.encode().is_err());
        let mut blocks = DvNum::new(4, vec![1, 2], None).encode().unwrap();
        blocks[0].pop();
        assert!(DvNum::decode(&blocks).is_err());
    }

    #[test]
    fn dv_sorted_roundtrips_and_ranges() {
        let values: Vec<Option<u64>> = vec![Some(50), None, Some(10), Some(30), Some(10)];
        let sorted = DvSorted::from_optional(8, &values).unwrap();
        assert_eq!(sorted.len(), 4);
        assert_eq!(sorted.range(Some(10), Some(10)), vec![2, 4]);
        assert_eq!(sorted.range(Some(20), None), vec![3, 0]);
        assert_eq!(sorted.range(None, Some(10)), vec![2, 4]);
        let blocks = sorted.encode();
        assert_eq!(DvSorted::decode(&blocks).unwrap(), sorted);
    }

    #[test]
    fn dv_sorted_refuses_a_duplicate_and_a_bad_order() {
        let error = DvSorted::from_values(8, [(1, 5), (1, 5)]).unwrap_err();
        assert_eq!(error.code(), "sorted_duplicate");

        let sorted = DvSorted::from_values(8, [(0, 3), (1, 1)]).unwrap();
        let mut blocks = sorted.encode();
        // Swap the two entries' values so the column is out of order.
        let first = blocks[0].clone();
        let width = 8;
        let body = 5;
        blocks[0][body..body + width].copy_from_slice(&[0, 0, 0, 0, 0, 0, 0, 9]);
        blocks[0][body + width + 4..body + 2 * width + 4]
            .copy_from_slice(&[0, 0, 0, 0, 0, 0, 0, 1]);
        assert_ne!(first, blocks[0]);
        assert!(DvSorted::decode(&blocks).is_err());
    }

    #[test]
    fn dv_sorted_block_pruning_keeps_order_across_blocks() {
        let values: Vec<(u32, u64)> = (0..(VALUES_PER_BLOCK as u32 + 10))
            .map(|doc| (doc, u64::from(doc % 7)))
            .collect();
        let sorted = DvSorted::from_values(8, values).unwrap();
        let blocks = sorted.encode();
        assert_eq!(blocks.len(), 2);
        assert_eq!(DvSorted::decode(&blocks).unwrap(), sorted);
    }

    /// `T143`/`FR-OS-605`: the millisecond `date` column bytes are frozen. A
    /// nanos column built before and after this assertion cannot change them.
    #[test]
    fn date_millisecond_sorted_column_bytes_are_frozen() {
        let values = [Some(0i64), Some(1_000), Some(-1)];
        // Build the exact byte image the `date` arm writes: encoded millis at
        // width 8, sorted by (value, doc).
        let encoded: Vec<Option<u64>> = values
            .iter()
            .map(|value| value.map(crate::query::exec::encode_i64))
            .collect();
        let column = DvSorted::from_optional(8, &encoded).unwrap();
        let blocks = column.encode();
        let expected = vec![vec![
            8, 3, 0, 0, 0, // width, count
            0x7F, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 2, 0, 0, 0, // -1 @ doc 2
            0x80, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, // 0 @ doc 0
            0x80, 0, 0, 0, 0, 0, 0x03, 0xE8, 1, 0, 0, 0, // 1000 @ doc 1
        ]];
        assert_eq!(blocks, expected, "date millisecond bytes changed");

        // A nanos column is a separate value space and never touches the date
        // image above.
        let nanos =
            DvNanos::from_nanos(&[Some(1_000_000_000), None, Some(-1_000_000_000)]).unwrap();
        assert_eq!(nanos.nanos(0), Some(1_000_000_000));
        assert_eq!(nanos.nanos(2), Some(-1_000_000_000));
        assert_eq!(
            DvNanos::decode(&nanos.encode()).unwrap().column(),
            nanos.column()
        );
        assert_eq!(column.encode(), expected, "a nanos column changed date bytes");
    }

    #[test]
    fn dv_nanos_keeps_sub_millisecond_order_and_ranges() {
        let nanos = DvNanos::from_nanos(&[
            Some(1_000_000_500),
            Some(1_000_000_100),
            Some(1_000_000_900),
        ])
        .unwrap();
        let ordered: Vec<u32> = nanos
            .column()
            .entries
            .iter()
            .map(|entry| entry.doc)
            .collect();
        assert_eq!(ordered, vec![1, 0, 2], "nanosecond order, not millisecond");
        assert_eq!(
            nanos.range_nanos(Some(1_000_000_500), Some(1_000_000_900)),
            vec![0, 2]
        );
        // The bias matches the order-preserving encoding the rest of the crate
        // uses, so a promotion rule cannot disagree.
        for value in [i64::MIN, -1, 0, 1, i64::MAX] {
            assert_eq!(
                (value as u64) ^ DvNanos::BIAS,
                crate::query::exec::encode_i64(value)
            );
        }
    }
}
