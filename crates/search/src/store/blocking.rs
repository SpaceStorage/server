//! The single blocking-pool seam for `crates/search` (`T030b`; constitution II;
//! `contracts/persistence-v1.md` §5; FR-OS-1716 / FR-OS-003).
//!
//! Every segment write, mmap open, fsync, flush, delete-delta write, manifest
//! write and compression of a large block enters through [`run_site`] /
//! [`offload`]. Each call records an [`Observation`] naming its [`ExecContext`]
//! and thread, so a test (or a later breaker) can prove that no blocking call
//! ran on a Tokio worker.
//!
//! [`run_blocking`] is the same hand-off `crates/storage` uses
//! (`crates/storage/src/lib.rs:273`): on a multi-thread runtime worker it enters
//! [`tokio::task::block_in_place`] so the worker is handed off instead of being
//! parked by an `fsync`; on a blocking-pool thread, on a `current_thread`
//! runtime, or outside a runtime it runs inline. [`offload`] is the `async`
//! entry point and moves the closure to [`tokio::task::spawn_blocking`], which
//! is what gives the off-worker work a **distinct thread id**.
//!
//! There is no second seam and no module-level `std::fs` call: the helpers at
//! the bottom of this file are the only file/mmap/compression entry points, and
//! they are synchronous by design so an `async` caller cannot accidentally
//! `await` inside a filesystem operation.

use std::cell::Cell;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fmt;
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use memmap2::{Mmap, MmapOptions};
use parking_lot::Mutex;
use spacestorage_codec::{Codec, compress, decompress};
use tokio::sync::Semaphore;

/// Upper bound on the process-wide observation log, so a long-lived node cannot
/// grow it without a bound. The oldest observation is dropped first.
pub const SEAM_LOG_LIMIT: usize = 8192;

/// Upper bound on concurrently executing blocking tasks (T117).
pub const DEFAULT_MAX_THREAD_COUNT: usize = 8;
/// Upper bound on tasks waiting for a blocking slot before back-pressure
/// refuses the call instead of growing without bound.
pub const DEFAULT_QUEUE_LIMIT: usize = 256;
/// How long a caller waits for a slot before the pool reports back-pressure.
pub const DEFAULT_QUEUE_DEADLINE: Duration = Duration::from_secs(60);

/// Named work sites the durability paths use, so a report never says only
/// "blocking work ran" (T117).
pub const SITE_MERGE_REWRITE: &str = "merge_rewrite";
pub const SITE_MERGE_COMMIT: &str = "merge_commit";
pub const SITE_MERGE_DELETE: &str = "merge_delete_inputs";
pub const SITE_FLUSH: &str = "flush";
pub const SITE_FLUSH_DELETE: &str = "flush_delete_delta";
pub const SITE_SNAPSHOT_COPY: &str = "snapshot_copy";
pub const SITE_SNAPSHOT_META: &str = "snapshot_meta";
pub const SITE_RECOVERY_REPLAY: &str = "recovery_replay";

/// A coarse class for one work site, so a report groups merge/flush/snapshot
/// observations instead of listing every leaf name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum SiteClass {
    Segment,
    Manifest,
    DeleteDelta,
    Wal,
    Flush,
    Merge,
    Snapshot,
    Recovery,
    Compression,
    Other,
}

impl SiteClass {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Segment => "segment",
            Self::Manifest => "manifest",
            Self::DeleteDelta => "delete_delta",
            Self::Wal => "wal",
            Self::Flush => "flush",
            Self::Merge => "merge",
            Self::Snapshot => "snapshot",
            Self::Recovery => "recovery",
            Self::Compression => "compression",
            Self::Other => "other",
        }
    }
}

/// Classify a site name by its documented prefix.
pub fn classify_site(site: &str) -> SiteClass {
    if site.starts_with("merge_") {
        SiteClass::Merge
    } else if site.starts_with("snapshot_") {
        SiteClass::Snapshot
    } else if site.starts_with("flush_") || site == SITE_FLUSH {
        SiteClass::Flush
    } else if site.starts_with("recovery_") {
        SiteClass::Recovery
    } else if site.starts_with("wal_") {
        SiteClass::Wal
    } else if site.starts_with("segment_")
        || site.starts_with("index_segment")
        || site == "mmap_open"
    {
        SiteClass::Segment
    } else if site.starts_with("manifest_") {
        SiteClass::Manifest
    } else if site.starts_with("delete_") {
        SiteClass::DeleteDelta
    } else if site.starts_with("compress") || site.starts_with("decompress") {
        SiteClass::Compression
    } else {
        SiteClass::Other
    }
}

