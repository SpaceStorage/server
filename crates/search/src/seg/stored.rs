//! Stored `_source` (`T037`; `contracts/segment-format-v1.md` §5.7).
//!
//! Entries are doc-id ascending and carry the verbatim `_source` bytes the
//! client sent. The bytes are never rewritten: `_source` filtering is applied
//! after decode (`FR-OS-313`). The payload is compressed once by the section's
//! `SSB1` block codec (`encode → assemble → compress → encrypt → store`), which
//! is what "compressed `_source`" means — a second per-entry compression would
//! only cost CPU.

use crate::seg::error::SegmentError;
use crate::seg::footer::{Cursor, MAX_DOCS_PER_BLOCK};

/// Decoder cap for one legacy STORED block (`contracts/segment-format-v1.md`
/// §5.7). The writer below is stricter: it starts a new block at
/// [`STORED_BLOCK_MAX_DOCS`] docs or [`STORED_BLOCK_MAX_BYTES`] uncompressed
/// bytes, whichever comes first, so a page read never has to decompress a
/// whole segment's stored column.
pub const ENTRIES_PER_BLOCK: usize = MAX_DOCS_PER_BLOCK;

/// Maximum docs written into one STORED block (`research.md` R2 block table).
pub const STORED_BLOCK_MAX_DOCS: usize = 256;
/// Maximum uncompressed payload of one STORED block, unless a single entry is
/// larger than this on its own (`research.md` R2 block table).
pub const STORED_BLOCK_MAX_BYTES: usize = 64 * 1024;

/// One encoded STORED block plus its `CHUNK_INDEX` metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredBlock {
    /// First doc id in this block (`CHUNK_INDEX` key ordinal).
    pub first_doc: u32,
    pub entry_count: u32,
    pub payload: Vec<u8>,
}

/// The stored document bytes of one segment, in doc order.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct StoredFields {
    /// `(doc_id, bytes)`, ascending by doc id.
    pub entries: Vec<(u32, Vec<u8>)>,
}

impl StoredFields {
    pub fn new() -> Self {
        Self::default()
    }

    /// Build from `(doc_id, bytes)`, sorting and refusing a duplicate doc id.
    pub fn from_entries(
        entries: impl IntoIterator<Item = (u32, Vec<u8>)>,
    ) -> Result<Self, SegmentError> {
        let mut entries: Vec<(u32, Vec<u8>)> = entries.into_iter().collect();
        entries.sort_by_key(|(doc, _)| *doc);
        for pair in entries.windows(2) {
            if pair[0].0 == pair[1].0 {
                return Err(SegmentError::invalid(format!(
                    "stored document [{}] appears twice",
                    pair[0].0
                )));
            }
        }
        Ok(Self { entries })
    }

    pub fn insert(&mut self, doc: u32, bytes: Vec<u8>) -> Result<(), SegmentError> {
        match self.entries.binary_search_by_key(&doc, |(entry_doc, _)| *entry_doc) {
            Ok(_) => Err(SegmentError::invalid(format!(
                "stored document [{doc}] appears twice"
            ))),
            Err(at) => {
                self.entries.insert(at, (doc, bytes));
                Ok(())
            }
        }
    }

