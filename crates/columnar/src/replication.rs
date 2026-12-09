//! Durable replication queue, lag and catch-up (`025` W4 `T185`,
//! `FR-CH-143/144/145/210`).
//!
//! A replica that is missing a committed part records one **durable** queue
//! entry before it pulls anything. The queue is an append-only JSONL journal
//! (`replication/<group-uuid>/queue.jsonl`) whose every record is `fsync`ed
//! through `spacestorage_storage::blocking::offload`; the part bytes still move
//! through `T184`'s verified `MSG_PART_TRANSFER`, never a second transfer.
//!
//! Recovery is the replay rule, not a separate repair path:
//!
//! * a crash between `enqueue` and the pull leaves the entry and it is retried;
//! * a crash between the durable part publish and `complete` leaves the entry,
//!   and the retried pull recognises the already-published part by identity and
//!   completes without a second publish (`T184` idempotency);
//! * a `complete` tombstone is durable, so a finished part is never repeated.
//!
//! Positions are per `(group, replica)` and append-ordered. The queue records
//! attempts, the last exception, the next attempt time and the in-flight flag,
//! which is exactly what `system.replication_queue` renders.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use spacestorage_storage::blocking::{offload, SeamLog};

use crate::error::ColumnarError;
use crate::part_transfer::PartIdentity;

/// The blocking-seam site name for every queue journal write.
pub const REPLICATION_QUEUE_SITE: &str = "columnar_replication_queue";
/// The queue journal file name inside one group directory.
const QUEUE_FILE: &str = "queue.jsonl";

/// One pending part pull. `position` is the append order within this queue.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct QueueEntry {
    pub position: u64,
    pub namespace: String,
    pub database: String,
    pub table: String,
    pub group: String,
    pub part: PartIdentity,
    pub source_replica: String,
    pub source_node: Uuid,
    pub attempts: u32,
    pub last_exception: String,
    pub postpone_reason: String,
    pub create_time_ms: u64,
    pub last_attempt_time_ms: u64,
    pub next_attempt_time_ms: u64,
    pub in_flight: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum QueueRecord {
    Enqueue { entry: QueueEntry },
    Attempt {
        position: u64,
        time_ms: u64,
    },
    Failed {
        position: u64,
        time_ms: u64,
        error: String,
        next_attempt_time_ms: u64,
    },
    Complete {
        position: u64,
        time_ms: u64,
    },
}

#[derive(Debug, Default)]
struct QueueState {
    /// Active entries in append order. A completed entry is removed; its
    /// position is kept in `tombstones` so a replayed `enqueue` can never
    /// resurrect it.
    entries: Vec<QueueEntry>,
    tombstones: std::collections::BTreeSet<u64>,
    next_position: u64,
}

/// One durable queue for one `(group, replica)` on this node.
pub struct ReplicationQueue {
    group: String,
    path: PathBuf,
    state: Mutex<QueueState>,
}

impl ReplicationQueue {
    /// Open (or create lazily) the queue for `group` under `root`. Existing
    /// records are replayed; only a torn *last* line is ignored, which is the
    /// only line a crash during `fsync` can leave incomplete.
    pub fn open(root: &Path, group: &str) -> Result<Self, ColumnarError> {
        let dir = root
            .join("replication")
            .join(Uuid::new_v5(&Uuid::NAMESPACE_OID, group.as_bytes()).to_string());
        let path = dir.join(QUEUE_FILE);
        let mut state = QueueState::default();
        if let Ok(text) = std::fs::read_to_string(&path) {
            let mut lines = text.lines().peekable();
            while let Some(line) = lines.next() {
                if line.trim().is_empty() {
                    continue;
                }
                match serde_json::from_str::<QueueRecord>(line) {
                    Ok(record) => replay(&mut state, record),
                    Err(error) => {
                        if lines.peek().is_some() {
                            return Err(ColumnarError::bad_argument(
                                "replication_queue_journal",
                                format!(
                                    "a non-final queue record in {} is corrupt: {error}",
                                    path.display()
                                ),
                            ));
                        }
                        // A torn final record was never acknowledged; the caller
                        // re-enqueues or retries from the last durable record.
                    }
                }
            }
        }
        Ok(Self {
            group: group.to_string(),
            path,
            state: Mutex::new(state),
        })
    }

    pub fn group(&self) -> &str {
        &self.group
    }

    /// The active entries in append order.
    pub fn entries(&self) -> Vec<QueueEntry> {
        self.state.lock().entries.clone()
    }

