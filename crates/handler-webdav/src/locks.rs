//! Class-2 write locks (022 T035–T038): the lock record, the exclusive/shared
//! conflict matrix, `Depth`/`Timeout`/refresh, the `If:` header parser, and the
//! hidden per-namespace `.webdav_locks` store so **any node honours** a lock
//! (US3; FR-040–FR-044; research R7).
//!
//! Locks are ordinary objects in a hidden container, so a lock taken on one node
//! is read (and honoured) by every node sharing the catalog. Expired locks are
//! purged lazily on the next access.

use std::time::{SystemTime, UNIX_EPOCH};

use spacestorage_handler_s3::object_layer::{self, ObjectMeta, S3Reply};

use crate::dispatch::{SessionState, WebDavReply, WebDavRequest};
use crate::props::{self, DAV_NS};
use crate::router::Route;
use crate::xml;

/// Default hidden lock-store container name (overridable by
/// `protocols.webdav.locks_container`).
pub const DEFAULT_LOCKS_CONTAINER: &str = ".webdav_locks";

/// Default `LOCK` timeout seconds when the client omits `Timeout` (FR-040).
pub const DEFAULT_LOCK_TIMEOUT: u64 = 3600;

/// Maximum `LOCK` timeout seconds; `Timeout: Infinite` clamps here (FR-040).
pub const MAX_LOCK_TIMEOUT: u64 = 604_800;

/// Current wall-clock time in Unix seconds.
pub fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// One active write lock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LockRecord {
    pub token: String,
    pub resource_href: String,
    /// `exclusive` | `shared`.
    pub scope: String,
    /// `0` | `infinity`.
    pub depth: String,
    pub owner_xml: String,
    pub timeout_seconds: u64,
    pub expires_at: u64,
    pub principal: String,
}

impl LockRecord {
    pub fn is_expired(&self, now: u64) -> bool {
        now >= self.expires_at
    }

    pub fn is_exclusive(&self) -> bool {
        self.scope != "shared"
    }

    /// True when this lock covers `href` (same resource or, for a
    /// `Depth: infinity` lock, a descendant).
    pub fn applies_to(&self, href: &str) -> bool {
        if self.resource_href == href {
            return true;
        }
        if self.depth == "infinity" {
            let root = self.resource_href.trim_end_matches('/');
            return href.trim_end_matches('/') != root
                && (href.starts_with(&format!("{root}/")) || href == format!("{root}/"));
        }
        false
    }

    /// Remaining lifetime in seconds (0 when already expired).
    pub fn remaining(&self, now: u64) -> u64 {
        self.expires_at.saturating_sub(now)
    }

    fn encode(&self) -> String {
        [
            self.token.as_str(),
            self.resource_href.as_str(),
            self.scope.as_str(),
            self.depth.as_str(),
            self.owner_xml.as_str(),
            &self.timeout_seconds.to_string(),
            &self.expires_at.to_string(),
            self.principal.as_str(),
        ]
        .iter()
        .map(|s| enc(s))
        .collect::<Vec<_>>()
        .join("\n")
    }

    fn decode(body: &[u8]) -> Option<Self> {
        let text = String::from_utf8_lossy(body);
        let fields: Vec<String> = text.split('\n').map(dec).collect();
        if fields.len() < 8 {
            return None;
        }
        Some(Self {
            token: fields[0].clone(),
            resource_href: fields[1].clone(),
            scope: fields[2].clone(),
            depth: fields[3].clone(),
            owner_xml: fields[4].clone(),
            timeout_seconds: fields[5].parse().ok()?,
            expires_at: fields[6].parse().ok()?,
            principal: fields[7].clone(),
        })
    }
}

fn enc(s: &str) -> String {
    s.replace('\\', "\\\\").replace('\n', "\\n")
}

fn dec(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('n') => out.push('\n'),
                Some('\\') => out.push('\\'),
                Some(other) => out.push(other),
                None => {}
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// The parsed `<D:lockinfo>` request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LockRequest {
    pub scope: String,
    pub owner_xml: String,
}

