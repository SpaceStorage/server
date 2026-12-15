//! `023` T066: live loopback HTTP harness over the real search engine.
//!
//! Every `os_*` conformance module drives the shipped
//! [`ElasticsearchHandler`] over a real `TcpStream` and the real
//! [`IndexEngine`] rooted in a per-test `TempDir`. Nothing here substitutes a
//! stub for routing, framing, authentication or search: the harness only owns
//! the socket, the request bytes and the response parse.

#![cfg(feature = "opensearch")]

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use flate2::Compression;
use serde_json::Value;
use spacestorage_compat::{DialectProfile, LimitServices, Limits, SessionCounters};
use spacestorage_handler_elasticsearch::ElasticsearchHandler;
use spacestorage_search::index::{IndexEngine, SharedCatalog};
use spacestorage_search::security::SecurityModel;
use spacestorage_search::store::{ShardManifest, ShardManifestState};
use spacestorage_search::{SearchOptions, SyncMode};
use spacestorage_types::{
    ContainerCatalog, DurableCreateHook, DurablePutHook, L3Model, RowMaterialization,
    StorageModeChoice, TypeError,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::{JoinHandle, JoinSet};
use tokio_util::sync::CancellationToken;

/// The demo compatibility credential (`contracts/http-surface-increment1.md` §6).
pub const AUTH: &str = "Basic ZGVtbzpkZW1v";

/// Standard Base64, used by the security lab to build a real Basic credential.
pub fn base64_encode(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let b = [
            chunk[0],
            chunk.get(1).copied().unwrap_or(0),
            chunk.get(2).copied().unwrap_or(0),
        ];
        let n = ((b[0] as u32) << 16) | ((b[1] as u32) << 8) | b[2] as u32;
        out.push(ALPHABET[(n >> 18) as usize & 63] as char);
        out.push(ALPHABET[(n >> 12) as usize & 63] as char);
        if chunk.len() > 1 {
            out.push(ALPHABET[(n >> 6) as usize & 63] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(ALPHABET[n as usize & 63] as char);
        } else {
            out.push('=');
        }
    }
    out
}

/// The Base64 value of `login:password`, for [`OsLab::request_auth`].
pub fn basic_token(login: &str, password: &str) -> String {
    base64_encode(format!("{login}:{password}").as_bytes())
}

/// Where an [`OsLab`] keeps its files. The parent test owns a fresh temp
/// directory; the SIGKILL child (T124) and its reboot borrow the parent's root.
enum LabRoot {
    Owned(Arc<tempfile::TempDir>),
    Shared(PathBuf),
}

impl LabRoot {
    fn path(&self) -> &Path {
        match self {
            Self::Owned(dir) => dir.path(),
            Self::Shared(path) => path,
        }
    }
}

/// A live complete-product OpenSearch-dialect endpoint.
pub struct OsLab {
    root: LabRoot,
    pub data: PathBuf,
    pub catalog: Arc<RwLock<ContainerCatalog>>,
    pub engine: Arc<IndexEngine>,
    pub port: u16,
    pub cancel: CancellationToken,
    accept: JoinHandle<()>,
    limits: Option<Limits>,
    /// The boot options with `index_root` already pointed at `data`; a restart
    /// reopens with the same shard/replica defaults instead of reverting them.
    base_options: SearchOptions,
    /// The Increment-10 security model, when this lab authenticated through the
    /// shared `014` stores instead of the compatibility credential.
    security: Option<Arc<SecurityModel>>,
}

impl OsLab {
    /// Boot on an ephemeral loopback port with the built-in limits.
    pub async fn boot() -> Self {
        Self::boot_with_limits(None).await
    }

    /// Boot with explicit limits (the `429` test needs one principal slot).
    pub async fn boot_with_limits(limits: Option<Limits>) -> Self {
        let root = Arc::new(tempfile::tempdir().expect("os tempdir"));
        let data = root.path().join("data");
        std::fs::create_dir_all(&data).expect("os data dir");
        let options = options(&data);
        Self::boot_inner(LabRoot::Owned(root), data, options, limits, None).await
    }

    /// Boot with the Increment-10 security model wired (`T194`). With a model
    /// present the endpoint refuses `demo:demo` and resolves Basic/bearer/API-key
    /// credentials through the shared `014` stores.
    pub async fn boot_with_security(security: Arc<SecurityModel>) -> Self {
        let root = Arc::new(tempfile::tempdir().expect("os tempdir"));
        let data = root.path().join("data");
        std::fs::create_dir_all(&data).expect("os data dir");
        let options = options(&data);
        Self::boot_inner(LabRoot::Owned(root), data, options, None, Some(security)).await
    }

    /// Boot with a caller-supplied [`SearchOptions`] (the breaker test sets
    /// small budgets). The index root is always the per-test temp directory.
    pub async fn boot_with_options(mut options: SearchOptions) -> Self {
        let root = Arc::new(tempfile::tempdir().expect("os tempdir"));
        let data = root.path().join("data");
        std::fs::create_dir_all(&data).expect("os data dir");
        options.index_root = data.clone();
        Self::boot_inner(LabRoot::Owned(root), data, options, None, None).await
    }

    /// Boot on a caller-owned directory without owning it (T124: the SIGKILL
    /// child boots here, and its parent reboots the same directory afterwards).
    pub async fn boot_shared(root: impl Into<PathBuf>) -> Self {
        let root = root.into();
        let data = root.join("data");
        std::fs::create_dir_all(&data).expect("os data dir");
        let options = options(&data);
        Self::boot_inner(LabRoot::Shared(root), data, options, None, None).await
    }

    /// Reopen a directory a previous process left behind (T124 restart half).
    pub async fn reopen(root: Arc<tempfile::TempDir>) -> Self {
        let data = root.path().join("data");
        std::fs::create_dir_all(&data).expect("os data dir");
        let options = options(&data);
        Self::boot_inner(LabRoot::Owned(root), data, options, None, None).await
    }

    /// Boot with `number_of_shards` shards by default. The HTTP create route
    /// still refuses an explicitly declared multi-shard index; this exercises
    /// the real shard table (routing, per-shard health) the way a catalog row
    /// or a later increment would.
    pub async fn boot_with_shards(shards: u32) -> Self {
        let mut options = SearchOptions::default();
        options.number_of_shards = shards;
        Self::boot_with_options(options).await
    }

    async fn boot_inner(
        root: LabRoot,
        data: PathBuf,
        options: SearchOptions,
        limits: Option<Limits>,
        security: Option<Arc<SecurityModel>>,
    ) -> Self {
        let catalog = Arc::new(RwLock::new(ContainerCatalog::complete_product()));
        let durable = HarnessCatalog::new(&data);
        durable
            .replay(&catalog)
            .expect("replay the harness catalog");
        durable.install(&catalog);
        let engine = Arc::new(
            IndexEngine::open(
                options.clone(),
                Arc::clone(&catalog),
                "demo",
                "os-live",
                SyncMode::Fdatasync,
            )
            .await
            .expect("open search engine"),
        );
        let (port, cancel, accept) = spawn_endpoint(
            Arc::clone(&catalog),
            Arc::clone(&engine),
            limits.clone(),
            security.clone(),
        )
        .await;
        Self {
            root,
            data,
            catalog,
            engine,
            port,
            cancel,
            accept,
            limits,
            base_options: options,
            security,
        }
    }

    /// Stop, drop the engine (releasing the shard files), reopen from the same
    /// data root and serve again on a fresh ephemeral port. The catalog stays in
    /// memory, so `settings`/`mappings`/`aliases` come back from its rows.
    pub async fn restart(&mut self) {
        self.cancel.cancel();
        let _ = (&mut self.accept).await;

        // `IndexEngine::open` cannot share a shard directory with a live store;
        // replacing the Arc drops the old holder before the reopen.
        let placeholder = Arc::new(IndexEngine::new(
            options(&self.root.path().join("placeholder")),
            Arc::clone(&self.catalog),
            "demo",
            "os-live",
            SyncMode::Fdatasync,
        ));
        let old = std::mem::replace(&mut self.engine, placeholder);
        drop(old);

        let engine = Arc::new(
            IndexEngine::open(
                self.base_options.clone(),
                Arc::clone(&self.catalog),
                "demo",
                "os-live",
                SyncMode::Fdatasync,
            )
            .await
            .expect("reopen search engine"),
        );
        self.engine = Arc::clone(&engine);
        let (port, cancel, accept) = spawn_endpoint(
            Arc::clone(&self.catalog),
            engine,
            self.limits.clone(),
            self.security.clone(),
        )
        .await;
        self.port = port;
        self.cancel = cancel;
        self.accept = accept;
    }

    /// Rewrite every shard's durable manifest so the next [`Self::restart`]
    /// finds the forced state. `Red` must be written only for an index with no
    /// documents and no published generation: a later refresh would otherwise
    /// promote it back to `Active` (`ShardStore::commit_generation`).
    pub fn force_shard_state(&self, index: &str, state: ShardManifestState) {
        let handle = self.engine.index(index).expect("index exists");
        for entry in handle.shard_table() {
            self.write_manifest_state(entry, state);
        }
    }

    /// Rewrite one shard's manifest, leaving the other shards `Active`
    /// (multi-shard `red` with a single unavailable primary).
    pub fn force_shard_state_on(&self, index: &str, shard_id: u32, state: ShardManifestState) {
        let handle = self.engine.index(index).expect("index exists");
        let entry = handle
            .shard_table()
            .iter()
            .find(|entry| entry.shard_id == shard_id)
            .expect("shard exists");
        self.write_manifest_state(entry, state);
    }

    fn write_manifest_state(
        &self,
        entry: &spacestorage_search::index::ShardEntry,
        state: ShardManifestState,
    ) {
        let dir = entry.store.paths().shard_dir.clone();
        let mut manifest = ShardManifest::read(&dir).expect("read shard manifest");
        manifest.state = state;
        manifest.write(&dir).expect("write shard manifest");
    }

    /// Configure a SpaceStorage peer as `cluster.remote.<name>.seeds` and make
    /// this lab present the same join secret (`T200`).
    pub async fn add_peer_remote(&self, name: &str, port: u16, secret: &[u8]) {
        self.engine.set_federation_secret(secret.to_vec());
        let body = serde_json::json!({
            "persistent": {
                format!("cluster.remote.{name}.seeds"): [format!("tcp://127.0.0.1:{port}")],
            },
        });
        let reply = self.json("PUT", "/_cluster/settings", &body).await;
        assert_eq!(reply.status, 200, "{}", reply.text());
    }

    /// Configure a foreign `http(s)://` endpoint as a remote.
    pub async fn add_foreign_remote(&self, name: &str, url: &str) {
        let body = serde_json::json!({
            "persistent": {
                format!("cluster.remote.{name}.seeds"): [url],
            },
        });
        let reply = self.json("PUT", "/_cluster/settings", &body).await;
        assert_eq!(reply.status, 200, "{}", reply.text());
    }

    /// One request on a fresh connection (`Connection: close`).
    pub async fn request(&self, method: &str, path: &str) -> Reply {
        self.request_with(method, path, &[], &[]).await
    }

    /// One request with a JSON body.
    pub async fn json(&self, method: &str, path: &str, body: &Value) -> Reply {
        let bytes = serde_json::to_vec(body).expect("serialize request body");
        self.request_with(method, path, &[], &bytes).await
    }

    /// One NDJSON request (`_bulk`).
    pub async fn ndjson(&self, path: &str, body: &str) -> Reply {
        self.request_with(
            "POST",
            path,
            &[("Content-Type", "application/x-ndjson")],
            body.as_bytes(),
        )
        .await
    }

    /// One request with caller-supplied extra headers.
    pub async fn request_with(
        &self,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: &[u8],
    ) -> Reply {
        let mut client = self.client().await;
        client
            .write(&encode_request(method, path, headers, body))
            .await;
        client.read_reply().await
    }

    /// A persistent connection for chunked / `100-continue` / pipelining tests.
    pub async fn client(&self) -> OsClient {
        OsClient::connect(self.port).await
    }

    /// One request with an explicit `Authorization` scheme and credential
    /// (`T194`: the security lab never reuses the compatibility header).
    pub async fn request_auth(
        &self,
        method: &str,
        path: &str,
        scheme: &str,
        credential: &str,
    ) -> Reply {
        let header = format!("{scheme} {credential}");
        self.request_with(method, path, &[("Authorization", header.as_str())], &[])
            .await
    }

    /// One JSON request with an explicit credential.
    pub async fn json_auth(
        &self,
        method: &str,
        path: &str,
        scheme: &str,
        credential: &str,
        body: &Value,
    ) -> Reply {
        let header = format!("{scheme} {credential}");
        let bytes = serde_json::to_vec(body).expect("serialize request body");
        self.request_with(method, path, &[("Authorization", header.as_str())], &bytes)
            .await
    }

    /// Write raw bytes and read exactly one framed response.
    pub async fn raw(&self, bytes: &[u8]) -> Reply {
        let mut client = self.client().await;
        client.write(bytes).await;
        client.read_reply().await
    }
}

/// One `ACKED <id> <version> <seq_no> <primary_term>` line printed by a killed
/// child after it received the real loopback HTTP acknowledgement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveAck {
    pub id: String,
    pub version: u64,
    pub seq_no: u64,
    pub primary_term: u64,
}

