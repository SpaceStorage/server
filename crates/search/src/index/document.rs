//! Document CRUD and the document → segment builder (`T054`).
//!
//! Every write is a durable `SearchTxn` append first; the in-memory table and
//! the visibility refresh happen only after the WAL ack
//! (`contracts/persistence-v1.md` §3.4). `_version`, `_seq_no` and
//! `_primary_term` are real segment columns, so a search hit reports them from
//! the segment rather than from a request counter.
//!
//! One write is split into three steps so a `_bulk` can pay one durability
//! syscall for a whole request: [`IndexEngine::prepare_write`] (ingest + target
//! resolution, no lock), `stage_index`/`stage_delete`/`stage_update` (the
//! version/`_seq_no` decision plus `append_pending` into the shard WAL, caller
//! holds `write_lock`) and [`IndexEngine::commit_staged`] (one group-commit
//! flush per shard, then the table mutation for exactly the records that flush
//! carried). A single-document write runs the same three steps with one item.
//!
//! The segment builder is the single place that turns a `_source` object into
//! postings, doc values, norms and stored bytes for the mapped fields, plus the
//! reserved `_id`/`_version`/`_seq_no`/`_primary_term` columns.

use std::collections::{BTreeMap, BTreeSet};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Map, Value};
use uuid::Uuid;

use crate::analysis::AnalyzerRegistry;
use crate::error::SearchError;
use crate::mapping::{FieldTypeId, IndexMapping};
use crate::seg::{
    DvNum, DvOrd, DvSorted, FieldInput, LiveDocs, Norms, Posting, SegmentConfig, SegmentReader,
    SegmentWriter, StoredFields, TermPostings, TypeId, VectorColumn,
};
use crate::store::{PendingRecord, SearchTxn};

use super::metadata::save_row;
use super::{
    DocRecord, DocWriteResult, GetDocResult, IndexEngine, IndexHandle, OpType, VersionType,
    WriteParams,
};
use crate::script::{Script, ScriptContext};

impl IndexEngine {
    /// `GET /{index}/_doc/{id}`.
    pub fn get_document(
        &self,
        index: &str,
        id: &str,
        routing: Option<&str>,
    ) -> Result<GetDocResult, SearchError> {
        let handle = self.index(index)?;
        Self::ensure_open(&handle)?;
        let record = handle.docs.read().get(id).cloned();
        Ok(match record {
            Some(record) => GetDocResult {
                index: index.to_string(),
                id: id.to_string(),
                found: true,
                source: serde_json::from_slice(&record.source).ok(),
                version: record.version,
                seq_no: record.seq_no,
                primary_term: record.primary_term,
                routing: routing.map(str::to_string),
            },
            None => GetDocResult {
                index: index.to_string(),
                id: id.to_string(),
                found: false,
                source: None,
                version: 0,
                seq_no: 0,
                primary_term: 0,
                routing: routing.map(str::to_string),
            },
        })
    }

    /// Refuse a document mutation while `cluster.blocks.read_only` is set
    /// (`FR-OS-1315`). The block is a real dynamic setting, so it takes effect
    /// on the next write without a restart.
    pub(crate) fn ensure_cluster_writable(&self) -> Result<(), SearchError> {
        if self.read_only_block() {
            return Err(SearchError::IllegalArgument {
                reason: "cluster.blocks.read_only is set, so write operations are refused".into(),
            });
        }
        Ok(())
    }

    /// `PUT/POST /{index}/_doc/{id}` with a `Value` source.
    pub async fn index_document(
        &self,
        index: &str,
        id: Option<&str>,
        source: &Value,
        params: &WriteParams,
    ) -> Result<DocWriteResult, SearchError> {
        let raw = serde_json::to_vec(source).map_err(|error| SearchError::IllegalArgument {
            reason: format!("document body does not serialize: {error}"),
        })?;
        self.index_document_raw(index, id, source, &raw, params).await
    }

    /// Index a document, storing `raw` as `_source` verbatim.
    pub async fn index_document_raw(
        &self,
        index: &str,
        id: Option<&str>,
        source: &Value,
        raw: &[u8],
        params: &WriteParams,
    ) -> Result<DocWriteResult, SearchError> {
        let prepared = self.prepare_write(index, id, source, raw, params).await?;
        self.write_prepared(prepared, params).await
    }

    /// The half of a write that runs before any index lock is taken: refuse a
    /// read-only cluster, refine the source through ingest and resolve a
    /// `date_index_name` target (`FR-OS-1106`, `FR-OS-314`), then validate the
    /// body and the id.
    pub(crate) async fn prepare_write(
        &self,
        index: &str,
        id: Option<&str>,
        source: &Value,
        raw: &[u8],
        params: &WriteParams,
    ) -> Result<PreparedWrite, SearchError> {
        self.ensure_cluster_writable()?;
        // Ingest runs before the target index is resolved, because a
        // `date_index_name` processor may rewrite it (`FR-OS-1106`,
        // `FR-OS-314`). Everything below stores the transformed source.
        let outcome = self
            .run_ingest(index, source, params.pipeline.as_deref())
            .await?;
        let ingested = outcome.source.clone();
        let raw = if outcome.applied.is_empty() {
            raw.to_vec()
        } else {
            serde_json::to_vec(&ingested).map_err(|error| SearchError::IllegalArgument {
                reason: format!("the ingested document does not serialize: {error}"),
            })?
        };
        let index = match outcome.index_override.as_deref() {
            Some(target) if target != index => {
                if !self.indices.read().contains_key(target) {
                    match self.create_index(target, &Value::Null).await {
                        Ok(_) => {}
                        Err(SearchError::IndexAlreadyExists { .. }) => {}
                        Err(error) => return Err(error),
                    }
                }
                target.to_string()
            }
            _ => index.to_string(),
        };
        let source = ingested;
        if outcome.dropped {
            let id = id
                .map(str::to_string)
                .unwrap_or_else(|| Uuid::new_v4().simple().to_string());
            return Ok(PreparedWrite {
                index,
                id,
                source,
                raw,
                dropped: true,
            });
        }
        if !source.is_object() {
            return Err(SearchError::MappingParseError {
                pointer: "/_source".into(),
                detail: "a document must be a JSON object".into(),
            });
        }
        let id = match id {
            Some(id) if !id.is_empty() && id.len() <= 512 => id.to_string(),
            Some(id) => {
                return Err(SearchError::IllegalArgument {
                    reason: format!("document id [{id}] is empty or longer than 512 bytes"),
                })
            }
            None => Uuid::new_v4().simple().to_string(),
        };
        Ok(PreparedWrite {
            index,
            id,
            source,
            raw,
            dropped: false,
        })
    }

