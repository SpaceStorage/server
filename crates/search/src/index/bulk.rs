//! `_bulk` over NDJSON (`T055`, `contracts/http-surface-increment1.md` §4).
//!
//! One item per action in request order, each carrying its real status and, on
//! failure, the documented error envelope. A failed item never rolls back an
//! earlier success. `?refresh` applies to the whole request.
//!
//! **Durability.** The request is parsed and prepared first, then every writable
//! item is *staged* into its shard's WAL — LSN assigned, encrypted, queued, but
//! not flushed — and only then is each shard flushed once
//! (`IndexEngine::commit_staged`). A 1 000-document `_bulk` therefore pays one
//! durability syscall per shard instead of one per document, the same trade
//! OpenSearch makes with `index.translog.durability: request`. An item is still
//! answered only after its own record is durable, so an ack never runs ahead of
//! the fsync, and a failed flush fails every item it carried.

use std::collections::BTreeSet;
use std::time::Instant;

use serde_json::{json, Map, Value};

use crate::error::SearchError;

use super::{
    DocWriteResult, IndexEngine, OpType, PreparedWrite, RefreshPolicy, StageOverlay, Staged,
    StagedWrite, VersionType, WriteParams,
};

/// One parsed `_bulk` action, before ingest and target resolution.
struct Planned {
    action: &'static str,
    index: Option<String>,
    id: Option<String>,
    source: Option<Value>,
    raw: Option<Vec<u8>>,
    spec: Map<String, Value>,
}

/// One prepared action, keyed back to its request position.
enum PreparedAction {
    /// An `index`/`create` item whose source and target index are resolved.
    Write {
        prepared: PreparedWrite,
        params: WriteParams,
    },
    Update {
        index: String,
        id: String,
        body: Value,
        params: WriteParams,
    },
    Delete {
        index: String,
        id: String,
        params: WriteParams,
    },
}

impl PreparedAction {
    /// The index this action writes to.
    fn index(&self) -> &str {
        match self {
            Self::Write { prepared, .. } => &prepared.index,
            Self::Update { index, .. } | Self::Delete { index, .. } => index,
        }
    }
}

/// One `_bulk` item.
#[derive(Debug, Clone, PartialEq)]
pub struct BulkItem {
    pub action: &'static str,
    pub index: Option<String>,
    pub id: Option<String>,
    pub status: u16,
    pub result: Option<DocWriteResult>,
    pub error: Option<Value>,
}

impl BulkItem {
    pub fn to_json(&self) -> Value {
        let body = match (&self.result, &self.error) {
            (Some(result), _) => {
                let mut body = result.to_json();
                body.as_object_mut()
                    .expect("object")
                    .insert("status".into(), json!(self.status));
                body
            }
            (None, Some(error)) => json!({
                "_index": self.index,
                "_id": self.id,
                "status": self.status,
                "error": error,
            }),
            (None, None) => json!({
                "_index": self.index,
                "_id": self.id,
                "status": self.status,
            }),
        };
        json!({ self.action: body })
    }
}

/// The whole `_bulk` response.
#[derive(Debug, Clone, PartialEq)]
pub struct BulkResponse {
    pub took_ms: u64,
    pub items: Vec<BulkItem>,
}

impl BulkResponse {
    pub fn errors(&self) -> bool {
        self.items.iter().any(|item| item.error.is_some())
    }

    pub fn to_json(&self) -> Value {
        json!({
            "took": self.took_ms,
            "errors": self.errors(),
            "items": self.items.iter().map(BulkItem::to_json).collect::<Vec<_>>(),
        })
    }
}

