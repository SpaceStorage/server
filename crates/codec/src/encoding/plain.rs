//! Fixed-width and length-prefixed encoding; applicable to every data kind (003 `codecs.md` §2).
//!
//! Layout: `count u32 LE`, then the payload — 8-byte little-endian words for
//! `i64`/`f64`, one byte per `bool`, and `u32`-length-prefixed blobs for
//! strings/bytes/UUIDs/JSON. `plain` is the fallback that always decodes, so
//! every `SSB1` reader can recover a block even if it does not know the writer's
//! chosen encoding.

use crate::CodecError;
use crate::encoding::{put_u32, read_bytes, read_count, read_i64, read_slice, read_u32, read_u64};

/// Encode `i64` values (integer, timestamp, date, time, key columns).
pub fn encode_i64(values: &[i64]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + values.len() * 8);
    put_u32(&mut out, values.len() as u32);
    for value in values {
        out.extend_from_slice(&value.to_le_bytes());
    }
    out
}

/// Decode an `i64` column.
pub fn decode_i64(bytes: &[u8]) -> Result<Vec<i64>, CodecError> {
    let mut cursor = 0;
    let count = read_count(bytes, &mut cursor)?;
    let mut out = Vec::with_capacity(count.min(bytes.len()));
    for _ in 0..count {
        out.push(read_i64(bytes, &mut cursor)?);
    }
    Ok(out)
}

/// Encode `f64` values bitwise (float and histogram-bound columns).
pub fn encode_f64(values: &[f64]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + values.len() * 8);
    put_u32(&mut out, values.len() as u32);
    for value in values {
        out.extend_from_slice(&value.to_bits().to_le_bytes());
    }
    out
}

/// Decode an `f64` column bitwise, so `NaN` payloads and `-0.0` survive.
pub fn decode_f64(bytes: &[u8]) -> Result<Vec<f64>, CodecError> {
    let mut cursor = 0;
    let count = read_count(bytes, &mut cursor)?;
    let mut out = Vec::with_capacity(count.min(bytes.len()));
    for _ in 0..count {
        out.push(f64::from_bits(read_u64(bytes, &mut cursor)?));
    }
    Ok(out)
}

/// Encode a `bool` column as one `0`/`1` byte per value.
pub fn encode_bool(values: &[bool]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + values.len());
    put_u32(&mut out, values.len() as u32);
    out.extend(values.iter().map(|value| u8::from(*value)));
    out
}

/// Decode a `bool` column; a byte other than `0`/`1` is corrupt.
pub fn decode_bool(bytes: &[u8]) -> Result<Vec<bool>, CodecError> {
    let mut cursor = 0;
    let count = read_count(bytes, &mut cursor)?;
    let raw = read_slice(bytes, &mut cursor, count)?;
    raw.iter()
        .map(|byte| match byte {
            0 => Ok(false),
            1 => Ok(true),
            other => Err(CodecError::corrupt(format!(
                "plain bool byte {other} is neither 0 nor 1"
            ))),
        })
        .collect()
}

/// Encode a length-prefixed byte-string column (string, bytes, UUID, JSON, geo).
pub fn encode_bytes(values: &[Vec<u8>]) -> Vec<u8> {
    let mut out = Vec::new();
    put_u32(&mut out, values.len() as u32);
    for value in values {
        put_u32(&mut out, value.len() as u32);
        out.extend_from_slice(value);
    }
    out
}

/// Decode a length-prefixed byte-string column.
pub fn decode_bytes(bytes: &[u8]) -> Result<Vec<Vec<u8>>, CodecError> {
    let mut cursor = 0;
    let count = read_count(bytes, &mut cursor)?;
    let mut out = Vec::with_capacity(count.min(bytes.len()));
    for _ in 0..count {
        out.push(read_bytes(bytes, &mut cursor)?);
    }
    Ok(out)
}

