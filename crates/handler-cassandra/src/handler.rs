//! Async CQL native v4/v5 serve loop (HandlersComplete smoke).

use std::sync::{Arc, RwLock};
use std::time::Duration;

use bytes::BytesMut;
use spacestorage_compat::{DialectProfile, LimitServices};
use spacestorage_protocol_core::{ProtocolFamily, default_timeout, peek_signature};
use spacestorage_types::ContainerCatalog;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio_util::sync::CancellationToken;
use tracing::debug;

use crate::ast::{Batch, BatchStatement, Statement};
use crate::cql::classify_cql;
use crate::engine::{CassandraEngine, EngineSession};
use crate::native;
use crate::dispatch::{CassandraReply, SessionState, dispatch_async, dispatch_cql};
use crate::frame::{
    OP_AUTH_RESPONSE, OP_BATCH, OP_EXECUTE, OP_OPTIONS, OP_PREPARE, OP_QUERY, OP_REGISTER,
    OP_STARTUP, TYPE_VARCHAR,
    VERSION_V4, encode_auth_success, encode_authenticate, encode_error, encode_prepared_result,
    encode_protocol_error, encode_ready, encode_rows_result, encode_supported_v4_only,
    encode_void_result,
    parse_execute_id, parse_options, parse_prepare_cql, parse_query_cql, parse_startup, read_bytes,
    try_decode_frame,
};
use spacestorage_tenancy::NamespaceControl;

#[derive(Debug, Clone, PartialEq, Eq)]
enum ConnPhase {
    PreAuth,
    Ready,
}

pub struct CassandraHandler {
    pub catalog: Arc<RwLock<ContainerCatalog>>,
    pub profile: DialectProfile,
    pub namespace: String,
    pub expected_user: String,
    pub expected_pass: String,
    pub limit_services: LimitServices,
    pub tenancy: Option<Arc<spacestorage_tenancy::Tenancy>>,
    pub namespace_control: Option<Arc<dyn NamespaceControl>>,
    /// The node's single time-series engine handle (`021` T180).
    pub timeseries: Option<spacestorage_query::SharedTimeseriesOps>,
    /// The real Cassandra engine. When present, the connection is served over
    /// the full native protocol by the engine; otherwise the historical
    /// classification-gated dialect path handles the connection.
    pub engine: Option<Arc<CassandraEngine>>,
    /// `031` T099: production credentials + namespace bindings from cluster state.
    pub production_auth: Option<Arc<crate::auth::ProductionAuth>>,
    /// Awaited before each CQL frame (`031` FR-009).
    pub identity_refresh: Option<IdentityRefresh>,
    /// `031` FR-027: close an idle connection after handshake.
    pub idle_timeout: Duration,
    /// `031` FR-027: configurable CQL frame body cap.
    pub max_frame_bytes: usize,
}

const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(5 * 60);

/// Awaited cluster-identity refresh installed by the node adapter.
pub type IdentityRefresh = Arc<
    dyn Fn() -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>
        + Send
        + Sync,
>;

/// Mirrors the bytes a `peek_signature` call consumed, so a refused peek can be
/// reconsidered by the engine path instead of being reported as a mismatch.
struct PeekedReader<R> {
    inner: R,
    seen: Vec<u8>,
}

impl<R: AsyncRead + Unpin> AsyncRead for PeekedReader<R> {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let this = self.get_mut();
        let before = buf.filled().len();
        let poll = std::pin::Pin::new(&mut this.inner).poll_read(cx, buf);
        if let std::task::Poll::Ready(Ok(())) = &poll {
            this.seen.extend_from_slice(&buf.filled()[before..]);
        }
        poll
    }
}

/// A native-protocol request envelope with a major we do not serve still starts
/// like the versions we do: request bit clear and an `OPTIONS`/`STARTUP` opcode.
fn looks_like_native_request(bytes: &[u8]) -> bool {
    bytes.len() >= 9 && bytes[0] & 0x80 == 0 && matches!(bytes[4], OP_OPTIONS | OP_STARTUP)
}

impl CassandraHandler {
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
            expected_user: "demo".into(),
            expected_pass: "demo".into(),
            limit_services,
            tenancy: None,
            namespace_control: None,
            timeseries: None,
            engine: None,
            production_auth: None,
            identity_refresh: None,
            idle_timeout: DEFAULT_IDLE_TIMEOUT,
            max_frame_bytes: crate::frame::MAX_BODY_LEN,
        }
    }

    pub fn with_identity_refresh(mut self, refresh: IdentityRefresh) -> Self {
        self.identity_refresh = Some(refresh);
        self
    }

    pub fn with_idle_timeout(mut self, idle_timeout: Duration) -> Self {
        self.idle_timeout = idle_timeout;
        self
    }

    pub fn with_max_frame_bytes(mut self, max_frame_bytes: u64) -> Self {
        self.max_frame_bytes = usize::try_from(max_frame_bytes)
            .unwrap_or(crate::frame::MAX_BODY_LEN)
            .min(crate::frame::MAX_BODY_LEN);
        self
    }

    /// Attach the real Cassandra engine; this switches the wire path from the
    /// legacy dialect bridge to the native protocol.
    pub fn with_engine(mut self, engine: Arc<CassandraEngine>) -> Self {
        self.engine = Some(engine);
        self
    }


    /// Copy this handler's configuration and bind it to `engine`. The node
    /// keeps one configured handler and clones it per connection once the
    /// engine is open.
    pub fn for_engine(&self, engine: Arc<CassandraEngine>) -> Self {
        Self {
            catalog: Arc::clone(&self.catalog),
            profile: self.profile,
            namespace: self.namespace.clone(),
            expected_user: self.expected_user.clone(),
            expected_pass: self.expected_pass.clone(),
            limit_services: self.limit_services.clone(),
            tenancy: self.tenancy.clone(),
            namespace_control: self.namespace_control.clone(),
            timeseries: self.timeseries.clone(),
            engine: Some(engine),
            production_auth: self.production_auth.clone(),
            identity_refresh: self.identity_refresh.clone(),
            idle_timeout: self.idle_timeout,
            max_frame_bytes: self.max_frame_bytes,
        }
    }

    /// `031` T099: authenticate production listeners against projected cluster
    /// principals and their one-namespace bindings.
    pub fn with_production_auth(mut self, auth: Arc<crate::auth::ProductionAuth>) -> Self {
        self.production_auth = Some(auth);
        self
    }

    /// Inject the node's one time-series engine handle (`021` T180; FR-116).
    pub fn with_timeseries(mut self, timeseries: spacestorage_query::SharedTimeseriesOps) -> Self {
        self.timeseries = Some(timeseries);
        self
    }

    pub fn with_tenancy(mut self, tenancy: Arc<spacestorage_tenancy::Tenancy>) -> Self {
        self.tenancy = Some(tenancy);
        self
    }

    pub fn with_namespace_control(mut self, control: Arc<dyn NamespaceControl>) -> Self {
        self.namespace_control = Some(control);
        self
    }

    pub async fn serve<S>(&self, stream: S, cancel: CancellationToken)
    where
        S: AsyncRead + AsyncWrite + Unpin + Send,
    {
        let (reader, mut writer) = tokio::io::split(stream);
        let mut peeked_reader = PeekedReader {
            inner: reader,
            seen: Vec::new(),
        };
        let peek = peek_signature(
            &mut peeked_reader,
            ProtocolFamily::Cassandra,
            default_timeout(),
        )
        .await;
        let PeekedReader {
            inner: mut reader,
            seen,
        } = peeked_reader;
        let mut buf = match peek {
            Ok(peeked) => BytesMut::from(peeked.as_slice()),
            Err((_err, _refusal)) => {
                // An unserved CQL major (e.g. v6) is still a native-protocol
                // client. Hand the consumed bytes to the engine path so the
                // version is refused by name (FR-CNP-001) instead of being
                // reported as a protocol-family mismatch.
                if self.engine.is_some() && looks_like_native_request(&seen) {
                    BytesMut::from(seen.as_slice())
                } else {
                    let frame = encode_protocol_error(VERSION_V4, 0, "protocol mismatch");
                    let _ = writer.write_all(&frame).await;
                    return;
                }
            }
        };

        if let Some(engine) = self.engine.clone() {
            self.serve_engine(reader, writer, buf, engine, cancel).await;
            return;
        }

        let production = self.production_auth.as_ref();
        let initial_namespace = if production.is_some() {
            String::new()
        } else {
            self.namespace.clone()
        };
        let mut session = SessionState {
            catalog: Arc::clone(&self.catalog),
            namespace: initial_namespace.clone(),
            bound_namespace: initial_namespace,
            profile: self.profile,
            prepared: std::collections::HashMap::new(),
            limit_services: self.limit_services.clone(),
            principal_hold: None,
            tenancy: self.tenancy.clone(),
            namespace_control: self.namespace_control.clone(),
            connection_quota: None,
            principal: None,
            principal_id: None,
            credential_generation: None,
            registry_accepted: false,
            timeseries: self.timeseries.clone(),
            admin_granted: production.is_none() && expected_is_admin(&self.expected_user),
            consistency: None,
            commit: None,
        };
        let mut phase = ConnPhase::PreAuth;
        let mut wire_version = VERSION_V4;
        let mut read_buf = vec![0u8; 4096];
        let idle_timeout = self.idle_timeout;
        let mut idle_deadline = tokio::time::Instant::now() + idle_timeout;

        loop {
            if cancel.is_cancelled() {
                break;
            }
            if let Some(refresh) = self.identity_refresh.as_ref() {
                refresh().await;
            }
            let before = buf.len();
            if !drain_frames(
                &mut buf,
                &mut writer,
                &mut session,
                &mut phase,
                &mut wire_version,
                &self.expected_user,
                &self.expected_pass,
                production,
                self.identity_refresh.as_ref(),
                self.max_frame_bytes,
            )
            .await
            {
                return;
            }
            if buf.len() < before {
                idle_deadline = tokio::time::Instant::now() + idle_timeout;
            }

            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = tokio::time::sleep_until(idle_deadline) => break,
                n = reader.read(&mut read_buf) => {
                    match n {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            buf.extend_from_slice(&read_buf[..n]);
                            if buf.len() > crate::frame::HEADER_LEN + self.max_frame_bytes {
                                let frame = crate::frame::encode_protocol_error(
                                    wire_version,
                                    0,
                                    "body too large",
                                );
                                let _ = writer.write_all(&frame).await;
                                let _ = writer.flush().await;
                                return;
                            }
                        }
                    }
                }
            }
        }
    }
}

