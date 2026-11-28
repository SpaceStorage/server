//! Shared live vector harness (020 T024; FR-150/FR-151; SC-002).
//!
//! Every `vector_*` conformance module uses this to (a) boot an in-process
//! complete-product node backed by a fresh shared catalog, (b) create a
//! `vector_collection` and load a fixture, and (c) compute an in-test
//! **brute-force** ground truth to compare engine results against. The
//! brute-force path is the correctness backbone FR-151/SC-002 depend on.
//!
//! The live-TCP node/dialect wiring arrives with the protocol surfaces (US5);
//! this in-process lab is the foundation the user-story modules build on.

#![cfg(feature = "complete-product")]

use serde_json::json;
use spacestorage_compat::DialectProfile;
use spacestorage_query::capability::SharedVectorCapability;
use spacestorage_types::{ContainerCatalog, L3Model, StorageModeChoice, TypeCatalog};
use spacestorage_vector::filter::Filter;
use spacestorage_vector::model::named_vector::{IndexKind, NamedVector};
use spacestorage_vector::model::payload::PayloadOp;
use spacestorage_vector::model::point::Point;
use spacestorage_vector::payload_index::PayloadIndexKind;
use spacestorage_vector::{
    BatchOutcome, CollectionDescription, CollectionSpec, DeleteByVector, PointInput, PointOp,
    SearchRequest, SearchResult, VectorEngine, VectorError, WriteAck, WriteOrdering,
};
use std::sync::{Arc, RwLock};

/// One fixture point: an id, a dense vector, and an optional JSON payload.
#[derive(Debug, Clone)]
pub struct FixturePoint {
    pub id: String,
    pub vector: Vec<f32>,
    pub payload: Option<serde_json::Value>,
}

impl FixturePoint {
    pub fn new(id: impl Into<String>, vector: Vec<f32>) -> Self {
        Self {
            id: id.into(),
            vector,
            payload: None,
        }
    }

    #[allow(dead_code)]
    pub fn with_payload(mut self, payload: serde_json::Value) -> Self {
        self.payload = Some(payload);
        self
    }
}

/// An in-process complete-product vector lab: a shared catalog with one
/// `vector_collection` created and ready for fixture upserts.
pub struct VectorLab {
    pub catalog: Arc<RwLock<ContainerCatalog>>,
    pub namespace: String,
    pub collection: String,
}

impl VectorLab {
    /// Boot a fresh in-process lab with a `vector_collection`.
    pub fn boot() -> Self {
        let mut cat = ContainerCatalog::new();
        cat.types = TypeCatalog::complete_product();
        let namespace = "vector".to_string();
        let collection = "embeddings".to_string();
        cat.create(
            &namespace,
            &collection,
            L3Model::VectorCollection,
            false,
            None,
            StorageModeChoice::Persistent,
        )
        .expect("create vector_collection");
        Self {
            catalog: Arc::new(RwLock::new(cat)),
            namespace,
            collection,
        }
    }

    /// Upsert fixture points into the collection (canonical JSON per point).
    pub fn upsert_fixture(&self, points: &[FixturePoint]) {
        let mut cat = self.catalog.write().expect("catalog");
        let id = cat
            .describe(&self.namespace, &self.collection)
            .expect("collection exists")
            .id;
        for point in points {
            let body = json!({
                "id": point.id,
                "vector": point.vector,
                "payload": point.payload,
            });
            let bytes = serde_json::to_vec(&body).expect("encode point");
            cat.put(id, &point.id, bytes).expect("upsert point");
        }
    }

    /// Number of stored points in the collection.
    pub fn point_count(&self) -> usize {
        let cat = self.catalog.read().expect("catalog");
        let id = cat
            .describe(&self.namespace, &self.collection)
            .expect("collection exists")
            .id;
        cat.keys(id).expect("keys").len()
    }
}

/// An in-process engine lab over a live `spacestorage_vector::VectorEngine`
/// (020 T025–T027; FR-150/FR-151). Unlike the raw [`VectorLab`] catalog above,
/// this drives the real engine the US1 acceptance tests exercise.
pub struct EngineLab {
    pub engine: VectorEngine,
    pub namespace: String,
}

