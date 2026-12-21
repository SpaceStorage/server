//! Persistence and durability (020 Phase 11; T138–T142; FR-120–FR-123, FR-155).
//!
//! This module is the vector-side of the `013` durability contract:
//!
//! * **WAL** ([`VectorWal`]) — an append-only log of point/vector mutations and
//!   structural changes. Records reuse the `crates/storage` `013` record framing
//!   (`encode_record` / `WalRecordType` / `replay_segment`); the fsync always
//!   runs on the dedicated blocking pool, never on an async worker.
//! * **Segments** ([`PersistentStore::write_segment`]) — immutable files
//!   carrying the canonical vector+payload blocks of one named vector in the
//!   `013` record framing, plus (for `on_disk`) an [`OnDiskIndex`] sidecar that
//!   is reopened through an `mmap` read (research R26; FR-121).
//! * **Manifest** ([`SegmentManifest`]) — which segment is committed as complete.
//!   A crash mid-build leaves a `building` marker and no committed segment, so
//!   recovery never serves a partially built index as complete (FR-122).
//! * **Storage tiers** ([`StorageTier`]) — `memory` / `persistent` / `hybrid`
//!   following `003` memory-tier rules: a definition survives a restart, but
//!   content is only durable in `persistent`/`hybrid` (FR-123).
//!
//! The module performs **no `.await`**; every I/O method is blocking and is
//! invoked from the blocking pool by [`crate::VectorEngine`].

use crate::error::VectorError;
use crate::index::ondisk::OnDiskIndex;
use crate::index::IndexEntry;
use parking_lot::Mutex;
use serde_json::Value;
use spacestorage_storage::wal::{
    encode_record, encode_segment_header, replay_segment, WalRecord, WalRecordType, FORMAT_MAJOR,
};
use spacestorage_types::VectorMetric;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// The `003` storage tier of a vector collection (FR-123; data-model §1).
///
/// * `memory` — the definition survives a restart, the point/vector content may
///   not (content is not WAL-logged).
/// * `persistent` — definition **and** content survive a restart.
/// * `hybrid` — durable content plus a memory-resident hot tier; treated as
///   durable here (the hot-tier policy is a `003` concern).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StorageTier {
    Memory,
    #[default]
    Persistent,
    Hybrid,
}

impl StorageTier {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Memory => "memory",
            Self::Persistent => "persistent",
            Self::Hybrid => "hybrid",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "memory" => Some(Self::Memory),
            "persistent" => Some(Self::Persistent),
            "hybrid" => Some(Self::Hybrid),
            _ => None,
        }
    }

    /// Whether the tier makes content durable across a restart (FR-123).
    pub fn is_durable(self) -> bool {
        matches!(self, Self::Persistent | Self::Hybrid)
    }
}

/// The lifecycle status of one named-vector index (data-model §"Index").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum IndexStatus {
    #[default]
    Absent,
    Building,
    Built,
    Merged,
    Vacuumed,
}

impl IndexStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Absent => "absent",
            Self::Building => "building",
            Self::Built => "built",
            Self::Merged => "merged",
            Self::Vacuumed => "vacuumed",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "absent" => Some(Self::Absent),
            "building" => Some(Self::Building),
            "built" => Some(Self::Built),
            "merged" => Some(Self::Merged),
            "vacuumed" => Some(Self::Vacuumed),
            _ => None,
        }
    }

    /// A status is *served as complete* only once a segment is committed.
    pub fn is_served_complete(self) -> bool {
        matches!(self, Self::Built | Self::Merged)
    }
}

