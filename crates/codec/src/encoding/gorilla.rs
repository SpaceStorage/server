//! `gorilla` (alias `xor`) — XOR bitstream for float and timestamp columns (003 `codecs.md` §2).
//!
//! The Gorilla bitstream: `count u32 LE`, the first value as 64 raw bits, then
//! per successor one of three codes — `0` (identical), `10` (reuse the previous
//! meaningful-bit window) or `11` + 5-bit leading zeros + 6-bit length (`0`
//! meaning 64) + the meaningful bits. Bits are written most-significant first
//! and the tail is zero-padded to a byte. Decoding is exact at the bit level, so
//! `-0.0`, infinities and the Prometheus stale-NaN pattern survive.

use crate::CodecError;
use crate::encoding::{put_u32, read_count};

/// Encode raw `u64` words with the Gorilla bitstream.
pub fn encode_bits(values: &[u64]) -> Vec<u8> {
    let mut out = Vec::new();
    put_u32(&mut out, values.len() as u32);
    let mut writer = BitWriter::default();
    let Some((&first, rest)) = values.split_first() else {
        return out;
    };
    writer.write_bits(first, 64);
    let mut previous = first;
    let mut window: Option<(u32, u32)> = None;
    for &value in rest {
        if value == previous {
            writer.write_bit(false);
            continue;
        }
        let xor = value ^ previous;
        // The leading field is five bits, so 32..=63 leading zeros are recorded
        // as 31 with a wider meaningful window. That is slightly less compact
        // but lossless.
        let leading = xor.leading_zeros().min(31);
        let trailing = xor.trailing_zeros();
        let meaningful = 64 - leading - trailing;
        if let Some((window_leading, window_trailing)) = window
            && leading >= window_leading
            && trailing >= window_trailing
        {
            writer.write_bit(true);
            writer.write_bit(false);
            let width = 64 - window_leading - window_trailing;
            writer.write_bits(xor >> window_trailing, width);
        } else {
            writer.write_bit(true);
            writer.write_bit(true);
            writer.write_bits(u64::from(leading), 5);
            let length_field = if meaningful == 64 { 0 } else { meaningful };
            writer.write_bits(u64::from(length_field), 6);
            writer.write_bits(xor >> trailing, meaningful);
            window = Some((leading, trailing));
        }
        previous = value;
    }
    out.extend_from_slice(&writer.finish());
    out
}

/// Decode a Gorilla bitstream of raw `u64` words.
pub fn decode_bits(bytes: &[u8]) -> Result<Vec<u64>, CodecError> {
    let mut cursor = 0;
    let count = read_count(bytes, &mut cursor)?;
    if count == 0 {
        return Ok(Vec::new());
    }
    let mut reader = BitReader::new(&bytes[cursor..]);
    let first = reader.read_bits(64)?;
    let mut out = Vec::with_capacity(count);
    out.push(first);
    let mut previous = first;
    let mut window: Option<(u32, u32)> = None;
    for _ in 1..count {
        if !reader.read_bit()? {
            out.push(previous);
            continue;
        }
        let xor = if reader.read_bit()? {
            let leading = reader.read_bits(5)? as u32;
            let length_field = reader.read_bits(6)? as u32;
            let meaningful = if length_field == 0 { 64 } else { length_field };
            if leading + meaningful > 64 {
                return Err(CodecError::corrupt(format!(
                    "gorilla window leading={leading} length={meaningful} exceeds 64 bits"
                )));
            }
            let trailing = 64 - leading - meaningful;
            let bits = reader.read_bits(meaningful)?;
            window = Some((leading, trailing));
            bits << trailing
        } else {
            let Some((leading, trailing)) = window else {
                return Err(CodecError::corrupt(
                    "gorilla reused a window before any window was defined",
                ));
            };
            let width = 64 - leading - trailing;
            reader.read_bits(width)? << trailing
        };
        previous ^= xor;
        out.push(previous);
    }
    Ok(out)
}

/// Encode an `f64` column bitwise (float and timestamp-as-float columns).
pub fn encode_f64(values: &[f64]) -> Vec<u8> {
    let words: Vec<u64> = values.iter().map(|value| value.to_bits()).collect();
    encode_bits(&words)
}

/// Decode an `f64` column bitwise.
pub fn decode_f64(bytes: &[u8]) -> Result<Vec<f64>, CodecError> {
    Ok(decode_bits(bytes)?
        .into_iter()
        .map(f64::from_bits)
        .collect())
}

