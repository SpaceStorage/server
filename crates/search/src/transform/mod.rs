//! Index transforms and their durable rows (`T198`, `T201`;
//! `FR-OS-1503`).
//!
//! A transform is one row in the reserved `.os-transform` container, keyed
//! `transform/{id}`. The definition names a source index, a destination index,
//! an optional source query, batch/continuous mode and an optional SpaceStorage
//! remote (continuous replication, `FR-OS-1508`). Execution lives in
//! [`state`], refusal taxonomy in [`validate`].
//!
//! The body is `{"transform": {…}}`; `pivot`, `latest` and `script` are
//! unexpressible and refused by name instead of being accepted and ignored.

pub mod state;
pub mod validate;

use std::collections::BTreeMap;
use std::sync::Arc;

use serde_json::{json, Map, Value};
use uuid::Uuid;

use crate::error::SearchError;
use crate::index::{map_type_error, IndexEngine};
use crate::query::{QueryNode, SearchRequest, SortKind, SortMode, SortOrder, SortSpec, TermValue};

use validate::{ensure_destination_distinct, ensure_expressible};

/// The reserved catalog container holding transform rows.
pub const TRANSFORM_CONTAINER: &str = ".os-transform";
/// Row key prefix for one transform.
pub const TRANSFORM_PREFIX: &str = "transform/";
/// The default page size of one transform tick.
pub const DEFAULT_BATCH_SIZE: u32 = 500;

/// Where a transform is in its lifecycle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransformStatus {
    Stopped,
    Started,
    Finished,
    Failed(String),
}

impl TransformStatus {
    pub fn as_str(&self) -> &str {
        match self {
            Self::Stopped => "stopped",
            Self::Started => "started",
            Self::Finished => "finished",
            Self::Failed(_) => "failed",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "stopped" => Some(Self::Stopped),
            "started" => Some(Self::Started),
            "finished" => Some(Self::Finished),
            _ => None,
        }
    }
}

/// The counters a `_stats` response reports.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TransformStats {
    pub documents_processed: u64,
    pub documents_indexed: u64,
    pub documents_failed: u64,
    pub batches: u64,
    pub last_updated: i64,
}

impl TransformStats {
    fn to_json(&self) -> Value {
        json!({
            "documents_processed": self.documents_processed,
            "documents_indexed": self.documents_indexed,
            "documents_failed": self.documents_failed,
            "batches": self.batches,
            "last_updated": self.last_updated,
        })
    }

    fn from_json(value: &Value) -> Self {
        let number = |key: &str| value.get(key).and_then(Value::as_u64).unwrap_or(0);
        Self {
            documents_processed: number("documents_processed"),
            documents_indexed: number("documents_indexed"),
            documents_failed: number("documents_failed"),
            batches: number("batches"),
            last_updated: value.get("last_updated").and_then(Value::as_i64).unwrap_or(0),
        }
    }
}

/// One stored transform.
#[derive(Debug, Clone, PartialEq)]
pub struct TransformDefinition {
    pub id: String,
    pub source_index: String,
    pub target_index: String,
    pub remote: Option<String>,
    pub query: Option<QueryNode>,
    pub continuous: bool,
    pub batch_size: u32,
    pub description: Option<String>,
    pub status: TransformStatus,
    /// The last source `_seq_no` whose document was written and published.
    pub checkpoint: Option<u64>,
    pub stats: TransformStats,
}

