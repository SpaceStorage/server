//! Classify-gated WebDAV operations over the shared S3 object/bucket layer
//! (022 T017/T021/T024/T026; FR-004/FR-020–FR-027).
//!
//! There is exactly **one** object model: every object/bucket operation is
//! delegated to the S3 session through the `object_layer` facade
//! (`object_layer::s3_dispatch`, `put_object_with_meta`, `commit_staged_object`,
//! `stored_object_stat`, …), so bodies, ETag, size, `Content-Type`,
//! `Last-Modified`, and user metadata are identical to the S3 view by
//! construction (FR-020/FR-023; constitution Arch. Contracts; research R2).
//!
//! Path model (R4): the first path segment is the **container** in the
//! credential-bound namespace, `/` is the namespace root, the remainder is the
//! object **key**. No namespace prefix ever appears in a path (FR-021).

use std::sync::{Arc, RwLock};

use spacestorage_compat::{
    CompatError, DialectProfile, LimitServices, PrincipalHold, ProtocolId, record_must_not,
};
use spacestorage_handler_s3::object_layer::{self, ObjectMeta, S3Reply, SessionState as S3Session};
use spacestorage_query::capability::SharedVectorCapability;
use spacestorage_types::ContainerCatalog;

use crate::collections;
use crate::props::{self, PatchOp, Selector, Target};
use crate::router::{self, Depth, Route};
use crate::xml::{self, OutProp, OutResponse, PropName};

/// Default `collection-get` when a container has no stored option (FR-027).
const DEFAULT_COLLECTION_GET: &str = "method-not-allowed";

/// `COPY`/`MOVE` collection member walks resume through the catalog in pages
/// instead of materializing the full prefix (`FR-027`).
const COLLECTION_KEY_WALK_PAGE: usize = 256;

/// How the request body reached [`dispatch`].
pub enum WebDavBody<'a> {
    /// Fully buffered body (small requests, or any non-`PUT` method).
    Buffered(&'a [u8]),
    /// A body already streamed into the shared staged/chunked object path by
    /// the HTTP loop (`crate::stream::PutStream`). `staging` names the chunks.
    Staged {
        staging: &'a str,
        total: u64,
        chunks: u32,
    },
}

/// A parsed WebDAV request handed to [`dispatch`].
pub struct WebDavRequest<'a> {
    pub method: &'a str,
    pub target: &'a str,
    pub headers: &'a [(String, String)],
    pub body: WebDavBody<'a>,
}

impl WebDavRequest<'_> {
    pub(crate) fn header(&self, name: &str) -> Option<&str> {
        router::header(self.headers, name)
    }
}

/// A streaming `GET` body: a large object stored as fixed-window chunks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObjectStream {
    pub bucket: String,
    pub staging: String,
    pub chunk_count: u32,
    pub window: usize,
    pub total: u64,
}

/// One WebDAV reply: status/reason, headers, body (or a streaming plan), and a
/// stable named `code` for error/diagnostic replies.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct WebDavReply {
    pub status: u16,
    pub reason: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    /// Stable named code (`compat_must_not`, `not_found`, `not_implemented`, …).
    pub code: String,
    /// Present for a streaming (large-object) `GET`.
    pub stream: Option<ObjectStream>,
}

/// Reason phrase for the statuses this dialect emits.
pub fn reason_for(status: u16) -> &'static str {
    match status {
        200 => "OK",
        201 => "Created",
        204 => "No Content",
        207 => "Multi-Status",
        206 => "Partial Content",
        304 => "Not Modified",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        412 => "Precondition Failed",
        413 => "Payload Too Large",
        416 => "Range Not Satisfiable",
        423 => "Locked",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        507 => "Insufficient Storage",
        _ => "Status",
    }
}

impl WebDavReply {
    /// A body-less reply with the given status.
    pub fn empty(status: u16) -> Self {
        Self {
            status,
            reason: reason_for(status).into(),
            ..Default::default()
        }
    }

    /// A `text/plain` reply carrying a stable code + human message.
    pub fn text(status: u16, code: impl Into<String>, message: impl Into<String>) -> Self {
        let message = message.into();
        let mut reply = Self::empty(status);
        reply.code = code.into();
        reply
            .headers
            .push(("Content-Type".into(), "text/plain; charset=utf-8".into()));
        reply.body = message.into_bytes();
        reply
    }

    /// A byte-body reply with an explicit content type.
    pub fn bytes(status: u16, content_type: &str, body: Vec<u8>) -> Self {
        let mut reply = Self::empty(status);
        reply
            .headers
            .push(("Content-Type".into(), content_type.to_string()));
        reply.body = body;
        reply
    }

    /// A `207 Multi-Status` reply.
    pub fn multistatus(body: String) -> Self {
        let mut reply = Self::empty(207);
        reply.headers.push((
            "Content-Type".into(),
            xml::MULTISTATUS_CONTENT_TYPE.to_string(),
        ));
        reply.body = body.into_bytes();
        reply
    }

    /// Add a response header.
    pub fn header(mut self, name: &str, value: impl Into<String>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }

    pub fn is_success(&self) -> bool {
        (200..300).contains(&self.status)
    }
}

/// Per-connection WebDAV session over the credential-bound namespace.
pub struct SessionState {
    pub catalog: Arc<RwLock<ContainerCatalog>>,
    pub namespace: String,
    pub profile: DialectProfile,
    pub limit_services: LimitServices,
    pub principal_hold: Option<PrincipalHold>,
    pub tenancy: Option<Arc<spacestorage_tenancy::Tenancy>>,
    pub connection_quota: Option<spacestorage_tenancy::ConnectionQuotaHold>,
    pub principal: Option<String>,
    /// False for an unbound credential: refuse data ops (FR-006/FR-071).
    pub namespace_bound: bool,
    /// Closed-vocabulary grants from the `014` credential (`Verb::bits`).
    pub grants: u16,
    /// `protocols.webdav` knobs (realm + lock/propfind limits) (T015).
    pub protocol: crate::handler::WebDavProtocol,
    /// The one object model: object/bucket operations run through this S3
    /// session via the `object_layer` facade (T050; FR-020/FR-023).
    pub s3: S3Session,
    /// The shared typed-engine capability `REPORT` type ops dispatch through
    /// (022 T067). `None` = the vector seam is not wired → honest `501`.
    pub vector: Option<SharedVectorCapability>,
}

impl SessionState {
    /// A session bound to `namespace`; the delegated S3 session shares the
    /// catalog and uses `object_collection` containers (`MKCOL` default type).
    pub fn with_namespace(
        catalog: Arc<RwLock<ContainerCatalog>>,
        namespace: impl Into<String>,
    ) -> Self {
        let namespace = namespace.into();
        let mut s3 = S3Session::demo(Arc::clone(&catalog));
        s3.namespace = namespace.clone();
        s3.bucket_type_op = "ensure_object_collection".into();
        Self {
            catalog,
            namespace,
            profile: DialectProfile::HandlersComplete,
            limit_services: LimitServices::built_in(),
            principal_hold: None,
            tenancy: None,
            connection_quota: None,
            principal: None,
            namespace_bound: true,
            grants: spacestorage_authz::Verb::IMPLICIT_TENANT.bits(),
            protocol: crate::handler::WebDavProtocol::default(),
            s3,
            vector: None,
        }
    }

    pub fn demo(catalog: Arc<RwLock<ContainerCatalog>>) -> Self {
        Self::with_namespace(catalog, "demo")
    }

    /// Keep the delegated S3 session aligned with this session's routing state.
    pub(crate) fn sync_s3(&mut self) {
        self.s3.namespace = self.namespace.clone();
        self.s3.profile = self.profile;
        self.s3.limit_services = self.limit_services.clone();
        self.s3.tenancy = self.tenancy.clone();
        self.s3.principal = self.principal.clone();
        self.s3.namespace_bound = self.namespace_bound;
        self.s3.grants = self.grants;
    }

    /// Bind the authenticated `014` credential to this connection (T045/T046):
    /// set the credential-bound namespace, the closed-vocabulary grants, the
    /// principal, and the unbound flag, then mirror routing state into the
    /// delegated S3 session so the one object model enforces them too.
    pub(crate) fn bind_credential(
        &mut self,
        namespace: Option<String>,
        namespace_bound: bool,
        grants: u16,
        login: Option<String>,
    ) {
        if let Some(ns) = namespace {
            self.namespace = ns;
        }
        self.namespace_bound = namespace_bound;
        self.grants = grants;
        if login.is_some() {
            self.principal = login;
        }
        self.sync_s3();
    }

    pub(crate) fn bucket_exists(&self, container: &str) -> bool {
        self.catalog
            .read()
            .expect("catalog")
            .describe(&self.namespace, container)
            .is_ok()
    }
}

fn refuse(verb: &str, err: CompatError) -> WebDavReply {
    record_must_not(ProtocolId::WebDav.as_str(), verb);
    WebDavReply::text(403, err.code(), err.to_string())
}

/// Client routes must not touch hidden system containers (FR-025/FR-066).
fn refuse_client_hidden_container(container: &str) -> Option<WebDavReply> {
    if collections::is_hidden_container(container) {
        Some(WebDavReply::text(
            404,
            "not_found",
            format!("/{container}"),
        ))
    } else {
        None
    }
}

/// HTTP status for a named S3 error code.
fn status_for_s3(code: &str) -> u16 {
    match code {
        "NoSuchKey" | "NoSuchBucket" => 404,
        "AccessDenied" | "compat_must_not" => 403,
        "BucketNotEmpty" => 409,
        "BucketAlreadyOwnedByYou" => 405,
        "NotModified" => 304,
        "PreconditionFailed" => 412,
        "InvalidRange" => 416,
        "BadDigest" => 400,
        "InvalidBucketName" | "InvalidArgument" | "InvalidRequest" | "MalformedXML" => 400,
        "limit_exceeded" => 413,
        "QuorumUnsatisfiable" => 503,
        "RequestTimeout" => 504,
        "NotImplemented" => 501,
        _ => 500,
    }
}

/// The `X-SpaceStorage-Error` cause word for an S3 error code (`002` extension
/// codes on `504/503/501`; [contracts/errors.md]). WebDAV reuses the same header
/// so its applied status maps to the same cause as the `019` S3 path.
fn extension_error_word(code: &str) -> Option<&'static str> {
    match code {
        "RequestTimeout" => Some("timeout"),
        "QuorumUnsatisfiable" => Some("quorum_unsatisfiable"),
        "NotImplemented" => Some("not_supported"),
        _ => None,
    }
}

