//! Minimal RESP2 codec (avoids redis-protocol resp3 feature coupling).

use bytes::{BufMut, BytesMut};
use thiserror::Error;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RespValue {
    SimpleString(String),
    Error(String),
    Integer(i64),
    BulkString(Option<Vec<u8>>),
    Array(Vec<RespValue>),
    /// RESP2 null array (`*-1`).
    NullArray,
}

/// Native Redis refusal for oversize RESP frames (`031` SC-011).
/// Encoded as `-ERR protocol limit exceeded`.
pub const PROTOCOL_LIMIT_MSG: &str = "ERR protocol limit exceeded";

/// Native Redis oversize refusal (`031` FR-021 / INV-008).
pub const PROTOCOL_LIMIT_EXCEEDED: &str = "ERR protocol limit exceeded";

#[derive(Debug, Error, PartialEq, Eq)]
pub enum RespError {
    #[error("incomplete")]
    Incomplete,
    #[error("protocol: {0}")]
    Protocol(String),
    #[error("protocol limit exceeded")]
    LimitExceeded,
}

pub fn encode(value: &RespValue, out: &mut BytesMut) {
    match value {
        RespValue::SimpleString(s) => {
            out.put_u8(b'+');
            out.put_slice(s.as_bytes());
            out.put_slice(b"\r\n");
        }
        RespValue::Error(s) => {
            out.put_u8(b'-');
            out.put_slice(s.as_bytes());
            out.put_slice(b"\r\n");
        }
        RespValue::Integer(i) => {
            out.put_u8(b':');
            out.put_slice(i.to_string().as_bytes());
            out.put_slice(b"\r\n");
        }
        RespValue::BulkString(None) => {
            out.put_slice(b"$-1\r\n");
        }
        RespValue::BulkString(Some(b)) => {
            out.put_u8(b'$');
            out.put_slice(b.len().to_string().as_bytes());
            out.put_slice(b"\r\n");
            out.put_slice(b);
            out.put_slice(b"\r\n");
        }
        RespValue::Array(items) => {
            out.put_u8(b'*');
            out.put_slice(items.len().to_string().as_bytes());
            out.put_slice(b"\r\n");
            for it in items {
                encode(it, out);
            }
        }
        RespValue::NullArray => {
            out.put_slice(b"*-1\r\n");
        }
    }
}

pub fn try_decode(buf: &mut BytesMut) -> Result<Option<RespValue>, RespError> {
    try_decode_limited(buf, u64::MAX)
}

/// Decode one complete frame, refusing when the frame would exceed `max_frame_bytes`.
pub fn try_decode_limited(
    buf: &mut BytesMut,
    max_frame_bytes: u64,
) -> Result<Option<RespValue>, RespError> {
    if buf.is_empty() {
        return Ok(None);
    }
    if buf.len() as u64 > max_frame_bytes {
        return Err(RespError::Protocol(PROTOCOL_LIMIT_MSG.into()));
    }
    let (val, n) = decode_at(buf, 0, max_frame_bytes)?;
    if n.saturating_sub(0) as u64 > max_frame_bytes {
        return Err(RespError::Protocol(PROTOCOL_LIMIT_MSG.into()));
    }
    let _ = buf.split_to(n);
    Ok(Some(val))
}