impl TransformDefinition {
    /// Parse `{"transform": {…}}`.
    pub fn from_json(id: &str, body: &Value) -> Result<Self, SearchError> {
        validate::validate_transform_id(id)?;
        let object = body.as_object().ok_or_else(|| SearchError::IllegalArgument {
            reason: format!("transform [{id}] body must be an object"),
        })?;
        for key in object.keys() {
            if !matches!(
                key.as_str(),
                "transform" | "status" | "checkpoint" | "stats"
            ) {
                return Err(SearchError::IllegalArgument {
                    reason: format!("unknown transform field [{key}] for transform [{id}]"),
                });
            }
        }
        let transform = object
            .get("transform")
            .and_then(Value::as_object)
            .ok_or_else(|| SearchError::IllegalArgument {
                reason: format!("transform [{id}] has no [transform] object"),
            })?;
        ensure_expressible(&Value::Object(transform.clone()))?;
        const ALLOWED: &[&str] = &[
            "source_index",
            "target_index",
            "remote",
            "query",
            "continuous",
            "batch_size",
            "description",
        ];
        for key in transform.keys() {
            if !ALLOWED.contains(&key.as_str()) {
                return Err(SearchError::IllegalArgument {
                    reason: format!(
                        "unknown transform field [transform.{key}] for transform [{id}]"
                    ),
                });
            }
        }
        let source_index = required_name(transform, "source_index", id)?;
        let target_index = required_name(transform, "target_index", id)?;
        let remote = match transform.get("remote") {
            Some(Value::String(name)) if !name.is_empty() => Some(name.clone()),
            Some(Value::String(_)) => {
                return Err(SearchError::IllegalArgument {
                    reason: format!("transform [{id}] [remote] must not be empty"),
                })
            }
            Some(_) => {
                return Err(SearchError::IllegalArgument {
                    reason: format!("transform [{id}] [remote] must be a string"),
                })
            }
            None => None,
        };
        let query = match transform.get("query") {
            Some(value) if !value.is_null() => Some(QueryNode::from_json(
                &format!("/transform/{id}/query"),
                value,
            )?),
            _ => None,
        };
        let continuous = match transform.get("continuous") {
            Some(Value::Bool(flag)) => *flag,
            Some(_) => {
                return Err(SearchError::IllegalArgument {
                    reason: format!("transform [{id}] [continuous] must be a boolean"),
                })
            }
            None => false,
        };
        let batch_size = match transform.get("batch_size") {
            Some(Value::Number(number)) => number
                .as_u64()
                .filter(|size| *size > 0 && *size <= u32::MAX as u64)
                .map(|size| size as u32)
                .ok_or_else(|| SearchError::IllegalArgument {
                    reason: format!(
                        "transform [{id}] [batch_size] must be a positive integer"
                    ),
                })?,
            Some(_) => {
                return Err(SearchError::IllegalArgument {
                    reason: format!("transform [{id}] [batch_size] must be an integer"),
                })
            }
            None => DEFAULT_BATCH_SIZE,
        };
        let description = match transform.get("description") {
            Some(Value::String(text)) => Some(text.clone()),
            Some(_) => {
                return Err(SearchError::IllegalArgument {
                    reason: format!("transform [{id}] [description] must be a string"),
                })
            }
            None => None,
        };
        let status = object
            .get("status")
            .and_then(Value::as_str)
            .and_then(TransformStatus::parse)
            .unwrap_or(TransformStatus::Stopped);
        let checkpoint = object.get("checkpoint").and_then(Value::as_u64);
        let stats = object
            .get("stats")
            .map(TransformStats::from_json)
            .unwrap_or_default();
        Ok(Self {
            id: id.to_string(),
            source_index,
            target_index,
            remote,
            query,
            continuous,
            batch_size,
            description,
            status,
            checkpoint,
            stats,
        })
    }

    /// The documented `_source` body (`{"transform": {…}}`).
    pub fn source_json(&self) -> Value {
        let mut transform = Map::new();
        transform.insert("source_index".into(), json!(self.source_index));
        transform.insert("target_index".into(), json!(self.target_index));
        if let Some(remote) = &self.remote {
            transform.insert("remote".into(), json!(remote));
        }
        if let Some(query) = &self.query {
            transform.insert("query".into(), query.to_json());
        }
        if self.continuous {
            transform.insert("continuous".into(), json!(true));
        }
        transform.insert("batch_size".into(), json!(self.batch_size));
        if let Some(description) = &self.description {
            transform.insert("description".into(), json!(description));
        }
        json!({"transform": Value::Object(transform)})
    }

    /// The durable row body (definition plus execution state).
    pub fn row_json(&self) -> Value {
        json!({
            "transform": self.source_json()["transform"].clone(),
            "status": self.status.as_str(),
            "checkpoint": self.checkpoint,
            "stats": self.stats.to_json(),
        })
    }