    pub fn len(&self) -> usize {
        self.state.lock().entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Append one entry durably and return it. An entry for the exact same part
    /// identity that is still active is returned unchanged (dedupe by position),
    /// so a repeated catch-up pass does not multiply rows.
    pub async fn enqueue(
        &self,
        seam: &SeamLog,
        namespace: &str,
        database: &str,
        table: &str,
        part: PartIdentity,
        source_replica: &str,
        source_node: Uuid,
        now_ms: u64,
    ) -> Result<QueueEntry, ColumnarError> {
        {
            let state = self.state.lock();
            if let Some(existing) = state
                .entries
                .iter()
                .find(|entry| entry.part == part && entry.group == self.group)
            {
                return Ok(existing.clone());
            }
        }
        let position = {
            let state = self.state.lock();
            state.next_position + 1
        };
        let entry = QueueEntry {
            position,
            namespace: namespace.to_string(),
            database: database.to_string(),
            table: table.to_string(),
            group: self.group.clone(),
            part,
            source_replica: source_replica.to_string(),
            source_node,
            attempts: 0,
            last_exception: String::new(),
            postpone_reason: String::new(),
            create_time_ms: now_ms,
            last_attempt_time_ms: 0,
            next_attempt_time_ms: 0,
            in_flight: false,
        };
        self.append(seam, QueueRecord::Enqueue { entry: entry.clone() })
            .await?;
        {
            let mut state = self.state.lock();
            state.next_position = position;
            state.entries.push(entry.clone());
        }
        Ok(entry)
    }

    /// Record the start of one attempt durably before the pull begins, so a
    /// crash during the pull is visible as an in-flight entry that is retried.
    pub async fn attempt(
        &self,
        seam: &SeamLog,
        position: u64,
        now_ms: u64,
    ) -> Result<(), ColumnarError> {
        self.append(
            seam,
            QueueRecord::Attempt {
                position,
                time_ms: now_ms,
            },
        )
        .await?;
        let mut state = self.state.lock();
        if let Some(entry) = state.entries.iter_mut().find(|entry| entry.position == position) {
            entry.attempts = entry.attempts.saturating_add(1);
            entry.last_attempt_time_ms = now_ms;
            entry.in_flight = true;
            entry.postpone_reason = String::new();
        }
        Ok(())
    }

    /// Record a failed attempt and its declared retry time.
    pub async fn failed(
        &self,
        seam: &SeamLog,
        position: u64,
        now_ms: u64,
        error: &str,
        next_attempt_time_ms: u64,
    ) -> Result<(), ColumnarError> {
        self.append(
            seam,
            QueueRecord::Failed {
                position,
                time_ms: now_ms,
                error: error.to_string(),
                next_attempt_time_ms,
            },
        )
        .await?;
        let mut state = self.state.lock();
        if let Some(entry) = state.entries.iter_mut().find(|entry| entry.position == position) {
            entry.last_exception = error.to_string();
            entry.last_attempt_time_ms = now_ms;
            entry.next_attempt_time_ms = next_attempt_time_ms;
            entry.in_flight = false;
            entry.postpone_reason = "retry_after_backoff".into();
        }
        Ok(())
    }

    /// Tombstone a completed entry durably. Replaying the journal can never
    /// re-enqueue a completed part.
    pub async fn complete(
        &self,
        seam: &SeamLog,
        position: u64,
        now_ms: u64,
    ) -> Result<(), ColumnarError> {
        self.append(
            seam,
            QueueRecord::Complete {
                position,
                time_ms: now_ms,
            },
        )
        .await?;
        let mut state = self.state.lock();
        state.entries.retain(|entry| entry.position != position);
        state.tombstones.insert(position);
        Ok(())
    }

    async fn append(&self, seam: &SeamLog, record: QueueRecord) -> Result<(), ColumnarError> {
        let path = self.path.clone();
        let mut line = serde_json::to_vec(&record).map_err(|error| {
            ColumnarError::bad_argument("replication_queue_journal", error.to_string())
        })?;
        line.push(b'\n');
        offload(seam, REPLICATION_QUEUE_SITE, move || -> Result<(), ColumnarError> {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            use std::io::Write;
            let mut file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)?;
            file.write_all(&line)?;
            file.sync_data()?;
            Ok(())
        })
        .await
        .map_err(|error| ColumnarError::Storage(error.to_string()))?
    }
}

fn replay(state: &mut QueueState, record: QueueRecord) {
    match record {
        QueueRecord::Enqueue { entry } => {
            state.next_position = state.next_position.max(entry.position);
            if state.tombstones.contains(&entry.position) {
                return;
            }
            if state
                .entries
                .iter()
                .any(|existing| existing.position == entry.position)
            {
                return;
            }
            // An entry that was in flight when the process died is retried; the
            // in-flight flag is a *live* attempt marker, not durable truth.
            let mut entry = entry;
            entry.in_flight = false;
            state.entries.push(entry);
        }
        QueueRecord::Attempt { position, time_ms } => {
            if let Some(entry) = state.entries.iter_mut().find(|entry| entry.position == position) {
                entry.attempts = entry.attempts.saturating_add(1);
                entry.last_attempt_time_ms = time_ms;
                entry.in_flight = false;
            }
        }
        QueueRecord::Failed {
            position,
            time_ms,
            error,
            next_attempt_time_ms,
        } => {
            if let Some(entry) = state.entries.iter_mut().find(|entry| entry.position == position) {
                entry.last_exception = error;
                entry.last_attempt_time_ms = time_ms;
                entry.next_attempt_time_ms = next_attempt_time_ms;
                entry.in_flight = false;
                entry.postpone_reason = "retry_after_backoff".into();
            }
        }
        QueueRecord::Complete { position, .. } => {
            state.entries.retain(|entry| entry.position != position);
            state.tombstones.insert(position);
        }
    }
}

