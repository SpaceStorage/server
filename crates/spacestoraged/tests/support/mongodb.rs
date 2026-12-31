//! Blocking MongoDB OP_MSG client for the 030 operational matrix.

use super::tls::{self, ClientIo};
use std::io::{Read, Write};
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

#[derive(Clone, Copy)]
pub struct MongoCreds<'a> {
    pub login: &'a str,
    pub password: &'a str,
    pub auth_source: &'a str,
}

impl MongoCreds<'static> {
    pub const LAB: Self = Self {
        login: "demo",
        password: "demo",
        auth_source: "demo",
    };
}

async fn authenticate(conn: &mut Conn, creds: MongoCreds<'_>) {
    authenticate_exchange(conn, creds)
        .await
        .unwrap_or_else(|error| panic!("mongodb authentication failed: {error}"));
}

/// Complete a SCRAM-SHA-256 conversation, returning the server refusal reply
/// instead of panicking so tests can assert failed logins.
async fn authenticate_exchange(conn: &mut Conn, creds: MongoCreds<'_>) -> Result<(), String> {
    let MongoCreds {
        login,
        password,
        auth_source,
    } = creds;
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
    if start.get_f64("ok").unwrap_or(0.0) != 1.0 {
        return Err(format!("{start:?}"));
    }
    let server_first = String::from_utf8(payload_bytes(&start))
        .map_err(|error| format!("server-first utf8: {error}: {start:?}"))?;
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
    if cont.get_f64("ok").unwrap_or(0.0) != 1.0 {
        return Err(format!("{cont:?}"));
    }
    if !cont.get_bool("done").unwrap_or(false) {
        return Err(format!("saslContinue not done: {cont:?}"));
    }
    Ok(())
}

pub fn authenticate_result(addr: SocketAddr, creds: MongoCreds<'_>) -> Result<(), String> {
    runtime().block_on(async {
        let mut conn = connect(addr).await;
        authenticate_exchange(&mut conn, creds).await
    })
}

/// Authenticate over client-to-tenant-listener TLS. The daemon terminates TLS
/// at the entrypoint; this client speaks MongoDB SCRAM inside that TLS session.
pub fn authenticate_tls_result(
    addr: SocketAddr,
    creds: MongoCreds<'_>,
    ca_pem: &str,
) -> Result<(), String> {
    let mut stream = tls::connect_tls(addr, ca_pem)?;
    authenticate_tls_exchange(&mut stream, creds)
}

/// Authenticate over TLS and keep the session open for a later command.
pub fn authenticate_tls_session(
    addr: SocketAddr,
    creds: MongoCreds<'_>,
    ca_pem: &str,
) -> Result<ClientIo, String> {
    let mut stream = tls::connect_tls(addr, ca_pem)?;
    authenticate_tls_exchange(&mut stream, creds)?;
    Ok(stream)
}

pub fn mongo_tls_ping(stream: &mut ClientIo, auth_source: &str) -> Result<Document, String> {
    mongo_tls_command(stream, 3, auth_source, doc! { "ping": 1i32 })
}

fn authenticate_tls_exchange(stream: &mut ClientIo, creds: MongoCreds<'_>) -> Result<(), String> {
    let MongoCreds {
        login,
        password,
        auth_source,
    } = creds;
    let nonce = format!("{}tls", login.len());
    let client_first_bare = format!("n={login},r={nonce}");
    let client_first = format!("n,,{client_first_bare}");
    let start = mongo_tls_command(
        stream,
        1,
        auth_source,
        doc! {
            "saslStart": 1i32,
            "mechanism": "SCRAM-SHA-256",
            "payload": Bson::Binary(bson_binary(client_first.as_bytes())),
        },
    )?;
    if start.get_f64("ok").unwrap_or(0.0) != 1.0 {
        return Err(format!("{start:?}"));
    }
    let server_first = String::from_utf8(payload_bytes(&start))
        .map_err(|error| format!("server-first utf8: {error}: {start:?}"))?;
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
    let cont = mongo_tls_command(
        stream,
        2,
        auth_source,
        doc! {
            "saslContinue": 1i32,
            "conversationId": 1i32,
            "payload": Bson::Binary(bson_binary(client_final.as_bytes())),
        },
    )?;
    if cont.get_f64("ok").unwrap_or(0.0) != 1.0 {
        return Err(format!("{cont:?}"));
    }
    if !cont.get_bool("done").unwrap_or(false) {
        return Err(format!("saslContinue not done: {cont:?}"));
    }
    Ok(())
}

