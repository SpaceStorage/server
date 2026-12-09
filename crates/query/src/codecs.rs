//! Per-column compression codec chains (`025` T174, `FR-CH-088`).
//!
//! One parsed representation is shared by the SQL front end (DDL validation),
//! the catalog (`system.columns`/`SHOW CREATE`), the part footer and the block
//! encoder/decoder. A chain is an ordered list: the transform codecs run in
//! declaration order over the plain column bytes and the single general-purpose
//! codec (if any) is applied last to the transformed block.
//!
//! `LZ4HC` is recognized so it can be refused by name: the workspace `lz4_flex`
//! build has no high-compression mode and silently aliasing it to `LZ4` would
//! be a fake feature.

use std::fmt;

use serde::{Deserialize, Serialize};
use spacestorage_types::ValueDomain;

/// One codec in a chain.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CodecKind {
    None,
    Lz4,
    Lz4Hc,
    Zstd,
    Snappy,
    Delta,
    DoubleDelta,
    Gorilla,
    T64,
}

impl CodecKind {
    pub fn name(self) -> &'static str {
        match self {
            Self::None => "NONE",
            Self::Lz4 => "LZ4",
            Self::Lz4Hc => "LZ4HC",
            Self::Zstd => "ZSTD",
            Self::Snappy => "Snappy",
            Self::Delta => "Delta",
            Self::DoubleDelta => "DoubleDelta",
            Self::Gorilla => "Gorilla",
            Self::T64 => "T64",
        }
    }

    fn parse(name: &str) -> Option<Self> {
        match name.to_ascii_lowercase().as_str() {
            "none" => Some(Self::None),
            "lz4" => Some(Self::Lz4),
            "lz4hc" => Some(Self::Lz4Hc),
            "zstd" => Some(Self::Zstd),
            "snappy" => Some(Self::Snappy),
            "delta" => Some(Self::Delta),
            "doubledelta" => Some(Self::DoubleDelta),
            "gorilla" => Some(Self::Gorilla),
            "t64" => Some(Self::T64),
            _ => None,
        }
    }

    pub fn is_transform(self) -> bool {
        matches!(
            self,
            Self::Delta | Self::DoubleDelta | Self::Gorilla | Self::T64
        )
    }

    pub fn is_compression(self) -> bool {
        matches!(self, Self::None | Self::Lz4 | Self::Lz4Hc | Self::Zstd | Self::Snappy)
    }
}

/// The canonical ZSTD level when the DDL omitted `(level)`.
pub const ZSTD_DEFAULT_LEVEL: i32 = 3;
/// Accepted ZSTD levels (the workspace codec accepts 1..=11).
pub const ZSTD_MIN_LEVEL: i32 = 1;
pub const ZSTD_MAX_LEVEL: i32 = 11;

/// One chain element.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodecElement {
    pub codec: CodecKind,
    /// Only `ZSTD` carries a level; every other element rejects parameters.
    pub level: Option<i32>,
}

impl CodecElement {
    pub fn new(codec: CodecKind) -> Self {
        Self { codec, level: None }
    }

    pub fn with_level(codec: CodecKind, level: Option<i32>) -> Self {
        Self { codec, level }
    }
}

/// A parsed, validated codec chain. The empty chain is equivalent to `NONE`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct CodecChain {
    pub elements: Vec<CodecElement>,
}

impl CodecChain {
    pub fn none() -> Self {
        Self {
            elements: vec![CodecElement::new(CodecKind::None)],
        }
    }

    pub fn is_empty(&self) -> bool {
        self.elements.is_empty()
            || (self.elements.len() == 1 && self.elements[0].codec == CodecKind::None)
    }

    /// The general-purpose codec, if the chain declares one.
    pub fn compression(&self) -> Option<CodecElement> {
        self.elements
            .iter()
            .copied()
            .find(|element| element.codec.is_compression())
            .filter(|element| element.codec != CodecKind::None)
    }