/// One native-histogram value for the structured `plain` encoding of the
/// additive `histogram` data kind (`021` T185/T186).
///
/// The shape is the codec's own, so the shared crate owns the bytes and neither
/// the engine nor a protocol surface invents a second layout. Bucket counts are
/// delta-encoded per side, exactly as the prompb wire carries them.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct HistogramValue {
    pub count: u64,
    pub sum: f64,
    pub schema: i32,
    pub zero_threshold: f64,
    pub zero_count: u64,
    pub positive_spans: Vec<(i32, u32)>,
    pub positive_deltas: Vec<i64>,
    pub negative_spans: Vec<(i32, u32)>,
    pub negative_deltas: Vec<i64>,
}

/// Append a `u16`-counted span table.
fn put_spans(out: &mut Vec<u8>, spans: &[(i32, u32)]) {
    put_u32(out, spans.len() as u32);
    for (offset, length) in spans {
        out.extend_from_slice(&offset.to_le_bytes());
        out.extend_from_slice(&length.to_le_bytes());
    }
}

fn put_i64s(out: &mut Vec<u8>, values: &[i64]) {
    put_u32(out, values.len() as u32);
    for value in values {
        out.extend_from_slice(&value.to_le_bytes());
    }
}

/// Encode one histogram value.
///
/// Layout: `count u64 | sum bits u64 | schema i32 | zero_threshold bits u64 |
/// zero_count u64 | spans | deltas | spans | deltas`, where each span table is
/// `count u32` of `(offset i32, length u32)` and each delta table `count u32` of
/// `i64`.
pub fn encode_histogram(value: &HistogramValue) -> Vec<u8> {
    let mut out = Vec::with_capacity(48);
    out.extend_from_slice(&value.count.to_le_bytes());
    out.extend_from_slice(&value.sum.to_bits().to_le_bytes());
    out.extend_from_slice(&value.schema.to_le_bytes());
    out.extend_from_slice(&value.zero_threshold.to_bits().to_le_bytes());
    out.extend_from_slice(&value.zero_count.to_le_bytes());
    put_spans(&mut out, &value.positive_spans);
    put_i64s(&mut out, &value.positive_deltas);
    put_spans(&mut out, &value.negative_spans);
    put_i64s(&mut out, &value.negative_deltas);
    out
}

/// Decode one [`encode_histogram`] payload.
pub fn decode_histogram(bytes: &[u8]) -> Result<HistogramValue, CodecError> {
    let mut cursor = 0;
    let count = read_u64(bytes, &mut cursor)?;
    let sum = f64::from_bits(read_u64(bytes, &mut cursor)?);
    let schema = read_u32(bytes, &mut cursor)? as i32;
    let zero_threshold = f64::from_bits(read_u64(bytes, &mut cursor)?);
    let zero_count = read_u64(bytes, &mut cursor)?;
    let positive_spans = read_spans(bytes, &mut cursor)?;
    let positive_deltas = read_i64s(bytes, &mut cursor)?;
    let negative_spans = read_spans(bytes, &mut cursor)?;
    let negative_deltas = read_i64s(bytes, &mut cursor)?;
    if cursor != bytes.len() {
        return Err(CodecError::corrupt(format!(
            "histogram value has {} trailing bytes",
            bytes.len() - cursor
        )));
    }
    Ok(HistogramValue {
        count,
        sum,
        schema,
        zero_threshold,
        zero_count,
        positive_spans,
        positive_deltas,
        negative_spans,
        negative_deltas,
    })
}

fn read_spans(bytes: &[u8], cursor: &mut usize) -> Result<Vec<(i32, u32)>, CodecError> {
    let count = read_count(bytes, cursor)?;
    let mut spans = Vec::with_capacity(count.min(bytes.len()));
    for _ in 0..count {
        let offset = read_u32(bytes, cursor)? as i32;
        let length = read_u32(bytes, cursor)?;
        spans.push((offset, length));
    }
    Ok(spans)
}

fn read_i64s(bytes: &[u8], cursor: &mut usize) -> Result<Vec<i64>, CodecError> {
    let count = read_count(bytes, cursor)?;
    let mut values = Vec::with_capacity(count.min(bytes.len()));
    for _ in 0..count {
        values.push(read_i64(bytes, cursor)?);
    }
    Ok(values)
}

#[cfg(test)]
mod tests {
    use crate::CodecError;

