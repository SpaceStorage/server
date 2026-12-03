//! `ShardStore` and the `ArcSwap<SegmentSet>` searcher generation (`T041`;
//! `contracts/persistence-v1.md` §2/§5).
//!
//! A refresh builds a new immutable [`SegmentSet`] and publishes it after the
//! new manifest is durable; a reader holding an older `Arc<SegmentSet>` keeps a
//! consistent view (`FR-OS-1709`). The store never calls `std::fs` directly —
//! every segment mmap and manifest write goes through
//! [`super::blocking`].
//!
//! The shard path is
//! `<index_root>/ns/<namespace>/<container>/search/<index-uuid>/<shard:05>/`
//! ([`ShardPaths::in_namespace`]).

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use arc_swap::ArcSwap;
use parking_lot::RwLock;
use uuid::Uuid;

use spacestorage_storage::{DriveWal, DurableAck, PendingRecord, SyncMode, WalMetrics};

use super::blocking::{self, SeamLog};
use super::error::StoreError;
use super::manifest::{SegmentRef, ShardManifest, ShardManifestState, ShardPaths};
use super::txn::{self, SearchMarkerRecord, SearchTxn};
use crate::seg::{DeleteDelta, SegmentReader};

/// The group-commit window a shard's WAL uses (the `storage` default).
pub const SHARD_GROUP_MAX_WAIT: Duration = Duration::from_millis(2);
/// The group-commit byte budget a shard's WAL uses (the `storage` default).
pub const SHARD_GROUP_MAX_BYTES: usize = 1024 * 1024;

/// An immutable generation of segments plus their delete deltas.
#[derive(Debug, Default)]
pub struct SegmentSet {
    /// The manifest generation this set was published as.
    pub generation: u64,
    /// The committed segments, in manifest order.
    pub segments: Vec<Arc<SegmentReader>>,
    /// `<segment-uuid> → .del` deltas applied over the base `LIVE` bitmap.
    pub deletes: HashMap<Uuid, DeleteDelta>,
    /// `<segment-uuid> → merge level`; a segment absent from the map is level 0.
    pub levels: HashMap<Uuid, u8>,
}

impl SegmentSet {
    /// An empty generation.
    pub fn new(generation: u64) -> Self {
        Self {
            generation,
            segments: Vec::new(),
            deletes: HashMap::new(),
            levels: HashMap::new(),
        }
    }

    /// Append a segment.
    pub fn push(&mut self, reader: Arc<SegmentReader>) {
        self.segments.push(reader);
    }

    /// Builder form of [`SegmentSet::push`].
    pub fn with_segment(mut self, reader: Arc<SegmentReader>) -> Self {
        self.push(reader);
        self
    }

    /// Attach a delete delta for a segment.
    pub fn set_delete(&mut self, segment: Uuid, delta: DeleteDelta) {
        self.deletes.insert(segment, delta);
    }

    /// Record a segment's merge level.
    pub fn set_level(&mut self, segment: Uuid, level: u8) {
        self.levels.insert(segment, level);
    }

    /// A segment's merge level (`0` when not recorded).
    pub fn level_of(&self, segment: Uuid) -> u8 {
        self.levels.get(&segment).copied().unwrap_or(0)
    }

    /// The segment reader for a UUID.
    pub fn reader(&self, segment: Uuid) -> Option<&Arc<SegmentReader>> {
        self.segments
            .iter()
            .find(|reader| reader.segment_id() == segment)
    }

    /// The delete delta for a UUID.
    pub fn delete(&self, segment: Uuid) -> Option<&DeleteDelta> {
        self.deletes.get(&segment)
    }

    /// Effective liveness: base `LIVE` `AND NOT` delta.
    pub fn is_live(&self, segment: Uuid, doc: u32) -> bool {
        match self.reader(segment) {
            Some(reader) => reader.is_live(doc)
                && self
                    .deletes
                    .get(&segment)
                    .is_none_or(|delta| !delta.is_deleted(doc)),
            None => false,
        }
    }

    /// Live documents in one segment.
    pub fn live_count(&self, segment: Uuid) -> u64 {
        match self.reader(segment) {
            Some(reader) => {
                let base = reader.live();
                match self.deletes.get(&segment) {
                    Some(delta) => delta.effective_live(&base).len(),
                    None => base.len(),
                }
            }
            None => 0,
        }
    }

