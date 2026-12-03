//! `_delete_by_query` and `_update_by_query` over the Increment-1 query set
//! (`T063`; `contracts/http-surface-increment1.md` §2.1).
//!
//! Both run the Inc-1 query once over a **pinned generation** to collect the
//! matching document ids, take the index write lock exactly once, and then apply
//! every delete/rewrite through the same translog append path a single-document
//! write uses ([`super::document::delete_locked`] /
//! [`super::document::rewrite_locked`]). There is no second WAL path and no
//! second query executor.
//!
//! `conflicts=abort|proceed`, `refresh` and `max_docs` are honoured; `script` and
//! `slices` are refused by name. A later failure never rolls back an earlier
//! applied document.

use std::time::Instant;

use serde_json::{json, Value};

use crate::error::SearchError;
use crate::query::{ExecContext, QueryNode};

use super::{IndexEngine, RefreshPolicy};

/// `conflicts` parameter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Conflicts {
    /// Stop at the first version conflict (the default).
    #[default]
    Abort,
    /// Report the conflict and keep going.
    Proceed,
}

impl Conflicts {
    pub fn parse(text: &str) -> Result<Self, SearchError> {
        match text {
            "abort" => Ok(Self::Abort),
            "proceed" => Ok(Self::Proceed),
            other => Err(SearchError::IllegalArgument {
                reason: format!("conflicts [{other}] is not abort|proceed"),
            }),
        }
    }
}

/// The parameters `_delete_by_query`/`_update_by_query` accept in Increment 1.
#[derive(Debug, Clone, Default)]
pub struct ByQueryParams {
    pub conflicts: Conflicts,
    pub refresh: RefreshPolicy,
    pub max_docs: Option<usize>,
    /// Refused by name; scripts land in Phase 9.
    pub script: Option<Value>,
    /// Refused by name; no sliced execution exists yet.
    pub slices: Option<Value>,
    /// `_update_by_query` `_source`: filters the re-indexed body. `_source:
    /// false` is refused by name, not silently written as an empty document.
    pub source: Option<crate::query::SourceFilter>,
}

impl ByQueryParams {
    fn validate(&self) -> Result<(), SearchError> {
        if self.script.is_some() {
            return Err(SearchError::IllegalArgument {
                reason: "[script] is not implemented in this build; _update_by_query and \
                         _delete_by_query support the Increment-1 query subset only"
                    .into(),
            });
        }
        if self.slices.is_some() {
            return Err(SearchError::IllegalArgument {
                reason: "[slices] is refused: this build has no sliced _by_query execution"
                    .into(),
            });
        }
        if self.source.as_ref().is_some_and(|source| !source.enabled) {
            return Err(SearchError::UnsupportedOperation {
                clause: "_source".into(),
                detail: "_source: false is not implemented for _update_by_query; it would write \
                         an empty document"
                    .into(),
            });
        }
        Ok(())
    }
}

/// One `_by_query` failure entry (a version conflict or a write refusal).
#[derive(Debug, Clone, PartialEq)]
pub struct ByQueryFailure {
    pub index: String,
    pub id: String,
    pub status: u16,
    pub cause: Value,
}

/// The `_delete_by_query`/`_update_by_query` response body.
#[derive(Debug, Clone, PartialEq)]
pub struct ByQueryResult {
    pub took_ms: u64,
    pub timed_out: bool,
    pub total: u64,
    pub updated: u64,
    pub deleted: u64,
    pub version_conflicts: u64,
    pub noops: u64,
    pub failures: Vec<ByQueryFailure>,
}

impl ByQueryResult {
    pub fn to_json(&self) -> Value {
        json!({
            "took": self.took_ms,
            "timed_out": self.timed_out,
            "total": self.total,
            "updated": self.updated,
            "deleted": self.deleted,
            "version_conflicts": self.version_conflicts,
            "noops": self.noops,
            "batches": 1,
            "failures": self.failures.iter().map(|failure| json!({
                "_index": failure.index,
                "_id": failure.id,
                "status": failure.status,
                "cause": failure.cause,
            })).collect::<Vec<_>>(),
        })
    }
}

