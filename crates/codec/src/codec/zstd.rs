//! `zstd` — pure-Rust zstd frames over `structured-zstd`, levels 1..=11, default 3 (021 R24).
//!
//! Both directions are plain RFC 8878 frames: `structured-zstd` encodes them and
//! the crate's own `FrameDecoder` reads them, with `ruzstd` as the independent
//! cross-check in the tests. The level is validated here as well as in the
//! registry so the refusal names the codec and the accepted range even when a
//! caller reaches this module directly.

use crate::CodecError;
use crate::{ZSTD_DEFAULT_LEVEL, ZSTD_MAX_LEVEL, ZSTD_MIN_LEVEL};
use structured_zstd::decoding::FrameDecoder;
use structured_zstd::encoding::{CompressionLevel, compress_slice_to_vec};

/// Compress one block into a self-contained zstd frame.
pub fn compress(input: &[u8], level: i32) -> Result<Vec<u8>, CodecError> {
    if !(ZSTD_MIN_LEVEL..=ZSTD_MAX_LEVEL).contains(&level) {
        return Err(CodecError::LevelOutOfRange {
            codec: "zstd",
            level,
            min: ZSTD_MIN_LEVEL,
            max: ZSTD_MAX_LEVEL,
        });
    }
    Ok(compress_slice_to_vec(
        input,
        CompressionLevel::from_level(level),
    ))
}

/// Decompress one frame and check it against the declared length.
pub fn decompress(input: &[u8], expected_len: usize) -> Result<Vec<u8>, CodecError> {
    let mut decoded = vec![0u8; expected_len];
    let mut decoder = FrameDecoder::new();
    let written =
        decoder
            .decode_all(input, &mut decoded)
            .map_err(|error| CodecError::CodecFailure {
                codec: "zstd",
                detail: error.to_string(),
            })?;
    if written != expected_len {
        return Err(CodecError::LengthMismatch {
            expected: expected_len,
            got: written,
        });
    }
    Ok(decoded)
}

/// The default level as a validated value.
pub fn default_level() -> i32 {
    ZSTD_DEFAULT_LEVEL
}

#[cfg(test)]
mod tests {
    use crate::CodecError;
    use std::io::Read;

    fn payload() -> Vec<u8> {
        // Compressible but not trivial: a repeating series-shaped record.
        let mut out = Vec::new();
        for i in 0..4096u64 {
            out.extend_from_slice(&(1_704_067_200_000u64 + i * 15_000).to_le_bytes());
            out.extend_from_slice(&(i as f64 * 1.5).to_le_bytes());
            out.extend_from_slice(b"host-01");
        }
        out
    }

    #[test]
    fn zstd_roundtrips_at_every_declared_level() {
        let data = payload();
        for level in 1..=11 {
            let compressed = super::compress(&data, level)
                .unwrap_or_else(|e| panic!("level {level} must be accepted: {e}"));
            assert!(!compressed.is_empty(), "level {level}");
            let decoded = super::decompress(&compressed, data.len()).unwrap();
            assert_eq!(decoded, data, "zstd round-trip at level {level}");
        }
        // The default level is 3 and must be a member of the accepted range.
        let compressed = super::compress(&data, crate::ZSTD_DEFAULT_LEVEL).unwrap();
        assert_eq!(super::decompress(&compressed, data.len()).unwrap(), data);
        assert_eq!(super::default_level(), crate::ZSTD_DEFAULT_LEVEL);
    }

    #[test]
    fn zstd_refuses_a_level_out_of_range_naming_the_level() {
        let data = payload();
        for level in [0, -1, 12, 22] {
            let err = super::compress(&data, level).unwrap_err();
            match &err {
                CodecError::LevelOutOfRange {
                    codec,
                    level: named,
                    min,
                    max,
                } => {
                    assert_eq!(*codec, "zstd");
                    assert_eq!(*named, level);
                    assert_eq!((*min, *max), (crate::ZSTD_MIN_LEVEL, crate::ZSTD_MAX_LEVEL));
                }
                other => panic!("expected LevelOutOfRange for {level}, got {other:?}"),
            }
            assert!(err.to_string().contains(&level.to_string()));
        }
    }

    #[test]
    fn zstd_frames_cross_decode_with_ruzstd_in_both_directions() {
        let data = payload();

        // structured-zstd encodes -> the independent decoder reads it.
        let ours = super::compress(&data, 3).unwrap();
        let mut decoder = ruzstd::decoding::StreamingDecoder::new(&ours[..])
            .expect("ruzstd accepts the structured-zstd frame header");
        let mut from_ours = Vec::new();
        decoder
            .read_to_end(&mut from_ours)
            .expect("ruzstd decodes our frame");
        assert_eq!(from_ours, data, "structured-zstd -> ruzstd");

        // ruzstd encodes -> the shared codec reads it.
        let theirs = ruzstd::encoding::compress_to_vec(
            &data[..],
            ruzstd::encoding::CompressionLevel::Fastest,
        );
        let back = super::decompress(&theirs, data.len()).expect("we decode the ruzstd frame");
        assert_eq!(back, data, "ruzstd -> structured-zstd");
    }

    #[test]
    fn zstd_roundtrips_empty_input() {
        let compressed = super::compress(&[], 3).unwrap();
        assert_eq!(super::decompress(&compressed, 0).unwrap(), Vec::<u8>::new());
    }

    #[test]
    fn zstd_refuses_truncated_frames() {
        let mut compressed = super::compress(&payload(), 3).unwrap();
        compressed.truncate(compressed.len() / 2);
        let err = super::decompress(&compressed, payload().len()).unwrap_err();
        assert!(
            matches!(err, CodecError::CodecFailure { .. }),
            "got {err:?}"
        );
    }
}
