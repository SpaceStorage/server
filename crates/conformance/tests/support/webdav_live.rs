//! Live in-process WebDAV TCP harness + SHA256 verify (022 T012).
//!
//! Boots the **real** `WebDavHandler` over a shared `ContainerCatalog` on an
//! ephemeral loopback port so an unmodified HTTP client can drive the dialect.
//! Supplies the SHA256 read-back verifier (DoD 4) and Basic/Digest request
//! builders shared by every `dialect_webdav_*` Suite A module.
//!
//! `webdav_live` is **owned by T012**; `T055` must not re-declare it.

use sha2::{Digest, Sha256};
use spacestorage_compat::LimitServices;
use spacestorage_handler_webdav::{WebDavCredentialStore, WebDavHandler, WebDavProtocol};
use spacestorage_query::capability::SharedVectorCapability;
use spacestorage_types::ContainerCatalog;
use std::sync::{Arc, RwLock};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_util::sync::CancellationToken;

/// DoD 4: call on every successful Suite A read of bytes that were written.
pub fn sha256_record_and_verify(written: &[u8], read_back: &[u8]) {
    assert_eq!(
        sha256_hex(written),
        sha256_hex(read_back),
        "SHA256 mismatch on read-back"
    );
}

pub fn sha256_hex(data: &[u8]) -> String {
    hex::encode(Sha256::digest(data))
}

// --- credential headers -----------------------------------------------------

/// `Authorization: Basic base64(user:password)`.
pub fn basic_header(user: &str, pass: &str) -> String {
    format!(
        "Authorization: Basic {}",
        base64_encode(format!("{user}:{pass}").as_bytes())
    )
}

/// The built-in demo credential (`demo:demo`) as a Basic header.
pub fn demo_basic_header() -> &'static str {
    "Authorization: Basic ZGVtbzpkZW1v"
}

/// RFC 2617 `qop=auth` MD5 response = `MD5(HA1:nonce:nc:cnonce:qop:HA2)`,
/// `HA1 = MD5(user:realm:password)`, `HA2 = MD5(method:uri)`.
pub fn digest_response(
    user: &str,
    password: &str,
    realm: &str,
    method: &str,
    uri: &str,
    nonce: &str,
    nc: &str,
    cnonce: &str,
) -> String {
    let ha1 = md5_hex(format!("{user}:{realm}:{password}").as_bytes());
    let ha2 = md5_hex(format!("{method}:{uri}").as_bytes());
    md5_hex(format!("{ha1}:{nonce}:{nc}:{cnonce}:auth:{ha2}").as_bytes())
}

/// A full `Authorization: Digest …` header for `qop=auth`.
#[allow(clippy::too_many_arguments)]
pub fn digest_header(
    user: &str,
    password: &str,
    realm: &str,
    method: &str,
    uri: &str,
    nonce: &str,
    nc: &str,
    cnonce: &str,
) -> String {
    let response = digest_response(user, password, realm, method, uri, nonce, nc, cnonce);
    format!(
        r#"Authorization: Digest username="{user}", realm="{realm}", nonce="{nonce}", uri="{uri}", response="{response}", algorithm=MD5, qop=auth, nc={nc}, cnonce="{cnonce}""#
    )
}

/// Extract the Digest `nonce="…"` value from a `401` challenge response.
pub fn nonce_from_challenge(resp: &Response) -> String {
    resp.header_values("www-authenticate")
        .iter()
        .filter(|v| v.contains("Digest"))
        .find_map(|v| {
            v.split("nonce=\"")
                .nth(1)
                .and_then(|s| s.split('"').next())
                .map(str::to_string)
        })
        .expect("Digest nonce in challenge")
}

// --- HTTP response + client -------------------------------------------------

#[derive(Debug, Clone)]
pub struct Response {
    pub status: u16,
    pub reason: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Response {
    pub fn header(&self, name: &str) -> Option<&str> {
        let name = name.to_ascii_lowercase();
        self.headers
            .iter()
            .find(|(n, _)| *n == name)
            .map(|(_, v)| v.as_str())
    }

    pub fn header_values(&self, name: &str) -> Vec<String> {
        let name = name.to_ascii_lowercase();
        self.headers
            .iter()
            .filter(|(n, _)| *n == name)
            .map(|(_, v)| v.clone())
            .collect()
    }

    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    pub fn headers_text(&self) -> String {
        self.headers
            .iter()
            .map(|(n, v)| format!("{n}: {v}"))
            .collect::<Vec<_>>()
            .join("\r\n")
    }
}

/// A small HTTP/1.1 client that reads exactly one `Content-Length` response,
/// supporting keep-alive (multiple sequential requests on one connection).
pub struct HttpClient {
    stream: TcpStream,
    buf: Vec<u8>,
}

impl HttpClient {
    pub async fn connect(port: u16) -> Self {
        let stream = TcpStream::connect(("127.0.0.1", port))
            .await
            .expect("connect webdav harness");
        Self {
            stream,
            buf: Vec::new(),
        }
    }

