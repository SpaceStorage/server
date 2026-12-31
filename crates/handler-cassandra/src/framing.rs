//! Native-protocol wire framing.
//!
//! Two framing formats exist:
//!
//! * **v4 and earlier** — the socket carries envelopes directly: a 9-byte
//!   header (`version`, `flags`, `stream`, `opcode`, `length`) followed by the
//!   body. When compression is negotiated the `0x01` header flag marks a body
//!   that is `[int] uncompressed length` followed by an LZ4 block (protocol v4
//!   section 5).
//! * **v5** — envelopes are wrapped in frames: a 3-byte little-endian header
//!   (17-bit payload length, self-contained bit) plus a 3-byte CRC24, the
//!   payload (one or more envelopes, possibly partial), and a 4-byte CRC32
//!   trailer. With LZ4 negotiated the header is 8 bytes (17-bit compressed
//!   length, 17-bit uncompressed length, self-contained bit, CRC24) and the
//!   payload is compressed per frame. `uncompressed length == 0` means the
//!   payload is stored as-is.
//!
//! Checksums match Cassandra's `org.apache.cassandra.utils.Crc`: CRC24 is
//! seeded with `0x875060` and uses polynomial `0x1974F0B` over the header bytes,
//! CRC32 is seeded with `FA 2D 55 CA`, and both are written little-endian.

use bytes::BytesMut;
use spacestorage_codec::{compress_lz4_block, decompress_lz4_block};

use crate::frame::{Frame, FrameError, HEADER_LEN, MAX_BODY_LEN};

/// Maximum payload of a single v5 frame (`2^17 - 1`).
pub const V5_MAX_PAYLOAD: usize = (1 << 17) - 1;

/// Bodies smaller than this are sent uncompressed even when compression is on.
const COMPRESS_THRESHOLD: usize = 64;

const CRC24_INIT: u32 = 0x0087_5060;
const CRC24_POLY: u32 = 0x0197_4F0B;
/// Cassandra seeds every frame CRC32 with these bytes.
const CRC32_SEED: [u8; 4] = [0xFA, 0x2D, 0x55, 0xCA];

/// Compression algorithms negotiated through `STARTUP`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Compression {
    Lz4,
}

impl Compression {
    pub fn parse(name: &str) -> Option<Self> {
        if name.eq_ignore_ascii_case("lz4") {
            Some(Self::Lz4)
        } else {
            None
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Lz4 => "lz4",
        }
    }

    /// Raw LZ4 block: the protocol keeps the uncompressed length out of band.
    fn compress(self, input: &[u8]) -> Vec<u8> {
        match self {
            Self::Lz4 => compress_lz4_block(input),
        }
    }

    fn decompress(self, input: &[u8], expected: usize) -> Result<Vec<u8>, FrameError> {
        match self {
            Self::Lz4 => decompress_lz4_block(input, expected)
                .map_err(|e| FrameError::Protocol(format!("lz4: {e}"))),
        }
    }
}

/// CRC24 as Cassandra computes it: each byte is XORed into the top 8 bits and
/// the register is shifted left, i.e. the message is processed
/// most-significant bit first.
pub fn crc24(bytes: &[u8]) -> u32 {
    let mut crc = CRC24_INIT;
    for &byte in bytes {
        crc ^= (byte as u32) << 16;
        for _ in 0..8 {
            crc <<= 1;
            if crc & 0x0100_0000 != 0 {
                crc ^= CRC24_POLY;
            }
        }
    }
    crc & 0x00FF_FFFF
}

/// CRC32 of the payload, seeded as Cassandra does.
pub fn crc32(payload: &[u8]) -> u32 {
    let mut hasher = crc32fast::Hasher::new();
    hasher.update(&CRC32_SEED);
    hasher.update(payload);
    hasher.finalize()
}

