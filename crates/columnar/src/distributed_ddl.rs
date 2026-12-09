//! `ON CLUSTER` DDL coordinated by the control plane (`025` W4 T188,
//! `FR-CH-020/135/136/147/211`).
//!
//! The handler never fans a DDL statement out itself. It lowers one relational
//! plan and sets [`spacestorage_query::relational::DdlNode::on_cluster`]; this
//! module then:
//!
//! 1. resolves the declared cluster from the **live** control-plane topology
//!    (`36` for an undeclared cluster, before any shard is contacted);
//! 2. records one durable task with one entry per target host in the
//!    control-plane cluster log (`FR-CH-135`);
//! 3. sends exactly one `MSG_DISTRIBUTED_DDL` frame per target over the one
//!    internode transport, carrying the same relational DDL IR the coordinator
//!    lowered;
//! 4. records every per-host outcome (`queued → active → finished|failed`) in
//!    the same log, which is what `system.distributed_ddl_queue` renders;
//! 5. leaves the rest of the task untouched when a host fails, so the queue is
//!    the honest record of a partial rollout.
//!
//! A shard applies the plan through the ordinary local DDL executor and records
//! the task id in a durable journal (`ddl/applied.jsonl`, `fsync`ed on the
//! blocking seam). Replaying the same task id is a no-op, so a coordinator retry
//! or a node restart never executes the same DDL twice.

use std::collections::BTreeSet;
use std::path::Path;
use std::time::{Duration, Instant};

use spacestorage_internode::registry;
use spacestorage_internode::{decode_frame, encode_frame};
use spacestorage_query::capability::{ColumnarExec, ColumnarResult};
use spacestorage_query::clickhouse_settings;
use spacestorage_query::distributed::{
    distributed_ddl_failed, distributed_ddl_refusal, unknown_cluster, ClusterTopology,
    DdlTaskStatus, DistributedDdlRequest, DistributedDdlResponse, DistributedDdlShardUpdate,
    DistributedDdlShardView, DistributedDdlTaskView, ReplicationDeclaration,
};
use spacestorage_query::relational::{DdlNode, DdlOp, RelationalNode, RelationalPlan};
use spacestorage_query::{CancelToken, ExecError};
use spacestorage_storage::blocking::offload;
use uuid::Uuid;

use crate::engine::ColumnarEngine;
use crate::error::ColumnarError;

/// The blocking-seam site name for the shard's applied-task journal.
pub const DDL_APPLIED_SITE: &str = "columnar_distributed_ddl_journal";
/// The journal file, relative to the engine root.
const APPLIED_FILE: &str = "ddl/applied.jsonl";

fn done(tag: &str) -> ColumnarResult {
    ColumnarResult {
        schema: Vec::new(),
        batches: Vec::new(),
        tag: tag.into(),
        rows: 0,
        counters: Default::default(),
    }
}

