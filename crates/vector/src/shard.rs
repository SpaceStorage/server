//! Sharding, routing, replication, read/write consistency, transfer, resharding
//! — the vector-facing distributed facade (020 T130–T134; FR-110–FR-113;
//! SC-011; research R19).
//!
//! Distribution is the **L1 capability layer over `003`**: this module does not
//! invent a placement or quorum model. Replica placement composes
//! `spacestorage_placement::plan_replicas`; the write ack gate composes
//! `fanout_write` (leaderless source-`quorum_domain` fan-out) and the read gate
//! composes `fanout_read`. The `004`/`008`/`012` semantics are reused, not
//! redefined — only the vector-facing knobs (`shard_number`, method/shard keys,
//! replication factor, write/read consistency) live here.
//!
//! The multi-node harness models each node as an independent [`VectorEngine`];
//! the conformance gate (US7) drives a small cluster in-process.

use crate::error::VectorError;
use crate::lifecycle::WriteOrdering;
use crate::model::named_vector::IndexKind;
use crate::model::point::PointInput;
use crate::query::nearest::{
    FilterStrategy, ReadConsistency, ScoredPoint, SearchRequest, SearchResult,
};
use crate::{CollectionSpec, VectorEngine};
use parking_lot::RwLock;
use serde_json::Value;
use spacestorage_placement::topology::NodeTopo;
use spacestorage_placement::{
    fanout_read, fanout_write, plan_replicas, FanoutAck, FanoutRead, FanoutReadOutcome,
    FanoutReplica, FanoutWrite, FanoutWriteOutcome, PlacementError, PlacementPlan, PlanRequest,
    QuorumLevel,
};
use spacestorage_types::{ScoreOrder, VectorDatatype, VectorMetric};
use std::collections::BTreeMap;
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::sync::Arc;

/// The sharding method (FR-110).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShardingMethod {
    /// `auto`: the engine computes the shard distribution (by point id).
    Auto,
    /// `custom`: points route by their shard key.
    Custom,
}

impl ShardingMethod {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Custom => "custom",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            "custom" => Some(Self::Custom),
            _ => None,
        }
    }
}

/// The distribution declaration for a vector collection (data-model §12;
/// FR-110/FR-111). The `quorum_domain` is taken from the cluster, not redefined.
#[derive(Debug, Clone)]
pub struct ShardSpec {
    pub namespace: String,
    pub collection: String,
    pub vector: String,
    pub dim: u32,
    pub metric: VectorMetric,
    pub datatype: VectorDatatype,
    pub index: IndexKind,
    pub method: ShardingMethod,
    pub shard_number: u32,
    /// Declared shard keys for `custom`; key `i` maps to shard `i % shard_number`.
    pub shard_keys: Vec<String>,
    pub replication_factor: u32,
    /// The declared write consistency (FR-102/FR-111).
    pub write_consistency: WriteOrdering,
    /// The declared default read consistency (FR-111).
    pub read_consistency: ReadConsistency,
    /// Topology ladder used to resolve RF≥2 anti-affinity (`008`/`004`).
    pub topology_ladder: Vec<String>,
}

impl ShardSpec {
    /// A `float32`/`plain`, `auto`, single-shard, RF=1 collection specification.
    pub fn new(namespace: &str, collection: &str, vector: &str, dim: u32, metric: &str) -> Self {
        Self {
            namespace: namespace.to_string(),
            collection: collection.to_string(),
            vector: vector.to_string(),
            dim,
            metric: VectorMetric::parse(metric).unwrap_or(VectorMetric::Euclid),
            datatype: VectorDatatype::Float32,
            index: IndexKind::Plain,
            method: ShardingMethod::Auto,
            shard_number: 1,
            shard_keys: Vec::new(),
            replication_factor: 1,
            write_consistency: WriteOrdering::Weak,
            read_consistency: ReadConsistency::Quorum,
            topology_ladder: vec!["az".into()],
        }
    }
}

/// One node of the in-process multi-node cluster: an independent engine plus its
/// liveness, storage mode, and topology labels.
pub struct ClusterNode {
    pub name: String,
    pub quorum_domain: String,
    pub labels: BTreeMap<String, String>,
    engine: VectorEngine,
    healthy: AtomicBool,
    /// `true` when the node's WAL makes an ack crash-durable (`013`/`012`);
    /// a memory-mode node reports a non-durable ack that never satisfies a
    /// persistent write level.
    persistent: AtomicBool,
}

