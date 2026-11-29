//! `delta` — delta-of-delta with zigzag varint. The unchanged `003` id, used by
//! the `l3-timeseries.def` `ts` field (021 R24).
//!
//! Layout: `count u32 LE`, `v0` as `i64` LE, then — for streams of two or more
//! values — the first-order delta of `v1` and one delta-of-delta per following
//! value, each a zigzag varint. A strictly regular step collapses to a single
//! zero byte per value, which is why the `003` fixture declares this id for
//! timestamps. Arithmetic is wrapping, so the full `i64` domain round-trips.

use crate::encoding::{put_u32, read_count, read_i64};
use crate::{CodecError, put_zigzag_varint, read_zigzag_varint};

/// Encode an `i64` column as delta-of-delta.
pub fn encode(values: &[i64]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + values.len());
    put_u32(&mut out, values.len() as u32);
    let Some((&first, rest)) = values.split_first() else {
        return out;
    };
    out.extend_from_slice(&first.to_le_bytes());
    let Some((&second, tail)) = rest.split_first() else {
        return out;
    };
    let mut previous_delta = second.wrapping_sub(first);
    put_zigzag_varint(&mut out, previous_delta);
    let mut previous = second;
    for &value in tail {
        let delta = value.wrapping_sub(previous);
        put_zigzag_varint(&mut out, delta.wrapping_sub(previous_delta));
        previous_delta = delta;
        previous = value;
    }
    out
}

/// Decode a delta-of-delta `i64` column.
pub fn decode(bytes: &[u8]) -> Result<Vec<i64>, CodecError> {
    let mut cursor = 0;
    let count = read_count(bytes, &mut cursor)?;
    let mut out = Vec::with_capacity(count.min(bytes.len()));
    if count == 0 {
        return Ok(out);
    }
    let mut previous = read_i64(bytes, &mut cursor)?;
    out.push(previous);
    if count == 1 {
        return Ok(out);
    }
    let mut previous_delta = read_zigzag_varint(bytes, &mut cursor)?;
    previous = previous.wrapping_add(previous_delta);
    out.push(previous);
    for _ in 2..count {
        let delta_of_delta = read_zigzag_varint(bytes, &mut cursor)?;
        previous_delta = previous_delta.wrapping_add(delta_of_delta);
        previous = previous.wrapping_add(previous_delta);
        out.push(previous);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use crate::CodecError;

    /// The `l3-timeseries.def` `ts` column shape: UTC milliseconds, strictly
    /// ascending, 15 s step. The fixture declares `encoding.ts = delta`, so this
    /// stream is the golden case the `003` meaning has to keep decoding.
    const TS_GOLDEN_MS: [i64; 8] = [
        1_704_067_200_000,
        1_704_067_215_000,
        1_704_067_230_000,
        1_704_067_245_000,
        1_704_067_260_000,
        1_704_067_275_000,
        1_704_067_290_000,
        1_704_067_305_000,
    ];

    #[test]
    fn delta_is_delta_of_delta_golden_vector() {
        // count u32 LE, v0 as i64 LE, then zigzag-varint first delta and
        // zigzag-varint delta-of-delta entries.
        let bytes = super::encode(&[1000, 1003, 1006, 1009]);
        assert_eq!(
            bytes,
            vec![
                4, 0, 0, 0, // count
                0xe8, 0x03, 0, 0, 0, 0, 0, 0,    // 1000 as i64 LE
                0x06, // +3 zigzag = 6
                0x00, // delta-of-delta 0
                0x00, // delta-of-delta 0
            ]
        );
        assert_eq!(super::decode(&bytes).unwrap(), vec![1000, 1003, 1006, 1009]);
    }

    #[test]
    fn delta_roundtrips_the_timeseries_def_timestamp_stream() {
        let bytes = super::encode(&TS_GOLDEN_MS);
        // v0 + one three-byte first-delta varint (15 000 -> zigzag 30 000) +
        // six zero delta-of-delta entries.
        assert_eq!(bytes.len(), 4 + 8 + 3 + 6);
        assert_eq!(super::decode(&bytes).unwrap(), TS_GOLDEN_MS.to_vec());
    }

    #[test]
    fn delta_is_lossless_on_the_hard_values() {
        for stream in [
            Vec::<i64>::new(),
            vec![0],
            vec![i64::MIN],
            vec![i64::MAX, i64::MIN],
            vec![0, 0, 0, 1, 1, 1, -7, -7, i64::MIN, i64::MAX],
            (0..1000).map(|i| 1_700_000_000_000 + i * 10_000).collect(),
        ] {
            let bytes = super::encode(&stream);
            assert_eq!(super::decode(&bytes).unwrap(), stream, "delta round-trip");
        }
    }

    #[test]
    fn delta_and_delta1_are_distinct_encodings_with_distinct_bytes() {
        // T012: the two delta ids are distinct, frozen, and neither changes meaning.
        assert_ne!(crate::Encoding::Delta.id(), crate::Encoding::Delta1.id());
        assert_ne!(
            crate::Encoding::Delta.name(),
            crate::Encoding::Delta1.name()
        );
        assert_ne!(crate::Encoding::Delta.id(), crate::Encoding::Plain.id());

        // The same second-order-friendly stream codes differently under the two
        // formats (delta-of-delta vs first-order), so a reader can never confuse
        // them silently.
        let stream = [1000, 1003, 1006, 1009];
        assert_ne!(
            super::encode(&stream),
            crate::encoding::delta1::encode(&stream)
        );
    }

    #[test]
    fn delta_refuses_a_truncated_first_value() {
        let err = super::decode(&[1, 0, 0, 0, 1, 2]).unwrap_err();
        assert!(matches!(err, CodecError::Truncated { .. }), "got {err:?}");
    }
}
