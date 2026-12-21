//! Shared live harness for the `mongodb_*` conformance binaries (`026` T005).
//!
//! Boots the **real** `MongoDbHandler` on an ephemeral loopback port over one
//! shared `ContainerCatalog`, with a SCRAM-SHA-256 principal bound to concrete
//! namespaces. Request helpers encode OP_MSG (kind-0 body + kind-1 sequences)
//! and the client side of the SCRAM conversation, so each test drives the wire,
//! not handler internals.
#![allow(dead_code)] // one shared harness for thirteen binaries; each uses a subset

use std::sync::{Arc, RwLock};

use sha2::{Digest, Sha256};
use spacestorage_handler_mongodb::auth::{base64_decode, base64_encode};
use spacestorage_handler_mongodb::bson::{Bson, Document, doc};
use spacestorage_handler_mongodb::{HEADER_LEN, MongoDbAuth, MongoDbHandler, OP_MSG};
use spacestorage_types::ContainerCatalog;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_util::sync::CancellationToken;

use hmac::{Hmac, Mac};

/// A live MongoDB entrypoint backed by one shared catalog.
pub struct MongoLab {
    pub port: u16,
    pub cancel: CancellationToken,
    pub catalog: Arc<RwLock<ContainerCatalog>>,
    pub auth: Arc<MongoDbAuth>,
}

impl MongoLab {
    /// Boot a listener with the demo credential `demo`/`demo` bound to `demo`
    /// and the `admin` database (authentication source).
    pub async fn start() -> Self {
        Self::start_with_auth(MongoDbAuth::bootstrap("demo", "demo", &["demo", "admin"])).await
    }

    /// Boot with a caller-provided credential store (e.g. no binding at all).
    pub async fn start_with_auth(auth: MongoDbAuth) -> Self {
        Self::start_with(auth, spacestorage_compat::LimitServices::built_in()).await
    }

    /// Boot with explicit limits so `hello` can be asserted against live values
    /// (`max_value` ≠ `max_query_text`).
    pub async fn start_with(auth: MongoDbAuth, limits: spacestorage_compat::LimitServices) -> Self {
        Self::start_with_timeout(auth, limits, std::time::Duration::from_secs(30)).await
    }

    /// Boot with an explicit server default command deadline (`026` T053).
    pub async fn start_with_timeout(
        auth: MongoDbAuth,
        limits: spacestorage_compat::LimitServices,
        default_timeout: std::time::Duration,
    ) -> Self {
        Self::start_with_catalog(
            auth,
            limits,
            default_timeout,
            Arc::new(RwLock::new(ContainerCatalog::complete_product())),
        )
        .await
    }

    /// Boot against a caller-provided catalog so two principals (two labs, two
    /// ports) share one set of containers (`026` T076).
    pub async fn start_with_catalog(
        auth: MongoDbAuth,
        limits: spacestorage_compat::LimitServices,
        default_timeout: std::time::Duration,
        catalog: Arc<RwLock<ContainerCatalog>>,
    ) -> Self {
        let commit = super::mongodb_lab_commit::MongoLabCommit::new(Arc::clone(&catalog));
        let handler = Arc::new(
            MongoDbHandler::with_limits(Arc::clone(&catalog), Arc::new(auth), limits)
                .with_default_timeout(default_timeout)
                .with_commit(commit),
        );
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("mongodb lab bind");
        let port = listener.local_addr().expect("lab addr").port();
        let cancel = CancellationToken::new();
        let h = Arc::clone(&handler);
        let c = cancel.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = c.cancelled() => break,
                    accepted = listener.accept() => {
                        let Ok((stream, _)) = accepted else { break };
                        let h = Arc::clone(&h);
                        let c = c.clone();
                        tokio::spawn(async move { h.serve(stream, c).await });
                    }
                }
            }
        });
        Self {
            port,
            cancel,
            catalog,
            auth: handler.auth.clone(),
        }
    }

    pub async fn connect(&self) -> MongoConn {
        let stream = TcpStream::connect(("127.0.0.1", self.port))
            .await
            .expect("mongodb lab connect");
        MongoConn {
            stream,
            request_id: 0,
        }
    }

    /// A raw TCP connection for framing/mismatch tests.
    pub async fn raw(&self) -> TcpStream {
        TcpStream::connect(("127.0.0.1", self.port))
            .await
            .expect("mongodb lab raw connect")
    }

    /// Run one MongoDB TTL sweep now (`026` T061/T069). The production node
    /// runs the same function every 30 s; the lab exposes it so a case can
    /// observe physical deletion and entry removal without waiting for a tick.
    pub fn sweep_ttl(&self) -> usize {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_millis() as i64)
            .unwrap_or(0);
        let mut catalog = self.catalog.write().unwrap_or_else(|e| e.into_inner());
        spacestorage_query::document_scan::sweep_expired(&mut catalog, now)
    }

    pub fn shutdown(&self) {
        self.cancel.cancel();
    }
}

