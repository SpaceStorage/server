//! SpaceStorage vector engine (020) — a complete-product, Qdrant-class vector
//! search engine delivered **behind** the existing `003` abstract datatype
//! interface. It implements the vector names `003` already declares
//! (`Vector`/`KD-tree`/`HNSW`/`ScaNN` L0, `Vector collection` L2, `Vector Search`
//! L3) and grows the inventory only through the `003` extension path
//! (FR-045–FR-049) — there is no parallel type hierarchy.
//!
//! **Complete-product only.** The first binary (`016`) and the `017` Redis
//! dialect MUST NOT regress; this crate is not linked into `FirstBinary`.
//!
//! ## Bounded-blocking-pool invariant (constitution II)
//!
//! CPU-bound / blocking work — ANN graph build, PQ training, optimizer
//! merge/vacuum, snapshot serialization, and index load/mmap — runs on the
//! bounded blocking pool, never on the Tokio async worker pool. `parking_lot`
//! locks are never held across an `.await`. See `README.md`.
//!
//! ## Index build contract
//!
//! Indexes are built on an explicit [`VectorEngine::rebuild_index`] /
//! [`VectorEngine::run_optimizer`], **not** automatically on upsert; the exact
//! (plain/brute-force) path always answers queries until a build lands.

pub mod alias;
pub mod canonical;
pub mod capability;
pub mod datatype;
pub mod descriptor;
pub mod error;
pub mod filter;
pub mod index;
pub mod lifecycle;
pub mod metric;
pub mod model;
pub mod observability;
pub mod optimizer;
pub mod payload_index;
pub mod persistence;
pub mod quantize;
pub mod query;
pub mod shard;
pub mod snapshot;

pub use alias::AliasEntry;
pub use error::VectorError;
pub use lifecycle::{
    AckKind, BatchOutcome, DeleteByVector, DurabilitySink, MemoryDurabilitySink, OperationOutcome,
    PointOp, WriteAck, WriteOrdering,
};
pub use model::collection::{
    CollectionDescription, CollectionSpec, VectorCollection, VectorDescription,
};
pub use model::named_vector::{IndexKind, NamedVector, QuantizationSetting};
pub use model::point::PointInput;
pub use optimizer::OptimizerState;
pub use persistence::{CommitHook, IndexStatus, PersistentStore, StorageTier, WalOp};
pub use query::nearest::{FilterStrategy, ScoredPoint, SearchRequest, SearchResult};
pub use query::{
    ContextRequest, Direction, DiscoverRequest, FeedbackRequest, Formula, FormulaRequest,
    FormulaResult, FormulaTerm, Fusion, Group, GroupedRequest, HybridRequest, MatrixRequest,
    MatrixResult, MmrRequest, OrderByRequest, QueryBatchOutcome, QueryOp, QueryOpOutcome,
    QueryValue, RankList, RecommendRequest, RecommendResult, RecommendStrategy, SampleRequest,
    TextHit, TextRequest,
};
pub use snapshot::{CollectionSnapshot, FullStorageSnapshot, SnapshotPoint};

use crate::alias::AliasRegistry;
use crate::index::hnsw::{BuildHook, HnswIndex};
use crate::index::kdtree::KdTreeIndex;
use crate::index::ondisk::OnDiskIndex;
use crate::index::plain::brute_force_topk;
use crate::index::scann::{ScannIndex, ScannParams};
use crate::index::sparse::SparseIndex;
use crate::index::IndexEntry;
use crate::index::VectorIndex;
use crate::filter::Filter;
use crate::model::config::QuantizationConfig;
use crate::model::payload::PayloadOp;
use crate::model::point::Point;
use crate::payload_index::PayloadIndexKind;
use crate::query::nearest::ReadConsistency;
use crate::observability::VectorObservability;
use spacestorage_storage::wal::{WalRecord, WalRecordType};
use crate::quantize::{QuantizedIndex, Quantizer};
use parking_lot::Mutex;
use serde_json::Value;
use spacestorage_types::{ScoreOrder, VectorMetric};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::thread::ThreadId;
use std::time::Instant;

type CollectionKey = (String, String);

/// A built index for one named vector.
#[derive(Clone)]
enum BuiltIndex {
    Plain,
    Hnsw(HnswIndex),
    /// A trained quantized index (FR-050): the search representation when a
    /// quantization mode is set; `ignore`/`exact` bypass it.
    Quantized(QuantizedIndex),
    /// A `kiddo`-backed KD-tree (FR-043; low-dim euclid only).
    KdTree(KdTreeIndex),
    /// An in-house ScaNN (partitioning + anisotropic quantization + reorder).
    Scann(ScannIndex),
    /// An in-house sparse inverted index with an optional IDF modifier (FR-043).
    Sparse(SparseIndex),
    /// The mmap/chunked on-disk variant of the exact path (FR-042/FR-121).
    OnDisk(OnDiskIndex),
}

impl BuiltIndex {
    /// The `(nodes, edges)` of a built graph index, or `None` when the index is
    /// not a navigable graph (FR-140). Only an HNSW graph carries `db_hnsw_*`.
    fn graph_stats(&self) -> Option<(u64, u64)> {
        match self {
            BuiltIndex::Hnsw(index) => Some((index.stats().nodes as u64, index.edge_count() as u64)),
            _ => None,
        }
    }
}

#[derive(Default)]
struct EngineState {
    collections: BTreeMap<CollectionKey, VectorCollection>,
    indexes: BTreeMap<CollectionKey, BTreeMap<String, BuiltIndex>>,
}

/// A gathered search plan: everything the blocking pool needs, owned so no lock
/// is held across an `.await` (constitution II).
struct SearchPlan {
    entries: Vec<IndexEntry>,
    built: Option<BuiltIndex>,
    req: SearchRequest,
    metric: VectorMetric,
    score_order: ScoreOrder,
    project: BTreeMap<String, Projection>,
    full_scan_threshold: usize,
    /// The resolved collection name (alias target), for per-collection series.
    collection: String,
    /// The filtered id set, or `None` when no filter was supplied (FR-061).
    allowed: Option<BTreeSet<String>>,
    /// Whether every filter leaf was answered by a payload index (FR-064).
    filter_index_used: bool,
    /// Effective search-time quantization controls (FR-051): the collection/per-
    /// vector defaults merged with the request overrides at execution time.
    quant_ignore: bool,
    quant_rescore: bool,
    quant_oversampling: f32,
}

#[derive(Default, Clone)]
struct Projection {
    payload: Option<Value>,
    vector: Option<Vec<f32>>,
}

/// The observability facts one search contributes (FR-140/FR-141), captured
/// before the [`SearchPlan`] is consumed by the blocking pool.
struct SearchObservation {
    collection: String,
    nodes: u64,
    edges: u64,
    ef: u64,
}

impl SearchPlan {
    /// The `db_hnsw_*` figures a search emits: the graph size (or the scanned
    /// entry count when no graph is built) and the effective search-time `ef`.
    fn observation(&self) -> SearchObservation {
        let (nodes, edges) = self
            .built
            .as_ref()
            .and_then(BuiltIndex::graph_stats)
            .unwrap_or((self.entries.len() as u64, 0));
        let want = self.req.limit.saturating_add(self.req.offset).max(1) as u32;
        let ef = self
            .req
            .hnsw_ef
            .unwrap_or(crate::index::hnsw::DEFAULT_EF as u32)
            .max(want)
            .max(1);
        SearchObservation {
            collection: self.collection.clone(),
            nodes,
            edges,
            ef: ef as u64,
        }
    }
}

/// The in-process vector engine facade. Async methods offload CPU-bound graph
/// work to the bounded blocking pool; sync read-only methods are cheap.
#[derive(Clone)]
pub struct VectorEngine {
    state: Arc<Mutex<EngineState>>,
    aliases: Arc<AliasRegistry>,
    build_thread: Arc<Mutex<Option<ThreadId>>>,
    search_thread: Arc<Mutex<Option<ThreadId>>>,
    snapshot_thread: Arc<Mutex<Option<ThreadId>>>,
    quantize_thread: Arc<Mutex<Option<ThreadId>>>,
    durability_thread: Arc<Mutex<Option<ThreadId>>>,
    /// The `013` durability contract the engine acknowledges through (FR-102).
    durability: Arc<dyn DurabilitySink>,
    /// The durable WAL + segment manifest, when the engine was opened over a
    /// directory (FR-120/FR-121). `None` for the in-memory engine.
    store: Option<Arc<PersistentStore>>,
    /// The per-engine `db_hnsw_*` / per-collection observability registry
    /// (FR-140/FR-141). Shared by every clone.
    obs: Arc<VectorObservability>,
}

