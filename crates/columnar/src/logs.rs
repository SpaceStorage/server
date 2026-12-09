//! Bounded in-memory `system.query_log` / `system.part_log` / `system.processes`
//! (`025` T158; FR-CH-212/213/214).
//!
//! These are real logs of real events, not placeholders:
//!
//! * every statement that reaches [`crate::engine::ColumnarEngine`] registers a
//!   live `system.processes` row before it runs and appends one `system.query_log`
//!   row when it finishes or fails;
//! * every flush/merge/removal appends the matching `system.part_log` row;
//! * the live process row's memory figure is the statement's actual result
//!   budget, updated by the executor's probe.
//!
//! ## Declared bounds and restart loss
//!
//! Both logs are bounded in memory: at most [`QUERY_LOG_MAX_ROWS`] /
//! [`PART_LOG_MAX_ROWS`] rows and no older than [`LOG_RETENTION_MS`]. They are
//! **not durable**: the files live only in this process, so a restart starts with
//! empty logs. That limitation is declared here and asserted by the gate
//! (`ch_analytics_system_logs.rs`); no code pretends the history survived.

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Instant;

use parking_lot::Mutex;
use regex::Regex;

use spacestorage_query::CancelToken;

/// Hard row bound for `system.query_log`.
pub const QUERY_LOG_MAX_ROWS: usize = 10_000;
/// Hard row bound for `system.part_log`.
pub const PART_LOG_MAX_ROWS: usize = 10_000;
/// Declared retention for both logs (one hour).
pub const LOG_RETENTION_MS: u64 = 3_600_000;

/// `system.query_log.type` values, matching ClickHouse's enum ordinals.
pub const QUERY_TYPE_START: u8 = 1;
pub const QUERY_TYPE_FINISH: u8 = 2;
pub const QUERY_TYPE_EXCEPTION_BEFORE_START: u8 = 3;
pub const QUERY_TYPE_EXCEPTION_WHILE_PROCESSING: u8 = 4;

/// `system.part_log.event_type` values, matching ClickHouse's `Enum8` ordinals
/// (`NewPart=1, MergeParts=2, DownloadPart=3, RemovePart=4, MutatePart=5`).
/// The column is surfaced as `UInt8`; the enum-name deviation is documented in
/// `docs/milestones/009-full-product.md` (`T260`).
pub const PART_TYPE_NEW: u8 = 1;
pub const PART_TYPE_MERGE: u8 = 2;
pub const PART_TYPE_DOWNLOAD: u8 = 3;
pub const PART_TYPE_REMOVE: u8 = 4;
pub const PART_TYPE_MUTATE: u8 = 5;

/// The ClickHouse event name for a `system.part_log.event_type` ordinal.
/// `system.events` counts by this name, so the ordinal and the name cannot
/// drift apart.
pub fn part_event_name(kind: u8) -> &'static str {
    match kind {
        PART_TYPE_NEW => "NewPart",
        PART_TYPE_MERGE => "MergeParts",
        PART_TYPE_DOWNLOAD => "DownloadPart",
        PART_TYPE_REMOVE => "RemovePart",
        PART_TYPE_MUTATE => "MutatePart",
        _ => "Unknown",
    }
}

/// One finished/failed statement.
#[derive(Debug, Clone, PartialEq)]
pub struct QueryLogRow {
    pub kind: u8,
    pub event_time: u64,
    pub event_date: i32,
    pub query_start_time: u64,
    pub query_duration_ms: u64,
    pub query_id: String,
    pub query: String,
    pub user: String,
    pub tenant: String,
    pub is_initial_query: u8,
    pub read_rows: u64,
    pub read_bytes: u64,
    pub written_rows: u64,
    pub result_rows: u64,
    pub memory_usage: u64,
    pub exception_code: u32,
    pub exception: String,
    pub settings: String,
    pub cancelled: u8,
}

