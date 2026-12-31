//! `030` phase 16: rename ordering, honest drop replies, index projection guards.

use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use bson::doc;
use spacestorage_commit::{
    CommitError, CommitRequest, CommitService, Committed, CommittedVersion, Interim, Mutation,
    PinnedReplica, ReplicaView,
};
use spacestorage_handler_mongodb::command::{self, SharedCatalog};
use spacestorage_types::{
    ContainerCatalog, ContainerDefinitionRecord, ContainerId, L3Model, StorageModeChoice,
    container_id_for,
};
use uuid::Uuid;

struct CatalogRowsCommit {
    catalog: SharedCatalog,
    fail_puts_to: Option<String>,
    fail_drops: bool,
}

#[async_trait]
impl CommitService for CatalogRowsCommit {
    async fn commit(&self, req: CommitRequest) -> Result<Committed, CommitError> {
        if let Some(target) = &self.fail_puts_to {
            if &req.container == target && matches!(req.mutation, Mutation::Put(_)) {
                return Err(CommitError::Storage("recommit_refused".into()));
            }
        }
        let tombstone = matches!(req.mutation, Mutation::Delete);
        let mut cat = self.catalog.write().unwrap();
        let id = cat
            .describe(&req.namespace, &req.container)
            .map(|c| c.id)
            .map_err(|_| CommitError::ContainerNotFound)?;
        let key = String::from_utf8_lossy(&req.key);
        match &req.mutation {
            Mutation::Put(bytes) => {
                cat.put_committed(id, req.key.as_slice(), bytes, false)
                    .map_err(|e| CommitError::Storage(e.to_string()))?;
            }
            Mutation::Delete => {
                cat.delete_applied(id, key.as_ref());
            }
        }
        Ok(committed_stub(&req, tombstone))
    }

    async fn read_point(
        &self,
        req: spacestorage_commit::ReadRequest,
    ) -> Result<spacestorage_commit::ReadResult, CommitError> {
        let cat = self.catalog.read().unwrap();
        let id = cat
            .describe(&req.namespace, &req.container)
            .map(|c| c.id)
            .map_err(|_| CommitError::ContainerNotFound)?;
        let key = String::from_utf8_lossy(&req.key);
        let Ok(Some(bytes)) = cat.get(id, key.as_ref()) else {
            return Ok(spacestorage_commit::ReadResult {
                container_id: id,
                key: req.key,
                value: None,
                version: None,
                tombstone: false,
                durable_acks: 1,
                required: 1,
                non_durable_acks: 0,
                applied_level: spacestorage_commit::QuorumLevel::One,
                crash_durable: true,
            });
        };
        Ok(spacestorage_commit::ReadResult {
            container_id: id,
            key: req.key.clone(),
            value: Some(bytes.to_vec()),
            version: Some(committed_version_stub(false)),
            tombstone: false,
            durable_acks: 1,
            required: 1,
            non_durable_acks: 0,
            applied_level: spacestorage_commit::QuorumLevel::One,
            crash_durable: true,
        })
    }

    async fn replica_view(
        &self,
        _namespace: &str,
        _container: &str,
    ) -> Result<ReplicaView, CommitError> {
        Ok(ReplicaView::new(
            [PinnedReplica {
                node_id: Uuid::from_u128(1),
                durable_eligible: true,
            }],
            StorageModeChoice::Persistent,
        ))
    }

    async fn create_container(
        &self,
        record: ContainerDefinitionRecord,
    ) -> Result<ContainerId, CommitError> {
        let mut cat = self.catalog.write().unwrap();
        cat.install_committed(&record)
            .map_err(|e| CommitError::Storage(e.to_string()))?;
        Ok(record.container_id)
    }

    async fn drop_container(
        &self,
        namespace: &str,
        container: &str,
    ) -> Result<(), CommitError> {
        if self.fail_drops {
            return Err(CommitError::Storage("drop_refused".into()));
        }
        self.catalog
            .write()
            .unwrap()
            .drop_container(namespace, container)
            .map_err(|e| CommitError::Storage(e.to_string()))?;
        Ok(())
    }