/// Parse a `LOCK` request body. An absent lock scope defaults to exclusive; an
/// absent lock type defaults to `write`.
pub fn parse_lockinfo(body: &[u8]) -> Result<LockRequest, String> {
    let xml = String::from_utf8_lossy(body);
    let roots = props::parse_dom(&xml)?;
    let root = roots
        .iter()
        .find(|n| n.ns == DAV_NS && n.local == "lockinfo")
        .ok_or("missing DAV:lockinfo")?;
    let scope = match props::find_child(root, DAV_NS, "lockscope") {
        Some(s) if props::find_child(s, DAV_NS, "shared").is_some() => "shared",
        _ => "exclusive",
    };
    let owner = props::find_child(root, DAV_NS, "owner")
        .map(props::inner_xml)
        .unwrap_or_default();
    Ok(LockRequest {
        scope: scope.to_string(),
        owner_xml: owner,
    })
}

/// Parse the `Timeout` header (`Second-<n>` or `Infinite`), clamped to
/// `[0, max]`. Absent → `default`.
pub fn parse_timeout(header: Option<&str>, default: u64, max: u64) -> u64 {
    let Some(value) = header else {
        return default.min(max);
    };
    for part in value.split(',') {
        let p = part.trim();
        if p.eq_ignore_ascii_case("infinite") {
            return max;
        }
        if let Some(rest) = p.strip_prefix("Second-").or_else(|| p.strip_prefix("second-")) {
            if let Ok(n) = rest.trim().parse::<u64>() {
                return n.min(max);
            }
        }
    }
    default.min(max)
}

/// Parse an RFC 4918 `If:` header into `(token, negated)` pairs. ETag `[…]`
/// conditions are ignored for lock guarding.
pub fn parse_if_tokens(header: &str) -> Vec<(String, bool)> {
    let mut out = Vec::new();
    let bytes = header.as_bytes();
    let mut i = 0;
    let mut negated = false;
    while i < bytes.len() {
        match bytes[i] {
            b'N' if header[i..].starts_with("Not") => {
                negated = true;
                i += 3;
            }
            b'<' => {
                let Some(end) = header[i..].find('>') else {
                    break;
                };
                let token = header[i + 1..i + end].to_string();
                if !token.contains('/') && !token.is_empty() {
                    out.push((token, negated));
                    negated = false;
                }
                i += end + 1;
            }
            b'[' => {
                let Some(end) = header[i..].find(']') else {
                    break;
                };
                i += end + 1;
            }
            _ => i += 1,
        }
    }
    out
}

/// True when `token` is submitted (and not negated) in the `If:` header.
pub fn if_submits_token(if_header: Option<&str>, token: &str) -> bool {
    match if_header {
        Some(h) => parse_if_tokens(h)
            .into_iter()
            .any(|(t, neg)| !neg && t == token),
        None => false,
    }
}

/// Strip the surrounding `<>` from a `Lock-Token` header value.
pub fn parse_lock_token_header(header: &str) -> String {
    header.trim().trim_start_matches('<').trim_end_matches('>').to_string()
}

// --- store ------------------------------------------------------------------

fn store_failed(reply: S3Reply) -> WebDavReply {
    WebDavReply::text(500, "internal_error", format!("lock store: {reply:?}"))
}

const LOCK_KEY_PAGE: usize = 256;

/// Visit each non-expired lock, paging the hidden store. Returning `false` stops
/// the walk early (`FR-027` pagination honesty).
fn visit_active_locks(
    session: &mut SessionState,
    mut visit: impl FnMut(LockRecord) -> bool,
) {
    let container = session.protocol.locks_container.clone();
    let now = now_unix();
    let mut cursor: Option<String> = None;
    loop {
        let (page, next) = match object_layer::list_keys_page(
            &session.s3,
            &container,
            "",
            cursor.as_deref(),
            LOCK_KEY_PAGE,
        ) {
            Ok(page) => page,
            Err(_) => return,
        };
        if !visit_lock_page(session, &container, &page, now, &mut visit) {
            return;
        }
        if next.is_none() {
            break;
        }
        cursor = next;
    }
}

