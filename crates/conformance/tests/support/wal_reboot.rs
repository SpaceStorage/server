//! Shared boot / reboot helpers for WAL kill→reboot client-content gates.
//!
//! Mirrors the Redis residual pattern: a real `LabNode` with durable storage
//! hooks, clean shutdown, then reopen of the same on-disk config and data dir
//! (`spacestorage_conformance::reboot_lab`).

use std::path::Path;

use spacestorage_conformance::{LabNode, boot_one_node, reboot_lab};

/// Boot the first-binary one-node lab and require storage hooks (WAL) to be open.
pub async fn boot_with_storage(root: &Path) -> LabNode {
    let lab = boot_one_node(root).await;
    assert!(
        lab.node.storage.read().await.is_some(),
        "storage engine must be open for WAL durability"
    );
    lab
}

/// Shut down `lab` and boot again from the same conf + data directory.
///
/// Asserts storage hooks reattach after reopen so subsequent protocol reads
/// exercise the durable catalog path, not a fresh memory-only catalog.
pub async fn reboot_with_storage(lab: LabNode) -> LabNode {
    let lab = reboot_lab(lab).await;
    assert!(
        lab.node.storage.read().await.is_some(),
        "storage engine must reopen after kill→reboot"
    );
    lab
}
