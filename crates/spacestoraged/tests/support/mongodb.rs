//! Blocking MongoDB OP_MSG client for the 030 operational matrix.

use std::net::SocketAddr;
use std::time::Duration;

use spacestorage_handler_mongodb::auth::{base64_decode, base64_encode};
use spacestorage_handler_mongodb::bson::{self, Bson, Document, doc};
use spacestorage_handler_mongodb::{HEADER_LEN, OP_MSG};
use hmac::{Hmac, Mac};
use pbkdf2::pbkdf2_hmac_array;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::runtime::Runtime;

struct Conn {
    stream: TcpStream,
    request_id: i32,
}

impl Conn {
    async fn command(&mut self, db: &str, mut body: Document) -> Document {
        body.insert("$db", db);
        self.request_id += 1;
        let frame = encode_op_msg(self.request_id, &body, &[]);
        self.stream.write_all(&frame).await.expect("write");
        read_reply(&mut self.stream).await
    }

    async fn command_with_docs(
        &mut self,
        db: &str,
        mut body: Document,
        documents: Vec<Document>,
    ) -> Document {
        body.insert("$db", db);
        self.request_id += 1;
        let frame = encode_op_msg(
            self.request_id,
            &body,
            &[("documents".to_string(), documents)],
        );
        self.stream.write_all(&frame).await.expect("write");
        read_reply(&mut self.stream).await
    }
}

fn runtime() -> Runtime {
    Runtime::new().expect("mongodb test runtime")
}

async fn connect(addr: SocketAddr) -> Conn {
    let stream = TcpStream::connect(addr).await.expect("mongodb connect");
    Conn {
        stream,
        request_id: 0,
    }
}

async fn authenticate(conn: &mut Conn) {
    let login = "demo";
    let password = "demo";
    let auth_source = "demo";
    let nonce = format!("{}{}", login.len(), conn.request_id);
    let client_first_bare = format!("n={login},r={nonce}");
    let client_first = format!("n,,{client_first_bare}");
    let start = conn
        .command(
            auth_source,
            doc! {
                "saslStart": 1i32,
                "mechanism": "SCRAM-SHA-256",
                "payload": Bson::Binary(bson_binary(client_first.as_bytes())),
            },
        )
        .await;
    assert_eq!(start.get_f64("ok").unwrap(), 1.0, "{start:?}");
    let server_first = String::from_utf8(payload_bytes(&start)).expect("server-first utf8");
    let (server_nonce, salt, iterations) = parse_server_first(&server_first);

    let salted = pbkdf2_sha256(password.as_bytes(), &salt, iterations);
    let client_key = hmac_sha256(&salted, b"Client Key");
    let stored_key = Sha256::digest(client_key);
    let final_without_proof = format!("c=biws,r={server_nonce}");
    let auth_message = format!("{client_first_bare},{server_first},{final_without_proof}");
    let client_signature = hmac_sha256(stored_key.as_slice(), auth_message.as_bytes());
    let mut proof = [0u8; 32];
    for i in 0..32 {
        proof[i] = client_key[i] ^ client_signature[i];
    }
    let client_final = format!("{final_without_proof},p={}", base64_encode(&proof));
    let cont = conn
        .command(
            auth_source,
            doc! {
                "saslContinue": 1i32,
                "conversationId": 1i32,
                "payload": Bson::Binary(bson_binary(client_final.as_bytes())),
            },
        )
        .await;
    assert_eq!(cont.get_f64("ok").unwrap(), 1.0, "{cont:?}");
    assert!(cont.get_bool("done").unwrap_or(false), "{cont:?}");
}

fn payload_bytes(reply: &Document) -> Vec<u8> {
    match reply.get("payload") {
        Some(Bson::Binary(b)) => b.bytes.clone(),
        Some(Bson::String(s)) => s.as_bytes().to_vec(),
        _ => Vec::new(),
    }
}

fn parse_server_first(server_first: &str) -> (String, Vec<u8>, u32) {
    let mut nonce = String::new();
    let mut salt = Vec::new();
    let mut iterations = 4096;
    for attr in server_first.split(',') {
        if let Some(v) = attr.strip_prefix("r=") {
            nonce = v.to_string();
        } else if let Some(v) = attr.strip_prefix("s=") {
            salt = base64_decode(v).expect("salt base64");
        } else if let Some(v) = attr.strip_prefix("i=") {
            iterations = v.parse().expect("iteration count");
        }
    }
    (nonce, salt, iterations)
}

fn bson_binary(bytes: &[u8]) -> bson::Binary {
    bson::Binary {
        subtype: bson::spec::BinarySubtype::Generic,
        bytes: bytes.to_vec(),
    }
}

fn pbkdf2_sha256(password: &[u8], salt: &[u8], iterations: u32) -> [u8; 32] {
    pbkdf2_hmac_array::<Sha256, 32>(password, salt, iterations)
}

fn hmac_sha256(key: &[u8], message: &[u8]) -> [u8; 32] {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC key");
    mac.update(message);
    mac.finalize().into_bytes().into()
}

fn encode_op_msg(request_id: i32, body: &Document, sequences: &[(String, Vec<Document>)]) -> Vec<u8> {
    let body_bytes = body.to_vec().expect("encode body");
    let mut payload = Vec::new();
    payload.extend_from_slice(&0u32.to_le_bytes());
    payload.push(0);
    payload.extend_from_slice(&body_bytes);
    for (identifier, docs) in sequences {
        let mut section = Vec::new();
        section.extend_from_slice(&0i32.to_le_bytes());
        section.extend_from_slice(identifier.as_bytes());
        section.push(0);
        for document in docs {
            section.extend_from_slice(&document.to_vec().expect("doc"));
        }
        let size = section.len() as i32;
        section[..4].copy_from_slice(&size.to_le_bytes());
        payload.push(1);
        payload.extend_from_slice(&section);
    }
    let len = HEADER_LEN + payload.len();
    let mut out = Vec::with_capacity(len);
    out.extend_from_slice(&(len as i32).to_le_bytes());
    out.extend_from_slice(&request_id.to_le_bytes());
    out.extend_from_slice(&0i32.to_le_bytes());
    out.extend_from_slice(&OP_MSG.to_le_bytes());
    out.extend_from_slice(&payload);
    out
}