/// Every durability entry point that must never run on a Tokio worker
/// (constitution II; T117 widens the Phase-1 assertion to all of them).
pub const DURABILITY_SITES: &[&str] = &[
    SITE_MERGE_REWRITE,
    SITE_MERGE_COMMIT,
    SITE_MERGE_DELETE,
    SITE_FLUSH,
    SITE_FLUSH_DELETE,
    SITE_SNAPSHOT_COPY,
    SITE_SNAPSHOT_META,
    SITE_RECOVERY_REPLAY,
    "segment_write",
    "manifest_write",
    "delete_delta_write",
    "mmap_open",
    "wal_append",
    "wal_marker",
    "flush_fsync",
];

/// Where a closure actually executed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ExecContext {
    /// A Tokio runtime worker. Never acceptable for fsync, mmap or a large IO.
    AsyncWorker,
    /// A blocking-pool thread, a `block_in_place` region, or a thread outside
    /// any runtime.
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

impl fmt::Display for ExecContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One observation of the seam: what ran, where, and on which thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Observation {
    pub context: ExecContext,
    /// The named work site (`segment_write`, `mmap_open`, `flush`, …).
    pub site: &'static str,
    /// The thread the closure actually ran on, rendered as `ThreadId(…)`.
    pub thread: String,
}

thread_local! {
    /// Set while a closure runs inside [`offload`]'s blocking task. `task::try_id`
    /// is `None` both on a bare runtime thread and on a blocking thread, so this
    /// flag is what distinguishes the two honestly.
    static MOVED_TO_BLOCKING: Cell<bool> = const { Cell::new(false) };
}

/// Observe the current execution context and name the work site.
///
/// A runtime thread that was **not** moved by [`offload`] is an async worker; a
/// blocking-pool thread, a `block_in_place` region (which clears the runtime
/// handle for the duration of the closure) or a thread outside a runtime is
/// [`ExecContext::OffWorker`].
pub fn observe_site(site: &'static str) -> Observation {
    let moved = MOVED_TO_BLOCKING.with(Cell::get);
    // Inside `block_in_place` the runtime handle is still present, so the
    // context is decided by asking whether blocking work is allowed here:
    // only a runtime thread that was neither moved nor entered a blocking
    // region is an async worker.
    let context = if !moved
        && !in_blocking_region()
        && tokio::runtime::Handle::try_current().is_ok()
    {
        ExecContext::AsyncWorker
    } else {
        ExecContext::OffWorker
    };
    Observation {
        context,
        site,
        thread: format!("{:?}", std::thread::current().id()),
    }
}

thread_local! {
    /// Set for the duration of a [`run_blocking`] closure, so an observation
    /// inside `block_in_place` is not misreported as an async-worker call.
    static IN_BLOCKING_REGION: Cell<bool> = const { Cell::new(false) };
}

fn in_blocking_region() -> bool {
    IN_BLOCKING_REGION.with(Cell::get)
}

/// A bounded, cloneable log of seam observations, and the test hook that
/// inspects it.
#[derive(Debug, Clone)]
pub struct SeamLog {
    entries: Arc<Mutex<VecDeque<Observation>>>,
    limit: usize,
}

impl Default for SeamLog {
    fn default() -> Self {
        Self::new()
    }
}

impl SeamLog {
    pub fn new() -> Self {
        Self::with_limit(SEAM_LOG_LIMIT)
    }

    pub fn with_limit(limit: usize) -> Self {
        Self {
            entries: Arc::new(Mutex::new(VecDeque::new())),
            limit: limit.max(1),
        }
    }

    /// Record the current context for a named work site.
    pub fn record_site(&self, site: &'static str) -> Observation {
        let observation = observe_site(site);
        self.push(observation.clone());
        observation
    }

    /// [`observe_inline`] into this log instead of the process-wide one, so a
    /// unit test is not disturbed by another test clearing the global log.
    pub fn observe_inline<R>(&self, site: &'static str, f: impl FnOnce() -> R) -> R {
        self.record_site(site);
        f()
    }

    fn push(&self, observation: Observation) {
        let mut entries = self.entries.lock();
        if entries.len() >= self.limit {
            entries.pop_front();
        }
        entries.push_back(observation);
    }

    pub fn len(&self) -> usize {
        self.entries.lock().len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.lock().is_empty()
    }

    /// Every observation, oldest first.
    pub fn entries(&self) -> Vec<Observation> {
        self.entries.lock().iter().cloned().collect()
    }

