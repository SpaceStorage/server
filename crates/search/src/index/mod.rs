//! Index and shard lifecycle — Increment 1 step 11.
//!
//! Owned by `T053`–`T055` and `T101`–`T111`: create/get/delete with settings and
//! mapping validation, metadata as `ContainerCatalog` rows (never a search
//! index), document CRUD with `_version`/`_seq_no`/`_primary_term`, `_bulk`,
//! refresh, flush and the minimal counters. Increment 1 has one shard per index
//! and one `_doc` shard type.
//!
//! The engine keeps metadata in [`IndexMetadata`] and persists the same body as
//! a catalog row through the catalog's durable hooks; `meta.json` is a recovery
//! aid only (`contracts/persistence-v1.md` §1.1).

pub mod alias;
pub mod bulk;
pub mod by_query;
pub mod analyze;
pub mod create;
pub mod document;
pub mod flush;
pub mod forcemerge;
pub mod health;
pub mod metadata;
pub mod open_close;
pub mod refresh;
pub mod reindex;
pub mod resolve;
pub mod settings;
pub mod slowlog;
pub mod snapshot;
pub mod stats;
pub mod template;

#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use parking_lot::RwLock;
use serde_json::{json, Map, Value};
use std::sync::RwLock as StdRwLock;
use uuid::Uuid;

use spacestorage_storage::SyncMode;
use spacestorage_types::{ContainerCatalog, StorageModeChoice};

/// The catalog handle the engine shares with the process that owns it.
///
/// It is deliberately the same lock type the node and every protocol handler
/// already use (`std::sync::RwLock`), so the engine writes index metadata into
/// the node's one `ContainerCatalog` instead of keeping a second copy (`023`
/// T053a; constitution IV). `IndexHandle::metadata` stays on `parking_lot`
/// because it guards a single in-memory value, never a cross-crate handle.
pub type SharedCatalog = Arc<StdRwLock<ContainerCatalog>>;

use crate::analysis::AnalyzerRegistry;
use crate::error::SearchError;
use crate::mapping::IndexMapping;
use crate::store::{ShardStore, SegmentSet, ShardState};

pub(crate) use document::{PreparedWrite, StageOverlay, Staged, StagedWrite};

/// The catalog row key that holds one index's metadata body.
pub const META_ROW_KEY: &str = "search/index";
/// The recovery-aid file name under the index directory.
pub const META_FILE: &str = "meta.json";

/// `open` or `closed`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IndexState {
    Open,
    Closed,
}

impl IndexState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Closed => "closed",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "open" => Some(Self::Open),
            "closed" => Some(Self::Closed),
            _ => None,
        }
    }
}

/// The resolved settings an index carries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexSettings {
    pub number_of_shards: u32,
    pub number_of_replicas: u32,
    pub refresh_interval: Option<Duration>,
    pub max_result_window: usize,
}

/// One index's metadata (the catalog row body).
#[derive(Debug, Clone, PartialEq)]
pub struct IndexMetadata {
    pub uuid: Uuid,
    pub name: String,
    pub namespace: String,
    pub settings: IndexSettings,
    /// The settings body the client supplied, normalized to an object.
    pub settings_body: Value,
    pub mapping: IndexMapping,
    /// The index's analysis registry: built-ins plus every custom component
    /// declared under `[settings.analysis]`.
    pub analysis: AnalyzerRegistry,
    pub aliases: BTreeMap<String, Value>,
    pub state: IndexState,
    /// Bumps on every mapping/settings/alias mutation.
    pub generation: u64,
    /// The mapping generation documents were written against.
    pub mapping_generation: u64,
    pub created_version: String,
    /// Set when the catalog and `meta.json` disagree; the shard must be
    /// rebuilt before it is trusted (`contracts/persistence-v1.md` §1.1).
    pub needs_reindex: bool,
    /// Hidden from a wildcard expansion unless `expand_wildcards=hidden|all`.
    pub hidden: bool,
    /// The data stream this index backs, when it is a backing index.
    pub data_stream: Option<String>,
    /// True for the one backing index that accepts writes.
    pub write_index: bool,
}

impl IndexMetadata {
    /// The `GET /{index}` body: settings, mappings and aliases only.
    pub fn public_json(&self) -> Value {
        serde_json::json!({
            "settings": self.settings_body,
            "mappings": self.mapping.to_json(),
            "aliases": Value::Object(
                self.aliases
                    .iter()
                    .map(|(name, body)| (name.clone(), body.clone()))
                    .collect::<Map<String, Value>>()
            ),
        })
    }

    /// The full catalog row body (the source of truth across restarts).
    pub fn row_json(&self) -> Value {
        serde_json::json!({
            "uuid": self.uuid.to_string(),
            "name": self.name,
            "namespace": self.namespace,
            "settings": self.settings_body,
            "mappings": self.mapping.to_json(),
            "aliases": self.aliases,
            "state": self.state.as_str(),
            "generation": self.generation,
            "mapping_generation": self.mapping_generation,
            "created_version": self.created_version,
            "needs_reindex": self.needs_reindex,
            "hidden": self.hidden,
            "data_stream": self.data_stream,
            "write_index": self.write_index,
            "number_of_shards": self.settings.number_of_shards,
            "number_of_replicas": self.settings.number_of_replicas,
        })
    }

    /// Parse a row body written by [`Self::row_json`].
    pub fn from_row_json(value: &Value) -> Result<Self, SearchError> {
        let object = value.as_object().ok_or_else(|| SearchError::CorruptSegment {
            section: "metadata".into(),
            detail: "the catalog row is not an object".into(),
        })?;
        let uuid = object
            .get("uuid")
            .and_then(Value::as_str)
            .and_then(|text| Uuid::parse_str(text).ok())
            .ok_or_else(|| SearchError::CorruptSegment {
                section: "metadata".into(),
                detail: "the catalog row has no valid uuid".into(),
            })?;
        let name = required_string(object, "name")?;
        let namespace = required_string(object, "namespace")?;
        let settings_body = object
            .get("settings")
            .cloned()
            .unwrap_or_else(|| Value::Object(Map::new()));
        let settings = parse_settings(&settings_body, 1, Some(Duration::from_millis(1000)), 10_000)?;
        // Synonym files were inlined at create time, so no file IO is needed to
        // rebuild the registry from the persisted settings.
        let analysis = crate::analysis::custom::parse_analysis_settings(
            &settings_body,
            std::path::Path::new("."),
        )?
        .map(|parsed| parsed.registry)
        .unwrap_or_else(AnalyzerRegistry::with_builtins);
        let mapping = object
            .get("mappings")
            .map(IndexMapping::from_json)
            .transpose()?
            .unwrap_or_else(IndexMapping::empty);
        let aliases = match object.get("aliases") {
            Some(Value::Object(map)) => map
                .iter()
                .map(|(name, body)| (name.clone(), body.clone()))
                .collect(),
            None => BTreeMap::new(),
            Some(_) => {
                return Err(SearchError::CorruptSegment {
                    section: "metadata".into(),
                    detail: "aliases must be an object".into(),
                });
            }
        };
        let state = object
            .get("state")
            .and_then(Value::as_str)
            .and_then(IndexState::parse)
            .unwrap_or(IndexState::Open);
        let generation = object.get("generation").and_then(Value::as_u64).unwrap_or(1);
        Ok(Self {
            uuid,
            name,
            namespace,
            settings,
            settings_body,
            mapping,
            analysis,
            aliases,
            state,
            generation,
            mapping_generation: object
                .get("mapping_generation")
                .and_then(Value::as_u64)
                .unwrap_or(generation),
            created_version: object
                .get("created_version")
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| crate::compat::VersionBand::default().number),
            needs_reindex: object
                .get("needs_reindex")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            hidden: object
                .get("hidden")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            data_stream: object
                .get("data_stream")
                .and_then(Value::as_str)
                .map(str::to_string),
            write_index: object
                .get("write_index")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        })
    }
}