async fn visit_active_locks_async(
    session: &mut SessionState,
    mut visit: impl FnMut(LockRecord) -> bool,
) {
    let container = session.protocol.locks_container.clone();
    let now = now_unix();
    let mut cursor: Option<String> = None;
    loop {
        let (page, next) = match object_layer::list_keys_page_async(
            &session.s3,
            &container,
            "",
            cursor.as_deref(),
            LOCK_KEY_PAGE,
        )
        .await
        {
            Ok(page) => page,
            Err(_) => return,
        };
        if !visit_lock_page_async(session, &container, &page, now, &mut visit).await {
            return;
        }
        if next.is_none() {
            break;
        }
        cursor = next;
    }
}

fn visit_lock_page(
    session: &mut SessionState,
    container: &str,
    keys: &[String],
    now: u64,
    visit: &mut impl FnMut(LockRecord) -> bool,
) -> bool {
    for token in keys {
        let Some((_, body)) =
            object_layer::read_stored_object(&mut session.s3, container, token)
        else {
            continue;
        };
        match LockRecord::decode(&body) {
            Some(rec) if rec.is_expired(now) => {
                let _ = object_layer::s3_dispatch(
                    &mut session.s3,
                    "DELETEOBJECT",
                    &[container, token.as_str()],
                );
            }
            Some(rec) => {
                if !visit(rec) {
                    return false;
                }
            }
            None => {}
        }
    }
    true
}

async fn visit_lock_page_async(
    session: &mut SessionState,
    container: &str,
    keys: &[String],
    now: u64,
    visit: &mut impl FnMut(LockRecord) -> bool,
) -> bool {
    for token in keys {
        let Some((_, body)) =
            object_layer::read_stored_object_async(&mut session.s3, container, token).await
        else {
            continue;
        };
        match LockRecord::decode(&body) {
            Some(rec) if rec.is_expired(now) => {
                let _ = object_layer::s3_dispatch_async(
                    &mut session.s3,
                    "DELETEOBJECT",
                    &[container, token.as_str()],
                )
                .await;
            }
            Some(rec) => {
                if !visit(rec) {
                    return false;
                }
            }
            None => {}
        }
    }
    true
}

async fn store_lock_async(session: &mut SessionState, rec: &LockRecord) -> Result<(), WebDavReply> {
    let container = session.protocol.locks_container.clone();
    let reply = object_layer::put_object_with_meta_async(
        &mut session.s3,
        &container,
        &rec.token,
        rec.encode().into_bytes(),
        ObjectMeta::default(),
    )
    .await;
    match reply {
        S3Reply::Ok | S3Reply::OkHeaders(_) | S3Reply::NoContent => Ok(()),
        other => Err(store_failed(other)),
    }
}

fn store_lock(session: &mut SessionState, rec: &LockRecord) -> Result<(), WebDavReply> {
    if session.s3.commit.is_some() {
        return Err(WebDavReply::text(
            500,
            "internal_error",
            "LOCK requires async dispatch when commit path is wired",
        ));
    }
    let container = session.protocol.locks_container.clone();
    let reply = object_layer::put_object_with_meta(
        &mut session.s3,
        &container,
        &rec.token,
        rec.encode().into_bytes(),
        ObjectMeta::default(),
    );
    match reply {
        S3Reply::Ok | S3Reply::OkHeaders(_) | S3Reply::NoContent => Ok(()),
        other => Err(store_failed(other)),
    }
}

fn remove_lock(session: &mut SessionState, token: &str) {
    let container = session.protocol.locks_container.clone();
    let _ = object_layer::s3_dispatch(
        &mut session.s3,
        "DELETEOBJECT",
        &[container.as_str(), token],
    );
}

async fn remove_lock_async(session: &mut SessionState, token: &str) {
    let container = session.protocol.locks_container.clone();
    let _ = object_layer::s3_dispatch_async(
        &mut session.s3,
        "DELETEOBJECT",
        &[container.as_str(), token],
    )
    .await;
}