    pub fn clear(&self) {
        self.entries.lock().clear();
    }

    /// Observations for one named site.
    pub fn by_site(&self, site: &str) -> Vec<Observation> {
        self.entries
            .lock()
            .iter()
            .filter(|entry| entry.site == site)
            .cloned()
            .collect()
    }

    /// Observations for one site class (`merge`, `flush`, `snapshot`, …).
    pub fn by_class(&self, class: SiteClass) -> Vec<Observation> {
        self.entries
            .lock()
            .iter()
            .filter(|entry| classify_site(entry.site) == class)
            .cloned()
            .collect()
    }

    /// Counts per site class, for a durability report.
    pub fn class_counts(&self) -> BTreeMap<SiteClass, usize> {
        let mut counts = BTreeMap::new();
        for entry in self.entries.lock().iter() {
            *counts.entry(classify_site(entry.site)).or_insert(0) += 1;
        }
        counts
    }

    /// How many times each site was observed.
    pub fn site_counts(&self) -> BTreeMap<&'static str, usize> {
        let mut counts = BTreeMap::new();
        for entry in self.entries.lock().iter() {
            *counts.entry(entry.site).or_insert(0) += 1;
        }
        counts
    }

    /// Distinct thread ids observed, as rendered strings.
    pub fn threads(&self) -> Vec<String> {
        let mut threads: Vec<String> = self
            .entries
            .lock()
            .iter()
            .map(|entry| entry.thread.clone())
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
            .all(|entry| entry.context == ExecContext::OffWorker)
    }

    /// Observations that ran on an async worker — every one is a seam
    /// violation. A test asserts this is empty for the engineered paths and
    /// names the deliberately inline site.
    pub fn violations(&self) -> Vec<Observation> {
        self.entries
            .lock()
            .iter()
            .filter(|entry| entry.context == ExecContext::AsyncWorker)
            .cloned()
            .collect()
    }

    /// The names of the sites that ran on an async worker.
    pub fn violation_sites(&self) -> Vec<&'static str> {
        let mut sites: Vec<&'static str> = self
            .violations()
            .into_iter()
            .map(|entry| entry.site)
            .collect();
        sites.sort();
        sites.dedup();
        sites
    }
}

/// The process-wide observation log, the seam's test hook (`T030a`).
pub fn global_log() -> &'static SeamLog {
    static GLOBAL: OnceLock<SeamLog> = OnceLock::new();
    GLOBAL.get_or_init(SeamLog::new)
}

/// Observe the current context, recording into the process-wide log.
pub fn observe(site: &'static str) -> Observation {
    let observation = observe_site(site);
    global_log().push(observation.clone());
    observation
}

/// Assert that every durability site in `log` ran off the worker pool.
///
/// Returns the offending observations by site name; an empty `Ok(())` means
/// every durability entry point was honoured. A site that never ran is not a
/// failure here — the caller decides which sites it exercised.
pub fn assert_all_off_worker(log: &SeamLog) -> Result<(), Vec<Observation>> {
    let offenders: Vec<Observation> = DURABILITY_SITES
        .iter()
        .flat_map(|site| log.by_site(site))
        .filter(|observation| observation.context == ExecContext::AsyncWorker)
        .collect();
    if offenders.is_empty() {
        Ok(())
    } else {
        Err(offenders)
    }
}

// ---------------------------------------------------------------------------
// The bounded pool (T117)
// ---------------------------------------------------------------------------

/// Runtime counters for the bounded blocking pool.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PoolStats {
    pub max_thread_count: usize,
    pub queue_limit: usize,
    pub in_flight: usize,
    pub queued: usize,
    pub max_in_flight: usize,
    pub completed: u64,
    pub rejected: u64,
}

#[derive(Debug, Default)]
struct PoolCounters {
    in_flight: AtomicUsize,
    queued: AtomicUsize,
    max_in_flight: AtomicUsize,
    completed: AtomicU64,
    rejected: AtomicU64,
}

struct PoolInner {
    permits: Arc<Semaphore>,
    max_thread_count: usize,
    queue_limit: usize,
    deadline: Duration,
    counters: PoolCounters,
}

/// A bounded blocking pool: at most `max_thread_count` tasks execute, and at
/// most `queue_limit` wait for a slot before the call is refused with a named
/// back-pressure error rather than growing the queue without bound.
#[derive(Clone)]
pub struct SeamPool {
    inner: Arc<PoolInner>,
}

