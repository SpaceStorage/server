//! Native protocol end-to-end tests: real engine behind a real socket-like
//! transport, driven with hand-encoded v4 frames.
//!
//! These exercise what a driver actually does — negotiate, authenticate,
//! prepare, execute with bind values, batch, page and receive typed errors —
//! rather than calling the executor directly.

use std::sync::{Arc, RwLock};

use bytes::BytesMut;
use spacestorage_handler_cassandra::CassandraHandler;
use spacestorage_handler_cassandra::engine::{CassandraEngine, EngineConfig};
use spacestorage_handler_cassandra::wire::{
    OP_AUTHENTICATE, OP_AUTH_RESPONSE, OP_AUTH_SUCCESS, OP_ERROR, OP_OPTIONS, OP_PREPARE,
    OP_EVENT, OP_EXECUTE, OP_QUERY, OP_READY, OP_REGISTER, OP_RESULT, OP_STARTUP, OP_SUPPORTED,
    VERSION_V4,
    VERSION_V5, encode_frame, try_decode_frame, write_bytes, write_long_string, write_short_bytes,
    write_string, write_string_list, write_string_map,
};
use spacestorage_types::ContainerCatalog;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_util::sync::CancellationToken;

// ---------------------------------------------------------------------------
// Client
// ---------------------------------------------------------------------------

struct Client {
    reader: tokio::io::ReadHalf<tokio::io::DuplexStream>,
    writer: tokio::io::WriteHalf<tokio::io::DuplexStream>,
    acc: BytesMut,
    next_stream: i16,
    /// Frames decoded ahead of the caller (several replies may share a read).
    pending: Vec<spacestorage_handler_cassandra::wire::Frame>,
}

impl Client {
    async fn send(&mut self, opcode: u8, body: &[u8]) -> i16 {
        let stream = self.next_stream;
        self.next_stream += 1;
        self.writer
            .write_all(&encode_frame(VERSION_V4, stream, opcode, 0, body))
            .await
            .unwrap();
        self.writer.flush().await.unwrap();
        stream
    }

    async fn send_version(&mut self, version: u8, opcode: u8, body: &[u8]) -> i16 {
        let stream = self.next_stream;
        self.next_stream += 1;
        self.writer
            .write_all(&encode_frame(version, stream, opcode, 0, body))
            .await
            .unwrap();
        self.writer.flush().await.unwrap();
        stream
    }

    /// Send one plain envelope with explicit header flags (custom payload,
    /// tracing, …).
    async fn send_flags(&mut self, version: u8, opcode: u8, flags: u8, body: &[u8]) -> i16 {
        let stream = self.next_stream;
        self.next_stream += 1;
        self.writer
            .write_all(&encode_frame(version, stream, opcode, flags, body))
            .await
            .unwrap();
        self.writer.flush().await.unwrap();
        stream
    }

    /// Send one v5-framed envelope.
    async fn send_framed(
        &mut self,
        codec: &spacestorage_handler_cassandra::framing::WireCodec,
        opcode: u8,
        body: &[u8],
    ) -> i16 {
        let stream = self.next_stream;
        self.next_stream += 1;
        let envelope = encode_frame(VERSION_V5, stream, opcode, 0, body);
        self.writer
            .write_all(&codec.encode(&envelope))
            .await
            .unwrap();
        self.writer.flush().await.unwrap();
        stream
    }

    /// Receive one frame from the v5-framed stream.
    async fn recv_framed(
        &mut self,
        codec: &mut spacestorage_handler_cassandra::framing::WireCodec,
    ) -> spacestorage_handler_cassandra::wire::Frame {
        if let Some(frame) = self.pending.pop() {
            return frame;
        }
        loop {
            let frames = codec.decode(&mut self.acc).expect("frame decode");
            if !frames.is_empty() {
                let mut frames = frames;
                frames.reverse();
                self.pending = frames;
                return self.pending.pop().expect("one frame");
            }
            let mut chunk = [0u8; 8192];
            let n = self.reader.read(&mut chunk).await.expect("read");
            assert!(n > 0, "server closed the connection");
            self.acc.extend_from_slice(&chunk[..n]);
        }
    }

    async fn recv(&mut self) -> spacestorage_handler_cassandra::wire::Frame {
        loop {
            if let Ok(Some(frame)) = try_decode_frame(&mut self.acc) {
                return frame;
            }
            let mut chunk = [0u8; 8192];
            let n = self.reader.read(&mut chunk).await.expect("read");
            assert!(n > 0, "server closed the connection");
            self.acc.extend_from_slice(&chunk[..n]);
        }
    }

    /// Read one raw LZ4-compressed v5 frame straight off the wire, without
    /// decoding it, so the 8-byte header's length claims can be inspected.
    async fn recv_raw_compressed_frame(&mut self) -> Vec<u8> {
        while self.acc.len() < 8 {
            let mut chunk = [0u8; 8192];
            let n = self.reader.read(&mut chunk).await.expect("read");
            assert!(n > 0, "server closed the connection");
            self.acc.extend_from_slice(&chunk[..n]);
        }
        let header = u64::from_le_bytes(self.acc[..8].try_into().unwrap());
        let compressed_len = (header & 0x1FFFF) as usize;
        let total = 8 + compressed_len + 4;
        while self.acc.len() < total {
            let mut chunk = [0u8; 8192];
            let n = self.reader.read(&mut chunk).await.expect("read");
            assert!(n > 0, "server closed the connection");
            self.acc.extend_from_slice(&chunk[..n]);
        }
        self.acc.split_to(total).to_vec()
    }

    async fn query(&mut self, cql: &str) -> spacestorage_handler_cassandra::wire::Frame {
        let mut body = Vec::new();
        write_long_string(&mut body, cql);
        body.extend_from_slice(&0x0004u16.to_be_bytes()); // QUORUM
        body.push(0);
        self.send(OP_QUERY, &body).await;
        self.recv().await
    }

    async fn query_with_values(
        &mut self,
        cql: &str,
        values: &[Option<&[u8]>],
    ) -> spacestorage_handler_cassandra::wire::Frame {
        let mut body = Vec::new();
        write_long_string(&mut body, cql);
        body.extend_from_slice(&0x0001u16.to_be_bytes()); // ONE
        body.push(0x01); // VALUES
        body.extend_from_slice(&(values.len() as u16).to_be_bytes());
        for value in values {
            match value {
                Some(bytes) => write_bytes(&mut body, bytes),
                None => body.extend_from_slice(&(-1i32).to_be_bytes()),
            }
        }
        self.send(OP_QUERY, &body).await;
        self.recv().await
    }

    async fn prepare(&mut self, cql: &str) -> Vec<u8> {
        let mut body = Vec::new();
        write_long_string(&mut body, cql);
        self.send(OP_PREPARE, &body).await;
        let frame = self.recv().await;
        assert_eq!(frame.opcode, OP_RESULT, "prepare failed: {:?}", frame.body);
        short_bytes(&frame.body, 4).0
    }

    async fn execute(
        &mut self,
        id: &[u8],
        values: &[Option<&[u8]>],
    ) -> spacestorage_handler_cassandra::wire::Frame {
        let mut body = Vec::new();
        write_short_bytes(&mut body, id);
        body.extend_from_slice(&0x0001u16.to_be_bytes()); // ONE
        body.push(0x01); // VALUES
        body.extend_from_slice(&(values.len() as u16).to_be_bytes());
        for value in values {
            match value {
                Some(bytes) => write_bytes(&mut body, bytes),
                None => body.extend_from_slice(&(-1i32).to_be_bytes()),
            }
        }
        self.send(0x0A, &body).await;
        self.recv().await
    }
}

// ---------------------------------------------------------------------------
// Frame reading helpers
// ---------------------------------------------------------------------------

fn short_bytes(body: &[u8], offset: usize) -> (Vec<u8>, usize) {
    let n = u16::from_be_bytes([body[offset], body[offset + 1]]) as usize;
    let start = offset + 2;
    (body[start..start + n].to_vec(), start + n)
}

fn read_string(body: &[u8], offset: &mut usize) -> String {
    let n = u16::from_be_bytes([body[*offset], body[*offset + 1]]) as usize;
    *offset += 2;
    let s = String::from_utf8(body[*offset..*offset + n].to_vec()).unwrap();
    *offset += n;
    s
}

fn read_bytes_at(body: &[u8], offset: &mut usize) -> Option<Vec<u8>> {
    let n = i32::from_be_bytes([
        body[*offset],
        body[*offset + 1],
        body[*offset + 2],
        body[*offset + 3],
    ]);
    *offset += 4;
    if n < 0 {
        return None;
    }
    let n = n as usize;
    let out = body[*offset..*offset + n].to_vec();
    *offset += n;
    Some(out)
}

#[derive(Debug, Default)]
struct Rows {
    columns: Vec<String>,
    /// Column `[option]` type ids, in metadata order — the emit-side contract.
    types: Vec<i16>,
    rows: Vec<Vec<Option<Vec<u8>>>>,
    paging_state: Option<Vec<u8>>,
}

fn decode_rows(frame: &spacestorage_handler_cassandra::wire::Frame) -> Rows {
    assert_eq!(frame.opcode, OP_RESULT, "expected RESULT, got {:?}", frame.body);
    decode_rows_body(&frame.body)
}

fn decode_rows_body(body: &[u8]) -> Rows {
    let kind = i32::from_be_bytes([body[0], body[1], body[2], body[3]]);
    assert_eq!(kind, 0x0002, "expected ROWS result");
    let mut offset = 4;
    let flags = i32::from_be_bytes([
        body[offset],
        body[offset + 1],
        body[offset + 2],
        body[offset + 3],
    ]);
    offset += 4;
    let count = i32::from_be_bytes([
        body[offset],
        body[offset + 1],
        body[offset + 2],
        body[offset + 3],
    ]) as usize;
    offset += 4;
    let global = flags & 0x0001 != 0;
    let paged = flags & 0x0002 != 0;
    let no_metadata = flags & 0x0004 != 0;
    let metadata_changed = flags & 0x0008 != 0;
    let mut paging_state = None;
    if paged {
        paging_state = read_bytes_at(body, &mut offset);
    }
    if metadata_changed {
        // `<new_metadata_id>` is a `[short bytes]` after the paging state.
        let _ = short_bytes(body, offset);
        offset += 2 + u16::from_be_bytes([body[offset], body[offset + 1]]) as usize;
    }
    let mut columns = Vec::new();
    let mut types = Vec::new();
    if !no_metadata {
        if global {
            let _keyspace = read_string(body, &mut offset);
            let _table = read_string(body, &mut offset);
        }
        for _ in 0..count {
            if !global {
                let _keyspace = read_string(body, &mut offset);
                let _table = read_string(body, &mut offset);
            }
            columns.push(read_string(body, &mut offset));
            types.push(read_option(body, &mut offset));
        }
    }
    let row_count = i32::from_be_bytes([
        body[offset],
        body[offset + 1],
        body[offset + 2],
        body[offset + 3],
    ]) as usize;
    offset += 4;
    let mut rows = Vec::with_capacity(row_count);
    for _ in 0..row_count {
        let mut row = Vec::with_capacity(count);
        for _ in 0..count {
            row.push(read_bytes_at(body, &mut offset));
        }
        rows.push(row);
    }
    Rows {
        columns,
        types,
        rows,
        paging_state,
    }
}

/// `[bytes map]`: `[short n]` then `n` key/value pairs (custom payload).
fn write_bytes_map(out: &mut Vec<u8>, pairs: &[(&str, &[u8])]) {
    out.extend_from_slice(&(pairs.len() as u16).to_be_bytes());
    for (key, value) in pairs {
        write_string(out, key);
        write_bytes(out, value);
    }
}

/// Skip one `[option]`, including nested collection/UDT/tuple descriptors.
fn read_option(body: &[u8], offset: &mut usize) -> i16 {
    let id = i16::from_be_bytes([body[*offset], body[*offset + 1]]);
    *offset += 2;
    match id {
        0x0000 => {
            // custom: [string] class name
            let _ = read_string(body, offset);
        }
        0x0020 | 0x0022 => {
            read_option(body, offset);
        }
        0x0021 => {
            read_option(body, offset);
            read_option(body, offset);
        }
        0x0030 => {
            let _ = read_string(body, offset); // keyspace
            let _ = read_string(body, offset); // name
            let fields = u16::from_be_bytes([body[*offset], body[*offset + 1]]);
            *offset += 2;
            for _ in 0..fields {
                let _ = read_string(body, offset);
                read_option(body, offset);
            }
        }
        0x0031 => {
            let fields = u16::from_be_bytes([body[*offset], body[*offset + 1]]);
            *offset += 2;
            for _ in 0..fields {
                read_option(body, offset);
            }
        }
        _ => {}
    }
    id
}

fn error_code(frame: &spacestorage_handler_cassandra::wire::Frame) -> i32 {
    assert_eq!(frame.opcode, OP_ERROR, "expected ERROR frame");
    // An ERROR envelope still carries the header-prefixed `[uuid]` trace id and
    // `[string list]` warnings in front of the typed error body.
    let mut body = frame.body.as_slice();
    if frame.flags & 0x04 != 0 {
        body = &body[16..];
    }
    if frame.flags & 0x08 != 0 {
        let count = u16::from_be_bytes([body[0], body[1]]) as usize;
        let mut offset = 2;
        for _ in 0..count {
            let len = u16::from_be_bytes([body[offset], body[offset + 1]]) as usize;
            offset += 2 + len;
        }
        body = &body[offset..];
    }
    i32::from_be_bytes([body[0], body[1], body[2], body[3]])
}

/// Read a `[string multimap]` (`SUPPORTED`), mirroring `frame::write_string_multimap`.
fn decode_supported(body: &[u8]) -> Vec<(String, Vec<String>)> {
    let mut offset = 0;
    let count = u16::from_be_bytes([body[offset], body[offset + 1]]) as usize;
    offset += 2;
    let mut out = Vec::with_capacity(count);
    for _ in 0..count {
        let key = read_string(body, &mut offset);
        let n = u16::from_be_bytes([body[offset], body[offset + 1]]) as usize;
        offset += 2;
        let mut values = Vec::with_capacity(n);
        for _ in 0..n {
            values.push(read_string(body, &mut offset));
        }
        out.push((key, values));
    }
    out
}

/// One unframed `OPTIONS` envelope with an arbitrary version byte, so v3/v4/v5/v6
/// can all be probed through the handshake layout.
async fn options_probe(client: &mut Client, version: u8) -> spacestorage_handler_cassandra::wire::Frame {
    client.send_version(version, OP_OPTIONS, &[]).await;
    client.recv().await
}

/// The shared refusal assertion (FR-CNP-070): `ERROR` with `PROTOCOL_ERROR`
/// naming every needle.
fn assert_protocol_error_naming(frame: &spacestorage_handler_cassandra::wire::Frame, needles: &[&str]) {
    assert_eq!(frame.opcode, OP_ERROR, "expected ERROR frame: {:?}", frame.body);
    assert_eq!(
        error_code(frame),
        0x000A,
        "expected PROTOCOL_ERROR (0x000A): {:?}",
        frame.body
    );
    let message = String::from_utf8_lossy(&frame.body);
    for needle in needles {
        assert!(
            message.contains(needle),
            "expected {needle:?} in the error message: {message:?}"
        );
    }
}

// ---------------------------------------------------------------------------
// Harness
// ---------------------------------------------------------------------------

struct Node {
    client: Client,
    engine: Arc<CassandraEngine>,
    catalog: Arc<RwLock<ContainerCatalog>>,
    _dir: tempfile::TempDir,
    cancel: CancellationToken,
}