// --- href / discovery -------------------------------------------------------

/// The canonical href for a route (`/c/` for a collection, `/c/k` for an object).
pub fn route_href(route: &Route) -> Option<String> {
    let container = route.container.as_ref()?;
    Some(match &route.key {
        None => format!("/{container}/"),
        Some(key) => format!("/{container}/{key}"),
    })
}

/// `lockdiscovery` inner XML for `href`: every active lock that covers it.
pub fn lockdiscovery_xml(session: &mut SessionState, href: &str) -> String {
    let now = now_unix();
    let mut parts = Vec::new();
    visit_active_locks(session, |l| {
        if l.applies_to(href) {
            parts.push(xml::active_lock_xml(
                &l.token,
                &l.resource_href,
                &l.scope,
                &l.depth,
                &l.owner_xml,
                l.remaining(now),
            ));
        }
        true
    });
    parts.join("")
}

// --- request handlers -------------------------------------------------------

fn lock_discovery_body(inner: &str) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<D:prop xmlns:D=\"DAV:\"><D:lockdiscovery>{inner}</D:lockdiscovery></D:prop>"
    )
}

/// `LOCK`: create or refresh an exclusive/shared write lock (FR-040).
pub async fn lock_async(
    session: &mut SessionState,
    req: &WebDavRequest<'_>,
    route: &Route,
) -> WebDavReply {
    lock_inner(session, req, route, true).await
}

pub fn lock(session: &mut SessionState, req: &WebDavRequest, route: &Route) -> WebDavReply {
    if session.s3.commit.is_some() {
        return WebDavReply::text(
            500,
            "internal_error",
            "LOCK requires async dispatch when commit path is wired",
        );
    }
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        return tokio::task::block_in_place(|| {
            handle.block_on(lock_inner(session, req, route, false))
        });
    }
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("webdav lock runtime");
    rt.block_on(lock_inner(session, req, route, false))
}

