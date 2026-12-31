//! Elasticsearch HTTP/1.1 wire handler (Basic auth, 023 route tree).
//!
//! The connection loop owns framing only: [`RequestParser`] turns bytes into a
//! [`ParsedRequest`], [`crate::router::route_http`] resolves and gates the route,
//! [`crate::router::finalize`] applies `pretty`/`filter_path`, and
//! [`crate::http::response::frame`] writes the status line, headers and body.
//! Status phrases, `Allow`, `Content-Encoding` and keep-alive therefore have one
//! implementation rather than a second copy in the loop.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

use spacestorage_compat::{DialectProfile, LimitServices};
use spacestorage_protocol_core::{
    default_timeout, peek_signature, ProtocolFamily, MismatchRefusal,
};
use spacestorage_query::capability::SharedVectorCapability;
use spacestorage_search::index::IndexEngine;
use spacestorage_search::security::{CredentialKind, SecurityModel};
use spacestorage_search::{SearchOptions, SyncMode};
use spacestorage_types::ContainerCatalog;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio_util::sync::CancellationToken;

use crate::dispatch::SessionState;
use crate::http::compression::{accepts_gzip, decode_request};
use crate::http::errors::HttpError;
use crate::http::request::{HttpLimits, ParseState, ParsedRequest, RequestParser};
use crate::http::response::{frame, FrameOptions};
use crate::http::{check_accept, check_content_type, header_map};
use crate::router::{self, QueryParams};
use crate::routes::{error_reply, RouteReply};

/// A unique demo data directory per handler so parallel tests never share a
/// shard tree.
static DEMO_SEQ: AtomicU64 = AtomicU64::new(0);

pub struct ElasticsearchHandler {
    pub catalog: Arc<RwLock<ContainerCatalog>>,
    pub profile: DialectProfile,
    pub namespace: String,
    pub limit_services: LimitServices,
    pub tenancy: Option<Arc<spacestorage_tenancy::Tenancy>>,
    /// Wired vector capability (020 T108).
    pub vector: Option<SharedVectorCapability>,
    /// The 023 search engine; `None` makes every route answer `503`
    /// `search_engine_unavailable`.
    pub search: Option<Arc<IndexEngine>>,
    /// Why the engine is absent (`023` T065). The refusal names it instead of
    /// claiming a generic fault.
    pub search_absent_reason: Option<String>,
    /// The Increment-10 security model (`T187`). When absent the handler keeps
    /// the historical `demo:demo` compatibility credential (no identity store
    /// is wired into the node yet); when present no route accepts `demo:demo`.
    pub security: Option<Arc<SecurityModel>>,
    demo_data_dir: Option<PathBuf>,
    /// Awaited before each request (`031` FR-009).
    pub identity_refresh: Option<IdentityRefresh>,
    /// `031` FR-027: close an idle keep-alive connection.
    pub idle_timeout: std::time::Duration,
    /// `031` FR-027: configurable HTTP body cap.
    pub max_body_bytes: usize,
}

const DEFAULT_IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2 * 60);

/// Awaited cluster-identity refresh installed by the node adapter.
pub type IdentityRefresh = std::sync::Arc<
    dyn Fn() -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>
        + Send
        + Sync,
>;

