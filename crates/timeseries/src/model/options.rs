//! Engine-owned container options (`021` FR-022/FR-036; data-model §1.1; R3).
//!
//! The baseline `ContainerSchema` carries fields only, so every other knob lives
//! here, is persisted in `meta.json`, and is **reported with default-vs-explicit
//! provenance** by the container description. A `TimeSeriesOptions` is never a
//! `ContainerDefinition` field.

use std::collections::{BTreeMap, BTreeSet};

use spacestorage_types::{ContainerSchema, ValueDomain};

use crate::error::TimeseriesError;

/// Default time partition interval: `1d` (`021` R25).
pub const DEFAULT_PARTITION_INTERVAL_MS: i64 = 86_400_000;
/// Default retention: `30d`.
pub const DEFAULT_RETENTION_MS: i64 = 30 * 86_400_000;
/// Default `hybrid.window`: `7d` (FR-036).
pub const DEFAULT_HYBRID_WINDOW_MS: i64 = 7 * 86_400_000;
/// Default future write bound: `10m` (FR-120).
pub const DEFAULT_MAX_FUTURE_SKEW_MS: i64 = 600_000;
/// Default out-of-order window: `1h` (FR-053).
pub const DEFAULT_OUT_OF_ORDER_WINDOW_MS: i64 = 3_600_000;
/// Default instant-query lookback: `5m` (FR-119).
pub const DEFAULT_LOOKBACK_MS: i64 = 300_000;
/// Default reserved rollup label name (FR-118).
pub const DEFAULT_RESOLUTION_LABEL: &str = "resolution";
/// Default compression codec (FR-041).
pub const DEFAULT_COMPRESSION_CODEC: &str = "zstd";
/// Default compression level (`zstd` levels 1–11, default 3).
pub const DEFAULT_COMPRESSION_LEVEL: u8 = 3;
/// Default memtable flush threshold.
pub const DEFAULT_MEMTABLE_THRESHOLD_BYTES: u64 = 64 * 1024 * 1024;
/// The storage layout `timeseries`/`timeseries_segment` default to (FR-002).
pub const DEFAULT_LAYOUT: Layout = Layout::MergeTree;

/// The two layouts are policies over one primitives set (`021` R3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Layout {
    /// Time-partitioned, `ORDER BY (series, ts)`, whole-partition drop — the
    /// default registered through the `003` extension path (FR-002).
    MergeTree,
    /// The baseline `003` size-tiered layout, still selectable.
    LsmTree,
}

impl Layout {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::MergeTree => "mergetree",
            Self::LsmTree => "lsm_tree",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "mergetree" => Some(Self::MergeTree),
            "lsm_tree" | "lsm" => Some(Self::LsmTree),
            _ => None,
        }
    }
}

/// The duplicate `(series, ts)` resolution rule (FR-052).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DedupRule {
    LastWriteWins,
    FirstWriteWins,
    RejectNewer,
}

impl DedupRule {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::LastWriteWins => "last_write_wins",
            Self::FirstWriteWins => "first_write_wins",
            Self::RejectNewer => "reject_newer",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "last_write_wins" => Some(Self::LastWriteWins),
            "first_write_wins" => Some(Self::FirstWriteWins),
            "reject_newer" => Some(Self::RejectNewer),
            _ => None,
        }
    }
}

/// What to do with a sample older than the newest one in its series (FR-053).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutOfOrderPolicy {
    Accept,
    Reject,
}

impl OutOfOrderPolicy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Accept => "accept",
            Self::Reject => "reject",
        }
    }
}

/// Dedup option block: enabled flag plus the winner rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DedupOptions {
    pub enabled: bool,
    pub rule: DedupRule,
}

impl Default for DedupOptions {
    fn default() -> Self {
        Self {
            enabled: true,
            rule: DedupRule::LastWriteWins,
        }
    }
}

/// Out-of-order option block: bounded window plus the policy inside it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutOfOrderOptions {
    pub window_ms: i64,
    pub policy: OutOfOrderPolicy,
}

impl Default for OutOfOrderOptions {
    fn default() -> Self {
        Self {
            window_ms: DEFAULT_OUT_OF_ORDER_WINDOW_MS,
            policy: OutOfOrderPolicy::Accept,
        }
    }
}