async fn drain_frames<W: AsyncWrite + Unpin>(
    buf: &mut BytesMut,
    writer: &mut W,
    session: &mut SessionState,
    phase: &mut ConnPhase,
    wire_version: &mut u8,
    expected_user: &str,
    expected_pass: &str,
    production: Option<&Arc<crate::auth::ProductionAuth>>,
    identity_refresh: Option<&IdentityRefresh>,
    max_frame_bytes: usize,
) -> bool {
    loop {
        match crate::frame::try_decode_frame_limited(buf, max_frame_bytes) {
            Ok(None) => return true,
            Err(e) => {
                debug!(error = %e, "cql frame decode");
                let frame = encode_protocol_error(*wire_version, 0, &e.to_string());
                let _ = writer.write_all(&frame).await;
                return false;
            }
            Ok(Some(frame)) => {
                if let Some(refresh) = identity_refresh {
                    refresh().await;
                }
                *wire_version = frame.version & 0x7f;
                let replies = match handle_frame(
                    session,
                    phase,
                    &frame,
                    expected_user,
                    expected_pass,
                    production,
                )
                .await
                {
                    Ok(r) => r,
                    Err(msg) => {
                        vec![encode_error(
                            *wire_version,
                            frame.stream,
                            crate::frame::ERR_PROTOCOL,
                            &msg,
                        )]
                    }
                };
                for reply in replies {
                    if writer.write_all(&reply).await.is_err() {
                        return false;
                    }
                }
                if writer.flush().await.is_err() {
                    return false;
                }
            }
        }
    }
}

async fn handle_frame(
    session: &mut SessionState,
    phase: &mut ConnPhase,
    frame: &crate::frame::Frame,
    expected_user: &str,
    expected_pass: &str,
    production: Option<&Arc<crate::auth::ProductionAuth>>,
) -> Result<Vec<Vec<u8>>, String> {
    let v = frame.version;
    let stream = frame.stream;
    match frame.opcode {
        OP_OPTIONS
            if *phase == ConnPhase::Ready
                && production.is_some_and(|auth| {
                    match (session.principal_id, session.credential_generation) {
                        (Some(id), Some(generation)) => {
                            spacestorage_authz::session_still_valid(
                                auth.principals(),
                                id,
                                generation,
                            )
                            .is_none()
                        }
                        _ => true,
                    }
                }) =>
        {
            Err("connection is not authenticated".into())
        }
        OP_OPTIONS => {
            parse_options(&frame.body).map_err(|e| e.to_string())?;
            // The dialect path serves unframed v4; only the engine path speaks v5.
            Ok(vec![encode_supported_v4_only(v, stream)])
        }
        OP_STARTUP => {
            let opts = parse_startup(&frame.body).map_err(|e| e.to_string())?;
            if let Some(ks) = opts
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("KEYSPACE"))
                .map(|(_, v)| v.as_str())
            {
                if production.is_some() {
                    // Validated after credentials bind the one namespace.
                    session.namespace = ks.to_string();
                } else {
                    session.try_registry_accept_presented_keyspace(ks);
                }
            }
            Ok(vec![encode_authenticate(v, stream)])
        }
        OP_AUTH_RESPONSE if *phase == ConnPhase::PreAuth => {
            let mut off = 0;
            let token = read_bytes(&frame.body, &mut off).map_err(|e| e.to_string())?;
            let token = token.ok_or_else(|| "missing auth token".to_string())?;
            let (login, admin_granted) = if let Some(production) = production {
                let Some((user, password)) = sasl_plain_parts(&token) else {
                    return Ok(vec![encode_error(v, stream, 0x0100, "Invalid credentials")]);
                };
                let Some(record) = production.authenticate(&user, &password) else {
                    return Ok(vec![encode_error(v, stream, 0x0100, "Invalid credentials")]);
                };
                let requested = (!session.namespace.is_empty()).then_some(session.namespace.as_str());
                let bound = match production.bind_namespace(&user, requested) {
                    Ok(bound) => bound,
                    Err(message) => {
                        return Ok(vec![encode_error(v, stream, 0x0100, &message)]);
                    }
                };
                session.namespace = bound;
                session.principal_id = Some(record.id);
                session.credential_generation = Some(record.credential_generation);
                (user, record.cluster_admin)
            } else {
                if !check_sasl_plain(&token, expected_user, expected_pass) {
                    return Ok(vec![encode_error(
                        v,
                        stream,
                        0x0100, // AUTHENTICATION_ERROR
                        "Invalid credentials",
                    )]);
                }
                (expected_user.to_string(), expected_is_admin(expected_user))
            };
            if session.connection_quota.is_none() {
                match spacestorage_tenancy::bind_namespace_session_with_admin(
                    admin_granted,
                    session.tenancy.as_ref(),
                    &login,
                    session.namespace.as_str(),
                ) {
                    Ok(hold) => session.connection_quota = hold,
                    Err(err) => {
                        return Ok(vec![encode_error(v, stream, 0x0100, &err.to_string())]);
                    }
                }
            }
            if session.principal_hold.is_none() {
                match session.limit_services.try_hold_principal(&login) {
                    Ok(hold) => session.principal_hold = Some(hold),
                    Err(e) => {
                        return Ok(vec![encode_error(
                            v,
                            stream,
                            0x1001, // CONFIG_ERROR / overloaded-style
                            &e.to_string(),
                        )]);
                    }
                }
            }
            session.principal = Some(login);
            session.bound_namespace = session.namespace.clone();
            if production.is_some() {
                session.registry_accepted = true;
            }
            session.admin_granted = admin_granted;
            *phase = ConnPhase::Ready;
            Ok(vec![
                encode_auth_success(v, stream),
                encode_ready(v, stream),
            ])
        }
        OP_QUERY | OP_PREPARE | OP_EXECUTE
            if *phase == ConnPhase::Ready
                && production.is_some_and(|auth| {
                    match (session.principal_id, session.credential_generation) {
                        (Some(id), Some(generation)) => {
                            spacestorage_authz::session_still_valid(
                                auth.principals(),
                                id,
                                generation,
                            )
                            .is_none()
                        }
                        _ => true,
                    }
                }) =>
        {
            Err("connection is not authenticated".into())
        }
        OP_QUERY if *phase == ConnPhase::Ready => {
            let cql = parse_query_cql(&frame.body).map_err(|e| e.to_string())?;
            if let Err(e) = session
                .limit_services
                .limits()
                .check_query_text(cql.len() as u64)
            {
                return Ok(vec![encode_error(v, stream, 0x2200, &e.to_string())]);
            }
            // One entry point: a time-series statement is parsed and lowered,
            // every other statement keeps the classify → dispatch path.
            let reply = dispatch_cql(session, &cql).await;
            Ok(vec![reply_to_frame(v, stream, &reply)])
        }
        OP_PREPARE if *phase == ConnPhase::Ready => {
            let cql = parse_prepare_cql(&frame.body).map_err(|e| e.to_string())?;
            // Classify PREPARE as MUST, store CQL under id.
            let reply = dispatch_async(session, "PREPARE", &[&cql]).await;
            Ok(vec![reply_to_frame(v, stream, &reply)])
        }
        OP_EXECUTE if *phase == ConnPhase::Ready => {
            let id = parse_execute_id(&frame.body).map_err(|e| e.to_string())?;
            // Prepared id on the wire is the UTF-8 key stored at PREPARE time.
            let id_str = String::from_utf8_lossy(&id).into_owned();
            // A prepared time-series statement needs the async statement path;
            // every other prepared statement keeps the historical dispatch.
            let prepared = session.prepared.get(&id_str).cloned();
            let reply = match prepared {
                Some(cql)
                    if classify_cql(&cql)
                        .map(|(verb, _)| verb.eq_ignore_ascii_case("TS"))
                        .unwrap_or(false) =>
                {
                    dispatch_cql(session, &cql).await
                }
                _ => dispatch_async(session, "EXECUTE", &[&id_str]).await,
            };
            Ok(vec![reply_to_frame(v, stream, &reply)])
        }
        OP_QUERY | OP_PREPARE | OP_EXECUTE => Err("connection not ready".into()),
        _ => Err(format!("unsupported opcode 0x{:02x}", frame.opcode)),
    }
}

