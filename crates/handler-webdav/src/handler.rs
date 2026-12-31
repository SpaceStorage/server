//! Async WebDAV HTTP/1.1 serve loop (022 T027): keep-alive, chunked request
//! bodies, `Expect: 100-continue`, the 1 s request-line guard, and streaming
//! large `PUT`/`GET` through the shared staged object path (FR-012/FR-060/
//! FR-062/FR-063).

use std::io;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use spacestorage_commit::CommitService;
use spacestorage_authz::PrincipalStore;
use spacestorage_compat::{DialectProfile, LimitServices};
use spacestorage_protocol_core::{
    ProtocolFamily, SignatureError, default_timeout, peek_signature_bounded,
};
use spacestorage_query::SharedTimeseriesOps;
use spacestorage_query::capability::SharedVectorCapability;
use spacestorage_types::ContainerCatalog;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio_util::sync::CancellationToken;

use crate::auth::{AuthError, WebDavCredentialStore, authenticate, new_nonce, unauthorized_http};
use crate::dispatch::{
    SessionState, WebDavBody, WebDavReply, WebDavRequest, dispatch_async, ensure_container_async,
};
use crate::router::Route;
use crate::stream::{CHUNK_WINDOW, PutStream, StagedPut};
use spacestorage_handler_s3::object_layer;
use spacestorage_query::{QueryOptions, Sourced};

/// `protocols.webdav` knobs (022 T013/T015). Deliberately dependency-free of the
/// config crate: the node adapter maps `WebDavProtocolDecl` → this, mirroring the
/// `S3Handler::with_protocol_config` seam (no handler→config layering).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebDavProtocol {
    /// Basic/Digest realm string (`protocols.webdav.realm`).
    pub realm: String,
    pub lock_timeout_default: Duration,
    pub lock_timeout_max: Duration,
    pub propfind_cap: u64,
    pub locks_container: String,
    /// `031` FR-021 aggregate HTTP request cap.
    pub max_request_bytes: u64,
    /// `031` FR-022 idle close after protocol peek.
    pub idle_timeout: Duration,
}

impl Default for WebDavProtocol {
    fn default() -> Self {
        Self {
            realm: "SpaceStorage".into(),
            lock_timeout_default: Duration::from_secs(3600),
            lock_timeout_max: Duration::from_secs(604800),
            propfind_cap: 10_000,
            locks_container: ".webdav_locks".into(),
            max_request_bytes: 64 * 1024 * 1024,
            idle_timeout: Duration::from_secs(2 * 60),
        }
    }
}

impl WebDavProtocol {
    pub fn new(
        realm: impl Into<String>,
        lock_timeout_default: Duration,
        lock_timeout_max: Duration,
        propfind_cap: u64,
        locks_container: impl Into<String>,
    ) -> Self {
        Self {
            realm: realm.into(),
            lock_timeout_default,
            lock_timeout_max,
            propfind_cap,
            locks_container: locks_container.into(),
            max_request_bytes: 64 * 1024 * 1024,
            idle_timeout: Duration::from_secs(2 * 60),
        }
    }

    pub fn with_request_limits(mut self, max_request_bytes: u64, idle_timeout: Duration) -> Self {
        self.max_request_bytes = max_request_bytes;
        self.idle_timeout = idle_timeout;
        self
    }
}

pub struct WebDavHandler {
    pub catalog: Arc<RwLock<ContainerCatalog>>,
    pub profile: DialectProfile,
    pub namespace: String,
    pub limit_services: LimitServices,
    pub tenancy: Option<Arc<spacestorage_tenancy::Tenancy>>,
    /// 022 T015: `protocols.webdav.*` knobs threaded into every session.
    pub protocol: WebDavProtocol,
    /// 022 T045: namespace-bound `014` credentials resolved at authentication.
    pub credentials: Arc<WebDavCredentialStore>,
    /// 022 T067: the shared typed-engine capability `REPORT` type ops dispatch
    /// through. `None` keeps the vector seam unwired → an honest `501`.
    pub vector: Option<SharedVectorCapability>,
    /// `021` T180: the one shared time-series handle every dialect addresses.
    /// `None` keeps the seam unwired (an honest refusal, never a silent success).
    pub timeseries: Option<SharedTimeseriesOps>,
    /// `030` T042: wired commit service for committed container creation.
    pub commit: Option<Arc<dyn CommitService>>,
    pub production_profile: bool,
    pub tenant_principals: Option<Arc<PrincipalStore>>,
    /// Awaited before each production request (`031` FR-009).
    pub identity_refresh: Option<IdentityRefresh>,
    /// Suite A in-process labs may enable passwordless demo auth. The shipped
    /// daemon never sets this (`031` FR-009).
    pub allow_demo_auth: bool,
}

/// Awaited cluster-identity refresh installed by the node adapter.
pub type IdentityRefresh = Arc<
    dyn Fn() -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>
        + Send
        + Sync,
>;

impl WebDavHandler {
    pub fn with_demo(catalog: Arc<RwLock<ContainerCatalog>>) -> Self {
        Self::with_limits(catalog, LimitServices::built_in())
    }

    pub fn with_limits(
        catalog: Arc<RwLock<ContainerCatalog>>,
        limit_services: LimitServices,
    ) -> Self {
        Self {
            catalog,
            profile: DialectProfile::HandlersComplete,
            namespace: "demo".into(),
            limit_services,
            tenancy: None,
            protocol: WebDavProtocol::default(),
            credentials: WebDavCredentialStore::with_demo_default(),
            vector: None,
            timeseries: None,
            commit: None,
            production_profile: false,
            tenant_principals: None,
            identity_refresh: None,
            allow_demo_auth: false,
        }
    }

    pub fn with_identity_refresh(mut self, refresh: IdentityRefresh) -> Self {
        self.identity_refresh = Some(refresh);
        self
    }

    /// Enable Suite A passwordless demo auth for in-process conformance labs.
    /// The shipped `spacestoraged` binary never calls this.
    pub fn with_suite_a_demo_auth(mut self) -> Self {
        self.allow_demo_auth = true;
        self
    }

    pub fn with_production_tenants(mut self, principals: Arc<PrincipalStore>) -> Self {
        self.production_profile = true;
        self.tenant_principals = Some(principals);
        self.credentials = Arc::new(WebDavCredentialStore::new());
        self
    }

    pub fn with_commit(mut self, commit: Arc<dyn CommitService>) -> Self {
        self.commit = Some(commit);
        self
    }

    /// `021` T180: wire the one shared time-series engine handle (`FR-116`).
    pub fn with_timeseries(mut self, timeseries: SharedTimeseriesOps) -> Self {
        self.timeseries = Some(timeseries);
        self
    }