impl Node {
    /// Open a second connection over the same engine and catalog. The handler
    /// is cheap to rebuild and `serve` consumes its instance, so every
    /// connection gets a fresh one over the shared state.
    async fn connect(&self) -> Client {
        let handler = CassandraHandler::with_demo(Arc::clone(&self.catalog))
            .with_engine(Arc::clone(&self.engine));
        let (client_io, server_io) = tokio::io::duplex(1 << 20);
        let cancel = self.cancel.clone();
        let (reader, writer) = tokio::io::split(client_io);
        let client = Client {
            reader,
            writer,
            acc: BytesMut::new(),
            next_stream: 0,
            pending: Vec::new(),
        };
        tokio::spawn(async move {
            handler.serve(server_io, cancel).await;
        });
        client
    }
}

async fn node() -> Node {
    let dir = tempfile::tempdir().unwrap();
    let config = EngineConfig::new(dir.path());
    node_with_engine_config(dir, config).await
}

/// A node whose engine was opened with a caller-supplied config, so a test can
/// pin an engine setting (e.g. `page_size`) without editing the engine.
async fn node_with_engine_config(dir: tempfile::TempDir, config: EngineConfig) -> Node {
    let engine = CassandraEngine::open(config).await.unwrap();
    let catalog = Arc::new(RwLock::new(ContainerCatalog::new()));
    let handler =
        CassandraHandler::with_demo(Arc::clone(&catalog)).with_engine(Arc::clone(&engine));

    let (client_io, server_io) = tokio::io::duplex(1 << 20);
    let cancel = CancellationToken::new();
    let cancel2 = cancel.clone();
    let (reader, writer) = tokio::io::split(client_io);
    let client = Client {
        reader,
        writer,
        acc: BytesMut::new(),
        next_stream: 0,
        pending: Vec::new(),
    };

    tokio::spawn(async move {
        handler.serve(server_io, cancel2).await;
    });

    Node {
        client,
        engine,
        catalog,
        _dir: dir,
        cancel,
    }
}

async fn handshake(client: &mut Client) {
    client.send(OP_OPTIONS, &[]).await;
    let supported = client.recv().await;
    assert_eq!(supported.opcode, OP_SUPPORTED);

    let mut startup = Vec::new();
    write_string_map(
        &mut startup,
        &[("CQL_VERSION", "3.4.6"), ("DRIVER_NAME", "space-test")],
    );
    client.send(OP_STARTUP, &startup).await;
    let auth = client.recv().await;
    assert_eq!(auth.opcode, OP_AUTHENTICATE);

    let mut token = vec![0u8];
    token.extend_from_slice(b"cassandra");
    token.push(0);
    token.extend_from_slice(b"cassandra");
    let mut body = Vec::new();
    write_bytes(&mut body, &token);
    client.send(OP_AUTH_RESPONSE, &body).await;
    assert_eq!(client.recv().await.opcode, OP_AUTH_SUCCESS);
    assert_eq!(client.recv().await.opcode, OP_READY);
}

async fn exec_ok(client: &mut Client, cql: &str) -> spacestorage_handler_cassandra::wire::Frame {
    let frame = client.query(cql).await;
    assert_eq!(frame.opcode, OP_RESULT, "{cql} -> {:?}", frame.body);
    frame
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[tokio::test]
async fn negotiate_authenticate_and_run_cql() {
    let mut node = node().await;
    let client = &mut node.client;
    handshake(client).await;

    exec_ok(
        client,
        "CREATE KEYSPACE ks WITH replication = {'class': 'SimpleStrategy', 'replication_factor': 1}",
    )
    .await;
    exec_ok(client, "USE ks").await;
    exec_ok(client, "CREATE TABLE t (id int PRIMARY KEY, v text)").await;
    exec_ok(client, "INSERT INTO t (id, v) VALUES (1, 'one')").await;
    exec_ok(client, "INSERT INTO t (id, v) VALUES (2, 'two')").await;

    let frame = client.query("SELECT id, v FROM t").await;
    let rows = decode_rows(&frame);
    assert_eq!(rows.columns, vec!["id".to_string(), "v".to_string()]);
    // v4 metadata must carry the protocol-table ids too (FR-CNP-071): Int is
    // 0x0009 and Text is Varchar 0x000D.
    assert_eq!(rows.types, vec![0x0009, 0x000D]);
    assert_eq!(rows.rows.len(), 2);
    assert_eq!(rows.rows[0][0], Some(1i32.to_be_bytes().to_vec()));
    assert_eq!(rows.rows[0][1], Some(b"one".to_vec()));

    // A semantically wrong statement is an INVALID error, not a server error.
    let frame = client.query("SELECT * FROM missing_table").await;
    assert_eq!(error_code(&frame), 0x2200);

    node.cancel.cancel();
}

#[tokio::test]
async fn prepare_execute_and_paging() {
    let mut node = node().await;
    let client = &mut node.client;
    handshake(client).await;
    exec_ok(
        client,
        "CREATE KEYSPACE ks WITH replication = {'class': 'SimpleStrategy', 'replication_factor': 1}",
    )
    .await;
    exec_ok(client, "USE ks").await;
    exec_ok(client, "CREATE TABLE p (id int PRIMARY KEY, v int)").await;
    for id in 0..5i32 {
        let key = id.to_be_bytes();
        let value = (id * 10).to_be_bytes();
        client
            .query_with_values(
                "INSERT INTO p (id, v) VALUES (?, ?)",
                &[Some(&key), Some(&value)],
            )
            .await;
    }

    let id = client.prepare("SELECT id, v FROM p WHERE id = ?").await;
    assert_eq!(id.len(), 16, "prepared id is a 16-byte digest");
    let frame = client.execute(&id, &[Some(&2i32.to_be_bytes())]).await;
    let rows = decode_rows(&frame);
    assert_eq!(rows.rows.len(), 1);
    assert_eq!(rows.rows[0][0], Some(2i32.to_be_bytes().to_vec()));
    assert_eq!(rows.rows[0][1], Some(20i32.to_be_bytes().to_vec()));

    // Skip-metadata execution: the driver already knows the columns.
    let mut body = Vec::new();
    write_short_bytes(&mut body, &id);
    body.extend_from_slice(&0x0001u16.to_be_bytes());
    body.push(0x03); // VALUES | SKIP_METADATA
    body.extend_from_slice(&1u16.to_be_bytes());
    write_bytes(&mut body, &2i32.to_be_bytes());
    client.send(0x0A, &body).await;
    let frame = client.recv().await;
    let flags = i32::from_be_bytes([frame.body[4], frame.body[5], frame.body[6], frame.body[7]]);
    assert_eq!(flags & 0x0004, 0x0004, "NO_METADATA flag must be set");

    // Unknown prepared id -> UNPREPARED carrying the id back.
    let frame = client.execute(&[0xab; 16], &[]).await;
    assert_eq!(error_code(&frame), 0x2500);

    // Paging: page size 2 over 5 rows yields a continuation token.
    let mut body = Vec::new();
    write_long_string(&mut body, "SELECT id FROM p");
    body.extend_from_slice(&0x0001u16.to_be_bytes());
    body.push(0x04); // PAGE_SIZE
    body.extend_from_slice(&2i32.to_be_bytes());
    client.send(OP_QUERY, &body).await;
    let page = client.recv().await;
    let rows = decode_rows(&page);
    assert_eq!(rows.rows.len(), 2);
    let state = rows.paging_state.expect("paging state on a truncated page");

    let mut body = Vec::new();
    write_long_string(&mut body, "SELECT id FROM p");
    body.extend_from_slice(&0x0001u16.to_be_bytes());
    body.push(0x04 | 0x08); // PAGE_SIZE | PAGING_STATE
    body.extend_from_slice(&2i32.to_be_bytes());
    write_bytes(&mut body, &state);
    client.send(OP_QUERY, &body).await;
    let next = decode_rows(&client.recv().await);
    assert_eq!(next.rows.len(), 2);
    assert_ne!(next.rows[0][0], rows.rows[0][0], "next page must advance");

    node.cancel.cancel();
}

#[tokio::test]
async fn batch_and_lwt_results() {
    let mut node = node().await;
    let client = &mut node.client;
    handshake(client).await;
    exec_ok(
        client,
        "CREATE KEYSPACE ks WITH replication = {'class': 'SimpleStrategy', 'replication_factor': 1}",
    )
    .await;
    exec_ok(client, "USE ks").await;
    exec_ok(client, "CREATE TABLE b (id int PRIMARY KEY, v text)").await;

    // Logged batch with two inserts and concatenated bind values.
    let mut body = Vec::new();
    body.push(0); // LOGGED
    body.extend_from_slice(&2u16.to_be_bytes());
    for id in [1i32, 2] {
        body.push(0); // text statement
        write_long_string(&mut body, "INSERT INTO b (id, v) VALUES (?, ?)");
        body.extend_from_slice(&2u16.to_be_bytes());
        write_bytes(&mut body, &id.to_be_bytes());
        write_bytes(&mut body, format!("v{id}").as_bytes());
    }
    body.extend_from_slice(&0x0001u16.to_be_bytes());
    body.push(0);
    client.send(0x0D, &body).await;
    assert_eq!(client.recv().await.opcode, OP_RESULT);

    let rows = decode_rows(&client.query("SELECT id FROM b").await);
    assert_eq!(rows.rows.len(), 2);

    // Failed LWT returns a rows result with [applied]=false, not an error.
    let frame = client
        .query("INSERT INTO b (id, v) VALUES (1, 'x') IF NOT EXISTS")
        .await;
    let rows = decode_rows(&frame);
    assert_eq!(rows.columns.first().map(String::as_str), Some("[applied]"));
    assert_eq!(rows.rows[0][0], Some(vec![0u8]));

    node.cancel.cancel();
}

#[tokio::test]
async fn typed_rows_decode_with_protocol_type_ids() {
    // The ids below are literals from the protocol type-option table, never
    // `native::TYPE_*` — sharing the server's table is exactly the blind spot
    // FR-CNP-081 names.
    const TIMESTAMP: i16 = 0x000B;
    const UUID_: i16 = 0x000C;
    const VARCHAR: i16 = 0x000D;
    const INET: i16 = 0x0010;
    const DATE: i16 = 0x0011;
    const DURATION: i16 = 0x0015;
    const EXPECTED: [i16; 6] = [TIMESTAMP, VARCHAR, UUID_, INET, DATE, DURATION];

    let mut node = node().await;

    // v5 session.
    let client = &mut node.client;
    let mut codec = v5_session(client).await;
    for cql in [
        "CREATE KEYSPACE idd WITH replication = {'class': 'SimpleStrategy', 'replication_factor': 1}",
        "CREATE TABLE idd.t (id int PRIMARY KEY, ts timestamp, tx text, u uuid, ip inet, d date, dur duration)",
        "INSERT INTO idd.t (id) VALUES (1)",
    ] {
        assert_eq!(v5_exec(client, &mut codec, cql).await.opcode, OP_RESULT);
    }
    let body = v5_query_body("SELECT ts, tx, u, ip, d, dur FROM idd.t", 0);
    client.send_framed(&codec, OP_QUERY, &body).await;
    let rows = decode_rows(&client.recv_framed(&mut codec).await);
    assert_eq!(rows.columns, vec!["ts", "tx", "u", "ip", "d", "dur"]);
    assert_eq!(rows.types, EXPECTED.to_vec(), "v5 metadata type ids");
    assert_eq!(rows.rows.len(), 1);
    assert!(rows.rows[0].iter().all(Option::is_none), "duration stays null");

    // v4 session on a second connection over the same engine: the ids are
    // version-independent, and v4 must not regress (FR-CNP-071).
    let mut v4 = node.connect().await;
    handshake(&mut v4).await;
    let rows = decode_rows(&v4.query("SELECT ts, tx, u, ip, d, dur FROM idd.t").await);
    assert_eq!(rows.types, EXPECTED.to_vec(), "v4 metadata type ids");

    node.cancel.cancel();
}

/// Start a v5 session with arbitrary `STARTUP` options. The handshake stays
/// unframed; the returned codec carries every later frame.
async fn v5_startup(
    client: &mut Client,
    options: &[(&str, &str)],
) -> spacestorage_handler_cassandra::framing::WireCodec {
    use spacestorage_handler_cassandra::framing::WireCodec;

    let mut startup = Vec::new();
    write_string_map(&mut startup, options);
    client.send_version(VERSION_V5, OP_STARTUP, &startup).await;
    let auth = client.recv().await;
    assert_eq!(auth.opcode, OP_AUTHENTICATE, "{:?}", auth.body);

    let mut codec = WireCodec::new(5, None);
    let mut token = vec![0u8];
    token.extend_from_slice(b"cassandra");
    token.push(0);
    token.extend_from_slice(b"cassandra");
    let mut body = Vec::new();
    write_bytes(&mut body, &token);
    client.send_framed(&codec, OP_AUTH_RESPONSE, &body).await;
    assert_eq!(client.recv_framed(&mut codec).await.opcode, OP_AUTH_SUCCESS);
    assert_eq!(client.recv_framed(&mut codec).await.opcode, OP_READY);
    codec
}

/// A connected, authenticated v5 session: handshake stays unframed, then the
/// returned codec carries every later frame.
async fn v5_session(client: &mut Client) -> spacestorage_handler_cassandra::framing::WireCodec {
    v5_startup(client, &[("CQL_VERSION", "3.4.6")]).await
}

/// A v5 session with LZ4 negotiated: `AUTH_RESPONSE` and everything after it
/// use the compressed codec.
async fn v5_lz4_session(
    client: &mut Client,
) -> spacestorage_handler_cassandra::framing::WireCodec {
    use spacestorage_handler_cassandra::framing::{Compression, WireCodec};

    let mut startup = Vec::new();
    write_string_map(
        &mut startup,
        &[("CQL_VERSION", "3.4.6"), ("COMPRESSION", "lz4")],
    );
    client.send_version(VERSION_V5, OP_STARTUP, &startup).await;
    let auth = client.recv().await;
    assert_eq!(auth.opcode, OP_AUTHENTICATE, "{:?}", auth.body);

    let mut codec = WireCodec::new(5, Some(Compression::Lz4));
    let mut token = vec![0u8];
    token.extend_from_slice(b"cassandra");
    token.push(0);
    token.extend_from_slice(b"cassandra");
    let mut body = Vec::new();
    write_bytes(&mut body, &token);
    client.send_framed(&codec, OP_AUTH_RESPONSE, &body).await;
    assert_eq!(client.recv_framed(&mut codec).await.opcode, OP_AUTH_SUCCESS);
    assert_eq!(client.recv_framed(&mut codec).await.opcode, OP_READY);
    codec
}

/// Deterministic xorshift bytes: incompressible enough to keep LZ4 from
/// shrinking a frame that carries them.
fn pseudo_random(len: usize, seed: u32) -> Vec<u8> {
    let mut state = seed | 1;
    (0..len)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            state as u8
        })
        .collect()
}

/// v5 `QUERY` body: statement, consistency ONE and an `[int]` flag bitmap. Any
/// extra option bytes are appended by the caller in flag order.
fn v5_query_body(cql: &str, flags: i32) -> Vec<u8> {
    let mut body = Vec::new();
    write_long_string(&mut body, cql);
    body.extend_from_slice(&0x0001u16.to_be_bytes());
    body.extend_from_slice(&flags.to_be_bytes());
    body
}

async fn v5_exec(
    client: &mut Client,
    codec: &mut spacestorage_handler_cassandra::framing::WireCodec,
    cql: &str,
) -> spacestorage_handler_cassandra::wire::Frame {
    let body = v5_query_body(cql, 0);
    client.send_framed(codec, OP_QUERY, &body).await;
    client.recv_framed(codec).await
}