impl QueryLogRow {
    /// A successful finish row.
    pub fn finished(
        event_time: u64,
        query_start_time: u64,
        started: Instant,
        query_id: String,
        query: String,
        user: String,
        tenant: String,
        read_rows: u64,
        read_bytes: u64,
        written_rows: u64,
        result_rows: u64,
        memory_usage: u64,
        settings: String,
    ) -> Self {
        Self {
            kind: QUERY_TYPE_FINISH,
            event_date: day_of(event_time),
            event_time,
            query_start_time,
            query_duration_ms: started.elapsed().as_millis() as u64,
            query_id,
            query,
            user,
            tenant,
            is_initial_query: 1,
            read_rows,
            read_bytes,
            written_rows,
            result_rows,
            memory_usage,
            exception_code: 0,
            exception: String::new(),
            settings,
            cancelled: 0,
        }
    }

    /// A failed statement. `before_start` selects ClickHouse's
    /// `ExceptionBeforeStart` ordinal; a cancelled statement is both.
    pub fn failed(
        event_time: u64,
        query_start_time: u64,
        started: Instant,
        query_id: String,
        query: String,
        user: String,
        tenant: String,
        exception_code: u32,
        exception: String,
        cancelled: bool,
        before_start: bool,
        settings: String,
    ) -> Self {
        Self {
            kind: if before_start {
                QUERY_TYPE_EXCEPTION_BEFORE_START
            } else {
                QUERY_TYPE_EXCEPTION_WHILE_PROCESSING
            },
            event_date: day_of(event_time),
            event_time,
            query_start_time,
            query_duration_ms: started.elapsed().as_millis() as u64,
            query_id,
            query,
            user,
            tenant,
            is_initial_query: 1,
            read_rows: 0,
            read_bytes: 0,
            written_rows: 0,
            result_rows: 0,
            memory_usage: 0,
            exception_code,
            exception,
            settings,
            cancelled: u8::from(cancelled),
        }
    }

    /// A `QueryStart` marker (ClickHouse emits both start and finish rows when
    /// `log_query_start` is on). The engine records the finish row as the single
    /// authoritative event; this constructor exists so a future setting can
    /// enable start rows without changing the wire shape.
    pub fn started(
        event_time: u64,
        query_id: String,
        query: String,
        user: String,
        tenant: String,
        settings: String,
    ) -> Self {
        Self {
            kind: QUERY_TYPE_START,
            event_date: day_of(event_time),
            event_time,
            query_start_time: event_time,
            query_duration_ms: 0,
            query_id,
            query,
            user,
            tenant,
            is_initial_query: 1,
            read_rows: 0,
            read_bytes: 0,
            written_rows: 0,
            result_rows: 0,
            memory_usage: 0,
            exception_code: 0,
            exception: String::new(),
            settings,
            cancelled: 0,
        }
    }
}

/// One part event.
#[derive(Debug, Clone, PartialEq)]
pub struct PartLogRow {
    pub kind: u8,
    pub event_time: u64,
    pub event_date: i32,
    pub duration_ms: u64,
    pub database: String,
    pub table: String,
    pub part_name: String,
    pub partition_id: String,
    pub rows: u64,
    pub size_in_bytes: u64,
    pub merged_from: String,
    pub error: String,
}

impl PartLogRow {
    pub fn new_part(
        event_time: u64,
        duration_ms: u64,
        database: String,
        table: String,
        part_name: String,
        partition_id: String,
        rows: u64,
        size_in_bytes: u64,
    ) -> Self {
        Self {
            kind: PART_TYPE_NEW,
            event_date: day_of(event_time),
            event_time,
            duration_ms,
            database,
            table,
            part_name,
            partition_id,
            rows,
            size_in_bytes,
            merged_from: String::new(),
            error: String::new(),
        }
    }

    pub fn merge(
        event_time: u64,
        duration_ms: u64,
        database: String,
        table: String,
        part_name: String,
        partition_id: String,
        rows: u64,
        size_in_bytes: u64,
        merged_from: Vec<String>,
    ) -> Self {
        Self {
            kind: PART_TYPE_MERGE,
            merged_from: merged_from.join(", "),
            ..Self::new_part(
                event_time,
                duration_ms,
                database,
                table,
                part_name,
                partition_id,
                rows,
                size_in_bytes,
            )
        }
    }

    pub fn removed(
        event_time: u64,
        database: String,
        table: String,
        part_name: String,
        partition_id: String,
        rows: u64,
        size_in_bytes: u64,
    ) -> Self {
        Self {
            kind: PART_TYPE_REMOVE,
            ..Self::new_part(
                event_time,
                0,
                database,
                table,
                part_name,
                partition_id,
                rows,
                size_in_bytes,
            )
        }
    }

