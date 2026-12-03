//! SpaceStorage shared codec crate (021) — the **single owner** of the
//! `snappy`/`zstd`/`lz4`/`none` codecs, the `plain`/`delta`/`delta1`/`gorilla`/
//! `dictionary`/`rle` encodings and the `SSB1` block header that `003`
//! `contracts/codecs.md` and `contracts/storage-layout.md` §2 assign here.
//!
//! Both registries are **open**: adding an entry makes it selectable for new
//! containers and changes nothing existing (`003` FR-046). Encoding and codec
//! ids are frozen `u16` values, so on-disk headers stay readable across
//! releases (021 FR-042).
//!
//! **Pure Rust only** (constitution I): `snap`, `structured-zstd` and `lz4_flex`
//! carry no `*-sys` crate and need no C toolchain or `protoc`.

pub mod block;
pub mod codec;
pub mod encoding;

pub use block::{BlockFlags, BlockHeader, EncryptionHeader, FORMAT_VERSION, MAGIC};

/// Default `zstd` level (`003` `codecs.md` §3).
pub const ZSTD_DEFAULT_LEVEL: i32 = 3;
/// Lowest accepted `zstd` level (`003` `codecs.md` §3).
pub const ZSTD_MIN_LEVEL: i32 = 1;
/// Highest accepted `zstd` level (`003` `codecs.md` §3).
pub const ZSTD_MAX_LEVEL: i32 = 11;

/// A named refusal from the codec crate. Every variant names the offending
/// element so conformance can assert the refusal text (`021` R23).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CodecError {
    /// An encoding does not cover a data kind; the alternatives are listed
    /// (`003` `codecs.md` §2 — refused as a whole, never partially applied).
    #[error(
        "encoding_not_applicable: encoding={encoding} data_kind={data_kind} applicable=[{applicable}]"
    )]
    EncodingNotApplicable {
        encoding: &'static str,
        data_kind: &'static str,
        applicable: String,
    },
    /// A block header named an encoding id this build does not know.
    #[error("unknown_encoding_id: {id}")]
    UnknownEncodingId { id: u16 },
    /// A block header named a codec id this build does not know.
    #[error("unknown_codec_id: {id}")]
    UnknownCodecId { id: u16 },
    /// A compression level outside the codec's accepted range (`003` §3).
    #[error("level_out_of_range: codec={codec} level={level} accepted={min}..={max}")]
    LevelOutOfRange {
        codec: &'static str,
        level: i32,
        min: i32,
        max: i32,
    },
    /// Malformed payload: the bytes do not decode under the declared encoding.
    #[error("corrupt_block: {reason}")]
    Corrupt { reason: String },
    /// The block magic is not `SSB1`.
    #[error("bad_magic: found={found:?}")]
    BadMagic { found: [u8; 4] },
    /// A block format version this build cannot read.
    #[error("unsupported_format_version: found={found} supported={supported}")]
    UnsupportedFormatVersion { found: u16, supported: u16 },
    /// The input ended before the declared structure did.
    #[error("truncated: need={need} have={have}")]
    Truncated { need: usize, have: usize },
    /// The underlying compression crate refused the payload.
    #[error("codec_failure: codec={codec} detail={detail}")]
    CodecFailure { codec: &'static str, detail: String },
    /// The decoded length disagrees with the declared `uncompressed_len`.
    #[error("length_mismatch: expected={expected} got={got}")]
    LengthMismatch { expected: usize, got: usize },
}

impl CodecError {
    pub(crate) fn corrupt(reason: impl Into<String>) -> Self {
        Self::Corrupt {
            reason: reason.into(),
        }
    }

    pub(crate) fn truncated(need: usize, have: usize) -> Self {
        Self::Truncated { need, have }
    }
}

// ---------------------------------------------------------------------------
// Encoding registry (`003` `contracts/codecs.md` §2)
// ---------------------------------------------------------------------------

/// The `003` data kinds, plus the additive `histogram` kind (`021` FR-003).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum DataKind {
    Bool,
    Integer,
    Float,
    Decimal,
    String,
    Bytes,
    Timestamp,
    Date,
    Time,
    Uuid,
    Json,
    Vector,
    Geo,
    Enum,
    Key,
    /// Additive native-histogram value field (`021` `type-registration.md` §1).
    Histogram,
}