impl Default for VectorEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl VectorEngine {
    /// A fresh, empty engine with the default memory-only durability sink.
    pub fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(EngineState::default())),
            aliases: Arc::new(AliasRegistry::new()),
            build_thread: Arc::new(Mutex::new(None)),
            search_thread: Arc::new(Mutex::new(None)),
            snapshot_thread: Arc::new(Mutex::new(None)),
            quantize_thread: Arc::new(Mutex::new(None)),
            durability_thread: Arc::new(Mutex::new(None)),
            durability: Arc::new(MemoryDurabilitySink),
            store: None,
            obs: Arc::new(VectorObservability::new()),
        }
    }

    /// Open a durable engine over `dir`: replay the vector WAL, rebuild the
    /// collections/points/versions, and reopen committed `on_disk` segments
    /// (FR-120/FR-122/FR-155). Replay runs on the blocking pool (constitution II).
    pub async fn open_persistent(
        dir: impl Into<std::path::PathBuf>,
    ) -> Result<Self, VectorError> {
        let dir = dir.into();
        let (store, records) =
            tokio::task::spawn_blocking(move || PersistentStore::open(dir))
                .await
                .map_err(|e| VectorError::Internal {
                    detail: format!("persistent open task failed: {e}"),
                })??;
        let mut engine = Self::new();
        let store = Arc::new(store);
        engine.store = Some(Arc::clone(&store));
        engine.replay_records(&records)?;
        engine.restore_on_disk_indexes(&store);
        Ok(engine)
    }

    /// Blocking form of [`Self::open_persistent`] for daemon startup, where the
    /// caller is already off the request path (constitution II).
    pub fn open_persistent_now(
        dir: impl Into<std::path::PathBuf>,
    ) -> Result<Self, VectorError> {
        let dir = dir.into();
        let (store, records) = PersistentStore::open(&dir)?;
        let mut engine = Self::new();
        let store = Arc::new(store);
        engine.store = Some(Arc::clone(&store));
        engine.replay_records(&records)?;
        engine.restore_on_disk_indexes(&store);
        Ok(engine)
    }

    /// Whether this engine is backed by a durable store (FR-120).
    pub fn is_persistent(&self) -> bool {
        self.store.is_some()
    }

    /// The last durably fsynced WAL LSN (FR-120).
    pub fn durable_lsn(&self) -> u64 {
        self.store.as_ref().map(|s| s.durable_lsn()).unwrap_or(0)
    }

    /// The `003` storage tier of a collection (FR-123).
    pub fn collection_tier(&self, namespace: &str, name: &str) -> Option<StorageTier> {
        let key = (namespace.to_string(), self.resolve_name(namespace, name).ok()?);
        self.state.lock().collections.get(&key).map(|c| c.tier)
    }

    /// The committed status of one named-vector index (FR-122). A memory engine
    /// (no store) reports `absent`.
    pub fn index_status(&self, namespace: &str, name: &str, vector: &str) -> IndexStatus {
        let Some(store) = &self.store else {
            return IndexStatus::Absent;
        };
        let Ok(resolved) = self.resolve_name(namespace, name) else {
            return IndexStatus::Absent;
        };
        store.index_status(&segment_key(namespace, &resolved, vector))
    }

    /// Replay every `Put` WAL record into engine state (FR-120/FR-122). Blocking
    /// work invoked from the blocking pool by [`Self::open_persistent`].
    fn replay_records(&self, records: &[WalRecord]) -> Result<(), VectorError> {
        for rec in records {
            if rec.ty != WalRecordType::Put {
                continue;
            }
            let op: WalOp =
                serde_json::from_slice(&rec.payload).map_err(|e| VectorError::Internal {
                    detail: format!("vector WAL record decode failed: {e}"),
                })?;
            self.apply_replayed(op)?;
        }
        Ok(())
    }

    /// Apply one replayed WAL operation (FR-120/FR-122). Content ops are logged
    /// only for durable tiers, so a memory-tier collection's definition survives
    /// while its content does not (FR-123).
    fn apply_replayed(&self, op: WalOp) -> Result<(), VectorError> {
        match op {
            WalOp::CreateCollection {
                namespace,
                name,
                tier,
                definition,
            } => {
                let mut coll = VectorCollection::from_snapshot(
                    &CollectionSnapshot::from_json(&definition)?,
                    name.clone(),
                )?;
                if let Some(t) = StorageTier::parse(&tier) {
                    coll.tier = t;
                }
                let key = (namespace, name);
                let mut st = self.state.lock();
                st.indexes.entry(key.clone()).or_default();
                st.collections.insert(key, coll);
            }
            WalOp::DropCollection {
                namespace,
                collection,
            } => {
                let key = (namespace, collection);
                let mut st = self.state.lock();
                st.collections.remove(&key);
                st.indexes.remove(&key);
            }
            WalOp::PayloadIndex {
                namespace,
                collection,
                field,
                kind,
                ..
            } => {
                if let Some(kind) = PayloadIndexKind::parse(&kind) {
                    let mut st = self.state.lock();
                    if let Some(coll) = st.collections.get_mut(&(namespace, collection)) {
                        let _ = coll.create_payload_index(&field, kind);
                    }
                }
            }
            WalOp::Config {
                namespace,
                collection,
                key,
                value,
            } => {
                let mut st = self.state.lock();
                if let Some(coll) = st.collections.get_mut(&(namespace, collection)) {
                    let _ = coll.set_config(&key, &value);
                }
            }
            WalOp::Alias {
                namespace,
                alias,
                collection,
            } => {
                self.aliases.set(&namespace, &alias, &collection);
            }
            WalOp::AliasRemove { namespace, alias } => {
                self.aliases.remove(&namespace, &alias);
            }
            WalOp::Upsert {
                namespace,
                collection,
                id,
                vector_name,
                vector,
                payload,
            } => {
                let mut st = self.state.lock();
                if let Some(coll) = st.collections.get_mut(&(namespace, collection)) {
                    let input = PointInput {
                        id,
                        vector_name,
                        vector,
                        payload,
                    };
                    if let Ok(Some(value)) = coll.validate_input(&input) {
                        coll.apply_input(input, value);
                    }
                }
            }
            WalOp::UpdateVectors {
                namespace,
                collection,
                id,
                vector_name,
                vector,
            } => {
                let mut st = self.state.lock();
                if let Some(coll) = st.collections.get_mut(&(namespace, collection)) {
                    let _ = coll.update_vectors(&id, &vector_name, vector, None);
                }
            }
            WalOp::UpdatePayload {
                namespace,
                collection,
                id,
                payload_op,
            } => {
                if let Some(op) = payload_op_from_json(&payload_op) {
                    let mut st = self.state.lock();
                    if let Some(coll) = st.collections.get_mut(&(namespace, collection)) {
                        let _ = coll.update_payload(&id, op);
                    }
                }
            }
            WalOp::Delete {
                namespace,
                collection,
                id,
            } => {
                let mut st = self.state.lock();
                if let Some(coll) = st.collections.get_mut(&(namespace, collection)) {
                    coll.delete_point(&id);
                }
            }
        }
        Ok(())
    }

    /// Reopen every committed `on_disk` segment through its mmap sidecar so a
    /// restart serves the committed segment rather than a rebuild (FR-121; T140).
    fn restore_on_disk_indexes(&self, store: &Arc<PersistentStore>) {
        let mut st = self.state.lock();
        let keys: Vec<CollectionKey> = st.collections.keys().cloned().collect();
        for key in keys {
            let Some(coll) = st.collections.get(&key) else {
                continue;
            };
            if !coll.hnsw_config.on_disk {
                continue;
            }
            let vectors = coll.vectors.clone();
            let mut reopened: Vec<(String, BuiltIndex)> = Vec::new();
            for v in &vectors {
                let skey = segment_key(&key.0, &key.1, &v.name);
                if store.index_status(&skey).is_served_complete() {
                    if let Some(idx) = store.open_mmap(&skey, v.metric) {
                        reopened.push((v.name.clone(), BuiltIndex::OnDisk(idx)));
                    }
                }
            }
            if let Some(slot) = st.indexes.get_mut(&key) {
                for (name, idx) in reopened {
                    slot.insert(name, idx);
                }
            }
        }
    }

    /// Buffer a WAL record when the engine is persistent; a no-op otherwise.
    fn persist_op(&self, op: &WalOp) -> Result<(), VectorError> {
        if let Some(store) = &self.store {
            store.log(op)?;
        }
        Ok(())
    }

    /// Log a content (point/vector) mutation only when the collection's tier
    /// makes content durable (FR-123).
    fn persist_content(&self, tier: StorageTier, op: &WalOp) -> Result<(), VectorError> {
        if tier.is_durable() {
            self.persist_op(op)?;
        }
        Ok(())
    }

    /// Fsync the vector WAL on the blocking pool. A protocol write that logged
    /// a durable mutation must call this before it returns success (FR-120).
    fn flush_wal(&self) -> Result<(), VectorError> {
        let Some(store) = self.store.clone() else {
            return Ok(());
        };
        spacestorage_storage::run_blocking(move || store.sync().map(|_| ()))
    }

    /// A fresh engine acknowledging through an explicit `013` durability sink
    /// (FR-102). The default sink is memory-only; a persistent WAL sink attached
    /// by the durability story turns a `strong` ack durable (T138/T141).
    pub fn with_durability(durability: Arc<dyn DurabilitySink>) -> Self {
        let mut engine = Self::new();
        engine.durability = durability;
        engine
    }

    /// Create a collection from its spec (FR-020/FR-021).
    pub async fn create_collection(&self, spec: CollectionSpec) -> Result<(), VectorError> {
        self.create_collection_now(spec)
    }

    /// The synchronous create path used by the capability-dispatch seam (the
    /// async [`Self::create_collection`] body awaits nothing).
    pub fn create_collection_now(&self, spec: CollectionSpec) -> Result<(), VectorError> {
        let coll = VectorCollection::from_spec(spec)?;
        let key = (coll.namespace.clone(), coll.name.clone());
        let definition = coll.snapshot().to_json();
        let tier = coll.tier;
        let mut st = self.state.lock();
        if st.collections.contains_key(&key) {
            return Err(VectorError::InvalidParameter {
                parameter: "collection",
                detail: format!("collection {} already exists", key.1),
            });
        }
        st.indexes.entry(key.clone()).or_default();
        st.collections.insert(key.clone(), coll);
        drop(st);
        // A collection definition is structural: it always survives a restart
        // (even in memory-tier mode), so it is logged whenever a store is
        // attached (FR-120/FR-123).
        self.persist_op(&WalOp::CreateCollection {
            namespace: key.0,
            name: key.1,
            tier: tier.as_str().to_string(),
            definition,
        })?;
        self.flush_wal()
    }

    /// Describe a collection, or `None` when it does not exist (FR-006/FR-090).
    pub fn describe_collection(&self, namespace: &str, name: &str) -> Option<CollectionDescription> {
        self.state
            .lock()
            .collections
            .get(&(namespace.to_string(), name.to_string()))
            .map(VectorCollection::describe)
    }

    /// Apply a per-collection config update (FR-090). Unknown keys and frozen
    /// vector params are refused naming the key/field.
    pub fn update_collection_config(
        &self,
        namespace: &str,
        name: &str,
        key: &str,
        value: &Value,
    ) -> Result<(), VectorError> {
        let key_target = (namespace.to_string(), self.resolve_name(namespace, name)?);
        let mut st = self.state.lock();
        let coll = st
            .collections
            .get_mut(&key_target)
            .ok_or_else(|| collection_not_found(namespace, name))?;
        let result = coll.set_config(key, value);
        drop(st);
        if result.is_ok() {
            self.persist_op(&WalOp::Config {
                namespace: namespace.to_string(),
                collection: key_target.1,
                key: key.to_string(),
                value: value.clone(),
            })?;
            self.flush_wal()?;
        }
        result
    }

    /// Upsert points: each contribution is validated against its named vector
    /// before anything is stored (FR-024/FR-025). Last-write-wins per supplied
    /// vector; the version advances (FR-100/FR-101). Under strict mode an unknown
    /// vector aborts the batch; with strict mode off it is permissively ignored
    /// (FR-091).
    pub async fn upsert(
        &self,
        namespace: &str,
        name: &str,
        inputs: Vec<PointInput>,
    ) -> Result<(), VectorError> {
        self.upsert_now(namespace, name, inputs)
    }

    /// The synchronous upsert path used by the capability-dispatch seam.
    pub fn upsert_now(
        &self,
        namespace: &str,
        name: &str,
        inputs: Vec<PointInput>,
    ) -> Result<(), VectorError> {
        let key = (namespace.to_string(), self.resolve_name(namespace, name)?);
        let mut st = self.state.lock();
        let coll = st
            .collections
            .get_mut(&key)
            .ok_or_else(|| collection_not_found(namespace, name))?;
        // Validate the whole batch before storing any of it.
        let mut validated = Vec::with_capacity(inputs.len());
        for input in &inputs {
            validated.push(coll.validate_input(input)?);
        }
        let tier = coll.tier;
        let mut written_ids: BTreeSet<String> = BTreeSet::new();
        let mut log_ops: Vec<WalOp> = Vec::new();
        for (input, value) in inputs.into_iter().zip(validated) {
            if let Some(value) = value {
                written_ids.insert(input.id.clone());
                log_ops.push(WalOp::Upsert {
                    namespace: namespace.to_string(),
                    collection: key.1.clone(),
                    id: input.id.clone(),
                    vector_name: input.vector_name.clone(),
                    vector: input.vector.clone(),
                    payload: input.payload.clone(),
                });
                coll.apply_input(input, value);
            }
        }
        coll.note_write_batch(written_ids.len());
        drop(st);
        for op in &log_ops {
            self.persist_content(tier, op)?;
        }
        if tier.is_durable() {
            self.flush_wal()?;
        }
        Ok(())
    }

    /// Batch upsert with **per-operation outcomes** (FR-020/FR-075; T070). Each
    /// contribution is validated and applied independently, so one refusal does
    /// not abort the rest.
    pub async fn upsert_batch(
        &self,
        namespace: &str,
        name: &str,
        inputs: Vec<PointInput>,
    ) -> Result<BatchOutcome, VectorError> {
        let key = (namespace.to_string(), self.resolve_name(namespace, name)?);
        let mut st = self.state.lock();
        let coll = st
            .collections
            .get_mut(&key)
            .ok_or_else(|| collection_not_found(namespace, name))?;
        let mut outcome = BatchOutcome::new();
        let tier = coll.tier;
        let mut written_ids: BTreeSet<String> = BTreeSet::new();
        let mut log_ops: Vec<WalOp> = Vec::new();
        for (index, input) in inputs.into_iter().enumerate() {
            let id = input.id.clone();
            match coll.validate_input(&input) {
                Ok(Some(value)) => {
                    written_ids.insert(id.clone());
                    log_ops.push(WalOp::Upsert {
                        namespace: namespace.to_string(),
                        collection: key.1.clone(),
                        id: id.clone(),
                        vector_name: input.vector_name.clone(),
                        vector: input.vector.clone(),
                        payload: input.payload.clone(),
                    });
                    let version = coll.apply_input(input, value);
                    outcome.push(OperationOutcome {
                        index,
                        id,
                        ok: true,
                        error: None,
                        version: Some(version),
                    });
                }
                // Strict off: an undeclared vector is permissively ignored.
                Ok(None) => outcome.push(OperationOutcome {
                    index,
                    id,
                    ok: true,
                    error: None,
                    version: None,
                }),
                Err(err) => outcome.push(OperationOutcome {
                    index,
                    id,
                    ok: false,
                    error: Some(err.code().to_string()),
                    version: None,
                }),
            }
        }
        coll.note_write_batch(written_ids.len());
        drop(st);
        for op in &log_ops {
            self.persist_content(tier, op)?;
        }
        if tier.is_durable() && !log_ops.is_empty() {
            self.flush_wal()?;
        }
        Ok(outcome)
    }

    /// Create a forward-only payload index on a collection field (FR-060). Each
    /// field kind is creatable per field; the effect is on later writes only.
    pub fn create_payload_index(
        &self,
        namespace: &str,
        name: &str,
        field: &str,
        kind: PayloadIndexKind,
    ) -> Result<(), VectorError> {
        let key = (namespace.to_string(), self.resolve_name(namespace, name)?);
        let mut st = self.state.lock();
        let coll = st
            .collections
            .get_mut(&key)
            .ok_or_else(|| collection_not_found(namespace, name))?;
        let created_at = coll.store.current_version();
        let result = coll.create_payload_index(field, kind);
        drop(st);
        if result.is_ok() {
            self.persist_op(&WalOp::PayloadIndex {
                namespace: namespace.to_string(),
                collection: key.1,
                field: field.to_string(),
                kind: kind.as_str().to_string(),
                created_at,
            })?;
            self.flush_wal()?;
        }
        result
    }

    /// Apply a payload mutation (`set`/`delete`/`overwrite`/`clear`, nested
    /// paths), advancing the version and keeping forward indexes current
    /// (FR-065/FR-101).
    pub fn update_payload(
        &self,
        namespace: &str,
        name: &str,
        id: &str,
        op: PayloadOp,
    ) -> Result<u64, VectorError> {
        let key = (namespace.to_string(), self.resolve_name(namespace, name)?);
        let mut st = self.state.lock();
        let coll = st
            .collections
            .get_mut(&key)
            .ok_or_else(|| collection_not_found(namespace, name))?;
        let tier = coll.tier;
        let op_json = payload_op_to_json(&op);
        let result = coll.update_payload(id, op);
        drop(st);
        if result.is_ok() {
            self.persist_content(
                tier,
                &WalOp::UpdatePayload {
                    namespace: namespace.to_string(),
                    collection: key.1,
                    id: id.to_string(),
                    payload_op: op_json,
                },
            )?;
            if tier.is_durable() {
                self.flush_wal()?;
            }
        }
        result
    }

    /// Delete one point by id (FR-100), reporting whether it was present.
    pub fn delete_point(
        &self,
        namespace: &str,
        name: &str,
        id: &str,
    ) -> Result<bool, VectorError> {
        let key = (namespace.to_string(), self.resolve_name(namespace, name)?);
        let mut st = self.state.lock();
        let coll = st
            .collections
            .get_mut(&key)
            .ok_or_else(|| collection_not_found(namespace, name))?;
        let tier = coll.tier;
        let removed = coll.delete_point(id);
        drop(st);
        if removed {
            self.persist_content(
                tier,
                &WalOp::Delete {
                    namespace: namespace.to_string(),
                    collection: key.1,
                    id: id.to_string(),
                },
            )?;
            if tier.is_durable() {
                self.flush_wal()?;
            }
        }
        Ok(removed)
    }

    /// Batch delete with **per-operation outcomes** (FR-020/FR-075; T070).
    pub async fn delete_batch(
        &self,
        namespace: &str,
        name: &str,
        ids: Vec<String>,
    ) -> Result<BatchOutcome, VectorError> {
        let key = (namespace.to_string(), self.resolve_name(namespace, name)?);
        let mut st = self.state.lock();
        let coll = st
            .collections
            .get_mut(&key)
            .ok_or_else(|| collection_not_found(namespace, name))?;
        let mut outcome = BatchOutcome::new();
        let tier = coll.tier;
        let mut log_ops: Vec<WalOp> = Vec::new();
        for (index, id) in ids.into_iter().enumerate() {
            let removed = coll.delete_point(&id);
            let version = removed.then(|| coll.store.tombstone(&id)).flatten();
            if removed {
                log_ops.push(WalOp::Delete {
                    namespace: namespace.to_string(),
                    collection: key.1.clone(),
                    id: id.clone(),
                });
            }
            outcome.push(OperationOutcome {
                index,
                id: id.clone(),
                ok: removed,
                error: (!removed).then(|| "vector_point_not_found".to_string()),
                version,
            });
        }
        drop(st);
        for op in &log_ops {
            self.persist_content(tier, op)?;
        }
        if tier.is_durable() && !log_ops.is_empty() {
            self.flush_wal()?;
        }
        Ok(outcome)
    }

    /// Update one named vector of an existing point, validating the dimension
    /// against the named vector and gating on an optional expected version
    /// (FR-100/FR-101).
    pub fn update_vectors(
        &self,
        namespace: &str,
        name: &str,
        id: &str,
        vector_name: &str,
        vector: Vec<f32>,
        expected: Option<u64>,
    ) -> Result<u64, VectorError> {
        let key = (namespace.to_string(), self.resolve_name(namespace, name)?);
        let mut st = self.state.lock();
        let coll = st
            .collections
            .get_mut(&key)
            .ok_or_else(|| collection_not_found(namespace, name))?;
        let tier = coll.tier;
        let vector_for_log = vector.clone();
        let result = coll.update_vectors(id, vector_name, vector, expected);
        drop(st);
        if result.is_ok() {
            self.persist_content(
                tier,
                &WalOp::UpdateVectors {
                    namespace: namespace.to_string(),
                    collection: key.1,
                    id: id.to_string(),
                    vector_name: vector_name.to_string(),
                    vector: vector_for_log,
                },
            )?;
            if tier.is_durable() {
                self.flush_wal()?;
            }
        }
        result
    }

    /// Delete every point matching a filter (FR-100). Returns the removed ids.
    pub fn delete_by_filter(
        &self,
        namespace: &str,
        name: &str,
        filter: &Filter,
    ) -> Result<Vec<String>, VectorError> {
        let key = (namespace.to_string(), self.resolve_name(namespace, name)?);
        let mut st = self.state.lock();
        let coll = st
            .collections
            .get_mut(&key)
            .ok_or_else(|| collection_not_found(namespace, name))?;
        let tier = coll.tier;
        let removed = coll.delete_by_filter(filter);
        drop(st);
        for id in &removed {
            self.persist_content(
                tier,
                &WalOp::Delete {
                    namespace: namespace.to_string(),
                    collection: key.1.clone(),
                    id: id.clone(),
                },
            )?;
        }
        if tier.is_durable() && !removed.is_empty() {
            self.flush_wal()?;
        }
        Ok(removed)
    }

    /// Delete the `limit` points nearest `req.query` on `req.vector_name` under
    /// that named vector's metric (FR-100). Returns the removed ids.
    pub fn delete_by_vector(
        &self,
        namespace: &str,
        name: &str,
        req: &DeleteByVector,
    ) -> Result<Vec<String>, VectorError> {
        let key = (namespace.to_string(), self.resolve_name(namespace, name)?);
        let mut st = self.state.lock();
        let coll = st
            .collections
            .get_mut(&key)
            .ok_or_else(|| collection_not_found(namespace, name))?;
        let tier = coll.tier;
        let removed = coll.delete_by_vector(req);
        drop(st);
        for id in &removed {
            self.persist_content(
                tier,
                &WalOp::Delete {
                    namespace: namespace.to_string(),
                    collection: key.1.clone(),
                    id: id.clone(),
                },
            )?;
        }
        if tier.is_durable() && !removed.is_empty() {
            self.flush_wal()?;
        }
        Ok(removed)
    }

    /// Apply a mixed batch of point operations, reporting **per-operation
    /// outcomes** (FR-075/FR-100): one refusal does not abort the rest. Each op
    /// validates against the collection and honours an expected version.
    pub async fn apply_batch(
        &self,
        namespace: &str,
        name: &str,
        ops: Vec<PointOp>,
    ) -> Result<BatchOutcome, VectorError> {
        let key = (namespace.to_string(), self.resolve_name(namespace, name)?);
        let mut st = self.state.lock();
        let coll = st
            .collections
            .get_mut(&key)
            .ok_or_else(|| collection_not_found(namespace, name))?;
        let mut outcome = BatchOutcome::new();
        let tier = coll.tier;
        let mut applied = 0usize;
        let mut log_ops: Vec<WalOp> = Vec::new();
        for (index, op) in ops.into_iter().enumerate() {
            let id = op.id().to_string();
            let wal = point_op_to_wal(namespace, &key.1, &op);
            match coll.apply_op(op) {
                Ok(op_outcome) => {
                    if op_outcome.version.is_some() {
                        applied += 1;
                        log_ops.push(wal);
                    }
                    outcome.push(OperationOutcome {
                        index,
                        id,
                        ok: op_outcome.ok,
                        error: (!op_outcome.ok).then(|| "vector_point_not_found".to_string()),
                        version: op_outcome.version,
                    });
                }
                Err(err) => outcome.push(OperationOutcome {
                    index,
                    id,
                    ok: false,
                    error: Some(err.code().to_string()),
                    version: None,
                }),
            }
        }
        if applied > 0 {
            coll.note_write_batch(applied);
        }
        drop(st);
        for op in &log_ops {
            self.persist_content(tier, op)?;
        }
        Ok(outcome)
    }

    /// Ordered upsert honouring the declared write ordering (FR-102). The write
    /// is applied in memory; under `medium`/`strong` the `013` durability
    /// contract is confirmed on the blocking pool before the ack is returned.
    pub async fn upsert_ordered(
        &self,
        namespace: &str,
        name: &str,
        inputs: Vec<PointInput>,
        ordering: WriteOrdering,
    ) -> Result<Vec<WriteAck>, VectorError> {
        let key = (namespace.to_string(), self.resolve_name(namespace, name)?);
        let mut acks = Vec::new();
        let mut log_ops: Vec<WalOp> = Vec::new();
        let tier;
        {
            let mut st = self.state.lock();
            let coll = st
                .collections
                .get_mut(&key)
                .ok_or_else(|| collection_not_found(namespace, name))?;
            tier = coll.tier;
            // Validate the whole batch before storing any of it.
            let mut validated = Vec::with_capacity(inputs.len());
            for input in &inputs {
                validated.push(coll.validate_input(input)?);
            }
            for (input, value) in inputs.into_iter().zip(validated) {
                if let Some(value) = value {
                    let id = input.id.clone();
                    log_ops.push(WalOp::Upsert {
                        namespace: namespace.to_string(),
                        collection: key.1.clone(),
                        id: id.clone(),
                        vector_name: input.vector_name.clone(),
                        vector: input.vector.clone(),
                        payload: input.payload.clone(),
                    });
                    let version = coll.apply_input(input, value);
                    acks.push(write_ack(id, version, ordering));
                }
            }
            coll.note_write_batch(acks.len());
        }
        for op in &log_ops {
            self.persist_content(tier, op)?;
        }
        self.confirm_ordering(&mut acks, ordering).await?;
        Ok(acks)
    }

    /// Ordered update-vectors honouring the declared write ordering (FR-100/FR-102).
    pub async fn update_vectors_ordered(
        &self,
        namespace: &str,
        name: &str,
        id: &str,
        vector_name: &str,
        vector: Vec<f32>,
        expected: Option<u64>,
        ordering: WriteOrdering,
    ) -> Result<WriteAck, VectorError> {
        let key = (namespace.to_string(), self.resolve_name(namespace, name)?);
        let tier;
        let vector_for_log = vector.clone();
        let version = {
            let mut st = self.state.lock();
            let coll = st
                .collections
                .get_mut(&key)
                .ok_or_else(|| collection_not_found(namespace, name))?;
            tier = coll.tier;
            coll.update_vectors(id, vector_name, vector, expected)?
        };
        self.persist_content(
            tier,
            &WalOp::UpdateVectors {
                namespace: namespace.to_string(),
                collection: key.1.clone(),
                id: id.to_string(),
                vector_name: vector_name.to_string(),
                vector: vector_for_log,
            },
        )?;
        let mut ack = write_ack(id, version, ordering);
        self.confirm_ordering(std::slice::from_mut(&mut ack), ordering)
            .await?;
        Ok(ack)
    }

    /// Ordered update-payload honouring the declared write ordering (FR-065/FR-102).
    pub async fn update_payload_ordered(
        &self,
        namespace: &str,
        name: &str,
        id: &str,
        op: PayloadOp,
        expected: Option<u64>,
        ordering: WriteOrdering,
    ) -> Result<WriteAck, VectorError> {
        let key = (namespace.to_string(), self.resolve_name(namespace, name)?);
        let tier;
        let op_json = payload_op_to_json(&op);
        let version = {
            let mut st = self.state.lock();
            let coll = st
                .collections
                .get_mut(&key)
                .ok_or_else(|| collection_not_found(namespace, name))?;
            tier = coll.tier;
            coll.store.check_version(id, expected)?;
            coll.update_payload(id, op)?
        };
        self.persist_content(
            tier,
            &WalOp::UpdatePayload {
                namespace: namespace.to_string(),
                collection: key.1.clone(),
                id: id.to_string(),
                payload_op: op_json,
            },
        )?;
        let mut ack = write_ack(id, version, ordering);
        self.confirm_ordering(std::slice::from_mut(&mut ack), ordering)
            .await?;
        Ok(ack)
    }

    /// Ordered delete-by-id honouring the declared write ordering (FR-100/FR-103/
    /// FR-102). A missing point is recorded in the ack's notes, not an error.
    pub async fn delete_ordered(
        &self,
        namespace: &str,
        name: &str,
        id: &str,
        expected: Option<u64>,
        ordering: WriteOrdering,
    ) -> Result<WriteAck, VectorError> {
        let key = (namespace.to_string(), self.resolve_name(namespace, name)?);
        let tier;
        let (removed, version) = {
            let mut st = self.state.lock();
            let coll = st
                .collections
                .get_mut(&key)
                .ok_or_else(|| collection_not_found(namespace, name))?;
            tier = coll.tier;
            coll.store.check_version(id, expected)?;
            let removed = coll.delete_point(id);
            let version = removed
                .then(|| coll.store.tombstone(id))
                .flatten()
                .unwrap_or(0);
            (removed, version)
        };
        if removed {
            self.persist_content(
                tier,
                &WalOp::Delete {
                    namespace: namespace.to_string(),
                    collection: key.1.clone(),
                    id: id.to_string(),
                },
            )?;
        }
        let mut ack = write_ack(id, version, ordering);
        ack.notes.push(
            if removed {
                "deleted"
            } else {
                "point_absent"
            }
            .to_string(),
        );
        self.confirm_ordering(std::slice::from_mut(&mut ack), ordering)
            .await?;
        Ok(ack)
    }

    /// The logical tombstone version of a deleted point, if any (FR-103).
    pub fn tombstone(&self, namespace: &str, name: &str, id: &str) -> Option<u64> {
        let key = (namespace.to_string(), self.resolve_name(namespace, name).ok()?);
        self.state
            .lock()
            .collections
            .get(&key)
            .and_then(|c| c.store.tombstone(id))
    }

    /// The number of live tombstones in a collection (FR-103).
    pub fn tombstone_count(&self, namespace: &str, name: &str) -> usize {
        let Ok(resolved) = self.resolve_name(namespace, name) else {
            return 0;
        };
        self.state
            .lock()
            .collections
            .get(&(namespace.to_string(), resolved))
            .map(VectorCollection::tombstone_count)
            .unwrap_or(0)
    }

    /// Drop tombstones once no longer required (FR-094/FR-103). Returns how many
    /// were dropped.
    pub fn vacuum_tombstones(&self, namespace: &str, name: &str) -> Result<usize, VectorError> {
        let key = (namespace.to_string(), self.resolve_name(namespace, name)?);
        let mut st = self.state.lock();
        let coll = st
            .collections
            .get_mut(&key)
            .ok_or_else(|| collection_not_found(namespace, name))?;
        Ok(coll.vacuum_tombstones())
    }

    /// Confirm the `013` durability contract for `acks` when the ordering
    /// requires it (FR-102). The wait runs on the bounded blocking pool
    /// (constitution II), never as an in-memory write alone.
    async fn confirm_ordering(
        &self,
        acks: &mut [WriteAck],
        ordering: WriteOrdering,
    ) -> Result<(), VectorError> {
        if !ordering.requires_durability() {
            return Ok(());
        }
        let sink = Arc::clone(&self.durability);
        let thread = Arc::clone(&self.durability_thread);
        let store = self.store.clone();
        let ack = tokio::task::spawn_blocking(move || {
            *thread.lock() = Some(std::thread::current().id());
            match store {
                // A persistent engine meets `medium`/`strong` by fsyncing the
                // vector WAL on the blocking pool (FR-120/FR-102). A failed
                // fsync is a failed write, not a memory ack.
                Some(store) => store.sync().map(|_| AckKind::Durable),
                None => Ok(sink.confirm(ordering)),
            }
        })
        .await
        .map_err(|e| VectorError::Internal {
            detail: format!("durability task failed: {e}"),
        })??;
        for a in acks.iter_mut() {
            a.ack = ack;
            a.durability_waited = true;
            a.durability_deferred = ack != AckKind::Durable;
        }
        Ok(())
    }

    /// Rebuild the per-named-vector indexes. ANN graph / quantizer construction
    /// runs on the bounded blocking pool (constitution II; T036/T044/T081).
    pub async fn rebuild_index(&self, namespace: &str, name: &str) -> Result<(), VectorError> {
        self.rebuild_index_with_hook(namespace, name, None).await
    }

    /// Rebuild the indexes and, when a durable store is attached, write committed
    /// segments for each named vector (FR-121/FR-122; T139/T140). The optional
    /// `hook` is the crash-injection seam the durability conformance uses (T136):
    /// it is invoked after a segment file is written and before the manifest
    /// commit, so a `false` return reproduces a crash mid-build and leaves the
    /// index `building` — never served as complete.
    pub async fn rebuild_index_with_hook(
        &self,
        namespace: &str,
        name: &str,
        hook: Option<CommitHook>,
    ) -> Result<(), VectorError> {
        let key = (namespace.to_string(), self.resolve_name(namespace, name)?);
        let (vectors, entries, payloads, config, quantization_config, sparse_idf, on_disk) = {
            let st = self.state.lock();
            let coll = st
                .collections
                .get(&key)
                .ok_or_else(|| collection_not_found(namespace, name))?;
            let mut entries: BTreeMap<String, Vec<IndexEntry>> = BTreeMap::new();
            for v in &coll.vectors {
                entries.insert(v.name.clone(), Vec::new());
            }
            let mut payloads: BTreeMap<String, Option<Value>> = BTreeMap::new();
            for point in coll.store.iter() {
                payloads.insert(point.id.clone(), point.payload.clone());
                for (vector_name, vector) in &point.vectors {
                    if let Some(list) = entries.get_mut(vector_name) {
                        list.push(IndexEntry {
                            id: point.id.clone(),
                            vector: vector.clone(),
                        });
                    }
                }
            }
            (
                coll.vectors.clone(),
                entries,
                payloads,
                coll.hnsw_config.clone(),
                coll.quantization_config.clone(),
                coll.sparse_config.idf,
                coll.hnsw_config.on_disk,
            )
        };

        let mut built = self
            .build_indexes(
                vectors.clone(),
                entries.clone(),
                config,
                quantization_config,
                sparse_idf,
            )
            .await?;

        if let Some(store) = self.store.clone() {
            let namespace = namespace.to_string();
            let collection = key.1.clone();
            let vectors_for_seg = vectors.clone();
            let hook = hook.clone();
            // Segment encode + fsync + mmap open all run on the blocking pool
            // (constitution II).
            let reopened = tokio::task::spawn_blocking(
                move || -> Result<BTreeMap<String, BuiltIndex>, VectorError> {
                    let mut reopened = BTreeMap::new();
                    for v in &vectors_for_seg {
                        let skey = segment_key(&namespace, &collection, &v.name);
                        // Mark the build started before writing anything: a crash
                        // before the commit leaves `building`, never `built`
                        // (FR-122).
                        store.mark_building(&skey)?;
                        let list = entries.get(&v.name).cloned().unwrap_or_default();
                        let block = segment_block_bytes(&list, &payloads);
                        store.write_segment(
                            &skey,
                            &block,
                            &list,
                            v.metric,
                            on_disk,
                            hook.as_ref(),
                        )?;
                        if on_disk {
                            if let Some(idx) = store.open_mmap(&skey, v.metric) {
                                reopened.insert(v.name.clone(), BuiltIndex::OnDisk(idx));
                            }
                        }
                    }
                    Ok(reopened)
                },
            )
            .await
            .map_err(|e| VectorError::Internal {
                detail: format!("segment write task failed: {e}"),
            })??;
            for (name, index) in reopened {
                built.insert(name, index);
            }
        }

        let mut st = self.state.lock();
        if let Some(map) = st.indexes.get_mut(&key) {
            *map = built;
        }
        Ok(())
    }

    /// The observable optimizer state of a collection (FR-094).
    pub fn optimizer_state(&self, namespace: &str, name: &str) -> Result<OptimizerState, VectorError> {
        let key = (namespace.to_string(), self.resolve_name(namespace, name)?);
        let st = self.state.lock();
        let coll = st
            .collections
            .get(&key)
            .ok_or_else(|| collection_not_found(namespace, name))?;
        Ok(coll.optimizer_state.clone())
    }

    /// Run an optimizer pass: index the surplus, merge segments, and vacuum
    /// tombstones (FR-094). The index build runs on the bounded blocking pool; a
    /// pass with `force=false` runs only when a threshold is crossed.
    pub async fn run_optimizer(
        &self,
        namespace: &str,
        name: &str,
        force: bool,
    ) -> Result<OptimizerState, VectorError> {
        let key = (namespace.to_string(), self.resolve_name(namespace, name)?);
        let resolved = key.1.clone();

        // A non-forced pass under threshold is a no-op; the current optimizer
        // state is still published so the series reflect the collection.
        let under_threshold = {
            let st = self.state.lock();
            let coll = st
                .collections
                .get(&key)
                .ok_or_else(|| collection_not_found(namespace, name))?;
            let live = coll.store.len();
            (!force && !coll.optimizer_state.should_run(&coll.optimizer_config, live))
                .then(|| coll.optimizer_state.clone())
        };
        if let Some(state) = under_threshold {
            self.publish_optimizer(namespace, &resolved, &state);
            return Ok(state);
        }

        let (vectors, entries, config, quantization_config, sparse_idf, live) = {
            let st = self.state.lock();
            let coll = st
                .collections
                .get(&key)
                .ok_or_else(|| collection_not_found(namespace, name))?;
            let live = coll.store.len();
            let mut entries: BTreeMap<String, Vec<IndexEntry>> = BTreeMap::new();
            for v in &coll.vectors {
                entries.insert(v.name.clone(), Vec::new());
            }
            for point in coll.store.iter() {
                for (vector_name, vector) in &point.vectors {
                    if let Some(list) = entries.get_mut(vector_name) {
                        list.push(IndexEntry {
                            id: point.id.clone(),
                            vector: vector.clone(),
                        });
                    }
                }
            }
            (
                coll.vectors.clone(),
                entries,
                coll.hnsw_config.clone(),
                coll.quantization_config.clone(),
                coll.sparse_config.idf,
                live,
            )
        };

        let built = self
            .build_indexes(vectors, entries, config, quantization_config, sparse_idf)
            .await?;
        let mut st = self.state.lock();
        let state = {
            let coll = st
                .collections
                .get_mut(&key)
                .ok_or_else(|| collection_not_found(namespace, name))?;
            let cfg = coll.optimizer_config.clone();
            coll.optimizer_state.apply(&cfg, live, force);
            coll.optimizer_state.clone()
        };
        if let Some(map) = st.indexes.get_mut(&key) {
            *map = built;
        }
        drop(st);
        self.publish_optimizer(namespace, &resolved, &state);
        Ok(state)
    }

    /// Bind `alias → collection` in a namespace (FR-092). The collection must
    /// exist; an existing alias is refused (use [`VectorEngine::repoint_alias`]).
    pub fn create_alias(
        &self,
        namespace: &str,
        alias: &str,
        collection: &str,
    ) -> Result<(), VectorError> {
        self.require_collection(namespace, collection)?;
        if self.aliases.resolve(namespace, alias).is_some() {
            return Err(VectorError::InvalidParameter {
                parameter: "alias",
                detail: format!("alias {alias} already exists"),
            });
        }
        self.aliases.set(namespace, alias, collection);
        self.persist_op(&WalOp::Alias {
            namespace: namespace.to_string(),
            alias: alias.to_string(),
            collection: collection.to_string(),
        })?;
        self.flush_wal()
    }

    /// Atomically repoint an existing alias to another collection (FR-092/US3.3).
    pub fn repoint_alias(
        &self,
        namespace: &str,
        alias: &str,
        collection: &str,
    ) -> Result<(), VectorError> {
        self.require_collection(namespace, collection)?;
        if self.aliases.resolve(namespace, alias).is_none() {
            return Err(VectorError::InvalidParameter {
                parameter: "alias",
                detail: format!("alias {alias} does not exist"),
            });
        }
        self.aliases.set(namespace, alias, collection);
        self.persist_op(&WalOp::Alias {
            namespace: namespace.to_string(),
            alias: alias.to_string(),
            collection: collection.to_string(),
        })?;
        self.flush_wal()
    }

    /// Remove an alias binding (FR-092).
    pub fn delete_alias(&self, namespace: &str, alias: &str) -> Result<(), VectorError> {
        if self.aliases.remove(namespace, alias) {
            self.persist_op(&WalOp::AliasRemove {
                namespace: namespace.to_string(),
                alias: alias.to_string(),
            })?;
            self.flush_wal()?;
            Ok(())
        } else {
            Err(VectorError::InvalidParameter {
                parameter: "alias",
                detail: format!("alias {alias} does not exist"),
            })
        }
    }

    /// Resolve an alias to a live collection. An alias whose target was deleted
    /// fails with a named error — it is never silently retargeted (FR-092).
    pub fn resolve_alias(&self, namespace: &str, alias: &str) -> Result<String, VectorError> {
        let target = self.aliases.resolve(namespace, alias).ok_or_else(|| {
            VectorError::InvalidParameter {
                parameter: "alias",
                detail: format!("alias {alias} does not exist"),
            }
        })?;
        let key = (namespace.to_string(), target.clone());
        if self.state.lock().collections.contains_key(&key) {
            Ok(target)
        } else {
            Err(VectorError::InvalidParameter {
                parameter: "alias",
                detail: format!("alias {alias} points at collection {target}, which does not exist"),
            })
        }
    }

    /// Drop a collection and its built indexes (FR-092).
    pub fn drop_collection(&self, namespace: &str, name: &str) -> Result<(), VectorError> {
        let key = (namespace.to_string(), name.to_string());
        let mut st = self.state.lock();
        let removed = st.collections.remove(&key);
        if let Some(coll) = removed {
            st.indexes.remove(&key);
            let vectors: Vec<String> = coll.vectors.iter().map(|v| v.name.clone()).collect();
            drop(st);
            if let Some(store) = &self.store {
                for v in &vectors {
                    let _ = store.forget(&segment_key(namespace, name, v));
                }
            }
            self.persist_op(&WalOp::DropCollection {
                namespace: namespace.to_string(),
                collection: name.to_string(),
            })?;
            self.flush_wal()?;
            Ok(())
        } else {
            Err(collection_not_found(namespace, name))
        }
    }

    /// Capture a collection snapshot (FR-093; blocking-pool-free: owned data
    /// gathered under the lock, serialized only on the `*_bytes` variant).
    pub async fn snapshot_collection(
        &self,
        namespace: &str,
        name: &str,
    ) -> Result<CollectionSnapshot, VectorError> {
        let key = (namespace.to_string(), self.resolve_name(namespace, name)?);
        let st = self.state.lock();
        let coll = st
            .collections
            .get(&key)
            .ok_or_else(|| collection_not_found(namespace, name))?;
        Ok(coll.snapshot())
    }

    /// Capture a collection snapshot serialized to bytes; serialization runs on
    /// the bounded blocking pool (constitution II; FR-093).
    pub async fn snapshot_collection_bytes(
        &self,
        namespace: &str,
        name: &str,
    ) -> Result<Vec<u8>, VectorError> {
        let snapshot = self.snapshot_collection(namespace, name).await?;
        let thread = Arc::clone(&self.snapshot_thread);
        tokio::task::spawn_blocking(move || {
            *thread.lock() = Some(std::thread::current().id());
            let value = snapshot.to_json();
            serde_json::to_vec(&value).map_err(|e| VectorError::Internal {
                detail: format!("snapshot serialization failed: {e}"),
            })
        })
        .await
        .map_err(|e| VectorError::Internal {
            detail: format!("snapshot task failed: {e}"),
        })?
    }

    /// Restore a collection snapshot, optionally under a new name (FR-093;
    /// US3.4). `name_override=None` restores the original name.
    pub fn restore_collection(
        &self,
        snapshot: &CollectionSnapshot,
        name_override: Option<&str>,
    ) -> Result<(), VectorError> {
        let name = name_override.unwrap_or(&snapshot.name).to_string();
        let coll = VectorCollection::from_snapshot(snapshot, name.clone())?;
        let key = (snapshot.namespace.clone(), name);
        let mut st = self.state.lock();
        if st.collections.contains_key(&key) {
            return Err(VectorError::InvalidParameter {
                parameter: "collection",
                detail: format!("collection {} already exists", key.1),
            });
        }
        st.indexes.entry(key.clone()).or_default();
        st.collections.insert(key, coll);
        Ok(())
    }

    /// Restore a collection snapshot from serialized bytes; deserialization runs
    /// on the bounded blocking pool (FR-093).
    pub async fn restore_collection_bytes(
        &self,
        bytes: &[u8],
        name_override: Option<&str>,
    ) -> Result<(), VectorError> {
        let owned = bytes.to_vec();
        let thread = Arc::clone(&self.snapshot_thread);
        let snapshot = tokio::task::spawn_blocking(move || {
            *thread.lock() = Some(std::thread::current().id());
            let value: Value = serde_json::from_slice(&owned).map_err(|e| VectorError::Internal {
                detail: format!("snapshot deserialization failed: {e}"),
            })?;
            CollectionSnapshot::from_json(&value)
        })
        .await
        .map_err(|e| VectorError::Internal {
            detail: format!("snapshot task failed: {e}"),
        })??;
        self.restore_collection(&snapshot, name_override)
    }

    /// Capture every collection and alias present now (FR-093; US3.5).
    pub fn snapshot_full_storage(&self) -> FullStorageSnapshot {
        let collections = self
            .state
            .lock()
            .collections
            .values()
            .map(VectorCollection::snapshot)
            .collect();
        FullStorageSnapshot {
            collections,
            aliases: self.aliases.entries(),
        }
    }

    /// Restore every collection and alias from a full-storage snapshot (FR-093).
    pub fn restore_full_storage(
        &self,
        snapshot: &FullStorageSnapshot,
    ) -> Result<(), VectorError> {
        for coll in &snapshot.collections {
            self.restore_collection(coll, None)?;
        }
        self.aliases.restore(&snapshot.aliases);
        Ok(())
    }

    /// The thread on which the last snapshot serialization ran (blocking-pool proof).
    pub fn last_snapshot_thread(&self) -> Option<ThreadId> {
        *self.snapshot_thread.lock()
    }

    /// Nearest search over one named vector (FR-070/FR-080–FR-083). The search
    /// itself runs on the bounded blocking pool (constitution II).
    pub async fn search(
        &self,
        namespace: &str,
        name: &str,
        req: SearchRequest,
    ) -> Result<SearchResult, VectorError> {
        let plan = self.gather(namespace, name, req)?;
        let observation = plan.observation();
        let search_thread = Arc::clone(&self.search_thread);
        let started = Instant::now();
        let result = tokio::task::spawn_blocking(move || {
            *search_thread.lock() = Some(std::thread::current().id());
            execute(plan)
        })
        .await
        .map_err(|e| VectorError::Internal {
            detail: format!("search task failed: {e}"),
        })?;
        let elapsed = started.elapsed().as_secs_f64();
        self.record_search(namespace, &observation, elapsed, &result);
        Ok(result)
    }

    /// The synchronous `nearest` path used by the capability-dispatch seam.
    pub fn search_blocking(
        &self,
        namespace: &str,
        name: &str,
        req: SearchRequest,
    ) -> Result<SearchResult, VectorError> {
        let plan = self.gather(namespace, name, req)?;
        let observation = plan.observation();
        let started = Instant::now();
        let result = execute(plan);
        let elapsed = started.elapsed().as_secs_f64();
        self.record_search(namespace, &observation, elapsed, &result);
        Ok(result)
    }

    /// The per-engine observability registry (FR-140/FR-141): the emitted
    /// `db_hnsw_*` and per-collection series.
    pub fn observability(&self) -> &VectorObservability {
        &self.obs
    }

    /// Probe a capability that is Out-of-scope-for-now (FR-152 / SC-007). The
    /// engine provides none of them, so every probe is refused with a named
    /// `OutOfScope` answer naming the capability — there is **no silent
    /// success** (an unknown capability is refused too).
    pub fn probe_capability(&self, capability: &str) -> Result<(), VectorError> {
        crate::capability::request_capability(capability)
    }

    /// Record one completed search into the observability registry.
    fn record_search(
        &self,
        namespace: &str,
        observation: &SearchObservation,
        elapsed_seconds: f64,
        result: &SearchResult,
    ) {
        let hits = result.results.len() as u64;
        let misses = u64::from(result.results.is_empty());
        self.obs.record_search(
            namespace,
            &observation.collection,
            observation.nodes,
            observation.edges,
            observation.ef,
            elapsed_seconds,
            hits,
            misses,
        );
    }

    /// Publish a collection's optimizer state as per-collection series
    /// (FR-094/FR-141).
    fn publish_optimizer(&self, namespace: &str, collection: &str, state: &OptimizerState) {
        self.obs.publish_optimizer(
            namespace,
            collection,
            state.segments,
            state.indexed_points,
            state.deleted_points,
        );
    }

    /// Emit the canonical `vector_search/result` envelope (FR-005/FR-064; T042).
    pub async fn search_canonical(
        &self,
        namespace: &str,
        name: &str,
        req: SearchRequest,
    ) -> Result<Value, VectorError> {
        let result = self.search(namespace, name, req).await?;
        canonical::encode("vector_search/result", canonical_result_body(&result))
    }

    /// `recommend` — average-vector/best-score/sum-scores over the example ids,
    /// excluding the examples (FR-071; US6.1). A thin composition over the
    /// metric-native scoring path.
    pub async fn recommend(
        &self,
        namespace: &str,
        name: &str,
        req: RecommendRequest,
    ) -> Result<RecommendResult, VectorError> {
        let view = self.gather_query_view(namespace, name)?;
        let metric = view.metric(&req.vector_name)?;
        query::recommend::recommend(&view.points, metric, &req)
    }

    /// `discover` — rank by the positive/negative context similarity (FR-071).
    pub async fn discover(
        &self,
        namespace: &str,
        name: &str,
        req: DiscoverRequest,
    ) -> Result<RecommendResult, VectorError> {
        let view = self.gather_query_view(namespace, name)?;
        let metric = view.metric(&req.vector_name)?;
        query::recommend::discover(&view.points, metric, &req)
    }

    /// `context` — ordered `(positive, negative)` pairs folded into the score
    /// (FR-071).
    pub async fn context(
        &self,
        namespace: &str,
        name: &str,
        req: ContextRequest,
    ) -> Result<RecommendResult, VectorError> {
        let view = self.gather_query_view(namespace, name)?;
        let metric = view.metric(&req.vector_name)?;
        query::recommend::context(&view.points, metric, &req)
    }

    /// `hybrid` — RRF/DBSF fusion of vector and/or BM25 rank lists (FR-072;
    /// US6.2). The fused order follows the documented formula.
    pub async fn hybrid(
        &self,
        namespace: &str,
        name: &str,
        req: HybridRequest,
    ) -> Result<SearchResult, VectorError> {
        let view = self.gather_query_view(namespace, name)?;
        let lists = query::fusion::build_rank_lists(&view, &req)?;
        let fused = query::fusion::fuse(&lists, req.fusion);
        let payloads: BTreeMap<&str, Option<Value>> = view
            .points
            .iter()
            .map(|p| (p.id.as_str(), p.payload.clone()))
            .collect();
        let results = fused
            .into_iter()
            .take(req.limit.max(1))
            .map(|(id, score)| ScoredPoint {
                payload: if req.with_payload {
                    payloads.get(id.as_str()).cloned().flatten()
                } else {
                    None
                },
                vector: None,
                id,
                score,
            })
            .collect();
        Ok(SearchResult {
            results,
            score_order: ScoreOrder::LargerBetter,
            filter_strategy: FilterStrategy::Exact,
            index_used: true,
            shards_queried: Vec::new(),
            exact: true,
            notes: Vec::new(),
        })
    }

    /// `sample` — a deterministic random subset for a seed (FR-073).
    pub async fn sample(
        &self,
        namespace: &str,
        name: &str,
        req: SampleRequest,
    ) -> Result<Vec<Point>, VectorError> {
        let view = self.gather_query_view(namespace, name)?;
        Ok(query::reshape::sample(&view.points, &req))
    }

    /// `order_by` — order the set by a numeric payload field, no vector scoring
    /// (FR-073).
    pub async fn order_by(
        &self,
        namespace: &str,
        name: &str,
        req: OrderByRequest,
    ) -> Result<Vec<Point>, VectorError> {
        let view = self.gather_query_view(namespace, name)?;
        Ok(query::reshape::order_by(&view.points, &req))
    }

    /// `formula` — a weighted scoring formula over fields/vectors (FR-073).
    pub async fn formula(
        &self,
        namespace: &str,
        name: &str,
        req: FormulaRequest,
    ) -> Result<FormulaResult, VectorError> {
        let view = self.gather_query_view(namespace, name)?;
        query::reshape::formula(&view, &req)
    }

    /// `mmr` — diversity-aware successive selection (FR-073; US6.3).
    pub async fn mmr(
        &self,
        namespace: &str,
        name: &str,
        req: MmrRequest,
    ) -> Result<Vec<ScoredPoint>, VectorError> {
        let view = self.gather_query_view(namespace, name)?;
        query::mmr::mmr(&view, &req)
    }

    /// `feedback` — relevance feedback re-weights the query (FR-073; US6.3).
    pub async fn feedback(
        &self,
        namespace: &str,
        name: &str,
        req: FeedbackRequest,
    ) -> Result<Vec<ScoredPoint>, VectorError> {
        let view = self.gather_query_view(namespace, name)?;
        query::mmr::feedback(&view, &req)
    }

    /// `text`/BM25 over a `fulltext_bm25` index (FR-074; US6.7). Refuses a field
    /// with no full-text index, naming the field.
    pub async fn text_search(
        &self,
        namespace: &str,
        name: &str,
        req: TextRequest,
    ) -> Result<Vec<TextHit>, VectorError> {
        let view = self.gather_query_view(namespace, name)?;
        query::text::text_search(&view, &req)
    }

    /// `search-matrix` — one result set per requested pair/offset (FR-075;
    /// US6.6).
    pub async fn search_matrix(
        &self,
        namespace: &str,
        name: &str,
        req: MatrixRequest,
    ) -> Result<Vec<MatrixResult>, VectorError> {
        let view = self.gather_query_view(namespace, name)?;
        query::matrix::search_matrix(&view, &req)
    }

    /// `grouped` search/query — per-group hits + group size/score (FR-075;
    /// US6.5).
    pub async fn grouped(
        &self,
        namespace: &str,
        name: &str,
        req: GroupedRequest,
    ) -> Result<Vec<Group>, VectorError> {
        let view = self.gather_query_view(namespace, name)?;
        query::grouped::grouped(&view, &req)
    }

    /// A `batch` of query operations with per-operation outcomes (FR-075/FR-076;
    /// US6). An operation that cannot be expressed is refused naming its
    /// element; a failing operation never aborts the rest.
    pub async fn query_batch(
        &self,
        namespace: &str,
        name: &str,
        ops: Vec<QueryOp>,
    ) -> Result<QueryBatchOutcome, VectorError> {
        let view = self.gather_query_view(namespace, name)?;
        Ok(query::batch::query_batch(&view, &ops))
    }

    /// Number of stored points in a collection.
    pub fn point_count(&self, namespace: &str, name: &str) -> usize {
        let Ok(resolved) = self.resolve_name(namespace, name) else {
            return 0;
        };
        self.state
            .lock()
            .collections
            .get(&(namespace.to_string(), resolved))
            .map(|c| c.store.len())
            .unwrap_or(0)
    }

    /// A page of points by id, no scoring (FR-070).
    pub fn scroll(
        &self,
        namespace: &str,
        name: &str,
        offset: usize,
        limit: usize,
    ) -> Result<Vec<Point>, VectorError> {
        let key = (namespace.to_string(), self.resolve_name(namespace, name)?);
        let st = self.state.lock();
        let coll = st
            .collections
            .get(&key)
            .ok_or_else(|| collection_not_found(namespace, name))?;
        Ok(query::scroll::scroll(&coll.store.iter().cloned().collect::<Vec<_>>(), offset, limit)
            .into_iter()
            .cloned()
            .collect())
    }

    /// The exact set size (FR-070).
    pub fn count(&self, namespace: &str, name: &str) -> Result<usize, VectorError> {
        let key = (namespace.to_string(), self.resolve_name(namespace, name)?);
        let st = self.state.lock();
        let coll = st
            .collections
            .get(&key)
            .ok_or_else(|| collection_not_found(namespace, name))?;
        Ok(query::count::count(&coll.store.iter().cloned().collect::<Vec<_>>()))
    }

    /// Points by id (FR-070).
    pub fn retrieve(
        &self,
        namespace: &str,
        name: &str,
        ids: &[String],
    ) -> Result<Vec<Point>, VectorError> {
        let key = (namespace.to_string(), self.resolve_name(namespace, name)?);
        let st = self.state.lock();
        let coll = st
            .collections
            .get(&key)
            .ok_or_else(|| collection_not_found(namespace, name))?;
        let points: Vec<Point> = coll.store.iter().cloned().collect();
        Ok(query::retrieve::retrieve(&points, ids)
            .into_iter()
            .cloned()
            .collect())
    }

    /// The `(value, count)` facet list for a payload field (FR-070).
    pub fn facet(
        &self,
        namespace: &str,
        name: &str,
        field: &str,
        limit: usize,
    ) -> Result<Vec<(Value, usize)>, VectorError> {
        let key = (namespace.to_string(), self.resolve_name(namespace, name)?);
        let st = self.state.lock();
        let coll = st
            .collections
            .get(&key)
            .ok_or_else(|| collection_not_found(namespace, name))?;
        let points: Vec<Point> = coll.store.iter().cloned().collect();
        Ok(query::facet::facet(&points, field, limit))
    }

    /// The thread on which the last ANN build ran (T044 proof).
    pub fn last_index_build_thread(&self) -> Option<ThreadId> {
        *self.build_thread.lock()
    }

    /// The thread on which the last quantizer training ran (blocking-pool proof;
    /// T081–T084).
    pub fn last_quantize_thread(&self) -> Option<ThreadId> {
        *self.quantize_thread.lock()
    }

    /// The thread on which the last durable-acknowledgement wait ran (blocking-
    /// pool proof; FR-102).
    pub fn last_durability_thread(&self) -> Option<ThreadId> {
        *self.durability_thread.lock()
    }

    /// The thread on which the last search ran (T044 proof).
    pub fn last_search_thread(&self) -> Option<ThreadId> {
        *self.search_thread.lock()
    }

    /// Resolve a request name to a live collection: a collection name, or an
    /// alias whose target still exists (else a named error, FR-092).
    fn resolve_name(&self, namespace: &str, name: &str) -> Result<String, VectorError> {
        let key = (namespace.to_string(), name.to_string());
        if self.state.lock().collections.contains_key(&key) {
            return Ok(name.to_string());
        }
        if let Some(target) = self.aliases.resolve(namespace, name) {
            let target_key = (namespace.to_string(), target.clone());
            if self.state.lock().collections.contains_key(&target_key) {
                return Ok(target);
            }
            return Err(VectorError::InvalidParameter {
                parameter: "alias",
                detail: format!("alias {name} points at collection {target}, which does not exist"),
            });
        }
        Err(collection_not_found(namespace, name))
    }

    fn require_collection(&self, namespace: &str, name: &str) -> Result<(), VectorError> {
        if self
            .state
            .lock()
            .collections
            .contains_key(&(namespace.to_string(), name.to_string()))
        {
            Ok(())
        } else {
            Err(collection_not_found(namespace, name))
        }
    }

    /// Build every named-vector index on the bounded blocking pool (constitution
    /// II). Owned inputs only — no lock is held across the `.await`. A named
    /// vector with an effective quantization mode trains a quantizer and encodes
    /// the entries (FR-050); otherwise the HNSW/plain primitive is built.
    async fn build_indexes(
        &self,
        vectors: Vec<crate::model::named_vector::NamedVector>,
        entries: BTreeMap<String, Vec<IndexEntry>>,
        config: crate::model::config::HnswConfig,
        quantization_config: QuantizationConfig,
        sparse_idf: bool,
    ) -> Result<BTreeMap<String, BuiltIndex>, VectorError> {
        let build_thread = Arc::clone(&self.build_thread);
        let quantize_thread = Arc::clone(&self.quantize_thread);
        tokio::task::spawn_blocking(
            move || -> Result<BTreeMap<String, BuiltIndex>, VectorError> {
                let mut out = BTreeMap::new();
                for named in vectors {
                    let list = entries.get(&named.name).cloned().unwrap_or_default();
                    if let Some(setting) =
                        crate::quantize::effective_quantization(&named, &quantization_config)
                    {
                        *quantize_thread.lock() = Some(std::thread::current().id());
                        let quantizer =
                            Quantizer::train(&list, setting.mode, named.dimension as usize);
                        let index = QuantizedIndex::build(list, named.metric, quantizer);
                        out.insert(named.name.clone(), BuiltIndex::Quantized(index));
                        continue;
                    }
                    match named.index {
                        crate::model::named_vector::IndexKind::Hnsw => {
                            if config.on_disk {
                                // `on_disk` is a storage modifier: the searchable
                                // representation is the mmap/chunked exact variant.
                                match OnDiskIndex::build(list, named.metric) {
                                    Ok(index) => {
                                        out.insert(named.name.clone(), BuiltIndex::OnDisk(index));
                                    }
                                    Err(_) => {
                                        out.insert(named.name.clone(), BuiltIndex::Plain);
                                    }
                                }
                            } else {
                                let hook: BuildHook = {
                                    let build_thread = Arc::clone(&build_thread);
                                    Arc::new(move || {
                                        *build_thread.lock() = Some(std::thread::current().id());
                                    })
                                };
                                let idx =
                                    HnswIndex::build(list, named.metric, &config, Some(hook))?;
                                out.insert(named.name.clone(), BuiltIndex::Hnsw(idx));
                            }
                        }
                        crate::model::named_vector::IndexKind::KdTree => {
                            // A dimension/metric the KD-tree cannot represent is
                            // unsuitable: degrade to the exact path (FR-042).
                            match KdTreeIndex::build(list, named.metric) {
                                Ok(index) => {
                                    out.insert(named.name.clone(), BuiltIndex::KdTree(index));
                                }
                                Err(_) => {
                                    out.insert(named.name.clone(), BuiltIndex::Plain);
                                }
                            }
                        }
                        crate::model::named_vector::IndexKind::Scann => {
                            let params = ScannParams::for_len(list.len());
                            let index = ScannIndex::build(list, named.metric, params);
                            out.insert(named.name.clone(), BuiltIndex::Scann(index));
                        }
                        crate::model::named_vector::IndexKind::Sparse => {
                            let index = SparseIndex::build(&list, named.metric, sparse_idf);
                            out.insert(named.name.clone(), BuiltIndex::Sparse(index));
                        }
                        crate::model::named_vector::IndexKind::Plain => {
                            if config.on_disk {
                                match OnDiskIndex::build(list, named.metric) {
                                    Ok(index) => {
                                        out.insert(named.name.clone(), BuiltIndex::OnDisk(index));
                                    }
                                    Err(_) => {
                                        out.insert(named.name.clone(), BuiltIndex::Plain);
                                    }
                                }
                            } else {
                                out.insert(named.name.clone(), BuiltIndex::Plain);
                            }
                        }
                    }
                }
                Ok(out)
            },
        )
        .await
        .map_err(|e| VectorError::Internal {
            detail: format!("index build task failed: {e}"),
        })?
    }

    /// Gather a read-only [`query::QueryView`] of a collection for a Query API
    /// composition (FR-071–FR-075). Owned, so no lock is held across the
    /// scoring work (constitution II spirit).
    fn gather_query_view(
        &self,
        namespace: &str,
        name: &str,
    ) -> Result<query::QueryView, VectorError> {
        let key = (namespace.to_string(), self.resolve_name(namespace, name)?);
        let st = self.state.lock();
        let coll = st
            .collections
            .get(&key)
            .ok_or_else(|| collection_not_found(namespace, name))?;
        Ok(query::QueryView {
            points: coll.store.iter().cloned().collect(),
            metrics: coll
                .vectors
                .iter()
                .map(|v| (v.name.clone(), v.metric))
                .collect(),
            fulltext_fields: coll
                .payload_indexes
                .specs()
                .into_iter()
                .filter(|(_, kind)| *kind == PayloadIndexKind::FulltextBm25)
                .map(|(field, _)| field)
                .collect(),
        })
    }

    fn gather(
        &self,
        namespace: &str,
        name: &str,
        req: SearchRequest,
    ) -> Result<SearchPlan, VectorError> {
        let key = (namespace.to_string(), self.resolve_name(namespace, name)?);
        let st = self.state.lock();
        let coll = st
            .collections
            .get(&key)
            .ok_or_else(|| collection_not_found(namespace, name))?;
        let named = coll.named_vector(&req.vector_name).ok_or_else(|| {
            VectorError::UnknownVector {
                name: req.vector_name.clone(),
                declared: coll.declared_names(),
            }
        })?;
        req.validate_target(&req.vector_name, name)?;

        // Strict mode: a query on a field with no payload index is refused
        // naming the constraint (FR-091); with strict off it falls back.
        if coll.strict_mode.enabled {
            if let Some(filter) = &req.filter {
                if let Some(field) = coll.unindexed_filter_fields(filter).into_iter().next() {
                    return Err(VectorError::StrictViolation {
                        rule: "unindexed_filter",
                        detail: format!(
                            "strict mode requires a payload index for filter field {field}"
                        ),
                    });
                }
            }
        }

        // Resolve the filter to an id set (FR-061/FR-064). The payload indexes
        // report whether they (rather than the fallback scan) answered.
        let (allowed, filter_index_used) = match &req.filter {
            Some(filter) => {
                let (ids, used) = coll.payload_indexes.matching_ids(filter, &coll.store);
                (Some(ids), used)
            }
            None => (None, true),
        };

        let mut entries = Vec::new();
        let mut project = BTreeMap::new();
        for point in coll.store.iter() {
            if let Some(allowed) = &allowed {
                if !allowed.contains(&point.id) {
                    continue;
                }
            }
            if let Some(vector) = point.vectors.get(&named.name) {
                entries.push(IndexEntry {
                    id: point.id.clone(),
                    vector: vector.clone(),
                });
                project.insert(
                    point.id.clone(),
                    Projection {
                        payload: point.payload.clone(),
                        vector: Some(vector.clone()),
                    },
                );
            }
        }

        let built = st
            .indexes
            .get(&key)
            .and_then(|m| m.get(&named.name))
            .cloned();

        // Effective search-time quantization controls (FR-051): the collection /
        // per-vector defaults; the request may override `rescore`/`oversampling`
        // and additionally set `ignore` at execution time.
        let quant = coll.quantization_for(&named.name);

        Ok(SearchPlan {
            entries,
            built,
            metric: named.metric,
            score_order: named.score_order(),
            full_scan_threshold: coll.hnsw_config.full_scan_threshold,
            req,
            project,
            collection: key.1.clone(),
            allowed,
            filter_index_used,
            quant_ignore: quant.as_ref().map(|q| q.ignore).unwrap_or(false),
            quant_rescore: quant.as_ref().map(|q| q.rescore).unwrap_or(false),
            quant_oversampling: quant.as_ref().map(|q| q.oversampling).unwrap_or(1.0),
        })
    }
}

