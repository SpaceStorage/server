//! 022 T028/T029 — WebDAV US2 listing, live properties, and dead properties
//! (Suite A).
//!
//! Live HTTP against the real `WebDavHandler`: `PROPFIND` selectors
//! (`allprop`/`propname`/named), `Depth` 0/1/infinity with the entry cap, live
//! values derived from the object layer, dead-property `PROPPATCH`
//! set/remove round-trip through object `user_meta`, and live-property
//! protection (US2; FR-030–FR-034; SC-008).

mod support;

use support::webdav_live::{Response, WebDavLab, demo_basic_header};
use spacestorage_handler_webdav::WebDavProtocol;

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

fn xml_esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

const ALLPROP: &[u8] = br#"<?xml version="1.0" encoding="utf-8"?><D:propfind xmlns:D="DAV:"><D:allprop/></D:propfind>"#;
const PROPNAME: &[u8] = br#"<?xml version="1.0"?><D:propfind xmlns:D="DAV:"><D:propname/></D:propfind>"#;

#[tokio::test]
async fn allprop_returns_live_properties_from_the_object_layer() {
    let lab = support::webdav_live::boot_webdav("demo").await;
    assert_eq!(call(&lab, "MKCOL", "/pap", &[], b"").await.status, 201);
    let body = b"live props";
    assert_eq!(
        call(&lab, "PUT", "/pap/f.txt", &[("Content-Type", "text/plain")], body)
            .await
            .status,
        201
    );
    let get = call(&lab, "GET", "/pap/f.txt", &[], b"").await;
    let etag = get.header("etag").expect("GET ETag").to_string();

    let pf = call(&lab, "PROPFIND", "/pap/f.txt", &[("Depth", "0")], ALLPROP).await;
    assert_eq!(pf.status, 207, "PROPFIND allprop: {}", pf.reason);
    let t = pf.text();

    // Every documented live property is present.
    for name in [
        "displayname",
        "getcontentlength",
        "getcontenttype",
        "getlastmodified",
        "getetag",
        "creationdate",
        "resourcetype",
        "supportedlock",
        "lockdiscovery",
        "created-via",
    ] {
        assert!(t.contains(&format!("<D:{name}")) || t.contains(&format!("<S:{name}")), "missing live {name}: {t}");
    }

    // Values come from the same object layer S3 uses.
    assert_eq!(
        get.header("content-length"),
        Some(body.len().to_string().as_str())
    );
    assert!(
        t.contains(&format!("<D:getcontentlength>{}</D:getcontentlength>", body.len())),
        "{t}"
    );
    assert!(t.contains("<D:getcontenttype>text/plain</D:getcontenttype>"), "{t}");
    assert!(
        t.contains(&format!("<D:getetag>{}</D:getetag>", xml_esc(&etag))),
        "getetag must equal the S3 ETag {etag}: {t}"
    );
    // A resource (non-collection) advertises an empty resourcetype.
    assert!(t.contains("<D:resourcetype/>"), "{t}");
    // supportedlock advertises exclusive + shared write locks.
    assert!(t.contains("<D:lockentry>"), "{t}");
    assert!(t.contains("<D:exclusive/>") && t.contains("<D:shared/>"), "{t}");

    // A collection advertises {urn:spacestorage}type.
    let coll = call(&lab, "PROPFIND", "/pap", &[("Depth", "0")], ALLPROP).await;
    assert_eq!(coll.status, 207);
    assert!(
        coll.text().contains("<S:type>object_collection</S:type>"),
        "{}",
        coll.text()
    );
    assert!(coll.text().contains("<D:resourcetype><D:collection/></D:resourcetype>"), "{}", coll.text());
    assert!(coll.text().contains("<S:created-via>webdav</S:created-via>"), "{}", coll.text());

    lab.stop();
}