fn required_string(object: &Map<String, Value>, key: &str) -> Result<String, SearchError> {
    object
        .get(key)
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| SearchError::CorruptSegment {
            section: "metadata".into(),
            detail: format!("the catalog row has no [{key}]"),
        })
}

/// One stored document in the in-memory table. The table is rebuilt from
/// segments + the WAL on open; it is not a second durable format.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocRecord {
    pub source: Vec<u8>,
    pub version: u64,
    pub seq_no: u64,
    pub primary_term: u64,
    /// The shard ordinal the document was routed to (`_routing` or `_id` hash;
    /// `contracts/persistence-v1.md` §3, `data-model.md` DOC-2).
    pub shard: u32,
}

/// The per-index shard table entry: one real [`ShardStore`] plus its durable
/// recovery report (when it was opened from an existing manifest).
#[derive(Debug, Clone)]
pub struct ShardEntry {
    pub shard_id: u32,
    pub store: Arc<ShardStore>,
    pub recovery: Option<crate::store::RecoveryReport>,
}

/// One open index. The shard generation is published through `ArcSwap` inside
/// [`ShardStore`]; readers pin it, so a refresh never changes a live search.
pub struct IndexHandle {
    pub metadata: RwLock<IndexMetadata>,
    /// The real shard table: one entry per shard ordinal (`number_of_shards`).
    pub shards: Vec<ShardEntry>,
    pub(crate) docs: RwLock<BTreeMap<String, DocRecord>>,
    pub(crate) next_seq_no: AtomicU64,
    pub(crate) primary_term: AtomicU64,
    /// Serialises version checks, WAL appends and table mutation for one index
    /// (an async mutex, so no lock guard is ever held across an await boundary
    /// by an `!Send` guard).
    pub(crate) write_lock: tokio::sync::Mutex<()>,
}

impl std::fmt::Debug for IndexHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IndexHandle")
            .field("uuid", &self.metadata.read().uuid)
            .field("shards", &self.shards.len())
            .finish()
    }
}

impl IndexHandle {
    pub fn metadata(&self) -> IndexMetadata {
        self.metadata.read().clone()
    }

    /// The shard table (`number_of_shards` real stores).
    pub fn shard_table(&self) -> &[ShardEntry] {
        &self.shards
    }

    /// The primary store of shard `0` (single-shard paths and tests).
    pub fn primary(&self) -> &Arc<ShardStore> {
        &self.shards[0].store
    }

    /// The pinned generation a search reads. Holding the `Arc` keeps the view
    /// stable across a concurrent refresh.
    ///
    /// For a multi-shard index every shard's committed segments are projected
    /// into one immutable view: segment ids are UUIDs, so the union is
    /// unambiguous and a caller holding it keeps a consistent snapshot across
    /// concurrent refreshes of individual shards.
    pub fn generation(&self) -> Arc<SegmentSet> {
        if self.shards.len() == 1 {
            return self.primary().pin();
        }
        let mut set = SegmentSet::new(0);
        for entry in &self.shards {
            let one = entry.store.pin();
            set.generation = set.generation.max(one.generation);
            set.segments.extend(one.segments.iter().cloned());
            for (segment, delta) in &one.deletes {
                set.deletes.insert(*segment, delta.clone());
            }
            for (segment, level) in &one.levels {
                set.levels.insert(*segment, *level);
            }
        }
        Arc::new(set)
    }

    /// The real state of every shard copy, in shard order.
    pub fn shard_states(&self) -> Vec<(u32, ShardState)> {
        self.shards
            .iter()
            .map(|entry| (entry.shard_id, entry.store.state()))
            .collect()
    }

    /// The aggregate state of the primary copy set (open only when every shard
    /// is open and assigned). Retained for the single-shard call sites.
    pub fn state(&self) -> ShardState {
        let mut combined = ShardState {
            open: true,
            assigned: true,
            docs: 0,
            segments: 0,
        };
        for (_, state) in self.shard_states() {
            combined.open &= state.open;
            combined.assigned &= state.assigned;
            combined.docs = combined.docs.saturating_add(state.docs);
            combined.segments += state.segments;
        }
        combined
    }

    /// The deterministic shard for a document: `_routing` when supplied,
    /// otherwise the `_id` (`data-model.md` DOC-2).
    pub fn shard_for(&self, id: &str, routing: Option<&str>) -> u32 {
        if self.shards.len() <= 1 {
            return 0;
        }
        let key = routing.unwrap_or(id);
        let hash = fnv1a64(key.as_bytes(), 0xcbf2_9ce4_8422_2325);
        (hash % self.shards.len() as u64) as u32
    }

    /// The store of one shard ordinal.
    pub fn shard_store(&self, shard_id: u32) -> Option<&Arc<ShardStore>> {
        self.shards
            .iter()
            .find(|entry| entry.shard_id == shard_id)
            .map(|entry| &entry.store)
    }

    pub fn doc_count(&self) -> u64 {
        self.docs.read().len() as u64
    }

    pub(crate) fn next_seq_no(&self) -> u64 {
        self.next_seq_no.fetch_add(1, Ordering::SeqCst)
    }

    pub(crate) fn next_primary_term(&self) -> u64 {
        self.primary_term.load(Ordering::SeqCst).max(1)
    }
}

/// Persistence parameters for one index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VersionType {
    Internal,
    External,
    ExternalGte,
}

impl VersionType {
    pub fn parse(text: &str) -> Result<Self, SearchError> {
        match text {
            "internal" => Ok(Self::Internal),
            "external" => Ok(Self::External),
            "external_gte" => Ok(Self::ExternalGte),
            other => Err(SearchError::IllegalArgument {
                reason: format!("version_type [{other}] is not internal|external|external_gte"),
            }),
        }
    }
}

