//! Columnar engine seams (`025`): the per-table write budget and the
//! `ColumnarEngine` that owns the one catalog, WAL, memtables, manifests and
//! merge registry.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use parking_lot::{Mutex, RwLock};
use tokio::sync::Mutex as AsyncMutex;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use spacestorage_query::admission::{AdmissionController, AdmissionLimits};
use spacestorage_query::capability::{
    ColumnarCapability, ColumnarCatalog, ColumnarExec, ColumnarOp, ColumnarOps, ColumnarResult,
};
use spacestorage_query::columnar_ir::{ColumnarPrune, ColumnarTableInfo, SystemTable, TableSource};
use spacestorage_query::distributed::{
    ReplicaPartUpdate, ReplicatedPart, ReplicationDeclaration, TopologySource,
};
use spacestorage_query::relational::{LiteralValue, RelationalNode, RelationalPlan};
use spacestorage_query::{CancelToken, ExecError};
use spacestorage_storage::blocking::SeamLog;
use spacestorage_storage::metrics::WalMetrics;
use spacestorage_storage::wal::{DriveWal, SyncMode, WalRecordType};
use spacestorage_types::ValueDomain;

use crate::catalog::DescriptorCatalog;
use crate::distributed::ClusterFabric;
use crate::error::ColumnarError;
use crate::logs::{self, PartLogRow, QueryLogRow, SystemLogs};
use crate::manifest::{
    ManifestFile, ManifestPart, ManifestStore, PublicationObserver,
};
use crate::memtable::{MemBlock, MemTable, MemTableConfig, TableWriteGuard};
use crate::merge::MergePolicy;
use crate::merge::{run_scheduler, SchedulerConfig, SchedulerStats};
use crate::mutation::MutationState;
use crate::observability::ColumnarMetrics;
use crate::part::writer::{
    write_part_with, write_part_with_specs, PartWriteRequest, PartWriterConfig,
};
use crate::part_transfer::PartIdentity;
use crate::plain::{decode_column, decode_column_data, encode_column, encode_column_data, BlockColumn};
use crate::recovery::boot_table;
use crate::replication::ReplicationStore;
use crate::system::{self, MergeView, QueueView, ReplicaView, SystemInput, TableView};
use crate::wal::{
    Ccp1Body, Ccp1Record, CreateTable, DropTable, MutationCommand, MutationPart,
};

/// Per-table budget admission. Each table owns a [`MemTable`] with its own
/// byte/block limits, so one hot table cannot spend another table's budget.
#[derive(Debug, Clone)]
pub struct EngineBudget {
    config: MemTableConfig,
    tables: Arc<Mutex<BTreeMap<Uuid, Arc<MemTable>>>>,
}

impl EngineBudget {
    pub fn new(config: MemTableConfig) -> Self {
        Self {
            config,
            tables: Arc::new(Mutex::new(BTreeMap::new())),
        }
    }

    pub fn memtable(&self, table_id: Uuid) -> Arc<MemTable> {
        let mut tables = self.tables.lock();
        tables
            .entry(table_id)
            .or_insert_with(|| Arc::new(MemTable::new(table_id, self.config)))
            .clone()
    }

    /// Admit a block into its table's own budget. The refusal happens before a
    /// WAL append, so `241` means nothing became durable.
    pub fn admit(&self, table_id: Uuid, block: MemBlock) -> Result<(), ColumnarError> {
        self.memtable(table_id).insert(block)
    }

    pub fn table_count(&self) -> usize {
        self.tables.lock().len()
    }
}

/// Engine knobs. The defaults are the W1 contract defaults.
#[derive(Debug, Clone)]
pub struct ColumnarEngineConfig {
    pub memtable: MemTableConfig,
    pub admission: AdmissionLimits,
    pub index_granularity: u32,
    pub max_format_buffer_bytes: usize,
    pub orphan_grace: Duration,
    pub merge: MergePolicy,
    pub sort_max_bytes: u64,
    /// `T147`: build-side budget for a join. Crossing it refuses `241`.
    pub join_max_bytes: u64,
    /// `T237`: the declared budget for one buffered `SELECT` result. Crossing it
    /// refuses `241` before the buffer grows without bound.
    pub read_result_max_bytes: u64,
    pub wal_group_wait: Duration,
    /// `025` W7 `T219` (`FR-CH-089`): the cipher every table that declares
    /// `SETTINGS encrypted = 1` writes and reads with. `None` means this node
    /// cannot host an encrypted table and refuses the `CREATE` by name instead
    /// of writing cleartext.
    pub cipher: Option<crate::part::crypto::SharedPartCipher>,
    /// `025` W7 `T219` (`FR-CH-258`): the logins authorized to run the
    /// operational hooks (drain, cancel all, pause merges/replication). Empty
    /// means nobody is authorized and every hook is refused `497`.
    pub operators: BTreeSet<String>,
}

impl Default for ColumnarEngineConfig {
    fn default() -> Self {
        Self {
            memtable: MemTableConfig::default(),
            admission: AdmissionLimits::default(),
            index_granularity: spacestorage_query::clickhouse_settings::DEFAULT_INDEX_GRANULARITY,
            max_format_buffer_bytes: crate::format::DEFAULT_MAX_FORMAT_BUFFER_BYTES,
            orphan_grace: Duration::from_secs(3600),
            merge: MergePolicy::default(),
            sort_max_bytes: 64 * 1024 * 1024,
            join_max_bytes: 64 * 1024 * 1024,
            read_result_max_bytes: 64 * 1024 * 1024,
            wal_group_wait: Duration::from_millis(1),
            cipher: None,
            operators: BTreeSet::new(),
        }
    }
}

/// One live table: its descriptor, durable manifest, memtable and write guard.
///
/// `T158a`: every handle except the descriptor is shared behind `Arc`, so a
/// rename can rebrand a runtime without ever forking the manifest, the
/// memtable, the sequence guard or the in-flight in-memory rows.
#[derive(Debug)]
pub struct TableRuntime {
    pub descriptor: ColumnarTableInfo,
    pub dir: PathBuf,
    pub manifest: Arc<ManifestStore>,
    pub memtable: Arc<MemTable>,
    pub guard: Arc<TableWriteGuard>,
    pub quarantined: Arc<Mutex<Vec<ManifestPart>>>,
    pub(crate) flush_lock: Arc<AsyncMutex<()>>,
    /// Set while a mutation/TTL pass owns this table so the merge policy skips
    /// it instead of rewriting an input out from under the mutation.
    pub(crate) active_mutation: Arc<AtomicBool>,
    /// Parts replaced by TTL but not unlinked yet, so a reader that pinned the
    /// previous generation can finish. Reaped at boot and on the next pass.
    pub(crate) deferred_unlink: Arc<Mutex<Vec<String>>>,
    /// `T157`: live rows for `Memory`/`Set`/`Join`/`Buffer`. Replaced under the
    /// lock; a scan clones the `Arc` and never holds the lock while reading.
    pub(crate) mem: Arc<Mutex<Option<Arc<crate::exec::DataSet>>>>,
    /// `T157`: accounted bytes currently held by [`Self::mem`], against
    /// `ColumnarEngineConfig::memtable.max_memtable_bytes`.
    pub(crate) mem_bytes: Arc<AtomicU64>,
}

impl TableRuntime {
    fn new(
        descriptor: ColumnarTableInfo,
        dir: PathBuf,
        manifest: ManifestFile,
        config: MemTableConfig,
    ) -> Result<Self, ColumnarError> {
        let next_block = manifest.next_block_seq;
        let next_part = manifest.next_part_seq;
        let memtable = Arc::new(MemTable::new(descriptor.table_id, config));
        Ok(Self {
            descriptor,
            dir,
            manifest: Arc::new(ManifestStore::new(manifest)?),
            memtable,
            guard: Arc::new(TableWriteGuard::new(next_block, next_part)),
            quarantined: Arc::new(Mutex::new(Vec::new())),
            flush_lock: Arc::new(AsyncMutex::new(())),
            active_mutation: Arc::new(AtomicBool::new(false)),
            deferred_unlink: Arc::new(Mutex::new(Vec::new())),
            mem: Arc::new(Mutex::new(None)),
            mem_bytes: Arc::new(AtomicU64::new(0)),
        })
    }

    /// `T158a`: the same table under its new catalog identity. Only the
    /// descriptor changes; parts, memtable, sequence guard and live rows stay
    /// the one instance, so an insert that started before a rename is neither
    /// lost nor able to allocate a colliding sequence afterwards.
    fn rebranded(descriptor: ColumnarTableInfo, old: &Self) -> Self {
        Self {
            descriptor,
            dir: old.dir.clone(),
            manifest: Arc::clone(&old.manifest),
            memtable: Arc::clone(&old.memtable),
            guard: Arc::clone(&old.guard),
            quarantined: Arc::clone(&old.quarantined),
            flush_lock: Arc::clone(&old.flush_lock),
            active_mutation: Arc::clone(&old.active_mutation),
            deferred_unlink: Arc::clone(&old.deferred_unlink),
            mem: Arc::clone(&old.mem),
            mem_bytes: Arc::clone(&old.mem_bytes),
        }
    }
}

struct NoopObserver;

impl PublicationObserver for NoopObserver {
    fn part_durable(&self, _part_name: &str) {}
    fn manifest_durable(&self, _generation: u64) {}
    fn swapped(&self, _generation: u64) {}
    fn memtable_dropped(&self, _upto_lsn: u64) {}
}

/// The one columnar engine per node.
pub struct ColumnarEngine {
    root: PathBuf,
    config: ColumnarEngineConfig,
    catalog: Arc<DescriptorCatalog>,
    wal: Arc<DriveWal>,
    admission: AdmissionController,
    tables: Mutex<BTreeMap<Uuid, Arc<TableRuntime>>>,
    metrics: ColumnarMetrics,
    merges: Mutex<BTreeMap<Uuid, MergeView>>,
    merge_started: Mutex<BTreeMap<Uuid, Instant>>,
    seam: SeamLog,
    logs: SystemLogs,
    /// Live mutation progress for `system.mutations` (`T155`).
    pub(crate) mutations: Mutex<BTreeMap<Uuid, MutationState>>,
    /// `T158a`: serializes rename/exchange/partition DDL so a durable record is
    /// never applied to a catalog a concurrent DDL is midway through changing.
    pub(crate) ddl_lock: AsyncMutex<()>,
    /// Live cluster topology for `Distributed` planning (`FR-CH-101/134`). Set
    /// after open, once the node has a control-plane handle. `None` means the
    /// node refuses every cluster by name instead of guessing.
    topology: RwLock<Option<Arc<dyn TopologySource>>>,
    /// The internode fabric used to reach shard endpoints. `None` means a
    /// `Distributed` execution refuses instead of reading locally.
    fabric: RwLock<Option<ClusterFabric>>,
    /// The durable replication queue store (`T185`). One journal per group this
    /// node has queued work for; replayed on open.
    pub(crate) replication: ReplicationStore,
    /// The node's own control-plane identity, needed to bind it to a
    /// `ReplicatedMergeTree` replica and to fence a publish by epoch (`T187`).
    node_id: RwLock<Option<Uuid>>,
    /// The part-transfer fabric the queue pulls through (`T184`). `None` means
    /// a queued pull fails by name rather than reading a local part.
    part_fabric: RwLock<Option<crate::part_transfer::PartTransferFabric>>,
    /// `025` W5: loaded dictionary snapshots keyed by durable table id
    /// (`FR-CH-159`–`164`). Replaced wholesale on a successful refresh.
    pub(crate) dictionaries: RwLock<crate::dictionary::DictionarySnapshot>,
    /// `025` W5: refresh jobs in flight, so a view/dictionary is never refreshed
    /// twice at once (`FR-CH-157`). Keyed by durable id.
    pub(crate) refreshing: Mutex<BTreeSet<Uuid>>,
    /// `025` W7 `T219` (`FR-CH-254/255/258`): the explicit degraded modes and
    /// runbook pause switches the statement path honours.
    pub(crate) modes: crate::operability::OperabilityModes,
    /// `025` W7 `T220` (`FR-CH-247`): bounded audit trail for DDL, grants,
    /// refusals and dictionary access.
    pub(crate) audit: crate::operability::AuditLog,
}

/// One part whose per-column bytes `system.parts_columns` must measure. The
/// descriptor is collected on the async side; the part file is opened on the
/// blocking pool.
struct PartColumnsTask {
    database: String,
    table: String,
    part_name: String,
    partition_id: String,
    rows: u64,
    active: bool,
    path: PathBuf,
    columns: Vec<(String, ValueDomain)>,
}

/// One table whose declared data-skipping indexes `system.data_skipping_indices`
/// must measure. The declaration is collected on the async side; each part's
/// sidecar is read on the blocking pool.
struct SkipIndexTask {
    database: String,
    table: String,
    dir: PathBuf,
    part_names: Vec<String>,
    specs: Vec<crate::index::skip::SkipIndexSpec>,
    column_names: Vec<(u16, String)>,
}

/// Releases the in-flight marker for one refresh when it finishes (including on
/// an early return).
struct RefreshGuard<'a> {
    engine: &'a ColumnarEngine,
    table_id: Uuid,
}

impl Drop for RefreshGuard<'_> {
    fn drop(&mut self) {
        self.engine.refreshing.lock().remove(&self.table_id);
    }
}

/// Removes a live merge from `system.merges` on every exit path, including a
/// cancelled merge at `S10`–`S12`, so the registry never keeps a stale row
/// (`025` T104/T266).
struct LiveMergeGuard<'a> {
    engine: &'a ColumnarEngine,
    job_id: Uuid,
}

impl Drop for LiveMergeGuard<'_> {
    fn drop(&mut self) {
        self.engine.merge_finished(self.job_id);
    }
}

/// The node's one merge/flush scheduler task (`025` T129/T130).
///
/// The engine exposes the handle so the node can stop it on shutdown; the
/// scheduler itself only calls back into [`ColumnarEngine`], so admission and
/// metrics are the same shared instances the statements use.
pub struct MergeSchedulerHandle {
    cancel: CancellationToken,
    join: tokio::task::JoinHandle<SchedulerStats>,
}

impl MergeSchedulerHandle {
    /// Ask the scheduler to stop ticking; the task drains and exits.
    pub fn cancel(&self) {
        self.cancel.cancel();
    }

    pub fn is_finished(&self) -> bool {
        self.join.is_finished()
    }

    /// Stop and wait for the scheduler, returning its cycle count.
    pub async fn shutdown(self) -> SchedulerStats {
        self.cancel.cancel();
        self.join.await.unwrap_or(SchedulerStats { cycles: 0 })
    }
}

impl std::fmt::Debug for MergeSchedulerHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MergeSchedulerHandle")
            .field("finished", &self.join.is_finished())
            .finish()
    }
}

impl ColumnarEngine {
    /// Open (or create) the engine under `root`, replaying the WAL and running
    /// the per-table boot repair before the engine answers a request.
    pub async fn open(
        root: PathBuf,
        config: ColumnarEngineConfig,
    ) -> Result<Arc<Self>, ColumnarError> {
        Self::open_with_metrics(root, config, ColumnarMetrics::disabled()).await
    }

    /// Open with a live metric registry instead of the disabled sink.
    pub async fn open_with_metrics(
        root: PathBuf,
        config: ColumnarEngineConfig,
        metrics: ColumnarMetrics,
    ) -> Result<Arc<Self>, ColumnarError> {
        std::fs::create_dir_all(root.join("tables"))?;
        let seam = SeamLog::new();
        let replication = ReplicationStore::open(&root, &seam).await?;
        let wal = DriveWal::open(
            "columnar".into(),
            root.clone(),
            SyncMode::Fdatasync,
            config.wal_group_wait,
            256 * 1024,
            "local",
            Arc::new(WalMetrics::default()),
        )
        .await?;
        let engine = Arc::new(Self {
            root,
            admission: AdmissionController::new(config.admission.clone()),
            config,
            catalog: Arc::new(DescriptorCatalog::new()),
            wal: Arc::new(wal),
            tables: Mutex::new(BTreeMap::new()),
            metrics,
            merges: Mutex::new(BTreeMap::new()),
            merge_started: Mutex::new(BTreeMap::new()),
            seam,
            logs: SystemLogs::new(),
            mutations: Mutex::new(BTreeMap::new()),
            ddl_lock: AsyncMutex::new(()),
            topology: RwLock::new(None),
            fabric: RwLock::new(None),
            replication,
            node_id: RwLock::new(None),
            part_fabric: RwLock::new(None),
            dictionaries: RwLock::new(BTreeMap::new()),
            refreshing: Mutex::new(BTreeSet::new()),
            modes: crate::operability::OperabilityModes::new(),
            audit: crate::operability::AuditLog::default(),
        });
        engine.recover().await?;
        Ok(engine)
    }

    pub fn catalog(&self) -> &Arc<DescriptorCatalog> {
        &self.catalog
    }

    /// Wire the live cluster topology source (`FR-CH-101/134`). Called once by
    /// the node after it has a control-plane handle; a rewire is allowed.
    pub fn set_topology(&self, source: Arc<dyn TopologySource>) {
        *self.topology.write() = Some(source);
    }

    /// The live topology/control-plane source, when wired. DDL uses it to
    /// register a `ReplicatedMergeTree` group (`FR-CH-104/154`).
    pub(crate) fn topology_source(&self) -> Option<Arc<dyn TopologySource>> {
        self.topology.read().clone()
    }

    /// Wire the internode fabric the coordinator fans fragments out over.
    pub fn set_fabric(&self, fabric: ClusterFabric) {
        *self.fabric.write() = Some(fabric);
    }

    /// The current fabric, if one is wired.
    pub fn fabric(&self) -> Option<ClusterFabric> {
        self.fabric.read().clone()
    }

    /// Bind this engine to its control-plane node identity (`T187`). A
    /// replicated-table write or queue publish without an identity is refused
    /// by name, never accepted on behalf of another replica.
    pub fn set_node_id(&self, node_id: Uuid) {
        *self.node_id.write() = Some(node_id);
    }

    pub fn node_id(&self) -> Option<Uuid> {
        *self.node_id.read()
    }

    /// Wire the immutable-part fabric the durable queue pulls through (`T185`).
    pub fn set_part_fabric(&self, fabric: crate::part_transfer::PartTransferFabric) {
        *self.part_fabric.write() = Some(fabric);
    }

    pub fn part_fabric(&self) -> Option<crate::part_transfer::PartTransferFabric> {
        self.part_fabric.read().clone()
    }

    pub fn metrics(&self) -> &ColumnarMetrics {
        &self.metrics
    }

    pub fn admission(&self) -> &AdmissionController {
        &self.admission
    }

    pub fn config(&self) -> &ColumnarEngineConfig {
        &self.config
    }

    // -- `025` W7 `T219`: operability -----------------------------------------

    /// The cipher for `descriptor`, when the table declared
    /// `SETTINGS encrypted = 1` and this node has one configured. A table that
    /// declares encryption on a node without a cipher is refused at `CREATE`
    /// and at every write, never written as cleartext.
    pub(crate) fn cipher_for(
        &self,
        descriptor: &ColumnarTableInfo,
    ) -> Option<crate::part::crypto::SharedPartCipher> {
        if Self::is_encrypted_table(descriptor) {
            self.config.cipher.clone()
        } else {
            None
        }
    }

    /// Whether a descriptor asks for part encryption (`SETTINGS encrypted = 1`).
    pub fn is_encrypted_table(descriptor: &ColumnarTableInfo) -> bool {
        descriptor
            .settings
            .get("encrypted")
            .is_some_and(|value| value == "1")
    }

    /// The live mode bits (public so an integration test can flip them).
    pub(crate) fn modes(&self) -> &crate::operability::OperabilityModes {
        &self.modes
    }

    /// Enter or leave an explicit degraded mode. The write path reads this
    /// before dispatch, so a mode is a real refusal, not a metric.
    pub fn set_degraded(&self, mode: crate::operability::DegradedMode, enabled: bool) {
        self.modes.set(mode, enabled);
    }

    /// The health/readiness view derived from the same bits the write path uses.
    pub fn health(&self) -> crate::operability::NodeHealth {
        let modes = self.modes.active();
        let encrypted_tables = self
            .catalog
            .namespaces()
            .into_iter()
            .flat_map(|namespace| self.catalog.list(&namespace))
            .filter(Self::is_encrypted_table)
            .count() as u64;
        crate::operability::NodeHealth {
            // A paused replication does not stop local reads or writes; a
            // read-only node or a full drive cannot honour the write path.
            ready: !(self.modes.read_only() || self.modes.disk_low()),
            degraded: !modes.is_empty(),
            modes,
            merges_paused: self.modes.merges_paused(),
            encrypted_tables,
        }
    }

    /// The bounded audit trail (`FR-CH-247`).
    pub fn audit_events(&self) -> Vec<crate::operability::AuditEvent> {
        self.audit.snapshot()
    }

    /// Append one audit event. Never records SQL text, credentials or keys.
    pub(crate) fn audit(
        &self,
        principal: &str,
        action: &'static str,
        object: impl Into<String>,
        decision: &'static str,
    ) {
        self.audit.record(crate::operability::AuditEvent {
            time_ms: logs::now_ms(),
            principal: principal.to_string(),
            action,
            object: object.into(),
            decision,
        });
    }

    /// Authorize one runbook hook (`FR-CH-258`). A non-operator is refused
    /// `497 ACCESS_DENIED`, and the refusal is audited.
    pub fn authorize_runbook(
        &self,
        principal: &str,
    ) -> Result<crate::operability::RunbookAuthorization, ExecError> {
        if self.config.operators.contains(principal) {
            self.audit(principal, "runbook", "authorize", "allow");
            return Ok(crate::operability::RunbookAuthorization::grant(
                principal.to_string(),
            ));
        }
        self.audit(principal, "runbook", "authorize", "deny");
        Err(ExecError::Msg(format!(
            "clickhouse_code=497 name=ACCESS_DENIED detail=principal {principal} is not an operator"
        )))
    }

    /// Drain: flush every live table's memtable so the durable state is complete.
    pub async fn drain(
        &self,
        authorization: &crate::operability::RunbookAuthorization,
    ) -> Result<u64, ColumnarError> {
        let lsn = self.wal.next_lsn().saturating_sub(1);
        let mut flushed = 0u64;
        for namespace in self.catalog.namespaces() {
            for descriptor in self.catalog.list(&namespace) {
                if spacestorage_query::columnar_ir::is_virtual_engine(&descriptor.engine)
                    || Self::is_memory_engine(&descriptor)
                {
                    continue;
                }
                let runtime = self.runtime(&descriptor).await?;
                self.flush_table(&runtime, lsn).await?;
                flushed += 1;
            }
        }
        self.audit(authorization.principal(), "runbook", "drain", "allow");
        Ok(flushed)
    }

    /// Cancel all: flip every live statement's token. Returns how many were
    /// cancelled. Each statement then finishes through its own cancellation
    /// point, exactly like a client disconnect.
    pub fn cancel_all(
        &self,
        authorization: &crate::operability::RunbookAuthorization,
    ) -> usize {
        let cancelled = self.logs.cancel_all();
        self.audit(
            authorization.principal(),
            "runbook",
            format!("cancel_all/{cancelled}"),
            "allow",
        );
        cancelled
    }

    /// Pause/resume the merge scheduler and `merge_once`.
    pub fn pause_merges(
        &self,
        authorization: &crate::operability::RunbookAuthorization,
        paused: bool,
    ) {
        self.modes.set_merges_paused(paused);
        self.audit(
            authorization.principal(),
            "runbook",
            if paused { "pause_merges" } else { "resume_merges" },
            "allow",
        );
    }

    /// Pause/resume replication pulling. A paused queue still accepts local
    /// writes and publishes; it simply does not pull (`stall`, not a lie).
    pub fn pause_replication(
        &self,
        authorization: &crate::operability::RunbookAuthorization,
        paused: bool,
    ) {
        self.modes
            .set(crate::operability::DegradedMode::ReplicationPaused, paused);
        self.audit(
            authorization.principal(),
            "runbook",
            if paused { "pause_replication" } else { "resume_replication" },
            "allow",
        );
    }

    pub fn seam_log(&self) -> &SeamLog {
        &self.seam
    }

    /// Export one table's durable parts (and their sidecars) into `destination`
    /// as a `CBAK` v1 backup (`025` W7 `T218`; FR-CH-250).
    pub async fn backup_table(
        &self,
        namespace: &str,
        database: Option<&str>,
        table: &str,
        destination: std::path::PathBuf,
    ) -> Result<crate::backup::BackupManifest, ColumnarError> {
        let descriptor = self.catalog.lookup(namespace, database, table)?;
        let runtime = self.runtime(&descriptor).await?;
        let manifest = runtime.manifest.pin();
        let dir = runtime.dir.clone();
        let seam = self.seam.clone();
        let created_ms = logs::now_ms();
        spacestorage_storage::blocking::offload(&seam, "columnar_backup_export", move || {
            crate::backup::export(&destination, &descriptor, &manifest.parts, &dir, created_ms)
        })
        .await
        .map_err(|error| ColumnarError::Storage(error.to_string()))?
    }

    /// Validate and restore a `CBAK` v1 backup into an existing empty table.
    ///
    /// Nothing is written before the backup verifies, and the manifest that
    /// publishes the restored parts is written only after every artifact is in
    /// place. A corrupt/truncated/schema-mismatched backup is a named failure.
    pub async fn restore_table(
        &self,
        namespace: &str,
        database: Option<&str>,
        table: &str,
        source: std::path::PathBuf,
    ) -> Result<crate::backup::VerifiedBackup, ColumnarError> {
        let descriptor = self.catalog.lookup(namespace, database, table)?;
        let runtime = self.runtime(&descriptor).await?;
        if !runtime.manifest.pin().parts.is_empty() {
            return Err(ColumnarError::refused(
                1000,
                "backup_target_not_empty",
                format!("{}.{} already has durable parts", descriptor.database, descriptor.name),
            ));
        }
        let cipher = self.cipher_for(&descriptor);
        let dir = runtime.dir.clone();
        let seam = self.seam.clone();
        let expected_columns = descriptor.columns.clone();
        let expected_namespace = namespace.to_string();
        let target_table_id = descriptor.table_id;
        let target_encrypted = Self::is_encrypted_table(&descriptor);
        let _guard = runtime.flush_lock.lock().await;
        let verified = spacestorage_storage::blocking::offload(
            &seam,
            "columnar_backup_restore",
            move || {
                let verified = crate::backup::restore(&source, &dir)?;
                if verified.manifest.namespace != expected_namespace {
                    return Err(ColumnarError::refused(
                        1000,
                        "backup_schema_mismatch",
                        format!(
                            "backup namespace {} != target {expected_namespace}",
                            verified.manifest.namespace
                        ),
                    ));
                }
                let stored: spacestorage_query::columnar_ir::ColumnarTableInfo =
                    serde_json::from_slice(&verified.manifest.descriptor).map_err(|error| {
                        ColumnarError::refused(
                            1000,
                            "backup_corrupt",
                            format!("stored descriptor does not decode: {error}"),
                        )
                    })?;
                if stored.columns != expected_columns {
                    return Err(ColumnarError::refused(
                        1000,
                        "backup_schema_mismatch",
                        "stored column set does not match the target table",
                    ));
                }
                if ColumnarEngine::is_encrypted_table(&stored) != target_encrypted {
                    return Err(ColumnarError::refused(
                        1000,
                        "backup_schema_mismatch",
                        "stored encryption setting does not match the target table",
                    ));
                }
                Ok(verified)
            },
        )
        .await
        .map_err(|error| ColumnarError::Storage(error.to_string()))??;

        let part_names: Vec<String> = verified
            .manifest
            .part_names()
            .into_iter()
            .map(str::to_string)
            .collect();
        let dir = runtime.dir.clone();
        let seam = self.seam.clone();
        let parts = spacestorage_storage::blocking::offload(
            &seam,
            "columnar_backup_index",
            move || {
                let mut parts = Vec::with_capacity(part_names.len());
                for name in part_names {
                    let path = dir.join(&name);
                    // `T218`: parts carry the source table id in their header,
                    // footer and AEAD associated data. A restore into another
                    // table re-identifies them before the manifest publishes
                    // anything, so boot recovery never quarantines them.
                    crate::part::rewrite::rebind_part_identity(
                        &path,
                        cipher.as_ref(),
                        target_table_id,
                    )?;
                    parts.push(crate::backup::manifest_entry(&path, cipher.as_ref())?);
                }
                Ok::<Vec<crate::manifest::ManifestPart>, ColumnarError>(parts)
            },
        )
        .await
        .map_err(|error| ColumnarError::Storage(error.to_string()))??;

        let current = runtime.manifest.pin();
        let mut next = (*current).clone();
        next.generation = current.generation + 1;
        next.parts = parts;
        next.sort();
        next.next_part_seq = next
            .parts
            .iter()
            .map(|part| part.seq.saturating_add(1))
            .max()
            .unwrap_or(1);
        next.flushed_lsn = next
            .parts
            .iter()
            .map(|part| part.flushed_lsn)
            .max()
            .unwrap_or(current.flushed_lsn)
            .max(current.flushed_lsn);
        let target_lsn = next.flushed_lsn;
        next.validate_load()?;
        let publication = crate::manifest::FlushPublication::new(
            Arc::clone(&runtime.manifest),
            Arc::new(NoopObserver),
        )
        .with_storage(runtime.dir.clone(), self.seam.clone());
        publication
            .publish(next, target_lsn, &runtime.memtable)
            .await?;
        Ok(verified)
    }