#[tokio::test]
async fn propname_lists_live_and_present_dead_names() {
    let lab = support::webdav_live::boot_webdav("demo").await;
    assert_eq!(call(&lab, "MKCOL", "/pnm", &[], b"").await.status, 201);
    assert_eq!(call(&lab, "PUT", "/pnm/f", &[], b"x").await.status, 201);

    // Seed one dead property so it must also appear in the propname list.
    let patch = br#"<D:propertyupdate xmlns:D="DAV:" xmlns:Z="urn:z"><D:set><D:prop><Z:author>me</Z:author></D:prop></D:set></D:propertyupdate>"#;
    assert_eq!(
        call(&lab, "PROPPATCH", "/pnm/f", &[], patch).await.status,
        207
    );

    let pf = call(&lab, "PROPFIND", "/pnm/f", &[("Depth", "0")], PROPNAME).await;
    assert_eq!(pf.status, 207, "PROPFIND propname");
    let t = pf.text();
    for name in ["getetag", "getcontentlength", "displayname", "resourcetype"] {
        assert!(t.contains(&format!("<D:{name}/>")), "propname missing {name}: {t}");
    }
    // The seeded dead property is named too (in its own namespace).
    assert!(t.contains("author"), "propname missing dead prop: {t}");

    lab.stop();
}

#[tokio::test]
async fn named_prop_missing_yields_404_beside_200() {
    let lab = support::webdav_live::boot_webdav("demo").await;
    assert_eq!(call(&lab, "MKCOL", "/pmn", &[], b"").await.status, 201);
    assert_eq!(call(&lab, "PUT", "/pmn/f", &[], b"x").await.status, 201);

    let named = br#"<D:propfind xmlns:D="DAV:"><D:prop><D:getetag/><D:getcontentlanguage/></D:prop></D:propfind>"#;
    let pf = call(&lab, "PROPFIND", "/pmn/f", &[("Depth", "0")], named).await;
    assert_eq!(pf.status, 207);
    let t = pf.text();
    assert!(t.contains("HTTP/1.1 200 OK"), "{t}");
    assert!(t.contains("HTTP/1.1 404 Not Found"), "{t}");
    assert!(t.contains("<D:getetag>"), "{t}");
    assert!(t.contains("<D:getcontentlanguage"), "{t}");

    lab.stop();
}

#[tokio::test]
async fn root_depth_one_lists_every_container_with_type() {
    let lab = support::webdav_live::boot_webdav("demo").await;
    assert_eq!(call(&lab, "MKCOL", "/root-a", &[], b"").await.status, 201);
    assert_eq!(call(&lab, "MKCOL", "/root-b", &[], b"").await.status, 201);

    let pf = call(&lab, "PROPFIND", "/", &[("Depth", "1")], ALLPROP).await;
    assert_eq!(pf.status, 207);
    let t = pf.text();
    assert!(t.contains("<D:href>/root-a/</D:href>"), "{t}");
    assert!(t.contains("<D:href>/root-b/</D:href>"), "{t}");
    assert!(t.contains("<S:type>object_collection</S:type>"), "{t}");
    assert!(t.contains("<S:created-via>webdav</S:created-via>"), "{t}");

    lab.stop();
}

#[tokio::test]
async fn depth_infinity_over_cap_is_finite_depth_without_partial_tree() {
    // A deliberately small cap proves the 10 000-entry guard cheaply.
    let lab = support::webdav_live::boot_webdav_with_protocol(
        "demo",
        WebDavProtocol {
            propfind_cap: 3,
            ..WebDavProtocol::default()
        },
    )
    .await;
    assert_eq!(call(&lab, "MKCOL", "/cap", &[], b"").await.status, 201);
    for i in 0..5 {
        assert_eq!(
            call(&lab, "PUT", &format!("/cap/f{i}"), &[], b"x").await.status,
            201
        );
    }

    let pf = call(&lab, "PROPFIND", "/cap", &[("Depth", "infinity")], ALLPROP).await;
    assert_eq!(pf.status, 403, "over-cap Depth: infinity must be 403");
    let t = pf.text();
    assert!(t.contains("<D:propfind-finite-depth/>"), "{t}");
    // No partial tree: the refusal body is an <D:error>, never a multistatus.
    assert!(!t.contains("multistatus"), "no partial tree allowed: {t}");
    assert!(!t.contains("<D:href>"), "no partial tree allowed: {t}");

    lab.stop();
}