/// `refresh` query parameter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RefreshPolicy {
    #[default]
    False,
    True,
    WaitFor,
}

impl RefreshPolicy {
    pub fn parse(text: &str) -> Result<Self, SearchError> {
        match text {
            "false" | "" => Ok(Self::False),
            "true" => Ok(Self::True),
            "wait_for" => Ok(Self::WaitFor),
            other => Err(SearchError::IllegalArgument {
                reason: format!("refresh [{other}] is not true|false|wait_for"),
            }),
        }
    }

    pub fn requests_refresh(self) -> bool {
        !matches!(self, Self::False)
    }
}

/// `op_type`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OpType {
    #[default]
    Index,
    Create,
}

impl OpType {
    pub fn parse(text: &str) -> Result<Self, SearchError> {
        match text {
            "index" => Ok(Self::Index),
            "create" => Ok(Self::Create),
            other => Err(SearchError::IllegalArgument {
                reason: format!("op_type [{other}] is not index|create"),
            }),
        }
    }
}

/// Parameters shared by index/create/update/delete.
#[derive(Debug, Clone, Default)]
pub struct WriteParams {
    pub version: Option<u64>,
    pub version_type: Option<VersionType>,
    pub if_seq_no: Option<u64>,
    pub if_primary_term: Option<u64>,
    pub refresh: RefreshPolicy,
    pub routing: Option<String>,
    pub wait_for_active_shards: Option<String>,
    pub op_type: OpType,
    /// `?pipeline=` / a bulk action's `pipeline` (`FR-OS-1106`).
    pub pipeline: Option<String>,
    /// `?retry_on_conflict=` — how many times `_update` re-reads and replays a
    /// version conflict (`FR-OS-305`). Only `_update` consumes it.
    pub retry_on_conflict: u32,
}

/// The result of one document write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocWriteResult {
    pub index: String,
    pub id: String,
    pub version: u64,
    pub seq_no: u64,
    pub primary_term: u64,
    /// `created`, `updated`, `deleted` or `not_found`.
    pub result: &'static str,
}

impl DocWriteResult {
    pub fn status(&self) -> u16 {
        match self.result {
            "created" => 201,
            "not_found" => 404,
            _ => 200,
        }
    }

    pub fn to_json(&self) -> Value {
        serde_json::json!({
            "_index": self.index,
            "_id": self.id,
            "_version": self.version,
            "result": self.result,
            "_seq_no": self.seq_no,
            "_primary_term": self.primary_term,
        })
    }
}

/// One `GET /{index}/_doc/{id}` result.
#[derive(Debug, Clone, PartialEq)]
pub struct GetDocResult {
    pub index: String,
    pub id: String,
    pub found: bool,
    pub source: Option<Value>,
    pub version: u64,
    pub seq_no: u64,
    pub primary_term: u64,
    pub routing: Option<String>,
}

impl GetDocResult {
    pub fn to_json(&self) -> Value {
        if !self.found {
            return serde_json::json!({
                "_index": self.index,
                "_id": self.id,
                "found": false,
            });
        }
        serde_json::json!({
            "_index": self.index,
            "_id": self.id,
            "_version": self.version,
            "_seq_no": self.seq_no,
            "_primary_term": self.primary_term,
            "found": true,
            "_source": self.source,
        })
    }
}

/// The engine: the index table plus the catalog binding and shard options.
pub struct IndexEngine {
    pub(crate) options: crate::SearchOptions,
    pub(crate) catalog: SharedCatalog,
    pub(crate) namespace: String,
    pub(crate) node_id: String,
    pub(crate) sync: SyncMode,
    pub(crate) registry: AnalyzerRegistry,
    pub(crate) breakers: crate::breaker::BreakerSet,
    pub(crate) indices: RwLock<BTreeMap<String, Arc<IndexHandle>>>,
    /// Serialises index creation/rollover checks so two concurrent creates of
    /// the same backing index cannot both pass the name check and overwrite
    /// each other's metadata.
    pub(crate) create_lock: tokio::sync::Mutex<()>,
    /// Registered snapshot repositories (registry rows in `.os-repositories`).
    pub(crate) repositories: RwLock<BTreeMap<String, crate::store::Repository>>,
    /// Data streams, policies and managed-index rows (`.os-lifecycle`).
    pub(crate) lifecycle: RwLock<crate::lifecycle::LifecycleState>,
    /// Ingest pipelines (`.os-ingest`), parsed at write and load time.
    pub(crate) pipelines: RwLock<
        BTreeMap<String, Arc<crate::ingest::pipeline::PipelineDefinition>>,
    >,
    /// Search pipelines (`.os-pipeline`), parsed at write and load time.
    pub(crate) search_pipelines: RwLock<
        BTreeMap<String, Arc<crate::pipeline::SearchPipeline>>,
    >,
    /// Index transforms (`.os-transform`), with their durable checkpoints.
    pub(crate) transforms: RwLock<
        BTreeMap<String, Arc<crate::transform::TransformDefinition>>,
    >,
    /// The secret presented to a SpaceStorage peer (the cluster join secret).
    pub(crate) federation_secret: parking_lot::RwLock<Vec<u8>>,
    /// Stored scripts (`.os-scripts`), keyed by id.
    pub(crate) scripts: RwLock<BTreeMap<String, Value>>,
    /// The `020` vector engine this node projects `knn_vector` fields onto. One
    /// instance per search engine, never a second ANN implementation.
    pub(crate) vector_engine: Arc<spacestorage_vector::VectorEngine>,
    /// One projection per `(index uuid, vector field)`, created on first use.
    pub(crate) vectors: parking_lot::Mutex<
        BTreeMap<(Uuid, String), Arc<crate::vector::index::VectorProjection>>,
    >,
    /// Durable `_cluster/settings` rows (`.os-cluster`), read under a lock so a
    /// `PUT /_cluster/settings` is visible to the next request.
    pub(crate) cluster_settings: parking_lot::RwLock<crate::cluster::state::ClusterSettings>,
    /// Real in-flight work, shared by every connection (`_tasks`).
    pub(crate) tasks: Arc<crate::cluster::tasks::TaskRegistry>,
    /// Open scroll/PIT contexts (`T239`), bounded by
    /// `search.max_open_scroll_context`.
    pub(crate) scroll: crate::query::scroll::ScrollRegistry,
    /// The retained slow requests and their counters (`T247`).
    pub(crate) slowlog: slowlog::SlowLog,
    /// When this engine was built, for `_nodes/stats` uptime.
    pub(crate) started: std::time::Instant,
}

