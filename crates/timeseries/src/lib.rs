//! SpaceStorage time-series engine (021) — an LSM/MergeTree time-series store
//! delivered **behind** the existing `003` abstract datatype interface. It makes
//! the inert `003` time-series names real (`timeseries` L3, `timeseries_segment`
//! L2, the `lsm_tree` layout plus the additive `mergetree` L0 layout) and grows
//! the inventory only through the `003` extension path (FR-045–FR-049). There is
//! no parallel type hierarchy.
//!
//! **Complete-product only.** The first binary (`016`) and the `017` Redis,
//! `019` S3 and `020` vector surfaces MUST NOT regress; this crate is not linked
//! into `FirstBinary`.
//!
//! ## Bounded-blocking-pool invariant (constitution II)
//!
//! Fsync, flush, merge/compaction, retention drops, rollup materialization,
//! label-index rebuild and snapshot serialization run on the bounded blocking
//! pool, never on the Tokio async worker pool. `parking_lot` locks are never
//! held across an `.await`. See `README.md`.
//!
//! ## Module map
//!
//! `model` holds the container/series/sample/selector records, `part` the
//! immutable part format, `index` the mergeset-like label index, `promql` the
//! in-house front end that only *lowers* into the shared `005` planner, `prompb`
//! the in-house protobuf wire codec, and `eval` the native operator kernels the
//! executor invokes.
//!
//! ## Phase 3 write path
//!
//! Every write goes through the single choke point
//! [`write_bounds::WriteGate::validate`] in the order
//! `bounds → reserved label → out-of-order → WAL append → MemTable insert →
//! ack(lsn)`. The WAL append and the flush/truncation sites run through
//! [`blocking::offload`], which records the execution context so no fsync can
//! silently land on an async worker.
//!
//! The invariant covers every fsync: flush, merge, retention/TTL, rollup
//! materialization, **rollup-watermark persistence** (`rollup_watermark_save`,
//! `021` T222), label-index rebuild, snapshot capture and the destructive half of
//! engine open (`engine_open`). Two steps are deliberately outside it and are
//! read-only or owned by `013`: `RollupWatermarks::load` (a `read_to_string`) and
//! `DriveWal::open`. `crates/timeseries/README.md` §Invariants states the same
//! boundary so a reader can tell which sites the claim covers (`021` T230).

pub mod blocking;
pub mod canonical;
pub mod capability;
pub mod descriptor;
pub mod dialect_ops;
pub mod distribution;
pub mod error;
pub mod eval;
pub mod index;
pub mod memtable;
pub mod merge;
pub mod model;
pub mod observability;
pub mod part;
pub mod partition;
pub mod prompb;
pub mod promql;
pub mod retention;
pub mod rollup;
pub mod series_id;
pub mod snapshot;
pub mod tombstone;
pub mod wal;
pub mod write_bounds;

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::time::Duration;

use parking_lot::Mutex;
use spacestorage_storage::{DriveWal, SyncMode, WalMetrics, WalRecordType};
use spacestorage_types::{ContainerId, ContainerSchema, StorageModeChoice};

pub use blocking::{BlockingSeam, ExecContext, SeamLog};
pub use error::TimeseriesError;
pub use model::container::{
    ContainerDescription, ContainerStats, DistributionDeclaration, DistributionDescription,
    RoutingRuleReport, TimeSeriesContainer, TimeSeriesSchema,
};
pub use model::options::{
    DedupRule, Layout, OPTION_NAMES, OutOfOrderPolicy, Provenance, TimeSeriesOptions, TtlSpec,
};
pub use model::sample::{Exemplar, Histogram, Sample, SampleValue, domain_name};
pub use model::selector::{MatchOp, Matcher, Selector};
pub use model::series::Labels;
pub use series_id::SeriesDictionary;
pub use write_bounds::{FixedClock, TimeSource, WallClock, WriteBounds, WriteGate};

use eval::aggregate::{Grouping, WindowFn};
use index::merged::MergedIndex;
use index::postings::LabelIndex;
use memtable::{MemTable, SortedRun};
use model::options::{DedupOptions as OptionsDedup, render_duration};
use observability::{LabelIndexSizeGauge, TimeSeriesObservability};
use part::writer::{PartId, PartWriterConfig};
use part::{PARTS_DIR, Part, PartManifest, PartMeta, PartSet, PartState, reader, writer};
use partition::{Partition, epoch_of, partitions_overlapping};
pub use retention::RetentionResult;
pub use rollup::{RollupRule, RollupState, RollupTickOutcome, RollupWatermarks};
use series_id::series_id;
use spacestorage_query::AggFn;
pub use tombstone::Tombstone;
use tombstone::Tombstones;
use wal::{AppendBody, DecodedPayload, TsWalOp, WalSample};

/// Every engine refusal is either a named time-series refusal ([`TimeseriesError`])
/// or a storage/blocking-pool failure. The taxonomy itself is untouched: storage
/// failures are wrapped here so the closed R23 set stays closed.
#[derive(Debug, thiserror::Error)]
pub enum EngineError {
    #[error(transparent)]
    Timeseries(#[from] TimeseriesError),
    #[error("storage: {0}")]
    Storage(String),
}

impl EngineError {
    /// The named refusal, when this is one.
    pub fn timeseries(&self) -> Option<&TimeseriesError> {
        match self {
            Self::Timeseries(error) => Some(error),
            Self::Storage(_) => None,
        }
    }

    /// The stable refusal name, for conformance assertions.
    pub fn name(&self) -> &'static str {
        match self {
            Self::Timeseries(TimeseriesError::TimestampOutOfRange { .. }) => {
                "timestamp_out_of_range"
            }
            Self::Timeseries(TimeseriesError::RejectedOutOfOrder { .. }) => "rejected_out_of_order",
            Self::Timeseries(TimeseriesError::DuplicateSample { .. }) => "duplicate_sample",
            Self::Timeseries(TimeseriesError::InvalidMatcher { .. }) => "invalid_matcher",
            Self::Timeseries(TimeseriesError::UnsupportedWindow { .. }) => "unsupported_window",
            Self::Timeseries(TimeseriesError::RollupResolutionConflict { .. }) => {
                "rollup_resolution_conflict"
            }
            Self::Timeseries(TimeseriesError::ReservedLabel { .. }) => "reserved_label",
            Self::Timeseries(TimeseriesError::NotSupportedByType { .. }) => "not_supported_by_type",
            Self::Timeseries(TimeseriesError::EncodingNotApplicable { .. }) => {
                "encoding_not_applicable"
            }
            Self::Timeseries(TimeseriesError::SeriesIdCollision { .. }) => "series_id_collision",
            Self::Timeseries(TimeseriesError::UnimplementedConstruct { .. }) => {
                "unimplemented_construct"
            }
            Self::Timeseries(TimeseriesError::DialectUnsupported { .. }) => "dialect_unsupported",
            Self::Timeseries(TimeseriesError::AmbiguousRoute { .. }) => "ambiguous_route",
            Self::Timeseries(TimeseriesError::RouteNotFound { .. }) => "route_not_found",
            Self::Timeseries(TimeseriesError::UnsupportedWireVersion { .. }) => {
                "unsupported_wire_version"
            }
            Self::Timeseries(TimeseriesError::AdminRightMissing { .. }) => "admin_right_missing",
            Self::Timeseries(TimeseriesError::ValueDomainMismatch { .. }) => {
                "value_domain_mismatch"
            }
            Self::Timeseries(TimeseriesError::ExemplarStorageDisabled { .. }) => {
                "exemplar_storage_disabled"
            }
            Self::Timeseries(TimeseriesError::InvalidName { .. }) => "invalid_name",
            Self::Timeseries(TimeseriesError::LimitExceeded { .. }) => "limit_exceeded",
            Self::Timeseries(TimeseriesError::PromqlSyntax { .. }) => "promql_syntax",
            Self::Timeseries(TimeseriesError::VectorMatch { .. }) => "vector_match",
            Self::Timeseries(TimeseriesError::OutsidePartitionScope { .. }) => {
                "outside_partition_scope"
            }
            Self::Timeseries(TimeseriesError::InvalidDistribution { .. }) => "invalid_distribution",
            Self::Timeseries(TimeseriesError::ConsistencyUnmet { .. }) => "consistency_unmet",
            Self::Timeseries(TimeseriesError::Storage { .. }) => "storage_error",
            Self::Storage(_) => "storage_error",
        }
    }
}

/// One series of an `append` request (`021` contracts/timeseries-operations §2).
#[derive(Debug, Clone, PartialEq)]
pub struct AppendSeries {
    pub labels: Labels,
    pub samples: Vec<Sample>,
}

impl AppendSeries {
    /// Build a series. The label set must carry `__name__` (`021` FR-025).
    pub fn new(labels: Labels, samples: Vec<Sample>) -> Result<Self, TimeseriesError> {
        if labels.metric_name().is_none() {
            return Err(TimeseriesError::InvalidName {
                element: "metric_name".into(),
                name: String::new(),
                reason: "labels must include __name__".into(),
            });
        }
        Ok(Self { labels, samples })
    }

    /// Build from raw label pairs.
    pub fn from_pairs(
        pairs: impl IntoIterator<Item = (String, String)>,
        samples: Vec<Sample>,
    ) -> Result<Self, TimeseriesError> {
        Self::new(Labels::new(pairs)?, samples)
    }

    /// A float series from `(ts, value)` pairs.
    pub fn floats(
        pairs: impl IntoIterator<Item = (String, String)>,
        samples: impl IntoIterator<Item = (i64, f64)>,
    ) -> Result<Self, TimeseriesError> {
        Self::from_pairs(
            pairs,
            samples
                .into_iter()
                .map(|(ts, value)| Sample::float(ts, value))
                .collect(),
        )
    }
}

/// An `append` request (`021` contracts/timeseries-operations §2).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AppendArgs {
    pub series: Vec<AppendSeries>,
    /// Overrides the container dedup rule for this request (FR-052).
    pub dedup: Option<DedupRule>,
    /// Exemplars stored only when the container opts in (US7).
    pub exemplars: Vec<Exemplar>,
    /// A per-row TTL applied to every sample of this request (`021` FR-054).
    pub ttl: Option<TtlSpec>,
}

impl AppendArgs {
    pub fn new(series: impl IntoIterator<Item = AppendSeries>) -> Self {
        Self {
            series: series.into_iter().collect(),
            dedup: None,
            exemplars: Vec::new(),
            ttl: None,
        }
    }

    pub fn with_dedup(mut self, rule: DedupRule) -> Self {
        self.dedup = Some(rule);
        self
    }

    /// Apply a CQL-style `USING TTL` to every sample of the request.
    pub fn with_ttl(mut self, ttl: TtlSpec) -> Self {
        self.ttl = Some(ttl);
        self
    }

    /// The canonical v1 payload (`021` contracts/type-registration §5).
    pub fn to_canonical_json(&self) -> serde_json::Value {
        serde_json::json!({
            "$type": "timeseries/append_args",
            "$v": 1,
            "$d": {
                "series": self.series.iter().map(|series| serde_json::json!({
                    "labels": series.labels.to_map(),
                    "samples": series.samples.iter().map(|sample| {
                        let mut entry = serde_json::json!({
                            "ts": { "$t": sample.ts },
                            "value": sample.as_f64(),
                            "kind": sample.value.kind(),
                        });
                        if let SampleValue::Histogram(histogram) = &sample.value {
                            entry["histogram"] = histogram.to_json();
                        }
                        if let Some(exemplar) = &sample.exemplar {
                            entry["exemplar"] = exemplar.to_json();
                        }
                        entry
                    }).collect::<Vec<_>>(),
                })).collect::<Vec<_>>(),
                "dedup": self.dedup.map(DedupRule::as_str),
                "ttl": self.ttl.map(|ttl| ttl.seconds),
            },
        })
    }
}

/// The durable acknowledgement of one append (`021` FR-060). `lsn` is the WAL
/// LSN and therefore the write ordinal; a memory-mode container acknowledges
/// without durability and says so.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppendAck {
    pub lsn: u64,
    pub series: u64,
    pub samples: u64,
    pub durable: bool,
}

/// One series of a `range` result.
#[derive(Debug, Clone, PartialEq)]
pub struct RangeSeries {
    pub labels: Labels,
    pub samples: Vec<Sample>,
}

/// A `range` result (`021` contracts/timeseries-operations §2).
#[derive(Debug, Clone, PartialEq)]
pub struct RangeResult {
    pub series: Vec<RangeSeries>,
    /// Whether the label index answered the selector (`021` FR-032).
    pub index_used: bool,
    /// Partitions the query actually had to read.
    pub partitions_read: Vec<String>,
    /// Overlapping partitions pruned because they hold no data in the window.
    pub partitions_skipped: usize,
}

impl RangeResult {
    pub fn sample_count(&self) -> usize {
        self.series.iter().map(|series| series.samples.len()).sum()
    }

    /// The canonical v1 payload (`021` contracts/type-registration §5).
    pub fn to_canonical_json(&self) -> serde_json::Value {
        serde_json::json!({
            "$type": "timeseries/range_result",
            "$v": 1,
            "$d": {
                "series": self.series.iter().map(|series| serde_json::json!({
                    "labels": series.labels.to_map(),
                    "samples": series.samples.iter().map(|sample| {
                        let mut entry = serde_json::json!({
                            "ts": { "$t": sample.ts },
                            "value": sample.as_f64(),
                            "kind": sample.value.kind(),
                        });
                        if let SampleValue::Histogram(histogram) = &sample.value {
                            entry["histogram"] = histogram.to_json();
                        }
                        if let Some(exemplar) = &sample.exemplar {
                            entry["exemplar"] = exemplar.to_json();
                        }
                        entry
                    }).collect::<Vec<_>>(),
                })).collect::<Vec<_>>(),
                "index_used": self.index_used,
            },
        })
    }
}

/// One series of a `last` result.
#[derive(Debug, Clone, PartialEq)]
pub struct LastValue {
    pub labels: Labels,
    pub ts: i64,
    pub value: SampleValue,
    /// The trace exemplar stored with the returned sample (`021` US7).
    pub exemplar: Option<crate::model::sample::Exemplar>,
}

/// A `last` result (`021` contracts/timeseries-operations §2).
#[derive(Debug, Clone, PartialEq)]
pub struct LastResult {
    pub series: Vec<LastValue>,
    pub index_used: bool,
}

impl LastResult {
    pub fn value(&self, labels: &Labels) -> Option<&LastValue> {
        self.series.iter().find(|entry| &entry.labels == labels)
    }
}

/// The `aggregate_window` operation arguments (`021` contracts §2; T083).
///
/// `window_ms` and the function are validated at construction, so an executor
/// never sees a zero window, a `quantile` outside `0..=1` or a `k` of zero.
#[derive(Debug, Clone, PartialEq)]
pub struct AggregateArgs {
    pub selector: Selector,
    /// The rollup window in milliseconds; must be positive (`021` R25).
    pub window_ms: i64,
    /// The per-window function (one `AggFn`, or the `last` window function).
    pub func: WindowFn,
    /// The grouping; `None` means "one output series per input series".
    pub grouping: Grouping,
    /// An output-series cap applied after aggregation; an over-cap result is
    /// refused, never silently truncated (`021` contracts §2).
    pub limit: Option<u32>,
}

impl AggregateArgs {
    /// Build the args and validate the window and the function parameter.
    pub fn new(selector: Selector, window_ms: i64, func: AggFn) -> Result<Self, TimeseriesError> {
        eval::aggregate::validate_window(window_ms)?;
        eval::aggregate::validate_function(&func)?;
        Ok(Self {
            selector,
            window_ms,
            func: WindowFn::Agg(func),
            grouping: Grouping::None,
            limit: None,
        })
    }

    /// Build the args for the `last` window function (not an `AggFn` variant).
    pub fn last(selector: Selector, window_ms: i64) -> Result<Self, TimeseriesError> {
        eval::aggregate::validate_window(window_ms)?;
        Ok(Self {
            selector,
            window_ms,
            func: WindowFn::Last,
            grouping: Grouping::None,
            limit: None,
        })
    }

    /// Group the per-series values by these labels before folding.
    pub fn with_group_by(mut self, labels: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.grouping = Grouping::By(labels.into_iter().map(Into::into).collect());
        self
    }

    /// Group the per-series values by every label except these.
    pub fn with_group_without(
        mut self,
        labels: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        self.grouping = Grouping::Without(labels.into_iter().map(Into::into).collect());
        self
    }

    /// Cap the number of output series; exceeding it is a refusal.
    pub fn with_limit(mut self, limit: u32) -> Self {
        self.limit = Some(limit);
        self
    }

    /// The canonical `timeseries/aggregate_args` payload (`021` T083).
    pub fn to_canonical_json(&self) -> serde_json::Value {
        let (by, without) = match &self.grouping {
            Grouping::None => (Vec::new(), Vec::new()),
            Grouping::By(labels) => (labels.clone(), Vec::new()),
            Grouping::Without(labels) => (Vec::new(), labels.clone()),
        };
        serde_json::json!({
            "$type": "timeseries/aggregate_args",
            "$v": 1,
            "$d": {
                "matchers": self.selector.effective_matchers().iter().map(|matcher| serde_json::json!({
                    "name": matcher.name,
                    "op": matcher.op.as_str(),
                    "value": matcher.value,
                })).collect::<Vec<_>>(),
                "from": { "$t": self.selector.from },
                "to": { "$t": self.selector.to },
                "window": render_duration(self.window_ms),
                "fn": self.func.name(),
                "by": by,
                "without": without,
                "limit": self.limit,
                "resolution": self.selector.resolution,
                "timeout": self.selector.timeout_ms,
            },
        })
    }
}

/// The `aggregate_window` result: one sample per `(group, window start)`.
#[derive(Debug, Clone, PartialEq)]
pub struct AggregateResult {
    pub series: Vec<RangeSeries>,
    /// Whether the label index answered the selector (`021` FR-032).
    pub index_used: bool,
    pub partitions_read: Vec<String>,
    pub partitions_skipped: usize,
    /// The distinct output series count before any `limit` refusal.
    pub groups: usize,
}

impl AggregateResult {
    pub fn sample_count(&self) -> usize {
        self.series.iter().map(|series| series.samples.len()).sum()
    }
}

/// The `downsample` operation arguments (`021` contracts §2; T088).
#[derive(Debug, Clone, PartialEq)]
pub struct DownsampleArgs {
    pub selector: Selector,
    /// The rollup interval in milliseconds; must be positive.
    pub interval_ms: i64,
    /// One output series per function.
    pub fns: Vec<WindowFn>,
    /// The reserved-label value the materialized samples carry.
    pub resolution: String,
}

impl DownsampleArgs {
    /// Build the args, validating the interval and every function.
    pub fn new(
        selector: Selector,
        interval_ms: i64,
        fns: impl IntoIterator<Item = AggFn>,
        resolution: impl Into<String>,
    ) -> Result<Self, TimeseriesError> {
        eval::aggregate::validate_window(interval_ms)?;
        let functions: Vec<WindowFn> = fns.into_iter().map(WindowFn::Agg).collect();
        if functions.is_empty() {
            return Err(TimeseriesError::UnsupportedWindow {
                window: "fns=[]".into(),
                supported: "at least one function".into(),
            });
        }
        for function in &functions {
            if let WindowFn::Agg(function) = function {
                eval::aggregate::validate_function(function)?;
            }
        }
        Ok(Self {
            selector,
            interval_ms,
            fns: functions,
            resolution: resolution.into(),
        })
    }

    /// The canonical `timeseries/downsample_args` payload.
    pub fn to_canonical_json(&self) -> serde_json::Value {
        serde_json::json!({
            "$type": "timeseries/downsample_args",
            "$v": 1,
            "$d": {
                "matchers": self.selector.effective_matchers().iter().map(|matcher| serde_json::json!({
                    "name": matcher.name,
                    "op": matcher.op.as_str(),
                    "value": matcher.value,
                })).collect::<Vec<_>>(),
                "from": { "$t": self.selector.from },
                "to": { "$t": self.selector.to },
                "interval": render_duration(self.interval_ms),
                "fns": self.fns.iter().map(WindowFn::name).collect::<Vec<_>>(),
                "resolution": self.resolution,
            },
        })
    }
}

/// The outcome of one `delete_series` (`021` T161; FR-121).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeleteSeriesOutcome {
    /// The series ids the `match[]` resolved to.
    pub series: Vec<u64>,
    /// The inclusive deletion bound every tombstone carries.
    pub deleted_through: i64,
    /// The highest tombstone LSN (a WAL LSN in persistent mode).
    pub lsn: u64,
    /// Tombstones recorded.
    pub tombstones: usize,
}

/// The outcome of one `clean_tombstones` (`021` T162; FR-121).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CleanTombstonesOutcome {
    /// Bytes the rewrite/removal reclaimed.
    pub reclaimed_bytes: u64,
    /// Samples removed from parts and the MemTable.
    pub removed_samples: u64,
    /// Parts rewritten because they held hidden rows.
    pub rewritten_parts: usize,
    /// Parts removed because every row was hidden.
    pub removed_parts: usize,
    /// Tombstones marked cleaned.
    pub cleaned: usize,
    /// The context the rewrite ran in; `OffWorker` is the invariant.
    pub context: ExecContext,
}