impl fmt::Debug for SeamPool {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let stats = self.stats();
        f.debug_struct("SeamPool")
            .field("max_thread_count", &stats.max_thread_count)
            .field("queue_limit", &stats.queue_limit)
            .field("in_flight", &stats.in_flight)
            .field("queued", &stats.queued)
            .finish()
    }
}

impl SeamPool {
    /// A pool with a per-call deadline.
    pub fn new(max_thread_count: usize, queue_limit: usize, deadline: Duration) -> Self {
        let max_thread_count = max_thread_count.max(1);
        Self {
            inner: Arc::new(PoolInner {
                permits: Arc::new(Semaphore::new(max_thread_count)),
                max_thread_count,
                queue_limit,
                deadline,
                counters: PoolCounters::default(),
            }),
        }
    }

    pub fn stats(&self) -> PoolStats {
        PoolStats {
            max_thread_count: self.inner.max_thread_count,
            queue_limit: self.inner.queue_limit,
            in_flight: self.inner.counters.in_flight.load(Ordering::SeqCst),
            queued: self.inner.counters.queued.load(Ordering::SeqCst),
            max_in_flight: self.inner.counters.max_in_flight.load(Ordering::SeqCst),
            completed: self.inner.counters.completed.load(Ordering::SeqCst),
            rejected: self.inner.counters.rejected.load(Ordering::SeqCst),
        }
    }

    /// Run `f` as a named site inside the bounded pool.
    ///
    /// Outside a runtime the closure runs inline with no permit (there is no
    /// pool to bound). Inside a runtime the caller waits at most `deadline` for
    /// a slot; a saturated queue is a [`BlockingError`] naming the site, never
    /// an unbounded wait.
    pub async fn run<R, F>(&self, site: &'static str, f: F) -> Result<R, BlockingError>
    where
        R: Send + 'static,
        F: FnOnce() -> R + Send + 'static,
    {
        if tokio::runtime::Handle::try_current().is_err() {
            let previous = MOVED_TO_BLOCKING.with(|flag| flag.replace(true));
            observe(site);
            let output = f();
            MOVED_TO_BLOCKING.with(|flag| flag.set(previous));
            return Ok(output);
        }

        let permits = Arc::clone(&self.inner.permits);
        let permit = match permits.clone().try_acquire_owned() {
            Ok(permit) => permit,
            Err(_) => {
                let queued = self.inner.counters.queued.fetch_add(1, Ordering::SeqCst) + 1;
                if queued > self.inner.queue_limit {
                    self.inner.counters.queued.fetch_sub(1, Ordering::SeqCst);
                    self.inner.counters.rejected.fetch_add(1, Ordering::SeqCst);
                    return Err(BlockingError::new(
                        site,
                        format!(
                            "blocking pool saturated: {queued} callers waiting, queue limit {} (max_thread_count {})",
                            self.inner.queue_limit, self.inner.max_thread_count
                        ),
                    ));
                }
                let permit = match tokio::time::timeout(self.inner.deadline, permits.acquire_owned())
                    .await
                {
                    Ok(Ok(permit)) => permit,
                    Ok(Err(_)) => {
                        self.inner.counters.queued.fetch_sub(1, Ordering::SeqCst);
                        return Err(BlockingError::new(site, "blocking pool is closed"));
                    }
                    Err(_) => {
                        self.inner.counters.queued.fetch_sub(1, Ordering::SeqCst);
                        self.inner.counters.rejected.fetch_add(1, Ordering::SeqCst);
                        return Err(BlockingError::new(
                            site,
                            format!(
                                "blocking pool saturated: no slot within {:?} (max_thread_count {})",
                                self.inner.deadline, self.inner.max_thread_count
                            ),
                        ));
                    }
                };
                self.inner.counters.queued.fetch_sub(1, Ordering::SeqCst);
                permit
            }
        };
        let in_flight = self.inner.counters.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
        self.inner
            .counters
            .max_in_flight
            .fetch_max(in_flight, Ordering::SeqCst);

        let counters = Arc::clone(&self.inner);
        let result = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let previous = MOVED_TO_BLOCKING.with(|flag| flag.replace(true));
            let output = {
                observe(site);
                f()
            };
            MOVED_TO_BLOCKING.with(|flag| flag.set(previous));
            counters.counters.in_flight.fetch_sub(1, Ordering::SeqCst);
            counters.counters.completed.fetch_add(1, Ordering::SeqCst);
            output
        })
        .await;
        result.map_err(|error| BlockingError::new(site, format!("blocking task failed: {error}")))
    }
}