/// MSB-first bit sink over a byte vector.
#[derive(Default)]
struct BitWriter {
    bytes: Vec<u8>,
    bits: usize,
}

impl BitWriter {
    fn write_bit(&mut self, bit: bool) {
        if self.bits % 8 == 0 {
            self.bytes.push(0);
        }
        if bit {
            let index = self.bits / 8;
            self.bytes[index] |= 1 << (7 - self.bits % 8);
        }
        self.bits += 1;
    }

    fn write_bits(&mut self, value: u64, count: u32) {
        for shift in (0..count).rev() {
            self.write_bit((value >> shift) & 1 == 1);
        }
    }

    fn finish(self) -> Vec<u8> {
        self.bytes
    }
}

/// MSB-first bit source that reports truncation instead of panicking.
struct BitReader<'a> {
    bytes: &'a [u8],
    bits: usize,
}

impl<'a> BitReader<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, bits: 0 }
    }

    fn read_bit(&mut self) -> Result<bool, CodecError> {
        let index = self.bits / 8;
        let byte = *self
            .bytes
            .get(index)
            .ok_or_else(|| CodecError::truncated(index + 1, self.bytes.len()))?;
        let bit = byte >> (7 - self.bits % 8) & 1 == 1;
        self.bits += 1;
        Ok(bit)
    }

    fn read_bits(&mut self, count: u32) -> Result<u64, CodecError> {
        let mut value = 0u64;
        for _ in 0..count {
            value = (value << 1) | u64::from(self.read_bit()?);
        }
        Ok(value)
    }
}

#[cfg(test)]
mod tests {
    use crate::CodecError;

    #[test]
    fn gorilla_golden_vector_for_repeated_values() {
        // count u32 LE, then the XOR bitstream: the first value is 64 raw bits and
        // each identical successor is a single `0` bit. 64 + 2 bits => 9 bytes.
        let bytes = super::encode_bits(&[0, 0, 0]);
        assert_eq!(bytes.len(), 4 + 9);
        assert_eq!(&bytes[..4], &[3, 0, 0, 0]);
        assert!(bytes[4..].iter().all(|b| *b == 0), "bitstream: {bytes:?}");
        assert_eq!(super::decode_bits(&bytes).unwrap(), vec![0, 0, 0]);
    }

    #[test]
    fn gorilla_roundtrips_float_columns_bitwise() {
        let floats = [
            0.0,
            -0.0,
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
            1.0,
            1.0,
            1.000_001,
            f64::from_bits(0x7ff0_0000_0000_0002), // Prometheus stale NaN bit pattern
            f64::MAX,
            f64::MIN_POSITIVE,
        ];
        let bytes = super::encode_f64(&floats);
        let decoded = super::decode_f64(&bytes).unwrap();
        assert_eq!(decoded.len(), floats.len());
        for (a, b) in floats.iter().zip(decoded.iter()) {
            assert_eq!(a.to_bits(), b.to_bits(), "gorilla must be bitwise lossless");
        }
    }

    #[test]
    fn gorilla_roundtrips_a_monotonic_timestamp_stream() {
        let ts: Vec<u64> = (0..512).map(|i| 1_704_067_200_000 + i * 15_000).collect();
        let bytes = super::encode_bits(&ts);
        assert_eq!(super::decode_bits(&bytes).unwrap(), ts);
        // XOR of two 41-bit timestamps a fixed step apart still carries ~38
        // meaningful low bits, so Gorilla cannot reach delta-of-delta density;
        // what it must never do is expand past the 8-byte plain form.
        assert!(
            bytes.len() < 4 + ts.len() * 8,
            "gorilla expanded past plain: {} bytes",
            bytes.len()
        );
    }

    #[test]
    fn gorilla_roundtrips_empty_and_single_value_columns() {
        assert_eq!(
            super::decode_bits(&super::encode_bits(&[])).unwrap(),
            Vec::<u64>::new()
        );
        assert_eq!(
            super::decode_bits(&super::encode_bits(&[7])).unwrap(),
            vec![7]
        );
    }

    #[test]
    fn gorilla_refuses_a_truncated_bitstream() {
        let err = super::decode_bits(&[2, 0, 0, 0, 1, 2, 3]).unwrap_err();
        assert!(matches!(err, CodecError::Truncated { .. }), "got {err:?}");
    }
}
