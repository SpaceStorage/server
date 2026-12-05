//! T016 HandlersComplete MUST/MUST NOT smokes (015 SC).
//!
//! Run: `CARGO_TARGET_DIR=target cargo test -p spacestorage-conformance --features handlers-complete`

use spacestorage_compat::{
    ClassifyOutcome, CompatError, DialectProfile, ProtocolId, classify_outcome,
};
use spacestorage_handler_cassandra::{
    CassandraReply, SessionState as CassSession, dispatch as cass,
};
use spacestorage_handler_clickhouse::{ClickHouseReply, SessionState as ChSession, dispatch as ch};
use spacestorage_handler_elasticsearch::{EsReply, SessionState as EsSession, dispatch as es};
use spacestorage_handler_s3::{S3Reply, SessionState as S3Session, dispatch as s3};
use spacestorage_handler_webdav::{
    SessionState as DavSession, WebDavBody, WebDavRequest, dispatch as dav,
};
use spacestorage_release_profile::{HandlerBuildSet, ReleaseProfile};
use spacestorage_types::ContainerCatalog;
use std::sync::{Arc, RwLock};

#[test]
fn hc_profile_requires_remaining_handlers() {
    let set = HandlerBuildSet::for_profile(ReleaseProfile::HandlersComplete);
    for h in [
        "cassandra",
        "elasticsearch",
        "clickhouse",
        "clickhouse-http",
        "s3",
        "webdav",
    ] {
        assert!(set.is_required(h), "{h}");
        assert!(!set.is_forbidden(h), "{h}");
    }
}

#[test]
fn fb_still_forbids_hc_handlers() {
    let set = HandlerBuildSet::for_profile(ReleaseProfile::FirstBinary);
    for h in [
        "cassandra",
        "elasticsearch",
        "clickhouse",
        "clickhouse-http",
        "s3",
        "webdav",
    ] {
        assert!(
            set.is_forbidden(h),
            "{h} must stay forbidden in FirstBinary"
        );
    }
}

#[test]
fn cassandra_must_smoke_and_lwt_must_not() {
    let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
    let mut s = CassSession::demo(cat);
    assert!(matches!(
        cass(&mut s, "CREATE", &["TABLE", "t"]),
        CassandraReply::Ok
    ));
    assert!(matches!(
        cass(&mut s, "INSERT", &["t", "1", "a"]),
        CassandraReply::Ok
    ));
    match cass(&mut s, "SELECT", &["t", "1"]) {
        CassandraReply::Rows(r) => assert_eq!(r[0].1, "a"),
        other => panic!("{other:?}"),
    }
    match cass(&mut s, "LWT", &[]) {
        CassandraReply::Error { code, .. } => assert_eq!(code, "compat_must_not"),
        other => panic!("LWT must refuse, got {other:?}"),
    }
}

