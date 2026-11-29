#![cfg(feature = "complete-product")]
//! US8: `db_ts_*` and `spacestorage_timeseries_*` emission (`021` T198-T200).
//!
//! Every case here is live (FR-110): the counters come from the real engine's
//! own transitions — a persistent container, a real flush/merge/retention
//! sequence and real queries — never from a synthetic metric set. The workload
//! is chosen so each declared transition actually runs:
//!
//! | transition | how the case forces it |
//! |------------|------------------------|
//! | ingest rate + duration | every `append` above |
//! | `db_ts_parts` / `db_ts_memtable_size_bytes` | four flushes plus one open append |
//! | `db_ts_wal_size_bytes` | persistent mode, so the WAL is real |
//! | `db_ts_label_index_size_bytes` | the index build of every flush |
//! | `db_ts_compaction_total` | four L0 parts in one epoch, then `merge` (`021` R5) |
//! | `db_ts_retention_dropped_*` | an archive partition wholly outside a 1-day window |
//! | query rate + duration | `range` (hit **and** miss), `aggregate_window`, `last`, `downsample` |
//! | the three admin operations | `delete_series`, `clean_tombstones`, `snapshot` |
//!
//! The routing gauge (T200) is published by the handler's own route-resolution
//! choke point, so the case drives real HTTP requests instead of calling the
//! gauge directly.

mod support;

use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};

use spacestorage_handler_prometheus::handler::{EngineRegistry, HttpRequest, PrometheusHandler};
use spacestorage_handler_prometheus::routing::{RoutingRule, RoutingTable};
use spacestorage_observability::{SampleKind, SeriesSnapshot};
use spacestorage_query::AggFn;
use spacestorage_timeseries::observability::{
    DB_TS_COMPACTION_DURATION_SECONDS, DB_TS_COMPACTION_TOTAL, DB_TS_INGEST_DURATION_SECONDS,
    DB_TS_INGEST_SAMPLES_TOTAL, DB_TS_LABEL_INDEX_SIZE_BYTES, DB_TS_MEMTABLE_SIZE_BYTES,
    DB_TS_PARTS, DB_TS_QUERIES_TOTAL, DB_TS_QUERY_DURATION_SECONDS,
    DB_TS_RETENTION_DROPPED_BYTES_TOTAL, DB_TS_RETENTION_DROPPED_PARTITIONS_TOTAL, DB_TS_SERIES,
    DB_TS_WAL_SIZE_BYTES, DECLARED_DB_TS_SERIES, DECLARED_TIMESERIES_SERIES,
    OPERATION_AGGREGATE_WINDOW, OPERATION_APPEND, OPERATION_CLEAN_TOMBSTONES,
    OPERATION_DELETE_SERIES, OPERATION_DOWNSAMPLE, OPERATION_LAST, OPERATION_MERGE,
    OPERATION_RANGE, OPERATION_RETENTION_APPLY, OPERATION_SNAPSHOT, OPERATIONS, TS_ACCESS_TOTAL,
    TS_HITS_TOTAL, TS_MISSES_TOTAL, TS_OPERATION_DURATION_SECONDS, TS_ROUTING_RULES,
};
use spacestorage_timeseries::{
    FixedClock, Labels, MatchOp, Matcher, TimeSeriesEngine, TimeSeriesOptions, TimeSource,
};

use support::ts_live::{PERF_START_MS, TsEngineLab, small_fixture};

const DAY_MS: i64 = 86_400_000;

/// The fixture instant, and the clock the workload writes at.
const WRITE_NOW_MS: i64 = PERF_START_MS;

/// Forty days later: with the default 30-day retention the fixture partition
/// `[PERF_START_MS, +1d)` is wholly expired, so `retention_apply` drops it
/// (`021` FR-031). A movable clock is required because a *written* timestamp is
/// always inside the write bounds, so a partition can only expire after time
/// passes.
const DROP_NOW_MS: i64 = PERF_START_MS + 40 * DAY_MS;

/// A clock the workload moves forward between the write phase and the
/// retention phase.
#[derive(Debug)]
struct StepClock(AtomicI64);

impl StepClock {
    fn new(now_ms: i64) -> Self {
        Self(AtomicI64::new(now_ms))
    }

    fn set(&self, now_ms: i64) {
        self.0.store(now_ms, Ordering::SeqCst);
    }
}

impl TimeSource for StepClock {
    fn now_ms(&self) -> i64 {
        self.0.load(Ordering::SeqCst)
    }
}

/// Every emitted series with `name`.
fn series<'a>(snapshot: &'a [SeriesSnapshot], name: &str) -> Vec<&'a SeriesSnapshot> {
    snapshot.iter().filter(|entry| entry.name == name).collect()
}

