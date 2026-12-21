//! G11 Document Store admin-create + canonical blob via Redis and PostgreSQL.

mod support;

use spacestorage_conformance::boot_one_node;
use spacestorage_handler_redis::{RedisReply, dispatch_async};
use spacestorage_types::L3Model;
use support::lab_session::{one_node_pg_settings, pg_exec, redis_session};
use support::wal_reboot::commit_container;
use tempfile::tempdir;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn g11_document_store_blob_crud() {
    let dir = tempdir().unwrap();
    let lab = boot_one_node(dir.path()).await;

    commit_container(&lab, "demo", "docs", "document_store").await;
    assert_eq!(
        lab.node
            .catalog
            .read()
            .expect("catalog")
            .describe("demo", "docs")
            .expect("describe")
            .model,
        L3Model::DocumentStore
    );

    let mut s = redis_session(&lab, "docs");
    assert!(matches!(
        dispatch_async(&mut s, "AUTH", &["demo", "demo"]).await,
        RedisReply::Ok
    ));
    let set = dispatch_async(&mut s, "SET", &["doc1", r#"{"hello":"world"}"#]).await;
    assert!(matches!(set, RedisReply::Ok), "SET returned {set:?}");
    match dispatch_async(&mut s, "GET", &["doc1"]).await {
        RedisReply::Bulk(Some(v)) => assert_eq!(v, br#"{"hello":"world"}"#),
        other => panic!("G11: expected blob GET, got {other:?}"),
    }
    assert!(matches!(
        dispatch_async(&mut s, "DEL", &["doc1"]).await,
        RedisReply::Integer(1)
    ));
    assert!(
        matches!(
            dispatch_async(&mut s, "JSON.GET", &["doc1"]).await,
            RedisReply::Error(_)
        ),
        "G11: JSON.GET must error on Document Store"
    );

    lab.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn g11_document_store_blob_via_postgresql() {
    let dir = tempdir().unwrap();
    let lab = boot_one_node(dir.path()).await;

    commit_container(&lab, "demo", "docs", "document_store").await;

    let mut settings = one_node_pg_settings();
    pg_exec(
        &lab,
        "INSERT INTO docs VALUES ('doc1', '{\"hello\":\"pg\"}')",
        &mut settings,
    )
    .await;
    let sel = pg_exec(
        &lab,
        "SELECT * FROM docs WHERE id = 'doc1'",
        &mut settings,
    )
    .await;
    assert_eq!(sel.rows.len(), 1);
    assert_eq!(sel.rows[0][0].as_deref(), Some("doc1"));
    assert_eq!(sel.rows[0][1].as_deref(), Some(r#"{"hello":"pg"}"#));

    lab.shutdown().await;
}