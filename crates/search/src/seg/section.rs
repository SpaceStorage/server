//! Section framing over `spacestorage-codec` (`T033`;
//! `contracts/segment-format-v1.md` §1).
//!
//! There is **no second block format**. A section is a run of `SSB1` blocks
//! whose headers are exactly [`spacestorage_codec::block::BlockHeader`]. The
//! fixed pipeline is `encode → assemble → compress → encrypt → store`; this
//! release has no container key seam wired into the segment writer yet, so the
//! writer stores cleartext blocks under the same header shape and a reader
//! refuses an encrypted block rather than guessing a key.
//!
//! `crc32` is taken over the pre-encryption (compressed) payload, so it is
//! computed by [`BlockHeader::new`] over exactly the bytes stored after the
//! header.

use spacestorage_codec::block::BlockHeader;
use spacestorage_codec::{Codec, CodecError, Encoding};

use crate::seg::error::SegmentError;
use crate::seg::footer::{Cursor, SectionId};
use crate::store::blocking;

/// One entry of the `SELECT`-free section table, as it appears in the footer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SectionEntry {
    pub section_id: u16,
    pub field_id: u16,
    pub codec_id: u16,
    pub encoding_id: u16,
    /// Absolute file offset of the section's first block header.
    pub first_block_off: u64,
    pub block_count: u32,
    /// terms | docs | values | entries (`contracts/segment-format-v1.md` §2).
    pub item_count: u64,
    pub uncompressed_bytes: u64,
}

impl SectionEntry {
    pub fn section(&self) -> Result<SectionId, SegmentError> {
        SectionId::from_id(self.section_id)
    }

    /// The codec this section was stored with.
    pub fn codec(&self) -> Result<Codec, SegmentError> {
        Codec::from_id(self.codec_id).ok_or_else(|| {
            SegmentError::corrupt("SECTION", format!("unknown codec id [{}]", self.codec_id))
        })
    }

    /// The encoding the block headers record.
    pub fn encoding(&self) -> Result<Encoding, SegmentError> {
        Encoding::from_id(self.encoding_id).ok_or_else(|| {
            SegmentError::corrupt(
                "SECTION",
                format!("unknown encoding id [{}]", self.encoding_id),
            )
        })
    }
}

/// A block's physical location.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlockRef {
    pub offset: u64,
    pub total_len: u32,
}

/// A fixed-width `CHUNK_INDEX` entry (`contracts/segment-format-v1.md` §5.9).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChunkEntry {
    pub key: u64,
    pub block_off: u64,
    pub item_count: u32,
}

/// Pack `(section_id, field_id, ordinal)` into one ascending `CHUNK_INDEX` key.
///
/// The contract gives the key a per-section meaning (first doc id, first value
/// index, first-term prefix). The footer has a single `chunk_index_off`, so the
/// table is segment-wide and the section/field live in the high 32 bits: a
/// lookup binary-searches `(section, field)` and then the ordinal, which keeps
/// the entries globally ascending without a second table.
pub fn chunk_key(section_id: u16, field_id: u16, ordinal: u32) -> u64 {
    (u64::from(section_id) << 48) | (u64::from(field_id) << 32) | u64::from(ordinal)
}

/// Encode the `CHUNK_INDEX` payload (§5.9).
pub fn encode_chunk_index(entries: &[ChunkEntry]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + entries.len() * 20);
    out.extend_from_slice(&(entries.len() as u32).to_le_bytes());
    for entry in entries {
        out.extend_from_slice(&entry.key.to_le_bytes());
        out.extend_from_slice(&entry.block_off.to_le_bytes());
        out.extend_from_slice(&entry.item_count.to_le_bytes());
    }
    out
}