impl std::fmt::Debug for IndexEngine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IndexEngine")
            .field("namespace", &self.namespace)
            .field("indices", &self.indices.read().keys().collect::<Vec<_>>())
            .finish()
    }
}

impl IndexEngine {
    /// Build an engine without opening any shard. [`Self::open`] loads the
    /// catalog rows and recovers each shard.
    pub fn new(
        options: crate::SearchOptions,
        catalog: SharedCatalog,
        namespace: impl Into<String>,
        node_id: impl Into<String>,
        sync: SyncMode,
    ) -> Self {
        let breakers = crate::breaker::BreakerSet::from_options(&options);
        let node_id = node_id.into();
        Self {
            options,
            catalog,
            namespace: namespace.into(),
            tasks: crate::cluster::tasks::TaskRegistry::new(node_id.clone()),
            scroll: crate::query::scroll::ScrollRegistry::new(),
            slowlog: slowlog::SlowLog::new(),
            node_id,
            sync,
            registry: AnalyzerRegistry::with_builtins(),
            breakers,
            indices: RwLock::new(BTreeMap::new()),
            create_lock: tokio::sync::Mutex::new(()),
            repositories: RwLock::new(BTreeMap::new()),
            lifecycle: RwLock::new(crate::lifecycle::LifecycleState::default()),
            pipelines: RwLock::new(BTreeMap::new()),
            search_pipelines: RwLock::new(BTreeMap::new()),
            transforms: RwLock::new(BTreeMap::new()),
            federation_secret: parking_lot::RwLock::new(Vec::new()),
            scripts: RwLock::new(BTreeMap::new()),
            vector_engine: Arc::new(spacestorage_vector::VectorEngine::new()),
            vectors: parking_lot::Mutex::new(BTreeMap::new()),
            cluster_settings: parking_lot::RwLock::new(
                crate::cluster::state::ClusterSettings::default(),
            ),
            started: std::time::Instant::now(),
        }
    }

    /// Open every `search_index` container of this namespace from the catalog
    /// and recover its shard. Catalog rows are read before any shard is opened.
    pub async fn open(
        options: crate::SearchOptions,
        catalog: SharedCatalog,
        namespace: impl Into<String>,
        node_id: impl Into<String>,
        sync: SyncMode,
    ) -> Result<Self, SearchError> {
        let engine = Self::new(options, catalog, namespace, node_id, sync);
        engine.load_from_catalog().await?;
        Ok(engine)
    }

    pub fn namespace(&self) -> &str {
        &self.namespace
    }

    /// The node identity this engine was opened for (root/`_nodes` name).
    pub fn node_id(&self) -> &str {
        &self.node_id
    }

    /// The shared real-task registry (`_tasks`).
    pub fn tasks(&self) -> &Arc<crate::cluster::tasks::TaskRegistry> {
        &self.tasks
    }

    /// The retained slow requests (`T247`).
    pub fn slow_log(&self) -> &slowlog::SlowLog {
        &self.slowlog
    }

    /// The `opensearch_slowlog_*` Prometheus text for this node.
    pub fn slowlog_metrics(&self) -> String {
        self.slowlog.metrics()
    }

    /// Record one executed search against the index's effective thresholds.
    fn record_slow_search(
        &self,
        handle: &IndexHandle,
        request: &crate::query::SearchRequest,
        took: std::time::Duration,
    ) {
        let metadata = handle.metadata();
        let thresholds = slowlog::thresholds(
            &metadata.settings_body,
            &self.cluster_settings(),
            slowlog::Kind::Search,
        );
        let Some(level) = thresholds.level_for(took) else {
            return;
        };
        let shard = handle
            .shard_table()
            .iter()
            .map(|entry| entry.shard_id.to_string())
            .collect::<Vec<_>>()
            .join(",");
        let detail = json!({
            "query": request.query.to_json(),
            "from": request.from,
            "size": request.size,
            "knn": request.knn.len(),
            "aggs": request.aggs.keys().cloned().collect::<Vec<_>>(),
        })
        .to_string();
        self.slowlog.record(slowlog::Record {
            kind: slowlog::Kind::Search,
            level,
            index: metadata.name,
            shard,
            took_millis: took.as_millis() as u64,
            detail,
        });
    }

    /// Record one executed document write against the index's effective
    /// thresholds.
    fn record_slow_index(
        &self,
        handle: &IndexHandle,
        id: &str,
        source: &Value,
        shard: u32,
        took: std::time::Duration,
    ) {
        let metadata = handle.metadata();
        let thresholds = slowlog::thresholds(
            &metadata.settings_body,
            &self.cluster_settings(),
            slowlog::Kind::Indexing,
        );
        let Some(level) = thresholds.level_for(took) else {
            return;
        };
        let detail = json!({ "id": id, "source": source }).to_string();
        self.slowlog.record(slowlog::Record {
            kind: slowlog::Kind::Indexing,
            level,
            index: metadata.name,
            shard: shard.to_string(),
            took_millis: took.as_millis() as u64,
            detail,
        });
    }

    /// Milliseconds since this engine was built (`_nodes/stats` uptime).
    pub fn uptime_millis(&self) -> u64 {
        self.started.elapsed().as_millis() as u64
    }

    /// The configured version band (`GET /` reports it; never a hardcoded one).
    pub fn version_band(&self) -> &crate::VersionBand {
        &self.options.version_band
    }

    /// A deterministic cluster UUID derived from the real node identity.
    ///
    /// Increment 1 has no control-plane cluster UUID wired into the handler, so
    /// the value is derived from the node id rather than invented per request.
    /// The bytes are laid out as an RFC 4122 version-5-shaped UUID; the hash is
    /// the in-tree FNV-1a so no extra crate is pulled in for `uuid`'s `v5`
    /// feature (`sha1_smol`).
    pub fn cluster_uuid(&self) -> Uuid {
        let mut bytes = [0u8; 16];
        bytes[..8].copy_from_slice(&fnv1a64(self.node_id.as_bytes(), 0xcbf2_9ce4_8422_2325).to_be_bytes());
        bytes[8..].copy_from_slice(&fnv1a64(self.node_id.as_bytes(), 0x9e37_79b9_7f4a_7c15).to_be_bytes());
        bytes[6] = (bytes[6] & 0x0f) | 0x50;
        bytes[8] = (bytes[8] & 0x3f) | 0x80;
        Uuid::from_bytes(bytes)
    }

    pub fn catalog(&self) -> &SharedCatalog {
        &self.catalog
    }

    /// Look up an open index.
    pub fn index(&self, name: &str) -> Result<Arc<IndexHandle>, SearchError> {
        self.indices
            .read()
            .get(name)
            .cloned()
            .ok_or_else(|| SearchError::IndexNotFound {
                index: name.to_string(),
            })
    }

