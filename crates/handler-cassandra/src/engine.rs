//! The Cassandra engine: schema registry, table stores, commit log, prepared
//! statements and statement dispatch.
//!
//! One engine instance is one Cassandra node. Table stores share a single
//! commit log ([`spacestorage_storage::DriveWal`] with drive id `cassandra`),
//! which is replayed at boot to recover the memtables.

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock, Weak};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use spacestorage_commit::{CommitService, QuorumLevel, ReadRequest};
use spacestorage_storage::{DriveWal, SyncMode, WalMetrics};
use spacestorage_types::{
    container_id_for, CqlType, CqlValue, ContainerCatalog, ContainerDefinitionRecord,
    ContainerId, ExpectedVersion,
};
use uuid::Uuid;

use crate::ast::{Expr, SelectItem, Statement, TableRef};
use crate::committed_schema::reconcile_committed_containers;
use crate::cluster::HintStore;
use crate::error::{CassandraError, Result};
use crate::exec::{
    self, ColumnSpec, ExecResult, Executor, LwtCompare, Params, RowSet, SchemaChange, SelectOptions,
    TableAccess, WriteOutcome,
};
use crate::keys::{RingNode, TokenRing};
use crate::schema::{ColumnKind, Schema, Table};
use crate::store::{
    map_commit_error, now_ms, open_commit_log, replay_commit_log, CellKey, Mutation, Partition,
    RowDurability, StoreConfig, TableStore,
};

/// Static node identity. This is what `system.local` reports.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NodeIdentity {
    pub host_id: Uuid,
    pub address: IpAddr,
    pub datacenter: String,
    pub rack: String,
    pub tokens: Vec<i64>,
}

impl NodeIdentity {
    pub fn single_node() -> Self {
        Self {
            host_id: Uuid::new_v4(),
            address: "127.0.0.1".parse().expect("ip"),
            datacenter: "datacenter1".into(),
            rack: "rack1".into(),
            // A single token owns the whole ring, which is exactly what a
            // one-node cluster needs for every replication factor.
            tokens: vec![i64::MIN],
        }
    }

    pub fn ring_node(&self) -> RingNode {
        RingNode::new(
            self.host_id.to_string(),
            self.address,
            self.datacenter.clone(),
            self.rack.clone(),
            self.tokens.clone(),
        )
    }
}

/// A peer node the ring knows about.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PeerInfo {
    pub host_id: Uuid,
    pub address: IpAddr,
    pub datacenter: String,
    pub rack: String,
    pub tokens: Vec<i64>,
}

impl PeerInfo {
    pub fn ring_node(&self) -> RingNode {
        RingNode::new(
            self.host_id.to_string(),
            self.address,
            self.datacenter.clone(),
            self.rack.clone(),
            self.tokens.clone(),
        )
    }
}

#[derive(Debug, Clone)]
pub struct EngineConfig {
    pub data_dir: PathBuf,
    pub cluster_name: String,
    pub node: NodeIdentity,
    pub peers: Vec<PeerInfo>,
    pub sync: SyncMode,
    pub memtable_flush_bytes: usize,
    /// Retained for configuration compatibility only. Request paging comes from
    /// the client's `Page_size` flag, and its absence means unlimited
    /// (FR-CNP-032), so nothing reads this field; it is a candidate for removal.
    pub page_size: usize,
    pub write_request_timeout_ms: u64,
    /// `031` T099: projected cluster principals replace the on-disk lab role.
    pub production_auth: Option<Arc<crate::auth::ProductionAuth>>,
}

impl EngineConfig {
    pub fn new(data_dir: impl Into<PathBuf>) -> Self {
        Self {
            data_dir: data_dir.into(),
            cluster_name: "SpaceStorage Cluster".into(),
            node: NodeIdentity::single_node(),
            peers: Vec::new(),
            sync: SyncMode::Fdatasync,
            memtable_flush_bytes: crate::store::DEFAULT_MEMTABLE_FLUSH_BYTES,
            page_size: 5000,
            write_request_timeout_ms: 2000,
            production_auth: None,
        }
    }
}

/// Per-connection state the engine needs to know.
#[derive(Debug, Clone)]
pub struct EngineSession {
    pub keyspace: String,
    pub user: Option<String>,
    pub consistency: Consistency,
    /// Per-statement idempotency token from the native `custom_payload` (`030` T102).
    pub write_idempotency: Option<spacestorage_types::IdempotencyToken>,
}

impl EngineSession {
    pub fn new(keyspace: impl Into<String>) -> Self {
        Self {
            keyspace: keyspace.into(),
            user: None,
            consistency: Consistency::One,
            write_idempotency: None,
        }
    }
}

/// Write/read consistency levels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Consistency {
    Any,
    One,
    Two,
    Three,
    Quorum,
    All,
    LocalQuorum,
    EachQuorum,
    LocalOne,
    Serial,
    LocalSerial,
}

impl Consistency {
    pub fn to_quorum_level(self) -> QuorumLevel {
        match self {
            Self::Any | Self::One => QuorumLevel::One,
            Self::Two => QuorumLevel::Two,
            Self::Three => QuorumLevel::Acks(3),
            Self::Quorum | Self::LocalQuorum | Self::EachQuorum | Self::Serial
            | Self::LocalSerial => QuorumLevel::Quorum,
            Self::All => QuorumLevel::All,
            Self::LocalOne => QuorumLevel::LocalOne,
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s.trim().to_ascii_uppercase().replace('_', "").as_str() {
            "ANY" => Self::Any,
            "ONE" => Self::One,
            "TWO" => Self::Two,
            "THREE" => Self::Three,
            "QUORUM" => Self::Quorum,
            "ALL" => Self::All,
            "LOCALQUORUM" => Self::LocalQuorum,
            "EACHQUORUM" => Self::EachQuorum,
            "LOCALONE" => Self::LocalOne,
            "SERIAL" => Self::Serial,
            "LOCALSERIAL" => Self::LocalSerial,
            _ => return None,
        })
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Any => "ANY",
            Self::One => "ONE",
            Self::Two => "TWO",
            Self::Three => "THREE",
            Self::Quorum => "QUORUM",
            Self::All => "ALL",
            Self::LocalQuorum => "LOCAL_QUORUM",
            Self::EachQuorum => "EACH_QUORUM",
            Self::LocalOne => "LOCAL_ONE",
            Self::Serial => "SERIAL",
            Self::LocalSerial => "LOCAL_SERIAL",
        }
    }

    pub fn is_serial(self) -> bool {
        matches!(self, Self::Serial | Self::LocalSerial)
    }

    /// Required acknowledgements out of `replication_factor` replicas.
    pub fn required(self, replication_factor: usize) -> usize {
        match self {
            Self::Any | Self::One | Self::LocalOne => 1,
            Self::Two => 2,
            Self::Three => 3,
            Self::Quorum | Self::Serial => replication_factor / 2 + 1,
            Self::LocalQuorum | Self::LocalSerial => replication_factor / 2 + 1,
            Self::EachQuorum => replication_factor / 2 + 1,
            Self::All => replication_factor,
        }
    }
}

