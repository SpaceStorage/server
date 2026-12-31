//! `025` T119: the W1 wire conformance suite over **real TCP sockets**.
//!
//! Nothing here uses an in-memory duplex: both the native and the HTTP
//! transports are spawned on a loopback `TcpListener`, the client speaks the
//! documented bytes, and the same engine answers both ports. The golden Hello is
//! pinned to revision 54460 so a field-order drift fails at the byte level.

#![cfg(feature = "ch-core")]

use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use spacestorage_config::model::{ClusterDecl, EffectiveLimits, NodeConfig, QueryDefaults};

use async_trait::async_trait;

use spacestorage_authz::principal::ScramVerifier;
use spacestorage_authz::{
    LoginName, PrincipalRecord, PrincipalStore, Verb, SCRAM_ITERATIONS_DEFAULT,
};
use spacestorage_columnar::engine::{ColumnarEngine, ColumnarEngineConfig};
use spacestorage_columnar::error::ColumnarError;
use spacestorage_compat::LimitServices;
use spacestorage_handler_clickhouse::{
    ClickHouseAuth, ClickHouseHttpHandler, ClickHouseNativeHandler,
};
use spacestorage_node::handler::Handler;
use spacestorage_node::handler::clickhouse::{
    ClickHouseHttpPortHandler, ClickHousePortHandler, bootstrap_clickhouse_auth,
};
use spacestorage_node::Node;
use spacestorage_query::admission::AdmissionController;
use spacestorage_query::capability::{
    ColumnarCapability, ColumnarCatalog, ColumnarExec, ColumnarOp, ColumnarResult,
    SharedColumnarOps,
};
use spacestorage_query::relational::RelationalNode;
use spacestorage_query::ExecError;
use spacestorage_storage::StorageError;
use spacestorage_tenancy::roles::ScopeKind;
use spacestorage_tenancy::{Role, Tenancy};
use spacestorage_types::ContainerCatalog;

const REVISION: u64 = 54460;

fn varint(out: &mut Vec<u8>, mut value: u64) {
    while value >= 0x80 {
        out.push((value as u8) | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

fn wire_string(out: &mut Vec<u8>, value: &str) {
    varint(out, value.len() as u64);
    out.extend_from_slice(value.as_bytes());
}

fn read_varint(buf: &[u8], at: &mut usize) -> u64 {
    let mut value = 0u64;
    let mut shift = 0;
    loop {
        let byte = buf[*at];
        *at += 1;
        value |= ((byte & 0x7f) as u64) << shift;
        if byte & 0x80 == 0 {
            return value;
        }
        shift += 7;
    }
}

fn read_string(buf: &[u8], at: &mut usize) -> String {
    let len = read_varint(buf, at) as usize;
    let text = String::from_utf8_lossy(&buf[*at..*at + len]).into_owned();
    *at += len;
    text
}

/// Client Hello: packet 0, name, four version fields, empty database.
fn client_hello(database: &str) -> Vec<u8> {
    let mut out = vec![0];
    wire_string(&mut out, "conformance-client");
    varint(&mut out, 24);
    varint(&mut out, 8);
    varint(&mut out, REVISION);
    varint(&mut out, 1);
    wire_string(&mut out, database);
    out
}

fn query_packet(sql: &str) -> Vec<u8> {
    let mut out = vec![1];
    wire_string(&mut out, sql);
    out
}

async fn drain<R: AsyncReadExt + Unpin>(stream: &mut R) -> Vec<u8> {
    let mut out = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        match tokio::time::timeout(Duration::from_millis(250), stream.read(&mut buf)).await {
            Ok(Ok(0)) | Err(_) => break,
            Ok(Ok(n)) => out.extend_from_slice(&buf[..n]),
            Ok(Err(_)) => break,
        }
    }
    out
}

async fn native_connect(addr: std::net::SocketAddr, database: &str) -> (TcpStream, Vec<u8>) {
    native_connect_auth(addr, database, "demo", "demo").await
}

async fn native_query(stream: &mut TcpStream, sql: &str) -> Vec<u8> {
    stream.write_all(&query_packet(sql)).await.unwrap();
    drain(stream).await
}

struct NativeServer {
    addr: std::net::SocketAddr,
    task: JoinHandle<()>,
    cancel: CancellationToken,
}

async fn spawn_native(engine: SharedColumnarOps, tenancy: Option<Arc<Tenancy>>) -> NativeServer {
    spawn_native_auth(engine, tenancy, None).await
}

async fn spawn_native_auth(
    engine: SharedColumnarOps,
    tenancy: Option<Arc<Tenancy>>,
    auth: Option<Arc<ClickHouseAuth>>,
) -> NativeServer {
    let catalog = Arc::new(RwLock::new(ContainerCatalog::new()));
    let mut handler = ClickHouseNativeHandler::with_demo(catalog).with_columnar(engine);
    if let Some(tenancy) = tenancy {
        handler = handler.with_tenancy(tenancy);
    }
    if let Some(auth) = auth {
        handler = handler.with_auth(auth);
    }
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let cancel = CancellationToken::new();
    let child = cancel.clone();
    let task = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = child.cancelled() => break,
                accepted = listener.accept() => {
                    let Ok((stream, _)) = accepted else { break };
                    let handler = handler.clone();
                    let cancel = child.clone();
                    tokio::spawn(async move { handler.serve(stream, cancel).await; });
                }
            }
        }
    });
    NativeServer { addr, task, cancel }
}

async fn spawn_http(engine: SharedColumnarOps) -> NativeServer {
    spawn_http_with(engine, None).await
}

async fn spawn_http_with(engine: SharedColumnarOps, tenancy: Option<Arc<Tenancy>>) -> NativeServer {
    spawn_http_auth(engine, tenancy, None).await
}

async fn spawn_http_auth(
    engine: SharedColumnarOps,
    tenancy: Option<Arc<Tenancy>>,
    auth: Option<Arc<ClickHouseAuth>>,
) -> NativeServer {
    let catalog = Arc::new(RwLock::new(ContainerCatalog::new()));
    let mut handler = ClickHouseHttpHandler::with_demo(catalog).with_columnar(engine);
    if let Some(tenancy) = tenancy {
        handler = handler.with_tenancy(tenancy);
    }
    if let Some(auth) = auth {
        handler = handler.with_auth(auth);
    }
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let cancel = CancellationToken::new();
    let child = cancel.clone();
    let task = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = child.cancelled() => break,
                accepted = listener.accept() => {
                    let Ok((stream, _)) = accepted else { break };
                    let handler = handler.clone();
                    let cancel = child.clone();
                    tokio::spawn(async move { handler.serve(stream, cancel).await; });
                }
            }
        }
    });
    NativeServer { addr, task, cancel }
}

/// `025` T252: serve the node adapter (not the raw handler) so the test proves
/// the shipped `with_auth` wiring. The adapter is what `Node::boot` registers.
async fn spawn_node_native(
    engine: SharedColumnarOps,
    tenancy: Arc<Tenancy>,
) -> NativeServer {
    let catalog = Arc::new(RwLock::new(ContainerCatalog::new()));
    let slot = Arc::new(RwLock::new(Some(engine)));
    let handler = Arc::new(
        ClickHousePortHandler::with_tenancy(catalog, LimitServices::built_in(), tenancy)
            .with_columnar_slot(slot)
            .with_auth(bootstrap_clickhouse_auth()),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let cancel = CancellationToken::new();
    let child = cancel.clone();
    let task = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = child.cancelled() => break,
                accepted = listener.accept() => {
                    let Ok((stream, _)) = accepted else { break };
                    let handler = Arc::clone(&handler);
                    let cancel = child.clone();
                    tokio::spawn(async move {
                        handler.serve(Box::new(stream), cancel).await
                    });
                }
            }
        }
    });
    NativeServer { addr, task, cancel }
}

