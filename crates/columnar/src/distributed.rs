//! `025` W4 distributed execution (`T176`–`T182`).
//!
//! The coordinator and every shard fragment are the **same** relational IR
//! (`crates/query::relational`); this module is the seam that:
//!
//! 1. expands a plan whose scan names a `Distributed` table into a
//!    [`RelationalNode::Distributed`] coordinator plus one fragment per shard
//!    resolved from the live control-plane topology (`FR-CH-101/125/134`);
//! 2. refuses a fragment whose IR version this node does not speak, before any
//!    shard is contacted (`FR-CH-038`);
//! 3. fans the fragments out over `crates/internode` framing, propagating the
//!    caller's principal, namespace and `014` grant bits, and rejects a shard
//!    result that came back from a different tenant or without the required
//!    grant (`FR-CH-126/237`);
//! 4. merges the shard results: union, two-stage aggregate states, ordering,
//!    limit and type unification (`FR-CH-128/132`);
//! 5. propagates cancellation, applies the per-class retry policy and the
//!    shard timeout (`FR-CH-129/130`);
//! 6. either fails the whole statement naming every failed shard or returns an
//!    explicitly marked partial result inside the declared budget
//!    (`FR-CH-131`);
//! 7. routes a `VALUES` insert to the declared shard and waits for the durable
//!    replica acks the configured insert quorum requires (`FR-CH-127/133`).
//!
//! It is not a second executor: a shard runs its fragment through the one
//! [`ColumnarEngine::execute`] path, with the propagated query options.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};
use tokio::sync::Semaphore;
use uuid::Uuid;

use spacestorage_authz::Verb;
use spacestorage_internode::registry;
use spacestorage_internode::{decode_frame, encode_frame, FrameError};
use spacestorage_query::capability::{
    ColumnarCatalog, ColumnarExec, ColumnarOps, ColumnarReadCounters, ColumnarResult, EncodedColumn,
};
use spacestorage_query::clickhouse_settings;
use spacestorage_query::columnar_ir::ColumnarTableInfo;
use spacestorage_query::distributed::{
    check_fragment_versions, distributed_shard_failure, insert_quorum_not_met,
    partial_shard_budget_exceeded, plan_version_error, retry_allowed, route_key, route_values,
    shard_timeout, shard_unavailable, ClusterReplica, ClusterTopology, CoordinatorFragment,
    CoordinatorLimit, CoordinatorOp, CoordinatorSort, DistributedDeclaration, DistributedMerge,
    DistributedNode, Idempotency, ReplicaStatus, ShardFragment, StatementClass,
    DISTRIBUTED_PLAN_VERSION,
};
use spacestorage_query::relational::{
    AggregateNode, ColumnRef, Expr, FilterNode, GroupSets, InsertNode, LiteralValue, Projection,
    ProjectNode, RelationalNode, RelationalPlan, TableSource, TableTarget, ValuesNode,
};
use spacestorage_query::{CancelToken, ExecError, QueryOptions};
use spacestorage_types::ValueDomain;

use crate::engine::ColumnarEngine;
use crate::error::ColumnarError;
use crate::exec::aggregate::distributed_finalize;
use crate::exec::sort;

// ---------------------------------------------------------------------------
// Wire payloads
// ---------------------------------------------------------------------------

/// The caller's authorization context, carried to every shard
/// (`FR-CH-126/237`). The coordinator forwards its own values verbatim; a shard
/// applies them and refuses when they are narrower than the statement.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteAuthContext {
    pub principal: String,
    /// The tenant namespace the caller addressed. A shard serves exactly one
    /// namespace and refuses any other, so a cross-tenant name never resolves.
    pub namespace: String,
    pub database: String,
    /// `014` [`Verb`] bits. A read needs `READ`, a write `WRITE`; a shard never
    /// widens them.
    pub grants: u16,
}

/// One shard fragment request. The plan is the same IR; `plan_version` duplicates
/// `plan.ir_version` so a hand-built payload cannot smuggle a mismatched plan.
/// `query_id` is the coordinator statement id a cancel frame names.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DistributedReadRequest {
    pub plan_version: u16,
    pub shard: u32,
    #[serde(default)]
    pub query_id: String,
    pub plan: RelationalPlan,
    pub auth: RemoteAuthContext,
}

/// One shard response. An error is carried explicitly (`ok: false`) rather than
/// encoded as an empty success (`FR-CH-131`). A write response is only `ok`
/// when the shard's own durable acknowledgement completed (`FR-CH-127`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DistributedShardResponse {
    pub ok: bool,
    #[serde(default)]
    pub error_code: u32,
    #[serde(default)]
    pub error_name: String,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub schema: Vec<(String, ValueDomain)>,
    #[serde(default)]
    pub rows: Vec<Vec<LiteralValue>>,
    #[serde(default)]
    pub parts_read: u64,
    #[serde(default)]
    pub granules_read: u64,
    #[serde(default)]
    pub rows_read: u64,
    #[serde(default)]
    pub bytes_read: u64,
    /// Whether this response belongs to an insert fragment.
    #[serde(default)]
    pub write: bool,
    /// Whether the shard's write reached the declared durability contract.
    #[serde(default)]
    pub durable: bool,
    /// Rows the shard acknowledged; only meaningful with `durable`.
    #[serde(default)]
    pub written_rows: u64,
}

/// A cancel frame body. The shard cancels the in-flight statement with this
/// `query_id`; a shard that never saw the statement simply acknowledges.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DistributedCancel {
    pub query_id: String,
}

// ---------------------------------------------------------------------------
// The transport seam
// ---------------------------------------------------------------------------

/// One reachable shard endpoint. The in-process implementation drives a real
/// [`ColumnarEngine`]; a production implementation wraps the same
/// `encode_frame`/`decode_frame` bytes over a TCP stream, so there is one wire.
/// [`Self::read_frame`] also accepts a `MSG_DISTRIBUTED_CANCEL` frame, which is
/// how a coordinator releases a shard that is still executing (`FR-CH-129`).
#[async_trait]
pub trait ShardEndpoint: Send + Sync {
    /// Send one already-framed request and return the already-framed reply.
    async fn read_frame(&self, request: &[u8]) -> Result<Vec<u8>, ExecError>;
}

/// The set of shard endpoints a coordinator can reach, keyed by control-plane
/// node id. An absent endpoint is a down node (`FR-CH-131`), never a silent
/// skip. Clones share the same map, so a node attached or detached anywhere is
/// visible to every coordinator that holds the fabric.
#[derive(Clone, Default)]
pub struct ClusterFabric {
    endpoints: Arc<RwLock<BTreeMap<Uuid, Arc<dyn ShardEndpoint>>>>,
}

impl ClusterFabric {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn attach(&self, node_id: Uuid, endpoint: Arc<dyn ShardEndpoint>) {
        self.endpoints.write().insert(node_id, endpoint);
    }

    pub fn detach(&self, node_id: Uuid) {
        self.endpoints.write().remove(&node_id);
    }

    pub fn endpoint(&self, node_id: Uuid) -> Option<Arc<dyn ShardEndpoint>> {
        self.endpoints.read().get(&node_id).cloned()
    }

    pub fn len(&self) -> usize {
        self.endpoints.read().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// A one-shot execution gate a gate test can arm on a real shard endpoint. The
/// endpoint signals `started` before it executes the fragment and then waits for
/// `release` **or** a cancel frame, so cancellation and the shard timeout are
/// proven against a fragment that is genuinely in flight.
pub struct ShardPause {
    started: Semaphore,
    release: Semaphore,
    used: AtomicBool,
}

impl ShardPause {
    fn new() -> Self {
        Self {
            started: Semaphore::new(0),
            release: Semaphore::new(0),
            used: AtomicBool::new(false),
        }
    }

    /// Wait until the armed fragment has reached the pause.
    pub async fn started(&self) {
        let _ = self.started.acquire().await;
    }

    /// Let the paused fragment proceed.
    pub fn release(&self) {
        self.release.add_permits(1);
    }

    /// `true` when the fragment was cancelled instead of released.
    async fn wait(&self, cancel: &CancelToken) -> bool {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => true,
            _ = self.release.acquire() => false,
        }
    }
}

/// A shard whose backend is a local [`ColumnarEngine`] and that serves exactly
/// one tenant namespace. It decodes the internode frame, checks the plan version
/// and the propagated principal/grant context, then runs the fragment through
/// the one engine execution path.
pub struct LocalShardEndpoint {
    engine: Arc<ColumnarEngine>,
    /// The one namespace this endpoint serves. A request for another namespace
    /// is `497 ACCESS_DENIED` before any catalog lookup, so a foreign tenant's
    /// table name never even resolves.
    namespace: String,
    node_name: String,
    executions: AtomicU64,
    writes: AtomicU64,
    cancels: AtomicU64,
    last_request: Mutex<Option<DistributedReadRequest>>,
    /// In-flight statement tokens by coordinator `query_id`, so a cancel frame
    /// reaches the execution that is actually running.
    inflight: Mutex<BTreeMap<String, CancelToken>>,
    pause: Mutex<Option<Arc<ShardPause>>>,
}

impl LocalShardEndpoint {
    pub fn new(
        engine: Arc<ColumnarEngine>,
        namespace: impl Into<String>,
        node_name: impl Into<String>,
    ) -> Self {
        Self {
            engine,
            namespace: namespace.into(),
            node_name: node_name.into(),
            executions: AtomicU64::new(0),
            writes: AtomicU64::new(0),
            cancels: AtomicU64::new(0),
            last_request: Mutex::new(None),
            inflight: Mutex::new(BTreeMap::new()),
            pause: Mutex::new(None),
        }
    }