impl DataKind {
    pub const ALL: &'static [DataKind] = &[
        Self::Bool,
        Self::Integer,
        Self::Float,
        Self::Decimal,
        Self::String,
        Self::Bytes,
        Self::Timestamp,
        Self::Date,
        Self::Time,
        Self::Uuid,
        Self::Json,
        Self::Vector,
        Self::Geo,
        Self::Enum,
        Self::Key,
        Self::Histogram,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Self::Bool => "bool",
            Self::Integer => "integer",
            Self::Float => "float",
            Self::Decimal => "decimal",
            Self::String => "string",
            Self::Bytes => "bytes",
            Self::Timestamp => "timestamp",
            Self::Date => "date",
            Self::Time => "time",
            Self::Uuid => "uuid",
            Self::Json => "json",
            Self::Vector => "vector",
            Self::Geo => "geo",
            Self::Enum => "enum",
            Self::Key => "key",
            Self::Histogram => "histogram",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL
            .iter()
            .copied()
            .find(|k| k.name().eq_ignore_ascii_case(name))
    }
}

/// Frozen encoding ids (`021` T021). `delta` keeps the `003` delta-of-delta
/// meaning; `delta1` is the one additive id (`021` FR-003/FR-040).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Encoding {
    Plain = 0,
    /// Delta-of-delta with zigzag varint — the unchanged `003` id.
    Delta = 1,
    /// First-order delta with zigzag varint — additive (`021`).
    Delta1 = 2,
    /// XOR bitstream; `xor` is an accepted alias of `gorilla`.
    Gorilla = 3,
    Dictionary = 4,
    Rle = 5,
}

impl Encoding {
    pub const ALL: &'static [Encoding] = &[
        Self::Plain,
        Self::Delta,
        Self::Delta1,
        Self::Gorilla,
        Self::Dictionary,
        Self::Rle,
    ];

    pub fn id(self) -> u16 {
        self as u16
    }

    pub fn from_id(id: u16) -> Option<Self> {
        Self::ALL.iter().copied().find(|e| e.id() == id)
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Plain => "plain",
            Self::Delta => "delta",
            Self::Delta1 => "delta1",
            Self::Gorilla => "gorilla",
            Self::Dictionary => "dictionary",
            Self::Rle => "rle",
        }
    }

    /// Parse a registered encoding name. `xor` is the documented alias of
    /// `gorilla` (`021` FR-003); no other alias is accepted.
    pub fn parse(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "plain" => Some(Self::Plain),
            "delta" => Some(Self::Delta),
            "delta1" => Some(Self::Delta1),
            "gorilla" | "xor" => Some(Self::Gorilla),
            "dictionary" => Some(Self::Dictionary),
            "rle" => Some(Self::Rle),
            _ => None,
        }
    }

    pub fn is_applicable(self, kind: DataKind) -> bool {
        applicable_encodings(kind).contains(&self)
    }
}

/// The data-kind → applicable-encodings table (`003` `codecs.md` §2, plus the
/// additive `delta1` and `histogram` rows). Order is the preference order.
pub fn applicable_encodings(kind: DataKind) -> &'static [Encoding] {
    use Encoding::{Delta, Delta1, Dictionary, Gorilla, Plain, Rle};
    match kind {
        DataKind::Bool => &[Plain, Rle],
        DataKind::Integer => &[Plain, Delta, Delta1, Dictionary, Rle],
        DataKind::Float => &[Plain, Gorilla],
        DataKind::Decimal => &[Plain],
        DataKind::String => &[Plain, Dictionary, Rle],
        DataKind::Bytes => &[Plain, Dictionary, Rle],
        DataKind::Timestamp => &[Plain, Delta, Delta1, Gorilla],
        DataKind::Date => &[Plain, Delta, Delta1],
        DataKind::Time => &[Plain, Delta, Delta1],
        DataKind::Uuid => &[Plain, Dictionary, Rle],
        DataKind::Json => &[Plain],
        DataKind::Vector => &[Plain],
        DataKind::Geo => &[Plain],
        DataKind::Enum => &[Plain, Dictionary, Rle],
        DataKind::Key => &[Plain, Delta, Delta1],
        DataKind::Histogram => &[Plain, Dictionary],
    }
}

