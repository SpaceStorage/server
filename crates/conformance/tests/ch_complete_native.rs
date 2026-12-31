//! `025` T216 gate: stock-client native gaps refused by name (`FR-CH-198`,
//! `CH-PROTO-007/008`).
//!
//! The native port implements a **simplified** Query frame
//! (`packet 1 | len-prefixed SQL`) extended with the real trailing fields
//! (`settings | stage | compression | query`). This gate proves, over a real
//! loopback TCP socket against the real handler and engine, that:
//!
//! - the simplified frame and its documented empty-settings tail still execute;
//! - a frame declaring native **LZ4/ZSTD compression** is refused as `48` by
//!   name, and the connection stays usable (the frame was consumed);
//! - a **non-empty settings block** is refused as `48` by name;
//! - a **full stock-client Query frame** (`query_id` + `ClientInfo` + …) is
//!   refused as `62` at the first unexpected field, naming `client_info` and the
//!   byte offset, and the connection closes because the frame boundary is
//!   unknown;
//! - a pipelined `Ping` after a Query is still answered, so the tail logic never
//!   swallows the next packet.
//!
//! No ClickHouse binary and no LZ4 codec is used: the claim is the refusal, not
//! compression (`contracts/wire-refusals.md` §1.1, matrix `CH-PROTO-007/008`).

#![cfg(all(feature = "ch-core", unix))]

use std::sync::{Arc, RwLock};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use spacestorage_columnar::engine::{ColumnarEngine, ColumnarEngineConfig};
use spacestorage_handler_clickhouse::ClickHouseNativeHandler;
use spacestorage_query::capability::SharedColumnarOps;
use spacestorage_types::ContainerCatalog;

const REVISION: u64 = 54460;
const TABLE: &str = "t";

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

fn client_hello() -> Vec<u8> {
    let mut out = vec![0];
    wire_string(&mut out, "conformance-client");
    varint(&mut out, 24);
    varint(&mut out, 8);
    varint(&mut out, REVISION);
    varint(&mut out, 1);
    wire_string(&mut out, "demo");
    // `031` FR-017: every Hello carries explicit credentials.
    wire_string(&mut out, "demo");
    wire_string(&mut out, "demo");
    out
}

/// The simplified frame: packet `1`, the SQL string, and nothing else.
fn simplified_query(sql: &str) -> Vec<u8> {
    let mut out = vec![1];
    wire_string(&mut out, sql);
    out
}

/// The simplified frame with the real trailing fields the protocol sends after
/// the query text: empty settings, `stage`, `compression`, empty query.
fn query_with_tail(sql: &str, settings: &[(&str, &str)], compression: u64) -> Vec<u8> {
    let mut out = simplified_query(sql);
    for (name, value) in settings {
        wire_string(&mut out, name);
        wire_string(&mut out, value);
        varint(&mut out, 0); // important
    }
    varint(&mut out, 0); // empty settings name terminates the block
    varint(&mut out, 2); // stage: Complete
    varint(&mut out, compression);
    wire_string(&mut out, ""); // query text: already carried above
    out
}

