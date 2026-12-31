//! HTTP/1.1 serve loop over the `protocol-core` helpers (`021` T102; FR-070).
//!
//! This module is the whole Prometheus entrypoint: one own port, one handler,
//! one `timeseries` container per request. It only translates:
//!
//! * `POST /api/v1/write` → engine `append` (through the `013` durability path),
//! * `POST /api/v1/read` → engine `range` → `prompb.ReadResponse`,
//! * the six query-API endpoints → the PromQL front end → the shared capability
//!   seam, and
//! * the admin TSDB paths → the engine's tombstone, cleanup and snapshot
//!   operations under the `014` container admin right (`crate::admin`).
//!
//! The namespace is **credential-bound** (`002` FR-009): it is the handler's
//! configured namespace and a namespace in the path, the query string or the
//! `X-SpaceStorage-Namespace` header is refused, never obeyed.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, RwLock};

use bytes::BytesMut;
use serde_json::Value;
use spacestorage_authz::{AccessKeyStore, PrincipalStore, Verb};
use spacestorage_protocol_core::{
    NAMESPACE_HEADER, ProtocolFamily, bind_credential_namespace, default_timeout,
    parse_http_request_line, peek_signature, split_target,
};
use spacestorage_timeseries::promql::lower::{DEFAULT_LOOKBACK_MS, DEFAULT_STEP_MS};
use spacestorage_timeseries::{
    ContainerDescription, RangeSeries, Selector, TimeSeriesEngine, TimeSource, WallClock,
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio_util::sync::CancellationToken;

use crate::admin;
use crate::errors::{ErrorType, PrometheusError, success};
use crate::query_api::{self, Params};
use crate::remote::{self, MetadataStore};
use crate::routing::RoutingTable;
use crate::{
    JSON_CONTENT_TYPE, PROTOBUF_CONTENT_TYPE, REMOTE_READ_VERSION_HEADER,
    REMOTE_WRITE_VERSION_HEADER, SNAPPY_ENCODING, check_wire_version,
};

/// The largest request body this entrypoint accepts (headers and body).
pub const MAX_REQUEST_BYTES: usize = 64 * 1024 * 1024;
/// Header section bound before parse (`031` FR-027).
pub const MAX_HEADER_BYTES: usize = 64 * 1024;
/// Default idle close after handshake.
pub const DEFAULT_IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

/// The OTLP metric endpoints. OTLP is a different wire protocol, not a version of
/// the Prometheus one, so it is refused by **protocol** name before any body is
/// decoded (`021` T115/T121; FR-070).
pub const OTLP_PATHS: &[&str] = &["/api/v1/otlp/v1/metrics", "/otlp/v1/metrics"];

/// Paths Prometheus clients might probe that this storage API does not serve.
///
/// They are refused by name (`021` FR-112) instead of answering `404` with no
/// reason, so an operator can see *which* capability is missing.
pub const REFUSED_PATHS: &[&str] = &[
    "/federate",
    "/api/v1/rules",
    "/api/v1/alerts",
    "/api/v1/alertmanagers",
    "/api/v1/push",
];

/// One parsed HTTP request (`GET`/`POST`, path, query, headers, body).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpRequest {
    pub method: String,
    pub path: String,
    /// The raw query string, still percent-encoded.
    pub query: Option<String>,
    /// Lower-cased header names.
    pub headers: HashMap<String, String>,
    pub body: Vec<u8>,
}

/// The result of trying to parse one request out of a buffer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParseOutcome {
    /// More bytes are needed.
    Incomplete,
    /// A complete request and the number of bytes it occupied.
    Complete(HttpRequest, usize),
    /// The buffer can never become a valid request.
    Invalid { status: u16, message: String },
}

impl HttpRequest {
    /// Parse one HTTP/1.1 request from the front of `buf`.
    pub fn parse(buf: &[u8]) -> ParseOutcome {
        Self::parse_limited(buf, MAX_REQUEST_BYTES)
    }

    /// Parse one request, refusing a declared body above `max_request_bytes`.
    pub fn parse_limited(buf: &[u8], max_request_bytes: usize) -> ParseOutcome {
        let Some(header_end) = find(buf, b"\r\n\r\n") else {
            if buf.len() > MAX_HEADER_BYTES {
                return ParseOutcome::Invalid {
                    status: 413,
                    message: "request_headers: too large".into(),
                };
            }
            return ParseOutcome::Incomplete;
        };
        let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
        let mut lines = head.split("\r\n");
        let Some(first) = lines.next() else {
            return ParseOutcome::Invalid {
                status: 400,
                message: "request_line: empty".into(),
            };
        };
        let Some(request_line) = parse_http_request_line(first) else {
            return ParseOutcome::Invalid {
                status: 400,
                message: format!("request_line: '{first}' is not HTTP/1.x"),
            };
        };
        let (path, query) = split_target(&request_line.target);
        let mut headers = HashMap::new();
        let mut content_length = 0usize;
        for line in lines {
            if line.is_empty() {
                continue;
            }
            let Some((name, value)) = line.split_once(':') else {
                return ParseOutcome::Invalid {
                    status: 400,
                    message: format!("header: '{line}' is not name: value"),
                };
            };
            let name = name.trim().to_ascii_lowercase();
            let value = value.trim().to_string();
            if name == "content-length" {
                match value.parse::<usize>() {
                    Ok(length) => content_length = length,
                    Err(_) => {
                        return ParseOutcome::Invalid {
                            status: 400,
                            message: format!("content-length: '{value}' is not a length"),
                        };
                    }
                }
            }
            headers.insert(name, value);
        }
        let total = header_end + 4 + content_length;
        if total > max_request_bytes {
            return ParseOutcome::Invalid {
                status: 413,
                message: format!(
                    "request_body: {content_length} bytes exceeds {max_request_bytes}"
                ),
            };
        }
        if buf.len() < total {
            return ParseOutcome::Incomplete;
        }
        let body = buf[header_end + 4..total].to_vec();
        ParseOutcome::Complete(
            HttpRequest {
                method: request_line.method,
                path: path.to_string(),
                query: query.map(str::to_string),
                headers,
                body,
            },
            total,
        )
    }

    /// One header, lower-cased name.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).map(String::as_str)
    }

    /// The form/query pairs of the request: the query string, then — for a
    /// `POST` form body — the body pairs, so a body value wins on repetition.
    pub fn api_pairs(&self) -> Result<Vec<(String, String)>, PrometheusError> {
        let mut pairs = decode_pairs(self.query.as_deref().unwrap_or_default())?;
        if self.method == "POST" && !self.body.is_empty() {
            let is_form = self
                .header("content-type")
                .map(|value| {
                    value
                        .split(';')
                        .next()
                        .map(|media| {
                            media
                                .trim()
                                .eq_ignore_ascii_case("application/x-www-form-urlencoded")
                        })
                        .unwrap_or(false)
                })
                .unwrap_or(true);
            if is_form {
                let text = std::str::from_utf8(&self.body)
                    .map_err(|_| PrometheusError::bad_data("request_body: not UTF-8 form data"))?;
                pairs.extend(decode_pairs(text)?);
            }
        }
        Ok(pairs)
    }

    /// The namespace this request presents, if any. A credential-bound surface
    /// refuses it rather than obeying it.
    pub fn presented_namespace(&self) -> (Option<String>, Option<String>) {
        let query = self.query.as_deref().and_then(|query| {
            decode_pairs(query).ok().and_then(|pairs| {
                pairs
                    .into_iter()
                    .find(|(name, _)| name == "namespace")
                    .map(|(_, value)| value)
            })
        });
        let header = self
            .header(&NAMESPACE_HEADER.to_ascii_lowercase())
            .map(str::to_string);
        (query, header)
    }
}