/// The `014` admin right this process can attest for a session. There is no
/// per-username ACL in the in-process dialect session, so the cluster-admin
/// credential is the only one granted `container_admin` (`FR-121`).
fn expected_is_admin(user: &str) -> bool {
    user == "admin"
}

fn check_sasl_plain(token: &[u8], user: &str, pass: &str) -> bool {
    let s = match std::str::from_utf8(token) {
        Ok(x) => x,
        Err(_) => return false,
    };
    let parts: Vec<&str> = s.split('\0').collect();
    if parts.len() < 3 {
        return false;
    }
    parts[1] == user && parts[2] == pass
}

fn reply_to_frame(version: u8, stream: i16, reply: &CassandraReply) -> Vec<u8> {
    match reply {
        CassandraReply::Ok => encode_void_result(version, stream),
        CassandraReply::Prepared(id) => {
            // Wire id as ASCII hex bytes (matches EXECUTE lookup).
            encode_prepared_result(version, stream, id.as_bytes())
        }
        CassandraReply::Rows(rows) => {
            let data: Vec<Vec<(&str, &str)>> = rows
                .iter()
                .map(|(k, v)| vec![("id", k.as_str()), ("v", v.as_str())])
                .collect();
            encode_rows_result(
                version,
                stream,
                &[("id", TYPE_VARCHAR), ("v", TYPE_VARCHAR)],
                &data,
            )
        }
        CassandraReply::Payload(payload) => {
            let data: Vec<Vec<(&str, &str)>> = vec![vec![("payload", payload.as_str())]];
            encode_rows_result(version, stream, &[("payload", TYPE_VARCHAR)], &data)
        }
        CassandraReply::Error { message, .. } => {
            encode_error(version, stream, crate::frame::ERR_PROTOCOL, message)
        }
    }
}

// ---------------------------------------------------------------------------
// Native protocol path (real engine)
// ---------------------------------------------------------------------------

/// Per-connection state for the engine-backed native protocol path.
struct NativeConn {
    session: EngineSession,
    authenticated: bool,
    /// Event types the client subscribed to through `REGISTER`
    /// (`TOPOLOGY_CHANGE`, `STATUS_CHANGE`, `SCHEMA_CHANGE`).
    registered: std::collections::BTreeSet<String>,
    /// Demo credential accepted when the persistent auth store has no matching
    /// role (keeps the in-process test fixtures working).
    fallback_user: String,
    fallback_pass: String,
    /// `031` T099: production projected principals; `None` keeps the lab path.
    production: Option<Arc<crate::auth::ProductionAuth>>,
    bound_namespace: Option<String>,
    cluster_admin: bool,
    presented_keyspace: Option<String>,
    principal_id: Option<uuid::Uuid>,
    credential_generation: Option<u64>,
}

impl CassandraHandler {
    async fn serve_engine<R, W>(
        &self,
        mut reader: R,
        mut writer: W,
        mut buf: BytesMut,
        engine: Arc<CassandraEngine>,
        cancel: CancellationToken,
    ) where
        R: AsyncRead + Unpin,
        W: AsyncWrite + Unpin,
    {
        let mut conn = NativeConn {
            session: EngineSession::new(self.namespace.clone()),
            authenticated: false,
            registered: Default::default(),
            fallback_user: self.expected_user.clone(),
            fallback_pass: self.expected_pass.clone(),
            production: self.production_auth.clone(),
            bound_namespace: None,
            cluster_admin: false,
            presented_keyspace: None,
            principal_id: None,
            credential_generation: None,
        };
        let mut read_buf = vec![0u8; 8192];
        let idle_timeout = self.idle_timeout;
        let mut idle_deadline = tokio::time::Instant::now() + idle_timeout;
        // The handshake is always unframed: a v5 client sends its first
        // envelopes the v4 way and v5 framing starts only after STARTUP is
        // answered. This matches Cassandra's `InitialConnectionHandler`.
        let mut codec = crate::framing::WireCodec::handshake()
            .with_max_body_len(self.max_frame_bytes);
        let mut events = engine.subscribe_events();
        loop {
            if cancel.is_cancelled() {
                break;
            }
            loop {
                let frames = match codec.decode(&mut buf) {
                    Ok(frames) => frames,
                    Err(e) => {
                        // FR-CNP-013: a frame-integrity failure is refused with
                        // a PROTOCOL_ERROR encoded by the codec currently in
                        // force — framed v5 after negotiation, plain v4 before
                        // it — then the connection closes. Order: error frame,
                        // then EOF (recorded in docs/cassandra/limitations.md).
                        let error = crate::error::CassandraError::Protocol(e.to_string());
                        let reply = native::encode_error(0x80 | codec.major(), 0, &error);
                        let _ = writer.write_all(&codec.encode(&reply)).await;
                        let _ = writer.flush().await;
                        return;
                    }
                };
                if frames.is_empty() {
                    break;
                }
                idle_deadline = tokio::time::Instant::now() + idle_timeout;
                for frame in frames {
                    if let Some(refresh) = self.identity_refresh.as_ref() {
                        refresh().await;
                    }
                    let tracing = frame.flags & native::HEADER_TRACING != 0;
                    let mut collector = if tracing {
                        let mut collector = crate::trace::TraceCollector::new();
                        collector.record("Request received");
                        Some(collector)
                    } else {
                        None
                    };
                    let mut replies = native_reply(&engine, &mut conn, &frame).await;
                    let trace_id = match (&collector, &replies.trace) {
                        (Some(_), Some(_)) => Some(uuid::Uuid::now_v7()),
                        _ => None,
                    };
                    if let (Some(collector), Some(info)) = (collector.take(), replies.trace.take()) {
                        let error = first_error_message(&replies.envelopes);
                        let coordinator = engine.config().node.address;
                        // The accept loop does not hand the handler a peer
                        // address, so `client` is recorded as unspecified.
                        let client = std::net::IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED);
                        let session = collector.finish(
                            trace_id.unwrap_or_else(uuid::Uuid::now_v7),
                            client,
                            coordinator,
                            info.command.to_string(),
                            info.request,
                            std::collections::BTreeMap::new(),
                            error.as_deref(),
                        );
                        engine.traces.record(session);
                    }
                    decorate_replies(&mut replies.envelopes, trace_id, &replies.warnings);
                    for reply in &replies.envelopes {
                        if writer.write_all(&codec.encode(reply)).await.is_err() {
                            return;
                        }
                    }
                    if writer.flush().await.is_err() {
                        return;
                    }
                    // STARTUP negotiates framing and compression: the response
                    // just written stays in the old format, everything after it
                    // uses the new codec.
                    if let Some(next) = replies.next_codec {
                        codec = next.with_max_body_len(self.max_frame_bytes);
                    }
                }
            }
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = tokio::time::sleep_until(idle_deadline) => break,
                event = events.recv() => match event {
                    Ok(event) => {
                        if let Some(refresh) = self.identity_refresh.as_ref() {
                            refresh().await;
                        }
                        if let Some(auth) = conn.production.as_ref() {
                            if conn.authenticated && !cassandra_session_still_valid(auth, &conn) {
                                return;
                            }
                        }
                        if conn.registered.contains(event.event_type()) {
                            let version = 0x80 | codec.major();
                            let envelope = native::encode_event(version, &event);
                            if writer.write_all(&codec.encode(&envelope)).await.is_err() {
                                return;
                            }
                            let _ = writer.flush().await;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                },
                n = reader.read(&mut read_buf) => match n {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        buf.extend_from_slice(&read_buf[..n]);
                        if buf.len() > crate::frame::HEADER_LEN + self.max_frame_bytes {
                            let error = crate::error::CassandraError::Protocol(
                                "body too large".into(),
                            );
                            let reply = native::encode_error(0x80 | codec.major(), 0, &error);
                            let _ = writer.write_all(&codec.encode(&reply)).await;
                            let _ = writer.flush().await;
                            return;
                        }
                    }
                },
            }
        }
    }
}

