//! Container snapshot artifact: capture and restore (`021` FR-121; data-model
//! §14; storage-layout §10/§11; T163/T164).
//!
//! The artifact is a **consistent point-in-time copy of one container**, not a
//! Prometheus TSDB directory and not a shippable remote block. It contains:
//!
//! ```text
//! snapshots/<id>/manifest.json      container metadata, point-in-time, parts
//! snapshots/<id>/ts/manifest.json   the copied durable part list
//! snapshots/<id>/ts/<partition>/*.part
//! snapshots/<id>/wal/*.wal          WAL segments up to the high-water LSN
//! ```
//!
//! Capture runs on the blocking pool under the engine's writer lock, so a
//! concurrent append, flush or merge cannot produce a partially merged part: the
//! manifest references only `durable` parts and the WAL high-water mark is read
//! from the same pinned instant. Restore opens the artifact as a container
//! ([`crate::TimeSeriesEngine::open_snapshot`]), which loads the parts and
//! replays the copied WAL past the parts' watermark — the real engine path, not
//! a test shortcut.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::error::TimeseriesError;
use crate::part::{PARTS_DIR, Part};

/// Snapshot manifest format version.
pub const SNAPSHOT_FORMAT_VERSION: u32 = 1;
/// The metadata file name inside `snapshots/<id>/`.
pub const SNAPSHOT_MANIFEST_FILE: &str = "manifest.json";
/// The directory holding snapshots under a container root.
pub const SNAPSHOTS_DIR: &str = "snapshots";

/// The snapshot state machine (`021` data-model §14).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SnapshotState {
    Requested,
    Serializing,
    Written,
    Verified,
    Failed,
}

impl SnapshotState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Requested => "requested",
            Self::Serializing => "serializing",
            Self::Written => "written",
            Self::Verified => "verified",
            Self::Failed => "failed",
        }
    }
}

/// The consistency bound: a wall-clock instant and the WAL high-water LSN at
/// that instant (`021` data-model §14).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PointInTime {
    pub ts_ms: i64,
    pub lsn: u64,
}

/// One snapshot run and its state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotArtifact {
    pub snapshot_id: String,
    pub dir: PathBuf,
    pub state: SnapshotState,
    pub point_in_time: PointInTime,
    /// The serialization failure, when `state == Failed`.
    pub failure: Option<String>,
}

impl SnapshotArtifact {
    pub fn requested(snapshot_id: impl Into<String>, dir: PathBuf, at: PointInTime) -> Self {
        Self {
            snapshot_id: snapshot_id.into(),
            dir,
            state: SnapshotState::Requested,
            point_in_time: at,
            failure: None,
        }
    }

    /// `requested → serializing`. Any other transition is a programming error
    /// and is refused instead of silently accepted.
    pub fn begin_serializing(&mut self) -> Result<(), TimeseriesError> {
        self.transition(SnapshotState::Serializing, &[SnapshotState::Requested])
    }

    /// `serializing → written`.
    pub fn mark_written(&mut self) -> Result<(), TimeseriesError> {
        self.transition(SnapshotState::Written, &[SnapshotState::Serializing])
    }

    /// `written → verified`.
    pub fn mark_verified(&mut self) -> Result<(), TimeseriesError> {
        self.transition(SnapshotState::Verified, &[SnapshotState::Written])
    }

    /// Any non-terminal state → `failed`, recording the reason.
    pub fn mark_failed(&mut self, reason: impl Into<String>) {
        self.failure = Some(reason.into());
        self.state = SnapshotState::Failed;
    }

    fn transition(
        &mut self,
        next: SnapshotState,
        allowed: &[SnapshotState],
    ) -> Result<(), TimeseriesError> {
        if allowed.contains(&self.state) {
            self.state = next;
            Ok(())
        } else {
            Err(TimeseriesError::Storage {
                detail: format!(
                    "snapshot {}: cannot move {} -> {}",
                    self.snapshot_id,
                    self.state.as_str(),
                    next.as_str()
                ),
            })
        }
    }
}