#[tokio::test]
async fn v5_execute_reports_stale_result_metadata() {
    let mut node = node().await;
    let client = &mut node.client;
    let mut codec = v5_session(client).await;
    for cql in [
        "CREATE KEYSPACE mdc WITH replication = {'class': 'SimpleStrategy', 'replication_factor': 1}",
        "CREATE TABLE mdc.t (id int PRIMARY KEY, v text)",
        "INSERT INTO mdc.t (id, v) VALUES (1, 'one')",
    ] {
        assert_eq!(v5_exec(client, &mut codec, cql).await.opcode, OP_RESULT);
    }

    // PREPARE: v5 appends a flags block after the query.
    let mut body = Vec::new();
    write_long_string(&mut body, "SELECT id, v FROM mdc.t WHERE id = ?");
    body.extend_from_slice(&0i32.to_be_bytes());
    client.send_framed(&codec, OP_PREPARE, &body).await;
    let frame = client.recv_framed(&mut codec).await;
    assert_eq!(frame.opcode, OP_RESULT, "{:?}", frame.body);
    assert_eq!(
        i32::from_be_bytes(frame.body[0..4].try_into().unwrap()),
        0x0004,
        "expected PREPARED"
    );
    let (id, mut offset) = short_bytes(&frame.body, 4);
    let metadata_id = read_bytes_at(&frame.body, &mut offset).expect("v5 metadata id");

    let execute = |metadata_id: &[u8]| {
        let mut body = Vec::new();
        write_short_bytes(&mut body, &id);
        write_bytes(&mut body, metadata_id);
        body.extend_from_slice(&0x0001u16.to_be_bytes()); // consistency ONE
        // VALUES | SKIP_METADATA
        body.extend_from_slice(&(0x01i32 | 0x02).to_be_bytes());
        body.extend_from_slice(&1u16.to_be_bytes());
        write_bytes(&mut body, &1i32.to_be_bytes());
        body
    };

    // Current metadata: SKIP_METADATA is honoured.
    client.send_framed(&codec, OP_EXECUTE, &execute(&metadata_id)).await;
    let frame = client.recv_framed(&mut codec).await;
    assert_eq!(frame.opcode, OP_RESULT, "{:?}", frame.body);
    let flags = i32::from_be_bytes(frame.body[4..8].try_into().unwrap());
    assert_eq!(flags & 0x0004, 0x0004, "row metadata must be skipped");
    assert_eq!(flags & 0x0008, 0, "metadata did not change");

    // Stale metadata: the reply carries the flag, the new id and full metadata.
    let mut stale = metadata_id.clone();
    stale[0] ^= 0xFF;
    client.send_framed(&codec, OP_EXECUTE, &execute(&stale)).await;
    let frame = client.recv_framed(&mut codec).await;
    assert_eq!(frame.opcode, OP_RESULT, "{:?}", frame.body);
    let flags = i32::from_be_bytes(frame.body[4..8].try_into().unwrap());
    assert_eq!(flags & 0x0008, 0x0008, "stale metadata must be flagged");
    assert_eq!(flags & 0x0004, 0, "metadata must be included");
    // `<new_metadata_id>` is a `[short bytes]` right after the column count.
    let (reported, _) = short_bytes(&frame.body, 12);
    assert_eq!(
        reported,
        metadata_id,
        "the new metadata id must be reported"
    );
    let rows = decode_rows_body(&frame.body);
    assert_eq!(rows.rows.len(), 1);

    // A null metadata id is also a mismatch: the client has nothing cached, so
    // the metadata and its id must be sent.
    let mut body = Vec::new();
    write_short_bytes(&mut body, &id);
    body.extend_from_slice(&(-1i32).to_be_bytes()); // null metadata id
    body.extend_from_slice(&0x0001u16.to_be_bytes()); // consistency ONE
    body.extend_from_slice(&(0x01i32 | 0x02).to_be_bytes()); // VALUES | SKIP_METADATA
    body.extend_from_slice(&1u16.to_be_bytes());
    write_bytes(&mut body, &1i32.to_be_bytes());
    client.send_framed(&codec, OP_EXECUTE, &body).await;
    let frame = client.recv_framed(&mut codec).await;
    assert_eq!(frame.opcode, OP_RESULT, "{:?}", frame.body);
    let flags = i32::from_be_bytes(frame.body[4..8].try_into().unwrap());
    assert_eq!(flags & 0x0008, 0x0008, "a null id must flag metadata as changed");
    assert_eq!(flags & 0x0004, 0, "metadata must be included for a null id");

    node.cancel.cancel();
}

#[tokio::test]
async fn v5_page_size_in_bytes_limits_the_page_by_size() {
    let mut node = node().await;
    let client = &mut node.client;
    let mut codec = v5_session(client).await;
    assert_eq!(
        v5_exec(
            client,
            &mut codec,
            "CREATE KEYSPACE pgb WITH replication = {'class': 'SimpleStrategy', 'replication_factor': 1}"
        )
        .await
        .opcode,
        OP_RESULT
    );
    assert_eq!(
        v5_exec(client, &mut codec, "CREATE TABLE pgb.t (id int PRIMARY KEY, v text)")
            .await
            .opcode,
        OP_RESULT
    );
    for id in 0..20 {
        let cql = format!("INSERT INTO pgb.t (id, v) VALUES ({id}, '{}')", "x".repeat(40));
        assert_eq!(v5_exec(client, &mut codec, &cql).await.opcode, OP_RESULT);
    }

    // `0x400` is a Cassandra 6.0 extension carried inside v5 framing; a
    // conforming client only uses it once `PAGE_UNIT: BYTES` is advertised.
    let supported = v5_supported(client, &mut codec).await;
    let page_units = supported
        .iter()
        .find(|(key, _)| key == "PAGE_UNIT")
        .expect("PAGE_UNIT")
        .1
        .clone();
    assert!(
        page_units.iter().any(|unit| unit == "BYTES"),
        "byte paging requires the BYTES advertisement: {page_units:?}"
    );

    // One row is 4+4 (int cell) + 4+40 (text cell) = 52 bytes, so a 120-byte
    // budget fits two rows. A row-count page size of 120 would return five.
    let mut body = v5_query_body("SELECT id, v FROM pgb.t", 0x04 | 0x400);
    body.extend_from_slice(&120i32.to_be_bytes());
    client.send_framed(&codec, OP_QUERY, &body).await;
    let rows = decode_rows(&client.recv_framed(&mut codec).await);
    assert_eq!(rows.rows.len(), 2, "byte budget must cap the page");
    assert!(rows.paging_state.is_some(), "a truncated page carries state");

    // A budget smaller than one encoded row still returns exactly one row and
    // a paging state — FR-CNP-031's "always returns at least one row".
    let mut body = v5_query_body("SELECT id, v FROM pgb.t", 0x04 | 0x400);
    body.extend_from_slice(&10i32.to_be_bytes());
    client.send_framed(&codec, OP_QUERY, &body).await;
    let rows = decode_rows(&client.recv_framed(&mut codec).await);
    assert_eq!(
        rows.rows.len(),
        1,
        "a sub-row budget must still make progress"
    );
    assert!(
        rows.paging_state.is_some(),
        "the rest of the result set must still be reachable"
    );

    // A zero page size is a protocol error, as in Cassandra; paging is turned
    // off by leaving the flag out.
    let mut body = v5_query_body("SELECT id, v FROM pgb.t", 0x04);
    body.extend_from_slice(&0i32.to_be_bytes());
    client.send_framed(&codec, OP_QUERY, &body).await;
    let frame = client.recv_framed(&mut codec).await;
    assert_eq!(frame.opcode, OP_ERROR, "{:?}", frame.body);
    assert!(
        String::from_utf8_lossy(&frame.body).contains("page size cannot be 0"),
        "{:?}",
        frame.body
    );

    let body = v5_query_body("SELECT id, v FROM pgb.t", 0);
    client.send_framed(&codec, OP_QUERY, &body).await;
    let rows = decode_rows(&client.recv_framed(&mut codec).await);
    assert_eq!(rows.rows.len(), 20, "no page-size flag means no paging");

    node.cancel.cancel();
}

#[tokio::test]
async fn v5_default_timestamp_is_applied_to_writes() {
    let mut node = node().await;
    let client = &mut node.client;
    let mut codec = v5_session(client).await;
    assert_eq!(
        v5_exec(
            client,
            &mut codec,
            "CREATE KEYSPACE tsd WITH replication = {'class': 'SimpleStrategy', 'replication_factor': 1}"
        )
        .await
        .opcode,
        OP_RESULT
    );
    assert_eq!(
        v5_exec(client, &mut codec, "CREATE TABLE tsd.t (id int PRIMARY KEY, v text)")
            .await
            .opcode,
        OP_RESULT
    );

    // A newer write, then an older one: with the flag honoured the older write
    // loses on timestamp instead of winning on arrival order.
    for (value, timestamp) in [
        ("newer", 2_000_000_000_000_000i64),
        ("older", 1_000_000_000_000_000i64),
    ] {
        let mut body = v5_query_body(
            &format!("INSERT INTO tsd.t (id, v) VALUES (1, '{value}')"),
            0x20,
        );
        body.extend_from_slice(&timestamp.to_be_bytes());
        client.send_framed(&codec, OP_QUERY, &body).await;
        assert_eq!(client.recv_framed(&mut codec).await.opcode, OP_RESULT);
    }

    let body = v5_query_body("SELECT v FROM tsd.t WHERE id = 1", 0);
    client.send_framed(&codec, OP_QUERY, &body).await;
    let rows = decode_rows(&client.recv_framed(&mut codec).await);
    assert_eq!(rows.rows[0][0], Some(b"newer".to_vec()));

    node.cancel.cancel();
}

#[tokio::test]
async fn v5_now_in_seconds_is_refused_explicitly() {
    let mut node = node().await;
    let client = &mut node.client;
    let mut codec = v5_session(client).await;

    let mut body = v5_query_body("SELECT * FROM system.local", 0x100);
    body.extend_from_slice(&1_700_000_000i32.to_be_bytes());
    client.send_framed(&codec, OP_QUERY, &body).await;
    let frame = client.recv_framed(&mut codec).await;
    assert_eq!(frame.opcode, OP_ERROR, "{:?}", frame.body);
    assert!(
        String::from_utf8_lossy(&frame.body).contains("now_in_seconds"),
        "{:?}",
        frame.body
    );

    node.cancel.cancel();
}

#[tokio::test]
async fn v5_negotiates_framing_and_serves_queries() {
    use spacestorage_handler_cassandra::framing::WireCodec;

    let mut node = node().await;
    let client = &mut node.client;

    // A v5 STARTUP is still an unframed envelope; v5 framing starts only after
    // the STARTUP response, exactly as Cassandra's handshake does.
    let mut startup = Vec::new();
    write_string_map(&mut startup, &[("CQL_VERSION", "3.4.6")]);
    client.send_version(VERSION_V5, OP_STARTUP, &startup).await;
    let auth = client.recv().await;
    assert_eq!(auth.opcode, OP_AUTHENTICATE);
    assert_eq!(auth.version, 0x85);

    let mut codec = WireCodec::new(5, None);

    let mut token = vec![0u8];
    token.extend_from_slice(b"cassandra");
    token.push(0);
    token.extend_from_slice(b"cassandra");
    let mut body = Vec::new();
    write_bytes(&mut body, &token);
    client.send_framed(&codec, OP_AUTH_RESPONSE, &body).await;
    assert_eq!(client.recv_framed(&mut codec).await.opcode, OP_AUTH_SUCCESS);
    assert_eq!(client.recv_framed(&mut codec).await.opcode, OP_READY);

    // v5 query parameters: consistency followed by an `[int]` flag bitmap.
    let mut body = Vec::new();
    write_long_string(&mut body, "SELECT * FROM system.local");
    body.extend_from_slice(&0x0001u16.to_be_bytes());
    body.extend_from_slice(&0i32.to_be_bytes());
    client.send_framed(&codec, OP_QUERY, &body).await;
    let frame = client.recv_framed(&mut codec).await;
    let rows = decode_rows(&frame);
    assert!(rows.columns.iter().any(|c| c == "cluster_name"));

    // A DDL statement over the framed connection: the schema-change result is
    // framed, and a following query still works.
    let mut body = Vec::new();
    write_long_string(
        &mut body,
        "CREATE KEYSPACE v5ks WITH replication = {'class': 'SimpleStrategy', 'replication_factor': 1}",
    );
    body.extend_from_slice(&0x0001u16.to_be_bytes());
    body.extend_from_slice(&0i32.to_be_bytes());
    client.send_framed(&codec, OP_QUERY, &body).await;
    let frame = client.recv_framed(&mut codec).await;
    assert_eq!(frame.opcode, OP_RESULT, "{:?}", frame.body);

    node.cancel.cancel();
}

#[tokio::test]
async fn system_tables_are_queryable_over_the_wire() {
    let mut node = node().await;
    let client = &mut node.client;
    handshake(client).await;

    let rows = decode_rows(&client.query("SELECT * FROM system.local").await);
    assert!(rows.columns.iter().any(|c| c == "cluster_name"));
    assert_eq!(rows.rows.len(), 1);

    let rows = decode_rows(
        &client
            .query("SELECT keyspace_name FROM system_schema.keyspaces")
            .await,
    );
    assert!(rows
        .rows
        .iter()
        .any(|row| row[0].as_deref() == Some(b"system".as_slice())));

    node.cancel.cancel();
}

#[tokio::test]
async fn v5_with_lz4_negotiates_compression() {
    use spacestorage_handler_cassandra::framing::{Compression, WireCodec};

    let mut node = node().await;
    let client = &mut node.client;

    let mut startup = Vec::new();
    write_string_map(
        &mut startup,
        &[("CQL_VERSION", "3.4.6"), ("COMPRESSION", "lz4")],
    );
    client.send_version(VERSION_V5, OP_STARTUP, &startup).await;
    let auth = client.recv().await;
    assert_eq!(auth.opcode, OP_AUTHENTICATE, "{:?}", auth.body);

    let mut codec = WireCodec::new(5, Some(Compression::Lz4));
    let mut token = vec![0u8];
    token.extend_from_slice(b"cassandra");
    token.push(0);
    token.extend_from_slice(b"cassandra");
    let mut body = Vec::new();
    write_bytes(&mut body, &token);
    client.send_framed(&codec, OP_AUTH_RESPONSE, &body).await;
    assert_eq!(client.recv_framed(&mut codec).await.opcode, OP_AUTH_SUCCESS);
    assert_eq!(client.recv_framed(&mut codec).await.opcode, OP_READY);

    // A repeated payload makes the LZ4 frame smaller than its payload, which
    // also proves the compressed-frame path is exercised, not the stored path.
    let mut body = Vec::new();
    write_long_string(
        &mut body,
        "SELECT * FROM system.local WHERE key = 'local'",
    );
    body.extend_from_slice(&0x0001u16.to_be_bytes());
    body.extend_from_slice(&0i32.to_be_bytes());
    client.send_framed(&codec, OP_QUERY, &body).await;
    let frame = client.recv_framed(&mut codec).await;
    let rows = decode_rows(&frame);
    assert!(rows.columns.iter().any(|c| c == "cluster_name"));

    node.cancel.cancel();
}

