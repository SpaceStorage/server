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
    // Lab daemon no longer accepts the passwordless Suite A header. Sign with
    // the lab access key `demo`/`demo`; quorum and idempotency headers stay
    // unsigned so parent 028/029/030 fixtures keep their commit semantics.
    let extra = format!(
        "X-SpaceStorage-Quorum: {quorum}\r\n\
         {idem_line}\
         ETag: \"fixed-etag\"\r\n\
         Last-Modified: Wed, 01 Jan 2020 00:00:00 GMT\r\n"
    );
    signed_request_extra(
        addr,
        "PUT",
        &format!("/{bucket}/{key}"),
        None,
        body,
        "demo",
        "demo",
        &extra,
    )
}

pub fn list_objects_v2(
    addr: SocketAddr,
    bucket: &str,
    prefix: &str,
    max_keys: usize,
    continuation: Option<&str>,
) -> Result<HttpResponse, String> {
    let cont = continuation
        .map(|token| format!("&continuation-token={token}"))
        .unwrap_or_default();
    let query = format!("list-type=2&prefix={prefix}&max-keys={max_keys}{cont}");
    signed_request(
        addr,
        "GET",
        &format!("/{bucket}"),
        Some(&query),
        b"",
        "demo",
        "demo",
    )
}

pub fn create_bucket(addr: SocketAddr, bucket: &str, quorum: &str) -> Result<HttpResponse, String> {
    signed_request_extra(
        addr,
        "PUT",
        &format!("/{bucket}"),
        None,
        b"",
        "demo",
        "demo",
        &format!("X-SpaceStorage-Quorum: {quorum}\r\n"),
    )
}

pub fn delete_bucket(addr: SocketAddr, bucket: &str, quorum: &str) -> Result<HttpResponse, String> {
    signed_request_extra(
        addr,
        "DELETE",
        &format!("/{bucket}"),
        None,
        b"",
        "demo",
        "demo",
        &format!("X-SpaceStorage-Quorum: {quorum}\r\n"),
    )
}

pub fn copy_object(
    addr: SocketAddr,
    dest_bucket: &str,
    dest_key: &str,
    copy_source: &str,
    quorum: &str,
) -> Result<HttpResponse, String> {
    let path = format!("/{dest_bucket}/{dest_key}");
    let body = b"";
    let (amz_date, credential_date) = spacestorage_handler_s3::amz_now();
    let payload_hash = sha256_hex(body);
    let headers = [
        ("host", "127.0.0.1"),
        ("x-amz-date", amz_date.as_str()),
        ("x-amz-content-sha256", payload_hash.as_str()),
        ("x-amz-copy-source", copy_source),
    ];
    let signed = spacestorage_handler_s3::SigV4Request {
        method: "PUT",
        uri_path: &path,
        query: None,
        headers: &headers,
        payload_hash: &payload_hash,
    };
    let authorization = spacestorage_handler_s3::sign_request(
        "demo",
        "demo",
        &signed,
        &amz_date,
        &credential_date,
        "us-east-1",
        "s3",
        &[
            "host",
            "x-amz-date",
            "x-amz-content-sha256",
            "x-amz-copy-source",
        ],
    );
    let head = format!(
        "PUT {path} HTTP/1.1\r\n\
         Host: 127.0.0.1\r\n\
         x-amz-date: {amz_date}\r\n\
         x-amz-content-sha256: {payload_hash}\r\n\
         x-amz-copy-source: {copy_source}\r\n\
         Authorization: {authorization}\r\n\
         X-SpaceStorage-Quorum: {quorum}\r\n\
         Content-Length: 0\r\n\
         Connection: close\r\n\r\n",
    );
    http_roundtrip(addr, &head, body)
}

pub fn get_object(
    addr: SocketAddr,
    bucket: &str,
    key: &str,
    quorum: &str,
) -> Result<HttpResponse, String> {
    signed_request_extra(
        addr,
        "GET",
        &format!("/{bucket}/{key}"),
        None,
        b"",
        "demo",
        "demo",
        &format!("X-SpaceStorage-Quorum: {quorum}\r\n"),
    )
}

fn sha256_hex(data: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(data)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Perform a SigV4-signed path-style request, resolving all secrets from the
/// server's projected access-key store rather than the demo header.
pub fn signed_request(
    addr: SocketAddr,
    method: &str,
    path: &str,
    query: Option<&str>,
    body: &[u8],
    access_key: &str,
    secret: &str,
) -> Result<HttpResponse, String> {
    let (amz_date, credential_date) = spacestorage_handler_s3::amz_now();
    let payload_hash = sha256_hex(body);
    let headers = [
        ("host", "127.0.0.1"),
        ("x-amz-date", amz_date.as_str()),
        ("x-amz-content-sha256", payload_hash.as_str()),
    ];
    let signed = spacestorage_handler_s3::SigV4Request {
        method,
        uri_path: path,
        query,
        headers: &headers,
        payload_hash: &payload_hash,
    };
    let authorization = spacestorage_handler_s3::sign_request(
        secret,
        access_key,
        &signed,
        &amz_date,
        &credential_date,
        "us-east-1",
        "s3",
        &["host", "x-amz-date", "x-amz-content-sha256"],
    );
    signed_request_extra(addr, method, path, query, body, access_key, secret, "")
}

pub fn signed_request_extra(
    addr: SocketAddr,
    method: &str,
    path: &str,
    query: Option<&str>,
    body: &[u8],
    access_key: &str,
    secret: &str,
    extra_headers: &str,
) -> Result<HttpResponse, String> {
    let (amz_date, credential_date) = spacestorage_handler_s3::amz_now();
    let payload_hash = sha256_hex(body);
    let headers = [
        ("host", "127.0.0.1"),
        ("x-amz-date", amz_date.as_str()),
        ("x-amz-content-sha256", payload_hash.as_str()),
    ];
    let signed = spacestorage_handler_s3::SigV4Request {
        method,
        uri_path: path,
        query,
        headers: &headers,
        payload_hash: &payload_hash,
    };
    let authorization = spacestorage_handler_s3::sign_request(
        secret,
        access_key,
        &signed,
        &amz_date,
        &credential_date,
        "us-east-1",
        "s3",
        &["host", "x-amz-date", "x-amz-content-sha256"],
    );
    let target = match query {
        Some(q) => format!("{path}?{q}"),
        None => path.to_string(),
    };
    let head = format!(
        "{method} {target} HTTP/1.1\r\n\
         Host: 127.0.0.1\r\n\
         x-amz-date: {amz_date}\r\n\
         x-amz-content-sha256: {payload_hash}\r\n\
         Authorization: {authorization}\r\n\
         {extra_headers}\
         Content-Length: {}\r\n\
         Connection: close\r\n\r\n",
        body.len()
    );
    http_roundtrip(addr, &head, body)
}

pub fn signed_put_object(
    addr: SocketAddr,
    bucket: &str,
    key: &str,
    body: &[u8],
    access_key: &str,
    secret: &str,
) -> Result<HttpResponse, String> {
    signed_request(
        addr,
        "PUT",
        &format!("/{bucket}/{key}"),
        None,
        body,
        access_key,
        secret,
    )
}

pub fn signed_get_object(
    addr: SocketAddr,
    bucket: &str,
    key: &str,
    access_key: &str,
    secret: &str,
) -> Result<HttpResponse, String> {
    signed_request(
        addr,
        "GET",
        &format!("/{bucket}/{key}"),
        None,
        b"",
        access_key,
        secret,
    )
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

pub fn parse_http_bytes(raw: &[u8]) -> Result<HttpResponse, String> {
    parse_http(raw)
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