/// The artifact metadata (`snapshots/<id>/manifest.json`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SnapshotManifest {
    pub format: u32,
    pub snapshot_id: String,
    pub container_id: Uuid,
    pub namespace: String,
    pub name: String,
    pub type_name: String,
    pub mode: String,
    pub point_in_time: PointInTime,
    pub high_water_lsn: u64,
    /// The durable parts the artifact references, by relative `ts/` path.
    pub parts: Vec<String>,
    /// Every copied WAL segment name.
    pub wal_segments: Vec<String>,
    /// The container definition/options as the description reports them.
    pub definition: serde_json::Value,
    /// The label-index snapshot: series id → labels, from the durable parts.
    pub label_index: BTreeMap<u64, BTreeMap<String, String>>,
    /// Explicitly documents the two things this artifact is **not**.
    pub not: Vec<String>,
}

impl SnapshotManifest {
    /// Read the metadata file of an artifact directory.
    pub fn read(dir: &Path) -> Result<Self, TimeseriesError> {
        let path = dir.join(SNAPSHOT_MANIFEST_FILE);
        let bytes = std::fs::read(&path).map_err(|error| TimeseriesError::Storage {
            detail: format!("snapshot manifest {}: {error}", path.display()),
        })?;
        let manifest: Self =
            serde_json::from_slice(&bytes).map_err(|error| TimeseriesError::Storage {
                detail: format!("snapshot manifest {}: {error}", path.display()),
            })?;
        if manifest.format > SNAPSHOT_FORMAT_VERSION {
            return Err(TimeseriesError::Storage {
                detail: format!(
                    "snapshot manifest {}: format {} is newer than {SNAPSHOT_FORMAT_VERSION}",
                    path.display(),
                    manifest.format
                ),
            });
        }
        Ok(manifest)
    }
}

/// The inputs of one capture; assembled by the engine under its writer lock.
pub struct CaptureRequest<'a> {
    /// `snapshots/<id>`.
    pub snapshot_dir: &'a Path,
    /// The live container root that holds `ts/` and `wal/`.
    pub container_dir: &'a Path,
    pub snapshot_id: String,
    pub container_id: Uuid,
    pub namespace: String,
    pub name: String,
    pub type_name: String,
    pub mode: String,
    /// Durable parts only; the caller filters the pinned set.
    pub parts: &'a [std::sync::Arc<Part>],
    pub high_water_lsn: u64,
    pub now_ms: i64,
    pub definition: serde_json::Value,
}

/// Copy durable parts and WAL segments into `snapshot_dir` and write the
/// metadata manifest. Runs on the blocking pool; the caller transitions the
/// [`SnapshotArtifact`] around it.
pub fn capture(request: CaptureRequest<'_>) -> Result<SnapshotManifest, TimeseriesError> {
    let snapshot_dir = request.snapshot_dir;
    let parts_dir = snapshot_dir.join(PARTS_DIR);
    std::fs::create_dir_all(&parts_dir).map_err(storage_error)?;
    let live_parts_dir = request.container_dir.join(PARTS_DIR);

    let mut part_paths = Vec::new();
    let mut label_index = BTreeMap::new();
    for part in request.parts {
        let Some(source) = part.path.as_deref() else {
            continue;
        };
        let relative =
            source
                .strip_prefix(&live_parts_dir)
                .map_err(|_| TimeseriesError::Storage {
                    detail: format!(
                        "snapshot: part {} is outside {}",
                        source.display(),
                        live_parts_dir.display()
                    ),
                })?;
        let destination = parts_dir.join(relative);
        if let Some(parent) = destination.parent() {
            std::fs::create_dir_all(parent).map_err(storage_error)?;
        }
        copy_or_link(source, &destination)?;
        part_paths.push(relative.to_string_lossy().replace('\\', "/"));
        for (series_id, labels) in part.run.labels.iter() {
            label_index
                .entry(series_id)
                .or_insert_with(|| labels.to_map());
        }
    }
    part_paths.sort();
    crate::part::publish_paths(snapshot_dir, &part_paths)?;

    let mut wal_segments = Vec::new();
    let live_wal = request.container_dir.join("wal");
    let snapshot_wal = snapshot_dir.join("wal");
    if live_wal.is_dir() {
        std::fs::create_dir_all(&snapshot_wal).map_err(storage_error)?;
        let mut entries: Vec<PathBuf> = std::fs::read_dir(&live_wal)
            .map_err(storage_error)?
            .filter_map(|entry| entry.ok().map(|entry| entry.path()))
            .filter(|path| path.extension().and_then(|ext| ext.to_str()) == Some("wal"))
            .collect();
        entries.sort();
        for source in entries {
            let Some(name) = source.file_name() else {
                continue;
            };
            copy_or_link(&source, &snapshot_wal.join(name))?;
            wal_segments.push(name.to_string_lossy().to_string());
        }
    }

    let point_in_time = PointInTime {
        ts_ms: request.now_ms,
        lsn: request.high_water_lsn,
    };
    let manifest = SnapshotManifest {
        format: SNAPSHOT_FORMAT_VERSION,
        snapshot_id: request.snapshot_id,
        container_id: request.container_id,
        namespace: request.namespace,
        name: request.name,
        type_name: request.type_name,
        mode: request.mode,
        point_in_time,
        high_water_lsn: request.high_water_lsn,
        parts: part_paths,
        wal_segments,
        definition: request.definition,
        label_index,
        not: vec![
            "not_a_prometheus_tsdb_directory".into(),
            "not_a_remote_block".into(),
        ],
    };
    write_manifest(snapshot_dir, &manifest)?;
    Ok(manifest)
}

