//! Per-block dictionary with the `dictionary-fallback` flag on overflow (003 `codecs.md` §2).
//!
//! Layout: a mode byte — `0` dictionary, `1` plain fallback — then either
//! `count u32` / `distinct u32` / distinct values as `u32`-length-prefixed
//! blobs / one `u32` symbol id per value, or the `plain` encoding of the same
//! column. When the distinct count exceeds the caller's per-block budget the
//! encoder emits mode `1` and reports `fell_back`, so **a write is never refused
//! for dictionary overflow** (`021` FR-040/FR-041). The mode byte mirrors the
//! `SSB1` `dictionary-fallback` flag so the block header and the payload agree.

use crate::CodecError;
use crate::encoding::{plain, put_u32, read_bytes, read_count, read_u32};

/// An encoded column plus whether the dictionary fell back to `plain`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DictionaryOutput {
    /// The encoded payload (mode byte first).
    pub bytes: Vec<u8>,
    /// `true` when the distinct count overflowed and `bytes` is a plain block.
    pub fell_back: bool,
}

/// Mode byte: a real dictionary follows.
const MODE_DICTIONARY: u8 = 0;
/// Mode byte: a `plain` block follows because the dictionary overflowed.
const MODE_PLAIN: u8 = 1;

/// Encode a byte-string column with a per-block dictionary.
pub fn encode_bytes(values: &[Vec<u8>], max_distinct: usize) -> DictionaryOutput {
    let mut distinct: Vec<&[u8]> = Vec::new();
    let mut symbols: Vec<u32> = Vec::with_capacity(values.len());
    let mut seen: std::collections::HashMap<&[u8], u32> =
        std::collections::HashMap::with_capacity(values.len().min(1024));
    for value in values {
        match seen.get(value.as_slice()) {
            Some(&id) => symbols.push(id),
            None => {
                let id = distinct.len() as u32;
                seen.insert(value.as_slice(), id);
                distinct.push(value.as_slice());
                symbols.push(id);
            }
        }
    }

    if distinct.len() > max_distinct {
        let mut bytes = Vec::with_capacity(1 + 4 + values.len());
        bytes.push(MODE_PLAIN);
        bytes.extend_from_slice(&plain::encode_bytes(values));
        return DictionaryOutput {
            bytes,
            fell_back: true,
        };
    }

    let mut bytes = Vec::new();
    bytes.push(MODE_DICTIONARY);
    put_u32(&mut bytes, values.len() as u32);
    put_u32(&mut bytes, distinct.len() as u32);
    for value in &distinct {
        put_u32(&mut bytes, value.len() as u32);
        bytes.extend_from_slice(value);
    }
    for symbol in symbols {
        put_u32(&mut bytes, symbol);
    }
    DictionaryOutput {
        bytes,
        fell_back: false,
    }
}

/// Decode a dictionary-or-plain byte-string column.
pub fn decode_bytes(bytes: &[u8]) -> Result<Vec<Vec<u8>>, CodecError> {
    let (&mode, payload) = bytes
        .split_first()
        .ok_or_else(|| CodecError::truncated(1, 0))?;
    match mode {
        MODE_DICTIONARY => decode_dictionary(payload),
        MODE_PLAIN => plain::decode_bytes(payload),
        other => Err(CodecError::corrupt(format!(
            "unknown dictionary mode byte {other}"
        ))),
    }
}

fn decode_dictionary(bytes: &[u8]) -> Result<Vec<Vec<u8>>, CodecError> {
    let mut cursor = 0;
    let count = read_count(bytes, &mut cursor)?;
    let distinct_count = read_count(bytes, &mut cursor)?;
    let mut distinct = Vec::with_capacity(distinct_count.min(bytes.len()));
    for _ in 0..distinct_count {
        distinct.push(read_bytes(bytes, &mut cursor)?);
    }
    let mut out = Vec::with_capacity(count.min(bytes.len()));
    for _ in 0..count {
        let symbol = read_u32(bytes, &mut cursor)? as usize;
        let value = distinct.get(symbol).ok_or_else(|| {
            CodecError::corrupt(format!("dictionary symbol {symbol} is out of range"))
        })?;
        out.push(value.clone());
    }
    Ok(out)
}