    /// The wired time-series handle, or `None` when the seam is unwired.
    pub fn wired_timeseries(&self) -> Option<&SharedTimeseriesOps> {
        self.timeseries.as_ref()
    }

    /// 022 T067: wire the shared typed-engine capability used by `REPORT` type
    /// operations (vector/KNN in the first cut).
    pub fn with_vector(mut self, vector: SharedVectorCapability) -> Self {
        self.vector = Some(vector);
        self
    }

    pub fn with_tenancy(mut self, tenancy: Arc<spacestorage_tenancy::Tenancy>) -> Self {
        self.tenancy = Some(tenancy);
        self
    }

    /// 022 T045: use an explicit `014` credential store (isolation/role tests).
    pub fn with_credentials(mut self, credentials: Arc<WebDavCredentialStore>) -> Self {
        self.credentials = credentials;
        self
    }

    /// 022 T015: apply `protocols.webdav` knobs (realm + lock/propfind limits).
    pub fn with_protocol(mut self, protocol: WebDavProtocol) -> Self {
        self.protocol = protocol;
        self
    }

    pub async fn serve<S>(&self, stream: S, cancel: CancellationToken)
    where
        S: AsyncRead + AsyncWrite + Unpin + Send,
    {
        let (mut reader, mut writer) = tokio::io::split(stream);

        let peeked = match peek_signature_bounded(
            &mut reader,
            ProtocolFamily::WebDav,
            default_timeout(),
            MAX_HEAD,
        )
        .await
        {
            Ok(buf) if buf.len() <= MAX_HEAD => buf,
            Ok(_) => {
                let _ = write_head_too_large(&mut writer).await;
                drain_after_limit_refusal(&mut reader).await;
                let _ = writer.shutdown().await;
                return;
            }
            Err((err, refusal)) => {
                if matches!(
                    err,
                    SignatureError::Mismatch {
                        reason: "handshake_bytes",
                        ..
                    }
                ) {
                    let _ = write_head_too_large(&mut writer).await;
                    drain_after_limit_refusal(&mut reader).await;
                } else {
                    let _ = writer.write_all(&refusal.body).await;
                }
                let _ = writer.shutdown().await;
                return;
            }
        };

        let mut conn = Conn {
            pending: peeked,
            inner: reader,
        };
        let mut session =
            SessionState::with_namespace(Arc::clone(&self.catalog), self.namespace.clone());
        session.profile = self.profile;
        session.limit_services = self.limit_services.clone();
        session.tenancy = self.tenancy.clone();
        session.protocol = self.protocol.clone();
        session.vector = self.vector.clone();
        session.s3.commit = self.commit.clone();
        let realm = self.protocol.realm.clone();
        let mut digest_nonce = new_nonce();
        // Last accepted Digest `nc` on this connection (monotonic; T045).
        let mut last_digest_nc: u64 = 0;
        // `X-SpaceStorage-Session` connection defaults (FR-009).
        let mut session_options = SessionOptions::default();
        let max_request = self.protocol.max_request_bytes;
        let idle_timeout = self.protocol.idle_timeout;
        let mut idle_deadline = tokio::time::Instant::now() + idle_timeout;
        let mut idle_sleep = Box::pin(tokio::time::sleep_until(idle_deadline));

        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = &mut idle_sleep => break,
                head = read_head(&mut conn) => {
                    let head = match head {
                        Ok(Some(head)) => head,
                        Ok(None) => break,
                        Err(err)
                            if err.kind() == io::ErrorKind::InvalidData
                                && err.to_string().contains("request head too large") =>
                        {
                            let _ = write_head_too_large(&mut writer).await;
                            drain_after_limit_refusal(&mut conn.inner).await;
                            break;
                        }
                        Err(_) => break,
                    };
                    idle_deadline = tokio::time::Instant::now() + idle_timeout;
                    idle_sleep.as_mut().reset(idle_deadline);
                    if request_body_over_protocol_cap(&head, max_request) {
                            let _ = write_plain(
                                &mut writer,
                                413,
                                "Payload Too Large",
                                "protocol_limit_exceeded",
                                Some((
                                    "protocol_limit_exceeded",
                                    WEBDAV_PROTOCOL_LIMIT_MSG.to_string(),
                                )),
                                head.method.eq_ignore_ascii_case("HEAD"),
                            )
                            .await;
                            break;
                    }
                    // RFC 7231 §4.3.2: a HEAD response carries the same headers
                    // as GET but **no** message body. Every reply on this path
                    // (401/403/429/501 and the dispatched reply) honours it.
                    let head_request = head.method.eq_ignore_ascii_case("HEAD");

                    // FR-060/R3: only HTTP/1.0 and HTTP/1.1 are served on this
                    // entrypoint. An HTTP/2 connection preface (`PRI * HTTP/2.0`)
                    // or any other request-line version is refused, never
                    // silently upgraded; HTTP/2-over-TLS stays a documented
                    // residual (no ALPN `h2` in the TLS node path).
                    if let Some(version) = head.version.as_deref() {
                        if !(version.eq_ignore_ascii_case("HTTP/1.1")
                            || version.eq_ignore_ascii_case("HTTP/1.0"))
                        {
                            let _ = write_plain(
                                &mut writer,
                                400,
                                "Bad Request",
                                "bad_http_version",
                                Some((
                                    "http2-not-declared",
                                    format!("{version} is not served on this entrypoint"),
                                )),
                                head_request,
                            )
                            .await;
                            break;
                        }
                    }

                    if let Some(refresh) = self.identity_refresh.as_ref() {
                        refresh().await;
                    }
                    if self.production_profile {
                        if let (Some(principals), Some(tenancy)) =
                            (&self.tenant_principals, &self.tenancy)
                        {
                            let registry = tenancy.registry.lock();
                            self.credentials.sync_tenant_principals(
                                principals,
                                |id| registry.get_by_id(id).map(|r| r.name.clone()),
                            );
                        }
                    }

                    // 1. Authenticate against the namespace-bound `014` store
                    //    *before* any session or data access (FR-006/FR-010/
                    //    FR-070/FR-071; US5 sc.1/4/5).
                    if self.production_profile
                        && head.headers.iter().any(|(k, _)| {
                            k.eq_ignore_ascii_case("x-spacestorage-demo-auth")
                        })
                    {
                        digest_nonce = new_nonce();
                        let msg = unauthorized_http(&realm, &digest_nonce, head_request);
                        if writer.write_all(msg.as_bytes()).await.is_err() {
                            break;
                        }
                        if writer.flush().await.is_err() {
                            break;
                        }
                        continue;
                    }
                    let outcome = match authenticate(
                        &head.method,
                        &head.headers,
                        &self.credentials,
                        &realm,
                        &digest_nonce,
                        self.allow_demo_auth,
                    ) {
                        Ok(outcome) => outcome,
                        Err(AuthError::NotYetImplemented(capability)) => {
                            // `qop=auth-int`: a documented Not-yet-implemented
                            // placeholder naming the capability (T048), never a
                            // silent success.
                            if write_plain(
                                &mut writer,
                                501,
                                "Not Implemented",
                                "not_implemented",
                                Some((capability, format!("{capability} is not yet implemented"))),
                                head_request,
                            )
                            .await
                            .is_err()
                            {
                                break;
                            }
                            continue;
                        }
                        Err(AuthError::Unauthorized) => {
                            digest_nonce = new_nonce();
                            let msg = unauthorized_http(&realm, &digest_nonce, head_request);
                            if writer.write_all(msg.as_bytes()).await.is_err() {
                                break;
                            }
                            if writer.flush().await.is_err() {
                                break;
                            }
                            continue;
                        }
                    };

                    // 2. A credential with no namespace binding is refused here
                    //    with `401` and no data access (FR-071; US5 sc.1).
                    if !outcome.namespace_bound {
                        digest_nonce = new_nonce();
                        let msg = unauthorized_http(&realm, &digest_nonce, head_request);
                        if writer.write_all(msg.as_bytes()).await.is_err() {
                            break;
                        }
                        if writer.flush().await.is_err() {
                            break;
                        }
                        continue;
                    }

                    if self.production_profile {
                        if let (Some(store), Some(tenancy), Some(ns_name)) = (
                            &self.tenant_principals,
                            &self.tenancy,
                            outcome.namespace.as_deref(),
                        ) {
                            let ns_id = tenancy
                                .registry
                                .lock()
                                .get_by_name(ns_name)
                                .map(|r| r.id);
                            if ns_id.is_none_or(|id| {
                                store.enabled_tenant_count_for_namespace(id) == 0
                            }) {
                                digest_nonce = new_nonce();
                                let msg =
                                    unauthorized_http(&realm, &digest_nonce, head_request);
                                if writer.write_all(msg.as_bytes()).await.is_err() {
                                    break;
                                }
                                if writer.flush().await.is_err() {
                                    break;
                                }
                                continue;
                            }
                        }
                    }

                    // 2b. Reject a replayed/non-increasing Digest `nc` on this
                    //     connection (monotonic; T045) with a fresh challenge.
                    if let Some(nc) = outcome.digest_nc {
                        if nc <= last_digest_nc {
                            digest_nonce = new_nonce();
                            let msg = unauthorized_http(&realm, &digest_nonce, head_request);
                            if writer.write_all(msg.as_bytes()).await.is_err() {
                                break;
                            }
                            if writer.flush().await.is_err() {
                                break;
                            }
                            continue;
                        }
                        last_digest_nc = nc;
                    }

                    // 3. Bind the credential-bound namespace / grants / principal.
                    //    A namespace change requires a fresh connection quota.
                    if let Some(ns) = &outcome.namespace {
                        if session.namespace != *ns {
                            session.connection_quota = None;
                        }
                    }
                    session.bind_credential(
                        outcome.namespace.clone(),
                        outcome.namespace_bound,
                        outcome.grants,
                        Some(outcome.login.clone()),
                    );

                    if session.connection_quota.is_none() {
                        match spacestorage_tenancy::bind_namespace_session_with_admin(
                            false,
                            session.tenancy.as_ref(),
                            &outcome.login,
                            session.namespace.as_str(),
                        ) {
                            Ok(hold) => session.connection_quota = hold,
                            Err(err) => {
                                let body = err.to_string();
                                let tail = if head_request { "" } else { body.as_str() };
                                let msg = format!(
                                    "HTTP/1.1 403 Forbidden\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{tail}",
                                    body.len()
                                );
                                if writer.write_all(msg.as_bytes()).await.is_err() {
                                    break;
                                }
                                continue;
                            }
                        }
                    }
                    if session.principal_hold.is_none() {
                        match session.limit_services.try_hold_principal(&outcome.login) {
                            Ok(hold) => session.principal_hold = Some(hold),
                            Err(e) => {
                                let body = e.to_string();
                                let tail = if head_request { "" } else { body.as_str() };
                                let msg = format!(
                                    "HTTP/1.1 429 Too Many Requests\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{tail}",
                                    body.len()
                                );
                                let _ = writer.write_all(msg.as_bytes()).await;
                                break;
                            }
                        }
                    }

                    // 4. Thread quorum/timeout/session headers into `QueryOptions`
                    //    (FR-009). Options are rebuilt each request so a
                    //    per-request override never leaks to the next request on a
                    //    keep-alive connection. `X-SpaceStorage-Session` supplies
                    //    connection defaults; a per-request header wins; otherwise
                    //    the administrator defaults apply.
                    if let Some(sess) = header_of(&head, "x-spacestorage-session") {
                        session_options.apply_session_header(sess);
                    }
                    session.s3.query_options = session_options.base_query_options();
                    let quorum = header_of(&head, "x-spacestorage-quorum").map(str::to_string);
                    let timeout = header_of(&head, "x-spacestorage-timeout").map(normalize_timeout);
                    let idempotency =
                        header_of(&head, "x-spacestorage-idempotency-key").map(str::to_string);
                    if let Err(message) = object_layer::apply_query_headers(
                        &mut session.s3,
                        quorum.as_deref(),
                        timeout.as_deref(),
                        idempotency.as_deref(),
                    ) {
                        let _ = write_plain(
                            &mut writer,
                            400,
                            "Bad Request",
                            message,
                            None,
                            head.method.eq_ignore_ascii_case("HEAD"),
                        )
                        .await;
                        continue;
                    }

                    if expects_continue(&head) {
                        if writer.write_all(b"HTTP/1.1 100 Continue\r\n\r\n").await.is_err() {
                            break;
                        }
                        if writer.flush().await.is_err() {
                            break;
                        }
                    }

                    // T074: additive per-request observability (`protocol="webdav"`,
                    // `kind=<method lower-case>`), recorded before dispatch.
                    observe_webdav(&head.method.to_ascii_lowercase());

                    let reply = match handle_request(
                        &mut conn,
                        &mut session,
                        &head,
                        max_request,
                        idle_timeout,
                    )
                    .await
                    {
                        Ok(reply) => reply,
                        Err(e)
                            if e.kind() == io::ErrorKind::InvalidData
                                && e.to_string().contains("protocol limit exceeded") =>
                        {
                            WebDavReply::text(
                                413,
                                "protocol_limit_exceeded",
                                "protocol limit exceeded",
                            )
                        }
                        Err(e) if e.kind() == io::ErrorKind::TimedOut => break,
                        Err(_) => break,
                    };
                    if write_reply(&mut writer, &reply, &mut session, &head.method)
                        .await
                        .is_err()
                    {
                        break;
                    }
                    idle_deadline = tokio::time::Instant::now() + idle_timeout;
                    idle_sleep.as_mut().reset(idle_deadline);
                }
            }
        }
    }
}

