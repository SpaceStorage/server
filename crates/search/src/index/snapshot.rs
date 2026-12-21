//! Repository registry and snapshot orchestration (`T121`/`T122`;
//! FR-OS-1314; FR-OS-1718; `contracts/persistence-v1.md` §8).
//!
//! Repository definitions are registry rows in the reserved `.os-repositories`
//! metadata container (never a search index, excluded from
//! `load_from_catalog`), exactly like templates. A snapshot captures each
//! selected index's committed segment set through
//! [`crate::store::snapshot`]; the route layer only parses parameters.
//!
//! Restore is a real read-back: every checksum is verified, every segment's
//! `SGF1` footer is opened, the in-memory table is rebuilt from the restored
//! segments, and a `match_all` count through the query engine must equal the
//! captured document count before the response reports success.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::Ordering;
use std::sync::Arc;

use regex::Regex;
use serde_json::{json, Map, Value};
use uuid::Uuid;

use crate::error::SearchError;
use crate::store::blocking;
use crate::store::repository::{self, Repository};
use crate::store::snapshot::{
    self, SnapshotIndexSource, SnapshotShardSource,
};
use crate::store::StoreError;

use super::resolve::{ExpandOptions, ExpandWildcards};
use super::{IndexEngine, IndexHandle, IndexState};

/// The reserved metadata container that carries repository definitions.
pub const REPOSITORY_CONTAINER: &str = ".os-repositories";
/// Row-key prefix inside the metadata container.
const REPOSITORY_PREFIX: &str = "repository/";

/// Map a store refusal onto the engine taxonomy.
fn snapshot_error(error: StoreError) -> SearchError {
    match error {
        StoreError::UnsupportedOperation { clause, detail } => {
            SearchError::UnsupportedOperation { clause, detail }
        }
        StoreError::Store { detail } => SearchError::IllegalArgument { reason: detail },
        other => SearchError::CorruptSegment {
            section: "snapshot".into(),
            detail: other.to_string(),
        },
    }
}

fn blocking_error(error: blocking::BlockingError) -> SearchError {
    SearchError::CorruptSegment {
        section: "snapshot".into(),
        detail: error.to_string(),
    }
}

impl IndexEngine {
    // -----------------------------------------------------------------------
    // Repository registry (`.os-repositories`)
    // -----------------------------------------------------------------------

    fn repository_container_id(&self) -> Result<Uuid, SearchError> {
        let name = REPOSITORY_CONTAINER;
        if let Ok(container) = self
            .catalog
            .read()
            .unwrap_or_else(|poison| poison.into_inner())
            .describe(&self.namespace, name)
        {
            return Ok(container.id);
        }
        let mut catalog = self
            .catalog
            .write()
            .unwrap_or_else(|poison| poison.into_inner());
        match catalog.create_from_definition(&self.namespace, name, &super::definition()) {
            Ok(id) => Ok(id),
            Err(spacestorage_types::TypeError::AlreadyExists) => catalog
                .describe(&self.namespace, name)
                .map(|container| container.id)
                .map_err(|error| SearchError::IllegalArgument {
                    reason: format!("repository container [{name}] is unavailable: {error}"),
                }),
            Err(error) => Err(SearchError::IllegalArgument {
                reason: format!("catalog refused repository container [{name}]: {error}"),
            }),
        }
    }

    fn put_repository_row(&self, name: &str, body: &Value) -> Result<(), SearchError> {
        let container = self.repository_container_id()?;
        let bytes = serde_json::to_vec(body).map_err(|error| SearchError::CorruptSegment {
            section: "repository".into(),
            detail: error.to_string(),
        })?;
        let key = format!("{REPOSITORY_PREFIX}{name}");
        crate::catalog_projection::put_row(
            &mut self
                .catalog
                .write()
                .unwrap_or_else(|poison| poison.into_inner()),
            container,
            &key,
            bytes,
        )
        .map_err(super::map_type_error)
    }

