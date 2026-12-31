use spacestorage_authz::{LoginName, PrincipalRecord};
use spacestorage_authz::principal::ScramVerifier;
use spacestorage_controlplane::{ClusterOp, ControlPlane, Error};
use std::sync::Arc;
use tempfile::tempdir;
use uuid::Uuid;

fn tenant_record(id: Uuid, login: &str, ns: Uuid, password: &str) -> PrincipalRecord {
    let login = LoginName::parse(login).unwrap();
    let mut record = PrincipalRecord {
        id,
        login,
        scram: ScramVerifier {
            salt: vec![1],
            iterations: 4096,
            stored_key: vec![2; 32],
            server_key: vec![3; 32],
        },
        basic: None,
        digest_ha1: Default::default(),
        credential_generation: 1,
        enabled: true,
        bootstrap: false,
        namespace_binding: Some(ns),
        cluster_admin: false,
    };
    record.set_password(password, &["SpaceStorage"], id.as_bytes().to_vec(), 4096);
    record
}

async fn bootstrap(dir: &std::path::Path) -> ControlPlane {
    ControlPlane::bootstrap(
        dir,
        Uuid::now_v7(),
        "n1",
        Uuid::now_v7(),
        "c",
        Arc::new(Vec::new()),
        "inproc://local",
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn principal_and_revocation_survive_snapshot_reload() {
    let dir = tempdir().unwrap();
    let cp = bootstrap(dir.path()).await;
    let pid = Uuid::from_u128(11);
    let ns = Uuid::from_u128(22);
    let record = tenant_record(pid, "tenantreload", ns, "s3cret");
    cp.append_cluster_forward(ClusterOp::UpsertPrincipal { record: record.clone() })
        .await
        .unwrap();
    let snap = cp.cluster_snapshot();
    let stored = snap.principals.get(&pid).unwrap();
    assert!(stored.verify_basic("s3cret"));
    let hash = [9u8; 32];
    cp.append_cluster_forward(ClusterOp::RevokeSession {
        token_hash: hash,
        revoked_at_micros: 456,
    })
    .await
    .unwrap();
    let key = |secret: &str| spacestorage_authz::AccessKeyRecord {
        access_key_id: "AKIADUR".into(),
        secret: secret.into(),
        namespace: Some("demo".into()),
        session_token: Some("session-token".into()),
        grants: spacestorage_authz::Verb::READ | spacestorage_authz::Verb::WRITE,
        login: "tenantreload".into(),
    };
    cp.append_cluster_forward(ClusterOp::UpsertAccessKey {
        record: key("first-secret"),
    })
    .await
    .unwrap();
    cp.append_cluster_forward(ClusterOp::UpsertAccessKey {
        record: key("rotated-secret"),
    })
    .await
    .unwrap();
    let snap = cp.cluster_snapshot();
    assert!(snap.principals.contains_key(&pid));
    assert_eq!(snap.session_revocations.get(&hash), Some(&456));
    assert_eq!(snap.access_keys.get("AKIADUR").unwrap().secret, "rotated-secret");

    let node_id = cp.node_id;
    drop(cp);
    let reloaded = ControlPlane::open_existing(
        dir.path(),
        node_id,
        "n1",
        true,
        Arc::new(Vec::new()),
        "inproc://local",
    )
    .await
    .unwrap();
    let again = reloaded.cluster_snapshot();
    assert!(again.principals.contains_key(&pid));
    assert_eq!(again.session_revocations.get(&hash), Some(&456));
    assert_eq!(
        again.access_keys.get("AKIADUR").unwrap().secret,
        "rotated-secret"
    );
    reloaded
        .append_cluster_forward(ClusterOp::RevokeAccessKey {
            access_key_id: "AKIADUR".into(),
        })
        .await
        .unwrap();
    assert!(reloaded.cluster_snapshot().access_keys.is_empty());
    reloaded
        .append_cluster_forward(ClusterOp::DeletePrincipal { id: pid })
        .await
        .unwrap();
    let after = reloaded.cluster_snapshot();
    assert!(!after.principals.contains_key(&pid));
    assert!(!after.access_keys.values().any(|key| key.login == "tenantreload"));
}

#[tokio::test]
async fn namespace_binding_conflict_refused_before_append() {
    let dir = tempdir().unwrap();
    let cp = bootstrap(dir.path()).await;
    let ns = Uuid::from_u128(77);
    let first = tenant_record(Uuid::from_u128(1), "t1", ns, "p1");
    let second = tenant_record(Uuid::from_u128(2), "t2", ns, "p2");
    cp.append_cluster_forward(ClusterOp::UpsertPrincipal { record: first })
        .await
        .unwrap();
    let before = cp.cluster_snapshot().principals.len();
    let err = cp
        .append_cluster_forward(ClusterOp::UpsertPrincipal { record: second })
        .await
        .unwrap_err();
    assert!(matches!(err, Error::Msg(ref m) if m.contains("namespace_binding_conflict")));
    assert_eq!(cp.cluster_snapshot().principals.len(), before);
}