fn put_u24(out: &mut Vec<u8>, value: u32) {
    out.push(value as u8);
    out.push((value >> 8) as u8);
    out.push((value >> 16) as u8);
}

fn read_u24(bytes: &[u8]) -> u32 {
    bytes[0] as u32 | (bytes[1] as u32) << 8 | (bytes[2] as u32) << 16
}

/// Connection-level wire state: which framing format is in use and whether the
/// connection negotiated compression.
#[derive(Debug, Clone)]
pub struct WireCodec {
    major: u8,
    compression: Option<Compression>,
    /// Bytes of an envelope whose body has not fully arrived (v5 frames may end
    /// mid-envelope).
    pending_envelopes: Vec<u8>,
    max_body_len: usize,
}

impl Default for WireCodec {
    fn default() -> Self {
        Self::handshake()
    }
}

impl WireCodec {
    /// Before `STARTUP` the connection uses the unframed v4 layout.
    pub fn handshake() -> Self {
        Self {
            major: 4,
            compression: None,
            pending_envelopes: Vec::new(),
            max_body_len: MAX_BODY_LEN,
        }
    }

    pub fn new(major: u8, compression: Option<Compression>) -> Self {
        Self {
            major,
            compression,
            pending_envelopes: Vec::new(),
            max_body_len: MAX_BODY_LEN,
        }
    }

    pub fn with_max_body_len(mut self, max_body_len: usize) -> Self {
        self.max_body_len = max_body_len.min(MAX_BODY_LEN);
        self
    }

    pub fn major(&self) -> u8 {
        self.major
    }

    pub fn compression(&self) -> Option<Compression> {
        self.compression
    }

    /// Decode every complete frame currently buffered.
    pub fn decode(&mut self, buf: &mut BytesMut) -> Result<Vec<Frame>, FrameError> {
        if self.major >= 5 {
            self.decode_v5(buf)
        } else if self.compression.is_some() {
            self.decode_v4_compressed(buf)
        } else {
            let mut frames = Vec::new();
            while let Some(frame) = try_decode_frame_limited(buf, self.max_body_len)? {
                frames.push(frame);
            }
            Ok(frames)
        }
    }

    /// Wrap one encoded envelope (9-byte header + body) for the wire.
    pub fn encode(&self, envelope: &[u8]) -> Vec<u8> {
        if envelope.len() < HEADER_LEN {
            return envelope.to_vec();
        }
        if self.major >= 5 {
            self.encode_v5(envelope)
        } else if let Some(compression) = self.compression {
            self.encode_v4_compressed(envelope, compression)
        } else {
            envelope.to_vec()
        }
    }

    // -- v4 ----------------------------------------------------------------

    fn encode_v4_compressed(&self, envelope: &[u8], compression: Compression) -> Vec<u8> {
        let body = &envelope[HEADER_LEN..];
        if body.len() < COMPRESS_THRESHOLD {
            return envelope.to_vec();
        }
        let compressed = compression.compress(body);
        if compressed.len() >= body.len() {
            return envelope.to_vec();
        }
        let mut out = Vec::with_capacity(HEADER_LEN + 4 + compressed.len());
        out.extend_from_slice(&envelope[..HEADER_LEN]);
        out[1] |= 0x01; // compression flag
        // The header length counts the compressed body, including the prefix.
        let new_len = (4 + compressed.len()) as u32;
        out[5..9].copy_from_slice(&new_len.to_be_bytes());
        out.extend_from_slice(&(body.len() as i32).to_be_bytes());
        out.extend_from_slice(&compressed);
        out
    }