/// Parse the `CHUNK_INDEX` payload; a short table is a named refusal.
pub fn parse_chunk_index(payload: &[u8]) -> Result<Vec<ChunkEntry>, SegmentError> {
    let mut cursor = Cursor::new(payload, "CHUNK_INDEX");
    let count = cursor.u32()? as usize;
    let available = cursor.remaining() / 20;
    if count > available {
        return Err(SegmentError::Truncated {
            section: "CHUNK_INDEX".into(),
            need: 4 + count * 20,
            have: payload.len(),
        });
    }
    let mut entries = Vec::with_capacity(count);
    for _ in 0..count {
        entries.push(ChunkEntry {
            key: cursor.u64()?,
            block_off: cursor.u64()?,
            item_count: cursor.u32()?,
        });
    }
    Ok(entries)
}

/// Writes one section's blocks into the growing segment image.
#[derive(Debug)]
pub struct SectionWriter {
    pub section_id: SectionId,
    pub field_id: u16,
    pub encoding: Encoding,
    pub codec: Codec,
    pub level: Option<i32>,
    first_block_off: u64,
    block_count: u32,
    items: u64,
    uncompressed_bytes: u64,
    block_offsets: Vec<u64>,
}

impl SectionWriter {
    pub fn new(
        section_id: SectionId,
        field_id: u16,
        encoding: Encoding,
        codec: Codec,
        level: Option<i32>,
    ) -> Self {
        Self {
            section_id,
            field_id,
            encoding,
            codec,
            level,
            first_block_off: 0,
            block_count: 0,
            items: 0,
            uncompressed_bytes: 0,
            block_offsets: Vec::new(),
        }
    }

    /// Append one logical block payload, returning its absolute file offset.
    pub fn write_block(
        &mut self,
        image: &mut Vec<u8>,
        payload: &[u8],
        item_count: u64,
    ) -> Result<u64, SegmentError> {
        let compressed = blocking::compress_block("compress_block", self.codec, self.level, payload)?;
        let header = BlockHeader::new(
            self.encoding,
            self.codec,
            payload.len() as u32,
            &compressed,
            spacestorage_codec::BlockFlags::NONE,
        );
        let header_bytes = header.assemble();
        let offset = image.len() as u64;
        if self.block_count == 0 {
            self.first_block_off = offset;
        }
        image.extend_from_slice(&header_bytes);
        image.extend_from_slice(&compressed);
        self.block_count += 1;
        self.items += item_count;
        self.uncompressed_bytes += payload.len() as u64;
        self.block_offsets.push(offset);
        Ok(offset)
    }

    pub fn block_offsets(&self) -> &[u64] {
        &self.block_offsets
    }

    pub fn block_count(&self) -> u32 {
        self.block_count
    }

    /// True when nothing was written, in which case no section entry is emitted
    /// (an absent section means the capability is absent — §2.1 rule 9).
    pub fn is_empty(&self) -> bool {
        self.block_count == 0
    }

    /// Finish into a footer section entry.
    pub fn finish(&self) -> Option<SectionEntry> {
        if self.is_empty() {
            return None;
        }
        Some(SectionEntry {
            section_id: self.section_id.id(),
            field_id: self.field_id,
            codec_id: self.codec.id(),
            encoding_id: self.encoding.id(),
            first_block_off: self.first_block_off,
            block_count: self.block_count,
            item_count: self.items,
            uncompressed_bytes: self.uncompressed_bytes,
        })
    }
}

/// Reads one section's blocks out of a segment image (mmap or owned bytes).
#[derive(Debug, Clone)]
pub struct SectionReader<'a> {
    image: &'a [u8],
    entry: SectionEntry,
}

impl<'a> SectionReader<'a> {
    pub fn new(image: &'a [u8], entry: SectionEntry) -> Self {
        Self { image, entry }
    }

    pub fn entry(&self) -> SectionEntry {
        self.entry.clone()
    }

