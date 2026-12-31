//! ClickHouse HTTP entrypoint (`clickhouse-http`).

use std::collections::HashMap;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use bytes::BytesMut;
use spacestorage_compat::{DialectProfile, LimitServices};
use spacestorage_protocol_core::{
    ProtocolFamily, SignatureError, default_timeout, parse_http_request_line, peek_signature_bounded,
    split_target,
};
use spacestorage_types::ContainerCatalog;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio_util::sync::CancellationToken;

use spacestorage_storage::blocking::SeamLog;
use spacestorage_tenancy::NamespaceControl;

use spacestorage_query::columnar_ir::{OutputFormat, ReadConsistency};

use crate::dispatch::{ClickHouseReply, SessionState, WireException, legacy_error};
use crate::namespace_admin::try_namespace_admin_sql;
use crate::sql::{execute_sql_with_format, execute_sql_with_payload, is_insert_format_sql};

#[derive(Clone)]
pub struct ClickHouseHttpHandler {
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
    /// `031` FR-021 HTTP body cap.
    pub max_body_bytes: u64,
    /// `031` FR-022 idle close after authentication.
    pub idle_timeout: std::time::Duration,
    /// Awaited before each HTTP request (`031` FR-009).
    pub identity_refresh: Option<IdentityRefresh>,
}

/// Awaited cluster-identity refresh installed by the node adapter.
pub type IdentityRefresh = std::sync::Arc<
    dyn Fn() -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>
        + Send
        + Sync,
>;