    /// Durably write one prepared document: one WAL record, one flush, one ack.
    pub(crate) async fn write_prepared(
        &self,
        prepared: PreparedWrite,
        params: &WriteParams,
    ) -> Result<DocWriteResult, SearchError> {
        if prepared.dropped {
            return Ok(DocWriteResult {
                index: prepared.index,
                id: prepared.id,
                version: 0,
                seq_no: 0,
                primary_term: 0,
                result: "noop",
            });
        }
        let started = std::time::Instant::now();
        let handle = self.index(&prepared.index)?;
        Self::ensure_open(&handle)?;
        Self::ensure_writable(&handle)?;
        Self::validate_wait_for_active_shards(params)?;
        let result = {
            let _guard = handle.write_lock.lock().await;
            let mut overlay = StageOverlay::new();
            let staged = self
                .stage_index(
                    &handle,
                    &prepared.index,
                    &prepared.id,
                    &prepared.source,
                    &prepared.raw,
                    params,
                    &mut overlay,
                )
                .await?;
            let mut outcomes = Self::commit_staged(&handle, vec![staged]).await;
            outcomes
                .pop()
                .expect("one staged write produces one outcome")
        };
        if params.refresh.requests_refresh() {
            super::refresh::refresh(self, &handle).await?;
        }
        let shard_id = handle.shard_for(&prepared.id, params.routing.as_deref());
        self.record_slow_index(&handle, &prepared.id, &prepared.source, shard_id, started.elapsed());
        result
    }

    /// Stage one `index`/`create` action: validate, assign `_seq_no` and enqueue
    /// the shard transaction **without** flushing or publishing it.
    ///
    /// The caller holds `handle.write_lock` and passes the request's
    /// [`StageOverlay`], so a later `_bulk` item on the same `_id` sees this one
    /// before anything is durable.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn stage_index(
        &self,
        handle: &std::sync::Arc<IndexHandle>,
        index: &str,
        id: &str,
        source: &Value,
        raw: &[u8],
        params: &WriteParams,
        overlay: &mut StageOverlay,
    ) -> Result<StagedWrite, SearchError> {
        // Dynamic mapping may grow the mapping; it is persisted before the
        // document transaction, so replay sees the same shape.
        self.apply_dynamic_mapping(handle, source)?;

        let metadata = handle.metadata();
        // A document written to a TSDS index must carry `@timestamp` and lie
        // inside the declared bounds (`FR-OS-907`).
        if let Some(descriptor) = crate::timeseries::tsds::TsdsDescriptor::from_metadata(&metadata)? {
            descriptor.validate_document(source)?;
        }
        let existing = staged_existing(handle, overlay, id);
        if params.op_type == OpType::Create && existing.is_some() {
            return Err(SearchError::VersionConflict {
                index: index.to_string(),
                id: id.to_string(),
                expected: 0,
                actual: existing.map(|record| record.version).unwrap_or(0),
            });
        }
        let version = check_version(index, id, existing.as_ref(), params)?;
        let shard_id = existing
            .as_ref()
            .map(|record| record.shard)
            .unwrap_or_else(|| handle.shard_for(id, params.routing.as_deref()));
        let seq_no = handle.next_seq_no();
        let primary_term = handle.next_primary_term();
        let mut txn = SearchTxn::index(id, seq_no, primary_term, raw.to_vec())
            .with_version(version)
            .with_mapping_gen(metadata.mapping_generation);
        if let Some(routing) = params.routing.as_deref() {
            txn = txn.with_routing(routing);
        }
        let record = handle
            .shard_store(shard_id)
            .expect("the routed shard is in the table")
            .append_pending(&txn, stamp())
            .await
            .map_err(super::store_error)?;

        let created = existing.is_none();
        let doc = DocRecord {
            source: raw.to_vec(),
            version,
            seq_no,
            primary_term,
            shard: shard_id,
        };
        overlay.insert(id.to_string(), Some(doc.clone()));
        Ok(StagedWrite {
            result: DocWriteResult {
                index: index.to_string(),
                id: id.to_string(),
                version,
                seq_no,
                primary_term,
                result: if created { "created" } else { "updated" },
            },
            shard: shard_id,
            record: Some(record),
            apply: Some((id.to_string(), Some(doc))),
        })
    }

    /// Stage one `delete` action. Like [`IndexEngine::stage_index`] it enqueues
    /// only; the tombstone is published after the flush.
    pub(crate) async fn stage_delete(
        &self,
        handle: &std::sync::Arc<IndexHandle>,
        index: &str,
        id: &str,
        params: &WriteParams,
        overlay: &mut StageOverlay,
    ) -> Result<StagedWrite, SearchError> {
        let existing = staged_existing(handle, overlay, id);
        let version = check_version(index, id, existing.as_ref(), params)?;
        let shard_id = existing
            .as_ref()
            .map(|record| record.shard)
            .unwrap_or_else(|| handle.shard_for(id, params.routing.as_deref()));
        let seq_no = handle.next_seq_no();
        let primary_term = handle.next_primary_term();
        let txn = SearchTxn::delete(id, seq_no, primary_term).with_version(version);
        let record = handle
            .shard_store(shard_id)
            .expect("the routed shard is in the table")
            .append_pending(&txn, stamp())
            .await
            .map_err(super::store_error)?;
        let found = existing.is_some();
        overlay.insert(id.to_string(), None);
        Ok(StagedWrite {
            result: DocWriteResult {
                index: index.to_string(),
                id: id.to_string(),
                version,
                seq_no,
                primary_term,
                result: if found { "deleted" } else { "not_found" },
            },
            shard: shard_id,
            record: Some(record),
            apply: Some((id.to_string(), None)),
        })
    }

    /// Stage one `update` action: merge `doc` into the current `_source`, then
    /// index the merged document.
    ///
    /// A pipeline that rewrites the target index is reported as
    /// [`Staged::Rerouted`]: the merged document belongs to another index, so it
    /// takes the ordinary single-document path instead of this batch.
    pub(crate) async fn stage_update(
        &self,
        handle: &std::sync::Arc<IndexHandle>,
        index: &str,
        id: &str,
        body: &Value,
        params: &WriteParams,
        overlay: &mut StageOverlay,
    ) -> Result<Staged, SearchError> {
        let merge = merge_update(handle, overlay, id, body)?;
        if merge.unchanged {
            let record = merge.existing.expect("an unchanged merge needs an existing document");
            return Ok(Staged::Write(StagedWrite {
                result: DocWriteResult {
                    index: index.to_string(),
                    id: id.to_string(),
                    version: record.version,
                    seq_no: record.seq_no,
                    primary_term: record.primary_term,
                    result: "noop",
                },
                shard: record.shard,
                record: None,
                apply: None,
            }));
        }
        let raw = serde_json::to_vec(&merge.merged).map_err(|error| SearchError::IllegalArgument {
            reason: format!("the updated document does not serialize: {error}"),
        })?;
        let prepared = self
            .prepare_write(index, Some(id), &merge.merged, &raw, params)
            .await?;
        if prepared.index != index {
            return Ok(Staged::Rerouted(prepared));
        }
        self.stage_index(
            handle,
            &prepared.index,
            &prepared.id,
            &prepared.source,
            &prepared.raw,
            params,
            overlay,
        )
        .await
        .map(Staged::Write)
    }

    /// Flush every shard the staged batch touched **once**, then acknowledge and
    /// publish each item whose record that flush carried.
    ///
    /// One outcome per staged write, in the order given. A failed flush fails
    /// every item it carried, so no item is ever answered `Ok` before its record
    /// is durable.
    pub(crate) async fn commit_staged(
        handle: &std::sync::Arc<IndexHandle>,
        staged: Vec<StagedWrite>,
    ) -> Vec<Result<DocWriteResult, SearchError>> {
        let mut shards: Vec<u32> = staged
            .iter()
            .filter(|write| write.record.is_some())
            .map(|write| write.shard)
            .collect();
        shards.sort_unstable();
        shards.dedup();
        let mut flush_error: Option<SearchError> = None;
        for shard in shards {
            // One flush per shard for the whole batch. A failed flush publishes
            // `Err` on every record it carried, and the per-record handles below
            // report that per item, so nothing is acknowledged early.
            let store = handle
                .shard_store(shard)
                .expect("the staged shard is in the table");
            if let Err(error) = store.flush_pending().await {
                flush_error.get_or_insert(super::store_error(error));
            }
        }
        let mut outcomes = Vec::with_capacity(staged.len());
        for StagedWrite {
            result,
            record,
            apply,
            ..
        } in staged
        {
            match record {
                None => outcomes.push(Ok(result)),
                Some(record) => match record.await_durable().await {
                    Ok(()) => {
                        if let Some((id, doc)) = apply {
                            let mut docs = handle.docs.write();
                            match doc {
                                Some(doc) => {
                                    docs.insert(id, doc);
                                }
                                None => {
                                    docs.remove(&id);
                                }
                            }
                        }
                        outcomes.push(Ok(result));
                    }
                    Err(error) => outcomes.push(Err(super::store_error(
                        crate::store::StoreError::from(error),
                    ))),
                },
            }
        }
        if let Some(error) = flush_error {
            // The batch reached the segment file, so the records above are
            // durable even if the follow-up (segment rollover) reported a
            // problem; surface it without turning an acked write into a failure.
            tracing::warn!(%error, "group-commit flush reported an error after the batch was written");
        }
        outcomes
    }

    /// `DELETE /{index}/_doc/{id}`.
    pub async fn delete_document(
        &self,
        index: &str,
        id: &str,
        params: &WriteParams,
    ) -> Result<DocWriteResult, SearchError> {
        self.ensure_cluster_writable()?;
        let handle = self.index(index)?;
        Self::ensure_open(&handle)?;
        Self::ensure_writable(&handle)?;
        Self::validate_wait_for_active_shards(params)?;

        let result = {
            let _guard = handle.write_lock.lock().await;
            let mut overlay = StageOverlay::new();
            let staged = self
                .stage_delete(&handle, index, id, params, &mut overlay)
                .await?;
            let mut outcomes = Self::commit_staged(&handle, vec![staged]).await;
            outcomes
                .pop()
                .expect("one staged write produces one outcome")
        };

        if params.refresh.requests_refresh() {
            super::refresh::refresh(self, &handle).await?;
        }
        result
    }

    /// `POST /{index}/_update/{id}` with `doc`, `upsert`, `doc_as_upsert`,
    /// `script`, `scripted_upsert`, `detect_noop` and `retry_on_conflict`
    /// (`T243`; `FR-OS-305`).
    ///
    /// The merge reads the document before the write lock, so the staged write
    /// carries the observed `_seq_no`/`_primary_term`: a concurrent write in
    /// between is a real version conflict that `retry_on_conflict` re-reads and
    /// replays instead of silently overwriting.
    pub async fn update_document(
        &self,
        index: &str,
        id: &str,
        body: &Value,
        params: &WriteParams,
    ) -> Result<DocWriteResult, SearchError> {
        self.ensure_cluster_writable()?;
        let handle = self.index(index)?;
        Self::ensure_open(&handle)?;
        Self::ensure_writable(&handle)?;
        Self::validate_wait_for_active_shards(params)?;

        let attempts = params.retry_on_conflict.saturating_add(1);
        let mut last_conflict: Option<SearchError> = None;
        for _ in 0..attempts {
            let merge = merge_update(&handle, &StageOverlay::new(), id, body)?;
            if merge.unchanged {
                let record = merge
                    .existing
                    .expect("an unchanged merge needs an existing document");
                return Ok(DocWriteResult {
                    index: index.to_string(),
                    id: id.to_string(),
                    version: record.version,
                    seq_no: record.seq_no,
                    primary_term: record.primary_term,
                    result: "noop",
                });
            }
            let raw =
                serde_json::to_vec(&merge.merged).map_err(|error| SearchError::IllegalArgument {
                    reason: format!("the updated document does not serialize: {error}"),
                })?;
            let mut attempt = params.clone();
            if attempt.if_seq_no.is_none() && attempt.if_primary_term.is_none() {
                if let Some(record) = &merge.existing {
                    attempt.if_seq_no = Some(record.seq_no);
                    attempt.if_primary_term = Some(record.primary_term);
                }
            }
            let prepared = self
                .prepare_write(index, Some(id), &merge.merged, &raw, &attempt)
                .await?;
            match self.write_prepared(prepared, &attempt).await {
                Ok(result) => return Ok(result),
                Err(error @ SearchError::VersionConflict { .. }) => {
                    last_conflict = Some(error);
                }
                Err(error) => return Err(error),
            }
        }
        Err(last_conflict.expect("at least one update attempt ran"))
    }

    /// Refuse a `wait_for_active_shards` value this single-shard build cannot
    /// satisfy, naming the requested value.
    pub(crate) fn validate_wait_for_active_shards(
        params: &WriteParams,
    ) -> Result<(), SearchError> {
        let Some(value) = params.wait_for_active_shards.as_deref() else {
            return Ok(());
        };
        match value {
            "" | "0" | "1" | "all" => Ok(()),
            other => Err(SearchError::IllegalArgument {
                reason: format!(
                    "[wait_for_active_shards] is [{other}] but index has 1 active shard"
                ),
            }),
        }
    }

    fn apply_dynamic_mapping(
        &self,
        handle: &std::sync::Arc<IndexHandle>,
        source: &Value,
    ) -> Result<(), SearchError> {
        let mut metadata = handle.metadata();
        let mut mapping = metadata.mapping.clone();
        if crate::mapping::dynamic::apply(&mut mapping, source)? {
            mapping.validate()?;
            metadata.mapping = mapping;
            metadata.generation = metadata.generation.saturating_add(1);
            metadata.mapping_generation = metadata.generation;
            save_row(self, metadata.uuid, &metadata)?;
            *handle.metadata.write() = metadata;
        }
        Ok(())
    }
}

