//! The aggregation registry and DSL parser (`T051`/`T052`, `T087`–`T092`,
//! `T099`; `contracts/query-ast-v1.md` §7).
//!
//! One typed [`Aggregation`] tree; every producer (the DSL today) builds it and
//! only [`crate::aggs::aggregate`] executes it. A family outside this build is
//! [`SearchError::UnknownAggregation`] naming it. A documented family that is
//! deliberately refused (`geo_bounds`, `scripted_metric`, `significant_terms`,
//! …) is [`SearchError::UnsupportedOperation`] naming the family and why, never
//! a silent empty result (`FR-OS-714`).
//!
//! The parser also enforces the shape rules before execution: sub-aggregation
//! depth ([`MAX_DEPTH`]), a bounded planned bucket count
//! ([`crate::aggs::validate`]) and the refusal of any `script` inside an
//! aggregation.

use std::collections::BTreeMap;

use serde_json::Value;

use crate::error::SearchError;
use crate::query::ast::{json_kind, pointer_for, QueryNode, SortSpec, TermValue};

/// Maximum sub-aggregation nesting depth (`FR-OS-714`).
pub const MAX_DEPTH: usize = 20;
/// The documented `terms` size ceiling.
pub const MAX_TERMS_SIZE: u32 = 65_536;
/// The default `search.max_buckets` (`FR-OS-622`).
pub const DEFAULT_MAX_BUCKETS: usize = 10_000;

/// A calendar interval (`date_histogram.calendar_interval`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CalendarInterval {
    Second,
    Minute,
    Hour,
    Day,
    Week,
    Month,
    Quarter,
    Year,
}

impl CalendarInterval {
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "1s" | "second" => Some(Self::Second),
            "1m" | "minute" => Some(Self::Minute),
            "1h" | "hour" => Some(Self::Hour),
            "1d" | "day" => Some(Self::Day),
            "1w" | "week" => Some(Self::Week),
            "1M" | "month" => Some(Self::Month),
            "1q" | "quarter" => Some(Self::Quarter),
            "1y" | "year" => Some(Self::Year),
            _ => None,
        }
    }

    /// The documented name, used in refusals and `key_as_string` windows.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Second => "1s",
            Self::Minute => "1m",
            Self::Hour => "1h",
            Self::Day => "1d",
            Self::Week => "1w",
            Self::Month => "1M",
            Self::Quarter => "1q",
            Self::Year => "1y",
        }
    }
}

/// `date_histogram`'s mutually exclusive interval forms.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DateInterval {
    FixedMillis(i64),
    Calendar(CalendarInterval),
}

/// One `terms` order clause.
#[derive(Debug, Clone, PartialEq)]
pub enum BucketOrder {
    CountAsc,
    CountDesc,
    KeyAsc,
    KeyDesc,
    /// Order by a numeric sub-aggregation path (`sub.value`, `sub`).
    SubAgg { path: Vec<String>, desc: bool },
}

/// One `range` range.
#[derive(Debug, Clone, PartialEq)]
pub struct RangeSpec {
    pub key: String,
    pub from: Option<f64>,
    pub to: Option<f64>,
}

/// One `composite` source.
#[derive(Debug, Clone, PartialEq)]
pub enum CompositeSource {
    Terms { name: String, field: String, missing: Option<TermValue> },
    Histogram { name: String, field: String, interval: f64 },
    DateHistogram {
        name: String,
        field: String,
        interval: DateInterval,
    },
}

impl CompositeSource {
    pub fn name(&self) -> &str {
        match self {
            Self::Terms { name, .. }
            | Self::Histogram { name, .. }
            | Self::DateHistogram { name, .. } => name,
        }
    }
}

/// The metric aggregation families this build implements (`FR-OS-702`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MetricKind {
    Min,
    Max,
    Sum,
    Avg,
    Stats,
    ExtendedStats,
    ValueCount,
    Cardinality,
    Percentiles,
    PercentileRanks,
    TopHits,
}

/// Parameters a metric aggregation carries; the unused ones keep their default.
#[derive(Debug, Clone, PartialEq)]
pub struct MetricConfig {
    pub missing: Option<TermValue>,
    /// `percentiles.percents`.
    pub percents: Vec<f64>,
    /// `percentile_ranks.values`.
    pub values: Vec<f64>,
    /// `percentiles.compression` (default 100).
    pub compression: f64,
    /// `cardinality.precision_threshold` (default 3000).
    pub precision_threshold: u32,
    /// `extended_stats.sigma` (default 2).
    pub sigma: f64,
    /// `top_hits.size` (default 3).
    pub size: u32,
    /// `top_hits.sort`; empty means `_score` descending.
    pub sort: Vec<SortSpec>,
}

impl Default for MetricConfig {
    fn default() -> Self {
        Self {
            missing: None,
            percents: vec![1.0, 5.0, 25.0, 50.0, 75.0, 95.0, 99.0],
            values: Vec::new(),
            compression: 100.0,
            precision_threshold: 3000,
            sigma: 2.0,
            size: 3,
            sort: Vec::new(),
        }
    }
}

/// The pipeline aggregation families this build implements (`FR-OS-703`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PipelineKind {
    AvgBucket,
    SumBucket,
    MaxBucket,
    MinBucket,
    StatsBucket,
    Derivative,
    CumulativeSum,
    MovingFn,
    BucketScript,
    BucketSelector,
}

/// The `moving_fn` functions the bounded expression subset accepts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MovingFunction {
    UnweightedAvg,
    Sum,
    Min,
    Max,
}

/// One `buckets_path` binding (a name for script kinds, the implicit name
/// otherwise).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BucketPath {
    pub name: String,
    /// The path split on `>` or `.`.
    pub segments: Vec<String>,
    pub original: String,
}