    async fn inventory_rows(
        &self,
        namespace: &str,
        container: &str,
    ) -> Result<Vec<(Vec<u8>, Vec<u8>)>, CommitError> {
        let cat = self.catalog.read().unwrap();
        let id = cat
            .describe(namespace, container)
            .map(|c| c.id)
            .map_err(|_| CommitError::ContainerNotFound)?;
        let mut rows = Vec::new();
        for key in cat.keys(id).unwrap_or_default() {
            if let Ok(Some(bytes)) = cat.get(id, &key) {
                rows.push((key.into_bytes(), bytes.to_vec()));
            }
        }
        Ok(rows)
    }
}


/// Wraps `CatalogRowsCommit` but makes `inventory_rows` fail for one or all
/// containers, so production/local-catalog fallback behavior can be tested
/// independently of the local projection.
struct FailingInventoryCommit {
    inner: Arc<CatalogRowsCommit>,
    container: Option<String>,
    kind: &'static str,
}

#[async_trait]
impl CommitService for FailingInventoryCommit {
    async fn commit(&self, req: CommitRequest) -> Result<Committed, CommitError> {
        self.inner.commit(req).await
    }

    async fn read_point(
        &self,
        req: spacestorage_commit::ReadRequest,
    ) -> Result<spacestorage_commit::ReadResult, CommitError> {
        self.inner.read_point(req).await
    }

    async fn replica_view(
        &self,
        namespace: &str,
        container: &str,
    ) -> Result<ReplicaView, CommitError> {
        self.inner.replica_view(namespace, container).await
    }

    async fn create_container(
        &self,
        def: ContainerDefinitionRecord,
    ) -> Result<ContainerId, CommitError> {
        self.inner.create_container(def).await
    }

    async fn drop_container(&self, namespace: &str, container: &str) -> Result<(), CommitError> {
        self.inner.drop_container(namespace, container).await
    }

    async fn inventory_rows(
        &self,
        namespace: &str,
        container: &str,
    ) -> Result<Vec<(Vec<u8>, Vec<u8>)>, CommitError> {
        if self
            .container
            .as_deref()
            .is_none_or(|failed| failed == container)
        {
            return Err(match self.kind {
                "not_committed" => CommitError::ContainerNotCommitted,
                "not_found" => CommitError::ContainerNotFound,
                other => panic!("unknown inventory failure kind {other}"),
            });
        }
        self.inner.inventory_rows(namespace, container).await
    }
}

fn seed_doc_row(catalog: &SharedCatalog, id: ContainerId, key: &str) -> Vec<u8> {
    let bytes = doc! { "_id": key, "v": 1i32 }.to_vec().expect("encode");
    catalog
        .write()
        .unwrap()
        .put_committed(id, key.as_bytes(), &bytes, false)
        .expect("seed row");
    bytes
}

fn committed_version_stub(tombstone: bool) -> CommittedVersion {
    CommittedVersion {
        op_id: Uuid::from_u128(7),
        hlc: spacestorage_commit::HlcStamp {
            domain_id: "lab".into(),
            physical_micros: 1,
            logical: 0,
            node_id: Uuid::from_u128(1),
        },
        tombstone,
        token: None,
    }
}

fn committed_stub(req: &CommitRequest, tombstone: bool) -> Committed {
    Committed {
        container_id: container_id_for(&req.namespace, &req.container),
        key: req.key.clone(),
        version: committed_version_stub(tombstone),
        durable_acks: 1,
        required: 1,
        non_durable_acks: 0,
        applied_level: spacestorage_commit::QuorumLevel::One,
        crash_durable: true,
        interim: Interim::None,
        idempotent_replay: false,
        attempts: 1,
    }
}

fn docs_catalog() -> (SharedCatalog, ContainerId) {
    let mut cat = ContainerCatalog::complete_product().with_production(true);
    let id = cat
        .create(
            "demo",
            "src",
            L3Model::DocumentStore,
            false,
            None,
            StorageModeChoice::Persistent,
        )
        .expect("collection");
    let catalog = Arc::new(RwLock::new(cat));
    (catalog, id)
}