/// A child that served the live endpoint, acked writes over loopback HTTP and
/// then died by `SIGKILL`, together with the directory it left behind.
pub struct KilledLive {
    pub root: Arc<tempfile::TempDir>,
    pub port: u16,
    pub acks: Vec<LiveAck>,
    pub stdout: String,
}

impl KilledLive {
    /// Reopen the dead child's root and serve again on a fresh port. The caller
    /// reconnects with [`OsLab::client`], i.e. over real TCP.
    pub async fn reboot(&self) -> OsLab {
        OsLab::reopen(Arc::clone(&self.root)).await
    }
}

/// Spawn `test_name` (a test in this binary) as a separate process, let it boot
/// the live endpoint and ack writes over loopback HTTP, then require that it
/// died by a real `SIGKILL` — T124: spawn, ack, `SIGKILL`, restart, reconnect.
#[cfg(unix)]
pub fn spawn_killed_live(test_name: &str, scenario: &str) -> KilledLive {
    use std::os::unix::process::ExitStatusExt;

    let root = Arc::new(tempfile::tempdir().expect("live crash root"));
    let exe = std::env::current_exe().expect("current test executable");
    let output = std::process::Command::new(exe)
        .args(["--exact", test_name, "--nocapture"])
        .env("OS_CRASH_E2E", "1")
        .env("OS_CRASH_SCENARIO", scenario)
        .env("OS_CRASH_ROOT", root.path())
        .output()
        .expect("spawn the live crash child");
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    assert_eq!(
        output.status.signal(),
        Some(9),
        "live child [{scenario}] did not die by SIGKILL: status={:?}\nstdout:\n{stdout}\nstderr:\n{stderr}",
        output.status
    );
    let port = stdout
        .lines()
        .find_map(|line| line.strip_prefix("PORT ")?.trim().parse::<u16>().ok())
        .unwrap_or_else(|| {
            panic!("live child [{scenario}] printed no PORT; stdout:\n{stdout}\nstderr:\n{stderr}")
        });
    let acks: Vec<LiveAck> = stdout.lines().filter_map(parse_live_ack).collect();
    assert!(
        !acks.is_empty(),
        "live child [{scenario}] acked nothing; stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    KilledLive {
        root,
        port,
        acks,
        stdout,
    }
}