    /// The `GET`/`_explain` document.
    pub fn to_response(&self) -> Value {
        let mut body = json!({
            "_id": self.id,
            "_source": self.source_json(),
            "status": self.status.as_str(),
            "checkpoint": self.checkpoint,
            "stats": self.stats.to_json(),
        });
        if let TransformStatus::Failed(reason) = &self.status {
            body.as_object_mut()
                .expect("object")
                .insert("failure_reason".into(), json!(reason));
        }
        body
    }
}

fn required_name(
    transform: &Map<String, Value>,
    key: &str,
    id: &str,
) -> Result<String, SearchError> {
    match transform.get(key) {
        Some(Value::String(text)) if !text.is_empty() => Ok(text.clone()),
        _ => Err(SearchError::IllegalArgument {
            reason: format!("transform [{id}] needs a non-empty string [{key}]"),
        }),
    }
}

impl IndexEngine {
    fn transform_container_id(&self) -> Result<Uuid, SearchError> {
        if let Ok(container) = self
            .catalog
            .read()
            .unwrap_or_else(|poison| poison.into_inner())
            .describe(&self.namespace, TRANSFORM_CONTAINER)
        {
            return Ok(container.id);
        }
        let mut catalog = self
            .catalog
            .write()
            .unwrap_or_else(|poison| poison.into_inner());
        match catalog.create_from_definition(
            &self.namespace,
            TRANSFORM_CONTAINER,
            &crate::index::definition(),
        ) {
            Ok(id) => Ok(id),
            Err(spacestorage_types::TypeError::AlreadyExists) => catalog
                .describe(&self.namespace, TRANSFORM_CONTAINER)
                .map(|container| container.id)
                .map_err(|error| SearchError::IllegalArgument {
                    reason: format!(
                        "transform container [{TRANSFORM_CONTAINER}] is unavailable: {error}"
                    ),
                }),
            Err(error) => Err(SearchError::IllegalArgument {
                reason: format!(
                    "catalog refused transform container [{TRANSFORM_CONTAINER}]: {error}"
                ),
            }),
        }
    }

    fn put_transform_row(&self, id: &str, body: &Value) -> Result<(), SearchError> {
        let container = self.transform_container_id()?;
        let bytes = serde_json::to_vec(body).map_err(|error| SearchError::CorruptSegment {
            section: "transform".into(),
            detail: error.to_string(),
        })?;
        let key = format!("{TRANSFORM_PREFIX}{id}");
        crate::catalog_projection::put_row(
            &mut self
                .catalog
                .write()
                .unwrap_or_else(|poison| poison.into_inner()),
            container,
            &key,
            bytes,
        )
        .map_err(map_type_error)
    }

    fn delete_transform_row(&self, id: &str) -> Result<bool, SearchError> {
        let container = self.transform_container_id()?;
        let key = format!("{TRANSFORM_PREFIX}{id}");
        crate::catalog_projection::delete_row(
            &mut self
                .catalog
                .write()
                .unwrap_or_else(|poison| poison.into_inner()),
            container,
            &key,
        )
        .map_err(map_type_error)
    }

    fn transform_rows(&self) -> Result<Vec<(String, Value)>, SearchError> {
        let container = match self
            .catalog
            .read()
            .unwrap_or_else(|poison| poison.into_inner())
            .describe(&self.namespace, TRANSFORM_CONTAINER)
        {
            Ok(container) => container.id,
            Err(spacestorage_types::TypeError::NotFound) => return Ok(Vec::new()),
            Err(error) => {
                return Err(SearchError::IllegalArgument {
                    reason: format!("transform container lookup failed: {error}"),
                })
            }
        };
        let rows: Vec<(String, Vec<u8>)> = {
            let catalog = self
                .catalog
                .read()
                .unwrap_or_else(|poison| poison.into_inner());
            let mut rows = Vec::new();
            for key in catalog.keys(container).map_err(map_type_error)? {
                if let Some(id) = key.strip_prefix(TRANSFORM_PREFIX) {
                    if let Some(bytes) = catalog.get(container, &key).map_err(map_type_error)? {
                        rows.push((id.to_string(), bytes.to_vec()));
                    }
                }
            }
            rows
        };
        rows.into_iter()
            .map(|(id, bytes)| {
                serde_json::from_slice(&bytes)
                    .map(|body| (id, body))
                    .map_err(|error| SearchError::CorruptSegment {
                        section: "transform".into(),
                        detail: error.to_string(),
                    })
            })
            .collect()
    }

