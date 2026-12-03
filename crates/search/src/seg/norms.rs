//! Field-length norms (`T037`; `contracts/segment-format-v1.md` §5.3).
//!
//! One exact `u32` token count per doc, delta-encoded in doc order. The norm is
//! `1 / sqrt(max(1, length))` — no 256-entry quantization table (`R5`), which is
//! why BM25 here is close to, but not bit-identical with, Lucene (declared
//! tolerance, `021`/`023` `R18`).

use crate::seg::error::SegmentError;
use crate::seg::footer::{read_zigzag, put_zigzag, Cursor, MAX_DOCS_PER_BLOCK};
#[cfg(test)]
use crate::seg::footer::{put_uvarint, read_uvarint};

/// Doc lengths per block.
pub const NORMS_PER_BLOCK: usize = MAX_DOCS_PER_BLOCK;

/// Per-doc token counts of one field.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Norms {
    /// One `u32` per doc, in doc order.
    pub lengths: Vec<u32>,
}

impl Norms {
    pub fn new(lengths: Vec<u32>) -> Self {
        Self { lengths }
    }

    /// One length per doc, zero-filled for docs without the field.
    pub fn from_optional<T: Copy + Into<u32>>(lengths: &[Option<T>]) -> Self {
        Self {
            lengths: lengths
                .iter()
                .map(|length| length.map(|value| value.into()).unwrap_or(0))
                .collect(),
        }
    }

    pub fn doc_count(&self) -> u32 {
        self.lengths.len() as u32
    }

    pub fn length(&self, doc: u32) -> u32 {
        self.lengths.get(doc as usize).copied().unwrap_or(0)
    }

    /// `norm(d) = 1 / sqrt(max(1, length(d)))` (§5.3).
    pub fn norm(&self, doc: u32) -> f32 {
        let length = self.length(doc).max(1) as f32;
        1.0 / length.sqrt()
    }

    /// Total field length, used by `_field_caps`/stats.
    pub fn total_length(&self) -> u64 {
        self.lengths.iter().map(|length| u64::from(*length)).sum()
    }

    /// Encode into doc blocks of delta1 varints.
    pub fn encode(&self) -> Vec<Vec<u8>> {
        let mut blocks = Vec::new();
        for chunk in self.lengths.chunks(NORMS_PER_BLOCK) {
            let mut out = Vec::with_capacity(4 + chunk.len());
            out.extend_from_slice(&(chunk.len() as u32).to_le_bytes());
            let mut previous = 0i64;
            for length in chunk {
                let value = i64::from(*length);
                put_zigzag(&mut out, value - previous);
                previous = value;
            }
            blocks.push(out);
        }
        blocks
    }

    /// Decode blocks; `expected_docs` is checked against the decoded count.
    pub fn decode(blocks: &[Vec<u8>], expected_docs: u32) -> Result<Self, SegmentError> {
        let mut lengths = Vec::new();
        for block in blocks {
            let mut cursor = Cursor::new(block, "NORMS");
            let count = cursor.u32()? as usize;
            if count > NORMS_PER_BLOCK {
                return Err(SegmentError::corrupt(
                    "NORMS",
                    format!("block count {count} exceeds {NORMS_PER_BLOCK}"),
                ));
            }
            let body = &block[4..];
            let mut body_cursor = 0usize;
            let mut previous = 0i64;
            for _ in 0..count {
                let delta = read_zigzag(body, &mut body_cursor, "NORMS")?;
                let value = previous + delta;
                if value < 0 || value > i64::from(u32::MAX) {
                    return Err(SegmentError::corrupt(
                        "NORMS",
                        format!("decoded length {value} is out of range"),
                    ));
                }
                previous = value;
                lengths.push(value as u32);
            }
            if body_cursor != body.len() {
                return Err(SegmentError::corrupt(
                    "NORMS",
                    format!("{} trailing block bytes", body.len() - body_cursor),
                ));
            }
        }
        if lengths.len() as u32 != expected_docs {
            return Err(SegmentError::NormCount {
                field: String::new(),
                expected: expected_docs,
                found: lengths.len() as u32,
            });
        }
        Ok(Self { lengths })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lengths_roundtrip_and_the_norm_is_exact() {
        let norms = Norms::new(vec![1, 4, 9, 0, 100]);
        let blocks = norms.encode();
        assert_eq!(Norms::decode(&blocks, 5).unwrap(), norms);
        assert!((norms.norm(0) - 1.0).abs() < f32::EPSILON);
        assert!((norms.norm(1) - 0.5).abs() < f32::EPSILON);
        assert!((norms.norm(2) - 1.0 / 3.0).abs() < 1e-6);
        // A zero-length doc is treated as one token, never as a division by zero.
        assert!((norms.norm(3) - 1.0).abs() < f32::EPSILON);
        assert_eq!(norms.total_length(), 114);
    }

    #[test]
    fn a_count_that_disagrees_with_max_doc_is_refused() {
        let norms = Norms::new(vec![1, 2, 3]);
        let blocks = norms.encode();
        match Norms::decode(&blocks, 4).unwrap_err() {
            SegmentError::NormCount {
                expected, found, ..
            } => {
                assert_eq!(expected, 4);
                assert_eq!(found, 3);
            }
            other => panic!("expected NormCount, got {other:?}"),
        }
    }

    #[test]
    fn a_truncated_stream_is_refused() {
        let norms = Norms::new(vec![1, 2, 3]);
        let mut blocks = norms.encode();
        blocks[0].pop();
        assert!(Norms::decode(&blocks, 3).is_err());
    }

    #[test]
    fn blocks_split_at_the_doc_cap() {
        let norms = Norms::new((0..(NORMS_PER_BLOCK as u32 + 5)).map(|i| i % 7).collect());
        let blocks = norms.encode();
        assert_eq!(blocks.len(), 2);
        assert_eq!(Norms::decode(&blocks, norms.doc_count()).unwrap(), norms);
    }

    #[test]
    fn an_empty_column_decodes_to_no_norms() {
        let norms = Norms::new(Vec::new());
        assert_eq!(Norms::decode(&norms.encode(), 0).unwrap(), norms);
        assert_eq!(Norms::decode(&[], 0).unwrap(), norms);
        // A varint helper is exercised through the empty stream.
        let mut cursor = 0;
        assert!(read_uvarint(&[], &mut cursor, "NORMS").is_err());
        let mut out = Vec::new();
        put_uvarint(&mut out, 300);
        let mut cursor = 0;
        assert_eq!(read_uvarint(&out, &mut cursor, "NORMS").unwrap(), 300);
        let mut out = Vec::new();
        put_zigzag(&mut out, -7);
        let mut cursor = 0;
        assert_eq!(read_zigzag(&out, &mut cursor, "NORMS").unwrap(), -7);
    }
}