/// A response the entrypoint can write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpResponse {
    pub status: u16,
    pub content_type: &'static str,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl HttpResponse {
    pub fn json(status: u16, value: &Value) -> Self {
        Self {
            status,
            content_type: JSON_CONTENT_TYPE,
            headers: Vec::new(),
            body: serde_json::to_vec(value).unwrap_or_else(|_| b"{}".to_vec()),
        }
    }

    /// The Prometheus error envelope, never a `200` with an empty payload.
    pub fn error(error: &PrometheusError) -> Self {
        let mut response = Self::json(error.status(), &error.to_body());
        if error.message().contains("unsupported_wire_version") {
            response
                .headers
                .push(("X-SpaceStorage-Wire-Version".into(), "0.1.0".into()));
        }
        response
    }

    pub fn protobuf(body: Vec<u8>) -> Self {
        Self {
            status: 200,
            content_type: PROTOBUF_CONTENT_TYPE,
            headers: vec![("Content-Encoding".to_string(), SNAPPY_ENCODING.to_string())],
            body,
        }
    }

    /// `204 No Content`, what a successful remote write answers.
    pub fn no_content() -> Self {
        Self {
            status: 204,
            content_type: JSON_CONTENT_TYPE,
            headers: Vec::new(),
            body: Vec::new(),
        }
    }

    pub fn render(&self, keep_alive: bool) -> Vec<u8> {
        let reason = reason_phrase(self.status);
        let connection = if keep_alive { "keep-alive" } else { "close" };
        let mut out = format!(
            "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: {}\r\n",
            self.status,
            reason,
            self.content_type,
            self.body.len(),
            connection
        );
        for (name, value) in &self.headers {
            out.push_str(&format!("{name}: {value}\r\n"));
        }
        out.push_str("\r\n");
        let mut bytes = out.into_bytes();
        bytes.extend_from_slice(&self.body);
        bytes
    }
}

fn reason_phrase(status: u16) -> &'static str {
    match status {
        200 => "OK",
        204 => "No Content",
        400 => "Bad Request",
        404 => "Not Found",
        405 => "Method Not Allowed",
        413 => "Payload Too Large",
        500 => "Internal Server Error",
        503 => "Service Unavailable",
        _ => "Error",
    }
}

/// The containers this handler serves, by name.
///
/// The registry is shared (`Arc`) so a node can add a container after the
/// handler exists; a request for a container that is not registered is a named
/// `unavailable` refusal, never an empty success.
#[derive(Clone, Default)]
pub struct EngineRegistry {
    engines: Arc<RwLock<BTreeMap<String, Arc<TimeSeriesEngine>>>>,
}