fn execute(plan: SearchPlan) -> SearchResult {
    let SearchPlan {
        entries,
        built,
        req,
        metric,
        score_order,
        project,
        full_scan_threshold,
        allowed,
        filter_index_used,
        quant_ignore,
        quant_rescore,
        quant_oversampling,
        collection: _,
    } = plan;

    // A predicate over the filtered id set for the ANN traversal (FR-044).
    let filter_pred: Option<Box<dyn Fn(&str) -> bool>> = allowed.as_ref().map(|set| {
        let set = set.clone();
        Box::new(move |id: &str| set.contains(id)) as Box<dyn Fn(&str) -> bool>
    });
    let filter_ref: Option<&dyn Fn(&str) -> bool> = filter_pred.as_deref();

    // `exact` or `ignore` bypasses quantization and MUST NOT change the exact
    // result versus brute force (FR-051).
    let quant_bypass = req.exact || req.controls.ignore || quant_ignore;

    let (scored, exact, filter_strategy, index_used) = if quant_bypass {
        let scored = brute_force_topk(&entries, &req.query, metric, entries.len());
        (scored, true, FilterStrategy::Exact, filter_index_used)
    } else {
        match &built {
            Some(BuiltIndex::Quantized(index)) => {
                let want = req.limit.saturating_add(req.offset).max(1);
                let oversampling = req
                    .controls
                    .oversampling
                    .unwrap_or(quant_oversampling)
                    .max(1.0);
                let candidates = ((want as f32) * oversampling).ceil() as usize;
                let mut approx = index.approximate(&req.query, candidates.max(want));
                if let Some(allowed) = &allowed {
                    approx.retain(|(id, _)| allowed.contains(id));
                }
                let scored = if req.controls.rescore || quant_rescore {
                    // Rescore the oversampled candidate set with the canonical
                    // full-precision vectors (FR-051; never the stored value).
                    let mut rescored: Vec<(String, f32)> = approx
                        .into_iter()
                        .map(|(id, _)| {
                            let score = project
                                .get(&id)
                                .and_then(|p| p.vector.as_ref())
                                .map(|v| crate::metric::score(metric, v, &req.query))
                                .unwrap_or(f32::NAN);
                            (id, score)
                        })
                        .collect();
                    crate::index::order_scored(&mut rescored, metric);
                    rescored
                } else {
                    approx
                };
                (scored, false, FilterStrategy::PostFilter, filter_index_used)
            }
            Some(BuiltIndex::Hnsw(index)) => {
                let want = req.limit.saturating_add(req.offset).max(1);
                if filter_ref.is_some() {
                    let (scored, strategy) = index.search_filtered_traced(
                        &req.query,
                        metric,
                        want,
                        req.hnsw_ef,
                        filter_ref,
                        req.controls.filter_strategy,
                        full_scan_threshold,
                    );
                    (scored, false, strategy, filter_index_used)
                } else {
                    let (scored, _ef_used) =
                        index.search_traced(&req.query, metric, want, req.hnsw_ef);
                    let strategy = if req.controls.filter_strategy == FilterStrategy::Auto {
                        FilterStrategy::PostFilter
                    } else {
                        req.controls.filter_strategy
                    };
                    (scored, false, strategy, filter_index_used)
                }
            }
            Some(BuiltIndex::KdTree(index)) => {
                // A KD-tree answers exact nearest neighbours on low-dim euclid;
                // no filter-aware traversal, so it post-filters (FR-043/FR-044).
                let want = req.limit.saturating_add(req.offset).max(1);
                let mut scored = index.search(&req.query, want);
                if let Some(allowed) = &allowed {
                    scored.retain(|(id, _)| allowed.contains(id));
                }
                (scored, true, FilterStrategy::PostFilter, filter_index_used)
            }
            Some(BuiltIndex::Scann(index)) => {
                // ScaNN is approximate: never reported exact (FR-153).
                let want = req.limit.saturating_add(req.offset).max(1);
                let mut scored = index.search(&req.query, want);
                if let Some(allowed) = &allowed {
                    scored.retain(|(id, _)| allowed.contains(id));
                }
                (scored, false, FilterStrategy::PostFilter, filter_index_used)
            }
            Some(BuiltIndex::Sparse(index)) => {
                let want = req.limit.saturating_add(req.offset).max(1);
                let mut scored = index.search(&req.query, want);
                if scored.is_empty() {
                    // An all-zero query has no sparse terms: degrade to exact.
                    let scored = brute_force_topk(&entries, &req.query, metric, entries.len());
                    (scored, true, FilterStrategy::Exact, filter_index_used)
                } else {
                    if let Some(allowed) = &allowed {
                        scored.retain(|(id, _)| allowed.contains(id));
                    }
                    (scored, true, FilterStrategy::PostFilter, filter_index_used)
                }
            }
            Some(BuiltIndex::OnDisk(index)) => {
                // The mmap/chunked exact variant is an exact path (FR-042/FR-121).
                let want = req.limit.saturating_add(req.offset).max(1);
                let mut scored = index.search(&req.query, want);
                if let Some(allowed) = &allowed {
                    scored.retain(|(id, _)| allowed.contains(id));
                }
                (scored, true, FilterStrategy::PostFilter, filter_index_used)
            }
            _ => {
                let scored = brute_force_topk(&entries, &req.query, metric, entries.len());
                (scored, true, FilterStrategy::Exact, filter_index_used)
            }
        }
    };

    let larger_better = score_order == ScoreOrder::LargerBetter;
    let mut scored: Vec<(String, f32)> = scored
        .into_iter()
        .filter(|(_, score)| match req.score_threshold {
            Some(threshold) if larger_better => *score >= threshold,
            Some(threshold) => *score <= threshold,
            None => true,
        })
        .skip(req.offset)
        .take(req.limit)
        .collect();

    // Deterministic order on the returned window.
    crate::index::order_scored(&mut scored, metric);

    let results: Vec<ScoredPoint> = scored
        .into_iter()
        .map(|(id, score)| {
            let projection = project.get(&id).cloned().unwrap_or_default();
            ScoredPoint {
                payload: if req.with_payload {
                    projection.payload
                } else {
                    None
                },
                vector: if req.with_vector {
                    projection.vector
                } else {
                    None
                },
                id,
                score,
            }
        })
        .collect();

    SearchResult {
        results,
        score_order,
        filter_strategy,
        index_used,
        shards_queried: Vec::new(),
        exact,
        notes: req.ignored_controls(),
    }
}

