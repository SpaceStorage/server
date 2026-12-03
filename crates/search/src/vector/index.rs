//! The `020` engine projection (`T131`/`T132`/`T133`; `FR-OS-801`…`FR-OS-807`).
//!
//! One [`VectorProjection`] per `(index, field)` owns a native
//! [`VectorEngine`] collection whose point id is the document `_id`. The
//! collection is rebuilt whenever the pinned [`SegmentSet`] generation changes:
//! the old collection is dropped (never left behind) and re-created from the
//! `VECTOR` section, so the native graph is exactly the published generation —
//! no incremental state to drift, and no second vector store.
//!
//! Everything CPU-bound (drop/create/upsert) runs inside
//! `tokio::task::spawn_blocking`; the graph build is
//! [`VectorEngine::rebuild_index`], which already runs on the engine's blocking
//! seam. No `parking_lot` guard is held across an `.await`.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use parking_lot::Mutex;
use spacestorage_vector::{
    CollectionSpec, PointInput, SearchRequest as VectorSearchRequest, VectorEngine,
};
use uuid::Uuid;

use crate::error::SearchError;
use crate::query::exec::{keyword_value, DocRef, ExecContext};
use crate::store::SegmentSet;

use super::field::VectorFieldSpec;
use super::filter::{matching_docs, native_filter};
use super::query::KnnClause;
use super::score::{project, radius_distance};

/// The bidirectional `_id <-> DocRef` map of one built generation.
///
/// A projection point id is the document `_id` (unique among live documents),
/// so a hit is mapped back to the exact segment and doc the generation
/// published.
#[derive(Debug, Clone, Default)]
pub struct DocIndex {
    by_id: HashMap<String, DocRef>,
    ids: HashMap<(Uuid, u32), String>,
}

impl DocIndex {
    fn from_points(points: impl IntoIterator<Item = (String, DocRef, Vec<f32>)>) -> Self {
        let mut by_id = HashMap::new();
        let mut ids = HashMap::new();
        for (id, doc_ref, _) in points {
            by_id.insert(id.clone(), doc_ref);
            ids.insert((doc_ref.segment, doc_ref.doc), id);
        }
        Self { by_id, ids }
    }

    /// The generation document a projection point id names.
    pub fn doc(&self, id: &str) -> Option<DocRef> {
        self.by_id.get(id).copied()
    }

    /// The `_id` of a generation document.
    pub fn id(&self, doc_ref: DocRef) -> Option<&str> {
        self.ids.get(&(doc_ref.segment, doc_ref.doc)).map(String::as_str)
    }

    pub fn len(&self) -> usize {
        self.by_id.len()
    }

    pub fn is_empty(&self) -> bool {
        self.by_id.is_empty()
    }
}

/// One field's native collection over the published generation.
pub struct VectorProjection {
    engine: Arc<VectorEngine>,
    namespace: String,
    collection: String,
    /// The generation the collection currently holds, with its id map.
    built: Mutex<Option<(u64, Arc<DocIndex>)>>,
    /// Serialises rebuilds of this field without holding a sync guard across an
    /// await.
    build_lock: tokio::sync::Mutex<()>,
}

impl std::fmt::Debug for VectorProjection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VectorProjection")
            .field("collection", &self.collection)
            .field("built", &self.built.lock().as_ref().map(|(generation, _)| *generation))
            .finish()
    }
}

impl VectorProjection {
    pub fn new(engine: Arc<VectorEngine>, namespace: impl Into<String>, collection: impl Into<String>) -> Self {
        Self {
            engine,
            namespace: namespace.into(),
            collection: collection.into(),
            built: Mutex::new(None),
            build_lock: tokio::sync::Mutex::new(()),
        }
    }

    pub fn collection(&self) -> &str {
        &self.collection
    }

    /// Make the collection hold `set`'s generation, returning its id map.
    pub async fn ensure_generation(
        &self,
        set: &SegmentSet,
        field: &str,
        spec: &VectorFieldSpec,
    ) -> Result<Arc<DocIndex>, SearchError> {
        if let Some((generation, docs)) = self.built.lock().as_ref() {
            if *generation == set.generation {
                return Ok(Arc::clone(docs));
            }
        }
        let _build = self.build_lock.lock().await;
        if let Some((generation, docs)) = self.built.lock().as_ref() {
            if *generation == set.generation {
                return Ok(Arc::clone(docs));
            }
        }

        let points = collect_points(set, field)?;
        let docs = Arc::new(DocIndex::from_points(points.iter().cloned()));
        let named = spec.named_vector(field);
        let inputs: Vec<PointInput> = points
            .iter()
            .map(|(id, _, vector)| {
                PointInput::new(id.clone(), field.to_string(), vector.clone())
            })
            .collect();
        let engine = Arc::clone(&self.engine);
        let namespace = self.namespace.clone();
        let collection = self.collection.clone();
        let collection_for_build = collection.clone();
        let empty = inputs.is_empty();
        tokio::task::spawn_blocking(move || -> Result<(), spacestorage_vector::VectorError> {
            // The projection is generation-scoped: dropping the previous
            // collection is what keeps the native graph from leaking across
            // refreshes.
            let _ = engine.drop_collection(&namespace, &collection_for_build);
            engine.create_collection_now(
                CollectionSpec::new(&namespace, &collection_for_build)
                    .with_named_vectors(vec![named]),
            )?;
            if !empty {
                engine.upsert_now(&namespace, &collection_for_build, inputs)?;
            }
            Ok(())
        })
        .await
        .map_err(|error| SearchError::IllegalArgument {
            reason: format!("vector projection build task failed: {error}"),
        })?
        .map_err(engine_error)?;

        if !docs.is_empty() {
            self.engine
                .rebuild_index(&self.namespace, &collection)
                .await
                .map_err(engine_error)?;
        }

        *self.built.lock() = Some((set.generation, Arc::clone(&docs)));
        Ok(docs)
    }

