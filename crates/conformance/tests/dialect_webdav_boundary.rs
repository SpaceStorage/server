//! 022 T019 — WebDAV US1 `collection-get` boundary (Suite A).
//!
//! The per-container `collection-get` option (stored in the shared `\0opts`
//! control record): default `method-not-allowed` → `405`, `listing` → `200` + a
//! synthesized collection listing, and an unrecognised value is refused
//! **before** the container is created (FR-027; US1 sc.8; quickstart §4).

mod support;

use support::webdav_live::{demo_basic_header, WebDavLab};
use spacestorage_handler_webdav::WebDavProtocol;

const ALLPROP: &[u8] =
    br#"<?xml version="1.0" encoding="utf-8"?><D:propfind xmlns:D="DAV:"><D:allprop/></D:propfind>"#;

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
async fn default_collection_get_is_method_not_allowed() {
    let lab = support::webdav_live::boot_webdav("demo").await;

    assert_eq!(call(&lab, "MKCOL", "/cgdef", &[], b"").await.status, 201);

    let get = call(&lab, "GET", "/cgdef", &[], b"").await;
    assert_eq!(
        get.status, 405,
        "collection GET default must be 405 (method-not-allowed)"
    );

    let head = call(&lab, "HEAD", "/cgdef", &[], b"").await;
    assert_eq!(head.status, 405, "collection HEAD default must be 405");

    // The listing is still reachable through PROPFIND (FR-027).
    assert_eq!(
        call(&lab, "PROPFIND", "/cgdef", &[("Depth", "0")], b"").await.status,
        207
    );

    lab.stop();
}

#[tokio::test]
async fn collection_get_listing_returns_synthesized_listing() {
    let lab = support::webdav_live::boot_webdav("demo").await;

    let mk = call(
        &lab,
        "MKCOL",
        "/cgls",
        &[("X-SpaceStorage-Opt-Collection-Get", "listing")],
        b"",
    )
    .await;
    assert_eq!(mk.status, 201, "MKCOL with collection-get=listing: {}", mk.reason);

    assert_eq!(call(&lab, "PUT", "/cgls/one.txt", &[], b"a").await.status, 201);
    assert_eq!(call(&lab, "PUT", "/cgls/sub/two.txt", &[], b"b").await.status, 201);

    let get = call(&lab, "GET", "/cgls", &[], b"").await;
    assert_eq!(get.status, 200, "collection GET listing: {}", get.reason);
    assert!(
        get.text().contains("multistatus"),
        "listing is a DAV multistatus body: {}",
        get.text()
    );
    assert!(get.text().contains("/cgls/one.txt"), "{}", get.text());
    assert!(
        get.text().contains("/cgls/sub/"),
        "synthesized sub-collection appears: {}",
        get.text()
    );

    lab.stop();
}

#[tokio::test]
async fn unrecognised_collection_get_refused_before_creation() {
    let lab = support::webdav_live::boot_webdav("demo").await;

    let bad = call(
        &lab,
        "MKCOL",
        "/cgbad",
        &[("X-SpaceStorage-Opt-Collection-Get", "bogus")],
        b"",
    )
    .await;
    assert_eq!(
        bad.status, 400,
        "unrecognised collection-get value must be refused: {}",
        bad.reason
    );

    // No partial container was created (quickstart §4).
    let probe = call(&lab, "PROPFIND", "/cgbad", &[("Depth", "0")], b"").await;
    assert_eq!(
        probe.status, 404,
        "container must not exist after a refused MKCOL option"
    );

    lab.stop();
}

#[tokio::test]
async fn explicit_collection_get_method_not_allowed_is_405() {
    let lab = support::webdav_live::boot_webdav("demo").await;

    // The documented `method-not-allowed` value (the default) spelled out
    // explicitly must behave exactly like an absent option (FR-027).
    let mk = call(
        &lab,
        "MKCOL",
        "/cgmna",
        &[("X-SpaceStorage-Opt-Collection-Get", "method-not-allowed")],
        b"",
    )
    .await;
    assert_eq!(mk.status, 201, "MKCOL method-not-allowed: {}", mk.reason);
    assert_eq!(call(&lab, "GET", "/cgmna", &[], b"").await.status, 405);
    assert_eq!(call(&lab, "HEAD", "/cgmna", &[], b"").await.status, 405);
    // The listing remains reachable through PROPFIND.
    assert_eq!(
        call(&lab, "PROPFIND", "/cgmna", &[("Depth", "0")], ALLPROP)
            .await
            .status,
        207
    );

    lab.stop();
}