/// Execute `ON CLUSTER` DDL on the coordinator.
pub async fn execute(
    engine: &ColumnarEngine,
    ctx: &ColumnarExec<'_>,
    ddl: &DdlNode,
) -> Result<ColumnarResult, ExecError> {
    if ctx.cancel.is_cancelled() {
        return Err(ExecError::Cancelled);
    }
    let cluster = ddl.on_cluster.clone().ok_or_else(|| {
        ColumnarError::bad_argument(
            "distributed_ddl",
            "the DDL node has no ON CLUSTER directive",
        )
    })?;
    let source = engine.topology_source().ok_or_else(|| {
        distributed_ddl_refusal(
            "distributed_ddl_unavailable",
            "this node has no control-plane topology",
        )
    })?;
    // `FR-CH-020/135`: an undeclared cluster is `36` before any queue write or
    // shard contact. No hardcoded shard list, no handler-side loop.
    let topology = source.topology(&cluster)?;
    let fabric = engine.fabric().ok_or_else(|| {
        ColumnarError::bad_argument(
            "distributed_ddl_fabric",
            "no internode fabric is wired",
        )
    })?;
    let query = ctx.options.query_text.clone().unwrap_or_default();
    let namespace = ctx.namespace.to_string();
    let principal = ctx
        .options
        .principal
        .clone()
        .unwrap_or_else(|| ctx.session.to_string());
    let grants = ctx
        .options
        .grants
        .unwrap_or(spacestorage_authz::Verb::IMPLICIT_TENANT.bits());
    let timeout_ms = clickhouse_settings::distributed_shard_timeout_ms(&ctx.plan.settings);
    let task_id = Uuid::now_v7();

    let targets = targets_for(&topology, replicated_ddl(ddl));
    if targets.is_empty() {
        return Err(unknown_cluster(&cluster));
    }
    let host_label = engine
        .node_id()
        .map(|id| id.to_string())
        .unwrap_or_else(|| "local".into());
    let task = DistributedDdlTaskView {
        task_id,
        namespace: namespace.clone(),
        cluster: cluster.clone(),
        query,
        initiator_host: host_label,
        query_create_time_ms: now_ms(),
        shards: targets
            .iter()
            .enumerate()
            .map(|(index, target)| DistributedDdlShardView {
                entry: index as u64 + 1,
                host: target.host.clone(),
                node_id: target.node_id,
                shard: target.shard,
                replica: target.replica.clone(),
                status: DdlTaskStatus::Queued,
                exception_code: 0,
                exception_text: String::new(),
                query_duration_ms: 0,
            })
            .collect(),
    };
    // `FR-CH-135`: the task is durable before a shard is contacted. A control
    // plane that cannot record it means the statement did not happen.
    source.create_distributed_ddl(task.clone()).await?;

    let mut failures: Vec<String> = Vec::new();
    for (index, target) in targets.iter().enumerate() {
        if ctx.cancel.is_cancelled() {
            return Err(ExecError::Cancelled);
        }
        let entry = index as u64 + 1;
        let started = Instant::now();
        source
            .update_distributed_ddl_shard(DistributedDdlShardUpdate {
                task_id,
                entry,
                status: DdlTaskStatus::Active,
                exception_code: 0,
                exception_text: String::new(),
                query_duration_ms: 0,
            })
            .await?;

        let outcome = dispatch_one(
            &fabric,
            &ctx.plan,
            &namespace,
            &principal,
            grants,
            task_id,
            target,
            timeout_ms,
        )
        .await;
        let elapsed = started.elapsed().as_millis() as u64;

        let update = match outcome {
            Ok(response) if response.ok => DistributedDdlShardUpdate {
                task_id,
                entry,
                status: DdlTaskStatus::Finished,
                exception_code: 0,
                exception_text: String::new(),
                query_duration_ms: response.query_duration_ms.max(elapsed),
            },
            Ok(response) => {
                let code = response.error_code;
                let text = response
                    .error
                    .clone()
                    .unwrap_or_else(|| response.error_name.clone());
                failures.push(format!("{} ({text})", target.host));
                DistributedDdlShardUpdate {
                    task_id,
                    entry,
                    status: DdlTaskStatus::Failed,
                    exception_code: code,
                    exception_text: text,
                    query_duration_ms: response.query_duration_ms.max(elapsed),
                }
            }
            Err(error) => {
                let (code, name) = embedded_error(&error);
                let text = error.to_string();
                failures.push(format!("{} ({name}: {text})", target.host));
                DistributedDdlShardUpdate {
                    task_id,
                    entry,
                    status: DdlTaskStatus::Failed,
                    exception_code: code,
                    exception_text: text,
                    query_duration_ms: elapsed,
                }
            }
        };
        source.update_distributed_ddl_shard(update).await?;
    }

    if !failures.is_empty() {
        return Err(distributed_ddl_failed(&cluster, &failures.join("; ")));
    }
    Ok(done("distributed_ddl"))
}

/// One target host of one `ON CLUSTER` statement.
struct Target {
    host: String,
    node_id: Uuid,
    shard: u32,
    replica: String,
}

/// The hosts one `ON CLUSTER` statement reaches.
///
/// A replicated-engine declaration must reach **every** ready replica of every
/// shard, because each replica joins the same replication group. Any other DDL
/// reaches one ready replica per shard (the first by replica name), which is the
/// ClickHouse default for non-replicated cluster DDL. A shard with no ready
/// replica still gets one failed row: it is part of the requested cluster and
/// hiding it would make the queue lie.
fn targets_for(topology: &ClusterTopology, replicated: bool) -> Vec<Target> {
    let mut targets = Vec::new();
    let mut shards: Vec<_> = topology.shards.iter().collect();
    shards.sort_by_key(|shard| shard.shard);
    for shard in shards {
        let mut replicas: Vec<_> = shard
            .replicas
            .iter()
            .filter(|replica| replica.status.is_ready())
            .collect();
        replicas.sort_by(|left, right| left.node_name.cmp(&right.node_name));
        if replicated {
            for replica in replicas {
                targets.push(Target {
                    host: replica.node_name.clone(),
                    node_id: replica.node_id,
                    shard: shard.shard,
                    replica: replica.node_name.clone(),
                });
            }
        } else if let Some(replica) = replicas.first() {
            targets.push(Target {
                host: replica.node_name.clone(),
                node_id: replica.node_id,
                shard: shard.shard,
                replica: replica.node_name.clone(),
            });
        }
        if !targets.iter().any(|target| target.shard == shard.shard) {
            let declared = shard
                .replicas
                .iter()
                .min_by(|left, right| left.node_name.cmp(&right.node_name));
            targets.push(Target {
                host: declared
                    .map(|replica| replica.node_name.clone())
                    .unwrap_or_else(|| format!("shard-{}", shard.shard)),
                node_id: declared.map(|replica| replica.node_id).unwrap_or(Uuid::nil()),
                shard: shard.shard,
                replica: declared
                    .map(|replica| replica.node_name.clone())
                    .unwrap_or_default(),
            });
        }
    }
    targets
}