struct Conn<R> {
    pending: Vec<u8>,
    inner: R,
}

impl<R: AsyncRead + Unpin> Conn<R> {
    async fn read_more(&mut self) -> io::Result<bool> {
        let mut chunk = [0u8; 4096];
        let n = self.inner.read(&mut chunk).await?;
        if n == 0 {
            return Ok(false);
        }
        self.pending.extend_from_slice(&chunk[..n]);
        Ok(true)
    }

    async fn read_more_idle(&mut self, idle: Duration) -> io::Result<bool> {
        let mut chunk = [0u8; 4096];
        match tokio::time::timeout(idle, self.inner.read(&mut chunk)).await {
            Err(_) => Err(io::Error::new(io::ErrorKind::TimedOut, "idle timeout")),
            Ok(Ok(0)) => Ok(false),
            Ok(Ok(n)) => {
                self.pending.extend_from_slice(&chunk[..n]);
                Ok(true)
            }
            Ok(Err(e)) => Err(e),
        }
    }

    /// Return up to `max` bytes from the buffered prefix, pulling from the
    /// socket when the buffer is empty. Empty result means EOF.
    async fn read_body_chunk(&mut self, max: usize, idle: Duration) -> io::Result<Vec<u8>> {
        if self.pending.is_empty() && !self.read_more_idle(idle).await? {
            return Ok(Vec::new());
        }
        let n = self.pending.len().min(max);
        Ok(self.pending.drain(..n).collect())
    }

