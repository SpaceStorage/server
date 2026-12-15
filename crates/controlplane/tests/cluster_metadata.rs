use spacestorage_compat::ProductVersion;
use spacestorage_controlplane::group::GroupId;
use spacestorage_controlplane::{ClusterOp, ControlPlane, Error};
use spacestorage_types::definition::{
    ContainerDefinition, EncryptionAlgorithm, EncryptionDeclaration, EncryptionScope,
    StorageModeChoice,
};
use spacestorage_types::{ContainerDefinitionRecord, container_id_for};
use std::collections::BTreeSet;
use std::sync::Arc;
use tempfile::tempdir;
use uuid::Uuid;

fn definition_record(
    namespace: &str,
    name: &str,
    type_name: &str,
    mode: StorageModeChoice,
    schema: Option<spacestorage_types::ContainerSchema>,
    encryption: Option<EncryptionDeclaration>,
) -> ContainerDefinitionRecord {
    ContainerDefinitionRecord::new(
        namespace,
        name,
        container_id_for(namespace, name),
        ContainerDefinition {
            type_name: type_name.into(),
            mode,
            multi_active: false,
            schema,
            encryption,
        },
        "lab",
    )
}

fn kv_record(namespace: &str, name: &str) -> ContainerDefinitionRecord {
    definition_record(
        namespace,
        name,
        "kv_store",
        StorageModeChoice::Persistent,
        None,
        None,
    )
}

async fn bootstrap(dir: &std::path::Path) -> ControlPlane {
    let node = Uuid::now_v7();
    ControlPlane::bootstrap(
        dir,
        node,
        "n1",
        Uuid::now_v7(),
        "c",
        Arc::new(Vec::new()),
        "inproc://local",
    )
    .await
    .unwrap()
}

async fn commit_index(cp: &ControlPlane) -> u64 {
    cp.raft_status(GroupId::Cluster).await.unwrap().commit_index
}

#[tokio::test]
async fn container_id_mismatch_is_refused_before_any_log_append() {
    let dir = tempdir().unwrap();
    let cp = bootstrap(dir.path()).await;
    let before_snapshot = cp.cluster_snapshot();
    let before_index = commit_index(&cp).await;

    let mut def = kv_record("demo", "kv");
    def.container_id = Uuid::from_u128(0xdead);
    let err = cp
        .append_cluster_forward(ClusterOp::UpsertContainer {
            definition: def,
            initial_replicas: BTreeSet::from([cp.node_id]),
            replication_factor: 1,
            quorum_domain: "lab".into(),
        })
        .await
        .unwrap_err();
    assert!(
        matches!(&err, Error::Msg(msg) if msg.contains("container_id_mismatch")),
        "{err:?}"
    );
    assert_eq!(commit_index(&cp).await, before_index);
    assert!(cp.cluster_snapshot().containers.is_empty());
    assert_eq!(cp.cluster_snapshot().hlc, before_snapshot.hlc);
}

#[tokio::test]
async fn type_too_new_is_refused_before_any_log_append() {
    let dir = tempdir().unwrap();
    let cp = bootstrap(dir.path()).await;
    *cp.validation_version.lock() = ProductVersion::FIRST_BINARY;
    let before_index = commit_index(&cp).await;

    let schema = spacestorage_types::ContainerSchema {
        fields: vec![spacestorage_types::Field {
            name: "ts".into(),
            domain: spacestorage_types::ValueDomain::Timestamp,
            nullable: false,
        }],
    };
    let def = definition_record(
        "demo",
        "ts",
        "timeseries",
        StorageModeChoice::Persistent,
        Some(schema),
        None,
    );
    let err = cp
        .append_cluster_forward(ClusterOp::UpsertContainer {
            definition: def,
            initial_replicas: BTreeSet::from([cp.node_id]),
            replication_factor: 1,
            quorum_domain: "lab".into(),
        })
        .await
        .unwrap_err();
    let text = err.to_string();
    assert!(text.contains("type_too_new"), "{text}");
    assert_eq!(commit_index(&cp).await, before_index);
    assert!(cp.cluster_snapshot().containers.is_empty());
}

#[tokio::test]
async fn drives_encryption_on_memory_is_refused_before_any_log_append() {
    let dir = tempdir().unwrap();
    let cp = bootstrap(dir.path()).await;
    let before_index = commit_index(&cp).await;

    let def = definition_record(
        "demo",
        "mem",
        "kv_store",
        StorageModeChoice::Memory,
        None,
        Some(EncryptionDeclaration {
            algorithm: EncryptionAlgorithm::Aes256Gcm,
            key_ref: "vault://demo/mem".into(),
            scope: EncryptionScope::Drives,
        }),
    );
    let err = cp
        .append_cluster_forward(ClusterOp::UpsertContainer {
            definition: def,
            initial_replicas: BTreeSet::from([cp.node_id]),
            replication_factor: 1,
            quorum_domain: "lab".into(),
        })
        .await
        .unwrap_err();
    let text = err.to_string();
    assert!(
        text.contains("EncryptionScopeInvalid{mode=memory, scope=drives}"),
        "{text}"
    );
    assert_eq!(commit_index(&cp).await, before_index);
    assert!(cp.cluster_snapshot().containers.is_empty());
}

