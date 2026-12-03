//! `T030a` — the Phase-1 proof that no blocking call runs on a Tokio worker.
//!
//! One multi-thread runtime, one shard, and every engineered durability entry
//! point exercised from the request path:
//!
//! | Site | Entry point |
//! |---|---|
//! | `segment_write` | `seg::write_segment` inside `blocking::offload` |
//! | `mmap_open` | `SegmentReader::open` (mmap through the seam) |
//! | `fsync` / `flush_fsync` | `blocking::fsync_path`, `store::flush` |
//! | `manifest_write` | `ShardStore::commit_generation` |
//!
//! Each observation must be `ExecContext::OffWorker`, and the offloaded work
//! must carry a thread id different from the runtime worker's. Then a
//! deliberately inline `std::fs` call is placed on the request path and must be
//! reported by name as an `AsyncWorker` violation.
//!
//! Merge and snapshot are Increment-5 paths (`docs/milestones/008-later-not-first`);
//! they are not present in Increment 1 and are therefore not faked here.

use std::path::Path;
use std::sync::Arc;
use std::thread::ThreadId;

use spacestorage_search::seg::{
    FieldInput, LiveDocs, SegmentConfig, SegmentReader, SegmentInput, StoredFields, TypeId,
    write_segment,
};
use spacestorage_search::store::blocking::{ExecContext, global_log, observe_inline, observe_site};
use spacestorage_search::store::flush::flush as flush_shard;
use spacestorage_search::store::manifest::ShardPaths;
use spacestorage_search::store::shard::{SegmentSet, ShardStore};
use spacestorage_storage::SyncMode;
use tempfile::tempdir;
use uuid::Uuid;

fn current_thread() -> ThreadId {
    std::thread::current().id()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_blocking_call_runs_on_a_tokio_worker() {
    let worker = current_thread();
    let log = global_log();
    log.clear();

    // The request-path thread is a Tokio worker, and the seam says so.
    let probe = observe_site("request_probe");
    assert_eq!(probe.context, ExecContext::AsyncWorker);
    assert_eq!(probe.thread, format!("{worker:?}"));

    let dir = tempdir().unwrap();
    let paths = ShardPaths::under_data_dir(dir.path());
    let index = Uuid::now_v7();
    let store = ShardStore::create(paths.clone(), index, 0, SyncMode::Fdatasync, "node-1")
        .await
        .unwrap();

    // 1. Segment write on the blocking pool: bytes are produced, the thread is
    //    not the worker's.
    let segment_id = Uuid::now_v7();
    let segment_path = paths.segment_path(segment_id);
    let input_path = segment_path.clone();
    let written = spacestorage_search::store::blocking::offload("segment_write", move || {
        let config = SegmentConfig::new(index, 0).with_segment(segment_id);
        let input = SegmentInput::new(1)
            .with_fields(vec![FieldInput::new("t", TypeId::Keyword)])
            .with_stored(
                StoredFields::from_entries([(0u32, br#"{"t":"a"}"#.to_vec())]).unwrap(),
            )
            .with_live(LiveDocs::all_live(1));
        let metadata = write_segment(&input_path, &input, &config)?;
        Ok::<_, spacestorage_search::seg::SegmentError>((metadata, current_thread()))
    })
    .await
    .unwrap()
    .unwrap();
    assert_ne!(written.1, worker, "segment write ran on a worker thread");
    assert_eq!(written.0.doc_count, 1);
    assert!(segment_path.exists());

    // 2. Mmap open on the blocking pool.
    let read_path = segment_path.clone();
    let (reader, mmap_thread) =
        spacestorage_search::store::blocking::offload("mmap_open", move || {
            let reader = SegmentReader::open(&read_path);
            (reader, current_thread())
        })
        .await
        .unwrap();
    assert_ne!(mmap_thread, worker, "mmap ran on a worker thread");
    let reader = Arc::new(reader.unwrap());
    assert_eq!(reader.segment_id(), segment_id);

    // 3. Fsync on the blocking pool.
    let fsync_path = segment_path.clone();
    let fsync_thread = spacestorage_search::store::blocking::offload("fsync", move || {
        let result = spacestorage_search::store::blocking::fsync_path("fsync", &fsync_path);
        (result, current_thread())
    })
    .await
    .unwrap();
    assert_ne!(fsync_thread.1, worker, "fsync ran on a worker thread");
    fsync_thread.0.unwrap();

    // 4. Manifest write (the publication that precedes the ArcSwap swap).
    let mut set = SegmentSet::new(0);
    set.push(reader);
    store.commit_generation(set, 0, 0).unwrap();
    assert_eq!(store.generation(), 1);

    // 5. Flush: segment fsyncs, delete-delta materialisation and the marker all
    //    run through the seam.
    let report = flush_shard(&store, 0).await.unwrap();
    assert_eq!(report.segments_fsynced, 1);

    // Every engineered site is OffWorker.
    for site in [
        "segment_write",
        "mmap_open",
        "fsync",
        "manifest_write",
        "flush",
        "flush_fsync",
    ] {
        let entries = log.by_site(site);
        assert!(!entries.is_empty(), "site {site} was never observed");
        assert!(
            entries
                .iter()
                .all(|entry| entry.context == ExecContext::OffWorker),
            "site {site} ran on an async worker: {entries:?}"
        );
    }
    assert!(
        log.violation_sites().is_empty(),
        "engineered paths produced violations: {:?}",
        log.violation_sites()
    );

    // A deliberate inline filesystem call on the request path is caught by name.
    let inline_path = dir.path().join("inline.txt");
    observe_inline("raw_std_fs_write", || {
        std::fs::write(&inline_path, b"x").unwrap();
    });
    assert_eq!(log.violation_sites(), vec!["raw_std_fs_write"]);
    let caught = log.by_site("raw_std_fs_write");
    assert_eq!(caught.len(), 1);
    assert_eq!(caught[0].context, ExecContext::AsyncWorker);
    assert!(Path::new(&inline_path).exists());
}
