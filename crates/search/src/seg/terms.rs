//! The front-coded term dictionary (`T034`; `contracts/segment-format-v1.md`
//! §5.1).
//!
//! Terms are byte-lexicographic (`Vec<u8>` order), never locale collation, in
//! blocks of at most [`TERMS_PER_BLOCK`] terms or [`TERM_BYTES_PER_BLOCK`] term
//! bytes. Each block is front-coded against the previous term and carries the
//! dense `term_ord`, the absolute postings offset and the doc frequency, so a
//! term lookup decodes one block and needs no second table.
//!
//! The sparse `CHUNK_INDEX` row for `TERMS` is the first four bytes of the
//! block's first term, big-endian, so a prefix lookup binary-searches the block
//! directory and then scans one block.

use crate::seg::error::SegmentError;
use crate::seg::footer::{Cursor, TypeId};

/// Maximum terms per block (§5.1).
pub const TERMS_PER_BLOCK: usize = 128;
/// Maximum term bytes per block (§5.1).
pub const TERM_BYTES_PER_BLOCK: usize = 4 * 1024;
/// The sparse prefix width recorded per block (§5.1).
pub const TERM_PREFIX_LEN: usize = 4;
/// A suffix length is a `u8`, so a single term is at most 255 bytes.
pub const MAX_TERM_LEN: usize = u8::MAX as usize;

/// One dictionary entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Term {
    /// The term bytes, byte-lexicographic.
    pub term: Vec<u8>,
    /// Dense, 0-based, stable within the segment.
    pub term_ord: u32,
    /// Absolute file offset of the term's first postings block.
    pub postings_off: u64,
    pub doc_freq: u32,
}

/// The whole term dictionary of one field.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TermsData {
    /// Ascending by `term`; ordinals are the positions in this vector.
    pub terms: Vec<Term>,
}

/// The blocks and sparse keys [`TermsData::encode`] produces.
#[derive(Debug, Clone, Default)]
pub struct EncodedTerms {
    pub blocks: Vec<Vec<u8>>,
    /// `(first_term_prefix, term_count)` per block, for `CHUNK_INDEX`.
    pub sparse: Vec<(u32, u64)>,
}

impl TermsData {
    /// Build a dictionary from `(term, postings_off, doc_freq)` triples. The
    /// input is sorted and ordinals are assigned densely.
    pub fn from_entries(
        entries: impl IntoIterator<Item = (Vec<u8>, u64, u32)>,
    ) -> Result<Self, SegmentError> {
        let mut entries: Vec<(Vec<u8>, u64, u32)> = entries.into_iter().collect();
        entries.sort_by(|left, right| left.0.cmp(&right.0));
        let mut terms = Vec::with_capacity(entries.len());
        for (position, (term, postings_off, doc_freq)) in entries.into_iter().enumerate() {
            if term.len() > MAX_TERM_LEN {
                return Err(SegmentError::invalid(format!(
                    "term of {} bytes exceeds the {MAX_TERM_LEN}-byte suffix limit",
                    term.len()
                )));
            }
            if let Some(previous) = terms.last() {
                let previous: &Term = previous;
                if previous.term == term {
                    return Err(SegmentError::invalid(format!(
                        "duplicate term {:?}",
                        String::from_utf8_lossy(&term)
                    )));
                }
            }
            terms.push(Term {
                term,
                term_ord: position as u32,
                postings_off,
                doc_freq,
            });
        }
        Ok(Self { terms })
    }

    pub fn len(&self) -> usize {
        self.terms.len()
    }

    pub fn is_empty(&self) -> bool {
        self.terms.is_empty()
    }

    /// The term for an ordinal.
    pub fn by_ord(&self, ordinal: u32) -> Option<&Term> {
        self.terms.get(ordinal as usize)
    }

    /// The ordinal of an exact term (binary search, byte order).
    pub fn ord(&self, term: &[u8]) -> Option<u32> {
        self.terms
            .binary_search_by(|entry| entry.term.as_slice().cmp(term))
            .ok()
            .map(|at| at as u32)
    }

    /// The entry for an exact term.
    pub fn get(&self, term: &[u8]) -> Option<&Term> {
        self.ord(term).map(|ordinal| &self.terms[ordinal as usize])
    }

    /// Ordinals of every term that starts with `prefix`, ascending.
    ///
    /// The scan starts at the lower bound of `prefix` and stops at the first
    /// non-matching term, so it never walks the whole dictionary. Expansion is
    /// bounded by `max_expand_terms`; a larger expansion is refused with
    /// `too_many_clauses` rather than silently truncated.
    pub fn prefix(&self, prefix: &[u8], max_expand_terms: usize) -> Result<Vec<u32>, SegmentError> {
        let start = self
            .terms
            .partition_point(|entry| entry.term.as_slice() < prefix);
        let mut found = Vec::new();
        for entry in &self.terms[start..] {
            if !entry.term.starts_with(prefix) {
                break;
            }
            if found.len() >= max_expand_terms {
                return Err(SegmentError::invalid(format!(
                    "too_many_clauses: prefix {:?} expands past max_expand_terms={max_expand_terms}",
                    String::from_utf8_lossy(prefix)
                )));
            }
            found.push(entry.term_ord);
        }
        Ok(found)
    }