/// A write whose source has been refined by ingest and whose target index has
/// been resolved (`FR-OS-1106`, `FR-OS-314`).
pub(crate) struct PreparedWrite {
    pub(crate) index: String,
    pub(crate) id: String,
    pub(crate) source: Value,
    pub(crate) raw: Vec<u8>,
    pub(crate) dropped: bool,
}

/// One document write that has been validated, given its `_seq_no` and enqueued
/// into its shard's WAL, but is not known durable yet.
///
/// A `_bulk` stages every writable item of a request before
/// [`IndexEngine::commit_staged`] flushes, so the whole request pays one
/// durability syscall per shard instead of one per document. Nothing reaches the
/// in-memory table until the flush carried the record.
pub(crate) struct StagedWrite {
    /// The item's answer, returned only once the record is durable.
    pub(crate) result: DocWriteResult,
    /// The shard whose WAL carries this record.
    shard: u32,
    /// The WAL handle; `None` when the item writes nothing (`noop`).
    record: Option<PendingRecord>,
    /// The table mutation to publish after the ack: `Some((id, doc))` upserts,
    /// `Some((id, None))` removes.
    apply: Option<(String, Option<DocRecord>)>,
}

/// The outcome of staging one `_update` item.
pub(crate) enum Staged {
    /// The record sits in this index's shard WAL, awaiting the batch flush.
    Write(StagedWrite),
    /// An ingest processor rerouted the merged document to another index, so the
    /// item takes the ordinary single-document path after the batch.
    Rerouted(PreparedWrite),
}