/// Whether the DDL creates/alters a `Replicated*` table and therefore must run
/// on every replica of every shard (`FR-CH-147`).
fn replicated_ddl(ddl: &DdlNode) -> bool {
    let info = match &ddl.op {
        DdlOp::Create { info, .. } => info,
        DdlOp::Alter { info, .. } => info,
        _ => return false,
    };
    ReplicationDeclaration::parse(&info.engine, &info.engine_args())
        .ok()
        .flatten()
        .is_some()
}

#[allow(clippy::too_many_arguments)]
async fn dispatch_one(
    fabric: &crate::distributed::ClusterFabric,
    plan: &RelationalPlan,
    namespace: &str,
    principal: &str,
    grants: u16,
    task_id: Uuid,
    target: &Target,
    timeout_ms: u64,
) -> Result<DistributedDdlResponse, ExecError> {
    let Some(endpoint) = fabric.endpoint(target.node_id) else {
        return Err(distributed_ddl_refusal(
            "shard_unavailable",
            format!("{} is not reachable", target.host),
        ));
    };
    let mut shard_plan = plan.clone();
    if let RelationalNode::Ddl(ddl) = &mut shard_plan.root {
        ddl.on_cluster = None;
        substitute_engine_macros(ddl, target.shard, &target.replica);
    }
    let request = DistributedDdlRequest {
        task_id,
        namespace: namespace.to_string(),
        principal: principal.to_string(),
        grants,
        shard: target.shard,
        replica: target.replica.clone(),
        plan: shard_plan,
    };
    let payload = serde_json::to_vec(&request)
        .map_err(|error| ColumnarError::bad_argument("distributed_ddl_request", error.to_string()))?;
    let framed = encode_frame(registry::MSG_DISTRIBUTED_DDL, &payload);
    let reply = tokio::time::timeout(
        Duration::from_millis(timeout_ms),
        endpoint.read_frame(&framed),
    )
    .await
    .map_err(|_| {
        distributed_ddl_refusal(
            "distributed_ddl_timeout",
            format!(
                "{} did not finish the DDL within {timeout_ms} ms",
                target.host
            ),
        )
    })??;
    decode_ddl_response(&reply)
}

/// `{shard}` / `{replica}` are expanded per target before the shard applies the
/// declaration (`FR-CH-147`). `{database}` / `{table}` are expanded by the
/// shard's own replication registration; only the target-local macros need the
/// coordinator's topology.
fn substitute_engine_macros(ddl: &mut DdlNode, shard: u32, replica: &str) {
    let info = match &mut ddl.op {
        DdlOp::Create { info, .. } => info,
        DdlOp::Alter { info, .. } => info,
        _ => return,
    };
    let mut args = info.engine_args();
    let mut changed = false;
    for arg in &mut args {
        let expanded = arg
            .replace("{shard}", &shard.to_string())
            .replace("{replica}", replica);
        if expanded != *arg {
            *arg = expanded;
            changed = true;
        }
    }
    if changed {
        info.set_engine_args(&args);
    }
}

