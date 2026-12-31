//! ClickHouse native protocol serve (Hello / Query smoke).

use std::sync::{Arc, RwLock};
use std::time::Instant;

use bytes::BytesMut;
use spacestorage_compat::{DialectProfile, LimitServices};
use spacestorage_protocol_core::{ProtocolFamily, default_timeout, peek_signature};
use spacestorage_types::ContainerCatalog;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio_util::sync::CancellationToken;

use spacestorage_tenancy::NamespaceControl;
use spacestorage_storage::blocking::SeamLog;

use spacestorage_query::columnar_ir::OutputFormat;

use crate::dispatch::{ClickHouseReply, SessionState, WireException};
use crate::namespace_admin::try_namespace_admin_sql;
use crate::sql::{execute_sql_with_format, is_insert_format_sql};

#[derive(Clone)]
pub struct ClickHouseNativeHandler {
    pub catalog: Arc<RwLock<ContainerCatalog>>,
    pub profile: DialectProfile,
    pub namespace: String,
    pub limit_services: LimitServices,
    pub tenancy: Option<Arc<spacestorage_tenancy::Tenancy>>,
    pub namespace_control: Option<Arc<dyn NamespaceControl>>,
    /// The node's single time-series engine handle (`021` T180).
    pub timeseries: Option<spacestorage_query::SharedTimeseriesOps>,
    /// Whether sessions of this handler hold the `014` `container_admin` right.
    pub admin_granted: bool,
    /// The node's one columnar engine (`025` T133), when the feature is on.
    pub columnar: Arc<std::sync::RwLock<Option<spacestorage_query::capability::SharedColumnarOps>>>,
    /// Blocking-seam log for the format encoders (`T230`).
    pub seam: SeamLog,
    /// `T249`: the product `014` credential store. `None` keeps the demo pair.
    pub auth: Option<Arc<crate::auth::ClickHouseAuth>>,
    /// Awaited before Hello and before each query (`031` FR-009).
    pub identity_refresh: Option<crate::http::IdentityRefresh>,
    /// `031` FR-027: close an idle native connection after Hello.
    pub idle_timeout: std::time::Duration,
    /// `031` FR-027: native Hello/query buffer cap.
    pub max_body_bytes: u64,
}

const DEFAULT_IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2 * 60);