impl Drop for MongoLab {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

/// A client connection with monotonically increasing request ids.
pub struct MongoConn {
    pub stream: TcpStream,
    request_id: i32,
}

impl MongoConn {
    /// Send one command on `db` and return the reply body.
    pub async fn command(&mut self, db: &str, mut body: Document) -> Document {
        body.insert("$db", db);
        self.send(body, Vec::new()).await
    }

    /// Send one command exactly as given (no `$db` injection).
    pub async fn command_raw(&mut self, body: Document) -> Document {
        self.send(body, Vec::new()).await
    }

    /// Send a command with kind-1 document sequences.
    pub async fn command_with_sequences(
        &mut self,
        db: &str,
        mut body: Document,
        sequences: Vec<(String, Vec<Document>)>,
    ) -> Document {
        body.insert("$db", db);
        self.send(body, sequences).await
    }

    pub async fn send(
        &mut self,
        body: Document,
        sequences: Vec<(String, Vec<Document>)>,
    ) -> Document {
        self.request_id += 1;
        let frame = encode_op_msg(self.request_id, &body, &sequences);
        self.stream.write_all(&frame).await.expect("mongodb write");
        read_reply(&mut self.stream).await
    }

    /// Everything a driver needs to authenticate: `saslStart` / `saslContinue`
    /// with SCRAM-SHA-256 against `auth_source`.
    pub async fn authenticate(&mut self, login: &str, password: &str, auth_source: &str) {
        let nonce = format!("{}{}", login.len(), self.request_id);
        let client_first_bare = format!("n={login},r={nonce}");
        let client_first = format!("n,,{client_first_bare}");
        let start = self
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
        let server_first = String::from_utf8(payload_of(&start)).expect("server-first utf8");
        let (server_nonce, salt, iterations) = parse_server_first(&server_first);

        let salted = pbkdf2_sha256(password.as_bytes(), &salt, iterations);
        let client_key = hmac_sha256(&salted, b"Client Key");
        let stored_key = Sha256::digest(client_key);
        let server_key = hmac_sha256(&salted, b"Server Key");
        let final_without_proof = format!("c=biws,r={server_nonce}");
        let auth_message = format!("{client_first_bare},{server_first},{final_without_proof}");
        let client_signature = hmac_sha256(&stored_key, auth_message.as_bytes());
        let mut proof = [0u8; 32];
        for i in 0..32 {
            proof[i] = client_key[i] ^ client_signature[i];
        }
        let final_msg = format!("{final_without_proof},p={}", base64_encode(&proof));
        let done = self
            .command(
                auth_source,
                doc! {
                    "saslContinue": 1i32,
                    "conversationId": 1i32,
                    "payload": Bson::Binary(bson_binary(final_msg.as_bytes())),
                },
            )
            .await;
        assert_eq!(done.get_f64("ok").unwrap(), 1.0, "{done:?}");
        assert!(done.get_bool("done").unwrap_or(false), "{done:?}");

        // RFC 5802 server-final-message: `v=<base64 Hmac(ServerKey, AuthMessage)>`.
        // A bare signature would still look like `ok: 1` here and only fail in
        // a real client, so the lab verifies the attribute itself (T105).
        let server_final = String::from_utf8(payload_of(&done)).expect("server-final utf8");
        let signature = server_final
            .strip_prefix("v=")
            .unwrap_or_else(|| panic!("server-final is not `v=...`: {server_final}"));
        let expected = hmac_sha256(&server_key, auth_message.as_bytes());
        assert_eq!(
            signature,
            base64_encode(&expected),
            "server signature does not match ServerKey: {server_final}"
        );
    }

