//! MongoDB wire conformance (`026` T010, T032, T033).
//!
//! Drives the live loopback entrypoint with raw frames: wrong protocol bytes,
//! legacy opcodes, and `OP_COMPRESSED`.

mod support;

use std::time::Duration;

use support::mongodb_live::{MongoLab, read_reply_within};
use tokio::io::AsyncWriteExt;

/// MDB-WIRE-004 / FR-MDB-005 / SC-MDB-005: non-MongoDB first bytes receive an
/// OP_MSG `{ok:0, errmsg:"protocol_mismatch", code:17}` within one second.
#[tokio::test]
async fn wrong_protocol_one_second() {
    let lab = MongoLab::start().await;
    let mut stream = lab.raw().await;
    // HTTP/1.1 request line: definitely not a MongoDB header.
    stream
        .write_all(b"GET / HTTP/1.1\r\nHost: example\r\n\r\n")
        .await
        .unwrap();
    let reply = read_reply_within(&mut stream, Duration::from_secs(1)).await;
    assert_eq!(reply.get_f64("ok").unwrap(), 0.0);
    assert_eq!(reply.get_i32("code").unwrap(), 17);
    assert_eq!(reply.get_str("errmsg").unwrap(), "protocol_mismatch");
}

/// One frame with the given opcode: header plus four unparsed body bytes.
fn raw_frame(opcode: i32) -> Vec<u8> {
    let mut out = Vec::with_capacity(20);
    out.extend_from_slice(&20i32.to_le_bytes());
    out.extend_from_slice(&1i32.to_le_bytes());
    out.extend_from_slice(&0i32.to_le_bytes());
    out.extend_from_slice(&opcode.to_le_bytes());
    out.extend_from_slice(&0i32.to_le_bytes());
    out
}

/// Parse an OP_MSG frame into its flag bits and `(kind, payload)` sections.
/// A kind-0 payload is the body document; a kind-1 payload is the sequence body
/// including its own leading size, identifier and documents.
fn parse_op_msg(frame: &[u8]) -> (i32, Vec<(u8, Vec<u8>)>) {
    let len = i32::from_le_bytes([frame[0], frame[1], frame[2], frame[3]]) as usize;
    assert_eq!(len, frame.len(), "declared length matches the frame");
    let opcode = i32::from_le_bytes([frame[12], frame[13], frame[14], frame[15]]);
    assert_eq!(
        opcode,
        spacestorage_handler_mongodb::OP_MSG,
        "frame is OP_MSG"
    );
    let flags = i32::from_le_bytes([frame[16], frame[17], frame[18], frame[19]]);
    let mut position = spacestorage_handler_mongodb::HEADER_LEN + 4;
    let mut sections = Vec::new();
    while position < frame.len() {
        let kind = frame[position];
        position += 1;
        assert!(kind == 0 || kind == 1, "unknown section kind {kind}");
        let size = i32::from_le_bytes([
            frame[position],
            frame[position + 1],
            frame[position + 2],
            frame[position + 3],
        ]) as usize;
        sections.push((kind, frame[position..position + size].to_vec()));
        position += size;
    }
    (flags, sections)
}

/// Read one raw frame (header plus body) from a live socket.
async fn read_frame(stream: &mut tokio::net::TcpStream) -> Vec<u8> {
    use tokio::io::AsyncReadExt;
    let mut header = [0u8; spacestorage_handler_mongodb::HEADER_LEN];
    stream.read_exact(&mut header).await.unwrap();
    let len = i32::from_le_bytes([header[0], header[1], header[2], header[3]]) as usize;
    let mut frame = header.to_vec();
    let mut rest = vec![0u8; len - spacestorage_handler_mongodb::HEADER_LEN];
    stream.read_exact(&mut rest).await.unwrap();
    frame.extend_from_slice(&rest);
    frame
}