/// A logical mutation or structural change recorded in the WAL (FR-120).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum WalOp {
    CreateCollection {
        namespace: String,
        name: String,
        tier: String,
        /// The collection definition as a [`crate::snapshot::CollectionSnapshot`]
        /// JSON body (named vectors + config; no points at creation).
        definition: Value,
    },
    DropCollection {
        namespace: String,
        collection: String,
    },
    PayloadIndex {
        namespace: String,
        collection: String,
        field: String,
        kind: String,
        created_at: u64,
    },
    Config {
        namespace: String,
        collection: String,
        key: String,
        value: Value,
    },
    Alias {
        namespace: String,
        alias: String,
        collection: String,
    },
    AliasRemove {
        namespace: String,
        alias: String,
    },
    Upsert {
        namespace: String,
        collection: String,
        id: String,
        vector_name: String,
        vector: Vec<f32>,
        payload: Option<Value>,
    },
    UpdateVectors {
        namespace: String,
        collection: String,
        id: String,
        vector_name: String,
        vector: Vec<f32>,
    },
    UpdatePayload {
        namespace: String,
        collection: String,
        id: String,
        payload_op: Value,
    },
    Delete {
        namespace: String,
        collection: String,
        id: String,
    },
}

/// A per-(collection, named-vector) manifest entry (FR-122).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct ManifestEntry {
    status: String,
    generation: u64,
    /// The committed segment path (relative to the store dir), when complete.
    segment: Option<String>,
    /// The `on_disk` mmap sidecar path, when one was written.
    mmap: Option<String>,
    points: usize,
}

/// The segment manifest: which named-vector segments are committed as complete.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
struct SegmentManifest {
    #[serde(default)]
    entries: std::collections::BTreeMap<String, ManifestEntry>,
    #[serde(default)]
    generation: u64,
}

/// The append-only vector WAL built on the `crates/storage` `013` record framing.
pub struct VectorWal {
    path: PathBuf,
    node_id: String,
    file: Mutex<File>,
    /// Encoded-but-not-yet-fsynced records; flushed by [`VectorWal::sync`].
    pending: Mutex<Vec<u8>>,
    next_lsn: AtomicU64,
    durable_lsn: AtomicU64,
}

impl std::fmt::Debug for VectorWal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VectorWal")
            .field("path", &self.path)
            .field("next_lsn", &self.next_lsn.load(Ordering::Relaxed))
            .field("durable_lsn", &self.durable_lsn.load(Ordering::Relaxed))
            .finish()
    }
}

impl VectorWal {
    /// Open (or create) the WAL under `dir` and return it with the records it
    /// already holds (blocking; caller runs this on the blocking pool).
    pub fn open(dir: &Path) -> Result<(Self, Vec<WalRecord>), VectorError> {
        std::fs::create_dir_all(dir).map_err(io_err)?;
        let path = dir.join("vector.wal");
        let node_id = "vector-node".to_string();
        let mut file = OpenOptions::new()
            .create(true)
            .read(true)
            .append(true)
            .open(&path)
            .map_err(io_err)?;
        if std::fs::metadata(&path).map_err(io_err)?.len() == 0 {
            file.write_all(&encode_segment_header(FORMAT_MAJOR, "vector", &node_id))
                .map_err(io_err)?;
            file.sync_data().map_err(io_err)?;
        }
        let records = read_wal(&path)?;
        let next_lsn = records.iter().map(|r| r.lsn).max().unwrap_or(0) + 1;
        let durable_lsn = next_lsn - 1;
        Ok((
            Self {
                path,
                node_id,
                file: Mutex::new(file),
                pending: Mutex::new(Vec::new()),
                next_lsn: AtomicU64::new(next_lsn),
                durable_lsn: AtomicU64::new(durable_lsn),
            },
            records,
        ))
    }

    /// Buffer one encoded record (no I/O). Returns its LSN.
    fn append(&self, ty: WalRecordType, payload: Vec<u8>) -> u64 {
        let lsn = self.next_lsn.fetch_add(1, Ordering::SeqCst);
        let rec = WalRecord {
            lsn,
            container_id: uuid::Uuid::nil(),
            stamp: 0,
            ty,
            payload,
        };
        self.pending.lock().extend_from_slice(&encode_record(&rec));
        lsn
    }

