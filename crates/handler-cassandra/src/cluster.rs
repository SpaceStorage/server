//! Cluster behaviour that sits above the local store: hinted handoff, read
//! repair and the status snapshot the admin API serves.
//!
//! Replication itself is owned by [`crate::engine::CassandraEngine`], which
//! fans writes out to the replicas the token ring selects and enforces the
//! requested consistency level. This module adds the two mechanisms that make
//! that fan-out survivable:
//!
//! * **Hinted handoff** — when a replica is down, the coordinator records the
//!   mutation on disk and replays it when the replica returns.
//! * **Read repair** — when replicas disagree on a partition, the coordinator
//!   pushes the newest version back to the stale replicas.
//!
//! Both are in-process: the ring is built from [`CassandraEngine`] handles that
//! were attached with [`CassandraEngine::attach_peer`].

use std::collections::BTreeMap;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

use crate::engine::{CassandraEngine, PeerInfo};
use crate::error::{CassandraError, Result};
use crate::exec::TableAccess;
use crate::store::{Cell, CellKey, Mutation, Partition};

// ---------------------------------------------------------------------------
// Digests
// ---------------------------------------------------------------------------

/// Stable FNV-1a digest of a partition's live content.
///
/// Two replicas that hold the same cells (same values, timestamps, expiries and
/// tombstones) produce the same digest; any divergence changes it.
pub fn partition_digest(partition: &Partition) -> u64 {
    const OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    let mut hash = OFFSET;
    let mut feed = |bytes: &[u8]| {
        for byte in bytes {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(PRIME);
        }
    };
    feed(b"p");
    digest_cell(&mut feed, partition.partition_tombstone.as_ref());
    for (key, cell) in &partition.static_cells {
        feed(b"s");
        feed(key.0.as_bytes());
        feed(b"\0");
        feed(&key.1);
        digest_cell(&mut feed, Some(cell));
    }
    for (key, cell) in &partition.cells {
        feed(b"c");
        feed(&key.clustering);
        feed(b"\0");
        feed(key.column.as_bytes());
        feed(b"\0");
        feed(&key.path);
        digest_cell(&mut feed, Some(cell));
    }
    for tombstone in &partition.range_tombstones {
        feed(b"r");
        feed(&tombstone.start);
        feed(&tombstone.end);
        feed(&tombstone.ts.to_be_bytes());
        feed(&tombstone.deleted_at.to_be_bytes());
    }
    hash
}

fn digest_cell(feed: &mut impl FnMut(&[u8]), cell: Option<&Cell>) {
    let Some(cell) = cell else {
        feed(b"-");
        return;
    };
    feed(cell.ts.to_be_bytes().as_slice());
    match &cell.value {
        Some(value) => {
            feed(b"+");
            feed(value);
        }
        None => feed(b"!"),
    }
    match cell.expires_at {
        Some(expiry) => feed(&expiry.to_be_bytes()),
        None => feed(b"."),
    }
    match cell.deleted_at {
        Some(deleted) => feed(&deleted.to_be_bytes()),
        None => feed(b"."),
    }
}

/// Rebuild a whole-partition mutation from stored data, used by read repair to
/// push the authoritative copy to stale replicas.
pub fn partition_mutation(
    keyspace: &str,
    table: &str,
    key: &[u8],
    partition: &Partition,
    timestamp: i64,
) -> Mutation {
    let mut mutation = Mutation::new(keyspace, table, key.to_vec(), timestamp);
    mutation.partition_tombstone = partition.partition_tombstone.clone();
    mutation.range_tombstones = partition.range_tombstones.clone();
    for (key, cell) in &partition.static_cells {
        mutation.ops.push(crate::store::CellOp {
            key: CellKey {
                clustering: Vec::new(),
                column: key.0.clone(),
                path: key.1.clone(),
            },
            cell: cell.clone(),
            is_static: true,
        });
    }
    for (key, cell) in &partition.cells {
        mutation.ops.push(crate::store::CellOp {
            key: key.clone(),
            cell: cell.clone(),
            is_static: false,
        });
    }
    mutation
}