    /// Read a CRLF-terminated line (without the CRLF).
    async fn read_line(&mut self, idle: Duration) -> io::Result<String> {
        loop {
            if let Some(i) = find_subslice(&self.pending, b"\r\n") {
                let raw: Vec<u8> = self.pending.drain(..i + 2).collect();
                return Ok(String::from_utf8_lossy(&raw[..i]).into_owned());
            }
            if !self.read_more_idle(idle).await? {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "eof in line"));
            }
            if self.pending.len() > MAX_HEAD {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "line too long"));
            }
        }
    }
}

const MAX_HEAD: usize = 64 * 1024;

struct RequestHead {
    method: String,
    target: String,
    /// The HTTP-version token from the request line (`HTTP/1.1`, `HTTP/2.0`, …).
    version: Option<String>,
    headers: Vec<(String, String)>,
}

fn header_of<'a>(head: &'a RequestHead, name: &str) -> Option<&'a str> {
    head.headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    find_subslice(buf, b"\r\n\r\n").map(|i| i + 4)
}

async fn drain_after_limit_refusal<R: AsyncRead + Unpin>(reader: &mut R) {
    const MAX_DRAIN: usize = 256 * 1024;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
    let mut drained = 0usize;
    let mut tmp = [0u8; 8192];
    while drained < MAX_DRAIN {
        match tokio::time::timeout_at(deadline, reader.read(&mut tmp)).await {
            Ok(Ok(0)) | Err(_) => break,
            Ok(Ok(n)) => drained += n,
            Ok(Err(_)) => break,
        }
    }
}

async fn write_head_too_large<W: AsyncWrite + Unpin>(writer: &mut W) -> io::Result<()> {
    writer
        .write_all(
            b"HTTP/1.1 413 Payload Too Large\r\nContent-Type: text/plain\r\nContent-Length: 24\r\nConnection: close\r\n\r\nprotocol limit exceeded\n",
        )
        .await?;
    writer.flush().await
}

async fn read_head<R: AsyncRead + Unpin>(conn: &mut Conn<R>) -> io::Result<Option<RequestHead>> {
    loop {
        if let Some(end) = find_header_end(&conn.pending) {
            if end > MAX_HEAD {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "request head too large",
                ));
            }
            let bytes: Vec<u8> = conn.pending.drain(..end).collect();
            return Ok(Some(parse_head(&bytes)?));
        }
        if conn.pending.len() > MAX_HEAD {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "request head too large",
            ));
        }
        if !conn.read_more().await? {
            return Ok(None);
        }
    }
}

fn parse_head(raw: &[u8]) -> io::Result<RequestHead> {
    let text =
        std::str::from_utf8(raw).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let mut lines = text.split("\r\n");
    let request_line = lines
        .next()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing request line"))?;
    let mut parts = request_line.split_whitespace();
    let method = parts
        .next()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing method"))?
        .to_string();
    let target = parts
        .next()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing target"))?
        .to_string();
    let version = parts.next().map(str::to_string);

    let mut headers = Vec::new();
    for line in lines {
        if line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            headers.push((name.trim().to_ascii_lowercase(), value.trim().to_string()));
        }
    }
    Ok(RequestHead {
        method,
        target,
        version,
        headers,
    })
}

fn is_chunked(head: &RequestHead) -> bool {
    head.headers.iter().any(|(k, v)| {
        k.eq_ignore_ascii_case("transfer-encoding") && v.to_ascii_lowercase().contains("chunked")
    })
}

fn content_length(head: &RequestHead) -> Option<u64> {
    head.headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, v)| v.parse::<u64>().ok())
}

fn expects_continue(head: &RequestHead) -> bool {
    head.headers
        .iter()
        .any(|(k, v)| k.eq_ignore_ascii_case("expect") && v.eq_ignore_ascii_case("100-continue"))
}

const WEBDAV_PROTOCOL_LIMIT_MSG: &str = "protocol limit exceeded";

/// Live request-path check used before reading a declared `Content-Length` body.
fn request_body_over_protocol_cap(head: &RequestHead, max_request: u64) -> bool {
    content_length(head).is_some_and(|len| len > max_request)
}

fn protocol_limit_err() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, WEBDAV_PROTOCOL_LIMIT_MSG)
}

/// Read a request body into RAM (bounded by `Content-Length` or chunked framing).
async fn read_body<R: AsyncRead + Unpin>(
    conn: &mut Conn<R>,
    head: &RequestHead,
    max_request: u64,
    idle: Duration,
) -> io::Result<Vec<u8>> {
    if is_chunked(head) {
        return read_chunked(conn, max_request, idle).await;
    }
    let total = content_length(head).unwrap_or(0);
    if total > max_request {
        return Err(protocol_limit_err());
    }
    let mut body = Vec::new();
    while (body.len() as u64) < total {
        let want = (total - body.len() as u64).min(CHUNK_WINDOW as u64) as usize;
        let chunk = conn.read_body_chunk(want, idle).await?;
        if chunk.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "short request body",
            ));
        }
        body.extend_from_slice(&chunk);
        if (body.len() as u64) > max_request {
            return Err(protocol_limit_err());
        }
    }
    Ok(body)
}