    /// The node's bounded in-memory `system.query_log`/`part_log`/`processes`
    /// store (`T158`). Public so the gate can assert the declared bounds.
    pub fn system_logs(&self) -> &SystemLogs {
        &self.logs
    }

    /// The node's bounded in-memory `system.query_log`/`part_log`/`processes`
    /// source (`T158`). It is per-process only; a reopened engine starts empty.
    pub fn logs(&self) -> &SystemLogs {
        &self.logs
    }

    /// Start the node's one bounded scheduler. It flushes memtables whose age
    /// trigger fired and exits on cancellation within `shutdown_deadline`.
    pub fn start_scheduler(self: &Arc<Self>, config: SchedulerConfig) -> MergeSchedulerHandle {
        let cancel = CancellationToken::new();
        let engine = Arc::clone(self);
        let child = cancel.clone();
        let join = tokio::spawn(run_scheduler(config, child, move || {
            let engine = Arc::clone(&engine);
            async move { engine.scheduler_cycle().await }
        }));
        MergeSchedulerHandle { cancel, join }
    }

    /// One scheduler tick: flush every table whose age trigger fired, run at
    /// most one merge per table through the documented policy, then the TTL,
    /// dictionary and refresh passes. A merge is not driven from any other
    /// place in the product: `T082`'s handle in the node lifecycle is what makes
    /// `merge_once` reachable.
    async fn scheduler_cycle(&self) {
        let now = Instant::now();
        let due: Vec<(String, String, String)> = {
            let tables = self.tables.lock();
            tables
                .values()
                .filter(|table| table.memtable.should_flush_by_age(now))
                .map(|table| {
                    (
                        table.descriptor.namespace.clone(),
                        table.descriptor.database.clone(),
                        table.descriptor.name.clone(),
                    )
                })
                .collect()
        };
        for (namespace, database, table) in due {
            // A failed flush is retried on the next tick; the age state and
            // memtable survive, so no row is lost.
            let _ = self.flush(&namespace, Some(&database), &table).await;
        }
        // `025` T266 (`FR-CH-076`): the documented level/part-count policy runs
        // on this same bounded scheduler. One merge per table per tick keeps the
        // write amplification bounded; `merge_once_in` skips a paused, mutating
        // or log-family table and a failed merge is retried on the next tick.
        let merge_due: Vec<(String, String, String)> = {
            let tables = self.tables.lock();
            tables
                .values()
                .map(|table| {
                    (
                        table.descriptor.namespace.clone(),
                        table.descriptor.database.clone(),
                        table.descriptor.name.clone(),
                    )
                })
                .collect()
        };
        for (namespace, database, table) in merge_due {
            let _ = self.merge_once_in(&namespace, Some(&database), &table).await;
        }
        // `T156`: the same bounded scheduler drives TTL. A table with no TTL
        // clause is skipped; a failed pass is retried on the next tick.
        let ttl_tables: Vec<Arc<TableRuntime>> = {
            let tables = self.tables.lock();
            tables
                .values()
                .filter(|table| !table.descriptor.ttl_clauses().is_empty())
                .cloned()
                .collect()
        };
        for runtime in ttl_tables {
            let _ = crate::ttl::pass(self, &runtime, &CancelToken::new()).await;
        }
        // `025` W5 (`FR-CH-157/163`): the same bounded scheduler drives
        // dictionary reloads and refreshable materialized views. A refresh is
        // admitted through the ordinary execution path and never overlaps
        // itself; a failed attempt is retried on the next tick.
        self.refresh_due().await;
    }

    pub(crate) fn root(&self) -> &Path {
        &self.root
    }

    pub(crate) fn telemetry(&self) -> &ColumnarMetrics {
        &self.metrics
    }

    pub(crate) fn admission_controller(&self) -> &AdmissionController {
        &self.admission
    }

    /// Register a live merge so `system.merges` sees it.
    pub fn merge_started(&self, job_id: Uuid, view: MergeView) {
        self.merge_started.lock().insert(job_id, Instant::now());
        self.merges.lock().insert(job_id, view);
    }

    pub fn merge_progress(&self, job_id: Uuid, progress: f64) {
        if let Some(view) = self.merges.lock().get_mut(&job_id) {
            view.progress = progress;
            if let Some(started) = self.merge_started.lock().get(&job_id) {
                view.elapsed = started.elapsed().as_secs_f64();
            }
        }
    }

    /// Remove a finished merge from `system.merges` (never a stale row).
    pub fn merge_finished(&self, job_id: Uuid) {
        self.merges.lock().remove(&job_id);
        self.merge_started.lock().remove(&job_id);
    }

    pub fn live_merges(&self) -> Vec<MergeView> {
        self.merges.lock().values().cloned().collect()
    }

    pub(crate) fn table_dir(&self, table_id: Uuid) -> PathBuf {
        self.root.join("tables").join(table_id.to_string())
    }

    /// Get or open the runtime for a descriptor.
    pub(crate) async fn runtime(
        &self,
        descriptor: &ColumnarTableInfo,
    ) -> Result<Arc<TableRuntime>, ColumnarError> {
        if let Some(runtime) = self.tables.lock().get(&descriptor.table_id).cloned() {
            return Ok(runtime);
        }
        let dir = self.table_dir(descriptor.table_id);
        let manifest = ManifestFile::load(&dir)?.unwrap_or_else(|| empty_manifest(descriptor.table_id));
        let runtime = Arc::new(TableRuntime::new(
            descriptor.clone(),
            dir,
            manifest,
            self.config.memtable,
        )?);
        let mut tables = self.tables.lock();
        Ok(tables
            .entry(descriptor.table_id)
            .or_insert(runtime)
            .clone())
    }

    pub(crate) fn insert_runtime(&self, runtime: Arc<TableRuntime>) {
        self.tables
            .lock()
            .insert(runtime.descriptor.table_id, runtime);
    }

    pub(crate) fn remove_runtime(&self, table_id: Uuid) -> Option<Arc<TableRuntime>> {
        self.tables.lock().remove(&table_id)
    }

    pub(crate) async fn decode_wal(&self) -> Result<Vec<Ccp1Record>, ColumnarError> {
        let records = self.wal.replay_all().await?;
        let mut out = Vec::new();
        for record in records {
            match Ccp1Record::decode(&record.payload) {
                Ok(mut decoded) => {
                    decoded.lsn = record.lsn;
                    out.push(decoded);
                }
                // `025` T217: a record written by a newer product version is an
                // incompatible upgrade. Skipping it would drop an acknowledged
                // write, so boot refuses the table by name.
                Err(error) if error.is_future_version() => return Err(error),
                // Every other undecodable record stays skipped: the WAL replay
                // watermark and boot repair already handle torn records.
                Err(_) => {}
            }
        }
        Ok(out)
    }

    /// Boot: restore every table whose durable `CreateTable` is not followed by
    /// a tombstone, run its boot repair, seed the memtable with replayed blocks.
    ///
    /// `T236`: boot repair opens and reads every part, removes orphans, renames
    /// quarantined files and may `write_atomic` the manifest (which fsyncs the
    /// file and its directory). That is blocking I/O and CPU work, so each
    /// table's [`boot_table`] runs through [`spacestorage_storage::blocking::offload`]
    /// on [`crate::recovery::BOOT_RECOVERY_SITE`] and never on a Tokio worker.
    async fn recover(&self) -> Result<(), ColumnarError> {
        let records = Arc::new(self.decode_wal().await?);
        let identities = crate::recovery::table_identities(&records);
        let mut ids: BTreeSet<Uuid> = BTreeSet::new();
        let mut last_create: BTreeMap<Uuid, (u64, CreateTable)> = BTreeMap::new();
        let mut last_drop: BTreeMap<Uuid, u64> = BTreeMap::new();
        for record in records.iter() {
            ids.extend(record.touched_table_ids());
            match &record.body {
                Ccp1Body::CreateTable(create) => {
                    last_create.insert(record.table_id, (record.lsn, create.clone()));
                }
                Ccp1Body::DropTable(_) => {
                    last_drop.insert(record.table_id, record.lsn);
                }
                _ => {}
            }
        }
        for table_id in ids {
            // `T192`/`T193`: a `View`/`MaterializedView` owns no parts, runtime,
            // manifest or directory. Restore its last durable descriptor and
            // skip boot repair entirely; the insert trigger reads it from the
            // catalog.
            if let Some((create_lsn, create)) = last_create.get(&table_id) {
                let alive = last_drop
                    .get(&table_id)
                    .map(|dropped| create_lsn > dropped)
                    .unwrap_or(true);
                if alive
                    && spacestorage_query::columnar_ir::is_virtual_engine(
                        &create.descriptor.engine,
                    )
                {
                    let mut descriptor = create.descriptor.clone();
                    if let Some((database, table)) = identities.get(&table_id) {
                        descriptor.database = database.clone();
                        descriptor.name = table.clone();
                        descriptor.source = TableSource::User {
                            database: database.clone(),
                            table: table.clone(),
                        };
                    }
                    let namespace = descriptor.namespace.clone();
                    self.catalog.restore(&namespace, descriptor);
                    continue;
                }
            }
            let dir = self.table_dir(table_id);
            let boot_dir = dir.clone();
            let boot_records = Arc::clone(&records);
            let seam = self.seam.clone();
            let outcome = spacestorage_storage::blocking::offload(
                &seam,
                crate::recovery::BOOT_RECOVERY_SITE,
                move || boot_table(table_id, &boot_dir, boot_records.as_slice(), Duration::ZERO),
            )
            .await
            .map_err(ColumnarError::from)?;
            let outcome = match outcome {
                Ok(outcome) => outcome,
                // `025` T217: a boot repair fails on a torn artifact and the
                // table is skipped (it will be rebuilt by the next DDL). A
                // future-version artifact is an incompatible upgrade: opening
                // must refuse it by name, not quietly serve a partial node.
                Err(error) if error.is_future_version() => return Err(error),
                Err(_) => continue,
            };
            let Some(created) = &outcome.replay.created else {
                continue;
            };
            if outcome.replay.dropped_lsn.is_some() {
                continue;
            }
            let mut descriptor = match &outcome.replay.latest_schema {
                Some(change) => change.to.clone(),
                None => created.descriptor.clone(),
            };
            descriptor = if let Some((database, table)) = identities.get(&table_id) {
                let mut renamed = descriptor;
                renamed.database = database.clone();
                renamed.name = table.clone();
                renamed.source = TableSource::User {
                    database: database.clone(),
                    table: table.clone(),
                };
                renamed
            } else {
                descriptor
            };
            self.catalog.restore(&descriptor.namespace, descriptor.clone());
            let mut manifest = outcome.manifest;
            let max_block = outcome
                .replay
                .blocks
                .iter()
                .map(|block| block.block_seq + 1)
                .max()
                .unwrap_or(0);
            manifest.next_block_seq = manifest.next_block_seq.max(max_block);
            let runtime = Arc::new(TableRuntime::new(
                descriptor,
                dir,
                manifest,
                self.config.memtable,
            )?);
            // `T171`: a crash after the durable `AlterSchema` record but before
            // the atomic part-set swap leaves the old generation live. Finish
            // the rewrite now, before the table is served.
            if let Some(change) = &outcome.replay.latest_schema {
                let live = runtime.manifest.pin();
                if live.schema_version != change.to.schema_version
                    && (live.parts.is_empty()
                        || live.schema_version == change.from.schema_version)
                {
                    crate::mutation::rewrite_for_schema(
                        self,
                        &runtime,
                        change,
                        &CancelToken::new(),
                    )
                    .await?;
                    self.catalog.restore(&runtime.descriptor.namespace, runtime.descriptor.clone());
                }
            }
            let mutations = outcome.replay.mutations;
            let mutation_parts = outcome.replay.mutation_parts;
            for block in outcome.replay.blocks {
                runtime.memtable.insert_restored(block);
            }
            if !outcome.repair.quarantined.is_empty() {
                let mut quarantined = runtime.quarantined.lock();
                for name in outcome.repair.quarantined {
                    quarantined.push(ManifestPart {
                        part_name: name,
                        partition_id: String::new(),
                        level: 0,
                        seq: 0,
                        rows: 0,
                        bytes: 0,
                        min_key: None,
                        max_key: None,
                        min_ts: None,
                        max_ts: None,
                        flushed_lsn: 0,
                        footer_crc32: 0,
                    });
                }
            }
            self.insert_runtime(Arc::clone(&runtime));
            // `T155`: resume every durable mutation that the last process did not
            // finish. A failure is recorded in `system.mutations` and does not
            // stop the rest of the node from recovering.
            for command in mutations {
                let completed: Vec<MutationPart> = mutation_parts
                    .iter()
                    .filter(|part| part.mutation_id == command.mutation_id)
                    .cloned()
                    .collect();
                crate::mutation::register(self, &command, &runtime.descriptor);
                let _ = crate::mutation::execute(
                    self,
                    &runtime,
                    &command,
                    &completed,
                    &CancelToken::new(),
                )
                .await;
            }
        }
        // `025` W5 (`FR-CH-163/218`): a dictionary serves its last durable
        // snapshot immediately after a restart. The parts are the durable copy;
        // the source is not re-read during boot, so a source outage cannot make
        // an already-loaded dictionary disappear.
        let dictionary_tables: Vec<Arc<TableRuntime>> = self
            .tables
            .lock()
            .values()
            .filter(|runtime| {
                spacestorage_query::columnar_ir::is_dictionary_engine(
                    &runtime.descriptor.engine,
                )
            })
            .cloned()
            .collect();
        for runtime in dictionary_tables {
            let Some(definition) = runtime.descriptor.dictionary_definition() else {
                continue;
            };
            let info = runtime.descriptor.clone();
            let manifest = (*runtime.manifest.pin()).clone();
            let dir = runtime.dir.clone();
            let seam = self.seam.clone();
            let loaded = spacestorage_storage::blocking::offload(
                &seam,
                "columnar_dictionary_boot",
                move || {
                    crate::dictionary::DictionaryRuntime::from_parts(
                        &info,
                        &definition,
                        &manifest,
                        &dir,
                    )
                },
            )
            .await;
            if let Ok(Ok(snapshot)) = loaded {
                self.dictionaries
                    .write()
                    .insert(runtime.descriptor.table_id, Arc::new(snapshot));
            }
        }
        Ok(())
    }

    // -- durable append helpers (used by insert and DDL) --------------------

    pub(crate) async fn append_create(
        &self,
        descriptor: &ColumnarTableInfo,
    ) -> Result<u64, ColumnarError> {
        let record = Ccp1Record {
            table_id: descriptor.table_id,
            command_id: Uuid::now_v7(),
            lsn: 0,
            body: Ccp1Body::CreateTable(CreateTable {
                schema_version: descriptor.schema_version,
                descriptor: descriptor.clone(),
            }),
        };
        let pending = self
            .wal
            .append_pending(
                descriptor.table_id,
                0,
                WalRecordType::Put,
                record.encode(),
                None,
            )
            .await?;
        self.wal.flush_pending().await?;
        let lsn = pending.lsn();
        pending.await_durable().await?;
        if crate::failpoint::hit(crate::failpoint::site::S13_CREATE_BEFORE_CATALOG) {
            return Err(ColumnarError::Cancelled);
        }
        Ok(lsn)
    }

    pub(crate) async fn append_drop(
        &self,
        table_id: Uuid,
        schema_version: u64,
    ) -> Result<u64, ColumnarError> {
        let record = Ccp1Record {
            table_id,
            command_id: Uuid::now_v7(),
            lsn: 0,
            body: Ccp1Body::DropTable(DropTable { schema_version }),
        };
        let pending = self
            .wal
            .append_pending(table_id, 0, WalRecordType::Put, record.encode(), None)
            .await?;
        self.wal.flush_pending().await?;
        let lsn = pending.lsn();
        pending.await_durable().await?;
        if crate::failpoint::hit(crate::failpoint::site::S14_DROP_BEFORE_CATALOG) {
            return Err(ColumnarError::Cancelled);
        }
        Ok(lsn)
    }

    /// `T171`: the durable schema change, written before any new part is
    /// published. Recovery uses it to finish a rewrite the process did not.
    pub(crate) async fn append_alter_schema(
        &self,
        change: &crate::wal::AlterSchema,
    ) -> Result<u64, ColumnarError> {
        let record = Ccp1Record {
            table_id: change.to.table_id,
            command_id: Uuid::now_v7(),
            lsn: 0,
            body: Ccp1Body::AlterSchema(change.clone()),
        };
        let pending = self
            .wal
            .append_pending(
                change.to.table_id,
                0,
                WalRecordType::Put,
                record.encode(),
                None,
            )
            .await?;
        self.wal.flush_pending().await?;
        let lsn = pending.lsn();
        pending.await_durable().await?;
        Ok(lsn)
    }

    /// `T155`: the durable mutation command. Its `command_id` is the mutation id,
    /// so replay always attributes part completion records to one command.
    pub(crate) async fn append_mutation_command(
        &self,
        table_id: Uuid,
        command: &MutationCommand,
    ) -> Result<u64, ColumnarError> {
        let record = Ccp1Record {
            table_id,
            command_id: command.mutation_id,
            lsn: 0,
            body: Ccp1Body::MutationCommand(command.clone()),
        };
        self.append_control(table_id, record).await
    }

    /// `T155`: one durable part-level completion record.
    pub(crate) async fn append_mutation_part(
        &self,
        table_id: Uuid,
        part: &MutationPart,
    ) -> Result<u64, ColumnarError> {
        let record = Ccp1Record {
            table_id,
            command_id: part.mutation_id,
            lsn: 0,
            body: Ccp1Body::MutationPart(part.clone()),
        };
        self.append_control(table_id, record).await
    }

    async fn append_control(&self, table_id: Uuid, record: Ccp1Record) -> Result<u64, ColumnarError> {
        let pending = self
            .wal
            .append_pending(table_id, 0, WalRecordType::Put, record.encode(), None)
            .await?;
        self.wal.flush_pending().await?;
        let lsn = pending.lsn();
        pending.await_durable().await?;
        Ok(lsn)
    }

    /// `T158a`: one durable `RENAME TABLE` record (the whole pair set).
    pub(crate) async fn append_rename(
        &self,
        pairs: &[spacestorage_query::relational::RenameTableOp],
    ) -> Result<u64, ColumnarError> {
        let table_id = pairs
            .first()
            .map(|pair| pair.from.table_id)
            .unwrap_or_default();
        let record = Ccp1Record {
            table_id,
            command_id: Uuid::now_v7(),
            lsn: 0,
            body: Ccp1Body::RenameTables(crate::wal::RenameTables {
                pairs: pairs.to_vec(),
            }),
        };
        self.append_control(table_id, record).await
    }

    /// `T158a`/`T158f`: one durable partition operation. The record is the
    /// commit point; recovery re-applies it idempotently.
    pub(crate) async fn append_partition_op(
        &self,
        op: &crate::wal::PartitionOp,
    ) -> Result<u64, ColumnarError> {
        let record = Ccp1Record {
            table_id: op.table_id,
            command_id: Uuid::now_v7(),
            lsn: 0,
            body: Ccp1Body::PartitionOp(op.clone()),
        };
        self.append_control(op.table_id, record).await
    }

    /// Rebrand a live runtime with the current catalog descriptor. The parts,
    /// memtable, sequence guard and live rows stay the one shared instance, so a
    /// concurrent insert is visible after the rename and no sequence collides.
    pub(crate) fn refresh_runtime(&self, table_id: Uuid) -> Result<(), ColumnarError> {
        let Some(descriptor) = self.catalog.by_id(table_id) else {
            return Ok(());
        };
        let mut tables = self.tables.lock();
        let Some(old) = tables.get(&table_id).cloned() else {
            return Ok(());
        };
        tables.insert(table_id, Arc::new(TableRuntime::rebranded(descriptor, &old)));
        Ok(())
    }

    /// `RENAME TABLE` (`T158a`): flush the sources, write the durable rename,
    /// then swap the catalog in one atomic write.
    pub(crate) async fn execute_rename(
        &self,
        namespace: &str,
        pairs: &[spacestorage_query::relational::RenameTableOp],
        cancel: &CancelToken,
    ) -> Result<(), ColumnarError> {
        if pairs.is_empty() {
            return Ok(());
        }
        let _guard = self.ddl_lock.lock().await;
        if cancel.is_cancelled() {
            return Err(ColumnarError::Cancelled);
        }
        for pair in pairs {
            self.refuse_if_depended_on(namespace, &pair.from.database, &pair.from.table)?;
        }
        self.flush_tables_for(&pairs.iter().map(|pair| pair.from.table_id).collect::<Vec<_>>())
            .await?;
        self.append_rename(pairs).await?;
        self.catalog.rename(namespace, pairs)?;
        for pair in pairs {
            self.refresh_runtime(pair.from.table_id)?;
        }
        Ok(())
    }

    /// `025` W5 `T201`: refuse to drop or rename a table that a live materialized
    /// view or dictionary sources, naming the dependent object. A normal view
    /// re-resolves its stored query at read time, so a dropped base is the
    /// ordinary `60` at query time (handled), never a stale snapshot.
    pub(crate) fn refuse_if_depended_on(
        &self,
        namespace: &str,
        database: &str,
        table: &str,
    ) -> Result<(), ColumnarError> {
        let target = format!("{database}.{table}");
        for info in self.catalog.list(namespace) {
            if info.database == database && info.name == table {
                continue;
            }
            let source = if spacestorage_query::columnar_ir::is_materialized_view_engine(&info.engine)
            {
                info.mv_source().map(str::to_string)
            } else if spacestorage_query::columnar_ir::is_dictionary_engine(&info.engine) {
                info.dictionary_definition()
                    .map(|definition| definition.source.qualified())
            } else {
                None
            };
            if source.as_deref() == Some(target.as_str()) {
                return Err(ColumnarError::not_implemented(
                    "dependent_object",
                    format!(
                        "{}.{} ({}) sources {target}; DROP or RENAME of {target} is refused",
                        info.database, info.name, info.engine
                    ),
                ));
            }
        }
        Ok(())
    }

    /// `EXCHANGE TABLES` (`T158a`): the same durable record shape, with the two
    /// names swapped as a pair of renames.
    pub(crate) async fn execute_exchange(
        &self,
        namespace: &str,
        first: &spacestorage_query::relational::TableIdentity,
        second: &spacestorage_query::relational::TableIdentity,
        cancel: &CancelToken,
    ) -> Result<(), ColumnarError> {
        use spacestorage_query::relational::{RenameTableOp, TableIdentity};
        let pairs = vec![
            RenameTableOp {
                from: first.clone(),
                to: TableIdentity {
                    database: second.database.clone(),
                    table: second.table.clone(),
                    table_id: first.table_id,
                },
            },
            RenameTableOp {
                from: second.clone(),
                to: TableIdentity {
                    database: first.database.clone(),
                    table: first.table.clone(),
                    table_id: second.table_id,
                },
            },
        ];
        self.execute_rename(namespace, &pairs, cancel).await
    }

    /// `TRUNCATE TABLE` (`FR-CH-016`): flush the acknowledged rows, record one
    /// durable truncate op, publish one generation with zero parts, unlink the
    /// old part files and log the removals.
    ///
    /// The DDL lock serializes this against rename/exchange/partition DDL and
    /// merges; `flush_lock` serializes it against mutations. A concurrent insert
    /// that lands after the flush watermark is newer than the truncate's WAL
    /// record, so recovery replays it (the durable op's per-partition watermark
    /// suppresses only the rows truncate removed).
    pub(crate) async fn execute_truncate(
        &self,
        namespace: &str,
        database: Option<&str>,
        table: &str,
        if_exists: bool,
        cancel: &CancelToken,
    ) -> Result<(), ColumnarError> {
        let _guard = self.ddl_lock.lock().await;
        if cancel.is_cancelled() {
            return Err(ColumnarError::Cancelled);
        }
        let info = match self.catalog.lookup(namespace, database, table) {
            Ok(info) => info,
            Err(error) if error.code() == 60 && if_exists => return Ok(()),
            Err(error) => return Err(error),
        };
        // `T192`: a `View`/`MaterializedView` owns no parts. Refuse by name
        // before a runtime or directory is ever created for it.
        if spacestorage_query::columnar_ir::is_virtual_engine(&info.engine) {
            return Err(ColumnarError::not_implemented(
                "truncate",
                format!("TRUNCATE of {} {} is not supported", info.engine, info.name),
            ));
        }
        let runtime = self.runtime(&info).await?;
        let _flush = runtime.flush_lock.lock().await;
        if cancel.is_cancelled() {
            return Err(ColumnarError::Cancelled);
        }

        // `Memory`/`Set`/`Join`/`Buffer` keep their rows in memory; `Null` keeps
        // none. There are no parts and no durable rows to remove.
        if Self::is_memory_engine(&info) {
            *runtime.mem.lock() = None;
            runtime.mem_bytes.store(0, Ordering::Relaxed);
            return Ok(());
        }
        if info.engine.eq_ignore_ascii_case("null") {
            return Ok(());
        }

        let target_lsn = self.wal.next_lsn().saturating_sub(1);
        self.flush_table_locked(&runtime, target_lsn).await?;
        if cancel.is_cancelled() {
            return Err(ColumnarError::Cancelled);
        }

        let current = runtime.manifest.pin();
        let removed = current.parts.clone();
        if removed.is_empty() {
            return Ok(());
        }

        let op = crate::wal::PartitionOp {
            kind: crate::wal::PartitionOpKind::Truncate,
            // The op spans every partition; each removed part carries its own id.
            partition_id: String::new(),
            table_id: info.table_id,
            removed: removed.clone(),
            added: Vec::new(),
            other_table_id: None,
            other_removed: Vec::new(),
            other_added: Vec::new(),
        };
        self.append_partition_op(&op).await?;

        let mut next = (*current).clone();
        next.parts.clear();
        next.generation = current.generation + 1;
        next.next_part_seq = next.next_part_seq.max(runtime.guard.next_part_seq());
        next.validate_load()?;
        runtime
            .manifest
            .publish_durable(runtime.dir.clone(), next, &self.seam)
            .await?;

        // The empty generation is live; the old part files are unreachable.
        let paths: Vec<PathBuf> = removed
            .iter()
            .map(|part| runtime.dir.join(&part.part_name))
            .collect();
        let _ = spacestorage_storage::blocking::offload(
            &self.seam,
            "columnar_truncate_unlink",
            move || {
                for path in &paths {
                    let _ = std::fs::remove_file(path);
                    crate::index::skip::remove_sidecar(path);
                }
            },
        )
        .await;

        let event_time = logs::now_ms();
        for part in &removed {
            self.logs.record_part(PartLogRow::removed(
                event_time,
                info.database.clone(),
                info.name.clone(),
                part.part_name.clone(),
                part.partition_id.clone(),
                part.rows,
                part.bytes,
            ));
        }
        Ok(())
    }

    async fn flush_tables_for(&self, ids: &[Uuid]) -> Result<(), ColumnarError> {
        let lsn = self.wal.next_lsn().saturating_sub(1);
        for id in ids {
            let Some(descriptor) = self.catalog.by_id(*id) else {
                continue;
            };
            // A `View`/`MaterializedView` owns no parts: renaming it must not
            // create a directory or a manifest for it (`T192`/`T201`).
            if spacestorage_query::columnar_ir::is_virtual_engine(&descriptor.engine) {
                continue;
            }
            let runtime = self.runtime(&descriptor).await?;
            self.flush_table(&runtime, lsn).await?;
        }
        Ok(())
    }