    fn repository_rows(&self) -> Result<Vec<(String, Value)>, SearchError> {
        let container = match self
            .catalog
            .read()
            .unwrap_or_else(|poison| poison.into_inner())
            .describe(&self.namespace, REPOSITORY_CONTAINER)
        {
            Ok(container) => container.id,
            Err(spacestorage_types::TypeError::NotFound) => return Ok(Vec::new()),
            Err(error) => {
                return Err(SearchError::IllegalArgument {
                    reason: format!("repository container lookup failed: {error}"),
                })
            }
        };
        let rows: Vec<(String, Vec<u8>)> = {
            let catalog = self
                .catalog
                .read()
                .unwrap_or_else(|poison| poison.into_inner());
            let mut rows = Vec::new();
            for key in catalog.keys(container).map_err(super::map_type_error)? {
                if let Some(name) = key.strip_prefix(REPOSITORY_PREFIX) {
                    if let Some(bytes) = catalog.get(container, &key).map_err(super::map_type_error)? {
                        rows.push((name.to_string(), bytes.to_vec()));
                    }
                }
            }
            rows
        };
        rows.into_iter()
            .map(|(name, bytes)| {
                serde_json::from_slice(&bytes)
                    .map(|body| (name, body))
                    .map_err(|error| SearchError::CorruptSegment {
                        section: "repository".into(),
                        detail: error.to_string(),
                    })
            })
            .collect()
    }

    fn delete_repository_row(&self, name: &str) -> Result<bool, SearchError> {
        let container = self.repository_container_id()?;
        let key = format!("{REPOSITORY_PREFIX}{name}");
        crate::catalog_projection::delete_row(
            &mut self
                .catalog
                .write()
                .unwrap_or_else(|poison| poison.into_inner()),
            container,
            &key,
        )
        .map_err(super::map_type_error)
    }

    /// Load every registered repository into the in-memory registry.
    ///
    /// Called by [`Self::load_from_catalog`] before any index is opened, so a
    /// snapshot taken before a restart can be listed and restored after it.
    pub(crate) fn load_repositories(&self) -> Result<(), SearchError> {
        let mut registry = BTreeMap::new();
        for (name, body) in self.repository_rows()? {
            let resolved = repository::resolve(&name, &body, self.index_root())
                .map_err(snapshot_error)?;
            registry.insert(name, resolved);
        }
        *self.repositories.write() = registry;
        Ok(())
    }

    /// One registered repository.
    pub fn repository(&self, name: &str) -> Result<Repository, SearchError> {
        self.repositories
            .read()
            .get(name)
            .cloned()
            .ok_or_else(|| SearchError::ResourceNotFound {
                kind: "repository".into(),
                name: name.to_string(),
            })
    }

    /// `PUT _snapshot/{repo}`: register and verify a repository.
    pub async fn put_repository(&self, name: &str, body: &Value) -> Result<Value, SearchError> {
        let resolved =
            repository::resolve(name, body, self.index_root()).map_err(snapshot_error)?;
        let probe = resolved.clone();
        blocking::offload_result("snapshot_repository_verify", move || {
            repository::verify_writable(&probe)
        })
        .await
        .map_err(blocking_error)?
        .map_err(snapshot_error)?;
        self.put_repository_row(name, body)?;
        self.repositories.write().insert(name.to_string(), resolved);
        Ok(json!({ "acknowledged": true }))
    }

    /// `GET _snapshot/{repo}` and `GET _snapshot`.
    pub fn repositories_json(&self, name: Option<&str>) -> Result<Value, SearchError> {
        let registry = self.repositories.read();
        let mut body = Map::new();
        match name {
            Some(name) => {
                let repository = registry
                    .get(name)
                    .ok_or_else(|| SearchError::ResourceNotFound {
                        kind: "repository".into(),
                        name: name.to_string(),
                    })?;
                body.insert(
                    name.to_string(),
                    repository::definition_json(repository),
                );
            }
            None => {
                for (name, repository) in registry.iter() {
                    body.insert(
                        name.clone(),
                        repository::definition_json(repository),
                    );
                }
            }
        }
        Ok(Value::Object(body))
    }

    /// `POST _snapshot/{repo}/_verify`: re-run the writability probe (`T244`).
    pub async fn verify_repository(&self, name: &str) -> Result<Value, SearchError> {
        let repository = self.repository(name)?;
        let probe = repository.clone();
        blocking::offload_result("snapshot_repository_verify", move || {
            repository::verify_writable(&probe)
        })
        .await
        .map_err(blocking_error)?
        .map_err(snapshot_error)?;
        Ok(json!({
            "nodes": {
                self.node_id(): { "name": self.node_id() },
            },
        }))
    }

