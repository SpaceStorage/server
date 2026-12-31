//! Command dispatch for the first-binary Redis K/V MUST list and (from `017`)
//! the complete-product command surface. Submodules are created by `017` T002;
//! behavior lands per user story.

pub mod bitmap;
pub mod hash;
pub mod hll;
pub mod list;
pub mod pubsub;
pub mod server;
pub mod set;
pub mod ss;
pub mod strings;
pub mod stream;
pub mod txn;
pub mod zset;

use std::collections::HashMap;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use spacestorage_commit::{
    CommitError, CommitRequest, CommitService, ExpectedVersion, KeyLeaseTerm, Mutation,
};
use spacestorage_compat::{
    ClassifyOutcome, DialectProfile, LimitServices, PrincipalHold, ProtocolId, classify_outcome,
};
use spacestorage_query::capability::SharedVectorCapability;
use spacestorage_query::{
    CancelToken, LogicalRequest, PlannerEngine, QueryEngine, QueryOptions, QueryResult,
};
use spacestorage_types::{ContainerCatalog, ContainerId, L3Model, TypeError};

use crate::{lower, render};
use crate::block::BlockRegistry;
use crate::pubsub::PubSubBus;
use crate::session::{ConnectionId, Subscription};

pub const MUST_COMMANDS: &[&str] = &[
    "AUTH", "PING", "GET", "SET", "DEL", "EXISTS", "SCAN", "SELECT", "TTL", "EXPIRE", "PTTL",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RedisReply {
    Ok,
    Pong,
    /// RESP2 simple string (`+...`), used by the `+QUEUED` receipt.
    Simple(String),
    Bulk(Option<Vec<u8>>),
    Integer(i64),
    Array(Vec<RedisReply>),
    /// Several independent frames written back-to-back: subscribe/unsubscribe
    /// confirmations and the subscribe-mode `PING` array.
    Frames(Vec<RedisReply>),
    /// RESP2 null array (`*-1`); used by `EXEC` when `WATCH` aborts.
    NullArray,
    Error(String),
}

#[derive(Debug, Default)]
pub struct TtlMap {
    /// (container_id, key) → absolute expiry
    expires: HashMap<(ContainerId, String), Instant>,
}

impl TtlMap {
    pub fn set(&mut self, id: ContainerId, key: &str, ttl: Duration) {
        self.expires
            .insert((id, key.to_string()), Instant::now() + ttl);
    }

    pub fn clear(&mut self, id: ContainerId, key: &str) {
        self.expires.remove(&(id, key.to_string()));
    }

    pub fn ttl_secs(&self, id: ContainerId, key: &str) -> i64 {
        match self.expires.get(&(id, key.to_string())) {
            Some(deadline) => {
                let now = Instant::now();
                if *deadline <= now {
                    -2
                } else {
                    deadline.duration_since(now).as_secs() as i64
                }
            }
            None => -1, // key exists or not decided by caller
        }
    }

    pub fn pttl_ms(&self, id: ContainerId, key: &str) -> i64 {
        match self.expires.get(&(id, key.to_string())) {
            Some(deadline) => {
                let now = Instant::now();
                if *deadline <= now {
                    -2
                } else {
                    deadline.duration_since(now).as_millis() as i64
                }
            }
            None => -1,
        }
    }

    pub fn expired(&mut self, id: ContainerId, key: &str) -> bool {
        if let Some(deadline) = self.expires.get(&(id, key.to_string())) {
            if *deadline <= Instant::now() {
                self.expires.remove(&(id, key.to_string()));
                return true;
            }
        }
        false
    }
}

pub struct SessionState {
    pub catalog: Arc<RwLock<ContainerCatalog>>,
    pub ttls: Arc<RwLock<TtlMap>>,
    pub authenticated: bool,
    pub namespace: String,
    pub container: String,
    pub password_ok: bool,
    /// Expected password for AUTH (demo default).
    pub expected_secret: String,
    pub expected_user: String,
    /// Effective configured limits + principal connection counters (FR-011).
    pub limit_services: LimitServices,
    /// Held while this connection is authenticated for a principal.
    pub principal_hold: Option<PrincipalHold>,
    pub tenancy: Option<Arc<spacestorage_tenancy::Tenancy>>,
    pub connection_quota: Option<spacestorage_tenancy::ConnectionQuotaHold>,
    pub principal: Option<String>,
    /// Principal id captured at AUTH (`014` FR-016). Rechecks key on this id.
    pub principal_id: Option<uuid::Uuid>,
    /// Credential generation captured at AUTH. A password change bumps it.
    pub credential_generation: Option<u64>,
    /// Active dialect profile (`017` T012). The complete-product table is
    /// consulted only when this is `CompleteProduct`.
    pub profile: DialectProfile,
    /// Shared blocking wake registry (`017` T027); every write wakes parked
    /// connections so a blocking command re-checks its keys.
    pub block_registry: Arc<BlockRegistry>,
    /// Per-stream-key total-order leadership lease (`017` T038). Shared across
    /// connections; the node (`006`) grants it. Default dev/harness single-node
    /// holder; a running node injects a `controlplane`-backed provider.
    pub stream_leases: Arc<dyn spacestorage_protocol_core::StreamLeaseProvider>,
    /// Connection-local transaction state (`017` US3, data-model §6).
    pub txn: txn::TransactionSession,
    /// This connection's RESP2 identity (`CLIENT ID`) — the pub/sub bus key.
    pub connection_id: ConnectionId,
    /// `Some` while in subscribe mode (`017` data-model §5).
    pub subscriptions: Option<Subscription>,
    /// Process-local, namespace-scoped pub/sub bus (`017` US3). Shared across
    /// every connection of one handler, never durable.
    pub pubsub: Arc<PubSubBus>,
    /// Handler-local `INFO` counters (`017` US4 T051/T055). Shared across every
    /// connection of one handler; records real connections/commands/hits/misses.
    pub stats: Arc<crate::stats::RedisStats>,
    /// Node facts for `INFO server`/`memory`/`replication` (`017` US4 T051).
    /// Defaults to the standalone provider; the running node injects real facts.
    pub node_info: Arc<dyn spacestorage_protocol_core::NodeInfoProvider>,
    /// Configured blocking cap (`017` US4): surfaced and updated by
    /// `CONFIG GET|SET max_block`; applied in `run_block`.
    pub max_block: Option<Duration>,
    /// Persistent GET consistency: `one` (product default) or `quorum`.
    /// Surfaced by `CONFIG GET|SET read_quorum`.
    pub read_quorum: String,
    /// Persistent write consistency for commit-backed `SET`/`DEL`.
    /// Surfaced by `CONFIG GET|SET write_quorum`.
    pub write_quorum: String,
    /// This connection's `CLIENT SETNAME` label (`017` US4), if any.
    pub client_name: Option<String>,
    /// Wired vector capability (020 US5). `None` before the complete-product
    /// vector wiring, so an `SS.*` request is refused naming the dialect and the
    /// element rather than silently downgraded (FR-132).
    pub vector: Option<SharedVectorCapability>,
    /// The node's one `030` commit service. `None` on the first-binary profile
    /// and in unit tests without a wired commit.
    pub commit: Option<Arc<dyn CommitService>>,
    pub production_profile: bool,
    pub principals: Option<Arc<spacestorage_authz::PrincipalStore>>,
    pub namespace_id: Option<uuid::Uuid>,
    /// Per-command expected-version compare set by the dispatcher for `SET NX`/
    /// `XX` and consumed by `store_entry`'s commit request.
    pub expected_version: Mutex<Option<ExpectedVersion>>,
    /// Session-local idempotency token from the `IDEMPOTENCY` command (`030` T103).
    pub idempotency_token: Mutex<Option<spacestorage_types::IdempotencyToken>>,
    /// Applied only after a successful commit on this connection (`030` T106).
    pub last_commit_report: Mutex<Option<String>>,
    /// Cluster membership id for key-lease presentation on mutable writes.
    pub key_lease_holder: Arc<std::sync::RwLock<Option<ContainerId>>>,
}

fn lab_login_refused_in_production(user: &str) -> bool {
    user.eq_ignore_ascii_case("demo") || user.eq_ignore_ascii_case("cassandra")
}

fn resolved_namespace_id(session: &SessionState) -> Option<uuid::Uuid> {
    if let Some(id) = session.namespace_id {
        return Some(id);
    }
    let tenancy = session.tenancy.as_ref()?;
    tenancy
        .registry
        .lock()
        .get_by_name(session.namespace.as_str())
        .map(|record| record.id)
}

/// `014` FR-016: later commands re-check enablement, credential generation,
/// and the namespace grant captured against the principal id.
pub(crate) fn production_session_still_valid(session: &SessionState) -> bool {
    let (Some(store), Some(id), Some(generation)) = (
        session.principals.as_ref(),
        session.principal_id,
        session.credential_generation,
    ) else {
        return false;
    };
    let Some(record) = spacestorage_authz::session_still_valid(store, id, generation) else {
        return false;
    };
    if record.cluster_admin {
        return false;
    }
    record.namespace_binding == resolved_namespace_id(session)
}

fn production_namespace_provisioned(session: &SessionState) -> bool {
    let (Some(store), Some(ns_id)) = (session.principals.as_ref(), resolved_namespace_id(session))
    else {
        return false;
    };
    store.enabled_tenant_count_for_namespace(ns_id) > 0
}

pub(crate) fn quorum_level_from_config(level: &str) -> Option<spacestorage_commit::QuorumLevel> {
    use spacestorage_commit::QuorumLevel;
    match level.to_ascii_lowercase().as_str() {
        "one" | "local_one" => Some(QuorumLevel::One),
        "two" => Some(QuorumLevel::Two),
        "quorum" => Some(QuorumLevel::Quorum),
        "all" => Some(QuorumLevel::All),
        _ => None,
    }
}

impl SessionState {
    pub fn demo(catalog: Arc<RwLock<ContainerCatalog>>) -> Self {
        Self {
            catalog,
            ttls: Arc::new(RwLock::new(TtlMap::default())),
            authenticated: false,
            namespace: "demo".into(),
            container: "redis".into(),
            password_ok: false,
            expected_secret: "demo".into(),
            expected_user: "demo".into(),
            limit_services: LimitServices::built_in(),
            principal_hold: None,
            tenancy: None,
            connection_quota: None,
            principal: None,
            principal_id: None,
            credential_generation: None,
            profile: DialectProfile::FirstBinary,
            block_registry: Arc::new(BlockRegistry::new()),
            stream_leases: Arc::new(crate::lease::StreamLeaseAuthority::single_node()),
            txn: txn::TransactionSession::default(),
            connection_id: ConnectionId(0),
            subscriptions: None,
            pubsub: Arc::new(PubSubBus::new()),
            stats: Arc::new(crate::stats::RedisStats::new()),
            node_info: Arc::new(spacestorage_protocol_core::StandaloneNodeInfo::new()),
            max_block: None,
            read_quorum: "one".into(),
            write_quorum: "two".into(),
            client_name: None,
            vector: None,
            commit: None,
            expected_version: Mutex::new(None),
            idempotency_token: Mutex::new(None),
            last_commit_report: Mutex::new(None),
            key_lease_holder: Arc::new(std::sync::RwLock::new(None)),
            production_profile: false,
            principals: None,
            namespace_id: None,
        }
    }

    fn leadership_for_entry(&self, blob: &[u8]) -> Option<KeyLeaseTerm> {
        let needs = blob
            .first()
            .is_some_and(|kind| (3..=7).contains(kind));
        if !needs {
            return None;
        }
        let holder = self.key_lease_holder.read().ok()?.as_ref().copied()?;
        Some(KeyLeaseTerm { holder, term: 1 })
    }

    fn record_commit_report(&self, committed: &spacestorage_commit::Committed) {
        if let Ok(mut slot) = self.last_commit_report.lock() {
            *slot = Some(spacestorage_commit::format_surface_report(committed));
        }
    }

    /// Wire a shared vector capability into the session (020 T108).
    pub fn with_vector(mut self, vector: SharedVectorCapability) -> Self {
        self.vector = Some(vector);
        self
    }

    /// `Some` subscriptions ⇒ subscribe mode (`017` US3): only the allowed
    /// pub/sub verbs, `PING`, `QUIT`, and `RESET` are served.
    pub fn subscribe_mode(&self) -> bool {
        self.subscriptions.is_some()
    }

    /// K/V MUST path: auto-create `K/V Store` when missing (T053 seam).
    #[allow(dead_code)]
    async fn ensure_kv(&self) -> Result<ContainerId, RedisReply> {
        self.ensure_container(&[L3Model::KvStore], true).await
    }

    /// Canonical blob path for Document Store — no auto-create (admin-create first).
    #[allow(dead_code)]
    async fn ensure_blob(&self) -> Result<ContainerId, RedisReply> {
        self.ensure_container(&[L3Model::KvStore, L3Model::DocumentStore], false)
            .await
    }

    /// Data verbs: auto-create K/V; allow an admin-created Document Store as blob (T032).
    async fn ensure_data(&self) -> Result<ContainerId, RedisReply> {
        self.ensure_container(&[L3Model::KvStore, L3Model::DocumentStore], true)
            .await
    }

    async fn ensure_container(
        &self,
        allowed: &[L3Model],
        auto_create_kv: bool,
    ) -> Result<ContainerId, RedisReply> {
        // Metadata lookup only (a `describe`, not a data op): resolve the
        // existing key-space container without holding the lock across the IR.
        let existing = {
            let cat = self.catalog.read().expect("catalog");
            cat.describe(&self.namespace, &self.container)
                .map(|c| (c.id, c.model))
        };
        match existing {
            Ok((id, model)) => {
                if !allowed.contains(&model) {
                    return Err(RedisReply::Error(
                        "WRONGTYPE Operation against a key holding the wrong kind of value".into(),
                    ));
                }
                Ok(id)
            }
            Err(TypeError::NotFound) if self.commit.is_some() => Err(RedisReply::Error(
                "ERR container_not_committed".into(),
            )),
            Err(TypeError::NotFound) if auto_create_kv => {
                // Auto-create through the shared engine (`002` FR-035): the
                // `ensure_kv` TypeOp maps to the L3 `KvStore` model.
                self.planner_exec(LogicalRequest::TypeOp {
                    container: self.container.clone(),
                    op: "ensure_kv".into(),
                })
                .await?;
                let cat = self.catalog.read().expect("catalog");
                cat.describe(&self.namespace, &self.container)
                    .map(|c| c.id)
                    .map_err(|e| RedisReply::Error(format!("ERR {e:?}")))
            }
            Err(TypeError::NotFound) => Err(RedisReply::Error(
                "ERR no such container (admin-create Document Store / K/V first)".into(),
            )),
            Err(e) => Err(RedisReply::Error(format!("ERR {e:?}"))),
        }
    }

    async fn purge_if_expired(&self, id: ContainerId, key: &str) {
        let expired = {
            let mut ttls = self.ttls.write().expect("ttl");
            ttls.expired(id, key)
        };
        if expired {
            let _ = self.delete_entry(id, key).await;
            // `017` US4: a purge-on-read is a real expired-key deletion.
            self.stats.record_expired();
        }
    }

    async fn planner_exec(&self, req: LogicalRequest) -> Result<QueryResult, RedisReply> {
        let mut engine = PlannerEngine::new(Arc::clone(&self.catalog));
        if let Some(t) = &self.tenancy {
            engine = engine.with_tenancy(Arc::clone(t));
        }
        if let Some(v) = &self.vector {
            engine = engine.with_vector_capability(Arc::clone(v));
        }
        if let Some(commit) = &self.commit {
            engine = engine.with_commit(Arc::clone(commit));
        }
        let mut options = QueryOptions::default();
        if let Some(login) = self.principal.as_deref() {
            options.principal = Some(login.to_string());
        }
        QueryEngine::execute(
            &engine,
            &self.namespace,
            "redis",
            "redis",
            req,
            options,
            CancelToken::new(),
        )
        .await
        .map_err(|e| RedisReply::Error(format!("ERR {e}")))
    }

    /// Complete-product (`017`): the key-space container id, auto-created on
    /// first use (`002` auto-create / T030).
    pub(crate) async fn keyspace_id(&self) -> Result<ContainerId, RedisReply> {
        self.ensure_data().await
    }

    /// Read + decode one canonical entry. Expired keys purge-on-read and appear
    /// absent (data-model §7). Raw (non-canonical) blobs degrade to a string.
    pub(crate) async fn load_entry(
        &self,
        id: ContainerId,
        key: &str,
    ) -> Result<Option<lower::RedisEntry>, RedisReply> {
        let bytes = match self
            .planner_exec(LogicalRequest::KeyGet {
                container: self.container.clone(),
                key: key.to_string(),
            })
            .await?
            .blob
        {
            Some(v) => v,
            None => return Ok(None),
        };
        let key_bytes = bytes::Bytes::from(key.as_bytes().to_vec());
        let mut entry = match lower::decode_entry(key_bytes, &bytes) {
            Some(e) => e,
            None => lower::RedisEntry::new(
                bytes::Bytes::from(key.as_bytes().to_vec()),
                lower::EntryPayload::Bytes(bytes),
            ),
        };
        if let Some(d) = entry.expire_at {
            if d.is_past(crate::expiry::TtlInstant::now()) {
                let _ = self.delete_entry(id, key).await?;
                // `017` US4: an expired key purged on read is counted for `INFO stats`.
                self.stats.record_expired();
                return Ok(None);
            }
        }
        entry.key = bytes::Bytes::from(key.as_bytes().to_vec());
        Ok(Some(entry))
    }

    /// Write one canonical entry (durable hook runs for Persistent/Hybrid).
    ///
    /// Data-model §2: `version` is bumped on every mutation so `WATCH` can
    /// detect a concurrent write. A first write keeps the incoming version; an
    /// overwrite advances the stored one.
    pub(crate) async fn store_entry(
        &self,
        id: ContainerId,
        entry: &lower::RedisEntry,
    ) -> Result<(), RedisReply> {
        let key = String::from_utf8_lossy(&entry.key).into_owned();
        let mut stored = entry.clone();
        let idempotency = self
            .idempotency_token
            .lock()
            .expect("idempotency token")
            .clone();
        if let Some(prev) = self.load_entry(id, &key).await? {
            let same_idempotent_body = idempotency.is_some()
                && prev.key == stored.key
                && prev.payload == stored.payload
                && prev.expire_at == stored.expire_at;
            stored.version = if same_idempotent_body {
                prev.version
            } else {
                prev.version.wrapping_add(1)
            };
        }
        let blob = lower::encode_entry(&stored);
        if let Some(commit) = &self.commit {
            let expected = self
                .expected_version
                .lock()
                .expect("expected version")
                .clone();
            let conditional = expected.is_some();
            let request = CommitRequest {
                namespace: self.namespace.clone(),
                container: self.container.clone(),
                key: stored.key.to_vec(),
                mutation: Mutation::Put(blob.clone()),
                level: quorum_level_from_config(&self.write_quorum),
                idempotency,
                expected,
                leadership: self.leadership_for_entry(&blob),
            };
            let committed = commit
                .commit(request)
                .await
                .map_err(|e| match e {
                    CommitError::ExpectedVersionMismatch { .. } if conditional => {
                        RedisReply::Bulk(None)
                    }
                    other => RedisReply::Error(format!("ERR {other}")),
                })?;
            self.record_commit_report(&committed);
            spacestorage_commit::failpoint::block_at_site(
                spacestorage_commit::failpoint::site::AFTER_DURABLE_COMMIT_BEFORE_CLIENT_REPLY,
            );
            {
                let mut cat = self
                    .catalog
                    .write()
                    .map_err(|_| RedisReply::Error("ERR catalog poisoned".into()))?;
                cat.put_committed(id, &stored.key, &blob, false)
                    .map_err(|e| RedisReply::Error(format!("ERR {e}")))?;
            }
        } else {
            self.planner_exec(LogicalRequest::Object {
                container: self.container.clone(),
                key,
                bytes: blob,
            })
            .await?;
        }
        self.block_registry.wake();
        Ok(())
    }

    pub(crate) async fn delete_entry(
        &self,
        id: ContainerId,
        key: &str,
    ) -> Result<bool, RedisReply> {
        if let Some(commit) = &self.commit {
            let idempotency = self
                .idempotency_token
                .lock()
                .expect("idempotency token")
                .clone();
            let request = CommitRequest {
                namespace: self.namespace.clone(),
                container: self.container.clone(),
                key: key.as_bytes().to_vec(),
                mutation: Mutation::Delete,
                level: quorum_level_from_config(&self.write_quorum),
                idempotency,
                expected: None,
                leadership: None,
            };
            let committed = commit
                .commit(request)
                .await
                .map_err(|e| RedisReply::Error(format!("ERR {e}")))?;
            self.record_commit_report(&committed);
            {
                let mut cat = self
                    .catalog
                    .write()
                    .map_err(|_| RedisReply::Error("ERR catalog poisoned".into()))?;
                cat.put_committed(id, key.as_bytes(), &[], true)
                    .map_err(|e| RedisReply::Error(format!("ERR {e}")))?;
            }
            self.block_registry.wake();
            return Ok(true);
        }
        let r = self
            .planner_exec(LogicalRequest::KeyDelete {
                container: self.container.clone(),
                key: key.to_string(),
            })
            .await?;
        self.block_registry.wake();
        Ok(r.tag == "DELETE 1")
    }

    pub(crate) async fn entry_exists(
        &self,
        id: ContainerId,
        key: &str,
    ) -> Result<bool, RedisReply> {
        Ok(self.load_entry(id, key).await?.is_some())
    }
}

/// Synchronous compatibility facade over [`dispatch_async`]. It polls once and
/// never blocks: a persistent write whose commit is pending returns
/// `commit_requires_async` (FR-003).
pub fn dispatch(session: &mut SessionState, cmd: &str, args: &[&str]) -> RedisReply {
    use std::future::Future;
    let mut future = Box::pin(dispatch_async(session, cmd, args));
    let waker = std::task::Waker::noop();
    let mut cx = std::task::Context::from_waker(waker);
    match future.as_mut().poll(&mut cx) {
        std::task::Poll::Ready(reply) => reply,
        std::task::Poll::Pending => RedisReply::Error("ERR commit_requires_async".into()),
    }
}

/// Async command dispatch (`030` T049–T052). Every Redis write commits below
/// the dispatcher so all encoded-entry writers share one ack path.
pub async fn dispatch_async(
    session: &mut SessionState,
    cmd: &str,
    args: &[&str],
) -> RedisReply {
    // `017` US4: every dispatched command is counted once with its measured
    // wall-clock time — the top-level command and each `EXEC`-replayed
    // sub-command (which re-enters through this same seam).
    let started = Instant::now();
    let expected = crate::handler::expected_version_for(cmd, args);
    {
        let mut slot = session
            .expected_version
            .lock()
            .expect("expected version");
        *slot = expected;
    }
    let reply = dispatch_inner(session, cmd, args).await;
    {
        let mut slot = session
            .expected_version
            .lock()
            .expect("expected version");
        *slot = None;
    }
    session
        .stats
        .record_command(cmd, started.elapsed().as_micros() as u64);
    reply
}

async fn dispatch_inner(session: &mut SessionState, cmd: &str, args: &[&str]) -> RedisReply {
    let upper = cmd.to_ascii_uppercase();

    if upper == "IDEMPOTENCY" {
        if args.len() != 1 {
            return RedisReply::Error(
                "ERR wrong number of arguments for 'idempotency' command".into(),
            );
        }
        match spacestorage_types::IdempotencyToken::parse_hex(args[0]) {
            Ok(token) => {
                *session
                    .idempotency_token
                    .lock()
                    .expect("idempotency token") = Some(token);
                return RedisReply::Ok;
            }
            Err(_) => return RedisReply::Error("ERR idempotency_token".into()),
        }
    }

    if upper == "COMMITACK" {
        let report = session
            .last_commit_report
            .lock()
            .ok()
            .and_then(|slot| slot.clone());
        return match report {
            Some(text) => RedisReply::Bulk(Some(text.into_bytes())),
            None => RedisReply::Bulk(None),
        };
    }

    // `017` US3: queue-time interception runs before classification so that a
    // queuing-time error (unknown command, arity, blocking/subscribe verb) is
    // reported against the offending command and marks the transaction dirty.
    if session.profile == DialectProfile::CompleteProduct {
        if let Some(reply) = txn::intercept(session, &upper, args) {
            return reply;
        }
    }

    // `017` US4: `OBJECT`/`CONFIG` are two-word commands whose capability row is
    // keyed on the pair (`OBJECT ENCODING`, `CONFIG GET`), not the bare verb.
    // When the bare token is not `Must`, retry with `<VERB> <ARG>` and keep the
    // bare verdict if the pair is not `Must` either (the capability table is
    // unchanged; this only closes the lookup gap).
    let outcome = match classify_outcome(session.profile, ProtocolId::Redis, &upper) {
        ClassifyOutcome::Must => ClassifyOutcome::Must,
        other => match args.first() {
            Some(arg) => {
                let two_word = format!("{upper} {}", arg.to_ascii_uppercase());
                match classify_outcome(session.profile, ProtocolId::Redis, &two_word) {
                    ClassifyOutcome::Must => ClassifyOutcome::Must,
                    _ => other,
                }
            }
            None => other,
        },
    };
    match outcome {
        ClassifyOutcome::Must => {}
        ClassifyOutcome::MustNot(_) => {
            return RedisReply::Error(format!("ERR unknown command '{cmd}'"));
        }
    }

    if upper != "AUTH" && upper != "PING" && !session.authenticated {
        // Allow PING before AUTH (common health); AUTH required for data verbs.
        if upper != "PING" {
            return RedisReply::Error("NOAUTH Authentication required.".into());
        }
    }

    if session.production_profile
        && session.authenticated
        && upper != "AUTH"
        && !production_session_still_valid(session)
    {
        session.authenticated = false;
        return RedisReply::Error("NOAUTH Authentication required.".into());
    }

    if session.production_profile
        && session.authenticated
        && upper != "AUTH"
        && !production_namespace_provisioned(session)
    {
        return RedisReply::Error(
            "ERR namespace has no provisioned tenant principal".into(),
        );
    }

    // `017` US3: while subscribed, only (P|S)SUBSCRIBE / (P|S)UNSUBSCRIBE /
    // PING / QUIT / RESET are allowed. PING answers with the array form.
    if session.subscribe_mode() {
        match upper.as_str() {
            "SUBSCRIBE" | "UNSUBSCRIBE" | "PSUBSCRIBE" | "PUNSUBSCRIBE" | "SSUBSCRIBE"
            | "SUNSUBSCRIBE" => {}
            "PING" => return ping_in_subscribe_mode(args),
            "QUIT" | "RESET" => {}
            _ => {
                return RedisReply::Error(format!(
                    "ERR Can't execute '{}': only (P|S)SUBSCRIBE / (P|S)UNSUBSCRIBE / PING / QUIT / RESET are allowed in this context",
                    cmd.to_ascii_lowercase()
                ));
            }
        }
    }

    match upper.as_str() {
        "AUTH" => {
            let (user, pass) = match args {
                [p] => (session.expected_user.as_str(), *p),
                [u, p] => (*u, *p),
                _ => return RedisReply::Error("ERR wrong number of arguments for 'auth'".into()),
            };
            if session.production_profile {
                if lab_login_refused_in_production(user) {
                    return RedisReply::Error(
                        "WRONGPASS invalid username-password pair".into(),
                    );
                }
                let Some(store) = session.principals.as_ref() else {
                    return RedisReply::Error(
                        "ERR production auth not configured".into(),
                    );
                };
                let Some(record) = store.authenticate(user, pass) else {
                    return RedisReply::Error(
                        "WRONGPASS invalid username-password pair".into(),
                    );
                };
                if record.cluster_admin {
                    return RedisReply::Error(
                        "ERR cluster admin credentials cannot use Redis AUTH".into(),
                    );
                }
                let Some(binding) = record.namespace_binding else {
                    return RedisReply::Error("ERR principal has no namespace binding".into());
                };
                let Some(listener_ns) = resolved_namespace_id(session) else {
                    return RedisReply::Error("ERR namespace not ready".into());
                };
                if listener_ns != binding {
                    return RedisReply::Error("ERR principal namespace mismatch".into());
                }
                if session.connection_quota.is_none() {
                    match spacestorage_tenancy::bind_namespace_session_with_admin(
                        false,
                        session.tenancy.as_ref(),
                        user,
                        session.namespace.as_str(),
                    ) {
                        Ok(hold) => session.connection_quota = hold,
                        Err(err) => return RedisReply::Error(format!("ERR {err}")),
                    }
                }
                if session.principal_hold.is_none() {
                    match session.limit_services.try_hold_principal(user) {
                        Ok(hold) => session.principal_hold = Some(hold),
                        Err(e) => {
                            return RedisReply::Error(format!("ERR max connections {e}"));
                        }
                    }
                }
                session.principal = Some(user.to_string());
                session.principal_id = Some(record.id);
                session.credential_generation = Some(record.credential_generation);
                session.authenticated = true;
                session.password_ok = true;
                return RedisReply::Ok;
            }
            if user == session.expected_user && pass == session.expected_secret {
                if session.connection_quota.is_none() {
                    match spacestorage_tenancy::bind_namespace_session_with_admin(
                        false,
                        session.tenancy.as_ref(),
                        user,
                        session.namespace.as_str(),
                    ) {
                        Ok(hold) => session.connection_quota = hold,
                        Err(err) => return RedisReply::Error(format!("ERR {err}")),
                    }
                }
                // FR-011: count authenticated session per principal; reject without waiting.
                if session.principal_hold.is_none() {
                    match session.limit_services.try_hold_principal(user) {
                        Ok(hold) => session.principal_hold = Some(hold),
                        Err(e) => {
                            return RedisReply::Error(format!("ERR max connections {e}"));
                        }
                    }
                }
                session.principal = Some(user.to_string());
                session.authenticated = true;
                session.password_ok = true;
                RedisReply::Ok
            } else {
                RedisReply::Error("WRONGPASS invalid username-password pair".into())
            }
        }
        "PING" => match args {
            [] => RedisReply::Pong,
            [msg] => RedisReply::Bulk(Some(msg.as_bytes().to_vec())),
            _ => RedisReply::Error("ERR wrong number of arguments for 'ping'".into()),
        },
        "SELECT" => {
            // `016` first-binary: no-op inside the bound namespace (index ignored).
            // `017` complete product: the dialect binds one namespace per
            // credential (`002`), so only index 0 (already bound) is a no-op;
            // `SELECT n>0` is the documented not-supported exception
            // (contracts/not-supported.md §11).
            if session.profile == DialectProfile::CompleteProduct {
                match args.first().copied() {
                    Some("0") => RedisReply::Ok,
                    Some(_) => RedisReply::Error(
                        "ERR SELECT is not supported: namespaces are bound to credentials".into(),
                    ),
                    None => render::arity("select"),
                }
            } else {
                RedisReply::Ok
            }
        }
        _ => {
            if session.profile == DialectProfile::CompleteProduct {
                complete_dispatch(session, &upper, args).await
            } else {
                first_binary_dispatch(session, &upper, args).await
            }
        }
    }
}

/// Subscribe-mode `PING` (`017` US3): a single `[pong, message]` array frame.
fn ping_in_subscribe_mode(args: &[&str]) -> RedisReply {
    let payload = match args {
        [] => Vec::new(),
        [m] => m.as_bytes().to_vec(),
        _ => return render::arity("ping"),
    };
    RedisReply::Frames(vec![RedisReply::Array(vec![
        RedisReply::Bulk(Some(b"pong".to_vec())),
        RedisReply::Bulk(Some(payload)),
    ])])
}

/// `017` T012: the complete-product dispatch seam. Classification already ran
/// in [`dispatch`]; here in-table commands lower onto the shared key-space entry
/// model. Returns a protocol error (never `+OK`) for an unhandled verb.
async fn complete_dispatch(session: &mut SessionState, upper: &str, args: &[&str]) -> RedisReply {
    if let Some(reply) = txn::dispatch(session, upper, args).await {
        return reply;
    }
    if let Some(reply) = pubsub::dispatch(session, upper, args) {
        return reply;
    }
    if let Some(reply) = server::dispatch(session, upper, args).await {
        return reply;
    }
    if let Some(reply) = ss::dispatch(session, upper, args) {
        return reply;
    }
    if let Some(reply) = strings::dispatch(session, upper, args).await {
        return reply;
    }
    if let Some(reply) = hash::dispatch(session, upper, args).await {
        return reply;
    }
    if let Some(reply) = list::dispatch(session, upper, args).await {
        return reply;
    }
    if let Some(reply) = set::dispatch(session, upper, args).await {
        return reply;
    }
    if let Some(reply) = zset::dispatch(session, upper, args).await {
        return reply;
    }
    if let Some(reply) = bitmap::dispatch(session, upper, args).await {
        return reply;
    }
    if let Some(reply) = hll::dispatch(session, upper, args).await {
        return reply;
    }
    if let Some(reply) = stream::dispatch(session, upper, args).await {
        return reply;
    }
    render::unknown_command(upper)
}

/// `016` first-binary K/V string subset (unchanged).
async fn first_binary_dispatch(session: &mut SessionState, upper: &str, args: &[&str]) -> RedisReply {
    match upper {
        "SET" => {
            let Some(key) = args.first() else {
                return RedisReply::Error("ERR wrong number of arguments for 'set'".into());
            };
            let Some(val) = args.get(1) else {
                return RedisReply::Error("ERR wrong number of arguments for 'set'".into());
            };
            let limits = session.limit_services.limits();
            if let Err(e) = limits.check_key(key.len() as u64) {
                return RedisReply::Error(format!("ERR {e}"));
            }
            if let Err(e) = limits.check_value(val.len() as u64) {
                return RedisReply::Error(format!("ERR {e}"));
            }
            let id = match session.ensure_data().await {
                Ok(id) => id,
                Err(e) => return e,
            };
            // Optional EX seconds
            let mut ex: Option<u64> = None;
            let mut i = 2;
            while i < args.len() {
                let opt = args[i].to_ascii_uppercase();
                if opt == "EX" {
                    if let Some(n) = args.get(i + 1).and_then(|s| s.parse().ok()) {
                        ex = Some(n);
                        i += 2;
                        continue;
                    }
                }
                i += 1;
            }
            if let Err(e) = session
                .planner_exec(LogicalRequest::Object {
                    container: session.container.clone(),
                    key: (*key).into(),
                    bytes: val.as_bytes().to_vec(),
                })
                .await
            {
                return e;
            }
            if let Some(secs) = ex {
                session
                    .ttls
                    .write()
                    .expect("ttl")
                    .set(id, key, Duration::from_secs(secs));
            } else {
                session.ttls.write().expect("ttl").clear(id, key);
            }
            RedisReply::Ok
        }
        "GET" => {
            let Some(key) = args.first() else {
                return RedisReply::Error("ERR wrong number of arguments for 'get'".into());
            };
            let limits = session.limit_services.limits();
            if let Err(e) = limits.check_key(key.len() as u64) {
                return RedisReply::Error(format!("ERR {e}"));
            }
            let id = match session.ensure_data().await {
                Ok(id) => id,
                Err(e) => return e,
            };
            session.purge_if_expired(id, key).await;
            match session
                .planner_exec(LogicalRequest::KeyGet {
                    container: session.container.clone(),
                    key: (*key).into(),
                })
                .await
            {
                Ok(r) => match r.blob {
                    Some(bytes) => {
                        if let Err(e) = limits.check_result(bytes.len() as u64) {
                            RedisReply::Error(format!("ERR {e}"))
                        } else {
                            RedisReply::Bulk(Some(bytes))
                        }
                    }
                    None => RedisReply::Bulk(None),
                },
                Err(e) => e,
            }
        }
        "DEL" => {
            if args.is_empty() {
                return RedisReply::Error("ERR wrong number of arguments for 'del'".into());
            }
            let id = match session.ensure_data().await {
                Ok(id) => id,
                Err(e) => return e,
            };
            let mut n = 0i64;
            for key in args {
                match session
                    .planner_exec(LogicalRequest::KeyDelete {
                        container: session.container.clone(),
                        key: (*key).into(),
                    })
                    .await
                {
                    Ok(r) if r.tag == "DELETE 1" => {
                        session.ttls.write().expect("ttl").clear(id, key);
                        n += 1;
                    }
                    Ok(_) => {}
                    Err(e) => return e,
                }
            }
            RedisReply::Integer(n)
        }
        "EXISTS" => {
            let id = match session.ensure_data().await {
                Ok(id) => id,
                Err(e) => return e,
            };
            let mut n = 0i64;
            for key in args {
                session.purge_if_expired(id, key).await;
                match session.entry_exists(id, key).await {
                    Ok(true) => n += 1,
                    Ok(false) => {}
                    Err(e) => return e,
                }
            }
            RedisReply::Integer(n)
        }
        "SCAN" => {
            let cursor: u64 = args.first().and_then(|s| s.parse().ok()).unwrap_or(0);
            let mut count = 10usize;
            let mut pattern: Option<String> = None;
            let mut i = 1;
            while i < args.len() {
                let opt = args[i].to_ascii_uppercase();
                if opt == "COUNT" {
                    if let Some(n) = args.get(i + 1).and_then(|s| s.parse().ok()) {
                        count = n;
                    }
                    i += 2;
                } else if opt == "MATCH" {
                    pattern = args.get(i + 1).map(|s| s.to_string());
                    i += 2;
                } else {
                    i += 1;
                }
            }
            let _id = match session.ensure_data().await {
                Ok(id) => id,
                Err(e) => return e,
            };
            match session
                .planner_exec(LogicalRequest::KeyScan {
                    container: session.container.clone(),
                    cursor,
                    count,
                    pattern,
                })
                .await
            {
                Ok(r) => {
                    let keys: Vec<RedisReply> = r
                        .rows
                        .iter()
                        .filter_map(|row| row.first().and_then(|k| k.clone()))
                        .map(|k| RedisReply::Bulk(Some(k.into_bytes())))
                        .collect();
                    RedisReply::Array(vec![
                        RedisReply::Bulk(Some(r.tag.into_bytes())),
                        RedisReply::Array(keys),
                    ])
                }
                Err(e) => e,
            }
        }
        "EXPIRE" => {
            let Some(key) = args.first() else {
                return RedisReply::Error("ERR wrong number of arguments for 'expire'".into());
            };
            let Some(secs) = args.get(1).and_then(|s| s.parse::<u64>().ok()) else {
                return RedisReply::Error("ERR wrong number of arguments for 'expire'".into());
            };
            let id = match session.ensure_data().await {
                Ok(id) => id,
                Err(e) => return e,
            };
            match session.entry_exists(id, key).await {
                Ok(true) => {
                    session
                        .ttls
                        .write()
                        .expect("ttl")
                        .set(id, key, Duration::from_secs(secs));
                    RedisReply::Integer(1)
                }
                Ok(false) => RedisReply::Integer(0),
                Err(e) => e,
            }
        }
        "TTL" => {
            let Some(key) = args.first() else {
                return RedisReply::Error("ERR wrong number of arguments for 'ttl'".into());
            };
            let id = match session.ensure_data().await {
                Ok(id) => id,
                Err(e) => return e,
            };
            session.purge_if_expired(id, key).await;
            match session.entry_exists(id, key).await {
                Ok(false) => RedisReply::Integer(-2),
                Ok(true) => {
                    let t = session.ttls.read().expect("ttl").ttl_secs(id, key);
                    RedisReply::Integer(if t == -1 { -1 } else { t })
                }
                Err(e) => e,
            }
        }
        "PTTL" => {
            let Some(key) = args.first() else {
                return RedisReply::Error("ERR wrong number of arguments for 'pttl'".into());
            };
            let id = match session.ensure_data().await {
                Ok(id) => id,
                Err(e) => return e,
            };
            session.purge_if_expired(id, key).await;
            match session.entry_exists(id, key).await {
                Ok(false) => RedisReply::Integer(-2),
                Ok(true) => {
                    let t = session.ttls.read().expect("ttl").pttl_ms(id, key);
                    RedisReply::Integer(if t == -1 { -1 } else { t })
                }
                Err(e) => e,
            }
        }
        _ => RedisReply::Error(format!("ERR unknown command '{upper}'")),
    }
}

#[cfg(test)]
mod production_auth_tests {
    use super::{lab_login_refused_in_production, production_namespace_provisioned, SessionState};
    use spacestorage_authz::PrincipalStore;
    use spacestorage_compat::LimitServices;
    use spacestorage_types::ContainerCatalog;
    use std::sync::{Arc, RwLock};

    #[test]
    fn lab_logins_refused_when_production_profile_armed() {
        assert!(lab_login_refused_in_production("demo"));
        assert!(lab_login_refused_in_production("cassandra"));
        assert!(!lab_login_refused_in_production("tenant"));
    }

    #[test]
    fn unprovisioned_namespace_has_no_tenant_principal() {
        let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
        let mut session = SessionState::demo(cat);
        session.production_profile = true;
        session.principals = Some(Arc::new(PrincipalStore::new()));
        session.namespace_id = Some(uuid::Uuid::from_u128(9));
        assert!(!production_namespace_provisioned(&session));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lower::EntryPayload;
    use spacestorage_types::StorageModeChoice;

    #[test]
    fn set_rejects_oversized_key() {
        let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
        let mut s = SessionState::demo(cat);
        s.authenticated = true;
        let big = "k".repeat(spacestorage_compat::DEFAULT_MAX_KEY as usize + 1);
        match dispatch(&mut s, "SET", &[&big, "v"]) {
            RedisReply::Error(e) => assert!(e.contains("limit_exceeded"), "{e}"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn auth_rejects_over_principal_cap() {
        use spacestorage_compat::{LimitServices, Limits, SessionCounters};
        let counters = Arc::new(SessionCounters::new());
        let mut lim = Limits::default();
        lim.max_connections_per_principal = 1;
        let svc = LimitServices::with_fixed(Arc::clone(&counters), lim);
        let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
        let mut a = SessionState::demo(Arc::clone(&cat));
        a.limit_services = svc.clone();
        let mut b = SessionState::demo(cat);
        b.limit_services = svc;
        assert!(matches!(
            dispatch(&mut a, "AUTH", &["demo", "demo"]),
            RedisReply::Ok
        ));
        match dispatch(&mut b, "AUTH", &["demo", "demo"]) {
            RedisReply::Error(e) => {
                assert!(e.contains("max connections"), "{e}");
                assert!(e.contains("limit_exceeded"), "{e}");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn auth_refuses_replication_and_unbound_login() {
        let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
        let mut replication = SessionState::demo(Arc::clone(&cat));
        replication.expected_user = "replication".into();
        replication.expected_secret = "secret".into();
        match dispatch(&mut replication, "AUTH", &["replication", "secret"]) {
            RedisReply::Error(e) => assert!(e.contains("ReplicationNotTenant"), "{e}"),
            other => panic!("{other:?}"),
        }
        assert!(!replication.authenticated);

        let mut unbound = SessionState::demo(cat);
        unbound.expected_user = "reader".into();
        unbound.expected_secret = "secret".into();
        unbound.namespace.clear();
        match dispatch(&mut unbound, "AUTH", &["reader", "secret"]) {
            RedisReply::Error(e) => assert!(e.contains("AccessDenied"), "{e}"),
            other => panic!("{other:?}"),
        }
        assert!(!unbound.authenticated);
    }

    #[test]
    fn set_uses_configured_max_key() {
        use spacestorage_compat::{LimitServices, Limits, SessionCounters};
        let mut lim = Limits::default();
        lim.max_key = 4;
        let svc = LimitServices::with_fixed(Arc::new(SessionCounters::new()), lim);
        let cat = Arc::new(RwLock::new(ContainerCatalog::new()));
        let mut s = SessionState::demo(cat);
        s.limit_services = svc;
        s.authenticated = true;
        match dispatch(&mut s, "SET", &["abcde", "v"]) {
            RedisReply::Error(e) => assert!(e.contains("limit_exceeded"), "{e}"),
            other => panic!("{other:?}"),
        }
        assert!(matches!(
            dispatch(&mut s, "SET", &["abcd", "v"]),
            RedisReply::Ok
        ));
    }

    #[test]
    fn must_list_and_off_list() {
        let catalog = Arc::new(RwLock::new(ContainerCatalog::new()));
        let mut s = SessionState::demo(catalog);
        assert!(matches!(
            dispatch(&mut s, "AUTH", &["demo", "demo"]),
            RedisReply::Ok
        ));
        assert!(matches!(dispatch(&mut s, "PING", &[]), RedisReply::Pong));
        assert!(matches!(
            dispatch(&mut s, "SET", &["k", "v"]),
            RedisReply::Ok
        ));
        assert!(matches!(
            dispatch(&mut s, "GET", &["k"]),
            RedisReply::Bulk(Some(_))
        ));
        assert!(matches!(
            dispatch(&mut s, "EXISTS", &["k"]),
            RedisReply::Integer(1)
        ));
        assert!(matches!(dispatch(&mut s, "SELECT", &["0"]), RedisReply::Ok));
        assert!(matches!(
            dispatch(&mut s, "EXPIRE", &["k", "60"]),
            RedisReply::Integer(1)
        ));
        assert!(matches!(
            dispatch(&mut s, "TTL", &["k"]),
            RedisReply::Integer(_)
        ));
        assert!(matches!(
            dispatch(&mut s, "HGET", &["k", "f"]),
            RedisReply::Error(_)
        ));
        assert!(matches!(
            dispatch(&mut s, "JSON.GET", &["k"]),
            RedisReply::Error(_)
        ));
    }

    #[tokio::test]
    async fn legacy_raw_blob_decodes_as_bytes_entry() {
        let catalog = Arc::new(RwLock::new(ContainerCatalog::new()));
        let mut s = SessionState::demo(catalog);
        s.authenticated = true;
        let id = s.keyspace_id().await.expect("key-space container");
        // The pre-030 path wrote the client value as raw bytes (no canonical
        // entry header). The decoder must interpret it as a `Bytes` entry
        // rather than rejecting a value written by the old path (FR-021).
        let raw = b"legacy raw value".to_vec();
        s.planner_exec(LogicalRequest::Object {
            container: s.container.clone(),
            key: "legacy".into(),
            bytes: raw.clone(),
        })
        .await
        .expect("old-path raw blob write");
        let entry = s
            .load_entry(id, "legacy")
            .await
            .expect("load legacy blob")
            .expect("legacy entry present");
        assert_eq!(entry.payload, EntryPayload::Bytes(raw));
        assert_eq!(entry.visible, crate::lower::RedisVisibleType::String);
    }

    #[tokio::test]
    async fn document_store_admin_create_blob_crud() {
        let catalog = Arc::new(RwLock::new(ContainerCatalog::new()));
        catalog
            .write()
            .unwrap()
            .create(
                "demo",
                "docs",
                L3Model::DocumentStore,
                false,
                None,
                StorageModeChoice::Persistent,
            )
            .expect("admin-create Document Store");
        let mut s = SessionState::demo(Arc::clone(&catalog));
        s.container = "docs".into();
        assert!(matches!(
            dispatch(&mut s, "AUTH", &["demo", "demo"]),
            RedisReply::Ok
        ));
        assert!(matches!(
            dispatch(&mut s, "SET", &["doc1", r#"{"a":1}"#]),
            RedisReply::Ok
        ));
        match dispatch(&mut s, "GET", &["doc1"]) {
            RedisReply::Bulk(Some(v)) => assert_eq!(v, br#"{"a":1}"#),
            other => panic!("expected blob GET, got {other:?}"),
        }
        assert!(matches!(
            dispatch(&mut s, "DEL", &["doc1"]),
            RedisReply::Integer(1)
        ));
        assert!(matches!(
            dispatch(&mut s, "JSON.GET", &["doc1"]),
            RedisReply::Error(_)
        ));
        // ensure_blob: missing Document Store refuses without auto-create as Document Store
        s.container = "missing-docs".into();
        assert!(matches!(
            s.ensure_blob().await,
            Err(RedisReply::Error(e)) if e.contains("admin-create")
        ));
    }

    use async_trait::async_trait;
    use bytes::Bytes;
    use spacestorage_commit::{
        CommitError, CommitService, Committed, CommittedVersion, Interim, ReadRequest, ReadResult,
        ReplicaView,
    };
    use spacestorage_types::ContainerDefinitionRecord;

    struct RecordingCommit {
        requests: Mutex<Vec<spacestorage_commit::CommitRequest>>,
    }

    impl RecordingCommit {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                requests: Mutex::new(Vec::new()),
            })
        }

        fn take_requests(&self) -> Vec<spacestorage_commit::CommitRequest> {
            std::mem::take(&mut *self.requests.lock().expect("requests"))
        }
    }

    #[async_trait]
    impl CommitService for RecordingCommit {
        async fn commit(
            &self,
            req: spacestorage_commit::CommitRequest,
        ) -> Result<Committed, CommitError> {
            self.requests.lock().expect("requests").push(req.clone());
            let tombstone = matches!(req.mutation, Mutation::Delete);
            Ok(Committed {
                container_id: spacestorage_types::container_id_for(&req.namespace, &req.container),
                key: req.key,
                version: CommittedVersion {
                    op_id: uuid::Uuid::from_u128(1),
                    hlc: spacestorage_commit::HlcStamp {
                        domain_id: "lab".into(),
                        physical_micros: 1,
                        logical: 0,
                        node_id: uuid::Uuid::from_u128(1),
                    },
                    tombstone,
                    token: None,
                },
                durable_acks: 1,
                required: 1,
                non_durable_acks: 0,
                applied_level: spacestorage_commit::QuorumLevel::One,
                crash_durable: true,
                interim: Interim::None,
                idempotent_replay: false,
                attempts: 1,
            })
        }

        async fn read_point(&self, req: ReadRequest) -> Result<ReadResult, CommitError> {
            Ok(ReadResult {
                container_id: spacestorage_types::container_id_for(
                    &req.namespace,
                    &req.container,
                ),
                key: req.key,
                value: None,
                version: None,
                tombstone: false,
                durable_acks: 1,
                required: 1,
                non_durable_acks: 0,
                applied_level: spacestorage_commit::QuorumLevel::One,
                crash_durable: true,
            })
        }

        async fn replica_view(
            &self,
            _namespace: &str,
            _container: &str,
        ) -> Result<ReplicaView, CommitError> {
            Err(CommitError::PlacementUnsatisfiable)
        }

        async fn create_container(
            &self,
            _def: ContainerDefinitionRecord,
        ) -> Result<spacestorage_types::ContainerId, CommitError> {
            Err(CommitError::ContainerNotCommitted)
        }

        async fn drop_container(
            &self,
            _namespace: &str,
            _container: &str,
        ) -> Result<(), CommitError> {
            Err(CommitError::ContainerNotCommitted)
        }
    }

    fn committed_session(commit: Arc<RecordingCommit>) -> SessionState {
        let catalog = Arc::new(RwLock::new(ContainerCatalog::new()));
        catalog
            .write()
            .expect("catalog")
            .create(
                "demo",
                "redis",
                L3Model::KvStore,
                false,
                None,
                StorageModeChoice::Persistent,
            )
            .expect("container");
        let mut s = SessionState::demo(catalog);
        s.authenticated = true;
        s.profile = DialectProfile::CompleteProduct;
        s.commit = Some(commit);
        s
    }

    #[tokio::test]
    async fn committed_bytes_equal_projected_bytes() {
        let commit = RecordingCommit::new();
        let mut s = committed_session(Arc::clone(&commit));
        let reply = dispatch_async(&mut s, "SET", &["k", "value"]).await;
        assert_eq!(reply, RedisReply::Ok);
        let requests = commit.take_requests();
        assert_eq!(requests.len(), 1);
        let Mutation::Put(committed) = &requests[0].mutation else {
            panic!("SET must commit a Put: {:?}", requests[0].mutation);
        };
        let catalog = s.catalog.read().expect("catalog");
        let container = catalog.describe("demo", "redis").expect("container");
        let projected = catalog
            .get(container.id, "k")
            .expect("row map")
            .expect("projected row")
            .to_vec();
        assert_eq!(*committed, projected, "committed byte string equals projected");
        let decoded = crate::lower::decode_entry(Bytes::from_static(b"k"), committed)
            .expect("committed blob is a canonical encoded entry");
        assert_eq!(decoded.payload, EntryPayload::Bytes(b"value".to_vec()));
    }

    #[tokio::test]
    async fn set_nx_and_xx_commit_with_expected_version() {
        let commit = RecordingCommit::new();
        let mut s = committed_session(Arc::clone(&commit));
        let reply = dispatch_async(&mut s, "SET", &["fresh", "v", "NX"]).await;
        assert_eq!(reply, RedisReply::Ok);
        let requests = commit.take_requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].expected, Some(ExpectedVersion::Absent));

        let reply = dispatch_async(&mut s, "SET", &["fresh", "v2", "XX"]).await;
        assert_eq!(reply, RedisReply::Ok);
        let requests = commit.take_requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].expected, Some(ExpectedVersion::AnyPresent));
    }
}