impl ClusterNode {
    pub fn engine(&self) -> &VectorEngine {
        &self.engine
    }

    pub fn is_healthy(&self) -> bool {
        self.healthy.load(AtomicOrdering::SeqCst)
    }

    pub fn is_persistent(&self) -> bool {
        self.persistent.load(AtomicOrdering::SeqCst)
    }

    fn set_healthy(&self, up: bool) {
        self.healthy.store(up, AtomicOrdering::SeqCst);
    }

    fn set_persistent(&self, persistent: bool) {
        self.persistent.store(persistent, AtomicOrdering::SeqCst);
    }
}

/// A small in-process multi-node cluster in one quorum domain (the US7 gate
/// harness). Each node hosts an independent [`VectorEngine`].
#[derive(Clone, Default)]
pub struct VectorCluster {
    pub quorum_domain: String,
    nodes: Vec<Arc<ClusterNode>>,
}

impl VectorCluster {
    pub fn new(quorum_domain: &str) -> Self {
        Self {
            quorum_domain: quorum_domain.to_string(),
            nodes: Vec::new(),
        }
    }

    /// Add a node whose `az` label is its own name.
    pub fn add_node(&mut self, name: &str) -> &mut Self {
        self.add_node_with_az(name, name)
    }

    /// Add a node with an explicit `az` label (anti-affinity key for RF≥2).
    pub fn add_node_with_az(&mut self, name: &str, az: &str) -> &mut Self {
        let mut labels = BTreeMap::new();
        labels.insert("az".to_string(), az.to_string());
        self.nodes.push(Arc::new(ClusterNode {
            name: name.to_string(),
            quorum_domain: self.quorum_domain.clone(),
            labels,
            engine: VectorEngine::new(),
            healthy: AtomicBool::new(true),
            persistent: AtomicBool::new(true),
        }));
        self
    }

    pub fn nodes(&self) -> &[Arc<ClusterNode>] {
        &self.nodes
    }

    pub fn node_count(&self) -> usize {
        self.nodes.len()
    }

    pub fn node(&self, name: &str) -> Option<&Arc<ClusterNode>> {
        self.nodes.iter().find(|n| n.name == name)
    }

    pub fn is_healthy(&self, name: &str) -> bool {
        self.node(name).map(|n| n.is_healthy()).unwrap_or(false)
    }

    /// Bring a node up or down (a failed replica is simply unavailable).
    pub fn set_healthy(&self, name: &str, up: bool) {
        if let Some(n) = self.node(name) {
            n.set_healthy(up);
        }
    }

    /// Mark a node memory-mode (`false`) or persistent/hybrid (`true`). A
    /// memory-mode node's ack never counts toward a durable write level
    /// (`013`/`012`).
    pub fn set_persistent(&self, name: &str, persistent: bool) {
        if let Some(n) = self.node(name) {
            n.set_persistent(persistent);
        }
    }
}

/// A named distribution refusal (FR-111/FR-112). Every variant names the
/// consistency/domain so there is no silent success or stale read.
#[derive(Debug, Clone, PartialEq)]
pub enum ShardError {
    /// The declared write/read consistency could not be met within the source
    /// `quorum_domain` — never acknowledged as met (FR-111).
    ConsistencyUnmet {
        consistency: &'static str,
        required: u32,
        acked: u32,
        domain: String,
    },
    /// Placement could not satisfy replication (FR-111; `004`).
    PlacementUnmet { detail: String },
    /// A shard route could not be resolved.
    Routing { detail: String },
    /// A transfer/reshard failed to preserve an invariant.
    Transfer { detail: String },
    /// The engine refused a routed operation.
    Engine(VectorError),
}