/// The single series a state gauge must have (a second one would mean the label
/// set grew without the contract saying so).
fn only_series<'a>(snapshot: &'a [SeriesSnapshot], name: &str) -> &'a SeriesSnapshot {
    let entries = series(snapshot, name);
    assert_eq!(entries.len(), 1, "{name} must be emitted exactly once");
    entries[0]
}

/// The same container the harness boots: namespace `timeseries`, container
/// `metrics`, type `timeseries`.
fn assert_db_labels(entry: &SeriesSnapshot, name: &str) {
    assert_eq!(
        entry.labels.get("namespace"),
        Some("timeseries"),
        "{name} carries the `008` namespace label"
    );
    assert_eq!(
        entry.labels.get("datatype"),
        Some("timeseries"),
        "{name} carries the `008` datatype label"
    );
    assert_eq!(
        entry.labels.get("container"),
        Some("metrics"),
        "{name} carries the per-container label"
    );
}

/// An append/query/compaction/retention workload whose every transition is real.
async fn workload() -> (tempfile::TempDir, TsEngineLab) {
    let dir = tempfile::tempdir().expect("temp dir");
    let clock = Arc::new(StepClock::new(WRITE_NOW_MS));
    let engine = TimeSeriesEngine::open_persistent(
        TsEngineLab::config(TimeSeriesOptions::new()),
        dir.path().join("container"),
        clock.clone(),
    )
    .await
    .expect("open persistent time-series engine");
    let lab = TsEngineLab {
        engine,
        clock_ms: WRITE_NOW_MS,
    };

    // 1. Four L0 parts in the fixture partition: `merge` asks for four (`021` R5).
    let truth = small_fixture();
    let chunk_len = truth.series[0].samples.len() / 4;
    for chunk in 0..4 {
        for entry in &truth.series {
            let labels = Labels::new(entry.labels.clone()).expect("fixture labels");
            let samples: Vec<(i64, f64)> = entry.samples
                [chunk * chunk_len..(chunk + 1) * chunk_len]
                .iter()
                .map(|sample| (sample.ts, sample.value))
                .collect();
            lab.append_series(labels, &samples).await;
        }
        lab.flush().await;
    }

    // 2. The compaction itself.
    let merged = lab.merge().await;
    assert!(
        merged.merged_jobs > 0,
        "four L0 parts in one epoch must produce a merge job"
    );

    // 3. Query rate and duration: a hit, a miss, and the other three shapes.
    let from = PERF_START_MS;
    let to = PERF_START_MS + 30 * 10_000;
    let hit = lab.range(&["job=api"], from, to);
    assert_eq!(hit.series.len(), 2, "the hit query returns the fixture");
    let miss = lab.range(&["__name__=absent_metric"], from, to);
    assert!(miss.series.is_empty(), "the miss query returns nothing");
    let aggregated = lab.aggregate_window(&["job=api"], from, to, 60_000, AggFn::Sum);
    assert!(aggregated.sample_count() > 0);
    let last = lab.last(&["job=api"], PERF_START_MS + 5 * 10_000, 60_000);
    assert_eq!(last.series.len(), 2);
    let downsampled = lab
        .downsample(&["job=api"], from, to, 60_000, [AggFn::Avg], "1m")
        .await;
    assert!(!downsampled.series.is_empty());

    // 4. The three admin TSDB operations, each a distinct operation. The
    //    deletion hides the first half of the fixture, so the cleanup really
    //    reclaims rows instead of being a no-op.
    lab.engine
        .delete_series(
            vec![Matcher::new("host", MatchOp::Eq, "h1").expect("matcher")],
            Some(PERF_START_MS + 30 * 10_000),
        )
        .await
        .expect("delete_series");
    lab.engine
        .clean_tombstones()
        .await
        .expect("clean_tombstones");
    lab.engine.snapshot().await.expect("snapshot");

    // 5. Time passes, so the whole fixture partition is now out of retention.
    clock.set(DROP_NOW_MS);
    let dropped = lab.retention(false).await;
    assert!(
        !dropped.dropped_partitions.is_empty(),
        "the fixture partition is wholly out of the 30-day window"
    );
    assert!(dropped.dropped_bytes > 0);
    assert_eq!(dropped.rewritten_surviving_bytes, 0);

    // 6. Live data after the drop: one durable part and one open append, so
    //    every state gauge is non-zero at scrape time.
    let live = Labels::new([
        ("__name__".to_string(), "live_total".to_string()),
        ("host".to_string(), "h3".to_string()),
    ])
    .expect("live labels");
    lab.append_series(
        live.clone(),
        &[(DROP_NOW_MS, 1.0), (DROP_NOW_MS + 10_000, 2.0)],
    )
    .await;
    lab.flush().await;
    lab.append_series(live, &[(DROP_NOW_MS + 20_000, 3.0)])
        .await;
    lab.engine.publish_observability();

    (dir, lab)
}