/// Map an S3 reply onto a WebDAV reply (status + headers + body).
fn map_s3(reply: S3Reply) -> WebDavReply {
    match reply {
        S3Reply::Error { code, message } => {
            let mut r = WebDavReply::text(status_for_s3(&code), code.clone(), message);
            if let Some(word) = extension_error_word(&code) {
                r.headers
                    .push(("X-SpaceStorage-Error".into(), word.to_string()));
            }
            r
        }
        S3Reply::Ok => WebDavReply::empty(200),
        S3Reply::NoContent => WebDavReply::empty(204),
        S3Reply::OkHeaders(headers) => {
            let mut r = WebDavReply::empty(200);
            r.headers = headers;
            r
        }
        S3Reply::Xml(xml) => WebDavReply::bytes(200, "application/xml", xml.into_bytes()),
        S3Reply::Body(obj) => {
            let mut r = WebDavReply::empty(obj.status);
            r.headers = obj.headers;
            r.body = obj.bytes;
            r
        }
        S3Reply::Head {
            content_length,
            mut headers,
        } => {
            if !headers
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("content-length"))
            {
                headers.push(("Content-Length".into(), content_length.to_string()));
            }
            let mut r = WebDavReply::empty(200);
            r.headers = headers;
            r
        }
        S3Reply::ChunkedObject { .. } => {
            WebDavReply::text(500, "internal_error", "unexpected chunked S3 reply")
        }
    }
}

/// Hidden control key holding a container's own dead properties (excluded from
/// every listing because it is `\0`-prefixed).
const CONTAINER_DEAD_KEY: &str = "\0dav";

/// Dead properties present in an object's `user_meta` (`dav:<ns>:<name>`).
fn dead_from_meta(meta: &ObjectMeta) -> Vec<(PropName, String)> {
    meta.user_meta
        .iter()
        .filter_map(|(k, v)| {
            props::parse_dead_prop_key(k).map(|(ns, name)| (PropName::new(ns, name), v.clone()))
        })
        .collect()
}

/// The container model machine name (`{urn:spacestorage}type`) when known.
fn container_type(session: &SessionState, container: &str) -> Option<String> {
    session.catalog.read().ok().and_then(|c| {
        c.describe(&session.namespace, container)
            .ok()
            .map(|c| c.model.machine_name().to_string())
    })
}

/// The dead properties of a collection (stored in the hidden `\0dav` control
/// object so they never appear in a listing).
fn container_dead(session: &mut SessionState, container: &str) -> Vec<(PropName, String)> {
    match object_layer::read_stored_object(&mut session.s3, container, CONTAINER_DEAD_KEY) {
        Some((meta, _)) => dead_from_meta(&meta),
        None => Vec::new(),
    }
}

async fn container_dead_async(session: &mut SessionState, container: &str) -> Vec<(PropName, String)> {
    match object_layer::read_stored_object_async(&mut session.s3, container, CONTAINER_DEAD_KEY)
        .await
    {
        Some((meta, _)) => dead_from_meta(&meta),
        None => Vec::new(),
    }
}

/// Build the `PROPFIND` target for a collection (`name` = container or a
/// synthesized prefix ending in `/`).
fn target_collection(session: &mut SessionState, container: &str, name: Option<&str>) -> Target {
    match name {
        None => {
            let href = format!("/{container}/");
            let lockdiscovery_xml = crate::locks::lockdiscovery_xml(session, &href);
            Target {
                href,
                is_collection: true,
                display_name: container.to_string(),
                etag: None,
                content_length: None,
                content_type: None,
                last_modified: None,
                container_type: container_type(session, container),
                dead: container_dead(session, container),
                lockdiscovery_xml,
            }
        }
        Some(prefix) => {
            let trimmed = prefix.trim_end_matches('/');
            let display = trimmed.rsplit('/').next().unwrap_or(trimmed).to_string();
            let href = format!("/{container}/{prefix}");
            let lockdiscovery_xml = crate::locks::lockdiscovery_xml(session, &href);
            Target {
                href,
                is_collection: true,
                display_name: display,
                etag: None,
                content_length: None,
                content_type: None,
                last_modified: None,
                container_type: None,
                dead: Vec::new(),
                lockdiscovery_xml,
            }
        }
    }
}

/// Build the `PROPFIND` target for an object key; `None` when the key is absent.
fn target_object(session: &mut SessionState, container: &str, key: &str) -> Option<Target> {
    let (etag, size, last_modified) =
        object_layer::stored_object_stat(&mut session.s3, container, key).ok()?;
    let (meta, _) = object_layer::read_stored_object(&mut session.s3, container, key)?;
    let display = key.rsplit('/').next().unwrap_or(key).to_string();
    let content_type = if meta.content_type.is_empty() {
        None
    } else {
        Some(meta.content_type.clone())
    };
    let href = format!("/{container}/{key}");
    let lockdiscovery_xml = crate::locks::lockdiscovery_xml(session, &href);
    Some(Target {
        href,
        is_collection: false,
        display_name: display,
        etag: Some(etag),
        content_length: Some(size),
        content_type,
        last_modified: Some(last_modified),
        container_type: None,
        dead: dead_from_meta(&meta),
        lockdiscovery_xml,
    })
}

async fn target_object_async(
    session: &mut SessionState,
    container: &str,
    key: &str,
) -> Option<Target> {
    let (etag, size, last_modified) = object_layer::stored_object_stat_async(
        &mut session.s3,
        container,
        key,
    )
    .await
    .ok()?;
    let (meta, _) = object_layer::read_stored_object_async(&mut session.s3, container, key).await?;
    let display = key.rsplit('/').next().unwrap_or(key).to_string();
    let content_type = if meta.content_type.is_empty() {
        None
    } else {
        Some(meta.content_type.clone())
    };
    let href = format!("/{container}/{key}");
    let lockdiscovery_xml = crate::locks::lockdiscovery_xml(session, &href);
    Some(Target {
        href,
        is_collection: false,
        display_name: display,
        etag: Some(etag),
        content_length: Some(size),
        content_type,
        last_modified: Some(last_modified),
        container_type: None,
        dead: dead_from_meta(&meta),
        lockdiscovery_xml,
    })
}

async fn target_collection_async(
    session: &mut SessionState,
    container: &str,
    name: Option<&str>,
) -> Target {
    match name {
        None => {
            let href = format!("/{container}/");
            let lockdiscovery_xml = crate::locks::lockdiscovery_xml(session, &href);
            Target {
                href,
                is_collection: true,
                display_name: container.to_string(),
                etag: None,
                content_length: None,
                content_type: None,
                last_modified: None,
                container_type: container_type(session, container),
                dead: container_dead_async(session, container).await,
                lockdiscovery_xml,
            }
        }
        Some(prefix) => {
            let trimmed = prefix.trim_end_matches('/');
            let display = trimmed.rsplit('/').next().unwrap_or(trimmed).to_string();
            let href = format!("/{container}/{prefix}");
            let lockdiscovery_xml = crate::locks::lockdiscovery_xml(session, &href);
            Target {
                href,
                is_collection: true,
                display_name: display,
                etag: None,
                content_length: None,
                content_type: None,
                last_modified: None,
                container_type: None,
                dead: Vec::new(),
                lockdiscovery_xml,
            }
        }
    }
}

/// Build a target for a listing member (`name` is a full key or `prefix/`).
fn target_member(
    session: &mut SessionState,
    container: &str,
    name: &str,
    is_collection: bool,
) -> Target {
    if is_collection {
        target_collection(session, container, Some(name))
    } else {
        target_object(session, container, name).unwrap_or_else(|| Target {
            href: format!("/{container}/{name}"),
            is_collection: false,
            display_name: name.rsplit('/').next().unwrap_or(name).to_string(),
            etag: None,
            content_length: None,
            content_type: None,
            last_modified: None,
            container_type: None,
            dead: Vec::new(),
            lockdiscovery_xml: String::new(),
        })
    }
}

/// The one classify gate, then routing. `MustNot` → a coded refusal before any
/// routing / IR (T017; FR-004; `015`).
pub fn dispatch(session: &mut SessionState, req: &WebDavRequest) -> WebDavReply {
    let method = req.method.to_ascii_uppercase();
    let verb = method.replace('-', "_");
    if let Err(err) = router::classify_gate(session.profile, &verb) {
        return refuse(&verb, err);
    }

    // Non-HTTP transports (a WebSocket `Upgrade`) are refused **before** any
    // routing, never silently served as a long-lived HTTP/1.1 connection
    // (US10 sc.5; capability table). Only HTTP/1.1 keep-alive and HTTP/2-over-TLS
    // (a separate TLS path) are supported.
    if req.header("upgrade").is_some() {
        return WebDavReply::text(
            501,
            "not_supported",
            "WebSocket / non-HTTP transport upgrade is not supported on this entrypoint",
        )
        .header("X-SpaceStorage-Error", "not_supported")
        .header("X-SpaceStorage-Capability", "websocket");
    }
    session.sync_s3();

    // An unbound credential never reached here in production (auth refuses it),
    // but refuse data access defensively (FR-006/FR-071).
    if !session.namespace_bound {
        return WebDavReply::text(
            401,
            "unbound_credential",
            "credential has no namespace binding",
        );
    }
    // Authorization after authentication (FR-072; US5 sc.7).
    if let Some(required) = required_grant(&method) {
        if !spacestorage_authz::Verb::from_bits(session.grants).contains(required) {
            return WebDavReply::text(403, "forbidden", "insufficient grants for this operation");
        }
    }

    let route = match Route::parse(req.target) {
        Ok(route) => route,
        Err(msg) => return WebDavReply::text(400, "invalid_path", msg),
    };
    if let Some(container) = route.container.as_deref() {
        if let Some(reply) = refuse_client_hidden_container(container) {
            return reply;
        }
    }

    match method.as_str() {
        "OPTIONS" => options_reply(),
        "GET" => get_resource(session, req, &route, false),
        "HEAD" => get_resource(session, req, &route, true),
        "PUT" => put_resource(session, req, &route),
        "DELETE" => delete_target(session, req, &route),
        "MKCOL" => make_collection(session, req, &route),
        "PROPFIND" => propfind(session, req, &route),
        "PROPPATCH" => proppatch(session, req, &route),
        "LOCK" => crate::locks::lock(session, req, &route),
        "UNLOCK" => crate::locks::unlock(session, req, &route),
        "COPY" => copy_move(session, req, &route, false),
        "MOVE" => copy_move(session, req, &route, true),
        // A SpaceStorage type op runs on the shared typed engine; any other
        // report is refused naming it (US9; FR-011). Never a silent 200 and
        // never `compat_must_not` (FR-004/FR-005).
        "REPORT" => crate::report::handle_report(session, req, &route),
        // Classified Must but not built in US1 (e.g. `SEARCH` is MustNot and is
        // caught by the gate above): an honest `501 not_supported` naming the
        // method, with the shared extension cause — never a silent 200 and never
        // `compat_must_not` (FR-004/FR-005; US10).
        other => WebDavReply::text(501, "not_supported", format!("{other} is not implemented"))
            .header("X-SpaceStorage-Error", "not_supported")
            .header("X-SpaceStorage-Capability", other),
    }
}