    /// `T157`: whether `engine` keeps its rows only in memory (no WAL, no parts)
    /// and is therefore lost on restart.
    pub(crate) fn is_memory_engine(descriptor: &ColumnarTableInfo) -> bool {
        matches!(
            descriptor.engine.to_ascii_lowercase().as_str(),
            "memory" | "set" | "join" | "buffer"
        )
    }

    /// The `(database, table)` a `Buffer` flushes into.
    fn buffer_target(descriptor: &ColumnarTableInfo) -> Option<(String, String)> {
        let args = descriptor.engine_args();
        if args.len() < 2 || args[1].trim().is_empty() {
            return None;
        }
        Some((
            if args[0].trim().is_empty() {
                descriptor.database.clone()
            } else {
                args[0].clone()
            },
            args[1].clone(),
        ))
    }

    /// `T157`: append a finished insert into an in-memory engine. `Memory` and
    /// `Buffer` append; `Set` deduplicates the whole row; `Join` deduplicates on
    /// its key columns unless the strictness is `ALL`. Every byte is budgeted
    /// against `max_memtable_bytes` before the new set is published.
    pub(crate) async fn insert_memory(
        &self,
        runtime: &Arc<TableRuntime>,
        descriptor: &ColumnarTableInfo,
        columns: &BTreeMap<u16, Vec<LiteralValue>>,
        row_count: usize,
    ) -> Result<u64, ColumnarError> {
        if row_count == 0 {
            return Ok(0);
        }
        let engine = descriptor.engine.to_ascii_lowercase();
        let current = runtime.mem.lock().clone();
        let keep = match engine.as_str() {
            "set" => dedupe_rows(descriptor, current.as_deref(), columns, row_count, None),
            "join" => {
                let args = descriptor.engine_args();
                let strictness = args.first().map(|arg| arg.to_ascii_uppercase());
                let keys = if matches!(strictness.as_deref(), Some("ALL")) {
                    None
                } else {
                    Some(join_key_ordinals(descriptor, &args))
                };
                dedupe_rows(descriptor, current.as_deref(), columns, row_count, keys.as_deref())
            }
            _ => (0..row_count).collect(),
        };

        let mut next = current.as_deref().cloned().unwrap_or_default();
        let mut bytes = literal_bytes_dataset(&next);
        for ordinal in descriptor.columns.iter().map(|column| column.ordinal) {
            let source = columns.get(&ordinal).ok_or_else(|| {
                ColumnarError::bad_argument(
                    "insert_column",
                    format!("column ordinal {ordinal} was not decoded"),
                )
            })?;
            let values: Vec<LiteralValue> = keep.iter().map(|row| source[*row].clone()).collect();
            bytes += values.iter().map(crate::exec::literal_bytes).sum::<u64>();
            next.columns.entry(ordinal).or_default().extend(values);
            next.domains.insert(ordinal as usize, column_domain(descriptor, ordinal));
        }
        next.rows += keep.len();
        let limit = self.config.memtable.max_memtable_bytes;
        if limit > 0 && bytes > limit {
            return Err(ColumnarError::quota("memtable", bytes, limit));
        }
        *runtime.mem.lock() = Some(Arc::new(next));
        runtime.mem_bytes.store(bytes, Ordering::Relaxed);

        if engine == "buffer" {
            self.maybe_flush_buffer(runtime, descriptor, columns, row_count)
                .await?;
        }
        Ok(row_count as u64)
    }

    /// `Buffer`: when the configured `max_rows`/`max_bytes` is reached, append
    /// the buffered rows to the validated target and clear the buffer.
    async fn maybe_flush_buffer(
        &self,
        runtime: &Arc<TableRuntime>,
        descriptor: &ColumnarTableInfo,
        columns: &BTreeMap<u16, Vec<LiteralValue>>,
        row_count: usize,
    ) -> Result<(), ColumnarError> {
        let args = descriptor.engine_args();
        let max_rows = args.get(6).and_then(|arg| arg.parse::<u64>().ok()).unwrap_or(1_000_000);
        let max_bytes = args
            .get(8)
            .and_then(|arg| arg.parse::<u64>().ok())
            .unwrap_or(100 * 1024 * 1024);
        let buffered_rows = runtime.mem_bytes.load(Ordering::Relaxed);
        let rows = runtime.mem.lock().as_ref().map(|data| data.rows).unwrap_or(0);
        if (rows as u64) < max_rows && buffered_rows < max_bytes {
            return Ok(());
        }
        let Some((database, table)) = Self::buffer_target(descriptor) else {
            return Ok(());
        };
        let target = self
            .catalog
            .lookup(&descriptor.namespace, Some(&database), &table)?;
        let target_runtime = self.runtime(&target).await?;
        let buffered = runtime.mem.lock().clone();
        let Some(buffered) = buffered else {
            return Ok(());
        };
        let blocks = crate::exec::insert::build_blocks(&target, &buffered.columns, buffered.rows)?;
        let mut last = 0u64;
        for block in blocks {
            last = self.append_insert(&target_runtime, block).await?;
        }
        if last > 0 {
            self.flush_table(&target_runtime, last).await?;
        }
        *runtime.mem.lock() = None;
        runtime.mem_bytes.store(0, Ordering::Relaxed);
        let _ = (columns, row_count);
        Ok(())
    }

    /// `T155`: execute one `ALTER TABLE … UPDATE|DELETE|MATERIALIZE TTL`.
    ///
    /// The memtable is flushed first so the target set is every row at command
    /// time; the command id and the exact target names are durable before any
    /// part is rewritten.
    pub(crate) async fn execute_alter(
        &self,
        info: &ColumnarTableInfo,
        commands: &[spacestorage_query::relational::AlterOp],
        command_text: String,
        cancel: &CancelToken,
    ) -> Result<(), ColumnarError> {
        if cancel.is_cancelled() {
            return Err(ColumnarError::Cancelled);
        }
        let runtime = self.runtime(info).await?;
        let lsn = self.wal.next_lsn().saturating_sub(1);
        self.flush_table(&runtime, lsn).await?;
        if cancel.is_cancelled() {
            return Err(ColumnarError::Cancelled);
        }

        // `T171`: a schema change is its own durable path (an `AlterSchema`
        // record and an atomic part-set swap), not a row mutation.
        if commands
            .iter()
            .any(|command| matches!(command, spacestorage_query::relational::AlterOp::ModifyColumn { .. }))
        {
            return self.execute_modify_column(info, &runtime, commands, cancel).await;
        }

        // `T156`: `MATERIALIZE TTL` is an immediate TTL pass, not a row rewrite.
        if commands
            .iter()
            .any(|command| matches!(command, spacestorage_query::relational::AlterOp::MaterializeTtl))
        {
            crate::ttl::pass(self, &runtime, cancel).await?;
        }
        let data_commands: Vec<spacestorage_query::relational::AlterOp> = commands
            .iter()
            .filter(|command| !matches!(command, spacestorage_query::relational::AlterOp::MaterializeTtl))
            .cloned()
            .collect();
        if data_commands.is_empty() {
            return Ok(());
        }

        let _guard = runtime.flush_lock.lock().await;
        let current = runtime.manifest.pin();
        let partitions: Vec<String> = data_commands
            .iter()
            .filter_map(|command| match command {
                spacestorage_query::relational::AlterOp::Update { partition, .. }
                | spacestorage_query::relational::AlterOp::Delete { partition, .. } => {
                    partition.clone()
                }
                spacestorage_query::relational::AlterOp::MaterializeTtl => None,
                // Partition operations are executed by `partition_ops`, never by
                // the row-mutation path.
                spacestorage_query::relational::AlterOp::MovePartition { .. }
                | spacestorage_query::relational::AlterOp::DetachPartition { .. }
                | spacestorage_query::relational::AlterOp::DropPartition { .. }
                | spacestorage_query::relational::AlterOp::AttachPartition { .. }
                | spacestorage_query::relational::AlterOp::ReplacePartition { .. }
                | spacestorage_query::relational::AlterOp::FetchPartition { .. }
                | spacestorage_query::relational::AlterOp::ModifyColumn { .. }
                | spacestorage_query::relational::AlterOp::Projection { .. } => None,
            })
            .collect();
        let targets: Vec<String> = current
            .parts
            .iter()
            .filter(|part| {
                partitions.is_empty() || partitions.iter().any(|id| id == &part.partition_id)
            })
            .map(|part| part.part_name.clone())
            .collect();
        let command =
            crate::mutation::begin(self, info, &data_commands, command_text, targets).await?;
        crate::mutation::register(self, &command, info);
        crate::mutation::execute(self, &runtime, &command, &[], cancel).await
    }

    /// `T200`: apply one `ALTER TABLE … PROJECTION` command (`FR-CH-084`).
    ///
    /// `ADD` and `DROP` change the durable descriptor and republish it through
    /// the same catalog path every other DDL write uses. `MATERIALIZE` builds a
    /// real projection part for every live base part that lacks one, on the
    /// blocking pool and under one admission token (`FR-CH-238/241`); `CLEAR`
    /// deletes those files while keeping the declaration.
    pub(crate) async fn execute_projection_op(
        &self,
        info: &ColumnarTableInfo,
        command: &spacestorage_query::relational::AlterOp,
        cancel: &CancelToken,
    ) -> Result<(), ColumnarError> {
        use spacestorage_query::relational::ProjectionOp;

        let spacestorage_query::relational::AlterOp::Projection { action, name, def } = command
        else {
            return Ok(());
        };
        if cancel.is_cancelled() {
            return Err(ColumnarError::Cancelled);
        }
        let key = name.to_ascii_lowercase();
        let declared = info
            .projection_defs()
            .map_err(|error| ColumnarError::bad_argument("projection_definition", error.to_string()))?
            .into_iter()
            .find(|candidate| candidate.name.eq_ignore_ascii_case(&key));

        match action {
            ProjectionOp::Add => {
                let def = def.clone().ok_or_else(|| {
                    ColumnarError::bad_argument(
                        "projection",
                        format!("ADD PROJECTION {name} has no definition"),
                    )
                })?;
                if declared.is_some() {
                    return Err(ColumnarError::refused(
                        57,
                        "projection_already_exists",
                        name.clone(),
                    ));
                }
                let mut descriptor = info.clone();
                descriptor.set_projection_def(&def);
                self.append_create(&descriptor).await?;
                self.catalog().restore(&info.namespace, descriptor);
                Ok(())
            }
            ProjectionOp::Drop => {
                if declared.is_none() {
                    return Err(ColumnarError::bad_argument(
                        "projection",
                        format!("projection {name} does not exist on table {}", info.name),
                    ));
                }
                let mut descriptor = info.clone();
                descriptor.remove_projection(&key);
                self.append_create(&descriptor).await?;
                self.catalog().restore(&info.namespace, descriptor);
                let runtime = self.runtime(info).await?;
                let dir = runtime.dir.clone();
                let key = key.clone();
                spacestorage_storage::blocking::offload(
                    &self.seam,
                    "columnar_projection_drop",
                    move || crate::projection::remove_all(&dir, &key),
                )
                .await
                .map_err(|error| ColumnarError::Storage(error.to_string()))?;
                Ok(())
            }
            ProjectionOp::Clear => {
                if declared.is_none() {
                    return Err(ColumnarError::bad_argument(
                        "projection",
                        format!("projection {name} does not exist on table {}", info.name),
                    ));
                }
                let runtime = self.runtime(info).await?;
                let dir = runtime.dir.clone();
                let key = key.clone();
                spacestorage_storage::blocking::offload(
                    &self.seam,
                    "columnar_projection_clear",
                    move || crate::projection::remove_all(&dir, &key),
                )
                .await
                .map_err(|error| ColumnarError::Storage(error.to_string()))?;
                Ok(())
            }
            ProjectionOp::Materialize => {
                let def = declared.ok_or_else(|| {
                    ColumnarError::bad_argument(
                        "projection",
                        format!("projection {name} does not exist on table {}", info.name),
                    )
                })?;
                let runtime = self.runtime(info).await?;
                let manifest = runtime.manifest.pin();
                let dir = runtime.dir.clone();
                // The pending check is real filesystem state, so it belongs on
                // the blocking pool with the build it gates, not on a Tokio
                // worker. One admission token covers the whole build.
                let info = info.clone();
                let namespace = info.namespace.clone();
                let admission = self.admission().clone();
                let seam = self.seam.clone();
                let cancelled = cancel.clone();
                spacestorage_storage::blocking::offload(
                    &seam,
                    "columnar_projection_build",
                    move || -> Result<(), ColumnarError> {
                        let pending: Vec<_> = manifest
                            .parts
                            .iter()
                            .filter(|part| {
                                !crate::projection::part_path(&dir, &part.part_name, &def.name)
                                    .exists()
                            })
                            .cloned()
                            .collect();
                        if pending.is_empty() {
                            return Ok(());
                        }
                        let memory: u64 = pending.iter().map(|part| part.bytes).sum();
                        let _token = admission.try_acquire(&namespace, memory).map_err(|error| {
                            match error {
                                spacestorage_query::ExecError::Admission { current, max, .. } => {
                                    ColumnarError::quota("projection_build", current, max)
                                }
                                other => {
                                    ColumnarError::refused(241, "projection_build", other.to_string())
                                }
                            }
                        })?;
                        for part in pending {
                            if cancelled.is_cancelled() {
                                return Err(ColumnarError::Cancelled);
                            }
                            crate::projection::build_part(&dir, &part, &info, &def)?;
                        }
                        Ok(())
                    },
                )
                .await
                .map_err(|error| ColumnarError::Storage(error.to_string()))??;
                Ok(())
            }
        }
    }

    /// `T171`: apply `ALTER … MODIFY COLUMN` (`FR-CH-062`) as a durable schema
    /// change plus one atomic part-set rewrite.
    async fn execute_modify_column(
        &self,
        info: &ColumnarTableInfo,
        runtime: &Arc<TableRuntime>,
        commands: &[spacestorage_query::relational::AlterOp],
        cancel: &CancelToken,
    ) -> Result<(), ColumnarError> {
        let mut to = info.clone();
        let mut columns = Vec::new();
        for command in commands {
            let spacestorage_query::relational::AlterOp::ModifyColumn {
                column,
                from,
                to: target,
                codec,
            } = command
            else {
                continue;
            };
            let Some(definition) = to
                .columns
                .iter_mut()
                .find(|definition| definition.ordinal == column.ordinal)
            else {
                return Err(ColumnarError::bad_argument(
                    "modify_column",
                    format!("column ordinal {} is not in the descriptor", column.ordinal),
                ));
            };
            definition.domain = target.clone();
            // `Nullable` is derived from the column flag for the wire surfaces.
            definition.nullable = matches!(target, ValueDomain::Nullable { .. });
            definition.codec = codec.clone();
            columns.push((column.ordinal, from.clone(), target.clone()));
        }
        if columns.is_empty() {
            return Ok(());
        }
        to.schema_version = info.schema_version.saturating_add(1);
        to.create_query = crate::exec::ddl::render_create(&to);
        let change = crate::wal::AlterSchema {
            from: info.clone(),
            to: to.clone(),
            columns,
        };

        let _guard = runtime.flush_lock.lock().await;
        // Flush every acknowledged row so the rewrite covers the complete table.
        let lsn = self.wal.next_lsn().saturating_sub(1);
        self.flush_table_locked(runtime, lsn).await?;

        // Write the replacement parts as unreferenced orphans first. A value
        // that does not fit the new type is a named refusal and nothing durable
        // changes: no `AlterSchema` record is appended and the live generation
        // (catalog + manifest) stays exactly as it was.
        let prepared =
            crate::mutation::prepare_schema_rewrite(self, runtime, &change, cancel).await?;
        if crate::failpoint::hit(crate::failpoint::site::S19_SCHEMA_BEFORE_PUBLISH) {
            return Err(ColumnarError::Cancelled);
        }

        // Durable schema change now; a crash below is finished on boot.
        self.append_alter_schema(&change).await?;
        if crate::failpoint::hit(crate::failpoint::site::S18_SCHEMA_AFTER_RECORD_BEFORE_REWRITE) {
            return Err(ColumnarError::Cancelled);
        }
        crate::mutation::publish_schema_rewrite(self, runtime, &change, prepared).await?;
        if crate::failpoint::hit(
            crate::failpoint::site::S20_SCHEMA_AFTER_PUBLISH_BEFORE_CATALOG,
        ) {
            return Err(ColumnarError::Cancelled);
        }

        // The new part set is live; publish the matching descriptor to the
        // catalog and rebrand the runtime so `DESCRIBE`/`system.columns` see it.
        self.catalog.restore(&to.namespace, to.clone());
        let old = self.tables.lock().remove(&to.table_id);
        if let Some(old) = old {
            let rebranded = Arc::new(TableRuntime::rebranded(to, &old));
            self.insert_runtime(rebranded);
        }
        Ok(())
    }

    /// The live mutation rows for `system.mutations`.
    pub(crate) fn mutation_views(&self) -> Vec<MutationState> {
        self.mutations.lock().values().cloned().collect()
    }

    /// Append one insert block: budget reserve → `append_pending` →
    /// `flush_pending` (group-commit `fdatasync` on the blocking pool) →
    /// `await_durable` → memtable commit → ack.
    pub(crate) async fn append_insert(
        &self,
        runtime: &Arc<TableRuntime>,
        mut block: crate::wal::InsertBlock,
    ) -> Result<u64, ColumnarError> {
        // S0 is the statement-admission seam: nothing durable exists yet.
        if crate::failpoint::hit(crate::failpoint::site::S0_PARSE) {
            return Err(ColumnarError::Cancelled);
        }
        if crate::failpoint::hit(crate::failpoint::site::S1_APPEND) {
            return Err(ColumnarError::Cancelled);
        }
        let table_id = runtime.descriptor.table_id;
        let block_seq = runtime.guard.allocate_block_seq();
        block.block_seq = block_seq;
        let accounted = block.accounted_bytes();

        // Admission is charged before anything durable exists (S0). The guard
        // releases the charge on every error return (`T233`); only the final
        // commit keeps it.
        let admission = runtime.memtable.reserve(accounted)?;

        let started = Instant::now();
        let record = Ccp1Record {
            table_id,
            command_id: Uuid::now_v7(),
            lsn: 0,
            body: Ccp1Body::InsertBlock(block.clone()),
        };
        let pending = self
            .wal
            .append_pending(table_id, block_seq, WalRecordType::Put, record.encode(), None)
            .await?;
        let lsn = pending.lsn();

        if crate::failpoint::hit(crate::failpoint::site::S3_AFTER_FLUSH_BEFORE_DURABLE) {
            // Queued but never flushed: nothing is durable, so no ack.
            return Err(ColumnarError::Cancelled);
        }
        if crate::failpoint::hit(crate::failpoint::site::S2_PARTIAL_FLUSH) {
            return Err(ColumnarError::Cancelled);
        }
        self.wal.flush_pending().await?;
        pending.await_durable().await?;
        self.metrics.wal_append(
            &runtime.descriptor.namespace,
            &runtime.descriptor.name,
            "insert",
            started.elapsed().as_secs_f64(),
        );
        self.metrics.wal_bytes(
            &runtime.descriptor.namespace,
            &runtime.descriptor.name,
            "insert",
            accounted,
        );

        if crate::failpoint::hit(crate::failpoint::site::S4_AFTER_ACK_BEFORE_MEMTABLE) {
            // Durable but not acknowledged: recovery replays it on the next boot.
            return Err(ColumnarError::Cancelled);
        }

        admission.commit(MemBlock::from_insert(table_id, lsn, &block));
        Ok(lsn)
    }

    /// `T193`: one source block and every materialized-view target block it
    /// produced as a single durable `CCP1 InsertTransaction`.
    ///
    /// Every memtable admission is reserved *before* the WAL append, and one
    /// `fdatasync` covers the source and all targets. A failure before the ack
    /// therefore leaves neither side durable; recovery replays both or neither.
    pub(crate) async fn append_insert_transaction(
        &self,
        runtime: &Arc<TableRuntime>,
        block: crate::wal::InsertBlock,
        derived: Vec<(Arc<TableRuntime>, crate::wal::InsertBlock)>,
    ) -> Result<u64, ColumnarError> {
        if crate::failpoint::hit(crate::failpoint::site::S0_PARSE) {
            return Err(ColumnarError::Cancelled);
        }
        if crate::failpoint::hit(crate::failpoint::site::S1_APPEND) {
            return Err(ColumnarError::Cancelled);
        }
        let mut runtimes: Vec<Arc<TableRuntime>> = Vec::with_capacity(derived.len() + 1);
        runtimes.push(Arc::clone(runtime));
        let mut blocks: Vec<crate::wal::InsertBlock> = Vec::with_capacity(derived.len() + 1);
        blocks.push(block);
        for (target, target_block) in derived {
            runtimes.push(target);
            blocks.push(target_block);
        }
        for (runtime, block) in runtimes.iter().zip(blocks.iter_mut()) {
            block.block_seq = runtime.guard.allocate_block_seq();
        }

        // Admission is charged for every involved table before anything durable
        // exists. Dropping a reservation on an error return releases it.
        let mut admissions = Vec::with_capacity(runtimes.len());
        for (runtime, block) in runtimes.iter().zip(blocks.iter()) {
            admissions.push(runtime.memtable.reserve(block.accounted_bytes())?);
        }

        let source = blocks[0].clone();
        let derived_blocks: Vec<crate::wal::DerivedInsert> = blocks[1..]
            .iter()
            .enumerate()
            .map(|(index, block)| crate::wal::DerivedInsert {
                table_id: runtimes[index + 1].descriptor.table_id,
                block: block.clone(),
            })
            .collect();
        let record = Ccp1Record {
            table_id: runtime.descriptor.table_id,
            command_id: Uuid::now_v7(),
            lsn: 0,
            body: Ccp1Body::InsertTransaction(crate::wal::InsertTransaction {
                source,
                derived: derived_blocks,
            }),
        };
        let started = Instant::now();
        let pending = self
            .wal
            .append_pending(
                runtime.descriptor.table_id,
                blocks[0].block_seq,
                WalRecordType::Put,
                record.encode(),
                None,
            )
            .await?;
        let lsn = pending.lsn();

        if crate::failpoint::hit(crate::failpoint::site::S3_AFTER_FLUSH_BEFORE_DURABLE) {
            return Err(ColumnarError::Cancelled);
        }
        if crate::failpoint::hit(crate::failpoint::site::S2_PARTIAL_FLUSH) {
            return Err(ColumnarError::Cancelled);
        }
        self.wal.flush_pending().await?;
        pending.await_durable().await?;
        self.metrics.wal_append(
            &runtime.descriptor.namespace,
            &runtime.descriptor.name,
            "insert",
            started.elapsed().as_secs_f64(),
        );
        self.metrics.wal_bytes(
            &runtime.descriptor.namespace,
            &runtime.descriptor.name,
            "insert",
            blocks[0].accounted_bytes(),
        );

        if crate::failpoint::hit(crate::failpoint::site::S4_AFTER_ACK_BEFORE_MEMTABLE) {
            return Err(ColumnarError::Cancelled);
        }

        for (index, admission) in admissions.into_iter().enumerate() {
            let table_id = runtimes[index].descriptor.table_id;
            admission.commit(MemBlock::from_insert(table_id, lsn, &blocks[index]));
        }
        Ok(lsn)
    }

    // -- flush --------------------------------------------------------------

    /// Write every memtable block at or below `target_lsn` as durable parts and
    /// publish one manifest generation. The fsync/rename work runs on the
    /// blocking seam.
    pub(crate) async fn flush_table(
        &self,
        runtime: &Arc<TableRuntime>,
        target_lsn: u64,
    ) -> Result<(), ColumnarError> {
        let _guard = runtime.flush_lock.lock().await;
        self.flush_table_locked(runtime, target_lsn).await
    }

    /// [`Self::flush_table`] with the caller already holding `flush_lock`.
    /// Used by `TRUNCATE` so the flush and the published empty generation are
    /// one section a mutation/merge cannot interleave with.
    async fn flush_table_locked(
        &self,
        runtime: &Arc<TableRuntime>,
        target_lsn: u64,
    ) -> Result<(), ColumnarError> {
        // T247: the drain already moved the blocks out of the memtable, so the
        // flush owns them. Wrapping in `Arc` lets the blocking closure share
        // them instead of deep-cloning the whole memtable on this Tokio worker.
        let blocks: Vec<Arc<MemBlock>> = runtime
            .memtable
            .drain_at_or_below(target_lsn)
            .into_iter()
            .map(Arc::new)
            .collect();
        if blocks.is_empty() {
            runtime.memtable.advance_flushed_lsn(target_lsn);
            return Ok(());
        }
        match self.write_and_publish(runtime, &blocks, target_lsn).await {
            Ok(()) => {
                runtime.memtable.advance_flushed_lsn(target_lsn);
                self.metrics.memtable_bytes(
                    &runtime.descriptor.namespace,
                    &runtime.descriptor.name,
                    "flush",
                    runtime.memtable.bytes(),
                );
                Ok(())
            }
            Err(error) => {
                // Nothing became durable from this flush; put the blocks back so
                // a retry (or a later flush) can publish them. The drain already
                // removed their charge, so restore it too (`T233`). The closure
                // has returned by now, so the `Arc`s are uniquely owned on the
                // normal path; a clone is the fallback and never the hot path.
                for block in blocks {
                    runtime.memtable.insert_restored(
                        Arc::try_unwrap(block).unwrap_or_else(|shared| (*shared).clone()),
                    );
                }
                Err(error)
            }
        }
    }