    /// Every open index name, sorted.
    pub fn index_names(&self) -> Vec<String> {
        self.indices.read().keys().cloned().collect()
    }

    /// The index directory (`<index_root>/ns/<namespace>/<container>/search/`).
    pub(crate) fn index_dir(&self, container: Uuid, uuid: Uuid) -> PathBuf {
        self.options
            .index_root
            .join("ns")
            .join(&self.namespace)
            .join(container.to_string())
            .join("search")
            .join(uuid.to_string())
    }

    /// The storage root relative repository locations resolve against.
    pub fn index_root(&self) -> &std::path::Path {
        &self.options.index_root
    }

    pub(crate) fn shard_paths(
        &self,
        container: Uuid,
        uuid: Uuid,
        shard_id: u32,
    ) -> crate::store::ShardPaths {
        crate::store::ShardPaths::in_namespace(
            &self.options.index_root,
            &self.namespace,
            &container.to_string(),
            uuid,
            shard_id,
        )
    }

    pub(crate) fn ensure_open(handle: &IndexHandle) -> Result<(), SearchError> {
        let metadata = handle.metadata.read();
        if metadata.state == IndexState::Closed {
            return Err(SearchError::IndexClosed {
                index: metadata.name.clone(),
            });
        }
        Ok(())
    }

    /// Refuse a write to a non-write backing index or a lifecycle read-only
    /// index (`FR-OS-1002`, `T161`).
    pub(crate) fn ensure_writable(handle: &IndexHandle) -> Result<(), SearchError> {
        let metadata = handle.metadata.read();
        if metadata.data_stream.is_some() && !metadata.write_index {
            return Err(SearchError::IllegalArgument {
                reason: format!(
                    "[{}] is not the write index of data stream [{}]; write to the stream name \
                     instead",
                    metadata.name,
                    metadata.data_stream.as_deref().unwrap_or_default()
                ),
            });
        }
        if let Some(reason) = Self::write_block(&metadata) {
            return Err(SearchError::IllegalArgument { reason });
        }
        Ok(())
    }

    /// `GET /{index}` — settings, mappings, aliases.
    pub fn get_index(&self, name: &str) -> Result<Value, SearchError> {
        Ok(self.index(name)?.metadata().public_json())
    }

    /// `GET/POST /{index}/_search` over a pinned generation.
    pub fn search(
        &self,
        index: &str,
        request: &crate::query::SearchRequest,
    ) -> Result<crate::query::SearchResponse, SearchError> {
        let started = std::time::Instant::now();
        let handle = self.index(index)?;
        Self::ensure_open(&handle)?;
        let metadata = handle.metadata();
        let set = handle.generation();
        let mut response = crate::query::search(
            &set,
            index,
            &metadata.mapping,
            &metadata.analysis,
            &metadata.settings_body,
            request,
            metadata.settings.max_result_window,
            &self.breakers,
            self.effective_max_buckets(),
        )?;
        // `_shards` counts real shard copies, not segments.
        let states = handle.shard_states();
        response.shards.total = states.len() as u32;
        response.shards.successful = states.iter().filter(|(_, state)| state.open).count() as u32;
        response.shards.failed =
            states.iter().filter(|(_, state)| !state.open).count() as u32;
        self.record_slow_search(&handle, request, started.elapsed());
        Ok(response)
    }

    /// The projection for one `(index, field)`, created on first use.
    fn vector_projection(
        &self,
        index_uuid: Uuid,
        field: &str,
    ) -> Arc<crate::vector::index::VectorProjection> {
        let key = (index_uuid, field.to_string());
        let mut projections = self.vectors.lock();
        if let Some(existing) = projections.get(&key) {
            return Arc::clone(existing);
        }
        let projection = Arc::new(crate::vector::index::VectorProjection::new(
            Arc::clone(&self.vector_engine),
            self.namespace.clone(),
            format!("{index_uuid}.{field}"),
        ));
        projections.insert(key, Arc::clone(&projection));
        projection
    }

    /// Drop every projection of a deleted index (and its native collections).
    pub(crate) fn forget_index_vectors(&self, index_uuid: Uuid) {
        let dropped: Vec<Arc<crate::vector::index::VectorProjection>> = {
            let mut projections = self.vectors.lock();
            let keys: Vec<(Uuid, String)> = projections
                .keys()
                .filter(|(uuid, _)| *uuid == index_uuid)
                .cloned()
                .collect();
            keys.into_iter()
                .filter_map(|key| projections.remove(&key))
                .collect()
        };
        crate::vector::index::forget(dropped);
    }

    /// `GET/POST /{index}/_search` with `knn` clauses (`T132`; `FR-OS-803`).
    ///
    /// A request without `knn` follows the synchronous lexical path unchanged.
    /// Otherwise the native engine resolves each clause first (asynchronously,
    /// on its blocking seam) and the executor walks the combined tree with
    /// those per-document scores.
    pub async fn search_with_knn(
        &self,
        index: &str,
        request: &crate::query::SearchRequest,
    ) -> Result<crate::query::SearchResponse, SearchError> {
        if request.knn.is_empty() {
            return self.search(index, request);
        }
        let started = std::time::Instant::now();
        let handle = self.index(index)?;
        Self::ensure_open(&handle)?;
        let metadata = handle.metadata();
        let set = handle.generation();
        // Refuse a non-vector field or an out-of-bound `k` before building
        // anything.
        for clause in &request.knn {
            clause.validate_against(&metadata.mapping)?;
        }
        let context =
            crate::query::ExecContext::new(&set, &metadata.mapping, &metadata.analysis);
        let mut resolved = Vec::with_capacity(request.knn.len());
        for clause in &request.knn {
            let projection = self.vector_projection(metadata.uuid, &clause.field);
            let scores = projection.resolve_clause(&context, clause).await?;
            resolved.push((clause.clone(), scores));
        }
        let resolutions = crate::vector::query::KnnResolutions::new(
            resolved,
            crate::vector::hybrid::knn_size(&request.knn),
        );
        let mut response = crate::query::search_with_knn(
            &set,
            index,
            &metadata.mapping,
            &metadata.analysis,
            &metadata.settings_body,
            request,
            metadata.settings.max_result_window,
            &self.breakers,
            self.effective_max_buckets(),
            &resolutions,
        )?;
        let states = handle.shard_states();
        response.shards.total = states.len() as u32;
        response.shards.successful = states.iter().filter(|(_, state)| state.open).count() as u32;
        response.shards.failed = states.iter().filter(|(_, state)| !state.open).count() as u32;
        self.record_slow_search(&handle, request, started.elapsed());
        Ok(response)
    }


    /// `GET /{index}/_count`.
    pub fn count(
        &self,
        index: &str,
        request: &crate::query::SearchRequest,
    ) -> Result<u64, SearchError> {
        let handle = self.index(index)?;
        Self::ensure_open(&handle)?;
        let metadata = handle.metadata();
        let set = handle.generation();
        crate::query::count(&set, &metadata.mapping, &metadata.analysis, request)
    }