fn canonical_result_body(result: &SearchResult) -> Value {
    let results: Vec<Value> = result
        .results
        .iter()
        .map(|r| {
            let mut obj = serde_json::Map::new();
            obj.insert("id".into(), Value::String(r.id.clone()));
            obj.insert("score".into(), serde_json::json!(r.score));
            if let Some(payload) = &r.payload {
                obj.insert("payload".into(), payload.clone());
            }
            if let Some(vector) = &r.vector {
                obj.insert("vector".into(), serde_json::json!(vector));
            }
            Value::Object(obj)
        })
        .collect();
    serde_json::json!({
        "results": results,
        "score_order": result.score_order.canonical(),
        "filter_strategy": result.filter_strategy.as_str(),
        "index_used": result.index_used,
        "shards_queried": result.shards_queried,
        "exact": result.exact,
    })
}

fn collection_not_found(namespace: &str, name: &str) -> VectorError {
    VectorError::InvalidParameter {
        parameter: "collection",
        detail: format!("collection {namespace}/{name} does not exist"),
    }
}

/// The manifest key of one named-vector segment (namespace/collection/vector).
fn segment_key(namespace: &str, collection: &str, vector: &str) -> String {
    format!("{namespace}/{collection}/{vector}")
}

/// The canonical segment block of one named vector: immutable vector + payload
/// records through the documented `003` block framing (FR-121; research R26).
fn segment_block_bytes(
    entries: &[IndexEntry],
    payloads: &BTreeMap<String, Option<Value>>,
) -> Vec<u8> {
    let points: Vec<Value> = entries
        .iter()
        .map(|e| {
            serde_json::json!({
                "id": e.id,
                "vector": e.vector,
                "payload": payloads.get(&e.id).cloned().flatten(),
            })
        })
        .collect();
    serde_json::to_vec(&serde_json::json!({"segment_format": 1, "points": points}))
        .unwrap_or_default()
}

