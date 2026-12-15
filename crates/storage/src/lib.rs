//! Local storage: per-drive WAL, restore, disk state (013).
//!
//! Supersedes provisional `crates/wal` single-file `wal.log`: path is
//! `{drive.path}/wal/<seq>.wal` (implicit drive `default` = `storage.data_dir`).

pub mod blocking;
pub mod checkpoint;
pub mod compaction;
pub mod content;
pub mod definitions;
pub mod disk;
pub mod error;
pub mod kv_delete;
pub mod kv_put;
pub mod legal_hold;
pub mod metrics;
pub mod mode;
pub mod quarantine;
pub mod restore;
pub mod tombstone;
pub mod ttl;
pub mod version_log;
pub mod wal;

pub use content::{ContentStore, UnavailableReason};
pub use definitions::{
    PersistedDefinition, append_definition, append_definition_blocking, load_definitions,
};
pub use disk::{DiskState, DriveDiskState};
pub use error::StorageError;
pub use legal_hold::{EraseRecord, EraseRequest, LegalError, LegalHold, LegalHoldStore};
pub use metrics::WalMetrics;
pub use mode::StorageMode;
pub use spacestorage_types::AckKind;
pub use version_log::{HlcFloor, StoredVersion, VersionLog, stamp_to_micros};
pub use wal::{DriveWal, DurableAck, PendingRecord, SyncMode, WalRecord, WalRecordType};

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::RwLock;

/// Opened drives keyed by drive_id; retains restored content across ready.
pub struct StorageEngine {
    pub drives: RwLock<HashMap<String, Arc<DriveWal>>>,
    pub disk: RwLock<HashMap<String, DriveDiskState>>,
    pub content: RwLock<ContentStore>,
    pub metrics: Arc<WalMetrics>,
    pub node_degraded: RwLock<bool>,
    /// LWW version index. Fsynced on the blocking pool with each replication apply.
    versions: Arc<Mutex<VersionLog>>,
    /// Greatest WAL stamp seen, normalized to microseconds.
    wal_hlc_floor_micros: AtomicU64,
}

impl StorageEngine {
    pub fn new(metrics: Arc<WalMetrics>) -> Self {
        Self {
            drives: RwLock::new(HashMap::new()),
            disk: RwLock::new(HashMap::new()),
            content: RwLock::new(ContentStore::default()),
            metrics,
            node_degraded: RwLock::new(false),
            versions: Arc::new(Mutex::new(VersionLog::default())),
            wal_hlc_floor_micros: AtomicU64::new(0),
        }
    }

    /// Open implicit `default` drive at `data_dir`, and/or explicit drive list.
    pub async fn open_drives(
        &self,
        data_dir: Option<&Path>,
        drives: &[(String, PathBuf)],
        sync: SyncMode,
        group_max_wait: Duration,
        group_max_bytes: usize,
        node_id: &str,
    ) -> Result<(), StorageError> {
        let mut list: Vec<(String, PathBuf)> = drives.to_vec();
        if list.is_empty() {
            if let Some(dir) = data_dir {
                list.push(("default".into(), dir.to_path_buf()));
            } else {
                return Ok(());
            }
        }

        let mut map = self.drives.write().await;
        let mut disk = self.disk.write().await;
        for (id, path) in list {
            if map.contains_key(&id) {
                continue;
            }
            let wal = match DriveWal::open(
                id.clone(),
                path,
                sync,
                group_max_wait,
                group_max_bytes,
                node_id,
                Arc::clone(&self.metrics),
            )
            .await
            {
                Ok(w) => w,
                Err(StorageError::WalCorrupt(_)) => {
                    disk.insert(
                        id.clone(),
                        DriveDiskState {
                            drive_id: id.clone(),
                            state: DiskState::Corrupt,
                            quarantined: Vec::new(),
                        },
                    );
                    *self.node_degraded.write().await = true;
                    continue;
                }
                Err(e) => return Err(e),
            };
            let quarantined = wal.take_quarantined();
            let state = if quarantined.is_empty() {
                DiskState::Ok
            } else {
                *self.node_degraded.write().await = true;
                DiskState::Corrupt
            };
            disk.insert(
                id.clone(),
                DriveDiskState {
                    drive_id: id.clone(),
                    state,
                    quarantined,
                },
            );
            map.insert(id, Arc::new(wal));
        }
        Ok(())
    }

    pub async fn get(&self, drive_id: &str) -> Option<Arc<DriveWal>> {
        self.drives.read().await.get(drive_id).cloned()
    }

    pub async fn all_drives(&self) -> Vec<Arc<DriveWal>> {
        self.drives.read().await.values().cloned().collect()
    }

