//! Index/shard counters (`T055`, `T106`; FR-OS-217).
//!
//! `_cat/indices`, `_stats`, `_segments`, `_recovery` and `_cluster/health`
//! read these. Every number comes from the published generation and the durable
//! manifest of a real shard: document counts are the effective live set (base
//! bitmap minus the delete delta), deleted counts are `max_doc - live`, store
//! bytes are the manifest's segment sizes, and recovery counters are the report
//! `recover_shard` produced when the shard was opened. Nothing here is a
//! request counter or a constant.

use serde_json::{json, Map, Value};
use uuid::Uuid;

use crate::error::SearchError;

use super::{IndexEngine, IndexHandle, IndexMetadata, IndexState};

/// One shard's counters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShardStats {
    pub shard_id: u32,
    /// Effective live documents (base `LIVE` minus the delete delta).
    pub docs: u64,
    /// Documents in the doc-id space that are no longer live.
    pub deleted: u64,
    pub segments: usize,
    pub store_bytes: u64,
    /// `active`, `red` or `closed`.
    pub state: &'static str,
}

impl ShardStats {
    fn to_json(&self) -> Value {
        json!({
            "shard": self.shard_id,
            "state": self.state,
            "docs": { "count": self.docs, "deleted": self.deleted },
            "store": { "size_in_bytes": self.store_bytes },
            "segments": { "count": self.segments },
        })
    }
}

/// One index's counters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexStats {
    pub index: String,
    pub uuid: Uuid,
    pub health: &'static str,
    pub status: &'static str,
    pub docs: u64,
    pub deleted: u64,
    pub segments: usize,
    pub store_bytes: u64,
    pub primary_shards: u32,
    pub replicas: u32,
    pub hidden: bool,
    pub shards: Vec<ShardStats>,
}

impl IndexStats {
    pub fn to_json(&self) -> Value {
        json!({
            "health": self.health,
            "status": self.status,
            "index": self.index,
            "uuid": self.uuid.to_string(),
            "pri": self.primary_shards,
            "rep": self.replicas,
            "docs.count": self.docs,
            "docs.deleted": self.deleted,
            "segments.count": self.segments,
            "store.size": self.store_bytes,
            "pri.store.size": self.store_bytes,
            "hidden": self.hidden,
        })
    }

    /// The `primaries` block `_stats` carries.
    fn primaries_json(&self) -> Value {
        json!({
            "docs": { "count": self.docs, "deleted": self.deleted },
            "store": { "size_in_bytes": self.store_bytes },
            "segments": { "count": self.segments },
        })
    }
}

/// A real shard counter set: pinned generation plus the durable manifest.
pub(crate) fn shard_stats(shard_id: u32, handle: &IndexHandle) -> ShardStats {
    let entry = handle
        .shard_table()
        .iter()
        .find(|entry| entry.shard_id == shard_id)
        .expect("the shard table owns the ordinal");
    let set = entry.store.pin();
    let state = entry.store.state();
    let mut deleted = 0u64;
    for reader in &set.segments {
        let live = set.live_count(reader.segment_id());
        deleted = deleted.saturating_add(u64::from(reader.max_doc()).saturating_sub(live));
    }
    let store_bytes = entry
        .store
        .manifest()
        .segments
        .iter()
        .map(|segment| segment.bytes)
        .sum();
    ShardStats {
        shard_id,
        docs: u64::from(set.num_docs()),
        deleted,
        segments: set.len(),
        store_bytes,
        state: if !state.open {
            "red"
        } else if handle.metadata().state == IndexState::Closed {
            "closed"
        } else {
            "active"
        },
    }
}

impl IndexEngine {
    pub fn index_stats(&self, name: &str) -> Result<IndexStats, SearchError> {
        let handle = self.index(name)?;
        let metadata = handle.metadata();
        let shards: Vec<ShardStats> = handle
            .shard_table()
            .iter()
            .map(|entry| shard_stats(entry.shard_id, &handle))
            .collect();
        let docs = shards.iter().map(|shard| shard.docs).sum();
        let deleted = shards.iter().map(|shard| shard.deleted).sum();
        let segments = shards.iter().map(|shard| shard.segments).sum();
        let store_bytes = shards.iter().map(|shard| shard.store_bytes).sum();
        Ok(IndexStats {
            index: name.to_string(),
            uuid: metadata.uuid,
            health: super::health::index_status(&metadata, &handle),
            status: match metadata.state {
                IndexState::Open => "open",
                IndexState::Closed => "close",
            },
            docs,
            deleted,
            segments,
            store_bytes,
            primary_shards: metadata.settings.number_of_shards,
            replicas: metadata.settings.number_of_replicas,
            hidden: metadata.hidden,
            shards,
        })
    }

    /// Every index's counters, sorted by name.
    pub fn all_stats(&self) -> Result<Vec<IndexStats>, SearchError> {
        self.index_names()
            .iter()
            .map(|name| self.index_stats(name))
            .collect()
    }

    /// `_cat/indices` rows in the documented column set.
    pub fn cat_indices(&self) -> Result<Vec<Value>, SearchError> {
        Ok(self.all_stats()?.iter().map(IndexStats::to_json).collect())
    }