/// One parsed pipeline aggregation.
#[derive(Debug, Clone, PartialEq)]
pub struct Pipeline {
    pub kind: PipelineKind,
    /// The bindings in declaration order.
    pub paths: Vec<BucketPath>,
    /// `moving_fn.window`.
    pub window: usize,
    pub moving_fn: Option<MovingFunction>,
    /// `bucket_script`/`bucket_selector`/`moving_fn` expression text.
    pub script: Option<String>,
    /// `gap_policy` (`skip` only; `insert_zeros` is refused by name).
    pub gap_policy: GapPolicy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GapPolicy {
    Skip,
    InsertZeros,
}

/// One parsed aggregation.
#[derive(Debug, Clone, PartialEq)]
pub enum Aggregation {
    Terms {
        field: String,
        size: u32,
        shard_size: Option<u32>,
        min_doc_count: u32,
        order: Vec<BucketOrder>,
        missing: Option<TermValue>,
        aggs: BTreeMap<String, Aggregation>,
    },
    DateHistogram {
        field: String,
        interval: DateInterval,
        /// Fixed offset from UTC in minutes; a named zone is refused at parse.
        time_zone: Option<i32>,
        /// Bucket-boundary offset in milliseconds.
        offset: i64,
        min_doc_count: u32,
        extended_bounds: Option<(i64, i64)>,
        missing: Option<TermValue>,
        aggs: BTreeMap<String, Aggregation>,
    },
    Histogram {
        field: String,
        interval: f64,
        offset: f64,
        min_doc_count: u32,
        extended_bounds: Option<(f64, f64)>,
        missing: Option<TermValue>,
        aggs: BTreeMap<String, Aggregation>,
    },
    Range {
        field: String,
        ranges: Vec<RangeSpec>,
        keyed: bool,
        missing: Option<TermValue>,
        aggs: BTreeMap<String, Aggregation>,
    },
    Filter {
        filter: QueryNode,
        aggs: BTreeMap<String, Aggregation>,
    },
    Filters {
        filters: Vec<(String, QueryNode)>,
        other_bucket: bool,
        other_bucket_key: String,
        keyed: bool,
        aggs: BTreeMap<String, Aggregation>,
    },
    Nested {
        path: String,
        aggs: BTreeMap<String, Aggregation>,
    },
    ReverseNested {
        path: Option<String>,
        aggs: BTreeMap<String, Aggregation>,
    },
    Missing {
        field: String,
        missing: Option<TermValue>,
        aggs: BTreeMap<String, Aggregation>,
    },
    Composite {
        sources: Vec<CompositeSource>,
        size: u32,
        after: Option<BTreeMap<String, TermValue>>,
        aggs: BTreeMap<String, Aggregation>,
    },
    Metric {
        kind: MetricKind,
        field: Option<String>,
        config: MetricConfig,
    },
    Pipeline(Pipeline),
}

impl Aggregation {
    /// The sub-aggregations of a bucket aggregation; empty for metrics.
    pub fn sub_aggs(&self) -> Option<&BTreeMap<String, Aggregation>> {
        match self {
            Self::Terms { aggs, .. }
            | Self::DateHistogram { aggs, .. }
            | Self::Histogram { aggs, .. }
            | Self::Range { aggs, .. }
            | Self::Filter { aggs, .. }
            | Self::Filters { aggs, .. }
            | Self::Nested { aggs, .. }
            | Self::ReverseNested { aggs, .. }
            | Self::Missing { aggs, .. }
            | Self::Composite { aggs, .. } => Some(aggs),
            Self::Metric { .. } | Self::Pipeline(_) => None,
        }
    }

    pub fn is_pipeline(&self) -> bool {
        matches!(self, Self::Pipeline(_))
    }

    pub fn is_metric(&self) -> bool {
        matches!(self, Self::Metric { .. })
    }
}

/// The registry entry point.
pub struct AggregationRegistry;

impl AggregationRegistry {
    /// Parse the `aggs`/`aggregations` body.
    pub fn parse(
        pointer: &str,
        value: &Value,
    ) -> Result<BTreeMap<String, Aggregation>, SearchError> {
        parse_aggregations(pointer, value)
    }

    pub fn supported() -> &'static [&'static str] {
        SUPPORTED
    }
}

/// The aggregation names this build implements.
pub const SUPPORTED: &[&str] = &[
    "terms",
    "date_histogram",
    "histogram",
    "range",
    "filter",
    "filters",
    "nested",
    "reverse_nested",
    "missing",
    "composite",
    "min",
    "max",
    "sum",
    "avg",
    "stats",
    "extended_stats",
    "value_count",
    "cardinality",
    "percentiles",
    "percentile_ranks",
    "top_hits",
    "avg_bucket",
    "sum_bucket",
    "max_bucket",
    "min_bucket",
    "stats_bucket",
    "derivative",
    "cumulative_sum",
    "moving_fn",
    "bucket_script",
    "bucket_selector",
];

const PIPELINE_NAMES: &[&str] = &[
    "avg_bucket",
    "sum_bucket",
    "max_bucket",
    "min_bucket",
    "stats_bucket",
    "derivative",
    "cumulative_sum",
    "moving_fn",
    "bucket_script",
    "bucket_selector",
];

/// Parse an `aggs` body into named aggregations.
pub fn parse_aggregations(
    pointer: &str,
    value: &Value,
) -> Result<BTreeMap<String, Aggregation>, SearchError> {
    parse_aggregations_at(pointer, value, 0)
}

fn parse_aggregations_at(
    pointer: &str,
    value: &Value,
    depth: usize,
) -> Result<BTreeMap<String, Aggregation>, SearchError> {
    if depth > MAX_DEPTH {
        return Err(SearchError::IllegalArgument {
            reason: format!(
                "aggregation nesting depth exceeds the {MAX_DEPTH} level limit at {pointer}"
            ),
        });
    }
    let object = value.as_object().ok_or_else(|| SearchError::ParsingError {
        pointer: pointer.into(),
        detail: "aggs must be an object".into(),
    })?;
    let mut out = BTreeMap::new();
    for (name, body) in object {
        let at = pointer_for(pointer, name);
        let body = body.as_object().ok_or_else(|| SearchError::ParsingError {
            pointer: at.clone(),
            detail: format!("aggregation [{name}] must be an object"),
        })?;
        let mut kind: Option<(&str, &Value)> = None;
        for (key, value) in body {
            if key == "aggs" || key == "aggregations" || key == "meta" {
                continue;
            }
            if kind.is_some() {
                return Err(SearchError::ParsingError {
                    pointer: pointer_for(&at, key),
                    detail: format!("aggregation [{name}] declares more than one type"),
                });
            }
            kind = Some((key.as_str(), value));
        }
        let (kind, config) = kind.ok_or_else(|| SearchError::ParsingError {
            pointer: at.clone(),
            detail: format!("aggregation [{name}] has no type"),
        })?;
        let at = pointer_for(&at, kind);
        out.insert(name.clone(), parse_one(kind, &at, config, body, depth)?);
    }
    Ok(out)
}

fn sub_aggs(
    pointer: &str,
    config: &serde_json::Map<String, Value>,
    whole: &serde_json::Map<String, Value>,
    depth: usize,
) -> Result<BTreeMap<String, Aggregation>, SearchError> {
    let found = config
        .get("aggs")
        .or_else(|| config.get("aggregations"))
        .or_else(|| whole.get("aggs"))
        .or_else(|| whole.get("aggregations"));
    match found {
        None => Ok(BTreeMap::new()),
        Some(value) => parse_aggregations_at(&pointer_for(pointer, "aggs"), value, depth + 1),
    }
}