impl fmt::Display for ShardError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ConsistencyUnmet {
                consistency,
                required,
                acked,
                domain,
            } => write!(
                f,
                "distribution_consistency_unmet{{consistency:{consistency},required:{required},acked:{acked},quorum_domain:{domain}}}; {} below the declared consistency is refused",
                consistency
            ),
            Self::PlacementUnmet { detail } => write!(f, "distribution_placement_unmet{{detail:{detail}}}"),
            Self::Routing { detail } => write!(f, "distribution_routing{{detail:{detail}}}"),
            Self::Transfer { detail } => write!(f, "distribution_transfer{{detail:{detail}}}"),
            Self::Engine(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for ShardError {}

impl From<VectorError> for ShardError {
    fn from(value: VectorError) -> Self {
        Self::Engine(value)
    }
}

impl From<PlacementError> for ShardError {
    fn from(value: PlacementError) -> Self {
        Self::PlacementUnmet {
            detail: value.to_string(),
        }
    }
}

/// The acknowledged result of a distributed write (FR-111): the declared
/// consistency and the counted durable acks within the source `quorum_domain`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DistributedWriteAck {
    pub ordering: WriteOrdering,
    pub durable_acks: u32,
    pub required: u32,
    pub domain: String,
    pub contacted: Vec<String>,
    pub shard: u32,
}

/// Mutable distribution state (guarded so transfer/reshard may swap it).
struct DistState {
    generation: u32,
    shard_number: u32,
    custom_keys: BTreeMap<String, u32>,
    shard_replicas: Vec<Vec<String>>,
    /// `id → its shard key` (for `custom` resharding); `None` = absent key.
    routing: BTreeMap<String, Option<String>>,
}

/// A distributed vector collection: sharded, replicated, and consistency-gated,
/// composing `spacestorage-placement` over a [`VectorCluster`].
pub struct DistributedCollection {
    cluster: VectorCluster,
    spec: ShardSpec,
    state: RwLock<DistState>,
}

impl DistributedCollection {
    /// Create the collection across the cluster: one collection per shard per
    /// node, with replica placement resolved by the `004` planner.
    pub fn create(cluster: VectorCluster, spec: ShardSpec) -> Result<Self, ShardError> {
        if spec.shard_number == 0 {
            return Err(ShardError::Routing {
                detail: "shard_number must be >= 1".into(),
            });
        }
        if spec.replication_factor == 0 {
            return Err(ShardError::PlacementUnmet {
                detail: "replication_factor must be >= 1".into(),
            });
        }
        let mut custom_keys = BTreeMap::new();
        for (i, key) in spec.shard_keys.iter().enumerate() {
            custom_keys.insert(key.clone(), (i as u32) % spec.shard_number);
        }
        let collection = Self {
            cluster,
            spec,
            state: RwLock::new(DistState {
                generation: 0,
                shard_number: 0,
                custom_keys,
                shard_replicas: Vec::new(),
                routing: BTreeMap::new(),
            }),
        };
        collection.ensure_collections(0, collection.spec.shard_number)?;
        let replicas = collection.plan_all(0, collection.spec.shard_number)?;
        {
            let mut st = collection.state.write();
            st.shard_number = collection.spec.shard_number;
            st.shard_replicas = replicas;
        }
        Ok(collection)
    }

    pub fn shard_number(&self) -> u32 {
        self.state.read().shard_number
    }

    pub fn method(&self) -> ShardingMethod {
        self.spec.method
    }

    /// The current replica node names for a shard (in placement order).
    pub fn replica_nodes(&self, shard: u32) -> Vec<String> {
        self.state
            .read()
            .shard_replicas
            .get(shard as usize)
            .cloned()
            .unwrap_or_default()
    }

    /// The shard a point routes to (FR-110). For `custom`, an absent key uses the
    /// documented consistent default (shard 0).
    pub fn shard_of(&self, id: &str, shard_key: Option<&Value>) -> u32 {
        let st = self.state.read();
        self.shard_of_in(&st, id, shard_key)
    }

    fn shard_of_in(&self, st: &DistState, id: &str, shard_key: Option<&Value>) -> u32 {
        match self.spec.method {
            ShardingMethod::Auto => (fnv1a(id.as_bytes()) % st.shard_number.max(1) as u64) as u32,
            ShardingMethod::Custom => match shard_key.map(key_string) {
                Some(key) => st.custom_keys.get(&key).copied().unwrap_or(0),
                None => 0,
            },
        }
    }

