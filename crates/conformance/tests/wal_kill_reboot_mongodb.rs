//! Kill → reboot → re-read MongoDB document content from WAL.

mod support;

use spacestorage_compat::LimitServices;
use spacestorage_handler_mongodb::bson::{Bson, Document, doc};
use spacestorage_handler_mongodb::command::{find, insert};
use spacestorage_handler_mongodb::cursor::CursorMap;
use std::sync::Arc;
use std::time::Duration;
use support::wal_reboot::{boot_with_storage, commit_container, reboot_with_storage};
use tempfile::tempdir;

fn first_batch(reply: &Document) -> Vec<Document> {
    reply
        .get_document("cursor")
        .expect("cursor reply")
        .get_array("firstBatch")
        .expect("firstBatch")
        .iter()
        .map(|value| value.as_document().cloned().expect("document batch item"))
        .collect()
}

fn commit_service(lab: &spacestorage_conformance::LabNode) -> Option<Arc<dyn spacestorage_commit::CommitService>> {
    let guard = lab.node.commit.read().expect("commit slot");
    guard.as_ref().cloned()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn wal_kill_reboot_reread_mongodb_content() {
    let dir = tempdir().unwrap();
    let lab = boot_with_storage(dir.path()).await;
    commit_container(&lab, "demo", "walcol", "document_store").await;
    let limits = LimitServices::built_in();
    let timeout = Duration::from_secs(30);
    let commit = commit_service(&lab);

    {
        let cat = Arc::clone(&lab.node.catalog);
        let docs = vec![doc! { "_id": "wal1", "v": "wal-mdb-payload" }];
        let reply = insert(
            &cat,
            &limits,
            commit.clone(),
            "demo",
            "walcol",
            &docs,
            true,
            &doc! {},
        )
        .await;
        assert_eq!(reply.get_f64("ok").unwrap_or(0.0), 1.0, "{reply:?}");
        assert_eq!(reply.get_i32("n").unwrap_or(0), 1, "{reply:?}");

        let mut cursors = CursorMap::new();
        let found = find(
            &cat,
            &limits,
            commit.clone(),
            "demo",
            "walcol",
            &doc! { "find": "walcol", "filter": { "_id": "wal1" } },
            &mut cursors,
            timeout,
        )
        .await;
        let batch = first_batch(&found);
        assert_eq!(batch.len(), 1, "{found:?}");
        assert_eq!(batch[0].get_str("v").ok(), Some("wal-mdb-payload"));
    }

    let lab = reboot_with_storage(lab).await;
  let commit = commit_service(&lab);
    {
        let cat = Arc::clone(&lab.node.catalog);
        let mut cursors = CursorMap::new();
        let found = find(
            &cat,
            &limits,
            commit,
            "demo",
            "walcol",
            &doc! { "find": "walcol", "filter": { "_id": "wal1" } },
            &mut cursors,
            timeout,
        )
        .await;
        let batch = first_batch(&found);
        assert_eq!(
            batch.len(),
            1,
            "MongoDB document must survive kill→reboot: {found:?}"
        );
        assert_eq!(batch[0].get_str("v").ok(), Some("wal-mdb-payload"));
        assert_eq!(
            batch[0].get("_id").cloned(),
            Some(Bson::String("wal1".into()))
        );
    }
    lab.shutdown().await;
}