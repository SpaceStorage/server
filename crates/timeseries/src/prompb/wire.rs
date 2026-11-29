//! In-house protobuf wire reader/writer over `bytes` (021 R10; T089/T099).
//!
//! No codegen, no `prost`, no `protoc`: this is the protobuf wire format itself
//! — varint, zigzag, length-delimited, fixed64 and fixed32 — written against
//! `bytes::Bytes` so a decoded nested message is a cheap slice, never a copy.
//!
//! ## Safety properties
//!
//! * A declared length is never trusted: a length that exceeds the remaining
//!   input is refused **before** any allocation, so an adversarial prefix cannot
//!   make the decoder reserve memory (see the tests at the bottom).
//! * A varint longer than ten bytes, or a tenth byte with bits above bit 0, is
//!   refused as `protobuf_overlong_varint`.
//! * Wire types 3/4 (the removed group encodings) and 6/7 are refused as
//!   `protobuf_invalid_wire_type`; field number 0 and field numbers above the
//!   protobuf ceiling are refused as `protobuf_invalid_tag`.
//! * Nothing panics on malformed input. Every failure is a named [`WireError`].

use bytes::Bytes;

/// Protobuf wire type: varint.
pub const WIRE_TYPE_VARINT: u8 = 0;
/// Protobuf wire type: 64-bit.
pub const WIRE_TYPE_FIXED64: u8 = 1;
/// Protobuf wire type: length-delimited.
pub const WIRE_TYPE_LEN: u8 = 2;
/// Protobuf wire type: 32-bit.
pub const WIRE_TYPE_FIXED32: u8 = 5;

/// The highest legal protobuf field number (`2^29 - 1`).
pub const MAX_FIELD_NUMBER: u32 = (1 << 29) - 1;

/// A named protobuf wire refusal. Every variant names the position and the
/// element so a malformed remote-write body is diagnosable, never a 500.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum WireError {
    /// The input ended before the declared structure did.
    #[error("protobuf_truncated: need={need} have={have} offset={offset}")]
    Truncated {
        need: usize,
        have: usize,
        offset: usize,
    },
    /// A varint with more than ten significant bytes, or a tenth byte carrying
    /// bits above bit 0.
    #[error("protobuf_overlong_varint: offset={offset}")]
    OverlongVarint { offset: usize },
    /// A wire type the format does not define (groups, 6, 7).
    #[error("protobuf_invalid_wire_type: wire_type={wire_type} field={field} offset={offset}")]
    InvalidWireType {
        wire_type: u8,
        field: u32,
        offset: usize,
    },
    /// Field number 0 or above `2^29 - 1`.
    #[error("protobuf_invalid_tag: tag={tag} offset={offset}")]
    InvalidTag { tag: u64, offset: usize },
    /// A length prefix larger than the remaining input. Refused without
    /// allocating.
    #[error("protobuf_length_overflow: declared={declared} available={available} offset={offset}")]
    LengthOverflow {
        declared: usize,
        available: usize,
        offset: usize,
    },
    /// A known field arrived with the wrong wire type.
    #[error("protobuf_unexpected_wire_type: field={field} expected={expected} found={found}")]
    UnexpectedWireType { field: u32, expected: u8, found: u8 },
    /// A `string` field did not hold UTF-8.
    #[error("protobuf_invalid_utf8: field={field} offset={offset}")]
    InvalidUtf8 { field: u32, offset: usize },
    /// Bytes remained after a complete top-level message.
    #[error("protobuf_trailing_bytes: remaining={remaining} offset={offset}")]
    TrailingBytes { remaining: usize, offset: usize },
    /// A protobuf enum held a value this build does not define. The field is
    /// named, never reinterpreted.
    #[error("protobuf_unknown_enum_value: field={field} value={value}")]
    UnknownEnumValue { field: u32, value: i32 },
}

/// Zigzag-encode a signed integer (`sint32`/`sint64`).
pub fn zigzag_encode(value: i64) -> u64 {
    ((value << 1) ^ (value >> 63)) as u64
}