    async fn write_and_publish(
        &self,
        runtime: &Arc<TableRuntime>,
        blocks: &[Arc<MemBlock>],
        target_lsn: u64,
    ) -> Result<(), ColumnarError> {
        let descriptor = &runtime.descriptor;
        let mut by_partition: BTreeMap<String, Vec<&Arc<MemBlock>>> = BTreeMap::new();
        for block in blocks {
            by_partition
                .entry(block.partition_id.clone())
                .or_default()
                .push(block);
        }
        let mut entries: Vec<ManifestPart> = Vec::new();
        let mut entry_durations: Vec<u64> = Vec::new();
        for (partition, group) in &by_partition {
            let seq = runtime.guard.allocate_part_seq();
            let part_name = part_name(partition, 0, seq);
            let path = runtime.dir.join(&part_name);
            let row_count: u32 = group.iter().map(|block| block.row_count).sum();
            let request = PartWriteRequest {
                table_id: descriptor.table_id,
                part_name: part_name.clone(),
                partition_id: partition.clone(),
                level: 0,
                seq,
                schema_version: descriptor.schema_version,
                flushed_lsn: group.iter().map(|block| block.lsn).max().unwrap_or(0),
                index_granularity: descriptor.index_granularity,
                key_columns: Vec::new(),
                row_count,
                columns: BTreeMap::new(),
                column_codecs: descriptor.column_codecs(),
                min_ts: group.iter().filter_map(|block| block.min_ts).min(),
                max_ts: group.iter().filter_map(|block| block.max_ts).max(),
            };
            // T243: the column assembly (decode/encode/DEFAULT materialization),
            // the part-directory creation and the part write are one blocking
            // unit. None of it may run on a Tokio worker (constitution II,
            // NFR-CH-002); `columnar_part_encode` records the closure's context.
            let seam = self.seam.clone();
            // T247: share the drained blocks with the closure. Cloning an `Arc`
            // is cheap and moves no memtable bytes; the clone happens here, not
            // a `MemBlock` deep copy, so the request's Tokio worker does not
            // duplicate up to `max_memtable` bytes on a flushing INSERT.
            let owned_group: Vec<Arc<MemBlock>> =
                group.iter().map(|block| Arc::clone(*block)).collect();
            let part_descriptor = descriptor.clone();
            // `025` W7 `T219`: an encrypted table's part is sealed with the
            // node cipher; a cleartext table carries `None`.
            let part_cipher = self.cipher_for(descriptor);
            // Read the declaration from the live catalog, not the cached runtime
            // descriptor: `CREATE INDEX` updates the catalog and must affect the
            // very next flush without rebuilding the runtime.
            let part_skip_specs = self
                .catalog
                .by_id(descriptor.table_id)
                .and_then(|info| crate::index::skip::specs(&info).ok())
                .unwrap_or_default();
            let started = Instant::now();
            let meta = spacestorage_storage::blocking::offload(
                &self.seam,
                "columnar_part_write",
                move || -> Result<crate::part::PartMeta, ColumnarError> {
                    seam.record_site("columnar_part_encode");
                    let mut columns: BTreeMap<u16, Vec<LiteralValue>> = BTreeMap::new();
                    for block in &owned_group {
                        for (ordinal, column) in &block.columns {
                            let values = decode_column_data(
                                &column.domain,
                                &column.plain,
                                column.nulls.as_deref(),
                                block.row_count as usize,
                            )?;
                            columns.entry(*ordinal).or_default().extend(values);
                        }
                    }
                    let mut encoded = BTreeMap::new();
                    for column in &part_descriptor.columns {
                        let values = columns.get(&column.ordinal).cloned().unwrap_or_default();
                        let values = if values.len() < row_count as usize {
                            vec![
                                default_value(column.domain.clone(), column.default.as_deref())?;
                                row_count as usize
                            ]
                        } else {
                            values
                        };
                        encoded.insert(
                            column.ordinal,
                            {
                                let data = encode_column_data(&column.domain, &values)?;
                                BlockColumn {
                                    column_id: column.ordinal,
                                    domain: column.domain.clone(),
                                    plain: data.plain,
                                    nulls: data.nulls,
                                }
                            },
                        );
                    }
                    let mut request = request;
                    request.columns = encoded;
                    request.key_columns = if part_descriptor.order_by.is_empty() {
                        Vec::new()
                    } else {
                        order_by_ordinals(&part_descriptor)?
                    };
                    if let Some(parent) = path.parent() {
                        seam.record_site("columnar_part_dir");
                        std::fs::create_dir_all(parent)?;
                    }
                    write_part_with_specs(
                        &path,
                        &request,
                        &PartWriterConfig {
                            cipher: part_cipher,
                            ..Default::default()
                        },
                        &part_skip_specs,
                    )
                },
            )
            .await
            .map_err(|error| ColumnarError::Storage(error.to_string()))??;
            self.metrics.part_write(
                &descriptor.namespace,
                &descriptor.name,
                "flush",
                started.elapsed().as_secs_f64(),
            );
            // S6: the part is durable but the manifest does not list it yet.
            if crate::failpoint::hit(crate::failpoint::site::S6_PART_FSYNC_BEFORE_MANIFEST) {
                return Err(ColumnarError::Cancelled);
            }
            entries.push(ManifestPart {
                part_name,
                partition_id: partition.clone(),
                level: meta.level,
                seq: meta.seq,
                rows: meta.rows,
                bytes: meta.bytes,
                min_key: meta.min_key,
                max_key: meta.max_key,
                min_ts: meta.min_ts,
                max_ts: meta.max_ts,
                flushed_lsn: meta.flushed_lsn,
                footer_crc32: meta.footer_crc32,
            });
            entry_durations.push(started.elapsed().as_millis() as u64);
        }

        let current = runtime.manifest.pin();
        let mut next = (*current).clone();
        next.generation = current.generation + 1;
        next.next_part_seq = runtime.guard.next_part_seq();
        next.next_block_seq = next
            .next_block_seq
            .max(blocks.iter().map(|block| block.block_seq + 1).max().unwrap_or(0));
        next.parts.extend(entries.iter().cloned());
        next.flushed_lsn = next
            .flushed_lsn
            .max(next.parts.iter().map(|part| part.flushed_lsn).max().unwrap_or(0))
            .max(target_lsn);
        next.sort();
        next.validate_load()?;

        let publication = crate::manifest::FlushPublication::new(
            Arc::clone(&runtime.manifest),
            Arc::new(NoopObserver),
        )
        .with_storage(runtime.dir.clone(), self.seam.clone());
        publication
            .publish(next, target_lsn, &runtime.memtable)
            .await?;
        // T158: the parts are live. `system.part_log` records the NewPart events
        // only after the manifest that makes them readable is published.
        let event_time = logs::now_ms();
        for (entry, duration) in entries.iter().zip(entry_durations) {
            self.logs.record_part(PartLogRow::new_part(
                event_time,
                duration,
                descriptor.database.clone(),
                descriptor.name.clone(),
                entry.part_name.clone(),
                entry.partition_id.clone(),
                entry.rows,
                entry.bytes,
            ));
        }
        // S8: the new manifest generation is live but the memtable has not been
        // dropped yet. Recovery must replay above the published watermark once.
        if crate::failpoint::hit(crate::failpoint::site::S8_MANIFEST_SWAP_BEFORE_MEMTABLE_DROP) {
            return Err(ColumnarError::Cancelled);
        }
        Ok(())
    }

    /// Flush everything currently in the table's memtable.
    ///
    /// `database` is the table's own database, not the tenant namespace: a
    /// tenant may hold several databases (`demo`, `analytics`, …), and
    /// resolving with `None` would look in `default` and answer `60` for a real
    /// table (`T208` partition actions outside `default`).
    pub async fn flush(
        &self,
        namespace: &str,
        database: Option<&str>,
        table: &str,
    ) -> Result<(), ColumnarError> {
        let info = self.catalog.lookup(namespace, database, table)?;
        let runtime = self.runtime(&info).await?;
        let lsn = self.wal.next_lsn().saturating_sub(1);
        self.flush_table(&runtime, lsn).await
    }

    /// Run at most one merge for a table (§3.2/S9–S12).
    ///
    /// Returns `false` when the policy has no job. On a crash the durable
    /// `MergeCommit` (S11) plus the still-present inputs make recovery publish
    /// the output exactly once; deleting the inputs is the last step (S12).
    pub async fn merge_once(&self, namespace: &str, table: &str) -> Result<bool, ColumnarError> {
        self.merge_once_in(namespace, None, table).await
    }

    /// [`Self::merge_once`] for a table inside an explicit database. The
    /// scheduler has the descriptor's database and must not resolve a
    /// non-`default` table by name alone.
    pub(crate) async fn merge_once_in(
        &self,
        namespace: &str,
        database: Option<&str>,
        table: &str,
    ) -> Result<bool, ColumnarError> {
        let info = self.catalog.lookup(namespace, database, table)?;
        let runtime = self.runtime(&info).await?;
        // `T257`: a merge and a truncate are mutually exclusive. Holding the DDL
        // lock here makes an in-flight merge either finish before the truncate
        // publishes its empty generation or observe the empty manifest after.
        let _guard = self.ddl_lock.lock().await;
        // `T155`: never rewrite an input while a mutation owns it.
        if runtime.active_mutation.load(Ordering::SeqCst) {
            return Ok(false);
        }
        // `025` W7 `T219` (FR-CH-258): the runbook pause switch stalls every
        // merge, including one the policy would otherwise run now.
        if self.modes.merges_paused() {
            return Ok(false);
        }
        // `T157`: the log family has no background merge at all.
        if info.order_by.is_empty() {
            return Ok(false);
        }
        let current = runtime.manifest.pin();
        let job = match crate::merge::select_merge(&current.parts, &self.config.merge) {
            Some(job) => job,
            // A folding engine compacts a single level-0 part even before the
            // policy threshold is reached; the merge is what applies its rule.
            None => match crate::merge::forced_engine_merge(&current.parts, &info.engine) {
                Some(job) => job,
                None => return Ok(false),
            },
        };
        let part_name = part_name(&job.output_partition, job.output_level, job.output_seq);
        let output_path = runtime.dir.join(&part_name);
        // `025` T104/T266: the merge is visible in `system.merges` for exactly
        // as long as the job runs. The guard removes the row on success, on a
        // `S10`–`S12` cancellation and on any `?` error.
        let job_id = Uuid::now_v7();
        let _live = LiveMergeGuard {
            engine: self,
            job_id,
        };
        self.merge_started(
            job_id,
            MergeView {
                job_id,
                database: info.database.clone(),
                table: info.name.clone(),
                elapsed: 0.0,
                progress: 0.0,
                num_parts: job.inputs.len() as u64,
                source_part_names: job
                    .inputs
                    .iter()
                    .map(|part| part.part_name.clone())
                    .collect(),
                result_part_name: part_name.clone(),
                memory_usage: 0,
            },
        );
        let domains: Vec<ValueDomain> = info.columns.iter().map(|column| column.domain.clone()).collect();
        let spec = crate::merge::MergeSpec {
            table_id: info.table_id,
            part_name: part_name.clone(),
            partition_id: job.output_partition.clone(),
            level: job.output_level,
            seq: job.output_seq,
            schema_version: info.schema_version,
            flushed_lsn: current.flushed_lsn,
            index_granularity: info.index_granularity,
            key_columns: order_by_ordinals(&info)?,
            engine: info.engine.clone(),
            engine_args: info.engine_args(),
            column_ordinals: info
                .columns
                .iter()
                .map(|column| (column.name.clone(), column.ordinal))
                .collect(),
            domains,
            column_codecs: info.column_codecs(),
            max_block_bytes: PartWriterConfig::default().max_block_bytes,
            skip_specs: crate::index::skip::specs(&info).unwrap_or_default(),
            cipher: self.cipher_for(&info),
        };
        let inputs: Vec<PathBuf> = job
            .inputs
            .iter()
            .map(|part| runtime.dir.join(&part.part_name))
            .collect();
        let merge_started = Instant::now();
        let meta = crate::merge::merge_parts_blocking(
            &self.seam,
            inputs,
            output_path,
            spec,
            CancellationToken::new(),
        )
        .await?;
        let merge_duration_ms = merge_started.elapsed().as_millis() as u64;

        // `T157`: the engine folded every row away. There is no output part;
        // publish the input removal directly. A crash before the publish leaves
        // the inputs intact and the merge is planned again.
        let Some(meta) = meta else {
            let names: BTreeSet<&str> = job
                .inputs
                .iter()
                .map(|part| part.part_name.as_str())
                .collect();
            let mut next = (*current).clone();
            next.parts.retain(|part| !names.contains(part.part_name.as_str()));
            next.generation = current.generation + 1;
            next.next_part_seq = next.next_part_seq.max(runtime.guard.next_part_seq());
            next.validate_load()?;
            runtime
                .manifest
                .publish_durable(runtime.dir.clone(), next, &self.seam)
                .await?;
            let input_paths: Vec<PathBuf> = job
                .inputs
                .iter()
                .map(|input| runtime.dir.join(&input.part_name))
                .collect();
            let _ = spacestorage_storage::blocking::offload(
                &self.seam,
                "columnar_merge_unlink",
                move || {
                    for path in &input_paths {
                        let _ = std::fs::remove_file(path);
                        crate::index::skip::remove_sidecar(path);
                    }
                },
            )
            .await;
            return Ok(true);
        };

        // S10: the merge output is durable but no commit record exists yet.
        if crate::failpoint::hit(crate::failpoint::site::S10_MERGE_FSYNC_BEFORE_COMMIT) {
            return Err(ColumnarError::Cancelled);
        }

        let commit = crate::wal::MergeCommit {
            job_id,
            output_part_name: part_name.clone(),
            output_partition: job.output_partition.clone(),
            output_level: job.output_level,
            output_seq: job.output_seq,
            output_rows: meta.rows,
            output_bytes: meta.bytes,
            output_footer_crc32: meta.footer_crc32,
            output_flushed_lsn: current.flushed_lsn,
            inputs: job
                .inputs
                .iter()
                .map(|part| part.part_name.clone())
                .collect(),
        };
        let record = Ccp1Record {
            table_id: info.table_id,
            command_id: Uuid::now_v7(),
            lsn: 0,
            body: Ccp1Body::MergeCommit(commit),
        };
        let pending = self
            .wal
            .append_pending(info.table_id, 0, WalRecordType::Put, record.encode(), None)
            .await?;
        self.wal.flush_pending().await?;
        pending.await_durable().await?;

        // S11: the commit is durable but the manifest still lists the inputs.
        if crate::failpoint::hit(crate::failpoint::site::S11_AFTER_COMMIT_BEFORE_PUBLISH) {
            return Err(ColumnarError::Cancelled);
        }

        let next = crate::merge::plan_merge_publication(&current, &job, &meta)?;
        runtime
            .manifest
            .publish_durable(runtime.dir.clone(), next, &self.seam)
            .await?;
        // T158: the merged output is live.
        self.logs.record_part(PartLogRow::merge(
            logs::now_ms(),
            merge_duration_ms,
            info.database.clone(),
            info.name.clone(),
            part_name.clone(),
            job.output_partition.clone(),
            meta.rows,
            meta.bytes,
            job.inputs
                .iter()
                .map(|part| part.part_name.clone())
                .collect(),
        ));

        // S12: the output is live but the input files have not been deleted.
        if crate::failpoint::hit(crate::failpoint::site::S12_AFTER_PUBLISH_BEFORE_INPUT_DELETE) {
            return Err(ColumnarError::Cancelled);
        }

        // T243: deleting the merge inputs is blocking IO; the seam owns it.
        let input_paths: Vec<PathBuf> = job
            .inputs
            .iter()
            .map(|input| runtime.dir.join(&input.part_name))
            .collect();
        let _ = spacestorage_storage::blocking::offload(
            &self.seam,
            "columnar_merge_unlink",
            move || {
                for path in &input_paths {
                    let _ = std::fs::remove_file(path);
                }
            },
        )
        .await;
        // T158: the merge inputs are gone from disk and from the manifest.
        let event_time = logs::now_ms();
        for input in &job.inputs {
            self.logs.record_part(PartLogRow::removed(
                event_time,
                info.database.clone(),
                info.name.clone(),
                input.part_name.clone(),
                input.partition_id.clone(),
                input.rows,
                input.bytes,
            ));
        }
        Ok(true)
    }

    /// `025` W5: an immutable snapshot of every loaded dictionary for one
    /// statement. Cloning the map is cheap (the entries are `Arc`s) and a
    /// concurrent refresh replaces one entry, never mutates a loaded one.
    pub fn dictionary_snapshot(&self) -> Arc<crate::dictionary::DictionarySnapshot> {
        Arc::new(self.dictionaries.read().clone())
    }

    /// `025` W5 (`FR-CH-157`): the one durable refresh path for a schedule-
    /// driven materialized view. It runs the stored plan through the shared
    /// planner/executor (and therefore admission/accounting), then replaces the
    /// target's part set atomically. A second concurrent refresh of the same
    /// view is refused by name rather than overlapping.
    pub async fn refresh_materialized_view(
        &self,
        namespace: &str,
        database: Option<&str>,
        name: &str,
    ) -> Result<u64, ColumnarError> {
        let info = self.catalog.lookup(namespace, database, name)?;
        let Some(seconds) = info.mv_refresh_seconds() else {
            return Err(ColumnarError::not_implemented(
                "materialized_view_refresh",
                format!("materialized view {name} has no REFRESH EVERY schedule"),
            ));
        };
        if !spacestorage_query::columnar_ir::is_materialized_view_engine(&info.engine) {
            return Err(ColumnarError::not_implemented(
                "materialized_view_refresh",
                format!("{name} is not a materialized view"),
            ));
        }
        let guard = self.begin_refresh(info.table_id, "materialized view", name)?;
        let started = Instant::now();
        let attempt = logs::now_ms() as i64;
        let mut running = info.clone();
        let mut status = running.mv_status();
        status.last_attempt_ms = Some(attempt);
        running
            .set_mv_status(&status)
            .map_err(|error| ColumnarError::Storage(error.to_string()))?;
        self.catalog.restore(namespace, running);

        let outcome = self.refresh_view_once(namespace, &info).await;
        let elapsed_ms = started.elapsed().as_millis() as u64;
        let mut latest = self
            .catalog
            .lookup(namespace, Some(&info.database), &info.name)
            .unwrap_or_else(|_| info.clone());
        let mut status = latest.mv_status();
        status.last_attempt_ms = Some(attempt);
        status.elapsed_ms = elapsed_ms;
        match &outcome {
            Ok(rows) => {
                status.last_success_ms = Some(logs::now_ms() as i64);
                status.rows_written = *rows;
                status.last_error = None;
            }
            Err(error) => {
                status.last_error = Some(error.to_string());
            }
        }
        latest
            .set_mv_status(&status)
            .map_err(|error| ColumnarError::Storage(error.to_string()))?;
        self.append_create(&latest).await?;
        self.catalog.restore(namespace, latest);
        let _ = seconds;
        drop(guard);
        outcome.map_err(|error| {
            ColumnarError::refused(
                error.code(),
                "refresh_failed",
                format!("materialized view {name} refresh failed: {error}"),
            )
        })
    }

    async fn refresh_view_once(
        &self,
        namespace: &str,
        info: &ColumnarTableInfo,
    ) -> Result<u64, ColumnarError> {
        let target_name = info.mv_target().ok_or_else(|| {
            ColumnarError::not_implemented(
                "materialized_view_target",
                format!("materialized view {} has no TO target", info.name),
            )
        })?;
        let (target_database, target_table) = crate::exec::insert::split_qualified(target_name);
        let target = self
            .catalog
            .lookup(namespace, Some(target_database), target_table)?;
        let source_name = info.mv_source().ok_or_else(|| {
            ColumnarError::not_implemented(
                "materialized_view_source",
                format!("materialized view {} has no source", info.name),
            )
        })?;
        let (source_database, source_table) = crate::exec::insert::split_qualified(source_name);
        let raw = info.mv_plan().ok_or_else(|| {
            ColumnarError::not_implemented(
                "materialized_view_plan",
                format!("materialized view {} has no lowered refresh plan", info.name),
            )
        })?;
        let root: RelationalNode = serde_json::from_str(raw).map_err(|error| {
            ColumnarError::not_implemented(
                "materialized_view_plan",
                format!("materialized view {} has an invalid stored plan: {error}", info.name),
            )
        })?;
        let plan = RelationalPlan {
            ir_version: spacestorage_query::relational::IR_VERSION,
            namespace: namespace.to_string(),
            database: Some(source_database.to_string()),
            table: source_table.to_string(),
            root,
            read_consistency: spacestorage_query::columnar_ir::ReadConsistency::Local,
            settings: BTreeMap::new(),
        };
        let result = self
            .execute_relational(namespace, plan, CancelToken::new())
            .await
            .map_err(|error| ColumnarError::Storage(error.to_string()))?;
        let mut columns: BTreeMap<u16, Vec<LiteralValue>> = BTreeMap::new();
        for batch in &result.batches {
            for (position, column) in batch.columns.iter().enumerate() {
                let Some(meta) = result.schema.get(position) else {
                    continue;
                };
                let Some(target_column) = target.columns.get(position) else {
                    return Err(ColumnarError::not_implemented(
                        "materialized_view_refresh",
                        format!(
                            "materialized view {} produced more columns than target {}",
                            info.name, target.name
                        ),
                    ));
                };
                let values = decode_column_data(
                    &meta.domain,
                    &column.plain,
                    column.nulls.as_deref(),
                    batch.rows as usize,
                )?;
                columns
                    .entry(target_column.ordinal)
                    .or_default()
                    .extend(values);
            }
        }
        let runtime = self.runtime(&target).await?;
        self.publish_replacement(&runtime, &columns, result.rows as usize)
            .await?;
        Ok(result.rows)
    }

    /// `025` W5 (`FR-CH-163/218`): the durable dictionary refresh path. It
    /// reads the declared source through the ordinary part reader, builds a
    /// complete new snapshot and publishes it as the dictionary's only part set.
    /// A failure records the error and keeps the previous snapshot; the status
    /// never reports a failed load as fresh.
    pub async fn refresh_dictionary(
        &self,
        namespace: &str,
        database: Option<&str>,
        name: &str,
    ) -> Result<u64, ColumnarError> {
        let info = self.catalog.lookup(namespace, database, name)?;
        if !spacestorage_query::columnar_ir::is_dictionary_engine(&info.engine) {
            return Err(ColumnarError::not_implemented(
                "dictionary_refresh",
                format!("{name} is not a dictionary"),
            ));
        }
        let guard = self.begin_refresh(info.table_id, "dictionary", name)?;
        let attempt = logs::now_ms() as i64;
        let outcome = self.refresh_dictionary_once(namespace, &info).await;
        let mut latest = self
            .catalog
            .lookup(namespace, Some(&info.database), &info.name)
            .unwrap_or_else(|_| info.clone());
        let mut status = latest.dictionary_status();
        status.last_attempt_ms = Some(attempt);
        match outcome {
            Ok((rows, snapshot)) => {
                if crate::failpoint::hit(
                    crate::failpoint::site::S23_DICTIONARY_AFTER_PUBLISH_BEFORE_STATUS,
                ) {
                    // The new part set is published; the durable status still
                    // describes the previous load. Boot rebuilds the snapshot
                    // from the published parts, so the live counts stay true.
                    return Err(ColumnarError::Cancelled);
                }
                status.last_success_ms = Some(logs::now_ms() as i64);
                status.elements = rows;
                status.last_error = None;
                self.dictionaries
                    .write()
                    .insert(info.table_id, Arc::new(snapshot));
                latest
                    .set_dictionary_status(&status)
                    .map_err(|error| ColumnarError::Storage(error.to_string()))?;
                self.append_create(&latest).await?;
                self.catalog.restore(namespace, latest);
                drop(guard);
                Ok(rows)
            }
            Err(error) => {
                status.last_error = Some(error.to_string());
                latest
                    .set_dictionary_status(&status)
                    .map_err(|error| ColumnarError::Storage(error.to_string()))?;
                self.append_create(&latest).await?;
                self.catalog.restore(namespace, latest);
                drop(guard);
                Err(error)
            }
        }
    }

    async fn refresh_dictionary_once(
        &self,
        namespace: &str,
        info: &ColumnarTableInfo,
    ) -> Result<(u64, crate::dictionary::DictionaryRuntime), ColumnarError> {
        let definition = info.dictionary_definition().ok_or_else(|| {
            ColumnarError::not_implemented(
                "dictionary_definition",
                format!("dictionary {} has no stored definition", info.name),
            )
        })?;
        let source = self.catalog.lookup(
            namespace,
            Some(&definition.source.database),
            &definition.source.table,
        )?;
        if spacestorage_query::columnar_ir::is_virtual_engine(&source.engine)
            || spacestorage_query::columnar_ir::is_dictionary_engine(&source.engine)
        {
            return Err(ColumnarError::not_implemented(
                "dictionary_source",
                format!("dictionary source {} is a {}", source.name, source.engine),
            ));
        }
        let source_runtime = self.runtime(&source).await?;
        let manifest = (*source_runtime.manifest.pin()).clone();
        let dir = source_runtime.dir.clone();
        let dict_info = info.clone();
        let dict_runtime = self.runtime(info).await?;
        let source_info = source.clone();
        let seam = self.seam.clone();
        let (snapshot, columns, rows) = spacestorage_storage::blocking::offload(
            &seam,
            "columnar_dictionary_load",
            move || -> Result<_, ColumnarError> {
                let domains = crate::mutation::domain_index(&source_info);
                let mut source_columns: BTreeMap<u16, Vec<LiteralValue>> = BTreeMap::new();
                for part in &manifest.parts {
                    let reader =
                        crate::part::reader::PartReader::open(&dir.join(&part.part_name))?;
                    for batch in reader.read_all(&domains, None)? {
                        for column in batch.columns {
                            let values = decode_column_data(
                                &column.domain,
                                &column.plain,
                                column.nulls.as_deref(),
                                batch.rows as usize,
                            )?;
                            source_columns
                                .entry(column.ordinal)
                                .or_default()
                                .extend(values);
                        }
                    }
                }
                let mut columns: BTreeMap<u16, Vec<LiteralValue>> = BTreeMap::new();
                for column in &dict_info.columns {
                    let ordinal = source_info
                        .columns
                        .iter()
                        .find(|candidate| {
                            candidate.name.eq_ignore_ascii_case(&column.name)
                        })
                        .map(|candidate| candidate.ordinal)
                        .ok_or_else(|| {
                            ColumnarError::not_implemented(
                                "dictionary_source",
                                format!(
                                    "dictionary {} attribute {} is not in source {}",
                                    dict_info.name, column.name, source_info.name
                                ),
                            )
                        })?;
                    columns.insert(
                        column.ordinal,
                        source_columns.get(&ordinal).cloned().unwrap_or_default(),
                    );
                }
                let snapshot =
                    crate::dictionary::DictionaryRuntime::from_columns(
                        &dict_info,
                        &definition,
                        &columns,
                    )?;
                let rows = snapshot.len() as u64;
                Ok((snapshot, columns, rows))
            },
        )
        .await
        .map_err(ColumnarError::from)??;
        self.publish_replacement(&dict_runtime, &columns, rows as usize)
            .await?;
        Ok((rows, snapshot))
    }

