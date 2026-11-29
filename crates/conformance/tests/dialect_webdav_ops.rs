//! 022 T018/T020 — WebDAV US1 core resource CRUD and collections (Suite A).
//!
//! Live HTTP against the real `WebDavHandler` over one namespace-bound demo
//! credential: `OPTIONS`/`MKCOL`/`PUT`/`GET`/`HEAD`/`DELETE`/`PROPFIND`,
//! intermediate-collection synthesis, marker collections, `Depth: infinity`
//! container delete, and the `409` non-empty-without-depth refusal (US1 sc.1–7;
//! FR-002/021–027). Every successful write is read back with SHA256 (DoD 4).

mod support;

use spacestorage_compat::{LimitServices, Limits, SessionCounters};
use std::sync::Arc;
use support::webdav_live::{
    boot_webdav_with_limits, demo_basic_header, sha256_record_and_verify, WebDavLab,
};

/// One request on a fresh connection, always authenticated as the demo
/// namespace-bound credential (bodies are UTF-8 in these cases).
async fn call(
    lab: &WebDavLab,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> support::webdav_live::Response {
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

#[tokio::test]
async fn options_advertises_class_1_and_2_and_requires_auth() {
    let lab = support::webdav_live::boot_webdav("demo").await;

    let opts = call(&lab, "OPTIONS", "/", &[], b"").await;
    assert_eq!(opts.status, 200, "OPTIONS / status");
    assert_eq!(opts.header("dav"), Some("1, 2"));
    assert_eq!(opts.header("ms-author-via"), Some("DAV"));
    let allow = opts.header("allow").expect("Allow header");
    for m in [
        "OPTIONS", "GET", "HEAD", "PUT", "DELETE", "PROPFIND", "PROPPATCH", "MKCOL", "COPY", "MOVE",
        "LOCK", "UNLOCK", "REPORT",
    ] {
        assert!(allow.contains(m), "Allow must advertise {m}: {allow}");
    }

    // US1 sc.1: when the entrypoint requires auth, an unauthenticated OPTIONS is
    // refused with 401.
    let unauth = lab
        .request("OPTIONS / HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\n\r\n")
        .await;
    assert_eq!(unauth.status, 401, "unauthenticated OPTIONS must be 401");

    lab.stop();
}

#[tokio::test]
async fn mkcol_put_get_head_delete_round_trip_sha256() {
    let lab = support::webdav_live::boot_webdav("demo").await;

    let mk = call(&lab, "MKCOL", "/davc", &[], b"").await;
    assert_eq!(mk.status, 201, "MKCOL /davc: {}", mk.reason);

    // MKCOL on an existing collection → 405 (FR-026).
    let again = call(&lab, "MKCOL", "/davc", &[], b"").await;
    assert_eq!(again.status, 405, "MKCOL on an existing collection");

    let body = b"hello webdav \xE2\x9C\x93";
    let put = call(
        &lab,
        "PUT",
        "/davc/hello.txt",
        &[("Content-Type", "text/plain")],
        body,
    )
    .await;
    assert_eq!(put.status, 201, "PUT new resource: {}", put.reason);

    let got = call(&lab, "GET", "/davc/hello.txt", &[], b"").await;
    assert_eq!(got.status, 200, "GET resource");
    assert_eq!(&got.body, body, "GET body equals PUT body");
    sha256_record_and_verify(body, &got.body);
    assert_eq!(got.header("content-type"), Some("text/plain"));

    let head = call(&lab, "HEAD", "/davc/hello.txt", &[], b"").await;
    assert_eq!(head.status, 200, "HEAD resource");
    assert!(head.body.is_empty(), "HEAD carries no body");
    // HEAD reports the same live headers as GET (FR-023).
    for h in ["etag", "content-length", "content-type", "last-modified"] {
        assert_eq!(
            head.header(h),
            got.header(h),
            "HEAD/GET {h} must match"
        );
        assert!(head.header(h).is_some(), "HEAD must emit {h}");
    }
    let cl = body.len().to_string();
    assert_eq!(head.header("content-length"), Some(cl.as_str()));

    // Overwrite is atomic last-writer-wins (FR-023).
    let body2 = b"second writer";
    let put2 = call(&lab, "PUT", "/davc/hello.txt", &[], body2).await;
    assert_eq!(put2.status, 204, "overwrite existing resource: {}", put2.reason);
    let got2 = call(&lab, "GET", "/davc/hello.txt", &[], b"").await;
    assert_eq!(&got2.body, body2, "overwrite is last-writer-wins");
    sha256_record_and_verify(body2, &got2.body);

    let del = call(&lab, "DELETE", "/davc/hello.txt", &[], b"").await;
    assert_eq!(del.status, 204, "DELETE resource");
    let gone = call(&lab, "GET", "/davc/hello.txt", &[], b"").await;
    assert_eq!(gone.status, 404, "deleted resource is gone");

    lab.stop();
}

#[tokio::test]
async fn intermediate_collections_are_synthesized() {
    let lab = support::webdav_live::boot_webdav("demo").await;

    assert_eq!(call(&lab, "MKCOL", "/davsyn", &[], b"").await.status, 201);
    let put = call(&lab, "PUT", "/davsyn/a/b/c", &[], b"deep").await;
    assert_eq!(put.status, 201, "PUT nested resource: {}", put.reason);

    // Depth 1 at the container root synthesizes `a/`.
    let root = call(&lab, "PROPFIND", "/davsyn", &[("Depth", "1")], b"").await;
    assert_eq!(root.status, 207, "PROPFIND container Depth 1");
    assert!(root.text().contains("/davsyn/a/"), "{}", root.text());
    assert!(
        root.text().contains("<D:collection/>"),
        "synthesized member is a collection: {}",
        root.text()
    );

    // Depth 1 at `a` synthesizes `a/b/`.
    let a = call(&lab, "PROPFIND", "/davsyn/a", &[("Depth", "1")], b"").await;
    assert_eq!(a.status, 207);
    assert!(a.text().contains("/davsyn/a/b/"), "{}", a.text());

    // Depth 1 at `a/b` reaches the object.
    let ab = call(&lab, "PROPFIND", "/davsyn/a/b", &[("Depth", "1")], b"").await;
    assert_eq!(ab.status, 207);
    assert!(ab.text().contains("/davsyn/a/b/c"), "{}", ab.text());

    // Depth 0 does not descend.
    let zero = call(&lab, "PROPFIND", "/davsyn", &[("Depth", "0")], b"").await;
    assert_eq!(zero.status, 207);
    assert!(
        !zero.text().contains("/davsyn/a/"),
        "Depth 0 must not list members: {}",
        zero.text()
    );

    lab.stop();
}

#[tokio::test]
async fn mkcol_marker_persists_empty_collection() {
    let lab = support::webdav_live::boot_webdav("demo").await;

    assert_eq!(call(&lab, "MKCOL", "/davm", &[], b"").await.status, 201);
    let mk = call(&lab, "MKCOL", "/davm/empty", &[], b"").await;
    assert_eq!(mk.status, 201, "in-container MKCOL: {}", mk.reason);

    let list = call(&lab, "PROPFIND", "/davm", &[("Depth", "1")], b"").await;
    assert_eq!(list.status, 207);
    assert!(
        list.text().contains("/davm/empty/"),
        "marker collection persists in the listing: {}",
        list.text()
    );

    // The marker-collection itself is addressable at Depth 0.
    let self0 = call(&lab, "PROPFIND", "/davm/empty", &[("Depth", "0")], b"").await;
    assert_eq!(self0.status, 207, "marker collection PROPFIND");

    lab.stop();
}

#[tokio::test]
async fn collection_delete_requires_depth_and_removes_subtree() {
    let lab = support::webdav_live::boot_webdav("demo").await;

    assert_eq!(call(&lab, "MKCOL", "/davd", &[], b"").await.status, 201);
    assert_eq!(call(&lab, "PUT", "/davd/a/b/c", &[], b"x").await.status, 201);
    assert_eq!(call(&lab, "MKCOL", "/davd/empty", &[], b"").await.status, 201);

    // Non-empty collection without the required depth → 409, nothing removed.
    let refusal = call(&lab, "DELETE", "/davd", &[], b"").await;
    assert_eq!(
        refusal.status, 409,
        "non-empty collection without Depth: infinity must be refused"
    );
    assert_eq!(
        call(&lab, "PROPFIND", "/davd", &[("Depth", "0")], b"").await.status,
        207,
        "refused delete must not drop the container"
    );

    // Depth: infinity removes contained resources and the container.
    let del = call(&lab, "DELETE", "/davd", &[("Depth", "infinity")], b"").await;
    assert_eq!(del.status, 204, "collection DELETE Depth: infinity: {}", del.reason);
    assert_eq!(
        call(&lab, "PROPFIND", "/davd", &[("Depth", "0")], b"").await.status,
        404,
        "container is gone after Depth: infinity delete"
    );

    lab.stop();
}

#[tokio::test]
async fn put_without_preexisting_container_creates_listable_parents() {
    let lab = support::webdav_live::boot_webdav("demo").await;

    // No MKCOL first: intermediate collections are synthesized, the container is
    // created on demand (FR-022).
    let put = call(&lab, "PUT", "/davn/deep/path/file.txt", &[], b"data").await;
    assert_eq!(put.status, 201, "PUT with no pre-existing container: {}", put.reason);

    let root = call(&lab, "PROPFIND", "/davn", &[("Depth", "1")], b"").await;
    assert_eq!(root.status, 207);
    assert!(root.text().contains("/davn/deep/"), "{}", root.text());

    let deep = call(&lab, "PROPFIND", "/davn/deep", &[("Depth", "1")], b"").await;
    assert_eq!(deep.status, 207);
    assert!(deep.text().contains("/davn/deep/path/"), "{}", deep.text());

    lab.stop();
}

/// US7 limits (T054): a tight `max_key`/`max_value` refuses with a named
/// `limit_exceeded` and publishes nothing; the `webdav-limits-raised.conf`
/// values permit a `> CHUNK_WINDOW` streaming write read back with SHA256
/// (FR-020/023; `015` `limits.*`; [contracts/config-directives.md] §Limits).
#[tokio::test]
async fn limits_max_key_and_max_value_refuse_then_raised_limits_permit_large_write() {
    // --- tight limits: named `limit_exceeded`, no partial publish -------------
    let mut tight = Limits::default();
    tight.max_key = 4;
    tight.max_value = 8;
    let lab = boot_webdav_with_limits(
        "demo",
        LimitServices::with_fixed(Arc::new(SessionCounters::new()), tight),
    )
    .await;

    // A key longer than `max_key` → 413 naming the `key` limit.
    let long_key = call(&lab, "PUT", "/lvk/toolongkey", &[], b"x").await;
    assert_eq!(long_key.status, 413, "over max_key: {}", long_key.reason);
    assert!(long_key.text().contains("limit_exceeded"), "{}", long_key.text());
    assert!(long_key.text().contains("limit:key"), "{}", long_key.text());

    // A key within `max_key` but a body over `max_value` → 413 naming `value`.
    let over = [b'z'; 9];
    let too_big = call(&lab, "PUT", "/lvk/ok", &[], &over).await;
    assert_eq!(too_big.status, 413, "over max_value: {}", too_big.reason);
    assert!(too_big.text().contains("limit_exceeded"), "{}", too_big.text());
    assert!(too_big.text().contains("limit:value"), "{}", too_big.text());
    // The refused write never published an object.
    assert_eq!(
        call(&lab, "GET", "/lvk/ok", &[], b"").await.status,
        404,
        "a limit refusal must not publish a partial object"
    );
    lab.stop();

    // --- raised limits (the fixture values) permit the large write ------------
    let fixture = include_str!(
        "../../../specs/022-webdav-protocol/contracts/fixtures/webdav-limits-raised.conf"
    );
    assert!(fixture.contains("max_value 1GiB"), "{fixture}");
    assert!(fixture.contains("max_key 4KiB"), "{fixture}");
    let mut raised = Limits::default();
    raised.max_value = 1024 * 1024 * 1024;
    raised.max_key = 4 * 1024;
    let lab = boot_webdav_with_limits(
        "demo",
        LimitServices::with_fixed(Arc::new(SessionCounters::new()), raised),
    )
    .await;

    // > CHUNK_WINDOW (64 KiB) exercises the staged streaming commit path; the
    // read-back must equal the written bytes (DoD 4).
    let big = vec![b'a'; 65 * 1024];
    let put = call(&lab, "PUT", "/lvkbig/large.bin", &[], &big).await;
    assert_eq!(put.status, 201, "raised limits permit the large write: {}", put.reason);
    let got = call(&lab, "GET", "/lvkbig/large.bin", &[], b"").await;
    assert_eq!(got.status, 200, "GET the streamed large object");
    assert_eq!(got.body.len(), big.len(), "streamed size matches");
    sha256_record_and_verify(&big, &got.body);
    lab.stop();
}

/// US7 limits (T054): a per-principal connection cap refuses a second live
/// connection with a named `connections_principal` refusal, never a hang
/// (`015` `limits.max_connections_per_principal`;
/// [contracts/config-directives.md] §Limits).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn principal_connection_cap_refuses_second_connection() {
    let mut lim = Limits::default();
    lim.max_connections_per_principal = 1;
    let lab = boot_webdav_with_limits(
        "demo",
        LimitServices::with_fixed(Arc::new(SessionCounters::new()), lim),
    )
    .await;

    // The first authenticated connection holds the single principal slot.
    let mut first = lab.client().await;
    let ok = first
        .send(&format!(
            "OPTIONS / HTTP/1.1\r\nHost: localhost\r\n{}\r\nContent-Length: 0\r\nConnection: keep-alive\r\n\r\n",
            demo_basic_header()
        ))
        .await;
    assert_eq!(ok.status, 200, "first connection admitted: {}", ok.reason);

    // A second authenticated connection exceeds the cap: `429`, naming the limit.
    let mut second = lab.client().await;
    let refused = second
        .send(&format!(
            "OPTIONS / HTTP/1.1\r\nHost: localhost\r\n{}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            demo_basic_header()
        ))
        .await;
    assert_eq!(refused.status, 429, "second connection refused: {}", refused.reason);
    assert!(
        refused.text().contains("connections_principal"),
        "connection refusal names the limit: {}",
        refused.text()
    );
    lab.stop();
}