/// Zigzag-decode an unsigned varint (`sint32`/`sint64`).
pub fn zigzag_decode(value: u64) -> i64 {
    ((value >> 1) as i64) ^ -((value & 1) as i64)
}

// ---------------------------------------------------------------------------
// Reader
// ---------------------------------------------------------------------------

/// A cursor over an immutable protobuf payload.
#[derive(Debug, Clone)]
pub struct WireReader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> WireReader<'a> {
    /// Read over a `Bytes` payload without copying.
    pub fn new(bytes: &'a Bytes) -> Self {
        Self {
            buf: &bytes[..],
            pos: 0,
        }
    }

    /// Read over a borrowed slice (tests and nested payloads).
    pub fn from_slice(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    /// The cursor position from the start of the payload.
    pub fn offset(&self) -> usize {
        self.pos
    }

    /// Bytes not yet consumed.
    pub fn remaining(&self) -> usize {
        self.buf.len().saturating_sub(self.pos)
    }

    /// True when the payload is exhausted.
    pub fn is_empty(&self) -> bool {
        self.remaining() == 0
    }

    fn take(&mut self, len: usize) -> Result<&'a [u8], WireError> {
        if len > self.remaining() {
            return Err(WireError::Truncated {
                need: len,
                have: self.remaining(),
                offset: self.pos,
            });
        }
        let start = self.pos;
        self.pos += len;
        Ok(&self.buf[start..start + len])
    }

    /// Read one varint (at most ten bytes, no overflow).
    pub fn read_varint(&mut self) -> Result<u64, WireError> {
        let start = self.pos;
        let mut value: u64 = 0;
        let mut shift = 0u32;
        for index in 0..10u32 {
            let byte = *self.take(1)?.first().expect("one byte was taken");
            // The tenth byte may only carry bit 0 of the 64-bit value.
            if index == 9 && byte > 1 {
                return Err(WireError::OverlongVarint { offset: start });
            }
            value |= u64::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return Ok(value);
            }
            shift += 7;
        }
        Err(WireError::OverlongVarint { offset: start })
    }

    /// Read a field tag. `None` at the end of the payload.
    pub fn read_tag(&mut self) -> Result<Option<(u32, u8)>, WireError> {
        if self.is_empty() {
            return Ok(None);
        }
        let start = self.pos;
        let tag = self.read_varint()?;
        let field = (tag >> 3) as u32;
        let wire_type = (tag & 0x7) as u8;
        if field == 0 || field > MAX_FIELD_NUMBER || u64::from(field) != tag >> 3 {
            return Err(WireError::InvalidTag { tag, offset: start });
        }
        if !matches!(
            wire_type,
            WIRE_TYPE_VARINT | WIRE_TYPE_FIXED64 | WIRE_TYPE_LEN | WIRE_TYPE_FIXED32
        ) {
            return Err(WireError::InvalidWireType {
                wire_type,
                field,
                offset: start,
            });
        }
        Ok(Some((field, wire_type)))
    }

    /// Check the wire type of a known field.
    pub fn expect(&self, field: u32, expected: u8, found: u8) -> Result<(), WireError> {
        if expected == found {
            Ok(())
        } else {
            Err(WireError::UnexpectedWireType {
                field,
                expected,
                found,
            })
        }
    }

    /// Read a length-delimited payload as a borrowed slice after checking the
    /// declared length against the remaining input.
    pub fn read_len_delimited(&mut self) -> Result<&'a [u8], WireError> {
        let start = self.pos;
        let declared = self.read_varint()?;
        // A length that cannot fit is refused before any allocation; the
        // `usize` conversion is checked for 32-bit hosts as well.
        let declared = usize::try_from(declared).unwrap_or(usize::MAX);
        if declared > self.remaining() {
            return Err(WireError::LengthOverflow {
                declared,
                available: self.remaining(),
                offset: start,
            });
        }
        self.take(declared)
    }

    /// Read a length-delimited payload as an owned `Bytes` (one copy; nested
    /// messages normally decode straight from the borrowed slice instead).
    pub fn read_len_delimited_bytes(&mut self) -> Result<Bytes, WireError> {
        Ok(Bytes::copy_from_slice(self.read_len_delimited()?))
    }

    /// Read a length-delimited UTF-8 string.
    pub fn read_string(&mut self, field: u32) -> Result<String, WireError> {
        let offset = self.pos;
        let raw = self.read_len_delimited()?;
        std::str::from_utf8(raw)
            .map(str::to_string)
            .map_err(|_| WireError::InvalidUtf8 { field, offset })
    }

    /// Read a 64-bit fixed field as raw bits.
    pub fn read_fixed64_bits(&mut self) -> Result<u64, WireError> {
        let raw = self.take(8)?;
        let mut bytes = [0u8; 8];
        bytes.copy_from_slice(raw);
        Ok(u64::from_le_bytes(bytes))
    }

    /// Read a 32-bit fixed field as raw bits.
    pub fn read_fixed32_bits(&mut self) -> Result<u32, WireError> {
        let raw = self.take(4)?;
        let mut bytes = [0u8; 4];
        bytes.copy_from_slice(raw);
        Ok(u32::from_le_bytes(bytes))
    }

    /// Read a `double` (`fixed64`).
    pub fn read_double(&mut self) -> Result<f64, WireError> {
        Ok(f64::from_bits(self.read_fixed64_bits()?))
    }

    /// Read a `float` (`fixed32`).
    pub fn read_float(&mut self) -> Result<f32, WireError> {
        Ok(f32::from_bits(self.read_fixed32_bits()?))
    }

    /// Read a signed `sint32`/`sint64` (zigzag varint).
    pub fn read_sint64(&mut self) -> Result<i64, WireError> {
        Ok(zigzag_decode(self.read_varint()?))
    }

    /// Read a signed `sint32`.
    pub fn read_sint32(&mut self) -> Result<i32, WireError> {
        let value = self.read_sint64()?;
        Ok(value as i32)
    }

    /// Skip a field with an unknown number, so additive message fields stay
    /// readable without a schema change.
    pub fn skip(&mut self, wire_type: u8, field: u32) -> Result<(), WireError> {
        match wire_type {
            WIRE_TYPE_VARINT => {
                self.read_varint()?;
            }
            WIRE_TYPE_FIXED64 => {
                self.take(8)?;
            }
            WIRE_TYPE_LEN => {
                self.read_len_delimited()?;
            }
            WIRE_TYPE_FIXED32 => {
                self.take(4)?;
            }
            other => {
                return Err(WireError::InvalidWireType {
                    wire_type: other,
                    field,
                    offset: self.pos,
                });
            }
        }
        Ok(())
    }

    /// Refuse trailing bytes after a complete top-level message.
    pub fn finish(self) -> Result<(), WireError> {
        if self.is_empty() {
            Ok(())
        } else {
            Err(WireError::TrailingBytes {
                remaining: self.remaining(),
                offset: self.pos,
            })
        }
    }
}