async fn lock_inner(
    session: &mut SessionState,
    req: &WebDavRequest<'_>,
    route: &Route,
    async_writes: bool,
) -> WebDavReply {
    if route.is_root() {
        return WebDavReply::text(405, "method_not_allowed", "LOCK / is not supported");
    }
    let container = route.container.clone().unwrap();
    if !session.bucket_exists(&container) {
        return WebDavReply::text(404, "not_found", format!("/{container}"));
    }
    let Some(href) = route_href(route) else {
        return WebDavReply::text(400, "invalid_path", "bad lock target");
    };
    let body = crate::dispatch::body_bytes(req);
    let principal = session.principal.clone().unwrap_or_default();
    let now = now_unix();

    // Refresh: no body, `If:` carries an existing token.
    if body.is_empty() {
        let Some(if_header) = req.header("if") else {
            return WebDavReply::text(400, "invalid_request", "LOCK refresh requires If:");
        };
        let tokens = parse_if_tokens(if_header);
        let mut existing: Option<LockRecord> = None;
        let mut find_existing = |l: LockRecord| {
            if l.applies_to(&href) && tokens.iter().any(|(t, neg)| !neg && t == &l.token) {
                existing = Some(l);
                false
            } else {
                true
            }
        };
        if async_writes {
            visit_active_locks_async(session, |l| find_existing(l)).await;
        } else {
            visit_active_locks(session, |l| find_existing(l));
        }
        let Some(existing) = existing else {
            return WebDavReply::text(412, "precondition_failed", "no matching lock to refresh");
        };
        let timeout = parse_timeout(
            req.header("timeout"),
            session.protocol.lock_timeout_default.as_secs(),
            session.protocol.lock_timeout_max.as_secs(),
        );
        let mut refreshed = existing.clone();
        refreshed.expires_at = now + timeout;
        refreshed.timeout_seconds = timeout;
        if async_writes {
            if let Err(e) = store_lock_async(session, &refreshed).await {
                return e;
            }
        } else if let Err(e) = store_lock(session, &refreshed) {
            return e;
        }
        let inner = xml::active_lock_xml(
            &refreshed.token,
            &refreshed.resource_href,
            &refreshed.scope,
            &refreshed.depth,
            &refreshed.owner_xml,
            timeout,
        );
        return WebDavReply::bytes(200, "application/xml; charset=utf-8", lock_discovery_body(&inner).into_bytes())
            .header("Lock-Token", format!("<{}>", refreshed.token));
    }

    let request = match parse_lockinfo(body) {
        Ok(r) => r,
        Err(e) => return WebDavReply::text(400, "malformed_xml", e),
    };

    // Conflict matrix (RFC 4918 §6): an exclusive lock blocks everything but its
    // own token; a shared lock blocks a new exclusive lock.
    let mut applicable_exclusive = false;
    let mut applicable_any = false;
    let mut scan_conflicts = |l: LockRecord| {
        if l.applies_to(&href) {
            applicable_any = true;
            if l.is_exclusive() {
                applicable_exclusive = true;
            }
        }
        true
    };
    if async_writes {
        visit_active_locks_async(session, |l| scan_conflicts(l)).await;
    } else {
        visit_active_locks(session, |l| scan_conflicts(l));
    }
    let conflicting =
        applicable_exclusive || (request.scope != "shared" && applicable_any);
    if conflicting {
        return WebDavReply::text(423, "locked", "resource is locked");
    }

    // Locked empty resource (RFC 4918 §7.3/§9.10.4): a LOCK to an unmapped URL
    // MUST create an empty, non-collection resource that is locked — it behaves
    // as a regular resource (appears in PROPFIND, GET → 200/204, a later PUT
    // updates it). We therefore materialise the empty object so the lock root is
    // findable and never a silent success (Edge Cases). The RFC also mandates
    // the *response code*: a LOCK that created the resource is `201 Created`,
    // while a LOCK to an already-mapped resource is `200 OK` (T082).
    let mut created_empty = false;
    if let Some(key) = route.key.clone() {
        let exists = if async_writes {
            object_layer::object_key_exists_async(&mut session.s3, &container, &key)
                .await
                .unwrap_or(false)
        } else {
            object_layer::object_key_exists(&mut session.s3, &container, &key).unwrap_or(false)
        };
        if !exists {
            let reply = if async_writes {
                object_layer::put_object_with_meta_async(
                    &mut session.s3,
                    &container,
                    &key,
                    Vec::new(),
                    ObjectMeta::default(),
                )
                .await
            } else {
                object_layer::put_object_with_meta(
                    &mut session.s3,
                    &container,
                    &key,
                    Vec::new(),
                    ObjectMeta::default(),
                )
            };
            created_empty = matches!(
                reply,
                S3Reply::Ok | S3Reply::OkHeaders(_) | S3Reply::NoContent
            );
        }
    }

    let depth = match req.header("depth").map(|v| v.trim().to_ascii_lowercase()) {
        Some(v) if v == "infinity" => "infinity",
        _ => "0",
    };
    let timeout = parse_timeout(
        req.header("timeout"),
        session.protocol.lock_timeout_default.as_secs(),
        session.protocol.lock_timeout_max.as_secs(),
    );
    let rec = LockRecord {
        token: format!("urn:uuid:{}", uuid::Uuid::new_v4()),
        resource_href: href.clone(),
        scope: request.scope.clone(),
        depth: depth.to_string(),
        owner_xml: request.owner_xml.clone(),
        timeout_seconds: timeout,
        expires_at: now + timeout,
        principal,
    };
    if async_writes {
        if let Err(e) = store_lock_async(session, &rec).await {
            return e;
        }
    } else if let Err(e) = store_lock(session, &rec) {
        return e;
    }
    let inner = xml::active_lock_xml(
        &rec.token,
        &rec.resource_href,
        &rec.scope,
        &rec.depth,
        &rec.owner_xml,
        timeout,
    );
    // RFC 4918 §7.3/§9.10.4: the response code distinguishes a lock that created
    // the resource (201) from one applied to an existing resource (200).
    let status = if created_empty { 201 } else { 200 };
    WebDavReply::bytes(status, "application/xml; charset=utf-8", lock_discovery_body(&inner).into_bytes())
        .header("Lock-Token", format!("<{}>", rec.token))
}

