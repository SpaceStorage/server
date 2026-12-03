//! The `SGF1` footer and the frozen section/type id tables
//! (`contracts/segment-format-v1.md` §2/§4/§6; `T031`/`T032`).
//!
//! The footer is the last structure in a segment and is found from the trailing
//! `footer_len` (`T031`): `len-4 → footer_len → len-footer_len`. `SGF1` magic is
//! first in the footer so a candidate footer is validated before any length is
//! trusted, and `crc32` covers everything before its own field.

use crate::mapping::FieldTypeId;
use crate::seg::error::SegmentError;

use super::section::SectionEntry;

/// Footer magic: `SGF1` over `SSB1` (`contracts/segment-format-v1.md` §1).
pub const MAGIC: [u8; 4] = *b"SGF1";
/// The one segment version this release writes and reads.
pub const SEGMENT_VERSION: u16 = 1;
/// `crc32(4) ‖ footer_len(4)`.
pub const TRAILER_LEN: usize = 8;
/// The smallest legal footer: every fixed field, zero fields and zero sections.
pub const MIN_FOOTER_LEN: usize = 4 + 2 + 16 + 16 + 4 + 4 + 4 + 8 + 2 + 2 + 8 + 4 + TRAILER_LEN;
/// `0xFFFF` in a section entry means "segment-wide", not a field.
pub const SEGMENT_WIDE: u16 = u16::MAX;
/// Doc ids are `0..max_doc`; the contract's postings block cap is 4 096 docs.
pub const MAX_DOCS_PER_BLOCK: usize = 4_096;

/// A section id from the contract's frozen table (§4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u16)]
pub enum SectionId {
    Terms = 1,
    Postings = 2,
    Positions = 3,
    Norms = 4,
    DvOrd = 5,
    DvNum = 6,
    DvSorted = 7,
    Stored = 8,
    Live = 9,
    ChunkIndex = 10,
    FieldStats = 11,
    Completion = 12,
    Percolator = 13,
    GeoCells = 14,
    /// Dense per-doc vectors of a `knn_vector` field (Increment 6; §5.11).
    Vector = 15,
}

impl SectionId {
    pub const ALL: &'static [SectionId] = &[
        Self::Terms,
        Self::Postings,
        Self::Positions,
        Self::Norms,
        Self::DvOrd,
        Self::DvNum,
        Self::DvSorted,
        Self::Stored,
        Self::Live,
        Self::ChunkIndex,
        Self::FieldStats,
        Self::Completion,
        Self::Percolator,
        Self::GeoCells,
        Self::Vector,
    ];

    pub fn id(self) -> u16 {
        self as u16
    }

    pub fn from_id(id: u16) -> Result<Self, SegmentError> {
        Self::ALL
            .iter()
            .copied()
            .find(|section| section.id() == id)
            .ok_or(SegmentError::UnknownSection { id })
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Terms => "TERMS",
            Self::Postings => "POSTINGS",
            Self::Positions => "POSITIONS",
            Self::Norms => "NORMS",
            Self::DvOrd => "DV_ORD",
            Self::DvNum => "DV_NUM",
            Self::DvSorted => "DV_SORTED",
            Self::Stored => "STORED",
            Self::Live => "LIVE",
            Self::ChunkIndex => "CHUNK_INDEX",
            Self::FieldStats => "FIELD_STATS",
            Self::Completion => "COMPLETION",
            Self::Percolator => "PERCOLATOR",
            Self::GeoCells => "GEO_CELLS",
            Self::Vector => "VECTOR",
        }
    }

    /// True for the sections the Increment-1 writer emits.
    pub fn is_increment_1(self) -> bool {
        matches!(
            self,
            Self::Terms
                | Self::Postings
                | Self::Norms
                | Self::DvOrd
                | Self::DvNum
                | Self::DvSorted
                | Self::Stored
                | Self::Live
                | Self::ChunkIndex
                | Self::FieldStats
                | Self::Vector
        )
    }
}

/// A field type id from the contract's frozen append-only table (§6).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u8)]
pub enum TypeId {
    Text = 1,
    MatchOnlyText = 2,
    Keyword = 3,
    ConstantKeyword = 4,
    Wildcard = 5,
    Long = 6,
    Integer = 7,
    Short = 8,
    Byte = 9,
    Double = 10,
    Float = 11,
    HalfFloat = 12,
    ScaledFloat = 13,
    UnsignedLong = 14,
    Date = 15,
    DateNanos = 16,
    Boolean = 17,
    Ip = 18,
    Binary = 19,
    GeoPoint = 20,
    GeoShape = 21,
    Object = 22,
    Nested = 23,
    Join = 24,
    RankFeature = 25,
    RankFeatures = 26,
    Completion = 27,
    TokenCount = 28,
    Percolator = 29,
    FlatObject = 30,
    Alias = 31,
    KnnVector = 32,
    Derived = 33,
    IpRange = 34,
    SearchAsYouType = 35,
    Histogram = 36,
}