static GLOBAL_POOL: OnceLock<SeamPool> = OnceLock::new();

/// The process-wide bounded pool. The default bounds are documented in
/// [`DEFAULT_MAX_THREAD_COUNT`] / [`DEFAULT_QUEUE_LIMIT`].
pub fn global_pool() -> &'static SeamPool {
    GLOBAL_POOL.get_or_init(|| {
        SeamPool::new(
            DEFAULT_MAX_THREAD_COUNT.max(2),
            DEFAULT_QUEUE_LIMIT,
            DEFAULT_QUEUE_DEADLINE,
        )
    })
}

/// Configure the process-wide pool once, before any durability work starts.
pub fn configure_pool(
    max_thread_count: usize,
    queue_limit: usize,
    deadline: Duration,
) -> Result<(), BlockingError> {
    GLOBAL_POOL
        .set(SeamPool::new(max_thread_count, queue_limit, deadline))
        .map_err(|_| BlockingError::new("configure_pool", "the global pool is already initialised"))
}

/// Pool statistics for `_nodes/stats`-style reporting and tests.
pub fn pool_stats() -> PoolStats {
    global_pool().stats()
}

/// Run `f` in a blocking region, matching `crates/storage`'s `run_blocking`.
///
/// On a multi-thread runtime worker this uses [`tokio::task::block_in_place`] so
/// the worker is handed off instead of being parked by blocking work. On the
/// blocking pool, outside a runtime, or on a `current_thread` runtime (where
/// `block_in_place` panics) the closure runs inline.
pub fn run_blocking<R>(f: impl FnOnce() -> R) -> R {
    match tokio::runtime::Handle::try_current() {
        Ok(handle)
            if matches!(
                handle.runtime_flavor(),
                tokio::runtime::RuntimeFlavor::MultiThread
            ) =>
        {
            tokio::task::block_in_place(|| {
                let previous = IN_BLOCKING_REGION.with(|flag| flag.replace(true));
                let output = f();
                IN_BLOCKING_REGION.with(|flag| flag.set(previous));
                output
            })
        }
        _ => f(),
    }
}

/// Run `f` as a named blocking site and record the observation.
pub fn run_site<R>(site: &'static str, f: impl FnOnce() -> R) -> R {
    run_blocking(move || {
        observe(site);
        f()
    })
}

/// A failure from the seam. It names the site so a refusal is never anonymous.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockingError {
    pub site: &'static str,
    pub detail: String,
}

impl BlockingError {
    pub fn new(site: &'static str, detail: impl Into<String>) -> Self {
        Self {
            site,
            detail: detail.into(),
        }
    }

    fn io(site: &'static str, path: &Path, error: io::Error) -> Self {
        Self::new(site, format!("{}: {error}", path.display()))
    }
}

impl fmt::Display for BlockingError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "blocking_io_failed: site={} detail={}",
            self.site, self.detail
        )
    }
}

impl std::error::Error for BlockingError {}

impl From<io::Error> for BlockingError {
    fn from(error: io::Error) -> Self {
        Self::new("io", error.to_string())
    }
}

/// Move `f` to the blocking pool (or run it inline when there is no runtime) and
/// record the seam. The closure must be `Send + 'static`; the engine's segment,
/// recovery and flush closures are.
pub async fn offload<R, F>(site: &'static str, f: F) -> Result<R, BlockingError>
where
    R: Send + 'static,
    F: FnOnce() -> R + Send + 'static,
{
    global_pool().run(site, f).await
}

/// Async twin of [`offload`] for work that returns a [`Result`].
pub async fn offload_result<R, E, F>(
    site: &'static str,
    f: F,
) -> Result<Result<R, E>, BlockingError>
where
    R: Send + 'static,
    E: Send + 'static,
    F: FnOnce() -> Result<R, E> + Send + 'static,
{
    offload(site, f).await
}

/// Record a site **without** moving off the worker.
///
/// This is the detector the Phase-1 test uses: an inline `std::fs` call on the
/// request path is wrapped here, the seam records it, and [`SeamLog::by_site`]
/// reports [`ExecContext::AsyncWorker`] for that exact name. Production paths
/// never call this; they use [`run_site`].
pub fn observe_inline<R>(site: &'static str, f: impl FnOnce() -> R) -> R {
    observe(site);
    f()
}

// ---------------------------------------------------------------------------
// The only file / mmap / compression entry points in the crate
// ---------------------------------------------------------------------------

/// Write `bytes` to `path` atomically: `path.tmp` → fsync → rename → dir fsync.
///
/// A reader never observes a half-written file (`contracts/persistence-v1.md`
/// §2). Every durable artifact (segment, manifest, delete delta) uses this one
/// implementation.
pub fn write_atomic(site: &'static str, path: &Path, bytes: &[u8]) -> Result<(), BlockingError> {
    run_site(site, || write_atomic_inner(site, path, bytes))
}

fn write_atomic_inner(
    site: &'static str,
    path: &Path,
    bytes: &[u8],
) -> Result<(), BlockingError> {
    use std::io::Write;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| BlockingError::io(site, parent, error))?;
    }
    let tmp = tmp_path(path);
    {
        let mut file = File::create(&tmp).map_err(|error| BlockingError::io(site, &tmp, error))?;
        file.write_all(bytes)
            .map_err(|error| BlockingError::io(site, &tmp, error))?;
        file.sync_all()
            .map_err(|error| BlockingError::io(site, &tmp, error))?;
    }
    std::fs::rename(&tmp, path).map_err(|error| BlockingError::io(site, path, error))?;
    if let Some(parent) = path.parent() {
        fsync_dir_inner(site, parent)?;
    }
    Ok(())
}