/// Request-scoped view of the documents a `_bulk` has already staged: a later
/// item on the same `_id` must see the earlier one even though nothing is
/// published before the flush. `None` means the earlier item deleted it.
pub(crate) type StageOverlay = BTreeMap<String, Option<DocRecord>>;

/// The document one staged item sees: the request overlay first, then the table.
fn staged_existing(
    handle: &IndexHandle,
    overlay: &StageOverlay,
    id: &str,
) -> Option<DocRecord> {
    match overlay.get(id) {
        Some(staged) => staged.clone(),
        None => handle.docs.read().get(id).cloned(),
    }
}

/// The result of merging one `_update` body into the current `_source`.
struct UpdateMerge {
    merged: Value,
    /// `detect_noop` says the merge changes nothing, so no write is staged.
    unchanged: bool,
    existing: Option<DocRecord>,
}

/// The `_update` body keys this build understands (`T243`; `FR-OS-305`).
const UPDATE_KEYS: &[&str] = &[
    "doc",
    "upsert",
    "doc_as_upsert",
    "script",
    "scripted_upsert",
    "detect_noop",
];

fn update_flag(object: &Map<String, Value>, key: &str, default: bool) -> bool {
    match object.get(key) {
        Some(Value::Bool(value)) => *value,
        Some(Value::String(text)) => text != "false",
        Some(Value::Null) | None => default,
        Some(_) => default,
    }
}

/// Deep-merge one `doc`/script patch into a stored `_source`: a nested object
/// merges recursively, a `null` removes the key and anything else replaces it.
pub(crate) fn deep_merge(target: &mut Map<String, Value>, patch: &Map<String, Value>) {
    for (key, value) in patch {
        if value.is_null() {
            target.remove(key);
            continue;
        }
        match (target.get_mut(key), value) {
            (Some(Value::Object(existing)), Value::Object(inner)) => deep_merge(existing, inner),
            _ => {
                target.insert(key.clone(), value.clone());
            }
        }
    }
}

/// Merge an `_update` body (`doc`, `upsert`, `doc_as_upsert`, `script`,
/// `scripted_upsert`, `detect_noop`) into the document the request sees.
///
/// The bounded update script runs in the documented `update` context and its
/// result is a patch merged into `_source` (exactly like the ingest `script`
/// processor); `null` means "no change" and any other non-object result is
/// refused by name. That is the documented seam of the bounded language, not a
/// silent truncation.
fn merge_update(
    handle: &IndexHandle,
    overlay: &StageOverlay,
    id: &str,
    body: &Value,
) -> Result<UpdateMerge, SearchError> {
    let object = body.as_object().ok_or_else(|| SearchError::IllegalArgument {
        reason: "update body must be an object".into(),
    })?;
    for key in object.keys() {
        if !UPDATE_KEYS.contains(&key.as_str()) {
            return Err(SearchError::UnsupportedOperation {
                clause: format!("update_{key}"),
                detail: format!("_update does not support [{key}] in this build"),
            });
        }
    }
    let partial = object.get("doc").and_then(Value::as_object);
    let script_body = object.get("script");
    if partial.is_none() && script_body.is_none() {
        return Err(SearchError::IllegalArgument {
            reason: "update body has neither a [doc] object nor a [script]".into(),
        });
    }
    let script = match script_body {
        Some(body) => Some(Script::from_json(body, "/script", ScriptContext::Update)?),
        None => None,
    };
    let script_params = script_body
        .and_then(|body| body.get("params"))
        .cloned()
        .unwrap_or_else(|| Value::Object(Map::new()));
    let doc_as_upsert = update_flag(object, "doc_as_upsert", false);
    let scripted_upsert = update_flag(object, "scripted_upsert", false);
    let detect_noop = update_flag(object, "detect_noop", true);
    let upsert = object.get("upsert").cloned().or_else(|| {
        if doc_as_upsert {
            object.get("doc").cloned()
        } else {
            None
        }
    });

    let existing = staged_existing(handle, overlay, id);
    let mut upserted = false;
    let mut merged = match &existing {
        Some(record) => serde_json::from_slice::<Value>(&record.source).unwrap_or_else(|_| {
            Value::Object(Map::new())
        }),
        None => {
            if !scripted_upsert {
                return match upsert {
                    Some(value) => Ok(UpdateMerge {
                        merged: value,
                        unchanged: false,
                        existing: None,
                    }),
                    None => Err(SearchError::DocumentNotFound { id: id.to_string() }),
                };
            }
            upserted = true;
            upsert.unwrap_or_else(|| Value::Object(Map::new()))
        }
    };

    // The plain `doc` patch is not applied to an upserted document, exactly as
    // the documented update semantics require.
    if !upserted {
        if let Some(partial) = partial {
            let target = merged
                .as_object_mut()
                .ok_or_else(|| SearchError::CorruptSegment {
                    section: "document".into(),
                    detail: format!("stored _source of [{id}] is not an object"),
                })?;
            deep_merge(target, partial);
        }
    }

    if let Some(script) = script {
        let current = merged.clone();
        let ctx = serde_json::json!({ "_source": current });
        let doc_view = crate::script::doc_view(&current);
        let scope = crate::script::ScriptScope {
            ctx: Some(&ctx),
            params: Some(&script_params),
            doc: Some(&doc_view),
            ..crate::script::ScriptScope::default()
        };
        match script.run(&scope)? {
            Value::Null => {}
            Value::Object(patch) => {
                let target =
                    merged
                        .as_object_mut()
                        .ok_or_else(|| SearchError::CorruptSegment {
                            section: "document".into(),
                            detail: format!("stored _source of [{id}] is not an object"),
                        })?;
                deep_merge(target, &patch);
            }
            other => {
                return Err(SearchError::IllegalArgument {
                    reason: format!(
                        "an update script must return an object patch or null, got {}",
                        type_name(&other)
                    ),
                })
            }
        }
    }

    let unchanged = detect_noop
        && existing.is_some()
        && existing
            .as_ref()
            .and_then(|record| serde_json::from_slice::<Value>(&record.source).ok())
            .map(|current| current == merged)
            .unwrap_or(false);
    Ok(UpdateMerge {
        merged,
        unchanged,
        existing,
    })
}

fn type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

/// Delete one document assuming the caller already holds `handle.write_lock`
/// (shared by `DELETE /{index}/_doc/{id}` and `_delete_by_query`; the translog
/// append path is the same single `SearchTxn`).
pub(crate) async fn delete_locked(
    handle: &std::sync::Arc<IndexHandle>,
    index: &str,
    id: &str,
) -> Result<DocWriteResult, SearchError> {
    let existing = handle.docs.read().get(id).cloned();
    let version = existing
        .as_ref()
        .map(|record| record.version.saturating_add(1))
        .unwrap_or(1);
    let shard_id = existing
        .as_ref()
        .map(|record| record.shard)
        .unwrap_or_else(|| handle.shard_for(id, None));
    let seq_no = handle.next_seq_no();
    let primary_term = handle.next_primary_term();
    let txn = SearchTxn::delete(id, seq_no, primary_term).with_version(version);
    handle
        .shard_store(shard_id)
        .expect("the routed shard is in the table")
        .append(&txn, stamp())
        .await
        .map_err(super::store_error)?;
    handle.docs.write().remove(id);
    Ok(DocWriteResult {
        index: index.to_string(),
        id: id.to_string(),
        version,
        seq_no,
        primary_term,
        result: if existing.is_some() { "deleted" } else { "not_found" },
    })
}