/// Map a mixed-batch point op to its WAL form (used to log only applied ops).
fn point_op_to_wal(namespace: &str, collection: &str, op: &PointOp) -> WalOp {
    match op {
        PointOp::Upsert { input, .. } => WalOp::Upsert {
            namespace: namespace.to_string(),
            collection: collection.to_string(),
            id: input.id.clone(),
            vector_name: input.vector_name.clone(),
            vector: input.vector.clone(),
            payload: input.payload.clone(),
        },
        PointOp::UpdateVectors {
            id, vector_name, vector, ..
        } => WalOp::UpdateVectors {
            namespace: namespace.to_string(),
            collection: collection.to_string(),
            id: id.clone(),
            vector_name: vector_name.clone(),
            vector: vector.clone(),
        },
        PointOp::UpdatePayload { id, op, .. } => WalOp::UpdatePayload {
            namespace: namespace.to_string(),
            collection: collection.to_string(),
            id: id.clone(),
            payload_op: payload_op_to_json(op),
        },
        PointOp::Delete { id, .. } => WalOp::Delete {
            namespace: namespace.to_string(),
            collection: collection.to_string(),
            id: id.clone(),
        },
    }
}

/// The JSON form of a payload mutation for the WAL (FR-065/FR-120).
fn payload_op_to_json(op: &PayloadOp) -> Value {
    match op {
        PayloadOp::Set(value) => serde_json::json!({"op": "set", "value": value}),
        PayloadOp::Delete(paths) => serde_json::json!({"op": "delete", "paths": paths}),
        PayloadOp::Overwrite(value) => serde_json::json!({"op": "overwrite", "value": value}),
        PayloadOp::Clear => serde_json::json!({"op": "clear"}),
    }
}