impl ClickHouseHttpHandler {
    pub fn with_demo(catalog: Arc<RwLock<ContainerCatalog>>) -> Self {
        // `031` FR-017: even the lab constructor requires explicit
        // credentials. `demo`/`demo` is the documented bootstrap principal,
        // bound to the `demo` namespace; an anonymous request is refused.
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
            max_body_bytes: 64 * 1024 * 1024,
            idle_timeout: std::time::Duration::from_secs(2 * 60),
            identity_refresh: None,
        }
    }

    pub fn with_identity_refresh(mut self, refresh: IdentityRefresh) -> Self {
        self.identity_refresh = Some(refresh);
        self
    }

    pub fn with_body_limits(
        mut self,
        max_body_bytes: u64,
        idle_timeout: std::time::Duration,
    ) -> Self {
        self.max_body_bytes = max_body_bytes;
        self.idle_timeout = idle_timeout;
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

    /// `T249`: authenticate every session through the product `014` store and
    /// confine each login to its bound namespace.
    pub fn with_auth(mut self, auth: Arc<crate::auth::ClickHouseAuth>) -> Self {
        self.auth = Some(auth);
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

    pub async fn serve<S>(&self, mut stream: S, cancel: CancellationToken)
    where
        S: AsyncRead + AsyncWrite + Unpin + Send,
    {
        let peeked = match peek_signature_bounded(
            &mut stream,
            ProtocolFamily::ClickHouseHttp,
            default_timeout(),
            MAX_HTTP_HEADER_BYTES,
        )
        .await
        {
            Ok(buf) if buf.len() <= MAX_HTTP_HEADER_BYTES => buf,
            Ok(_) => {
                let _ = write_http_limit(&mut stream).await;
                drain_after_limit_refusal(&mut stream).await;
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
                    let _ = write_http_limit(&mut stream).await;
                    drain_after_limit_refusal(&mut stream).await;
                } else {
                    let _ = stream.write_all(&refusal.body).await;
                    let _ = stream.shutdown().await;
                }
                return;
            }
        };

        let mut session = SessionState {
            catalog: Arc::clone(&self.catalog),
            namespace: self.namespace.clone(),
            profile: self.profile,
            protocol: spacestorage_compat::ProtocolId::ClickHouseHttp,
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

        let mut buf = BytesMut::from(peeked.as_slice());
        let max_body = self.max_body_bytes;
        let idle_timeout = self.idle_timeout;
        let mut idle_deadline = tokio::time::Instant::now() + idle_timeout;
        let mut idle_sleep = Box::pin(tokio::time::sleep_until(idle_deadline));
        let mut handshake_done = false;
        loop {
            tokio::select! {
                _ = cancel.cancelled() => {
                    session.cancel.cancel();
                    break;
                }
                _ = &mut idle_sleep => {
                    session.cancel.cancel();
                    break;
                }
                req = read_http(&mut stream, &mut buf, max_body) => {
                    match req {
                        Ok(None) => break,
                        Err(e) if e.to_string().contains("protocol limit exceeded") => {
                            let body = b"Code: 413. protocol limit exceeded\n";
                            let _ = write_http(
                                &mut stream,
                                413,
                                "text/plain; charset=UTF-8",
                                body,
                                Some(413),
                                None,
                            )
                            .await;
                            // The response half is already shut down by
                            // `write_http`; drain what the client already sent
                            // so dropping the socket does not reset the
                            // connection and discard the 413 before the client
                            // reads it. Bounded in both bytes and time.
                            drain_after_limit_refusal(&mut stream).await;
                            break;
                        }
                        Err(_) => break,
                        Ok(Some(req)) => {
                            if let Some(refresh) = self.identity_refresh.as_ref() {
                                refresh().await;
                            }
                            // `T232`: consume the query string exactly once and
                            // refuse an unaccepted key by name instead of
                            // dropping it. `T234`: the sequential-consistency
                            // parameter maps onto the plan's consistency.
                            let http_query = match parse_http_query(req.query.as_deref()) {
                                Ok(query) => query,
                                Err(exception) => {
                                    let response =
                                        render(&ClickHouseReply::Exception(exception));
                                    if write_response(&mut stream, &response).await.is_err() {
                                        break;
                                    }
                                    continue;
                                }
                            };
                            // `T249`: the product `014` credential store decides
                            // the principal; absent it, the documented demo pair
                            // keeps working.
                            let principal = match authenticate(
                                self.auth.as_deref(),
                                &req.headers,
                                http_query.user.as_deref(),
                                http_query.password.as_deref(),
                            ) {
                                Ok(p) => p,
                                Err(status) => {
                                    let body = if status == 401 {
                                        b"Code: 194. authentication_required\n".to_vec()
                                    } else {
                                        b"Code: 516. AUTHENTICATION_FAILED\n".to_vec()
                                    };
                                    if write_http(
                                        &mut stream,
                                        status,
                                        "text/plain; charset=UTF-8",
                                        &body,
                                        Some(516),
                                        None,
                                    )
                                    .await
                                    .is_err()
                                    {
                                        break;
                                    }
                                    // Auth refusals are terminal for this connection:
                                    // clients using `Connection: close` must see EOF.
                                    let _ = stream.shutdown().await;
                                    break;
                                }
                            };
                            // `T249`: bind the principal to its namespace before
                            // any registry/database work. A foreign database is
                            // `497`, never a silent namespace switch.
                            if let Err(exception) = session
                                .bind_product_principal(&principal, http_query.database.as_deref())
                            {
                                let response = render(&ClickHouseReply::Exception(exception));
                                if write_response(&mut stream, &response).await.is_err() {
                                    break;
                                }
                                continue;
                            }
                            if let Some(db) = http_query.database.as_deref() {
                                if let Err(err) =
                                    session.try_registry_accept_presented_database(db)
                                {
                                    let body = format!("Code: 81. UNKNOWN_DATABASE: {err}\n");
                                    let _ = write_http(
                                        &mut stream,
                                        403,
                                        "text/plain; charset=UTF-8",
                                        body.as_bytes(),
                                        Some(81),
                                        None,
                                    )
                                    .await;
                                    break;
                                }
                            }
                            handshake_done = true;
                            idle_deadline = tokio::time::Instant::now() + idle_timeout;
                            idle_sleep.as_mut().reset(idle_deadline);
                            if session.principal_hold.is_none() {
                                match session.limit_services.try_hold_principal(&principal) {
                                    Ok(hold) => session.principal_hold = Some(hold),
                                    Err(e) => {
                                        let body =
                                            format!("Code: 201. QUOTA_EXCEEDED: {e}\n");
                                        let _ = write_http(
                                            &mut stream,
                                            429,
                                            "text/plain; charset=UTF-8",
                                            body.as_bytes(),
                                            Some(201),
                                            None,
                                        )
                                        .await;
                                        break;
                                    }
                                }
                            }
                            session.read_consistency = http_query.read_consistency;
                            // `FR-CH-021`: parameter values belong to this
                            // request only; replacing (not merging) the map keeps
                            // one request's values out of the next.
                            session.parameters = http_query.parameters.clone();
                            // T240 (§5.1): a `query=` parameter and a non-empty
                            // body are two statements; silently dropping one is a
                            // defect, so refuse `36` before execution. `T173` is
                            // the one exception: `INSERT … FORMAT <name>` carries
                            // its rows in the body.
                            let (sql, payload): (String, Option<Vec<u8>>) = match http_query.sql {
                                Some(sql) if !req.body.is_empty() => {
                                    if is_insert_format_sql(&sql) {
                                        (sql, Some(req.body.clone()))
                                    } else {
                                        let exception = WireException::new(
                                            36,
                                            "BAD_ARGUMENTS",
                                            "both the `query` parameter and the request body carry SQL; send exactly one",
                                        );
                                        let response =
                                            render(&ClickHouseReply::Exception(exception));
                                        if write_response(&mut stream, &response).await.is_err() {
                                            break;
                                        }
                                        continue;
                                    }
                                }
                                Some(sql) => (sql, None),
                                None => (String::from_utf8_lossy(&req.body).into_owned(), None),
                            };
                            // HTTP defaults to TSV; `default_format`/`format`
                            // and the statement `FORMAT` both override it
                            // (`025` T124).
                            let default_format =
                                Some(http_query.default_format.unwrap_or(OutputFormat::Tsv));
                            let reply = if let Some(r) =
                                try_namespace_admin_sql(&mut session, &sql).await
                            {
                                r
                            } else if payload.is_some() {
                                execute_sql_with_payload(
                                    &mut session,
                                    &sql,
                                    default_format,
                                    payload.as_deref(),
                                )
                                .await
                            } else {
                                execute_sql_with_format(&mut session, &sql, default_format).await
                            };
                            match write_reply(
                                &mut stream,
                                &reply,
                                &session.cancel,
                                &self.seam,
                            )
                            .await
                            {
                                // A streamed columnar body has no Content-Length,
                                // so it ends this keep-alive connection.
                                Ok(true) => break,
                                Ok(false) => {}
                                Err(_) => break,
                            }
                        }
                        Err(_) => break,
                    }
                }
            }
        }
        session.cancel.cancel();
    }
}

struct HttpReq {
    method: String,
    path: String,
    query: Option<String>,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

/// Returns the authenticated principal id for connection accounting.
///
/// `T249`: when the product store is wired, credentials come from HTTP Basic,
/// `X-ClickHouse-User`/`X-ClickHouse-Key` or `?user=&password=`, and a wrong or
/// missing pair is `403`/`401` + `516`. `031` FR-017: a handler with no
/// identity store fails closed; there is no anonymous `demo` fallback.
fn authenticate(
    auth: Option<&crate::auth::ClickHouseAuth>,
    headers: &HashMap<String, String>,
    query_user: Option<&str>,
    query_password: Option<&str>,
) -> Result<String, u16> {
    let auth = auth.ok_or(403u16)?;
    let credentials = crate::auth::credentials_from_headers(headers)
        .or_else(|| crate::auth::credentials_from_query(query_user, query_password))
        .ok_or(403u16)?;
    if credentials.password.is_empty() {
        return Err(401);
    }
    if !auth.verify(&credentials.login, &credentials.password) {
        return Err(403);
    }
    Ok(credentials.login)
}

/// One parsed HTTP query string (`T232`). Every accepted key appears at most
/// once; an unaccepted key is refused by name, never ignored.
#[derive(Debug)]
struct HttpQuery {
    sql: Option<String>,
    database: Option<String>,
    default_format: Option<OutputFormat>,
    read_consistency: Option<ReadConsistency>,
    /// `T249`: ClickHouse's `?user=&password=` credential pair.
    user: Option<String>,
    password: Option<String>,
    /// `FR-CH-021`: `?param_<name>=<value>` query parameters.
    parameters: std::collections::BTreeMap<String, String>,
}

/// ClickHouse settings a client may name that W1 does not implement. They are
/// refused `48 NOT_IMPLEMENTED` rather than silently dropped (`wire-refusals`
/// §5.1); an unknown key is `36` (§5.4).
const UNSUPPORTED_CLICKHOUSE_SETTINGS: &[&str] = &[
    "max_result_rows",
    "max_result_bytes",
    "result_overflow_mode",
    "max_execution_time",
    "timeout_overflow_mode",
    "max_memory_usage",
    "max_threads",
    "readonly",
    "wait_end_of_query",
    "send_progress_in_http_headers",
    "session_id",
    "session_timeout",
];

fn parse_http_query(query: Option<&str>) -> Result<HttpQuery, WireException> {
    let mut parsed = HttpQuery {
        sql: None,
        database: None,
        default_format: None,
        read_consistency: None,
        user: None,
        password: None,
        parameters: Default::default(),
    };
    let Some(query) = query else {
        return Ok(parsed);
    };
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        let value = urlencoding_decode(value);
        match key {
            "query" => parsed.sql = Some(value),
            "database" => parsed.database = Some(value),
            "user" => parsed.user = Some(value),
            "password" => parsed.password = Some(value),
            "default_format" | "format" => {
                parsed.default_format = Some(parse_output_format(&value)?);
            }
            "select_sequential_consistency" => {
                parsed.read_consistency = Some(parse_sequential_consistency(&value)?);
            }
            other if other.starts_with("param_") => {
                let name = &other["param_".len()..];
                if name.is_empty() {
                    return Err(WireException::new(
                        36,
                        "BAD_ARGUMENTS",
                        "HTTP parameter name is empty",
                    ));
                }
                parsed.parameters.insert(name.to_string(), value);
            }
            other if UNSUPPORTED_CLICKHOUSE_SETTINGS.contains(&other) => {
                return Err(WireException::new(
                    48,
                    "NOT_IMPLEMENTED",
                    format!("HTTP setting {other} is not implemented in W1"),
                ))
            }
            other => {
                return Err(WireException::new(
                    36,
                    "BAD_ARGUMENTS",
                    format!("unknown HTTP setting {other}"),
                ))
            }
        }
    }
    Ok(parsed)
}

fn parse_output_format(name: &str) -> Result<OutputFormat, WireException> {
    match name.to_ascii_lowercase().as_str() {
        "native" => Ok(OutputFormat::Native),
        "rowbinary" => Ok(OutputFormat::RowBinary),
        "csv" => Ok(OutputFormat::Csv),
        "tsv" | "tabseparated" => Ok(OutputFormat::Tsv),
        "jsoneachrow" => Ok(OutputFormat::JsonEachRow),
        other => Err(WireException::new(
            48,
            "NOT_IMPLEMENTED",
            format!("format {other} is not implemented in W1"),
        )),
    }
}

/// `T234`: `select_sequential_consistency` accepts numeric/boolean and string
/// forms and maps onto the product consistency vocabulary. An unknown value is
/// `36`; an unmeetable level is `159` downstream, never a silent downgrade.
fn parse_sequential_consistency(value: &str) -> Result<ReadConsistency, WireException> {
    match value.trim().trim_matches('\'').to_ascii_lowercase().as_str() {
        "1" | "true" | "on" | "yes" | "quorum" => Ok(ReadConsistency::Quorum),
        "0" | "false" | "off" | "no" | "local" => Ok(ReadConsistency::Local),
        "current_replica" => Ok(ReadConsistency::CurrentReplica),
        other => Err(WireException::new(
            36,
            "BAD_ARGUMENTS",
            format!("unknown select_sequential_consistency value {other}"),
        )),
    }
}

fn urlencoding_decode(s: &str) -> String {
    let mut out = String::new();
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'+' => {
                out.push(' ');
                i += 1;
            }
            b'%' if i + 2 < b.len() => {
                let hex = &s[i + 1..i + 3];
                if let Ok(v) = u8::from_str_radix(hex, 16) {
                    out.push(v as char);
                    i += 3;
                } else {
                    out.push('%');
                    i += 1;
                }
            }
            c => {
                out.push(c as char);
                i += 1;
            }
        }
    }
    out
}