    pub async fn mark_full(&self, drive_id: &str) {
        if let Some(d) = self.disk.write().await.get_mut(drive_id) {
            d.state = DiskState::Full;
        }
        *self.node_degraded.write().await = true;
        self.metrics
            .wal_disk_full_total
            .fetch_add(1, Ordering::Relaxed);
    }

    pub async fn mark_corrupt(&self, drive_id: &str, note: &str) {
        if let Some(d) = self.disk.write().await.get_mut(drive_id) {
            d.state = DiskState::Corrupt;
            d.quarantined.push(note.to_string());
        }
        *self.node_degraded.write().await = true;
    }

    /// Append a KV put to the first available drive WAL and update content (client durability).
    pub async fn put_kv_durable(
        &self,
        container_id: uuid::Uuid,
        key: &str,
        value: &[u8],
    ) -> Result<(), StorageError> {
        self.put_kv_durable_acks(container_id, key, value, "")
            .await
            .map(|_| ())
    }

    /// Durable put on every open drive; returns labelled [`WriteAck`]s for quorum waits (010 T069).
    pub async fn put_kv_durable_acks(
        &self,
        container_id: uuid::Uuid,
        key: &str,
        value: &[u8],
        quorum_domain: &str,
    ) -> Result<Vec<spacestorage_types::WriteAck>, StorageError> {
        let drives = self.all_drives().await;
        if drives.is_empty() {
            return Err(StorageError::WalCorrupt("no drive open".into()));
        }
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let mut acks = Vec::with_capacity(drives.len());
        for wal in &drives {
            let (_lsn, ack) = crate::kv_put::put_durable_in_domain(
                wal,
                container_id,
                stamp,
                key.as_bytes(),
                value,
                spacestorage_types::StorageModeChoice::Persistent,
                None,
                quorum_domain,
            )
            .await?;
            acks.push(ack);
        }
        let mut content = self.content.write().await;
        content.register_mode(container_id, StorageMode::Persistent);
        content.put(container_id, key.as_bytes().to_vec(), value.to_vec());
        Ok(acks)
    }

    /// Synchronous durable put for the catalog durable hook (`013`).
    ///
    /// Appends + fsyncs every open drive and updates content on the calling
    /// (blocking) thread. It never re-enters the runtime and never waits on the
    /// Tokio timer, so it is safe to call while the caller holds the catalog
    /// `std::sync::RwLock`: the nested-`Handle::block_on` deadlock on the
    /// blocking pool cannot occur.
    pub fn put_kv_durable_blocking(
        &self,
        container_id: uuid::Uuid,
        key: &str,
        value: &[u8],
    ) -> Result<(), StorageError> {
        let drives: Vec<Arc<DriveWal>> = {
            let guard = self.drives.blocking_read();
            guard.values().cloned().collect()
        };
        if drives.is_empty() {
            return Err(StorageError::WalCorrupt("no drive open".into()));
        }
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        for wal in &drives {
            crate::kv_put::put_durable_blocking(
                wal,
                container_id,
                stamp,
                key.as_bytes(),
                value,
                spacestorage_types::StorageModeChoice::Persistent,
            )?;
        }
        let mut content = self.content.blocking_write();
        content.register_mode(container_id, StorageMode::Persistent);
        content.put(container_id, key.as_bytes().to_vec(), value.to_vec());
        Ok(())
    }