    /// Mark one durable object as being refreshed. A second concurrent refresh
    /// of the same object refuses by name (`FR-CH-157`).
    fn begin_refresh(
        &self,
        table_id: Uuid,
        kind: &str,
        name: &str,
    ) -> Result<RefreshGuard<'_>, ColumnarError> {
        if !self.refreshing.lock().insert(table_id) {
            return Err(ColumnarError::not_implemented(
                "refresh_in_flight",
                format!("{kind} {name} is already being refreshed"),
            ));
        }
        Ok(RefreshGuard {
            engine: self,
            table_id,
        })
    }

    /// Publish `columns` as the table's complete part set, replacing every old
    /// part. The new manifest lists only the new parts; old files are removed
    /// after the swap. An empty result publishes an empty part set.
    pub(crate) async fn publish_replacement(
        &self,
        runtime: &Arc<TableRuntime>,
        columns: &BTreeMap<u16, Vec<LiteralValue>>,
        row_count: usize,
    ) -> Result<(), ColumnarError> {
        let descriptor = runtime.descriptor.clone();
        let current = (*runtime.manifest.pin()).clone();
        let mut entries = Vec::new();
        if row_count > 0 {
            let seq = runtime.guard.allocate_part_seq();
            let name = part_name("all", 0, seq);
            let path = runtime.dir.join(&name);
            let owned = columns.clone();
            let write_descriptor = descriptor.clone();
            let write_cipher = self.cipher_for(&descriptor);
            let seam = self.seam.clone();
            let request = PartWriteRequest {
                table_id: descriptor.table_id,
                part_name: name.clone(),
                partition_id: "all".into(),
                level: 0,
                seq,
                schema_version: descriptor.schema_version,
                flushed_lsn: current.flushed_lsn,
                index_granularity: descriptor.index_granularity,
                key_columns: Vec::new(),
                row_count: row_count as u32,
                columns: BTreeMap::new(),
                column_codecs: descriptor.column_codecs(),
                min_ts: None,
                max_ts: None,
            };
            let meta = spacestorage_storage::blocking::offload(
                &seam,
                "columnar_dictionary_part",
                move || -> Result<crate::part::PartMeta, ColumnarError> {
                    let mut encoded = BTreeMap::new();
                    for column in &write_descriptor.columns {
                        let values = owned.get(&column.ordinal).cloned().unwrap_or_default();
                        if values.len() != row_count {
                            return Err(ColumnarError::bad_argument(
                                "dictionary_part",
                                format!(
                                    "column {} has {} rows but the snapshot has {row_count}",
                                    column.name,
                                    values.len()
                                ),
                            ));
                        }
                        let data = encode_column_data(&column.domain, &values)?;
                        encoded.insert(
                            column.ordinal,
                            BlockColumn {
                                column_id: column.ordinal,
                                domain: column.domain.clone(),
                                plain: data.plain,
                                nulls: data.nulls,
                            },
                        );
                    }
                    let mut request = request;
                    request.columns = encoded;
                    if let Some(parent) = path.parent() {
                        std::fs::create_dir_all(parent)?;
                    }
                    write_part_with(
                        &path,
                        &request,
                        &PartWriterConfig {
                            cipher: write_cipher,
                            ..Default::default()
                        },
                    )
                },
            )
            .await
            .map_err(|error| ColumnarError::Storage(error.to_string()))??;
            entries.push(ManifestPart {
                part_name: name,
                partition_id: "all".into(),
                level: meta.level,
                seq: meta.seq,
                rows: meta.rows,
                bytes: meta.bytes,
                min_key: meta.min_key,
                max_key: meta.max_key,
                min_ts: meta.min_ts,
                max_ts: meta.max_ts,
                flushed_lsn: meta.flushed_lsn,
                footer_crc32: meta.footer_crc32,
            });
        }
        let mut next = current.clone();
        next.generation = current.generation + 1;
        next.next_part_seq = runtime.guard.next_part_seq();
        next.parts = entries;
        next.sort();
        next.validate_load()?;
        let publication = crate::manifest::FlushPublication::new(
            Arc::clone(&runtime.manifest),
            Arc::new(NoopObserver),
        )
        .with_storage(runtime.dir.clone(), self.seam.clone());
        publication
            .publish(next, current.flushed_lsn, &runtime.memtable)
            .await?;
        let stale: Vec<String> = current
            .parts
            .iter()
            .map(|part| part.part_name.clone())
            .collect();
        if !stale.is_empty() {
            let dir = runtime.dir.clone();
            let seam = self.seam.clone();
            let _ = spacestorage_storage::blocking::offload(
                &seam,
                "columnar_dictionary_unlink",
                move || {
                    for name in stale {
                        let path = dir.join(name);
                        let _ = std::fs::remove_file(&path);
                        crate::index::skip::remove_sidecar(&path);
                    }
                },
            )
            .await;
        }
        Ok(())
    }

    /// One scheduler pass over every due dictionary and refreshable view. The
    /// existing bounded scheduler calls this; no new thread pool is created.
    async fn refresh_due(&self) {
        let now = logs::now_ms();
        for namespace in self.catalog.namespaces() {
            for info in self.catalog.list(&namespace) {
                if spacestorage_query::columnar_ir::is_dictionary_engine(&info.engine) {
                    let Some(definition) = info.dictionary_definition() else {
                        continue;
                    };
                    let Some(interval) = definition.lifetime.refresh_interval() else {
                        continue;
                    };
                    let due = info
                        .dictionary_status()
                        .last_attempt_ms
                        .map(|last| (now as i64).saturating_sub(last) >= interval.as_millis() as i64)
                        .unwrap_or(true);
                    if due && !self.refreshing.lock().contains(&info.table_id) {
                        let _ = self
                            .refresh_dictionary(&namespace, Some(&info.database), &info.name)
                            .await;
                    }
                } else if spacestorage_query::columnar_ir::is_materialized_view_engine(
                    &info.engine,
                ) {
                    let Some(seconds) = info.mv_refresh_seconds() else {
                        continue;
                    };
                    let due = info
                        .mv_status()
                        .last_attempt_ms
                        .map(|last| (now as i64).saturating_sub(last) >= (seconds as i64) * 1000)
                        .unwrap_or(true);
                    if due && !self.refreshing.lock().contains(&info.table_id) {
                        let _ = self
                            .refresh_materialized_view(
                                &namespace,
                                Some(&info.database),
                                &info.name,
                            )
                            .await;
                    }
                }
            }
        }
    }

    /// The live system input for this tenant.
    pub(crate) fn system_input(&self, namespace: &str) -> SystemInput {
        let infos = self.catalog.list(namespace);
        let mut tables = Vec::with_capacity(infos.len());
        let mut dictionaries = Vec::new();
        let mut view_refreshes = Vec::new();
        for info in infos {
            let (manifest, quarantined) = match self.tables.lock().get(&info.table_id).cloned() {
                Some(runtime) => (
                    Some((*runtime.manifest.pin()).clone()),
                    runtime.quarantined.lock().clone(),
                ),
                None => (None, Vec::new()),
            };
            if spacestorage_query::columnar_ir::is_dictionary_engine(&info.engine) {
                if let Some(definition) = info.dictionary_definition() {
                    let status = info.dictionary_status();
                    // `T213`: the element count is the **live** snapshot, not the
                    // stored status. A crash between publishing a refresh and
                    // writing its status would otherwise report the previous
                    // load's count while the published parts answer new keys.
                    let live_elements = self
                        .dictionaries
                        .read()
                        .get(&info.table_id)
                        .map(|snapshot| snapshot.len() as u64);
                    dictionaries.push(crate::system::DictionaryView {
                        database: info.database.clone(),
                        name: info.name.clone(),
                        status: status.status_name().to_string(),
                        key_names: definition.primary_key.clone(),
                        attribute_names: definition
                            .attributes
                            .iter()
                            .map(|attribute| attribute.name.clone())
                            .collect::<Vec<_>>()
                            .join(", "),
                        source: definition.source.qualified(),
                        layout: definition.layout.as_str().to_string(),
                        lifetime_min: definition.lifetime.min_seconds,
                        lifetime_max: definition.lifetime.max_seconds,
                        element_count: live_elements.unwrap_or(status.elements),
                        last_success_time: status.last_success_ms.unwrap_or(0) / 1000,
                        last_attempt_time: status.last_attempt_ms.unwrap_or(0) / 1000,
                        last_exception: status.last_error.clone().unwrap_or_default(),
                    });
                }
            }
            if let Some(seconds) = info.mv_refresh_seconds() {
                let status = info.mv_status();
                view_refreshes.push(crate::system::ViewRefreshView {
                    database: info.database.clone(),
                    view: info.name.clone(),
                    status: status
                        .status_name(self.refreshing.lock().contains(&info.table_id))
                        .to_string(),
                    refresh_seconds: seconds,
                    last_success_time: status.last_success_ms.unwrap_or(0) / 1000,
                    last_attempt_time: status.last_attempt_ms.unwrap_or(0) / 1000,
                    rows_written: status.rows_written,
                    elapsed_ms: status.elapsed_ms,
                    last_exception: status.last_error.clone().unwrap_or_default(),
                });
            }
            tables.push(TableView {
                info,
                manifest,
                quarantined,
            });
        }
        let snapshot = self.logs.snapshot();
        // `FR-CH-231/234`: every row is filtered by the session namespace. The
        // logs are node-wide, so a statement or part event from another tenant
        // resolves to nothing here rather than a redacted-but-present row.
        let own_tables: std::collections::BTreeSet<(String, String)> = tables
            .iter()
            .map(|view| (view.info.database.clone(), view.info.name.clone()))
            .collect();
        let query_log: Vec<_> = snapshot
            .query_log
            .into_iter()
            .filter(|row| row.tenant == namespace)
            .collect();
        let processes: Vec<_> = snapshot
            .processes
            .into_iter()
            .filter(|row| row.tenant == namespace)
            .collect();
        let part_log: Vec<_> = snapshot
            .part_log
            .into_iter()
            .filter(|row| own_tables.contains(&(row.database.clone(), row.table.clone())))
            .collect();
        SystemInput {
            namespace: namespace.to_string(),
            tables,
            // `FR-CH-231/234`: the merge and mutation registries are node-wide.
            // A row for another tenant's table would name that table, so it is
            // filtered out here exactly like `part_log` above.
            merges: self
                .live_merges()
                .into_iter()
                .filter(|row| own_tables.contains(&(row.database.clone(), row.table.clone())))
                .collect(),
            mutations: self
                .mutation_views()
                .into_iter()
                .filter(|row| own_tables.contains(&(row.database.clone(), row.table.clone())))
                .collect(),
            query_log,
            part_log,
            processes,
            replicas: self.replica_views(namespace),
            replication_queue: self.replication_queue_views(namespace),
            clusters: self.cluster_views(),
            distributed_ddl_queue: self.distributed_ddl_views(namespace),
            dictionaries,
            view_refreshes,
            data_dir: self.root.display().to_string(),
            part_columns: Vec::new(),
            skipping_indices: Vec::new(),
            projections: Vec::new(),
            health: self.health(),
            refused_writes: self.modes.refused_writes(),
        }
    }

    /// `FR-CH-219`: the live `system.parts_columns` rows. Reading a part header
    /// and its mark table is blocking I/O, so the whole measurement runs on the
    /// blocking pool; the async side only collects the descriptors.
    pub(crate) async fn system_input_with_columns(
        &self,
        namespace: &str,
    ) -> Result<SystemInput, ColumnarError> {
        let mut input = self.system_input(namespace);
        let mut tasks: Vec<PartColumnsTask> = Vec::new();
        for view in &input.tables {
            let Some(manifest) = &view.manifest else {
                continue;
            };
            let Some(runtime) = self.tables.lock().get(&view.info.table_id).cloned() else {
                continue;
            };
            let columns: Vec<(String, ValueDomain)> = view
                .info
                .columns
                .iter()
                .map(|column| (column.name.clone(), column.domain.clone()))
                .collect();
            for part in &manifest.parts {
                tasks.push(PartColumnsTask {
                    database: view.info.database.clone(),
                    table: view.info.name.clone(),
                    part_name: part.part_name.clone(),
                    partition_id: part.partition_id.clone(),
                    rows: part.rows,
                    active: true,
                    path: runtime.dir.join(&part.part_name),
                    columns: columns.clone(),
                });
            }
        }
        if tasks.is_empty() {
            return Ok(input);
        }
        let rows = spacestorage_storage::blocking::offload(
            &self.seam,
            "columnar_system_parts_columns",
            move || {
                let mut rows = Vec::new();
                for task in tasks {
                    let reader = match crate::part::reader::PartReader::open(&task.path) {
                        Ok(reader) => reader,
                        // A part that vanished between the manifest pin and the
                        // read contributes no row; a fabricated row would lie.
                        Err(_) => continue,
                    };
                    let granules = reader.granule_count();
                    for (ordinal, (name, domain)) in task.columns.iter().enumerate() {
                        let mut bytes = 0u64;
                        for granule in 0..granules {
                            if let Some(mark) = reader.mark(granule, ordinal as u16) {
                                bytes += u64::from(mark.block_len);
                            }
                        }
                        rows.push(crate::system::PartColumnView {
                            database: task.database.clone(),
                            table: task.table.clone(),
                            part_name: task.part_name.clone(),
                            partition_id: task.partition_id.clone(),
                            column: name.clone(),
                            domain: domain.clone(),
                            rows: task.rows,
                            bytes_on_disk: bytes,
                            active: task.active,
                        });
                    }
                }
                rows
            },
        )
        .await
        .map_err(|error| ColumnarError::not_implemented("system_parts_columns", error.to_string()))?;
        input.part_columns = rows;
        Ok(input)
    }

    /// `FR-CH-220`: the live `system.data_skipping_indices` rows. Every declared
    /// index is reported; `parts`/`bytes` come from the sidecars the parts
    /// actually carry, read on the blocking pool.
    pub(crate) async fn system_input_with_skipping_indices(
        &self,
        namespace: &str,
    ) -> Result<SystemInput, ColumnarError> {
        let mut input = self.system_input(namespace);
        let mut tasks: Vec<SkipIndexTask> = Vec::new();
        for view in &input.tables {
            let specs = match crate::index::skip::specs(&view.info) {
                Ok(specs) if !specs.is_empty() => specs,
                _ => continue,
            };
            let Some(manifest) = &view.manifest else {
                continue;
            };
            let Some(runtime) = self.tables.lock().get(&view.info.table_id).cloned() else {
                continue;
            };
            tasks.push(SkipIndexTask {
                database: view.info.database.clone(),
                table: view.info.name.clone(),
                dir: runtime.dir.clone(),
                part_names: manifest
                    .parts
                    .iter()
                    .map(|part| part.part_name.clone())
                    .collect(),
                specs,
                column_names: view
                    .info
                    .columns
                    .iter()
                    .map(|column| (column.ordinal, column.name.clone()))
                    .collect(),
            });
        }
        if tasks.is_empty() {
            return Ok(input);
        }
        let views = spacestorage_storage::blocking::offload(
            &self.seam,
            "columnar_system_skipping_indices",
            move || {
                let mut views = Vec::new();
                for task in tasks {
                    let mut parts_for = vec![0u64; task.specs.len()];
                    let mut bytes_for = vec![0u64; task.specs.len()];
                    for part in &task.part_names {
                        let path = task.dir.join(part);
                        let Some(Ok(entries)) = crate::index::skip::read_sidecar(&path) else {
                            continue;
                        };
                        for (position, spec) in task.specs.iter().enumerate() {
                            let mut present = false;
                            for entry in &entries {
                                if entry.index != spec.name {
                                    continue;
                                }
                                present = true;
                                bytes_for[position] += crate::index::skip::encode(
                                    std::slice::from_ref(entry),
                                )
                                .len() as u64;
                            }
                            if present {
                                parts_for[position] += 1;
                            }
                        }
                    }
                    for (position, spec) in task.specs.iter().enumerate() {
                        let column = task
                            .column_names
                            .iter()
                            .find(|(ordinal, _)| *ordinal == spec.column)
                            .map(|(_, name)| name.clone())
                            .unwrap_or_default();
                        views.push(crate::system::SkipIndexView {
                            database: task.database.clone(),
                            table: task.table.clone(),
                            name: spec.name.clone(),
                            kind: spec.kind.sql(),
                            column,
                            granularity: u64::from(spec.granularity),
                            parts: parts_for[position],
                            bytes: bytes_for[position],
                        });
                    }
                }
                views
            },
        )
        .await
        .map_err(|error| {
            ColumnarError::not_implemented("system_skipping_indices", error.to_string())
        })?;
        input.skipping_indices = views;
        Ok(input)
    }

    /// `system.projections` (`025` W5 `T200`): one row per declared projection
    /// with the projection parts the live base parts actually carry. File stats
    /// run on the blocking pool.
    pub(crate) async fn system_input_with_projections(
        &self,
        namespace: &str,
    ) -> Result<SystemInput, ColumnarError> {
        let mut input = self.system_input(namespace);
        let mut tasks = Vec::new();
        for view in &input.tables {
            let defs = match view.info.projection_defs() {
                Ok(defs) if !defs.is_empty() => defs,
                _ => continue,
            };
            let Some(manifest) = &view.manifest else {
                continue;
            };
            let Some(runtime) = self.tables.lock().get(&view.info.table_id).cloned() else {
                continue;
            };
            let names: BTreeMap<u16, String> = view
                .info
                .columns
                .iter()
                .map(|column| (column.ordinal, column.name.clone()))
                .collect();
            tasks.push((
                view.info.database.clone(),
                view.info.name.clone(),
                runtime.dir.clone(),
                manifest.parts.clone(),
                defs,
                names,
            ));
        }
        if tasks.is_empty() {
            return Ok(input);
        }
        let views = spacestorage_storage::blocking::offload(
            &self.seam,
            "columnar_system_projections",
            move || {
                let mut views = Vec::new();
                for (database, table, dir, parts, defs, names) in tasks {
                    for def in defs {
                        let (bytes, rows, count) =
                            crate::projection::footprint(&dir, &def.name, &parts);
                        let sorting_key = def
                            .order_by
                            .iter()
                            .filter_map(|ordinal| names.get(ordinal).cloned())
                            .collect::<Vec<_>>()
                            .join(", ");
                        views.push(crate::system::ProjectionView {
                            database: database.clone(),
                            table: table.clone(),
                            name: def.name.clone(),
                            kind: def.kind.sql().to_string(),
                            query: def.query.clone(),
                            sorting_key,
                            parts: count,
                            rows,
                            bytes,
                        });
                    }
                }
                views
            },
        )
        .await
        .map_err(|error| ColumnarError::Storage(error.to_string()))?;
        input.projections = views;
        Ok(input)
    }

    /// `FR-CH-217`: one `system.clusters` row per replica of every declared
    /// cluster. Cluster metadata is shared; no tenant-owned name is involved.
    fn cluster_views(&self) -> Vec<crate::system::ClusterView> {
        let Some(source) = self.topology.read().clone() else {
            return Vec::new();
        };
        let local = self.node_id();
        let mut views = Vec::new();
        for topology in source.cluster_topologies() {
            for shard in &topology.shards {
                for (index, replica) in shard.replicas.iter().enumerate() {
                    views.push(crate::system::ClusterView {
                        cluster: topology.cluster.clone(),
                        shard_num: shard.shard,
                        shard_weight: shard.weight.max(1),
                        replica_num: index as u32 + 1,
                        host_name: replica.node_name.clone(),
                        host_address: replica.address.clone(),
                        port: address_port(&replica.address),
                        is_local: local == Some(replica.node_id),
                        default_database: "default".into(),
                        errors_count: 0,
                        slowdowns_count: 0,
                        estimated_recovery_time: 0,
                    });
                }
            }
        }
        views.sort_by(|left, right| {
            (&left.cluster, left.shard_num, &left.host_name).cmp(&(
                &right.cluster,
                right.shard_num,
                &right.host_name,
            ))
        });
        views
    }

    /// `FR-CH-136/211`: the durable `ON CLUSTER` queue for this tenant only.
    /// The control plane holds tasks for every tenant; another tenant's task
    /// resolves to no row, never to a redacted-but-present row (`FR-CH-234`).
    fn distributed_ddl_views(
        &self,
        namespace: &str,
    ) -> Vec<spacestorage_query::distributed::DistributedDdlTaskView> {
        let Some(source) = self.topology.read().clone() else {
            return Vec::new();
        };
        source
            .distributed_ddl_tasks()
            .into_iter()
            .filter(|task| task.namespace == namespace)
            .collect()
    }

    // -- replication (T185/T186/T187) ---------------------------------------

    /// The replication declaration of a table, when its engine is one of the
    /// `Replicated*` family. `None` means a plain local table.
    fn replicated_declaration(&self, info: &ColumnarTableInfo) -> Option<ReplicationDeclaration> {
        ReplicationDeclaration::parse(&info.engine, &info.engine_args())
            .ok()
            .flatten()
    }

    /// The live applied view of the group a table belongs to.
    fn replication_group(&self, database: &str, table: &str) -> Option<spacestorage_query::distributed::ReplicationGroupView> {
        let source = self.topology.read().clone()?;
        source
            .replication_groups()
            .into_iter()
            .find(|group| group.database == database && group.table == table)
    }

    /// This replica's applied high-water position (max published part sequence
    /// plus one). Empty means zero, which is a real "nothing applied yet".
    fn local_position(&self, table_id: Uuid) -> u64 {
        match self.tables.lock().get(&table_id).cloned() {
            Some(runtime) => runtime
                .manifest
                .pin()
                .parts
                .iter()
                .map(|part| part.seq.saturating_add(1))
                .max()
                .unwrap_or(0),
            None => 0,
        }
    }

    /// The live `system.replicas` rows for this tenant: every member of every
    /// group whose table this tenant owns, with health, lag and queue depth.
    fn replica_views(&self, namespace: &str) -> Vec<ReplicaView> {
        let mut views = Vec::new();
        for info in self.catalog.list(namespace) {
            if self.replicated_declaration(&info).is_none() {
                continue;
            }
            let Some(group) = self.replication_group(&info.database, &info.name) else {
                continue;
            };
            let committed = group.committed_position();
            let leader = group.leader().map(|member| member.replica.clone());
            let queue_size = self
                .replication
                .queues()
                .iter()
                .find(|queue| queue.group() == group.group)
                .map(|queue| queue.len() as u64)
                .unwrap_or(0);
            for member in &group.members {
                views.push(ReplicaView {
                    database: info.database.clone(),
                    table: info.name.clone(),
                    engine: info.engine.clone(),
                    replica_name: member.replica.clone(),
                    is_leader: leader.as_deref() == Some(member.replica.as_str()),
                    is_readonly: !member.status.is_ready(),
                    is_session_expired: member.status == spacestorage_query::distributed::ReplicaStatus::Dead,
                    queue_size,
                    absolute_delay: committed.saturating_sub(member.applied_position) as f64,
                    total_replicas: group.members.len() as u64,
                    active_replicas: group.active_replicas() as u64,
                    log_max_index: committed,
                    log_pointer: member.applied_position,
                    insert_quorum: 1,
                });
            }
        }
        views
    }

    /// The live `system.replication_queue` rows, filtered to this tenant.
    fn replication_queue_views(&self, namespace: &str) -> Vec<QueueView> {
        let mut views = Vec::new();
        for queue in self.replication.queues() {
            for entry in queue.entries() {
                if entry.namespace != namespace {
                    continue;
                }
                views.push(QueueView {
                    database: entry.database.clone(),
                    table: entry.table.clone(),
                    kind: "GET_PART".into(),
                    part_name: entry.part.part_name.clone(),
                    source_replica: entry.source_replica.clone(),
                    num_tries: u64::from(entry.attempts),
                    last_exception: entry.last_exception.clone(),
                    postpone_reason: entry.postpone_reason.clone(),
                    create_time: (entry.create_time_ms / 1000) as i64,
                    last_attempt_time: (entry.last_attempt_time_ms / 1000) as i64,
                    is_currently_executing: entry.in_flight,
                });
            }
        }
        views
    }

    /// Publish one replica's applied position/part set through the control
    /// plane. The epoch is the fence: a stale owner is refused by name.
    pub async fn replication_publish(
        &self,
        group: &str,
        replica: &str,
        node_id: Uuid,
        epoch: u64,
        applied_position: u64,
        parts: Vec<ReplicatedPart>,
    ) -> Result<(), ExecError> {
        let source = self.topology.read().clone().ok_or_else(|| {
            spacestorage_query::distributed::replica_epoch_conflict(
                group,
                replica,
                epoch,
                "this node has no control-plane topology",
            )
        })?;
        source
            .publish_replica_parts(ReplicaPartUpdate {
                group: group.to_string(),
                replica: replica.to_string(),
                node_id,
                epoch,
                applied_position,
                parts,
            })
            .await
    }

    /// Startup catch-up (`FR-CH-145`): replay the durable queue and run one
    /// catch-up pass for every replication group this node belongs to. The node
    /// lifecycle calls this after wiring topology, fabric and identity.
    pub async fn replication_startup(&self) -> Result<ReplicationTick, ExecError> {
        let mut total = ReplicationTick::default();
        for namespace in self.catalog.namespaces() {
            let tick = self.replication_tick(&namespace, true).await?;
            total.enqueued += tick.enqueued;
            total.pulled += tick.pulled;
            total.failed += tick.failed;
            total.postponed += tick.postponed;
        }
        Ok(total)
    }

    /// One catch-up pass. Missing committed parts are enqueued in part order and
    /// pulled through `T184`; due entries are retried. `force` ignores the
    /// backoff clock (`SYSTEM SYNC REPLICA`-style operator retry, and restart).
    pub async fn replication_tick(
        &self,
        namespace: &str,
        force: bool,
    ) -> Result<ReplicationTick, ExecError> {
        let Some(_source) = self.topology.read().clone() else {
            return Ok(ReplicationTick::default());
        };
        // `025` W7 `T219`: a paused replication stalls the pull loop instead of
        // pretending to catch up. Local writes and publishes are unaffected.
        if self.modes.replication_paused() {
            return Ok(ReplicationTick::default());
        }
        let Some(node_id) = self.node_id() else {
            return Ok(ReplicationTick::default());
        };
        let Some(fabric) = self.part_fabric() else {
            return Ok(ReplicationTick::default());
        };
        let mut tick = ReplicationTick::default();
        let infos: Vec<ColumnarTableInfo> = self
            .catalog
            .list(namespace)
            .into_iter()
            .filter(|info| self.replicated_declaration(info).is_some())
            .collect();
        for info in infos {
            let Some(group) = self.replication_group(&info.database, &info.name) else {
                continue;
            };
            let Some(member) = group
                .members
                .iter()
                .find(|member| member.node_id == node_id)
                .cloned()
            else {
                continue;
            };
            let own_parts = self
                .published_parts(namespace, &info.database, &info.name)
                .await?;
            // Publish this replica's own set first: the other members can only
            // pull what the control plane has seen.
            self.replication_publish(
                &group.group,
                &member.replica,
                node_id,
                member.epoch,
                position_of(&own_parts),
                replicated_parts(&own_parts),
            )
            .await?;
            let queue = self
                .replication
                .queue(&group.group)
                .map_err(ExecError::from)?;
            let now = logs::now_ms();
            if let Some(committed) = group.committed_member() {
                if committed.node_id != node_id {
                    for part in &committed.parts {
                        if own_parts.iter().any(|own| own.part_name == part.part_name) {
                            // The name is already published locally. A different
                            // identity is refused, never replaced.
                            if let Some(own) = own_parts
                                .iter()
                                .find(|own| own.part_name == part.part_name)
                            {
                                if own.footer_crc32 != part.footer_crc32
                                    || own.partition_id != part.partition_id
                                    || own.level != part.level
                                    || own.seq != part.seq
                                    || own.rows != part.rows
                                {
                                    return Err(
                                        spacestorage_query::distributed::replica_part_conflict(
                                            &group.group,
                                            &member.replica,
                                            &part.part_name,
                                        ),
                                    );
                                }
                            }
                            continue;
                        }
                        let source = group
                            .members
                            .iter()
                            .filter(|candidate| candidate.node_id != node_id)
                            .filter(|candidate| {
                                candidate
                                    .parts
                                    .iter()
                                    .any(|candidate_part| candidate_part.part_name == part.part_name)
                            })
                            .max_by_key(|candidate| candidate.applied_position)
                            .ok_or_else(|| {
                                spacestorage_query::distributed::replica_part_conflict(
                                    &group.group,
                                    &member.replica,
                                    &part.part_name,
                                )
                            })?;
                        let identity = PartIdentity {
                            table_id: info.table_id,
                            part_name: part.part_name.clone(),
                            schema_version: info.schema_version,
                            partition_id: part.partition_id.clone(),
                            level: part.level,
                            seq: part.seq,
                            rows: part.rows,
                            footer_crc32: part.footer_crc32,
                        };
                        queue
                            .enqueue(
                                self.seam_log(),
                                namespace,
                                &info.database,
                                &info.name,
                                identity,
                                &source.replica,
                                source.node_id,
                                now,
                            )
                            .await
                            .map_err(ExecError::from)?;
                        tick.enqueued += 1;
                    }
                }
            }
            // Attempt due entries in append order. A completed entry is gone and
            // can never be repeated.
            for entry in queue.entries() {
                if entry.namespace != namespace {
                    continue;
                }
                if !force && entry.next_attempt_time_ms > now {
                    tick.postponed += 1;
                    continue;
                }
                queue
                    .attempt(self.seam_log(), entry.position, now)
                    .await
                    .map_err(ExecError::from)?;
                let result = crate::part_transfer::pull_part(
                    &fabric,
                    entry.source_node,
                    self,
                    namespace,
                    &info.database,
                    &info.name,
                    &entry.part,
                    &crate::part_transfer::PartPullOptions::default(),
                )
                .await;
                match result {
                    Ok(crate::part_transfer::PartPullResult::Complete(_)) => {
                        queue
                            .complete(self.seam_log(), entry.position, logs::now_ms())
                            .await
                            .map_err(ExecError::from)?;
                        tick.pulled += 1;
                    }
                    Ok(crate::part_transfer::PartPullResult::Interrupted {
                        offset,
                        total_len,
                        ..
                    }) => {
                        let error = format!(
                            "part transfer interrupted at {offset}/{total_len} bytes"
                        );
                        queue
                            .failed(
                                self.seam_log(),
                                entry.position,
                                logs::now_ms(),
                                &error,
                                retry_at(entry.attempts.saturating_add(1)),
                            )
                            .await
                            .map_err(ExecError::from)?;
                        tick.failed += 1;
                    }
                    Err(error) => {
                        queue
                            .failed(
                                self.seam_log(),
                                entry.position,
                                logs::now_ms(),
                                &error.to_string(),
                                retry_at(entry.attempts.saturating_add(1)),
                            )
                            .await
                            .map_err(ExecError::from)?;
                        tick.failed += 1;
                    }
                }
            }
            let after = self
                .published_parts(namespace, &info.database, &info.name)
                .await?;
            self.replication_publish(
                &group.group,
                &member.replica,
                node_id,
                member.epoch,
                position_of(&after),
                replicated_parts(&after),
            )
            .await?;
        }
        Ok(tick)
    }

    /// `025` W7 `T219` (`FR-CH-255`): a degraded node refuses the work it cannot
    /// honour instead of accepting it and failing later. Only writes (DDL and
    /// `INSERT`) are refused; reads keep being served.
    async fn enforce_degraded_write(&self, ctx: &ColumnarExec<'_>) -> Result<(), ExecError> {
        let is_write = matches!(
            ctx.plan.root,
            RelationalNode::Insert(_) | RelationalNode::Ddl(_)
        );
        if !is_write {
            return Ok(());
        }
        let object = format!(
            "{}.{}",
            ctx.plan.database.as_deref().unwrap_or("default"),
            ctx.plan.table
        );
        let principal = ctx
            .options
            .principal
            .clone()
            .unwrap_or_else(|| ctx.session.to_string());
        if self.modes.read_only() {
            self.modes.record_refused_write();
            self.audit(&principal, "write", &object, "deny");
            return Err(ColumnarError::refused(
                crate::operability::READONLY,
                crate::operability::READONLY_NAME,
                format!("node is read_only; {object} was not modified"),
            )
            .into());
        }
        if self.modes.disk_low() {
            self.modes.record_refused_write();
            self.audit(&principal, "write", &object, "deny");
            return Err(ColumnarError::refused(
                243,
                "NOT_ENOUGH_SPACE",
                format!("node is disk_low; {object} was not modified"),
            )
            .into());
        }
        // `025` W7 `T219`: an encrypted table on a node with no cipher must not
        // accept a write it would store in cleartext. The write is refused by
        // name instead of being flushed unsealed.
        if let RelationalNode::Insert(insert) = &ctx.plan.root {
            if let Ok(descriptor) = self.catalog.lookup(
                ctx.namespace,
                Some(&insert.target.database),
                &insert.target.table,
            ) {
                if Self::is_encrypted_table(&descriptor) && self.config.cipher.is_none() {
                    self.modes.record_refused_write();
                    self.audit(&principal, "write", &object, "deny");
                    return Err(ColumnarError::refused(
                        48,
                        "part_encryption",
                        format!("{object} is encrypted but this node has no part cipher"),
                    )
                    .into());
                }
            }
        }
        Ok(())
    }

    /// `FR-CH-148`: honour the requested read consistency for the tables this
    /// statement reads. `local` and `current_replica` serve the local applied
    /// state; `quorum` waits for the group position and is refused `159` on
    /// expiry. There is no path that serves a lower level after a refusal.
    async fn enforce_read_consistency(&self, ctx: &ColumnarExec<'_>) -> Result<(), ExecError> {
        if !matches!(
            ctx.plan.read_consistency,
            spacestorage_query::columnar_ir::ReadConsistency::Quorum
        ) {
            return Ok(());
        }
        let mut replicated: Vec<(String, String, Uuid)> = Vec::new();
        for scan in collect_scans(&ctx.plan.root) {
            let TableSource::User { database, table } = &scan.source else {
                continue;
            };
            let Ok(info) = self.catalog.lookup(ctx.namespace, Some(database), table) else {
                continue;
            };
            if self.replicated_declaration(&info).is_some() {
                replicated.push((database.clone(), table.clone(), info.table_id));
            }
        }
        if replicated.is_empty() {
            // A non-replicated table has exactly one durable replica; that local
            // ack is the documented quorum member (`plan.md` constitution VII).
            return Ok(());
        }
        let timeout_ms = spacestorage_query::clickhouse_settings::read_consistency_timeout_ms(
            &ctx.plan.settings,
        );
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        for (database, table, table_id) in replicated {
            loop {
                let Some(group) = self.replication_group(&database, &table) else {
                    return Err(
                        spacestorage_query::distributed::read_consistency_unsatisfied(
                            "quorum", "", 0, 0, timeout_ms,
                        ),
                    );
                };
                let applied = self.local_position(table_id);
                let committed = group.committed_position();
                if applied >= committed {
                    break;
                }
                if Instant::now() >= deadline {
                    return Err(
                        spacestorage_query::distributed::read_consistency_unsatisfied(
                            "quorum",
                            &group.group,
                            applied,
                            committed,
                            timeout_ms,
                        ),
                    );
                }
                let _ = self.replication_tick(ctx.namespace, false).await;
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }
        Ok(())
    }

    /// `FR-CH-150`: a write on a replicated table is accepted only on a ready
    /// member of the declared group. A dead/draining replica fails over instead
    /// of acknowledging locally, and a node that does not own the replica
    /// identity is refused by name.
    fn ensure_replica_writer(
        &self,
        namespace: &str,
        database: &str,
        table: &str,
    ) -> Result<(), ExecError> {
        let Ok(info) = self.catalog.lookup(namespace, Some(database), table) else {
            return Ok(());
        };
        if self.replicated_declaration(&info).is_none() {
            return Ok(());
        }
        let Some(group) = self.replication_group(database, table) else {
            return Err(
                spacestorage_query::distributed::replica_identity_conflict(
                    "",
                    "",
                    "the table names no declared replication group",
                ),
            );
        };
        let node_id = self.node_id().ok_or_else(|| {
            spacestorage_query::distributed::replica_identity_conflict(
                &group.group,
                "",
                "this node has no control-plane identity",
            )
        })?;
        let member = group
            .members
            .iter()
            .find(|member| member.node_id == node_id)
            .ok_or_else(|| {
                spacestorage_query::distributed::replica_identity_conflict(
                    &group.group,
                    "",
                    "this node is not a member of the replication group",
                )
            })?;
        if !member.status.is_ready() {
            return Err(ExecError::Msg(format!(
                "clickhouse_code=159 name=replica_readonly detail=group={} replica={} status={:?} reason=a non-ready replica never acknowledges a write",
                group.group, member.replica, member.status
            )));
        }
        Ok(())
    }

    // -- execution ----------------------------------------------------------

    /// Real per-source row counts and widths for the cost-based optimizer.
    /// A system table has no parts, so its cost is zero; a missing user table
    /// is reported as an error here rather than guessed.
    async fn scan_stats(
        &self,
        namespace: &str,
        plan: &RelationalPlan,
    ) -> Result<Vec<spacestorage_query::optimizer::ScanStat>, ColumnarError> {
        let mut stats = Vec::new();
        for scan in collect_scans(&plan.root) {
            if stats
                .iter()
                .any(|stat: &spacestorage_query::optimizer::ScanStat| stat.source == scan.source)
            {
                continue;
            }
            let (rows, width) = match &scan.source {
                TableSource::System(table) => (0, system::descriptor(*table).columns.len() as u16),
                TableSource::User { database, table } => {
                    let descriptor = self.catalog.lookup(namespace, Some(database), table)?;
                    let runtime = self.runtime(&descriptor).await?;
                    let rows = runtime
                        .manifest
                        .pin()
                        .parts
                        .iter()
                        .map(|part| u64::from(part.rows))
                        .sum();
                    (rows, descriptor.columns.len() as u16)
                }
            };
            stats.push(spacestorage_query::optimizer::ScanStat {
                source: scan.source.clone(),
                rows,
                width,
            });
        }
        Ok(stats)
    }

    async fn execute_scan(
        &self,
        ctx: &ColumnarExec<'_>,
        plan: &RelationalPlan,
        progress: Option<Arc<std::sync::atomic::AtomicU64>>,
    ) -> Result<ColumnarResult, ExecError> {
        // Resolve every `Scan` in the plan once. A single-source plan keeps the
        // W1 path (analyze on the primary descriptor); a join/set-op/subquery
        // plan gets one pinned source per scan.
        //
        // T153: rules run first, in one place, with real manifest row counts.
        // The optimized plan is what both `analyze` and the executor see.
        let mut optimized = plan.clone();
        let stats = self.scan_stats(ctx.namespace, &optimized).await?;
        let settings = optimized.settings.clone();
        spacestorage_query::optimizer::optimize(&mut optimized, &stats, &settings);
        let plan = &optimized;

        let scans = collect_scans(&plan.root);
        let mut resolved = Vec::new();
        for scan in &scans {
            let (descriptor, snapshot, rows, inline) = match &scan.source {
                TableSource::System(table) => {
                    let descriptor = system::descriptor(*table);
                    // `system.parts_columns` needs the per-part mark table; the
                    // measurement runs on the blocking pool. Every other system
                    // table is assembled from live in-memory state only.
                    let input = if *table == SystemTable::PartsColumns {
                        self.system_input_with_columns(ctx.namespace).await?
                    } else if *table == SystemTable::DataSkippingIndices {
                        self.system_input_with_skipping_indices(ctx.namespace).await?
                    } else if *table == SystemTable::Projections {
                        self.system_input_with_projections(ctx.namespace).await?
                    } else {
                        self.system_input(ctx.namespace)
                    };
                    let rows = system::build_with_settings(&input, *table, &plan.settings);
                    let snapshot = crate::exec::ReadSnapshot {
                        manifest: Arc::new(empty_manifest(descriptor.table_id)),
                        dir: PathBuf::new(),
                        cipher: None,
                    };
                    (descriptor, snapshot, Some(rows), None)
                }
                TableSource::User { database, table } => {
                    let descriptor =
                        self.catalog.lookup(ctx.namespace, Some(database), table)?;
                    let runtime = self.runtime(&descriptor).await?;
                    let inline = runtime.mem.lock().clone();
                    // A `Buffer` serves its target's durable parts plus its live
                    // buffer; every other in-memory engine owns no parts.
                    let (manifest, dir, cipher) =
                        if descriptor.engine.eq_ignore_ascii_case("buffer") {
                            if let Some((target_db, target_table)) =
                                Self::buffer_target(&descriptor)
                            {
                                if let Ok(target) = self
                                    .catalog
                                    .lookup(ctx.namespace, Some(&target_db), &target_table)
                                {
                                    let target_runtime = self.runtime(&target).await?;
                                    (
                                        target_runtime.manifest.pin(),
                                        target_runtime.dir.clone(),
                                        self.cipher_for(&target),
                                    )
                                } else {
                                    (
                                        runtime.manifest.pin(),
                                        runtime.dir.clone(),
                                        self.cipher_for(&descriptor),
                                    )
                                }
                            } else {
                                (
                                    runtime.manifest.pin(),
                                    runtime.dir.clone(),
                                    self.cipher_for(&descriptor),
                                )
                            }
                        } else {
                            (
                                runtime.manifest.pin(),
                                runtime.dir.clone(),
                                self.cipher_for(&descriptor),
                            )
                        };
                    let snapshot = crate::exec::ReadSnapshot { manifest, dir, cipher };
                    (descriptor, snapshot, None, inline)
                }
            };
            let prune = if scans.len() == 1 {
                spacestorage_query::columnar_ir::analyze(plan, &descriptor)?
            } else {
                full_prune(&descriptor)
            };
            resolved.push(crate::exec::ReadSourceOwned {
                source: scan.source.clone(),
                alias: scan.alias.clone(),
                descriptor,
                snapshot,
                prune,
                system: rows,
                inline,
            });
        }

        let (descriptor, snapshot, system_rows, primary_inline) = if let Some(first) = resolved.first() {
            (
                first.descriptor.clone(),
                first.snapshot.clone(),
                first.system.clone(),
                first.inline.clone(),
            )
        } else if is_source_less_explain(plan) || !plan_has_scan(&plan.root) {
            // `EXPLAIN` of a DDL/INSERT describes the plan without running it, so
            // there is no table to resolve. A zero-column rendering context is
            // enough: the explain arm never scans and never projects.
            let descriptor = source_less_descriptor(ctx.namespace, plan);
            let snapshot = crate::exec::ReadSnapshot {
                manifest: Arc::new(empty_manifest(descriptor.table_id)),
                dir: PathBuf::new(),
                cipher: None,
            };
            let prune = full_prune(&descriptor);
            resolved.push(crate::exec::ReadSourceOwned {
                source: descriptor.source.clone(),
                alias: None,
                descriptor: descriptor.clone(),
                snapshot: snapshot.clone(),
                prune,
                system: None,
                inline: None,
            });
            (descriptor, snapshot, None, None)
        } else {
            let descriptor = self
                .catalog
                .lookup(ctx.namespace, plan.database.as_deref(), &plan.table)?;
            let runtime = self.runtime(&descriptor).await?;
            let snapshot = crate::exec::ReadSnapshot {
                manifest: runtime.manifest.pin(),
                dir: runtime.dir.clone(),
                cipher: self.cipher_for(&descriptor),
            };
            let inline = runtime.mem.lock().clone();
            let prune = spacestorage_query::columnar_ir::analyze(plan, &descriptor)?;
            resolved.push(crate::exec::ReadSourceOwned {
                source: descriptor.source.clone(),
                alias: None,
                descriptor: descriptor.clone(),
                snapshot: snapshot.clone(),
                prune,
                system: None,
                inline: inline.clone(),
            });
            (descriptor, snapshot, None, inline)
        };
        let primary_prune = resolved
            .first()
            .map(|source| source.prune.clone())
            .ok_or_else(|| ColumnarError::bad_argument("scan_source", "no source"))?;

        let multi_source = resolved.len() > 1;
        let join_max_bytes = self.config.join_max_bytes;
        // `T262`: the documented limit settings tighten this statement's
        // admission without replacing the node's shared accounting. A value
        // that cannot parse can only come from a hand-built plan, so the
        // enforced default stands.
        let mut limits = self.admission.limits().clone();
        if let Some(value) = plan
            .settings
            .get(spacestorage_query::clickhouse_settings::MAX_CONCURRENT_QUERIES)
            .and_then(|value| value.parse::<u32>().ok())
        {
            limits.max_concurrent_per_node = value;
        }
        if let Some(value) = plan
            .settings
            .get(spacestorage_query::clickhouse_settings::MAX_CONCURRENT_QUERIES_PER_NAMESPACE)
            .and_then(|value| value.parse::<u32>().ok())
        {
            limits.max_concurrent_per_namespace = value;
        }
        if let Some(value) = plan
            .settings
            .get(spacestorage_query::clickhouse_settings::MAX_MEMORY_BYTES)
            .and_then(|value| value.parse::<u64>().ok())
        {
            limits.max_memory = value;
        }
        // T229: scan + decode + sort (and the per-granule block encode) run on
        // the blocking pool, never a Tokio worker (constitution II, NFR-CH-002).
        let seam = self.seam.clone();
        let admission = self.admission.with_limits(limits);
        let cancel = ctx.cancel.clone();
        let plan = plan.clone();
        let namespace = ctx.namespace.to_string();
        let sort_max_bytes = self.config.sort_max_bytes;
        let result_max_bytes = self.config.read_result_max_bytes;
        let table_name = descriptor.name.clone();
        let dictionaries = self.dictionary_snapshot();
        let result = spacestorage_storage::blocking::offload(&seam, "columnar_scan", move || {
            let mut primary_prune = primary_prune;
            // `025` W5 `T200`: cost the declared projections against the pinned
            // base parts and record the choice on the prune. The comparison is
            // real manifest state, so `EXPLAIN` and the read below see the same
            // decision. Selection is skip-safe: a projection only wins when it is
            // strictly cheaper than every base row.
            if resolved.len() == 1 {
                if let Some(source) = resolved.first() {
                    if source.system.is_none() {
                        primary_prune.projection = crate::projection::select(
                            &source.descriptor,
                            &primary_prune,
                            &source.snapshot.manifest.parts,
                            &source.snapshot.dir,
                        )?;
                    }
                }
            }
            let sources: Vec<crate::exec::ReadSource<'_>> = resolved
                .iter()
                .map(|source| crate::exec::ReadSource {
                    source: source.source.clone(),
                    alias: source.alias.clone(),
                    snapshot: &source.snapshot,
                    descriptor: &source.descriptor,
                    prune: &source.prune,
                    system: source.system.as_ref(),
                    inline: source.inline.as_deref(),
                })
                .collect();
            let read = crate::exec::ReadContext {
                snapshot: &snapshot,
                descriptor: &descriptor,
                prune: &primary_prune,
                cancel: &cancel,
                system: system_rows.as_ref(),
                sources: if multi_source { &sources } else { &[] },
                join_max_bytes,
                progress,
                inline: primary_inline.as_deref(),
                settings: Some(&plan.settings),
                dictionaries: Some(dictionaries),
            };
            crate::exec::execute_plan(
                &read,
                &plan,
                Some(&admission),
                &namespace,
                sort_max_bytes,
                result_max_bytes,
            )
        })
        .await
        .map_err(ColumnarError::from)??;
        self.metrics.read(
            ctx.namespace,
            &table_name,
            "select",
            result.counters.parts_read,
            result.counters.granules_read,
        );
        Ok(result)
    }

    /// Convenience entry for tests and non-planner callers: plan in, typed
    /// result out. The planner/handler use [`ColumnarOps::execute`].
    pub async fn execute_relational(
        &self,
        namespace: &str,
        plan: RelationalPlan,
        cancel: CancelToken,
    ) -> Result<ColumnarResult, ExecError> {
        let options = spacestorage_query::QueryOptions::default();
        let prune = spacestorage_query::planner::columnar_prune(
            &spacestorage_query::request::LogicalRequest::Relational(Box::new(plan.clone())),
        );
        let ctx = ColumnarExec {
            namespace,
            session: "local",
            protocol: "native",
            plan: &plan,
            prune: prune.as_ref(),
            options: &options,
            cancel: &cancel,
            protocol_format: None,
        };
        self.execute(ctx).await
    }

    /// `025` W4 T176: if the plan's single user scan names a `Distributed`
    /// table, expand it against the live cluster topology into the one
    /// coordinator IR node. Returns `None` when the plan is not distributed, so
    /// the ordinary local path is untouched.
    fn expanded_distributed_plan(
        &self,
        ctx: &ColumnarExec<'_>,
    ) -> Result<Option<RelationalPlan>, ExecError> {
        if matches!(
            ctx.plan.root,
            RelationalNode::Distributed(_) | RelationalNode::Insert(_) | RelationalNode::Ddl(_)
        ) {
            // INSERT targets a `Distributed` table are routed by the insert
            // executor itself; DDL and an already-expanded coordinator never go
            // through read expansion.
            return Ok(None);
        }
        let sources = crate::distributed::scan_sources(&ctx.plan.root);
        let [TableSource::User { database, table }] = sources.as_slice() else {
            return Ok(None);
        };
        let info = match ColumnarCatalog::table_info(self, ctx.namespace, Some(database), table) {
            Ok(info) => info,
            Err(_) => return Ok(None),
        };
        let declaration = match crate::distributed::declaration_for(&info)? {
            Some(declaration) => declaration,
            None => return Ok(None),
        };
        let topology = ColumnarCatalog::cluster_topology(self, &declaration.cluster)?;
        crate::distributed::expand(ctx.plan, &declaration, &topology).map(Some)
    }
}

