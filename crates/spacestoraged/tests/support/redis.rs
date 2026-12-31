//! Minimal RESP client for multi-process Redis SET/GET checks.

use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

pub fn idempotency(addr: SocketAddr, token_hex: &str) -> Result<(), String> {
    with_auth(addr, |stream| {
        let reply = roundtrip(stream, &["IDEMPOTENCY", token_hex])?;
        if reply == "OK" {
            Ok(())
        } else {
            Err(reply)
        }
    })
}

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

/// Persistent `SET` at the level the daemon is configured to owe.
///
/// The write level is daemon configuration (`query_defaults.write_quorum`,
/// written as `TWO` by the 030 harness config); Redis `CONFIG SET` has no
/// `write_quorum` parameter. The argument names the expected configured level
/// so a caller cannot silently ask for a level the harness does not set.
#[allow(dead_code)] // compiled into every `spacestoraged` test binary, used by the 030 matrix
pub fn set_with_consistency(
    addr: SocketAddr,
    key: &str,
    value: &str,
    consistency: &str,
) -> Result<(), String> {
    set_with_consistency_and_token(addr, key, value, consistency, None)
}

pub fn set_xx_with_consistency(
    addr: SocketAddr,
    key: &str,
    value: &str,
    consistency: &str,
) -> Result<Option<String>, String> {
    if !consistency.eq_ignore_ascii_case("two") {
        return Err(format!(
            "write consistency {consistency} is not the harness query_defaults.write_quorum (TWO)"
        ));
    }
    with_auth(addr, |stream| {
        let reply = roundtrip(stream, &["SET", key, value, "XX"])?;
        if reply == "OK" {
            Ok(Some("OK".into()))
        } else if reply == "$-1" || reply == "(nil)" {
            Ok(None)
        } else if reply.starts_with("ERR") || reply.starts_with("NOAUTH") {
            Err(reply)
        } else {
            Err(format!("SET XX unexpected reply: {reply:?}"))
        }
    })
}

pub fn commitack(addr: SocketAddr) -> Result<Option<String>, String> {
    with_auth(addr, |stream| {
        let reply = roundtrip(stream, &["COMMITACK"])?;
        if reply == "$-1" || reply == "(nil)" {
            Ok(None)
        } else if reply.starts_with("ERR") {
            Err(reply)
        } else {
            Ok(Some(reply))
        }
    })
}

/// Same TCP session as the write — `COMMITACK` is per-connection state (`030` T106).
pub fn set_with_commit_report(
    addr: SocketAddr,
    key: &str,
    value: &str,
    consistency: &str,
) -> Result<String, String> {
    if !consistency.eq_ignore_ascii_case("two") {
        return Err(format!(
            "write consistency {consistency} is not the harness query_defaults.write_quorum (TWO)"
        ));
    }
    with_auth(addr, |stream| {
        let set = roundtrip(stream, &["SET", key, value])?;
        if set != "OK" {
            return Err(format!("SET unexpected reply: {set}"));
        }
        let ack = roundtrip(stream, &["COMMITACK"])?;
        if ack.starts_with("ERR") {
            Err(ack)
        } else if ack == "$-1" || ack == "(nil)" {
            Err("COMMITACK nil after SET".into())
        } else {
            Ok(ack)
        }
    })
}

pub fn lpush_with_commit_report(
    addr: SocketAddr,
    key: &str,
    value: &str,
) -> Result<String, String> {
    with_auth(addr, |stream| {
        let push = roundtrip(stream, &["LPUSH", key, value])?;
        if push.starts_with("ERR") {
            return Err(push);
        }
        let ack = roundtrip(stream, &["COMMITACK"])?;
        if ack.starts_with("ERR") {
            Err(ack)
        } else if ack == "$-1" || ack == "(nil)" {
            Err("COMMITACK nil after LPUSH".into())
        } else {
            Ok(ack)
        }
    })
}

