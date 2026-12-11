//! MongoDB conformance (`026`) — size and connection limits (US9: T094/T096).
//!
//! Each case boots a lab with explicit `LimitServices` so the advertised
//! `hello` numbers and the refusals come from the same live values.

mod support;

use std::sync::Arc;
use std::time::Duration;

use sha2::{Digest, Sha256};
use spacestorage_compat::{LimitServices, Limits, SessionCounters};
use spacestorage_handler_mongodb::MongoDbAuth;
use spacestorage_handler_mongodb::auth::base64_encode;
use spacestorage_handler_mongodb::bson::{Bson, Document, doc};
use support::mongodb_live::{
    MongoConn, MongoLab, hmac_sha256, parse_server_first, pbkdf2_sha256, read_reply_within,
};
use tokio::io::AsyncWriteExt;

fn fixed_limits(limits: Limits) -> LimitServices {
    LimitServices::with_fixed(Arc::new(SessionCounters::new()), limits)
}

async fn lab_with(limits: Limits) -> (MongoLab, MongoConn) {
    let lab = MongoLab::start_with(
        MongoDbAuth::bootstrap("demo", "demo", &["demo", "admin"]),
        fixed_limits(limits),
    )
    .await;
    let mut conn = lab.connect().await;
    conn.authenticate("demo", "demo", "admin").await;
    (lab, conn)
}

fn ok(reply: &Document) {
    assert_eq!(reply.get_f64("ok").unwrap_or(0.0), 1.0, "{reply:?}");
}

fn code(reply: &Document) -> i32 {
    reply
        .get_i32("code")
        .or_else(|_| reply.get_i64("code").map(|value| value as i32))
        .unwrap_or_else(|_| panic!("expected code, got {reply:?}"))
}

fn errmsg(reply: &Document) -> &str {
    reply.get_str("errmsg").expect("errmsg")
}

fn first_batch(reply: &Document) -> Vec<Document> {
    reply
        .get_document("cursor")
        .expect("cursor reply")
        .get_array("firstBatch")
        .expect("firstBatch")
        .iter()
        .map(|value| value.as_document().cloned().expect("document batch item"))
        .collect()
}

fn write_error(reply: &Document) -> (&str, i32) {
    let error = reply.get_array("writeErrors").expect("writeErrors")[0]
        .as_document()
        .expect("write error document");
    (
        error.get_str("errmsg").expect("errmsg"),
        error.get_i32("code").expect("code"),
    )
}

/// MDB-LIM-001 / FR-MDB-100/104: one message cap, one document cap, and named
/// connection caps; nothing is truncated into a document.
#[tokio::test]
async fn named_caps() {
    let (lab, mut conn) = lab_with(Limits {
        max_value: 1024,
        max_query_text: 8192,
        max_result: 1 << 20,
        ..Default::default()
    })
    .await;

    let hello = conn.command("admin", doc! { "hello": 1i32 }).await;
    ok(&hello);
    assert_eq!(hello.get_i32("maxBsonObjectSize").unwrap(), 1024);
    assert_eq!(hello.get_i32("maxMessageSizeBytes").unwrap(), 8192);

    // A single document over the advertised cap is refused by name.
    let big = "x".repeat(2000);
    let inserted = conn
        .command_with_sequences(
            "demo",
            doc! { "insert": "caps" },
            vec![("documents".to_string(), vec![doc! { "_id": 1i32, "payload": big.clone() }])],
        )
        .await;
    ok(&inserted);
    let (message, error_code) = write_error(&inserted);
    assert_eq!(error_code, 10334, "{inserted:?}");
    assert_eq!(message, "limit_exceeded:document");
    assert!(first_batch(&conn.find_all("demo", "caps").await).is_empty());

    // An update whose resulting document is over the cap is refused too.
    conn.insert_one("demo", "caps", doc! { "_id": 2i32, "payload": "small" })
        .await;
    let updated = conn
        .command_with_sequences(
            "demo",
            doc! { "update": "caps" },
            vec![(
                "updates".to_string(),
                vec![doc! { "q": { "_id": 2i32 }, "u": { "$set": { "payload": big } } }],
            )],
        )
        .await;
    ok(&updated);
    let (message, error_code) = write_error(&updated);
    assert_eq!(error_code, 10334, "{updated:?}");
    assert_eq!(message, "limit_exceeded:document");
    let stored = conn
        .command("demo", doc! { "find": "caps", "filter": { "_id": 2i32 } })
        .await;
    assert_eq!(
        first_batch(&stored)[0].get_str("payload").unwrap(),
        "small",
        "the refused update changed the document"
    );

    // A declared message longer than `max_query_text` is refused before any
    // section is decoded and the connection closes.
    let mut stream = lab.raw().await;
    let length = 9000i32;
    stream.write_all(&length.to_le_bytes()).await.unwrap();
    stream.write_all(&1i32.to_le_bytes()).await.unwrap();
    stream.write_all(&0i32.to_le_bytes()).await.unwrap();
    stream
        .write_all(&spacestorage_handler_mongodb::OP_MSG.to_le_bytes())
        .await
        .unwrap();
    let reply = read_reply_within(&mut stream, Duration::from_secs(1)).await;
    assert_eq!(code(&reply), 10334, "{reply:?}");
    assert_eq!(errmsg(&reply), "limit_exceeded:query_text");

    // Entrypoint cap: a second connection is refused with the named limit. The
    // first connection must send one frame so the cap counts it (the counter is
    // taken after the protocol signature is peeked).
    let capped_lab = MongoLab::start_with(
        MongoDbAuth::bootstrap("demo", "demo", &["demo", "admin"]),
        fixed_limits(Limits {
            max_connections_per_entrypoint: 1,
            max_connections_per_principal: 10,
            ..Default::default()
        }),
    )
    .await;
    let mut held = capped_lab.connect().await;
    ok(&held.command("admin", doc! { "hello": 1i32 }).await);
    let mut second = capped_lab.connect().await;
    let refused = second.command("admin", doc! { "hello": 1i32 }).await;
    assert_eq!(code(&refused), 71, "{refused:?}");
    assert_eq!(errmsg(&refused), "limit_exceeded:connections_entrypoint");

    // Principal cap: the same login cannot hold two authenticated sessions.
    let principal_lab = MongoLab::start_with(
        MongoDbAuth::bootstrap("demo", "demo", &["demo", "admin"]),
        fixed_limits(Limits {
            max_connections_per_entrypoint: 10,
            max_connections_per_principal: 1,
            ..Default::default()
        }),
    )
    .await;
    let mut first_principal = principal_lab.connect().await;
    first_principal.authenticate("demo", "demo", "admin").await;
    let mut second_principal = principal_lab.connect().await;
    let done = sasl(&mut second_principal, "demo", "demo", "admin").await;
    assert_eq!(code(&done), 71, "{done:?}");
    assert_eq!(errmsg(&done), "limit_exceeded:connections_principal");

    capped_lab.shutdown();
    principal_lab.shutdown();
}

