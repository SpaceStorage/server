//! 022 T011/T042/T043/T044 — WebDAV authentication, namespace isolation, and
//! query-option threading (Suite A, US5).
//!
//! Live HTTP against the real `WebDavHandler`:
//!
//! - **T011** (`unbound_credential_refused_before_data_access`): a credential
//!   with no namespace binding is refused at authentication (`401`) with no
//!   session and no data access (FR-006/FR-071; US5 sc.1).
//! - **T042**: Basic success; Digest `qop=auth` success; wrong password `401`;
//!   unauthenticated `401` with **both** `WWW-Authenticate` challenges; a valid
//!   credential without `WRITE` → `403` on `PUT` (FR-070–FR-072; US5 sc.4,5,7);
//!   `qop=auth-int` → `501` naming the capability (T048).
//! - **T043**: two namespaces with a same-named container are isolated on one
//!   handler and no namespace token appears in names (FR-007/008/084; US5 sc.2,3).
//! - **T044**: quorum/timeout/session headers thread into `QueryOptions` and the
//!   applied values are echoed (FR-009; US5 sc.6).

mod support;

use std::sync::Arc;

use spacestorage_authz::Verb;
use spacestorage_handler_webdav::{WebDavCredential, WebDavCredentialStore};
use support::webdav_live::{
    Response, WebDavLab, basic_header, boot_webdav, boot_webdav_with_credentials,
    demo_basic_header, digest_header, nonce_from_challenge,
};

/// The default `protocols.webdav.realm` (never the directive-name literal).
const REALM: &str = "SpaceStorage";

/// Build one request from an explicit authorization/option header list.
fn request(method: &str, path: &str, headers: &[String], body: &[u8]) -> String {
    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\n");
    for line in headers {
        req.push_str(line);
        req.push_str("\r\n");
    }
    req.push_str(&format!("Content-Length: {}\r\n\r\n", body.len()));
    req.push_str(std::str::from_utf8(body).unwrap_or(""));
    req
}

/// One authenticated request on a fresh connection (demo Basic credential).
async fn demo_call(lab: &WebDavLab, method: &str, path: &str, body: &[u8]) -> Response {
    lab.request(&request(method, path, &[demo_basic_header().to_string()], body))
        .await
}

#[tokio::test]
async fn unbound_credential_refused_before_data_access() {
    let lab = boot_webdav("demo").await;

    let req = format!(
        "PROPFIND / HTTP/1.1\r\nHost: localhost\r\n\
         X-SpaceStorage-Demo-Auth: demo\r\n\
         X-SpaceStorage-Unbound-Test: 1\r\n\
         {}\r\n\
         Content-Length: 0\r\nConnection: close\r\n\r\n",
        demo_basic_header()
    );
    let resp = lab.request(&req).await;

    assert_eq!(
        resp.status,
        401,
        "unbound credential must be refused at authentication before any data \
         access; got {} {}",
        resp.status,
        resp.reason
    );
    // Refusal must not have performed a listing: no Multi-Status body.
    assert!(
        !resp.text().contains("multistatus"),
        "no data-access response may be produced for an unbound credential"
    );

    lab.stop();
}