    /// `DELETE _snapshot/{repo}`: remove the definition, never the data.
    pub fn delete_repository(&self, name: &str) -> Result<Value, SearchError> {
        self.repository(name)?;
        self.delete_repository_row(name)?;
        self.repositories.write().remove(name);
        Ok(json!({ "acknowledged": true }))
    }

    // -----------------------------------------------------------------------
    // Snapshots
    // -----------------------------------------------------------------------

    fn selected_names(&self, expressions: Option<&[String]>) -> Result<Vec<String>, SearchError> {
        let Some(expressions) = expressions else {
            return Ok(self
                .index_names()
                .into_iter()
                .filter(|name| {
                    self.index(name)
                        .map(|handle| handle.metadata().state == IndexState::Open)
                        .unwrap_or(false)
                })
                .collect());
        };
        let mut selected = BTreeSet::new();
        for expression in expressions {
            let names = self.resolve_names(
                expression,
                ExpandOptions {
                    expand_wildcards: ExpandWildcards::OPEN,
                    ignore_unavailable: false,
                    allow_no_indices: false,
                },
            )?;
            selected.extend(names);
        }
        if selected.is_empty() {
            return Err(SearchError::IllegalArgument {
                reason: "the snapshot names no open index".into(),
            });
        }
        Ok(selected.into_iter().collect())
    }

    /// `PUT _snapshot/{repo}/{snap}`.
    pub async fn create_snapshot(
        &self,
        repository: &str,
        name: &str,
        indices: Option<&[String]>,
    ) -> Result<Value, SearchError> {
        let repo = self.repository(repository)?;
        repository::validate_snapshot_name(name).map_err(snapshot_error)?;
        if snapshot::read(&repo, name)
            .map_err(snapshot_error)?
            .is_some()
        {
            return Err(SearchError::ResourceAlreadyExists {
                kind: "snapshot".into(),
                name: name.to_string(),
            });
        }
        let names = self.selected_names(indices)?;
        let handles: Vec<Arc<IndexHandle>> = names
            .iter()
            .map(|name| self.index(name))
            .collect::<Result<_, _>>()?;
        // One consistent capture: hold every selected index's write lock so a
        // refresh/forcemerge cannot swap a generation between manifest and
        // segment copy. The guards are async and held across the offload.
        let mut guards = Vec::with_capacity(handles.len());
        for handle in &handles {
            guards.push(handle.write_lock.lock().await);
        }
        let mut sources = Vec::with_capacity(handles.len());
        for handle in &handles {
            let metadata = handle.metadata();
            let shards: Vec<SnapshotShardSource> = handle
                .shard_table()
                .iter()
                .map(|entry| SnapshotShardSource {
                    shard_id: entry.shard_id,
                    paths: entry.store.paths().clone(),
                    manifest: entry.store.manifest(),
                    live_docs: entry.store.pin().num_docs(),
                })
                .collect();
            sources.push(SnapshotIndexSource {
                name: metadata.name.clone(),
                uuid: metadata.uuid,
                create_body: metadata.public_json(),
                shards,
            });
        }
        let version = self.options.version_band.number.clone();
        let snapshot_name = name.to_string();
        let created = blocking::offload_result("snapshot_create", move || {
            snapshot::capture(&repo, &snapshot_name, &sources, &version)
        })
        .await
        .map_err(blocking_error)?
        .map_err(snapshot_error)?;
        drop(guards);
        Ok(json!({ "snapshot": created.to_json() }))
    }

    /// `GET _snapshot/{repo}/{snap}` and `GET _snapshot/{repo}/_all`.
    pub fn snapshot_json(&self, repository: &str, name: Option<&str>) -> Result<Value, SearchError> {
        let repo = self.repository(repository)?;
        match name {
            Some("_all") | Some("_current") | None => {
                let snapshots: Vec<Value> = snapshot::list(&repo)
                    .map_err(snapshot_error)?
                    .iter()
                    .map(|manifest| manifest.to_json())
                    .collect();
                Ok(json!({ "snapshots": snapshots }))
            }
            Some(name) => {
                let manifest = snapshot::read(&repo, name)
                    .map_err(snapshot_error)?
                    .ok_or_else(|| SearchError::ResourceNotFound {
                        kind: "snapshot".into(),
                        name: name.to_string(),
                    })?;
                Ok(json!({ "snapshots": [manifest.to_json()] }))
            }
        }
    }

