//! `delta1` — the additive first-order delta with zigzag varint (021 FR-003/FR-040).
//!
//! Layout: `count u32 LE`, `v0` as `i64` LE, then one zigzag-varint first-order
//! delta per following value. Unlike `delta`, it never differences a second
//! time, so a jittery-but-monotonic stream keeps its per-step sizes. Wrapping
//! arithmetic keeps the full `i64` domain lossless.

use crate::encoding::{put_u32, read_count, read_i64};
use crate::{CodecError, put_zigzag_varint, read_zigzag_varint};

/// Encode an `i64` column as first-order deltas.
pub fn encode(values: &[i64]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + values.len());
    put_u32(&mut out, values.len() as u32);
    let Some((&first, rest)) = values.split_first() else {
        return out;
    };
    out.extend_from_slice(&first.to_le_bytes());
    let mut previous = first;
    for &value in rest {
        put_zigzag_varint(&mut out, value.wrapping_sub(previous));
        previous = value;
    }
    out
}

/// Decode a first-order delta `i64` column.
pub fn decode(bytes: &[u8]) -> Result<Vec<i64>, CodecError> {
    let mut cursor = 0;
    let count = read_count(bytes, &mut cursor)?;
    let mut out = Vec::with_capacity(count.min(bytes.len()));
    if count == 0 {
        return Ok(out);
    }
    let mut previous = read_i64(bytes, &mut cursor)?;
    out.push(previous);
    for _ in 1..count {
        previous = previous.wrapping_add(read_zigzag_varint(bytes, &mut cursor)?);
        out.push(previous);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use crate::CodecError;

    #[test]
    fn delta1_is_first_order_golden_vector() {
        // count u32 LE, v0 as i64 LE, then one zigzag-varint first-order delta per
        // following value (no second-order differencing).
        let bytes = super::encode(&[1000, 1003, 1006, 1009]);
        assert_eq!(
            bytes,
            vec![
                4, 0, 0, 0, // count
                0xe8, 0x03, 0, 0, 0, 0, 0, 0,    // 1000 as i64 LE
                0x06, // +3
                0x06, // +3 (delta1 keeps the first-order delta, it does not zero out)
                0x06, // +3
            ]
        );
        assert_eq!(super::decode(&bytes).unwrap(), vec![1000, 1003, 1006, 1009]);
    }

    #[test]
    fn delta1_roundtrips_strictly_increasing_and_decreasing_streams() {
        for stream in [
            Vec::<i64>::new(),
            vec![0],
            vec![5, 4, 3, 2, 1],
            vec![i64::MAX, i64::MIN],
            (0..500).map(|i| 1_700_000_000_000 - i * 1_000).collect(),
        ] {
            let bytes = super::encode(&stream);
            assert_eq!(super::decode(&bytes).unwrap(), stream, "delta1 round-trip");
        }
    }

    #[test]
    fn delta1_refuses_a_truncated_delta_stream() {
        // count says 2 but only the first value is present.
        let err = super::decode(&[2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]).unwrap_err();
        assert!(matches!(err, CodecError::Truncated { .. }), "got {err:?}");
    }
}
