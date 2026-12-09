//! Distributed plan vocabulary (`025` W4, `FR-CH-034/038/101/125/126/134/237`).
//!
//! A distributed statement is one plan in the **one** relational IR: a
//! [`RelationalNode::Distributed`] coordinator whose `fragments` are ordinary
//! [`RelationalPlan`]s, one per shard. Every part is pure data (`T018`), so the
//! whole plan serializes for `crates/internode` and a version mismatch is a
//! named refusal (`FR-CH-038`) before a shard executes.
//!
//! Cluster topology is not hardcoded: [`TopologySource`] is fed from live
//! control-plane state (`ClusterState::cluster_topologies`, `FR-CH-134`), and
//! the shard set a planner sees is whatever the source returns at plan time.

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::error::ExecError;
use crate::relational::{
    AggregateNode, Projection, RelationalNode, RelationalPlan, SortKey, IR_VERSION,
};
use spacestorage_types::ValueDomain;

/// The `Distributed(cluster, db, table[, key])` declaration as persisted in the
/// catalog descriptor's engine arguments.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DistributedDeclaration {
    pub cluster: String,
    pub database: String,
    pub table: String,
    /// `Distributed(cluster, db, table, sharding_key)`. `None` means every shard
    /// receives a read; inserts (T179) would use `rand()` routing.
    #[serde(default)]
    pub sharding_key: Option<String>,
}

impl DistributedDeclaration {
    /// Parse the persisted `spacestorage.engine_args` list, which is the same
    /// spelling `SHOW CREATE TABLE` renders (`'cluster', db, table, key`).
    pub fn from_engine_args(args: &[String]) -> Result<Self, String> {
        if args.len() < 3 || args.len() > 4 {
            return Err(
                "Distributed takes a cluster, a database, a table and an optional sharding key"
                    .into(),
            );
        }
        let unquote = |text: &str| -> String {
            let text = text.trim();
            text.strip_prefix('\'')
                .and_then(|rest| rest.strip_suffix('\''))
                .unwrap_or(text)
                .to_string()
        };
        Ok(Self {
            cluster: unquote(&args[0]),
            database: unquote(&args[1]),
            table: unquote(&args[2]),
            sharding_key: args.get(3).map(|key| unquote(key)).filter(|key| !key.is_empty()),
        })
    }

    pub fn to_engine_args(&self) -> Vec<String> {
        let mut args = vec![
            format!("'{}'", self.cluster),
            self.database.clone(),
            self.table.clone(),
        ];
        if let Some(key) = &self.sharding_key {
            args.push(key.clone());
        }
        args
    }

    /// The engine spelling the catalog descriptor must carry for this
    /// declaration. A CREATE reads it back with
    /// [`Self::from_engine_args`].
    pub fn engine_name() -> &'static str {
        "Distributed"
    }

    pub fn is_distributed(engine: &str) -> bool {
        engine.eq_ignore_ascii_case(Self::engine_name())
    }
}

/// One replica of one shard, resolved from the control plane. `status` is the
/// live health view (`FR-CH-134`), so a planner can skip a known-down replica.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClusterReplica {
    pub node_id: Uuid,
    pub node_name: String,
    /// Internode address (`host:port`). The transport owns the interpretation;
    /// an in-process harness uses the same field for its endpoint identity.
    pub address: String,
    pub status: ReplicaStatus,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum ReplicaStatus {
    Ready,
    Draining,
    Dead,
    /// No live membership record: the node is absent or still joining.
    #[default]
    Unknown,
}

impl ReplicaStatus {
    pub fn is_ready(self) -> bool {
        matches!(self, Self::Ready)
    }
}

/// One shard: a stable id, a weight for sharding-key routing, and its replicas.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClusterShard {
    pub shard: u32,
    /// Relative weight used by [`route_key`]; at least 1.
    pub weight: u32,
    pub replicas: Vec<ClusterReplica>,
}

/// `system.clusters`-equivalent topology for one cluster name, resolved from the
/// control plane at plan time and never duplicated in handler code.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClusterTopology {
    pub cluster: String,
    pub shards: Vec<ClusterShard>,
}

impl ClusterTopology {
    pub fn total_weight(&self) -> u32 {
        self.shards
            .iter()
            .map(|shard| shard.weight.max(1))
            .sum::<u32>()
            .max(1)
    }

    /// The first ready replica of a shard, or `None` when the shard is down.
    pub fn ready_replica(&self, shard: u32) -> Option<&ClusterReplica> {
        self.shards
            .iter()
            .find(|candidate| candidate.shard == shard)
            .and_then(|candidate| candidate.replicas.iter().find(|replica| replica.status.is_ready()))
    }
}