impl ClickHouseNativeHandler {
    pub fn with_demo(catalog: Arc<RwLock<ContainerCatalog>>) -> Self {
        // `031` FR-017: lab still authenticates explicitly (`demo`/`demo`).
        Self::with_limits(catalog, LimitServices::built_in()).with_auth(Arc::new(
            crate::auth::ClickHouseAuth::bootstrap("demo", "demo", "demo"),
        ))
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
            namespace_control: None,
            timeseries: None,
            admin_granted: false,
            columnar: Arc::new(std::sync::RwLock::new(None)),
            seam: SeamLog::new(),
            auth: None,
            identity_refresh: None,
            idle_timeout: DEFAULT_IDLE_TIMEOUT,
            max_body_bytes: 64 * 1024 * 1024,
        }
    }

    pub fn with_identity_refresh(mut self, refresh: crate::http::IdentityRefresh) -> Self {
        self.identity_refresh = Some(refresh);
        self
    }

    pub fn with_idle_timeout(mut self, idle_timeout: std::time::Duration) -> Self {
        self.idle_timeout = idle_timeout;
        self
    }

    pub fn with_max_body_bytes(mut self, max_body_bytes: u64) -> Self {
        self.max_body_bytes = max_body_bytes;
        self
    }

    /// Inject the node's one time-series engine handle (`021` T180; FR-116).
    pub fn with_timeseries(mut self, timeseries: spacestorage_query::SharedTimeseriesOps) -> Self {
        self.timeseries = Some(timeseries);
        self
    }

    /// Inject the node's one columnar engine (`025` T133).
    pub fn with_columnar(
        mut self,
        columnar: spacestorage_query::capability::SharedColumnarOps,
    ) -> Self {
        *self.columnar.write().expect("columnar slot") = Some(columnar);
        self
    }

    /// Share the node's columnar slot so the engine opened during restore is
    /// visible to every connection without re-registering the handler (`025` T133).
    pub fn with_columnar_slot(
        mut self,
        columnar: Arc<std::sync::RwLock<Option<spacestorage_query::capability::SharedColumnarOps>>>,
    ) -> Self {
        self.columnar = columnar;
        self
    }

    /// Grant (or withhold) the `014` `container_admin` right.
    pub fn with_admin_granted(mut self, granted: bool) -> Self {
        self.admin_granted = granted;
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

    /// `T249`: authenticate every Hello through the product `014` store and
    /// confine each login to its bound namespace.
    pub fn with_auth(mut self, auth: Arc<crate::auth::ClickHouseAuth>) -> Self {
        self.auth = Some(auth);
        self
    }

    pub async fn serve<S>(&self, mut stream: S, cancel: CancellationToken)
    where
        S: AsyncRead + AsyncWrite + Unpin + Send,
    {
        let peeked = match peek_signature(
            &mut stream,
            ProtocolFamily::ClickHouseNative,
            default_timeout(),
        )
        .await
        {
            Ok(buf) => buf,
            Err((_err, refusal)) => {
                let _ = stream.write_all(&refusal.body).await;
                let _ = stream.shutdown().await;
                return;
            }
        };

        let mut buf = BytesMut::from(peeked.as_slice());
        let mut session = SessionState {
            catalog: Arc::clone(&self.catalog),
            namespace: self.namespace.clone(),
            profile: self.profile,
            protocol: spacestorage_compat::ProtocolId::ClickHouse,
            limit_services: self.limit_services.clone(),
            principal_hold: None,
            tenancy: self.tenancy.clone(),
            namespace_control: self.namespace_control.clone(),
            connection_quota: None,
            connection_charged_namespace: None,
            principal: None,
            auth: self.auth.clone(),
            principal_namespace: None,
            registry_accepted: false,
            timeseries: self.timeseries.clone(),
            admin_granted: self.admin_granted,
            columnar: self.columnar.read().expect("columnar slot").clone(),
            planner: None,
            cancel: spacestorage_query::CancelToken::new(),
            read_consistency: None,
            settings: Default::default(),
            parameters: Default::default(),
        };

        // Finish Hello if incomplete, then reply.
        let mut hello_database = None;
        let mut hello_credentials = None;
        let hello_idle_deadline = tokio::time::Instant::now() + self.idle_timeout;
        loop {
            match consume_client_hello(&mut buf) {
                HelloParse::Incomplete => {
                    let mut tmp = [0u8; 256];
                    let read = tokio::select! {
                        _ = cancel.cancelled() => return,
                        _ = tokio::time::sleep_until(hello_idle_deadline) => return,
                        read = stream.read(&mut tmp) => read,
                    };
                    match read {
                        Ok(0) | Err(_) => return,
                        Ok(n) => {
                            buf.extend_from_slice(&tmp[..n]);
                            if buf.len() as u64 > self.max_body_bytes {
                                let _ = stream
                                    .write_all(&encode_exception_frame(
                                        1000,
                                        "POCO_EXCEPTION",
                                        "protocol limit exceeded",
                                    ))
                                    .await;
                                return;
                            }
                        }
                    }
                }
                HelloParse::Complete {
                    database,
                    user,
                    password,
                } => {
                    hello_database = database;
                    hello_credentials = user.map(|user| (user, password.unwrap_or_default()));
                    break;
                }
            }
        }
        // `T249`: the product `014` store decides the principal before any
        // namespace or registry work. A Hello without credentials is `516`;
        // `031` FR-017: a listener with no identity store fails closed too.
        let Some(auth) = self.auth.as_deref() else {
            let _ = stream
                .write_all(&encode_exception_frame(
                    516,
                    "AUTHENTICATION_FAILED",
                    "no identity store is wired into this listener",
                ))
                .await;
            let _ = stream.shutdown().await;
            return;
        };
        let Some((user, password)) = hello_credentials.as_ref() else {
            let _ = stream
                .write_all(&encode_exception_frame(
                    516,
                    "AUTHENTICATION_FAILED",
                    "the native Hello carries no user/password",
                ))
                .await;
            let _ = stream.shutdown().await;
            return;
        };
        if user.is_empty() || password.is_empty() {
            let _ = stream
                .write_all(&encode_exception_frame(
                    516,
                    "AUTHENTICATION_FAILED",
                    "the native Hello carries an empty user or password",
                ))
                .await;
            let _ = stream.shutdown().await;
            return;
        }
        if let Some(refresh) = self.identity_refresh.as_ref() {
            refresh().await;
        }
        if !auth.verify(user, password) {
            let _ = stream
                .write_all(&encode_exception_frame(
                    516,
                    "AUTHENTICATION_FAILED",
                    "the supplied credentials are not valid",
                ))
                .await;
            let _ = stream.shutdown().await;
            return;
        }
        let principal = user.clone();
        let session_auth = auth
            .principals()
            .get(&principal)
            .map(|record| (record.id, record.credential_generation));
        // `T249`: bind the principal to its namespace. A foreign Hello database
        // is `497` before the registry is consulted, so no table/schema leaks.
        if let Err(exception) =
            session.bind_product_principal(&principal, hello_database.as_deref())
        {
            let _ = stream
                .write_all(&encode_exception_frame(
                    exception.code as i32,
                    &exception.name,
                    &exception.message,
                ))
                .await;
            let _ = stream.shutdown().await;
            return;
        }
        // Native Hello completes handshake; an error here is a ClickHouse
        // Exception packet, not a plain-text line (`025` T119/T123).
        if let Some(db) = hello_database.as_deref() {
            if let Err(err) = session.try_registry_accept_presented_database(db) {
                let code = match &err {
                    spacestorage_tenancy::TenancyError::NamespaceNotFound { .. } => 81,
                    _ => 516,
                };
                let name = if code == 81 {
                    "UNKNOWN_DATABASE"
                } else {
                    "AUTHENTICATION_FAILED"
                };
                let _ = stream
                    .write_all(&encode_exception_frame(code, name, &err.to_string()))
                    .await;
                let _ = stream.shutdown().await;
                return;
            }
        }
        if session.principal_hold.is_none() {
            match session.limit_services.try_hold_principal(&principal) {
                Ok(hold) => session.principal_hold = Some(hold),
                Err(e) => {
                    let _ = stream
                        .write_all(&encode_exception_frame(201, "QUOTA_EXCEEDED", &e.to_string()))
                        .await;
                    let _ = stream.shutdown().await;
                    return;
                }
            }
        }
        if stream.write_all(&encode_server_hello()).await.is_err() {
            return;
        }

        let mut tmp = [0u8; 4096];
        let idle_timeout = self.idle_timeout;
        let mut idle_deadline = tokio::time::Instant::now() + idle_timeout;
        loop {
            tokio::select! {
                _ = cancel.cancelled() => {
                    session.cancel.cancel();
                    break;
                }
                _ = tokio::time::sleep_until(idle_deadline) => {
                    session.cancel.cancel();
                    break;
                }
                n = stream.read(&mut tmp) => {
                    match n {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            buf.extend_from_slice(&tmp[..n]);
                            if buf.len() as u64 > self.max_body_bytes {
                                let _ = stream
                                    .write_all(&encode_exception_frame(
                                        1000,
                                        "POCO_EXCEPTION",
                                        "protocol limit exceeded",
                                    ))
                                    .await;
                                session.cancel.cancel();
                                break;
                            }
                            while let Some(packet) = try_take_packet(&mut buf) {
                                idle_deadline = tokio::time::Instant::now() + idle_timeout;
                                match packet {
                                    ClientPacket::Ping => {
                                        if let Some(refresh) = self.identity_refresh.as_ref() {
                                            refresh().await;
                                        }
                                        if !native_principal_still_enabled(
                                            self.auth.as_deref(),
                                            session_auth,
                                        ) {
                                            let _ = stream
                                                .write_all(&encode_exception_frame(
                                                    516,
                                                    "AUTHENTICATION_FAILED",
                                                    "principal disabled",
                                                ))
                                                .await;
                                            return;
                                        }
                                        if stream.write_all(&encode_pong()).await.is_err() {
                                            return;
                                        }
                                    }
                                    ClientPacket::Cancel => {
                                        if let Some(refresh) = self.identity_refresh.as_ref() {
                                            refresh().await;
                                        }
                                        if !native_principal_still_enabled(
                                            self.auth.as_deref(),
                                            session_auth,
                                        ) {
                                            let _ = stream
                                                .write_all(&encode_exception_frame(
                                                    516,
                                                    "AUTHENTICATION_FAILED",
                                                    "principal disabled",
                                                ))
                                                .await;
                                            return;
                                        }
                                        // W1 cancels before execution: the server has
                                        // no long-running query state on this frame.
                                        if stream.write_all(&encode_end_of_stream()).await.is_err() {
                                            return;
                                        }
                                    }
                                    ClientPacket::FullQueryFrame { offset } => {
                                        // `025` T216: a stock client's full Query frame is
                                        // refused at the first field this build does not
                                        // implement. The frame boundary is unknown, so the
                                        // stream is desynchronised: answer, then close.
                                        let message = format!(
                                            "full ClickHouse Query frame from a stock client: client_info at byte offset {offset} is not implemented; use the simplified Query frame (packet 1 | len-prefixed SQL | settings | stage | compression | empty query)"
                                        );
                                        let _ = stream
                                            .write_all(&encode_exception_frame(
                                                62,
                                                "SYNTAX_ERROR",
                                                &message,
                                            ))
                                            .await;
                                        let _ = stream.shutdown().await;
                                        return;
                                    }
                                    ClientPacket::RefusedQueryFrame { code, message } => {
                                        // `025` T216: the frame was consumed in full, so the
                                        // refusal keeps the connection usable.
                                        let name = if code == 48 {
                                            "NOT_IMPLEMENTED"
                                        } else {
                                            "SYNTAX_ERROR"
                                        };
                                        let code = i32::try_from(code).unwrap_or(1000);
                                        if stream
                                            .write_all(&encode_exception_frame(code, name, &message))
                                            .await
                                            .is_err()
                                        {
                                            return;
                                        }
                                    }
                                    ClientPacket::Query(sql) => {
                                        if let Some(refresh) = self.identity_refresh.as_ref() {
                                            refresh().await;
                                        }
                                        if !native_principal_still_enabled(
                                            self.auth.as_deref(),
                                            session_auth,
                                        ) {
                                            let _ = stream
                                                .write_all(&encode_exception_frame(
                                                    516,
                                                    "AUTHENTICATION_FAILED",
                                                    "principal disabled",
                                                ))
                                                .await;
                                            return;
                                        }
                                        session.parameters.clear();
                                        let reply = if let Some(r) =
                                            try_namespace_admin_sql(&mut session, &sql).await
                                        {
                                            r
                                        } else if is_insert_format_sql(&sql) {
                                            // The native protocol carries data in
                                            // blocks, not an out-of-band payload;
                                            // `T173` input is the HTTP query/body
                                            // form in this build.
                                            ClickHouseReply::Exception(WireException::new(
                                                48,
                                                "NOT_IMPLEMENTED",
                                                "INSERT ... FORMAT input requires the HTTP query/body form; the native protocol path does not carry a format payload",
                                            ))
                                        } else {
                                            // The native transport is always columnar.
                                            execute_sql_with_format(
                                                &mut session,
                                                &sql,
                                                Some(OutputFormat::Native),
                                            )
                                            .await
                                        };
                                        if write_query_result(
                                            &mut stream,
                                            &reply,
                                            &session.cancel,
                                            &self.seam,
                                        )
                                        .await
                                        .is_err()
                                        {
                                            return;
                                        }
                                    }
                                    ClientPacket::QueryWithParameters { sql, parameters } => {
                                        if let Some(refresh) = self.identity_refresh.as_ref() {
                                            refresh().await;
                                        }
                                        if !native_principal_still_enabled(
                                            self.auth.as_deref(),
                                            session_auth,
                                        ) {
                                            let _ = stream
                                                .write_all(&encode_exception_frame(
                                                    516,
                                                    "AUTHENTICATION_FAILED",
                                                    "principal disabled",
                                                ))
                                                .await;
                                            return;
                                        }
                                        session.parameters = parameters;
                                        let reply = if let Some(r) =
                                            try_namespace_admin_sql(&mut session, &sql).await
                                        {
                                            r
                                        } else if is_insert_format_sql(&sql) {
                                            ClickHouseReply::Exception(WireException::new(
                                                48,
                                                "NOT_IMPLEMENTED",
                                                "INSERT ... FORMAT input requires the HTTP query/body form; the native protocol path does not carry a format payload",
                                            ))
                                        } else {
                                            execute_sql_with_format(
                                                &mut session,
                                                &sql,
                                                Some(OutputFormat::Native),
                                            )
                                            .await
                                        };
                                        if write_query_result(
                                            &mut stream,
                                            &reply,
                                            &session.cancel,
                                            &self.seam,
                                        )
                                        .await
                                        .is_err()
                                        {
                                            return;
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        session.cancel.cancel();
    }
}

pub(crate) fn write_var_uint(out: &mut Vec<u8>, mut x: u64) {
    while x >= 0x80 {
        out.push((x as u8) | 0x80);
        x >>= 7;
    }
    out.push(x as u8);
}

pub(crate) fn write_string(out: &mut Vec<u8>, s: &str) {
    write_var_uint(out, s.len() as u64);
    out.extend_from_slice(s.as_bytes());
}

fn read_var_uint(buf: &mut BytesMut) -> Option<u64> {
    let mut x = 0u64;
    let mut s = 0u32;
    let mut i = 0;
    while i < buf.len() && i < 10 {
        let b = buf[i];
        if b < 0x80 {
            x |= (b as u64) << s;
            let _ = buf.split_to(i + 1);
            return Some(x);
        }
        x |= ((b & 0x7f) as u64) << s;
        s += 7;
        i += 1;
    }
    None
}

fn read_string(buf: &mut BytesMut) -> Option<String> {
    let snapshot = buf.clone();
    let len = match read_var_uint(buf) {
        Some(l) => l as usize,
        None => {
            *buf = snapshot;
            return None;
        }
    };
    if len > 64 * 1024 * 1024 {
        *buf = snapshot;
        return None;
    }
    if buf.len() < len {
        *buf = snapshot;
        return None;
    }
    let bytes = buf.split_to(len);
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

enum HelloParse {
    Incomplete,
    Complete {
        database: Option<String>,
        user: Option<String>,
        password: Option<String>,
    },
}

/// Client Hello starts with packet type 0, a length-prefixed name, four version
/// fields, then the optional database, user and password strings (`T249`).
fn consume_client_hello(buf: &mut BytesMut) -> HelloParse {
    let snapshot = buf.clone();
    let Some(packet) = read_var_uint(buf) else {
        *buf = snapshot;
        return HelloParse::Incomplete;
    };
    if packet != 0 {
        *buf = snapshot;
        return HelloParse::Incomplete;
    }
    let Some(_name) = read_string(buf) else {
        *buf = snapshot;
        return HelloParse::Incomplete;
    };
    // Hello is incomplete until the four version varints arrive. A prefix of
    // packet type and client name must not authenticate or close the wait.
    for _ in 0..4 {
        if read_var_uint(buf).is_none() {
            *buf = snapshot;
            return HelloParse::Incomplete;
        }
    }
    // The database is optional in the simplified W1 Hello; the user and
    // password fields follow it when the client sends them.
    let database = if buf.is_empty() {
        None
    } else {
        match read_string(buf) {
            Some(db) => Some(db),
            None => {
                *buf = snapshot;
                return HelloParse::Incomplete;
            }
        }
    };
    let user = if buf.is_empty() {
        None
    } else {
        match read_string(buf) {
            Some(user) => Some(user),
            None => {
                *buf = snapshot;
                return HelloParse::Incomplete;
            }
        }
    };
    let password = if user.is_none() || buf.is_empty() {
        None
    } else {
        match read_string(buf) {
            Some(password) => Some(password),
            None => {
                *buf = snapshot;
                return HelloParse::Incomplete;
            }
        }
    };
    HelloParse::Complete {
        database: database.filter(|db| !db.is_empty()),
        user: user.filter(|user| !user.is_empty()),
        password,
    }
}

/// `031` FR-009: an open native session must not execute SQL after the owning
/// principal is disabled. Both the plain Query packet and QueryWithParameters
/// re-read the projected store.
fn native_principal_still_enabled(
    auth: Option<&crate::auth::ClickHouseAuth>,
    session_auth: Option<(uuid::Uuid, u64)>,
) -> bool {
    let Some(auth) = auth else {
        return true;
    };
    let Some((id, generation)) = session_auth else {
        return false;
    };
    spacestorage_authz::session_still_valid(auth.principals(), id, generation).is_some()
}

/// The server Hello from `contracts/wire-refusals.md` §3.2: no extra varint,
/// and the display name precedes `version_patch`.
pub fn encode_server_hello() -> Vec<u8> {
    let mut out = Vec::new();
    out.push(0); // Hello
    write_string(&mut out, "SpaceStorage");
    write_var_uint(&mut out, 24);
    write_var_uint(&mut out, 8);
    write_var_uint(&mut out, 54460);
    write_string(&mut out, "UTC");
    write_string(&mut out, "SpaceStorage");
    write_var_uint(&mut out, 1);
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ClientPacket {
    Query(String),
    /// Query with bound `{name:Type}` parameters (`FR-CH-021`).
    QueryWithParameters {
        sql: String,
        parameters: std::collections::BTreeMap<String, String>,
    },
    /// `025` T216: a full stock-client `Query` frame (`packet 1 | query_id |
    /// ClientInfo | settings | stage | compression | query`). This build reads
    /// the simplified frame only, so the frame is refused as `62` at the first
    /// unexpected field (`client_info`, `offset` bytes into the frame) and the
    /// connection closes: the frame boundary is unknown, so the stream cannot be
    /// resynchronised.
    FullQueryFrame { offset: usize },
    /// `025` T216: a `Query` frame this build understands but cannot honour
    /// (native compression, non-empty settings). Refused as `48` by name. The
    /// frame *was* fully consumed, so the connection stays usable.
    RefusedQueryFrame { code: u32, message: String },
    Ping,
    Cancel,
}

/// The shortest plausible stock `ClientInfo` prefix. A documented simplified
/// tail (`settings | stage | compression | query`) is a handful of bytes, so a
/// tail this long that starts with a valid `query_kind` is a stock frame.
const MIN_CLIENT_INFO_BYTES: usize = 24;

/// The `48` message for non-zero `Query.compression`
/// (`contracts/wire-refusals.md` §1.1).
pub const COMPRESSION_REFUSAL_MESSAGE: &str =
    "native block compression is not implemented (uncompressed Native only)";

/// The `48` message for a non-empty Query settings block (§1.1: the simplified
/// frame carries settings only when they are empty).
pub const SETTINGS_REFUSAL_MESSAGE: &str =
    "native Query settings are not implemented (an empty settings block only)";

/// One trailing-field parse of a `Query` frame.
enum QueryTail {
    /// The documented tail, with the settings-block presence, compression and
    /// the byte just past the frame (the caller consumes exactly this much, so a
    /// pipelined next packet stays in the buffer).
    Complete {
        settings_present: bool,
        compression: u64,
        end: usize,
    },
    /// Fewer bytes than the tail needs, or bytes that cannot be this tail.
    NotATail,
}

/// Parse the tail the real protocol sends after the query text: a settings block
/// terminated by an empty name, then `stage`, `compression`, and the query text.
/// A simplified frame already carried the SQL, so that trailing text must be
/// empty; every byte is accounted for. `NotATail` means the bytes are not this
/// frame's tail (a pipelined packet, or a stock frame).
fn parse_query_tail(frame: &[u8], start: usize) -> QueryTail {
    let mut cursor = start;
    let mut settings_present = false;
    loop {
        // settings: (name, value, important) until an empty name.
        let Some(name) = read_string_at(frame, &mut cursor) else {
            return QueryTail::NotATail;
        };
        if name.is_empty() {
            break;
        }
        settings_present = true;
        if read_string_at(frame, &mut cursor).is_none()
            || read_var_uint_at(frame, &mut cursor).is_none()
        {
            return QueryTail::NotATail;
        }
    }
    // stage, then compression.
    if read_var_uint_at(frame, &mut cursor).is_none() {
        return QueryTail::NotATail;
    }
    let Some(compression) = read_var_uint_at(frame, &mut cursor) else {
        return QueryTail::NotATail;
    };
    // The trailing query text: empty, because the simplified frame carried the
    // statement first.
    let Some(query) = read_string_at(frame, &mut cursor) else {
        return QueryTail::NotATail;
    };
    if !query.is_empty() || cursor != frame.len() {
        return QueryTail::NotATail;
    }
    QueryTail::Complete {
        settings_present,
        compression,
        end: cursor,
    }
}

fn read_var_uint_at(bytes: &[u8], cursor: &mut usize) -> Option<u64> {
    let mut value = 0u64;
    let mut shift = 0u32;
    let mut read = 0usize;
    while *cursor + read < bytes.len() && read < 10 {
        let byte = bytes[*cursor + read];
        if byte < 0x80 {
            value |= (byte as u64) << shift;
            *cursor += read + 1;
            return Some(value);
        }
        value |= ((byte & 0x7f) as u64) << shift;
        shift += 7;
        read += 1;
    }
    None
}

fn read_string_at(bytes: &[u8], cursor: &mut usize) -> Option<String> {
    let snapshot = *cursor;
    let Some(len) = read_var_uint_at(bytes, cursor) else {
        *cursor = snapshot;
        return None;
    };
    let len = len as usize;
    if bytes.len() - *cursor < len {
        *cursor = snapshot;
        return None;
    }
    let out = String::from_utf8_lossy(&bytes[*cursor..*cursor + len]).into_owned();
    *cursor += len;
    Some(out)
}

/// The W1 simplified Query frame (`packet 1 | len-prefixed SQL`), extended with
/// the real trailing fields (`settings | stage | compression | query`) and the
/// parameter-bearing form (`packet 5 | SQL | count | (name, value)*`), plus the
/// `Ping`/`Cancel` control packets. A full stock-client frame is refused by name
/// instead of being misread (`025` T216); anything else drops one byte so a
/// garbage stream cannot stall the connection.
fn try_take_packet(buf: &mut BytesMut) -> Option<ClientPacket> {
    let snapshot = buf.clone();
    let Some(packet) = read_var_uint(buf) else {
        *buf = snapshot;
        return None;
    };
    match packet {
        1 => {
            let Some(sql) = read_string(buf) else {
                *buf = snapshot;
                return None;
            };
            // What the frame has left after the packet id and the first string;
            // offsets in the refusal are relative to the frame, so an operator
            // can point at the byte.
            let tail_start = snapshot.len() - buf.len();
            let total = snapshot.len();
            if buf.is_empty() {
                return Some(ClientPacket::Query(sql));
            }
            if buf.len() == 1 && buf[0] == 0 {
                // The documented "empty settings block" tail, then nothing.
                let _ = buf.split_to(1);
                return Some(ClientPacket::Query(sql));
            }
            // An empty `query_id` followed by a long `ClientInfo` is a full
            // stock-client frame. An empty statement is never a useful
            // simplified frame with a long tail, so this is classified
            // deterministically before the tail is parsed as settings.
            if sql.is_empty() && buf.len() >= MIN_CLIENT_INFO_BYTES && buf[0] <= 4 {
                *buf = snapshot;
                let _ = buf.split_to(total);
                return Some(ClientPacket::FullQueryFrame {
                    offset: tail_start,
                });
            }
            match parse_query_tail(&snapshot, tail_start) {
                QueryTail::Complete {
                    settings_present,
                    compression,
                    end,
                } => {
                    *buf = snapshot;
                    let _ = buf.split_to(end);
                    if settings_present {
                        return Some(ClientPacket::RefusedQueryFrame {
                            code: 48,
                            message: SETTINGS_REFUSAL_MESSAGE.to_string(),
                        });
                    }
                    if compression != 0 {
                        return Some(ClientPacket::RefusedQueryFrame {
                            code: 48,
                            message: COMPRESSION_REFUSAL_MESSAGE.to_string(),
                        });
                    }
                    Some(ClientPacket::Query(sql))
                }
                // Not this frame's tail: leave the bytes for the next packet.
                // A stock frame carrying a non-empty `query_id` lands here, and
                // is classified by its length and `query_kind` instead.
                QueryTail::NotATail => {
                    if buf.len() >= MIN_CLIENT_INFO_BYTES && buf[0] <= 4 {
                        *buf = snapshot;
                        let _ = buf.split_to(total);
                        return Some(ClientPacket::FullQueryFrame {
                            offset: tail_start,
                        });
                    }
                    // Anything shorter is the next packet (a pipelined `Ping`,
                    // …) or garbage the next iteration drops one byte of.
                    *buf = snapshot;
                    let _ = buf.split_to(tail_start);
                    Some(ClientPacket::Query(sql))
                }
            }
        }
        5 => {
            let Some(sql) = read_string(buf) else {
                *buf = snapshot;
                return None;
            };
            let Some(count) = read_var_uint(buf) else {
                *buf = snapshot;
                return None;
            };
            let mut parameters = std::collections::BTreeMap::new();
            for _ in 0..count {
                let (Some(name), Some(value)) = (read_string(buf), read_string(buf)) else {
                    *buf = snapshot;
                    return None;
                };
                parameters.insert(name, value);
            }
            Some(ClientPacket::QueryWithParameters { sql, parameters })
        }
        3 => Some(ClientPacket::Cancel),
        4 => Some(ClientPacket::Ping),
        _ => {
            *buf = snapshot;
            if !buf.is_empty() {
                let _ = buf.split_to(1);
            }
            None
        }
    }
}

/// W1 refuses non-zero native compression by name (`contracts/wire-refusals.md`
/// §1.1/§3.1). `None` is unconditional success for the uncompressed frame.
pub fn compression_refusal(compression: u64) -> Option<ClickHouseReply> {
    (compression != 0).then(|| {
        ClickHouseReply::Exception(WireException::new(
            48,
            "NOT_IMPLEMENTED",
            COMPRESSION_REFUSAL_MESSAGE,
        ))
    })
}

pub fn encode_end_of_stream() -> Vec<u8> {
    vec![5]
}

pub fn encode_pong() -> Vec<u8> {
    vec![4]
}

/// The counters of one `Progress` packet (`wire-refusals` §3.1). Revision 54460
/// carries six varints after the packet id: rows/bytes read, total rows, rows
/// written, bytes written and elapsed nanoseconds.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ProgressCounters {
    pub read_rows: u64,
    pub read_bytes: u64,
    pub total_rows: u64,
    pub written_rows: u64,
    pub written_bytes: u64,
    pub elapsed_ns: u64,
}

/// Encode one `Progress` packet (id `3`) from real counters (`T244`).
pub fn encode_progress(counters: ProgressCounters) -> Vec<u8> {
    let mut out = vec![3u8];
    write_var_uint(&mut out, counters.read_rows);
    write_var_uint(&mut out, counters.read_bytes);
    write_var_uint(&mut out, counters.total_rows);
    write_var_uint(&mut out, counters.written_rows);
    write_var_uint(&mut out, counters.written_bytes);
    write_var_uint(&mut out, counters.elapsed_ns);
    out
}

/// One `Exception` packet (§3.4): no `EndOfStream`, nested flag always `0`.
pub fn encode_exception_frame(code: i32, name: &str, message: &str) -> Vec<u8> {
    let mut out = Vec::new();
    out.push(2);
    out.extend_from_slice(&code.to_le_bytes());
    write_string(&mut out, name);
    write_string(&mut out, message);
    write_string(&mut out, ""); // stack_trace: never a real backtrace
    out.push(0); // has_nested
    out
}

fn encode_exception(exception: &WireException) -> Vec<u8> {
    encode_exception_frame(
        i32::try_from(exception.code).unwrap_or(1000),
        &exception.name,
        &exception.message,
    )
}

/// Build a one-Data-packet body from a typed string table. Used for the legacy
/// `Rows`/`Payload` shapes and for the `021` canonical payload; the CH path uses
/// the real columnar encoders.
fn encode_string_block(names: &[&str], rows: &[Vec<String>]) -> Vec<u8> {
    let mut block = Vec::new();
    write_string(&mut block, "");
    // BlockInfo: is_overflows=0, bucket_num=-1, num_fields=0.
    write_var_uint(&mut block, 1);
    block.push(0);
    write_var_uint(&mut block, 2);
    block.extend_from_slice(&(-1i32).to_le_bytes());
    write_var_uint(&mut block, 0);
    write_var_uint(&mut block, names.len() as u64);
    write_var_uint(&mut block, rows.len() as u64);
    for (position, name) in names.iter().enumerate() {
        write_string(&mut block, name);
        write_string(&mut block, "String");
        block.push(0); // custom_serialization
        for row in rows {
            write_string(&mut block, row.get(position).map(String::as_str).unwrap_or(""));
        }
    }
    block
}

fn data_packet(block: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(block.len() + 1);
    out.push(1); // Data
    out.extend_from_slice(block);
    out
}

#[cfg(feature = "clickhouse")]
fn encode_columnar(
    result: &spacestorage_query::capability::ColumnarResult,
    _format: OutputFormat,
) -> Vec<u8> {
    use spacestorage_query::CancelToken;
    // A native transport is always columnar: whatever the statement asked for,
    // the bytes are `Native` blocks (§7 rule 6).
    let config = spacestorage_columnar::format::FormatConfig::default();
    match spacestorage_columnar::format::encode_to_vec(
        result,
        spacestorage_columnar::format::FormatKind::Native,
        &config,
        &CancelToken::new(),
    ) {
        Ok(bytes) => data_packet(&bytes),
        Err(error) => {
            encode_exception(&WireException::new(error.code() as u32, error.name(), error.to_string()))
        }
    }
}

#[cfg(not(feature = "clickhouse"))]
fn encode_columnar(
    _result: &spacestorage_query::capability::ColumnarResult,
    _format: OutputFormat,
) -> Vec<u8> {
    encode_exception(&WireException::new(
        1000,
        "POCO_EXCEPTION",
        "columnar encoding is unavailable in this build",
    ))
}

pub fn encode_query_result(reply: &ClickHouseReply) -> Vec<u8> {
    match reply {
        ClickHouseReply::Ok => encode_end_of_stream(),
        ClickHouseReply::Rows(rows) => {
            let rows = rows
                .iter()
                .map(|(k, v)| vec![k.clone(), v.clone()])
                .collect::<Vec<_>>();
            let mut out = data_packet(&encode_string_block(&["key", "value"], &rows));
            out.extend_from_slice(&encode_end_of_stream());
            out
        }
        ClickHouseReply::Payload(payload) => {
            let mut out = data_packet(&encode_string_block(
                &["payload"],
                &[vec![payload.clone()]],
            ));
            out.extend_from_slice(&encode_end_of_stream());
            out
        }
        ClickHouseReply::Columnar { result, format } => {
            // A SELECT returns Data then EndOfStream; DDL/INSERT arrive as `Ok`.
            let mut out = encode_columnar(result, *format);
            if out.first() == Some(&1) {
                out.extend_from_slice(&encode_end_of_stream());
            }
            out
        }
        ClickHouseReply::Error { code, message } => {
            let exception = crate::dispatch::legacy_error(code, message);
            encode_exception(&exception)
        }
        ClickHouseReply::Exception(exception) => encode_exception(exception),
        ClickHouseReply::Batch(replies) => {
            let mut out = Vec::new();
            for reply in replies {
                out.extend_from_slice(&encode_query_result(reply));
            }
            out
        }
    }
}

/// Write one reply to the client, streaming a columnar body through the
/// offloaded encoder (`T230`). Only the columnar `SELECT` path is large enough
/// to need streaming; control and error packets stay small and framed.
pub async fn write_query_result<W: AsyncWrite + Unpin>(
    w: &mut W,
    reply: &ClickHouseReply,
    cancel: &spacestorage_query::CancelToken,
    seams: &SeamLog,
) -> std::io::Result<()> {
    // A batch keeps each statement's own framing: Data + EndOfStream per
    // successful statement, stopping at the first Exception.
    if let ClickHouseReply::Batch(replies) = reply {
        for reply in replies {
            Box::pin(write_query_result(w, reply, cancel, seams)).await?;
        }
        w.flush().await?;
        return Ok(());
    }
    #[cfg(feature = "clickhouse")]
    if let ClickHouseReply::Columnar { result, .. } = reply {
        // A native transport is always columnar: one Data packet per block, then
        // EndOfStream (`wire-refusals` §3.3 / §5.3).
        // T244: `Progress` brackets the body with the real counters. The first
        // packet reports what the scan read before anything is written.
        w.write_all(&encode_progress(ProgressCounters {
            read_rows: result.counters.rows_read,
            read_bytes: result.counters.bytes_read,
            total_rows: result.counters.rows_read,
            written_rows: 0,
            written_bytes: 0,
            elapsed_ns: 0,
        }))
        .await?;
        let started = Instant::now();
        let config = spacestorage_columnar::format::FormatConfig::default();
        let outcome = spacestorage_columnar::format::encode_offloaded_stream(
            result,
            spacestorage_columnar::format::FormatKind::Native,
            &config,
            cancel,
            seams,
            w,
            Some(1),
        )
        .await;
        match outcome {
            Ok(written_bytes) => {
                // The final `Progress` reports the rows and bytes the body
                // actually carried, before `EndOfStream`.
                w.write_all(&encode_progress(ProgressCounters {
                    read_rows: result.counters.rows_read,
                    read_bytes: result.counters.bytes_read,
                    total_rows: result.counters.rows_read,
                    written_rows: result.rows,
                    written_bytes,
                    elapsed_ns: u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX),
                }))
                .await?;
                w.write_all(&encode_end_of_stream()).await?;
            }
            Err(error) => {
                // T238 / FR-CH-204: a mid-stream encoder failure is a real
                // Exception packet, never a bare `Err` that closes the transport.
                // No EndOfStream follows an Exception (§3.4).
                let code = error.code() as u32;
                let exception = WireException::new(
                    code,
                    crate::dispatch::clickhouse_name(code),
                    error.to_string(),
                );
                w.write_all(&encode_exception(&exception)).await?;
            }
        }
        w.flush().await?;
        return Ok(());
    }
    let _ = (cancel, seams);
    let bytes = encode_query_result(reply);
    w.write_all(&bytes).await?;
    w.flush().await
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `FR-CH-021`: the parameter-bearing native frame carries the same
    /// `(name, value)` pairs the HTTP `param_` keys do, including a value with a
    /// space, and leaves nothing on the buffer.
    #[test]
    fn t158d_native_packet_five_carries_the_same_bindings() {
        let mut frame = Vec::new();
        write_var_uint(&mut frame, 5);
        write_string(&mut frame, "SELECT {limit:UInt64}");
        write_var_uint(&mut frame, 2);
        write_string(&mut frame, "limit");
        write_string(&mut frame, "7");
        write_string(&mut frame, "name");
        write_string(&mut frame, "hello world");

        let mut buf = BytesMut::from(&frame[..]);
        match try_take_packet(&mut buf) {
            Some(ClientPacket::QueryWithParameters { sql, parameters }) => {
                assert_eq!(sql, "SELECT {limit:UInt64}");
                assert_eq!(parameters.get("limit").map(String::as_str), Some("7"));
                assert_eq!(
                    parameters.get("name").map(String::as_str),
                    Some("hello world")
                );
            }
            other => panic!("expected a parameter frame, got {other:?}"),
        }
        assert!(buf.is_empty(), "the parameter frame is consumed in full");
    }

    /// `FR-CH-023`: a native batch frames each statement on its own — the DDL is
    /// its own EndOfStream and the failed statement is its own Exception
    /// packet, with no statement's bytes folded into another's frame.
    #[test]
    fn t158e_native_batch_frames_every_statement() {
        let bytes = encode_query_result(&ClickHouseReply::Batch(vec![
            ClickHouseReply::Ok,
            ClickHouseReply::Exception(WireException::new(60, "UNKNOWN_TABLE", "missing")),
        ]));
        let mut expected = encode_end_of_stream();
        expected.extend_from_slice(&encode_exception_frame(60, "UNKNOWN_TABLE", "missing"));
        assert_eq!(bytes, expected);
    }

    fn write_test_hello(
        out: &mut Vec<u8>,
        database: &str,
        credentials: Option<(&str, &str)>,
    ) {
        write_var_uint(out, 0);
        write_string(out, "click");
        for field in [24u64, 8, 54460, 1] {
            write_var_uint(out, field);
        }
        write_string(out, database);
        if let Some((user, password)) = credentials {
            write_string(out, user);
            write_string(out, password);
        }
    }

    #[tokio::test]
    async fn hello_succeeds_when_default_not_in_registry() {
        use spacestorage_authz::Verb;
        use spacestorage_tenancy::Tenancy;

        let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
        let tenancy = Arc::new(Tenancy::new());
        tenancy
            .registry
            .lock()
            .create(Verb::CLUSTER_ADMIN.bits(), "acme")
            .unwrap();
        let handler = ClickHouseNativeHandler::with_demo(Arc::clone(&cat))
            .with_tenancy(tenancy)
            .with_auth(Arc::new(crate::auth::ClickHouseAuth::bootstrap(
                "demo", "demo", "acme",
            )));
        let (mut client, server) = tokio::io::duplex(8192);
        let cancel = CancellationToken::new();
        let c2 = cancel.clone();
        tokio::spawn(async move { handler.serve(server, c2).await });

        let mut hello = Vec::new();
        write_test_hello(&mut hello, "acme", Some(("demo", "demo")));
        client.write_all(&hello).await.unwrap();

        let mut resp = vec![0u8; 256];
        let n = tokio::time::timeout(
            std::time::Duration::from_millis(500),
            client.read(&mut resp),
        )
        .await
        .expect("hello timeout")
        .unwrap();
        assert!(n > 0);
        assert_eq!(resp[0], 0);

        for sql in ["USE acme", "CREATE TABLE t (id String)"] {
            let mut q = Vec::new();
            write_var_uint(&mut q, 1);
            write_string(&mut q, sql);
            client.write_all(&q).await.unwrap();
            let n = tokio::time::timeout(
                std::time::Duration::from_millis(500),
                client.read(&mut resp),
            )
            .await
            .expect("query timeout")
            .unwrap();
            assert!(n > 0, "empty reply for {sql}");
        }
        cancel.cancel();
    }

    #[tokio::test]
    async fn hello_query_crud_smoke() {
        let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
        let handler = ClickHouseNativeHandler::with_demo(cat);
        let (mut client, server) = tokio::io::duplex(8192);
        let cancel = CancellationToken::new();
        let c2 = cancel.clone();
        tokio::spawn(async move { handler.serve(server, c2).await });

        let mut hello = Vec::new();
        write_test_hello(&mut hello, "demo", Some(("demo", "demo")));
        client.write_all(&hello).await.unwrap();

        // Read server Hello
        let mut resp = vec![0u8; 256];
        let n = tokio::time::timeout(
            std::time::Duration::from_millis(500),
            client.read(&mut resp),
        )
        .await
        .expect("hello timeout")
        .unwrap();
        assert!(n > 0);
        assert_eq!(resp[0], 0); // server Hello type

        for sql in [
            "CREATE TABLE t (id String)",
            "INSERT INTO t VALUES ('1','x')",
            "SELECT * FROM t WHERE id = '1'",
        ] {
            let mut q = Vec::new();
            write_var_uint(&mut q, 1);
            write_string(&mut q, sql);
            client.write_all(&q).await.unwrap();
            let n = tokio::time::timeout(
                std::time::Duration::from_millis(500),
                client.read(&mut resp),
            )
            .await
            .expect("query timeout")
            .unwrap();
            assert!(n > 0, "empty reply for {sql}");
        }
        cancel.cancel();
    }

    /// T122: the Hello has no extra varint and the documented field order.
    #[test]
    fn hello_has_no_extra_varint_and_the_documented_field_order() {
        let bytes = encode_server_hello();
        let mut cursor = 0usize;
        assert_eq!(bytes[cursor], 0);
        cursor += 1;
        let name = read_test_string(&bytes, &mut cursor);
        assert_eq!(name, "SpaceStorage");
        assert_eq!(read_test_varint(&bytes, &mut cursor), 24);
        assert_eq!(read_test_varint(&bytes, &mut cursor), 8);
        assert_eq!(read_test_varint(&bytes, &mut cursor), 54460);
        assert_eq!(read_test_string(&bytes, &mut cursor), "UTC");
        assert_eq!(read_test_string(&bytes, &mut cursor), "SpaceStorage");
        assert_eq!(read_test_varint(&bytes, &mut cursor), 1);
        assert_eq!(cursor, bytes.len(), "trailing bytes after the Hello");
    }

    /// T122: Data is packet id 1, Exception is 2, EndOfStream is 5.
    #[test]
    fn data_packet_id_is_1_and_exception_is_2() {
        let rows = ClickHouseReply::Rows(vec![("k".into(), "v".into())]);
        let bytes = encode_query_result(&rows);
        assert_eq!(bytes[0], 1, "Data must be packet id 1");
        assert_eq!(*bytes.last().unwrap(), 5, "EndOfStream must follow Data");

        let error = ClickHouseReply::Exception(WireException::new(60, "UNKNOWN_TABLE", "t"));
        let bytes = encode_query_result(&error);
        assert_eq!(bytes[0], 2, "Exception must be packet id 2");
        assert_ne!(*bytes.last().unwrap(), 5, "no EndOfStream after Exception");
    }

    /// T122: the Exception packet carries code, name and an empty stack trace.
    #[test]
    fn exception_packet_has_code_name_and_an_empty_stack_trace() {
        let bytes = encode_query_result(&ClickHouseReply::Exception(WireException::new(
            48,
            "NOT_IMPLEMENTED",
            "compression",
        )));
        let mut cursor = 1usize;
        let code = i32::from_le_bytes(bytes[cursor..cursor + 4].try_into().unwrap());
        cursor += 4;
        assert_eq!(code, 48);
        assert_eq!(read_test_string(&bytes, &mut cursor), "NOT_IMPLEMENTED");
        assert_eq!(read_test_string(&bytes, &mut cursor), "compression");
        assert_eq!(read_test_string(&bytes, &mut cursor), "");
        assert_eq!(bytes[cursor], 0, "has_nested");
        assert_eq!(cursor + 1, bytes.len());
    }

    /// T238/FR-CH-204: a mid-stream encoder failure writes a real Exception
    /// packet, not a bare `Err` that closes the transport.
    #[cfg(feature = "clickhouse")]
    #[tokio::test]
    async fn native_midstream_encode_failure_writes_an_exception_packet() {
        let result = native_stream_result(true);
        let mut out: Vec<u8> = Vec::new();
        write_query_result(
            &mut out,
            &ClickHouseReply::Columnar {
                result,
                format: OutputFormat::Native,
            },
            &spacestorage_query::CancelToken::new(),
            &SeamLog::new(),
        )
        .await
        .unwrap();

        let mut at = 0usize;
        let progress = read_test_progress(&out, &mut at);
        assert_eq!(progress.read_rows, 0, "the synthetic result read nothing");
        assert_eq!(out[at], 1, "the first block is a Data packet after Progress");
        assert_ne!(out.last(), Some(&5), "an Exception is not followed by EndOfStream");
        let needle = b"POCO_EXCEPTION";
        let name_at = out
            .windows(needle.len())
            .position(|window| window == needle)
            .expect("the Exception packet names the failure");
        // [2][code i32][name len][name]
        let packet = name_at - 1 - 4 - 1;
        assert_eq!(out[packet], 2, "Exception packet id is 2");
        let code = i32::from_le_bytes(out[packet + 1..packet + 5].try_into().unwrap());
        assert_eq!(code, 1000, "an internal format failure is POCO_EXCEPTION");
    }

    /// T238: a failure on the first block is also an Exception packet, never a
    /// silent close.
    #[cfg(feature = "clickhouse")]
    #[tokio::test]
    async fn native_first_block_encode_failure_writes_an_exception_packet() {
        let result = native_stream_result(false);
        let mut out: Vec<u8> = Vec::new();
        write_query_result(
            &mut out,
            &ClickHouseReply::Columnar {
                result,
                format: OutputFormat::Native,
            },
            &spacestorage_query::CancelToken::new(),
            &SeamLog::new(),
        )
        .await
        .unwrap();
        let mut at = 0usize;
        let _ = read_test_progress(&out, &mut at);
        assert_eq!(out[at], 2, "an immediate failure is Exception(2)");
        assert_ne!(out.last(), Some(&5), "no EndOfStream after Exception");
    }

    /// T244: `Progress` is packet id 3 with the six revision-54460 varints in
    /// order: read rows/bytes, total rows, written rows/bytes, elapsed ns.
    #[test]
    fn progress_packet_is_id_3_with_read_and_written_counters() {
        let bytes = encode_progress(ProgressCounters {
            read_rows: 7,
            read_bytes: 700,
            total_rows: 7,
            written_rows: 3,
            written_bytes: 30,
            elapsed_ns: 9,
        });
        let mut cursor = 0usize;
        assert_eq!(bytes[cursor], 3, "Progress is packet id 3");
        cursor += 1;
        assert_eq!(read_test_varint(&bytes, &mut cursor), 7, "read rows");
        assert_eq!(read_test_varint(&bytes, &mut cursor), 700, "read bytes");
        assert_eq!(read_test_varint(&bytes, &mut cursor), 7, "total rows");
        assert_eq!(read_test_varint(&bytes, &mut cursor), 3, "written rows");
        assert_eq!(read_test_varint(&bytes, &mut cursor), 30, "written bytes");
        assert_eq!(read_test_varint(&bytes, &mut cursor), 9, "elapsed ns");
        assert_eq!(cursor, bytes.len(), "no trailing bytes in the Progress");
    }

    fn read_test_progress(bytes: &[u8], cursor: &mut usize) -> ProgressCounters {
        assert_eq!(bytes[*cursor], 3, "Progress is packet id 3");
        *cursor += 1;
        ProgressCounters {
            read_rows: read_test_varint(bytes, cursor),
            read_bytes: read_test_varint(bytes, cursor),
            total_rows: read_test_varint(bytes, cursor),
            written_rows: read_test_varint(bytes, cursor),
            written_bytes: read_test_varint(bytes, cursor),
            elapsed_ns: read_test_varint(bytes, cursor),
        }
    }

    /// One valid Native batch followed (or not) by one whose Utf8 plain column is
    /// invalid, so the encoder fails after the first block when `valid_first`.
    #[cfg(feature = "clickhouse")]
    fn native_stream_result(valid_first: bool) -> spacestorage_query::capability::ColumnarResult {
        use spacestorage_query::capability::{ColumnBatch, ColumnMeta, EncodedColumn};
        use spacestorage_query::relational::LiteralValue;
        use spacestorage_types::ValueDomain;

        let schema = vec![ColumnMeta {
            name: "s".into(),
            domain: ValueDomain::Utf8,
            nullable: false,
        }];
        let good = ColumnBatch {
            rows: 1,
            columns: vec![EncodedColumn {
                ordinal: 0,
                domain: ValueDomain::Utf8,
                plain: spacestorage_columnar::plain::encode_column(
                    ValueDomain::Utf8,
                    &[LiteralValue::String("a".into())],
                )
                .unwrap(),
                nulls: None,
            }],
        };
        let bad = ColumnBatch {
            rows: 1,
            columns: vec![EncodedColumn {
                ordinal: 0,
                domain: ValueDomain::Utf8,
                plain: vec![1, 0, 0, 0, 0xff],
                nulls: None,
            }],
        };
        let batches = if valid_first {
            vec![good, bad]
        } else {
            vec![bad]
        };
        spacestorage_query::capability::ColumnarResult {
            schema,
            batches,
            tag: "select".into(),
            rows: 0,
            counters: Default::default(),
        }
    }

    /// T123: non-zero native compression is refused by name `48`.
    #[test]
    fn native_compression_is_refused_by_name() {
        assert!(compression_refusal(0).is_none());
        match compression_refusal(1).unwrap() {
            ClickHouseReply::Exception(exception) => {
                assert_eq!(exception.code, 48);
                assert!(exception.message.contains("native block compression"));
            }
            other => panic!("{other:?}"),
        }
    }

    fn query_frame(sql: &str, settings: &[(&str, &str)], compression: u64) -> Vec<u8> {
        let mut frame = vec![1u8];
        write_string(&mut frame, sql);
        for (name, value) in settings {
            write_string(&mut frame, name);
            write_string(&mut frame, value);
            write_var_uint(&mut frame, 0);
        }
        write_var_uint(&mut frame, 0); // empty settings name terminates the block
        write_var_uint(&mut frame, 2); // stage: Complete
        write_var_uint(&mut frame, compression);
        write_string(&mut frame, "");
        frame
    }

    /// `025` T216: the simplified frame and its documented empty-settings tail
    /// both parse to a plain Query and leave nothing on the buffer.
    #[test]
    fn t216_simplified_frame_and_empty_settings_tail_parse_clean() {
        for frame in [
            {
                let mut frame = vec![1u8];
                write_string(&mut frame, "SELECT 1");
                frame
            },
            query_frame("SELECT 1", &[], 0),
        ] {
            let mut buf = BytesMut::from(&frame[..]);
            assert_eq!(
                try_take_packet(&mut buf),
                Some(ClientPacket::Query("SELECT 1".to_string()))
            );
            assert!(buf.is_empty(), "the frame is consumed in full");
        }
    }

    /// `025` T216: non-zero compression is a `48` naming native block
    /// compression; non-empty settings are a `48` naming Query settings.
    #[test]
    fn t216_compression_and_settings_are_refused_as_48() {
        let mut buf = BytesMut::from(&query_frame("SELECT 1", &[], 1)[..]);
        match try_take_packet(&mut buf) {
            Some(ClientPacket::RefusedQueryFrame { code, message }) => {
                assert_eq!(code, 48);
                assert!(message.contains("native block compression"), "{message}");
            }
            other => panic!("expected a compression refusal, got {other:?}"),
        }
        assert!(buf.is_empty(), "the refused frame is consumed");

        let mut buf = BytesMut::from(&query_frame("SELECT 1", &[("max_threads", "4")], 0)[..]);
        match try_take_packet(&mut buf) {
            Some(ClientPacket::RefusedQueryFrame { code, message }) => {
                assert_eq!(code, 48);
                assert!(message.contains("native Query settings"), "{message}");
            }
            other => panic!("expected a settings refusal, got {other:?}"),
        }
    }

    /// `025` T216: `packet 1 | empty query_id | ClientInfo …` is a full stock
    /// frame, refused at `client_info` with its byte offset (2).
    #[test]
    fn t216_full_stock_query_frame_is_classified_with_the_offset() {
        let mut frame = vec![1u8];
        write_string(&mut frame, ""); // query_id
        frame.push(1); // query_kind: INITIAL_QUERY
        write_string(&mut frame, "operator");
        for _ in 0..8 {
            write_string(&mut frame, "filler");
        }
        let mut buf = BytesMut::from(&frame[..]);
        assert_eq!(
            try_take_packet(&mut buf),
            Some(ClientPacket::FullQueryFrame { offset: 2 })
        );
        assert!(buf.is_empty(), "the desynchronised frame is dropped");
    }

    /// `025` T216: a `Ping` pipelined after a Query is not swallowed by the tail
    /// parse.
    #[test]
    fn t216_pipelined_ping_after_a_query_stays_a_packet() {
        let mut frame = vec![1u8];
        write_string(&mut frame, "SELECT 1");
        frame.push(4); // Ping
        let mut buf = BytesMut::from(&frame[..]);
        assert_eq!(
            try_take_packet(&mut buf),
            Some(ClientPacket::Query("SELECT 1".to_string()))
        );
        assert_eq!(try_take_packet(&mut buf), Some(ClientPacket::Ping));
        assert!(buf.is_empty());
    }

    fn read_test_varint(bytes: &[u8], cursor: &mut usize) -> u64 {
        let mut value = 0u64;
        let mut shift = 0u32;
        loop {
            let byte = bytes[*cursor];
            *cursor += 1;
            value |= ((byte & 0x7f) as u64) << shift;
            if byte & 0x80 == 0 {
                return value;
            }
            shift += 7;
        }
    }

    fn read_test_string(bytes: &[u8], cursor: &mut usize) -> String {
        let len = read_test_varint(bytes, cursor) as usize;
        let out = String::from_utf8(bytes[*cursor..*cursor + len].to_vec()).unwrap();
        *cursor += len;
        out
    }

    /// `031` FR-017: a native Hello without credentials, with a wrong password,
    /// or against a listener with no identity store is refused `516`.
    #[tokio::test]
    async fn native_hello_without_valid_credentials_is_refused_516() {
        for (credentials, with_store) in [
            (None, true),
            (Some(("demo", "wrong")), true),
            (Some(("demo", "demo")), false),
        ] {
            let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
            let handler = if with_store {
                ClickHouseNativeHandler::with_demo(cat)
            } else {
                ClickHouseNativeHandler::with_limits(cat, LimitServices::built_in())
            };
            let (mut client, server) = tokio::io::duplex(8192);
            let cancel = CancellationToken::new();
            let c2 = cancel.clone();
            tokio::spawn(async move { handler.serve(server, c2).await });

            let mut hello = Vec::new();
            write_test_hello(&mut hello, "demo", credentials);
            client.write_all(&hello).await.unwrap();
            let mut resp = vec![0u8; 256];
            let n = tokio::time::timeout(
                std::time::Duration::from_millis(500),
                client.read(&mut resp),
            )
            .await
            .expect("hello timeout")
            .unwrap();
            assert!(n >= 5, "expected an exception packet: {:?}", &resp[..n]);
            assert_eq!(resp[0], 2, "Exception packet");
            assert_eq!(
                i32::from_le_bytes(resp[1..5].try_into().unwrap()),
                516,
                "credentials {credentials:?}, store {with_store}"
            );
            cancel.cancel();
        }
    }

    #[tokio::test]
    async fn mismatch_http_refused() {
        let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
        let handler = ClickHouseNativeHandler::with_demo(cat);
        let (mut client, server) = tokio::io::duplex(1024);
        let cancel = CancellationToken::new();
        let c2 = cancel.clone();
        tokio::spawn(async move { handler.serve(server, c2).await });
        client.write_all(b"GET / HTTP/1.1\r\n\r\n").await.unwrap();
        let mut out = vec![0u8; 128];
        let n = tokio::time::timeout(std::time::Duration::from_millis(300), client.read(&mut out))
            .await
            .unwrap()
            .unwrap();
        let s = String::from_utf8_lossy(&out[..n]);
        assert!(
            s.contains("101") || s.contains("UNEXPECTED") || s.contains("mismatch"),
            "{s}"
        );
        cancel.cancel();
    }
}