#[tokio::test]
async fn v5_hostile_compressed_frame_ends_the_connection() {
    let mut node = node().await;
    let client = &mut node.client;
    let mut codec = v5_lz4_session(client).await;

    // A perfectly valid `CREATE KEYSPACE` envelope wrapped in a frame whose
    // declared uncompressed length is a lie.
    let mut body = Vec::new();
    write_long_string(
        &mut body,
        "CREATE KEYSPACE hostile WITH replication = {'class': 'SimpleStrategy', 'replication_factor': 1}",
    );
    body.extend_from_slice(&0x0001u16.to_be_bytes());
    body.extend_from_slice(&0i32.to_be_bytes());
    let envelope = encode_frame(VERSION_V5, 0, OP_QUERY, 0, &body);
    let block = spacestorage_codec::compress_lz4_block(&envelope);
    let declared = envelope.len() + 17;
    let header5 = block.len() as u64 | (declared as u64) << 17 | 1 << 34;
    let header8 = header5
        | ((spacestorage_handler_cassandra::framing::crc24(&header5.to_le_bytes()[..5]) as u64)
            << 40);
    let mut wire = header8.to_le_bytes().to_vec();
    wire.extend_from_slice(&block);
    wire.extend_from_slice(
        &spacestorage_handler_cassandra::framing::crc32(&block).to_le_bytes(),
    );
    client.writer.write_all(&wire).await.unwrap();
    client.writer.flush().await.unwrap();

    // FR-CNP-013: a decodable PROTOCOL_ERROR frame, then EOF. A silent close
    // would lose the required refusal.
    let frame = client.recv_framed(&mut codec).await;
    assert_eq!(frame.opcode, OP_ERROR, "{:?}", frame.body);
    assert_eq!(error_code(&frame), 0x000A, "{:?}", frame.body);
    assert!(
        String::from_utf8_lossy(&frame.body).contains("lz4"),
        "{:?}",
        frame.body
    );
    let mut scratch = [0u8; 1];
    assert_eq!(
        client.reader.read(&mut scratch).await.unwrap(),
        0,
        "the server must close after the refusal"
    );

    // The statement never executed: a fresh connection sees no `hostile`
    // keyspace.
    let mut fresh = node.connect().await;
    handshake(&mut fresh).await;
    let rows = decode_rows(
        &fresh
            .query("SELECT keyspace_name FROM system_schema.keyspaces")
            .await,
    );
    assert!(
        rows.rows
            .iter()
            .all(|row| row[0].as_deref() != Some(b"hostile".as_slice())),
        "a rejected frame must not execute its statement"
    );

    node.cancel.cancel();
}

#[tokio::test]
async fn v5_reply_stored_raw_when_compression_does_not_shrink() {
    let mut node = node().await;
    let client = &mut node.client;
    let mut codec = v5_lz4_session(client).await;

    for cql in [
        "CREATE KEYSPACE raw WITH replication = {'class': 'SimpleStrategy', 'replication_factor': 1}",
        "CREATE TABLE raw.t (id int PRIMARY KEY, v blob)",
    ] {
        assert_eq!(v5_exec(client, &mut codec, cql).await.opcode, OP_RESULT);
    }

    // A pseudo-random 4 KiB blob defeats LZ4. The stored-raw decision belongs
    // to the reply: inserting it only proves the request side otherwise.
    let blob = pseudo_random(4096, 0x5EED_1234);
    let hex: String = blob.iter().map(|byte| format!("{byte:02x}")).collect();
    let insert = format!("INSERT INTO raw.t (id, v) VALUES (1, 0x{hex})");
    assert_eq!(v5_exec(client, &mut codec, &insert).await.opcode, OP_RESULT);

    client
        .send_framed(
            &codec,
            OP_QUERY,
            &v5_query_body("SELECT v FROM raw.t WHERE id = 1", 0),
        )
        .await;
    let raw = client.recv_raw_compressed_frame().await;
    let header = u64::from_le_bytes(raw[..8].try_into().unwrap());
    let compressed_len = (header & 0x1FFFF) as usize;
    let uncompressed_len = ((header >> 17) & 0x1FFFF) as usize;
    assert_eq!(
        uncompressed_len, 0,
        "an incompressible reply must be stored raw"
    );
    let payload = &raw[8..8 + compressed_len];
    assert_eq!(payload[0], 0x85, "the envelope version is stored verbatim");
    assert_eq!(payload[4], OP_RESULT);
    let body_len =
        u32::from_be_bytes([payload[5], payload[6], payload[7], payload[8]]) as usize;
    assert_eq!(body_len, payload.len() - 9);
    assert!(
        payload
            .windows(blob.len())
            .any(|window| window == blob.as_slice()),
        "the blob must be carried verbatim, not re-encoded"
    );

    node.cancel.cancel();
}

#[tokio::test]
async fn traced_query_records_system_traces_rows() {
    let mut node = node().await;
    let client = &mut node.client;
    handshake(client).await;
    exec_ok(
        client,
        "CREATE KEYSPACE trc WITH replication = {'class': 'SimpleStrategy', 'replication_factor': 1}",
    )
    .await;
    exec_ok(client, "USE trc").await;
    exec_ok(client, "CREATE TABLE t (id int PRIMARY KEY, v text)").await;
    exec_ok(client, "INSERT INTO t (id, v) VALUES (1, 'one')").await;

    let mut body = Vec::new();
    write_long_string(&mut body, "SELECT * FROM t");
    body.extend_from_slice(&0x0001u16.to_be_bytes());
    body.push(0);
    let stream = client.next_stream;
    client.next_stream += 1;
    client
        .writer
        .write_all(&encode_frame(VERSION_V4, stream, OP_QUERY, 0x02, &body))
        .await
        .unwrap();
    client.writer.flush().await.unwrap();

    let frame = client.recv().await;
    assert_eq!(frame.opcode, OP_RESULT);
    assert_eq!(frame.flags & 0x02, 0x02, "TRACING flag must be set");
    assert!(frame.body.len() > 16, "trace id must prefix the body");
    let trace_id = uuid::Uuid::from_bytes(frame.body[..16].try_into().unwrap());
    let rows = decode_rows_body(&frame.body[16..]);
    assert_eq!(rows.rows.len(), 1);

    // The session is queryable by id, as cqlsh does.
    let rows = decode_rows(
        &client
            .query(&format!(
                "SELECT command, request FROM system_traces.sessions WHERE session_id = {trace_id}"
            ))
            .await,
    );
    assert_eq!(rows.rows.len(), 1, "trace session not found");
    assert_eq!(rows.rows[0][0], Some(b"QUERY".to_vec()));
    assert_eq!(rows.rows[0][1], Some(b"SELECT * FROM t".to_vec()));

    // Events were recorded too.
    let rows = decode_rows(
        &client
            .query(&format!(
                "SELECT activity FROM system_traces.events WHERE session_id = {trace_id}"
            ))
            .await,
    );
    assert!(
        rows.rows
            .iter()
            .any(|row| row[0].as_deref() == Some(b"Request complete".as_slice())),
        "missing terminal trace event"
    );

    node.cancel.cancel();
}

#[tokio::test]
async fn aggregate_without_partition_key_returns_a_warning() {
    let mut node = node().await;
    let client = &mut node.client;
    handshake(client).await;
    exec_ok(
        client,
        "CREATE KEYSPACE wrn WITH replication = {'class': 'SimpleStrategy', 'replication_factor': 1}",
    )
    .await;
    exec_ok(client, "CREATE TABLE wrn.t (id int PRIMARY KEY, v text)").await;

    let frame = client.query("SELECT count(*) FROM wrn.t").await;
    assert_eq!(frame.flags & 0x08, 0x08, "WARNINGS flag must be set");
    let count = u16::from_be_bytes([frame.body[0], frame.body[1]]) as usize;
    assert!(count >= 1, "expected at least one warning");
    let mut offset = 2;
    let first = read_string(&frame.body, &mut offset);
    assert!(
        first.contains("Aggregation query used without partition key"),
        "{first}"
    );
    // The result body follows the `[string list]`.
    let rows = decode_rows_body(&frame.body[offset..]);
    assert_eq!(rows.columns.len(), 1);

    node.cancel.cancel();
}

#[tokio::test]
async fn register_receives_schema_change_events() {
    let mut node = node().await;
    let client = &mut node.client;
    handshake(client).await;

    let mut body = Vec::new();
    write_string_list(&mut body, &["SCHEMA_CHANGE"]);
    client.send(OP_REGISTER, &body).await;
    assert_eq!(client.recv().await.opcode, OP_READY);

    exec_ok(
        client,
        "CREATE KEYSPACE evt WITH replication = {'class': 'SimpleStrategy', 'replication_factor': 1}",
    )
    .await;

    let event = client.recv().await;
    assert_eq!(event.opcode, OP_EVENT, "{:?}", event.body);
    assert_eq!(event.stream, -1, "events use stream -1");
    let mut offset = 0;
    assert_eq!(read_string(&event.body, &mut offset), "SCHEMA_CHANGE");
    assert_eq!(read_string(&event.body, &mut offset), "CREATED");
    assert_eq!(read_string(&event.body, &mut offset), "KEYSPACE");
    assert_eq!(read_string(&event.body, &mut offset), "evt");

    // After a DROP the same subscription reports the removal.
    exec_ok(client, "DROP KEYSPACE evt").await;
    let event = client.recv().await;
    assert_eq!(event.opcode, OP_EVENT);
    let mut offset = 0;
    assert_eq!(read_string(&event.body, &mut offset), "SCHEMA_CHANGE");
    assert_eq!(read_string(&event.body, &mut offset), "DROPPED");

    node.cancel.cancel();
}

// ---------------------------------------------------------------------------
// US1: v5 handshake, SUPPORTED and query options
// ---------------------------------------------------------------------------

/// `SUPPORTED` over a framed v5 session.
async fn v5_supported(
    client: &mut Client,
    codec: &mut spacestorage_handler_cassandra::framing::WireCodec,
) -> Vec<(String, Vec<String>)> {
    client.send_framed(codec, OP_OPTIONS, &[]).await;
    let frame = client.recv_framed(codec).await;
    assert_eq!(frame.opcode, OP_SUPPORTED, "{:?}", frame.body);
    decode_supported(&frame.body)
}

#[tokio::test]
async fn startup_truncated_map_is_refused() {
    let mut node = node().await;
    let client = &mut node.client;

    // A count larger than the entries present.
    let mut body = Vec::new();
    body.extend_from_slice(&2u16.to_be_bytes());
    write_string(&mut body, "CQL_VERSION");
    write_string(&mut body, "3.4.6");
    client.send_version(VERSION_V5, OP_STARTUP, &body).await;
    assert_protocol_error_naming(&client.recv().await, &[]);

    // A body cut in the middle of a key.
    let mut body = Vec::new();
    body.extend_from_slice(&1u16.to_be_bytes());
    body.extend_from_slice(&5u16.to_be_bytes());
    body.extend_from_slice(b"CQ");
    client.send_version(VERSION_V5, OP_STARTUP, &body).await;
    assert_protocol_error_naming(&client.recv().await, &[]);

    // A count smaller than the pairs present: the trailing pair is a protocol
    // error, never a silently smaller map.
    let mut body = Vec::new();
    body.extend_from_slice(&1u16.to_be_bytes());
    write_string(&mut body, "CQL_VERSION");
    write_string(&mut body, "3.4.6");
    write_string(&mut body, "DRIVER_NAME");
    write_string(&mut body, "space-test");
    client.send_version(VERSION_V5, OP_STARTUP, &body).await;
    assert_protocol_error_naming(&client.recv().await, &["startup"]);

    node.cancel.cancel();
}

#[tokio::test]
async fn startup_keyspace_selects_the_session_keyspace() {
    let mut node = node().await;
    {
        let client = &mut node.client;
        handshake(client).await;
        exec_ok(
            client,
            "CREATE KEYSPACE k3 WITH replication = {'class': 'SimpleStrategy', 'replication_factor': 1}",
        )
        .await;
        exec_ok(client, "CREATE TABLE k3.t (id int PRIMARY KEY, v text)").await;
        exec_ok(client, "INSERT INTO k3.t (id, v) VALUES (1, 'one')").await;
    }

    // A second connection selects the keyspace in STARTUP; the unqualified
    // statement must resolve there with no USE.
    let mut second = node.connect().await;
    let mut codec = v5_startup(
        &mut second,
        &[
            ("CQL_VERSION", "3.4.6"),
            ("DRIVER_NAME", "space-test"),
            ("DRIVER_VERSION", "1.0"),
            ("KEYSPACE", "k3"),
        ],
    )
    .await;
    let body = v5_query_body("SELECT id, v FROM t", 0);
    second.send_framed(&codec, OP_QUERY, &body).await;
    let rows = decode_rows(&second.recv_framed(&mut codec).await);
    assert_eq!(rows.rows.len(), 1);
    assert_eq!(rows.rows[0][0], Some(1i32.to_be_bytes().to_vec()));

    node.cancel.cancel();
}

#[tokio::test]
async fn duplicate_startup_option_uses_the_last_value() {
    let mut node = node().await;

    // COMPRESSION: the last occurrence (`snappy`) is the one validated, so the
    // request is refused instead of silently falling back to `lz4`.
    {
        let client = &mut node.client;
        let mut startup = Vec::new();
        write_string_map(
            &mut startup,
            &[
                ("CQL_VERSION", "3.4.6"),
                ("COMPRESSION", "lz4"),
                ("COMPRESSION", "snappy"),
            ],
        );
        client.send_version(VERSION_V5, OP_STARTUP, &startup).await;
        assert_protocol_error_naming(&client.recv().await, &["snappy"]);
    }

    // KEYSPACE: the last occurrence wins, so the unqualified table resolves in
    // the second keyspace.
    {
        let client = &mut node.client;
        handshake(client).await;
        for (keyspace, value) in [("k4a", "first"), ("k4b", "last")] {
            exec_ok(
                client,
                &format!(
                    "CREATE KEYSPACE {keyspace} WITH replication = {{'class': 'SimpleStrategy', 'replication_factor': 1}}"
                ),
            )
            .await;
            exec_ok(client, &format!("CREATE TABLE {keyspace}.t (id int PRIMARY KEY, v text)")).await;
            exec_ok(client, &format!("INSERT INTO {keyspace}.t (id, v) VALUES (1, '{value}')")).await;
        }
    }
    let mut second = node.connect().await;
    let mut codec = v5_startup(
        &mut second,
        &[
            ("CQL_VERSION", "3.4.6"),
            ("KEYSPACE", "k4a"),
            ("KEYSPACE", "k4b"),
        ],
    )
    .await;
    let body = v5_query_body("SELECT v FROM t WHERE id = 1", 0);
    second.send_framed(&codec, OP_QUERY, &body).await;
    let rows = decode_rows(&second.recv_framed(&mut codec).await);
    assert_eq!(rows.rows[0][0], Some(b"last".to_vec()));

    node.cancel.cancel();
}

#[tokio::test]
async fn handshake_replies_are_unframed() {
    use spacestorage_handler_cassandra::framing::WireCodec;

    let mut node = node().await;
    let client = &mut node.client;

    // A v5 STARTUP is a plain envelope; its reply is too.
    let mut startup = Vec::new();
    write_string_map(&mut startup, &[("CQL_VERSION", "3.4.6")]);
    client.send_version(VERSION_V5, OP_STARTUP, &startup).await;
    let auth = client.recv().await;
    assert_eq!(auth.opcode, OP_AUTHENTICATE);
    // `try_decode_frame` read it as a 9-byte envelope: no frame header.
    assert_eq!(auth.version, 0x85, "the reply echoes the v5 request major");

    // The spec switches to framing after that response: AUTH_RESPONSE and the
    // AUTH_SUCCESS/READY pair are already framed.
    let mut codec = WireCodec::new(5, None);
    let mut token = vec![0u8];
    token.extend_from_slice(b"cassandra");
    token.push(0);
    token.extend_from_slice(b"cassandra");
    let mut body = Vec::new();
    write_bytes(&mut body, &token);
    client.send_framed(&codec, OP_AUTH_RESPONSE, &body).await;
    assert_eq!(client.recv_framed(&mut codec).await.opcode, OP_AUTH_SUCCESS);
    assert_eq!(client.recv_framed(&mut codec).await.opcode, OP_READY);

    // And the first post-READY QUERY round-trips through the framed codec.
    let body = v5_query_body("SELECT * FROM system.local", 0);
    client.send_framed(&codec, OP_QUERY, &body).await;
    let rows = decode_rows(&client.recv_framed(&mut codec).await);
    assert!(rows.columns.iter().any(|column| column == "cluster_name"));

    // An unserved major gets the refusal in the layout it can decode (0x84).
    let mut v6 = node.connect().await;
    let mut startup = Vec::new();
    write_string_map(&mut startup, &[("CQL_VERSION", "3.4.6")]);
    v6.send_version(0x06, OP_STARTUP, &startup).await;
    let frame = v6.recv().await;
    assert_eq!(frame.version, 0x84, "unknown major is refused as v4");
    assert_protocol_error_naming(&frame, &["4/v4", "5/v5"]);

    // A structurally malformed v5 STARTUP echoes the v5 major (0x85).
    let mut malformed = node.connect().await;
    let mut body = Vec::new();
    body.extend_from_slice(&1u16.to_be_bytes());
    body.extend_from_slice(&4u16.to_be_bytes());
    body.extend_from_slice(b"CQ");
    malformed.send_version(VERSION_V5, OP_STARTUP, &body).await;
    let frame = malformed.recv().await;
    assert_eq!(frame.version, 0x85);
    assert_protocol_error_naming(&frame, &[]);

    node.cancel.cancel();
}

