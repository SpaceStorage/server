//! Segment write/read — `SGF1` footer over `SSB1` blocks (`T038`;
//! `contracts/segment-format-v1.md`).
//!
//! The writer assembles sections in dependency order (postings before terms,
//! because a term records the absolute offset of its postings), then the sparse
//! `CHUNK_INDEX`, then the footer:
//!
//! ```text
//! postings(field) × N → terms(field) × N → norms/dv_* × N → stored → live
//!   → chunk_index → SGF1 footer
//! ```
//!
//! The footer's section table is sorted by `(section_id, field_id)` regardless
//! of physical order, so a reader looks a section up by id and never depends on
//! the write order.
//!
//! Every write and every mmap open goes through [`crate::store::blocking`]
//! (`T030b`): a segment write is `write blocks → CHUNK_INDEX → footer → fsync →
//! rename → dir fsync`, and no module opens a file before the seam exists.

pub mod docvalues;
pub mod error;
pub mod footer;
pub mod fuzz;
pub mod live;
pub mod norms;
pub mod postings;
pub mod section;
pub mod stored;
pub mod terms;
pub mod vector;

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::Arc;

use memmap2::Mmap;
use parking_lot::Mutex;
use spacestorage_codec::{Codec, Encoding};
use uuid::Uuid;

pub use docvalues::{DvNanos, DvNum, DvOrd, DvSorted, OrdEncoding, SortedEntry};
pub use error::SegmentError;
pub use footer::{
    FieldEntry, FieldFlags, Footer, FooterHeader, SectionId, SEGMENT_WIDE, SEGMENT_VERSION, TypeId,
};
pub use live::{DeleteDelta, LiveDocs};
pub use norms::Norms;
pub use postings::{DenseDocSet, Posting, PostingsShape, TermPostings};
pub use section::{BlockRef, ChunkEntry, SectionEntry, SectionReader, SectionWriter};
pub use stored::StoredFields;
pub use terms::{Term, TermsData};
pub use vector::VectorColumn;

use crate::store::blocking;

/// How one segment is written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SegmentConfig {
    pub codec: Codec,
    /// `zstd` level; `None` uses the codec default.
    pub level: Option<i32>,
    pub segment_id: Uuid,
    pub index_uuid: Uuid,
    pub shard_id: u32,
    pub created_lsn: u64,
}

impl SegmentConfig {
    pub fn new(index_uuid: Uuid, shard_id: u32) -> Self {
        Self {
            codec: Codec::Zstd,
            level: None,
            segment_id: Uuid::new_v4(),
            index_uuid,
            shard_id,
            created_lsn: 0,
        }
    }

    pub fn with_segment(mut self, segment_id: Uuid) -> Self {
        self.segment_id = segment_id;
        self
    }

    pub fn with_codec(mut self, codec: Codec) -> Self {
        self.codec = codec;
        self
    }

    pub fn with_created_lsn(mut self, lsn: u64) -> Self {
        self.created_lsn = lsn;
        self
    }
}

/// One field's columns for a segment.
///
/// `Eq` is deliberately absent: a `VECTOR` column holds `f32`s, and claiming
/// reflexivity for NaN would be a lie.
#[derive(Debug, Clone, PartialEq)]
pub struct FieldInput {
    pub name: String,
    pub type_id: TypeId,
    pub flags: FieldFlags,
    pub terms: Option<Vec<TermPostings>>,
    pub norms: Option<Norms>,
    pub dv_ord: Option<DvOrd>,
    pub dv_num: Option<DvNum>,
    pub dv_sorted: Option<DvSorted>,
    /// Dense vectors of a `knn_vector` field (`VECTOR`, section id 15).
    pub vectors: Option<VectorColumn>,
}

impl FieldInput {
    pub fn new(name: impl Into<String>, type_id: TypeId) -> Self {
        Self {
            name: name.into(),
            type_id,
            flags: FieldFlags::NONE,
            terms: None,
            norms: None,
            dv_ord: None,
            dv_num: None,
            dv_sorted: None,
            vectors: None,
        }
    }

    pub fn with_flags(mut self, flags: FieldFlags) -> Self {
        self.flags = flags;
        self
    }

    pub fn with_terms(mut self, terms: Vec<TermPostings>) -> Self {
        self.flags = self.flags | FieldFlags::INDEXED;
        // The shape follows the field type (`index_options`); a caller that
        // wants a narrower shape sets the flags explicitly before the terms.
        let (freqs, positions, offsets) = terms::postings_shape_flags(self.type_id);
        if freqs {
            self.flags = self.flags | FieldFlags::FREQS;
        }
        if positions {
            self.flags = self.flags | FieldFlags::POSITIONS;
        }
        if offsets {
            self.flags = self.flags | FieldFlags::OFFSETS;
        }
        self.terms = Some(terms);
        self
    }

    pub fn with_norms(mut self, norms: Norms) -> Self {
        self.flags = self.flags | FieldFlags::NORMS;
        self.norms = Some(norms);
        self
    }

    pub fn with_dv_ord(mut self, column: DvOrd) -> Self {
        self.flags = self.flags | FieldFlags::DOC_VALUES;
        self.dv_ord = Some(column);
        self
    }

    pub fn with_dv_num(mut self, column: DvNum) -> Self {
        self.flags = self.flags | FieldFlags::DOC_VALUES;
        self.dv_num = Some(column);
        self
    }

    pub fn with_dv_sorted(mut self, column: DvSorted) -> Self {
        self.flags = self.flags | FieldFlags::DOC_VALUES;
        self.dv_sorted = Some(column);
        self
    }

    /// Attach the dense vector column of a `knn_vector` field.
    pub fn with_vectors(mut self, column: VectorColumn) -> Self {
        self.flags = self.flags | FieldFlags::VECTORS;
        self.vectors = Some(column);
        self
    }

    /// The postings shape implied by the flags.
    pub fn terms_shape(&self) -> Option<PostingsShape> {
        self.terms.as_ref().map(|_| PostingsShape {
            freqs: self.flags.contains(FieldFlags::FREQS),
            positions: self.flags.contains(FieldFlags::POSITIONS),
            offsets: self.flags.contains(FieldFlags::OFFSETS),
        })
    }
}

/// The whole input of one segment.
#[derive(Debug, Clone, PartialEq)]
pub struct SegmentInput {
    /// Doc ids are `0..max_doc`.
    pub max_doc: u32,
    /// Live docs at creation; defaults to `max_doc`.
    pub doc_count: u32,
    pub fields: Vec<FieldInput>,
    pub stored: Option<StoredFields>,
    pub live: Option<LiveDocs>,
}

impl SegmentInput {
    pub fn new(max_doc: u32) -> Self {
        Self {
            max_doc,
            doc_count: max_doc,
            fields: Vec::new(),
            stored: None,
            live: None,
        }
    }

    pub fn with_fields(mut self, fields: Vec<FieldInput>) -> Self {
        self.fields = fields;
        self
    }