#[tokio::test]
async fn stale_or_skipping_key_lease_term_is_refused_before_any_log_append() {
    let dir = tempdir().unwrap();
    let cp = bootstrap(dir.path()).await;
    let container_id = container_id_for("demo", "kv");
    let holder_a = Uuid::from_u128(1);
    let holder_b = Uuid::from_u128(2);
    cp.append_cluster_forward(ClusterOp::AcquireKeyLease {
        container_id,
        key: b"k".to_vec(),
        holder: holder_a,
        term: 5,
        expires_at_micros: 100,
    })
    .await
    .unwrap();
    let before_index = commit_index(&cp).await;

    // Different holder at the same or a skipping term is refused pre-append.
    for term in [5u64, 7u64] {
        let err = cp
            .append_cluster_forward(ClusterOp::AcquireKeyLease {
                container_id,
                key: b"k".to_vec(),
                holder: holder_b,
                term,
                expires_at_micros: 200,
            })
            .await
            .unwrap_err();
        assert!(
            matches!(&err, Error::Msg(msg) if msg.contains("key_lease_conflict")),
            "{err:?}"
        );
        assert_eq!(commit_index(&cp).await, before_index);
    }
    // Same holder with a lower term is also refused.
    let err = cp
        .append_cluster_forward(ClusterOp::AcquireKeyLease {
            container_id,
            key: b"k".to_vec(),
            holder: holder_a,
            term: 4,
            expires_at_micros: 200,
        })
        .await
        .unwrap_err();
    assert!(matches!(&err, Error::Msg(msg) if msg.contains("key_lease_conflict")));
    assert_eq!(commit_index(&cp).await, before_index);
    let lease = cp
        .cluster_snapshot()
        .key_leases
        .get(&(container_id, b"k".to_vec()))
        .cloned()
        .unwrap();
    assert_eq!(lease.holder, holder_a);
    assert_eq!(lease.term, 5);
}

#[tokio::test]
async fn reload_folds_containers_placements_and_key_leases_byte_equal() {
    let dir = tempdir().unwrap();
    let node_id;
    {
        let cp = bootstrap(dir.path()).await;
        node_id = cp.node_id;
        let def = kv_record("demo", "kv");
        let cid = def.container_id;
        let mut replicas = BTreeSet::new();
        replicas.insert(Uuid::from_u128(1));
        replicas.insert(Uuid::from_u128(2));
        cp.append_cluster_forward(ClusterOp::UpsertContainer {
            definition: def,
            initial_replicas: replicas,
            replication_factor: 2,
            quorum_domain: "lab".into(),
        })
        .await
        .unwrap();
        cp.append_cluster_forward(ClusterOp::AcquireKeyLease {
            container_id: cid,
            key: b"lease-key".to_vec(),
            holder: Uuid::from_u128(3),
            term: 2,
            expires_at_micros: 1234,
        })
        .await
        .unwrap();
        // Force a durable openraft flush/reload boundary.
        let snapshot = cp.cluster_snapshot();
        assert!(!snapshot.containers.is_empty());
        assert!(!snapshot.placements.is_empty());
        assert!(!snapshot.key_leases.is_empty());
        drop(cp);
    }
    let reopened = ControlPlane::open_existing(
        dir.path(),
        node_id,
        "n1",
        true,
        Arc::new(Vec::new()),
        "inproc://local",
    )
    .await
    .unwrap();
    let snapshot = reopened.cluster_snapshot();
    assert_eq!(snapshot.containers.len(), 1);
    assert_eq!(snapshot.placements.len(), 1);
    assert_eq!(snapshot.key_leases.len(), 1);
    let def = snapshot.containers.values().next().unwrap();
    let placement = snapshot.placements.get(&def.container_id).unwrap();
    assert_eq!(placement.generation, 1);
    assert_eq!(placement.replication_factor, 2);
    assert_eq!(placement.quorum_domain, "lab");
    let lease = snapshot
        .key_leases
        .get(&(def.container_id, b"lease-key".to_vec()))
        .unwrap();
    assert_eq!(lease.term, 2);
    assert_eq!(lease.expires_at_micros, 1234);
}