/// `030` T042/T122: async dispatch used by the WebDAV handler. Request-path
/// writes await the shared S3 commit path instead of the sync put.
pub async fn dispatch_async(session: &mut SessionState, req: &WebDavRequest<'_>) -> WebDavReply {
    let method = req.method.to_ascii_uppercase();
    let verb = method.replace('-', "_");
    if let Err(err) = router::classify_gate(session.profile, &verb) {
        return refuse(&verb, err);
    }
    if req.header("upgrade").is_some() {
        return WebDavReply::text(
            501,
            "not_supported",
            "WebSocket / non-HTTP transport upgrade is not supported on this entrypoint",
        )
        .header("X-SpaceStorage-Error", "not_supported")
        .header("X-SpaceStorage-Capability", "websocket");
    }
    session.sync_s3();
    if !session.namespace_bound {
        return WebDavReply::text(
            401,
            "unbound_credential",
            "credential has no namespace binding",
        );
    }
    if let Some(required) = required_grant(&method) {
        if !spacestorage_authz::Verb::from_bits(session.grants).contains(required) {
            return WebDavReply::text(403, "forbidden", "insufficient grants for this operation");
        }
    }

    let route = match Route::parse(req.target) {
        Ok(route) => route,
        Err(msg) => return WebDavReply::text(400, "invalid_path", msg),
    };
    if let Some(container) = route.container.as_deref() {
        if let Some(reply) = refuse_client_hidden_container(container) {
            return reply;
        }
    }

    match method.as_str() {
        "PUT" if route.key.is_some() => {
            if let Some(container) = route.container.as_deref() {
                if let Err(reply) = ensure_container_async(session, container).await {
                    return reply;
                }
            }
            put_resource_async(session, req, &route).await
        }
        "PROPPATCH" => {
            if let Some(container) = route.container.as_deref() {
                if let Err(reply) = ensure_container_async(session, container).await {
                    return reply;
                }
            }
            proppatch_async(session, req, &route).await
        }
        "COPY" => {
            if let Some(container) = route.container.as_deref() {
                if let Err(reply) = ensure_container_async(session, container).await {
                    return reply;
                }
            }
            copy_move_async(session, req, &route, false).await
        }
        "MOVE" => {
            if let Some(container) = route.container.as_deref() {
                if let Err(reply) = ensure_container_async(session, container).await {
                    return reply;
                }
            }
            copy_move_async(session, req, &route, true).await
        }
        "LOCK" | "UNLOCK" => {
            let locks_container = session.protocol.locks_container.clone();
            if let Err(reply) = ensure_container_async(session, &locks_container).await {
                return reply;
            }
            if let Some(container) = route.container.as_deref() {
                if let Err(reply) = ensure_container_async(session, container).await {
                    return reply;
                }
            }
            if method == "LOCK" {
                crate::locks::lock_async(session, req, &route).await
            } else {
                crate::locks::unlock_async(session, req, &route).await
            }
        }
        "MKCOL" if route.is_collection() && !route.is_root() => {
            make_collection_async(session, req, &route).await
        }
        "MKCOL" => {
            if let Some(container) = route.container.as_deref() {
                if let Err(reply) = ensure_container_async(session, container).await {
                    return reply;
                }
            }
            make_collection_marker_async(session, req, &route).await
        }
        "DELETE" => delete_target_async(session, req, &route).await,
        "GET" => get_resource_async(session, req, &route, false).await,
        "HEAD" => get_resource_async(session, req, &route, true).await,
        "PROPFIND" => propfind_async(session, req, &route).await,
        _ => dispatch(session, req),
    }
}

async fn make_collection_marker_async(
    session: &mut SessionState,
    req: &WebDavRequest<'_>,
    route: &Route,
) -> WebDavReply {
    if route.is_root() {
        return WebDavReply::text(405, "method_not_allowed", "MKCOL / is not allowed");
    }
    let container = route.container.clone().unwrap();
    let opts = router::option_pairs(req.headers);
    for (name, value) in &opts {
        if name.eq_ignore_ascii_case("collection-get")
            && !(value.eq_ignore_ascii_case("listing")
                || value.eq_ignore_ascii_case("method-not-allowed"))
        {
            return WebDavReply::text(
                400,
                "invalid_option",
                format!("unsupported collection-get value: {value}"),
            );
        }
    }
    let Some(key) = route.key.clone() else {
        return make_collection_async(session, req, route).await;
    };
    let marker = collections::marker_key(&key);
    match object_layer::put_object_with_meta_async(
        &mut session.s3,
        &container,
        &marker,
        Vec::new(),
        ObjectMeta::default(),
    )
    .await
    {
        S3Reply::OkHeaders(_) => WebDavReply::empty(201),
        other => map_s3(other),
    }
}

async fn delete_target_async(
    session: &mut SessionState,
    req: &WebDavRequest<'_>,
    route: &Route,
) -> WebDavReply {
    if route.is_root() {
        return WebDavReply::text(405, "method_not_allowed", "DELETE / is not supported");
    }
    let container = route.container.clone().unwrap();
    if !session.bucket_exists(&container) {
        return WebDavReply::text(404, "not_found", format!("/{container}"));
    }
    if let Some(refusal) = crate::locks::guard_write_async(session, req, route).await {
        return refusal;
    }

    if route.is_collection() {
        let empty = match object_layer::list_keys_page_async(&session.s3, &container, "", None, 1)
            .await
        {
            Ok((page, _)) => page.is_empty(),
            Err(e) => return map_s3(e),
        };
        if empty {
            return match object_layer::s3_dispatch_async(
                &mut session.s3,
                "DELETEBUCKET",
                &[container.as_str()],
            )
            .await
            {
                S3Reply::NoContent | S3Reply::Ok => WebDavReply::empty(204),
                other => map_s3(other),
            };
        }
        let depth_infinity = req
            .header("depth")
            .map(|v| v.trim().eq_ignore_ascii_case("infinity"))
            .unwrap_or(false);
        if !depth_infinity {
            return WebDavReply::text(
                409,
                "conflict",
                "collection is not empty; Depth: infinity required",
            );
        }
        loop {
            let (page, _) = match object_layer::list_keys_page_async(
                &session.s3,
                &container,
                "",
                None,
                PROPFIND_PAGE,
            )
            .await
            {
                Ok(page) => page,
                Err(e) => return map_s3(e),
            };
            if page.is_empty() {
                break;
            }
            for key in &page {
                match object_layer::s3_dispatch_async(
                    &mut session.s3,
                    "DELETEOBJECT",
                    &[container.as_str(), key],
                )
                .await
                {
                    S3Reply::NoContent | S3Reply::Ok => {}
                    other => return map_s3(other),
                }
            }
        }
        return match object_layer::s3_dispatch_async(
            &mut session.s3,
            "DELETEBUCKET",
            &[container.as_str()],
        )
        .await
        {
            S3Reply::NoContent | S3Reply::Ok => WebDavReply::empty(204),
            other => map_s3(other),
        };
    }

    let key = route.key.clone().unwrap();
    match object_layer::object_key_exists_async(&mut session.s3, &container, &key).await {
        Ok(true) => {}
        Ok(false) => return WebDavReply::text(404, "not_found", format!("/{container}/{key}")),
        Err(e) => return map_s3(e),
    }
    match object_layer::s3_dispatch_async(&mut session.s3, "DELETEOBJECT", &[&container, &key]).await
    {
        S3Reply::NoContent | S3Reply::Ok => WebDavReply::empty(204),
        other => map_s3(other),
    }
}

/// Ensure `container` exists, awaiting committed creation when a commit service
/// is wired to the shared S3 session.
pub async fn ensure_container_async(
    session: &mut SessionState,
    container: &str,
) -> Result<(), WebDavReply> {
    session.sync_s3();
    session
        .s3
        .ensure_bucket_if_missing(container, None)
        .await
        .map_err(map_s3)
}

async fn make_collection_async(
    session: &mut SessionState,
    req: &WebDavRequest<'_>,
    route: &Route,
) -> WebDavReply {
    let container = route.container.clone().unwrap();
    let opts = router::option_pairs(req.headers);
    for (name, value) in &opts {
        if name.eq_ignore_ascii_case("collection-get")
            && !(value.eq_ignore_ascii_case("listing")
                || value.eq_ignore_ascii_case("method-not-allowed"))
        {
            return WebDavReply::text(
                400,
                "invalid_option",
                format!("unsupported collection-get value: {value}"),
            );
        }
    }
    if session.bucket_exists(&container) {
        return WebDavReply::text(
            405,
            "method_not_allowed",
            format!("/{container} already exists"),
        );
    }
    let extended = match props::parse_extended_mkcol(body_bytes(req)) {
        Ok(e) => e,
        Err(msg) => return WebDavReply::text(400, "malformed_xml", msg),
    };
    session.sync_s3();
    session.s3.requested_type = extended
        .as_ref()
        .and_then(|e| e.type_name.clone())
        .or_else(|| req.header("x-spacestorage-type").map(str::to_string));
    session.s3.requested_opts = opts;
    let reply = match session.s3.create_bucket_async(&container).await {
        S3Reply::Ok => WebDavReply::empty(201),
        other => return map_s3(other),
    };
    if let Some(ext) = &extended {
        if !ext.dead.is_empty() {
            let mut meta = ObjectMeta::default();
            for (name, value) in &ext.dead {
                meta.user_meta
                    .push((props::dead_prop_key(&name.ns, &name.name), value.clone()));
            }
            match object_layer::put_object_with_meta_async(
                &mut session.s3,
                &container,
                CONTAINER_DEAD_KEY,
                Vec::new(),
                meta,
            )
            .await
            {
                S3Reply::Ok | S3Reply::OkHeaders(_) => {}
                other => return map_s3(other),
            }
        }
    }
    reply
}

