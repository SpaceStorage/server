//! `db_ts_*` and `spacestorage_timeseries_*` emission (`021` FR-100/FR-101,
//! FR-117; T202/T204).
//!
//! Two families, both **additive**:
//!
//! * the thirteen `db_ts_*` series the plan declares — ingest and query each
//!   expose **both** a rate (`*_samples_total`, `*_queries_total`) and a duration
//!   histogram, series/part/memtable/WAL/label-index state, compaction and
//!   retention counts — emitted with the `008` label discipline;
//! * the `003` FR-044 per-container accounting series
//!   (`spacestorage_timeseries_{access,hits,misses}_total`,
//!   `_operation_duration_seconds`) labelled with `type`, `level`, `namespace`,
//!   `container` and the operation, plus the
//!   `spacestorage_timeseries_routing_rules` gauge that reports the effective
//!   Prometheus rule set (`021` FR-117).
//!
//! Nothing here renames or re-types a frozen `db_lsm_*` name: `021` adds a
//! parallel `db_ts_*` family and leaves `008`/`003`/`020` untouched.
//!
//! ## Where the numbers come from
//!
//! Every counter is recorded from the engine's own transition, never from a
//! synthetic test set:
//!
//! | series | transition |
//! |--------|------------|
//! | `db_ts_ingest_samples_total`, `db_ts_ingest_duration_seconds` | [`TimeSeriesEngine::append`] (after the durable ack) |
//! | `db_ts_queries_total`, `db_ts_query_duration_seconds` | `range`, `aggregate_window`, `last`, `downsample` |
//! | `db_ts_series`, `db_ts_parts`, `db_ts_memtable_size_bytes`, `db_ts_wal_size_bytes` | state publication after every state-changing transition |
//! | `db_ts_label_index_size_bytes` | the flush/rebuild transition that built the index ([`LabelIndexSizeGauge`]) |
//! | `db_ts_compaction_total`, `db_ts_compaction_duration_seconds` | `merge` on the blocking pool |
//! | `db_ts_retention_dropped_*` | `retention_apply` |
//! | `spacestorage_timeseries_access_total{operation=…}` | every operation, with `delete_series`, `clean_tombstones` and `snapshot` distinct |
//!
//! ## No double counting
//!
//! The query path is three-shaped: `range_partition` delegates to `range`, and
//! `aggregate_merged` is the tail of `aggregate_window`. The counters therefore
//! sit at the **instance boundaries** (`range`, `aggregate_window`, `last`,
//! `downsample`) and never on both a delegating method and its delegate. A
//! fan-out copy (`distribution::copy_partition`) is counted by the target's own
//! `append`, once per acknowledged batch, so a transferred sample is neither
//! silent nor counted twice.
//!
//! ## Blocking invariant
//!
//! Recording an observation is an atomic add on an in-memory registry: no file,
//! no lock that an async worker could block on, and no fsync. The compaction and
//! merge durations are measured around the blocking-pool offload, so the
//! histogram describes the same transition that ran off-worker.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use spacestorage_observability::{
    DURATION_BUCKETS, LabelSet, Registry, SeriesSnapshot, encode_prometheus, help_for,
};

use crate::model::container::{RoutingRuleReport, TimeSeriesContainer};

// ---------------------------------------------------------------------------
// The declared `db_ts_*` names
// ---------------------------------------------------------------------------

/// `db_ts_series` — live series count.
pub const DB_TS_SERIES: &str = "db_ts_series";
/// `db_ts_parts` — live immutable part count.
pub const DB_TS_PARTS: &str = "db_ts_parts";
/// `db_ts_memtable_size_bytes` — MemTable size.
pub const DB_TS_MEMTABLE_SIZE_BYTES: &str = "db_ts_memtable_size_bytes";
/// `db_ts_wal_size_bytes` — WAL bytes durably appended.
pub const DB_TS_WAL_SIZE_BYTES: &str = "db_ts_wal_size_bytes";
/// `db_ts_compaction_total` — compactions.
pub const DB_TS_COMPACTION_TOTAL: &str = "db_ts_compaction_total";
/// `db_ts_compaction_duration_seconds` — compaction duration.
pub const DB_TS_COMPACTION_DURATION_SECONDS: &str = "db_ts_compaction_duration_seconds";
/// `db_ts_label_index_size_bytes` — label-index size.
pub const DB_TS_LABEL_INDEX_SIZE_BYTES: &str = "db_ts_label_index_size_bytes";
/// `db_ts_retention_dropped_partitions_total` — partitions dropped by retention.
pub const DB_TS_RETENTION_DROPPED_PARTITIONS_TOTAL: &str =
    "db_ts_retention_dropped_partitions_total";