    /// The effective `search.max_open_scroll_context`.
    ///
    /// A durable/transient `PUT /_cluster/settings` value wins over the boot
    /// option, exactly like `search.max_buckets`.
    pub fn effective_max_scroll_context(&self) -> usize {
        self.cluster_settings
            .read()
            .max_open_scroll_context()
            .unwrap_or(self.options.max_open_scroll_context)
    }

    /// The number of live scroll/PIT contexts (after purging expired ones).
    pub fn open_search_contexts(&self) -> usize {
        self.scroll.len()
    }

    /// `GET|POST /{index}/_search?scroll=…`: execute once and pin the result.
    pub fn open_scroll(
        &self,
        index: &str,
        request: &crate::query::SearchRequest,
        keep_alive: std::time::Duration,
    ) -> Result<(crate::query::SearchResponse, String), SearchError> {
        let target = self.resolve_search_target(index)?;
        let handle = self.index(&target)?;
        Self::ensure_open(&handle)?;
        let metadata = handle.metadata();
        let set = handle.generation();
        let materialized = crate::query::scroll_create(
            &set,
            &target,
            &metadata.mapping,
            &metadata.analysis,
            &metadata.settings_body,
            request,
            &self.breakers,
            self.effective_max_buckets(),
        )?;
        let states = handle.shard_states();
        let mut shards = materialized.shards.clone();
        shards.total = states.len() as u32;
        shards.successful = states.iter().filter(|(_, state)| state.open).count() as u32;
        shards.failed = states.iter().filter(|(_, state)| !state.open).count() as u32;

        let page_size = materialized.page_size;
        let first_page: Vec<crate::query::SearchHit> = materialized
            .hits
            .iter()
            .take(page_size)
            .cloned()
            .collect();
        let context = crate::query::scroll::SearchContext {
            kind: crate::query::scroll::ContextKind::Scroll,
            index: target,
            set,
            mapping: metadata.mapping.clone(),
            analysis: metadata.analysis.clone(),
            settings_body: metadata.settings_body.clone(),
            max_result_window: metadata.settings.max_result_window,
            source: request.source.clone(),
            page_size,
            hits: materialized.hits,
            cursor: first_page.len(),
            total: materialized.total,
            max_score: materialized.max_score,
            shards: shards.clone(),
            aggregations: materialized.aggregations.clone(),
            deadline: std::time::Instant::now() + keep_alive,
            keep_alive,
        };
        let id = self
            .scroll
            .open(self.effective_max_scroll_context(), context)?;
        let response = crate::query::SearchResponse {
            took_ms: materialized.took_ms,
            timed_out: materialized.timed_out,
            terminated_early: false,
            shards,
            total: crate::query::TotalHits {
                value: materialized.total as u64,
                relation: "eq",
            },
            max_score: materialized.max_score,
            hits: first_page,
            aggregations: materialized.aggregations,
            scroll_id: Some(id.to_string()),
            pit_id: None,
        };
        Ok((response, id.to_string()))
    }

    /// `GET|POST /_search/scroll`: the next page of a pinned scroll.
    pub fn scroll_next(
        &self,
        scroll_id: &str,
        keep_alive: Option<std::time::Duration>,
    ) -> Result<crate::query::SearchResponse, SearchError> {
        let started = std::time::Instant::now();
        let page = self.scroll.page(scroll_id, keep_alive)?;
        Ok(crate::query::SearchResponse {
            took_ms: started.elapsed().as_millis() as u64,
            timed_out: false,
            terminated_early: false,
            shards: page.shards,
            total: crate::query::TotalHits {
                value: page.total as u64,
                relation: "eq",
            },
            // The documented scroll envelope carries `max_score: null` on every
            // page after the first; the value belongs to the create response.
            max_score: None,
            hits: page.hits,
            aggregations: None,
            scroll_id: Some(page.id.to_string()),
            pit_id: None,
        })
    }

    /// `DELETE /_search/scroll` and `DELETE /_pit`: clear named contexts.
    ///
    /// `_all`, an empty id list and a missing id list clear every context.
    pub fn clear_search_contexts(&self, ids: &[String]) -> Value {
        let mut freed = 0usize;
        if ids.is_empty() || ids.iter().any(|id| id == "_all") {
            freed = self.scroll.clear_all();
        } else {
            for id in ids {
                if self.scroll.clear(id) {
                    freed += 1;
                }
            }
        }
        serde_json::json!({ "succeeded": true, "num_freed": freed })
    }

    /// `POST /{index}/_pit?keep_alive=…` and `POST /_pit`.
    pub fn open_pit(
        &self,
        index: &str,
        keep_alive: std::time::Duration,
    ) -> Result<Value, SearchError> {
        let target = self.resolve_search_target(index)?;
        let handle = self.index(&target)?;
        Self::ensure_open(&handle)?;
        let metadata = handle.metadata();
        let context = crate::query::scroll::SearchContext {
            kind: crate::query::scroll::ContextKind::Pit,
            index: target,
            set: handle.generation(),
            mapping: metadata.mapping.clone(),
            analysis: metadata.analysis.clone(),
            settings_body: metadata.settings_body.clone(),
            max_result_window: metadata.settings.max_result_window,
            source: crate::query::SourceFilter::all(),
            page_size: 0,
            hits: Vec::new(),
            cursor: 0,
            total: 0,
            max_score: None,
            shards: crate::query::ShardsInfo::default(),
            aggregations: None,
            deadline: std::time::Instant::now() + keep_alive,
            keep_alive,
        };
        let id = self
            .scroll
            .open(self.effective_max_scroll_context(), context)?;
        Ok(serde_json::json!({ "id": id.to_string() }))
    }

    /// `_search` with a `pit` body: run over the pinned generation.
    pub fn search_with_pit(
        &self,
        request: &crate::query::SearchRequest,
    ) -> Result<crate::query::SearchResponse, SearchError> {
        let pit = request
            .pit
            .as_ref()
            .ok_or_else(|| SearchError::IllegalArgument {
                reason: "search_with_pit needs a [pit] reference".into(),
            })?;
        if request.search_after.is_some() && request.sort.is_empty() {
            return Err(SearchError::IllegalArgument {
                reason: "[search_after] needs a [sort] with a unique tie-breaker when searching a \
                         point-in-time"
                    .into(),
            });
        }
        let keep_alive = pit
            .keep_alive
            .as_deref()
            .map(crate::query::scroll::parse_keep_alive)
            .transpose()?;
        let snapshot = self.scroll.pit(&pit.id, keep_alive)?;
        let mut response = crate::query::search(
            &snapshot.set,
            &snapshot.index,
            &snapshot.mapping,
            &snapshot.analysis,
            &snapshot.settings_body,
            request,
            snapshot.max_result_window,
            &self.breakers,
            self.effective_max_buckets(),
        )?;
        if let Ok(handle) = self.index(&snapshot.index) {
            let states = handle.shard_states();
            response.shards.total = states.len() as u32;
            response.shards.successful =
                states.iter().filter(|(_, state)| state.open).count() as u32;
            response.shards.failed = states.iter().filter(|(_, state)| !state.open).count() as u32;
        }
        response.pit_id = Some(snapshot.id);
        Ok(response)
    }