#[async_trait]
impl ColumnarCatalog for ColumnarEngine {
    fn table_info(
        &self,
        namespace: &str,
        database: Option<&str>,
        table: &str,
    ) -> Result<ColumnarTableInfo, ExecError> {
        if database == Some("system") || database == Some("system.".trim_end_matches('.')) {
            let table = system::resolve(table).map_err(ExecError::from)?;
            return Ok(system::descriptor(table));
        }
        self.catalog.lookup(namespace, database, table).map_err(Into::into)
    }

    fn list_tables(&self, namespace: &str) -> Result<Vec<ColumnarTableInfo>, ExecError> {
        Ok(self.catalog.list(namespace))
    }

    fn cluster_topology(
        &self,
        cluster: &str,
    ) -> Result<spacestorage_query::distributed::ClusterTopology, ExecError> {
        match self.topology.read().clone() {
            Some(source) => source.topology(cluster),
            None => Err(spacestorage_query::distributed::unknown_cluster(cluster)),
        }
    }

    fn replication_plan(
        &self,
        path: &str,
        replica: &str,
        database: &str,
        table: &str,
    ) -> Result<spacestorage_query::distributed::ReplicationTarget, ExecError> {
        match self.topology.read().clone() {
            Some(source) => source.plan_replication(path, replica, database, table),
            None => Err(spacestorage_query::distributed::replication_refusal(
                "replication_unavailable",
                "this node has no control-plane topology",
            )),
        }
    }
}

impl ColumnarCapability for ColumnarEngine {
    fn supports(&self, op: ColumnarOp) -> bool {
        matches!(
            op,
            ColumnarOp::Scan | ColumnarOp::Insert | ColumnarOp::Ddl | ColumnarOp::System
        )
    }
}

#[async_trait]
impl ColumnarOps for ColumnarEngine {
    async fn execute(&self, ctx: ColumnarExec<'_>) -> Result<ColumnarResult, ExecError> {
        let started = Instant::now();
        let started_ms = logs::now_ms();
        let query_id = Uuid::now_v7().to_string();
        let user = ctx
            .options
            .principal
            .clone()
            .unwrap_or_else(|| ctx.session.to_string());
        let tenant = ctx.namespace.to_string();
        let query = logs::redact_query_text(&ctx.options.query_text.clone().unwrap_or_default());
        // `FR-CH-138`: only the caller's initial statement is billed. A shard
        // fragment records `is_initial_query = 0`, so a two-shard query is one
        // billable row on the coordinator plus non-billable detail on the shards.
        let initial_query = ctx.options.initial_query.unwrap_or(true);
        let mut settings = settings_text(&ctx.plan.settings);
        let progress = self.logs.process_start(
            query_id.clone(),
            user.clone(),
            tenant.clone(),
            ctx.session.to_string(),
            query.clone(),
            ctx.cancel.clone(),
        );
        let cancelled_at_start = ctx.cancel.is_cancelled();
        let outcome = if cancelled_at_start {
            Err(ExecError::Cancelled)
        } else if let Err(error) = self.enforce_degraded_write(&ctx).await {
            Err(error)
        } else if let Err(error) = self.enforce_read_consistency(&ctx).await {
            Err(error)
        } else {
            // `025` W4 T176: expand a `Distributed` table read against the live
            // topology before dispatch. The executor then only sees the one
            // coordinator IR node (or the ordinary local plan).
            match self.expanded_distributed_plan(&ctx) {
                Err(error) => Err(error),
                Ok(Some(expanded)) => {
                    let distributed_ctx = ColumnarExec {
                        namespace: ctx.namespace,
                        session: ctx.session,
                        protocol: ctx.protocol,
                        plan: &expanded,
                        prune: None,
                        options: ctx.options,
                        cancel: ctx.cancel,
                        protocol_format: ctx.protocol_format,
                    };
                    match &expanded.root {
                        RelationalNode::Distributed(node) => {
                            crate::distributed::execute(self, &distributed_ctx, node).await
                        }
                        _ => unreachable!("expand returns a Distributed root"),
                    }
                }
                Ok(None) => match &ctx.plan.root {
                    RelationalNode::Ddl(ddl) => {
                        if ddl.on_cluster.is_some() {
                            // `FR-CH-020/135`: one coordinator path through the
                            // control-plane queue; the handler never builds a
                            // per-host loop itself.
                            crate::distributed_ddl::execute(self, &ctx, ddl).await
                        } else {
                            crate::exec::ddl::execute(self, ctx.plan, ddl, ctx.cancel).await
                        }
                    }
                    RelationalNode::Insert(insert) => {
                        match self.ensure_replica_writer(
                            ctx.namespace,
                            &insert.target.database,
                            &insert.target.table,
                        ) {
                            Ok(()) => {
                                crate::exec::insert::execute(self, ctx.plan, insert, ctx.cancel)
                                    .await
                            }
                            Err(error) => Err(error),
                        }
                    }
                    RelationalNode::Distributed(node) => {
                        crate::distributed::execute(self, &ctx, node).await
                    }
                    _ => {
                        self.execute_scan(&ctx, ctx.plan, Some(Arc::clone(&progress)))
                            .await
                    }
                },
            }
        };
        self.logs.process_end(&query_id);
        // `025` W7 `T220` (`FR-CH-247`): a security-relevant statement leaves one
        // audit record whether it succeeded or was refused. The record names the
        // action, the object and the decision, and never carries SQL text.
        let audit_object = format!(
            "{}.{}",
            ctx.plan.database.as_deref().unwrap_or("default"),
            ctx.plan.table
        );
        let audit_decision = if outcome.is_ok() { "allow" } else { "deny" };
        if matches!(ctx.plan.root, RelationalNode::Ddl(_)) {
            self.audit(&user, "ddl", &audit_object, audit_decision);
        }
        if ctx.plan.database.is_some() {
            if let Ok(descriptor) = self.catalog.lookup(
                ctx.namespace,
                ctx.plan.database.as_deref(),
                &ctx.plan.table,
            ) {
                if spacestorage_query::columnar_ir::is_dictionary_engine(&descriptor.engine) {
                    self.audit(&user, "dictionary", &audit_object, audit_decision);
                }
            }
        }
        // T158: one authoritative finish/exception row per statement. The live
        // process row is gone before the log row is appended, so a concurrent
        // `system.processes` scan never sees a finished statement twice.
        let event_time = logs::now_ms();
        match &outcome {
            Ok(result) => {
                // `FR-CH-131`: a partial distributed result is marked in the
                // statement tag and, durably, in the query-log settings text so
                // an operator never mistakes it for a complete answer.
                if result.tag == "select_partial" {
                    if !settings.is_empty() {
                        settings.push_str(", ");
                    }
                    settings.push_str("distributed_partial_result=1");
                }
                let written_rows = if matches!(ctx.plan.root, RelationalNode::Insert(_)) {
                    result.rows
                } else {
                    0
                };
                let mut row = QueryLogRow::finished(
                    event_time,
                    started_ms,
                    started,
                    query_id,
                    query,
                    user,
                    tenant,
                    result.counters.rows_read,
                    result.counters.bytes_read,
                    written_rows,
                    result.rows,
                    progress.load(Ordering::Relaxed),
                    settings,
                );
                row.is_initial_query = u8::from(initial_query);
                self.logs.record_query(row);
            }
            Err(error) => {
                let (code, message) = exec_exception(error);
                let mut row = QueryLogRow::failed(
                    event_time,
                    started_ms,
                    started,
                    query_id,
                    query,
                    user,
                    tenant,
                    code,
                    message,
                    matches!(error, ExecError::Cancelled),
                    cancelled_at_start,
                    settings,
                );
                row.is_initial_query = u8::from(initial_query);
                self.logs.record_query(row);
            }
        }
        outcome
    }

    fn admission(&self) -> &AdmissionController {
        &self.admission
    }

    /// `FR-CH-230`: cancel one live statement by the id its `system.processes`
    /// row advertises. The console authorizes the id by reading that row on the
    /// caller's own session first; this only flips the statement's token.
    fn cancel_process(&self, query_id: &str) -> bool {
        self.logs.cancel(query_id)
    }
}

/// What one catch-up pass did. Real counters, not a decoration: the gate asserts
/// enqueue/pull/failure transitions.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ReplicationTick {
    pub enqueued: u64,
    pub pulled: u64,
    pub failed: u64,
    pub postponed: u64,
}

/// The TCP port a declared replica address names, or `0` for an in-process
/// address (`inproc://…`) that has no port. Never a guessed default.
fn address_port(address: &str) -> u16 {
    address
        .rsplit_once(':')
        .and_then(|(_, port)| port.parse::<u16>().ok())
        .unwrap_or(0)
}

/// The group high-water position of a part set: max sequence plus one.
pub(crate) fn position_of(parts: &[PartIdentity]) -> u64 {
    parts
        .iter()
        .map(|part| part.seq.saturating_add(1))
        .max()
        .unwrap_or(0)
}

/// The control-plane representation of a local part set.
pub(crate) fn replicated_parts(parts: &[PartIdentity]) -> Vec<ReplicatedPart> {
    parts
        .iter()
        .map(|part| ReplicatedPart {
            part_name: part.part_name.clone(),
            partition_id: part.partition_id.clone(),
            level: part.level,
            seq: part.seq,
            rows: part.rows,
            footer_crc32: part.footer_crc32,
        })
        .collect()
}

/// Linear backoff with a bounded cap. The next attempt time is recorded in the
/// queue, so a restart preserves the schedule.
fn retry_at(attempts: u32) -> u64 {
    logs::now_ms().saturating_add(u64::from(attempts).saturating_mul(100).min(5_000))
}

