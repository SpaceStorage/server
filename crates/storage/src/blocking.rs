//! The blocking-pool seam (`025` T043; constitution II, NFR-CH-002).
//!
//! Fsync, part encode/decode, sort, manifest work and every other CPU or
//! blocking-IO step run **outside** the Tokio async worker pool. [`offload`]
//! moves a closure to [`tokio::task::spawn_blocking`] when a runtime is
//! present and records what context it actually ran in, so a test can prove the
//! work never ran on an async worker.
//!
//! The seam lives here (in `013`'s crate) instead of `crates/timeseries` so the
//! columnar engine (`025`) does not have to depend on the time-series engine.
//! `crates/timeseries/src/blocking.rs` is a thin re-export so `021` paths and
//! tests are unchanged.

use std::cell::Cell;
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;

use crate::error::StorageError;

/// Where a closure actually executed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecContext {
    /// A Tokio runtime worker (has a task id). Never acceptable for fsync/flush.
    AsyncWorker,
    /// A blocking-pool thread or a thread outside any runtime.
    OffWorker,
}

impl ExecContext {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::AsyncWorker => "async_worker",
            Self::OffWorker => "off_worker",
        }
    }
}

/// One observation of the seam.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockingSeam {
    pub context: ExecContext,
    pub thread: String,
    /// The work site that recorded the observation (`flush`, `merge`,
    /// `part_write`, …), so a test can assert about one path instead of the
    /// whole log.
    pub site: &'static str,
    /// How long the offloaded closure ran. Zero for a bare `observe`.
    pub duration: Duration,
}

thread_local! {
    /// Set while a closure runs inside [`offload`]'s blocking task. `task::try_id`
    /// is `None` both on a bare runtime thread and on a blocking thread, so this
    /// flag is what distinguishes the two honestly.
    static MOVED_TO_BLOCKING: Cell<bool> = const { Cell::new(false) };
}

/// Observe the current execution context.
///
/// A runtime thread that was **not** moved by [`offload`] is an async worker; a
/// thread moved here by [`offload`] is the blocking pool.
pub fn observe() -> BlockingSeam {
    observe_site("direct")
}

/// Observe the current execution context and name the work site.
pub fn observe_site(site: &'static str) -> BlockingSeam {
    let moved = MOVED_TO_BLOCKING.with(Cell::get);
    let context = if !moved && tokio::runtime::Handle::try_current().is_ok() {
        ExecContext::AsyncWorker
    } else {
        ExecContext::OffWorker
    };
    BlockingSeam {
        context,
        thread: format!("{:?}", std::thread::current().id()),
        site,
        duration: Duration::ZERO,
    }
}

/// A bounded, cloneable log of seam observations.
#[derive(Debug, Clone, Default)]
pub struct SeamLog {
    entries: Arc<Mutex<Vec<BlockingSeam>>>,
}

impl SeamLog {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record the current context; called at every flush/fsync/truncate site.
    pub fn record(&self) -> BlockingSeam {
        self.record_site("direct")
    }

    /// Record the current context for a named work site.
    pub fn record_site(&self, site: &'static str) -> BlockingSeam {
        let seam = observe_site(site);
        self.entries.lock().push(seam.clone());
        seam
    }

    /// Record a completed site with its measured duration.
    pub fn record_timing(&self, site: &'static str, duration: Duration) -> BlockingSeam {
        let mut seam = observe_site(site);
        seam.duration = duration;
        self.entries.lock().push(seam.clone());
        seam
    }

    pub fn len(&self) -> usize {
        self.entries.lock().len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.lock().is_empty()
    }

    pub fn entries(&self) -> Vec<BlockingSeam> {
        self.entries.lock().clone()
    }

    /// The observations for one work site.
    pub fn site(&self, site: &str) -> Vec<BlockingSeam> {
        self.entries
            .lock()
            .iter()
            .filter(|seam| seam.site == site)
            .cloned()
            .collect()
    }