fn mongo_tls_command(
    stream: &mut ClientIo,
    request_id: i32,
    database: &str,
    mut body: Document,
) -> Result<Document, String> {
    body.insert("$db", database);
    let frame = encode_op_msg(request_id, &body, &[]);
    stream
        .write_all(&frame)
        .map_err(|error| error.to_string())?;
    let mut header = [0u8; HEADER_LEN];
    stream
        .read_exact(&mut header)
        .map_err(|error| error.to_string())?;
    let len = i32::from_le_bytes(header[0..4].try_into().unwrap()) as usize;
    let mut rest = vec![0u8; len.saturating_sub(HEADER_LEN)];
    stream
        .read_exact(&mut rest)
        .map_err(|error| error.to_string())?;
    Document::from_reader(&rest[5..]).map_err(|error| error.to_string())
}

/// One authenticated MongoDB connection kept open across later commands.
pub struct MongoSession {
    runtime: Runtime,
    conn: Conn,
}

impl MongoSession {
    pub fn connect_as(addr: SocketAddr, creds: MongoCreds<'_>) -> Result<Self, String> {
        let runtime = runtime();
        let conn = runtime.block_on(async {
            let mut conn = connect(addr).await;
            authenticate_exchange(&mut conn, creds).await?;
            Ok::<_, String>(conn)
        })?;
        Ok(Self { runtime, conn })
    }

    pub fn command(&mut self, database: &str, body: Document) -> Document {
        self.runtime
            .block_on(self.conn.command(database, body))
    }

    /// Hand the authenticated socket to an idle/dribble probe after commands on this session.
    pub fn into_tcp_stream(self) -> (std::net::TcpStream, i32) {
        let request_id = self.conn.request_id;
        let stream = self
            .runtime
            .block_on(async { self.conn.stream.into_std() })
            .expect("mongodb tcp into_std");
        (stream, request_id)
    }