    /// `GET /_stats` and `GET /{index}/_stats`.
    ///
    /// `names` empty means every index. Every counter is read from the shard
    /// table (`FR-OS-217`).
    pub fn stats_json(&self, names: &[String]) -> Result<Value, SearchError> {
        let stats: Vec<IndexStats> = if names.is_empty() {
            self.all_stats()?
        } else {
            names
                .iter()
                .map(|name| self.index_stats(name))
                .collect::<Result<Vec<_>, _>>()?
        };
        let mut indices = Map::new();
        let mut all_docs = 0u64;
        let mut all_deleted = 0u64;
        let mut all_segments = 0usize;
        let mut all_bytes = 0u64;
        let mut shard_total = 0u64;
        let mut shard_successful = 0u64;
        for one in &stats {
            for shard in &one.shards {
                shard_total += 1;
                if shard.state == "active" {
                    shard_successful += 1;
                }
            }
            all_docs += one.docs;
            all_deleted += one.deleted;
            all_segments += one.segments;
            all_bytes = all_bytes.saturating_add(one.store_bytes);
            indices.insert(
                one.index.clone(),
                json!({
                    "uuid": one.uuid.to_string(),
                    "primaries": one.primaries_json(),
                    "total": one.primaries_json(),
                    "shards": one.shards.iter().map(ShardStats::to_json).collect::<Vec<_>>(),
                }),
            );
        }
        let all = json!({
            "docs": { "count": all_docs, "deleted": all_deleted },
            "store": { "size_in_bytes": all_bytes },
            "segments": { "count": all_segments },
        });
        Ok(json!({
            "_shards": {
                "total": shard_total,
                "successful": shard_successful,
                "failed": shard_total.saturating_sub(shard_successful),
            },
            "_all": { "primaries": all, "total": all },
            "indices": indices,
        }))
    }

    /// `GET /_segments` and `GET /{index}/_segments`.
    pub fn segments_json(&self, names: &[String]) -> Result<Value, SearchError> {
        let names: Vec<String> = if names.is_empty() {
            self.index_names()
        } else {
            names.to_vec()
        };
        let mut indices = Map::new();
        for name in names {
            let handle = self.index(&name)?;
            let mut shards = Map::new();
            for entry in handle.shard_table() {
                let set = entry.store.pin();
                let mut segments = Map::new();
                let manifest = entry.store.manifest();
                for reader in &set.segments {
                    let segment_id = reader.segment_id();
                    let live = set.live_count(segment_id);
                    let row = manifest
                        .segments
                        .iter()
                        .find(|row| row.uuid == segment_id);
                    let deleted = u64::from(reader.max_doc()).saturating_sub(live);
                    segments.insert(
                        segment_id.to_string(),
                        json!({
                            "generation": set.generation,
                            "num_docs": live,
                            "deleted_docs": deleted,
                            "size_in_bytes": row.map(|row| row.bytes).unwrap_or(0),
                            "committed": true,
                        }),
                    );
                }
                shards.insert(
                    entry.shard_id.to_string(),
                    json!([{
                        "routing": { "state": entry.store.state().open },
                        "num_committed_segments": set.len(),
                        "num_search_segments": set.len(),
                        "segments": segments,
                    }]),
                );
            }
            indices.insert(name, json!({ "shards": shards }));
        }
        Ok(json!({ "indices": indices }))
    }

    /// `GET /_recovery` and `GET /{index}/_recovery`.
    ///
    /// Recovery counters are the [`crate::store::RecoveryReport`] recorded when
    /// the shard was opened; a freshly created shard reports `EMPTY_STORE`
    /// with zero records rather than a fabricated transfer.
    pub fn recovery_json(&self, names: &[String]) -> Result<Value, SearchError> {
        let names: Vec<String> = if names.is_empty() {
            self.index_names()
        } else {
            names.to_vec()
        };
        let mut indices = Map::new();
        for name in names {
            let handle = self.index(&name)?;
            let mut shards = Map::new();
            for entry in handle.shard_table() {
                let manifest = entry.store.manifest();
                let (kind, records, truncated, duration, generation) = match &entry.recovery {
                    Some(report) => (
                        "EXISTING_STORE",
                        report.recovered_records,
                        report.truncated_tail,
                        report.duration_ms,
                        report.generation,
                    ),
                    None => ("EMPTY_STORE", 0, false, 0, manifest.generation),
                };
                shards.insert(
                    entry.shard_id.to_string(),
                    json!([{
                        "id": entry.shard_id,
                        "type": kind,
                        "stage": "DONE",
                        "primary": true,
                        "source": {},
                        "target": {
                            "id": handle.metadata().uuid.to_string(),
                            "generation": generation,
                        },
                        "time_in_millis": duration,
                        "files": {
                            "recovered": manifest.segments.len(),
                            "total": manifest.segments.len(),
                        },
                        "translog": { "recovered": records },
                        "recovered_records": records,
                        "truncated_tail": truncated,
                    }]),
                );
            }
            indices.insert(name, json!({ "shards": shards }));
        }
        Ok(json!({ "indices": indices }))
    }

    /// The per-shard health rows a `level=shards` response names.
    pub(crate) fn metadata_and_handle(
        &self,
        name: &str,
    ) -> Result<(IndexMetadata, std::sync::Arc<IndexHandle>), SearchError> {
        let handle = self.index(name)?;
        Ok((handle.metadata(), handle))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stats_row_carries_the_documented_columns() {
        let stats = IndexStats {
            index: "orders".into(),
            uuid: Uuid::nil(),
            health: "green",
            status: "open",
            docs: 3,
            deleted: 1,
            segments: 1,
            store_bytes: 120,
            primary_shards: 1,
            replicas: 0,
            hidden: false,
            shards: Vec::new(),
        };
        let row = stats.to_json();
        assert_eq!(row["index"], "orders");
        assert_eq!(row["docs.count"], 3);
        assert_eq!(row["docs.deleted"], 1);
        assert_eq!(row["store.size"], 120);
        assert_eq!(row["pri"], 1);
    }
}