    pub async fn send(&mut self, request: &str) -> Response {
        let method = request
            .split_whitespace()
            .next()
            .unwrap_or("")
            .to_ascii_uppercase();
        self.stream
            .write_all(request.as_bytes())
            .await
            .expect("write webdav request");
        self.stream.flush().await.expect("flush webdav request");
        self.read_one(&method).await
    }

    async fn fill(&mut self) -> bool {
        let mut chunk = [0u8; 8192];
        match self.stream.read(&mut chunk).await {
            Ok(0) | Err(_) => false,
            Ok(n) => {
                self.buf.extend_from_slice(&chunk[..n]);
                true
            }
        }
    }

    async fn read_one(&mut self, method: &str) -> Response {
        let end = loop {
            if let Some(i) = find_subslice(&self.buf, b"\r\n\r\n") {
                break i + 4;
            }
            if !self.fill().await {
                break self.buf.len();
            }
        };
        let head = String::from_utf8_lossy(&self.buf[..end]).into_owned();
        let mut lines = head.split("\r\n");
        let status_line = lines.next().unwrap_or_default();
        let mut status_parts = status_line.splitn(3, ' ');
        let _version = status_parts.next();
        let status = status_parts
            .next()
            .and_then(|s| s.parse::<u16>().ok())
            .unwrap_or(0);
        let reason = status_parts.next().unwrap_or_default().to_string();

        let mut headers = Vec::new();
        let mut content_len = 0usize;
        for line in lines {
            if line.is_empty() {
                break;
            }
            if let Some((n, v)) = line.split_once(':') {
                let n = n.trim().to_ascii_lowercase();
                let v = v.trim().to_string();
                if n == "content-length" {
                    content_len = v.parse().unwrap_or(0);
                }
                headers.push((n, v));
            }
        }

        // HEAD replies carry a resource `Content-Length` but no body; 204/304 and
        // 1xx interim responses are likewise body-less. Reading a body here would
        // block on a keep-alive socket that never sends one.
        let bodyless = method.eq_ignore_ascii_case("HEAD")
            || status < 200
            || matches!(status, 204 | 304);
        if !bodyless {
            while self.buf.len() < end + content_len {
                if !self.fill().await {
                    break;
                }
            }
        }
        let body_end = if bodyless {
            end
        } else {
            (end + content_len).min(self.buf.len())
        };
        let body = self.buf[end..body_end].to_vec();
        self.buf.drain(..body_end);

        Response {
            status,
            reason,
            headers,
            body,
        }
    }
}

// --- lab --------------------------------------------------------------------

/// A live WebDAV listener over one shared catalog, bound to one namespace.
pub struct WebDavLab {
    pub port: u16,
    pub namespace: String,
    pub catalog: Arc<RwLock<ContainerCatalog>>,
    pub cancel: CancellationToken,
}

impl WebDavLab {
    pub fn addr(&self) -> String {
        format!("127.0.0.1:{}", self.port)
    }

    pub fn stop(&self) {
        self.cancel.cancel();
    }

    pub async fn client(&self) -> HttpClient {
        HttpClient::connect(self.port).await
    }