    /// Walk the section's headers (`SSB1` magic/version/CRC on first read) and
    /// return each block's location.
    pub fn block_refs(&self) -> Result<Vec<BlockRef>, SegmentError> {
        let mut refs = Vec::with_capacity(self.entry.block_count as usize);
        let mut offset = self.entry.first_block_off as usize;
        for _ in 0..self.entry.block_count {
            let (header, header_len) = parse_header(self.image, offset)?;
            let total = header_len
                .checked_add(header.payload_len as usize)
                .ok_or_else(|| SegmentError::corrupt("SECTION", "block length overflow"))?;
            if offset + total > self.image.len() {
                return Err(SegmentError::Truncated {
                    section: "SECTION".into(),
                    need: offset + total,
                    have: self.image.len(),
                });
            }
            verify_payload(&header, &self.image[offset + header_len..offset + total])?;
            refs.push(BlockRef {
                offset: offset as u64,
                total_len: total as u32,
            });
            offset += total;
        }
        Ok(refs)
    }

    /// Decode one block at `offset`.
    pub fn read_block(&self, offset: u64) -> Result<Vec<u8>, SegmentError> {
        let offset = offset as usize;
        let (header, header_len) = parse_header(self.image, offset)?;
        let end = offset
            .checked_add(header_len)
            .and_then(|at| at.checked_add(header.payload_len as usize))
            .ok_or_else(|| SegmentError::corrupt("SECTION", "block length overflow"))?;
        if end > self.image.len() {
            return Err(SegmentError::Truncated {
                section: "SECTION".into(),
                need: end,
                have: self.image.len(),
            });
        }
        let stored = &self.image[offset + header_len..end];
        verify_payload(&header, stored)?;
        let codec = header.codec;
        let uncompressed_len = header.uncompressed_len as usize;
        // A body byte that survives the block checksum can still be a mutated
        // `codec`/`uncompressed_len` header field; that is a corrupt segment,
        // not an I/O failure, so it must not surface as `segment_io_failed`.
        let payload = blocking::decompress_block(
            "decompress_block",
            codec,
            stored,
            uncompressed_len,
        )
        .map_err(|error| {
            SegmentError::corrupt("SECTION", format!("block does not decompress: {error}"))
        })?;
        if payload.len() != uncompressed_len {
            return Err(SegmentError::corrupt(
                "SECTION",
                format!(
                    "decoded {} bytes, header declared {}",
                    payload.len(),
                    uncompressed_len
                ),
            ));
        }
        Ok(payload)
    }

    /// Decode every block in order.
    pub fn read_blocks(&self) -> Result<Vec<Vec<u8>>, SegmentError> {
        self.block_refs()?
            .into_iter()
            .map(|block| self.read_block(block.offset))
            .collect()
    }
}

fn parse_header(image: &[u8], offset: usize) -> Result<(BlockHeader, usize), SegmentError> {
    let tail = image.get(offset..).ok_or_else(|| SegmentError::Truncated {
        section: "SECTION".into(),
        need: offset + 1,
        have: image.len(),
    })?;
    BlockHeader::parse(tail).map_err(|error| match error {
        CodecError::UnsupportedFormatVersion { found, .. } => SegmentError::corrupt(
            "SECTION",
            format!("unsupported_block_version: found={found} supported=1"),
        ),
        CodecError::BadMagic { found } => SegmentError::corrupt(
            "SECTION",
            format!("bad block magic: found={found:?}"),
        ),
        CodecError::Truncated { need, have } => SegmentError::Truncated {
            section: "SECTION".into(),
            need,
            have,
        },
        other => SegmentError::corrupt("SECTION", other.to_string()),
    })
}

fn verify_payload(header: &BlockHeader, stored: &[u8]) -> Result<(), SegmentError> {
    if header.is_encrypted() {
        return Err(SegmentError::corrupt(
            "SECTION",
            "block is encrypted; the container key seam (014) is not wired into Increment 1",
        ));
    }
    let computed = spacestorage_codec::block::crc32(stored);
    if computed != header.crc32 {
        return Err(SegmentError::corrupt(
            "SECTION",
            format!(
                "block_checksum_failed: stored={:#010x} computed={computed:#010x}",
                header.crc32
            ),
        ));
    }
    Ok(())
}

