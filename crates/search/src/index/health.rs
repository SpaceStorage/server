//! Computed `green`/`yellow`/`red` health (`T111`, `T112a`; FR-OS-1301/1317).
//!
//! Health is derived from the real shard table — one entry per shard ordinal,
//! each backed by a durable `manifest.json` and an open [`ShardStore`] — plus
//! the declared replica count. No status is a constant:
//!
//! | Condition | Status |
//! |---|---|
//! | every primary is open/assigned and every declared replica is active | `green` |
//! | every primary is active and at least one replica is unassigned | `yellow` |
//! | at least one primary is not open/assigned | `red` |
//!
//! This extends the Increment-1 accessor (`contracts/http-surface-increment1.md`
//! §5): the tri-state is unchanged for one local shard, and the same derivation
//! now covers every shard of an index and reports a per-shard
//! `unassigned_reason` at `level=shards` (T112a).

use serde_json::{json, Map, Value};

use crate::store::{ShardManifestState, ShardState};

use super::{IndexHandle, IndexMetadata, IndexState};

/// One shard copy's health row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShardHealth {
    pub shard_id: u32,
    /// `true` for the primary copy row.
    pub primary: bool,
    /// `STARTED`, `UNASSIGNED` or `CLOSED`.
    pub state: &'static str,
    /// Why the copy is not `STARTED` (`NODE_LEFT`, `ALLOCATION_FAILED`,
    /// `CLUSTER_BLOCK`, `REPLICA_NOT_ALLOCATED`).
    pub unassigned_reason: Option<&'static str>,
}

impl ShardHealth {
    fn to_json(&self) -> Value {
        let mut row = json!({
            "state": self.state,
            "primary": self.primary,
            "shard": self.shard_id,
        });
        if let Some(reason) = self.unassigned_reason {
            row.as_object_mut()
                .expect("object")
                .insert("unassigned_reason".into(), json!(reason));
        }
        row
    }
}

/// Why one primary copy is not serving.
fn primary_unassigned_reason(metadata: &IndexMetadata, state: ShardState) -> &'static str {
    if metadata.state == IndexState::Closed {
        "CLUSTER_BLOCK"
    } else if !state.assigned {
        "NODE_LEFT"
    } else {
        "ALLOCATION_FAILED"
    }
}

/// The primary-copy rows of an index, one per shard ordinal.
pub fn shard_table(handle: &IndexHandle) -> Vec<ShardHealth> {
    let metadata = handle.metadata();
    handle
        .shard_table()
        .iter()
        .map(|entry| {
            let state = entry.store.state();
            let manifest_state = entry.store.manifest().state;
            let (state_token, reason) = if metadata.state == IndexState::Closed {
                ("CLOSED", Some("CLUSTER_BLOCK"))
            } else if state.open && state.assigned {
                ("STARTED", None)
            } else {
                let reason = if manifest_state == ShardManifestState::Closed {
                    "CLUSTER_BLOCK"
                } else {
                    primary_unassigned_reason(&metadata, state)
                };
                ("UNASSIGNED", Some(reason))
            };
            ShardHealth {
                shard_id: entry.shard_id,
                primary: true,
                state: state_token,
                unassigned_reason: reason,
            }
        })
        .collect()
}

/// The derived cluster colour for one index.
pub fn index_status(metadata: &IndexMetadata, handle: &IndexHandle) -> &'static str {
    let rows = shard_table(handle);
    let active_primaries = rows.iter().filter(|row| row.state == "STARTED").count() as u32;
    if active_primaries < metadata.settings.number_of_shards {
        return "red";
    }
    if metadata.settings.number_of_replicas > 0 {
        // No replica copy is allocated yet: the declared replicas are reported
        // honestly as unassigned, never as active
        // (`contracts/http-surface-increment1.md` §2.1).
        return "yellow";
    }
    "green"
}

/// The `/{index}/_cluster/health` document, computed from the shard table.
pub fn index_health(metadata: &IndexMetadata, handle: &IndexHandle) -> Value {
    let rows = shard_table(handle);
    let shards = metadata.settings.number_of_shards;
    let active_primaries = rows.iter().filter(|row| row.state == "STARTED").count() as u64;
    let unassigned_primaries = u64::from(shards).saturating_sub(active_primaries);
    let unassigned_replicas =
        u64::from(shards).saturating_mul(u64::from(metadata.settings.number_of_replicas));
    let active = active_primaries;
    let stats = handle
        .shard_states()
        .iter()
        .map(|(_, state)| u64::from(state.docs))
        .sum::<u64>();
    json!({
        "status": index_status(metadata, handle),
        "number_of_shards": shards,
        "number_of_replicas": metadata.settings.number_of_replicas,
        "active_primary_shards": active_primaries,
        "active_shards": active,
        "relocating_shards": 0,
        "initializing_shards": 0,
        "unassigned_shards": unassigned_primaries.saturating_add(unassigned_replicas),
        "docs": { "count": stats, "deleted": 0 },
    })
}

/// The per-shard rows `level=shards` carries (`{index: {shards: {ordinal: […]}}}`).
pub fn shards_json(handle: &IndexHandle) -> Value {
    let mut shards: Map<String, Value> = Map::new();
    for row in shard_table(handle) {
        shards.insert(row.shard_id.to_string(), json!([row.to_json()]));
    }
    json!({ "shards": shards })
}

/// `_cat/indices` / `_stats` health for one index (`green|yellow|red`).
pub fn health_colour(metadata: &IndexMetadata, handle: &IndexHandle) -> &'static str {
    index_status(metadata, handle)
}
