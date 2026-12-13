//! Per-key replication versions. Appended and fsynced on the blocking pool
//! after the drive WAL record so a restart rebuilds the LWW index.

use crate::error::StorageError;
use serde::{Deserialize, Serialize};
use spacestorage_types::StorageModeChoice;
use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use uuid::Uuid;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredVersion {
    pub op_id: Uuid,
    pub container_id: Uuid,
    pub key: Vec<u8>,
    pub value: Vec<u8>,
    pub tombstone: bool,
    pub domain_id: String,
    pub physical_micros: u64,
    pub logical: u32,
    pub node_id: Uuid,
    pub storage_mode: StorageModeChoice,
    pub placement_generation: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HlcFloor {
    pub domain_id: String,
    pub physical_micros: u64,
    pub logical: u32,
    pub node_id: Uuid,
}

#[derive(Debug, Default)]
pub struct VersionLog {
    path: Option<PathBuf>,
    index: HashMap<(Uuid, Vec<u8>), StoredVersion>,
}

impl VersionLog {
    pub fn load(path: impl AsRef<Path>) -> Result<Self, StorageError> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut index = HashMap::new();
        if path.exists() {
            let text = std::fs::read_to_string(&path)?;
            for line in text.lines() {
                let line = line.trim();
                if line.is_empty() {
                    continue;
                }
                // A torn last line (crash mid-append) is skipped; earlier lines stand.
                let Ok(version) = serde_json::from_str::<StoredVersion>(line) else {
                    continue;
                };
                let key = (version.container_id, version.key.clone());
                match index.get(&key) {
                    None => {
                        index.insert(key, version);
                    }
                    Some(stored) => {
                        // File order must not resurrect an older HLC after a newer one.
                        // Same order as HlcStamp::compare: physical, logical, node_id.
                        let same_domain = version.domain_id == stored.domain_id;
                        let greater = (
                            version.physical_micros,
                            version.logical,
                            version.node_id,
                        ) > (
                            stored.physical_micros,
                            stored.logical,
                            stored.node_id,
                        );
                        if same_domain && (greater || version.op_id == stored.op_id) {
                            index.insert(key, version);
                        }
                    }
                }
            }
        }
        Ok(Self {
            path: Some(path),
            index,
        })
    }

    pub fn get(&self, container: Uuid, key: &[u8]) -> Option<&StoredVersion> {
        self.index.get(&(container, key.to_vec()))
    }

    /// Clone every row for one container and release any lock before callers dial (`029`).
    pub fn inventory_for_container(&self, container_id: Uuid) -> Vec<StoredVersion> {
        self.index
            .iter()
            .filter_map(|((cid, _), row)| (*cid == container_id).then(|| row.clone()))
            .collect()
    }

    pub fn insert_memory(&mut self, version: StoredVersion) {
        self.index
            .insert((version.container_id, version.key.clone()), version);
    }

    /// Drop one local index row (retired-replica scrub; no replicated delete).
    pub fn remove_key(&mut self, container: Uuid, key: &[u8]) -> bool {
        self.index.remove(&(container, key.to_vec())).is_some()
    }

    /// Append one JSON line and `sync_all` on the calling (blocking) thread.
    pub fn append_fsync(&mut self, version: &StoredVersion) -> Result<(), StorageError> {
        let Some(path) = self.path.clone() else {
            return Err(StorageError::WalCorrupt("version log path unset".into()));
        };
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let line = serde_json::to_string(version)
            .map_err(|e| StorageError::WalCorrupt(format!("version json: {e}")))?;
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)?;
        writeln!(file, "{line}")?;
        file.sync_all()?;
        self.index
            .insert((version.container_id, version.key.clone()), version.clone());
        Ok(())
    }

    pub fn max_in_domain(&self, domain: &str) -> Option<&StoredVersion> {
        self.index
            .values()
            .filter(|v| v.domain_id == domain)
            .max_by(|a, b| {
                a.physical_micros
                    .cmp(&b.physical_micros)
                    .then(a.logical.cmp(&b.logical))
                    .then(a.node_id.cmp(&b.node_id))
                    .then(a.op_id.cmp(&b.op_id))
            })
    }
}

/// WAL `stamp` is milliseconds for catalog puts and microseconds for replication HLCs.
pub fn stamp_to_micros(stamp: u64) -> u64 {
    if stamp >= 100_000_000_000_000 {
        stamp
    } else {
        stamp.saturating_mul(1000)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn version(op: u128, physical: u64, value: &[u8]) -> StoredVersion {
        StoredVersion {
            op_id: Uuid::from_u128(op),
            container_id: Uuid::from_u128(3),
            key: b"k".to_vec(),
            value: value.to_vec(),
            tombstone: false,
            domain_id: "lab".into(),
            physical_micros: physical,
            logical: 0,
            node_id: Uuid::from_u128(1),
            storage_mode: StorageModeChoice::Persistent,
            placement_generation: 4,
        }
    }

    #[test]
    fn append_survives_reload_and_skips_torn_tail() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("versions.jsonl");
        let mut log = VersionLog::load(&path).unwrap();
        log.append_fsync(&version(1, 10, b"a")).unwrap();
        log.append_fsync(&version(2, 20, b"b")).unwrap();
        drop(log);

        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        writeln!(file, "{{not-json").unwrap();
        file.sync_all().unwrap();

        let loaded = VersionLog::load(&path).unwrap();
        let got = loaded.get(Uuid::from_u128(3), b"k").unwrap();
        assert_eq!(got.value, b"b");
        assert_eq!(got.op_id, Uuid::from_u128(2));
        let max = loaded.max_in_domain("lab").unwrap();
        assert_eq!(max.physical_micros, 20);
    }

    #[test]
    fn millis_stamp_scales_to_micros() {
        assert_eq!(stamp_to_micros(1_700_000_000_000), 1_700_000_000_000_000);
        assert_eq!(
            stamp_to_micros(1_700_000_000_000_000),
            1_700_000_000_000_000
        );
    }
}