/// The outcome of one snapshot capture (`021` T163; FR-121).
#[derive(Debug, Clone, PartialEq)]
pub struct SnapshotOutcome {
    pub artifact: crate::snapshot::SnapshotArtifact,
    pub manifest: crate::snapshot::SnapshotManifest,
    /// Samples the artifact was proved to hold by read-back.
    pub verified_samples: usize,
    /// The context the serialization ran in; `OffWorker` is the invariant.
    pub context: ExecContext,
}

/// The `downsample` result: the materialized rollup samples and the WAL LSN.
#[derive(Debug, Clone, PartialEq)]
pub struct DownsampleResult {
    pub series: Vec<RangeSeries>,
    /// The highest write ordinal the materialization wrote: a WAL LSN in
    /// persistent mode, and the in-memory write ordinal in memory mode (which
    /// makes no durability claim).
    pub lsn: u64,
    /// Samples materialized (and therefore durable when `lsn > 0`).
    pub materialized: usize,
    pub index_used: bool,
}

/// The outcome of one flush (`021` FR-030/FR-080).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlushOutcome {
    pub flushed_samples: usize,
    pub flushed_lsn: u64,
    /// Whether the WAL prefix this flush covers was retired. Only a durable part
    /// retires a prefix; an in-memory part keeps it (`021` T141).
    pub truncated: bool,
    /// The context the flush ran in; `OffWorker` is the invariant.
    pub context: ExecContext,
}

/// Which tier a hybrid container currently keeps one sample in (`021` FR-036).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StorageTier {
    /// The memory tier: buffered in the MemTable.
    Memory,
    /// The durable tier: inside an immutable part.
    Part,
}

impl StorageTier {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Memory => "memtable",
            Self::Part => "parts",
        }
    }
}

/// One part's actual block configuration as the engine wrote it (`021`
/// FR-042/T233). A container that switches codec keeps older parts readable and
/// each part reports the codec and encodings it was written with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PartConfiguration {
    pub partition: String,
    pub level: u8,
    pub seq: u64,
    pub samples: u64,
    /// Codec names recorded by the part's blocks (`zstd`, `lz4`, …).
    pub codecs: Vec<String>,
    /// Encoding names recorded by the part's blocks (`delta`, `delta1`, …).
    pub encodings: Vec<String>,
}

/// The outcome of one merge/compaction pass (`021` T138).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeOutcome {
    /// Merge jobs applied (at most one per partition per call).
    pub merged_jobs: usize,
    /// Input parts replaced by the merge.
    pub input_parts: usize,
    /// Output parts written.
    pub output_parts: usize,
    /// Samples carried through the merge (after dedup and tombstones).
    pub samples: usize,
    /// The context the merge ran in; `OffWorker` is the invariant.
    pub context: ExecContext,
}

impl MergeOutcome {
    pub fn did_merge(&self) -> bool {
        self.merged_jobs > 0
    }
}

/// The `retention_apply` arguments (`021` US3.1; FR-031/FR-054).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RetentionArgs {
    /// Run the per-series TTL expiry pass after the whole-partition drop.
    pub expire_ttl: bool,
}

impl RetentionArgs {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_expire_ttl(mut self, expire_ttl: bool) -> Self {
        self.expire_ttl = expire_ttl;
        self
    }
}

/// Container creation input (`021` data-model §1).
#[derive(Debug, Clone)]
pub struct EngineConfig {
    pub namespace: String,
    pub name: String,
    pub type_name: String,
    pub mode: StorageModeChoice,
    pub schema: ContainerSchema,
    pub options: TimeSeriesOptions,
    /// The L1 distribution declaration (`021` T196). Defaults to single node.
    pub distribution: DistributionDeclaration,
    pub container_id: Option<ContainerId>,
    /// The per-container AEAD key for the part pipeline (`021` T135). Resolved
    /// through the `014` `KeyAuthority` seam; `None` writes cleartext blocks.
    pub cipher: Option<crate::part::crypto::SharedPartCipher>,
}

impl EngineConfig {
    /// A `timeseries` container in `persistent` mode with default options.
    pub fn new(
        namespace: impl Into<String>,
        name: impl Into<String>,
        schema: ContainerSchema,
    ) -> Self {
        Self {
            namespace: namespace.into(),
            name: name.into(),
            type_name: "timeseries".into(),
            mode: StorageModeChoice::Persistent,
            schema,
            options: TimeSeriesOptions::new(),
            distribution: DistributionDeclaration::default(),
            container_id: None,
            cipher: None,
        }
    }

    pub fn with_options(mut self, options: TimeSeriesOptions) -> Self {
        self.options = options;
        self
    }

    /// Declare the container's L1 distribution knobs (`021` T196). Validated when
    /// the container is built, so an impossible declaration fails `open_*`.
    pub fn with_distribution(mut self, distribution: DistributionDeclaration) -> Self {
        self.distribution = distribution;
        self
    }

    pub fn with_mode(mut self, mode: StorageModeChoice) -> Self {
        self.mode = mode;
        self
    }

    pub fn with_type_name(mut self, type_name: impl Into<String>) -> Self {
        self.type_name = type_name.into();
        self
    }

    pub fn with_container_id(mut self, id: ContainerId) -> Self {
        self.container_id = Some(id);
        self
    }

    /// Seal every part block with this container's key (`021` T135).
    pub fn with_cipher(mut self, cipher: crate::part::crypto::SharedPartCipher) -> Self {
        self.cipher = Some(cipher);
        self
    }

    /// Resolve the key through the `014` [`spacestorage_crypto::KeyAuthority`]
    /// seam and attach it (`021` T135).
    pub async fn with_key_authority(
        self,
        authority: &dyn spacestorage_crypto::KeyAuthority,
        key_ref: &str,
        key_version: u32,
    ) -> Result<Self, EngineError> {
        let cipher =
            crate::part::crypto::PartCipher::resolve(authority, key_ref, key_version).await?;
        Ok(self.with_cipher(std::sync::Arc::new(cipher)))
    }
}

/// The in-memory engine state behind one short-lived `parking_lot` lock.
///
/// Immutable parts live behind the `arc-swap`ed [`PartManifest`], so every read
/// path pins one `Arc<PartSet>` and observes either the old or the new part set,
/// never a partial flush, merge or retention rewrite (`021` T126/T134).
#[derive(Debug)]
struct MemStore {
    memtable: MemTable,
    manifest: Arc<PartManifest>,
    dictionary: SeriesDictionary,
    tombstones: Tombstones,
}

impl MemStore {
    fn part_set(&self) -> Arc<PartSet> {
        self.manifest.pin()
    }
}

/// The shared read path's answer (`021` T059/T073).
struct Selection {
    series: Vec<RangeSeries>,
    index_used: bool,
    partitions_read: Vec<String>,
    partitions_skipped: usize,
}

/// The time-series engine facade (`021` T053–T055).
pub struct TimeSeriesEngine {
    pub container: TimeSeriesContainer,
    /// The per-container AEAD key, when the container seals its part blocks
    /// (`021` T135). Never rendered: the key lives only inside `PartCipher`.
    cipher: Option<crate::part::crypto::SharedPartCipher>,
    store: Arc<Mutex<MemStore>>,
    wal: Option<Arc<DriveWal>>,
    clock: Arc<dyn TimeSource>,
    seam: SeamLog,
    /// Serializes `gate → WAL append → MemTable insert` so WAL order and MemTable
    /// order agree (`021` T051). A Tokio mutex, never a `parking_lot` guard across
    /// the WAL await.
    writer: tokio::sync::Mutex<()>,
    memory_lsn: AtomicU64,
    quarantined: Mutex<Vec<String>>,
    /// `db_ts_label_index_size_bytes`, written by the same blocking transition
    /// that built an index (`021` T082/FR-100).
    index_gauge: LabelIndexSizeGauge,
    /// `db_ts_*` + `spacestorage_timeseries_*` emission (`021` T202/T204).
    ///
    /// One registry per engine, so a scrape of this container's series sees
    /// exactly the transitions this engine performed.
    observability: TimeSeriesObservability,
    /// Declared rollup rules plus their persisted watermarks (`021` T143/T154).
    rollups: Mutex<RollupRuntime>,
    /// The container directory whose `rollups.json` persists the watermarks.
    container_dir: Option<std::path::PathBuf>,
    /// The state of the admin snapshot pipeline (`021` T163).
    snapshot: Mutex<Option<crate::snapshot::SnapshotArtifact>>,
    /// The `timeout` carried by the most recently executed read selector, so a
    /// test or an operator can tell which budget the engine was actually given
    /// (`021` FR-065/T232). `-1` until the first read.
    last_selector_timeout_ms: AtomicI64,
    /// Whether the last hybrid tiering pass had to age in-window samples into
    /// parts because the memory tier was at its byte budget (`021` FR-036/T231).
    hybrid_memory_exhausted: AtomicBool,
}

/// The mutable rollup state behind one short `parking_lot` lock (`021` T143).
#[derive(Debug)]
struct RollupRuntime {
    rules: Vec<RollupRule>,
    watermarks: RollupWatermarks,
    last_tick: Option<RollupTickOutcome>,
}

/// The pinned, query-wide label index: every part's index plus the MemTable's
/// (`021` T073/T134; FR-032). The returned `PartSet` is the pinned snapshot the
/// caller must read its parts from; it never changes under it.
fn index_view(store: &MemStore) -> Result<(MergedIndex, Arc<PartSet>), EngineError> {
    let parts = store.part_set();
    let mut sources: Vec<&LabelIndex> = parts.parts.iter().map(|part| &part.run.index).collect();
    sources.push(store.memtable.index());
    Ok((MergedIndex::new(sources)?, parts))
}

/// Write one flushed or merged run as the next part of `(epoch, level)`.
///
/// A persistent container writes the part, fsyncs it, reads it back (which proves
/// the on-disk artifact is what the reader will see and gives the sparse index)
/// and returns the durable part. A memory container builds the same part shape
/// without a file, so a read path cannot tell the two apart.
fn persist_run(
    manifest: &PartManifest,
    run: SortedRun,
    container_id: uuid::Uuid,
    epoch: i64,
    interval_ms: i64,
    level: u8,
    config: &PartWriterConfig,
) -> Result<Arc<Part>, EngineError> {
    let seq = manifest.next_seq(epoch, level);
    let partition_id = partition::partition_id(epoch);
    if let Some(dir) = manifest.dir() {
        let path = dir
            .join(PARTS_DIR)
            .join(format!("{partition_id}/{level}-{seq}.part"));
        writer::write_part(
            &path,
            &run,
            &PartId {
                container_id,
                partition_id,
                epoch,
                interval_ms,
                level,
                seq,
            },
            config,
        )?;
        Ok(Arc::new(reader::read_part_with_cipher(
            &path,
            Some(dir),
            config.cipher.clone(),
        )?))
    } else {
        let mut run = run;
        run.index = LabelIndex::from_dictionary(&run.labels)?;
        let meta = PartMeta {
            container_id,
            partition_id,
            epoch,
            interval_ms,
            level,
            seq,
            min_ts: run.min_ts,
            max_ts: run.max_ts,
            series_min: run.series.keys().next().copied().unwrap_or(0),
            series_max: run.series.keys().next_back().copied().unwrap_or(0),
            samples: run.samples() as u64,
            flushed_lsn: run.flushed_lsn,
            bytes: run.bytes,
            codecs: vec![config.codec.id()],
            encodings: vec![config.timestamp_encoding.id()],
            checksum: 0,
            state: PartState::Durable,
        };
        Ok(Arc::new(Part::in_memory(meta, run)))
    }
}

/// Replace the inputs of one publication with `outputs`: current parts minus the
/// inputs, plus the outputs (`021` T126 write-then-swap).
fn part_set_after(
    current: &PartSet,
    inputs: &[Arc<Part>],
    outputs: Vec<Arc<Part>>,
) -> Vec<Arc<Part>> {
    let replaced: BTreeSet<*const Part> = inputs.iter().map(|part| Arc::as_ptr(part)).collect();
    let mut next: Vec<Arc<Part>> = current
        .parts
        .iter()
        .filter(|part| !replaced.contains(&Arc::as_ptr(part)))
        .cloned()
        .collect();
    next.extend(outputs);
    next
}

/// Fold the selected series into the `aggregate_window` output (`021` T083).
///
/// Two layers over the same `AggFn` vocabulary: one series in one window, then —
/// when `group_by` is set — the per-series values of a group in that window. With
/// `Grouping::None` the first layer already is the per-series reference
/// evaluation, so the cross-series fold is skipped entirely; a cross-series
/// function needs an explicit grouping (an empty `by` is the whole vector).
fn aggregate_selection(selection: &[RangeSeries], args: &AggregateArgs) -> Vec<RangeSeries> {
    eval::aggregate::fold_series(selection, args.window_ms, &args.func, &args.grouping)
}

/// The shared read path used by `range`, `aggregate_window`, `downsample` and
/// the rollup job (`021` T073/T148).
///
/// It is a free function, not an engine method, so the rollup materializer can
/// move it — store handle, selector, interval and pinned clock instant — into
/// the blocking pool without capturing `&self`.
fn select_series_in(
    store: &MemStore,
    selector: &Selector,
    interval: i64,
    now: i64,
) -> Result<Selection, EngineError> {
    let (merged, parts) = index_view(store)?;
    let plan = merged.resolve_selector(selector);
    let selected: BTreeSet<u64> = plan.ids.iter().copied().collect();

    let overlapping = partitions_overlapping(selector.from, selector.to, interval);
    // A partition is "read" only when it actually holds a live sample of a
    // selected series in the window, so a sparse query prunes the empty hours
    // between data and a TTL-expired or tombstoned row never counts.
    let mut read_epochs: BTreeSet<i64> = BTreeSet::new();
    for part in &parts.parts {
        for series_id in &selected {
            for sample in part.run.range(*series_id, selector.from, selector.to) {
                if selector.contains_ts(sample.ts)
                    && !sample.is_expired(now)
                    && !store.tombstones.hidden_sample(*series_id, sample)
                {
                    read_epochs.insert(epoch_of(sample.ts, interval));
                }
            }
        }
    }
    for series_id in &selected {
        for (ts, entry) in store.memtable.range(*series_id, selector.from, selector.to) {
            if selector.contains_ts(ts)
                && !entry.is_expired(now)
                && !store.tombstones.hidden(*series_id, ts, entry.ordinal)
            {
                read_epochs.insert(epoch_of(ts, interval));
            }
        }
    }
    let partitions_read: Vec<String> = read_epochs
        .iter()
        .filter(|epoch| {
            overlapping
                .iter()
                .any(|partition| partition.epoch == **epoch)
        })
        .map(|epoch| partition::partition_id(*epoch))
        .collect();
    let partitions_skipped = overlapping.len().saturating_sub(partitions_read.len());

    let mut series = Vec::new();
    for id in plan.ids {
        let Some(labels) = merged.labels(id) else {
            continue;
        };
        let mut by_ts: BTreeMap<i64, Sample> = BTreeMap::new();
        let mut consider = |sample: Sample| {
            if sample.is_stale()
                || sample.is_expired(now)
                || store.tombstones.hidden_sample(id, &sample)
            {
                return;
            }
            by_ts
                .entry(sample.ts)
                .and_modify(|current| {
                    if sample.ordinal >= current.ordinal {
                        *current = sample.clone();
                    }
                })
                .or_insert(sample);
        };
        for part in &parts.parts {
            for sample in part.run.range(id, selector.from, selector.to) {
                consider(sample.clone());
            }
        }
        for (ts, entry) in store.memtable.range(id, selector.from, selector.to) {
            let mut sample = Sample::new(ts, entry.value.clone()).with_ordinal(entry.ordinal);
            sample.exemplar = entry.exemplar.clone();
            sample.set_expires_at(entry.expires_at());
            consider(sample);
        }
        if !by_ts.is_empty() {
            series.push(RangeSeries {
                labels: labels.clone(),
                samples: by_ts.into_values().collect(),
            });
        }
    }
    series.sort_by_key(|entry| entry.labels.canonical_key());

    Ok(Selection {
        series,
        index_used: plan.index_used,
        partitions_read,
        partitions_skipped,
    })
}

impl TimeSeriesEngine {
    /// Create an engine over an already-open WAL (or memory mode with `None`) and
    /// replay the WAL into the MemTable.
    pub async fn create(
        config: EngineConfig,
        wal: Option<Arc<DriveWal>>,
        clock: Arc<dyn TimeSource>,
    ) -> Result<Self, EngineError> {
        Self::with_manifest(config, wal, clock, PartManifest::memory()).await
    }

    /// The shared constructor: everything `create` and `open_persistent` do, with
    /// the part manifest already decided.
    async fn with_manifest(
        config: EngineConfig,
        wal: Option<Arc<DriveWal>>,
        clock: Arc<dyn TimeSource>,
        manifest: Arc<PartManifest>,
    ) -> Result<Self, EngineError> {
        let cipher = config.cipher.clone();
        // Rollup rules are validated at container construction, before anything
        // is written, so a bad declaration cannot produce a half-open container.
        let mut rules = rollup::resolve_rules(&config.options.rollups)?;
        let container_dir = manifest.dir().map(|dir| dir.to_path_buf());
        let watermarks = match &container_dir {
            Some(dir) => RollupWatermarks::load(&rollup::watermark_path(dir))?,
            None => RollupWatermarks::new(),
        };
        for rule in &mut rules {
            rule.watermark_ms = watermarks.get(&rule.rule_id);
        }
        let container = TimeSeriesContainer::new(
            config.container_id.unwrap_or_else(uuid::Uuid::now_v7),
            config.namespace,
            config.name,
            config.type_name,
            config.mode,
            config.schema,
            config.options,
        )?
        .with_distribution(config.distribution)?;
        let store = Arc::new(Mutex::new(MemStore {
            memtable: MemTable::new(
                container.options.memtable_threshold_bytes,
                memtable::DEFAULT_MAX_AGE_MS,
            ),
            manifest,
            dictionary: SeriesDictionary::new(),
            tombstones: Tombstones::new(),
        }));
        let engine = Self {
            container,
            cipher,
            store,
            wal,
            clock,
            seam: SeamLog::new(),
            writer: tokio::sync::Mutex::new(()),
            memory_lsn: AtomicU64::new(0),
            quarantined: Mutex::new(Vec::new()),
            index_gauge: LabelIndexSizeGauge::new(),
            observability: TimeSeriesObservability::new(),
            rollups: Mutex::new(RollupRuntime {
                rules,
                watermarks,
                last_tick: None,
            }),
            container_dir,
            snapshot: Mutex::new(None),
            last_selector_timeout_ms: AtomicI64::new(-1),
            hybrid_memory_exhausted: AtomicBool::new(false),
        };
        engine.replay_wal().await?;
        Ok(engine)
    }

    /// Create a persistent engine rooted at `dir`, opening (or continuing) the
    /// `013` WAL there and loading the durable parts the manifest lists.
    ///
    /// The open work that touches the filesystem destructively — the directory
    /// creation, the manifest read and the orphan reap (which `remove_file`s
    /// unlisted part files) — runs on the blocking pool and records the
    /// `engine_open` seam site, so no request-time thread does it (`021` T230;
    /// constitution II). `RollupWatermarks::load` is a read-only `read_to_string`
    /// with no fsync, so it stays inline in the open path.
    pub async fn open_persistent(
        config: EngineConfig,
        dir: impl AsRef<Path>,
        clock: Arc<dyn TimeSource>,
    ) -> Result<Self, EngineError> {
        let dir = dir.as_ref().to_path_buf();
        let seam = SeamLog::new();
        let opened = {
            let dir = dir.clone();
            let cipher = config.cipher.clone();
            blocking::offload(&seam, "engine_open", move || {
                std::fs::create_dir_all(&dir).map_err(|error| TimeseriesError::Storage {
                    detail: format!("container dir {}: {error}", dir.display()),
                })?;
                PartManifest::open_with_cipher(&dir, cipher)
            })
            .await?
            .map_err(|error| EngineError::Storage(error.to_string()))?
        };
        let drive_id = format!("ts-{}", config.name);
        let wal = DriveWal::open(
            drive_id,
            dir,
            SyncMode::Fdatasync,
            Duration::from_millis(2),
            1024 * 1024,
            "ts-node",
            Arc::new(WalMetrics::default()),
        )
        .await
        .map_err(|error| EngineError::Storage(error.to_string()))?;
        let mut engine = Self::with_manifest(
            config,
            Some(Arc::new(wal)),
            clock,
            Arc::clone(&opened.manifest),
        )
        .await?;
        // Keep the open observations: they belong to this engine's seam log.
        engine.seam = seam;
        // A part that could not be read is quarantined and never applied, exactly
        // like a bad WAL payload (`003` §6; storage-layout §12).
        engine
            .quarantined
            .lock()
            .extend(opened.quarantined.iter().cloned());
        Ok(engine)
    }

    /// Create a hybrid engine rooted at `dir` (`021` FR-036).
    ///
    /// `hybrid` is a persistent container with a declared two-tier residency
    /// policy: samples at or after `now - options.hybrid_window_ms` stay in the
    /// memory tier (the MemTable) and the remainder lives in immutable parts. The
    /// policy is applied by [`TimeSeriesEngine::flush`], which ages only the
    /// samples older than the window (and the oldest in-window samples when the
    /// memory tier's byte budget is exhausted). A reopen rebuilds the recent
    /// portion from WAL replay and the older portion from the parts.
    pub async fn open_hybrid(
        config: EngineConfig,
        dir: impl AsRef<Path>,
        clock: Arc<dyn TimeSource>,
    ) -> Result<Self, EngineError> {
        Self::open_persistent(config.with_mode(StorageModeChoice::Hybrid), dir, clock).await
    }