/// Read and discard a request body so the connection stays framed.
async fn drain_body<R: AsyncRead + Unpin>(
    conn: &mut Conn<R>,
    head: &RequestHead,
    max_request: u64,
    idle: Duration,
) -> io::Result<()> {
    if is_chunked(head) {
        let mut read = 0u64;
        while !conn.read_body_chunk(CHUNK_WINDOW, idle).await?.is_empty() {
            read = read.saturating_add(CHUNK_WINDOW as u64);
            if read > max_request {
                return Err(protocol_limit_err());
            }
        }
        return Ok(());
    }
    let total = content_length(head).unwrap_or(0);
    if total > max_request {
        return Err(protocol_limit_err());
    }
    let mut read = 0u64;
    while read < total {
        let want = (total - read).min(CHUNK_WINDOW as u64) as usize;
        let chunk = conn.read_body_chunk(want, idle).await?;
        if chunk.is_empty() {
            break;
        }
        read += chunk.len() as u64;
    }
    Ok(())
}

async fn read_chunked<R: AsyncRead + Unpin>(
    conn: &mut Conn<R>,
    max_request: u64,
    idle: Duration,
) -> io::Result<Vec<u8>> {
    let mut body = Vec::new();
    loop {
        let line = conn.read_line(idle).await?;
        let size_hex = line.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(size_hex, 16)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "bad chunk size"))?;
        if body.len().saturating_add(size) as u64 > max_request {
            return Err(protocol_limit_err());
        }
        if size == 0 {
            let mut trailer_bytes = 0usize;
            loop {
                let trailer = conn.read_line(idle).await?;
                trailer_bytes = trailer_bytes.saturating_add(trailer.len().saturating_add(2));
                if trailer_bytes > MAX_HEAD {
                    return Err(protocol_limit_err());
                }
                if trailer.is_empty() {
                    break;
                }
            }
            break;
        }
        let mut remaining = size;
        while remaining > 0 {
            let chunk = conn.read_body_chunk(remaining, idle).await?;
            if chunk.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "short chunked body",
                ));
            }
            body.extend_from_slice(&chunk);
            remaining -= chunk.len();
        }
        let crlf = conn.read_body_chunk(2, idle).await?;
        if crlf != b"\r\n" {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "missing chunk crlf",
            ));
        }
    }
    Ok(body)
}

fn s3_to_io(reply: spacestorage_handler_s3::object_layer::S3Reply) -> io::Error {
    use spacestorage_handler_s3::object_layer::S3Reply;
    match reply {
        S3Reply::Error { code, message } => {
            io::Error::new(io::ErrorKind::Other, format!("{code}: {message}"))
        }
        other => io::Error::new(io::ErrorKind::Other, format!("staging error: {other:?}")),
    }
}

async fn handle_request<R: AsyncRead + Unpin>(
    conn: &mut Conn<R>,
    session: &mut SessionState,
    head: &RequestHead,
    max_request: u64,
    idle: Duration,
) -> io::Result<WebDavReply> {
    let method = head.method.to_ascii_uppercase();

    if method == "PUT" {
        match Route::parse(&head.target) {
            Ok(route) if route.key.is_some() => {
                let container = route.container.clone().unwrap();
                if let Err(reply) = ensure_container_async(session, &container).await {
                    return Ok(reply);
                }
                let mut ps = PutStream::new();
                stream_body_into(conn, head, session, &container, &mut ps, max_request, idle)
                    .await?;
                let staged = ps
                    .finish_async(&mut session.s3, &container)
                    .await
                    .map_err(s3_to_io)?;
                let reply = match staged {
                    StagedPut::Buffered(buf) => {
                        let req = WebDavRequest {
                            method: &head.method,
                            target: &head.target,
                            headers: &head.headers,
                            body: WebDavBody::Buffered(&buf),
                        };
                        dispatch_async(session, &req).await
                    }
                    StagedPut::Staged {
                        staging,
                        total,
                        chunks,
                    } => {
                        let req = WebDavRequest {
                            method: &head.method,
                            target: &head.target,
                            headers: &head.headers,
                            body: WebDavBody::Staged {
                                staging: &staging,
                                total,
                                chunks,
                            },
                        };
                        dispatch_async(session, &req).await
                    }
                };
                return Ok(reply);
            }
            _ => {
                drain_body(conn, head, max_request, idle).await?;
            }
        }
    } else {
        let body = read_body(conn, head, max_request, idle).await?;
        let req = WebDavRequest {
            method: &head.method,
            target: &head.target,
            headers: &head.headers,
            body: WebDavBody::Buffered(&body),
        };
        return Ok(dispatch_async(session, &req).await);
    }

    let req = WebDavRequest {
        method: &head.method,
        target: &head.target,
        headers: &head.headers,
        body: WebDavBody::Buffered(&[]),
    };
    let reply = dispatch_async(session, &req).await;
    Ok(reply)
}

/// Feed the request body into the staged PUT sink window by window (no
/// full-object RAM; FR-063).
async fn stream_body_into<R: AsyncRead + Unpin>(
    conn: &mut Conn<R>,
    head: &RequestHead,
    session: &mut SessionState,
    container: &str,
    ps: &mut PutStream,
    max_request: u64,
    idle: Duration,
) -> io::Result<()> {
    if is_chunked(head) {
        let mut read = 0u64;
        loop {
            let line = conn.read_line(idle).await?;
            let size_hex = line.split(';').next().unwrap_or("").trim();
            let size = usize::from_str_radix(size_hex, 16)
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "bad chunk size"))?;
            if size == 0 {
                let mut trailer_bytes = 0usize;
                loop {
                    let trailer = conn.read_line(idle).await?;
                    trailer_bytes = trailer_bytes.saturating_add(trailer.len().saturating_add(2));
                    if trailer_bytes > MAX_HEAD {
                        return Err(protocol_limit_err());
                    }
                    if trailer.is_empty() {
                        break;
                    }
                }
                break;
            }
            read = read.saturating_add(size as u64);
            if read > max_request {
                return Err(protocol_limit_err());
            }
            let mut remaining = size;
            while remaining > 0 {
                let chunk = conn
                    .read_body_chunk(remaining.min(CHUNK_WINDOW), idle)
                    .await?;
                if chunk.is_empty() {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "short chunked body",
                    ));
                }
                ps.write_async(&mut session.s3, container, &chunk)
                    .await
                    .map_err(s3_to_io)?;
                remaining -= chunk.len();
            }
            let crlf = conn.read_body_chunk(2, idle).await?;
            if crlf != b"\r\n" {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "missing chunk crlf",
                ));
            }
        }
    } else {
        let total = content_length(head).unwrap_or(0);
        if total > max_request {
            return Err(protocol_limit_err());
        }
        let mut read = 0u64;
        while read < total {
            let want = (total - read).min(CHUNK_WINDOW as u64) as usize;
            let chunk = conn.read_body_chunk(want, idle).await?;
            if chunk.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "short request body",
                ));
            }
            ps.write_async(&mut session.s3, container, &chunk)
                .await
                .map_err(s3_to_io)?;
            read += chunk.len() as u64;
        }
    }
    Ok(())
}