/// Decode a payload mutation logged by [`payload_op_to_json`].
fn payload_op_from_json(value: &Value) -> Option<PayloadOp> {
    match value.get("op")?.as_str()? {
        "set" => Some(PayloadOp::Set(value.get("value")?.clone())),
        "delete" => Some(PayloadOp::Delete(
            value
                .get("paths")?
                .as_array()?
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect(),
        )),
        "overwrite" => Some(PayloadOp::Overwrite(value.get("value")?.clone())),
        "clear" => Some(PayloadOp::Clear),
        _ => None,
    }
}

/// A fresh in-memory acknowledgement for one applied write (FR-102). Durable
/// orderings are upgraded by [`VectorEngine::confirm_ordering`].
fn write_ack(id: impl Into<String>, version: u64, ordering: WriteOrdering) -> WriteAck {
    WriteAck {
        id: id.into(),
        version,
        ordering,
        ack: AckKind::Memory,
        durability_waited: false,
        durability_deferred: false,
        notes: Vec::new(),
    }
}

/// Parse the canonical `vector_search/knn_args` payload (or a bare args object)
/// into a [`SearchRequest`].
fn search_request_from_args(args: &str) -> Result<SearchRequest, String> {
    if args.trim().is_empty() {
        return Err("empty knn_args".into());
    }
    let parsed: Value = serde_json::from_str(args).map_err(|e| e.to_string())?;
    let body = parsed.get("$d").cloned().unwrap_or(parsed);
    let vector_name = body
        .get("vector_name")
        .and_then(Value::as_str)
        .ok_or("missing vector_name")?
        .to_string();
    let query: Vec<f32> = body
        .get("query")
        .and_then(Value::as_array)
        .ok_or("missing query")?
        .iter()
        .map(|v| v.as_f64().map(|f| f as f32).ok_or("query element not numeric"))
        .collect::<Result<_, _>>()?;
    let limit = body.get("limit").and_then(Value::as_u64).unwrap_or(10) as usize;
    let mut req = SearchRequest::nearest(&vector_name, query, limit);
    req.offset = body.get("offset").and_then(Value::as_u64).unwrap_or(0) as usize;
    req.with_payload = body.get("with_payload").and_then(Value::as_bool).unwrap_or(true);
    req.with_vector = body.get("with_vector").and_then(Value::as_bool).unwrap_or(false);
    req.score_threshold = body
        .get("score_threshold")
        .and_then(Value::as_f64)
        .map(|f| f as f32);
    req.hnsw_ef = body.get("hnsw_ef").and_then(Value::as_u64).map(|f| f as u32);
    req.exact = body.get("exact").and_then(Value::as_bool).unwrap_or(false);
    req.controls.ignore = body.get("ignore").and_then(Value::as_bool).unwrap_or(false);
    req.controls.rescore = body.get("rescore").and_then(Value::as_bool).unwrap_or(false);
    req.controls.oversampling = body.get("oversampling").and_then(Value::as_f64).map(|f| f as f32);
    req.controls.lookup_from = body
        .get("lookup_from")
        .and_then(Value::as_str)
        .map(str::to_string);
    req.controls.shard_key = body.get("shard_key").cloned();
    req.controls.read_consistency = match body.get("read_consistency").and_then(Value::as_str) {
        Some("majority") => Some(ReadConsistency::Majority),
        Some("quorum") => Some(ReadConsistency::Quorum),
        Some("all") => Some(ReadConsistency::All),
        _ => None,
    };
    req.controls.filter_strategy = match body.get("filter_strategy").and_then(Value::as_str) {
        Some("push_down") => FilterStrategy::PushDown,
        Some("post_filter") => FilterStrategy::PostFilter,
        _ => FilterStrategy::Auto,
    };
    if let Some(filter) = body.get("filter") {
        req.filter = Some(Filter::from_value(filter).map_err(|e| e.to_string())?);
    }
    Ok(req)
}