/// A prepared statement. Ids are SHA-256(query) truncated to 16 bytes; drivers
/// treat them as opaque.
#[derive(Debug)]
pub struct Prepared {
    pub id: Vec<u8>,
    pub query: String,
    pub keyspace: String,
    pub statement: Statement,
    pub bind_columns: Vec<ColumnSpec>,
    pub result_columns: Vec<ColumnSpec>,
}

pub struct CassandraEngine {
    data_dir: PathBuf,
    config: EngineConfig,
    schema: RwLock<Schema>,
    stores: RwLock<HashMap<String, Arc<TableStore>>>,
    wal: Arc<DriveWal>,
    ring: RwLock<TokenRing>,
    prepared: RwLock<HashMap<Vec<u8>, Arc<Prepared>>>,
    peers: RwLock<Vec<Weak<CassandraEngine>>>,
    last_timestamp: AtomicI64,
    /// Serialises auth and DDL only; LWT compares ride `ExpectedVersion` on commit.
    schema_change_gate: tokio::sync::Mutex<()>,
    /// Serialises schema snapshot persistence (`persist_schema`), which is also
    /// called from the committed-schema projection outside the DDL gate.
    schema_persist_lock: Mutex<()>,
    /// Writes owed to replicas that were down when the coordinator ran.
    pub(crate) hints: HintStore,
    /// Weak self-handle, so the synchronous read path can schedule read repair.
    self_ref: OnceLock<Weak<CassandraEngine>>,
    read_repairs: AtomicU64,
    pub started_at_ms: i64,
    pub auth: crate::auth::AuthStore,
    /// Bounded store behind `system_traces`.
    pub traces: crate::trace::TraceStore,
    /// Broadcast bus for `EVENT` notifications.
    events: tokio::sync::broadcast::Sender<crate::events::ServerEvent>,
    /// Product namespace for neutral commits (`demo` in harnesses).
    product_namespace: String,
    /// Neutral commit service; user rows acknowledge through this when present.
    commit: RwLock<Option<Arc<dyn CommitService>>>,
    /// Committed row projection for lazy per-key overlay on reads (`031` INV-006).
    catalog: RwLock<Option<Arc<RwLock<ContainerCatalog>>>>,
}

impl std::fmt::Debug for CassandraEngine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CassandraEngine")
            .field("data_dir", &self.data_dir)
            .field("cluster_name", &self.config.cluster_name)
            .field("host_id", &self.config.node.host_id)
            .finish()
    }
}

impl CassandraEngine {
    /// Open (or create) the node's data directory.
    pub async fn open(config: EngineConfig) -> Result<Arc<Self>> {
        let root = config.data_dir.join("cassandra");
        std::fs::create_dir_all(&root)
            .map_err(|e| CassandraError::Storage(format!("create {}: {e}", root.display())))?;
        let schema = load_schema(&root, &config.cluster_name)?;
        let wal = open_commit_log(
            &config.data_dir,
            &config.node.host_id.to_string(),
            config.sync,
            Arc::new(WalMetrics::default()),
        )
        .await?;
        let ring = TokenRing::build(
            std::iter::once(config.node.ring_node())
                .chain(config.peers.iter().map(PeerInfo::ring_node))
                .collect(),
        );
        let engine = Arc::new(Self {
            data_dir: root.clone(),
            schema: RwLock::new(schema),
            stores: RwLock::new(HashMap::new()),
            wal,
            ring: RwLock::new(ring),
            prepared: RwLock::new(HashMap::new()),
            peers: RwLock::new(Vec::new()),
            last_timestamp: AtomicI64::new(0),
            schema_change_gate: tokio::sync::Mutex::new(()),
            schema_persist_lock: Mutex::new(()),
            hints: HintStore::open(&root)?,
            self_ref: OnceLock::new(),
            read_repairs: AtomicU64::new(0),
            started_at_ms: now_ms(),
            auth: crate::auth::AuthStore::load_with(&root, config.production_auth.clone())?,
            traces: crate::trace::TraceStore::default(),
            events: tokio::sync::broadcast::channel(128).0,
            config,
            product_namespace: "demo".into(),
            commit: RwLock::new(None),
            catalog: RwLock::new(None),
        });
        let _ = engine.self_ref.set(Arc::downgrade(&engine));
        engine.open_stores().await?;
        engine.recover().await?;
        Ok(engine)
    }

    pub fn config(&self) -> &EngineConfig {
        &self.config
    }

    pub fn with_commit(self: Arc<Self>, commit: Arc<dyn CommitService>) -> Arc<Self> {
        *self.commit.write().expect("commit") = Some(commit);
        self
    }

    /// Wire the node's committed catalog for per-key overlay on local reads.
    pub fn with_catalog(self: Arc<Self>, catalog: Arc<RwLock<ContainerCatalog>>) -> Arc<Self> {
        *self.catalog.write().expect("catalog") = Some(catalog);
        self
    }

    pub fn commit_enabled(&self) -> bool {
        self.commit.read().expect("commit").is_some()
    }

    fn container_for(&self, keyspace: &str, table: &str) -> String {
        if keyspace.eq_ignore_ascii_case(&self.product_namespace) {
            table.to_string()
        } else {
            format!("{keyspace}.{table}")
        }
    }

    fn is_system_keyspace(keyspace: &str) -> bool {
        matches!(
            keyspace.to_ascii_lowercase().as_str(),
            "system"
                | "system_schema"
                | "system_auth"
                | "system_distributed"
                | "system_traces"
                | "system_views"
        )
    }

    fn row_durability(
        &self,
        keyspace: &str,
        table: &str,
        level: Option<QuorumLevel>,
        expected: Option<spacestorage_types::ExpectedVersion>,
        idempotency: Option<spacestorage_types::IdempotencyToken>,
    ) -> RowDurability {
        if let Some(commit) = self.commit.read().expect("commit").clone() {
            if Self::is_system_keyspace(keyspace) {
                RowDurability::PrivateWal
            } else {
                RowDurability::Commit {
                    namespace: keyspace.to_string(),
                    container: self.container_for(keyspace, table),
                    level,
                    expected: expected.clone(),
                    idempotency,
                    leadership: expected.map(|_| spacestorage_commit::KeyLeaseTerm {
                        holder: self.config.node.host_id,
                        term: 1,
                    }),
                    commit,
                }
            }
        } else {
            RowDurability::PrivateWal
        }
    }