    /// Live documents across the generation.
    pub fn num_docs(&self) -> u32 {
        self.segments
            .iter()
            .map(|reader| self.live_count(reader.segment_id()))
            .fold(0u32, |acc, count| acc.saturating_add(count.min(u64::from(u32::MAX)) as u32))
    }

    /// The segment count.
    pub fn len(&self) -> usize {
        self.segments.len()
    }

    /// Whether this generation has no segments.
    pub fn is_empty(&self) -> bool {
        self.segments.is_empty()
    }
}

/// The public shard status (`_cluster/health`, `_recovery`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShardState {
    /// The shard's store is open and its directories are readable.
    pub open: bool,
    /// The shard is assigned to this node.
    pub assigned: bool,
    /// Live documents in the published generation.
    pub docs: u32,
    /// Segments in the published generation.
    pub segments: usize,
}

impl ShardState {
    /// `green` for an assigned open shard, `red` otherwise.
    pub fn health(&self) -> &'static str {
        if self.open && self.assigned {
            "green"
        } else {
            "red"
        }
    }
}

/// One open shard: its paths, manifest, WAL and published generation.
pub struct ShardStore {
    paths: ShardPaths,
    index_uuid: Uuid,
    shard_id: u32,
    manifest: RwLock<ShardManifest>,
    current: ArcSwap<SegmentSet>,
    wal: Arc<DriveWal>,
    sync: SyncMode,
    assigned: bool,
}

impl std::fmt::Debug for ShardStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ShardStore")
            .field("shard_dir", &self.paths.shard_dir)
            .field("index_uuid", &self.index_uuid)
            .field("shard_id", &self.shard_id)
            .field("generation", &self.generation())
            .field("segments", &self.pin().len())
            .finish()
    }
}

impl ShardStore {
    /// Open (or create) the WAL for a shard directory.
    async fn open_wal(
        paths: &ShardPaths,
        index_uuid: Uuid,
        sync: SyncMode,
        node_id: &str,
    ) -> Result<Arc<DriveWal>, StoreError> {
        paths.create_dirs()?;
        let wal = DriveWal::open(
            format!("search-{index_uuid}"),
            paths.shard_dir.clone(),
            sync,
            SHARD_GROUP_MAX_WAIT,
            SHARD_GROUP_MAX_BYTES,
            node_id,
            Arc::new(WalMetrics::default()),
        )
        .await?;
        Ok(Arc::new(wal))
    }

    /// Create an empty shard: directories, generation-0 manifest, WAL.
    pub async fn create(
        paths: ShardPaths,
        index_uuid: Uuid,
        shard_id: u32,
        sync: SyncMode,
        node_id: &str,
    ) -> Result<Self, StoreError> {
        let wal = Self::open_wal(&paths, index_uuid, sync, node_id).await?;
        let manifest = ShardManifest::new(index_uuid, shard_id);
        manifest.write(&paths.shard_dir)?;
        Ok(Self {
            paths,
            index_uuid,
            shard_id,
            manifest: RwLock::new(manifest),
            current: ArcSwap::from_pointee(SegmentSet::new(0)),
            wal,
            sync,
            assigned: true,
        })
    }

    /// Assemble a store from a manifest and a WAL that recovery has already
    /// validated. Public so `recovery` and the index layer share one type.
    pub(crate) fn from_parts(
        paths: ShardPaths,
        manifest: ShardManifest,
        wal: Arc<DriveWal>,
        set: SegmentSet,
        assigned: bool,
    ) -> Self {
        let sync = wal.sync;
        Self {
            paths,
            index_uuid: manifest.index_uuid,
            shard_id: manifest.shard_id,
            manifest: RwLock::new(manifest),
            current: ArcSwap::from_pointee(set),
            wal,
            sync,
            assigned,
        }
    }

    /// Open the WAL for [`Self::from_parts`].
    pub(crate) async fn prepare_wal(
        paths: &ShardPaths,
        index_uuid: Uuid,
        sync: SyncMode,
        node_id: &str,
    ) -> Result<Arc<DriveWal>, StoreError> {
        Self::open_wal(paths, index_uuid, sync, node_id).await
    }