impl IndexEngine {
    /// Execute one NDJSON `_bulk` body. `default_index` is the path index.
    pub async fn bulk(
        &self,
        default_index: Option<&str>,
        ndjson: &[u8],
        refresh: RefreshPolicy,
        pipeline: Option<&str>,
    ) -> Result<BulkResponse, SearchError> {
        let started = Instant::now();
        let plan = parse_plan(default_index, ndjson)?;

        let mut items: Vec<Option<BulkItem>> = (0..plan.len()).map(|_| None).collect();
        let mut slots: Vec<Option<PreparedAction>> = (0..plan.len()).map(|_| None).collect();
        let mut touched: BTreeSet<String> = BTreeSet::new();
        let mut rerouted: Vec<(usize, PreparedWrite, WriteParams)> = Vec::new();

        // --- pass 1: ingest and target resolution, before any index lock -----
        for (position, action) in plan.iter().enumerate() {
            let Some(index) = action.index.clone() else {
                let error = SearchError::IllegalArgument {
                    reason: "bulk action has no [_index] and the route names no index".into(),
                };
                items[position] = Some(item_error(action.action, None, action.id.clone(), &error));
                continue;
            };
            touched.insert(index.clone());
            let mut params = match write_params(&action.spec) {
                Ok(params) => params,
                Err(error) => {
                    items[position] =
                        Some(item_error(action.action, Some(index), action.id.clone(), &error));
                    continue;
                }
            };
            if params.pipeline.is_none() {
                params.pipeline = pipeline.map(str::to_string);
            }
            match action.action {
                "index" | "create" => {
                    let Some(source) = action.source.as_ref() else {
                        let error = SearchError::IllegalArgument {
                            reason: format!("bulk [{}] action has no source", action.action),
                        };
                        items[position] =
                            Some(item_error(action.action, Some(index), action.id.clone(), &error));
                        continue;
                    };
                    let raw = action.raw.clone().unwrap_or_default();
                    if action.action == "create" {
                        params.op_type = OpType::Create;
                    }
                    match self
                        .prepare_write(&index, action.id.as_deref(), source, &raw, &params)
                        .await
                    {
                        Ok(prepared) if prepared.dropped => {
                            // A `drop` processor answers `noop` and writes nothing.
                            let result = DocWriteResult {
                                index: prepared.index,
                                id: prepared.id,
                                version: 0,
                                seq_no: 0,
                                primary_term: 0,
                                result: "noop",
                            };
                            touched.insert(result.index.clone());
                            items[position] = Some(item_ok(action.action, result));
                        }
                        Ok(prepared) => {
                            touched.insert(prepared.index.clone());
                            slots[position] = Some(PreparedAction::Write { prepared, params });
                        }
                        Err(error) => {
                            items[position] =
                                Some(item_error(action.action, Some(index), action.id.clone(), &error));
                        }
                    }
                }
                "update" => {
                    let Some(id) = action.id.clone() else {
                        let error = SearchError::IllegalArgument {
                            reason: "bulk [update] action has no [_id]".into(),
                        };
                        items[position] =
                            Some(item_error(action.action, Some(index), None, &error));
                        continue;
                    };
                    let Some(body) = action.source.clone() else {
                        let error = SearchError::IllegalArgument {
                            reason: "bulk [update] action has no body".into(),
                        };
                        items[position] =
                            Some(item_error(action.action, Some(index), Some(id), &error));
                        continue;
                    };
                    slots[position] = Some(PreparedAction::Update {
                        index,
                        id,
                        body,
                        params,
                    });
                }
                "delete" => {
                    let Some(id) = action.id.clone() else {
                        let error = SearchError::IllegalArgument {
                            reason: "bulk [delete] action has no [_id]".into(),
                        };
                        items[position] =
                            Some(item_error(action.action, Some(index), None, &error));
                        continue;
                    };
                    if let Err(error) = self.ensure_cluster_writable() {
                        items[position] =
                            Some(item_error(action.action, Some(index), Some(id), &error));
                        continue;
                    }
                    slots[position] = Some(PreparedAction::Delete {
                        index,
                        id,
                        params,
                    });
                }
                other => {
                    let error = SearchError::IllegalArgument {
                        reason: format!(
                            "bulk action [{other}] is not index|create|update|delete"
                        ),
                    };
                    items[position] =
                        Some(item_error(action.action, Some(index), action.id.clone(), &error));
                }
            }
        }

        // --- pass 2: one lock, one flush per shard, per target index ---------
        for (index, positions) in group_by_index(&slots) {
            let handle = match self.index(&index) {
                Ok(handle) => handle,
                Err(error) => {
                    for position in positions {
                        if let Some(slot) = slots[position].as_ref() {
                            items[position] = Some(item_error(
                                action_name(slot),
                                Some(index.clone()),
                                item_id(slot),
                                &error,
                            ));
                        }
                    }
                    continue;
                }
            };
            if let Err(error) = Self::ensure_open(&handle).and_then(|()| Self::ensure_writable(&handle)) {
                for position in positions {
                    if let Some(slot) = slots[position].as_ref() {
                        items[position] = Some(item_error(
                            action_name(slot),
                            Some(index.clone()),
                            item_id(slot),
                            &error,
                        ));
                    }
                }
                continue;
            }

            let _guard = handle.write_lock.lock().await;
            let mut overlay = StageOverlay::new();
            let mut staged: Vec<(usize, StagedWrite)> = Vec::new();
            for position in positions {
                let Some(slot) = slots[position].as_ref() else {
                    continue;
                };
                let action = action_name(slot);
                let outcome = match slot {
                    PreparedAction::Write { prepared, params } => {
                        match Self::validate_wait_for_active_shards(params) {
                            Ok(()) => self
                                .stage_index(
                                    &handle,
                                    &prepared.index,
                                    &prepared.id,
                                    &prepared.source,
                                    &prepared.raw,
                                    params,
                                    &mut overlay,
                                )
                                .await
                                .map(Staged::Write),
                            Err(error) => Err(error),
                        }
                    }
                    PreparedAction::Update {
                        index,
                        id,
                        body,
                        params,
                    } => {
                        self.stage_update(&handle, index, id, body, params, &mut overlay)
                            .await
                    }
                    PreparedAction::Delete { index, id, params } => {
                        match Self::validate_wait_for_active_shards(params) {
                            Ok(()) => self
                                .stage_delete(&handle, index, id, params, &mut overlay)
                                .await
                                .map(Staged::Write),
                            Err(error) => Err(error),
                        }
                    }
                };
                match outcome {
                    Ok(Staged::Write(write)) => staged.push((position, write)),
                    Ok(Staged::Rerouted(prepared)) => {
                        let params = match slot {
                            PreparedAction::Update { params, .. } => params.clone(),
                            _ => unreachable!("only an update item reroutes"),
                        };
                        touched.insert(prepared.index.clone());
                        rerouted.push((position, prepared, params));
                    }
                    Err(error) => {
                        items[position] =
                            Some(item_error(action, Some(index.clone()), item_id(slot), &error));
                    }
                }
            }

            // One durability flush for every item this index staged.
            let staged_positions: Vec<usize> =
                staged.iter().map(|(position, _)| *position).collect();
            let writes: Vec<StagedWrite> = staged.into_iter().map(|(_, write)| write).collect();
            let outcomes = Self::commit_staged(&handle, writes).await;
            drop(_guard);
            for (position, outcome) in staged_positions.into_iter().zip(outcomes) {
                let action = slots[position]
                    .as_ref()
                    .map(action_name)
                    .unwrap_or("index");
                items[position] = Some(match outcome {
                    Ok(result) => item_ok(action, result),
                    Err(error) => item_error(
                        action,
                        slots[position].as_ref().map(|slot| slot.index().to_string()),
                        slots[position].as_ref().and_then(item_id),
                        &error,
                    ),
                });
            }
        }

        // An `_update` whose pipeline rerouted the merged document keeps the
        // ordinary single-document path, in request order.
        for (position, prepared, params) in rerouted {
            let index = prepared.index.clone();
            let id = prepared.id.clone();
            match self.write_prepared(prepared, &params).await {
                Ok(result) => items[position] = Some(item_ok("update", result)),
                Err(error) => {
                    items[position] = Some(item_error("update", Some(index), Some(id), &error))
                }
            }
        }

        let items: Vec<BulkItem> = items
            .into_iter()
            .map(|item| item.expect("every bulk item is answered"))
            .collect();

        if refresh.requests_refresh() {
            for index in touched {
                if self.indices.read().contains_key(&index) {
                    self.refresh_index(&index).await?;
                }
            }
        }

        Ok(BulkResponse {
            took_ms: started.elapsed().as_millis() as u64,
            items,
        })
    }
}