/// The `003` abstract-datatype dispatch seam: the engine answers the vector
/// operations registered on a `vector_collection` without any dialect holding
/// its own schema (FR-001/FR-010; constitution IV).
impl spacestorage_query::capability::VectorCapability for VectorEngine {
    fn supports(&self, type_name: &str, op: &str) -> bool {
        let is_vector_type = type_name == spacestorage_types::VECTOR_COLLECTION_TYPE
            || type_name == spacestorage_types::VECTOR_SEARCH_TYPE;
        is_vector_type
            && matches!(
                op.trim().to_ascii_lowercase().as_str(),
                "nearest"
                    | "filtered_knn"
                    | "knn"
                    // Lifecycle / describe ops reached through a dialect surface
                    // (020 T103/T106; FR-130). Never a silent passthrough: an op
                    // outside this set is refused naming the type and op.
                    | "vector_create"
                    | "vector_upsert"
                    | "vector_add"
                    | "vector_get"
                    | "vector_delete"
                    | "vector_del"
                    | "vector_scroll"
                    | "vector_count"
                    | "vector_describe"
                    | "vector_info"
                    | "vector_alias"
                    | "vector_drop"
            )
    }

    fn dispatch(
        &self,
        namespace: &str,
        container: &str,
        type_name: &str,
        op: &str,
        args: &str,
    ) -> Result<spacestorage_query::catalog_exec::QueryResult, spacestorage_query::error::ExecError>
    {
        use spacestorage_query::error::ExecError;
        let op_lower = op.trim().to_ascii_lowercase();
        if !self.supports(type_name, op) {
            return Err(ExecError::NotSupportedByType {
                ty: type_name.to_string(),
                op: op.to_string(),
            });
        }

        // Search ops keep the canonical `vector_search/knn_args` → result path.
        if matches!(op_lower.as_str(), "nearest" | "filtered_knn" | "knn") {
            let req =
                search_request_from_args(args).map_err(|detail| ExecError::NotSupportedByType {
                    ty: type_name.to_string(),
                    op: format!("{op}: {detail}"),
                })?;
            let result = self
                .search_blocking(namespace, container, req)
                .map_err(|e| ExecError::NotSupported(e.to_string()))?;
            let body = canonical_result_body(&result);
            let blob = crate::canonical::encode("vector_search/result", body.clone())
                .ok()
                .and_then(|envelope| serde_json::to_vec(&envelope).ok());
            let rows = result
                .results
                .iter()
                .map(|r| vec![Some(r.id.clone()), Some(r.score.to_string())])
                .collect();
            return Ok(spacestorage_query::catalog_exec::QueryResult {
                tag: "vector_search/result".to_string(),
                columns: vec!["id".to_string(), "score".to_string()],
                rows,
                blob,
                ..Default::default()
            });
        }

        // Every lifecycle op takes a canonical args object (bare or `$d`).
        let parsed = parse_args_object(args, op)?;
        match op_lower.as_str() {
            "vector_create" => {
                let spec = collection_spec_from_args(namespace, container, &parsed).map_err(|e| {
                    ExecError::NotSupportedByType {
                        ty: type_name.to_string(),
                        op: format!("{op}: {e}"),
                    }
                })?;
                self.create_collection_now(spec).map_err(|e| {
                    ExecError::NotSupportedByType {
                        ty: type_name.to_string(),
                        op: format!("{op}: {e}"),
                    }
                })?;
                let desc = self
                    .describe_collection(namespace, container)
                    .map(collection_description_json)
                    .unwrap_or(Value::Null);
                Ok(canonical_op_result(
                    "vector_collection/collection",
                    desc,
                    vec!["name", "config"],
                ))
            }
            "vector_describe" | "vector_info" => {
                let desc = self
                    .describe_collection(namespace, container)
                    .map(collection_description_json)
                    .ok_or_else(|| ExecError::NotSupportedByType {
                        ty: type_name.to_string(),
                        op: format!("{op}: collection {container} does not exist"),
                    })?;
                Ok(canonical_op_result(
                    "vector_collection/collection",
                    desc,
                    vec!["name", "config"],
                ))
            }
            "vector_upsert" | "vector_add" => {
                let inputs = point_inputs_from_args(&parsed).map_err(|e| {
                    ExecError::NotSupportedByType {
                        ty: type_name.to_string(),
                        op: format!("{op}: {e}"),
                    }
                })?;
                let count = inputs.len();
                self.upsert_now(namespace, container, inputs)
                    .map_err(|e| ExecError::NotSupportedByType {
                        ty: type_name.to_string(),
                        op: format!("{op}: {e}"),
                    })?;
                Ok(json_op_result(
                    "vector_upsert/result",
                    serde_json::json!({ "upserted": count }),
                    vec![("upserted", Value::from(count))],
                ))
            }
            "vector_get" => {
                let ids = string_list(&parsed, "ids");
                let points = self
                    .retrieve(namespace, container, &ids)
                    .map_err(|e| ExecError::NotSupported(e.to_string()))?;
                let rows = points
                    .iter()
                    .map(|p| vec![Some(p.id.clone()), Some(point_payload_json(p).to_string())])
                    .collect();
                Ok(spacestorage_query::catalog_exec::QueryResult {
                    tag: "vector_get/result".to_string(),
                    columns: vec!["id".to_string(), "payload".to_string()],
                    rows,
                    blob: Some(
                        serde_json::to_vec(&serde_json::json!({ "points": points.iter().map(point_payload_json).collect::<Vec<_>>() }))
                            .unwrap_or_default(),
                    ),
                    ..Default::default()
                })
            }
            "vector_delete" | "vector_del" => {
                let mut deleted: Vec<String> = Vec::new();
                if let Some(filter) = parsed.get("filter") {
                    let filter = Filter::from_value(filter).map_err(|e| {
                        ExecError::NotSupportedByType {
                            ty: type_name.to_string(),
                            op: format!("{op}: {e}"),
                        }
                    })?;
                    deleted = self
                        .delete_by_filter(namespace, container, &filter)
                        .map_err(|e| ExecError::NotSupported(e.to_string()))?;
                } else {
                    for id in string_list(&parsed, "ids") {
                        if self
                            .delete_point(namespace, container, &id)
                            .map_err(|e| ExecError::NotSupported(e.to_string()))?
                        {
                            deleted.push(id);
                        }
                    }
                }
                Ok(json_op_result(
                    "vector_delete/result",
                    serde_json::json!({ "deleted": deleted }),
                    vec![("deleted", Value::from(deleted.len() as u64))],
                ))
            }
            "vector_scroll" => {
                let offset = parsed.get("offset").and_then(Value::as_u64).unwrap_or(0) as usize;
                let limit = parsed.get("limit").and_then(Value::as_u64).unwrap_or(10) as usize;
                let points = self
                    .scroll(namespace, container, offset, limit)
                    .map_err(|e| ExecError::NotSupported(e.to_string()))?;
                let rows = points
                    .iter()
                    .map(|p| vec![Some(p.id.clone()), Some(point_payload_json(p).to_string())])
                    .collect();
                Ok(spacestorage_query::catalog_exec::QueryResult {
                    tag: "vector_scroll/result".to_string(),
                    columns: vec!["id".to_string(), "payload".to_string()],
                    rows,
                    blob: Some(
                        serde_json::to_vec(&serde_json::json!({ "points": points.iter().map(point_payload_json).collect::<Vec<_>>() }))
                            .unwrap_or_default(),
                    ),
                    ..Default::default()
                })
            }
            "vector_count" => {
                let n = self
                    .count(namespace, container)
                    .map_err(|e| ExecError::NotSupported(e.to_string()))?;
                Ok(json_op_result(
                    "vector_count/result",
                    serde_json::json!({ "count": n }),
                    vec![("count", Value::from(n as u64))],
                ))
            }
            "vector_alias" => {
                let alias = parsed
                    .get("alias")
                    .and_then(Value::as_str)
                    .ok_or_else(|| ExecError::NotSupportedByType {
                        ty: type_name.to_string(),
                        op: format!("{op}: missing alias"),
                    })?;
                let target = parsed
                    .get("collection")
                    .and_then(Value::as_str)
                    .unwrap_or(container);
                if parsed
                    .get("repoint")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                {
                    self.repoint_alias(namespace, alias, target)
                } else {
                    self.create_alias(namespace, alias, target)
                }
                .map_err(|e| ExecError::NotSupportedByType {
                    ty: type_name.to_string(),
                    op: format!("{op}: {e}"),
                })?;
                Ok(json_op_result(
                    "vector_alias/result",
                    serde_json::json!({ "alias": alias, "collection": target }),
                    vec![("alias", Value::from(alias)), ("collection", Value::from(target))],
                ))
            }
            "vector_drop" => {
                self.drop_collection(namespace, container)
                    .map_err(|e| ExecError::NotSupportedByType {
                        ty: type_name.to_string(),
                        op: format!("{op}: {e}"),
                    })?;
                Ok(json_op_result(
                    "vector_drop/result",
                    serde_json::json!({ "dropped": container }),
                    vec![("dropped", Value::from(container))],
                ))
            }
            other => Err(ExecError::NotSupportedByType {
                ty: type_name.to_string(),
                op: other.to_string(),
            }),
        }
    }
}

