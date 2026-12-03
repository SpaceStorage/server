//! Flush — fsync the generation, checkpoint the translog and materialise the
//! delete deltas (`T043`; `contracts/persistence-v1.md` §5).
//!
//! ```text
//! fsync every segment referenced by the current generation
//!   → write Flush TxnMarker with seq_no_high
//!   → replace manifest with the new local_checkpoint
//!   → drop WAL segments older than the checkpoint
//! ```
//!
//! The fsync loop runs as one [`blocking::offload`] task, so every syscall is
//! `ExecContext::OffWorker`; the marker and manifest writes use the same seam.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use super::blocking;
use super::error::StoreError;
use super::shard::ShardStore;
use super::txn::{SearchMarker, SearchMarkerRecord};

/// What one flush did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlushReport {
    /// The generation that was flushed.
    pub generation: u64,
    /// The checkpoint the manifest now records.
    pub checkpoint: u64,
    /// Segment files fsynced.
    pub segments_fsynced: usize,
    /// Delete-delta files rewritten.
    pub deletes_materialised: usize,
    /// Total bytes covered by the fsyncs.
    pub bytes: u64,
    /// WAL files removed because every record is at or below the checkpoint.
    pub wal_segments_trimmed: usize,
    /// Wall-clock duration.
    pub duration_ms: u64,
}

/// Flush a shard: fsync the current generation, append the `Flush` marker and
/// checkpoint the manifest.
pub async fn flush(store: &ShardStore, seq_no_high: u64) -> Result<FlushReport, StoreError> {
    let started = Instant::now();
    let set = store.pin();
    let generation = set.generation;

    // Collect the files first; the offload closure must own its input.
    let mut files: Vec<PathBuf> = Vec::with_capacity(set.segments.len() + set.deletes.len());
    let mut delete_bytes: Vec<(PathBuf, Vec<u8>)> = Vec::with_capacity(set.deletes.len());
    for reader in &set.segments {
        files.push(store.paths().segment_path(reader.segment_id()));
    }
    for (segment, delta) in &set.deletes {
        let path = store.paths().delete_path(*segment);
        files.push(path.clone());
        delete_bytes.push((path, delta.encode()?));
    }

    // Materialise every delta the generation carries first, so the `.del` on
    // disk is exactly what the searcher applies and the fsync loop sees a file.
    let materialise = delete_bytes.clone();
    blocking::offload("flush_delete_delta", move || {
        for (path, bytes) in &materialise {
            blocking::write_atomic("flush_delete_delta", path, bytes)?;
        }
        Ok::<_, StoreError>(())
    })
    .await
    .map_err(|error| StoreError::Io {
        site: "flush_delete_delta",
        detail: error.to_string(),
    })??;

    let to_fsync = files.clone();
    let segment_count = set.segments.len();
    let (fsynced, bytes) = blocking::offload("flush", move || {
        let mut total = 0u64;
        for path in &to_fsync {
            let len = blocking::file_len("flush_len", path)?;
            blocking::fsync_path("flush_fsync", path)?;
            total = total.saturating_add(len);
        }
        Ok::<_, StoreError>((segment_count, total))
    })
    .await
    .map_err(|error| StoreError::Io {
        site: "flush",
        detail: error.to_string(),
    })??;

    let checkpoint = store.wal().durable_lsn();
    let marker = SearchMarkerRecord::new(SearchMarker::Flush, generation, seq_no_high);
    store.marker(&marker, now_stamp()).await?;
    let manifest = store.checkpoint(checkpoint)?;
    // Retention: a WAL file wholly covered by the new checkpoint is no longer
    // needed for replay (`T120`). The active/newest file is always kept.
    let trimmed = super::recovery::trim_wal_below(store.paths(), manifest.local_checkpoint)?;

    Ok(FlushReport {
        generation,
        checkpoint: manifest.local_checkpoint,
        segments_fsynced: fsynced,
        deletes_materialised: delete_bytes.len(),
        bytes,
        wal_segments_trimmed: trimmed.len(),
        duration_ms: started.elapsed().as_millis() as u64,
    })
}

