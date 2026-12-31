//! 022 T049 — WebDAV US6 consistency with the S3 object layer (Suite A).
//!
//! Both dialects over **one** shared `ContainerCatalog`: a WebDAV `PUT` fetched
//! through the S3 handler equals bytes (SHA256), `Content-Type`, ETag, size, and
//! `Last-Modified`; an S3 `PutObject` appears in a WebDAV `PROPFIND` with
//! matching `getcontentlength`/`getetag`/`getlastmodified`/`getcontenttype`; a
//! WebDAV dead property is S3-visible user metadata under `dav:<ns>:<name>`; a
//! WebDAV `MKCOL` container is an S3 bucket of the documented default type; and
//! an S3-side delete makes a WebDAV `GET` return `404` (US6 sc.1–5; FR-083;
//! SC-006).

mod support;

use std::sync::{Arc, RwLock};

use support::s3_live::spawn_s3_handler;
use support::webdav_live::{HttpClient, Response, WebDavLab, demo_basic_header, sha256_record_and_verify};
use spacestorage_handler_s3::S3Handler;
use spacestorage_types::ContainerCatalog;
use tokio_util::sync::CancellationToken;

/// The S3 handler over the shared catalog, reachable as raw S3 HTTP with the
/// Suite A demo credential.
struct S3Lab {
    addr: std::net::SocketAddr,
    cancel: CancellationToken,
}

impl S3Lab {
    async fn request(
        &self,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: &[u8],
    ) -> Response {
        let mut c = HttpClient::connect(self.addr.port()).await;
        let mut req = format!(
            "{method} {path} HTTP/1.1\r\nHost: localhost\r\nx-spacestorage-demo-auth: demo\r\nConnection: close\r\n"
        );
        for (k, v) in headers {
            req.push_str(&format!("{k}: {v}\r\n"));
        }
        req.push_str(&format!("Content-Length: {}\r\n\r\n", body.len()));
        req.push_str(std::str::from_utf8(body).expect("utf-8 body"));
        c.send(&req).await
    }

    fn stop(&self) {
        self.cancel.cancel();
    }
}

/// WebDAV and S3 handlers over one shared catalog, both bound to namespace `demo`.
async fn boot_cross() -> (WebDavLab, S3Lab) {
    let catalog = Arc::new(RwLock::new(ContainerCatalog::new()));
    let dav = support::webdav_live::boot_webdav_over(Arc::clone(&catalog), "demo").await;
    let handler = S3Handler::with_demo(Arc::clone(&catalog)).with_suite_a_demo_auth();
    let cancel = CancellationToken::new();
    let addr = spawn_s3_handler(handler, cancel.clone()).await;
    (dav, S3Lab { addr, cancel })
}

