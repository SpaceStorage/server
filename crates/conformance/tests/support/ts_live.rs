//! Shared live time-series harness (021 T019; FR-110/FR-111; R21).
//!
//! Every `ts_*` conformance module uses this to:
//!
//! 1. boot an in-process complete-product node backed by a fresh
//!    [`ContainerCatalog`] (real protocol/node wiring arrives with the protocol
//!    surfaces in Phase 5);
//! 2. create a `timeseries` container from the **explicit field list** of
//!    `contracts/type-registration.md` §1 — the `l3-timeseries.def` fixture is
//!    documentation, never a parsed loader;
//! 3. ingest a fixture through the catalog;
//! 4. compare engine results against an independent in-memory ground truth:
//!    per-series sorted samples plus reference evaluators for `range`,
//!    `aggregate_window`, `downsample`, `last`, the anchored matcher, the pinned
//!    function/aggregation sets and the binary/vector-matching operators;
//! 5. generate the deterministic `ts-perf-v1` fixture pinned in `tasks.md`.
//!
//! The ground truth is deliberately written as plain Rust over `f64`/`i64` so it
//! shares no code with the engine under test.

#![cfg(feature = "complete-product")]

use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};

use regex::Regex;
use serde_json::json;
use spacestorage_query::AggFn;
use spacestorage_timeseries::{
    AggregateArgs, AggregateResult, AppendAck, AppendArgs, AppendSeries, DownsampleArgs,
    DownsampleResult, EngineConfig, FixedClock, FlushOutcome, Labels, LastResult, MergeOutcome,
    RangeResult, RetentionResult, Sample as EngineSample, Selector, TimeSeriesEngine,
    TimeSeriesOptions, Tombstone,
};
use spacestorage_types::{
    ContainerCatalog, ContainerSchema, Field, L3Model, StorageModeChoice, ValueDomain,
};

/// The explicit container field list (`contracts/type-registration.md` §1):
/// timestamp, host label materialised as a field, and one float value field.
pub const TS_FIELDS: &[(&str, &str, bool)] = &[
    ("ts", "timestamp", false),
    ("host", "utf8", false),
    ("value", "float64", false),
];

/// The canonical container schema built from [`TS_FIELDS`].
pub fn timeseries_schema() -> ContainerSchema {
    ContainerSchema {
        fields: TS_FIELDS
            .iter()
            .map(|(name, domain, nullable)| Field {
                name: (*name).into(),
                domain: domain_from_name(domain),
                nullable: *nullable,
            })
            .collect(),
    }
}

fn domain_from_name(name: &str) -> ValueDomain {
    match name {
        "timestamp" => ValueDomain::Timestamp,
        "utf8" => ValueDomain::Utf8,
        "float64" => ValueDomain::Float64,
        "histogram" => ValueDomain::Histogram,
        other => panic!("unknown fixture domain {other}"),
    }
}

/// The fields of a container whose default value field carries the additive
/// native-histogram domain (`021` US7).
pub const TS_HISTOGRAM_FIELDS: &[(&str, &str, bool)] = &[
    ("ts", "timestamp", false),
    ("host", "utf8", false),
    ("value", "histogram", false),
];

/// The histogram container schema built from [`TS_HISTOGRAM_FIELDS`].
pub fn histogram_schema() -> ContainerSchema {
    ContainerSchema {
        fields: TS_HISTOGRAM_FIELDS
            .iter()
            .map(|(name, domain, nullable)| Field {
                name: (*name).into(),
                domain: domain_from_name(domain),
                nullable: *nullable,
            })
            .collect(),
    }
}

/// One ground-truth sample.
#[derive(Debug, Clone, PartialEq)]
pub struct Sample {
    pub ts: i64,
    pub value: f64,
}

impl Sample {
    pub fn new(ts: i64, value: f64) -> Self {
        Self { ts, value }
    }
}

/// One ground-truth series: canonical labels plus timestamp-sorted samples.
#[derive(Debug, Clone, PartialEq)]
pub struct Series {
    pub labels: BTreeMap<String, String>,
    pub samples: Vec<Sample>,
}

impl Series {
    pub fn new(
        labels: impl IntoIterator<Item = (String, String)>,
        mut samples: Vec<Sample>,
    ) -> Self {
        samples.sort_by_key(|sample| sample.ts);
        Self {
            labels: labels.into_iter().collect(),
            samples,
        }
    }

    /// `__name__`, or `""` when absent.
    pub fn metric_name(&self) -> &str {
        self.labels
            .get("__name__")
            .map(String::as_str)
            .unwrap_or("")
    }

    /// Canonical, injective label key (`name\x00value\xff` order).
    pub fn key(&self) -> String {
        labels_key(&self.labels)
    }

    /// Whether every matcher accepts this series.
    pub fn matches(&self, matchers: &[Matcher]) -> bool {
        matchers.iter().all(|matcher| matcher.matches(&self.labels))
    }
}

/// Canonical label key: names and values are escaped by the separator pair, so
/// `a=b, c=d` cannot collide with `a=b\x00c=d`.
pub fn labels_key(labels: &BTreeMap<String, String>) -> String {
    let mut out = String::new();
    for (name, value) in labels {
        out.push_str(name);
        out.push('\u{0}');
        out.push_str(value);
        out.push('\u{ff}');
    }
    out
}

/// The four Prometheus matcher operators, fully anchored (`021` R7).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MatchOp {
    Eq,
    NotEq,
    Regex,
    NotRegex,
}

/// One parsed label matcher.
#[derive(Debug, Clone)]
pub struct Matcher {
    pub label: String,
    pub op: MatchOp,
    pub value: String,
    regex: Option<Regex>,
}

impl Matcher {
    /// Parse `name=value`, `name!=value`, `name=~regex` or `name!~regex`.
    pub fn parse(text: &str) -> Result<Self, String> {
        let (op, at) = if let Some(at) = text.find("!~") {
            (MatchOp::NotRegex, at)
        } else if let Some(at) = text.find("=~") {
            (MatchOp::Regex, at)
        } else if let Some(at) = text.find("!=") {
            (MatchOp::NotEq, at)
        } else if let Some(at) = text.find('=') {
            (MatchOp::Eq, at)
        } else {
            return Err(format!("matcher {text:?} has no operator"));
        };
        let label = text[..at].trim();
        if label.is_empty() {
            return Err(format!("matcher {text:?} has an empty label"));
        }
        let raw = &text[at
            + if op == MatchOp::Eq || op == MatchOp::NotEq {
                1
            } else {
                2
            }..];
        // Prometheus writes matcher values quoted (`label="value"`,
        // `label=~"regex"`); accept the quoted and bare forms alike. Only a
        // matching pair is stripped, so a lone quote stays a literal.
        let value = raw
            .strip_prefix('"')
            .and_then(|rest| rest.strip_suffix('"'))
            .unwrap_or(raw);
        let regex = match op {
            MatchOp::Regex | MatchOp::NotRegex => {
                Some(Regex::new(&format!("^(?:{value})$")).map_err(|e| e.to_string())?)
            }
            _ => None,
        };
        Ok(Self {
            label: label.to_string(),
            op,
            value: value.to_string(),
            regex,
        })
    }

    /// Whether the matcher accepts `labels` (missing label = empty value).
    pub fn matches(&self, labels: &BTreeMap<String, String>) -> bool {
        let actual = labels.get(&self.label).map(String::as_str).unwrap_or("");
        match self.op {
            MatchOp::Eq => actual == self.value,
            MatchOp::NotEq => actual != self.value,
            MatchOp::Regex => self.regex.as_ref().is_some_and(|re| re.is_match(actual)),
            MatchOp::NotRegex => !self.regex.as_ref().is_some_and(|re| re.is_match(actual)),
        }
    }
}

