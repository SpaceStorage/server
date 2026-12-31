//! T072 / T060: HandlersComplete wire-protocol conformance (015).
//!
//! Speaks on-the-wire bytes via handler `serve` loops (duplex or TCP), not dispatch-only.
//! Run: `cargo test -p spacestorage-conformance --features handlers-complete compat_wire`

use bytes::BytesMut;
use spacestorage_compat::{
    ClassifyOutcome, CompatError, DialectProfile, ProtocolId, classify_outcome,
};
use spacestorage_handler_cassandra::CassandraHandler;
use spacestorage_handler_cassandra::wire::{
    Frame, OP_AUTH_RESPONSE, OP_ERROR, OP_OPTIONS, OP_QUERY, OP_READY, OP_RESULT, OP_STARTUP,
    OP_SUPPORTED, VERSION_V4, VERSION_V5, encode_frame, try_decode_frame, write_bytes,
    write_long_string, write_string_map,
};
use spacestorage_handler_clickhouse::{ClickHouseHttpHandler, ClickHouseNativeHandler};
use spacestorage_handler_elasticsearch::ElasticsearchHandler;
use spacestorage_handler_s3::{
    DEMO_ACCESS_KEY, DEMO_SECRET_KEY, S3Handler, SigV4Request, sign_request,
};
use spacestorage_handler_webdav::WebDavHandler;
use spacestorage_types::ContainerCatalog;
use std::sync::{Arc, RwLock};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

const HC: DialectProfile = DialectProfile::HandlersComplete;
const ES_AUTH: &str = "Authorization: Basic ZGVtbzpkZW1v\r\n";
const DAV_AUTH: (&str, &str) = ("Authorization", "Basic ZGVtbzpkZW1v");

fn assert_must_not_classified(protocol: ProtocolId, verb: &str) {
    assert!(
        matches!(
            classify_outcome(HC, protocol, verb),
            ClassifyOutcome::MustNot(_)
        ),
        "{protocol:?} {verb} should be MustNot in HC"
    );
}

/// T224: the amended `015` ceiling makes these MUST, so the classifier may not
/// hand them back as `MustNot`.
fn assert_must_classified(protocol: ProtocolId, verb: &str) {
    assert!(
        classify_outcome(HC, protocol, verb).is_must(),
        "{protocol:?} {verb} should be Must under the amended ceiling"
    );
}

/// T223: real ClickHouse answers a no-data statement (DDL/DML) over HTTP with
/// `200`, an empty body and the `X-ClickHouse-Summary` header. The old `015`
/// expectation was the legacy `Ok.` text; `025` T125 aligned the handler with
/// the real shape, so this asserts the documented shape exactly while still
/// proving that a MUST verb never answers `compat_must_not` or an exception.
fn assert_clickhouse_no_data_ok(resp: &str, what: &str) {
    let (head, body) = resp
        .split_once("\r\n\r\n")
        .unwrap_or_else(|| panic!("{what}: no header terminator in {resp:?}"));
    let head_lower = head.to_ascii_lowercase();
    assert!(head.starts_with("HTTP/1.1 200 "), "{what}: {resp}");
    assert!(
        head_lower.contains("content-length: 0"),
        "{what}: the no-data reply has no body: {resp}"
    );
    assert!(
        head_lower.contains("x-clickhouse-summary:"),
        "{what}: missing X-ClickHouse-Summary: {resp}"
    );
    assert!(
        body.is_empty(),
        "{what}: expected an empty body, got {body:?}"
    );
    assert!(
        !resp.contains("Ok."),
        "{what}: the legacy `Ok.` text is not the ClickHouse contract: {resp}"
    );
    assert!(
        !resp.contains("compat_must_not") && !resp.contains("CompatMustNot"),
        "{what} is a MUST verb: {resp}"
    );
    assert!(
        !resp.contains("Exception"),
        "{what} is a MUST verb and must not raise: {resp}"
    );
}

/// T224/T228: dictionary / materialized view / `Replicated*` engine statement
/// are MUST but unbuilt, so the wire answer is `48 NOT_IMPLEMENTED` naming the
/// construct — never `compat_must_not`, which would be a downgrade of a MUST.
fn assert_clickhouse_not_implemented(resp: &str, construct: &str) {
    let lowered = resp.to_ascii_lowercase();
    assert!(
        lowered.contains("code: 48"),
        "{construct}: expected exception code 48 in {resp:?}"
    );
    assert!(
        lowered.contains("not_implemented"),
        "{construct}: expected the NOT_IMPLEMENTED name in {resp:?}"
    );
    assert!(
        resp.to_ascii_uppercase()
            .contains(&construct.to_ascii_uppercase()),
        "{construct}: the refusal must name the construct: {resp:?}"
    );
    assert!(
        !lowered.contains("compat_must_not"),
        "{construct}: a MUST verb must not answer compat_must_not: {resp:?}"
    );
}

// --- Cassandra native client (v4/v5) ---

fn cass_startup_body() -> Vec<u8> {
    let mut body = Vec::new();
    write_string_map(
        &mut body,
        &[("CQL_VERSION", "3.0.0"), ("DRIVER_NAME", "conformance")],
    );
    body
}

fn cass_auth_plain(user: &str, pass: &str) -> Vec<u8> {
    let mut token = Vec::new();
    token.push(0);
    token.extend_from_slice(user.as_bytes());
    token.push(0);
    token.extend_from_slice(pass.as_bytes());
    let mut body = Vec::new();
    write_bytes(&mut body, &token);
    body
}

fn cass_query_body(cql: &str) -> Vec<u8> {
    let mut body = Vec::new();
    write_long_string(&mut body, cql);
    body.extend_from_slice(&0x0001u16.to_be_bytes());
    body
}

