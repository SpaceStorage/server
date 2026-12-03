//! `023` T228: the segment-image fuzz harness (`T038`, `contracts/segment-format-v1.md`).
//!
//! A segment is the only durable artefact a reader trusts without a transaction
//! log, so a byte-level defect must be a *refusal*, never a panic and never a
//! silently different document set. This module fuzzes [`SegmentReader`] on
//! three axes:
//!
//! * **truncation** — every prefix length `0..len`, plus each section block
//!   boundary, the chunk index and the footer start, must refuse with a
//!   documented [`SegmentError`] code;
//! * **structural mutation** — the version, field/section counts, a field's
//!   type/flags/name, a section's ids/offsets/counts, the chunk-index range and
//!   the trailer, each corrupted with a fresh valid footer checksum (so the
//!   structural rule under test is the one that fires, not the checksum);
//! * **body mutation** — seeded flips inside postings/terms/norms/doc-values/
//!   stored/vector payloads, and a seeded sweep over the whole image.
//!
//! Every image that still opens is then *exercised*: `terms`, `postings`,
//! `doc_freq`, `norms`, `dv_ord`, `dv_num`, `dv_sorted`, `vectors`, `stored`,
//! `live`, `field_stats` and `stat_of` are read for every field and every doc.
//! Decoding may return an error; it may never panic.
//!
//! The fixture is built in-process from [`assemble_segment`] with deterministic
//! UUIDs, so the harness has no external corpus to drift.

use std::collections::BTreeMap;
use std::panic::{catch_unwind, AssertUnwindSafe};

use uuid::Uuid;

use super::section::CLEARTEXT_HEADER_LEN;
use super::{
    assemble_segment, DvNum, DvOrd, DvSorted, FieldInput, LiveDocs, Norms, Posting,
    SegmentConfig, SegmentInput, SegmentReader, StoredFields, TermPostings, TypeId,
    VectorColumn,
};

/// Every code a corrupt image may legally produce at open (`SegmentError::code`).
pub const REFUSAL_CODES: &[&str] = &[
    "not_a_segment",
    "unsupported_segment_version",
    "truncated_segment",
    "footer_checksum_failed",
    "footer_length_invalid",
    "unknown_section",
    "section_field_mismatch",
    "flag_section_mismatch",
    "postings_shape_invalid",
    "sorted_duplicate",
    "norm_count_invalid",
    "live_shape_invalid",
    "field_stats_shape_invalid",
];

/// A built segment image and its parsed footer.
#[derive(Debug, Clone)]
pub struct Fixture {
    pub image: Vec<u8>,
    pub footer: super::Footer,
}