fn parse_one(
    kind: &str,
    pointer: &str,
    config: &Value,
    whole: &serde_json::Map<String, Value>,
    depth: usize,
) -> Result<Aggregation, SearchError> {
    if kind == "scripted_metric" {
        return Err(SearchError::UnsupportedOperation {
            clause: "scripted_metric".into(),
            detail: "is not implemented: this build has no script engine; see the capability \
                     matrix row OS-D7-001"
                .into(),
        });
    }
    if kind == "significant_terms"
        || kind == "significant_text"
        || kind == "rare_terms"
        || kind == "sampler"
        || kind == "diversified_sampler"
        || kind == "auto_date_histogram"
        || kind == "date_range"
        || kind == "ip_range"
        || kind == "multi_terms"
        || kind == "adjacency_matrix"
        || kind == "geohash_grid"
        || kind == "geotile_grid"
        || kind == "geo_distance"
        || kind == "children"
        || kind == "parent"
        || kind == "global"
        || kind == "matrix_stats"
        || kind == "string_stats"
        || kind == "weighted_avg"
        || kind == "median_absolute_deviation"
        || kind == "rate"
        || kind == "boxplot"
        || kind == "geo_bounds"
        || kind == "geo_centroid"
        || kind == "extended_stats_bucket"
        || kind == "percentiles_bucket"
        || kind == "serial_diff"
        || kind == "bucket_sort"
        || kind == "moving_avg" {
        return Err(SearchError::UnsupportedOperation {
            clause: kind.into(),
            detail: "aggregation is documented but not implemented in this build; see the \
                     capability matrix row OS-D7-001"
                .into(),
        });
    }
    let body = config.as_object().ok_or_else(|| SearchError::ParsingError {
        pointer: pointer.into(),
        detail: format!("{kind} must be an object"),
    })?;
    if PIPELINE_NAMES.contains(&kind) {
        return parse_pipeline(kind, pointer, body);
    }
    if body.contains_key("script") {
        return Err(SearchError::UnsupportedOperation {
            clause: "script".into(),
            detail: format!(
                "a scripted [{kind}] aggregation is refused: this build has no script engine; \
                 see the capability matrix row OS-D7-001"
            ),
        });
    }
    match kind {
        "terms" => {
            let field = required_field(pointer, body)?;
            let size = optional_u32(pointer, body, "size")?.unwrap_or(10);
            if size == 0 || size > MAX_TERMS_SIZE {
                return Err(SearchError::IllegalArgument {
                    reason: format!(
                        "[terms.size] is [{size}] but the documented range is 1..={MAX_TERMS_SIZE}"
                    ),
                });
            }
            let shard_size = optional_u32(pointer, body, "shard_size")?;
            let min_doc_count = optional_u32(pointer, body, "min_doc_count")?.unwrap_or(1);
            let missing = optional_term(pointer, body)?;
            let order = parse_order(&pointer_for(pointer, "order"), body.get("order"))?;
            allow_keys(
                pointer,
                body,
                &["field", "size", "shard_size", "min_doc_count", "order", "missing"],
                kind,
            )?;
            let aggs = sub_aggs(pointer, body, whole, depth)?;
            Ok(Aggregation::Terms {
                field,
                size,
                shard_size,
                min_doc_count,
                order,
                missing,
                aggs,
            })
        }
        "date_histogram" => {
            let field = required_field(pointer, body)?;
            let interval = match (body.get("fixed_interval"), body.get("calendar_interval")) {
                (Some(_), Some(_)) => {
                    return Err(SearchError::ParsingError {
                        pointer: pointer.into(),
                        detail: "date_histogram accepts exactly one of fixed_interval and \
                                 calendar_interval"
                            .into(),
                    })
                }
                (Some(value), None) => {
                    let text = value.as_str().ok_or_else(|| SearchError::ParsingError {
                        pointer: pointer_for(pointer, "fixed_interval"),
                        detail: "fixed_interval must be a string".into(),
                    })?;
                    DateInterval::FixedMillis(
                        super::date_histogram::parse_fixed_interval(text)?,
                    )
                }
                (None, Some(value)) => {
                    let text = value.as_str().ok_or_else(|| SearchError::ParsingError {
                        pointer: pointer_for(pointer, "calendar_interval"),
                        detail: "calendar_interval must be a string".into(),
                    })?;
                    let calendar = CalendarInterval::parse(text).ok_or_else(|| {
                        SearchError::IllegalArgument {
                            reason: format!(
                                "calendar_interval [{text}] is not one of 1s|1m|1h|1d|1w|1M|1q|1y"
                            ),
                        }
                    })?;
                    DateInterval::Calendar(calendar)
                }
                (None, None) => {
                    return Err(SearchError::ParsingError {
                        pointer: pointer.into(),
                        detail: "date_histogram needs fixed_interval or calendar_interval".into(),
                    })
                }
            };
            let time_zone = match body.get("time_zone") {
                None => None,
                Some(value) => Some(parse_time_zone(value)?),
            };
            let offset = match body.get("offset") {
                None => 0,
                Some(value) => {
                    let text = value.as_str().ok_or_else(|| SearchError::ParsingError {
                        pointer: pointer_for(pointer, "offset"),
                        detail: "offset must be a string".into(),
                    })?;
                    parse_offset_millis(text)?
                }
            };
            let min_doc_count = optional_u32(pointer, body, "min_doc_count")?.unwrap_or(0);
            let missing = optional_term(pointer, body)?;
            let extended_bounds = parse_bounds_i64(pointer, body.get("extended_bounds"))?;
            if body.contains_key("format") {
                let format = body["format"].as_str().unwrap_or_default();
                if !matches!(format, "epoch_millis" | "strict_date_optional_time") {
                    return Err(SearchError::UnsupportedOperation {
                        clause: "format".into(),
                        detail: format!(
                            "date_histogram format [{format}] is not implemented; \
                             epoch_millis and strict_date_optional_time are"
                        ),
                    });
                }
            }
            allow_keys(
                pointer,
                body,
                &[
                    "field",
                    "fixed_interval",
                    "calendar_interval",
                    "time_zone",
                    "offset",
                    "min_doc_count",
                    "extended_bounds",
                    "missing",
                    "format",
                ],
                kind,
            )?;
            let aggs = sub_aggs(pointer, body, whole, depth)?;
            Ok(Aggregation::DateHistogram {
                field,
                interval,
                time_zone,
                offset,
                min_doc_count,
                extended_bounds,
                missing,
                aggs,
            })
        }
        "histogram" => {
            let field = required_field(pointer, body)?;
            let interval = body
                .get("interval")
                .and_then(Value::as_f64)
                .filter(|interval| *interval > 0.0)
                .ok_or_else(|| SearchError::ParsingError {
                    pointer: pointer_for(pointer, "interval"),
                    detail: "histogram needs a positive interval".into(),
                })?;
            let offset = body.get("offset").and_then(Value::as_f64).unwrap_or(0.0);
            let min_doc_count = optional_u32(pointer, body, "min_doc_count")?.unwrap_or(0);
            let missing = optional_term(pointer, body)?;
            let extended_bounds = parse_bounds_f64(pointer, body.get("extended_bounds"))?;
            allow_keys(
                pointer,
                body,
                &["field", "interval", "offset", "min_doc_count", "extended_bounds", "missing"],
                kind,
            )?;
            let aggs = sub_aggs(pointer, body, whole, depth)?;
            Ok(Aggregation::Histogram {
                field,
                interval,
                offset,
                min_doc_count,
                extended_bounds,
                missing,
                aggs,
            })
        }
        "range" => {
            let field = required_field(pointer, body)?;
            let ranges = body
                .get("ranges")
                .and_then(Value::as_array)
                .ok_or_else(|| SearchError::ParsingError {
                    pointer: pointer_for(pointer, "ranges"),
                    detail: "range needs a ranges array".into(),
                })?
                .iter()
                .enumerate()
                .map(|(index, entry)| {
                    let at = pointer_for(&pointer_for(pointer, "ranges"), &index.to_string());
                    let entry = entry.as_object().ok_or_else(|| SearchError::ParsingError {
                        pointer: at.clone(),
                        detail: "a range entry must be an object".into(),
                    })?;
                    let from = entry.get("from").and_then(Value::as_f64);
                    let to = entry.get("to").and_then(Value::as_f64);
                    if from.is_none() && to.is_none() {
                        return Err(SearchError::ParsingError {
                            pointer: at,
                            detail: "a range entry needs from or to".into(),
                        });
                    }
                    if from.zip(to).is_some_and(|(from, to)| from >= to) {
                        return Err(SearchError::ParsingError {
                            pointer: at,
                            detail: "a range entry needs from < to".into(),
                        });
                    }
                    let key = entry
                        .get("key")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                        .unwrap_or_else(|| match (from, to) {
                            (Some(from), Some(to)) => format!("{from}-{to}"),
                            (Some(from), None) => format!("{from}-*"),
                            (None, Some(to)) => format!("*-{to}"),
                            (None, None) => unreachable!("checked above"),
                        });
                    Ok(RangeSpec { key, from, to })
                })
                .collect::<Result<Vec<_>, SearchError>>()?;
            let keyed = body.get("keyed").and_then(Value::as_bool).unwrap_or(false);
            let missing = optional_term(pointer, body)?;
            allow_keys(pointer, body, &["field", "ranges", "keyed", "missing"], kind)?;
            let aggs = sub_aggs(pointer, body, whole, depth)?;
            Ok(Aggregation::Range {
                field,
                ranges,
                keyed,
                missing,
                aggs,
            })
        }
        "filter" => {
            let filter = QueryNode::from_json(&pointer_for(pointer, "filter"), config)?;
            allow_keys(pointer, whole, &["filter"], kind)?;
            let aggs = sub_aggs(pointer, body, whole, depth)?;
            Ok(Aggregation::Filter { filter, aggs })
        }
        "filters" => {
            let value = body.get("filters").ok_or_else(|| SearchError::ParsingError {
                pointer: pointer_for(pointer, "filters"),
                detail: "filters needs a filters object or array".into(),
            })?;
            let mut filters = Vec::new();
            match value {
                Value::Object(map) => {
                    for (name, query) in map {
                        filters.push((
                            name.clone(),
                            QueryNode::from_json(
                                &pointer_for(&pointer_for(pointer, "filters"), name),
                                query,
                            )?,
                        ));
                    }
                }
                Value::Array(items) => {
                    for (index, query) in items.iter().enumerate() {
                        filters.push((
                            index.to_string(),
                            QueryNode::from_json(
                                &pointer_for(
                                    &pointer_for(pointer, "filters"),
                                    &index.to_string(),
                                ),
                                query,
                            )?,
                        ));
                    }
                }
                other => {
                    return Err(SearchError::ParsingError {
                        pointer: pointer_for(pointer, "filters"),
                        detail: format!(
                            "filters must be an object or array, got {}",
                            json_kind(other)
                        ),
                    })
                }
            }
            let other_bucket = body
                .get("other_bucket")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let other_bucket_key = body
                .get("other_bucket_key")
                .and_then(Value::as_str)
                .unwrap_or("_other_")
                .to_string();
            let keyed = body.get("keyed").and_then(Value::as_bool).unwrap_or(true);
            allow_keys(
                pointer,
                body,
                &["filters", "other_bucket", "other_bucket_key", "keyed"],
                kind,
            )?;
            let aggs = sub_aggs(pointer, body, whole, depth)?;
            Ok(Aggregation::Filters {
                filters,
                other_bucket,
                other_bucket_key,
                keyed,
                aggs,
            })
        }
        "nested" | "reverse_nested" => {
            let path = match body.get("path") {
                None => None,
                Some(value) => Some(
                    value
                        .as_str()
                        .ok_or_else(|| SearchError::ParsingError {
                            pointer: pointer_for(pointer, "path"),
                            detail: "path must be a string".into(),
                        })?
                        .to_string(),
                ),
            };
            allow_keys(pointer, body, &["path"], kind)?;
            let aggs = sub_aggs(pointer, body, whole, depth)?;
            if kind == "nested" {
                let path = path.ok_or_else(|| SearchError::ParsingError {
                    pointer: pointer_for(pointer, "path"),
                    detail: "nested needs a path".into(),
                })?;
                Ok(Aggregation::Nested { path, aggs })
            } else {
                Ok(Aggregation::ReverseNested { path, aggs })
            }
        }
        "missing" => {
            let field = required_field(pointer, body)?;
            let missing = optional_term(pointer, body)?;
            allow_keys(pointer, body, &["field", "missing"], kind)?;
            let aggs = sub_aggs(pointer, body, whole, depth)?;
            Ok(Aggregation::Missing {
                field,
                missing,
                aggs,
            })
        }
        "composite" => {
            let size = optional_u32(pointer, body, "size")?.unwrap_or(10);
            if size == 0 {
                return Err(SearchError::IllegalArgument {
                    reason: "[composite.size] must be greater than zero".into(),
                });
            }
            let sources = body
                .get("sources")
                .and_then(Value::as_array)
                .ok_or_else(|| SearchError::ParsingError {
                    pointer: pointer_for(pointer, "sources"),
                    detail: "composite needs a sources array".into(),
                })?
                .iter()
                .enumerate()
                .map(|(index, entry)| {
                    let at = pointer_for(&pointer_for(pointer, "sources"), &index.to_string());
                    parse_composite_source(&at, entry)
                })
                .collect::<Result<Vec<_>, SearchError>>()?;
            if sources.is_empty() {
                return Err(SearchError::ParsingError {
                    pointer: pointer_for(pointer, "sources"),
                    detail: "composite needs at least one source".into(),
                });
            }
            let after = match body.get("after") {
                None => None,
                Some(value) => {
                    let map = value.as_object().ok_or_else(|| SearchError::ParsingError {
                        pointer: pointer_for(pointer, "after"),
                        detail: "after must be an object".into(),
                    })?;
                    let mut after = BTreeMap::new();
                    for (name, value) in map {
                        after.insert(
                            name.clone(),
                            TermValue::from_json(
                                &pointer_for(&pointer_for(pointer, "after"), name),
                                value,
                            )?,
                        );
                    }
                    Some(after)
                }
            };
            allow_keys(pointer, body, &["size", "sources", "after"], kind)?;
            let aggs = sub_aggs(pointer, body, whole, depth)?;
            Ok(Aggregation::Composite {
                sources,
                size,
                after,
                aggs,
            })
        }
        "min" | "max" | "sum" | "avg" | "stats" | "extended_stats" | "value_count"
        | "cardinality" | "percentiles" | "percentile_ranks" | "top_hits" => {
            parse_metric(kind, pointer, body)
        }
        other => Err(SearchError::UnknownAggregation {
            name: other.to_string(),
        }),
    }
}

