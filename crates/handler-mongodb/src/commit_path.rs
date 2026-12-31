//! Neutral commit wiring for document rows (`030` phase 8).

use std::sync::Arc;

use spacestorage_commit::{
    CommitError, CommitRequest, CommitService, Committed, Mutation, ReadRequest, ReplicaView,
};
use spacestorage_placement::QuorumLevel as PlacementLevel;
use spacestorage_types::{
    ContainerDefinition, ContainerDefinitionRecord, ContainerId, L3Model, StorageModeChoice,
    TypeError, container_id_for,
};
use std::sync::RwLock;

use crate::error::MongoError;

type SharedCatalog = Arc<RwLock<spacestorage_types::ContainerCatalog>>;

/// A single local pin used when no commit service is wired (conformance lab).
pub fn single_node_view() -> ReplicaView {
    ReplicaView::new(
        [spacestorage_commit::PinnedReplica {
            node_id: uuid::Uuid::nil(),
            durable_eligible: true,
        }],
        StorageModeChoice::Persistent,
    )
}

pub fn map_commit_error(error: CommitError) -> MongoError {
    match error {
        CommitError::QuorumUnsatisfiable { .. } | CommitError::QuorumMiss { .. } => {
            MongoError::quorum_unsatisfiable("write")
        }
        CommitError::ContainerNotFound | CommitError::ContainerNotCommitted => {
            MongoError::namespace_not_found("container")
        }
        other => MongoError::new(2, other.to_string()),
    }
}

pub async fn replica_view_for(
    commit: &Arc<dyn CommitService>,
    namespace: &str,
    container: &str,
) -> Result<ReplicaView, MongoError> {
    commit
        .replica_view(namespace, container)
        .await
        .map_err(map_commit_error)
}

fn parse_level(quorum: &str) -> Option<PlacementLevel> {
    match quorum.to_ascii_uppercase().as_str() {
        "ONE" | "LOCAL_ONE" => Some(PlacementLevel::One),
        "TWO" => Some(PlacementLevel::Two),
        "QUORUM" => Some(PlacementLevel::Quorum),
        "ALL" => Some(PlacementLevel::All),
        other => {
            if let Some(digits) = other
                .strip_prefix("ACKS(")
                .and_then(|s| s.strip_suffix(')'))
            {
                digits.parse().ok().map(PlacementLevel::Acks)
            } else {
                None
            }
        }
    }
}

pub async fn commit_bytes(
    commit: &Arc<dyn CommitService>,
    namespace: &str,
    container: &str,
    key: &[u8],
    bytes: Vec<u8>,
    quorum: &str,
) -> Result<Committed, MongoError> {
    let level = parse_level(quorum);
    let request = CommitRequest {
        namespace: namespace.into(),
        container: container.into(),
        key: key.to_vec(),
        mutation: Mutation::Put(bytes),
        level,
        idempotency: None,
        expected: None,
        leadership: None,
    };
    commit.commit(request).await.map_err(map_commit_error)
}

pub async fn commit_delete(
    commit: &Arc<dyn CommitService>,
    namespace: &str,
    container: &str,
    key: &[u8],
    quorum: &str,
) -> Result<(), MongoError> {
    let level = parse_level(quorum);
    let request = CommitRequest {
        namespace: namespace.into(),
        container: container.into(),
        key: key.to_vec(),
        mutation: Mutation::Delete,
        level,
        idempotency: None,
        expected: None,
        leadership: None,
    };
    commit.commit(request).await.map(|_| ()).map_err(map_commit_error)
}

pub async fn read_point_bytes(
    commit: &Arc<dyn CommitService>,
    namespace: &str,
    container: &str,
    key: &[u8],
    level: PlacementLevel,
) -> Result<Option<Vec<u8>>, MongoError> {
    let result = commit
        .read_point(ReadRequest {
            namespace: namespace.into(),
            container: container.into(),
            key: key.to_vec(),
            level: Some(level),
        })
        .await
        .map_err(map_commit_error)?;
    Ok(result.value)
}