fn write_manifest(dir: &Path, manifest: &SnapshotManifest) -> Result<(), TimeseriesError> {
    let bytes = serde_json::to_vec_pretty(manifest).map_err(|error| TimeseriesError::Storage {
        detail: format!("snapshot manifest: {error}"),
    })?;
    let final_path = dir.join(SNAPSHOT_MANIFEST_FILE);
    let temporary = dir.join(format!("{SNAPSHOT_MANIFEST_FILE}.tmp"));
    std::fs::write(&temporary, &bytes).map_err(storage_error)?;
    {
        let file = std::fs::File::open(&temporary).map_err(storage_error)?;
        file.sync_all().map_err(storage_error)?;
    }
    std::fs::rename(&temporary, &final_path).map_err(storage_error)?;
    crate::part::sync_dir(dir)?;
    Ok(())
}

fn copy_or_link(source: &Path, destination: &Path) -> Result<(), TimeseriesError> {
    match std::fs::hard_link(source, destination) {
        Ok(()) => Ok(()),
        // A hard link can fail across filesystems or when the artifact is on an
        // object-backed mount; a byte copy is the documented fallback.
        Err(_) => std::fs::copy(source, destination)
            .map(|_| ())
            .map_err(storage_error),
    }
}

fn storage_error(error: std::io::Error) -> TimeseriesError {
    TimeseriesError::Storage {
        detail: error.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// T160: the artifact state machine is exactly
    /// `requested → serializing → written → verified | failed`.
    #[test]
    fn t160_the_snapshot_state_machine_is_total_and_ordered() {
        let mut artifact = SnapshotArtifact::requested(
            "20260101T000000Z",
            PathBuf::from("/tmp/snap"),
            PointInTime {
                ts_ms: 1_000,
                lsn: 42,
            },
        );
        assert_eq!(artifact.state, SnapshotState::Requested);
        artifact.begin_serializing().unwrap();
        assert_eq!(artifact.state.as_str(), "serializing");
        artifact.mark_written().unwrap();
        assert_eq!(artifact.state.as_str(), "written");
        artifact.mark_verified().unwrap();
        assert_eq!(artifact.state.as_str(), "verified");
        assert!(
            artifact.begin_serializing().is_err(),
            "no backwards transition"
        );

        let mut failed = SnapshotArtifact::requested(
            "id",
            PathBuf::from("/tmp/snap"),
            PointInTime { ts_ms: 1, lsn: 1 },
        );
        failed.begin_serializing().unwrap();
        failed.mark_failed("disk full");
        assert_eq!(failed.state, SnapshotState::Failed);
        assert_eq!(failed.failure.as_deref(), Some("disk full"));
        assert!(failed.mark_written().is_err());
    }
}
