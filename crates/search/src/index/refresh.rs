//! `refresh` — publish a generation from the in-memory table (`T055`).
//!
//! One refresh rebuilds a single fresh segment per shard from that shard's rows,
//! writes it atomically inside the blocking seam, fsyncs the manifest through
//! [`ShardStore::commit_generation`], swaps the published `ArcSwap`, and appends
//! a `Refresh` marker whose `seq_no_high` is the highest transaction the new
//! generation covers. A shard with nothing to publish keeps its generation.

use std::collections::BTreeMap;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use uuid::Uuid;

use crate::error::SearchError;
use crate::seg::SegmentReader;
use crate::store::{blocking, SearchMarker, SearchMarkerRecord, SegmentSet};

use super::document::build_segment;
use super::{DocRecord, IndexEngine, IndexHandle};

impl IndexEngine {
    /// `GET/POST /{index}/_refresh`.
    pub async fn refresh_index(&self, index: &str) -> Result<u64, SearchError> {
        let handle = self.index(index)?;
        Self::ensure_open(&handle)?;
        super::refresh::refresh(self, &handle).await
    }
}

/// Rebuild and publish every shard's segment set. Returns the highest published
/// generation (unchanged when there is nothing to publish).
pub async fn refresh(_engine: &IndexEngine, handle: &Arc<IndexHandle>) -> Result<u64, SearchError> {
    let _guard = handle.write_lock.lock().await;
    let metadata = handle.metadata();
    if metadata.state == super::IndexState::Closed {
        // A closed index keeps its published generation; reopening publishes
        // the recovered table. Never promote a closed manifest to `Active`.
        return Ok(handle.generation().generation);
    }
    let docs = handle.docs.read().clone();

    let seq_no_high = {
        let next = handle.next_seq_no.load(Ordering::SeqCst);
        next.saturating_sub(1)
    };
    let primary_term = handle.primary_term.load(Ordering::SeqCst).max(1);
    let mut published = 0u64;

    for entry in handle.shard_table() {
        let shard_id = entry.shard_id;
        let mut rows: BTreeMap<String, DocRecord> = BTreeMap::new();
        for (id, record) in &docs {
            if record.shard == shard_id {
                rows.insert(id.clone(), record.clone());
            }
        }
        let current = entry.store.pin();
        if rows.is_empty() && current.is_empty() {
            published = published.max(current.generation);
            continue;
        }

        let set = if rows.is_empty() {
            // Every document of this shard was deleted: publish an empty
            // generation instead of a segment with no rows.
            SegmentSet::new(0)
        } else {
            let mapping = metadata.mapping.clone();
            let registry = metadata.analysis.clone();
            let index_uuid = metadata.uuid;
            let segment_id = Uuid::new_v4();
            let path = entry.store.paths().segment_path(segment_id);
            let reader = blocking::offload_result("index_segment_build", move || {
                let bytes = build_segment(index_uuid, segment_id, &mapping, &registry, &rows)?;
                blocking::write_atomic("index_segment_write", &path, &bytes).map_err(|error| {
                    SearchError::CorruptSegment {
                        section: "index".into(),
                        detail: error.to_string(),
                    }
                })?;
                SegmentReader::open(&path).map_err(|error| SearchError::CorruptSegment {
                    section: "index".into(),
                    detail: error.to_string(),
                })
            })
            .await
            .map_err(|error| SearchError::CorruptSegment {
                section: "index".into(),
                detail: error.to_string(),
            })??;
            SegmentSet::new(0).with_segment(Arc::new(reader))
        };

        let store = Arc::clone(&entry.store);
        let generation = blocking::offload_result("index_commit_generation", move || {
            store
                .commit_generation(set, seq_no_high, primary_term)
                .map_err(super::store_error)
        })
        .await
        .map_err(|error| SearchError::CorruptSegment {
            section: "index".into(),
            detail: error.to_string(),
        })??;

        let marker = SearchMarkerRecord::new(SearchMarker::Refresh, generation, seq_no_high);
        entry
            .store
            .marker(&marker, super::document::stamp())
            .await
            .map_err(super::store_error)?;
        published = published.max(generation);
    }

    Ok(published)
}
