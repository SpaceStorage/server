//! Snapshot create/get/delete/restore (`T121`; FR-OS-1314; FR-OS-1718;
//! `contracts/persistence-v1.md` §8).
//!
//! A snapshot is a **committed generation**: for each selected index the shard
//! manifest is captured first, then exactly the segment files and delete deltas
//! that manifest names are copied into
//! `<repository>/<snapshot>/indices/<index-uuid>/<shard:05>/`. Every copied file
//! carries a CRC32 in `snapshot.json`, which is written **last** — an
//! interrupted create leaves a directory without a manifest, and such a
//! directory is never listed and is deleted by the failed create (§8: "complete
//! or absent, never partial-success").
//!
//! The capture is the segment set, not the WAL tail: an acknowledged document
//! that was not refreshed before the snapshot is not in it. Restore rebuilds the
//! in-memory table from the restored segments, re-verifies every checksum and
//! `SGF1` footer before publishing, and reports the real restored shard/segment/
//! document counts.
//!
//! All file IO goes through [`super::blocking`] on the blocking pool.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::seg::{DeleteDelta, SegmentReader};

use super::blocking::{self, SITE_SNAPSHOT_COPY, SITE_SNAPSHOT_META};
use super::error::StoreError;
use super::manifest::{ShardManifest, ShardPaths};
use super::repository::Repository;
use super::shard::SegmentSet;

/// The snapshot manifest format this build writes and reads.
pub const SNAPSHOT_FORMAT: u32 = 1;
/// The manifest file inside one snapshot directory.
pub const SNAPSHOT_FILE: &str = "snapshot.json";
/// The index directory inside one snapshot.
pub const INDICES_DIR: &str = "indices";

/// One copied file with its checksum.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotFile {
    /// Relative name inside the shard directory (`manifest.json`,
    /// `seg/<uuid>.seg`, `deletes/<uuid>.del`).
    pub name: String,
    pub bytes: u64,
    pub crc32: u32,
}

/// One segment as captured by the snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotSegment {
    pub uuid: Uuid,
    pub doc_count: u32,
    pub max_doc: u32,
    pub level: u8,
    pub bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deletes: Option<String>,
}

/// One shard's captured manifest and file inventory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotShard {
    pub shard_id: u32,
    pub generation: u64,
    pub local_checkpoint: u64,
    pub primary_term: u64,
    /// Live documents in the committed set.
    pub docs: u32,
    pub segments: Vec<SnapshotSegment>,
    pub files: Vec<SnapshotFile>,
    /// Sum of the copied file sizes.
    pub bytes: u64,
}

/// One index's captured metadata and shards.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SnapshotIndex {
    pub name: String,
    pub uuid: Uuid,
    /// The create body (`settings`/`mappings`/`aliases`) restored verbatim.
    pub create_body: Value,
    pub shards: Vec<SnapshotShard>,
}

/// `snapshot.json` — the complete-or-absent marker (§8).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SnapshotManifest {
    pub format: u32,
    pub name: String,
    pub repository: String,
    /// The version band the snapshot was taken on.
    pub version: String,
    pub state: String,
    pub start_time_in_millis: u64,
    pub end_time_in_millis: u64,
    pub indices: Vec<SnapshotIndex>,
    pub total_shards: u64,
    pub total_files: u64,
    pub total_bytes: u64,
    pub total_docs: u64,
}

impl SnapshotManifest {
    /// `_all` names the listed indices, in captured order.
    pub fn index_names(&self) -> Vec<&str> {
        self.indices.iter().map(|index| index.name.as_str()).collect()
    }

    pub fn index(&self, name: &str) -> Option<&SnapshotIndex> {
        self.indices.iter().find(|index| index.name == name)
    }

    /// The `GET _snapshot/{repo}/{snap}` body.
    pub fn to_json(&self) -> Value {
        let indices: Vec<Value> = self
            .indices
            .iter()
            .map(|index| {
                Value::String(index.name.clone())
            })
            .collect();
        let successful: u64 = self
            .indices
            .iter()
            .map(|index| index.shards.len() as u64)
            .sum();
        serde_json::json!({
            "snapshot": self.name,
            "uuid": snapshot_uuid(self),
            "version_id": 8150099,
            "version": self.version,
            "indices": indices,
            "data_streams": [],
            "include_global_state": false,
            "state": self.state,
            "start_time_in_millis": self.start_time_in_millis,
            "end_time_in_millis": self.end_time_in_millis,
            "duration_in_millis": self.end_time_in_millis.saturating_sub(self.start_time_in_millis),
            "failures": [],
            "shards": {
                "total": self.total_shards,
                "failed": 0,
                "successful": successful,
            },
        })
    }
}