fn tmp_path(path: &Path) -> PathBuf {
    let mut name = path
        .file_name()
        .map(|name| name.to_os_string())
        .unwrap_or_default();
    name.push(".tmp");
    path.with_file_name(name)
}

/// The temp-file name a durable writer uses before the rename.
pub fn temp_path_for(path: &Path) -> PathBuf {
    tmp_path(path)
}

/// fsync one file (opened read-only is enough for `sync_all` on POSIX).
pub fn fsync_path(site: &'static str, path: &Path) -> Result<(), BlockingError> {
    run_site(site, || {
        let file = File::open(path).map_err(|error| BlockingError::io(site, path, error))?;
        file.sync_all()
            .map_err(|error| BlockingError::io(site, path, error))
    })
}

/// fsync a directory so a rename is durable.
pub fn fsync_dir(site: &'static str, dir: &Path) -> Result<(), BlockingError> {
    run_site(site, || fsync_dir_inner(site, dir))
}

fn fsync_dir_inner(site: &'static str, dir: &Path) -> Result<(), BlockingError> {
    // A directory cannot be opened as a regular file on every platform; the
    // failure is a refusal, never a silent skip.
    let handle = File::open(dir).map_err(|error| BlockingError::io(site, dir, error))?;
    handle
        .sync_all()
        .map_err(|error| BlockingError::io(site, dir, error))
}

/// Map a file read-only through the seam. The mmap is opened **off** the async
/// worker (`T038`; `contracts/persistence-v1.md` §5).
pub fn map_file(site: &'static str, path: &Path) -> Result<Mmap, BlockingError> {
    run_site(site, || {
        let file = File::open(path).map_err(|error| BlockingError::io(site, path, error))?;
        // SAFETY: the segment file is immutable once renamed into `seg/`; a
        // writer never mutates a published segment, it writes a new one.
        unsafe { MmapOptions::new().map(&file) }
            .map_err(|error| BlockingError::io(site, path, error))
    })
}

/// Read a whole file.
pub fn read_file(site: &'static str, path: &Path) -> Result<Vec<u8>, BlockingError> {
    run_site(site, || {
        std::fs::read(path).map_err(|error| BlockingError::io(site, path, error))
    })
}

/// Create a directory (and its parents).
pub fn create_dir_all(site: &'static str, dir: &Path) -> Result<(), BlockingError> {
    run_site(site, || {
        std::fs::create_dir_all(dir).map_err(|error| BlockingError::io(site, dir, error))
    })
}

/// Remove one file; a missing file is not an error (an orphan was already
/// reaped or a previous run removed it).
pub fn remove_file(site: &'static str, path: &Path) -> Result<bool, BlockingError> {
    run_site(site, || match std::fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(BlockingError::io(site, path, error)),
    })
}

/// Remove one empty directory; a missing directory is not an error.
pub fn remove_dir(site: &'static str, dir: &Path) -> Result<bool, BlockingError> {
    run_site(site, || match std::fs::remove_dir(dir) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(BlockingError::io(site, dir, error)),
    })
}

/// Remove a directory tree recursively; a missing directory is not an error.
///
/// The whole recursion is one `std::fs::remove_dir_all` call inside the seam,
/// so a snapshot delete never walks a large tree on a Tokio worker.
pub fn remove_dir_all(site: &'static str, dir: &Path) -> Result<bool, BlockingError> {
    run_site(site, || match std::fs::remove_dir_all(dir) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(BlockingError::io(site, dir, error)),
    })
}