    pub fn try_command(&mut self, database: &str, body: Document) -> Result<Document, String> {
        self.runtime.block_on(async {
            let mut body = body;
            body.insert("$db", database);
            self.conn.request_id += 1;
            let frame = encode_op_msg(self.conn.request_id, &body, &[]);
            self.conn
                .stream
                .write_all(&frame)
                .await
                .map_err(|error| error.to_string())?;
            let mut header = [0u8; HEADER_LEN];
            self.conn
                .stream
                .read_exact(&mut header)
                .await
                .map_err(|error| error.to_string())?;
            let len = i32::from_le_bytes(header[0..4].try_into().unwrap()) as usize;
            let mut rest = vec![0u8; len.saturating_sub(HEADER_LEN)];
            self.conn
                .stream
                .read_exact(&mut rest)
                .await
                .map_err(|error| error.to_string())?;
            Document::from_reader(&rest[5..]).map_err(|error| error.to_string())
        })
    }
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

/// Build one OP_MSG frame for idle/dribble probes (`ping`, partial reads).
pub fn op_msg_frame(request_id: i32, body: Document) -> Vec<u8> {
    encode_op_msg(request_id, &body, &[])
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
    update_with_write_concern_as(
        addr,
        database,
        collection,
        filter,
        update,
        write_concern,
        MongoCreds::LAB,
    )
}

pub fn update_with_write_concern_as(
    addr: SocketAddr,
    database: &str,
    collection: &str,
    filter: Document,
    update: Document,
    write_concern: Document,
    creds: MongoCreds<'_>,
) -> Result<Document, String> {
    runtime().block_on(async {
        let mut conn = connect(addr).await;
        authenticate(&mut conn, creds).await;
        let body = doc! {
            "update": collection,
            "updates": [ doc! { "q": filter, "u": update, "multi": false } ],
            "writeConcern": write_concern,
        };
        Ok(conn.command(database, body).await)
    })
}

/// Run one authenticated MongoDB command and return the server reply document.
pub fn command_as(
    addr: SocketAddr,
    database: &str,
    body: Document,
    creds: MongoCreds<'_>,
) -> Result<Document, String> {
    runtime().block_on(async {
        let mut conn = connect(addr).await;
        authenticate(&mut conn, creds).await;
        Ok(conn.command(database, body).await)
    })
}

pub fn command(
    addr: SocketAddr,
    database: &str,
    body: Document,
) -> Result<Document, String> {
    command_as(addr, database, body, MongoCreds::LAB)
}

pub fn rename_collection(
    addr: SocketAddr,
    from: &str,
    to: &str,
    drop_target: bool,
) -> Result<Document, String> {
    rename_collection_as(addr, from, to, drop_target, MongoCreds::LAB)
}

pub fn rename_collection_as(
    addr: SocketAddr,
    from: &str,
    to: &str,
    drop_target: bool,
    creds: MongoCreds<'_>,
) -> Result<Document, String> {
    runtime().block_on(async {
        let mut conn = connect(addr).await;
        authenticate(&mut conn, creds).await;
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
    rename_collection_with_retry_as(addrs, from, to, drop_target, timeout, MongoCreds::LAB)
}

pub fn rename_collection_with_retry_as(
    addrs: &[SocketAddr],
    from: &str,
    to: &str,
    drop_target: bool,
    timeout: Duration,
    creds: MongoCreds<'_>,
) -> Result<Document, String> {
    let deadline = std::time::Instant::now() + timeout;
    let mut last = String::new();
    while std::time::Instant::now() < deadline {
        for addr in addrs {
            match rename_collection_as(*addr, from, to, drop_target, creds) {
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
        authenticate(&mut conn, MongoCreds::LAB).await;
        Ok(conn
            .command(database, doc! { "drop": collection })
            .await)
    })
}

pub fn create_collection(addr: SocketAddr, database: &str, collection: &str) -> Result<Document, String> {
    runtime().block_on(async {
        let mut conn = connect(addr).await;
        authenticate(&mut conn, MongoCreds::LAB).await;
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
    insert_with_write_concern_as(addr, database, collection, document, write_concern, MongoCreds::LAB)
}

pub fn insert_with_write_concern_as(
    addr: SocketAddr,
    database: &str,
    collection: &str,
    document: Document,
    write_concern: Document,
    creds: MongoCreds<'_>,
) -> Result<Document, String> {
    runtime().block_on(async {
        let mut conn = connect(addr).await;
        authenticate(&mut conn, creds).await;
        let body = doc! { "insert": collection, "writeConcern": write_concern };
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
    find_by_id_as(
        addr,
        database,
        collection,
        id,
        read_concern,
        MongoCreds::LAB,
    )
}

pub fn find_by_id_as(
    addr: SocketAddr,
    database: &str,
    collection: &str,
    id: Bson,
    read_concern: Option<Document>,
    creds: MongoCreds<'_>,
) -> Result<Document, String> {
    runtime().block_on(async {
        let mut conn = connect(addr).await;
        authenticate(&mut conn, creds).await;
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

pub fn find_limited(
    addr: SocketAddr,
    database: &str,
    collection: &str,
    limit: i64,
) -> Result<Document, String> {
    runtime().block_on(async {
        let mut conn = connect(addr).await;
        authenticate(&mut conn, MongoCreds::LAB).await;
        let body = doc! {
            "find": collection,
            "filter": Document::new(),
            "limit": limit,
        };
        Ok(conn.command(database, body).await)
    })
}

pub fn first_batch_len(reply: &Document) -> usize {
    reply
        .get_document("cursor")
        .ok()
        .and_then(|cursor| cursor.get_array("firstBatch").ok())
        .map(|batch| batch.len())
        .unwrap_or(0)
}

/// Seed `count` DocumentStore documents `{_id: "k0000".., value: BinData}` in
/// one authenticated connection.
pub fn seed_binary_documents(
    addr: SocketAddr,
    database: &str,
    collection: &str,
    count: usize,
    payload_len: usize,
) -> Result<(), String> {
    runtime().block_on(async {
        let mut conn = connect(addr).await;
        authenticate(&mut conn, MongoCreds::LAB).await;
        let blob = vec![b'x'; payload_len];
        for index in 0..count {
            let id = format!("k{index:04}");
            let document = doc! {
                "_id": id,
                "value": Bson::Binary(bson_binary(&blob)),
            };
            let reply = conn
                .command_with_docs(
                    database,
                    doc! { "insert": collection },
                    vec![document],
                )
                .await;
            if reply.get_f64("ok").unwrap_or(0.0) != 1.0
                || reply.get_i32("n").unwrap_or(0) != 1
            {
                return Err(format!("seed insert failed: {reply:?}"));
            }
        }
        Ok(())
    })
}

/// Run `find` then `getMore` on the same authenticated connection.
pub fn find_then_getmore(
    addr: SocketAddr,
    database: &str,
    find: Document,
    collection: &str,
    getmore_batch: i32,
) -> Result<(Document, Document), String> {
    runtime().block_on(async {
        let mut conn = connect(addr).await;
        authenticate(&mut conn, MongoCreds::LAB).await;
        let first = conn.command(database, find).await;
        let cursor_id = first
            .get_document("cursor")
            .and_then(|cursor| cursor.get_i64("id"))
            .map_err(|error| format!("find cursor id: {error}: {first:?}"))?;
        let more = conn
            .command(
                database,
                doc! {
                    "getMore": Bson::Int64(cursor_id),
                    "collection": collection,
                    "batchSize": getmore_batch,
                },
            )
            .await;
        Ok((first, more))
    })
}

/// Run `find` and walk every `getMore` on the same connection. Returns the
/// collected documents, batch sizes (firstBatch then each nextBatch) and the
/// cursor id after each response.
pub fn find_walk(
    addr: SocketAddr,
    database: &str,
    collection: &str,
    find: Document,
    get_more_batch: i32,
) -> Result<(Vec<Document>, Vec<usize>, Vec<i64>), String> {
    runtime().block_on(async {
        let mut conn = connect(addr).await;
        authenticate(&mut conn, MongoCreds::LAB).await;
        let first = conn.command(database, find).await;
        if first.get_f64("ok").unwrap_or(0.0) != 1.0 {
            return Err(format!("find failed: {first:?}"));
        }
        let cursor = first
            .get_document("cursor")
            .map_err(|error| format!("find cursor: {error}: {first:?}"))?;
        let first_batch = cursor
            .get_array("firstBatch")
            .map_err(|error| format!("firstBatch: {error}: {first:?}"))?;
        let mut rows: Vec<Document> = first_batch
            .iter()
            .filter_map(|value| value.as_document().cloned())
            .collect();
        let mut batch_sizes = vec![rows.len()];
        let mut id = cursor
            .get_i64("id")
            .map_err(|error| format!("cursor.id: {error}: {first:?}"))?;
        let mut cursor_ids = vec![id];
        let mut rounds = 0usize;
        while id != 0 {
            rounds += 1;
            if rounds > 10_000 {
                return Err("find_walk did not terminate".into());
            }
            let more = conn
                .command(
                    database,
                    doc! {
                        "getMore": Bson::Int64(id),
                        "collection": collection,
                        "batchSize": get_more_batch,
                    },
                )
                .await;
            if more.get_f64("ok").unwrap_or(0.0) != 1.0 {
                return Err(format!("getMore failed: {more:?}"));
            }
            let cursor = more
                .get_document("cursor")
                .map_err(|error| format!("getMore cursor: {error}: {more:?}"))?;
            let next = cursor
                .get_array("nextBatch")
                .map_err(|error| format!("nextBatch: {error}: {more:?}"))?;
            if next.is_empty() {
                return Err(format!("live cursor returned empty batch: {more:?}"));
            }
            let docs: Vec<Document> = next
                .iter()
                .filter_map(|value| value.as_document().cloned())
                .collect();
            batch_sizes.push(docs.len());
            rows.extend(docs);
            id = cursor
                .get_i64("id")
                .map_err(|error| format!("getMore cursor.id: {error}: {more:?}"))?;
            cursor_ids.push(id);
        }
        Ok((rows, batch_sizes, cursor_ids))
    })
}

pub fn update_fallback(
    addr: SocketAddr,
    database: &str,
    collection: &str,
    id: &str,
    payload: &[u8],
) -> Result<Document, String> {
    runtime().block_on(async {
        let mut conn = connect(addr).await;
        authenticate(&mut conn, MongoCreds::LAB).await;
        let body = doc! {
            "update": collection,
            "updates": [ doc! {
                "q": { "_id": id },
                "u": { "$set": { "value": Bson::Binary(bson_binary(payload)) } },
                "upsert": true,
            } ],
        };
        Ok(conn.command(database, body).await)
    })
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
    wait_find_by_id_as(
        addr,
        database,
        collection,
        id,
        read_concern,
        expected_field,
        expected,
        timeout,
        MongoCreds::LAB,
    )
}

pub fn wait_find_by_id_as(
    addr: SocketAddr,
    database: &str,
    collection: &str,
    id: Bson,
    read_concern: Option<Document>,
    expected_field: &str,
    expected: &Bson,
    timeout: Duration,
    creds: MongoCreds<'_>,
) -> Result<(), String> {
    let deadline = std::time::Instant::now() + timeout;
    let mut last = String::new();
    loop {
        match find_by_id_as(
            addr,
            database,
            collection,
            id.clone(),
            read_concern.clone(),
            creds,
        ) {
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