/// Refuse an encoding that does not cover `kind`, listing the alternatives
/// (`EncodingNotApplicable { encoding, data_kind, applicable }`).
pub fn ensure_applicable(encoding: Encoding, kind: DataKind) -> Result<(), CodecError> {
    if encoding.is_applicable(kind) {
        return Ok(());
    }
    Err(CodecError::EncodingNotApplicable {
        encoding: encoding.name(),
        data_kind: kind.name(),
        applicable: applicable_encodings(kind)
            .iter()
            .map(|e| e.name())
            .collect::<Vec<_>>()
            .join(","),
    })
}

// ---------------------------------------------------------------------------
// Codec registry (`003` `contracts/codecs.md` §3)
// ---------------------------------------------------------------------------

/// Frozen codec ids (`021` T021).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Codec {
    None = 0,
    Snappy = 1,
    Zstd = 2,
    Lz4 = 3,
}

impl Codec {
    pub const ALL: &'static [Codec] = &[Self::None, Self::Snappy, Self::Zstd, Self::Lz4];

    pub fn id(self) -> u16 {
        self as u16
    }

    pub fn from_id(id: u16) -> Option<Self> {
        Self::ALL.iter().copied().find(|c| c.id() == id)
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Snappy => "snappy",
            Self::Zstd => "zstd",
            Self::Lz4 => "lz4",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL
            .iter()
            .copied()
            .find(|c| c.name().eq_ignore_ascii_case(name.trim()))
    }

    /// The codec's default level. Only `zstd` has levels (`003` §3).
    pub fn default_level(self) -> Option<i32> {
        match self {
            Self::Zstd => Some(ZSTD_DEFAULT_LEVEL),
            _ => None,
        }
    }

    /// Validate a requested level against the codec's accepted range. `None`
    /// means "use the codec default"; a level on a level-less codec is accepted
    /// only when it equals that codec's (absent) default, i.e. it is refused.
    pub fn validate_level(self, level: Option<i32>) -> Result<Option<i32>, CodecError> {
        match self {
            Self::Zstd => {
                let level = level.unwrap_or(ZSTD_DEFAULT_LEVEL);
                if (ZSTD_MIN_LEVEL..=ZSTD_MAX_LEVEL).contains(&level) {
                    Ok(Some(level))
                } else {
                    Err(CodecError::LevelOutOfRange {
                        codec: self.name(),
                        level,
                        min: ZSTD_MIN_LEVEL,
                        max: ZSTD_MAX_LEVEL,
                    })
                }
            }
            _ => match level {
                None => Ok(None),
                Some(level) => Err(CodecError::LevelOutOfRange {
                    codec: self.name(),
                    level,
                    min: 0,
                    max: 0,
                }),
            },
        }
    }
}

/// Raw LZ4 block compression, with no length prefix. The Cassandra native
/// protocol keeps the uncompressed length out of band (v5 frame header, v4
/// body prefix), unlike [`compress`] which prepends one.
pub fn compress_lz4_block(input: &[u8]) -> Vec<u8> {
    codec::lz4::compress_block(input)
}

/// Raw LZ4 block decompression with a known uncompressed length.
pub fn decompress_lz4_block(input: &[u8], uncompressed_len: usize) -> Result<Vec<u8>, CodecError> {
    codec::lz4::decompress_block(input, uncompressed_len)
}

/// Compress one block with `codec` at `level` (levels apply to `zstd` only).
pub fn compress(codec: Codec, level: Option<i32>, input: &[u8]) -> Result<Vec<u8>, CodecError> {
    match codec {
        Codec::None => {
            codec::none::ensure_no_level(level)?;
            Ok(codec::none::compress(input))
        }
        Codec::Snappy => {
            codec::snappy::ensure_no_level(level)?;
            Ok(codec::snappy::compress(input))
        }
        Codec::Lz4 => {
            codec::lz4::ensure_no_level(level)?;
            Ok(codec::lz4::compress(input))
        }
        Codec::Zstd => {
            let level = codec.validate_level(level)?.unwrap_or(ZSTD_DEFAULT_LEVEL);
            codec::zstd::compress(input, level)
        }
    }
}

