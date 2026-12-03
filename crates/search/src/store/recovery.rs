//! Shard recovery (`T039`, `T043`; `contracts/persistence-v1.md` §6).
//!
//! Order at shard open is fixed and observable:
//!
//! 1. `manifest.json` — a directory without one is `ManifestMissing`, never
//!    guessed.
//! 2. every listed `SGF1` segment — magic, version, CRC, section/field shape.
//! 3. delete deltas — a missing `.del` means "no deletes"; a corrupt one is a
//!    hard refusal.
//! 4. the WAL tail from `local_checkpoint + 1`, stopping at the last complete
//!    CRC-valid record (a truncated tail is reported, earlier acked records are
//!    kept).
//! 5. re-validation failures are reported per document, not dropped silently.
//! 6. orphan `.tmp`, orphan segments, orphan deltas and WAL files wholly below
//!    the checkpoint are reaped.
//!
//! [`replay`] is the pure payload half (no IO), which is what the unit tests
//! drive; [`recover_shard`] is the IO half.

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use serde::Serialize;
use uuid::Uuid;

use spacestorage_storage::wal::{WalRecord, WalRecordType};
use spacestorage_storage::SyncMode;

use super::blocking;
use super::error::StoreError;
use super::manifest::{ShardManifest, ShardPaths, ShardManifestState};
use super::shard::{SegmentSet, ShardStore};
use super::txn::{
    SearchMarker, SearchMarkerRecord, SearchOp, SearchTxn, MARKER_MAGIC, TXN_MAGIC,
};
use crate::seg::{DeleteDelta, SegmentReader};

/// One replayed document operation and its WAL position.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplayedOp {
    /// The record's LSN.
    pub lsn: u64,
    /// The record's stamp.
    pub stamp: u64,
    /// The decoded transaction.
    pub txn: SearchTxn,
}

/// One replayed checkpoint marker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplayedMarker {
    /// The record's LSN.
    pub lsn: u64,
    /// The decoded marker.
    pub marker: SearchMarkerRecord,
}

/// The state [`replay`] reconstructs from a WAL record slice.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RecoveryState {
    /// Document operations after the replay start point, in WAL order.
    pub ops: Vec<ReplayedOp>,
    /// Checkpoint markers after the replay start point.
    pub markers: Vec<ReplayedMarker>,
    /// The last replayable LSN.
    pub last_lsn: u64,
    /// Whether the input ended in a truncated record.
    pub truncated_tail: bool,
    /// The next sequence number to allocate.
    pub next_seq_no: u64,
    /// The highest primary term seen.
    pub primary_term: u64,
}

impl RecoveryState {
    /// The live document set the replay reconstructs: later operations replace
    /// earlier ones and a delete removes the id. This is the "same live set"
    /// the crash assertion compares.
    pub fn live_docs(&self) -> BTreeMap<String, ReplayedOp> {
        let mut live: BTreeMap<String, ReplayedOp> = BTreeMap::new();
        for op in &self.ops {
            match op.txn.op {
                SearchOp::Delete => {
                    live.remove(&op.txn.doc_id);
                }
                SearchOp::Index | SearchOp::Create | SearchOp::Update => {
                    live.insert(op.txn.doc_id.clone(), op.clone());
                }
            }
        }
        live
    }

    /// The highest `seq_no` carried by any replayed transaction.
    pub fn seq_no_high(&self) -> u64 {
        self.ops
            .iter()
            .map(|op| op.txn.seq_no)
            .max()
            .unwrap_or(0)
    }

    /// The highest `seq_no_high` of any replayed `Flush` marker.
    pub fn flush_checkpoint(&self) -> Option<u64> {
        self.markers
            .iter()
            .filter(|marker| marker.marker.marker == SearchMarker::Flush)
            .map(|marker| marker.marker.seq_no_high)
            .max()
    }
}

/// A lifecycle stage at which a `SIGKILL` may land (T119/T125).
///
/// The names are the `OS_CRASH_SCENARIO` values the crash harness uses, so a
/// report names the real stage instead of "during write".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum CrashPoint {
    /// After the WAL append returns but before the handler acked the client.
    Acknowledged,
    /// While the translog append is being written (a torn tail).
    TranslogAppend,
    /// After the new segment file exists but before the manifest commit.
    Refresh,
    /// After the flush marker but before the checkpoint manifest write.
    Flush,
    /// After the merged segment exists but before the commit and input delete.
    Merge,
    /// While the snapshot files are being copied.
    Snapshot,
}