pub fn set_nx_with_consistency(
    addr: SocketAddr,
    key: &str,
    value: &str,
    consistency: &str,
) -> Result<Option<String>, String> {
    if !consistency.eq_ignore_ascii_case("two") {
        return Err(format!(
            "write consistency {consistency} is not the harness query_defaults.write_quorum (TWO)"
        ));
    }
    with_auth(addr, |stream| {
        let reply = roundtrip(stream, &["SET", key, value, "NX"])?;
        if reply == "OK" {
            Ok(Some("OK".into()))
        } else if reply == "$-1" || reply == "(nil)" {
            Ok(None)
        } else if reply.starts_with("ERR") || reply.starts_with("NOAUTH") {
            Err(reply)
        } else {
            Err(format!("SET NX unexpected reply: {reply:?}"))
        }
    })
}

/// Set `write_quorum`, write once, and return the `COMMITACK` surface report.
pub fn set_with_write_quorum_report(
    addr: SocketAddr,
    key: &str,
    value: &str,
    write_quorum: &str,
) -> Result<String, String> {
    with_auth(addr, |stream| {
        let cfg = roundtrip(stream, &["CONFIG", "SET", "write_quorum", write_quorum])?;
        if cfg != "OK" {
            return Err(format!("CONFIG SET write_quorum failed: {cfg}"));
        }
        let set = roundtrip(stream, &["SET", key, value])?;
        if set != "OK" {
            return Err(set);
        }
        let ack = roundtrip(stream, &["COMMITACK"])?;
        if ack.starts_with("ERR") {
            Err(ack)
        } else if ack == "$-1" || ack == "(nil)" {
            Err("COMMITACK nil after SET".into())
        } else {
            Ok(ack)
        }
    })
}