    /// Sync durable-put hook installed on the catalog (`013`).
    ///
    /// The hook may be invoked from a runtime worker (ingest / syslog) or from a
    /// blocking-pool thread (S3 `execute_blocking`). [`run_blocking`] moves a
    /// worker aside when one is present and is a no-op elsewhere, so the fsync
    /// always runs outside the async scheduler and the append needs no runtime
    /// driver.
    ///
    /// Deprecated by `030`: a client row write is committed through the
    /// asynchronous commit path (`CommitService`), and the catalog is a
    /// projection. A **production** catalog installs no put hook; the phase-1
    /// daemon still does, because its catalog is not production until phase 2.
    #[deprecated(
        note = "030 phase 10 removes it: a row write is a commit, not a synchronous WAL append from the catalog lock"
    )]
    pub fn durable_put_hook(self: &Arc<Self>) -> spacestorage_types::DurablePutHook {
        let engine = Arc::clone(self);
        Arc::new(move |id, _mode, key, val| {
            let engine = Arc::clone(&engine);
            run_blocking(move || {
                engine
                    .put_kv_durable_blocking(id, key, val)
                    .map_err(|e| e.to_string())
            })
        })
    }

    /// Synchronous durable delete for the catalog durable-delete hook (`026`).
    ///
    /// Same contract as [`Self::put_kv_durable_blocking`]: append a
    /// `WalRecordType::Delete` record and fsync every open drive on the calling
    /// (blocking) thread before the catalog removes the in-memory row.
    ///
    /// Deprecated by `030`: a row delete is `Mutation::Delete` on the commit
    /// path. A production catalog installs no delete hook; the phase-1 daemon
    /// still does, because its catalog is not production until phase 2.
    #[deprecated(
        note = "030 phase 10 removes it: a row delete is a commit, not a synchronous WAL append from the catalog lock"
    )]
    pub fn delete_kv_durable_blocking(
        &self,
        container_id: uuid::Uuid,
        key: &str,
    ) -> Result<(), StorageError> {
        let drives: Vec<Arc<DriveWal>> = {
            let guard = self.drives.blocking_read();
            guard.values().cloned().collect()
        };
        if drives.is_empty() {
            return Err(StorageError::WalCorrupt("no drive open".into()));
        }
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        for wal in &drives {
            crate::kv_delete::delete_durable_blocking(
                wal,
                container_id,
                stamp,
                key.as_bytes(),
                spacestorage_types::StorageModeChoice::Persistent,
            )?;
        }
        let mut content = self.content.blocking_write();
        content.delete(container_id, key.as_bytes());
        Ok(())
    }

    /// Sync durable-delete hook installed on the catalog (`026` T018).
    ///
    /// Retained only for the non-production callers that still wire it (tests).
    /// It delegates to the deprecated blocking delete, which `030` phase 10
    /// removes with the rest of the synchronous row path.
    #[allow(deprecated)]
    pub fn durable_delete_hook(self: &Arc<Self>) -> spacestorage_types::DurableDeleteHook {
        let engine = Arc::clone(self);
        Arc::new(move |id, key| {
            let engine = Arc::clone(&engine);
            let key = key.to_string();
            run_blocking(move || {
                engine
                    .delete_kv_durable_blocking(id, &key)
                    .map_err(|e| e.to_string())
            })
        })
    }

    /// Note a WAL stamp so the domain clock floor can cover catalog puts as well
    /// as replication HLCs. Millisecond stamps are scaled up to microseconds.
    pub fn observe_wal_stamp(&self, stamp: u64) {
        let micros = stamp_to_micros(stamp);
        if micros == 0 {
            return;
        }
        self.wal_hlc_floor_micros
            .fetch_max(micros, Ordering::Relaxed);
    }

    pub async fn load_version_log(&self, path: impl Into<PathBuf>) -> Result<(), StorageError> {
        let path = path.into();
        let versions = Arc::clone(&self.versions);
        tokio::task::spawn_blocking(move || {
            let loaded = VersionLog::load(path)?;
            *versions.lock().unwrap_or_else(|e| e.into_inner()) = loaded;
            Ok(())
        })
        .await
        .map_err(|e| StorageError::Join(e.to_string()))?
    }

    pub fn stored_version(&self, container: uuid::Uuid, key: &[u8]) -> Option<StoredVersion> {
        self.versions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(container, key)
            .cloned()
    }

    pub fn inventory_for_container(&self, container_id: uuid::Uuid) -> Vec<StoredVersion> {
        self.versions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .inventory_for_container(container_id)
    }

    /// Remove a local version row when quorum shows the same or newer data elsewhere.
    pub fn drop_local_version_if_present(&self, container_id: uuid::Uuid, key: &[u8]) {
        self.versions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove_key(container_id, key);
        if let Ok(mut content) = self.content.try_write() {
            content.delete(container_id, key);
        }
    }

    /// Greatest HLC in `domain`, raised to the max WAL stamp when that is newer.
    pub fn hlc_floor(&self, domain: &str) -> Option<HlcFloor> {
        let log = self.versions.lock().unwrap_or_else(|e| e.into_inner());
        let wal = self.wal_hlc_floor_micros.load(Ordering::Relaxed);
        match log.max_in_domain(domain) {
            Some(v) => {
                let mut physical = v.physical_micros;
                let mut logical = v.logical;
                if wal > physical {
                    physical = wal;
                    logical = 0;
                }
                Some(HlcFloor {
                    domain_id: domain.to_string(),
                    physical_micros: physical,
                    logical,
                    node_id: v.node_id,
                })
            }
            None if wal > 0 => Some(HlcFloor {
                domain_id: domain.to_string(),
                physical_micros: wal,
                logical: 0,
                node_id: uuid::Uuid::nil(),
            }),
            None => None,
        }
    }

    /// Apply one replication version. Persistent and hybrid append every open
    /// drive WAL and the version log on the blocking pool. Memory updates the
    /// in-process index only and returns `false` (it does not count as durable).
    pub async fn commit_version(&self, version: StoredVersion) -> Result<bool, StorageError> {
        let durable = matches!(
            version.storage_mode,
            spacestorage_types::StorageModeChoice::Persistent
                | spacestorage_types::StorageModeChoice::Hybrid
        );
        if durable {
            let drives = self.all_drives().await;
            if drives.is_empty() {
                return Err(StorageError::WalCorrupt("no drive open".into()));
            }
            let versions = Arc::clone(&self.versions);
            let pending = version.clone();
            tokio::task::spawn_blocking(move || {
                for wal in &drives {
                    if pending.tombstone {
                        crate::kv_delete::delete_durable_blocking(
                            wal,
                            pending.container_id,
                            pending.physical_micros,
                            &pending.key,
                            pending.storage_mode,
                        )?;
                    } else {
                        crate::kv_put::put_durable_blocking(
                            wal,
                            pending.container_id,
                            pending.physical_micros,
                            &pending.key,
                            &pending.value,
                            pending.storage_mode,
                        )?;
                    }
                }
                versions
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .append_fsync(&pending)?;
                Ok::<(), StorageError>(())
            })
            .await
            .map_err(|e| StorageError::Join(e.to_string()))??;
            self.observe_wal_stamp(version.physical_micros);
        } else {
            self.versions
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert_memory(version.clone());
        }
        let mode = match version.storage_mode {
            spacestorage_types::StorageModeChoice::Memory => StorageMode::Memory,
            spacestorage_types::StorageModeChoice::Persistent => StorageMode::Persistent,
            spacestorage_types::StorageModeChoice::Hybrid => StorageMode::Hybrid,
        };
        let mut content = self.content.write().await;
        content.register_mode(version.container_id, mode);
        if version.tombstone {
            content.delete(version.container_id, &version.key);
        } else {
            content.put(
                version.container_id,
                version.key.clone(),
                version.value.clone(),
            );
        }
        Ok(durable)
    }
}

