//! Order-preserving key encoding (`contracts/part-format.md` §4).
//!
//! The implementation lives once in `spacestorage_query::columnar_ir::encode_key`
//! so a predicate bound and a part key compare byte-for-byte. This module adds
//! the decode side and the `columnar`-local entry points; it never re-implements
//! the encoding.

use spacestorage_query::relational::LiteralValue;
use spacestorage_types::ValueDomain;

pub use spacestorage_query::columnar_ir::encode_key;

/// Decode a key back to its typed value. `None` means the bytes are not a valid
/// key for this domain (or the domain has no key encoding).
pub fn decode_key(domain: ValueDomain, bytes: &[u8]) -> Option<LiteralValue> {
    match domain {
        ValueDomain::Uint8 if bytes.len() == 1 => Some(LiteralValue::UInt(bytes[0] as u64)),
        ValueDomain::Uint16 if bytes.len() == 2 => Some(LiteralValue::UInt(
            u16::from_be_bytes(bytes.try_into().ok()?) as u64,
        )),
        ValueDomain::Uint32 if bytes.len() == 4 => Some(LiteralValue::UInt(
            u32::from_be_bytes(bytes.try_into().ok()?) as u64,
        )),
        ValueDomain::Uint64 if bytes.len() == 8 => Some(LiteralValue::UInt(u64::from_be_bytes(
            bytes.try_into().ok()?,
        ))),
        ValueDomain::Int8 if bytes.len() == 1 => {
            Some(LiteralValue::Int((bytes[0] ^ 0x80) as i8 as i64))
        }
        ValueDomain::Int16 if bytes.len() == 2 => {
            let raw = u16::from_be_bytes(bytes.try_into().ok()?) ^ 0x8000;
            Some(LiteralValue::Int(raw as i16 as i64))
        }
        ValueDomain::Int32 if bytes.len() == 4 => {
            let raw = u32::from_be_bytes(bytes.try_into().ok()?) ^ 0x8000_0000;
            Some(LiteralValue::Int(raw as i32 as i64))
        }
        ValueDomain::Int64 if bytes.len() == 8 => {
            let raw = u64::from_be_bytes(bytes.try_into().ok()?) ^ 0x8000_0000_0000_0000;
            Some(LiteralValue::Int(raw as i64))
        }
        ValueDomain::Date if bytes.len() == 4 => {
            let raw = u32::from_be_bytes(bytes.try_into().ok()?) ^ 0x8000_0000;
            Some(LiteralValue::Date(raw as i32))
        }
        ValueDomain::DateTime if bytes.len() == 8 => {
            let raw = u64::from_be_bytes(bytes.try_into().ok()?) ^ 0x8000_0000_0000_0000;
            Some(LiteralValue::DateTime(raw as i64))
        }
        ValueDomain::Utf8 | ValueDomain::Bytes => decode_string(bytes).map(LiteralValue::String),
        ValueDomain::FixedString { len } if bytes.len() == len as usize => {
            Some(LiteralValue::FixedString(bytes.to_vec()))
        }
        _ => None,
    }
}

fn decode_string(bytes: &[u8]) -> Option<String> {
    if !bytes.ends_with(&[0, 0]) {
        return None;
    }
    let body = &bytes[..bytes.len() - 2];
    let mut out = Vec::with_capacity(body.len());
    let mut i = 0;
    while i < body.len() {
        if body[i] == 0 {
            if body.get(i + 1) == Some(&0xFF) {
                out.push(0);
                i += 2;
                continue;
            }
            return None;
        }
        out.push(body[i]);
        i += 1;
    }
    String::from_utf8(out).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn roundtrip(domain: ValueDomain, value: LiteralValue) {
        let encoded = encode_key(domain.clone(), &value).expect("domain has a key");
        let decoded = decode_key(domain.clone(), &encoded).expect("decodes");
        assert_eq!(decoded, value, "{domain:?}");
    }

    /// T029: every W1 key domain encodes in sorted order and decodes back.
    #[test]
    fn key_encoding_is_order_preserving_for_every_w1_domain() {
        fn sorted(domain: ValueDomain, values: Vec<LiteralValue>) {
            let mut encoded: Vec<Vec<u8>> = values
                .iter()
                .map(|value| encode_key(domain.clone(), value).unwrap())
                .collect();
            let original = encoded.clone();
            encoded.sort();
            assert_eq!(encoded, original, "{domain:?}");
            for value in values {
                roundtrip(domain.clone(), value);
            }
        }

        sorted(
            ValueDomain::Int8,
            vec![
                LiteralValue::Int(-128),
                LiteralValue::Int(-1),
                LiteralValue::Int(0),
                LiteralValue::Int(127),
            ],
        );
        sorted(
            ValueDomain::Int16,
            vec![
                LiteralValue::Int(-32_768),
                LiteralValue::Int(0),
                LiteralValue::Int(32_767),
            ],
        );
        sorted(
            ValueDomain::Int32,
            vec![
                LiteralValue::Int(i32::MIN as i64),
                LiteralValue::Int(0),
                LiteralValue::Int(i32::MAX as i64),
            ],
        );
        sorted(
            ValueDomain::Int64,
            vec![
                LiteralValue::Int(i64::MIN),
                LiteralValue::Int(0),
                LiteralValue::Int(i64::MAX),
            ],
        );
        sorted(
            ValueDomain::Uint8,
            vec![
                LiteralValue::UInt(0),
                LiteralValue::UInt(1),
                LiteralValue::UInt(255),
            ],
        );
        sorted(
            ValueDomain::Uint16,
            vec![LiteralValue::UInt(0), LiteralValue::UInt(u16::MAX as u64)],
        );
        sorted(
            ValueDomain::Uint32,
            vec![LiteralValue::UInt(0), LiteralValue::UInt(u32::MAX as u64)],
        );
        sorted(
            ValueDomain::Uint64,
            vec![LiteralValue::UInt(0), LiteralValue::UInt(u64::MAX)],
        );
        sorted(
            ValueDomain::Date,
            vec![
                LiteralValue::Date(-1),
                LiteralValue::Date(0),
                LiteralValue::Date(20_454),
            ],
        );
        sorted(
            ValueDomain::DateTime,
            vec![
                LiteralValue::DateTime(-1),
                LiteralValue::DateTime(0),
                LiteralValue::DateTime(1_800_000_000),
            ],
        );
        sorted(
            ValueDomain::Utf8,
            vec![
                LiteralValue::String(String::new()),
                LiteralValue::String("a".into()),
                LiteralValue::String("ab".into()),
                LiteralValue::String("b".into()),
            ],
        );
        sorted(
            ValueDomain::FixedString { len: 4 },
            vec![
                LiteralValue::FixedString(vec![0, 0, 0, 0]),
                LiteralValue::FixedString(vec![b'a', 0, 0, 0]),
                LiteralValue::FixedString(vec![b'a', b'b', 0, 0]),
            ],
        );
    }

    /// T029: the `0x00 → 0x00 0xFF` escape keeps an embedded NUL ordered before
    /// the terminator and round-trips.
    #[test]
    fn string_key_with_embedded_nul_sorts_and_round_trips() {
        let with_nul = LiteralValue::String("a\0b".into());
        let plain = LiteralValue::String("ab".into());
        let a = encode_key(ValueDomain::Utf8, &with_nul).unwrap();
        let b = encode_key(ValueDomain::Utf8, &plain).unwrap();
        assert!(a < b);
        assert_eq!(decode_key(ValueDomain::Utf8, &a), Some(with_nul));
        assert_eq!(decode_key(ValueDomain::Utf8, &b), Some(plain));
    }
}