/// Live topology lookup. Implemented by `spacestorage-controlplane` over
/// `ClusterState`, and by a fixed map in a unit test; a plan never carries a
/// hardcoded shard list.
#[async_trait::async_trait]
pub trait TopologySource: Send + Sync {
    fn topology(&self, cluster: &str) -> Result<ClusterTopology, ExecError>;

    /// `025` W4 `FR-CH-104/154`: validate and resolve a
    /// `ReplicatedMergeTree(path, replica)` declaration against the live
    /// control-plane replication groups and membership. The default refuses by
    /// name, so a node without a control plane never accepts a replicated
    /// engine silently.
    fn plan_replication(
        &self,
        _path: &str,
        _replica: &str,
        _database: &str,
        _table: &str,
    ) -> Result<ReplicationTarget, ExecError> {
        Err(replication_refusal(
            "replication_unavailable",
            "this node has no control-plane replication registry",
        ))
    }

    /// Register the declaration after the plan-time validation. The control
    /// plane is the authority: it merges the replica into the group or refuses
    /// a conflicting identity by name (`FR-CH-154`). Default refuses.
    async fn register_replication(
        &self,
        _declaration: &ReplicationDeclaration,
        _database: &str,
        _table: &str,
    ) -> Result<ReplicationTarget, ExecError> {
        Err(replication_refusal(
            "replication_unavailable",
            "this node has no control-plane replication registry",
        ))
    }

    /// The applied view of every replication group (`system.replicas`,
    /// `system.replication_queue`, lag and catch-up). Default: no groups, so a
    /// node without a control plane reports nothing rather than inventing rows.
    fn replication_groups(&self) -> Vec<ReplicationGroupView> {
        Vec::new()
    }

    /// Publish one replica's applied part set and position (`FR-CH-143/144`).
    /// The epoch/node identity is fenced: a stale epoch or a node that does not
    /// own the replica name is a named refusal, never a merge. Default refuses.
    async fn publish_replica_parts(&self, update: ReplicaPartUpdate) -> Result<(), ExecError> {
        Err(replica_epoch_conflict(
            &update.group,
            &update.replica,
            update.epoch,
            "this node has no control-plane replication registry",
        ))
    }

    /// Every declared cluster topology, for `system.clusters` (`FR-CH-217`).
    /// Default: none, so a node without a control plane reports no cluster row
    /// rather than inventing one.
    fn cluster_topologies(&self) -> Vec<ClusterTopology> {
        Vec::new()
    }

    /// The applied distributed-DDL tasks, for `system.distributed_ddl_queue`
    /// (`FR-CH-136/211`). Default: none.
    fn distributed_ddl_tasks(&self) -> Vec<DistributedDdlTaskView> {
        Vec::new()
    }

    /// Record one `ON CLUSTER` task durably in the control plane before any
    /// shard is contacted (`FR-CH-135`). Default refuses by name.
    async fn create_distributed_ddl(
        &self,
        _task: DistributedDdlTaskView,
    ) -> Result<(), ExecError> {
        Err(distributed_ddl_refusal(
            "distributed_ddl_unavailable",
            "this node has no control-plane DDL queue",
        ))
    }

    /// Record one shard's outcome (`FR-CH-135/136`). Default refuses by name.
    async fn update_distributed_ddl_shard(
        &self,
        _update: DistributedDdlShardUpdate,
    ) -> Result<(), ExecError> {
        Err(distributed_ddl_refusal(
            "distributed_ddl_unavailable",
            "this node has no control-plane DDL queue",
        ))
    }
}

/// The status of one `ON CLUSTER` DDL task on one host (`FR-CH-135/136`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum DdlTaskStatus {
    #[default]
    Queued,
    Active,
    Finished,
    Failed,
}

impl DdlTaskStatus {
    /// The exact spelling `system.distributed_ddl_queue.status` renders.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Active => "active",
            Self::Finished => "finished",
            Self::Failed => "failed",
        }
    }
}

/// One host's row of one distributed DDL task. `entry` is the stable per-host
/// entry id inside the task; `host`/`replica` name the target and `shard` its
/// shard. The query text is the caller's original statement.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DistributedDdlShardView {
    pub entry: u64,
    pub host: String,
    pub node_id: Uuid,
    pub shard: u32,
    pub replica: String,
    pub status: DdlTaskStatus,
    #[serde(default)]
    pub exception_code: u32,
    #[serde(default)]
    pub exception_text: String,
    #[serde(default)]
    pub query_duration_ms: u64,
}