/// Staleness option block (FR-119).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StalenessOptions {
    pub honor_markers: bool,
}

impl Default for StalenessOptions {
    fn default() -> Self {
        Self {
            honor_markers: true,
        }
    }
}

/// Compression codec plus level (FR-041).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Compression {
    pub codec: String,
    pub level: u8,
}

impl Default for Compression {
    fn default() -> Self {
        Self {
            codec: DEFAULT_COMPRESSION_CODEC.to_string(),
            level: DEFAULT_COMPRESSION_LEVEL,
        }
    }
}

/// The `003` `partition_clustering` key, carried here because `ContainerSchema`
/// has only fields (FR-022).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PartitionKey {
    pub kind: String,
    pub partition: Vec<String>,
    pub clustering: Vec<(String, String)>,
}

impl Default for PartitionKey {
    fn default() -> Self {
        Self {
            kind: "partition_clustering".to_string(),
            partition: Vec::new(),
            clustering: vec![("ts".to_string(), "asc".to_string())],
        }
    }
}

/// Whether an option value came from the documented default or was set
/// explicitly (`021` FR-022 — the description reports both).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Provenance {
    Default,
    Explicit,
}

impl Provenance {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Explicit => "explicit",
        }
    }
}

/// One reported option: its stable name, its rendered value and its provenance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OptionReport {
    pub name: &'static str,
    pub value: String,
    pub provenance: Provenance,
}

/// Every option the description reports, in a stable order (`021` data-model
/// §1.1). T035 asserts the description covers all of them.
pub const OPTION_NAMES: &[&str] = &[
    "partition_key",
    "layout",
    "partition_interval",
    "retention",
    "encodings",
    "compression",
    "memtable_threshold",
    "max_future_skew",
    "dedup",
    "out_of_order",
    "lookback",
    "staleness",
    "rollups",
    "resolution_label",
    "exemplars",
    "hybrid_window",
];

/// Render a millisecond duration in the compact form the contracts use
/// (`1d`, `30d`, `10m`, `5m`, `1h`, `90s`, `1500ms`).
pub fn render_duration(ms: i64) -> String {
    const SECOND: i64 = 1_000;
    const MINUTE: i64 = 60 * SECOND;
    const HOUR: i64 = 60 * MINUTE;
    const DAY: i64 = 24 * HOUR;
    if ms % DAY == 0 {
        format!("{}d", ms / DAY)
    } else if ms % HOUR == 0 {
        format!("{}h", ms / HOUR)
    } else if ms % MINUTE == 0 {
        format!("{}m", ms / MINUTE)
    } else if ms % SECOND == 0 {
        format!("{}s", ms / SECOND)
    } else {
        format!("{ms}ms")
    }
}

/// Parse the compact duration form back to milliseconds — the inverse of
/// [`render_duration`], extended to compound groups (`1h30m`).
///
/// A malformed duration is refused naming the text and the reason, never
/// silently read as zero (`021` contracts/timeseries-operations §2).
pub fn parse_duration_ms(text: &str) -> Result<i64, TimeseriesError> {
    let text = text.trim();
    if text.is_empty() {
        return Err(TimeseriesError::UnsupportedWindow {
            window: "<empty>".into(),
            supported: "a duration such as `5m`, `1h30m`, `1500ms`".into(),
        });
    }
    let bytes = text.as_bytes();
    let mut index = 0usize;
    let mut total: i64 = 0;
    let mut groups = 0usize;
    while index < bytes.len() {
        let digits_start = index;
        while index < bytes.len() && bytes[index].is_ascii_digit() {
            index += 1;
        }
        if digits_start == index {
            return Err(TimeseriesError::UnsupportedWindow {
                window: text.to_string(),
                supported: "a duration such as `5m`, `1h30m`, `1500ms`".into(),
            });
        }
        let amount: i64 =
            text[digits_start..index]
                .parse()
                .map_err(|_| TimeseriesError::UnsupportedWindow {
                    window: text.to_string(),
                    supported: "a duration with an integer amount".into(),
                })?;
        let unit_start = index;
        while index < bytes.len() && bytes[index].is_ascii_alphabetic() {
            index += 1;
        }
        let factor: i64 = match &text[unit_start..index] {
            "ms" => 1,
            "s" => 1_000,
            "m" => 60_000,
            "h" => 3_600_000,
            "d" => 86_400_000,
            "w" => 604_800_000,
            "y" => 31_536_000_000,
            other => {
                return Err(TimeseriesError::UnsupportedWindow {
                    window: format!("{amount}{other}"),
                    supported: "units ms, s, m, h, d, w, y".into(),
                });
            }
        };
        total = total.saturating_add(amount.saturating_mul(factor));
        groups += 1;
    }
    if groups == 0 {
        return Err(TimeseriesError::UnsupportedWindow {
            window: text.to_string(),
            supported: "a duration such as `5m`".into(),
        });
    }
    Ok(total)
}

