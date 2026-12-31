//! TLS client helpers for production-profile tenant listener tests (`031` T127).

use rustls::pki_types::ServerName;
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};
use std::fs::File;
use std::io::{BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::s3::{parse_http_bytes, HttpResponse};

pub type TlsClientStream = StreamOwned<ClientConnection, TcpStream>;

/// Plain or TLS client socket used by process-test protocol helpers.
pub enum ClientIo {
    Plain(TcpStream),
    Tls(TlsClientStream),
}

impl Read for ClientIo {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Self::Plain(stream) => stream.read(buf),
            Self::Tls(stream) => stream.read(buf),
        }
    }
}

impl Write for ClientIo {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            Self::Plain(stream) => stream.write(buf),
            Self::Tls(stream) => stream.write(buf),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Self::Plain(stream) => stream.flush(),
            Self::Tls(stream) => stream.flush(),
        }
    }
}

impl ClientIo {
    pub fn set_read_timeout(&self, timeout: Option<Duration>) -> std::io::Result<()> {
        match self {
            Self::Plain(stream) => stream.set_read_timeout(timeout),
            Self::Tls(stream) => stream.get_ref().set_read_timeout(timeout),
        }
    }

    pub fn set_write_timeout(&self, timeout: Option<Duration>) -> std::io::Result<()> {
        match self {
            Self::Plain(stream) => stream.set_write_timeout(timeout),
            Self::Tls(stream) => stream.get_ref().set_write_timeout(timeout),
        }
    }

    pub fn into_plain(self) -> TcpStream {
        match self {
            Self::Plain(stream) => stream,
            Self::Tls(_) => panic!("TLS client socket cannot be unwrapped as plaintext"),
        }
    }
}

pub fn connect_plain(addr: SocketAddr) -> Result<ClientIo, String> {
    let stream = TcpStream::connect_timeout(&addr, Duration::from_secs(5))
        .map_err(|e| format!("tcp {addr}: {e}"))?;
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .map_err(|e| e.to_string())?;
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .map_err(|e| e.to_string())?;
    Ok(ClientIo::Plain(stream))
}

pub fn connect_tls(addr: SocketAddr, ca_pem: &str) -> Result<ClientIo, String> {
    Ok(ClientIo::Tls(connect(addr, ca_pem)?))
}

pub fn connect_untrusted(addr: SocketAddr) -> Result<(), String> {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let roots = RootCertStore::empty();
    let config = ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let server_name = ServerName::try_from("localhost")
        .map_err(|e| format!("server name: {e}"))?
        .to_owned();
    let conn = ClientConnection::new(Arc::new(config), server_name)
        .map_err(|e| format!("tls client: {e}"))?;
    let tcp = TcpStream::connect_timeout(&addr, Duration::from_secs(5))
        .map_err(|e| format!("tls tcp {addr}: {e}"))?;
    tcp.set_read_timeout(Some(Duration::from_secs(5))).ok();
    tcp.set_write_timeout(Some(Duration::from_secs(5))).ok();
    let mut stream = StreamOwned::new(conn, tcp);
    match stream.flush() {
        Ok(()) => Err(format!("untrusted TLS handshake succeeded on {addr}")),
        Err(_) => Ok(()),
    }
}