    /// How many requests reached the execution step. A version or auth refusal
    /// happens before this counter moves, which is what "refused before the
    /// shard executes" means in the gate.
    pub fn executions(&self) -> u64 {
        self.executions.load(Ordering::Relaxed)
    }

    /// How many insert fragments reached the execution step.
    pub fn writes(&self) -> u64 {
        self.writes.load(Ordering::Relaxed)
    }

    /// How many cancel frames this shard received.
    pub fn cancels(&self) -> u64 {
        self.cancels.load(Ordering::Relaxed)
    }

    pub fn last_request(&self) -> Option<DistributedReadRequest> {
        self.last_request.lock().clone()
    }

    /// Arm a one-shot pause for the next fragment this endpoint executes.
    pub fn pause_next_execution(&self) -> Arc<ShardPause> {
        let pause = Arc::new(ShardPause::new());
        *self.pause.lock() = Some(Arc::clone(&pause));
        pause
    }
}

/// Remove the in-flight token on every exit path, including a cancelled or
/// timed-out endpoint future that is dropped before it can return.
struct InflightGuard<'a> {
    endpoint: &'a LocalShardEndpoint,
    query_id: String,
}

impl Drop for InflightGuard<'_> {
    fn drop(&mut self) {
        self.endpoint.inflight.lock().remove(&self.query_id);
    }
}

fn frame_error(error: FrameError) -> ExecError {
    ColumnarError::bad_argument("internode_frame", format!("{error}")).into()
}

fn access_denied(detail: impl Into<String>) -> ExecError {
    ColumnarError::refused(497, "access_denied", detail).into()
}

impl LocalShardEndpoint {
    fn refusal_response(error: &ExecError) -> DistributedShardResponse {
        let (code, name) = embedded_error(error);
        DistributedShardResponse {
            ok: false,
            error_code: code,
            error_name: name.to_string(),
            error: Some(error.to_string()),
            schema: Vec::new(),
            rows: Vec::new(),
            parts_read: 0,
            granules_read: 0,
            rows_read: 0,
            bytes_read: 0,
            write: false,
            durable: false,
            written_rows: 0,
        }
    }

    fn acknowledge() -> DistributedShardResponse {
        DistributedShardResponse {
            ok: true,
            error_code: 0,
            error_name: String::new(),
            error: None,
            schema: Vec::new(),
            rows: Vec::new(),
            parts_read: 0,
            granules_read: 0,
            rows_read: 0,
            bytes_read: 0,
            write: false,
            durable: false,
            written_rows: 0,
        }
    }

    /// `FR-CH-020/135/147`: apply one `ON CLUSTER` fragment exactly once per
    /// task id. The shard enforces its own tenant and the caller's `WRITE` grant
    /// before the durable journal or the catalog is touched.
    async fn handle_ddl(&self, payload: &[u8]) -> Result<Vec<u8>, ExecError> {
        let request: spacestorage_query::distributed::DistributedDdlRequest =
            serde_json::from_slice(payload).map_err(|error| {
                ColumnarError::bad_argument("distributed_ddl_request", error.to_string())
            })?;
        let started = std::time::Instant::now();
        if request.namespace != self.namespace {
            return encode_ddl_response(ddl_refusal(
                &access_denied(format!(
                    "shard {} serves namespace {} and refuses {}",
                    self.node_name, self.namespace, request.namespace
                )),
                started,
            ));
        }
        if !Verb::from_bits(request.grants).contains(Verb::WRITE) {
            return encode_ddl_response(ddl_refusal(
                &access_denied(format!(
                    "principal {} lacks WRITE on namespace {}",
                    request.principal, request.namespace
                )),
                started,
            ));
        }
        if !matches!(request.plan.root, RelationalNode::Ddl(_)) {
            return encode_ddl_response(ddl_refusal(
                &ColumnarError::bad_argument(
                    "distributed_ddl",
                    "a distributed DDL fragment must carry a DDL plan",
                )
                .into(),
                started,
            ));
        }
        let outcome = crate::distributed_ddl::apply_local(
            &self.engine,
            request.task_id,
            &request.plan,
        )
        .await;
        let response = match outcome {
            Ok(()) => spacestorage_query::distributed::DistributedDdlResponse {
                ok: true,
                error_code: 0,
                error_name: String::new(),
                error: None,
                query_duration_ms: started.elapsed().as_millis() as u64,
            },
            Err(error) => ddl_refusal(&error, started),
        };
        encode_ddl_response(response)
    }

    fn handle_cancel(&self, payload: &[u8]) -> Result<Vec<u8>, ExecError> {
        let cancel: DistributedCancel = serde_json::from_slice(payload).map_err(|error| {
            ColumnarError::bad_argument("distributed_cancel", error.to_string())
        })?;
        self.cancels.fetch_add(1, Ordering::Relaxed);
        if let Some(token) = self.inflight.lock().get(&cancel.query_id).cloned() {
            token.cancel();
        }
        encode_response(Self::acknowledge())
    }
}

#[async_trait]
impl ShardEndpoint for LocalShardEndpoint {
    async fn read_frame(&self, request: &[u8]) -> Result<Vec<u8>, ExecError> {
        let (frame, used) = decode_frame(request).map_err(frame_error)?;
        if used != request.len() {
            return Err(ColumnarError::bad_argument(
                "internode_frame",
                "trailing bytes after the distributed request frame",
            )
            .into());
        }
        if frame.version != spacestorage_internode::CURRENT_VERSION {
            return Err(ColumnarError::bad_argument(
                "internode_frame",
                format!("internode frame version {} is not current", frame.version),
            )
            .into());
        }
        if frame.msg_type == registry::MSG_DISTRIBUTED_CANCEL {
            return self.handle_cancel(&frame.payload);
        }
        if frame.msg_type == registry::MSG_DISTRIBUTED_DDL {
            return self.handle_ddl(&frame.payload).await;
        }
        if frame.msg_type != registry::MSG_DISTRIBUTED_FRAGMENT {
            return Err(ColumnarError::bad_argument(
                "internode_frame",
                format!("message type {} is not a distributed fragment", frame.msg_type),
            )
            .into());
        }
        let request: DistributedReadRequest = serde_json::from_slice(&frame.payload)
            .map_err(|error| ColumnarError::bad_argument("distributed_request", error.to_string()))?;

        // `FR-CH-038`: a version mismatch never reaches a table.
        if request.plan_version != DISTRIBUTED_PLAN_VERSION
            || request.plan.ir_version != DISTRIBUTED_PLAN_VERSION
        {
            let response = Self::refusal_response(&plan_version_error(
                DISTRIBUTED_PLAN_VERSION,
                request.plan.ir_version,
            ));
            return encode_response(response);
        }

        // `FR-CH-126/237`: the shard enforces its own tenant and the caller's
        // grants. It never executes as a superuser and never widens them.
        if request.auth.namespace != self.namespace {
            let response = Self::refusal_response(&access_denied(format!(
                "shard {} serves namespace {} and refuses {}",
                self.node_name, self.namespace, request.auth.namespace
            )));
            return encode_response(response);
        }
        let write = matches!(request.plan.root, RelationalNode::Insert(_));
        let required = if write { Verb::WRITE } else { Verb::READ };
        if !Verb::from_bits(request.auth.grants).contains(required) {
            let response = Self::refusal_response(&access_denied(format!(
                "principal {} lacks {} on namespace {}",
                request.auth.principal,
                if write { "WRITE" } else { "READ" },
                request.auth.namespace
            )));
            return encode_response(response);
        }

        *self.last_request.lock() = Some(request.clone());

        let cancel = CancelToken::new();
        self.inflight
            .lock()
            .insert(request.query_id.clone(), cancel.clone());
        let _guard = InflightGuard {
            endpoint: self,
            query_id: request.query_id.clone(),
        };

        // `FR-CH-129`: an armed gate proves cancellation/timeout against a
        // fragment that is genuinely in flight. A cancel frame cancels the
        // registered token and this wait returns without executing.
        let pause = self.pause.lock().clone();
        if let Some(pause) = pause {
            if !pause.used.swap(true, Ordering::SeqCst) {
                pause.started.add_permits(1);
                if pause.wait(&cancel).await {
                    return encode_response(Self::refusal_response(&ExecError::Cancelled));
                }
            }
        }

        self.executions.fetch_add(1, Ordering::Relaxed);
        if write {
            self.writes.fetch_add(1, Ordering::Relaxed);
        }

        let mut options = QueryOptions::default();
        options.principal = Some(request.auth.principal.clone());
        options.grants = Some(request.auth.grants);
        // `FR-CH-138`: a shard fragment is detail, never a second billable
        // statement. It is logged for diagnosis with `is_initial_query = 0`.
        options.initial_query = Some(false);
        options.query_text = Some(format!(
            "distributed fragment shard={} {}",
            request.shard, request.plan.table
        ));
        let ctx = ColumnarExec {
            namespace: &request.auth.namespace,
            session: "internode",
            protocol: "clickhouse",
            plan: &request.plan,
            prune: None,
            options: &options,
            cancel: &cancel,
            protocol_format: None,
        };
        let response = match self.engine.execute(ctx).await {
            Ok(result) => match result_to_rows(&result) {
                Ok((schema, rows)) => DistributedShardResponse {
                    ok: true,
                    error_code: 0,
                    error_name: String::new(),
                    error: None,
                    schema,
                    rows,
                    parts_read: result.counters.parts_read,
                    granules_read: result.counters.granules_read,
                    rows_read: result.counters.rows_read,
                    bytes_read: result.counters.bytes_read,
                    write,
                    durable: write,
                    written_rows: if write { result.rows } else { 0 },
                },
                Err(error) => Self::refusal_response(&error),
            },
            Err(error) => Self::refusal_response(&error),
        };
        encode_response(response)
    }
}