// ---------------------------------------------------------------------------
// Hinted handoff
// ---------------------------------------------------------------------------

/// One recorded write hint, durable as a JSON line.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HintRecord {
    /// Host id of the replica that was unavailable.
    pub target: String,
    pub recorded_at_ms: i64,
    pub mutation: Mutation,
}

/// Durable hinted-handoff store for one coordinator.
///
/// Hints are appended as JSON lines (`hints.jsonl`). Replaying a target
/// rewrites the file without the replayed records, so a crash between apply and
/// rewrite can duplicate a mutation but never lose one — mutations are
/// idempotent because they carry their write timestamps.
pub struct HintStore {
    path: PathBuf,
    records: Mutex<Vec<HintRecord>>,
}

impl std::fmt::Debug for HintStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HintStore")
            .field("path", &self.path)
            .field("pending", &self.len())
            .finish()
    }
}

impl HintStore {
    pub fn open(root: &Path) -> Result<Self> {
        std::fs::create_dir_all(root)
            .map_err(|e| CassandraError::Storage(format!("create {}: {e}", root.display())))?;
        let path = root.join("hints.jsonl");
        let mut records = Vec::new();
        if path.exists() {
            let raw = std::fs::read_to_string(&path)
                .map_err(|e| CassandraError::Storage(format!("read {}: {e}", path.display())))?;
            for (line_number, line) in raw.lines().enumerate() {
                if line.trim().is_empty() {
                    continue;
                }
                match serde_json::from_str::<HintRecord>(line) {
                    Ok(record) => records.push(record),
                    Err(e) => {
                        // A torn final line is expected after a crash; earlier
                        // records are still valid.
                        tracing::warn!(
                            line = line_number + 1,
                            error = %e,
                            "skipping malformed hint record"
                        );
                    }
                }
            }
        }
        Ok(Self {
            path,
            records: Mutex::new(records),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn len(&self) -> usize {
        self.records.lock().expect("hints").len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Record a mutation for an unavailable replica.
    pub fn record(&self, target: &str, mutation: Mutation) -> Result<()> {
        let record = HintRecord {
            target: target.to_string(),
            recorded_at_ms: crate::store::now_ms(),
            mutation,
        };
        let line = serde_json::to_string(&record)
            .map_err(|e| CassandraError::Storage(format!("serialize hint: {e}")))?;
        {
            let mut file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.path)
                .map_err(|e| CassandraError::Storage(format!("open {}: {e}", self.path.display())))?;
            file.write_all(line.as_bytes())
                .and_then(|_| file.write_all(b"\n"))
                .and_then(|_| file.sync_all())
                .map_err(|e| CassandraError::Storage(format!("write {}: {e}", self.path.display())))?;
        }
        self.records.lock().expect("hints").push(record);
        Ok(())
    }

    /// Hints waiting for one target.
    pub fn pending_for(&self, target: &str) -> Vec<HintRecord> {
        self.records
            .lock()
            .expect("hints")
            .iter()
            .filter(|record| record.target == target)
            .cloned()
            .collect()
    }

    /// Targets with pending hints and how many each holds.
    pub fn backlog(&self) -> BTreeMap<String, usize> {
        let mut out = BTreeMap::new();
        for record in self.records.lock().expect("hints").iter() {
            *out.entry(record.target.clone()).or_insert(0) += 1;
        }
        out
    }

    /// Drop the hints replayed for `target`, rewriting the file atomically.
    pub fn clear_target(&self, target: &str) -> Result<()> {
        {
            let mut records = self.records.lock().expect("hints");
            records.retain(|record| record.target != target);
            let mut body = String::new();
            for record in records.iter() {
                let line = serde_json::to_string(record)
                    .map_err(|e| CassandraError::Storage(format!("serialize hint: {e}")))?;
                body.push_str(&line);
                body.push('\n');
            }
            let tmp = self.path.with_extension("tmp");
            std::fs::write(&tmp, body)
                .and_then(|_| std::fs::rename(&tmp, &self.path))
                .map_err(|e| {
                    CassandraError::Storage(format!("rewrite {}: {e}", self.path.display()))
                })?;
        }
        Ok(())
    }
}

impl CassandraEngine {
    /// Number of hints this coordinator still owes.
    pub fn pending_hints(&self) -> usize {
        self.hints.len()
    }

    pub fn hint_backlog(&self) -> BTreeMap<String, usize> {
        self.hints.backlog()
    }

    /// Replay the hints this coordinator holds for `peer`.
    pub async fn replay_hints(&self, peer: &std::sync::Arc<CassandraEngine>) -> Result<usize> {
        let target = peer.config().node.host_id.to_string();
        let records = self.hints.pending_for(&target);
        if records.is_empty() {
            return Ok(0);
        }
        let mut applied = 0usize;
        for record in &records {
            let store = peer.store(&record.mutation.keyspace, &record.mutation.table)?;
            store
                .write_all(
                    std::slice::from_ref(&record.mutation),
                    crate::store::RowDurability::PrivateWal,
                )
                .await?;
            applied += 1;
        }
        self.hints.clear_target(&target)?;
        Ok(applied)
    }

    /// Try to replay every hint whose target is currently attached.
    pub async fn replay_all_hints(&self) -> usize {
        let mut applied = 0;
        for peer in self.peer_engines() {
            if let Ok(count) = self.replay_hints(&peer).await {
                applied += count;
            }
        }
        applied
    }
}

// ---------------------------------------------------------------------------
// Cluster status
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
pub struct NodeSummary {
    pub host_id: String,
    pub address: String,
    pub datacenter: String,
    pub rack: String,
    pub tokens: Vec<i64>,
    pub up: bool,
    pub local: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct TableSummary {
    pub keyspace: String,
    pub table: String,
    pub partitions: usize,
    pub sstables: usize,
    pub memtable_bytes: usize,
    pub disk_bytes: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct KeyspaceSummary {
    pub keyspace: String,
    pub replication: String,
    pub durable_writes: bool,
    pub tables: usize,
    pub views: usize,
    pub user_types: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct ClusterStatus {
    pub cluster_name: String,
    pub host_id: String,
    pub address: String,
    pub datacenter: String,
    pub rack: String,
    pub schema_version: String,
    pub uptime_ms: i64,
    pub nodes: Vec<NodeSummary>,
    pub keyspaces: Vec<KeyspaceSummary>,
    pub tables: Vec<TableSummary>,
    pub pending_hints: usize,
    pub hint_backlog: BTreeMap<String, usize>,
    pub read_repairs: u64,
    pub prepared_statements: usize,
    pub partitioner: String,
}

impl CassandraEngine {
    /// Snapshot of the cluster as this node sees it. Used by the admin API and
    /// the cluster overview page.
    pub fn cluster_status(&self) -> ClusterStatus {
        let config = self.config();
        let schema = self.schema();
        let local_id = config.node.host_id.to_string();
        let mut nodes = vec![NodeSummary {
            host_id: local_id.clone(),
            address: config.node.address.to_string(),
            datacenter: config.node.datacenter.clone(),
            rack: config.node.rack.clone(),
            tokens: config.node.tokens.clone(),
            up: true,
            local: true,
        }];
        let mut known: Vec<PeerInfo> = config.peers.clone();
        for peer in self.peer_engines() {
            known.push(PeerInfo {
                host_id: peer.config().node.host_id,
                address: peer.config().node.address,
                datacenter: peer.config().node.datacenter.clone(),
                rack: peer.config().node.rack.clone(),
                tokens: peer.config().node.tokens.clone(),
            });
        }
        for peer in &known {
            if peer.host_id.to_string() == local_id {
                continue;
            }
            if nodes.iter().any(|n| n.host_id == peer.host_id.to_string()) {
                continue;
            }
            nodes.push(NodeSummary {
                host_id: peer.host_id.to_string(),
                address: peer.address.to_string(),
                datacenter: peer.datacenter.clone(),
                rack: peer.rack.clone(),
                tokens: peer.tokens.clone(),
                up: self
                    .peer_engines()
                    .iter()
                    .any(|e| e.config().node.host_id == peer.host_id),
                local: false,
            });
        }

        let mut keyspaces = Vec::new();
        let mut tables = Vec::new();
        for keyspace in schema.keyspaces.values() {
            let table_count = keyspace.tables.len();
            let views = keyspace
                .tables
                .values()
                .map(|table| table.views.len())
                .sum::<usize>();
            keyspaces.push(KeyspaceSummary {
                keyspace: keyspace.name.clone(),
                replication: keyspace.replication.describe(),
                durable_writes: keyspace.durable_writes,
                tables: table_count,
                views,
                user_types: keyspace.types.len(),
            });
            for table in keyspace.tables.values() {
                if let Ok(stats) = self
                    .table_stats(&keyspace.name, &table.name)
                    .ok_or_else(|| CassandraError::Storage("missing stats".into()))
                {
                    tables.push(TableSummary {
                        keyspace: keyspace.name.clone(),
                        table: table.name.clone(),
                        partitions: stats.partition_count,
                        sstables: stats.sstable_count,
                        memtable_bytes: stats.memtable_bytes,
                        disk_bytes: stats.disk_bytes,
                    });
                }
            }
        }

        ClusterStatus {
            cluster_name: schema.cluster_name.clone(),
            host_id: local_id,
            address: config.node.address.to_string(),
            datacenter: config.node.datacenter.clone(),
            rack: config.node.rack.clone(),
            schema_version: schema.schema_version.to_string(),
            uptime_ms: self.uptime_ms(),
            nodes,
            keyspaces,
            tables,
            pending_hints: self.pending_hints(),
            hint_backlog: self.hint_backlog(),
            read_repairs: self.read_repair_count(),
            prepared_statements: self.prepared_count(),
            partitioner: "org.apache.cassandra.dht.Murmur3Partitioner".to_string(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Cell;

    fn partition() -> Partition {
        let mut partition = Partition::default();
        partition.cells.insert(
            CellKey {
                clustering: vec![1],
                column: "v".into(),
                path: Vec::new(),
            },
            Cell::value(b"a".to_vec(), 10, None),
        );
        partition
    }

    #[test]
    fn digest_tracks_content() {
        let a = partition();
        let mut b = partition();
        assert_eq!(partition_digest(&a), partition_digest(&b));
        b.cells
            .get_mut(&CellKey {
                clustering: vec![1],
                column: "v".into(),
                path: Vec::new(),
            })
            .unwrap()
            .ts = 11;
        assert_ne!(partition_digest(&a), partition_digest(&b));
    }

    #[test]
    fn partition_mutation_round_trips_every_cell() {
        let partition = partition();
        let mutation =
            partition_mutation("ks", "t", b"pk", &partition, 42);
        assert_eq!(mutation.ops.len(), partition.cells.len());
        assert!(mutation.ops[0].cell.value.is_some());
    }

    #[tokio::test]
    async fn hints_survive_reopen_and_clear() {
        let dir = tempfile::tempdir().unwrap();
        let store = HintStore::open(dir.path()).unwrap();
        let mutation = partition_mutation("ks", "t", b"pk", &partition(), 1);
        store.record("host-a", mutation.clone()).unwrap();
        store.record("host-b", mutation).unwrap();
        assert_eq!(store.len(), 2);
        assert_eq!(store.pending_for("host-a").len(), 1);

        let reopened = HintStore::open(dir.path()).unwrap();
        assert_eq!(reopened.len(), 2);
        reopened.clear_target("host-a").unwrap();
        assert_eq!(reopened.len(), 1);
        let reopened = HintStore::open(dir.path()).unwrap();
        assert_eq!(reopened.len(), 1);
        assert_eq!(reopened.backlog().get("host-b"), Some(&1));
    }
}