    /// Insert one document through the wire and return the reply.
    pub async fn insert_one(&mut self, db: &str, collection: &str, document: Document) -> Document {
        self.command_with_sequences(
            db,
            doc! { "insert": collection },
            vec![("documents".to_string(), vec![document])],
        )
        .await
    }

    /// `find` with an empty filter.
    pub async fn find_all(&mut self, db: &str, collection: &str) -> Document {
        self.command(
            db,
            doc! { "find": collection, "filter": Bson::Document(Document::new()) },
        )
        .await
    }
}

fn bson_binary(bytes: &[u8]) -> spacestorage_handler_mongodb::bson::Binary {
    spacestorage_handler_mongodb::bson::Binary {
        subtype: spacestorage_handler_mongodb::bson::spec::BinarySubtype::Generic,
        bytes: bytes.to_vec(),
    }
}

fn payload_of(reply: &Document) -> Vec<u8> {
    match reply.get("payload") {
        Some(Bson::Binary(b)) => b.bytes.clone(),
        Some(Bson::String(s)) => s.as_bytes().to_vec(),
        _ => Vec::new(),
    }
}

/// `r=<nonce>,s=<salt>,i=<iterations>`.
pub fn parse_server_first(server_first: &str) -> (String, Vec<u8>, u32) {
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

pub fn pbkdf2_sha256(password: &[u8], salt: &[u8], iterations: u32) -> [u8; 32] {
    let mut out = [0u8; 32];
    pbkdf2::pbkdf2_hmac::<Sha256>(password, salt, iterations, &mut out);
    out
}

pub fn hmac_sha256(key: &[u8], message: &[u8]) -> [u8; 32] {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC accepts any key length");
    mac.update(message);
    mac.finalize().into_bytes().into()
}

/// Encode one OP_MSG request: header, flags 0, kind-0 body, kind-1 sequences.
pub fn encode_op_msg(
    request_id: i32,
    body: &Document,
    sequences: &[(String, Vec<Document>)],
) -> Vec<u8> {
    let body_bytes = body.to_vec().expect("body encodes");
    let mut payload = Vec::new();
    payload.extend_from_slice(&0u32.to_le_bytes());
    payload.push(0);
    payload.extend_from_slice(&body_bytes);
    for (identifier, docs) in sequences {
        let mut section = Vec::new();
        section.extend_from_slice(&0i32.to_le_bytes()); // size placeholder
        section.extend_from_slice(identifier.as_bytes());
        section.push(0);
        for d in docs {
            section.extend_from_slice(&d.to_vec().expect("sequence document encodes"));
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

/// Read one OP_MSG reply body.
pub async fn read_reply(stream: &mut TcpStream) -> Document {
    let mut header = [0u8; HEADER_LEN];
    stream
        .read_exact(&mut header)
        .await
        .expect("mongodb reply header");
    let len = i32::from_le_bytes([header[0], header[1], header[2], header[3]]) as usize;
    let mut rest = vec![0u8; len - HEADER_LEN];
    stream
        .read_exact(&mut rest)
        .await
        .expect("mongodb reply body");
    // flags (4) + kind byte (1), then the document.
    Document::from_reader(&rest[5..]).expect("reply decodes")
}

/// Read one reply within `limit`, or fail the test.
pub async fn read_reply_within(stream: &mut TcpStream, limit: std::time::Duration) -> Document {
    tokio::time::timeout(limit, read_reply(stream))
        .await
        .expect("reply arrived within the deadline")
}
