//! `VECTOR` — the dense per-doc vector column of one `knn_vector` field
//! (`T130`; `contracts/segment-format-v1.md` §4, section id 15).
//!
//! The vector values live in their own field-scoped section, **never** inside
//! `_source`: `_source` keeps the client's bytes verbatim and the projection
//! layer reads this column instead (`FR-OS-801`, `FR-OS-1707`). A column is
//! fixed-dimension for the whole field, so `dims` is written once per block and
//! a decode that finds two different dimensions is a named refusal rather than
//! a reinterpretation.
//!
//! Blocks hold at most [`VECTORS_PER_BLOCK`] docs and are self-describing
//! (`dims`, `count`, then `(doc, values…)` per entry), so a reader can skip a
//! block without decoding its floats.

use crate::seg::error::SegmentError;
use crate::seg::footer::{Cursor, MAX_DOCS_PER_BLOCK};

/// Docs per `VECTOR` block.
pub const VECTORS_PER_BLOCK: usize = MAX_DOCS_PER_BLOCK;

const SECTION: &str = "VECTOR";

/// The dense vectors of one field in one segment, in doc order.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct VectorColumn {
    /// Every vector in the column has exactly this many components.
    pub dims: u32,
    /// `(doc_id, values)`, strictly ascending by doc id.
    pub entries: Vec<(u32, Vec<f32>)>,
}

impl VectorColumn {
    /// An empty column of `dims` components.
    pub fn empty(dims: u32) -> Self {
        Self {
            dims,
            entries: Vec::new(),
        }
    }

    /// Build from `(doc_id, values)`, sorting by doc and refusing a duplicate
    /// doc, a zero dimension or a value whose width disagrees with `dims`.
    pub fn from_entries(
        dims: u32,
        entries: impl IntoIterator<Item = (u32, Vec<f32>)>,
    ) -> Result<Self, SegmentError> {
        if dims == 0 {
            return Err(SegmentError::invalid(
                "a VECTOR column needs a positive dimension".to_string(),
            ));
        }
        let mut entries: Vec<(u32, Vec<f32>)> = entries.into_iter().collect();
        entries.sort_by_key(|(doc, _)| *doc);
        for pair in entries.windows(2) {
            if pair[0].0 == pair[1].0 {
                return Err(SegmentError::invalid(format!(
                    "VECTOR document [{}] appears twice",
                    pair[0].0
                )));
            }
        }
        for (doc, values) in &entries {
            if values.len() != dims as usize {
                return Err(SegmentError::invalid(format!(
                    "VECTOR document [{doc}] has {} components, the field declares {dims}",
                    values.len()
                )));
            }
            if values.iter().any(|value| !value.is_finite()) {
                return Err(SegmentError::invalid(format!(
                    "VECTOR document [{doc}] carries a non-finite component"
                )));
            }
        }
        Ok(Self { dims, entries })
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The vector of one doc, `None` when the doc has no value.
    pub fn get(&self, doc: u32) -> Option<&[f32]> {
        self.entries
            .binary_search_by_key(&doc, |(entry_doc, _)| *entry_doc)
            .ok()
            .map(|at| self.entries[at].1.as_slice())
    }

    pub fn encode(&self) -> Vec<Vec<u8>> {
        let mut blocks = Vec::new();
        for chunk in self.entries.chunks(VECTORS_PER_BLOCK) {
            let mut out = Vec::with_capacity(8 + chunk.len() * (4 + self.dims as usize * 4));
            out.extend_from_slice(&self.dims.to_le_bytes());
            out.extend_from_slice(&(chunk.len() as u32).to_le_bytes());
            for (doc, values) in chunk {
                out.extend_from_slice(&doc.to_le_bytes());
                for value in values {
                    out.extend_from_slice(&value.to_le_bytes());
                }
            }
            blocks.push(out);
        }
        blocks
    }

    pub fn decode(blocks: &[Vec<u8>]) -> Result<Self, SegmentError> {
        let mut dims = 0u32;
        let mut entries: Vec<(u32, Vec<f32>)> = Vec::new();
        for block in blocks {
            let mut cursor = Cursor::new(block, SECTION);
            let block_dims = cursor.u32()?;
            if block_dims == 0 {
                return Err(SegmentError::corrupt(SECTION, "block declares zero dimensions"));
            }
            if dims == 0 {
                dims = block_dims;
            } else if dims != block_dims {
                return Err(SegmentError::corrupt(
                    SECTION,
                    format!("block dims {block_dims} != {dims}"),
                ));
            }
            let count = cursor.u32()? as usize;
            if count > VECTORS_PER_BLOCK {
                return Err(SegmentError::corrupt(
                    SECTION,
                    format!("block entry_count {count} exceeds {VECTORS_PER_BLOCK}"),
                ));
            }
            let mut values = vec![0f32; block_dims as usize];
            for _ in 0..count {
                let doc = cursor.u32()?;
                for slot in values.iter_mut() {
                    let raw = cursor.bytes(4)?;
                    *slot = f32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]);
                }
                if entries.last().is_some_and(|(last, _)| *last >= doc) {
                    return Err(SegmentError::corrupt(
                        SECTION,
                        "entries are not in strictly ascending doc order",
                    ));
                }
                entries.push((doc, values.clone()));
            }
            if !cursor.is_empty() {
                return Err(SegmentError::corrupt(
                    SECTION,
                    format!("{} trailing block bytes", cursor.remaining()),
                ));
            }
        }
        if dims == 0 {
            // No blocks is an empty column; a column without a dimension is
            // only reachable through `Default` and carries no entries.
            return Ok(Self::default());
        }
        Ok(Self { dims, entries })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn column() -> VectorColumn {
        VectorColumn::from_entries(
            3,
            [
                (0, vec![1.0, 0.0, 0.0]),
                (2, vec![0.0, 1.5, -2.0]),
                (5, vec![0.25, 0.5, 0.75]),
            ],
        )
        .unwrap()
    }

