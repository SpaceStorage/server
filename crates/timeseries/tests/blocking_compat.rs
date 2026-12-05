//! `025` T044: moving the seam to `crates/storage` must not change the
//! time-series path.
//!
//! The assertions are about the *behaviour* `021` depends on: `offload` runs the
//! closure off the async worker, records the site, and its error type still
//! converts into `EngineError` with `?` exactly like before the move.

use std::time::Duration;

use spacestorage_timeseries::blocking::{ExecContext, SeamLog, offload, observe, observe_site};
use spacestorage_timeseries::EngineError;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn timeseries_blocking_path_is_unchanged() {
    let log = SeamLog::new();
    let worker = std::thread::current().id();
    assert_eq!(observe().context, ExecContext::AsyncWorker);

    let seam = offload(&log, "ts_flush", || {
        std::thread::sleep(Duration::from_millis(1));
        observe_site("ts_flush")
    })
    .await
    .expect("blocking pool available");
    assert_eq!(seam.context, ExecContext::OffWorker);
    assert_ne!(seam.thread, format!("{worker:?}"));
    assert!(log.all_off_worker());
    assert_eq!(log.site("ts_flush").len(), 1);

    // The `?` conversion into `EngineError` still exists (T044).
    let converted: Result<(), EngineError> = fallible(log).await;
    converted.expect("storage error converts");
}

async fn fallible(log: SeamLog) -> Result<(), EngineError> {
    let _ = offload(&log, "ts_wal_append", || 1u64).await?;
    Ok(())
}