/// A minimal plain-text reply for pre-dispatch refusals (`501` placeholder).
async fn write_plain<W: AsyncWrite + Unpin>(
    writer: &mut W,
    status: u16,
    reason: &str,
    code: &str,
    capability: Option<(&str, String)>,
    head: bool,
) -> io::Result<()> {
    let (cap_header, body) = match capability {
        Some((cap, body)) => (format!("X-SpaceStorage-Capability: {cap}\r\n"), body),
        None => (String::new(), reason.to_string()),
    };
    // HEAD carries the `Content-Length` a GET would return but no body
    // (RFC 7231 §4.3.2).
    let tail = if head { "" } else { body.as_str() };
    let msg = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: text/plain; charset=utf-8\r\nX-SpaceStorage-Error: {code}\r\n{cap_header}Content-Length: {}\r\n\r\n{tail}",
        body.len()
    );
    writer.write_all(msg.as_bytes()).await?;
    writer.flush().await
}

/// `X-SpaceStorage-Session` connection defaults (`quorum=…;timeout=…`).
#[derive(Debug, Clone, Default)]
pub(crate) struct SessionOptions {
    quorum: Option<String>,
    timeout: Option<String>,
}

impl SessionOptions {
    /// Parse `X-SpaceStorage-Session: quorum=TWO;timeout=5s` into connection
    /// defaults (FR-009; `002` query-options contract).
    fn apply_session_header(&mut self, value: &str) {
        for pair in value.split(';') {
            let Some((key, val)) = pair.split_once('=') else {
                continue;
            };
            let key = key.trim().to_ascii_lowercase();
            let val = val.trim();
            if val.is_empty() {
                continue;
            }
            match key.as_str() {
                "quorum" => self.quorum = Some(val.to_string()),
                "timeout" => self.timeout = Some(val.to_string()),
                _ => {}
            }
        }
    }

    /// The connection-default `QueryOptions` (before any per-request header).
    fn base_query_options(&self) -> QueryOptions {
        let mut opts = QueryOptions::default();
        if let Some(q) = &self.quorum {
            opts.quorum_write = Sourced::Session(q.clone());
            opts.quorum_read = Sourced::Session(q.clone());
        }
        if let Some(t) = &self.timeout {
            if let Ok(secs) = t.parse::<u64>() {
                opts.timeout = Sourced::Session(Duration::from_secs(secs));
            }
        }
        opts
    }
}

/// `15s` → `15`; anything unparseable is passed through unchanged.
fn normalize_timeout(value: &str) -> String {
    let v = value.trim();
    if let Some(secs) = v.strip_suffix('s') {
        if secs.parse::<u64>().is_ok() {
            return secs.to_string();
        }
    }
    v.to_string()
}

/// A write-shaped method echoes the write quorum; everything else the read
/// quorum (FR-009).
fn is_write_method(method: &str) -> bool {
    matches!(
        method.to_ascii_uppercase().as_str(),
        "PUT" | "PROPPATCH" | "LOCK" | "UNLOCK" | "COPY" | "MOVE" | "DELETE" | "MKCOL"
    )
}

/// T074 (intent `08`): additive per-request observability. `protocol="webdav"`
/// and `kind=<method lower-case>`; unsupported / must-not verbs are counted
/// separately through `compat::record_must_not` on the refuse path. Additive
/// series only — no existing label is renamed.
fn observe_webdav(kind: &str) {
    tracing::info!(protocol = "webdav", kind, "webdav request");
}

/// The `Sourced` provenance word (`builtin` / `global` / `session` / `query`).
fn source_word<T>(sourced: &Sourced<T>) -> &'static str {
    match sourced {
        Sourced::BuiltIn(_) => "builtin",
        Sourced::Configured(_) => "global",
        Sourced::Session(_) => "session",
        Sourced::Query(_) => "query",
    }
}

#[cfg(test)]
mod limit_tests {
    use super::{
        content_length, read_body, request_body_over_protocol_cap, Conn, RequestHead,
        WEBDAV_PROTOCOL_LIMIT_MSG,
    };
    use std::time::Duration;
    use tokio::io::{AsyncWriteExt, duplex};

    fn head_with_len(bytes: u64) -> RequestHead {
        RequestHead {
            method: "PUT".into(),
            target: "/demo/big".into(),
            version: Some("HTTP/1.1".into()),
            headers: vec![("Content-Length".into(), bytes.to_string())],
        }
    }

    /// `031` T095: live `read_body` accepts the cap payload; one byte over refuses natively.
    #[tokio::test]
    async fn declared_length_at_cap_allowed_one_byte_over_rejected() {
        /// Contract default `protocols.webdav.max_request_bytes` (`resource-limits.md`).
        const CAP: u64 = 64 * 1024 * 1024;
        let at_cap = head_with_len(CAP);
        assert_eq!(content_length(&at_cap), Some(CAP));
        assert!(!request_body_over_protocol_cap(&at_cap, CAP));

        let payload = vec![0u8; CAP as usize];
        let (mut client, server) = duplex(CAP as usize + 4096);
        tokio::spawn(async move {
            client.write_all(&payload).await.expect("write body");
        });
        let mut conn = Conn {
            pending: Vec::new(),
            inner: server,
        };
        let idle = Duration::from_secs(300);
        let body = read_body(&mut conn, &at_cap, CAP, idle)
            .await
            .expect("at-limit body read");
        assert_eq!(body.len(), CAP as usize);

        let over = head_with_len(CAP + 1);
        assert!(request_body_over_protocol_cap(&over, CAP));
        let oversize = vec![0u8; CAP as usize + 1];
        let (mut client, server) = duplex(oversize.len() + 4096);
        tokio::spawn(async move {
            client.write_all(&oversize).await.expect("write oversize");
        });
        let mut conn = Conn {
            pending: Vec::new(),
            inner: server,
        };
        match read_body(&mut conn, &over, CAP, idle).await {
            Err(e) if e.kind() == std::io::ErrorKind::InvalidData => {
                assert_eq!(e.to_string(), WEBDAV_PROTOCOL_LIMIT_MSG);
            }
            other => panic!("expected oversize refusal, got {other:?}"),
        }
    }
}

fn format_duration(d: Duration) -> String {
    if d.subsec_millis() == 0 {
        format!("{}s", d.as_secs())
    } else {
        format!("{}ms", d.as_millis())
    }
}

