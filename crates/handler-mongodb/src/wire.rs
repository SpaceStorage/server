//! OP_MSG framing (opcode 2013), legacy opcode detection, and refusal
//! documents (`contracts/wire.md`, research R2).
//!
//! Decoding accepts any element name: tolerance is a rule of the command loop,
//! not a parser accident (FR-MDB-006). Only the named refusal lists refuse.

use std::io;

use bson::Document;
use bytes::{Buf, BytesMut};
use tokio::io::{AsyncRead, AsyncReadExt};

/// OP_MSG opcode.
pub const OP_MSG: i32 = 2013;
/// OP_COMPRESSED — refused by name.
pub const OP_COMPRESSED: i32 = 2012;
/// Fixed header length.
pub const HEADER_LEN: usize = 16;
/// Advertised `maxWriteBatchSize` (`contracts/commands.md`).
pub const MAX_WRITE_BATCH_SIZE: usize = 1000;

/// The fixed message header (little-endian).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    pub message_length: i32,
    pub request_id: i32,
    pub response_to: i32,
    pub op_code: i32,
}

impl Header {
    pub fn parse(buf: &[u8; HEADER_LEN]) -> Self {
        Self {
            message_length: i32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]),
            request_id: i32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]),
            response_to: i32::from_le_bytes([buf[8], buf[9], buf[10], buf[11]]),
            op_code: i32::from_le_bytes([buf[12], buf[13], buf[14], buf[15]]),
        }
    }
}

/// Legacy opcodes this protocol recognizes as "MongoDB bytes, wrong shape".
pub fn legacy_opcode_name(op: i32) -> Option<&'static str> {
    Some(match op {
        1 => "OP_REPLY",
        2001 => "OP_UPDATE",
        2002 => "OP_INSERT",
        2004 => "OP_QUERY",
        2005 => "OP_GET_MORE",
        2006 => "OP_DELETE",
        2007 => "OP_KILL_CURSORS",
        OP_COMPRESSED => "OP_COMPRESSED",
        _ => return None,
    })
}

#[derive(Debug, thiserror::Error)]
pub enum FrameError {
    #[error("io: {0}")]
    Io(#[from] io::Error),
    #[error("oversize: declared={declared} max={max}")]
    Oversize { declared: u64, max: u64 },
    #[error("short message: declared={declared} read={read}")]
    Short { declared: usize, read: usize },
    #[error("bson: {0}")]
    Bson(String),
    /// A recognized MongoDB legacy opcode (incl. `OP_COMPRESSED`): the wire
    /// names it in `not_supported:<opcode>` instead of a generic mismatch.
    #[error("refused opcode: {0}")]
    RefusedOpcode(&'static str),
}

/// A decoded OP_MSG request.
#[derive(Debug, Clone)]
pub struct OpMsg {
    pub header: Header,
    pub flags: u32,
    pub body: Document,
    /// Kind-1 document sequences (`documents`, `updates`, `deletes`, …).
    pub sequences: Vec<(String, Vec<Document>)>,
}

impl OpMsg {
    pub fn sequence(&self, name: &str) -> Option<&[Document]> {
        self.sequences
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, docs)| docs.as_slice())
    }

    /// The first element of the body is the command name.
    pub fn command_name(&self) -> Option<&str> {
        self.body.iter().next().map(|(k, _)| k.as_str())
    }

    pub fn command_value(&self) -> Option<&bson::Bson> {
        self.body.iter().next().map(|(_, v)| v)
    }
}

