//! 022 T039 — WebDAV US4 `COPY`/`MOVE` with `Depth` and `Overwrite` (Suite A).
//!
//! Live HTTP against the real `WebDavHandler`: `Overwrite: F` onto an existing
//! destination → `412` (destination unchanged), `Overwrite: T` replaces with a
//! faithful body/ETag/`Last-Modified`, collection `Depth` 0 vs infinity, `MOVE`
//! source removal + cross-container within the namespace, a cross-host
//! `Destination` refusal with no data touched, own-descendant `409`, and a
//! partial multi-resource `207` with per-resource status (US4; FR-050–FR-053).

mod support;

use support::webdav_live::{Response, WebDavLab, demo_basic_header};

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

const LOCKINFO: &[u8] = br#"<?xml version="1.0" encoding="utf-8"?>
<D:lockinfo xmlns:D="DAV:"><D:lockscope><D:exclusive/></D:lockscope><D:locktype><D:write/></D:locktype><D:owner>tester</D:owner></D:lockinfo>"#;

#[tokio::test]
async fn copy_overwrite_f_onto_existing_is_412_destination_unchanged() {
    let lab = support::webdav_live::boot_webdav("demo").await;
    assert_eq!(call(&lab, "MKCOL", "/cov", &[], b"").await.status, 201);
    assert_eq!(call(&lab, "PUT", "/cov/src", &[], b"one").await.status, 201);
    assert_eq!(call(&lab, "PUT", "/cov/dst", &[], b"two").await.status, 201);

    let r = call(
        &lab,
        "COPY",
        "/cov/src",
        &[("Destination", "/cov/dst"), ("Overwrite", "F")],
        b"",
    )
    .await;
    assert_eq!(r.status, 412, "Overwrite: F onto existing: {} {}", r.status, r.reason);
    assert_eq!(
        call(&lab, "GET", "/cov/dst", &[], b"").await.body,
        b"two",
        "destination must be unchanged after a 412"
    );

    lab.stop();
}

#[tokio::test]
async fn copy_overwrite_t_replaces_with_matching_body_etag_last_modified() {
    let lab = support::webdav_live::boot_webdav("demo").await;
    assert_eq!(call(&lab, "MKCOL", "/cot", &[], b"").await.status, 201);
    let body = b"copy-me";
    assert_eq!(
        call(&lab, "PUT", "/cot/src", &[("Content-Type", "text/plain")], body)
            .await
            .status,
        201
    );
    let src = call(&lab, "GET", "/cot/src", &[], b"").await;
    let src_etag = src.header("etag").expect("src etag").to_string();
    let src_lm = src.header("last-modified").expect("src last-modified").to_string();

    assert_eq!(call(&lab, "PUT", "/cot/dst", &[], b"old").await.status, 201);
    let r = call(
        &lab,
        "COPY",
        "/cot/src",
        &[("Destination", "/cot/dst"), ("Overwrite", "T")],
        b"",
    )
    .await;
    assert!(r.status == 204 || r.status == 201, "Overwrite: T: {} {}", r.status, r.reason);

    let dst = call(&lab, "GET", "/cot/dst", &[], b"").await;
    assert_eq!(dst.body, body, "body must match the source");
    assert_eq!(dst.header("etag"), Some(src_etag.as_str()), "ETag must match");
    assert_eq!(
        dst.header("last-modified"),
        Some(src_lm.as_str()),
        "Last-Modified must match"
    );
    assert_eq!(dst.header("content-type"), Some("text/plain"));

    lab.stop();
}

#[tokio::test]
async fn collection_copy_depth_infinity_copies_descendants_depth_zero_does_not() {
    let lab = support::webdav_live::boot_webdav("demo").await;
    assert_eq!(call(&lab, "MKCOL", "/ccp", &[], b"").await.status, 201);
    assert_eq!(call(&lab, "MKCOL", "/ccp/src", &[], b"").await.status, 201);
    assert_eq!(call(&lab, "PUT", "/ccp/src/a", &[], b"A").await.status, 201);
    assert_eq!(call(&lab, "PUT", "/ccp/src/sub/b", &[], b"B").await.status, 201);

    // Depth 0: the collection only, no descendants.
    let d0 = call(
        &lab,
        "COPY",
        "/ccp/src/",
        &[("Destination", "/ccp/dst0/"), ("Depth", "0")],
        b"",
    )
    .await;
    assert!(d0.status == 201 || d0.status == 204, "Depth 0 copy: {} {}", d0.status, d0.reason);
    assert_eq!(
        call(&lab, "GET", "/ccp/dst0/a", &[], b"").await.status,
        404,
        "Depth 0 must not copy descendants"
    );
    // The empty destination collection itself exists and lists.
    assert_eq!(
        call(&lab, "PROPFIND", "/ccp/dst0/", &[("Depth", "0")], b"").await.status,
        207
    );

    // Depth infinity: descendants copied.
    let dn = call(
        &lab,
        "COPY",
        "/ccp/src/",
        &[("Destination", "/ccp/dstN/"), ("Depth", "infinity")],
        b"",
    )
    .await;
    assert!(dn.status == 201 || dn.status == 204, "Depth infinity copy: {} {}", dn.status, dn.reason);
    assert_eq!(call(&lab, "GET", "/ccp/dstN/a", &[], b"").await.body, b"A");
    assert_eq!(call(&lab, "GET", "/ccp/dstN/sub/b", &[], b"").await.body, b"B");

    lab.stop();
}