    /// The shards a search targets: all shards, or exactly one when a `shard_key`
    /// is supplied for a `custom` collection.
    pub fn shards_for(&self, shard_key: Option<&Value>) -> Vec<u32> {
        let st = self.state.read();
        match (self.spec.method, shard_key) {
            (ShardingMethod::Custom, Some(key)) => {
                let s = st.custom_keys.get(&key_string(key)).copied().unwrap_or(0);
                vec![s]
            }
            _ => (0..st.shard_number).collect(),
        }
    }

    /// Points stored on one shard (from a live replica).
    pub fn shard_point_count(&self, shard: u32) -> usize {
        let st = self.state.read();
        let Some(replicas) = st.shard_replicas.get(shard as usize) else {
            return 0;
        };
        let Some(node) = replicas.iter().find(|n| self.cluster.is_healthy(n)) else {
            return 0;
        };
        let coll = self.coll_name(st.generation, shard);
        self.cluster
            .node(node)
            .map(|n| n.engine().point_count(&self.spec.namespace, &coll))
            .unwrap_or(0)
    }

    /// Total live points across every shard.
    pub fn total_point_count(&self) -> usize {
        let n = self.state.read().shard_number;
        (0..n).map(|s| self.shard_point_count(s)).sum()
    }

    /// Every stored point id across shards, from live replicas.
    pub fn point_ids(&self) -> Vec<String> {
        let st = self.state.read();
        let mut ids = Vec::new();
        for (shard, replicas) in st.shard_replicas.iter().enumerate() {
            let Some(node) = replicas.iter().find(|n| self.cluster.is_healthy(n)) else {
                continue;
            };
            let coll = self.coll_name(st.generation, shard as u32);
            if let Some(node) = self.cluster.node(node) {
                for p in node
                    .engine()
                    .scroll(&self.spec.namespace, &coll, 0, usize::MAX)
                    .unwrap_or_default()
                {
                    ids.push(p.id);
                }
            }
        }
        ids
    }

    /// Upsert one point under the collection's declared write consistency.
    pub fn upsert(
        &self,
        id: &str,
        vector: Vec<f32>,
        shard_key: Option<Value>,
    ) -> Result<DistributedWriteAck, ShardError> {
        self.upsert_with_consistency(id, vector, shard_key, self.spec.write_consistency)
    }

    /// Upsert one point under an explicit write consistency (FR-111). Routes the
    /// point to its shard and waits for durable acks in the source
    /// `quorum_domain`; a shortfall below the declared consistency is refused,
    /// never acknowledged (and any partial replica write is rolled back).
    pub fn upsert_with_consistency(
        &self,
        id: &str,
        vector: Vec<f32>,
        shard_key: Option<Value>,
        ordering: WriteOrdering,
    ) -> Result<DistributedWriteAck, ShardError> {
        let key = shard_key.clone();
        let (shard, replicas, coll) = {
            let st = self.state.read();
            let shard = self.shard_of_in(&st, id, shard_key.as_ref());
            let coll = self.coll_name(st.generation, shard);
            let replicas = st
                .shard_replicas
                .get(shard as usize)
                .cloned()
                .unwrap_or_default();
            (shard, replicas, coll)
        };
        if replicas.is_empty() {
            return Err(ShardError::Routing {
                detail: format!("shard {shard} has no replicas"),
            });
        }

        let domain = self.cluster.quorum_domain.clone();
        let level = write_level(ordering);
        let live = replicas.len() as u32;
        let input = PointInput::new(id, &self.spec.vector, vector);
        let fanout_replicas: Vec<FanoutReplica> = replicas
            .iter()
            .map(|n| FanoutReplica {
                node: n.clone(),
                quorum_domain: domain.clone(),
            })
            .collect();
        let write = FanoutWrite {
            container_id: coll.clone(),
            key: id.as_bytes().to_vec(),
            value: Vec::new(),
            stamp_physical: 0,
            stamp_logical: 0,
        };

        let outcome: Result<FanoutWriteOutcome, PlacementError> = fanout_write(
            &domain,
            &domain,
            true,
            &fanout_replicas,
            &write,
            level,
            |r| {
                let node = self.cluster.node(&r.node);
                let healthy = node.map(|n| n.is_healthy()).unwrap_or(false);
                let mut ok = false;
                let mut durable = false;
                if healthy {
                    if let Some(node) = node {
                        let applied = node
                            .engine()
                            .upsert_now(&self.spec.namespace, &coll, vec![input.clone()])
                            .is_ok();
                        if applied {
                            // Durability of the ack follows the `012`/`013`
                            // contract: a memory-mode node is not crash-durable.
                            let ack = if node.is_persistent() {
                                spacestorage_internode::fanout::local_write_ack(true)
                            } else {
                                spacestorage_internode::fanout::local_memory_ack()
                            };
                            ok = ack.ok;
                            durable = ack.durable;
                        }
                    }
                }
                FanoutAck {
                    replica: r.node.clone(),
                    ok,
                    durable,
                    value: None,
                    stamp_physical: None,
                    stamp_logical: None,
                }
            },
        );

        match outcome {
            Ok(out) => {
                self.state
                    .write()
                    .routing
                    .insert(id.to_string(), key.map(|v| key_string(&v)));
                Ok(DistributedWriteAck {
                    ordering,
                    durable_acks: out.durable_acks,
                    required: out.required,
                    domain,
                    contacted: out.contacted,
                    shard,
                })
            }
            Err(_) => {
                // Refuse: do not record the route, and roll back any partial
                // replica write so the refusal leaves no half-applied point.
                for n in &replicas {
                    if self.cluster.is_healthy(n) {
                        if let Some(node) = self.cluster.node(n) {
                            let _ =
                                node.engine()
                                    .delete_point(&self.spec.namespace, &coll, id);
                        }
                    }
                }
                let acked = replicas
                    .iter()
                    .filter(|n| self.cluster.is_healthy(n))
                    .count() as u32;
                Err(ShardError::ConsistencyUnmet {
                    consistency: ordering.as_str(),
                    required: level.required_acks(live),
                    acked,
                    domain,
                })
            }
        }
    }

