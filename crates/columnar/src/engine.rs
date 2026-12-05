//! Columnar engine seams (`025`): the per-table write budget and the
//! `ColumnarEngine` that owns the one catalog, WAL, memtables, manifests and
//! merge registry.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use parking_lot::Mutex;
use tokio::sync::Mutex as AsyncMutex;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use spacestorage_query::admission::{AdmissionController, AdmissionLimits};
use spacestorage_query::capability::{
    ColumnarCapability, ColumnarCatalog, ColumnarExec, ColumnarOp, ColumnarOps, ColumnarResult,
};
use spacestorage_query::columnar_ir::{ColumnarPrune, ColumnarTableInfo, TableSource};
use spacestorage_query::relational::{LiteralValue, RelationalNode, RelationalPlan};
use spacestorage_query::{CancelToken, ExecError};
use spacestorage_storage::blocking::SeamLog;
use spacestorage_storage::metrics::WalMetrics;
use spacestorage_storage::wal::{DriveWal, SyncMode, WalRecordType};
use spacestorage_types::ValueDomain;

use crate::catalog::DescriptorCatalog;
use crate::error::ColumnarError;
use crate::manifest::{
    ManifestFile, ManifestPart, ManifestStore, PublicationObserver,
};
use crate::memtable::{MemBlock, MemTable, MemTableConfig, TableWriteGuard};
use crate::merge::MergePolicy;
use crate::merge::{run_scheduler, SchedulerConfig, SchedulerStats};
use crate::observability::ColumnarMetrics;
use crate::part::writer::{write_part_with, PartWriteRequest, PartWriterConfig};
use crate::plain::{decode_column, encode_column, BlockColumn};
use crate::recovery::boot_table;
use crate::system::{
    self, MergeView, RowSet, SystemInput, TableView,
};
use crate::wal::{Ccp1Body, Ccp1Record, CreateTable, DropTable};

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
    /// `T237`: the declared budget for one buffered `SELECT` result. Crossing it
    /// refuses `241` before the buffer grows without bound.
    pub read_result_max_bytes: u64,
    pub wal_group_wait: Duration,
}

impl Default for ColumnarEngineConfig {
    fn default() -> Self {
        Self {
            memtable: MemTableConfig::default(),
            admission: AdmissionLimits {
                max_concurrent_per_node: 256,
                max_concurrent_per_namespace: 64,
                max_memory: 256 * 1024 * 1024,
                spill: false,
            },
            index_granularity: 8192,
            max_format_buffer_bytes: crate::format::DEFAULT_MAX_FORMAT_BUFFER_BYTES,
            orphan_grace: Duration::from_secs(3600),
            merge: MergePolicy::default(),
            sort_max_bytes: 64 * 1024 * 1024,
            read_result_max_bytes: 64 * 1024 * 1024,
            wal_group_wait: Duration::from_millis(1),
        }
    }
}