    /// A clone of the published generation. The caller's `Arc` keeps it alive
    /// across a refresh, so a live search never sees a half-built set.
    pub fn pin(&self) -> Arc<SegmentSet> {
        self.current.load_full()
    }

    /// The current shard status.
    pub fn state(&self) -> ShardState {
        let set = self.pin();
        // §5 reads the durable manifest, not a constant: a shard recorded as
        // `Red` stays red across a restart until recovery promotes it.
        let manifest_state = self.manifest.read().state;
        ShardState {
            open: self.assigned && manifest_state == ShardManifestState::Active,
            assigned: self.assigned,
            docs: set.num_docs(),
            segments: set.len(),
        }
    }

    /// The published generation.
    pub fn generation(&self) -> u64 {
        self.current.load().generation
    }

    /// The manifest as last durably written.
    pub fn manifest(&self) -> ShardManifest {
        self.manifest.read().clone()
    }

    /// The shard paths.
    pub fn paths(&self) -> &ShardPaths {
        &self.paths
    }

    /// The shard ordinal.
    pub fn shard_id(&self) -> u32 {
        self.shard_id
    }

    /// The index UUID.
    pub fn index_uuid(&self) -> Uuid {
        self.index_uuid
    }

    /// The WAL this shard appends to.
    pub fn wal(&self) -> &Arc<DriveWal> {
        &self.wal
    }

    /// The `SyncMode` the shard inherited from its WAL.
    pub fn sync(&self) -> SyncMode {
        self.sync
    }