    /// A fan-out/merge search under the collection's declared read consistency.
    pub fn search(
        &self,
        query: &[f32],
        k: usize,
        shard_key: Option<&Value>,
    ) -> Result<SearchResult, ShardError> {
        self.search_with_consistency(query, k, shard_key, self.spec.read_consistency)
    }

    /// A fan-out/merge search under an explicit read consistency (FR-111). A
    /// shortfall below the declared consistency (e.g. `all` with a replica down)
    /// is refused rather than returning a possibly-stale result.
    pub fn search_with_consistency(
        &self,
        query: &[f32],
        k: usize,
        shard_key: Option<&Value>,
        read_consistency: ReadConsistency,
    ) -> Result<SearchResult, ShardError> {
        let shards = self.shards_for(shard_key);
        let level = read_level(read_consistency);
        let domain = self.cluster.quorum_domain.clone();
        let mut merged: Vec<ScoredPoint> = Vec::new();
        let mut queried: Vec<String> = Vec::new();
        let mut score_order = self.spec.metric.score_order();

        for shard in shards {
            let (replicas, coll) = {
                let st = self.state.read();
                (
                    st.shard_replicas.get(shard as usize).cloned().unwrap_or_default(),
                    self.coll_name(st.generation, shard),
                )
            };
            if replicas.is_empty() {
                return Err(ShardError::Routing {
                    detail: format!("shard {shard} has no replicas"),
                });
            }
            let live = replicas.len() as u32;
            let fanout_replicas: Vec<FanoutReplica> = replicas
                .iter()
                .map(|n| FanoutReplica {
                    node: n.clone(),
                    quorum_domain: domain.clone(),
                })
                .collect();
            let read = FanoutRead {
                container_id: coll.clone(),
                key: id_key(shard),
            };
            let outcome: Result<FanoutReadOutcome, PlacementError> = fanout_read(
                &domain,
                &domain,
                true,
                &fanout_replicas,
                &read,
                level,
                |r| FanoutAck {
                    replica: r.node.clone(),
                    ok: self.cluster.is_healthy(&r.node),
                    durable: false,
                    value: None,
                    stamp_physical: None,
                    stamp_logical: None,
                },
            );
            if outcome.is_err() {
                let acked = replicas
                    .iter()
                    .filter(|n| self.cluster.is_healthy(n))
                    .count() as u32;
                return Err(ShardError::ConsistencyUnmet {
                    consistency: read_consistency.as_str(),
                    required: level.required_acks(live),
                    acked,
                    domain,
                });
            }

            let node = replicas
                .iter()
                .find(|n| self.cluster.is_healthy(n))
                .ok_or_else(|| ShardError::ConsistencyUnmet {
                    consistency: read_consistency.as_str(),
                    required: level.required_acks(live),
                    acked: 0,
                    domain: domain.clone(),
                })?;
            let req = SearchRequest::nearest(&self.spec.vector, query.to_vec(), k);
            let res = self
                .cluster
                .node(node)
                .expect("replica node")
                .engine()
                .search_blocking(&self.spec.namespace, &coll, req)?;
            score_order = res.score_order;
            merged.extend(res.results);
            queried.push(format!("s{shard}"));
        }

        let larger_better = score_order == ScoreOrder::LargerBetter;
        merged.sort_by(|a, b| {
            let ord = if larger_better {
                b.score.partial_cmp(&a.score)
            } else {
                a.score.partial_cmp(&b.score)
            };
            ord.unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.id.cmp(&b.id))
        });
        merged.truncate(k);