    fn decode_v4_compressed(&mut self, buf: &mut BytesMut) -> Result<Vec<Frame>, FrameError> {
        let mut frames = Vec::new();
        while let Some(mut frame) = try_decode_frame_limited(buf, self.max_body_len)? {
            if frame.flags & 0x01 != 0 {
                let compression = self.compression.expect("compressed frame without negotiation");
                if frame.body.len() < 4 {
                    return Err(FrameError::Protocol("short compressed body".into()));
                }
                let expected = i32::from_be_bytes([
                    frame.body[0],
                    frame.body[1],
                    frame.body[2],
                    frame.body[3],
                ]);
                if expected < 0 {
                    return Err(FrameError::Protocol("negative uncompressed length".into()));
                }
                // Refuse an oversized declaration before `lz4_flex` allocates:
                // the prefix is attacker-controlled and pre-auth.
                if expected as usize > self.max_body_len {
                    return Err(FrameError::Protocol(format!(
                        "compressed body declares {expected} bytes, over MAX_BODY_LEN"
                    )));
                }
                frame.body = compression.decompress(&frame.body[4..], expected as usize)?;
                frame.flags &= !0x01;
            }
            frames.push(frame);
        }
        Ok(frames)
    }

    // -- v5 ----------------------------------------------------------------

    fn v5_header_len(&self) -> usize {
        if self.compression.is_some() {
            8
        } else {
            6
        }
    }

    fn encode_v5(&self, envelope: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(envelope.len() + 16);
        let chunks: Vec<&[u8]> = envelope.chunks(V5_MAX_PAYLOAD).collect();
        // "Self contained" means the payload holds one or more **whole**
        // envelopes, so the peer may process it immediately. A split envelope
        // therefore clears the bit on every chunk, including the tail — the
        // tail is the end of an envelope, not an envelope in its own right.
        let self_contained = chunks.len() == 1;
        for chunk in chunks.iter().copied() {
            match self.compression {
                Some(compression) => {
                    let compressed = compression.compress(chunk);
                    let (compressed_len, uncompressed_len, payload) = if compressed.len() < chunk.len() {
                        (compressed.len(), chunk.len(), compressed)
                    } else {
                        (chunk.len(), 0usize, chunk.to_vec())
                    };
                    let header5 = compressed_len as u64
                        | (uncompressed_len as u64) << 17
                        | (self_contained as u64) << 34;
                    let header8 = header5 | ((crc24(&header5.to_le_bytes()[..5]) as u64) << 40);
                    out.extend_from_slice(&header8.to_le_bytes());
                    out.extend_from_slice(&payload);
                    out.extend_from_slice(&crc32(&payload).to_le_bytes());
                }
                None => {
                    let header3 = chunk.len() as u32 | (self_contained as u32) << 17;
                    put_u24(&mut out, header3);
                    put_u24(&mut out, crc24(&header3.to_le_bytes()[..3]));
                    out.extend_from_slice(chunk);
                    out.extend_from_slice(&crc32(chunk).to_le_bytes());
                }
            }
        }
        out
    }