    /// Transform codecs in declaration order.
    pub fn transforms(&self) -> impl Iterator<Item = CodecKind> + '_ {
        self.elements
            .iter()
            .map(|element| element.codec)
            .filter(|codec| codec.is_transform())
    }

    /// Replace the general-purpose codec while keeping the transforms
    /// (`TTL … RECOMPRESS CODEC`).
    pub fn with_compression(&self, codec: CodecElement) -> Self {
        let mut elements: Vec<CodecElement> = self
            .elements
            .iter()
            .copied()
            .filter(|element| !element.codec.is_compression())
            .collect();
        if codec.codec != CodecKind::None {
            elements.push(codec);
        }
        Self { elements }
    }

    /// Parse a chain written as `Delta, ZSTD(3)`, `LZ4`, or `NONE`.
    ///
    /// An unknown name or a bad parameter is a named refusal: unknown names are
    /// `NOT_IMPLEMENTED` material (`48`), bad parameters `BAD_ARGUMENTS` (`36`);
    /// the caller maps the error kind.
    pub fn parse(text: &str) -> Result<Self, CodecParseError> {
        let mut elements = Vec::new();
        for raw in split_top_level(text) {
            let raw = raw.trim();
            if raw.is_empty() {
                return Err(CodecParseError::BadParameters(
                    "empty codec name in CODEC(...)".into(),
                ));
            }
            let (name, params) = split_params(raw)?;
            let codec = CodecKind::parse(name).ok_or_else(|| {
                CodecParseError::Unknown(name.to_string())
            })?;
            match codec {
                CodecKind::Zstd => {
                    let level = match params.as_slice() {
                        [] => ZSTD_DEFAULT_LEVEL,
                        [only] => *only,
                        _ => {
                            return Err(CodecParseError::BadParameters(format!(
                                "ZSTD takes at most one level, got {}",
                                params.len()
                            )))
                        }
                    };
                    if !(ZSTD_MIN_LEVEL..=ZSTD_MAX_LEVEL).contains(&level) {
                        return Err(CodecParseError::BadParameters(format!(
                            "ZSTD level {level} is outside {ZSTD_MIN_LEVEL}..={ZSTD_MAX_LEVEL}"
                        )));
                    }
                    elements.push(CodecElement::with_level(codec, Some(level)));
                }
                CodecKind::Lz4Hc => {
                    return Err(CodecParseError::Unsupported(
                        "LZ4HC is not supported by this build (lz4_flex has no high-compression mode); use LZ4".into(),
                    ));
                }
                _ => {
                    if !params.is_empty() {
                        return Err(CodecParseError::BadParameters(format!(
                            "{} takes no parameters",
                            codec.name()
                        )));
                    }
                    elements.push(CodecElement::new(codec));
                }
            }
        }
        let chain = Self { elements };
        chain.validate_shape()?;
        Ok(chain)
    }

    fn validate_shape(&self) -> Result<(), CodecParseError> {
        let compression: Vec<CodecKind> = self
            .elements
            .iter()
            .map(|element| element.codec)
            .filter(|codec| codec.is_compression())
            .collect();
        if compression.len() > 1 {
            return Err(CodecParseError::BadParameters(format!(
                "a chain has at most one general-purpose codec, got {:?}",
                compression
                    .iter()
                    .map(|codec| codec.name())
                    .collect::<Vec<_>>()
            )));
        }
        if self.elements.iter().any(|element| element.codec == CodecKind::None)
            && self.elements.len() != 1
        {
            return Err(CodecParseError::BadParameters(
                "NONE cannot be combined with another codec".into(),
            ));
        }
        Ok(())
    }

    /// Validate the transform codecs against the column's declared domain.
    /// This is the "unsupported domain" refusal (`Delta` on `String`).
    pub fn validate_for_domain(&self, domain: &ValueDomain) -> Result<(), CodecParseError> {
        for codec in self.transforms() {
            let supported = match codec {
                CodecKind::Delta | CodecKind::DoubleDelta => transform_width(domain).is_some(),
                CodecKind::Gorilla => matches!(
                    domain,
                    ValueDomain::Float32 | ValueDomain::Float64
                ),
                CodecKind::T64 => transform_width(domain)
                    .map(|width| (2..=8).contains(&width))
                    .unwrap_or(false),
                _ => true,
            };
            if !supported {
                return Err(CodecParseError::UnsupportedDomain {
                    codec: codec.name(),
                    domain: domain.report_name().to_string(),
                });
            }
        }
        Ok(())
    }

    /// The canonical SQL spelling, without the surrounding `CODEC(...)`.
    pub fn display(&self) -> String {
        self.elements
            .iter()
            .map(|element| match (element.codec, element.level) {
                (CodecKind::Zstd, Some(level)) => format!("ZSTD({level})"),
                (codec, _) => codec.name().to_string(),
            })
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// `CODEC(Delta, ZSTD(3))` for `SHOW CREATE TABLE`.
    pub fn sql(&self) -> String {
        format!("CODEC({})", self.display())
    }
}