/// Rewrite one document's existing `_source` assuming the caller already holds
/// `handle.write_lock`. `_update_by_query` with no `script` re-indexes the same
/// body, so version/`seq_no` advance exactly as a single-document write.
/// `_update_by_query`'s rewrite with the `_source` filter applied to the
/// document body that is re-indexed (`T085`).
pub(crate) async fn rewrite_locked_with(
    handle: &std::sync::Arc<IndexHandle>,
    index: &str,
    id: &str,
    filter: Option<&crate::query::SourceFilter>,
) -> Result<DocWriteResult, SearchError> {
    let existing = handle
        .docs
        .read()
        .get(id)
        .cloned()
        .ok_or_else(|| SearchError::DocumentNotFound { id: id.to_string() })?;
    let source = match filter {
        None => existing.source.clone(),
        Some(filter) => {
            let value: Value = serde_json::from_slice(&existing.source).map_err(|error| {
                SearchError::CorruptSegment {
                    section: "document".into(),
                    detail: format!("stored _source is not JSON: {error}"),
                }
            })?;
            serde_json::to_vec(&crate::query::source::filter_source(&value, filter)).map_err(
                |error| SearchError::CorruptSegment {
                    section: "document".into(),
                    detail: format!("filtered _source does not serialize: {error}"),
                },
            )?
        }
    };
    let version = existing.version.saturating_add(1);
    let seq_no = handle.next_seq_no();
    let primary_term = handle.next_primary_term();
    let mapping_generation = handle.metadata().mapping_generation;
    let txn = SearchTxn::index(id, seq_no, primary_term, source.clone())
        .with_version(version)
        .with_mapping_gen(mapping_generation);
    handle
        .shard_store(existing.shard)
        .expect("the document's shard is in the table")
        .append(&txn, stamp())
        .await
        .map_err(super::store_error)?;
    handle.docs.write().insert(
        id.to_string(),
        DocRecord {
            source,
            version,
            seq_no,
            primary_term,
            shard: existing.shard,
        },
    );
    Ok(DocWriteResult {
        index: index.to_string(),
        id: id.to_string(),
        version,
        seq_no,
        primary_term,
        result: "updated",
    })
}

fn check_version(
    index: &str,
    id: &str,
    existing: Option<&DocRecord>,
    params: &WriteParams,
) -> Result<u64, SearchError> {    match (params.if_seq_no, params.if_primary_term) {
        (Some(if_seq_no), Some(if_primary_term)) => match existing {
            Some(record)
                if record.seq_no == if_seq_no && record.primary_term == if_primary_term => {}
            Some(record) => {
                return Err(SearchError::VersionConflict {
                    index: index.to_string(),
                    id: id.to_string(),
                    expected: if_seq_no,
                    actual: record.seq_no,
                })
            }
            None => {
                return Err(SearchError::VersionConflict {
                    index: index.to_string(),
                    id: id.to_string(),
                    expected: if_seq_no,
                    actual: 0,
                })
            }
        },
        (Some(_), None) | (None, Some(_)) => {
            return Err(SearchError::IllegalArgument {
                reason: "[if_seq_no] and [if_primary_term] must be supplied together".into(),
            })
        }
        (None, None) => {}
    }

    let current = existing.map(|record| record.version);
    let version_type = params.version_type.unwrap_or(VersionType::Internal);
    match version_type {
        VersionType::Internal => {
            if params.version.is_some() {
                return Err(SearchError::IllegalArgument {
                    reason: "[version] is only valid with version_type [external] or \
                             [external_gte]"
                        .into(),
                });
            }
            Ok(current.unwrap_or(0).saturating_add(1))
        }
        VersionType::External | VersionType::ExternalGte => {
            let requested = params.version.ok_or_else(|| SearchError::IllegalArgument {
                reason: "[version] is required when version_type is external|external_gte".into(),
            })?;
            match current {
                None => Ok(requested),
                Some(actual) => {
                    let conflict = match version_type {
                        VersionType::External => requested <= actual,
                        VersionType::ExternalGte => requested < actual,
                        VersionType::Internal => false,
                    };
                    if conflict {
                        Err(SearchError::VersionConflict {
                            index: index.to_string(),
                            id: id.to_string(),
                            expected: requested,
                            actual,
                        })
                    } else {
                        Ok(requested)
                    }
                }
            }
        }
    }
}

pub(crate) fn stamp() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos() as u64)
        .unwrap_or(0)
}

/// Read the three reserved numeric columns of one document.
pub(crate) fn read_doc_meta(
    reader: &SegmentReader,
    doc: u32,
) -> Result<(u64, u64, u64), SearchError> {
    let version = crate::query::collect::doc_u64(reader, crate::query::VERSION_FIELD, doc)?
        .unwrap_or(1);
    let seq_no = crate::query::collect::doc_u64(reader, crate::query::SEQ_NO_FIELD, doc)?
        .unwrap_or(0);
    let primary_term =
        crate::query::collect::doc_u64(reader, crate::query::PRIMARY_TERM_FIELD, doc)?
            .unwrap_or(1);
    Ok((version, seq_no, primary_term))
}

// ---------------------------------------------------------------------------
// The document → segment builder
// ---------------------------------------------------------------------------