    pub fn with_stored(mut self, stored: StoredFields) -> Self {
        self.stored = Some(stored);
        self
    }

    pub fn with_live(mut self, live: LiveDocs) -> Self {
        self.doc_count = live.len() as u32;
        self.live = Some(live);
        self
    }
}

/// The manifest-facing description of a written segment (`persistence-v1` §2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SegmentMetadata {
    pub segment_id: Uuid,
    pub doc_count: u32,
    pub max_doc: u32,
    pub bytes: u64,
    pub level: u8,
    pub created_lsn: u64,
}

/// Per-field statistics the `FIELD_STATS` section carries (§5.10).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FieldStat {
    pub field_id: u16,
    pub doc_count: u32,
    pub sum_total_term_freq: u64,
    pub sum_doc_freq: u64,
}

fn encode_field_stats(stats: &[FieldStat]) -> Vec<u8> {
    let mut out = Vec::with_capacity(2 + stats.len() * 22);
    out.extend_from_slice(&(stats.len() as u16).to_le_bytes());
    for stat in stats {
        out.extend_from_slice(&stat.field_id.to_le_bytes());
        out.extend_from_slice(&stat.doc_count.to_le_bytes());
        out.extend_from_slice(&stat.sum_total_term_freq.to_le_bytes());
        out.extend_from_slice(&stat.sum_doc_freq.to_le_bytes());
    }
    out
}

fn parse_field_stats(payload: &[u8], footer: &Footer) -> Result<Vec<FieldStat>, SegmentError> {
    let mut cursor = footer::Cursor::new(payload, "FIELD_STATS");
    let count = cursor.u16()? as usize;
    let mut stats = Vec::with_capacity(count);
    for _ in 0..count {
        let stat = FieldStat {
            field_id: cursor.u16()?,
            doc_count: cursor.u32()?,
            sum_total_term_freq: cursor.u64()?,
            sum_doc_freq: cursor.u64()?,
        };
        // A stats row for a field with no term dictionary is a shape refusal.
        let has_terms = footer
            .sections
            .iter()
            .any(|section| {
                section.section_id == SectionId::Terms.id() && section.field_id == stat.field_id
            });
        if !has_terms {
            let field = footer
                .field(stat.field_id)
                .map(|field| field.name.clone())
                .unwrap_or_else(|| stat.field_id.to_string());
            return Err(SegmentError::FieldStatsShape { field });
        }
        stats.push(stat);
    }
    Ok(stats)
}

/// The assembled bytes of a segment plus its footer.
#[derive(Debug, Clone)]
pub struct AssembledSegment {
    pub bytes: Vec<u8>,
    pub footer: Footer,
    pub metadata: SegmentMetadata,
}

/// Writer API: build the input, then [`SegmentWriter::assemble`] or
/// [`SegmentWriter::write`].
#[derive(Debug, Clone)]
pub struct SegmentWriter {
    config: SegmentConfig,
    input: SegmentInput,
}

impl SegmentWriter {
    pub fn new(config: SegmentConfig) -> Self {
        Self {
            config,
            input: SegmentInput::new(0),
        }
    }

    pub fn max_doc(mut self, max_doc: u32) -> Self {
        self.input.max_doc = max_doc;
        self.input.doc_count = max_doc;
        self
    }

    pub fn doc_count(mut self, doc_count: u32) -> Self {
        self.input.doc_count = doc_count;
        self
    }

    pub fn field(mut self, field: FieldInput) -> Self {
        self.input.fields.push(field);
        self
    }

    pub fn stored(mut self, stored: StoredFields) -> Self {
        self.input.stored = Some(stored);
        self
    }

    pub fn live(mut self, live: LiveDocs) -> Self {
        self.input.doc_count = live.len() as u32;
        self.input.live = Some(live);
        self
    }

    pub fn assemble(&self) -> Result<AssembledSegment, SegmentError> {
        assemble_segment(&self.input, &self.config)
    }

    /// Write `path` atomically through the blocking seam.
    pub fn write(&self, path: &Path) -> Result<SegmentMetadata, SegmentError> {
        let assembled = self.assemble()?;
        blocking::write_atomic("segment_write", path, &assembled.bytes)?;
        Ok(assembled.metadata)
    }
}

/// Assemble one segment image from its logical columns.
pub fn assemble_segment(
    input: &SegmentInput,
    config: &SegmentConfig,
) -> Result<AssembledSegment, SegmentError> {
    assemble_segment_impl(input, config, true)
}