impl fmt::Display for CodecChain {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.display())
    }
}

/// Parse failure, mapped by the caller to `36`/`48`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CodecParseError {
    Unknown(String),
    BadParameters(String),
    Unsupported(String),
    UnsupportedDomain { codec: &'static str, domain: String },
}

impl CodecParseError {
    /// `true` for a feature this build does not implement (`48`), `false` for a
    /// bad argument (`36`).
    pub fn not_implemented(&self) -> bool {
        matches!(self, Self::Unknown(_) | Self::Unsupported(_))
    }

    pub fn message(&self) -> String {
        match self {
            Self::Unknown(name) => format!("codec {name} is not implemented"),
            Self::BadParameters(detail) => detail.clone(),
            Self::Unsupported(detail) => detail.clone(),
            Self::UnsupportedDomain { codec, domain } => {
                format!("codec {codec} does not support column type {domain}")
            }
        }
    }
}

/// Fixed byte width for the domains the transform codecs support. `None` for
/// variable-width domains (a named refusal for `Delta`/`DoubleDelta`/`T64`).
pub fn transform_width(domain: &ValueDomain) -> Option<usize> {    Some(match domain {
        ValueDomain::Uint8 | ValueDomain::Int8 | ValueDomain::Bool => 1,
        ValueDomain::Uint16
        | ValueDomain::Int16
        | ValueDomain::Date
        | ValueDomain::Enum16 { .. } => 2,
        ValueDomain::Uint32
        | ValueDomain::Int32
        | ValueDomain::DateTime
        | ValueDomain::Date32
        | ValueDomain::Ipv4
        | ValueDomain::Float32 => 4,
        ValueDomain::Uint64
        | ValueDomain::Int64
        | ValueDomain::Float64
        | ValueDomain::DateTime64 { .. } => 8,
        ValueDomain::Uint128 | ValueDomain::Int128 => 16,
        ValueDomain::Uint256 | ValueDomain::Int256 => 32,
        ValueDomain::Decimal { precision, .. } => match precision {
            0..=9 => 4,
            10..=18 => 8,
            19..=38 => 16,
            _ => 32,
        },
        ValueDomain::Enum8 { .. } => 1,
        ValueDomain::Nullable { inner } => return transform_width(inner),
        ValueDomain::LowCardinality { inner, .. } => return transform_width(inner),
        _ => return None,
    })
}

/// Apply the transform elements of `chain` to fixed-width plain column bytes
/// (`T174`). The input is the concatenation of `rows` little-endian values of
/// `transform_width(domain)` bytes; every transform is length-preserving and
/// reversible by [`revert_transforms`]. A chain with no transform returns the
/// bytes unchanged. A wrong length or a transform on a variable-width domain is
/// a named error the caller maps to `36`/`48`.
pub fn apply_transforms(
    chain: &CodecChain,
    domain: &ValueDomain,
    plain: &[u8],
    rows: usize,
) -> Result<Vec<u8>, String> {
    let transforms: Vec<CodecKind> = chain.transforms().collect();
    if transforms.is_empty() {
        return Ok(plain.to_vec());
    }
    let width = transform_width(domain).ok_or_else(|| {
        format!(
            "transform codec does not support column type {}",
            domain.report_name()
        )
    })?;
    let expected = width
        .checked_mul(rows)
        .ok_or_else(|| "transform size overflow".to_string())?;
    if plain.len() != expected {
        return Err(format!(
            "transform input is {} bytes, expected {expected} ({rows} rows x {width})",
            plain.len()
        ));
    }
    let mut data = plain.to_vec();
    for codec in transforms {
        data = match codec {
            CodecKind::Delta => delta_encode(&data, width),
            CodecKind::DoubleDelta => double_delta_encode(&data, width),
            CodecKind::Gorilla => gorilla_encode(&data, width),
            CodecKind::T64 => t64_encode(&data, width, rows),
            other => return Err(format!("{} is not a transform codec", other.name())),
        };
    }
    Ok(data)
}