pub fn set_with_write_quorum(
    addr: SocketAddr,
    key: &str,
    value: &str,
    write_quorum: &str,
) -> Result<(), String> {
    with_auth(addr, |stream| {
        let cfg = roundtrip(stream, &["CONFIG", "SET", "write_quorum", write_quorum])?;
        if cfg != "OK" {
            return Err(format!("CONFIG SET write_quorum failed: {cfg}"));
        }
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

pub fn set_with_consistency_and_token(
    addr: SocketAddr,
    key: &str,
    value: &str,
    consistency: &str,
    idempotency: Option<&str>,
) -> Result<(), String> {
    if !consistency.eq_ignore_ascii_case("two") {
        return Err(format!(
            "write consistency {consistency} is not the harness query_defaults.write_quorum (TWO)"
        ));
    }
    with_auth(addr, |stream| {
        if let Some(token) = idempotency {
            let idem = roundtrip(stream, &["IDEMPOTENCY", token])?;
            if idem != "OK" {
                return Err(idem);
            }
        }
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

pub fn wait_auth_only(
    addr: SocketAddr,
    user: &str,
    pass: &str,
    timeout: Duration,
) -> Result<(), String> {
    let deadline = std::time::Instant::now() + timeout;
    let mut last = String::new();
    while std::time::Instant::now() < deadline {
        match auth_only(addr, user, pass) {
            Ok(()) => return Ok(()),
            Err(err) => last = err,
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    Err(format!("AUTH not ready within {:?}: {last}", timeout))
}

pub fn auth_only(addr: SocketAddr, user: &str, pass: &str) -> Result<(), String> {
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(5))
        .map_err(|e| format!("redis connect {addr}: {e}"))?;
    stream.set_read_timeout(Some(Duration::from_secs(10))).ok();
    let auth = roundtrip(&mut stream, &["AUTH", user, pass])?;
    if auth == "OK" {
        Ok(())
    } else {
        Err(auth)
    }
}

pub fn get_with_user(
    addr: SocketAddr,
    user: &str,
    pass: &str,
    key: &str,
) -> Result<Option<String>, String> {
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(5))
        .map_err(|e| format!("redis connect {addr}: {e}"))?;
    stream.set_read_timeout(Some(Duration::from_secs(10))).ok();
    stream.set_write_timeout(Some(Duration::from_secs(5))).ok();
    let auth = roundtrip(&mut stream, &["AUTH", user, pass])?;
    if auth != "OK" {
        return Err(format!("AUTH failed: {auth}"));
    }
    let reply = roundtrip(&mut stream, &["GET", key])?;
    if reply == "$-1" || reply == "(nil)" {
        Ok(None)
    } else if reply.starts_with("ERR") || reply.starts_with("NOAUTH") {
        Err(reply)
    } else {
        Ok(Some(reply))
    }
}

pub fn set_with_user(
    addr: SocketAddr,
    user: &str,
    pass: &str,
    key: &str,
    value: &str,
) -> Result<(), String> {
    set_with_user_and_quorum(addr, user, pass, key, value, None)
}

pub fn set_with_user_and_quorum(
    addr: SocketAddr,
    user: &str,
    pass: &str,
    key: &str,
    value: &str,
    write_quorum: Option<&str>,
) -> Result<(), String> {
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(5))
        .map_err(|e| format!("redis connect {addr}: {e}"))?;
    stream.set_read_timeout(Some(Duration::from_secs(10))).ok();
    let auth = roundtrip(&mut stream, &["AUTH", user, pass])?;
    if auth != "OK" {
        return Err(format!("AUTH failed: {auth}"));
    }
    if let Some(level) = write_quorum {
        let cfg = roundtrip(&mut stream, &["CONFIG", "SET", "write_quorum", level])?;
        if cfg != "OK" {
            return Err(format!("CONFIG SET write_quorum failed: {cfg}"));
        }
    }
    let reply = roundtrip(&mut stream, &["SET", key, value])?;
    if reply == "OK" {
        Ok(())
    } else {
        Err(reply)
    }
}

fn with_auth<T>(
    addr: SocketAddr,
    body: impl FnOnce(&mut TcpStream) -> Result<T, String>,
) -> Result<T, String> {
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(5))
        .map_err(|e| format!("redis connect {addr}: {e}"))?;
    stream.set_read_timeout(Some(Duration::from_secs(10))).ok();
    stream.set_write_timeout(Some(Duration::from_secs(5))).ok();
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

/// A parsed RESP2 reply for commands whose shape is not a single string.
#[derive(Debug, Clone, PartialEq)]
pub enum RespReply {
    Simple(String),
    Error(String),
    Integer(i64),
    Bulk(Option<Vec<u8>>),
    Array(Vec<RespReply>),
    NullArray,
}

/// Send one arbitrary command on an authenticated connection.
pub fn command(addr: SocketAddr, parts: &[&str]) -> Result<RespReply, String> {
    with_auth(addr, |stream| {
        let mut payload = format!("*{}\r\n", parts.len());
        for part in parts {
            payload.push_str(&format!("${}\r\n{}\r\n", part.len(), part));
        }
        stream
            .write_all(payload.as_bytes())
            .map_err(|e| format!("redis write: {e}"))?;
        stream.flush().map_err(|e| format!("redis flush: {e}"))?;
        read_resp(stream)
    })
}

fn read_resp(stream: &mut TcpStream) -> Result<RespReply, String> {
    let mut raw = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        if let Some(reply) = parse_resp(&raw, 0).map(|(reply, _)| reply) {
            return Ok(reply);
        }
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => raw.extend_from_slice(&buf[..n]),
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => break,
            Err(e) => return Err(format!("redis read: {e}")),
        }
    }
    parse_resp(&raw, 0).map(|(reply, _)| reply).ok_or_else(|| {
        format!(
            "incomplete redis reply: {:?}",
            String::from_utf8_lossy(&raw)
        )
    })
}

fn parse_resp(raw: &[u8], pos: usize) -> Option<(RespReply, usize)> {
    if pos >= raw.len() {
        return None;
    }
    let crlf = find_crlf(raw, pos)?;
    let kind = raw[pos];
    match kind {
        b'+' | b'-' | b':' => {
            let text = std::str::from_utf8(&raw[pos + 1..crlf]).ok()?;
            let reply = match kind {
                b'+' => RespReply::Simple(text.to_string()),
                b'-' => RespReply::Error(text.to_string()),
                _ => RespReply::Integer(text.parse().ok()?),
            };
            Some((reply, crlf + 2))
        }
        b'$' => {
            let text = std::str::from_utf8(&raw[pos + 1..crlf]).ok()?;
            let len: i64 = text.parse().ok()?;
            if len < 0 {
                return Some((RespReply::Bulk(None), crlf + 2));
            }
            let start = crlf + 2;
            let end = start + len as usize;
            if raw.len() < end + 2 {
                return None;
            }
            Some((RespReply::Bulk(Some(raw[start..end].to_vec())), end + 2))
        }
        b'*' => {
            let text = std::str::from_utf8(&raw[pos + 1..crlf]).ok()?;
            let count: i64 = text.parse().ok()?;
            if count < 0 {
                return Some((RespReply::NullArray, crlf + 2));
            }
            let mut items = Vec::with_capacity(count as usize);
            let mut at = crlf + 2;
            for _ in 0..count {
                let (item, next) = parse_resp(raw, at)?;
                items.push(item);
                at = next;
            }
            Some((RespReply::Array(items), at))
        }
        _ => None,
    }
}

fn find_crlf(raw: &[u8], from: usize) -> Option<usize> {
    raw.get(from..)?
        .windows(2)
        .position(|w| w == b"\r\n")
        .map(|i| from + i)
}

fn expect_ok(addr: SocketAddr, parts: &[&str], name: &str) -> Result<(), String> {
    match command(addr, parts)? {
        RespReply::Integer(n) if n >= 0 => Ok(()),
        RespReply::Simple(ref s) if s == "OK" => Ok(()),
        RespReply::Error(e) => Err(format!("{name}: {e}")),
        other => Err(format!("{name} unexpected reply: {other:?}")),
    }
}

fn expect_bulk(addr: SocketAddr, parts: &[&str], name: &str) -> Result<Option<String>, String> {
    match command(addr, parts)? {
        RespReply::Bulk(None) => Ok(None),
        RespReply::Bulk(Some(bytes)) => String::from_utf8(bytes)
            .map(Some)
            .map_err(|e| format!("{name} non-utf8 reply: {e}")),
        RespReply::Error(e) => Err(format!("{name}: {e}")),
        other => Err(format!("{name} unexpected reply: {other:?}")),
    }
}

/// `LPUSH key value` (integer reply accepted).
pub fn lpush(addr: SocketAddr, key: &str, value: &str) -> Result<(), String> {
    expect_ok(addr, &["LPUSH", key, value], "LPUSH")
}

/// `LINDEX key 0` — the first list element, or `None` when absent.
pub fn lindex(addr: SocketAddr, key: &str, index: &str) -> Result<Option<String>, String> {
    expect_bulk(addr, &["LINDEX", key, index], "LINDEX")
}

/// `HSET key field value`.
pub fn hset(addr: SocketAddr, key: &str, field: &str, value: &str) -> Result<(), String> {
    expect_ok(addr, &["HSET", key, field, value], "HSET")
}

/// `HGET key field`.
pub fn hget(addr: SocketAddr, key: &str, field: &str) -> Result<Option<String>, String> {
    expect_bulk(addr, &["HGET", key, field], "HGET")
}

/// `ZADD key score member`.
pub fn zadd(addr: SocketAddr, key: &str, score: &str, member: &str) -> Result<(), String> {
    expect_ok(addr, &["ZADD", key, score, member], "ZADD")
}

/// `ZSCORE key member`.
pub fn zscore(addr: SocketAddr, key: &str, member: &str) -> Result<Option<String>, String> {
    expect_bulk(addr, &["ZSCORE", key, member], "ZSCORE")
}

/// `EXPIRE key seconds`.
pub fn expire(addr: SocketAddr, key: &str, seconds: &str) -> Result<i64, String> {
    match command(addr, &["EXPIRE", key, seconds])? {
        RespReply::Integer(n) => Ok(n),
        RespReply::Error(e) => Err(format!("EXPIRE: {e}")),
        other => Err(format!("EXPIRE unexpected reply: {other:?}")),
    }
}

/// `EXPIRETIME key` in Unix seconds (`-1` no expiry, `-2` absent).
pub fn expiretime(addr: SocketAddr, key: &str) -> Result<i64, String> {
    match command(addr, &["EXPIRETIME", key])? {
        RespReply::Integer(n) => Ok(n),
        RespReply::Error(e) => Err(format!("EXPIRETIME: {e}")),
        other => Err(format!("EXPIRETIME unexpected reply: {other:?}")),
    }
}