/// One HTTP response, bytes and headers (`contracts/wire-refusals.md` §5.2).
struct HttpResponse {
    status: u16,
    content_type: &'static str,
    body: Vec<u8>,
    exception_code: Option<u32>,
    summary: Option<String>,
}

impl HttpResponse {
    fn ok(content_type: &'static str, body: Vec<u8>, read_rows: u64) -> Self {
        Self {
            status: 200,
            content_type,
            summary: Some(summary(read_rows, body.len() as u64, 0)),
            body,
            exception_code: None,
        }
    }

    fn exception(exception: &WireException) -> Self {
        let body = format!(
            "Code: {}. {}: {}\n",
            exception.code, exception.name, exception.message
        )
        .into_bytes();
        Self {
            status: 500,
            content_type: "text/plain; charset=UTF-8",
            body,
            exception_code: Some(exception.code),
            summary: Some(summary(0, 0, 0)),
        }
    }
}

fn summary(read_rows: u64, read_bytes: u64, written_rows: u64) -> String {
    format!(
        "{{\"read_rows\":\"{read_rows}\",\"read_bytes\":\"{read_bytes}\",\"written_rows\":\"{written_rows}\",\"written_bytes\":\"0\"}}"
    )
}

fn render(reply: &ClickHouseReply) -> HttpResponse {
    match reply {
        ClickHouseReply::Ok => HttpResponse::ok(
            "text/tab-separated-values; charset=UTF-8",
            Vec::new(),
            0,
        ),
        ClickHouseReply::Rows(rows) => {
            let mut body = String::new();
            for (k, v) in rows {
                body.push_str(k);
                body.push('\t');
                body.push_str(v);
                body.push('\n');
            }
            let rows = rows.len() as u64;
            HttpResponse::ok(
                "text/tab-separated-values; charset=UTF-8",
                body.into_bytes(),
                rows,
            )
        }
        ClickHouseReply::Payload(payload) => HttpResponse::ok(
            "text/tab-separated-values; charset=UTF-8",
            format!("payload\t{payload}\n").into_bytes(),
            1,
        ),
        ClickHouseReply::Columnar { result, format } => {
            match encode_columnar(result, *format) {
                Ok(body) => HttpResponse::ok(content_type(*format), body, result.rows),
                Err(exception) => HttpResponse::exception(&exception),
            }
        }
        ClickHouseReply::Error { code, message } => {
            HttpResponse::exception(&legacy_error(code, message))
        }
        ClickHouseReply::Exception(exception) => HttpResponse::exception(exception),
        ClickHouseReply::Batch(replies) => {
            let mut body = Vec::new();
            let mut status = 200;
            let mut content_type = "text/tab-separated-values; charset=UTF-8";
            let mut exception_code = None;
            let mut read_rows = 0u64;
            let mut first = true;
            for reply in replies {
                read_rows += match reply {
                    ClickHouseReply::Columnar { result, .. } => result.rows,
                    ClickHouseReply::Rows(rows) => rows.len() as u64,
                    ClickHouseReply::Payload(_) => 1,
                    _ => 0,
                };
                let mut part = render(reply);
                if first {
                    content_type = part.content_type;
                    first = false;
                }
                body.append(&mut part.body);
                // The batch stops at the first failure; a later success cannot
                // turn a failed batch back into a 200.
                if part.status != 200 {
                    status = part.status;
                    exception_code = part.exception_code;
                }
            }
            HttpResponse {
                status,
                content_type,
                body,
                exception_code,
                summary: Some(summary(read_rows, 0, 0)),
            }
        }
    }
}

#[cfg(feature = "clickhouse")]
fn format_kind(format: OutputFormat) -> spacestorage_columnar::format::FormatKind {
    spacestorage_columnar::format::FormatKind::from_output(format)
}