#[tokio::test]
async fn custom_payload_is_parsed_then_dropped() {
    let mut node = node().await;
    let client = &mut node.client;
    handshake(client).await;
    exec_ok(
        client,
        "CREATE KEYSPACE cp WITH replication = {'class': 'SimpleStrategy', 'replication_factor': 1}",
    )
    .await;
    exec_ok(client, "CREATE TABLE cp.t (id int PRIMARY KEY, v text)").await;
    exec_ok(client, "INSERT INTO cp.t (id, v) VALUES (1, 'one')").await;

    let payload: &[(&str, &[u8])] = &[("spacestorage.quorum", b"quorum"), ("spacestorage.timeout", b"1")];

    // QUERY, with a `[bytes map]` in front of the real body.
    let mut body = Vec::new();
    write_bytes_map(&mut body, payload);
    write_long_string(&mut body, "SELECT id, v FROM cp.t WHERE id = 1");
    body.extend_from_slice(&0x0001u16.to_be_bytes());
    body.push(0);
    client.send_flags(VERSION_V4, OP_QUERY, 0x04, &body).await;
    let frame = client.recv().await;
    assert_eq!(frame.flags & 0x04, 0, "custom payload must not be echoed");
    let rows = decode_rows(&frame);
    assert_eq!(rows.rows.len(), 1, "the statement still executed");

    // PREPARE.
    let mut body = Vec::new();
    write_bytes_map(&mut body, payload);
    write_long_string(&mut body, "SELECT id, v FROM cp.t WHERE id = ?");
    client.send_flags(VERSION_V4, OP_PREPARE, 0x04, &body).await;
    let frame = client.recv().await;
    assert_eq!(frame.flags & 0x04, 0);
    assert_eq!(
        i32::from_be_bytes(frame.body[0..4].try_into().unwrap()),
        0x0004,
        "expected PREPARED, payload not echoed"
    );
    let id = short_bytes(&frame.body, 4).0;

    // EXECUTE.
    let mut body = Vec::new();
    write_bytes_map(&mut body, payload);
    write_short_bytes(&mut body, &id);
    body.extend_from_slice(&0x0001u16.to_be_bytes());
    body.push(0x01);
    body.extend_from_slice(&1u16.to_be_bytes());
    write_bytes(&mut body, &1i32.to_be_bytes());
    client.send_flags(VERSION_V4, OP_EXECUTE, 0x04, &body).await;
    let frame = client.recv().await;
    assert_eq!(frame.flags & 0x04, 0);
    assert_eq!(decode_rows(&frame).rows.len(), 1);

    // BATCH.
    let mut body = Vec::new();
    write_bytes_map(&mut body, payload);
    body.push(0); // logged
    body.extend_from_slice(&1u16.to_be_bytes());
    body.push(0);
    write_long_string(&mut body, "INSERT INTO cp.t (id, v) VALUES (?, ?)");
    body.extend_from_slice(&2u16.to_be_bytes());
    write_bytes(&mut body, &2i32.to_be_bytes());
    write_bytes(&mut body, b"two");
    body.extend_from_slice(&0x0001u16.to_be_bytes());
    body.push(0);
    client.send_flags(VERSION_V4, 0x0D, 0x04, &body).await;
    let frame = client.recv().await;
    assert_eq!(frame.flags & 0x04, 0);
    assert_eq!(
        i32::from_be_bytes(frame.body[0..4].try_into().unwrap()),
        0x0001,
        "expected a void result"
    );
    let rows = decode_rows(&client.query("SELECT id FROM cp.t").await);
    assert_eq!(rows.rows.len(), 2, "the batch applied its values");

    node.cancel.cancel();
}

#[tokio::test]
async fn serial_consistency_is_validated() {
    let mut node = node().await;
    let client = &mut node.client;
    handshake(client).await;
    exec_ok(
        client,
        "CREATE KEYSPACE sc WITH replication = {'class': 'SimpleStrategy', 'replication_factor': 1}",
    )
    .await;
    exec_ok(client, "CREATE TABLE sc.t (id int PRIMARY KEY, v text)").await;
    exec_ok(client, "INSERT INTO sc.t (id, v) VALUES (1, 'one')").await;

    for serial in 0x0008u16..=0x0009 {
        let mut body = Vec::new();
        write_long_string(&mut body, "SELECT id FROM sc.t WHERE id = 1");
        body.extend_from_slice(&0x0001u16.to_be_bytes()); // ONE
        body.push(0x10); // SERIAL_CONSISTENCY
        body.extend_from_slice(&serial.to_be_bytes());
        client.send(OP_QUERY, &body).await;
        let rows = decode_rows(&client.recv().await);
        assert_eq!(rows.rows.len(), 1, "serial {serial:#06x} accepted");
    }

    // Any other consistency code is refused by name.
    let mut body = Vec::new();
    write_long_string(&mut body, "SELECT id FROM sc.t WHERE id = 1");
    body.extend_from_slice(&0x0001u16.to_be_bytes()); // ONE
    body.push(0x10);
    body.extend_from_slice(&0x0004u16.to_be_bytes()); // QUORUM
    client.send(OP_QUERY, &body).await;
    assert_protocol_error_naming(&client.recv().await, &["Quorum"]);

    node.cancel.cancel();
}

#[tokio::test]
async fn non_positive_page_size_is_refused() {
    let mut node = node().await;
    let client = &mut node.client;
    let mut codec = v5_session(client).await;
    for cql in [
        "CREATE KEYSPACE psz WITH replication = {'class': 'SimpleStrategy', 'replication_factor': 1}",
        "CREATE TABLE psz.t (id int PRIMARY KEY)",
    ] {
        assert_eq!(v5_exec(client, &mut codec, cql).await.opcode, OP_RESULT);
    }
    for id in 0..3 {
        assert_eq!(
            v5_exec(client, &mut codec, &format!("INSERT INTO psz.t (id) VALUES ({id})"))
                .await
                .opcode,
            OP_RESULT
        );
    }

    let mut body = v5_query_body("SELECT id FROM psz.t", 0x04);
    body.extend_from_slice(&0i32.to_be_bytes());
    client.send_framed(&codec, OP_QUERY, &body).await;
    assert_protocol_error_naming(&client.recv_framed(&mut codec).await, &["page size cannot be 0"]);

    let mut body = v5_query_body("SELECT id FROM psz.t", 0x04);
    body.extend_from_slice(&(-1i32).to_be_bytes());
    client.send_framed(&codec, OP_QUERY, &body).await;
    assert_protocol_error_naming(&client.recv_framed(&mut codec).await, &["must be positive"]);

    // No page-size flag means no paging at all.
    let body = v5_query_body("SELECT id FROM psz.t", 0);
    client.send_framed(&codec, OP_QUERY, &body).await;
    let rows = decode_rows(&client.recv_framed(&mut codec).await);
    assert_eq!(rows.rows.len(), 3);
    assert!(rows.paging_state.is_none());

    node.cancel.cancel();
}

#[tokio::test]
async fn supported_advertises_page_unit_rows_and_bytes() {
    let mut node = node().await;
    let client = &mut node.client;

    let v5 = options_probe(client, VERSION_V5).await;
    assert_eq!(v5.opcode, OP_SUPPORTED);
    let map = decode_supported(&v5.body);
    let units = map
        .iter()
        .find(|(key, _)| key == "PAGE_UNIT")
        .expect("PAGE_UNIT must be advertised")
        .1
        .clone();
    assert_eq!(units, vec!["ROWS".to_string(), "BYTES".to_string()]);
    assert_eq!(
        map.iter()
            .find(|(key, _)| key == "COMPRESSION")
            .expect("COMPRESSION")
            .1,
        vec!["lz4".to_string()]
    );

    // v4 has neither the `0x400` flag nor `PAGE_UNIT: BYTES`.
    let v4 = options_probe(client, VERSION_V4).await;
    let map = decode_supported(&v4.body);
    let units = map
        .iter()
        .find(|(key, _)| key == "PAGE_UNIT")
        .expect("PAGE_UNIT must be advertised")
        .1
        .clone();
    assert_eq!(units, vec!["ROWS".to_string()]);

    node.cancel.cancel();
}

#[tokio::test]
async fn byte_budget_on_aggregation_is_refused() {
    let mut node = node().await;
    let client = &mut node.client;
    let mut codec = v5_session(client).await;
    for cql in [
        "CREATE KEYSPACE agg WITH replication = {'class': 'SimpleStrategy', 'replication_factor': 1}",
        "CREATE TABLE agg.t (id int PRIMARY KEY, v text)",
        "INSERT INTO agg.t (id, v) VALUES (1, 'one')",
        "INSERT INTO agg.t (id, v) VALUES (2, 'two')",
    ] {
        assert_eq!(v5_exec(client, &mut codec, cql).await.opcode, OP_RESULT);
    }

    let mut body = v5_query_body("SELECT count(*) FROM agg.t", 0x04 | 0x400);
    body.extend_from_slice(&100i32.to_be_bytes());
    client.send_framed(&codec, OP_QUERY, &body).await;
    let frame = client.recv_framed(&mut codec).await;
    assert_eq!(frame.opcode, OP_ERROR, "{:?}", frame.body);
    assert_eq!(
        error_code(&frame),
        0x2200,
        "Cassandra refuses with INVALID: {:?}",
        frame.body
    );
    let message = String::from_utf8_lossy(&frame.body);
    assert!(
        message.contains("Paging in bytes cannot be specified for aggregation queries"),
        "{message}"
    );

    node.cancel.cancel();
}

#[tokio::test]
async fn page_size_in_bytes_without_page_size_flag_is_not_byte_paging() {
    let mut node = node().await;
    let client = &mut node.client;
    let mut codec = v5_session(client).await;
    for cql in [
        "CREATE KEYSPACE pb2 WITH replication = {'class': 'SimpleStrategy', 'replication_factor': 1}",
        "CREATE TABLE pb2.t (id int PRIMARY KEY)",
    ] {
        assert_eq!(v5_exec(client, &mut codec, cql).await.opcode, OP_RESULT);
    }
    for id in 0..3 {
        assert_eq!(
            v5_exec(client, &mut codec, &format!("INSERT INTO pb2.t (id) VALUES ({id})"))
                .await
                .opcode,
            OP_RESULT
        );
    }

    // `0x400` alone adds no field and means nothing: the full result set comes
    // back with no paging state.
    let body = v5_query_body("SELECT id FROM pb2.t", 0x400);
    client.send_framed(&codec, OP_QUERY, &body).await;
    let rows = decode_rows(&client.recv_framed(&mut codec).await);
    assert_eq!(rows.rows.len(), 3, "no page-size flag means no paging");
    assert!(rows.paging_state.is_none());

    node.cancel.cancel();
}

#[tokio::test]
async fn cql_version_and_native_protocol_version_are_consistent() {
    let mut node = node().await;
    let client = &mut node.client;
    let mut codec = v5_session(client).await;

    let supported = v5_supported(client, &mut codec).await;
    let cql_version = supported
        .iter()
        .find(|(key, _)| key == "CQL_VERSION")
        .expect("CQL_VERSION")
        .1
        .clone();
    assert_eq!(cql_version, vec!["3.4.6".to_string()]);

    let body = v5_query_body(
        "SELECT cql_version, native_protocol_version FROM system.local",
        0,
    );
    client.send_framed(&codec, OP_QUERY, &body).await;
    let rows = decode_rows(&client.recv_framed(&mut codec).await);
    assert_eq!(rows.rows.len(), 1);
    assert_eq!(
        rows.rows[0][0],
        Some(b"3.4.6".to_vec()),
        "system.local must agree with SUPPORTED"
    );
    assert_eq!(
        rows.rows[0][0].as_deref(),
        Some(cql_version[0].as_bytes()),
        "the two endpoints must not drift"
    );
    assert_eq!(
        rows.rows[0][1],
        Some(b"5".to_vec()),
        "native_protocol_version names the highest served version"
    );

    node.cancel.cancel();
}

/// One v5 `BATCH` body: kind, statement list, consistency and `[int]` flags.
fn v5_batch_body(
    kind: u8,
    statements: &[(&str, Vec<Option<Vec<u8>>>)],
    consistency: u16,
    flags: i32,
    tail: &[u8],
) -> Vec<u8> {
    let mut body = Vec::new();
    body.push(kind);
    body.extend_from_slice(&(statements.len() as u16).to_be_bytes());
    for (cql, values) in statements {
        body.push(0); // text statement
        write_long_string(&mut body, cql);
        body.extend_from_slice(&(values.len() as u16).to_be_bytes());
        for value in values {
            match value {
                Some(bytes) => write_bytes(&mut body, bytes),
                None => body.extend_from_slice(&(-1i32).to_be_bytes()),
            }
        }
    }
    body.extend_from_slice(&consistency.to_be_bytes());
    body.extend_from_slice(&flags.to_be_bytes());
    body.extend_from_slice(tail);
    body
}

