//! `025` T173: `FORMAT XML` / `FORMAT MsgPack` output and input, the named
//! refusals for the binary formats, and incremental `INSERT … FORMAT`.
//!
//! Every case drives the real handler over loopback HTTP: the SQL travels in
//! `?query=`, the `INSERT … FORMAT` payload in the body, exactly the shape a
//! ClickHouse client uses. The engine under it is the real `ColumnarEngine`.
//!
//! Run: `cargo test -p spacestorage-conformance --features ch-types \
//!       --test ch_types_formats`

#![cfg(feature = "ch-types")]

mod support;

use std::sync::{Arc, RwLock};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use spacestorage_columnar::format::{decode_insert, FormatKind};
use spacestorage_handler_clickhouse::ClickHouseHttpHandler;
use spacestorage_query::capability::{ColumnBatch, ColumnMeta, ColumnarResult, EncodedColumn};
use spacestorage_query::capability::SharedColumnarOps;
use spacestorage_query::columnar_ir::OutputFormat;
use spacestorage_query::relational::LiteralValue;
use spacestorage_query::CancelToken;
use spacestorage_types::{ContainerCatalog, ValueDomain};

use support::ch;

// -- loopback harness -------------------------------------------------------

struct Server {
    addr: std::net::SocketAddr,
    task: JoinHandle<()>,
    cancel: CancellationToken,
    _dir: tempfile::TempDir,
}

impl Server {
    fn stop(self) {
        self.cancel.cancel();
        self.task.abort();
    }
}

async fn spawn(engine: SharedColumnarOps, dir: tempfile::TempDir) -> Server {
    let catalog = Arc::new(RwLock::new(ContainerCatalog::new()));
    let handler = ClickHouseHttpHandler::with_demo(catalog).with_columnar(engine);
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
        _dir: dir,
    }
}

struct Reply {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Reply {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

async fn drain(stream: &mut TcpStream) -> Vec<u8> {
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

/// A request whose body is sent as-is: either SQL or the `FORMAT` payload.
async fn request(addr: std::net::SocketAddr, path: &str, body: &[u8]) -> Reply {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    let head = format!(
        "POST {path} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Basic ZGVtbzpkZW1v\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes()).await.unwrap();
    stream.write_all(body).await.unwrap();
    let raw = drain(&mut stream).await;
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
    Reply {
        status,
        headers,
        body,
    }
}

async fn sql(addr: std::net::SocketAddr, statement: &str) -> Reply {
    request(addr, "/?database=demo", statement.as_bytes()).await
}

fn escape_query(value: &str) -> String {
    let mut out = String::with_capacity(value.len() * 3);
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char)
            }
            other => out.push_str(&format!("%{other:02X}")),
        }
    }
    out
}

/// `INSERT … FORMAT` carries its statement in `?query=` and its rows in the
/// body, which is exactly the incremental path under test.
async fn insert_format(addr: std::net::SocketAddr, statement: &str, payload: &[u8]) -> Reply {
    let path = format!("/?database=demo&query={}", escape_query(statement));
    request(addr, &path, payload).await
}

async fn select_ints(addr: std::net::SocketAddr, statement: &str) -> Vec<u64> {
    let reply = sql(addr, statement).await;
    assert_eq!(reply.status, 200, "{}", reply.text());
    reply
        .text()
        .lines()
        .filter(|line| !line.is_empty())
        .map(|line| line.trim().parse::<u64>().expect("TSV integer row"))
        .collect()
}

fn expect_code(reply: &Reply, code: u32) {
    assert_eq!(reply.status, 500, "{}", reply.text());
    assert_eq!(
        reply.header("x-clickhouse-exception-code"),
        Some(code.to_string().as_str()),
        "{}",
        reply.text()
    );
    assert!(
        reply.text().contains(&format!("Code: {code}")),
        "{}",
        reply.text()
    );
}

// -- XML --------------------------------------------------------------------