/// One durable `ON CLUSTER` task (`FR-CH-135/136/211`). It lives in the
/// control-plane cluster log, so every node sees the same queue and a restart
/// replays it instead of losing the per-shard outcome.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DistributedDdlTaskView {
    pub task_id: Uuid,
    /// Tenant namespace that owns the statement; `system.distributed_ddl_queue`
    /// filters on it, so one tenant never sees another's DDL row.
    pub namespace: String,
    pub cluster: String,
    pub query: String,
    pub initiator_host: String,
    pub query_create_time_ms: u64,
    pub shards: Vec<DistributedDdlShardView>,
}

/// One shard-outcome update recorded by the coordinator.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DistributedDdlShardUpdate {
    pub task_id: Uuid,
    pub entry: u64,
    pub status: DdlTaskStatus,
    #[serde(default)]
    pub exception_code: u32,
    #[serde(default)]
    pub exception_text: String,
    #[serde(default)]
    pub query_duration_ms: u64,
}

/// One `ON CLUSTER` fragment sent to a shard over `crates/internode`
/// (`MSG_DISTRIBUTED_DDL`). `plan` is the same relational DDL IR the coordinator
/// lowered, with `on_cluster` cleared and `{shard}`/`{replica}` expanded for the
/// target. `task_id` is the idempotency identity the shard journals.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DistributedDdlRequest {
    pub task_id: Uuid,
    pub namespace: String,
    pub principal: String,
    pub grants: u16,
    pub shard: u32,
    pub replica: String,
    pub plan: RelationalPlan,
}

/// The shard's reply to one `MSG_DISTRIBUTED_DDL` frame.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DistributedDdlResponse {
    pub ok: bool,
    #[serde(default)]
    pub error_code: u32,
    #[serde(default)]
    pub error_name: String,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub query_duration_ms: u64,
}

/// A named `159` refusal for the distributed-DDL path. The message carries the
/// ClickHouse code in the same vocabulary as the rest of W4.
pub fn distributed_ddl_refusal(name: &str, detail: impl std::fmt::Display) -> ExecError {
    ExecError::Msg(format!(
        "clickhouse_code=159 name={name} detail={detail}"
    ))
}

/// One or more shards failed. The task rows remain in the control plane with
/// `status = failed`; the statement names every failed host.
pub fn distributed_ddl_failed(cluster: &str, failed: &str) -> ExecError {
    ExecError::Msg(format!(
        "clickhouse_code=159 name=distributed_ddl_failed detail=cluster {cluster} failed_hosts=[{failed}]"
    ))
}

/// The canonical spelling of every replicated `MergeTree` family engine
/// (`FR-CH-104`). The base engine owns `FINAL`/folding; replication owns the
/// group, not the row semantics.
pub fn replicated_base_engine(engine: &str) -> Option<&'static str> {
    Some(match engine.to_ascii_lowercase().as_str() {
        "replicatedmergetree" => "MergeTree",
        "replicatedreplacingmergetree" => "ReplacingMergeTree",
        "replicatedsummingmergetree" => "SummingMergeTree",
        "replicatedaggregatingmergetree" => "AggregatingMergeTree",
        "replicatedcollapsingmergetree" => "CollapsingMergeTree",
        "replicatedversionedcollapsingmergetree" => "VersionedCollapsingMergeTree",
        "replicatedgraphitemergetree" => "GraphiteMergeTree",
        _ => return None,
    })
}

/// The engine name with the `Replicated` prefix removed. A non-replicated
/// engine is returned unchanged.
pub fn base_engine_name(engine: &str) -> String {
    if replicated_base_engine(engine).is_some() {
        engine
            .strip_prefix("Replicated")
            .or_else(|| engine.strip_prefix("replicated"))
            .unwrap_or(engine)
            .to_string()
    } else {
        engine.to_string()
    }
}

/// The engine arguments the base engine owns. A replicated declaration carries
/// `path, replica` first; folding code must not read them as a sign/version
/// column (`FR-CH-104`, "FINAL/folding semantics stay those of the base engine").
pub fn base_engine_args(engine: &str, args: &[String]) -> Vec<String> {
    if replicated_base_engine(engine).is_some() {
        args.iter().skip(2).cloned().collect()
    } else {
        args.to_vec()
    }
}

/// The `ReplicatedMergeTree(path, replica, …)` declaration as persisted in the
/// descriptor's `spacestorage.engine_args`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplicationDeclaration {
    pub path: String,
    pub replica: String,
    /// The canonical base engine (`MergeTree`, `ReplacingMergeTree`, …).
    pub base_engine: String,
    /// The base engine's own arguments (version/sign/summing columns or the
    /// Graphite config section), with `path`/`replica` removed.
    pub base_args: Vec<String>,
}