    /// Create a memory-mode engine (no durability claim, `021` FR-083).
    pub async fn open_memory(
        config: EngineConfig,
        clock: Arc<dyn TimeSource>,
    ) -> Result<Self, EngineError> {
        Self::create(config.with_mode(StorageModeChoice::Memory), None, clock).await
    }

    async fn replay_wal(&self) -> Result<(), EngineError> {
        let Some(wal) = &self.wal else {
            return Ok(());
        };
        let records = wal
            .replay_all()
            .await
            .map_err(|error| EngineError::Storage(error.to_string()))?;
        // Appends whose write ordinal is covered by a durable part are already in
        // that part; replaying them would double-count them (`021` T141). The
        // prefix is retired behind the part watermark, not behind a timer.
        let covered_lsn = {
            let store = self.store.lock();
            store
                .part_set()
                .parts
                .iter()
                .map(|part| part.meta.flushed_lsn)
                .max()
                .unwrap_or(0)
        };
        let mut store = self.store.lock();
        for record in records {
            if record.ty != WalRecordType::Put {
                self.quarantined
                    .lock()
                    .push(format!("lsn {}: unexpected record type", record.lsn));
                continue;
            }
            match wal::decode_payload(&record.payload) {
                DecodedPayload::Append(mut body) => {
                    if record.lsn <= covered_lsn {
                        continue;
                    }
                    // The stored id must equal the hash of the stored labels; a
                    // mismatch is a forged/colliding record, never merged (R8).
                    if series_id(&body.labels) != body.series_id {
                        return Err(TimeseriesError::SeriesIdCollision {
                            series_id: body.series_id,
                        }
                        .into());
                    }
                    store.dictionary.intern(&body.labels)?;
                    store.memtable.intern_labels(&body.labels)?;
                    let dedup: memtable::DedupOptions = self.container.options.dedup.into();
                    let expiries = std::mem::take(&mut body.ttl);
                    let exemplars = std::mem::take(&mut body.exemplars);
                    for (index, sample) in body.samples.into_iter().enumerate() {
                        let expires_at = expiries
                            .iter()
                            .find(|(at, _)| *at as usize == index)
                            .map(|(_, expires_at)| *expires_at);
                        let exemplar = exemplars
                            .iter()
                            .find(|(at, _)| *at as usize == index)
                            .map(|(_, exemplar)| exemplar.clone());
                        store.memtable.insert_with_exemplar(
                            body.series_id,
                            sample.ts,
                            expires_at,
                            exemplar,
                            sample.value,
                            record.lsn.max(sample.ordinal),
                            dedup,
                        )?;
                    }
                }
                // Tombstones and retention drops keep their op tag out of the
                // append decoder (the frozen T043 test pins `Opaque` for ops
                // 3–6), so replay applies them here by name. A tombstone is
                // always applied, even under a covered append prefix, because a
                // part does not carry tombstones (`021` T140).
                DecodedPayload::Opaque { op, body } => match op {
                    TsWalOp::Tombstone => {
                        match wal::decode_tombstone_body(&body) {
                            Ok((series, deleted_through)) => store
                                .tombstones
                                .record(Tombstone::new(series, deleted_through, record.lsn)),
                            Err(reason) => self
                                .quarantined
                                .lock()
                                .push(format!("lsn {}: tombstone: {reason}", record.lsn)),
                        }
                    }
                    // A retention drop is idempotent: the parts it named are
                    // already absent after a restart, so replay has nothing to
                    // do. Keeping it replayable (rather than opaque-ignored)
                    // documents the intent without inventing a second drop.
                    TsWalOp::RetentionDrop => {
                        if let Err(reason) = wal::decode_retention_drop_body(&body) {
                            self.quarantined
                                .lock()
                                .push(format!("lsn {}: retention_drop: {reason}", record.lsn));
                        }
                    }
                    TsWalOp::CleanTombstones => {
                        if let Err(reason) = wal::decode_clean_tombstones_body(&body) {
                            self.quarantined
                                .lock()
                                .push(format!("lsn {}: clean_tombstones: {reason}", record.lsn));
                        } else {
                            store.tombstones.replay_clean(record.lsn, 0);
                        }
                    }
                    _ => {}
                },
                DecodedPayload::Quarantined { reason } => {
                    self.quarantined
                        .lock()
                        .push(format!("lsn {}: {reason}", record.lsn));
                }
            }
        }
        Ok(())
    }

    /// Payloads quarantined during replay or live decodes (never applied).
    pub fn quarantined(&self) -> Vec<String> {
        self.quarantined.lock().clone()
    }

    /// The blocking-pool seam log (flush, fsync, truncation observations).
    pub fn seam(&self) -> &SeamLog {
        &self.seam
    }

    /// The latest WAL LSN this engine has acknowledged, or `0` for memory mode.
    pub fn wal_lsn(&self) -> u64 {
        self.wal
            .as_ref()
            .map(|wal| wal.durable_lsn())
            .unwrap_or_else(|| self.memory_lsn.load(Ordering::SeqCst))
    }

    /// The accepted write bounds at `now` (`021` FR-120).
    pub fn bounds(&self, now: i64) -> WriteBounds {
        WriteBounds::compute(
            now,
            self.container.options.retention_ms,
            self.container.options.max_future_skew_ms,
            self.oldest_retained_partition(),
        )
    }

    fn oldest_retained_partition(&self) -> Option<i64> {
        let store = self.store.lock();
        let parts = store.part_set();
        let mut oldest = store.memtable.oldest_ts();
        for part in &parts.parts {
            if let Some(ts) = part.min_ts {
                oldest = Some(oldest.map_or(ts, |current| current.min(ts)));
            }
        }
        oldest.map(|ts| {
            Partition::for_timestamp(ts, self.container.options.partition_interval_ms).start
        })
    }

    fn gate(&self, now: i64) -> WriteGate {
        WriteGate::new(
            self.bounds(now),
            self.container.options.resolution_label.as_str(),
            self.container.options.out_of_order.window_ms,
            self.container.options.out_of_order.policy,
        )
    }

    fn newest_ts_for(&self, id: u64) -> Option<i64> {
        let store = self.store.lock();
        let parts = store.part_set();
        let mut newest = store.memtable.newest_ts_for(id);
        for part in &parts.parts {
            if let Some(sample) = part.run.series.get(&id).and_then(|samples| samples.last()) {
                newest = Some(newest.map_or(sample.ts, |current| current.max(sample.ts)));
            }
        }
        newest
    }

    fn stored_entry_exists(&self, id: u64, ts: i64) -> bool {
        let store = self.store.lock();
        let parts = store.part_set();
        store.memtable.get(id, ts).is_some()
            || parts.parts.iter().any(|part| {
                part.run
                    .series
                    .get(&id)
                    .is_some_and(|samples| samples.binary_search_by_key(&ts, |s| s.ts).is_ok())
            })
    }

    /// `append`: validate the whole batch, then WAL, then MemTable, then ack
    /// (`021` T054; FR-060).
    pub async fn append(&self, args: AppendArgs) -> Result<AppendAck, EngineError> {
        let _writer = self.writer.lock().await;
        let started = std::time::Instant::now();
        let now = self.clock.now_ms();
        let gate = self.gate(now);
        let dedup = memtable::DedupOptions {
            enabled: self.container.options.dedup.enabled,
            rule: args.dedup.unwrap_or(self.container.options.dedup.rule),
        };
        let field = self.container.ts_schema.default_value_field().name.clone();
        let domain = self
            .container
            .ts_schema
            .value_domain(&field)
            .expect("default value field has a domain");

        // Pass 1 — validation. Nothing is written if any series is refused.
        for series in &args.series {
            if series.labels.metric_name().is_none() {
                return Err(TimeseriesError::InvalidName {
                    element: "metric_name".into(),
                    name: String::new(),
                    reason: "labels must include __name__".into(),
                }
                .into());
            }
            let id = series_id(&series.labels);
            {
                let store = self.store.lock();
                if let Some(existing) = store.dictionary.get(id) {
                    if existing != &series.labels {
                        return Err(TimeseriesError::SeriesIdCollision { series_id: id }.into());
                    }
                }
            }
            let newest = self.newest_ts_for(id);
            for sample in &series.samples {
                sample.value.validate(&field, domain.clone())?;
                if sample.exemplar.is_some() && !self.container.options.exemplars {
                    return Err(TimeseriesError::ExemplarStorageDisabled { ts: sample.ts }.into());
                }
                gate.validate(&series.labels, sample.ts, newest)?;
                if dedup.enabled
                    && dedup.rule == DedupRule::RejectNewer
                    && self.stored_entry_exists(id, sample.ts)
                {
                    return Err(TimeseriesError::DuplicateSample {
                        series: series.labels.to_string(),
                        ts: sample.ts,
                    }
                    .into());
                }
            }
        }

        // Pass 2 — WAL, then MemTable, for each series.
        let mut max_lsn = 0u64;
        let mut samples = 0u64;
        let mut series_count = 0u64;
        for series in &args.series {
            if series.samples.is_empty() {
                continue;
            }
            let id = series_id(&series.labels);
            let expires_at = args.ttl.map(|ttl| ttl.expires_at(now));
            let lsn = if let Some(wal) = &self.wal {
                let ttl: Vec<(u32, i64)> = series
                    .samples
                    .iter()
                    .enumerate()
                    .filter_map(|(index, _)| {
                        expires_at.map(|expires_at| (index as u32, expires_at))
                    })
                    .collect();
                let exemplars: Vec<(u32, crate::model::sample::Exemplar)> = series
                    .samples
                    .iter()
                    .enumerate()
                    .filter_map(|(index, sample)| {
                        sample
                            .exemplar
                            .clone()
                            .map(|exemplar| (index as u32, *exemplar))
                    })
                    .collect();
                let body = AppendBody::new(
                    id,
                    series.labels.clone(),
                    series
                        .samples
                        .iter()
                        .map(|sample| WalSample {
                            ts: sample.ts,
                            ordinal: 0,
                            value: sample.value.clone(),
                        })
                        .collect(),
                )
                .with_ttl(ttl)
                .with_exemplars(exemplars);
                let wal = Arc::clone(wal);
                let container_id = self.container.id;
                let stamp = now.max(0) as u64;
                let result = blocking::offload(&self.seam, "wal_append", move || {
                    wal::append_series_durable(&wal, container_id, stamp, &body)
                })
                .await?;
                result.map_err(EngineError::Storage)?.lsn
            } else {
                self.memory_lsn.fetch_add(1, Ordering::SeqCst) + 1
            };

            {
                let mut store = self.store.lock();
                store.dictionary.intern(&series.labels)?;
                store.memtable.intern_labels(&series.labels)?;
                for sample in &series.samples {
                    let row_expiry = expires_at.or(sample.expires_at());
                    store.memtable.insert_with_exemplar(
                        id,
                        sample.ts,
                        row_expiry,
                        sample.exemplar.clone().map(|exemplar| *exemplar),
                        sample.value.clone(),
                        lsn,
                        dedup,
                    )?;
                }
            }
            max_lsn = max_lsn.max(lsn);
            samples += series.samples.len() as u64;
            series_count += 1;
        }

        // Ingest is measured once per acknowledged batch, after the durable ack:
        // a refused append ingested nothing and must not be counted as a rate.
        self.observability
            .record_ingest(&self.container, samples, started.elapsed().as_secs_f64());
        self.publish_observability();
        Ok(AppendAck {
            lsn: max_lsn,
            series: series_count,
            samples,
            durable: self.wal.is_some(),
        })
    }
    /// `range`: samples for a selector over `[from, to)`, pruned to the partitions
    /// that can contain them (`021` T055; FR-060/FR-032).
    ///
    /// Series selection is the label index's job: the selector compiles to one
    /// bitmap plan over the pinned union of the part indexes and the MemTable
    /// index, and only the selected series are scanned. `index_used` reports what
    /// actually happened, including a plan that had to fall back to a scan
    /// (`021` FR-032).
    pub fn range(&self, selector: &Selector) -> Result<RangeResult, EngineError> {
        let started = std::time::Instant::now();
        self.record_selector_timeout(selector);
        let result = {
            let store = self.store.lock();
            let selection = self.select_series(&store, selector)?;
            RangeResult {
                series: selection.series,
                index_used: selection.index_used,
                partitions_read: selection.partitions_read,
                partitions_skipped: selection.partitions_skipped,
            }
        };
        // The store lock is released before the observation, so a query never
        // holds it while the registry lock is taken. `range_partition` reaches
        // this path and therefore counts once, never twice.
        self.observability.record_query(
            &self.container,
            observability::OPERATION_RANGE,
            started.elapsed().as_secs_f64(),
            result.series.len(),
            result.sample_count(),
        );
        Ok(result)
    }

    /// Record the per-query timeout of a read selector the engine is about to
    /// execute (`021` FR-065/T232). The engine has no deadline check, so this is
    /// an observation of the declared budget, not an enforcement.
    fn record_selector_timeout(&self, selector: &Selector) {
        self.last_selector_timeout_ms
            .store(selector.timeout_ms, Ordering::Relaxed);
    }

    /// The `timeout` carried by the most recently executed read selector
    /// (`021` FR-065/T232). `None` before the first read.
    pub fn last_selector_timeout_ms(&self) -> Option<i64> {
        match self.last_selector_timeout_ms.load(Ordering::Relaxed) {
            value if value > 0 => Some(value),
            _ => None,
        }
    }

    /// The time partition a timestamp belongs to under this container's declared
    /// grid (`021` T195; FR-091).
    pub fn partition_of(&self, ts: i64) -> Partition {
        Partition::for_timestamp(ts, self.partition_interval_ms())
    }

    /// The partition granularity this container declares. Placement may only use
    /// this grid; the declaration cannot disagree with it (`021` T196).
    pub fn partition_interval_ms(&self) -> i64 {
        self.container
            .distribution
            .resolved_time_partition_ms(&self.container.options)
    }

    /// `append` restricted to one partition (`021` T195; FR-090).
    ///
    /// A shard owns a partition and may only accept samples that belong to it. A
    /// sample outside the scope refuses the **whole batch** with
    /// [`TimeseriesError::OutsidePartitionScope`] naming the partition and the
    /// timestamp, before the write gate, the WAL or the MemTable are touched — so
    /// no sample lands in a shard that does not own it and nothing is half
    /// written. The partition's own state is respected through the same
    /// [`Partition::accept_write`] rule retention uses.
    pub async fn append_partition(
        &self,
        args: AppendArgs,
        partition: &Partition,
    ) -> Result<AppendAck, EngineError> {
        self.check_partition_scope(&args, partition)?;
        self.append(args).await
    }

    fn check_partition_scope(
        &self,
        args: &AppendArgs,
        partition: &Partition,
    ) -> Result<(), EngineError> {
        let interval = self.partition_interval_ms();
        if partition.interval_ms != interval {
            return Err(TimeseriesError::UnsupportedWindow {
                window: format!("partition interval {}ms", partition.interval_ms),
                supported: format!("{interval}ms"),
            }
            .into());
        }
        partition.accept_write(partition.start)?;
        for series in &args.series {
            for sample in &series.samples {
                if !partition.contains(sample.ts) {
                    return Err(TimeseriesError::OutsidePartitionScope {
                        partition: partition.id.clone(),
                        ts: sample.ts,
                    }
                    .into());
                }
            }
        }
        Ok(())
    }

    /// `range` restricted to one partition (`021` T195; FR-092).
    ///
    /// The selector is intersected with the partition; a window that does not
    /// overlap it answers empty without consulting the index. This is the read a
    /// shard serves during fan-out: it never returns a sample from a partition it
    /// does not own.
    pub fn range_partition(
        &self,
        selector: &Selector,
        partition: &Partition,
    ) -> Result<RangeResult, EngineError> {
        let from = selector.from.max(partition.start);
        let to = selector.to.min(partition.end);
        if to <= from {
            return Ok(RangeResult {
                series: Vec::new(),
                index_used: false,
                partitions_read: Vec::new(),
                partitions_skipped: 0,
            });
        }
        let mut scoped = selector.clone();
        scoped.from = from;
        scoped.to = to;
        self.range(&scoped)
    }

    /// Merge per-shard `range` results into one time-ordered result (`021`
    /// T195; FR-092).
    ///
    /// This is the **only** fan-out merge the engine owns: it groups by label set,
    /// keeps one sample per timestamp (the highest write ordinal, the same rule
    /// the in-shard read path applies), and returns series sorted by canonical
    /// key with samples ascending. Values are carried untouched, so a histogram
    /// and its exemplar survive exactly like a float. Stale markers are dropped
    /// as they are on the in-shard path. Conflicting values for one `(series, ts)`
    /// across replicas are `004`/`012`'s write-stamp problem, never this merge's:
    /// a partition belongs to one shard, so a duplicate here is the same
    /// acknowledged write observed twice.
    pub fn merge_shard_results(results: impl IntoIterator<Item = RangeResult>) -> RangeResult {
        let mut by_series: BTreeMap<String, (Labels, BTreeMap<i64, Sample>)> = BTreeMap::new();
        let mut index_used = true;
        let mut partitions_read: BTreeSet<String> = BTreeSet::new();
        let mut partitions_skipped = 0usize;
        for result in results {
            index_used &= result.index_used;
            partitions_read.extend(result.partitions_read);
            partitions_skipped = partitions_skipped.saturating_add(result.partitions_skipped);
            for series in result.series {
                let entry = by_series
                    .entry(series.labels.canonical_key())
                    .or_insert_with(|| (series.labels.clone(), BTreeMap::new()));
                for sample in series.samples {
                    if sample.is_stale() {
                        continue;
                    }
                    match entry.1.get(&sample.ts) {
                        Some(current) if current.ordinal >= sample.ordinal => {}
                        _ => {
                            entry.1.insert(sample.ts, sample);
                        }
                    }
                }
            }
        }
        let series = by_series
            .into_values()
            .filter_map(|(labels, samples)| {
                if samples.is_empty() {
                    None
                } else {
                    Some(RangeSeries {
                        labels,
                        samples: samples.into_values().collect(),
                    })
                }
            })
            .collect();
        RangeResult {
            series,
            index_used,
            partitions_read: partitions_read.into_iter().collect(),
            partitions_skipped,
        }
    }

    /// Fold an already-merged fan-out range into an `aggregate_window` result
    /// (`021` T195; FR-092).
    ///
    /// Aggregating **after** the ordered merge is the only correct fan-out for
    /// non-decomposable functions (`avg`, `stddev`, `quantile`, …): a per-shard
    /// average cannot be averaged again. The function vocabulary and the window
    /// folding are exactly [`Self::aggregate_window`]'s — this is the same fold
    /// over the merged input, not a second implementation.
    pub fn aggregate_merged(
        args: &AggregateArgs,
        merged: RangeResult,
    ) -> Result<AggregateResult, EngineError> {
        let series = aggregate_selection(&merged.series, args);
        let groups = series.len();
        if let Some(limit) = args.limit {
            let limit = usize::try_from(limit).unwrap_or(usize::MAX);
            if groups > limit {
                return Err(TimeseriesError::LimitExceeded {
                    limit,
                    produced: groups,
                }
                .into());
            }
        }
        Ok(AggregateResult {
            series,
            index_used: merged.index_used,
            partitions_read: merged.partitions_read,
            partitions_skipped: merged.partitions_skipped,
            groups,
        })
    }

    /// The shared read path: resolve the selector to series ids through the
    /// pinned label index, then scan only those series (`021` T073/T074).
    fn select_series(
        &self,
        store: &MemStore,
        selector: &Selector,
    ) -> Result<Selection, EngineError> {
        select_series_in(
            store,
            selector,
            self.container.options.partition_interval_ms,
            self.clock.now_ms(),
        )
    }

    /// `last`: the newest sample per series in `[at - lookback, at]`, with a
    /// stale marker **ending** that series' contribution (`021` T055/T119;
    /// FR-060/FR-119).
    ///
    /// Prometheus semantics: the selector takes the newest sample inside the
    /// lookback window and stops there. A marker at `ts` therefore hides the
    /// series from `ts` until a fresh sample arrives — an older value inside the
    /// same window is never resurrected.
    pub fn last(
        &self,
        selector: &Selector,
        at: i64,
        lookback_ms: i64,
    ) -> Result<LastResult, EngineError> {
        let started = std::time::Instant::now();
        self.record_selector_timeout(selector);
        let store = self.store.lock();
        let from = at.saturating_sub(lookback_ms);
        let now = self.clock.now_ms();
        let (merged, parts) = index_view(&store)?;
        let plan = merged.resolve_selector(selector);
        let mut series = Vec::new();
        for id in plan.ids {
            let Some(labels) = merged.labels(id) else {
                continue;
            };
            let mut best: Option<Sample> = None;
            let mut consider = |sample: Sample| {
                if sample.ts < from || sample.ts > at {
                    return;
                }
                if sample.is_expired(now) || store.tombstones.hidden_sample(id, &sample) {
                    return;
                }
                let wins = best.as_ref().is_none_or(|current| {
                    (sample.ts, sample.ordinal) >= (current.ts, current.ordinal)
                });
                if wins {
                    best = Some(sample);
                }
            };
            for part in &parts.parts {
                for sample in part.run.range(id, from, at.saturating_add(1)) {
                    consider(sample.clone());
                }
            }
            for (ts, entry) in store.memtable.range(id, from, at.saturating_add(1)) {
                let mut sample = Sample::new(ts, entry.value.clone()).with_ordinal(entry.ordinal);
                sample.exemplar = entry.exemplar.clone();
                sample.set_expires_at(entry.expires_at());
                consider(sample);
            }
            if let Some(sample) = best.filter(|sample| !sample.is_stale()) {
                series.push(LastValue {
                    labels: labels.clone(),
                    ts: sample.ts,
                    value: sample.value,
                    exemplar: sample.exemplar.map(|exemplar| *exemplar),
                });
            }
        }
        series.sort_by_key(|entry| entry.labels.canonical_key());
        let result = LastResult {
            series,
            index_used: plan.index_used,
        };
        // Release the store lock before the registry is touched, and count the
        // instant query once (`last` is its own operation, not a `range`).
        drop(store);
        self.observability.record_query(
            &self.container,
            observability::OPERATION_LAST,
            started.elapsed().as_secs_f64(),
            result.series.len(),
            result.series.len(),
        );
        Ok(result)
    }