async fn cass_read_frame(
    cr: &mut tokio::io::ReadHalf<tokio::io::DuplexStream>,
    acc: &mut BytesMut,
) -> Frame {
    loop {
        if let Ok(Some(f)) = try_decode_frame(acc) {
            return f;
        }
        let mut chunk = [0u8; 4096];
        let n = cr.read(&mut chunk).await.expect("cql read");
        assert!(n > 0, "unexpected eof");
        acc.extend_from_slice(&chunk[..n]);
    }
}

async fn cass_handshake(
    cw: &mut tokio::io::WriteHalf<tokio::io::DuplexStream>,
    cr: &mut tokio::io::ReadHalf<tokio::io::DuplexStream>,
    acc: &mut BytesMut,
    version: u8,
) {
    cw.write_all(&encode_frame(version, 0, OP_OPTIONS, 0, &[]))
        .await
        .unwrap();
    let f = cass_read_frame(cr, acc).await;
    assert_eq!(f.opcode, OP_SUPPORTED);

    cw.write_all(&encode_frame(
        version,
        1,
        OP_STARTUP,
        0,
        &cass_startup_body(),
    ))
    .await
    .unwrap();
    let _auth = cass_read_frame(cr, acc).await;

    cw.write_all(&encode_frame(
        version,
        1,
        OP_AUTH_RESPONSE,
        0,
        &cass_auth_plain("demo", "demo"),
    ))
    .await
    .unwrap();
    let _ = cass_read_frame(cr, acc).await;
    let ready = cass_read_frame(cr, acc).await;
    assert_eq!(ready.opcode, OP_READY);
}

async fn cass_query(
    cw: &mut tokio::io::WriteHalf<tokio::io::DuplexStream>,
    cr: &mut tokio::io::ReadHalf<tokio::io::DuplexStream>,
    acc: &mut BytesMut,
    version: u8,
    stream: i16,
    cql: &str,
) -> Frame {
    cw.write_all(&encode_frame(
        version,
        stream,
        OP_QUERY,
        0,
        &cass_query_body(cql),
    ))
    .await
    .unwrap();
    cass_read_frame(cr, acc).await
}

#[tokio::test]
async fn wire_cassandra_native_v4_must_and_lwt_must_not() {
    assert_must_not_classified(ProtocolId::Cassandra, "LWT");

    let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
    let handler = CassandraHandler::with_demo(Arc::clone(&cat));
    let (client, server) = tokio::io::duplex(65536);
    let (mut cr, mut cw) = tokio::io::split(client);
    let cancel = CancellationToken::new();
    tokio::spawn({
        let c = cancel.clone();
        async move { handler.serve(server, c).await }
    });

    let mut acc = BytesMut::new();
    cass_handshake(&mut cw, &mut cr, &mut acc, VERSION_V4).await;

    let f = cass_query(
        &mut cw,
        &mut cr,
        &mut acc,
        VERSION_V4,
        2,
        "CREATE TABLE wt (id text PRIMARY KEY)",
    )
    .await;
    assert_eq!(f.opcode, OP_RESULT);

    let f = cass_query(
        &mut cw,
        &mut cr,
        &mut acc,
        VERSION_V4,
        3,
        "INSERT INTO wt (id, v) VALUES ('1', 'a') IF NOT EXISTS",
    )
    .await;
    assert_eq!(f.opcode, OP_ERROR);
    let msg = String::from_utf8_lossy(&f.body);
    assert!(
        msg.contains("compat_must_not") || msg.contains("CompatMustNot"),
        "LWT must refuse on wire, got {msg}"
    );

    cancel.cancel();
}

#[tokio::test]
async fn wire_cassandra_native_v5_must_smoke() {
    let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
    let handler = CassandraHandler::with_demo(cat);
    let (client, server) = tokio::io::duplex(65536);
    let (mut cr, mut cw) = tokio::io::split(client);
    let cancel = CancellationToken::new();
    tokio::spawn({
        let c = cancel.clone();
        async move { handler.serve(server, c).await }
    });

    let mut acc = BytesMut::new();
    cass_handshake(&mut cw, &mut cr, &mut acc, VERSION_V5).await;
    let f = cass_query(
        &mut cw,
        &mut cr,
        &mut acc,
        VERSION_V5,
        2,
        "CREATE TABLE v5t (id text PRIMARY KEY)",
    )
    .await;
    assert_eq!(f.opcode, OP_RESULT);
    // FR-CNP-072: this is a compatibility quirk of the no-engine path, not a v5
    // capability claim. The reply is a plain v4-layout envelope that echoes the
    // request major (`0x85`, or `0x84` for a v4 request); `cass_read_frame`
    // decoded envelopes straight from the stream, so no 3-byte frame header was
    // present.
    assert_eq!(f.version, VERSION_V5 | 0x80, "the reply echoes the request major");
    assert_eq!(f.flags & 0x01, 0, "the legacy path never compresses");
    cancel.cancel();
}

/// Read a `[string multimap]` (`SUPPORTED`). Local to this file so the shared
/// `cass_handshake` helper keeps its current shape for the two Cassandra tests.
fn cass_read_multimap(body: &[u8]) -> Vec<(String, Vec<String>)> {
    let mut offset = 0;
    let count = u16::from_be_bytes([body[offset], body[offset + 1]]) as usize;
    offset += 2;
    let mut out = Vec::with_capacity(count);
    for _ in 0..count {
        let n = u16::from_be_bytes([body[offset], body[offset + 1]]) as usize;
        offset += 2;
        let key = String::from_utf8(body[offset..offset + n].to_vec()).unwrap();
        offset += n;
        let values_count = u16::from_be_bytes([body[offset], body[offset + 1]]) as usize;
        offset += 2;
        let mut values = Vec::with_capacity(values_count);
        for _ in 0..values_count {
            let len = u16::from_be_bytes([body[offset], body[offset + 1]]) as usize;
            offset += 2;
            values.push(String::from_utf8(body[offset..offset + len].to_vec()).unwrap());
            offset += len;
        }
        out.push((key, values));
    }
    assert_eq!(offset, body.len(), "SUPPORTED body must be fully consumed");
    out
}

