//! `manifest.json` — the shard's authoritative state (`T040`;
//! `contracts/persistence-v1.md` §2).
//!
//! One UTF-8 JSON object, replaced atomically (`tmp` → fsync → rename → dir
//! fsync). The manifest names the segment set and its delete files; it never
//! carries a mapping or settings body (those are catalog state).
//!
//! `generation` is monotone: a manifest read with a lower generation than the
//! one already in memory is ignored by [`ShardStore`](super::shard::ShardStore),
//! not applied.

use std::fmt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::blocking;
use super::error::StoreError;

/// The manifest format version this build writes and reads.
pub const MANIFEST_FORMAT: u32 = 1;

/// The manifest file name inside a shard directory.
pub const MANIFEST_NAME: &str = "manifest.json";

/// The subdirectory that carries `SGF1` segments.
pub const SEGMENTS_DIR: &str = "seg";

/// The subdirectory that carries `<segment-uuid>.del` delete deltas.
pub const DELETES_DIR: &str = "deletes";

/// One segment row in the manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SegmentRef {
    /// The segment UUID, also its file stem under `seg/`.
    pub uuid: Uuid,
    /// Live documents in this segment.
    pub doc_count: u32,
    /// The segment's doc-id space (`0..max_doc`).
    pub max_doc: u32,
    /// Segment file size on disk.
    pub bytes: u64,
    /// Merge level; `0` for a freshly flushed segment.
    pub level: u8,
    /// The WAL LSN that created the segment.
    pub created_lsn: u64,
    /// Relative path to the delete delta, if any (`deletes/<uuid>.del`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deletes: Option<String>,
}

impl SegmentRef {
    /// A fresh segment with no delete delta.
    pub fn new(meta: &crate::seg::SegmentMetadata) -> Self {
        Self {
            uuid: meta.segment_id,
            doc_count: meta.doc_count,
            max_doc: meta.max_doc,
            bytes: meta.bytes,
            level: meta.level,
            created_lsn: meta.created_lsn,
            deletes: None,
        }
    }

    /// The segment file path under `segments_dir`.
    pub fn file_name(&self) -> String {
        format!("{}.seg", self.uuid)
    }
}

/// The shard lifecycle state the manifest records.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShardManifestState {
    /// Open and serving.
    Active,
    /// A recovery failure left the shard unusable (`red`).
    Red,
    /// Closed deliberately.
    Closed,
}

/// `manifest.json` shape (`contracts/persistence-v1.md` §2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShardManifest {
    /// Format version, always [`MANIFEST_FORMAT`].
    pub format: u32,
    /// The index UUID that owns this shard.
    pub index_uuid: Uuid,
    /// The shard ordinal.
    pub shard_id: u32,
    /// Monotone generation; the refresh/commit counter.
    pub generation: u64,
    /// The highest WAL LSN durably applied to a segment set.
    pub local_checkpoint: u64,
    /// The highest WAL LSN known cluster-wide.
    pub global_checkpoint: u64,
    /// The primary term at the time of the write.
    pub primary_term: u64,
    /// The translog generation.
    pub translog_generation: u64,
    /// The committed segment set.
    pub segments: Vec<SegmentRef>,
    /// The shard state.
    pub state: ShardManifestState,
    /// The TSDS generation marker, so a reopen resolves the same backing index
    /// (`FR-OS-907`/`FR-OS-1711`). Absent for an ordinary index, and absent on
    /// disk for every manifest this field did not exist for (byte-identical).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tsds: Option<TsdsGeneration>,
}

/// The durable time-series generation marker of a shard (`T152`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TsdsGeneration {
    /// The data stream (or the physical index before Increment 8 streams).
    pub stream: String,
    /// The generation ordinal.
    pub generation: u64,
    /// The write/backing index name the marker resolves.
    pub write_index: String,
}

impl ShardManifest {
    /// A fresh, empty, active manifest at generation `0`.
    pub fn new(index_uuid: Uuid, shard_id: u32) -> Self {
        Self {
            format: MANIFEST_FORMAT,
            index_uuid,
            shard_id,
            generation: 0,
            local_checkpoint: 0,
            global_checkpoint: 0,
            primary_term: 0,
            translog_generation: 0,
            segments: Vec::new(),
            state: ShardManifestState::Active,
            tsds: None,
        }
    }

