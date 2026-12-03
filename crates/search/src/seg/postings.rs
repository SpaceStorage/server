//! Postings: doc-id deltas, term frequency, positions and the dense
//! `roaring` filter form (`T035`; `contracts/segment-format-v1.md` §5.2).
//!
//! One term's postings is a run of doc blocks of at most
//! [`MAX_DOCS_PER_BLOCK`] docs. The block payload is
//! `doc_count ‖ delta1 doc ids ‖ freqs (iff FREQS) ‖ per-doc positions (iff
//! POSITIONS) ‖ per-doc offsets (iff OFFSETS)`, exactly as the contract states,
//! with the logical column order the stream order.
//!
//! `index_options` selects the columns: `docs` → ids only, `freqs` → ids +
//! freqs, `positions` → + positions, `offsets` → + offsets. A section whose
//! flags disagree with its streams is [`SegmentError::PostingsShape`].

use roaring::RoaringBitmap;

use crate::seg::error::SegmentError;
use crate::seg::footer::{read_uvarint, put_uvarint, put_zigzag, read_zigzag, MAX_DOCS_PER_BLOCK};

/// One document's posting.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Posting {
    pub doc: u32,
    pub freq: u32,
    pub positions: Vec<u32>,
    /// Byte offsets `(start, end)` when the field records them.
    pub offsets: Vec<(u32, u32)>,
}

/// One term and its postings, already in doc order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TermPostings {
    pub term: Vec<u8>,
    pub postings: Vec<Posting>,
}

impl TermPostings {
    pub fn doc_freq(&self) -> u32 {
        self.postings.len() as u32
    }

    pub fn total_term_freq(&self) -> u64 {
        self.postings.iter().map(|posting| u64::from(posting.freq)).sum()
    }
}

/// Which posting columns the field records (`index_options`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PostingsShape {
    pub freqs: bool,
    pub positions: bool,
    pub offsets: bool,
}

impl PostingsShape {
    /// The shape `index_options` selects.
    pub fn from_index_options(options: &str) -> Self {
        match options {
            "positions" => Self {
                freqs: true,
                positions: true,
                offsets: false,
            },
            "offsets" => Self {
                freqs: true,
                positions: true,
                offsets: true,
            },
            // `docs` and the default `freqs`.
            "docs" => Self::default(),
            _ => Self {
                freqs: true,
                positions: false,
                offsets: false,
            },
        }
    }
}

/// Encode one term's postings into doc blocks (§5.2).
pub fn encode(
    postings: &[Posting],
    shape: PostingsShape,
    max_doc: u32,
) -> Result<Vec<Vec<u8>>, SegmentError> {
    let mut blocks = Vec::new();
    for chunk in postings.chunks(MAX_DOCS_PER_BLOCK) {
        blocks.push(encode_block(chunk, shape, max_doc)?);
    }
    Ok(blocks)
}

fn encode_block(
    postings: &[Posting],
    shape: PostingsShape,
    max_doc: u32,
) -> Result<Vec<u8>, SegmentError> {
    let mut out = Vec::with_capacity(16 + postings.len() * 4);
    out.extend_from_slice(&(postings.len() as u16).to_le_bytes());
    let mut previous_doc = 0u32;
    for (index, posting) in postings.iter().enumerate() {
        if posting.doc >= max_doc {
            return Err(SegmentError::invalid(format!(
                "doc id {} is outside 0..{max_doc}",
                posting.doc
            )));
        }
        if index > 0 && posting.doc <= previous_doc {
            // Doc order is strictly ascending with no duplicates.
            return Err(SegmentError::invalid(format!(
                "postings for doc {} are not in ascending order",
                posting.doc
            )));
        }
        let delta = posting.doc - previous_doc;
        put_uvarint(&mut out, u64::from(delta));
        previous_doc = posting.doc;
    }
    if shape.freqs {
        for posting in postings {
            if posting.freq == 0 {
                return Err(SegmentError::PostingsShape {
                    field: String::new(),
                    detail: "FREQS is set but a posting has freq 0".into(),
                });
            }
            put_uvarint(&mut out, u64::from(posting.freq));
        }
    }
    if shape.positions {
        for posting in postings {
            put_uvarint(&mut out, posting.positions.len() as u64);
            let mut previous = 0u32;
            for position in &posting.positions {
                put_zigzag(&mut out, i64::from(*position) - i64::from(previous));
                previous = *position;
            }
        }
    }
    if shape.offsets {
        for posting in postings {
            put_uvarint(&mut out, posting.offsets.len() as u64);
            for (start, end) in &posting.offsets {
                put_zigzag(&mut out, i64::from(*start));
                put_zigzag(&mut out, i64::from(*end) - i64::from(*start));
            }
        }
    }
    Ok(out)
}

