//! Kill → reboot → re-read S3 object content from WAL.

mod support;

use spacestorage_handler_s3::object_layer::{
    put_object_with_meta_async, read_stored_object, ObjectMeta,
};
use spacestorage_handler_s3::S3Reply;
use support::lab_session::s3_session;
use support::wal_reboot::{boot_with_storage, commit_container, reboot_with_storage};
use tempfile::tempdir;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn wal_kill_reboot_reread_s3_content() {
    let dir = tempdir().unwrap();
    let lab = boot_with_storage(dir.path()).await;
    commit_container(&lab, "demo", "wal-bucket", "object_collection").await;
    let body = b"wal-s3-payload".to_vec();

    {
        let mut s = s3_session(&lab);
        match put_object_with_meta_async(
            &mut s,
            "wal-bucket",
            "obj1",
            body.clone(),
            ObjectMeta::default(),
        )
            .await
        {
            S3Reply::OkHeaders(_) => {}
            other => panic!("pre-kill PutObject: {other:?}"),
        }
        let (_meta, got) =
            read_stored_object(&mut s, "wal-bucket", "obj1").expect("pre-kill GetObject body");
        assert_eq!(got, body);
    }

    let lab = reboot_with_storage(lab).await;
    {
        let mut s = s3_session(&lab);
        let (_meta, got) = read_stored_object(&mut s, "wal-bucket", "obj1")
            .expect("S3 object must survive kill→reboot");
        assert_eq!(got, body);
    }
    lab.shutdown().await;
}