async fn dav(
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

const ALLPROP: &[u8] =
    br#"<?xml version="1.0" encoding="utf-8"?><D:propfind xmlns:D="DAV:"><D:allprop/></D:propfind>"#;

#[tokio::test]
async fn webdav_put_is_fetched_through_s3_with_identical_metadata() {
    let (dav_lab, s3) = boot_cross().await;

    assert_eq!(dav(&dav_lab, "MKCOL", "/cx1", &[], b"").await.status, 201);
    let body = b"cross dialect payload \xE2\x9C\x93";
    let put = dav(
        &dav_lab,
        "PUT",
        "/cx1/obj.bin",
        &[("Content-Type", "application/octet-stream")],
        body,
    )
    .await;
    assert_eq!(put.status, 201, "WebDAV PUT: {}", put.reason);

    // The WebDAV view of the same object.
    let dav_head = dav(&dav_lab, "HEAD", "/cx1/obj.bin", &[], b"").await;
    let dav_etag = dav_head.header("etag").expect("WebDAV ETag").to_string();
    let dav_lm = dav_head
        .header("last-modified")
        .expect("WebDAV Last-Modified")
        .to_string();

    // The S3 handler sees the identical object.
    let got = s3.request("GET", "/cx1/obj.bin", &[], b"").await;
    assert_eq!(got.status, 200, "S3 GET of WebDAV-written object: {}", got.reason);
    assert_eq!(got.body, body, "S3 body equals the WebDAV PUT body");
    sha256_record_and_verify(body, &got.body);
    assert_eq!(
        got.header("content-type"),
        Some("application/octet-stream"),
        "Content-Type identical across dialects"
    );
    assert_eq!(got.header("etag"), Some(dav_etag.as_str()), "ETag identical");
    assert_eq!(
        got.header("content-length"),
        Some(body.len().to_string().as_str()),
        "size identical"
    );
    assert_eq!(
        got.header("last-modified"),
        Some(dav_lm.as_str()),
        "Last-Modified identical"
    );

    dav_lab.stop();
    s3.stop();
}

#[tokio::test]
async fn s3_put_object_appears_in_webdav_propfind() {
    let (dav_lab, s3) = boot_cross().await;

    // Create the bucket S3-side.
    assert_eq!(s3.request("PUT", "/cx2", &[], b"").await.status, 200);
    let body = b"{\"a\":1}";
    let put = s3
        .request("PUT", "/cx2/froms3.json", &[("Content-Type", "application/json")], body)
        .await;
    assert_eq!(put.status, 200, "S3 PutObject: {}", put.reason);
    let s3_etag = put.header("etag").expect("S3 ETag").to_string();
    let s3_head = s3.request("HEAD", "/cx2/froms3.json", &[], b"").await;
    let s3_lm = s3_head
        .header("last-modified")
        .expect("S3 Last-Modified from HEAD")
        .to_string();

    // WebDAV PROPFIND reports the S3-written object.
    let pf = dav(&dav_lab, "PROPFIND", "/cx2/froms3.json", &[("Depth", "0")], ALLPROP).await;
    assert_eq!(pf.status, 207, "PROPFIND of S3-written object: {}", pf.reason);
    let t = pf.text();
    assert!(
        t.contains(&format!("<D:getcontentlength>{}</D:getcontentlength>", body.len())),
        "{t}"
    );
    assert!(
        t.contains(&format!("<D:getetag>{}</D:getetag>", xml_esc(&s3_etag))),
        "getetag must equal the S3 ETag {s3_etag}: {t}"
    );
    assert!(
        t.contains(&format!("<D:getlastmodified>{s3_lm}</D:getlastmodified>")),
        "getlastmodified must equal the S3 Last-Modified {s3_lm}: {t}"
    );
    assert!(
        t.contains("<D:getcontenttype>application/json</D:getcontenttype>"),
        "{t}"
    );

    // WebDAV GET returns the exact S3-written bytes.
    let dav_get = dav(&dav_lab, "GET", "/cx2/froms3.json", &[], b"").await;
    assert_eq!(dav_get.status, 200);
    assert_eq!(dav_get.body, body);
    sha256_record_and_verify(body, &dav_get.body);

    dav_lab.stop();
    s3.stop();
}

#[tokio::test]
async fn webdav_dead_property_is_s3_user_metadata() {
    let (dav_lab, s3) = boot_cross().await;

    assert_eq!(dav(&dav_lab, "MKCOL", "/cx3", &[], b"").await.status, 201);
    assert_eq!(dav(&dav_lab, "PUT", "/cx3/f", &[], b"payload").await.status, 201);

    let patch = br#"<D:propertyupdate xmlns:D="DAV:" xmlns:Z="urn:z"><D:set><D:prop><Z:author>Ada</Z:author></D:prop></D:set></D:propertyupdate>"#;
    let resp = dav(&dav_lab, "PROPPATCH", "/cx3/f", &[], patch).await;
    assert_eq!(resp.status, 207, "PROPPATCH: {}", resp.reason);

    // The dead property is visible to the S3 view as the `dav:<ns>:<name>` user
    // metadata key (emitted on the wire as `x-amz-meta-dav:urn:z:author`).
    let head = s3.request("HEAD", "/cx3/f", &[], b"").await;
    assert_eq!(head.status, 200);
    // The S3 writer emits raw `k: v` lines; the colon-containing metadata key is
    // parsed here only up to the first colon, so match the value tail.
    assert_eq!(
        head.header("x-amz-meta-dav"),
        Some("urn:z:author: Ada"),
        "dead property must be S3 user metadata: {}",
        head.headers_text()
    );

    dav_lab.stop();
    s3.stop();
}

#[tokio::test]
async fn webdav_mkcol_container_is_an_s3_bucket_of_the_default_type() {
    let (dav_lab, s3) = boot_cross().await;

    assert_eq!(dav(&dav_lab, "MKCOL", "/cx4", &[], b"").await.status, 201);

    // The S3 handler sees the bucket.
    let head = s3.request("HEAD", "/cx4", &[], b"").await;
    assert_eq!(head.status, 200, "S3 HEAD of the WebDAV-created bucket");

    // The one catalog records the documented default type.
    let catalog = dav_lab.catalog.read().expect("catalog");
    let c = catalog
        .describe("demo", "cx4")
        .expect("WebDAV MKCOL container in the shared catalog");
    assert_eq!(
        c.model.machine_name(),
        "object_collection",
        "MKCOL default container type"
    );
    drop(catalog);

    dav_lab.stop();
    s3.stop();
}

#[tokio::test]
async fn webdav_mkcol_type_option_is_the_same_container_type_in_s3() {
    let (dav_lab, s3) = boot_cross().await;

    // The `X-SpaceStorage-Type` option selects the exact container model.
    let mk = dav(
        &dav_lab,
        "MKCOL",
        "/cx6",
        &[("X-SpaceStorage-Type", "kv")],
        b"",
    )
    .await;
    assert_eq!(mk.status, 201, "MKCOL kv type option: {}", mk.reason);

    assert_eq!(
        s3.request("HEAD", "/cx6", &[], b"").await.status,
        200,
        "S3 sees the WebDAV-created explicit-type bucket"
    );
    let catalog = dav_lab.catalog.read().expect("catalog");
    let c = catalog.describe("demo", "cx6").expect("explicit-type container");
    assert_eq!(
        c.model.machine_name(),
        "kv_store",
        "the MKCOL type option maps to the identical container type"
    );
    drop(catalog);

    dav_lab.stop();
    s3.stop();
}

#[tokio::test]
async fn s3_delete_makes_webdav_get_404() {
    let (dav_lab, s3) = boot_cross().await;

    assert_eq!(dav(&dav_lab, "MKCOL", "/cx5", &[], b"").await.status, 201);
    assert_eq!(dav(&dav_lab, "PUT", "/cx5/f", &[], b"gone soon").await.status, 201);
    assert_eq!(dav(&dav_lab, "GET", "/cx5/f", &[], b"").await.status, 200);

    // Delete through S3.
    let del = s3.request("DELETE", "/cx5/f", &[], b"").await;
    assert_eq!(del.status, 204, "S3 DELETE: {}", del.reason);

    // The WebDAV view is gone.
    let gone = dav(&dav_lab, "GET", "/cx5/f", &[], b"").await;
    assert_eq!(gone.status, 404, "WebDAV GET after S3 delete");

    dav_lab.stop();
    s3.stop();
}