/// A CQL-style per-row TTL (`USING TTL <seconds>`) at the engine boundary
/// (`021` FR-054).
///
/// The CQL surface itself is Phase 10; this type is the typed argument that
/// surface, the Prometheus write path and a direct caller share, so a TTL is
/// never a loose integer. Expiry is absolute and computed from the write instant,
/// exactly like Cassandra: a sample written now with a one-hour TTL expires an
/// hour from now, regardless of its sample timestamp.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TtlSpec {
    pub seconds: i64,
}

impl TtlSpec {
    /// Build a TTL. Zero or negative seconds would already be expired, so they
    /// are refused rather than silently stored.
    pub fn new(seconds: i64) -> Result<Self, TimeseriesError> {
        if seconds <= 0 {
            return Err(TimeseriesError::UnsupportedWindow {
                window: format!("ttl={seconds}s"),
                supported: "ttl > 0 seconds".into(),
            });
        }
        Ok(Self { seconds })
    }

    /// The absolute expiry for a write at `now_ms`.
    pub fn expires_at(&self, now_ms: i64) -> i64 {
        now_ms.saturating_add(self.seconds.saturating_mul(1_000))
    }
}

/// The engine-owned option set for one time-series container (`021` FR-022).
///
/// Fields are public so the engine can read them cheaply; mutation goes through
/// the `with_*` builders so provenance stays truthful.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TimeSeriesOptions {
    pub partition_key: PartitionKey,
    pub layout: Layout,
    pub partition_interval_ms: i64,
    pub retention_ms: i64,
    pub encodings: BTreeMap<String, String>,
    pub compression: Compression,
    pub memtable_threshold_bytes: u64,
    pub max_future_skew_ms: i64,
    pub dedup: DedupOptions,
    pub out_of_order: OutOfOrderOptions,
    pub lookback_ms: i64,
    pub staleness: StalenessOptions,
    pub rollups: Vec<String>,
    pub resolution_label: String,
    pub exemplars: bool,
    pub hybrid_window_ms: i64,
    explicit: BTreeSet<&'static str>,
}

impl Default for TimeSeriesOptions {
    fn default() -> Self {
        Self {
            partition_key: PartitionKey::default(),
            layout: DEFAULT_LAYOUT,
            partition_interval_ms: DEFAULT_PARTITION_INTERVAL_MS,
            retention_ms: DEFAULT_RETENTION_MS,
            encodings: BTreeMap::new(),
            compression: Compression::default(),
            memtable_threshold_bytes: DEFAULT_MEMTABLE_THRESHOLD_BYTES,
            max_future_skew_ms: DEFAULT_MAX_FUTURE_SKEW_MS,
            dedup: DedupOptions::default(),
            out_of_order: OutOfOrderOptions::default(),
            lookback_ms: DEFAULT_LOOKBACK_MS,
            staleness: StalenessOptions::default(),
            rollups: Vec::new(),
            resolution_label: DEFAULT_RESOLUTION_LABEL.to_string(),
            exemplars: false,
            hybrid_window_ms: DEFAULT_HYBRID_WINDOW_MS,
            explicit: BTreeSet::new(),
        }
    }
}

impl TimeSeriesOptions {
    pub fn new() -> Self {
        Self::default()
    }