/// A stable snapshot UUID derived from its identity (no second identity store).
fn snapshot_uuid(manifest: &SnapshotManifest) -> String {
    let mut bytes = [0u8; 16];
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in manifest
        .repository
        .bytes()
        .chain([b'/'])
        .chain(manifest.name.bytes())
    {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    bytes[..8].copy_from_slice(&hash.to_be_bytes());
    bytes[8..].copy_from_slice(&hash.rotate_left(17).to_be_bytes());
    bytes[6] = (bytes[6] & 0x0f) | 0x50;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Uuid::from_bytes(bytes).to_string()
}

/// One shard to capture.
#[derive(Debug, Clone)]
pub struct SnapshotShardSource {
    pub shard_id: u32,
    pub paths: ShardPaths,
    pub manifest: ShardManifest,
    /// Effective live documents after delete deltas (the manifest's
    /// `num_docs` counts pre-delta segment rows).
    pub live_docs: u32,
}

/// One index to capture.
#[derive(Debug, Clone)]
pub struct SnapshotIndexSource {
    pub name: String,
    pub uuid: Uuid,
    pub create_body: Value,
    pub shards: Vec<SnapshotShardSource>,
}

fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

fn shard_dir(root: &Path, index: Uuid, shard_id: u32) -> PathBuf {
    root.join(INDICES_DIR)
        .join(index.to_string())
        .join(format!("{shard_id:05}"))
}

fn copy_file(source: &Path, destination: &Path) -> Result<(u64, u32), StoreError> {
    let bytes = blocking::read_file(SITE_SNAPSHOT_COPY, source)?;
    let crc32 = crc32fast::hash(&bytes);
    blocking::write_atomic(SITE_SNAPSHOT_COPY, destination, &bytes)?;
    Ok((bytes.len() as u64, crc32))
}

/// Capture `sources` into `<repository>/<name>`.
///
/// `snapshot.json` is written last; a failure removes the whole directory, so a
/// caller never sees a partial snapshot.
pub fn capture(
    repository: &Repository,
    name: &str,
    sources: &[SnapshotIndexSource],
    version: &str,
) -> Result<SnapshotManifest, StoreError> {
    let started = now_millis();
    let root = repository.snapshot_dir(name);
    let outcome = capture_into(repository, name, &root, sources, version, started);
    if outcome.is_err() {
        // Complete or absent: a failed create never leaves a listable snapshot.
        let _ = blocking::remove_dir_all(SITE_SNAPSHOT_META, &root);
    }
    outcome
}

fn capture_into(
    repository: &Repository,
    name: &str,
    root: &Path,
    sources: &[SnapshotIndexSource],
    version: &str,
    started: u64,
) -> Result<SnapshotManifest, StoreError> {
    blocking::create_dir_all(SITE_SNAPSHOT_META, root)?;
    let mut indices = Vec::with_capacity(sources.len());
    let mut total_shards = 0u64;
    let mut total_files = 0u64;
    let mut total_bytes = 0u64;
    let mut total_docs = 0u64;

    for source in sources {
        let mut shards = Vec::with_capacity(source.shards.len());
        for shard in &source.shards {
            let destination = shard_dir(root, source.uuid, shard.shard_id);
            blocking::create_dir_all(SITE_SNAPSHOT_META, &destination)?;
            let mut files = Vec::new();

            // The manifest is the inventory: write the captured bytes first so
            // the snapshot records exactly what was committed.
            let manifest_bytes = shard.manifest.encode();
            let manifest_crc = crc32fast::hash(&manifest_bytes);
            blocking::write_atomic(
                SITE_SNAPSHOT_COPY,
                &destination.join(super::manifest::MANIFEST_NAME),
                &manifest_bytes,
            )?;
            files.push(SnapshotFile {
                name: super::manifest::MANIFEST_NAME.to_string(),
                bytes: manifest_bytes.len() as u64,
                crc32: manifest_crc,
            });

            let mut segments = Vec::with_capacity(shard.manifest.segments.len());
            for row in &shard.manifest.segments {
                let source_path = shard.paths.segment_path(row.uuid);
                let relative = format!("seg/{}", row.file_name());
                let (bytes, crc32) =
                    copy_file(&source_path, &destination.join(&relative))?;
                if bytes != row.bytes {
                    return Err(StoreError::Store {
                        detail: format!(
                            "segment {} changed while it was snapshotted: manifest says {} bytes, \
                             read {bytes}",
                            row.uuid, row.bytes
                        ),
                    });
                }
                files.push(SnapshotFile {
                    name: relative,
                    bytes,
                    crc32,
                });
                segments.push(SnapshotSegment {
                    uuid: row.uuid,
                    doc_count: row.doc_count,
                    max_doc: row.max_doc,
                    level: row.level,
                    bytes: row.bytes,
                    deletes: row.deletes.clone(),
                });
                if let Some(relative) = &row.deletes {
                    let (bytes, crc32) = copy_file(
                        &shard.paths.shard_dir.join(relative),
                        &destination.join(relative),
                    )?;
                    files.push(SnapshotFile {
                        name: relative.clone(),
                        bytes,
                        crc32,
                    });
                }
            }

            let shard_bytes: u64 = files.iter().map(|file| file.bytes).sum();
            total_shards += 1;
            total_files += files.len() as u64;
            total_bytes += shard_bytes;
            total_docs += u64::from(shard.live_docs);
            shards.push(SnapshotShard {
                shard_id: shard.shard_id,
                generation: shard.manifest.generation,
                local_checkpoint: shard.manifest.local_checkpoint,
                primary_term: shard.manifest.primary_term,
                docs: shard.live_docs,
                segments,
                files,
                bytes: shard_bytes,
            });
        }
        indices.push(SnapshotIndex {
            name: source.name.clone(),
            uuid: source.uuid,
            create_body: source.create_body.clone(),
            shards,
        });
    }

    let manifest = SnapshotManifest {
        format: SNAPSHOT_FORMAT,
        name: name.to_string(),
        repository: repository.name.clone(),
        version: version.to_string(),
        state: "SUCCESS".into(),
        start_time_in_millis: started,
        end_time_in_millis: now_millis(),
        indices,
        total_shards,
        total_files,
        total_bytes,
        total_docs,
    };
    let bytes = serde_json::to_vec_pretty(&manifest).map_err(|error| StoreError::Store {
        detail: format!("snapshot manifest could not be encoded: {error}"),
    })?;
    blocking::write_atomic(SITE_SNAPSHOT_META, &root.join(SNAPSHOT_FILE), &bytes)?;
    Ok(manifest)
}

/// Read one snapshot; `None` when the directory has no complete manifest.
pub fn read(repository: &Repository, name: &str) -> Result<Option<SnapshotManifest>, StoreError> {
    let path = repository.snapshot_dir(name).join(SNAPSHOT_FILE);
    if !blocking::exists(SITE_SNAPSHOT_META, &path) {
        return Ok(None);
    }
    let bytes = blocking::read_file(SITE_SNAPSHOT_META, &path)?;
    let manifest: SnapshotManifest =
        serde_json::from_slice(&bytes).map_err(|error| StoreError::Store {
            detail: format!("snapshot [{name}] manifest is corrupt: {error}"),
        })?;
    if manifest.format != SNAPSHOT_FORMAT {
        return Err(StoreError::Store {
            detail: format!(
                "snapshot [{name}] format {} is not supported (supported: {SNAPSHOT_FORMAT})",
                manifest.format
            ),
        });
    }
    if manifest.name != name {
        return Err(StoreError::Store {
            detail: format!(
                "snapshot directory [{name}] carries a manifest for [{}]",
                manifest.name
            ),
        });
    }
    Ok(Some(manifest))
}

/// Every complete snapshot in a repository, oldest first.
pub fn list(repository: &Repository) -> Result<Vec<SnapshotManifest>, StoreError> {
    let mut snapshots = Vec::new();
    for path in blocking::read_dir(SITE_SNAPSHOT_META, &repository.base)? {
        if !path.is_dir() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if let Some(manifest) = read(repository, name)? {
            snapshots.push(manifest);
        }
    }
    snapshots.sort_by(|left, right| {
        left.start_time_in_millis
            .cmp(&right.start_time_in_millis)
            .then_with(|| left.name.cmp(&right.name))
    });
    Ok(snapshots)
}

/// Delete one snapshot directory; `false` when it was already absent.
pub fn delete(repository: &Repository, name: &str) -> Result<bool, StoreError> {
    Ok(blocking::remove_dir_all(
        SITE_SNAPSHOT_META,
        &repository.snapshot_dir(name),
    )?)
}

/// Restore one shard's files into `target` and return the committed-size set.
///
/// Every file's CRC32 is verified before it is written; the manifest itself is
/// **not** copied (the restored index has a new UUID and a fresh manifest is
/// committed by the caller). Segment readers are opened here, so a refused
/// `SGF1` footer fails the restore before anything is published.
pub fn restore_shard(
    snapshot_root: &Path,
    snapshot: &SnapshotShard,
    index_uuid: Uuid,
    target: &ShardPaths,
) -> Result<SegmentSet, StoreError> {
    let source_dir = shard_dir(snapshot_root, index_uuid, snapshot.shard_id);
    target.create_dirs()?;
    for file in &snapshot.files {
        if file.name == super::manifest::MANIFEST_NAME {
            continue;
        }
        let source = source_dir.join(&file.name);
        let bytes = blocking::read_file(SITE_SNAPSHOT_COPY, &source)?;
        let crc32 = crc32fast::hash(&bytes);
        if crc32 != file.crc32 || bytes.len() as u64 != file.bytes {
            return Err(StoreError::Store {
                detail: format!(
                    "snapshot file [{}] failed verification: {} bytes / crc {crc32:08x}, \
                     manifest says {} bytes / crc {:08x}",
                    file.name,
                    bytes.len(),
                    file.bytes,
                    file.crc32
                ),
            });
        }
        blocking::write_atomic(SITE_SNAPSHOT_COPY, &target.shard_dir.join(&file.name), &bytes)?;
    }

    let mut set = SegmentSet::new(0);
    for segment in &snapshot.segments {
        let path = target.segment_path(segment.uuid);
        if !blocking::exists(SITE_SNAPSHOT_COPY, &path) {
            return Err(StoreError::SegmentMissing {
                segment: segment.uuid.to_string(),
                path: path.display().to_string(),
            });
        }
        let reader = SegmentReader::open(&path)?;
        if reader.doc_count() != segment.doc_count || reader.max_doc() != segment.max_doc {
            return Err(StoreError::Store {
                detail: format!(
                    "segment {} restored with {} docs / {} max_doc, snapshot says {} / {}",
                    segment.uuid,
                    reader.doc_count(),
                    reader.max_doc(),
                    segment.doc_count,
                    segment.max_doc
                ),
            });
        }
        set.push(std::sync::Arc::new(reader));
        set.set_level(segment.uuid, segment.level);
        if let Some(relative) = &segment.deletes {
            let bytes = blocking::read_file(
                SITE_SNAPSHOT_COPY,
                &target.shard_dir.join(relative),
            )?;
            let delta = DeleteDelta::decode(&bytes).map_err(|error| {
                StoreError::DeleteDeltaCorrupt {
                    path: relative.clone(),
                    detail: error.to_string(),
                }
            })?;
            set.set_delete(segment.uuid, delta);
        }
    }
    if set.num_docs() != snapshot.docs {
        return Err(StoreError::Store {
            detail: format!(
                "restored shard {} has {} live docs, snapshot says {}",
                snapshot.shard_id,
                set.num_docs(),
                snapshot.docs
            ),
        });
    }
    Ok(set)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::seg::{
        DvNum, DvOrd, FieldInput, LiveDocs, Norms, Posting, SegmentConfig, SegmentWriter,
        StoredFields, TermPostings, TypeId,
    };
    use crate::store::manifest::ShardPaths;
    use crate::store::repository;
    use crate::store::shard::ShardStore;
    use serde_json::json;
    use spacestorage_storage::SyncMode;
    use std::sync::Arc;
    use tempfile::tempdir;

    fn fields() -> Vec<FieldInput> {
        vec![
            FieldInput::new("title", TypeId::Text)
                .with_terms(vec![TermPostings {
                    term: b"alpha".to_vec(),
                    postings: vec![
                        Posting {
                            doc: 0,
                            freq: 1,
                            positions: vec![0],
                            offsets: vec![(0, 5)],
                        },
                        Posting {
                            doc: 1,
                            freq: 1,
                            positions: vec![0],
                            offsets: vec![(0, 5)],
                        },
                    ],
                }])
                .with_norms(Norms::new(vec![1, 1])),
            FieldInput::new("tag", TypeId::Keyword)
                .with_dv_ord(DvOrd::from_positions(2, &[Some(0), Some(1)]).unwrap()),
            FieldInput::new("n", TypeId::Long)
                .with_dv_num(DvNum::from_optional(8, &[Some(1), Some(2)])),
        ]
    }

    async fn store_with_one_segment() -> (tempfile::TempDir, Arc<ShardStore>) {
        let dir = tempdir().unwrap();
        let paths = ShardPaths::under_data_dir(dir.path());
        let index = Uuid::now_v7();
        let store = Arc::new(
            ShardStore::create(paths.clone(), index, 0, SyncMode::Fdatasync, "node-1")
                .await
                .unwrap(),
        );
        let segment = Uuid::now_v7();
        let bytes = SegmentWriter::new(
            SegmentConfig::new(index, 0)
                .with_segment(segment)
                .with_created_lsn(1),
        )
        .max_doc(2)
        .doc_count(2)
        .field(fields()[0].clone())
        .field(fields()[1].clone())
        .field(fields()[2].clone())
        .stored(
            StoredFields::from_entries([
                (0, br#"{"title":"alpha","tag":"a","n":1}"#.to_vec()),
                (1, br#"{"title":"alpha","tag":"b","n":2}"#.to_vec()),
            ])
            .unwrap(),
        )
        .live(LiveDocs::all_live(2))
        .assemble()
        .unwrap()
        .bytes;
        blocking::write_atomic("segment_write", &paths.segment_path(segment), &bytes).unwrap();
        let mut set = SegmentSet::new(0);
        set.push(Arc::new(SegmentReader::open(&paths.segment_path(segment)).unwrap()));
        store.commit_generation(set, 1, 1).unwrap();
        (dir, store)
    }

    #[tokio::test]
    async fn create_lists_and_delete_a_complete_snapshot() {
        let (dir, store) = store_with_one_segment().await;
        let repo = repository::resolve(
            "primary",
            &json!({"type": "fs", "settings": {"location": dir.path().join("repo").to_str().unwrap()}}),
            dir.path(),
        )
        .unwrap();
        repository::verify_writable(&repo).unwrap();
        let metadata = store.manifest();
        let source = SnapshotIndexSource {
            name: "docs".into(),
            uuid: store.index_uuid(),
            create_body: json!({"settings": {}, "mappings": {}, "aliases": {}}),
            shards: vec![SnapshotShardSource {
                shard_id: 0,
                paths: store.paths().clone(),
                manifest: metadata.clone(),
                live_docs: store.pin().num_docs(),
            }],
        };
        let manifest = capture(&repo, "snap-1", &[source], "8.15.0").unwrap();
        assert_eq!(manifest.total_docs, 2);
        assert_eq!(manifest.total_shards, 1);
        // manifest.json + one segment = two files.
        assert_eq!(manifest.total_files, 2);
        assert!(repo.snapshot_dir("snap-1").join(SNAPSHOT_FILE).is_file());
        assert!(repo
            .snapshot_dir("snap-1")
            .join("indices")
            .join(store.index_uuid().to_string())
            .join("00000")
            .join("manifest.json")
            .is_file());

        let listed = list(&repo).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].name, "snap-1");
        assert_eq!(read(&repo, "snap-1").unwrap(), Some(manifest.clone()));

        // A directory without the marker is not a snapshot.
        blocking::create_dir_all(SITE_SNAPSHOT_META, &repo.base.join("partial")).unwrap();
        assert!(read(&repo, "partial").unwrap().is_none());
        assert_eq!(list(&repo).unwrap().len(), 1);

        assert!(delete(&repo, "snap-1").unwrap());
        assert!(!delete(&repo, "snap-1").unwrap());
        assert!(list(&repo).unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_failed_capture_leaves_no_snapshot_and_a_changed_segment_is_refused() {
        let (dir, store) = store_with_one_segment().await;
        let repo = repository::resolve(
            "primary",
            &json!({"type": "fs", "settings": {"location": "repo"}}),
            dir.path(),
        )
        .unwrap();
        let mut manifest = store.manifest();
        // Claim a size the copy cannot match.
        manifest.segments[0].bytes = manifest.segments[0].bytes.saturating_add(1);
        let source = SnapshotIndexSource {
            name: "docs".into(),
            uuid: store.index_uuid(),
            create_body: json!({}),
            shards: vec![SnapshotShardSource {
                shard_id: 0,
                paths: store.paths().clone(),
                manifest,
                live_docs: store.pin().num_docs(),
            }],
        };
        let error = capture(&repo, "broken", &[source], "8.15.0").unwrap_err();
        assert!(error.to_string().contains("changed while it was snapshotted"));
        assert!(!repo.snapshot_dir("broken").exists());
        assert!(list(&repo).unwrap().is_empty());
    }

    #[tokio::test]
    async fn restore_verifies_checksums_and_rebuilds_the_segment_set() {
        let (dir, store) = store_with_one_segment().await;
        let repo = repository::resolve(
            "primary",
            &json!({"type": "fs", "settings": {"location": "repo"}}),
            dir.path(),
        )
        .unwrap();
        // A delete delta is captured and restored with the segment.
        store
            .apply_delete_delta(
                store.manifest().segments[0].uuid,
                DeleteDelta::from_docs([1u32]),
                2,
                1,
            )
            .unwrap();
        let manifest = store.manifest();
        let source = SnapshotIndexSource {
            name: "docs".into(),
            uuid: store.index_uuid(),
            create_body: json!({}),
            shards: vec![SnapshotShardSource {
                shard_id: 0,
                paths: store.paths().clone(),
                manifest,
                live_docs: store.pin().num_docs(),
            }],
        };
        let captured = capture(&repo, "snap-1", &[source], "8.15.0").unwrap();
        let shard = &captured.indices[0].shards[0];
        assert_eq!(shard.docs, 1);

        let target_dir = tempdir().unwrap();
        let target_paths = ShardPaths::under_data_dir(target_dir.path());
        let target_index = Uuid::now_v7();
        let target = ShardStore::create(
            target_paths.clone(),
            target_index,
            0,
            SyncMode::Fdatasync,
            "node-1",
        )
        .await
        .unwrap();
        let set = restore_shard(
            &repo.snapshot_dir("snap-1"),
            shard,
            captured.indices[0].uuid,
            &target_paths,
        )
        .unwrap();
        assert_eq!(set.len(), 1);
        assert_eq!(set.num_docs(), 1, "the delete delta survived the round trip");
        let generation = target.commit_generation(set, 1, 1).unwrap();
        assert_eq!(generation, 1);
        assert_eq!(target.pin().num_docs(), 1);
        // The restored level survives the manifest round trip.
        assert_eq!(
            target.pin().level_of(target.pin().segments[0].segment_id()),
            shard.segments[0].level
        );

        // Corrupt one copied segment: the CRC gate refuses before publish.
        let copied = repo
            .snapshot_dir("snap-1")
            .join("indices")
            .join(captured.indices[0].uuid.to_string())
            .join("00000")
            .join("seg")
            .join(format!("{}.seg", shard.segments[0].uuid));
        blocking::write_atomic(SITE_SNAPSHOT_COPY, &copied, b"not a segment").unwrap();
        let other_dir = tempdir().unwrap();
        let other_paths = ShardPaths::under_data_dir(other_dir.path());
        let error = restore_shard(
            &repo.snapshot_dir("snap-1"),
            shard,
            captured.indices[0].uuid,
            &other_paths,
        )
        .unwrap_err();
        assert!(error.to_string().contains("failed verification"), "{error}");
    }
}