    /// Distinct thread ids observed, as rendered strings.
    pub fn threads(&self) -> Vec<String> {
        let mut threads: Vec<String> = self
            .entries
            .lock()
            .iter()
            .map(|seam| seam.thread.clone())
            .collect();
        threads.sort();
        threads.dedup();
        threads
    }

    /// Whether every observation ran off the async worker pool.
    pub fn all_off_worker(&self) -> bool {
        self.entries
            .lock()
            .iter()
            .all(|seam| seam.context == ExecContext::OffWorker)
    }
}

/// Run `f` on the blocking pool (or inline when there is no runtime) and record
/// the seam. The closure must be `Send + 'static`; the engine's flush, fsync,
/// part and merge closures are.
pub async fn offload<R, F>(log: &SeamLog, site: &'static str, f: F) -> Result<R, StorageError>
where
    R: Send + 'static,
    F: FnOnce() -> R + Send + 'static,
{
    match tokio::runtime::Handle::try_current() {
        Ok(_) => {
            let log = log.clone();
            tokio::task::spawn_blocking(move || {
                let previous = MOVED_TO_BLOCKING.with(|flag| flag.replace(true));
                let started = Instant::now();
                let output = f();
                let elapsed = started.elapsed();
                log.record_timing(site, elapsed);
                MOVED_TO_BLOCKING.with(|flag| flag.set(previous));
                output
            })
            .await
            .map_err(|error| StorageError::Join(format!("blocking task: {error}")))
        }
        Err(_) => {
            let started = Instant::now();
            let output = f();
            log.record_timing(site, started.elapsed());
            Ok(output)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// T043: an offloaded closure runs on a blocking-pool thread, not the worker.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn offload_runs_on_the_blocking_pool() {
        let log = SeamLog::new();
        let worker = std::thread::current().id();

        // A plain await stays on the worker.
        assert_eq!(observe().context, ExecContext::AsyncWorker);

        let seam = offload(&log, "part_write", || observe_site("part_write"))
            .await
            .unwrap();
        assert_eq!(seam.context, ExecContext::OffWorker);
        assert_ne!(seam.thread, format!("{worker:?}"));
        assert!(log.all_off_worker());
        assert_eq!(log.len(), 1);
        let recorded = log.entries()[0].clone();
        assert_eq!(recorded.context, seam.context);
        assert_eq!(recorded.thread, seam.thread);
        assert_eq!(recorded.site, seam.site);
    }

    /// T043: the seam log keeps the site name and a real duration.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn seam_log_records_site_and_duration() {
        let log = SeamLog::new();
        offload(&log, "manifest_publish", || {
            std::thread::sleep(Duration::from_millis(2));
        })
        .await
        .unwrap();

        let entries = log.site("manifest_publish");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].site, "manifest_publish");
        assert!(
            entries[0].duration >= Duration::from_millis(1),
            "duration {:?}",
            entries[0].duration
        );
        assert!(log.site("part_write").is_empty());
    }

    /// No runtime: `offload`'s future is immediately ready, so polling it once by
    /// hand is enough. Avoids pulling a runtime into a synchronous unit test.
    #[test]
    fn offload_runs_inline_without_a_runtime() {
        let log = SeamLog::new();
        assert_eq!(observe().context, ExecContext::OffWorker);
        let value = poll_once(Box::pin(offload(&log, "test", || 7)));
        assert_eq!(value.unwrap(), 7);
        assert!(log.all_off_worker());
    }

    fn poll_once<F: std::future::Future + Unpin>(mut future: F) -> F::Output {
        use std::task::{Context, Poll, Waker};
        let waker = Waker::noop();
        let mut context = Context::from_waker(waker);
        match std::pin::Pin::new(&mut future).poll(&mut context) {
            Poll::Ready(output) => output,
            Poll::Pending => panic!("offload without a runtime must be ready"),
        }
    }
}