/// Decode the blocks of one term's postings.
pub fn decode(blocks: &[Vec<u8>], shape: PostingsShape) -> Result<Vec<Posting>, SegmentError> {
    let mut postings = Vec::new();
    for block in blocks {
        let mut cursor = 0usize;
        if block.len() < 2 {
            return Err(SegmentError::PostingsShape {
                field: String::new(),
                detail: "doc block is shorter than its u16 doc_count".into(),
            });
        }
        let count = u16::from_le_bytes([block[0], block[1]]) as usize;
        cursor += 2;
        if count > MAX_DOCS_PER_BLOCK {
            return Err(SegmentError::PostingsShape {
                field: String::new(),
                detail: format!("doc_count {count} exceeds {MAX_DOCS_PER_BLOCK}"),
            });
        }
        let mut docs = Vec::with_capacity(count);
        let mut doc = 0u32;
        for _ in 0..count {
            let delta = read_uvarint(block, &mut cursor, "POSTINGS")?;
            doc = doc
                .checked_add(
                    u32::try_from(delta).map_err(|_| SegmentError::PostingsShape {
                        field: String::new(),
                        detail: "doc delta exceeds u32".into(),
                    })?,
                )
                .ok_or_else(|| SegmentError::PostingsShape {
                    field: String::new(),
                    detail: "doc id overflow".into(),
                })?;
            docs.push(doc);
        }
        let mut freqs = vec![1u32; count];
        if shape.freqs {
            for slot in &mut freqs {
                let freq = read_uvarint(block, &mut cursor, "POSTINGS")?;
                if freq == 0 {
                    return Err(SegmentError::PostingsShape {
                        field: String::new(),
                        detail: "FREQS is set but a decoded freq is 0".into(),
                    });
                }
                *slot = u32::try_from(freq).map_err(|_| SegmentError::PostingsShape {
                    field: String::new(),
                    detail: "freq exceeds u32".into(),
                })?;
            }
        }
        let mut positions = vec![Vec::new(); count];
        if shape.positions {
            for slot in &mut positions {
                let position_count = read_uvarint(block, &mut cursor, "POSTINGS")? as usize;
                let mut position = 0i64;
                for _ in 0..position_count {
                    position += read_zigzag(block, &mut cursor, "POSTINGS")?;
                    if position < 0 {
                        return Err(SegmentError::PostingsShape {
                            field: String::new(),
                            detail: "negative position".into(),
                        });
                    }
                    slot.push(position as u32);
                }
            }
        }
        let mut offsets = vec![Vec::new(); count];
        if shape.offsets {
            for slot in &mut offsets {
                let offset_count = read_uvarint(block, &mut cursor, "POSTINGS")? as usize;
                for _ in 0..offset_count {
                    let start = read_zigzag(block, &mut cursor, "POSTINGS")?;
                    let len = read_zigzag(block, &mut cursor, "POSTINGS")?;
                    if start < 0 || len < 0 {
                        return Err(SegmentError::PostingsShape {
                            field: String::new(),
                            detail: "negative byte offset".into(),
                        });
                    }
                    slot.push((start as u32, (start + len) as u32));
                }
            }
        }
        if cursor != block.len() {
            return Err(SegmentError::PostingsShape {
                field: String::new(),
                detail: format!(
                    "{} trailing bytes after the declared streams",
                    block.len() - cursor
                ),
            });
        }
        for index in 0..count {
            postings.push(Posting {
                doc: docs[index],
                freq: freqs[index],
                positions: std::mem::take(&mut positions[index]),
                offsets: std::mem::take(&mut offsets[index]),
            });
        }
    }
    Ok(postings)
}

/// The `roaring` form used for dense filters (`T035`; `FR-OS-1721`).
///
/// A dense filter (`terms`/`ids` on a low-cardinality field, or a live set) is a
/// bitmap, not a doc-id stream: membership is O(1) and the set is one compact
/// serialized blob rather than a delta stream re-walked per request.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DenseDocSet {
    pub docs: RoaringBitmap,
}

impl DenseDocSet {
    pub fn from_postings(postings: &[Posting]) -> Self {
        Self {
            docs: postings.iter().map(|posting| posting.doc).collect(),
        }
    }

    pub fn contains(&self, doc: u32) -> bool {
        self.docs.contains(doc)
    }

    pub fn len(&self) -> u64 {
        self.docs.len()
    }

    pub fn is_empty(&self) -> bool {
        self.docs.is_empty()
    }

