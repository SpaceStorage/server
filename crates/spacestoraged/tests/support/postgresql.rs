//! Minimal PostgreSQL wire 3.0 client for multi-process commit tests.
//!
//! Uses SCRAM-SHA-256 with the demo principal (`demo`/`demo`, database `demo`)
//! and the simple-query protocol. One [`PgClient`] keeps one TCP connection, so
//! session-local `SET LOCAL spacestorage.*` settings persist across statements.

use hmac::{Hmac, Mac};
use pbkdf2::pbkdf2_hmac;
use sha2::{Digest, Sha256};
use super::tls::{self, ClientIo};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

type HmacSha256 = Hmac<Sha256>;

const SCRAM_ITERATIONS: u32 = 4096;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PgError {
    pub sqlstate: String,
    pub message: String,
}

#[derive(Debug, Clone, Default)]
pub struct PgQueryResult {
    pub tag: String,
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Option<String>>>,
    pub error: Option<PgError>,
}

impl PgQueryResult {
    pub fn error_text(&self) -> String {
        match &self.error {
            Some(error) => format!("{} {}", error.sqlstate, error.message),
            None => String::new(),
        }
    }
}

pub struct PgClient {
    stream: ClientIo,
    pending: Vec<u8>,
}

impl PgClient {
    /// Hand the authenticated socket back so an idle-close test can hold it.
    pub fn into_stream(self) -> TcpStream {
        self.stream.into_plain()
    }
}

impl PgClient {
    pub fn connect(addr: SocketAddr) -> Result<Self, String> {
        Self::connect_as(addr, "demo", "demo", "demo")
    }

    pub fn connect_as(
        addr: SocketAddr,
        user: &str,
        password: &str,
        database: &str,
    ) -> Result<Self, String> {
        Self::connect_io(addr, user, password, database, None)
    }

    pub fn connect_tls_as(
        addr: SocketAddr,
        user: &str,
        password: &str,
        database: &str,
        ca_pem: &str,
    ) -> Result<Self, String> {
        Self::connect_io(addr, user, password, database, Some(ca_pem))
    }