/// Parse a matcher list; any malformed matcher is a refusal, not a skip.
pub fn parse_matchers<'a>(
    texts: impl IntoIterator<Item = &'a str>,
) -> Result<Vec<Matcher>, String> {
    texts.into_iter().map(Matcher::parse).collect()
}

/// A stale marker is the Prometheus stale-NaN bit pattern (`021` FR-060).
pub fn is_stale_marker(value: f64) -> bool {
    value.to_bits() == 0x7ff0_0000_0000_0002
}

/// The in-memory ground truth: series sorted by canonical label key.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct GroundTruth {
    pub series: Vec<Series>,
}

impl GroundTruth {
    /// Sort series by label key; samples must already be sorted per series.
    pub fn new(mut series: Vec<Series>) -> Self {
        series.sort_by_key(Series::key);
        Self { series }
    }

    pub fn series_count(&self) -> usize {
        self.series.len()
    }

    pub fn sample_count(&self) -> usize {
        self.series.iter().map(|series| series.samples.len()).sum()
    }

    /// `range` reference: matching series, each clipped to `[from, to]` and
    /// ordered by timestamp; a series with no sample in the window is omitted.
    pub fn range(&self, matchers: &[Matcher], from: i64, to: i64) -> Vec<Series> {
        self.series
            .iter()
            .filter(|series| series.matches(matchers))
            .filter_map(|series| {
                let samples: Vec<Sample> = series
                    .samples
                    .iter()
                    .filter(|sample| (from..=to).contains(&sample.ts))
                    .filter(|sample| !is_stale_marker(sample.value))
                    .cloned()
                    .collect();
                (!samples.is_empty()).then(|| Series {
                    labels: series.labels.clone(),
                    samples,
                })
            })
            .collect()
    }

    /// `last` reference: the newest sample per matching series at or before
    /// `at`, within `lookback_ms`. A stale marker is the newest sample from its
    /// timestamp until a fresh sample arrives, so a marker **ends** the series'
    /// contribution rather than being skipped (`021` FR-119).
    pub fn last(
        &self,
        matchers: &[Matcher],
        at: i64,
        lookback_ms: i64,
    ) -> Vec<(BTreeMap<String, String>, Sample)> {
        self.series
            .iter()
            .filter(|series| series.matches(matchers))
            .filter_map(|series| {
                series
                    .samples
                    .iter()
                    .rev()
                    .find(|sample| sample.ts <= at && sample.ts >= at - lookback_ms)
                    .filter(|sample| !is_stale_marker(sample.value))
                    .map(|sample| (series.labels.clone(), sample.clone()))
            })
            .collect()
    }

    /// `aggregate_window` reference: one sample per epoch-aligned window
    /// (`021` R25: `start = ts - ts.rem_euclid(window_ms)`) for each matching
    /// series.
    pub fn aggregate_window(
        &self,
        matchers: &[Matcher],
        from: i64,
        to: i64,
        window_ms: i64,
        func: &str,
    ) -> Result<Vec<Series>, String> {
        self.aggregate_window_parameterised(matchers, from, to, window_ms, func, None)
    }

    /// The same reference with the `quantile` parameter (`021` FR-061); the plain
    /// name cannot carry `q`, so the parameterised call is separate.
    pub fn aggregate_window_quantile(
        &self,
        matchers: &[Matcher],
        from: i64,
        to: i64,
        window_ms: i64,
        q: f64,
    ) -> Result<Vec<Series>, String> {
        self.aggregate_window_parameterised(matchers, from, to, window_ms, "quantile", Some(q))
    }

    fn aggregate_window_parameterised(
        &self,
        matchers: &[Matcher],
        from: i64,
        to: i64,
        window_ms: i64,
        func: &str,
        quantile_q: Option<f64>,
    ) -> Result<Vec<Series>, String> {
        if window_ms <= 0 {
            return Err(format!("window {window_ms} must be positive"));
        }
        let mut out = Vec::new();
        for series in self.series.iter().filter(|series| series.matches(matchers)) {
            let mut windows: BTreeMap<i64, Vec<f64>> = BTreeMap::new();
            for sample in &series.samples {
                if sample.ts < from || sample.ts > to || is_stale_marker(sample.value) {
                    continue;
                }
                let start = sample.ts - sample.ts.rem_euclid(window_ms);
                windows.entry(start).or_default().push(sample.value);
            }
            let samples: Vec<Sample> = windows
                .into_iter()
                .filter_map(|(start, values)| {
                    aggregate_instant_parameterised(func, &values, quantile_q)
                        .map(|value| Sample { ts: start, value })
                })
                .collect();
            if !samples.is_empty() {
                out.push(Series {
                    labels: series.labels.clone(),
                    samples,
                });
            }
        }
        Ok(out)
    }

    /// `downsample` reference: one aggregate per epoch-aligned `interval_ms`
    /// bucket, labelled with the requested `resolution` and with the metric name
    /// suffixed `"<name>:<fn>"` so several functions cannot collide (`021`
    /// FR-118/FR-122).
    pub fn downsample(
        &self,
        matchers: &[Matcher],
        from: i64,
        to: i64,
        interval_ms: i64,
        func: &str,
        resolution: &str,
    ) -> Result<Vec<Series>, String> {
        let mut output = self.aggregate_window(matchers, from, to, interval_ms, func)?;
        for series in &mut output {
            let name = series
                .labels
                .get("__name__")
                .map(|name| name.to_string())
                .unwrap_or_else(|| "rollup".to_string());
            series
                .labels
                .insert("__name__".to_string(), format!("{name}:{func}"));
            series
                .labels
                .insert("resolution".to_string(), resolution.to_string());
        }
        Ok(output)
    }
}

/// Scalar aggregation reference for the pinned aggregation set. `None` means
/// "not a scalar aggregation" (`topk`/`bottomk`/`limitk`/`count_values` and the
/// per-point `zscore` are separate helpers).
pub fn aggregate_instant(func: &str, values: &[f64]) -> Option<f64> {
    aggregate_instant_parameterised(func, values, None)
}

/// The parameterised form: `quantile` needs its `q` (`021` FR-061).
pub fn aggregate_instant_parameterised(
    func: &str,
    values: &[f64],
    quantile_q: Option<f64>,
) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    let n = values.len() as f64;
    let sum: f64 = values.iter().sum();
    Some(match func {
        "count" => n,
        "sum" => sum,
        "avg" => sum / n,
        "min" => values.iter().copied().fold(f64::INFINITY, f64::min),
        "max" => values.iter().copied().fold(f64::NEG_INFINITY, f64::max),
        "stddev" => variance(values).sqrt(),
        "stdvar" => variance(values),
        "median" => quantile(0.5, values),
        "quantile" => match quantile_q {
            Some(q) => quantile(q, values),
            // The name alone is not enough: `quantile` carries its `q`.
            None => return None,
        },
        "any" => values[0],
        "sum2" => values.iter().map(|value| value * value).sum(),
        "geomean" => {
            // Guard against zero/negative values the way MetricsQL documents:
            // the reference fixture is strictly positive.
            if values.iter().any(|value| *value <= 0.0) {
                return None;
            }
            (values.iter().map(|value| value.ln()).sum::<f64>() / n).exp()
        }
        "group" => 1.0,
        _ => return None,
    })
}