/// `db_ts_retention_dropped_bytes_total` — bytes dropped by retention.
pub const DB_TS_RETENTION_DROPPED_BYTES_TOTAL: &str = "db_ts_retention_dropped_bytes_total";
/// `db_ts_queries_total` — queries (rate half of the query pair).
pub const DB_TS_QUERIES_TOTAL: &str = "db_ts_queries_total";
/// `db_ts_query_duration_seconds` — query duration (duration half).
pub const DB_TS_QUERY_DURATION_SECONDS: &str = "db_ts_query_duration_seconds";
/// `db_ts_ingest_samples_total` — ingested samples (rate half of the ingest pair).
pub const DB_TS_INGEST_SAMPLES_TOTAL: &str = "db_ts_ingest_samples_total";
/// `db_ts_ingest_duration_seconds` — ingest duration (duration half).
pub const DB_TS_INGEST_DURATION_SECONDS: &str = "db_ts_ingest_duration_seconds";

/// The declared `db_ts_*` set, in plan order. A conformance case asserts that
/// every one of these is emitted during an append/query/compaction/retention
/// workload — 0 declared-but-silent series (`021` SC-010).
pub const DECLARED_DB_TS_SERIES: &[&str] = &[
    DB_TS_SERIES,
    DB_TS_PARTS,
    DB_TS_MEMTABLE_SIZE_BYTES,
    DB_TS_WAL_SIZE_BYTES,
    DB_TS_COMPACTION_TOTAL,
    DB_TS_COMPACTION_DURATION_SECONDS,
    DB_TS_LABEL_INDEX_SIZE_BYTES,
    DB_TS_RETENTION_DROPPED_PARTITIONS_TOTAL,
    DB_TS_RETENTION_DROPPED_BYTES_TOTAL,
    DB_TS_QUERIES_TOTAL,
    DB_TS_QUERY_DURATION_SECONDS,
    DB_TS_INGEST_SAMPLES_TOTAL,
    DB_TS_INGEST_DURATION_SECONDS,
];

// ---------------------------------------------------------------------------
// The per-container accounting names (`003` FR-044)
// ---------------------------------------------------------------------------

/// Per-container operation count.
pub const TS_ACCESS_TOTAL: &str = "spacestorage_timeseries_access_total";
/// Per-container operations that returned data.
pub const TS_HITS_TOTAL: &str = "spacestorage_timeseries_hits_total";
/// Per-container operations that returned nothing.
pub const TS_MISSES_TOTAL: &str = "spacestorage_timeseries_misses_total";
/// Per-container operation duration.
pub const TS_OPERATION_DURATION_SECONDS: &str =
    "spacestorage_timeseries_operation_duration_seconds";
/// The effective Prometheus routing rule set (`021` FR-117).
pub const TS_ROUTING_RULES: &str = "spacestorage_timeseries_routing_rules";

/// Every `spacestorage_timeseries_*` series this module emits.
pub const DECLARED_TIMESERIES_SERIES: &[&str] = &[
    TS_ACCESS_TOTAL,
    TS_HITS_TOTAL,
    TS_MISSES_TOTAL,
    TS_OPERATION_DURATION_SECONDS,
    TS_ROUTING_RULES,
];

// ---------------------------------------------------------------------------
// Operation names — stable label values, never free-form strings at call sites
// ---------------------------------------------------------------------------