    /// `DELETE _snapshot/{repo}/{snap}`.
    pub fn delete_snapshot(&self, repository: &str, name: &str) -> Result<Value, SearchError> {
        let repo = self.repository(repository)?;
        repository::validate_snapshot_name(name).map_err(snapshot_error)?;
        let existed = snapshot::delete(&repo, name).map_err(snapshot_error)?;
        if !existed {
            return Err(SearchError::ResourceNotFound {
                kind: "snapshot".into(),
                name: name.to_string(),
            });
        }
        Ok(json!({ "acknowledged": true }))
    }

    /// `POST _snapshot/{repo}/{snap}/_restore`.
    ///
    /// Honours `indices`, `rename_pattern`/`rename_replacement`, `partial` and
    /// `wait_for_completion`; `include_global_state: true` is refused by name
    /// because this build captures index data only.
    pub async fn restore_snapshot(
        &self,
        repository: &str,
        name: &str,
        request: &Value,
    ) -> Result<Value, SearchError> {
        let repo = self.repository(repository)?;
        let manifest = snapshot::read(&repo, name)
            .map_err(snapshot_error)?
            .ok_or_else(|| SearchError::ResourceNotFound {
                kind: "snapshot".into(),
                name: name.to_string(),
            })?;
        let object = match request {
            Value::Null => Map::new(),
            Value::Object(map) => map.clone(),
            other => {
                return Err(SearchError::IllegalArgument {
                    reason: format!("restore body must be an object, got {other}"),
                })
            }
        };
        if object
            .get("include_global_state")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            return Err(SearchError::UnsupportedOperation {
                clause: "include_global_state".into(),
                detail: "this build snapshots index segments and metadata only; there is no \
                         cluster state to restore"
                    .into(),
            });
        }
        let partial = object
            .get("partial")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let selections: Option<Vec<String>> = match object.get("indices") {
            None | Some(Value::Null) => None,
            Some(Value::String(expression)) => Some(
                expression
                    .split(',')
                    .map(str::trim)
                    .filter(|token| !token.is_empty())
                    .map(str::to_string)
                    .collect(),
            ),
            Some(Value::Array(values)) => Some(
                values
                    .iter()
                    .map(|value| {
                        value
                            .as_str()
                            .map(str::to_string)
                            .ok_or_else(|| SearchError::IllegalArgument {
                                reason: "[indices] entries must be strings".into(),
                            })
                    })
                    .collect::<Result<_, _>>()?,
            ),
            Some(other) => {
                return Err(SearchError::IllegalArgument {
                    reason: format!("[indices] must be a string or an array, got {other}"),
                })
            }
        };
        let rename = match object.get("rename_pattern").and_then(Value::as_str) {
            Some(pattern) => Some((
                Regex::new(pattern).map_err(|error| SearchError::IllegalArgument {
                    reason: format!("[rename_pattern] is not a valid regex: {error}"),
                })?,
                object
                    .get("rename_replacement")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
            )),
            None => None,
        };

        let selected: Vec<&snapshot::SnapshotIndex> = match &selections {
            None => manifest.indices.iter().collect(),
            Some(expressions) => manifest
                .indices
                .iter()
                .filter(|index| {
                    expressions
                        .iter()
                        .any(|expression| super::resolve::glob_matches(expression, &index.name))
                })
                .collect(),
        };
        if selected.is_empty() {
            return Err(SearchError::IllegalArgument {
                reason: "the restore selects no index present in the snapshot".into(),
            });
        }