/// `topk`/`bottomk`/`limitk` selection reference: `k` values, largest first for
/// `topk`, smallest first for `bottomk`, declaration order for `limitk`.
pub fn select_k(values: &[f64], k: usize, ascending: bool) -> Vec<f64> {
    let mut sorted = values.to_vec();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    if ascending {
        sorted.truncate(k);
    } else {
        sorted.reverse();
        sorted.truncate(k);
    }
    sorted
}

/// `count_values` reference: value → count, keyed by the rendered value.
pub fn count_values(values: &[f64]) -> BTreeMap<String, usize> {
    let mut out = BTreeMap::new();
    for value in values {
        *out.entry(format!("{value}")).or_insert(0) += 1;
    }
    out
}

/// `zscore` reference: per-point `(x - mean) / stddev`; an all-equal vector has
/// z-score 0 for every point instead of a division by zero.
pub fn zscore_values(values: &[f64]) -> Vec<f64> {
    let mean = values.iter().sum::<f64>() / values.len() as f64;
    let sd = variance(values).sqrt();
    if sd == 0.0 {
        return vec![0.0; values.len()];
    }
    values.iter().map(|value| (value - mean) / sd).collect()
}

fn variance(values: &[f64]) -> f64 {
    let mean = values.iter().sum::<f64>() / values.len() as f64;
    values
        .iter()
        .map(|value| (value - mean) * (value - mean))
        .sum::<f64>()
        / values.len() as f64
}

/// Linear-interpolated quantile over an unsorted slice (Prometheus
/// `quantile_over_time` semantics).
pub fn quantile(q: f64, values: &[f64]) -> f64 {
    let mut sorted = values.to_vec();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    if sorted.is_empty() {
        return f64::NAN;
    }
    let rank = q.clamp(0.0, 1.0) * (sorted.len() - 1) as f64;
    let lower = rank.floor() as usize;
    let upper = rank.ceil() as usize;
    if lower == upper {
        return sorted[lower];
    }
    let weight = rank - lower as f64;
    sorted[lower] * (1.0 - weight) + sorted[upper] * weight
}

/// The pinned 40-function set as a `*_over_time`-style reference over one
/// series/window. `None` means "not covered by this reference evaluator" — the
/// conformance modules that need it assert the gap rather than approximate it.
///
/// `at` is the evaluation instant (`predict_linear` anchors its fit there) and
/// `horizon_seconds` is the call's second argument, never an absolute time.
pub fn eval_range_function(
    name: &str,
    samples: &[Sample],
    range_ms: i64,
    at: i64,
    quantile_arg: Option<f64>,
    horizon_seconds: Option<f64>,
) -> Option<f64> {
    let inside: Vec<Sample> = samples
        .iter()
        .filter(|sample| !is_stale_marker(sample.value))
        .cloned()
        .collect();
    let values: Vec<f64> = inside.iter().map(|sample| sample.value).collect();
    if values.is_empty() {
        return None;
    }
    let first = inside.first().expect("non-empty");
    let last = inside.last().expect("non-empty");
    let seconds = range_ms as f64 / 1000.0;
    let slope = |samples: &[Sample]| -> f64 {
        let n = samples.len() as f64;
        if n < 2.0 {
            return 0.0;
        }
        let mean_t = samples.iter().map(|s| s.ts as f64).sum::<f64>() / n;
        let mean_v = samples.iter().map(|s| s.value).sum::<f64>() / n;
        let mut num = 0.0;
        let mut den = 0.0;
        for sample in samples {
            let dt = sample.ts as f64 - mean_t;
            num += dt * (sample.value - mean_v);
            den += dt * dt;
        }
        if den == 0.0 {
            0.0
        } else {
            num / den * 1000.0
        }
    };
    Some(match name {
        "rate" => (last.value - first.value) / seconds,
        "increase" => last.value - first.value,
        "delta" => last.value - first.value,
        "irate" | "idelta" => {
            let previous = inside.get(inside.len().saturating_sub(2))?;
            let dv = last.value - previous.value;
            if name == "idelta" {
                dv
            } else {
                let dt = (last.ts - previous.ts) as f64 / 1000.0;
                if dt == 0.0 {
                    return None;
                } else {
                    dv / dt
                }
            }
        }
        "deriv" => slope(&inside),
        "predict_linear" => predict_linear_reference(&inside, at, horizon_seconds?)?,
        "avg_over_time" | "range_avg" => values.iter().sum::<f64>() / values.len() as f64,
        "sum_over_time" | "range_sum" => values.iter().sum(),
        "min_over_time" | "range_min" => values.iter().copied().fold(f64::INFINITY, f64::min),
        "max_over_time" | "range_max" => values.iter().copied().fold(f64::NEG_INFINITY, f64::max),
        "count_over_time" => values.len() as f64,
        "last_over_time" => last.value,
        "first_over_time" => first.value,
        "present_over_time" => 1.0,
        "absent_over_time" => absent_over_time(samples),
        "stddev_over_time" | "range_stddev" => variance(&values).sqrt(),
        "stdvar_over_time" | "range_stdvar" => variance(&values),
        "quantile_over_time" | "range_quantile" => quantile(quantile_arg.unwrap_or(0.5), &values),
        "median_over_time" => quantile(0.5, &values),
        _ => return None,
    })
}

/// Prometheus `predict_linear` reference: least-squares fit with time in seconds
/// from the evaluation instant `at`, extrapolated `horizon_seconds` past it.
///
/// Written as an explicit two-pass computation so it shares no structure with
/// the kernel.
pub fn predict_linear_reference(samples: &[Sample], at: i64, horizon_seconds: f64) -> Option<f64> {
    let inside: Vec<&Sample> = samples
        .iter()
        .filter(|sample| !is_stale_marker(sample.value))
        .collect();
    let first = *inside.first()?;
    if inside.len() < 2 {
        return Some(first.value);
    }
    let n = inside.len() as f64;
    let xs: Vec<f64> = inside
        .iter()
        .map(|sample| (sample.ts - at) as f64 / 1000.0)
        .collect();
    let ys: Vec<f64> = inside.iter().map(|sample| sample.value).collect();
    let mean_x = xs.iter().sum::<f64>() / n;
    let mean_y = ys.iter().sum::<f64>() / n;
    let covariance: f64 = xs
        .iter()
        .zip(ys.iter())
        .map(|(x, y)| (x - mean_x) * (y - mean_y))
        .sum();
    let spread: f64 = xs.iter().map(|x| (x - mean_x) * (x - mean_x)).sum();
    let slope = if spread == 0.0 {
        0.0
    } else {
        covariance / spread
    };
    let intercept = mean_y - slope * mean_x;
    Some(intercept + slope * horizon_seconds)
}

/// `running_*` reference (`021` FR-062): one output sample per input sample,
/// holding the prefix fold from the series start through that timestamp. A stale
/// marker neither contributes nor emits and never resets the prefix.
pub fn running_reference(func: &str, samples: &[Sample]) -> Option<Vec<Sample>> {
    let mut out = Vec::new();
    let mut prefix: Vec<f64> = Vec::new();
    for sample in samples {
        if is_stale_marker(sample.value) {
            continue;
        }
        prefix.push(sample.value);
        let value = match func {
            "running_sum" => prefix.iter().sum(),
            "running_avg" => prefix.iter().sum::<f64>() / prefix.len() as f64,
            "running_min" => prefix.iter().copied().fold(f64::INFINITY, f64::min),
            "running_max" => prefix.iter().copied().fold(f64::NEG_INFINITY, f64::max),
            _ => return None,
        };
        out.push(Sample::new(sample.ts, value));
    }
    Some(out)
}