impl EngineLab {
    /// Boot a fresh engine lab.
    pub async fn boot() -> Self {
        Self {
            engine: VectorEngine::new(),
            namespace: "vector".to_string(),
        }
    }

    /// Create a collection with one dense named vector and return its description.
    pub async fn create_dense(
        &self,
        collection: &str,
        vector: &str,
        dim: u32,
        metric: &str,
        datatype: &str,
        index: IndexKind,
    ) -> CollectionDescription {
        let metric = spacestorage_types::VectorMetric::parse(metric).expect("known metric");
        let datatype = spacestorage_types::VectorDatatype::parse(datatype).expect("known datatype");
        let spec = CollectionSpec::new(&self.namespace, collection)
            .with_vector(vector, dim, metric, datatype, index);
        self.engine
            .create_collection(spec)
            .await
            .expect("create collection");
        self.engine
            .describe_collection(&self.namespace, collection)
            .expect("collection described")
    }

    /// Create a collection with an explicit named-vector set.
    pub async fn create(&self, collection: &str, vectors: Vec<NamedVector>) {
        let spec = CollectionSpec::new(&self.namespace, collection).with_named_vectors(vectors);
        self.engine
            .create_collection(spec)
            .await
            .expect("create collection");
    }

    /// Upsert a fixture of points under one named vector.
    pub async fn upsert(&self, collection: &str, vector: &str, fixture: &[FixturePoint]) {
        let inputs: Vec<PointInput> = fixture
            .iter()
            .map(|p| {
                let mut input = PointInput::new(p.id.clone(), vector, p.vector.clone());
                if let Some(payload) = &p.payload {
                    input = input.with_payload(payload.clone());
                }
                input
            })
            .collect();
        self.engine
            .upsert(&self.namespace, collection, inputs)
            .await
            .expect("upsert fixture");
    }

    /// Upsert explicit point inputs, surfacing any refusal.
    pub async fn upsert_points(
        &self,
        collection: &str,
        points: Vec<PointInput>,
    ) -> Result<(), VectorError> {
        self.engine.upsert(&self.namespace, collection, points).await
    }

    /// Run a top-k nearest search; `exact=true` selects the exact path.
    pub async fn search(
        &self,
        collection: &str,
        vector: &str,
        query: &[f32],
        k: usize,
        exact: bool,
    ) -> SearchResult {
        let mut req = SearchRequest::nearest(vector, query.to_vec(), k);
        req.exact = exact;
        self.engine
            .search(&self.namespace, collection, req)
            .await
            .expect("search")
    }

    /// Run a fully-specified search request.
    pub async fn search_req(
        &self,
        collection: &str,
        req: SearchRequest,
    ) -> Result<SearchResult, VectorError> {
        self.engine.search(&self.namespace, collection, req).await
    }

    /// Run a nearest search narrowed by a payload filter (US2).
    pub async fn search_filtered(
        &self,
        collection: &str,
        vector: &str,
        query: &[f32],
        k: usize,
        filter: Filter,
    ) -> SearchResult {
        let mut req = SearchRequest::nearest(vector, query.to_vec(), k);
        req.filter = Some(filter);
        self.engine
            .search(&self.namespace, collection, req)
            .await
            .expect("filtered search")
    }

    /// Create a forward-only payload index on a field (US2).
    pub async fn create_payload_index(
        &self,
        collection: &str,
        field: &str,
        kind: PayloadIndexKind,
    ) {
        self.engine
            .create_payload_index(&self.namespace, collection, field, kind)
            .expect("create payload index");
    }

    /// Stored point count.
    pub async fn point_count(&self, collection: &str) -> usize {
        self.engine.point_count(&self.namespace, collection)
    }

    /// Apply a per-collection config change (US3/US4), surfacing any refusal.
    pub fn set_config(
        &self,
        collection: &str,
        key: &str,
        value: serde_json::Value,
    ) -> Result<(), VectorError> {
        self.engine
            .update_collection_config(&self.namespace, collection, key, &value)
    }

    /// Rebuild the collection indexes (may train a quantizer).
    pub async fn rebuild_index(&self, collection: &str) {
        self.engine
            .rebuild_index(&self.namespace, collection)
            .await
            .expect("rebuild index");
    }