    /// Connect, send one request, read one response, disconnect.
    pub async fn request(&self, request: &str) -> Response {
        let mut c = self.client().await;
        c.send(request).await
    }
}

/// Boot a real `WebDavHandler` over a fresh catalog on an ephemeral port.
pub async fn boot_webdav(namespace: &str) -> WebDavLab {
    boot_webdav_with_protocol(namespace, WebDavProtocol::default()).await
}

/// Boot a real `WebDavHandler` over a fresh catalog with explicit
/// `protocols.webdav` knobs (e.g. a small `propfind_cap` for the cap cases).
pub async fn boot_webdav_with_protocol(namespace: &str, protocol: WebDavProtocol) -> WebDavLab {
    boot_webdav_over_protocol(
        Arc::new(RwLock::new(ContainerCatalog::new())),
        namespace,
        protocol,
    )
    .await
}

/// Boot a real `WebDavHandler` over an **existing** catalog (cross-node lock /
/// cross-dialect scenarios reuse the same store).
pub async fn boot_webdav_over(
    catalog: Arc<RwLock<ContainerCatalog>>,
    namespace: &str,
) -> WebDavLab {
    boot_webdav_over_protocol(catalog, namespace, WebDavProtocol::default()).await
}

/// Boot a real `WebDavHandler` over an **existing** catalog with explicit knobs.
pub async fn boot_webdav_over_protocol(
    catalog: Arc<RwLock<ContainerCatalog>>,
    namespace: &str,
    protocol: WebDavProtocol,
) -> WebDavLab {
    boot_webdav_over_limits(catalog, namespace, protocol, LimitServices::built_in()).await
}

/// Boot a real `WebDavHandler` over a fresh catalog with explicit **live limit
/// services** (022 T054: tight `max_key`/`max_value` and per-principal caps).
pub async fn boot_webdav_with_limits(namespace: &str, limit_services: LimitServices) -> WebDavLab {
    boot_webdav_over_limits(
        Arc::new(RwLock::new(ContainerCatalog::new())),
        namespace,
        WebDavProtocol::default(),
        limit_services,
    )
    .await
}

/// Boot a real `WebDavHandler` over an **existing** catalog with explicit knobs
/// **and** limit services.
pub async fn boot_webdav_over_limits(
    catalog: Arc<RwLock<ContainerCatalog>>,
    namespace: &str,
    protocol: WebDavProtocol,
    limit_services: LimitServices,
) -> WebDavLab {
    let mut handler = WebDavHandler::with_limits(Arc::clone(&catalog), limit_services);
    handler.namespace = namespace.to_string();
    handler.protocol = protocol;
    spawn_handler(handler, catalog, namespace).await
}

/// Boot a real `WebDavHandler` over an **existing** catalog with the shared
/// typed-engine capability wired for `REPORT` type ops (022 T066/T067).
pub async fn boot_webdav_over_vector(
    catalog: Arc<RwLock<ContainerCatalog>>,
    namespace: &str,
    vector: SharedVectorCapability,
) -> WebDavLab {
    let mut handler = WebDavHandler::with_limits(Arc::clone(&catalog), LimitServices::built_in());
    handler.namespace = namespace.to_string();
    handler.vector = Some(vector);
    spawn_handler(handler, catalog, namespace).await
}

/// Boot a real `WebDavHandler` with an explicit `014` credential store (US5
/// isolation/role tests). `namespace` is only the initial namespace: each
/// connection is rebound to the credential's namespace at authentication.
pub async fn boot_webdav_with_credentials(
    namespace: &str,
    credentials: Arc<WebDavCredentialStore>,
) -> WebDavLab {
    let catalog = Arc::new(RwLock::new(ContainerCatalog::new()));
    let mut handler = WebDavHandler::with_limits(Arc::clone(&catalog), LimitServices::built_in());
    handler.namespace = namespace.to_string();
    handler.credentials = credentials;
    spawn_handler(handler, catalog, namespace).await
}

/// Bind an ephemeral loopback port and serve `handler` until cancelled.
async fn spawn_handler(
    handler: WebDavHandler,
    catalog: Arc<RwLock<ContainerCatalog>>,
    namespace: &str,
) -> WebDavLab {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind webdav harness");
    let port = listener.local_addr().unwrap().port();
    let cancel = CancellationToken::new();
    let handler = Arc::new(handler);

    let c = cancel.clone();
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = c.cancelled() => break,
                accepted = listener.accept() => {
                    let Ok((sock, _)) = accepted else { break };
                    let h = Arc::clone(&handler);
                    let cc = c.child_token();
                    tokio::spawn(async move { h.serve(sock, cc).await; });
                }
            }
        }
    });

    WebDavLab {
        port,
        namespace: namespace.to_string(),
        catalog,
        cancel,
    }
}

/// Two handlers over **one** catalog (US3 cross-node lock / US6 cross-dialect).
pub async fn two_handlers_one_catalog(namespace: &str) -> (WebDavLab, WebDavLab) {
    let catalog = Arc::new(RwLock::new(ContainerCatalog::new()));
    let a = boot_webdav_over(Arc::clone(&catalog), namespace).await;
    let b = boot_webdav_over(Arc::clone(&catalog), namespace).await;
    (a, b)
}

// --- helpers ----------------------------------------------------------------

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .position(|w| w == needle)
}

fn md5_hex(data: &[u8]) -> String {
    use md5::{Digest as _, Md5};
    hex::encode(Md5::digest(data))
}

fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] =
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((n >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(n & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}