fn decode_ddl_response(reply: &[u8]) -> Result<DistributedDdlResponse, ExecError> {
    let (frame, used) = decode_frame(reply).map_err(|error| {
        ColumnarError::bad_argument("internode_frame", error.to_string())
    })?;
    if used != reply.len() {
        return Err(ColumnarError::bad_argument(
            "internode_frame",
            "trailing bytes after the distributed DDL reply",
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
    serde_json::from_slice(&frame.payload).map_err(|error| {
        ColumnarError::bad_argument("distributed_ddl_response", error.to_string()).into()
    })
}

/// Apply one `ON CLUSTER` DDL plan on a shard, exactly once per task id.
pub async fn apply_local(
    engine: &ColumnarEngine,
    task_id: Uuid,
    plan: &RelationalPlan,
) -> Result<(), ExecError> {
    let path = engine.root().join(APPLIED_FILE);
    if applied_contains(engine, &path, task_id).await? {
        return Ok(());
    }
    let local = plan.clone();
    let mut ddl = match &local.root {
        RelationalNode::Ddl(ddl) => ddl.clone(),
        _ => {
            return Err(ColumnarError::bad_argument(
                "distributed_ddl",
                "a distributed DDL fragment must carry a DDL plan",
            )
            .into());
        }
    };
    ddl.on_cluster = None;
    rebind_local_identities(engine, &local.namespace, &mut ddl);
    crate::exec::ddl::execute(engine, &local, &ddl, &CancelToken::new()).await?;
    append_applied(engine, &path, task_id).await
}

/// A `table_id` is a per-node identity: every shard's `CREATE` mints its own
/// descriptor. `RENAME TABLE` / `EXCHANGE TABLES` verify the source id against
/// the local catalog, so a fragment lowered on the coordinator carries foreign
/// ids. Rebind each named source to this node's descriptor before executing; a
/// name that is not here stays unresolved and the ordinary `60` refusal applies.
fn rebind_local_identities(engine: &ColumnarEngine, namespace: &str, ddl: &mut DdlNode) {
    fn rebind(
        engine: &ColumnarEngine,
        namespace: &str,
        identity: &mut spacestorage_query::relational::TableIdentity,
    ) {
        if let Ok(info) = engine.catalog().lookup(
            namespace,
            Some(identity.database.as_str()),
            &identity.table,
        ) {
            identity.table_id = info.table_id;
        }
    }
    match &mut ddl.op {
        DdlOp::RenameTables { pairs } => {
            for pair in pairs {
                rebind(engine, namespace, &mut pair.from);
            }
        }
        DdlOp::ExchangeTables { first, second } => {
            rebind(engine, namespace, first);
            rebind(engine, namespace, second);
        }
        _ => {}
    }
}

async fn applied_contains(
    engine: &ColumnarEngine,
    path: &Path,
    task_id: Uuid,
) -> Result<bool, ExecError> {
    let path = path.to_path_buf();
    let seam = engine.seam_log().clone();
    let result = offload(&seam, DDL_APPLIED_SITE, move || -> Result<bool, ColumnarError> {
        match std::fs::read_to_string(&path) {
            Ok(text) => Ok(text.lines().any(|line| {
                serde_json::from_str::<Uuid>(line.trim())
                    .map(|existing| existing == task_id)
                    .unwrap_or(false)
            })),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(ColumnarError::Storage(error.to_string())),
        }
    })
    .await
    .map_err(|error| ColumnarError::Storage(error.to_string()))??;
    Ok(result)
}

async fn append_applied(
    engine: &ColumnarEngine,
    path: &Path,
    task_id: Uuid,
) -> Result<(), ExecError> {
    let path = path.to_path_buf();
    let seam = engine.seam_log().clone();
    offload(&seam, DDL_APPLIED_SITE, move || -> Result<(), ColumnarError> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        use std::io::Write;
        let mut line = serde_json::to_vec(&task_id)
            .map_err(|error| ColumnarError::Storage(error.to_string()))?;
        line.push(b'\n');
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)?;
        file.write_all(&line)?;
        file.sync_data()?;
        Ok(())
    })
    .await
    .map_err(|error| ColumnarError::Storage(error.to_string()))??;
    Ok(())
}

/// The applied task ids on this node, for tests and diagnostics. A restart
/// replays the same journal, so this is the durable idempotency view.
pub async fn applied_tasks(engine: &ColumnarEngine) -> Result<BTreeSet<Uuid>, ExecError> {
    let path = engine.root().join(APPLIED_FILE);
    let seam = engine.seam_log().clone();
    let tasks = offload(&seam, DDL_APPLIED_SITE, move || -> Result<BTreeSet<Uuid>, ColumnarError> {
        match std::fs::read_to_string(&path) {
            Ok(text) => Ok(text
                .lines()
                .filter_map(|line| serde_json::from_str::<Uuid>(line.trim()).ok())
                .collect()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                Ok(BTreeSet::new())
            }
            Err(error) => Err(ColumnarError::Storage(error.to_string())),
        }
    })
    .await
    .map_err(|error| ColumnarError::Storage(error.to_string()))??;
    Ok(tasks)
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

/// `clickhouse_code=… name=…` → `(code, name)`, the same vocabulary the handler
/// bridge parses.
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
        ExecError::NotSupported(_) | ExecError::NotSupportedByType { .. } => {
            (48, "NOT_IMPLEMENTED")
        }
        _ => (1000, "poco_exception"),
    }
}
