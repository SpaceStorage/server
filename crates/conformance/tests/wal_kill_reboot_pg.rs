//! Kill → reboot → re-read PostgreSQL client content from WAL.
//!
//! Uses a persistent Document Store (same path as G11) because stock
//! `CREATE TABLE` is memory-mode and is not claimed crash-durable.

mod support;

use spacestorage_compat::DialectProfile;
use spacestorage_handler_postgresql::execute_sql;
use spacestorage_types::{L3Model, StorageModeChoice};
use std::sync::Arc;
use support::wal_reboot::{boot_with_storage, reboot_with_storage};
use tempfile::tempdir;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn wal_kill_reboot_reread_postgresql_content() {
    let dir = tempdir().unwrap();
    let lab = boot_with_storage(dir.path()).await;

    {
        let mut cat = lab.node.catalog.write().expect("catalog");
        cat.create(
            "demo",
            "wal_docs",
            L3Model::DocumentStore,
            false,
            None,
            StorageModeChoice::Persistent,
        )
        .expect("admin-create persistent Document Store");
    }

    let p = DialectProfile::FirstBinary;
    let cat = Arc::clone(&lab.node.catalog);
    execute_sql(
        p,
        &cat,
        "demo",
        "INSERT INTO wal_docs VALUES ('row1', '{\"v\":\"wal-pg-payload\"}')",
    )
    .expect("pre-kill INSERT");
    let pre = execute_sql(p, &cat, "demo", "SELECT * FROM wal_docs WHERE id = 'row1'")
        .expect("pre-kill SELECT");
    assert_eq!(pre.rows.len(), 1, "pre-kill rows={pre:?}");
    assert_eq!(pre.rows[0][0].as_deref(), Some("row1"), "pre-kill={pre:?}");
    assert_eq!(
        pre.rows[0][1].as_deref(),
        Some(r#"{"v":"wal-pg-payload"}"#),
        "pre-kill={pre:?}"
    );

    let lab = reboot_with_storage(lab).await;
    let cat = Arc::clone(&lab.node.catalog);
    let post = execute_sql(p, &cat, "demo", "SELECT * FROM wal_docs WHERE id = 'row1'")
        .expect("post-reboot SELECT");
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