struct FailIndexSidecarCommit {
    inner: Arc<CatalogRowsCommit>,
    refuse_compensating_delete: bool,
}

#[async_trait]
impl CommitService for FailIndexSidecarCommit {
    async fn commit(&self, req: CommitRequest) -> Result<Committed, CommitError> {
        if req.container.starts_with("__mdb.idx.")
            && matches!(&req.mutation, Mutation::Put(bytes) if bytes.is_empty())
        {
            return Err(CommitError::Storage("index_commit_refused".into()));
        }
        if self.refuse_compensating_delete
            && matches!(req.mutation, Mutation::Delete)
            && req.container == "src"
        {
            return Err(CommitError::Storage("compensating_delete_refused".into()));
        }
        self.inner.commit(req).await
    }

    async fn read_point(
        &self,
        req: spacestorage_commit::ReadRequest,
    ) -> Result<spacestorage_commit::ReadResult, CommitError> {
        self.inner.read_point(req).await
    }

    async fn replica_view(
        &self,
        namespace: &str,
        container: &str,
    ) -> Result<ReplicaView, CommitError> {
        self.inner.replica_view(namespace, container).await
    }

    async fn create_container(
        &self,
        def: ContainerDefinitionRecord,
    ) -> Result<ContainerId, CommitError> {
        self.inner.create_container(def).await
    }

    async fn drop_container(&self, namespace: &str, container: &str) -> Result<(), CommitError> {
        self.inner.drop_container(namespace, container).await
    }

    async fn inventory_rows(
        &self,
        namespace: &str,
        container: &str,
    ) -> Result<Vec<(Vec<u8>, Vec<u8>)>, CommitError> {
        self.inner.inventory_rows(namespace, container).await
    }
}

#[tokio::test]
async fn rename_recommit_failure_leaves_source_readable() {
    let (catalog, id) = docs_catalog();
    let key = "row-a";
    let bytes = doc! { "_id": "row-a", "v": 1i32 }.to_vec().expect("encode");
    catalog
        .write()
        .unwrap()
        .put_committed(id, key.as_bytes(), &bytes, false)
        .expect("seed row");
    let commit = Arc::new(CatalogRowsCommit {
        catalog: Arc::clone(&catalog),
        fail_puts_to: Some("dst".into()),
        fail_drops: false,
    });
    let renamed = command::rename_collection(
        &catalog,
        Some(commit),
        spacestorage_handler_mongodb::rename::RenamePolicy::default(),
        "demo",
        "src",
        "demo",
        "dst",
        false,
    )
    .await;
    assert_eq!(renamed.get_f64("ok").unwrap_or(0.0), 0.0, "{renamed:?}");
    assert!(
        catalog.read().unwrap().describe("demo", "src").is_ok(),
        "source collection must remain after failed recommit"
    );
    assert!(catalog.read().unwrap().get(id, key).unwrap().is_some());
}

#[tokio::test]
async fn drop_collection_reports_committed_drop_failure() {
    let (catalog, _) = docs_catalog();
    let commit = Arc::new(CatalogRowsCommit {
        catalog: Arc::clone(&catalog),
        fail_puts_to: None,
        fail_drops: true,
    });
    let reply = command::drop_collection(&catalog, Some(commit), "demo", "src").await;
    assert_eq!(reply.get_f64("ok").unwrap_or(0.0), 0.0, "{reply:?}");
    assert!(
        reply
            .get_str("errmsg")
            .unwrap_or("")
            .contains("drop_refused"),
        "{reply:?}"
    );
    assert!(catalog.read().unwrap().describe("demo", "src").is_ok());
}