/// A deterministic segment covering every Increment-1 section the reader
/// decodes: terms, postings (with positions/offsets), norms, doc values, stored,
/// live, chunk index, field stats and a dense vector column.
pub fn fixture() -> Fixture {
    let title = FieldInput::new("title", TypeId::Text)
        .with_terms(vec![
            TermPostings {
                term: b"alpha".to_vec(),
                postings: vec![
                    Posting {
                        doc: 0,
                        freq: 2,
                        positions: vec![0, 1],
                        offsets: vec![(0, 5), (6, 11)],
                    },
                    Posting {
                        doc: 1,
                        freq: 1,
                        positions: vec![0],
                        offsets: vec![(0, 4)],
                    },
                ],
            },
            TermPostings {
                term: b"beta".to_vec(),
                postings: vec![Posting {
                    doc: 1,
                    freq: 1,
                    positions: vec![5],
                    offsets: vec![(5, 9)],
                }],
            },
        ])
        .with_norms(Norms::new(vec![2, 2, 0]));
    let tag = FieldInput::new("tag", TypeId::Keyword)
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
    let number = FieldInput::new("n", TypeId::Long)
        .with_dv_num(DvNum::from_optional(8, &[Some(10), Some(-2), None]))
        .with_dv_sorted(DvSorted::from_optional(8, &[Some(10), Some(2), None]).unwrap());
    let embedding = FieldInput::new("embedding", TypeId::KnnVector).with_vectors(
        VectorColumn::from_entries(
            3,
            [
                (0, vec![1.0, 0.0, 0.0]),
                (1, vec![0.0, 1.0, 0.0]),
                (2, vec![0.5, 0.5, 0.5]),
            ],
        )
        .unwrap(),
    );
    let stored = StoredFields::from_entries([
        (0, br#"{"title":"alpha alpha","tag":"red","n":10}"#.to_vec()),
        (1, br#"{"title":"beta alpha","n":-2}"#.to_vec()),
        (2, br#"{"tag":"blue"}"#.to_vec()),
    ])
    .unwrap();

    let input = SegmentInput::new(3)
        .with_fields(vec![title, tag, number, embedding])
        .with_stored(stored)
        .with_live(LiveDocs::all_live(3));
    let config = SegmentConfig::new(Uuid::from_u128(0xabc), 0)
        .with_segment(Uuid::from_u128(0xdef))
        .with_created_lsn(99);
    let assembled = assemble_segment(&input, &config).expect("the fuzz fixture assembles");
    Fixture {
        image: assembled.bytes,
        footer: assembled.footer,
    }
}

impl Fixture {
    /// Absolute offset of the `SGF1` magic.
    pub fn footer_start(&self) -> usize {
        self.image
            .len()
            .saturating_sub(self.footer.footer_len as usize)
    }
}

/// The outcome of one fuzzed image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    Refused(&'static str),
    Opened,
    Panicked(String),
}

/// Aggregate of one sweep.
#[derive(Debug, Clone, Default)]
pub struct Report {
    pub attempts: usize,
    pub refused: usize,
    pub opened: usize,
    pub exercised: usize,
    pub panics: Vec<String>,
    pub codes: BTreeMap<&'static str, usize>,
}

impl Report {
    fn record(&mut self, label: &str, verdict: Verdict) {
        self.attempts += 1;
        match verdict {
            Verdict::Refused(code) => {
                self.refused += 1;
                *self.codes.entry(code).or_default() += 1;
            }
            Verdict::Opened => {
                self.opened += 1;
                self.exercised += 1;
            }
            Verdict::Panicked(detail) => {
                self.panics.push(format!("{label}: {detail}"));
            }
        }
    }

    /// True when no image ever panicked and every code is documented.
    pub fn is_clean(&self) -> bool {
        self.panics.is_empty()
            && self
                .codes
                .keys()
                .all(|code| REFUSAL_CODES.contains(code))
    }

    pub fn summary(&self) -> String {
        format!(
            "attempts={} refused={} opened={} exercised={} panics={} codes={:?}",
            self.attempts,
            self.refused,
            self.opened,
            self.exercised,
            self.panics.len(),
            self.codes
        )
    }
}

/// Open one image behind a panic guard, then exercise it when it opens.
pub fn inspect(image: Vec<u8>) -> Verdict {
    match catch_unwind(AssertUnwindSafe(|| SegmentReader::from_bytes(image))) {
        Err(payload) => Verdict::Panicked(panic_text(payload.as_ref())),
        Ok(Err(error)) => Verdict::Refused(error.code()),
        Ok(Ok(reader)) => match catch_unwind(AssertUnwindSafe(|| exercise(&reader))) {
            Err(payload) => Verdict::Panicked(panic_text(payload.as_ref())),
            Ok(_reads) => Verdict::Opened,
        },
    }
}

fn panic_text(payload: &(dyn std::any::Any + Send)) -> String {
    payload
        .downcast_ref::<&str>()
        .map(|text| (*text).to_string())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "a non-string panic payload".to_string())
}

/// Read every decoded surface of an opened segment. Errors are expected on a
/// mutated image; a panic is the failure this function exists to catch.
pub fn exercise(reader: &SegmentReader) -> usize {
    let mut reads = 0usize;
    for field in reader.fields() {
        let id = field.field_id;
        reads += 1;
        let _ = reader.terms(id);
        let _ = reader.postings(id);
        let _ = reader.doc_freq(id, b"alpha");
        let _ = reader.norms(id);
        let _ = reader.dv_ord(id);
        let _ = reader.dv_num(id);
        let _ = reader.dv_sorted(id);
        let _ = reader.vectors(id);
        let _ = reader.stat_of(id);
        reads += 9;
    }
    let max_doc = reader.max_doc();
    for doc in 0..max_doc {
        let _ = reader.stored_doc(doc);
        let _ = reader.is_live(doc);
        reads += 2;
    }
    let _ = reader.stored();
    let _ = reader.live();
    let _ = reader.field_stats();
    let _ = reader.section_ids();
    reads += 4;
    reads
}

/// Every prefix length, plus each structural boundary, deduplicated.
pub fn truncation_points(fixture: &Fixture) -> Vec<usize> {
    let len = fixture.image.len();
    let mut points: Vec<usize> = (0..len).collect();
    for section in &fixture.footer.sections {
        points.push(section.first_block_off as usize);
        points.push(section.first_block_off as usize + CLEARTEXT_HEADER_LEN);
        points.push(section.first_block_off as usize + CLEARTEXT_HEADER_LEN + 1);
    }
    points.push(fixture.footer.chunk_index_off as usize);
    points.push(fixture.footer_start());
    points.push(fixture.footer_start() + 4);
    points.push(len - 8);
    points.push(len - 1);
    points.retain(|point| *point < len);
    points.sort_unstable();
    points.dedup();
    points
}

/// Absolute offsets of the footer's structural fields, in wire order.
pub fn structural_offsets(fixture: &Fixture) -> Vec<(&'static str, usize)> {
    let start = fixture.footer_start();
    let mut out = vec![
        ("footer.version", start + 4),
        ("footer.segment_id", start + 6),
        ("footer.index_uuid", start + 22),
        ("footer.shard_id", start + 38),
        ("footer.doc_count", start + 42),
        ("footer.max_doc", start + 46),
        ("footer.created_lsn", start + 50),
        ("footer.field_count", start + 58),
    ];
    let mut cursor = start + 60;
    for field in &fixture.footer.fields {
        out.push(("field.field_id", cursor));
        out.push(("field.type_id", cursor + 2));
        out.push(("field.flags", cursor + 3));
        out.push(("field.name_len", cursor + 5));
        out.push(("field.name", cursor + 7));
        cursor += 7 + field.name.len();
    }
    out.push(("footer.section_count", cursor));
    cursor += 2;
    for _section in &fixture.footer.sections {
        out.push(("section.section_id", cursor));
        out.push(("section.field_id", cursor + 2));
        out.push(("section.codec_id", cursor + 4));
        out.push(("section.encoding_id", cursor + 6));
        out.push(("section.first_block_off", cursor + 8));
        out.push(("section.block_count", cursor + 16));
        out.push(("section.item_count", cursor + 20));
        out.push(("section.uncompressed_bytes", cursor + 28));
        cursor += 36;
    }
    out.push(("footer.chunk_index_off", cursor));
    out.push(("footer.chunk_index_len", cursor + 8));
    cursor += 12;
    // The stored CRC is deliberately absent: re-signing would overwrite the
    // mutation. A checksum mismatch is proven separately, without re-signing.
    debug_assert_eq!(cursor + 8, start + fixture.footer.footer_len as usize);
    out.push(("footer.footer_len", cursor + 4));
    out
}

/// Offsets inside section payloads (after the block header) and block headers.
pub fn body_offsets(fixture: &Fixture) -> Vec<(&'static str, usize)> {
    let mut out = Vec::new();
    for section in &fixture.footer.sections {
        let header = section.first_block_off as usize;
        out.push(("block.header", header));
        out.push(("block.payload", header + CLEARTEXT_HEADER_LEN));
        // A payload is compressed; the byte after the header is ciphertext or a
        // codec frame, still a valid mutation site.
        out.push(("block.payload+1", header + CLEARTEXT_HEADER_LEN + 1));
    }    out.push(("chunk_index", fixture.footer.chunk_index_off as usize));
    out
}

/// Recompute the footer checksum so a structural mutation is not masked by
/// `footer_checksum_failed`.
///
/// The format's CRC covers **only the footer slice** (`SGF1` … the byte before
/// the stored CRC), never the section body, so the trailer is read first and the
/// hash is taken over `[footer_start .. len - 8)`.
pub fn resign(image: &mut [u8]) -> bool {
    let len = image.len();
    if len < 8 {
        return false;
    }
    let declared = u32::from_le_bytes([
        image[len - 4],
        image[len - 3],
        image[len - 2],
        image[len - 1],
    ]) as usize;
    if declared < 8 || declared > len {
        return false;
    }
    let start = len - declared;
    let crc = crc32fast::hash(&image[start..len - 8]);
    image[len - 8..len - 4].copy_from_slice(&crc.to_le_bytes());
    true
}

fn flip(image: &[u8], offset: usize, mask: u8) -> Option<Vec<u8>> {
    let mut out = image.to_vec();
    *out.get_mut(offset)? ^= mask;
    resign(&mut out);
    Some(out)
}

/// Truncate at every length and every section boundary; all must refuse.
pub fn truncation_sweep(fixture: &Fixture) -> Report {
    let mut report = Report::default();
    for length in truncation_points(fixture) {
        let image = fixture.image[..length].to_vec();
        report.record(&format!("truncate to {length}"), inspect(image));
    }
    report
}

/// Corrupt every structural field and every block boundary with a valid footer
/// checksum; an image may open (a benign value) but may never panic.
pub fn structural_sweep(fixture: &Fixture) -> Report {
    let mut report = Report::default();
    for (label, offset) in structural_offsets(fixture) {
        for mask in [0x01u8, 0x80, 0xff] {
            if let Some(image) = flip(&fixture.image, offset, mask) {
                report.record(&format!("{label} ^= {mask:#04x}"), inspect(image));
            }
        }
    }
    for (label, offset) in body_offsets(fixture) {
        if let Some(image) = flip(&fixture.image, offset, 0xff) {
            report.record(&format!("{label} ^= 0xff"), inspect(image));
        }
    }
    report
}

/// Deterministic xorshift64, matching the HTTP harness (`T227`).
#[derive(Debug, Clone)]
pub struct Rng {
    state: u64,
}

impl Rng {
    pub fn new(seed: u64) -> Self {
        Self {
            state: if seed == 0 { 0x9e37_79b9_7f4a_7c15 } else { seed },
        }
    }

    pub fn next_u64(&mut self) -> u64 {
        let mut x = self.state;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.state = x;
        x
    }

    pub fn below(&mut self, n: usize) -> usize {
        if n == 0 {
            0
        } else {
            (self.next_u64() % n as u64) as usize
        }
    }
}

/// Seeded body mutations: flip 1–8 bits at a random offset, re-sign, open.
pub fn mutation_sweep(fixture: &Fixture, seed: u64, trials: usize) -> Report {
    let mut report = Report::default();
    let mut rng = Rng::new(seed);
    let len = fixture.image.len();
    for _ in 0..trials {
        let offset = rng.below(len);
        let flips = 1 + rng.below(8);
        let mut image = fixture.image.clone();
        for _ in 0..flips {
            image[offset] ^= 1 << rng.below(8);
        }
        resign(&mut image);
        report.record(&format!("seed {seed} offset {offset}"), inspect(image));
    }
    report
}