/// Try to peel one complete OP_MSG from a growable buffer. `Ok(None)` when the
/// buffer ends mid-frame so the serve loop can wait for more bytes or idle out.
pub fn try_decode_buffered_op_msg(
    buf: &mut BytesMut,
    max_message: u64,
) -> Result<Option<Result<OpMsg, FrameError>>, FrameError> {
    if buf.len() < HEADER_LEN {
        return Ok(None);
    }
    let header = Header::parse(buf[..HEADER_LEN].try_into().unwrap());
    if let Some(name) = legacy_opcode_name(header.op_code) {
        let declared = header.message_length.max(0) as usize;
        if declared < HEADER_LEN {
            return Ok(Some(Err(FrameError::Short {
                declared,
                read: HEADER_LEN,
            })));
        }
        if declared as u64 > max_message {
            return Ok(Some(Err(FrameError::Oversize {
                declared: declared as u64,
                max: max_message,
            })));
        }
        if buf.len() < declared {
            return Ok(None);
        }
        buf.advance(declared);
        return Ok(Some(Err(FrameError::RefusedOpcode(name))));
    }
    if header.message_length < HEADER_LEN as i32 {
        return Ok(Some(Err(FrameError::Short {
            declared: header.message_length.max(0) as usize,
            read: HEADER_LEN,
        })));
    }
    let declared = header.message_length as usize;
    if declared as u64 > max_message {
        return Ok(Some(Err(FrameError::Oversize {
            declared: declared as u64,
            max: max_message,
        })));
    }
    if buf.len() < declared {
        return Ok(None);
    }
    let body = &buf[HEADER_LEN..declared];
    let decoded = decode_op_msg(header, body);
    buf.advance(declared);
    Ok(Some(decoded))
}

/// Read one message: header + body. `Ok(None)` on a clean EOF before any byte.
pub async fn read_op_msg<R: AsyncRead + Unpin>(
    reader: &mut R,
    max_message: u64,
) -> Result<Option<Result<OpMsg, FrameError>>, FrameError> {
    let mut header_buf = [0u8; HEADER_LEN];
    let mut read = 0usize;
    while read < HEADER_LEN {
        let n = reader.read(&mut header_buf[read..]).await?;
        if n == 0 {
            if read == 0 {
                return Ok(None);
            }
            return Ok(Some(Err(FrameError::Short {
                declared: HEADER_LEN,
                read,
            })));
        }
        read += n;
    }
    let header = Header::parse(&header_buf);
    if let Some(name) = legacy_opcode_name(header.op_code) {
        // FR-MDB-003: a legacy opcode is this protocol's bytes in the wrong
        // shape, and the refusal names the opcode. The connection closes.
        let declared = header.message_length.max(0) as usize;
        if declared > max_message as usize {
            return Ok(Some(Err(FrameError::Oversize {
                declared: declared as u64,
                max: max_message,
            })));
        }
        if declared < HEADER_LEN {
            return Ok(Some(Err(FrameError::Short {
                declared,
                read: HEADER_LEN,
            })));
        }
        // Drain the declared body so the refusal is not interleaved with the
        // next request's bytes, then report by name.
        let mut body = vec![0u8; declared - HEADER_LEN];
        reader.read_exact(&mut body).await?;
        return Ok(Some(Err(FrameError::RefusedOpcode(name))));
    }
    if header.message_length < HEADER_LEN as i32 {
        return Ok(Some(Err(FrameError::Short {
            declared: header.message_length.max(0) as usize,
            read: HEADER_LEN,
        })));
    }
    if header.message_length as u64 > max_message {
        // FR-MDB-100: over-cap message refuses before any section is decoded.
        return Ok(Some(Err(FrameError::Oversize {
            declared: header.message_length as u64,
            max: max_message,
        })));
    }
    let body_len = header.message_length as usize - HEADER_LEN;
    let mut buf = vec![0u8; body_len];
    reader.read_exact(&mut buf).await?;
    Ok(Some(decode_op_msg(header, &buf)))
}

