//! Kill → reboot → re-read PostgreSQL client content from WAL.
//!
//! Uses a persistent Document Store (same path as G11) because stock
//! `CREATE TABLE` is memory-mode and is not claimed crash-durable.

mod support;

use support::lab_session::{one_node_pg_settings, pg_exec};
use support::wal_reboot::{boot_with_storage, commit_container, reboot_with_storage};
use tempfile::tempdir;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn wal_kill_reboot_reread_postgresql_content() {
    let dir = tempdir().unwrap();
    let lab = boot_with_storage(dir.path()).await;
    commit_container(&lab, "demo", "wal_docs", "document_store").await;

    let mut settings = one_node_pg_settings();
    pg_exec(
        &lab,
        "INSERT INTO wal_docs VALUES ('row1', '{\"v\":\"wal-pg-payload\"}')",
        &mut settings,
    )
    .await;
    let pre = pg_exec(
        &lab,
        "SELECT * FROM wal_docs WHERE id = 'row1'",
        &mut settings,
    )
    .await;
    assert_eq!(pre.rows.len(), 1, "pre-kill rows={pre:?}");
    assert_eq!(pre.rows[0][0].as_deref(), Some("row1"), "pre-kill={pre:?}");
    assert_eq!(
        pre.rows[0][1].as_deref(),
        Some(r#"{"v":"wal-pg-payload"}"#),
        "pre-kill={pre:?}"
    );

    let lab = reboot_with_storage(lab).await;
    let mut settings = one_node_pg_settings();
    let post = pg_exec(
        &lab,
        "SELECT * FROM wal_docs WHERE id = 'row1'",
        &mut settings,
    )
    .await;
    assert_eq!(
        post.rows.len(),
        1,
        "PG document must survive kill→reboot: {post:?}"
    );
    assert_eq!(post.rows[0][0].as_deref(), Some("row1"), "post={post:?}");
    assert_eq!(
        post.rows[0][1].as_deref(),
        Some(r#"{"v":"wal-pg-payload"}"#),
        "post={post:?}"
    );

    lab.shutdown().await;
}