fn parse_live_ack(line: &str) -> Option<LiveAck> {
    let rest = line.strip_prefix("ACKED ")?;
    let mut fields = rest.split_whitespace();
    let id = fields.next()?.to_string();
    let version = fields.next()?.parse().ok()?;
    let seq_no = fields.next()?.parse().ok()?;
    let primary_term = fields.next()?.parse().ok()?;
    Some(LiveAck {
        id,
        version,
        seq_no,
        primary_term,
    })
}

/// A durable catalog log for the crash harness (T124).
///
/// The shipped node persists container definitions and metadata rows through
/// `spacestorage_storage`; a lab catalog is in memory, so a `SIGKILL` would lose
/// every index row and a reopened engine would see no index at all. This fixture
/// installs the same shape of durable hooks the node installs — append + fsync
/// of each definition and metadata row, honouring only `Persistent` rows — and
/// replays them before `IndexEngine::open`. It is test infrastructure, not a
/// second metadata store: it records exactly what the engine's own catalog wrote.
struct HarnessCatalog {
    path: PathBuf,
}

impl HarnessCatalog {
    fn new(data: &Path) -> Self {
        Self {
            path: data.join("catalog").join("harness.jsonl"),
        }
    }

    /// Replay definitions and rows into a fresh in-memory catalog.
    fn replay(&self, catalog: &SharedCatalog) -> Result<(), String> {
        let text = match std::fs::read_to_string(&self.path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(format!("read {}: {error}", self.path.display())),
        };
        let mut rows: std::collections::HashMap<
            uuid::Uuid,
            std::collections::HashMap<String, Vec<u8>>,
        > = std::collections::HashMap::new();
        let mut guard = catalog.write().unwrap_or_else(|poison| poison.into_inner());
        for line in text.lines().filter(|line| !line.trim().is_empty()) {
            let value: Value = serde_json::from_str(line)
                .map_err(|error| format!("catalog line is not JSON: {error}"))?;
            match value["kind"].as_str() {
                Some("container") => {
                    let id = uuid::Uuid::parse_str(
                        value["id"].as_str().ok_or("container line has no id")?,
                    )
                    .map_err(|error| format!("container id: {error}"))?;
                    let model = value["model"]
                        .as_str()
                        .and_then(L3Model::parse)
                        .ok_or("container line has no known model")?;
                    let restored = guard.restore_container(
                        id,
                        value["namespace"].as_str().unwrap_or_default(),
                        value["name"].as_str().unwrap_or_default(),
                        model,
                        StorageModeChoice::Persistent,
                        None,
                    );
                    match restored {
                        Ok(()) | Err(TypeError::AlreadyExists) => {}
                        Err(error) => return Err(format!("restore container: {error}")),
                    }
                }
                Some("row") => {
                    let id =
                        uuid::Uuid::parse_str(value["id"].as_str().ok_or("row line has no id")?)
                            .map_err(|error| format!("row id: {error}"))?;
                    let key = String::from_utf8(
                        hex::decode(value["key"].as_str().unwrap_or_default())
                            .map_err(|error| format!("row key: {error}"))?,
                    )
                    .map_err(|error| format!("row key is not UTF-8: {error}"))?;
                    let bytes = hex::decode(value["value"].as_str().unwrap_or_default())
                        .map_err(|error| format!("row value: {error}"))?;
                    rows.entry(id).or_default().insert(key, bytes);
                }
                _ => {}
            }
        }
        for (id, map) in rows {
            guard
                .replace_rows(id, map, RowMaterialization::Hydration)
                .map_err(|error| format!("replace rows: {error}"))?;
        }
        Ok(())
    }