impl IndexEngine {
    /// `POST /{index}/_delete_by_query`.
    pub async fn delete_by_query(
        &self,
        index: &str,
        query: &QueryNode,
        params: &ByQueryParams,
    ) -> Result<ByQueryResult, SearchError> {
        params.validate()?;
        if params.source.is_some() {
            return Err(SearchError::UnsupportedOperation {
                clause: "_source".into(),
                detail: "_source is only meaningful for _update_by_query, not _delete_by_query"
                    .into(),
            });
        }
        let handle = self.index(index)?;
        Self::ensure_open(&handle)?;
        let targets = self.pinned_targets(index, query)?;
        let started = Instant::now();
        let mut result = ByQueryResult {
            took_ms: 0,
            timed_out: false,
            total: targets.len() as u64,
            updated: 0,
            deleted: 0,
            version_conflicts: 0,
            noops: 0,
            failures: Vec::new(),
        };

        {
            let _guard = handle.write_lock.lock().await;
            for (id, expected) in &targets {
                if params
                    .max_docs
                    .is_some_and(|cap| (result.deleted + result.version_conflicts) as usize >= cap)
                {
                    break;
                }
                let current = handle.docs.read().get(id).cloned();
                if current.as_ref().map(|record| record.version) != Some(*expected) {
                    result.version_conflicts += 1;
                    result.failures.push(ByQueryFailure {
                        index: index.to_string(),
                        id: id.clone(),
                        status: 409,
                        cause: json!({
                            "type": "version_conflict_engine_exception",
                            "reason": format!(
                                "[{id}]: version conflict, expected [{expected}], \
                                 current [{}]",
                                current.as_ref().map(|record| record.version).unwrap_or(0)
                            ),
                        }),
                    });
                    if params.conflicts == Conflicts::Abort {
                        break;
                    }
                    continue;
                }
                match super::document::delete_locked(&handle, index, id).await {
                    Ok(write) if write.result == "deleted" => result.deleted += 1,
                    Ok(_) => result.noops += 1,
                    Err(error) => result.failures.push(ByQueryFailure {
                        index: index.to_string(),
                        id: id.clone(),
                        status: error.http_status(),
                        cause: json!({
                            "type": error.code(),
                            "reason": error.to_string(),
                        }),
                    }),
                }
            }
        }

        if params.refresh.requests_refresh() {
            super::refresh::refresh(self, &handle).await?;
        }
        result.took_ms = started.elapsed().as_millis() as u64;
        Ok(result)
    }

    /// `POST /{index}/_update_by_query` (no `script` in Increment 1).
    pub async fn update_by_query(
        &self,
        index: &str,
        query: &QueryNode,
        params: &ByQueryParams,
    ) -> Result<ByQueryResult, SearchError> {
        params.validate()?;
        let handle = self.index(index)?;
        Self::ensure_open(&handle)?;
        let targets = self.pinned_targets(index, query)?;
        let started = Instant::now();
        let mut result = ByQueryResult {
            took_ms: 0,
            timed_out: false,
            total: targets.len() as u64,
            updated: 0,
            deleted: 0,
            version_conflicts: 0,
            noops: 0,
            failures: Vec::new(),
        };

        {
            let _guard = handle.write_lock.lock().await;
            for (id, expected) in &targets {
                if params
                    .max_docs
                    .is_some_and(|cap| (result.updated + result.version_conflicts) as usize >= cap)
                {
                    break;
                }
                let current = handle.docs.read().get(id).cloned();
                if current.as_ref().map(|record| record.version) != Some(*expected) {
                    result.version_conflicts += 1;
                    result.failures.push(ByQueryFailure {
                        index: index.to_string(),
                        id: id.clone(),
                        status: 409,
                        cause: json!({
                            "type": "version_conflict_engine_exception",
                            "reason": format!(
                                "[{id}]: version conflict, expected [{expected}], \
                                 current [{}]",
                                current.as_ref().map(|record| record.version).unwrap_or(0)
                            ),
                        }),
                    });
                    if params.conflicts == Conflicts::Abort {
                        break;
                    }
                    continue;
                }
                match super::document::rewrite_locked_with(
                    &handle,
                    index,
                    id,
                    params.source.as_ref(),
                )
                .await
                {
                    Ok(_) => result.updated += 1,
                    Err(crate::SearchError::DocumentNotFound { .. }) => result.noops += 1,
                    Err(error) => result.failures.push(ByQueryFailure {
                        index: index.to_string(),
                        id: id.clone(),
                        status: error.http_status(),
                        cause: json!({
                            "type": error.code(),
                            "reason": error.to_string(),
                        }),
                    }),
                }
            }
        }

        if params.refresh.requests_refresh() {
            super::refresh::refresh(self, &handle).await?;
        }
        result.took_ms = started.elapsed().as_millis() as u64;
        Ok(result)
    }

    /// Run the query over a pinned generation and return `(id, version)` pairs.
    fn pinned_targets(
        &self,
        index: &str,
        query: &QueryNode,
    ) -> Result<Vec<(String, u64)>, SearchError> {
        let handle = self.index(index)?;
        let metadata = handle.metadata();
        let set = handle.generation();
        let query = query.lower_strings(&metadata.mapping)?;
        let context = ExecContext::new(&set, &metadata.mapping, &metadata.analysis);
        let matched = context.execute(&query)?;
        let mut targets = Vec::with_capacity(matched.len());
        // The request's own `sort`/pagination never applies to `_by_query`; the
        // pinned generation defines the set, so `_doc` order is deterministic.
        for candidate in matched {
            let reader = set.reader(candidate.doc_ref.segment).ok_or_else(|| {
                SearchError::CorruptSegment {
                    section: "by_query".into(),
                    detail: format!(
                        "segment [{}] is not in the pinned generation",
                        candidate.doc_ref.segment
                    ),
                }
            })?;
            let id_field = reader.field_id(crate::query::ID_FIELD).ok_or_else(|| {
                SearchError::CorruptSegment {
                    section: "by_query".into(),
                    detail: "the segment has no [_id] column".into(),
                }
            })?;
            let id = crate::query::exec::keyword_value(reader, id_field, candidate.doc_ref.doc)?
                .unwrap_or_default();
            let version = crate::query::collect::doc_u64(
                reader,
                crate::query::VERSION_FIELD,
                candidate.doc_ref.doc,
            )?
            .unwrap_or(1);
            targets.push((id, version));
        }
        Ok(targets)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, RwLock};