/// The `SSB1` header length the writer uses for cleartext blocks.
pub const CLEARTEXT_HEADER_LEN: usize = spacestorage_codec::block::BASE_HEADER_LEN;

#[cfg(test)]
mod tests {
    use super::*;

    fn codec_pipeline(payload: &[u8]) -> (Vec<u8>, SectionEntry) {
        let mut image = Vec::new();
        let mut writer = SectionWriter::new(SectionId::Terms, 1, Encoding::Plain, Codec::Zstd, None);
        writer.write_block(&mut image, payload, 7).unwrap();
        let entry = writer.finish().unwrap();
        (image, entry)
    }

    #[test]
    fn a_block_roundtrips_through_the_codec_header() {
        let payload = b"front coded term block".repeat(4);
        let (image, entry) = codec_pipeline(&payload);
        assert_eq!(&image[..4], b"SSB1");
        assert_eq!(entry.block_count, 1);
        assert_eq!(entry.item_count, 7);
        assert_eq!(entry.uncompressed_bytes, payload.len() as u64);
        let reader = SectionReader::new(&image, entry);
        assert_eq!(reader.read_block(0).unwrap(), payload);
        assert_eq!(reader.block_refs().unwrap().len(), 1);
    }

    #[test]
    fn several_blocks_are_walked_in_order() {
        let mut image = Vec::new();
        let mut writer = SectionWriter::new(SectionId::Postings, 3, Encoding::Delta1, Codec::Lz4, None);
        for index in 0..3u32 {
            let payload = format!("block-{index}").into_bytes();
            writer.write_block(&mut image, &payload, 1).unwrap();
        }
        let entry = writer.finish().unwrap();
        let reader = SectionReader::new(&image, entry);
        let blocks = reader.read_blocks().unwrap();
        assert_eq!(blocks.len(), 3);
        assert_eq!(blocks[2], b"block-2");
    }

    #[test]
    fn a_corrupted_block_payload_is_refused() {
        let (mut image, entry) = codec_pipeline(b"payload");
        // Flip a byte after the 24-byte header, inside the compressed payload.
        let at = CLEARTEXT_HEADER_LEN + 1;
        image[at] ^= 0xff;
        let reader = SectionReader::new(&image, entry);
        let error = reader.read_block(0).unwrap_err();
        assert!(
            error.to_string().contains("block_checksum_failed"),
            "{error}"
        );
    }

    #[test]
    fn a_block_with_a_newer_version_is_refused_by_name() {
        let (mut image, entry) = codec_pipeline(b"payload");
        image[4..6].copy_from_slice(&2u16.to_le_bytes());
        let reader = SectionReader::new(&image, entry);
        let error = reader.read_block(0).unwrap_err();
        assert!(error.to_string().contains("unsupported_block_version"), "{error}");
    }

    #[test]
    fn an_empty_section_emits_no_entry() {
        let writer = SectionWriter::new(SectionId::Terms, 1, Encoding::Plain, Codec::None, None);
        assert!(writer.is_empty());
        assert!(writer.finish().is_none());
    }

    #[test]
    fn the_chunk_index_is_fixed_width_and_ascending() {
        let entries = vec![
            ChunkEntry {
                key: chunk_key(1, 1, 0),
                block_off: 0,
                item_count: 128,
            },
            ChunkEntry {
                key: chunk_key(1, 1, 128),
                block_off: 4096,
                item_count: 128,
            },
        ];
        let payload = encode_chunk_index(&entries);
        assert_eq!(payload.len(), 4 + 2 * 20);
        assert_eq!(parse_chunk_index(&payload).unwrap(), entries);
        assert!(entries[0].key < entries[1].key);
        assert!(chunk_key(1, 1, 0) < chunk_key(2, 0, 0));
        assert!(chunk_key(1, 1, 0) < chunk_key(1, 2, 0));
        assert!(parse_chunk_index(&payload[..10]).is_err());
    }
}