const XML_SETUP: &str =
    "CREATE TABLE t (id UInt64, s String, d Date) ENGINE = MergeTree() ORDER BY id";

#[tokio::test]
async fn xml_output_and_input_round_trip() {
    let (engine, dir) = ch::open_engine().await;
    let server = spawn(engine, dir).await;
    let addr = server.addr;

    assert_eq!(sql(addr, XML_SETUP).await.status, 200);

    let payload = "<result>\n\
        <row>\n<id>1</id>\n<s>a&amp;&lt;&gt;&quot;&apos; ю</s>\n<d>2026-01-02</d>\n</row>\n\
        <row>\n<id>2</id>\n<s>plain</s>\n<d>2026-02-03</d>\n</row>\n\
        </result>\n";
    let reply = insert_format(addr, "INSERT INTO t FORMAT XML", payload.as_bytes()).await;
    assert_eq!(reply.status, 200, "{}", reply.text());

    let out = sql(addr, "SELECT id, s, d FROM t ORDER BY id FORMAT XML").await;
    assert_eq!(out.status, 200, "{}", out.text());
    let text = out.text();
    assert!(text.starts_with("<result>"), "{text}");
    assert!(text.contains("</result>"), "{text}");
    assert!(text.contains("<row>"), "{text}");
    assert!(text.contains("<id>1</id>"), "{text}");
    // The text is escaped again on output and parses back to the same value.
    assert!(text.contains("&amp;&lt;&gt;&quot;&apos; ю"), "{text}");

    let schema = vec![
        ColumnMeta {
            name: "id".into(),
            domain: ValueDomain::Uint64,
            nullable: false,
        },
        ColumnMeta {
            name: "s".into(),
            domain: ValueDomain::Utf8,
            nullable: false,
        },
        ColumnMeta {
            name: "d".into(),
            domain: ValueDomain::Date,
            nullable: false,
        },
    ];
    let decoded = decode_insert(FormatKind::Xml, out.body.as_slice(), &schema, 8192).unwrap();
    assert!(decoded.failure.is_none(), "{decoded:?}");
    assert_eq!(
        decoded.blocks,
        vec![vec![
            vec![
                LiteralValue::UInt(1),
                LiteralValue::String("a&<>\"' ю".into()),
                LiteralValue::Date(20_455),
            ],
            vec![
                LiteralValue::UInt(2),
                LiteralValue::String("plain".into()),
                LiteralValue::Date(20_487),
            ],
        ]]
    );

    // The output is a valid input: feeding it back is a byte-identical table.
    assert_eq!(sql(addr, &XML_SETUP.replace("t (", "t2 (")).await.status, 200);
    let reinsert = insert_format(addr, "INSERT INTO t2 FORMAT XML", out.body.as_slice()).await;
    assert_eq!(reinsert.status, 200, "{}", reinsert.text());
    let left = sql(addr, "SELECT id, s, d FROM t ORDER BY id FORMAT TSV").await;
    let right = sql(addr, "SELECT id, s, d FROM t2 ORDER BY id FORMAT TSV").await;
    assert_eq!(left.body, right.body);

    server.stop();
}

// -- MsgPack ----------------------------------------------------------------