    /// Hydrate committed catalog rows into memtables (`031` INV-006).
    ///
    /// Returns, per Cassandra container that had CQL catalog payloads, the row
    /// map that should replace the in-memory projection (keys already on disk
    /// with an equal-or-newer SSTable timestamp are omitted). The daemon applies
    /// that trim via [`ContainerCatalog::replace_rows`] on the pre-`Ready` path.
    pub fn recover_from_catalog(
        &self,
        catalog: &ContainerCatalog,
    ) -> Vec<(ContainerId, HashMap<String, Vec<u8>>)> {
        let mut catalog_trims = Vec::new();
        if !self.commit_enabled() {
            return catalog_trims;
        }
        for store in self.stores.read().expect("stores").values() {
            let container = self.container_for(&store.keyspace, &store.table);
            let container_id = container_id_for(&store.keyspace, &container);
            let Ok(described) = catalog.describe(&store.keyspace, &container) else {
                continue;
            };
            if described.model != spacestorage_types::L3Model::CassandraTable {
                continue;
            }
            let Ok(keys) = catalog.keys(container_id) else {
                continue;
            };
            let mut catalog_after = std::collections::HashMap::new();
            let mut saw_cql_payload = false;
            for key in keys {
                let Ok(Some(bytes)) = catalog.get(container_id, &key) else {
                    continue;
                };
                let Ok(catalog_ts) = Mutation::peek_timestamp(bytes) else {
                    continue;
                };
                saw_cql_payload = true;
                if store.has_sstable_catalog_key(&key) {
                    let Some(sstable_ts) = store.sstable_partition_write_ts_for_catalog_key(&key)
                    else {
                        continue;
                    };
                    if catalog_ts <= sstable_ts {
                        continue;
                    }
                    let Ok(mutation) = Mutation::decode(bytes) else {
                        continue;
                    };
                    if !mutation.keyspace.eq_ignore_ascii_case(&store.keyspace)
                        || !mutation.table.eq_ignore_ascii_case(&store.table)
                    {
                        continue;
                    }
                    store.apply_committed_mutation(&mutation);
                    catalog_after.insert(key, bytes.to_vec());
                    continue;
                }
                let Ok(mutation) = Mutation::decode(bytes) else {
                    continue;
                };
                if !mutation.keyspace.eq_ignore_ascii_case(&store.keyspace)
                    || !mutation.table.eq_ignore_ascii_case(&store.table)
                {
                    continue;
                }
                store.apply_committed_mutation(&mutation);
                catalog_after.insert(key, bytes.to_vec());
            }
            if !saw_cql_payload {
                continue;
            }
            catalog_trims.push((container_id, catalog_after));
        }
        catalog_trims
    }

    fn partition_write_ts(partition: &Partition) -> i64 {
        partition
            .cells
            .values()
            .map(|cell| cell.ts)
            .chain(partition.static_cells.values().map(|cell| cell.ts))
            .chain(partition.partition_tombstone.iter().map(|cell| cell.ts))
            .max()
            .unwrap_or(i64::MIN)
    }

    /// Install keyspace and table metadata from committed cluster records (`030` T071).
    pub async fn merge_committed_schema(
        self: &Arc<Self>,
        records: &[ContainerDefinitionRecord],
    ) -> Result<()> {
        let (added, dropped) = {
            let mut schema = self.schema.write().expect("schema");
            reconcile_committed_containers(&mut schema, &self.product_namespace, records)?
        };
        for (keyspace, table) in &dropped {
            let removed = self
                .stores
                .write()
                .expect("stores")
                .remove(&Self::store_key(keyspace, table));
            if let Some(store) = removed {
                let dir = store.data_dir().to_path_buf();
                let _ = std::fs::remove_dir_all(dir);
            }
        }
        if !added.is_empty() || !dropped.is_empty() {
            self.persist_schema()?;
        }
        if added.is_empty() {
            return Ok(());
        }
        let store_config = StoreConfig {
            memtable_flush_bytes: self.config.memtable_flush_bytes,
            bloom_fp_chance: 0.01,
            sync: self.config.sync,
            max_sstables_before_compaction: 4,
        };
        for (keyspace, table, id) in added {
            self.open_store(&keyspace, &table, id, &store_config)
                .await?;
        }
        Ok(())
    }