/// The `014` verb a method requires (`None` = no grant check; `OPTIONS` is
/// capability advertisement only) (contracts/auth.md §Authorization).
fn required_grant(method: &str) -> Option<spacestorage_authz::Verb> {
    use spacestorage_authz::Verb;
    match method {
        "GET" | "HEAD" | "PROPFIND" => Some(Verb::READ),
        "PUT" | "PROPPATCH" | "LOCK" | "UNLOCK" | "COPY" | "MOVE" | "REPORT" => Some(Verb::WRITE),
        "MKCOL" => Some(Verb::CREATE),
        "DELETE" => Some(Verb::DROP),
        _ => None,
    }
}

fn options_reply() -> WebDavReply {
    WebDavReply::empty(200)
        .header("DAV", "1, 2")
        .header("Allow", router::ALLOW_METHODS)
        .header("MS-Author-Via", "DAV")
        .header("Content-Length", "0")
}

async fn get_resource_async(
    session: &mut SessionState,
    req: &WebDavRequest<'_>,
    route: &Route,
    head: bool,
) -> WebDavReply {
    if route.is_root() {
        return WebDavReply::text(405, "method_not_allowed", "GET/HEAD / is not supported");
    }
    let container = route.container.clone().unwrap();
    if !session.bucket_exists(&container) {
        return WebDavReply::text(404, "not_found", format!("/{container}"));
    }
    if route.is_collection() {
        return collection_get_async(session, &container, head).await;
    }
    let key = route.key.clone().unwrap();
    let verb = if head { "HEADOBJECT" } else { "GETOBJECT" };
    let reply =
        object_layer::s3_dispatch_async(&mut session.s3, verb, &[&container, &key]).await;
    let reply = object_layer::apply_get_modifiers(
        reply,
        req.headers,
        &std::collections::HashMap::new(),
        head,
    );
    match reply {
        S3Reply::Body(obj) => {
            let mut r = WebDavReply::empty(obj.status);
            r.headers = obj.headers;
            r.body = obj.bytes;
            r
        }
        S3Reply::Head {
            content_length,
            mut headers,
        } => {
            if !headers
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("content-length"))
            {
                headers.push(("Content-Length".into(), content_length.to_string()));
            }
            let mut r = WebDavReply::empty(200);
            r.headers = headers;
            r
        }
        S3Reply::ChunkedObject {
            bucket,
            staging,
            total,
            chunk_count,
            window,
            headers,
            ..
        } => {
            let mut r = WebDavReply::empty(200);
            r.headers = headers;
            r.headers.push(("Content-Length".into(), total.to_string()));
            r.stream = Some(ObjectStream {
                bucket,
                staging,
                chunk_count,
                window,
                total,
            });
            r
        }
        other => map_s3(other),
    }
}

fn get_resource(
    session: &mut SessionState,
    req: &WebDavRequest,
    route: &Route,
    head: bool,
) -> WebDavReply {
    if route.is_root() {
        return WebDavReply::text(405, "method_not_allowed", "GET/HEAD / is not supported");
    }
    let container = route.container.clone().unwrap();
    if !session.bucket_exists(&container) {
        return WebDavReply::text(404, "not_found", format!("/{container}"));
    }
    if route.is_collection() {
        return collection_get(session, &container, head);
    }
    let key = route.key.clone().unwrap();
    let verb = if head { "HEADOBJECT" } else { "GETOBJECT" };
    let reply = object_layer::s3_dispatch(&mut session.s3, verb, &[&container, &key]);
    // Range + conditional preconditions reuse the *same* S3 GET/HEAD modifier
    // path, so `206`/`304`/`412`/`416` map to the same cause as the `019` S3 path
    // (FR-061/FR-064; T052; no WebDAV-private error channel).
    let reply = object_layer::apply_get_modifiers(
        reply,
        req.headers,
        &std::collections::HashMap::new(),
        head,
    );
    match reply {
        S3Reply::Body(obj) => {
            let mut r = WebDavReply::empty(obj.status);
            r.headers = obj.headers;
            r.body = obj.bytes;
            r
        }
        S3Reply::Head {
            content_length,
            mut headers,
        } => {
            if !headers
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("content-length"))
            {
                headers.push(("Content-Length".into(), content_length.to_string()));
            }
            let mut r = WebDavReply::empty(200);
            r.headers = headers;
            r
        }
        S3Reply::ChunkedObject {
            bucket,
            staging,
            total,
            chunk_count,
            window,
            headers,
            ..
        } => {
            let mut r = WebDavReply::empty(200);
            r.headers = headers;
            r.headers.push(("Content-Length".into(), total.to_string()));
            r.stream = Some(ObjectStream {
                bucket,
                staging,
                chunk_count,
                window,
                total,
            });
            r
        }
        other => map_s3(other),
    }
}

/// `GET`/`HEAD` on a collection: honours the per-container `collection-get`
/// option (default `method-not-allowed` → `405`) (T026; FR-027; US1 sc.8).
fn collection_get(session: &mut SessionState, container: &str, head: bool) -> WebDavReply {
    let opts = object_layer::read_bucket_opts(&mut session.s3, container);
    let value = opts
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("collection-get"))
        .map(|(_, v)| v.as_str())
        .unwrap_or(DEFAULT_COLLECTION_GET);
    if !value.eq_ignore_ascii_case("listing") {
        return WebDavReply::text(
            405,
            "method_not_allowed",
            "collection GET disabled (collection-get=method-not-allowed)",
        );
    }

    let cap = session.protocol.propfind_cap as usize;
    let members = match collect_propfind_members(session, container, "", Depth::One, cap) {
        Ok(Ok(members)) => members,
        Ok(Err(())) => return finite_depth_refusal(),
        Err(e) => return map_s3(e),
    };
    let mut responses =
        vec![target_collection(session, container, None).response(&Selector::AllProp)];
    for (name, is_collection) in members {
        responses.push(
            target_member(session, container, &name, is_collection).response(&Selector::AllProp),
        );
    }
    let body = xml::render_multistatus(&responses);
    let mut reply = WebDavReply::empty(200);
    reply
        .headers
        .push(("Content-Type".into(), xml::MULTISTATUS_CONTENT_TYPE.into()));
    reply
        .headers
        .push(("Content-Length".into(), body.len().to_string()));
    if !head {
        reply.body = body.into_bytes();
    }
    reply
}

async fn collection_get_async(
    session: &mut SessionState,
    container: &str,
    head: bool,
) -> WebDavReply {
    let opts = object_layer::read_bucket_opts(&mut session.s3, container);
    let value = opts
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("collection-get"))
        .map(|(_, v)| v.as_str())
        .unwrap_or(DEFAULT_COLLECTION_GET);
    if !value.eq_ignore_ascii_case("listing") {
        return WebDavReply::text(
            405,
            "method_not_allowed",
            "collection GET disabled (collection-get=method-not-allowed)",
        );
    }
    let cap = session.protocol.propfind_cap as usize;
    let members = match collect_propfind_members_async(session, container, "", Depth::One, cap).await
    {
        Ok(Ok(members)) => members,
        Ok(Err(())) => return finite_depth_refusal(),
        Err(e) => return map_s3(e),
    };
    let mut responses =
        vec![target_collection_async(session, container, None).await.response(&Selector::AllProp)];
    for (name, is_collection) in members {
        responses.push(
            target_member(session, container, &name, is_collection).response(&Selector::AllProp),
        );
    }
    let body = xml::render_multistatus(&responses);
    let mut reply = WebDavReply::empty(200);
    reply
        .headers
        .push(("Content-Type".into(), xml::MULTISTATUS_CONTENT_TYPE.into()));
    reply
        .headers
        .push(("Content-Length".into(), body.len().to_string()));
    if !head {
        reply.body = body.into_bytes();
    }
    reply
}

async fn put_resource_async(
    session: &mut SessionState,
    req: &WebDavRequest<'_>,
    route: &Route,
) -> WebDavReply {
    if route.is_root() || route.is_collection() {
        return WebDavReply::text(405, "method_not_allowed", "PUT requires a resource path");
    }
    // A locked target requires the matching `If:` token (FR-041).
    if let Some(refusal) = crate::locks::guard_write_async(session, req, route).await {
        return refusal;
    }
    let container = route.container.clone().unwrap();
    let key = route.key.clone().unwrap();
    let limits = session.limit_services.limits();
    if let Err(e) = limits.check_key(key.len() as u64) {
        return WebDavReply::text(413, "limit_exceeded", e.to_string());
    }
    let mut meta = ObjectMeta::default();
    if let Some(ct) = req.header("content-type") {
        meta.content_type = ct.to_string();
    }
    let existed = session.s3.local_object_key_present(&container, &key);

    let reply = match &req.body {
        WebDavBody::Buffered(bytes) => {
            if let Err(e) = limits.check_value(bytes.len() as u64) {
                return WebDavReply::text(413, "limit_exceeded", e.to_string());
            }
            // `Content-MD5` / `x-amz-checksum-*` are validated before publish so
            // a mismatched body is never stored (FR-064; T052).
            if let Err(e) = object_layer::check_headers(req.headers, bytes) {
                return map_s3(e);
            }
            object_layer::put_object_with_meta_async(
                &mut session.s3,
                &container,
                &key,
                bytes.to_vec(),
                meta,
            )
            .await
        }
        WebDavBody::Staged {
            staging,
            total,
            chunks,
        } => {
            object_layer::commit_staged_object_async(
                &mut session.s3,
                &container,
                &key,
                meta,
                staging,
                *total,
                object_layer::CHUNK_WINDOW,
                *chunks,
            )
            .await
        }
    };

    match reply {
        S3Reply::OkHeaders(headers) => {
            let mut r = WebDavReply::empty(if existed { 204 } else { 201 });
            r.headers = headers;
            r
        }
        other => map_s3(other),
    }
}

