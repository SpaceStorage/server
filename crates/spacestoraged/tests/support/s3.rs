//! Minimal path-style S3 HTTP client for the 030 operational matrix.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::{Duration, Instant};

pub struct HttpResponse {
    pub status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl HttpResponse {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    pub fn body(&self) -> &[u8] {
        &self.body
    }
}

pub fn put_object(
    addr: SocketAddr,
    bucket: &str,
    key: &str,
    body: &[u8],
    quorum: &str,
) -> Result<HttpResponse, String> {
    put_object_with_idempotency(addr, bucket, key, body, quorum, None)
}

pub fn put_object_with_idempotency(
    addr: SocketAddr,
    bucket: &str,
    key: &str,
    body: &[u8],
    quorum: &str,
    idempotency: Option<&str>,
) -> Result<HttpResponse, String> {
    let idem_line = idempotency
        .map(|token| format!("X-SpaceStorage-Idempotency-Key: {token}\r\n"))
        .unwrap_or_default();
    // Fixed object meta so idempotent replays compare identical encoded bytes.
    let head = format!(
        "PUT /{bucket}/{key} HTTP/1.1\r\n\
         Host: 127.0.0.1\r\n\
         x-spacestorage-demo-auth: demo\r\n\
         X-SpaceStorage-Quorum: {quorum}\r\n\
         {idem_line}\
         ETag: \"fixed-etag\"\r\n\
         Last-Modified: Wed, 01 Jan 2020 00:00:00 GMT\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\r\n",
        body.len()
    );
    http_roundtrip(addr, &head, body)
}

pub fn get_object(
    addr: SocketAddr,
    bucket: &str,
    key: &str,
    quorum: &str,
) -> Result<HttpResponse, String> {
    let head = format!(
        "GET /{bucket}/{key} HTTP/1.1\r\n\
         Host: 127.0.0.1\r\n\
         x-spacestorage-demo-auth: demo\r\n\
         X-SpaceStorage-Quorum: {quorum}\r\n\
         Connection: close\r\n\r\n"
    );
    http_roundtrip(addr, &head, b"")
}

pub fn http_roundtrip(addr: SocketAddr, head: &str, body: &[u8]) -> Result<HttpResponse, String> {
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(5))
        .map_err(|e| format!("connect {addr}: {e}"))?;
    stream
        .set_read_timeout(Some(Duration::from_secs(120)))
        .map_err(|e| e.to_string())?;
    stream
        .set_write_timeout(Some(Duration::from_secs(30)))
        .map_err(|e| e.to_string())?;
    stream
        .write_all(head.as_bytes())
        .map_err(|e| format!("write: {e}"))?;
    if !body.is_empty() {
        stream
            .write_all(body)
            .map_err(|e| format!("write body: {e}"))?;
    }
    let raw = read_http_response(stream)?;
    parse_http(&raw)
}

/// Read a complete HTTP response. Stops after `Content-Length` bytes when
/// present (WebDAV keeps connections alive and does not send `Connection:
/// close`).
fn read_http_response(mut stream: TcpStream) -> Result<Vec<u8>, String> {
    let deadline = Instant::now() + Duration::from_secs(120);
    let mut raw = Vec::new();

    let mut read_some = |stream: &mut TcpStream, raw: &mut Vec<u8>, deadline: Instant| -> Result<(), String> {
        let mut buf = [0u8; 8192];
        loop {
            if Instant::now() > deadline {
                return Err("read: deadline exceeded waiting for HTTP response".into());
            }
            match stream.read(&mut buf) {
                Ok(0) => return Ok(()),
                Ok(n) => {
                    raw.extend_from_slice(&buf[..n]);
                    return Ok(());
                }
                Err(e)
                    if e.kind() == std::io::ErrorKind::WouldBlock
                        || e.kind() == std::io::ErrorKind::TimedOut =>
                {
                    std::thread::sleep(Duration::from_millis(50));
                    continue;
                }
                Err(e) => return Err(format!("read: {e}")),
            }
        }
    };

    while !raw.windows(4).any(|w| w == b"\r\n\r\n") {
        if raw.len() > 256 * 1024 {
            return Err("read: response headers too large".into());
        }
        read_some(&mut stream, &mut raw, deadline)?;
        if raw.is_empty() {
            return Err("read: connection closed before headers".into());
        }
    }

    let header_end = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|i| i + 4)
        .unwrap();
    let header_text = String::from_utf8_lossy(&raw[..header_end]);
    let mut content_length: Option<usize> = None;
    let mut connection_close = false;
    for line in header_text.split("\r\n").skip(1) {
        if let Some((name, value)) = line.split_once(':') {
            if name.trim().eq_ignore_ascii_case("content-length") {
                content_length = value.trim().parse().ok();
            }
            if name.trim().eq_ignore_ascii_case("connection")
                && value.trim().eq_ignore_ascii_case("close")
            {
                connection_close = true;
            }
        }
    }

    if let Some(len) = content_length {
        while raw.len() < header_end + len {
            read_some(&mut stream, &mut raw, deadline)?;
        }
        raw.truncate(header_end + len);
        return Ok(raw);
    }

    if connection_close {
        loop {
            let before = raw.len();
            read_some(&mut stream, &mut raw, deadline)?;
            if raw.len() == before {
                break;
            }
        }
    }
    Ok(raw)
}

fn parse_http(raw: &[u8]) -> Result<HttpResponse, String> {
    let text = String::from_utf8_lossy(raw);
    let mut lines = text.split("\r\n");
    let status_line = lines.next().ok_or("empty response")?;
    let status = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| format!("bad status line: {status_line}"))?;
    let mut headers = Vec::new();
    for line in lines.by_ref() {
        if line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            headers.push((name.trim().to_string(), value.trim().to_string()));
        }
    }
    let header_len = text.find("\r\n\r\n").map(|i| i + 4).unwrap_or(raw.len());
    let body = raw[header_len.min(raw.len())..].to_vec();
    Ok(HttpResponse {
        status,
        headers,
        body,
    })
}

/// Decode the object body bytes from the `S3O1` meta envelope.
pub fn decode_object_body(stored: &[u8]) -> Vec<u8> {
    const MAGIC: &[u8] = b"S3O1";
    if stored.len() < 16 || &stored[..4] != MAGIC {
        return stored.to_vec();
    }
    let header_len = u32::from_le_bytes(stored[12..16].try_into().unwrap()) as usize;
    if stored.len() >= 16 + header_len {
        stored[16 + header_len..].to_vec()
    } else {
        stored.to_vec()
    }
}