    /// Retrieve points by id (US4 version inspection).
    pub fn retrieve(&self, collection: &str, ids: &[String]) -> Vec<Point> {
        self.engine
            .retrieve(&self.namespace, collection, ids)
            .expect("retrieve")
    }

    /// Apply a payload mutation (US4.1).
    pub fn update_payload(
        &self,
        collection: &str,
        id: &str,
        op: PayloadOp,
    ) -> Result<u64, VectorError> {
        self.engine
            .update_payload(&self.namespace, collection, id, op)
    }

    /// Update one named vector (US4.3), gating on an optional expected version.
    pub fn update_vectors(
        &self,
        collection: &str,
        id: &str,
        vector_name: &str,
        vector: Vec<f32>,
        expected: Option<u64>,
    ) -> Result<u64, VectorError> {
        self.engine.update_vectors(
            &self.namespace,
            collection,
            id,
            vector_name,
            vector,
            expected,
        )
    }

    /// Delete one point by id (US4.2).
    pub fn delete_point(&self, collection: &str, id: &str) -> bool {
        self.engine
            .delete_point(&self.namespace, collection, id)
            .expect("delete point")
    }

    /// Delete by filter (US4.2).
    pub fn delete_by_filter(&self, collection: &str, filter: &Filter) -> Vec<String> {
        self.engine
            .delete_by_filter(&self.namespace, collection, filter)
            .expect("delete by filter")
    }

    /// Delete by vector (US4.2).
    pub fn delete_by_vector(
        &self,
        collection: &str,
        vector_name: &str,
        query: Vec<f32>,
        limit: usize,
    ) -> Vec<String> {
        let req = DeleteByVector::new(vector_name, query, limit);
        self.engine
            .delete_by_vector(&self.namespace, collection, &req)
            .expect("delete by vector")
    }

    /// Apply a mixed point-op batch (US4.5).
    pub async fn apply_batch(
        &self,
        collection: &str,
        ops: Vec<PointOp>,
    ) -> Result<BatchOutcome, VectorError> {
        self.engine
            .apply_batch(&self.namespace, collection, ops)
            .await
    }

    /// Apply an ordered upsert (US4.4).
    pub async fn upsert_ordered(
        &self,
        collection: &str,
        inputs: Vec<PointInput>,
        ordering: WriteOrdering,
    ) -> Result<Vec<WriteAck>, VectorError> {
        self.engine
            .upsert_ordered(&self.namespace, collection, inputs, ordering)
            .await
    }
}

/// An in-process four-dialect protocol lab (020 US5; FR-130–FR-133). It boots
/// the real `VectorEngine` behind a shared [`SharedVectorCapability`], a shared
/// complete-product catalog, and the real ES/Redis handler sessions, so the same
/// collection and points are reachable through every dialect surface.
pub struct ProtocolLab {
    pub engine: Arc<VectorEngine>,
    pub catalog: Arc<RwLock<ContainerCatalog>>,
    pub namespace: String,
    pub collection: String,
    pub vector: String,
}

impl ProtocolLab {
    /// Boot an empty lab (complete-product types, no collection yet).
    pub fn boot() -> Self {
        let mut cat = ContainerCatalog::new();
        cat.types = TypeCatalog::complete_product();
        Self {
            engine: Arc::new(VectorEngine::new()),
            catalog: Arc::new(RwLock::new(cat)),
            namespace: "demo".to_string(),
            collection: "embeddings".to_string(),
            vector: "dense".to_string(),
        }
    }

    /// A shared capability handle over this lab's engine (the same in-process
    /// engine state the dialect sessions dispatch through).
    pub fn capability(&self) -> SharedVectorCapability {
        Arc::new((*self.engine).clone())
    }