    /// Resolve one clause into per-document projected scores.
    pub async fn resolve_clause(
        &self,
        context: &ExecContext<'_>,
        clause: &KnnClause,
    ) -> Result<HashMap<DocRef, f32>, SearchError> {
        clause.validate_against(context.mapping)?;
        let mapper = context
            .mapping
            .get(&clause.field)
            .ok_or_else(|| SearchError::IllegalArgument {
                reason: format!(
                    "query [knn] names field [{}], which is not mapped",
                    clause.field
                ),
            })?;
        let spec = mapper.vector.as_ref().ok_or_else(|| SearchError::IllegalArgument {
            reason: format!(
                "query [knn] names field [{}], which has no vector declaration",
                clause.field
            ),
        })?;
        let docs = self.ensure_generation(context.set, &clause.field, spec).await?;
        // A filtered clause is answered by an exact scan over the documents the
        // filter selected — the filter is a pre-filter, never a post-filter, so
        // the candidate set cannot miss a match.
        let exact_ids = match &clause.filter {
            None => None,
            Some(filter) => Some(
                matching_docs(context, filter)?
                    .into_iter()
                    .filter_map(|doc_ref| docs.id(doc_ref).map(str::to_string))
                    .collect::<Vec<_>>(),
            ),
        };
        self.search_clause(&docs, clause, spec, exact_ids).await
    }

    async fn search_clause(
        &self,
        docs: &DocIndex,
        clause: &KnnClause,
        spec: &VectorFieldSpec,
        exact_ids: Option<Vec<String>>,
    ) -> Result<HashMap<DocRef, f32>, SearchError> {
        let mut request =
            VectorSearchRequest::nearest(&clause.field, clause.vector.clone(), clause.k as usize);
        request.with_payload = false;
        if let Some(ids) = exact_ids {
            request.exact = true;
            request.filter = Some(native_filter(ids));
        }
        let result = self
            .engine
            .search(&self.namespace, &self.collection, request)
            .await
            .map_err(engine_error)?;

        let mut scores = HashMap::with_capacity(result.results.len());
        for hit in result.results {
            let Some(doc_ref) = docs.doc(&hit.id) else {
                continue;
            };
            let projected = project(spec.space_type, hit.score);
            if clause.min_score.is_some_and(|minimum| projected < minimum) {
                continue;
            }
            if clause
                .max_distance
                .is_some_and(|bound| radius_distance(spec.space_type, hit.score) > bound)
            {
                continue;
            }
            scores.insert(doc_ref, projected * clause.boost);
        }
        Ok(scores)
    }
}

/// Drop the collections of an index that no longer exists.
pub fn forget(projections: Vec<Arc<VectorProjection>>) {
    for projection in projections {
        let _ = projection
            .engine
            .drop_collection(&projection.namespace, &projection.collection);
    }
}

/// Read every live document's vector of `field` from the pinned generation.
fn collect_points(
    set: &SegmentSet,
    field: &str,
) -> Result<Vec<(String, DocRef, Vec<f32>)>, SearchError> {
    let mut by_id: BTreeMap<String, (DocRef, Vec<f32>)> = BTreeMap::new();
    for reader in &set.segments {
        let segment = reader.segment_id();
        let Some(field_id) = reader.field_id(field) else {
            continue;
        };
        let Some(column) = reader.vectors(field_id).map_err(segment_error)? else {
            continue;
        };
        let Some(id_field) = reader.field_id("_id") else {
            continue;
        };
        for (doc, values) in &column.entries {
            if !set.is_live(segment, *doc) {
                continue;
            }
            let Some(id) = keyword_value(reader, id_field, *doc)? else {
                continue;
            };
            by_id.insert(id, (DocRef { segment, doc: *doc }, values.clone()));
        }
    }
    Ok(by_id
        .into_iter()
        .map(|(id, (doc_ref, values))| (id, doc_ref, values))
        .collect())
}

fn segment_error(error: crate::seg::error::SegmentError) -> SearchError {
    SearchError::CorruptSegment {
        section: "VECTOR".into(),
        detail: error.to_string(),
    }
}

fn engine_error(error: spacestorage_vector::VectorError) -> SearchError {
    SearchError::IllegalArgument {
        reason: format!("vector engine refused the projection: {error}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_doc_index_maps_ids_and_documents_both_ways() {
        let segment = Uuid::from_u128(7);
        let doc = DocRef { segment, doc: 3 };
        let index = DocIndex::from_points(vec![
            ("a".to_string(), doc, vec![1.0, 0.0]),
            (
                "b".to_string(),
                DocRef { segment, doc: 4 },
                vec![0.0, 1.0],
            ),
        ]);
        assert_eq!(index.doc("a"), Some(doc));
        assert_eq!(index.id(doc), Some("a"));
        assert_eq!(index.doc("missing"), None);
        assert_eq!(index.len(), 2);
    }

    #[test]
    fn an_empty_projection_is_empty_not_an_error() {
        let index = DocIndex::from_points(Vec::new());
        assert!(index.is_empty());
        assert_eq!(index.doc("a"), None);
    }
}