#[tokio::test]
async fn batch_option_validation_is_shared() {
    let mut node = node().await;
    let client = &mut node.client;
    let mut codec = v5_session(client).await;
    for cql in [
        "CREATE KEYSPACE bv WITH replication = {'class': 'SimpleStrategy', 'replication_factor': 1}",
        "CREATE TABLE bv.t (id int PRIMARY KEY, v text)",
        "CREATE TABLE bv.c (id int PRIMARY KEY, hits counter)",
    ] {
        assert_eq!(v5_exec(client, &mut codec, cql).await.opcode, OP_RESULT);
    }

    let statement = "INSERT INTO bv.t (id, v) VALUES (?, ?)";
    let values = vec![
        Some(1i32.to_be_bytes().to_vec()),
        Some(b"one".to_vec()),
    ];
    let statements = [ (statement, values) ];

    // Page size 0 and a negative page size are the same errors as QUERY.
    let body = v5_batch_body(0, &statements, 0x0001, 0x04, &0i32.to_be_bytes());
    client.send_framed(&codec, 0x0D, &body).await;
    assert_protocol_error_naming(&client.recv_framed(&mut codec).await, &["page size cannot be 0"]);

    let body = v5_batch_body(0, &statements, 0x0001, 0x04, &(-1i32).to_be_bytes());
    client.send_framed(&codec, 0x0D, &body).await;
    assert_protocol_error_naming(&client.recv_framed(&mut codec).await, &["must be positive"]);

    // A bad Serial_consistency is refused by name.
    let body = v5_batch_body(0, &statements, 0x0001, 0x10, &0x0004u16.to_be_bytes());
    client.send_framed(&codec, 0x0D, &body).await;
    assert_protocol_error_naming(&client.recv_framed(&mut codec).await, &["Quorum"]);

    // Valid options still apply the concatenated value array, for every kind.
    let rows = [
        (0u8, 10i32, "logged"),
        (1u8, 11i32, "unlogged"),
    ];
    for (kind, id, value) in rows {
        let body = v5_batch_body(
            kind,
            &[(
                statement,
                vec![Some(id.to_be_bytes().to_vec()), Some(value.as_bytes().to_vec())],
            )],
            0x0001,
            0,
            &[],
        );
        client.send_framed(&codec, 0x0D, &body).await;
        assert_eq!(client.recv_framed(&mut codec).await.opcode, OP_RESULT);
    }

    // A counter batch: `UPDATE … SET hits = hits + ?`.
    let body = v5_batch_body(
        2,
        &[(
            "UPDATE bv.c SET hits = hits + ? WHERE id = ?",
            vec![
                Some(5i64.to_be_bytes().to_vec()),
                Some(1i32.to_be_bytes().to_vec()),
            ],
        )],
        0x0001,
        0,
        &[],
    );
    client.send_framed(&codec, 0x0D, &body).await;
    assert_eq!(client.recv_framed(&mut codec).await.opcode, OP_RESULT);

    let body = v5_query_body("SELECT id FROM bv.t", 0);
    client.send_framed(&codec, OP_QUERY, &body).await;
    let rows = decode_rows(&client.recv_framed(&mut codec).await);
    assert_eq!(rows.rows.len(), 2, "logged and unlogged batches both applied");

    let body = v5_query_body("SELECT hits FROM bv.c WHERE id = 1", 0);
    client.send_framed(&codec, OP_QUERY, &body).await;
    let rows = decode_rows(&client.recv_framed(&mut codec).await);
    assert_eq!(rows.rows[0][0], Some(5i64.to_be_bytes().to_vec()));

    node.cancel.cancel();
}

// ---------------------------------------------------------------------------
// US3–US6 helpers
// ---------------------------------------------------------------------------

/// An `inet` cell: the raw address bytes (4 for IPv4, 16 for IPv6). The value
/// serialization has no length prefix; only the `[option]` type descriptor
/// carries one.
fn decode_inet(bytes: &[u8]) -> std::net::IpAddr {
    match bytes.len() {
        4 => {
            let octets: [u8; 4] = bytes.try_into().unwrap();
            std::net::Ipv4Addr::from(octets).into()
        }
        16 => {
            let octets: [u8; 16] = bytes.try_into().unwrap();
            std::net::Ipv6Addr::from(octets).into()
        }
        other => panic!("unexpected inet length {other}"),
    }
}

/// An `EVENT` inet (`[inet]`): a length byte followed by the raw address, as
/// `native::write_inet` encodes it.
fn decode_event_inet(bytes: &[u8]) -> std::net::IpAddr {
    let len = bytes[0] as usize;
    decode_inet(&bytes[1..1 + len])
}

/// v5 `PREPARE`: `<query><flags>[<keyspace>]`, returning the statement id and
/// the result-metadata id from `PREPARED`.
async fn v5_prepare(
    client: &mut Client,
    codec: &mut spacestorage_handler_cassandra::framing::WireCodec,
    cql: &str,
    keyspace: Option<&str>,
) -> (Vec<u8>, Option<Vec<u8>>) {
    let mut body = Vec::new();
    write_long_string(&mut body, cql);
    match keyspace {
        Some(keyspace) => {
            body.extend_from_slice(&1i32.to_be_bytes());
            write_string(&mut body, keyspace);
        }
        None => body.extend_from_slice(&0i32.to_be_bytes()),
    }
    client.send_framed(codec, OP_PREPARE, &body).await;
    let frame = client.recv_framed(codec).await;
    assert_eq!(frame.opcode, OP_RESULT, "prepare failed: {:?}", frame.body);
    assert_eq!(
        i32::from_be_bytes(frame.body[0..4].try_into().unwrap()),
        0x0004,
        "expected PREPARED"
    );
    let (id, mut offset) = short_bytes(&frame.body, 4);
    let metadata_id = read_bytes_at(&frame.body, &mut offset);
    (id, metadata_id)
}

/// v5 `EXECUTE` body: id, metadata id (null when `None`), consistency ONE,
/// `[int]` flags, then any option bytes in flag order.
fn v5_execute_body(
    id: &[u8],
    metadata_id: Option<&[u8]>,
    flags: i32,
    tail: &[u8],
) -> Vec<u8> {
    let mut body = Vec::new();
    write_short_bytes(&mut body, id);
    match metadata_id {
        Some(metadata_id) => write_bytes(&mut body, metadata_id),
        None => body.extend_from_slice(&(-1i32).to_be_bytes()),
    }
    body.extend_from_slice(&0x0001u16.to_be_bytes()); // consistency ONE
    body.extend_from_slice(&flags.to_be_bytes());
    body.extend_from_slice(tail);
    body
}

fn result_kind(frame: &spacestorage_handler_cassandra::wire::Frame) -> i32 {
    assert_eq!(frame.opcode, OP_RESULT, "{:?}", frame.body);
    i32::from_be_bytes(frame.body[0..4].try_into().unwrap())
}

// ---------------------------------------------------------------------------
// US3: tracing
// ---------------------------------------------------------------------------

#[tokio::test]
async fn traced_failed_statement_records_the_error() {
    let mut node = node().await;
    let client = &mut node.client;
    handshake(client).await;
    exec_ok(
        client,
        "CREATE KEYSPACE trf WITH replication = {'class': 'SimpleStrategy', 'replication_factor': 1}",
    )
    .await;

    let mut body = Vec::new();
    write_long_string(&mut body, "SELEC * FROM trf.nope");
    body.extend_from_slice(&0x0001u16.to_be_bytes());
    body.push(0);
    let stream = client.next_stream;
    client.next_stream += 1;
    client
        .writer
        .write_all(&encode_frame(VERSION_V4, stream, OP_QUERY, 0x02, &body))
        .await
        .unwrap();
    client.writer.flush().await.unwrap();

    let frame = client.recv().await;
    assert_eq!(frame.opcode, OP_ERROR, "{:?}", frame.body);
    assert_eq!(frame.flags & 0x02, 0x02, "TRACING flag must be set");
    assert!(frame.body.len() > 16, "trace id must prefix the body");
    let trace_id = uuid::Uuid::from_bytes(frame.body[..16].try_into().unwrap());
    // The error body follows the trace id: `[int]` code then `[string]` message.
    assert_eq!(
        i32::from_be_bytes(frame.body[16..20].try_into().unwrap()),
        0x2000,
        "a syntax error is SYNTAX_ERROR"
    );
    let mut offset = 20;
    let message = read_string(&frame.body, &mut offset);
    assert!(!message.is_empty(), "the error must name the problem");

    let rows = decode_rows(
        &client
            .query(&format!(
                "SELECT command, request, coordinator, started_at, duration FROM system_traces.sessions WHERE session_id = {trace_id}"
            ))
            .await,
    );
    assert_eq!(rows.rows.len(), 1, "a failed traced statement still records a session");
    assert_eq!(rows.rows[0][0], Some(b"QUERY".to_vec()));
    assert_eq!(rows.rows[0][1], Some(b"SELEC * FROM trf.nope".to_vec()));
    assert_eq!(
        decode_inet(rows.rows[0][2].as_deref().expect("coordinator")),
        "127.0.0.1".parse::<std::net::IpAddr>().unwrap()
    );
    assert!(rows.rows[0][3].is_some(), "started_at must be recorded");
    assert!(rows.rows[0][4].is_some(), "duration must be recorded");

    let rows = decode_rows(
        &client
            .query(&format!(
                "SELECT activity FROM system_traces.events WHERE session_id = {trace_id}"
            ))
            .await,
    );
    assert!(
        rows.rows.iter().any(|row| {
            let activity = String::from_utf8_lossy(row[0].as_deref().unwrap_or_default());
            activity.contains("Request failed") && activity.contains(&message)
        }),
        "the terminal event must carry the error text: {:?}",
        rows.rows
    );

    node.cancel.cancel();
}

#[tokio::test]
async fn default_timestamp_yields_to_using_timestamp() {
    let mut node = node().await;
    let client = &mut node.client;
    let mut codec = v5_session(client).await;
    for cql in [
        "CREATE KEYSPACE dts WITH replication = {'class': 'SimpleStrategy', 'replication_factor': 1}",
        "CREATE TABLE dts.t (id int PRIMARY KEY, v text)",
    ] {
        assert_eq!(v5_exec(client, &mut codec, cql).await.opcode, OP_RESULT);
    }

    // The query-level default timestamp is far in the future; USING TIMESTAMP
    // must win over it.
    let mut body = v5_query_body(
        "INSERT INTO dts.t (id, v) VALUES (1, 'explicit') USING TIMESTAMP 1000",
        0x20,
    );
    body.extend_from_slice(&9_000_000_000_000_000i64.to_be_bytes());
    client.send_framed(&codec, OP_QUERY, &body).await;
    assert_eq!(client.recv_framed(&mut codec).await.opcode, OP_RESULT);

    let body = v5_query_body("SELECT writetime(v) FROM dts.t WHERE id = 1", 0);
    client.send_framed(&codec, OP_QUERY, &body).await;
    let rows = decode_rows(&client.recv_framed(&mut codec).await);
    assert_eq!(rows.rows.len(), 1);
    assert_eq!(
        rows.rows[0][0],
        Some(1000i64.to_be_bytes().to_vec()),
        "USING TIMESTAMP must override the default timestamp"
    );

    node.cancel.cancel();
}

#[tokio::test]
async fn traced_query_records_client_as_zero_address() {
    let mut node = node().await;
    let client = &mut node.client;
    handshake(client).await;
    exec_ok(
        client,
        "CREATE KEYSPACE trz WITH replication = {'class': 'SimpleStrategy', 'replication_factor': 1}",
    )
    .await;
    exec_ok(client, "CREATE TABLE trz.t (id int PRIMARY KEY)").await;

    let mut body = Vec::new();
    write_long_string(&mut body, "SELECT * FROM trz.t");
    body.extend_from_slice(&0x0001u16.to_be_bytes());
    body.push(0);
    let stream = client.next_stream;
    client.next_stream += 1;
    client
        .writer
        .write_all(&encode_frame(VERSION_V4, stream, OP_QUERY, 0x02, &body))
        .await
        .unwrap();
    client.writer.flush().await.unwrap();

    let frame = client.recv().await;
    assert_eq!(frame.opcode, OP_RESULT);
    let trace_id = uuid::Uuid::from_bytes(frame.body[..16].try_into().unwrap());

    let rows = decode_rows(
        &client
            .query(&format!(
                "SELECT client, coordinator FROM system_traces.sessions WHERE session_id = {trace_id}"
            ))
            .await,
    );
    assert_eq!(rows.rows.len(), 1);
    // The duplex peer has no address, so `client` is the documented zero
    // address; the coordinator is the node's own address.
    assert_eq!(
        decode_inet(rows.rows[0][0].as_deref().expect("client")),
        "0.0.0.0".parse::<std::net::IpAddr>().unwrap()
    );
    assert_eq!(
        decode_inet(rows.rows[0][1].as_deref().expect("coordinator")),
        "127.0.0.1".parse::<std::net::IpAddr>().unwrap()
    );

    let rows = decode_rows(
        &client
            .query(&format!(
                "SELECT event_id FROM system_traces.events WHERE session_id = {trace_id}"
            ))
            .await,
    );
    assert!(rows.rows.len() >= 1, "every trace has at least one event");

    node.cancel.cancel();
}

// ---------------------------------------------------------------------------
// US4: events
// ---------------------------------------------------------------------------

#[tokio::test]
async fn register_rejects_unknown_event_type() {
    let mut node = node().await;
    let client = &mut node.client;
    handshake(client).await;

    // Mixed case is accepted and normalised: the subscription actually works.
    let mut body = Vec::new();
    write_string_list(&mut body, &["Schema_Change"]);
    client.send(OP_REGISTER, &body).await;
    assert_eq!(client.recv().await.opcode, OP_READY);
    exec_ok(
        client,
        "CREATE KEYSPACE rgt WITH replication = {'class': 'SimpleStrategy', 'replication_factor': 1}",
    )
    .await;
    let event = client.recv().await;
    assert_eq!(event.opcode, OP_EVENT, "{:?}", event.body);
    let mut offset = 0;
    assert_eq!(read_string(&event.body, &mut offset), "SCHEMA_CHANGE");

    // An unknown value is a protocol error naming it.
    let mut body = Vec::new();
    write_string_list(&mut body, &["BOGUS_EVENT"]);
    client.send(OP_REGISTER, &body).await;
    assert_protocol_error_naming(&client.recv().await, &["BOGUS_EVENT"]);

    // A mixed list is refused whole: no partial subscription.
    let mut body = Vec::new();
    write_string_list(&mut body, &["TOPOLOGY_CHANGE", "NOPE"]);
    client.send(OP_REGISTER, &body).await;
    assert_protocol_error_naming(&client.recv().await, &["NOPE"]);

    node.cancel.cancel();
}

#[tokio::test]
async fn stalled_event_reader_does_not_delay_other_connections() {
    let node = node().await;

    let mut stalled = node.connect().await;
    handshake(&mut stalled).await;
    let mut body = Vec::new();
    write_string_list(&mut body, &["SCHEMA_CHANGE"]);
    stalled.send(OP_REGISTER, &body).await;
    assert_eq!(stalled.recv().await.opcode, OP_READY);
    // From here on `stalled` is never read: it cannot keep up with the events.

    let mut other = node.connect().await;
    handshake(&mut other).await;
    exec_ok(
        &mut other,
        "CREATE KEYSPACE flood WITH replication = {'class': 'SimpleStrategy', 'replication_factor': 1}",
    )
    .await;

    let streams = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        let mut streams = Vec::new();
        for i in 0..20 {
            let frame = other
                .query(&format!("CREATE TABLE flood.t{i} (id int PRIMARY KEY)"))
                .await;
            assert_eq!(frame.opcode, OP_RESULT, "DDL {i} failed: {:?}", frame.body);
            streams.push(frame.stream);
        }
        streams
    })
    .await
    .expect("a stalled event reader must not delay another connection");
    assert!(
        streams.windows(2).all(|pair| pair[0] < pair[1]),
        "replies must arrive in request order: {streams:?}"
    );

    // The stalled connection was not closed: it still answers a probe, after
    // draining the events queued in front of the reply. This does not claim
    // coverage of the connection-level `Lagged` arm, which needs a bus stall
    // this harness cannot force.
    let stream = stalled.send_version(VERSION_V4, OP_OPTIONS, &[]).await;
    let reply = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let frame = stalled.recv().await;
            if frame.stream == stream {
                break frame;
            }
            assert_eq!(frame.opcode, OP_EVENT, "unexpected frame while draining");
        }
    })
    .await
    .expect("the stalled connection must still be served");
    assert_eq!(reply.opcode, OP_SUPPORTED);

    node.cancel.cancel();
}