/// `emit_stored_chunks = false` reproduces a legacy segment written before
/// `STORED` `CHUNK_INDEX` entries existed, for the fallback-scan test.
fn assemble_segment_impl(
    input: &SegmentInput,
    config: &SegmentConfig,
    emit_stored_chunks: bool,
) -> Result<AssembledSegment, SegmentError> {
    if input.doc_count > input.max_doc {
        return Err(SegmentError::invalid(format!(
            "doc_count {} exceeds max_doc {}",
            input.doc_count, input.max_doc
        )));
    }
    let mut image: Vec<u8> = Vec::new();
    let mut chunk_entries: Vec<ChunkEntry> = Vec::new();
    let mut sections: Vec<SectionEntry> = Vec::new();
    let mut field_entries: Vec<FieldEntry> = Vec::with_capacity(input.fields.len());

    for (index, field) in input.fields.iter().enumerate() {
        let field_id = (index + 1) as u16;
        field_entries.push(FieldEntry::new(
            field_id,
            field.type_id,
            field.flags,
            field.name.clone(),
        ));
    }

    // Pass 1 — POSTINGS. A term's postings offset is absolute, so this section
    // is physically written before TERMS.
    let mut dictionary_input: Vec<Vec<(Vec<u8>, u64, u32)>> = Vec::with_capacity(input.fields.len());
    for (index, field) in input.fields.iter().enumerate() {
        let field_id = (index + 1) as u16;
        let mut entries = Vec::new();
        if let Some(terms) = &field.terms {
            let shape = field.terms_shape().unwrap_or_default();
            let mut ordered: Vec<&TermPostings> = terms.iter().collect();
            ordered.sort_by(|left, right| left.term.cmp(&right.term));
            let mut writer = SectionWriter::new(
                SectionId::Postings,
                field_id,
                Encoding::Delta1,
                config.codec,
                config.level,
            );
            for term in ordered {
                if let Some(first) = term.postings.first() {
                    let blocks = postings::encode(&term.postings, shape, input.max_doc)?;
                    for block in blocks {
                        let offset = writer.write_block(&mut image, &block, 1)?;
                        chunk_entries.push(ChunkEntry {
                            key: section::chunk_key(
                                SectionId::Postings.id(),
                                field_id,
                                first.doc.min(u32::MAX - 1),
                            ),
                            block_off: offset,
                            item_count: 1,
                        });
                    }
                    // The first block's offset is the term's postings address.
                    let first_offset = *writer
                        .block_offsets()
                        .first()
                        .ok_or_else(|| SegmentError::invalid("postings wrote no block"))?;
                    let _ = first;
                    entries.push((term.term.clone(), first_offset, term.doc_freq()));
                } else {
                    // A term with no postings has doc_freq 0 and no block; the
                    // dictionary still records it (it cannot be written by the
                    // per-term path above, so it is refused here instead of
                    // silently dropped).
                    return Err(SegmentError::invalid(format!(
                        "term {:?} has no postings",
                        String::from_utf8_lossy(&term.term)
                    )));
                }
            }
            if let Some(entry) = writer.finish() {
                sections.push(entry);
            }
        }
        dictionary_input.push(entries);
    }

    // Pass 2 — TERMS.
    for (index, field) in input.fields.iter().enumerate() {
        let field_id = (index + 1) as u16;
        let entries = std::mem::take(&mut dictionary_input[index]);
        if entries.is_empty() {
            continue;
        }
        let data = TermsData::from_entries(entries)?;
        // `DV_ORD` must agree with the dictionary it points into.
        if let Some(column) = &field.dv_ord {
            if column.term_count as usize != data.len() {
                return Err(SegmentError::invalid(format!(
                    "field [{}] DV_ORD term_count {} != dictionary {}",
                    field.name,
                    column.term_count,
                    data.len()
                )));
            }
        }
        let encoded = data.encode()?;
        let mut writer = SectionWriter::new(
            SectionId::Terms,
            field_id,
            Encoding::Plain,
            config.codec,
            config.level,
        );
        for (block_index, block) in encoded.blocks.iter().enumerate() {
            let offset = writer.write_block(&mut image, block, encoded.sparse[block_index].1)?;
            chunk_entries.push(ChunkEntry {
                key: section::chunk_key(SectionId::Terms.id(), field_id, encoded.sparse[block_index].0),
                block_off: offset,
                item_count: encoded.sparse[block_index].1 as u32,
            });
        }
        if let Some(entry) = writer.finish() {
            sections.push(entry);
        }
    }

    // Pass 3 — NORMS, DV_ORD, DV_NUM, DV_SORTED, in section-id order.
    for (index, field) in input.fields.iter().enumerate() {
        let field_id = (index + 1) as u16;
        if let Some(norms) = &field.norms {
            if norms.doc_count() != input.max_doc {
                return Err(SegmentError::NormCount {
                    field: field.name.clone(),
                    expected: input.max_doc,
                    found: norms.doc_count(),
                });
            }
            let mut writer = SectionWriter::new(
                SectionId::Norms,
                field_id,
                Encoding::Delta1,
                config.codec,
                config.level,
            );
            for block in norms.encode() {
                writer.write_block(&mut image, &block, 1)?;
            }
            if let Some(entry) = writer.finish() {
                sections.push(entry);
            }
        }
        if let Some(column) = &field.dv_ord {
            if column.doc_count() != input.max_doc {
                return Err(SegmentError::invalid(format!(
                    "field [{}] DV_ORD doc_count {} != max_doc {}",
                    field.name,
                    column.doc_count(),
                    input.max_doc
                )));
            }
            let encoding = match column.encoding {
                OrdEncoding::Delta1 => Encoding::Delta1,
                OrdEncoding::Rle => Encoding::Rle,
            };
            let mut writer =
                SectionWriter::new(SectionId::DvOrd, field_id, encoding, config.codec, config.level);
            for block in column.encode()? {
                writer.write_block(&mut image, &block, 1)?;
            }
            if let Some(entry) = writer.finish() {
                sections.push(entry);
            }
        }
        if let Some(column) = &field.dv_num {
            if column.doc_count() != input.max_doc {
                return Err(SegmentError::invalid(format!(
                    "field [{}] DV_NUM doc_count {} != max_doc {}",
                    field.name,
                    column.doc_count(),
                    input.max_doc
                )));
            }
            let mut writer = SectionWriter::new(
                SectionId::DvNum,
                field_id,
                Encoding::Plain,
                config.codec,
                config.level,
            );
            for block in column.encode()? {
                writer.write_block(&mut image, &block, 1)?;
            }
            if let Some(entry) = writer.finish() {
                sections.push(entry);
            }
        }
        if let Some(column) = &field.dv_sorted {
            for entry in &column.entries {
                if entry.doc >= input.max_doc {
                    return Err(SegmentError::invalid(format!(
                        "field [{}] DV_SORTED doc {} is outside 0..{}",
                        field.name, entry.doc, input.max_doc
                    )));
                }
            }
            let mut writer = SectionWriter::new(
                SectionId::DvSorted,
                field_id,
                Encoding::Plain,
                config.codec,
                config.level,
            );
            for block in column.encode() {
                writer.write_block(&mut image, &block, 1)?;
            }
            if let Some(entry) = writer.finish() {
                sections.push(entry);
            }
        }
        if let Some(column) = &field.vectors {
            for (doc, values) in &column.entries {
                if *doc >= input.max_doc {
                    return Err(SegmentError::invalid(format!(
                        "field [{}] VECTOR doc {doc} is outside 0..{}",
                        field.name, input.max_doc
                    )));
                }
                if values.len() != column.dims as usize {
                    return Err(SegmentError::invalid(format!(
                        "field [{}] VECTOR doc {doc} has {} components, the field declares {}",
                        field.name,
                        values.len(),
                        column.dims
                    )));
                }
            }
            let mut writer = SectionWriter::new(
                SectionId::Vector,
                field_id,
                Encoding::Plain,
                config.codec,
                config.level,
            );
            for block in column.encode() {
                writer.write_block(&mut image, &block, 1)?;
            }
            if let Some(entry) = writer.finish() {
                sections.push(entry);
            }
        }
    }

    // Pass 4 — STORED.
    if let Some(stored) = &input.stored {
        for (doc, _) in &stored.entries {
            if *doc >= input.max_doc {
                return Err(SegmentError::invalid(format!(
                    "stored doc {doc} is outside 0..{}",
                    input.max_doc
                )));
            }
        }
        let mut writer = SectionWriter::new(
            SectionId::Stored,
            SEGMENT_WIDE,
            Encoding::Plain,
            config.codec,
            config.level,
        );
        for block in stored.encode_blocks() {
            let offset =
                writer.write_block(&mut image, &block.payload, u64::from(block.entry_count))?;
            if emit_stored_chunks {
                chunk_entries.push(ChunkEntry {
                    key: section::chunk_key(
                        SectionId::Stored.id(),
                        SEGMENT_WIDE,
                        block.first_doc,
                    ),
                    block_off: offset,
                    item_count: block.entry_count,
                });
            }
        }
        if let Some(entry) = writer.finish() {
            sections.push(entry);
        }
    }

    // Pass 5 — LIVE (one block; effective liveness is base AND NOT .del).
    let live = match &input.live {
        Some(live) => live.clone(),
        None => LiveDocs::all_live(input.max_doc),
    };
    if let Some(breach) = live.iter().find(|doc| *doc >= input.max_doc) {
        return Err(SegmentError::LiveShape {
            max_doc: input.max_doc,
            breach,
        });
    }
    let mut writer = SectionWriter::new(
        SectionId::Live,
        SEGMENT_WIDE,
        Encoding::Plain,
        config.codec,
        config.level,
    );
    let live_payload = live.encode()?;
    writer.write_block(&mut image, &live_payload, live.len())?;
    if let Some(entry) = writer.finish() {
        sections.push(entry);
    }

    // Pass 6 — FIELD_STATS, computed from the terms that were written.
    let mut stats = Vec::new();
    for (index, field) in input.fields.iter().enumerate() {
        let Some(terms) = &field.terms else { continue };
        let mut docs: std::collections::BTreeSet<u32> = std::collections::BTreeSet::new();
        let mut sum_total_term_freq = 0u64;
        let mut sum_doc_freq = 0u64;
        for term in terms {
            sum_doc_freq += u64::from(term.doc_freq());
            sum_total_term_freq += term.total_term_freq();
            docs.extend(term.postings.iter().map(|posting| posting.doc));
        }
        stats.push(FieldStat {
            field_id: (index + 1) as u16,
            doc_count: docs.len() as u32,
            sum_total_term_freq,
            sum_doc_freq,
        });
    }
    if !stats.is_empty() {
        let mut writer = SectionWriter::new(
            SectionId::FieldStats,
            SEGMENT_WIDE,
            Encoding::Plain,
            config.codec,
            config.level,
        );
        writer.write_block(&mut image, &encode_field_stats(&stats), stats.len() as u64)?;
        if let Some(entry) = writer.finish() {
            sections.push(entry);
        }
    }

    // CHUNK_INDEX — one segment-wide table, entries ascending by key.
    chunk_entries.sort_by_key(|entry| entry.key);
    chunk_entries.dedup_by_key(|entry| entry.key);
    let mut chunk_writer = SectionWriter::new(
        SectionId::ChunkIndex,
        SEGMENT_WIDE,
        Encoding::Plain,
        config.codec,
        config.level,
    );
    let chunk_payload = section::encode_chunk_index(&chunk_entries);
    let chunk_off = chunk_writer.write_block(&mut image, &chunk_payload, chunk_entries.len() as u64)?;
    if let Some(entry) = chunk_writer.finish() {
        sections.push(entry);
    }
    let chunk_index_off = chunk_off;
    let chunk_index_len = (image.len() as u64 - chunk_off) as u32;

    sections.sort_by_key(|entry| (entry.section_id, entry.field_id));

    let mut footer = Footer::new(
        FooterHeader {
            segment_id: config.segment_id,
            index_uuid: config.index_uuid,
            shard_id: config.shard_id,
            doc_count: input.doc_count,
            max_doc: input.max_doc,
            created_lsn: config.created_lsn,
        },
        field_entries,
        sections,
    );
    footer.chunk_index_off = chunk_index_off;
    footer.chunk_index_len = chunk_index_len;
    footer.validate()?;
    let footer_bytes = footer.encode();
    let footer_len = footer_bytes.len() as u32;
    image.extend_from_slice(&footer_bytes);
    footer.footer_len = footer_len;

    let metadata = SegmentMetadata {
        segment_id: config.segment_id,
        doc_count: input.doc_count,
        max_doc: input.max_doc,
        bytes: image.len() as u64,
        level: 0,
        created_lsn: config.created_lsn,
    };

    Ok(AssembledSegment {
        bytes: image,
        footer,
        metadata,
    })
}