/// Protocol versions this node speaks.
fn supported_versions_message(requested: u8) -> String {
    format!(
        "Invalid or unsupported protocol version ({requested}); supported versions are (4/v4, 5/v5)"
    )
}

/// What to record in `system_traces` for this request.
struct TraceRequest {
    command: &'static str,
    request: String,
}

/// Replies produced for one request, plus the wire format that takes over once
/// the response has been written (negotiated by `STARTUP`).
struct NativeReplies {
    envelopes: Vec<Vec<u8>>,
    next_codec: Option<crate::framing::WireCodec>,
    warnings: Vec<String>,
    trace: Option<TraceRequest>,
}

impl NativeReplies {
    fn one(envelope: Vec<u8>) -> Self {
        Self {
            envelopes: vec![envelope],
            next_codec: None,
            warnings: Vec::new(),
            trace: None,
        }
    }

    fn many(envelopes: Vec<Vec<u8>>) -> Self {
        Self {
            envelopes,
            next_codec: None,
            warnings: Vec::new(),
            trace: None,
        }
    }

    fn traced(command: &'static str, request: impl Into<String>, envelopes: Vec<Vec<u8>>) -> Self {
        Self {
            envelopes,
            next_codec: None,
            warnings: Vec::new(),
            trace: Some(TraceRequest {
                command,
                request: request.into(),
            }),
        }
    }

    fn with_statement(command: &'static str, request: impl Into<String>, reply: StatementReply) -> Self {
        Self {
            envelopes: reply.envelopes,
            next_codec: None,
            warnings: reply.warnings,
            trace: Some(TraceRequest {
                command,
                request: request.into(),
            }),
        }
    }
}

/// Resolve the `COMPRESSION` startup option. Only LZ4 is implemented; any other
/// requested algorithm is refused instead of being silently ignored.
fn negotiate_compression(
    options: &[(String, String)],
) -> std::result::Result<Option<crate::framing::Compression>, String> {
    let Some((_, name)) = options
        .iter()
        .rfind(|(key, _)| key.eq_ignore_ascii_case("COMPRESSION"))
    else {
        return Ok(None);
    };
    if name.is_empty() {
        return Ok(None);
    }
    match crate::framing::Compression::parse(name) {
        Some(compression) => Ok(Some(compression)),
        None => Err(format!(
            "Unsupported compression type: {name}; supported: lz4"
        )),
    }
}

/// Message of the first ENVELOPE if it is an `ERROR`, for the trace log.
fn first_error_message(envelopes: &[Vec<u8>]) -> Option<String> {
    let envelope = envelopes.first()?;
    if envelope.len() < 9 || envelope[4] != 0x00 {
        return None;
    }
    let body = &envelope[9..];
    if body.len() < 6 {
        return None;
    }
    let len = u16::from_be_bytes([body[4], body[5]]) as usize;
    if body.len() < 6 + len {
        return None;
    }
    Some(String::from_utf8_lossy(&body[6..6 + len]).into_owned())
}

/// Prepend the `[uuid]` trace id and `[string list]` warnings to every reply
/// envelope, setting the matching header flags and rewriting the body length.
fn decorate_replies(envelopes: &mut [Vec<u8>], trace_id: Option<uuid::Uuid>, warnings: &[String]) {
    if trace_id.is_none() && warnings.is_empty() {
        return;
    }
    for envelope in envelopes {
        if envelope.len() < 9 {
            continue;
        }
        if trace_id.is_some() {
            envelope[1] |= native::HEADER_TRACING;
        }
        if !warnings.is_empty() {
            envelope[1] |= native::HEADER_WARNINGS;
        }
        let body = envelope.split_off(9);
        let mut decorated = Vec::with_capacity(body.len() + 16 + warnings.len() * 16);
        if let Some(id) = trace_id {
            decorated.extend_from_slice(id.as_bytes());
        }
        if !warnings.is_empty() {
            decorated.extend_from_slice(&(warnings.len() as u16).to_be_bytes());
            for warning in warnings {
                crate::frame::write_string(&mut decorated, warning);
            }
        }
        decorated.extend_from_slice(&body);
        let len = decorated.len() as u32;
        envelope[5..9].copy_from_slice(&len.to_be_bytes());
        envelope.extend_from_slice(&decorated);
    }
}