/// `UNLOCK`: remove the lock named by the `Lock-Token` header (FR-042).
pub fn unlock(session: &mut SessionState, req: &WebDavRequest, route: &Route) -> WebDavReply {
    if route.is_root() {
        return WebDavReply::text(405, "method_not_allowed", "UNLOCK / is not supported");
    }
    let Some(href) = route_href(route) else {
        return WebDavReply::text(400, "invalid_path", "bad unlock target");
    };
    let Some(raw) = req.header("lock-token") else {
        return WebDavReply::text(400, "invalid_request", "missing Lock-Token header");
    };
    let token = parse_lock_token_header(raw);
    let mut found = false;
    visit_active_locks(session, |l| {
        if l.token == token && (l.applies_to(&href) || l.resource_href == href) {
            found = true;
            false
        } else {
            true
        }
    });
    if !found {
        return WebDavReply::text(409, "conflict", "no matching lock");
    }
    remove_lock(session, &token);
    WebDavReply::empty(204)
}

pub async fn unlock_async(
    session: &mut SessionState,
    req: &WebDavRequest<'_>,
    route: &Route,
) -> WebDavReply {
    if route.is_root() {
        return WebDavReply::text(405, "method_not_allowed", "UNLOCK / is not supported");
    }
    let Some(href) = route_href(route) else {
        return WebDavReply::text(400, "invalid_path", "bad unlock target");
    };
    let Some(raw) = req.header("lock-token") else {
        return WebDavReply::text(400, "invalid_request", "missing Lock-Token header");
    };
    let token = parse_lock_token_header(raw);
    let mut found = false;
    visit_active_locks_async(session, |l| {
        if l.token == token && (l.applies_to(&href) || l.resource_href == href) {
            found = true;
            false
        } else {
            true
        }
    })
    .await;
    if !found {
        return WebDavReply::text(409, "conflict", "no matching lock");
    }
    remove_lock_async(session, &token).await;
    WebDavReply::empty(204)
}

/// Guard a write (`PUT`/`DELETE`/`PROPPATCH`/`COPY`/`MOVE`): a locked target
/// written without the matching `If:` token → `423` + `<D:lock-token-submitted/>`
/// and the resource unchanged (FR-041).
pub fn guard_write(
    session: &mut SessionState,
    req: &WebDavRequest,
    route: &Route,
) -> Option<WebDavReply> {
    let href = route_href(route)?;
    guard_write_href(session, req, &href)
}

/// Guard an arbitrary destination href (used by `COPY`/`MOVE`, where the write
/// lands on a member href rather than the request route): a covering lock whose
/// token is missing from `If:` → `423` + `<D:lock-token-submitted/>` (FR-041).
pub fn guard_write_href(
    session: &mut SessionState,
    req: &WebDavRequest,
    href: &str,
) -> Option<WebDavReply> {
    let if_header = req.header("if");
    let now = now_unix();
    let mut blocking = false;
    visit_active_locks(session, |l| {
        if !l.is_expired(now) && l.applies_to(href) && !if_submits_token(if_header, &l.token) {
            blocking = true;
            false
        } else {
            true
        }
    });
    blocking.then(|| {
        WebDavReply::bytes(
            423,
            "application/xml; charset=utf-8",
            xml::lock_token_submitted_error().into_bytes(),
        )
    })
}

pub async fn guard_write_async(
    session: &mut SessionState,
    req: &WebDavRequest<'_>,
    route: &Route,
) -> Option<WebDavReply> {
    let href = route_href(route)?;
    guard_write_href_async(session, req, &href).await
}

