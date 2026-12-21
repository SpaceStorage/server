//! Index metadata as `ContainerCatalog` rows (`T053a`;
//! `contracts/persistence-v1.md` §1.1).
//!
//! Create, mapping/settings update and alias mutation call
//! [`ContainerCatalog::put`]; the catalog's durable hooks persist the row for
//! `Persistent`/`Hybrid` containers. `meta.json` is written as a recovery aid
//! only: on open the catalog row is authoritative, and a generation mismatch
//! marks the shard `needs_reindex` instead of serving stale metadata.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use uuid::Uuid;

use spacestorage_types::L3Model;

use crate::error::SearchError;
use crate::store::blocking;
use crate::store::{recover_shard, ShardStore};

use super::document::read_doc_meta;
use super::{
    metadata_schema, DocRecord, IndexEngine, IndexHandle, IndexMetadata, ShardEntry, META_FILE,
    META_ROW_KEY,
};

/// Persist one index's metadata body and its `meta.json` mirror.
pub(crate) fn save_row(
    engine: &IndexEngine,
    container: Uuid,
    metadata: &IndexMetadata,
) -> Result<(), SearchError> {
    let bytes = serde_json::to_vec(&metadata.row_json()).map_err(|error| {
        SearchError::CorruptSegment {
            section: "metadata".into(),
            detail: error.to_string(),
        }
    })?;
    crate::catalog_projection::put_row(
        &mut engine
            .catalog
            .write()
            .unwrap_or_else(|poison| poison.into_inner()),
        container,
        META_ROW_KEY,
        bytes,
    )
    .map_err(super::map_type_error)?;
    let dir = engine.index_dir(container, metadata.uuid);
    blocking::create_dir_all("index_meta_dir", &dir).map_err(super::io_error)?;
    blocking::write_atomic(
        "index_meta_write",
        &dir.join(META_FILE),
        &metadata.row_json().to_string().into_bytes(),
    )
    .map_err(super::io_error)?;
    Ok(())
}

/// Load one container's metadata row (the source of truth).
pub(crate) fn load_row(
    engine: &IndexEngine,
    container: Uuid,
) -> Result<IndexMetadata, SearchError> {
    let bytes = {
        let guard = engine
            .catalog
            .read()
            .unwrap_or_else(|poison| poison.into_inner());
        match guard
            .get(container, META_ROW_KEY)
            .map_err(super::map_type_error)?
        {
            Some(bytes) => bytes.to_vec(),
            None => {
                // `meta.json` is a recovery aid when the catalog row has not been
                // replayed yet (for example an unclean exit right after create).
                let mirror = engine.index_dir(container, container).join(META_FILE);
                if !blocking::exists("index_meta_stat", &mirror) {
                    return Err(SearchError::CorruptSegment {
                        section: "metadata".into(),
                        detail: format!(
                            "container [{container}] has no [{META_ROW_KEY}] row; the index was deleted \
                             without its metadata"
                        ),
                    });
                }
                blocking::read_file("index_meta_read", &mirror).map_err(super::io_error)?
            }
        }
    };
    let value: serde_json::Value = serde_json::from_slice(&bytes).map_err(|error| {
        SearchError::CorruptSegment {
            section: "metadata".into(),
            detail: error.to_string(),
        }
    })?;
    let mut metadata = IndexMetadata::from_row_json(&value)?;
    let mirror = engine
        .index_dir(container, metadata.uuid)
        .join(META_FILE);
    if blocking::exists("index_meta_stat", &mirror) {
        let bytes = blocking::read_file("index_meta_read", &mirror).map_err(super::io_error)?;
        if let Ok(mirror) = serde_json::from_slice::<serde_json::Value>(&bytes) {
            let mirror_generation = mirror.get("generation").and_then(|v| v.as_u64());
            if mirror_generation != Some(metadata.generation) {
                // Catalog wins; the shard is marked for rebuild.
                metadata.needs_reindex = true;
            }
        }
    }
    Ok(metadata)
}

