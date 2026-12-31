//! Minimal WebDAV HTTP client for the 030 operational matrix.

use super::s3::{http_roundtrip, HttpResponse};

use std::net::SocketAddr;

pub use super::s3::HttpResponse as WebDavResponse;

pub fn put_resource(
    addr: SocketAddr,
    path: &str,
    body: &[u8],
    quorum: &str,
) -> Result<HttpResponse, String> {
    put_resource_with_idempotency(addr, path, body, quorum, None)
}

pub fn put_resource_with_idempotency(
    addr: SocketAddr,
    path: &str,
    body: &[u8],
    quorum: &str,
    idempotency: Option<&str>,
) -> Result<HttpResponse, String> {
    let idem_line = idempotency
        .map(|token| format!("X-SpaceStorage-Idempotency-Key: {token}\r\n"))
        .unwrap_or_default();
    let path = path.trim_start_matches('/');
    let head = format!(
        "PUT /{path} HTTP/1.1\r\n\
         Host: 127.0.0.1\r\n\
         Authorization: Basic ZGVtbzpkZW1v\r\n\
         X-SpaceStorage-Quorum: {quorum}\r\n\
         {idem_line}\
         Content-Length: {}\r\n\
         Connection: close\r\n\r\n",
        body.len()
    );
    http_roundtrip(addr, &head, body)
}

fn basic_token(user: &str, password: &str) -> String {
    const TABLE: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let raw = format!("{user}:{password}");
    let bytes = raw.as_bytes();
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 63) as usize] as char);
        out.push(TABLE[((triple >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((triple >> 6) & 63) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(triple & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

pub fn basic_put_provisioned(
    addr: SocketAddr,
    user: &str,
    password: &str,
    path: &str,
    body: &[u8],
) -> Result<HttpResponse, String> {
    let token = basic_token(user, password);
    let path = path.trim_start_matches('/');
    let head = format!(
        "PUT /{path} HTTP/1.1\r\n\
         Host: 127.0.0.1\r\n\
         Authorization: Basic {token}\r\n\
         X-SpaceStorage-Quorum: ONE\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\r\n",
        body.len()
    );
    http_roundtrip(addr, &head, body)
}

pub fn basic_get_provisioned(
    addr: SocketAddr,
    user: &str,
    password: &str,
    path: &str,
) -> Result<HttpResponse, String> {
    let token = basic_token(user, password);
    let path = path.trim_start_matches('/');
    let head = format!(
        "GET /{path} HTTP/1.1\r\n\
         Host: 127.0.0.1\r\n\
         Authorization: Basic {token}\r\n\
         Connection: close\r\n\r\n"
    );
    http_roundtrip(addr, &head, b"")
}

pub fn get_resource(addr: SocketAddr, path: &str, quorum: &str) -> Result<HttpResponse, String> {
    let path = path.trim_start_matches('/');
    let head = format!(
        "GET /{path} HTTP/1.1\r\n\
         Host: 127.0.0.1\r\n\
         Authorization: Basic ZGVtbzpkZW1v\r\n\
         X-SpaceStorage-Quorum: {quorum}\r\n\
         Connection: close\r\n\r\n"
    );
    http_roundtrip(addr, &head, b"")
}

pub use super::s3::decode_object_body;