impl CrashPoint {
    /// Every stage the release-gate matrix exercises.
    pub const ALL: [CrashPoint; 6] = [
        Self::Acknowledged,
        Self::TranslogAppend,
        Self::Refresh,
        Self::Flush,
        Self::Merge,
        Self::Snapshot,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Acknowledged => "acknowledged",
            Self::TranslogAppend => "translog_append",
            Self::Refresh => "refresh",
            Self::Flush => "flush",
            Self::Merge => "merge",
            Self::Snapshot => "snapshot",
        }
    }
}

impl fmt::Display for CrashPoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Trim WAL files wholly at or below `checkpoint`, keeping the newest file.
///
/// Called by [`super::flush::flush`] after the checkpoint manifest is durable:
/// records a flush covered are no longer needed for replay, and a whole file
/// below the checkpoint can be removed instead of waiting for the next
/// rotation. The newest file is always kept because it may be the active one.
pub fn trim_wal_below(paths: &ShardPaths, checkpoint: u64) -> Result<Vec<String>, StoreError> {
    if checkpoint == 0 {
        return Ok(Vec::new());
    }
    let images = read_wal_images(paths)?;
    if images.len() <= 1 {
        return Ok(Vec::new());
    }
    reap_old_wal(paths, &images, checkpoint)
}

/// A per-document mapping refusal recorded during replay.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MappingFailure {
    /// The document id.
    pub doc_id: String,
    /// The JSON pointer or field that failed.
    pub pointer: String,
    /// The mapper's reason.
    pub reason: String,
}

/// The `_recovery` report (`persistence-v1` §6).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RecoveryReport {
    /// The shard ordinal.
    pub shard: u32,
    /// `active`, `red` or `closed`.
    pub state: String,
    /// How many WAL records were applied.
    pub recovered_records: usize,
    /// Whether replay stopped at a truncated record.
    pub truncated_tail: bool,
    /// Per-document mapping refusals.
    pub mapping_failures: Vec<MappingFailure>,
    /// Wall-clock recovery duration.
    pub duration_ms: u64,
    /// The manifest generation recovery published.
    pub generation: u64,
    /// The durable checkpoint replay started after.
    pub local_checkpoint: u64,
    /// The last WAL LSN observed, replayed or not.
    pub last_lsn: u64,
    /// Files removed as orphans.
    pub reaped: Vec<String>,
}

impl RecoveryReport {
    /// The JSON body `_recovery` returns.
    pub fn to_json(&self) -> String {
        serde_json::to_string(self).expect("recovery report has no map keys")
    }

    /// The `_cluster/health` colour.
    pub fn health(&self) -> &'static str {
        if self.state == "active" {
            "green"
        } else {
            "red"
        }
    }
}

impl fmt::Display for RecoveryReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "shard={} state={} records={} truncated_tail={} generation={}",
            self.shard,
            self.state,
            self.recovered_records,
            self.truncated_tail,
            self.generation
        )
    }
}

/// Replay a slice of WAL records, refusing anything this build cannot name.
///
/// The record's payload magic decides the format (`OSX1` transaction, `OSM1`
/// marker); a payload with any other magic — or a transaction under a marker
/// record type — is [`StoreError::RecordRefused`] with the magic named.
pub fn replay(records: &[WalRecord]) -> Result<RecoveryState, StoreError> {
    let mut state = RecoveryState::default();
    for record in records {
        state.last_lsn = state.last_lsn.max(record.lsn);
        let magic: [u8; 4] = record
            .payload
            .get(0..4)
            .map(|bytes| bytes.try_into().expect("4 bytes"))
            .unwrap_or([0u8; 4]);
        match magic {
            m if m == TXN_MAGIC => {
                if !matches!(record.ty, WalRecordType::Put | WalRecordType::Delete) {
                    return Err(StoreError::RecordRefused {
                        magic: "OSX1".into(),
                        version: 1,
                        op: record.ty as u8,
                    });
                }
                let txn = SearchTxn::from_record(record)?;
                state.next_seq_no = state.next_seq_no.max(txn.seq_no.saturating_add(1));
                state.primary_term = state.primary_term.max(txn.primary_term);
                state.ops.push(ReplayedOp {
                    lsn: record.lsn,
                    stamp: record.stamp,
                    txn,
                });
            }
            m if m == MARKER_MAGIC => {
                if record.ty != WalRecordType::TxnMarker {
                    return Err(StoreError::RecordRefused {
                        magic: "OSM1".into(),
                        version: 1,
                        op: record.ty as u8,
                    });
                }
                let marker = SearchMarkerRecord::from_record(record)?;
                state.markers.push(ReplayedMarker {
                    lsn: record.lsn,
                    marker,
                });
            }
            other => {
                return Err(StoreError::RecordRefused {
                    magic: String::from_utf8_lossy(&other).into_owned(),
                    version: 0,
                    op: record.ty as u8,
                });
            }
        }
    }
    if let Some(checkpoint) = state.flush_checkpoint() {
        state.next_seq_no = state.next_seq_no.max(checkpoint.saturating_add(1));
    }
    Ok(state)
}