/// `append` (ingest).
pub const OPERATION_APPEND: &str = "append";
/// `range` (also reached through `range_partition`).
pub const OPERATION_RANGE: &str = "range";
/// `aggregate_window` (also reached through `aggregate_merged`).
pub const OPERATION_AGGREGATE_WINDOW: &str = "aggregate_window";
/// `last`.
pub const OPERATION_LAST: &str = "last";
/// `downsample` (rollup materialization).
pub const OPERATION_DOWNSAMPLE: &str = "downsample";
/// One merge/compaction pass.
pub const OPERATION_MERGE: &str = "merge";
/// `retention_apply`.
pub const OPERATION_RETENTION_APPLY: &str = "retention_apply";
/// Admin TSDB `delete_series` — a distinct operation (`021` FR-101).
pub const OPERATION_DELETE_SERIES: &str = "delete_series";
/// Admin TSDB `clean_tombstones` — a distinct operation.
pub const OPERATION_CLEAN_TOMBSTONES: &str = "clean_tombstones";
/// Admin TSDB `snapshot` — a distinct operation.
pub const OPERATION_SNAPSHOT: &str = "snapshot";

/// Every operation this engine records an access/duration for.
pub const OPERATIONS: &[&str] = &[
    OPERATION_APPEND,
    OPERATION_RANGE,
    OPERATION_AGGREGATE_WINDOW,
    OPERATION_LAST,
    OPERATION_DOWNSAMPLE,
    OPERATION_MERGE,
    OPERATION_RETENTION_APPLY,
    OPERATION_DELETE_SERIES,
    OPERATION_CLEAN_TOMBSTONES,
    OPERATION_SNAPSHOT,
];

const HELP_ACCESS: &str =
    "Time-series container operations, per op/type/level/namespace/container.";
const HELP_HITS: &str = "Time-series container operations that returned data.";
const HELP_MISSES: &str = "Time-series container operations that returned nothing.";
const HELP_OP_DURATION: &str = "Time-series container operation duration.";
const HELP_ROUTING: &str = "Effective Prometheus routing rules (1 per declared rule and default).";

// ---------------------------------------------------------------------------
// The label-index size gauge (T082)
// ---------------------------------------------------------------------------

/// A monotonic-in-transition gauge of the label-index size in bytes.
///
/// The engine sets it after every index build (flush or rebuild); a reader sees
/// exactly the byte count of the index that transition produced (`021` T082).
/// Cloning shares the counter, so the gauge can be handed to a blocking
/// transition while the engine keeps observing it.
#[derive(Debug, Clone, Default)]
pub struct LabelIndexSizeGauge {
    bytes: Arc<AtomicU64>,
}

impl LabelIndexSizeGauge {
    pub fn new() -> Self {
        Self::default()
    }

    /// The exported series name.
    pub fn name(&self) -> &'static str {
        DB_TS_LABEL_INDEX_SIZE_BYTES
    }

    /// Record the size of the index a transition just produced.
    pub fn set(&self, bytes: u64) {
        self.bytes.store(bytes, Ordering::SeqCst);
    }

    /// The recorded size.
    pub fn get(&self) -> u64 {
        self.bytes.load(Ordering::SeqCst)
    }
}

// ---------------------------------------------------------------------------
// The engine's observability registry
// ---------------------------------------------------------------------------

/// The per-engine time-series observability registry.
///
/// It is `Arc`-shared by every clone of a [`TimeSeriesEngine`], so an operation
/// on any clone contributes to the same series and a scrape sees one coherent
/// picture of one container.
///
/// [`TimeSeriesEngine`]: crate::TimeSeriesEngine
#[derive(Debug, Clone)]
pub struct TimeSeriesObservability {
    registry: Arc<Registry>,
}

impl Default for TimeSeriesObservability {
    fn default() -> Self {
        Self::new()
    }
}

impl TimeSeriesObservability {
    /// A fresh, empty observability registry.
    pub fn new() -> Self {
        Self {
            registry: Arc::new(Registry::new()),
        }
    }

    /// The underlying `008` registry (for embedding into a node scrape).
    pub fn registry(&self) -> &Arc<Registry> {
        &self.registry
    }

    /// Every emitted series, for scraping.
    pub fn snapshot(&self) -> Vec<SeriesSnapshot> {
        self.registry.snapshot()
    }