    /// Create the collection in the engine and register it in the shared catalog
    /// (the admin/internal path). One dense `float32` `plain` vector named
    /// [`Self::vector`].
    pub fn create_collection(&self, dim: u32, metric: &str) {
        let metric = spacestorage_types::VectorMetric::parse(metric).expect("known metric");
        let datatype = spacestorage_types::VectorDatatype::parse("float32").expect("datatype");
        let spec = CollectionSpec::new(&self.namespace, &self.collection).with_vector(
            &self.vector,
            dim,
            metric,
            datatype,
            IndexKind::Plain,
        );
        self.engine
            .create_collection_now(spec)
            .expect("create collection");
        self.register_in_catalog();
    }

    /// Register the collection in the shared catalog as a `vector_collection`
    /// (idempotent), so the planner/generic dispatch path can describe it.
    pub fn register_in_catalog(&self) {
        let _ = self.catalog.write().expect("catalog").create(
            &self.namespace,
            &self.collection,
            L3Model::VectorCollection,
            false,
            None,
            StorageModeChoice::Persistent,
        );
    }

    /// Upsert fixture points into the collection (batch, validated before store).
    pub fn upsert(&self, fixture: &[FixturePoint]) {
        let inputs: Vec<PointInput> = fixture
            .iter()
            .map(|p| {
                let mut input = PointInput::new(p.id.clone(), &self.vector, p.vector.clone());
                if let Some(payload) = &p.payload {
                    input = input.with_payload(payload.clone());
                }
                input
            })
            .collect();
        self.engine
            .upsert_now(&self.namespace, &self.collection, inputs)
            .expect("upsert fixture");
    }

    /// The internal-API nearest search (the correctness reference the dialect
    /// surfaces are compared against).
    pub fn search(&self, query: &[f32], k: usize) -> SearchResult {
        let req = SearchRequest::nearest(&self.vector, query.to_vec(), k);
        self.engine
            .search_blocking(&self.namespace, &self.collection, req)
            .expect("internal search")
    }

    /// The internal-API nearest ids, best-first.
    pub fn search_ids(&self, query: &[f32], k: usize) -> Vec<String> {
        self.search(query, k)
            .results
            .into_iter()
            .map(|r| r.id)
            .collect()
    }

    /// A complete-product ES session wired to this lab's catalog + capability.
    pub fn es_session(&self) -> spacestorage_handler_elasticsearch::SessionState {
        let mut s =
            spacestorage_handler_elasticsearch::SessionState::demo(Arc::clone(&self.catalog));
        s.profile = DialectProfile::CompleteProduct;
        s.namespace = self.namespace.clone();
        s.vector = Some(self.capability());
        s
    }

    /// A complete-product Redis session wired to this lab's catalog + capability
    /// (authenticated, so data verbs are served).
    pub fn redis_session(&self) -> spacestorage_handler_redis::SessionState {
        let mut s = spacestorage_handler_redis::SessionState::demo(Arc::clone(&self.catalog));
        s.profile = DialectProfile::CompleteProduct;
        s.namespace = self.namespace.clone();
        s.authenticated = true;
        s.vector = Some(self.capability());
        s
    }

    /// A complete-product PostgreSQL handler wired to this lab's catalog +
    /// capability (020 T097). Drive the native pgvector surface through
    /// [`spacestorage_handler_postgresql::PostgresqlHandler::exec_sql_vector`].
    pub fn pg_handler(&self) -> spacestorage_handler_postgresql::PostgresqlHandler {
        spacestorage_handler_postgresql::PostgresqlHandler::with_profile(
            Arc::clone(&self.catalog),
            Arc::new(spacestorage_handler_postgresql::UserStore::demo()),
            DialectProfile::CompleteProduct,
        )
        .with_vector(self.capability())
    }

    /// Create an additional collection with a named vector in the engine and
    /// register it in the shared catalog (020 T097; for non-L2 metrics).
    pub fn create_collection_named(
        &self,
        collection: &str,
        vector: &str,
        dim: u32,
        metric: &str,
    ) {
        let metric = spacestorage_types::VectorMetric::parse(metric).expect("known metric");
        let datatype = spacestorage_types::VectorDatatype::parse("float32").expect("datatype");
        let spec = CollectionSpec::new(&self.namespace, collection).with_vector(
            vector,
            dim,
            metric,
            datatype,
            IndexKind::Plain,
        );
        self.engine
            .create_collection_now(spec)
            .expect("create collection");
        let _ = self.catalog.write().expect("catalog").create(
            &self.namespace,
            collection,
            L3Model::VectorCollection,
            false,
            None,
            StorageModeChoice::Persistent,
        );
    }