#[tokio::test]
async fn wire_cassandra_legacy_supported_advertises_v4_only() {
    let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
    let handler = CassandraHandler::with_demo(cat);
    let (client, server) = tokio::io::duplex(65536);
    let (mut cr, mut cw) = tokio::io::split(client);
    let cancel = CancellationToken::new();
    tokio::spawn({
        let c = cancel.clone();
        async move { handler.serve(server, c).await }
    });

    let mut acc = BytesMut::new();
    cw.write_all(&encode_frame(VERSION_V4, 0, OP_OPTIONS, 0, &[]))
        .await
        .unwrap();
    let f = cass_read_frame(&mut cr, &mut acc).await;
    assert_eq!(f.opcode, OP_SUPPORTED, "{:?}", f.body);

    let supported = cass_read_multimap(&f.body);
    let get = |name: &str| {
        supported
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, values)| values.clone())
    };
    assert_eq!(
        get("PROTOCOL_VERSIONS"),
        Some(vec!["4/v4".to_string()]),
        "the legacy path serves v4 only"
    );
    assert_eq!(get("COMPRESSION"), None, "it must not advertise compression");
    assert_eq!(get("PAGE_UNIT"), None, "it must not advertise byte paging");

    cancel.cancel();
}

// --- HTTP helpers ---

async fn http_read(client: &mut tokio::io::DuplexStream) -> String {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    loop {
        let n = client.read(&mut tmp).await.expect("http read");
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
        let Some(header_end) = buf.windows(4).position(|w| w == b"\r\n\r\n") else {
            continue;
        };
        let header = String::from_utf8_lossy(&buf[..header_end]);
        let content_length = header
            .lines()
            .find_map(|line| {
                line.to_ascii_lowercase()
                    .strip_prefix("content-length:")
                    .map(|v| v.trim().parse::<usize>().ok())
            })
            .flatten()
            .unwrap_or(0);
        let total = header_end + 4 + content_length;
        if buf.len() >= total {
            break;
        }
    }
    String::from_utf8_lossy(&buf).into_owned()
}

fn http_request(method: &str, path: &str, headers: &[(&str, &str)], body: &[u8]) -> Vec<u8> {
    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\n");
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str(&format!("Content-Length: {}\r\n\r\n", body.len()));
    let mut out = req.into_bytes();
    out.extend_from_slice(body);
    out
}