enum Backing {
    Mmap(Mmap),
    Owned(Vec<u8>),
}

impl Backing {
    fn bytes(&self) -> &[u8] {
        match self {
            Self::Mmap(map) => map,
            Self::Owned(bytes) => bytes,
        }
    }
}

#[derive(Debug, Clone)]
struct SectionView {
    entry: SectionEntry,
    blocks: Vec<BlockRef>,
}

#[derive(Default)]
struct Cache {
    terms: HashMap<u16, Arc<TermsData>>,
    postings: HashMap<u16, Arc<Vec<TermPostings>>>,
    norms: HashMap<u16, Arc<Norms>>,
    dv_ord: HashMap<u16, Arc<DvOrd>>,
    dv_num: HashMap<u16, Arc<DvNum>>,
    dv_sorted: HashMap<u16, Arc<DvSorted>>,
    vectors: HashMap<u16, Arc<VectorColumn>>,
    stored: Option<Arc<StoredFields>>,
    stored_chunks: Option<Vec<ChunkEntry>>,
    live: Option<Arc<LiveDocs>>,
    field_stats: Option<Arc<Vec<FieldStat>>>,
}

/// An immutable segment, memory-mapped when opened from a file.
pub struct SegmentReader {
    backing: Backing,
    footer: Footer,
    sections: BTreeMap<(u16, u16), SectionView>,
    cache: Mutex<Cache>,
}

impl std::fmt::Debug for SegmentReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SegmentReader")
            .field("segment_id", &self.footer.segment_id)
            .field("doc_count", &self.footer.doc_count)
            .field("max_doc", &self.footer.max_doc)
            .field("sections", &self.sections.len())
            .finish()
    }
}

impl SegmentReader {
    /// Open a published segment: mmap through the seam, parse the footer, and
    /// verify every section's block headers (`persistence-v1` §6 step 2).
    pub fn open(path: &Path) -> Result<Self, SegmentError> {
        let map = blocking::map_file("mmap_open", path)?;
        Self::from_backing(Backing::Mmap(map))
    }

    /// Parse an owned image; used by recovery of a freshly written buffer and by
    /// the corrupted-input tests.
    pub fn from_bytes(bytes: Vec<u8>) -> Result<Self, SegmentError> {
        Self::from_backing(Backing::Owned(bytes))
    }

    fn from_backing(backing: Backing) -> Result<Self, SegmentError> {
        let footer = Footer::parse_from_file(backing.bytes())?;
        let mut sections = BTreeMap::new();
        for entry in &footer.sections {
            let view = SectionView {
                entry: entry.clone(),
                blocks: SectionReader::new(backing.bytes(), entry.clone()).block_refs()?,
            };
            sections.insert((entry.section_id, entry.field_id), view);
        }
        let reader = Self {
            backing,
            footer,
            sections,
            cache: Mutex::new(Cache::default()),
        };
        // `LIVE` is validated at open so a corrupt base bitmap is a refusal, not
        // an empty result.
        let live = reader.decode_live()?;
        live.iter().find(|doc| *doc >= reader.footer.max_doc).map_or(
            Ok(()),
            |breach| {
                Err(SegmentError::LiveShape {
                    max_doc: reader.footer.max_doc,
                    breach,
                })
            },
        )?;
        reader.cache.lock().live = Some(Arc::new(live));
        Ok(reader)
    }

    pub fn footer(&self) -> &Footer {
        &self.footer
    }

    pub fn segment_id(&self) -> Uuid {
        self.footer.segment_id
    }

    pub fn index_uuid(&self) -> Uuid {
        self.footer.index_uuid
    }