/// Replay a raw WAL segment image: framing first ([`spacestorage_storage::wal`]),
/// then the payloads. A torn tail is reported, not fatal.
pub fn replay_bytes(bytes: &[u8], drive_id: &str) -> Result<RecoveryState, StoreError> {
    let (records, torn) = spacestorage_storage::wal::replay_segment(bytes, drive_id)?;
    let mut state = replay(&records)?;
    state.truncated_tail = torn > 0;
    Ok(state)
}

/// The outcome of [`recover_shard`].
#[derive(Debug)]
pub struct RecoveredShard {
    /// The open store.
    pub store: ShardStore,
    /// The `_recovery` report.
    pub report: RecoveryReport,
}

/// Open a shard whose manifest already exists, verify its segments, load the
/// delete deltas, replay the WAL tail and reap orphans (`persistence-v1` §6).
pub async fn recover_shard(
    paths: ShardPaths,
    index_uuid: Uuid,
    shard_id: u32,
    sync: SyncMode,
    node_id: &str,
) -> Result<RecoveredShard, StoreError> {
    let started = Instant::now();
    let mut reaped = Vec::new();

    // 1. Manifest.
    let manifest = ShardManifest::read(&paths.shard_dir)?;
    if manifest.index_uuid != index_uuid {
        return Err(StoreError::ManifestCorrupt {
            path: paths.manifest_path().display().to_string(),
            detail: format!(
                "manifest names index {} but the catalog routed {}",
                manifest.index_uuid, index_uuid
            ),
        });
    }
    if manifest.shard_id != shard_id {
        return Err(StoreError::ManifestCorrupt {
            path: paths.manifest_path().display().to_string(),
            detail: format!(
                "manifest names shard {} but {} was opened",
                manifest.shard_id, shard_id
            ),
        });
    }

    // 2. Segments (mmap through the seam) and 3. delete deltas.
    let mut set = SegmentSet::new(manifest.generation);
    for row in &manifest.segments {
        let path = paths.segment_path(row.uuid);
        if !blocking::exists("segment_stat", &path) {
            return Err(StoreError::SegmentMissing {
                segment: row.uuid.to_string(),
                path: path.display().to_string(),
            });
        }
        let reader = Arc::new(SegmentReader::open(&path)?);
        set.push(Arc::clone(&reader));
        set.set_level(row.uuid, row.level);
        if let Some(relative) = &row.deletes {
            let delta_path = paths.shard_dir.join(relative);
            if blocking::exists("delete_delta_stat", &delta_path) {
                let bytes = blocking::read_file("delete_delta_read", &delta_path)?;
                let delta = DeleteDelta::decode(&bytes).map_err(|error| {
                    StoreError::DeleteDeltaCorrupt {
                        path: delta_path.display().to_string(),
                        detail: error.to_string(),
                    }
                })?;
                set.set_delete(row.uuid, delta);
            }
        }
    }

    // 4. WAL tail. Read the segment images before the WAL takes ownership of
    // the directory so a torn tail can be reported with its byte count.
    let wal_bytes = read_wal_images(&paths)?;
    let mut tail_records = Vec::new();
    let mut truncated_tail = false;
    let mut highest_lsn = manifest.local_checkpoint;
    for (name, bytes) in &wal_bytes {
        match spacestorage_storage::wal::replay_segment(bytes, &format!("search-{index_uuid}")) {
            Ok((records, torn)) => {
                truncated_tail |= torn > 0;
                for record in records {
                    highest_lsn = highest_lsn.max(record.lsn);
                    if record.lsn > manifest.local_checkpoint {
                        tail_records.push(record);
                    }
                }
            }
            Err(error) => {
                return Err(StoreError::Wal {
                    detail: format!("{name}: {error}"),
                });
            }
        }
    }
    let replayed = blocking::offload_result(blocking::SITE_RECOVERY_REPLAY, move || {
        replay(&tail_records)
    })
    .await
    .map_err(|error| StoreError::Wal {
        detail: format!("recovery replay was not scheduled: {error}"),
    })??;

    // 6. Orphans: `.tmp` outputs, segments and deltas the manifest does not
    // list, and WAL files wholly below the checkpoint.
    reaped.extend(reap_orphans(&paths, &manifest)?);
    reaped.extend(reap_old_wal(&paths, &wal_bytes, manifest.local_checkpoint)?);

    // 5. Mapping re-validation is the index layer's job (it holds the mapping);
    // the store reports an empty list rather than claiming a check it cannot do.
    let mapping_failures = Vec::new();

    let wal = ShardStore::prepare_wal(&paths, index_uuid, sync, node_id).await?;
    let store = ShardStore::from_parts(paths.clone(), manifest.clone(), wal, set, true);

    // Rebuild the in-memory tail and mark the shard active. A manifest that was
    // already `red` stays red: recovery never erases a known failure.
    let state = match manifest.state {
        ShardManifestState::Red => "red",
        _ => "active",
    };
    let report = RecoveryReport {
        shard: shard_id,
        state: state.to_string(),
        recovered_records: replayed.ops.len(),
        truncated_tail,
        mapping_failures,
        duration_ms: started.elapsed().as_millis() as u64,
        generation: store.generation(),
        local_checkpoint: manifest.local_checkpoint,
        last_lsn: highest_lsn.max(replayed.last_lsn),
        reaped,
    };
    Ok(RecoveredShard { store, report })
}