        Ok(SearchResult {
            results: merged,
            score_order,
            filter_strategy: FilterStrategy::Exact,
            index_used: true,
            shards_queried: queried,
            exact: true,
            notes: Vec::new(),
        })
    }

    /// Move one shard to `to_node` (FR-112). Queries keep answering: the
    /// destination is populated before the source replica is dropped, and
    /// `hook` runs mid-move to prove availability.
    pub fn transfer_shard<F>(&self, shard: u32, to_node: &str, hook: F) -> Result<(), ShardError>
    where
        F: FnOnce(),
    {
        let (generation, mut replicas) = {
            let st = self.state.read();
            if shard >= st.shard_number {
                return Err(ShardError::Routing {
                    detail: format!("shard {shard} out of range"),
                });
            }
            (
                st.generation,
                st.shard_replicas.get(shard as usize).cloned().unwrap_or_default(),
            )
        };
        if self.cluster.node(to_node).is_none() {
            return Err(ShardError::Routing {
                detail: format!("unknown node {to_node}"),
            });
        }
        if replicas.iter().any(|n| n == to_node) {
            return Ok(());
        }
        let coll = self.coll_name(generation, shard);
        let source = replicas
            .iter()
            .find(|n| self.cluster.is_healthy(n))
            .cloned()
            .ok_or_else(|| ShardError::Transfer {
                detail: format!("shard {shard} has no healthy replica to move"),
            })?;

        // Copy every point to the destination replica before dropping the source.
        let points = self
            .cluster
            .node(&source)
            .expect("source node")
            .engine()
            .scroll(&self.spec.namespace, &coll, 0, usize::MAX)?;
        let dest = self.cluster.node(to_node).expect("dest node");
        for p in &points {
            for (name, vec) in &p.vectors {
                let mut input = PointInput::new(p.id.clone(), name, vec.clone());
                if let Some(payload) = &p.payload {
                    input = input.with_payload(payload.clone());
                }
                dest.engine()
                    .upsert_now(&self.spec.namespace, &coll, vec![input])?;
            }
        }

        hook();

        // Swap the moved replica into the set (dedup if it was already a member).
        if let Some(pos) = replicas.iter().position(|n| *n == source) {
            replicas[pos] = to_node.to_string();
        }
        let mut seen = std::collections::BTreeSet::new();
        replicas.retain(|n| seen.insert(n.clone()));
        self.state.write().shard_replicas[shard as usize] = replicas;
        Ok(())
    }

    /// Reach the new shard count with no point loss and continued query
    /// availability (FR-112). Points are copied into a new shard generation,
    /// then the switch is atomic; `hook` runs mid-reshard.
    pub fn reshard<F>(&self, new_shard_number: u32, hook: F) -> Result<(), ShardError>
    where
        F: FnOnce(),
    {
        if new_shard_number == 0 {
            return Err(ShardError::Routing {
                detail: "shard_number must be >= 1".into(),
            });
        }
        let (old_gen, old_n, old_replicas, routing) = {
            let st = self.state.read();
            (
                st.generation,
                st.shard_number,
                st.shard_replicas.clone(),
                st.routing.clone(),
            )
        };

        // Gather every point (with its routing key) from the current layout.
        let mut points: Vec<(String, Vec<(String, Vec<f32>)>, Option<Value>, Option<String>)> =
            Vec::new();
        for shard in 0..old_n {
            let replicas = &old_replicas[shard as usize];
            let Some(node) = replicas.iter().find(|n| self.cluster.is_healthy(n)) else {
                return Err(ShardError::Transfer {
                    detail: format!("shard {shard} has no healthy replica to read"),
                });
            };
            let coll = self.coll_name(old_gen, shard);
            let pts = self
                .cluster
                .node(node)
                .expect("node")
                .engine()
                .scroll(&self.spec.namespace, &coll, 0, usize::MAX)?;
            for p in pts {
                let vectors: Vec<(String, Vec<f32>)> =
                    p.vectors.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
                let key = routing.get(&p.id).cloned().flatten();
                points.push((p.id, vectors, p.payload, key));
            }
        }

        let new_gen = old_gen + 1;
        self.ensure_collections(new_gen, new_shard_number)?;
        let new_replicas = self.plan_all(new_gen, new_shard_number)?;

        // New custom-key assignment under the new shard count.
        let new_custom: BTreeMap<String, u32> = self
            .spec
            .shard_keys
            .iter()
            .enumerate()
            .map(|(i, k)| (k.clone(), (i as u32) % new_shard_number))
            .collect();

        let route = |id: &str, key: &Option<String>| -> u32 {
            match self.spec.method {
                ShardingMethod::Auto => (fnv1a(id.as_bytes()) % new_shard_number as u64) as u32,
                ShardingMethod::Custom => match key {
                    Some(k) => new_custom.get(k).copied().unwrap_or(0),
                    None => 0,
                },
            }
        };

        for (id, vectors, payload, key) in &points {
            let shard = route(id, key);
            let coll = self.coll_name(new_gen, shard);
            for (name, vec) in vectors {
                let mut input = PointInput::new(id.clone(), name, vec.clone());
                if let Some(payload) = payload {
                    input = input.with_payload(payload.clone());
                }
                self.write_to_shard(&new_replicas[shard as usize], &coll, input)?;
            }
        }

        hook();

        let mut st = self.state.write();
        st.generation = new_gen;
        st.shard_number = new_shard_number;
        st.custom_keys = new_custom;
        st.shard_replicas = new_replicas;
        Ok(())
    }

    // --- helpers -----------------------------------------------------------

    fn coll_name(&self, generation: u32, shard: u32) -> String {
        format!("{}#g{}s{}", self.spec.collection, generation, shard)
    }

    fn ensure_collections(&self, generation: u32, shard_number: u32) -> Result<(), ShardError> {
        for node in self.cluster.nodes() {
            for shard in 0..shard_number {
                let coll = self.coll_name(generation, shard);
                if node
                    .engine()
                    .describe_collection(&self.spec.namespace, &coll)
                    .is_none()
                {
                    let spec = CollectionSpec::new(&self.spec.namespace, &coll).with_vector(
                        &self.spec.vector,
                        self.spec.dim,
                        self.spec.metric,
                        self.spec.datatype,
                        self.spec.index,
                    );
                    node.engine().create_collection_now(spec)?;
                }
            }
        }
        Ok(())
    }

    fn plan_all(
        &self,
        generation: u32,
        shard_number: u32,
    ) -> Result<Vec<Vec<String>>, ShardError> {
        let mut out = Vec::with_capacity(shard_number as usize);
        for shard in 0..shard_number {
            let container = self.coll_name(generation, shard);
            let targets: PlacementPlan = plan_replicas(&self.plan_request(&container))?;
            out.push(targets.targets);
        }
        Ok(out)
    }

    fn plan_request(&self, container: &str) -> PlanRequest {
        let candidates: Vec<NodeTopo> = self
            .cluster
            .nodes()
            .iter()
            .map(|n| NodeTopo {
                name: n.name.clone(),
                labels: n.labels.clone(),
                quorum_domain: n.quorum_domain.clone(),
                no_tenant_data: false,
            })
            .collect();
        PlanRequest {
            container: container.to_string(),
            replication_factor: self.spec.replication_factor,
            anti_affinity_keys: Vec::new(),
            topology_ladder: self.spec.topology_ladder.clone(),
            candidates,
        }
    }

    fn write_to_shard(
        &self,
        replicas: &[String],
        coll: &str,
        input: PointInput,
    ) -> Result<(), ShardError> {
        for node in replicas {
            if self.cluster.is_healthy(node) {
                if let Some(n) = self.cluster.node(node) {
                    n.engine().upsert_now(&self.spec.namespace, coll, vec![input.clone()])?;
                }
            }
        }
        Ok(())
    }
}