fn put_resource(session: &mut SessionState, req: &WebDavRequest, route: &Route) -> WebDavReply {
    if route.is_root() || route.is_collection() {
        return WebDavReply::text(405, "method_not_allowed", "PUT requires a resource path");
    }
    // A locked target requires the matching `If:` token (FR-041).
    if let Some(refusal) = crate::locks::guard_write(session, req, route) {
        return refusal;
    }
    let container = route.container.clone().unwrap();
    let key = route.key.clone().unwrap();
    let limits = session.limit_services.limits();
    if let Err(e) = limits.check_key(key.len() as u64) {
        return WebDavReply::text(413, "limit_exceeded", e.to_string());
    }
    let mut meta = ObjectMeta::default();
    if let Some(ct) = req.header("content-type") {
        meta.content_type = ct.to_string();
    }
    let existed = session.s3.local_object_key_present(&container, &key);

    let reply = match &req.body {
        WebDavBody::Buffered(bytes) => {
            if let Err(e) = limits.check_value(bytes.len() as u64) {
                return WebDavReply::text(413, "limit_exceeded", e.to_string());
            }
            if let Err(e) = object_layer::check_headers(req.headers, bytes) {
                return map_s3(e);
            }
            object_layer::put_object_with_meta(
                &mut session.s3,
                &container,
                &key,
                bytes.to_vec(),
                meta,
            )
        }
        WebDavBody::Staged {
            staging,
            total,
            chunks,
        } => object_layer::commit_staged_object(
            &mut session.s3,
            &container,
            &key,
            meta,
            staging,
            *total,
            object_layer::CHUNK_WINDOW,
            *chunks,
        ),
    };

    match reply {
        S3Reply::OkHeaders(headers) => {
            let mut r = WebDavReply::empty(if existed { 204 } else { 201 });
            r.headers = headers;
            r
        }
        other => map_s3(other),
    }
}

fn delete_target(session: &mut SessionState, req: &WebDavRequest, route: &Route) -> WebDavReply {
    if route.is_root() {
        return WebDavReply::text(405, "method_not_allowed", "DELETE / is not supported");
    }
    let container = route.container.clone().unwrap();
    if !session.bucket_exists(&container) {
        return WebDavReply::text(404, "not_found", format!("/{container}"));
    }
    // A locked target requires the matching `If:` token (FR-041).
    if let Some(refusal) = crate::locks::guard_write(session, req, route) {
        return refusal;
    }

    if route.is_collection() {
        let empty = match object_layer::list_keys_page(&session.s3, &container, "", None, 1) {
            Ok((page, _)) => page.is_empty(),
            Err(e) => return map_s3(e),
        };
        if empty {
            return match object_layer::s3_dispatch(
                &mut session.s3,
                "DELETEBUCKET",
                &[container.as_str()],
            ) {
                S3Reply::NoContent | S3Reply::Ok => WebDavReply::empty(204),
                other => map_s3(other),
            };
        }
        let depth_infinity = req
            .header("depth")
            .map(|v| v.trim().eq_ignore_ascii_case("infinity"))
            .unwrap_or(false);
        if !depth_infinity {
            return WebDavReply::text(
                409,
                "conflict",
                "collection is not empty; Depth: infinity required",
            );
        }
        loop {
            let (page, _) = match object_layer::list_keys_page(
                &session.s3,
                &container,
                "",
                None,
                PROPFIND_PAGE,
            ) {
                Ok(page) => page,
                Err(e) => return map_s3(e),
            };
            if page.is_empty() {
                break;
            }
            for key in &page {
                match object_layer::s3_dispatch(
                    &mut session.s3,
                    "DELETEOBJECT",
                    &[container.as_str(), key],
                ) {
                    S3Reply::NoContent | S3Reply::Ok => {}
                    other => return map_s3(other),
                }
            }
        }
        return match object_layer::s3_dispatch(
            &mut session.s3,
            "DELETEBUCKET",
            &[container.as_str()],
        ) {
            S3Reply::NoContent | S3Reply::Ok => WebDavReply::empty(204),
            other => map_s3(other),
        };
    }

    let key = route.key.clone().unwrap();
    match object_layer::object_key_exists(&mut session.s3, &container, &key) {
        Ok(true) => {}
        Ok(false) => return WebDavReply::text(404, "not_found", format!("/{container}/{key}")),
        Err(e) => return map_s3(e),
    }
    match object_layer::s3_dispatch(&mut session.s3, "DELETEOBJECT", &[&container, &key]) {
        S3Reply::NoContent | S3Reply::Ok => WebDavReply::empty(204),
        other => map_s3(other),
    }
}

fn make_collection(session: &mut SessionState, req: &WebDavRequest, route: &Route) -> WebDavReply {
    if route.is_root() {
        return WebDavReply::text(405, "method_not_allowed", "MKCOL / is not allowed");
    }
    let container = route.container.clone().unwrap();

    // Validate the collection-get option BEFORE any creation so a bad value
    // leaves no partial container (FR-027; US1 sc.8; quickstart §4).
    let opts = router::option_pairs(req.headers);
    for (name, value) in &opts {
        if name.eq_ignore_ascii_case("collection-get")
            && !(value.eq_ignore_ascii_case("listing")
                || value.eq_ignore_ascii_case("method-not-allowed"))
        {
            return WebDavReply::text(
                400,
                "invalid_option",
                format!("unsupported collection-get value: {value}"),
            );
        }
    }

    if route.is_collection() {
        if session.bucket_exists(&container) {
            return WebDavReply::text(
                405,
                "method_not_allowed",
                format!("/{container} already exists"),
            );
        }
        // Extended MKCOL (RFC 5689): a `DAV:mkcol` body may carry an explicit
        // `{urn:spacestorage}type` and dead properties. A non-empty body that is
        // malformed, or that is not an extended-MKCOL document, is refused
        // **before** any creation so nothing partial is left (US9 sc.4/Edge
        // Cases; T068).
        let extended = match props::parse_extended_mkcol(body_bytes(req)) {
            Ok(e) => e,
            Err(msg) => return WebDavReply::text(400, "malformed_xml", msg),
        };
        // The body `<S:type>` overrides the `X-SpaceStorage-Type` header; either
        // names the exact model the container is created as.
        session.s3.requested_type = extended
            .as_ref()
            .and_then(|e| e.type_name.clone())
            .or_else(|| req.header("x-spacestorage-type").map(str::to_string));
        session.s3.requested_opts = opts;
        let reply =
            match object_layer::s3_dispatch(&mut session.s3, "CREATEBUCKET", &[container.as_str()])
            {
                S3Reply::Ok => WebDavReply::empty(201),
                other => return map_s3(other),
            };
        // Dead properties named in the extended body are stored in the hidden
        // `\0dav` control object so they never appear in a listing (FR-025/032).
        if let Some(ext) = &extended {
            if !ext.dead.is_empty() {
                let mut meta = ObjectMeta::default();
                for (name, value) in &ext.dead {
                    meta.user_meta
                        .push((props::dead_prop_key(&name.ns, &name.name), value.clone()));
                }
                match object_layer::put_object_with_meta(
                    &mut session.s3,
                    &container,
                    CONTAINER_DEAD_KEY,
                    Vec::new(),
                    meta,
                ) {
                    S3Reply::Ok | S3Reply::OkHeaders(_) => {}
                    other => return map_s3(other),
                }
            }
        }
        return reply;
    }

    // In-container MKCOL persists a zero-length marker object `<key>/` so an
    // empty folder lists (FR-022; US1 sc.5).
    let key = route.key.clone().unwrap();
    let marker = collections::marker_key(&key);
    match object_layer::put_object_with_meta(
        &mut session.s3,
        &container,
        &marker,
        Vec::new(),
        ObjectMeta::default(),
    ) {
        S3Reply::OkHeaders(_) => WebDavReply::empty(201),
        other => map_s3(other),
    }
}

/// The buffered request body (`PROPFIND`/`PROPPATCH` bodies are always small).
pub(crate) fn body_bytes<'a>(req: &'a WebDavRequest) -> &'a [u8] {
    match &req.body {
        WebDavBody::Buffered(b) => b,
        WebDavBody::Staged { .. } => &[],
    }
}

/// The `403` body for `Depth: infinity` over the cap: `<D:propfind-finite-depth/>`
/// with **no partial tree** (FR-030; SC-008).
fn finite_depth_refusal() -> WebDavReply {
    WebDavReply::bytes(
        403,
        "application/xml; charset=utf-8",
        xml::propfind_finite_depth_error().into_bytes(),
    )
}

const PROPFIND_PAGE: usize = 256;

/// Walk catalog pages and keep only the members `PROPFIND` will emit.
/// Stops once `cap + 1` members exist so a large bucket is never fully
/// materialized (`031` FR-027).
fn collect_propfind_members(
    session: &SessionState,
    container: &str,
    prefix: &str,
    depth: Depth,
    cap: usize,
) -> Result<Result<Vec<(String, bool)>, ()>, S3Reply> {
    let mut members: Vec<(String, bool)> = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    let mut after: Option<String> = None;
    loop {
        let (page, next) = object_layer::list_keys_page(
            &session.s3,
            container,
            prefix,
            after.as_deref(),
            PROPFIND_PAGE,
        )?;
        if page.is_empty() {
            break;
        }
        for (name, is_collection) in collections::members(&page, prefix, depth) {
            if seen.insert(name.clone()) {
                members.push((name, is_collection));
                if members.len() > cap {
                    return Ok(Err(()));
                }
            }
        }
        match next {
            Some(cursor) => after = Some(cursor),
            None => break,
        }
    }
    members.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(Ok(members))
}

async fn collect_propfind_members_async(
    session: &SessionState,
    container: &str,
    prefix: &str,
    depth: Depth,
    cap: usize,
) -> Result<Result<Vec<(String, bool)>, ()>, S3Reply> {
    let mut members: Vec<(String, bool)> = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    let mut after: Option<String> = None;
    loop {
        let (page, next) = object_layer::list_keys_page_async(
            &session.s3,
            container,
            prefix,
            after.as_deref(),
            PROPFIND_PAGE,
        )
        .await?;
        if page.is_empty() {
            break;
        }
        for (name, is_collection) in collections::members(&page, prefix, depth) {
            if seen.insert(name.clone()) {
                members.push((name, is_collection));
                if members.len() > cap {
                    return Ok(Err(()));
                }
            }
        }
        match next {
            Some(cursor) => after = Some(cursor),
            None => break,
        }
    }
    members.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(Ok(members))
}