    /// Load every transform row before any index is opened.
    pub(crate) fn load_transforms(&self) -> Result<(), SearchError> {
        let mut registry = BTreeMap::new();
        for (id, body) in self.transform_rows()? {
            registry.insert(id.clone(), Arc::new(TransformDefinition::from_json(&id, &body)?));
        }
        *self.transforms.write() = registry;
        Ok(())
    }

    /// `PUT /_plugins/_transform/{id}`.
    pub async fn put_transform(&self, id: &str, body: &Value) -> Result<Value, SearchError> {
        let mut definition = TransformDefinition::from_json(id, body)?;
        if let Some(remote) = &definition.remote {
            // The source lives on the peer, so only the textual self-check and
            // the remote-mode check can run locally.
            if definition.source_index == definition.target_index {
                return Err(SearchError::IllegalArgument {
                    reason: format!(
                        "[destination_aliases_source] transform target [{}] is its own source",
                        definition.target_index
                    ),
                });
            }
            crate::federation::ensure_space_storage_remote(self, remote)?;
        } else {
            ensure_destination_distinct(self, &definition.source_index, &definition.target_index)?;
        }
        // Re-creating an existing id keeps its durable checkpoint and counters so
        // a body edit cannot silently replay the whole source.
        if let Some(existing) = self.transforms.read().get(id).cloned() {
            definition.checkpoint = existing.checkpoint;
            definition.stats = existing.stats.clone();
            if definition.status == TransformStatus::Stopped
                && existing.status == TransformStatus::Started
            {
                definition.status = TransformStatus::Started;
            }
        }
        self.put_transform_row(id, &definition.row_json())?;
        self.transforms
            .write()
            .insert(id.to_string(), Arc::new(definition));
        Ok(json!({"acknowledged": true}))
    }

    /// `GET /_plugins/_transform/{id}`.
    pub fn get_transform(&self, id: &str) -> Option<Arc<TransformDefinition>> {
        self.transforms.read().get(id).cloned()
    }

    /// `GET /_plugins/_transform`.
    pub fn list_transforms(&self) -> Vec<Arc<TransformDefinition>> {
        self.transforms.read().values().cloned().collect()
    }

    /// `DELETE /_plugins/_transform/{id}` — `false` when it did not exist.
    pub fn delete_transform(&self, id: &str) -> Result<bool, SearchError> {
        if !self.transforms.read().contains_key(id) {
            return Ok(false);
        }
        self.delete_transform_row(id)?;
        self.transforms.write().remove(id);
        Ok(true)
    }

    /// `POST /_plugins/_transform/{id}/_start`.
    pub fn start_transform(&self, id: &str) -> Result<Value, SearchError> {
        let existing = self
            .get_transform(id)
            .ok_or_else(|| SearchError::ResourceNotFound {
                kind: "transform".into(),
                name: id.to_string(),
            })?;
        match &existing.remote {
            Some(remote) => {
                // A remote source is read through the peer; a local index of the
                // same name is not the source and must not be required.
                crate::federation::ensure_space_storage_remote(self, remote)?;
            }
            None => {
                self.index(&existing.source_index)?;
                validate::ensure_checkpoint_startable(
                    self,
                    &existing.source_index,
                    existing.checkpoint,
                )?;
            }
        }
        let mut updated = (*existing).clone();
        updated.status = TransformStatus::Started;
        self.put_transform_row(id, &updated.row_json())?;
        self.transforms.write().insert(id.to_string(), Arc::new(updated));
        Ok(json!({"acknowledged": true}))
    }

