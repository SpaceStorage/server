//! Encoding modules (021 T003), plus the little-endian read/write helpers the
//! encodings share.
//!
//! Every format is count-prefixed so a decoder never has to trust an outer
//! length: `u32` LE value count first, then the encoded payload. That keeps the
//! `SSB1` header's `uncompressed_len` a cross-check rather than the primary
//! bound (`003` `contracts/codecs.md` §2).
//!
//! A decodable count is capped at [`MAX_DECODED_VALUES`] so a corrupt or
//! adversarial header cannot ask a decoder to materialise an unbounded column.
//! The cap is a decode-side safety guard only: encoding never refuses a write
//! (`021` FR-040).

pub mod delta;
pub mod delta1;
pub mod dictionary;
pub mod gorilla;
pub mod plain;
pub mod rle;

use crate::CodecError;

/// Upper bound on values a single block may decode to. A block is a bounded
/// unit (`003` `storage-layout.md` §2), so a header claiming more is corrupt
/// rather than a legitimate write.
pub(crate) const MAX_DECODED_VALUES: usize = 1 << 24;

/// Append a `u32` little-endian value.
pub(crate) fn put_u32(out: &mut Vec<u8>, value: u32) {
    out.extend_from_slice(&value.to_le_bytes());
}

/// Append a `u64` little-endian value.
pub(crate) fn put_u64(out: &mut Vec<u8>, value: u64) {
    out.extend_from_slice(&value.to_le_bytes());
}

/// Borrow `len` bytes at `cursor`, advancing it.
pub(crate) fn read_slice<'a>(
    bytes: &'a [u8],
    cursor: &mut usize,
    len: usize,
) -> Result<&'a [u8], CodecError> {
    let end = cursor
        .checked_add(len)
        .ok_or_else(|| CodecError::corrupt("byte offset overflow"))?;
    if end > bytes.len() {
        return Err(CodecError::truncated(end, bytes.len()));
    }
    let slice = &bytes[*cursor..end];
    *cursor = end;
    Ok(slice)
}

/// Read one `u32` little-endian value, advancing `cursor`.
pub(crate) fn read_u32(bytes: &[u8], cursor: &mut usize) -> Result<u32, CodecError> {
    let raw = read_slice(bytes, cursor, 4)?;
    Ok(u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]))
}

/// Read one `u64` little-endian value, advancing `cursor`.
pub(crate) fn read_u64(bytes: &[u8], cursor: &mut usize) -> Result<u64, CodecError> {
    let raw = read_slice(bytes, cursor, 8)?;
    Ok(u64::from_le_bytes([
        raw[0], raw[1], raw[2], raw[3], raw[4], raw[5], raw[6], raw[7],
    ]))
}

/// Read one `i64` little-endian value, advancing `cursor`.
pub(crate) fn read_i64(bytes: &[u8], cursor: &mut usize) -> Result<i64, CodecError> {
    Ok(read_u64(bytes, cursor)? as i64)
}

/// Read a count prefix and refuse a count above the decode guard.
pub(crate) fn read_count(bytes: &[u8], cursor: &mut usize) -> Result<usize, CodecError> {
    let count = read_u32(bytes, cursor)? as usize;
    if count > MAX_DECODED_VALUES {
        return Err(CodecError::corrupt(format!(
            "value count {count} exceeds the {MAX_DECODED_VALUES}-value per-block decode limit"
        )));
    }
    Ok(count)
}

/// Read a `u32`-length-prefixed byte string.
pub(crate) fn read_bytes(bytes: &[u8], cursor: &mut usize) -> Result<Vec<u8>, CodecError> {
    let len = read_u32(bytes, cursor)? as usize;
    Ok(read_slice(bytes, cursor, len)?.to_vec())
}
