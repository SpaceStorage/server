//! The bounded blocking pool seam (`021` FR-034/FR-080; constitution II).
//!
//! Fsync, flush, merge, retention and snapshot work must run **outside** the
//! Tokio async worker pool. [`offload`] moves a closure to
//! [`tokio::task::spawn_blocking`] when a runtime is present and records what
//! context it actually ran in, so a test can prove the work never ran on an
//! async worker.
//!
//! The recorded [`BlockingSeam`] is also the assertion surface for T056: every
//! flush, fsync and truncation site records its context and thread id.

use std::cell::Cell;
use std::sync::Arc;

use parking_lot::Mutex;

use crate::EngineError;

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
    /// `rollup_watermark_save`, …), so a test can assert about one path instead
    /// of the whole log (`021` T222).
    pub site: &'static str,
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

    /// Record the current context for a named work site (`021` T222).
    pub fn record_site(&self, site: &'static str) -> BlockingSeam {
        let seam = observe_site(site);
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
/// the seam. The closure must be `Send + 'static`; the engine's flush, fsync and
/// truncation closures are.
pub async fn offload<R, F>(log: &SeamLog, site: &'static str, f: F) -> Result<R, EngineError>
where
    R: Send + 'static,
    F: FnOnce() -> R + Send + 'static,
{
    match tokio::runtime::Handle::try_current() {
        Ok(_) => {
            let log = log.clone();
            tokio::task::spawn_blocking(move || {
                let previous = MOVED_TO_BLOCKING.with(|flag| flag.replace(true));
                let output = {
                    log.record_site(site);
                    f()
                };
                MOVED_TO_BLOCKING.with(|flag| flag.set(previous));
                output
            })
            .await
            .map_err(|error| EngineError::Storage(format!("blocking task: {error}")))
        }
        Err(_) => {
            log.record_site(site);
            Ok(f())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn offload_runs_on_a_different_thread_than_the_async_worker() {
        let log = SeamLog::new();
        let worker = std::thread::current().id();

        // A plain await stays on the worker.
        assert_eq!(observe().context, ExecContext::AsyncWorker);

        let seam = offload(&log, "test", || observe_site("test"))
            .await
            .unwrap();
        assert_eq!(seam.context, ExecContext::OffWorker);
        assert_ne!(seam.thread, format!("{worker:?}"));
        assert!(log.all_off_worker());
        assert_eq!(log.len(), 1);
        assert_eq!(log.entries()[0], seam);
    }

    #[test]
    fn offload_runs_inline_without_a_runtime() {
        let log = SeamLog::new();
        assert_eq!(observe().context, ExecContext::OffWorker);
        let value = futures_lite_block_on(Box::pin(offload(&log, "test", || 7)));
        assert_eq!(value.unwrap(), 7);
        assert!(log.all_off_worker());
    }

    /// No runtime: `offload`'s future is immediately ready, so polling it once by
    /// hand is enough. Avoids pulling a runtime into a synchronous unit test.
    fn futures_lite_block_on<F: std::future::Future + Unpin>(mut future: F) -> F::Output {
        use std::task::{Context, Poll, Waker};
        let waker = Waker::noop();
        let mut context = Context::from_waker(waker);
        match std::pin::Pin::new(&mut future).poll(&mut context) {
            Poll::Ready(output) => output,
            Poll::Pending => panic!("offload without a runtime must be ready"),
        }
    }
}