    /// `MutatePart` (`T260`): a part produced by an `ALTER TABLE … UPDATE`/
    /// `DELETE`/TTL rewrite.
    pub fn mutated(
        event_time: u64,
        database: String,
        table: String,
        part_name: String,
        partition_id: String,
        rows: u64,
        size_in_bytes: u64,
    ) -> Self {
        Self {
            kind: PART_TYPE_MUTATE,
            ..Self::new_part(
                event_time,
                0,
                database,
                table,
                part_name,
                partition_id,
                rows,
                size_in_bytes,
            )
        }
    }
}

/// One live statement as `system.processes` sees it.
#[derive(Debug, Clone, PartialEq)]
pub struct ProcessRow {
    pub query_id: String,
    pub user: String,
    pub tenant: String,
    pub address: String,
    pub elapsed: f64,
    pub read_rows: u64,
    pub read_bytes: u64,
    pub memory_usage: u64,
    pub is_cancelled: u8,
    pub query: String,
}

#[derive(Debug)]
struct LiveProcess {
    query_id: String,
    user: String,
    tenant: String,
    address: String,
    query: String,
    started: Instant,
    memory: Arc<AtomicU64>,
    cancel: CancelToken,
}

/// A point-in-time copy of the three sources, taken under one lock.
#[derive(Debug, Clone, Default)]
pub struct LogsSnapshot {
    pub query_log: Vec<QueryLogRow>,
    pub part_log: Vec<PartLogRow>,
    pub processes: Vec<ProcessRow>,
}

/// The node's one bounded in-memory log set.
#[derive(Default)]
pub struct SystemLogs {
    query_log: Mutex<VecDeque<QueryLogRow>>,
    part_log: Mutex<VecDeque<PartLogRow>>,
    processes: Mutex<BTreeMap<String, LiveProcess>>,
}

/// Scrub credentials from a statement before it is stored in
/// `system.processes`/`system.query_log` (`025` W7 `T220`; FR-CH-246).
///
/// The scrubber is deliberately narrow: it removes *values* attached to a
/// credential key (`password = …`, `token: …`, `IDENTIFIED BY '…'`) and URI
/// user-info, and leaves the rest of the statement intact so operators can still
/// tell what ran. It is not a SQL rewriter; the executed plan never carries the
/// secret because the secret lives only in the statement text.
pub fn redact_query_text(query: &str) -> String {
    static KEY_VALUE: OnceLock<Regex> = OnceLock::new();
    static IDENTIFIED: OnceLock<Regex> = OnceLock::new();
    static URI: OnceLock<Regex> = OnceLock::new();
    let key_value = KEY_VALUE.get_or_init(|| {
        Regex::new(
            r#"(?i)\b(password|passwd|pwd|secret|token|api_key|access_key|secret_key)\b\s*(=|:)\s*('(?:[^']|'')*'|"(?:[^"]|"")*"|[^\s,;)]+)"#,
        )
        .expect("credential key regex")
    });
    let identified = IDENTIFIED.get_or_init(|| {
        Regex::new(r"(?i)\bidentified\s+(?:with\s+[a-z0-9_]+\s+)?by\s+('(?:[^']|'')*'|[^\s,;)]+)")
            .expect("identified-by regex")
    });
    let uri = URI.get_or_init(|| {
        Regex::new(r"([a-z][a-z0-9+.-]*://)[^/\s:@]+:[^/\s@]+@").expect("uri credential regex")
    });
    let redacted = key_value.replace_all(query, "$1$2<redacted>");
    let redacted = identified.replace_all(&redacted, "IDENTIFIED BY <redacted>");
    uri.replace_all(&redacted, "$1<redacted>@").into_owned()
}

impl SystemLogs {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a live statement and return the progress probe the executor
    /// updates with its charged result bytes.
    pub fn process_start(
        &self,
        query_id: String,
        user: String,
        tenant: String,
        address: String,
        query: String,
        cancel: CancelToken,
    ) -> Arc<AtomicU64> {
        let memory = Arc::new(AtomicU64::new(0));
        self.processes.lock().insert(
            query_id.clone(),
            LiveProcess {
                query_id,
                user,
                tenant,
                address,
                query,
                started: Instant::now(),
                memory: Arc::clone(&memory),
                cancel,
            },
        );
        memory
    }

