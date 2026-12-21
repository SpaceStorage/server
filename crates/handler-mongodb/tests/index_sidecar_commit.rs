//! Production-catalog guard: index sidecar writes commit, never synchronous `put`.

use std::sync::{Arc, Mutex, RwLock};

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

struct LabCommit {
    catalog: SharedCatalog,
    requests: Mutex<Vec<CommitRequest>>,
}

impl LabCommit {
    fn new(catalog: SharedCatalog) -> Arc<Self> {
        Arc::new(Self {
            catalog,
            requests: Mutex::new(Vec::new()),
        })
    }
}

#[async_trait]
impl CommitService for LabCommit {
    async fn commit(&self, req: CommitRequest) -> Result<Committed, CommitError> {
        self.requests.lock().unwrap().push(req.clone());
        let tombstone = matches!(req.mutation, Mutation::Delete);
        Ok(Committed {
            container_id: container_id_for(&req.namespace, &req.container),
            key: req.key.clone(),
            version: CommittedVersion {
                op_id: Uuid::from_u128(9),
                hlc: spacestorage_commit::HlcStamp {
                    domain_id: "lab".into(),
                    physical_micros: 1,
                    logical: 0,
                    node_id: Uuid::from_u128(1),
                },
                tombstone,
                token: None,
            },
            durable_acks: 1,
            required: 1,
            non_durable_acks: 0,
            applied_level: spacestorage_commit::QuorumLevel::One,
            crash_durable: true,
            interim: Interim::None,
            idempotent_replay: false,
            attempts: 1,
        })
    }

    async fn read_point(
        &self,
        _req: spacestorage_commit::ReadRequest,
    ) -> Result<spacestorage_commit::ReadResult, CommitError> {
        Err(CommitError::ContainerNotFound)
    }

    async fn replica_view(
        &self,
        _namespace: &str,
        _container: &str,
    ) -> Result<ReplicaView, CommitError> {
        Ok(ReplicaView::new(
            [
                PinnedReplica {
                    node_id: Uuid::from_u128(1),
                    durable_eligible: true,
                },
                PinnedReplica {
                    node_id: Uuid::from_u128(2),
                    durable_eligible: true,
                },
                PinnedReplica {
                    node_id: Uuid::from_u128(3),
                    durable_eligible: true,
                },
            ],
            StorageModeChoice::Persistent,
        ))
    }

    async fn create_container(
        &self,
        record: ContainerDefinitionRecord,
    ) -> Result<ContainerId, CommitError> {
        let mut cat = self.catalog.write().unwrap();
        match cat.describe(&record.namespace, &record.name) {
            Ok(existing) if existing.id == record.container_id => {}
            Ok(_) => return Err(CommitError::ContainerNotCommitted),
            Err(spacestorage_types::TypeError::NotFound) => {
                cat.install_committed(&record)
                    .map_err(|e| CommitError::Storage(e.to_string()))?;
            }
            Err(_) => return Err(CommitError::ContainerNotCommitted),
        }
        Ok(record.container_id)
    }

    async fn drop_container(
        &self,
        namespace: &str,
        container: &str,
    ) -> Result<(), CommitError> {
        self.catalog
            .write()
            .unwrap()
            .drop_container(namespace, container)
            .map_err(|e| CommitError::Storage(e.to_string()))?;
        Ok(())
    }
}

fn production_docs_catalog() -> (SharedCatalog, ContainerId) {
    let mut cat = ContainerCatalog::complete_product().with_production(true);
    let id = cat
        .create(
            "demo",
            "docs",
            L3Model::DocumentStore,
            false,
            None,
            StorageModeChoice::Persistent,
        )
        .expect("collection");
    let catalog = Arc::new(RwLock::new(cat));
    (catalog, id)
}

#[tokio::test]
async fn create_indexes_and_indexed_insert_leave_uncommitted_put_at_zero() {
    let (catalog, _id) = production_docs_catalog();
    assert_eq!(catalog.read().unwrap().uncommitted_put_count(), 0);
    let commit = LabCommit::new(Arc::clone(&catalog));

    let index_reply = command::create_indexes(
        &catalog,
        Some(commit.clone()),
        "demo",
        "docs",
        &doc! {
            "createIndexes": "docs",
            "indexes": [ doc! { "key": { "tag": 1i32 }, "name": "tag_1" } ],
        },
        "ONE",
    )
    .await;
    assert_eq!(index_reply.get_f64("ok").unwrap(), 1.0, "{index_reply:?}");

    let limits = spacestorage_compat::LimitServices::built_in();
    let insert_body = doc! { "writeConcern": { "w": 1i32 } };
    let insert_reply = command::insert(
        &catalog,
        &limits,
        Some(commit),
        "demo",
        "docs",
        &[doc! { "tag": "alpha" }],
        true,
        &insert_body,
    )
    .await;
    assert_eq!(insert_reply.get_f64("ok").unwrap_or(0.0), 1.0, "{insert_reply:?}");

    assert_eq!(
        catalog.read().unwrap().uncommitted_put_count(),
        0,
        "index sidecar and document writes must not attempt synchronous catalog puts"
    );
}