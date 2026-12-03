//! `flush` — fsync the generation and checkpoint the translog (`T055`).
//!
//! A flush first refreshes (so every acked document is in a segment), then
//! runs the store's one flush path per shard: fsync the segment/delete files,
//! append the `Flush` marker and advance the manifest checkpoint. No
//! search-specific fsync path exists.

use crate::error::SearchError;
use crate::store::FlushReport;

use super::{IndexEngine, IndexHandle, RefreshPolicy};

impl IndexEngine {
    /// `GET/POST /{index}/_flush`.
    pub async fn flush_index(&self, index: &str) -> Result<FlushReport, SearchError> {
        let handle = self.index(index)?;
        Self::ensure_open(&handle)?;
        super::flush::flush(self, &handle).await
    }
}

/// Refresh, fsync and checkpoint every shard of one index.
pub async fn flush(
    engine: &IndexEngine,
    handle: &std::sync::Arc<IndexHandle>,
) -> Result<FlushReport, SearchError> {
    super::refresh::refresh(engine, handle).await?;
    let seq_no_high = {
        let next = handle
            .next_seq_no
            .load(std::sync::atomic::Ordering::SeqCst);
        next.saturating_sub(1)
    };
    let mut total = FlushReport {
        generation: 0,
        checkpoint: 0,
        segments_fsynced: 0,
        deletes_materialised: 0,
        bytes: 0,
        wal_segments_trimmed: 0,
        duration_ms: 0,
    };
    for entry in handle.shard_table() {
        let one = crate::store::flush::flush(&entry.store, seq_no_high)
            .await
            .map_err(super::store_error)?;
        total.generation = total.generation.max(one.generation);
        total.checkpoint = total.checkpoint.max(one.checkpoint);
        total.segments_fsynced += one.segments_fsynced;
        total.deletes_materialised += one.deletes_materialised;
        total.bytes = total.bytes.saturating_add(one.bytes);
        total.wal_segments_trimmed += one.wal_segments_trimmed;
        total.duration_ms += one.duration_ms;
    }
    Ok(total)
}

/// `refresh` parameter of a write: whether the caller wants visibility now.
pub fn refresh_after_write(policy: RefreshPolicy) -> bool {
    policy.requests_refresh()
}

/// The `_flush` response body (`_shards` plus the fsync counters).
pub fn flush_json(index: &str, shards: usize, report: &FlushReport) -> serde_json::Value {
    serde_json::json!({
        "_shards": {
            "total": shards.max(1),
            "successful": shards.max(1),
            "failed": 0,
        },
        "index": index,
        "generation": report.generation,
        "checkpoint": report.checkpoint,
        "segments_fsynced": report.segments_fsynced,
        "bytes": report.bytes,
        "wal_segments_trimmed": report.wal_segments_trimmed,
        "took_ms": report.duration_ms,
    })
}