    pub fn get(&self, doc: u32) -> Option<&[u8]> {
        self.entries
            .binary_search_by_key(&doc, |(entry_doc, _)| *entry_doc)
            .ok()
            .map(|at| self.entries[at].1.as_slice())
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Encode into bounded blocks with `(first_doc, entry_count, payload)`
    /// metadata so the writer can populate `CHUNK_INDEX` for `STORED`.
    pub fn encode_blocks(&self) -> Vec<StoredBlock> {
        let mut blocks = Vec::new();
        let mut out: Vec<u8> = Vec::new();
        let mut count = 0usize;
        let mut first_doc = 0u32;
        for (doc, bytes) in &self.entries {
            let entry_len = 8 + bytes.len();
            if count > 0
                && (count >= STORED_BLOCK_MAX_DOCS
                    || out.len() + entry_len > STORED_BLOCK_MAX_BYTES)
            {
                out[0..4].copy_from_slice(&(count as u32).to_le_bytes());
                blocks.push(StoredBlock {
                    first_doc,
                    entry_count: count as u32,
                    payload: std::mem::take(&mut out),
                });
                count = 0;
            }
            if count == 0 {
                first_doc = *doc;
                out.extend_from_slice(&0u32.to_le_bytes());
            }
            out.extend_from_slice(&doc.to_le_bytes());
            out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
            out.extend_from_slice(bytes);
            count += 1;
        }
        if count > 0 {
            out[0..4].copy_from_slice(&(count as u32).to_le_bytes());
            blocks.push(StoredBlock {
                first_doc,
                entry_count: count as u32,
                payload: out,
            });
        }
        blocks
    }

    pub fn encode(&self) -> Vec<Vec<u8>> {
        self.encode_blocks()
            .into_iter()
            .map(|block| block.payload)
            .collect()
    }

    /// Load one document's stored `_source` without decoding every entry in the block.
    ///
    /// Still validates the block shape (entry cap, strictly ascending doc ids,
    /// no trailing bytes) so a corrupt block is a named refusal even though the
    /// full segment is not decoded.
    pub fn read_doc_from_blocks(blocks: &[Vec<u8>], doc: u32) -> Result<Option<Vec<u8>>, SegmentError> {
        let mut last_doc: Option<u32> = None;
        for block in blocks {
            let mut cursor = Cursor::new(block, "STORED");
            let count = cursor.u32()? as usize;
            if count > ENTRIES_PER_BLOCK {
                return Err(SegmentError::corrupt(
                    "STORED",
                    format!("block entry_count {count} exceeds {ENTRIES_PER_BLOCK}"),
                ));
            }
            let mut found = None;
            for _ in 0..count {
                let entry_doc = cursor.u32()?;
                if last_doc.is_some_and(|last| last >= entry_doc) {
                    return Err(SegmentError::corrupt(
                        "STORED",
                        "entries are not in strictly ascending doc order",
                    ));
                }
                last_doc = Some(entry_doc);
                let len = cursor.u32()? as usize;
                if entry_doc == doc {
                    found = Some(cursor.bytes(len)?.to_vec());
                } else {
                    let _ = cursor.bytes(len)?;
                }
            }
            if !cursor.is_empty() {
                return Err(SegmentError::corrupt(
                    "STORED",
                    format!("{} trailing block bytes", cursor.remaining()),
                ));
            }
            if found.is_some() {
                return Ok(found);
            }
        }
        Ok(None)
    }

    pub fn decode(blocks: &[Vec<u8>]) -> Result<Self, SegmentError> {
        let mut entries = Vec::new();
        for block in blocks {
            let mut cursor = Cursor::new(block, "STORED");
            let count = cursor.u32()? as usize;
            if count > ENTRIES_PER_BLOCK {
                return Err(SegmentError::corrupt(
                    "STORED",
                    format!("block entry_count {count} exceeds {ENTRIES_PER_BLOCK}"),
                ));
            }
            for _ in 0..count {
                let doc = cursor.u32()?;
                let len = cursor.u32()? as usize;
                let bytes = cursor.bytes(len)?.to_vec();
                if entries
                    .last()
                    .is_some_and(|(last, _): &(u32, Vec<u8>)| *last >= doc)
                {
                    return Err(SegmentError::corrupt(
                        "STORED",
                        "entries are not in strictly ascending doc order",
                    ));
                }
                entries.push((doc, bytes));
            }
            if !cursor.is_empty() {
                return Err(SegmentError::corrupt(
                    "STORED",
                    format!("{} trailing block bytes", cursor.remaining()),
                ));
            }
        }
        Ok(Self { entries })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stored() -> StoredFields {
        StoredFields::from_entries([
            (3, br#"{"title":"gamma"}"#.to_vec()),
            (0, br#"{"title":"alpha","n":1}"#.to_vec()),
            (7, br#"{"nested":{"a":[1,2]}}"#.to_vec()),
        ])
        .unwrap()
    }

    #[test]
    fn source_bytes_roundtrip_verbatim() {
        let data = stored();
        assert_eq!(data.len(), 3);
        assert_eq!(data.get(0).unwrap(), br#"{"title":"alpha","n":1}"#);
        assert_eq!(data.get(1), None);
        let blocks = data.encode();
        assert_eq!(StoredFields::decode(&blocks).unwrap(), data);
    }

    #[test]
    fn a_duplicate_doc_is_refused() {
        let error = StoredFields::from_entries([(1, b"a".to_vec()), (1, b"b".to_vec())]).unwrap_err();
        assert!(error.to_string().contains("appears twice"), "{error}");
    }

    #[test]
    fn a_truncated_entry_is_refused() {
        let data = stored();
        let mut blocks = data.encode();
        blocks[0].truncate(12);
        let error = StoredFields::decode(&blocks).unwrap_err();
        assert!(error.is_refusal(), "{error}");
        let error = StoredFields::read_doc_from_blocks(&blocks, 0).unwrap_err();
        assert!(error.is_refusal(), "{error}");
    }

    #[test]
    fn a_non_ascending_or_trailing_block_is_refused_on_read() {
        let data = StoredFields::from_entries([(0, b"a".to_vec()), (1, b"b".to_vec())]).unwrap();
        let blocks = data.encode();
        let mut out_of_order = blocks[0].clone();
        out_of_order[4..8].copy_from_slice(&1u32.to_le_bytes());
        let error = StoredFields::read_doc_from_blocks(&[out_of_order], 0).unwrap_err();
        assert!(error.is_refusal(), "{error}");

        let mut trailing = blocks[0].clone();
        trailing.push(0);
        let error = StoredFields::read_doc_from_blocks(&[trailing], 0).unwrap_err();
        assert!(error.is_refusal(), "{error}");
    }

    #[test]
    fn blocks_are_capped_and_split_cleanly() {
        let entries: Vec<(u32, Vec<u8>)> = (0..(STORED_BLOCK_MAX_DOCS as u32 + 1))
            .map(|doc| (doc, vec![doc as u8]))
            .collect();
        let data = StoredFields::from_entries(entries).unwrap();
        let blocks = data.encode_blocks();
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0].first_doc, 0);
        assert_eq!(blocks[0].entry_count as usize, STORED_BLOCK_MAX_DOCS);
        assert_eq!(blocks[1].first_doc, STORED_BLOCK_MAX_DOCS as u32);
        assert_eq!(blocks[1].entry_count, 1);
        let payloads: Vec<Vec<u8>> = blocks.into_iter().map(|block| block.payload).collect();
        assert_eq!(StoredFields::decode(&payloads).unwrap(), data);
    }

    #[test]
    fn large_entries_get_their_own_block() {
        let big = vec![b'x'; STORED_BLOCK_MAX_BYTES + 1];
        let data = StoredFields::from_entries([
            (0, big.clone()),
            (1, b"small".to_vec()),
        ])
        .unwrap();
        let blocks = data.encode_blocks();
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0].first_doc, 0);
        assert_eq!(blocks[0].entry_count, 1);
        assert_eq!(blocks[1].first_doc, 1);
        assert_eq!(blocks[1].entry_count, 1);
    }
}