impl EngineRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert(&self, container: impl Into<String>, engine: Arc<TimeSeriesEngine>) {
        self.engines
            .write()
            .expect("engine registry lock")
            .insert(container.into(), engine);
    }

    pub fn get(&self, container: &str) -> Option<Arc<TimeSeriesEngine>> {
        self.engines
            .read()
            .expect("engine registry lock")
            .get(container)
            .cloned()
    }

    pub fn names(&self) -> Vec<String> {
        self.engines
            .read()
            .expect("engine registry lock")
            .keys()
            .cloned()
            .collect()
    }

    pub fn len(&self) -> usize {
        self.engines.read().expect("engine registry lock").len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// The Prometheus entrypoint.
pub struct PrometheusHandler {
    /// The credential-bound namespace (`002` FR-009).
    pub namespace: String,
    pub routing: RoutingTable,
    pub engines: EngineRegistry,
    pub metadata: MetadataStore,
    clock: Arc<dyn TimeSource>,
    /// The `014` grants this principal holds. The admin TSDB paths require
    /// [`Verb::CLUSTER_ADMIN`]; the default is the full admin grant so an
    /// embedded handler keeps working (`021` T161).
    admin_grants: Verb,
    /// When true, remote write/read/query require projected tenant credentials (`031`).
    tenant_auth: bool,
    access_keys: Option<Arc<AccessKeyStore>>,
    principals: Option<Arc<PrincipalStore>>,
    identity_refresh: Option<IdentityRefresh>,
    idle_timeout: std::time::Duration,
    max_request_bytes: usize,
}

/// Awaited before each request so a disabled owning principal is refused on
/// the next request (`031` FR-009).
pub type IdentityRefresh = Arc<
    dyn Fn() -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>
        + Send
        + Sync,
>;

impl PrometheusHandler {
    pub fn new(
        namespace: impl Into<String>,
        routing: RoutingTable,
        engines: EngineRegistry,
    ) -> Self {
        Self {
            namespace: namespace.into(),
            routing,
            engines,
            metadata: MetadataStore::new(),
            clock: Arc::new(WallClock),
            admin_grants: Verb::CLUSTER_ADMIN,
            tenant_auth: false,
            access_keys: None,
            principals: None,
            identity_refresh: None,
            idle_timeout: DEFAULT_IDLE_TIMEOUT,
            max_request_bytes: MAX_REQUEST_BYTES,
        }
    }

    pub fn with_idle_timeout(mut self, idle_timeout: std::time::Duration) -> Self {
        self.idle_timeout = idle_timeout;
        self
    }

    pub fn with_max_request_bytes(mut self, max_request_bytes: u64) -> Self {
        self.max_request_bytes = usize::try_from(max_request_bytes).unwrap_or(MAX_REQUEST_BYTES);
        self
    }

    /// Arm fail-closed credential checks for every listener (`031` FR-016).
    ///
    /// The node wires this unconditionally; embedded/in-process conformance
    /// handlers that do not call it keep the `021` unauthenticated seam.
    pub fn with_tenant_auth(mut self, access_keys: Arc<AccessKeyStore>) -> Self {
        self.tenant_auth = true;
        self.access_keys = Some(access_keys);
        self
    }

    /// Owning principals for projected access keys (`031` FR-009).
    pub fn with_principals(mut self, principals: Arc<PrincipalStore>) -> Self {
        self.principals = Some(principals);
        self
    }

    /// Project cluster identity before each authenticated request.
    pub fn with_identity_refresh(mut self, refresh: IdentityRefresh) -> Self {
        self.identity_refresh = Some(refresh);
        self
    }

    /// A handler with a declared default container and no rules.
    pub fn default_container(
        namespace: impl Into<String>,
        container: impl Into<String>,
        engines: EngineRegistry,
    ) -> Self {
        let namespace = namespace.into();
        let table = RoutingTable::default_only(namespace.clone(), container);
        Self::new(namespace, table, engines)
    }

    pub fn with_clock(mut self, clock: Arc<dyn TimeSource>) -> Self {
        self.clock = clock;
        self
    }

    /// Set the `014` grants this principal holds (`021` T161). A handler without
    /// [`Verb::CLUSTER_ADMIN`] refuses every admin TSDB endpoint naming the
    /// operation and the missing right.
    pub fn with_admin_grants(mut self, grants: Verb) -> Self {
        self.admin_grants = grants;
        self
    }

    /// The grants the admin surface checks.
    pub fn admin_grants(&self) -> Verb {
        self.admin_grants
    }

    pub fn now_ms(&self) -> i64 {
        self.clock.now_ms()
    }

    /// The container description annotated with the routing view that served it
    /// (`021` T112/SC-013).
    pub fn describe_container(&self, container: &str) -> Option<ContainerDescription> {
        let engine = self.engines.get(container)?;
        Some(
            self.routing
                .describe_container(engine.describe(self.now_ms()), container),
        )
    }

    /// Answer one request. This is the in-process seam used by conformance; the
    /// TCP loop only frames it.
    pub async fn handle(&self, request: HttpRequest) -> HttpResponse {
        match self.dispatch(request).await {
            Ok(response) => response,
            Err(error) => HttpResponse::error(&error),
        }
    }

    async fn dispatch(&self, request: HttpRequest) -> Result<HttpResponse, PrometheusError> {
        if let Some(refresh) = self.identity_refresh.as_ref() {
            refresh().await;
        }
        let path = request.path.as_str();
        crate::auth::authorize_tenant_request(
            self.tenant_auth,
            self.access_keys.as_ref(),
            self.principals.as_deref(),
            &self.namespace,
            &request,
            path,
        )?;
        crate::auth::authorize_admin_request(
            self.tenant_auth,
            self.access_keys.as_ref(),
            self.principals.as_deref(),
            &self.namespace,
            &request,
            path,
        )?;
        // Namespace is bound to the credential before anything else runs.
        let (presented_in_query, presented_in_header) = request.presented_namespace();
        bind_credential_namespace(
            &self.namespace,
            None,
            presented_in_query.as_deref(),
            presented_in_header.as_deref(),
        )
        .map_err(|error| PrometheusError::bad_data(error.to_string()))?;

        if admin::is_admin_path(path) {
            return self.admin_tsdb(&request).await;
        }
        if OTLP_PATHS.contains(&path) {
            return Err(PrometheusError::bad_data(format!(
                "capability_unsupported: protocol=otlp element={path} (this build serves the Prometheus 0.1.0 wire protocol only)"
            )));
        }
        if REFUSED_PATHS.contains(&path) {
            return Err(PrometheusError::bad_data(format!(
                "capability_unsupported: element={path} (this build serves storage APIs only)"
            )));
        }

        match path {
            remote::WRITE_PATH => self.remote_write(&request).await,
            remote::READ_PATH => self.remote_read(&request),
            query_api::QUERY_PATH => self.query(&request),
            query_api::QUERY_RANGE_PATH => self.query_range(&request),
            query_api::SERIES_PATH => self.series(&request),
            query_api::LABELS_PATH => self.labels(&request),
            query_api::METADATA_PATH => self.metadata_endpoint(&request),
            _ => {
                if let Some(name) = label_values_name(path) {
                    return self.label_values(&request, name);
                }
                Err(PrometheusError::not_found(format!(
                    "unknown_endpoint: path={path}"
                )))
            }
        }
    }

    // -- remote write ------------------------------------------------------

    async fn remote_write(&self, request: &HttpRequest) -> Result<HttpResponse, PrometheusError> {
        require_method(request, &["POST"])?;
        check_wire_version(request.header(REMOTE_WRITE_VERSION_HEADER))?;
        if !remote::is_protobuf_content_type(request.header("content-type")) {
            return Err(PrometheusError::bad_data(format!(
                "remote_write_body: content-type '{}' is not {PROTOBUF_CONTENT_TYPE}",
                request.header("content-type").unwrap_or("<absent>")
            )));
        }
        if !remote::is_snappy_encoding(request.header("content-encoding")) {
            return Err(PrometheusError::bad_data(format!(
                "remote_write_body: content-encoding '{}' is not {SNAPPY_ENCODING}",
                request.header("content-encoding").unwrap_or("<absent>")
            )));
        }
        let write = remote::decode_write_body(&request.body)?;

        if write.timeseries.is_empty() {
            // A metadata-only write stores no sample and needs no route. It is
            // still acknowledged so a client is not forced to retry forever.
            self.metadata.record(&write.metadata);
            return Ok(HttpResponse::no_content());
        }

        let labels = write
            .series_labels()
            .map_err(|error| PrometheusError::from_timeseries(&error))?;
        let container = self
            .routing
            .resolve_batch(labels.iter().cloned())
            .map_err(|error| {
                PrometheusError::from_timeseries(&error).with_route(&render_labels(labels.first()))
            })?;
        let engine = self.engine(&container)?;
        let args = write
            .to_append_args()
            .map_err(|error| PrometheusError::from_timeseries(&error))?;
        // One engine handle, one append: the acknowledged write obeys the `013`
        // durability contract and the single write choke point inside `append`.
        engine
            .append(args)
            .await
            .map_err(|error| PrometheusError::from_engine(&error))?;
        self.metadata.record(&write.metadata);
        Ok(HttpResponse::no_content())
    }

    // -- remote read -------------------------------------------------------

    fn remote_read(&self, request: &HttpRequest) -> Result<HttpResponse, PrometheusError> {
        require_method(request, &["POST"])?;
        check_wire_version(request.header(REMOTE_READ_VERSION_HEADER))?;
        if !remote::is_protobuf_content_type(request.header("content-type")) {
            return Err(PrometheusError::bad_data(format!(
                "remote_read_body: content-type '{}' is not {PROTOBUF_CONTENT_TYPE}",
                request.header("content-type").unwrap_or("<absent>")
            )));
        }
        let read = remote::decode_read_body(&request.body)?;
        let mut results: Vec<Vec<RangeSeries>> = Vec::with_capacity(read.queries.len());
        for query in &read.queries {
            if !query.has_matchers() {
                return Err(PrometheusError::bad_data(
                    "remote_read: query has no matcher (it would select every series)",
                ));
            }
            let matchers = query
                .to_matchers()
                .map_err(|error| PrometheusError::from_timeseries(&error))?;
            let route = query.render_matchers().join(",");
            let container = self
                .routing
                .resolve_request(&matchers)
                .map_err(|error| PrometheusError::from_timeseries(&error).with_route(&route))?;
            let engine = self.engine(&container)?;
            let selector = Selector::new(
                matchers,
                query.start_timestamp_ms,
                query.end_timestamp_ms.saturating_add(1),
            )
            .map_err(|error| PrometheusError::from_timeseries(&error))?;
            let range = engine
                .range(&selector)
                .map_err(|error| PrometheusError::from_engine(&error))?;
            results.push(range.series);
        }
        let response = spacestorage_timeseries::prompb::read::ReadResponse::from_queries(
            &read.queries,
            &results,
        );
        Ok(HttpResponse::protobuf(remote::encode_read_response(
            &response,
        )))
    }

    // -- query API ---------------------------------------------------------

    fn query(&self, request: &HttpRequest) -> Result<HttpResponse, PrometheusError> {
        require_method(request, &["GET", "POST"])?;
        let params = Params::from_pairs(&request.api_pairs()?)?;
        let expression = params
            .query
            .as_deref()
            .ok_or_else(|| PrometheusError::bad_data("query: missing expression"))?;
        let at = params.time_ms.unwrap_or_else(|| self.now_ms());
        let timeout_ms = resolve_timeout(params.timeout_ms)?;

        // Route with the documented lookback first: routing depends on the
        // selector groups only, never on the lookback window.
        let routed_lookback = params.lookback_ms.unwrap_or(DEFAULT_LOOKBACK_MS);
        let routed = query_api::lower_query(
            expression,
            "",
            at.saturating_sub(routed_lookback),
            at.saturating_add(1),
            DEFAULT_STEP_MS,
            routed_lookback,
        )?;
        let container = self.route_plan(&routed, expression)?;
        let engine = self.engine(&container)?;
        // `002` FR-025 precedence: the per-query override wins, then the
        // container's configured lookback, then the documented `5m` default.
        let lookback = params
            .lookback_ms
            .unwrap_or_else(|| engine.options().lookback_ms);
        let mut lowered = query_api::lower_query(
            expression,
            &container,
            at.saturating_sub(lookback),
            at.saturating_add(1),
            DEFAULT_STEP_MS,
            lookback,
        )?;
        lowered.container = container.clone();
        // The client's timeout is carried on the plan's selectors; no value is
        // invented here (`021` FR-065/T232).
        lowered = lowered.with_timeout_ms(timeout_ms);
        let evaluation = query_api::evaluate(&engine, &self.namespace, &lowered)?;
        let data = query_api::instant_data(&evaluation, at)?;
        Ok(HttpResponse::json(200, &success(data)))
    }

    fn query_range(&self, request: &HttpRequest) -> Result<HttpResponse, PrometheusError> {
        require_method(request, &["GET", "POST"])?;
        let params = Params::from_pairs(&request.api_pairs()?)?;
        let expression = params
            .query
            .as_deref()
            .ok_or_else(|| PrometheusError::bad_data("query: missing expression"))?;
        let start = params
            .start_ms
            .ok_or_else(|| PrometheusError::bad_data("start: missing"))?;
        let end = params
            .end_ms
            .ok_or_else(|| PrometheusError::bad_data("end: missing"))?;
        if end < start {
            return Err(PrometheusError::bad_data(format!(
                "end: {end} is before start {start}"
            )));
        }
        let step = match params.step_ms {
            Some(step) => step,
            // Prometheus requires `step`; a bounded default keeps a bare
            // Grafana probe from asking for an unbounded number of points.
            None => ((end - start) / 250).max(1),
        };
        let timeout_ms = resolve_timeout(params.timeout_ms)?;

        // Route with the documented lookback, then re-lower with the container's
        // configured one (`002` FR-025: per-query override > container > default).
        let routed = query_api::lower_query(
            expression,
            "",
            start,
            end.saturating_add(1),
            step,
            DEFAULT_LOOKBACK_MS,
        )?;
        let container = self.route_plan(&routed, expression)?;
        let engine = self.engine(&container)?;
        let lookback = engine.options().lookback_ms;
        let mut lowered = query_api::lower_query(
            expression,
            &container,
            start,
            end.saturating_add(1),
            step,
            lookback,
        )?;
        lowered.container = container.clone();
        lowered = lowered.with_timeout_ms(timeout_ms);
        let data = query_api::evaluate_range(&engine, &self.namespace, &lowered, start, end, step)?;
        Ok(HttpResponse::json(200, &success(data)))
    }

    fn series(&self, request: &HttpRequest) -> Result<HttpResponse, PrometheusError> {
        require_method(request, &["GET", "POST"])?;
        let params = Params::from_pairs(&request.api_pairs()?)?;
        let (start, end) = self.listing_window(&params);
        let container = self.route_matches(&params.matches)?;
        let engine = self.engine(&container)?;
        let data = query_api::series_data(
            &engine,
            &self.namespace,
            &container,
            &params.matches,
            start,
            end,
        )?;
        Ok(HttpResponse::json(200, &success(data)))
    }

    fn labels(&self, request: &HttpRequest) -> Result<HttpResponse, PrometheusError> {
        require_method(request, &["GET", "POST"])?;
        let params = Params::from_pairs(&request.api_pairs()?)?;
        let (start, end) = self.listing_window(&params);
        let container = self.route_matches(&params.matches)?;
        let engine = self.engine(&container)?;
        let data = query_api::labels_data(
            &engine,
            &self.namespace,
            &container,
            &params.matches,
            start,
            end,
        )?;
        Ok(HttpResponse::json(200, &success(data)))
    }

    fn label_values(
        &self,
        request: &HttpRequest,
        name: &str,
    ) -> Result<HttpResponse, PrometheusError> {
        require_method(request, &["GET", "POST"])?;
        let params = Params::from_pairs(&request.api_pairs()?)?;
        let (start, end) = self.listing_window(&params);
        let container = self.route_matches(&params.matches)?;
        let engine = self.engine(&container)?;
        let data = query_api::label_values_data(
            &engine,
            &self.namespace,
            &container,
            name,
            &params.matches,
            start,
            end,
        )?;
        Ok(HttpResponse::json(200, &success(data)))
    }

    fn metadata_endpoint(&self, request: &HttpRequest) -> Result<HttpResponse, PrometheusError> {
        require_method(request, &["GET", "POST"])?;
        let params = Params::from_pairs(&request.api_pairs()?)?;
        let mut entries = self.metadata.snapshot();
        // `metric` narrows the answer to the named families, as Prometheus
        // does; an unknown family is simply absent.
        if let Some(metric) = params.query_metric.as_deref() {
            entries.retain(|entry| entry.metric_family_name == metric);
        }
        let data = query_api::metadata_data(&entries);
        Ok(HttpResponse::json(200, &success(data)))
    }

    fn listing_window(&self, params: &Params) -> (i64, i64) {
        let end = params.end_ms.unwrap_or_else(|| self.now_ms());
        let start = params
            .start_ms
            .unwrap_or_else(|| end.saturating_sub(query_api::DEFAULT_SERIES_RANGE_MS));
        (start, end)
    }

    // -- routing helpers ---------------------------------------------------

    pub(crate) fn engine(&self, container: &str) -> Result<Arc<TimeSeriesEngine>, PrometheusError> {
        let engine = self.engines.get(container).ok_or_else(|| {
            PrometheusError::unavailable(format!(
                "timeseries_container: '{container}' is not served by this handler (namespace={})",
                self.namespace
            ))
        })?;
        // One route-resolution choke point, so the effective rule set is
        // published on the serving container's own registry during live traffic
        // (`021` T204/FR-117/SC-013; contracts/prometheus-http §4). The gauge
        // describes the rules, not the request, so re-publishing is idempotent.
        engine.publish_routing(&self.namespace, &self.routing.effective_rules(), container);
        Ok(engine)
    }

    /// Route a lowered expression. Every selector of the plan must imply the
    /// same rule/default, because one request maps to one container.
    fn route_plan(
        &self,
        lowered: &spacestorage_timeseries::promql::lower::Lowered,
        expression: &str,
    ) -> Result<String, PrometheusError> {
        let groups = query_api::routing_selectors(lowered)?;
        let mut containers: Vec<String> = Vec::new();
        for group in &groups {
            let container = self.routing.resolve_request(group).map_err(|error| {
                PrometheusError::from_timeseries(&error).with_route(&format!("query={expression}"))
            })?;
            if !containers.contains(&container) {
                containers.push(container);
            }
        }
        if containers.len() > 1 {
            return Err(PrometheusError::from_timeseries(
                &spacestorage_timeseries::TimeseriesError::AmbiguousRoute {
                    container: self.namespace.clone(),
                    candidates: containers.join(","),
                },
            )
            .with_route(&format!("query={expression}")));
        }
        if let Some(container) = containers.pop() {
            return Ok(container);
        }
        // A scalar expression has no selector: it is served by the default.
        self.routing.resolve_request(&[]).map_err(|error| {
            PrometheusError::from_timeseries(&error).with_route(&format!("query={expression}"))
        })
    }

    /// Route a listing request by every `match[]`, refusing a request that
    /// straddles containers.
    pub(crate) fn route_matches(&self, matches: &[String]) -> Result<String, PrometheusError> {
        if matches.is_empty() {
            return self.routing.resolve_request(&[]).map_err(|error| {
                PrometheusError::from_timeseries(&error).with_route("match[]=<all>")
            });
        }
        let mut containers: Vec<String> = Vec::new();
        for selector in matches {
            let matchers = query_api::parse_matchers(selector)?;
            let container = self
                .routing
                .resolve_request(&matchers)
                .map_err(|error| PrometheusError::from_timeseries(&error).with_route(selector))?;
            if !containers.contains(&container) {
                containers.push(container);
            }
        }
        if containers.len() > 1 {
            return Err(PrometheusError::from_timeseries(
                &spacestorage_timeseries::TimeseriesError::AmbiguousRoute {
                    container: self.namespace.clone(),
                    candidates: matches.join(";"),
                },
            ));
        }
        containers.pop().ok_or_else(|| {
            PrometheusError::not_found(format!(
                "route_not_found: container={} route=match[]=<all>",
                self.namespace
            ))
        })
    }

    // -- TCP entrypoint ----------------------------------------------------

    /// Serve one connection until EOF, cancellation, or `Connection: close`.
    pub async fn serve<S>(&self, mut stream: S, cancel: CancellationToken)
    where
        S: AsyncRead + AsyncWrite + Unpin + Send,
    {
        let peeked = match peek_signature(
            &mut stream,
            ProtocolFamily::Prometheus,
            default_timeout(),
        )
        .await
        {
            Ok(buf) => buf,
            Err((_error, refusal)) => {
                let _ = stream.write_all(&refusal.body).await;
                let _ = stream.shutdown().await;
                return;
            }
        };

        let mut buffer = BytesMut::from(peeked.as_slice());
        let mut keep_alive = true;
        let idle_timeout = self.idle_timeout;
        let mut idle_deadline = tokio::time::Instant::now() + idle_timeout;
        while keep_alive {
            let mut chunk = [0u8; 8192];
            let request = loop {
                match HttpRequest::parse_limited(&buffer, self.max_request_bytes) {
                    ParseOutcome::Complete(request, used) => {
                        let _ = buffer.split_to(used);
                        idle_deadline = tokio::time::Instant::now() + idle_timeout;
                        break Some(request);
                    }
                    ParseOutcome::Invalid { status, message } => {
                        let error = PrometheusError::bad_data(message).with_status(status);
                        let _ = stream
                            .write_all(&HttpResponse::error(&error).render(false))
                            .await;
                        break None;
                    }
                    ParseOutcome::Incomplete => {
                        let read = tokio::select! {
                            _ = cancel.cancelled() => return,
                            _ = tokio::time::sleep_until(idle_deadline) => return,
                            read = stream.read(&mut chunk) => read,
                        };
                        match read {
                            Ok(0) => break None,
                            Ok(n) => buffer.extend_from_slice(&chunk[..n]),
                            Err(_) => break None,
                        }
                    }
                }
            };
            let Some(request) = request else {
                break;
            };
            keep_alive = !request
                .header("connection")
                .map(|value| value.eq_ignore_ascii_case("close"))
                .unwrap_or(false);
            let response = self.handle(request).await;
            if stream
                .write_all(&response.render(keep_alive))
                .await
                .is_err()
            {
                break;
            }
            if stream.flush().await.is_err() {
                break;
            }
        }
        let _ = stream.shutdown().await;
    }
}

/// Require one of `methods`, answering a named `405`.
fn require_method(request: &HttpRequest, methods: &[&str]) -> Result<(), PrometheusError> {
    if methods
        .iter()
        .any(|method| request.method.eq_ignore_ascii_case(method))
    {
        return Ok(());
    }
    Err(PrometheusError::bad_data(format!(
        "method: {} is not allowed on {} (allowed: {})",
        request.method,
        request.path,
        methods.join(",")
    ))
    .with_status(405))
}

/// The effective per-query timeout: the client's value when it supplied one,
/// otherwise the engine selector default (`021` FR-065). A non-positive value is
/// a named `bad_data` refusal.
///
/// The returned value is carried onto every selector the plan executes and is
/// reported by the engine selector. The engine has no evaluation deadline check,
/// so this is a declared per-selector budget, not an enforced abort (T232).
fn resolve_timeout(timeout_ms: Option<i64>) -> Result<i64, PrometheusError> {
    query_api::resolve_timeout(timeout_ms)
}

/// The `<name>` of `/api/v1/label/<name>/values`, percent-decoded.
fn label_values_name(path: &str) -> Option<&str> {
    let rest = path.strip_prefix(query_api::LABEL_VALUES_PREFIX)?;
    let name = rest.strip_suffix(query_api::LABEL_VALUES_SUFFIX)?;
    let name = name.strip_suffix('/').unwrap_or(name);
    if name.is_empty() || name.contains('/') {
        return None;
    }
    Some(name)
}

fn render_labels(labels: Option<&spacestorage_timeseries::Labels>) -> String {
    let Some(labels) = labels else {
        return "<empty>".into();
    };
    let pairs: Vec<String> = labels
        .iter()
        .map(|(name, value)| format!("{name}=\"{value}\""))
        .collect();
    format!("{{{}}}", pairs.join(","))
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

/// Decode `a=b&c=d`: `+` is a space and `%XX` is one byte; a malformed escape
/// is a named `bad_data` refusal.
pub fn decode_pairs(text: &str) -> Result<Vec<(String, String)>, PrometheusError> {
    let mut pairs = Vec::new();
    for part in text.split('&') {
        if part.is_empty() {
            continue;
        }
        let (name, value) = match part.split_once('=') {
            Some((name, value)) => (name, value),
            None => (part, ""),
        };
        pairs.push((percent_decode(name)?, percent_decode(value)?));
    }
    Ok(pairs)
}

fn percent_decode(text: &str) -> Result<String, PrometheusError> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'+' => {
                out.push(b' ');
                index += 1;
            }
            b'%' => {
                let hex = bytes
                    .get(index + 1..index + 3)
                    .and_then(|pair| std::str::from_utf8(pair).ok())
                    .and_then(|pair| u8::from_str_radix(pair, 16).ok());
                let Some(byte) = hex else {
                    return Err(PrometheusError::bad_data(format!(
                        "percent_encoding: '{text}' has a malformed escape"
                    )));
                };
                out.push(byte);
                index += 3;
            }
            byte => {
                out.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8(out)
        .map_err(|_| PrometheusError::bad_data(format!("percent_encoding: '{text}' is not UTF-8")))
}

/// The error type a refusal renders under (exposed for tests).
pub fn refusal_type(error: &PrometheusError) -> ErrorType {
    error.error_type()
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use serde_json::json;
    use spacestorage_codec::codec::snappy;
    use spacestorage_timeseries::prompb::read::{Query, ReadRequest, ResponseType};
    use spacestorage_timeseries::prompb::wire::Message;
    use spacestorage_timeseries::prompb::write::{
        Label, MetricMetadata, MetricMetadataType, Sample, TimeSeries, WriteRequest,
    };
    use spacestorage_timeseries::{EngineConfig, FixedClock, Labels, TimeSeriesEngine};
    use spacestorage_types::{ContainerSchema, Field, StorageModeChoice, ValueDomain};

    use super::*;
    use crate::routing::RoutingRule;
    use spacestorage_timeseries::Matcher;

    const NOW: i64 = 1_704_067_200_000;

    fn schema() -> ContainerSchema {
        ContainerSchema {
            fields: [
                ("ts", ValueDomain::Timestamp),
                ("host", ValueDomain::Utf8),
                ("value", ValueDomain::Float64),
            ]
            .into_iter()
            .map(|(name, domain)| Field {
                name: name.into(),
                domain,
                nullable: false,
            })
            .collect(),
        }
    }

    fn get(path: &str) -> HttpRequest {
        let (path, query) = split_target(path);
        HttpRequest {
            method: "GET".into(),
            path: path.into(),
            query: query.map(str::to_string),
            headers: HashMap::new(),
            body: Vec::new(),
        }
    }

    fn post(path: &str, content_type: &str, body: Vec<u8>) -> HttpRequest {
        let mut request = get(path);
        request.method = "POST".into();
        request
            .headers
            .insert("content-type".into(), content_type.into());
        request
            .headers
            .insert("content-encoding".into(), SNAPPY_ENCODING.into());
        request.body = body;
        request
    }

    fn write_request(series: &[(&str, &str, i64, f64)]) -> WriteRequest {
        let mut by_series: BTreeMap<(String, String), Vec<Sample>> = BTreeMap::new();
        for (name, job, ts, value) in series {
            by_series
                .entry(((*name).to_string(), (*job).to_string()))
                .or_default()
                .push(Sample {
                    value: *value,
                    timestamp: *ts,
                });
        }
        WriteRequest {
            timeseries: by_series
                .into_iter()
                .map(|((name, job), samples)| TimeSeries {
                    labels: vec![
                        Label {
                            name: "__name__".into(),
                            value: name,
                        },
                        Label {
                            name: "job".into(),
                            value: job,
                        },
                    ],
                    samples,
                    exemplars: Vec::new(),
                    histograms: Vec::new(),
                })
                .collect(),
            metadata: vec![MetricMetadata {
                metric_type: MetricMetadataType::Gauge,
                metric_family_name: "up".into(),
                help: "1 if up".into(),
                unit: String::new(),
            }],
        }
    }

    fn snappy_write(request: &WriteRequest) -> Vec<u8> {
        snappy::compress(&request.encode_to_bytes())
    }

    async fn engine(name: &str) -> Arc<TimeSeriesEngine> {
        let config =
            EngineConfig::new("metrics", name, schema()).with_mode(StorageModeChoice::Memory);
        Arc::new(
            TimeSeriesEngine::open_memory(config, Arc::new(FixedClock::new(NOW)))
                .await
                .expect("memory engine"),
        )
    }

    async fn handler() -> PrometheusHandler {
        let table = RoutingTable::new(
            "metrics",
            vec![
                RoutingRule::new("app", "app_metrics", r#"{job="app"}"#).unwrap(),
                RoutingRule::new("infra", "infra_metrics", r#"{job=~"node|kubelet"}"#).unwrap(),
            ],
            Some("metrics".into()),
        )
        .unwrap();
        let engines = EngineRegistry::new();
        engines.insert("app_metrics", engine("app_metrics").await);
        engines.insert("infra_metrics", engine("infra_metrics").await);
        engines.insert("metrics", engine("metrics").await);
        PrometheusHandler::new("metrics", table, engines).with_clock(Arc::new(FixedClock::new(NOW)))
    }

    fn body_json(response: &HttpResponse) -> Value {
        serde_json::from_slice(&response.body).expect("JSON body")
    }

    /// T102: a request carries no namespace; presenting one anywhere is refused
    /// even when it equals the credential's own namespace.
    #[tokio::test]
    async fn t102_the_namespace_is_credential_bound() {
        let handler = handler().await;
        for query in ["namespace=metrics", "namespace=other"] {
            let response = handler
                .handle(get(&format!("/api/v1/labels?{query}")))
                .await;
            assert_eq!(response.status, 400);
            let body = body_json(&response);
            assert_eq!(body["errorType"], "bad_data");
            assert!(body["error"].as_str().unwrap().contains("query"));
        }
        let mut request = get("/api/v1/labels");
        request
            .headers
            .insert("x-spacestorage-namespace".into(), "other".into());
        let response = handler.handle(request).await;
        assert_eq!(response.status, 400);
        assert!(
            body_json(&response)["error"]
                .as_str()
                .unwrap()
                .contains("header")
        );
    }

    /// T102: HTTP framing parses incrementally and refuses an over-long body
    /// before it is buffered.
    #[test]
    fn t102_http_framing_is_incremental_and_bounded() {
        let head = b"POST /api/v1/write HTTP/1.1\r\nContent-Length: 4\r\nX-A: b\r\n\r\n";
        let mut buffer = head.to_vec();
        assert_eq!(HttpRequest::parse(&buffer), ParseOutcome::Incomplete);
        buffer.extend_from_slice(b"body");
        let ParseOutcome::Complete(request, used) = HttpRequest::parse(&buffer) else {
            panic!("complete request expected");
        };
        assert_eq!(used, buffer.len());
        assert_eq!(request.path, "/api/v1/write");
        assert_eq!(request.header("x-a"), Some("b"));
        assert_eq!(request.body, b"body");

        let huge = format!(
            "POST /api/v1/write HTTP/1.1\r\nContent-Length: {}\r\n\r\n",
            MAX_REQUEST_BYTES + 1
        );
        assert!(matches!(
            HttpRequest::parse(huge.as_bytes()),
            ParseOutcome::Invalid { status: 413, .. }
        ));
        assert!(matches!(
            HttpRequest::parse(b"nonsense\r\n\r\n"),
            ParseOutcome::Invalid { status: 400, .. }
        ));
    }

    /// T093 kernel: a remote write is routed per series, stored through the
    /// engine, and a read of the same matcher set returns the same samples.
    #[tokio::test]
    async fn t093_remote_write_then_read_round_trips_through_the_engine() {
        let handler = handler().await;
        // One remote write maps to one container, so the two routes are two
        // requests (a straddling request is refused; see the next test).
        for write in [
            write_request(&[
                ("up", "app", NOW - 2_000, 1.0),
                ("up", "app", NOW - 1_000, 0.0),
            ]),
            write_request(&[("node_load", "node", NOW - 1_000, 2.5)]),
        ] {
            let response = handler
                .handle(post(
                    remote::WRITE_PATH,
                    PROTOBUF_CONTENT_TYPE,
                    snappy_write(&write),
                ))
                .await;
            assert_eq!(response.status, 204, "{:?}", body_json(&response));
            assert!(response.body.is_empty());
        }

        // The app series went to the rule's container, not the default.
        let app = handler.engines.get("app_metrics").expect("app engine");
        let labels = Labels::new([
            ("__name__".to_string(), "up".to_string()),
            ("job".to_string(), "app".to_string()),
        ])
        .unwrap();
        let selector = Selector::new(
            vec![Matcher::new("__name__", spacestorage_timeseries::MatchOp::Eq, "up").unwrap()],
            NOW - 10_000,
            NOW + 1,
        )
        .unwrap();
        let range = app.range(&selector).expect("range");
        assert_eq!(range.series.len(), 1);
        assert_eq!(range.series[0].labels, labels);
        assert_eq!(range.series[0].samples.len(), 2);

        // Remote read of the same matcher set.
        let read = ReadRequest {
            queries: vec![Query {
                start_timestamp_ms: NOW - 10_000,
                end_timestamp_ms: NOW,
                matchers: vec![spacestorage_timeseries::prompb::read::LabelMatcher {
                    matcher_type: spacestorage_timeseries::prompb::read::MatcherType::Eq,
                    name: "job".into(),
                    value: "app".into(),
                }],
                hints: None,
            }],
            accepted_response_types: vec![ResponseType::Samples],
        };
        let response = handler
            .handle(post(
                remote::READ_PATH,
                PROTOBUF_CONTENT_TYPE,
                snappy::compress(&read.encode_to_bytes()),
            ))
            .await;
        assert_eq!(response.status, 200);
        assert_eq!(response.content_type, PROTOBUF_CONTENT_TYPE);
        let decoded = snappy::decompress_block(&response.body).expect("snappy response");
        let parsed = spacestorage_timeseries::prompb::read::ReadResponse::from_bytes(
            &bytes::Bytes::from(decoded),
        )
        .expect("ReadResponse");
        assert_eq!(parsed.results.len(), 1);
        assert_eq!(parsed.series_labels(0), vec![labels]);
    }

    /// T093: a write whose series resolve to two containers is refused before
    /// anything is stored, and the refusal names the namespace and the series.
    #[tokio::test]
    async fn t093_a_write_straddling_containers_stores_nothing() {
        let handler = handler().await;
        let write = write_request(&[
            ("up", "app", NOW - 1_000, 1.0),
            ("node_load", "node", NOW - 1_000, 2.0),
        ]);
        let response = handler
            .handle(post(
                remote::WRITE_PATH,
                PROTOBUF_CONTENT_TYPE,
                snappy_write(&write),
            ))
            .await;
        assert_eq!(response.status, 400);
        let body = body_json(&response);
        assert!(body["error"].as_str().unwrap().contains("ambiguous_route"));
        assert!(body["error"].as_str().unwrap().contains("metrics"));
        assert!(body["error"].as_str().unwrap().contains("up{"));
        for container in ["app_metrics", "infra_metrics", "metrics"] {
            let engine = handler.engines.get(container).expect("engine");
            let selector = Selector::new(
                vec![
                    Matcher::new("__name__", spacestorage_timeseries::MatchOp::Regex, ".+")
                        .unwrap(),
                ],
                0,
                NOW + 1,
            )
            .unwrap();
            assert!(engine.range(&selector).unwrap().series.is_empty());
        }
    }

    /// T094: query and query_range render Prometheus vector/matrix shapes.
    #[tokio::test]
    async fn t094_query_endpoints_render_prometheus_shapes() {
        let handler = handler().await;
        let write = write_request(&[
            ("up", "app", NOW - 2_000, 1.0),
            ("up", "app", NOW - 1_000, 1.0),
        ]);
        handler
            .handle(post(
                remote::WRITE_PATH,
                PROTOBUF_CONTENT_TYPE,
                snappy_write(&write),
            ))
            .await;

        let response = handler
            .handle(get(&format!(
                "/api/v1/query?query=up%7Bjob%3D%22app%22%7D&time={}",
                NOW as f64 / 1000.0
            )))
            .await;
        assert_eq!(response.status, 200, "{:?}", body_json(&response));
        let body = body_json(&response);
        assert_eq!(body["status"], "success");
        assert_eq!(body["data"]["resultType"], "vector");
        assert_eq!(body["data"]["result"][0]["value"][1], "1");

        let start = (NOW - 5_000) as f64 / 1000.0;
        let end = NOW as f64 / 1000.0;
        let response = handler
            .handle(get(&format!(
                "/api/v1/query_range?query=up%7Bjob%3D%22app%22%7D&start={start}&end={end}&step=1"
            )))
            .await;
        assert_eq!(response.status, 200, "{:?}", body_json(&response));
        let body = body_json(&response);
        assert_eq!(body["data"]["resultType"], "matrix");
        assert!(
            !body["data"]["result"][0]["values"]
                .as_array()
                .unwrap()
                .is_empty()
        );
    }

    /// T095: the listing endpoints and metadata return fixture sets.
    #[tokio::test]
    async fn t095_listing_endpoints_return_the_fixture_sets() {
        let handler = handler().await;
        let write = write_request(&[("up", "app", NOW - 1_000, 1.0)]);
        let response = handler
            .handle(post(
                remote::WRITE_PATH,
                PROTOBUF_CONTENT_TYPE,
                snappy_write(&write),
            ))
            .await;
        assert_eq!(response.status, 204, "{:?}", body_json(&response));

        let response = handler
            .handle(get(&format!(
                "/api/v1/series?match[]={{job=\"app\"}}&start={}&end={}",
                (NOW - 10_000) as f64 / 1000.0,
                NOW as f64 / 1000.0
            )))
            .await;
        assert_eq!(response.status, 200, "{:?}", body_json(&response));
        assert_eq!(
            body_json(&response)["data"][0]["__name__"],
            "up",
            "{:?}",
            body_json(&response)
        );

        let response = handler
            .handle(get(&format!(
                "/api/v1/labels?match[]={{job=\"app\"}}&start={}&end={}",
                (NOW - 10_000) as f64 / 1000.0,
                NOW as f64 / 1000.0
            )))
            .await;
        assert_eq!(response.status, 200, "{:?}", body_json(&response));
        let labels = body_json(&response);
        assert_eq!(labels["data"], json!(["__name__", "job"]));

        let response = handler
            .handle(get(&format!(
                "/api/v1/label/job/values?match[]={{job=\"app\"}}&start={}&end={}",
                (NOW - 10_000) as f64 / 1000.0,
                NOW as f64 / 1000.0
            )))
            .await;
        assert_eq!(response.status, 200, "{:?}", body_json(&response));
        assert_eq!(body_json(&response)["data"], json!(["app"]));

        // An unscoped listing is served by the declared default (`metrics`),
        // which holds no series in this fixture.
        let response = handler
            .handle(get(&format!(
                "/api/v1/labels?start={}&end={}",
                (NOW - 10_000) as f64 / 1000.0,
                NOW as f64 / 1000.0
            )))
            .await;
        assert_eq!(body_json(&response)["data"], json!([]));

        let response = handler.handle(get("/api/v1/metadata")).await;
        assert_eq!(body_json(&response)["data"]["up"][0]["type"], "gauge");
    }

    /// T096 kernel: no matching rule and no default is a named 404.
    #[tokio::test]
    async fn t096_no_route_refuses_and_stores_nothing() {
        let engines = EngineRegistry::new();
        engines.insert("metrics", engine("metrics").await);
        let table = RoutingTable::new(
            "metrics",
            vec![RoutingRule::new("app", "app_metrics", r#"{job="app"}"#).unwrap()],
            None,
        )
        .unwrap();
        let handler = PrometheusHandler::new("metrics", table, engines)
            .with_clock(Arc::new(FixedClock::new(NOW)));
        let write = write_request(&[("up", "node", NOW - 1_000, 1.0)]);
        let response = handler
            .handle(post(
                remote::WRITE_PATH,
                PROTOBUF_CONTENT_TYPE,
                snappy_write(&write),
            ))
            .await;
        assert_eq!(response.status, 404);
        let body = body_json(&response);
        assert_eq!(body["errorType"], "not_found");
        assert!(body["error"].as_str().unwrap().contains("route_not_found"));
        assert!(body["error"].as_str().unwrap().contains("metrics"));
    }

    /// T112: the container description reports the serving container and the
    /// effective rule set.
    #[tokio::test]
    async fn t112_the_description_reports_the_route() {
        let handler = handler().await;
        let description = handler
            .describe_container("app_metrics")
            .expect("described");
        assert_eq!(description.serving_container(), Some("app_metrics"));
        assert_eq!(description.routing_rules().len(), 3);
        assert!(description.routing_rules()[2].default);
        assert!(handler.describe_container("absent").is_none());
    }

    /// T097: an unsupported PromQL construct is a named refusal, identical on a
    /// retry, never a partial result.
    #[tokio::test]
    async fn t097_an_unsupported_construct_is_refused_identically_twice() {
        let handler = handler().await;
        let mut bodies = Vec::new();
        for _ in 0..2 {
            let response = handler
                .handle(get("/api/v1/query?query=up%20default%20other"))
                .await;
            assert_eq!(response.status, 400);
            bodies.push(response.body.clone());
        }
        assert_eq!(bodies[0], bodies[1]);
        let body: Value = serde_json::from_slice(&bodies[0]).unwrap();
        assert_eq!(body["status"], "error");
        assert!(body["data"].is_null());
        assert!(
            !body["data"]
                .as_object()
                .is_some_and(|data| data.contains_key("result"))
        );
    }

    /// T098: a Grafana-shaped probe sees the Prometheus envelope on success and
    /// an error body (never `200` + empty data) on refusal.
    #[tokio::test]
    async fn t098_grafana_shaped_probes_get_prometheus_envelopes() {
        let handler = handler().await;
        let ok = handler.handle(get("/api/v1/query?query=1")).await;
        assert_eq!(ok.status, 200, "{:?}", body_json(&ok));
        let body = body_json(&ok);
        assert_eq!(body["status"], "success");
        assert_eq!(body["data"]["resultType"], "scalar");

        let error = handler.handle(get("/api/v1/query?query=")).await;
        assert_ne!(error.status, 200);
        let body = body_json(&error);
        assert_eq!(body["status"], "error");
        assert!(body["data"].is_null());
        assert!(body["errorType"].is_string());
    }

    /// T102/T161: an admin call is served for a full grant and refused naming
    /// the missing right for a principal without it; an unknown path stays
    /// `not_found` with the path in the reason.
    #[tokio::test]
    async fn t102_admin_and_unknown_paths_are_named_refusals() {
        let handler = handler().await;
        let response = handler
            .handle(post(
                "/api/v1/admin/tsdb/delete_series",
                "application/x-www-form-urlencoded",
                b"match[]=up".to_vec(),
            ))
            .await;
        assert_eq!(response.status, 204, "{:?}", body_json(&response));

        let response = handler.handle(get("/nope")).await;
        assert_eq!(response.status, 404);
        assert!(
            body_json(&response)["error"]
                .as_str()
                .unwrap()
                .contains("/nope")
        );

        let denied = handler
            .with_admin_grants(Verb::READ | Verb::WRITE)
            .handle(post(
                "/api/v1/admin/tsdb/delete_series",
                "application/x-www-form-urlencoded",
                b"match[]=up".to_vec(),
            ))
            .await;
        assert_eq!(denied.status, 403);
        let body = body_json(&denied);
        assert_eq!(body["errorType"], "internal");
        let message = body["error"].as_str().unwrap();
        assert!(message.contains("admin_right_missing"));
        assert!(message.contains("delete_series"));
        assert!(message.contains("container_admin"));
    }

    /// T115 seed: a `2.0.0` header is refused before any body is decoded.
    #[tokio::test]
    async fn write_version_2_is_refused_before_decoding() {
        let handler = handler().await;
        let mut request = post(remote::WRITE_PATH, PROTOBUF_CONTENT_TYPE, vec![0xff]);
        request
            .headers
            .insert(REMOTE_WRITE_VERSION_HEADER.into(), "2.0.0".into());
        let response = handler.handle(request).await;
        assert_eq!(response.status, 400);
        assert!(
            body_json(&response)["error"]
                .as_str()
                .unwrap()
                .contains("unsupported_wire_version")
        );
    }

    /// The percentages and `+` of a real datasource query decode once.
    #[test]
    fn query_parameters_are_percent_decoded() {
        let pairs = decode_pairs("query=up%7Bjob%3D%22a%2Bb%22%7D&match%5B%5D=x").unwrap();
        assert_eq!(pairs[0].0, "query");
        assert_eq!(pairs[0].1, "up{job=\"a+b\"}");
        assert_eq!(pairs[1].0, "match[]");
        assert!(decode_pairs("x=%zz").is_err());
    }
}