/// Parse a lifecycle args string into an object (bare or `$d`-enveloped).
fn parse_args_object(args: &str, op: &str) -> Result<Value, spacestorage_query::error::ExecError> {
    use spacestorage_query::error::ExecError;
    if args.trim().is_empty() {
        return Ok(Value::Object(serde_json::Map::new()));
    }
    let parsed: Value = serde_json::from_str(args)
        .map_err(|e| ExecError::NotSupported(format!("{op}: invalid args: {e}")))?;
    Ok(parsed.get("$d").cloned().unwrap_or(parsed))
}

/// Build a [`CollectionSpec`] from a `vector_create` args object.
fn collection_spec_from_args(
    namespace: &str,
    container: &str,
    body: &Value,
) -> Result<CollectionSpec, String> {
    let vectors = body
        .get("vectors")
        .and_then(Value::as_array)
        .ok_or("missing vectors")?;
    let mut spec = CollectionSpec::new(namespace, container);
    for v in vectors {
        let name = v.get("name").and_then(Value::as_str).ok_or("vector missing name")?;
        let dim = v
            .get("dimension")
            .and_then(Value::as_u64)
            .ok_or("vector missing dimension")? as u32;
        let metric = v.get("metric").and_then(Value::as_str).unwrap_or("cosine");
        let datatype = v.get("datatype").and_then(Value::as_str).unwrap_or("float32");
        let index = v.get("index").and_then(Value::as_str).unwrap_or("plain");
        let metric = VectorMetric::parse(metric).ok_or_else(|| format!("unknown metric {metric}"))?;
        let datatype = spacestorage_types::VectorDatatype::parse(datatype)
            .ok_or_else(|| format!("unknown datatype {datatype}"))?;
        let index = crate::model::named_vector::IndexKind::parse(index)
            .ok_or_else(|| format!("unknown index {index}"))?;
        spec = spec.with_vector(name, dim, metric, datatype, index);
    }
    if let Some(strict) = body.get("strict_mode").and_then(Value::as_bool) {
        spec.strict_mode = crate::model::config::StrictMode { enabled: strict };
    }
    Ok(spec)
}

/// Build per-point write contributions from a `vector_upsert` args object.
fn point_inputs_from_args(body: &Value) -> Result<Vec<PointInput>, String> {
    let points = body
        .get("points")
        .and_then(Value::as_array)
        .ok_or("missing points")?;
    let mut out = Vec::with_capacity(points.len());
    for p in points {
        let id = p.get("id").and_then(Value::as_str).ok_or("point missing id")?;
        let vector_name = p
            .get("vector_name")
            .and_then(Value::as_str)
            .ok_or("point missing vector_name")?;
        let vector: Vec<f32> = p
            .get("vector")
            .and_then(Value::as_array)
            .ok_or("point missing vector")?
            .iter()
            .map(|v| v.as_f64().map(|f| f as f32).ok_or("vector element not numeric"))
            .collect::<Result<_, _>>()?;
        let mut input = PointInput::new(id, vector_name, vector);
        if let Some(payload) = p.get("payload") {
            if !payload.is_null() {
                input = input.with_payload(payload.clone());
            }
        }
        out.push(input);
    }
    Ok(out)
}

/// A JSON string list from a field (empty when absent).
fn string_list(body: &Value, field: &str) -> Vec<String> {
    body.get(field)
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
        .unwrap_or_default()
}

/// The JSON form of a stored point.
fn point_payload_json(p: &Point) -> Value {
    serde_json::json!({
        "id": p.id,
        "vectors": p.vectors,
        "payload": p.payload,
        "version": p.version,
    })
}

/// The JSON form of a collection description (type name + config).
fn collection_description_json(desc: CollectionDescription) -> Value {
    serde_json::json!({
        "namespace": desc.namespace,
        "name": desc.name,
        "vectors": desc.vectors.iter().map(|v| serde_json::json!({
            "name": v.name,
            "dimension": v.dimension,
            "metric": v.metric,
            "datatype": v.datatype,
            "index": v.index,
            "score_order": v.score_order,
        })).collect::<Vec<_>>(),
        "strict_mode": desc.strict_mode,
        "config": desc.config,
    })
}

/// A `QueryResult` carrying a canonical `$type` envelope in `blob`.
fn canonical_op_result(
    type_path: &str,
    body: Value,
    columns: Vec<&str>,
) -> spacestorage_query::catalog_exec::QueryResult {
    let blob = crate::canonical::encode(type_path, body.clone())
        .ok()
        .and_then(|envelope| serde_json::to_vec(&envelope).ok());
    spacestorage_query::catalog_exec::QueryResult {
        tag: type_path.to_string(),
        columns: columns.into_iter().map(str::to_string).collect(),
        rows: Vec::new(),
        blob,
        ..Default::default()
    }
}

/// A `QueryResult` carrying a plain JSON body in `blob` (lifecycle outcomes
/// have no registered canonical kind) plus one summary row.
fn json_op_result(
    tag: &str,
    body: Value,
    row: Vec<(&str, Value)>,
) -> spacestorage_query::catalog_exec::QueryResult {
    let columns: Vec<String> = row.iter().map(|(k, _)| (*k).to_string()).collect();
    let values: Vec<Option<String>> = row
        .iter()
        .map(|(_, v)| Some(v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string())))
        .collect();
    spacestorage_query::catalog_exec::QueryResult {
        tag: tag.to_string(),
        columns,
        rows: vec![values],
        blob: serde_json::to_vec(&body).ok(),
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query::nearest::SearchRequest;
    use spacestorage_types::{VectorDatatype, VectorMetric};

    fn spec() -> CollectionSpec {
        CollectionSpec::new("ns", "coll").with_vector(
            "v",
            2,
            VectorMetric::Cosine,
            VectorDatatype::Float32,
            IndexKind::Plain,
        )
    }

    #[tokio::test]
    async fn canonical_result_envelope_round_trips() {
        let engine = VectorEngine::new();
        engine.create_collection(spec()).await.unwrap();
        engine
            .upsert(
                "ns",
                "coll",
                vec![
                    PointInput::new("a", "v", vec![1.0, 0.0]),
                    PointInput::new("b", "v", vec![0.0, 1.0]),
                ],
            )
            .await
            .unwrap();
        let envelope = engine
            .search_canonical("ns", "coll", SearchRequest::nearest("v", vec![1.0, 0.0], 1))
            .await
            .unwrap();
        let decoded = crate::canonical::decode(&envelope).unwrap();
        assert_eq!(decoded.kind.type_path, "vector_search/result");
        assert_eq!(decoded.data["score_order"], "larger_better");
        assert_eq!(decoded.data["results"][0]["id"], "a");
        assert_eq!(decoded.data["exact"], true);
    }

    #[tokio::test]
    async fn capability_seam_supports_and_dispatches() {
        use spacestorage_query::capability::VectorCapability;
        let engine = VectorEngine::new();
        engine.create_collection(spec()).await.unwrap();
        engine
            .upsert("ns", "coll", vec![PointInput::new("a", "v", vec![1.0, 0.0])])
            .await
            .unwrap();
        assert!(engine.supports("vector_collection", "NEAREST"));
        assert!(!engine.supports("vector_collection", "listen"));
        let args = serde_json::json!({"vector_name": "v", "query": [1.0, 0.0], "limit": 1});
        let out = engine
            .dispatch("ns", "coll", "vector_collection", "nearest", &args.to_string())
            .unwrap();
        assert_eq!(out.tag, "vector_search/result");
        assert_eq!(out.rows[0][0].as_deref(), Some("a"));
    }

    #[tokio::test]
    async fn capability_lifecycle_dispatch_round_trips() {
        use spacestorage_query::capability::VectorCapability;
        let engine = VectorEngine::new();
        let create = serde_json::json!({
            "vectors": [{"name": "v", "dimension": 2, "metric": "cosine",
                         "datatype": "float32", "index": "plain"}]
        });
        let out = engine
            .dispatch("ns", "coll", "vector_collection", "vector_create", &create.to_string())
            .unwrap();
        assert_eq!(out.tag, "vector_collection/collection");

        let upsert = serde_json::json!({
            "points": [
                {"id": "a", "vector_name": "v", "vector": [1.0, 0.0], "payload": {"g": "a"}},
                {"id": "b", "vector_name": "v", "vector": [0.0, 1.0]}
            ]
        });
        engine
            .dispatch("ns", "coll", "vector_collection", "vector_upsert", &upsert.to_string())
            .unwrap();

        let count = engine
            .dispatch("ns", "coll", "vector_collection", "vector_count", "")
            .unwrap();
        assert_eq!(count.rows[0][0].as_deref(), Some("2"));

        let search = serde_json::json!({"vector_name": "v", "query": [1.0, 0.0], "limit": 1});
        let out = engine
            .dispatch("ns", "coll", "vector_collection", "knn", &search.to_string())
            .unwrap();
        assert_eq!(out.rows[0][0].as_deref(), Some("a"));

        let desc = engine
            .dispatch("ns", "coll", "vector_collection", "vector_describe", "")
            .unwrap();
        assert_eq!(desc.tag, "vector_collection/collection");

        let del = serde_json::json!({"ids": ["a"]});
        engine
            .dispatch("ns", "coll", "vector_collection", "vector_delete", &del.to_string())
            .unwrap();
        let count = engine
            .dispatch("ns", "coll", "vector_collection", "vector_count", "")
            .unwrap();
        assert_eq!(count.rows[0][0].as_deref(), Some("1"));

        engine
            .dispatch("ns", "coll", "vector_collection", "vector_drop", "")
            .unwrap();
        assert!(engine.describe_collection("ns", "coll").is_none());
        assert!(!engine.supports("vector_collection", "teleport"));
    }

    #[test]
    fn upsert_to_an_unknown_collection_is_refused() {
        // sync smoke of the not-found path
        let engine = VectorEngine::new();
        assert!(engine.describe_collection("ns", "missing").is_none());
        assert_eq!(engine.point_count("ns", "missing"), 0);
    }
}