async fn native_reply(
    engine: &Arc<CassandraEngine>,
    conn: &mut NativeConn,
    frame: &crate::frame::Frame,
) -> NativeReplies {
    use crate::frame::*;
    let major = frame.version & 0x7f;
    let known_version = major == VERSION_V4 || major == VERSION_V5;
    let version = if known_version { frame.version } else { VERSION_V4 };
    let stream = frame.stream;
    let protocol_error = |message: String| {
        NativeReplies::one(native::encode_error(
            version,
            stream,
            &crate::error::CassandraError::Protocol(message),
        ))
    };

    // FR-CNP-001: only v4/v5 are served on the engine path. An unknown major is
    // refused before any opcode is dispatched, in the v4 layout the peer can
    // decode (0x84).
    if !known_version {
        return protocol_error(supported_versions_message(major));
    }

    match frame.opcode {
        OP_OPTIONS
            if conn.authenticated
                && conn.production.as_ref().is_some_and(|auth| {
                    !cassandra_session_still_valid(auth, conn)
                }) =>
        {
            conn.authenticated = false;
            protocol_error("connection is not authenticated".into())
        }
        OP_OPTIONS => NativeReplies::one(encode_supported(version, stream)),
        OP_STARTUP => {
            let options = match parse_startup(&frame.body) {
                Ok(options) => options,
                Err(e) => return protocol_error(e.to_string()),
            };
            let compression = match negotiate_compression(&options) {
                Ok(compression) => compression,
                Err(message) => return protocol_error(message),
            };
            if let Some(keyspace) = options
                .iter()
                .rfind(|(key, _)| key.eq_ignore_ascii_case("KEYSPACE"))
                .map(|(_, value)| value.to_ascii_lowercase())
            {
                if conn.production.is_some() {
                    conn.presented_keyspace = Some(keyspace);
                } else {
                    conn.session.keyspace = keyspace;
                }
            }
            // The STARTUP response itself is still written in the handshake
            // format; framing and compression start with the next frame.
            NativeReplies {
                envelopes: vec![encode_authenticate(version, stream)],
                next_codec: Some(crate::framing::WireCodec::new(major, compression)),
                warnings: Vec::new(),
                trace: None,
            }
        }
        OP_AUTH_RESPONSE => {
            let mut offset = 0;
            let token = match read_bytes(&frame.body, &mut offset) {
                Ok(Some(token)) => token,
                Ok(None) => return protocol_error("missing authentication token".into()),
                Err(e) => return protocol_error(e.to_string()),
            };
            let Some((user, password)) = sasl_plain_parts(&token) else {
                return NativeReplies::one(native::encode_error(
                    version,
                    stream,
                    &crate::error::CassandraError::BadCredentials(
                        "malformed SASL PLAIN token".into(),
                    ),
                ));
            };
            if let Some(production) = conn.production.clone() {
                let Some(record) = production.authenticate(&user, &password) else {
                    return NativeReplies::one(native::encode_error(
                        version,
                        stream,
                        &crate::error::CassandraError::BadCredentials(
                            "Provided username and/or password are incorrect".into(),
                        ),
                    ));
                };
                let bound = match production.bind_namespace(
                    &user,
                    conn.presented_keyspace.as_deref(),
                ) {
                    Ok(bound) => bound,
                    Err(message) => {
                        return NativeReplies::one(native::encode_error(
                            version,
                            stream,
                            &crate::error::CassandraError::Unauthorized(message),
                        ));
                    }
                };
                if engine.auth.authenticate(&user, &password).is_none() {
                    return NativeReplies::one(native::encode_error(
                        version,
                        stream,
                        &crate::error::CassandraError::BadCredentials(
                            "Provided username and/or password are incorrect".into(),
                        ),
                    ));
                }
                conn.session.keyspace = bound.clone();
                conn.bound_namespace = Some(bound);
                conn.cluster_admin = record.cluster_admin;
                conn.authenticated = true;
                conn.session.user = Some(user);
                conn.principal_id = Some(record.id);
                conn.credential_generation = Some(record.credential_generation);
            } else {
                let known_role = engine.auth.authenticate(&user, &password).is_some();
                let fallback = user == conn.fallback_user && password == conn.fallback_pass;
                if !known_role && !fallback {
                    return NativeReplies::one(native::encode_error(
                        version,
                        stream,
                        &crate::error::CassandraError::BadCredentials(
                            "Provided username and/or password are incorrect".into(),
                        ),
                    ));
                }
                conn.authenticated = true;
                conn.session.user = Some(user);
            }
            NativeReplies::many(vec![
                encode_auth_success(version, stream),
                encode_ready(version, stream),
            ])
        }
        OP_QUERY | OP_PREPARE | OP_EXECUTE | OP_BATCH | OP_REGISTER
            if !conn.authenticated =>
        {
            protocol_error("connection is not authenticated".into())
        }
        OP_QUERY | OP_PREPARE | OP_EXECUTE | OP_BATCH | OP_REGISTER
            if conn.production.as_ref().is_some_and(|auth| {
                !cassandra_session_still_valid(auth, conn)
            }) =>
        {
            conn.authenticated = false;
            protocol_error("connection is not authenticated".into())
        }
        OP_QUERY => {
            let (cql, options) = match native::decode_query(major, &frame.body, frame.flags) {
                Ok(decoded) => decoded,
                Err(e) => return protocol_error(e.to_string()),
            };
            if let Err(message) = validate_query_options(&options) {
                return protocol_error(message);
            }
            if let Some(keyspace) = &options.keyspace {
                if let Some(error) = production_keyspace_error(conn, keyspace) {
                    return NativeReplies::one(native::encode_error(
                        version,
                        stream,
                        &crate::error::CassandraError::Unauthorized(error),
                    ));
                }
                conn.session.keyspace = keyspace.to_ascii_lowercase();
            }
            let statement = match crate::parser::parse(&cql) {
                Ok(statement) => statement,
                Err(e) => {
                    let mut replies = NativeReplies::one(native::encode_error(
                        version,
                        stream,
                        &crate::error::CassandraError::Syntax(e.to_string()),
                    ));
                    replies.trace = Some(TraceRequest {
                        command: "QUERY",
                        request: cql,
                    });
                    return replies;
                }
            };
            if let Statement::Use(name) = &statement {
                if let Some(error) = production_keyspace_error(conn, name) {
                    return NativeReplies::one(native::encode_error(
                        version,
                        stream,
                        &crate::error::CassandraError::Unauthorized(error),
                    ));
                }
            }
            if let Some(error) = production_statement_error(conn, &statement) {
                return NativeReplies::one(native::encode_error(
                    version,
                    stream,
                    &crate::error::CassandraError::Unauthorized(error),
                ));
            }
            let reply = run_native_statement(
                engine,
                &mut conn.session,
                version,
                stream,
                statement,
                &options,
                None,
            )
            .await;
            NativeReplies::with_statement("QUERY", cql, reply)
        }
        OP_PREPARE => {
            let (cql, keyspace) = match native::decode_prepare(major, &frame.body, frame.flags) {
                Ok(decoded) => decoded,
                Err(e) => return protocol_error(e.to_string()),
            };
            let keyspace = keyspace
                .map(|keyspace| keyspace.to_ascii_lowercase())
                .unwrap_or_else(|| conn.session.keyspace.clone());
            if let Some(error) = production_keyspace_error(conn, &keyspace) {
                return NativeReplies::one(native::encode_error(
                    version,
                    stream,
                    &crate::error::CassandraError::Unauthorized(error),
                ));
            }
            if let Ok(statement) = crate::parser::parse(&cql) {
                if let Some(error) = production_statement_error(conn, &statement) {
                    return NativeReplies::one(native::encode_error(
                        version,
                        stream,
                        &crate::error::CassandraError::Unauthorized(error),
                    ));
                }
            }
            let envelope = match engine.prepare(&keyspace, &cql) {
                Ok(prepared) => {
                    let pk = pk_indexes(engine, &prepared);
                    native::encode_prepared(version, stream, &prepared, &pk)
                }
                Err(error) => native::encode_error(version, stream, &error),
            };
            NativeReplies::traced("PREPARE", cql, vec![envelope])
        }
        OP_EXECUTE => {
            let (id, client_metadata_id, options) =
                match native::decode_execute(major, &frame.body, frame.flags) {
                    Ok(decoded) => decoded,
                    Err(e) => return protocol_error(e.to_string()),
                };
            if let Err(message) = validate_query_options(&options) {
                return protocol_error(message);
            }
            let Some(prepared) = engine.prepared(&id) else {
                return NativeReplies::one(native::encode_error(
                    version,
                    stream,
                    &crate::error::CassandraError::Unprepared(id),
                ));
            };
            // A prepared statement keeps the keyspace it was prepared in; an
            // explicit v5 keyspace applies when the statement carries none.
            let mut session = conn.session.clone();
            if !prepared.keyspace.is_empty() {
                if let Some(error) = production_keyspace_error(conn, &prepared.keyspace) {
                    return NativeReplies::one(native::encode_error(
                        version,
                        stream,
                        &crate::error::CassandraError::Unauthorized(error),
                    ));
                }
                session.keyspace = prepared.keyspace.clone();
            } else if let Some(keyspace) = &options.keyspace {
                if let Some(error) = production_keyspace_error(conn, keyspace) {
                    return NativeReplies::one(native::encode_error(
                        version,
                        stream,
                        &crate::error::CassandraError::Unauthorized(error),
                    ));
                }
                session.keyspace = keyspace.to_ascii_lowercase();
            }
            if let Some(error) = production_statement_error(conn, &prepared.statement) {
                return NativeReplies::one(native::encode_error(
                    version,
                    stream,
                    &crate::error::CassandraError::Unauthorized(error),
                ));
            }
            let query = prepared.query.clone();
            let reply = run_native_statement(
                engine,
                &mut session,
                version,
                stream,
                prepared.statement.clone(),
                &options,
                Some(client_metadata_id),
            )
            .await;
            NativeReplies::with_statement("EXECUTE", query, reply)
        }
        OP_BATCH => {
            let (kind, entries, options) = match native::decode_batch(major, &frame.body, frame.flags)
            {
                Ok(decoded) => decoded,
                Err(e) => return protocol_error(e.to_string()),
            };
            if let Err(message) = validate_query_options(&options) {
                return protocol_error(message);
            }
            if let Some(keyspace) = &options.keyspace {
                if let Some(error) = production_keyspace_error(conn, keyspace) {
                    return NativeReplies::one(native::encode_error(
                        version,
                        stream,
                        &crate::error::CassandraError::Unauthorized(error),
                    ));
                }
                conn.session.keyspace = keyspace.to_ascii_lowercase();
            }
            let request = format!("BATCH ({} statements)", entries.len());
            match build_native_batch(engine, &conn.session.keyspace, kind, &entries) {
                Ok((batch, values)) => {
                    if let Some(error) =
                        production_statement_error(conn, &Statement::Batch(batch.clone()))
                    {
                        return NativeReplies::one(native::encode_error(
                            version,
                            stream,
                            &crate::error::CassandraError::Unauthorized(error),
                        ));
                    }
                    let reply = run_native_statement(
                        engine,
                        &mut conn.session,
                        version,
                        stream,
                        Statement::Batch(batch),
                        &native::QueryOptions {
                            values,
                            ..options
                        },
                        None,
                    )
                    .await;
                    NativeReplies::with_statement("BATCH", request, reply)
                }
                Err(error) => {
                    let mut replies =
                        NativeReplies::one(native::encode_error(version, stream, &error));
                    replies.trace = Some(TraceRequest {
                        command: "BATCH",
                        request,
                    });
                    replies
                }
            }
        }
        OP_REGISTER => match native::decode_register(&frame.body) {
            Ok(events) => {
                conn.registered.extend(events);
                NativeReplies::one(encode_ready(version, stream))
            }
            Err(e) => protocol_error(e.to_string()),
        },
        other => protocol_error(format!("unsupported opcode 0x{other:02x}")),
    }
}