fn ddl_refusal(
    error: &ExecError,
    started: std::time::Instant,
) -> spacestorage_query::distributed::DistributedDdlResponse {
    let (code, name) = embedded_error(error);
    spacestorage_query::distributed::DistributedDdlResponse {
        ok: false,
        error_code: code,
        error_name: name.to_string(),
        error: Some(error.to_string()),
        query_duration_ms: started.elapsed().as_millis() as u64,
    }
}

fn encode_ddl_response(
    response: spacestorage_query::distributed::DistributedDdlResponse,
) -> Result<Vec<u8>, ExecError> {
    let payload = serde_json::to_vec(&response)
        .map_err(|error| ColumnarError::bad_argument("distributed_ddl_response", error.to_string()))?;
    Ok(encode_frame(registry::MSG_ACK, &payload))
}

fn encode_response(response: DistributedShardResponse) -> Result<Vec<u8>, ExecError> {
    let payload = serde_json::to_vec(&response)
        .map_err(|error| ColumnarError::bad_argument("distributed_response", error.to_string()))?;
    Ok(encode_frame(registry::MSG_ACK, &payload))
}

/// `clickhouse_code=… name=…` → `(code, name)`, the same vocabulary the handler
/// bridge parses. A plain `ExecError` is the generic `1000`.
fn embedded_error(error: &ExecError) -> (u32, &str) {
    if let ExecError::Msg(message) = error {
        if let Some(rest) = message.strip_prefix("clickhouse_code=") {
            if let Some(code) = rest
                .split_whitespace()
                .next()
                .and_then(|code| code.parse::<u32>().ok())
            {
                let name = message
                    .split("name=")
                    .nth(1)
                    .and_then(|rest| rest.split_whitespace().next())
                    .unwrap_or("poco_exception");
                return (code, name);
            }
        }
    }
    match error {
        ExecError::Cancelled => (394, "QUERY_WAS_CANCELLED"),
        ExecError::Timeout => (159, "TIMEOUT_EXCEEDED"),
        ExecError::QuorumUnsatisfiable => (159, "TIMEOUT_EXCEEDED"),
        ExecError::NotSupported(_) | ExecError::NotSupportedByType { .. } => {
            (48, "NOT_IMPLEMENTED")
        }
        _ => (1000, "poco_exception"),
    }
}

// ---------------------------------------------------------------------------
// Plan expansion
// ---------------------------------------------------------------------------

/// The declaration of a distributed descriptor, or `None` for a normal table.
pub fn declaration_for(info: &ColumnarTableInfo) -> Result<Option<DistributedDeclaration>, ExecError> {
    if !DistributedDeclaration::is_distributed(&info.engine) {
        return Ok(None);
    }
    let args = info.engine_args();
    DistributedDeclaration::from_engine_args(&args)
        .map(Some)
        .map_err(|detail| ColumnarError::bad_argument("distributed_engine_args", detail).into())
}

/// The merge shape and coordinator-only pipeline a plan needs.
struct Split {
    /// The node each shard runs, before the scan is rewritten to the shard-local
    /// table.
    shard_root: RelationalNode,
    merge: DistributedMerge,
    /// Coordinator-only stages, in application order.
    post: Vec<CoordinatorOp>,
}

/// Expand a plan whose one scan names `declaration` into a coordinator node with
/// one fragment per shard. The shard set and health come from `topology`; no
/// shard list is hardcoded.
pub fn expand(
    plan: &RelationalPlan,
    declaration: &DistributedDeclaration,
    topology: &ClusterTopology,
) -> Result<RelationalPlan, ExecError> {
    if plan.ir_version != DISTRIBUTED_PLAN_VERSION {
        return Err(plan_version_error(DISTRIBUTED_PLAN_VERSION, plan.ir_version));
    }
    if topology.shards.is_empty() {
        return Err(ColumnarError::bad_argument(
            "distributed_topology",
            format!("cluster {} has no shards", topology.cluster),
        )
        .into());
    }
    let split = classify(&plan.root)?;
    let source = TableSource::User {
        database: declaration.database.clone(),
        table: declaration.table.clone(),
    };
    let shard_root = rewrite_scan(&split.shard_root, &source)?;
    // `FR-CH-131`: without the opt-in a shard with no ready replica fails the
    // whole statement before any shard is contacted. With the opt-in the shard
    // is recorded so the coordinator can mark the result partial (or refuse
    // when the failed-shard budget is exceeded).
    let skip = clickhouse_settings::skip_unavailable_shards(&plan.settings);
    let mut fragments = Vec::with_capacity(topology.shards.len());
    let mut unavailable_shards = Vec::new();
    for shard in &topology.shards {
        let ready: Vec<ClusterReplica> = shard
            .replicas
            .iter()
            .filter(|replica| replica.status.is_ready())
            .cloned()
            .collect();
        let Some(first) = ready.first().cloned() else {
            if skip {
                unavailable_shards.push(shard.shard);
                continue;
            }
            return Err(shard_unavailable(&topology.cluster, shard.shard));
        };
        fragments.push(ShardFragment {
            shard: shard.shard,
            replica: first,
            replicas: ready,
            plan: RelationalPlan {
                ir_version: plan.ir_version,
                namespace: plan.namespace.clone(),
                database: Some(declaration.database.clone()),
                table: declaration.table.clone(),
                root: shard_root.clone(),
                read_consistency: plan.read_consistency,
                settings: plan.settings.clone(),
            },
        });
    }

    Ok(RelationalPlan {
        ir_version: plan.ir_version,
        namespace: plan.namespace.clone(),
        database: Some(declaration.database.clone()),
        table: declaration.table.clone(),
        root: RelationalNode::Distributed(DistributedNode {
            cluster: declaration.cluster.clone(),
            database: declaration.database.clone(),
            table: declaration.table.clone(),
            sharding_key: declaration.sharding_key.clone(),
            coordinator: CoordinatorFragment {
                merge: split.merge,
                output: Vec::new(),
                post: split.post,
            },
            fragments,
            unavailable_shards,
        }),
        read_consistency: plan.read_consistency,
        settings: plan.settings.clone(),
    })
}

