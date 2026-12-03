//! `_forcemerge` (`T107`, T115/T116 wiring; FR-OS-216/219/1704).
//!
//! A merge is a real rewrite through [`crate::store::merge`]: the policy selects
//! inputs, the live docs are rewritten into a fresh compact segment on the
//! blocking pool, the manifest is committed before the searcher generation is
//! swapped, and only then are the input files deleted. The response reports the
//! real before/after segment counts and bytes and the number of deleted
//! documents the rewrite expunged, never a fabricated counter.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use serde_json::{json, Map, Value};

use crate::error::SearchError;
use crate::store::merge::{MergePolicy, MergeReport, merge_segments};

use super::IndexEngine;

/// `_forcemerge` parameters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ForceMergeOptions {
    pub max_num_segments: u32,
    pub only_expunge_deletes: bool,
}

impl Default for ForceMergeOptions {
    fn default() -> Self {
        Self {
            max_num_segments: 1,
            only_expunge_deletes: false,
        }
    }
}

impl IndexEngine {
    /// `POST /{index}/_forcemerge` over one or more already-resolved indices.
    pub async fn forcemerge(
        &self,
        names: &[String],
        options: ForceMergeOptions,
    ) -> Result<Value, SearchError> {
        let mut indices = Map::new();
        let mut total = 0u64;
        let mut successful = 0u64;
        for name in names {
            let handle = self.index(name)?;
            Self::ensure_open(&handle)?;
            let _guard = handle.write_lock.lock().await;
            let seq_no_high = handle.next_seq_no.load(Ordering::SeqCst).saturating_sub(1);
            let primary_term = handle.primary_term.load(Ordering::SeqCst).max(1);
            let policy = MergePolicy::default();
            let mut shards = Map::new();
            for entry in handle.shard_table() {
                let store = Arc::clone(&entry.store);
                let before = store.pin();
                let before_segments = before.len();
                let before_bytes: u64 = before
                    .segments
                    .iter()
                    .map(|reader| reader.metadata(before.level_of(reader.segment_id())).bytes)
                    .sum::<u64>()
                    + before
                        .deletes
                        .values()
                        .map(|delta| delta.encode().map(|bytes| bytes.len() as u64).unwrap_or(0))
                        .sum::<u64>();
                let deleted_before: u64 = before
                    .segments
                    .iter()
                    .map(|reader| {
                        u64::from(reader.max_doc())
                            .saturating_sub(before.live_count(reader.segment_id()))
                    })
                    .sum();
                let mut reports: Vec<MergeReport> = Vec::new();
                loop {
                    let set = store.pin();
                    let Some(selection) = policy.select_for_forcemerge(
                        &set,
                        options.max_num_segments as usize,
                        options.only_expunge_deletes,
                    ) else {
                        break;
                    };
                    let checkpoint = store.wal().durable_lsn();
                    let report = merge_segments(
                        &store,
                        &selection.inputs,
                        selection.level,
                        checkpoint,
                        primary_term,
                    )
                    .await
                    .map_err(super::store_error)?;
                    reports.push(report);
                }
                let after = store.pin();
                let after_segments = after.len();
                let after_bytes: u64 = after
                    .segments
                    .iter()
                    .map(|reader| reader.metadata(after.level_of(reader.segment_id())).bytes)
                    .sum::<u64>()
                    + after
                        .deletes
                        .values()
                        .map(|delta| delta.encode().map(|bytes| bytes.len() as u64).unwrap_or(0))
                        .sum::<u64>();
                let deleted_after: u64 = after
                    .segments
                    .iter()
                    .map(|reader| {
                        u64::from(reader.max_doc())
                            .saturating_sub(after.live_count(reader.segment_id()))
                    })
                    .sum();
                let deleted_expunged: u64 = reports
                    .iter()
                    .map(|report| report.deleted_docs_expunged)
                    .sum();
                total += 1;
                successful += 1;
                shards.insert(
                    entry.shard_id.to_string(),
                    json!([{
                        "before_segments": before_segments,
                        "after_segments": after_segments,
                        "before_bytes": before_bytes,
                        "after_bytes": after_bytes,
                        "reclaimed_bytes": before_bytes.saturating_sub(after_bytes),
                        "deleted_docs_before": deleted_before,
                        "deleted_docs_after": deleted_after,
                        "deleted_docs_expunged": deleted_expunged,
                        "merges": reports.len(),
                        "expunged": deleted_before > deleted_after,
                        "live_docs": after.num_docs(),
                        "_seq_no": seq_no_high,
                    }]),
                );
            }
            indices.insert(name.clone(), json!({ "shards": shards }));
        }
        Ok(json!({
            "_shards": {
                "total": total,
                "successful": successful,
                "failed": total.saturating_sub(successful),
            },
            "indices": indices,
        }))
    }
}