/// Inverse of [`apply_transforms`]: undo the declared transforms in reverse
/// order and return the original fixed-width plain bytes.
pub fn revert_transforms(
    chain: &CodecChain,
    domain: &ValueDomain,
    plain: &[u8],
    rows: usize,
) -> Result<Vec<u8>, String> {
    let transforms: Vec<CodecKind> = chain.transforms().collect();
    if transforms.is_empty() {
        return Ok(plain.to_vec());
    }
    let width = transform_width(domain).ok_or_else(|| {
        format!(
            "transform codec does not support column type {}",
            domain.report_name()
        )
    })?;
    let expected = width
        .checked_mul(rows)
        .ok_or_else(|| "transform size overflow".to_string())?;
    if plain.len() != expected {
        return Err(format!(
            "transform input is {} bytes, expected {expected} ({rows} rows x {width})",
            plain.len()
        ));
    }
    let mut data = plain.to_vec();
    for codec in transforms.into_iter().rev() {
        data = match codec {
            CodecKind::Delta => delta_decode(&data, width),
            CodecKind::DoubleDelta => double_delta_decode(&data, width),
            CodecKind::Gorilla => gorilla_decode(&data, width),
            CodecKind::T64 => t64_decode(&data, width, rows),
            other => return Err(format!("{} is not a transform codec", other.name())),
        };
    }
    Ok(data)
}

fn delta_encode(plain: &[u8], width: usize) -> Vec<u8> {
    let mut out = plain.to_vec();
    for chunk in (width..plain.len()).step_by(width) {
        let delta = sub_le(&plain[chunk..chunk + width], &plain[chunk - width..chunk]);
        out[chunk..chunk + width].copy_from_slice(&delta);
    }
    out
}

fn delta_decode(plain: &[u8], width: usize) -> Vec<u8> {
    let mut out = plain.to_vec();
    for chunk in (width..plain.len()).step_by(width) {
        let value = add_le(&out[chunk..chunk + width], &out[chunk - width..chunk]);
        out[chunk..chunk + width].copy_from_slice(&value);
    }
    out
}

fn double_delta_encode(plain: &[u8], width: usize) -> Vec<u8> {
    let delta = delta_encode(plain, width);
    delta_encode(&delta, width)
}

fn double_delta_decode(plain: &[u8], width: usize) -> Vec<u8> {
    let delta = delta_decode(plain, width);
    delta_decode(&delta, width)
}

fn gorilla_encode(plain: &[u8], width: usize) -> Vec<u8> {
    let mut out = plain.to_vec();
    for chunk in (width..plain.len()).step_by(width) {
        for index in 0..width {
            out[chunk + index] = plain[chunk + index] ^ plain[chunk - width + index];
        }
    }
    out
}

fn gorilla_decode(plain: &[u8], width: usize) -> Vec<u8> {
    let mut out = plain.to_vec();
    for chunk in (width..plain.len()).step_by(width) {
        for index in 0..width {
            out[chunk + index] = plain[chunk + index] ^ out[chunk - width + index];
        }
    }
    out
}

fn t64_encode(plain: &[u8], width: usize, rows: usize) -> Vec<u8> {
    let mut out = vec![0u8; plain.len()];
    for row in 0..rows {
        for byte in 0..width {
            out[byte * rows + row] = plain[row * width + byte];
        }
    }
    out
}

fn t64_decode(plain: &[u8], width: usize, rows: usize) -> Vec<u8> {
    let mut out = vec![0u8; plain.len()];
    for row in 0..rows {
        for byte in 0..width {
            out[row * width + byte] = plain[byte * rows + row];
        }
    }
    out
}