fn cassandra_session_still_valid(
    auth: &crate::auth::ProductionAuth,
    conn: &NativeConn,
) -> bool {
    let (Some(id), Some(generation)) = (conn.principal_id, conn.credential_generation) else {
        return false;
    };
    spacestorage_authz::session_still_valid(auth.principals(), id, generation).is_some()
}

fn production_keyspace_error(conn: &NativeConn, keyspace: &str) -> Option<String> {
    let production = conn.production.as_ref()?;
    let login = conn.session.user.as_deref().unwrap_or("");
    let keyspace = keyspace.to_ascii_lowercase();
    if !conn.cluster_admin && conn.bound_namespace.as_deref() != Some(keyspace.as_str()) {
        return Some(format!(
            "AccessDenied{{verb=bind, datatype=keyspace, namespace={keyspace}}}"
        ));
    }
    production.bind_namespace(login, Some(&keyspace)).err()
}

fn push_table_keyspace(out: &mut Vec<String>, table: &crate::ast::TableRef) {
    if let Some(keyspace) = &table.keyspace {
        out.push(keyspace.to_ascii_lowercase());
    }
}

/// Keyspaces explicitly named by a statement (qualified tables, type/index
/// keyspaces, grants). Unqualified names use the bound session keyspace.
fn statement_explicit_keyspaces(statement: &Statement) -> Vec<String> {
    let mut out = Vec::new();
    match statement {
        Statement::Select(s) => push_table_keyspace(&mut out, &s.table),
        Statement::Insert(s) => push_table_keyspace(&mut out, &s.table),
        Statement::Update(s) => push_table_keyspace(&mut out, &s.table),
        Statement::Delete(s) => push_table_keyspace(&mut out, &s.table),
        Statement::Batch(batch) => {
            for inner in &batch.statements {
                match inner {
                    BatchStatement::Insert(s) => push_table_keyspace(&mut out, &s.table),
                    BatchStatement::Update(s) => push_table_keyspace(&mut out, &s.table),
                    BatchStatement::Delete(s) => push_table_keyspace(&mut out, &s.table),
                }
            }
        }
        Statement::CreateTable(s) => push_table_keyspace(&mut out, &s.table),
        Statement::AlterTable(s) => push_table_keyspace(&mut out, &s.table),
        Statement::DropTable { table, .. } => push_table_keyspace(&mut out, table),
        Statement::Truncate { table } => push_table_keyspace(&mut out, table),
        Statement::CreateIndex(s) => push_table_keyspace(&mut out, &s.table),
        Statement::CreateView(s) => {
            push_table_keyspace(&mut out, &s.view);
            push_table_keyspace(&mut out, &s.base);
        }
        Statement::DropView { view, .. } => push_table_keyspace(&mut out, view),
        Statement::CreateType(create) => {
            if let Some(keyspace) = &create.keyspace {
                out.push(keyspace.to_ascii_lowercase());
            }
        }
        Statement::AlterType(alter) => {
            if let Some(keyspace) = &alter.keyspace {
                out.push(keyspace.to_ascii_lowercase());
            }
        }
        Statement::DropIndex {
            keyspace: Some(keyspace),
            ..
        }
        | Statement::DropType {
            keyspace: Some(keyspace),
            ..
        } => out.push(keyspace.to_ascii_lowercase()),
        Statement::Grant(grant) | Statement::Revoke(grant) => match &grant.resource {
            crate::ast::Resource::Keyspace(keyspace) => out.push(keyspace.to_ascii_lowercase()),
            crate::ast::Resource::Table(table) => push_table_keyspace(&mut out, table),
            _ => {}
        },
        _ => {}
    }
    out
}

fn is_system_keyspace(keyspace: &str) -> bool {
    matches!(
        keyspace.to_ascii_lowercase().as_str(),
        "system"
            | "system_schema"
            | "system_auth"
            | "system_distributed"
            | "system_traces"
            | "system_views"
    )
}

/// Production gate for native CQL statements: keyspace DDL requires the
/// cluster-admin grant, and explicit keyspace references must stay inside the
/// principal's one bound namespace (cluster admins may use any registered
/// namespace). A tenant whose login string is `admin` gains nothing here.
fn production_statement_error(conn: &NativeConn, statement: &Statement) -> Option<String> {
    let production = conn.production.as_ref()?;
    match statement {
        Statement::CreateKeyspace(_) => {
            if !conn.cluster_admin {
                return Some("NotClusterAdmin".to_string());
            }
        }
        Statement::AlterKeyspace(alter) => {
            if !conn.cluster_admin {
                return Some("NotClusterAdmin".to_string());
            }
            if let Some(error) = production_keyspace_error(conn, &alter.name) {
                return Some(error);
            }
        }
        Statement::DropKeyspace { name, .. } => {
            if !conn.cluster_admin {
                return Some("NotClusterAdmin".to_string());
            }
            if let Some(error) = production_keyspace_error(conn, name) {
                return Some(error);
            }
        }
        _ => {}
    }
    let login = conn.session.user.as_deref().unwrap_or("");
    if production.principal(login).is_none() {
        return Some("principal is not provisioned".to_string());
    }
    for keyspace in statement_explicit_keyspaces(statement) {
        if is_system_keyspace(&keyspace) {
            continue;
        }
        if let Some(error) = production_keyspace_error(conn, &keyspace) {
            return Some(error);
        }
    }
    None
}

fn sasl_plain_parts(token: &[u8]) -> Option<(String, String)> {
    let text = std::str::from_utf8(token).ok()?;
    let parts: Vec<&str> = text.split('\0').collect();
    if parts.len() < 3 {
        return None;
    }
    Some((parts[1].to_string(), parts[2].to_string()))
}

/// Reject query options this build cannot honour instead of silently dropping
/// them. `Page_size_in_bytes` is implemented (it becomes a byte budget) and
/// `Serial_consistency` only constrains LWT reads, which are already
/// linearizable in this engine, so it is validated and accepted.
fn validate_query_options(options: &native::QueryOptions) -> std::result::Result<(), String> {
    if options.now_in_seconds.is_some() {
        return Err(
            "The `now_in_seconds` query option is not supported by this build".to_string(),
        );
    }
    if let Some(consistency) = options.serial_consistency {
        if !matches!(
            consistency,
            crate::engine::Consistency::Serial | crate::engine::Consistency::LocalSerial
        ) {
            return Err(format!(
                "Serial consistency must be SERIAL or LOCAL_SERIAL, got {consistency:?}"
            ));
        }
    }
    Ok(())
}