fn content_type(format: OutputFormat) -> &'static str {
    content_type_for(format)
}

#[cfg(feature = "clickhouse")]
fn content_type_for(format: OutputFormat) -> &'static str {
    format_kind(format).content_type()
}

#[cfg(not(feature = "clickhouse"))]
fn content_type_for(_format: OutputFormat) -> &'static str {
    "application/octet-stream"
}

#[cfg(feature = "clickhouse")]
fn encode_columnar(
    result: &spacestorage_query::capability::ColumnarResult,
    format: OutputFormat,
) -> Result<Vec<u8>, WireException> {
    let config = spacestorage_columnar::format::FormatConfig::default();
    spacestorage_columnar::format::encode_to_vec(
        result,
        format_kind(format),
        &config,
        &spacestorage_query::CancelToken::new(),
    )
    .map_err(|error| WireException::new(error.code() as u32, error.name(), error.to_string()))
}

#[cfg(not(feature = "clickhouse"))]
fn encode_columnar(
    _result: &spacestorage_query::capability::ColumnarResult,
    _format: OutputFormat,
) -> Result<Vec<u8>, WireException> {
    Err(WireException::new(
        1000,
        "POCO_EXCEPTION",
        "columnar encoding is unavailable in this build",
    ))
}

#[cfg(feature = "clickhouse")]
async fn write_reply<W: AsyncWrite + Unpin>(
    w: &mut W,
    reply: &ClickHouseReply,
    cancel: &spacestorage_query::CancelToken,
    seams: &SeamLog,
) -> std::io::Result<bool> {
    // A batch is one HTTP response: concatenate each statement's body under one
    // header. Streaming per element would emit several status lines.
    if matches!(reply, ClickHouseReply::Batch(_)) {
        let response = render(reply);
        write_response(w, &response).await?;
        return Ok(false);
    }
    if let ClickHouseReply::Columnar { result, format } = reply {
        write_columnar_response(w, result, *format, cancel, seams).await?;
        return Ok(true);
    }
    let response = render(reply);
    write_response(w, &response).await?;
    Ok(false)
}

#[cfg(not(feature = "clickhouse"))]
async fn write_reply<W: AsyncWrite + Unpin>(
    w: &mut W,
    reply: &ClickHouseReply,
    _cancel: &spacestorage_query::CancelToken,
    _seams: &SeamLog,
) -> std::io::Result<bool> {
    let response = render(reply);
    write_response(w, &response).await?;
    Ok(false)
}

/// Stream a columnar result through the offloaded format encoder (`T230`).
/// There is no `Content-Length`: the body ends when the connection closes.
///
/// `T238`: the first batch is encoded **before** the `200 OK` head is written, so
/// a failure on the first block is still a real `500` with
/// `X-ClickHouse-Exception-Code`. A failure after the head has started appends
/// the exception text to the body — the only signal HTTP leaves once the status
/// line is committed.
///
/// `T241`: the summary counters come from the execution result, not zeros.
#[cfg(feature = "clickhouse")]
async fn write_columnar_response<W: AsyncWrite + Unpin>(
    w: &mut W,
    result: &spacestorage_query::capability::ColumnarResult,
    format: OutputFormat,
    cancel: &spacestorage_query::CancelToken,
    seams: &SeamLog,
) -> std::io::Result<()> {
    let kind = format_kind(format);
    let config = spacestorage_columnar::format::FormatConfig::default();
    let first = spacestorage_columnar::format::encode_first_batch_offloaded(
        result, kind, &config, cancel, seams,
    )
    .await;
    let first = match first {
        Ok(chunks) => chunks,
        Err(error) => {
            let code = error.code() as u32;
            let exception = WireException::new(
                code,
                crate::dispatch::clickhouse_name(code),
                error.to_string(),
            );
            write_response(w, &render(&ClickHouseReply::Exception(exception))).await?;
            return Ok(());
        }
    };
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {}\r\nConnection: close\r\nX-ClickHouse-Summary: {}\r\n\r\n",
        kind.content_type(),
        summary(result.counters.rows_read, result.counters.bytes_read, result.rows)
    );
    w.write_all(head.as_bytes()).await?;
    for chunk in &first {
        w.write_all(chunk).await?;
    }
    if let Err(error) = spacestorage_columnar::format::encode_offloaded_stream_from(
        result, 1, kind, &config, cancel, seams, w, None,
    )
    .await
    {
        let code = error.code() as u32;
        let name = crate::dispatch::clickhouse_name(code);
        let text = format!("Code: {code}. {name}: {error}\n");
        w.write_all(text.as_bytes()).await?;
    }
    w.flush().await?;
    w.shutdown().await
}

async fn write_response<W: AsyncWrite + Unpin>(
    w: &mut W,
    response: &HttpResponse,
) -> std::io::Result<()> {
    write_http(
        w,
        response.status,
        response.content_type,
        &response.body,
        response.exception_code,
        response.summary.as_deref(),
    )
    .await
}

async fn write_http<W: AsyncWrite + Unpin>(
    w: &mut W,
    status: u16,
    content_type: &str,
    body: &[u8],
    exception_code: Option<u32>,
    summary: Option<&str>,
) -> std::io::Result<()> {
    let reason = match status {
        200 => "OK",
        401 => "Unauthorized",
        403 => "Forbidden",
        429 => "Too Many Requests",
        _ => "Error",
    };
    let mut head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: keep-alive\r\n",
        body.len()
    );
    if let Some(code) = exception_code {
        head.push_str(&format!("X-ClickHouse-Exception-Code: {code}\r\n"));
    }
    if let Some(summary) = summary {
        head.push_str(&format!("X-ClickHouse-Summary: {summary}\r\n"));
    }
    head.push_str("\r\n");
    w.write_all(head.as_bytes()).await?;
    w.write_all(body).await?;
    w.flush().await
}

async fn drain_after_limit_refusal<S: AsyncRead + Unpin>(stream: &mut S) {
    const MAX_DRAIN: usize = 256 * 1024;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
    let mut drained = 0usize;
    let mut tmp = [0u8; 8192];
    while drained < MAX_DRAIN {
        match tokio::time::timeout_at(deadline, stream.read(&mut tmp)).await {
            Ok(Ok(0)) | Err(_) => break,
            Ok(Ok(n)) => drained += n,
            Ok(Err(_)) => break,
        }
    }
}

/// HTTP header section bound, independent of the configured body cap.
const MAX_HTTP_HEADER_BYTES: usize = 64 * 1024;

async fn write_http_limit<S: AsyncWrite + Unpin>(stream: &mut S) -> std::io::Result<()> {
    let body = b"Code: 413. protocol limit exceeded\n";
    write_http(
        stream,
        413,
        "text/plain; charset=UTF-8",
        body,
        Some(413),
        None,
    )
    .await
}