pub async fn guard_write_href_async(
    session: &mut SessionState,
    req: &WebDavRequest<'_>,
    href: &str,
) -> Option<WebDavReply> {
    let if_header = req.header("if");
    let now = now_unix();
    let mut blocking = false;
    visit_active_locks_async(session, |l| {
        if !l.is_expired(now) && l.applies_to(href) && !if_submits_token(if_header, &l.token) {
            blocking = true;
            false
        } else {
            true
        }
    })
    .await;
    blocking.then(|| {
        WebDavReply::bytes(
            423,
            "application/xml; charset=utf-8",
            xml::lock_token_submitted_error().into_bytes(),
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(token: &str, href: &str, scope: &str, depth: &str) -> LockRecord {
        LockRecord {
            token: token.into(),
            resource_href: href.into(),
            scope: scope.into(),
            depth: depth.into(),
            owner_xml: "me".into(),
            timeout_seconds: 3600,
            expires_at: now_unix() + 3600,
            principal: "alice".into(),
        }
    }

    #[test]
    fn record_round_trips_through_the_encoded_store() {
        let r = rec("urn:uuid:1", "/c/k", "exclusive", "0");
        let decoded = LockRecord::decode(r.encode().as_bytes()).unwrap();
        assert_eq!(decoded, r);
    }

    #[test]
    fn owner_newlines_survive_encoding() {
        let mut r = rec("urn:uuid:2", "/c/k", "shared", "infinity");
        r.owner_xml = "line1\nline2".into();
        assert_eq!(LockRecord::decode(r.encode().as_bytes()).unwrap(), r);
    }

    #[test]
    fn conflict_matrix_scope_semantics() {
        assert!(rec("t", "/c/k", "exclusive", "0").is_exclusive());
        assert!(!rec("t", "/c/k", "shared", "0").is_exclusive());
    }

    #[test]
    fn depth_infinity_lock_covers_descendants() {
        let l = rec("t", "/c/", "exclusive", "infinity");
        assert!(l.applies_to("/c/"));
        assert!(l.applies_to("/c/a/b"));
        assert!(!l.applies_to("/d/"));
        let depth0 = rec("t", "/c/k", "exclusive", "0");
        assert!(depth0.applies_to("/c/k"));
        assert!(!depth0.applies_to("/c/k/child"));
    }

    #[test]
    fn timeout_parsing_and_clamping() {
        assert_eq!(parse_timeout(None, 3600, 604_800), 3600);
        assert_eq!(parse_timeout(Some("Second-120"), 3600, 604_800), 120);
        assert_eq!(parse_timeout(Some("Infinite"), 3600, 604_800), 604_800);
        assert_eq!(parse_timeout(Some("Second-9999999"), 3600, 604_800), 604_800);
        assert_eq!(parse_timeout(Some("Second-0"), 3600, 604_800), 0);
    }

    #[test]
    fn if_header_tokens_and_negation() {
        let toks = parse_if_tokens("(<urn:uuid:abc>) (Not <urn:uuid:def> <urn:uuid:ghi>)");
        assert!(toks.contains(&("urn:uuid:abc".to_string(), false)));
        assert!(toks.contains(&("urn:uuid:def".to_string(), true)));
        assert!(toks.contains(&("urn:uuid:ghi".to_string(), false)));
        assert!(if_submits_token(Some("(<urn:uuid:abc>)"), "urn:uuid:abc"));
        assert!(!if_submits_token(Some("(Not <urn:uuid:abc>)"), "urn:uuid:abc"));
        assert!(!if_submits_token(None, "urn:uuid:abc"));
    }

    #[test]
    fn parses_lockinfo_scope_and_owner() {
        let req = parse_lockinfo(
            br#"<D:lockinfo xmlns:D="DAV:"><D:lockscope><D:shared/></D:lockscope><D:locktype><D:write/></D:locktype><D:owner>tester</D:owner></D:lockinfo>"#,
        )
        .unwrap();
        assert_eq!(req.scope, "shared");
        assert_eq!(req.owner_xml, "tester");
    }
}