/// Flatten the effective settings into the `key=value, key=value` string
/// `system.query_log.settings` carries.
fn settings_text(settings: &BTreeMap<String, String>) -> String {
    settings
        .iter()
        .map(|(key, value)| format!("{key}={value}"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// The ClickHouse exception code/message the finish row records for a failure.
/// The columnar error already carries `clickhouse_code=` for the refusals that
/// have a wire code; everything else is the generic `POCO_EXCEPTION` (1000).
fn exec_exception(error: &ExecError) -> (u32, String) {
    if let ExecError::Msg(message) = error {
        if let Some(code) = message
            .strip_prefix("clickhouse_code=")
            .and_then(|rest| rest.split_whitespace().next())
            .and_then(|code| code.parse::<u32>().ok())
        {
            return (code, message.clone());
        }
    }
    let code = match error {
        ExecError::Cancelled => 394,
        ExecError::Timeout | ExecError::QuorumUnsatisfiable => 159,
        ExecError::Admission { .. } => 202,
        ExecError::LimitExceeded(_) => 241,
        ExecError::NotSupported(_) | ExecError::NotSupportedByType { .. } => 48,
        _ => 1000,
    };
    (code, error.to_string())
}

/// Every `Scan` in a plan, including scans inside `EXISTS`/scalar subquery
/// expressions. Duplicate `(source, alias)` pairs are collapsed so a plan that
/// reads the same table twice resolves it once.
pub(crate) fn collect_scans(node: &RelationalNode) -> Vec<spacestorage_query::relational::ScanNode> {
    use spacestorage_query::relational::{Expr, ScanNode};
    let mut scans: Vec<ScanNode> = Vec::new();
    fn add(scans: &mut Vec<ScanNode>, scan: &ScanNode) {
        if scans
            .iter()
            .any(|existing| existing.source == scan.source && existing.alias == scan.alias)
        {
            return;
        }
        let scan = scan.clone();
        // A multi-source plan reads every source column so joined output
        // positions stay stable. The single-source path keeps its projection.
        scans.push(scan);
    }
    fn walk(node: &RelationalNode, scans: &mut Vec<ScanNode>) {
        match node {
            RelationalNode::Scan(scan) => add(scans, scan),
            RelationalNode::Values(values) => {
                for row in &values.rows {
                    for expr in row {
                        walk_expr(expr, scans);
                    }
                }
            }
            RelationalNode::Filter(filter) => {
                walk_expr(&filter.predicate, scans);
                walk(&filter.input, scans);
            }
            RelationalNode::Project(project) => {
                for item in &project.items {
                    walk_expr(&item.expr, scans);
                }
                walk(&project.input, scans);
            }
            RelationalNode::ArrayJoin(join) => {
                for item in &join.items {
                    walk_expr(&item.expr, scans);
                }
                walk(&join.input, scans);
            }
            RelationalNode::Sort(sort) => {
                for key in &sort.keys {
                    walk_expr(&key.expr, scans);
                }
                walk(&sort.input, scans);
            }
            RelationalNode::Limit(limit) => walk(&limit.input, scans),
            RelationalNode::Insert(insert) => walk(&insert.input, scans),
            RelationalNode::Explain(explain) => walk(&explain.input, scans),
            RelationalNode::Join(join) => {
                walk(&join.left, scans);
                walk(&join.right, scans);
                if let Some(residual) = &join.residual {
                    walk_expr(residual, scans);
                }
            }
            RelationalNode::Aggregate(aggregate) => {
                for expr in &aggregate.group_by {
                    walk_expr(expr, scans);
                }
                for call in &aggregate.aggregates {
                    for arg in &call.args {
                        walk_expr(arg, scans);
                    }
                }
                for output in &aggregate.outputs {
                    walk_expr(&output.expr, scans);
                }
                if let Some(having) = &aggregate.having {
                    walk_expr(having, scans);
                }
                walk(&aggregate.input, scans);
            }
            RelationalNode::Window(window) => {
                for call in &window.calls {
                    for expr in &call.partition_by {
                        walk_expr(expr, scans);
                    }
                    for key in &call.order_by {
                        walk_expr(&key.expr, scans);
                    }
                    for arg in &call.args {
                        walk_expr(arg, scans);
                    }
                }
                for output in &window.outputs {
                    walk_expr(&output.expr, scans);
                }
                walk(&window.input, scans);
            }
            RelationalNode::SetOp(setop) => {
                for input in &setop.inputs {
                    walk(input, scans);
                }
            }
            RelationalNode::Ddl(_) => {}
            RelationalNode::Catalog(_) => {}
            RelationalNode::Distributed(_) => {}
            RelationalNode::TableFunction(_) => {}
        }
    }
    fn walk_expr(expr: &Expr, scans: &mut Vec<ScanNode>) {
        match expr {
            Expr::ScalarSubquery(node) => walk(node, scans),
            Expr::Exists { subquery, .. } => walk(subquery, scans),
            Expr::Unary { expr, .. } => walk_expr(expr, scans),
            Expr::Cast { expr, .. } => walk_expr(expr, scans),
            Expr::Call { args, .. } => {
                for arg in args {
                    walk_expr(arg, scans);
                }
            }
            Expr::Binary { left, right, .. } => {
                walk_expr(left, scans);
                walk_expr(right, scans);
            }
            Expr::Between {
                expr, low, high, ..
            } => {
                walk_expr(expr, scans);
                walk_expr(low, scans);
                walk_expr(high, scans);
            }
            Expr::InList { expr, list, .. } => {
                walk_expr(expr, scans);
                for item in list {
                    walk_expr(item, scans);
                }
            }
            Expr::Column(_)
            | Expr::Literal(_)
            | Expr::GroupKey(_)
            | Expr::AggregateRef(_)
            | Expr::WindowRef(_) => {}
        }
    }
    walk(node, &mut scans);
    // A multi-source plan reads every column so joined output positions are the
    // concatenation of source columns; the single-source path keeps its
    // projection and the W1 limit hint.
    if scans.len() > 1 {
        for scan in &mut scans {
            scan.projection.clear();
        }
    }
    scans
}

/// Whether the plan root has no source table to resolve: an `EXPLAIN` over a
/// described-but-unexecuted DDL/INSERT statement, or a catalog statement whose
/// rows the front end already computed. Neither scans a user table.
fn plan_has_scan(node: &RelationalNode) -> bool {
    match node {
        RelationalNode::Scan(_) | RelationalNode::Insert(_) => true,
        RelationalNode::Values(_)
        | RelationalNode::TableFunction(_)
        | RelationalNode::Ddl(_)
        | RelationalNode::Distributed(_)
        | RelationalNode::Catalog(_) => false,
        RelationalNode::Filter(filter) => plan_has_scan(&filter.input),
        RelationalNode::ArrayJoin(join) => plan_has_scan(&join.input),
        RelationalNode::Project(project) => plan_has_scan(&project.input),
        RelationalNode::Sort(sort) => plan_has_scan(&sort.input),
        RelationalNode::Limit(limit) => plan_has_scan(&limit.input),
        RelationalNode::Join(join) => plan_has_scan(&join.left) || plan_has_scan(&join.right),
        RelationalNode::Aggregate(aggregate) => plan_has_scan(&aggregate.input),
        RelationalNode::Window(window) => plan_has_scan(&window.input),
        RelationalNode::SetOp(setop) => setop.inputs.iter().any(plan_has_scan),
        RelationalNode::Explain(explain) => plan_has_scan(&explain.input),
    }
}

fn is_source_less_explain(plan: &RelationalPlan) -> bool {
    match &plan.root {
        RelationalNode::Catalog(_) => true,
        RelationalNode::Explain(explain) => matches!(
            explain.input.as_ref(),
            RelationalNode::Ddl(_) | RelationalNode::Insert(_)
        ),
        _ => false,
    }
}

/// A zero-column rendering context for [`is_source_less_explain`]: the explain
/// arm never scans or projects, it only renders the node tree.
fn source_less_descriptor(namespace: &str, plan: &RelationalPlan) -> ColumnarTableInfo {
    let database = plan.database.clone().unwrap_or_else(|| "default".into());
    ColumnarTableInfo {
        table_id: Uuid::nil(),
        namespace: namespace.to_string(),
        database: database.clone(),
        name: plan.table.clone(),
        engine: "MergeTree".into(),
        columns: Vec::new(),
        order_by: Vec::new(),
        primary_key: Vec::new(),
        partition_by: spacestorage_query::columnar_ir::PartitionSpec::None,
        schema_version: 1,
        index_granularity: 8192,
        settings: BTreeMap::new(),
        create_query: String::new(),
        sample_by: None,
        source: TableSource::User {
            database,
            table: plan.table.clone(),
        },
    }
}

/// A conservative prune for one source of a multi-source plan: every column,
/// no key ranges. Correctness never depends on pruning; the single-source path
/// still uses the full `analyze`.
pub(crate) fn full_prune(descriptor: &ColumnarTableInfo) -> ColumnarPrune {
    let ordinals: Vec<u16> = descriptor.columns.iter().map(|column| column.ordinal).collect();
    ColumnarPrune {
        table: descriptor.name.clone(),
        partitions: Vec::new(),
        partition_pruned: false,
        key_ranges: Vec::new(),
        skip_probes: Vec::new(),
        filter_ranges: Vec::new(),
        projected_columns: ordinals.clone(),
        limit_hint: None,
        read_columns: u16::try_from(ordinals.len()).unwrap_or(u16::MAX),
        projection: None,
        source: descriptor.source.clone(),
    }
}

pub(crate) fn empty_manifest(table_id: Uuid) -> ManifestFile {
    ManifestFile {
        version: crate::manifest::MANIFEST_VERSION,
        generation: 1,
        table_id,
        schema_version: 1,
        next_part_seq: 1,
        next_block_seq: 1,
        flushed_lsn: 0,
        parts: Vec::new(),
    }
}

pub(crate) fn part_name(partition: &str, level: u8, seq: u64) -> String {
    if partition.is_empty() {
        format!("{level}-{seq}.part")
    } else {
        format!("{partition}/{level}-{seq}.part")
    }
}

pub(crate) fn order_by_ordinals(info: &ColumnarTableInfo) -> Result<Vec<u16>, ColumnarError> {
    let mut out = Vec::with_capacity(info.order_by.len());
    for name in &info.order_by {
        let column = info.columns.iter().find(|column| &column.name == name).ok_or_else(|| {
            ColumnarError::bad_argument("order_by", format!("unknown column {name}"))
        })?;
        out.push(column.ordinal);
    }
    if out.is_empty() {
        return Err(ColumnarError::bad_argument("order_by", "empty key"));
    }
    Ok(out)
}

/// Parse the stored DEFAULT text back to a literal of the declared domain.
pub(crate) fn default_value(
    domain: ValueDomain,
    default: Option<&str>,
) -> Result<LiteralValue, ColumnarError> {
    // `FR-CH-047/060`: a Nullable column with no DEFAULT defaults to NULL; an
    // explicit `DEFAULT NULL` is the same; any other default is the inner type.
    if let ValueDomain::Nullable { inner } = &domain {
        return match default {
            None => Ok(LiteralValue::Null),
            Some(text) if text.trim().eq_ignore_ascii_case("NULL") => Ok(LiteralValue::Null),
            _ => default_value((**inner).clone(), default),
        };
    }
    if let ValueDomain::LowCardinality { inner, .. } = &domain {
        return default_value((**inner).clone(), default);
    }
    let Some(text) = default else {
        return Err(ColumnarError::bad_argument(
            "insert_default",
            "column has no DEFAULT",
        ));
    };
    let text = text.trim();
    let unquoted = text
        .strip_prefix('\'')
        .and_then(|rest| rest.strip_suffix('\''))
        .unwrap_or(text);
    Ok(match domain {
        ValueDomain::Uint8
        | ValueDomain::Uint16
        | ValueDomain::Uint32
        | ValueDomain::Uint64 => LiteralValue::UInt(unquoted.parse().map_err(|_| {
            ColumnarError::bad_argument("insert_default", format!("{text} is not an unsigned integer"))
        })?),
        ValueDomain::Int8
        | ValueDomain::Int16
        | ValueDomain::Int32
        | ValueDomain::Int64 => LiteralValue::Int(unquoted.parse().map_err(|_| {
            ColumnarError::bad_argument("insert_default", format!("{text} is not an integer"))
        })?),
        ValueDomain::Float64 => LiteralValue::Float(unquoted.parse().map_err(|_| {
            ColumnarError::bad_argument("insert_default", format!("{text} is not a float"))
        })?),
        ValueDomain::Utf8 => LiteralValue::String(unquoted.to_string()),
        ValueDomain::FixedString { len } => {
            let mut bytes = unquoted.as_bytes().to_vec();
            bytes.resize(len as usize, 0);
            LiteralValue::FixedString(bytes)
        }
        ValueDomain::Date => LiteralValue::Date(unquoted.parse().map_err(|_| {
            ColumnarError::bad_argument("insert_default", format!("{text} is not a date"))
        })?),
        ValueDomain::DateTime => LiteralValue::DateTime(unquoted.parse().map_err(|_| {
            ColumnarError::bad_argument("insert_default", format!("{text} is not a datetime"))
        })?),
        ValueDomain::Uint128 => LiteralValue::UInt128(unquoted.parse().map_err(|_| {
            ColumnarError::bad_argument("insert_default", format!("{text} is not a UInt128"))
        })?),
        ValueDomain::Int128 => LiteralValue::Int128(unquoted.parse().map_err(|_| {
            ColumnarError::bad_argument("insert_default", format!("{text} is not an Int128"))
        })?),
        ValueDomain::Uint256 => LiteralValue::UInt256(
            spacestorage_types::Uint256::from_decimal_str(unquoted).ok_or_else(|| {
                ColumnarError::bad_argument("insert_default", format!("{text} is not a UInt256"))
            })?,
        ),
        ValueDomain::Int256 => LiteralValue::Int256(
            spacestorage_types::Int256::from_decimal_str(unquoted).ok_or_else(|| {
                ColumnarError::bad_argument("insert_default", format!("{text} is not an Int256"))
            })?,
        ),
        ValueDomain::Float32 => LiteralValue::Float32(unquoted.parse().map_err(|_| {
            ColumnarError::bad_argument("insert_default", format!("{text} is not a Float32"))
        })?),
        ValueDomain::Bool => LiteralValue::Bool(match unquoted.to_ascii_lowercase().as_str() {
            "1" | "true" => true,
            "0" | "false" => false,
            _ => {
                return Err(ColumnarError::bad_argument(
                    "insert_default",
                    format!("{text} is not a Bool"),
                ))
            }
        }),
        ValueDomain::Uuid => LiteralValue::Uuid(
            *uuid::Uuid::parse_str(unquoted)
                .map_err(|_| {
                    ColumnarError::bad_argument("insert_default", format!("{text} is not a UUID"))
                })?
                .as_bytes(),
        ),
        ValueDomain::Ipv4 => LiteralValue::Ipv4(u32::from_be_bytes(
            unquoted
                .parse::<std::net::Ipv4Addr>()
                .map_err(|_| {
                    ColumnarError::bad_argument("insert_default", format!("{text} is not an IPv4"))
                })?
                .octets(),
        )),
        ValueDomain::Ipv6 => LiteralValue::Ipv6(
            unquoted
                .parse::<std::net::Ipv6Addr>()
                .map_err(|_| {
                    ColumnarError::bad_argument("insert_default", format!("{text} is not an IPv6"))
                })?
                .octets(),
        ),
        ValueDomain::Date32 => LiteralValue::Date32(unquoted.parse().map_err(|_| {
            ColumnarError::bad_argument("insert_default", format!("{text} is not a Date32"))
        })?),
        ValueDomain::DateTime64 { precision, .. } => LiteralValue::DateTime64 {
            ticks: unquoted.parse().map_err(|_| {
                ColumnarError::bad_argument("insert_default", format!("{text} is not a DateTime64"))
            })?,
            precision,
        },
        ValueDomain::Decimal { precision, scale } => LiteralValue::Decimal(
            spacestorage_types::DecimalValue::parse(unquoted, precision, scale).map_err(|error| {
                ColumnarError::bad_argument("insert_default", error.to_string())
            })?,
        ),
        ValueDomain::Enum8 { mapping } | ValueDomain::Enum16 { mapping } => {
            let value = mapping.value_for(unquoted).ok_or_else(|| {
                ColumnarError::bad_argument(
                    "insert_default",
                    format!("{text} is not a declared Enum name"),
                )
            })?;
            LiteralValue::Enum {
                value,
                name: unquoted.to_string(),
            }
        }
        other => {
            return Err(ColumnarError::bad_argument(
                "insert_default",
                format!("{} has no W3 default", other.report_name()),
            ))
        }
    })
}

/// The partition cell for one row (`contracts/part-format.md` §2).
pub(crate) fn partition_id(
    info: &ColumnarTableInfo,
    columns: &BTreeMap<u16, Vec<LiteralValue>>,
    row: usize,
) -> Result<String, ColumnarError> {
    use spacestorage_query::columnar_ir::PartitionSpec;
    let value = |name: &str| -> Result<&LiteralValue, ColumnarError> {
        let column = info
            .columns
            .iter()
            .find(|column| column.name == name)
            .ok_or_else(|| ColumnarError::bad_argument("partition_by", format!("unknown column {name}")))?;
        columns
            .get(&column.ordinal)
            .and_then(|values| values.get(row))
            .ok_or_else(|| {
                ColumnarError::bad_argument(
                    "partition_by",
                    format!("column {name} was not decoded"),
                )
            })
    };
    Ok(match &info.partition_by {
        PartitionSpec::None => String::new(),
        PartitionSpec::ToYYYYMM { column } => {
            let (year, month, _) = date_parts(value(column)?)?;
            format!("{year:04}{month:02}")
        }
        PartitionSpec::ToYYYYMMDD { column } => {
            let (year, month, day) = date_parts(value(column)?)?;
            format!("{year:04}{month:02}{day:02}")
        }
        PartitionSpec::Column { column } => crate::format::value_text(
            ValueDomain::Date,
            value(column)?,
        )?,
    })
}

fn date_parts(value: &LiteralValue) -> Result<(i32, u32, u32), ColumnarError> {
    let days = match value {
        LiteralValue::Date(days) => *days,
        LiteralValue::DateTime(seconds) => i32::try_from(seconds.div_euclid(86_400)).unwrap_or(i32::MAX),
        other => {
            return Err(ColumnarError::type_mismatch(
                "partition_by",
                format!("{other:?} is not a date"),
            ))
        }
    };
    Ok(spacestorage_query::columnar_ir::civil_from_days(days))
}

fn column_domain(descriptor: &ColumnarTableInfo, ordinal: u16) -> ValueDomain {
    descriptor
        .columns
        .iter()
        .find(|column| column.ordinal == ordinal)
        .map(|column| column.domain.clone())
        .unwrap_or(ValueDomain::Uint64)
}

fn literal_bytes_dataset(data: &crate::exec::DataSet) -> u64 {
    data.columns
        .values()
        .flat_map(|values| values.iter())
        .map(crate::exec::literal_bytes)
        .sum()
}

fn join_key_ordinals(descriptor: &ColumnarTableInfo, args: &[String]) -> Vec<u16> {
    let keys: Vec<u16> = args
        .iter()
        .skip(2)
        .filter_map(|name| {
            descriptor
                .columns
                .iter()
                .find(|column| &column.name == name)
                .map(|column| column.ordinal)
        })
        .collect();
    if keys.is_empty() {
        descriptor.columns.iter().map(|column| column.ordinal).collect()
    } else {
        keys
    }
}

/// Return the incoming row indices to keep. `keys == None` deduplicates the whole
/// row; `Some(ordinals)` deduplicates on just those columns. The comparison is
/// against both the existing in-memory rows and earlier rows of the same batch.
fn dedupe_rows(
    descriptor: &ColumnarTableInfo,
    existing: Option<&crate::exec::DataSet>,
    columns: &BTreeMap<u16, Vec<LiteralValue>>,
    row_count: usize,
    keys: Option<&[u16]>,
) -> Vec<usize> {
    let ordinals: Vec<u16> = keys
        .map(|keys| keys.to_vec())
        .unwrap_or_else(|| descriptor.columns.iter().map(|column| column.ordinal).collect());
    let mut seen: std::collections::BTreeSet<Vec<u8>> = std::collections::BTreeSet::new();
    if let Some(existing) = existing {
        for row in 0..existing.rows {
            seen.insert(row_tuple(descriptor, &existing.columns, &ordinals, row));
        }
    }
    let mut keep = Vec::new();
    for row in 0..row_count {
        let key = row_tuple(descriptor, columns, &ordinals, row);
        if seen.insert(key) {
            keep.push(row);
        }
    }
    keep
}

fn row_tuple(
    descriptor: &ColumnarTableInfo,
    columns: &BTreeMap<u16, Vec<LiteralValue>>,
    ordinals: &[u16],
    row: usize,
) -> Vec<u8> {
    let mut key = Vec::new();
    for ordinal in ordinals {
        let domain = column_domain(descriptor, *ordinal);
        let bytes = columns
            .get(ordinal)
            .and_then(|values| values.get(row))
            .and_then(|value| spacestorage_query::columnar_ir::encode_key(domain, value))
            .unwrap_or_default();
        key.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
        key.extend_from_slice(&bytes);
    }
    key
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plain::encode_column;
    use spacestorage_query::columnar_ir::{ColumnDef, PartitionSpec};
    use spacestorage_query::relational::LiteralValue;
    use std::collections::BTreeMap;
    use std::time::Duration;

    fn block(block_seq: u64, lsn: u64, bytes: usize) -> MemBlock {
        let values: Vec<LiteralValue> = (0..4).map(LiteralValue::UInt).collect();
        let mut plain = encode_column(ValueDomain::Uint64, &values).unwrap();
        plain.resize(bytes.max(plain.len()), 0);
        MemBlock {
            table_id: Uuid::from_u128(1),
            block_seq,
            lsn,
            partition_id: String::new(),
            row_count: 4,
            columns: BTreeMap::from([(
                0,
                BlockColumn {
                    column_id: 0,
                    domain: ValueDomain::Uint64,
                    plain,
                    nulls: None,
                },
            )]),
            min_ts: None,
            max_ts: None,
            accounted_bytes: bytes as u64,
        }
    }

    /// T062: the budget is per table; one table's refusal does not starve another.
    #[test]
    fn memtable_budget_is_per_table_and_refuses_241_with_observed_and_limit() {
        let engine = EngineBudget::new(MemTableConfig {
            max_memtable_bytes: 50,
            max_memtable_blocks: 2,
            flush_interval: Duration::from_secs(1),
        });
        let a = Uuid::from_u128(0xa);
        let b = Uuid::from_u128(0xb);
        engine.admit(a, block(1, 1, 40)).unwrap();
        let error = engine.admit(a, block(2, 2, 40)).unwrap_err();
        assert_eq!(error.code(), 241);
        match error {
            ColumnarError::Quota {
                observed, limit, ..
            } => {
                assert_eq!(observed, 80);
                assert_eq!(limit, 50);
            }
            other => panic!("expected quota, got {other:?}"),
        }
        // The other table is untouched and still admits.
        engine.admit(b, block(1, 1, 40)).unwrap();
        assert_eq!(engine.memtable(a).len(), 1);
        assert_eq!(engine.memtable(b).len(), 1);
        assert_eq!(engine.table_count(), 2);
    }

    fn scan_plan(namespace: &str, table: &str) -> RelationalPlan {
        RelationalPlan {
            ir_version: spacestorage_query::relational::IR_VERSION,
            namespace: namespace.into(),
            database: None,
            table: table.into(),
            root: RelationalNode::Scan(spacestorage_query::relational::ScanNode {
                source: TableSource::User {
                    database: namespace.into(),
                    table: table.into(),
                },
                projection: Vec::new(),
                alias: None,
                final_state: false,
                predicates: Vec::new(),
                sample: None,
            }),
            read_consistency: spacestorage_query::columnar_ir::ReadConsistency::Local,
            settings: Default::default(),
        }
    }

    /// T129: the engine *is* the catalog and the ops seam; a refused system
    /// table keeps its documented code instead of becoming a panic.
    #[tokio::test]
    async fn engine_implements_columnar_catalog_and_ops() {
        let dir = tempfile::tempdir().unwrap();
        let engine = ColumnarEngine::open(
            dir.path().to_path_buf(),
            ColumnarEngineConfig::default(),
        )
        .await
        .unwrap();

        let catalog: &dyn ColumnarCatalog = &*engine;
        let merges = catalog
            .table_info("n", Some("system"), "merges")
            .expect("system.merges descriptor");
        assert!(merges.columns.iter().any(|column| column.name == "table"));
        assert_eq!(merges.name, "merges");

        let ops: Arc<dyn ColumnarOps> = engine.clone();
        assert!(std::ptr::eq(ops.admission(), engine.admission()));
        assert!(ColumnarCapability::supports(&*engine, ColumnarOp::Scan));
        assert!(ColumnarCapability::supports(&*engine, ColumnarOp::System));

        let error = catalog
            .table_info("n", Some("default"), "missing")
            .expect_err("unknown table must refuse");
        assert!(
            error.to_string().contains("clickhouse_code=60"),
            "{error}"
        );
        let databases = catalog
            .table_info("n", Some("system"), "databases")
            .expect("system.databases is built in W5");
        assert_eq!(databases.name, "databases");
        let refused = catalog
            .table_info("n", Some("system"), "zookeeper")
            .expect_err("an unbuilt system table must refuse");
        assert!(
            refused.to_string().contains("clickhouse_code=48"),
            "{refused}"
        );
    }

    /// T129/T130: statements planned through `PlannerEngine` spend the engine's
    /// one admission budget, and a custom `config.admission` is what is used.
    #[tokio::test]
    async fn engine_shares_the_node_admission_controller_with_every_statement() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = ColumnarEngineConfig::default();
        config.admission.max_concurrent_per_node = 1;
        config.admission.max_concurrent_per_namespace = 1;
        let engine = ColumnarEngine::open(dir.path().to_path_buf(), config)
            .await
            .unwrap();

        // The configured budget (not the old hard-coded 256) is live.
        let held = engine.admission().try_acquire("n", 0).unwrap();
        assert!(engine.admission().try_acquire("n", 0).is_err());

        let catalog: spacestorage_query::catalog_exec::SharedCatalog = Arc::new(
            std::sync::RwLock::new(spacestorage_types::ContainerCatalog::new()),
        );
        let mut planner = spacestorage_query::PlannerEngine::with_distributed(catalog, false)
            .with_shared_admission(engine.admission().clone())
            .with_columnar_capability(engine.clone());
        let error = planner
            .execute_relational_typed(
                "n",
                "p",
                "clickhouse",
                scan_plan("n", "t"),
                spacestorage_query::QueryOptions::default(),
                CancelToken::new(),
                None,
            )
            .await
            .expect_err("the only slot is held by the merge");
        assert!(
            matches!(error, ExecError::Admission { .. }),
            "{error:?}"
        );
        drop(held);
    }

    /// T069/T080: `merge_once` publishes one sorted output, replays exactly once
    /// and removes the inputs only after the new generation is durable.
    #[tokio::test]
    async fn merge_once_publishes_one_output_and_drops_the_inputs() {
        use spacestorage_query::columnar_ir::{ColumnDef, PartitionSpec};
        use spacestorage_query::relational::{DdlNode, DdlOp, Expr, InsertNode, TableTarget, ValuesNode};

        fn descriptor() -> ColumnarTableInfo {
            ColumnarTableInfo {
                table_id: Uuid::from_u128(1),
                namespace: "n".into(),
                database: "default".into(),
                name: "t".into(),
                engine: "MergeTree".into(),
                columns: vec![ColumnDef {
                    name: "id".into(),
                    ordinal: 0,
                    domain: ValueDomain::Uint64,
                    nullable: false,
                    default: None,
                    comment: None,
                    codec: None,
                }],
                order_by: vec!["id".into()],
                primary_key: vec![],
                partition_by: PartitionSpec::None,
                schema_version: 1,
                index_granularity: 2,
                settings: BTreeMap::new(),
                create_query: String::new(),
                sample_by: None,
                source: TableSource::User {
                    database: "default".into(),
                    table: "t".into(),
                },
            }
        }

        fn plan(root: RelationalNode) -> RelationalPlan {
            RelationalPlan {
                ir_version: spacestorage_query::relational::IR_VERSION,
                namespace: "n".into(),
                database: Some("default".into()),
                table: "t".into(),
                root,
                read_consistency: spacestorage_query::columnar_ir::ReadConsistency::Local,
                settings: Default::default(),
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let engine = ColumnarEngine::open(
            dir.path().to_path_buf(),
            ColumnarEngineConfig::default(),
        )
        .await
        .unwrap();
        let info = descriptor();
        let create = plan(RelationalNode::Ddl(DdlNode {
            on_cluster: None,
            op: DdlOp::Create {
                info: info.clone(),
                if_not_exists: false,
            },
        }));
        engine
            .execute_relational("n", create, CancelToken::new())
            .await
            .unwrap();

        // Four separate INSERTs produce four level-0 parts (policy threshold 4).
        for chunk in 0..4u64 {
            let rows = (0..2)
                .map(|offset| vec![Expr::Literal(LiteralValue::UInt(chunk * 2 + offset))])
                .collect();
            let insert = plan(RelationalNode::Insert(InsertNode {
                target: TableTarget {
                    database: "default".into(),
                    table: "t".into(),
                },
                columns: vec![spacestorage_query::relational::ColumnRef {
                    relation: None,
                    name: "id".into(),
                    ordinal: 0,
                }],
                input: Box::new(RelationalNode::Values(ValuesNode { rows, width: 1 })),
            }));
            engine
                .execute_relational("n", insert, CancelToken::new())
                .await
                .unwrap();
        }
        let runtime = engine
            .runtime(&engine.catalog().lookup("n", None, "t").unwrap())
            .await
            .unwrap();
        let before = runtime.manifest.pin();
        assert_eq!(before.parts.len(), 4, "one part per acknowledged INSERT");
        let inputs: Vec<String> = before.parts.iter().map(|p| p.part_name.clone()).collect();

        assert!(engine.merge_once("n", "t").await.unwrap());
        let after = runtime.manifest.pin();
        assert_eq!(after.parts.len(), 1, "four inputs become one output");
        assert_eq!(after.generation, before.generation + 1);
        for input in &inputs {
            assert!(
                !runtime.dir.join(input).exists(),
                "an input is deleted only after publication: {input}"
            );
        }

        let scan = engine
            .execute_relational(
                "n",
                plan(RelationalNode::Scan(
                    spacestorage_query::relational::ScanNode {
                        source: TableSource::User {
                            database: "default".into(),
                            table: "t".into(),
                        },
                        projection: Vec::new(),
                        alias: None,
                        final_state: false,
                        predicates: Vec::new(),
                        sample: None,
                    },
                )),
                CancelToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(scan.rows, 8, "a plain merge preserves every row");
        assert!(!engine.merge_once("n", "t").await.unwrap(), "nothing left to merge");

        // `T266`/`T104`: the merge is registered in `system.merges` only while it
        // runs. A successful merge leaves no row, and neither does an `S10`
        // cancellation, so `system.merges` can never keep a stale job.
        assert!(engine.live_merges().is_empty(), "a finished merge leaves no row");
        for chunk in 4..8u64 {
            let rows = (0..2)
                .map(|offset| vec![Expr::Literal(LiteralValue::UInt(chunk * 2 + offset))])
                .collect();
            let insert = plan(RelationalNode::Insert(InsertNode {
                target: TableTarget {
                    database: "default".into(),
                    table: "t".into(),
                },
                columns: vec![spacestorage_query::relational::ColumnRef {
                    relation: None,
                    name: "id".into(),
                    ordinal: 0,
                }],
                input: Box::new(RelationalNode::Values(ValuesNode { rows, width: 1 })),
            }));
            engine
                .execute_relational("n", insert, CancelToken::new())
                .await
                .unwrap();
        }
        crate::failpoint::set_for_test(crate::failpoint::site::S10_MERGE_FSYNC_BEFORE_COMMIT);
        let cancelled = engine
            .merge_once("n", "t")
            .await
            .expect_err("S10 cancels the merge after the output is durable");
        crate::failpoint::clear_for_test();
        assert!(matches!(cancelled, ColumnarError::Cancelled), "{cancelled}");
        assert!(
            engine.live_merges().is_empty(),
            "a cancelled merge must not leave a system.merges row"
        );
        assert_eq!(
            runtime.manifest.pin().parts.len(),
            5,
            "the cancelled merge keeps its one output plus the four inputs"
        );
    }

    /// T229: the read path (scan + decode + sort) and the insert row/block build
    /// run on the blocking seam, never on a Tokio worker.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn scan_and_insert_encode_run_on_the_blocking_seam() {
        use spacestorage_query::columnar_ir::{ColumnDef, PartitionSpec};
        use spacestorage_query::relational::{
            DdlNode, DdlOp, Expr, InsertNode, ScanNode, TableTarget, ValuesNode,
        };
        use spacestorage_storage::blocking::ExecContext;

        fn descriptor() -> ColumnarTableInfo {
            ColumnarTableInfo {
                table_id: Uuid::from_u128(1),
                namespace: "n".into(),
                database: "default".into(),
                name: "t".into(),
                engine: "MergeTree".into(),
                columns: vec![ColumnDef {
                    name: "id".into(),
                    ordinal: 0,
                    domain: ValueDomain::Uint64,
                    nullable: false,
                    default: None,
                    comment: None,
                    codec: None,
                }],
                order_by: vec!["id".into()],
                primary_key: vec![],
                partition_by: PartitionSpec::None,
                schema_version: 1,
                index_granularity: 2,
                settings: BTreeMap::new(),
                create_query: String::new(),
                sample_by: None,
                source: TableSource::User {
                    database: "default".into(),
                    table: "t".into(),
                },
            }
        }

        fn plan(root: RelationalNode) -> RelationalPlan {
            RelationalPlan {
                ir_version: spacestorage_query::relational::IR_VERSION,
                namespace: "n".into(),
                database: Some("default".into()),
                table: "t".into(),
                root,
                read_consistency: spacestorage_query::columnar_ir::ReadConsistency::Local,
                settings: Default::default(),
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let engine = ColumnarEngine::open(
            dir.path().to_path_buf(),
            ColumnarEngineConfig::default(),
        )
        .await
        .unwrap();
        engine
            .execute_relational(
                "n",
                plan(RelationalNode::Ddl(DdlNode {
                    on_cluster: None,
                    op: DdlOp::Create {
                        info: descriptor(),
                        if_not_exists: false,
                    },
                })),
                CancelToken::new(),
            )
            .await
            .unwrap();

        let rows = (0..5)
            .map(|id| vec![Expr::Literal(LiteralValue::UInt(id))])
            .collect();
        engine
            .execute_relational(
                "n",
                plan(RelationalNode::Insert(InsertNode {
                    target: TableTarget {
                        database: "default".into(),
                        table: "t".into(),
                    },
                    columns: vec![spacestorage_query::relational::ColumnRef {
                        relation: None,
                        name: "id".into(),
                        ordinal: 0,
                    }],
                    input: Box::new(RelationalNode::Values(ValuesNode { rows, width: 1 })),
                })),
                CancelToken::new(),
            )
            .await
            .unwrap();

        let encode_sites = engine.seam_log().site("columnar_insert_encode");
        assert!(!encode_sites.is_empty(), "insert build never used the seam");
        assert!(
            encode_sites
                .iter()
                .all(|seam| seam.context == ExecContext::OffWorker),
            "insert build ran on an async worker: {encode_sites:?}"
        );

        let scan = engine
            .execute_relational(
                "n",
                plan(RelationalNode::Scan(ScanNode {
                    source: TableSource::User {
                        database: "default".into(),
                        table: "t".into(),
                    },
                    projection: Vec::new(),
                    alias: None,
                    final_state: false,
                    predicates: Vec::new(),
                    sample: None,
                })),
                CancelToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(scan.rows, 5);
        // T230: one batch per `index_granularity` block, not one collapsed block.
        assert_eq!(scan.batches.len(), 3, "{:?}", scan.batches.len());
        assert!(scan.batches.iter().all(|batch| batch.rows <= 2));

        let scan_sites = engine.seam_log().site("columnar_scan");
        assert!(!scan_sites.is_empty(), "scan never used the seam");
        assert!(
            scan_sites
                .iter()
                .all(|seam| seam.context == ExecContext::OffWorker),
            "scan ran on an async worker: {scan_sites:?}"
        );
    }

    /// T236: startup recovery runs `boot_table` off the Tokio worker. A table
    /// that exists in the WAL forces the boot path; the seam must show
    /// `OffWorker` for the recovery site, never an async worker.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn boot_recovery_runs_on_the_blocking_seam() {
        use spacestorage_query::columnar_ir::{ColumnDef, PartitionSpec};
        use spacestorage_query::relational::{DdlNode, DdlOp};
        use spacestorage_storage::blocking::ExecContext;

        let dir = tempfile::tempdir().unwrap();
        {
            let engine = ColumnarEngine::open(
                dir.path().to_path_buf(),
                ColumnarEngineConfig::default(),
            )
            .await
            .unwrap();
            let plan = RelationalPlan {
                ir_version: spacestorage_query::relational::IR_VERSION,
                namespace: "n".into(),
                database: Some("default".into()),
                table: "t".into(),
                root: RelationalNode::Ddl(DdlNode {
                    on_cluster: None,
                    op: DdlOp::Create {
                        info: ColumnarTableInfo {
                            table_id: Uuid::from_u128(11),
                            namespace: "n".into(),
                            database: "default".into(),
                            name: "t".into(),
                            engine: "MergeTree".into(),
                            columns: vec![ColumnDef {
                                name: "id".into(),
                                ordinal: 0,
                                domain: ValueDomain::Uint64,
                                nullable: false,
                                default: None,
                                comment: None,
                                codec: None,
                            }],
                            order_by: vec!["id".into()],
                            primary_key: Vec::new(),
                            partition_by: PartitionSpec::None,
                            schema_version: 1,
                            index_granularity: 2,
                            settings: BTreeMap::new(),
                            create_query: String::new(),
                            sample_by: None,
                            source: TableSource::User {
                                database: "default".into(),
                                table: "t".into(),
                            },
                        },
                        if_not_exists: false,
                    },
                }),
                read_consistency: spacestorage_query::columnar_ir::ReadConsistency::Local,
                settings: Default::default(),
            };
            engine
                .execute_relational("n", plan, CancelToken::new())
                .await
                .unwrap();
        }

        // Reopen: the WAL's `CreateTable` drives `recover` → `boot_table`.
        let engine = ColumnarEngine::open(
            dir.path().to_path_buf(),
            ColumnarEngineConfig::default(),
        )
        .await
        .unwrap();
        let sites = engine
            .seam_log()
            .site(crate::recovery::BOOT_RECOVERY_SITE);
        assert!(
            !sites.is_empty(),
            "boot recovery never recorded the blocking seam"
        );
        assert!(
            sites.iter().all(|seam| seam.context == ExecContext::OffWorker),
            "boot recovery ran on an async worker: {sites:?}"
        );
    }

    /// T237: a `SELECT` whose buffered result crosses the declared budget is
    /// refused `241` through admission instead of materializing every row.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn select_over_the_declared_result_budget_refuses_241() {
        use spacestorage_query::columnar_ir::{ColumnDef, PartitionSpec};
        use spacestorage_query::relational::{
            DdlNode, DdlOp, Expr, InsertNode, ScanNode, TableTarget, ValuesNode,
        };

        fn descriptor() -> ColumnarTableInfo {
            ColumnarTableInfo {
                table_id: Uuid::from_u128(12),
                namespace: "n".into(),
                database: "default".into(),
                name: "t".into(),
                engine: "MergeTree".into(),
                columns: vec![ColumnDef {
                    name: "id".into(),
                    ordinal: 0,
                    domain: ValueDomain::Uint64,
                    nullable: false,
                    default: None,
                    comment: None,
                    codec: None,
                }],
                order_by: vec!["id".into()],
                primary_key: Vec::new(),
                partition_by: PartitionSpec::None,
                schema_version: 1,
                index_granularity: 2,
                settings: BTreeMap::new(),
                create_query: String::new(),
                sample_by: None,
                source: TableSource::User {
                    database: "default".into(),
                    table: "t".into(),
                },
            }
        }

        fn plan(root: RelationalNode) -> RelationalPlan {
            RelationalPlan {
                ir_version: spacestorage_query::relational::IR_VERSION,
                namespace: "n".into(),
                database: Some("default".into()),
                table: "t".into(),
                root,
                read_consistency: spacestorage_query::columnar_ir::ReadConsistency::Local,
                settings: Default::default(),
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let mut config = ColumnarEngineConfig::default();
        // Five UInt64 rows cost 5 × 24 = 120 estimated bytes; the budget stops
        // the scan once the buffered granules would pass 100.
        config.read_result_max_bytes = 100;
        let engine = ColumnarEngine::open(dir.path().to_path_buf(), config)
            .await
            .unwrap();
        engine
            .execute_relational(
                "n",
                plan(RelationalNode::Ddl(DdlNode {
                    on_cluster: None,
                    op: DdlOp::Create {
                        info: descriptor(),
                        if_not_exists: false,
                    },
                })),
                CancelToken::new(),
            )
            .await
            .unwrap();
        let rows = (0..5)
            .map(|id| vec![Expr::Literal(LiteralValue::UInt(id))])
            .collect();
        engine
            .execute_relational(
                "n",
                plan(RelationalNode::Insert(InsertNode {
                    target: TableTarget {
                        database: "default".into(),
                        table: "t".into(),
                    },
                    columns: vec![spacestorage_query::relational::ColumnRef {
                        relation: None,
                        name: "id".into(),
                        ordinal: 0,
                    }],
                    input: Box::new(RelationalNode::Values(ValuesNode { rows, width: 1 })),
                })),
                CancelToken::new(),
            )
            .await
            .unwrap();

        let error = engine
            .execute_relational(
                "n",
                plan(RelationalNode::Scan(ScanNode {
                    source: TableSource::User {
                        database: "default".into(),
                        table: "t".into(),
                    },
                    projection: Vec::new(),
                    alias: None,
                    final_state: false,
                    predicates: Vec::new(),
                    sample: None,
                })),
                CancelToken::new(),
            )
            .await
            .unwrap_err();
        assert!(
            format!("{error:?}").contains("clickhouse_code=241"),
            "a SELECT over the declared result budget must refuse 241: {error:?}"
        );
    }

    /// T233: an error after `reserve` releases the charge, so a failed insert
    /// leaves `memtable.bytes()` unchanged and no block behind.
    #[tokio::test]
    async fn failed_insert_leaves_the_memtable_bytes_unchanged() {
        use crate::failpoint::{clear_for_test, set_for_test};

        clear_for_test();

        let dir = tempfile::tempdir().unwrap();
        let engine = ColumnarEngine::open(
            dir.path().to_path_buf(),
            ColumnarEngineConfig::default(),
        )
        .await
        .unwrap();
        let descriptor = ColumnarTableInfo {
            table_id: Uuid::from_u128(7),
            namespace: "n".into(),
            database: "default".into(),
            name: "t".into(),
            engine: "MergeTree".into(),
            columns: vec![ColumnDef {
                name: "id".into(),
                ordinal: 0,
                domain: ValueDomain::Uint64,
                nullable: false,
                default: None,
                comment: None,
                codec: None,
            }],
            order_by: vec!["id".into()],
            primary_key: Vec::new(),
            partition_by: PartitionSpec::None,
            schema_version: 1,
            index_granularity: 2,
            settings: BTreeMap::new(),
            create_query: String::new(),
            sample_by: None,
            source: TableSource::User {
                database: "default".into(),
                table: "t".into(),
            },
        };
        let runtime = engine.runtime(&descriptor).await.unwrap();
        let insert = crate::wal::InsertBlock {
            block_seq: 0,
            schema_version: 1,
            partition_id: String::new(),
            row_count: 1,
            columns: BTreeMap::from([(
                0,
                BlockColumn {
                    column_id: 0,
                    domain: ValueDomain::Uint64,
                    plain: encode_column(ValueDomain::Uint64, &[LiteralValue::UInt(1)])
                        .unwrap(),
                    nulls: None,
                },
            )]),
            min_ts: None,
            max_ts: None,
        };
        let accounted = insert.accounted_bytes();
        let before = runtime.memtable.bytes();

        // S2 fails after the WAL append but before the block is durable.
        set_for_test(crate::failpoint::site::S2_PARTIAL_FLUSH);
        let error = engine.append_insert(&runtime, insert).await.unwrap_err();
        clear_for_test();

        assert!(matches!(error, ColumnarError::Cancelled), "{error:?}");
        assert_eq!(
            runtime.memtable.bytes(),
            before,
            "the reserved {accounted} bytes must be released"
        );
        assert_eq!(runtime.memtable.len(), 0);
    }

    /// T233: a failed flush re-charges the blocks it drained, so the memtable
    /// budget is restored for the retry instead of undercounting.
    #[tokio::test]
    async fn failed_flush_restores_the_memtable_bytes() {
        use crate::failpoint::{clear_for_test, set_for_test};

        clear_for_test();

        let dir = tempfile::tempdir().unwrap();
        let engine = ColumnarEngine::open(
            dir.path().to_path_buf(),
            ColumnarEngineConfig::default(),
        )
        .await
        .unwrap();
        let descriptor = ColumnarTableInfo {
            table_id: Uuid::from_u128(8),
            namespace: "n".into(),
            database: "default".into(),
            name: "t".into(),
            engine: "MergeTree".into(),
            columns: vec![ColumnDef {
                name: "id".into(),
                ordinal: 0,
                domain: ValueDomain::Uint64,
                nullable: false,
                default: None,
                comment: None,
                codec: None,
            }],
            order_by: vec!["id".into()],
            primary_key: Vec::new(),
            partition_by: PartitionSpec::None,
            schema_version: 1,
            index_granularity: 2,
            settings: BTreeMap::new(),
            create_query: String::new(),
            sample_by: None,
            source: TableSource::User {
                database: "default".into(),
                table: "t".into(),
            },
        };
        let runtime = engine.runtime(&descriptor).await.unwrap();
        let insert = crate::wal::InsertBlock {
            block_seq: 0,
            schema_version: 1,
            partition_id: String::new(),
            row_count: 1,
            columns: BTreeMap::from([(
                0,
                BlockColumn {
                    column_id: 0,
                    domain: ValueDomain::Uint64,
                    plain: encode_column(ValueDomain::Uint64, &[LiteralValue::UInt(1)])
                        .unwrap(),
                    nulls: None,
                },
            )]),
            min_ts: None,
            max_ts: None,
        };
        let lsn = engine.append_insert(&runtime, insert).await.unwrap();
        let before = runtime.memtable.bytes();
        assert!(before > 0);
        assert_eq!(runtime.memtable.len(), 1);

        // S6 fails after the part is written but before the manifest lists it.
        set_for_test(crate::failpoint::site::S6_PART_FSYNC_BEFORE_MANIFEST);
        let error = engine.flush_table(&runtime, lsn).await.unwrap_err();
        clear_for_test();

        assert!(matches!(error, ColumnarError::Cancelled), "{error:?}");
        assert_eq!(
            runtime.memtable.bytes(),
            before,
            "a rolled-back flush must re-charge the drained blocks"
        );
        assert_eq!(runtime.memtable.len(), 1, "the block is back for a retry");
    }

    /// T247: a flush that fails after the first partition was written restores
    /// every drained block, across partitions, without losing or duplicating a
    /// row. The retry then publishes exactly those rows once.
    ///
    /// The flush runs inline from the insert path, so the failure here is the
    /// same one a flushing `INSERT` sees; the restored blocks are shared `Arc`s,
    /// not deep copies, and must still come back whole.
    #[tokio::test]
    async fn failed_multi_partition_flush_restores_every_block_exactly_once() {
        use crate::failpoint::{clear_for_test, set_for_test};
        use spacestorage_query::relational::{
            DdlNode, DdlOp, Expr, InsertNode, ScanNode, TableTarget, ValuesNode,
        };

        clear_for_test();

        let dir = tempfile::tempdir().unwrap();
        let engine = ColumnarEngine::open(
            dir.path().to_path_buf(),
            ColumnarEngineConfig::default(),
        )
        .await
        .unwrap();
        let descriptor = ColumnarTableInfo {
            table_id: Uuid::from_u128(24),
            namespace: "n".into(),
            database: "default".into(),
            name: "t".into(),
            engine: "MergeTree".into(),
            columns: vec![
                ColumnDef {
                    name: "id".into(),
                    ordinal: 0,
                    domain: ValueDomain::Uint64,
                    nullable: false,
                    default: None,
                    comment: None,
                    codec: None,
                },
                ColumnDef {
                    name: "d".into(),
                    ordinal: 1,
                    domain: ValueDomain::Date,
                    nullable: false,
                    default: None,
                    comment: None,
                    codec: None,
                },
            ],
            order_by: vec!["id".into()],
            primary_key: Vec::new(),
            // One row per partition, so three rows become three blocks in three
            // partitions: the failure lands after the first part write.
            partition_by: PartitionSpec::Column {
                column: "d".into(),
            },
            schema_version: 1,
            index_granularity: 4,
            settings: BTreeMap::new(),
            create_query: String::new(),
            sample_by: None,
            source: TableSource::User {
                database: "default".into(),
                table: "t".into(),
            },
        };
        let plan = |root: RelationalNode| RelationalPlan {
            ir_version: spacestorage_query::relational::IR_VERSION,
            namespace: "n".into(),
            database: Some("default".into()),
            table: "t".into(),
            root,
            read_consistency: spacestorage_query::columnar_ir::ReadConsistency::Local,
            settings: Default::default(),
        };
        // `PARTITION BY d`: each row lands in its own date partition.
        let insert = |rows: &[(u64, i32)]| {
            let values = rows
                .iter()
                .map(|(id, day)| {
                    vec![
                        Expr::Literal(LiteralValue::UInt(*id)),
                        Expr::Literal(LiteralValue::Date(*day)),
                    ]
                })
                .collect();
            RelationalNode::Insert(InsertNode {
                target: TableTarget {
                    database: "default".into(),
                    table: "t".into(),
                },
                columns: vec![
                    spacestorage_query::relational::ColumnRef {
                        relation: None,
                        name: "id".into(),
                        ordinal: 0,
                    },
                    spacestorage_query::relational::ColumnRef {
                        relation: None,
                        name: "d".into(),
                        ordinal: 1,
                    },
                ],
                input: Box::new(RelationalNode::Values(ValuesNode {
                    rows: values,
                    width: 2,
                })),
            })
        };

        engine
            .execute_relational(
                "n",
                plan(RelationalNode::Ddl(DdlNode {
                    on_cluster: None,
                    op: DdlOp::Create {
                        info: descriptor,
                        if_not_exists: false,
                    },
                })),
                CancelToken::new(),
            )
            .await
            .unwrap();
        // The durable prefix: three parts, one row each.
        engine
            .execute_relational(
                "n",
                plan(insert(&[(1, 0), (2, 1), (3, 2)])),
                CancelToken::new(),
            )
            .await
            .unwrap();

        // S6 fails after the first partition's part is written, before the
        // manifest names it: the inline flush must restore all three blocks.
        set_for_test(crate::failpoint::site::S6_PART_FSYNC_BEFORE_MANIFEST);
        let error = engine
            .execute_relational(
                "n",
                plan(insert(&[(4, 3), (5, 4), (6, 5)])),
                CancelToken::new(),
            )
            .await
            .unwrap_err();
        clear_for_test();
        assert!(
            error.to_string().contains("name=cancelled"),
            "a flush failure must surface as the statement error: {error:?}"
        );

        let runtime = engine
            .runtime(&engine.catalog().lookup("n", Some("default"), "t").unwrap())
            .await
            .unwrap();
        let restored = runtime.memtable.blocks();
        assert_eq!(restored.len(), 3, "every drained block is back");
        let expected: Vec<String> = (3..=5)
            .map(|day| {
                crate::format::value_text(ValueDomain::Date, &LiteralValue::Date(day)).unwrap()
            })
            .collect();
        let mut partitions: Vec<String> = restored
            .iter()
            .map(|block| block.partition_id.clone())
            .collect();
        partitions.sort_unstable();
        assert_eq!(partitions, expected, "all partitions restored");
        let rows: u32 = restored.iter().map(|block| block.row_count).sum();
        assert_eq!(rows, 3, "no restored block lost or duplicated a row");
        assert_eq!(
            runtime.memtable.bytes(),
            restored.iter().map(|block| block.accounted_bytes).sum::<u64>(),
            "the restore re-charges exactly the drained bytes"
        );
        // The failure really happened after the first partition's part was
        // written: its file is on disk but no manifest generation names it.
        let first_part_dir = runtime.dir.join(&expected[0]);
        let orphans: Vec<_> = std::fs::read_dir(&first_part_dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "part"))
            .collect();
        assert_eq!(orphans.len(), 1, "the first partition's part was written");
        assert!(
            runtime
                .manifest
                .pin()
                .parts
                .iter()
                .all(|part| part.partition_id != expected[0]),
            "the failed flush must not publish a manifest entry"
        );

        // Retry: the same blocks publish once, so the table holds each row once.
        engine.flush("n", None, "t").await.unwrap();
        assert_eq!(runtime.memtable.len(), 0, "the retry drained the blocks");

        let scan = engine
            .execute_relational(
                "n",
                plan(RelationalNode::Scan(ScanNode {
                    source: TableSource::User {
                        database: "default".into(),
                        table: "t".into(),
                    },
                    projection: Vec::new(),
                    alias: None,
                    final_state: false,
                    predicates: Vec::new(),
                    sample: None,
                })),
                CancelToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(scan.rows, 6, "3 durable + 3 retried rows, nothing twice");
        let mut ids: Vec<u64> = Vec::new();
        for batch in &scan.batches {
            let column = batch
                .columns
                .iter()
                .find(|column| column.ordinal == 0)
                .expect("scan projects the id column");
            let values = decode_column(column.domain.clone(), &column.plain, batch.rows as usize).unwrap();
            ids.extend(values.iter().map(|value| match value {
                LiteralValue::UInt(id) => *id,
                other => panic!("unexpected id value {other:?}"),
            }));
        }
        ids.sort_unstable();
        assert_eq!(ids, vec![1, 2, 3, 4, 5, 6]);
    }

    /// T243: the flush path's column assembly (decode/encode/default), the part
    /// directory creation and the DDL/merge directory work all run on the
    /// blocking seam, never on a Tokio worker (constitution II, NFR-CH-002).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn flush_encode_ddl_dirs_and_merge_unlink_run_on_the_blocking_seam() {
        use spacestorage_query::columnar_ir::{ColumnDef, PartitionSpec};
        use spacestorage_query::relational::{
            DdlNode, DdlOp, Expr, InsertNode, TableTarget, ValuesNode,
        };
        use spacestorage_storage::blocking::ExecContext;

        fn descriptor() -> ColumnarTableInfo {
            ColumnarTableInfo {
                table_id: Uuid::from_u128(13),
                namespace: "n".into(),
                database: "default".into(),
                name: "t".into(),
                engine: "MergeTree".into(),
                columns: vec![ColumnDef {
                    name: "id".into(),
                    ordinal: 0,
                    domain: ValueDomain::Uint64,
                    nullable: false,
                    default: None,
                    comment: None,
                    codec: None,
                }],
                order_by: vec!["id".into()],
                primary_key: vec![],
                partition_by: PartitionSpec::None,
                schema_version: 1,
                index_granularity: 2,
                settings: BTreeMap::new(),
                create_query: String::new(),
                sample_by: None,
                source: TableSource::User {
                    database: "default".into(),
                    table: "t".into(),
                },
            }
        }

        fn plan(root: RelationalNode) -> RelationalPlan {
            RelationalPlan {
                ir_version: spacestorage_query::relational::IR_VERSION,
                namespace: "n".into(),
                database: Some("default".into()),
                table: "t".into(),
                root,
                read_consistency: spacestorage_query::columnar_ir::ReadConsistency::Local,
                settings: Default::default(),
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let engine = ColumnarEngine::open(
            dir.path().to_path_buf(),
            ColumnarEngineConfig::default(),
        )
        .await
        .unwrap();
        engine
            .execute_relational(
                "n",
                plan(RelationalNode::Ddl(DdlNode {
                    on_cluster: None,
                    op: DdlOp::Create {
                        info: descriptor(),
                        if_not_exists: false,
                    },
                })),
                CancelToken::new(),
            )
            .await
            .unwrap();
        // Four separate INSERTs produce four level-0 parts (merge threshold 4).
        for chunk in 0..4u64 {
            let rows = (0..2)
                .map(|offset| vec![Expr::Literal(LiteralValue::UInt(chunk * 2 + offset))])
                .collect();
            engine
                .execute_relational(
                    "n",
                    plan(RelationalNode::Insert(InsertNode {
                        target: TableTarget {
                            database: "default".into(),
                            table: "t".into(),
                        },
                        columns: vec![spacestorage_query::relational::ColumnRef {
                            relation: None,
                            name: "id".into(),
                            ordinal: 0,
                        }],
                        input: Box::new(RelationalNode::Values(ValuesNode { rows, width: 1 })),
                    })),
                    CancelToken::new(),
                )
                .await
                .unwrap();
        }

        let assert_off_worker = |site: &str| {
            let sites = engine.seam_log().site(site);
            assert!(!sites.is_empty(), "`{site}` never recorded the seam");
            assert!(
                sites.iter().all(|seam| seam.context == ExecContext::OffWorker),
                "`{site}` ran on an async worker: {sites:?}"
            );
        };
        // The flush assembled/encoded its columns and created the part directory.
        assert_off_worker("columnar_part_encode");
        assert_off_worker("columnar_ddl_dir");

        assert!(engine.merge_once("n", "t").await.unwrap());
        assert_off_worker("columnar_merge_unlink");

        engine
            .execute_relational(
                "n",
                plan(RelationalNode::Ddl(DdlNode {
                    on_cluster: None,
                    op: DdlOp::Drop {
                        database: Some("default".into()),
                        table: "t".into(),
                        if_exists: false,
                    },
                })),
                CancelToken::new(),
            )
            .await
            .unwrap();
        // The DROP's directory removal is on the same seam.
        assert_off_worker("columnar_ddl_dir");
    }

    /// T129/T130: the scheduler handle is the node's stop switch and metrics are
    /// the same instance the executor charges.
    #[tokio::test]
    async fn engine_exposes_the_merge_scheduler_handle_and_metrics() {
        let dir = tempfile::tempdir().unwrap();
        let engine = ColumnarEngine::open(
            dir.path().to_path_buf(),
            ColumnarEngineConfig::default(),
        )
        .await
        .unwrap();
        assert!(std::ptr::eq(engine.metrics(), engine.telemetry()));

        let handle = engine.start_scheduler(SchedulerConfig {
            interval: Duration::from_millis(2),
            shutdown_deadline: Duration::from_millis(200),
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!handle.is_finished(), "the scheduler must still be ticking");
        let stats = handle.shutdown().await;
        assert!(stats.cycles >= 1, "{stats:?}");
    }
}