    /// Flush pending records and fsync (blocking; the durability syscall of the
    /// `013` contract). Returns the durable LSN.
    pub fn sync(&self) -> Result<u64, VectorError> {
        let bytes = std::mem::take(&mut *self.pending.lock());
        if !bytes.is_empty() {
            let written = (|| {
                let mut file = self.file.lock();
                file.write_all(&bytes).map_err(io_err)?;
                file.sync_data().map_err(io_err)?;
                Ok::<(), VectorError>(())
            })();
            if let Err(error) = written {
                let mut pending = self.pending.lock();
                let mut restored = bytes;
                restored.append(&mut pending);
                *pending = restored;
                return Err(error);
            }
        }
        let durable = self.next_lsn.load(Ordering::SeqCst).saturating_sub(1);
        self.durable_lsn.store(durable, Ordering::SeqCst);
        Ok(durable)
    }

    /// The last durably fsynced LSN.
    pub fn durable_lsn(&self) -> u64 {
        self.durable_lsn.load(Ordering::SeqCst)
    }

    /// Re-read every record from disk (used on recovery; blocking).
    pub fn replay(&self) -> Result<Vec<WalRecord>, VectorError> {
        read_wal(&self.path)
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn node_id(&self) -> &str {
        &self.node_id
    }
}

/// Read and parse every record in a WAL file (blocking).
fn read_wal(path: &Path) -> Result<Vec<WalRecord>, VectorError> {
    if !path.exists() {
        return Ok(Vec::new());
    }
    let data = std::fs::read(path).map_err(io_err)?;
    if data.is_empty() {
        return Ok(Vec::new());
    }
    let (records, _torn) =
        replay_segment(&data, "vector").map_err(|e| VectorError::Internal {
            detail: format!("vector WAL replay failed: {e}"),
        })?;
    Ok(records)
}

/// The durable store of one vector node: the WAL plus the committed-segment
/// manifest. Cheap to clone (`Arc`-shared by the engine).
pub struct PersistentStore {
    dir: PathBuf,
    wal: VectorWal,
    manifest: Mutex<SegmentManifest>,
}

impl std::fmt::Debug for PersistentStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PersistentStore")
            .field("dir", &self.dir)
            .field("wal", &self.wal)
            .finish()
    }
}

impl PersistentStore {
    /// Open the store under `dir` (blocking; replay-friendly).
    pub fn open(dir: impl Into<PathBuf>) -> Result<(Self, Vec<WalRecord>), VectorError> {
        let dir = dir.into();
        let (wal, records) = VectorWal::open(&dir)?;
        let manifest = load_manifest(&dir)?;
        // A committed entry whose segment is missing is a crash artefact: it was
        // never fully committed, so it returns to `absent` (never served as
        // complete; FR-122).
        let mut manifest = manifest;
        for entry in manifest.entries.values_mut() {
            if IndexStatus::parse(&entry.status).is_some_and(IndexStatus::is_served_complete) {
                let ok = entry
                    .segment
                    .as_ref()
                    .map(|rel| dir.join(rel).exists())
                    .unwrap_or(false);
                if !ok {
                    entry.status = IndexStatus::Absent.as_str().to_string();
                    entry.segment = None;
                    entry.mmap = None;
                }
            }
        }
        Ok((
            Self {
                dir,
                wal,
                manifest: Mutex::new(manifest),
            },
            records,
        ))
    }

    /// The store directory.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Buffer a logical mutation in the WAL (no I/O).
    pub fn log(&self, op: &WalOp) -> Result<u64, VectorError> {
        let payload = serde_json::to_vec(op).map_err(|e| VectorError::Internal {
            detail: format!("wal encode failed: {e}"),
        })?;
        Ok(self.wal.append(WalRecordType::Put, payload))
    }