fn parse_metric(
    kind: &str,
    pointer: &str,
    body: &serde_json::Map<String, Value>,
) -> Result<Aggregation, SearchError> {
    let mut config = MetricConfig::default();
    let mut field = None;
    match kind {
        "min" | "max" | "sum" | "avg" | "stats" | "value_count" => {
            field = Some(required_field(pointer, body)?);
            config.missing = optional_term(pointer, body)?;
            allow_keys(pointer, body, &["field", "missing"], kind)?;
        }
        "extended_stats" => {
            field = Some(required_field(pointer, body)?);
            config.missing = optional_term(pointer, body)?;
            if let Some(sigma) = body.get("sigma") {
                config.sigma = sigma.as_f64().ok_or_else(|| SearchError::ParsingError {
                    pointer: pointer_for(pointer, "sigma"),
                    detail: "sigma must be a number".into(),
                })?;
            }
            allow_keys(pointer, body, &["field", "missing", "sigma"], kind)?;
        }
        "cardinality" => {
            field = Some(required_field(pointer, body)?);
            config.missing = optional_term(pointer, body)?;
            config.precision_threshold =
                optional_u32(pointer, body, "precision_threshold")?.unwrap_or(3000);
            allow_keys(
                pointer,
                body,
                &["field", "missing", "precision_threshold"],
                kind,
            )?;
        }
        "percentiles" => {
            field = Some(required_field(pointer, body)?);
            config.missing = optional_term(pointer, body)?;
            if let Some(percents) = body.get("percents") {
                config.percents = json_f64_list(pointer, "percents", percents)?
                    .into_iter()
                    .map(|percent| percent.clamp(0.0, 100.0))
                    .collect();
            }
            if let Some(compression) = body.get("compression") {
                config.compression = compression.as_f64().ok_or_else(|| {
                    SearchError::ParsingError {
                        pointer: pointer_for(pointer, "compression"),
                        detail: "compression must be a number".into(),
                    }
                })?;
            }
            allow_keys(
                pointer,
                body,
                &["field", "missing", "percents", "compression", "keyed"],
                kind,
            )?;
        }
        "percentile_ranks" => {
            field = Some(required_field(pointer, body)?);
            config.missing = optional_term(pointer, body)?;
            let values = body.get("values").ok_or_else(|| SearchError::ParsingError {
                pointer: pointer_for(pointer, "values"),
                detail: "percentile_ranks needs values".into(),
            })?;
            config.values = json_f64_list(pointer, "values", values)?;
            if let Some(compression) = body.get("compression") {
                config.compression = compression.as_f64().ok_or_else(|| {
                    SearchError::ParsingError {
                        pointer: pointer_for(pointer, "compression"),
                        detail: "compression must be a number".into(),
                    }
                })?;
            }
            allow_keys(
                pointer,
                body,
                &["field", "missing", "values", "compression", "keyed"],
                kind,
            )?;
        }
        "top_hits" => {
            config.size = optional_u32(pointer, body, "size")?.unwrap_or(3);
            if let Some(sort) = body.get("sort") {
                config.sort = crate::query::parser::parse_sort_body(
                    &pointer_for(pointer, "sort"),
                    sort,
                )?;
            }
            allow_keys(pointer, body, &["size", "sort", "_source"], kind)?;
        }
        _ => unreachable!("caller matches the metric names"),
    }
    let kind = match kind {
        "min" => MetricKind::Min,
        "max" => MetricKind::Max,
        "sum" => MetricKind::Sum,
        "avg" => MetricKind::Avg,
        "stats" => MetricKind::Stats,
        "extended_stats" => MetricKind::ExtendedStats,
        "value_count" => MetricKind::ValueCount,
        "cardinality" => MetricKind::Cardinality,
        "percentiles" => MetricKind::Percentiles,
        "percentile_ranks" => MetricKind::PercentileRanks,
        "top_hits" => MetricKind::TopHits,
        _ => unreachable!("caller matches the metric names"),
    };
    Ok(Aggregation::Metric {
        kind,
        field,
        config,
    })
}