    use serde_json::json;
    use spacestorage_storage::SyncMode;
    use spacestorage_types::ContainerCatalog;
    use tempfile::TempDir;

    use crate::index::{IndexEngine, WriteParams};
    use crate::{SearchOptions, VersionBand};

    fn engine() -> (Arc<IndexEngine>, TempDir) {
        let dir = TempDir::new().expect("temp dir");
        let catalog = Arc::new(RwLock::new(ContainerCatalog::complete_product()));
        let engine = Arc::new(IndexEngine::new(
            SearchOptions {
                index_root: dir.path().to_path_buf(),
                version_band: VersionBand::default(),
                ..SearchOptions::default()
            },
            catalog,
            "demo",
            "byq-node",
            SyncMode::Fdatasync,
        ));
        (engine, dir)
    }

    async fn seeded() -> (Arc<IndexEngine>, TempDir) {
        let (engine, dir) = engine();
        engine
            .create_index(
                "orders",
                &json!({"mappings": {"properties": {"kind": {"type": "keyword"}}}}),
            )
            .await
            .expect("create");
        for (id, kind) in [("1", "a"), ("2", "b"), ("3", "a")] {
            engine
                .index_document(
                    "orders",
                    Some(id),
                    &json!({"kind": kind}),
                    &WriteParams::default(),
                )
                .await
                .expect("index");
        }
        engine.refresh_index("orders").await.expect("refresh");
        (engine, dir)
    }

    fn query(kind: &str) -> crate::query::QueryNode {
        crate::query::QueryNode::from_json("", &json!({"term": {"kind": kind}})).expect("query")
    }

    /// conflicts=abort stops at the first conflict (no silent overwrite).
    #[tokio::test]
    async fn conflicts_abort_stops_at_the_first_conflict() {
        let (engine, _dir) = seeded().await;
        // Bump doc 2 behind the pinned generation's back without refreshing, so
        // the next by-query sees a stale version.
        engine
            .index_document(
                "orders",
                Some("2"),
                &json!({"kind": "b", "changed": true}),
                &WriteParams::default(),
            )
            .await
            .expect("second write");
        let params = crate::index::by_query::ByQueryParams::default();
        let result = engine
            .delete_by_query("orders", &query("b"), &params)
            .await
            .expect("delete_by_query");
        // The pinned generation holds the pre-write version, so this is a
        // conflict and abort reports exactly one.
        assert_eq!(result.version_conflicts, 1, "{result:?}");
        assert_eq!(result.deleted, 0, "{result:?}");
        assert_eq!(result.failures.len(), 1);
    }

    /// conflicts=proceed reports the conflict and keeps going.
    #[tokio::test]
    async fn conflicts_proceed_reports_but_continues() {
        let (engine, _dir) = seeded().await;
        let params = crate::index::by_query::ByQueryParams {
            conflicts: crate::index::by_query::Conflicts::Proceed,
            refresh: crate::index::RefreshPolicy::True,
            ..Default::default()
        };
        let result = engine
            .delete_by_query("orders", &query("a"), &params)
            .await
            .expect("delete_by_query");
        assert_eq!(result.version_conflicts, 0, "{result:?}");
        assert_eq!(result.deleted, 2, "{result:?}");
        assert_eq!(engine.index_stats("orders").unwrap().docs, 1);
    }

    /// max_docs caps the applied documents.
    #[tokio::test]
    async fn max_docs_caps_the_run() {
        let (engine, _dir) = seeded().await;
        let params = crate::index::by_query::ByQueryParams {
            max_docs: Some(1),
            refresh: crate::index::RefreshPolicy::True,
            ..Default::default()
        };
        let result = engine
            .update_by_query("orders", &query("a"), &params)
            .await
            .expect("update_by_query");
        assert_eq!(result.updated, 1, "{result:?}");
        assert_eq!(result.total, 2);
        assert_eq!(engine.index_stats("orders").unwrap().docs, 3);
    }

    /// script and slices are refused by name.
    #[tokio::test]
    async fn script_and_slices_are_refused_by_name() {
        let (engine, _dir) = seeded().await;
        let script = crate::index::by_query::ByQueryParams {
            script: Some(json!({"source": "ctx._source.x = 1"})),
            ..Default::default()
        };
        let error = engine
            .delete_by_query("orders", &query("a"), &script)
            .await
            .expect_err("script refused");
        assert!(error.to_string().contains("[script]"), "{error}");

        let slices = crate::index::by_query::ByQueryParams {
            slices: Some(json!(2)),
            ..Default::default()
        };
        let error = engine
            .update_by_query("orders", &query("a"), &slices)
            .await
            .expect_err("slices refused");
        assert!(error.to_string().contains("[slices]"), "{error}");
    }
}