    /// Ordinals whose term lies in the half-open byte range `[from, to)`.
    pub fn range(&self, from: &[u8], to: &[u8]) -> Vec<u32> {
        let start = self
            .terms
            .partition_point(|entry| entry.term.as_slice() < from);
        self.terms[start..]
            .iter()
            .take_while(|entry| entry.term.as_slice() <= to)
            .map(|entry| entry.term_ord)
            .collect()
    }

    /// Encode into front-coded blocks plus the sparse prefix keys.
    pub fn encode(&self) -> Result<EncodedTerms, SegmentError> {
        let mut blocks = Vec::new();
        let mut sparse = Vec::new();
        let mut start = 0usize;
        while start < self.terms.len() {
            let mut end = start;
            let mut term_bytes = 0usize;
            while end < self.terms.len() {
                let bytes = self.terms[end].term.len();
                let over_terms = end - start >= TERMS_PER_BLOCK;
                let over_bytes = end > start && term_bytes + bytes > TERM_BYTES_PER_BLOCK;
                if over_terms || over_bytes {
                    break;
                }
                term_bytes += bytes;
                end += 1;
            }
            let block = encode_block(&self.terms[start..end]);
            sparse.push((prefix_key(&self.terms[start].term), (end - start) as u64));
            blocks.push(block);
            start = end;
        }
        Ok(EncodedTerms { blocks, sparse })
    }

    /// Decode blocks produced by [`TermsData::encode`].
    pub fn parse(blocks: &[Vec<u8>]) -> Result<Self, SegmentError> {
        let mut terms: Vec<Term> = Vec::new();
        for block in blocks {
            let mut cursor = Cursor::new(block, "TERMS");
            let count = cursor.u16()? as usize;
            let mut previous: Vec<u8> = Vec::new();
            for _ in 0..count {
                let shared = cursor.u8()? as usize;
                let suffix_len = cursor.u8()? as usize;
                if shared > previous.len() {
                    return Err(SegmentError::corrupt(
                        "TERMS",
                        format!(
                            "shared prefix {shared} exceeds previous term length {}",
                            previous.len()
                        ),
                    ));
                }
                let suffix = cursor.bytes(suffix_len)?;
                let term_ord = cursor.u32()?;
                let postings_off = cursor.u64()?;
                let doc_freq = cursor.u32()?;
                // `shared` is relative to the previous term of this block only;
                // carrying a prefix across a block boundary would make a block
                // undecodable on its own.
                let mut term = previous[..shared].to_vec();
                term.extend_from_slice(suffix);
                if terms
                    .last()
                    .is_some_and(|last| last.term.as_slice() >= term.as_slice())
                {
                    return Err(SegmentError::corrupt(
                        "TERMS",
                        "terms are not in strict byte order",
                    ));
                }
                previous = term.clone();
                terms.push(Term {
                    term,
                    term_ord,
                    postings_off,
                    doc_freq,
                });
            }
            if !cursor.is_empty() {
                return Err(SegmentError::corrupt(
                    "TERMS",
                    format!("{} trailing bytes in a term block", cursor.remaining()),
                ));
            }
        }
        for (position, term) in terms.iter().enumerate() {
            if term.term_ord != position as u32 {
                return Err(SegmentError::corrupt(
                    "TERMS",
                    format!(
                        "term_ord {} is not the dense position {position}",
                        term.term_ord
                    ),
                ));
            }
        }
        Ok(Self { terms })
    }
}

fn encode_block(terms: &[Term]) -> Vec<u8> {
    let mut out = Vec::with_capacity(64);
    out.extend_from_slice(&(terms.len() as u16).to_le_bytes());
    let mut previous: &[u8] = &[];
    for term in terms {
        let shared = common_prefix(previous, &term.term);
        // A suffix is a `u8`; `from_entries` already refused a term longer than
        // 255 bytes, and `shared` never exceeds that.
        let suffix = &term.term[shared..];
        out.push(shared as u8);
        out.push(suffix.len() as u8);
        out.extend_from_slice(suffix);
        out.extend_from_slice(&term.term_ord.to_le_bytes());
        out.extend_from_slice(&term.postings_off.to_le_bytes());
        out.extend_from_slice(&term.doc_freq.to_le_bytes());
        previous = &term.term;
    }
    out
}

fn common_prefix(left: &[u8], right: &[u8]) -> usize {
    left.iter()
        .zip(right.iter())
        .take_while(|(a, b)| a == b)
        .count()
        .min(u8::MAX as usize)
}

/// The `CHUNK_INDEX` key of a block whose first term is `term`: the first four
/// bytes, big-endian, zero-padded.
pub fn prefix_key(term: &[u8]) -> u32 {
    let mut word = [0u8; 4];
    let take = term.len().min(TERM_PREFIX_LEN);
    word[..take].copy_from_slice(&term[..take]);
    u32::from_be_bytes(word)
}