    /// `POST /_plugins/_transform/{id}/_stop`.
    pub fn stop_transform(&self, id: &str) -> Result<Value, SearchError> {
        let existing = self
            .get_transform(id)
            .ok_or_else(|| SearchError::ResourceNotFound {
                kind: "transform".into(),
                name: id.to_string(),
            })?;
        let mut updated = (*existing).clone();
        updated.status = TransformStatus::Stopped;
        self.put_transform_row(id, &updated.row_json())?;
        self.transforms.write().insert(id.to_string(), Arc::new(updated));
        Ok(json!({"acknowledged": true}))
    }

    /// `GET /_plugins/_transform/{id}/_explain`.
    pub fn explain_transform(&self, id: &str) -> Result<Value, SearchError> {
        let definition = self
            .get_transform(id)
            .ok_or_else(|| SearchError::ResourceNotFound {
                kind: "transform".into(),
                name: id.to_string(),
            })?;
        let mut body = definition.to_response();
        body.as_object_mut().expect("object").insert(
            "metadata_id".into(),
            json!(format!("transform-{}", definition.id)),
        );
        Ok(body)
    }

    /// `GET /_plugins/_transform/{id}/_stats`.
    pub fn transform_stats(&self, id: &str) -> Result<Value, SearchError> {
        let definition = self
            .get_transform(id)
            .ok_or_else(|| SearchError::ResourceNotFound {
                kind: "transform".into(),
                name: id.to_string(),
            })?;
        Ok(json!({
            "_id": definition.id,
            "status": definition.status.as_str(),
            "checkpoint": definition.checkpoint,
            "stats": definition.stats.to_json(),
        }))
    }

    /// `GET /_plugins/_transform/_stats`.
    pub fn all_transform_stats(&self) -> Value {
        json!({
            "transforms": self
                .list_transforms()
                .iter()
                .map(|definition| json!({
                    "_id": definition.id,
                    "status": definition.status.as_str(),
                    "checkpoint": definition.checkpoint,
                    "stats": definition.stats.to_json(),
                }))
                .collect::<Vec<_>>(),
        })
    }

    /// The highest `_seq_no` currently published for `index` (`0` when empty).
    pub fn max_seq_no(&self, index: &str) -> Result<u64, SearchError> {
        let request = SearchRequest {
            from: 0,
            size: 1,
            sort: vec![SortSpec {
                kind: SortKind::Field(crate::query::SEQ_NO_FIELD.into()),
                order: SortOrder::Desc,
                missing: crate::query::Missing::Last,
                mode: SortMode::Max,
            }],
            ..SearchRequest::default()
        };
        let response = self.search(index, &request)?;
        Ok(response.hits.first().map(|hit| hit.seq_no).unwrap_or(0))
    }

    /// One transform page: `_seq_no` order, strictly after `after`.
    ///
    /// This is the one read both the local executor and a remote SpaceStorage
    /// peer use, so an incremental copy cannot disagree about the cursor.
    pub fn transform_page(
        &self,
        index: &str,
        query: Option<&QueryNode>,
        after: Option<u64>,
        size: u32,
    ) -> Result<Value, SearchError> {
        let mut request = SearchRequest {
            from: 0,
            size,
            sort: vec![SortSpec {
                kind: SortKind::Field(crate::query::SEQ_NO_FIELD.into()),
                order: SortOrder::Asc,
                missing: crate::query::Missing::Last,
                mode: SortMode::Min,
            }],
            search_after: after.map(|seq_no| vec![TermValue::Int(seq_no as i64)]),
            ..SearchRequest::default()
        };
        if let Some(query) = query {
            request.query = query.clone();
            request.query_explicit = true;
        }
        let response = self.search(index, &request)?;
        let hits: Vec<Value> = response
            .hits
            .iter()
            .map(|hit| {
                json!({
                    "_id": hit.id,
                    "_index": hit.index,
                    "_seq_no": hit.seq_no,
                    "_source": hit.source,
                })
            })
            .collect();
        Ok(json!({"hits": hits}))
    }
}