impl IndexEngine {
    /// Read every `search_index` container of this namespace and open its shard.
    ///
    /// `pub(crate)` on purpose: the node calls [`Self::load_open_indexes`], which
    /// is the only supported way in from outside the crate.
    pub(crate) async fn load_from_catalog(&self) -> Result<(), SearchError> {
        self.load_repositories()?;
        self.load_lifecycle()?;
        self.load_ingest()?;
        self.load_search_pipelines()?;
        self.load_transforms()?;
        self.load_scripts()?;
        self.load_cluster_settings()?;
        let containers: Vec<(Uuid, String)> = {
            let catalog = self
                .catalog
                .read()
                .unwrap_or_else(|poison| poison.into_inner());
            catalog
                .list()
                .filter(|container| {
                    container.model == L3Model::SearchIndex
                        && container.namespace.as_str() == self.namespace
                        && !container.name.as_str().starts_with(".os-")
                })
                .map(|container| (container.id, container.name.as_str().to_string()))
                .collect()
        };
        for (container, name) in containers {
            let metadata = load_row(self, container)?;
            let handle = self.open_handle(container, metadata).await?;
            self.indices.write().insert(name, handle);
        }
        Ok(())
    }

    /// Open every catalog-backed index of this namespace, for the node's
    /// post-restore step (`023` T064/T065).
    ///
    /// Idempotent: the index table is keyed by index name, so a second call
    /// re-derives the same handles from the same catalog rows and never
    /// duplicates an index. A failure is returned, never swallowed — the node
    /// fails startup rather than advertising ready with unsearchable indexes.
    pub async fn load_open_indexes(&self) -> Result<(), SearchError> {
        self.load_from_catalog().await
    }

    pub(crate) async fn open_handle(
        &self,
        container: Uuid,
        metadata: IndexMetadata,
    ) -> Result<Arc<IndexHandle>, SearchError> {
        let shard_count = metadata.settings.number_of_shards.max(1);
        let tsds_marker = crate::timeseries::tsds::TsdsDescriptor::from_metadata(&metadata)?
            .map(|descriptor| descriptor.generation_marker());
        let mut shards = Vec::with_capacity(shard_count as usize);
        let mut docs = BTreeMap::new();
        let mut next_seq_no = 0u64;
        let mut primary_term = 1u64;
        for shard_id in 0..shard_count {
            let paths = self.shard_paths(container, metadata.uuid, shard_id);
            paths.create_dirs().map_err(super::store_error)?;
            let (store, recovery) =
                if blocking::exists("manifest_stat", &paths.manifest_path()) {
                    let recovered = recover_shard(
                        paths.clone(),
                        metadata.uuid,
                        shard_id,
                        self.sync,
                        &self.node_id,
                    )
                    .await
                    .map_err(super::store_error)?;
                    (Arc::new(recovered.store), Some(recovered.report))
                } else {
                    (
                        Arc::new(
                            ShardStore::create(
                                paths.clone(),
                                metadata.uuid,
                                shard_id,
                                self.sync,
                                &self.node_id,
                            )
                            .await
                            .map_err(super::store_error)?,
                        ),
                        None,
                    )
                };
            // The marker resolves the same backing index after a reopen; an
            // ordinary shard keeps `None`, so its manifest bytes are unchanged.
            store
                .set_tsds_marker(tsds_marker.clone())
                .map_err(super::store_error)?;
            let (shard_docs, shard_next, shard_term) =
                rebuild_table(&paths, metadata.uuid, &store, shard_id)?;
            docs.extend(shard_docs);
            next_seq_no = next_seq_no.max(shard_next);
            primary_term = primary_term.max(shard_term);
            shards.push(ShardEntry {
                shard_id,
                store,
                recovery,
            });
        }

        let handle = Arc::new(IndexHandle {
            metadata: parking_lot::RwLock::new(metadata),
            shards,
            docs: parking_lot::RwLock::new(docs),
            next_seq_no: std::sync::atomic::AtomicU64::new(next_seq_no),
            primary_term: std::sync::atomic::AtomicU64::new(primary_term),
            write_lock: tokio::sync::Mutex::new(()),
        });
        // Publish any WAL tail that was not yet in a segment, so a document
        // acked before a crash is visible after recovery.
        super::refresh::refresh(self, &handle).await?;
        Ok(handle)
    }
}