impl ReplicationDeclaration {
    /// Parse the persisted engine name and argument list. A malformed shape is
    /// a named refusal, never a default.
    pub fn parse(engine: &str, args: &[String]) -> Result<Option<Self>, ExecError> {
        let Some(base) = replicated_base_engine(engine) else {
            return Ok(None);
        };
        if args.len() < 2 {
            return Err(replication_refusal(
                "replication_arguments",
                "ReplicatedMergeTree takes a replication path and a replica name",
            ));
        }
        Ok(Some(Self {
            path: unquote_engine_arg(&args[0]),
            replica: unquote_engine_arg(&args[1]),
            base_engine: base.to_string(),
            base_args: args[2..].to_vec(),
        }))
    }
}

/// One published part of a replication group, as the control plane records it.
/// It carries the immutable identity fields and never the part bytes; a pull
/// reads the bytes through `MSG_PART_TRANSFER` (`T184`) and re-verifies them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplicatedPart {
    pub part_name: String,
    pub partition_id: String,
    pub level: u8,
    pub seq: u64,
    pub rows: u64,
    pub footer_crc32: u32,
}

/// One replica's durable progress report (`FR-CH-143/144/210`).
///
/// `applied_position` is the group high-water part sequence the replica has
/// applied. The group position is the maximum across members; a replica whose
/// own position is below it is *behind* and reports lag. `epoch` is the
/// ownership epoch of this replica identity: a publish carrying an older epoch
/// is refused, which is what keeps a split-brain node from overwriting parts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplicaPartUpdate {
    pub group: String,
    pub replica: String,
    pub node_id: Uuid,
    pub epoch: u64,
    pub applied_position: u64,
    pub parts: Vec<ReplicatedPart>,
}

/// One replica of one replication group, resolved from membership/topology.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplicationGroupMember {
    pub replica: String,
    pub node_id: Uuid,
    pub shard: u32,
    /// Live membership health of the replica's node (`FR-CH-149`).
    #[serde(default)]
    pub status: ReplicaStatus,
    /// Ownership epoch of this replica identity (`FR-CH-150`).
    #[serde(default)]
    pub epoch: u64,
    /// The group high-water part sequence this replica reported applying.
    #[serde(default)]
    pub applied_position: u64,
    /// The parts this replica reported publishing, in `(partition, level, seq)`
    /// order. Empty when nothing has been reported yet.
    #[serde(default)]
    pub parts: Vec<ReplicatedPart>,
}

impl ReplicationGroupView {
    /// The group high-water position: the maximum applied position any member
    /// reports. A member below it is behind by the difference (`FR-CH-144`).
    pub fn committed_position(&self) -> u64 {
        self.members
            .iter()
            .map(|member| member.applied_position)
            .max()
            .unwrap_or(0)
    }

    /// The member whose applied part set is the group's committed set: the one
    /// at the group position (ties resolve to the smallest replica name, so
    /// every node computes the same set).
    pub fn committed_member(&self) -> Option<&ReplicationGroupMember> {
        self.members
            .iter()
            .filter(|member| member.applied_position == self.committed_position())
            .min_by(|left, right| left.replica.cmp(&right.replica))
    }

    /// The preferred/leader replica for quorum reads: the first ready member by
    /// replica name, or `None` when every member is down.
    pub fn leader(&self) -> Option<&ReplicationGroupMember> {
        self.members
            .iter()
            .filter(|member| member.status.is_ready())
            .min_by(|left, right| left.replica.cmp(&right.replica))
    }

    /// Active replicas: members whose node is `Ready` (`FR-CH-149`).
    pub fn active_replicas(&self) -> usize {
        self.members
            .iter()
            .filter(|member| member.status.is_ready())
            .count()
    }
}

/// The applied state of one replication group. `group` is the expanded path
/// (macros resolved), so two different physical shards are two groups.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplicationGroupView {
    pub group: String,
    /// The raw declaration path with macros retained.
    pub path: String,
    pub database: String,
    pub table: String,
    pub members: Vec<ReplicationGroupMember>,
}

/// The result of resolving one `ReplicatedMergeTree(path, replica)` declaration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplicationTarget {
    pub group: String,
    pub path: String,
    pub database: String,
    pub table: String,
    pub replica: String,
    pub node_id: Uuid,
    pub shard: u32,
}

/// The **table identity every replica of one replication group shares**
/// (`FR-CH-152`).
///
/// A replicated part's footer binds `table_id`, and boot recovery only keeps a
/// part whose footer names the local table. Replicas are independent nodes that
/// never share a random uuid, so the identity is *derived* from the expanded
/// replication group: every replica that resolves the same group derives the
/// same `table_id`, and a part transferred between them keeps its binding. The
/// group is unique per table (one table identity per group), so this is a
/// one-to-one naming, not a hash table.
pub fn replication_table_id(group: &str) -> Uuid {
    Uuid::new_v5(&Uuid::NAMESPACE_OID, group.as_bytes())
}