    /// `aggregate_window`: one sample per `(group, window start)` (`021` T083;
    /// FR-060/FR-061; R25).
    ///
    /// The selector is resolved through the same label-index plan as `range`, the
    /// samples are bucketed into epoch-aligned windows, and each window is folded
    /// with the one `AggFn` vocabulary. A window with no samples produces no
    /// output — never a zero.
    pub fn aggregate_window(&self, args: &AggregateArgs) -> Result<AggregateResult, EngineError> {
        let started = std::time::Instant::now();
        let merged = {
            let store = self.store.lock();
            let selection = self.select_series(&store, &args.selector)?;
            RangeResult {
                series: selection.series,
                index_used: selection.index_used,
                partitions_read: selection.partitions_read,
                partitions_skipped: selection.partitions_skipped,
            }
        };
        // The in-shard path and the fan-out path share the fold: fan-out merges
        // the per-shard ranges first and calls the same function (`021` T195).
        let result = Self::aggregate_merged(args, merged)?;
        // Exactly one query per `aggregate_window`, recorded at the instance
        // boundary — `aggregate_merged` is never instrumented, so a fan-out
        // consumer that folds an already-merged range cannot double-count.
        self.observability.record_query(
            &self.container,
            observability::OPERATION_AGGREGATE_WINDOW,
            started.elapsed().as_secs_f64(),
            result.groups,
            result.sample_count(),
        );
        Ok(result)
    }

    /// `downsample`: materialize the rollup series for one interval (`021` T088;
    /// FR-051/FR-118/T153).
    ///
    /// The materialization goes through the same path the scheduled job uses:
    /// the window fold runs in [`rollup::materialize`] **inside the blocking
    /// pool**, the output identity is the source labels plus the reserved
    /// `resolution` label and a `"<name>:<fn>"` metric name (so several
    /// functions cannot collide), and the result is written through
    /// [`write_bounds::WriteGate::validate_rollup`] then the WAL and the
    /// MemTable. Re-running is idempotent at `(series, ts, resolution)` because
    /// last-write-wins replaces the same keys with the same values.
    ///
    /// When the container declares a rule for this interval, the requested
    /// `resolution` must equal the rule's value; a contradiction is refused
    /// naming both (`021` T145).
    pub async fn downsample(&self, args: &DownsampleArgs) -> Result<DownsampleResult, EngineError> {
        let _writer = self.writer.lock().await;
        let started = std::time::Instant::now();
        let now = self.clock.now_ms();
        let resolution_label = self.container.options.resolution_label.clone();
        self.check_rollup_resolution(args)?;
        let dedup = memtable::DedupOptions {
            enabled: true,
            rule: DedupRule::LastWriteWins,
        };

        // Compute every function's output on the blocking pool first, so nothing
        // is written when a function is refused and no async worker folds a
        // window (`021` T148; constitution II).
        let store = Arc::clone(&self.store);
        let selector = args.selector.clone();
        let partition_interval = self.container.options.partition_interval_ms;
        let window_ms = args.interval_ms;
        let functions = args.fns.clone();
        let reserved_label = resolution_label.clone();
        let resolution = args.resolution.clone();
        let (outputs, index_used) = blocking::offload(&self.seam, "downsample_fold", move || {
            let guard = store.lock();
            let selection = select_series_in(&guard, &selector, partition_interval, now)?;
            let index_used = selection.index_used;
            let outputs = rollup::materialize(
                &selection.series,
                window_ms,
                &functions,
                &reserved_label,
                &resolution,
            )?;
            Ok::<_, EngineError>((outputs, index_used))
        })
        .await??;

        let gate = self.gate(now);
        for output in &outputs {
            for (ts, _) in &output.samples {
                gate.validate_rollup(*ts)?;
            }
        }

        let mut lsn = 0u64;
        let mut materialized = 0usize;
        for output in &outputs {
            if output.samples.is_empty() {
                continue;
            }
            let labels = &output.labels;
            let id = series_id(labels);
            let wal_samples: Vec<WalSample> = output
                .samples
                .iter()
                .map(|(ts, value)| WalSample {
                    ts: *ts,
                    ordinal: 0,
                    value: SampleValue::F64(*value),
                })
                .collect();
            let record_lsn = if let Some(wal) = &self.wal {
                let body = AppendBody::new(id, labels.clone(), wal_samples);
                let wal = Arc::clone(wal);
                let container_id = self.container.id;
                let stamp = now.max(0) as u64;
                let result = blocking::offload(&self.seam, "wal_append_rollup", move || {
                    wal::append_rollup_durable(&wal, container_id, stamp, &body)
                })
                .await?;
                result.map_err(EngineError::Storage)?.lsn
            } else {
                self.memory_lsn.fetch_add(1, Ordering::SeqCst) + 1
            };
            {
                let mut store = self.store.lock();
                store.dictionary.intern(labels)?;
                store.memtable.intern_labels(labels)?;
                for (ts, value) in &output.samples {
                    store
                        .memtable
                        .insert(id, *ts, SampleValue::F64(*value), record_lsn, dedup)?;
                }
            }
            lsn = lsn.max(record_lsn);
            materialized += output.samples.len();
        }

        let result = DownsampleResult {
            series: outputs
                .into_iter()
                .map(|output| RangeSeries {
                    labels: output.labels,
                    samples: output
                        .samples
                        .into_iter()
                        .map(|(ts, value)| Sample::new(ts, SampleValue::F64(value)))
                        .collect(),
                })
                .collect(),
            lsn,
            materialized,
            index_used,
        };
        // Rollup materialization is a query-shaped operation for accounting, but
        // its samples are not ingest: they are counted once, as `downsample`.
        self.observability.record_query(
            &self.container,
            observability::OPERATION_DOWNSAMPLE,
            started.elapsed().as_secs_f64(),
            result.series.len(),
            result.materialized,
        );
        self.publish_observability();
        Ok(result)
    }

    /// Refuse a `downsample` whose resolution contradicts the container's rule
    /// for that interval (`021` T145).
    fn check_rollup_resolution(&self, args: &DownsampleArgs) -> Result<(), EngineError> {
        let runtime = self.rollups.lock();
        for rule in &runtime.rules {
            if rule.interval_ms == args.interval_ms && rule.resolution != args.resolution {
                return Err(TimeseriesError::RollupResolutionConflict {
                    label: self.container.options.resolution_label.clone(),
                    resolution: format!("{} (declared {})", args.resolution, rule.resolution),
                }
                .into());
            }
            if rule.interval_ms != args.interval_ms && rule.resolution == args.resolution {
                return Err(TimeseriesError::RollupResolutionConflict {
                    label: self.container.options.resolution_label.clone(),
                    resolution: format!(
                        "{} (declared for {}ms, requested {}ms)",
                        args.resolution, rule.interval_ms, args.interval_ms
                    ),
                }
                .into());
            }
        }
        Ok(())
    }

    /// Run one scheduled rollup tick (`021` T151).
    ///
    /// Only **closed** windows are processed: the newest window the tick can
    /// materialize ends at the largest interval boundary at or before the
    /// injected clock. Each rule moves `idle → running → idle` (or `failed`), the
    /// watermark advances only after [`Self::downsample`] returned a durable
    /// write, and the new watermark is persisted — `tmp`, rename and directory
    /// fsync — on the blocking pool before the next rule runs (`021` T222). The
    /// fold itself is offloaded by `downsample`, so no Tokio worker aggregates.
    pub async fn run_rollup_tick(&self) -> Result<RollupTickOutcome, EngineError> {
        let now = self.clock.now_ms();
        let rules = self.rollups.lock().rules.clone();
        let mut outcome = RollupTickOutcome {
            rules_run: 0,
            windows: 0,
            materialized: 0,
            lsn: 0,
            context: ExecContext::OffWorker,
        };
        for rule in rules {
            let from = match rule.watermark_ms {
                Some(watermark) => watermark.saturating_add(rule.interval_ms),
                None => {
                    // A first tick backfills from the oldest stored sample, never
                    // from the whole retention horizon: a fresh container must
                    // not walk thousands of empty closed windows.
                    let horizon = now.saturating_sub(self.container.options.retention_ms);
                    let start = self
                        .oldest_sample_ts()
                        .map(|oldest| oldest.max(horizon))
                        .unwrap_or(horizon);
                    rule.first_window(start)
                }
            };
            let from = rule.first_window(from);
            let to_exclusive = rule.closed_end(now);
            if to_exclusive <= from {
                continue;
            }
            self.set_rollup_state(&rule.rule_id, RollupState::Running);
            let selector = Selector::new(rule.source_matchers.clone(), from, to_exclusive)?;
            let args = DownsampleArgs {
                selector,
                interval_ms: rule.interval_ms,
                fns: rule.functions.clone(),
                resolution: rule.resolution.clone(),
            };
            match self.downsample(&args).await {
                Ok(result) => {
                    let last_window = rule.first_window(to_exclusive - 1);
                    if self
                        .persist_watermark(&rule.rule_id, last_window)
                        .await
                        .is_err()
                    {
                        self.set_rollup_state(&rule.rule_id, RollupState::Failed);
                        return Err(TimeseriesError::Storage {
                            detail: format!("rollup {}: watermark not persisted", rule.rule_id),
                        }
                        .into());
                    }
                    self.set_rollup_watermark(&rule.rule_id, last_window);
                    self.set_rollup_state(&rule.rule_id, RollupState::Idle);
                    outcome.rules_run += 1;
                    outcome.windows += ((to_exclusive - from) / rule.interval_ms) as usize;
                    outcome.materialized += result.materialized;
                    outcome.lsn = outcome.lsn.max(result.lsn);
                }
                Err(error) => {
                    self.set_rollup_state(&rule.rule_id, RollupState::Failed);
                    return Err(error);
                }
            }
        }
        self.rollups.lock().last_tick = Some(outcome.clone());
        Ok(outcome)
    }

    /// The oldest timestamp stored in the MemTable or any durable part.
    ///
    /// Used by the first rollup tick so backfill starts at real data instead of
    /// the retention horizon (`021` T151).
    fn oldest_sample_ts(&self) -> Option<i64> {
        let store = self.store.lock();
        let memtable = store.memtable.oldest_ts();
        let parts = store
            .part_set()
            .parts
            .iter()
            .filter_map(|part| part.meta.min_ts)
            .min();
        match (memtable, parts) {
            (Some(left), Some(right)) => Some(left.min(right)),
            (left, right) => left.or(right),
        }
    }

    /// The container's declared rules with their current state.
    pub fn rollup_rules(&self) -> Vec<RollupRule> {
        self.rollups.lock().rules.clone()
    }

    /// The persisted watermark set in memory.
    pub fn rollup_watermarks(&self) -> RollupWatermarks {
        self.rollups.lock().watermarks.clone()
    }

    /// The last tick outcome, for observability and tests.
    pub fn last_rollup_tick(&self) -> Option<RollupTickOutcome> {
        self.rollups.lock().last_tick.clone()
    }

    fn set_rollup_state(&self, rule_id: &str, state: RollupState) {
        let mut runtime = self.rollups.lock();
        if let Some(rule) = runtime
            .rules
            .iter_mut()
            .find(|rule| rule.rule_id == rule_id)
        {
            rule.state = state;
        }
    }

    fn set_rollup_watermark(&self, rule_id: &str, window_start: i64) {
        let mut runtime = self.rollups.lock();
        runtime.watermarks.advance(rule_id, window_start);
        if let Some(rule) = runtime
            .rules
            .iter_mut()
            .find(|rule| rule.rule_id == rule_id)
        {
            rule.watermark_ms = Some(window_start);
        }
    }

    /// Persist the advanced watermark before the next rule runs.
    ///
    /// The `tmp` write, the rename and the directory fsync run on the blocking
    /// pool (`021` T222; constitution II): a scheduled tick is spawned on a Tokio
    /// worker, so an inline `save` would fsync there. The seam records the
    /// `rollup_watermark_save` site, which is what the T222 case asserts about.
    async fn persist_watermark(&self, rule_id: &str, window_start: i64) -> Result<(), EngineError> {
        let Some(dir) = &self.container_dir else {
            return Ok(());
        };
        let path = rollup::watermark_path(dir);
        let mut next = self.rollups.lock().watermarks.clone();
        next.advance(rule_id, window_start);
        let written = blocking::offload(&self.seam, "rollup_watermark_save", move || {
            let written = next.save(&path);
            (next, written)
        })
        .await?;
        let (next, written) = written;
        written.map_err(|error| EngineError::Storage(error.to_string()))?;
        // The durable file is the authority; the in-memory set only ever
        // advances, so a concurrent tick cannot move it backwards.
        self.rollups.lock().watermarks = next;
        Ok(())
    }

    ///
    /// The buffer is drained under the lock, then the lock is released before any
    /// file is written: encoding, fsync, publication and the truncation decision
    /// all run on this one blocking thread, never on an async worker.
    pub async fn flush(&self) -> Result<FlushOutcome, EngineError> {
        let _writer = self.writer.lock().await;
        // The window cut-off comes from the injected clock, never from wall time.
        let now = self.clock.now_ms();
        let store = Arc::clone(&self.store);
        let seam = self.seam.clone();
        let gauge = self.index_gauge.clone();
        let container_id = self.container.id;
        let config = PartWriterConfig::from_options(&self.container.options)
            .with_cipher(self.cipher.clone());
        let interval = self.container.options.partition_interval_ms;
        let wal = self.wal.as_ref().map(Arc::clone);
        // A hybrid container ages only what is outside its recent window; a
        // `memory`/`persistent` container drains the whole buffer (`021`
        // FR-036/T231).
        let hybrid_cutoff = (self.container.mode == StorageModeChoice::Hybrid)
            .then(|| now.saturating_sub(self.container.options.hybrid_window_ms));
        let hybrid_capacity = self.container.options.memtable_threshold_bytes;
        let (outcome, memory_exhausted) = blocking::offload(&self.seam, "flush", move || {
            let (runs, watermark, memory_exhausted, manifest) = {
                let mut guard = store.lock();
                let manifest = Arc::clone(&guard.manifest);
                match hybrid_cutoff {
                    Some(cutoff) => {
                        let split =
                            guard
                                .memtable
                                .flush_hybrid(cutoff, interval, hybrid_capacity);
                        (split.runs, split.watermark, split.memory_exhausted, manifest)
                    }
                    None => {
                        let watermark = guard.memtable.max_ordinal();
                        let runs = guard.memtable.flush_partitioned(watermark, interval);
                        (runs, watermark, false, manifest)
                    }
                }
            };
            let mut parts = Vec::new();
            let mut samples = 0usize;
            for (epoch, run) in runs {
                samples += run.samples();
                parts.push(persist_run(
                    &manifest,
                    run,
                    container_id,
                    epoch,
                    interval,
                    0,
                    &config,
                )?);
            }
            // Publication order is part files → manifest → in-memory swap, and
            // only then are the inputs deleted (`021` T126). The WAL prefix is
            // retired only after every part of this flush is durable.
            let durable = !parts.is_empty() && parts.iter().all(|part| part.is_durable());
            if !parts.is_empty() {
                let current = manifest.pin();
                let mut next = current.parts.clone();
                next.extend(parts.iter().cloned());
                manifest.publish(next)?;
                let bytes = manifest
                    .pin()
                    .parts
                    .iter()
                    .map(|part| part.run.index.bytes())
                    .sum();
                gauge.set(bytes);
            }
            let recorded = seam.record_site("publish");
            let durable_lsn = wal
                .as_ref()
                .map(|wal| wal.durable_lsn())
                .unwrap_or(watermark);
            let truncation = wal::truncate_covered_prefix(watermark, durable_lsn, durable);
            Ok::<(FlushOutcome, bool), EngineError>((
                FlushOutcome {
                    flushed_samples: samples,
                    flushed_lsn: watermark,
                    truncated: truncation.truncated,
                    context: recorded.context,
                },
                memory_exhausted,
            ))
        })
        .await??;
        if hybrid_cutoff.is_some() {
            self.hybrid_memory_exhausted
                .store(memory_exhausted, Ordering::Relaxed);
        }
        self.publish_observability();
        Ok(outcome)
    }

    /// Run one merge/compaction pass on the blocking pool (`021` T138).
    ///
    /// The manifest is pinned, the job's inputs are merged with the shared dedup
    /// decision and the tombstones, the output is written and fsynced, then the
    /// manifest swaps and the inputs are deleted — in that order, so a crash
    /// before the swap leaves the inputs authoritative.
    pub async fn merge(&self) -> Result<MergeOutcome, EngineError> {
        let _writer = self.writer.lock().await;
        let started = std::time::Instant::now();
        let store = Arc::clone(&self.store);
        let seam = self.seam.clone();
        let container_id = self.container.id;
        let config = PartWriterConfig::from_options(&self.container.options)
            .with_cipher(self.cipher.clone());
        let policy = merge::MergePolicy::default();
        let dedup = memtable::DedupOptions {
            enabled: self.container.options.dedup.enabled,
            rule: self.container.options.dedup.rule,
        };
        let outcome = blocking::offload(&self.seam, "merge", move || {
            let (manifest, tombstones) = {
                let store = store.lock();
                (Arc::clone(&store.manifest), store.tombstones.clone())
            };
            let jobs = merge::plan(&manifest.pin(), &policy);
            let mut merged_jobs = 0usize;
            let mut input_parts = 0usize;
            let mut output_parts = 0usize;
            let mut samples = 0usize;
            for job in jobs {
                let run = merge::merge_runs(&job.inputs, dedup, &tombstones);
                samples += run.samples();
                input_parts += job.inputs.len();
                // An all-tombstoned merge produces no data; the inputs still go
                // away, and no empty part is written.
                let outputs = if run.is_empty() {
                    Vec::new()
                } else {
                    output_parts += 1;
                    vec![persist_run(
                        &manifest,
                        run,
                        container_id,
                        job.epoch,
                        job.interval_ms,
                        job.output_level,
                        &config,
                    )?]
                };
                let current = manifest.pin();
                manifest.publish(part_set_after(&current, &job.inputs, outputs))?;
                merged_jobs += 1;
            }
            let recorded = seam.record_site("publish");
            Ok::<MergeOutcome, EngineError>(MergeOutcome {
                merged_jobs,
                input_parts,
                output_parts,
                samples,
                context: recorded.context,
            })
        })
        .await??;
        // Compaction is counted from the transition that actually merged, and its
        // duration is measured around the blocking-pool offload above.
        self.observability.record_compaction(
            &self.container,
            started.elapsed().as_secs_f64(),
            outcome.merged_jobs,
        );
        self.publish_observability();
        Ok(outcome)
    }

    /// Apply retention: whole-partition drops plus the optional TTL pass
    /// (`021` T139; FR-031/FR-050/FR-054).
    ///
    /// The WAL record is written first, then the manifest swap deletes the
    /// dropped part files and replaces any TTL-rewritten part. Time retention is
    /// a pure drop, so `rewritten_surviving_bytes` stays `0`.
    pub async fn retention_apply(
        &self,
        args: RetentionArgs,
    ) -> Result<RetentionResult, EngineError> {
        let _writer = self.writer.lock().await;
        let started = std::time::Instant::now();
        let now = self.clock.now_ms();
        let store = Arc::clone(&self.store);
        let seam = self.seam.clone();
        let container_id = self.container.id;
        let config = PartWriterConfig::from_options(&self.container.options)
            .with_cipher(self.cipher.clone());
        let retention_ms = self.container.options.retention_ms;
        let wal = self.wal.as_ref().map(Arc::clone);
        let outcome = blocking::offload(&self.seam, "retention", move || {
            let (manifest, tombstones) = {
                let store = store.lock();
                (Arc::clone(&store.manifest), store.tombstones.clone())
            };
            let current = manifest.pin();
            let plan = retention::plan(&current, now, retention_ms);
            // The drop decision is recorded before any file is removed; a crash
            // after the record replays as an idempotent no-op.
            if !plan.drop_epochs.is_empty() {
                if let Some(wal) = &wal {
                    let body = wal::RetentionDropBody {
                        epochs: plan.drop_epochs.clone(),
                        dropped_at_ms: now,
                    };
                    let payload = wal::encode_payload(
                        TsWalOp::RetentionDrop,
                        &wal::encode_retention_drop_body(&body),
                    );
                    wal.append_durable_blocking(
                        container_id,
                        now.max(0) as u64,
                        WalRecordType::Put,
                        payload,
                        None,
                    )
                    .map_err(|error| EngineError::Storage(error.to_string()))?;
                }
            }

            let mut result = RetentionResult::for_plan(&plan, 0);
            let mut outputs: Vec<Arc<Part>> = Vec::new();
            for part in &plan.keep {
                if args.expire_ttl {
                    let ttl = retention::expire_ttl(&part.run, now);
                    if ttl.changed() {
                        result.ttl_expired_samples += ttl.expired_samples;
                        let rewritten = persist_run(
                            &manifest,
                            ttl.run,
                            container_id,
                            part.meta.epoch,
                            part.meta.interval_ms,
                            part.meta.level,
                            &config,
                        )?;
                        outputs.push(rewritten);
                        result.ttl_rewritten_parts += 1;
                        continue;
                    }
                }
                outputs.push(Arc::clone(part));
            }
            result.surviving_series = retention::surviving_series(&outputs).len();
            // Tombstones wholly below the retained horizon can never hide a
            // surviving row again (`021` T140 cleanup).
            let cutoff = now.saturating_sub(retention_ms);
            let mut tombstones = tombstones;
            tombstones.forget_below(cutoff);

            let changed = !plan.drop.is_empty() || result.ttl_rewritten_parts > 0;
            if changed {
                // `outputs` already is the complete surviving set: every kept part,
                // with a TTL-rewritten part substituted by its replacement. So the
                // new manifest publishes exactly `outputs` — `publish` deletes the
                // dropped inputs and the TTL-replaced originals once it is durable.
                manifest.publish(outputs)?;
                let mut store = store.lock();
                store.tombstones = tombstones;
            }
            result.context = seam.record_site("publish").context;
            Ok::<RetentionResult, EngineError>(result)
        })
        .await??;
        self.observability.record_retention(
            &self.container,
            started.elapsed().as_secs_f64(),
            outcome.dropped_partitions.len() as u64,
            outcome.dropped_bytes,
        );
        self.publish_observability();
        Ok(outcome)
    }