/// `rollup*` reference (`021` FR-062): at every input timestamp, fold the
/// transformed value over `(t - window, t]` and report `min`, `avg` and `max`.
///
/// The transform is the value itself (`rollup`), the adjacent delta
/// (`rollup_delta`), that delta per second (`rollup_rate`) or `max(0, delta)`
/// (`rollup_increase`). A transform that needs a predecessor emits nothing for
/// the first sample, so the folds can be empty for a one-sample series.
pub fn rollup_reference(
    func: &str,
    samples: &[Sample],
    window_ms: i64,
) -> Option<BTreeMap<&'static str, Vec<Sample>>> {
    if window_ms <= 0 {
        return None;
    }
    let mut transformed: Vec<(i64, f64)> = Vec::new();
    let mut previous: Option<(i64, f64)> = None;
    for sample in samples {
        if is_stale_marker(sample.value) {
            continue;
        }
        let prior = previous.replace((sample.ts, sample.value));
        let value = match func {
            "rollup" => sample.value,
            "rollup_delta" | "rollup_rate" | "rollup_increase" => {
                let Some((prior_ts, prior_value)) = prior else {
                    continue;
                };
                let delta = sample.value - prior_value;
                match func {
                    "rollup_delta" => delta,
                    "rollup_increase" => delta.max(0.0),
                    _ => {
                        let seconds = (sample.ts - prior_ts) as f64 / 1000.0;
                        if seconds <= 0.0 {
                            continue;
                        }
                        delta / seconds
                    }
                }
            }
            _ => return None,
        };
        transformed.push((sample.ts, value));
    }
    let mut out = BTreeMap::new();
    for fold in ["min", "avg", "max"] {
        let mut fold_samples = Vec::new();
        for &(ts, _) in &transformed {
            let window: Vec<f64> = transformed
                .iter()
                .filter(|(other, _)| *other > ts - window_ms && *other <= ts)
                .map(|(_, value)| *value)
                .collect();
            if window.is_empty() {
                continue;
            }
            let value = match fold {
                "min" => window.iter().copied().fold(f64::INFINITY, f64::min),
                "max" => window.iter().copied().fold(f64::NEG_INFINITY, f64::max),
                _ => window.iter().sum::<f64>() / window.len() as f64,
            };
            fold_samples.push(Sample::new(ts, value));
        }
        out.insert(fold, fold_samples);
    }
    Some(out)
}

/// `absent_over_time`: 1 when the window holds no sample, 0 otherwise.
pub fn absent_over_time(samples: &[Sample]) -> f64 {
    if samples.is_empty() {
        1.0
    } else {
        0.0
    }
}

/// `histogram_quantile` over cumulative `(upper_bound, count)` buckets.
pub fn histogram_quantile(q: f64, buckets: &[(f64, f64)]) -> f64 {
    if buckets.is_empty() {
        return f64::NAN;
    }
    let total = buckets.last().expect("non-empty").1;
    let rank = q.clamp(0.0, 1.0) * total;
    let mut previous_bound = 0.0;
    let mut previous_count = 0.0;
    for (bound, count) in buckets {
        if *count >= rank {
            let width = bound - previous_bound;
            let span = count - previous_count;
            let offset = if span == 0.0 {
                0.0
            } else {
                (rank - previous_count) / span
            };
            return previous_bound + width * offset;
        }
        previous_bound = *bound;
        previous_count = *count;
    }
    buckets.last().expect("non-empty").0
}

/// `histogram_count` (the `+Inf` bucket) and `histogram_avg` from an explicit
/// sum and count.
pub fn histogram_count(buckets: &[(f64, f64)]) -> f64 {
    buckets.last().map(|(_, count)| *count).unwrap_or(0.0)
}

/// `histogram_avg` from an explicit sum and count.
pub fn histogram_avg(sum: f64, count: f64) -> f64 {
    if count == 0.0 {
        f64::NAN
    } else {
        sum / count
    }
}

/// `histogram_fraction(lower, upper, buckets)`.
pub fn histogram_fraction(lower: f64, upper: f64, buckets: &[(f64, f64)]) -> f64 {
    let total = histogram_count(buckets);
    if total == 0.0 {
        return f64::NAN;
    }
    let below = histogram_quantile_rank(lower, buckets);
    let at_upper = histogram_quantile_rank(upper, buckets);
    (at_upper - below) / total
}

fn histogram_quantile_rank(value: f64, buckets: &[(f64, f64)]) -> f64 {
    // Cumulative count at `value`, interpolating inside the containing bucket.
    let mut previous_bound = 0.0;
    let mut previous_count = 0.0;
    for (bound, count) in buckets {
        if value <= *bound {
            if *bound == previous_bound {
                return previous_count;
            }
            let ratio = (value - previous_bound) / (bound - previous_bound);
            return previous_count + (count - previous_count) * ratio;
        }
        previous_bound = *bound;
        previous_count = *count;
    }
    previous_count
}

/// Scalar binary arithmetic (`+ - * / % ^`); division by zero yields NaN, as in
/// Prometheus.
pub fn apply_arithmetic(op: &str, lhs: f64, rhs: f64) -> Option<f64> {
    Some(match op {
        "+" => lhs + rhs,
        "-" => lhs - rhs,
        "*" => lhs * rhs,
        "/" => lhs / rhs,
        "%" => lhs % rhs,
        "^" => lhs.powf(rhs),
        _ => return None,
    })
}

/// Comparison with the optional `bool` modifier: without it a false comparison
/// is dropped (`None`); with it the result is `0.0`.
pub fn apply_comparison(op: &str, lhs: f64, rhs: f64, bool_modifier: bool) -> Option<f64> {
    let result = match op {
        "==" => lhs == rhs,
        "!=" => lhs != rhs,
        ">" => lhs > rhs,
        "<" => lhs < rhs,
        ">=" => lhs >= rhs,
        "<=" => lhs <= rhs,
        _ => return None,
    };
    if bool_modifier {
        Some(f64::from(result))
    } else if result {
        Some(lhs)
    } else {
        None
    }
}

/// Set operators over label keys (`and`, `or`, `unless`).
pub fn apply_set_op(op: &str, lhs: &[String], rhs: &[String]) -> Option<Vec<String>> {
    let contains = |set: &[String], key: &String| set.contains(key);
    Some(match op {
        "and" => lhs
            .iter()
            .filter(|key| contains(rhs, key))
            .cloned()
            .collect(),
        "or" => {
            let mut out = lhs.to_vec();
            for key in rhs {
                if !out.contains(key) {
                    out.push(key.clone());
                }
            }
            out
        }
        "unless" => lhs
            .iter()
            .filter(|key| !contains(rhs, key))
            .cloned()
            .collect(),
        _ => return None,
    })
}

/// Vector-matching group key: `on` keeps only the named labels; `ignoring`
/// drops them (metric name included, matching Prometheus' default).
pub fn group_key(
    labels: &BTreeMap<String, String>,
    on: Option<&[String]>,
    ignoring: &[String],
) -> String {
    let mut kept = BTreeMap::new();
    for (name, value) in labels {
        let keep = match on {
            Some(on) => on.contains(name),
            None => !ignoring.contains(name),
        };
        if keep {
            kept.insert(name.clone(), value.clone());
        }
    }
    labels_key(&kept)
}

// ---------------------------------------------------------------------------
// `ts-perf-v1` fixture (pinned numeric-ceiling input)
// ---------------------------------------------------------------------------