impl TypeId {
    pub const ALL: &'static [TypeId] = &[
        Self::Text,
        Self::MatchOnlyText,
        Self::Keyword,
        Self::ConstantKeyword,
        Self::Wildcard,
        Self::Long,
        Self::Integer,
        Self::Short,
        Self::Byte,
        Self::Double,
        Self::Float,
        Self::HalfFloat,
        Self::ScaledFloat,
        Self::UnsignedLong,
        Self::Date,
        Self::DateNanos,
        Self::Boolean,
        Self::Ip,
        Self::Binary,
        Self::GeoPoint,
        Self::GeoShape,
        Self::Object,
        Self::Nested,
        Self::Join,
        Self::RankFeature,
        Self::RankFeatures,
        Self::Completion,
        Self::TokenCount,
        Self::Percolator,
        Self::FlatObject,
        Self::Alias,
        Self::KnnVector,
        Self::Derived,
        Self::IpRange,
        Self::SearchAsYouType,
        Self::Histogram,
    ];

    pub fn id(self) -> u8 {
        self as u8
    }

    pub fn from_id(id: u8) -> Result<Self, SegmentError> {
        Self::ALL
            .iter()
            .copied()
            .find(|ty| ty.id() == id)
            .ok_or_else(|| SegmentError::corrupt("FOOTER", format!("unknown type id [{id}]")))
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::MatchOnlyText => "match_only_text",
            Self::Keyword => "keyword",
            Self::ConstantKeyword => "constant_keyword",
            Self::Wildcard => "wildcard",
            Self::Long => "long",
            Self::Integer => "integer",
            Self::Short => "short",
            Self::Byte => "byte",
            Self::Double => "double",
            Self::Float => "float",
            Self::HalfFloat => "half_float",
            Self::ScaledFloat => "scaled_float",
            Self::UnsignedLong => "unsigned_long",
            Self::Date => "date",
            Self::DateNanos => "date_nanos",
            Self::Boolean => "boolean",
            Self::Ip => "ip",
            Self::Binary => "binary",
            Self::GeoPoint => "geo_point",
            Self::GeoShape => "geo_shape",
            Self::Object => "object",
            Self::Nested => "nested",
            Self::Join => "join",
            Self::RankFeature => "rank_feature",
            Self::RankFeatures => "rank_features",
            Self::Completion => "completion",
            Self::TokenCount => "token_count",
            Self::Percolator => "percolator",
            Self::FlatObject => "flat_object",
            Self::Alias => "alias",
            Self::KnnVector => "knn_vector",
            Self::Derived => "derived",
            Self::IpRange => "ip_range",
            Self::SearchAsYouType => "search_as_you_type",
            Self::Histogram => "histogram",
        }
    }

    /// Map the Increment-1 mapping type onto the frozen segment type id.
    pub fn of(field_type: FieldTypeId) -> Self {
        match field_type {
            FieldTypeId::Text => Self::Text,
            FieldTypeId::Keyword => Self::Keyword,
            FieldTypeId::Long => Self::Long,
            FieldTypeId::Integer => Self::Integer,
            FieldTypeId::Double => Self::Double,
            FieldTypeId::Float => Self::Float,
            FieldTypeId::Boolean => Self::Boolean,
            FieldTypeId::Date => Self::Date,
            FieldTypeId::Ip => Self::Ip,
            FieldTypeId::Object => Self::Object,
            FieldTypeId::Nested => Self::Nested,
            FieldTypeId::Alias => Self::Alias,
            FieldTypeId::MatchOnlyText => Self::MatchOnlyText,
            FieldTypeId::ConstantKeyword => Self::ConstantKeyword,
            FieldTypeId::Wildcard => Self::Wildcard,
            FieldTypeId::Short => Self::Short,
            FieldTypeId::Byte => Self::Byte,
            FieldTypeId::HalfFloat => Self::HalfFloat,
            FieldTypeId::ScaledFloat => Self::ScaledFloat,
            FieldTypeId::UnsignedLong => Self::UnsignedLong,
            FieldTypeId::DateNanos => Self::DateNanos,
            FieldTypeId::Binary => Self::Binary,
            FieldTypeId::GeoPoint => Self::GeoPoint,
            FieldTypeId::GeoShape => Self::GeoShape,
            FieldTypeId::Join => Self::Join,
            FieldTypeId::RankFeature => Self::RankFeature,
            FieldTypeId::RankFeatures => Self::RankFeatures,
            FieldTypeId::Completion => Self::Completion,
            FieldTypeId::TokenCount => Self::TokenCount,
            FieldTypeId::Percolator => Self::Percolator,
            FieldTypeId::FlatObject => Self::FlatObject,
            FieldTypeId::KnnVector => Self::KnnVector,
            FieldTypeId::Derived => Self::Derived,
            FieldTypeId::IpRange => Self::IpRange,
            FieldTypeId::SearchAsYouType => Self::SearchAsYouType,
            FieldTypeId::Histogram => Self::Histogram,
        }
    }

    /// Whether the type is doc-values-only (numeric/date order columns).
    pub fn is_sorted_numeric(self) -> bool {
        matches!(
            self,
            Self::Long
                | Self::Integer
                | Self::Short
                | Self::Byte
                | Self::Double
                | Self::Float
                | Self::HalfFloat
                | Self::ScaledFloat
                | Self::UnsignedLong
                | Self::Date
                | Self::DateNanos
                | Self::Boolean
                | Self::TokenCount
        )
    }

    /// The `DV_NUM` byte width this type uses (§5.5).
    pub fn value_width(self) -> u8 {
        match self {
            Self::Byte | Self::Boolean => 1,
            Self::Short | Self::HalfFloat => 2,
            Self::Integer | Self::Float | Self::ScaledFloat | Self::TokenCount => 4,
            Self::Ip => 16,
            _ => 8,
        }
    }
}