    /// Upsert a fixture under an explicit collection / named vector.
    pub fn upsert_named(&self, collection: &str, vector: &str, fixture: &[FixturePoint]) {
        let inputs: Vec<PointInput> = fixture
            .iter()
            .map(|p| {
                let mut input = PointInput::new(p.id.clone(), vector, p.vector.clone());
                if let Some(payload) = &p.payload {
                    input = input.with_payload(payload.clone());
                }
                input
            })
            .collect();
        self.engine
            .upsert_now(&self.namespace, collection, inputs)
            .expect("upsert fixture");
    }
}

/// Brute-force top-k ids for `query`, ordered best-first under `metric`
/// (canonical or alias). This is the ground truth every nearest/recall gate
/// compares against (FR-040/FR-151).
pub fn brute_force_topk(
    points: &[FixturePoint],
    query: &[f32],
    metric: &str,
    k: usize,
) -> Vec<String> {
    let larger_better = metric_larger_better(metric);
    let mut scored: Vec<(String, f32)> = points
        .iter()
        .map(|p| (p.id.clone(), score(&p.vector, query, metric)))
        .collect();
    scored.sort_by(|a, b| {
        if larger_better {
            b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal)
        } else {
            a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal)
        }
        .then_with(|| a.0.cmp(&b.0))
    });
    scored.into_iter().take(k).map(|(id, _)| id).collect()
}

/// Whether a metric's scores are better when larger (`cosine`/`dot`).
pub fn metric_larger_better(metric: &str) -> bool {
    matches!(normalise_metric(metric).as_str(), "cosine" | "dot")
}

/// Normalise a metric name/alias to its canonical form.
pub fn normalise_metric(metric: &str) -> String {
    match metric.trim().to_ascii_lowercase().as_str() {
        "cosine" => "cosine".into(),
        "euclid" | "l2" => "euclid".into(),
        "dot" | "inner_product" => "dot".into(),
        "manhattan" | "l1" => "manhattan".into(),
        other => other.into(),
    }
}

fn score(a: &[f32], b: &[f32], metric: &str) -> f32 {
    let n = a.len().min(b.len());
    match normalise_metric(metric).as_str() {
        "cosine" => {
            let dot: f32 = (0..n).map(|i| a[i] * b[i]).sum();
            let na: f32 = (0..n).map(|i| a[i] * a[i]).sum::<f32>().sqrt();
            let nb: f32 = (0..n).map(|i| b[i] * b[i]).sum::<f32>().sqrt();
            if na == 0.0 || nb == 0.0 {
                0.0
            } else {
                dot / (na * nb)
            }
        }
        "dot" => (0..n).map(|i| a[i] * b[i]).sum(),
        "manhattan" => (0..n).map(|i| (a[i] - b[i]).abs()).sum(),
        // euclid (default)
        _ => (0..n).map(|i| (a[i] - b[i]).powi(2)).sum::<f32>().sqrt(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn brute_force_orders_by_metric() {
        let pts = vec![
            FixturePoint::new("a", vec![1.0, 0.0]),
            FixturePoint::new("b", vec![0.9, 0.1]),
            FixturePoint::new("c", vec![0.0, 1.0]),
        ];
        // cosine: query closest to a (larger better).
        assert_eq!(
            brute_force_topk(&pts, &[1.0, 0.0], "cosine", 1),
            vec!["a".to_string()]
        );
        // euclid: query [1,0] closest to a (smaller better).
        assert_eq!(
            brute_force_topk(&pts, &[1.0, 0.0], "l2", 2),
            vec!["a".to_string(), "b".to_string()]
        );
        assert!(metric_larger_better("inner_product"));
        assert!(!metric_larger_better("euclid"));
    }

    #[test]
    fn lab_creates_collection_and_upserts() {
        let lab = VectorLab::boot();
        lab.upsert_fixture(&[FixturePoint::new("p1", vec![1.0, 2.0])]);
        assert_eq!(lab.point_count(), 1);
    }
}