/// Series in the performance fixture.
pub const PERF_SERIES: usize = 512;
/// Samples per series (24 h at a 10 s step).
pub const PERF_SAMPLES_PER_SERIES: usize = 8_640;
/// Step between samples.
pub const PERF_STEP_MS: i64 = 10_000;
/// 2024-01-01T00:00:00Z, the fixture's first timestamp.
pub const PERF_START_MS: i64 = 1_704_067_200_000;
/// 512 × 8,640.
pub const PERF_TOTAL_SAMPLES: usize = PERF_SERIES * PERF_SAMPLES_PER_SERIES;
/// Raw payload before encoding: samples × 16 bytes.
pub const PERF_RAW_BYTES: usize = PERF_TOTAL_SAMPLES * 16;

/// Time windows the streaming reader splits `ts-perf-v1` into. Each chunk keeps
/// every series but only 1/16 of its samples, so a caller that flushes between
/// chunks never holds the whole 4,423,680-sample fixture.
pub const PERF_APPEND_CHUNKS: usize = 16;

/// The canonical `ts-perf-v1` labels of series `index` (five labels, the same
/// set for the in-memory fixture and the streaming reader).
fn perf_labels(index: usize) -> BTreeMap<String, String> {
    let regions = ["msk", "scl", "kur"];
    [
        ("__name__".to_string(), "ts_perf_value".to_string()),
        ("job".to_string(), "ts-perf".to_string()),
        ("instance".to_string(), format!("instance-{:03}", index % 8)),
        (
            "region".to_string(),
            regions[index % regions.len()].to_string(),
        ),
        ("host".to_string(), format!("host-{index:03}")),
    ]
    .into_iter()
    .collect()
}

/// The fixture's value at `series_index`, `step` (integer sawtooth in `0..=100`
/// so aggregates are exact).
fn perf_value(series_index: usize, step: usize) -> f64 {
    ((series_index + step) % 101) as f64
}

/// Deterministically generate `ts-perf-v1`: 512 series × 8,640 samples, five
/// labels, integer-valued sawtooth in `0..=100` so aggregates are exact.
pub fn ts_perf_v1() -> GroundTruth {
    let mut series = Vec::with_capacity(PERF_SERIES);
    for index in 0..PERF_SERIES {
        let samples = (0..PERF_SAMPLES_PER_SERIES)
            .map(|step| {
                Sample::new(
                    PERF_START_MS + step as i64 * PERF_STEP_MS,
                    perf_value(index, step),
                )
            })
            .collect();
        series.push(Series::new(perf_labels(index), samples));
    }
    GroundTruth::new(series)
}

/// The `[start, end)` sample window of time chunk `chunk` out of `chunks`.
pub fn perf_chunk_bounds(chunk: usize, chunks: usize) -> (usize, usize) {
    assert!(chunks > 0, "at least one chunk");
    assert!(chunk < chunks, "chunk {chunk} out of {chunks}");
    let start = chunk * PERF_SAMPLES_PER_SERIES / chunks;
    let end = (chunk + 1) * PERF_SAMPLES_PER_SERIES / chunks;
    (start, end)
}

/// Stream `ts-perf-v1` as append-ready chunks: chunk `chunk` of `chunks` holds
/// every series with its `[start, end)` sample window.
///
/// The RSS measurement (T217/T224) uses this so the fixture is never resident
/// as a whole: only one chunk plus the engine's own state is alive at a time.
pub fn ts_perf_v1_chunk(chunk: usize, chunks: usize) -> Vec<AppendSeries> {
    let (start, end) = perf_chunk_bounds(chunk, chunks);
    (0..PERF_SERIES)
        .map(|index| {
            let labels = Labels::new(perf_labels(index)).expect("fixture labels are valid");
            let samples = (start..end)
                .map(|step| {
                    EngineSample::float(
                        PERF_START_MS + step as i64 * PERF_STEP_MS,
                        perf_value(index, step),
                    )
                })
                .collect::<Vec<_>>();
            AppendSeries::new(labels, samples).expect("fixture series has __name__")
        })
        .collect()
}

/// A small deterministic fixture used by unit-level conformance modules.
pub fn small_fixture() -> GroundTruth {
    let mut series = Vec::new();
    for (host, offset) in [("h1", 0.0), ("h2", 10.0)] {
        let samples = (0..60)
            .map(|step| Sample::new(PERF_START_MS + step * 10_000, offset + step as f64))
            .collect();
        series.push(Series::new(
            [
                ("__name__".to_string(), "http_requests_total".to_string()),
                ("job".to_string(), "api".to_string()),
                ("instance".to_string(), format!("{host}:9090")),
                ("region".to_string(), "msk".to_string()),
                ("host".to_string(), host.to_string()),
            ],
            samples,
        ));
    }
    GroundTruth::new(series)
}

// ---------------------------------------------------------------------------
// In-process lab
// ---------------------------------------------------------------------------

/// An in-process complete-product time-series lab: a shared catalog with one
/// `timeseries` container created from [`TS_FIELDS`].
pub struct TsLab {
    pub catalog: Arc<RwLock<ContainerCatalog>>,
    pub namespace: String,
    pub container: String,
}

impl TsLab {
    /// Boot a fresh lab. `ContainerCatalog::complete_product()` is the
    /// in-process node: extended type catalog plus the complete product version,
    /// so the version gate accepts `timeseries`.
    pub fn boot() -> Self {
        let mut catalog = ContainerCatalog::complete_product();
        let namespace = "timeseries".to_string();
        let container = "metrics".to_string();
        catalog
            .create(
                &namespace,
                &container,
                L3Model::TimeSeries,
                false,
                Some(timeseries_schema()),
                StorageModeChoice::Persistent,
            )
            .expect("create timeseries container");
        Self {
            catalog: Arc::new(RwLock::new(catalog)),
            namespace,
            container,
        }
    }

    /// Ingest a ground-truth fixture as canonical JSON rows, one row per sample.
    /// The row key keeps series and timestamp stable so replay is idempotent.
    pub fn ingest(&self, truth: &GroundTruth) -> usize {
        let mut catalog = self.catalog.write().expect("catalog");
        let id = catalog
            .describe(&self.namespace, &self.container)
            .expect("container exists")
            .id;
        let mut written = 0;
        for series in &truth.series {
            let labels = serde_json::to_value(&series.labels).expect("labels");
            for sample in &series.samples {
                let key = format!("{}:{}", series.key(), sample.ts);
                let body = json!({
                    "labels": labels,
                    "ts": sample.ts,
                    "value": sample.value,
                });
                catalog
                    .put(id, &key, serde_json::to_vec(&body).expect("encode sample"))
                    .expect("put sample");
                written += 1;
            }
        }
        written
    }

    /// Number of stored sample rows.
    pub fn row_count(&self) -> usize {
        let catalog = self.catalog.read().expect("catalog");
        let id = catalog
            .describe(&self.namespace, &self.container)
            .expect("container exists")
            .id;
        catalog.keys(id).expect("keys").len()
    }
}

// ---------------------------------------------------------------------------
// Engine-backed lab (021 Phase 3)
// ---------------------------------------------------------------------------

/// An in-process lab that drives the real [`TimeSeriesEngine`] over the explicit
/// field list of [`TS_FIELDS`]. The clock is pinned just after the fixture so a
/// 2024 fixture stays inside the default 30-day retention window.
pub struct TsEngineLab {
    pub engine: TimeSeriesEngine,
    pub clock_ms: i64,
}