    async fn lwt_expected(
        &self,
        keyspace: &str,
        table: &str,
        partition: &[u8],
        compare: LwtCompare,
    ) -> Result<Option<ExpectedVersion>> {
        if !self.commit_enabled() {
            return Ok(None);
        }
        let Some(commit) = self.commit.read().expect("commit").clone() else {
            return Ok(None);
        };
        let container = self.container_for(keyspace, table);
        let request = ReadRequest {
            namespace: keyspace.to_string(),
            container,
            key: partition.to_vec(),
            level: Some(QuorumLevel::One),
        };
        let result = commit.read_point(request).await.map_err(map_commit_error)?;
        Ok(match compare {
            LwtCompare::AnyPresent => Some(ExpectedVersion::AnyPresent),
            LwtCompare::ExactFromRead => result
                .version
                .map(|version| ExpectedVersion::exact(version.op_id, version.hlc)),
        })
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    pub fn schema(&self) -> Schema {
        self.schema.read().expect("schema").clone()
    }

    pub fn schema_version(&self) -> Uuid {
        self.schema.read().expect("schema").schema_version
    }

    pub fn ring(&self) -> TokenRing {
        self.ring.read().expect("ring").clone()
    }

    /// Subscribe a connection to `EVENT` notifications.
    pub fn subscribe_events(
        &self,
    ) -> tokio::sync::broadcast::Receiver<crate::events::ServerEvent> {
        self.events.subscribe()
    }

    /// Publish one notification to every subscribed connection.
    pub fn emit_event(&self, event: crate::events::ServerEvent) {
        // `send` only fails when nothing is subscribed, which is normal.
        let _ = self.events.send(event);
    }

    /// Register an in-process peer so replicas receive writes and reads.
    pub fn attach_peer(self: &Arc<Self>, peer: &Arc<CassandraEngine>) {
        let mut newly_attached = false;
        {
            let mut peers = self.peers.write().expect("peers");
            if !peers
                .iter()
                .filter_map(Weak::upgrade)
                .any(|p| p.config.node.host_id == peer.config.node.host_id)
            {
                peers.push(Arc::downgrade(peer));
                newly_attached = true;
            }
        }
        {
            let mut peers = peer.peers.write().expect("peers");
            if !peers
                .iter()
                .filter_map(Weak::upgrade)
                .any(|p| p.config.node.host_id == self.config.node.host_id)
            {
                peers.push(Arc::downgrade(self));
            }
        }
        // Both rings must know every node.
        let nodes: Vec<RingNode> = std::iter::once(self)
            .chain(self.peer_engines().iter())
            .flat_map(|e| {
                std::iter::once(e.config.node.ring_node())
                    .chain(e.config.peers.iter().map(PeerInfo::ring_node))
            })
            .collect();
        let ring = TokenRing::build(nodes);
        *self.ring.write().expect("ring") = ring.clone();
        *peer.ring.write().expect("ring") = ring;
        if newly_attached {
            let address = peer.config.node.address;
            self.emit_event(crate::events::ServerEvent::Topology {
                change: crate::events::TopologyChange::NewNode,
                address,
            });
            self.emit_event(crate::events::ServerEvent::Status {
                change: crate::events::StatusChange::Up,
                address,
            });
        }
        // A replica that just came back is owed whatever we recorded for it.
        if tokio::runtime::Handle::try_current().is_ok() {
            let coordinator = Arc::clone(self);
            let returning = Arc::clone(peer);
            tokio::spawn(async move {
                let _ = coordinator.replay_hints(&returning).await;
                let _ = returning.replay_hints(&coordinator).await;
            });
        }
    }

    pub fn peer_engines(&self) -> Vec<Arc<CassandraEngine>> {
        self.peers
            .read()
            .expect("peers")
            .iter()
            .filter_map(Weak::upgrade)
            .collect()
    }

    fn store_key(keyspace: &str, table: &str) -> String {
        format!(
            "{}.{}",
            keyspace.to_ascii_lowercase(),
            table.to_ascii_lowercase()
        )
    }

    async fn open_stores(&self) -> Result<()> {
        let tables: Vec<(String, String, Uuid)> = {
            let schema = self.schema.read().expect("schema");
            schema
                .all_tables()
                .map(|(_, t)| (t.keyspace.clone(), t.name.clone(), t.id))
                .collect()
        };
        let store_config = StoreConfig {
            memtable_flush_bytes: self.config.memtable_flush_bytes,
            bloom_fp_chance: 0.01,
            sync: self.config.sync,
            max_sstables_before_compaction: 4,
        };
        for (keyspace, table, id) in tables {
            self.open_store(&keyspace, &table, id, &store_config)
                .await?;
        }
        Ok(())
    }

    async fn open_store(
        &self,
        keyspace: &str,
        table: &str,
        id: Uuid,
        config: &StoreConfig,
    ) -> Result<Arc<TableStore>> {
        let store = Arc::new(
            TableStore::open(
                &self.data_dir,
                keyspace,
                table,
                id,
                config.clone(),
                Arc::clone(&self.wal),
            )
            .await?,
        );
        self.stores
            .write()
            .expect("stores")
            .insert(Self::store_key(keyspace, table), Arc::clone(&store));
        Ok(store)
    }

    async fn recover(&self) -> Result<()> {
        if self.commit_enabled() {
            return Ok(());
        }
        let mutations = replay_commit_log(&self.wal).await?;
        if mutations.is_empty() {
            return Ok(());
        }
        let stores: Vec<Arc<TableStore>> = self
            .stores
            .read()
            .expect("stores")
            .values()
            .cloned()
            .collect();
        for store in &stores {
            store.replay(&mutations);
        }
        Ok(())
    }

    // -- schema persistence ------------------------------------------------

    fn persist_schema(&self) -> Result<()> {
        // DDL and the committed-schema projection can persist concurrently;
        // serialise snapshot read+write so an older snapshot cannot overwrite a
        // newer one and temp files never race.
        let _persist = self
            .schema_persist_lock
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let schema = self.schema.read().expect("schema").clone();
        let json = serde_json::to_vec_pretty(&schema)
            .map_err(|e| CassandraError::Storage(format!("serialize schema: {e}")))?;
        write_atomic(&self.data_dir.join("schema.json"), &json)
    }

    // -- statement execution ----------------------------------------------

    pub async fn execute(
        &self,
        session: &mut EngineSession,
        statement: &Statement,
        params: &[Option<Vec<u8>>],
        options: &SelectOptions,
    ) -> Result<ExecResult> {
        match statement {
            Statement::Use(name) => {
                let schema = self.schema.read().expect("schema");
                if !schema.keyspace_exists(name) {
                    return Err(CassandraError::Schema(
                        crate::schema::SchemaError::KeyspaceNotFound(name.clone()),
                    ));
                }
                drop(schema);
                session.keyspace = name.to_ascii_lowercase();
                Ok(ExecResult::SetKeyspace(session.keyspace.clone()))
            }
            Statement::Select(select) => {
                let resolved = self.resolve_select(session, select)?;
                {
                    let schema = self.schema.read().expect("schema");
                    if let Some(rows) = crate::system::query(self, &schema, session, &resolved)? {
                        return Ok(ExecResult::Rows(rows));
                    }
                }
                self.commit_warm_partition_read(session, &resolved).await?;
                let schema = self.schema.read().expect("schema");
                let executor = Executor::new(
                    &schema,
                    self,
                    session.keyspace.clone(),
                    Params::new(params),
                )
                .with_consistency(session.consistency);
                executor.select(&resolved, options)
            }
            Statement::Grant(_)
            | Statement::Revoke(_)
            | Statement::CreateRole(_)
            | Statement::AlterRole(_)
            | Statement::DropRole { .. }
            | Statement::ListRoles(_)
            | Statement::ListPermissions(_) => {
                let _gate = self.schema_change_gate.lock().await;
                self.auth.execute(&self.data_dir, statement, session)
            }
            other if other.is_schema_change() => {
                let _gate = self.schema_change_gate.lock().await;
                self.run_ddl(&session.keyspace, other).await
            }
            other if other.is_mutation() => self.run_write(session, other, params).await,
            other => Err(CassandraError::Unsupported(format!(
                "statement is not executable: {other:?}"
            ))),
        }
    }

    /// Rewrite a `SELECT` that targets a materialized view onto its base table.
    fn resolve_select(
        &self,
        session: &EngineSession,
        select: &crate::ast::SelectStatement,
    ) -> Result<crate::ast::SelectStatement> {
        let schema = self.schema.read().expect("schema");
        let keyspace = select
            .table
            .keyspace
            .clone()
            .unwrap_or_else(|| session.keyspace.clone());
        if schema
            .table(&keyspace, &select.table.name)
            .is_some()
        {
            return Ok(select.clone());
        }
        let Some(keyspace_entry) = schema.keyspace(&keyspace) else {
            return Ok(select.clone());
        };
        let name = select.table.name.to_ascii_lowercase();
        for table in keyspace_entry.tables.values() {
            if let Some(view) = table.views.get(&name) {
                let relations = crate::parser::parse_where(&view.where_clause).map_err(|e| {
                    CassandraError::Invalid(format!(
                        "materialized view {} has an unparsable filter: {e}",
                        view.name
                    ))
                })?;
                let mut rewritten = select.clone();
                rewritten.table = TableRef::new(Some(table.keyspace.clone()), table.name.clone());
                if matches!(select.items.as_slice(), [SelectItem::All]) {
                    rewritten.items = view
                        .columns
                        .iter()
                        .map(|c| SelectItem::Column(c.clone()))
                        .collect();
                }
                let mut where_clause = relations;
                where_clause.extend(select.where_clause.clone());
                rewritten.where_clause = where_clause;
                return Ok(rewritten);
            }
        }
        Ok(select.clone())
    }

    async fn commit_warm_partition_read(
        &self,
        session: &EngineSession,
        select: &crate::ast::SelectStatement,
    ) -> Result<()> {
        if !self.commit_enabled() {
            return Ok(());
        }
        if matches!(session.consistency, Consistency::One | Consistency::LocalOne) {
            return Ok(());
        }
        let warm = {
            let schema = self.schema.read().expect("schema");
            let keyspace = select
                .table
                .keyspace
                .as_deref()
                .unwrap_or(&session.keyspace);
            let table = schema.table(keyspace, &select.table.name).ok_or_else(|| {
                CassandraError::Schema(crate::schema::SchemaError::TableNotFound(
                    keyspace.to_string(),
                    select.table.name.clone(),
                ))
            })?;
            let executor =
                Executor::new(&schema, self, session.keyspace.clone(), Params::default());
            let keys = executor.key_restrictions(table, &select.where_clause)?;
            if table.partition_key.iter().any(|name| !keys.eq.contains_key(name)) {
                return Ok(());
            }
            let pk_values: std::collections::BTreeMap<String, CqlValue> = table
                .partition_key
                .iter()
                .filter_map(|name| keys.eq.get(name).map(|value| (name.clone(), value.clone())))
                .collect();
            (
                table.keyspace.clone(),
                table.name.clone(),
                crate::keys::encode_partition_key(table, &pk_values),
            )
        };
        let Some(commit) = self.commit.read().expect("commit").clone() else {
            return Ok(());
        };
        let container = self.container_for(&warm.0, &warm.1);
        let request = ReadRequest {
            namespace: warm.0.clone(),
            container,
            key: warm.2,
            level: Some(session.consistency.to_quorum_level()),
        };
        let result = commit.read_point(request).await.map_err(map_commit_error)?;
        if let Some(bytes) = result.value {
            if let Ok(mutation) = Mutation::decode(&bytes) {
                let store = self.store(&warm.0, &warm.1)?;
                store.apply_local(&mutation);
            }
        }
        Ok(())
    }

    async fn run_ddl(&self, default_keyspace: &str, statement: &Statement) -> Result<ExecResult> {
        let mut draft = self.schema.read().expect("schema").clone();
        let outcome = exec::apply_ddl(&mut draft, statement, default_keyspace)?;
        if self.commit_enabled() {
            let commit = self.commit.read().expect("commit").clone();
            if let Some(commit) = commit {
                for (keyspace, table_name) in &outcome.dropped_tables {
                    if Self::is_system_keyspace(keyspace) {
                        continue;
                    }
                    let committed_name = self.container_for(keyspace, table_name);
                    commit
                        .drop_container(keyspace, &committed_name)
                        .await
                        .map_err(|error| CassandraError::Storage(error.to_string()))?;
                }
                for (keyspace, table_name) in &outcome.created_tables {
                    if Self::is_system_keyspace(keyspace) {
                        continue;
                    }
                    let table = draft
                        .table(keyspace, table_name)
                        .cloned()
                        .ok_or_else(|| {
                            CassandraError::Storage(format!(
                                "ddl_created_missing_table:{keyspace}.{table_name}"
                            ))
                        })?;
                    let record = crate::committed_schema::container_record_for_table(
                        &self.product_namespace,
                        keyspace,
                        table_name,
                        &table,
                    );
                    commit
                        .create_container(record)
                        .await
                        .map_err(|error| CassandraError::Storage(error.to_string()))?;
                }
            }
        }
        *self.schema.write().expect("schema") = draft;
        if outcome.schema_changed {
            self.persist_schema()?;
        }
        let store_config = StoreConfig {
            memtable_flush_bytes: self.config.memtable_flush_bytes,
            bloom_fp_chance: 0.01,
            sync: self.config.sync,
            max_sstables_before_compaction: 4,
        };
        for (keyspace, table) in &outcome.created_tables {
            let id = {
                let schema = self.schema.read().expect("schema");
                schema
                    .table(keyspace, table)
                    .map(|t| t.id)
                    .unwrap_or_else(Uuid::new_v4)
            };
            if !self
                .stores
                .read()
                .expect("stores")
                .contains_key(&Self::store_key(keyspace, table))
            {
                self.open_store(keyspace, table, id, &store_config).await?;
            }
        }
        for (keyspace, table) in &outcome.dropped_tables {
            let removed = self
                .stores
                .write()
                .expect("stores")
                .remove(&Self::store_key(keyspace, table));
            if let Some(store) = removed {
                let dir = store.data_dir().to_path_buf();
                let _ = std::fs::remove_dir_all(dir);
            }
        }
        for (keyspace, table) in &outcome.truncated {
            if let Some(store) = self.store(keyspace, table).ok() {
                store.truncate()?;
            }
        }
        Ok(outcome.result.unwrap_or(ExecResult::Void))
    }

    async fn run_write(
        &self,
        session: &mut EngineSession,
        statement: &Statement,
        params: &[Option<Vec<u8>>],
    ) -> Result<ExecResult> {
        crate::idempotency::refuse_token_on_lwt(statement, session.write_idempotency)
            .map_err(CassandraError::Invalid)?;
        let outcome = {
            let schema = self.schema.read().expect("schema");
            let executor = Executor::new(&schema, self, session.keyspace.clone(), Params::new(params))
                .with_consistency(session.consistency);
            executor.prepare_write(statement)?
        };
        match self.apply_write(session, &outcome).await {
            Ok(None) => Ok(outcome.result),
            Ok(Some(result)) => Ok(result),
            Err(error) => Err(error),
        }
    }

    /// Durably apply a prepared write. User rows use the neutral commit path
    /// when wired; in-process fan-out is not a correctness mechanism (030).
    async fn apply_write(
        &self,
        session: &EngineSession,
        outcome: &WriteOutcome,
    ) -> Result<Option<ExecResult>> {
        if outcome.mutations.is_empty() {
            return Ok(None);
        }
        let level = Some(session.consistency.to_quorum_level());
        let mut groups: BTreeMap<String, Vec<Mutation>> = BTreeMap::new();
        for mutation in &outcome.mutations {
            groups
                .entry(Self::store_key(&mutation.keyspace, &mutation.table))
                .or_default()
                .push(mutation.clone());
        }
        for (key, mutations) in groups {
            let store = self
                .stores
                .read()
                .expect("stores")
                .get(&key)
                .cloned()
                .ok_or_else(|| {
                    CassandraError::Storage(format!("no table store for {key}"))
                })?;
            let mut expected = outcome.expected.clone();
            if expected.is_none() {
                if let Some(compare) = outcome.lwt_compare {
                    expected = self
                        .lwt_expected(
                            &mutations[0].keyspace,
                            &mutations[0].table,
                            &mutations[0].partition,
                            compare,
                        )
                        .await?;
                    if matches!(compare, LwtCompare::ExactFromRead) && expected.is_none() {
                        let schema = self.schema.read().expect("schema");
                        let table = schema
                            .table(&mutations[0].keyspace, &mutations[0].table)
                            .ok_or_else(|| {
                                CassandraError::Schema(crate::schema::SchemaError::TableNotFound(
                                    mutations[0].keyspace.clone(),
                                    mutations[0].table.clone(),
                                ))
                            })?;
                        return Ok(Some(crate::exec::write::lwt_applied_result(
                            table, false, None,
                        )));
                    }
                }
            }
            let durable = self.row_durability(
                &mutations[0].keyspace,
                &mutations[0].table,
                level,
                expected,
                session.write_idempotency,
            );
            let committed_path = matches!(&durable, RowDurability::Commit { .. });
            let committed = match store.write_all(&mutations, durable).await {
                Ok(ack) => ack,
                Err(CassandraError::ConditionalFailed(_)) => {
                    let schema = self.schema.read().expect("schema");
                    let table = schema
                        .table(&mutations[0].keyspace, &mutations[0].table)
                        .ok_or_else(|| {
                            CassandraError::Schema(crate::schema::SchemaError::TableNotFound(
                                mutations[0].keyspace.clone(),
                                mutations[0].table.clone(),
                            ))
                        })?;
                    if outcome.expected.is_some() || outcome.lwt_compare.is_some() {
                        return Ok(Some(crate::exec::write::lwt_applied_result(
                            table, false, None,
                        )));
                    }
                    return Err(CassandraError::ConditionalFailed(
                        "expected_version_mismatch".into(),
                    ));
                }
                Err(error) => return Err(error),
            };
            store.maybe_flush()?;
            if !self.commit_enabled() {
                for mutation in &mutations {
                    let token = self.mutation_token(mutation);
                    let replicas = match token {
                        Some(token) => self.replicas(&mutation.keyspace, token),
                        None => Vec::new(),
                    };
                    for replica in replicas {
                        if replica.host_id == self.config.node.host_id.to_string() {
                            continue;
                        }
                        if let Some(peer) = self.peer_by_host(&replica.host_id) {
                            if let Some(peer_store) =
                                peer.store(&mutation.keyspace, &mutation.table).ok()
                            {
                                let _ = peer_store
                                    .write_all(
                                        std::slice::from_ref(mutation),
                                        RowDurability::PrivateWal,
                                    )
                                    .await;
                                let _ = peer_store.maybe_flush();
                            }
                        } else {
                            let _ = self.hints.record(&replica.host_id, mutation.clone());
                        }
                    }
                }
                self.check_consistency(session, &key, &mutations).await?;
            }
            if committed_path
                && self.commit_enabled()
                && (outcome.expected.is_some() || outcome.lwt_compare.is_some())
            {
                let schema = self.schema.read().expect("schema");
                let table = schema
                    .table(&mutations[0].keyspace, &mutations[0].table)
                    .ok_or_else(|| {
                        CassandraError::Schema(crate::schema::SchemaError::TableNotFound(
                            mutations[0].keyspace.clone(),
                            mutations[0].table.clone(),
                        ))
                    })?;
                return Ok(Some(crate::exec::write::lwt_applied_result(
                    table,
                    true,
                    committed.as_ref(),
                )));
            }
        }
        Ok(None)
    }

    async fn check_consistency(
        &self,
        session: &EngineSession,
        key: &str,
        mutations: &[Mutation],
    ) -> Result<()> {
        let Some(mutation) = mutations.first() else {
            return Ok(());
        };
        let Some(token) = self.mutation_token(mutation) else {
            return Ok(());
        };
        let replicas = self.replicas(&mutation.keyspace, token);
        let replication_factor = replicas.len().max(1);
        let required = session.consistency.required(replication_factor);
        let mut acknowledged = 1usize; // the coordinator
        for replica in &replicas {
            if replica.host_id == self.config.node.host_id.to_string() {
                continue;
            }
            if self.peer_by_host(&replica.host_id).is_some() {
                acknowledged += 1;
            }
        }
        if acknowledged < required {
            return Err(CassandraError::Unavailable {
                consistency: session.consistency.as_str().into(),
                required: required as u32,
                alive: acknowledged as u32,
            });
        }
        let _ = key;
        Ok(())
    }

    /// Token of a mutation's partition, derived from its partition-key cells.
    fn mutation_token(&self, mutation: &Mutation) -> Option<i64> {
        let schema = self.schema.read().expect("schema");
        let table = schema.table(&mutation.keyspace, &mutation.table)?;
        let mut partition = Partition::default();
        for op in &mutation.ops {
            if op.is_static {
                partition
                    .static_cells
                    .insert((op.key.column.clone(), Vec::new()), op.cell.clone());
            }
        }
        let _: &CellKey = &CellKey::default();
        keys_token(table, &partition)
    }

    /// Replica set for a token under the keyspace replication strategy.
    pub fn replicas(&self, keyspace: &str, token: i64) -> Vec<RingNode> {
        let schema = self.schema.read().expect("schema");
        let strategy = schema
            .keyspace(keyspace)
            .map(|ks| ks.replication.clone())
            .unwrap_or(crate::schema::ReplicationStrategy::Simple {
                replication_factor: 1,
            });
        let ring = self.ring.read().expect("ring");
        ring.replicas(token, &strategy)
            .into_iter()
            .cloned()
            .collect()
    }

    fn peer_by_host(&self, host_id: &str) -> Option<Arc<CassandraEngine>> {
        self.peer_engines()
            .into_iter()
            .find(|p| p.config.node.host_id.to_string() == host_id)
    }

    // -- prepared statements ----------------------------------------------

    pub fn prepare(&self, keyspace: &str, query: &str) -> Result<Arc<Prepared>> {
        let statement = crate::parser::parse(query)
            .map_err(|e| CassandraError::Syntax(e.to_string()))?;
        let schema = self.schema.read().expect("schema");
        let bind_columns = bind_columns(&schema, keyspace, &statement);
        let result_columns = match &statement {
            Statement::Select(select) => {
                let executor =
                    Executor::new(&schema, self, keyspace.to_string(), Params::default());
                executor
                    .select_columns(select)
                    .unwrap_or_default()
            }
            _ => Vec::new(),
        };
        drop(schema);
        let mut hasher = Sha256::new();
        hasher.update(query.as_bytes());
        let digest = hasher.finalize();
        let id = digest[..16].to_vec();
        let prepared = Arc::new(Prepared {
            id: id.clone(),
            query: query.to_string(),
            keyspace: keyspace.to_string(),
            statement,
            bind_columns,
            result_columns,
        });
        self.prepared
            .write()
            .expect("prepared")
            .insert(id, Arc::clone(&prepared));
        Ok(prepared)
    }

    pub fn prepared(&self, id: &[u8]) -> Option<Arc<Prepared>> {
        self.prepared.read().expect("prepared").get(id).cloned()
    }

    pub fn prepared_count(&self) -> usize {
        self.prepared.read().expect("prepared").len()
    }

    // -- operations used by the admin API ---------------------------------

    pub fn table_stats(&self, keyspace: &str, table: &str) -> Option<crate::store::TableStats> {
        self.store(keyspace, table).ok().map(|s| s.stats())
    }

    pub fn flush_table(&self, keyspace: &str, table: &str) -> Result<Option<PathBuf>> {
        self.store(keyspace, table)?.flush()
    }

    pub fn compact_table(&self, keyspace: &str, table: &str) -> Result<Option<PathBuf>> {
        self.store(keyspace, table)?.compact()
    }

    pub fn snapshot_table(&self, keyspace: &str, table: &str, dir: &Path) -> Result<usize> {
        self.store(keyspace, table)?.snapshot(dir)
    }

    pub fn truncate_table(&self, keyspace: &str, table: &str) -> Result<()> {
        self.store(keyspace, table)?.truncate()
    }

    pub fn uptime_ms(&self) -> i64 {
        now_ms() - self.started_at_ms
    }

    /// Rebuild in-memory rings after topology changes.
    pub fn rebuild_ring(&self) {
        let mut nodes = vec![self.config.node.ring_node()];
        nodes.extend(self.config.peers.iter().map(PeerInfo::ring_node));
        for peer in self.peer_engines() {
            nodes.push(peer.config.node.ring_node());
            nodes.extend(peer.config.peers.iter().map(PeerInfo::ring_node));
        }
        *self.ring.write().expect("ring") = TokenRing::build(nodes);
    }
}

fn keys_token(table: &Table, partition: &Partition) -> Option<i64> {
    crate::keys::cassandra_token_from_partition(table, partition)
}

impl CassandraEngine {
    pub fn read_repair_count(&self) -> u64 {
        self.read_repairs.load(Ordering::Relaxed)
    }