    pub fn shard_id(&self) -> u32 {
        self.footer.shard_id
    }

    pub fn doc_count(&self) -> u32 {
        self.footer.doc_count
    }

    pub fn max_doc(&self) -> u32 {
        self.footer.max_doc
    }

    /// Manifest-facing metadata for the given merge level.
    pub fn metadata(&self, level: u8) -> SegmentMetadata {
        SegmentMetadata {
            segment_id: self.footer.segment_id,
            doc_count: self.footer.doc_count,
            max_doc: self.footer.max_doc,
            bytes: self.backing.bytes().len() as u64,
            level,
            created_lsn: self.footer.created_lsn,
        }
    }

    pub fn fields(&self) -> &[FieldEntry] {
        &self.footer.fields
    }

    pub fn field_id(&self, name: &str) -> Option<u16> {
        self.footer.field_by_name(name).map(|field| field.field_id)
    }

    pub fn type_of(&self, field_id: u16) -> Option<TypeId> {
        self.footer.field(field_id).map(|field| field.type_id)
    }

    fn bytes(&self) -> &[u8] {
        self.backing.bytes()
    }

    fn section(&self, section: SectionId, field_id: u16) -> Option<&SectionView> {
        self.sections.get(&(section.id(), field_id))
    }

    fn decode_section(&self, section: SectionId, field_id: u16) -> Result<Option<Vec<Vec<u8>>>, SegmentError> {
        match self.section(section, field_id) {
            Some(view) => {
                let reader = SectionReader::new(self.bytes(), view.entry.clone());
                Ok(Some(reader.read_blocks()?))
            }
            None => Ok(None),
        }
    }

    /// The term dictionary of one field, `None` when the field is not indexed.
    pub fn terms(&self, field_id: u16) -> Result<Option<Arc<TermsData>>, SegmentError> {
        if let Some(cached) = self.cache.lock().terms.get(&field_id) {
            return Ok(Some(Arc::clone(cached)));
        }
        let Some(blocks) = self.decode_section(SectionId::Terms, field_id)? else {
            return Ok(None);
        };
        let data = Arc::new(TermsData::parse(&blocks)?);
        self.cache.lock().terms.insert(field_id, Arc::clone(&data));
        Ok(Some(data))
    }

    /// The postings of one field, in dictionary order.
    pub fn postings(&self, field_id: u16) -> Result<Arc<Vec<TermPostings>>, SegmentError> {
        if let Some(cached) = self.cache.lock().postings.get(&field_id) {
            return Ok(Arc::clone(cached));
        }
        let view = self.section(SectionId::Postings, field_id);
        let Some(terms) = self.terms(field_id)? else {
            let empty = Arc::new(Vec::new());
            self.cache.lock().postings.insert(field_id, Arc::clone(&empty));
            return Ok(empty);
        };
        let shape = self
            .footer
            .field(field_id)
            .map(|field| PostingsShape {
                freqs: field.flags.contains(FieldFlags::FREQS),
                positions: field.flags.contains(FieldFlags::POSITIONS),
                offsets: field.flags.contains(FieldFlags::OFFSETS),
            })
            .unwrap_or_default();
        let mut out = Vec::with_capacity(terms.len());
        if let Some(view) = view {
            let reader = SectionReader::new(self.bytes(), view.entry.clone());
            let mut block_index = 0usize;
            for term in &terms.terms {
                let mut remaining = term.doc_freq as usize;
                let mut postings = Vec::with_capacity(remaining);
                while remaining > 0 {
                    let block = view
                        .blocks
                        .get(block_index)
                        .ok_or_else(|| SegmentError::corrupt("POSTINGS", "postings blocks exhausted"))?;
                    let payload = reader.read_block(block.offset)?;
                    let decoded = postings::decode(&[payload], shape)?;
                    if decoded.is_empty() {
                        return Err(SegmentError::PostingsShape {
                            field: term.term_ord.to_string(),
                            detail: "a postings block decoded to no docs".into(),
                        });
                    }
                    remaining = remaining.saturating_sub(decoded.len());
                    postings.extend(decoded);
                    block_index += 1;
                }
                out.push(TermPostings {
                    term: term.term.clone(),
                    postings,
                });
            }
        }
        let postings = Arc::new(out);
        self.cache
            .lock()
            .postings
            .insert(field_id, Arc::clone(&postings));
        Ok(postings)
    }

    /// The exact doc frequency of one term, from the dictionary alone.
    pub fn doc_freq(&self, field_id: u16, term: &[u8]) -> Result<Option<u32>, SegmentError> {
        Ok(self
            .terms(field_id)?
            .and_then(|terms| terms.get(term).map(|entry| entry.doc_freq)))
    }

    pub fn norms(&self, field_id: u16) -> Result<Option<Arc<Norms>>, SegmentError> {
        if let Some(cached) = self.cache.lock().norms.get(&field_id) {
            return Ok(Some(Arc::clone(cached)));
        }
        let Some(blocks) = self.decode_section(SectionId::Norms, field_id)? else {
            return Ok(None);
        };
        let norms = Arc::new(Norms::decode(&blocks, self.footer.max_doc)?);
        self.cache.lock().norms.insert(field_id, Arc::clone(&norms));
        Ok(Some(norms))
    }

    pub fn dv_ord(&self, field_id: u16) -> Result<Option<Arc<DvOrd>>, SegmentError> {
        if let Some(cached) = self.cache.lock().dv_ord.get(&field_id) {
            return Ok(Some(Arc::clone(cached)));
        }
        let Some(blocks) = self.decode_section(SectionId::DvOrd, field_id)? else {
            return Ok(None);
        };
        let column = Arc::new(DvOrd::decode(&blocks)?);
        self.cache.lock().dv_ord.insert(field_id, Arc::clone(&column));
        Ok(Some(column))
    }

    pub fn dv_num(&self, field_id: u16) -> Result<Option<Arc<DvNum>>, SegmentError> {
        if let Some(cached) = self.cache.lock().dv_num.get(&field_id) {
            return Ok(Some(Arc::clone(cached)));
        }
        let Some(blocks) = self.decode_section(SectionId::DvNum, field_id)? else {
            return Ok(None);
        };
        let column = Arc::new(DvNum::decode(&blocks)?);
        self.cache.lock().dv_num.insert(field_id, Arc::clone(&column));
        Ok(Some(column))
    }

    pub fn dv_sorted(&self, field_id: u16) -> Result<Option<Arc<DvSorted>>, SegmentError> {
        if let Some(cached) = self.cache.lock().dv_sorted.get(&field_id) {
            return Ok(Some(Arc::clone(cached)));
        }
        let Some(blocks) = self.decode_section(SectionId::DvSorted, field_id)? else {
            return Ok(None);
        };
        let column = Arc::new(DvSorted::decode(&blocks)?);
        self.cache
            .lock()
            .dv_sorted
            .insert(field_id, Arc::clone(&column));
        Ok(Some(column))
    }