impl Drop for ElasticsearchHandler {
    fn drop(&mut self) {
        if let Some(dir) = self.demo_data_dir.take() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

impl ElasticsearchHandler {
    /// A handler with a private, fully registered search engine rooted in a
    /// unique temporary directory. The catalog passed here stays the one the
    /// legacy `dispatch` path sees, exactly as before.
    pub fn with_demo(catalog: Arc<RwLock<ContainerCatalog>>) -> Self {
        let mut handler = Self::with_limits(catalog, LimitServices::built_in());
        handler.demo_data_dir = Some(unique_demo_dir());
        let dir = handler.demo_data_dir.as_ref().expect("just set");
        if let Err(error) = std::fs::create_dir_all(dir) {
            tracing::warn!(%error, "demo search dir could not be created");
        }
        let engine = IndexEngine::new(
            SearchOptions::rooted_at(dir),
            Arc::new(std::sync::RwLock::new(
                ContainerCatalog::complete_product(),
            )),
            "demo",
            format!("spacestorage-demo-{}", std::process::id()),
            SyncMode::Fdatasync,
        );
        handler.search = Some(Arc::new(engine));
        handler
    }

    pub fn with_limits(catalog: Arc<RwLock<ContainerCatalog>>, limit_services: LimitServices) -> Self {
        Self {
            catalog,
            profile: DialectProfile::HandlersComplete,
            namespace: "demo".into(),
            limit_services,
            tenancy: None,
            vector: None,
            search: None,
            search_absent_reason: None,
            security: None,
            demo_data_dir: None,
            identity_refresh: None,
            idle_timeout: DEFAULT_IDLE_TIMEOUT,
            max_body_bytes: crate::http::request::DEFAULT_BODY_LIMIT,
        }
    }

    /// Bind this listener to the cluster starter/declared namespace (`031` FR-009).
    pub fn with_namespace(mut self, namespace: impl Into<String>) -> Self {
        self.namespace = namespace.into();
        self
    }

    pub fn with_identity_refresh(mut self, refresh: IdentityRefresh) -> Self {
        self.identity_refresh = Some(refresh);
        self
    }

    pub fn with_idle_timeout(mut self, idle_timeout: std::time::Duration) -> Self {
        self.idle_timeout = idle_timeout;
        self
    }

    pub fn with_max_body_bytes(mut self, max_body_bytes: usize) -> Self {
        self.max_body_bytes = max_body_bytes;
        self
    }

    /// Wire a shared search engine into every connection of this handler.
    pub fn with_search(mut self, engine: Arc<IndexEngine>) -> Self {
        self.search = Some(engine);
        self.search_absent_reason = None;
        self
    }

    /// Record why this node has no search engine (`023` T065). The handler then
    /// refuses every route with `503 search_engine_unavailable` naming `reason`.
    pub fn with_search_refusal(mut self, reason: impl Into<String>) -> Self {
        self.search = None;
        self.search_absent_reason = Some(reason.into());
        self
    }

    pub fn with_tenancy(mut self, tenancy: Arc<spacestorage_tenancy::Tenancy>) -> Self {
        self.tenancy = Some(tenancy);
        self
    }

    pub fn with_vector(mut self, vector: SharedVectorCapability) -> Self {
        self.vector = Some(vector);
        self
    }

    /// Wire the Increment-10 security model (`T187`). With a model present the
    /// handler resolves Basic/bearer/API-key credentials through the shared
    /// `014` stores and refuses `demo:demo`.
    pub fn with_security(mut self, security: Arc<SecurityModel>) -> Self {
        self.security = Some(security);
        self
    }

    pub async fn serve<S>(&self, stream: S, cancel: CancellationToken)
    where
        S: AsyncRead + AsyncWrite + Unpin + Send,
    {
        let (mut reader, mut writer) = tokio::io::split(stream);

        let peeked = match peek_signature(
            &mut reader,
            ProtocolFamily::Elasticsearch,
            default_timeout(),
        )
        .await
        {
            Ok(peeked) => peeked,
            Err((_err, refusal)) => {
                let _ = write_mismatch(&mut writer, &refusal).await;
                return;
            }
        };

        let mut session = SessionState {
            catalog: Arc::clone(&self.catalog),
            namespace: self.namespace.clone(),
            profile: self.profile,
            limit_services: self.limit_services.clone(),
            principal_hold: None,
            tenancy: self.tenancy.clone(),
            connection_quota: None,
            principal: None,
            vector: self.vector.clone(),
            search: self.search.clone(),
            search_absent_reason: self.search_absent_reason.clone(),
            security: self.security.clone(),
            security_principal: None,
            current_task: None,
            max_body_bytes: self.max_body_bytes,
        };

        let limits = HttpLimits {
            max_body_bytes: self.max_body_bytes,
            ..HttpLimits::default()
        };
        let mut parser = RequestParser::new(limits);
        if parser.feed(&peeked).is_err() {
            let _ = write_transport_error(&mut writer, HttpError::header_fields_too_large(
                limits.max_header_bytes,
            ))
            .await;
            return;
        }

        let idle_timeout = self.idle_timeout;
        let mut idle_deadline = tokio::time::Instant::now() + idle_timeout;
        loop {
            let request = loop {
                if cancel.is_cancelled() {
                    return;
                }
                match parser.poll() {
                    ParseState::Complete(request, consumed) => {
                        parser.consume(consumed);
                        break request;
                    }
                    ParseState::BadRequest(error) => {
                        let _ = write_transport_error(&mut writer, error).await;
                        return;
                    }
                    ParseState::NeedMore => {
                        if parser.expects_continue() {
                            if writer
                                .write_all(b"HTTP/1.1 100 Continue\r\n\r\n")
                                .await
                                .is_err()
                            {
                                return;
                            }
                            parser.mark_continue_sent();
                            continue;
                        }
                    }
                }

                let mut chunk = [0u8; 16 * 1024];
                let read = tokio::select! {
                    _ = cancel.cancelled() => return,
                    _ = tokio::time::sleep_until(idle_deadline) => return,
                    read = reader.read(&mut chunk) => read,
                };
                match read {
                    Ok(0) => return,
                    Ok(n) => {
                        if let Err(error) = parser.feed(&chunk[..n]) {
                            let _ = write_transport_error(&mut writer, error).await;
                            return;
                        }
                    }
                    Err(_) => return,
                }
            };
            idle_deadline = tokio::time::Instant::now() + idle_timeout;

            if let Some(refresh) = self.identity_refresh.as_ref() {
                refresh().await;
            }
            let (bytes, close) = respond(&mut session, request).await;
            if writer.write_all(&bytes).await.is_err() {
                return;
            }
            if writer.flush().await.is_err() || close {
                return;
            }
        }
    }
}

fn unique_demo_dir() -> PathBuf {
    let seq = DEMO_SEQ.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!(
        "spacestorage-es-demo-{}-{}",
        std::process::id(),
        seq
    ))
}

/// Run one complete request through the route tree and frame the answer.
async fn respond(session: &mut SessionState, mut request: ParsedRequest) -> (Vec<u8>, bool) {
    let headers = header_map(&request.headers);
    let params = QueryParams::parse(request.query.as_deref()).unwrap_or_default();
    let keep_alive = if request.http_10 {
        headers
            .get("connection")
            .is_some_and(|value| value.eq_ignore_ascii_case("keep-alive"))
    } else {
        !headers
            .get("connection")
            .is_some_and(|value| value.eq_ignore_ascii_case("close"))
    };
    let head = request.method.eq_ignore_ascii_case("HEAD");
    let options = FrameOptions {
        keep_alive,
        head,
        http_10: request.http_10,
        opaque_id: headers.get("x-opaque-id").cloned(),
        compression: true,
        accepts_gzip: accepts_gzip(&headers),
        pretty: params.pretty(),
        error_trace: params.error_trace(),
    };
    let close = !keep_alive;

    let render = |reply: RouteReply| {
        let response = router::finalize(reply, &params);
        frame(response, &options)
    };

    let (user, namespace, principal) = match session.security.clone() {
        Some(model) => match model.authenticate(&headers) {
            Ok(principal) => {
                if let Some(tenancy) = model.tenancy() {
                    let namespace_provisioned = {
                        let registry = tenancy.registry.lock();
                        registry.get_by_name(session.namespace.as_str()).is_some()
                    };
                    if !namespace_provisioned {
                        return (
                            render(error_reply(
                                HttpError::forbidden(format!(
                                    "namespace [{}] is not provisioned",
                                    session.namespace
                                )),
                                &params,
                            )),
                            close,
                        );
                    }
                    let enabled_tenants = {
                        let registry = tenancy.registry.lock();
                        registry
                            .get_by_name(session.namespace.as_str())
                            .map(|record| {
                                model
                                    .principals()
                                    .enabled_tenant_count_for_namespace(record.id)
                            })
                            .unwrap_or(0)
                    };
                    if enabled_tenants == 0 {
                        return (
                            render(error_reply(
                                HttpError::forbidden(format!(
                                    "namespace [{}] has no provisioned tenant principal",
                                    session.namespace
                                )),
                                &params,
                            )),
                            close,
                        );
                    }
                    let bound_namespace = match principal.kind {
                        CredentialKind::Basic => {
                            let binding = model
                                .principals()
                                .get(&principal.login)
                                .and_then(|record| record.namespace_binding);
                            binding.and_then(|id| {
                                let registry = tenancy.registry.lock();
                                registry.get_by_id(id).map(|record| record.name.clone())
                            })
                        }
                        CredentialKind::Bearer | CredentialKind::ApiKey => principal
                            .access_key
                            .as_deref()
                            .and_then(|id| model.keys().lookup(id))
                            .and_then(|record| record.namespace),
                    };
                    if bound_namespace.as_deref() != Some(session.namespace.as_str()) {
                        return (
                            render(error_reply(
                                HttpError::forbidden(format!(
                                    "credential is not bound to namespace [{}]",
                                    session.namespace
                                )),
                                &params,
                            )),
                            close,
                        );
                    }
                }
                (
                    principal.login.clone(),
                    session.namespace.clone(),
                    Some(principal),
                )
            }
            Err(error) => {
                return (
                    render(error_reply(HttpError::security(error.reason), &params)),
                    close,
                )
            }
        },
        None => match authenticate(&headers) {
            Ok((user, namespace)) => (user, namespace, None),
            Err(error) => return (render(error_reply(error, &params)), close),
        },
    };
    session.namespace = namespace;
    session.security_principal = principal;

    if session.connection_quota.is_none() {
        match spacestorage_tenancy::bind_namespace_session_with_admin(
            false,
            session.tenancy.as_ref(),
            &user,
            session.namespace.as_str(),
        ) {
            Ok(hold) => session.connection_quota = hold,
            Err(error) => {
                return (
                    render(error_reply(HttpError::forbidden(error.to_string()), &params)),
                    close,
                )
            }
        }
    }
    if session.principal_hold.is_none() {
        match session.limit_services.try_hold_principal(&user) {
            Ok(hold) => {
                session.principal_hold = Some(hold);
                session.principal = Some(user.clone());
            }
            Err(error) => {
                return (
                    render(error_reply(
                        HttpError::rejected(error.to_string(), 1),
                        &params,
                    )),
                    close,
                )
            }
        }
    } else if session.principal.is_none() {
        session.principal = Some(user.clone());
    }

    if let Err(error) = check_accept(&headers) {
        return (render(error_reply(error, &params)), close);
    }
    if let Err(error) = check_content_type(&headers) {
        return (render(error_reply(error, &params)), close);
    }
    match decode_request(&headers, &request.body, session.max_body_bytes) {
        Ok(Some(decoded)) => request.body = decoded,
        Ok(None) => {}
        Err(error) => return (render(error_reply(error, &params)), close),
    }
    let body_limit = session.max_body_bytes;
    if request.body.len() > body_limit {
        return (
            render(error_reply(
                HttpError::content_too_long(request.body.len(), body_limit),
                &params,
            )),
            close,
        );
    }

    let reply = router::route_http(session, &request).await;
    (render(reply), close)
}

/// Frame a transport-level refusal (bad framing, oversize headers) as the
/// documented error envelope and close the connection.
async fn write_transport_error<W: AsyncWrite + Unpin>(
    writer: &mut W,
    error: HttpError,
) -> std::io::Result<()> {
    let reply = error_reply(error, &QueryParams::default());
    let response = router::finalize(reply, &QueryParams::default());
    let bytes = frame(
        response,
        &FrameOptions {
            keep_alive: false,
            ..FrameOptions::default()
        },
    );
    writer.write_all(&bytes).await?;
    writer.flush().await
}

async fn write_mismatch<W: AsyncWrite + Unpin>(
    w: &mut W,
    refusal: &MismatchRefusal,
) -> std::io::Result<()> {
    w.write_all(&refusal.body).await?;
    w.flush().await
}

/// Returns `(principal_id, namespace)` on success.
fn authenticate(headers: &HashMap<String, String>) -> Result<(String, String), HttpError> {
    let auth = headers
        .get("authorization")
        .ok_or_else(security_unauthorized)?;
    let token = auth
        .strip_prefix("Basic ")
        .or_else(|| auth.strip_prefix("basic "))
        .ok_or_else(security_unauthorized)?;
    let decoded = base64_decode(token.trim()).map_err(|_| security_unauthorized())?;
    let creds = String::from_utf8(decoded).map_err(|_| security_unauthorized())?;
    let (user, secret) = creds.split_once(':').ok_or_else(security_unauthorized)?;
    if user == "demo" && secret == "demo" {
        Ok((user.to_string(), "demo".into()))
    } else {
        Err(security_unauthorized())
    }
}

fn security_unauthorized() -> HttpError {
    HttpError::security("missing authentication credentials for REST request")
}

fn base64_decode(s: &str) -> Result<Vec<u8>, ()> {
    fn val(c: u8) -> Result<u8, ()> {
        match c {
            b'A'..=b'Z' => Ok(c - b'A'),
            b'a'..=b'z' => Ok(c - b'a' + 26),
            b'0'..=b'9' => Ok(c - b'0' + 52),
            b'+' => Ok(62),
            b'/' => Ok(63),
            _ => Err(()),
        }
    }
    let bytes: Vec<u8> = s.bytes().filter(|b| *b != b'=' && !b.is_ascii_whitespace()).collect();
    let mut out = Vec::new();
    for chunk in bytes.chunks(4) {
        if chunk.len() < 2 {
            return Err(());
        }
        let a = val(chunk[0])? as u32;
        let b = val(chunk[1])? as u32;
        let c = if chunk.len() > 2 { val(chunk[2])? as u32 } else { 0 };
        let d = if chunk.len() > 3 { val(chunk[3])? as u32 } else { 0 };
        let n = (a << 18) | (b << 12) | (c << 6) | d;
        out.push((n >> 16) as u8);
        if chunk.len() > 2 {
            out.push((n >> 8) as u8);
        }
        if chunk.len() > 3 {
            out.push(n as u8);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::io::DuplexStream;

    const AUTH: &str = "Authorization: Basic ZGVtbzpkZW1v\r\n";

    fn spawn(handler: ElasticsearchHandler) -> DuplexStream {
        let (client, server) = tokio::io::duplex(1 << 20);
        tokio::spawn(async move {
            handler.serve(server, CancellationToken::new()).await;
        });
        client
    }

    async fn read_frame(client: &mut DuplexStream, buf: &mut Vec<u8>, body: bool) -> String {
        loop {
            if let Some(header_end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&buf[..header_end]).into_owned();
                let length = head
                    .lines()
                    .find_map(|line| {
                        line.to_ascii_lowercase()
                            .strip_prefix("content-length:")
                            .and_then(|value| value.trim().parse::<usize>().ok())
                    })
                    .unwrap_or(0);
                let total = header_end + 4 + if body { length } else { 0 };
                if buf.len() >= total {
                    let frame = String::from_utf8_lossy(&buf[..total]).into_owned();
                    buf.drain(..total);
                    return frame;
                }
            }
            let mut chunk = [0u8; 8192];
            let n = client.read(&mut chunk).await.expect("read");
            assert!(n > 0, "unexpected eof");
            buf.extend_from_slice(&chunk[..n]);
        }
    }

    async fn read_headers(client: &mut DuplexStream, buf: &mut Vec<u8>) -> String {
        loop {
            if let Some(header_end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&buf[..header_end + 4]).into_owned();
                buf.drain(..header_end + 4);
                return head;
            }
            let mut chunk = [0u8; 4096];
            let n = client.read(&mut chunk).await.expect("read");
            assert!(n > 0, "unexpected eof");
            buf.extend_from_slice(&chunk[..n]);
        }
    }

    fn body_of(frame: &str) -> &str {
        frame.split_once("\r\n\r\n").map(|(_, body)| body).unwrap_or("")
    }

    async fn send(
        client: &mut DuplexStream,
        buf: &mut Vec<u8>,
        request: &str,
    ) -> String {
        client.write_all(request.as_bytes()).await.unwrap();
        read_frame(client, buf, true).await
    }

    async fn create_index(client: &mut DuplexStream, buf: &mut Vec<u8>, name: &str) {
        let response = send(
            client,
            buf,
            &format!(
                "PUT /{name} HTTP/1.1\r\nHost: localhost\r\n{AUTH}Content-Length: 0\r\n\r\n"
            ),
        )
        .await;
        assert!(response.contains("200 OK"), "{response}");
    }

    #[tokio::test]
    async fn os_http_root_info_band() {
        let mut client = spawn(ElasticsearchHandler::with_demo(Arc::new(RwLock::new(
            ContainerCatalog::new(),
        ))));
        let mut buf = Vec::new();
        let response = send(
            &mut client,
            &mut buf,
            &format!("GET / HTTP/1.1\r\nHost: localhost\r\n{AUTH}Content-Length: 0\r\n\r\n"),
        )
        .await;
        assert!(response.contains("200 OK"), "{response}");
        assert!(response.contains("\"number\":\"2.11.0\""), "{response}");
        assert!(response.contains("\"distribution\":\"opensearch\""), "{response}");
        assert!(!response.contains("lucene_version"), "{response}");
        assert!(!response.contains("\"cluster_uuid\":\"demo\""), "{response}");
        assert!(response.contains("You Know, for Search"), "{response}");
    }

    #[tokio::test]
    async fn os_http_head_matches_get() {
        let mut client = spawn(ElasticsearchHandler::with_demo(Arc::new(RwLock::new(
            ContainerCatalog::new(),
        ))));
        let mut buf = Vec::new();
        let get = send(
            &mut client,
            &mut buf,
            &format!(
                "GET / HTTP/1.1\r\nHost: localhost\r\n{AUTH}Content-Length: 0\r\nConnection: keep-alive\r\n\r\n"
            ),
        )
        .await;
        client
            .write_all(
                format!(
                    "HEAD / HTTP/1.1\r\nHost: localhost\r\n{AUTH}Content-Length: 0\r\nConnection: close\r\n\r\n"
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        let head = read_frame(&mut client, &mut buf, false).await;
        assert!(head.starts_with("HTTP/1.1 200 OK"), "{head}");
        let get_headers = get.split("\r\n\r\n").next().unwrap();
        let head_headers = head.split("\r\n\r\n").next().unwrap();
        assert_eq!(
            header_value(get_headers, "content-length"),
            header_value(head_headers, "content-length")
        );
        assert!(!body_of(&head).contains("You Know"), "HEAD returned a body");
    }

    fn header_value<'a>(head: &'a str, name: &str) -> Option<&'a str> {
        head.lines().find_map(|line| {
            line.to_ascii_lowercase()
                .strip_prefix(&format!("{name}:"))
                .map(|_| line.split_once(':').unwrap().1.trim())
        })
    }

    #[tokio::test]
    async fn os_http_chunked_bulk() {
        let mut client = spawn(ElasticsearchHandler::with_demo(Arc::new(RwLock::new(
            ContainerCatalog::new(),
        ))));
        let mut buf = Vec::new();
        create_index(&mut client, &mut buf, "docs").await;

        let ndjson = "{\"index\":{\"_id\":\"1\"}}\n{\"title\":\"chunk\"}\n";
        let (a, b) = ndjson.split_at(15);
        let chunked = format!(
            "{:x};ext=1\r\n{a}\r\n{:x}\r\n{b}\r\n0\r\nX-Trailer: y\r\n\r\n",
            a.len(),
            b.len()
        );
        let request = format!(
            "POST /docs/_bulk HTTP/1.1\r\nHost: localhost\r\n{AUTH}\
             Content-Type: application/x-ndjson\r\nTransfer-Encoding: chunked\r\n\
             Connection: close\r\n\r\n{chunked}"
        );
        let response = send(&mut client, &mut buf, &request).await;
        assert!(response.contains("200 OK"), "{response}");
        assert!(response.contains("\"errors\":false"), "{response}");
        assert!(response.contains("\"result\":\"created\""), "{response}");
    }

    #[tokio::test]
    async fn os_http_gzip_request() {
        use std::io::Write;
        let mut client = spawn(ElasticsearchHandler::with_demo(Arc::new(RwLock::new(
            ContainerCatalog::new(),
        ))));
        let mut buf = Vec::new();
        create_index(&mut client, &mut buf, "docs").await;

        let ndjson = b"{\"index\":{\"_id\":\"gz\"}}\n{\"title\":\"gzip\"}\n".to_vec();
        let mut encoder =
            flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(&ndjson).unwrap();
        let encoded = encoder.finish().unwrap();
        let mut request = format!(
            "POST /docs/_bulk HTTP/1.1\r\nHost: localhost\r\n{AUTH}\
             Content-Type: application/x-ndjson\r\nContent-Encoding: gzip\r\n\
             Content-Length: {}\r\nConnection: close\r\n\r\n",
            encoded.len()
        )
        .into_bytes();
        request.extend_from_slice(&encoded);
        client.write_all(&request).await.unwrap();
        let response = read_frame(&mut client, &mut buf, true).await;
        assert!(response.contains("200 OK"), "{response}");
        assert!(response.contains("\"errors\":false"), "{response}");
    }

    #[tokio::test]
    async fn os_http_gzip_response() {
        let mut client = spawn(ElasticsearchHandler::with_demo(Arc::new(RwLock::new(
            ContainerCatalog::new(),
        ))));
        let mut buf = Vec::new();
        let mut properties = serde_json::Map::new();
        for index in 0..80 {
            properties.insert(
                format!("field_{index}"),
                serde_json::json!({ "type": "keyword" }),
            );
        }
        let body = serde_json::json!({
            "mappings": { "properties": properties }
        })
        .to_string();
        let create = format!(
            "PUT /big HTTP/1.1\r\nHost: localhost\r\n{AUTH}Content-Type: application/json\r\n\
             Content-Length: {}\r\nConnection: keep-alive\r\n\r\n{body}",
            body.len()
        );
        assert!(send(&mut client, &mut buf, &create).await.contains("200 OK"));

        let response = send(
            &mut client,
            &mut buf,
            &format!(
                "GET /big HTTP/1.1\r\nHost: localhost\r\n{AUTH}Accept-Encoding: gzip\r\n\
                 Content-Length: 0\r\nConnection: close\r\n\r\n"
            ),
        )
        .await;
        assert!(response.contains("200 OK"), "{response}");
        assert!(response.contains("Content-Encoding: gzip"), "{response}");
        assert!(response.contains("Vary: Accept-Encoding"), "{response}");
    }

    #[tokio::test]
    async fn os_http_expect_100_continue() {
        let mut client = spawn(ElasticsearchHandler::with_demo(Arc::new(RwLock::new(
            ContainerCatalog::new(),
        ))));
        let mut buf = Vec::new();
        create_index(&mut client, &mut buf, "docs").await;

        let body = "{\"index\":{\"_id\":\"2\"}}\n{\"title\":\"continue\"}\n";
        client
            .write_all(
                format!(
                    "POST /docs/_bulk HTTP/1.1\r\nHost: localhost\r\n{AUTH}\
                     Content-Type: application/x-ndjson\r\nExpect: 100-continue\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        let interim = read_headers(&mut client, &mut buf).await;
        assert!(interim.starts_with("HTTP/1.1 100 Continue"), "{interim}");

        client.write_all(body.as_bytes()).await.unwrap();
        let response = read_frame(&mut client, &mut buf, true).await;
        assert!(response.contains("200 OK"), "{response}");
        assert!(response.contains("\"errors\":false"), "{response}");
    }

    #[tokio::test]
    async fn os_http_pipelining_order() {
        let mut client = spawn(ElasticsearchHandler::with_demo(Arc::new(RwLock::new(
            ContainerCatalog::new(),
        ))));
        let mut buf = Vec::new();
        let first = format!(
            "GET / HTTP/1.1\r\nHost: localhost\r\n{AUTH}Content-Length: 0\r\nConnection: keep-alive\r\n\r\n"
        );
        let second = format!(
            "GET /_cat HTTP/1.1\r\nHost: localhost\r\n{AUTH}Content-Length: 0\r\nConnection: close\r\n\r\n"
        );
        client
            .write_all(format!("{first}{second}").as_bytes())
            .await
            .unwrap();
        let one = read_frame(&mut client, &mut buf, true).await;
        let two = read_frame(&mut client, &mut buf, true).await;
        assert!(one.contains("cluster_uuid"), "{one}");
        assert!(!one.contains("/_cat/indices"), "{one}");
        assert!(two.contains("/_cat/indices"), "{two}");
    }

    #[tokio::test]
    async fn os_http_method_not_allowed_allow() {
        let mut client = spawn(ElasticsearchHandler::with_demo(Arc::new(RwLock::new(
            ContainerCatalog::new(),
        ))));
        let mut buf = Vec::new();
        let response = send(
            &mut client,
            &mut buf,
            &format!(
                "DELETE / HTTP/1.1\r\nHost: localhost\r\n{AUTH}Content-Length: 0\r\nConnection: close\r\n\r\n"
            ),
        )
        .await;
        assert!(response.contains("405 Method Not Allowed"), "{response}");
        assert!(response.contains("Allow: GET, HEAD"), "{response}");
    }

    #[tokio::test]
    async fn os_http_unsupported_media_type() {
        let mut client = spawn(ElasticsearchHandler::with_demo(Arc::new(RwLock::new(
            ContainerCatalog::new(),
        ))));
        let mut buf = Vec::new();
        let response = send(
            &mut client,
            &mut buf,
            &format!(
                "POST /_bulk HTTP/1.1\r\nHost: localhost\r\n{AUTH}Content-Type: text/plain\r\n\
                 Content-Length: 2\r\nConnection: close\r\n\r\n{{}}"
            ),
        )
        .await;
        assert!(response.contains("415 Unsupported Media Type"), "{response}");
        assert!(response.contains("unsupported_media_type"), "{response}");
        assert!(response.contains("application/json"), "{response}");
    }

    #[tokio::test]
    async fn os_http_body_too_large() {
        let mut client = spawn(ElasticsearchHandler::with_demo(Arc::new(RwLock::new(
            ContainerCatalog::new(),
        ))));
        let mut buf = Vec::new();
        client
            .write_all(
                format!(
                    "POST /_bulk HTTP/1.1\r\nHost: localhost\r\n{AUTH}\
                     Content-Length: 16777217\r\nConnection: close\r\n\r\n"
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        let response = read_frame(&mut client, &mut buf, true).await;
        assert!(response.contains("413 Payload Too Large"), "{response}");
        assert!(response.contains("content_too_long"), "{response}");
    }

    #[tokio::test]
    async fn os_http_error_reason_phrase() {
        let mut client = spawn(ElasticsearchHandler::with_demo(Arc::new(RwLock::new(
            ContainerCatalog::new(),
        ))));
        let mut buf = Vec::new();
        let response = send(
            &mut client,
            &mut buf,
            &format!(
                "GET /nope/_unknown HTTP/1.1\r\nHost: localhost\r\n{AUTH}Content-Length: 0\r\nConnection: close\r\n\r\n"
            ),
        )
        .await;
        assert!(response.contains("404 Not Found"), "{response}");
        assert!(!response.contains("404 Error"), "{response}");
        assert!(response.contains("index_not_found_exception"), "{response}");
    }

    #[tokio::test]
    async fn os_http_filter_path() {
        let mut client = spawn(ElasticsearchHandler::with_demo(Arc::new(RwLock::new(
            ContainerCatalog::new(),
        ))));
        let mut buf = Vec::new();
        let response = send(
            &mut client,
            &mut buf,
            &format!(
                "GET /?filter_path=version.number HTTP/1.1\r\nHost: localhost\r\n{AUTH}\
                 Content-Length: 0\r\nConnection: close\r\n\r\n"
            ),
        )
        .await;
        assert!(response.contains("200 OK"), "{response}");
        let body = body_of(&response);
        assert!(body.contains("\"version\":{\"number\":\"2.11.0\"}"), "{body}");
        assert!(!body.contains("cluster_uuid"), "{body}");
        assert!(!body.contains("tagline"), "{body}");
    }

    #[tokio::test]
    async fn http_smoke_create_index_search() {
        let mut client = spawn(ElasticsearchHandler::with_demo(Arc::new(RwLock::new(
            ContainerCatalog::new(),
        ))));
        let mut buf = Vec::new();
        let create = send(
            &mut client,
            &mut buf,
            &format!("PUT /docs HTTP/1.1\r\nHost: localhost\r\n{AUTH}Content-Length: 0\r\n\r\n"),
        )
        .await;
        assert!(create.contains("200 OK"), "{create}");
        assert!(create.contains("\"acknowledged\":true"), "{create}");

        let index = send(
            &mut client,
            &mut buf,
            &format!(
                "PUT /docs/_doc/1?refresh=true HTTP/1.1\r\nHost: localhost\r\n{AUTH}Content-Length: 17\r\n\r\n{{\"title\":\"hello\"}}"
            ),
        )
        .await;
        assert!(index.contains("201 Created"), "{index}");
        assert!(index.contains("\"result\":\"created\""), "{index}");

        let search = send(
            &mut client,
            &mut buf,
            &format!(
                "POST /docs/_search HTTP/1.1\r\nHost: localhost\r\n{AUTH}Content-Length: 37\r\n\
                 Connection: close\r\n\r\n{{\"query\":{{\"match\":{{\"title\":\"hello\"}}}}}}"
            ),
        )
        .await;
        assert!(search.contains("\"hits\""), "{search}");
        assert!(search.contains("hello"), "{search}");
    }

    #[tokio::test]
    async fn get_root_and_unauthorized() {
        let mut client = spawn(ElasticsearchHandler::with_demo(Arc::new(RwLock::new(
            ContainerCatalog::new(),
        ))));
        let mut buf = Vec::new();
        let root = send(
            &mut client,
            &mut buf,
            &format!(
                "GET / HTTP/1.1\r\nHost: localhost\r\n{AUTH}Content-Length: 0\r\nConnection: keep-alive\r\n\r\n"
            ),
        )
        .await;
        assert!(root.contains("2.11.0"), "{root}");
        assert!(root.contains("opensearch"), "{root}");
        assert!(!root.contains("lucene_version"), "{root}");
        assert!(root.contains("You Know, for Search"), "{root}");

        let (mut client2, server2) = tokio::io::duplex(8192);
        let handler2 = ElasticsearchHandler::with_demo(Arc::new(RwLock::new(
            ContainerCatalog::new(),
        )));
        tokio::spawn(async move {
            handler2.serve(server2, CancellationToken::new()).await;
        });
        let mut buf2 = Vec::new();
        let response = send(
            &mut client2,
            &mut buf2,
            "GET / HTTP/1.1\r\nHost: x\r\nContent-Length: 0\r\n\r\n",
        )
        .await;
        assert!(response.contains("401"), "{response}");
        assert!(response.contains("security_exception"), "{response}");
        assert!(
            response.contains("WWW-Authenticate: Basic realm=\"SpaceStorage\""),
            "{response}"
        );
    }

    #[tokio::test]
    async fn redis_bytes_refused_on_serve() {
        let handler = ElasticsearchHandler::with_demo(Arc::new(RwLock::new(
            ContainerCatalog::new(),
        )));
        let (mut client, server) = tokio::io::duplex(4096);
        tokio::spawn(async move {
            handler.serve(server, CancellationToken::new()).await;
        });

        client
            .write_all(b"*1\r\n$4\r\nPING\r\n")
            .await
            .unwrap();
        let mut buf = Vec::new();
        let response = read_frame(&mut client, &mut buf, true).await;
        assert!(response.contains("400 Bad Request"), "{response}");
        assert!(response.contains("protocol mismatch"), "{response}");
    }

    #[test]
    fn dispatch_api_still_exported() {
        use crate::dispatch::dispatch;
        let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
        let mut s = SessionState::demo(cat);
        assert!(matches!(
            dispatch(&mut s, "CREATE_INDEX", &["docs"]),
            crate::dispatch::EsReply::Ok(_)
        ));
    }

    #[test]
    fn with_search_wires_the_engine() {
        let dir = unique_demo_dir();
        let engine = IndexEngine::new(
            SearchOptions::rooted_at(&dir),
            Arc::new(std::sync::RwLock::new(
                ContainerCatalog::complete_product(),
            )),
            "demo",
            "node",
            SyncMode::Fdatasync,
        );
        let handler = ElasticsearchHandler::with_demo(Arc::new(RwLock::new(
            ContainerCatalog::new(),
        )))
        .with_search(Arc::new(engine));
        assert!(handler.search.is_some());
        let _ = std::fs::remove_dir_all(dir);
    }
}