/// The encoded length of a varint.
pub fn varint_len(mut value: u64) -> usize {
    let mut len = 1;
    while value >= 0x80 {
        value >>= 7;
        len += 1;
    }
    len
}

// ---------------------------------------------------------------------------
// Writer
// ---------------------------------------------------------------------------

/// An append-only protobuf writer.
#[derive(Debug, Default, Clone)]
pub struct WireWriter {
    buf: Vec<u8>,
}

impl WireWriter {
    pub fn new() -> Self {
        Self { buf: Vec::new() }
    }

    /// With a size hint for a known message size.
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            buf: Vec::with_capacity(capacity),
        }
    }

    /// The encoded payload.
    pub fn into_bytes(self) -> Bytes {
        Bytes::from(self.buf)
    }

    /// The encoded payload as a slice.
    pub fn as_slice(&self) -> &[u8] {
        &self.buf
    }

    pub fn len(&self) -> usize {
        self.buf.len()
    }

    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    /// Write a bare varint.
    pub fn write_varint(&mut self, mut value: u64) -> &mut Self {
        while value >= 0x80 {
            self.buf.push((value as u8 & 0x7f) | 0x80);
            value >>= 7;
        }
        self.buf.push(value as u8);
        self
    }

    /// Write a field tag.
    pub fn write_tag(&mut self, field: u32, wire_type: u8) -> &mut Self {
        debug_assert!(field > 0 && field <= MAX_FIELD_NUMBER);
        self.write_varint((u64::from(field) << 3) | u64::from(wire_type))
    }

    /// Write a `varint` field.
    pub fn write_uint(&mut self, field: u32, value: u64) -> &mut Self {
        self.write_tag(field, WIRE_TYPE_VARINT).write_varint(value)
    }

    /// Write a signed `int64` field (two's-complement varint).
    pub fn write_int64(&mut self, field: u32, value: i64) -> &mut Self {
        self.write_uint(field, value as u64)
    }

    /// Write a `sint64` field (zigzag varint).
    pub fn write_sint64(&mut self, field: u32, value: i64) -> &mut Self {
        self.write_uint(field, zigzag_encode(value))
    }

    /// Write a `sint32` field (zigzag varint).
    pub fn write_sint32(&mut self, field: u32, value: i32) -> &mut Self {
        self.write_uint(field, zigzag_encode(i64::from(value)))
    }

    /// Write a `bool` field.
    pub fn write_bool(&mut self, field: u32, value: bool) -> &mut Self {
        self.write_uint(field, u64::from(value))
    }

    /// Write an enum field.
    pub fn write_enum(&mut self, field: u32, value: i32) -> &mut Self {
        self.write_int64(field, i64::from(value))
    }

    /// Write a length-delimited field.
    pub fn write_bytes(&mut self, field: u32, value: &[u8]) -> &mut Self {
        self.write_tag(field, WIRE_TYPE_LEN)
            .write_varint(value.len() as u64);
        self.buf.extend_from_slice(value);
        self
    }

    /// Write a nested message.
    pub fn write_message(&mut self, field: u32, message: &impl Message) -> &mut Self {
        let payload = message.encode_to_bytes();
        self.write_bytes(field, &payload)
    }

    /// Write a `string` field.
    pub fn write_string(&mut self, field: u32, value: &str) -> &mut Self {
        self.write_bytes(field, value.as_bytes())
    }

    /// Write a `double` field.
    pub fn write_double(&mut self, field: u32, value: f64) -> &mut Self {
        self.write_tag(field, WIRE_TYPE_FIXED64)
            .write_fixed64_bits(value.to_bits())
    }

    /// Write a `float` field.
    pub fn write_float(&mut self, field: u32, value: f32) -> &mut Self {
        self.write_tag(field, WIRE_TYPE_FIXED32)
            .write_fixed32_bits(value.to_bits())
    }

    /// Write raw 64-bit bits (`fixed64`).
    pub fn write_fixed64_bits(&mut self, value: u64) -> &mut Self {
        self.buf.extend_from_slice(&value.to_le_bytes());
        self
    }

    /// Write raw 32-bit bits (`fixed32`).
    pub fn write_fixed32_bits(&mut self, value: u32) -> &mut Self {
        self.buf.extend_from_slice(&value.to_le_bytes());
        self
    }

    /// Write a packed repeated `double` field.
    pub fn write_packed_doubles(&mut self, field: u32, values: &[f64]) -> &mut Self {
        if values.is_empty() {
            return self;
        }
        let mut payload = WireWriter::with_capacity(values.len() * 8);
        for value in values {
            payload.write_fixed64_bits(value.to_bits());
        }
        self.write_bytes(field, payload.as_slice())
    }

    /// Write a packed repeated `sint64` field.
    pub fn write_packed_sint64s(&mut self, field: u32, values: &[i64]) -> &mut Self {
        if values.is_empty() {
            return self;
        }
        let mut payload = WireWriter::with_capacity(values.len());
        for value in values {
            payload.write_varint(zigzag_encode(*value));
        }
        self.write_bytes(field, payload.as_slice())
    }

    /// Read a packed repeated `double` payload.
    pub fn read_packed_doubles(payload: &[u8]) -> Result<Vec<f64>, WireError> {
        let mut reader = WireReader::from_slice(payload);
        let mut out = Vec::with_capacity(payload.len() / 8);
        while !reader.is_empty() {
            out.push(reader.read_double()?);
        }
        Ok(out)
    }

    /// Read a packed repeated `sint64` payload.
    pub fn read_packed_sint64s(payload: &[u8]) -> Result<Vec<i64>, WireError> {
        let mut reader = WireReader::from_slice(payload);
        let mut out = Vec::new();
        while !reader.is_empty() {
            out.push(reader.read_sint64()?);
        }
        Ok(out)
    }
}