#[tokio::test]
async fn proppatch_set_and_remove_round_trip_via_user_meta() {
    let lab = support::webdav_live::boot_webdav("demo").await;
    assert_eq!(call(&lab, "MKCOL", "/ppp", &[], b"").await.status, 201);
    assert_eq!(call(&lab, "PUT", "/ppp/f", &[], b"payload").await.status, 201);

    let setp = br#"<D:propertyupdate xmlns:D="DAV:" xmlns:Z="urn:z"><D:set><D:prop><Z:author>Ada</Z:author></D:prop></D:set></D:propertyupdate>"#;
    let set = call(&lab, "PROPPATCH", "/ppp/f", &[], setp).await;
    assert_eq!(set.status, 207, "PROPPATCH set: {}", set.reason);
    assert!(set.text().contains("HTTP/1.1 200 OK"), "{}", set.text());

    // A subsequent PROPFIND returns the stored value.
    let named = br#"<D:propfind xmlns:D="DAV:" xmlns:Z="urn:z"><D:prop><Z:author/></D:prop></D:propfind>"#;
    let pf = call(&lab, "PROPFIND", "/ppp/f", &[("Depth", "0")], named).await;
    assert_eq!(pf.status, 207);
    assert!(pf.text().contains(">Ada<"), "dead value round-trip: {}", pf.text());

    // It is stored as object user metadata under `dav:<ns>:<name>` — visible to
    // the S3 view over the same catalog (not a WebDAV-private store).
    {
        use spacestorage_handler_s3::object_layer::{SessionState as S3Session, read_stored_object};
        let mut s3 = S3Session::demo(lab.catalog.clone());
        s3.namespace = lab.namespace.clone();
        let (meta, _) =
            read_stored_object(&mut s3, "ppp", "f").expect("object exists in the shared catalog");
        assert!(
            meta.user_meta
                .iter()
                .any(|(k, v)| k == "dav:urn:z:author" && v == "Ada"),
            "dead property must be S3-visible user metadata: {:?}",
            meta.user_meta
        );
    }

    // <D:remove> removes it.
    let remp = br#"<D:propertyupdate xmlns:D="DAV:" xmlns:Z="urn:z"><D:remove><D:prop><Z:author/></D:prop></D:remove></D:propertyupdate>"#;
    assert_eq!(call(&lab, "PROPPATCH", "/ppp/f", &[], remp).await.status, 207);
    let pf2 = call(&lab, "PROPFIND", "/ppp/f", &[("Depth", "0")], named).await;
    assert_eq!(pf2.status, 207);
    assert!(
        !pf2.text().contains(">Ada<"),
        "removed dead property must not come back: {}",
        pf2.text()
    );
    assert!(pf2.text().contains("HTTP/1.1 404 Not Found"), "{}", pf2.text());

    lab.stop();
}

#[tokio::test]
async fn proppatch_live_property_is_refused_and_leaves_file_unchanged() {
    let lab = support::webdav_live::boot_webdav("demo").await;
    assert_eq!(call(&lab, "MKCOL", "/pll", &[], b"").await.status, 201);
    let body = b"immutable";
    assert_eq!(call(&lab, "PUT", "/pll/f", &[("Content-Type", "text/plain")], body).await.status, 201);
    let before_etag = call(&lab, "GET", "/pll/f", &[], b"")
        .await
        .header("etag")
        .expect("etag")
        .to_string();

    let patch = br#"<D:propertyupdate xmlns:D="DAV:"><D:set><D:prop><D:getetag>forged</D:getetag></D:prop></D:set></D:propertyupdate>"#;
    let resp = call(&lab, "PROPPATCH", "/pll/f", &[], patch).await;
    assert_eq!(resp.status, 207, "live-prop PROPPATCH: {}", resp.reason);
    assert!(resp.text().contains("HTTP/1.1 403 Forbidden"), "{}", resp.text());

    // The live value and the file are unchanged.
    let after = call(&lab, "GET", "/pll/f", &[], b"").await;
    assert_eq!(after.body, body, "file must be unmodified");
    assert_eq!(after.header("etag"), Some(before_etag.as_str()));
    assert_ne!(after.header("etag"), Some("forged"));

    lab.stop();
}