    /// Install the append+fsync hooks the node installs.
    fn install(&self, catalog: &SharedCatalog) {
        let create_path = self.path.clone();
        let create: DurableCreateHook = Arc::new(move |record| {
            let line = serde_json::json!({
                "kind": "container",
                "id": record.container_id.to_string(),
                "namespace": record.namespace,
                "name": record.name,
                "model": record
                    .model()
                    .map(|model| model.machine_name())
                    .unwrap_or("kv_store"),
            })
            .to_string();
            append_line(&create_path, &line)
        });
        let put_path = self.path.clone();
        let put: DurablePutHook = Arc::new(move |id, _mode, key, value| {
            let line = serde_json::json!({
                "kind": "row",
                "id": id.to_string(),
                "key": hex::encode(key.as_bytes()),
                "value": hex::encode(value),
            })
            .to_string();
            append_line(&put_path, &line)
        });
        let mut guard = catalog.write().unwrap_or_else(|poison| poison.into_inner());
        guard.set_durable_hooks(Some(put), Some(create));
    }
}

/// Append one JSONL line and fsync it off the async workers.
fn append_line(path: &Path, line: &str) -> Result<(), String> {
    let path = path.to_path_buf();
    let text = format!("{line}\n");
    spacestorage_storage::run_blocking(move || {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
        }
        use std::io::Write;
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .map_err(|error| error.to_string())?;
        file.write_all(text.as_bytes())
            .map_err(|error| error.to_string())?;
        file.sync_all().map_err(|error| error.to_string())
    })
}