/// MDB-WIRE-001: kind-0 and kind-1 OP_MSG framing round-trips on the live wire.
#[tokio::test]
async fn op_msg_round_trip() {
    let lab = MongoLab::start().await;

    // Kind-0 only: `ping` is a body section and nothing else.
    let frame = support::mongodb_live::encode_op_msg(
        1,
        &spacestorage_handler_mongodb::bson::doc! { "ping": 1i32, "$db": "admin" },
        &[],
    );
    let (flags, sections) = parse_op_msg(&frame);
    assert_eq!(flags, 0);
    assert_eq!(sections.len(), 1);
    assert_eq!(sections[0].0, 0);
    let body = spacestorage_handler_mongodb::bson::Document::from_reader(&sections[0].1[..])
        .expect("kind-0 body decodes");
    assert_eq!(body.get_i32("ping").unwrap(), 1);

    let mut stream = lab.raw().await;
    stream.write_all(&frame).await.unwrap();
    let reply = read_frame(&mut stream).await;
    let (flags, sections) = parse_op_msg(&reply);
    assert_eq!(flags & 1, 0, "reply carries no checksum: {flags}");
    assert_eq!(sections.len(), 1);
    assert_eq!(sections[0].0, 0);
    let reply_body = spacestorage_handler_mongodb::bson::Document::from_reader(&sections[0].1[..])
        .expect("reply body decodes");
    assert_eq!(reply_body.get_f64("ok").unwrap(), 1.0);

    // Kind-1: the `documents` sequence follows the body section.
    let documents = vec![
        spacestorage_handler_mongodb::bson::doc! { "_id": 1i32 },
        spacestorage_handler_mongodb::bson::doc! { "_id": 2i32 },
    ];
    let body = spacestorage_handler_mongodb::bson::doc! { "insert": "wire", "$db": "demo" };
    let frame = support::mongodb_live::encode_op_msg(
        2,
        &body,
        &[("documents".to_string(), documents.clone())],
    );
    let (flags, sections) = parse_op_msg(&frame);
    assert_eq!(flags, 0);
    assert_eq!(sections.len(), 2);
    assert_eq!(sections[0].0, 0);
    assert_eq!(sections[1].0, 1);
    let sequence = &sections[1].1;
    assert_eq!(&sequence[4..14], b"documents\0", "sequence identifier");
    let body = spacestorage_handler_mongodb::bson::Document::from_reader(&sections[0].1[..])
        .expect("kind-0 body decodes");
    assert_eq!(body.get_str("insert").unwrap(), "wire");

    // The same encoder sends the frame the live server accepts: both kind-1
    // documents land, so the sequence was not silently dropped.
    let mut conn = lab.connect().await;
    conn.authenticate("demo", "demo", "admin").await;
    let reply = conn
        .send(
            spacestorage_handler_mongodb::bson::doc! { "insert": "wire", "$db": "demo" },
            vec![("documents".to_string(), documents)],
        )
        .await;
    assert_eq!(reply.get_f64("ok").unwrap(), 1.0, "{reply:?}");
    assert_eq!(reply.get_i32("n").unwrap(), 2, "{reply:?}");
    let found = conn.find_all("demo", "wire").await;
    assert_eq!(
        found
            .get_document("cursor")
            .unwrap()
            .get_array("firstBatch")
            .unwrap()
            .len(),
        2
    );
}

/// MDB-WIRE-002 / FR-MDB-003: raw legacy opcodes are refused by name within one
/// second; the connection closes.
#[tokio::test]
async fn legacy_opcode_refused() {
    let lab = MongoLab::start().await;
    for (opcode, name) in [
        (2004, "OP_QUERY"),
        (2002, "OP_INSERT"),
        (2001, "OP_UPDATE"),
        (2006, "OP_DELETE"),
        (2005, "OP_GET_MORE"),
    ] {
        let mut stream = lab.raw().await;
        stream.write_all(&raw_frame(opcode)).await.unwrap();
        let reply = read_reply_within(&mut stream, Duration::from_secs(1)).await;
        assert_eq!(reply.get_i32("code").unwrap(), 17, "{name}: {reply:?}");
        assert!(
            reply.get_str("errmsg").unwrap().contains(name),
            "refusal must name {name}: {reply:?}"
        );
    }
}

/// MDB-WIRE-003: `OP_COMPRESSED` is refused by name and `hello` advertises no
/// compression at all.
#[tokio::test]
async fn compression_refused() {
    let lab = MongoLab::start().await;
    let mut stream = lab.raw().await;
    stream.write_all(&raw_frame(2012)).await.unwrap();
    let reply = read_reply_within(&mut stream, Duration::from_secs(1)).await;
    assert_eq!(reply.get_i32("code").unwrap(), 17, "{reply:?}");
    assert!(reply.get_str("errmsg").unwrap().contains("OP_COMPRESSED"));

    let mut conn = lab.connect().await;
    let hello = conn
        .command("admin", spacestorage_handler_mongodb::bson::doc! { "hello": 1i32 })
        .await;
    assert!(!hello.contains_key("compression"));
}