/// One live table: its descriptor, durable manifest, memtable and write guard.
#[derive(Debug)]
pub struct TableRuntime {
    pub descriptor: ColumnarTableInfo,
    pub dir: PathBuf,
    pub manifest: Arc<ManifestStore>,
    pub memtable: Arc<MemTable>,
    pub guard: TableWriteGuard,
    pub quarantined: Mutex<Vec<ManifestPart>>,
    flush_lock: AsyncMutex<()>,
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
            guard: TableWriteGuard::new(next_block, next_part),
            quarantined: Mutex::new(Vec::new()),
            flush_lock: AsyncMutex::new(()),
        })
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
            seam: SeamLog::new(),
        });
        engine.recover().await?;
        Ok(engine)
    }

    pub fn catalog(&self) -> &Arc<DescriptorCatalog> {
        &self.catalog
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

    pub fn seam_log(&self) -> &SeamLog {
        &self.seam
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

    /// One scheduler tick: flush every table whose age trigger fired. Merges are
    /// driven by the policy and publish through the same merge registry.
    async fn scheduler_cycle(&self) {
        let now = Instant::now();
        let due: Vec<(String, String)> = {
            let tables = self.tables.lock();
            tables
                .values()
                .filter(|table| table.memtable.should_flush_by_age(now))
                .map(|table| {
                    (
                        table.descriptor.namespace.clone(),
                        table.descriptor.name.clone(),
                    )
                })
                .collect()
        };
        for (namespace, table) in due {
            // A failed flush is retried on the next tick; the age state and
            // memtable survive, so no row is lost.
            let _ = self.flush(&namespace, &table).await;
        }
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
            if let Ok(mut decoded) = Ccp1Record::decode(&record.payload) {
                decoded.lsn = record.lsn;
                out.push(decoded);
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
        let mut ids: BTreeSet<Uuid> = BTreeSet::new();
        for record in records.iter() {
            ids.insert(record.table_id);
        }
        for table_id in ids {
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
                Err(_) => continue,
            };
            let Some(created) = &outcome.replay.created else {
                continue;
            };
            if outcome.replay.dropped_lsn.is_some() {
                continue;
            }
            let descriptor = created.descriptor.clone();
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
            self.insert_runtime(runtime);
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
            let started = Instant::now();
            let meta = spacestorage_storage::blocking::offload(
                &self.seam,
                "columnar_part_write",
                move || -> Result<crate::part::PartMeta, ColumnarError> {
                    seam.record_site("columnar_part_encode");
                    let mut columns: BTreeMap<u16, Vec<LiteralValue>> = BTreeMap::new();
                    for block in &owned_group {
                        for (ordinal, column) in &block.columns {
                            let values = decode_column(
                                column.domain,
                                &column.plain,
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
                                default_value(column.domain, column.default.as_deref())?;
                                row_count as usize
                            ]
                        } else {
                            values
                        };
                        encoded.insert(
                            column.ordinal,
                            BlockColumn {
                                column_id: column.ordinal,
                                domain: column.domain,
                                plain: encode_column(column.domain, &values)?,
                            },
                        );
                    }
                    let mut request = request;
                    request.columns = encoded;
                    request.key_columns = order_by_ordinals(&part_descriptor)?;
                    if let Some(parent) = path.parent() {
                        seam.record_site("columnar_part_dir");
                        std::fs::create_dir_all(parent)?;
                    }
                    write_part_with(&path, &request, &PartWriterConfig::default())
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
        }

        let current = runtime.manifest.pin();
        let mut next = (*current).clone();
        next.generation = current.generation + 1;
        next.next_part_seq = runtime.guard.next_part_seq();
        next.next_block_seq = next
            .next_block_seq
            .max(blocks.iter().map(|block| block.block_seq + 1).max().unwrap_or(0));
        next.parts.extend(entries);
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
        // S8: the new manifest generation is live but the memtable has not been
        // dropped yet. Recovery must replay above the published watermark once.
        if crate::failpoint::hit(crate::failpoint::site::S8_MANIFEST_SWAP_BEFORE_MEMTABLE_DROP) {
            return Err(ColumnarError::Cancelled);
        }
        Ok(())
    }

    /// Flush everything currently in the table's memtable.
    pub async fn flush(&self, namespace: &str, table: &str) -> Result<(), ColumnarError> {
        let info = self.catalog.lookup(namespace, None, table)?;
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
        let info = self.catalog.lookup(namespace, None, table)?;
        let runtime = self.runtime(&info).await?;
        let current = runtime.manifest.pin();
        let Some(job) = crate::merge::select_merge(&current.parts, &self.config.merge) else {
            return Ok(false);
        };
        let part_name = part_name(&job.output_partition, job.output_level, job.output_seq);
        let output_path = runtime.dir.join(&part_name);
        let domains: Vec<ValueDomain> = info.columns.iter().map(|column| column.domain).collect();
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
            domains,
            max_block_bytes: PartWriterConfig::default().max_block_bytes,
        };
        let inputs: Vec<PathBuf> = job
            .inputs
            .iter()
            .map(|part| runtime.dir.join(&part.part_name))
            .collect();
        let meta = crate::merge::merge_parts_blocking(
            &self.seam,
            inputs,
            output_path,
            spec,
            CancellationToken::new(),
        )
        .await?;

        // S10: the merge output is durable but no commit record exists yet.
        if crate::failpoint::hit(crate::failpoint::site::S10_MERGE_FSYNC_BEFORE_COMMIT) {
            return Err(ColumnarError::Cancelled);
        }

        let commit = crate::wal::MergeCommit {
            job_id: Uuid::now_v7(),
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
        Ok(true)
    }

    /// The live system input for this tenant.
    pub(crate) fn system_input(&self, namespace: &str) -> SystemInput {
        let infos = self.catalog.list(namespace);
        let mut tables = Vec::with_capacity(infos.len());
        for info in infos {
            let (manifest, quarantined) = match self.tables.lock().get(&info.table_id).cloned() {
                Some(runtime) => (
                    Some((*runtime.manifest.pin()).clone()),
                    runtime.quarantined.lock().clone(),
                ),
                None => (None, Vec::new()),
            };
            tables.push(TableView {
                info,
                manifest,
                quarantined,
            });
        }
        SystemInput {
            namespace: namespace.to_string(),
            tables,
            merges: self.live_merges(),
        }
    }

    // -- execution ----------------------------------------------------------

    async fn execute_scan(
        &self,
        ctx: &ColumnarExec<'_>,
        plan: &RelationalPlan,
    ) -> Result<ColumnarResult, ExecError> {
        let (descriptor, snapshot, system_rows) = match &plan.root {
            _ if plan.database.as_deref() == Some("system") => {
                let table = system::resolve(&plan.table)?;
                let descriptor = system::descriptor(table);
                let rows: RowSet = system::build(&self.system_input(ctx.namespace), table);
                let snapshot = crate::exec::ReadSnapshot {
                    manifest: Arc::new(empty_manifest(descriptor.table_id)),
                    dir: PathBuf::new(),
                };
                (descriptor, snapshot, Some(rows))
            }
            RelationalNode::Scan(scan) => match &scan.source {
                TableSource::System(table) => {
                    let descriptor = system::descriptor(*table);
                    let rows = system::build(&self.system_input(ctx.namespace), *table);
                    let snapshot = crate::exec::ReadSnapshot {
                        manifest: Arc::new(empty_manifest(descriptor.table_id)),
                        dir: PathBuf::new(),
                    };
                    (descriptor, snapshot, Some(rows))
                }
                TableSource::User { database, table } => {
                    let descriptor =
                        self.catalog.lookup(ctx.namespace, Some(database), table)?;
                    let runtime = self.runtime(&descriptor).await?;
                    let snapshot = crate::exec::ReadSnapshot {
                        manifest: runtime.manifest.pin(),
                        dir: runtime.dir.clone(),
                    };
                    (descriptor, snapshot, None)
                }
            },
            _ => {
                let descriptor = self
                    .catalog
                    .lookup(ctx.namespace, plan.database.as_deref(), &plan.table)?;
                let runtime = self.runtime(&descriptor).await?;
                let snapshot = crate::exec::ReadSnapshot {
                    manifest: runtime.manifest.pin(),
                    dir: runtime.dir.clone(),
                };
                (descriptor, snapshot, None)
            }
        };

        let prune: ColumnarPrune = spacestorage_query::columnar_ir::analyze(plan, &descriptor)?;
        // T229: scan + decode + sort (and the per-granule block encode) run on
        // the blocking pool, never a Tokio worker (constitution II, NFR-CH-002).
        let seam = self.seam.clone();
        let admission = self.admission.clone();
        let cancel = ctx.cancel.clone();
        let plan = plan.clone();
        let namespace = ctx.namespace.to_string();
        let sort_max_bytes = self.config.sort_max_bytes;
        let result_max_bytes = self.config.read_result_max_bytes;
        let table_name = descriptor.name.clone();
        let result = spacestorage_storage::blocking::offload(&seam, "columnar_scan", move || {
            let read = crate::exec::ReadContext {
                snapshot: &snapshot,
                descriptor: &descriptor,
                prune: &prune,
                cancel: &cancel,
                system: system_rows.as_ref(),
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
        if ctx.cancel.is_cancelled() {
            return Err(ExecError::Cancelled);
        }
        let result = match &ctx.plan.root {
            RelationalNode::Ddl(ddl) => {
                crate::exec::ddl::execute(self, ctx.plan, ddl, ctx.cancel).await?
            }
            RelationalNode::Insert(insert) => {
                crate::exec::insert::execute(self, ctx.plan, insert, ctx.cancel).await?
            }
            _ => self.execute_scan(&ctx, ctx.plan).await?,
        };
        Ok(result)
    }

    fn admission(&self) -> &AdmissionController {
        &self.admission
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
        other => {
            return Err(ColumnarError::bad_argument(
                "insert_default",
                format!("{} has no W1 default", other.report_name()),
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
        let refused = catalog
            .table_info("n", Some("system"), "databases")
            .expect_err("system.databases is W2");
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
                }],
                order_by: vec!["id".into()],
                primary_key: vec![],
                partition_by: PartitionSpec::None,
                schema_version: 1,
                index_granularity: 2,
                settings: BTreeMap::new(),
                create_query: String::new(),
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
                    },
                )),
                CancelToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(scan.rows, 8, "a plain merge preserves every row");
        assert!(!engine.merge_once("n", "t").await.unwrap(), "nothing left to merge");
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
                }],
                order_by: vec!["id".into()],
                primary_key: vec![],
                partition_by: PartitionSpec::None,
                schema_version: 1,
                index_granularity: 2,
                settings: BTreeMap::new(),
                create_query: String::new(),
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
                            }],
                            order_by: vec!["id".into()],
                            primary_key: Vec::new(),
                            partition_by: PartitionSpec::None,
                            schema_version: 1,
                            index_granularity: 2,
                            settings: BTreeMap::new(),
                            create_query: String::new(),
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
                }],
                order_by: vec!["id".into()],
                primary_key: Vec::new(),
                partition_by: PartitionSpec::None,
                schema_version: 1,
                index_granularity: 2,
                settings: BTreeMap::new(),
                create_query: String::new(),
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
            }],
            order_by: vec!["id".into()],
            primary_key: Vec::new(),
            partition_by: PartitionSpec::None,
            schema_version: 1,
            index_granularity: 2,
            settings: BTreeMap::new(),
            create_query: String::new(),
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
            }],
            order_by: vec!["id".into()],
            primary_key: Vec::new(),
            partition_by: PartitionSpec::None,
            schema_version: 1,
            index_granularity: 2,
            settings: BTreeMap::new(),
            create_query: String::new(),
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
                },
                ColumnDef {
                    name: "d".into(),
                    ordinal: 1,
                    domain: ValueDomain::Date,
                    nullable: false,
                    default: None,
                    comment: None,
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
        engine.flush("n", "t").await.unwrap();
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
            let values = decode_column(column.domain, &column.plain, batch.rows as usize).unwrap();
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
                }],
                order_by: vec!["id".into()],
                primary_key: vec![],
                partition_by: PartitionSpec::None,
                schema_version: 1,
                index_granularity: 2,
                settings: BTreeMap::new(),
                create_query: String::new(),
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