#[tokio::test]
async fn wire_elasticsearch_http_must_search_agg_must_not() {
    assert_must_not_classified(ProtocolId::Elasticsearch, "AGG_TERMS");

    let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
    let handler = ElasticsearchHandler::with_demo(cat);
    let (mut client, server) = tokio::io::duplex(65536);
    let cancel = CancellationToken::new();
    tokio::spawn(async move {
        handler.serve(server, cancel.clone()).await;
    });

    client
        .write_all(
            format!("PUT /docs HTTP/1.1\r\nHost: localhost\r\n{ES_AUTH}Content-Length: 0\r\n\r\n")
                .as_bytes(),
        )
        .await
        .unwrap();
    let resp = http_read(&mut client).await;
    assert!(resp.contains("200 OK"), "{resp}");

    client
        .write_all(
            format!(
                "PUT /docs/_doc/1?refresh=true HTTP/1.1\r\nHost: localhost\r\n{ES_AUTH}Content-Length: 17\r\n\r\n{{\"title\":\"hello\"}}"
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    let resp = http_read(&mut client).await;
    assert!(resp.contains("created"), "{resp}");

    let search_body = br#"{"query":{"match":{"title":"hello"}}}"#;
    client
        .write_all(
            format!(
                "POST /docs/_search HTTP/1.1\r\nHost: localhost\r\n{ES_AUTH}Content-Length: {}\r\nConnection: keep-alive\r\n\r\n",
                search_body.len()
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    client.write_all(search_body).await.unwrap();
    let resp = http_read(&mut client).await;
    assert!(resp.contains("\"hits\""), "MUST search on wire: {resp}");
    assert!(resp.contains("hello"));

    let agg_body = br#"{"aggs":{"by_title":{"terms":{"field":"title"}}}}"#;
    client
        .write_all(
            format!(
                "POST /docs/_search HTTP/1.1\r\nHost: localhost\r\n{ES_AUTH}Content-Length: {}\r\nConnection: keep-alive\r\n\r\n",
                agg_body.len()
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    client.write_all(agg_body).await.unwrap();
    let resp = http_read(&mut client).await;
    assert!(
        !resp.starts_with("HTTP/1.1 200"),
        "agg MUST NOT return 200 on wire: {resp}"
    );
    assert!(
        resp.contains("agg_not_in_profile") || resp.contains("AggNotInProfile"),
        "{resp}"
    );

    let script_body = br#"{"query":{"script":{"script":"doc['x'].value"}}}"#;
    client
        .write_all(
            format!(
                "POST /docs/_search HTTP/1.1\r\nHost: localhost\r\n{ES_AUTH}Content-Length: {}\r\nConnection: keep-alive\r\n\r\n",
                script_body.len()
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    client.write_all(script_body).await.unwrap();
    let resp = http_read(&mut client).await;
    assert!(
        !resp.starts_with("HTTP/1.1 200"),
        "script query MUST NOT return 200: {resp}"
    );
    assert!(
        resp.contains("compat_must_not") || resp.contains("illegal_argument_exception"),
        "{resp}"
    );

    let unknown_agg = br#"{"aggs":{"x":{"cardinality":{"field":"title"}}}}"#;
    client
        .write_all(
            format!(
                "POST /docs/_search HTTP/1.1\r\nHost: localhost\r\n{ES_AUTH}Content-Length: {}\r\nConnection: close\r\n\r\n",
                unknown_agg.len()
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    client.write_all(unknown_agg).await.unwrap();
    let resp = http_read(&mut client).await;
    assert!(
        !resp.starts_with("HTTP/1.1 200"),
        "unknown agg MUST NOT return 200: {resp}"
    );
    assert!(
        resp.contains("compat_must_not") || resp.contains("illegal_argument_exception"),
        "{resp}"
    );
}

#[tokio::test]
async fn wire_elasticsearch_delete_cat_list_must() {
    let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
    let handler = ElasticsearchHandler::with_demo(cat);
    let (mut client, server) = tokio::io::duplex(65536);
    let cancel = CancellationToken::new();
    tokio::spawn(async move {
        handler.serve(server, cancel).await;
    });

    client
        .write_all(
            format!("PUT /docs HTTP/1.1\r\nHost: localhost\r\n{ES_AUTH}Content-Length: 0\r\n\r\n")
                .as_bytes(),
        )
        .await
        .unwrap();
    let resp = http_read(&mut client).await;
    assert!(resp.contains("200 OK"), "{resp}");

    client
        .write_all(
            format!(
                "PUT /docs/_doc/wire-del HTTP/1.1\r\nHost: localhost\r\n{ES_AUTH}Content-Length: 2\r\n\r\n{{}}"
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    let resp = http_read(&mut client).await;
    assert!(resp.contains("201 Created"), "{resp}");

    client
        .write_all(
            format!(
                "DELETE /docs/_doc/wire-del HTTP/1.1\r\nHost: localhost\r\n{ES_AUTH}Content-Length: 0\r\nConnection: keep-alive\r\n\r\n"
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    let resp = http_read(&mut client).await;
    assert!(
        resp.contains("200 OK") && resp.contains("deleted"),
        "DELETE /{{index}}/_doc/{{id}} MUST dispatch: {resp}"
    );
    assert!(
        !resp.contains("index_not_found_exception"),
        "DELETE must not hit catch-all 404: {resp}"
    );

    client
        .write_all(
            format!(
                "GET /_cat HTTP/1.1\r\nHost: localhost\r\n{ES_AUTH}Content-Length: 0\r\nConnection: keep-alive\r\n\r\n"
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    let resp = http_read(&mut client).await;
    assert!(
        resp.contains("200 OK"),
        "GET /_cat MUST dispatch CAT: {resp}"
    );
    assert!(
        !resp.contains("index_not_found_exception"),
        "GET /_cat must not hit catch-all 404: {resp}"
    );

    client
        .write_all(
            format!(
                "GET /_cat/indices HTTP/1.1\r\nHost: localhost\r\n{ES_AUTH}Content-Length: 0\r\nConnection: close\r\n\r\n"
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    let resp = http_read(&mut client).await;
    assert!(
        resp.contains("200 OK"),
        "GET /_cat/indices MUST dispatch LIST: {resp}"
    );
    assert!(
        !resp.contains("index_not_found_exception"),
        "GET /_cat/indices must not hit catch-all 404: {resp}"
    );
}

#[tokio::test]
async fn wire_elasticsearch_ilm_must_not() {
    assert_must_not_classified(ProtocolId::Elasticsearch, "ILM");

    let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
    let handler = ElasticsearchHandler::with_demo(cat);
    let (mut client, server) = tokio::io::duplex(8192);
    tokio::spawn(async move {
        handler.serve(server, CancellationToken::new()).await;
    });

    client
        .write_all(
            format!(
                "PUT /_ilm/policy/p1 HTTP/1.1\r\nHost: localhost\r\n{ES_AUTH}Content-Length: 2\r\nConnection: close\r\n\r\n{{}}"
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    let resp = http_read(&mut client).await;
    assert!(
        !resp.contains("200 OK") || resp.contains("compat_must_not"),
        "{resp}"
    );
    assert!(
        resp.contains("compat_must_not") || resp.contains("CompatMustNot") || resp.contains("400"),
        "{resp}"
    );
}

#[tokio::test]
async fn wire_elasticsearch_ingest_must_not() {
    assert_must_not_classified(ProtocolId::Elasticsearch, "INGEST");

    let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
    let handler = ElasticsearchHandler::with_demo(cat);
    let (mut client, server) = tokio::io::duplex(8192);
    tokio::spawn(async move {
        handler.serve(server, CancellationToken::new()).await;
    });

    client
        .write_all(
            format!(
                "PUT /_ingest/pipeline/p1 HTTP/1.1\r\nHost: localhost\r\n{ES_AUTH}Content-Length: 2\r\nConnection: close\r\n\r\n{{}}"
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    let resp = http_read(&mut client).await;
    assert!(
        !resp.starts_with("HTTP/1.1 200"),
        "ingest MUST NOT return 200: {resp}"
    );
    assert!(
        resp.contains("compat_must_not") || resp.contains("illegal_argument_exception"),
        "{resp}"
    );
}

/// Native `Exception` packet (id `2`, little-endian `i32` code, then the name
/// and message strings): the same `48 NOT_IMPLEMENTED` refusal, asserted on the
/// bytes the client actually receives.
fn assert_native_clickhouse_not_implemented(resp: &str, construct: &str) {
    let bytes = resp.as_bytes();
    assert!(bytes.len() >= 5, "{construct}: short packet {resp:?}");
    assert_eq!(bytes[0], 2, "{construct}: Exception packet id: {resp:?}");
    assert_eq!(
        i32::from_le_bytes([bytes[1], bytes[2], bytes[3], bytes[4]]),
        48,
        "{construct}: exception code: {resp:?}"
    );
    assert!(
        resp.contains("NOT_IMPLEMENTED"),
        "{construct}: expected the NOT_IMPLEMENTED name in {resp:?}"
    );
    assert!(
        resp.to_ascii_uppercase()
            .contains(&construct.to_ascii_uppercase()),
        "{construct}: the refusal must name the construct: {resp:?}"
    );
    assert!(
        !resp.contains("compat_must_not"),
        "{construct}: a MUST verb must not answer compat_must_not: {resp:?}"
    );
}

// --- ClickHouse native + HTTP ---

fn ch_write_var_uint(out: &mut Vec<u8>, mut x: u64) {
    while x >= 0x80 {
        out.push((x as u8) | 0x80);
        x >>= 7;
    }
    out.push(x as u8);
}

fn ch_write_string(out: &mut Vec<u8>, s: &str) {
    ch_write_var_uint(out, s.len() as u64);
    out.extend_from_slice(s.as_bytes());
}

async fn ch_native_hello(client: &mut tokio::io::DuplexStream) {
    let mut hello = Vec::new();
    ch_write_var_uint(&mut hello, 0);
    ch_write_string(&mut hello, "click");
    // `031` FR-017: the Hello carries the explicit lab credentials.
    ch_write_var_uint(&mut hello, 24);
    ch_write_var_uint(&mut hello, 8);
    ch_write_var_uint(&mut hello, 54460);
    ch_write_var_uint(&mut hello, 1);
    ch_write_string(&mut hello, "demo");
    ch_write_string(&mut hello, "demo");
    ch_write_string(&mut hello, "demo");
    client.write_all(&hello).await.unwrap();
    let mut resp = vec![0u8; 256];
    let n = client.read(&mut resp).await.unwrap();
    assert!(n > 0);
    assert_eq!(resp[0], 0);
}

async fn ch_native_query(client: &mut tokio::io::DuplexStream, sql: &str) -> String {
    let mut q = Vec::new();
    ch_write_var_uint(&mut q, 1);
    ch_write_string(&mut q, sql);
    client.write_all(&q).await.unwrap();
    let mut resp = vec![0u8; 512];
    let n = tokio::time::timeout(std::time::Duration::from_secs(2), client.read(&mut resp))
        .await
        .expect("ch native query timeout")
        .unwrap();
    assert!(n > 0, "empty reply for {sql}");
    String::from_utf8_lossy(&resp[..n]).into_owned()
}

#[tokio::test]
async fn wire_clickhouse_native_must_and_dictionary_must_not() {
    // T224/T228: dictionaries, materialized views and the `Replicated*`
    // engine statement are MUST under the amended ceiling and refuse at the
    // handler with `48 NOT_IMPLEMENTED`; the synthetic `REPLICATION` protocol
    // verb is the native/Keeper shape and stays MUST NOT.
    assert_must_classified(ProtocolId::ClickHouse, "DICTIONARY");
    assert_must_classified(ProtocolId::ClickHouse, "MATERIALIZED_VIEW");
    assert_must_not_classified(ProtocolId::ClickHouse, "REPLICATION");

    let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
    let handler = ClickHouseNativeHandler::with_demo(cat);
    let (mut client, server) = tokio::io::duplex(8192);
    let cancel = CancellationToken::new();
    tokio::spawn({
        let c = cancel.clone();
        async move { handler.serve(server, c).await }
    });

    ch_native_hello(&mut client).await;
    ch_native_query(&mut client, "CREATE TABLE t (id String)").await;
    ch_native_query(&mut client, "INSERT INTO t VALUES ('1','x')").await;
    ch_native_query(&mut client, "SELECT * FROM t WHERE id = '1'").await;

    let s = ch_native_query(
        &mut client,
        "CREATE DICTIONARY d (id String) PRIMARY KEY id SOURCE(CLICKHOUSE()) LAYOUT(FLAT()) LIFETIME(0)",
    )
    .await;
    assert_native_clickhouse_not_implemented(&s, "DICTIONARY");
    let s = ch_native_query(
        &mut client,
        "CREATE MATERIALIZED VIEW mv ENGINE = MergeTree() AS SELECT 1",
    )
    .await;
    assert_native_clickhouse_not_implemented(&s, "MATERIALIZED VIEW");
    // The `Replicated*` family became a real engine in `025` W4 (`T183`), so
    // the unbuilt-engine wire shape is exercised with `Kafka`.
    let s = ch_native_query(
        &mut client,
        "CREATE TABLE rep (id String) ENGINE = Kafka() ORDER BY id",
    )
    .await;
    assert_native_clickhouse_not_implemented(&s, "Kafka");
    cancel.cancel();
}

#[tokio::test]
async fn wire_clickhouse_http_must_and_dictionary_must_not() {
    // T224/T228: dictionaries, materialized views and the `Replicated*`
    // engine statement left MUST-NOT with the `015` ceiling amendment; the
    // synthetic `REPLICATION` protocol verb is the native/Keeper shape and
    // stays MUST NOT.
    assert_must_classified(ProtocolId::ClickHouseHttp, "DICTIONARY");
    assert_must_classified(ProtocolId::ClickHouseHttp, "MATERIALIZED_VIEW");
    assert_must_not_classified(ProtocolId::ClickHouseHttp, "REPLICATION");

    let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
    let handler = ClickHouseHttpHandler::with_demo(cat);
    let (mut client, server) = tokio::io::duplex(8192);
    let cancel = CancellationToken::new();
    tokio::spawn({
        let c = cancel.clone();
        async move { handler.serve(server, c).await }
    });

    let body = "CREATE TABLE u (id String)";
    client
        .write_all(
            format!(
                "POST / HTTP/1.1\r\nHost: localhost\r\nAuthorization: Basic ZGVtbzpkZW1v\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n{body}",
                body.len()
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    let resp = http_read(&mut client).await;
    assert_clickhouse_no_data_ok(&resp, "CREATE TABLE");

    let ins = "INSERT INTO u VALUES ('1','y')";
    client
        .write_all(
            format!(
                "POST / HTTP/1.1\r\nHost: localhost\r\nAuthorization: Basic ZGVtbzpkZW1v\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n{ins}",
                ins.len()
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    let resp = http_read(&mut client).await;
    assert_clickhouse_no_data_ok(&resp, "INSERT");

    let dict = "CREATE DICTIONARY d (id String) PRIMARY KEY id SOURCE(CLICKHOUSE()) LAYOUT(FLAT()) LIFETIME(0)";
    client
        .write_all(
            format!(
                "POST / HTTP/1.1\r\nHost: localhost\r\nAuthorization: Basic ZGVtbzpkZW1v\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{dict}",
                dict.len()
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    let resp = http_read(&mut client).await;
    assert_clickhouse_not_implemented(&resp, "DICTIONARY");

    let mv = "CREATE MATERIALIZED VIEW mv ENGINE = MergeTree() AS SELECT 1";
    client
        .write_all(
            format!(
                "POST / HTTP/1.1\r\nHost: localhost\r\nAuthorization: Basic ZGVtbzpkZW1v\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n{mv}",
                mv.len()
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    let resp = http_read(&mut client).await;
    assert_clickhouse_not_implemented(&resp, "MATERIALIZED VIEW");

    // `Replicated*` is a real engine since `025` W4 (`T183`); `Kafka` keeps
    // the unbuilt-engine refusal shape on the HTTP wire.
    let rep = "CREATE TABLE rep (id String) ENGINE = Kafka() ORDER BY id";
    client
        .write_all(
            format!(
                "POST / HTTP/1.1\r\nHost: localhost\r\nAuthorization: Basic ZGVtbzpkZW1v\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{rep}",
                rep.len()
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    let resp = http_read(&mut client).await;
    assert_clickhouse_not_implemented(&resp, "Kafka");
    cancel.cancel();
}

// --- S3 SigV4 over TCP ---

fn sha256_hex(data: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(data))
}

/// `YYYYMMDDTHHMMSSZ` for the wall clock. SigV4 header auth rejects requests
/// outside the handler's skew window, so the signed date must be "now" — a
/// hardcoded date turns this suite red as soon as the clock moves past it.
fn amz_date_now() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("system clock before 1970")
        .as_secs() as i64;
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (hour, minute, second) = (rem / 3_600, (rem % 3_600) / 60, rem % 60);
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let mut year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    if month <= 2 {
        year += 1;
    }
    format!("{year:04}{month:02}{day:02}T{hour:02}{minute:02}{second:02}Z")
}

fn build_signed_get(path: &str, host: &str) -> String {
    let amz_date = amz_date_now();
    let payload_hash = sha256_hex(b"");
    let headers = [
        ("host", host),
        ("x-amz-date", amz_date.as_str()),
        ("x-amz-content-sha256", payload_hash.as_str()),
    ];
    let req = SigV4Request {
        method: "GET",
        uri_path: path,
        query: None,
        headers: &headers,
        payload_hash: &payload_hash,
    };
    let auth = sign_request(
        DEMO_SECRET_KEY,
        DEMO_ACCESS_KEY,
        &req,
        &amz_date,
        &amz_date[..8],
        "us-east-1",
        "s3",
        &["host", "x-amz-date", "x-amz-content-sha256"],
    );
    format!(
        "GET {path} HTTP/1.1\r\nHost: {host}\r\nx-amz-date: {amz_date}\r\nx-amz-content-sha256: {payload_hash}\r\nAuthorization: {auth}\r\nConnection: close\r\n\r\n"
    )
}

fn build_signed_put(path: &str, body: &[u8], host: &str) -> String {
    let amz_date = amz_date_now();
    let payload_hash = "UNSIGNED-PAYLOAD".to_string();
    let headers = [
        ("host", host),
        ("x-amz-date", amz_date.as_str()),
        ("x-amz-content-sha256", payload_hash.as_str()),
    ];
    let req = SigV4Request {
        method: "PUT",
        uri_path: path,
        query: None,
        headers: &headers,
        payload_hash: &payload_hash,
    };
    let auth = sign_request(
        DEMO_SECRET_KEY,
        DEMO_ACCESS_KEY,
        &req,
        &amz_date,
        &amz_date[..8],
        "us-east-1",
        "s3",
        &["host", "x-amz-date", "x-amz-content-sha256"],
    );
    format!(
        "PUT {path} HTTP/1.1\r\nHost: {host}\r\nx-amz-date: {amz_date}\r\nx-amz-content-sha256: {payload_hash}\r\nAuthorization: {auth}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )
}

fn build_signed_get_query(path: &str, query: &str, host: &str) -> String {
    let amz_date = amz_date_now();
    let payload_hash = sha256_hex(b"");
    let headers = [
        ("host", host),
        ("x-amz-date", amz_date.as_str()),
        ("x-amz-content-sha256", payload_hash.as_str()),
    ];
    let req = SigV4Request {
        method: "GET",
        uri_path: path,
        query: Some(query),
        headers: &headers,
        payload_hash: &payload_hash,
    };
    let auth = sign_request(
        DEMO_SECRET_KEY,
        DEMO_ACCESS_KEY,
        &req,
        &amz_date,
        &amz_date[..8],
        "us-east-1",
        "s3",
        &["host", "x-amz-date", "x-amz-content-sha256"],
    );
    format!(
        "GET {path}?{query} HTTP/1.1\r\nHost: {host}\r\nx-amz-date: {amz_date}\r\nx-amz-content-sha256: {payload_hash}\r\nAuthorization: {auth}\r\nConnection: close\r\n\r\n"
    )
}

fn build_signed_get_versioning(path: &str, host: &str) -> String {
    let amz_date = amz_date_now();
    let payload_hash = sha256_hex(b"");
    let query = "versioning";
    let headers = [
        ("host", host),
        ("x-amz-date", amz_date.as_str()),
        ("x-amz-content-sha256", payload_hash.as_str()),
    ];
    let req = SigV4Request {
        method: "GET",
        uri_path: path,
        query: Some(query),
        headers: &headers,
        payload_hash: &payload_hash,
    };
    let auth = sign_request(
        DEMO_SECRET_KEY,
        DEMO_ACCESS_KEY,
        &req,
        &amz_date,
        &amz_date[..8],
        "us-east-1",
        "s3",
        &["host", "x-amz-date", "x-amz-content-sha256"],
    );
    format!(
        "GET {path}?versioning HTTP/1.1\r\nHost: {host}\r\nx-amz-date: {amz_date}\r\nx-amz-content-sha256: {payload_hash}\r\nAuthorization: {auth}\r\nConnection: close\r\n\r\n"
    )
}

async fn spawn_s3_tcp(handler: S3Handler, cancel: CancellationToken) -> std::net::SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                accept = listener.accept() => {
                    let Ok((sock, _)) = accept else { break };
                    let h = S3Handler {
                        catalog: Arc::clone(&handler.catalog),
                        profile: handler.profile,
                        namespace: handler.namespace.clone(),
                        limit_services: handler.limit_services.clone(),
                        tenancy: handler.tenancy.clone(),
                        region: handler.region.clone(),
                        virtual_host_suffix: handler.virtual_host_suffix.clone(),
                        multipart_idle: handler.multipart_idle,
                        multipart_min_part: handler.multipart_min_part,
                        multipart_max_parts: handler.multipart_max_parts,
                        credentials: Arc::clone(&handler.credentials),
                        multipart_registry: Arc::clone(&handler.multipart_registry),
                        timeseries: handler.timeseries.clone(),
                        commit: handler.commit.clone(),
                        production_profile: handler.production_profile,
                        tenant_principals: handler.tenant_principals.clone(),
                        max_request_bytes: handler.max_request_bytes,
                        idle_timeout: handler.idle_timeout,
                        identity_refresh: handler.identity_refresh.clone(),
                        allow_demo_auth: handler.allow_demo_auth,
                    };
                    let c = cancel.child_token();
                    tokio::spawn(async move { h.serve(sock, c).await });
                }
            }
        }
    });
    addr
}

#[tokio::test]
async fn wire_s3_sigv4_must_put_get_versioning_must_not() {
    assert_must_not_classified(ProtocolId::S3, "VERSIONING");

    let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
    let handler = S3Handler::with_demo(Arc::clone(&cat)).with_suite_a_demo_auth();
    let cancel = CancellationToken::new();
    let addr = spawn_s3_tcp(handler, cancel.clone()).await;
    let host = format!("127.0.0.1:{}", addr.port());

    let mut stream0 = tokio::net::TcpStream::connect(addr).await.unwrap();
    stream0
        .write_all(build_signed_get("/", &host).as_bytes())
        .await
        .unwrap();
    let mut resp0 = vec![0u8; 4096];
    let n0 = stream0.read(&mut resp0).await.unwrap();
    let text0 = String::from_utf8_lossy(&resp0[..n0]);
    assert!(
        text0.contains("200 OK") && text0.contains("ListAllMyBucketsResult"),
        "GET / MUST ListBuckets, not GetObject: {text0}"
    );

    let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    let req = build_signed_put("/wireb", b"", &host);
    stream.write_all(req.as_bytes()).await.unwrap();
    let mut resp = vec![0u8; 4096];
    let n = stream.read(&mut resp).await.unwrap();
    assert!(String::from_utf8_lossy(&resp[..n]).contains("200 OK"));

    let mut stream2 = tokio::net::TcpStream::connect(addr).await.unwrap();
    let body = b"payload";
    let req2 = build_signed_put("/wireb/key", body, &host);
    stream2.write_all(req2.as_bytes()).await.unwrap();
    stream2.write_all(body).await.unwrap();
    let mut resp2 = vec![0u8; 4096];
    let n2 = stream2.read(&mut resp2).await.unwrap();
    assert!(String::from_utf8_lossy(&resp2[..n2]).contains("200 OK"));

    let mut stream3 = tokio::net::TcpStream::connect(addr).await.unwrap();
    stream3
        .write_all(build_signed_get("/wireb/key", &host).as_bytes())
        .await
        .unwrap();
    let mut resp3 = vec![0u8; 4096];
    let n3 = stream3.read(&mut resp3).await.unwrap();
    let text3 = String::from_utf8_lossy(&resp3[..n3]);
    assert!(text3.contains("200 OK"));
    assert!(text3.contains("payload"));

    let mut stream4 = tokio::net::TcpStream::connect(addr).await.unwrap();
    stream4
        .write_all(build_signed_get_versioning("/wireb", &host).as_bytes())
        .await
        .unwrap();
    let mut resp4 = vec![0u8; 4096];
    let n4 = stream4.read(&mut resp4).await.unwrap();
    let text4 = String::from_utf8_lossy(&resp4[..n4]);
    assert!(
        text4.contains("compat_must_not") || text4.contains("501"),
        "{text4}"
    );

    for (sub, verb) in [
        ("object-lock", "OBJECTLOCK"),
        ("replication", "REPLICATION"),
        ("acl", "ACL"),
    ] {
        assert_must_not_classified(ProtocolId::S3, verb);
        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        stream
            .write_all(build_signed_get_query("/wireb", sub, &host).as_bytes())
            .await
            .unwrap();
        let mut resp = vec![0u8; 4096];
        let n = stream.read(&mut resp).await.unwrap();
        let text = String::from_utf8_lossy(&resp[..n]);
        assert!(
            !text.contains("200 OK"),
            "S3 ?{sub} MUST NOT return 200: {text}"
        );
        assert!(
            text.contains("compat_must_not") || text.contains("501"),
            "S3 ?{sub}: {text}"
        );
    }

    cancel.cancel();
}

// --- WebDAV ---

/// 022 makes `LOCK` a **Must** verb (T008/T016), so it is no longer a
/// `MustNot`; the wire `LOCK` is now implemented and answers `201 Created`
/// for a lock-null creation on an unmapped URL and `200 OK` for an existing
/// resource (RFC 4918 §7.3/§9.10.4), carrying a `Lock-Token` in both cases.
/// The genuine `MustNot` check moves to `ACL`, which stays unsupported by
/// design.
#[tokio::test]
async fn wire_webdav_must_propfind_and_lock_must_acl_must_not() {
    assert_eq!(
        classify_outcome(HC, ProtocolId::WebDav, "LOCK"),
        ClassifyOutcome::Must,
        "LOCK is a Must verb for WebDAV in HC"
    );
    assert_must_not_classified(ProtocolId::WebDav, "ACL");

    let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
    let handler = WebDavHandler::with_demo(cat).with_suite_a_demo_auth();
    let (mut client, server) = tokio::io::duplex(65536);
    let cancel = CancellationToken::new();
    tokio::spawn({
        let c = cancel.clone();
        async move { handler.serve(server, c).await }
    });

    // A container name must satisfy the S3 bucket minimum (>= 3 chars); a
    // 1-char name is refused exactly like the S3 `"b"` case.
    client
        .write_all(&http_request("MKCOL", "/wdir", &[DAV_AUTH], b""))
        .await
        .unwrap();
    let resp = http_read(&mut client).await;
    assert!(resp.contains("201 Created"), "{resp}");

    client
        .write_all(&http_request("PROPFIND", "/", &[DAV_AUTH], b""))
        .await
        .unwrap();
    let resp = http_read(&mut client).await;
    assert!(resp.contains("207 Multi-Status"), "{resp}");

    // LOCK is implemented over the wire: an exclusive write lock carries a
    // `Lock-Token` (never a `compat_must_not`/`501` refusal). RFC 4918 §7.3
    // and §9.10.4 require `201 Created` when the LOCK materialises a
    // lock-null resource on an **unmapped** URL.
    let lockinfo = br#"<D:lockinfo xmlns:D="DAV:"><D:lockscope><D:exclusive/></D:lockscope><D:locktype><D:write/></D:locktype><D:owner>conformance</D:owner></D:lockinfo>"#;
    client
        .write_all(&http_request(
            "LOCK",
            "/wdir/f",
            &[DAV_AUTH, ("Timeout", "Second-3600")],
            lockinfo,
        ))
        .await
        .unwrap();
    let resp = http_read(&mut client).await;
    assert!(
        resp.contains("201 Created"),
        "LOCK on an unmapped URL must be 201 Created: {resp}"
    );
    assert!(resp.contains("Lock-Token"), "{resp}");
    assert!(!resp.contains("compat_must_not"), "{resp}");

    // LOCK on an **existing** resource instead results in `200 OK` while
    // still carrying the `Lock-Token` (RFC 4918 §9.10.4).
    client
        .write_all(&http_request("PUT", "/wdir/g", &[DAV_AUTH], b"body"))
        .await
        .unwrap();
    let resp = http_read(&mut client).await;
    assert!(
        resp.contains("201 Created") || resp.contains("204 No Content") || resp.contains("200 OK"),
        "PUT must create the resource: {resp}"
    );

    client
        .write_all(&http_request(
            "LOCK",
            "/wdir/g",
            &[DAV_AUTH, ("Timeout", "Second-3600")],
            lockinfo,
        ))
        .await
        .unwrap();
    let resp = http_read(&mut client).await;
    assert!(
        resp.contains("200 OK"),
        "LOCK on an existing resource must be 200 OK: {resp}"
    );
    assert!(resp.contains("Lock-Token"), "{resp}");
    assert!(!resp.contains("compat_must_not"), "{resp}");

    cancel.cancel();
}

#[test]
fn matrix_smoke_classify_must_verbs_for_wire_suite() {
    for (protocol, verb) in [
        (ProtocolId::Cassandra, "SELECT"),
        (ProtocolId::Elasticsearch, "SEARCH_MATCH"),
        (ProtocolId::ClickHouse, "SELECT_WHERE"),
        (ProtocolId::ClickHouseHttp, "CREATE"),
        (ProtocolId::S3, "PUTOBJECT"),
        (ProtocolId::WebDav, "PROPFIND"),
    ] {
        assert_eq!(
            classify_outcome(HC, protocol, verb),
            ClassifyOutcome::Must,
            "{protocol:?} {verb}"
        );
    }
    assert!(matches!(
        classify_outcome(HC, ProtocolId::Elasticsearch, "AGG_TERMS"),
        ClassifyOutcome::MustNot(CompatError::AggNotInProfile)
    ));
}