fn propfind(session: &mut SessionState, req: &WebDavRequest, route: &Route) -> WebDavReply {
    let depth = Depth::parse(req.header("depth"));
    let cap = session.protocol.propfind_cap as usize;
    let selector = match props::parse_selector(body_bytes(req)) {
        Ok(s) => s,
        Err(e) => return WebDavReply::text(400, "malformed_xml", e),
    };
    let mut targets: Vec<Target> = Vec::new();

    if route.is_root() {
        targets.push(Target {
            href: "/".into(),
            is_collection: true,
            display_name: String::new(),
            etag: None,
            content_length: None,
            content_type: None,
            last_modified: None,
            container_type: None,
            dead: Vec::new(),
            lockdiscovery_xml: String::new(),
        });
        if depth != Depth::Zero {
            let mut containers: Vec<String> = Vec::new();
            {
                let catalog = session.catalog.read().expect("catalog");
                for entry in catalog.list() {
                    if entry.namespace.as_str() != session.namespace {
                        continue;
                    }
                    let name = entry.name.as_str();
                    if collections::is_hidden_container(name) {
                        continue;
                    }
                    containers.push(name.to_string());
                }
            }
            containers.sort();
            containers.dedup();
            for name in containers {
                targets.push(target_collection(session, &name, None));
            }
        }
    } else {
        let container = route.container.clone().unwrap();
        if !session.bucket_exists(&container) {
            return WebDavReply::text(404, "not_found", format!("/{container}"));
        }
        match route.key.clone() {
            None => {
                targets.push(target_collection(session, &container, None));
                if depth != Depth::Zero {
                    match collect_propfind_members(session, &container, "", depth, cap) {
                        Ok(Ok(members)) => {
                            for (name, is_collection) in members {
                                targets.push(target_member(
                                    session,
                                    &container,
                                    &name,
                                    is_collection,
                                ));
                            }
                        }
                        Ok(Err(())) => return finite_depth_refusal(),
                        Err(e) => return map_s3(e),
                    }
                }
            }
            Some(key) => {
                let object_exists =
                    object_layer::object_key_exists(&mut session.s3, &container, &key).unwrap_or(false);
                let prefix = format!("{key}/");
                let children = match collect_propfind_members(
                    session, &container, &prefix, depth, cap,
                ) {
                    Ok(Ok(members)) => members,
                    Ok(Err(())) => return finite_depth_refusal(),
                    Err(_) => Vec::new(),
                };
                if object_exists {
                    match target_object(session, &container, &key) {
                        Some(t) => targets.push(t),
                        None => {
                            return WebDavReply::text(
                                404,
                                "not_found",
                                format!("/{container}/{key}"),
                            );
                        }
                    }
                } else if !children.is_empty()
                    || object_layer::list_keys_page(
                        &session.s3,
                        &container,
                        &prefix,
                        None,
                        1,
                    )
                    .map(|(page, _)| !page.is_empty())
                    .unwrap_or(false)
                {
                    targets.push(target_collection(
                        session,
                        &container,
                        Some(&format!("{key}/")),
                    ));
                    if depth != Depth::Zero {
                        for (name, is_collection) in children {
                            targets.push(target_member(session, &container, &name, is_collection));
                        }
                    }
                } else {
                    return WebDavReply::text(404, "not_found", format!("/{container}/{key}"));
                }
            }
        }
    }

    if depth == Depth::Infinity && targets.len() > cap {
        return finite_depth_refusal();
    }
    let responses: Vec<OutResponse> = targets.iter().map(|t| t.response(&selector)).collect();
    WebDavReply::multistatus(xml::render_multistatus(&responses))
}

async fn propfind_async(
    session: &mut SessionState,
    req: &WebDavRequest<'_>,
    route: &Route,
) -> WebDavReply {
    let depth = Depth::parse(req.header("depth"));
    let cap = session.protocol.propfind_cap as usize;
    let selector = match props::parse_selector(body_bytes(req)) {
        Ok(s) => s,
        Err(e) => return WebDavReply::text(400, "malformed_xml", e),
    };
    let mut targets: Vec<Target> = Vec::new();
    if route.is_root() {
        targets.push(Target {
            href: "/".into(),
            is_collection: true,
            display_name: String::new(),
            etag: None,
            content_length: None,
            content_type: None,
            last_modified: None,
            container_type: None,
            dead: Vec::new(),
            lockdiscovery_xml: String::new(),
        });
        if depth != Depth::Zero {
            let mut containers: Vec<String> = Vec::new();
            {
                let catalog = session.catalog.read().expect("catalog");
                for entry in catalog.list() {
                    if entry.namespace.as_str() != session.namespace {
                        continue;
                    }
                    let name = entry.name.as_str();
                    if collections::is_hidden_container(name) {
                        continue;
                    }
                    containers.push(name.to_string());
                }
            }
            containers.sort();
            containers.dedup();
            for name in containers {
                targets.push(target_collection_async(session, &name, None).await);
            }
        }
    } else {
        let container = route.container.clone().unwrap();
        if !session.bucket_exists(&container) {
            return WebDavReply::text(404, "not_found", format!("/{container}"));
        }
        match route.key.clone() {
            None => {
                targets.push(target_collection_async(session, &container, None).await);
                if depth != Depth::Zero {
                    match collect_propfind_members_async(session, &container, "", depth, cap).await
                    {
                        Ok(Ok(members)) => {
                            for (name, is_collection) in members {
                                targets.push(target_member(
                                    session,
                                    &container,
                                    &name,
                                    is_collection,
                                ));
                            }
                        }
                        Ok(Err(())) => return finite_depth_refusal(),
                        Err(e) => return map_s3(e),
                    }
                }
            }
            Some(key) => {
                let object_exists = object_layer::object_key_exists_async(
                    &mut session.s3,
                    &container,
                    &key,
                )
                .await
                .unwrap_or(false);
                let prefix = format!("{key}/");
                let children = match collect_propfind_members_async(
                    session, &container, &prefix, depth, cap,
                )
                .await
                {
                    Ok(Ok(members)) => members,
                    Ok(Err(())) => return finite_depth_refusal(),
                    Err(_) => Vec::new(),
                };
                let has_children = !children.is_empty()
                    || object_layer::list_keys_page_async(
                        &session.s3,
                        &container,
                        &prefix,
                        None,
                        1,
                    )
                    .await
                    .map(|(page, _)| !page.is_empty())
                    .unwrap_or(false);
                if object_exists {
                    match target_object_async(session, &container, &key).await {
                        Some(t) => targets.push(t),
                        None => {
                            return WebDavReply::text(
                                404,
                                "not_found",
                                format!("/{container}/{key}"),
                            );
                        }
                    }
                } else if has_children {
                    targets.push(
                        target_collection_async(session, &container, Some(&format!("{key}/"))).await,
                    );
                    if depth != Depth::Zero {
                        for (name, is_collection) in children {
                            targets.push(target_member(session, &container, &name, is_collection));
                        }
                    }
                } else {
                    return WebDavReply::text(404, "not_found", format!("/{container}/{key}"));
                }
            }
        }
    }
    if depth == Depth::Infinity && targets.len() > cap {
        return finite_depth_refusal();
    }
    let responses: Vec<OutResponse> = targets.iter().map(|t| t.response(&selector)).collect();
    WebDavReply::multistatus(xml::render_multistatus(&responses))
}

/// `PROPPATCH` (T029/T032): set/remove dead properties in object `user_meta`;
/// refuse live-property writes with a `207` per-property `403` status.
fn proppatch(session: &mut SessionState, req: &WebDavRequest, route: &Route) -> WebDavReply {
    if route.is_root() {
        return WebDavReply::text(405, "method_not_allowed", "PROPPATCH / is not supported");
    }
    let container = route.container.clone().unwrap();
    if !session.bucket_exists(&container) {
        return WebDavReply::text(404, "not_found", format!("/{container}"));
    }
    // A locked target requires the matching `If:` token (FR-041).
    if let Some(refusal) = crate::locks::guard_write(session, req, route) {
        return refusal;
    }
    let ops = match props::parse_proppatch(body_bytes(req)) {
        Ok(ops) => ops,
        Err(e) => return WebDavReply::text(400, "malformed_xml", e),
    };
    let is_collection = route.is_collection();
    let key = route.key.clone();

    // Load the current dead properties plus the object body/meta to preserve.
    let (mut dead, original_meta, original_body) = if is_collection {
        let (meta, body) =
            object_layer::read_stored_object(&mut session.s3, &container, CONTAINER_DEAD_KEY)
                .unwrap_or_else(|| (ObjectMeta::default(), Vec::new()));
        (dead_from_meta(&meta), meta, body)
    } else {
        let key = key.clone().unwrap();
        match object_layer::read_stored_object(&mut session.s3, &container, &key) {
            Some((meta, body)) => (dead_from_meta(&meta), meta, body),
            None => {
                return WebDavReply::text(404, "not_found", format!("/{container}/{key}"));
            }
        }
    };

    let protected = Target::protected();
    let mut applied: Vec<PropName> = Vec::new();
    let mut refused: Vec<PropName> = Vec::new();
    for op in ops {
        match op {
            PatchOp::Set(name, value) => {
                if protected.contains(&name) {
                    refused.push(name);
                    continue;
                }
                dead.retain(|(n, _)| n != &name);
                dead.push((name.clone(), value));
                applied.push(name);
            }
            PatchOp::Remove(name) => {
                if protected.contains(&name) {
                    refused.push(name);
                    continue;
                }
                dead.retain(|(n, _)| n != &name);
                applied.push(name);
            }
        }
    }

    // Only persist when at least one dead property changed, so a live-only
    // PROPPATCH leaves the file byte-for-byte unchanged (US2 sc.6).
    if !applied.is_empty() {
        let mut meta = original_meta;
        meta.user_meta
            .retain(|(k, _)| !k.starts_with(props::DEAD_PROP_PREFIX));
        for (name, value) in &dead {
            meta.user_meta
                .push((props::dead_prop_key(&name.ns, &name.name), value.clone()));
        }
        let target = if is_collection {
            CONTAINER_DEAD_KEY.to_string()
        } else {
            key.clone().unwrap()
        };
        let reply = object_layer::put_object_with_meta(
            &mut session.s3,
            &container,
            &target,
            original_body,
            meta,
        );
        if !matches!(
            reply,
            object_layer::S3Reply::Ok
                | object_layer::S3Reply::OkHeaders(_)
                | object_layer::S3Reply::NoContent
        ) {
            return map_s3(reply);
        }
    }

    let href = if is_collection {
        format!("/{container}/")
    } else {
        format!("/{container}/{}", key.unwrap())
    };
    let mut response = OutResponse::new(href);
    if !applied.is_empty() {
        response = response.propstat(200, applied.into_iter().map(OutProp::empty).collect());
    }
    if !refused.is_empty() {
        response = response.propstat(403, refused.into_iter().map(OutProp::empty).collect());
    }
    if response.propstats.is_empty() {
        response = response.propstat(200, Vec::new());
    }
    WebDavReply::multistatus(xml::render_multistatus(&[response]))
}

