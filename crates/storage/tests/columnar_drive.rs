//! `025` T045: the columnar engine opens its own `DriveWal` with
//! `drive_id = "columnar"` and uses the existing group-commit API unchanged.
//!
//! No new `crates/storage` API is introduced for this: the test both exercises
//! `append_pending` / `flush_pending` / `await_durable` and pins the public
//! signatures by calling them through function pointers.

use std::sync::Arc;
use std::time::Duration;

use spacestorage_storage::{DriveWal, SyncMode, WalMetrics, WalRecordType};
use tempfile::tempdir;
use uuid::Uuid;

type AppendPending = for<'a> fn(
    &'a DriveWal,
    Uuid,
    u64,
    WalRecordType,
    Vec<u8>,
    Option<&'a [u8; 32]>,
) -> std::pin::Pin<
    Box<
        dyn std::future::Future<
                Output = Result<
                    spacestorage_storage::PendingRecord,
                    spacestorage_storage::StorageError,
                >,
            > + 'a,
    >,
>;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn columnar_drive_opens_with_drive_id_and_group_commit() {
    let dir = tempdir().unwrap();
    let metrics = Arc::new(WalMetrics::default());
    let wal = DriveWal::open(
        "columnar".to_string(),
        dir.path().to_path_buf(),
        SyncMode::Fdatasync,
        Duration::from_millis(2),
        1024 * 1024,
        "node-1",
        Arc::clone(&metrics),
    )
    .await
    .unwrap();
    assert_eq!(wal.drive_id, "columnar");

    // The public signatures the columnar insert path depends on still compile.
    let _append: AppendPending = |wal, container, stamp, ty, payload, key| {
        Box::pin(wal.append_pending(container, stamp, ty, payload, key))
    };
    let _flush = DriveWal::flush_pending;

    let container = Uuid::now_v7();
    let first = wal
        .append_pending(container, 0, WalRecordType::Put, b"ccp1-one".to_vec(), None)
        .await
        .unwrap();
    let second = wal
        .append_pending(container, 0, WalRecordType::Put, b"ccp1-two".to_vec(), None)
        .await
        .unwrap();
    // Group commit: one flush carries both records.
    let fsyncs_before = metrics
        .wal_fsync_total
        .load(std::sync::atomic::Ordering::Relaxed);
    wal.flush_pending().await.unwrap();
    let fsyncs_after = metrics
        .wal_fsync_total
        .load(std::sync::atomic::Ordering::Relaxed);
    assert_eq!(fsyncs_after, fsyncs_before + 1, "one flush per batch");

    first.await_durable().await.unwrap();
    second.await_durable().await.unwrap();
    assert_eq!(wal.durable_lsn(), second.lsn());

    let records = wal.replay_all().await.unwrap();
    let ours: Vec<_> = records
        .iter()
        .filter(|record| record.container_id == container)
        .collect();
    assert_eq!(ours.len(), 2);
    assert_eq!(ours[0].payload, b"ccp1-one");
    assert_eq!(ours[1].payload, b"ccp1-two");
}