    /// Flush + fsync the WAL (blocking; the `013` durability wait).
    pub fn sync(&self) -> Result<u64, VectorError> {
        self.wal.sync()
    }

    pub fn durable_lsn(&self) -> u64 {
        self.wal.durable_lsn()
    }

    pub fn wal_path(&self) -> &Path {
        self.wal.path()
    }

    pub fn wal_node_id(&self) -> &str {
        self.wal.node_id()
    }

    /// The committed status of one named-vector index (FR-122).
    pub fn index_status(&self, key: &str) -> IndexStatus {
        self.manifest
            .lock()
            .entries
            .get(key)
            .and_then(|e| IndexStatus::parse(&e.status))
            .unwrap_or(IndexStatus::Absent)
    }

    /// Mark an index build as started (persisted as a `building` marker). A
    /// crash before [`Self::write_segment`] commits leaves this marker, never a
    /// complete index (FR-122).
    pub fn mark_building(&self, key: &str) -> Result<(), VectorError> {
        {
            let mut m = self.manifest.lock();
            let generation = m.generation;
            m.entries.insert(
                key.to_string(),
                ManifestEntry {
                    status: IndexStatus::Building.as_str().to_string(),
                    generation,
                    segment: None,
                    mmap: None,
                    points: 0,
                },
            );
        }
        self.save_manifest()
    }

    /// Commit a fully written segment as complete (FR-121/FR-122). `bytes` is
    /// the canonical segment block; `entries`/`metric` produce the optional
    /// `on_disk` mmap sidecar. `hook` is a fault-injection seam invoked after
    /// the segment is written and before it is committed; returning `false`
    /// aborts the commit and reproduces a crash mid-build.
    pub fn write_segment(
        &self,
        key: &str,
        bytes: &[u8],
        entries: &[IndexEntry],
        metric: VectorMetric,
        on_disk: bool,
        hook: Option<&CommitHook>,
    ) -> Result<PathBuf, VectorError> {
        let seg_dir = self.dir.join("segments");
        std::fs::create_dir_all(&seg_dir).map_err(io_err)?;
        let generation = {
            let mut m = self.manifest.lock();
            m.generation += 1;
            m.generation
        };
        let safe = key.replace(['/', ':'], "_");
        let seg_rel = format!("segments/{safe}.{generation}.seg");
        let seg_path = self.dir.join(&seg_rel);
        write_atomic(&seg_path, &frame_segment_block(bytes))?;

        let mmap_rel = if on_disk {
            let idx_rel = format!("segments/{safe}.{generation}.idx");
            let idx_path = self.dir.join(&idx_rel);
            OnDiskIndex::build_at(&idx_path, entries.to_vec(), metric)?;
            Some(idx_rel)
        } else {
            None
        };

        if let Some(hook) = hook {
            if !hook(key) {
                // Fault injection: a crash after the segment file was written and
                // before the manifest commit. The marker stays `building`.
                return Err(VectorError::Internal {
                    detail: format!("index build for {key} crashed before commit"),
                });
            }
        }

        {
            let mut m = self.manifest.lock();
            m.entries.insert(
                key.to_string(),
                ManifestEntry {
                    status: IndexStatus::Built.as_str().to_string(),
                    generation,
                    segment: Some(seg_rel),
                    mmap: mmap_rel,
                    points: entries.len(),
                },
            );
        }
        self.save_manifest()?;
        Ok(seg_path)
    }

    /// Remove a set of named-vector segments (drop-collection cleanup).
    pub fn forget(&self, key: &str) -> Result<(), VectorError> {
        self.manifest.lock().entries.remove(key);
        self.save_manifest()
    }

    /// Open the `on_disk` mmap sidecar of a committed segment (FR-121/T140).
    pub fn open_mmap(&self, key: &str, metric: VectorMetric) -> Option<OnDiskIndex> {
        let rel = {
            let m = self.manifest.lock();
            m.entries.get(key).and_then(|e| e.mmap.clone())?
        };
        OnDiskIndex::open(&self.dir.join(rel), metric).ok()
    }