/// A monotone stamp for the marker record. Wall-clock milliseconds since the
/// Unix epoch; the WAL treats it as opaque metadata.
fn now_stamp() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

/// A shard's current generation and checkpoint, for the `_flush` response
/// before a flush runs.
pub fn status(store: &ShardStore) -> (u64, u64, usize) {
    let set: Arc<_> = store.pin();
    (
        set.generation,
        store.manifest().local_checkpoint,
        set.segments.len(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::seg::{
        DeleteDelta, FieldInput, LiveDocs, SegmentConfig, SegmentWriter, StoredFields, TypeId,
    };
    use crate::store::manifest::ShardPaths;
    use crate::store::shard::SegmentSet;
    use crate::store::txn::SearchTxn;
    use crate::seg::SegmentReader;
    use tempfile::tempdir;
    use uuid::Uuid;

    fn segment_bytes(index: Uuid) -> Vec<u8> {
        SegmentWriter::new(SegmentConfig::new(index, 0))
            .max_doc(1)
            .doc_count(1)
            .field(FieldInput::new("t", TypeId::Keyword))
            .stored(StoredFields::from_entries([(0u32, br#"{"t":"a"}"#.to_vec())]).unwrap())
            .live(LiveDocs::all_live(1))
            .assemble()
            .unwrap()
            .bytes
    }

    #[tokio::test]
    async fn flush_fsyncs_the_generation_and_checkpoints_the_manifest() {
        let dir = tempdir().unwrap();
        let paths = ShardPaths::under_data_dir(dir.path());
        let index = Uuid::now_v7();
        let store = ShardStore::create(
            paths.clone(),
            index,
            0,
            spacestorage_storage::SyncMode::Fdatasync,
            "node-1",
        )
        .await
        .unwrap();

        let bytes = segment_bytes(index);
        let reader = Arc::new(SegmentReader::from_bytes(bytes.clone()).unwrap());
        let segment_id = reader.segment_id();
        blocking::write_atomic("segment_write", &paths.segment_path(segment_id), &bytes)
            .unwrap();
        let mut set = SegmentSet::new(0);
        set.push(reader);
        set.set_delete(segment_id, DeleteDelta::from_docs([0u32]));
        store.commit_generation(set, 0, 0).unwrap();

        store
            .append(&SearchTxn::index("a", 3, 1, b"{}".to_vec()), 0)
            .await
            .unwrap();
        let checkpoint = store.wal().durable_lsn();
        assert!(checkpoint > 0);

        let report = flush(&store, 3).await.unwrap();
        assert_eq!(report.generation, 1);
        assert!(report.checkpoint >= checkpoint);
        assert_eq!(report.segments_fsynced, 1);
        assert_eq!(report.deletes_materialised, 1);
        assert!(paths.delete_path(segment_id).exists());

        let manifest = store.manifest();
        assert!(manifest.local_checkpoint >= checkpoint);
        assert_eq!(manifest.translog_generation, 1);

        // The flush marker is present in the WAL and decodes as `Flush`.
        let state = crate::store::recovery::read_wal_state(&paths, index).unwrap();
        assert!(state
            .markers
            .iter()
            .any(|marker| marker.marker.marker == SearchMarker::Flush && marker.marker.seq_no_high == 3));
    }

    #[tokio::test]
    async fn a_flush_of_an_empty_generation_is_not_an_error() {
        let dir = tempdir().unwrap();
        let paths = ShardPaths::under_data_dir(dir.path());
        let index = Uuid::now_v7();
        let store = ShardStore::create(
            paths,
            index,
            0,
            spacestorage_storage::SyncMode::Fdatasync,
            "node-1",
        )
        .await
        .unwrap();
        let report = flush(&store, 0).await.unwrap();
        assert_eq!(report.segments_fsynced, 0);
        assert_eq!(report.deletes_materialised, 0);
    }
}