fn decode_at(buf: &[u8], start: usize, max_frame_bytes: u64) -> Result<(RespValue, usize), RespError> {
    if start >= buf.len() {
        return Err(RespError::Incomplete);
    }
    match buf[start] {
        b'+' => {
            let (line, end) = read_line(buf, start + 1)?;
            Ok((
                RespValue::SimpleString(String::from_utf8_lossy(line).into_owned()),
                end,
            ))
        }
        b'-' => {
            let (line, end) = read_line(buf, start + 1)?;
            Ok((
                RespValue::Error(String::from_utf8_lossy(line).into_owned()),
                end,
            ))
        }
        b':' => {
            let (line, end) = read_line(buf, start + 1)?;
            let n: i64 = std::str::from_utf8(line)
                .map_err(|_| RespError::Protocol("utf8".into()))?
                .parse()
                .map_err(|_| RespError::Protocol("int".into()))?;
            Ok((RespValue::Integer(n), end))
        }
        b'$' => {
            let (line, end) = read_line(buf, start + 1)?;
            let len: i64 = std::str::from_utf8(line)
                .map_err(|_| RespError::Protocol("utf8".into()))?
                .parse()
                .map_err(|_| RespError::Protocol("bulk len".into()))?;
            if len < 0 {
                return Ok((RespValue::BulkString(None), end));
            }
            let len_usize = len as usize;
            let frame_end = end
                .checked_add(len_usize)
                .and_then(|x| x.checked_add(2))
                .ok_or_else(|| RespError::Protocol(PROTOCOL_LIMIT_MSG.into()))?;
            if len as u64 > max_frame_bytes
                || frame_end.saturating_sub(start) as u64 > max_frame_bytes
            {
                return Err(RespError::Protocol(PROTOCOL_LIMIT_MSG.into()));
            }
            if buf.len() < frame_end {
                return Err(RespError::Incomplete);
            }
            let data = buf[end..end + len_usize].to_vec();
            Ok((RespValue::BulkString(Some(data)), frame_end))
        }
        b'*' => {
            let (line, end) = read_line(buf, start + 1)?;
            let n: i64 = std::str::from_utf8(line)
                .map_err(|_| RespError::Protocol("utf8".into()))?
                .parse()
                .map_err(|_| RespError::Protocol("array len".into()))?;
            if n < 0 {
                return Ok((RespValue::NullArray, end));
            }
            if n as u64 > max_frame_bytes {
                return Err(RespError::Protocol(PROTOCOL_LIMIT_MSG.into()));
            }
            let mut items = Vec::with_capacity((n as usize).min(1024));
            let mut off = end;
            for _ in 0..n {
                let (v, n2) = decode_at(buf, off, max_frame_bytes)?;
                if n2.saturating_sub(start) as u64 > max_frame_bytes {
                    return Err(RespError::Protocol(PROTOCOL_LIMIT_MSG.into()));
                }
                items.push(v);
                off = n2;
            }
            Ok((RespValue::Array(items), off))
        }
        other => Err(RespError::Protocol(format!("bad type {}", other as char))),
    }
}

#[cfg(test)]
mod limit_tests {
    use super::*;
    use bytes::BytesMut;

    #[test]
    fn declared_bulk_over_cap_returns_protocol_limit() {
        let mut buf = BytesMut::from(&b"*1\r\n$10000000\r\n"[..]);
        let err = try_decode_limited(&mut buf, 4096).unwrap_err();
        match err {
            RespError::Protocol(msg) => assert_eq!(msg, PROTOCOL_LIMIT_MSG),
            other => panic!("unexpected err: {other:?}"),
        }
    }

    /// Frame whose encoded size is at `max_frame_bytes` still decodes (`031` T095).
    #[test]
    fn frame_at_cap_succeeds_one_byte_over_refuses() {
        /// Contract default `protocols.redis.max_frame_bytes` (`resource-limits.md`).
        const CAP: u64 = 512 * 1024 * 1024;
        let mut bulk_len = CAP.saturating_sub(32) as usize;
        let mut frame = Vec::new();
        let payload = loop {
            let payload = vec![b'x'; bulk_len];
            frame = format!("*1\r\n${bulk_len}\r\n").into_bytes();
            frame.extend_from_slice(&payload);
            frame.extend_from_slice(b"\r\n");
            if frame.len() as u64 <= CAP || bulk_len == 0 {
                break payload;
            }
            bulk_len -= 1;
        };
        let mut buf = BytesMut::from(&frame[..]);
        let decoded = try_decode_limited(&mut buf, CAP)
            .expect("at-limit frame should decode")
            .expect("complete frame");
        match decoded {
            RespValue::Array(items) => {
                assert_eq!(items.len(), 1);
                match &items[0] {
                    RespValue::BulkString(Some(bytes)) => assert_eq!(bytes.len(), payload.len()),
                    other => panic!("unexpected array elem: {other:?}"),
                }
            }
            other => panic!("unexpected value: {other:?}"),
        }
        assert!(buf.is_empty(), "decoder should consume full frame");

        let over_buf = vec![b'y'; (CAP + 1) as usize];
        let mut over = BytesMut::from(over_buf.as_slice());
        match try_decode_limited(&mut over, CAP) {
            Err(RespError::Protocol(msg)) => assert_eq!(msg, PROTOCOL_LIMIT_MSG),
            other => panic!("expected oversize refusal, got {other:?}"),
        }
    }
}

fn read_line(buf: &[u8], start: usize) -> Result<(&[u8], usize), RespError> {
    let mut i = start;
    while i + 1 < buf.len() {
        if buf[i] == b'\r' && buf[i + 1] == b'\n' {
            return Ok((&buf[start..i], i + 2));
        }
        i += 1;
    }
    Err(RespError::Incomplete)
}