/// UND-2 / `contracts/commands.md`: a batch over the advertised
/// `maxWriteBatchSize` writes nothing.
#[tokio::test]
async fn batch_limit() {
    let (lab, mut conn) = lab_with(Limits::default()).await;

    let hello = conn.command("admin", doc! { "hello": 1i32 }).await;
    assert_eq!(hello.get_i32("maxWriteBatchSize").unwrap(), 1000);

    let documents: Vec<Document> = (0..1001i32).map(|id| doc! { "_id": id }).collect();
    let inserted = conn
        .command_with_sequences(
            "demo",
            doc! { "insert": "batched" },
            vec![("documents".to_string(), documents)],
        )
        .await;
    assert_eq!(inserted.get_f64("ok").unwrap_or(0.0), 0.0, "{inserted:?}");
    assert_eq!(code(&inserted), 10334);
    assert_eq!(
        errmsg(&inserted),
        "limit_exceeded:batch:maxWriteBatchSize=1000"
    );
    let found = conn.find_all("demo", "batched").await;
    assert!(first_batch(&found).is_empty());
    assert!(lab.catalog.read().unwrap().describe("demo", "batched").is_err());

    let deletes: Vec<Document> = (0..1001)
        .map(|_| doc! { "q": {}, "limit": 1i32 })
        .collect();
    let deleted = conn
        .command_with_sequences(
            "demo",
            doc! { "delete": "batched" },
            vec![("deletes".to_string(), deletes)],
        )
        .await;
    assert_eq!(deleted.get_f64("ok").unwrap_or(0.0), 0.0, "{deleted:?}");
    assert_eq!(code(&deleted), 10334);
    assert!(errmsg(&deleted).contains("maxWriteBatchSize=1000"));
}

/// The client half of SCRAM without the harness asserts, so the principal-cap
/// refusal reply can be observed (`limit_exceeded:connections_principal`).
async fn sasl(conn: &mut MongoConn, login: &str, password: &str, auth_source: &str) -> Document {
    let nonce = spacestorage_handler_mongodb::bson::oid::ObjectId::new().to_hex();
    let client_first_bare = format!("n={login},r={nonce}");
    let client_first = format!("n,,{client_first_bare}");
    let start = conn
        .command(
            auth_source,
            doc! {
                "saslStart": 1i32,
                "mechanism": "SCRAM-SHA-256",
                "payload": binary(client_first.as_bytes()),
            },
        )
        .await;
    assert_eq!(start.get_f64("ok").unwrap_or(0.0), 1.0, "{start:?}");
    let payload = match start.get("payload") {
        Some(Bson::Binary(binary)) => binary.bytes.clone(),
        Some(Bson::String(text)) => text.as_bytes().to_vec(),
        _ => panic!("server-first payload"),
    };
    let server_first = String::from_utf8(payload).expect("server-first utf8");
    let (server_nonce, salt, iterations) = parse_server_first(&server_first);
    let salted = pbkdf2_sha256(password.as_bytes(), &salt, iterations);
    let client_key = hmac_sha256(&salted, b"Client Key");
    let stored_key = Sha256::digest(client_key);
    let final_without_proof = format!("c=biws,r={server_nonce}");
    let auth_message = format!("{client_first_bare},{server_first},{final_without_proof}");
    let client_signature = hmac_sha256(&stored_key, auth_message.as_bytes());
    let mut proof = [0u8; 32];
    for index in 0..32 {
        proof[index] = client_key[index] ^ client_signature[index];
    }
    let final_message = format!("{final_without_proof},p={}", base64_encode(&proof));
    conn.command(
        auth_source,
        doc! {
            "saslContinue": 1i32,
            "conversationId": 1i32,
            "payload": binary(final_message.as_bytes()),
        },
    )
    .await
}

fn binary(bytes: &[u8]) -> Bson {
    Bson::Binary(spacestorage_handler_mongodb::bson::Binary {
        subtype: spacestorage_handler_mongodb::bson::spec::BinarySubtype::Generic,
        bytes: bytes.to_vec(),
    })
}