impl TsEngineLab {
    /// 2024-01-02T00:00:00Z — the fixture starts a day earlier.
    pub const DEFAULT_NOW_MS: i64 = PERF_START_MS + 86_400_000;

    /// The container configuration built from [`TS_FIELDS`], with no `.def`
    /// parsing anywhere.
    pub fn config(options: TimeSeriesOptions) -> EngineConfig {
        Self::config_named("timeseries", "metrics", options)
    }

    /// The same configuration for a named namespace/container pair. The routing
    /// surfaces of [Phase 5](../../../specs/021-timeseries-engine) serve several
    /// containers from one handler, so conformance needs distinct names.
    pub fn config_named(
        namespace: &str,
        container: &str,
        options: TimeSeriesOptions,
    ) -> EngineConfig {
        EngineConfig::new(namespace, container, timeseries_schema())
            .with_type_name("timeseries")
            .with_container_id(uuid::Uuid::nil())
            .with_options(options)
    }

    /// A memory-mode lab with default options.
    pub async fn memory() -> Self {
        Self::memory_with_options(TimeSeriesOptions::new(), Self::DEFAULT_NOW_MS).await
    }

    /// A memory-mode lab with the given options and pinned clock.
    pub async fn memory_with_options(options: TimeSeriesOptions, now: i64) -> Self {
        let engine =
            TimeSeriesEngine::open_memory(Self::config(options), Arc::new(FixedClock::new(now)))
                .await
                .expect("open memory time-series engine");
        Self {
            engine,
            clock_ms: now,
        }
    }

    /// A memory-mode lab whose value field carries the additive histogram domain
    /// (`021` US7). Exemplars are enabled by the caller's options.
    pub async fn memory_histogram(options: TimeSeriesOptions, now: i64) -> Self {
        let config = EngineConfig::new("timeseries", "metrics", histogram_schema())
            .with_type_name("timeseries")
            .with_container_id(uuid::Uuid::nil())
            .with_options(options);
        let engine = TimeSeriesEngine::open_memory(config, Arc::new(FixedClock::new(now)))
            .await
            .expect("open memory histogram engine");
        Self {
            engine,
            clock_ms: now,
        }
    }

    /// A persistent lab whose value field carries the additive histogram domain
    /// (`021` US7/T182). Reopening the same directory proves the histogram column
    /// and its exemplar suffix survive WAL replay and part recovery.
    pub async fn persistent_histogram(
        dir: impl AsRef<std::path::Path>,
        options: TimeSeriesOptions,
        now: i64,
    ) -> Self {
        let config = EngineConfig::new("timeseries", "metrics", histogram_schema())
            .with_type_name("timeseries")
            .with_container_id(uuid::Uuid::nil())
            .with_options(options);
        let engine = TimeSeriesEngine::open_persistent(config, dir, Arc::new(FixedClock::new(now)))
            .await
            .expect("open persistent histogram engine");
        Self {
            engine,
            clock_ms: now,
        }
    }

    /// A memory-mode lab for a named container: what a handler that routes to
    /// several containers needs (`021` Phase 5).
    pub async fn memory_named(namespace: &str, container: &str, now: i64) -> Self {
        let engine = TimeSeriesEngine::open_memory(
            Self::config_named(namespace, container, TimeSeriesOptions::new()),
            Arc::new(FixedClock::new(now)),
        )
        .await
        .expect("open named memory time-series engine");
        Self {
            engine,
            clock_ms: now,
        }
    }

    /// A persistent lab rooted at `dir`; reopening the same directory proves
    /// restart recovery (T044).
    pub async fn persistent(
        dir: impl AsRef<std::path::Path>,
        options: TimeSeriesOptions,
        now: i64,
    ) -> Self {
        let engine = TimeSeriesEngine::open_persistent(
            Self::config(options),
            dir,
            Arc::new(FixedClock::new(now)),
        )
        .await
        .expect("open persistent time-series engine");
        Self {
            engine,
            clock_ms: now,
        }
    }

    /// Append every series of a ground-truth fixture through the real engine.
    pub async fn append_truth(&self, truth: &GroundTruth) -> AppendAck {
        let mut series = Vec::with_capacity(truth.series.len());
        for entry in &truth.series {
            let labels = Labels::new(
                entry
                    .labels
                    .iter()
                    .map(|(name, value)| (name.clone(), value.clone())),
            )
            .expect("fixture labels are valid");
            let samples = entry
                .samples
                .iter()
                .map(|sample| EngineSample::float(sample.ts, sample.value))
                .collect();
            series.push(AppendSeries::new(labels, samples).expect("fixture series has __name__"));
        }
        self.engine
            .append(AppendArgs::new(series))
            .await
            .expect("append the fixture")
    }

    /// A selector from Prometheus matcher texts.
    pub fn selector(&self, matchers: &[&str], from: i64, to: i64) -> Selector {
        Selector::parse(matchers.iter().copied(), from, to).expect("valid selector")
    }

    pub fn range(&self, matchers: &[&str], from: i64, to: i64) -> RangeResult {
        self.engine
            .range(&self.selector(matchers, from, to))
            .expect("range")
    }

    pub fn last(&self, matchers: &[&str], at: i64, lookback_ms: i64) -> LastResult {
        self.engine
            .last(
                &self.selector(matchers, at - lookback_ms, at + 1),
                at,
                lookback_ms,
            )
            .expect("last")
    }

    /// `aggregate_window` through the real engine (`021` T061/T083).
    pub fn aggregate_window(
        &self,
        matchers: &[&str],
        from: i64,
        to: i64,
        window_ms: i64,
        func: AggFn,
    ) -> AggregateResult {
        let args = AggregateArgs::new(self.selector(matchers, from, to), window_ms, func)
            .expect("valid aggregate args");
        self.engine
            .aggregate_window(&args)
            .expect("aggregate_window")
    }

    /// `downsample` through the real engine (`021` T070/T088).
    pub async fn downsample(
        &self,
        matchers: &[&str],
        from: i64,
        to: i64,
        interval_ms: i64,
        fns: impl IntoIterator<Item = AggFn>,
        resolution: &str,
    ) -> DownsampleResult {
        let args = DownsampleArgs::new(
            self.selector(matchers, from, to),
            interval_ms,
            fns,
            resolution,
        )
        .expect("valid downsample args");
        self.engine.downsample(&args).await.expect("downsample")
    }

    /// A plain map view of engine labels, for comparison with the ground truth.
    pub fn map(labels: &Labels) -> BTreeMap<String, String> {
        labels.to_map()
    }

    /// Drain the MemTable into parts on the blocking pool (`021` T135).
    pub async fn flush(&self) -> FlushOutcome {
        self.engine.flush().await.expect("flush")
    }

    /// One merge/compaction pass (`021` T138).
    pub async fn merge(&self) -> MergeOutcome {
        self.engine.merge().await.expect("merge")
    }

    /// Time retention plus, optionally, the TTL pass (`021` T139).
    pub async fn retention(&self, expire_ttl: bool) -> RetentionResult {
        self.engine
            .retention_apply(spacestorage_timeseries::RetentionArgs { expire_ttl })
            .await
            .expect("retention_apply")
    }

    /// Append one float series through the real write path.
    pub async fn append_series(&self, labels: Labels, samples: &[(i64, f64)]) -> AppendAck {
        self.engine
            .append(AppendArgs::new([AppendSeries::floats(
                labels
                    .to_map()
                    .into_iter()
                    .collect::<Vec<(String, String)>>(),
                samples.iter().copied(),
            )
            .expect("float series")]))
            .await
            .expect("append")
    }

