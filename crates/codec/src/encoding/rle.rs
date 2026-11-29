//! Run-length encoding over the symbol stream (003 `codecs.md` §2).
//!
//! Layout: `count u32 LE`, `runs u32 LE`, then `(run length u32 LE, symbol)`
//! pairs, where the symbol is `i64` LE, one `0`/`1` byte, or a
//! `u32`-length-prefixed blob depending on the column. The decoder sums the run
//! lengths and refuses a total that disagrees with the declared count, and it
//! reads every run before allocating, so a corrupt run cannot amplify memory.

use crate::CodecError;
use crate::encoding::{
    MAX_DECODED_VALUES, put_u32, read_bytes, read_count, read_slice, read_u32, read_u64,
};

/// Encode an `i64` column as `(run length, symbol)` pairs.
pub fn encode_i64(values: &[i64]) -> Vec<u8> {
    let runs = run_lengths(values);
    let mut out = Vec::with_capacity(8 + runs.len() * 12);
    put_u32(&mut out, values.len() as u32);
    put_u32(&mut out, runs.len() as u32);
    for (length, start) in runs {
        put_u32(&mut out, length);
        out.extend_from_slice(&values[start].to_le_bytes());
    }
    out
}

/// Decode an `i64` run-length column.
pub fn decode_i64(bytes: &[u8]) -> Result<Vec<i64>, CodecError> {
    let mut cursor = 0;
    let count = read_count(bytes, &mut cursor)?;
    let mut runs = Vec::new();
    for _ in 0..read_count(bytes, &mut cursor)? {
        let length = read_u32(bytes, &mut cursor)? as usize;
        let symbol = read_u64(bytes, &mut cursor)? as i64;
        runs.push((length, symbol));
    }
    checked_total(&runs, count)?;
    let mut out = Vec::with_capacity(count);
    for (length, symbol) in runs {
        out.extend(std::iter::repeat_n(symbol, length));
    }
    Ok(out)
}

/// Encode a `bool` column as `(run length, symbol byte)` pairs.
pub fn encode_bool(values: &[bool]) -> Vec<u8> {
    let runs = run_lengths(values);
    let mut out = Vec::with_capacity(8 + runs.len() * 5);
    put_u32(&mut out, values.len() as u32);
    put_u32(&mut out, runs.len() as u32);
    for (length, start) in runs {
        put_u32(&mut out, length);
        out.push(u8::from(values[start]));
    }
    out
}

/// Decode a `bool` run-length column; a symbol byte other than `0`/`1` is corrupt.
pub fn decode_bool(bytes: &[u8]) -> Result<Vec<bool>, CodecError> {
    let mut cursor = 0;
    let count = read_count(bytes, &mut cursor)?;
    let mut runs = Vec::new();
    for _ in 0..read_count(bytes, &mut cursor)? {
        let length = read_u32(bytes, &mut cursor)? as usize;
        let symbol = read_slice(bytes, &mut cursor, 1)?[0];
        let symbol = match symbol {
            0 => false,
            1 => true,
            other => {
                return Err(CodecError::corrupt(format!(
                    "rle bool symbol {other} is neither 0 nor 1"
                )));
            }
        };
        runs.push((length, symbol));
    }
    checked_total(&runs, count)?;
    let mut out = Vec::with_capacity(count);
    for (length, symbol) in runs {
        out.extend(std::iter::repeat_n(symbol, length));
    }
    Ok(out)
}

/// Encode a byte-string column as `(run length, symbol blob)` pairs.
pub fn encode_bytes(values: &[Vec<u8>]) -> Vec<u8> {
    let runs = run_lengths(values);
    let mut out = Vec::new();
    put_u32(&mut out, values.len() as u32);
    put_u32(&mut out, runs.len() as u32);
    for (length, start) in runs {
        put_u32(&mut out, length);
        let value = &values[start];
        put_u32(&mut out, value.len() as u32);
        out.extend_from_slice(value);
    }
    out
}