/// Decode one OP_MSG body (everything after the header).
pub fn decode_op_msg(header: Header, buf: &[u8]) -> Result<OpMsg, FrameError> {
    if header.op_code != OP_MSG {
        return Err(FrameError::Bson(format!(
            "not an OP_MSG: opcode {}",
            header.op_code
        )));
    }
    if buf.len() < 4 {
        return Err(FrameError::Short {
            declared: buf.len(),
            read: 4,
        });
    }
    let flags = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]);
    let mut rest = &buf[4..];
    let mut body: Option<Document> = None;
    let mut sequences = Vec::new();
    while !rest.is_empty() {
        let kind = rest[0];
        rest = &rest[1..];
        match kind {
            0 => {
                let doc = read_document(&mut rest)?;
                if body.is_none() {
                    body = Some(doc);
                }
            }
            1 => {
                if rest.len() < 4 {
                    return Err(FrameError::Short {
                        declared: rest.len(),
                        read: 4,
                    });
                }
                let size = i32::from_le_bytes([rest[0], rest[1], rest[2], rest[3]]);
                if size < 5 || size as usize > rest.len() {
                    return Err(FrameError::Bson(format!("bad sequence size {size}")));
                }
                let section = &rest[..size as usize];
                rest = &rest[size as usize..];
                // The section is `int32 size`, then a cstring identifier, then
                // documents until the section ends.
                let Some(nul) = section[4..].iter().position(|b| *b == 0) else {
                    return Err(FrameError::Bson("sequence identifier".into()));
                };
                let identifier =
                    String::from_utf8_lossy(&section[4..4 + nul]).into_owned();
                let mut docs_rest = &section[4 + nul + 1..];
                let mut docs = Vec::new();
                while !docs_rest.is_empty() {
                    let doc = read_document(&mut docs_rest)?;
                    docs.push(doc);
                }
                sequences.push((identifier, docs));
            }
            other => {
                return Err(FrameError::Bson(format!("unknown section kind {other}")));
            }
        }
    }
    let body = body.ok_or_else(|| FrameError::Bson("missing kind-0 body".into()))?;
    Ok(OpMsg {
        header,
        flags,
        body,
        sequences,
    })
}

fn read_document<'a>(rest: &mut &'a [u8]) -> Result<Document, FrameError> {
    if rest.len() < 5 {
        return Err(FrameError::Bson("short document".into()));
    }
    let len = i32::from_le_bytes([rest[0], rest[1], rest[2], rest[3]]);
    if len < 5 || len as usize > rest.len() {
        return Err(FrameError::Bson(format!("bad document length {len}")));
    }
    let (doc_bytes, tail) = rest.split_at(len as usize);
    let doc = Document::from_reader(doc_bytes)
        .map_err(|e| FrameError::Bson(format!("decode: {e}")))?;
    *rest = tail;
    Ok(doc)
}

/// Flags that are refused by name before a command runs.
pub fn refused_flag(flags: u32) -> Option<&'static str> {
    const KNOWN: u32 = 0b1 | 0b10 | (1 << 16);
    if flags & 0b1 != 0 {
        return Some("checksumPresent");
    }
    if flags & 0b10 != 0 {
        return Some("moreToCome");
    }
    if flags & !KNOWN != 0 {
        return Some("flagBits");
    }
    None
}