/// The action keyword of one prepared item.
fn action_name(slot: &PreparedAction) -> &'static str {
    match slot {
        PreparedAction::Write { params, .. } => match params.op_type {
            OpType::Create => "create",
            _ => "index",
        },
        PreparedAction::Update { .. } => "update",
        PreparedAction::Delete { .. } => "delete",
    }
}

/// The `_id` one prepared item will answer with, when it is known already.
fn item_id(slot: &PreparedAction) -> Option<String> {
    match slot {
        PreparedAction::Write { prepared, .. } => Some(prepared.id.clone()),
        PreparedAction::Update { id, .. } | PreparedAction::Delete { id, .. } => Some(id.clone()),
    }
}

/// Distinct target indices in first-appearance order, each with its item
/// positions in request order.
fn group_by_index(slots: &[Option<PreparedAction>]) -> Vec<(String, Vec<usize>)> {
    let mut groups: Vec<(String, Vec<usize>)> = Vec::new();
    for (position, slot) in slots.iter().enumerate() {
        let Some(slot) = slot else { continue };
        let index = slot.index();
        match groups.iter_mut().find(|(name, _)| name == index) {
            Some((_, positions)) => positions.push(position),
            None => groups.push((index.to_string(), vec![position])),
        }
    }
    groups
}

fn item_ok(action: &'static str, result: DocWriteResult) -> BulkItem {
    BulkItem {
        action,
        index: Some(result.index.clone()),
        id: Some(result.id.clone()),
        status: result.status(),
        result: Some(result),
        error: None,
    }
}

fn item_error(
    action: &'static str,
    index: Option<String>,
    id: Option<String>,
    error: &SearchError,
) -> BulkItem {
    BulkItem {
        action,
        index,
        id,
        status: error.http_status(),
        result: None,
        error: Some(error_envelope(error)),
    }
}