fn options(data: &Path) -> SearchOptions {
    SearchOptions::rooted_at(data)
}

fn handler(
    catalog: Arc<RwLock<ContainerCatalog>>,
    engine: Arc<IndexEngine>,
    limits: Option<Limits>,
    security: Option<Arc<SecurityModel>>,
) -> Arc<ElasticsearchHandler> {
    let limit_services = match limits {
        Some(limits) => LimitServices::with_fixed(Arc::new(SessionCounters::new()), limits),
        None => LimitServices::built_in(),
    };
    let mut handler = ElasticsearchHandler::with_limits(catalog, limit_services);
    handler.profile = DialectProfile::CompleteProduct;
    handler.search = Some(engine);
    handler.security = security;
    Arc::new(handler)
}

async fn spawn_endpoint(
    catalog: Arc<RwLock<ContainerCatalog>>,
    engine: Arc<IndexEngine>,
    limits: Option<Limits>,
    security: Option<Arc<SecurityModel>>,
) -> (u16, CancellationToken, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind os endpoint");
    let port = listener.local_addr().expect("local addr").port();
    let cancel = CancellationToken::new();
    let handler = handler(catalog, engine, limits, security);
    let token = cancel.clone();
    let accept = tokio::spawn(async move {
        let mut connections = JoinSet::new();
        loop {
            tokio::select! {
                _ = token.cancelled() => break,
                accepted = listener.accept() => match accepted {
                    Ok((stream, _)) => {
                        let handler = Arc::clone(&handler);
                        let token = token.clone();
                        connections.spawn(async move {
                            handler.serve(stream, token).await;
                        });
                    }
                    Err(_) => break,
                },
                Some(_) = connections.join_next() => {}
            }
        }
        connections.shutdown().await;
    });
    (port, cancel, accept)
}

/// Serve the real internode search/transform-page protocol for one engine
/// (`T200`): a first zero-type frame carries the join secret, every later
/// `MSG_SEARCH_QUERY` frame is answered by [`spacestorage_search::federation::peer::answer`].
pub async fn spawn_peer_endpoint(
    engine: Arc<IndexEngine>,
    secret: Vec<u8>,
) -> (u16, CancellationToken, JoinHandle<()>) {
    use spacestorage_internode::{decode_frame, encode_frame, registry};

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind peer endpoint");
    let port = listener.local_addr().expect("local addr").port();
    let cancel = CancellationToken::new();
    let token = cancel.clone();
    let accept = tokio::spawn(async move {
        let mut connections = JoinSet::new();
        loop {
            tokio::select! {
                _ = token.cancelled() => break,
                accepted = listener.accept() => match accepted {
                    Ok((mut stream, _)) => {
                        let engine = Arc::clone(&engine);
                        let secret = secret.clone();
                        connections.spawn(async move {
                            let mut buf: Vec<u8> = Vec::new();
                            let mut tmp = [0u8; 4096];
                            let mut authed = false;
                            'connection: loop {
                                let n = match stream.read(&mut tmp).await {
                                    Ok(0) | Err(_) => break,
                                    Ok(n) => n,
                                };
                                buf.extend_from_slice(&tmp[..n]);
                                loop {
                                    let (frame, consumed) = match decode_frame(&buf) {
                                        Ok(frame) => frame,
                                        Err(_) => break,
                                    };
                                    buf.drain(..consumed);
                                    if !authed {
                                        if frame.payload != secret {
                                            break 'connection;
                                        }
                                        authed = true;
                                        let _ = stream
                                            .write_all(&encode_frame(
                                                registry::MSG_ACK,
                                                br#"{"ok":true}"#,
                                            ))
                                            .await;
                                        continue;
                                    }
                                    let answer = if frame.msg_type == registry::MSG_SEARCH_QUERY {
                                        spacestorage_search::federation::peer::answer(
                                            &engine,
                                            &frame.payload,
                                        )
                                        .await
                                    } else {
                                        br#"{"ok":false,"error":"[peer_unavailable] unsupported frame"}"#.to_vec()
                                    };
                                    let _ = stream
                                        .write_all(&encode_frame(registry::MSG_ACK, &answer))
                                        .await;
                                }
                            }
                        });
                    }
                    Err(_) => break,
                },
                Some(_) = connections.join_next() => {}
            }
        }
        connections.shutdown().await;
    });
    (port, cancel, accept)
}

