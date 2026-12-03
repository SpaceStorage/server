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

/// Stored entries per block.
pub const ENTRIES_PER_BLOCK: usize = MAX_DOCS_PER_BLOCK;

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

    pub fn encode(&self) -> Vec<Vec<u8>> {
        let mut blocks = Vec::new();
        for chunk in self.entries.chunks(ENTRIES_PER_BLOCK) {
            let mut out = Vec::with_capacity(4 + chunk.len() * 8);
            out.extend_from_slice(&(chunk.len() as u32).to_le_bytes());
            for (doc, bytes) in chunk {
                out.extend_from_slice(&doc.to_le_bytes());
                out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
                out.extend_from_slice(bytes);
            }
            blocks.push(out);
        }
        blocks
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
    }

    #[test]
    fn blocks_are_capped_and_split_cleanly() {
        let entries: Vec<(u32, Vec<u8>)> = (0..(ENTRIES_PER_BLOCK as u32 + 1))
            .map(|doc| (doc, vec![doc as u8]))
            .collect();
        let data = StoredFields::from_entries(entries).unwrap();
        let blocks = data.encode();
        assert_eq!(blocks.len(), 2);
        assert_eq!(StoredFields::decode(&blocks).unwrap(), data);
    }
}