    fn mark(mut self, name: &'static str) -> Self {
        self.explicit.insert(name);
        self
    }

    pub fn with_layout(mut self, layout: Layout) -> Self {
        self.layout = layout;
        self.mark("layout")
    }

    pub fn with_partition_interval_ms(mut self, ms: i64) -> Self {
        self.partition_interval_ms = ms;
        self.mark("partition_interval")
    }

    pub fn with_retention_ms(mut self, ms: i64) -> Self {
        self.retention_ms = ms;
        self.mark("retention")
    }

    pub fn with_field_encoding(mut self, field: &str, encoding: &str) -> Self {
        self.encodings
            .insert(field.to_string(), encoding.to_string());
        self.mark("encodings")
    }

    pub fn with_compression(mut self, codec: &str, level: u8) -> Self {
        self.compression = Compression {
            codec: codec.to_string(),
            level,
        };
        self.mark("compression")
    }

    pub fn with_memtable_threshold_bytes(mut self, bytes: u64) -> Self {
        self.memtable_threshold_bytes = bytes;
        self.mark("memtable_threshold")
    }

    pub fn with_max_future_skew_ms(mut self, ms: i64) -> Self {
        self.max_future_skew_ms = ms;
        self.mark("max_future_skew")
    }

    pub fn with_dedup(mut self, enabled: bool, rule: DedupRule) -> Self {
        self.dedup = DedupOptions { enabled, rule };
        self.mark("dedup")
    }

    pub fn with_out_of_order(mut self, window_ms: i64, policy: OutOfOrderPolicy) -> Self {
        self.out_of_order = OutOfOrderOptions { window_ms, policy };
        self.mark("out_of_order")
    }

    pub fn with_lookback_ms(mut self, ms: i64) -> Self {
        self.lookback_ms = ms;
        self.mark("lookback")
    }

    pub fn with_staleness(mut self, honor_markers: bool) -> Self {
        self.staleness = StalenessOptions { honor_markers };
        self.mark("staleness")
    }

    pub fn with_rollup_rules(mut self, rules: Vec<String>) -> Self {
        self.rollups = rules;
        self.mark("rollups")
    }

    pub fn with_resolution_label(mut self, label: &str) -> Self {
        self.resolution_label = label.to_string();
        self.mark("resolution_label")
    }

    pub fn with_exemplars(mut self, enabled: bool) -> Self {
        self.exemplars = enabled;
        self.mark("exemplars")
    }

    pub fn with_hybrid_window_ms(mut self, ms: i64) -> Self {
        self.hybrid_window_ms = ms;
        self.mark("hybrid_window")
    }

    /// Whether an option was set explicitly or left at its documented default.
    pub fn provenance(&self, name: &str) -> Provenance {
        if self.explicit.iter().any(|explicit| *explicit == name) {
            Provenance::Explicit
        } else {
            Provenance::Default
        }
    }

    /// The effective encoding of one schema field: explicit when set, otherwise
    /// the documented default for the field's domain.
    pub fn encoding_for(&self, field: &str, domain: ValueDomain) -> String {
        self.encodings
            .get(field)
            .cloned()
            .unwrap_or_else(|| default_encoding(domain).to_string())
    }