#[test]
fn elasticsearch_crud_search_and_agg_ilm_refuse() {
    let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
    let mut s = EsSession::demo(cat);
    assert!(matches!(
        es(&mut s, "CREATE_INDEX", &["docs"]),
        EsReply::Ok(_)
    ));
    assert!(matches!(
        es(&mut s, "INDEX", &["docs", "1", r#"{"title":"hello"}"#]),
        EsReply::Ok(_)
    ));
    match es(&mut s, "SEARCH_MATCH", &["docs", "hello"]) {
        EsReply::Ok(v) => assert!(v["hits"]["total"]["value"].as_u64().unwrap() >= 1),
        other => panic!("{other:?}"),
    }
    match es(&mut s, "SEARCH_TERM", &["docs", "hello"]) {
        EsReply::Ok(_) => {}
        other => panic!("{other:?}"),
    }
    // Aggs → agg_not_in_profile; never 200 + empty hits.
    match es(&mut s, "AGG_TERMS", &["docs"]) {
        EsReply::Error { status, body } => {
            assert_eq!(status, 400);
            let reason = body["error"]["reason"].as_str().unwrap_or("");
            assert!(
                reason.contains("agg_not_in_profile") || reason.contains("AggNotInProfile"),
                "{body}"
            );
        }
        EsReply::Ok(_) => panic!("agg MUST NOT return 200"),
    }
    match es(&mut s, "ILM", &[]) {
        EsReply::Error { status, .. } => assert_eq!(status, 400),
        EsReply::Ok(_) => panic!("ILM MUST NOT succeed"),
    }
}

#[test]
fn clickhouse_native_and_http_must_and_dictionary_refuse() {
    let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
    let mut native = ChSession::demo_native(Arc::clone(&cat));
    assert!(matches!(
        ch(&mut native, "CREATE", &["TABLE", "t"]),
        ClickHouseReply::Ok
    ));
    assert!(matches!(
        ch(&mut native, "INSERT", &["t", "1", "x"]),
        ClickHouseReply::Ok
    ));
    match ch(&mut native, "SELECT_WHERE", &["t", "1"]) {
        ClickHouseReply::Rows(r) => assert_eq!(r.len(), 1),
        other => panic!("{other:?}"),
    }

    let mut http = ChSession::demo_http(cat);
    assert!(matches!(
        ch(&mut http, "CREATE", &["TABLE", "u"]),
        ClickHouseReply::Ok
    ));
    match ch(&mut http, "DICTIONARY", &[]) {
        // T224: dictionary is a MUST surface under the amended `015` ceiling,
        // but this wave has not built it, so the refusal is the named
        // ClickHouse `48 NOT_IMPLEMENTED` — not `compat_must_not`.
        ClickHouseReply::Exception(exception) => {
            assert_eq!(exception.code, 48);
            assert_eq!(exception.name, "NOT_IMPLEMENTED");
            assert!(exception.message.contains("DICTIONARY"), "{exception:?}");
        }
        other => panic!("dictionary must refuse, got {other:?}"),
    }
    match ch(&mut http, "GROUP_BY", &["u"]) {
        ClickHouseReply::Error { .. } => {}
        other => panic!("GROUP BY must refuse in HC: {other:?}"),
    }
}

#[test]
fn s3_must_smoke_and_versioning_refuse() {
    let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
    let mut s = S3Session::demo(cat);
    // `b` is shorter than S3's 3-character minimum, so the bucket name is a
    // valid one (`022` tightened `s3_bucket_name_valid` to the real rule set).
    assert!(matches!(s3(&mut s, "CREATEBUCKET", &["bbb"]), S3Reply::Ok));
    assert!(matches!(
        s3(&mut s, "PUTOBJECT", &["bbb", "k", "v"]),
        S3Reply::OkHeaders(_)
    ));
    match s3(&mut s, "GETOBJECT", &["bbb", "k"]) {
        S3Reply::Body(b) => assert_eq!(b.bytes, b"v"),
        other => panic!("{other:?}"),
    }
    assert!(matches!(
        s3(&mut s, "LISTOBJECTSV2", &["bbb"]),
        S3Reply::Xml(_)
    ));
    // `022` moved a durable delete onto the real path: S3 answers `204`.
    assert!(matches!(
        s3(&mut s, "DELETEOBJECT", &["bbb", "k"]),
        S3Reply::NoContent
    ));
    match s3(&mut s, "VERSIONING", &["bbb"]) {
        S3Reply::Error { code, .. } => assert_eq!(code, "compat_must_not"),
        other => panic!("{other:?}"),
    }
}

fn dav_req<'a>(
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

/// An exclusive write `LOCK` body.
const DAV_LOCKINFO: &[u8] = br#"<?xml version="1.0" encoding="utf-8"?>
<D:lockinfo xmlns:D="DAV:"><D:lockscope><D:exclusive/></D:lockscope><D:locktype><D:write/></D:locktype><D:owner>tester</D:owner></D:lockinfo>"#;

/// A dead-property `PROPPATCH` (`<D:set>`).
const DAV_PROPPATCH_SET: &[u8] = br#"<D:propertyupdate xmlns:D="DAV:" xmlns:Z="urn:z"><D:set><D:prop><Z:author>me</Z:author></D:prop></D:set></D:propertyupdate>"#;

/// A non-SpaceStorage `REPORT` root (refused `403 <D:supported-report>`).
const DAV_FOREIGN_REPORT: &[u8] =
    br#"<D:expand-property xmlns:D="DAV:"><D:property name="getetag"/></D:expand-property>"#;

/// 022 turned `MOVE`/`COPY`/`LOCK`/`UNLOCK`/`PROPPATCH`/`REPORT` from honest
/// `501 not_implemented` placeholders into implemented Must verbs. Assert their
/// **real** implemented statuses here; keep a genuine `compat_must_not`
/// assertion against a verb that stays unsupported by design (`ACL`).
#[test]
fn webdav_must_smoke_and_unsupported_refuse() {
    let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
    let mut s = DavSession::demo(cat);
    let h: Vec<(String, String)> = Vec::new();

    assert_eq!(dav(&mut s, &dav_req("MKCOL", "/dir", &h, b"")).status, 201);
    assert_eq!(
        dav(&mut s, &dav_req("PUT", "/dir/f", &h, b"hi")).status,
        201
    );
    let got = dav(&mut s, &dav_req("GET", "/dir/f", &h, b""));
    assert_eq!(got.status, 200);
    assert_eq!(got.body, b"hi");
    assert_eq!(dav(&mut s, &dav_req("PROPFIND", "/", &h, b"")).status, 207);
    assert_eq!(
        dav(&mut s, &dav_req("DELETE", "/dir/f", &h, b"")).status,
        204
    );

    // COPY/MOVE are implemented: a resource copy/move creates `201`.
    assert_eq!(
        dav(&mut s, &dav_req("PUT", "/dir/f", &h, b"hi")).status,
        201
    );
    let copy = dav(
        &mut s,
        &dav_req(
            "COPY",
            "/dir/f",
            &[("Destination".into(), "/dir/f2".into())],
            b"",
        ),
    );
    assert_eq!(copy.status, 201, "COPY: {} {}", copy.status, copy.reason);
    assert_eq!(dav(&mut s, &dav_req("GET", "/dir/f2", &h, b"")).body, b"hi");
    let moved = dav(
        &mut s,
        &dav_req(
            "MOVE",
            "/dir/f2",
            &[("Destination".into(), "/dir/f3".into())],
            b"",
        ),
    );
    assert_eq!(moved.status, 201, "MOVE: {} {}", moved.status, moved.reason);
    assert_eq!(dav(&mut s, &dav_req("GET", "/dir/f3", &h, b"")).status, 200);

    // LOCK grants an exclusive lock: `200` + a `Lock-Token` header; the
    // matching UNLOCK then removes it (`204`).
    let lock = dav(&mut s, &dav_req("LOCK", "/dir/f3", &h, DAV_LOCKINFO));
    assert_eq!(lock.status, 200, "LOCK: {} {}", lock.status, lock.reason);
    let token = lock
        .headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("Lock-Token"))
        .map(|(_, v)| v.clone())
        .expect("LOCK must carry a Lock-Token header");
    let unlock = dav(
        &mut s,
        &dav_req("UNLOCK", "/dir/f3", &[("Lock-Token".into(), token)], b""),
    );
    assert_eq!(
        unlock.status, 204,
        "UNLOCK: {} {}",
        unlock.status, unlock.reason
    );

    // PROPPATCH applies a dead property: `207 Multi-Status`.
    let patch = dav(
        &mut s,
        &dav_req("PROPPATCH", "/dir/f3", &h, DAV_PROPPATCH_SET),
    );
    assert_eq!(
        patch.status, 207,
        "PROPPATCH: {} {}",
        patch.status, patch.reason
    );

    // A non-type REPORT is refused naming the report with
    // `403 <D:supported-report>` and nothing executed (FR-011).
    let report = dav(&mut s, &dav_req("REPORT", "/dir", &h, DAV_FOREIGN_REPORT));
    assert_eq!(
        report.status, 403,
        "REPORT: {} {}",
        report.status, report.reason
    );
    assert!(
        String::from_utf8_lossy(&report.body).contains("supported-report"),
        "REPORT refusal must name the unsupported report"
    );

    // A verb outside the product ceiling stays an RFC-shaped `compat_must_not`
    // refusal (never a silent 200) (FR-004/FR-005).
    let acl = dav(&mut s, &dav_req("ACL", "/dir", &h, b""));
    assert_eq!(acl.status, 403);
    assert_eq!(acl.code, "compat_must_not");
}

#[test]
fn classify_must_not_before_ir_named_codes() {
    let p = DialectProfile::HandlersComplete;
    assert_eq!(
        classify_outcome(p, ProtocolId::Elasticsearch, "AGG_TERMS"),
        ClassifyOutcome::MustNot(CompatError::AggNotInProfile)
    );
    assert!(matches!(
        classify_outcome(p, ProtocolId::Cassandra, "LWT"),
        ClassifyOutcome::MustNot(_)
    ));
    assert!(matches!(
        classify_outcome(p, ProtocolId::S3, "VERSIONING"),
        ClassifyOutcome::MustNot(_)
    ));
    assert!(matches!(
        classify_outcome(p, ProtocolId::WebDav, "ACL"),
        ClassifyOutcome::MustNot(_)
    ));
}

#[test]
fn handshake_mismatch_refuse_under_one_second() {
    use spacestorage_protocol_core::{ProtocolFamily, SignatureMatch, detect_signature};
    use std::time::{Duration, Instant};

    let start = Instant::now();
    let cases = [
        (
            ProtocolFamily::Cassandra,
            &b"GET / HTTP/1.1\r\nHost: x\r\n\r\n"[..],
        ),
        (ProtocolFamily::S3, &b"*1\r\n$4\r\nPING\r\n"[..]),
        (
            ProtocolFamily::WebDav,
            &b"\x04\x00\x00\x01\x05\x00\x00\x00\x00"[..],
        ),
        (
            ProtocolFamily::ClickHouseNative,
            &b"GET / HTTP/1.1\r\n\r\n"[..],
        ),
        (ProtocolFamily::Elasticsearch, &b"*1\r\n$4\r\nPING\r\n"[..]),
        (ProtocolFamily::Redis, &b"GET / HTTP/1.1\r\n\r\n"[..]),
        (ProtocolFamily::Postgresql, &b"GET / HTTP/1.1\r\n\r\n"[..]),
    ];
    for (fam, bytes) in cases {
        assert!(
            matches!(
                detect_signature(fam, bytes),
                SignatureMatch::Mismatch { .. }
            ),
            "{fam:?} should mismatch"
        );
    }
    // classify refuse path still completes quickly
    let _ = classify_outcome(
        DialectProfile::HandlersComplete,
        ProtocolId::Cassandra,
        "GETOBJECT",
    );
    assert!(
        start.elapsed() < Duration::from_secs(1),
        "mismatch classify must finish < 1s"
    );
}