    /// Remove the live row once the statement is no longer executing.
    pub fn process_end(&self, query_id: &str) {
        self.processes.lock().remove(query_id);
    }

    /// Cancel one live statement by the `query_id` its `system.processes` row
    /// advertises. Returns `false` when no live statement has that id, so a
    /// caller reports a named miss instead of a silent success (`FR-CH-230`).
    ///
    /// This only flips the statement's own [`CancelToken`]: the executor stops
    /// at its next cancellation point and the statement finishes with
    /// `CANNOT_PARSE_INPUT_ASSERTION_FAILED`/`Cancelled` exactly as a client
    /// disconnect would leave it. Nothing here decides *who* may cancel; the
    /// caller authorizes first (the console resolves the live row in its own
    /// tenant and login).
    pub fn cancel(&self, query_id: &str) -> bool {
        match self.processes.lock().get(query_id) {
            Some(process) => {
                process.cancel.cancel();
                true
            }
            None => false,
        }
    }

    pub fn process_count(&self) -> usize {
        self.processes.lock().len()
    }

    /// `025` W7 `T219` (`FR-CH-258`): flip every live statement's token and
    /// return how many were cancelled. Each statement still finishes through
    /// its own cancellation point; nothing here interrupts a worker.
    pub fn cancel_all(&self) -> usize {
        let processes = self.processes.lock();
        for process in processes.values() {
            process.cancel.cancel();
        }
        processes.len()
    }

    /// Append a query-log row, enforcing the declared row and age bounds.
    pub fn record_query(&self, row: QueryLogRow) {
        let now = row.event_time;
        let mut log = self.query_log.lock();
        log.push_back(row);
        evict(&mut log, QUERY_LOG_MAX_ROWS, now, |row| row.event_time);
    }

    /// Append a part-log row, enforcing the declared row and age bounds.
    pub fn record_part(&self, row: PartLogRow) {
        let now = row.event_time;
        let mut log = self.part_log.lock();
        log.push_back(row);
        evict(&mut log, PART_LOG_MAX_ROWS, now, |row| row.event_time);
    }

    /// Union of the three sources for one `system_input` build.
    pub fn snapshot(&self) -> LogsSnapshot {
        let processes = self
            .processes
            .lock()
            .values()
            .map(|process| ProcessRow {
                query_id: process.query_id.clone(),
                user: process.user.clone(),
                tenant: process.tenant.clone(),
                address: process.address.clone(),
                elapsed: process.started.elapsed().as_secs_f64(),
                // Live counters are only known when the statement completes;
                // the finish row in `query_log` carries the real totals.
                read_rows: 0,
                read_bytes: 0,
                memory_usage: process.memory.load(Ordering::Relaxed),
                is_cancelled: u8::from(process.cancel.is_cancelled()),
                query: process.query.clone(),
            })
            .collect();
        LogsSnapshot {
            query_log: self.query_log.lock().iter().cloned().collect(),
            part_log: self.part_log.lock().iter().cloned().collect(),
            processes,
        }
    }

    pub fn query_log_len(&self) -> usize {
        self.query_log.lock().len()
    }

    pub fn part_log_len(&self) -> usize {
        self.part_log.lock().len()
    }
}

/// Wall-clock milliseconds since the Unix epoch. The one clock both logs use.
pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

fn day_of(millis: u64) -> i32 {
    (millis / 86_400_000) as i32
}