/// Echo the applied quorum/timeout and their source on every response (FR-009;
/// T047): `X-SpaceStorage-Applied-Quorum`/`-Timeout`/`-Options-Source`.
fn applied_option_headers(
    session: &SessionState,
    method: &str,
    success: bool,
) -> Vec<(String, String)> {
    let opts = &session.s3.query_options;
    let quorum_source = if is_write_method(method) {
        source_word(&opts.quorum_write)
    } else {
        source_word(&opts.quorum_read)
    };
    // Commits and quorum-coordinated reads populate `QuorumAck`. Failed
    // responses stay headerless so a requested level is never mistaken for
    // counted acks. Without a commit service, successful writes/reads echo the
    // configured option (FR-009); with commit, only `QuorumAck` is authoritative.
    let mut headers = session.s3.applied_quorum_headers();
    if headers.is_empty() && success {
        if is_write_method(method) && session.s3.commit.is_none() {
            headers.push((
                "X-SpaceStorage-Applied-Quorum".into(),
                opts.quorum_write.value().clone(),
            ));
        } else if !is_write_method(method) {
            headers.push((
                "X-SpaceStorage-Applied-Quorum".into(),
                opts.quorum_read.value().clone(),
            ));
        }
    }
    headers.push((
        "X-SpaceStorage-Applied-Timeout".into(),
        format_duration(*opts.timeout.value()),
    ));
    headers.push((
        "X-SpaceStorage-Options-Source".into(),
        format!(
            "quorum={quorum_source};timeout={}",
            source_word(&opts.timeout)
        ),
    ));
    headers
}