fn parse_pipeline(
    kind: &str,
    pointer: &str,
    body: &serde_json::Map<String, Value>,
) -> Result<Aggregation, SearchError> {
    let kind_id = match kind {
        "avg_bucket" => PipelineKind::AvgBucket,
        "sum_bucket" => PipelineKind::SumBucket,
        "max_bucket" => PipelineKind::MaxBucket,
        "min_bucket" => PipelineKind::MinBucket,
        "stats_bucket" => PipelineKind::StatsBucket,
        "derivative" => PipelineKind::Derivative,
        "cumulative_sum" => PipelineKind::CumulativeSum,
        "moving_fn" => PipelineKind::MovingFn,
        "bucket_script" => PipelineKind::BucketScript,
        "bucket_selector" => PipelineKind::BucketSelector,
        _ => unreachable!("caller matches the pipeline names"),
    };
    let mut paths = Vec::new();
    let mut window = 0usize;
    let mut moving_fn = None;
    let mut script = None;
    match kind {
        "bucket_script" | "bucket_selector" => {
            let value = body
                .get("buckets_path")
                .ok_or_else(|| SearchError::ParsingError {
                    pointer: pointer_for(pointer, "buckets_path"),
                    detail: format!("{kind} needs buckets_path"),
                })?;
            let map = value.as_object().ok_or_else(|| SearchError::ParsingError {
                pointer: pointer_for(pointer, "buckets_path"),
                detail: format!("{kind} buckets_path must bind variable names"),
            })?;
            for (name, path) in map {
                let text = path.as_str().ok_or_else(|| SearchError::ParsingError {
                    pointer: pointer_for(&pointer_for(pointer, "buckets_path"), name),
                    detail: "a buckets_path binding must be a string".into(),
                })?;
                paths.push(make_path(name, text, &pointer_for(pointer, "buckets_path"))?);
            }
            let text = body.get("script").and_then(Value::as_str).ok_or_else(|| {
                SearchError::ParsingError {
                    pointer: pointer_for(pointer, "script"),
                    detail: format!("{kind} needs a script expression"),
                }
            })?;
            script = Some(text.to_string());
            allow_keys(pointer, body, &["buckets_path", "script", "gap_policy"], kind)?;
        }
        "moving_fn" => {
            let text = body
                .get("buckets_path")
                .and_then(Value::as_str)
                .ok_or_else(|| SearchError::ParsingError {
                    pointer: pointer_for(pointer, "buckets_path"),
                    detail: "moving_fn needs a buckets_path string".into(),
                })?;
            paths.push(make_path("", text, &pointer_for(pointer, "buckets_path"))?);
            window = optional_u32(pointer, body, "window")?.unwrap_or(5) as usize;
            if window == 0 {
                return Err(SearchError::IllegalArgument {
                    reason: "[moving_fn.window] must be greater than zero".into(),
                });
            }
            let script_text = body.get("script").and_then(Value::as_str).ok_or_else(|| {
                SearchError::ParsingError {
                    pointer: pointer_for(pointer, "script"),
                    detail: "moving_fn needs a script".into(),
                }
            })?;
            moving_fn = Some(parse_moving_function(pointer, script_text)?);
            allow_keys(
                pointer,
                body,
                &["buckets_path", "window", "script", "gap_policy"],
                kind,
            )?;
        }
        _ => {
            let text = body
                .get("buckets_path")
                .and_then(Value::as_str)
                .ok_or_else(|| SearchError::ParsingError {
                    pointer: pointer_for(pointer, "buckets_path"),
                    detail: format!("{kind} needs a buckets_path string"),
                })?;
            paths.push(make_path("", text, &pointer_for(pointer, "buckets_path"))?);
            allow_keys(pointer, body, &["buckets_path", "gap_policy", "format"], kind)?;
        }
    }
    let gap_policy = match body.get("gap_policy").and_then(Value::as_str) {
        None | Some("skip") => GapPolicy::Skip,
        Some("insert_zeros") => GapPolicy::InsertZeros,
        Some(other) => {
            return Err(SearchError::UnsupportedOperation {
                clause: "gap_policy".into(),
                detail: format!("[{other}] is not implemented; skip and insert_zeros are"),
            })
        }
    };
    Ok(Aggregation::Pipeline(Pipeline {
        kind: kind_id,
        paths,
        window,
        moving_fn,
        script,
        gap_policy,
    }))
}