pub fn connect(addr: SocketAddr, ca_pem: &str) -> Result<TlsClientStream, String> {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let mut roots = RootCertStore::empty();
    let file = File::open(ca_pem).map_err(|e| format!("open CA {ca_pem}: {e}"))?;
    let mut reader = BufReader::new(file);
    for cert in rustls_pemfile::certs(&mut reader) {
        let cert = cert.map_err(|e| format!("CA PEM {ca_pem}: {e}"))?;
        roots
            .add(cert)
            .map_err(|e| format!("add CA {ca_pem}: {e}"))?;
    }
    if roots.is_empty() {
        return Err(format!("CA {ca_pem}: no certificates"));
    }
    let config = ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let server_name = ServerName::try_from("localhost")
        .map_err(|e| format!("server name: {e}"))?
        .to_owned();
    let conn = ClientConnection::new(Arc::new(config), server_name)
        .map_err(|e| format!("tls client: {e}"))?;
    let tcp = TcpStream::connect_timeout(&addr, Duration::from_secs(5))
        .map_err(|e| format!("tls tcp {addr}: {e}"))?;
    tcp.set_read_timeout(Some(Duration::from_secs(30)))
        .map_err(|e| e.to_string())?;
    tcp.set_write_timeout(Some(Duration::from_secs(30)))
        .map_err(|e| e.to_string())?;
    let mut stream = StreamOwned::new(conn, tcp);
    stream
        .flush()
        .map_err(|e| format!("tls handshake {addr}: {e}"))?;
    Ok(stream)
}

pub fn redis_auth(addr: SocketAddr, ca_pem: &str, user: &str, pass: &str) -> Result<(), String> {
    let mut stream = connect(addr, ca_pem)?;
    let reply = redis_roundtrip(&mut stream, &["AUTH", user, pass])?;
    if reply == "OK" {
        Ok(())
    } else {
        Err(reply)
    }
}

pub fn redis_set(
    addr: SocketAddr,
    ca_pem: &str,
    user: &str,
    pass: &str,
    key: &str,
    value: &str,
) -> Result<(), String> {
    let mut stream = connect(addr, ca_pem)?;
    let auth = redis_roundtrip(&mut stream, &["AUTH", user, pass])?;
    if auth != "OK" {
        return Err(format!("AUTH failed: {auth}"));
    }
    let reply = redis_roundtrip(&mut stream, &["SET", key, value])?;
    if reply == "OK" {
        Ok(())
    } else {
        Err(reply)
    }
}

pub fn signed_s3_put(
    addr: SocketAddr,
    ca_pem: &str,
    bucket: &str,
    key: &str,
    body: &[u8],
    access_key: &str,
    secret: &str,
) -> Result<HttpResponse, String> {
    signed_s3(addr, ca_pem, "PUT", &format!("/{bucket}/{key}"), body, access_key, secret)
}

pub fn signed_s3_get(
    addr: SocketAddr,
    ca_pem: &str,
    bucket: &str,
    key: &str,
    access_key: &str,
    secret: &str,
) -> Result<HttpResponse, String> {
    signed_s3(addr, ca_pem, "GET", &format!("/{bucket}/{key}"), b"", access_key, secret)
}

fn signed_s3(
    addr: SocketAddr,
    ca_pem: &str,
    method: &str,
    path: &str,
    body: &[u8],
    access_key: &str,
    secret: &str,
) -> Result<HttpResponse, String> {
    use sha2::{Digest, Sha256};
    let (amz_date, credential_date) = spacestorage_handler_s3::amz_now();
    let payload_hash = Sha256::digest(body)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    let headers = [
        ("host", "127.0.0.1"),
        ("x-amz-date", amz_date.as_str()),
        ("x-amz-content-sha256", payload_hash.as_str()),
    ];
    let signed = spacestorage_handler_s3::SigV4Request {
        method,
        uri_path: path,
        query: None,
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
    let head = format!(
        "{method} {path} HTTP/1.1\r\n\
         Host: 127.0.0.1\r\n\
         x-amz-date: {amz_date}\r\n\
         x-amz-content-sha256: {payload_hash}\r\n\
         Authorization: {authorization}\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\r\n",
        body.len()
    );
    http_roundtrip(addr, ca_pem, &head, body)
}

pub fn http_roundtrip(
    addr: SocketAddr,
    ca_pem: &str,
    head: &str,
    body: &[u8],
) -> Result<HttpResponse, String> {
    let mut stream = connect(addr, ca_pem)?;
    stream
        .write_all(head.as_bytes())
        .map_err(|e| format!("tls http write: {e}"))?;
    if !body.is_empty() {
        stream
            .write_all(body)
            .map_err(|e| format!("tls http body: {e}"))?;
    }
    stream.flush().ok();
    let raw = read_http_response(&mut stream)?;
    parse_http_bytes(&raw)
}

pub fn plaintext_handshake_refused(addr: SocketAddr, payload: &[u8]) -> Result<(), String> {
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(5))
        .map_err(|e| format!("plaintext connect {addr}: {e}"))?;
    stream
        .set_read_timeout(Some(Duration::from_secs(3)))
        .ok();
    let _ = stream.write_all(payload);
    let mut buf = [0u8; 64];
    match stream.read(&mut buf) {
        Ok(0) => Ok(()),
        Ok(n) => {
            let text = String::from_utf8_lossy(&buf[..n]);
            if text.contains("OK") || text.starts_with('+') || text.contains("HTTP/1.1 200") {
                Err(format!("plaintext client completed tenant auth on TLS port: {text}"))
            } else {
                Ok(())
            }
        }
        Err(_) => Ok(()),
    }
}

