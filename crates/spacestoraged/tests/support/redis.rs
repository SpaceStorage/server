//! Minimal RESP client for multi-process Redis SET/GET checks.

use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

pub fn set(addr: SocketAddr, key: &str, value: &str) -> Result<(), String> {
    with_auth(addr, |stream| {
        let reply = roundtrip(stream, &["SET", key, value])?;
        if reply == "OK" {
            Ok(())
        } else if reply.starts_with("ERR") || reply.starts_with("NOAUTH") {
            Err(reply)
        } else {
            Err(format!("SET unexpected reply: {reply}"))
        }
    })
}

pub fn get(addr: SocketAddr, key: &str) -> Result<Option<String>, String> {
    get_with_consistency(addr, key, "one")
}

/// Persistent GET at `one` (product default) or `quorum`.
pub fn get_with_consistency(
    addr: SocketAddr,
    key: &str,
    consistency: &str,
) -> Result<Option<String>, String> {
    with_auth(addr, |stream| {
        let cfg = roundtrip(stream, &["CONFIG", "SET", "read_quorum", consistency])?;
        if cfg != "OK" {
            return Err(format!("CONFIG SET read_quorum failed: {cfg}"));
        }
        let reply = roundtrip(stream, &["GET", key])?;
        if reply == "$-1" || reply == "(nil)" {
            return Ok(None);
        }
        if reply.starts_with("ERR") || reply.starts_with("NOAUTH") {
            return Err(reply);
        }
        Ok(Some(reply))
    })
}

fn with_auth<T>(
    addr: SocketAddr,
    body: impl FnOnce(&mut TcpStream) -> Result<T, String>,
) -> Result<T, String> {
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(5))
        .map_err(|e| format!("redis connect {addr}: {e}"))?;
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .ok();
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .ok();
    // Product default Redis principal (same as conformance labs).
    let auth = roundtrip(&mut stream, &["AUTH", "demo", "demo"])?;
    if auth != "OK" {
        return Err(format!("AUTH failed: {auth}"));
    }
    body(&mut stream)
}

fn roundtrip(stream: &mut TcpStream, parts: &[&str]) -> Result<String, String> {
    let mut payload = format!("*{}\r\n", parts.len());
    for part in parts {
        payload.push_str(&format!("${}\r\n{}\r\n", part.len(), part));
    }
    stream
        .write_all(payload.as_bytes())
        .map_err(|e| format!("redis write: {e}"))?;
    stream.flush().map_err(|e| format!("redis flush: {e}"))?;
    read_reply(stream)
}

fn read_reply(stream: &mut TcpStream) -> Result<String, String> {
    let mut raw = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        if let Some(reply) = try_parse(&raw) {
            return Ok(reply);
        }
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => raw.extend_from_slice(&buf[..n]),
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => break,
            Err(e) => return Err(format!("redis read: {e}")),
        }
    }
    try_parse(&raw).ok_or_else(|| {
        format!(
            "incomplete redis reply: {:?}",
            String::from_utf8_lossy(&raw)
        )
    })
}

fn try_parse(raw: &[u8]) -> Option<String> {
    if raw.is_empty() {
        return None;
    }
    let text = std::str::from_utf8(raw).ok()?;
    match text.as_bytes()[0] {
        b'+' | b'-' | b':' => {
            let end = text.find("\r\n")?;
            Some(text[..end].trim_start_matches(['+', '-', ':']).to_string())
        }
        b'$' => {
            let header_end = text.find("\r\n")?;
            let len: i64 = text[1..header_end].parse().ok()?;
            if len < 0 {
                return Some("$-1".into());
            }
            let start = header_end + 2;
            let end = start + len as usize;
            if text.len() < end + 2 {
                return None;
            }
            Some(text[start..end].to_string())
        }
        b'*' => {
            // Treat array as opaque string for this helper.
            if text.contains("\r\n") {
                Some(text.trim().to_string())
            } else {
                None
            }
        }
        _ => Some(text.trim().to_string()),
    }
}
