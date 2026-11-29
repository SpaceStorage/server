//! `SSB1` block header assembly/parse (003 `contracts/storage-layout.md` §2).
//!
//! The fixed 24-byte header is
//! `magic(4) ‖ format_version(2) ‖ encoding_id(2) ‖ codec_id(2) ‖
//! uncompressed_len(4) ‖ payload_len(4) ‖ crc32(4) ‖ flags(2)`, all integers
//! little-endian, followed by the 18-byte encryption block
//! (`algorithm_id(2) ‖ key_version(4) ‖ nonce(12)`) only when the `encrypted`
//! flag is set.
//!
//! `crc32` is taken over the payload **before** encryption (compression already
//! happened), so a wrong key is distinguishable from a corrupt block and the
//! checksum needs no key. Unknown flag bits are preserved and ignored, which
//! keeps a block written by a newer release readable.
//!
//! The pipeline order is fixed, not configurable:
//! `encode(per field/data kind) → assemble → compress(per block) →
//! encrypt(per block, AEAD) → store` (`021` FR-035).

use crate::{Codec, Encoding};
use std::ops::BitOr;

/// Block magic: `SSB1`.
pub const MAGIC: [u8; 4] = *b"SSB1";
/// The one block format version this release reads and writes.
pub const FORMAT_VERSION: u16 = 1;
/// Magic + version + encoding + codec + lengths + checksum + flags.
pub const BASE_HEADER_LEN: usize = 24;
/// `algorithm_id(2) + key_version(4) + nonce(12)`.
pub const ENCRYPTION_HEADER_LEN: usize = 18;

/// Header flag bits. Unknown bits are preserved verbatim and ignored.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct BlockFlags(pub u16);

impl BlockFlags {
    /// No flags set.
    pub const NONE: Self = Self(0);
    /// The payload is AEAD-encrypted and the 18-byte encryption block follows.
    pub const ENCRYPTED: Self = Self(0x0001);
    /// The block's `dictionary` encoding fell back to `plain` on overflow.
    pub const DICTIONARY_FALLBACK: Self = Self(0x0002);
    /// The final block of the file/part.
    pub const LAST_BLOCK: Self = Self(0x0004);
}

impl BitOr for BlockFlags {
    type Output = Self;

    fn bitor(self, rhs: Self) -> Self::Output {
        Self(self.0 | rhs.0)
    }
}

/// The per-block AEAD parameters. The nonce is per block; associated data is
/// [`associated_data`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct EncryptionHeader {
    /// AEAD algorithm id from `crates/crypto`'s registry.
    pub algorithm_id: u16,
    /// Key version the block was sealed with.
    pub key_version: u32,
    /// 96-bit nonce.
    pub nonce: [u8; 12],
}

/// One parsed or to-be-written `SSB1` header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockHeader {
    /// On-disk format version; always [`FORMAT_VERSION`] for new blocks.
    pub format_version: u16,
    /// The encoding used for the block's columns.
    pub encoding: Encoding,
    /// The codec applied after encoding.
    pub codec: Codec,
    /// Length of the encoded (pre-compression) payload.
    pub uncompressed_len: u32,
    /// Length of the payload as stored (post-compression, post-encryption).
    pub payload_len: u32,
    /// CRC32 over the pre-encryption payload.
    pub crc32: u32,
    /// Header flags.
    pub flags: BlockFlags,
    /// AEAD parameters, present exactly when the `encrypted` flag is set.
    pub encryption: Option<EncryptionHeader>,
}

impl BlockHeader {
    /// Build a header for `payload` with the checksum already computed.
    pub fn new(
        encoding: Encoding,
        codec: Codec,
        uncompressed_len: u32,
        payload: &[u8],
        flags: BlockFlags,
    ) -> Self {
        Self {
            format_version: FORMAT_VERSION,
            encoding,
            codec,
            uncompressed_len,
            payload_len: payload.len() as u32,
            crc32: crc32(payload),
            flags,
            encryption: None,
        }
    }

    /// Attach AEAD parameters and set the `encrypted` flag. The checksum is left
    /// over the pre-encryption payload (`021` FR-035).
    pub fn with_encryption(mut self, encryption: EncryptionHeader) -> Self {
        self.flags = self.flags | BlockFlags::ENCRYPTED;
        self.encryption = Some(encryption);
        self
    }

    /// Whether the `encrypted` flag is set.
    pub fn is_encrypted(&self) -> bool {
        self.flags.0 & BlockFlags::ENCRYPTED.0 != 0
    }