    /// Record a range deletion and make it visible on every read path (`021` T140).
    pub async fn tombstone(&self, series: Option<u64>, deleted_through: i64) -> Tombstone {
        self.engine
            .record_tombstone(series, deleted_through)
            .await
            .expect("record_tombstone")
    }
}

// ---------------------------------------------------------------------------
// The pinned fence tables (021 T213/T214/T215, shared with the matrix audit)
// ---------------------------------------------------------------------------

/// The **40 pinned functions** as `(construct, lowerable expression)` pairs:
/// the 24 baseline (7 rate/rollup, 12 `*_over_time`, 5 histogram helpers) plus
/// the 16 additive FR-062 functions. `ts_prometheus` drives its lowering and
/// evaluation from this table, and `ts_matrix_audit` compares it against
/// `capability::PROMQL_FUNCTIONS`, so a function in one place and not the other
/// fails the suite (`021` T213/T216).
pub const FENCE_FUNCTION_CASES: &[(&str, &str)] = &[
    ("rate", "rate(m[5m])"),
    ("increase", "increase(m[5m])"),
    ("irate", "irate(m[5m])"),
    ("idelta", "idelta(m[5m])"),
    ("delta", "delta(m[5m])"),
    ("deriv", "deriv(m[5m])"),
    ("predict_linear", "predict_linear(m[5m], 3600)"),
    ("avg_over_time", "avg_over_time(m[5m])"),
    ("sum_over_time", "sum_over_time(m[5m])"),
    ("min_over_time", "min_over_time(m[5m])"),
    ("max_over_time", "max_over_time(m[5m])"),
    ("count_over_time", "count_over_time(m[5m])"),
    ("quantile_over_time", "quantile_over_time(0.5, m[5m])"),
    ("last_over_time", "last_over_time(m[5m])"),
    ("stddev_over_time", "stddev_over_time(m[5m])"),
    ("stdvar_over_time", "stdvar_over_time(m[5m])"),
    ("first_over_time", "first_over_time(m[5m])"),
    ("present_over_time", "present_over_time(m[5m])"),
    ("absent_over_time", "absent_over_time(m[5m])"),
    ("histogram_quantile", "histogram_quantile(0.9, m)"),
    ("histogram_count", "histogram_count(m)"),
    ("histogram_sum", "histogram_sum(m)"),
    ("histogram_avg", "histogram_avg(m)"),
    ("histogram_fraction", "histogram_fraction(0.1, 0.9, m)"),
    ("range_avg", "range_avg(m[5m])"),
    ("range_sum", "range_sum(m[5m])"),
    ("range_min", "range_min(m[5m])"),
    ("range_max", "range_max(m[5m])"),
    ("range_stddev", "range_stddev(m[5m])"),
    ("range_stdvar", "range_stdvar(m[5m])"),
    ("range_quantile", "range_quantile(0.5, m[5m])"),
    ("median_over_time", "median_over_time(m[5m])"),
    ("running_sum", "running_sum(m[5m])"),
    ("running_avg", "running_avg(m[5m])"),
    ("running_min", "running_min(m[5m])"),
    ("running_max", "running_max(m[5m])"),
    ("rollup", "rollup(m[5m])"),
    ("rollup_rate", "rollup_rate(m[5m])"),
    ("rollup_delta", "rollup_delta(m[5m])"),
    ("rollup_increase", "rollup_increase(m[5m])"),
];

/// The **18 pinned aggregations** as `(construct, lowerable expression)` pairs:
/// the 12 baseline plus the 6 additive FR-062 aggregations (`021` T214).
pub const FENCE_AGGREGATION_CASES: &[(&str, &str)] = &[
    ("sum", "sum(m)"),
    ("avg", "avg(m)"),
    ("min", "min(m)"),
    ("max", "max(m)"),
    ("count", "count(m)"),
    ("stddev", "stddev(m)"),
    ("stdvar", "stdvar(m)"),
    ("topk", "topk(5, m)"),
    ("bottomk", "bottomk(2, m)"),
    ("quantile", "quantile(0.9, m)"),
    ("count_values", "count_values(\"value\", m)"),
    ("group", "group(m)"),
    ("median", "median(m)"),
    ("any", "any(m)"),
    ("limitk", "limitk(3, m)"),
    ("sum2", "sum2(m)"),
    ("geomean", "geomean(m)"),
    ("zscore", "zscore(m)"),
];

/// The **19 pinned operators** as `(construct, class, lowerable expression)`
/// triples: 6 arithmetic, 6 comparison, 3 set, 4 matchers. `!=` appears twice
/// on purpose — the comparison operator and the label matcher are separate
/// fence entries (`021` T215/T216).
pub const FENCE_OPERATOR_CASES: &[(&str, &str, &str)] = &[
    ("+", "arithmetic", "m + n"),
    ("-", "arithmetic", "m - n"),
    ("*", "arithmetic", "m * n"),
    ("/", "arithmetic", "m / n"),
    ("%", "arithmetic", "m % n"),
    ("^", "arithmetic", "m ^ n"),
    ("==", "comparison", "m == n"),
    ("!=", "comparison", "m != n"),
    (">", "comparison", "m > n"),
    ("<", "comparison", "m < n"),
    (">=", "comparison", "m >= n"),
    ("<=", "comparison", "m <= n"),
    ("and", "set", "m and n"),
    ("or", "set", "m or n"),
    ("unless", "set", "m unless n"),
    ("=", "matcher", "m{l=\"v\"}"),
    ("!=", "matcher", "m{l!=\"v\"}"),
    ("=~", "matcher", "m{l=~\"v\"}"),
    ("!~", "matcher", "m{l!~\"v\"}"),
];

