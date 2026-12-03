//! Cluster, node, `_cat`, task and security services (`Increment 10`).
//!
//! Each submodule derives its document from the engine's real state — the shard
//! table, the published segment generations, the blocking-pool counters and the
//! in-process task registry. Nothing here prints a status, a task row or a node
//! metric that a real accessor did not produce. The HTTP handlers in
//! `handler-elasticsearch` only frame these values.

pub mod cat;
pub mod health;
pub mod nodes;
pub mod reroute;
pub mod state;
pub mod tasks;

/// The cluster name every cluster-scoped document reports.
///
/// This is identity, not status: `contracts/http-surface-increment1.md` §7
/// requires a real cluster identity, and the single process serves one cluster.
pub const CLUSTER_NAME: &str = "spacestorage";

/// The cluster name as a `&str` for the JSON builders.
pub fn cluster_name() -> &'static str {
    CLUSTER_NAME
}

/// Epoch milliseconds from the wall clock (task timestamps and `_cat/count`).
pub fn epoch_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

/// `HH:mm:ss` UTC from epoch milliseconds, the `_cat` time column shape.
pub fn format_epoch(millis: u64) -> String {
    let seconds = millis / 1000;
    let within_day = seconds % 86_400;
    format!(
        "{:02}:{:02}:{:02}",
        within_day / 3600,
        (within_day % 3600) / 60,
        within_day % 60
    )
}