#[tokio::test]
async fn empty_collection_lists_only_itself() {
    let lab = support::webdav_live::boot_webdav("demo").await;
    assert_eq!(call(&lab, "MKCOL", "/bempty", &[], b"").await.status, 201);

    let pf = call(&lab, "PROPFIND", "/bempty", &[("Depth", "1")], ALLPROP).await;
    assert_eq!(pf.status, 207, "empty collection PROPFIND: {}", pf.reason);
    let t = pf.text();
    assert!(t.contains("<D:href>/bempty/</D:href>"), "{t}");
    // Exactly the collection itself is returned — no synthesized members.
    assert_eq!(
        t.matches("<D:response>").count(),
        1,
        "an empty collection lists only itself: {t}"
    );

    lab.stop();
}

#[tokio::test]
async fn named_prop_mixed_present_and_missing() {
    let lab = support::webdav_live::boot_webdav("demo").await;
    assert_eq!(call(&lab, "MKCOL", "/bmix", &[], b"").await.status, 201);
    assert_eq!(call(&lab, "PUT", "/bmix/f", &[], b"x").await.status, 201);

    // One live property that exists and one that does not: one `207` carrying a
    // `200` propstat beside a `404` propstat (FR-033).
    let named = br#"<D:propfind xmlns:D="DAV:"><D:prop><D:getetag/><D:getcontentlanguage/></D:prop></D:propfind>"#;
    let pf = call(&lab, "PROPFIND", "/bmix/f", &[("Depth", "0")], named).await;
    assert_eq!(pf.status, 207);
    let t = pf.text();
    assert!(t.contains("HTTP/1.1 200 OK"), "{t}");
    assert!(t.contains("HTTP/1.1 404 Not Found"), "{t}");
    assert!(t.contains("<D:getetag>"), "{t}");
    assert!(t.contains("<D:getcontentlanguage"), "{t}");

    lab.stop();
}

#[tokio::test]
async fn marker_object_persists_across_propfinds() {
    let lab = support::webdav_live::boot_webdav("demo").await;
    assert_eq!(call(&lab, "MKCOL", "/bmk", &[], b"").await.status, 201);
    assert_eq!(call(&lab, "MKCOL", "/bmk/empty", &[], b"").await.status, 201);

    for _ in 0..2 {
        let pf = call(&lab, "PROPFIND", "/bmk", &[("Depth", "1")], ALLPROP).await;
        assert_eq!(pf.status, 207);
        assert!(
            pf.text().contains("<D:href>/bmk/empty/</D:href>"),
            "marker collection persists in the listing: {}",
            pf.text()
        );
        assert!(
            pf.text().contains("<D:resourcetype><D:collection/></D:resourcetype>"),
            "marker is a collection: {}",
            pf.text()
        );
    }

    // The marker itself is addressable at Depth 0.
    assert_eq!(
        call(&lab, "PROPFIND", "/bmk/empty", &[("Depth", "0")], ALLPROP)
            .await
            .status,
        207
    );

    lab.stop();
}

#[tokio::test]
async fn propfind_infinity_exactly_cap_succeeds_over_cap_refuses() {
    // A deliberately small cap: the container-self counts toward `targets`, so
    // cap=4 admits 3 flat members exactly and refuses 4 (SC-008; FR-030).
    let lab = support::webdav_live::boot_webdav_with_protocol(
        "demo",
        WebDavProtocol {
            propfind_cap: 4,
            ..WebDavProtocol::default()
        },
    )
    .await;
    assert_eq!(call(&lab, "MKCOL", "/bcap", &[], b"").await.status, 201);
    for i in 0..3 {
        assert_eq!(
            call(&lab, "PUT", &format!("/bcap/f{i}"), &[], b"x").await.status,
            201
        );
    }

    // Exactly the cap (container + 3 members = 4) succeeds.
    let at_cap = call(&lab, "PROPFIND", "/bcap", &[("Depth", "infinity")], ALLPROP).await;
    assert_eq!(
        at_cap.status, 207,
        "exactly the cap must succeed: {}",
        at_cap.reason
    );
    assert_eq!(
        at_cap.text().matches("<D:response>").count(),
        4,
        "container + 3 members: {}",
        at_cap.text()
    );

    // One more member exceeds the cap → 403 finite-depth with no partial tree.
    assert_eq!(
        call(&lab, "PUT", "/bcap/f3", &[], b"x").await.status,
        201
    );
    let over = call(&lab, "PROPFIND", "/bcap", &[("Depth", "infinity")], ALLPROP).await;
    assert_eq!(over.status, 403, "over-cap must be 403: {}", over.reason);
    let t = over.text();
    assert!(t.contains("<D:propfind-finite-depth/>"), "{t}");
    assert!(!t.contains("multistatus"), "no partial tree allowed: {t}");
    assert!(!t.contains("<D:href>"), "no partial tree allowed: {t}");

    // `Depth: 1` is bounded and still succeeds past the infinity cap.
    let one = call(&lab, "PROPFIND", "/bcap", &[("Depth", "1")], ALLPROP).await;
    assert_eq!(one.status, 207, "Depth 1 not subject to the infinity cap");

    lab.stop();
}