/// The write consistency → the `004` write fan-out level (semantics not
/// redefined; only the vector-facing knob maps onto it).
fn write_level(ordering: WriteOrdering) -> QuorumLevel {
    match ordering {
        WriteOrdering::Weak => QuorumLevel::One,
        WriteOrdering::Medium => QuorumLevel::Quorum,
        WriteOrdering::Strong => QuorumLevel::All,
    }
}

/// The read consistency → the `004` read fan-out level.
fn read_level(read: ReadConsistency) -> QuorumLevel {
    match read {
        ReadConsistency::Majority | ReadConsistency::Quorum => QuorumLevel::Quorum,
        ReadConsistency::All => QuorumLevel::All,
    }
}

/// A stable shard key string for a JSON value.
fn key_string(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn id_key(shard: u32) -> Vec<u8> {
    format!("shard:{shard}").into_bytes()
}

/// FNV-1a — a stable, dependency-free auto-shard router.
fn fnv1a(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in bytes {
        hash ^= *b as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn cluster3() -> VectorCluster {
        let mut c = VectorCluster::new("lab");
        c.add_node_with_az("n1", "a");
        c.add_node_with_az("n2", "b");
        c.add_node_with_az("n3", "c");
        c
    }

    fn spec(method: ShardingMethod, shards: u32, rf: u32) -> ShardSpec {
        let mut s = ShardSpec::new("ns", "coll", "dense", 2, "euclid");
        s.method = method;
        s.shard_number = shards;
        s.replication_factor = rf;
        s.shard_keys = vec!["red".into(), "blue".into()];
        s
    }

    #[test]
    fn auto_routing_is_stable_and_in_range() {
        let engine = VectorEngine::new();
        drop(engine);
        let c = DistributedCollection::create(cluster3(), spec(ShardingMethod::Auto, 4, 1)).unwrap();
        for i in 0..20 {
            let id = format!("p{i}");
            let s = c.shard_of(&id, None);
            assert!(s < 4);
            assert_eq!(s, c.shard_of(&id, None), "routing is deterministic");
        }
    }

    #[test]
    fn custom_routing_targets_the_key_shard_and_defaults_absent_keys() {
        let c =
            DistributedCollection::create(cluster3(), spec(ShardingMethod::Custom, 2, 1)).unwrap();
        assert_eq!(c.shard_of("r", Some(&json!("red"))), 0);
        assert_eq!(c.shard_of("b", Some(&json!("blue"))), 1);
        assert_eq!(c.shard_of("x", None), 0);
        assert_eq!(c.shards_for(Some(&json!("blue"))), vec![1]);
        assert_eq!(c.shards_for(None), vec![0, 1]);
    }

    #[test]
    fn write_level_maps_the_knob_onto_placement_quorum() {
        assert_eq!(write_level(WriteOrdering::Weak), QuorumLevel::One);
        assert_eq!(write_level(WriteOrdering::Medium), QuorumLevel::Quorum);
        assert_eq!(write_level(WriteOrdering::Strong), QuorumLevel::All);
    }

    #[test]
    fn memory_mode_ack_is_not_crash_durable_and_cannot_satisfy_a_durable_write() {
        let mut c = VectorCluster::new("lab");
        c.add_node_with_az("n1", "a");
        c.set_persistent("n1", false);
        let coll =
            DistributedCollection::create(c, spec(ShardingMethod::Auto, 1, 1)).unwrap();
        let err = coll
            .upsert_with_consistency("p", vec![1.0, 0.0], None, WriteOrdering::Strong)
            .expect_err("a memory-mode replica cannot satisfy a durable write level");
        assert!(matches!(
            err,
            ShardError::ConsistencyUnmet { consistency: "strong", .. }
        ));
        assert_eq!(coll.total_point_count(), 0, "the refused write is rolled back");
    }
}