/// Field flag bits (`contracts/segment-format-v1.md` §3). Unknown bits are
/// preserved and ignored.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, PartialOrd, Ord)]
pub struct FieldFlags(pub u16);

impl FieldFlags {
    pub const NONE: Self = Self(0);
    pub const INDEXED: Self = Self(0x0001);
    pub const DOC_VALUES: Self = Self(0x0002);
    pub const STORED: Self = Self(0x0004);
    pub const NORMS: Self = Self(0x0008);
    pub const FREQS: Self = Self(0x0010);
    pub const POSITIONS: Self = Self(0x0020);
    pub const OFFSETS: Self = Self(0x0040);
    pub const MULTI_FIELD: Self = Self(0x0080);
    pub const RUNTIME: Self = Self(0x0100);
    pub const NESTED_ROOT: Self = Self(0x0200);
    /// The field carries a `VECTOR` section (Increment 6, section id 15).
    pub const VECTORS: Self = Self(0x0400);

    pub fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    pub fn with(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    pub fn bits(self) -> u16 {
        self.0
    }
}

impl std::ops::BitOr for FieldFlags {
    type Output = Self;

    fn bitor(self, rhs: Self) -> Self::Output {
        Self(self.0 | rhs.0)
    }
}

/// One field declared by the footer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FieldEntry {
    /// `1..=field_count`; `0` is reserved.
    pub field_id: u16,
    pub type_id: TypeId,
    pub flags: FieldFlags,
    /// UTF-8, validated on parse.
    pub name: String,
}

impl FieldEntry {
    pub fn new(field_id: u16, type_id: TypeId, flags: FieldFlags, name: impl Into<String>) -> Self {
        Self {
            field_id,
            type_id,
            flags,
            name: name.into(),
        }
    }
}

/// The whole `SGF1` footer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Footer {
    pub version: u16,
    pub segment_id: uuid::Uuid,
    pub index_uuid: uuid::Uuid,
    pub shard_id: u32,
    /// Live docs at creation.
    pub doc_count: u32,
    /// Doc ids are `0..max_doc`.
    pub max_doc: u32,
    pub created_lsn: u64,
    pub fields: Vec<FieldEntry>,
    /// Section table, sorted by `(section_id, field_id)`.
    pub sections: Vec<SectionEntry>,
    pub chunk_index_off: u64,
    pub chunk_index_len: u32,
    /// Over `[0 .. crc32_offset)`.
    pub crc32: u32,
    /// The whole footer length; the reader seeks `EOF-4` for it.
    pub footer_len: u32,
}

/// Identity fields a fresh footer needs; the counts and checksum are computed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FooterHeader {
    pub segment_id: uuid::Uuid,
    pub index_uuid: uuid::Uuid,
    pub shard_id: u32,
    pub doc_count: u32,
    pub max_doc: u32,
    pub created_lsn: u64,
}

impl Footer {
    /// Assemble a footer (the checksum is computed by [`Footer::encode`]).
    pub fn new(header: FooterHeader, fields: Vec<FieldEntry>, sections: Vec<SectionEntry>) -> Self {
        Self {
            version: SEGMENT_VERSION,
            segment_id: header.segment_id,
            index_uuid: header.index_uuid,
            shard_id: header.shard_id,
            doc_count: header.doc_count,
            max_doc: header.max_doc,
            created_lsn: header.created_lsn,
            fields,
            sections,
            chunk_index_off: 0,
            chunk_index_len: 0,
            crc32: 0,
            footer_len: 0,
        }
    }