    /// The emitted series as Prometheus text, for a live scrape assertion.
    pub fn render(&self) -> String {
        encode_prometheus(&self.snapshot())
    }

    /// The `008` label set a `db_ts_*` series carries.
    ///
    /// `namespace` and `datatype` are the `008` labels the catalog names for a
    /// datatype family; `schema` and `node` are omitted because neither is known
    /// at the engine layer (the `008` contract keeps them "when known" rather
    /// than filling a sentinel). `container` is the `003` FR-044 addition that
    /// makes two containers in one namespace distinguishable when a node scrape
    /// merges registries.
    pub fn db_labels(container: &TimeSeriesContainer) -> LabelSet {
        let mut labels = LabelSet::new();
        let _ = labels.insert("namespace", container.namespace.clone());
        let _ = labels.insert("datatype", container.type_name.clone());
        let _ = labels.insert("container", container.name.clone());
        labels
    }

    /// The `003` FR-044 per-container label set, including the operation.
    pub fn container_labels(container: &TimeSeriesContainer, operation: &str) -> LabelSet {
        let mut labels = Self::db_labels(container);
        let _ = labels.insert("type", container.type_name.clone());
        let _ = labels.insert("level", level_of(container));
        let _ = labels.insert("mode", container.mode_name());
        let _ = labels.insert("operation", operation);
        labels
    }

    /// Publish the state gauges a transition just produced (`021` FR-100).
    #[allow(clippy::too_many_arguments)]
    pub fn publish_state(
        &self,
        container: &TimeSeriesContainer,
        series: u64,
        parts: u64,
        memtable_bytes: u64,
        wal_bytes: u64,
        label_index_bytes: u64,
    ) {
        let labels = Self::db_labels(container);
        for (name, value) in [
            (DB_TS_SERIES, series as f64),
            (DB_TS_PARTS, parts as f64),
            (DB_TS_MEMTABLE_SIZE_BYTES, memtable_bytes as f64),
            (DB_TS_WAL_SIZE_BYTES, wal_bytes as f64),
            (DB_TS_LABEL_INDEX_SIZE_BYTES, label_index_bytes as f64),
        ] {
            self.registry
                .set_gauge(name, labels.clone(), help_for(name), value);
        }
    }

    /// Record one acknowledged ingest: samples, duration and the access count.
    pub fn record_ingest(&self, container: &TimeSeriesContainer, samples: u64, seconds: f64) {
        let labels = Self::db_labels(container);
        self.registry.inc(
            DB_TS_INGEST_SAMPLES_TOTAL,
            labels.clone(),
            help_for(DB_TS_INGEST_SAMPLES_TOTAL),
            samples,
        );
        self.registry.observe(
            DB_TS_INGEST_DURATION_SECONDS,
            labels.clone(),
            help_for(DB_TS_INGEST_DURATION_SECONDS),
            DURATION_BUCKETS,
            seconds,
        );
        self.record_access(
            &Self::container_labels(container, OPERATION_APPEND),
            seconds,
            // A write has no hit/miss notion, so neither series is incremented.
            AccessOutcome::NoOutcome,
        );
    }

    /// Record one query: rate, duration, access and hit/miss (`021` FR-101).
    ///
    /// `series` and `samples` are what the query actually returned, so a query
    /// that matched nothing is a miss and one that returned data is a hit.
    pub fn record_query(
        &self,
        container: &TimeSeriesContainer,
        operation: &str,
        seconds: f64,
        series: usize,
        samples: usize,
    ) {
        let labels = Self::db_labels(container);
        self.registry.inc(
            DB_TS_QUERIES_TOTAL,
            labels.clone(),
            help_for(DB_TS_QUERIES_TOTAL),
            1,
        );
        self.registry.observe(
            DB_TS_QUERY_DURATION_SECONDS,
            labels,
            help_for(DB_TS_QUERY_DURATION_SECONDS),
            DURATION_BUCKETS,
            seconds,
        );
        let outcome = if series == 0 || samples == 0 {
            AccessOutcome::Miss
        } else {
            AccessOutcome::Hit
        };
        self.record_access(
            &Self::container_labels(container, operation),
            seconds,
            outcome,
        );
    }