    fn decode_v5(&mut self, buf: &mut BytesMut) -> Result<Vec<Frame>, FrameError> {
        let header_len = self.v5_header_len();
        let mut frames = Vec::new();
        loop {
            if buf.len() < header_len {
                break;
            }
            let (payload_len, uncompressed_len) = if self.compression.is_some() {
                let header = u64::from_le_bytes(buf[..8].try_into().expect("8 bytes"));
                let crc = (header >> 40) as u32;
                let expect = crc24(&header.to_le_bytes()[..5]);
                if crc != expect {
                    return Err(FrameError::Protocol(format!(
                        "frame header CRC24 mismatch: read {crc:06x}, computed {expect:06x}"
                    )));
                }
                let compressed_len = (header & 0x1FFFF) as usize;
                let uncompressed_len = ((header >> 17) & 0x1FFFF) as usize;
                (compressed_len, uncompressed_len)
            } else {
                let header3 = read_u24(&buf[..3]);
                let crc = read_u24(&buf[3..6]);
                let expect = crc24(&buf[..3]);
                if crc != expect {
                    return Err(FrameError::Protocol(format!(
                        "frame header CRC24 mismatch: read {crc:06x}, computed {expect:06x}"
                    )));
                }
                ((header3 & 0x1FFFF) as usize, 0)
            };
            if payload_len > V5_MAX_PAYLOAD {
                return Err(FrameError::Protocol("v5 payload over 128KiB".into()));
            }
            let total = header_len + payload_len + 4;
            if buf.len() < total {
                break;
            }
            let frame_bytes = buf.split_to(total);
            let payload_start = header_len;
            let trailer_start = header_len + payload_len;
            let mut payload = frame_bytes[payload_start..trailer_start].to_vec();
            let trailer = u32::from_le_bytes(
                frame_bytes[trailer_start..trailer_start + 4]
                    .try_into()
                    .expect("4 trailer bytes"),
            );
            let computed = crc32(&payload);
            if trailer != computed {
                return Err(FrameError::Protocol(format!(
                    "frame payload CRC32 mismatch: read {trailer:08x}, computed {computed:08x}"
                )));
            }
            if let Some(compression) = self.compression {
                if uncompressed_len > 0 {
                    payload = compression.decompress(&payload, uncompressed_len)?;
                }
            }
            self.pending_envelopes.extend_from_slice(&payload);
            frames.extend(split_envelopes(
                &mut self.pending_envelopes,
                self.max_body_len,
            )?);
        }
        Ok(frames)
    }
}

/// Parse every complete envelope out of a byte stream, keeping any partial one.
fn split_envelopes(bytes: &mut Vec<u8>, max_body_len: usize) -> Result<Vec<Frame>, FrameError> {
    let mut frames = Vec::new();
    let mut offset = 0;
    while bytes.len() >= offset + HEADER_LEN {
        let header = &bytes[offset..offset + HEADER_LEN];
        let body_len =
            u32::from_be_bytes([header[5], header[6], header[7], header[8]]) as usize;
        if body_len > max_body_len.min(MAX_BODY_LEN) {
            return Err(FrameError::Protocol("body too large".into()));
        }
        if bytes.len() < offset + HEADER_LEN + body_len {
            break;
        }
        let body = bytes[offset + HEADER_LEN..offset + HEADER_LEN + body_len].to_vec();
        frames.push(Frame {
            version: header[0],
            flags: header[1],
            stream: i16::from_be_bytes([header[2], header[3]]),
            opcode: header[4],
            body,
        });
        offset += HEADER_LEN + body_len;
    }
    bytes.drain(..offset);
    Ok(frames)
}

fn try_decode_frame(buf: &mut BytesMut) -> Result<Option<Frame>, FrameError> {
    try_decode_frame_limited(buf, MAX_BODY_LEN)
}