    /// Compare one partition with a replica and push the local copy when the
    /// replica is stale. Returns whether a repair was written.
    pub async fn repair_partition_on(
        &self,
        peer: &CassandraEngine,
        keyspace: &str,
        table: &str,
        key: &[u8],
        local: &Partition,
    ) -> Result<bool> {
        let peer_store = peer.store(keyspace, table)?;
        let now = now_ms();
        let peer_partition = peer_store.read_partition(key, now, false)?;
        let local_digest = crate::cluster::partition_digest(local);
        let stale = match &peer_partition {
            None => !local.cells.is_empty() || local.partition_tombstone.is_some(),
            Some(partition) => crate::cluster::partition_digest(partition) != local_digest,
        };
        if !stale {
            return Ok(false);
        }
        let mutation = crate::cluster::partition_mutation(
            keyspace,
            table,
            key,
            local,
            self.timestamp(),
        );
        peer_store
            .write_all(
                std::slice::from_ref(&mutation),
                RowDurability::PrivateWal,
            )
            .await?;
        peer_store.maybe_flush()?;
        self.read_repairs.fetch_add(1, Ordering::Relaxed);
        Ok(true)
    }
}

impl TableAccess for CassandraEngine {
    fn commit_lwt_enabled(&self) -> bool {
        self.commit_enabled()
    }