    /// Serialize (`RoaringBitmap::serialize_into`).
    pub fn encode(&self) -> Result<Vec<u8>, SegmentError> {
        let mut out = Vec::new();
        self.docs
            .serialize_into(&mut out)
            .map_err(|error| SegmentError::corrupt("POSTINGS", format!("roaring encode: {error}")))?;
        Ok(out)
    }

    /// Deserialize; a corrupt bitmap is a named refusal, never an empty set.
    pub fn decode(bytes: &[u8]) -> Result<Self, SegmentError> {
        let docs = RoaringBitmap::deserialize_from(bytes).map_err(|error| {
            SegmentError::corrupt("POSTINGS", format!("roaring decode: {error}"))
        })?;
        Ok(Self { docs })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn postings() -> Vec<Posting> {
        vec![
            Posting {
                doc: 0,
                freq: 2,
                positions: vec![0, 3],
                offsets: vec![(0, 4), (8, 12)],
            },
            Posting {
                doc: 3,
                freq: 1,
                positions: vec![7],
                offsets: vec![(20, 25)],
            },
            Posting {
                doc: 4_096,
                freq: 1,
                positions: vec![1],
                offsets: vec![(30, 31)],
            },
        ]
    }

    #[test]
    fn ids_freqs_positions_and_offsets_roundtrip() {
        let shape = PostingsShape {
            freqs: true,
            positions: true,
            offsets: true,
        };
        let blocks = encode(&postings(), shape, 100_000).unwrap();
        // Three postings fit one doc block; the 4 096-doc cap splits later.
        assert_eq!(blocks.len(), 1);
        let decoded = decode(&blocks, shape).unwrap();
        assert_eq!(decoded, postings());
    }

    #[test]
    fn the_doc_block_cap_splits_one_term_across_blocks() {
        let many: Vec<Posting> = (0..(MAX_DOCS_PER_BLOCK + 1) as u32)
            .map(|doc| Posting {
                doc,
                freq: 1,
                ..Posting::default()
            })
            .collect();
        let blocks = encode(&many, PostingsShape::default(), u32::MAX).unwrap();
        assert_eq!(blocks.len(), 2);
        assert_eq!(decode(&blocks, PostingsShape::default()).unwrap(), many);
    }

    #[test]
    fn docs_only_shape_roundtrips() {
        let docs: Vec<Posting> = postings()
            .into_iter()
            .map(|posting| Posting {
                doc: posting.doc,
                freq: 1,
                ..Posting::default()
            })
            .collect();
        let blocks = encode(&docs, PostingsShape::default(), 100_000).unwrap();
        let decoded = decode(&blocks, PostingsShape::default()).unwrap();
        assert_eq!(decoded, docs);
    }

    #[test]
    fn a_shape_that_disagrees_with_the_streams_is_refused() {
        let shape = PostingsShape {
            freqs: true,
            positions: false,
            offsets: false,
        };
        let blocks = encode(&postings(), shape, 100_000).unwrap();
        // Decoding with positions expected finds trailing bytes.
        let error = decode(
            &blocks,
            PostingsShape {
                freqs: true,
                positions: true,
                offsets: false,
            },
        )
        .unwrap_err();
        // Either the stream is too short for the expected shape or the trailing
        // bytes prove the disagreement; both are the same refusal class.
        assert!(
            matches!(error.code(), "postings_shape_invalid" | "truncated_segment"),
            "{error}"
        );

        // A zero freq under FREQS is refused at write time.
        let mut bad = postings();
        bad[0].freq = 0;
        let error = encode(&bad, shape, 100_000).unwrap_err();
        assert_eq!(error.code(), "postings_shape_invalid");
    }

    #[test]
    fn a_truncated_block_is_refused() {
        let shape = PostingsShape::default();
        let blocks = encode(&postings(), shape, 100_000).unwrap();
        let mut block = blocks[0].clone();
        block.truncate(block.len() - 1);
        let error = decode(&[block], shape).unwrap_err();
        assert!(error.is_refusal(), "{error}");
    }

    #[test]
    fn a_doc_id_outside_max_doc_is_refused_at_write_time() {
        let error = encode(&postings(), PostingsShape::default(), 3).unwrap_err();
        assert!(error.to_string().contains("outside 0..3"), "{error}");
    }

    #[test]
    fn the_dense_roaring_form_roundtrips() {
        let set = DenseDocSet::from_postings(&postings());
        assert_eq!(set.len(), 3);
        assert!(set.contains(4_096));
        assert!(!set.contains(1));
        let bytes = set.encode().unwrap();
        assert_eq!(DenseDocSet::decode(&bytes).unwrap(), set);
        assert!(DenseDocSet::decode(&bytes[..bytes.len() / 2]).is_err());
    }
}