    /// The only index `GET /_search` can resolve in Increment 1: exactly one.
    pub fn single_index(&self) -> Result<String, SearchError> {
        let names = self.index_names();
        match names.as_slice() {
            [only] => Ok(only.clone()),
            [] => Err(SearchError::IndexNotFound {
                index: "_all".into(),
            }),
            _ => Err(SearchError::IllegalArgument {
                reason: format!(
                    "GET /_search resolves to exactly one index in this build, but [{}] exist; \
                     name one index",
                    names.len()
                ),
            }),
        }
    }

    /// Resolve a write target (index, data stream or alias).
    ///
    /// A data stream resolves to its one write index. A plain index that is a
    /// non-write backing index is refused by name instead of silently accepting
    /// a write the stream would later roll away.
    pub fn resolve_write_target(&self, target: &str) -> Result<String, SearchError> {
        if self.indices.read().contains_key(target) {
            let metadata = self.index(target)?.metadata();
            if metadata.data_stream.is_some() && !metadata.write_index {
                return Err(SearchError::IllegalArgument {
                    reason: format!(
                        "[{target}] is not the write index of data stream [{}]; write to the \
                         stream name instead",
                        metadata.data_stream.unwrap_or_default()
                    ),
                });
            }
            return Ok(target.to_string());
        }
        if self.data_stream(target).is_some() {
            return self.data_stream_write_index(target);
        }
        let matches = self.resolve_names(
            target,
            resolve::ExpandOptions {
                expand_wildcards: resolve::ExpandWildcards::ALL,
                ignore_unavailable: true,
                allow_no_indices: true,
            },
        )?;
        if matches.len() == 1 {
            let index = matches.into_iter().next().expect("one index");
            let metadata = self.index(&index)?.metadata();
            if metadata
                .aliases
                .get(target)
                .and_then(|body| body.get("is_write_index"))
                .and_then(Value::as_bool)
                == Some(false)
            {
                return Err(SearchError::IllegalArgument {
                    reason: format!(
                        "[{target}] is a non-write alias of [{index}]; name the write index or \
                         enable is_write_index"
                    ),
                });
            }
            return Ok(index);
        }
        // Let the caller's normal `index_not_found` path produce the refusal.
        Ok(target.to_string())
    }

    /// Resolve a search target. DATA-STREAM-1: this build searches one concrete
    /// index per request, so a multi-index data stream is refused by name.
    pub fn resolve_search_target(&self, target: &str) -> Result<String, SearchError> {
        if self.indices.read().contains_key(target) {
            return Ok(target.to_string());
        }
        if let Some(def) = self.data_stream(target) {
            return match def.indices.as_slice() {
                [only] => Ok(only.clone()),
                _ => Err(SearchError::UnsupportedOperation {
                    clause: "data_stream_search".into(),
                    detail: format!(
                        "data stream [{target}] has {} backing indices; this build searches one \
                         concrete index per request, so name a backing index",
                        def.indices.len()
                    ),
                }),
            };
        }
        let matches = self.resolve_names(
            target,
            resolve::ExpandOptions {
                expand_wildcards: resolve::ExpandWildcards::ALL,
                ignore_unavailable: true,
                allow_no_indices: true,
            },
        )?;
        if matches.len() == 1 {
            return Ok(matches.into_iter().next().expect("one index"));
        }
        Ok(target.to_string())
    }

    /// The write-block reason of an index, when a lifecycle action set one.
    pub(crate) fn write_block(metadata: &IndexMetadata) -> Option<String> {
        let index = metadata.settings_body.get("index");
        for key in ["read_only", "read_only_allow_delete", "write"] {
            let blocked = index
                .and_then(|index| index.get("blocks"))
                .and_then(|blocks| blocks.get(key))
                .map(|value| {
                    value
                        .as_bool()
                        .or_else(|| value.as_str().map(|text| text == "true" || text.is_empty()))
                        .unwrap_or(false)
                })
                .unwrap_or(false);
            if blocked {
                return Some(format!(
                    "index [{}] is blocked by [blocks.{key}]; a lifecycle action made it \
                     read-only",
                    metadata.name
                ));
            }
        }
        None
    }

    /// `_cluster/health` view of one index, computed from the real shard table
    /// (`index/health.rs`; `contracts/http-surface-increment1.md` §5, extended
    /// by T112a to every shard and copy).
    pub fn health(&self, name: &str) -> Result<Value, SearchError> {
        let handle = self.index(name)?;
        Ok(health::index_health(&handle.metadata(), &handle))
    }

    /// The real shard state of one index: the aggregate primary-copy state.
    pub fn shard_state(&self, name: &str) -> Result<crate::store::ShardState, SearchError> {
        Ok(self.index(name)?.state())
    }

    /// The real shard table of one index (one entry per shard ordinal).
    pub fn shard_table(&self, name: &str) -> Result<Vec<health::ShardHealth>, SearchError> {
        let handle = self.index(name)?;
        Ok(health::shard_table(&handle))
    }

    /// `level=shards` rows for one index.
    pub fn shards_json(&self, name: &str) -> Result<Value, SearchError> {
        let handle = self.index(name)?;
        Ok(health::shards_json(&handle))
    }
}