fn try_decode_frame_limited(
    buf: &mut BytesMut,
    max_body_len: usize,
) -> Result<Option<Frame>, FrameError> {
    if buf.len() < HEADER_LEN {
        return Ok(None);
    }
    let body_len = u32::from_be_bytes([buf[5], buf[6], buf[7], buf[8]]) as usize;
    if body_len > max_body_len.min(MAX_BODY_LEN) {
        return Err(FrameError::Protocol("body too large".into()));
    }
    let total = HEADER_LEN + body_len;
    if buf.len() < total {
        return Ok(None);
    }
    let frame_bytes = buf.split_to(total);
    Ok(Some(Frame {
        version: frame_bytes[0],
        flags: frame_bytes[1],
        stream: i16::from_be_bytes([frame_bytes[2], frame_bytes[3]]),
        opcode: frame_bytes[4],
        body: frame_bytes[HEADER_LEN..].to_vec(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame::{OP_QUERY, encode_frame, response_version, VERSION_V4, VERSION_V5};

    fn envelope(version: u8, body: &[u8]) -> Vec<u8> {
        encode_frame(response_version(version), 7, OP_QUERY, 0, body)
    }

    #[test]
    fn crc24_is_stable_and_masked() {
        assert_eq!(crc24(&[]), CRC24_INIT & 0xFF_FFFF);
        let a = crc24(&[0x01, 0x00, 0x00]);
        assert_eq!(a, crc24(&[0x01, 0x00, 0x00]));
        assert!(a <= 0xFF_FFFF);
        assert_ne!(a, crc24(&[0x02, 0x00, 0x00]));
    }

    #[test]
    fn v4_roundtrip_uncompressed() {
        let mut codec = WireCodec::new(4, None);
        let env = envelope(VERSION_V4, b"hello");
        let wire = codec.encode(&env);
        assert_eq!(wire, env);
        let mut buf = BytesMut::from(wire.as_slice());
        let frames = codec.decode(&mut buf).unwrap();
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].body, b"hello");
        assert_eq!(frames[0].stream, 7);
        assert!(buf.is_empty());
    }

    #[test]
    fn v4_roundtrip_lz4() {
        let mut codec = WireCodec::new(4, Some(Compression::Lz4));
        let body = vec![b'x'; 4096];
        let env = envelope(VERSION_V4, &body);
        let wire = codec.encode(&env);
        assert!(wire.len() < env.len(), "compression must shrink the frame");
        assert_eq!(wire[1] & 0x01, 0x01);
        // The v4 contract: header length covers the compressed body, followed
        // by a big-endian uncompressed length and a raw LZ4 block.
        assert_eq!(
            u32::from_be_bytes(wire[5..9].try_into().unwrap()) as usize,
            wire.len() - 9
        );
        let declared = i32::from_be_bytes(wire[9..13].try_into().unwrap()) as usize;
        assert_eq!(declared, body.len());
        let raw = spacestorage_codec::decompress_lz4_block(&wire[13..], declared).unwrap();
        assert_eq!(raw, body, "body must be a raw LZ4 block behind the length");
        let mut buf = BytesMut::from(wire.as_slice());
        let frames = codec.decode(&mut buf).unwrap();
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].body, body);
        assert_eq!(frames[0].flags & 0x01, 0);
    }

    #[test]
    fn v5_roundtrip_uncompressed() {
        let mut codec = WireCodec::new(5, None);
        let env = envelope(VERSION_V5, b"v5 payload");
        let wire = codec.encode(&env);
        assert!(wire.len() > env.len(), "frame header and trailer are added");
        let header3 = read_u24(&wire[..3]);
        assert_eq!((header3 & 0x1FFFF) as usize, env.len());
        assert_eq!((header3 >> 17) & 1, 1, "frames we send are self-contained");
        let mut buf = BytesMut::from(wire.as_slice());
        let frames = codec.decode(&mut buf).unwrap();
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].version, response_version(VERSION_V5));
        assert_eq!(frames[0].body, b"v5 payload");
    }

    #[test]
    fn v5_roundtrip_lz4() {
        let mut codec = WireCodec::new(5, Some(Compression::Lz4));
        let body = vec![b'z'; 8192];
        let env = envelope(VERSION_V5, &body);
        let wire = codec.encode(&env);
        assert!(wire.len() < 8192, "lz4 frame must shrink");
        let mut buf = BytesMut::from(wire.as_slice());
        let frames = codec.decode(&mut buf).unwrap();
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].body, body);
    }

    #[test]
    fn v5_splits_large_envelopes_and_reassembles() {
        let mut codec = WireCodec::new(5, None);
        let body = vec![7u8; V5_MAX_PAYLOAD + 1024];
        let env = envelope(VERSION_V5, &body);
        let wire = codec.encode(&env);
        let mut buf = BytesMut::from(wire.as_slice());
        let frames = codec.decode(&mut buf).unwrap();
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].body.len(), body.len());
        assert_eq!(frames[0].body, body);
    }

    /// Walk a v5 wire image and return the self-contained bit of every frame.
    /// The flag lives at bit 17 of the 3-byte header, or at bit 34 of the
    /// 8-byte header when LZ4 is negotiated.
    fn v5_self_contained_bits(wire: &[u8], compressed: bool) -> Vec<bool> {
        let header_len = if compressed { 8 } else { 6 };
        let mut offset = 0;
        let mut bits = Vec::new();
        while offset + header_len <= wire.len() {
            let (payload_len, bit) = if compressed {
                let header = u64::from_le_bytes(
                    wire[offset..offset + 8].try_into().expect("8 header bytes"),
                );
                ((header & 0x1FFFF) as usize, (header >> 34) & 1 == 1)
            } else {
                let header3 = read_u24(&wire[offset..offset + 3]);
                ((header3 & 0x1FFFF) as usize, (header3 >> 17) & 1 == 1)
            };
            bits.push(bit);
            offset += header_len + payload_len + 4;
        }
        assert_eq!(offset, wire.len(), "frames must tile the wire image exactly");
        bits
    }

    #[test]
    fn v5_self_contained_bit_is_clear_on_every_split_frame() {
        // One frame holding whole envelopes: the bit says "process immediately".
        for compressed in [false, true] {
            let codec = WireCodec::new(5, compressed.then_some(Compression::Lz4));
            let body = if compressed {
                vec![b'z'; 4096]
            } else {
                b"small".to_vec()
            };
            let wire = codec.encode(&envelope(VERSION_V5, &body));
            let bits = v5_self_contained_bits(&wire, compressed);
            assert_eq!(bits.len(), 1, "compressed={compressed}");
            assert!(bits[0], "a whole-envelope frame is self-contained");
        }

        // An envelope larger than one frame: **no** frame contains a whole
        // envelope, including the tail, so every bit must be clear. Marking the
        // tail self-contained makes a client hand a truncated envelope to the
        // dispatcher.
        for compressed in [false, true] {
            let mut codec = WireCodec::new(5, compressed.then_some(Compression::Lz4));
            let body = vec![7u8; V5_MAX_PAYLOAD + 1024];
            let env = envelope(VERSION_V5, &body);
            assert!(
                env.len() > V5_MAX_PAYLOAD,
                "the fixture must exceed one frame"
            );
            let wire = codec.encode(&env);
            let bits = v5_self_contained_bits(&wire, compressed);
            assert!(bits.len() >= 2, "compressed={compressed}: {}", bits.len());
            for (index, bit) in bits.iter().enumerate() {
                assert!(
                    !bit,
                    "frame {index} of {} must not claim self-containment (compressed={compressed})",
                    bits.len()
                );
            }

            // Clearing the bit describes the stream truthfully; reassembly is
            // unchanged because the decoder buffers until an envelope parses.
            let mut buf = BytesMut::from(wire.as_slice());
            let frames = codec.decode(&mut buf).unwrap();
            assert_eq!(frames.len(), 1);
            assert_eq!(frames[0].body, body);
        }
    }

    #[test]
    fn v5_byte_flip_fails_crc32() {
        let mut codec = WireCodec::new(5, None);
        let env = envelope(VERSION_V5, b"payload");
        let mut wire = codec.encode(&env);
        let last = wire.len() - 6;
        wire[last] ^= 0xFF;
        let mut buf = BytesMut::from(wire.as_slice());
        let err = codec.decode(&mut buf).unwrap_err();
        assert!(err.to_string().contains("CRC32"), "{err}");
    }

    #[test]
    fn v5_header_flip_fails_crc24() {
        let mut codec = WireCodec::new(5, None);
        let env = envelope(VERSION_V5, b"payload");
        let mut wire = codec.encode(&env);
        wire[0] ^= 0x01;
        let mut buf = BytesMut::from(wire.as_slice());
        let err = codec.decode(&mut buf).unwrap_err();
        assert!(err.to_string().contains("CRC24"), "{err}");
    }

    #[test]
    fn v5_partial_frames_wait_for_more_bytes() {
        let mut codec = WireCodec::new(5, None);
        let env = envelope(VERSION_V5, b"chunked");
        let wire = codec.encode(&env);
        let split = wire.len() / 2;
        let mut buf = BytesMut::from(&wire[..split]);
        assert!(codec.decode(&mut buf).unwrap().is_empty());
        buf.extend_from_slice(&wire[split..]);
        let frames = codec.decode(&mut buf).unwrap();
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].body, b"chunked");
    }

    #[test]
    fn frame_final_partial_envelope_is_buffered_not_executed() {
        // A v5 frame may end mid-envelope, so a short tail is not an error and
        // must never be handed to the dispatcher.
        let env = encode_frame(VERSION_V5, 3, OP_QUERY, 0, b"unfinished");
        let mut bytes = env[..env.len() - 3].to_vec();
        let frames = split_envelopes(&mut bytes, MAX_BODY_LEN).unwrap();
        assert!(frames.is_empty(), "a partial envelope must not be executed");
        assert_eq!(
            bytes.as_slice(),
            &env[..env.len() - 3],
            "the partial envelope stays buffered"
        );

        // A complete envelope ahead of a partial one: only the complete one is
        // returned, the tail is kept for the next frame.
        let complete = encode_frame(VERSION_V5, 1, OP_QUERY, 0, b"done");
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&complete);
        bytes.extend_from_slice(&env[..env.len() - 3]);
        let frames = split_envelopes(&mut bytes, MAX_BODY_LEN).unwrap();
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].body, b"done");
        assert_eq!(
            bytes.as_slice(),
            &env[..env.len() - 3],
            "only the partial tail remains buffered"
        );

        // A declared body above MAX_BODY_LEN is a protocol error, not a wait.
        let mut header = vec![VERSION_V5, 0, 0, 1, OP_QUERY];
        header.extend_from_slice(&((MAX_BODY_LEN as u32) + 1).to_be_bytes());
        let mut bytes = header;
        let err = split_envelopes(&mut bytes, MAX_BODY_LEN).unwrap_err();
        assert!(matches!(err, FrameError::Protocol(_)), "{err:?}");

        // The codec keeps the partial envelope in `pending_envelopes` between
        // decoded frames once a complete frame has delivered a partial payload.
        let mut codec = WireCodec::new(5, None);
        let payload = &env[..env.len() - 3];
        let header3 = payload.len() as u32 | 1 << 17;
        let mut wire = Vec::new();
        put_u24(&mut wire, header3);
        put_u24(&mut wire, crc24(&header3.to_le_bytes()[..3]));
        wire.extend_from_slice(payload);
        wire.extend_from_slice(&crc32(payload).to_le_bytes());
        let mut buf = BytesMut::from(wire.as_slice());
        assert!(codec.decode(&mut buf).unwrap().is_empty());
        assert_eq!(codec.pending_envelopes.as_slice(), payload);
    }

    #[test]
    fn hostile_uncompressed_length_is_refused() {
        // (a) v5: the 17-bit `uncompressed length` is the bound handed to
        // `lz4_flex`, so a block that cannot produce the declared length is
        // refused. The allocation itself is not observable from a test.
        let block = spacestorage_codec::compress_lz4_block(b"tiny");
        let declared = 4096usize;
        assert!(
            spacestorage_codec::decompress_lz4_block(&block, declared).is_err(),
            "a short LZ4 block must not satisfy a larger declared length"
        );
        let header5 = block.len() as u64 | (declared as u64) << 17 | 1 << 34;
        let header8 = header5 | ((crc24(&header5.to_le_bytes()[..5]) as u64) << 40);
        let mut wire = header8.to_le_bytes().to_vec();
        wire.extend_from_slice(&block);
        wire.extend_from_slice(&crc32(&block).to_le_bytes());
        let mut codec = WireCodec::new(5, Some(Compression::Lz4));
        let mut buf = BytesMut::from(wire.as_slice());
        let err = codec.decode(&mut buf).unwrap_err();
        assert!(matches!(err, FrameError::Protocol(_)), "{err:?}");

        // (b) v4 legacy compressed body: the big-endian length prefix is
        // attacker-controlled, so it must be capped before decompression runs
        // (T033a). `MAX_BODY_LEN + 1` is the first rejected value.
        let mut body = ((MAX_BODY_LEN as u32) + 1).to_be_bytes().to_vec();
        body.extend_from_slice(&block);
        let wire = encode_frame(VERSION_V4, 1, OP_QUERY, 0x01, &body);
        let mut codec = WireCodec::new(4, Some(Compression::Lz4));
        let mut buf = BytesMut::from(wire.as_slice());
        let err = codec.decode(&mut buf).unwrap_err();
        assert!(matches!(err, FrameError::Protocol(_)), "{err:?}");
        assert!(
            err.to_string().contains("MAX_BODY_LEN"),
            "the declared length must be rejected before decompression: {err}"
        );
    }

    fn lz4_header(wire: &[u8]) -> (usize, usize) {
        let header = u64::from_le_bytes(wire[..8].try_into().unwrap());
        (
            (header & 0x1FFFF) as usize,
            ((header >> 17) & 0x1FFFF) as usize,
        )
    }

    #[test]
    fn compressed_header_lengths_describe_the_bytes_sent() {
        let codec = WireCodec::new(5, Some(Compression::Lz4));

        // Compressible: the header's compressed length is the payload actually
        // on the wire and the uncompressed length is the original chunk.
        let env = envelope(VERSION_V5, &vec![b'x'; 4096]);
        let wire = codec.encode(&env);
        let (compressed_len, uncompressed_len) = lz4_header(&wire);
        assert_eq!(compressed_len, wire.len() - 8 - 4);
        assert_eq!(uncompressed_len, env.len());

        // Incompressible: stored raw, marked with uncompressed length 0, and
        // the payload is the envelope verbatim.
        let mut body = vec![0u8; 4096];
        let mut state = 0x1234_5678u32;
        for byte in &mut body {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            *byte = state as u8;
        }
        let env = envelope(VERSION_V5, &body);
        let wire = codec.encode(&env);
        let (compressed_len, uncompressed_len) = lz4_header(&wire);
        assert_eq!(uncompressed_len, 0, "incompressible payload must be stored");
        assert_eq!(
            compressed_len,
            env.len(),
            "stored payload is the whole envelope"
        );
        assert_eq!(&wire[8..8 + compressed_len], env.as_slice());
    }

    #[test]
    fn crc32_matches_the_protocol_known_answer() {
        // Vectors derived independently with Python's `zlib.crc32` over the
        // seed bytes followed by the payload; derivation is recorded in
        // `research.md` (T030b).
        assert_eq!(crc32(b""), 0x4477_7ED3);
        assert_eq!(crc32(b"123456789"), 0xE2A2_61A7);
        assert_eq!(crc32(b"payload"), 0xB6AB_ECC9);

        // CRC24 vectors from a second (Python) implementation of Cassandra's
        // polynomial; inputs are v5 3-byte little-endian frame headers.
        assert_eq!(crc24(&[0x05, 0x00, 0x02]), 0x9A_9919);
        assert_eq!(crc24(&[0x01, 0x00, 0x00]), 0x15_876F);
        assert_eq!(crc24(&[0x00, 0x00, 0x00]), 0x7D_E777);
    }

    #[test]
    fn compression_negotiation_parses_names() {
        assert_eq!(Compression::parse("lz4"), Some(Compression::Lz4));
        assert_eq!(Compression::parse("LZ4"), Some(Compression::Lz4));
        assert_eq!(Compression::parse("snappy"), None);
        assert_eq!(Compression::Lz4.name(), "lz4");
    }
}