    fn connect_io(
        addr: SocketAddr,
        user: &str,
        password: &str,
        database: &str,
        ca_pem: Option<&str>,
    ) -> Result<Self, String> {
        let mut last = String::new();
        for _ in 0..30 {
            let opened = match ca_pem {
                Some(ca) => tls::connect_tls(addr, ca),
                None => tls::connect_plain(addr),
            };
            match opened {
                Ok(stream) => {
                    let mut client = Self {
                        stream,
                        pending: Vec::new(),
                    };
                    client
                        .stream
                        .set_read_timeout(Some(Duration::from_secs(15)))
                        .ok();
                    client
                        .stream
                        .set_write_timeout(Some(Duration::from_secs(5)))
                        .ok();
                    match client.authenticate(user, password, database) {
                        Ok(()) => return Ok(client),
                        Err(error) => return Err(error),
                    }
                }
                Err(error) => last = error,
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        Err(format!("postgresql connect {addr}: {last}"))
    }

    fn authenticate(&mut self, user: &str, password: &str, database: &str) -> Result<(), String> {
        let mut body = Vec::new();
        body.extend_from_slice(&196608i32.to_be_bytes());
        body.extend_from_slice(format!("user\0{user}\0database\0{database}\0\0").as_bytes());
        let mut startup = Vec::new();
        startup.extend_from_slice(&((4 + body.len()) as i32).to_be_bytes());
        startup.extend_from_slice(&body);
        self.stream
            .write_all(&startup)
            .map_err(|e| format!("pg startup write: {e}"))?;

        let mut client_first = String::new();
        let mut server_first = String::new();
        let mut nonce = String::new();
        loop {
            let (tag, payload) = self.read_message()?;
            match tag {
                b'R' => {
                    let code = i32::from_be_bytes(
                        payload
                            .get(0..4)
                            .ok_or("short auth message")?
                            .try_into()
                            .unwrap(),
                    );
                    match code {
                        10 => {
                            let raw_nonce = format!(
                                "{}{}",
                                std::process::id(),
                                NEXT_NONCE.fetch_add(1, Ordering::SeqCst)
                            );
                            nonce = raw_nonce;
                            client_first = format!("n,,n={user},r={nonce}");
                            self.send_sasl_initial(&client_first)?;
                        }
                        11 => {
                            server_first = String::from_utf8(payload[4..].to_vec())
                                .map_err(|_| "server-first not utf8".to_string())?;
                            let final_message =
                                scram_client_final(&nonce, &server_first, user, password)?;
                            self.send_password(&final_message)?;
                        }
                        12 => {}
                        0 => {}
                        other => return Err(format!("unexpected auth code {other}")),
                    }
                }
                b'E' => {
                    let (sqlstate, message) = parse_error(&payload);
                    return Err(format!("pg auth error {sqlstate}: {message}"));
                }
                b'Z' => return Ok(()),
                b'S' | b'K' | b'N' => {}
                other => {
                    return Err(format!(
                        "unexpected startup backend message {:?}",
                        other as char
                    ));
                }
            }
        }
    }

    fn send_sasl_initial(&mut self, client_first: &str) -> Result<(), String> {
        let mut payload = Vec::new();
        payload.extend_from_slice(b"SCRAM-SHA-256\0");
        payload.extend_from_slice(&(client_first.len() as i32).to_be_bytes());
        payload.extend_from_slice(client_first.as_bytes());
        self.write_frontend(b'p', &payload)
    }

    fn send_password(&mut self, message: &str) -> Result<(), String> {
        self.write_frontend(b'p', message.as_bytes())
    }

    fn write_frontend(&mut self, tag: u8, payload: &[u8]) -> Result<(), String> {
        let mut out = Vec::new();
        out.push(tag);
        out.extend_from_slice(&((4 + payload.len()) as i32).to_be_bytes());
        out.extend_from_slice(payload);
        self.stream
            .write_all(&out)
            .map_err(|e| format!("pg write: {e}"))
    }

    /// Run one SQL statement through the simple-query protocol and collect its
    /// rows or named error until ReadyForQuery.
    pub fn query(&mut self, sql: &str) -> Result<PgQueryResult, String> {
        let mut payload = Vec::new();
        payload.extend_from_slice(sql.as_bytes());
        payload.push(0);
        self.write_frontend(b'Q', &payload)?;
        let mut result = PgQueryResult::default();
        loop {
            let (tag, payload) = self.read_message()?;
            match tag {
                b'T' => result.columns = parse_row_description(&payload)?,
                b'D' => result.rows.push(parse_data_row(&payload)?),
                b'C' => result.tag = parse_cstr(&payload, 0)?.0.to_string(),
                b'E' => {
                    let (sqlstate, message) = parse_error(&payload);
                    result.error = Some(PgError { sqlstate, message });
                }
                b'Z' => return Ok(result),
                b'1' | b'2' | b'3' | b'n' | b's' | b'S' | b'N' | b'K' | b'R' => {}
                other => return Err(format!("unexpected backend message {:?}", other as char)),
            }
        }
    }

    fn read_message(&mut self) -> Result<(u8, Vec<u8>), String> {
        loop {
            if self.pending.len() >= 5 {
                let len = i32::from_be_bytes(self.pending[1..5].try_into().unwrap()) as usize;
                if len < 4 {
                    return Err(format!("bad backend message length {len}"));
                }
                let total = 1 + len;
                if self.pending.len() >= total {
                    let message: Vec<u8> = self.pending.drain(..total).collect();
                    let tag = message[0];
                    let payload = message[5..].to_vec();
                    return Ok((tag, payload));
                }
            }
            let mut buf = [0u8; 8192];
            let n = self
                .stream
                .read(&mut buf)
                .map_err(|e| format!("pg read: {e}"))?;
            if n == 0 {
                return Err("pg connection closed".into());
            }
            self.pending.extend_from_slice(&buf[..n]);
        }
    }
}

static NEXT_NONCE: AtomicU64 = AtomicU64::new(1);

/// Open a fresh authenticated connection and run one statement.
pub fn query(addr: SocketAddr, sql: &str) -> Result<PgQueryResult, String> {
    let mut client = PgClient::connect(addr)?;
    client.query(sql)
}

/// Open a fresh authenticated connection as an explicit principal and run one statement.
pub fn query_as(
    addr: SocketAddr,
    user: &str,
    password: &str,
    database: &str,
    sql: &str,
) -> Result<PgQueryResult, String> {
    let mut client = PgClient::connect_as(addr, user, password, database)?;
    client.query(sql)
}

fn scram_client_final(
    client_nonce: &str,
    server_first: &str,
    user: &str,
    password: &str,
) -> Result<String, String> {
    let mut salt = Vec::new();
    let mut iterations = SCRAM_ITERATIONS;
    let mut server_nonce = String::new();
    for part in server_first.split(',') {
        if let Some(r) = part.strip_prefix("r=") {
            server_nonce = r.to_string();
        } else if let Some(s) = part.strip_prefix("s=") {
            salt = base64_decode(s)?;
        } else if let Some(i) = part.strip_prefix("i=") {
            iterations = i
                .parse()
                .map_err(|_| format!("bad SCRAM iterations: {i}"))?;
        }
    }
    if server_nonce.is_empty() || salt.is_empty() {
        return Err(format!("bad server-first: {server_first}"));
    }
    if !server_nonce.starts_with(client_nonce) {
        return Err(format!(
            "server nonce {server_nonce} does not extend client nonce {client_nonce}"
        ));
    }
    let client_first_bare = format!("n={user},r={client_nonce}");
    let final_without_proof = format!("c=biws,r={server_nonce}");
    let auth_message = format!("{client_first_bare},{server_first},{final_without_proof}");
    let mut salted = [0u8; 32];
    pbkdf2_hmac::<Sha256>(password.as_bytes(), &salt, iterations, &mut salted);
    let client_key = hmac_sha256(&salted, b"Client Key");
    let stored_key = Sha256::digest(&client_key);
    let client_signature = hmac_sha256(stored_key.as_slice(), auth_message.as_bytes());
    let mut proof = client_key.clone();
    for (a, b) in proof.iter_mut().zip(client_signature.iter()) {
        *a ^= *b;
    }
    Ok(format!("{final_without_proof},p={}", base64_encode(&proof)))
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> Vec<u8> {
    let mut mac = HmacSha256::new_from_slice(key).expect("hmac key");
    mac.update(data);
    mac.finalize().into_bytes().to_vec()
}

fn base64_encode(data: &[u8]) -> String {
    const T: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in data.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(T[((n >> 18) & 63) as usize] as char);
        out.push(T[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 {
            T[((n >> 6) & 63) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            T[(n & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

fn base64_decode(s: &str) -> Result<Vec<u8>, String> {
    fn val(c: u8) -> Result<u8, String> {
        match c {
            b'A'..=b'Z' => Ok(c - b'A'),
            b'a'..=b'z' => Ok(c - b'a' + 26),
            b'0'..=b'9' => Ok(c - b'0' + 52),
            b'+' => Ok(62),
            b'/' => Ok(63),
            _ => Err("bad base64".into()),
        }
    }
    let bytes: Vec<u8> = s.bytes().filter(|b| *b != b'=').collect();
    let mut out = Vec::new();
    for chunk in bytes.chunks(4) {
        if chunk.len() < 2 {
            return Err("short base64".into());
        }
        let a = val(chunk[0])? as u32;
        let b = val(chunk[1])? as u32;
        let c = if chunk.len() > 2 {
            val(chunk[2])? as u32
        } else {
            0
        };
        let d = if chunk.len() > 3 {
            val(chunk[3])? as u32
        } else {
            0
        };
        let n = (a << 18) | (b << 12) | (c << 6) | d;
        out.push(((n >> 16) & 0xff) as u8);
        if chunk.len() > 2 {
            out.push(((n >> 8) & 0xff) as u8);
        }
        if chunk.len() > 3 {
            out.push((n & 0xff) as u8);
        }
    }
    Ok(out)
}

fn parse_error(payload: &[u8]) -> (String, String) {
    let mut sqlstate = String::new();
    let mut message = String::new();
    let mut i = 0;
    while i < payload.len() && payload[i] != 0 {
        let code = payload[i];
        i += 1;
        let Some(end) = payload[i..].iter().position(|b| *b == 0) else {
            break;
        };
        let text = String::from_utf8_lossy(&payload[i..i + end]).into_owned();
        i += end + 1;
        match code {
            b'C' => sqlstate = text,
            b'M' => message = text,
            _ => {}
        }
    }
    (sqlstate, message)
}

fn parse_cstr(payload: &[u8], offset: usize) -> Result<(&str, usize), String> {
    let end = payload[offset..]
        .iter()
        .position(|b| *b == 0)
        .ok_or_else(|| "missing cstr terminator".to_string())?;
    let text = std::str::from_utf8(&payload[offset..offset + end])
        .map_err(|_| "invalid utf8 in cstr".to_string())?;
    Ok((text, end + 1))
}

fn parse_row_description(payload: &[u8]) -> Result<Vec<String>, String> {
    if payload.len() < 2 {
        return Err("short row description".into());
    }
    let count = u16::from_be_bytes(payload[0..2].try_into().unwrap()) as usize;
    let mut columns = Vec::with_capacity(count);
    let mut offset = 2;
    for _ in 0..count {
        let (name, n) = parse_cstr(payload, offset)?;
        columns.push(name.to_string());
        offset += n;
        if payload.len() < offset + 18 {
            return Err("short row description field".into());
        }
        offset += 18;
    }
    Ok(columns)
}

fn parse_data_row(payload: &[u8]) -> Result<Vec<Option<String>>, String> {
    if payload.len() < 2 {
        return Err("short data row".into());
    }
    let count = u16::from_be_bytes(payload[0..2].try_into().unwrap()) as usize;
    let mut offset = 2;
    let mut row = Vec::with_capacity(count);
    for _ in 0..count {
        if payload.len() < offset + 4 {
            return Err("short data row field length".into());
        }
        let len = i32::from_be_bytes(payload[offset..offset + 4].try_into().unwrap());
        offset += 4;
        if len < 0 {
            row.push(None);
        } else {
            let len = len as usize;
            if payload.len() < offset + len {
                return Err("short data row field".into());
            }
            let text = String::from_utf8_lossy(&payload[offset..offset + len]).into_owned();
            row.push(Some(text));
            offset += len;
        }
    }
    Ok(row)
}