    #[test]
    fn vectors_roundtrip_verbatim_and_in_doc_order() {
        let data = column();
        assert_eq!(data.len(), 3);
        assert_eq!(data.get(2).unwrap(), [0.0, 1.5, -2.0]);
        assert_eq!(data.get(1), None);
        let blocks = data.encode();
        assert_eq!(VectorColumn::decode(&blocks).unwrap(), data);
    }

    #[test]
    fn a_wrong_width_and_a_duplicate_doc_are_refused() {
        let error = VectorColumn::from_entries(2, [(0, vec![1.0, 2.0, 3.0])]).unwrap_err();
        assert!(error.to_string().contains("the field declares 2"), "{error}");

        let error =
            VectorColumn::from_entries(2, [(1, vec![1.0, 2.0]), (1, vec![3.0, 4.0])]).unwrap_err();
        assert!(error.to_string().contains("appears twice"), "{error}");

        let error = VectorColumn::from_entries(2, [(0, vec![f32::NAN, 1.0])]).unwrap_err();
        assert!(error.to_string().contains("non-finite"), "{error}");
    }

    #[test]
    fn a_truncated_block_is_refused() {
        let data = column();
        let mut blocks = data.encode();
        blocks[0].truncate(14);
        assert!(VectorColumn::decode(&blocks).unwrap_err().is_refusal());
    }

    #[test]
    fn blocks_are_capped_and_split_cleanly() {
        let entries: Vec<(u32, Vec<f32>)> = (0..(VECTORS_PER_BLOCK as u32 + 1))
            .map(|doc| (doc, vec![doc as f32, 1.0, 2.0]))
            .collect();
        let data = VectorColumn::from_entries(3, entries).unwrap();
        let blocks = data.encode();
        assert_eq!(blocks.len(), 2);
        assert_eq!(VectorColumn::decode(&blocks).unwrap(), data);
    }
}