/// Apply the protocol's default write timestamp unless the statement already
/// carries `USING TIMESTAMP`.
fn apply_default_timestamp(statement: &mut Statement, timestamp: i64) {
    let timestamp = Some(crate::ast::Expr::Bare(timestamp.to_string()));
    match statement {
        Statement::Insert(insert) => {
            insert.timestamp.get_or_insert_with(|| timestamp.expect("set"));
        }
        Statement::Update(update) => {
            update.timestamp.get_or_insert_with(|| timestamp.expect("set"));
        }
        Statement::Delete(delete) => {
            delete.timestamp.get_or_insert_with(|| timestamp.expect("set"));
        }
        Statement::Batch(batch) => {
            batch.timestamp.get_or_insert_with(|| timestamp.expect("set"));
        }
        _ => {}
    }
}

/// The frames and warnings produced by one statement.
struct StatementReply {
    envelopes: Vec<Vec<u8>>,
    warnings: Vec<String>,
}

async fn run_native_statement(
    engine: &Arc<CassandraEngine>,
    session: &mut EngineSession,
    version: u8,
    stream: i16,
    mut statement: Statement,
    options: &native::QueryOptions,
    // Outer `None` = QUERY/BATCH (no result-metadata tracking). `Some(None)` is
    // a v5 EXECUTE whose client sent a null metadata id, which Cassandra treats
    // as a mismatch.
    client_metadata_id: Option<Option<Vec<u8>>>,
) -> StatementReply {
    if let Some(consistency) = options.consistency {
        session.consistency = consistency;
    }
    // The `DEFAULT_TIMESTAMP` query flag is the fallback write timestamp; an
    // explicit `USING TIMESTAMP` in the statement wins.
    if let Some(timestamp) = options.timestamp {
        apply_default_timestamp(&mut statement, timestamp);
    }
    if let Err(message) = validate_query_options(options) {
        return StatementReply {
            envelopes: native::respond(
                version,
                stream,
                Err(crate::error::CassandraError::Invalid(message)),
                false,
                false,
            ),
            warnings: Vec::new(),
        };
    }
    let idempotency = match crate::idempotency::token_from_custom_payload(&options.custom_payload) {
        Ok(token) => token,
        Err(message) => {
            return StatementReply {
                envelopes: native::respond(
                    version,
                    stream,
                    Err(crate::error::CassandraError::Invalid(message)),
                    false,
                    false,
                ),
                warnings: Vec::new(),
            };
        }
    };
    if let Err(message) = crate::idempotency::refuse_token_on_lwt(&statement, idempotency) {
        return StatementReply {
            envelopes: native::respond(
                version,
                stream,
                Err(crate::error::CassandraError::Invalid(message)),
                false,
                false,
            ),
            warnings: Vec::new(),
        };
    }
    session.write_idempotency = idempotency;
    let warnings = statement_warnings(engine, session, &statement);
    let select_options = crate::exec::SelectOptions {
        // FR-CNP-032: the `Page_size` flag is the only source of a page size;
        // its absence means unlimited (`exec.rs` maps `None` to `usize::MAX`).
        // The engine's `page_size` setting is not a cap and is not applied here.
        page_size: options.page_size,
        page_size_bytes: options.page_size_bytes,
        paging_state: options.paging_state.clone(),
        limit: None,
    };
    let result = engine
        .execute(session, &statement, &options.values, &select_options)
        .await;
    session.write_idempotency = None;
    // DDL is broadcast to every connection that registered for schema events.
    if let Ok(crate::exec::ExecResult::SchemaChange(changes)) = &result {
        for change in changes {
            engine.emit_event(crate::events::ServerEvent::Schema(change.clone()));
        }
    }
    // v5 metadata caching: the client echoes the id it got from PREPARE, and a
    // mismatch means the metadata about to be sent is new to it. LWT results
    // always carry metadata but never set the flag (CASSANDRA-13992): the
    // client must not cache `[applied]` metadata.
    let lwt = statement_has_conditions(&statement);
    let metadata_changed = match (&result, &client_metadata_id) {
        (Ok(crate::exec::ExecResult::Rows(rows)), Some(client)) => {
            version & 0x7f >= 5
                && !lwt
                && client.as_deref() != Some(native::result_metadata_id(&rows.columns).as_slice())
        }
        _ => false,
    };
    let skip_metadata = options.skip_metadata && !lwt && !metadata_changed;
    StatementReply {
        envelopes: native::respond(version, stream, result, skip_metadata, metadata_changed),
        warnings,
    }
}

/// True when the statement is a lightweight transaction, whose `[applied]`
/// result metadata must always be sent.
fn statement_has_conditions(statement: &Statement) -> bool {
    crate::idempotency::statement_is_lwt(statement)
}

/// Warnings Cassandra-style clients expect for patterns that are legal but
/// expensive or surprising. The set is deliberately small and factual.
fn statement_warnings(
    engine: &CassandraEngine,
    session: &EngineSession,
    statement: &Statement,
) -> Vec<String> {
    let Statement::Select(select) = statement else {
        return Vec::new();
    };
    let mut warnings = Vec::new();
    if select.allow_filtering {
        warnings.push(
            "SELECT with ALLOW FILTERING can read many rows and may be slow".to_string(),
        );
    }
    if select.items.iter().any(|item| item.is_aggregate()) {
        let keyspace = select
            .table
            .keyspace
            .clone()
            .unwrap_or_else(|| session.keyspace.clone());
        if let Some(table) = engine.schema().table(&keyspace, &select.table.name) {
            let restricted = table.partition_key.iter().all(|column| {
                select.where_clause.iter().any(|relation| {
                    relation.column.eq_ignore_ascii_case(column)
                        && matches!(
                            relation.op,
                            crate::ast::CompareOp::Eq | crate::ast::CompareOp::In
                        )
                })
            });
            if !restricted {
                warnings.push("Aggregation query used without partition key".to_string());
            }
        }
    }
    warnings
}

/// Assemble a native `BATCH` into one CQL batch and the concatenated value list.
fn build_native_batch(
    engine: &Arc<CassandraEngine>,
    keyspace: &str,
    kind: crate::ast::BatchKind,
    entries: &[native::NativeBatchStatement],
) -> crate::error::Result<(Batch, Vec<Option<Vec<u8>>>)> {
    use crate::error::CassandraError;
    let mut statements = Vec::with_capacity(entries.len());
    let mut values: Vec<Option<Vec<u8>>> = Vec::new();
    for entry in entries {
        let (mut statement, entry_values, entry_keyspace) = match entry {
            native::NativeBatchStatement::Text { query, values } => {
                let statement = crate::parser::parse(query)
                    .map_err(|e| CassandraError::Syntax(e.to_string()))?;
                (statement, values.clone(), keyspace.to_string())
            }
            native::NativeBatchStatement::Prepared { id, values } => {
                let Some(prepared) = engine.prepared(id) else {
                    return Err(CassandraError::Unprepared(id.clone()));
                };
                (
                    prepared.statement.clone(),
                    values.clone(),
                    prepared.keyspace.clone(),
                )
            }
        };
        crate::ast::shift_statement_markers(&mut statement, values.len());
        values.extend(entry_values);
        if let Some(table) = statement.table() {
            if table.keyspace.is_none() {
                let mut table_ref = table.clone();
                table_ref.keyspace = Some(entry_keyspace);
                match &mut statement {
                    Statement::Insert(insert) => insert.table = table_ref,
                    Statement::Update(update) => update.table = table_ref,
                    Statement::Delete(delete) => delete.table = table_ref,
                    _ => {}
                }
            }
        }
        match statement {
            Statement::Insert(insert) => {
                statements.push(BatchStatement::Insert(insert));
            }
            Statement::Update(update) => {
                statements.push(BatchStatement::Update(update));
            }
            Statement::Delete(delete) => {
                statements.push(BatchStatement::Delete(delete));
            }
            _ => {
                return Err(CassandraError::Invalid(
                    "Only INSERT, UPDATE and DELETE statements are allowed in BATCH".into(),
                ));
            }
        }
    }
    Ok((
        Batch {
            kind,
            statements,
            timestamp: None,
        },
        values,
    ))
}