/// Decode a byte-string run-length column.
pub fn decode_bytes(bytes: &[u8]) -> Result<Vec<Vec<u8>>, CodecError> {
    let mut cursor = 0;
    let count = read_count(bytes, &mut cursor)?;
    let mut runs = Vec::new();
    for _ in 0..read_count(bytes, &mut cursor)? {
        let length = read_u32(bytes, &mut cursor)? as usize;
        let symbol = read_bytes(bytes, &mut cursor)?;
        runs.push((length, symbol));
    }
    checked_total(&runs, count)?;
    let mut out = Vec::with_capacity(count);
    for (length, symbol) in runs {
        out.extend(std::iter::repeat_n(symbol, length));
    }
    Ok(out)
}

/// `(run length, index of the first value in the run)` pairs.
fn run_lengths<T: PartialEq>(values: &[T]) -> Vec<(u32, usize)> {
    let mut runs: Vec<(u32, usize)> = Vec::new();
    for (index, value) in values.iter().enumerate() {
        match runs.last_mut() {
            Some((length, start)) if values[*start] == *value => {
                *length = length.saturating_add(1);
            }
            _ => runs.push((1, index)),
        }
    }
    runs
}

/// Validate that the run lengths add up to `count` and return the per-run
/// lengths, so the caller can allocate exactly `count` values.
fn checked_total<T>(runs: &[(usize, T)], count: usize) -> Result<(), CodecError> {
    let mut total = 0usize;
    for (length, _) in runs {
        if *length == 0 {
            return Err(CodecError::corrupt("rle run length of zero"));
        }
        total = total
            .checked_add(*length)
            .ok_or_else(|| CodecError::corrupt("rle run lengths overflow"))?;
    }
    if total != count {
        return Err(CodecError::corrupt(format!(
            "rle runs add up to {total} values but the header declares {count}"
        )));
    }
    debug_assert!(count <= MAX_DECODED_VALUES);
    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::CodecError;

    #[test]
    fn rle_i64_golden_vector() {
        // count, run count, then (run length, symbol) pairs.
        let bytes = super::encode_i64(&[7, 7, 7, 9]);
        assert_eq!(
            bytes,
            vec![
                4, 0, 0, 0, // count
                2, 0, 0, 0, // runs
                3, 0, 0, 0, 7, 0, 0, 0, 0, 0, 0, 0, // 7 x 3
                1, 0, 0, 0, 9, 0, 0, 0, 0, 0, 0, 0, // 9 x 1
            ]
        );
        assert_eq!(super::decode_i64(&bytes).unwrap(), vec![7, 7, 7, 9]);
    }

    #[test]
    fn rle_roundtrips_one_element_and_single_long_run() {
        assert_eq!(
            super::decode_i64(&super::encode_i64(&[42])).unwrap(),
            vec![42]
        );

        let run = vec![1i64; 10_000];
        let bytes = super::encode_i64(&run);
        // A single 10k run must be far smaller than the 80 KiB plain payload.
        assert!(
            bytes.len() < 64,
            "one run expanded to {} bytes",
            bytes.len()
        );
        assert_eq!(super::decode_i64(&bytes).unwrap(), run);
    }

    #[test]
    fn rle_roundtrips_bool_and_string_columns() {
        let bools = [false, false, true, true, true, false];
        assert_eq!(
            super::decode_bool(&super::encode_bool(&bools)).unwrap(),
            bools
        );

        let strings = [
            b"GET".to_vec(),
            b"GET".to_vec(),
            b"GET".to_vec(),
            b"PUT".to_vec(),
            Vec::new(),
        ];
        assert_eq!(
            super::decode_bytes(&super::encode_bytes(&strings)).unwrap(),
            strings.to_vec()
        );
    }

    #[test]
    fn rle_roundtrips_empty_columns() {
        assert_eq!(
            super::decode_i64(&super::encode_i64(&[])).unwrap(),
            Vec::<i64>::new()
        );
    }

    #[test]
    fn rle_refuses_a_run_count_that_does_not_match_the_value_count() {
        // count 4 but the runs only add up to 3.
        let err = super::decode_i64(&[
            4, 0, 0, 0, // count
            1, 0, 0, 0, // runs
            3, 0, 0, 0, 7, 0, 0, 0, 0, 0, 0, 0,
        ])
        .unwrap_err();
        assert!(matches!(err, CodecError::Corrupt { .. }), "got {err:?}");
    }
}