    fn read_partition(
        &self,
        store: &Arc<TableStore>,
        key: &[u8],
        now: i64,
        include_tombstones: bool,
    ) -> Result<Option<Partition>> {
        let mut found = false;
        let mut merged = match store.read_partition_merged(key)? {
            Some(partition) => {
                found = true;
                partition
            }
            None => Partition::default(),
        };
        if self.commit_enabled() {
            if let Some(catalog) = self.catalog.read().expect("catalog").clone() {
                let container = self.container_for(&store.keyspace, &store.table);
                let container_id = container_id_for(&store.keyspace, &container);
                let catalog_key = String::from_utf8_lossy(key).into_owned();
                let catalog = catalog
                    .read()
                    .map_err(|_| CassandraError::Storage("catalog poisoned".into()))?;
                if let Some(bytes) = catalog
                    .get(container_id, &catalog_key)
                    .map_err(|_| CassandraError::Storage("catalog read failed".into()))?
                {
                    let local_ts = Self::partition_write_ts(&merged);
                    let need_overlay = !found
                        || Mutation::peek_timestamp(bytes).map_or(true, |catalog_ts| {
                            catalog_ts > local_ts
                        });
                    if need_overlay {
                        let mutation = Mutation::decode(bytes)?;
                        if mutation.keyspace.eq_ignore_ascii_case(&store.keyspace)
                            && mutation.table.eq_ignore_ascii_case(&store.table)
                            && mutation.partition == *key
                        {
                            mutation.apply_to_partition(&mut merged);
                            found = true;
                        }
                    }
                }
            }
        }
        if !found {
            return Ok(None);
        }
        let visible = merged.visible(now, include_tombstones);
        if visible.cells.is_empty()
            && visible.static_cells.is_empty()
            && visible.partition_tombstone.is_none()
            && !include_tombstones
        {
            return Ok(None);
        }
        Ok(Some(visible))
    }