/// Expand `{shard}` and `{replica}` in a replication path and refuse any other
/// macro by name (`FR-CH-154`). The path is an identifier, never a filesystem
/// or Keeper path: no segment may traverse upward, and no I/O happens here.
pub fn expand_replication_path(
    path: &str,
    shard: u32,
    replica: &str,
    database: &str,
    table: &str,
) -> Result<String, ExecError> {
    if path.is_empty() {
        return Err(replication_refusal(
            "replication_path",
            "replication path must not be empty",
        ));
    }
    if !path.starts_with('/') {
        return Err(replication_refusal(
            "replication_path",
            format!("replication path {path} must start with '/'"),
        ));
    }
    if path.chars().any(|ch| ch == '\0' || ch.is_control()) {
        return Err(replication_refusal(
            "replication_path",
            "replication path contains a control character",
        ));
    }
    let mut out = String::with_capacity(path.len() + replica.len() + 8);
    let mut rest = path;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let after = &rest[open + 1..];
        let Some(close) = after.find('}') else {
            return Err(replication_refusal(
                "replication_path",
                format!("replication path {path} has an unterminated macro"),
            ));
        };
        let macro_name = &after[..close];
        match macro_name {
            "shard" => out.push_str(&shard.to_string()),
            "replica" => out.push_str(replica),
            "database" => out.push_str(database),
            "table" => out.push_str(table),
            other => {
                return Err(replication_refusal(
                    "replication_path",
                    format!("replication path {path} uses unsupported macro {{{other}}}"),
                ))
            }
        }
        rest = &after[close + 1..];
    }
    if rest.contains('}') {
        return Err(replication_refusal(
            "replication_path",
            format!("replication path {path} has an unmatched '}}'"),
        ));
    }
    out.push_str(rest);
    if out.split('/').any(|segment| segment == "..") {
        return Err(replication_refusal(
            "replication_path",
            format!("replication path {path} must not traverse upward"),
        ));
    }
    if out.len() > 1024 {
        return Err(replication_refusal(
            "replication_path",
            "replication path is longer than 1024 bytes",
        ));
    }
    Ok(out)
}

/// A `36 BAD_ARGUMENTS` refusal carrying the ClickHouse code in the message so
/// the handler bridge returns it unchanged (`FR-CH-154`).
pub fn replication_refusal(name: &str, detail: impl std::fmt::Display) -> ExecError {
    ExecError::Msg(format!("clickhouse_code=36 name={name} detail={detail}"))
}

fn unquote_engine_arg(arg: &str) -> String {
    let text = arg.trim();
    text.strip_prefix('\'')
        .and_then(|rest| rest.strip_suffix('\''))
        .unwrap_or(text)
        .to_string()
}


/// An in-memory topology for tests and for a node that has not been wired to a
/// control plane yet. It is still a [`TopologySource`], not a special case in
/// the planner.
#[derive(Debug, Clone, Default)]
pub struct FixedTopology {
    clusters: std::collections::BTreeMap<String, ClusterTopology>,
}

impl FixedTopology {
    pub fn new(clusters: impl IntoIterator<Item = ClusterTopology>) -> Self {
        Self {
            clusters: clusters
                .into_iter()
                .map(|topology| (topology.cluster.clone(), topology))
                .collect(),
        }
    }
}

impl TopologySource for FixedTopology {
    fn topology(&self, cluster: &str) -> Result<ClusterTopology, ExecError> {
        self.clusters
            .get(cluster)
            .cloned()
            .ok_or_else(|| unknown_cluster(cluster))
    }
}

/// How the coordinator assembles shard results (`FR-CH-128`).
///
/// `UnionAll` is the complete union of shard rows. `Aggregate` is the two-stage
/// aggregate protocol: every shard runs the same group-by with each accumulator
/// forced to emit its aggregate-state literal, and the coordinator merges those
/// states before applying `HAVING`, `GROUP BY … ROLLUP/CUBE/TOTALS`, `DISTINCT`
/// and the declared output projection. The `input` of the stored node is a
/// placeholder: the executor never reads a table for it, it finalizes the merged
/// states through the one aggregate implementation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum DistributedMerge {
    UnionAll,
    Aggregate(AggregateNode),
}