    /// The dense vectors of one `knn_vector` field, `None` when the segment has
    /// no `VECTOR` section for it.
    pub fn vectors(&self, field_id: u16) -> Result<Option<Arc<VectorColumn>>, SegmentError> {
        if let Some(cached) = self.cache.lock().vectors.get(&field_id) {
            return Ok(Some(Arc::clone(cached)));
        }
        let Some(blocks) = self.decode_section(SectionId::Vector, field_id)? else {
            return Ok(None);
        };
        let column = Arc::new(VectorColumn::decode(&blocks)?);
        self.cache
            .lock()
            .vectors
            .insert(field_id, Arc::clone(&column));
        Ok(Some(column))
    }

    /// The whole `_source`/stored column.
    pub fn stored(&self) -> Result<Arc<StoredFields>, SegmentError> {
        if let Some(cached) = &self.cache.lock().stored {
            return Ok(Arc::clone(cached));
        }
        let stored = match self.decode_section(SectionId::Stored, SEGMENT_WIDE)? {
            Some(blocks) => Arc::new(StoredFields::decode(&blocks)?),
            None => Arc::new(StoredFields::new()),
        };
        self.cache.lock().stored = Some(Arc::clone(&stored));
        Ok(stored)
    }

    /// The `CHUNK_INDEX` entries for `STORED`, cached per segment. Legacy
    /// segments written before `STORED` chunk entries existed return an empty
    /// list and take the bounded fallback scan.
    fn stored_chunk_entries(&self) -> Result<Vec<ChunkEntry>, SegmentError> {
        if let Some(cached) = &self.cache.lock().stored_chunks {
            return Ok(cached.clone());
        }
        let prefix = (u64::from(SectionId::Stored.id()) << 48)
            | (u64::from(SEGMENT_WIDE) << 32);
        let mask = 0xFFFF_FFFF_0000_0000u64;
        let mut entries = Vec::new();
        if let Some(blocks) = self.decode_section(SectionId::ChunkIndex, SEGMENT_WIDE)? {
            for payload in blocks {
                for entry in section::parse_chunk_index(&payload)? {
                    if entry.key & mask == prefix {
                        entries.push(entry);
                    }
                }
            }
        }
        entries.sort_by_key(|entry| entry.key);
        self.cache.lock().stored_chunks = Some(entries.clone());
        Ok(entries)
    }

    /// The stored bytes of one doc, `None` when the document has no `_source`.
    ///
    /// Uses the `STORED` `CHUNK_INDEX` when present so only the block that
    /// contains `doc` is decompressed; a page never inflates the segment's
    /// whole stored column.
    pub fn stored_doc(&self, doc: u32) -> Result<Option<Vec<u8>>, SegmentError> {
        let Some(view) = self.section(SectionId::Stored, SEGMENT_WIDE) else {
            return Ok(None);
        };
        let reader = SectionReader::new(self.bytes(), view.entry.clone());
        let chunks = self.stored_chunk_entries()?;
        if !chunks.is_empty() {
            let at = chunks.partition_point(|entry| (entry.key as u32) <= doc);
            if at == 0 {
                return Ok(None);
            }
            let entry = &chunks[at - 1];
            if !view
                .blocks
                .iter()
                .any(|block| block.offset == entry.block_off)
            {
                return Err(SegmentError::corrupt(
                    "CHUNK_INDEX",
                    format!(
                        "STORED chunk block offset {} is not a block of the STORED section",
                        entry.block_off
                    ),
                ));
            }
            let payload = reader.read_block(entry.block_off)?;
            return StoredFields::read_doc_from_blocks(
                std::slice::from_ref(&payload),
                doc,
            );
        }
        for block in reader.block_refs()? {
            let payload = reader.read_block(block.offset)?;
            if let Some(bytes) =
                StoredFields::read_doc_from_blocks(std::slice::from_ref(&payload), doc)?
            {
                return Ok(Some(bytes));
            }
        }
        Ok(None)
    }

    /// The base live bitmap.
    pub fn live(&self) -> Arc<LiveDocs> {
        if let Some(live) = &self.cache.lock().live {
            return Arc::clone(live);
        }
        // `from_backing` always fills this; the fallback keeps the signature
        // infallible for a caller that only reads liveness.
        let live = self.decode_live().unwrap_or_else(|_| LiveDocs::default());
        let live = Arc::new(live);
        self.cache.lock().live = Some(Arc::clone(&live));
        live
    }

    /// Base liveness (before the shard's delete delta).
    pub fn is_live(&self, doc: u32) -> bool {
        self.live().is_live(doc)
    }

    fn decode_live(&self) -> Result<LiveDocs, SegmentError> {
        match self.decode_section(SectionId::Live, SEGMENT_WIDE)? {
            Some(blocks) => {
                let payload = blocks.into_iter().next().ok_or_else(|| {
                    SegmentError::corrupt("LIVE", "live section has no block")
                })?;
                LiveDocs::decode(&payload, self.footer.max_doc)
            }
            None => Ok(LiveDocs::all_live(self.footer.max_doc)),
        }
    }

    /// `FIELD_STATS`, used by BM25 `idf` without scanning `TERMS`.
    pub fn field_stats(&self) -> Result<Arc<Vec<FieldStat>>, SegmentError> {
        if let Some(cached) = &self.cache.lock().field_stats {
            return Ok(Arc::clone(cached));
        }
        let stats = match self.decode_section(SectionId::FieldStats, SEGMENT_WIDE)? {
            Some(blocks) => {
                let payload = blocks.into_iter().next().ok_or_else(|| {
                    SegmentError::corrupt("FIELD_STATS", "stats section has no block")
                })?;
                Arc::new(parse_field_stats(&payload, &self.footer)?)
            }
            None => Arc::new(Vec::new()),
        };
        self.cache.lock().field_stats = Some(Arc::clone(&stats));
        Ok(stats)
    }

    pub fn stat_of(&self, field_id: u16) -> Result<Option<FieldStat>, SegmentError> {
        Ok(self
            .field_stats()?
            .iter()
            .find(|stat| stat.field_id == field_id)
            .copied())
    }

    /// Every section id present, for `_field_caps`.
    pub fn section_ids(&self) -> Vec<u16> {
        let mut ids: Vec<u16> = self
            .sections
            .values()
            .map(|view| view.entry.section_id)
            .collect();
        ids.sort_unstable();
        ids.dedup();
        ids
    }
}