    fn on_partition_read(
        &self,
        keyspace: &str,
        table_name: &str,
        key: &[u8],
        partition: &Partition,
        consistency: Consistency,
    ) -> Result<()> {
        if self.commit_enabled() {
            // Strong reads are satisfied through `read_point` before select.
            return Ok(());
        }
        let token = {
            let schema = self.schema.read().expect("schema");
            let Some(table) = schema.table(keyspace, table_name) else {
                return Ok(());
            };
            crate::keys::cassandra_token_from_partition(table, partition)
        };
        let Some(token) = token else {
            return Ok(());
        };
        let replicas = self.replicas(keyspace, token);
        let required = consistency.required(replicas.len().max(1));
        let mut alive = 1usize; // the coordinator's own copy
        for replica in &replicas {
            if replica.host_id == self.config.node.host_id.to_string() {
                continue;
            }
            if self.peer_by_host(&replica.host_id).is_some() {
                alive += 1;
            }
        }
        if alive < required {
            return Err(CassandraError::Unavailable {
                consistency: consistency.as_str().into(),
                required: required as u32,
                alive: alive as u32,
            });
        }
        let peers: Vec<Arc<CassandraEngine>> = replicas
            .iter()
            .filter(|replica| replica.host_id != self.config.node.host_id.to_string())
            .filter_map(|replica| self.peer_by_host(&replica.host_id))
            .collect();
        if peers.is_empty() || tokio::runtime::Handle::try_current().is_err() {
            return Ok(());
        }
        let Some(engine) = self.self_ref.get().and_then(Weak::upgrade) else {
            return Ok(());
        };
        let keyspace = keyspace.to_string();
        let table_name = table_name.to_string();
        let key = key.to_vec();
        let local = partition.clone();
        tokio::spawn(async move {
            for peer in peers {
                if let Err(error) = engine
                    .repair_partition_on(&peer, &keyspace, &table_name, &key, &local)
                    .await
                {
                    tracing::debug!(
                        keyspace = %keyspace,
                        table = %table_name,
                        error = %error,
                        "read repair failed"
                    );
                }
            }
        });
        Ok(())
    }

    fn store(&self, keyspace: &str, table: &str) -> Result<Arc<TableStore>> {
        self.stores
            .read()
            .expect("stores")
            .get(&CassandraEngine::store_key(keyspace, table))
            .cloned()
            .ok_or_else(|| {
                CassandraError::Storage(format!(
                    "no table store for {keyspace}.{table} (table does not exist)"
                ))
            })
    }