/// Encode a reply as opcode 2013: header, flags 0, kind-0 body.
pub fn encode_reply(request_id: i32, response_to: i32, body: &Document) -> Vec<u8> {
    let body_bytes = body.to_vec().unwrap_or_else(|_| {
        bson::doc! { "ok": 0.0f64, "errmsg": "encode_failed", "code": 17 }.to_vec()
            .expect("trivial document encodes")
    });
    let len = HEADER_LEN + 4 + 1 + body_bytes.len();
    let mut out = Vec::with_capacity(len);
    out.extend_from_slice(&(len as i32).to_le_bytes());
    out.extend_from_slice(&request_id.to_le_bytes());
    out.extend_from_slice(&response_to.to_le_bytes());
    out.extend_from_slice(&OP_MSG.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.push(0);
    out.extend_from_slice(&body_bytes);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use bson::doc;

    fn kind0(command: Document) -> Vec<u8> {
        let body = command.to_vec().unwrap();
        let mut buf = Vec::new();
        buf.extend_from_slice(&0u32.to_le_bytes());
        buf.push(0);
        buf.extend_from_slice(&body);
        buf
    }

    #[test]
    fn kind0_round_trip() {
        let body = kind0(doc! { "ping": 1, "$db": "admin" });
        let header = Header {
            message_length: (HEADER_LEN + body.len()) as i32,
            request_id: 7,
            response_to: 0,
            op_code: OP_MSG,
        };
        let msg = decode_op_msg(header, &body).unwrap();
        assert_eq!(msg.command_name(), Some("ping"));
        assert_eq!(msg.body.get_str("$db").unwrap(), "admin");
        assert!(msg.sequences.is_empty());
    }

    #[test]
    fn kind1_sequence_round_trip() {
        let body_doc = doc! { "insert": "c", "$db": "d" }.to_vec().unwrap();
        let docs: Vec<Vec<u8>> = vec![
            doc! { "_id": 1 }.to_vec().unwrap(),
            doc! { "_id": 2 }.to_vec().unwrap(),
        ];
        let identifier = b"documents\0";
        let mut section = Vec::new();
        section.extend_from_slice(&0i32.to_le_bytes()); // size placeholder
        section.extend_from_slice(identifier);
        for d in &docs {
            section.extend_from_slice(d);
        }
        let size = section.len() as i32;
        section[..4].copy_from_slice(&size.to_le_bytes());

        let mut buf = Vec::new();
        buf.extend_from_slice(&0u32.to_le_bytes());
        buf.push(0);
        buf.extend_from_slice(&body_doc);
        buf.push(1);
        buf.extend_from_slice(&section);

        let header = Header {
            message_length: (HEADER_LEN + buf.len()) as i32,
            request_id: 1,
            response_to: 0,
            op_code: OP_MSG,
        };
        let msg = decode_op_msg(header, &buf).unwrap();
        assert_eq!(msg.sequence("documents").unwrap().len(), 2);
    }

    #[test]
    fn flags_are_refused_by_name() {
        assert_eq!(refused_flag(0b1), Some("checksumPresent"));
        assert_eq!(refused_flag(0b10), Some("moreToCome"));
        assert_eq!(refused_flag(1 << 4), Some("flagBits"));
        assert_eq!(refused_flag(0), None);
        assert_eq!(refused_flag(1 << 16), None, "exhaustAllowed is ignored");
    }

    #[test]
    fn unknown_element_names_still_decode() {
        let body = kind0(doc! { "find": "c", "totallyUnlisted": 1, "lsid": { "id": 1 } });
        let header = Header {
            message_length: (HEADER_LEN + body.len()) as i32,
            request_id: 1,
            response_to: 0,
            op_code: OP_MSG,
        };
        let msg = decode_op_msg(header, &body).unwrap();
        assert_eq!(msg.body.get_i32("totallyUnlisted").unwrap(), 1);
    }

    #[test]
    fn legacy_opcodes_are_named() {
        assert_eq!(legacy_opcode_name(2004), Some("OP_QUERY"));
        assert_eq!(legacy_opcode_name(2012), Some("OP_COMPRESSED"));
        assert_eq!(legacy_opcode_name(2013), None);
    }

    #[test]
    fn reply_framing_echoes_request_id() {
        let out = encode_reply(9, 11, &doc! { "ok": 1.0f64 });
        let header = Header::parse(out[..16].try_into().unwrap());
        assert_eq!(header.op_code, OP_MSG);
        assert_eq!(header.request_id, 9);
        assert_eq!(header.response_to, 11);
        assert_eq!(header.message_length as usize, out.len());
    }

    /// A body section followed by two sequences keeps the wire order and every
    /// sequence identifier (`026` T099, supplement to the live framing case).
    #[test]
    fn body_and_two_sequences_keep_wire_order() {
        fn sequence(identifier: &str, docs: &[Document]) -> Vec<u8> {
            let mut section = Vec::new();
            section.extend_from_slice(&0i32.to_le_bytes());
            section.extend_from_slice(identifier.as_bytes());
            section.push(0);
            for doc in docs {
                section.extend_from_slice(&doc.to_vec().unwrap());
            }
            let size = section.len() as i32;
            section[..4].copy_from_slice(&size.to_le_bytes());
            section
        }

        let mut buf = Vec::new();
        buf.extend_from_slice(&0u32.to_le_bytes());
        buf.push(0);
        buf.extend_from_slice(
            &doc! { "insert": "c", "$db": "d" }
                .to_vec()
                .unwrap(),
        );
        buf.push(1);
        buf.extend_from_slice(&sequence(
            "documents",
            &[doc! { "_id": 1 }, doc! { "_id": 2 }],
        ));
        buf.push(1);
        buf.extend_from_slice(&sequence("extra", &[doc! { "_id": 3 }]));

        let header = Header {
            message_length: (HEADER_LEN + buf.len()) as i32,
            request_id: 1,
            response_to: 0,
            op_code: OP_MSG,
        };
        let msg = decode_op_msg(header, &buf).unwrap();
        assert_eq!(msg.command_name(), Some("insert"));
        let names: Vec<&str> = msg.sequences.iter().map(|(id, _)| id.as_str()).collect();
        assert_eq!(names, vec!["documents", "extra"]);
        assert_eq!(msg.sequence("documents").unwrap().len(), 2);
        assert_eq!(
            msg.sequence("extra").unwrap()[0].get_i32("_id").unwrap(),
            3
        );
    }

    /// A malformed section is a framing/protocol error, never a truncated body
    /// (`026` T099).
    #[test]
    fn malformed_sections_are_refused() {
        // Kind-1 identifier without its NUL terminator.
        let mut section = Vec::new();
        section.extend_from_slice(&5i32.to_le_bytes());
        section.extend_from_slice(b"abcde"); // no NUL before the end
        let mut buf = Vec::new();
        buf.extend_from_slice(&0u32.to_le_bytes());
        buf.push(0);
        buf.extend_from_slice(&doc! { "insert": "c" }.to_vec().unwrap());
        buf.push(1);
        buf.extend_from_slice(&section);
        let header = Header {
            message_length: (HEADER_LEN + buf.len()) as i32,
            request_id: 1,
            response_to: 0,
            op_code: OP_MSG,
        };
        let err = decode_op_msg(header, &buf).unwrap_err();
        assert!(
            matches!(err, FrameError::Bson(ref message) if message.contains("sequence identifier")),
            "{err:?}"
        );

        // Unknown section kind.
        let mut buf = Vec::new();
        buf.extend_from_slice(&0u32.to_le_bytes());
        buf.push(0);
        buf.extend_from_slice(&doc! { "ping": 1 }.to_vec().unwrap());
        buf.push(2);
        let header = Header {
            message_length: (HEADER_LEN + buf.len()) as i32,
            request_id: 1,
            response_to: 0,
            op_code: OP_MSG,
        };
        let err = decode_op_msg(header, &buf).unwrap_err();
        assert!(
            matches!(err, FrameError::Bson(ref message) if message.contains("unknown section kind 2")),
            "{err:?}"
        );
    }

    #[test]
    fn buffered_op_msg_oversize_refuses_after_header_only() {
        let max_message = 8192u64;
        let declared = 9000i32;
        let mut buf = BytesMut::new();
        buf.extend_from_slice(&declared.to_le_bytes());
        buf.extend_from_slice(&1i32.to_le_bytes());
        buf.extend_from_slice(&0i32.to_le_bytes());
        buf.extend_from_slice(&OP_MSG.to_le_bytes());
        assert_eq!(buf.len(), HEADER_LEN);

        let decoded = try_decode_buffered_op_msg(&mut buf, max_message)
            .unwrap()
            .expect("should not wait for body");
        match decoded {
            Err(FrameError::Oversize { declared: d, max }) => {
                assert_eq!(d, declared as u64);
                assert_eq!(max, max_message);
            }
            other => panic!("expected Oversize, got {other:?}"),
        }
        assert_eq!(buf.len(), HEADER_LEN, "header-only refusal must not consume body");
    }

    #[test]
    fn buffered_legacy_oversize_refuses_after_header_only() {
        let max_message = 8192u64;
        let declared = 9000i32;
        let mut buf = BytesMut::new();
        buf.extend_from_slice(&declared.to_le_bytes());
        buf.extend_from_slice(&1i32.to_le_bytes());
        buf.extend_from_slice(&0i32.to_le_bytes());
        buf.extend_from_slice(&2004i32.to_le_bytes()); // OP_QUERY
        assert_eq!(buf.len(), HEADER_LEN);

        let decoded = try_decode_buffered_op_msg(&mut buf, max_message)
            .unwrap()
            .expect("should not wait for body");
        match decoded {
            Err(FrameError::Oversize { declared: d, max }) => {
                assert_eq!(d, declared as u64);
                assert_eq!(max, max_message);
            }
            other => panic!("expected Oversize, got {other:?}"),
        }
        assert_eq!(buf.len(), HEADER_LEN);
    }
}