#[tokio::test]
async fn basic_digest_and_wrong_password_paths() {
    let lab = boot_webdav("demo").await;

    // Basic success.
    let ok = demo_call(&lab, "PROPFIND", "/", b"").await;
    assert_eq!(ok.status, 207, "Basic demo credential must list the namespace");

    // Unauthenticated → 401 with both challenges.
    let unauth = lab.request(&request("GET", "/", &[], b"")).await;
    assert_eq!(unauth.status, 401);
    let challenges = unauth.header_values("www-authenticate");
    assert!(
        challenges.iter().any(|c| c.starts_with("Basic")),
        "Basic challenge present: {challenges:?}"
    );
    assert!(
        challenges.iter().any(|c| c.starts_with("Digest")),
        "Digest challenge present: {challenges:?}"
    );

    // Wrong password → 401.
    let bad = lab
        .request(&request(
            "PROPFIND",
            "/",
            &[basic_header("demo", "wrong")],
            b"",
        ))
        .await;
    assert_eq!(bad.status, 401, "wrong password must be 401");

    // Digest qop=auth success on one keep-alive connection (the nonce is
    // per-connection, so the challenge and the digest request share a socket).
    let mut client = lab.client().await;
    let first = client.send(&request("PROPFIND", "/", &[], b"")).await;
    assert_eq!(first.status, 401);
    let nonce = nonce_from_challenge(&first);
    let digest = digest_header("demo", "demo", REALM, "PROPFIND", "/", &nonce, "00000001", "abc123");
    let second = client.send(&request("PROPFIND", "/", &[digest.clone()], b"")).await;
    assert_eq!(second.status, 207, "Digest qop=auth must authenticate");

    // A replayed (non-increasing) `nc` on the same connection is refused with a
    // fresh `401` challenge (monotonic nc; T045).
    let replay = client.send(&request("PROPFIND", "/", &[digest], b"")).await;
    assert_eq!(replay.status, 401, "a replayed nc must be refused");

    // `qop=auth-int` is a documented Not-yet-implemented placeholder (T048).
    let mut client = lab.client().await;
    let challenge = client.send(&request("PROPFIND", "/", &[], b"")).await;
    let nonce = nonce_from_challenge(&challenge);
    let auth_int = format!(
        r#"Authorization: Digest username="demo", realm="{REALM}", nonce="{nonce}", uri="/", response="deadbeef", algorithm=MD5, qop=auth-int, nc=00000001, cnonce="x""#
    );
    let auth_int = client.send(&request("PROPFIND", "/", &[auth_int], b"")).await;
    assert_eq!(auth_int.status, 501, "qop=auth-int must be honestly 501");
    assert_eq!(
        auth_int.header("x-spacestorage-capability"),
        Some("digest-qop-auth-int"),
        "the placeholder must name the capability"
    );

    lab.stop();
}

#[tokio::test]
async fn valid_read_only_credential_is_forbidden_to_write() {
    let store = Arc::new(WebDavCredentialStore::new());
    store.insert(WebDavCredential::new(
        "reader",
        "reader",
        Some("demo".into()),
        Verb::READ,
        &[REALM],
    ));
    let lab = boot_webdav_with_credentials("demo", Arc::clone(&store)).await;

    let read = lab
        .request(&request("PROPFIND", "/", &[basic_header("reader", "reader")], b""))
        .await;
    assert_eq!(read.status, 207, "READ grant allows PROPFIND");

    let write = lab
        .request(&request("PUT", "/box/f", &[basic_header("reader", "reader")], b"hi"))
        .await;
    assert_eq!(write.status, 403, "WRITE is required for PUT");
    assert!(
        !write.text().contains("multistatus"),
        "a refused write must not produce a data response"
    );

    lab.stop();
}

#[tokio::test]
async fn two_namespaces_are_isolated_on_one_handler() {
    let store = Arc::new(WebDavCredentialStore::new());
    store.insert(WebDavCredential::new(
        "n1",
        "p1",
        Some("ns1".into()),
        Verb::IMPLICIT_TENANT,
        &[REALM],
    ));
    store.insert(WebDavCredential::new(
        "n2",
        "p2",
        Some("ns2".into()),
        Verb::IMPLICIT_TENANT,
        &[REALM],
    ));
    let lab = boot_webdav_with_credentials("demo", Arc::clone(&store)).await;

    let n1 = |line: &str| vec![line.to_string()];
    let h1 = basic_header("n1", "p1");
    let h2 = basic_header("n2", "p2");

    // The same container display name exists independently in two namespaces.
    assert_eq!(
        lab.request(&request("MKCOL", "/shared", &n1(&h1), b"")).await.status,
        201
    );
    assert_eq!(
        lab.request(&request("PUT", "/shared/one", &n1(&h1), b"N1")).await.status,
        201
    );
    assert_eq!(
        lab.request(&request("MKCOL", "/shared", &n1(&h2), b"")).await.status,
        201
    );
    assert_eq!(
        lab.request(&request("PUT", "/shared/two", &n1(&h2), b"N2")).await.status,
        201
    );

    // Each credential resolves the *same* path to its own object store.
    let n1_one = lab.request(&request("GET", "/shared/one", &n1(&h1), b"")).await;
    assert_eq!(n1_one.status, 200);
    assert_eq!(n1_one.text(), "N1");
    let n1_two = lab.request(&request("GET", "/shared/two", &n1(&h1), b"")).await;
    assert_eq!(n1_two.status, 404, "n1 must not see n2's object");

    let n2_two = lab.request(&request("GET", "/shared/two", &n1(&h2), b"")).await;
    assert_eq!(n2_two.status, 200);
    assert_eq!(n2_two.text(), "N2");
    let n2_one = lab.request(&request("GET", "/shared/one", &n1(&h2), b"")).await;
    assert_eq!(n2_one.status, 404, "n2 must not see n1's object");

    // No namespace token may appear anywhere in a listing.
    let listing = lab.request(&request("PROPFIND", "/", &n1(&h1), b"")).await;
    assert_eq!(listing.status, 207);
    let body = listing.text();
    assert!(
        !body.contains("ns1") && !body.contains("ns2"),
        "no namespace token may appear in names/hrefs: {body}"
    );

    lab.stop();
}