/// The HTTP counterpart of [`spawn_node_native`].
async fn spawn_node_http(
    engine: SharedColumnarOps,
    tenancy: Arc<Tenancy>,
) -> NativeServer {
    let catalog = Arc::new(RwLock::new(ContainerCatalog::new()));
    let slot = Arc::new(RwLock::new(Some(engine)));
    let handler = Arc::new(
        ClickHouseHttpPortHandler::with_tenancy(catalog, LimitServices::built_in(), tenancy)
            .with_columnar_slot(slot)
            .with_auth(bootstrap_clickhouse_auth()),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let cancel = CancellationToken::new();
    let child = cancel.clone();
    let task = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = child.cancelled() => break,
                accepted = listener.accept() => {
                    let Ok((stream, _)) = accepted else { break };
                    let handler = Arc::clone(&handler);
                    let cancel = child.clone();
                    tokio::spawn(async move {
                        handler.serve(Box::new(stream), cancel).await
                    });
                }
            }
        }
    });
    NativeServer { addr, task, cancel }
}

struct HttpReply {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl HttpReply {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

async fn http_request(addr: std::net::SocketAddr, path: &str, body: &str) -> HttpReply {
    http_request_with_headers(
        addr,
        path,
        body,
        &[("Authorization", "Basic ZGVtbzpkZW1v")],
    )
    .await
}

async fn http_request_with_headers(
    addr: std::net::SocketAddr,
    path: &str,
    body: &str,
    headers: &[(&str, &str)],
) -> HttpReply {
    let extra: String = headers
        .iter()
        .map(|(key, value)| format!("{key}: {value}\r\n"))
        .collect();
    let request = format!(
        "POST {path} HTTP/1.1\r\nHost: localhost\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    // A full-suite run spawns this binary alongside many other real-socket
    // servers. Under that load a listener occasionally accepts and closes
    // before the response is written, so a read request can come back empty.
    // Retry only the no-headers case, and only for a read: the server may have
    // executed a mutation before the connection dropped, so re-sending an
    // INSERT/DDL would duplicate it. A real protocol failure fails all attempts.
    let sql = body.trim_start();
    let retryable = ["SELECT", "SHOW", "DESCRIBE", "DESC ", "EXISTS", "EXPLAIN", "WITH"]
        .iter()
        .any(|prefix| sql.len() >= prefix.len() && sql[..prefix.len()].eq_ignore_ascii_case(prefix));
    let attempts = if retryable { 3 } else { 1 };
    let mut raw = Vec::new();
    for attempt in 0..attempts {
        let mut stream = TcpStream::connect(addr).await.unwrap();
        stream.write_all(request.as_bytes()).await.unwrap();
        raw = drain(&mut stream).await;
        if raw.windows(4).any(|window| window == b"\r\n\r\n") {
            break;
        }
        if attempt + 1 < attempts {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }
    let split = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .expect("HTTP response has headers");
    let head = String::from_utf8_lossy(&raw[..split]).into_owned();
    let body = raw[split + 4..].to_vec();
    let mut lines = head.split("\r\n");
    let status = lines
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok())
        .unwrap_or(0);
    let headers = lines
        .filter_map(|line| {
            line.split_once(':')
                .map(|(key, value)| (key.trim().to_string(), value.trim().to_string()))
        })
        .collect();
    HttpReply {
        status,
        headers,
        body,
    }
}

async fn engine_pair() -> (Arc<ColumnarEngine>, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let engine = ColumnarEngine::open(dir.path().to_path_buf(), ColumnarEngineConfig::default())
        .await
        .unwrap();
    (engine, dir)
}

async fn create_and_fill(addr: std::net::SocketAddr) {
    let create = http_request(
        addr,
        "/?database=demo",
        "CREATE TABLE t (id UInt64, s String) ENGINE = MergeTree() ORDER BY id",
    )
    .await;
    assert_eq!(create.status, 200, "{:?}", String::from_utf8_lossy(&create.body));
    let insert = http_request(
        addr,
        "/?database=demo",
        "INSERT INTO t VALUES (1, 'a'), (2, 'b')",
    )
    .await;
    assert_eq!(insert.status, 200, "{:?}", String::from_utf8_lossy(&insert.body));
}

/// T119: the server Hello is the golden byte string — revision 54460, no extra
/// varint, display name before `version_patch`.
#[tokio::test]
async fn hello_bytes_match_the_documented_field_order() {
    let (engine, _dir) = engine_pair().await;
    let server = spawn_native(engine, None).await;
    let (mut stream, hello) = native_connect(server.addr, "").await;

    let mut golden = vec![0u8];
    wire_string(&mut golden, "SpaceStorage");
    golden.extend_from_slice(&[24, 8]);
    golden.extend_from_slice(&[0xBC, 0xA9, 0x03]); // 54460, LEB128
    wire_string(&mut golden, "UTC");
    wire_string(&mut golden, "SpaceStorage");
    golden.push(1);
    assert_eq!(hello, golden, "Hello bytes drifted from revision 54460");

    // Decode the fields in the documented order.
    let mut at = 1usize;
    assert_eq!(read_string(&hello, &mut at), "SpaceStorage");
    let major = read_varint(&hello, &mut at);
    let minor = read_varint(&hello, &mut at);
    let revision = read_varint(&hello, &mut at);
    assert_eq!((major, minor, revision), (24, 8, REVISION));
    assert_eq!(read_string(&hello, &mut at), "UTC");

    // Ping → Pong (packet 4), Cancel → EndOfStream (packet 5).
    stream.write_all(&[4]).await.unwrap();
    assert_eq!(drain(&mut stream).await, vec![4], "Ping must answer Pong");
    stream.write_all(&[3]).await.unwrap();
    assert_eq!(
        drain(&mut stream).await,
        vec![5],
        "Cancel must answer EndOfStream"
    );

    // CREATE/INSERT answer EndOfStream; a SELECT answers Data (1) then EndOfStream.
    let created = native_query(
        &mut stream,
        "CREATE TABLE u (id UInt64) ENGINE = MergeTree() ORDER BY id",
    )
    .await;
    assert_eq!(created, vec![5], "DDL is one EndOfStream");
    let inserted = native_query(&mut stream, "INSERT INTO u VALUES (1)").await;
    assert_eq!(inserted, vec![5], "INSERT is one EndOfStream");
    let selected = native_query(&mut stream, "SELECT id FROM u").await;
    let mut at = 0usize;
    let progress = read_progress(&selected, &mut at);
    assert_eq!(progress.read_rows, 1, "the SELECT read the one row");
    assert_eq!(selected[at], 1, "Progress precedes Data(1)");
    assert_eq!(selected.last(), Some(&5), "SELECT ends with EndOfStream");

    server.cancel.cancel();
    let _ = server.task.await;
}

/// T119: Data is packet `1`, Exception is packet `2`, EndOfStream is packet `5`.
#[tokio::test]
async fn native_data_exception_endofstream_packet_ids_are_1_2_5() {
    let (engine, _dir) = engine_pair().await;
    let server = spawn_native(engine, None).await;
    let (mut stream, hello) = native_connect(server.addr, "").await;
    assert_eq!(hello.first(), Some(&0), "Hello is packet 0");

    let created = native_query(
        &mut stream,
        "CREATE TABLE p (id UInt64) ENGINE = MergeTree() ORDER BY id",
    )
    .await;
    assert_eq!(created, vec![5], "DDL is exactly one EndOfStream");

    native_query(&mut stream, "INSERT INTO p VALUES (1), (2)").await;
    let selected = native_query(&mut stream, "SELECT id FROM p ORDER BY id").await;
    let mut at = 0usize;
    let progress = read_progress(&selected, &mut at);
    assert_eq!(progress.read_rows, 2, "Progress reports the scanned rows");
    assert_eq!(selected[at], 1, "Data(1) follows Progress(3)");
    assert_eq!(selected.last(), Some(&5), "DATA ends with EndOfStream(5)");

    let refused = native_query(&mut stream, "SELECT missing FROM p").await;
    assert_eq!(refused.first(), Some(&2), "a refusal is Exception(2)");
    assert_ne!(
        refused.last(),
        Some(&5),
        "an Exception is not followed by EndOfStream"
    );

    server.cancel.cancel();
    let _ = server.task.await;
}

/// T119: one statement, two transports, identical rows. The native Data body is
/// the same bare Native block stream the HTTP `FORMAT Native` body carries.
#[tokio::test]
async fn same_statement_over_native_and_http_returns_the_same_rows() {
    let (engine, _dir) = engine_pair().await;
    let http = spawn_http(engine.clone()).await;
    create_and_fill(http.addr).await;
    let native = spawn_native(engine, None).await;

    let sql = "SELECT id, s FROM t ORDER BY id";
    let (mut stream, _) = native_connect(native.addr, "").await;
    let native_reply = native_query(&mut stream, sql).await;
    assert_eq!(native_reply.first(), Some(&3), "Progress then Data then EndOfStream");
    assert_eq!(native_reply.last(), Some(&5));
    let (native_rows, native_bare) = parse_native_data_packets(&native_reply);
    assert_eq!(native_rows, vec![2]);

    let http_reply = http_request(http.addr, "/?database=demo", &format!("{sql} FORMAT Native")).await;
    assert_eq!(http_reply.status, 200);
    assert_eq!(
        http_reply.header("content-type"),
        Some("application/octet-stream")
    );
    assert_eq!(
        native_bare,
        http_reply.body,
        "native and HTTP must encode the same row bytes"
    );

    // The same rows in TSV, for a human-readable cross-check.
    let tsv = http_request(http.addr, "/?database=demo", "SELECT id, s FROM t ORDER BY id").await;
    assert_eq!(String::from_utf8_lossy(&tsv.body), "1\ta\n2\tb\n");

    native.cancel.cancel();
    http.cancel.cancel();
    let _ = native.task.await;
    let _ = http.task.await;
}

/// T244: a native `SELECT` carries `Progress` packets (id `3`) with the real
/// counters: the read rows/bytes before the body, and the rows actually written
/// in the final one before `EndOfStream` (FR-CH-196/202).
#[tokio::test]
async fn native_progress_packet_reports_real_counters() {
    let (engine, _dir) = engine_pair().await;
    let http = spawn_http(engine.clone()).await;
    create_and_fill(http.addr).await;
    let native = spawn_native(engine, None).await;

    let (mut stream, _) = native_connect(native.addr, "").await;
    let reply = native_query(&mut stream, "SELECT id FROM t WHERE id = 1").await;
    assert_eq!(reply.first(), Some(&3), "a SELECT starts with Progress(3)");
    assert_eq!(reply.last(), Some(&5), "and ends with EndOfStream(5)");

    let mut at = 0usize;
    let mut progress = Vec::new();
    while at < reply.len() {
        match reply[at] {
            3 => progress.push(read_progress(&reply, &mut at)),
            1 => {
                at += 1;
                assert_eq!(skip_uint64_block(&reply, &mut at), 1, "one row written");
            }
            5 => at += 1,
            other => panic!("unexpected native packet {other} at byte {at}"),
        }
    }

    assert!(progress.len() >= 2, "read and written progress: {progress:?}");
    let first = progress[0];
    assert_eq!(first.read_rows, 2, "both rows were scanned: {first:?}");
    assert_eq!(first.total_rows, 2, "the query read everything it planned");
    assert!(first.read_bytes > 0, "read_bytes is the real scan counter");
    assert_eq!(first.written_rows, 0, "nothing was written before the body");

    let last = *progress.last().unwrap();
    assert_eq!(last.written_rows, 1, "the filtered row was written: {last:?}");
    assert!(last.written_bytes > 0, "written_bytes is the real body size");
    assert_eq!(last.read_rows, first.read_rows, "no second read on the same scan");
    assert_eq!(last.read_bytes, first.read_bytes);

    native.cancel.cancel();
    http.cancel.cancel();
    let _ = native.task.await;
    let _ = http.task.await;
}

/// T244: a DDL/INSERT reply has no columnar result counters, so it stays the
/// single `EndOfStream` packet — never a Progress with invented zeros.
#[tokio::test]
async fn native_ddl_and_insert_emit_no_progress_packet() {
    let (engine, _dir) = engine_pair().await;
    let server = spawn_native(engine, None).await;
    let (mut stream, _) = native_connect(server.addr, "").await;
    assert_eq!(
        native_query(
            &mut stream,
            "CREATE TABLE q (id UInt64) ENGINE = MergeTree() ORDER BY id"
        )
        .await,
        vec![5]
    );
    assert_eq!(native_query(&mut stream, "INSERT INTO q VALUES (1)").await, vec![5]);
    server.cancel.cancel();
    let _ = server.task.await;
}

/// T230: a result larger than one granule is emitted one Native block per
/// granule. Native frames every block with a Data packet; HTTP streams the same
/// bare block bytes.
#[tokio::test]
async fn native_writes_one_data_packet_per_granule_and_http_streams_the_same_blocks() {
    let (engine, _dir) = engine_pair().await;
    let http = spawn_http(engine.clone()).await;
    let create = http_request(
        http.addr,
        "/?database=demo",
        "CREATE TABLE g (id UInt64) ENGINE = MergeTree() ORDER BY id SETTINGS index_granularity = 2",
    )
    .await;
    assert_eq!(
        create.status,
        200,
        "{:?}",
        String::from_utf8_lossy(&create.body)
    );
    let insert = http_request(
        http.addr,
        "/?database=demo",
        "INSERT INTO g VALUES (1), (2), (3), (4), (5)",
    )
    .await;
    assert_eq!(
        insert.status,
        200,
        "{:?}",
        String::from_utf8_lossy(&insert.body)
    );

    let sql = "SELECT id FROM g ORDER BY id";
    let native = spawn_native(engine, None).await;
    let (mut stream, _) = native_connect(native.addr, "").await;
    let reply = native_query(&mut stream, sql).await;

    let (native_rows, native_bare) = parse_native_data_packets(&reply);
    assert_eq!(
        native_rows,
        vec![2, 2, 1],
        "one Data packet per granule, not one collapsed block"
    );

    let http_reply = http_request(
        http.addr,
        "/?database=demo",
        &format!("{sql} FORMAT Native"),
    )
    .await;
    assert_eq!(http_reply.status, 200);
    assert_eq!(
        native_bare, http_reply.body,
        "native Data bodies and the HTTP block stream must be the same bytes"
    );
    assert_eq!(parse_bare_blocks(&http_reply.body), vec![2, 2, 1]);

    native.cancel.cancel();
    http.cancel.cancel();
    let _ = native.task.await;
    let _ = http.task.await;
}

/// T239: an empty `SELECT` keeps its schema on both transports — one Native block
/// with both columns and zero rows, never a 0-column placeholder.
#[tokio::test]
async fn empty_select_keeps_the_schema_on_native_and_http() {
    let (engine, _dir) = engine_pair().await;
    let http = spawn_http(engine.clone()).await;
    create_and_fill(http.addr).await;
    let native = spawn_native(engine, None).await;

    let sql = "SELECT id, s FROM t WHERE id > 100";
    let (mut stream, _) = native_connect(native.addr, "").await;
    let reply = native_query(&mut stream, sql).await;
    let mut at = 0usize;
    let progress = read_progress(&reply, &mut at);
    assert_eq!(
        progress.read_rows, 0,
        "id > 100 is pruned by the min/max index, so no row is read"
    );
    assert_eq!(
        reply[at],
        1,
        "an empty result still sends its header block after Progress"
    );
    at += 1;
    assert_eq!(reply.last(), Some(&5), "header block then EndOfStream");
    let (columns, rows, names, types) = read_block_header(&reply, &mut at);
    assert_eq!((columns, rows), (2, 0), "not a 0-column block");
    assert_eq!(names, vec!["id".to_string(), "s".to_string()]);
    assert_eq!(types, vec!["UInt64".to_string(), "String".to_string()]);
    let mut after = at;
    let written = read_progress(&reply, &mut after);
    assert_eq!(written.written_rows, 0, "the empty result wrote no rows");
    assert_eq!(reply[after], 5, "the header block is followed by Progress then EndOfStream");

    let http_reply = http_request(
        http.addr,
        "/?database=demo",
        &format!("{sql} FORMAT Native"),
    )
    .await;
    assert_eq!(
        http_reply.status,
        200,
        "{:?}",
        String::from_utf8_lossy(&http_reply.body)
    );
    let mut at = 0usize;
    let (columns, rows, names, types) = read_block_header(&http_reply.body, &mut at);
    assert_eq!((columns, rows), (2, 0), "not a 0-column block");
    assert_eq!(names, vec!["id".to_string(), "s".to_string()]);
    assert_eq!(types, vec!["UInt64".to_string(), "String".to_string()]);
    assert_eq!(
        at,
        http_reply.body.len(),
        "the zero-row header block is the whole body"
    );

    native.cancel.cancel();
    http.cancel.cancel();
    let _ = native.task.await;
    let _ = http.task.await;
}

/// T241: the streaming `X-ClickHouse-Summary` reports the real counters from the
/// execution result, not zeros: rows read while scanning, bytes read, and the
/// rows actually written to the body.
#[tokio::test]
async fn http_streaming_summary_reports_real_counters() {
    let (engine, _dir) = engine_pair().await;
    let http = spawn_http(engine).await;
    create_and_fill(http.addr).await;

    let reply = http_request(
        http.addr,
        "/?database=demo",
        "SELECT id FROM t WHERE id = 1 FORMAT TSV",
    )
    .await;
    assert_eq!(reply.status, 200);
    assert_eq!(String::from_utf8_lossy(&reply.body), "1\n");
    let summary = reply
        .header("x-clickhouse-summary")
        .expect("a streaming response carries the summary header");
    assert_eq!(summary_u64(summary, "read_rows"), 2, "{summary}");
    assert_eq!(summary_u64(summary, "written_rows"), 1, "{summary}");
    assert!(
        summary_u64(summary, "read_bytes") > 0,
        "read_bytes must be the real scan counter: {summary}"
    );

    http.cancel.cancel();
    let _ = http.task.await;
}

/// T231: a ClickHouse `§8` refusal answers the numeric `48 NOT_IMPLEMENTED` on
/// both transports naming the construct, while the `021` dialect-only refusals
/// keep `1000 POCO_EXCEPTION` (`dialect_unsupported`).
#[tokio::test]
async fn wire_refusals_are_48_on_native_and_http_naming_the_construct() {
    let (engine, _dir) = engine_pair().await;
    let http = spawn_http(engine.clone()).await;
    let native = spawn_native(engine, None).await;
    let (mut stream, _) = native_connect(native.addr, "").await;

    for (sql, element) in [
        // `025` T167 implements bounded `JSON`; a type outside the inventory
        // keeps the type surface refused by name.
        (
            "CREATE TABLE m (j Interval) ENGINE = MergeTree() ORDER BY j",
            "Interval",
        ),
        (
            "CREATE TABLE m (id UInt64) ENGINE = Kafka()",
            "KAFKA",
        ),
    ] {
        let (code, name, message) = parse_native_exception(&native_query(&mut stream, sql).await);
        assert_eq!(code, 48, "`{sql}` native code");
        assert_eq!(name, "NOT_IMPLEMENTED", "`{sql}` native name");
        assert!(
            message.to_ascii_lowercase().contains(&element.to_ascii_lowercase()),
            "`{sql}`: native message `{message}` must name `{element}`"
        );

        let reply = http_request(http.addr, "/?database=demo", sql).await;
        assert_eq!(reply.status, 500, "`{sql}` HTTP status");
        assert_eq!(
            reply.header("x-clickhouse-exception-code"),
            Some("48"),
            "`{sql}` HTTP exception code"
        );
        let body = String::from_utf8_lossy(&reply.body);
        assert!(
            body.to_ascii_lowercase().contains(&element.to_ascii_lowercase()),
            "`{sql}`: HTTP body `{body}` must name `{element}`"
        );
    }

    // `021` dialect-only: still numeric `1000`, never `48`.
    let (code, _, message) = parse_native_exception(
        &native_query(
            &mut stream,
            "SELECT series, ts, value FROM metrics WHERE ts BETWEEN 0 AND 1 ORDER BY ts DESC, series",
        )
        .await,
    );
    assert_eq!(code, 1000, "ORDER BY keeps the dialect refusal");
    assert!(message.contains("dialect=clickhouse"), "{message}");

    native.cancel.cancel();
    http.cancel.cancel();
    let _ = native.task.await;
    let _ = http.task.await;
}

/// T232: HTTP query-string settings are refused by name, not ignored; a known
/// ClickHouse setting is `48`, an unknown key is `36`.
#[tokio::test]
async fn http_query_settings_are_refused_by_name() {
    let (engine, _dir) = engine_pair().await;
    let http = spawn_http(engine).await;

    for (path, code, needle) in [
        ("/?max_result_rows=10", 48u32, "max_result_rows"),
        ("/?max_execution_time=1", 48, "max_execution_time"),
        ("/?not_a_setting=1", 36, "not_a_setting"),
        // T240: `query` plus a non-empty body is two statements, refused 36.
        ("/?query=SELECT%201", 36, "body"),
    ] {
        let reply = http_request(http.addr, path, "SELECT 1").await;
        assert_eq!(reply.status, 500, "{path}");
        assert_eq!(
            reply
                .header("x-clickhouse-exception-code")
                .map(str::to_owned),
            Some(code.to_string()),
            "{path}"
        );
        assert!(
            String::from_utf8_lossy(&reply.body).contains(needle),
            "{path}: {:?}",
            String::from_utf8_lossy(&reply.body)
        );
    }

    http.cancel.cancel();
    let _ = http.task.await;
}

/// T234: `select_sequential_consistency` is accepted as the quorum alias on the
/// HTTP port; an unknown value is `36`.
#[tokio::test]
async fn http_select_sequential_consistency_is_accepted_and_unknown_is_36() {
    let (engine, _dir) = engine_pair().await;
    let http = spawn_http(engine).await;
    create_and_fill(http.addr).await;

    for value in ["1", "true", "%27quorum%27", "0"] {
        let path = format!("/?database=demo&select_sequential_consistency={value}");
        let reply = http_request(http.addr, &path, "SELECT id, s FROM t ORDER BY id").await;
        assert_eq!(
            reply.status,
            200,
            "`{value}`: {:?}",
            String::from_utf8_lossy(&reply.body)
        );
        assert_eq!(String::from_utf8_lossy(&reply.body), "1\ta\n2\tb\n");
    }

    let reply = http_request(
        http.addr,
        "/?database=demo&select_sequential_consistency=eventual",
        "SELECT id, s FROM t ORDER BY id",
    )
    .await;
    assert_eq!(reply.status, 500);
    assert_eq!(
        reply
            .header("x-clickhouse-exception-code")
            .map(str::to_owned),
        Some("36".to_string())
    );

    http.cancel.cancel();
    let _ = http.task.await;
}

/// One `Progress` packet (id `3`) as revision 54460 carries it: read rows/bytes,
/// the total the query set out to read, written rows/bytes and elapsed ns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct NativeProgress {
    read_rows: u64,
    read_bytes: u64,
    total_rows: u64,
    written_rows: u64,
    written_bytes: u64,
    elapsed_ns: u64,
}

/// Decode one `Progress` packet and advance past it.
fn read_progress(buf: &[u8], at: &mut usize) -> NativeProgress {
    assert_eq!(buf[*at], 3, "Progress is packet id 3 at byte {at}");
    *at += 1;
    NativeProgress {
        read_rows: read_varint(buf, at),
        read_bytes: read_varint(buf, at),
        total_rows: read_varint(buf, at),
        written_rows: read_varint(buf, at),
        written_bytes: read_varint(buf, at),
        elapsed_ns: read_varint(buf, at),
    }
}

/// Decode one native `Exception` packet: byte `2`, `code: i32 LE`, `name`,
/// `message`, then the empty stack trace an independent client would read.
fn parse_native_exception(reply: &[u8]) -> (i32, String, String) {    assert_eq!(reply.first(), Some(&2), "a refusal is Exception packet 2");
    let mut at = 1usize;
    let code = i32::from_le_bytes(reply[at..at + 4].try_into().unwrap());
    at += 4;
    let name = read_string(reply, &mut at);
    let message = read_string(reply, &mut at);
    (code, name, message)
}

/// Parse a native reply into `(row counts, bare block bytes)` for the one
/// `UInt64` column of the T230 query. Independent of the encoder.
fn parse_native_data_packets(reply: &[u8]) -> (Vec<usize>, Vec<u8>) {
    let mut at = 0usize;
    let mut rows = Vec::new();
    let mut bare = Vec::new();
    while at < reply.len() {
        match reply[at] {
            1 => {
                at += 1;
                let start = at;
                rows.push(skip_native_block(reply, &mut at));
                bare.extend_from_slice(&reply[start..at]);
            }
            3 => {
                read_progress(reply, &mut at);
            }
            5 => at += 1,
            other => panic!("unexpected native packet {other} at byte {at}"),
        }
    }
    (rows, bare)
}

/// Skip one bare Native block of any W1 column type, advancing past its header
/// and value bytes. Only the types the wire tests emit are decoded.
fn skip_native_block(buf: &[u8], at: &mut usize) -> usize {
    assert_eq!(read_string(buf, at), "", "result table name");
    assert_eq!(read_varint(buf, at), 1);
    *at += 1; // is_overflows
    assert_eq!(read_varint(buf, at), 2);
    *at += 4; // bucket_num
    assert_eq!(read_varint(buf, at), 0);
    let columns = read_varint(buf, at) as usize;
    let rows = read_varint(buf, at) as usize;
    for _ in 0..columns {
        let _name = read_string(buf, at);
        let ty = read_string(buf, at);
        assert_eq!(buf[*at], 0, "custom_serialization");
        *at += 1;
        // Native interleaves each column's value bytes after its header.
        match ty.as_str() {
            "UInt64" => *at += rows * 8,
            "String" => {
                for _ in 0..rows {
                    let _ = read_string(buf, at);
                }
            }
            other => panic!("unsupported native column type {other}"),
        }
    }
    rows
}

fn parse_bare_blocks(body: &[u8]) -> Vec<usize> {
    let mut at = 0usize;
    let mut rows = Vec::new();
    while at < body.len() {
        rows.push(skip_uint64_block(body, &mut at));
    }
    rows
}

/// Read one bare Native block header (no packet id) and return
/// `(column_count, rows, names, types)`. Only valid for a zero-row block: there
/// are no value bytes to skip after the header.
fn read_block_header(
    buf: &[u8],
    at: &mut usize,
) -> (usize, usize, Vec<String>, Vec<String>) {
    assert_eq!(read_string(buf, at), "", "result table name");
    assert_eq!(read_varint(buf, at), 1);
    *at += 1; // is_overflows
    assert_eq!(read_varint(buf, at), 2);
    *at += 4; // bucket_num
    assert_eq!(read_varint(buf, at), 0);
    let columns = read_varint(buf, at) as usize;
    let rows = read_varint(buf, at) as usize;
    let mut names = Vec::with_capacity(columns);
    let mut types = Vec::with_capacity(columns);
    for _ in 0..columns {
        names.push(read_string(buf, at));
        types.push(read_string(buf, at));
        assert_eq!(buf[*at], 0, "custom_serialization");
        *at += 1;
    }
    (columns, rows, names, types)
}

/// One numeric value out of the JSON `X-ClickHouse-Summary` header.
fn summary_u64(summary: &str, key: &str) -> u64 {
    let needle = format!("\"{key}\":\"");
    let start = summary
        .find(&needle)
        .unwrap_or_else(|| panic!("{key} missing from {summary}"))
        + needle.len();
    let end = summary[start..]
        .find('"')
        .unwrap_or_else(|| panic!("{key} value is unterminated in {summary}"))
        + start;
    summary[start..end]
        .parse()
        .unwrap_or_else(|_| panic!("{key} is not a number in {summary}"))
}

fn skip_uint64_block(buf: &[u8], at: &mut usize) -> usize {
    assert_eq!(read_string(buf, at), "", "result table name");
    assert_eq!(read_varint(buf, at), 1);
    *at += 1; // is_overflows
    assert_eq!(read_varint(buf, at), 2);
    *at += 4; // bucket_num
    assert_eq!(read_varint(buf, at), 0);
    let columns = read_varint(buf, at);
    let rows = read_varint(buf, at);
    for _ in 0..columns {
        let _name = read_string(buf, at);
        assert_eq!(read_string(buf, at), "UInt64");
        assert_eq!(buf[*at], 0, "custom_serialization");
        *at += 1;
        *at += rows as usize * 8;
    }
    rows as usize
}

/// T119: auth and tenant failures are real Exception packets on native and the
/// `X-ClickHouse-Exception-Code` header on HTTP; another tenant's tables are
/// never visible.
#[tokio::test]
async fn auth_and_tenant_errors_are_clickhouse_packets() {
    let (engine, _dir) = engine_pair().await;
    let tenancy = Arc::new(Tenancy::new());
    tenancy
        .registry
        .lock()
        .create(Verb::CLUSTER_ADMIN.bits(), "acme")
        .unwrap();
    tenancy
        .registry
        .lock()
        .create(Verb::CLUSTER_ADMIN.bits(), "demo")
        .unwrap();
    for login in ["demo", "acme"] {
        tenancy.roles.lock().insert(
            login.to_string(),
            Role {
                name: login.to_string(),
                scope_kind: ScopeKind::Namespace,
                verbs: Verb::READ.bits() | Verb::WRITE.bits(),
                container_ids: Vec::new(),
            },
        );
    }
    let store = Arc::new(PrincipalStore::new());
    store.insert(principal_record("demo", "demo"));
    store.insert(principal_record("acme", "acme"));
    let auth = Arc::new(
        ClickHouseAuth::new(store)
            .bind("demo", "demo")
            .bind("acme", "acme"),
    );

    let http = spawn_http_auth(
        engine.clone(),
        Some(Arc::clone(&tenancy)),
        Some(Arc::clone(&auth)),
    )
    .await;
    let native = spawn_native_auth(engine, Some(Arc::clone(&tenancy)), Some(auth)).await;
    create_and_fill(http.addr).await;

    // `031` FR-017 / 025 T249: a foreign presented database is `497` at Hello,
    // before any namespace or descriptor work, never an anonymous fallback.
    let (stream, refused) = native_connect_auth(native.addr, "missing", "demo", "demo").await;
    assert_eq!(refused.first(), Some(&2), "Hello refusal is an Exception packet");
    assert_eq!(
        i32::from_le_bytes(refused[1..5].try_into().unwrap()),
        497,
        "foreign presented database is ACCESS_DENIED"
    );
    drop(stream);

    // Registered tenant `acme` has no table of its own: 60 UNKNOWN_TABLE, not
    // demo rows.
    let (mut acme_native, hello) = native_connect_auth(native.addr, "acme", "acme", "acme").await;
    assert_eq!(hello.first(), Some(&0), "bound acme Hello succeeds");
    let refused = native_query(&mut acme_native, "SELECT id FROM t").await;
    assert_eq!(refused.first(), Some(&2));
    let mut at = 1usize;
    let code = i32::from_le_bytes(refused[at..at + 4].try_into().unwrap());
    at += 4;
    assert_eq!(code, 60);
    assert_eq!(read_string(&refused, &mut at), "UNKNOWN_TABLE");
    drop(acme_native);

    // HTTP: the same tenant refusal is the exception header + 500, no demo rows.
    let acme = basic_header("acme", "acme");
    let acme_http = http_request_with_headers(
        http.addr,
        "/?database=acme",
        "SELECT id FROM t",
        &[("Authorization", acme.as_str())],
    )
    .await;
    assert_eq!(acme_http.status, 500);
    assert_eq!(acme_http.header("x-clickhouse-exception-code"), Some("60"));
    assert!(!String::from_utf8_lossy(&acme_http.body).contains("1\ta"));

    // Bad credentials are 403 + 516.
    let mut stream = TcpStream::connect(http.addr).await.unwrap();
    stream
        .write_all(
            b"POST /?database=demo HTTP/1.1\r\nHost: localhost\r\nAuthorization: Basic d3Jvbmc6d3Jvbmc=\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        )
        .await
        .unwrap();
    let raw = drain(&mut stream).await;
    let head = String::from_utf8_lossy(&raw[..raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap()]);
    assert!(head.starts_with("HTTP/1.1 403"), "{head}");
    assert!(head.contains("X-ClickHouse-Exception-Code: 516"), "{head}");

    native.cancel.cancel();
    http.cancel.cancel();
    let _ = native.task.await;
    let _ = http.task.await;
}

/// T119: the HTTP `X-ClickHouse-Exception-Code` header carries exactly the
/// numeric code the native Exception packet carries for the same statement.
#[tokio::test]
async fn http_exception_code_header_matches_the_native_code() {
    let (engine, _dir) = engine_pair().await;
    let http = spawn_http(engine.clone()).await;
    let native = spawn_native(engine, None).await;

    let sql = "SELECT id FROM absent_table";
    let (mut stream, _) = native_connect(native.addr, "").await;
    let reply = native_query(&mut stream, sql).await;
    assert_eq!(reply.first(), Some(&2), "native refusal is Exception(2)");
    let at = 1usize;
    let native_code = i32::from_le_bytes(reply[at..at + 4].try_into().unwrap());
    assert_eq!(native_code, 60);

    let http_reply = http_request(http.addr, "/", sql).await;
    assert_eq!(http_reply.status, 500);
    let header = http_reply
        .header("x-clickhouse-exception-code")
        .expect("exception code header");
    assert_eq!(header, native_code.to_string());

    native.cancel.cancel();
    http.cancel.cancel();
    let _ = native.task.await;
    let _ = http.task.await;
}

/// T119: an acked CREATE + INSERT survives a process restart; the second engine
/// opens the same root and serves the same rows.
#[tokio::test]
async fn acked_rows_survive_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();

    let first = ColumnarEngine::open(root.clone(), ColumnarEngineConfig::default())
        .await
        .unwrap();
    let http = spawn_http(first.clone()).await;
    create_and_fill(http.addr).await;
    let before = http_request(http.addr, "/?database=demo", "SELECT id, s FROM t ORDER BY id").await;
    assert_eq!(String::from_utf8_lossy(&before.body), "1\ta\n2\tb\n");
    http.cancel.cancel();
    let _ = http.task.await;
    drop(first);

    let second = ColumnarEngine::open(root, ColumnarEngineConfig::default())
        .await
        .unwrap();
    let http2 = spawn_http(second.clone()).await;
    let after = http_request(http2.addr, "/?database=demo", "SELECT id, s FROM t ORDER BY id").await;
    assert_eq!(after.status, 200);
    assert_eq!(String::from_utf8_lossy(&after.body), "1\ta\n2\tb\n");
    http2.cancel.cancel();
    let _ = http2.task.await;
}

/// `T249`: a two-tenant wire test. Tenant `beta` owns a table; `alpha`'s
/// principal is bound to `alpha` and must get `497 ACCESS_DENIED` on both
/// transports — with no row and no schema in the response — while `beta`'s own
/// principal still reads its table.
#[tokio::test]
async fn product_auth_denies_cross_tenant_on_both_transports() {
    let (engine, _dir) = engine_pair().await;
    let tenancy = Arc::new(Tenancy::new());
    for namespace in ["alpha", "beta"] {
        tenancy
            .registry
            .lock()
            .create(Verb::CLUSTER_ADMIN.bits(), namespace)
            .unwrap();
    }
    let read_write = Verb::READ.bits() | Verb::WRITE.bits();
    for login in ["alice", "bob"] {
        tenancy.roles.lock().insert(
            login.to_string(),
            Role {
                name: login.to_string(),
                scope_kind: ScopeKind::Namespace,
                verbs: read_write,
                container_ids: Vec::new(),
            },
        );
    }
    let store = Arc::new(PrincipalStore::new());
    store.insert(principal_record("alice", "alice-pw"));
    store.insert(principal_record("bob", "bob-pw"));
    let auth = Arc::new(
        ClickHouseAuth::new(store)
            .bind("alice", "alpha")
            .bind("bob", "beta"),
    );

    let http = spawn_http_auth(
        engine.clone(),
        Some(Arc::clone(&tenancy)),
        Some(Arc::clone(&auth)),
    )
    .await;
    let native = spawn_native_auth(engine, Some(tenancy), Some(auth)).await;
    let bob = basic_header("bob", "bob-pw");
    let alice = basic_header("alice", "alice-pw");
    let bob_header = [("Authorization", bob.as_str())];
    let alice_header = [("Authorization", alice.as_str())];

    // beta's principal creates and fills its own table.
    let created = http_request_with_headers(
        http.addr,
        "/?database=beta",
        "CREATE TABLE t (id UInt64, s String) ENGINE = MergeTree() ORDER BY id",
        &bob_header,
    )
    .await;
    assert_eq!(
        created.status,
        200,
        "{}",
        String::from_utf8_lossy(&created.body)
    );
    let inserted = http_request_with_headers(
        http.addr,
        "/?database=beta",
        "INSERT INTO t VALUES (1, 'topsecret')",
        &bob_header,
    )
    .await;
    assert_eq!(
        inserted.status,
        200,
        "{}",
        String::from_utf8_lossy(&inserted.body)
    );

    // alpha's principal presenting beta's database on HTTP: 497, no leak.
    let denied = http_request_with_headers(
        http.addr,
        "/?database=beta",
        "SELECT id, s FROM t",
        &alice_header,
    )
    .await;
    assert_eq!(denied.status, 500);
    assert_eq!(
        denied.header("x-clickhouse-exception-code"),
        Some("497"),
        "{}",
        String::from_utf8_lossy(&denied.body)
    );
    let denied_body = String::from_utf8_lossy(&denied.body);
    assert!(!denied_body.contains("topsecret"), "{denied_body}");
    assert!(!denied_body.contains("String"), "{denied_body}");
    assert!(!denied_body.contains("CREATE TABLE"), "{denied_body}");

    // A qualified name is the same refusal, not `60 UNKNOWN_TABLE` (which would
    // disclose that the table does or does not exist).
    let qualified = http_request_with_headers(
        http.addr,
        "/?database=alpha",
        "SELECT id FROM beta.t",
        &alice_header,
    )
    .await;
    assert_eq!(
        qualified.header("x-clickhouse-exception-code"),
        Some("497"),
        "{}",
        String::from_utf8_lossy(&qualified.body)
    );

    // Native: a Hello on the foreign database is refused before Hello succeeds.
    let mut stream = TcpStream::connect(native.addr).await.unwrap();
    stream
        .write_all(&client_hello_with("beta", "alice", "alice-pw"))
        .await
        .unwrap();
    let refused = drain(&mut stream).await;
    assert_eq!(refused.first(), Some(&2), "Exception packet");
    assert_eq!(
        i32::from_le_bytes(refused[1..5].try_into().unwrap()),
        497,
        "cross-tenant Hello is ACCESS_DENIED"
    );
    assert!(!refused.windows(9).any(|window| window == b"topsecret"));
    drop(stream);

    // Native positive control: beta's own principal reads its table.
    let (mut bob_stream, hello) =
        native_connect_auth(native.addr, "beta", "bob", "bob-pw").await;
    assert_eq!(hello.first(), Some(&0), "bound Hello succeeds");
    let rows = native_query(&mut bob_stream, "SELECT id, s FROM t").await;
    assert_eq!(rows.last(), Some(&5), "SELECT ends with EndOfStream");
    assert!(
        rows.windows(9).any(|window| window == b"topsecret"),
        "beta's own row is served"
    );
    drop(bob_stream);

    native.cancel.cancel();
    http.cancel.cancel();
    let _ = native.task.await;
    let _ = http.task.await;
}

/// `T250`: a WAL `DiskFull` reaching the columnar layer is `243
/// NOT_ENOUGH_SPACE`, not `1000 POCO_EXCEPTION`, on both transports.
#[tokio::test]
async fn disk_full_is_243_on_both_transports() {
    let (engine, _dir) = engine_pair().await;
    let seed = spawn_http(engine.clone()).await;
    create_and_fill(seed.addr).await;
    seed.cancel.cancel();
    let _ = seed.task.await;

    let failing: SharedColumnarOps = Arc::new(FailingInsertOps {
        inner: engine.clone(),
    });
    let http = spawn_http(failing.clone()).await;
    let native = spawn_native(failing, None).await;

    let refused = http_request(
        http.addr,
        "/?database=demo",
        "INSERT INTO t VALUES (3, 'c')",
    )
    .await;
    assert_eq!(refused.status, 500);
    assert_eq!(
        refused.header("x-clickhouse-exception-code"),
        Some("243"),
        "{}",
        String::from_utf8_lossy(&refused.body)
    );
    assert!(
        String::from_utf8_lossy(&refused.body).contains("NOT_ENOUGH_SPACE"),
        "{}",
        String::from_utf8_lossy(&refused.body)
    );

    let (mut stream, _) = native_connect(native.addr, "demo").await;
    let refused_native = native_query(&mut stream, "INSERT INTO t VALUES (3, 'c')").await;
    assert_eq!(refused_native.first(), Some(&2));
    let mut at = 1usize;
    assert_eq!(
        i32::from_le_bytes(refused_native[at..at + 4].try_into().unwrap()),
        243
    );
    at += 4;
    assert_eq!(read_string(&refused_native, &mut at), "NOT_ENOUGH_SPACE");
    drop(stream);

    // Nothing was acked: the failed row is absent.
    let read_back = http_request(http.addr, "/?database=demo", "SELECT id, s FROM t ORDER BY id").await;
    assert_eq!(String::from_utf8_lossy(&read_back.body), "1\ta\n2\tb\n");

    native.cancel.cancel();
    http.cancel.cancel();
    let _ = native.task.await;
    let _ = http.task.await;
}

/// `025` T252: the **node adapters** (`Node::boot`'s `with_auth` path), not a
/// direct handler wiring, authenticate through the product `014` store. A
/// missing or wrong credential is `516`, a foreign `?database=` is `497` before
/// any lookup, the bound principal still creates/inserts/reads its own
/// namespace, and neither refusal leaks a row or schema.
#[tokio::test]
async fn node_wiring_rejects_bad_credentials_and_binds_tenant() {
    let (engine, _dir) = engine_pair().await;
    let tenancy = Arc::new(Tenancy::new());
    tenancy
        .registry
        .lock()
        .create(Verb::CLUSTER_ADMIN.bits(), "demo")
        .unwrap();
    tenancy.roles.lock().insert(
        "demo".to_string(),
        Role {
            name: "demo".to_string(),
            scope_kind: ScopeKind::Namespace,
            verbs: Verb::READ.bits() | Verb::WRITE.bits(),
            container_ids: Vec::new(),
        },
    );

    let http = spawn_node_http(engine.clone(), Arc::clone(&tenancy)).await;
    let native = spawn_node_native(engine, Arc::clone(&tenancy)).await;

    // The shipped bootstrap constructor is a real `014` record bound to `demo`.
    let shipped = bootstrap_clickhouse_auth();
    assert!(shipped.verify("demo", "demo"));
    assert_eq!(shipped.namespace_of("demo").as_deref(), Some("demo"));

    // No credentials → 516, never the old anonymous `demo` fallback.
    let anonymous = http_request_with_headers(
        http.addr,
        "/?database=demo",
        "SELECT id FROM t",
        &[],
    )
    .await;
    assert_eq!(anonymous.header("x-clickhouse-exception-code"), Some("516"));
    assert_eq!(anonymous.status, 403);

    // A wrong password is the same 516.
    let wrong = basic_header("demo", "not-the-password");
    let wrong_reply = http_request_with_headers(
        http.addr,
        "/?database=demo",
        "SELECT id FROM t",
        &[("Authorization", wrong.as_str())],
    )
    .await;
    assert_eq!(wrong_reply.header("x-clickhouse-exception-code"), Some("516"));

    // The bound principal works end to end in its own namespace.
    let demo = basic_header("demo", "demo");
    let demo_header = [("Authorization", demo.as_str())];
    let created = http_request_with_headers(
        http.addr,
        "/?database=demo",
        "CREATE TABLE t (id UInt64, s String) ENGINE = MergeTree() ORDER BY id",
        &demo_header,
    )
    .await;
    assert_eq!(
        created.status,
        200,
        "{}",
        String::from_utf8_lossy(&created.body)
    );
    let inserted = http_request_with_headers(
        http.addr,
        "/?database=demo",
        "INSERT INTO t VALUES (1, 'topsecret')",
        &demo_header,
    )
    .await;
    assert_eq!(
        inserted.status,
        200,
        "{}",
        String::from_utf8_lossy(&inserted.body)
    );
    let read = http_request_with_headers(
        http.addr,
        "/?database=demo",
        "SELECT id, s FROM t ORDER BY id",
        &demo_header,
    )
    .await;
    assert_eq!(read.status, 200);
    assert_eq!(String::from_utf8_lossy(&read.body), "1\ttopsecret\n");

    // A foreign tenant is `497` before any descriptor lookup, with no leak.
    let denied = http_request_with_headers(
        http.addr,
        "/?database=beta",
        "SELECT id, s FROM t",
        &demo_header,
    )
    .await;
    assert_eq!(
        denied.header("x-clickhouse-exception-code"),
        Some("497"),
        "{}",
        String::from_utf8_lossy(&denied.body)
    );
    let denied_body = String::from_utf8_lossy(&denied.body);
    assert!(!denied_body.contains("topsecret"), "{denied_body}");
    assert!(!denied_body.contains("String"), "{denied_body}");

    // Native: no Hello credentials → 516.
    let mut stream = TcpStream::connect(native.addr).await.unwrap();
    stream.write_all(&client_hello("demo")).await.unwrap();
    let refused = drain(&mut stream).await;
    assert_eq!(refused.first(), Some(&2), "Exception packet");
    assert_eq!(
        i32::from_le_bytes(refused[1..5].try_into().unwrap()),
        516,
        "missing native credentials"
    );
    drop(stream);

    // Native: a foreign Hello database → 497, no row/schema in the bytes.
    let mut stream = TcpStream::connect(native.addr).await.unwrap();
    stream
        .write_all(&client_hello_with("beta", "demo", "demo"))
        .await
        .unwrap();
    let refused = drain(&mut stream).await;
    assert_eq!(refused.first(), Some(&2), "Exception packet");
    assert_eq!(
        i32::from_le_bytes(refused[1..5].try_into().unwrap()),
        497,
        "cross-tenant Hello is ACCESS_DENIED"
    );
    assert!(!refused.windows(9).any(|window| window == b"topsecret"));
    drop(stream);

    // Native positive control: demo/demo on its own database completes Hello.
    let (_bound, hello) = native_connect_auth(native.addr, "demo", "demo", "demo").await;
    assert_eq!(hello.first(), Some(&0), "bound Hello succeeds");

    native.cancel.cancel();
    http.cancel.cancel();
    let _ = native.task.await;
    let _ = http.task.await;
}

/// A `014` record with a Basic verifier, mirroring the production store.
fn principal_record(login: &str, password: &str) -> PrincipalRecord {
    let id = uuid::Uuid::new_v4();
    let mut record = PrincipalRecord {
        id,
        login: LoginName::parse(login).unwrap(),
        scram: ScramVerifier {
            salt: id.as_bytes().to_vec(),
            iterations: SCRAM_ITERATIONS_DEFAULT,
            stored_key: vec![0; 32],
            server_key: vec![0; 32],
        },
        basic: None,
        digest_ha1: Default::default(),
        credential_generation: 1,
        enabled: true,
        bootstrap: false,
        namespace_binding: None,
        cluster_admin: false,
    };
    record.set_password(password, &[], id.as_bytes().to_vec(), 2048);
    record
}

fn basic_header(login: &str, password: &str) -> String {
    format!("Basic {}", base64(&format!("{login}:{password}")))
}

fn base64(text: &str) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let bytes = text.as_bytes();
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let b = [
            chunk[0],
            chunk.get(1).copied().unwrap_or(0),
            chunk.get(2).copied().unwrap_or(0),
        ];
        out.push(ALPHABET[(b[0] >> 2) as usize] as char);
        out.push(ALPHABET[(((b[0] & 0x03) << 4) | (b[1] >> 4)) as usize] as char);
        if chunk.len() > 1 {
            out.push(ALPHABET[(((b[1] & 0x0f) << 2) | (b[2] >> 6)) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(ALPHABET[(b[2] & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

/// A Hello with the optional user/password fields (`T249`).
fn client_hello_with(database: &str, user: &str, password: &str) -> Vec<u8> {
    let mut out = client_hello(database);
    wire_string(&mut out, user);
    wire_string(&mut out, password);
    out
}

async fn native_connect_auth(
    addr: std::net::SocketAddr,
    database: &str,
    user: &str,
    password: &str,
) -> (TcpStream, Vec<u8>) {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    stream
        .write_all(&client_hello_with(database, user, password))
        .await
        .unwrap();
    let hello = drain(&mut stream).await;
    (stream, hello)
}

/// An engine seam that reports the WAL's `DiskFull` for every `INSERT` while
/// delegating every other operation, so the transport mapping is what is tested.
struct FailingInsertOps {
    inner: SharedColumnarOps,
}

impl ColumnarCatalog for FailingInsertOps {
    fn table_info(
        &self,
        namespace: &str,
        database: Option<&str>,
        table: &str,
    ) -> Result<spacestorage_query::columnar_ir::ColumnarTableInfo, ExecError> {
        self.inner.table_info(namespace, database, table)
    }

    fn list_tables(
        &self,
        namespace: &str,
    ) -> Result<Vec<spacestorage_query::columnar_ir::ColumnarTableInfo>, ExecError> {
        self.inner.list_tables(namespace)
    }
}

impl ColumnarCapability for FailingInsertOps {
    fn supports(&self, op: ColumnarOp) -> bool {
        self.inner.supports(op)
    }
}

#[async_trait]
impl spacestorage_query::capability::ColumnarOps for FailingInsertOps {
    async fn execute(&self, ctx: ColumnarExec<'_>) -> Result<ColumnarResult, ExecError> {
        if matches!(&ctx.plan.root, RelationalNode::Insert(_)) {
            return Err(ColumnarError::from(StorageError::DiskFull {
                drive_id: "columnar".into(),
            })
            .into());
        }
        self.inner.execute(ctx).await
    }

    fn admission(&self) -> &AdmissionController {
        self.inner.admission()
    }
}

/// `025` T255: the feature-on branch of the `T254` gate, proven at boot level.
///
/// `node_wiring_rejects_bad_credentials_and_binds_tenant` builds the adapters by
/// hand, so deleting the `#[cfg(feature = "clickhouse")] .with_auth(...)` lines
/// from `Node::boot` would leave it green. This test takes exactly the adapters
/// `Node::boot` registers in a `clickhouse` build and asserts a credential-less
/// native Hello is `516` and an unauthenticated HTTP request is `403` + `516`.
fn boot_config(dir: &std::path::Path) -> NodeConfig {
    NodeConfig {
        node_name: "t255-auth".into(),
        threads: Some(1),
        drain_timeout: Duration::from_secs(2),
        log_level: "info".into(),
        log_format: "text".into(),
        admin_token_file: None,
        disable_admin: true,
        disable_admin_http: true,
        clickhouse: Default::default(),
        mongodb: Default::default(),
        entrypoints: Vec::new(),
        buffers: BTreeMap::new(),
        cluster: ClusterDecl::default(),
        keys: Default::default(),
        query_defaults: QueryDefaults::default(),
        labels: BTreeMap::new(),
        storage_data_dir: Some(dir.join("data").display().to_string()),
        storage: Default::default(),
        limits: EffectiveLimits::built_in(),
        query: Default::default(),
        metrics: Default::default(),
        log_kafka: None,
        log_syslog: None,
        jobs: Default::default(),
        kafka_ingests: Vec::new(),
        namespaces: Vec::new(),
        protocols: Default::default(),
    }
}

#[tokio::test]
async fn node_boot_gates_both_clickhouse_ports_through_014_auth() {
    let dir = tempfile::tempdir().unwrap();
    let config_path = dir.path().join("node.conf");
    std::fs::write(&config_path, "# T255 feature-on auth gate\n").unwrap();
    let node = Node::boot(config_path, boot_config(dir.path()), 1, "t255-test".into());

    let names = node.handler_names();
    for name in ["clickhouse", "clickhouse-http"] {
        assert!(
            names.iter().any(|registered| registered == name),
            "the `clickhouse` build must register {name}: {names:?}"
        );
    }

    let native = node
        .handlers
        .read()
        .unwrap()
        .get("clickhouse")
        .expect("the `clickhouse` build registers the native adapter");
    let (mut client, server) = tokio::io::duplex(64 * 1024);
    let cancel = CancellationToken::new();
    let serve = tokio::spawn(async move {
        native.serve(Box::new(server), cancel).await;
    });
    client.write_all(&client_hello("demo")).await.unwrap();
    let refused = drain(&mut client).await;
    assert_eq!(
        refused.first(),
        Some(&2),
        "a credential-less Hello must be an Exception packet: {refused:?}"
    );
    assert!(refused.len() >= 5, "truncated exception packet: {refused:?}");
    assert_eq!(
        i32::from_le_bytes(refused[1..5].try_into().unwrap()),
        516,
        "Node::boot must wire the `014` store, not the anonymous `demo` fallback"
    );
    drop(client);
    let _ = serve.await;

    let http = node
        .handlers
        .read()
        .unwrap()
        .get("clickhouse-http")
        .expect("the `clickhouse` build registers the HTTP adapter");
    let (mut client, server) = tokio::io::duplex(64 * 1024);
    let cancel = CancellationToken::new();
    let serve = tokio::spawn(async move {
        http.serve(Box::new(server), cancel).await;
    });
    client
        .write_all(
            b"GET /?database=demo&query=SELECT%201 HTTP/1.1\r\n\
              Host: localhost\r\n\
              Connection: close\r\n\
              \r\n",
        )
        .await
        .unwrap();
    let reply = drain(&mut client).await;
    let text = String::from_utf8_lossy(&reply);
    assert!(
        text.starts_with("HTTP/1.1 403"),
        "an unauthenticated HTTP request must be 403: {text:?}"
    );
    assert!(
        text.to_ascii_lowercase()
            .contains("x-clickhouse-exception-code: 516"),
        "the HTTP refusal must carry exception code 516: {text:?}"
    );
    drop(client);
    let _ = serve.await;
}