/// Parse the whole NDJSON body before anything is written, so a syntax error is
/// a refused request rather than a half-applied one.
fn parse_plan(
    default_index: Option<&str>,
    ndjson: &[u8],
) -> Result<Vec<Planned>, SearchError> {
    let lines: Vec<&[u8]> = ndjson.split(|byte| *byte == b'\n').collect();
    let mut plan = Vec::new();
    let mut position = 0usize;
    while position < lines.len() {
        let action_line = trim_cr(lines[position]);
        position += 1;
        if action_line.is_empty() {
            if position >= lines.len() {
                // The optional trailing newline.
                break;
            }
            return Err(SearchError::ParsingError {
                pointer: format!("/{}", position),
                detail: "an empty line is not a valid bulk action".into(),
            });
        }
        let action: Value =
            serde_json::from_slice(action_line).map_err(|error| SearchError::ParsingError {
                pointer: format!("/{}", position),
                detail: format!("bulk action does not parse: {error}"),
            })?;
        let object = action.as_object().ok_or_else(|| SearchError::ParsingError {
            pointer: format!("/{}", position),
            detail: "a bulk action must be an object".into(),
        })?;
        let action_name: &'static str =
            match object.keys().map(String::as_str).collect::<Vec<_>>().as_slice() {
                ["index"] => "index",
                ["create"] => "create",
                ["update"] => "update",
                ["delete"] => "delete",
                _ => {
                    return Err(SearchError::ParsingError {
                        pointer: format!("/{}", position),
                        detail: "a bulk action line carries exactly one of \
                                 index|create|update|delete"
                            .into(),
                    })
                }
            };
        let spec = object
            .get(action_name)
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let index = match spec.get("_index").and_then(Value::as_str) {
            Some(index) => Some(index.to_string()),
            None => default_index.map(str::to_string),
        };
        let id = spec.get("_id").and_then(Value::as_str).map(str::to_string);

        let (source, raw) = if action_name == "delete" {
            (None, None)
        } else {
            if position >= lines.len() {
                return Err(SearchError::ParsingError {
                    pointer: format!("/{}", position),
                    detail: format!("bulk [{action_name}] action has no source line"),
                });
            }
            let source_line = trim_cr(lines[position]);
            position += 1;
            if source_line.is_empty() {
                return Err(SearchError::ParsingError {
                    pointer: format!("/{}", position),
                    detail: format!("bulk [{action_name}] action has an empty source line"),
                });
            }
            let source: Value = serde_json::from_slice(source_line).map_err(|error| {
                SearchError::ParsingError {
                    pointer: format!("/{}", position),
                    detail: format!("bulk source does not parse: {error}"),
                }
            })?;
            (Some(source), Some(source_line.to_vec()))
        };
        plan.push(Planned {
            action: action_name,
            index,
            id,
            source,
            raw,
            spec,
        });
    }
    if plan.is_empty() {
        return Err(SearchError::ParsingError {
            pointer: "/".into(),
            detail: "the bulk body is empty".into(),
        });
    }
    Ok(plan)
}

fn write_params(spec: &Map<String, Value>) -> Result<WriteParams, SearchError> {
    let version = spec.get("_version").and_then(Value::as_u64);
    let version_type = match spec.get("version_type").and_then(Value::as_str) {
        Some(text) => Some(VersionType::parse(text)?),
        None => None,
    };
    Ok(WriteParams {
        version,
        version_type,
        if_seq_no: spec.get("if_seq_no").and_then(Value::as_u64),
        if_primary_term: spec.get("if_primary_term").and_then(Value::as_u64),
        refresh: RefreshPolicy::False,
        routing: spec
            .get("routing")
            .and_then(Value::as_str)
            .map(str::to_string),
        wait_for_active_shards: spec.get("wait_for_active_shards").map(|value| match value {
            Value::String(text) => text.clone(),
            other => other.to_string(),
        }),
        op_type: OpType::Index,
        pipeline: spec
            .get("pipeline")
            .and_then(Value::as_str)
            .map(str::to_string),
        retry_on_conflict: spec
            .get("retry_on_conflict")
            .and_then(Value::as_u64)
            .map(|value| value.min(u64::from(u32::MAX)) as u32)
            .unwrap_or(0),
    })
}

fn trim_cr(line: &[u8]) -> &[u8] {
    match line.last() {
        Some(b'\r') => &line[..line.len() - 1],
        _ => line,
    }
}

/// The documented error envelope used inside one bulk item.
pub fn error_envelope(error: &SearchError) -> Value {
    let code = error.code();
    let reason = error.to_string();
    json!({
        "type": code,
        "reason": reason,
        "root_cause": [{ "type": code, "reason": reason }],
    })
}