    /// Validate the format and the invariants a reader relies on.
    pub fn validate(&self) -> Result<(), StoreError> {
        if self.format != MANIFEST_FORMAT {
            return Err(StoreError::ManifestCorrupt {
                path: MANIFEST_NAME.into(),
                detail: format!(
                    "format version {} is not supported (supported: {MANIFEST_FORMAT})",
                    self.format
                ),
            });
        }
        let mut seen: Vec<Uuid> = Vec::with_capacity(self.segments.len());
        for segment in &self.segments {
            if segment.max_doc < segment.doc_count {
                return Err(StoreError::ManifestCorrupt {
                    path: MANIFEST_NAME.into(),
                    detail: format!(
                        "segment {} has doc_count {} > max_doc {}",
                        segment.uuid, segment.doc_count, segment.max_doc
                    ),
                });
            }
            if seen.contains(&segment.uuid) {
                return Err(StoreError::ManifestCorrupt {
                    path: MANIFEST_NAME.into(),
                    detail: format!("segment {} is listed twice", segment.uuid),
                });
            }
            seen.push(segment.uuid);
        }
        Ok(())
    }

    /// The total live document count across the committed set.
    pub fn num_docs(&self) -> u32 {
        self.segments
            .iter()
            .fold(0u32, |acc, segment| acc.saturating_add(segment.doc_count))
    }

    /// Encode the manifest as the one JSON object the contract describes.
    pub fn encode(&self) -> Vec<u8> {
        // `serde_json` on a field-ordered `struct` is deterministic; the pretty
        // form keeps a human troubleshooting a shard able to read it.
        let mut bytes = serde_json::to_vec_pretty(self).expect("manifest has no map keys");
        bytes.push(b'\n');
        bytes
    }

    /// Parse and validate a manifest image.
    pub fn parse(bytes: &[u8]) -> Result<Self, StoreError> {
        let manifest: Self =
            serde_json::from_slice(bytes).map_err(|error| StoreError::ManifestCorrupt {
                path: MANIFEST_NAME.into(),
                detail: error.to_string(),
            })?;
        manifest.validate()?;
        Ok(manifest)
    }

    /// Write `manifest.json` atomically and durably.
    pub fn write(&self, shard_dir: &Path) -> Result<(), StoreError> {
        let path = shard_dir.join(MANIFEST_NAME);
        blocking::write_atomic("manifest_write", &path, &self.encode())?;
        Ok(())
    }

    /// Read `manifest.json`; a missing file is [`StoreError::ManifestMissing`].
    pub fn read(shard_dir: &Path) -> Result<Self, StoreError> {
        let path = shard_dir.join(MANIFEST_NAME);
        if !blocking::exists("manifest_stat", &path) {
            return Err(StoreError::ManifestMissing {
                path: path.display().to_string(),
            });
        }
        let bytes = blocking::read_file("manifest_read", &path)?;
        Self::parse(&bytes).map_err(|error| match error {
            StoreError::ManifestCorrupt { detail, .. } => StoreError::ManifestCorrupt {
                path: path.display().to_string(),
                detail,
            },
            other => other,
        })
    }
}

/// The on-disk layout of one shard (`contracts/persistence-v1.md` §1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShardPaths {
    /// The shard directory.
    pub shard_dir: PathBuf,
}

impl ShardPaths {
    /// `<index_root>/ns/<namespace>/<container>/search/<index-uuid>/<shard:05>/`.
    pub fn in_namespace(
        index_root: &Path,
        namespace: &str,
        container: &str,
        index_uuid: Uuid,
        shard_id: u32,
    ) -> Self {
        Self {
            shard_dir: index_root
                .join("ns")
                .join(namespace)
                .join(container)
                .join("search")
                .join(index_uuid.to_string())
                .join(format!("{shard_id:05}")),
        }
    }

    /// A shard directory given directly, for recovery and tests.
    pub fn under_data_dir(shard_dir: impl Into<PathBuf>) -> Self {
        Self {
            shard_dir: shard_dir.into(),
        }
    }

    /// `seg/`.
    pub fn segments_dir(&self) -> PathBuf {
        self.shard_dir.join(SEGMENTS_DIR)
    }

    /// `deletes/`.
    pub fn deletes_dir(&self) -> PathBuf {
        self.shard_dir.join(DELETES_DIR)
    }

    /// `wal/` (`DriveWal` appends its own `wal` to the path it is given, so the
    /// shard dir is passed and this is the resulting directory).
    pub fn wal_dir(&self) -> PathBuf {
        self.shard_dir.join("wal")
    }

    /// `manifest.json`.
    pub fn manifest_path(&self) -> PathBuf {
        self.shard_dir.join(MANIFEST_NAME)
    }