#[tokio::test]
async fn indexed_insert_failure_keeps_document_quorum_visible_without_uncommitted_puts() {
    let (catalog, id) = docs_catalog();
    assert_eq!(catalog.read().unwrap().uncommitted_put_count(), 0);
    let inner = Arc::new(CatalogRowsCommit {
        catalog: Arc::clone(&catalog),
        fail_puts_to: None,
        fail_drops: false,
    });
    let commit: Arc<dyn CommitService> = Arc::new(FailIndexSidecarCommit {
        inner,
        refuse_compensating_delete: true,
    });
    let index_reply = command::create_indexes(
        &catalog,
        Some(Arc::clone(&commit)),
        "demo",
        "src",
        &doc! {
            "createIndexes": "src",
            "indexes": [ doc! { "key": { "tag": 1i32 }, "name": "tag_1" } ],
        },
        "ONE",
    )
    .await;
    assert_eq!(index_reply.get_f64("ok").unwrap(), 1.0, "{index_reply:?}");

    let limits = spacestorage_compat::LimitServices::built_in();
    let insert = command::insert(
        &catalog,
        &limits,
        Some(commit.clone()),
        "demo",
        "src",
        &[doc! { "_id": "x", "tag": "alpha" }],
        true,
        &doc! { "writeConcern": { "w": 1i32 } },
    )
    .await;
    assert!(
        insert.get_array("writeErrors").is_ok(),
        "index failure must surface as write error: {insert:?}"
    );

    let read = commit
        .read_point(spacestorage_commit::ReadRequest {
            namespace: "demo".into(),
            container: "src".into(),
            key: b"x".to_vec(),
            level: Some(spacestorage_commit::QuorumLevel::Quorum),
        })
        .await
        .expect("quorum read");
    assert!(
        read.value.is_some(),
        "compensating delete refused: document must stay quorum-visible"
    );
    assert!(
        catalog.read().unwrap().get(id, "x").unwrap().is_some(),
        "local projection unchanged when compensating delete fails"
    );
    assert_eq!(catalog.read().unwrap().uncommitted_put_count(), 0);
}

struct FailSidecarDeleteCommit {
    inner: Arc<CatalogRowsCommit>,
}

#[async_trait]
impl CommitService for FailSidecarDeleteCommit {
    async fn commit(&self, req: CommitRequest) -> Result<Committed, CommitError> {
        if req.container.starts_with("__mdb.idx.")
            && matches!(req.mutation, Mutation::Delete)
        {
            return Err(CommitError::Storage("index_delete_refused".into()));
        }
        self.inner.commit(req).await
    }

    async fn read_point(
        &self,
        req: spacestorage_commit::ReadRequest,
    ) -> Result<spacestorage_commit::ReadResult, CommitError> {
        self.inner.read_point(req).await
    }

    async fn replica_view(
        &self,
        namespace: &str,
        container: &str,
    ) -> Result<ReplicaView, CommitError> {
        self.inner.replica_view(namespace, container).await
    }

    async fn create_container(
        &self,
        def: ContainerDefinitionRecord,
    ) -> Result<ContainerId, CommitError> {
        self.inner.create_container(def).await
    }

    async fn drop_container(&self, namespace: &str, container: &str) -> Result<(), CommitError> {
        self.inner.drop_container(namespace, container).await
    }

    async fn inventory_rows(
        &self,
        namespace: &str,
        container: &str,
    ) -> Result<Vec<(Vec<u8>, Vec<u8>)>, CommitError> {
        self.inner.inventory_rows(namespace, container).await
    }
}