    #[test]
    fn plain_i64_golden_vector() {
        // count u32 LE, then each value as i64 LE.
        let bytes = super::encode_i64(&[1, -1]);
        assert_eq!(
            bytes,
            vec![
                2, 0, 0, 0, // count
                1, 0, 0, 0, 0, 0, 0, 0, // 1
                0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, // -1
            ]
        );
        assert_eq!(super::decode_i64(&bytes).unwrap(), vec![1, -1]);
    }

    #[test]
    fn plain_bool_golden_vector() {
        let bytes = super::encode_bool(&[true, false, true]);
        assert_eq!(bytes, vec![3, 0, 0, 0, 1, 0, 1]);
        assert_eq!(super::decode_bool(&bytes).unwrap(), vec![true, false, true]);
    }

    #[test]
    fn plain_bytes_golden_vector() {
        let bytes = super::encode_bytes(&[b"ab".to_vec(), Vec::new()]);
        assert_eq!(
            bytes,
            vec![
                2, 0, 0, 0, // count
                2, 0, 0, 0, b'a', b'b', // "ab"
                0, 0, 0, 0, // ""
            ]
        );
        assert_eq!(
            super::decode_bytes(&bytes).unwrap(),
            vec![b"ab".to_vec(), Vec::new()]
        );
    }

    #[test]
    fn plain_roundtrips_every_kind_it_covers() {
        assert_eq!(
            super::decode_i64(&super::encode_i64(&[])).unwrap(),
            Vec::<i64>::new()
        );
        let ints = [i64::MIN, -1, 0, 1, i64::MAX];
        assert_eq!(super::decode_i64(&super::encode_i64(&ints)).unwrap(), ints);

        let floats = [0.0, -0.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY, 1.5];
        let decoded = super::decode_f64(&super::encode_f64(&floats)).unwrap();
        assert_eq!(decoded.len(), floats.len());
        // Bitwise lossless: `-0.0 != 0.0` compares equal under `==`, so compare bits.
        for (a, b) in floats.iter().zip(decoded.iter()) {
            assert_eq!(
                a.to_bits(),
                b.to_bits(),
                "plain f64 must be bitwise lossless"
            );
        }

        let bools = [true, true, false, true];
        assert_eq!(
            super::decode_bool(&super::encode_bool(&bools)).unwrap(),
            bools
        );

        let strings = vec![Vec::new(), b"x".to_vec(), vec![0u8; 300]];
        assert_eq!(
            super::decode_bytes(&super::encode_bytes(&strings)).unwrap(),
            strings
        );
    }

    #[test]
    fn plain_refuses_a_truncated_payload() {
        let err = super::decode_i64(&[1, 0, 0, 0, 7, 0, 0]).unwrap_err();
        assert!(
            matches!(err, CodecError::Truncated { .. }),
            "expected Truncated, got {err:?}"
        );
    }

    #[test]
    fn plain_refuses_a_non_boolean_byte() {
        let err = super::decode_bool(&[1, 0, 0, 0, 2]).unwrap_err();
        assert!(matches!(err, CodecError::Corrupt { .. }), "got {err:?}");
    }

    /// T186 (`021` FR-021/FR-003): the structured `plain` encoding of a native
    /// histogram round-trips every field bit-exactly.
    #[test]
    fn t186_plain_roundtrips_a_structured_histogram() {
        let value = super::HistogramValue {
            count: 9,
            sum: -1.5,
            schema: -2,
            zero_threshold: 0.001,
            zero_count: 1,
            positive_spans: vec![(0, 2), (4, 1)],
            positive_deltas: vec![2, 1, -1],
            negative_spans: vec![(-1, 2)],
            negative_deltas: vec![1, 3],
        };
        let bytes = super::encode_histogram(&value);
        assert_eq!(super::decode_histogram(&bytes).unwrap(), value);

        // A truncated payload is a refusal, never a partial histogram.
        let error = super::decode_histogram(&bytes[..bytes.len() - 3]).unwrap_err();
        assert!(
            matches!(error, CodecError::Truncated { .. }),
            "got {error:?}"
        );

        // Trailing bytes after a complete value are refused too.
        let mut longer = bytes.clone();
        longer.push(0);
        assert!(matches!(
            super::decode_histogram(&longer).unwrap_err(),
            CodecError::Corrupt { .. }
        ));
    }
}