async fn proppatch_async(
    session: &mut SessionState,
    req: &WebDavRequest<'_>,
    route: &Route,
) -> WebDavReply {
    if route.is_root() {
        return WebDavReply::text(405, "method_not_allowed", "PROPPATCH / is not supported");
    }
    let container = route.container.clone().unwrap();
    if !session.bucket_exists(&container) {
        return WebDavReply::text(404, "not_found", format!("/{container}"));
    }
    if let Some(refusal) = crate::locks::guard_write_async(session, req, route).await {
        return refusal;
    }
    let ops = match props::parse_proppatch(body_bytes(req)) {
        Ok(ops) => ops,
        Err(e) => return WebDavReply::text(400, "malformed_xml", e),
    };
    let is_collection = route.is_collection();
    let key = route.key.clone();
    let (mut dead, original_meta, original_body) = if is_collection {
        let (meta, body) = object_layer::read_stored_object_async(
            &mut session.s3,
            &container,
            CONTAINER_DEAD_KEY,
        )
        .await
        .unwrap_or_else(|| (ObjectMeta::default(), Vec::new()));
        (dead_from_meta(&meta), meta, body)
    } else {
        let key = key.clone().unwrap();
        match object_layer::read_stored_object_async(&mut session.s3, &container, &key).await {
            Some((meta, body)) => (dead_from_meta(&meta), meta, body),
            None => {
                return WebDavReply::text(404, "not_found", format!("/{container}/{key}"));
            }
        }
    };
    let protected = Target::protected();
    let mut applied: Vec<PropName> = Vec::new();
    let mut refused: Vec<PropName> = Vec::new();
    for op in ops {
        match op {
            PatchOp::Set(name, value) => {
                if protected.contains(&name) {
                    refused.push(name);
                    continue;
                }
                dead.retain(|(n, _)| n != &name);
                dead.push((name.clone(), value));
                applied.push(name);
            }
            PatchOp::Remove(name) => {
                if protected.contains(&name) {
                    refused.push(name);
                    continue;
                }
                dead.retain(|(n, _)| n != &name);
                applied.push(name);
            }
        }
    }
    if !applied.is_empty() {
        let mut meta = original_meta;
        meta.user_meta
            .retain(|(k, _)| !k.starts_with(props::DEAD_PROP_PREFIX));
        for (name, value) in &dead {
            meta.user_meta
                .push((props::dead_prop_key(&name.ns, &name.name), value.clone()));
        }
        let target = if is_collection {
            CONTAINER_DEAD_KEY.to_string()
        } else {
            key.clone().unwrap()
        };
        let reply = object_layer::put_object_with_meta_async(
            &mut session.s3,
            &container,
            &target,
            original_body,
            meta,
        )
        .await;
        if !matches!(
            reply,
            object_layer::S3Reply::Ok
                | object_layer::S3Reply::OkHeaders(_)
                | object_layer::S3Reply::NoContent
        ) {
            return map_s3(reply);
        }
    }
    let href = if is_collection {
        format!("/{container}/")
    } else {
        format!("/{container}/{}", key.unwrap())
    };
    let mut response = OutResponse::new(href);
    if !applied.is_empty() {
        response = response.propstat(200, applied.into_iter().map(OutProp::empty).collect());
    }
    if !refused.is_empty() {
        response = response.propstat(403, refused.into_iter().map(OutProp::empty).collect());
    }
    if response.propstats.is_empty() {
        response = response.propstat(200, Vec::new());
    }
    WebDavReply::multistatus(xml::render_multistatus(&[response]))
}

// --- COPY / MOVE (US4) ------------------------------------------------------

/// A parsed `Destination` header (`absolute URL` or absolute path), resolved
/// inside the bound namespace only (FR-050/FR-051).
struct Dest {
    host: Option<String>,
    container: String,
    key: Option<String>,
}

fn parse_destination(value: &str) -> Result<Dest, String> {
    let value = value.trim();
    let (host, path) = if let Some(rest) = value
        .strip_prefix("http://")
        .or_else(|| value.strip_prefix("https://"))
    {
        match rest.split_once('/') {
            Some((h, p)) => (Some(h.to_string()), format!("/{p}")),
            None => (Some(rest.to_string()), "/".to_string()),
        }
    } else {
        (None, value.to_string())
    };
    let route = Route::parse(&path).map_err(|e| e.to_string())?;
    let container = route
        .container
        .ok_or_else(|| "Destination resolves to the namespace root".to_string())?;
    Ok(Dest {
        host,
        container,
        key: route.key,
    })
}

/// True when the addressed resource is a collection: a bucket root, a stored
/// marker (`…​/`), or a synthesized prefix with children and no exact object.
fn route_is_collection(session: &mut SessionState, container: &str, key: Option<&str>) -> bool {
    match key {
        None => true,
        Some(k) if k.ends_with('/') => true,
        Some(k) => {
            if object_layer::object_key_exists(&mut session.s3, container, k).unwrap_or(false) {
                return false;
            }
            let prefix = format!("{k}/");
            object_layer::prefix_has_keys(&session.s3, container, &prefix).unwrap_or(false)
        }
    }
}

async fn route_is_collection_async(
    session: &mut SessionState,
    container: &str,
    key: Option<&str>,
) -> bool {
    match key {
        None => true,
        Some(k) if k.ends_with('/') => true,
        Some(k) => {
            if object_layer::object_key_exists_async(&mut session.s3, container, k)
                .await
                .unwrap_or(false)
            {
                return false;
            }
            let prefix = format!("{k}/");
            object_layer::prefix_has_keys_async(&session.s3, container, &prefix)
                .await
                .unwrap_or(false)
        }
    }
}

/// One source→destination member operation for a `COPY`/`MOVE`.
struct CopyItem {
    src_key: String,
    dst_container: String,
    dst_key: String,
    /// False for a synthesized (marker-less) collection that must be materialised
    /// as a zero-length destination marker.
    existed_src: bool,
}

fn s3_reply_status(reply: &S3Reply) -> u16 {
    match reply {
        S3Reply::Error { code, .. } => status_for_s3(code),
        S3Reply::NoContent => 204,
        S3Reply::Ok => 200,
        _ => 500,
    }
}

async fn copy_move_one_item(
    session: &mut SessionState,
    req: &WebDavRequest<'_>,
    container: &str,
    is_move: bool,
    overwrite_f: bool,
    async_writes: bool,
    item: &CopyItem,
    results: &mut Vec<(String, u16)>,
    any_fail: &mut bool,
    any_204: &mut bool,
) {
    let dest_href = format!("/{}/{}", item.dst_container, item.dst_key);
    let dest_locked = if async_writes {
        crate::locks::guard_write_href_async(session, req, &dest_href)
            .await
            .is_some()
    } else {
        crate::locks::guard_write_href(session, req, &dest_href).is_some()
    };
    if dest_locked {
        *any_fail = true;
        results.push((dest_href.clone(), 423));
        return;
    }
    let dest_exists = if async_writes {
        object_layer::object_key_exists_async(&mut session.s3, &item.dst_container, &item.dst_key)
            .await
            .unwrap_or(false)
            || (!item.dst_key.is_empty()
                && item.dst_key.ends_with('/')
                && object_layer::prefix_has_keys_async(
                    &session.s3,
                    &item.dst_container,
                    &item.dst_key,
                )
                .await
                .unwrap_or(false))
    } else {
        object_layer::object_key_exists(&mut session.s3, &item.dst_container, &item.dst_key)
            .unwrap_or(false)
            || (!item.dst_key.is_empty()
                && item.dst_key.ends_with('/')
                && object_layer::prefix_has_keys(&session.s3, &item.dst_container, &item.dst_key)
                    .unwrap_or(false))
    };
    if overwrite_f && dest_exists {
        *any_fail = true;
        return;
    }
    let created = !dest_exists;
    let outcome = if item.existed_src {
        let source = format!("{container}/{}", item.src_key);
        if async_writes {
            object_layer::copy_object_async(
                &mut session.s3,
                &item.dst_container,
                &item.dst_key,
                &source,
                "COPY",
                &ObjectMeta::default(),
            )
            .await
        } else {
            object_layer::copy_object(
                &mut session.s3,
                &item.dst_container,
                &item.dst_key,
                &source,
                "COPY",
                &ObjectMeta::default(),
            )
        }
    } else if async_writes {
        object_layer::put_object_with_meta_async(
            &mut session.s3,
            &item.dst_container,
            &item.dst_key,
            Vec::new(),
            ObjectMeta::default(),
        )
        .await
    } else {
        object_layer::put_object_with_meta(
            &mut session.s3,
            &item.dst_container,
            &item.dst_key,
            Vec::new(),
            ObjectMeta::default(),
        )
    };
    match outcome {
        S3Reply::Xml(_) | S3Reply::OkHeaders(_) | S3Reply::Ok => {
            if is_move && item.existed_src {
                if async_writes {
                    let _ = object_layer::s3_dispatch_async(
                        &mut session.s3,
                        "DELETEOBJECT",
                        &[container, item.src_key.as_str()],
                    )
                    .await;
                } else {
                    let _ = object_layer::s3_dispatch(
                        &mut session.s3,
                        "DELETEOBJECT",
                        &[container, item.src_key.as_str()],
                    );
                }
            }
            if created {
                results.push((dest_href, 201));
            } else {
                results.push((dest_href, 204));
                if !*any_fail {
                    *any_204 = true;
                }
            }
        }
        other => {
            *any_fail = true;
            results.push((dest_href, s3_reply_status(&other)));
        }
    }
}

async fn copy_move_async(
    session: &mut SessionState,
    req: &WebDavRequest<'_>,
    route: &Route,
    is_move: bool,
) -> WebDavReply {
    copy_move_inner(session, req, route, is_move, session.s3.commit.is_some()).await
}