#[tokio::test]
async fn drop_indexes_failure_keeps_sidecar_rows() {
    let (catalog, id) = docs_catalog();
    let inner = Arc::new(CatalogRowsCommit {
        catalog: Arc::clone(&catalog),
        fail_puts_to: None,
        fail_drops: false,
    });
    let commit: Arc<dyn CommitService> = Arc::new(FailSidecarDeleteCommit { inner });
    let index_reply = command::create_indexes(
        &catalog,
        Some(Arc::clone(&commit)),
        "demo",
        "src",
        &doc! {
            "createIndexes": "src",
            "indexes": [ doc! { "key": { "tag": 1i32 }, "name": "tag_1" } ],
        },
        "ONE",
    )
    .await;
    assert_eq!(index_reply.get_f64("ok").unwrap(), 1.0, "{index_reply:?}");

    let limits = spacestorage_compat::LimitServices::built_in();
    let insert = command::insert(
        &catalog,
        &limits,
        Some(Arc::clone(&commit)),
        "demo",
        "src",
        &[doc! { "_id": "x", "tag": "alpha" }],
        true,
        &doc! { "writeConcern": { "w": 1i32 } },
    )
    .await;
    assert_eq!(insert.get_f64("ok").unwrap(), 1.0, "{insert:?}");

    let sidecar_name = spacestorage_query::document_scan::index_sidecar_name("src");
    let sidecar_id = catalog
        .read()
        .unwrap()
        .describe("demo", &sidecar_name)
        .expect("sidecar")
        .id;
    let prefix = "k/";
    let indexed_keys: Vec<String> = catalog
        .read()
        .unwrap()
        .keys(sidecar_id)
        .unwrap_or_default()
        .into_iter()
        .filter(|k| k.starts_with(prefix))
        .collect();
    assert!(
        !indexed_keys.is_empty(),
        "index projection must exist before dropIndexes"
    );

    let drop = command::drop_indexes(
        &catalog,
        Some(commit),
        "demo",
        "src",
        &doc! { "dropIndexes": "src", "index": "tag_1" },
        "ONE",
    )
    .await;
    assert_eq!(drop.get_f64("ok").unwrap_or(0.0), 0.0, "{drop:?}");
    assert!(
        drop.get_str("errmsg")
            .unwrap_or("")
            .contains("index_delete_refused"),
        "{drop:?}"
    );
    let keys_after: Vec<String> = catalog.read().unwrap().keys(sidecar_id).unwrap_or_default();
    for key in indexed_keys {
        assert!(
            keys_after.iter().any(|existing| existing == &key),
            "sidecar entry {key} must remain after failed delete commit"
        );
    }
    assert!(catalog.read().unwrap().get(id, "x").unwrap().is_some());
    assert_eq!(catalog.read().unwrap().uncommitted_put_count(), 0);
}

#[tokio::test]
async fn ttl_sweep_failure_keeps_expired_document() {
    use spacestorage_query::document_scan;

    let (catalog, id) = docs_catalog();
    let inner = Arc::new(CatalogRowsCommit {
        catalog: Arc::clone(&catalog),
        fail_puts_to: None,
        fail_drops: false,
    });
    let commit: Arc<dyn CommitService> = Arc::new(FailSidecarDeleteCommit { inner });
    let index_reply = command::create_indexes(
        &catalog,
        Some(Arc::clone(&commit)),
        "demo",
        "src",
        &doc! {
            "createIndexes": "src",
            "indexes": [ doc! {
                "key": { "created": 1i32 },
                "name": "created_1",
                "expireAfterSeconds": 1i32,
            } ],
        },
        "ONE",
    )
    .await;
    assert_eq!(index_reply.get_f64("ok").unwrap(), 1.0, "{index_reply:?}");

    let limits = spacestorage_compat::LimitServices::built_in();
    let past = bson::DateTime::from_millis(1_000);
    let insert = command::insert(
        &catalog,
        &limits,
        Some(Arc::clone(&commit)),
        "demo",
        "src",
        &[doc! { "_id": "old", "created": past }],
        true,
        &doc! { "writeConcern": { "w": 1i32 } },
    )
    .await;
    assert_eq!(insert.get_f64("ok").unwrap(), 1.0, "{insert:?}");
    assert!(catalog.read().unwrap().get(id, "old").unwrap().is_some());

    let removed = document_scan::sweep_expired_committed(&catalog, commit, 60_000, "ONE").await;
    assert!(
        removed.is_empty(),
        "failed TTL delete must not count removals: {removed:?}"
    );
    assert!(
        catalog.read().unwrap().get(id, "old").unwrap().is_some(),
        "expired row stays projected when delete commit is refused"
    );
    assert_eq!(catalog.read().unwrap().uncommitted_put_count(), 0);
}