/// Wrapping subtraction of two equal-width little-endian integers.
fn sub_le(current: &[u8], previous: &[u8]) -> Vec<u8> {
    let mut out = vec![0u8; current.len()];
    let mut borrow = 0i16;
    for index in 0..current.len() {
        let value = i16::from(current[index]) - i16::from(previous[index]) - borrow;
        if value < 0 {
            out[index] = (value + 256) as u8;
            borrow = 1;
        } else {
            out[index] = value as u8;
            borrow = 0;
        }
    }
    out
}

/// Wrapping addition of two equal-width little-endian integers.
fn add_le(current: &[u8], previous: &[u8]) -> Vec<u8> {
    let mut out = vec![0u8; current.len()];
    let mut carry = 0i16;
    for index in 0..current.len() {
        let value = i16::from(current[index]) + i16::from(previous[index]) + carry;
        out[index] = (value & 0xff) as u8;
        carry = value >> 8;
    }
    out
}

fn split_top_level(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut depth = 0usize;
    let mut start = 0usize;
    for (index, ch) in text.char_indices() {
        match ch {
            '(' => depth += 1,
            ')' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                out.push(&text[start..index]);
                start = index + 1;
            }
            _ => {}
        }
    }
    out.push(&text[start..]);
    out
}

fn split_params(text: &str) -> Result<(&str, Vec<i32>), CodecParseError> {
    let Some(open) = text.find('(') else {
        return Ok((text.trim(), Vec::new()));
    };
    if !text.ends_with(')') {
        return Err(CodecParseError::BadParameters(format!(
            "malformed codec {text}"
        )));
    }
    let name = text[..open].trim();
    let body = &text[open + 1..text.len() - 1];
    let mut params = Vec::new();
    for part in body.split(',') {
        let part = part.trim();
        if part.is_empty() {
            return Err(CodecParseError::BadParameters(format!(
                "empty parameter in codec {text}"
            )));
        }
        let value: i32 = part.parse().map_err(|_| {
            CodecParseError::BadParameters(format!(
                "codec parameter {part:?} is not an integer"
            ))
        })?;
        params.push(value);
    }
    Ok((name, params))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_a_composable_chain_and_canonicalizes_it() {
        let chain = CodecChain::parse("Delta, zstd(3)").unwrap();
        assert_eq!(chain.display(), "Delta, ZSTD(3)");
        assert_eq!(chain.sql(), "CODEC(Delta, ZSTD(3))");
        assert_eq!(chain.compression().unwrap().codec, CodecKind::Zstd);
        assert_eq!(
            chain.transforms().collect::<Vec<_>>(),
            vec![CodecKind::Delta]
        );
    }

    #[test]
    fn zstd_without_a_level_defaults_to_three() {
        assert_eq!(
            CodecChain::parse("ZSTD").unwrap().display(),
            "ZSTD(3)"
        );
    }

    #[test]
    fn unknown_codec_and_bad_parameters_are_named() {
        let error = CodecChain::parse("LZ4HC").unwrap_err();
        assert!(error.not_implemented());
        assert!(error.message().contains("LZ4HC"));
        let error = CodecChain::parse("ZSTD(99)").unwrap_err();
        assert!(!error.not_implemented());
        assert!(error.message().contains("99"));
        let error = CodecChain::parse("Delta(1)").unwrap_err();
        assert!(!error.not_implemented());
    }

    #[test]
    fn two_general_purpose_codecs_are_refused() {
        let error = CodecChain::parse("LZ4, ZSTD(3)").unwrap_err();
        assert!(!error.not_implemented());
        assert!(error.message().contains("at most one"));
    }

    #[test]
    fn transforms_refuse_an_unsupported_domain_by_name() {
        let delta = CodecChain::parse("Delta").unwrap();
        let error = delta
            .validate_for_domain(&ValueDomain::Utf8)
            .unwrap_err();
        assert_eq!(
            error,
            CodecParseError::UnsupportedDomain {
                codec: "Delta",
                domain: ValueDomain::Utf8.report_name().to_string(),
            }
        );
        assert!(delta.validate_for_domain(&ValueDomain::Uint64).is_ok());
        let gorilla = CodecChain::parse("Gorilla").unwrap();
        assert!(gorilla.validate_for_domain(&ValueDomain::Float64).is_ok());
        assert!(gorilla.validate_for_domain(&ValueDomain::Uint64).is_err());
    }
}