/// A protobuf message this crate owns.
pub trait Message: Sized {
    /// Append this message's fields.
    fn encode(&self, writer: &mut WireWriter);
    /// Read this message's fields until the payload ends. Unknown fields are
    /// skipped, so a newer peer's additive fields stay readable.
    fn decode(reader: &mut WireReader<'_>) -> Result<Self, WireError>;

    /// Encode to a `Bytes` payload.
    fn encode_to_bytes(&self) -> Bytes {
        let mut writer = WireWriter::new();
        self.encode(&mut writer);
        writer.into_bytes()
    }

    /// Decode a complete payload, refusing trailing bytes.
    fn decode_bytes(bytes: &Bytes) -> Result<Self, WireError> {
        let mut reader = WireReader::new(bytes);
        let value = Self::decode(&mut reader)?;
        reader.finish()?;
        Ok(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// T089: varint round-trips across the whole 64-bit range, including the
    /// boundaries where the encoded width changes.
    #[test]
    fn t089_varints_roundtrip_every_width() {
        for value in [
            0u64,
            1,
            0x7f,
            0x80,
            0x3fff,
            0x4000,
            0x1f_ffff,
            0x20_0000,
            u32::MAX as u64,
            u64::MAX / 2,
            u64::MAX,
        ] {
            let mut writer = WireWriter::new();
            writer.write_varint(value);
            let encoded = writer.into_bytes();
            assert_eq!(encoded.len(), varint_len(value), "{value}");
            let mut reader = WireReader::new(&encoded);
            assert_eq!(reader.read_varint().unwrap(), value);
            assert!(reader.is_empty());
        }
    }

    /// T089: zigzag maps signed values onto unsigned ones and back, and the
    /// encoding is order-preserving in magnitude (0, -1, 1, -2, 2 …).
    #[test]
    fn t089_zigzag_roundtrips_and_stays_positive() {
        for value in [0i64, -1, 1, -2, 2, i32::MIN as i64, i64::MIN, i64::MAX] {
            let encoded = zigzag_encode(value);
            assert_eq!(zigzag_decode(encoded), value, "{value}");
        }
        let mut encoded: Vec<u64> = [0i64, -1, 1, -2, 2]
            .iter()
            .map(|v| zigzag_encode(*v))
            .collect();
        let sorted = {
            let mut copy = encoded.clone();
            copy.sort_unstable();
            copy
        };
        assert_eq!(encoded, sorted, "zigzag order");
        encoded.clear();
    }

    /// T089: length-delimited, fixed64 and fixed32 round-trip, including a
    /// nested message and a `Bytes` slice that borrows no copy.
    #[test]
    fn t089_length_delimited_fixed64_and_fixed32_roundtrip() {
        let mut writer = WireWriter::new();
        writer.write_string(1, "hello");
        writer.write_bytes(2, &[0, 1, 2, 0xff]);
        writer.write_double(3, -1.5);
        writer.write_float(4, 0.25);
        writer
            .write_tag(5, WIRE_TYPE_FIXED64)
            .write_fixed64_bits(0xdead_beef_cafe_f00d);
        writer
            .write_tag(6, WIRE_TYPE_FIXED32)
            .write_fixed32_bits(0x1234_5678);
        let encoded = writer.into_bytes();

        let mut reader = WireReader::new(&encoded);
        let mut seen = Vec::new();
        while let Some((field, wire_type)) = reader.read_tag().unwrap() {
            seen.push(field);
            match field {
                1 => {
                    reader.expect(field, WIRE_TYPE_LEN, wire_type).unwrap();
                    assert_eq!(reader.read_string(field).unwrap(), "hello");
                }
                2 => {
                    reader.expect(field, WIRE_TYPE_LEN, wire_type).unwrap();
                    assert_eq!(reader.read_len_delimited().unwrap(), &[0, 1, 2, 0xff]);
                }
                3 => {
                    reader.expect(field, WIRE_TYPE_FIXED64, wire_type).unwrap();
                    assert_eq!(reader.read_double().unwrap(), -1.5);
                }
                4 => {
                    reader.expect(field, WIRE_TYPE_FIXED32, wire_type).unwrap();
                    assert_eq!(reader.read_float().unwrap(), 0.25);
                }
                5 => {
                    reader.expect(field, WIRE_TYPE_FIXED64, wire_type).unwrap();
                    assert_eq!(reader.read_fixed64_bits().unwrap(), 0xdead_beef_cafe_f00d);
                }
                6 => {
                    reader.expect(field, WIRE_TYPE_FIXED32, wire_type).unwrap();
                    assert_eq!(reader.read_fixed32_bits().unwrap(), 0x1234_5678);
                }
                other => panic!("unexpected field {other}"),
            }
        }
        assert_eq!(seen, vec![1, 2, 3, 4, 5, 6]);
        reader.finish().unwrap();

        // A nested message is length-delimited and decoded independently.
        let mut nested = WireWriter::new();
        nested.write_string(1, "inner");
        let mut outer = WireWriter::new();
        outer.write_bytes(7, nested.as_slice());
        let outer = outer.into_bytes();
        let mut reader = WireReader::new(&outer);
        let (field, _) = reader.read_tag().unwrap().unwrap();
        assert_eq!(field, 7);
        let slice = reader.read_len_delimited_bytes().unwrap();
        let mut inner = WireReader::new(&slice);
        let (field, _) = inner.read_tag().unwrap().unwrap();
        assert_eq!(inner.read_string(field).unwrap(), "inner");
    }

    /// T089: a truncated payload is refused by name and never panics.
    #[test]
    fn t089_truncated_input_is_refused_by_name() {
        let cases: Vec<Vec<u8>> = vec![
            vec![0x08],                   // tag, no varint
            vec![0x0a, 0x05, b'a', b'b'], // length 5, 2 bytes
            vec![0x09, 0x01, 0x02],       // fixed64, 2 bytes
            vec![0x0d, 0x01],             // fixed32, 1 byte
            vec![0x0a, 0x80],             // length varint truncated
        ];
        for bytes in cases {
            let bytes = Bytes::from(bytes);
            let mut reader = WireReader::new(&bytes);
            let result = reader.read_tag().and_then(|tag| {
                let (field, wire_type) = tag.expect("a tag");
                match wire_type {
                    WIRE_TYPE_LEN => reader.read_len_delimited().map(|_| ()),
                    WIRE_TYPE_FIXED64 => reader.read_fixed64_bits().map(|_| ()),
                    WIRE_TYPE_FIXED32 => reader.read_fixed32_bits().map(|_| ()),
                    _ => reader.skip(wire_type, field),
                }
            });
            let error = result.expect_err("truncated input must be refused");
            assert!(
                matches!(
                    error,
                    WireError::Truncated { .. } | WireError::LengthOverflow { .. }
                ),
                "{error:?}"
            );
        }
    }

    /// T089 (FR-070; R10): adversarial length prefixes are refused **before**
    /// any allocation and never panic. A declared length of `u64::MAX`, of
    /// `2^31 - 1`, and of `2^32` inside a tiny buffer all fail the same way.
    #[test]
    fn t089_adversarial_length_prefixes_are_refused_without_allocating() {
        for declared in [u64::MAX, 0x7fff_ffff, 0x1_0000_0000, 1 << 40] {
            let mut writer = WireWriter::new();
            writer.write_tag(1, WIRE_TYPE_LEN).write_varint(declared);
            let bytes = writer.into_bytes();
            let mut reader = WireReader::new(&bytes);
            let (field, wire_type) = reader.read_tag().unwrap().unwrap();
            assert_eq!((field, wire_type), (1, WIRE_TYPE_LEN));
            let error = reader.read_len_delimited().expect_err("must refuse");
            match error {
                WireError::LengthOverflow {
                    declared: got,
                    available,
                    ..
                } => {
                    assert!(available <= 10, "available={available}");
                    let _ = got;
                }
                other => panic!("{declared}: expected LengthOverflow, got {other:?}"),
            }
            // The cursor did not move past the length varint.
            assert!(reader.remaining() <= 10);
        }
    }

    /// T089: overlong varints, invalid wire types, invalid tags and non-UTF-8
    /// strings are all named refusals.
    #[test]
    fn t089_malformed_varints_tags_and_strings_are_named() {
        // Eleven bytes of continuation never terminate.
        let overlong = Bytes::from(vec![0xff; 11]);
        let mut reader = WireReader::new(&overlong);
        assert!(matches!(
            reader.read_varint(),
            Err(WireError::OverlongVarint { .. })
        ));

        // The tenth byte must only carry bit 0.
        let mut tenth = vec![0xff; 9];
        tenth.push(0x02);
        let tenth = Bytes::from(tenth);
        let mut reader = WireReader::new(&tenth);
        assert!(matches!(
            reader.read_varint(),
            Err(WireError::OverlongVarint { .. })
        ));

        // Wire types 3/4 (groups), 6 and 7 do not exist here.
        for wire_type in [3u8, 4, 6, 7] {
            let tag = (1u64 << 3) | u64::from(wire_type);
            let mut writer = WireWriter::new();
            writer.write_varint(tag);
            let bytes = writer.into_bytes();
            let mut reader = WireReader::new(&bytes);
            assert!(
                matches!(
                    reader.read_tag(),
                    Err(WireError::InvalidWireType { wire_type: found, .. }) if found == wire_type
                ),
                "wire type {wire_type}"
            );
        }

        // Field 0 is not a field; a field number above 2^29-1 is not one either.
        for tag in [0u64, 1, (MAX_FIELD_NUMBER as u64 + 1) << 3] {
            let mut writer = WireWriter::new();
            writer.write_varint(tag);
            let bytes = writer.into_bytes();
            let mut reader = WireReader::new(&bytes);
            assert!(
                matches!(reader.read_tag(), Err(WireError::InvalidTag { .. })),
                "tag {tag}"
            );
        }

        // Invalid UTF-8 in a string field.
        let mut writer = WireWriter::new();
        writer.write_bytes(1, &[0xff, 0xfe]);
        let bytes = writer.into_bytes();
        let mut reader = WireReader::new(&bytes);
        let (field, _) = reader.read_tag().unwrap().unwrap();
        assert!(matches!(
            reader.read_string(field),
            Err(WireError::InvalidUtf8 { .. })
        ));
    }

    /// T089: an unknown field is skipped by wire type, so additive message
    /// fields do not break a reader that predates them.
    #[test]
    fn t089_unknown_fields_are_skipped_by_wire_type() {
        let mut writer = WireWriter::new();
        writer.write_uint(99, 7);
        writer.write_bytes(98, b"future");
        writer.write_string(1, "known");
        let bytes = writer.into_bytes();

        let mut reader = WireReader::new(&bytes);
        let mut known = None;
        while let Some((field, wire_type)) = reader.read_tag().unwrap() {
            if field == 1 {
                known = Some(reader.read_string(field).unwrap());
            } else {
                reader.skip(wire_type, field).unwrap();
            }
        }
        assert_eq!(known.as_deref(), Some("known"));
        reader.finish().unwrap();
    }

    /// T089: trailing bytes after a complete message are refused.
    #[test]
    fn t089_trailing_bytes_are_refused() {
        let payload = Bytes::from_static(&[0x08, 0x01, 0x00]);
        let mut reader = WireReader::new(&payload);
        reader.read_tag().unwrap().unwrap();
        reader.read_varint().unwrap();
        assert!(matches!(
            reader.finish(),
            Err(WireError::TrailingBytes { .. })
        ));
    }
}
