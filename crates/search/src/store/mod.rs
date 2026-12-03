//! Shard persistence — Increment 1 step 8 (`T030a`–`T043`).
//!
//! Owns the blocking-pool seam, `manifest.json`, the
//! `<index_root>/ns/<namespace>/<container>/search/<index-uuid>/<shard:05>/`
//! layout, `ArcSwap<SegmentSet>` generations, `SearchTxn`/`SearchMarker`
//! payloads over `storage::wal`, recovery and flush. Every fsync/mmap/flush/
//! merge enters through the one seam in [`blocking`]
//! (`contracts/persistence-v1.md` §5).
//!
//! | Module | Owns |
//! |---|---|
//! | [`blocking`] | `run_blocking`, `ExecContext`, `SeamLog`, the only IO entry points |
//! | [`error`] | `StoreError` and the contract wire codes (§10) |
//! | [`manifest`] | `manifest.json`, `SegmentRef`, `ShardPaths` |
//! | [`txn`] | `SearchTxn` (`OSX1`) / `SearchMarkerRecord` (`OSM1`) over `DriveWal` |
//! | [`shard`] | `SegmentSet`, `ShardState`, `ShardStore`, the generation swap |
//! | [`recovery`] | manifest → segments → deltas → WAL tail replay, orphan reaping |
//! | [`flush`] | generation fsync, flush marker, checkpoint, delta materialisation |

pub mod blocking;
pub mod error;
pub mod flush;
pub mod manifest;
pub mod merge;
pub mod recovery;
pub mod repository;
pub mod shard;
pub mod snapshot;
pub mod txn;

pub use blocking::{
    BlockingError, DURABILITY_SITES, DEFAULT_MAX_THREAD_COUNT, DEFAULT_QUEUE_DEADLINE,
    DEFAULT_QUEUE_LIMIT, ExecContext, Observation, PoolStats, SEAM_LOG_LIMIT, SITE_FLUSH,
    SITE_FLUSH_DELETE, SITE_MERGE_COMMIT, SITE_MERGE_DELETE, SITE_MERGE_REWRITE,
    SITE_RECOVERY_REPLAY, SITE_SNAPSHOT_COPY, SITE_SNAPSHOT_META, SeamLog, SeamPool, SiteClass,
    assert_all_off_worker, classify_site, configure_pool, global_log, global_pool, observe_inline,
    observe_site, offload, offload_result, pool_stats, run_blocking, run_site,
};
pub use error::StoreError;
pub use spacestorage_storage::PendingRecord;
pub use flush::{FlushReport, flush};
pub use manifest::{
    MANIFEST_FORMAT, SegmentRef, ShardManifest, ShardManifestState, ShardPaths, TsdsGeneration,
};
pub use merge::{
    MergePolicy, MergeReport, MergeSelection, SegmentStat, merge_segments, segment_stats,
};
pub use recovery::{
    CrashPoint, MappingFailure, RecoveredShard, RecoveryReport, RecoveryState, ReplayedMarker,
    ReplayedOp, recover_shard, replay, replay_bytes, trim_wal_below,
};
pub use repository::{Repository, definition_json, resolve as resolve_repository};
pub use shard::{SegmentSet, ShardState, ShardStore};
pub use snapshot::{
    SNAPSHOT_FILE, SNAPSHOT_FORMAT, SnapshotFile, SnapshotIndex, SnapshotIndexSource,
    SnapshotManifest, SnapshotSegment, SnapshotShard, SnapshotShardSource, capture as capture_snapshot,
    delete as delete_snapshot, list as list_snapshots, read as read_snapshot,
    restore_shard as restore_snapshot_shard,
};
pub use txn::{
    AckDurability, GroupCommitOutcome, SearchMarker, SearchMarkerRecord, SearchOp, SearchTxn,
    append_marker, append_marker_blocking, append_txn, append_txn_blocking, append_txn_group,
    append_txn_pending,
    classify_ack, quorum_after_013, sync_mode,
};
