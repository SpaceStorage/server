//! 022 T066 (US9) — `REPORT` type operations, the canonical carrier, and MKCOL
//! type selection over the live WebDAV entrypoint (Suite A).
//!
//! A `REPORT /{container}` carrying a SpaceStorage `op` body runs the operation
//! on the shared typed engine and returns the canonical `op-result`
//! (`tag="vector_search/result"`); any other report name is refused `403`
//! `<D:supported-report>` naming it with nothing executed; a non-native type
//! round-trips via the `application/vnd.spacestorage.canonical+json; v=1`
//! carrier; a `MKCOL` extended body naming a foreign type creates exactly that
//! type, visible through PROPFIND and through S3 over the same catalog; and an
//! unsupported operation is a not-supported error naming it without partial
//! execution (US9 sc.1–5; FR-011; R13).

mod support;

use std::sync::{Arc, RwLock};

use support::s3_live::spawn_s3_handler;
use support::webdav_live::{
    HttpClient, Response, WebDavLab, boot_webdav, boot_webdav_over_vector, demo_basic_header,
    sha256_record_and_verify,
};
use spacestorage_handler_s3::S3Handler;
use spacestorage_query::capability::SharedVectorCapability;
use spacestorage_types::{ContainerCatalog, L3Model, StorageModeChoice, TypeCatalog};
use spacestorage_vector::model::named_vector::IndexKind;
use spacestorage_vector::{CollectionSpec, PointInput, VectorEngine};
use tokio_util::sync::CancellationToken;

const NS: &str = "demo";
const COLLECTION: &str = "embeddings";
const VECTOR: &str = "dense";
const CANONICAL_CT: &str = "application/vnd.spacestorage.canonical+json; v=1";

/// The S3 handler over the shared catalog, reachable as raw S3 HTTP with the
/// Suite A demo credential.
struct S3Lab {
    addr: std::net::SocketAddr,
    cancel: CancellationToken,
}