/// Split the coordinator pipeline from the work every shard can do.
fn classify(root: &RelationalNode) -> Result<Split, ExecError> {
    let mut post_rev: Vec<CoordinatorOp> = Vec::new();
    let mut node = root;

    // A hidden-`ORDER BY`-key projection wraps the sort (`FR-CH-010`). It is a
    // coordinator-only drop of the extra output.
    if let RelationalNode::Project(project) = node {
        if positional_projection(&project.items)
            && matches!(
                project.input.as_ref(),
                RelationalNode::Sort(_) | RelationalNode::Limit(_)
            )
        {
            post_rev.push(CoordinatorOp::Project(project.items.clone()));
            node = &project.input;
        }
    }
    match node {
        RelationalNode::Sort(sort) => {
            // A sort above partial shard results is never pushed down: the shard
            // would sort partial states/rows and the global order would be lost.
            post_rev.push(CoordinatorOp::Sort(CoordinatorSort {
                keys: sort.keys.clone(),
                limit: sort.limit,
                offset: sort.offset,
                with_ties: sort.with_ties,
                shards_sorted: false,
            }));
            node = &sort.input;
        }
        RelationalNode::Limit(limit) => {
            post_rev.push(CoordinatorOp::Limit(CoordinatorLimit {
                limit: limit.limit,
                offset: limit.offset,
            }));
            node = &limit.input;
        }
        _ => {}
    }
    post_rev.reverse();

    match node {
        RelationalNode::Aggregate(aggregate) => {
            let (shard_root, coordinator) = split_aggregate(aggregate)?;
            Ok(Split {
                shard_root,
                merge: DistributedMerge::Aggregate(coordinator),
                post: post_rev,
            })
        }
        other => {
            if !union_supported(other) {
                return Err(ColumnarError::not_implemented(
                    "distributed_merge",
                    format!(
                        "{} is outside the distributed union/aggregate shapes",
                        node_name(other)
                    ),
                )
                .into());
            }
            Ok(Split {
                shard_root: other.clone(),
                merge: DistributedMerge::UnionAll,
                post: post_rev,
            })
        }
    }
}

fn positional_projection(items: &[Projection]) -> bool {
    items.iter().all(|item| matches!(item.expr, Expr::Column(_)))
}

/// Build the shard aggregate (states out) and the coordinator aggregate
/// (states in, final values out) for the two-stage protocol (`FR-CH-128`).
fn split_aggregate(node: &AggregateNode) -> Result<(RelationalNode, AggregateNode), ExecError> {
    let refuse = |detail: String| -> ExecError {
        ColumnarError::not_implemented("distributed_merge", detail).into()
    };
    if !matches!(node.sets, GroupSets::None) || node.with_totals {
        return Err(refuse(
            "GROUP BY ROLLUP/CUBE/WITH TOTALS is not merged across shards".into(),
        ));
    }
    let group_width = node.group_by.len();
    let mut shard_calls = Vec::with_capacity(node.aggregates.len());
    let mut merge_calls = Vec::with_capacity(node.aggregates.len());
    for (index, call) in node.aggregates.iter().enumerate() {
        let (base, _, _, state, merge) = crate::exec::aggregate::split_combinator(&call.function);
        if state || merge || call.output_state {
            return Err(refuse(format!(
                "{} already names an aggregate state; a distributed merge needs a base aggregate",
                call.function
            )));
        }
        // The state literal of `argMin`/`argMax` drops the comparison key, so a
        // two-stage merge could pick the wrong value.
        if matches!(base, "argMin" | "argMax") {
            return Err(refuse(format!(
                "{base} cannot be merged from partial states: the comparison key is not in the state"
            )));
        }
        if call.distinct {
            return Err(refuse(format!(
                "{}(DISTINCT) is not merged across shards",
                call.function
            )));
        }
        let mut shard_call = call.clone();
        shard_call.output_state = true;
        shard_calls.push(shard_call);

        let mut merge_call = call.clone();
        merge_call.function = format!("{base}Merge");
        merge_call.args = vec![Expr::Column(ColumnRef {
            relation: None,
            name: format!("state{index}"),
            ordinal: u16::try_from(group_width + index)
                .map_err(|_| refuse("too many distributed aggregates".into()))?,
        })];
        merge_call.distinct = false;
        merge_call.output_state = false;
        merge_calls.push(merge_call);
    }

    let mut shard_outputs = Vec::with_capacity(group_width + node.aggregates.len());
    for position in 0..group_width {
        shard_outputs.push(Projection {
            expr: Expr::GroupKey(
                u16::try_from(position).map_err(|_| refuse("too many group keys".into()))?,
            ),
            alias: None,
        });
    }
    for position in 0..node.aggregates.len() {
        shard_outputs.push(Projection {
            expr: Expr::AggregateRef(
                u16::try_from(position).map_err(|_| refuse("too many aggregates".into()))?,
            ),
            alias: None,
        });
    }

    let shard = RelationalNode::Aggregate(AggregateNode {
        input: node.input.clone(),
        group_by: node.group_by.clone(),
        aggregates: shard_calls,
        outputs: shard_outputs,
        having: None,
        sets: GroupSets::None,
        with_totals: false,
        distinct: false,
    });

    let mut coordinator_group_by = Vec::with_capacity(group_width);
    for (position, expr) in node.group_by.iter().enumerate() {
        let name = match expr {
            Expr::Column(column) => column.name.clone(),
            _ => format!("group{position}"),
        };
        coordinator_group_by.push(Expr::Column(ColumnRef {
            relation: None,
            name,
            ordinal: u16::try_from(position).map_err(|_| refuse("too many group keys".into()))?,
        }));
    }
    let coordinator = AggregateNode {
        input: Box::new(RelationalNode::Values(ValuesNode {
            rows: Vec::new(),
            width: group_width + node.aggregates.len(),
        })),
        group_by: coordinator_group_by,
        aggregates: merge_calls,
        outputs: node.outputs.clone(),
        having: node.having.clone(),
        sets: GroupSets::None,
        with_totals: false,
        distinct: node.distinct,
    };
    Ok((shard, coordinator))
}

fn union_supported(node: &RelationalNode) -> bool {
    match node {
        RelationalNode::Scan(_) | RelationalNode::Values(_) | RelationalNode::TableFunction(_) => true,
        RelationalNode::Filter(filter) => union_supported(&filter.input),
        RelationalNode::Project(project) => union_supported(&project.input),
        _ => false,
    }
}

/// Replace the `Distributed` table scan source with the shard-local table. This
/// is the same plan tree, so a fragment is literally what the shard would plan
/// and run on its own.
fn rewrite_scan(node: &RelationalNode, source: &TableSource) -> Result<RelationalNode, ExecError> {
    Ok(match node {
        RelationalNode::Scan(scan) => {
            let mut scan = scan.clone();
            scan.source = source.clone();
            RelationalNode::Scan(scan)
        }
        RelationalNode::Filter(filter) => RelationalNode::Filter(FilterNode {
            input: Box::new(rewrite_scan(&filter.input, source)?),
            predicate: filter.predicate.clone(),
        }),
        RelationalNode::Project(project) => RelationalNode::Project(ProjectNode {
            input: Box::new(rewrite_scan(&project.input, source)?),
            items: project.items.clone(),
        }),
        RelationalNode::Aggregate(aggregate) => {
            let mut aggregate = aggregate.clone();
            aggregate.input = Box::new(rewrite_scan(&aggregate.input, source)?);
            RelationalNode::Aggregate(aggregate)
        }
        other => {
            return Err(ColumnarError::not_implemented(
                "distributed_fragment",
                format!("{} is outside the distributed fragment shape", node_name(other)),
            )
            .into());
        }
    })
}

fn node_name(node: &RelationalNode) -> &'static str {
    match node {
        RelationalNode::Scan(_) => "Scan",
        RelationalNode::Values(_) => "Values",
        RelationalNode::TableFunction(_) => "TableFunction",
        RelationalNode::Filter(_) => "Filter",
        RelationalNode::ArrayJoin(_) => "ArrayJoin",
        RelationalNode::Project(_) => "Project",
        RelationalNode::Sort(_) => "Sort",
        RelationalNode::Limit(_) => "Limit",
        RelationalNode::Insert(_) => "Insert",
        RelationalNode::Ddl(_) => "Ddl",
        RelationalNode::Explain(_) => "Explain",
        RelationalNode::Join(_) => "Join",
        RelationalNode::Aggregate(_) => "Aggregate",
        RelationalNode::Window(_) => "Window",
        RelationalNode::SetOp(_) => "SetOp",
        RelationalNode::Catalog(_) => "Catalog",
        RelationalNode::Distributed(_) => "Distributed",
    }
}

/// Every `Scan` source in the plan (for the one-table check).
pub fn scan_sources(node: &RelationalNode) -> Vec<TableSource> {
    let mut out = Vec::new();
    fn walk(node: &RelationalNode, out: &mut Vec<TableSource>) {
        match node {
            RelationalNode::Scan(scan) => out.push(scan.source.clone()),
            RelationalNode::Filter(filter) => walk(&filter.input, out),
            RelationalNode::ArrayJoin(join) => walk(&join.input, out),
            RelationalNode::Project(project) => walk(&project.input, out),
            RelationalNode::Sort(sort) => walk(&sort.input, out),
            RelationalNode::Limit(limit) => walk(&limit.input, out),
            RelationalNode::Join(join) => {
                walk(&join.left, out);
                walk(&join.right, out);
            }
            RelationalNode::Aggregate(aggregate) => walk(&aggregate.input, out),
            RelationalNode::Window(window) => walk(&window.input, out),
            RelationalNode::SetOp(setop) => {
                for input in &setop.inputs {
                    walk(input, out);
                }
            }
            RelationalNode::Explain(explain) => walk(&explain.input, out),
            RelationalNode::Insert(insert) => walk(&insert.input, out),
            RelationalNode::Values(_)
            | RelationalNode::TableFunction(_)
            | RelationalNode::Ddl(_)
            | RelationalNode::Catalog(_)
            | RelationalNode::Distributed(_) => {}
        }
    }
    walk(node, &mut out);
    out
}

