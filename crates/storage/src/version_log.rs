//! Per-key replication versions. Appended and fsynced on the blocking pool
//! after the drive WAL record so a restart rebuilds the LWW index.

use crate::error::StorageError;
use serde::{Deserialize, Serialize};
use spacestorage_types::{IdempotencyToken, StorageModeChoice};
use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use uuid::Uuid;

/// Supported major for `versions.jsonl` lines (FR-021).
pub const VERSION_LOG_FORMAT_MAJOR: u32 = 1;

fn default_format_major() -> u32 {
    VERSION_LOG_FORMAT_MAJOR
}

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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<IdempotencyToken>,
    #[serde(default = "default_format_major")]
    pub format_major: u32,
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
            let lines: Vec<&str> = text
                .lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .collect();
            let last = lines.len().saturating_sub(1);
            for (line_no, line) in lines.iter().enumerate() {
                // A torn last line (crash mid-append) is skipped; a corrupt
                // earlier line is not a tail and must fail the load.
                let version = match serde_json::from_str::<StoredVersion>(line) {
                    Ok(version) => version,
                    Err(_) if line_no == last => continue,
                    Err(error) => {
                        return Err(StorageError::WalCorrupt(format!(
                            "version log line {line_no}: {error}"
                        )));
                    }
                };
                if version.format_major > VERSION_LOG_FORMAT_MAJOR {
                    return Err(StorageError::FormatTooNew {
                        found: version.format_major,
                        supported: VERSION_LOG_FORMAT_MAJOR,
                    });
                }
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

    pub fn all_versions(&self) -> Vec<StoredVersion> {
        self.index.values().cloned().collect()
    }

    /// Read one page of lines from the version log file without loading the
    /// full file or rebuilding the index (`INV-005`).
    pub fn read_file_page(
        path: impl AsRef<Path>,
        after_line: u64,
        limit: usize,
    ) -> Result<(Vec<StoredVersion>, Option<u64>), StorageError> {
        use std::io::{BufRead, BufReader};
        let path = path.as_ref();
        if !path.exists() {
            return Ok((Vec::new(), None));
        }
        let file = std::fs::File::open(path)?;
        let reader = BufReader::new(file);
        let limit = limit.max(1);
        let mut out = Vec::new();
        let mut next = None;
        for (line_no, line) in reader.lines().enumerate() {
            let line_no = line_no as u64;
            // `after_line` is the index of the first unreturned line (0 starts
            // at the first line; `next` is that same first-unreturned index).
            if line_no < after_line {
                continue;
            }
            let line = line.map_err(|e| StorageError::WalCorrupt(e.to_string()))?;
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if out.len() == limit {
                next = Some(line_no);
                break;
            }
            let version = match serde_json::from_str::<StoredVersion>(trimmed) {
                Ok(version) => version,
                Err(_) => continue,
            };
            if version.format_major > VERSION_LOG_FORMAT_MAJOR {
                return Err(StorageError::FormatTooNew {
                    found: version.format_major,
                    supported: VERSION_LOG_FORMAT_MAJOR,
                });
            }
            out.push(version);
        }
        Ok((out, next))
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
            token: None,
            format_major: VERSION_LOG_FORMAT_MAJOR,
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
    fn a_corrupt_middle_line_fails_the_load() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("versions.jsonl");
        let mut log = VersionLog::load(&path).unwrap();
        log.append_fsync(&version(1, 10, b"a")).unwrap();
        log.append_fsync(&version(2, 20, b"b")).unwrap();
        drop(log);
        let text = std::fs::read_to_string(&path).unwrap();
        let mut lines: Vec<&str> = text.lines().collect();
        lines.insert(0, "{not-json");
        std::fs::write(&path, lines.join("\n")).unwrap();
        let error = VersionLog::load(&path).unwrap_err();
        assert!(
            error.to_string().contains("version log"),
            "middle corruption must not be skipped: {error}"
        );
    }

    #[test]
    fn millis_stamp_scales_to_micros() {
        assert_eq!(stamp_to_micros(1_700_000_000_000), 1_700_000_000_000_000);
        assert_eq!(
            stamp_to_micros(1_700_000_000_000_000),
            1_700_000_000_000_000
        );
    }

    #[test]
    fn old_line_without_token_loads_with_none() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("versions.jsonl");
        let cid = Uuid::from_u128(3);
        let legacy = format!(
            r#"{{"op_id":"00000000-0000-4000-8000-000000000001","container_id":"{cid}","key":[97],"value":[118],"tombstone":false,"domain_id":"lab","physical_micros":10,"logical":0,"node_id":"00000000-0000-4000-8000-000000000001","storage_mode":"Persistent","placement_generation":4}}"#
        );
        std::fs::write(&path, format!("{legacy}\n")).unwrap();
        let loaded = VersionLog::load(&path).unwrap();
        let got = loaded.get(cid, b"a").unwrap();
        assert_eq!(got.token, None);
        assert_eq!(got.format_major, VERSION_LOG_FORMAT_MAJOR);
    }

    #[test]
    fn line_with_token_round_trips_and_index_keeps_it() {
        let token = IdempotencyToken::from_bytes([0xab; 16]);
        let dir = tempdir().unwrap();
        let path = dir.path().join("versions.jsonl");
        let mut row = version(1, 10, b"v");
        row.token = Some(token);
        let mut log = VersionLog::load(&path).unwrap();
        log.append_fsync(&row).unwrap();
        let loaded = VersionLog::load(&path).unwrap();
        let got = loaded.get(row.container_id, &row.key).unwrap();
        assert_eq!(got.token, Some(token));
        assert_eq!(got.value, b"v");
    }

    #[test]
    fn read_file_page_starts_at_line_zero_and_pages_without_gaps() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("versions.jsonl");
        let mut log = VersionLog::load(&path).unwrap();
        for i in 0..5u8 {
            let mut row = version(i as u128 + 1, 10 + i as u64, &[b'v']);
            row.key = vec![b'k', b'0' + i];
            log.append_fsync(&row).unwrap();
        }
        let (first, next) = VersionLog::read_file_page(&path, 0, 2).unwrap();
        let first_keys: Vec<Vec<u8>> = first.iter().map(|v| v.key.clone()).collect();
        assert_eq!(first_keys, vec![b"k0".to_vec(), b"k1".to_vec()]);
        assert_eq!(next, Some(2));
        let (second, next) = VersionLog::read_file_page(&path, next.unwrap(), 2).unwrap();
        let second_keys: Vec<Vec<u8>> = second.iter().map(|v| v.key.clone()).collect();
        assert_eq!(second_keys, vec![b"k2".to_vec(), b"k3".to_vec()]);
        assert_eq!(next, Some(4));
        let (third, next) = VersionLog::read_file_page(&path, next.unwrap(), 2).unwrap();
        let third_keys: Vec<Vec<u8>> = third.iter().map(|v| v.key.clone()).collect();
        assert_eq!(third_keys, vec![b"k4".to_vec()]);
        assert_eq!(next, None);
    }

    #[test]
    fn a_version_log_line_from_a_future_major_is_refused() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("versions.jsonl");
        let cid = Uuid::from_u128(3);
        let future = format!(
            r#"{{"op_id":"00000000-0000-4000-8000-000000000002","container_id":"{cid}","key":[97],"value":[118],"tombstone":false,"domain_id":"lab","physical_micros":20,"logical":0,"node_id":"00000000-0000-4000-8000-000000000001","storage_mode":"Persistent","placement_generation":4,"format_major":99}}"#
        );
        std::fs::write(&path, format!("{future}\n")).unwrap();
        let err = VersionLog::load(&path).unwrap_err();
        assert!(matches!(
            err,
            StorageError::FormatTooNew {
                found: 99,
                supported: VERSION_LOG_FORMAT_MAJOR
            }
        ));
    }
}