/// T198: all thirteen declared `db_ts_*` series are emitted with the `008` label
/// set and non-degenerate values, so ingest and query each expose both a rate
/// **and** a duration (`021` US8.1; FR-100/SC-010).
#[tokio::test]
async fn t198_every_declared_db_ts_series_is_emitted_with_a_live_value() {
    let (_dir, lab) = workload().await;
    let snapshot = lab.engine.observability().snapshot();

    // 0 declared-but-silent series.
    let emitted: BTreeSet<&str> = snapshot.iter().map(|entry| entry.name.as_str()).collect();
    let silent: Vec<&&str> = DECLARED_DB_TS_SERIES
        .iter()
        .filter(|name| !emitted.contains(**name))
        .collect();
    assert!(
        silent.is_empty(),
        "declared-but-silent db_ts_* series: {silent:?}"
    );

    // Ingest: a rate *and* a duration, both from the append path.
    let ingest_samples = only_series(&snapshot, DB_TS_INGEST_SAMPLES_TOTAL);
    assert_eq!(ingest_samples.kind, SampleKind::Counter);
    assert!(
        ingest_samples.counter.unwrap_or(0) > 0,
        "the workload ingested samples"
    );
    assert_db_labels(ingest_samples, DB_TS_INGEST_SAMPLES_TOTAL);
    let ingest_duration = only_series(&snapshot, DB_TS_INGEST_DURATION_SECONDS);
    assert_eq!(ingest_duration.kind, SampleKind::Histogram);
    assert!(ingest_duration.hist_count.unwrap_or(0) >= 1);

    // Query: a rate *and* a duration, from the five query shapes.
    let queries = only_series(&snapshot, DB_TS_QUERIES_TOTAL);
    assert_eq!(queries.kind, SampleKind::Counter);
    assert_eq!(
        queries.counter,
        Some(5),
        "range (hit + miss), aggregate_window, last and downsample are five queries"
    );
    let query_duration = only_series(&snapshot, DB_TS_QUERY_DURATION_SECONDS);
    assert_eq!(query_duration.hist_count, Some(5));

    // Compaction: the merged pass counted a job and recorded its duration.
    let compactions = only_series(&snapshot, DB_TS_COMPACTION_TOTAL);
    assert_eq!(compactions.kind, SampleKind::Counter);
    assert!(
        compactions.counter.unwrap_or(0) >= 1,
        "the merge pass counted a compaction"
    );
    let compaction_duration = only_series(&snapshot, DB_TS_COMPACTION_DURATION_SECONDS);
    assert!(compaction_duration.hist_count.unwrap_or(0) >= 1);

    // Retention: partition and byte counters moved from the drop.
    let dropped_partitions = only_series(&snapshot, DB_TS_RETENTION_DROPPED_PARTITIONS_TOTAL);
    assert!(dropped_partitions.counter.unwrap_or(0) >= 1);
    let dropped_bytes = only_series(&snapshot, DB_TS_RETENTION_DROPPED_BYTES_TOTAL);
    assert!(dropped_bytes.counter.unwrap_or(0) > 0);

    // State gauges: every one non-zero at scrape time.
    for name in [
        DB_TS_SERIES,
        DB_TS_PARTS,
        DB_TS_MEMTABLE_SIZE_BYTES,
        DB_TS_WAL_SIZE_BYTES,
        DB_TS_LABEL_INDEX_SIZE_BYTES,
    ] {
        let entry = only_series(&snapshot, name);
        assert_eq!(entry.kind, SampleKind::Gauge, "{name} is a gauge");
        assert!(
            entry.gauge.unwrap_or(0.0) > 0.0,
            "{name} is non-degenerate, got {:?}",
            entry.gauge
        );
        assert_db_labels(entry, name);
    }

    // The state gauges agree with the engine's own description.
    let stats = lab.engine.stats();
    assert_eq!(
        only_series(&snapshot, DB_TS_PARTS).gauge,
        Some(stats.parts as f64)
    );
    assert_eq!(
        only_series(&snapshot, DB_TS_SERIES).gauge,
        Some(stats.series as f64)
    );
    assert_eq!(
        only_series(&snapshot, DB_TS_MEMTABLE_SIZE_BYTES).gauge,
        Some(stats.memtable_bytes as f64)
    );
}