/// Build one HTTP/1.1 request. `Connection: close` is the default; content type
/// and length are added unless the caller supplied them.
pub fn encode_request(method: &str, path: &str, headers: &[(&str, &str)], body: &[u8]) -> Vec<u8> {
    let has = |name: &str| {
        headers
            .iter()
            .any(|(key, _)| key.eq_ignore_ascii_case(name))
    };
    let mut head = format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\n");
    if !has("authorization") {
        head.push_str(&format!("Authorization: {AUTH}\r\n"));
    }
    if !has("connection") {
        head.push_str("Connection: close\r\n");
    }
    if !body.is_empty() && !has("content-type") {
        head.push_str("Content-Type: application/json\r\n");
    }
    if !has("content-length") && !has("transfer-encoding") {
        head.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    for (name, value) in headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str("\r\n");
    let mut bytes = head.into_bytes();
    bytes.extend_from_slice(body);
    bytes
}

/// A parsed response head.
#[derive(Debug, Clone)]
pub struct Head {
    pub status: u16,
    pub reason: String,
    pub headers: Vec<(String, String)>,
}

impl Head {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

/// One complete response, body still in wire framing (gzip stays gzip).
#[derive(Debug, Clone)]
pub struct Reply {
    pub status: u16,
    pub reason: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Reply {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    /// True when the response advertised `Content-Encoding: gzip`.
    pub fn is_gzip(&self) -> bool {
        self.header("content-encoding")
            .is_some_and(|value| value.eq_ignore_ascii_case("gzip"))
    }

    /// The body after undoing `Content-Encoding: gzip`.
    pub fn decoded(&self) -> Vec<u8> {
        if !self.is_gzip() {
            return self.body.clone();
        }
        let mut out = Vec::new();
        flate2::read::GzDecoder::new(self.body.as_slice())
            .read_to_end(&mut out)
            .expect("gzip response decodes");
        out
    }

    pub fn json(&self) -> Value {
        let body = self.decoded();
        serde_json::from_slice(&body).unwrap_or_else(|error| {
            panic!(
                "response body is not JSON ({error}): {}",
                String::from_utf8_lossy(&body)
            )
        })
    }

    pub fn text(&self) -> String {
        String::from_utf8(self.decoded()).expect("response body is UTF-8")
    }

    /// `error.type` of a refusal envelope.
    pub fn error_type(&self) -> String {
        self.json()["error"]["type"]
            .as_str()
            .unwrap_or_default()
            .to_string()
    }

    /// `error.reason` of a refusal envelope.
    pub fn error_reason(&self) -> String {
        self.json()["error"]["reason"]
            .as_str()
            .unwrap_or_default()
            .to_string()
    }
}

/// A raw client that keeps its read buffer, so pipelined responses and the
/// interim `100 Continue` are parsed from the same stream in order.
pub struct OsClient {
    stream: TcpStream,
    buf: Vec<u8>,
}

impl OsClient {
    pub async fn connect(port: u16) -> Self {
        let stream = TcpStream::connect(("127.0.0.1", port))
            .await
            .expect("connect os endpoint");
        Self {
            stream,
            buf: Vec::new(),
        }
    }

    pub async fn write(&mut self, bytes: &[u8]) {
        self.stream.write_all(bytes).await.expect("write request");
        self.stream.flush().await.expect("flush request");
    }

    /// Read one response head, leaving any following bytes buffered.
    pub async fn read_head(&mut self) -> Head {
        loop {
            if let Some(index) = header_end(&self.buf) {
                let head: Vec<u8> = self.buf.drain(..index + 4).collect();
                return parse_head(&head);
            }
            let mut chunk = [0u8; 16 * 1024];
            let read = self.stream.read(&mut chunk).await.expect("read response");
            assert!(read > 0, "connection closed before a response head");
            self.buf.extend_from_slice(&chunk[..read]);
        }
    }

    /// Read the body framed by `Content-Length` (the server always frames one).
    pub async fn read_body(&mut self, head: &Head) -> Vec<u8> {
        let length: usize = head
            .header("content-length")
            .and_then(|value| value.parse().ok())
            .unwrap_or(0);
        while self.buf.len() < length {
            let mut chunk = [0u8; 16 * 1024];
            let read = self
                .stream
                .read(&mut chunk)
                .await
                .expect("read response body");
            assert!(read > 0, "connection closed inside a response body");
            self.buf.extend_from_slice(&chunk[..read]);
        }
        self.buf.drain(..length).collect()
    }

    pub async fn read_reply(&mut self) -> Reply {
        let head = self.read_head().await;
        let body = self.read_body(&head).await;
        Reply {
            status: head.status,
            reason: head.reason,
            headers: head.headers,
            body,
        }
    }

    /// Read until the peer closes; used for `HEAD` (no body) and `Connection:
    /// close` framing checks.
    pub async fn drain_to_eof(&mut self) -> Vec<u8> {
        let mut rest = std::mem::take(&mut self.buf);
        let mut chunk = [0u8; 4096];
        loop {
            match self.stream.read(&mut chunk).await {
                Ok(0) => return rest,
                Ok(read) => rest.extend_from_slice(&chunk[..read]),
                Err(_) => return rest,
            }
        }
    }
}

/// A `gzip` request body (`Content-Encoding: gzip`).
pub fn gzip(body: &[u8]) -> Vec<u8> {
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(body).expect("gzip request");
    encoder.finish().expect("gzip finish")
}

/// Wrap a body in HTTP/1.1 chunked framing.
pub fn chunked(body: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    for chunk in body.chunks(7) {
        out.extend_from_slice(format!("{:x}\r\n", chunk.len()).as_bytes());
        out.extend_from_slice(chunk);
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(b"0\r\n\r\n");
    out
}

fn header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|window| window == b"\r\n\r\n")
}

fn parse_head(bytes: &[u8]) -> Head {
    let text = String::from_utf8(bytes.to_vec()).expect("response head is UTF-8");
    let mut lines = text.split("\r\n");
    let status_line = lines.next().expect("status line");
    let mut parts = status_line.splitn(3, ' ');
    let _version = parts.next().expect("HTTP version");
    let status: u16 = parts
        .next()
        .expect("status code")
        .parse()
        .expect("numeric status");
    let reason = parts.next().unwrap_or_default().to_string();
    let mut headers = Vec::new();
    for line in lines {
        if line.is_empty() {
            continue;
        }
        if let Some((name, value)) = line.split_once(':') {
            headers.push((name.trim().to_ascii_lowercase(), value.trim().to_string()));
        }
    }
    Head {
        status,
        reason,
        headers,
    }
}

// ---------------------------------------------------------------------------
// `023` T163: data-stream / lifecycle fixtures and restart-and-resume
// ---------------------------------------------------------------------------

/// The composable index template a data-stream lifecycle test creates first.
///
/// `data_stream: {}` is what makes the template eligible for
/// `PUT /_data_stream/{name}`; the settings keep the fixture single-shard.
pub fn lifecycle_data_stream_template(index_patterns: &[&str]) -> Value {
    serde_json::json!({
        "index_patterns": index_patterns,
        "data_stream": {},
        "priority": 200,
        "template": {
            "settings": { "number_of_replicas": 0 },
            "mappings": {
                "properties": {
                    "@timestamp": { "type": "date" },
                    "message": { "type": "text" }
                }
            }
        }
    })
}

/// Restart the lab and run one lifecycle tick as its elected leader.
///
/// The tick identity is the lab's own `node_id` (`os-live`); a caller that wants
/// a non-leader pass calls [`OsLab::engine`]'s `run_lifecycle_tick(None)`.
pub async fn restart_and_resume_lifecycle(
    lab: &mut OsLab,
) -> spacestorage_search::lifecycle::executor::LifecycleTickReport {
    lab.restart().await;
    lab.engine
        .run_lifecycle_tick(Some("os-live"))
        .await
        .expect("lifecycle tick after restart")
}

// ---------------------------------------------------------------------------
// `023` T150: TSDS fixture and the DSL-vs-native ground-truth evaluator
// ---------------------------------------------------------------------------

/// One document of the time-series fixture.
#[derive(Debug, Clone, PartialEq)]
pub struct TsdsSample {
    pub host: &'static str,
    pub region: &'static str,
    pub ts_ms: i64,
    pub latency: f64,
    pub requests: f64,
}

/// The fixture base timestamp (`2024-01-01T00:00:00Z`).
pub const TSDS_BASE_MS: i64 = 1_704_067_200_000;

/// Eight documents across three series and four one-minute windows.
pub fn tsds_samples() -> Vec<TsdsSample> {
    vec![
        TsdsSample {
            host: "a",
            region: "eu",
            ts_ms: TSDS_BASE_MS,
            latency: 10.0,
            requests: 1.0,
        },
        TsdsSample {
            host: "b",
            region: "eu",
            ts_ms: TSDS_BASE_MS + 500,
            latency: 40.0,
            requests: 2.0,
        },
        TsdsSample {
            host: "a",
            region: "eu",
            ts_ms: TSDS_BASE_MS + 1_500,
            latency: 20.0,
            requests: 3.0,
        },
        TsdsSample {
            host: "b",
            region: "eu",
            ts_ms: TSDS_BASE_MS + 61_000,
            latency: 50.0,
            requests: 4.0,
        },
        TsdsSample {
            host: "a",
            region: "eu",
            ts_ms: TSDS_BASE_MS + 61_500,
            latency: 30.0,
            requests: 5.0,
        },
        TsdsSample {
            host: "c",
            region: "us",
            ts_ms: TSDS_BASE_MS + 121_000,
            latency: 60.0,
            requests: 6.0,
        },
        TsdsSample {
            host: "c",
            region: "us",
            ts_ms: TSDS_BASE_MS + 121_500,
            latency: 70.0,
            requests: 7.0,
        },
        TsdsSample {
            host: "a",
            region: "eu",
            ts_ms: TSDS_BASE_MS + 181_000,
            latency: 80.0,
            requests: 8.0,
        },
    ]
}

/// The fixture documents keyed by their deterministic id.
pub fn tsds_documents() -> Vec<(String, Value)> {
    tsds_samples()
        .into_iter()
        .enumerate()
        .map(|(index, sample)| {
            (
                format!("doc-{index}"),
                serde_json::json!({
                    "@timestamp": spacestorage_search::aggs::date_histogram::format_epoch_millis(sample.ts_ms),
                    "host": sample.host,
                    "region": sample.region,
                    "latency": sample.latency,
                    "requests": sample.requests as i64,
                }),
            )
        })
        .collect()
}

/// A valid TSDS create body with `date_nanos` timestamps, two dimensions and
/// two metrics, bounded to one UTC day so the backing-index name is pinned.
pub fn tsds_create_body() -> Value {
    serde_json::json!({
        "settings": {
            "number_of_replicas": 0,
            "index": {
                "mode": "time_series",
                "routing_path": ["host", "region"],
                "time_series": {
                    "start_time": "2024-01-01T00:00:00Z",
                    "end_time": "2024-01-02T00:00:00Z",
                },
            },
        },
        "mappings": {
            "properties": {
                "@timestamp": { "type": "date_nanos" },
                "host": { "type": "keyword", "time_series_dimension": true },
                "region": { "type": "keyword", "time_series_dimension": true },
                "latency": { "type": "double", "time_series_metric": "gauge" },
                "requests": { "type": "long", "time_series_metric": "counter" },
            }
        },
    })
}

/// The ground truth of one metric over the fixture: a direct per-window
/// reduction over the fixture samples, independent of both the DSL and the
/// native engine.
pub fn tsds_expected_windows(
    metric: &str,
    interval_ms: i64,
    kind: spacestorage_query::AggFn,
    host: Option<&str>,
) -> std::collections::BTreeMap<i64, f64> {
    use spacestorage_query::AggFn;
    let mut out: std::collections::BTreeMap<i64, f64> = std::collections::BTreeMap::new();
    for sample in tsds_samples() {
        if host.is_some_and(|host| host != sample.host) {
            continue;
        }
        let value = match metric {
            "latency" => sample.latency,
            "requests" => sample.requests,
            other => panic!("unknown fixture metric [{other}]"),
        };
        let window = sample.ts_ms.div_euclid(interval_ms) * interval_ms;
        match kind {
            AggFn::Count => *out.entry(window).or_insert(0.0) += 1.0,
            AggFn::Sum => *out.entry(window).or_insert(0.0) += value,
            AggFn::Min => {
                out.entry(window)
                    .and_modify(|slot| *slot = slot.min(value))
                    .or_insert(value);
            }
            AggFn::Max => {
                out.entry(window)
                    .and_modify(|slot| *slot = slot.max(value))
                    .or_insert(value);
            }
            other => panic!("fixture ground truth does not serve {other:?}"),
        }
    }
    out
}

/// The same windows evaluated by the real `021` engine, through its public
/// `aggregate_window` kernel. This is the native half of the equality check.
pub async fn tsds_native_windows(
    metric: &str,
    interval_ms: i64,
    kind: spacestorage_query::AggFn,
) -> std::collections::BTreeMap<i64, f64> {
    use spacestorage_timeseries::{
        AggregateArgs, AppendArgs, AppendSeries, EngineConfig, FixedClock, Labels, Sample,
        Selector, TimeSeriesEngine,
    };
    use spacestorage_types::{ContainerSchema, Field, ValueDomain};
    use std::sync::Arc;

    let mut groups: std::collections::BTreeMap<(String, String), Vec<Sample>> =
        std::collections::BTreeMap::new();
    for sample in tsds_samples() {
        let value = match metric {
            "latency" => sample.latency,
            "requests" => sample.requests,
            other => panic!("unknown fixture metric [{other}]"),
        };
        groups
            .entry((sample.host.to_string(), sample.region.to_string()))
            .or_default()
            .push(Sample::float(sample.ts_ms, value));
    }
    let series: Vec<AppendSeries> = groups
        .into_iter()
        .map(|((host, region), samples)| {
            AppendSeries::new(
                Labels::new([
                    ("__name__".to_string(), metric.to_string()),
                    ("host".to_string(), host),
                    ("region".to_string(), region),
                ])
                .expect("fixture labels"),
                samples,
            )
            .expect("fixture series")
        })
        .collect();
    let schema = ContainerSchema {
        fields: vec![
            Field {
                name: "@timestamp".into(),
                domain: ValueDomain::Timestamp,
                nullable: false,
            },
            Field {
                name: "host".into(),
                domain: ValueDomain::Utf8,
                nullable: false,
            },
            Field {
                name: "region".into(),
                domain: ValueDomain::Utf8,
                nullable: false,
            },
            Field {
                name: metric.into(),
                domain: ValueDomain::Float64,
                nullable: false,
            },
        ],
    };
    let config = EngineConfig::new("os-tsds", format!("native.{metric}"), schema);
    let engine =
        TimeSeriesEngine::open_memory(config, Arc::new(FixedClock::new(TSDS_BASE_MS + 86_400_000)))
            .await
            .expect("open native fixture engine");
    engine
        .append(AppendArgs::new(series))
        .await
        .expect("append native fixture");
    let matcher = format!("__name__={metric}");
    let selector = Selector::parse([matcher.as_str()], 0, TSDS_BASE_MS + 86_400_000)
        .expect("fixture selector");
    let fold_kind = kind.clone();
    let args = AggregateArgs::new(selector, interval_ms, kind).expect("fixture aggregate args");
    let result = engine
        .aggregate_window(&args)
        .expect("native aggregate_window");
    let mut out: std::collections::BTreeMap<i64, f64> = std::collections::BTreeMap::new();
    for series in result.series {
        for sample in series.samples {
            let value = sample.as_f64().expect("scalar native sample");
            if matches!(
                fold_kind,
                spacestorage_query::AggFn::Count | spacestorage_query::AggFn::Sum
            ) {
                *out.entry(sample.ts).or_insert(0.0) += value;
            } else if matches!(fold_kind, spacestorage_query::AggFn::Min) {
                out.entry(sample.ts)
                    .and_modify(|slot| *slot = slot.min(value))
                    .or_insert(value);
            } else if matches!(fold_kind, spacestorage_query::AggFn::Max) {
                out.entry(sample.ts)
                    .and_modify(|slot| *slot = slot.max(value))
                    .or_insert(value);
            }
        }
    }
    out
}