fn parse_moving_function(pointer: &str, text: &str) -> Result<MovingFunction, SearchError> {
    let trimmed = text.trim();
    let inner = trimmed
        .strip_prefix("MovingFunctions.")
        .and_then(|rest| rest.split_once('(').map(|(name, _)| name))
        .ok_or_else(|| SearchError::UnsupportedOperation {
            clause: "moving_fn.script".into(),
            detail: format!(
                "[{text}] is not in the documented subset \
                 MovingFunctions.unweightedAvg|sum|min|max(values)"
            ),
        })?;
    match inner {
        "unweightedAvg" => Ok(MovingFunction::UnweightedAvg),
        "sum" => Ok(MovingFunction::Sum),
        "min" => Ok(MovingFunction::Min),
        "max" => Ok(MovingFunction::Max),
        other => Err(SearchError::UnsupportedOperation {
            clause: "moving_fn.script".into(),
            detail: format!(
                "MovingFunctions.{other} at {pointer} is not in the documented subset \
                 unweightedAvg|sum|min|max"
            ),
        }),
    }
}

fn make_path(
    name: &str,
    text: &str,
    pointer: &str,
) -> Result<BucketPath, SearchError> {
    if text.trim().is_empty() {
        return Err(SearchError::ParsingError {
            pointer: pointer.into(),
            detail: "buckets_path is empty".into(),
        });
    }
    let segments: Vec<String> = text
        .split(['>', '.'])
        .map(str::trim)
        .filter(|segment| !segment.is_empty())
        .map(str::to_string)
        .collect();
    if segments.is_empty() {
        return Err(SearchError::ParsingError {
            pointer: pointer.into(),
            detail: format!("buckets_path [{text}] has no segments"),
        });
    }
    Ok(BucketPath {
        name: name.to_string(),
        segments,
        original: text.to_string(),
    })
}

fn parse_composite_source(
    pointer: &str,
    entry: &Value,
) -> Result<CompositeSource, SearchError> {
    let object = entry.as_object().ok_or_else(|| SearchError::ParsingError {
        pointer: pointer.into(),
        detail: "a composite source must be an object".into(),
    })?;
    if object.len() != 1 {
        return Err(SearchError::ParsingError {
            pointer: pointer.into(),
            detail: "a composite source declares exactly one name".into(),
        });
    }
    let (name, body) = object.iter().next().expect("one entry");
    let body = body.as_object().ok_or_else(|| SearchError::ParsingError {
        pointer: pointer_for(pointer, name),
        detail: "a composite source body must be an object".into(),
    })?;
    if body.len() != 1 {
        return Err(SearchError::ParsingError {
            pointer: pointer_for(pointer, name),
            detail: "a composite source declares exactly one type".into(),
        });
    }
    let (kind, config) = body.iter().next().expect("one entry");
    let config = config.as_object().ok_or_else(|| SearchError::ParsingError {
        pointer: pointer_for(&pointer_for(pointer, name), kind),
        detail: "a composite source config must be an object".into(),
    })?;
    let field = required_field(&pointer_for(&pointer_for(pointer, name), kind), config)?;
    match kind.as_str() {
        "terms" => Ok(CompositeSource::Terms {
            name: name.clone(),
            field,
            missing: optional_term(pointer, config)?,
        }),
        "histogram" => {
            let interval = config
                .get("interval")
                .and_then(Value::as_f64)
                .filter(|interval| *interval > 0.0)
                .ok_or_else(|| SearchError::ParsingError {
                    pointer: pointer_for(pointer, "interval"),
                    detail: "a composite histogram source needs a positive interval".into(),
                })?;
            Ok(CompositeSource::Histogram {
                name: name.clone(),
                field,
                interval,
            })
        }
        "date_histogram" => {
            let interval = match (config.get("fixed_interval"), config.get("calendar_interval")) {
                (Some(value), None) => {
                    let text = value.as_str().unwrap_or_default();
                    DateInterval::FixedMillis(
                        super::date_histogram::parse_fixed_interval(text)?,
                    )
                }
                (None, Some(value)) => {
                    let text = value.as_str().unwrap_or_default();
                    DateInterval::Calendar(CalendarInterval::parse(text).ok_or_else(|| {
                        SearchError::IllegalArgument {
                            reason: format!(
                                "calendar_interval [{text}] is not one of 1s|1m|1h|1d|1w|1M|1q|1y"
                            ),
                        }
                    })?)
                }
                _ => {
                    return Err(SearchError::ParsingError {
                        pointer: pointer_for(pointer, "date_histogram"),
                        detail: "a composite date_histogram source needs exactly one interval"
                            .into(),
                    })
                }
            };
            Ok(CompositeSource::DateHistogram {
                name: name.clone(),
                field,
                interval,
            })
        }
        other => Err(SearchError::UnsupportedOperation {
            clause: "composite".into(),
            detail: format!(
                "composite source [{other}] is not implemented; terms, histogram and \
                 date_histogram are"
            ),
        }),
    }
}

fn parse_order(pointer: &str, value: Option<&Value>) -> Result<Vec<BucketOrder>, SearchError> {
    let Some(value) = value else {
        return Ok(vec![BucketOrder::CountDesc]);
    };
    let entries: Vec<&Value> = match value {
        Value::Array(items) => items.iter().collect(),
        other => vec![other],
    };
    let mut out = Vec::new();
    for (index, entry) in entries.iter().enumerate() {
        let at = if entries.len() > 1 {
            pointer_for(pointer, &index.to_string())
        } else {
            pointer.to_string()
        };
        match entry {
            Value::String(text) => out.push(parse_order_string(&at, text)?),
            Value::Object(map) => {
                if map.len() != 1 {
                    return Err(SearchError::ParsingError {
                        pointer: at,
                        detail: "order accepts exactly one key".into(),
                    });
                }
                let (key, direction) = map.iter().next().expect("one entry");
                let direction = direction.as_str().unwrap_or("asc");
                out.push(parse_order_pair(&at, key, direction)?);
            }
            other => {
                return Err(SearchError::ParsingError {
                    pointer: at,
                    detail: format!("order must be a string or object, got {}", json_kind(other)),
                })
            }
        }
    }
    Ok(out)
}

fn parse_order_string(pointer: &str, text: &str) -> Result<BucketOrder, SearchError> {
    match text {
        "_count" | "_count:desc" => Ok(BucketOrder::CountDesc),
        "_count:asc" => Ok(BucketOrder::CountAsc),
        "_key" | "_key:asc" | "_term" | "_term:asc" => Ok(BucketOrder::KeyAsc),
        "_key:desc" | "_term:desc" => Ok(BucketOrder::KeyDesc),
        other => match other.split_once(':') {
            Some((path, direction)) => parse_order_pair(pointer, path, direction),
            None => Ok(BucketOrder::SubAgg {
                path: other.split('.').map(str::to_string).collect(),
                desc: false,
            }),
        },
    }
}