    /// Record one merge/compaction pass (`021` FR-100).
    ///
    /// `jobs` is the number of jobs the pass actually merged: a pass that found
    /// nothing to merge records its duration and access but does not claim a
    /// compaction.
    pub fn record_compaction(&self, container: &TimeSeriesContainer, seconds: f64, jobs: usize) {
        let labels = Self::db_labels(container);
        if jobs > 0 {
            self.registry.inc(
                DB_TS_COMPACTION_TOTAL,
                labels.clone(),
                help_for(DB_TS_COMPACTION_TOTAL),
                jobs as u64,
            );
        }
        self.registry.observe(
            DB_TS_COMPACTION_DURATION_SECONDS,
            labels,
            help_for(DB_TS_COMPACTION_DURATION_SECONDS),
            DURATION_BUCKETS,
            seconds,
        );
        self.record_access(
            &Self::container_labels(container, OPERATION_MERGE),
            seconds,
            AccessOutcome::NoOutcome,
        );
    }

    /// Record one retention pass: dropped partitions, dropped bytes and access.
    pub fn record_retention(
        &self,
        container: &TimeSeriesContainer,
        seconds: f64,
        dropped_partitions: u64,
        dropped_bytes: u64,
    ) {
        let labels = Self::db_labels(container);
        if dropped_partitions > 0 {
            self.registry.inc(
                DB_TS_RETENTION_DROPPED_PARTITIONS_TOTAL,
                labels.clone(),
                help_for(DB_TS_RETENTION_DROPPED_PARTITIONS_TOTAL),
                dropped_partitions,
            );
        }
        if dropped_bytes > 0 {
            self.registry.inc(
                DB_TS_RETENTION_DROPPED_BYTES_TOTAL,
                labels,
                help_for(DB_TS_RETENTION_DROPPED_BYTES_TOTAL),
                dropped_bytes,
            );
        }
        self.record_access(
            &Self::container_labels(container, OPERATION_RETENTION_APPLY),
            seconds,
            AccessOutcome::NoOutcome,
        );
    }

    /// Record one admin TSDB operation under its own name (`021` FR-101): the
    /// delete, the cleanup and the snapshot are three distinct `operation`
    /// values, never one generic `admin`.
    pub fn record_admin(&self, container: &TimeSeriesContainer, operation: &str, seconds: f64) {
        debug_assert!(
            [
                OPERATION_DELETE_SERIES,
                OPERATION_CLEAN_TOMBSTONES,
                OPERATION_SNAPSHOT,
            ]
            .contains(&operation),
            "an admin operation must be one of the three declared names"
        );
        self.record_access(
            &Self::container_labels(container, operation),
            seconds,
            AccessOutcome::NoOutcome,
        );
    }

    /// Publish the effective Prometheus routing rule set during live traffic
    /// (`021` FR-117/SC-013; contracts/prometheus-http §4).
    ///
    /// Every declared rule and the declared default appear as a gauge `1`. The
    /// `serving` label marks the rule that served the request being recorded, so
    /// the exposure answers both "what are the rules" and "which one served
    /// this" without a second series family.
    pub fn publish_routing(
        &self,
        container: &TimeSeriesContainer,
        namespace: &str,
        rules: &[RoutingRuleReport],
        serving_container: &str,
    ) {
        for rule in rules {
            let mut labels = LabelSet::new();
            let _ = labels.insert("namespace", namespace.to_string());
            let _ = labels.insert("type", container.type_name.clone());
            let _ = labels.insert("level", level_of(container));
            let _ = labels.insert("rule", rule.name.clone());
            let _ = labels.insert("container", rule.container.clone());
            let _ = labels.insert("default", if rule.default { "true" } else { "false" });
            let _ = labels.insert(
                "serving",
                if rule.container == serving_container {
                    "true"
                } else {
                    "false"
                },
            );
            // The declared default has no selector; those rules carry no
            // `selector` label at all rather than an empty one.
            if !rule.selector.trim().is_empty() {
                let _ = labels.insert("selector", rule.selector.clone());
            }
            self.registry
                .set_gauge(TS_ROUTING_RULES, labels, HELP_ROUTING, 1.0);
        }
    }