/// Bind-marker positions that form the partition key, for token-aware routing.
fn pk_indexes(engine: &CassandraEngine, prepared: &crate::engine::Prepared) -> Vec<u16> {
    let schema = engine.schema();
    let Some(table_ref) = prepared.statement.table() else {
        return Vec::new();
    };
    let keyspace = table_ref
        .keyspace
        .as_deref()
        .unwrap_or(&prepared.keyspace);
    let Some(table) = schema.table(keyspace, &table_ref.name) else {
        return Vec::new();
    };
    table
        .partition_key
        .iter()
        .filter_map(|name| {
            prepared
                .bind_columns
                .iter()
                .position(|column| &column.name == name)
                .map(|index| index as u16)
        })
        .collect()
}


#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame::{
        OP_QUERY, OP_RESULT, OP_STARTUP, VERSION_V4, encode_frame, write_bytes, write_long_string,
        write_string_map,
    };
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn startup_body() -> Vec<u8> {
        let mut body = Vec::new();
        write_string_map(
            &mut body,
            &[("CQL_VERSION", "3.0.0"), ("DRIVER_NAME", "test")],
        );
        body
    }

    fn auth_plain(user: &str, pass: &str) -> Vec<u8> {
        let mut token = Vec::new();
        token.push(0);
        token.extend_from_slice(user.as_bytes());
        token.push(0);
        token.extend_from_slice(pass.as_bytes());
        let mut body = Vec::new();
        write_bytes(&mut body, &token);
        body
    }

    fn query_body(cql: &str) -> Vec<u8> {
        let mut body = Vec::new();
        write_long_string(&mut body, cql);
        body.extend_from_slice(&0x0001u16.to_be_bytes()); // ONE
        body
    }

    async fn read_one_frame(
        cr: &mut tokio::io::ReadHalf<tokio::io::DuplexStream>,
        acc: &mut BytesMut,
    ) -> crate::frame::Frame {
        loop {
            if let Ok(Some(f)) = try_decode_frame(acc) {
                return f;
            }
            let mut chunk = [0u8; 4096];
            let n = cr.read(&mut chunk).await.expect("read");
            assert!(n > 0, "unexpected eof");
            acc.extend_from_slice(&chunk[..n]);
        }
    }

    #[tokio::test]
    async fn handshake_and_crud_smoke() {
        let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
        let handler = CassandraHandler::with_demo(Arc::clone(&cat));
        let (client, server) = tokio::io::duplex(65536);
        let (mut cr, mut cw) = tokio::io::split(client);

        // Seed first frame before serve() peek to avoid handshake-timeout races.
        cw.write_all(&encode_frame(VERSION_V4, 0, OP_OPTIONS, 0, &[]))
            .await
            .unwrap();

        let cancel = CancellationToken::new();
        let c2 = cancel.clone();
        tokio::spawn(async move {
            handler.serve(server, c2).await;
        });

        let mut acc = BytesMut::new();
        let f = read_one_frame(&mut cr, &mut acc).await;
        assert_eq!(f.opcode, crate::frame::OP_SUPPORTED);

        cw.write_all(&encode_frame(VERSION_V4, 1, OP_STARTUP, 0, &startup_body()))
            .await
            .unwrap();
        let f = read_one_frame(&mut cr, &mut acc).await;
        assert_eq!(f.opcode, crate::frame::OP_AUTHENTICATE);

        cw.write_all(&encode_frame(
            VERSION_V4,
            1,
            OP_AUTH_RESPONSE,
            0,
            &auth_plain("demo", "demo"),
        ))
        .await
        .unwrap();
        let f1 = read_one_frame(&mut cr, &mut acc).await;
        assert_eq!(f1.opcode, crate::frame::OP_AUTH_SUCCESS);
        let f2 = read_one_frame(&mut cr, &mut acc).await;
        assert_eq!(f2.opcode, crate::frame::OP_READY);

        cw.write_all(&encode_frame(
            VERSION_V4,
            2,
            OP_QUERY,
            0,
            &query_body("CREATE TABLE t (id text PRIMARY KEY)"),
        ))
        .await
        .unwrap();
        let f = read_one_frame(&mut cr, &mut acc).await;
        assert_eq!(f.opcode, OP_RESULT);

        cw.write_all(&encode_frame(
            VERSION_V4,
            3,
            OP_QUERY,
            0,
            &query_body("INSERT INTO t (id, v) VALUES ('1', 'a')"),
        ))
        .await
        .unwrap();
        cw.write_all(&encode_frame(
            VERSION_V4,
            4,
            OP_QUERY,
            0,
            &query_body("SELECT v FROM t WHERE id='1'"),
        ))
        .await
        .unwrap();
        let _void = read_one_frame(&mut cr, &mut acc).await;
        let rows = read_one_frame(&mut cr, &mut acc).await;
        assert_eq!(rows.opcode, OP_RESULT);
        let kind = i32::from_be_bytes([rows.body[0], rows.body[1], rows.body[2], rows.body[3]]);
        assert_eq!(kind, crate::frame::RESULT_ROWS);

        cw.write_all(&encode_frame(
            VERSION_V4,
            5,
            OP_QUERY,
            0,
            &query_body("DROP TABLE t"),
        ))
        .await
        .unwrap();
        let _drop = read_one_frame(&mut cr, &mut acc).await;
        cancel.cancel();
    }

    #[tokio::test]
    async fn auth_ok_when_default_missing_from_registry() {
        use spacestorage_authz::Verb;
        use spacestorage_tenancy::Tenancy;

        let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
        let tenancy = Arc::new(Tenancy::new());
        tenancy
            .registry
            .lock()
            .create(Verb::CLUSTER_ADMIN.bits(), "acme")
            .unwrap();
        let handler = CassandraHandler::with_demo(Arc::clone(&cat)).with_tenancy(tenancy);
        let (client, server) = tokio::io::duplex(65536);
        let (mut cr, mut cw) = tokio::io::split(client);
        cw.write_all(&encode_frame(VERSION_V4, 0, OP_OPTIONS, 0, &[]))
            .await
            .unwrap();
        let cancel = CancellationToken::new();
        let c2 = cancel.clone();
        tokio::spawn(async move {
            handler.serve(server, c2).await;
        });

        let mut acc = BytesMut::new();
        let _ = read_one_frame(&mut cr, &mut acc).await;
        cw.write_all(&encode_frame(VERSION_V4, 1, OP_STARTUP, 0, &startup_body()))
            .await
            .unwrap();
        let _ = read_one_frame(&mut cr, &mut acc).await;
        cw.write_all(&encode_frame(
            VERSION_V4,
            1,
            OP_AUTH_RESPONSE,
            0,
            &auth_plain("demo", "demo"),
        ))
        .await
        .unwrap();
        let f1 = read_one_frame(&mut cr, &mut acc).await;
        assert_eq!(f1.opcode, crate::frame::OP_AUTH_SUCCESS);
        let f2 = read_one_frame(&mut cr, &mut acc).await;
        assert_eq!(f2.opcode, crate::frame::OP_READY);

        cw.write_all(&encode_frame(
            VERSION_V4,
            2,
            OP_QUERY,
            0,
            &query_body("SELECT * FROM t"),
        ))
        .await
        .unwrap();
        let err = read_one_frame(&mut cr, &mut acc).await;
        assert_eq!(err.opcode, crate::frame::OP_ERROR);
        cancel.cancel();
    }

    #[tokio::test]
    async fn mismatch_sends_error_and_closes() {
        let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
        let handler = CassandraHandler::with_demo(cat);
        let (client, server) = tokio::io::duplex(4096);
        let cancel = CancellationToken::new();
        tokio::spawn(async move {
            handler.serve(server, cancel).await;
        });

        let (mut cr, mut cw) = tokio::io::split(client);
        cw.write_all(b"GET / HTTP/1.1\r\n\r\n").await.unwrap();
        cw.flush().await.unwrap();
        let mut rx = vec![0u8; 256];
        let n = cr.read(&mut rx).await.unwrap();
        assert!(n > 0);
        let mut buf = BytesMut::from(&rx[..n]);
        let f = try_decode_frame(&mut buf).unwrap().unwrap();
        assert_eq!(f.opcode, crate::frame::OP_ERROR);
    }
}