/// Run `f` in a blocking region.
///
/// On a multi-thread runtime worker this uses [`tokio::task::block_in_place`] so
/// the worker is handed off instead of being parked by blocking work (fsync).
/// On the blocking pool, outside a runtime, or on a `current_thread` runtime
/// (where `block_in_place` panics) the closure runs inline.
pub fn run_blocking<R>(f: impl FnOnce() -> R) -> R {
    match tokio::runtime::Handle::try_current() {
        Ok(handle)
            if matches!(
                handle.runtime_flavor(),
                tokio::runtime::RuntimeFlavor::MultiThread
            ) =>
        {
            tokio::task::block_in_place(f)
        }
        _ => f(),
    }
}

#[derive(Debug, Clone)]
pub struct Checkpoint {
    pub drive_id: String,
    pub covered_lsn: u64,
    pub at_hlc: u64,
}

#[cfg(test)]
mod commit_version_tests {
    use super::*;
    use spacestorage_types::StorageModeChoice;
    use uuid::Uuid;

    #[tokio::test]
    async fn persistent_version_reloads_from_the_log() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("replication").join("versions.jsonl");
        let engine = StorageEngine::new(Arc::new(WalMetrics::default()));
        engine
            .open_drives(
                Some(dir.path()),
                &[],
                SyncMode::Fdatasync,
                Duration::from_millis(1),
                1024,
                "n1",
            )
            .await
            .unwrap();
        engine.load_version_log(&path).await.unwrap();
        let version = StoredVersion {
            op_id: Uuid::from_u128(4),
            container_id: Uuid::from_u128(8),
            key: b"k".to_vec(),
            value: b"v".to_vec(),
            tombstone: false,
            domain_id: "lab".into(),
            physical_micros: 1_700_000_000_000_000,
            logical: 2,
            node_id: Uuid::from_u128(1),
            storage_mode: StorageModeChoice::Persistent,
            placement_generation: 1,
        };
        assert!(engine.commit_version(version).await.unwrap());
        let floor = engine.hlc_floor("lab").unwrap();
        assert_eq!(floor.physical_micros, 1_700_000_000_000_000);
        assert_eq!(floor.logical, 2);

        let reopened = StorageEngine::new(Arc::new(WalMetrics::default()));
        reopened.load_version_log(&path).await.unwrap();
        let got = reopened.stored_version(Uuid::from_u128(8), b"k").unwrap();
        assert_eq!(got.value, b"v");
        assert!(!got.tombstone);
    }

    #[tokio::test]
    async fn memory_mode_does_not_count_as_durable() {
        let engine = StorageEngine::new(Arc::new(WalMetrics::default()));
        let version = StoredVersion {
            op_id: Uuid::from_u128(1),
            container_id: Uuid::from_u128(2),
            key: b"k".to_vec(),
            value: b"m".to_vec(),
            tombstone: false,
            domain_id: "lab".into(),
            physical_micros: 5,
            logical: 0,
            node_id: Uuid::nil(),
            storage_mode: StorageModeChoice::Memory,
            placement_generation: 0,
        };
        assert!(!engine.commit_version(version).await.unwrap());
    }
}