    fn record_access(&self, labels: &LabelSet, seconds: f64, outcome: AccessOutcome) {
        self.registry
            .inc(TS_ACCESS_TOTAL, labels.clone(), HELP_ACCESS, 1);
        match outcome {
            AccessOutcome::Hit => {
                self.registry
                    .inc(TS_HITS_TOTAL, labels.clone(), HELP_HITS, 1);
            }
            AccessOutcome::Miss => {
                self.registry
                    .inc(TS_MISSES_TOTAL, labels.clone(), HELP_MISSES, 1);
            }
            AccessOutcome::NoOutcome => {}
        }
        self.registry.observe(
            TS_OPERATION_DURATION_SECONDS,
            labels.clone(),
            HELP_OP_DURATION,
            DURATION_BUCKETS,
            seconds,
        );
    }
}

/// Whether an operation has a hit/miss notion, and which way it went.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AccessOutcome {
    Hit,
    Miss,
    /// A write, a compaction, a retention pass or an admin operation: it has no
    /// notion of a cache hit, so neither counter moves.
    NoOutcome,
}

/// The `003` level of a time-series container: the segment is L2, the whole
/// engine container L3.
fn level_of(container: &TimeSeriesContainer) -> &'static str {
    if container.is_segment() { "L2" } else { "L3" }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::container::TimeSeriesContainer;
    use crate::model::options::TimeSeriesOptions;
    use spacestorage_types::{ContainerSchema, Field, StorageModeChoice, ValueDomain};

    fn schema() -> ContainerSchema {
        ContainerSchema {
            fields: vec![
                Field {
                    name: "ts".into(),
                    domain: ValueDomain::Timestamp,
                    nullable: false,
                },
                Field {
                    name: "value".into(),
                    domain: ValueDomain::Float64,
                    nullable: false,
                },
            ],
        }
    }

    fn container(name: &str, type_name: &str) -> TimeSeriesContainer {
        TimeSeriesContainer::new(
            uuid::Uuid::now_v7(),
            "metrics",
            name,
            type_name,
            StorageModeChoice::Persistent,
            schema(),
            TimeSeriesOptions::new(),
        )
        .expect("declared container")
    }

    fn series(snapshot: &[SeriesSnapshot], name: &str) -> Vec<SeriesSnapshot> {
        snapshot
            .iter()
            .filter(|entry| entry.name == name)
            .cloned()
            .collect()
    }

    /// T202: ingest exposes a rate **and** a duration, and the access series is
    /// labelled with the type name, level, namespace, container and operation.
    #[test]
    fn t202_ingest_records_both_a_rate_and_a_duration_with_the_full_label_set() {
        let engine_container = container("metrics", "timeseries");
        let observability = TimeSeriesObservability::new();
        observability.record_ingest(&engine_container, 7, 0.25);

        let samples = series(&observability.snapshot(), DB_TS_INGEST_SAMPLES_TOTAL);
        assert_eq!(samples.len(), 1);
        assert_eq!(samples[0].counter, Some(7));
        assert_eq!(samples[0].labels.get("namespace"), Some("metrics"));
        assert_eq!(samples[0].labels.get("datatype"), Some("timeseries"));
        assert_eq!(samples[0].labels.get("container"), Some("metrics"));

        let duration = series(&observability.snapshot(), DB_TS_INGEST_DURATION_SECONDS);
        assert_eq!(duration.len(), 1);
        assert_eq!(
            duration[0].kind,
            spacestorage_observability::SampleKind::Histogram
        );
        assert!(duration[0].hist_count.unwrap_or(0) >= 1);

        let access = series(&observability.snapshot(), TS_ACCESS_TOTAL);
        assert_eq!(access.len(), 1);
        assert_eq!(access[0].labels.get("type"), Some("timeseries"));
        assert_eq!(access[0].labels.get("level"), Some("L3"));
        assert_eq!(access[0].labels.get("namespace"), Some("metrics"));
        assert_eq!(access[0].labels.get("container"), Some("metrics"));
        assert_eq!(access[0].labels.get("operation"), Some(OPERATION_APPEND));
        // A write has no hit/miss notion, so neither counter is emitted for it.
        assert!(series(&observability.snapshot(), TS_HITS_TOTAL).is_empty());
        assert!(series(&observability.snapshot(), TS_MISSES_TOTAL).is_empty());
    }

    /// T202: the query pair is a rate plus a duration, and an empty result is a
    /// miss while a non-empty one is a hit.
    #[test]
    fn t202_query_records_a_rate_and_a_duration_and_distinguishes_hit_from_miss() {
        let engine_container = container("metrics", "timeseries");
        let observability = TimeSeriesObservability::new();
        observability.record_query(&engine_container, OPERATION_RANGE, 0.01, 0, 0);
        observability.record_query(&engine_container, OPERATION_RANGE, 0.02, 2, 30);

        let queries = series(&observability.snapshot(), DB_TS_QUERIES_TOTAL);
        assert_eq!(queries.len(), 1);
        assert_eq!(queries[0].counter, Some(2));
        let duration = series(&observability.snapshot(), DB_TS_QUERY_DURATION_SECONDS);
        assert_eq!(duration[0].hist_count, Some(2));

        let hits = series(&observability.snapshot(), TS_HITS_TOTAL);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].counter, Some(1));
        let misses = series(&observability.snapshot(), TS_MISSES_TOTAL);
        assert_eq!(misses.len(), 1);
        assert_eq!(misses[0].counter, Some(1));
        assert_eq!(hits[0].labels.get("operation"), Some(OPERATION_RANGE));
    }

    /// T204: the three admin operations are three distinct `operation` values.
    #[test]
    fn t204_the_three_admin_operations_are_distinct() {
        let engine_container = container("metrics", "timeseries");
        let observability = TimeSeriesObservability::new();
        for operation in [
            OPERATION_DELETE_SERIES,
            OPERATION_CLEAN_TOMBSTONES,
            OPERATION_SNAPSHOT,
        ] {
            observability.record_admin(&engine_container, operation, 0.001);
        }
        let access = series(&observability.snapshot(), TS_ACCESS_TOTAL);
        let mut operations: Vec<&str> = access
            .iter()
            .filter_map(|entry| entry.labels.get("operation"))
            .collect();
        operations.sort_unstable();
        assert_eq!(
            operations,
            vec![
                OPERATION_CLEAN_TOMBSTONES,
                OPERATION_DELETE_SERIES,
                OPERATION_SNAPSHOT
            ]
        );
        for entry in &access {
            assert_eq!(entry.labels.get("type"), Some("timeseries"));
            assert_eq!(entry.labels.get("container"), Some("metrics"));
        }
    }

    /// T204: the routing gauge reports the effective rule set, the declared
    /// default included, with the serving rule marked (FR-117).
    #[test]
    fn t204_the_routing_gauge_reports_the_effective_rule_set() {
        let engine_container = container("app_metrics", "timeseries");
        let observability = TimeSeriesObservability::new();
        let rules = vec![
            RoutingRuleReport {
                name: "app".into(),
                selector: r#"{job="app"}"#.into(),
                container: "app_metrics".into(),
                default: false,
            },
            RoutingRuleReport {
                name: "infra".into(),
                selector: r#"{job=~"node|kubelet"}"#.into(),
                container: "infra_metrics".into(),
                default: false,
            },
            RoutingRuleReport {
                name: "<default>".into(),
                selector: String::new(),
                container: "metrics".into(),
                default: true,
            },
        ];
        observability.publish_routing(&engine_container, "metrics", &rules, "app_metrics");

        let gauge = series(&observability.snapshot(), TS_ROUTING_RULES);
        assert_eq!(gauge.len(), 3);
        let by_rule = |name: &str| {
            gauge
                .iter()
                .find(|entry| entry.labels.get("rule") == Some(name))
                .expect("declared rule is exposed")
        };
        assert_eq!(by_rule("app").labels.get("serving"), Some("true"));
        assert_eq!(
            by_rule("app").labels.get("selector"),
            Some(r#"{job="app"}"#)
        );
        assert_eq!(by_rule("infra").labels.get("serving"), Some("false"));
        let default = by_rule("<default>");
        assert_eq!(default.labels.get("default"), Some("true"));
        assert_eq!(default.labels.get("serving"), Some("false"));
        // The default has no selector, so no empty `selector` label is emitted.
        assert_eq!(default.labels.get("selector"), None);
        for entry in &gauge {
            assert_eq!(entry.gauge, Some(1.0));
            assert_eq!(entry.labels.get("namespace"), Some("metrics"));
            assert_eq!(entry.labels.get("type"), Some("timeseries"));
        }
    }

    /// T203/T199: the segment type is L2, the whole container L3, and the mode
    /// label names the declared mode rather than a sentinel.
    #[test]
    fn t199_the_level_and_mode_labels_follow_the_container() {
        let segment = container("recent", "timeseries_segment");
        let labels = TimeSeriesObservability::container_labels(&segment, OPERATION_RANGE);
        assert_eq!(labels.get("level"), Some("L2"));
        assert_eq!(labels.get("type"), Some("timeseries_segment"));
        assert_eq!(labels.get("mode"), Some("persistent"));

        let whole = container("metrics", "timeseries");
        let labels = TimeSeriesObservability::container_labels(&whole, OPERATION_RANGE);
        assert_eq!(labels.get("level"), Some("L3"));
    }

    /// T202: state publication feeds every gauge from the engine's own numbers,
    /// and the label-index gauge keeps its pinned name.
    #[test]
    fn t202_state_publication_feeds_every_gauge() {
        let engine_container = container("metrics", "timeseries");
        let observability = TimeSeriesObservability::new();
        observability.publish_state(&engine_container, 12, 3, 4_096, 8_192, 1_024);

        for (name, expected) in [
            (DB_TS_SERIES, 12.0),
            (DB_TS_PARTS, 3.0),
            (DB_TS_MEMTABLE_SIZE_BYTES, 4_096.0),
            (DB_TS_WAL_SIZE_BYTES, 8_192.0),
            (DB_TS_LABEL_INDEX_SIZE_BYTES, 1_024.0),
        ] {
            let entries = series(&observability.snapshot(), name);
            assert_eq!(entries.len(), 1, "{name} is emitted once");
            assert_eq!(entries[0].gauge, Some(expected), "{name} carries the value");
        }
    }

    /// T204: compaction and retention counters move from their own transitions,
    /// and a merge that found no job does not claim a compaction.
    #[test]
    fn t204_compaction_and_retention_counters_follow_their_transitions() {
        let engine_container = container("metrics", "timeseries");
        let observability = TimeSeriesObservability::new();
        observability.record_compaction(&engine_container, 0.5, 0);
        assert!(series(&observability.snapshot(), DB_TS_COMPACTION_TOTAL).is_empty());
        observability.record_compaction(&engine_container, 0.5, 2);
        let compactions = series(&observability.snapshot(), DB_TS_COMPACTION_TOTAL);
        assert_eq!(compactions[0].counter, Some(2));
        let duration = series(&observability.snapshot(), DB_TS_COMPACTION_DURATION_SECONDS);
        assert_eq!(duration[0].hist_count, Some(2));

        observability.record_retention(&engine_container, 0.01, 1, 4_096);
        assert_eq!(
            series(
                &observability.snapshot(),
                DB_TS_RETENTION_DROPPED_PARTITIONS_TOTAL
            )[0]
            .counter,
            Some(1)
        );
        assert_eq!(
            series(
                &observability.snapshot(),
                DB_TS_RETENTION_DROPPED_BYTES_TOTAL
            )[0]
            .counter,
            Some(4_096)
        );
    }

    /// The label-index gauge keeps the pinned name and the T082 behaviour.
    #[test]
    fn the_label_index_gauge_carries_the_pinned_name_and_moves() {
        let gauge = LabelIndexSizeGauge::new();
        assert_eq!(gauge.name(), "db_ts_label_index_size_bytes");
        assert_eq!(gauge.get(), 0);
        gauge.set(4_096);
        assert_eq!(gauge.get(), 4_096);
        gauge.set(128);
        assert_eq!(gauge.get(), 128);
    }
}
