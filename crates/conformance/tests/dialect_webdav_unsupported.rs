//! 022 T069 (US10) — the explicit unsupported surface (Suite A).
//!
//! Every capability outside the product ceiling returns an RFC-shaped refusal
//! naming the method/report/capability, and nothing is a silent `200`: the
//! Unsupported-by-design rows (ACL, versioning/DeltaV, `SEARCH`, CalDAV/CardDAV,
//! `BIND`), `OPTIONS` advertises `DAV: 1, 2` only, no lock-manager API surface is
//! exposed, non-HTTP (WebSocket) transports are refused rather than upgraded, and
//! the NYI placeholders (non-type `REPORT`, `qop=auth-int`) name the capability
//! (FR-004/FR-005; US10 sc.1–5; SC-002; [contracts/errors.md]).

mod support;

use support::webdav_live::{Response, WebDavLab, boot_webdav, demo_basic_header};

async fn call(
    lab: &WebDavLab,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> Response {
    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\n");
    req.push_str(demo_basic_header());
    req.push_str("\r\n");
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str(&format!("Content-Length: {}\r\n\r\n", body.len()));
    req.push_str(std::str::from_utf8(body).expect("utf-8 body"));
    lab.request(&req).await
}

const ALLPROP: &[u8] =
    br#"<?xml version="1.0" encoding="utf-8"?><D:propfind xmlns:D="DAV:"><D:allprop/></D:propfind>"#;

const EXCLUSIVE: &[u8] = br#"<?xml version="1.0" encoding="utf-8"?>
<D:lockinfo xmlns:D="DAV:"><D:lockscope><D:exclusive/></D:lockscope><D:locktype><D:write/></D:locktype><D:owner>u</D:owner></D:lockinfo>"#;

/// US10 sc.1/2: every Unsupported-by-design method is refused with a stable code
/// naming the verb; nothing falls through to CRUD or a silent `200`.
#[tokio::test]
async fn unsupported_methods_are_refused_naming_them() {
    let lab = boot_webdav("demo").await;

    for verb in ["ACL", "VERSIONING", "SEARCH", "CALDAV", "CARDDAV", "BIND"] {
        let resp = call(&lab, verb, "/", &[], b"").await;
        assert_eq!(
            resp.status, 403,
            "{verb} must be refused: {} {}",
            resp.status, resp.reason
        );
        let text = resp.text();
        assert!(
            text.contains("compat_must_not"),
            "{verb} refusal carries the stable code: {text}"
        );
        assert!(text.contains(verb), "{verb} refusal must name the verb: {text}");
    }

    // A CalDAV collection-create (`MKCALENDAR`) is a valid HTTP method but not a
    // WebDAV capability this product serves: the single classify gate refuses it
    // with the stable code, naming the verb, before any routing/CRUD fallback.
    let mkcal = call(&lab, "MKCALENDAR", "/cal", &[], b"").await;
    assert_eq!(mkcal.status, 403, "MKCALENDAR: {} {}", mkcal.status, mkcal.reason);
    assert!(mkcal.text().contains("compat_must_not"), "{}", mkcal.text());
    assert!(mkcal.text().contains("MKCALENDAR"), "{}", mkcal.text());

    lab.stop();
}

/// US10 sc.2/SC-002: `OPTIONS` claims `DAV: 1, 2` only (never class 3) and
/// advertises exactly the documented WebDAV method set — no lock-manager verb.
#[tokio::test]
async fn options_advertises_class_1_and_2_only() {
    let lab = boot_webdav("demo").await;

    let resp = call(&lab, "OPTIONS", "/", &[], b"").await;
    assert_eq!(resp.status, 200, "OPTIONS: {}", resp.reason);
    assert_eq!(resp.header("dav"), Some("1, 2"), "DAV must be class 1+2 only");
    let dav = resp.header("dav").unwrap_or("");
    assert!(!dav.contains('3'), "no class-3 claim: {dav}");
    assert_eq!(resp.header("ms-author-via"), Some("DAV"));

    let allow = resp.header("allow").expect("Allow header").to_string();
    for m in [
        "OPTIONS", "GET", "HEAD", "PUT", "DELETE", "PROPFIND", "PROPPATCH", "MKCOL", "COPY", "MOVE",
        "LOCK", "UNLOCK", "REPORT",
    ] {
        assert!(allow.contains(m), "Allow must list {m}: {allow}");
    }
    assert!(!allow.contains("ACL"), "no ACL verb in Allow: {allow}");

    lab.stop();
}

/// US10 sc.2/4: a `REPORT` that is not a SpaceStorage type op is refused with
/// `<D:supported-report/>` naming the report (DeltaV and NYI reports alike).
#[tokio::test]
async fn non_type_reports_are_refused_naming_them() {
    let lab = boot_webdav("demo").await;
    assert_eq!(call(&lab, "MKCOL", "/rep", &[], b"").await.status, 201);

    for report in ["expand-property", "version-tree"] {
        let body = format!(
            r#"<?xml version="1.0"?><D:{report} xmlns:D="DAV:"/>"#
        );
        let resp = call(&lab, "REPORT", "/rep", &[], body.as_bytes()).await;
        assert_eq!(
            resp.status, 403,
            "REPORT {report}: {} {}",
            resp.status, resp.reason
        );
        let text = resp.text();
        assert!(text.contains("<D:supported-report/>"), "{text}");
        assert!(text.contains(report), "refusal must name {report}: {text}");
    }

    lab.stop();
}

/// US10 sc.1: an unimplemented access-control property is a `404` propstat (the
/// RFC 4918 refusal for a missing named property), never a `200`.
#[tokio::test]
async fn access_control_property_is_not_a_200() {
    let lab = boot_webdav("demo").await;
    assert_eq!(call(&lab, "MKCOL", "/acp", &[], b"").await.status, 201);

    let body = br#"<?xml version="1.0"?><D:propfind xmlns:D="DAV:"><D:prop><D:access-control/></D:prop></D:propfind>"#;
    let resp = call(&lab, "PROPFIND", "/acp", &[("Depth", "0")], body).await;
    assert_eq!(resp.status, 207, "PROPFIND: {} {}", resp.status, resp.reason);
    let text = resp.text();
    assert!(text.contains("<D:access-control/>"), "names the property: {text}");
    assert!(text.contains("404 Not Found"), "must be a 404 propstat: {text}");

    lab.stop();
}

/// US10 sc.3: a WebSocket / non-HTTP transport upgrade is refused (`501`), never
/// silently served as a long-lived HTTP/1.1 connection.
#[tokio::test]
async fn websocket_upgrade_is_refused_not_upgraded() {
    let lab = boot_webdav("demo").await;

    let resp = call(
        &lab,
        "GET",
        "/",
        &[("Upgrade", "websocket"), ("Connection", "Upgrade")],
        b"",
    )
    .await;
    assert_ne!(resp.status, 101, "must not switch protocols: {}", resp.reason);
    assert_eq!(resp.status, 501, "WebSocket upgrade: {} {}", resp.status, resp.reason);
    assert_eq!(
        resp.header("x-spacestorage-error"),
        Some("not_supported"),
        "{}",
        resp.headers_text()
    );
    assert_eq!(
        resp.header("x-spacestorage-capability"),
        Some("websocket"),
        "{}",
        resp.headers_text()
    );

    lab.stop();
}

/// US10 sc.3: the only lock surface is WebDAV `LOCK`/`UNLOCK`; the hidden
/// `.webdav_locks` store is never listed and exposes no separate API.
#[tokio::test]
async fn no_lock_manager_surface_is_exposed() {
    let lab = boot_webdav("demo").await;
    assert_eq!(call(&lab, "MKCOL", "/lms", &[], b"").await.status, 201);
    assert_eq!(call(&lab, "PUT", "/lms/f", &[], b"x").await.status, 201);
    let lock = call(&lab, "LOCK", "/lms/f", &[("Timeout", "Second-3600")], EXCLUSIVE).await;
    assert_eq!(lock.status, 200, "LOCK: {} {}", lock.status, lock.reason);

    // The lock store exists but is hidden from the namespace-root listing.
    let pf = call(&lab, "PROPFIND", "/", &[("Depth", "1")], ALLPROP).await;
    assert_eq!(pf.status, 207, "PROPFIND /: {}", pf.reason);
    let text = pf.text();
    assert!(
        !text.contains(".webdav_locks"),
        "the lock store must never be listed: {text}"
    );
    // The visible resource still reports its lock through PROPFIND, not a
    // separate endpoint.
    let own = call(&lab, "PROPFIND", "/lms/f", &[("Depth", "0")], ALLPROP).await;
    assert!(own.text().contains("<D:lockdiscovery>"), "{}", own.text());

    lab.stop();
}

/// US10 sc.4: the Digest `qop=auth-int` NYI placeholder is a documented `501`
/// naming the capability, never a silent success.
#[tokio::test]
async fn qop_auth_int_is_a_placeholder_not_silent_success() {
    let lab = boot_webdav("demo").await;

    let mut req = String::from("GET /x HTTP/1.1\r\nHost: localhost\r\n");
    req.push_str(
        r#"Authorization: Digest username="demo", realm="SpaceStorage", nonce="n", uri="/x", response="deadbeef", qop=auth-int, nc=00000001, cnonce="c""#,
    );
    req.push_str("\r\nContent-Length: 0\r\n\r\n");
    let resp = lab.request(&req).await;

    assert_ne!(resp.status, 200, "auth-int must not silently succeed");
    assert_eq!(resp.status, 501, "auth-int: {} {}", resp.status, resp.reason);
    assert_eq!(
        resp.header("x-spacestorage-error"),
        Some("not_implemented"),
        "{}",
        resp.headers_text()
    );
    assert_eq!(
        resp.header("x-spacestorage-capability"),
        Some("digest-qop-auth-int"),
        "placeholder must name the capability: {}",
        resp.headers_text()
    );

    lab.stop();
}