#[tokio::test]
async fn move_removes_source_and_allows_cross_container() {
    let lab = support::webdav_live::boot_webdav("demo").await;
    assert_eq!(call(&lab, "MKCOL", "/cmv", &[], b"").await.status, 201);
    assert_eq!(call(&lab, "MKCOL", "/cmv2", &[], b"").await.status, 201);
    assert_eq!(call(&lab, "PUT", "/cmv/a", &[], b"A").await.status, 201);

    let r = call(&lab, "MOVE", "/cmv/a", &[("Destination", "/cmv/b")], b"").await;
    assert!(r.status == 201 || r.status == 204, "MOVE: {} {}", r.status, r.reason);
    assert_eq!(call(&lab, "GET", "/cmv/a", &[], b"").await.status, 404, "source removed");
    assert_eq!(call(&lab, "GET", "/cmv/b", &[], b"").await.body, b"A");

    // Cross-container MOVE within the same namespace succeeds.
    let x = call(&lab, "MOVE", "/cmv/b", &[("Destination", "/cmv2/c")], b"").await;
    assert!(x.status == 201 || x.status == 204, "cross-container MOVE: {} {}", x.status, x.reason);
    assert_eq!(call(&lab, "GET", "/cmv/b", &[], b"").await.status, 404);
    assert_eq!(call(&lab, "GET", "/cmv2/c", &[], b"").await.body, b"A");

    lab.stop();
}

#[tokio::test]
async fn destination_elsewhere_is_refused_with_no_data_touched() {
    let lab = support::webdav_live::boot_webdav("demo").await;
    assert_eq!(call(&lab, "MKCOL", "/cxh", &[], b"").await.status, 201);
    assert_eq!(call(&lab, "PUT", "/cxh/a", &[], b"A").await.status, 201);

    let copy = call(
        &lab,
        "COPY",
        "/cxh/a",
        &[("Destination", "http://other-host:9000/cxh/b")],
        b"",
    )
    .await;
    assert_eq!(copy.status, 502, "cross-host Destination: {} {}", copy.status, copy.reason);

    let mv = call(
        &lab,
        "MOVE",
        "/cxh/a",
        &[("Destination", "http://other-host:9000/cxh/b")],
        b"",
    )
    .await;
    assert_eq!(mv.status, 502, "cross-host MOVE: {} {}", mv.status, mv.reason);

    // Nothing was touched: the source is intact and the destination absent.
    assert_eq!(call(&lab, "GET", "/cxh/a", &[], b"").await.body, b"A");
    assert_eq!(call(&lab, "GET", "/cxh/b", &[], b"").await.status, 404);

    lab.stop();
}

#[tokio::test]
async fn move_into_own_descendant_is_409() {
    let lab = support::webdav_live::boot_webdav("demo").await;
    assert_eq!(call(&lab, "MKCOL", "/cod", &[], b"").await.status, 201);
    assert_eq!(call(&lab, "MKCOL", "/cod/dir", &[], b"").await.status, 201);

    let r = call(&lab, "MOVE", "/cod/dir/", &[("Destination", "/cod/dir/sub/")], b"").await;
    assert_eq!(r.status, 409, "MOVE into own descendant: {} {}", r.status, r.reason);

    // No partial move: the source collection still exists.
    assert_eq!(
        call(&lab, "PROPFIND", "/cod/dir/", &[("Depth", "0")], b"").await.status,
        207,
        "source collection must remain after a 409"
    );

    lab.stop();
}

#[tokio::test]
async fn partial_multi_resource_copy_returns_207_with_per_resource_status() {
    let lab = support::webdav_live::boot_webdav("demo").await;
    assert_eq!(call(&lab, "MKCOL", "/cpr", &[], b"").await.status, 201);
    assert_eq!(call(&lab, "MKCOL", "/cpr/src", &[], b"").await.status, 201);
    assert_eq!(call(&lab, "PUT", "/cpr/src/a", &[], b"A").await.status, 201);
    assert_eq!(call(&lab, "PUT", "/cpr/src/b", &[], b"B").await.status, 201);

    // Lock one destination member so its copy fails while the others succeed.
    // `dst/b` is unmapped, so the LOCK creates the lock-null resource and the
    // response is `201 Created` (RFC 4918 §7.3/§9.10.4), not `200 OK`.
    let lock = call(&lab, "LOCK", "/cpr/dst/b", &[("Timeout", "Second-3600")], LOCKINFO).await;
    assert_eq!(lock.status, 201, "pre-lock destination member: {} {}", lock.status, lock.reason);

    let r = call(
        &lab,
        "COPY",
        "/cpr/src/",
        &[("Destination", "/cpr/dst/"), ("Depth", "infinity")],
        b"",
    )
    .await;
    assert_eq!(r.status, 207, "partial multi-resource copy: {} {}", r.status, r.reason);
    let t = r.text();
    assert!(t.contains("multistatus"), "{t}");
    // Per-resource statuses: the locked member is 423, the free member 201.
    assert!(t.contains("<D:href>/cpr/dst/b</D:href>"), "{t}");
    assert!(t.contains("<D:status>HTTP/1.1 423 Locked</D:status>"), "{t}");
    assert!(t.contains("<D:status>HTTP/1.1 201 Created</D:status>"), "{t}");

    // The partial success landed for the unguarded member.
    assert_eq!(call(&lab, "GET", "/cpr/dst/a", &[], b"").await.body, b"A");

    lab.stop();
}
