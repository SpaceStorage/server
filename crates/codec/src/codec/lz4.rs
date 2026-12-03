//! `lz4` — block LZ4 over `lz4_flex` (021 R24).
//!
//! The payload is a `lz4_flex` block with the decoded size prepended as a
//! little-endian `u32`, so a block is self-contained; `decompress` still checks
//! the result against the `SSB1` header's `uncompressed_len`. LZ4 has no
//! compression level.

use crate::CodecError;

/// Refuse any compression level: LZ4 block mode has none.
pub fn ensure_no_level(level: Option<i32>) -> Result<(), CodecError> {
    match level {
        None => Ok(()),
        Some(level) => Err(CodecError::LevelOutOfRange {
            codec: "lz4",
            level,
            min: 0,
            max: 0,
        }),
    }
}

/// Compress one block, prepending the decoded size.
pub fn compress(input: &[u8]) -> Vec<u8> {
    lz4_flex::block::compress_prepend_size(input)
}

/// Compress one block without the size prefix. The Cassandra native protocol
/// carries the uncompressed length itself: as a frame-header field in v5 and as
/// a big-endian `[int]` in v4, so neither side may prepend one.
pub fn compress_block(input: &[u8]) -> Vec<u8> {
    lz4_flex::block::compress(input)
}

/// Decompress one raw block against the known uncompressed length.
pub fn decompress_block(input: &[u8], expected_len: usize) -> Result<Vec<u8>, CodecError> {
    let decoded = lz4_flex::block::decompress(input, expected_len).map_err(|error| {
        CodecError::CodecFailure {
            codec: "lz4",
            detail: error.to_string(),
        }
    })?;
    if decoded.len() != expected_len {
        return Err(CodecError::LengthMismatch {
            expected: expected_len,
            got: decoded.len(),
        });
    }
    Ok(decoded)
}

/// Decompress one block and check it against the declared length.
pub fn decompress(input: &[u8], expected_len: usize) -> Result<Vec<u8>, CodecError> {
    let decoded = lz4_flex::block::decompress_size_prepended(input).map_err(|error| {
        CodecError::CodecFailure {
            codec: "lz4",
            detail: error.to_string(),
        }
    })?;
    if decoded.len() != expected_len {
        return Err(CodecError::LengthMismatch {
            expected: expected_len,
            got: decoded.len(),
        });
    }
    Ok(decoded)
}

#[cfg(test)]
mod tests {
    use crate::CodecError;

    #[test]
    fn lz4_roundtrips_every_size() {
        for len in [0usize, 1, 15, 16, 4096, 100_000] {
            let payload: Vec<u8> = (0..len).map(|i| (i % 97) as u8).collect();
            let compressed = super::compress(&payload);
            let decoded = super::decompress(&compressed, len).unwrap();
            assert_eq!(decoded, payload, "lz4 round-trip at {len} bytes");
        }
    }

    #[test]
    fn lz4_compresses_repetition() {
        let payload = vec![7u8; 32 * 1024];
        let compressed = super::compress(&payload);
        assert!(
            compressed.len() < payload.len() / 4,
            "lz4 did not compress a 32 KiB run: {} bytes",
            compressed.len()
        );
        assert_eq!(
            super::decompress(&compressed, payload.len()).unwrap(),
            payload
        );
    }

    #[test]
    fn lz4_refuses_a_wrong_declared_length() {
        let compressed = super::compress(b"hello world");
        let err = super::decompress(&compressed, 3).unwrap_err();
        assert!(
            matches!(
                err,
                CodecError::LengthMismatch { .. } | CodecError::CodecFailure { .. }
            ),
            "got {err:?}"
        );
    }

    #[test]
    fn lz4_refuses_a_corrupt_payload() {
        let err = super::decompress(&[0x00, 0xff, 0x00], 10).unwrap_err();
        assert!(
            matches!(err, CodecError::CodecFailure { .. }),
            "got {err:?}"
        );
    }

    #[test]
    fn lz4_refuses_a_level() {
        assert!(super::ensure_no_level(None).is_ok());
        assert!(super::ensure_no_level(Some(3)).is_err());
    }
}