    /// Whether the `dictionary` encoding fell back to `plain`.
    pub fn has_dictionary_fallback(&self) -> bool {
        self.flags.0 & BlockFlags::DICTIONARY_FALLBACK.0 != 0
    }

    /// Whether this is the final block of its file/part.
    pub fn is_last_block(&self) -> bool {
        self.flags.0 & BlockFlags::LAST_BLOCK.0 != 0
    }

    /// The on-disk header length, including the encryption block when present.
    pub fn header_len(&self) -> usize {
        BASE_HEADER_LEN
            + if self.encryption.is_some() {
                ENCRYPTION_HEADER_LEN
            } else {
                0
            }
    }

    /// Assemble the on-disk header bytes. The `encrypted` flag is derived from
    /// the presence of [`Self::encryption`] so the bytes are always consistent.
    pub fn assemble(&self) -> Vec<u8> {
        let encrypted = self.encryption.is_some();
        let flags = if encrypted {
            self.flags | BlockFlags::ENCRYPTED
        } else {
            BlockFlags(self.flags.0 & !BlockFlags::ENCRYPTED.0)
        };

        let mut out = Vec::with_capacity(self.header_len());
        out.extend_from_slice(&MAGIC);
        out.extend_from_slice(&self.format_version.to_le_bytes());
        out.extend_from_slice(&self.encoding.id().to_le_bytes());
        out.extend_from_slice(&self.codec.id().to_le_bytes());
        out.extend_from_slice(&self.uncompressed_len.to_le_bytes());
        out.extend_from_slice(&self.payload_len.to_le_bytes());
        out.extend_from_slice(&self.crc32.to_le_bytes());
        out.extend_from_slice(&flags.0.to_le_bytes());
        if let Some(encryption) = &self.encryption {
            out.extend_from_slice(&encryption.algorithm_id.to_le_bytes());
            out.extend_from_slice(&encryption.key_version.to_le_bytes());
            out.extend_from_slice(&encryption.nonce);
        }
        debug_assert_eq!(out.len(), self.header_len());
        out
    }

    /// Parse a header, returning it and the number of header bytes consumed.
    /// The payload follows at that offset.
    pub fn parse(bytes: &[u8]) -> Result<(Self, usize), crate::CodecError> {
        use crate::CodecError;

        let have = bytes.len();
        if have < MAGIC.len() {
            return Err(CodecError::truncated(MAGIC.len(), have));
        }
        let magic: [u8; 4] = [bytes[0], bytes[1], bytes[2], bytes[3]];
        if magic != MAGIC {
            return Err(CodecError::BadMagic { found: magic });
        }
        if have < BASE_HEADER_LEN {
            return Err(CodecError::truncated(BASE_HEADER_LEN, have));
        }

        let word = |at: usize| u16::from_le_bytes([bytes[at], bytes[at + 1]]);
        let dword = |at: usize| {
            u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
        };

        let format_version = word(4);
        if format_version != FORMAT_VERSION {
            return Err(CodecError::UnsupportedFormatVersion {
                found: format_version,
                supported: FORMAT_VERSION,
            });
        }

        let encoding_id = word(6);
        let encoding = Encoding::from_id(encoding_id)
            .ok_or(CodecError::UnknownEncodingId { id: encoding_id })?;
        let codec_id = word(8);
        let codec = Codec::from_id(codec_id).ok_or(CodecError::UnknownCodecId { id: codec_id })?;

        let uncompressed_len = dword(10);
        let payload_len = dword(14);
        let crc32 = dword(18);
        let flags = BlockFlags(word(22));

        let mut header = Self {
            format_version,
            encoding,
            codec,
            uncompressed_len,
            payload_len,
            crc32,
            flags,
            encryption: None,
        };

        if header.is_encrypted() {
            let needed = BASE_HEADER_LEN + ENCRYPTION_HEADER_LEN;
            if have < needed {
                return Err(CodecError::truncated(needed, have));
            }
            let algorithm_id = word(BASE_HEADER_LEN);
            let key_version = dword(BASE_HEADER_LEN + 2);
            let mut nonce = [0u8; 12];
            nonce.copy_from_slice(&bytes[BASE_HEADER_LEN + 6..needed]);
            header.encryption = Some(EncryptionHeader {
                algorithm_id,
                key_version,
                nonce,
            });
        }

        let consumed = header.header_len();
        Ok((header, consumed))
    }
}

/// CRC32 over a block payload (the pre-encryption bytes).
pub fn crc32(payload: &[u8]) -> u32 {
    crc32fast::hash(payload)
}