/// `COPY`/`MOVE` within the namespace with `Depth`/`Overwrite`, own-descendant
/// refusal, a cross-host `Destination` refusal, source removal on `MOVE`, and a
/// partial multi-resource `207` (FR-050–FR-053; US4).
fn copy_move(
    session: &mut SessionState,
    req: &WebDavRequest,
    route: &Route,
    is_move: bool,
) -> WebDavReply {
    if session.s3.commit.is_some() {
        return WebDavReply::text(
            500,
            "internal_error",
            "COPY/MOVE requires async dispatch when commit path is wired",
        );
    }
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        return match handle.runtime_flavor() {
            tokio::runtime::RuntimeFlavor::MultiThread | tokio::runtime::RuntimeFlavor::CurrentThread => {
                tokio::task::block_in_place(|| {
                    handle.block_on(copy_move_inner(session, req, route, is_move, false))
                })
            }
            _ => WebDavReply::text(500, "internal_error", "COPY/MOVE requires a Tokio runtime"),
        };
    }
    // Unit tests and lab sessions without a Tokio runtime still use the sync
    // object layer when no commit service is wired.
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("webdav copy runtime");
    rt.block_on(copy_move_inner(session, req, route, is_move, false))
}

async fn copy_move_inner(
    session: &mut SessionState,
    req: &WebDavRequest<'_>,
    route: &Route,
    is_move: bool,
    async_writes: bool,
) -> WebDavReply {
    let verb = if is_move { "MOVE" } else { "COPY" };
    if route.is_root() {
        return WebDavReply::text(
            405,
            "method_not_allowed",
            format!("{verb} / is not supported"),
        );
    }
    let container = route.container.clone().unwrap();
    if let Some(reply) = refuse_client_hidden_container(&container) {
        return reply;
    }
    if !session.bucket_exists(&container) {
        return WebDavReply::text(404, "not_found", format!("/{container}"));
    }
    // MOVE deletes the source, so a locked source needs the matching token.
    if is_move {
        let refusal = if async_writes {
            crate::locks::guard_write_async(session, req, route).await
        } else {
            crate::locks::guard_write(session, req, route)
        };
        if let Some(refusal) = refusal {
            return refusal;
        }
    }
    let Some(dest_header) = req.header("destination") else {
        return WebDavReply::text(
            400,
            "invalid_request",
            format!("{verb} requires a Destination header"),
        );
    };
    let dest = match parse_destination(dest_header) {
        Ok(d) => d,
        Err(e) => return WebDavReply::text(400, "invalid_destination", e),
    };
    if let Some(reply) = refuse_client_hidden_container(&dest.container) {
        return reply;
    }
    // A Destination on another host is refused before any data is touched.
    if let Some(dest_host) = &dest.host {
        let same = req
            .header("host")
            .map(|h| h.trim().eq_ignore_ascii_case(dest_host))
            .unwrap_or(false);
        if !same {
            return WebDavReply::text(502, "bad_gateway", "Destination resolves to another host");
        }
    }

    let src_key = route.key.clone();
    let src_is_collection = if async_writes {
        route_is_collection_async(session, &container, src_key.as_deref()).await
    } else {
        route_is_collection(session, &container, src_key.as_deref())
    };

    // Into the source's own subtree → `409`, no partial work (FR-053).
    if src_is_collection && dest.container == container {
        if let (Some(sk), Some(dk)) = (&src_key, &dest.key) {
            let src_norm = sk.trim_end_matches('/');
            let dk_norm = dk.trim_end_matches('/');
            if dk_norm == src_norm || dk_norm.starts_with(&format!("{src_norm}/")) {
                return WebDavReply::text(
                    409,
                    "conflict",
                    "destination is inside the source collection",
                );
            }
        }
    }

    let overwrite_f = req
        .header("overwrite")
        .map(|v| v.trim().eq_ignore_ascii_case("f"))
        .unwrap_or(false);
    let depth = Depth::parse(req.header("depth"));

    let mut results: Vec<(String, u16)> = Vec::new();
    let mut any_fail = false;
    let mut any_204 = false;

    let mut copy_items: Vec<CopyItem> = Vec::new();
    if src_is_collection {
        let src_prefix = match &src_key {
            Some(k) => format!("{}/", k.trim_end_matches('/')),
            None => String::new(),
        };
        let dst_prefix = match &dest.key {
            Some(k) => format!("{}/", k.trim_end_matches('/')),
            None => String::new(),
        };
        if depth == Depth::Zero {
            copy_items.push(CopyItem {
                src_key: src_prefix.clone(),
                dst_container: dest.container.clone(),
                dst_key: dst_prefix.clone(),
                existed_src: if async_writes {
                    object_layer::object_key_exists_async(&mut session.s3, &container, &src_prefix)
                        .await
                        .unwrap_or(false)
                } else {
                    object_layer::object_key_exists(&mut session.s3, &container, &src_prefix)
                        .unwrap_or(false)
                },
            });
        } else {
            let mut cursor: Option<String> = None;
            let mut any_member = false;
            loop {
                let (page, next) = if async_writes {
                    object_layer::list_keys_page_async(
                        &session.s3,
                        &container,
                        &src_prefix,
                        cursor.as_deref(),
                        COLLECTION_KEY_WALK_PAGE,
                    )
                    .await
                    .unwrap_or_default()
                } else {
                    object_layer::list_keys_page(
                        &session.s3,
                        &container,
                        &src_prefix,
                        cursor.as_deref(),
                        COLLECTION_KEY_WALK_PAGE,
                    )
                    .unwrap_or_default()
                };
                for k in page {
                    any_member = true;
                    let rel = k.strip_prefix(&src_prefix).unwrap_or(&k).to_string();
                    let item = CopyItem {
                        dst_container: dest.container.clone(),
                        dst_key: format!("{dst_prefix}{rel}"),
                        src_key: k,
                        existed_src: true,
                    };
                    copy_move_one_item(
                        session,
                        req,
                        &container,
                        is_move,
                        overwrite_f,
                        async_writes,
                        &item,
                        &mut results,
                        &mut any_fail,
                        &mut any_204,
                    )
                    .await;
                }
                if next.is_none() {
                    break;
                }
                cursor = next;
            }
            if !any_member {
                copy_items.push(CopyItem {
                    src_key: src_prefix.clone(),
                    dst_container: dest.container.clone(),
                    dst_key: dst_prefix.clone(),
                    existed_src: false,
                });
            }
        }
    } else {
        let sk = src_key.clone().unwrap();
        let dst_key = match &dest.key {
            Some(k) => k.clone(),
            None => sk.rsplit('/').next().unwrap_or(&sk).to_string(),
        };
        copy_items.push(CopyItem {
            src_key: sk,
            dst_container: dest.container.clone(),
            dst_key,
            existed_src: true,
        });
    }

    for item in &copy_items {
        copy_move_one_item(
            session,
            req,
            &container,
            is_move,
            overwrite_f,
            async_writes,
            item,
            &mut results,
            &mut any_fail,
            &mut any_204,
        )
        .await;
    }

    // MOVE of a whole container drops the now-empty source bucket.
    if is_move && src_is_collection && src_key.is_none() {
        if async_writes {
            let _ = object_layer::s3_dispatch_async(
                &mut session.s3,
                "DELETEBUCKET",
                &[container.as_str()],
            )
            .await;
        } else {
            let _ =
                object_layer::s3_dispatch(&mut session.s3, "DELETEBUCKET", &[container.as_str()]);
        }
    }

    if !any_fail {
        return WebDavReply::empty(if any_204 { 204 } else { 201 });
    }
    if results.is_empty() {
        return WebDavReply::text(412, "precondition_failed", "copy_move_failed");
    }
    if results.len() == 1 {
        let (href, status) = &results[0];
        if *status == 423 {
            return WebDavReply::bytes(
                423,
                "application/xml; charset=utf-8",
                xml::lock_token_submitted_error().into_bytes(),
            );
        }
        return WebDavReply::text(*status, "copy_move_failed", href.clone());
    }
    WebDavReply::multistatus(xml::render_status_multistatus(&results))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req<'a>(
        method: &'a str,
        target: &'a str,
        headers: &'a [(String, String)],
        body: &'a [u8],
    ) -> WebDavRequest<'a> {
        WebDavRequest {
            method,
            target,
            headers,
            body: WebDavBody::Buffered(body),
        }
    }

    #[test]
    fn must_verbs_smoke() {
        let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
        let mut s = SessionState::demo(cat);
        let h: Vec<(String, String)> = Vec::new();
        assert_eq!(dispatch(&mut s, &req("MKCOL", "/dir", &h, b"")).status, 201);
        assert_eq!(
            dispatch(&mut s, &req("PUT", "/dir/f", &h, b"hi")).status,
            201
        );
        let r = dispatch(&mut s, &req("GET", "/dir/f", &h, b""));
        assert_eq!(r.status, 200);
        assert_eq!(r.body, b"hi");
        assert_eq!(dispatch(&mut s, &req("PROPFIND", "/", &h, b"")).status, 207);
        assert_eq!(
            dispatch(&mut s, &req("DELETE", "/dir/f", &h, b"")).status,
            204
        );
    }

    #[test]
    fn must_verbs_pass_the_classify_gate() {
        // R15/T016: HEAD, OPTIONS, LOCK, UNLOCK and REPORT are Must verbs now.
        let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
        let s = SessionState::demo(cat);
        for verb in ["HEAD", "OPTIONS", "LOCK", "UNLOCK", "REPORT"] {
            assert!(
                crate::router::classify_gate(s.profile, verb).is_ok(),
                "{verb} must be Must, not compat_must_not"
            );
        }
    }

    #[test]
    fn unsupported_verb_refused_with_stable_code() {
        let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
        let mut s = SessionState::demo(cat);
        let h: Vec<(String, String)> = Vec::new();
        let r = dispatch(&mut s, &req("ACL", "/f", &h, b""));
        assert_eq!(r.status, 403);
        assert_eq!(r.code, "compat_must_not");
    }

    #[test]
    fn options_advertises_class_1_and_2() {
        let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
        let mut s = SessionState::demo(cat);
        let h: Vec<(String, String)> = Vec::new();
        let r = dispatch(&mut s, &req("OPTIONS", "/", &h, b""));
        assert_eq!(r.status, 200);
        assert!(r.headers.iter().any(|(k, v)| k == "DAV" && v == "1, 2"));
        assert!(
            r.headers
                .iter()
                .any(|(k, v)| k == "Allow" && v.contains("PROPFIND"))
        );
        assert!(r.headers.iter().any(|(k, _)| k == "MS-Author-Via"));
    }
}
