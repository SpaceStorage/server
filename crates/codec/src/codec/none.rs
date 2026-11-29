//! `none` — the identity codec (default for `memory` mode; 003 `codecs.md` §3).
//!
//! `none` accepts no compression level at all, so a level is a named refusal
//! rather than a silently ignored argument. Decompression checks the declared
//! `uncompressed_len`, matching every other codec.

use crate::CodecError;

/// Refuse any compression level: `none` has none.
pub fn ensure_no_level(level: Option<i32>) -> Result<(), CodecError> {
    match level {
        None => Ok(()),
        Some(level) => Err(CodecError::LevelOutOfRange {
            codec: "none",
            level,
            min: 0,
            max: 0,
        }),
    }
}

/// The identity transform.
pub fn compress(input: &[u8]) -> Vec<u8> {
    input.to_vec()
}

/// The identity transform.
pub fn decompress(input: &[u8]) -> Vec<u8> {
    input.to_vec()
}

/// Identity, checked against the header's declared length.
pub fn decompress_checked(input: &[u8], expected_len: usize) -> Result<Vec<u8>, CodecError> {
    if input.len() != expected_len {
        return Err(CodecError::LengthMismatch {
            expected: expected_len,
            got: input.len(),
        });
    }
    Ok(input.to_vec())
}

#[cfg(test)]
mod tests {
    #[test]
    fn none_is_the_identity_codec() {
        for payload in [Vec::new(), vec![0u8; 1], vec![0xab; 4096], b"SSB1".to_vec()] {
            let out = super::compress(&payload);
            assert_eq!(out, payload);
            assert_eq!(super::decompress(&payload), payload);
        }
        assert!(super::ensure_no_level(Some(3)).is_err());
        assert!(super::ensure_no_level(None).is_ok());
    }
}