fn evict<T>(
    log: &mut VecDeque<T>,
    max_rows: usize,
    now: u64,
    timestamp: impl Fn(&T) -> u64,
) {
    while log.len() > max_rows {
        log.pop_front();
    }
    while log
        .front()
        .map(|row| now.saturating_sub(timestamp(row)) > LOG_RETENTION_MS)
        .unwrap_or(false)
    {
        log.pop_front();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credentials_are_redacted_from_the_stored_statement() {
        for (input, needle) in [
            ("CREATE USER u IDENTIFIED BY 'hunter2'", "hunter2"),
            ("SELECT * FROM t SETTINGS password = 'hunter2'", "hunter2"),
            ("SELECT token: abc123", "abc123"),
        ] {
            let redacted = redact_query_text(input);
            assert!(
                !redacted.contains(needle),
                "{input} -> {redacted} still carries {needle}"
            );
            assert!(redacted.contains("<redacted>"), "{redacted}");
        }
        assert!(
            redact_query_text("SELECT 'postgres://user:hunter2@db/x'").contains("://<redacted>@"),
            "URI user-info is redacted"
        );
        // A non-credential statement is left intact.
        assert_eq!(redact_query_text("SELECT id FROM t"), "SELECT id FROM t");
    }

    fn row(at: u64) -> QueryLogRow {
        QueryLogRow::started(at, "q".into(), "SELECT 1".into(), "u".into(), "n".into(), String::new())
    }

    /// T158: the row bound is the declared constant and the oldest row goes first.
    #[test]
    fn query_log_evicts_at_the_declared_row_bound() {
        let logs = SystemLogs::new();
        for index in 0..(QUERY_LOG_MAX_ROWS + 5) {
            logs.record_query(row(1_000 + index as u64));
        }
        assert_eq!(logs.query_log_len(), QUERY_LOG_MAX_ROWS);
        let snapshot = logs.snapshot();
        assert_eq!(snapshot.query_log.first().unwrap().event_time, 1_005);
        assert_eq!(
            snapshot.query_log.last().unwrap().event_time,
            1_000 + QUERY_LOG_MAX_ROWS as u64 + 4
        );
    }

    /// T158: rows older than the declared retention are dropped on the next append.
    #[test]
    fn query_log_drops_rows_past_the_declared_retention() {
        let logs = SystemLogs::new();
        logs.record_query(row(1_000));
        logs.record_query(row(1_000 + LOG_RETENTION_MS + 1));
        let snapshot = logs.snapshot();
        assert_eq!(snapshot.query_log.len(), 1);
        assert_eq!(snapshot.query_log[0].event_time, 1_000 + LOG_RETENTION_MS + 1);
    }

    /// T158: `system.processes` is live — it appears on start, shows the probe's
    /// real memory, and disappears on end.
    #[test]
    fn processes_show_live_memory_and_disappear_on_end() {
        let logs = SystemLogs::new();
        let memory = logs.process_start(
            "q1".into(),
            "alice".into(),
            "tenant".into(),
            "127.0.0.1".into(),
            "SELECT * FROM big".into(),
            CancelToken::new(),
        );
        memory.store(4096, Ordering::Relaxed);
        let snapshot = logs.snapshot();
        assert_eq!(snapshot.processes.len(), 1);
        assert_eq!(snapshot.processes[0].memory_usage, 4096);
        assert_eq!(snapshot.processes[0].query, "SELECT * FROM big");
        logs.process_end("q1");
        assert!(logs.snapshot().processes.is_empty());
    }

    /// T158: a cancelled live statement is reported as cancelled.
    #[test]
    fn processes_report_cancellation() {
        let logs = SystemLogs::new();
        let cancel = CancelToken::new();
        logs.process_start(
            "q2".into(),
            "bob".into(),
            "tenant".into(),
            "::1".into(),
            "SELECT sleep()".into(),
            cancel.clone(),
        );
        cancel.cancel();
        assert_eq!(logs.snapshot().processes[0].is_cancelled, 1);
    }

    /// `FR-CH-230`: cancelling by id flips that statement's own token and a
    /// second id is a miss, not a silent success.
    #[test]
    fn cancel_by_query_id_flips_only_the_named_statement() {
        let logs = SystemLogs::new();
        let first = CancelToken::new();
        let second = CancelToken::new();
        logs.process_start(
            "q1".into(),
            "alice".into(),
            "tenant".into(),
            "127.0.0.1".into(),
            "SELECT 1".into(),
            first.clone(),
        );
        logs.process_start(
            "q2".into(),
            "alice".into(),
            "tenant".into(),
            "127.0.0.1".into(),
            "SELECT 2".into(),
            second.clone(),
        );
        assert!(logs.cancel("q1"));
        assert!(first.is_cancelled(), "the named statement is cancelled");
        assert!(!second.is_cancelled(), "an unrelated statement is untouched");
        assert!(!logs.cancel("absent"), "an unknown id is a miss");
        logs.process_end("q1");
        assert!(!logs.cancel("q1"), "a finished statement is no longer live");
    }
}