/// T199: per-container access counts, hits/misses and operation duration carry
/// the type name, the level, the namespace and the container, and the three
/// admin TSDB operations are distinct operations (`021` US8.2; FR-101; `003`
/// FR-044).
#[tokio::test]
async fn t199_accounting_carries_the_container_labels_and_three_distinct_admin_operations() {
    let (_dir, lab) = workload().await;
    let snapshot = lab.engine.observability().snapshot();

    // Every declared `spacestorage_timeseries_*` accounting series is present.
    let emitted: BTreeSet<&str> = snapshot.iter().map(|entry| entry.name.as_str()).collect();
    for name in [
        TS_ACCESS_TOTAL,
        TS_HITS_TOTAL,
        TS_MISSES_TOTAL,
        TS_OPERATION_DURATION_SECONDS,
    ] {
        assert!(
            emitted.contains(name),
            "{name} must be emitted by the workload"
        );
    }
    assert!(
        !emitted.contains(TS_ROUTING_RULES),
        "the routing gauge is published by the handler, not the engine alone"
    );
    assert_eq!(
        DECLARED_TIMESERIES_SERIES.len(),
        5,
        "four per-container accounting series plus the routing gauge"
    );

    let access = series(&snapshot, TS_ACCESS_TOTAL);
    assert!(!access.is_empty());
    for entry in &access {
        for label in [
            "type",
            "level",
            "mode",
            "namespace",
            "container",
            "operation",
        ] {
            assert!(
                entry
                    .labels
                    .get(label)
                    .is_some_and(|value| !value.is_empty()),
                "{TS_ACCESS_TOTAL} carries a non-empty `{label}` label: {:?}",
                entry.labels
            );
        }
        assert_eq!(entry.labels.get("type"), Some("timeseries"));
        assert_eq!(entry.labels.get("level"), Some("L3"));
        assert_eq!(entry.labels.get("namespace"), Some("timeseries"));
        assert_eq!(entry.labels.get("container"), Some("metrics"));
    }

    // Every operation the workload reached is present, and nothing else is.
    let operations: BTreeSet<&str> = access
        .iter()
        .filter_map(|entry| entry.labels.get("operation"))
        .collect();
    for expected in OPERATIONS {
        assert!(
            operations.contains(expected),
            "operation `{expected}` must be recorded, saw {operations:?}"
        );
    }
    assert_eq!(
        operations.len(),
        OPERATIONS.len(),
        "no operation outside the declared set: {operations:?}"
    );

    // The three admin operations are three distinct rows, never one `admin`.
    for operation in [
        OPERATION_DELETE_SERIES,
        OPERATION_CLEAN_TOMBSTONES,
        OPERATION_SNAPSHOT,
    ] {
        assert!(
            operations.contains(operation),
            "admin operation `{operation}` is distinct"
        );
    }

    // Hits and misses both moved, under the same container label set. Four
    // queries returned data (the hit `range`, the window, `last`, `downsample`);
    // only the disjoint `range` was a miss.
    let hits = series(&snapshot, TS_HITS_TOTAL);
    let misses = series(&snapshot, TS_MISSES_TOTAL);
    let hit_for = |operation: &str| {
        hits.iter()
            .find(|entry| entry.labels.get("operation") == Some(operation))
            .copied()
            .unwrap_or_else(|| panic!("`{operation}` must be recorded as a hit"))
    };
    assert_eq!(
        hits.len(),
        4,
        "four queries returned data: {:?}",
        hits.len()
    );
    assert_eq!(hit_for(OPERATION_RANGE).counter, Some(1));
    for operation in [
        OPERATION_AGGREGATE_WINDOW,
        OPERATION_LAST,
        OPERATION_DOWNSAMPLE,
    ] {
        assert!(hit_for(operation).counter.unwrap_or(0) >= 1);
    }
    assert_eq!(misses.len(), 1, "one miss label set: the miss `range`");
    assert_eq!(misses[0].labels.get("operation"), Some(OPERATION_RANGE));
    assert_eq!(misses[0].counter, Some(1));
    for entry in hits.iter().chain(misses.iter()) {
        assert_eq!(entry.labels.get("type"), Some("timeseries"));
        assert_eq!(entry.labels.get("level"), Some("L3"));
        assert_eq!(entry.labels.get("container"), Some("metrics"));
    }

    // Duration is a histogram on every operation, labelled the same way.
    let durations = series(&snapshot, TS_OPERATION_DURATION_SECONDS);
    assert_eq!(durations.len(), access.len());
    for entry in &durations {
        assert_eq!(entry.kind, SampleKind::Histogram);
        assert!(entry.hist_count.unwrap_or(0) >= 1);
        assert!(entry.hist_sum.unwrap_or(0.0) >= 0.0);
        assert!(entry.labels.get("operation").is_some());
    }

    // The declared operation vocabulary is the one the engine records.
    let declared: BTreeSet<&str> = OPERATIONS.iter().copied().collect();
    assert_eq!(operations, declared);
    for operation in [
        OPERATION_APPEND,
        OPERATION_RANGE,
        OPERATION_AGGREGATE_WINDOW,
        OPERATION_LAST,
        OPERATION_DOWNSAMPLE,
        OPERATION_MERGE,
        OPERATION_RETENTION_APPLY,
    ] {
        assert!(declared.contains(operation));
    }
}