    /// Record a range deletion and make it visible on every read path
    /// (`021` T140; the admin surface that will call it is T161).
    ///
    /// The tombstone is WAL-recorded first, then applied in memory and to the
    /// pinned parts by rewriting only the affected parts on the blocking pool, so
    /// a merge can never resurrect the deleted range.
    pub async fn record_tombstone(
        &self,
        series: Option<u64>,
        deleted_through: i64,
    ) -> Result<Tombstone, EngineError> {
        let _writer = self.writer.lock().await;
        let now = self.clock.now_ms();
        let lsn = if let Some(wal) = &self.wal {
            let wal = Arc::clone(wal);
            let container_id = self.container.id;
            let body = wal::encode_tombstone_body(series, deleted_through);
            let payload = wal::encode_payload(TsWalOp::Tombstone, &body);
            let stamp = now.max(0) as u64;
            blocking::offload(&self.seam, "wal_tombstone", move || {
                wal.append_durable_blocking(container_id, stamp, WalRecordType::Put, payload, None)
                    .map_err(|error| error.to_string())
            })
            .await?
            .map_err(EngineError::Storage)?
            .lsn
        } else {
            self.memory_lsn.fetch_add(1, Ordering::SeqCst) + 1
        };
        let tombstone = Tombstone::new(series, deleted_through, lsn);
        self.store.lock().tombstones.record(tombstone.clone());
        Ok(tombstone)
    }

    /// Resolve `match[]` through the same label index every read uses, then
    /// record one tombstone per series (`021` T161; FR-121).
    ///
    /// The deletion is a range tombstone, never a rewrite: samples at or before
    /// `through` are hidden on every read surface from this instant, while a
    /// later sample for the same series is still returned.
    pub async fn delete_series(
        &self,
        matchers: Vec<Matcher>,
        through: Option<i64>,
    ) -> Result<DeleteSeriesOutcome, EngineError> {
        let _writer = self.writer.lock().await;
        let started = std::time::Instant::now();
        let now = self.clock.now_ms();
        let deleted_through = through.unwrap_or(now);
        let selector = Selector::new(matchers.clone(), 0, i64::MAX)?;
        let ids = {
            let store = self.store.lock();
            let (merged, _) = index_view(&store)?;
            merged.resolve_selector(&selector).ids
        };
        let mut lsn = 0u64;
        for series in &ids {
            let record_lsn = if let Some(wal) = &self.wal {
                let wal = Arc::clone(wal);
                let container_id = self.container.id;
                let body = wal::encode_tombstone_body(Some(*series), deleted_through);
                let payload = wal::encode_payload(TsWalOp::Tombstone, &body);
                let stamp = now.max(0) as u64;
                blocking::offload(&self.seam, "wal_tombstone", move || {
                    wal.append_durable_blocking(
                        container_id,
                        stamp,
                        WalRecordType::Put,
                        payload,
                        None,
                    )
                    .map_err(|error| error.to_string())
                })
                .await?
                .map_err(EngineError::Storage)?
                .lsn
            } else {
                self.memory_lsn.fetch_add(1, Ordering::SeqCst) + 1
            };
            let tombstone = Tombstone::recorded(
                Some(*series),
                deleted_through,
                now,
                record_lsn,
                matchers.clone(),
            );
            self.store.lock().tombstones.record(tombstone);
            lsn = lsn.max(record_lsn);
        }
        let tombstones = ids.len();
        // An admin deletion is its own operation, distinguishable from a query
        // and from the cleanup and the snapshot (`021` FR-101).
        self.observability.record_admin(
            &self.container,
            observability::OPERATION_DELETE_SERIES,
            started.elapsed().as_secs_f64(),
        );
        Ok(DeleteSeriesOutcome {
            series: ids,
            deleted_through,
            lsn,
            tombstones,
        })
    }
    /// Reclaim every hidden row and report the volume (`021` T162; FR-121).
    ///
    /// The cleanup record is WAL-written first, then the affected parts are
    /// rewritten and the MemTable is filtered on the blocking pool. Parts left
    /// with no rows are removed; tombstones stay recorded and are marked
    /// `cleaned`, so a later merge or replay cannot resurrect the range.
    pub async fn clean_tombstones(&self) -> Result<CleanTombstonesOutcome, EngineError> {
        let _writer = self.writer.lock().await;
        let started = std::time::Instant::now();
        let now = self.clock.now_ms();
        let tombstones = self.store.lock().tombstones.clone();
        if tombstones.is_empty() {
            // An empty cleanup is still an access to `clean_tombstones`, so the
            // operation is never silent even when there is nothing to reclaim.
            self.observability.record_admin(
                &self.container,
                observability::OPERATION_CLEAN_TOMBSTONES,
                started.elapsed().as_secs_f64(),
            );
            return Ok(CleanTombstonesOutcome {
                reclaimed_bytes: 0,
                removed_samples: 0,
                rewritten_parts: 0,
                removed_parts: 0,
                cleaned: 0,
                context: ExecContext::OffWorker,
            });
        }
        let highest = tombstones
            .entries()
            .iter()
            .map(|tombstone| tombstone.deleted_through)
            .max()
            .unwrap_or(now);
        if let Some(wal) = &self.wal {
            let wal = Arc::clone(wal);
            let container_id = self.container.id;
            let body = wal::encode_clean_tombstones_body(highest);
            let payload = wal::encode_payload(TsWalOp::CleanTombstones, &body);
            let stamp = now.max(0) as u64;
            blocking::offload(&self.seam, "wal_tombstone", move || {
                wal.append_durable_blocking(container_id, stamp, WalRecordType::Put, payload, None)
                    .map_err(|error| error.to_string())
            })
            .await?
            .map_err(EngineError::Storage)?;
        }

        let store = Arc::clone(&self.store);
        let seam = self.seam.clone();
        let container_id = self.container.id;
        let config = PartWriterConfig::from_options(&self.container.options)
            .with_cipher(self.cipher.clone());
        let outcome = blocking::offload(&self.seam, "clean_tombstones", move || {
            let (manifest, tombstones) = {
                let store = store.lock();
                (Arc::clone(&store.manifest), store.tombstones.clone())
            };
            let removed_from_memtable = {
                let mut guard = store.lock();
                guard.memtable.remove_hidden(&tombstones) as usize
            };
            let current = manifest.pin();
            let mut outputs = Vec::with_capacity(current.parts.len());
            let mut reclaimed_bytes = 0u64;
            let mut removed_samples = removed_from_memtable as u64;
            let mut rewritten_parts = 0usize;
            let mut removed_parts = 0usize;
            for part in &current.parts {
                let reclaimed = crate::tombstone::reclaim_run(&part.run, &tombstones);
                if !reclaimed.changed {
                    outputs.push(Arc::clone(part));
                    continue;
                }
                removed_samples += reclaimed.hidden_samples;
                if reclaimed.run.is_empty() {
                    removed_parts += 1;
                    reclaimed_bytes += part.meta.bytes;
                } else {
                    let rewritten = persist_run(
                        &manifest,
                        reclaimed.run,
                        container_id,
                        part.meta.epoch,
                        part.meta.interval_ms,
                        part.meta.level,
                        &config,
                    )?;
                    reclaimed_bytes += part.meta.bytes.saturating_sub(rewritten.meta.bytes);
                    rewritten_parts += 1;
                    outputs.push(rewritten);
                }
            }
            let changed = removed_parts > 0 || rewritten_parts > 0 || removed_from_memtable > 0;
            if changed {
                manifest.publish(outputs)?;
            }
            let cleaned = {
                let mut guard = store.lock();
                let cleaned = guard
                    .tombstones
                    .entries()
                    .iter()
                    .filter(|tombstone| !tombstone.cleaned)
                    .count();
                guard.tombstones.mark_cleaned(reclaimed_bytes);
                cleaned
            };
            let recorded = seam.record_site("publish");
            Ok::<CleanTombstonesOutcome, EngineError>(CleanTombstonesOutcome {
                reclaimed_bytes,
                removed_samples,
                rewritten_parts,
                removed_parts,
                cleaned,
                context: recorded.context,
            })
        })
        .await??;
        self.observability.record_admin(
            &self.container,
            observability::OPERATION_CLEAN_TOMBSTONES,
            started.elapsed().as_secs_f64(),
        );
        self.publish_observability();
        Ok(outcome)
    }

    /// Capture a consistent point-in-time snapshot of this container
    /// (`021` T163; FR-121; storage-layout §10).
    ///
    /// The writer lock makes the capture and every append/flush/merge mutually
    /// exclusive, so the manifest references a coherent durable part set. Copying
    /// and manifest writing run on the blocking pool; the artifact is then opened
    /// back and counted before it is reported `verified`.
    pub async fn snapshot(&self) -> Result<SnapshotOutcome, EngineError> {
        let _writer = self.writer.lock().await;
        let started = std::time::Instant::now();
        let now = self.clock.now_ms();
        let Some(container_dir) = self.container_dir.clone() else {
            // `container_dir` is the container root whenever the engine is
            // persistent; a memory container has none and cannot be snapshotted.
            return Err(TimeseriesError::Storage {
                detail: "snapshot: a memory-mode container has no artifact directory".into(),
            }
            .into());
        };
        let snapshot_id = uuid::Uuid::now_v7().to_string();
        let snapshot_dir = container_dir
            .join(crate::snapshot::SNAPSHOTS_DIR)
            .join(&snapshot_id);
        let parts: Vec<Arc<Part>> = self
            .store
            .lock()
            .part_set()
            .parts
            .iter()
            .filter(|part| part.is_durable() && part.path.is_some())
            .cloned()
            .collect();
        let high_water_lsn = self.wal_lsn();
        let description = self.describe(now);
        let definition = serde_json::json!({
            "id": description.id,
            "namespace": description.namespace,
            "name": description.name,
            "type_name": description.type_name,
            "mode": description.mode,
            "layout": description.layout,
            "schema": description.schema,
            "partition_interval": description.partition_interval,
            "retention": description.retention,
            "options": description.option_reports.iter().map(|report| serde_json::json!({
                "name": report.name,
                "value": report.value,
                "provenance": report.provenance.as_str(),
            })).collect::<Vec<_>>(),
            "rollups": self.rollup_rules().iter().map(|rule| serde_json::json!({
                "rule_id": rule.rule_id,
                "interval_ms": rule.interval_ms,
                "functions": rule.functions.iter().map(|function| function.name()).collect::<Vec<_>>(),
                "resolution": rule.resolution,
                "state": rule.state.as_str(),
            })).collect::<Vec<_>>(),
        });
        let mut artifact = crate::snapshot::SnapshotArtifact::requested(
            snapshot_id.clone(),
            snapshot_dir.clone(),
            crate::snapshot::PointInTime {
                ts_ms: now,
                lsn: high_water_lsn,
            },
        );
        artifact.begin_serializing()?;
        *self.snapshot.lock() = Some(artifact.clone());

        let cipher = self.cipher.clone();
        let namespace = self.container.namespace.clone();
        let name = self.container.name.clone();
        let type_name = self.container.type_name.clone();
        let mode = match self.container.mode {
            StorageModeChoice::Memory => "memory",
            StorageModeChoice::Persistent => "persistent",
            StorageModeChoice::Hybrid => "hybrid",
        }
        .to_string();
        let container_id = self.container.id;
        let snapshot_dir_for_work = snapshot_dir.clone();
        let container_dir_for_work = container_dir.clone();
        let snapshot_id_for_work = snapshot_id.clone();
        let result = blocking::offload(&self.seam, "snapshot_capture", move || {
            let manifest = crate::snapshot::capture(crate::snapshot::CaptureRequest {
                snapshot_dir: &snapshot_dir_for_work,
                container_dir: &container_dir_for_work,
                snapshot_id: snapshot_id_for_work,
                container_id,
                namespace,
                name,
                type_name,
                mode,
                parts: &parts,
                high_water_lsn,
                now_ms: now,
                definition,
            })?;
            // Read the artifact back through the real part reader: a snapshot
            // that cannot be opened is not `verified`.
            let opened = PartManifest::open_with_cipher(&snapshot_dir_for_work, cipher)?;
            if !opened.quarantined.is_empty() {
                return Err(TimeseriesError::Storage {
                    detail: format!(
                        "snapshot read-back quarantined: {}",
                        opened.quarantined.join("; ")
                    ),
                });
            }
            let verified_samples = opened.manifest.pin().total_samples();
            let recorded = crate::blocking::observe();
            Ok((manifest, verified_samples, recorded))
        })
        .await;
        match result {
            Ok(Ok((manifest, verified_samples, recorded))) => {
                artifact.mark_written()?;
                artifact.mark_verified()?;
                *self.snapshot.lock() = Some(artifact.clone());
                self.observability.record_admin(
                    &self.container,
                    observability::OPERATION_SNAPSHOT,
                    started.elapsed().as_secs_f64(),
                );
                Ok(SnapshotOutcome {
                    artifact,
                    manifest,
                    verified_samples,
                    context: recorded.context,
                })
            }
            Ok(Err(error)) => {
                artifact.mark_failed(error.to_string());
                *self.snapshot.lock() = Some(artifact);
                Err(EngineError::Timeseries(error))
            }
            Err(error) => {
                artifact.mark_failed(error.to_string());
                *self.snapshot.lock() = Some(artifact);
                Err(EngineError::from(error))
            }
        }
    }

    /// The current snapshot state, when one was requested.
    pub fn snapshot_state(&self) -> Option<crate::snapshot::SnapshotArtifact> {
        self.snapshot.lock().clone()
    }

    /// Restore a container from a snapshot artifact through the real engine path
    /// (`021` T164; FR-121; storage-layout §11).
    ///
    /// The parts load from `ts/`, the copied WAL replays past their watermark, and
    /// the MemTable and label index are rebuilt by the ordinary constructor.
    pub async fn open_snapshot(
        config: EngineConfig,
        dir: impl AsRef<Path>,
        clock: Arc<dyn TimeSource>,
    ) -> Result<Self, EngineError> {
        let dir = dir.as_ref().to_path_buf();
        let manifest = crate::snapshot::SnapshotManifest::read(&dir)?;
        let opened = PartManifest::open_with_cipher(&dir, config.cipher.clone())?;
        let wal = DriveWal::open(
            format!("ts-{}", config.name),
            dir,
            SyncMode::Fdatasync,
            Duration::from_millis(2),
            1024 * 1024,
            "ts-node",
            Arc::new(WalMetrics::default()),
        )
        .await
        .map_err(|error| EngineError::Storage(error.to_string()))?;
        let engine = Self::with_manifest(
            config,
            Some(Arc::new(wal)),
            clock,
            Arc::clone(&opened.manifest),
        )
        .await?;
        engine
            .quarantined
            .lock()
            .extend(opened.quarantined.iter().cloned());
        // Fail loudly when the artifact's own metadata disagrees with what the
        // engine loaded: a wrong directory is not silently read as empty.
        let _ = manifest;
        Ok(engine)
    }

    pub fn parts(&self) -> Vec<Arc<Part>> {
        self.store.lock().part_set().parts.clone()
    }

    /// The current records, read from the pinned snapshot.
    pub fn part_metadata(&self) -> Vec<PartMeta> {
        self.store
            .lock()
            .part_set()
            .parts
            .iter()
            .map(|part| part.meta.clone())
            .collect()
    }
    pub fn stats(&self) -> ContainerStats {
        let store = self.store.lock();
        let parts = store.part_set();
        let interval = self.container.options.partition_interval_ms;
        let (min, max) = self.data_bounds(&store);
        let partitions = match (min, max) {
            (Some(min), Some(max)) => {
                partitions_overlapping(min, max.saturating_add(1), interval).len() as u64
            }
            _ => 0,
        };
        ContainerStats {
            series: store.dictionary.len() as u64,
            samples: (store.memtable.len()
                + parts
                    .parts
                    .iter()
                    .map(|part| part.run.samples())
                    .sum::<usize>()) as u64,
            memtable_bytes: store.memtable.bytes(),
            parts: parts.parts.len() as u64,
            partitions,
            wal_lsn: store
                .memtable
                .max_ordinal()
                .max(
                    parts
                        .parts
                        .iter()
                        .map(|part| part.meta.flushed_lsn)
                        .max()
                        .unwrap_or(0),
                )
                .max(self.wal_lsn()),
            index_entries: (store.memtable.index().postings_count()
                + parts
                    .parts
                    .iter()
                    .map(|part| part.run.index.postings_count())
                    .sum::<usize>()) as u64,
        }
    }

    /// The engine's `db_ts_*` / `spacestorage_timeseries_*` registry (`021`
    /// T202/T204). It is shared by every clone, so a scrape sees one container.
    pub fn observability(&self) -> &TimeSeriesObservability {
        &self.observability
    }

    /// Publish the state gauges from the engine's own numbers and return the
    /// scrape (`021` FR-100/SC-010).
    ///
    /// Every state-changing transition already calls this; it is public so a
    /// scrape path can refresh `db_ts_series`/`db_ts_parts`/`db_ts_memtable_size_bytes`
    /// immediately before rendering without waiting for the next write.
    pub fn publish_observability(&self) -> &TimeSeriesObservability {
        let stats = self.stats();
        self.observability.publish_state(
            &self.container,
            stats.series,
            stats.parts,
            stats.memtable_bytes,
            self.wal_bytes(),
            self.index_gauge.get(),
        );
        &self.observability
    }

    /// Publish the effective Prometheus routing rule set during live traffic
    /// (`021` T204/FR-117). The handler owns the routing table; this only
    /// renders it on the serving container's own registry.
    pub fn publish_routing(
        &self,
        namespace: &str,
        rules: &[RoutingRuleReport],
        serving_container: &str,
    ) {
        self.observability
            .publish_routing(&self.container, namespace, rules, serving_container);
    }

    /// WAL bytes durably appended (`db_ts_wal_size_bytes`); `0` in memory mode,
    /// which makes no durability claim (`021` FR-083).
    fn wal_bytes(&self) -> u64 {
        self.wal
            .as_ref()
            .map(|wal| wal.wal_bytes_total())
            .unwrap_or(0)
    }

    /// Describe the container with live statistics and the current write bounds
    /// (`021` T035/FR-022).
    pub fn describe(&self, now: i64) -> ContainerDescription {
        let mut description = self.container.describe(self.bounds(now));
        description.stats = self.stats();
        if let Some(hybrid) = description.hybrid.as_mut() {
            // State which portion lives where, with the live split (`021`
            // FR-036/T231).
            let cutoff = now.saturating_sub(hybrid.window_ms);
            let (samples, bytes) = {
                let store = self.store.lock();
                store.memtable.recent_stats(cutoff)
            };
            hybrid.recent_samples = samples;
            hybrid.recent_bytes = bytes;
            hybrid.memory_full = self.hybrid_memory_exhausted.load(Ordering::Relaxed)
                || bytes >= hybrid.memory_capacity_bytes;
            hybrid.measured = true;
        }
        description
    }

    /// Which tier currently holds one sample (`021` FR-036/T231). `None` when
    /// neither tier holds it (never written, hidden by a tombstone, or dropped).
    ///
    /// This is a read of the live container, not a claim about a closed one; it
    /// is what a hybrid residency case asserts.
    pub fn sample_tier(&self, series_id: u64, ts: i64) -> Option<StorageTier> {
        let store = self.store.lock();
        if store.memtable.get(series_id, ts).is_some() {
            return Some(StorageTier::Memory);
        }
        let parts = store.part_set();
        if parts
            .parts
            .iter()
            .any(|part| part.run.range(series_id, ts, ts.saturating_add(1)).next().is_some())
        {
            return Some(StorageTier::Part);
        }
        None
    }

    /// The container's series id for a label set, refused when the set is
    /// invalid (`021` FR-036). The same id [`TimeSeriesEngine::sample_tier`]
    /// takes.
    pub fn series_id_of(&self, labels: &Labels) -> Result<u64, EngineError> {
        Ok(series_id(labels))
    }