/// Decompress one block, checking the result against the header's declared
/// `uncompressed_len`.
pub fn decompress(
    codec: Codec,
    input: &[u8],
    uncompressed_len: usize,
) -> Result<Vec<u8>, CodecError> {
    match codec {
        Codec::None => codec::none::decompress_checked(input, uncompressed_len),
        Codec::Snappy => codec::snappy::decompress(input, uncompressed_len),
        Codec::Zstd => codec::zstd::decompress(input, uncompressed_len),
        Codec::Lz4 => codec::lz4::decompress(input, uncompressed_len),
    }
}

// ---------------------------------------------------------------------------
// Varint helpers shared by the encodings and the prompb wire codec
// ---------------------------------------------------------------------------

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

/// Read an unsigned LEB128 varint, advancing `cursor`.
pub(crate) fn read_uvarint(bytes: &[u8], cursor: &mut usize) -> Result<u64, CodecError> {
    let mut value = 0u64;
    let mut shift = 0u32;
    loop {
        let byte = *bytes
            .get(*cursor)
            .ok_or_else(|| CodecError::truncated(*cursor + 1, bytes.len()))?;
        *cursor += 1;
        value |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Ok(value);
        }
        shift += 7;
        if shift >= 64 {
            return Err(CodecError::corrupt("varint longer than 64 bits"));
        }
    }
}

/// Append a zigzag-encoded signed varint.
pub(crate) fn put_zigzag_varint(out: &mut Vec<u8>, value: i64) {
    put_uvarint(out, ((value << 1) ^ (value >> 63)) as u64);
}