/// Build one segment image holding every live document of the table.
pub(crate) fn build_segment(
    index_uuid: Uuid,
    segment_id: Uuid,
    mapping: &IndexMapping,
    registry: &AnalyzerRegistry,
    docs: &BTreeMap<String, DocRecord>,
) -> Result<Vec<u8>, SearchError> {
    let max_doc = u32::try_from(docs.len()).map_err(|_| SearchError::IllegalArgument {
        reason: "the shard holds more documents than one segment can address".into(),
    })?;
    if max_doc == 0 {
        return Err(SearchError::CorruptSegment {
            section: "index".into(),
            detail: "a segment is never built for an empty table".into(),
        });
    }
    let entries: Vec<(&String, &DocRecord)> = docs.iter().collect();
    let sources: Vec<Value> = entries
        .iter()
        .map(|(_, record)| {
            serde_json::from_slice(&record.source).map_err(|error| SearchError::CorruptSegment {
                section: "document".into(),
                detail: format!("stored _source does not parse: {error}"),
            })
        })
        .collect::<Result<_, _>>()?;

    let mut fields: Vec<FieldInput> = Vec::new();

    // Reserved columns.
    let ids: Vec<Vec<u8>> = entries
        .iter()
        .map(|(id, _)| id.as_bytes().to_vec())
        .collect();
    fields.push(keyword_field("_id", &ids)?);
    push_numeric_internal(
        &mut fields,
        "_version",
        entries
            .iter()
            .map(|(_, record)| record.version as i64)
            .collect(),
    );
    push_numeric_internal(
        &mut fields,
        "_seq_no",
        entries
            .iter()
            .map(|(_, record)| record.seq_no as i64)
            .collect(),
    );
    push_numeric_internal(
        &mut fields,
        "_primary_term",
        entries
            .iter()
            .map(|(_, record)| record.primary_term as i64)
            .collect(),
    );

    let mut emitted: BTreeSet<String> = BTreeSet::new();
    let indexed_sources = sources_with_copy_to(mapping, &sources);
    for path in mapping.leaf_paths() {
        let Some((effective, mapper)) = mapping.effective_field(&path) else {
            continue;
        };
        if !emitted.insert(effective.clone()) {
            continue;
        }
        if field_value_count(&indexed_sources, &effective) == 0 {
            continue;
        }
        match mapper.field_type {
            FieldTypeId::Text => {
                if !mapper.index {
                    continue;
                }
                let field = text_field(
                    &effective,
                    &indexed_sources,
                    registry,
                    mapper.analyzer.as_deref(),
                    mapper.position_increment_gap.unwrap_or(0),
                )?;
                if let Some(field) = field {
                    fields.push(field);
                }
            }
            FieldTypeId::Keyword
            | FieldTypeId::ConstantKeyword
            | FieldTypeId::Wildcard
            | FieldTypeId::Ip => {
                let type_id = if mapper.field_type == FieldTypeId::Ip {
                    TypeId::Ip
                } else {
                    TypeId::Keyword
                };
                let constant = if mapper.field_type == FieldTypeId::ConstantKeyword {
                    mapper.value.as_ref()
                } else {
                    None
                };
                let field =
                    keyword_mapped_field(&effective, type_id, &indexed_sources, mapper, constant)?;
                if let Some(field) = field {
                    fields.push(field);
                }
            }
            FieldTypeId::Long | FieldTypeId::Integer => {
                let column = numeric_column(&effective, &indexed_sources, mapper.field_type)?;
                if let Some(column) = column {
                    fields.push(FieldInput::new(&effective, TypeId::Long).with_dv_sorted(column));
                }
            }
            FieldTypeId::Double | FieldTypeId::Float => {
                let column = numeric_column(&effective, &indexed_sources, mapper.field_type)?;
                if let Some(column) = column {
                    fields.push(FieldInput::new(&effective, TypeId::Double).with_dv_sorted(column));
                }
            }
            FieldTypeId::Boolean => {
                let column = numeric_column(&effective, &indexed_sources, mapper.field_type)?;
                if let Some(column) = column {
                    fields.push(
                        FieldInput::new(&effective, TypeId::Boolean).with_dv_sorted(column),
                    );
                }
            }
            FieldTypeId::Date | FieldTypeId::DateNanos => {
                let column = numeric_column(&effective, &indexed_sources, mapper.field_type)?;
                if let Some(column) = column {
                    fields.push(FieldInput::new(&effective, TypeId::Date).with_dv_sorted(column));
                }
            }
            FieldTypeId::Binary => {
                // Stored in `_source` only: the datatype row declares it
                // neither indexed nor doc-valued.
            }
            FieldTypeId::KnnVector => {
                // The raw vector lives in its own `VECTOR` section; `_source`
                // keeps the client's bytes verbatim (`FR-OS-801`/`FR-OS-1707`).
                let Some(spec) = mapper.vector.as_ref() else {
                    continue;
                };
                if let Some(column) = vector_column(&effective, &indexed_sources, spec.dimension)? {
                    fields.push(FieldInput::new(&effective, TypeId::KnnVector).with_vectors(column));
                }
            }
            FieldTypeId::Object | FieldTypeId::Nested | FieldTypeId::Alias => {}
            later => {
                let availability = later.availability();
                let (increment, row) = match availability {
                    crate::mapping::Availability::Later { increment, row } => (increment, row),
                    crate::mapping::Availability::Ready => (0, "OS-D4-004"),
                };
                return Err(SearchError::IllegalArgument {
                    reason: format!(
                        "field [{effective}] declares datatype [{}], which this build does not \
                         index until Increment {increment} (capability matrix row {row})",
                        mapper.declared_name()
                    ),
                });
            }
        }
    }

    let stored = StoredFields::from_entries(
        entries
            .iter()
            .enumerate()
            .map(|(doc, (_, record))| (doc as u32, record.source.clone())),
    )
    .map_err(segment_error)?;

    let config = SegmentConfig::new(index_uuid, 0).with_segment(segment_id);
    let mut writer = SegmentWriter::new(config)
        .max_doc(max_doc)
        .doc_count(max_doc)
        .stored(stored)
        .live(LiveDocs::all_live(max_doc));
    for field in fields {
        writer = writer.field(field);
    }
    Ok(writer.assemble().map_err(segment_error)?.bytes)
}

/// Build the `VECTOR` column of one `knn_vector` field.
fn vector_column(
    name: &str,
    sources: &[Value],
    dimension: u32,
) -> Result<Option<VectorColumn>, SearchError> {
    let mut entries: Vec<(u32, Vec<f32>)> = Vec::new();
    for (doc, source) in sources.iter().enumerate() {
        let Some(values) = vector_at(source, name) else {
            continue;
        };
        if values.len() != dimension as usize {
            return Err(SearchError::IllegalArgument {
                reason: format!(
                    "field [{name}] declares dimension [{dimension}] but the document at \
                     position [{doc}] supplies [{}] components",
                    values.len()
                ),
            });
        }
        entries.push((doc as u32, values));
    }
    if entries.is_empty() {
        return Ok(None);
    }
    VectorColumn::from_entries(dimension, entries)
        .map(Some)
        .map_err(segment_error)
}

/// Read one vector without flattening it: the leaf must be an array of numbers
/// (arrays are *not* fanned out the way [`values_at`] does for scalars).
fn vector_at(value: &Value, path: &str) -> Option<Vec<f32>> {
    let mut current = value;
    for segment in path.split('.') {
        current = match current {
            Value::Object(map) => map.get(segment)?,
            Value::Array(items) => items.iter().find_map(|item| {
                item.as_object().and_then(|map| map.get(segment))
            })?,
            _ => return None,
        };
    }
    match current {
        Value::Null => None,
        Value::Array(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                out.push(item.as_f64()? as f32);
            }
            Some(out)
        }
        _ => None,
    }
}

fn push_numeric_internal(fields: &mut Vec<FieldInput>, name: &str, values: Vec<i64>) {
    let values: Vec<Option<i64>> = values.into_iter().map(Some).collect();
    fields.push(
        FieldInput::new(name, TypeId::Long).with_dv_num(DvNum::from_optional(8, &values)),
    );
}

fn text_field(
    name: &str,
    sources: &[Value],
    registry: &AnalyzerRegistry,
    analyzer: Option<&str>,
    position_increment_gap: u32,
) -> Result<Option<FieldInput>, SearchError> {
    let analyzer = analyzer.unwrap_or("standard");
    let mut by_term: BTreeMap<Vec<u8>, BTreeMap<u32, Posting>> = BTreeMap::new();
    let mut lengths = vec![0u32; sources.len()];
    let mut cursor = vec![0u32; sources.len()];
    let mut saw_value = false;

    for (doc, source) in sources.iter().enumerate() {
        let mut values = Vec::new();
        values_at(source, name, &mut values);
        for value in values {
            let Some(text) = value.as_str() else {
                continue;
            };
            saw_value = true;
            let tokens = registry.analyze(analyzer, text)?;
            // Token positions are absolute inside one value, so each further
            // value of a multi-valued field continues after the previous one.
            let base = cursor[doc];
            let mut end = base;
            for token in tokens {
                let at = base.saturating_add(token.position);
                end = end.max(at.saturating_add(1));
                let posting = by_term
                    .entry(token.term.into_bytes())
                    .or_default()
                    .entry(doc as u32)
                    .or_insert_with(|| Posting {
                        doc: doc as u32,
                        freq: 0,
                        positions: Vec::new(),
                        offsets: Vec::new(),
                    });
                posting.freq += 1;
                posting.positions.push(at);
                posting.offsets.push((token.start_offset, token.end_offset));
                lengths[doc] = lengths[doc].saturating_add(1);
            }
            cursor[doc] = end.saturating_add(position_increment_gap);
        }
    }
    if !saw_value || by_term.is_empty() {
        return Ok(None);
    }
    let terms: Vec<TermPostings> = by_term
        .into_iter()
        .map(|(term, docs)| TermPostings {
            term,
            postings: docs.into_values().collect(),
        })
        .collect();
    Ok(Some(
        FieldInput::new(name, TypeId::Text)
            .with_terms(terms)
            .with_norms(Norms::new(lengths)),
    ))
}