#[tokio::test]
async fn options_headers_thread_into_query_options_and_echo() {
    let lab = boot_webdav("demo").await;

    // Administrator defaults when no option header is present.
    let dflt = demo_call(&lab, "PROPFIND", "/", b"").await;
    assert_eq!(dflt.status, 207);
    assert_eq!(dflt.header("x-spacestorage-applied-quorum"), Some("ONE"));
    assert_eq!(dflt.header("x-spacestorage-applied-timeout"), Some("30s"));
    assert_eq!(
        dflt.header("x-spacestorage-options-source"),
        Some("quorum=builtin;timeout=builtin")
    );

    // Per-request headers win and echo their applied values + provenance.
    let set = request(
        "PROPFIND",
        "/",
        &[
            demo_basic_header().to_string(),
            "X-SpaceStorage-Quorum: QUORUM".to_string(),
            "X-SpaceStorage-Timeout: 5".to_string(),
        ],
        b"",
    );
    let resp = lab.request(&set).await;
    assert_eq!(resp.status, 207);
    assert_eq!(resp.header("x-spacestorage-applied-quorum"), Some("QUORUM"));
    assert_eq!(resp.header("x-spacestorage-applied-timeout"), Some("5s"));
    assert_eq!(
        resp.header("x-spacestorage-options-source"),
        Some("quorum=session;timeout=session")
    );

    // A write-shaped method echoes the write quorum.
    let put = request(
        "PUT",
        "/box/f",
        &[
            demo_basic_header().to_string(),
            "X-SpaceStorage-Quorum: THREE".to_string(),
        ],
        b"hi",
    );
    let put_resp = lab.request(&put).await;
    assert_eq!(put_resp.status, 201);
    assert_eq!(put_resp.header("x-spacestorage-applied-quorum"), Some("THREE"));

    // `X-SpaceStorage-Session` sets connection defaults for later requests; a
    // per-request override applies to that request only (no leak).
    let mut client = lab.client().await;
    let session_default = request(
        "PROPFIND",
        "/",
        &[
            demo_basic_header().to_string(),
            "X-SpaceStorage-Session: quorum=THREE;timeout=7".to_string(),
        ],
        b"",
    );
    let first = client.send(&session_default).await;
    assert_eq!(first.header("x-spacestorage-applied-quorum"), Some("THREE"));
    assert_eq!(first.header("x-spacestorage-applied-timeout"), Some("7s"));

    let plain = request("PROPFIND", "/", &[demo_basic_header().to_string()], b"");
    let second = client.send(&plain).await;
    assert_eq!(
        second.header("x-spacestorage-applied-quorum"),
        Some("THREE"),
        "session default persists on the connection"
    );

    let over = request(
        "PROPFIND",
        "/",
        &[
            demo_basic_header().to_string(),
            "X-SpaceStorage-Quorum: QUORUM".to_string(),
        ],
        b"",
    );
    let third = client.send(&over).await;
    assert_eq!(third.header("x-spacestorage-applied-quorum"), Some("QUORUM"));
    let fourth = client.send(&plain).await;
    assert_eq!(
        fourth.header("x-spacestorage-applied-quorum"),
        Some("THREE"),
        "a per-request override must not leak into the next request"
    );

    lab.stop();
}