// ---------------------------------------------------------------------------
// Coordinator execution
// ---------------------------------------------------------------------------

/// One shard that did not answer with usable rows.
struct ShardFailure {
    shard: u32,
    node: String,
    /// True when no replica could be contacted at all, false when a contacted
    /// shard returned an error or timed out.
    unavailable: bool,
    detail: String,
}

/// Execute a coordinator node: check every fragment version up front, fan the
/// fragments out with the caller's auth context, merge the shard results and
/// apply the coordinator-only pipeline.
pub async fn execute(
    engine: &ColumnarEngine,
    ctx: &ColumnarExec<'_>,
    node: &DistributedNode,
) -> Result<ColumnarResult, ExecError> {
    if ctx.cancel.is_cancelled() {
        return Err(ExecError::Cancelled);
    }
    // `FR-CH-038`: nothing is contacted when any fragment is from another IR
    // version.
    check_fragment_versions(node)?;

    let settings = &ctx.plan.settings;
    let skip = clickhouse_settings::skip_unavailable_shards(settings);
    let budget = clickhouse_settings::max_unavailable_shards(settings);
    let timeout_ms = clickhouse_settings::distributed_shard_timeout_ms(settings);
    let retries = clickhouse_settings::distributed_read_retries(settings);
    // `FR-CH-137`: the coordinator keeps at most this many shard requests in
    // flight. Acquiring the permit in fragment order preserves deterministic
    // dispatch and makes a paused/slow shard hold a real, bounded slot instead
    // of letting every fragment start at once.
    let max_in_flight = clickhouse_settings::distributed_max_in_flight_shards(settings);
    let permits = Arc::new(Semaphore::new(max_in_flight));

    let grants = ctx
        .options
        .grants
        .unwrap_or(Verb::IMPLICIT_TENANT.bits());
    let auth = RemoteAuthContext {
        principal: ctx
            .options
            .principal
            .clone()
            .unwrap_or_else(|| ctx.session.to_string()),
        namespace: ctx.namespace.to_string(),
        database: node.database.clone(),
        grants,
    };
    let fabric = engine
        .fabric()
        .ok_or_else(|| ColumnarError::bad_argument("distributed_fabric", "no internode fabric is wired"))?;
    let query_id = Uuid::now_v7().to_string();

    let mut failures: Vec<ShardFailure> = node
        .unavailable_shards
        .iter()
        .map(|shard| ShardFailure {
            shard: *shard,
            node: String::new(),
            unavailable: true,
            detail: format!("shard {shard} has no ready replica"),
        })
        .collect();

    let mut results: Vec<(usize, DistributedShardResponse)> = Vec::new();
    let mut pending = tokio::task::JoinSet::new();
    for (index, fragment) in node.fragments.iter().enumerate() {
        let permit = tokio::select! {
            biased;
            _ = ctx.cancel.cancelled() => {
                cancel_fragments(&fabric, node, &query_id).await;
                pending.abort_all();
                return Err(ExecError::Cancelled);
            }
            permit = Arc::clone(&permits).acquire_owned() => match permit {
                Ok(permit) => permit,
                Err(_) => unreachable!("the permit semaphore is never closed"),
            },
        };
        let fabric = fabric.clone();
        let auth = auth.clone();
        let cancel = ctx.cancel.clone();
        let query_id = query_id.clone();
        let cluster = node.cluster.clone();
        let fragment = fragment.clone();
        let candidates = node.candidates(&fragment);
        pending.spawn(async move {
            // The slot is held for the whole request, including the wait and
            // the response decode.
            let _permit = permit;
            let outcome = read_shard(
                &fabric,
                &cluster,
                &fragment,
                &candidates,
                &auth,
                &query_id,
                &cancel,
                timeout_ms,
                retries,
            )
            .await;
            (index, outcome)
        });
    }

    let expected = pending.len();
    let mut completed = 0usize;
    while completed < expected {
        tokio::select! {
            biased;
            _ = ctx.cancel.cancelled() => {
                cancel_fragments(&fabric, node, &query_id).await;
                pending.abort_all();
                return Err(ExecError::Cancelled);
            }
            joined = pending.join_next() => {
                match joined {
                    Some(Ok((index, Ok(response)))) => {
                        results.push((index, response));
                        completed += 1;
                    }
                    Some(Ok((index, Err(failure)))) => {
                        let _ = index;
                        failures.push(failure);
                        completed += 1;
                    }
                    Some(Err(error)) => {
                        return Err(ColumnarError::bad_argument(
                            "distributed_task",
                            format!("a shard task ended without a result: {error}"),
                        )
                        .into())
                    }
                    None => break,
                }
            }
        }
    }

    if !failures.is_empty() {
        if skip {
            if failures.len() as u64 > budget {
                return Err(partial_shard_budget_exceeded(
                    &node.cluster,
                    budget,
                    &describe_failures(&failures),
                ));
            }
        } else if failures.iter().any(|failure| !failure.unavailable) {
            return Err(distributed_shard_failure(
                &node.cluster,
                &describe_failures(&failures),
            ));
        } else {
            return Err(shard_unavailable(&node.cluster, failures[0].shard));
        }
    }
    let partial = !failures.is_empty();

    // Deterministic merge order: fragment order, never completion order.
    results.sort_by_key(|(index, _)| *index);
    let (schema, mut rows, counters) = unify_results(&results)?;

    let (schema, rows, counters) = match &node.coordinator.merge {
        DistributedMerge::UnionAll => (schema, std::mem::take(&mut rows), counters),
        DistributedMerge::Aggregate(aggregate) => {
            let (data, columns) = distributed_finalize(
                aggregate,
                &schema,
                std::mem::take(&mut rows),
                counters,
                ctx.cancel,
            )
            .map_err(ExecError::from)?;
            let schema = columns
                .iter()
                .map(|meta| (meta.name.clone(), meta.domain.clone()))
                .collect::<Vec<_>>();
            let rows = dataset_rows(&data)?;
            (schema, rows, counters)
        }
    };

    let (schema, rows) = apply_post(&node.coordinator.post, schema, rows)?;

    let mut result = rows_to_result(schema, rows, counters)?;
    if partial {
        result.tag = "select_partial".into();
    }
    Ok(result)
}

/// Describe failed shards for a named error, one entry per shard.
fn describe_failures(failures: &[ShardFailure]) -> String {
    let mut sorted: Vec<&ShardFailure> = failures.iter().collect();
    sorted.sort_by_key(|failure| failure.shard);
    sorted
        .iter()
        .map(|failure| {
            if failure.node.is_empty() {
                format!("{} ({})", failure.shard, failure.detail)
            } else {
                format!("{} node {} ({})", failure.shard, failure.node, failure.detail)
            }
        })
        .collect::<Vec<_>>()
        .join("; ")
}

/// Ask every shard that may still be running to cancel its statement.
async fn cancel_fragments(fabric: &ClusterFabric, node: &DistributedNode, query_id: &str) {
    let nodes: Vec<Uuid> = node
        .fragments
        .iter()
        .map(|fragment| fragment.replica.node_id)
        .collect();
    cancel_nodes(fabric, &nodes, query_id).await;
}

/// Send the one cancel frame to every node that may still be executing the
/// statement, so a cancelled coordinator never leaves remote work running.
async fn cancel_nodes(fabric: &ClusterFabric, nodes: &[Uuid], query_id: &str) {
    let Ok(payload) = serde_json::to_vec(&DistributedCancel {
        query_id: query_id.to_string(),
    }) else {
        return;
    };
    let framed = encode_frame(registry::MSG_DISTRIBUTED_CANCEL, &payload);
    for node_id in nodes {
        if let Some(endpoint) = fabric.endpoint(*node_id) {
            let _ = endpoint.read_frame(&framed).await;
        }
    }
}

enum SendError {
    Timeout,
    Cancelled,
}