/// `031` INV-004 / FR-012: in production, a rename whose replica-visible
/// inventory is unavailable (`ContainerNotCommitted` or `ContainerNotFound`)
/// MUST fail with MongoDB `NamespaceNotFound` (26) and MUST NOT substitute the
/// node-local catalog snapshot, even though the local projection still has the
/// source rows.
#[tokio::test]
async fn rename_production_refuses_local_catalog_fallback_when_inventory_unavailable() {
    for kind in ["not_committed", "not_found"] {
        let (catalog, id) = docs_catalog();
        seed_doc_row(&catalog, id, "row-a");
        let inner = Arc::new(CatalogRowsCommit {
            catalog: Arc::clone(&catalog),
            fail_puts_to: None,
            fail_drops: false,
        });
        let commit: Arc<dyn CommitService> = Arc::new(FailingInventoryCommit {
            inner,
            container: None,
            kind,
        });
        let renamed = command::rename_collection(
            &catalog,
            Some(commit),
            spacestorage_handler_mongodb::rename::RenamePolicy {
                mode: spacestorage_handler_mongodb::rename::RenameInventoryMode::Committed,
                production_profile: true,
            },
            "demo",
            "src",
            "demo",
            "dst",
            false,
        )
        .await;
        assert_eq!(
            renamed.get_f64("ok").unwrap_or(0.0),
            0.0,
            "{kind}: rename must fail: {renamed:?}"
        );
        assert_eq!(
            renamed.get_i32("code").ok(),
            Some(26),
            "{kind}: expected NamespaceNotFound 26, got {renamed:?}"
        );
        let cat = catalog.read().unwrap();
        assert!(
            cat.describe("demo", "src").is_ok(),
            "{kind}: source collection must remain after refused rename"
        );
        assert!(
            cat.get(id, "row-a").unwrap().is_some(),
            "{kind}: source row must remain readable"
        );
        assert!(
            cat.describe("demo", "dst").is_err(),
            "{kind}: target collection must not be created on refused rename"
        );
    }
}

/// `031` INV-004 / FR-012: a sidecar index container whose committed inventory
/// is unavailable must also fail production rename without local fallback and
/// leave both the source collection and its index sidecar intact.
#[tokio::test]
async fn rename_production_sidecar_inventory_failure_does_not_fall_back() {
    let (catalog, id) = docs_catalog();
    let inner = Arc::new(CatalogRowsCommit {
        catalog: Arc::clone(&catalog),
        fail_puts_to: None,
        fail_drops: false,
    });
    let commit: Arc<dyn CommitService> = Arc::clone(&inner) as Arc<dyn CommitService>;
    let index_reply = command::create_indexes(
        &catalog,
        Some(Arc::clone(&commit)),
        "demo",
        "src",
        &doc! {
            "createIndexes": "src",
            "indexes": [ doc! { "key": { "tag": 1i32 }, "name": "tag_1" } ],
        },
        "ONE",
    )
    .await;
    assert_eq!(index_reply.get_f64("ok").unwrap(), 1.0, "{index_reply:?}");
    let limits = spacestorage_compat::LimitServices::built_in();
    let insert = command::insert(
        &catalog,
        &limits,
        Some(Arc::clone(&commit)),
        "demo",
        "src",
        &[doc! { "_id": "x", "tag": "alpha" }],
        true,
        &doc! { "writeConcern": { "w": 1i32 } },
    )
    .await;
    assert_eq!(insert.get_f64("ok").unwrap(), 1.0, "{insert:?}");
    let sidecar_name = spacestorage_query::document_scan::index_sidecar_name("src");
    assert!(
        catalog.read().unwrap().describe("demo", &sidecar_name).is_ok(),
        "sidecar container must exist locally before rename"
    );

    let failing: Arc<dyn CommitService> = Arc::new(FailingInventoryCommit {
        inner: Arc::clone(&inner),
        container: Some(sidecar_name.clone()),
        kind: "not_committed",
    });
    let renamed = command::rename_collection(
        &catalog,
        Some(failing),
        spacestorage_handler_mongodb::rename::RenamePolicy {
            mode: spacestorage_handler_mongodb::rename::RenameInventoryMode::Committed,
            production_profile: true,
        },
        "demo",
        "src",
        "demo",
        "dst",
        false,
    )
    .await;
    assert_eq!(
        renamed.get_f64("ok").unwrap_or(0.0),
        0.0,
        "sidecar inventory failure must fail rename: {renamed:?}"
    );
    assert_eq!(
        renamed.get_i32("code").ok(),
        Some(26),
        "expected NamespaceNotFound 26, got {renamed:?}"
    );
    let cat = catalog.read().unwrap();
    assert!(cat.describe("demo", "src").is_ok(), "source must remain");
    assert!(
        cat.describe("demo", &sidecar_name).is_ok(),
        "source sidecar must remain"
    );
    assert!(cat.get(id, "x").unwrap().is_some(), "source row must remain");
    assert!(
        cat.describe("demo", "dst").is_err(),
        "target collection must not be created"
    );
}