fn keyword_mapped_field(
    name: &str,
    type_id: TypeId,
    sources: &[Value],
    mapping: &crate::mapping::FieldMapper,
    constant: Option<&Value>,
) -> Result<Option<FieldInput>, SearchError> {
    let mut per_doc: Vec<BTreeSet<Vec<u8>>> = vec![BTreeSet::new(); sources.len()];
    for (doc, source) in sources.iter().enumerate() {
        let mut values = Vec::new();
        values_at(source, name, &mut values);
        if values.is_empty() {
            if let Some(constant) = constant {
                let Some(text) = scalar_text(constant) else {
                    return Err(SearchError::IllegalArgument {
                        reason: format!(
                            "field [{name}] is [constant_keyword] but its declared value is {constant}"
                        ),
                    });
                };
                per_doc[doc].insert(text.into_bytes());
            }
            continue;
        }
        for value in values {
            let Some(text) = scalar_text(value) else {
                return Err(SearchError::IllegalArgument {
                    reason: format!("field [{name}] is [{}] but the document value is {value}", mapping.field_type),
                });
            };
            if let Some(constant) = constant {
                let expected = scalar_text(constant).unwrap_or_default();
                if text != expected {
                    return Err(SearchError::IllegalArgument {
                        reason: format!(
                            "field [{name}] is [constant_keyword] with value [{expected}] but the \
                             document carries [{text}]"
                        ),
                    });
                }
            }
            if let Some(limit) = mapping.ignore_above {
                if text.chars().count() as u32 > limit {
                    continue;
                }
            }
            per_doc[doc].insert(text.into_bytes());
        }
    }
    if per_doc.iter().all(BTreeSet::is_empty) {
        return Ok(None);
    }
    let terms: Vec<Vec<u8>> = per_doc
        .iter()
        .flat_map(|values| values.iter().cloned())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let ordinals: BTreeMap<&[u8], u32> = terms
        .iter()
        .enumerate()
        .map(|(ordinal, term)| (term.as_slice(), ordinal as u32))
        .collect();
    let positions: Vec<Option<u32>> = per_doc
        .iter()
        .map(|values| {
            values
                .iter()
                .next()
                .and_then(|term| ordinals.get(term.as_slice()).copied())
        })
        .collect();

    let mut postings: Vec<TermPostings> = Vec::with_capacity(terms.len());
    for term in &terms {
        let docs: Vec<Posting> = per_doc
            .iter()
            .enumerate()
            .filter(|(_, values)| values.contains(term))
            .map(|(doc, _)| Posting {
                doc: doc as u32,
                freq: 1,
                positions: Vec::new(),
                offsets: Vec::new(),
            })
            .collect();
        postings.push(TermPostings {
            term: term.clone(),
            postings: docs,
        });
    }
    let column = DvOrd::from_positions(terms.len() as u32, &positions).map_err(segment_error)?;
    Ok(Some(
        FieldInput::new(name, type_id)
            .with_terms(postings)
            .with_dv_ord(column),
    ))
}

fn keyword_field(name: &str, values: &[Vec<u8>]) -> Result<FieldInput, SearchError> {
    let distinct: Vec<Vec<u8>> = values
        .iter()
        .cloned()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let map: BTreeMap<&[u8], u32> = distinct
        .iter()
        .enumerate()
        .map(|(ordinal, term)| (term.as_slice(), ordinal as u32))
        .collect();
    let positions: Vec<Option<u32>> = values
        .iter()
        .map(|value| map.get(value.as_slice()).copied())
        .collect();
    let postings: Vec<TermPostings> = distinct
        .iter()
        .map(|term| TermPostings {
            term: term.clone(),
            postings: values
                .iter()
                .enumerate()
                .filter(|(_, value)| *value == term)
                .map(|(doc, _)| Posting {
                    doc: doc as u32,
                    freq: 1,
                    positions: Vec::new(),
                    offsets: Vec::new(),
                })
                .collect(),
        })
        .collect();
    let column = DvOrd::from_positions(distinct.len() as u32, &positions).map_err(segment_error)?;
    Ok(FieldInput::new(name, TypeId::Keyword)
        .with_terms(postings)
        .with_dv_ord(column))
}

fn numeric_column(
    name: &str,
    sources: &[Value],
    ty: FieldTypeId,
) -> Result<Option<DvSorted>, SearchError> {
    let mut encoded: Vec<Option<u64>> = vec![None; sources.len()];
    let mut saw_value = false;
    for (doc, source) in sources.iter().enumerate() {
        let mut values = Vec::new();
        values_at(source, name, &mut values);
        if values.len() > 1 {
            return Err(SearchError::IllegalArgument {
                reason: format!(
                    "field [{name}] is multi-valued, and this build indexes a single \
                     numeric/date/boolean value per document"
                ),
            });
        }
        let Some(value) = values.first() else {
            continue;
        };
        saw_value = true;
        encoded[doc] = Some(match ty {
            FieldTypeId::Double | FieldTypeId::Float => {
                let number = value_as_f64(value, name)?;
                crate::query::exec::encode_f64(number)
            }
            FieldTypeId::Date => {
                let millis = date_millis(value, name)?;
                crate::query::exec::encode_i64(millis)
            }
            FieldTypeId::DateNanos => {
                // The millisecond `date` path is untouched: `date_nanos` stores
                // epoch nanoseconds under the same order-preserving bias.
                let nanos = crate::timeseries::field::parse_date_nanos_value(value, name)?;
                crate::query::exec::encode_i64(nanos)
            }
            FieldTypeId::Boolean => {
                let flag = value_as_bool(value, name)?;
                crate::query::exec::encode_i64(if flag { 1 } else { 0 })
            }
            _ => crate::query::exec::encode_i64(value_as_i64(value, name)?),
        });
    }
    if !saw_value {
        return Ok(None);
    }
    DvSorted::from_optional(8, &encoded).map(Some).map_err(segment_error)
}

/// How many values the field carries across every document.
fn field_value_count(sources: &[Value], path: &str) -> usize {
    let mut count = 0;
    for source in sources {
        let mut values = Vec::new();
        values_at(source, path, &mut values);
        count += values.len();
    }
    count
}