/// List a directory's entries (paths, ascending). A missing directory is an
/// empty listing so a fresh shard opens without a special case.
pub fn read_dir(site: &'static str, dir: &Path) -> Result<Vec<PathBuf>, BlockingError> {
    run_site(site, || {
        let entries = match std::fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(BlockingError::io(site, dir, error)),
        };
        let mut paths = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|error| BlockingError::io(site, dir, error))?;
            paths.push(entry.path());
        }
        paths.sort();
        Ok(paths)
    })
}

/// Whether a path exists.
pub fn exists(site: &'static str, path: &Path) -> bool {
    run_site(site, || path.exists())
}

/// File length.
pub fn file_len(site: &'static str, path: &Path) -> Result<u64, BlockingError> {
    run_site(site, || {
        std::fs::metadata(path)
            .map(|meta| meta.len())
            .map_err(|error| BlockingError::io(site, path, error))
    })
}

/// Compress one block. Compression of a large block is IO-class CPU work and
/// never runs on a Tokio worker (`FR-OS-1716`).
pub fn compress_block(
    site: &'static str,
    codec: Codec,
    level: Option<i32>,
    input: &[u8],
) -> Result<Vec<u8>, BlockingError> {
    run_site(site, || {
        compress(codec, level, input)
            .map_err(|error| BlockingError::new(site, error.to_string()))
    })
}

/// Decompress one block through the seam.
pub fn decompress_block(
    site: &'static str,
    codec: Codec,
    input: &[u8],
    uncompressed_len: usize,
) -> Result<Vec<u8>, BlockingError> {
    run_site(site, || {
        decompress(codec, input, uncompressed_len)
            .map_err(|error| BlockingError::new(site, error.to_string()))
    })
}