    fn timestamp(&self) -> i64 {
        let wall = now_ms().saturating_mul(1000);
        loop {
            let last = self.last_timestamp.load(Ordering::SeqCst);
            let next = wall.max(last.saturating_add(1));
            if self
                .last_timestamp
                .compare_exchange(last, next, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
            {
                return next;
            }
        }
    }

    fn now_ms(&self) -> i64 {
        now_ms()
    }
}

fn load_schema(root: &Path, cluster_name: &str) -> Result<Schema> {
    let path = root.join("schema.json");
    if !path.exists() {
        return Ok(Schema::new(cluster_name).with_system_keyspaces());
    }
    let bytes = std::fs::read(&path)
        .map_err(|e| CassandraError::Storage(format!("read {}: {e}", path.display())))?;
    let mut schema: Schema = serde_json::from_slice(&bytes)
        .map_err(|e| CassandraError::Storage(format!("parse {}: {e}", path.display())))?;
    if schema.cluster_name.is_empty() {
        schema.cluster_name = cluster_name.to_string();
    }
    // Always guarantee the system keyspaces exist after an upgrade.
    schema = schema.with_system_keyspaces();
    Ok(schema)
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    static ATOMIC_WRITE_SEQ: AtomicU64 = AtomicU64::new(0);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| {
            CassandraError::Storage(format!("create {}: {e}", parent.display()))
        })?;
    }
    // Unique per call: concurrent persist_schema callers (DDL vs committed
    // schema projection) must never share one temp path and race the rename.
    let tmp = path.with_extension(format!(
        "tmp-{}-{}",
        std::process::id(),
        ATOMIC_WRITE_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    {
        use std::io::Write as _;
        let mut file = std::fs::File::create(&tmp)
            .map_err(|e| CassandraError::Storage(format!("create {}: {e}", tmp.display())))?;
        file.write_all(bytes)
            .map_err(|e| CassandraError::Storage(format!("write {}: {e}", tmp.display())))?;
        file.sync_all()
            .map_err(|e| CassandraError::Storage(format!("sync {}: {e}", tmp.display())))?;
    }
    std::fs::rename(&tmp, path)
        .map_err(|e| CassandraError::Storage(format!("rename {}: {e}", path.display())))?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Bind metadata
// ---------------------------------------------------------------------------

/// Types of every bind marker, in marker order.
fn bind_columns(schema: &Schema, keyspace: &str, statement: &Statement) -> Vec<ColumnSpec> {
    let mut slots: Vec<Option<ColumnSpec>> = Vec::new();
    match statement {
        Statement::Select(select) => {
            if let Some(table) = resolve(schema, keyspace, &select.table) {
                for relation in &select.where_clause {
                    marker_into(
                        schema,
                        table,
                        &relation.column,
                        &relation.value,
                        &mut slots,
                    );
                    for value in &relation.values {
                        marker_into(schema, table, &relation.column, value, &mut slots);
                    }
                }
                marker_into_type(&select.limit, &CqlType::Int, table, "limit", &mut slots);
            }
        }
        Statement::Insert(insert) => {
            if let Some(table) = resolve(schema, keyspace, &insert.table) {
                for (name, value) in insert.columns.iter().zip(&insert.values) {
                    marker_into(schema, table, name, value, &mut slots);
                }
                marker_into_type(&insert.ttl, &CqlType::Int, table, "ttl", &mut slots);
                marker_into_type(
                    &insert.timestamp,
                    &CqlType::Bigint,
                    table,
                    "timestamp",
                    &mut slots,
                );
            }
        }
        Statement::Update(update) => {
            if let Some(table) = resolve(schema, keyspace, &update.table) {
                for assignment in &update.assignments {
                    let (column, value) = match assignment {
                        crate::ast::Assignment::Set {
                            column, value, ..
                        } => (column, value),
                        crate::ast::Assignment::Add { column, value }
                        | crate::ast::Assignment::Sub { column, value }
                        | crate::ast::Assignment::ListAppend { column, value }
                        | crate::ast::Assignment::ListPrepend { column, value }
                        | crate::ast::Assignment::ListRemove { column, value } => (column, value),
                    };
                    marker_into(schema, table, column, value, &mut slots);
                }
                for relation in update.where_clause.iter().chain(&update.conditions) {
                    marker_into(
                        schema,
                        table,
                        &relation.column,
                        &relation.value,
                        &mut slots,
                    );
                }
                marker_into_type(&update.ttl, &CqlType::Int, table, "ttl", &mut slots);
                marker_into_type(
                    &update.timestamp,
                    &CqlType::Bigint,
                    table,
                    "timestamp",
                    &mut slots,
                );
            }
        }
        Statement::Delete(delete) => {
            if let Some(table) = resolve(schema, keyspace, &delete.table) {
                for relation in delete.where_clause.iter().chain(&delete.conditions) {
                    marker_into(
                        schema,
                        table,
                        &relation.column,
                        &relation.value,
                        &mut slots,
                    );
                }
                marker_into_type(
                    &delete.timestamp,
                    &CqlType::Bigint,
                    table,
                    "timestamp",
                    &mut slots,
                );
            }
        }
        Statement::Batch(batch) => {
            let mut offset = 0usize;
            for statement in &batch.statements {
                let inner = match statement {
                    crate::ast::BatchStatement::Insert(s) => Statement::Insert(s.clone()),
                    crate::ast::BatchStatement::Update(s) => Statement::Update(s.clone()),
                    crate::ast::BatchStatement::Delete(s) => Statement::Delete(s.clone()),
                };
                let columns = bind_columns(schema, keyspace, &inner);
                for column in columns {
                    slots.resize(offset, None);
                    slots.push(Some(column));
                }
                offset = slots.len();
            }
        }
        _ => {}
    }
    slots
        .into_iter()
        .enumerate()
        .map(|(index, slot)| {
            slot.unwrap_or_else(|| ColumnSpec::new(keyspace, "", &format!("[bind {index}]"), CqlType::Blob))
        })
        .collect()
}

fn resolve<'a>(schema: &'a Schema, keyspace: &str, table: &TableRef) -> Option<&'a Table> {
    schema.table(
        table.keyspace.as_deref().unwrap_or(keyspace),
        &table.name,
    )
}

fn marker_into(
    schema: &Schema,
    table: &Table,
    column: &str,
    expr: &Expr,
    slots: &mut Vec<Option<ColumnSpec>>,
) {
    let ty = table.column_type(column).cloned();
    if let Some(ty) = ty {
        marker_into_type(&Some(expr.clone()), &ty, table, column, slots);
    } else {
        let _ = schema;
    }
}

fn marker_into_type(
    expr: &Option<Expr>,
    ty: &CqlType,
    table: &Table,
    column: &str,
    slots: &mut Vec<Option<ColumnSpec>>,
) {
    let Some(expr) = expr else {
        return;
    };
    let mut positions = Vec::new();
    crate::ast::bind_markers(expr, &mut positions);
    if positions.is_empty() {
        return;
    }
    for (position, _) in positions {
        slots.resize(position + 1, None);
        if slots[position].is_none() {
            slots[position] = Some(ColumnSpec::new(
                &table.keyspace,
                &table.name,
                column,
                ty.clone(),
            ));
        }
    }
}

/// Convenience for callers that only need the encoded row set.
pub fn rows_of(result: &ExecResult) -> Option<&RowSet> {
    match result {
        ExecResult::Rows(rows) => Some(rows),
        _ => None,
    }
}

/// Helper used by the admin API: describe a keyspace as schema changes.
pub fn keyspace_change(keyspace: &str, change: crate::exec::ChangeType) -> SchemaChange {
    SchemaChange {
        change,
        target: crate::exec::SchemaTarget::Keyspace,
        keyspace: keyspace.to_string(),
        object: String::new(),
    }
}

/// Serialise values for the admin API / system tables.
pub fn encode_value(ty: &CqlType, value: &CqlValue) -> Result<Vec<u8>> {
    value
        .encode(ty)
        .map_err(|e| CassandraError::Invalid(format!("cannot encode value: {e}")))
}

#[allow(dead_code)]
fn unused(_: WalMetrics, _: ColumnKind) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn concurrent_atomic_writes_do_not_race_the_temp_path() {
        let root = tempfile::tempdir().expect("temp");
        let path = root.path().join("schema.json");
        let handles: Vec<_> = (0..8u8)
            .map(|i| {
                let path = path.clone();
                std::thread::spawn(move || {
                    write_atomic(&path, &[b'a' + i; 64]).expect("atomic write");
                })
            })
            .collect();
        for handle in handles {
            handle.join().expect("join");
        }
        let bytes = std::fs::read(&path).expect("read final");
        assert_eq!(bytes.len(), 64);
        assert!(bytes.iter().all(|b| *b == bytes[0]));
    }

    #[test]
    fn consistency_requirements_match_cassandra() {
        assert_eq!(Consistency::One.required(3), 1);
        assert_eq!(Consistency::Quorum.required(3), 2);
        assert_eq!(Consistency::All.required(3), 3);
        assert_eq!(Consistency::Quorum.required(1), 1);
        assert_eq!(Consistency::parse("LOCAL_QUORUM"), Some(Consistency::LocalQuorum));
        assert_eq!(Consistency::parse("bogus"), None);
    }
}