/// Encode an `i64` column keyed as 8-byte little-endian words.
pub fn encode_i64(values: &[i64], max_distinct: usize) -> DictionaryOutput {
    let words: Vec<Vec<u8>> = values
        .iter()
        .map(|value| value.to_le_bytes().to_vec())
        .collect();
    encode_bytes(&words, max_distinct)
}

/// Decode an `i64` column encoded with [`encode_i64`].
pub fn decode_i64(bytes: &[u8]) -> Result<Vec<i64>, CodecError> {
    decode_bytes(bytes)?
        .into_iter()
        .map(|value| {
            let word: [u8; 8] = value
                .as_slice()
                .try_into()
                .map_err(|_| CodecError::corrupt("dictionary i64 symbol is not 8 bytes"))?;
            Ok(i64::from_le_bytes(word))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use crate::CodecError;

    #[test]
    fn dictionary_golden_vector() {
        // mode 0 = dictionary; count; distinct count; the distinct values as
        // length-prefixed bytes; then one u32 symbol id per value.
        let out = super::encode_bytes(&[b"a".to_vec(), b"b".to_vec(), b"a".to_vec()], 1024);
        assert!(!out.fell_back);
        assert_eq!(
            out.bytes,
            vec![
                0, // mode: dictionary
                3, 0, 0, 0, // count
                2, 0, 0, 0, // distinct
                1, 0, 0, 0, b'a', // distinct[0]
                1, 0, 0, 0, b'b', // distinct[1]
                0, 0, 0, 0, // symbol 0
                1, 0, 0, 0, // symbol 1
                0, 0, 0, 0, // symbol 0
            ]
        );
        assert_eq!(
            super::decode_bytes(&out.bytes).unwrap(),
            vec![b"a".to_vec(), b"b".to_vec(), b"a".to_vec()]
        );
    }

    #[test]
    fn dictionary_overflow_falls_back_to_plain_and_never_refuses_the_write() {
        // Cardinality 3 > max 2 forces the fallback path for this block.
        let values = [b"a".to_vec(), b"b".to_vec(), b"c".to_vec()];
        let out = super::encode_bytes(&values, 2);
        assert!(out.fell_back, "a write is never refused for overflow");
        assert_eq!(out.bytes[0], 1, "mode byte marks the plain fallback");
        assert_eq!(super::decode_bytes(&out.bytes).unwrap(), values.to_vec());
        // A block that falls back is still a lossless block.
        assert_eq!(
            super::decode_bytes(&out.bytes).unwrap(),
            super::decode_bytes(&super::encode_bytes(&values, 1024).bytes).unwrap()
        );
    }

    #[test]
    fn dictionary_roundtrips_integer_and_uuid_shaped_columns() {
        let ints = [7i64, 7, 9, 7, 9];
        let out = super::encode_i64(&ints, 65_536);
        assert!(!out.fell_back);
        assert_eq!(super::decode_i64(&out.bytes).unwrap(), ints);

        let uuids: Vec<Vec<u8>> = (0..64).map(|i| vec![i as u8; 16]).collect();
        let out = super::encode_bytes(&uuids, 65_536);
        assert_eq!(super::decode_bytes(&out.bytes).unwrap(), uuids);
    }

    #[test]
    fn dictionary_roundtrips_empty_columns() {
        let out = super::encode_bytes(&[], 1024);
        assert!(!out.fell_back);
        assert_eq!(
            super::decode_bytes(&out.bytes).unwrap(),
            Vec::<Vec<u8>>::new()
        );
    }

    #[test]
    fn dictionary_refuses_an_unknown_mode_byte() {
        let err = super::decode_bytes(&[7, 0, 0, 0, 0]).unwrap_err();
        assert!(matches!(err, CodecError::Corrupt { .. }), "got {err:?}");
    }
}