/// Augment each document with the values other fields copy into it.
///
/// `copy_to` is an indexing-time fan-out: the source document is unchanged, but
/// the target field sees every copied value as if the document had carried it.
/// Arrays are flattened at the target leaf, matching `values_at` semantics.
fn sources_with_copy_to(mapping: &IndexMapping, sources: &[Value]) -> Vec<Value> {
    let mut out: Vec<Value> = sources.to_vec();
    for path in mapping.leaf_paths() {
        let Some((_, mapper)) = mapping.effective_field(&path) else {
            continue;
        };
        if mapper.copy_to.is_empty() {
            continue;
        }
        for (doc, source) in sources.iter().enumerate() {
            let mut values = Vec::new();
            values_at(source, &path, &mut values);
            if values.is_empty() {
                continue;
            }
            for target in &mapper.copy_to {
                for value in &values {
                    insert_at(&mut out[doc], target, (*value).clone());
                }
            }
        }
    }
    out
}

/// Insert one value at a dotted path, creating objects and array-flattening the
/// existing leaf.
fn insert_at(root: &mut Value, path: &str, value: Value) {
    let mut segments: Vec<&str> = path.split('.').collect();
    let Some(last) = segments.pop() else {
        return;
    };
    let mut current = root;
    for segment in segments {
        if !current.is_object() {
            *current = Value::Object(Map::new());
        }
        current = current
            .as_object_mut()
            .expect("object just ensured")
            .entry(segment.to_string())
            .or_insert_with(|| Value::Object(Map::new()));
    }
    if !current.is_object() {
        *current = Value::Object(Map::new());
    }
    let map = current.as_object_mut().expect("object just ensured");
    match map.get_mut(last) {
        None => {
            map.insert(last.to_string(), value);
        }
        Some(Value::Array(items)) => items.push(value),
        Some(existing) => {
            let previous = std::mem::replace(existing, Value::Null);
            *existing = Value::Array(vec![previous, value]);
        }
    }
}

/// Walk a JSON path, flattening arrays at the leaf (ES semantics).
fn values_at<'a>(value: &'a Value, path: &str, out: &mut Vec<&'a Value>) {
    let segments: Vec<&str> = path.split('.').collect();
    walk(value, &segments, out);
}

fn walk<'a>(value: &'a Value, segments: &[&str], out: &mut Vec<&'a Value>) {
    let Some((head, rest)) = segments.split_first() else {
        match value {
            Value::Array(items) => {
                for item in items {
                    if !item.is_null() {
                        out.push(item);
                    }
                }
            }
            Value::Null => {}
            other => out.push(other),
        }
        return;
    };
    match value {
        Value::Object(map) => {
            if let Some(next) = map.get(*head) {
                walk(next, rest, out);
            }
        }
        Value::Array(items) => {
            for item in items {
                walk(item, segments, out);
            }
        }
        _ => {}
    }
}

fn scalar_text(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Bool(flag) => Some(flag.to_string()),
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

fn value_as_i64(value: &Value, field: &str) -> Result<i64, SearchError> {
    match value {
        Value::Number(number) => number.as_i64().or_else(|| {
            number
                .as_f64()
                .filter(|number| number.fract() == 0.0)
                .map(|number| number as i64)
        }),
        Value::String(text) => text
            .parse::<i64>()
            .ok()
            .or_else(|| text.parse::<f64>().ok().filter(|n| n.fract() == 0.0).map(|n| n as i64)),
        _ => None,
    }
    .ok_or_else(|| SearchError::IllegalArgument {
        reason: format!("field [{field}] is numeric but [{value}] is not an integer"),
    })
}

fn value_as_f64(value: &Value, field: &str) -> Result<f64, SearchError> {
    let number = match value {
        Value::Number(number) => number.as_f64(),
        Value::String(text) => text.parse::<f64>().ok(),
        _ => None,
    };
    match number {
        Some(number) if number.is_finite() => Ok(number),
        _ => Err(SearchError::IllegalArgument {
            reason: format!("field [{field}] is numeric but [{value}] is not a finite number"),
        }),
    }
}

fn value_as_bool(value: &Value, field: &str) -> Result<bool, SearchError> {
    match value {
        Value::Bool(flag) => Ok(*flag),
        Value::String(text) if text == "true" => Ok(true),
        Value::String(text) if text == "false" => Ok(false),
        Value::Number(number) if number.as_i64() == Some(0) => Ok(false),
        Value::Number(number) if number.as_i64() == Some(1) => Ok(true),
        _ => Err(SearchError::IllegalArgument {
            reason: format!("field [{field}] is boolean but [{value}] is not true|false"),
        }),
    }
}

/// Parse a date value into UTC epoch milliseconds.
pub(crate) fn date_millis(value: &Value, field: &str) -> Result<i64, SearchError> {
    match value {
        Value::Number(number) => number
            .as_i64()
            .or_else(|| number.as_f64().map(|number| number as i64))
            .ok_or_else(|| bad_date(field, value)),
        Value::String(text) => parse_date_text(text).ok_or_else(|| bad_date(field, value)),
        _ => Err(bad_date(field, value)),
    }
}

fn bad_date(field: &str, value: &Value) -> SearchError {
    SearchError::IllegalArgument {
        reason: format!(
            "field [{field}] is [date] but [{value}] is not epoch millis or \
             YYYY-MM-DD[(T)HH:MM:SS[.mmm]Z]"
        ),
    }
}

/// A small RFC 3339 (UTC) parser: `YYYY-MM-DD` or
/// `YYYY-MM-DDTHH:MM:SS[.frac]Z`. Other offsets are refused rather than
/// mis-applied.
fn parse_date_text(text: &str) -> Option<i64> {
    let text = text.trim();
    if let Ok(millis) = text.parse::<i64>() {
        return Some(millis);
    }
    let (date, rest) = match text.split_once('T') {
        Some((date, rest)) => (date, Some(rest)),
        None => (text, None),
    };
    let mut parts = date.split('-');
    let year: i64 = parts.next()?.parse().ok()?;
    let month: i64 = parts.next()?.parse().ok()?;
    let day: i64 = parts.next()?.parse().ok()?;
    if parts.next().is_some() || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let mut millis = days_from_civil(year, month, day).checked_mul(86_400_000)?;
    if let Some(rest) = rest {
        let rest = rest.strip_suffix('Z').unwrap_or(rest);
        let (clock, fraction) = match rest.split_once('.') {
            Some((clock, fraction)) => (clock, Some(fraction)),
            None => (rest, None),
        };
        if clock.contains(['+', '-']) {
            return None;
        }
        let mut clock_parts = clock.split(':');
        let hour: i64 = clock_parts.next()?.parse().ok()?;
        let minute: i64 = clock_parts.next()?.parse().ok()?;
        let second: i64 = clock_parts.next()?.parse().ok()?;
        if clock_parts.next().is_some() || hour > 23 || minute > 59 || second > 60 {
            return None;
        }
        millis += hour * 3_600_000 + minute * 60_000 + second * 1_000;
        if let Some(fraction) = fraction {
            let mut digits = fraction.to_string();
            digits.truncate(3);
            while digits.len() < 3 {
                digits.push('0');
            }
            millis += digits.parse::<i64>().ok()?;
        }
    }
    Some(millis)
}

fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let year_of_era = year - era * 400;
    let month_prime = (month + 9) % 12;
    let day_of_year = (153 * month_prime + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

fn segment_error(error: crate::seg::SegmentError) -> SearchError {
    SearchError::CorruptSegment {
        section: "index".into(),
        detail: error.to_string(),
    }
}