    /// The trailing bytes the reader uses to find the footer (`EOF-4`).
    pub fn trailing_len(&self) -> u32 {
        self.footer_len
    }

    /// The field entry for an id.
    pub fn field(&self, field_id: u16) -> Option<&FieldEntry> {
        self.fields.iter().find(|field| field.field_id == field_id)
    }

    /// The field entry for a name.
    pub fn field_by_name(&self, name: &str) -> Option<&FieldEntry> {
        self.fields.iter().find(|field| field.name == name)
    }

    /// Sections of one id, in table order.
    pub fn sections_of(&self, section_id: SectionId) -> impl Iterator<Item = &SectionEntry> {
        self.sections
            .iter()
            .filter(move |entry| entry.section_id == section_id.id())
    }

    fn write_into(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&MAGIC);
        out.extend_from_slice(&self.version.to_le_bytes());
        out.extend_from_slice(self.segment_id.as_bytes());
        out.extend_from_slice(self.index_uuid.as_bytes());
        out.extend_from_slice(&self.shard_id.to_le_bytes());
        out.extend_from_slice(&self.doc_count.to_le_bytes());
        out.extend_from_slice(&self.max_doc.to_le_bytes());
        out.extend_from_slice(&self.created_lsn.to_le_bytes());
        out.extend_from_slice(&(self.fields.len() as u16).to_le_bytes());
        for field in &self.fields {
            out.extend_from_slice(&field.field_id.to_le_bytes());
            out.push(field.type_id.id());
            out.extend_from_slice(&field.flags.bits().to_le_bytes());
            let name = field.name.as_bytes();
            out.extend_from_slice(&(name.len() as u16).to_le_bytes());
            out.extend_from_slice(name);
        }
        out.extend_from_slice(&(self.sections.len() as u16).to_le_bytes());
        for section in &self.sections {
            out.extend_from_slice(&section.section_id.to_le_bytes());
            out.extend_from_slice(&section.field_id.to_le_bytes());
            out.extend_from_slice(&section.codec_id.to_le_bytes());
            out.extend_from_slice(&section.encoding_id.to_le_bytes());
            out.extend_from_slice(&section.first_block_off.to_le_bytes());
            out.extend_from_slice(&section.block_count.to_le_bytes());
            out.extend_from_slice(&section.item_count.to_le_bytes());
            out.extend_from_slice(&section.uncompressed_bytes.to_le_bytes());
        }
        out.extend_from_slice(&self.chunk_index_off.to_le_bytes());
        out.extend_from_slice(&self.chunk_index_len.to_le_bytes());
    }

    /// Encode the footer, computing `crc32` and `footer_len`.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(256);
        self.write_into(&mut out);
        let crc = crc32fast::hash(&out);
        out.extend_from_slice(&crc.to_le_bytes());
        let footer_len = (out.len() + 4) as u32;
        out.extend_from_slice(&footer_len.to_le_bytes());
        out
    }

    /// Parse a footer slice that starts at the `SGF1` magic and ends at EOF.
    pub fn parse(bytes: &[u8]) -> Result<Self, SegmentError> {
        if bytes.len() < MIN_FOOTER_LEN {
            return Err(SegmentError::Truncated {
                section: "FOOTER".into(),
                need: MIN_FOOTER_LEN,
                have: bytes.len(),
            });
        }
        let found: [u8; 4] = [bytes[0], bytes[1], bytes[2], bytes[3]];
        if found != MAGIC {
            return Err(SegmentError::NotASegment { found });
        }
        let version = u16::from_le_bytes([bytes[4], bytes[5]]);
        if version != SEGMENT_VERSION {
            return Err(SegmentError::SegmentVersionRefused {
                found: version,
                supported: SEGMENT_VERSION,
            });
        }
        let footer_len = u32::from_le_bytes([
            bytes[bytes.len() - 4],
            bytes[bytes.len() - 3],
            bytes[bytes.len() - 2],
            bytes[bytes.len() - 1],
        ]);
        if footer_len as usize != bytes.len() {
            return Err(SegmentError::FooterLength {
                declared: footer_len,
                actual: bytes.len(),
            });
        }
        let crc_offset = bytes.len() - TRAILER_LEN;
        let stored = u32::from_le_bytes([
            bytes[crc_offset],
            bytes[crc_offset + 1],
            bytes[crc_offset + 2],
            bytes[crc_offset + 3],
        ]);
        let computed = crc32fast::hash(&bytes[..crc_offset]);
        if stored != computed {
            return Err(SegmentError::FooterChecksum { stored, computed });
        }

        let mut cursor = Cursor::new(&bytes[6..crc_offset], "FOOTER");
        let segment_id = cursor.uuid()?;
        let index_uuid = cursor.uuid()?;
        let shard_id = cursor.u32()?;
        let doc_count = cursor.u32()?;
        let max_doc = cursor.u32()?;
        let created_lsn = cursor.u64()?;
        let field_count = cursor.u16()? as usize;
        let mut fields = Vec::with_capacity(field_count.min(1024));
        for _ in 0..field_count {
            let field_id = cursor.u16()?;
            let type_id = TypeId::from_id(cursor.u8()?)?;
            let flags = FieldFlags(cursor.u16()?);
            let name_len = cursor.u16()? as usize;
            let name_bytes = cursor.bytes(name_len)?;
            let name = std::str::from_utf8(name_bytes)
                .map_err(|_| SegmentError::corrupt("FOOTER", "field name is not UTF-8"))?
                .to_string();
            fields.push(FieldEntry {
                field_id,
                type_id,
                flags,
                name,
            });
        }
        let section_count = cursor.u16()? as usize;
        let mut sections = Vec::with_capacity(section_count.min(1024));
        for _ in 0..section_count {
            let section = SectionEntry {
                section_id: cursor.u16()?,
                field_id: cursor.u16()?,
                codec_id: cursor.u16()?,
                encoding_id: cursor.u16()?,
                first_block_off: cursor.u64()?,
                block_count: cursor.u32()?,
                item_count: cursor.u64()?,
                uncompressed_bytes: cursor.u64()?,
            };
            sections.push(section);
        }
        let chunk_index_off = cursor.u64()?;
        let chunk_index_len = cursor.u32()?;
        if !cursor.is_empty() {
            return Err(SegmentError::corrupt(
                "FOOTER",
                format!("{} trailing footer bytes", cursor.remaining()),
            ));
        }

        let footer = Self {
            version,
            segment_id,
            index_uuid,
            shard_id,
            doc_count,
            max_doc,
            created_lsn,
            fields,
            sections,
            chunk_index_off,
            chunk_index_len,
            crc32: stored,
            footer_len,
        };
        footer.validate()?;
        Ok(footer)
    }

    /// Parse a whole segment image: find the footer from the trailing length and
    /// validate it against the file size.
    pub fn parse_from_file(image: &[u8]) -> Result<Self, SegmentError> {
        if image.len() < 4 {
            return Err(SegmentError::Truncated {
                section: "FOOTER".into(),
                need: 4,
                have: image.len(),
            });
        }
        let declared = u32::from_le_bytes([
            image[image.len() - 4],
            image[image.len() - 3],
            image[image.len() - 2],
            image[image.len() - 1],
        ]);
        let declared = declared as usize;
        if declared < MIN_FOOTER_LEN || declared > image.len() {
            return Err(SegmentError::FooterLength {
                declared: declared as u32,
                actual: image.len(),
            });
        }
        let footer = Self::parse(&image[image.len() - declared..])?;
        let body_end = image.len() - declared;
        if footer.chunk_index_off as usize + footer.chunk_index_len as usize > body_end {
            return Err(SegmentError::corrupt(
                "CHUNK_INDEX",
                "chunk index range runs past the segment body",
            ));
        }
        Ok(footer)
    }

    /// Structural validation from §2.1 rules 6–8.
    pub fn validate(&self) -> Result<(), SegmentError> {
        if self.doc_count > self.max_doc {
            return Err(SegmentError::corrupt(
                "FOOTER",
                format!(
                    "doc_count {} exceeds max_doc {}",
                    self.doc_count, self.max_doc
                ),
            ));
        }
        let mut seen_fields = std::collections::BTreeSet::new();
        for field in &self.fields {
            if field.field_id == 0 || !seen_fields.insert(field.field_id) {
                return Err(SegmentError::corrupt(
                    "FOOTER",
                    format!("field id [{}] is reserved or duplicated", field.field_id),
                ));
            }
        }
        let mut seen_sections = std::collections::BTreeSet::new();
        for section in &self.sections {
            // Unknown section ids are refused by name (§4).
            let _ = SectionId::from_id(section.section_id)?;
            if !seen_sections.insert((section.section_id, section.field_id)) {
                return Err(SegmentError::corrupt(
                    "FOOTER",
                    format!(
                        "duplicate section ({}, {})",
                        section.section_id, section.field_id
                    ),
                ));
            }
            if section.field_id != SEGMENT_WIDE
                && section.field_id != 0
                && !seen_fields.contains(&section.field_id)
            {
                return Err(SegmentError::SectionFieldMismatch {
                    section: section.section_id,
                    field: section.field_id,
                });
            }
            // Every section except `CHUNK_INDEX` itself must start inside the
            // body, before the chunk-index table. A footer-only fixture has
            // `chunk_index_off == 0`, in which case there is no body to fence.
            if self.chunk_index_off > 0
                && section.section_id != SectionId::ChunkIndex.id()
                && section.first_block_off > self.chunk_index_off
            {
                return Err(SegmentError::corrupt(
                    "FOOTER",
                    format!(
                        "section {} starts at {} after chunk_index_off {}",
                        section.section_id, section.first_block_off, self.chunk_index_off
                    ),
                ));
            }
        }
        // A field that claims a capability must carry the matching section.
        for field in &self.fields {
            if field.flags.contains(FieldFlags::DOC_VALUES)
                && !self
                    .sections
                    .iter()
                    .any(|section| section.field_id == field.field_id && is_dv_section(section.section_id))
            {
                return Err(SegmentError::FlagSectionMismatch {
                    field: field.name.clone(),
                    flag: "doc_values",
                });
            }
            if field.flags.contains(FieldFlags::VECTORS)
                && !self.sections.iter().any(|section| {
                    section.field_id == field.field_id
                        && section.section_id == SectionId::Vector.id()
                })
            {
                return Err(SegmentError::FlagSectionMismatch {
                    field: field.name.clone(),
                    flag: "vectors",
                });
            }
            if field.flags.contains(FieldFlags::INDEXED) {
                let has_terms = self.sections.iter().any(|section| {
                    section.field_id == field.field_id && section.section_id == SectionId::Terms.id()
                });
                let structural = matches!(
                    field.type_id,
                    TypeId::Object | TypeId::Nested | TypeId::Alias | TypeId::Derived
                );
                if !has_terms && !field.type_id.is_sorted_numeric() && !structural {
                    return Err(SegmentError::FlagSectionMismatch {
                        field: field.name.clone(),
                        flag: "indexed",
                    });
                }
            }
        }
        Ok(())
    }
}