    /// Every option with its rendered value and provenance (`021` FR-022).
    pub fn describe(&self, schema: &ContainerSchema) -> Vec<OptionReport> {
        let encodings = schema
            .fields
            .iter()
            .map(|field| {
                format!(
                    "{}={}",
                    field.name,
                    self.encoding_for(&field.name, field.domain.clone())
                )
            })
            .collect::<Vec<_>>()
            .join(",");
        let mut reports = vec![
            OptionReport {
                name: "partition_key",
                value: format!(
                    "{}(partition=[{}], clustering=[{}])",
                    self.partition_key.kind,
                    self.partition_key.partition.join(","),
                    self.partition_key
                        .clustering
                        .iter()
                        .map(|(field, order)| format!("{field} {order}"))
                        .collect::<Vec<_>>()
                        .join(",")
                ),
                provenance: self.provenance("partition_key"),
            },
            OptionReport {
                name: "layout",
                value: self.layout.as_str().to_string(),
                provenance: self.provenance("layout"),
            },
            OptionReport {
                name: "partition_interval",
                value: render_duration(self.partition_interval_ms),
                provenance: self.provenance("partition_interval"),
            },
            OptionReport {
                name: "retention",
                value: render_duration(self.retention_ms),
                provenance: self.provenance("retention"),
            },
            OptionReport {
                name: "encodings",
                value: encodings,
                provenance: self.provenance("encodings"),
            },
            OptionReport {
                name: "compression",
                value: format!("{}:{}", self.compression.codec, self.compression.level),
                provenance: self.provenance("compression"),
            },
            OptionReport {
                name: "memtable_threshold",
                value: self.memtable_threshold_bytes.to_string(),
                provenance: self.provenance("memtable_threshold"),
            },
            OptionReport {
                name: "max_future_skew",
                value: render_duration(self.max_future_skew_ms),
                provenance: self.provenance("max_future_skew"),
            },
            OptionReport {
                name: "dedup",
                value: format!(
                    "{},{}",
                    if self.dedup.enabled {
                        "enabled"
                    } else {
                        "disabled"
                    },
                    self.dedup.rule.as_str()
                ),
                provenance: self.provenance("dedup"),
            },
            OptionReport {
                name: "out_of_order",
                value: format!(
                    "window={},policy={}",
                    render_duration(self.out_of_order.window_ms),
                    self.out_of_order.policy.as_str()
                ),
                provenance: self.provenance("out_of_order"),
            },
            OptionReport {
                name: "lookback",
                value: render_duration(self.lookback_ms),
                provenance: self.provenance("lookback"),
            },
            OptionReport {
                name: "staleness",
                value: format!("honor_markers={}", self.staleness.honor_markers),
                provenance: self.provenance("staleness"),
            },
            OptionReport {
                name: "rollups",
                value: self.rollups.len().to_string(),
                provenance: self.provenance("rollups"),
            },
            OptionReport {
                name: "resolution_label",
                value: self.resolution_label.clone(),
                provenance: self.provenance("resolution_label"),
            },
            OptionReport {
                name: "exemplars",
                value: self.exemplars.to_string(),
                provenance: self.provenance("exemplars"),
            },
            OptionReport {
                name: "hybrid_window",
                value: render_duration(self.hybrid_window_ms),
                provenance: self.provenance("hybrid_window"),
            },
        ];
        reports.sort_by_key(|report| {
            OPTION_NAMES
                .iter()
                .position(|name| *name == report.name)
                .unwrap_or(usize::MAX)
        });
        reports
    }

    /// Validate the option set against the container schema (`021` FR-022/
    /// FR-036/FR-118).
    pub fn validate(&self, schema: &ContainerSchema) -> Result<(), TimeseriesError> {
        if self.partition_interval_ms <= 0 {
            return Err(TimeseriesError::UnsupportedWindow {
                window: format!("partition_interval={}ms", self.partition_interval_ms),
                supported: "partition_interval > 0".into(),
            });
        }
        if self.retention_ms < self.partition_interval_ms {
            return Err(TimeseriesError::UnsupportedWindow {
                window: format!("retention={}ms", self.retention_ms),
                supported: format!(
                    "retention >= partition_interval ({}ms)",
                    self.partition_interval_ms
                ),
            });
        }
        if self.max_future_skew_ms < 0 {
            return Err(TimeseriesError::UnsupportedWindow {
                window: format!("max_future_skew={}ms", self.max_future_skew_ms),
                supported: "max_future_skew >= 0".into(),
            });
        }
        if self.lookback_ms <= 0 {
            return Err(TimeseriesError::UnsupportedWindow {
                window: format!("lookback={}ms", self.lookback_ms),
                supported: "lookback > 0".into(),
            });
        }
        if self.out_of_order.window_ms < 0 {
            return Err(TimeseriesError::UnsupportedWindow {
                window: format!("out_of_order.window={}ms", self.out_of_order.window_ms),
                supported: "out_of_order.window >= 0".into(),
            });
        }
        let codecs = ["none", "snappy", "zstd", "lz4"];
        if !codecs.contains(&self.compression.codec.as_str()) {
            return Err(TimeseriesError::EncodingNotApplicable {
                encoding: self.compression.codec.clone(),
                data_kind: "block".into(),
                applicable: codecs.join(","),
            });
        }
        if self.compression.codec == "zstd" && !(1..=11).contains(&self.compression.level) {
            return Err(TimeseriesError::EncodingNotApplicable {
                encoding: format!("zstd:{}", self.compression.level),
                data_kind: "block".into(),
                applicable: "zstd levels 1..=11".into(),
            });
        }
        // The rollup resolution label is reserved, so a schema field carrying it
        // is refused at definition time (FR-118).
        if let Some(field) = schema
            .fields
            .iter()
            .find(|field| field.name == self.resolution_label)
        {
            return Err(TimeseriesError::RollupResolutionConflict {
                label: self.resolution_label.clone(),
                resolution: field.name.clone(),
            });
        }
        Ok(())
    }

