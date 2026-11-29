//! In-process WebDAV endpoint for Suite B local runs (022 T083). Mirrors
//! `handler-s3`'s `s3_listen` example: it boots the **real** `WebDavHandler` on a
//! loopback port so an unmodified HTTP client / stock WebDAV client can drive the
//! dialect without standing up the full daemon (no cluster / master-key /
//! internode+replication boot required by `ValidateOptions::complete_product()`).
//!
//! Credentials: the built-in namespace-bound `demo`/`demo` credential (bound to
//! the `demo` namespace). `WEBDAV_LISTEN` (default `0.0.0.0:9021`),
//! `WEBDAV_MAX_VALUE` (default `1GiB`, scope of the raised Suite B limits),
//! `WEBDAV_MAX_KEY` (default `4KiB`).

use std::sync::{Arc, RwLock};

use spacestorage_compat::{LimitServices, Limits, SessionCounters};
use spacestorage_handler_webdav::WebDavHandler;
use spacestorage_types::ContainerCatalog;
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

fn parse_size(raw: &str) -> Option<u64> {
    let raw = raw.trim();
    let (num, mul) = if let Some(n) = raw.strip_suffix("GiB") {
        (n, 1024 * 1024 * 1024)
    } else if let Some(n) = raw.strip_suffix("MiB") {
        (n, 1024 * 1024)
    } else if let Some(n) = raw.strip_suffix("KiB") {
        (n, 1024)
    } else {
        (raw, 1)
    };
    num.trim()
        .parse::<u64>()
        .ok()
        .map(|n| n.saturating_mul(mul))
}

#[tokio::main]
async fn main() {
    let listen = std::env::var("WEBDAV_LISTEN").unwrap_or_else(|_| "0.0.0.0:9021".into());
    let max_value = std::env::var("WEBDAV_MAX_VALUE")
        .ok()
        .and_then(|s| parse_size(&s))
        .unwrap_or(1024 * 1024 * 1024);
    let max_key = std::env::var("WEBDAV_MAX_KEY")
        .ok()
        .and_then(|s| parse_size(&s))
        .unwrap_or(4 * 1024);

    // Raised object limits for the Suite B large-object rows (mirrors
    // `webdav-limits-raised.conf`); the default `WebDavHandler` namespace is
    // `demo`, matching the built-in `demo`/`demo` credential binding.
    let limits = Limits {
        max_value,
        max_key,
        ..Limits::default()
    };
    let limit_services = LimitServices::with_fixed(Arc::new(SessionCounters::new()), limits);
    let catalog = Arc::new(RwLock::new(ContainerCatalog::new()));
    let handler = Arc::new(WebDavHandler::with_limits(catalog, limit_services));

    let listener = TcpListener::bind(&listen)
        .await
        .unwrap_or_else(|e| panic!("bind {listen}: {e}"));
    eprintln!(
        "webdav_listen {listen} user=demo namespace=demo max_value={max_value} max_key={max_key}"
    );

    let cancel = CancellationToken::new();
    loop {
        let (sock, _) = listener.accept().await.expect("accept");
        let handler = Arc::clone(&handler);
        let cancel = cancel.child_token();
        tokio::spawn(async move {
            handler.serve(sock, cancel).await;
        });
    }
}