async fn read_reply(stream: &mut TcpStream) -> Document {
    let mut header = [0u8; HEADER_LEN];
    stream.read_exact(&mut header).await.expect("header");
    let len = i32::from_le_bytes(header[0..4].try_into().unwrap()) as usize;
    let mut rest = vec![0u8; len - HEADER_LEN];
    stream.read_exact(&mut rest).await.expect("body");
    Document::from_reader(&rest[5..]).expect("reply doc")
}

pub fn update_with_write_concern(
    addr: SocketAddr,
    database: &str,
    collection: &str,
    filter: Document,
    update: Document,
    write_concern: Document,
) -> Result<Document, String> {
    runtime().block_on(async {
        let mut conn = connect(addr).await;
        authenticate(&mut conn).await;
        let body = doc! {
            "update": collection,
            "updates": [ doc! { "q": filter, "u": update, "multi": false } ],
            "writeConcern": write_concern,
        };
        Ok(conn.command(database, body).await)
    })
}

pub fn rename_collection(
    addr: SocketAddr,
    from: &str,
    to: &str,
    drop_target: bool,
) -> Result<Document, String> {
    runtime().block_on(async {
        let mut conn = connect(addr).await;
        authenticate(&mut conn).await;
        let mut body = doc! {
            "renameCollection": from,
            "to": to,
        };
        if drop_target {
            body.insert("dropTarget", true);
        }
        Ok(conn.command("admin", body).await)
    })
}

pub fn rename_collection_with_retry(
    addrs: &[SocketAddr],
    from: &str,
    to: &str,
    drop_target: bool,
    timeout: Duration,
) -> Result<Document, String> {
    let deadline = std::time::Instant::now() + timeout;
    let mut last = String::new();
    while std::time::Instant::now() < deadline {
        for addr in addrs {
            match rename_collection(*addr, from, to, drop_target) {
                Ok(reply) if reply.get_f64("ok").unwrap_or(0.0) == 1.0 => return Ok(reply),
                Ok(reply) => last = format!("{reply:?}"),
                Err(error) => last = error,
            }
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    Err(format!("rename timed out: {last}"))
}

pub fn drop_collection(
    addr: SocketAddr,
    database: &str,
    collection: &str,
) -> Result<Document, String> {
    runtime().block_on(async {
        let mut conn = connect(addr).await;
        authenticate(&mut conn).await;
        Ok(conn
            .command(database, doc! { "drop": collection })
            .await)
    })
}

pub fn create_collection(addr: SocketAddr, database: &str, collection: &str) -> Result<Document, String> {
    runtime().block_on(async {
        let mut conn = connect(addr).await;
        authenticate(&mut conn).await;
        Ok(conn
            .command(
                database,
                doc! { "create": collection },
            )
            .await)
    })
}

pub fn insert_with_write_concern(
    addr: SocketAddr,
    database: &str,
    collection: &str,
    document: Document,
    write_concern: Document,
) -> Result<Document, String> {
    runtime().block_on(async {
        let mut conn = connect(addr).await;
        authenticate(&mut conn).await;
        let mut body = doc! { "insert": collection, "writeConcern": write_concern };
        let reply = conn
            .command_with_docs(database, body, vec![document])
            .await;
        Ok(reply)
    })
}

pub fn find_by_id(
    addr: SocketAddr,
    database: &str,
    collection: &str,
    id: Bson,
    read_concern: Option<Document>,
) -> Result<Document, String> {
    runtime().block_on(async {
        let mut conn = connect(addr).await;
        authenticate(&mut conn).await;
        let mut body = doc! {
            "find": collection,
            "filter": { "_id": id },
        };
        if let Some(concern) = read_concern {
            body.insert("readConcern", concern);
        }
        let reply = conn.command(database, body).await;
        Ok(reply)
    })
}

pub fn effective_w(reply: &Document) -> Option<i32> {
    reply
        .get_document("writeConcern")
        .ok()
        .and_then(|wc| wc.get_i32("w").ok())
}

pub fn first_batch_document(reply: &Document) -> Option<Document> {
    reply
        .get_document("cursor")
        .ok()
        .and_then(|cursor| cursor.get_array("firstBatch").ok())
        .and_then(|batch| batch.first())
        .and_then(|value| value.as_document().cloned())
}

pub fn wait_find_by_id(
    addr: SocketAddr,
    database: &str,
    collection: &str,
    id: Bson,
    read_concern: Option<Document>,
    expected_field: &str,
    expected: &Bson,
    timeout: Duration,
) -> Result<(), String> {
    let deadline = std::time::Instant::now() + timeout;
  let mut last = String::new();
    loop {
        match find_by_id(addr, database, collection, id.clone(), read_concern.clone()) {
            Ok(reply) => {
                if reply.get_f64("ok").unwrap_or(0.0) != 1.0 {
                    last = format!("err {:?}", reply.get_str("errmsg"));
                } else if let Some(document) = first_batch_document(&reply) {
                    if document.get(expected_field) == Some(expected) {
                        return Ok(());
                    }
                    last = format!("doc {document:?}");
                } else {
                    last = "empty batch".into();
                }
            }
            Err(error) => last = error,
        }
        if std::time::Instant::now() > deadline {
            return Err(last);
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}