/// A plausible stock `ClientInfo` (revision 54460): `query_kind` first, then the
/// fields a real client sends before settings/stage/compression/query.
fn stock_client_info() -> Vec<u8> {
    let mut out = Vec::new();
    out.push(1); // query_kind: INITIAL_QUERY
    wire_string(&mut out, ""); // initial_user
    wire_string(&mut out, ""); // initial_query_id
    wire_string(&mut out, ""); // initial_address host
    out.extend_from_slice(&0u16.to_le_bytes()); // initial_address port
    out.extend_from_slice(&0u64.to_le_bytes()); // initial_query_start_time_microseconds
    out.push(1); // interface: TCP
    wire_string(&mut out, "operator"); // os_user
    wire_string(&mut out, "laptop"); // client_hostname
    wire_string(&mut out, "ClickHouse client"); // client_name
    varint(&mut out, 24); // client_version_major
    varint(&mut out, 8); // client_version_minor
    varint(&mut out, REVISION); // client_revision
    wire_string(&mut out, ""); // quota_key
    varint(&mut out, 0); // distributed_depth
    varint(&mut out, 1); // client_version_patch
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

struct Server {
    addr: std::net::SocketAddr,
    task: JoinHandle<()>,
    cancel: CancellationToken,
}

async fn spawn_native(engine: SharedColumnarOps) -> Server {
    let catalog = Arc::new(RwLock::new(ContainerCatalog::new()));
    let handler = ClickHouseNativeHandler::with_demo(catalog).with_columnar(engine);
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
    Server {
        addr,
        task,
        cancel,
    }
}

/// One live engine served on the native port, with `t` created and one row in it.
async fn lab() -> (Server, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let engine = ColumnarEngine::open(dir.path().to_path_buf(), ColumnarEngineConfig::default())
        .await
        .unwrap();
    let server = spawn_native(engine).await;
    let (mut stream, hello) = connect(server.addr).await;
    assert_eq!(hello.first(), Some(&0), "the server Hello is packet 0");
    assert_eq!(
        send(&mut stream, &simplified_query(&format!(
            "CREATE TABLE {TABLE} (id UInt64, v UInt64) ENGINE = MergeTree() ORDER BY id"
        )))
        .await,
        vec![5],
        "DDL answers one EndOfStream"
    );
    assert_eq!(
        send(&mut stream, &simplified_query(&format!("INSERT INTO {TABLE} VALUES (1, 10), (2, 20)"))).await,
        vec![5],
        "INSERT answers one EndOfStream"
    );
    drop(stream);
    (server, dir)
}

async fn connect(addr: std::net::SocketAddr) -> (TcpStream, Vec<u8>) {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    stream.write_all(&client_hello()).await.unwrap();
    let hello = drain(&mut stream).await;
    (stream, hello)
}

async fn send(stream: &mut TcpStream, frame: &[u8]) -> Vec<u8> {
    stream.write_all(frame).await.unwrap();
    drain(stream).await
}

/// Decode an `Exception` packet (`2 | code i32 | name | message | stack | 0`).
fn parse_exception(reply: &[u8]) -> (i32, String, String) {
    assert_eq!(reply.first(), Some(&2), "a refusal is Exception packet 2");
    let mut at = 1usize;
    let code = i32::from_le_bytes(reply[at..at + 4].try_into().unwrap());
    at += 4;
    let name = read_string(reply, &mut at);
    let message = read_string(reply, &mut at);
    (code, name, message)
}

/// A successful `SELECT` reply starts with `Progress` (`3`) and ends with
/// `EndOfStream` (`5`); it is never an `Exception` (`2`).
fn assert_select_succeeded(reply: &[u8]) {
    assert_eq!(reply.first(), Some(&3), "Progress precedes the Data packet: {reply:?}");
    assert_eq!(reply.last(), Some(&5), "SELECT ends with EndOfStream: {reply:?}");
}

/// The simplified frame is still the wire, with and without the documented
/// empty-settings tail.
#[tokio::test]
async fn the_simplified_frame_and_the_empty_settings_tail_both_execute() {
    let (server, _dir) = lab().await;
    let (mut stream, _) = connect(server.addr).await;

    let plain = send(&mut stream, &simplified_query(&format!("SELECT id FROM {TABLE} ORDER BY id"))).await;
    assert_select_succeeded(&plain);

    // The same statement with the real tail: empty settings, Complete, no
    // compression, empty trailing query text.
    let tailed = send(
        &mut stream,
        &query_with_tail(&format!("SELECT id FROM {TABLE} ORDER BY id"), &[], 0),
    )
    .await;
    assert_select_succeeded(&tailed);

    server.cancel.cancel();
    let _ = server.task.await;
}

/// A frame declaring native compression is refused as `48` by name, and the
/// fully consumed frame leaves the connection usable.
#[tokio::test]
async fn native_compression_is_refused_by_name_and_the_connection_survives() {
    let (server, _dir) = lab().await;
    let (mut stream, _) = connect(server.addr).await;

    for compression in [1u64, 2] {
        let reply = send(
            &mut stream,
            &query_with_tail(
                &format!("SELECT id FROM {TABLE}"),
                &[],
                compression,
            ),
        )
        .await;
        let (code, name, message) = parse_exception(&reply);
        assert_eq!(code, 48, "LZ4/ZSTD is a 48: {message}");
        assert_eq!(name, "NOT_IMPLEMENTED");
        assert!(
            message.contains("native block compression"),
            "the refusal names native block compression: {message}"
        );
        assert!(
            message.contains("uncompressed Native only"),
            "the refusal states the supported form: {message}"
        );
    }

    // The frame was consumed, so the connection still answers control packets.
    stream.write_all(&[4]).await.unwrap();
    assert_eq!(drain(&mut stream).await, vec![4], "Ping answers Pong");

    server.cancel.cancel();
    let _ = server.task.await;
}

/// A non-empty settings block is refused as `48` by name; the documented wire
/// carries settings only when they are empty.
#[tokio::test]
async fn non_empty_query_settings_are_refused_by_name() {
    let (server, _dir) = lab().await;
    let (mut stream, _) = connect(server.addr).await;

    let reply = send(
        &mut stream,
        &query_with_tail(
            &format!("SELECT id FROM {TABLE}"),
            &[("max_threads", "4")],
            0,
        ),
    )
    .await;
    let (code, name, message) = parse_exception(&reply);
    assert_eq!(code, 48, "{message}");
    assert_eq!(name, "NOT_IMPLEMENTED");
    assert!(
        message.contains("native Query settings"),
        "the refusal names Query settings: {message}"
    );

    server.cancel.cancel();
    let _ = server.task.await;
}

/// A full stock-client Query frame is refused as `62` at the first unexpected
/// field, naming `client_info` and its byte offset; the connection then closes
/// because the frame boundary is unknown.
#[tokio::test]
async fn a_full_stock_client_query_frame_is_refused_at_client_info_with_the_offset() {
    let (server, _dir) = lab().await;
    let (mut stream, _) = connect(server.addr).await;

    // packet 1 | empty query_id | ClientInfo | ...
    let mut frame = vec![1];
    wire_string(&mut frame, "");
    let client_info_at = frame.len();
    assert_eq!(client_info_at, 2, "client_info follows packet 1 and the id length");
    frame.extend_from_slice(&stock_client_info());
    varint(&mut frame, 0); // empty settings
    varint(&mut frame, 2); // stage
    varint(&mut frame, 0); // compression
    wire_string(&mut frame, &format!("SELECT id FROM {TABLE}"));

    let reply = send(&mut stream, &frame).await;
    let (code, name, message) = parse_exception(&reply);
    assert_eq!(code, 62, "a stock Query frame is a 62: {message}");
    assert_eq!(name, "SYNTAX_ERROR");
    assert!(
        message.contains("client_info"),
        "the refusal names the first unimplemented field: {message}"
    );
    assert!(
        message.contains(&format!("byte offset {client_info_at}")),
        "the refusal carries the byte offset: {message}"
    );
    assert!(
        message.contains("simplified Query frame"),
        "the refusal names the supported wire: {message}"
    );

    // The server closed the desynchronised stream: a read returns nothing more.
    assert!(
        drain(&mut stream).await.is_empty(),
        "a stock frame closes the connection"
    );

    server.cancel.cancel();
    let _ = server.task.await;
}

/// A pipelined `Ping` after a Query is still answered: the tail logic must not
/// swallow the next packet.
#[tokio::test]
async fn a_pipelined_ping_after_a_query_is_still_answered() {
    let (server, _dir) = lab().await;
    let (mut stream, _) = connect(server.addr).await;

    let mut frames = simplified_query(&format!("SELECT id FROM {TABLE} ORDER BY id"));
    frames.push(4); // Ping
    let reply = send(&mut stream, &frames).await;
    assert_eq!(
        reply.last(),
        Some(&4),
        "the pipelined Ping answers Pong after the query reply: {reply:?}"
    );
    assert_eq!(
        reply[..reply.len() - 1].last(),
        Some(&5u8),
        "the query reply precedes the Pong: {reply:?}"
    );

    server.cancel.cancel();
    let _ = server.task.await;
}