/// Write a segment file atomically and return its metadata.
pub fn write_segment(
    path: &Path,
    input: &SegmentInput,
    config: &SegmentConfig,
) -> Result<SegmentMetadata, SegmentError> {
    let assembled = assemble_segment(input, config)?;
    blocking::write_atomic("segment_write", path, &assembled.bytes)?;
    Ok(assembled.metadata)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::seg::footer::MAX_DOCS_PER_BLOCK;

    fn demo_input() -> SegmentInput {
        let title = vec![
            TermPostings {
                term: b"alpha".to_vec(),
                postings: vec![
                    Posting {
                        doc: 0,
                        freq: 2,
                        positions: vec![0, 2],
                        offsets: vec![(0, 5), (6, 11)],
                    },
                    Posting {
                        doc: 1,
                        freq: 1,
                        positions: vec![1],
                        offsets: vec![(0, 5)],
                    },
                ],
            },
            TermPostings {
                term: b"beta".to_vec(),
                postings: vec![Posting {
                    doc: 1,
                    freq: 1,
                    positions: vec![0],
                    offsets: vec![(6, 10)],
                }],
            },
        ];
        let title_field = FieldInput::new("title", TypeId::Text)
            .with_terms(title)
            .with_norms(Norms::new(vec![2, 2, 0]));
        let tag_field = FieldInput::new("tag", TypeId::Keyword)
            .with_terms(vec![
                TermPostings {
                    term: b"red".to_vec(),
                    postings: vec![Posting {
                        doc: 0,
                        freq: 1,
                        ..Posting::default()
                    }],
                },
                TermPostings {
                    term: b"blue".to_vec(),
                    postings: vec![Posting {
                        doc: 2,
                        freq: 1,
                        ..Posting::default()
                    }],
                },
            ])
            .with_dv_ord(DvOrd::from_positions(2, &[Some(0), None, Some(1)]).unwrap());
        let num_field = FieldInput::new("n", TypeId::Long)
            .with_dv_num(DvNum::from_optional(8, &[Some(10), Some(-2), None]))
            .with_dv_sorted(DvSorted::from_optional(8, &[Some(10), Some(2), None]).unwrap());
        let stored = StoredFields::from_entries([
            (0, br#"{"title":"alpha alpha","tag":"red","n":10}"#.to_vec()),
            (1, br#"{"title":"beta alpha","n":-2}"#.to_vec()),
            (2, br#"{"tag":"blue"}"#.to_vec()),
        ])
        .unwrap();
        SegmentInput::new(3)
            .with_fields(vec![title_field, tag_field, num_field])
            .with_stored(stored)
    }

    fn config() -> SegmentConfig {
        SegmentConfig::new(Uuid::from_u128(0xabc), 0)
            .with_segment(Uuid::from_u128(0xdef))
            .with_created_lsn(99)
    }

    #[test]
    fn a_full_segment_roundtrips_every_section() {
        let assembled = assemble_segment(&demo_input(), &config()).unwrap();
        assert_eq!(&assembled.bytes[..4], b"SSB1");
        let reader = SegmentReader::from_bytes(assembled.bytes.clone()).unwrap();
        assert_eq!(reader.segment_id(), Uuid::from_u128(0xdef));
        assert_eq!(reader.index_uuid(), Uuid::from_u128(0xabc));
        assert_eq!(reader.doc_count(), 3);
        assert_eq!(reader.max_doc(), 3);
        assert_eq!(reader.fields().len(), 3);
        assert_eq!(reader.field_id("title"), Some(1));

        let terms = reader.terms(1).unwrap().unwrap();
        assert_eq!(terms.len(), 2);
        assert_eq!(terms.get(b"alpha").unwrap().doc_freq, 2);
        assert_eq!(terms.prefix(b"a", 1024).unwrap(), vec![0]);

        let postings = reader.postings(1).unwrap();
        assert_eq!(postings.len(), 2);
        assert_eq!(postings[0].postings.len(), 2);
        assert_eq!(postings[0].postings[1].positions, vec![1]);
        assert_eq!(postings[0].postings[0].offsets, vec![(0, 5), (6, 11)]);

        let norms = reader.norms(1).unwrap().unwrap();
        assert_eq!(norms.lengths, vec![2, 2, 0]);
        assert!((norms.norm(0) - std::f32::consts::FRAC_1_SQRT_2).abs() < 1e-6);

        let ord = reader.dv_ord(2).unwrap().unwrap();
        assert_eq!(ord.position(0), Some(0));
        assert_eq!(ord.position(1), None);
        assert_eq!(ord.position(2), Some(1));

        let num = reader.dv_num(3).unwrap().unwrap();
        assert_eq!(num.value(0), Some(10));
        assert_eq!(num.value(2), None);

        let sorted = reader.dv_sorted(3).unwrap().unwrap();
        assert_eq!(sorted.range(Some(2), Some(10)), vec![1, 0]);

        assert_eq!(
            reader.stored_doc(0).unwrap().unwrap(),
            br#"{"title":"alpha alpha","tag":"red","n":10}"#
        );
        assert_eq!(reader.stored_doc(2).unwrap().unwrap(), br#"{"tag":"blue"}"#);

        assert!(reader.is_live(2));
        assert_eq!(reader.live().len(), 3);

        let stats = reader.field_stats().unwrap();
        // `title` and `tag` have dictionaries; `n` has doc values only.
        assert_eq!(stats.len(), 2);
        assert_eq!(stats[0].field_id, 1);
        assert_eq!(stats[0].doc_count, 2);
        assert_eq!(stats[0].sum_doc_freq, 3);
        assert_eq!(stats[0].sum_total_term_freq, 4);
        assert_eq!(reader.stat_of(1).unwrap().unwrap(), stats[0]);

        assert_eq!(
            reader.section_ids(),
            vec![1, 2, 4, 5, 6, 7, 8, 9, 10, 11]
        );
    }

    #[test]
    fn a_deleted_doc_is_not_live_but_still_stored() {
        let mut input = demo_input();
        input.live = Some(LiveDocs::from_docs([0, 2], 3).unwrap());
        input.doc_count = 2;
        let assembled = assemble_segment(&input, &config()).unwrap();
        assert_eq!(assembled.metadata.doc_count, 2);
        let reader = SegmentReader::from_bytes(assembled.bytes).unwrap();
        assert!(reader.is_live(0));
        assert!(!reader.is_live(1));
        assert!(reader.stored_doc(1).unwrap().is_some());
        let delta = DeleteDelta::from_docs([1]);
        assert!(!delta.is_live(&reader.live(), 1));
        assert_eq!(delta.effective_live(&reader.live()).len(), 2);
    }

    #[test]
    fn a_segment_file_is_written_and_mapped_back() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("seg").join("one.seg");
        let metadata = write_segment(&path, &demo_input(), &config()).unwrap();
        assert_eq!(metadata.doc_count, 3);
        assert_eq!(metadata.bytes, std::fs::metadata(&path).unwrap().len());
        assert!(!path.with_extension("seg.tmp").exists());
        let reader = SegmentReader::open(&path).unwrap();
        assert_eq!(reader.doc_count(), 3);
        assert!(reader.terms(1).unwrap().is_some());
    }

    #[test]
    fn a_version_two_segment_is_refused_not_reinterpreted() {
        let mut assembled = assemble_segment(&demo_input(), &config()).unwrap();
        let footer_start = assembled.bytes.len() - assembled.footer.footer_len as usize;
        assembled.bytes[footer_start + 4..footer_start + 6].copy_from_slice(&2u16.to_le_bytes());
        // Re-checksum so the version is the condition that fires.
        let crc_offset = assembled.bytes.len() - footer::TRAILER_LEN;
        let crc = crc32fast::hash(&assembled.bytes[footer_start..crc_offset]);
        assembled.bytes[crc_offset..crc_offset + 4].copy_from_slice(&crc.to_le_bytes());
        match SegmentReader::from_bytes(assembled.bytes).unwrap_err() {
            SegmentError::SegmentVersionRefused { found, supported } => {
                assert_eq!((found, supported), (2, 1));
            }
            other => panic!("expected a version refusal, got {other:?}"),
        }
    }

    #[test]
    fn a_truncated_segment_is_refused() {
        let assembled = assemble_segment(&demo_input(), &config()).unwrap();
        let mut bytes = assembled.bytes;
        bytes.truncate(bytes.len() - 12);
        assert!(matches!(
            SegmentReader::from_bytes(bytes).unwrap_err(),
            SegmentError::FooterLength { .. }
        ));
    }

    #[test]
    fn a_corrupted_footer_and_a_corrupted_section_are_refused() {
        let assembled = assemble_segment(&demo_input(), &config()).unwrap();
        let footer_start = assembled.bytes.len() - assembled.footer.footer_len as usize;

        let mut footer_flip = assembled.bytes.clone();
        footer_flip[footer_start + 8] ^= 0xff;
        assert_eq!(
            SegmentReader::from_bytes(footer_flip).unwrap_err().code(),
            "footer_checksum_failed"
        );

        // Flip a payload byte inside the first section's first block.
        let first = assembled.footer.sections[0].first_block_off as usize;
        let mut block_flip = assembled.bytes.clone();
        block_flip[first + section::CLEARTEXT_HEADER_LEN + 1] ^= 0xff;
        assert_eq!(
            SegmentReader::from_bytes(block_flip).unwrap_err().code(),
            "truncated_segment"
        );
    }

    #[test]
    fn every_section_alone_survives_a_roundtrip() {
        // Section 1–14 round-trip is covered by the per-module tests; here the
        // assembled table is checked for the ones Increment 1 writes, plus a
        // segment with only STORED and LIVE.
        let input = SegmentInput::new(1).with_stored(
            StoredFields::from_entries([(0, b"{}".to_vec())]).unwrap(),
        );
        let assembled = assemble_segment(&input, &config()).unwrap();
        let reader = SegmentReader::from_bytes(assembled.bytes).unwrap();
        let ids: Vec<u16> = reader.section_ids();
        assert_eq!(ids, vec![SectionId::Stored.id(), SectionId::Live.id(), SectionId::ChunkIndex.id()]);
        assert_eq!(reader.terms(9).unwrap(), None);
        assert_eq!(reader.norms(9).unwrap(), None);
        assert_eq!(reader.dv_num(9).unwrap(), None);
        assert_eq!(reader.dv_sorted(9).unwrap(), None);
        assert_eq!(reader.dv_ord(9).unwrap(), None);
        assert_eq!(reader.postings(9).unwrap().len(), 0);
        assert_eq!(reader.field_stats().unwrap().len(), 0);
    }

    #[test]
    fn a_doc_value_count_that_disagrees_with_max_doc_is_refused() {
        let input = SegmentInput::new(4).with_fields(vec![
            FieldInput::new("n", TypeId::Long)
                .with_dv_num(DvNum::from_optional(8, &[Some(1), Some(2)])),
        ]);
        let error = assemble_segment(&input, &config()).unwrap_err();
        assert!(error.to_string().contains("DV_NUM doc_count"), "{error}");

        let input = SegmentInput::new(4).with_fields(vec![
            FieldInput::new("t", TypeId::Text).with_norms(Norms::new(vec![1, 2])),
        ]);
        assert!(matches!(
            assemble_segment(&input, &config()).unwrap_err(),
            SegmentError::NormCount { .. }
        ));
    }

    fn multi_block_stored_fixture() -> (StoredFields, Vec<(u32, Vec<u8>)>) {
        let docs: Vec<(u32, Vec<u8>)> = (0..(crate::seg::stored::STORED_BLOCK_MAX_DOCS as u32 * 2 + 5))
            .map(|doc| (doc, format!(r#"{{"doc":{doc}}}"#).into_bytes()))
            .collect();
        let stored = StoredFields::from_entries(docs.clone()).unwrap();
        (stored, docs)
    }

    #[test]
    fn stored_doc_uses_multi_block_chunk_index_lookup() {
        let (stored, docs) = multi_block_stored_fixture();
        let input = SegmentInput::new(docs.len() as u32).with_stored(stored);
        let assembled = assemble_segment(&input, &config()).unwrap();
        let reader = SegmentReader::from_bytes(assembled.bytes).unwrap();
        let chunks = reader.stored_chunk_entries().unwrap();
        assert_eq!(chunks.len(), 3);
        assert_eq!(
            chunks
                .iter()
                .map(|entry| entry.item_count)
                .collect::<Vec<_>>(),
            vec![256, 256, 5]
        );
        for (doc, expected) in &docs {
            assert_eq!(
                reader.stored_doc(*doc).unwrap().as_deref(),
                Some(expected.as_slice()),
                "doc {doc}"
            );
        }
        assert_eq!(reader.stored_doc(600).unwrap(), None);
    }

    #[test]
    fn stored_doc_falls_back_when_legacy_segment_has_no_stored_chunks() {
        let (stored, docs) = multi_block_stored_fixture();
        let input = SegmentInput::new(docs.len() as u32).with_stored(stored);
        let assembled = assemble_segment_impl(&input, &config(), false).unwrap();
        let reader = SegmentReader::from_bytes(assembled.bytes).unwrap();
        assert!(reader.stored_chunk_entries().unwrap().is_empty());
        for doc in [0u32, 255, 256, 511, 512, 516] {
            assert_eq!(
                reader.stored_doc(doc).unwrap().as_deref(),
                Some(docs[doc as usize].1.as_slice()),
                "doc {doc}"
            );
        }
        assert_eq!(reader.stored_doc(600).unwrap(), None);
    }

    #[test]
    fn a_multi_block_postings_term_reassembles_in_full() {
        let postings: Vec<Posting> = (0..(MAX_DOCS_PER_BLOCK as u32 + 3))
            .map(|doc| Posting {
                doc,
                freq: 1,
                positions: vec![0],
                offsets: vec![(0, 1)],
            })
            .collect();
        let input = SegmentInput::new(MAX_DOCS_PER_BLOCK as u32 + 3).with_fields(vec![
            FieldInput::new("body", TypeId::Text).with_terms(vec![TermPostings {
                term: b"common".to_vec(),
                postings: postings.clone(),
            }]),
        ]);
        let assembled = assemble_segment(&input, &config()).unwrap();
        let reader = SegmentReader::from_bytes(assembled.bytes).unwrap();
        let decoded = reader.postings(1).unwrap();
        assert_eq!(decoded[0].postings, postings);
        assert_eq!(reader.doc_freq(1, b"common").unwrap(), Some(postings.len() as u32));
    }
}