/// T200: `spacestorage_timeseries_routing_rules` and the serving-container
/// exposure report the effective rule set during live traffic (`021`
/// FR-117/SC-013; contracts/prometheus-http §4).
#[tokio::test]
async fn t200_the_routing_gauge_reports_the_effective_rules_during_live_traffic() {
    let table = RoutingTable::new(
        "metrics",
        vec![RoutingRule::new("api", "api_metrics", r#"{job="api"}"#).expect("rule")],
        Some("default_metrics".into()),
    )
    .expect("routing table");

    let engines = EngineRegistry::new();
    for container in ["api_metrics", "default_metrics"] {
        let engine = TimeSeriesEngine::open_memory(
            TsEngineLab::config_named("metrics", container, TimeSeriesOptions::new()),
            Arc::new(FixedClock::new(WRITE_NOW_MS)),
        )
        .await
        .expect("memory engine");
        engines.insert(container, Arc::new(engine));
    }
    let handler = PrometheusHandler::new("metrics", table, engines);

    // A listing request with no `match[]` is served by the declared default, so
    // the handler's own route-resolution path publishes the rule set.
    let response = handler
        .handle(HttpRequest {
            method: "GET".into(),
            path: "/api/v1/labels".into(),
            query: None,
            headers: Default::default(),
            body: Vec::new(),
        })
        .await;
    assert_eq!(response.status, 200, "{:?}", response.body);

    let default_engine = handler
        .engines
        .get("default_metrics")
        .expect("default engine");
    let snapshot = default_engine.observability().snapshot();
    let gauge = series(&snapshot, TS_ROUTING_RULES);
    assert_eq!(
        gauge.len(),
        2,
        "one declared rule plus the declared default: {:?}",
        gauge
            .iter()
            .map(|entry| entry.labels.clone())
            .collect::<Vec<_>>()
    );
    let by_rule = |name: &str| {
        gauge
            .iter()
            .find(|entry| entry.labels.get("rule") == Some(name))
            .copied()
            .unwrap_or_else(|| panic!("rule `{name}` must be exposed"))
    };
    let api = by_rule("api");
    assert_eq!(api.gauge, Some(1.0));
    assert_eq!(api.labels.get("container"), Some("api_metrics"));
    assert_eq!(api.labels.get("selector"), Some(r#"{job="api"}"#));
    assert_eq!(api.labels.get("default"), Some("false"));
    assert_eq!(api.labels.get("serving"), Some("false"));
    assert_eq!(api.labels.get("namespace"), Some("metrics"));
    assert_eq!(api.labels.get("type"), Some("timeseries"));

    let default = by_rule("<default>");
    assert_eq!(default.gauge, Some(1.0));
    assert_eq!(default.labels.get("container"), Some("default_metrics"));
    assert_eq!(default.labels.get("default"), Some("true"));
    assert_eq!(
        default.labels.get("serving"),
        Some("true"),
        "the default served this request"
    );
    assert_eq!(
        default.labels.get("selector"),
        None,
        "no empty selector label"
    );

    // The serving-container exposure reports the same effective set (SC-013).
    let description = handler
        .describe_container("default_metrics")
        .expect("the served container is described");
    let routing = description.routing.expect("the routing view is attached");
    assert_eq!(routing.namespace, "metrics");
    assert_eq!(routing.serving_container, "default_metrics");
    assert_eq!(
        routing.default_container.as_deref(),
        Some("default_metrics")
    );
    assert_eq!(routing.rules.len(), 2);
    assert!(routing.served_by_default());
    assert_eq!(
        routing
            .rules
            .iter()
            .map(|rule| rule.name.as_str())
            .collect::<Vec<_>>(),
        vec!["api", "<default>"]
    );
}

// ---------------------------------------------------------------------------
// T217 — the pinned numeric ceilings
// ---------------------------------------------------------------------------

/// Env var that turns this test into the RSS-measurement child. Each mode runs
/// in its own fresh process so the allocator cannot move one mode's pages into
/// the other's measurement — the only way the `1.15x` ratio is meaningful.
const TS217_RSS_MODE: &str = "TS217_RSS_MODE";
const TS217_RSS_MARKER: &str = "TS217-RSS-DELTA-KIB=";

/// Memory-mode ceiling over the **engine-attributed** RSS delta (T224).
///
/// Derivation, not host calibration: one float row is 48 B (pinned by T223), so
/// the fixture's rows are `48 × 4_423_680 = 202.5 MiB`. The ingest produces 16
/// immutable parts for this one-day fixture, each owning a label dictionary and
/// a label index; the measured per-part metadata is 4.5 MiB, i.e. 72 MiB for 16
/// parts. `202.5 + 72 = 274.5 MiB`; the ceiling adds ~45 MiB of allocator
/// head-room and rounds to 320 MiB (72.2 B/sample), which is what the `[profile.dev]`
/// test build actually needs. The fixture/transient payload is measured in its
/// own child and subtracted, so this number describes the engine.
const TS217_MEMORY_CEILING_MIB: f64 = 320.0;
/// The memory/persistent ratio ceiling: the memory tier may not cost more than
/// 15 % of the persistent tier's resident set.
const TS217_RSS_RATIO_CEILING: f64 = 1.15;
/// `aggregate_window` p95 ceiling in an optimized (`--release`) build: plan
/// §Performance Goals (the Grafana panel budget describes a release build).
const TS217_AGGREGATE_RELEASE_MS: f64 = 400.0;
/// The same measurement under `[profile.dev]` (`opt-level = 0`,
/// `incremental = false`, `debug = 1`). T225 measured 412.7 ms p95 on host
/// `mac2925`; the ceiling is 500 ms for an unoptimized build and the gate prints
/// the profile it measured, so an optimized ceiling is never applied to a debug
/// build by accident.
const TS217_AGGREGATE_DEV_MS: f64 = 500.0;

/// The current process's resident set size in KiB, as `ps` reports it.
fn rss_kib() -> Option<u64> {
    let pid = std::process::id().to_string();
    let output = std::process::Command::new("ps")
        .args(["-o", "rss=", "-p", &pid])
        .output()
        .ok()?;
    String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse::<u64>()
        .ok()
}

fn p95(mut values: Vec<f64>) -> f64 {
    values.sort_by(|a, b| a.partial_cmp(b).expect("finite latencies"));
    let index = ((values.len() as f64 * 0.95).ceil() as usize).saturating_sub(1);
    values[index.min(values.len() - 1)]
}

/// Return freed allocator pages to the OS before sampling RSS.
///
/// Both macOS (`malloc_zone_pressure_relief`) and glibc (`malloc_trim`) keep
/// freed blocks in the process by default, so a plain RSS read after a streaming
/// ingest would publish the allocator's high-water mark rather than the memory
/// the engine still holds. Releasing free pages first makes the delta describe
/// the engine (T224).
fn release_free_pages() {
    #[cfg(target_os = "macos")]
    unsafe {
        unsafe extern "C" {
            fn malloc_zone_pressure_relief(zone: *mut std::ffi::c_void, goal: usize) -> usize;
        }
        malloc_zone_pressure_relief(std::ptr::null_mut(), 0);
    }
    #[cfg(target_os = "linux")]
    unsafe {
        unsafe extern "C" {
            fn malloc_trim(pad: usize) -> i32;
        }
        malloc_trim(0);
    }
}

fn host_name() -> String {
    std::process::Command::new("hostname")
        .output()
        .ok()
        .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_string())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "unknown-host".to_string())
}

/// The child half of the RSS measurement: one mode, one fresh process, the
/// `ts-perf-v1` fixture streamed in chunks (flushed per chunk), then the
/// attributable delta. `fixture` mode measures the generator/drop cost alone so
/// the parent can subtract it (T224).
async fn ts217_measure_rss_in_this_process(mode: &str) {
    use support::ts_live::{PERF_APPEND_CHUNKS, PERF_TOTAL_SAMPLES, ts_perf_v1_chunk};

    release_free_pages();
    let base = rss_kib().expect("the child can read its own RSS");
    if mode == "fixture" {
        // The measurement apparatus alone: build and drop every chunk exactly
        // as the engine runs do, append nothing. This is the fixture/transient
        // payload the gate subtracts, so the published number describes the
        // engine (T224).
        for chunk in 0..PERF_APPEND_CHUNKS {
            let series = ts_perf_v1_chunk(chunk, PERF_APPEND_CHUNKS);
            assert_eq!(series.len(), support::ts_live::PERF_SERIES);
            drop(series);
        }
        release_free_pages();
        let after = rss_kib().expect("the child can read its own RSS");
        println!(
            "{TS217_RSS_MARKER}{} (mode={mode} base_kib={base} after_kib={after})",
            after.saturating_sub(base)
        );
        return;
    }
    // Keep the directory alive for the whole measurement.
    let dir = tempfile::tempdir().expect("tempdir");
    let lab = match mode {
        "memory" => TsEngineLab::memory().await,
        "persistent" => {
            TsEngineLab::persistent(
                dir.path().join("container"),
                TimeSeriesOptions::new(),
                TsEngineLab::DEFAULT_NOW_MS,
            )
            .await
        }
        other => panic!("unknown TS217 RSS mode {other:?}"),
    };
    // Stream the fixture chunk by chunk and flush between chunks, so neither a
    // whole `GroundTruth` nor a whole `Vec<AppendSeries>` is resident when the
    // delta is read: what remains is the fixture in the engine (parts, index,
    // WAL), which is exactly what the ceiling is about (T224).
    let mut written = 0usize;
    for chunk in 0..PERF_APPEND_CHUNKS {
        let series = ts_perf_v1_chunk(chunk, PERF_APPEND_CHUNKS);
        let ack = lab
            .engine
            .append(spacestorage_timeseries::AppendArgs::new(series))
            .await
            .expect("append the fixture chunk");
        written += ack.samples as usize;
        lab.flush().await;
    }
    assert_eq!(written, PERF_TOTAL_SAMPLES);
    assert_eq!(lab.engine.stats().samples as usize, PERF_TOTAL_SAMPLES);
    release_free_pages();
    let after = rss_kib().expect("the child can read its own RSS");
    // Keep the engine alive until the measurement has been taken.
    drop(lab);
    println!(
        "{TS217_RSS_MARKER}{} (mode={mode} base_kib={base} after_kib={after})",
        after.saturating_sub(base)
    );
}

/// Spawn one RSS child and return its attributable delta in MiB.
fn ts217_spawn_rss_child(mode: &str) -> f64 {
    let exe = std::env::current_exe().expect("test binary path");
    let output = std::process::Command::new(exe)
        .args([
            "--exact",
            "t217_the_pinned_numeric_ceilings_hold",
            "--test-threads=1",
            "--nocapture",
        ])
        .env(TS217_RSS_MODE, mode)
        .output()
        .unwrap_or_else(|error| panic!("spawn the {mode} RSS child: {error}"));
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let delta_kib = text
        .lines()
        .find_map(|line| line.split(TS217_RSS_MARKER).nth(1))
        .unwrap_or_else(|| {
            panic!(
                "the {mode} RSS child printed no measurement (status {:?}):\n{text}",
                output.status
            )
        })
        .split_whitespace()
        .next()
        .expect("delta value")
        .parse::<f64>()
        .expect("numeric RSS delta");
    delta_kib / 1024.0
}

/// T217 (SC-002; plan §Performance Goals): the pinned numeric ceilings over the
/// `ts-perf-v1` fixture. Every measurement is printed with the host; the gate
/// fails naming exactly the ceilings that were missed. RSS is process-level and
/// measured in a fresh child process per mode, because only then does the
/// `memory / persistent` ratio reflect tier overhead rather than allocator
/// reuse.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn t217_the_pinned_numeric_ceilings_hold() {
    if let Some(mode) = std::env::var_os(TS217_RSS_MODE) {
        ts217_measure_rss_in_this_process(&mode.to_string_lossy()).await;
        return;
    }

    use spacestorage_timeseries::{AppendArgs, AppendSeries};
    use support::ts_live::{PERF_RAW_BYTES, PERF_TOTAL_SAMPLES, ts_perf_v1};

    let host = host_name();
    let profile = if cfg!(debug_assertions) {
        "dev"
    } else {
        "release"
    };
    let aggregate_ceiling = if cfg!(debug_assertions) {
        TS217_AGGREGATE_DEV_MS
    } else {
        TS217_AGGREGATE_RELEASE_MS
    };
    let mut failures: Vec<String> = Vec::new();

    // ---- RSS per mode, each in its own process --------------------------
    // `fixture` is the measurement apparatus alone (generate and drop every
    // chunk, no engine). Subtracting it leaves the engine-attributed delta, so
    // neither the fixture nor the transient `Vec<AppendSeries>` is charged to
    // the ceiling (T224).
    let fixture_mib = ts217_spawn_rss_child("fixture");
    let memory_raw_mib = ts217_spawn_rss_child("memory");
    let persistent_raw_mib = ts217_spawn_rss_child("persistent");
    let memory_mib = (memory_raw_mib - fixture_mib).max(0.0);
    let persistent_mib = (persistent_raw_mib - fixture_mib).max(0.0);
    let rss_ratio = if persistent_mib > 0.0 {
        memory_mib / persistent_mib
    } else {
        f64::INFINITY
    };

    // ---- durable-ack ingest, then four parts for queries + compaction ----
    let persistent_dir = tempfile::tempdir().expect("tempdir");
    let persistent = TsEngineLab::persistent(
        persistent_dir.path().join("container"),
        TimeSeriesOptions::new(),
        TsEngineLab::DEFAULT_NOW_MS,
    )
    .await;
    let truth = ts_perf_v1();
    let chunk = truth.series[0].samples.len() / 4;
    let mut append_secs = 0.0;
    for chunk_index in 0..4 {
        let series = truth
            .series
            .iter()
            .map(|entry| {
                AppendSeries::floats(
                    entry.labels.clone(),
                    entry.samples[chunk_index * chunk..(chunk_index + 1) * chunk]
                        .iter()
                        .map(|sample| (sample.ts, sample.value)),
                )
                .expect("chunk series")
            })
            .collect::<Vec<_>>();
        let started = std::time::Instant::now();
        persistent
            .engine
            .append(AppendArgs::new(series))
            .await
            .expect("append chunk");
        append_secs += started.elapsed().as_secs_f64();
        persistent.flush().await;
    }
    assert_eq!(
        persistent.engine.stats().samples as usize,
        PERF_TOTAL_SAMPLES,
        "the whole fixture is ingested once"
    );
    assert_eq!(persistent.engine.parts().len(), 4, "four L0 parts");
    let ingest_rate = PERF_TOTAL_SAMPLES as f64 / append_secs;

    // ---- range / aggregate_window p95 -----------------------------------
    let selector = [
        "__name__=ts_perf_value",
        "job=ts-perf",
        "instance=instance-000",
    ];
    let from = PERF_START_MS;
    let to = from + 3_600_000;
    let _ = persistent.range(&selector, from, to); // warm the index
    let mut ranges = Vec::new();
    for _ in 0..20 {
        let started = std::time::Instant::now();
        let result = persistent.range(&selector, from, to);
        ranges.push(started.elapsed().as_secs_f64() * 1000.0);
        assert_eq!(
            result.series.len(),
            64,
            "the 3-matcher selector hits 64 series"
        );
    }
    let range_p95 = p95(ranges);

    let day_end = from + 86_400_000;
    let _ = persistent.aggregate_window(&selector, from, day_end, 300_000, AggFn::Sum);
    let mut aggregates = Vec::new();
    for _ in 0..20 {
        let started = std::time::Instant::now();
        let result = persistent.aggregate_window(&selector, from, day_end, 300_000, AggFn::Sum);
        aggregates.push(started.elapsed().as_secs_f64() * 1000.0);
        assert!(!result.series.is_empty());
    }
    let aggregate_p95 = p95(aggregates);

    // ---- compaction throughput and worker stall -------------------------
    let heartbeat = tokio::spawn(async {
        let mut previous = tokio::time::Instant::now();
        let mut worst = 0u128;
        for _ in 0..5_000 {
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            let now = tokio::time::Instant::now();
            worst = worst.max(now.duration_since(previous).as_millis());
            previous = now;
        }
        worst
    });
    let started = std::time::Instant::now();
    let merge = persistent.merge().await;
    let merge_secs = started.elapsed().as_secs_f64();
    let stall_ms = heartbeat.await.expect("heartbeat joined");
    assert!(merge.merged_jobs >= 1, "the four parts merge: {merge:?}");
    let compaction_mbps = (PERF_RAW_BYTES as f64 / 1e6) / merge_secs;

    eprintln!(
        "T217 host={host} profile={profile} ingest={ingest_rate:.0} samples/s ({PERF_TOTAL_SAMPLES} in {append_secs:.2}s), \
         range_p95={range_p95:.1} ms, aggregate_p95={aggregate_p95:.1} ms (ceiling {aggregate_ceiling:.0} ms), \
         compaction={compaction_mbps:.1} MB/s ({merge_secs:.2}s), worker_stall={stall_ms} ms, \
         fixture_rss={fixture_mib:.0} MiB, memory_rss={memory_mib:.0} MiB (raw {memory_raw_mib:.0}), \
         persistent_rss={persistent_mib:.0} MiB (raw {persistent_raw_mib:.0}), rss_ratio={rss_ratio:.2}x"
    );

    if ingest_rate < 50_000.0 {
        failures.push(format!(
            "ingest {ingest_rate:.0} samples/s < 50,000 samples/s"
        ));
    }
    if range_p95 > 250.0 {
        failures.push(format!("range p95 {range_p95:.1} ms > 250 ms"));
    }
    if aggregate_p95 > aggregate_ceiling {
        failures.push(format!(
            "aggregate_window p95 {aggregate_p95:.1} ms > {aggregate_ceiling:.0} ms ({profile} profile)"
        ));
    }
    if compaction_mbps < 20.0 {
        failures.push(format!("compaction {compaction_mbps:.1} MB/s < 20 MB/s"));
    }
    if stall_ms > 50 {
        failures.push(format!("worker stall {stall_ms} ms > 50 ms"));
    }
    if memory_mib > TS217_MEMORY_CEILING_MIB {
        failures.push(format!(
            "memory-mode RSS {memory_mib:.0} MiB > {TS217_MEMORY_CEILING_MIB:.0} MiB"
        ));
    }
    if rss_ratio > TS217_RSS_RATIO_CEILING {
        failures.push(format!(
            "memory-mode RSS ratio {rss_ratio:.2}x > {TS217_RSS_RATIO_CEILING:.2}x persistent"
        ));
    }

    assert!(
        failures.is_empty(),
        "T217 pinned ceilings missed on host {host} ({profile} profile):\n  {}",
        failures.join("\n  ")
    );
}
