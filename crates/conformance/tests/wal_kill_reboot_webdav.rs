//! Kill → reboot → re-read WebDAV resource content from WAL.

mod support;

use spacestorage_handler_webdav::{SessionState, WebDavBody, WebDavRequest, dispatch};
use std::sync::Arc;
use support::wal_reboot::{boot_with_storage, reboot_with_storage};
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
    let headers: Vec<(String, String)> = Vec::new();
    let payload = b"wal-webdav-payload";

    {
        let mut s = SessionState::demo(Arc::clone(&lab.node.catalog));
        assert_eq!(
            dispatch(&mut s, &req("MKCOL", "/walcol", &headers, b"")).status,
            201
        );
        assert_eq!(
            dispatch(&mut s, &req("PUT", "/walcol/f1", &headers, payload)).status,
            201
        );
        let get = dispatch(&mut s, &req("GET", "/walcol/f1", &headers, b""));
        assert_eq!(get.status, 200);
        assert_eq!(get.body, payload);
    }

    let lab = reboot_with_storage(lab).await;
    {
        let mut s = SessionState::demo(Arc::clone(&lab.node.catalog));
        let get = dispatch(&mut s, &req("GET", "/walcol/f1", &headers, b""));
        assert_eq!(get.status, 200, "WebDAV GET must survive kill→reboot");
        assert_eq!(get.body, payload);
    }
    lab.shutdown().await;
}
