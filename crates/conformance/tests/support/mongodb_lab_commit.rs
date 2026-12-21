//! In-process commit stub for MongoDB conformance labs (`030`).

use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use spacestorage_commit::{
    CommitError, CommitRequest, CommitService, Committed, CommittedVersion, Interim, Mutation,
    PinnedReplica, ReplicaView,
};
use spacestorage_types::{
    ContainerCatalog, ContainerDefinitionRecord, ContainerId, StorageModeChoice, container_id_for,
};
use uuid::Uuid;

pub struct MongoLabCommit {
    catalog: Arc<RwLock<ContainerCatalog>>,
}

impl MongoLabCommit {
    pub fn new(catalog: Arc<RwLock<ContainerCatalog>>) -> Arc<Self> {
        Arc::new(Self { catalog })
    }
}

#[async_trait]
impl CommitService for MongoLabCommit {
    async fn commit(&self, req: CommitRequest) -> Result<Committed, CommitError> {
        let tombstone = matches!(req.mutation, Mutation::Delete);
        // `026` journaled writes still observe catalog durable hooks. The
        // production commit path projects with `put_committed` and does not
        // re-run those hooks, so the lab stub fires them here when a test
        // installed them (`mongodb_concern::journaled`).
        {
            let mut cat = self.catalog.write().unwrap();
            let id = cat
                .describe(&req.namespace, &req.container)
                .map(|container| container.id)
                .map_err(|_| CommitError::ContainerNotFound)?;
            let key = String::from_utf8_lossy(&req.key);
            match &req.mutation {
                Mutation::Put(bytes) if cat.has_durable_put_hook() => {
                    cat.put(id, key.as_ref(), bytes.clone())
                        .map_err(|e| CommitError::Storage(e.to_string()))?;
                }
                Mutation::Delete if cat.has_durable_delete_hook() => {
                    cat.delete_row(id, key.as_ref())
                        .map_err(|e| CommitError::Storage(e.to_string()))?;
                }
                _ => {}
            }
        }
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