fn is_dv_section(section_id: u16) -> bool {
    matches!(
        SectionId::from_id(section_id),
        Ok(SectionId::DvOrd) | Ok(SectionId::DvNum) | Ok(SectionId::DvSorted)
    )
}

/// A bounded little-endian reader; every out-of-bounds read is a named refusal.
pub(crate) struct Cursor<'a> {
    bytes: &'a [u8],
    at: usize,
    section: &'static str,
}

impl<'a> Cursor<'a> {
    pub(crate) fn new(bytes: &'a [u8], section: &'static str) -> Self {
        Self { bytes, at: 0, section }
    }

    pub(crate) fn remaining(&self) -> usize {
        self.bytes.len().saturating_sub(self.at)
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.at >= self.bytes.len()
    }

    pub(crate) fn bytes(&mut self, len: usize) -> Result<&'a [u8], SegmentError> {
        let end = self.at.checked_add(len).ok_or_else(|| SegmentError::Truncated {
            section: self.section.to_string(),
            need: len,
            have: self.remaining(),
        })?;
        if end > self.bytes.len() {
            return Err(SegmentError::Truncated {
                section: self.section.to_string(),
                need: end,
                have: self.bytes.len(),
            });
        }
        let slice = &self.bytes[self.at..end];
        self.at = end;
        Ok(slice)
    }

    pub(crate) fn u8(&mut self) -> Result<u8, SegmentError> {
        Ok(self.bytes(1)?[0])
    }

    pub(crate) fn u16(&mut self) -> Result<u16, SegmentError> {
        let raw = self.bytes(2)?;
        Ok(u16::from_le_bytes([raw[0], raw[1]]))
    }

    pub(crate) fn u32(&mut self) -> Result<u32, SegmentError> {
        let raw = self.bytes(4)?;
        Ok(u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]))
    }

    pub(crate) fn u64(&mut self) -> Result<u64, SegmentError> {
        let raw = self.bytes(8)?;
        let mut word = [0u8; 8];
        word.copy_from_slice(raw);
        Ok(u64::from_le_bytes(word))
    }

    pub(crate) fn uuid(&mut self) -> Result<uuid::Uuid, SegmentError> {
        let raw = self.bytes(16)?;
        uuid::Uuid::from_slice(raw)
            .map_err(|_| SegmentError::corrupt(self.section, "invalid uuid bytes"))
    }
}