/// AEAD associated data binding a block to `container_id ‖ file_id ‖
/// block_index`. Both ids are length-prefixed so the encoding is injective, and
/// the index is a `u64` so a block replayed at another offset fails
/// authentication.
pub fn associated_data(container_id: &[u8], file_id: &[u8], block_index: u64) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + container_id.len() + 4 + file_id.len() + 8);
    out.extend_from_slice(&(container_id.len() as u32).to_le_bytes());
    out.extend_from_slice(container_id);
    out.extend_from_slice(&(file_id.len() as u32).to_le_bytes());
    out.extend_from_slice(file_id);
    out.extend_from_slice(&block_index.to_le_bytes());
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::CodecError;

    #[test]
    fn assembles_the_documented_header_layout() {
        let header = BlockHeader::new(
            crate::Encoding::Plain,
            crate::Codec::None,
            3,
            b"abc",
            BlockFlags::NONE,
        );
        assert_eq!(
            header.assemble(),
            vec![
                b'S', b'S', b'B', b'1', // magic
                1, 0, // format_version
                0, 0, // encoding_id (plain)
                0, 0, // codec_id (none)
                3, 0, 0, 0, // uncompressed_len
                3, 0, 0, 0, // payload_len
                0xc2, 0x41, 0x24, 0x35, // crc32("abc")
                0, 0, // flags
            ]
        );
        assert_eq!(header.header_len(), 24);
    }

    #[test]
    fn parse_roundtrips_every_field() {
        let header = BlockHeader::new(
            crate::Encoding::Delta,
            crate::Codec::Zstd,
            1_000_000,
            b"compressed-bytes",
            BlockFlags::LAST_BLOCK | BlockFlags::DICTIONARY_FALLBACK,
        );
        let bytes = header.assemble();
        let (parsed, consumed) = BlockHeader::parse(&bytes).unwrap();
        assert_eq!(consumed, header.header_len());
        assert_eq!(parsed, header);
        assert_eq!(parsed.format_version, FORMAT_VERSION);
        assert_eq!(parsed.encoding, crate::Encoding::Delta);
        assert_eq!(parsed.codec, crate::Codec::Zstd);
        assert_eq!(parsed.uncompressed_len, 1_000_000);
        assert_eq!(parsed.payload_len, b"compressed-bytes".len() as u32);
        assert!(!parsed.is_encrypted());
        assert!(parsed.has_dictionary_fallback());
        assert!(parsed.is_last_block());
    }

    #[test]
    fn encrypted_headers_carry_algorithm_key_version_and_nonce() {
        let header = BlockHeader::new(
            crate::Encoding::Gorilla,
            crate::Codec::Lz4,
            64,
            b"payload",
            BlockFlags::NONE,
        )
        .with_encryption(EncryptionHeader {
            algorithm_id: 2,
            key_version: 7,
            nonce: [9u8; 12],
        });
        let bytes = header.assemble();
        // 24-byte base header + algorithm(2) + key_version(4) + nonce(12).
        assert_eq!(bytes.len(), 24 + 18);
        assert_eq!(header.header_len(), 42);
        let (parsed, consumed) = BlockHeader::parse(&bytes).unwrap();
        assert_eq!(consumed, 42);
        assert!(parsed.is_encrypted());
        let enc = parsed.encryption.as_ref().expect("encryption fields");
        assert_eq!(enc.algorithm_id, 2);
        assert_eq!(enc.key_version, 7);
        assert_eq!(enc.nonce, [9u8; 12]);
        assert_eq!(parsed, header);
    }

    #[test]
    fn crc32_is_taken_over_the_pre_encryption_payload() {
        let payload = b"the plaintext block payload";
        let plain = BlockHeader::new(
            crate::Encoding::Plain,
            crate::Codec::None,
            payload.len() as u32,
            payload,
            BlockFlags::NONE,
        );
        let ciphertext = b"totally different ciphertext";
        let encrypted = plain.clone().with_encryption(EncryptionHeader {
            algorithm_id: 1,
            key_version: 1,
            nonce: [0u8; 12],
        });

        // Compression precedes encryption, so the checksum is over the
        // pre-encryption (compressed) payload and survives encryption unchanged:
        // a wrong key is distinguishable from a corrupt block.
        assert_eq!(plain.crc32, crc32(payload));
        assert_eq!(encrypted.crc32, plain.crc32);
        assert_ne!(encrypted.crc32, crc32(ciphertext));
    }

    #[test]
    fn an_unknown_flag_block_stays_forward_readable() {
        // Bit 15 is not defined by this release: a newer writer may set it, and an
        // older reader must still parse the header and read the block.
        let header = BlockHeader::new(
            crate::Encoding::Plain,
            crate::Codec::Snappy,
            1,
            b"x",
            BlockFlags(0x8000 | BlockFlags::LAST_BLOCK.0),
        );
        let (parsed, _) = BlockHeader::parse(&header.assemble()).unwrap();
        assert_eq!(parsed.flags.0 & 0x8000, 0x8000);
        assert!(parsed.is_last_block());
        assert!(!parsed.is_encrypted());
        assert!(!parsed.has_dictionary_fallback());
    }

    #[test]
    fn parse_refuses_a_bad_magic() {
        let mut bytes = BlockHeader::new(
            crate::Encoding::Plain,
            crate::Codec::None,
            0,
            b"",
            BlockFlags::NONE,
        )
        .assemble();
        bytes[..4].copy_from_slice(b"SSB2");
        let err = BlockHeader::parse(&bytes).unwrap_err();
        assert!(matches!(err, CodecError::BadMagic { .. }), "got {err:?}");
    }

    #[test]
    fn parse_refuses_a_truncated_header() {
        let bytes = BlockHeader::new(
            crate::Encoding::Plain,
            crate::Codec::None,
            0,
            b"",
            BlockFlags::NONE,
        )
        .assemble();
        let err = BlockHeader::parse(&bytes[..20]).unwrap_err();
        assert!(matches!(err, CodecError::Truncated { .. }), "got {err:?}");

        let encrypted = BlockHeader::new(
            crate::Encoding::Plain,
            crate::Codec::None,
            0,
            b"",
            BlockFlags::NONE,
        )
        .with_encryption(EncryptionHeader {
            algorithm_id: 1,
            key_version: 1,
            nonce: [0u8; 12],
        });
        let bytes = encrypted.assemble();
        let err = BlockHeader::parse(&bytes[..30]).unwrap_err();
        assert!(matches!(err, CodecError::Truncated { .. }), "got {err:?}");
    }

    #[test]
    fn parse_refuses_an_unsupported_format_version() {
        let mut bytes = BlockHeader::new(
            crate::Encoding::Plain,
            crate::Codec::None,
            0,
            b"",
            BlockFlags::NONE,
        )
        .assemble();
        bytes[4..6].copy_from_slice(&(FORMAT_VERSION + 1).to_le_bytes());
        let err = BlockHeader::parse(&bytes).unwrap_err();
        assert!(
            matches!(err, CodecError::UnsupportedFormatVersion { .. }),
            "got {err:?}"
        );
    }

    #[test]
    fn parse_refuses_an_unregistered_encoding_or_codec_id() {
        let mut bytes = BlockHeader::new(
            crate::Encoding::Plain,
            crate::Codec::None,
            0,
            b"",
            BlockFlags::NONE,
        )
        .assemble();
        bytes[6..8].copy_from_slice(&999u16.to_le_bytes());
        assert!(matches!(
            BlockHeader::parse(&bytes).unwrap_err(),
            CodecError::UnknownEncodingId { id: 999 }
        ));

        let mut bytes = BlockHeader::new(
            crate::Encoding::Plain,
            crate::Codec::None,
            0,
            b"",
            BlockFlags::NONE,
        )
        .assemble();
        bytes[8..10].copy_from_slice(&999u16.to_le_bytes());
        assert!(matches!(
            BlockHeader::parse(&bytes).unwrap_err(),
            CodecError::UnknownCodecId { id: 999 }
        ));
    }

    #[test]
    fn associated_data_binds_container_file_and_block_index() {
        let base = associated_data(b"container-1", b"file-9", 3);
        // The exact documented shape: container_id ‖ file_id ‖ block_index.
        let mut expected = Vec::new();
        expected.extend_from_slice(&(11u32).to_le_bytes());
        expected.extend_from_slice(b"container-1");
        expected.extend_from_slice(&(6u32).to_le_bytes());
        expected.extend_from_slice(b"file-9");
        expected.extend_from_slice(&3u64.to_le_bytes());
        assert_eq!(base, expected);

        // A block replayed into another container, another file, or another
        // offset gets different associated data, so AEAD authentication fails.
        assert_ne!(base, associated_data(b"container-2", b"file-9", 3));
        assert_ne!(base, associated_data(b"container-1", b"file-8", 3));
        assert_ne!(base, associated_data(b"container-1", b"file-9", 4));

        // Length-prefixing makes the encoding injective for adversarial splits.
        assert_ne!(
            associated_data(b"ab", b"c", 0),
            associated_data(b"a", b"bc", 0)
        );
    }
}