/// Send one fragment and bound the wait. On timeout the shard receives a cancel
/// frame before the failure is returned (`FR-CH-129`).
async fn send_fragment(
    endpoint: &dyn ShardEndpoint,
    framed: &[u8],
    cancel: &CancelToken,
    timeout_ms: u64,
    cancel_frame: &[u8],
) -> Result<Result<Vec<u8>, ExecError>, SendError> {
    let request = endpoint.read_frame(framed);
    tokio::pin!(request);
    let deadline = tokio::time::sleep(Duration::from_millis(timeout_ms));
    tokio::pin!(deadline);
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(SendError::Cancelled),
        reply = &mut request => Ok(reply),
        _ = &mut deadline => {
            let _ = endpoint.read_frame(cancel_frame).await;
            Err(SendError::Timeout)
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn read_shard(
    fabric: &ClusterFabric,
    cluster: &str,
    fragment: &ShardFragment,
    candidates: &[ClusterReplica],
    auth: &RemoteAuthContext,
    query_id: &str,
    cancel: &CancelToken,
    timeout_ms: u64,
    retries: u64,
) -> Result<DistributedShardResponse, ShardFailure> {
    // `FR-CH-130`: a read may try another ready replica; the one retry rule is
    // shared with the write path.
    let attempts = if retry_allowed(StatementClass::Read, Idempotency::NonIdempotent) {
        (retries as usize).saturating_add(1)
    } else {
        1
    };
    let request = DistributedReadRequest {
        plan_version: fragment.plan.ir_version,
        shard: fragment.shard,
        query_id: query_id.to_string(),
        plan: fragment.plan.clone(),
        auth: auth.clone(),
    };
    let framed = match serde_json::to_vec(&request)
        .map_err(|error| ColumnarError::bad_argument("distributed_request", error.to_string()))
        .map(|payload| encode_frame(registry::MSG_DISTRIBUTED_FRAGMENT, &payload))
    {
        Ok(framed) => framed,
        Err(error) => {
            return Err(ShardFailure {
                shard: fragment.shard,
                node: fragment.replica.node_name.clone(),
                unavailable: false,
                detail: error.to_string(),
            })
        }
    };
    let cancel_frame = match cancel_frame(query_id) {
        Ok(frame) => frame,
        Err(error) => {
            return Err(ShardFailure {
                shard: fragment.shard,
                node: fragment.replica.node_name.clone(),
                unavailable: false,
                detail: error.to_string(),
            })
        }
    };

    let mut last: Option<ShardFailure> = None;
    for replica in candidates.iter().take(attempts.max(1)) {
        let Some(endpoint) = fabric.endpoint(replica.node_id) else {
            last = Some(ShardFailure {
                shard: fragment.shard,
                node: replica.node_name.clone(),
                unavailable: true,
                detail: shard_unavailable(cluster, fragment.shard).to_string(),
            });
            continue;
        };
        match send_fragment(endpoint.as_ref(), &framed, cancel, timeout_ms, &cancel_frame).await {
            Ok(Ok(reply)) => match decode_response(&reply) {
                Ok(response) if response.ok => return Ok(response),
                Ok(response) => {
                    last = Some(ShardFailure {
                        shard: fragment.shard,
                        node: replica.node_name.clone(),
                        unavailable: false,
                        detail: shard_response_error(cluster, fragment, &response),
                    });
                }
                Err(error) => {
                    last = Some(ShardFailure {
                        shard: fragment.shard,
                        node: replica.node_name.clone(),
                        unavailable: false,
                        detail: shard_context(cluster, fragment.shard, &replica.node_name, error),
                    });
                }
            },
            Ok(Err(error)) => {
                last = Some(ShardFailure {
                    shard: fragment.shard,
                    node: replica.node_name.clone(),
                    unavailable: false,
                    detail: shard_context(cluster, fragment.shard, &replica.node_name, error),
                });
            }
            Err(SendError::Cancelled) => return Err(ShardFailure {
                shard: fragment.shard,
                node: replica.node_name.clone(),
                unavailable: false,
                detail: ExecError::Cancelled.to_string(),
            }),
            Err(SendError::Timeout) => {
                last = Some(ShardFailure {
                    shard: fragment.shard,
                    node: replica.node_name.clone(),
                    unavailable: false,
                    detail: shard_timeout(cluster, fragment.shard, timeout_ms).to_string(),
                });
            }
        }
    }
    Err(last.unwrap_or_else(|| ShardFailure {
        shard: fragment.shard,
        node: String::new(),
        unavailable: true,
        detail: shard_unavailable(cluster, fragment.shard).to_string(),
    }))
}

fn cancel_frame(query_id: &str) -> Result<Vec<u8>, ExecError> {
    let payload = serde_json::to_vec(&DistributedCancel {
        query_id: query_id.to_string(),
    })
    .map_err(|error| ColumnarError::bad_argument("distributed_cancel", error.to_string()))?;
    Ok(encode_frame(registry::MSG_DISTRIBUTED_CANCEL, &payload))
}

fn decode_response(reply: &[u8]) -> Result<DistributedShardResponse, ExecError> {
    let (frame, used) = decode_frame(reply).map_err(frame_error)?;
    if used != reply.len() {
        return Err(ColumnarError::bad_argument(
            "internode_frame",
            "trailing bytes after the distributed reply",
        )
        .into());
    }
    if frame.msg_type != registry::MSG_ACK {
        return Err(ColumnarError::bad_argument(
            "internode_reply",
            format!("message type {} is not an ACK", frame.msg_type),
        )
        .into());
    }
    serde_json::from_slice(&frame.payload)
        .map_err(|error| ColumnarError::bad_argument("distributed_reply", error.to_string()).into())
}

fn shard_context(
    cluster: &str,
    shard: u32,
    node_name: &str,
    error: ExecError,
) -> String {
    let (code, name) = embedded_error(&error);
    format!(
        "clickhouse_code={code} name={name} detail=cluster {cluster} shard {shard} node {node_name}: {error}"
    )
}

fn shard_response_error(
    cluster: &str,
    fragment: &ShardFragment,
    response: &DistributedShardResponse,
) -> String {
    let name = if response.error_name.is_empty() {
        "shard_error"
    } else {
        response.error_name.as_str()
    };
    format!(
        "clickhouse_code={} name={} detail=cluster {cluster} shard {} node {}: {}",
        response.error_code,
        name,
        fragment.shard,
        fragment.replica.node_name,
        response
            .error
            .clone()
            .unwrap_or_else(|| "shard refused the fragment".into())
    )
}

/// Validate every shard schema (`FR-CH-132`), unify the column domains and cast
/// each shard's rows to the unified domains.
fn unify_results(
    results: &[(usize, DistributedShardResponse)],
) -> Result<(Vec<(String, ValueDomain)>, Vec<Vec<LiteralValue>>, ColumnarReadCounters), ExecError> {
    let mut counters = ColumnarReadCounters::default();
    let Some((_, first)) = results.first() else {
        return Ok((Vec::new(), Vec::new(), counters));
    };
    let mut schema = first.schema.clone();
    for (index, response) in results {
        counters.parts_read += response.parts_read;
        counters.granules_read += response.granules_read;
        counters.rows_read += response.rows_read;
        counters.bytes_read += response.bytes_read;
        if *index == first_index(results) {
            continue;
        }
        if response.schema.len() != schema.len() {
            return Err(ColumnarError::type_mismatch(
                "distributed_schema",
                format!(
                    "shard {index} returned {} columns, the first shard returned {}",
                    response.schema.len(),
                    schema.len()
                ),
            )
            .into());
        }
        for (position, (expected, actual)) in schema.iter_mut().zip(&response.schema).enumerate() {
            if expected.0 != actual.0 {
                return Err(ColumnarError::type_mismatch(
                    "distributed_schema",
                    format!(
                        "shard {index} column {position} is named {}, the first shard named {}",
                        actual.0, expected.0
                    ),
                )
                .into());
            }
            expected.1 = spacestorage_query::coerce::implicit_unify(&expected.1, &actual.1)
                .ok_or_else(|| {
                    ColumnarError::type_mismatch(
                        "distributed_schema",
                        format!(
                            "shard {index} column {} is {} where the first shard is {}",
                            actual.0,
                            actual.1.clickhouse_type_name(),
                            expected.1.clickhouse_type_name()
                        ),
                    )
                })?;
        }
    }

    let mut rows = Vec::new();
    for (index, response) in results {
        let _ = index;
        for row in &response.rows {
            if row.len() != schema.len() {
                return Err(ColumnarError::type_mismatch(
                    "distributed_row",
                    format!(
                        "a shard row has {} values, the unified schema has {}",
                        row.len(),
                        schema.len()
                    ),
                )
                .into());
            }
            let mut cast = Vec::with_capacity(row.len());
            for (value, (_, domain)) in row.iter().zip(&schema) {
                cast.push(
                    spacestorage_query::coerce::cast_value(value, domain).map_err(|error| {
                        ColumnarError::type_mismatch(
                            "distributed_schema",
                            format!("cannot unify a shard value: {}", error.message),
                        )
                    })?,
                );
            }
            rows.push(cast);
        }
    }
    Ok((schema, rows, counters))
}

fn first_index(results: &[(usize, DistributedShardResponse)]) -> usize {
    results.first().map(|(index, _)| *index).unwrap_or(0)
}

/// Apply the coordinator-only pipeline to the merged rows (`FR-CH-128`).
fn apply_post(
    post: &[CoordinatorOp],
    mut schema: Vec<(String, ValueDomain)>,
    mut rows: Vec<Vec<LiteralValue>>,
) -> Result<(Vec<(String, ValueDomain)>, Vec<Vec<LiteralValue>>), ExecError> {
    for op in post {
        match op {
            CoordinatorOp::Sort(sort) => sort_rows(&mut rows, sort)?,
            CoordinatorOp::Limit(limit) => {
                let start = usize::try_from(limit.offset).unwrap_or(usize::MAX).min(rows.len());
                let take = usize::try_from(limit.limit).unwrap_or(usize::MAX);
                let end = start.saturating_add(take).min(rows.len());
                rows = rows[start..end].to_vec();
            }
            CoordinatorOp::Project(items) => {
                let mut ordinals = Vec::with_capacity(items.len());
                let mut projected = Vec::with_capacity(items.len());
                for item in items {
                    let Expr::Column(column) = &item.expr else {
                        return Err(ColumnarError::not_implemented(
                            "distributed_merge",
                            "a coordinator projection must reference merged output columns",
                        )
                        .into());
                    };
                    let ordinal = column.ordinal as usize;
                    let (name, domain) = schema
                        .get(ordinal)
                        .cloned()
                        .ok_or_else(|| {
                            ColumnarError::bad_argument(
                                "distributed_merge",
                                format!(
                                    "the coordinator projection references column {ordinal}, the merged schema has {}",
                                    schema.len()
                                ),
                            )
                        })?;
                    ordinals.push(ordinal);
                    projected.push((item.alias.clone().unwrap_or(name), domain));
                }
                rows = rows
                    .iter()
                    .map(|row| {
                        ordinals
                            .iter()
                            .map(|ordinal| row[*ordinal].clone())
                            .collect::<Vec<_>>()
                    })
                    .collect();
                schema = projected;
            }
        }
    }
    Ok((schema, rows))
}

/// Sort the merged rows by positional key values, then apply the top-N window.
fn sort_rows(rows: &mut Vec<Vec<LiteralValue>>, sort: &CoordinatorSort) -> Result<(), ExecError> {
    let mut ordinals = Vec::with_capacity(sort.keys.len());
    for key in &sort.keys {
        let Expr::Column(column) = &key.expr else {
            return Err(ColumnarError::not_implemented(
                "distributed_merge",
                "a coordinator sort key must reference a merged output column",
            )
            .into());
        };
        ordinals.push(column.ordinal as usize);
    }
    let keys: Vec<Vec<LiteralValue>> = rows
        .iter()
        .map(|row| {
            ordinals
                .iter()
                .map(|ordinal| row.get(*ordinal).cloned().unwrap_or(LiteralValue::Null))
                .collect()
        })
        .collect();
    let mut indices: Vec<usize> = (0..rows.len()).collect();
    indices.sort_by(|left, right| {
        sort::compare_rows(&keys[*left], &keys[*right], &sort.keys)
            .then_with(|| left.cmp(right))
    });
    let limit = sort.limit.map(|limit| limit as usize).unwrap_or(usize::MAX);
    let offset = sort.offset as usize;
    let end = offset.saturating_add(limit);
    let mut kept: Vec<usize> = Vec::new();
    for (position, index) in indices.iter().enumerate() {
        if position < offset {
            continue;
        }
        if position < end {
            kept.push(*index);
            continue;
        }
        if sort.with_ties {
            if let Some(last) = kept.last() {
                if sort::compare_rows(&keys[*last], &keys[*index], &sort.keys)
                    == std::cmp::Ordering::Equal
                {
                    kept.push(*index);
                    continue;
                }
            }
        }
        break;
    }
    *rows = kept.iter().map(|index| rows[*index].clone()).collect();
    Ok(())
}

fn dataset_rows(data: &crate::exec::DataSet) -> Result<Vec<Vec<LiteralValue>>, ExecError> {
    let width = data.columns.keys().next_back().map(|ordinal| *ordinal as usize + 1).unwrap_or(0);
    let mut rows = Vec::with_capacity(data.rows);
    for index in 0..data.rows {
        let mut row = Vec::with_capacity(width);
        for ordinal in 0..width {
            let column = data.columns.get(&(ordinal as u16)).ok_or_else(|| {
                ColumnarError::bad_argument(
                    "distributed_merge",
                    format!("the merged result has no column {ordinal}"),
                )
            })?;
            row.push(column.get(index).cloned().ok_or_else(|| {
                ColumnarError::bad_argument(
                    "distributed_merge",
                    format!("the merged column {ordinal} is shorter than row {index}"),
                )
            })?);
        }
        rows.push(row);
    }
    Ok(rows)
}

fn rows_to_result(
    schema: Vec<(String, ValueDomain)>,
    rows: Vec<Vec<LiteralValue>>,
    counters: ColumnarReadCounters,
) -> Result<ColumnarResult, ExecError> {
    let width = schema.len();
    for (index, row) in rows.iter().enumerate() {
        if row.len() != width {
            return Err(ColumnarError::type_mismatch(
                "distributed_row",
                format!("row {index} has {} values, the schema has {width}", row.len()),
            )
            .into());
        }
    }
    let mut batches = Vec::new();
    if !schema.is_empty() {
        let mut columns = Vec::with_capacity(width);
        for (position, (_, domain)) in schema.iter().enumerate() {
            let values: Vec<LiteralValue> = rows
                .iter()
                .map(|row| row[position].clone())
                .collect();
            let encoded = crate::plain::encode_column_data(domain, &values)?;
            columns.push(EncodedColumn {
                ordinal: position as u16,
                domain: domain.clone(),
                plain: encoded.plain,
                nulls: encoded.nulls,
            });
        }
        batches.push(spacestorage_query::capability::ColumnBatch {
            rows: rows.len() as u32,
            columns,
        });
    }
    Ok(ColumnarResult {
        schema: schema
            .into_iter()
            .map(|(name, domain)| spacestorage_query::capability::ColumnMeta {
                name,
                domain,
                nullable: false,
            })
            .collect(),
        batches,
        tag: "select".into(),
        rows: rows.len() as u64,
        counters,
    })
}

/// A shard result as typed rows. Used on the shard side to put the engine's
/// [`ColumnarResult`] on the wire without a second execution path.
pub fn result_to_rows(
    result: &ColumnarResult,
) -> Result<(Vec<(String, ValueDomain)>, Vec<Vec<LiteralValue>>), ExecError> {
    let schema: Vec<(String, ValueDomain)> = result
        .schema
        .iter()
        .map(|meta| (meta.name.clone(), meta.domain.clone()))
        .collect();
    let mut columns: Vec<Vec<LiteralValue>> = vec![Vec::new(); schema.len()];
    let mut row_count = 0usize;
    for batch in &result.batches {
        for (position, column) in batch.columns.iter().enumerate() {
            let values = crate::format::decode_batch_column(column, batch.rows as usize)
                .map_err(|error| {
                    ColumnarError::Format {
                        what: "distributed_column".into(),
                        detail: error.to_string(),
                    }
                })?;
            if let Some(target) = columns.get_mut(position) {
                target.extend(values);
            }
        }
        row_count += batch.rows as usize;
    }
    let mut rows = Vec::with_capacity(row_count);
    for index in 0..row_count {
        rows.push(
            columns
                .iter()
                .map(|column| {
                    column.get(index).cloned().ok_or_else(|| {
                        ColumnarError::Format {
                            what: "distributed_column".into(),
                            detail: format!("column is shorter than row {index}"),
                        }
                    })
                })
                .collect::<Result<Vec<_>, _>>()?,
        );
    }
    Ok((schema, rows))
}

// ---------------------------------------------------------------------------
// Remote insert (`T179`)
// ---------------------------------------------------------------------------

/// Execute `INSERT INTO <Distributed> VALUES …`: route every row to its shard,
/// send one insert fragment per touched shard and only report success once every
/// shard returned the durable acks the configured insert quorum requires.
pub async fn execute_insert(
    engine: &ColumnarEngine,
    plan: &RelationalPlan,
    insert: &InsertNode,
    descriptor: &ColumnarTableInfo,
    cancel: &CancelToken,
) -> Result<ColumnarResult, ExecError> {
    if cancel.is_cancelled() {
        return Err(ExecError::Cancelled);
    }
    let declaration = declaration_for(descriptor)?.ok_or_else(|| {
        ColumnarError::bad_argument("distributed_insert", "the target is not a Distributed table")
    })?;
    let topology = ColumnarCatalog::cluster_topology(engine, &declaration.cluster)?;
    if topology.shards.is_empty() {
        return Err(ColumnarError::bad_argument(
            "distributed_topology",
            format!("cluster {} has no shards", topology.cluster),
        )
        .into());
    }
    let RelationalNode::Values(values) = insert.input.as_ref() else {
        return Err(ColumnarError::not_implemented(
            "distributed_insert",
            "INSERT ... SELECT into a Distributed table needs the replicated write identity (T183)",
        )
        .into());
    };

    // Evaluate every VALUES cell once; the shard receives typed literals.
    let mut provided: Vec<Vec<LiteralValue>> = Vec::with_capacity(values.rows.len());
    for row in &values.rows {
        let mut typed = Vec::with_capacity(row.len());
        for expr in row {
            typed.push(crate::exec::insert::constant_value(expr).map_err(ExecError::from)?);
        }
        provided.push(typed);
    }

    let key_position = sharding_key_position(descriptor, insert, &declaration)?;
    let mut routed: BTreeMap<u32, Vec<Vec<Expr>>> = BTreeMap::new();
    for row in provided {
        let shard = match key_position {
            Some(position) => route_key(
                &topology,
                row.get(position).ok_or_else(|| {
                    ColumnarError::bad_argument(
                        "distributed_insert",
                        "the sharding-key column is missing from the values row",
                    )
                })?,
            ),
            None => route_values(&topology, &row),
        }
        .ok_or_else(|| {
            ColumnarError::bad_argument(
                "distributed_topology",
                format!("cluster {} has no shard to route to", topology.cluster),
            )
        })?;
        routed
            .entry(shard)
            .or_default()
            .push(row.into_iter().map(Expr::Literal).collect());
    }
    if routed.is_empty() {
        return Ok(ColumnarResult {
            schema: Vec::new(),
            batches: Vec::new(),
            tag: "insert".into(),
            rows: 0,
            counters: Default::default(),
        });
    }

    let quorum = clickhouse_settings::insert_quorum(&plan.settings);
    let timeout_ms = clickhouse_settings::distributed_shard_timeout_ms(&plan.settings);

    // `FR-CH-127`: a quorum above the ready replica count of a shard that will
    // receive rows is refused before anything is written — never downgraded.
    let mut short: Vec<String> = Vec::new();
    for shard in routed.keys() {
        let ready = ready_replicas(&topology, *shard);
        if (quorum as usize) > ready.len() {
            short.push(format!(
                "{shard} (ready={} required={quorum})",
                ready.len()
            ));
        }
    }
    if !short.is_empty() {
        return Err(insert_quorum_not_met(
            &topology.cluster,
            quorum as usize,
            0,
            &short.join("; "),
        ));
    }

    let fabric = engine
        .fabric()
        .ok_or_else(|| ColumnarError::bad_argument("distributed_fabric", "no internode fabric is wired"))?;
    let query_id = Uuid::now_v7().to_string();
    let cancel_frame = cancel_frame(&query_id)?;
    let grants = Verb::IMPLICIT_TENANT.bits();
    let namespace = plan.namespace.clone();
    let mut durable_acks = 0usize;
    let mut written = 0u64;
    let mut failed: Vec<String> = Vec::new();
    // Every node this insert contacted, so a cancel reaches in-flight writes.
    let mut contacted: Vec<Uuid> = Vec::new();

    for (shard, rows) in routed {
        let width = rows.first().map(Vec::len).unwrap_or(insert.columns.len());
        let fragment = RelationalPlan {
            ir_version: plan.ir_version,
            namespace: namespace.clone(),
            database: Some(declaration.database.clone()),
            table: declaration.table.clone(),
            root: RelationalNode::Insert(InsertNode {
                target: TableTarget {
                    database: declaration.database.clone(),
                    table: declaration.table.clone(),
                },
                columns: insert.columns.clone(),
                input: Box::new(RelationalNode::Values(ValuesNode { rows, width })),
            }),
            read_consistency: plan.read_consistency,
            settings: plan.settings.clone(),
        };
        let request = DistributedReadRequest {
            plan_version: fragment.ir_version,
            shard,
            query_id: query_id.clone(),
            plan: fragment,
            auth: RemoteAuthContext {
                principal: "internode".into(),
                namespace: namespace.clone(),
                database: declaration.database.clone(),
                grants,
            },
        };
        let framed = serde_json::to_vec(&request)
            .map_err(|error| ColumnarError::bad_argument("distributed_request", error.to_string()))
            .map(|payload| encode_frame(registry::MSG_DISTRIBUTED_FRAGMENT, &payload))?;
        let rows_in_shard = rows_len(&request.plan);
        let mut shard_durable = 0usize;
        // `FR-CH-127`: the quorum is a per-shard durable acknowledgement count.
        // Writing the same row to `quorum` **distinct replicas** is the
        // replication fan-out, not a retry — each replica is an independent
        // copy, so the row appears once in each and never twice in one.
        // `FR-CH-130`: W4 inserts are not idempotent, so a replica that may
        // already hold the row is never re-sent; exactly these `quorum`
        // replicas are tried and no more.
        let replicas = ready_replicas(&topology, shard);
        for replica in replicas.iter().take(quorum as usize) {
            if cancel.is_cancelled() {
                cancel_nodes(&fabric, &contacted, &query_id).await;
                return Err(ExecError::Cancelled);
            }
            let Some(endpoint) = fabric.endpoint(replica.node_id) else {
                failed.push(format!("{shard} node {} (not reachable)", replica.node_name));
                continue;
            };
            contacted.push(replica.node_id);
            match send_fragment(endpoint.as_ref(), &framed, cancel, timeout_ms, &cancel_frame).await {
                Ok(Ok(reply)) => match decode_response(&reply) {
                    Ok(response) if response.ok && response.durable => {
                        shard_durable += 1;
                        let _ = response.written_rows;
                    }
                    Ok(response) => failed.push(format!(
                        "{shard} node {} ({})",
                        replica.node_name,
                        response
                            .error
                            .unwrap_or_else(|| "no durable acknowledgement".into())
                    )),
                    Err(error) => failed.push(format!(
                        "{shard} node {} ({})",
                        replica.node_name,
                        shard_context(&topology.cluster, shard, &replica.node_name, error)
                    )),
                },
                Ok(Err(error)) => failed.push(format!(
                    "{shard} node {} ({})",
                    replica.node_name,
                    shard_context(&topology.cluster, shard, &replica.node_name, error)
                )),
                Err(SendError::Cancelled) => {
                    cancel_nodes(&fabric, &contacted, &query_id).await;
                    return Err(ExecError::Cancelled);
                }
                Err(SendError::Timeout) => failed.push(format!(
                    "{shard} node {} ({})",
                    replica.node_name,
                    shard_timeout(&topology.cluster, shard, timeout_ms)
                )),
            }
        }
        if shard_durable < quorum as usize {
            failed.push(format!(
                "{shard} (durable_acks={shard_durable} required={quorum})"
            ));
        } else {
            durable_acks += shard_durable;
            written += rows_in_shard as u64;
        }
    }

    if !failed.is_empty() {
        return Err(insert_quorum_not_met(
            &topology.cluster,
            quorum as usize,
            durable_acks,
            &failed.join("; "),
        ));
    }
    Ok(ColumnarResult {
        schema: Vec::new(),
        batches: Vec::new(),
        tag: "insert".into(),
        rows: written,
        counters: Default::default(),
    })
}

fn rows_len(plan: &RelationalPlan) -> usize {
    match &plan.root {
        RelationalNode::Insert(insert) => match insert.input.as_ref() {
            RelationalNode::Values(values) => values.rows.len(),
            _ => 0,
        },
        _ => 0,
    }
}

fn ready_replicas(topology: &ClusterTopology, shard: u32) -> Vec<ClusterReplica> {
    topology
        .shards
        .iter()
        .find(|candidate| candidate.shard == shard)
        .map(|candidate| {
            candidate
                .replicas
                .iter()
                .filter(|replica| replica.status == ReplicaStatus::Ready)
                .cloned()
                .collect()
        })
        .unwrap_or_default()
}

/// Resolve the sharding-key column position among the insert's named columns.
fn sharding_key_position(
    descriptor: &ColumnarTableInfo,
    insert: &InsertNode,
    declaration: &DistributedDeclaration,
) -> Result<Option<usize>, ExecError> {
    let Some(key) = &declaration.sharding_key else {
        return Ok(None);
    };
    let column = descriptor
        .columns
        .iter()
        .find(|column| column.name.eq_ignore_ascii_case(key))
        .ok_or_else(|| {
            ColumnarError::bad_argument(
                "distributed_sharding_key",
                format!("sharding key {key} is not a column of {}", descriptor.name),
            )
        })?;
    insert
        .columns
        .iter()
        .position(|named| named.ordinal == column.ordinal)
        .map(Some)
        .ok_or_else(|| {
            ColumnarError::bad_argument(
                "distributed_sharding_key",
                format!("sharding key {key} is not in the INSERT column list"),
            )
            .into()
        })
}