impl S3Lab {
    async fn request(&self, method: &str, path: &str, headers: &[(&str, &str)], body: &[u8]) -> Response {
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

/// A live WebDAV entrypoint over a complete-product catalog with one vector
/// collection (real `VectorEngine` behind a `SharedVectorCapability`), plus an
/// S3 handler over the **same** catalog for cross-protocol visibility.
struct VectorDavLab {
    dav: WebDavLab,
    s3: S3Lab,
    engine: VectorEngine,
}

async fn dav(lab: &WebDavLab, method: &str, path: &str, headers: &[(&str, &str)], body: &[u8]) -> Response {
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

fn fixture() -> Vec<(&'static str, [f32; 4])> {
    vec![
        ("a", [1.0, 0.0, 0.0, 0.0]),
        ("b", [0.9, 0.1, 0.0, 0.0]),
        ("c", [0.0, 1.0, 0.0, 0.0]),
        ("d", [0.0, 0.0, 1.0, 0.0]),
    ]
}

/// Build a complete-product catalog with one dense `embeddings` collection and
/// the shared engine populated with the fixture.
async fn boot_vector_dav() -> VectorDavLab {
    let mut cat = ContainerCatalog::new();
    cat.types = TypeCatalog::complete_product();
    cat.create(
        NS,
        COLLECTION,
        L3Model::VectorCollection,
        false,
        None,
        StorageModeChoice::Persistent,
    )
    .expect("create vector_collection in the shared catalog");
    let catalog = Arc::new(RwLock::new(cat));

    let engine = VectorEngine::new();
    let metric = spacestorage_types::VectorMetric::parse("cosine").expect("cosine");
    let datatype = spacestorage_types::VectorDatatype::parse("float32").expect("float32");
    let spec = CollectionSpec::new(NS, COLLECTION).with_vector(
        VECTOR,
        4,
        metric,
        datatype,
        IndexKind::Plain,
    );
    engine.create_collection_now(spec).expect("create collection");
    let inputs: Vec<PointInput> = fixture()
        .iter()
        .map(|(id, v)| PointInput::new(*id, VECTOR, v.to_vec()))
        .collect();
    engine
        .upsert_now(NS, COLLECTION, inputs)
        .expect("upsert fixture");

    let cap: SharedVectorCapability = Arc::new(engine.clone());
    let dav = boot_webdav_over_vector(Arc::clone(&catalog), NS, cap).await;
    let s3_handler = S3Handler::with_demo(Arc::clone(&catalog)).with_suite_a_demo_auth();
    let cancel = CancellationToken::new();
    let addr = spawn_s3_handler(s3_handler, cancel.clone()).await;

    VectorDavLab {
        dav,
        s3: S3Lab { addr, cancel },
        engine,
    }
}

/// The canonical `op-result` inner text of an `<S:result>` body, unescaped.
fn canonical_inner(body: &str) -> String {
    let start = body.find("<S:result").expect("S:result present");
    let gt = body[start..].find('>').expect("S:result open tag") + start + 1;
    let end = body[gt..].find("</S:result>").expect("S:result close tag") + gt;
    body[gt..end]
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

/// T066 (US9 sc.1): a SpaceStorage `op` REPORT runs on the shared stack and
/// returns the canonical `op-result` with the same ids as the engine.
#[tokio::test]
async fn report_type_op_returns_canonical_result() {
    let lab = boot_vector_dav().await;

    let body = format!(
        r#"<?xml version="1.0" encoding="utf-8"?><S:op xmlns:S="urn:spacestorage" name="knn"><S:args>{{"vector_name":"{VECTOR}","query":[1,0,0,0],"limit":3}}</S:args></S:op>"#
    );
    let resp = dav(
        &lab.dav,
        "REPORT",
        &format!("/{COLLECTION}"),
        &[("Content-Type", "application/xml")],
        body.as_bytes(),
    )
    .await;
    assert_eq!(resp.status, 200, "REPORT type op: {} {}", resp.status, resp.reason);
    let text = resp.text();
    assert!(text.contains("<S:result"), "{text}");
    assert!(text.contains(r#"name="knn""#), "{text}");
    assert!(
        text.contains(r#"tag="vector_search/result""#),
        "canonical tag must be echoed: {text}"
    );

    // The canonical `$type` envelope is the same the shared stack produces.
    let inner = canonical_inner(&text);
    let envelope: serde_json::Value = serde_json::from_str(&inner).expect("canonical envelope json");
    assert_eq!(envelope["$type"], "vector_search/result");
    let ids: Vec<String> = envelope["$d"]["results"]
        .as_array()
        .expect("results array")
        .iter()
        .filter_map(|r| r["id"].as_str().map(str::to_string))
        .collect();

    let expected: Vec<String> = lab
        .engine
        .search_blocking(
            NS,
            COLLECTION,
            spacestorage_vector::SearchRequest::nearest(VECTOR, vec![1.0, 0.0, 0.0, 0.0], 3),
        )
        .expect("engine reference search")
        .results
        .into_iter()
        .map(|r| r.id)
        .collect();
    assert_eq!(ids, expected, "REPORT op-result agrees with the engine");

    lab.dav.stop();
    lab.s3.stop();
}

/// T066 (US9 sc.2): a report that is not a SpaceStorage type op → `403`
/// `<D:supported-report>` naming it; nothing is executed.
#[tokio::test]
async fn report_other_name_is_refused_naming_it() {
    let lab = boot_vector_dav().await;

    let body = br#"<?xml version="1.0"?><D:expand-property xmlns:D="DAV:"><D:property name="displayname"/></D:expand-property>"#;
    let resp = dav(
        &lab.dav,
        "REPORT",
        &format!("/{COLLECTION}"),
        &[("Content-Type", "application/xml")],
        body,
    )
    .await;
    assert_eq!(resp.status, 403, "foreign report refusal: {}", resp.reason);
    let text = resp.text();
    assert!(text.contains("<D:supported-report/>"), "{text}");
    assert!(
        text.contains("expand-property"),
        "refusal must name the report: {text}"
    );

    lab.dav.stop();
    lab.s3.stop();
}

/// T066 (US9 sc.5): an unsupported operation is a not-supported error naming it
/// (`501`, `X-SpaceStorage-Error: not_supported`) with no execution.
#[tokio::test]
async fn unsupported_report_op_is_not_supported() {
    let lab = boot_vector_dav().await;

    let body = br#"<?xml version="1.0"?><S:op xmlns:S="urn:spacestorage" name="teleport"><S:args>{}</S:args></S:op>"#;
    let resp = dav(
        &lab.dav,
        "REPORT",
        &format!("/{COLLECTION}"),
        &[("Content-Type", "application/xml")],
        body,
    )
    .await;
    assert_eq!(resp.status, 501, "unsupported op: {} {}", resp.status, resp.reason);
    assert_eq!(
        resp.header("x-spacestorage-error"),
        Some("not_supported"),
        "extension cause header"
    );
    assert!(
        resp.header("x-spacestorage-capability") == Some("teleport"),
        "capability must name the op: {}",
        resp.headers_text()
    );
    assert!(resp.text().contains("teleport"), "{}", resp.text());

    lab.dav.stop();
    lab.s3.stop();
}

/// T066/T067: an unwired vector seam refuses a type op honestly (`501`), never
/// a silent `200` or a `500`.
#[tokio::test]
async fn unwired_vector_seam_is_honest_501() {
    let lab = boot_webdav(NS).await;
    assert_eq!(dav(&lab, "MKCOL", "/seam", &[], b"").await.status, 201);

    let body = br#"<?xml version="1.0"?><S:op xmlns:S="urn:spacestorage" name="knn"><S:args>{"vector_name":"dense","query":[1,0,0,0],"limit":1}</S:args></S:op>"#;
    let resp = dav(&lab, "REPORT", "/seam", &[("Content-Type", "application/xml")], body).await;
    assert_eq!(resp.status, 501, "unwired seam: {} {}", resp.status, resp.reason);
    assert_eq!(resp.header("x-spacestorage-error"), Some("not_supported"));
    lab.stop();
}

/// T066/T068 (US9 sc.3): a non-native type honours the canonical carrier — PUT
/// with `application/vnd.spacestorage.canonical+json; v=1` and a same-bytes GET
/// with the identical `Content-Type` (byte-for-byte fidelity).
#[tokio::test]
async fn canonical_carrier_round_trips_for_non_native_type() {
    let lab = boot_vector_dav().await;

    // A non-native type container, created via the extended MKCOL body.
    let mkcol = br#"<?xml version="1.0"?><D:mkcol xmlns:D="DAV:" xmlns:S="urn:spacestorage"><D:set><D:prop><S:type>document_store</S:type></D:prop></D:set></D:mkcol>"#;
    assert_eq!(
        dav(&lab.dav, "MKCOL", "/docs", &[], mkcol).await.status,
        201,
        "extended MKCOL document_store"
    );

    let canonical = br#"{"$type":"kv/value","$d":{"key":"k","value":"v"}}"#;
    let put = dav(
        &lab.dav,
        "PUT",
        "/docs/k",
        &[("Content-Type", CANONICAL_CT)],
        canonical,
    )
    .await;
    assert_eq!(put.status, 201, "canonical PUT: {} {}", put.status, put.reason);

    let get = dav(&lab.dav, "GET", "/docs/k", &[], b"").await;
    assert_eq!(get.status, 200, "canonical GET: {} {}", get.status, get.reason);
    assert_eq!(
        get.header("content-type"),
        Some(CANONICAL_CT),
        "canonical Content-Type must round-trip: {}",
        get.headers_text()
    );
    assert_eq!(get.body.as_slice(), canonical, "canonical bytes are identical");
    sha256_record_and_verify(canonical, &get.body);

    lab.dav.stop();
    lab.s3.stop();
}

/// T066/T068 (US9 sc.4): a `MKCOL` naming a foreign type creates exactly that
/// type, visible through PROPFIND and through S3 over the same catalog.
#[tokio::test]
async fn extended_mkcol_body_creates_exact_type() {
    let lab = boot_vector_dav().await;

    // RFC 5689 extended body naming `kv` (aliases the `kv_store` model).
    let mkcol = br#"<?xml version="1.0"?><D:mkcol xmlns:D="DAV:" xmlns:S="urn:spacestorage"><D:set><D:prop><S:type>kv</S:type></D:prop></D:set></D:mkcol>"#;
    let mk = dav(&lab.dav, "MKCOL", "/exkv", &[], mkcol).await;
    assert_eq!(mk.status, 201, "extended MKCOL: {} {}", mk.status, mk.reason);

    // The shared catalog records the exact model.
    {
        let catalog = lab.dav.catalog.read().expect("catalog");
        let c = catalog.describe(NS, "exkv").expect("exkv container");
        assert_eq!(
            c.model.machine_name(),
            "kv_store",
            "extended-body `<S:type>kv</S:type>` maps to the identical model"
        );
    }

    // WebDAV PROPFIND exposes `{urn:spacestorage}type`.
    let allprop = br#"<?xml version="1.0"?><D:propfind xmlns:D="DAV:"><D:allprop/></D:propfind>"#;
    let pf = dav(&lab.dav, "PROPFIND", "/exkv", &[("Depth", "0")], allprop).await;
    assert_eq!(pf.status, 207, "PROPFIND: {}", pf.reason);
    assert!(
        pf.text().contains("<S:type>kv_store</S:type>"),
        "PROPFIND must expose the exact type: {}",
        pf.text()
    );

    // S3 sees the very same container.
    assert_eq!(
        lab.s3.request("HEAD", "/exkv", &[], b"").await.status,
        200,
        "S3 HEAD of the WebDAV-created explicit-type container"
    );

    lab.dav.stop();
    lab.s3.stop();
}

/// T068: a malformed extended MKCOL body is refused **before** any creation, so
/// no partial container exists.
#[tokio::test]
async fn malformed_extended_mkcol_creates_nothing() {
    let lab = boot_vector_dav().await;

    let bad = br#"<?xml version="1.0"?><D:notmkcol xmlns:D="DAV:">"#;
    let resp = dav(&lab.dav, "MKCOL", "/broken", &[], bad).await;
    assert_eq!(
        resp.status, 400,
        "malformed extended body: {} {}",
        resp.status, resp.reason
    );

    let catalog = lab.dav.catalog.read().expect("catalog");
    assert!(
        catalog.describe(NS, "broken").is_err(),
        "no container may be created from a malformed body"
    );
    drop(catalog);

    lab.dav.stop();
    lab.s3.stop();
}