/// The type a term dictionary belongs to, used to choose the postings shape.
pub fn postings_shape_flags(type_id: TypeId) -> (bool, bool, bool) {
    match type_id {
        TypeId::Text | TypeId::MatchOnlyText => (true, true, true),
        TypeId::Keyword
        | TypeId::ConstantKeyword
        | TypeId::Wildcard
        | TypeId::FlatObject
        | TypeId::Ip
        | TypeId::Boolean
        | TypeId::Join => (false, false, false),
        _ => (false, false, false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dictionary() -> TermsData {
        let terms = ["alpha", "beta", "delta", "epsilon", "gamma", "zeta"];
        TermsData::from_entries(
            terms
                .iter()
                .enumerate()
                .map(|(index, term)| (term.as_bytes().to_vec(), index as u64 * 100, 1 + index as u32)),
        )
        .unwrap()
    }

    #[test]
    fn encode_parse_roundtrips_and_assigns_dense_ordinals() {
        let data = dictionary();
        assert_eq!(data.len(), 6);
        assert_eq!(data.by_ord(0).unwrap().term, b"alpha");
        assert_eq!(data.ord(b"gamma"), Some(4));
        assert_eq!(data.get(b"nope"), None);
        let encoded = data.encode().unwrap();
        assert_eq!(encoded.blocks.len(), 1);
        assert_eq!(encoded.sparse[0].1, 6);
        let parsed = TermsData::parse(&encoded.blocks).unwrap();
        assert_eq!(parsed, data);
    }

    #[test]
    fn blocks_are_capped_at_128_terms_and_4_kib() {
        let many: Vec<(Vec<u8>, u64, u32)> = (0..300)
            .map(|index| (format!("term-{index:04}").into_bytes(), 0, 1))
            .collect();
        let data = TermsData::from_entries(many).unwrap();
        let encoded = data.encode().unwrap();
        assert_eq!(encoded.blocks.len(), 3, "300 terms / 128 per block");
        assert_eq!(encoded.sparse.len(), 3);
        let parsed = TermsData::parse(&encoded.blocks).unwrap();
        assert_eq!(parsed, data);

        // Long terms are capped by the byte budget as well.
        let long: Vec<(Vec<u8>, u64, u32)> = (0..60)
            .map(|index| (format!("{index:02}{}", "x".repeat(240)).into_bytes(), 0, 1))
            .collect();
        let data = TermsData::from_entries(long).unwrap();
        let encoded = data.encode().unwrap();
        assert!(encoded.blocks.len() > 1);
        assert_eq!(TermsData::parse(&encoded.blocks).unwrap(), data);
    }

    #[test]
    fn prefix_iteration_is_bounded_by_max_expand_terms() {
        let data = dictionary();
        let all = data.prefix(b"", 1024).unwrap();
        assert_eq!(all, vec![0, 1, 2, 3, 4, 5]);
        assert_eq!(data.prefix(b"e", 1024).unwrap(), vec![3]);
        assert_eq!(data.prefix(b"zz", 1024).unwrap(), Vec::<u32>::new());
        let error = data.prefix(b"", 2).unwrap_err();
        assert!(error.to_string().contains("too_many_clauses"), "{error}");
        assert!(error.to_string().contains("max_expand_terms=2"), "{error}");
    }

    #[test]
    fn range_scan_is_inclusive_at_both_ends() {
        let data = dictionary();
        assert_eq!(data.range(b"beta", b"delta"), vec![1, 2]);
        assert_eq!(data.range(b"aa", b"zz"), vec![0, 1, 2, 3, 4, 5]);
    }

    #[test]
    fn a_corrupt_block_is_refused() {
        let data = dictionary();
        let encoded = data.encode().unwrap();
        let mut block = encoded.blocks[0].clone();
        // First entry: shared=0, suffix_len=5 ("alpha"); make the suffix long.
        block[3] = 200;
        let error = TermsData::parse(&[block]).unwrap_err();
        assert!(matches!(error, SegmentError::Truncated { .. }), "{error:?}");

        // A block whose shared prefix exceeds the previous term.
        let mut block = encoded.blocks[0].clone();
        let first_len = 2 + 5 + 4 + 8 + 4;
        block[2 + first_len] = 250; // next entry's shared prefix
        let error = TermsData::parse(&[block]).unwrap_err();
        assert!(
            error.to_string().contains("shared prefix"),
            "{error}"
        );
    }

    #[test]
    fn a_too_long_or_duplicate_term_is_refused() {
        let error = TermsData::from_entries([("x".repeat(300).into_bytes(), 0, 1)]).unwrap_err();
        assert!(error.to_string().contains("suffix limit"), "{error}");
        let error = TermsData::from_entries([
            (b"dup".to_vec(), 0, 1),
            (b"dup".to_vec(), 1, 1),
        ])
        .unwrap_err();
        assert!(error.to_string().contains("duplicate term"), "{error}");
    }

    #[test]
    fn prefix_key_is_big_endian_and_monotone() {
        assert_eq!(prefix_key(b"a"), u32::from_be_bytes([b'a', 0, 0, 0]));
        assert!(prefix_key(b"aaa") < prefix_key(b"aab"));
    }
}