    /// The process-wide seam log (the test hook `T030a` inspects).
    pub fn seam_log(&self) -> &'static SeamLog {
        blocking::global_log()
    }

    /// Append one transaction durably.
    pub async fn append(&self, txn: &SearchTxn, stamp: u64) -> Result<DurableAck, StoreError> {
        txn::append_txn(&self.wal, self.index_uuid, txn, stamp).await
    }

    /// Enqueue one transaction without flushing.
    ///
    /// The `_bulk` path stages every item of a request this way, then calls
    /// [`ShardStore::flush_pending`] once for the whole batch and awaits each
    /// handle before it answers the item.
    pub async fn append_pending(
        &self,
        txn: &SearchTxn,
        stamp: u64,
    ) -> Result<PendingRecord, StoreError> {
        txn::append_txn_pending(&self.wal, self.index_uuid, txn, stamp).await
    }

    /// Flush every record this shard's WAL has enqueued, as one group commit.
    pub async fn flush_pending(&self) -> Result<(), StoreError> {
        self.wal.flush_pending().await.map_err(StoreError::from)
    }

    /// Append one transaction from a blocking thread.
    pub fn append_blocking(
        &self,
        txn: &SearchTxn,
        stamp: u64,
    ) -> Result<DurableAck, StoreError> {
        txn::append_txn_blocking(&self.wal, self.index_uuid, txn, stamp)
    }

    /// Append one checkpoint marker durably.
    pub async fn marker(
        &self,
        marker: &SearchMarkerRecord,
        stamp: u64,
    ) -> Result<DurableAck, StoreError> {
        txn::append_marker(&self.wal, self.index_uuid, marker, stamp).await
    }

    /// Append one checkpoint marker from a blocking thread.
    pub fn marker_blocking(
        &self,
        marker: &SearchMarkerRecord,
        stamp: u64,
    ) -> Result<DurableAck, StoreError> {
        txn::append_marker_blocking(&self.wal, self.index_uuid, marker, stamp)
    }

    /// Build the manifest row for one segment reader.
    fn segment_ref(reader: &SegmentReader, level: u8, created_lsn: u64) -> SegmentRef {
        let mut row = SegmentRef::new(&reader.metadata(level));
        row.created_lsn = created_lsn;
        row
    }

    /// Publish a new generation: write the manifest first, then swap the
    /// `ArcSwap`. A crash between the two leaves the previous manifest, so the
    /// previous generation is what recovery finds.
    pub fn commit_generation(
        &self,
        mut set: SegmentSet,
        local_checkpoint: u64,
        primary_term: u64,
    ) -> Result<u64, StoreError> {
        let generation = self.manifest.read().generation.saturating_add(1);
        set.generation = generation;
        let mut manifest = self.manifest.read().clone();
        manifest.generation = generation;
        manifest.local_checkpoint = local_checkpoint;
        manifest.global_checkpoint = manifest.global_checkpoint.max(local_checkpoint);
        manifest.primary_term = primary_term;
        manifest.segments = set
            .segments
            .iter()
            .map(|reader| {
                let mut row = Self::segment_ref(reader, set.level_of(reader.segment_id()), local_checkpoint);
                if set.deletes.get(&reader.segment_id()).is_some() {
                    row.deletes = Some(format!("deletes/{}.del", reader.segment_id()));
                }
                row
            })
            .collect();
        manifest.state = ShardManifestState::Active;
        manifest.validate()?;
        manifest.write(&self.paths.shard_dir)?;
        *self.manifest.write() = manifest;
        self.current.store(Arc::new(set));
        Ok(generation)
    }

    /// Record a delete delta: write `<segment>.del` atomically, then publish a
    /// generation that applies it.
    pub fn apply_delete_delta(
        &self,
        segment: Uuid,
        delta: DeleteDelta,
        local_checkpoint: u64,
        primary_term: u64,
    ) -> Result<u64, StoreError> {
        if self.pin().reader(segment).is_none() {
            return Err(StoreError::SegmentMissing {
                segment: segment.to_string(),
                path: self.paths.segment_path(segment).display().to_string(),
            });
        }
        let bytes = delta.encode()?;
        blocking::write_atomic(
            "delete_delta_write",
            &self.paths.delete_path(segment),
            &bytes,
        )?;
        let mut next = SegmentSet::new(self.generation());
        next.segments = self.pin().segments.clone();
        next.deletes = self.pin().deletes.clone();
        next.levels = self.pin().levels.clone();
        next.set_delete(segment, delta);
        self.commit_generation(next, local_checkpoint, primary_term)
    }

    /// Persist the shard lifecycle state (`_close` / `_open`) without touching
    /// the segment set. The published generation is retained, so reopening does
    /// not need a rebuild.
    pub fn set_manifest_state(
        &self,
        state: ShardManifestState,
    ) -> Result<ShardManifest, StoreError> {
        let mut manifest = self.manifest.read().clone();
        manifest.state = state;
        manifest.validate()?;
        manifest.write(&self.paths.shard_dir)?;
        *self.manifest.write() = manifest.clone();
        Ok(manifest)
    }

    /// Persist the TSDS generation marker without touching the segment set
    /// (`T152`; `FR-OS-907`). A reopen reads it back and resolves the same
    /// backing index; an ordinary shard keeps `None` and the manifest bytes it
    /// wrote before this field existed.
    pub fn set_tsds_marker(
        &self,
        marker: Option<super::manifest::TsdsGeneration>,
    ) -> Result<ShardManifest, StoreError> {
        let mut manifest = self.manifest.read().clone();
        if manifest.tsds == marker {
            return Ok(manifest);
        }
        manifest.tsds = marker;
        manifest.validate()?;
        manifest.write(&self.paths.shard_dir)?;
        *self.manifest.write() = manifest.clone();
        Ok(manifest)
    }

    /// Advance the durable checkpoint without changing the segment set (the
    /// manifest half of a flush).
    pub fn checkpoint(&self, local_checkpoint: u64) -> Result<ShardManifest, StoreError> {
        let mut manifest = self.manifest.read().clone();
        manifest.local_checkpoint = manifest.local_checkpoint.max(local_checkpoint);
        manifest.global_checkpoint = manifest.global_checkpoint.max(manifest.local_checkpoint);
        manifest.translog_generation = manifest.translog_generation.saturating_add(1);
        manifest.validate()?;
        manifest.write(&self.paths.shard_dir)?;
        *self.manifest.write() = manifest.clone();
        Ok(manifest)
    }

    /// Mark the shard unassigned (closed without deleting data).
    pub fn mark_unassigned(&mut self) {
        self.assigned = false;
    }

    /// The shard directory.
    pub fn shard_dir(&self) -> &Path {
        &self.paths.shard_dir
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::seg::{
        FieldInput, LiveDocs, SegmentConfig, SegmentInput, SegmentWriter, StoredFields, TypeId,
    };
    use tempfile::tempdir;

    fn segment(config: &SegmentConfig) -> Arc<SegmentReader> {
        let stored = StoredFields::from_entries([(0u32, br#"{"title":"a"}"#.to_vec())]).unwrap();
        let input = SegmentInput::new(1)
            .with_fields(vec![FieldInput::new("title", TypeId::Keyword)])
            .with_stored(stored)
            .with_live(LiveDocs::all_live(1));
        let bytes = SegmentWriter::new(config.clone())
            .max_doc(1)
            .doc_count(1)
            .field(FieldInput::new("title", TypeId::Keyword))
            .stored(
                StoredFields::from_entries([(0u32, br#"{"title":"a"}"#.to_vec())]).unwrap(),
            )
            .live(LiveDocs::all_live(1))
            .assemble()
            .unwrap();
        let _ = input;
        Arc::new(SegmentReader::from_bytes(bytes.bytes).unwrap())
    }

    #[tokio::test]
    async fn a_fresh_shard_is_active_and_empty() {
        let dir = tempdir().unwrap();
        let paths = ShardPaths::under_data_dir(dir.path());
        let index = Uuid::now_v7();
        let store = ShardStore::create(paths.clone(), index, 0, SyncMode::Fdatasync, "node-1")
            .await
            .unwrap();
        assert_eq!(store.generation(), 0);
        assert_eq!(
            store.state(),
            ShardState {
                open: true,
                assigned: true,
                docs: 0,
                segments: 0
            }
        );
        assert_eq!(store.state().health(), "green");
        assert!(paths.manifest_path().exists());
        assert!(store.wal().path.is_dir());
    }

    #[test]
    fn a_published_generation_is_durable_before_the_swap() {
        let dir = tempdir().unwrap();
        let paths = ShardPaths::under_data_dir(dir.path());
        let index = Uuid::now_v7();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let store = runtime
            .block_on(ShardStore::create(
                paths.clone(),
                index,
                0,
                SyncMode::Fdatasync,
                "node-1",
            ))
            .unwrap();

        let config = SegmentConfig::new(index, 0);
        let reader = segment(&config);
        let segment_id = reader.segment_id();
        let mut set = SegmentSet::new(0);
        set.push(reader);

        let generation = store.commit_generation(set, 42, 1).unwrap();
        assert_eq!(generation, 1);
        assert_eq!(store.generation(), 1);
        assert_eq!(store.pin().len(), 1);
        assert_eq!(store.state().docs, 1);

        let manifest = ShardManifest::read(&paths.shard_dir).unwrap();
        assert_eq!(manifest.generation, 1);
        assert_eq!(manifest.local_checkpoint, 42);
        assert_eq!(manifest.segments.len(), 1);
        assert_eq!(manifest.segments[0].uuid, segment_id);

        // A pinned generation survives the next publication.
        let pinned = store.pin();
        let next = store.commit_generation(SegmentSet::new(0), 43, 1).unwrap();
        assert_eq!(next, 2);
        assert_eq!(pinned.len(), 1, "the pinned searcher keeps its view");
        assert_eq!(store.pin().len(), 0);
    }

    #[test]
    fn a_delete_delta_is_written_then_applied() {
        let dir = tempdir().unwrap();
        let paths = ShardPaths::under_data_dir(dir.path());
        let index = Uuid::now_v7();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let store = runtime
            .block_on(ShardStore::create(
                paths.clone(),
                index,
                0,
                SyncMode::Fdatasync,
                "node-1",
            ))
            .unwrap();

        let reader = segment(&SegmentConfig::new(index, 0));
        let segment_id = reader.segment_id();
        let mut set = SegmentSet::new(0);
        set.push(reader);
        store.commit_generation(set, 1, 1).unwrap();
        assert!(store.pin().is_live(segment_id, 0));

        store
            .apply_delete_delta(segment_id, DeleteDelta::from_docs([0u32]), 2, 1)
            .unwrap();
        assert!(paths.delete_path(segment_id).exists());
        assert!(!store.pin().is_live(segment_id, 0));
        assert_eq!(store.state().docs, 0);
    }
}