/// Group the observations by site for a report.
pub fn summarise(log: &SeamLog) -> HashMap<&'static str, (usize, usize)> {
    let mut out: HashMap<&'static str, (usize, usize)> = HashMap::new();
    for entry in log.entries() {
        let slot = out.entry(entry.site).or_insert((0, 0));
        slot.0 += 1;
        if entry.context == ExecContext::AsyncWorker {
            slot.1 += 1;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn outside_a_runtime_everything_is_off_worker() {
        let observation = observe_site("unit");
        assert_eq!(observation.context, ExecContext::OffWorker);
        assert_eq!(observation.site, "unit");
        assert!(observation.thread.starts_with("ThreadId("));
    }

    #[test]
    fn run_site_records_the_site_in_the_global_log() {
        global_log().clear();
        let value = run_site("unit_site", || 7_u32);
        assert_eq!(value, 7);
        let entries = global_log().by_site("unit_site");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].context, ExecContext::OffWorker);
    }

    #[test]
    fn write_atomic_is_durable_and_leaves_no_tmp() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("manifest.json");
        write_atomic("manifest_write", &path, b"{}").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"{}");
        assert!(!temp_path_for(&path).exists());
    }

    #[test]
    fn fsync_and_read_dir_are_seam_operations() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("x");
        std::fs::write(&file, b"x").unwrap();
        fsync_path("fsync", &file).unwrap();
        fsync_dir("dir_fsync", dir.path()).unwrap();
        let paths = read_dir("read_dir", dir.path()).unwrap();
        assert_eq!(paths, vec![file.clone()]);
        assert_eq!(file_len("stat", &file).unwrap(), 1);
        assert!(exists("stat", &file));
        assert!(remove_file("unlink", &file).unwrap());
        assert!(!remove_file("unlink", &file).unwrap());
    }

    #[test]
    fn compress_block_roundtrips_through_the_codec() {
        let payload = b"a segment payload that compresses";
        let compressed = compress_block("compress_block", Codec::Zstd, None, payload).unwrap();
        let restored = decompress_block("decompress_block", Codec::Zstd, &compressed, payload.len())
            .unwrap();
        assert_eq!(restored, payload);
    }

    #[test]
    fn map_file_sees_the_written_bytes() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("seg");
        std::fs::write(&path, b"SGF1tail").unwrap();
        let map = map_file("mmap_open", &path).unwrap();
        assert_eq!(&map[..4], b"SGF1");
    }

    #[test]
    fn inline_observation_is_reported_as_a_named_violation() {
        let log = SeamLog::new();
        log.observe_inline("raw_std_fs_write", || {
            std::fs::write(tempdir().unwrap().path().join("x"), b"x").unwrap();
        });
        let events = log.by_site("raw_std_fs_write");
        assert_eq!(events.len(), 1);
        // Outside a runtime this is honestly off-worker; the async-worker case
        // is proven in `tests/off_worker.rs`.
        assert_eq!(events[0].context, ExecContext::OffWorker);
        assert!(log.all_off_worker());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_worker_observation_is_async_worker_but_sites_are_off_worker() {        let log = SeamLog::new();
        let worker = format!("{:?}", std::thread::current().id());
        let observation = observe_site("probe");
        assert_eq!(observation.context, ExecContext::AsyncWorker);
        assert_eq!(observation.thread, worker);

        // A local log that recorded the worker is not an all-off-worker log.
        log.record_site("probe");
        assert!(!log.all_off_worker());
        assert_eq!(log.violation_sites(), vec!["probe"]);

        // `offload` moves the closure to a blocking thread with a different id.
        let moved = offload("probe", || observe_site("probe")).await.unwrap();
        assert_eq!(moved.context, ExecContext::OffWorker);
        assert_ne!(moved.thread, worker);
    }

    #[test]
    fn site_classes_group_merge_flush_snapshot_and_recovery() {
        assert_eq!(classify_site(SITE_MERGE_REWRITE), SiteClass::Merge);
        assert_eq!(classify_site(SITE_MERGE_COMMIT), SiteClass::Merge);
        assert_eq!(classify_site(SITE_MERGE_DELETE), SiteClass::Merge);
        assert_eq!(classify_site(SITE_FLUSH), SiteClass::Flush);
        assert_eq!(classify_site(SITE_FLUSH_DELETE), SiteClass::Flush);
        assert_eq!(classify_site(SITE_SNAPSHOT_COPY), SiteClass::Snapshot);
        assert_eq!(classify_site(SITE_SNAPSHOT_META), SiteClass::Snapshot);
        assert_eq!(classify_site(SITE_RECOVERY_REPLAY), SiteClass::Recovery);

        let log = SeamLog::new();
        for site in [
            SITE_MERGE_REWRITE,
            SITE_MERGE_COMMIT,
            SITE_FLUSH,
            SITE_SNAPSHOT_COPY,
            SITE_RECOVERY_REPLAY,
        ] {
            log.record_site(site);
        }
        let counts = log.class_counts();
        assert_eq!(counts.get(&SiteClass::Merge), Some(&2));
        assert_eq!(counts.get(&SiteClass::Flush), Some(&1));
        assert_eq!(counts.get(&SiteClass::Snapshot), Some(&1));
        assert_eq!(counts.get(&SiteClass::Recovery), Some(&1));
        assert_eq!(log.by_class(SiteClass::Merge).len(), 2);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_saturated_private_pool_refuses_instead_of_queueing() {
        let pool = SeamPool::new(1, 0, Duration::from_millis(200));
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let holder = {
            let pool = pool.clone();
            tokio::spawn(async move {
                pool.run(SITE_MERGE_REWRITE, move || {
                    started_tx.send(()).ok();
                    release_rx.recv().ok();
                })
                .await
            })
        };
        started_rx.await.unwrap();
        let refused = pool.run(SITE_FLUSH, || ()).await.unwrap_err();
        assert!(
            refused.detail.contains("blocking pool saturated"),
            "unexpected refusal: {refused}"
        );
        assert_eq!(refused.site, SITE_FLUSH);
        assert_eq!(pool.stats().rejected, 1);
        release_tx.send(()).unwrap();
        holder.await.unwrap().unwrap();
        assert_eq!(pool.stats().completed, 1);
        assert_eq!(pool.stats().max_in_flight, 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn durability_sites_are_asserted_off_worker_and_inline_is_named() {
        let clean = SeamLog::new();
        clean.observe_inline(SITE_MERGE_REWRITE, || ());
        assert_eq!(
            clean.by_site(SITE_MERGE_REWRITE)[0].context,
            ExecContext::AsyncWorker
        );
        let offenders = assert_all_off_worker(&clean).unwrap_err();
        assert_eq!(offenders.len(), 1);
        assert_eq!(offenders[0].site, SITE_MERGE_REWRITE);

        let honest = SeamLog::new();
        for site in DURABILITY_SITES {
            // Simulate the shipped path: `run_blocking` hands the worker off.
            run_blocking(|| honest.record_site(site));
        }
        assert!(assert_all_off_worker(&honest).is_ok());
        assert!(honest
            .entries()
            .iter()
            .all(|entry| entry.context == ExecContext::OffWorker));
    }
}