    /// A layout change on a non-empty container is refused in place and points at
    /// the `010` transform (`021` FR-036; `003`).
    pub fn refuse_layout_change(
        &self,
        next: &Layout,
        non_empty: bool,
    ) -> Result<(), spacestorage_types::TypeError> {
        if non_empty && self.layout != *next {
            return Err(spacestorage_types::TypeError::InPlaceRewriteRefused(
                "layout change",
            ));
        }
        Ok(())
    }
}

/// The documented default encoding for a value domain (`021` FR-040).
pub fn default_encoding(domain: ValueDomain) -> &'static str {
    match domain {
        ValueDomain::Timestamp => "delta",
        ValueDomain::Float32 | ValueDomain::Float64 => "gorilla",
        ValueDomain::Int32 | ValueDomain::Int64 | ValueDomain::Uint64 => "delta1",
        ValueDomain::Utf8 => "dictionary",
        ValueDomain::Bool => "rle",
        _ => "plain",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use spacestorage_types::{ContainerSchema, Field, ValueDomain};

    fn schema() -> ContainerSchema {
        ContainerSchema {
            fields: vec![
                Field {
                    name: "ts".into(),
                    domain: ValueDomain::Timestamp,
                    nullable: false,
                },
                Field {
                    name: "host".into(),
                    domain: ValueDomain::Utf8,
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

    #[test]
    fn the_default_table_matches_the_documented_values() {
        let options = TimeSeriesOptions::new();
        assert_eq!(options.partition_interval_ms, 86_400_000, "1d");
        assert_eq!(options.retention_ms, 2_592_000_000, "30d");
        assert_eq!(options.hybrid_window_ms, 604_800_000, "7d");
        assert_eq!(options.max_future_skew_ms, 600_000, "10m");
        assert!(options.dedup.enabled);
        assert_eq!(options.dedup.rule, DedupRule::LastWriteWins);
        assert_eq!(options.out_of_order.window_ms, 3_600_000, "1h");
        assert_eq!(options.out_of_order.policy, OutOfOrderPolicy::Accept);
        assert_eq!(options.lookback_ms, 300_000, "5m");
        assert_eq!(options.resolution_label, "resolution");
        assert_eq!(options.compression.codec, "zstd");
        assert_eq!(options.compression.level, 3);
        assert_eq!(options.layout, Layout::MergeTree);
        assert!(options.staleness.honor_markers);
        assert!(!options.exemplars);
        assert!(options.rollups.is_empty());

        // Nothing is explicit until it is set.
        for name in OPTION_NAMES {
            assert_eq!(options.provenance(name), Provenance::Default, "{name}");
        }
        assert_eq!(OPTION_NAMES.len(), 16);
        let reported = options.describe(&schema());
        assert_eq!(reported.len(), OPTION_NAMES.len());
        for (report, name) in reported.iter().zip(OPTION_NAMES.iter()) {
            assert_eq!(report.name, *name);
            assert_eq!(report.provenance, Provenance::Default);
        }
        let by_name: BTreeMap<&str, &str> = reported
            .iter()
            .map(|report| (report.name, report.value.as_str()))
            .collect();
        assert_eq!(by_name["partition_interval"], "1d");
        assert_eq!(by_name["retention"], "30d");
        assert_eq!(by_name["compression"], "zstd:3");
        assert_eq!(by_name["layout"], "mergetree");
        assert_eq!(by_name["max_future_skew"], "10m");
        assert_eq!(by_name["lookback"], "5m");
        assert_eq!(by_name["resolution_label"], "resolution");
        assert_eq!(
            by_name["encodings"],
            "ts=delta,host=dictionary,value=gorilla"
        );
    }

    #[test]
    fn explicit_values_are_reported_as_explicit_and_defaults_stay_default() {
        let options = TimeSeriesOptions::new()
            .with_partition_interval_ms(3_600_000)
            .with_retention_ms(172_800_000)
            .with_compression("lz4", 0)
            .with_field_encoding("value", "plain");
        let reported = options.describe(&schema());
        let by_name: BTreeMap<&str, &OptionReport> = reported
            .iter()
            .map(|report| (report.name, report))
            .collect();
        assert_eq!(by_name["partition_interval"].value, "1h");
        assert_eq!(
            by_name["partition_interval"].provenance,
            Provenance::Explicit
        );
        assert_eq!(by_name["retention"].value, "2d");
        assert_eq!(by_name["compression"].value, "lz4:0");
        assert_eq!(
            by_name["encodings"].value,
            "ts=delta,host=dictionary,value=plain"
        );
        // Untouched options keep their documented default marker.
        assert_eq!(by_name["lookback"].provenance, Provenance::Default);
        assert_eq!(by_name["layout"].provenance, Provenance::Default);
        assert_eq!(by_name["dedup"].provenance, Provenance::Default);
    }

    #[test]
    fn validation_refuses_a_zero_interval_a_retention_below_one_partition_and_a_reserved_label() {
        let schema = schema();
        let zero = TimeSeriesOptions::new().with_partition_interval_ms(0);
        let error = zero.validate(&schema).unwrap_err();
        assert!(error.to_string().starts_with("unsupported_window"));
        assert!(error.to_string().contains("partition_interval"));

        let short = TimeSeriesOptions::new()
            .with_partition_interval_ms(86_400_000)
            .with_retention_ms(3_600_000);
        let error = short.validate(&schema).unwrap_err();
        assert!(error.to_string().contains("retention"));

        let reserved = TimeSeriesOptions::new().with_resolution_label("host");
        let error = reserved.validate(&schema).unwrap_err();
        assert!(matches!(
            error,
            TimeseriesError::RollupResolutionConflict { .. }
        ));
        assert!(error.to_string().contains("host"));

        let bad_codec = TimeSeriesOptions::new().with_compression("brotli", 1);
        let error = bad_codec.validate(&schema).unwrap_err();
        assert!(matches!(
            error,
            TimeseriesError::EncodingNotApplicable { .. }
        ));
        assert!(error.to_string().contains("brotli"));

        let bad_level = TimeSeriesOptions::new().with_compression("zstd", 12);
        assert!(bad_level.validate(&schema).is_err());

        assert!(TimeSeriesOptions::new().validate(&schema).is_ok());
        // `lz4` has no level range to check.
        assert!(
            TimeSeriesOptions::new()
                .with_compression("lz4", 0)
                .validate(&schema)
                .is_ok()
        );
    }

    #[test]
    fn a_layout_change_on_a_non_empty_container_is_refused_in_place_pointing_at_010() {
        let options = TimeSeriesOptions::new();
        assert!(
            options
                .refuse_layout_change(&Layout::LsmTree, false)
                .is_ok()
        );
        let error = options
            .refuse_layout_change(&Layout::LsmTree, true)
            .unwrap_err();
        let rendered = error.to_string();
        assert!(rendered.contains("010"), "{rendered}");
        assert!(rendered.contains("data_transformation"), "{rendered}");
    }

    #[test]
    fn durations_render_in_the_contract_form() {
        assert_eq!(render_duration(86_400_000), "1d");
        assert_eq!(render_duration(2_592_000_000), "30d");
        assert_eq!(render_duration(600_000), "10m");
        assert_eq!(render_duration(3_600_000), "1h");
        assert_eq!(render_duration(90_000), "90s");
        assert_eq!(render_duration(1_500), "1500ms");
    }
}