/// Read a zigzag-encoded signed varint, advancing `cursor`.
pub(crate) fn read_zigzag_varint(bytes: &[u8], cursor: &mut usize) -> Result<i64, CodecError> {
    let raw = read_uvarint(bytes, cursor)?;
    Ok(((raw >> 1) as i64) ^ -((raw & 1) as i64))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encoding_ids_are_frozen_and_unique() {
        // Pinned literals: changing one is a disk-format change (FR-042).
        assert_eq!(Encoding::Plain.id(), 0);
        assert_eq!(Encoding::Delta.id(), 1);
        assert_eq!(Encoding::Delta1.id(), 2);
        assert_eq!(Encoding::Gorilla.id(), 3);
        assert_eq!(Encoding::Dictionary.id(), 4);
        assert_eq!(Encoding::Rle.id(), 5);
        let ids: Vec<u16> = Encoding::ALL.iter().map(|e| e.id()).collect();
        let mut unique = ids.clone();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(unique.len(), ids.len(), "encoding ids must be unique");
        for enc in Encoding::ALL {
            assert_eq!(Encoding::from_id(enc.id()), Some(*enc));
        }
        assert_eq!(Encoding::from_id(6), None);
    }

    #[test]
    fn codec_ids_are_frozen_and_unique() {
        assert_eq!(Codec::None.id(), 0);
        assert_eq!(Codec::Snappy.id(), 1);
        assert_eq!(Codec::Zstd.id(), 2);
        assert_eq!(Codec::Lz4.id(), 3);
        for codec in Codec::ALL {
            assert_eq!(Codec::from_id(codec.id()), Some(*codec));
        }
        assert_eq!(Codec::from_id(4), None);
    }

    #[test]
    fn names_roundtrip_and_xor_is_the_only_alias() {
        for enc in Encoding::ALL {
            assert_eq!(Encoding::parse(enc.name()), Some(*enc));
        }
        assert_eq!(Encoding::parse("XOR"), Some(Encoding::Gorilla));
        assert_eq!(Encoding::parse("delta-of-delta"), None);
        assert_eq!(Encoding::parse("gorilla1"), None);
        for codec in Codec::ALL {
            assert_eq!(Codec::parse(codec.name()), Some(*codec));
        }
        assert_eq!(Codec::parse("gzip"), None);
    }

    #[test]
    fn data_kind_table_matches_the_003_contract() {
        // `plain` covers every kind, always.
        for kind in DataKind::ALL {
            assert!(
                Encoding::Plain.is_applicable(*kind),
                "plain must cover {}",
                kind.name()
            );
        }
        assert!(Encoding::Delta.is_applicable(DataKind::Timestamp));
        assert!(Encoding::Delta1.is_applicable(DataKind::Timestamp));
        assert!(Encoding::Gorilla.is_applicable(DataKind::Float));
        assert!(Encoding::Gorilla.is_applicable(DataKind::Timestamp));
        assert!(Encoding::Dictionary.is_applicable(DataKind::String));
        assert!(Encoding::Rle.is_applicable(DataKind::Bool));
        assert!(Encoding::Dictionary.is_applicable(DataKind::Histogram));
        // Negative rows: a float column is not delta-coded and a JSON column is
        // not dictionary-coded.
        assert!(!Encoding::Delta.is_applicable(DataKind::Float));
        assert!(!Encoding::Dictionary.is_applicable(DataKind::Json));
        assert!(!Encoding::Rle.is_applicable(DataKind::Float));
    }

    /// T185 (`021` FR-003/FR-040): the `histogram` data kind is registered
    /// additively with `plain` (structured) and `dictionary` applicability, and an
    /// inapplicable encoding is refused naming all three fields.
    #[test]
    fn t185_the_histogram_kind_is_additive_and_names_its_encodings() {
        assert_eq!(DataKind::parse("histogram"), Some(DataKind::Histogram));
        assert_eq!(DataKind::parse("HISTOGRAM"), Some(DataKind::Histogram));
        assert_eq!(DataKind::Histogram.name(), "histogram");
        assert_eq!(
            applicable_encodings(DataKind::Histogram),
            &[Encoding::Plain, Encoding::Dictionary]
        );

        let error = ensure_applicable(Encoding::Gorilla, DataKind::Histogram).unwrap_err();
        match &error {
            CodecError::EncodingNotApplicable {
                encoding,
                data_kind,
                applicable,
            } => {
                assert_eq!(*encoding, "gorilla");
                assert_eq!(*data_kind, "histogram");
                assert_eq!(applicable, "plain,dictionary");
            }
            other => panic!("expected EncodingNotApplicable, got {other:?}"),
        }
        assert_eq!(
            ensure_applicable(Encoding::Plain, DataKind::Histogram),
            Ok(())
        );
        assert_eq!(
            ensure_applicable(Encoding::Dictionary, DataKind::Histogram),
            Ok(())
        );
    }

    #[test]
    fn encoding_not_applicable_names_the_alternatives() {
        let err = ensure_applicable(Encoding::Delta, DataKind::Float).unwrap_err();
        match &err {
            CodecError::EncodingNotApplicable {
                encoding,
                data_kind,
                applicable,
            } => {
                assert_eq!(*encoding, "delta");
                assert_eq!(*data_kind, "float");
                assert_eq!(applicable, "plain,gorilla");
            }
            other => panic!("expected EncodingNotApplicable, got {other:?}"),
        }
        assert_eq!(
            ensure_applicable(Encoding::Gorilla, DataKind::Float),
            Ok(())
        );
    }

    #[test]
    fn zstd_levels_are_validated_against_the_contract_range() {
        assert_eq!(
            Codec::Zstd.validate_level(None),
            Ok(Some(ZSTD_DEFAULT_LEVEL))
        );
        assert_eq!(Codec::Zstd.validate_level(Some(1)), Ok(Some(1)));
        assert_eq!(Codec::Zstd.validate_level(Some(11)), Ok(Some(11)));
        assert!(Codec::Zstd.validate_level(Some(12)).is_err());
        assert!(Codec::Zstd.validate_level(Some(0)).is_err());
        assert_eq!(Codec::Snappy.validate_level(None), Ok(None));
        assert!(Codec::Snappy.validate_level(Some(3)).is_err());
    }

    #[test]
    fn varints_roundtrip_zigzag_values() {
        for value in [0i64, 1, -1, 63, 64, -64, i64::MAX, i64::MIN] {
            let mut out = Vec::new();
            put_zigzag_varint(&mut out, value);
            let mut cursor = 0;
            assert_eq!(read_zigzag_varint(&out, &mut cursor).unwrap(), value);
            assert_eq!(cursor, out.len());
        }
        // A truncated varint is a refusal, not a panic.
        let mut cursor = 0;
        assert!(read_uvarint(&[0x80], &mut cursor).is_err());
    }
}