/// Rebuild the in-memory table from the published segments and then the WAL.
pub(crate) fn rebuild_table(
    paths: &crate::store::ShardPaths,
    index_uuid: Uuid,
    shard: &ShardStore,
    shard_id: u32,
) -> Result<(BTreeMap<String, DocRecord>, u64, u64), SearchError> {
    let mut docs = BTreeMap::new();
    let set = shard.pin();
    for reader in &set.segments {
        for doc in 0..reader.max_doc() {
            if !set.is_live(reader.segment_id(), doc) {
                continue;
            }
            let Some(id) = crate::query::exec::keyword_value(
                reader,
                reader.field_id(crate::query::ID_FIELD).unwrap_or(0),
                doc,
            )? else {
                continue;
            };
            let source = reader.stored_doc(doc)?.unwrap_or_default();
            let (version, seq_no, primary_term) = read_doc_meta(reader, doc)?;
            docs.insert(
                id,
                DocRecord {
                    source,
                    version,
                    seq_no,
                    primary_term,
                    shard: shard_id,
                },
            );
        }
    }

    let state = crate::store::recovery::read_wal_state(paths, index_uuid)
        .map_err(super::store_error)?;
    for op in &state.ops {
        if op.txn.op == crate::store::SearchOp::Delete {
            docs.remove(&op.txn.doc_id);
        } else if let Some(source) = &op.txn.source {
            docs.insert(
                op.txn.doc_id.clone(),
                DocRecord {
                    source: source.clone(),
                    version: op.txn.version_field,
                    seq_no: op.txn.seq_no,
                    primary_term: op.txn.primary_term,
                    shard: shard_id,
                },
            );
        }
    }
    let next_seq_no = state
        .ops
        .iter()
        .map(|op| op.txn.seq_no)
        .max()
        .map(|seq| seq.saturating_add(1))
        .unwrap_or(0);
    let primary_term = state.primary_term.max(1);
    Ok((docs, next_seq_no, primary_term))
}

/// Remove the recovery mirror and every shard file of an index.
pub(crate) fn remove_index_data(
    engine: &IndexEngine,
    container: Uuid,
    uuid: Uuid,
    shard_count: u32,
) -> Result<(), SearchError> {
    for shard_id in 0..shard_count.max(1) {
        let paths = engine.shard_paths(container, uuid, shard_id);
        remove_tree(&paths.shard_dir)?;
    }
    let index_dir = engine.index_dir(container, uuid);
    let mirror = index_dir.join(META_FILE);
    if blocking::exists("index_meta_stat", &mirror) {
        blocking::remove_file("index_meta_remove", &mirror).map_err(super::io_error)?;
    }
    let root = engine.options.index_root.clone();
    prune_empty_dirs(&index_dir, &root)?;
    Ok(())
}

/// Remove now-empty ancestors of a deleted index, stopping at the index root.
fn prune_empty_dirs(dir: &Path, root: &Path) -> Result<(), SearchError> {
    let mut current = dir.to_path_buf();
    while current.starts_with(root) && current != root {
        let entries = blocking::read_dir("remove_prune", &current).map_err(super::io_error)?;
        if !entries.is_empty() {
            break;
        }
        blocking::remove_dir("remove_prune", &current).map_err(super::io_error)?;
        match current.parent() {
            Some(parent) if parent.starts_with(root) && parent != root => {
                current = parent.to_path_buf();
            }
            _ => break,
        }
    }
    Ok(())
}

fn remove_tree(dir: &Path) -> Result<(), SearchError> {
    if !blocking::exists("remove_stat", dir) {
        return Ok(());
    }
    for path in blocking::read_dir("remove_dir", dir).map_err(super::io_error)? {
        if path.is_dir() {
            remove_tree(&path)?;
        } else {
            blocking::remove_file("remove_file", &path).map_err(super::io_error)?;
        }
    }
    blocking::remove_dir("remove_dir", dir).map_err(super::io_error)?;
    Ok(())
}

/// A tiny helper used by tests: the metadata schema exists and is valid.
pub fn schema_is_present() -> bool {
    !metadata_schema().fields.is_empty()
}