fn redis_roundtrip(stream: &mut TlsClientStream, parts: &[&str]) -> Result<String, String> {
    let mut payload = format!("*{}\r\n", parts.len());
    for part in parts {
        payload.push_str(&format!("${}\r\n{}\r\n", part.len(), part));
    }
    stream
        .write_all(payload.as_bytes())
        .map_err(|e| format!("tls redis write: {e}"))?;
    stream.flush().map_err(|e| format!("tls redis flush: {e}"))?;
    let mut raw = Vec::new();
    let mut buf = [0u8; 4096];
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if raw.windows(2).any(|w| w == b"\r\n") {
            break;
        }
        if Instant::now() > deadline {
            return Err("tls redis read timeout".into());
        }
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => raw.extend_from_slice(&buf[..n]),
            Err(e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut =>
            {
                continue;
            }
            Err(e) => return Err(format!("tls redis read: {e}")),
        }
    }
    let text = String::from_utf8_lossy(&raw);
    if let Some(line) = text.lines().next() {
        if let Some(rest) = line.strip_prefix('+') {
            return Ok(rest.to_string());
        }
        if let Some(rest) = line.strip_prefix('-') {
            return Ok(rest.to_string());
        }
        return Ok(line.to_string());
    }
    Err(format!("tls redis empty reply: {text}"))
}

fn read_http_response(stream: &mut TlsClientStream) -> Result<Vec<u8>, String> {
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut raw = Vec::new();
    let mut buf = [0u8; 8192];
    while !raw.windows(4).any(|w| w == b"\r\n\r\n") {
        if Instant::now() > deadline {
            return Err("tls http header timeout".into());
        }
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => raw.extend_from_slice(&buf[..n]),
            Err(e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut =>
            {
                continue;
            }
            Err(e) => return Err(format!("tls http read: {e}")),
        }
    }
    let header_end = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|i| i + 4)
        .ok_or_else(|| "tls http: connection closed before headers".to_string())?;
    let headers = String::from_utf8_lossy(&raw[..header_end]);
    let content_length = headers.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        if name.eq_ignore_ascii_case("content-length") {
            value.trim().parse::<usize>().ok()
        } else {
            None
        }
    });
    if let Some(len) = content_length {
        while raw.len() < header_end + len {
            if Instant::now() > deadline {
                return Err("tls http body timeout".into());
            }
            match stream.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => raw.extend_from_slice(&buf[..n]),
                Err(e)
                    if e.kind() == std::io::ErrorKind::WouldBlock
                        || e.kind() == std::io::ErrorKind::TimedOut =>
                {
                    continue;
                }
                Err(e) => return Err(format!("tls http body read: {e}")),
            }
        }
    }
    Ok(raw)
}