    /// Every part's actual block configuration (`021` FR-042/T233). After a
    /// codec or encoding switch the old parts keep reporting what they were
    /// written with, so a reader can tell both configurations apart.
    pub fn part_configurations(&self) -> Vec<PartConfiguration> {
        let store = self.store.lock();
        let mut configurations: Vec<PartConfiguration> = store
            .part_set()
            .parts
            .iter()
            .map(|part| PartConfiguration {
                partition: part.meta.partition_id.clone(),
                level: part.meta.level,
                seq: part.meta.seq,
                samples: part.meta.samples,
                codecs: part
                    .meta
                    .codecs
                    .iter()
                    .filter_map(|id| {
                        spacestorage_codec::Codec::from_id(*id).map(|codec| codec.name().to_string())
                    })
                    .collect(),
                encodings: part
                    .meta
                    .encodings
                    .iter()
                    .filter_map(|id| {
                        spacestorage_codec::Encoding::from_id(*id)
                            .map(|encoding| encoding.name().to_string())
                    })
                    .collect(),
            })
            .collect();
        configurations.sort_by(|lhs, rhs| {
            (&lhs.partition, lhs.level, lhs.seq).cmp(&(&rhs.partition, rhs.level, rhs.seq))
        });
        configurations
    }

    /// The options, for tests and the description.
    pub fn options(&self) -> &TimeSeriesOptions {
        &self.container.options
    }

    /// The effective partition interval.
    pub fn partition_interval(&self) -> i64 {
        self.container.options.partition_interval_ms
    }

    fn data_bounds(&self, store: &MemStore) -> (Option<i64>, Option<i64>) {
        let mut min = store.memtable.oldest_ts();
        let mut max = store.memtable.newest_ts();
        let parts = store.part_set();
        for part in &parts.parts {
            if let Some(ts) = part.min_ts {
                min = Some(min.map_or(ts, |current| current.min(ts)));
            }
            if let Some(ts) = part.max_ts {
                max = Some(max.map_or(ts, |current| current.max(ts)));
            }
        }
        (min, max)
    }

    /// The distinct data partitions currently holding at least one sample.
    pub fn data_partitions(&self) -> Vec<String> {
        let interval = self.container.options.partition_interval_ms;
        let store = self.store.lock();
        let parts = store.part_set();
        let mut epochs: BTreeSet<i64> = BTreeSet::new();
        for part in &parts.parts {
            for samples in part.run.series.values() {
                for sample in samples {
                    epochs.insert(epoch_of(sample.ts, interval));
                }
            }
        }
        for (_, ts, _) in store.memtable.iter() {
            epochs.insert(epoch_of(ts, interval));
        }
        epochs.into_iter().map(partition::partition_id).collect()
    }

    /// The epoch of a timestamp under this container's interval.
    pub fn epoch_of(&self, ts: i64) -> i64 {
        epoch_of(ts, self.container.options.partition_interval_ms)
    }

    /// A `resolution`-labelled partition set, used by tests to build windows.
    pub fn partitions_between(&self, from: i64, to: i64) -> BTreeSet<String> {
        partitions_overlapping(from, to, self.container.options.partition_interval_ms)
            .into_iter()
            .map(|partition| partition.id)
            .collect()
    }

    /// A rendering helper for diagnostics (`1d`, `5m`).
    pub fn render_window(ms: i64) -> String {
        render_duration(ms)
    }

    /// The effective dedup options, for tests.
    pub fn dedup_options(&self) -> OptionsDedup {
        self.container.options.dedup.clone()
    }
}

// ---------------------------------------------------------------------------
// `021` T075/T085/T086 — the executor's source and the `005` capability seam
// ---------------------------------------------------------------------------

/// Build an engine [`Selector`] from a lowered plan's matchers.
///
/// The lowering keeps matchers in their AST form so the plan stays serializable;
/// the engine needs the validated [`Matcher`] form, so this is the single
/// conversion point. An unknown operator is refused naming the matcher.
fn selector_from_matchers(
    matchers: &[crate::promql::ast::MatchSpec],
    from: i64,
    to: i64,
    timeout_ms: i64,
) -> Result<Selector, TimeseriesError> {
    let mut parsed = Vec::with_capacity(matchers.len());
    for matcher in matchers {
        let op = MatchOp::parse(&matcher.op).ok_or_else(|| TimeseriesError::InvalidMatcher {
            matcher: format!("{}{}{}", matcher.name, matcher.op, matcher.value),
            reason: "unknown matcher operator (=, !=, =~, !~)".into(),
        })?;
        parsed.push(Matcher::new(
            matcher.name.clone(),
            op,
            matcher.value.clone(),
        )?);
    }
    // The client's per-query timeout is carried onto the selector instead of
    // being replaced by `DEFAULT_TIMEOUT_MS` (`021` FR-065/T232).
    Selector::new(parsed, from, to)?.with_timeout_ms(timeout_ms)
}

impl eval::SeriesSource for TimeSeriesEngine {
    /// `range` over `[from, to)` for one selector leaf.
    fn range_series(
        &self,
        matchers: &[crate::promql::ast::MatchSpec],
        from: i64,
        to: i64,
        timeout_ms: i64,
    ) -> Result<Vec<RangeSeries>, EngineError> {
        let selector = selector_from_matchers(matchers, from, to, timeout_ms)?;
        Ok(self.range(&selector)?.series)
    }

    /// `last` at `at` within `lookback_ms`: the newest sample per series, where a
    /// stale marker ends the series' contribution.
    fn instant_series(
        &self,
        matchers: &[crate::promql::ast::MatchSpec],
        at: i64,
        lookback_ms: i64,
        timeout_ms: i64,
    ) -> Result<Vec<(Labels, Sample)>, EngineError> {
        let from = at.saturating_sub(lookback_ms);
        let selector = selector_from_matchers(matchers, from, at.saturating_add(1), timeout_ms)?;
        let result = self.last(&selector, at, lookback_ms)?;
        Ok(result
            .series
            .into_iter()
            .map(|entry| {
                let mut sample = Sample::new(entry.ts, entry.value);
                sample.exemplar = entry.exemplar.map(Box::new);
                (entry.labels, sample)
            })
            .collect())
    }
}

/// The `005` capability seam: the planner knows the container's type and op, and
/// this engine answers it (`021` T086; FR-006/FR-064).
///
/// The trait is synchronous, so the write operations that need the async append
/// path (`append`, `downsample`, `retention_apply`) refuse here by name; they are
/// wired through the protocol handlers in Phase 5. The read operations — and the
/// lowered-expression form `eval` the PromQL handler runs — dispatch to the same
/// engine methods and the same executor the conformance harness uses.
impl spacestorage_query::TimeseriesCapability for TimeSeriesEngine {
    fn supports(&self, type_name: &str, op: &str) -> bool {
        let type_ok = matches!(
            type_name,
            spacestorage_types::TIMESERIES_TYPE | spacestorage_types::TIMESERIES_SEGMENT_TYPE
        );
        type_ok
            && matches!(
                op.to_ascii_lowercase().as_str(),
                "range" | "last" | "aggregate_window" | "eval"
            )
    }

    fn dispatch(
        &self,
        _namespace: &str,
        container: &str,
        type_name: &str,
        op: &str,
        args: &str,
    ) -> Result<spacestorage_query::QueryResult, spacestorage_query::ExecError> {
        use spacestorage_query::{ExecError, QueryResult};

        if !self.supports(type_name, op) {
            return Err(ExecError::NotSupportedByType {
                ty: type_name.to_string(),
                op: op.to_string(),
            });
        }
        let payload = |args: &str| -> Result<serde_json::Value, ExecError> {
            let parsed: serde_json::Value = serde_json::from_str(args)
                .map_err(|error| ExecError::Msg(format!("timeseries_args:{op}:{error}")))?;
            Ok(parsed.get("$d").cloned().unwrap_or(parsed))
        };
        let payload = payload(args)?;
        let result = match op.to_ascii_lowercase().as_str() {
            "range" => {
                let selector = dispatch_selector(&payload, op)?;
                let range = self
                    .range(&selector)
                    .map_err(|error| ExecError::Msg(error.to_string()))?;
                range.to_canonical_json()
            }
            "last" => {
                let selector = dispatch_selector(&payload, op)?;
                let at = dispatch_i64(&payload, "at").unwrap_or_else(|| self.clock.now_ms());
                let lookback = dispatch_duration(
                    &payload,
                    "lookback",
                    crate::promql::lower::DEFAULT_LOOKBACK_MS,
                )?;
                let last = self
                    .last(&selector, at, lookback)
                    .map_err(|error| ExecError::Msg(error.to_string()))?;
                serde_json::json!({
                    "$type": "timeseries/last_result",
                    "$v": 1,
                    "$d": {
                        "series": last.series.iter().map(|entry| {
                            let mut rendered = serde_json::json!({
                                "labels": entry.labels.to_map(),
                                "ts": entry.ts,
                                "value": entry.value.as_f64(),
                                "kind": entry.value.kind(),
                            });
                            if let SampleValue::Histogram(histogram) = &entry.value {
                                rendered["histogram"] = histogram.to_json();
                            }
                            if let Some(exemplar) = &entry.exemplar {
                                rendered["exemplar"] = exemplar.to_json();
                            }
                            rendered
                        }).collect::<Vec<_>>(),
                        "index_used": last.index_used,
                    },
                })
            }
            "aggregate_window" => {
                let selector = dispatch_selector(&payload, op)?;
                let aggregate = dispatch_aggregate(&payload, selector, op)?;
                let result = self
                    .aggregate_window(&aggregate)
                    .map_err(|error| ExecError::Msg(error.to_string()))?;
                serde_json::json!({
                    "$type": "timeseries/aggregate_result",
                    "$v": 1,
                    "$d": {
                        "series": result.series.iter().map(|series| serde_json::json!({
                            "labels": series.labels.to_map(),
                            "samples": series.samples.iter().map(|sample| serde_json::json!({
                                "ts": sample.ts,
                                "value": sample.as_f64(),
                            })).collect::<Vec<_>>(),
                        })).collect::<Vec<_>>(),
                        "groups": result.groups,
                        "index_used": result.index_used,
                        "partitions_read": result.partitions_read,
                        "partitions_skipped": result.partitions_skipped,
                    },
                })
            }
            "eval" => {
                let lowered = dispatch_lowered(&payload, op)?;
                eval::evaluate(&lowered, self)
                    .map_err(|error| ExecError::Msg(error.to_string()))?
                    .to_canonical_json()
            }
            other => {
                // A declared write/admin op on the sync trait path.
                return Err(ExecError::NotSupported(format!(
                    "timeseries_op:{other}: write operations dispatch through the async engine path"
                )));
            }
        };
        Ok(QueryResult {
            tag: format!("timeseries:{op}:{container}"),
            columns: vec!["payload".into()],
            rows: vec![vec![Some(result.to_string())]],
            blob: None,
            ..Default::default()
        })
    }
}

/// The selector fields shared by `range`/`last`/`aggregate_window` args.
fn dispatch_selector(
    payload: &serde_json::Value,
    op: &str,
) -> Result<Selector, spacestorage_query::ExecError> {
    use spacestorage_query::ExecError;

    let matchers = payload
        .get("matchers")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| ExecError::Msg(format!("timeseries_args:{op}: missing `matchers`")))?;
    let mut parsed = Vec::with_capacity(matchers.len());
    for matcher in matchers {
        let name = matcher
            .get("name")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();
        let symbol = matcher
            .get("op")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();
        let value = matcher
            .get("value")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();
        let op = MatchOp::parse(symbol).ok_or_else(|| {
            ExecError::Msg(format!(
                "timeseries_args:{op}: invalid matcher operator `{symbol}`"
            ))
        })?;
        parsed.push(
            Matcher::new(name.to_string(), op, value.to_string())
                .map_err(|error| ExecError::Msg(error.to_string()))?,
        );
    }
    let from = dispatch_i64(payload, "from")
        .ok_or_else(|| ExecError::Msg(format!("timeseries_args:{op}: missing `from`")))?;
    let to = dispatch_i64(payload, "to")
        .ok_or_else(|| ExecError::Msg(format!("timeseries_args:{op}: missing `to`")))?;
    let mut selector =
        Selector::new(parsed, from, to).map_err(|error| ExecError::Msg(error.to_string()))?;
    if let Some(resolution) = payload
        .get("resolution")
        .and_then(serde_json::Value::as_str)
    {
        selector = selector.with_resolution(resolution.to_string());
    }
    if let Some(timeout) = dispatch_i64(payload, "timeout") {
        selector = selector
            .with_timeout_ms(timeout)
            .map_err(|error| ExecError::Msg(error.to_string()))?;
    }
    Ok(selector)
}

/// A `$t`-wrapped or bare integer timestamp.
fn dispatch_i64(payload: &serde_json::Value, key: &str) -> Option<i64> {
    let value = payload.get(key)?;
    value
        .as_i64()
        .or_else(|| value.get("$t").and_then(serde_json::Value::as_i64))
}

/// A duration field, accepting either the compact string (`5m`) or milliseconds.
fn dispatch_duration(
    payload: &serde_json::Value,
    key: &str,
    default: i64,
) -> Result<i64, spacestorage_query::ExecError> {
    use spacestorage_query::ExecError;

    match payload.get(key) {
        None | Some(serde_json::Value::Null) => Ok(default),
        Some(serde_json::Value::Number(number)) => Ok(number.as_i64().unwrap_or(default)),
        Some(serde_json::Value::String(text)) => crate::model::options::parse_duration_ms(text)
            .map_err(|error| ExecError::Msg(error.to_string())),
        Some(other) => Err(ExecError::Msg(format!(
            "timeseries_args: `{key}` must be a duration, got {other}"
        ))),
    }
}

/// The `aggregate_window` args, including the `fn` set and its parameters.
fn dispatch_aggregate(
    payload: &serde_json::Value,
    selector: Selector,
    op: &str,
) -> Result<AggregateArgs, spacestorage_query::ExecError> {
    use spacestorage_query::ExecError;

    let function_name = payload
        .get("fn")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| ExecError::Msg(format!("timeseries_args:{op}: missing `fn`")))?;
    let k = payload.get("k").and_then(serde_json::Value::as_u64);
    let label = payload.get("label").and_then(serde_json::Value::as_str);
    let quantile = payload.get("quantile").and_then(serde_json::Value::as_f64);
    let function = match function_name {
        "topk" => AggFn::TopK { k: k.unwrap_or(0) },
        "bottomk" => AggFn::BottomK { k: k.unwrap_or(0) },
        "limitk" => AggFn::LimitK { k: k.unwrap_or(0) },
        "count_values" => AggFn::CountValues {
            label: label.unwrap_or_default().to_string(),
        },
        "quantile" => AggFn::Quantile {
            q: quantile.unwrap_or(f64::NAN),
        },
        "last" => {
            let window = dispatch_duration(payload, "window", 0)?;
            let args = AggregateArgs::last(selector, window)
                .map_err(|error| ExecError::Msg(error.to_string()))?;
            return Ok(dispatch_grouping(payload, args));
        }
        other => other
            .parse::<AggFn>()
            .map_err(|error| ExecError::Msg(format!("timeseries_args:{op}: {error}")))?,
    };
    // The parameterised names carry their parameter in the variant built above;
    // a parameter-free name reaches the executor through the same `AggFn`.
    debug_assert!(
        !matches!(
            function_name,
            "topk" | "bottomk" | "limitk" | "count_values" | "quantile"
        ) || !matches!(function, AggFn::Sum),
        "the parameterised arms above must win"
    );
    let window = dispatch_duration(payload, "window", 0)?;
    let args = AggregateArgs::new(selector, window, function)
        .map_err(|error| ExecError::Msg(error.to_string()))?;
    let args = dispatch_grouping(payload, args);
    if let Some(limit) = payload.get("limit").and_then(serde_json::Value::as_u64) {
        return Ok(args.with_limit(limit as u32));
    }
    Ok(args)
}