async fn read_http<S: AsyncRead + Unpin>(
    stream: &mut S,
    buf: &mut BytesMut,
    max_body_bytes: u64,
) -> std::io::Result<Option<HttpReq>> {
    loop {
        if let Some(req) = try_parse(buf, max_body_bytes)? {
            return Ok(Some(req));
        }
        let header_open = buf.windows(4).all(|w| w != b"\r\n\r\n");
        if header_open && buf.len() > MAX_HTTP_HEADER_BYTES {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "protocol limit exceeded",
            ));
        }
        if buf.len() as u64 > max_body_bytes.saturating_add(MAX_HTTP_HEADER_BYTES as u64) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "protocol limit exceeded",
            ));
        }
        let mut tmp = [0u8; 4096];
        match stream.read(&mut tmp).await? {
            0 => return Ok(None),
            n => buf.extend_from_slice(&tmp[..n]),
        }
    }
}

fn try_parse(buf: &mut BytesMut, max_body_bytes: u64) -> std::io::Result<Option<HttpReq>> {
    let Some(header_end) = buf.windows(4).position(|w| w == b"\r\n\r\n") else {
        return Ok(None);
    };
    if header_end > MAX_HTTP_HEADER_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "protocol limit exceeded",
        ));
    }
    let header_bytes = buf[..header_end].to_vec();
    let header_str = String::from_utf8_lossy(&header_bytes);
    let mut lines = header_str.split("\r\n");
    let Some(first) = lines.next() else {
        return Ok(None);
    };
    let Some(rl) = parse_http_request_line(first) else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "bad request line",
        ));
    };
    let (path, query) = split_target(&rl.target);
    let mut headers = HashMap::new();
    let mut content_length = 0usize;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim().to_string();
            if key == "content-length" {
                content_length = val.parse().unwrap_or(0);
                if content_length as u64 > max_body_bytes {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "protocol limit exceeded",
                    ));
                }
            }
            headers.insert(key, val);
        }
    }
    let total = header_end + 4 + content_length;
    if buf.len() < total {
        return Ok(None);
    }
    let _ = buf.split_to(header_end + 4);
    let body = buf.split_to(content_length).to_vec();
    Ok(Some(HttpReq {
        method: rl.method,
        path: path.to_string(),
        query: query.map(|s| s.to_string()),
        headers,
        body,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn try_parse_rejects_oversize_content_length() {
        let raw = b"POST / HTTP/1.1\r\nHost: h\r\nContent-Length: 999999\r\n\r\nbody";
        let mut buf = BytesMut::from(&raw[..]);
        match try_parse(&mut buf, 4096) {
            Err(e) => assert!(e.to_string().contains("protocol limit exceeded")),
            Ok(_) => panic!("expected oversize refusal"),
        }
    }

    /// `031` T095: body at `max_body_bytes` parses; one byte over refuses.
    #[test]
    fn try_parse_at_body_cap_succeeds_one_byte_over_refuses() {
        /// Contract default `protocols.clickhouse.max_body_bytes` (`resource-limits.md`).
        const CAP: u64 = 64 * 1024 * 1024;
        let body = "x".repeat(CAP as usize);
        let req = format!(
            "POST / HTTP/1.1\r\nHost: h\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        let mut buf = BytesMut::from(req.as_bytes());
        try_parse(&mut buf, CAP)
            .expect("at-limit body should parse")
            .expect("complete at-limit request");
        let over = format!(
            "POST / HTTP/1.1\r\nHost: h\r\nContent-Length: {}\r\n\r\n",
            CAP + 1
        );
        let mut buf = BytesMut::from(over.as_bytes());
        match try_parse(&mut buf, CAP) {
            Err(e) => assert!(e.to_string().contains("protocol limit exceeded")),
            Ok(_) => panic!("expected one-byte-over refusal"),
        }
    }

    #[test]
    fn empty_query_password_is_refused_with_401_before_query() {
        let auth = crate::auth::ClickHouseAuth::bootstrap("demo", "demo", "demo");
        assert_eq!(
            authenticate(Some(&auth), &HashMap::new(), Some("demo"), Some("")),
            Err(401)
        );
    }

    /// `031` FR-017: missing credentials, a missing identity store and a wrong
    /// password are all refused; only the explicit pair succeeds.
    #[test]
    fn http_authenticate_fails_closed_without_credentials_or_store() {
        let auth = crate::auth::ClickHouseAuth::bootstrap("demo", "demo", "demo");
        assert_eq!(
            authenticate(Some(&auth), &HashMap::new(), None, None),
            Err(403)
        );
        assert_eq!(
            authenticate(Some(&auth), &HashMap::new(), Some("demo"), Some("wrong")),
            Err(403)
        );
        assert_eq!(
            authenticate(None, &HashMap::new(), Some("demo"), Some("demo")),
            Err(403)
        );
        assert_eq!(
            authenticate(Some(&auth), &HashMap::new(), Some("demo"), Some("demo")),
            Ok("demo".into())
        );
    }

    /// `031` FR-017: a wire request with no credentials is refused `403` + `516`
    /// and executes no statement.
    #[tokio::test]
    async fn http_anonymous_request_is_refused_before_query_execution() {
        let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
        let handler = ClickHouseHttpHandler::with_demo(cat);
        let (mut client, server) = tokio::io::duplex(8192);
        let cancel = CancellationToken::new();
        let c2 = cancel.clone();
        tokio::spawn(async move { handler.serve(server, c2).await });

        let req = "POST /?database=demo HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
        client.write_all(req.as_bytes()).await.unwrap();
        let mut resp = vec![0u8; 512];
        let n = tokio::time::timeout(
            std::time::Duration::from_millis(500),
            client.read(&mut resp),
        )
        .await
        .unwrap()
        .unwrap();
        let s = String::from_utf8_lossy(&resp[..n]);
        assert!(s.starts_with("HTTP/1.1 403"), "{s}");
        assert!(s.contains("X-ClickHouse-Exception-Code: 516"), "{s}");
        cancel.cancel();
    }

    /// `FR-CH-021`: every `?param_<name>=<value>` becomes one binding with the
    /// decoded value, and an empty name is a named `36` refusal.
    #[test]
    fn t158d_http_param_prefix_maps_each_binding() {
        let parsed = parse_http_query(Some(
            "query=SELECT%20%7Blimit%3AUInt64%7D&param_limit=7&param_name=hello%20world",
        ))
        .expect("a valid HTTP query");
        assert_eq!(parsed.sql.as_deref(), Some("SELECT {limit:UInt64}"));
        assert_eq!(
            parsed.parameters.get("limit").map(String::as_str),
            Some("7")
        );
        assert_eq!(
            parsed.parameters.get("name").map(String::as_str),
            Some("hello world")
        );
        let refusal = parse_http_query(Some("param_=x")).expect_err("an empty name");
        assert_eq!(refusal.code, 36);
    }

    /// `FR-CH-023`: a batch is one HTTP response; each statement's body is
    /// concatenated in order and the first failed element decides the status
    /// and the exception-code header.
    #[test]
    fn t158e_batch_is_one_response_and_the_first_failure_sets_the_status() {
        let batch = ClickHouseReply::Batch(vec![
            ClickHouseReply::Ok,
            ClickHouseReply::Rows(vec![("k".into(), "v".into())]),
            ClickHouseReply::Exception(WireException::new(60, "UNKNOWN_TABLE", "missing")),
        ]);
        let response = render(&batch);
        assert_eq!(response.status, 500);
        assert_eq!(response.exception_code, Some(60));
        let body = String::from_utf8_lossy(&response.body);
        assert!(body.contains("k\tv"), "{body}");
        assert!(body.contains("Code: 60"), "{body}");
    }

    #[tokio::test]
    async fn http_ok_when_default_not_in_registry() {
        use spacestorage_authz::Verb;
        use spacestorage_tenancy::Tenancy;

        let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
        let tenancy = Arc::new(Tenancy::new());
        tenancy
            .registry
            .lock()
            .create(Verb::CLUSTER_ADMIN.bits(), "acme")
            .unwrap();
        let handler = ClickHouseHttpHandler::with_demo(Arc::clone(&cat))
            .with_tenancy(tenancy)
            .with_auth(Arc::new(crate::auth::ClickHouseAuth::bootstrap(
                "demo", "demo", "acme",
            )));
        let (mut client, server) = tokio::io::duplex(8192);
        let cancel = CancellationToken::new();
        let c2 = cancel.clone();
        tokio::spawn(async move { handler.serve(server, c2).await });

        let body = "CREATE TABLE u (id String)";
        let req = format!(
            "POST /?database=acme HTTP/1.1\r\nHost: localhost\r\nAuthorization: Basic ZGVtbzpkZW1v\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n{body}",
            body.len()
        );
        client.write_all(req.as_bytes()).await.unwrap();
        let mut resp = vec![0u8; 512];
        let n = tokio::time::timeout(
            std::time::Duration::from_millis(500),
            client.read(&mut resp),
        )
        .await
        .unwrap()
        .unwrap();
        let s = String::from_utf8_lossy(&resp[..n]);
        assert!(s.contains("200"), "{s}");
        assert!(!s.contains("X-ClickHouse-Exception-Code"), "{s}");
        assert!(s.ends_with("\r\n\r\n"), "{s}");
        cancel.cancel();
    }

    #[tokio::test]
    async fn idle_closes_after_authenticated_handshake() {
        use spacestorage_authz::Verb;
        use spacestorage_tenancy::Tenancy;

        let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
        let tenancy = Arc::new(Tenancy::new());
        tenancy
            .registry
            .lock()
            .create(Verb::CLUSTER_ADMIN.bits(), "acme")
            .unwrap();
        let handler = ClickHouseHttpHandler::with_demo(Arc::clone(&cat))
            .with_tenancy(tenancy)
            .with_auth(Arc::new(crate::auth::ClickHouseAuth::bootstrap(
                "demo", "demo", "acme",
            )))
            .with_body_limits(64 * 1024 * 1024, std::time::Duration::from_millis(50));
        let (mut client, server) = tokio::io::duplex(8192);
        let cancel = CancellationToken::new();
        let c2 = cancel.clone();
        tokio::spawn(async move { handler.serve(server, c2).await });
        let req = "POST /?database=acme&query=SELECT%201 HTTP/1.1\r\n\
                   Host: localhost\r\n\
                   X-ClickHouse-User: demo\r\n\
                   X-ClickHouse-Key: demo\r\n\
                   Content-Length: 0\r\n\
                   Connection: keep-alive\r\n\r\n";
        client.write_all(req.as_bytes()).await.unwrap();
        let mut resp = [0u8; 512];
        let n = client.read(&mut resp).await.expect("first response");
        assert!(n > 0, "expected HTTP response");
        tokio::time::sleep(std::time::Duration::from_millis(120)).await;
        let n2 = client.read(&mut resp).await.unwrap_or(0);
        assert_eq!(n2, 0, "expected idle close after handshake");
        cancel.cancel();
    }

    #[cfg(feature = "clickhouse")]
    fn columnar_result() -> spacestorage_query::capability::ColumnarResult {
        use spacestorage_query::capability::{ColumnBatch, ColumnMeta, EncodedColumn};
        use spacestorage_query::relational::LiteralValue;
        use spacestorage_types::ValueDomain;

        let values = vec![
            LiteralValue::String("a".into()),
            LiteralValue::String("b".into()),
        ];
        spacestorage_query::capability::ColumnarResult {
            schema: vec![ColumnMeta {
                name: "s".into(),
                domain: ValueDomain::Utf8,
                nullable: false,
            }],
            batches: vec![ColumnBatch {
                rows: 2,
                columns: vec![EncodedColumn {
                    ordinal: 0,
                    domain: ValueDomain::Utf8,
                    plain: spacestorage_columnar::plain::encode_column(ValueDomain::Utf8, &values)
                        .unwrap(),
                    nulls: None,
                }],
            }],
            tag: "select".into(),
            rows: 2,
            counters: Default::default(),
        }
    }

    /// T124: success status, content type and body follow the format.
    #[cfg(feature = "clickhouse")]
    #[test]
    fn http_success_status_headers_and_body_per_format() {
        let response = render(&ClickHouseReply::Columnar {
            result: columnar_result(),
            format: OutputFormat::Tsv,
        });
        assert_eq!(response.status, 200);
        assert_eq!(
            response.content_type,
            "text/tab-separated-values; charset=UTF-8"
        );
        assert_eq!(String::from_utf8(response.body).unwrap(), "a\nb\n");
        assert!(response.exception_code.is_none());
        assert!(response.summary.unwrap().contains("\"read_rows\":\"2\""));
    }

    /// T124: an error is status 500 with the native code in the header.
    #[test]
    fn http_error_sets_status_500_and_the_exception_code_header() {
        let response = render(&ClickHouseReply::Exception(WireException::new(
            60,
            "UNKNOWN_TABLE",
            "t does not exist",
        )));
        assert_eq!(response.status, 500);
        assert_eq!(response.exception_code, Some(60));
        assert_eq!(
            String::from_utf8(response.body).unwrap(),
            "Code: 60. UNKNOWN_TABLE: t does not exist\n"
        );
    }

    /// T124/T232: the default format is TSV; an unknown format is `48`.
    #[test]
    fn http_default_format_is_tsv_and_unknown_format_is_48() {
        assert_eq!(parse_http_query(None).unwrap().default_format, None);
        assert_eq!(
            parse_http_query(Some("default_format=tsv"))
                .unwrap()
                .default_format,
            Some(OutputFormat::Tsv)
        );
        let error = parse_http_query(Some("default_format=orc")).unwrap_err();
        assert_eq!(error.code, 48);
        assert!(error.message.contains("orc"));
        let response = render(&ClickHouseReply::Exception(error));
        assert_eq!(response.exception_code, Some(48));
    }

    /// T232: the accepted query keys are parsed once and map onto the request.
    #[test]
    fn http_query_accepts_query_database_and_format() {
        let parsed = parse_http_query(Some(
            "query=SELECT%201&database=demo&format=Native",
        ))
        .unwrap();
        assert_eq!(parsed.sql.as_deref(), Some("SELECT 1"));
        assert_eq!(parsed.database.as_deref(), Some("demo"));
        assert_eq!(parsed.default_format, Some(OutputFormat::Native));
    }

    /// T232: a known ClickHouse result-limit setting is `48`, named.
    #[test]
    fn http_query_max_result_rows_is_48() {
        let error = parse_http_query(Some("max_result_rows=10")).unwrap_err();
        assert_eq!(error.code, 48);
        assert_eq!(error.name, "NOT_IMPLEMENTED");
        assert!(error.message.contains("max_result_rows"), "{error:?}");
    }

    /// T232: a known ClickHouse timeout setting is `48`, named.
    #[test]
    fn http_query_max_execution_time_is_48() {
        let error = parse_http_query(Some("max_execution_time=1")).unwrap_err();
        assert_eq!(error.code, 48);
        assert!(error.message.contains("max_execution_time"), "{error:?}");
    }

    /// T232: an unknown query key is `36 BAD_ARGUMENTS`, named.
    #[test]
    fn http_query_unknown_key_is_36() {
        let error = parse_http_query(Some("not_a_setting=1")).unwrap_err();
        assert_eq!(error.code, 36);
        assert_eq!(error.name, "BAD_ARGUMENTS");
        assert!(error.message.contains("not_a_setting"), "{error:?}");
    }

    /// T234: the HTTP alias accepts numeric/boolean and string forms; an
    /// unknown value is `36`.
    #[test]
    fn http_query_select_sequential_consistency_maps_to_quorum() {
        for value in ["1", "true", "on", "%27quorum%27"] {
            let parsed =
                parse_http_query(Some(&format!("select_sequential_consistency={value}")))
                    .unwrap();
            assert_eq!(
                parsed.read_consistency,
                Some(ReadConsistency::Quorum),
                "{value}"
            );
        }
        for value in ["0", "false", "local"] {
            let parsed =
                parse_http_query(Some(&format!("select_sequential_consistency={value}")))
                    .unwrap();
            assert_eq!(
                parsed.read_consistency,
                Some(ReadConsistency::Local),
                "{value}"
            );
        }
        let error =
            parse_http_query(Some("select_sequential_consistency=eventual")).unwrap_err();
        assert_eq!(error.code, 36);
        assert!(error.message.contains("eventual"), "{error:?}");
    }

    /// T124: Native and RowBinary bodies are byte-identical to the encoder.
    #[cfg(feature = "clickhouse")]
    #[test]
    fn http_native_and_rowbinary_bodies_are_byte_identical_to_the_encoder() {
        for format in [OutputFormat::Native, OutputFormat::RowBinary] {
            let result = columnar_result();
            let response = render(&ClickHouseReply::Columnar {
                result: result.clone(),
                format,
            });
            let direct = spacestorage_columnar::format::encode_to_vec(
                &result,
                format_kind(format),
                &spacestorage_columnar::format::FormatConfig::default(),
                &spacestorage_query::CancelToken::new(),
            )
            .unwrap();
            assert_eq!(response.body, direct, "{format:?}");
            assert_eq!(response.content_type, "application/octet-stream");
        }
    }

    #[cfg(feature = "clickhouse")]
    mod read_consistency {
        use super::*;
        use async_trait::async_trait;
        use spacestorage_query::admission::{AdmissionController, AdmissionLimits};
        use spacestorage_query::capability::{
            ColumnarCapability, ColumnarCatalog, ColumnarExec, ColumnarOp, ColumnarResult,
        };
        use spacestorage_query::columnar_ir::{
            ColumnarTableInfo, PartitionSpec, TableSource,
        };
        use spacestorage_query::ExecError;

        struct Fake {
            admission: AdmissionController,
        }

        impl ColumnarCatalog for Fake {
            fn table_info(
                &self,
                namespace: &str,
                database: Option<&str>,
                table: &str,
            ) -> Result<ColumnarTableInfo, ExecError> {
                Ok(ColumnarTableInfo {
                    table_id: uuid::Uuid::nil(),
                    namespace: namespace.into(),
                    database: database.unwrap_or(namespace).into(),
                    name: table.into(),
                    engine: "MergeTree".into(),
                    columns: vec![spacestorage_query::columnar_ir::ColumnDef {
                        name: "id".into(),
                        ordinal: 0,
                        domain: spacestorage_types::ValueDomain::Uint64,
                        nullable: false,
                        default: None,
                        comment: None,
                        codec: None,
                    }],
                    order_by: vec!["id".into()],
                    primary_key: Vec::new(),
                    partition_by: PartitionSpec::None,
                    schema_version: 1,
                    index_granularity: 8192,
                    settings: Default::default(),
                    create_query: String::new(),
                    sample_by: None,
                    source: TableSource::User {
                        database: database.unwrap_or(namespace).into(),
                        table: table.into(),
                    },
                })
            }

            fn list_tables(&self, _ns: &str) -> Result<Vec<ColumnarTableInfo>, ExecError> {
                Ok(Vec::new())
            }
        }

        impl ColumnarCapability for Fake {
            fn supports(&self, _op: ColumnarOp) -> bool {
                true
            }
        }

        #[async_trait]
        impl spacestorage_query::capability::ColumnarOps for Fake {
            async fn execute(
                &self,
                _ctx: ColumnarExec<'_>,
            ) -> Result<ColumnarResult, ExecError> {
                Ok(ColumnarResult::default())
            }

            fn admission(&self) -> &AdmissionController {
                &self.admission
            }
        }

        /// T128/T234: `quorum` on the single W1 replica is satisfied and the
        /// response is a normal 200, never a silent downgrade or an error. The
        /// ClickHouse alias is accepted in numeric/boolean and string forms; an
        /// unknown value is `36`.
        #[tokio::test]
        async fn read_consistency_setting_is_validated_and_quorum_on_one_replica_succeeds() {
            let ops = std::sync::Arc::new(Fake {
                admission: AdmissionController::new(AdmissionLimits::default()),
            });
            let catalog = std::sync::Arc::new(std::sync::RwLock::new(
                spacestorage_types::ContainerCatalog::new(),
            ));
            let mut session = SessionState::demo_http(catalog).with_columnar(ops);
            for setting in [
                "spacestorage_read_consistency = 'quorum'".to_string(),
                "select_sequential_consistency = 1".to_string(),
                "select_sequential_consistency = true".to_string(),
                "select_sequential_consistency = 'quorum'".to_string(),
                "select_sequential_consistency = 0".to_string(),
            ] {
                let reply = execute_sql_with_format(
                    &mut session,
                    &format!("SELECT id FROM t SETTINGS {setting}"),
                    Some(OutputFormat::Tsv),
                )
                .await;
                let response = render(&reply);
                assert_eq!(
                    response.status,
                    200,
                    "`{setting}`: {:?}",
                    String::from_utf8_lossy(&response.body)
                );
            }

            let reply = execute_sql_with_format(
                &mut session,
                "SELECT id FROM t SETTINGS select_sequential_consistency = 'eventual'",
                Some(OutputFormat::Tsv),
            )
            .await;
            match reply {
                ClickHouseReply::Exception(exception) => assert_eq!(exception.code, 36),
                other => panic!("{other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn http_smoke_create_insert_select() {
        let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
        let handler = ClickHouseHttpHandler::with_demo(cat);
        let (mut client, server) = tokio::io::duplex(8192);
        let cancel = CancellationToken::new();
        let c2 = cancel.clone();
        tokio::spawn(async move { handler.serve(server, c2).await });

        let body = "CREATE TABLE u (id String)";
        let req = format!(
            "POST / HTTP/1.1\r\nHost: localhost\r\nAuthorization: Basic ZGVtbzpkZW1v\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n{body}",
            body.len()
        );
        client.write_all(req.as_bytes()).await.unwrap();
        let mut resp = vec![0u8; 512];
        let n = tokio::time::timeout(
            std::time::Duration::from_millis(500),
            client.read(&mut resp),
        )
        .await
        .unwrap()
        .unwrap();
        let s = String::from_utf8_lossy(&resp[..n]);
        assert!(s.contains("200"), "{s}");
        assert!(!s.contains("X-ClickHouse-Exception-Code"), "{s}");
        cancel.cancel();
    }

    /// T238: a first-block encoder failure is still a real `500` with the
    /// exception code, because the head is written only after batch 0 encodes.
    #[cfg(feature = "clickhouse")]
    #[tokio::test]
    async fn http_first_block_encode_failure_is_a_500_exception() {
        let result = stream_result(false);
        let mut out: Vec<u8> = Vec::new();
        write_columnar_response(
            &mut out,
            &result,
            OutputFormat::JsonEachRow,
            &spacestorage_query::CancelToken::new(),
            &SeamLog::new(),
        )
        .await
        .unwrap();
        let head_end = out.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
        let head = String::from_utf8_lossy(&out[..head_end]);
        assert!(head.starts_with("HTTP/1.1 500"), "{head}");
        assert!(head.contains("X-ClickHouse-Exception-Code:"), "{head}");
        let body = String::from_utf8_lossy(&out[head_end + 4..]);
        assert!(body.contains("Code: 1000."), "{body}");
    }

    /// T238: a failure after the `200 OK` head is committed appends a real
    /// exception body instead of truncating the response silently.
    #[cfg(feature = "clickhouse")]
    #[tokio::test]
    async fn http_midstream_encode_failure_appends_the_exception_body() {
        let result = stream_result(true);
        let mut out: Vec<u8> = Vec::new();
        write_columnar_response(
            &mut out,
            &result,
            OutputFormat::JsonEachRow,
            &spacestorage_query::CancelToken::new(),
            &SeamLog::new(),
        )
        .await
        .unwrap();
        let head_end = out.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
        let head = String::from_utf8_lossy(&out[..head_end]);
        assert!(head.starts_with("HTTP/1.1 200"), "{head}");
        let body = String::from_utf8_lossy(&out[head_end + 4..]);
        assert!(body.starts_with("{\"s\":\"a\"}\n"), "first block streamed: {body}");
        assert!(body.contains("Code: 1000."), "no exception body: {body}");
        assert!(body.ends_with('\n'), "exception body is terminated: {body}");
    }

    /// T242: the production streaming writer (`write_columnar_response`, which
    /// uses `encode_first_batch_offloaded` + `encode_offloaded_stream_from`)
    /// emits exactly the in-memory encoder bytes for every row format.
    #[cfg(feature = "clickhouse")]
    #[tokio::test]
    async fn http_streaming_writer_bytes_match_the_encoder_for_every_row_format() {
        for format in [
            OutputFormat::RowBinary,
            OutputFormat::Csv,
            OutputFormat::Tsv,
            OutputFormat::JsonEachRow,
        ] {
            let result = columnar_result();
            let mut out: Vec<u8> = Vec::new();
            write_columnar_response(
                &mut out,
                &result,
                format,
                &spacestorage_query::CancelToken::new(),
                &SeamLog::new(),
            )
            .await
            .unwrap();
            let head_end = out.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
            let head = String::from_utf8_lossy(&out[..head_end]);
            assert!(head.starts_with("HTTP/1.1 200"), "{format:?}: {head}");
            let direct = spacestorage_columnar::format::encode_to_vec(
                &result,
                format_kind(format),
                &spacestorage_columnar::format::FormatConfig::default(),
                &spacestorage_query::CancelToken::new(),
            )
            .unwrap();
            assert_eq!(&out[head_end + 4..], direct.as_slice(), "{format:?}");
        }
    }

    /// Two batches: `valid` keeps the harmless one; `false` makes the first
    /// batch's Utf8 plain column invalid, so the encoder fails before any byte.
    #[cfg(feature = "clickhouse")]
    fn stream_result(valid_first: bool) -> spacestorage_query::capability::ColumnarResult {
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
                // length 1, byte 0xFF: not valid UTF-8 for any decoder.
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

    #[tokio::test]
    async fn mismatch_redis_refused() {
        let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
        let handler = ClickHouseHttpHandler::with_demo(cat);
        let (mut client, server) = tokio::io::duplex(1024);
        let cancel = CancellationToken::new();
        let c2 = cancel.clone();
        tokio::spawn(async move { handler.serve(server, c2).await });
        client.write_all(b"*1\r\n$4\r\nPING\r\n").await.unwrap();
        let mut out = vec![0u8; 128];
        let n = tokio::time::timeout(std::time::Duration::from_millis(300), client.read(&mut out))
            .await
            .unwrap()
            .unwrap();
        let s = String::from_utf8_lossy(&out[..n]);
        assert!(s.contains("400") || s.contains("mismatch"), "{s}");
        cancel.cancel();
    }
}