/// `031` INV-004 / FR-012: the historical local-catalog fallback remains
/// available only to non-production labs; lab rename succeeds from the local
/// projection when the commit service reports no committed container record.
#[tokio::test]
async fn rename_lab_allows_local_catalog_fallback_when_inventory_unavailable() {
    let (catalog, id) = docs_catalog();
    let bytes = seed_doc_row(&catalog, id, "row-a");
    let inner = Arc::new(CatalogRowsCommit {
        catalog: Arc::clone(&catalog),
        fail_puts_to: None,
        fail_drops: false,
    });
    let commit: Arc<dyn CommitService> = Arc::new(FailingInventoryCommit {
        inner,
        container: None,
        kind: "not_committed",
    });
    let renamed = command::rename_collection(
        &catalog,
        Some(commit),
        spacestorage_handler_mongodb::rename::RenamePolicy {
            mode: spacestorage_handler_mongodb::rename::RenameInventoryMode::Committed,
            production_profile: false,
        },
        "demo",
        "src",
        "demo",
        "dst",
        false,
    )
    .await;
    assert_eq!(
        renamed.get_f64("ok").unwrap_or(0.0),
        1.0,
        "lab rename must keep local-catalog fallback: {renamed:?}"
    );
    let cat = catalog.read().unwrap();
    assert!(cat.describe("demo", "src").is_err(), "source renamed away");
    let target_id = cat
        .describe("demo", "dst")
        .expect("target collection")
        .id;
    assert_eq!(
        cat.get(target_id, "row-a").unwrap(),
        Some(bytes.as_slice()),
        "target must carry the fallback row"
    );
}

/// `031` INV-004 / FR-012: production configuration refuses the local-catalog
/// inventory mode before any commit work, naming the configuration error.
#[tokio::test]
async fn rename_production_refuses_local_catalog_inventory_mode() {
    let (catalog, id) = docs_catalog();
    seed_doc_row(&catalog, id, "row-a");
    let inner = Arc::new(CatalogRowsCommit {
        catalog: Arc::clone(&catalog),
        fail_puts_to: None,
        fail_drops: false,
    });
    let renamed = command::rename_collection(
        &catalog,
        Some(Arc::clone(&inner) as Arc<dyn CommitService>),
        spacestorage_handler_mongodb::rename::RenamePolicy {
            mode: spacestorage_handler_mongodb::rename::RenameInventoryMode::LocalCatalog,
            production_profile: true,
        },
        "demo",
        "src",
        "demo",
        "dst",
        false,
    )
    .await;
    assert_eq!(renamed.get_f64("ok").unwrap_or(0.0), 0.0, "{renamed:?}");
    assert!(
        renamed
            .get_str("errmsg")
            .unwrap_or("")
            .contains("rename_inventory_local_catalog_refused_in_production"),
        "{renamed:?}"
    );
    let cat = catalog.read().unwrap();
    assert!(cat.describe("demo", "src").is_ok(), "source must remain");
    assert!(cat.describe("demo", "dst").is_err(), "target must not exist");
}