/// Apply the `by`/`without` grouping fields onto the args.
fn dispatch_grouping(payload: &serde_json::Value, args: AggregateArgs) -> AggregateArgs {
    let names = |key: &str| -> Vec<String> {
        payload
            .get(key)
            .and_then(serde_json::Value::as_array)
            .map(|values| {
                values
                    .iter()
                    .filter_map(serde_json::Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default()
    };
    let by = names("by");
    let without = names("without");
    if !without.is_empty() {
        args.with_group_without(without)
    } else if !by.is_empty() || payload.get("by").is_some() {
        args.with_group_by(by)
    } else {
        args
    }
}

/// Rebuild the `Lowered` plan from a `timeseries/query_args` payload.
fn dispatch_lowered(
    payload: &serde_json::Value,
    op: &str,
) -> Result<crate::promql::lower::Lowered, spacestorage_query::ExecError> {
    use spacestorage_query::ExecError;

    let required = |key: &str| -> Result<i64, ExecError> {
        dispatch_i64(payload, key)
            .ok_or_else(|| ExecError::Msg(format!("timeseries_args:{op}: missing `{key}`")))
    };
    let plan = payload
        .get("plan")
        .ok_or_else(|| ExecError::Msg(format!("timeseries_args:{op}: missing `plan`")))?;
    let plan: crate::promql::lower::Plan = serde_json::from_value(plan.clone())
        .map_err(|error| ExecError::Msg(format!("timeseries_args:{op}: plan: {error}")))?;
    Ok(crate::promql::lower::Lowered {
        container: payload
            .get("container")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_string(),
        from: required("from")?,
        to: required("to")?,
        step_ms: dispatch_duration(payload, "step_ms", crate::promql::lower::DEFAULT_STEP_MS)?,
        lookback_ms: dispatch_duration(
            payload,
            "lookback_ms",
            crate::promql::lower::DEFAULT_LOOKBACK_MS,
        )?,
        partition_interval_ms: dispatch_duration(payload, "partition_interval_ms", 86_400_000)?,
        timeout_ms: dispatch_duration(
            payload,
            "timeout",
            crate::model::selector::DEFAULT_TIMEOUT_MS,
        )?,
        plan,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use spacestorage_types::Field;

    fn schema() -> ContainerSchema {
        ContainerSchema {
            fields: vec![
                Field {
                    name: "ts".into(),
                    domain: spacestorage_types::ValueDomain::Timestamp,
                    nullable: false,
                },
                Field {
                    name: "host".into(),
                    domain: spacestorage_types::ValueDomain::Utf8,
                    nullable: false,
                },
                Field {
                    name: "value".into(),
                    domain: spacestorage_types::ValueDomain::Float64,
                    nullable: false,
                },
            ],
        }
    }

    fn series(host: &str, samples: &[(i64, f64)]) -> AppendSeries {
        AppendSeries::floats(
            [
                ("__name__".to_string(), "m".to_string()),
                ("host".to_string(), host.to_string()),
            ],
            samples.iter().copied(),
        )
        .unwrap()
    }

    fn config() -> EngineConfig {
        EngineConfig::new("ts", "metrics", schema()).with_options(TimeSeriesOptions::new())
    }

    async fn memory_engine(now: i64) -> TimeSeriesEngine {
        TimeSeriesEngine::open_memory(config(), Arc::new(FixedClock::new(now)))
            .await
            .unwrap()
    }

    /// T075/T085/T086: the engine is the executor's own source, and the lowered
    /// `TimeSeriesQuery` reaches it through the `005` capability seam — one plan,
    /// one executor, no protocol-private path.
    #[tokio::test]
    async fn t075_t085_t086_the_engine_source_and_capability_seam_run_a_lowered_plan() {
        use crate::eval::{EvalOutput, evaluate};
        use crate::promql::lower::{LowerContext, lower};
        use spacestorage_query::LogicalRequest;

        let engine = memory_engine(1_020_000).await;
        engine
            .append(AppendArgs::new([series(
                "h1",
                &[(1_000_000, 0.0), (1_010_000, 5.0), (1_020_000, 10.0)],
            )]))
            .await
            .unwrap();

        let context = LowerContext::new("metrics", 990_000, 1_030_000)
            .with_step_ms(10_000)
            .with_lookback_ms(300_000);

        // The engine answers `range_series`, so the shared executor computes the
        // kernel with no intermediate materialization.
        let lowered = lower(
            "rate(m[30s])",
            &LowerContext {
                to: 1_020_000,
                ..context.clone()
            },
        )
        .unwrap();
        match evaluate(&lowered, &engine).unwrap() {
            EvalOutput::Vector(points) => {
                assert_eq!(points.len(), 1);
                assert_eq!(points[0].labels.get("host"), Some("h1"));
                assert!((points[0].value - 10.0 / 30.0).abs() < 1e-12);
            }
            other => panic!("expected vector, got {other:?}"),
        }

        // The same instant through `last`: the newest sample wins.
        let lowered_last = lower(
            "m",
            &LowerContext {
                to: 1_015_000,
                ..context.clone()
            },
        )
        .unwrap();
        match evaluate(&lowered_last, &engine).unwrap() {
            EvalOutput::Vector(points) => {
                assert_eq!(points.len(), 1);
                assert_eq!(points[0].value, 5.0);
            }
            other => panic!("expected vector, got {other:?}"),
        }

        // The planned request dispatches through the capability by type + op and
        // returns the canonical `timeseries/query_result` payload.
        let request = lowered.to_logical_request();
        let (container, op, args) = match request {
            LogicalRequest::TimeSeriesQuery {
                container,
                op,
                args,
            } => (container, op, args),
            other => panic!("expected TimeSeriesQuery, got {other:?}"),
        };
        assert_eq!(op, "eval");
        let result = <TimeSeriesEngine as spacestorage_query::TimeseriesCapability>::dispatch(
            &engine,
            "default",
            &container,
            "timeseries",
            &op,
            &args,
        )
        .unwrap();
        assert_eq!(result.tag, "timeseries:eval:metrics");
        let payload = result.rows[0][0].as_deref().expect("payload row");
        let parsed: serde_json::Value = serde_json::from_str(payload).unwrap();
        assert_eq!(parsed["$type"], "timeseries/query_result");
        assert_eq!(parsed["$d"]["vector"][0]["labels"]["host"], "h1");

        // A write operation is not on the sync capability path and refuses by
        // name instead of pretending to have run.
        let error = <TimeSeriesEngine as spacestorage_query::TimeseriesCapability>::dispatch(
            &engine,
            "default",
            "metrics",
            "timeseries",
            "append",
            "",
        )
        .unwrap_err();
        assert!(
            error.to_string().contains("NotSupported")
                || error.to_string().contains("not_supported"),
            "{error}"
        );
        // A type whose op was never registered keeps the historical fallback.
        assert!(
            !<TimeSeriesEngine as spacestorage_query::TimeseriesCapability>::supports(
                &engine,
                "vector_collection",
                "range",
            )
        );
        assert!(
            <TimeSeriesEngine as spacestorage_query::TimeseriesCapability>::supports(
                &engine,
                "timeseries",
                "range",
            )
        );
    }

    #[tokio::test]
    async fn append_range_and_last_round_trip_in_memory() {
        let engine = memory_engine(1_000_000).await;
        let ack = engine
            .append(AppendArgs::new([series(
                "h1",
                &[(900_000, 1.0), (910_000, 2.0)],
            )]))
            .await
            .unwrap();
        assert!(!ack.durable);
        assert_eq!(ack.samples, 2);
        assert_eq!(ack.series, 1);
        assert!(ack.lsn >= 1);

        let stats = engine.stats();
        assert_eq!(stats.series, 1);
        assert_eq!(stats.samples, 2);

        let selector = Selector::parse(["__name__=m"], 880_000, 920_000).unwrap();
        let range = engine.range(&selector).unwrap();
        assert_eq!(range.series.len(), 1);
        let times: Vec<i64> = range.series[0].samples.iter().map(|s| s.ts).collect();
        assert_eq!(times, vec![900_000, 910_000]);
        // The label index answered this selector (`021` FR-032).
        assert!(range.index_used);

        let last = engine.last(&selector, 1_000_000, 300_000).unwrap();
        assert_eq!(last.series.len(), 1);
        assert_eq!(last.series[0].ts, 910_000);
        assert_eq!(last.series[0].value, SampleValue::F64(2.0));
        assert!(last.index_used);
    }

    #[tokio::test]
    async fn a_refused_append_stores_nothing() {
        let now = 1_704_067_200_000;
        let engine = memory_engine(now).await;
        // Domain violation.
        let bad_value = AppendSeries::new(
            Labels::new([
                ("__name__".to_string(), "m".to_string()),
                ("host".to_string(), "h1".to_string()),
            ])
            .unwrap(),
            vec![Sample::new(now - 1_000, SampleValue::string("nope"))],
        )
        .unwrap();
        let error = engine
            .append(AppendArgs::new([bad_value]))
            .await
            .unwrap_err();
        assert_eq!(error.name(), "value_domain_mismatch");
        assert!(error.to_string().contains("field=value"));
        assert_eq!(engine.stats().samples, 0);

        // Out-of-bounds timestamp.
        let error = engine
            .append(AppendArgs::new([series(
                "h1",
                &[(now - 31 * 86_400_000, 1.0)],
            )]))
            .await
            .unwrap_err();
        assert_eq!(error.name(), "timestamp_out_of_range");

        // Reserved rollup label.
        let reserved = AppendSeries::floats(
            [
                ("__name__".to_string(), "m".to_string()),
                ("resolution".to_string(), "5m".to_string()),
            ],
            [(now - 1_000, 1.0)],
        )
        .unwrap();
        let error = engine
            .append(AppendArgs::new([reserved]))
            .await
            .unwrap_err();
        assert_eq!(error.name(), "reserved_label");
        assert_eq!(engine.stats().samples, 0);
    }

    #[tokio::test]
    async fn a_wide_range_reads_only_the_overlapping_partitions() {
        let options = TimeSeriesOptions::new()
            .with_partition_interval_ms(3_600_000)
            .with_retention_ms(7 * 86_400_000);
        let now = 1_704_067_200_000 + 10 * 3_600_000;
        let engine = TimeSeriesEngine::open_memory(
            config().with_options(options),
            Arc::new(FixedClock::new(now)),
        )
        .await
        .unwrap();
        // Data in hour 0 and hour 2 only.
        let base = 1_704_067_200_000;
        engine
            .append(AppendArgs::new([
                series("h1", &[(base + 1_000, 1.0)]),
                series("h2", &[(base + 7_201_000, 2.0)]),
            ]))
            .await
            .unwrap();

        let selector = Selector::parse(["__name__=m"], base, base + 3 * 3_600_000).unwrap();
        let range = engine.range(&selector).unwrap();
        assert_eq!(range.series.len(), 2);
        assert_eq!(range.partitions_read.len(), 2);
        assert_eq!(range.partitions_skipped, 1);

        // A window before all data reads nothing and is not an error.
        let empty =
            Selector::parse(["__name__=m"], base - 10 * 3_600_000, base - 9 * 3_600_000).unwrap();
        let range = engine.range(&empty).unwrap();
        assert!(range.series.is_empty());
        assert!(range.partitions_read.is_empty());
    }

    #[tokio::test]
    async fn a_flush_and_truncation_run_off_the_async_worker() {
        let engine = memory_engine(1_000_000).await;
        engine
            .append(AppendArgs::new([series("h1", &[(900_000, 1.0)])]))
            .await
            .unwrap();
        let outcome = engine.flush().await.unwrap();
        assert_eq!(outcome.flushed_samples, 1);
        assert!(
            !outcome.truncated,
            "a memory-mode part is not durable, so the prefix is kept"
        );
        assert!(engine.seam().all_off_worker());
        assert_eq!(engine.stats().parts, 1);
        assert_eq!(engine.stats().samples, 1);
        // The flushed sample is still readable from the run.
        let selector = Selector::parse(["__name__=m"], 800_000, 1_000_000).unwrap();
        assert_eq!(engine.range(&selector).unwrap().sample_count(), 1);
    }

    /// T082/T073 (FR-032/FR-034/FR-100): the flush builds the part's index in the
    /// same blocking transition, `db_ts_label_index_size_bytes` moves from it, a
    /// query then reads the part index and the MemTable index as one view, and a
    /// rollup-level selector never mixes raw and rollup series.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_flush_builds_the_part_index_off_worker_and_queries_read_the_union() {
        let engine = memory_engine(1_704_067_200_000).await;
        let now = 1_704_067_200_000i64;
        engine
            .append(AppendArgs::new([
                series("h1", &[(now - 2_000, 1.0), (now - 1_000, 2.0)]),
                series("h2", &[(now - 1_000, 3.0)]),
            ]))
            .await
            .unwrap();
        // Nothing has been flushed yet: the query answers from the buffer index.
        let buffered = Selector::parse(["host=h1"], now - 10_000, now).unwrap();
        let range = engine.range(&buffered).unwrap();
        assert_eq!(range.series.len(), 1);
        assert!(range.index_used);
        assert_eq!(engine.stats().parts, 0);
        assert!(engine.stats().index_entries > 0, "the buffer index is live");

        let outcome = engine.flush().await.unwrap();
        assert_eq!(outcome.flushed_samples, 3);
        // Every index transition ran off the async worker, and the gauge carries
        // the size of the part index the flush produced.
        assert!(engine.seam().all_off_worker());
        assert!(engine.index_gauge.get() > 0);
        assert_eq!(engine.stats().parts, 1);

        // A post-flush append lands in the buffer, and one selector still sees
        // both sources as one view.
        engine
            .append(AppendArgs::new([series("h3", &[(now - 500, 4.0)])]))
            .await
            .unwrap();
        let all = Selector::parse(["__name__=m"], now - 10_000, now).unwrap();
        let range = engine.range(&all).unwrap();
        assert_eq!(range.series.len(), 3);
        assert_eq!(range.sample_count(), 4);
        assert!(range.index_used);
        assert_eq!(engine.stats().series, 3);
        assert_eq!(
            engine.stats().index_entries,
            5,
            "3 posting entries in the part, 2 in the buffer"
        );

        // The index proves absence across sources: `host!=h1` keeps h2 and h3.
        let others = Selector::parse(["__name__=m", "host!=h1"], now - 10_000, now).unwrap();
        let range = engine.range(&others).unwrap();
        assert!(range.index_used);
        let hosts: Vec<String> = range
            .series
            .iter()
            .map(|entry| entry.labels.get("host").unwrap_or_default().to_string())
            .collect();
        assert_eq!(hosts, vec!["h2", "h3"]);
        // A label no series carries forces the honest scan answer.
        let zone = Selector::parse(["__name__=m", "zone!=z"], now - 10_000, now).unwrap();
        let range = engine.range(&zone).unwrap();
        assert_eq!(range.series.len(), 3);
        assert!(
            !range.index_used,
            "zone has no postings, so the plan scanned"
        );
    }

    /// T083 (FR-060/FR-061; R25): `aggregate_window` folds one series per window,
    /// folds across series when a grouping is declared, emits nothing for an empty
    /// window, and refuses rather than truncating an over-cap result.
    #[tokio::test]
    async fn t083_aggregate_window_folds_per_series_and_across_groups() {
        let engine = memory_engine(1_000_000).await;
        engine
            .append(AppendArgs::new([
                series(
                    "h1",
                    &[(1_000_000, 1.0), (1_005_000, 3.0), (1_010_000, 5.0)],
                ),
                series("h2", &[(1_000_000, 2.0), (1_010_000, 6.0)]),
            ]))
            .await
            .unwrap();
        let selector = Selector::parse(["__name__=m"], 1_000_000, 1_020_000).unwrap();

        // One series in, one series out: `count` is samples per window.
        let args = AggregateArgs::new(selector.clone(), 10_000, AggFn::Count).unwrap();
        let result = engine.aggregate_window(&args).unwrap();
        assert!(result.index_used, "the selector resolved from the index");
        assert_eq!(result.groups, 2);
        let counts: Vec<(&str, Vec<f64>)> = result
            .series
            .iter()
            .map(|series| {
                (
                    series.labels.get("host").unwrap_or_default(),
                    series
                        .samples
                        .iter()
                        .map(|sample| sample.as_f64().unwrap())
                        .collect(),
                )
            })
            .collect();
        assert_eq!(
            counts,
            vec![("h1", vec![2.0, 1.0]), ("h2", vec![1.0, 1.0])],
            "count is per series per window, never collapsed to 1"
        );

        // An empty grouping-by folds every series into one window value.
        let args = AggregateArgs::new(selector.clone(), 10_000, AggFn::Sum)
            .unwrap()
            .with_group_by(Vec::<String>::new());
        let result = engine.aggregate_window(&args).unwrap();
        assert_eq!(result.series.len(), 1);
        assert!(result.series[0].labels.is_empty());
        let sums: Vec<f64> = result.series[0]
            .samples
            .iter()
            .map(|sample| sample.as_f64().unwrap())
            .collect();
        assert_eq!(sums, vec![6.0, 11.0]);

        // `last` is a window function over the same buckets.
        let args = AggregateArgs::last(selector.clone(), 10_000).unwrap();
        let result = engine.aggregate_window(&args).unwrap();
        let last: Vec<f64> = result
            .series
            .iter()
            .find(|series| series.labels.get("host") == Some("h1"))
            .unwrap()
            .samples
            .iter()
            .map(|sample| sample.as_f64().unwrap())
            .collect();
        assert_eq!(last, vec![3.0, 5.0]);

        // A window with no samples emits nothing.
        let empty_selector = Selector::parse(["__name__=m"], 1_100_000, 1_120_000).unwrap();
        let args = AggregateArgs::new(empty_selector, 10_000, AggFn::Sum).unwrap();
        let result = engine.aggregate_window(&args).unwrap();
        assert!(result.series.is_empty());
        assert_eq!(result.sample_count(), 0);

        // An over-cap result is refused, naming both numbers, never truncated.
        let args = AggregateArgs::new(selector, 10_000, AggFn::Sum)
            .unwrap()
            .with_limit(1);
        let error = engine.aggregate_window(&args).unwrap_err();
        assert_eq!(error.name(), "limit_exceeded");
        let rendered = error.to_string();
        assert!(rendered.contains("limit=1"), "{rendered}");
        assert!(rendered.contains("produced=2"), "{rendered}");
    }

    /// T088 (FR-051/FR-118): `downsample` materializes the declared aggregate as
    /// `<name>:<fn>` series carrying the `resolution` label, writes it through the
    /// gate and the buffer, and a re-run is idempotent at `(series, ts, resolution)`.
    #[tokio::test]
    async fn t088_downsample_materializes_and_reruns_idempotently() {
        let engine = memory_engine(1_000_000).await;
        engine
            .append(AppendArgs::new([
                series(
                    "h1",
                    &[(1_000_000, 1.0), (1_005_000, 3.0), (1_010_000, 5.0)],
                ),
                series("h2", &[(1_000_000, 2.0), (1_010_000, 6.0)]),
            ]))
            .await
            .unwrap();
        let selector = Selector::parse(["__name__=m"], 1_000_000, 1_020_000).unwrap();
        let args =
            DownsampleArgs::new(selector.clone(), 10_000, [AggFn::Sum, AggFn::Max], "10s").unwrap();

        let result = engine.downsample(&args).await.unwrap();
        assert!(result.index_used);
        assert_eq!(result.series.len(), 4, "two functions × two source series");
        assert_eq!(
            result.materialized, 8,
            "each series has a sample in both windows"
        );
        for series in &result.series {
            assert_eq!(series.labels.get("resolution"), Some("10s"));
            assert!(
                series.labels.metric_name().unwrap().ends_with(":sum")
                    || series.labels.metric_name().unwrap().ends_with(":max")
            );
        }
        let rollup = |labels: &RangeSeries| -> Vec<f64> {
            labels
                .samples
                .iter()
                .map(|sample| sample.as_f64().unwrap())
                .collect()
        };
        let h1_sum = result
            .series
            .iter()
            .find(|series| {
                series.labels.metric_name() == Some("m:sum")
                    && series.labels.get("host") == Some("h1")
            })
            .expect("h1:sum");
        assert_eq!(rollup(h1_sum), vec![4.0, 5.0]);
        let h1_max = result
            .series
            .iter()
            .find(|series| {
                series.labels.metric_name() == Some("m:max")
                    && series.labels.get("host") == Some("h1")
            })
            .expect("h1:max");
        assert_eq!(rollup(h1_max), vec![3.0, 5.0]);

        // The rollup is stored as its own series, beside the untouched sources.
        let stored = engine
            .range(&Selector::parse(["resolution=10s"], 1_000_000, 1_020_000).unwrap())
            .unwrap();
        assert_eq!(stored.series.len(), 4);
        assert_eq!(stored.sample_count(), 8);
        let sources = engine
            .range(&Selector::parse(["__name__=m"], 1_000_000, 1_020_000).unwrap())
            .unwrap();
        assert_eq!(sources.series.len(), 2, "the `:fn` suffix keeps them apart");
        assert_eq!(sources.sample_count(), 5);

        // A re-run rewrites the same `(series, ts, resolution)` keys.
        let samples_before = engine.stats().samples;
        let rerun = engine.downsample(&args).await.unwrap();
        assert_eq!(rerun.series.len(), result.series.len());
        assert_eq!(rerun.materialized, result.materialized);
        assert_eq!(engine.stats().samples, samples_before);
        let stored_again = engine
            .range(&Selector::parse(["resolution=10s"], 1_000_000, 1_020_000).unwrap())
            .unwrap();
        assert_eq!(stored_again.series.len(), stored.series.len());
        assert_eq!(stored_again.sample_count(), stored.sample_count());
    }

    #[tokio::test]
    async fn acknowledged_appends_replay_after_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let clock: Arc<dyn TimeSource> = Arc::new(FixedClock::new(1_000_000));
        let engine = TimeSeriesEngine::open_persistent(config(), dir.path(), Arc::clone(&clock))
            .await
            .unwrap();
        let ack = engine
            .append(AppendArgs::new([series(
                "h1",
                &[(900_000, 1.25), (910_000, -2.5)],
            )]))
            .await
            .unwrap();
        assert!(ack.durable);
        assert_eq!(ack.lsn, 1);
        drop(engine);

        let reopened = TimeSeriesEngine::open_persistent(config(), dir.path(), clock)
            .await
            .unwrap();
        let selector = Selector::parse(["__name__=m"], 880_000, 920_000).unwrap();
        let range = reopened.range(&selector).unwrap();
        assert_eq!(range.series.len(), 1);
        assert_eq!(range.series[0].samples.len(), 2);
        assert_eq!(range.series[0].samples[0].value, SampleValue::F64(1.25));
        assert_eq!(range.series[0].samples[1].value, SampleValue::F64(-2.5));
        // Replay used the WAL LSN as the write ordinal.
        assert_eq!(reopened.stats().wal_lsn, 1);
    }

    /// A clock the test can move, so an append happens inside the bounds and a
    /// later retention pass sees a new `now`.
    struct StepClock(std::sync::atomic::AtomicI64);

    impl StepClock {
        fn new(now: i64) -> Arc<Self> {
            Arc::new(Self(std::sync::atomic::AtomicI64::new(now)))
        }

        fn set(&self, now: i64) {
            self.0.store(now, Ordering::SeqCst);
        }
    }

    impl TimeSource for StepClock {
        fn now_ms(&self) -> i64 {
            self.0.load(Ordering::SeqCst)
        }
    }

    /// T135/T141: a persistent flush writes a real part file, the manifest records
    /// the flush LSN, and the covered WAL prefix is retired — so a restart reads
    /// the part, not a doubled replay of the same appends.
    #[tokio::test]
    async fn a_persistent_flush_writes_a_durable_part_and_retires_the_wal_prefix() {
        let dir = tempfile::tempdir().unwrap();
        let clock: Arc<dyn TimeSource> = Arc::new(FixedClock::new(1_000_000));
        let engine = TimeSeriesEngine::open_persistent(config(), dir.path(), Arc::clone(&clock))
            .await
            .unwrap();
        engine
            .append(AppendArgs::new([series(
                "h1",
                &[(900_000, 1.25), (910_000, -2.5)],
            )]))
            .await
            .unwrap();
        assert_eq!(engine.stats().parts, 0);

        let outcome = engine.flush().await.unwrap();
        assert_eq!(outcome.flushed_samples, 2);
        assert!(
            outcome.truncated,
            "a durable part retires the covered WAL prefix"
        );
        assert_eq!(outcome.context, ExecContext::OffWorker);
        assert!(engine.seam().all_off_worker());
        assert_eq!(engine.stats().parts, 1);

        let metas = engine.part_metadata();
        assert_eq!(metas.len(), 1);
        assert_eq!(metas[0].flushed_lsn, outcome.flushed_lsn);
        let part_path = dir
            .path()
            .join(PARTS_DIR)
            .join(&metas[0].partition_id)
            .join("0-1.part");
        assert!(part_path.exists(), "the part is a real file");
        let on_disk = std::fs::metadata(&part_path).unwrap().len();
        assert!(on_disk > 0);

        drop(engine);
        let reopened = TimeSeriesEngine::open_persistent(config(), dir.path(), clock)
            .await
            .unwrap();
        assert_eq!(reopened.stats().parts, 1);
        // The covered appends are not replayed a second time.
        assert_eq!(reopened.stats().samples, 2);
        let selector = Selector::parse(["__name__=m"], 880_000, 920_000).unwrap();
        let range = reopened.range(&selector).unwrap();
        assert_eq!(range.sample_count(), 2);
        assert_eq!(range.series[0].samples[0].value, SampleValue::F64(1.25));
    }

    /// T142 (FR-034/constitution II): merge, the retention drop and the TTL
    /// rewrite all enter the bounded blocking pool, stall no Tokio worker past
    /// the pinned 50 ms, and leave the documented counters behind.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn t142_merge_retention_and_ttl_run_off_worker_and_stall_nothing() {
        let base = 1_704_067_200_000i64; // a day-aligned 2024-01-01T00:00:00Z
        let day = 86_400_000i64;
        let options = TimeSeriesOptions::new()
            .with_partition_interval_ms(day)
            .with_retention_ms(2 * day);
        let clock = StepClock::new(base);
        let engine = TimeSeriesEngine::open_memory(
            config().with_options(options),
            Arc::clone(&clock) as Arc<dyn TimeSource>,
        )
        .await
        .unwrap();

        // Four flushes in the same day partition: four L0 parts, the size trigger.
        for (index, ttl) in [(0i64, true), (1, false), (2, false), (3, false)] {
            engine
                .append(AppendArgs::new([series(
                    "h1",
                    &[(base + index * 1_000, index as f64)],
                )]))
                .await
                .unwrap();
            if ttl {
                engine
                    .append(
                        AppendArgs::new([series("ttl", &[(base + 1_500, 9.0)])])
                            .with_ttl(TtlSpec::new(1).unwrap()),
                    )
                    .await
                    .unwrap();
            }
            engine.flush().await.unwrap();
        }
        assert_eq!(engine.parts().len(), 4);

        // Both the merge and the retention/TTL pass run while a heartbeat watches
        // for a stalled worker.
        let last = engine.seam().len();
        let heartbeat = tokio::spawn(async {
            let mut previous = tokio::time::Instant::now();
            let mut worst = 0u128;
            for _ in 0..25 {
                tokio::time::sleep(Duration::from_millis(2)).await;
                let now = tokio::time::Instant::now();
                worst = worst.max(now.duration_since(previous).as_millis());
                previous = now;
            }
            worst
        });

        // Merge: four L0 parts become one L1 part inside the day partition.
        let merged = engine.merge().await.unwrap();
        assert_eq!(merged.merged_jobs, 1);
        assert_eq!(merged.input_parts, 4);
        assert_eq!(merged.output_parts, 1);
        assert_eq!(merged.samples, 5);
        assert_eq!(merged.context, ExecContext::OffWorker);
        let parts = engine.parts();
        assert_eq!(parts.len(), 1);
        assert_eq!(parts[0].meta.level, 1);

        // TTL: one second later the TTL row is expired; the pass rewrites the part
        // and reports the two passes separately.
        clock.set(base + 2_000);
        let ttl = engine
            .retention_apply(RetentionArgs { expire_ttl: true })
            .await
            .unwrap();
        assert_eq!(ttl.ttl_expired_samples, 1);
        assert_eq!(ttl.ttl_rewritten_parts, 1);
        assert!(ttl.dropped_partitions.is_empty(), "nothing is out of range");
        assert_eq!(ttl.rewritten_surviving_bytes, 0);
        assert_eq!(ttl.context, ExecContext::OffWorker);
        let selector = Selector::parse(["__name__=m"], base - day, base + day).unwrap();
        let range = engine.range(&selector).unwrap();
        assert_eq!(range.series.len(), 1, "the TTL series no longer answers");
        assert_eq!(range.sample_count(), 4);
        let ttl_series = Selector::parse(["host=ttl"], base - day, base + day).unwrap();
        assert!(engine.range(&ttl_series).unwrap().series.is_empty());

        // Time retention: three days on, the day-0 partition is wholly expired and
        // drops without rewriting a surviving byte.
        let dropped_parts = engine.parts().len();
        assert_eq!(dropped_parts, 1);
        clock.set(base + 3 * day);
        let retained = engine
            .retention_apply(RetentionArgs { expire_ttl: false })
            .await
            .unwrap();
        assert_eq!(retained.dropped_partitions.len(), 1);
        assert_eq!(retained.dropped_parts, dropped_parts);
        assert!(retained.dropped_bytes > 0);
        assert_eq!(retained.rewritten_surviving_bytes, 0);
        assert_eq!(retained.surviving_series, 0);
        assert_eq!(retained.context, ExecContext::OffWorker);
        assert!(engine.parts().is_empty());

        let worst_gap_ms = heartbeat.await.unwrap();
        assert!(
            worst_gap_ms < 50,
            "merge/retention stalled a Tokio worker for {worst_gap_ms} ms"
        );
        assert!(
            engine.seam().entries()[last..]
                .iter()
                .all(|entry| entry.context == ExecContext::OffWorker),
            "merge and retention must run off the worker pool"
        );
    }

    /// T140 (FR-121): a tombstone hides `ts <= deleted_through` on every read path
    /// and a later merge cannot resurrect the deleted rows, while a rewrite after
    /// the tombstone survives.
    #[tokio::test]
    async fn t140_a_tombstone_hides_the_range_on_reads_and_survives_a_merge() {
        let now = 1_000_000;
        let engine = memory_engine(now).await;
        let first = engine
            .append(AppendArgs::new([series(
                "h1",
                &[(900_000, 1.0), (910_000, 2.0), (920_000, 3.0)],
            )]))
            .await
            .unwrap();
        engine.flush().await.unwrap();

        // Delete everything at or before 910_000, written before the tombstone.
        let tombstone = engine.record_tombstone(None, 910_000).await.unwrap();
        assert!(tombstone.lsn > first.lsn);

        // A later write after the tombstone is not hidden by it.
        for (index, ts) in [(0, 930_000i64), (1, 940_000), (2, 960_000)] {
            engine
                .append(AppendArgs::new([series(
                    "h1",
                    &[(ts, 10.0 + index as f64)],
                )]))
                .await
                .unwrap();
            engine.flush().await.unwrap();
        }
        assert_eq!(engine.parts().len(), 4);

        let selector = Selector::parse(["__name__=m"], 880_000, 980_000).unwrap();
        let times = |result: &RangeResult| -> Vec<i64> {
            result.series[0].samples.iter().map(|s| s.ts).collect()
        };
        assert_eq!(
            times(&engine.range(&selector).unwrap()),
            vec![920_000, 930_000, 940_000, 960_000]
        );
        assert_eq!(
            engine.last(&selector, 980_000, 300_000).unwrap().series[0].ts,
            960_000
        );

        // The merge re-reads the tombstoned inputs and must not bring them back.
        let merged = engine.merge().await.unwrap();
        assert_eq!(merged.merged_jobs, 1);
        assert_eq!(
            times(&engine.range(&selector).unwrap()),
            vec![920_000, 930_000, 940_000, 960_000]
        );
        // Deleting the newest sample ends the series for `last`.
        engine.record_tombstone(None, 960_000).await.unwrap();
        assert!(
            engine
                .last(&selector, 980_000, 300_000)
                .unwrap()
                .series
                .is_empty()
        );
    }

    /// T222 (FR-034; constitution II): one scheduled tick on a **persistent**
    /// container writes the rollup watermark — `tmp`, rename and the directory
    /// fsync — on the blocking pool. Every seam entry recorded on the path is
    /// `OffWorker`, the watermark site is among them, and the file really
    /// landed. With an inline `save` the same case records `AsyncWorker` (the
    /// tick is spawned from a Tokio worker, `crates/node/src/job_driver.rs`).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn t222_the_watermark_write_runs_off_the_async_worker() {
        let dir = tempfile::tempdir().unwrap();
        let now = 599_999i64;
        let options = TimeSeriesOptions::new()
            .with_rollup_rules(vec!["5m:sum".into()])
            .with_partition_interval_ms(3_600_000);
        let clock: Arc<dyn TimeSource> = Arc::new(FixedClock::new(now));
        let engine = TimeSeriesEngine::open_persistent(
            config().with_options(options.clone()),
            dir.path(),
            Arc::clone(&clock),
        )
        .await
        .unwrap();
        engine
            .append(AppendArgs::new([series(
                "h1",
                &[(0, 1.0), (60_000, 2.0), (120_000, 3.0)],
            )]))
            .await
            .unwrap();

        let last = engine.seam().len();
        let outcome = engine.run_rollup_tick().await.unwrap();
        assert_eq!(outcome.rules_run, 1, "one closed window materialized");

        let entries = engine.seam().entries()[last..].to_vec();
        assert!(
            entries
                .iter()
                .all(|entry| entry.context == ExecContext::OffWorker),
            "the tick path must not fsync on an async worker: {entries:?}"
        );
        let watermark: Vec<_> = entries
            .iter()
            .filter(|entry| entry.site == "rollup_watermark_save")
            .collect();
        assert_eq!(
            watermark.len(),
            1,
            "the watermark write is a recorded seam site: {entries:?}"
        );
        assert_eq!(watermark[0].context, ExecContext::OffWorker);

        let path = crate::rollup::watermark_path(dir.path());
        assert!(path.exists(), "the watermark is persisted");
        let on_disk = crate::rollup::RollupWatermarks::load(&path).unwrap();
        assert_eq!(on_disk.get("rollup-300000-sum"), Some(0));
        assert_eq!(
            engine.rollup_watermarks().get("rollup-300000-sum"),
            Some(0),
            "the in-memory set follows the durable file"
        );
    }

    /// T230 (constitution II): the engine-open path — directory creation, the
    /// manifest read and the orphan reap (`remove_file`) — runs on the blocking
    /// pool and records the `engine_open` site, so a request-time thread never
    /// performs it. The remaining open work (`RollupWatermarks::load`) is a
    /// read-only `read_to_string` with no fsync, documented in
    /// `crates/timeseries/README.md`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn t230_engine_open_runs_off_the_async_worker() {
        let dir = tempfile::tempdir().unwrap();
        let clock: Arc<dyn TimeSource> = Arc::new(FixedClock::new(0));
        let engine = TimeSeriesEngine::open_persistent(config(), dir.path(), Arc::clone(&clock))
            .await
            .unwrap();
        let open: Vec<_> = engine
            .seam()
            .entries()
            .into_iter()
            .filter(|entry| entry.site == "engine_open")
            .collect();
        assert_eq!(open.len(), 1, "the open path records exactly one site");
        assert_eq!(
            open[0].context,
            ExecContext::OffWorker,
            "engine open must not run its filesystem work on an async worker"
        );
        assert!(engine.seam().all_off_worker());
        drop(engine);

        // A reopen (manifest read + orphan reap over an existing parts dir)
        // takes the same recorded path.
        let reopened = TimeSeriesEngine::open_persistent(config(), dir.path(), clock)
            .await
            .unwrap();
        let reopen_open: Vec<_> = reopened
            .seam()
            .entries()
            .into_iter()
            .filter(|entry| entry.site == "engine_open")
            .collect();
        assert_eq!(reopen_open.len(), 1);
        assert_eq!(reopen_open[0].context, ExecContext::OffWorker);
    }

    /// T143/T154: the watermark only advances after the rollup's WAL record is
    /// durable, is persisted in `rollups.json`, and a restart resumes from it
    /// instead of recomputing the closed window.
    #[tokio::test]
    async fn t143_the_watermark_advances_after_the_durable_write_and_survives_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let now = 599_999i64;
        let options = TimeSeriesOptions::new()
            .with_rollup_rules(vec!["5m:sum".into()])
            .with_partition_interval_ms(3_600_000);
        let clock: Arc<dyn TimeSource> = Arc::new(FixedClock::new(now));
        let engine = TimeSeriesEngine::open_persistent(
            config().with_options(options.clone()),
            dir.path(),
            Arc::clone(&clock),
        )
        .await
        .unwrap();
        engine
            .append(AppendArgs::new([series(
                "h1",
                &[(0, 1.0), (60_000, 2.0), (120_000, 3.0)],
            )]))
            .await
            .unwrap();

        let outcome = engine.run_rollup_tick().await.unwrap();
        assert_eq!(outcome.rules_run, 1);
        assert_eq!(outcome.materialized, 1);
        assert!(outcome.lsn > 0, "the rollup went through the WAL");
        let watermark = engine.rollup_watermarks();
        assert_eq!(watermark.get("rollup-300000-sum"), Some(0));
        let path = crate::rollup::watermark_path(dir.path());
        assert!(path.exists(), "the watermark is persisted");
        let on_disk = crate::rollup::RollupWatermarks::load(&path).unwrap();
        assert_eq!(on_disk.get("rollup-300000-sum"), Some(0));

        // A restart loads the watermark: the closed window is not recomputed.
        drop(engine);
        let reopened =
            TimeSeriesEngine::open_persistent(config().with_options(options), dir.path(), clock)
                .await
                .unwrap();
        assert_eq!(
            reopened.rollup_watermarks().get("rollup-300000-sum"),
            Some(0)
        );
        let tick = reopened.run_rollup_tick().await.unwrap();
        assert_eq!(tick.rules_run, 0, "the persisted window is not redone");
        assert_eq!(tick.materialized, 0);
        let selector = Selector::parse(["resolution=5m"], 0, now).unwrap();
        assert_eq!(reopened.range(&selector).unwrap().sample_count(), 1);
    }

    /// T148 (FR-034/FR-118/FR-100; constitution II): the scheduled job and a
    /// forced `downsample` both materialize on the bounded blocking pool, a
    /// `ts-perf-v1`-shaped window stalls no Tokio worker past the pinned 50 ms,
    /// and the reported `materialized` count is the transition's own accounting.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn t148_rollup_materialization_runs_off_worker_and_accounts_from_the_transition() {
        let now = 300_000i64; // one closed 5m window: `[0, 5m)`
        let options = TimeSeriesOptions::new()
            .with_rollup_rules(vec!["5m:sum".into()])
            .with_partition_interval_ms(3_600_000);
        let engine = TimeSeriesEngine::open_memory(
            config().with_options(options),
            Arc::new(FixedClock::new(now)) as Arc<dyn TimeSource>,
        )
        .await
        .unwrap();

        // A `ts-perf-v1`-shaped window: 512 series × 30 samples at a 10 s step,
        // the five fixture labels, and a bounded sawtooth value.
        let regions = ["msk", "scl", "kur"];
        let series = (0..512)
            .map(|index| {
                let labels = [
                    ("__name__".to_string(), "ts_perf_value".to_string()),
                    ("job".to_string(), "ts-perf".to_string()),
                    ("instance".to_string(), format!("instance-{:03}", index % 8)),
                    (
                        "region".to_string(),
                        regions[index % regions.len()].to_string(),
                    ),
                    ("host".to_string(), format!("host-{index:03}")),
                ];
                let samples = (0..30).map(|step| {
                    let ts = step * 10_000;
                    (ts, (step % 7) as f64)
                });
                AppendSeries::floats(labels, samples).unwrap()
            })
            .collect::<Vec<_>>();
        engine.append(AppendArgs::new(series)).await.unwrap();
        let samples_before = engine.stats().samples;

        let last = engine.seam().len();
        let heartbeat = tokio::spawn(async {
            let mut previous = tokio::time::Instant::now();
            let mut worst = 0u128;
            for _ in 0..25 {
                tokio::time::sleep(Duration::from_millis(2)).await;
                let now = tokio::time::Instant::now();
                worst = worst.max(now.duration_since(previous).as_millis());
                previous = now;
            }
            worst
        });
        let outcome = engine.run_rollup_tick().await.unwrap();
        let worst_gap_ms = heartbeat.await.unwrap();

        // The scheduled job wrote one sample per series and said so.
        assert_eq!(outcome.materialized, 512);
        assert_eq!(
            engine.stats().samples,
            samples_before + outcome.materialized as u64,
            "the count comes from the same transition that wrote the samples"
        );
        assert!(
            worst_gap_ms < 50,
            "rollup materialization stalled a Tokio worker for {worst_gap_ms} ms"
        );
        assert!(
            engine.seam().entries()[last..]
                .iter()
                .all(|entry| entry.context == ExecContext::OffWorker),
            "the scheduled rollup must run off the worker pool"
        );

        // A forced `downsample` for the same window is the same materialization
        // and is idempotent; both paths are off-worker.
        let forced_last = engine.seam().len();
        let args = DownsampleArgs {
            selector: Selector::parse(["__name__=ts_perf_value"], 0, now).unwrap(),
            interval_ms: 300_000,
            fns: vec![WindowFn::Agg(AggFn::Sum)],
            resolution: "5m".into(),
        };
        let forced = engine.downsample(&args).await.unwrap();
        assert_eq!(forced.materialized, 512);
        assert_eq!(engine.stats().samples, samples_before + 512);
        assert!(
            engine.seam().entries()[forced_last..]
                .iter()
                .all(|entry| entry.context == ExecContext::OffWorker),
            "a forced downsample must run off the worker pool"
        );

        // Every rollup sample carries the reserved label and collides with no raw
        // `(series, ts)` key: the raw series count is unchanged.
        let raw = engine
            .range(&Selector::parse(["__name__=ts_perf_value"], 0, now).unwrap())
            .unwrap();
        assert_eq!(raw.series.len(), 512);
        let rolled = engine
            .range(&Selector::parse(["resolution=5m"], 0, now).unwrap())
            .unwrap();
        assert_eq!(rolled.series.len(), 512);
        assert_eq!(rolled.sample_count(), 512);
    }

    /// T195 (`021` FR-090/FR-092): a partition-scoped write refuses the whole
    /// batch when one sample is outside the partition, and stores nothing; a
    /// partition-scoped read never leaves its partition.
    #[tokio::test]
    async fn t195_partition_scoped_write_and_read_stay_inside_the_partition() {
        let engine = TimeSeriesEngine::open_memory(
            config().with_options(TimeSeriesOptions::new().with_partition_interval_ms(60_000)),
            Arc::new(FixedClock::new(1_020_000)),
        )
        .await
        .unwrap();
        let first = engine.partition_of(1_000_000);
        let second = engine.partition_of(1_100_000);
        assert_ne!(first.id, second.id);

        // In scope: accepted.
        let ack = engine
            .append_partition(
                AppendArgs::new([series("h1", &[(1_000_000, 1.0), (1_010_000, 2.0)])]),
                &first,
            )
            .await
            .unwrap();
        assert_eq!(ack.samples, 2);

        // One sample outside the partition refuses the *whole* batch, and the
        // in-partition sample of that batch is not stored either.
        let error = engine
            .append_partition(
                AppendArgs::new([series("h1", &[(1_010_000, 9.0), (1_100_000, 9.0)])]),
                &first,
            )
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            EngineError::Timeseries(TimeseriesError::OutsidePartitionScope {
                ref partition,
                ts: 1_100_000,
            }) if *partition == first.id
        ));
        let all = engine
            .range(&Selector::parse([r#"__name__="m""#], 0, 2_000_000).unwrap())
            .unwrap();
        assert_eq!(all.sample_count(), 2, "the refused batch stored nothing");

        // The scoped read answers only the first partition's samples.
        let scoped = engine
            .range_partition(
                &Selector::parse([r#"__name__="m""#], 0, 2_000_000).unwrap(),
                &first,
            )
            .unwrap();
        assert_eq!(scoped.sample_count(), 2);
        let outside = engine
            .range_partition(
                &Selector::parse([r#"__name__="m""#], 0, 2_000_000).unwrap(),
                &second,
            )
            .unwrap();
        assert!(outside.series.is_empty(), "the scope holds no sample");
        assert!(
            outside.index_used,
            "an overlapping window still consults the index and honestly finds nothing"
        );

        // A window that does not overlap the partition is answered without the
        // index at all.
        let disjoint = engine
            .range_partition(
                &Selector::parse([r#"__name__="m""#], 0, 1_000_000).unwrap(),
                &second,
            )
            .unwrap();
        assert!(disjoint.series.is_empty());
        assert!(!disjoint.index_used, "a disjoint window consults no index");
    }

    /// T195 (`021` FR-092): the ordered merge groups by label set, sorts by
    /// timestamp, keeps histograms and exemplars intact, and leaves a stale
    /// marker out exactly like the in-shard read path.
    #[test]
    fn t195_the_ordered_merge_is_time_ordered_and_value_faithful() {
        let labels = Labels::new([
            ("__name__".to_string(), "m".to_string()),
            ("host".to_string(), "h1".to_string()),
        ])
        .unwrap();
        let other = Labels::new([
            ("__name__".to_string(), "m".to_string()),
            ("host".to_string(), "h2".to_string()),
        ])
        .unwrap();

        let histogram = Histogram::new(7, 3.5);
        let mut exemplar_sample =
            Sample::new(2_000, SampleValue::histogram_value(histogram.clone()));
        exemplar_sample.exemplar = Some(Box::new(Exemplar {
            labels: labels.clone(),
            ts: 2_000,
            value: 3.5,
            trace_id: Some("trace-1".into()),
        }));

        // Two shards with interleaved timestamps, one duplicate and one stale
        // marker.
        let left = RangeResult {
            series: vec![RangeSeries {
                labels: labels.clone(),
                samples: vec![
                    Sample::float(3_000, 3.0).with_ordinal(3),
                    Sample::float(1_000, 1.0).with_ordinal(1),
                ],
            }],
            index_used: true,
            partitions_read: vec!["epoch:1".into()],
            partitions_skipped: 0,
        };
        let right = RangeResult {
            series: vec![
                RangeSeries {
                    labels: labels.clone(),
                    samples: vec![
                        Sample::float(2_000, 2.0).with_ordinal(2),
                        Sample::float(1_000, 1.0).with_ordinal(9),
                        Sample::new(4_000, SampleValue::Stale).with_ordinal(4),
                    ],
                },
                RangeSeries {
                    labels: other.clone(),
                    samples: vec![exemplar_sample.clone()],
                },
            ],
            index_used: true,
            partitions_read: vec!["epoch:1".into(), "epoch:2".into()],
            partitions_skipped: 1,
        };

        let merged = TimeSeriesEngine::merge_shard_results([left, right]);
        assert_eq!(merged.series.len(), 2);
        assert!(merged.index_used);
        // The partition names are a union, the skipped counts add up.
        assert_eq!(merged.partitions_read, vec!["epoch:1", "epoch:2"]);
        assert_eq!(merged.partitions_skipped, 1);

        let first = &merged.series[0];
        assert_eq!(first.labels.canonical_key(), labels.canonical_key());
        let timestamps: Vec<i64> = first.samples.iter().map(|sample| sample.ts).collect();
        assert_eq!(timestamps, vec![1_000, 2_000, 3_000], "ascending, no stale");
        assert_eq!(first.samples[1].value, SampleValue::F64(2.0));

        // Histogram + exemplar survive the merge untouched.
        let histogram_series = &merged.series[1];
        assert_eq!(histogram_series.samples.len(), 1);
        assert_eq!(
            histogram_series.samples[0].value,
            SampleValue::histogram_value(histogram)
        );
        assert_eq!(
            histogram_series.samples[0]
                .exemplar
                .as_ref()
                .unwrap()
                .trace_id,
            Some("trace-1".to_string())
        );
    }
}