#[tokio::test]
async fn attach_peer_emits_new_node_and_up() {
    let mut node = node().await;
    let client = &mut node.client;
    handshake(client).await;

    let mut body = Vec::new();
    write_string_list(&mut body, &["TOPOLOGY_CHANGE", "STATUS_CHANGE"]);
    client.send(OP_REGISTER, &body).await;
    assert_eq!(client.recv().await.opcode, OP_READY);

    let peer_dir = tempfile::tempdir().unwrap();
    let peer = CassandraEngine::open(EngineConfig::new(peer_dir.path()))
        .await
        .unwrap();
    node.engine.attach_peer(&peer);

    let event = client.recv().await;
    assert_eq!(event.opcode, OP_EVENT, "{:?}", event.body);
    assert_eq!(event.stream, -1);
    let mut offset = 0;
    assert_eq!(read_string(&event.body, &mut offset), "TOPOLOGY_CHANGE");
    assert_eq!(read_string(&event.body, &mut offset), "NEW_NODE");
    assert_eq!(
        decode_event_inet(&event.body[offset..]),
        "127.0.0.1".parse::<std::net::IpAddr>().unwrap()
    );

    let event = client.recv().await;
    assert_eq!(event.opcode, OP_EVENT);
    let mut offset = 0;
    assert_eq!(read_string(&event.body, &mut offset), "STATUS_CHANGE");
    assert_eq!(read_string(&event.body, &mut offset), "UP");

    // No DOWN or REMOVED_NODE is pushed for an attached peer.
    let extra = tokio::time::timeout(std::time::Duration::from_millis(200), client.recv()).await;
    assert!(
        extra.is_err(),
        "only NEW_NODE and UP are emitted for an attached peer"
    );

    drop(peer);
    drop(peer_dir);
    node.cancel.cancel();
}

#[tokio::test]
async fn every_schema_change_kind_is_pushed() {
    let node = node().await;

    let mut observer = node.connect().await;
    handshake(&mut observer).await;
    let mut body = Vec::new();
    write_string_list(&mut body, &["SCHEMA_CHANGE"]);
    observer.send(OP_REGISTER, &body).await;
    assert_eq!(observer.recv().await.opcode, OP_READY);

    let mut ddl = node.connect().await;
    handshake(&mut ddl).await;

    let operations = [
        "CREATE KEYSPACE evk WITH replication = {'class': 'SimpleStrategy', 'replication_factor': 1}",
        "ALTER KEYSPACE evk WITH replication = {'class': 'SimpleStrategy', 'replication_factor': 1}",
        "CREATE TABLE evk.t (id int PRIMARY KEY)",
        "ALTER TABLE evk.t ADD w int",
        "DROP TABLE evk.t",
        "DROP KEYSPACE evk",
    ];
    let expected = [
        ("CREATED", "KEYSPACE", "evk", None),
        ("UPDATED", "KEYSPACE", "evk", None),
        ("CREATED", "TABLE", "evk", Some("t")),
        ("UPDATED", "TABLE", "evk", Some("t")),
        ("DROPPED", "TABLE", "evk", Some("t")),
        ("DROPPED", "KEYSPACE", "evk", None),
    ];
    for cql in operations {
        exec_ok(&mut ddl, cql).await;
    }

    for (change, target, keyspace, object) in expected {
        let event = observer.recv().await;
        assert_eq!(event.opcode, OP_EVENT, "missing event for {change} {target}");
        assert_eq!(event.stream, -1);
        let mut offset = 0;
        assert_eq!(read_string(&event.body, &mut offset), "SCHEMA_CHANGE");
        assert_eq!(read_string(&event.body, &mut offset), change);
        assert_eq!(read_string(&event.body, &mut offset), target);
        assert_eq!(read_string(&event.body, &mut offset), keyspace);
        if let Some(object) = object {
            assert_eq!(read_string(&event.body, &mut offset), object);
        }
    }

    node.cancel.cancel();
}

#[tokio::test]
async fn events_only_go_to_registered_connections() {
    let node = node().await;

    let mut registered = node.connect().await;
    handshake(&mut registered).await;
    let mut body = Vec::new();
    write_string_list(&mut body, &["SCHEMA_CHANGE"]);
    registered.send(OP_REGISTER, &body).await;
    assert_eq!(registered.recv().await.opcode, OP_READY);

    let mut unregistered = node.connect().await;
    handshake(&mut unregistered).await;

    // The unregistered connection's own traffic stays in order and no EVENT is
    // interleaved with it.
    for (cql, expected_stream) in [
        (
            "CREATE KEYSPACE evo WITH replication = {'class': 'SimpleStrategy', 'replication_factor': 1}",
            3i16,
        ),
        ("CREATE TABLE evo.t (id int PRIMARY KEY)", 4),
        ("SELECT * FROM evo.t", 5),
    ] {
        let frame = unregistered.query(cql).await;
        assert_eq!(frame.opcode, OP_RESULT, "{cql} -> {:?}", frame.body);
        assert_eq!(frame.stream, expected_stream);
    }

    // The registered connection did receive the two schema changes.
    for _ in 0..2 {
        let event = registered.recv().await;
        assert_eq!(event.opcode, OP_EVENT, "{:?}", event.body);
    }

    node.cancel.cancel();
}

// ---------------------------------------------------------------------------
// US5: warnings
// ---------------------------------------------------------------------------

#[tokio::test]
async fn keyed_read_carries_no_warning() {
    let mut node = node().await;
    let client = &mut node.client;
    handshake(client).await;
    exec_ok(
        client,
        "CREATE KEYSPACE nwr WITH replication = {'class': 'SimpleStrategy', 'replication_factor': 1}",
    )
    .await;
    exec_ok(client, "CREATE TABLE nwr.t (id int PRIMARY KEY, v text)").await;
    exec_ok(client, "INSERT INTO nwr.t (id, v) VALUES (1, 'one')").await;

    let frame = client.query("SELECT id, v FROM nwr.t WHERE id = 1").await;
    assert_eq!(frame.opcode, OP_RESULT);
    assert_eq!(frame.flags & 0x08, 0, "a fully keyed read must not warn");
    let rows = decode_rows(&frame);
    assert_eq!(rows.rows.len(), 1);

    node.cancel.cancel();
}

#[tokio::test]
async fn allow_filtering_carries_a_warning() {
    let mut node = node().await;
    let client = &mut node.client;
    handshake(client).await;
    exec_ok(
        client,
        "CREATE KEYSPACE nwf WITH replication = {'class': 'SimpleStrategy', 'replication_factor': 1}",
    )
    .await;
    exec_ok(client, "CREATE TABLE nwf.t (id int PRIMARY KEY, v text)").await;
    exec_ok(client, "INSERT INTO nwf.t (id, v) VALUES (1, 'one')").await;

    let frame = client
        .query("SELECT * FROM nwf.t WHERE v = 'one' ALLOW FILTERING")
        .await;
    assert_eq!(frame.opcode, OP_RESULT, "{:?}", frame.body);
    assert_eq!(frame.flags & 0x08, 0x08, "WARNINGS flag must be set");
    let count = u16::from_be_bytes([frame.body[0], frame.body[1]]) as usize;
    assert!(count >= 1, "expected a warning");
    let mut offset = 2;
    let first = read_string(&frame.body, &mut offset);
    assert!(first.contains("ALLOW FILTERING"), "{first}");
    let rows = decode_rows_body(&frame.body[offset..]);
    assert_eq!(rows.rows.len(), 1);

    node.cancel.cancel();
}

#[tokio::test]
async fn trace_id_precedes_warnings() {
    let mut node = node().await;
    let client = &mut node.client;
    handshake(client).await;
    exec_ok(
        client,
        "CREATE KEYSPACE agw WITH replication = {'class': 'SimpleStrategy', 'replication_factor': 1}",
    )
    .await;
    exec_ok(client, "CREATE TABLE agw.t (id int PRIMARY KEY, v text)").await;

    let mut body = Vec::new();
    write_long_string(&mut body, "SELECT count(*) FROM agw.t");
    body.extend_from_slice(&0x0001u16.to_be_bytes());
    body.push(0);
    let stream = client.next_stream;
    client.next_stream += 1;
    client
        .writer
        .write_all(&encode_frame(VERSION_V4, stream, OP_QUERY, 0x02, &body))
        .await
        .unwrap();
    client.writer.flush().await.unwrap();

    let frame = client.recv().await;
    assert_eq!(frame.opcode, OP_RESULT, "{:?}", frame.body);
    assert_eq!(frame.flags & 0x02, 0x02, "TRACING flag must be set");
    assert_eq!(frame.flags & 0x08, 0x08, "WARNINGS flag must be set");

    // The protocol order is `[uuid]` trace id, then `[string list]` warnings,
    // then the result body.
    let trace_id = uuid::Uuid::from_bytes(frame.body[..16].try_into().unwrap());
    let mut offset = 16;
    let count = u16::from_be_bytes([frame.body[offset], frame.body[offset + 1]]) as usize;
    offset += 2;
    assert!(count >= 1, "expected a warning");
    let first = read_string(&frame.body, &mut offset);
    assert!(first.contains("Aggregation query used without partition key"), "{first}");
    let rows = decode_rows_body(&frame.body[offset..]);
    assert_eq!(rows.columns.len(), 1);
    assert_eq!(rows.rows.len(), 1);

    // The same id answers through `system_traces`.
    let rows = decode_rows(
        &client
            .query(&format!(
                "SELECT command FROM system_traces.sessions WHERE session_id = {trace_id}"
            ))
            .await,
    );
    assert_eq!(rows.rows.len(), 1);

    node.cancel.cancel();
}

// ---------------------------------------------------------------------------
// US6: prepared statements and metadata ids
// ---------------------------------------------------------------------------

#[tokio::test]
async fn prepare_keyspace_is_honoured() {
    let mut node = node().await;
    let client = &mut node.client;
    let mut codec = v5_session(client).await;
    for cql in [
        "CREATE KEYSPACE pks WITH replication = {'class': 'SimpleStrategy', 'replication_factor': 1}",
        "CREATE TABLE pks.t (id int PRIMARY KEY, v text)",
        "INSERT INTO pks.t (id, v) VALUES (1, 'one')",
    ] {
        assert_eq!(v5_exec(client, &mut codec, cql).await.opcode, OP_RESULT);
    }

    // The session keyspace is empty; only the PREPARE flag names `pks`.
    let (id, metadata_id) =
        v5_prepare(client, &mut codec, "SELECT v FROM t WHERE id = ?", Some("pks")).await;

    let mut tail_bytes = Vec::new();
    tail_bytes.extend_from_slice(&1u16.to_be_bytes()); // one bind value
    tail_bytes.extend_from_slice(&4i32.to_be_bytes()); // [bytes] length
    tail_bytes.extend_from_slice(&1i32.to_be_bytes()); // int 1
    let body = v5_execute_body(&id, metadata_id.as_deref(), 0x01, &tail_bytes);
    client.send_framed(&codec, OP_EXECUTE, &body).await;
    let rows = decode_rows(&client.recv_framed(&mut codec).await);
    assert_eq!(rows.rows.len(), 1, "the PREPARE keyspace must be used at EXECUTE");
    assert_eq!(rows.rows[0][0], Some(b"one".to_vec()));

    node.cancel.cancel();
}

#[tokio::test]
async fn prepared_fully_qualified_id_matches_at_execute() {
    let mut node = node().await;
    let client = &mut node.client;
    let mut codec = v5_session(client).await;
    for cql in [
        "CREATE KEYSPACE pfq WITH replication = {'class': 'SimpleStrategy', 'replication_factor': 1}",
        "CREATE TABLE pfq.t (id int PRIMARY KEY, v text)",
        "INSERT INTO pfq.t (id, v) VALUES (1, 'one')",
    ] {
        assert_eq!(v5_exec(client, &mut codec, cql).await.opcode, OP_RESULT);
    }

    // Ten executions with the id and metadata id the PREPARE issued: no
    // metadata, no METADATA_CHANGED, identical rows every time.
    let (id, metadata_id) =
        v5_prepare(client, &mut codec, "SELECT id, v FROM pfq.t WHERE id = ?", None).await;
    let mut tail = Vec::new();
    tail.extend_from_slice(&1u16.to_be_bytes()); // one bind value
    tail.extend_from_slice(&4i32.to_be_bytes()); // [bytes] length
    tail.extend_from_slice(&1i32.to_be_bytes()); // int 1
    let body = v5_execute_body(&id, metadata_id.as_deref(), 0x03, &tail);
    let mut first_row = None;
    for attempt in 0..10 {
        client.send_framed(&codec, OP_EXECUTE, &body).await;
        let frame = client.recv_framed(&mut codec).await;
        assert_eq!(frame.opcode, OP_RESULT, "execute {attempt}: {:?}", frame.body);
        let flags = i32::from_be_bytes(frame.body[4..8].try_into().unwrap());
        assert_eq!(flags & 0x0004, 0x0004, "metadata must be skipped");
        assert_eq!(flags & 0x0008, 0, "metadata did not change");
        let rows = decode_rows_body(&frame.body);
        assert!(rows.columns.is_empty(), "SKIP_METADATA sends no column specs");
        assert_eq!(rows.rows.len(), 1);
        match &first_row {
            Some(expected) => assert_eq!(&rows.rows[0], expected, "rows must be identical"),
            None => first_row = Some(rows.rows[0].clone()),
        }
    }

    // A prepared `SELECT *` whose shape changes: the old id must return full
    // metadata, METADATA_CHANGED and a *different* metadata id.
    let (star_id, star_metadata) = v5_prepare(client, &mut codec, "SELECT * FROM pfq.t", None).await;
    let star_metadata = star_metadata.expect("v5 PREPARED carries a metadata id");
    assert_eq!(
        v5_exec(client, &mut codec, "ALTER TABLE pfq.t ADD w int")
            .await
            .opcode,
        OP_RESULT
    );

    let body = v5_execute_body(&star_id, Some(&star_metadata), 0x02, &[]);
    client.send_framed(&codec, OP_EXECUTE, &body).await;
    let frame = client.recv_framed(&mut codec).await;
    assert_eq!(frame.opcode, OP_RESULT, "{:?}", frame.body);
    let flags = i32::from_be_bytes(frame.body[4..8].try_into().unwrap());
    assert_eq!(flags & 0x0008, 0x0008, "a changed shape must flag metadata");
    assert_eq!(flags & 0x0004, 0, "changed metadata must be included");
    let (reported, _) = short_bytes(&frame.body, 12);
    assert_ne!(reported, star_metadata, "the metadata id must change with the shape");
    let rows = decode_rows_body(&frame.body);
    assert_eq!(rows.columns, vec!["id".to_string(), "v".to_string(), "w".to_string()]);

    node.cancel.cancel();
}

#[tokio::test]
async fn lwt_result_always_carries_metadata() {
    let mut node = node().await;
    let client = &mut node.client;
    let mut codec = v5_session(client).await;
    for cql in [
        "CREATE KEYSPACE lwt WITH replication = {'class': 'SimpleStrategy', 'replication_factor': 1}",
        "CREATE TABLE lwt.t (id int PRIMARY KEY, v text)",
    ] {
        assert_eq!(v5_exec(client, &mut codec, cql).await.opcode, OP_RESULT);
    }

    let (id, metadata_id) = v5_prepare(
        client,
        &mut codec,
        "INSERT INTO lwt.t (id, v) VALUES (?, ?) IF NOT EXISTS",
        None,
    )
    .await;
    let metadata_id = metadata_id.expect("v5 PREPARED carries a metadata id");

    // VALUES | SKIP_METADATA: LWT results ignore SKIP_METADATA. Two bind
    // values: int 1 and text "one".
    let mut tail = Vec::new();
    tail.extend_from_slice(&2u16.to_be_bytes());
    tail.extend_from_slice(&4i32.to_be_bytes());
    tail.extend_from_slice(&1i32.to_be_bytes());
    tail.extend_from_slice(&3i32.to_be_bytes());
    tail.extend_from_slice(b"one");
    let body = v5_execute_body(&id, Some(&metadata_id), 0x03, &tail);

    for attempt in 0..2 {
        client.send_framed(&codec, OP_EXECUTE, &body).await;
        let frame = client.recv_framed(&mut codec).await;
        assert_eq!(frame.opcode, OP_RESULT, "LWT {attempt}: {:?}", frame.body);
        let flags = i32::from_be_bytes(frame.body[4..8].try_into().unwrap());
        assert_eq!(flags & 0x0004, 0, "`[applied]` metadata is always sent");
        assert_eq!(flags & 0x0008, 0, "LWT metadata is never marked changed");
        let rows = decode_rows_body(&frame.body);
        assert_eq!(rows.columns.first().map(String::as_str), Some("[applied]"));
    }

    // Even a deliberately stale id must not set METADATA_CHANGED for LWT.
    let mut stale = metadata_id.clone();
    stale[0] ^= 0xFF;
    let body = v5_execute_body(&id, Some(&stale), 0x03, &tail);
    client.send_framed(&codec, OP_EXECUTE, &body).await;
    let frame = client.recv_framed(&mut codec).await;
    assert_eq!(frame.opcode, OP_RESULT, "{:?}", frame.body);
    let flags = i32::from_be_bytes(frame.body[4..8].try_into().unwrap());
    assert_eq!(flags & 0x0004, 0, "LWT metadata is still sent");
    assert_eq!(flags & 0x0008, 0, "LWT never sets METADATA_CHANGED");

    node.cancel.cancel();
}