/// Read every WAL image of a shard and replay all of it. Used by tests and by
/// a `_flush`/`_recovery` diagnostic; `recover_shard` itself replays only the
/// tail past the checkpoint.
pub fn read_wal_state(paths: &ShardPaths, index_uuid: Uuid) -> Result<RecoveryState, StoreError> {
    let mut records = Vec::new();
    for (name, bytes) in read_wal_images(paths)? {
        let (mut parsed, _torn) =
            spacestorage_storage::wal::replay_segment(&bytes, &format!("search-{index_uuid}"))
                .map_err(|error| StoreError::Wal {
                    detail: format!("{name}: {error}"),
                })?;
        records.append(&mut parsed);
    }
    replay(&records)
}

fn read_wal_images(paths: &ShardPaths) -> Result<Vec<(String, Vec<u8>)>, StoreError> {
    let mut images = Vec::new();
    for path in blocking::read_dir("wal_scan", &paths.wal_dir())? {
        if path.extension().and_then(|ext| ext.to_str()) != Some("wal") {
            continue;
        }
        let bytes = blocking::read_file("wal_read", &path)?;
        images.push((path.display().to_string(), bytes));
    }
    Ok(images)
}

fn reap_orphans(paths: &ShardPaths, manifest: &ShardManifest) -> Result<Vec<String>, StoreError> {
    let listed: HashMap<Uuid, ()> = manifest
        .segments
        .iter()
        .map(|segment| (segment.uuid, ()))
        .collect();
    let mut removed = Vec::new();

    for path in blocking::read_dir("seg_scan", &paths.segments_dir())? {
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("")
            .to_string();
        let is_tmp = name.ends_with(".tmp");
        let stem = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or("")
            .trim_end_matches(".seg");
        let known = Uuid::parse_str(stem).ok().is_some_and(|uuid| listed.contains_key(&uuid));
        if is_tmp || !known {
            if blocking::remove_file("orphan_reap", &path)? {
                removed.push(name);
            }
        }
    }

    let delta_listed: HashMap<Uuid, ()> = manifest
        .segments
        .iter()
        .filter(|segment| segment.deletes.is_some())
        .map(|segment| (segment.uuid, ()))
        .collect();
    for path in blocking::read_dir("delete_scan", &paths.deletes_dir())? {
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("")
            .to_string();
        let is_tmp = name.ends_with(".tmp");
        let stem = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or("");
        let known = Uuid::parse_str(stem)
            .ok()
            .is_some_and(|uuid| delta_listed.contains_key(&uuid));
        if is_tmp || !known {
            if blocking::remove_file("orphan_reap", &path)? {
                removed.push(name);
            }
        }
    }

    let manifest_tmp = blocking::temp_path_for(&paths.manifest_path());
    if blocking::exists("orphan_stat", &manifest_tmp) {
        if blocking::remove_file("orphan_reap", &manifest_tmp)? {
            removed.push("manifest.json.tmp".into());
        }
    }
    Ok(removed)
}

