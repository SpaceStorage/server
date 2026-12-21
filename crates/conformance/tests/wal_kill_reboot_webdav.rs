//! Kill → reboot → re-read WebDAV resource content from WAL.

mod support;

use spacestorage_handler_webdav::{WebDavBody, WebDavRequest, dispatch_async};
use support::lab_session::webdav_session;
use support::wal_reboot::{boot_with_storage, commit_container, reboot_with_storage};
use tempfile::tempdir;

fn req<'a>(
    method: &'a str,
    target: &'a str,
    headers: &'a [(String, String)],
    body: &'a [u8],
) -> WebDavRequest<'a> {
    WebDavRequest {
        method,
        target,
        headers,
        body: WebDavBody::Buffered(body),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn wal_kill_reboot_reread_webdav_content() {
    let dir = tempdir().unwrap();
    let lab = boot_with_storage(dir.path()).await;
    commit_container(&lab, "demo", "walcol", "object_collection").await;
    let headers: Vec<(String, String)> = Vec::new();
    let payload = b"wal-webdav-payload";

    {
        let mut s = webdav_session(&lab);
        assert_eq!(
            dispatch_async(&mut s, &req("PUT", "/walcol/f1", &headers, payload)).await.status,
            201
        );
        let get = dispatch_async(&mut s, &req("GET", "/walcol/f1", &headers, b"")).await;
        assert_eq!(get.status, 200);
        assert_eq!(get.body, payload);
    }

    let lab = reboot_with_storage(lab).await;
    {
        let mut s = webdav_session(&lab);
        let get = dispatch_async(&mut s, &req("GET", "/walcol/f1", &headers, b"")).await;
        assert_eq!(get.status, 200, "WebDAV GET must survive kill→reboot");
        assert_eq!(get.body, payload);
    }
    lab.shutdown().await;
}