fn parse_order_pair(
    pointer: &str,
    key: &str,
    direction: &str,
) -> Result<BucketOrder, SearchError> {
    let desc = match direction {
        "asc" => false,
        "desc" => true,
        other => {
            return Err(SearchError::ParsingError {
                pointer: pointer.into(),
                detail: format!("order direction [{other}] is not asc|desc"),
            })
        }
    };
    match key {
        "_count" => Ok(if desc {
            BucketOrder::CountDesc
        } else {
            BucketOrder::CountAsc
        }),
        "_key" | "_term" => Ok(if desc {
            BucketOrder::KeyDesc
        } else {
            BucketOrder::KeyAsc
        }),
        path => Ok(BucketOrder::SubAgg {
            path: path.split('.').map(str::to_string).collect(),
            desc,
        }),
    }
}

fn required_field(
    pointer: &str,
    body: &serde_json::Map<String, Value>,
) -> Result<String, SearchError> {
    body.get("field")
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| SearchError::ParsingError {
            pointer: pointer_for(pointer, "field"),
            detail: "an aggregation needs a field".into(),
        })
}

fn optional_u32(
    pointer: &str,
    body: &serde_json::Map<String, Value>,
    key: &str,
) -> Result<Option<u32>, SearchError> {
    match body.get(key) {
        None => Ok(None),
        Some(value) => value
            .as_u64()
            .and_then(|value| u32::try_from(value).ok())
            .map(Some)
            .ok_or_else(|| SearchError::ParsingError {
                pointer: pointer_for(pointer, key),
                detail: "expected a non-negative integer".into(),
            }),
    }
}

fn optional_term(
    pointer: &str,
    body: &serde_json::Map<String, Value>,
) -> Result<Option<TermValue>, SearchError> {
    match body.get("missing") {
        None => Ok(None),
        Some(value) => Ok(Some(TermValue::from_json(
            &pointer_for(pointer, "missing"),
            value,
        )?)),
    }
}

fn json_f64_list(
    pointer: &str,
    key: &str,
    value: &Value,
) -> Result<Vec<f64>, SearchError> {
    let values = value.as_array().ok_or_else(|| SearchError::ParsingError {
        pointer: pointer_for(pointer, key),
        detail: format!("[{key}] must be an array of numbers"),
    })?;
    values
        .iter()
        .enumerate()
        .map(|(index, value)| {
            value.as_f64().ok_or_else(|| SearchError::ParsingError {
                pointer: pointer_for(&pointer_for(pointer, key), &index.to_string()),
                detail: "expected a number".into(),
            })
        })
        .collect()
}

fn parse_bounds_i64(
    pointer: &str,
    value: Option<&Value>,
) -> Result<Option<(i64, i64)>, SearchError> {
    let Some(value) = value else {
        return Ok(None);
    };
    let map = value.as_object().ok_or_else(|| SearchError::ParsingError {
        pointer: pointer_for(pointer, "extended_bounds"),
        detail: "extended_bounds must be an object".into(),
    })?;
    let min = map.get("min").and_then(Value::as_i64);
    let max = map.get("max").and_then(Value::as_i64);
    match (min, max) {
        (Some(min), Some(max)) => Ok(Some((min, max))),
        _ => Err(SearchError::ParsingError {
            pointer: pointer_for(pointer, "extended_bounds"),
            detail: "extended_bounds needs integer min and max epoch milliseconds".into(),
        }),
    }
}

fn parse_bounds_f64(
    pointer: &str,
    value: Option<&Value>,
) -> Result<Option<(f64, f64)>, SearchError> {
    let Some(value) = value else {
        return Ok(None);
    };
    let map = value.as_object().ok_or_else(|| SearchError::ParsingError {
        pointer: pointer_for(pointer, "extended_bounds"),
        detail: "extended_bounds must be an object".into(),
    })?;
    match (
        map.get("min").and_then(Value::as_f64),
        map.get("max").and_then(Value::as_f64),
    ) {
        (Some(min), Some(max)) => Ok(Some((min, max))),
        _ => Err(SearchError::ParsingError {
            pointer: pointer_for(pointer, "extended_bounds"),
            detail: "extended_bounds needs numeric min and max".into(),
        }),
    }
}

/// Parse a `time_zone` into a fixed UTC offset in minutes.
///
/// A fixed offset (`+02:00`, `-05:00`, `UTC`, `Z`) is exact; a named IANA zone
/// needs a tzdata table this build does not ship, so it is refused by name
/// instead of silently bucketing in UTC.
fn parse_time_zone(value: &Value) -> Result<i32, SearchError> {
    let text = value.as_str().ok_or_else(|| SearchError::ParsingError {
        pointer: "/time_zone".into(),
        detail: "time_zone must be a string".into(),
    })?;
    match text {
        "UTC" | "Z" | "Etc/UTC" => return Ok(0),
        _ => {}
    }
    let bytes = text.as_bytes();
    if bytes.len() == 6 && (bytes[0] == b'+' || bytes[0] == b'-') && bytes[3] == b':' {
        let hours: i32 = text[1..3].parse().map_err(|_| SearchError::ParsingError {
            pointer: "/time_zone".into(),
            detail: format!("time_zone [{text}] has a non-numeric hour offset"),
        })?;
        let minutes: i32 =
            text[4..6]
                .parse()
                .map_err(|_| SearchError::ParsingError {
                    pointer: "/time_zone".into(),
                    detail: format!("time_zone [{text}] has a non-numeric minute offset"),
                })?;
        if hours > 23 || minutes > 59 {
            return Err(SearchError::ParsingError {
                pointer: "/time_zone".into(),
                detail: format!("time_zone [{text}] is outside the valid offset range"),
            });
        }
        let total = hours * 60 + minutes;
        return Ok(if bytes[0] == b'-' { -total } else { total });
    }
    Err(SearchError::UnsupportedOperation {
        clause: "time_zone".into(),
        detail: format!(
            "named time zone [{text}] needs a tzdata table this build does not ship; use a fixed \
             offset such as +03:00 or UTC"
        ),
    })
}

fn parse_offset_millis(text: &str) -> Result<i64, SearchError> {
    if text.starts_with('+') || text.starts_with('-') {
        // A time offset alone, e.g. `+06:00`.
        let zone = parse_time_zone(&Value::String(text.to_string()))?;
        return Ok(i64::from(zone) * 60_000);
    }
    super::date_histogram::parse_fixed_interval(text)
}