/// One coordinator-only stage applied after the shard results are merged. A
/// `Sort`/`Limit` that sits *above* an aggregate is never pushed down, because
/// the shard would be sorting partial states instead of final values.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum CoordinatorOp {
    Sort(CoordinatorSort),
    Limit(CoordinatorLimit),
    Project(Vec<Projection>),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CoordinatorSort {
    pub keys: Vec<SortKey>,
    #[serde(default)]
    pub limit: Option<u64>,
    #[serde(default)]
    pub offset: u64,
    #[serde(default)]
    pub with_ties: bool,
    /// The shard already sorted (and top-N'd) with these exact keys, so the
    /// coordinator can k-way merge the runs instead of sorting the union again.
    #[serde(default)]
    pub shards_sorted: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CoordinatorLimit {
    pub limit: u64,
    pub offset: u64,
}

/// The coordinator fragment: the output shape the shards must agree on and the
/// one assembly rule. It is part of the IR so `EXPLAIN PLAN` can describe the
/// plan that actually runs (`FR-CH-033`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CoordinatorFragment {
    pub merge: DistributedMerge,
    /// `(name, domain)` of the shard result. Empty means "derive from the first
    /// shard and validate every other shard against it".
    #[serde(default)]
    pub output: Vec<(String, ValueDomain)>,
    /// Coordinator-only pipeline, in application order (`FR-CH-128`).
    #[serde(default)]
    pub post: Vec<CoordinatorOp>,
}

/// One shard fragment: the shard identity, the replica chosen for it, and the
/// per-shard sub-plan in the same IR.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ShardFragment {
    pub shard: u32,
    /// The replica the first attempt contacts.
    pub replica: ClusterReplica,
    pub plan: RelationalPlan,
    /// Every ready replica of the shard in preference order, starting with
    /// `replica`. A read may retry the next entry (`FR-CH-130`); a write never
    /// does unless the statement is idempotent, which W4 non-replicated inserts
    /// are not (`T183` owns the replicated identity). Empty in older payloads
    /// means "only `replica`".
    #[serde(default)]
    pub replicas: Vec<ClusterReplica>,
}

/// The `RelationalNode::Distributed` payload: a coordinator plus one fragment per
/// shard. `database`/`table` are the *shard-local* target the fragments read.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DistributedNode {
    pub cluster: String,
    pub database: String,
    pub table: String,
    #[serde(default)]
    pub sharding_key: Option<String>,
    pub coordinator: CoordinatorFragment,
    pub fragments: Vec<ShardFragment>,
    /// Shards recorded as down when `spacestorage_skip_unavailable_shards = 1`
    /// (`FR-CH-131`). They contribute no fragment; the coordinator fails the
    /// statement by default or marks the result partial within the budget.
    #[serde(default)]
    pub unavailable_shards: Vec<u32>,
}

impl DistributedNode {
    /// The retry candidates for one shard, always non-empty.
    pub fn candidates(&self, fragment: &ShardFragment) -> Vec<ClusterReplica> {
        if fragment.replicas.is_empty() {
            vec![fragment.replica.clone()]
        } else {
            fragment.replicas.clone()
        }
    }

    pub fn shard_ids(&self) -> Vec<u32> {
        self.fragments.iter().map(|fragment| fragment.shard).collect()
    }

    /// The fragment for a shard, if the plan carries one.
    pub fn fragment(&self, shard: u32) -> Option<&ShardFragment> {
        self.fragments
            .iter()
            .find(|fragment| fragment.shard == shard)
    }
}

/// Version every fragment must carry. The version is the IR's own
/// `IR_VERSION`; a distributed plan never invents a second numbering.
pub const DISTRIBUTED_PLAN_VERSION: u16 = IR_VERSION;

/// `FR-CH-038`: refuse a plan whose IR version this node does not speak, before
/// any shard executes. The code is the documented `36 BAD_ARGUMENTS` with the
/// stable name `plan_version_mismatch`; the contract has no dedicated
/// distributed-plan code, and a mismatch is an argument about the wire payload.
pub fn plan_version_error(expected: u16, actual: u16) -> ExecError {
    ExecError::Msg(format!(
        "clickhouse_code=36 name=plan_version_mismatch detail=distributed plan version {actual} is not {expected}; the plan was not executed"
    ))
}

/// Check the coordinator plan's own version.
pub fn check_plan_version(plan: &RelationalPlan) -> Result<(), ExecError> {
    if plan.ir_version != DISTRIBUTED_PLAN_VERSION {
        return Err(plan_version_error(
            DISTRIBUTED_PLAN_VERSION,
            plan.ir_version,
        ));
    }
    Ok(())
}

/// Check every fragment version before the coordinator fans out. Called by the
/// executor and exposed so a test can prove the refusal happens up front.
pub fn check_fragment_versions(node: &DistributedNode) -> Result<(), ExecError> {
    for fragment in &node.fragments {
        if fragment.plan.ir_version != DISTRIBUTED_PLAN_VERSION {
            return Err(plan_version_error(
                DISTRIBUTED_PLAN_VERSION,
                fragment.plan.ir_version,
            ));
        }
    }
    Ok(())
}