/// A two-row result built with the real encoder, used as an `INSERT` payload.
fn msgpack_payload() -> (Vec<u8>, Vec<ColumnMeta>, Vec<Vec<LiteralValue>>) {
    let schema = vec![
        ColumnMeta {
            name: "id".into(),
            domain: ValueDomain::Uint64,
            nullable: false,
        },
        ColumnMeta {
            name: "s".into(),
            domain: ValueDomain::Utf8,
            nullable: false,
        },
        ColumnMeta {
            name: "n".into(),
            domain: ValueDomain::Nullable {
                inner: Box::new(ValueDomain::Int64),
            },
            nullable: true,
        },
    ];
    let values = vec![
        vec![
            LiteralValue::UInt(10),
            LiteralValue::String("héllo".into()),
            LiteralValue::Null,
        ],
        vec![
            LiteralValue::UInt(20),
            LiteralValue::String("world".into()),
            LiteralValue::Int(-5),
        ],
    ];
    let columns = schema
        .iter()
        .enumerate()
        .map(|(ordinal, meta)| {
            let column_values: Vec<LiteralValue> =
                values.iter().map(|row| row[ordinal].clone()).collect();
            let encoded =
                spacestorage_columnar::plain::encode_column_data(&meta.domain, &column_values)
                    .unwrap();
            EncodedColumn {
                ordinal: ordinal as u16,
                domain: meta.domain.clone(),
                plain: encoded.plain,
                nulls: encoded.nulls,
            }
        })
        .collect();
    let result = ColumnarResult {
        schema: schema.clone(),
        batches: vec![ColumnBatch {
            rows: values.len() as u32,
            columns,
        }],
        tag: "select".into(),
        rows: values.len() as u64,
        counters: Default::default(),
    };
    let payload = spacestorage_columnar::format::encode_to_vec(
        &result,
        FormatKind::MsgPack,
        &spacestorage_columnar::format::FormatConfig::default(),
        &CancelToken::new(),
    )
    .unwrap();
    (payload, schema, values)
}

#[tokio::test]
async fn msgpack_output_and_input_round_trip() {
    let (engine, dir) = ch::open_engine().await;
    let server = spawn(engine, dir).await;
    let addr = server.addr;

    assert_eq!(
        sql(
            addr,
            "CREATE TABLE t (id UInt64, s String, n Nullable(Int64)) \
             ENGINE = MergeTree() ORDER BY id"
        )
        .await
        .status,
        200
    );

    let (payload, schema, expected) = msgpack_payload();
    let reply = insert_format(addr, "INSERT INTO t FORMAT MsgPack", &payload).await;
    assert_eq!(reply.status, 200, "{}", reply.text());

    let out = sql(addr, "SELECT id, s, n FROM t ORDER BY id FORMAT MsgPack").await;
    assert_eq!(out.status, 200, "{}", out.text());
    let decoded = decode_insert(FormatKind::MsgPack, out.body.as_slice(), &schema, 8192).unwrap();
    assert!(decoded.failure.is_none(), "{decoded:?}");
    assert_eq!(decoded.blocks, vec![expected]);

    // The MsgPack output is accepted as input for a second table.
    assert_eq!(
        sql(
            addr,
            "CREATE TABLE t2 (id UInt64, s String, n Nullable(Int64)) \
             ENGINE = MergeTree() ORDER BY id"
        )
        .await
        .status,
        200
    );
    let reinsert = insert_format(addr, "INSERT INTO t2 FORMAT MsgPack", out.body.as_slice()).await;
    assert_eq!(reinsert.status, 200, "{}", reinsert.text());
    let left = sql(addr, "SELECT id, s, n FROM t ORDER BY id FORMAT TSV").await;
    let right = sql(addr, "SELECT id, s, n FROM t2 ORDER BY id FORMAT TSV").await;
    assert_eq!(left.body, right.body);

    server.stop();
}

// -- named refusals ---------------------------------------------------------