/// Commit a new container definition, then install the local projection (CC-001).
pub async fn create_committed_container(
    commit: &Arc<dyn CommitService>,
    catalog: &SharedCatalog,
    namespace: &str,
    name: &str,
    model: L3Model,
) -> Result<ContainerId, MongoError> {
    let expected_id = container_id_for(namespace, name);
    {
        let cat = catalog.read().unwrap_or_else(|e| e.into_inner());
        if let Ok(existing) = cat.describe(namespace, name) {
            if existing.id == expected_id {
                return Ok(existing.id);
            }
        }
    }
    let record = ContainerDefinitionRecord::new(
        namespace,
        name,
        expected_id,
        ContainerDefinition {
            type_name: model.machine_name().into(),
            mode: StorageModeChoice::Persistent,
            multi_active: false,
            schema: None,
            encryption: None,
        },
        "default",
    );
    let committed_id = commit
        .create_container(record.clone())
        .await
        .map_err(map_commit_error)?;
    let mut cat = catalog.write().unwrap_or_else(|e| e.into_inner());
    match cat.describe(namespace, name) {
        Ok(existing) if existing.id == committed_id => {}
        Ok(_) => {
            return Err(MongoError::new(
                2,
                format!("container_id_mismatch:committed:{committed_id}"),
            ))
        }
        Err(TypeError::NotFound) => {
            cat.install_committed(&record)
                .map_err(|e| MongoError::new(2, e.to_string()))?;
        }
        Err(error) => return Err(MongoError::new(2, error.to_string())),
    }
    Ok(committed_id)
}

/// Replica-visible row set at quorum (used by `renameCollection`, `030` T137).
///
/// INV-004: production (`allow_local_catalog_fallback == false`) refuses to
/// substitute the node-local catalog when the commit service reports the
/// container is not committed/not found. Only lab callers may opt into the
/// local snapshot compatibility path.
pub(crate) async fn inventory_committed_rows(
    commit: &Arc<dyn CommitService>,
    catalog: &SharedCatalog,
    namespace: &str,
    name: &str,
    allow_local_catalog_fallback: bool,
) -> Result<Vec<(Vec<u8>, Vec<u8>)>, MongoError> {
    match commit.inventory_rows(namespace, name).await {
        Ok(rows) => Ok(rows),
        Err(error @ (CommitError::ContainerNotCommitted | CommitError::ContainerNotFound)) => {
            if allow_local_catalog_fallback {
                snapshot_catalog_rows(catalog, namespace, name).ok_or_else(|| {
                    MongoError::namespace_not_found(&format!("{namespace}.{name}"))
                })
            } else {
                Err(map_commit_error(error))
            }
        }
        Err(error) => Err(map_commit_error(error)),
    }
}

/// Snapshot every projected row for a container (lab / non-daemon fallback).
pub(crate) fn snapshot_catalog_rows(
    catalog: &SharedCatalog,
    namespace: &str,
    name: &str,
) -> Option<Vec<(Vec<u8>, Vec<u8>)>> {
    let cat = catalog.read().unwrap_or_else(|e| e.into_inner());
    let id = cat.describe(namespace, name).ok()?.id;
    let keys = cat.keys(id).ok()?;
    let mut rows = Vec::new();
    for key in keys {
        if let Ok(Some(bytes)) = cat.get(id, &key) {
            rows.push((key.into_bytes(), bytes.to_vec()));
        }
    }
    Some(rows)
}

/// Replay rows into a freshly installed committed container projection.
pub(crate) fn project_rows(
    catalog: &SharedCatalog,
    container_id: ContainerId,
    rows: &[(Vec<u8>, Vec<u8>)],
) -> Result<(), MongoError> {
    if rows.is_empty() {
        return Ok(());
    }
    let mut cat = catalog.write().unwrap_or_else(|e| e.into_inner());
    for (key, value) in rows {
        cat.put_committed(container_id, key, value, false)
            .map_err(|e| MongoError::new(2, e.to_string()))?;
    }
    Ok(())
}

/// Durably commit each row under the new committed container identity, then project.
pub(crate) async fn recommit_and_project_rows(
    commit: &Arc<dyn CommitService>,
    catalog: &SharedCatalog,
    namespace: &str,
    name: &str,
    container_id: ContainerId,
    rows: &[(Vec<u8>, Vec<u8>)],
) -> Result<(), MongoError> {
    for (key, value) in rows {
        commit_bytes(commit, namespace, name, key, value.clone(), "QUORUM").await?;
    }
    project_rows(catalog, container_id, rows)
}

/// Drop committed cluster metadata and remove the local projection.
pub async fn drop_committed_container(
    commit: &Arc<dyn CommitService>,
    catalog: &SharedCatalog,
    namespace: &str,
    name: &str,
) -> Result<(), MongoError> {
    commit
        .drop_container(namespace, name)
        .await
        .map_err(map_commit_error)?;
    let mut cat = catalog.write().unwrap_or_else(|e| e.into_inner());
    let _ = cat.drop_container(namespace, name);
    Ok(())
}