fn reap_old_wal(
    paths: &ShardPaths,
    images: &[(String, Vec<u8>)],
    checkpoint: u64,
) -> Result<Vec<String>, StoreError> {
    if images.len() <= 1 || checkpoint == 0 {
        return Ok(Vec::new());
    }
    // The newest file by the fixed-width name is kept; an older file may be
    // removed only when every record in it is at or below the checkpoint.
    let mut sorted: Vec<&(String, Vec<u8>)> = images.iter().collect();
    sorted.sort_by(|left, right| left.0.cmp(&right.0));
    sorted.pop();
    let mut removed = Vec::new();
    for (name, bytes) in sorted {
        let parsed = spacestorage_storage::wal::replay_segment(bytes, "search-reap");
        let below = parsed
            .map(|(records, torn)| torn == 0 && records.iter().all(|record| record.lsn <= checkpoint))
            .unwrap_or(false);
        if below {
            let path = PathBuf::from(name);
            if blocking::remove_file("wal_reap", &path)? {
                removed.push(
                    path.file_name()
                        .and_then(|file| file.to_str())
                        .unwrap_or("")
                        .to_string(),
                );
            }
        }
    }
    let _ = paths;
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::seg::{
        FieldInput, LiveDocs, SegmentConfig, SegmentWriter, StoredFields, TypeId,
    };
    use tempfile::tempdir;

    fn record(txn: &SearchTxn, lsn: u64) -> WalRecord {
        WalRecord {
            lsn,
            container_id: Uuid::now_v7(),
            stamp: 0,
            ty: txn.op.record_type(),
            payload: txn.encode(),
        }
    }

    fn marker_record(marker: &SearchMarkerRecord, lsn: u64) -> WalRecord {
        WalRecord {
            lsn,
            container_id: Uuid::now_v7(),
            stamp: 0,
            ty: WalRecordType::TxnMarker,
            payload: marker.encode(),
        }
    }

    #[test]
    fn replay_rebuilds_the_same_live_set() {
        let records = vec![
            record(&SearchTxn::index("a", 1, 1, br#"{"v":1}"#.to_vec()), 1),
            record(&SearchTxn::index("b", 2, 1, br#"{"v":2}"#.to_vec()), 2),
            record(&SearchTxn::index("a", 3, 1, br#"{"v":3}"#.to_vec()), 3),
            record(&SearchTxn::delete("b", 4, 1), 4),
            marker_record(&SearchMarkerRecord::new(SearchMarker::Refresh, 1, 4), 5),
        ];
        let state = replay(&records).unwrap();
        assert_eq!(state.ops.len(), 4);
        assert_eq!(state.markers.len(), 1);
        assert_eq!(state.truncated_tail, false);
        assert_eq!(state.next_seq_no, 5);
        let live = state.live_docs();
        assert_eq!(live.len(), 1);
        assert_eq!(live["a"].txn.source.as_deref(), Some(br#"{"v":3}"#.as_slice()));
        assert!(!live.contains_key("b"));
        assert_eq!(state.last_lsn, 5);
    }

    #[test]
    fn a_truncated_tail_is_discarded_without_losing_acked_records() {
        let first = record(&SearchTxn::index("a", 1, 1, br#"{"v":1}"#.to_vec()), 1);
        let second = record(&SearchTxn::index("b", 2, 1, br#"{"v":2}"#.to_vec()), 2);
        let mut bytes = spacestorage_storage::wal::encode_segment_header(1, "drive", "node");
        for record in [&first, &second] {
            bytes.extend_from_slice(&spacestorage_storage::wal::encode_record(record));
        }
        bytes.truncate(bytes.len() - 3);
        let state = replay_bytes(&bytes, "drive").unwrap();
        assert!(state.truncated_tail);
        assert_eq!(state.ops.len(), 1);
        assert_eq!(state.ops[0].txn.doc_id, "a");
    }

    #[test]
    fn an_unknown_record_type_is_refused_by_name() {
        let unknown = WalRecord {
            lsn: 1,
            container_id: Uuid::now_v7(),
            stamp: 0,
            ty: WalRecordType::Put,
            payload: b"ZZZZ\x01\x00\x01".to_vec(),
        };
        let error = replay(&[unknown]).unwrap_err();
        assert!(matches!(error, StoreError::RecordRefused { .. }));
        assert!(error.to_string().contains("ZZZZ"));

        // A transaction under a marker record type is refused too.
        let mut txn_record = record(&SearchTxn::index("a", 1, 1, b"{}".to_vec()), 1);
        txn_record.ty = WalRecordType::TxnMarker;
        let error = replay(&[txn_record]).unwrap_err();
        assert!(matches!(error, StoreError::RecordRefused { .. }));
    }

    fn merge_two_segments(index: Uuid, set: &SegmentSet) -> Vec<u8> {
        let reader = &set.segments[0];
        let stored = reader.stored().unwrap();
        let mut entries = Vec::new();
        let mut doc = 0u32;
        for source in &set.segments {
            let column = source.stored().unwrap();
            for old in 0..source.max_doc() {
                if let Some(bytes) = column.get(old) {
                    entries.push((doc, bytes.to_vec()));
                }
                doc += 1;
            }
        }
        let _ = stored;
        SegmentWriter::new(SegmentConfig::new(index, 0).with_segment(Uuid::now_v7()))
            .max_doc(doc)
            .doc_count(doc)
            .stored(StoredFields::from_entries(entries).unwrap())
            .live(LiveDocs::all_live(doc))
            .assemble()
            .unwrap()
            .bytes
    }

    fn make_segment(index: Uuid) -> Vec<u8> {
        let stored = StoredFields::from_entries([(0u32, br#"{"t":"a"}"#.to_vec())]).unwrap();
        SegmentWriter::new(SegmentConfig::new(index, 0))
            .max_doc(1)
            .doc_count(1)
            .field(FieldInput::new("t", TypeId::Keyword))
            .stored(stored)
            .live(LiveDocs::all_live(1))
            .assemble()
            .unwrap()
            .bytes
    }

    #[tokio::test]
    async fn recover_verifies_segments_replays_the_tail_and_reaps_orphans() {
        let dir = tempdir().unwrap();
        let paths = ShardPaths::under_data_dir(dir.path());
        let index = Uuid::now_v7();
        let store = ShardStore::create(
            paths.clone(),
            index,
            0,
            SyncMode::Fdatasync,
            "node-1",
        )
        .await
        .unwrap();

        // Commit one real segment through the writer + manifest.
        let bytes = make_segment(index);
        let reader = Arc::new(SegmentReader::from_bytes(bytes.clone()).unwrap());
        let segment_id = reader.segment_id();
        let mut set = SegmentSet::new(0);
        set.push(reader);
        store.commit_generation(set, 0, 0).unwrap();
        blocking::write_atomic(
            "segment_write",
            &paths.segment_path(segment_id),
            &bytes,
        )
        .unwrap();

        // Append a durable WAL transaction after the checkpoint.
        store
            .append(&SearchTxn::index("z", 7, 1, br#"{"t":"z"}"#.to_vec()), 0)
            .await
            .unwrap();
        drop(store);

        // Orphans that recovery must reap.
        let orphan_seg = paths.segments_dir().join(format!("{}.seg", Uuid::now_v7()));
        std::fs::write(&orphan_seg, b"orphan").unwrap();
        let orphan_tmp = paths.segments_dir().join("x.seg.tmp");
        std::fs::write(&orphan_tmp, b"tmp").unwrap();
        let orphan_del = paths.deletes_dir().join(format!("{}.del", Uuid::now_v7()));
        std::fs::write(&orphan_del, b"orphan").unwrap();

        let recovered = recover_shard(
            paths.clone(),
            index,
            0,
            SyncMode::Fdatasync,
            "node-1",
        )
        .await
        .unwrap();
        assert_eq!(recovered.report.state, "active");
        assert_eq!(recovered.report.health(), "green");
        assert_eq!(recovered.report.recovered_records, 1);
        assert!(!recovered.report.truncated_tail);
        assert!(recovered.store.pin().reader(segment_id).is_some());
        assert_eq!(recovered.store.pin().generation, 1);
        assert!(!orphan_seg.exists());
        assert!(!orphan_tmp.exists());
        assert!(!orphan_del.exists());
        assert!(recovered.report.reaped.len() >= 3);
    }

    #[test]
    fn every_crash_point_is_named_and_enumerated() {
        let names: Vec<&str> = CrashPoint::ALL.iter().map(|point| point.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "acknowledged",
                "translog_append",
                "refresh",
                "flush",
                "merge",
                "snapshot"
            ]
        );
        assert_eq!(CrashPoint::Merge.to_string(), "merge");
    }

    #[test]
    fn replaying_the_same_wal_twice_yields_the_same_live_set() {
        let records = vec![
            record(&SearchTxn::index("a", 1, 1, br#"{"v":1}"#.to_vec()), 1),
            record(&SearchTxn::index("b", 2, 1, br#"{"v":2}"#.to_vec()), 2),
            record(&SearchTxn::delete("a", 3, 1), 3),
        ];
        let once = replay(&records).unwrap();
        let twice = replay(&[records.clone(), records].concat()).unwrap();
        // The second pass re-applies the same operations: the live set and the
        // next sequence number are unchanged, which is what makes replay
        // idempotent at the state level.
        assert_eq!(once.live_docs().keys().cloned().collect::<Vec<_>>(), vec!["b".to_string()]);
        assert_eq!(twice.live_docs(), once.live_docs());
        assert_eq!(twice.next_seq_no, once.next_seq_no);
        assert_eq!(twice.seq_no_high(), once.seq_no_high());
    }

    #[tokio::test]
    async fn a_crash_before_the_merge_commit_serves_the_pre_merge_generation() {
        let dir = tempdir().unwrap();
        let paths = ShardPaths::under_data_dir(dir.path());
        let index = Uuid::now_v7();
        let store = ShardStore::create(paths.clone(), index, 0, SyncMode::Fdatasync, "node-1")
            .await
            .unwrap();
        let mut set = SegmentSet::new(0);
        let mut written = Vec::new();
        for _ in 0..2 {
            let bytes = make_segment(index);
            let reader = SegmentReader::from_bytes(bytes.clone()).unwrap();
            let id = reader.segment_id();
            blocking::write_atomic("segment_write", &paths.segment_path(id), &bytes).unwrap();
            set.push(Arc::new(reader));
            written.push(id);
        }
        store.commit_generation(set, 1, 1).unwrap();
        drop(store);

        // A merge that crashed after writing its output but before the commit:
        // the partial file is a `.tmp` and recovery must reap it.
        let crashed = blocking::temp_path_for(&paths.segment_path(Uuid::now_v7()));
        blocking::write_atomic("segment_write", &crashed, b"partial merged output").unwrap();

        let recovered = recover_shard(paths.clone(), index, 0, SyncMode::Fdatasync, "node-1")
            .await
            .unwrap();
        assert_eq!(recovered.store.pin().len(), 2);
        assert_eq!(recovered.report.generation, 1);
        assert!(!crashed.exists(), "the partial merge output is reaped");
        for id in &written {
            assert!(recovered.store.pin().reader(*id).is_some());
        }
    }

    #[tokio::test]
    async fn a_crash_after_the_merge_commit_serves_the_merged_set_and_reaps_inputs() {
        let dir = tempdir().unwrap();
        let paths = ShardPaths::under_data_dir(dir.path());
        let index = Uuid::now_v7();
        let store = ShardStore::create(paths.clone(), index, 0, SyncMode::Fdatasync, "node-1")
            .await
            .unwrap();
        let mut set = SegmentSet::new(0);
        let mut inputs = Vec::new();
        for _ in 0..2 {
            let bytes = make_segment(index);
            let reader = SegmentReader::from_bytes(bytes.clone()).unwrap();
            let id = reader.segment_id();
            blocking::write_atomic("segment_write", &paths.segment_path(id), &bytes).unwrap();
            set.push(Arc::new(reader));
            inputs.push(id);
        }
        // Commit the merged output while the input files still exist: the
        // state a crash between the commit and the input delete leaves behind.
        let merged_bytes = merge_two_segments(index, &set);
        let merged = SegmentReader::from_bytes(merged_bytes.clone()).unwrap();
        let merged_id = merged.segment_id();
        blocking::write_atomic("segment_write", &paths.segment_path(merged_id), &merged_bytes).unwrap();
        let mut next = SegmentSet::new(0);
        next.push(Arc::new(merged));
        next.set_level(merged_id, 1);
        store.commit_generation(next, 2, 1).unwrap();
        drop(store);

        let recovered = recover_shard(paths.clone(), index, 0, SyncMode::Fdatasync, "node-1")
            .await
            .unwrap();
        assert_eq!(recovered.store.pin().len(), 1);
        assert!(recovered.store.pin().reader(merged_id).is_some());
        assert_eq!(recovered.store.pin().level_of(merged_id), 1);
        for id in &inputs {
            assert!(!paths.segment_path(*id).exists(), "an orphaned merge input is reaped");
        }
        assert!(recovered.report.reaped.len() >= 2);
    }

    #[tokio::test]
    async fn a_delete_delta_survives_a_restart() {
        let dir = tempdir().unwrap();
        let paths = ShardPaths::under_data_dir(dir.path());
        let index = Uuid::now_v7();
        let store = ShardStore::create(paths.clone(), index, 0, SyncMode::Fdatasync, "node-1")
            .await
            .unwrap();
        let bytes = make_segment(index);
        let reader = Arc::new(SegmentReader::from_bytes(bytes.clone()).unwrap());
        let segment_id = reader.segment_id();
        blocking::write_atomic("segment_write", &paths.segment_path(segment_id), &bytes).unwrap();
        let mut set = SegmentSet::new(0);
        set.push(reader);
        store.commit_generation(set, 1, 1).unwrap();
        store
            .apply_delete_delta(segment_id, DeleteDelta::from_docs([0u32]), 2, 1)
            .unwrap();
        assert!(!store.pin().is_live(segment_id, 0));
        drop(store);

        let recovered = recover_shard(paths.clone(), index, 0, SyncMode::Fdatasync, "node-1")
            .await
            .unwrap();
        assert!(recovered.report.reaped.is_empty());
        assert_eq!(recovered.store.pin().len(), 1);
        assert!(!recovered.store.pin().is_live(segment_id, 0));
        assert_eq!(recovered.store.pin().num_docs(), 0);
    }

    #[test]
    fn wal_files_wholly_below_the_checkpoint_are_trimmed() {
        let dir = tempdir().unwrap();
        let paths = ShardPaths::under_data_dir(dir.path());
        paths.create_dirs().unwrap();
        let wal_dir = paths.wal_dir();
        let index = Uuid::now_v7();
        let write_file = |name: &str, lsns: &[u64]| {
            let mut bytes = spacestorage_storage::wal::encode_segment_header(1, "search-trim", "node-1");
            for lsn in lsns {
                let rec = record(&SearchTxn::index("a", *lsn, 1, b"{}".to_vec()), *lsn);
                bytes.extend_from_slice(&spacestorage_storage::wal::encode_record(&rec));
            }
            std::fs::write(wal_dir.join(name), bytes).unwrap();
        };
        write_file("0000000000000001.wal", &[1, 2]);
        write_file("0000000000000002.wal", &[3, 4]);

        // Nothing is removed while the checkpoint does not cover the whole file.
        assert!(trim_wal_below(&paths, 1).unwrap().is_empty());
        // The first file is wholly at or below the checkpoint and is removed;
        // the newest file is always kept.
        let removed = trim_wal_below(&paths, 3).unwrap();
        assert_eq!(removed, vec!["0000000000000001.wal".to_string()]);
        assert!(!wal_dir.join("0000000000000001.wal").exists());
        assert!(wal_dir.join("0000000000000002.wal").exists());
        let _ = index;
    }

    #[tokio::test]
    async fn a_missing_manifest_is_named() {
        let dir = tempdir().unwrap();
        let paths = ShardPaths::under_data_dir(dir.path());
        paths.create_dirs().unwrap();
        let error = recover_shard(
            paths,
            Uuid::now_v7(),
            0,
            SyncMode::Fdatasync,
            "node-1",
        )
        .await
        .unwrap_err();
        assert!(matches!(error, StoreError::ManifestMissing { .. }));
    }

    #[tokio::test]
    async fn a_missing_segment_is_named_and_red() {
        let dir = tempdir().unwrap();
        let paths = ShardPaths::under_data_dir(dir.path());
        let index = Uuid::now_v7();
        let store = ShardStore::create(
            paths.clone(),
            index,
            0,
            SyncMode::Fdatasync,
            "node-1",
        )
        .await
        .unwrap();
        let reader = Arc::new(SegmentReader::from_bytes(make_segment(index)).unwrap());
        let mut set = SegmentSet::new(0);
        set.push(reader);
        store.commit_generation(set, 0, 0).unwrap();
        drop(store); // segment file was never written

        let error = recover_shard(paths, index, 0, SyncMode::Fdatasync, "node-1")
            .await
            .unwrap_err();
        assert!(matches!(error, StoreError::SegmentMissing { .. }));
        assert!(error.shard_red());
    }
}
