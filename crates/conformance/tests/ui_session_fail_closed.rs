//! `031` FR-013, FR-016 / SC-007: admin sessions fail closed against the live
//! cluster principal projection (missing, disabled, deleted, generation drift).

use spacestorage_conformance::{boot_one_node, seed_session_principal};
use spacestorage_controlplane::ClusterOp;
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

async fn http_session_status(port: u16, cookie: &str) -> (u16, String) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;
    let host = format!("127.0.0.1:{port}");
    let req = format!(
        "GET /v1/auth/session HTTP/1.1\r\nHost: {host}\r\nCookie: {cookie}\r\nConnection: close\r\n\r\n"
    );
    let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    s.write_all(req.as_bytes()).await.unwrap();
    let mut buf = Vec::new();
    s.read_to_end(&mut buf).await.unwrap();
    let text = String::from_utf8_lossy(&buf).into_owned();
    let status = text
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|c| c.parse().ok())
        .unwrap_or(0);
    (status, text)
}

fn mint(node: &Arc<spacestorage_node::Node>, principal_id: Uuid, generation: u64) -> String {
    let mut store = node.sessions.write().unwrap();
    let (hex, _) = store.issue(
        principal_id,
        "ns_admin",
        false,
        generation,
        Duration::from_secs(3600),
    );
    format!("ss_session={hex}")
}

async fn apply_and_sync(node: &Arc<spacestorage_node::Node>, op: ClusterOp) {
    let cp = node.controlplane.read().await.clone().expect("controlplane");
    let index = cp.append_cluster(op).await.expect("append cluster op");
    cp.wait_cluster_applied_at_least(index).await.expect("applied");
    let snapshot = cp.cluster_snapshot();
    spacestorage_node::lifecycle::sync_from_cluster(node, &snapshot).expect("sync");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn session_without_principal_record_is_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let lab = boot_one_node(tmp.path()).await;
    let cookie = mint(&lab.node, Uuid::new_v4(), 0);
    let (status, text) = http_session_status(lab.ports.admin_http, &cookie).await;
    assert_eq!(
        status, 401,
        "missing principal record must fail closed: {text}"
    );
    let (status, _) = http_session_status(
        lab.ports.admin_http,
        &format!("ss_session={}", mint(&lab.node, Uuid::nil(), 0).trim_start_matches("ss_session=")),
    )
    .await;
    assert_eq!(
        status, 401,
        "nil principal id without static-admin shape must fail closed"
    );
    lab.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn session_follows_disable_delete_and_generation() {
    let tmp = tempfile::tempdir().unwrap();
    let lab = boot_one_node(tmp.path()).await;
    let principal_id = Uuid::new_v4();
    seed_session_principal(&lab.node, principal_id, "ns_admin", 0).await;
    let cookie = mint(&lab.node, principal_id, 0);
    let (status, text) = http_session_status(lab.ports.admin_http, &cookie).await;
    assert_eq!(status, 200, "seeded principal session accepted: {text}");

    // Generation drift: token pinned to generation 0 is refused once the
    // projected principal generation advances.
    let record = lab
        .node
        .principals
        .get_by_id(principal_id)
        .expect("seeded principal");
    let mut rotated = record.clone();
    rotated.credential_generation = 1;
    apply_and_sync(&lab.node, ClusterOp::UpsertPrincipal { record: rotated }).await;
    let (status, text) = http_session_status(lab.ports.admin_http, &cookie).await;
    assert_eq!(
        status, 401,
        "session at stale credential generation must fail closed: {text}"
    );
    let fresh = mint(&lab.node, principal_id, 1);
    let (status, text) = http_session_status(lab.ports.admin_http, &fresh).await;
    assert_eq!(status, 200, "session at live generation accepted: {text}");

    // Disable: live session refused immediately after projection.
    apply_and_sync(
        &lab.node,
        ClusterOp::DisablePrincipal { id: principal_id },
    )
    .await;
    let (status, text) = http_session_status(lab.ports.admin_http, &fresh).await;
    assert_eq!(status, 401, "disabled principal session refused: {text}");

    // Re-enable at generation 2 then delete: the session is refused once the
    // principal record is absent.
    let mut reenabled = lab
        .node
        .principals
        .get_by_id(principal_id)
        .expect("disabled principal still present");
    reenabled.enabled = true;
    reenabled.credential_generation = 2;
    apply_and_sync(&lab.node, ClusterOp::UpsertPrincipal { record: reenabled }).await;
    let live = mint(&lab.node, principal_id, 2);
    let (status, text) = http_session_status(lab.ports.admin_http, &live).await;
    assert_eq!(status, 200, "re-enabled principal session accepted: {text}");
    apply_and_sync(&lab.node, ClusterOp::DeletePrincipal { id: principal_id }).await;
    let (status, text) = http_session_status(lab.ports.admin_http, &live).await;
    assert_eq!(status, 401, "deleted principal session refused: {text}");
    lab.shutdown().await;
}