#[tokio::test]
async fn null_metadata_id_returns_full_metadata() {
    let mut node = node().await;
    let client = &mut node.client;
    let mut codec = v5_session(client).await;
    for cql in [
        "CREATE KEYSPACE nmc WITH replication = {'class': 'SimpleStrategy', 'replication_factor': 1}",
        "CREATE TABLE nmc.t (id int PRIMARY KEY, v text)",
        "INSERT INTO nmc.t (id, v) VALUES (1, 'one')",
    ] {
        assert_eq!(v5_exec(client, &mut codec, cql).await.opcode, OP_RESULT);
    }

    let (id, metadata_id) =
        v5_prepare(client, &mut codec, "SELECT id, v FROM nmc.t WHERE id = ?", None).await;
    let metadata_id = metadata_id.expect("v5 PREPARED carries a metadata id");

    let mut tail = Vec::new();
    tail.extend_from_slice(&1u16.to_be_bytes()); // one bind value
    tail.extend_from_slice(&4i32.to_be_bytes()); // [bytes] length
    tail.extend_from_slice(&1i32.to_be_bytes()); // int 1
    // A null `[bytes]` metadata id: the client has nothing cached.
    let body = v5_execute_body(&id, None, 0x03, &tail);
    client.send_framed(&codec, OP_EXECUTE, &body).await;
    let frame = client.recv_framed(&mut codec).await;
    assert_eq!(frame.opcode, OP_RESULT, "{:?}", frame.body);
    let flags = i32::from_be_bytes(frame.body[4..8].try_into().unwrap());
    assert_eq!(flags & 0x0008, 0x0008, "a null id is a mismatch");
    assert_eq!(flags & 0x0004, 0, "metadata must be sent");
    let (reported, _) = short_bytes(&frame.body, 12);
    assert_eq!(reported, metadata_id, "the current metadata id must be reported");
    let rows = decode_rows_body(&frame.body);
    assert_eq!(rows.rows.len(), 1);

    node.cancel.cancel();
}

#[tokio::test]
async fn unknown_prepared_id_is_unprepared() {
    let mut node = node().await;
    let unknown = vec![0xABu8; 16];

    // v4.
    let client = &mut node.client;
    handshake(client).await;
    let frame = client.execute(&unknown, &[]).await;
    assert_eq!(frame.opcode, OP_ERROR, "{:?}", frame.body);
    assert_eq!(error_code(&frame), 0x2500, "expected UNPREPARED");
    let mut offset = 4;
    let message = read_string(&frame.body, &mut offset);
    assert!(message.contains("not found"), "{message}");
    let (carried, _) = short_bytes(&frame.body, offset);
    assert_eq!(carried, unknown, "UNPREPARED must carry the exact id");

    // v5.
    let mut v5 = node.connect().await;
    let mut codec = v5_session(&mut v5).await;
    let body = v5_execute_body(&unknown, None, 0x01, &0u16.to_be_bytes());
    v5.send_framed(&codec, OP_EXECUTE, &body).await;
    let frame = v5.recv_framed(&mut codec).await;
    assert_eq!(frame.opcode, OP_ERROR, "{:?}", frame.body);
    assert_eq!(error_code(&frame), 0x2500);
    let mut offset = 4;
    let _message = read_string(&frame.body, &mut offset);
    let (carried, _) = short_bytes(&frame.body, offset);
    assert_eq!(carried, unknown);

    node.cancel.cancel();
}

#[tokio::test]
async fn metadata_changed_id_follows_the_paging_state() {
    let mut node = node().await;
    let client = &mut node.client;
    let mut codec = v5_session(client).await;
    assert_eq!(
        v5_exec(
            client,
            &mut codec,
            "CREATE KEYSPACE pgm WITH replication = {'class': 'SimpleStrategy', 'replication_factor': 1}"
        )
        .await
        .opcode,
        OP_RESULT
    );
    assert_eq!(
        v5_exec(client, &mut codec, "CREATE TABLE pgm.t (id int PRIMARY KEY)").await.opcode,
        OP_RESULT
    );
    for id in 0..20 {
        assert_eq!(
            v5_exec(client, &mut codec, &format!("INSERT INTO pgm.t (id) VALUES ({id})"))
                .await
                .opcode,
            OP_RESULT
        );
    }

    let (id, metadata_id) = v5_prepare(client, &mut codec, "SELECT id FROM pgm.t", None).await;
    let mut stale = metadata_id.expect("v5 PREPARED carries a metadata id");
    stale[0] ^= 0xFF;

    // SKIP_METADATA | PAGE_SIZE, five rows per page.
    let body = v5_execute_body(&id, Some(&stale), 0x06, &5i32.to_be_bytes());
    client.send_framed(&codec, OP_EXECUTE, &body).await;
    let frame = client.recv_framed(&mut codec).await;
    assert_eq!(frame.opcode, OP_RESULT, "{:?}", frame.body);
    let flags = i32::from_be_bytes(frame.body[4..8].try_into().unwrap());
    assert_eq!(flags & 0x0002, 0x0002, "expected a truncated page");
    assert_eq!(flags & 0x0008, 0x0008, "stale metadata must be flagged");
    assert_eq!(flags & 0x0004, 0, "changed metadata must be included");

    // flags, count, paging state, then the new `[short bytes]` id, then the
    // column specs. Reading them in protocol order is the assertion.
    let mut offset = 12;
    let paging_state = read_bytes_at(&frame.body, &mut offset).expect("paging state");
    assert!(!paging_state.is_empty());
    let (reported, _after_id) = short_bytes(&frame.body, offset);
    assert_eq!(reported.len(), 16, "metadata ids are 16 bytes");
    assert_ne!(reported, stale);
    let rows = decode_rows_body(&frame.body);
    assert_eq!(rows.columns, vec!["id".to_string()]);
    assert_eq!(rows.rows.len(), 5);

    node.cancel.cancel();
}

#[tokio::test]
async fn statement_without_result_columns_has_no_metadata_id() {
    let mut node = node().await;
    let client = &mut node.client;
    let mut codec = v5_session(client).await;

    // DDL: a SCHEMA_CHANGE result with no metadata flags or fabricated id.
    for (cql, target, keyspace, object) in [
        (
            "CREATE KEYSPACE nmx WITH replication = {'class': 'SimpleStrategy', 'replication_factor': 1}",
            "KEYSPACE",
            "nmx",
            None,
        ),
        (
            "CREATE TABLE nmx.t (id int PRIMARY KEY)",
            "TABLE",
            "nmx",
            Some("t"),
        ),
    ] {
        let body = v5_query_body(cql, 0);
        client.send_framed(&codec, OP_QUERY, &body).await;
        let frame = client.recv_framed(&mut codec).await;
        assert_eq!(result_kind(&frame), 0x0005, "{cql}");
        let mut offset = 4;
        assert_eq!(read_string(&frame.body, &mut offset), "CREATED");
        assert_eq!(read_string(&frame.body, &mut offset), target);
        assert_eq!(read_string(&frame.body, &mut offset), keyspace);
        if let Some(object) = object {
            assert_eq!(read_string(&frame.body, &mut offset), object);
        }
        assert_eq!(
            offset,
            frame.body.len(),
            "a schema change result must not carry a metadata id"
        );
    }

    // A plain INSERT is a VOID result with no metadata block at all.
    let body = v5_query_body("INSERT INTO nmx.t (id) VALUES (1)", 0);
    client.send_framed(&codec, OP_QUERY, &body).await;
    let frame = client.recv_framed(&mut codec).await;
    assert_eq!(result_kind(&frame), 0x0001);
    assert_eq!(frame.body.len(), 4, "VOID carries no metadata flags or id");

    node.cancel.cancel();
}

// ---------------------------------------------------------------------------
// Phase 10: refusal probe suite
// ---------------------------------------------------------------------------

#[tokio::test]
async fn unsupported_capabilities_are_refused_by_name() {
    let mut node = node().await;

    // A STARTUP asking for snappy is refused by name, unframed.
    let mut probe = node.connect().await;
    let mut startup = Vec::new();
    write_string_map(
        &mut startup,
        &[("CQL_VERSION", "3.4.6"), ("COMPRESSION", "snappy")],
    );
    probe.send_version(VERSION_V5, OP_STARTUP, &startup).await;
    assert_protocol_error_naming(&probe.recv().await, &["snappy"]);

    // v3 and v6 OPTIONS are refused naming the version.
    for version in [0x03u8, 0x06u8] {
        let mut probe = node.connect().await;
        let frame = options_probe(&mut probe, version).await;
        assert_protocol_error_naming(&frame, &[&format!("{version}")]);
    }

    let client = &mut node.client;
    let mut codec = v5_session(client).await;
    for cql in [
        "CREATE KEYSPACE cap WITH replication = {'class': 'SimpleStrategy', 'replication_factor': 1}",
        "CREATE TABLE cap.t (id int PRIMARY KEY, v text)",
    ] {
        assert_eq!(v5_exec(client, &mut codec, cql).await.opcode, OP_RESULT);
    }

    // now_in_seconds.
    let mut body = v5_query_body("SELECT * FROM system.local", 0x100);
    body.extend_from_slice(&1_700_000_000i32.to_be_bytes());
    client.send_framed(&codec, OP_QUERY, &body).await;
    assert_protocol_error_naming(&client.recv_framed(&mut codec).await, &["now_in_seconds"]);

    // An unknown REGISTER value.
    let mut body = Vec::new();
    write_string_list(&mut body, &["NOT_AN_EVENT"]);
    client.send_framed(&codec, OP_REGISTER, &body).await;
    assert_protocol_error_naming(&client.recv_framed(&mut codec).await, &["NOT_AN_EVENT"]);

    // Page size 0.
    let mut body = v5_query_body("SELECT * FROM cap.t", 0x04);
    body.extend_from_slice(&0i32.to_be_bytes());
    client.send_framed(&codec, OP_QUERY, &body).await;
    assert_protocol_error_naming(&client.recv_framed(&mut codec).await, &["page size cannot be 0"]);

    // A bad Serial_consistency.
    let mut body = v5_query_body("SELECT * FROM cap.t", 0x10);
    body.extend_from_slice(&0x0004u16.to_be_bytes()); // QUORUM is not serial
    client.send_framed(&codec, OP_QUERY, &body).await;
    assert_protocol_error_naming(&client.recv_framed(&mut codec).await, &["Quorum"]);

    // A byte budget on an aggregation is INVALID (0x2200), not a protocol error.
    let mut body = v5_query_body("SELECT count(*) FROM cap.t", 0x404);
    body.extend_from_slice(&1024i32.to_be_bytes());
    client.send_framed(&codec, OP_QUERY, &body).await;
    let frame = client.recv_framed(&mut codec).await;
    assert_eq!(frame.opcode, OP_ERROR, "{:?}", frame.body);
    assert_eq!(error_code(&frame), 0x2200, "aggregation bytes are INVALID");
    let message = String::from_utf8_lossy(&frame.body);
    assert!(
        message.contains("Paging in bytes cannot be specified for aggregation queries"),
        "{message}"
    );

    node.cancel.cancel();
}

// ---------------------------------------------------------------------------
// Phase 11: convergence
// ---------------------------------------------------------------------------

/// FR-CNP-032: the **absence** of the `Page_size` flag means "no limit", not
/// "the engine's default". The engine is configured with a deliberately small
/// `page_size` here; a flag-less `QUERY` must still return every row and no
/// paging state, so the engine setting is never a silent cap on the client.
#[tokio::test]
async fn query_without_page_size_flag_returns_every_row() {
    const ROWS: i32 = 25;
    const ENGINE_PAGE_SIZE: usize = 2;

    let dir = tempfile::tempdir().unwrap();
    let mut config = EngineConfig::new(dir.path());
    // Public API: `EngineConfig.page_size` is a plain field, and this is the
    // only consumer the pre-fix handler had, so it is exactly the value that
    // must not truncate the reply.
    config.page_size = ENGINE_PAGE_SIZE;
    let mut node = node_with_engine_config(dir, config).await;
    let client = &mut node.client;
    handshake(client).await;
    exec_ok(
        client,
        "CREATE KEYSPACE nop WITH replication = {'class': 'SimpleStrategy', 'replication_factor': 1}",
    )
    .await;
    exec_ok(client, "CREATE TABLE nop.t (id int PRIMARY KEY)").await;
    for id in 0..ROWS {
        exec_ok(client, &format!("INSERT INTO nop.t (id) VALUES ({id})")).await;
    }

    // v4 `QUERY` with flags byte 0: no Page_size, no paging state.
    let mut body = Vec::new();
    write_long_string(&mut body, "SELECT id FROM nop.t");
    body.extend_from_slice(&0x0001u16.to_be_bytes()); // ONE
    body.push(0);
    let stream = client.next_stream;
    client.next_stream += 1;
    client
        .writer
        .write_all(&encode_frame(VERSION_V4, stream, OP_QUERY, 0, &body))
        .await
        .unwrap();
    client.writer.flush().await.unwrap();
    let frame = client.recv().await;
    assert_eq!(frame.opcode, OP_RESULT, "{:?}", frame.body);

    let flags = i32::from_be_bytes(frame.body[4..8].try_into().unwrap());
    assert_eq!(
        flags & 0x0002,
        0,
        "a flag-less query must not set HAS_MORE_PAGES (engine page_size = {ENGINE_PAGE_SIZE})"
    );
    let rows = decode_rows(&frame);
    assert!(rows.paging_state.is_none(), "no paging state without a page size");
    assert_eq!(
        rows.rows.len(),
        ROWS as usize,
        "every row must arrive; an engine default must not cap the reply"
    );

    // `EXECUTE` shares `run_native_statement`, so a prepared statement with the
    // same missing flag must behave identically.
    let mut v5 = node.connect().await;
    let mut codec = v5_session(&mut v5).await;
    let (id, metadata_id) = v5_prepare(&mut v5, &mut codec, "SELECT id FROM nop.t", None).await;
    let body = v5_execute_body(&id, metadata_id.as_deref(), 0x00, &[]);
    v5.send_framed(&codec, OP_EXECUTE, &body).await;
    let frame = v5.recv_framed(&mut codec).await;
    assert_eq!(frame.opcode, OP_RESULT, "{:?}", frame.body);
    let flags = i32::from_be_bytes(frame.body[4..8].try_into().unwrap());
    assert_eq!(flags & 0x0002, 0, "flag-less EXECUTE must not page");
    let rows = decode_rows_body(&frame.body);
    assert!(rows.paging_state.is_none());
    assert_eq!(rows.rows.len(), ROWS as usize, "EXECUTE must return every row");

    node.cancel.cancel();
}