        let mut restored = Vec::new();
        let mut failures = Vec::new();
        let mut created_names: Vec<String> = Vec::new();
        for source in selected {
            let target = match &rename {
                Some((pattern, replacement)) => pattern
                    .replace_all(&source.name, replacement.as_str())
                    .into_owned(),
                None => source.name.clone(),
            };
            match self.restore_one(&repo, name, source, &target).await {
                Ok(report) => {
                    created_names.push(target.clone());
                    restored.push(report);
                }
                Err(error) => {
                    if !partial {
                        for created in &created_names {
                            let _ = self.delete_index(created);
                        }
                        return Err(error);
                    }
                    failures.push(json!({
                        "index": target,
                        "reason": error.to_string(),
                    }));
                }
            }
        }
        Ok(json!({
            "accepted": true,
            "restored": restored,
            "failures": failures,
        }))
    }

    async fn restore_one(
        &self,
        repo: &Repository,
        snapshot_name: &str,
        source: &snapshot::SnapshotIndex,
        target: &str,
    ) -> Result<Value, SearchError> {
        let created = self
            .create_index_from_snapshot(target, &source.create_body)
            .await?;
        let handle = self.index(target)?;
        let mut docs = BTreeMap::new();
        let mut next_seq_no = 0u64;
        let mut primary_term = 1u64;
        let mut segments = 0u64;
        let mut bytes = 0u64;
        let snapshot_root = repo.snapshot_dir(snapshot_name);
        let snapshot_index_uuid = source.uuid;
        for shard in &source.shards {
            let entry = handle
                .shard_table()
                .iter()
                .find(|entry| entry.shard_id == shard.shard_id)
                .ok_or_else(|| SearchError::ShardUnavailable {
                    shard: shard.shard_id,
                })?;
            let store = Arc::clone(&entry.store);
            let paths = store.paths().clone();
            let copy_paths = paths.clone();
            let root = snapshot_root.clone();
            let shard_copy = shard.clone();
            let set = blocking::offload_result("snapshot_restore_copy", move || {
                snapshot::restore_shard(&root, &shard_copy, snapshot_index_uuid, &copy_paths)
            })
            .await
            .map_err(blocking_error)?
            .map_err(snapshot_error)?;
            let checkpoint = shard.local_checkpoint;
            let term = shard.primary_term.max(1);
            let commit_store = Arc::clone(&store);
            blocking::offload_result("snapshot_restore_commit", move || {
                commit_store.commit_generation(set, checkpoint, term)
            })
            .await
            .map_err(blocking_error)?
            .map_err(snapshot_error)?;
            let (shard_docs, shard_next, shard_term) = super::metadata::rebuild_table(
                &paths,
                created.uuid,
                &store,
                shard.shard_id,
            )?;
            docs.extend(shard_docs);
            next_seq_no = next_seq_no.max(shard_next);
            primary_term = primary_term.max(shard_term);
            segments += shard.segments.len() as u64;
            bytes += shard.bytes;
        }
        *handle.docs.write() = docs;
        handle.next_seq_no.store(next_seq_no, Ordering::SeqCst);
        handle.primary_term.store(primary_term, Ordering::SeqCst);
        let expected: u64 = source.shards.iter().map(|shard| u64::from(shard.docs)).sum();
        let counted = self.count(target, &crate::query::SearchRequest::default())?;
        if counted != expected {
            return Err(SearchError::CorruptSegment {
                section: "snapshot".into(),
                detail: format!(
                    "restored index [{target}] reads {counted} documents but the snapshot captured \
                     {expected}"
                ),
            });
        }
        Ok(json!({
            "index": target,
            "shards": source.shards.len(),
            "segments": segments,
            "documents": counted,
            "captured_bytes": bytes,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::{RefreshPolicy, WriteParams};
    use crate::SearchOptions;
    use serde_json::json;
    use spacestorage_storage::SyncMode;
    use spacestorage_types::ContainerCatalog;
    use std::sync::RwLock;
    use tempfile::TempDir;

    async fn engine(dir: &TempDir) -> IndexEngine {
        IndexEngine::open(
            SearchOptions::rooted_at(dir.path()),
            Arc::new(RwLock::new(ContainerCatalog::complete_product())),
            "testns",
            "node-1",
            SyncMode::Fdatasync,
        )
        .await
        .expect("engine opens")
    }

    fn write_params() -> WriteParams {
        WriteParams {
            refresh: RefreshPolicy::True,
            ..WriteParams::default()
        }
    }

    #[tokio::test]
    async fn a_snapshot_round_trips_documents_mapping_and_settings() {
        let dir = TempDir::new().unwrap();
        let engine = engine(&dir).await;
        engine
            .create_index(
                "orders",
                &json!({
                    "settings": {"number_of_shards": 1},
                    "mappings": {"properties": {"title": {"type": "text"}, "n": {"type": "long"}}},
                    "aliases": {"orders_live": {}}
                }),
            )
            .await
            .unwrap();
        for id in 0..3 {
            engine
                .index_document(
                    "orders",
                    Some(&id.to_string()),
                    &json!({"title": format!("order {id}"), "n": id}),
                    &write_params(),
                )
                .await
                .unwrap();
        }
        engine
            .delete_document("orders", "2", &write_params())
            .await
            .unwrap();

        let location = dir.path().join("snapshots");
        engine
            .put_repository(
                "primary",
                &json!({"type": "fs", "settings": {"location": location.to_str().unwrap()}}),
            )
            .await
            .unwrap();
        let created = engine
            .create_snapshot("primary", "snap-1", None)
            .await
            .unwrap();
        assert_eq!(created["snapshot"]["state"], "SUCCESS");
        assert_eq!(created["snapshot"]["indices"][0], "orders");
        assert_eq!(created["snapshot"]["shards"]["total"], 1);

        let info = engine.snapshot_json("primary", Some("snap-1")).unwrap();
        assert_eq!(info["snapshots"][0]["snapshot"], "snap-1");
        assert_eq!(info["snapshots"][0]["indices"][0], "orders");
        assert_eq!(
            engine.snapshot_json("primary", Some("_all")).unwrap()["snapshots"]
                .as_array()
                .unwrap()
                .len(),
            1
        );

        let restored = engine
            .restore_snapshot(
                "primary",
                "snap-1",
                &json!({
                    "indices": ["orders"],
                    "rename_pattern": "^orders$",
                    "rename_replacement": "orders_restored"
                }),
            )
            .await
            .unwrap();
        assert_eq!(restored["accepted"], true);
        assert_eq!(restored["restored"][0]["documents"], 2);
        assert_eq!(restored["failures"].as_array().unwrap().len(), 0);

        let body = engine.get_index("orders_restored").unwrap();
        assert_eq!(body["settings"]["index"]["number_of_shards"], 1);
        assert_eq!(body["mappings"]["properties"]["title"]["type"], "text");
        assert_eq!(body["mappings"]["properties"]["n"]["type"], "long");
        assert_eq!(
            engine
                .count("orders_restored", &crate::query::SearchRequest::default())
                .unwrap(),
            2
        );
        let request = crate::query::parse_search_request(
            "",
            &json!({"query": {"match": {"title": "order"}}, "size": 10}),
        )
        .unwrap();
        let response = engine.search("orders_restored", &request).unwrap();
        assert_eq!(response.total.value, 2);

        // Restoring over a live name is refused, never silently overwritten.
        let error = engine
            .restore_snapshot("primary", "snap-1", &json!({"indices": ["orders"]}))
            .await
            .unwrap_err();
        assert_eq!(error.code(), "resource_already_exists_exception");

        // No cluster state is captured; an explicit request is refused by name.
        let error = engine
            .restore_snapshot(
                "primary",
                "snap-1",
                &json!({"include_global_state": true}),
            )
            .await
            .unwrap_err();
        assert_eq!(error.code(), "unsupported_operation");
        assert!(error.to_string().contains("include_global_state"));

        // S3 is refused by name with the missing 019 seam.
        let error = engine
            .put_repository("bucket", &json!({"type": "s3", "settings": {"location": "b"}}))
            .await
            .unwrap_err();
        assert_eq!(error.code(), "unsupported_operation");
        assert!(error.to_string().contains("019"), "{error}");

        engine.delete_snapshot("primary", "snap-1").unwrap();
        let error = engine
            .snapshot_json("primary", Some("snap-1"))
            .unwrap_err();
        assert_eq!(error.code(), "resource_not_found_exception");
        engine.delete_repository("primary").unwrap();
        assert!(engine.repository("primary").is_err());
    }

    #[tokio::test]
    async fn repositories_survive_a_reopen_from_the_catalog() {
        let dir = TempDir::new().unwrap();
        let catalog = Arc::new(RwLock::new(ContainerCatalog::complete_product()));
        let engine = IndexEngine::open(
            SearchOptions::rooted_at(dir.path()),
            Arc::clone(&catalog),
            "testns",
            "node-1",
            SyncMode::Fdatasync,
        )
        .await
        .unwrap();
        engine
            .put_repository(
                "primary",
                &json!({"type": "fs", "settings": {"location": "snapshots"}}),
            )
            .await
            .unwrap();
        drop(engine);
        let reopened = IndexEngine::open(
            SearchOptions::rooted_at(dir.path()),
            catalog,
            "testns",
            "node-1",
            SyncMode::Fdatasync,
        )
        .await
        .unwrap();
        let body = reopened.repositories_json(Some("primary")).unwrap();
        assert_eq!(body["primary"]["type"], "fs");
        assert_eq!(body["primary"]["settings"]["location"], "snapshots");
    }
}