    fn save_manifest(&self) -> Result<(), VectorError> {
        let json = {
            let m = self.manifest.lock();
            serde_json::to_vec_pretty(&*m).map_err(|e| VectorError::Internal {
                detail: format!("manifest encode failed: {e}"),
            })?
        };
        write_atomic(&self.dir.join("manifest.json"), &json)
    }
}

/// A fault-injection hook for the segment commit (test-only seam; documented in
/// [`PersistentStore::write_segment`]).
pub type CommitHook = std::sync::Arc<dyn Fn(&str) -> bool + Send + Sync>;

/// Frame a canonical segment block with a magic + CRC so a torn tail is detected
/// (the `013` encode seam).
fn frame_segment_block(bytes: &[u8]) -> Vec<u8> {
    let crc = crc_hash(bytes);
    let mut out = Vec::with_capacity(8 + bytes.len());
    out.extend_from_slice(b"SEG1");
    out.extend_from_slice(&crc.to_le_bytes());
    out.extend_from_slice(bytes);
    out
}

/// Verify a framed segment block and return its payload.
pub fn unframe_segment_block(data: &[u8]) -> Option<&[u8]> {
    if data.len() < 8 || &data[0..4] != b"SEG1" {
        return None;
    }
    let crc = u32::from_le_bytes(data[4..8].try_into().ok()?);
    let body = &data[8..];
    (crc_hash(body) == crc).then_some(body)
}

/// A cheap, deterministic integrity hash (non-cryptographic; the WAL/segment
/// content is what carries the canonical value).
fn crc_hash(bytes: &[u8]) -> u32 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    bytes.hash(&mut h);
    h.finish() as u32
}

fn load_manifest(dir: &Path) -> Result<SegmentManifest, VectorError> {
    let path = dir.join("manifest.json");
    if !path.exists() {
        return Ok(SegmentManifest::default());
    }
    let data = std::fs::read(&path).map_err(io_err)?;
    if data.is_empty() {
        return Ok(SegmentManifest::default());
    }
    serde_json::from_slice(&data).map_err(|e| VectorError::Internal {
        detail: format!("manifest decode failed: {e}"),
    })
}

/// Write `bytes` to `path` atomically: temp file, fsync, rename, fsync dir.
fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), VectorError> {
    let tmp = path.with_extension("tmp");
    {
        let mut f = File::create(&tmp).map_err(io_err)?;
        f.write_all(bytes).map_err(io_err)?;
        f.sync_data().map_err(io_err)?;
    }
    std::fs::rename(&tmp, path).map_err(io_err)?;
    if let Some(dir) = path.parent() {
        if let Ok(d) = File::open(dir) {
            let _ = d.sync_all();
        }
    }
    Ok(())
}

