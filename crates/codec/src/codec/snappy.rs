//! `snappy` — the Snappy block format over `snap`, shared by the codec registry and Prometheus remote write/read.
//!
//! The block format carries its own decoded length, so it needs no external
//! framing; `decompress` additionally checks that length against the `SSB1`
//! header's `uncompressed_len`. Snappy has no compression level.

use crate::CodecError;

/// The largest decoded block [`decompress_block`] will allocate (256 MiB).
pub const MAX_BLOCK_LEN: usize = 256 * 1024 * 1024;

/// Refuse any compression level: Snappy has none.
pub fn ensure_no_level(level: Option<i32>) -> Result<(), CodecError> {
    match level {
        None => Ok(()),
        Some(level) => Err(CodecError::LevelOutOfRange {
            codec: "snappy",
            level,
            min: 0,
            max: 0,
        }),
    }
}

/// Compress one block with the Snappy block format.
pub fn compress(input: &[u8]) -> Vec<u8> {
    // `snap`'s raw encoder only fails on an impossible allocation, which is not a
    // recoverable condition here; encoding a block is otherwise infallible.
    snap::raw::Encoder::new()
        .compress_vec(input)
        .expect("snappy block compression cannot fail for a bounded block")
}

/// Decompress one block and check it against the declared length.
pub fn decompress(input: &[u8], expected_len: usize) -> Result<Vec<u8>, CodecError> {
    let decoded = snap::raw::Decoder::new()
        .decompress_vec(input)
        .map_err(|error| CodecError::CodecFailure {
            codec: "snappy",
            detail: error.to_string(),
        })?;
    if decoded.len() != expected_len {
        return Err(CodecError::LengthMismatch {
            expected: expected_len,
            got: decoded.len(),
        });
    }
    Ok(decoded)
}

/// Decompress one block whose decoded length is carried by the block itself
/// (the Prometheus remote-write/read framing, `021` T091).
///
/// The declared length is checked against [`MAX_BLOCK_LEN`] **before** any
/// allocation, so a small adversarial payload cannot make the decoder reserve
/// gigabytes.
pub fn decompress_block(input: &[u8]) -> Result<Vec<u8>, CodecError> {
    let declared = snap::raw::decompress_len(input).map_err(|error| CodecError::CodecFailure {
        codec: "snappy",
        detail: error.to_string(),
    })?;
    if declared > MAX_BLOCK_LEN {
        return Err(CodecError::Corrupt {
            reason: format!("declared_decoded_len={declared} exceeds_max={MAX_BLOCK_LEN}"),
        });
    }
    decompress(input, declared)
}

#[cfg(test)]
mod tests {
    use crate::CodecError;

    #[test]
    fn a_block_carries_its_own_decoded_length() {
        // `decompress_block` needs no external length: the Prometheus remote
        // write/read framing relies on exactly this property.
        for len in [0usize, 1, 1024, 4096] {
            let payload: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
            let compressed = super::compress(&payload);
            assert_eq!(super::decompress_block(&compressed).unwrap(), payload);
        }
    }

    #[test]
    fn a_block_declaring_an_implausible_length_is_refused_without_allocating() {
        // Snappy's own preamble declares the decoded length as a varint. Claim
        // 300 MiB with a one-byte payload: above the cap, refused before any
        // allocation.
        let declared = 300u64 * 1024 * 1024;
        let mut hostile = Vec::new();
        let mut rest = declared;
        while rest >= 0x80 {
            hostile.push((rest as u8 & 0x7f) | 0x80);
            rest >>= 7;
        }
        hostile.push(rest as u8);
        hostile.push(0x00);
        let error = super::decompress_block(&hostile).unwrap_err();
        assert!(error.to_string().contains("exceeds_max"), "{error}");
    }

    #[test]
    fn snappy_roundtrips_every_size() {
        for len in [0usize, 1, 2, 63, 64, 65, 4096, 1 << 20] {
            let payload: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
            let compressed = super::compress(&payload);
            let decoded = super::decompress(&compressed, len).unwrap();
            assert_eq!(decoded, payload, "snappy round-trip at {len} bytes");
        }
    }

    #[test]
    fn snappy_uses_the_block_format_and_compresses_repetition() {
        let payload = vec![b'a'; 64 * 1024];
        let compressed = super::compress(&payload);
        assert!(
            compressed.len() < payload.len() / 4,
            "snappy did not compress a 64 KiB run: {} bytes",
            compressed.len()
        );
        // The block format carries the decoded length as a varint prefix, so the
        // very first byte is `len << 1` for short inputs. This is what makes the
        // payload decodable without an external length.
        let mut small = snap::raw::Decoder::new();
        let decoded = small.decompress_vec(&compressed).expect("snap decodes it");
        assert_eq!(decoded, payload);
    }

    #[test]
    fn snappy_refuses_a_declared_length_that_disagrees() {
        let compressed = super::compress(b"hello");
        let err = super::decompress(&compressed, 4).unwrap_err();
        assert!(
            matches!(err, CodecError::LengthMismatch { .. }),
            "got {err:?}"
        );
    }

    #[test]
    fn snappy_refuses_a_corrupt_payload() {
        let err = super::decompress(&[0xff, 0xff, 0xff], 3).unwrap_err();
        assert!(
            matches!(err, CodecError::CodecFailure { .. }),
            "got {err:?}"
        );
    }

    #[test]
    fn snappy_refuses_a_level() {
        assert!(super::ensure_no_level(None).is_ok());
        assert!(super::ensure_no_level(Some(1)).is_err());
    }
}
