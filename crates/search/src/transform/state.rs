//! The single transform executor (`T199`; `FR-OS-1504`, `SC-015`).
//!
//! Exactly one process advances a transform: the caller supplies the leader
//! identity it resolved from the control plane, and the tick applies only when
//! that identity equals [`IndexEngine::node_id`]. This mirrors the lifecycle
//! executor (`crate::lifecycle::executor`): `crates/search` never links the
//! control plane.
//!
//! One tick processes one page (`batch_size`, default 500) of the source in
//! `_seq_no` order, starting strictly after the durable checkpoint. The
//! destination `_id` is the source `_id`, so a page that is written twice
//! overwrites the same documents instead of duplicating them. The checkpoint is
//! persisted **after** the writes and the destination refresh, which makes the
//! copy at-least-once and, by key, idempotent: no document is lost and no
//! document is duplicated across a restart.

use serde_json::Value;

use crate::error::SearchError;
use crate::index::{DocWriteResult, IndexEngine, OpType, WriteParams};

use super::{TransformDefinition, TransformStatus};

/// What one transform tick did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransformTickReport {
    /// True only when this node is the leader and the pass ran.
    pub leader: bool,
    /// Transforms that accepted at least one document this tick.
    pub advanced: u64,
    /// Transforms that reached `finished` this tick.
    pub finished: u64,
    pub errors: Vec<String>,
}

impl IndexEngine {
    /// Run one transform pass as `leader`.
    ///
    /// `None` (or a different identity) is a no-op: this node is not the elected
    /// executor, so it never advances a checkpoint.
    pub async fn run_transform_tick(
        &self,
        leader: Option<&str>,
    ) -> Result<TransformTickReport, SearchError> {
        if leader != Some(self.node_id()) {
            return Ok(TransformTickReport {
                leader: false,
                advanced: 0,
                finished: 0,
                errors: Vec::new(),
            });
        }
        let ids: Vec<String> = self.transforms.read().keys().cloned().collect();
        let mut report = TransformTickReport {
            leader: true,
            advanced: 0,
            finished: 0,
            errors: Vec::new(),
        };
        for id in ids {
            let Some(definition) = self.get_transform(&id) else {
                continue;
            };
            if definition.status != TransformStatus::Started {
                continue;
            }
            match self.tick_transform(&definition).await {
                Ok(Some(updated)) => {
                    if updated.status == TransformStatus::Finished
                        && definition.status != TransformStatus::Finished
                    {
                        report.finished += 1;
                    }
                    if updated.stats.documents_processed > definition.stats.documents_processed {
                        report.advanced += 1;
                    }
                    self.save_transform(&updated)?;
                }
                Ok(None) => {}
                Err(error) => report.errors.push(format!("{id}: {error}")),
            }
        }
        Ok(report)
    }

    fn save_transform(&self, definition: &TransformDefinition) -> Result<(), SearchError> {
        self.put_transform_row(&definition.id, &definition.row_json())?;
        self.transforms.write().insert(
            definition.id.clone(),
            std::sync::Arc::new(definition.clone()),
        );
        Ok(())
    }

    /// One page of one transform. `Some(updated)` means a page was consumed.
    async fn tick_transform(
        &self,
        definition: &TransformDefinition,
    ) -> Result<Option<TransformDefinition>, SearchError> {
        let page = match &definition.remote {
            Some(remote) => {
                self.remote_transform_page(
                    remote,
                    &definition.source_index,
                    definition.query.as_ref(),
                    definition.checkpoint,
                    definition.batch_size,
                )
                .await?
            }
            None => self.transform_page(
                &definition.source_index,
                definition.query.as_ref(),
                definition.checkpoint,
                definition.batch_size,
            )?,
        };
        let hits = page
            .get("hits")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();

        if !self.indices.read().contains_key(&definition.target_index) {
            match self.create_index(&definition.target_index, &Value::Null).await {
                Ok(_) => {}
                Err(SearchError::IndexAlreadyExists { .. }) => {}
                Err(error) => return Err(error),
            }
        }

        let params = WriteParams {
            op_type: OpType::Index,
            ..WriteParams::default()
        };
        let mut processed = 0u64;
        let mut indexed = 0u64;
        let mut failed = 0u64;
        let mut highest: Option<u64> = None;
        let mut failure: Option<String> = None;
        for hit in &hits {
            let id = hit.get("_id").and_then(Value::as_str).unwrap_or_default();
            let source = hit.get("_source").cloned().unwrap_or(Value::Null);
            processed += 1;
            let raw = match serde_json::to_vec(&source) {
                Ok(raw) => raw,
                Err(error) => {
                    failed += 1;
                    failure = Some(format!("document [{id}] does not serialize: {error}"));
                    break;
                }
            };
            match self
                .index_document_raw(&definition.target_index, Some(id), &source, &raw, &params)
                .await
            {
                Ok(DocWriteResult { .. }) => {
                    indexed += 1;
                    highest = hit.get("_seq_no").and_then(Value::as_u64).max(highest);
                }
                Err(error) => {
                    failed += 1;
                    failure = Some(format!("document [{id}] failed: {error}"));
                    break;
                }
            }
        }

        // Publish the destination before the checkpoint moves: a crash between
        // the two replays the page, and the `_id` copy makes that harmless.
        self.refresh_index(&definition.target_index).await?;

        let mut updated = definition.clone();
        updated.stats.documents_processed += processed;
        updated.stats.documents_indexed += indexed;
        updated.stats.documents_failed += failed;
        updated.stats.batches += 1;
        updated.stats.last_updated = self.touch_now() as i64;
        if let Some(seq_no) = highest {
            updated.checkpoint = Some(updated.checkpoint.map_or(seq_no, |old| old.max(seq_no)));
        }
        if let Some(reason) = failure {
            updated.status = TransformStatus::Failed(reason);
            return Ok(Some(updated));
        }
        if !definition.continuous && (hits.len() as u32) < definition.batch_size {
            updated.status = TransformStatus::Finished;
        }
        Ok(Some(updated))
    }
}