/// The node's set of durable queues, one per replication group this node is a
/// member of. Opening the store never scans on a worker: `open` runs the read on
/// the blocking seam.
#[derive(Default)]
pub struct ReplicationStore {
    root: PathBuf,
    queues: Mutex<BTreeMap<String, Arc<ReplicationQueue>>>,
}

impl ReplicationStore {
    pub async fn open(root: &Path, seam: &SeamLog) -> Result<Self, ColumnarError> {
        let base = root.join("replication");
        let root = root.to_path_buf();
        let groups = offload(seam, REPLICATION_QUEUE_SITE, move || -> Result<Vec<String>, ColumnarError> {
            let mut groups = Vec::new();
            let Ok(entries) = std::fs::read_dir(&base) else {
                return Ok(groups);
            };
            for entry in entries.flatten() {
                let file = entry.path().join(QUEUE_FILE);
                let Ok(text) = std::fs::read_to_string(&file) else {
                    continue;
                };
                if let Some(group) = text
                    .lines()
                    .filter_map(|line| serde_json::from_str::<QueueRecord>(line).ok())
                    .find_map(|record| match record {
                        QueueRecord::Enqueue { entry } => Some(entry.group),
                        _ => None,
                    })
                {
                    groups.push(group);
                }
            }
            Ok(groups)
        })
        .await
        .map_err(|error| ColumnarError::Storage(error.to_string()))??;
        let store = Self {
            root,
            queues: Mutex::new(BTreeMap::new()),
        };
        for group in groups {
            let queue = ReplicationQueue::open(&store.root, &group)?;
            store.queues.lock().insert(group, Arc::new(queue));
        }
        Ok(store)
    }

    /// The queue for `group`, created lazily on first use.
    pub fn queue(&self, group: &str) -> Result<Arc<ReplicationQueue>, ColumnarError> {
        if let Some(queue) = self.queues.lock().get(group) {
            return Ok(Arc::clone(queue));
        }
        let queue = Arc::new(ReplicationQueue::open(&self.root, group)?);
        self.queues
            .lock()
            .insert(group.to_string(), Arc::clone(&queue));
        Ok(queue)
    }

    /// Every live queue in deterministic group order.
    pub fn queues(&self) -> Vec<Arc<ReplicationQueue>> {
        self.queues.lock().values().cloned().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn identity(seq: u64) -> PartIdentity {
        PartIdentity {
            table_id: Uuid::from_u128(1),
            part_name: format!("0-{seq}.part"),
            schema_version: 1,
            partition_id: "0".into(),
            level: 0,
            seq,
            rows: 1,
            footer_crc32: seq as u32,
        }
    }

    #[tokio::test]
    async fn queue_survives_restart_and_completed_entries_are_not_replayed() {
        let dir = tempfile::tempdir().unwrap();
        let seam = SeamLog::new();
        let store = ReplicationStore::open(dir.path(), &seam).await.unwrap();
        let queue = store.queue("/g").unwrap();
        let first = queue
            .enqueue(&seam, "default", "default", "t", identity(1), "n0", Uuid::from_u128(9), 1)
            .await
            .unwrap();
        let second = queue
            .enqueue(&seam, "default", "default", "t", identity(2), "n0", Uuid::from_u128(9), 2)
            .await
            .unwrap();
        queue.attempt(&seam, first.position, 3).await.unwrap();
        queue.complete(&seam, first.position, 4).await.unwrap();

        let reopened = ReplicationStore::open(dir.path(), &seam).await.unwrap();
        let queue = reopened.queue("/g").unwrap();
        let entries = queue.entries();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].position, second.position);
        assert_eq!(entries[0].part, identity(2));
        assert_eq!(entries[0].attempts, 0);
        assert!(!entries[0].in_flight);
    }

    #[tokio::test]
    async fn a_torn_final_record_is_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let seam = SeamLog::new();
        let store = ReplicationStore::open(dir.path(), &seam).await.unwrap();
        let queue = store.queue("/g").unwrap();
        queue
            .enqueue(&seam, "default", "default", "t", identity(1), "n0", Uuid::from_u128(9), 1)
            .await
            .unwrap();
        let path = dir
            .path()
            .join("replication")
            .join(Uuid::new_v5(&Uuid::NAMESPACE_OID, b"/g").to_string())
            .join(QUEUE_FILE);
        let mut text = std::fs::read_to_string(&path).unwrap();
        text.push_str("{\"op\":\"enqueue\",\"entry\":{");
        std::fs::write(&path, text).unwrap();
        let reopened = ReplicationStore::open(dir.path(), &seam).await.unwrap();
        assert_eq!(reopened.queue("/g").unwrap().entries().len(), 1);
    }
}