/// FNV-1a over `bytes` with an explicit offset basis.
pub(crate) fn fnv1a64(bytes: &[u8], basis: u64) -> u64 {
    let mut hash = basis;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// Resolve the create body's settings into [`IndexSettings`].
///
/// `creation` enables the Increment-1 HTTP rule that a request body asking for
/// more than one shard is refused by name (`contracts/http-surface-increment1.md`
/// §2.1). A reload of a catalog row passes `false`: the durable row is the
/// truth, and the shard table it describes must be opened as written.
pub(crate) fn parse_settings(
    body: &Value,
    default_shards: u32,
    default_refresh: Option<Duration>,
    default_window: usize,
) -> Result<IndexSettings, SearchError> {
    parse_settings_inner(
        body,
        default_shards,
        default_refresh,
        default_window,
        false,
    )
}

pub(crate) fn parse_create_settings(
    body: &Value,
    default_shards: u32,
    default_refresh: Option<Duration>,
    default_window: usize,
) -> Result<IndexSettings, SearchError> {
    parse_settings_inner(
        body,
        default_shards,
        default_refresh,
        default_window,
        true,
    )
}

fn parse_settings_inner(
    body: &Value,
    default_shards: u32,
    default_refresh: Option<Duration>,
    default_window: usize,
    creation: bool,
) -> Result<IndexSettings, SearchError> {
    let body = match body {
        Value::Null => Map::new(),
        Value::Object(map) => map.clone(),
        other => {
            return Err(SearchError::IllegalArgument {
                reason: format!("settings must be an object, got {other}"),
            });
        }
    };
    let index = body
        .get("index")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let lookup = |key: &str| index.get(key).or_else(|| body.get(key));

    // Slow-log thresholds are the only `search.*`/`indexing.*` create settings
    // this build persists; validate them (and refuse any other leaf) before the
    // index row is written (`T247`).
    for stream in ["search", "indexing"] {
        if let Some(slowlog) = index.get(stream).and_then(|value| value.get("slowlog")) {
            let mut pairs = Vec::new();
            crate::index::settings::flatten_dotted(
                &format!("{stream}.slowlog"),
                slowlog,
                &mut pairs,
            );
            for (setting, value) in pairs {
                if !crate::index::slowlog::is_slowlog_setting(&setting) {
                    return Err(SearchError::UnknownSetting { setting });
                }
                crate::index::slowlog::parse_threshold(&value)?;
            }
        }
    }

    let declared_shards = lookup("number_of_shards").is_some();
    let number_of_shards = match lookup("number_of_shards") {
        Some(value) => value
            .as_u64()
            .and_then(|value| u32::try_from(value).ok())
            .filter(|value| *value > 0)
            .ok_or_else(|| SearchError::IllegalArgument {
                reason: "[number_of_shards] must be a positive integer".into(),
            })?,
        None => default_shards,
    };
    if creation && declared_shards && number_of_shards > 1 {
        // Inc-1 creates exactly one shard; T112a makes the health/stats layer
        // multi-shard aware, but the create path stays pinned to the documented
        // single-shard rule (`contracts/http-surface-increment1.md` §2.1).
        return Err(SearchError::IllegalArgument {
            reason: format!(
                "[number_of_shards] is [{number_of_shards}] but this build serves exactly 1 \
                 shard per index until sharding lands"
            ),
        });
    }
    let number_of_replicas = match lookup("number_of_replicas") {
        Some(value) => value
            .as_u64()
            .and_then(|value| u32::try_from(value).ok())
            .ok_or_else(|| SearchError::IllegalArgument {
                reason: "[number_of_replicas] must be a non-negative integer".into(),
            })?,
        None => 0,
    };
    let refresh_interval = match lookup("refresh_interval") {
        None => default_refresh,
        Some(Value::String(text)) if text == "-1" => None,
        Some(Value::String(text)) => Some(parse_duration(text)?),
        Some(Value::Number(number)) => number
            .as_u64()
            .map(Duration::from_millis),
        Some(other) => {
            return Err(SearchError::IllegalArgument {
                reason: format!("refresh_interval must be a string, got {other}"),
            });
        }
    };
    let max_result_window = match lookup("max_result_window") {
        Some(value) => value
            .as_u64()
            .and_then(|value| usize::try_from(value).ok())
            .ok_or_else(|| SearchError::IllegalArgument {
                reason: "[max_result_window] must be a positive integer".into(),
            })?,
        None => default_window,
    };
    Ok(IndexSettings {
        number_of_shards,
        number_of_replicas,
        refresh_interval,
        max_result_window,
    })
}

pub(crate) fn parse_duration(text: &str) -> Result<Duration, SearchError> {
    let split = text
        .find(|ch: char| !ch.is_ascii_digit())
        .ok_or_else(|| SearchError::IllegalArgument {
            reason: format!("[{text}] is not a duration"),
        })?;
    let (number, unit) = text.split_at(split);
    let value: u64 = number.parse().map_err(|_| SearchError::IllegalArgument {
        reason: format!("[{text}] is not a duration"),
    })?;
    let millis = match unit {
        "ms" => value,
        "s" => value.saturating_mul(1_000),
        "m" => value.saturating_mul(60_000),
        "h" => value.saturating_mul(3_600_000),
        "d" => value.saturating_mul(86_400_000),
        other => {
            return Err(SearchError::IllegalArgument {
                reason: format!("duration unit [{other}] is not ms|s|m|h|d"),
            });
        }
    };
    Ok(Duration::from_millis(millis))
}

/// Refuse an index name this build cannot use.
pub(crate) fn validate_index_name(name: &str) -> Result<(), SearchError> {
    let invalid = name.is_empty()
        || name == "."
        || name == ".."
        || name.starts_with(".os-")
        || name.starts_with('_')
        || name.starts_with('-')
        || name.starts_with('+')
        || name
            .chars()
            .any(|ch| matches!(ch, '\\' | '/' | '*' | '?' | '"' | '<' | '>' | '|' | ' ' | ',' | '#'));
    if invalid {
        return Err(SearchError::IllegalArgument {
            reason: format!("[invalid_index_name_exception] Invalid index name [{name}]"),
        });
    }
    Ok(())
}

/// The minimal container schema a `search_index` metadata container carries.
/// It is metadata storage only; documents never live in these rows.
pub(crate) fn metadata_schema() -> spacestorage_types::ContainerSchema {
    spacestorage_types::ContainerSchema {
        fields: vec![spacestorage_types::Field {
            name: "_id".into(),
            domain: spacestorage_types::ValueDomain::Utf8,
            nullable: false,
        }],
    }
}

pub(crate) fn definition() -> spacestorage_types::ContainerDefinition {
    spacestorage_types::ContainerDefinition {
        type_name: spacestorage_types::SEARCH_INDEX_TYPE.into(),
        mode: StorageModeChoice::Persistent,
        multi_active: false,
        schema: Some(metadata_schema()),
        encryption: None,
    }
}

pub(crate) fn map_type_error(error: spacestorage_types::TypeError) -> SearchError {
    match error {
        spacestorage_types::TypeError::AlreadyExists => SearchError::IndexAlreadyExists {
            index: String::new(),
        },
        other => SearchError::IllegalArgument {
            reason: format!("catalog refused the index container: {other}"),
        },
    }
}

pub(crate) fn store_error(error: crate::store::StoreError) -> SearchError {
    SearchError::CorruptSegment {
        section: "index".into(),
        detail: error.to_string(),
    }
}

/// Map a blocking-seam failure (an IO refusal the engine cannot continue past).
pub(crate) fn io_error(error: crate::store::BlockingError) -> SearchError {
    SearchError::CorruptSegment {
        section: "io".into(),
        detail: error.to_string(),
    }
}