/// Append an unsigned LEB128 varint.
pub(crate) fn put_uvarint(out: &mut Vec<u8>, mut value: u64) {
    loop {
        let byte = (value & 0x7f) as u8;
        value >>= 7;
        if value == 0 {
            out.push(byte);
            return;
        }
        out.push(byte | 0x80);
    }
}

/// Read an unsigned LEB128 varint.
pub(crate) fn read_uvarint(
    bytes: &[u8],
    cursor: &mut usize,
    section: &str,
) -> Result<u64, SegmentError> {
    let mut value = 0u64;
    let mut shift = 0u32;
    loop {
        let byte = *bytes.get(*cursor).ok_or_else(|| SegmentError::Truncated {
            section: section.to_string(),
            need: *cursor + 1,
            have: bytes.len(),
        })?;
        *cursor += 1;
        value |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Ok(value);
        }
        shift += 7;
        if shift >= 64 {
            return Err(SegmentError::corrupt(section, "varint longer than 64 bits"));
        }
    }
}

/// Append a zigzag varint.
pub(crate) fn put_zigzag(out: &mut Vec<u8>, value: i64) {
    put_uvarint(out, ((value << 1) ^ (value >> 63)) as u64);
}

/// Read a zigzag varint.
pub(crate) fn read_zigzag(
    bytes: &[u8],
    cursor: &mut usize,
    section: &str,
) -> Result<i64, SegmentError> {
    let raw = read_uvarint(bytes, cursor, section)?;
    Ok(((raw >> 1) as i64) ^ -((raw & 1) as i64))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header() -> FooterHeader {
        FooterHeader {
            segment_id: uuid::Uuid::from_u128(0x11),
            index_uuid: uuid::Uuid::from_u128(0x22),
            shard_id: 0,
            doc_count: 3,
            max_doc: 4,
            created_lsn: 42,
        }
    }

    fn section(id: SectionId, field_id: u16) -> SectionEntry {
        SectionEntry {
            section_id: id.id(),
            field_id,
            codec_id: 2,
            encoding_id: 0,
            first_block_off: 0,
            block_count: 1,
            item_count: 3,
            uncompressed_bytes: 12,
        }
    }

    #[test]
    fn encode_parse_roundtrip_and_trailing_length() {
        let fields = vec![
            FieldEntry::new(1, TypeId::Text, FieldFlags::INDEXED, "title"),
            FieldEntry::new(2, TypeId::Long, FieldFlags::DOC_VALUES, "n"),
        ];
        let mut footer = Footer::new(
            header(),
            fields,
            vec![section(SectionId::Terms, 1), section(SectionId::DvNum, 2)],
        );
        footer.chunk_index_off = 0;
        footer.chunk_index_len = 0;
        let bytes = footer.encode();
        assert_eq!(&bytes[..4], b"SGF1");
        assert_eq!(&bytes[bytes.len() - 4..], &(bytes.len() as u32).to_le_bytes());
        let parsed = Footer::parse(&bytes).unwrap();
        assert_eq!(parsed.segment_id, footer.segment_id);
        assert_eq!(parsed.index_uuid, footer.index_uuid);
        assert_eq!(parsed.doc_count, 3);
        assert_eq!(parsed.max_doc, 4);
        assert_eq!(parsed.created_lsn, 42);
        assert_eq!(parsed.fields, footer.fields);
        assert_eq!(parsed.sections, footer.sections);
        assert_eq!(parsed.footer_len as usize, bytes.len());
        assert_eq!(parsed.field_by_name("title").unwrap().type_id, TypeId::Text);
        assert_eq!(parsed.sections_of(SectionId::DvNum).count(), 1);
    }

    #[test]
    fn the_type_table_has_all_36_ids_and_names_roundtrip() {
        // 33 frozen rows plus the append-only ids 34–36 (`segment-format-v1.md`
        // §6) added with the mapping-depth datatype registry.
        assert_eq!(TypeId::ALL.len(), 36);
        for (index, ty) in TypeId::ALL.iter().enumerate() {
            assert_eq!(ty.id(), (index + 1) as u8, "{}", ty.name());
            assert_eq!(TypeId::from_id(ty.id()).unwrap(), *ty);
        }
        assert_eq!(TypeId::from_id(34).unwrap(), TypeId::IpRange);
        assert_eq!(TypeId::from_id(35).unwrap(), TypeId::SearchAsYouType);
        assert_eq!(TypeId::from_id(36).unwrap(), TypeId::Histogram);
        assert_eq!(TypeId::from_id(37).is_err(), true);
        assert_eq!(TypeId::of(FieldTypeId::Date), TypeId::Date);
        assert_eq!(TypeId::of(FieldTypeId::Keyword), TypeId::Keyword);
    }

    #[test]
    fn the_section_table_has_all_15_ids() {
        assert_eq!(SectionId::ALL.len(), 15);
        for (index, section) in SectionId::ALL.iter().enumerate() {
            assert_eq!(section.id(), (index + 1) as u16);
            assert_eq!(SectionId::from_id(section.id()).unwrap(), *section);
        }
        assert_eq!(
            SectionId::from_id(16).unwrap_err(),
            SegmentError::UnknownSection { id: 16 }
        );
    }

    #[test]
    fn a_footer_version_other_than_1_is_refused_naming_both_versions() {
        let footer = Footer::new(header(), Vec::new(), Vec::new());
        let mut bytes = footer.encode();
        bytes[4..6].copy_from_slice(&2u16.to_le_bytes());
        // Recompute the checksum so the version check is the one that fires.
        let crc_offset = bytes.len() - TRAILER_LEN;
        let crc = crc32fast::hash(&bytes[..crc_offset]);
        bytes[crc_offset..crc_offset + 4].copy_from_slice(&crc.to_le_bytes());
        match Footer::parse(&bytes).unwrap_err() {
            SegmentError::SegmentVersionRefused { found, supported } => {
                assert_eq!(found, 2);
                assert_eq!(supported, 1);
            }
            other => panic!("expected a version refusal, got {other:?}"),
        }
    }

    #[test]
    fn a_truncated_footer_is_refused() {
        let footer = Footer::new(header(), Vec::new(), Vec::new());
        let bytes = footer.encode();
        let error = Footer::parse(&bytes[..MIN_FOOTER_LEN - 1]).unwrap_err();
        assert!(matches!(error, SegmentError::Truncated { .. }), "{error:?}");
        let error = Footer::parse_from_file(&bytes[..10]).unwrap_err();
        assert!(matches!(error, SegmentError::FooterLength { .. }), "{error:?}");
    }

    #[test]
    fn a_corrupted_checksum_is_refused() {
        let footer = Footer::new(header(), Vec::new(), Vec::new());
        let mut bytes = footer.encode();
        // Flip one byte of the body, keeping the length valid.
        bytes[10] ^= 0xff;
        match Footer::parse(&bytes).unwrap_err() {
            SegmentError::FooterChecksum { stored, computed } => assert_ne!(stored, computed),
            other => panic!("expected a checksum refusal, got {other:?}"),
        }
    }

    #[test]
    fn a_bad_magic_is_not_a_segment() {
        let footer = Footer::new(header(), Vec::new(), Vec::new());
        let mut bytes = footer.encode();
        bytes[..4].copy_from_slice(b"SGF2");
        match Footer::parse(&bytes).unwrap_err() {
            SegmentError::NotASegment { found } => assert_eq!(&found, b"SGF2"),
            other => panic!("expected NotASegment, got {other:?}"),
        }
    }

    #[test]
    fn structural_validation_refuses_bad_ranges_and_duplicates() {
        let fields = vec![FieldEntry::new(1, TypeId::Long, FieldFlags::DOC_VALUES, "n")];
        let mut footer = Footer::new(header(), fields, vec![section(SectionId::DvNum, 1)]);
        footer.chunk_index_off = 100;
        assert!(footer.validate().is_ok());

        // A section referencing an undeclared field.
        let mut bad = footer.clone();
        bad.sections[0].field_id = 9;
        assert!(matches!(
            bad.validate().unwrap_err(),
            SegmentError::SectionFieldMismatch { .. }
        ));

        // Duplicate (section, field).
        let mut bad = footer.clone();
        bad.sections.push(section(SectionId::DvNum, 1));
        assert!(bad.validate().is_err());

        // doc_count > max_doc.
        let mut bad = footer.clone();
        bad.doc_count = 9;
        assert!(bad.validate().is_err());

        // A section range that starts after the chunk index.
        let mut bad = footer;
        bad.sections[0].first_block_off = 200;
        assert!(bad.validate().is_err());
    }

    #[test]
    fn a_doc_values_flag_without_a_dv_section_is_a_mismatch() {
        let fields = vec![FieldEntry::new(1, TypeId::Long, FieldFlags::DOC_VALUES, "n")];
        let footer = Footer::new(header(), fields, Vec::new());
        match footer.validate().unwrap_err() {
            SegmentError::FlagSectionMismatch { field, flag } => {
                assert_eq!(field, "n");
                assert_eq!(flag, "doc_values");
            }
            other => panic!("expected FlagSectionMismatch, got {other:?}"),
        }
    }

    #[test]
    fn varints_roundtrip_and_refuse_overflow() {
        let mut bytes = Vec::new();
        for value in [0u64, 1, 127, 128, 300, u64::MAX] {
            put_uvarint(&mut bytes, value);
        }
        let mut cursor = 0;
        for value in [0u64, 1, 127, 128, 300, u64::MAX] {
            assert_eq!(read_uvarint(&bytes, &mut cursor, "TEST").unwrap(), value);
        }
        let mut signed = Vec::new();
        for value in [0i64, -1, 1, i64::MIN, i64::MAX] {
            put_zigzag(&mut signed, value);
        }
        let mut cursor = 0;
        for value in [0i64, -1, 1, i64::MIN, i64::MAX] {
            assert_eq!(read_zigzag(&signed, &mut cursor, "TEST").unwrap(), value);
        }
        let mut cursor = 0;
        assert!(read_uvarint(&[0x80], &mut cursor, "TEST").is_err());
    }
}