/// Whether a plan root is a distributed coordinator.
pub fn distributed_node(node: &RelationalNode) -> Option<&DistributedNode> {
    match node {
        RelationalNode::Distributed(distributed) => Some(distributed),
        _ => None,
    }
}

/// `unknown cluster` is a DDL/first-use refusal (`36 BAD_ARGUMENTS`): the engine
/// argument names a cluster the control plane does not declare, so nothing is
/// executed and no shard is contacted.
pub fn unknown_cluster(cluster: &str) -> ExecError {
    ExecError::Msg(format!(
        "clickhouse_code=36 name=unknown_cluster detail=cluster {cluster} is not declared in the control plane"
    ))
}

/// A shard whose replicas are all unavailable. The whole statement fails naming
/// the shard (`FR-CH-131`).
pub fn shard_unavailable(cluster: &str, shard: u32) -> ExecError {
    ExecError::Msg(format!(
        "clickhouse_code=159 name=shard_unavailable detail=cluster {cluster} shard {shard} has no ready replica"
    ))
}

/// Below the declared insert quorum (`FR-CH-127`). The message lists every shard
/// that did not return a durable ack; success is never reported for a partial
/// write.
pub fn insert_quorum_not_met(cluster: &str, required: usize, durable: usize, shards: &str) -> ExecError {
    ExecError::Msg(format!(
        "clickhouse_code=159 name=insert_quorum_not_met detail=cluster {cluster} durable_acks={durable} required={required} shards=[{shards}]"
    ))
}

/// The default partial-shard failure (`FR-CH-131`): every failed shard is named
/// with its node and reason, and no partial rows are returned.
pub fn distributed_shard_failure(cluster: &str, shards: &str) -> ExecError {
    ExecError::Msg(format!(
        "clickhouse_code=159 name=distributed_shard_failure detail=cluster {cluster} failed_shards=[{shards}]"
    ))
}

/// The opt-in partial result exceeded its declared failed-shard budget
/// (`FR-CH-131`); a marked partial answer is only allowed inside the budget.
pub fn partial_shard_budget_exceeded(cluster: &str, budget: u64, shards: &str) -> ExecError {
    ExecError::Msg(format!(
        "clickhouse_code=159 name=partial_shard_budget_exceeded detail=cluster {cluster} budget={budget} failed_shards=[{shards}]"
    ))
}

/// One shard exceeded the coordinator's declared shard timeout. The shard
/// receives a cancel frame before this error is returned (`FR-CH-129`).
pub fn shard_timeout(cluster: &str, shard: u32, timeout_ms: u64) -> ExecError {
    ExecError::Msg(format!(
        "clickhouse_code=159 name=shard_timeout detail=cluster {cluster} shard {shard} timeout_ms={timeout_ms}"
    ))
}

/// The requested read consistency could not be established in the declared
/// timeout (`FR-CH-148`, `159`). The message names the level, the group and the
/// observed/committed positions, and nothing is served from a lower level:
/// there is no silent downgrade path.
pub fn read_consistency_unsatisfied(
    level: &str,
    group: &str,
    applied: u64,
    committed: u64,
    timeout_ms: u64,
) -> ExecError {
    ExecError::Msg(format!(
        "clickhouse_code=159 name=read_consistency_unsatisfied detail=level={level} group={group} applied_position={applied} committed_position={committed} timeout_ms={timeout_ms}"
    ))
}

/// A replica publish carrying an epoch that is not the current ownership epoch
/// (`FR-CH-150`). The op is refused before it reaches the log; a stale node
/// never overwrites a part or acknowledges a write.
pub fn replica_epoch_conflict(group: &str, replica: &str, epoch: u64, detail: &str) -> ExecError {
    ExecError::Msg(format!(
        "clickhouse_code=159 name=replica_epoch_conflict detail=group={group} replica={replica} epoch={epoch} reason={detail}"
    ))
}

/// Two nodes claim the same replica identity (`FR-CH-150`). Surfaced by name;
/// the part set is never merged by last-writer-wins.
pub fn replica_identity_conflict(group: &str, replica: &str, detail: &str) -> ExecError {
    ExecError::Msg(format!(
        "clickhouse_code=159 name=replica_identity_conflict detail=group={group} replica={replica} reason={detail}"
    ))
}