fn io_err(e: std::io::Error) -> VectorError {
    VectorError::Internal {
        detail: format!("persistence io: {e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn storage_tier_rules_follow_003() {
        assert!(!StorageTier::Memory.is_durable());
        assert!(StorageTier::Persistent.is_durable());
        assert!(StorageTier::Hybrid.is_durable());
        assert_eq!(StorageTier::parse("memory"), Some(StorageTier::Memory));
        assert_eq!(StorageTier::parse("bogus"), None);
        assert!(!IndexStatus::Absent.is_served_complete());
        assert!(!IndexStatus::Building.is_served_complete());
        assert!(IndexStatus::Built.is_served_complete());
    }

    /// T138: WAL records survive a reopen and replay with their LSN order.
    #[test]
    fn wal_appends_replay_after_reopen() {
        let dir = tempdir().unwrap();
        let op = WalOp::Delete {
            namespace: "ns".into(),
            collection: "c".into(),
            id: "p1".into(),
        };
        {
            let (store, records) = PersistentStore::open(dir.path()).unwrap();
            assert!(records.is_empty());
            store.log(&op).unwrap();
            store.log(&op).unwrap();
            assert_eq!(store.durable_lsn(), 0, "nothing fsynced yet");
            store.sync().unwrap();
            assert_eq!(store.durable_lsn(), 2);
        }
        let (store, records) = PersistentStore::open(dir.path()).unwrap();
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].lsn, 1);
        assert_eq!(records[1].lsn, 2);
        assert_eq!(store.durable_lsn(), 2);
    }

    /// T136/T139: an aborted build leaves a `building` marker, no committed
    /// segment, and the next open reports it as not-complete.
    #[test]
    fn an_aborted_build_is_never_served_as_complete() {
        let dir = tempdir().unwrap();
        let key = "ns/c/vec";
        {
            let (store, _) = PersistentStore::open(dir.path()).unwrap();
            store.mark_building(key).unwrap();
            assert_eq!(store.index_status(key), IndexStatus::Building);
            let hook: CommitHook = std::sync::Arc::new(|_| false);
            let err = store
                .write_segment(
                    key,
                    b"block",
                    &[],
                    VectorMetric::Cosine,
                    false,
                    Some(&hook),
                )
                .unwrap_err();
            assert!(matches!(err, VectorError::Internal { .. }));
        }
        let (store, _) = PersistentStore::open(dir.path()).unwrap();
        assert!(!store.index_status(key).is_served_complete());
        assert_eq!(store.index_status(key), IndexStatus::Building);
    }

    /// T139/T140: a committed segment is reported complete and its `on_disk`
    /// sidecar reopens through the mmap read.
    #[test]
    fn a_committed_segment_is_complete_and_its_mmap_reopens() {
        let dir = tempdir().unwrap();
        let key = "ns/c/vec";
        let entries = vec![
            IndexEntry { id: "p1".into(), vector: vec![1.0, 0.0] },
            IndexEntry { id: "p2".into(), vector: vec![0.0, 1.0] },
        ];
        {
            let (store, _) = PersistentStore::open(dir.path()).unwrap();
            store.mark_building(key).unwrap();
            store
                .write_segment(key, b"block", &entries, VectorMetric::Cosine, true, None)
                .unwrap();
            assert_eq!(store.index_status(key), IndexStatus::Built);
            let mmap = store.open_mmap(key, VectorMetric::Cosine).unwrap();
            assert_eq!(mmap.len(), 2);
            assert!(mmap.is_chunked());
        }
        let (store, _) = PersistentStore::open(dir.path()).unwrap();
        assert_eq!(store.index_status(key), IndexStatus::Built);
        let mmap = store.open_mmap(key, VectorMetric::Cosine).unwrap();
        assert_eq!(mmap.len(), 2);
    }

    #[test]
    fn a_committed_segment_with_a_missing_file_falls_back_to_absent() {
        let dir = tempdir().unwrap();
        let key = "ns/c/vec";
        {
            let (store, _) = PersistentStore::open(dir.path()).unwrap();
            store.mark_building(key).unwrap();
            store
                .write_segment(key, b"block", &[], VectorMetric::Cosine, false, None)
                .unwrap();
        }
        // Delete the committed segment file: it is no longer complete.
        for entry in std::fs::read_dir(dir.path().join("segments")).unwrap() {
            std::fs::remove_file(entry.unwrap().path()).unwrap();
        }
        let (store, _) = PersistentStore::open(dir.path()).unwrap();
        assert_eq!(store.index_status(key), IndexStatus::Absent);
    }

    #[test]
    fn segment_block_framing_detects_a_torn_tail() {
        let mut block = frame_segment_block(b"payload");
        assert_eq!(unframe_segment_block(&block), Some(&b"payload"[..]));
        block[0] ^= 0xff;
        assert!(unframe_segment_block(&block).is_none());
    }
}