async fn write_reply<W: AsyncWrite + Unpin>(
    writer: &mut W,
    reply: &WebDavReply,
    session: &mut SessionState,
    method: &str,
) -> io::Result<()> {
    let bodyless = matches!(reply.status, 204 | 304);
    // HEAD sends the GET headers (including a `Content-Length`) but no body
    // (RFC 7231 §4.3.2), so the write below is also suppressed for HEAD.
    let head_request = method.eq_ignore_ascii_case("HEAD");
    let mut head = format!("HTTP/1.1 {} {}\r\n", reply.status, reply.reason);
    let has_length = reply
        .headers
        .iter()
        .any(|(k, _)| k.eq_ignore_ascii_case("content-length"));
    for (name, value) in &reply.headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    let success = reply.status < 400;
    for (name, value) in applied_option_headers(session, method, success) {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    if !has_length && !bodyless {
        let length = reply
            .stream
            .as_ref()
            .map(|s| s.total)
            .unwrap_or(reply.body.len() as u64);
        head.push_str(&format!("Content-Length: {length}\r\n"));
    }
    head.push_str("\r\n");
    writer.write_all(head.as_bytes()).await?;

    if !bodyless && !head_request {
        if let Some(stream) = &reply.stream {
            for index in 0..stream.chunk_count {
                let chunk = crate::stream::read_window(
                    &mut session.s3,
                    &stream.bucket,
                    &stream.staging,
                    index,
                )
                .map_err(s3_to_io)?;
                writer.write_all(&chunk).await?;
            }
        } else if !reply.body.is_empty() {
            writer.write_all(&reply.body).await?;
        }
    }
    writer.flush().await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::{DEMO_PASS, DEMO_USER, digest_response};
    use spacestorage_protocol_core::MismatchRefusal;
    use std::sync::RwLock;
    use tokio::io::{AsyncReadExt, AsyncWriteExt, duplex};

    /// The default `protocols.webdav.realm` (never the directive-name literal).
    const REALM: &str = "SpaceStorage";

    fn http_request(method: &str, path: &str, headers: &[(&str, &str)], body: &[u8]) -> Vec<u8> {
        let mut req = format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\n");
        for (k, v) in headers {
            req.push_str(&format!("{k}: {v}\r\n"));
        }
        req.push_str(&format!("Content-Length: {}\r\n\r\n", body.len()));
        let mut out = req.into_bytes();
        out.extend_from_slice(body);
        out
    }

    #[tokio::test]
    async fn serve_smoke_basic_auth() {
        let catalog = Arc::new(RwLock::new(ContainerCatalog::new()));
        let h = WebDavHandler::with_demo(Arc::clone(&catalog));
        let (mut client, server) = duplex(65536);
        let cancel = CancellationToken::new();
        let c2 = cancel.clone();
        let join = tokio::spawn(async move {
            h.serve(server, c2).await;
        });

        let mut buf = vec![0u8; 4096];

        client
            .write_all(&http_request(
                "MKCOL",
                "/dir",
                &[("Authorization", "Basic ZGVtbzpkZW1v")],
                b"",
            ))
            .await
            .unwrap();
        let n = client.read(&mut buf).await.unwrap();
        assert!(String::from_utf8_lossy(&buf[..n]).contains("201 Created"));

        client
            .write_all(&http_request(
                "PUT",
                "/dir/f",
                &[("Authorization", "Basic ZGVtbzpkZW1v")],
                b"hi",
            ))
            .await
            .unwrap();
        let n = client.read(&mut buf).await.unwrap();
        assert!(String::from_utf8_lossy(&buf[..n]).contains("201 Created"));

        client
            .write_all(&http_request(
                "GET",
                "/dir/f",
                &[("Authorization", "Basic ZGVtbzpkZW1v")],
                b"",
            ))
            .await
            .unwrap();
        let n = client.read(&mut buf).await.unwrap();
        let resp = String::from_utf8_lossy(&buf[..n]);
        assert!(resp.contains("200 OK"));
        assert!(resp.contains("hi"));

        client
            .write_all(&http_request(
                "PROPFIND",
                "/",
                &[("Authorization", "Basic ZGVtbzpkZW1v")],
                b"",
            ))
            .await
            .unwrap();
        let n = client.read(&mut buf).await.unwrap();
        assert!(String::from_utf8_lossy(&buf[..n]).contains("207 Multi-Status"));

        client
            .write_all(&http_request(
                "DELETE",
                "/dir/f",
                &[("Authorization", "Basic ZGVtbzpkZW1v")],
                b"",
            ))
            .await
            .unwrap();
        let n = client.read(&mut buf).await.unwrap();
        assert!(String::from_utf8_lossy(&buf[..n]).contains("204 No Content"));

        cancel.cancel();
        drop(client);
        let _ = join.await;
    }

    #[tokio::test]
    async fn idle_closes_after_handshake_on_keepalive() {
        let catalog = Arc::new(RwLock::new(ContainerCatalog::new()));
        let mut h = WebDavHandler::with_demo(Arc::clone(&catalog));
        h.protocol = h.protocol.with_request_limits(
            64 * 1024 * 1024,
            Duration::from_millis(50),
        );
        let (mut client, server) = duplex(8192);
        let cancel = CancellationToken::new();
        let c2 = cancel.clone();
        tokio::spawn(async move { h.serve(server, c2).await });
        client
            .write_all(&http_request(
                "OPTIONS",
                "/",
                &[
                    ("Authorization", "Basic ZGVtbzpkZW1v"),
                    ("Connection", "keep-alive"),
                ],
                b"",
            ))
            .await
            .unwrap();
        let mut buf = [0u8; 4096];
        let n = client.read(&mut buf).await.unwrap();
        assert!(n > 0);
        tokio::time::sleep(Duration::from_millis(120)).await;
        let n2 = client.read(&mut buf).await.unwrap_or(0);
        assert_eq!(n2, 0, "expected idle close");
        cancel.cancel();
    }

    #[tokio::test]
    async fn options_advertises_class_1_and_2() {
        let catalog = Arc::new(RwLock::new(ContainerCatalog::new()));
        let h = WebDavHandler::with_demo(catalog);
        let (mut client, server) = duplex(8192);
        let cancel = CancellationToken::new();
        let c2 = cancel.clone();
        tokio::spawn(async move {
            h.serve(server, c2).await;
        });

        client
            .write_all(&http_request(
                "OPTIONS",
                "/",
                &[("Authorization", "Basic ZGVtbzpkZW1v")],
                b"",
            ))
            .await
            .unwrap();
        let mut buf = vec![0u8; 4096];
        let n = client.read(&mut buf).await.unwrap();
        let resp = String::from_utf8_lossy(&buf[..n]);
        assert!(resp.contains("200 OK"));
        assert!(resp.contains("DAV: 1, 2"));
        assert!(resp.contains("MS-Author-Via: DAV"));
        assert!(resp.contains("Allow:"));

        cancel.cancel();
    }

    #[tokio::test]
    async fn chunked_put_round_trips() {
        let catalog = Arc::new(RwLock::new(ContainerCatalog::new()));
        let h = WebDavHandler::with_demo(catalog);
        let (mut client, server) = duplex(8192);
        let cancel = CancellationToken::new();
        let c2 = cancel.clone();
        tokio::spawn(async move {
            h.serve(server, c2).await;
        });

        let req = "PUT /c/f HTTP/1.1\r\nHost: localhost\r\n\
                   Authorization: Basic ZGVtbzpkZW1v\r\n\
                   Transfer-Encoding: chunked\r\n\r\n\
                   3\r\nabc\r\n2\r\nde\r\n0\r\n\r\n";
        client.write_all(req.as_bytes()).await.unwrap();
        let mut buf = vec![0u8; 4096];
        let n = client.read(&mut buf).await.unwrap();
        assert!(String::from_utf8_lossy(&buf[..n]).contains("201 Created"));

        client
            .write_all(&http_request(
                "GET",
                "/c/f",
                &[("Authorization", "Basic ZGVtbzpkZW1v")],
                b"",
            ))
            .await
            .unwrap();
        let n = client.read(&mut buf).await.unwrap();
        let resp = String::from_utf8_lossy(&buf[..n]);
        assert!(resp.contains("200 OK"));
        assert!(resp.ends_with("abcde") || resp.contains("abcde"));

        cancel.cancel();
    }

    #[tokio::test]
    async fn missing_auth_returns_401_with_both_schemes() {
        let catalog = Arc::new(RwLock::new(ContainerCatalog::new()));
        let h = WebDavHandler::with_demo(catalog);
        let (mut client, server) = duplex(8192);
        let cancel = CancellationToken::new();
        let c2 = cancel.clone();
        tokio::spawn(async move {
            h.serve(server, c2).await;
        });

        client
            .write_all(&http_request("GET", "/", &[], b""))
            .await
            .unwrap();
        let mut buf = vec![0u8; 4096];
        let n = client.read(&mut buf).await.unwrap();
        let resp = String::from_utf8_lossy(&buf[..n]);
        assert!(resp.contains("401 Unauthorized"));
        assert!(resp.contains("WWW-Authenticate: Basic"));
        assert!(resp.contains("WWW-Authenticate: Digest"));

        cancel.cancel();
    }

    #[tokio::test]
    async fn digest_auth_after_challenge() {
        let catalog = Arc::new(RwLock::new(ContainerCatalog::new()));
        let h = WebDavHandler::with_demo(catalog);
        let (mut client, server) = duplex(8192);
        let cancel = CancellationToken::new();
        let c2 = cancel.clone();
        tokio::spawn(async move {
            h.serve(server, c2).await;
        });

        client
            .write_all(&http_request("GET", "/x", &[], b""))
            .await
            .unwrap();
        let mut buf = vec![0u8; 4096];
        let n = client.read(&mut buf).await.unwrap();
        let resp = String::from_utf8_lossy(&buf[..n]);
        let nonce = resp
            .lines()
            .find(|l| l.contains("Digest") && l.contains("nonce="))
            .and_then(|l| l.split("nonce=\"").nth(1))
            .and_then(|s| s.split('"').next())
            .expect("nonce in challenge")
            .to_string();

        let nc = "00000001";
        let cnonce = "client";
        let response = digest_response(
            DEMO_USER, DEMO_PASS, REALM, "GET", "/x", &nonce, nc, cnonce, "auth",
        );
        let digest = format!(
            r#"Digest username="{DEMO_USER}", realm="{REALM}", nonce="{nonce}", uri="/x", response="{response}", qop=auth, nc={nc}, cnonce="{cnonce}""#
        );
        client
            .write_all(&http_request(
                "GET",
                "/x",
                &[("Authorization", &digest)],
                b"",
            ))
            .await
            .unwrap();
        let n = client.read(&mut buf).await.unwrap();
        let resp = String::from_utf8_lossy(&buf[..n]);
        assert!(resp.contains("404") || resp.contains("200"));

        cancel.cancel();
    }

    #[tokio::test]
    async fn signature_mismatch_closes_with_refusal() {
        let catalog = Arc::new(RwLock::new(ContainerCatalog::new()));
        let h = WebDavHandler::with_demo(catalog);
        let (mut client, server) = duplex(8192);
        let cancel = CancellationToken::new();
        let c2 = cancel.clone();
        tokio::spawn(async move {
            h.serve(server, c2).await;
        });

        client
            .write_all(b"\x04\x00\x00\x01\x05\x00\x00\x00\x00")
            .await
            .unwrap();
        let mut buf = vec![0u8; 512];
        let n = client.read(&mut buf).await.unwrap();
        let expected = MismatchRefusal::for_family(ProtocolFamily::WebDav);
        assert_eq!(&buf[..n], expected.body.as_slice());

        cancel.cancel();
    }
}