/// Two publishers offered different immutable identities for one part name
/// (`FR-CH-150/152`). The first identity stands; the conflicting one is refused.
pub fn replica_part_conflict(group: &str, replica: &str, part_name: &str) -> ExecError {
    ExecError::Msg(format!(
        "clickhouse_code=159 name=replica_part_conflict detail=group={group} replica={replica} part_name={part_name} reason=an immutable part is never replaced"
    ))
}

/// The statement class decides the retry policy (`FR-CH-130`). A read may be
/// retried against another ready replica; a write is retried only when the
/// statement carries an idempotency identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum StatementClass {
    Read,
    Write,
}

/// Whether a statement's effect can be repeated without duplicating rows.
/// W4 non-replicated inserts are not idempotent; `T183+` gives replicated
/// inserts a deduplication identity (`FR-CH-146`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Idempotency {
    NonIdempotent,
    Idempotent,
}

/// The one retry rule, shared by every coordinator path and asserted by the
/// cancellation/retry gate.
pub fn retry_allowed(class: StatementClass, idempotency: Idempotency) -> bool {
    matches!(class, StatementClass::Read)
        || matches!(idempotency, Idempotency::Idempotent)
}

/// Routing for a `Distributed(…, key)` table (`FR-CH-133`). The key's canonical
/// bytes are hashed with FNV-1a-64 and mapped onto the shards by declared
/// weight, so the same value always reaches the same shard and a weighted shard
/// receives proportionally more keys. This is deliberately documented and stable
/// (a value must not move when a shard is added at the end of the list).
pub fn route_key(topology: &ClusterTopology, key: &crate::relational::LiteralValue) -> Option<u32> {
    route_hash(topology, fnv1a(key.canonical_key()))
}

/// Route one insert row when the declaration has no sharding key: the row's
/// canonical bytes are hashed with the same FNV-1a-64 and the same weighted map,
/// so an insert is deterministic and never broadcast (`FR-CH-133`).
pub fn route_values(
    topology: &ClusterTopology,
    values: &[crate::relational::LiteralValue],
) -> Option<u32> {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for value in values {
        for byte in value.canonical_key() {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    route_hash(topology, hash)
}

fn fnv1a(bytes: Vec<u8>) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

fn route_hash(topology: &ClusterTopology, hash: u64) -> Option<u32> {
    if topology.shards.is_empty() {
        return None;
    }
    let total = u64::from(topology.total_weight());
    let mut slot = hash % total;
    for shard in &topology.shards {
        let weight = u64::from(shard.weight.max(1));
        if slot < weight {
            return Some(shard.shard);
        }
        slot -= weight;
    }
    topology.shards.last().map(|shard| shard.shard)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn replica(name: &str, status: ReplicaStatus) -> ClusterReplica {
        ClusterReplica {
            node_id: Uuid::from_u128(name.len() as u128),
            node_name: name.into(),
            address: format!("inproc://{name}"),
            status,
        }
    }

    fn topology() -> ClusterTopology {
        ClusterTopology {
            cluster: "lab".into(),
            shards: vec![
                ClusterShard {
                    shard: 0,
                    weight: 1,
                    replicas: vec![replica("n0", ReplicaStatus::Ready)],
                },
                ClusterShard {
                    shard: 1,
                    weight: 1,
                    replicas: vec![replica("n1", ReplicaStatus::Dead)],
                },
            ],
        }
    }

    #[test]
    fn declaration_round_trips_through_engine_args() {
        let declaration = DistributedDeclaration {
            cluster: "lab".into(),
            database: "default".into(),
            table: "events".into(),
            sharding_key: Some("id".into()),
        };
        let args = declaration.to_engine_args();
        assert_eq!(args, vec!["'lab'", "default", "events", "id"]);
        assert_eq!(
            DistributedDeclaration::from_engine_args(&args).unwrap(),
            declaration
        );
        let three = DistributedDeclaration::from_engine_args(&[
            "lab".into(),
            "default".into(),
            "events".into(),
        ])
        .unwrap();
        assert_eq!(three.sharding_key, None);
    }

    #[test]
    fn routing_is_deterministic_and_respects_health_view() {
        let topology = topology();
        let key = crate::relational::LiteralValue::UInt(42);
        let first = route_key(&topology, &key).unwrap();
        assert_eq!(route_key(&topology, &key), Some(first));
        assert_eq!(topology.ready_replica(0).map(|r| r.node_name.as_str()), Some("n0"));
        assert!(topology.ready_replica(1).is_none());
    }

    #[test]
    fn version_mismatch_is_a_named_error() {
        let error = plan_version_error(DISTRIBUTED_PLAN_VERSION, 99);
        assert!(error.to_string().contains("clickhouse_code=36"));
        assert!(error.to_string().contains("name=plan_version_mismatch"));
    }
}