#[tokio::test]
async fn binary_formats_are_refused_by_name_before_rows() {
    let (engine, dir) = ch::open_engine().await;
    let server = spawn(engine, dir).await;
    let addr = server.addr;

    assert_eq!(
        sql(addr, "CREATE TABLE t (id UInt64) ENGINE = MergeTree() ORDER BY id")
            .await
            .status,
        200
    );
    assert_eq!(
        sql(addr, "INSERT INTO t VALUES (1), (2)").await.status,
        200
    );

    for (name, needle) in [
        ("Parquet", "Parquet"),
        ("ORC", "ORC"),
        ("Arrow", "Arrow"),
        ("Avro", "Avro"),
        ("Protobuf", "Protobuf"),
    ] {
        let out = sql(addr, &format!("SELECT id FROM t FORMAT {name}")).await;
        expect_code(&out, 48);
        let text = out.text();
        assert!(
            text.to_ascii_lowercase()
                .contains(&needle.to_ascii_lowercase()),
            "{name}: {text}"
        );
        // No row was produced: the body is the exception, not a data prefix.
        assert!(!text.contains("<row>"), "{name}: {text}");
        assert!(!text.contains("1\n"), "{name}: {text}");

        let insert = insert_format(
            addr,
            &format!("INSERT INTO t FORMAT {name}"),
            b"not a payload",
        )
        .await;
        expect_code(&insert, 48);
        assert!(
            insert
                .text()
                .to_ascii_lowercase()
                .contains(&needle.to_ascii_lowercase()),
            "{name}: {}",
            insert.text()
        );
    }

    // The refusals wrote nothing.
    assert_eq!(
        select_ints(addr, "SELECT id FROM t ORDER BY id FORMAT TSV").await,
        vec![1, 2]
    );

    server.stop();
}

// -- incremental input ------------------------------------------------------

#[tokio::test]
async fn bad_row_in_second_block_keeps_the_durable_prefix() {
    let (engine, dir) = ch::open_engine().await;
    let server = spawn(engine, dir).await;
    let addr = server.addr;

    assert_eq!(
        sql(
            addr,
            "CREATE TABLE t (id UInt64) ENGINE = MergeTree() ORDER BY id \
             SETTINGS index_granularity = 2"
        )
        .await
        .status,
        200
    );

    // Block 1 is rows 1 and 2; block 2 starts at row 3 and its value is not a
    // `UInt64`. The first block must already be durable when `27` is returned.
    let payload = "<result>\n\
        <row><id>1</id></row>\n\
        <row><id>2</id></row>\n\
        <row><id>3</id></row>\n\
        <row><id>oops</id></row>\n\
        </result>\n";
    let reply = insert_format(addr, "INSERT INTO t FORMAT XML", payload.as_bytes()).await;
    expect_code(&reply, 27);
    let text = reply.text();
    assert!(text.contains("block 2"), "{text}");
    assert!(text.contains("row 4"), "{text}");
    assert!(text.contains("id"), "{text}");

    assert_eq!(
        select_ints(addr, "SELECT id FROM t ORDER BY id FORMAT TSV").await,
        vec![1, 2],
        "the durable prefix of the first block survives the bad row"
    );

    // A corrected payload appends the rest without duplicating the prefix.
    let fixed = "<result>\n\
        <row><id>3</id></row>\n\
        <row><id>4</id></row>\n\
        </result>\n";
    let reply = insert_format(addr, "INSERT INTO t FORMAT XML", fixed.as_bytes()).await;
    assert_eq!(reply.status, 200, "{}", reply.text());
    assert_eq!(
        select_ints(addr, "SELECT id FROM t ORDER BY id FORMAT TSV").await,
        vec![1, 2, 3, 4]
    );

    server.stop();
}

// -- the format table -------------------------------------------------------

#[test]
fn every_chsql_format_maps_to_the_one_output_table() {
    use spacestorage_chsql::ast::Format;

    for (format, expected) in [
        (Format::Native, OutputFormat::Native),
        (Format::RowBinary, OutputFormat::RowBinary),
        (Format::Csv, OutputFormat::Csv),
        (Format::Tsv, OutputFormat::Tsv),
        (Format::JsonEachRow, OutputFormat::JsonEachRow),
        (Format::Xml, OutputFormat::Xml),
        (Format::MsgPack, OutputFormat::MsgPack),
        (Format::Parquet, OutputFormat::Parquet),
        (Format::Orc, OutputFormat::Orc),
        (Format::Arrow, OutputFormat::Arrow),
        (Format::Avro, OutputFormat::Avro),
        (Format::Protobuf, OutputFormat::Protobuf),
    ] {
        // `Format::parse` and `OutputFormat::parse` agree on the spelling.
        assert_eq!(Format::parse(expected.as_str()), Some(format));
    }
}