fn allow_keys(
    pointer: &str,
    body: &serde_json::Map<String, Value>,
    allowed: &[&str],
    kind: &str,
) -> Result<(), SearchError> {
    for key in body.keys() {
        if matches!(key.as_str(), "aggs" | "aggregations" | "meta") {
            continue;
        }
        if !allowed.contains(&key.as_str()) {
            return Err(SearchError::UnsupportedOperation {
                clause: key.clone(),
                detail: format!(
                    "parameter [{key}] on aggregation [{kind}] at {pointer} is not implemented; \
                     it is refused rather than ignored"
                ),
            });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn parse(body: Value) -> BTreeMap<String, Aggregation> {
        parse_aggregations("", &body).expect("parses")
    }

    #[test]
    fn terms_parses_the_documented_parameter_set() {
        let aggs = parse(json!({
            "k": {"terms": {
                "field": "kind",
                "size": 3,
                "shard_size": 5,
                "min_doc_count": 2,
                "missing": "none",
                "order": [{"_key": "asc"}],
                "meta": {"x": 1},
                "aggs": {"m": {"avg": {"field": "n"}}}
            }}
        }));
        match &aggs["k"] {
            Aggregation::Terms {
                size,
                shard_size,
                min_doc_count,
                order,
                aggs: sub,
                ..
            } => {
                assert_eq!(*size, 3);
                assert_eq!(*shard_size, Some(5));
                assert_eq!(*min_doc_count, 2);
                assert_eq!(order, &vec![BucketOrder::KeyAsc]);
                assert!(sub.contains_key("m"));
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn every_documented_bucket_family_parses() {
        let aggs = parse(json!({
            "d": {"date_histogram": {"field": "ts", "calendar_interval": "1M", "time_zone": "+03:00", "offset": "1h", "extended_bounds": {"min": 0, "max": 10}}},
            "h": {"histogram": {"field": "n", "interval": 10, "offset": 5, "extended_bounds": {"min": 0, "max": 100}}},
            "r": {"range": {"field": "n", "ranges": [{"to": 10}, {"from": 10, "to": 20, "key": "mid"}]}},
            "f": {"filter": {"term": {"kind": "a"}}},
            "fs": {"filters": {"filters": {"a": {"term": {"kind": "a"}}}}},
            "n": {"nested": {"path": "comments"}},
            "rn": {"reverse_nested": {}},
            "mi": {"missing": {"field": "kind"}},
            "c": {"composite": {"size": 2, "sources": [{"k": {"terms": {"field": "kind"}}}, {"h": {"histogram": {"field": "n", "interval": 5}}}], "after": {"k": "a"}}}
        }));
        assert_eq!(aggs.len(), 9);
    }

    #[test]
    fn every_metric_family_parses_and_configures() {
        let aggs = parse(json!({
            "e": {"extended_stats": {"field": "n", "sigma": 3}},
            "c": {"cardinality": {"field": "k", "precision_threshold": 1000}},
            "p": {"percentiles": {"field": "n", "percents": [50, 99], "compression": 200}},
            "pr": {"percentile_ranks": {"field": "n", "values": [10, 20]}},
            "t": {"top_hits": {"size": 2, "sort": [{"n": "desc"}]}}
        }));
        match &aggs["p"] {
            Aggregation::Metric { config, .. } => {
                assert_eq!(config.percents, vec![50.0, 99.0]);
                assert_eq!(config.compression, 200.0);
            }
            other => panic!("{other:?}"),
        }
        assert!(matches!(aggs["t"], Aggregation::Metric { kind: MetricKind::TopHits, .. }));
    }

    #[test]
    fn every_pipeline_family_parses() {
        let aggs = parse(json!({
            "s": {"terms": {"field": "k"}, "aggs": {"total": {"sum": {"field": "n"}}}},
            "avg": {"avg_bucket": {"buckets_path": "s>total"}},
            "d": {"derivative": {"buckets_path": "s>total"}},
            "cs": {"cumulative_sum": {"buckets_path": "s>total"}},
            "mf": {"moving_fn": {"buckets_path": "s>total", "window": 2, "script": "MovingFunctions.sum(values)"}},
            "bs": {"bucket_script": {"buckets_path": {"t": "s>total"}, "script": "t * 2"}},
            "sel": {"bucket_selector": {"buckets_path": {"t": "s>total"}, "script": "t > 1"}}
        }));
        assert!(matches!(aggs["avg"], Aggregation::Pipeline(Pipeline { kind: PipelineKind::AvgBucket, .. })));
        assert!(matches!(aggs["mf"], Aggregation::Pipeline(Pipeline { kind: PipelineKind::MovingFn, moving_fn: Some(MovingFunction::Sum), .. })));
    }

    #[test]
    fn an_unknown_aggregation_is_refused_by_name() {
        let error = parse_aggregations("", &json!({"x": {"nope": {"field": "k"}}}))
            .unwrap_err();
        assert!(matches!(error, SearchError::UnknownAggregation { ref name } if name == "nope"));
    }

    #[test]
    fn a_scripted_aggregation_is_refused_by_name() {
        let error = parse_aggregations(
            "",
            &json!({"x": {"terms": {"field": "k", "script": "doc['k'].value"}}}),
        )
        .unwrap_err();
        assert!(matches!(
            error,
            SearchError::UnsupportedOperation { ref clause, .. } if clause == "script"
        ));
        let error = parse_aggregations(
            "",
            &json!({"x": {"scripted_metric": {"init_script": "state"}}}),
        )
        .unwrap_err();
        assert!(matches!(
            error,
            SearchError::UnsupportedOperation { ref clause, .. } if clause == "scripted_metric"
        ));
    }

    #[test]
    fn a_later_increment_family_is_refused_by_name() {
        for family in ["significant_terms", "geo_bounds", "rare_terms", "serial_diff"] {
            let error = parse_aggregations(
                "",
                &json!({"x": {family: {"field": "k"}}}),
            )
            .unwrap_err();
            assert!(
                matches!(
                    error,
                    SearchError::UnsupportedOperation { ref clause, .. } if clause == family
                ),
                "{family}: {error}"
            );
        }
    }

    #[test]
    fn a_named_time_zone_is_refused_instead_of_bucketing_in_utc() {
        let error = parse_aggregations(
            "",
            &json!({"d": {"date_histogram": {"field": "ts", "calendar_interval": "1d", "time_zone": "Europe/Moscow"}}}),
        )
        .unwrap_err();
        assert!(matches!(
            error,
            SearchError::UnsupportedOperation { ref clause, .. } if clause == "time_zone"
        ));
    }

    #[test]
    fn an_unknown_aggregation_parameter_is_refused() {
        let error = parse_aggregations(
            "",
            &json!({"k": {"terms": {"field": "kind", "include": "a.*"}}}),
        )
        .unwrap_err();
        assert!(matches!(
            error,
            SearchError::UnsupportedOperation { ref clause, .. } if clause == "include"
        ));
    }

    #[test]
    fn nesting_depth_is_bounded() {
        let mut body = json!({"m": {"value_count": {"field": "n"}}});
        for index in 0..(MAX_DEPTH + 2) {
            body = json!({format!("level{index}"): {"filter": {"match_all": {}}, "aggs": body}});
        }
        let error = parse_aggregations("", &body).unwrap_err();
        assert!(
            error.to_string().contains("nesting depth"),
            "{error}"
        );
    }

    #[test]
    fn a_bad_moving_function_is_refused_by_name() {
        let error = parse_aggregations(
            "",
            &json!({"mf": {"moving_fn": {"buckets_path": "s>total", "window": 2, "script": "MovingFunctions.median(values)"}}}),
        )
        .unwrap_err();
        assert!(matches!(
            error,
            SearchError::UnsupportedOperation { ref clause, .. } if clause == "moving_fn.script"
        ));
    }
}