/// The pinned named refusals as `(construct, expression)` pairs: every name
/// `021` T213 enumerates, one case each. `ts_matrix_audit` compares this table
/// against `capability::NAMED_REFUSALS`; the two lists must match exactly and
/// share no name with the fence (`021` T213/T216).
pub const FENCE_REFUSAL_CASES: &[(&str, &str)] = &[
    ("holt_winters", "holt_winters(m[5m], 0.5, 0.5)"),
    ("resets", "resets(m[5m])"),
    ("changes", "changes(m[5m])"),
    ("absent", "absent(m)"),
    ("scalar", "scalar(m)"),
    ("vector", "vector(1)"),
    ("time", "time()"),
    ("timestamp", "timestamp(m)"),
    ("sort", "sort(m)"),
    ("sort_desc", "sort_desc(m)"),
    (
        "label_replace",
        "label_replace(m, \"dst\", \"$1\", \"src\", \"(.*)\")",
    ),
    ("label_join", "label_join(m, \"dst\", \",\", \"a\", \"b\")"),
    ("clamp_min", "clamp_min(m, 0)"),
    ("clamp_max", "clamp_max(m, 1)"),
    ("round", "round(m)"),
    ("abs", "abs(m)"),
    ("ceil", "ceil(m)"),
    ("floor", "floor(m)"),
    ("exp", "exp(m)"),
    ("ln", "ln(m)"),
    ("log2", "log2(m)"),
    ("log10", "log10(m)"),
    ("sqrt", "sqrt(m)"),
    ("sgn", "sgn(m)"),
    ("deg", "deg(m)"),
    ("rad", "rad(m)"),
    ("pi", "pi()"),
    ("day_of_week", "day_of_week(m)"),
    ("day_of_month", "day_of_month(m)"),
    ("day_of_year", "day_of_year(m)"),
    ("days_in_month", "days_in_month(m)"),
    ("hour", "hour(m)"),
    ("minute", "minute(m)"),
    ("month", "month(m)"),
    ("year", "year(m)"),
    ("histogram_stddev", "histogram_stddev(m)"),
    ("histogram_stdvar", "histogram_stdvar(m)"),
    ("default", "m default n"),
    ("if", "m if n"),
    ("ifnot", "m ifnot n"),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matcher_operators_are_anchored_and_refuse_malformed_input() {
        let labels: BTreeMap<String, String> = [
            ("__name__".to_string(), "http_requests_total".to_string()),
            ("host".to_string(), "h1".to_string()),
        ]
        .into_iter()
        .collect();

        assert!(Matcher::parse("host=h1").unwrap().matches(&labels));
        assert!(!Matcher::parse("host=h").unwrap().matches(&labels));
        assert!(Matcher::parse("host!=\"h2\"").unwrap().matches(&labels));
        // Anchored: a prefix does not match.
        assert!(!Matcher::parse("host=~h").unwrap().matches(&labels));
        assert!(Matcher::parse("host=~h.").unwrap().matches(&labels));
        assert!(Matcher::parse("host!~h.").unwrap().matches(&labels) == false);
        assert!(Matcher::parse("nope=\"\"").unwrap().matches(&labels));
        assert!(Matcher::parse("host").is_err());
        assert!(Matcher::parse("=h1").is_err());
        assert!(Matcher::parse("host=~[").is_err());
    }

    #[test]
    fn the_lab_creates_the_container_and_ingests_every_sample() {
        let lab = TsLab::boot();
        assert_eq!(lab.catalog.read().unwrap().product_version().get(), 2);
        let truth = small_fixture();
        assert_eq!(truth.series_count(), 2);
        assert_eq!(truth.sample_count(), 120);
        assert_eq!(lab.ingest(&truth), 120);
        assert_eq!(lab.row_count(), 120);
    }

    #[test]
    fn range_last_and_window_reference_evaluators_agree_with_the_fixture() {
        let truth = small_fixture();
        let all = parse_matchers(["job=api"]).unwrap();
        let from = PERF_START_MS;
        let to = PERF_START_MS + 30 * 10_000;

        let ranged = truth.range(&all, from, to);
        assert_eq!(ranged.len(), 2);
        assert_eq!(ranged[0].samples.len(), 31);
        assert_eq!(ranged[0].samples.first().unwrap().ts, from);
        assert_eq!(ranged[0].samples.last().unwrap().ts, to);
        // Series with no data in the window are omitted, not errors.
        assert!(truth.range(&all, to + 1, to + 10).is_empty());

        let last = truth.last(&all, from + 5 * 10_000, 60_000);
        assert_eq!(last.len(), 2);
        assert_eq!(last[0].1.ts, from + 5 * 10_000);

        let window = truth
            .aggregate_window(&all, from, from + 20 * 10_000, 10_000, "sum")
            .unwrap();
        assert_eq!(window.len(), 2);
        // 21 samples in 21 windows; each window holds one sample.
        assert_eq!(window[0].samples.len(), 21);

        let down = truth
            .downsample(&all, from, from + 20 * 10_000, 10_000, "avg", "10s")
            .unwrap();
        assert_eq!(
            down[0].labels.get("resolution").map(String::as_str),
            Some("10s")
        );
    }

    #[test]
    fn aggregation_and_operator_references_cover_the_pinned_sets() {
        let values = [1.0, 2.0, 3.0, 4.0];
        assert_eq!(aggregate_instant("sum", &values), Some(10.0));
        assert_eq!(aggregate_instant("avg", &values), Some(2.5));
        assert_eq!(aggregate_instant("count", &values), Some(4.0));
        assert_eq!(aggregate_instant("min", &values), Some(1.0));
        assert_eq!(aggregate_instant("max", &values), Some(4.0));
        assert_eq!(aggregate_instant("median", &values), Some(2.5));
        assert_eq!(aggregate_instant("sum2", &values), Some(30.0));
        assert_eq!(aggregate_instant("group", &values), Some(1.0));
        assert!(aggregate_instant("topk", &values).is_none());
        assert_eq!(select_k(&values, 2, false), vec![4.0, 3.0]);
        assert_eq!(select_k(&values, 2, true), vec![1.0, 2.0]);
        assert_eq!(count_values(&[1.0, 1.0, 2.0]).get("1"), Some(&2));
        assert_eq!(zscore_values(&[1.0, 1.0]), vec![0.0, 0.0]);

        assert_eq!(apply_arithmetic("^", 2.0, 10.0), Some(1024.0));
        assert_eq!(apply_arithmetic("%", 7.0, 3.0), Some(1.0));
        assert_eq!(apply_comparison(">", 2.0, 1.0, false), Some(2.0));
        assert_eq!(apply_comparison(">", 1.0, 2.0, false), None);
        assert_eq!(apply_comparison(">", 1.0, 2.0, true), Some(0.0));
        assert_eq!(
            apply_set_op("and", &["a".into(), "b".into()], &["b".into(), "c".into()]),
            Some(vec!["b".to_string()])
        );
        assert_eq!(
            apply_set_op("or", &["a".into()], &["a".into(), "b".into()]),
            Some(vec!["a".to_string(), "b".to_string()])
        );
        assert_eq!(
            apply_set_op("unless", &["a".into(), "b".into()], &["b".into()]),
            Some(vec!["a".to_string()])
        );
    }

    #[test]
    fn the_perf_fixture_is_deterministic_and_matches_the_pinned_shape() {
        let truth = ts_perf_v1();
        assert_eq!(truth.series_count(), PERF_SERIES);
        assert_eq!(truth.sample_count(), PERF_TOTAL_SAMPLES);
        assert_eq!(PERF_TOTAL_SAMPLES, 4_423_680);
        assert_eq!(PERF_RAW_BYTES, 70_778_880);
        let first = &truth.series[0];
        assert_eq!(first.labels.len(), 5);
        assert_eq!(first.samples.len(), PERF_SAMPLES_PER_SERIES);
        assert_eq!(first.samples[0].ts, PERF_START_MS);
        assert_eq!(first.samples.last().unwrap().ts, PERF_START_MS + 86_390_000);
        assert!((0.0..=100.0).contains(&first.samples[0].value));
        // Regenerating gives the same fixture.
        assert_eq!(truth, ts_perf_v1());
    }

    #[test]
    fn stale_markers_are_skipped_by_range_and_windows_and_end_the_instant_series() {
        let stale = f64::from_bits(0x7ff0_0000_0000_0002);
        let series = Series::new(
            [
                ("__name__".to_string(), "m".to_string()),
                ("host".to_string(), "h1".to_string()),
            ],
            vec![
                Sample::new(1_000, 1.0),
                Sample::new(2_000, stale),
                Sample::new(3_000, 3.0),
            ],
        );
        let truth = GroundTruth::new(vec![series]);
        let matchers = vec![Matcher::parse("__name__=m").unwrap()];
        let ranged = truth.range(&matchers, 0, 5_000);
        assert_eq!(ranged[0].samples.len(), 2);
        // The marker ends the contribution: the older value is not resurrected.
        assert!(truth.last(&matchers, 2_500, 10_000).is_empty());
        // A fresh sample after the marker restores it.
        let fresh = truth.last(&matchers, 3_000, 10_000);
        assert_eq!(fresh[0].1.ts, 3_000);
        let window = truth
            .aggregate_window(&matchers, 0, 3_000, 1_000, "count")
            .unwrap();
        assert_eq!(window[0].samples.len(), 2);
    }
}