    /// `seg/<uuid>.seg`.
    pub fn segment_path(&self, segment: Uuid) -> PathBuf {
        self.segments_dir().join(format!("{segment}.seg"))
    }

    /// `deletes/<uuid>.del`.
    pub fn delete_path(&self, segment: Uuid) -> PathBuf {
        self.deletes_dir().join(format!("{segment}.del"))
    }

    /// Create `seg/`, `deletes/` and `wal/`.
    pub fn create_dirs(&self) -> Result<(), StoreError> {
        blocking::create_dir_all("shard_mkdir", &self.segments_dir())?;
        blocking::create_dir_all("shard_mkdir", &self.deletes_dir())?;
        blocking::create_dir_all("shard_mkdir", &self.wal_dir())?;
        Ok(())
    }
}

impl fmt::Display for ShardPaths {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.shard_dir.display().to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn demo() -> ShardManifest {
        let mut manifest = ShardManifest::new(Uuid::now_v7(), 0);
        manifest.generation = 42;
        manifest.local_checkpoint = 1_048_576;
        manifest.global_checkpoint = 1_048_570;
        manifest.primary_term = 3;
        manifest.translog_generation = 7;
        manifest.segments.push(SegmentRef {
            uuid: Uuid::now_v7(),
            doc_count: 120_000,
            max_doc: 120_000,
            bytes: 91_234_567,
            level: 2,
            created_lsn: 1_048_000,
            deletes: Some(format!("deletes/{}.del", Uuid::nil())),
        });
        manifest
    }

    #[test]
    fn manifest_round_trips_through_json() {
        let manifest = demo();
        let bytes = manifest.encode();
        let parsed = ShardManifest::parse(&bytes).unwrap();
        assert_eq!(parsed, manifest);
        assert!(
            std::str::from_utf8(&bytes)
                .unwrap()
                .contains("\"generation\": 42")
        );
    }

    #[test]
    fn a_missing_manifest_is_named_not_guessed() {
        let dir = tempdir().unwrap();
        let error = ShardManifest::read(dir.path()).unwrap_err();
        assert!(matches!(error, StoreError::ManifestMissing { .. }));
        assert_eq!(error.code(), "manifest_missing");
    }

    #[test]
    fn write_is_atomic_and_durable() {
        let dir = tempdir().unwrap();
        let manifest = demo();
        manifest.write(dir.path()).unwrap();
        assert!(dir.path().join(MANIFEST_NAME).exists());
        assert!(!dir.path().join(format!("{MANIFEST_NAME}.tmp")).exists());
        assert_eq!(ShardManifest::read(dir.path()).unwrap(), manifest);
    }

    #[test]
    fn a_foreign_format_version_is_refused() {
        let mut manifest = demo();
        manifest.format = 2;
        let bytes = serde_json::to_vec(&manifest).unwrap();
        let error = ShardManifest::parse(&bytes).unwrap_err();
        assert!(matches!(error, StoreError::ManifestCorrupt { .. }));
        assert!(error.to_string().contains("format version 2"));
    }

    #[test]
    fn a_duplicate_segment_uuid_is_refused() {
        let mut manifest = demo();
        let segment = manifest.segments[0].clone();
        manifest.segments.push(segment);
        let error = manifest.validate().unwrap_err();
        assert!(error.to_string().contains("listed twice"));
    }

    #[test]
    fn paths_match_the_contract_layout() {
        let index = Uuid::now_v7();
        let segment = Uuid::now_v7();
        let paths = ShardPaths::in_namespace(
            Path::new("/data"),
            "ns1",
            "container-1",
            index,
            3,
        );
        assert_eq!(
            paths.shard_dir,
            Path::new("/data")
                .join("ns/ns1/container-1/search")
                .join(index.to_string())
                .join("00003")
        );
        assert_eq!(
            paths.segment_path(segment),
            paths.shard_dir.join("seg").join(format!("{segment}.seg"))
        );
        assert_eq!(
            paths.delete_path(segment),
            paths.shard_dir.join("deletes").join(format!("{segment}.del"))
        );
        assert_eq!(paths.manifest_path(), paths.shard_dir.join("manifest.json"));

        let dir = tempdir().unwrap();
        let paths = ShardPaths::under_data_dir(dir.path());
        paths.create_dirs().unwrap();
        assert!(paths.segments_dir().is_dir());
        assert!(paths.deletes_dir().is_dir());
        assert!(paths.wal_dir().is_dir());
    }
}
