//! Native aggregation kernels (`021` T060/T076; FR-060/FR-061/FR-062; R25).
//!
//! One [`AggFn`] type is the whole vocabulary — the `query` crate's, not a second
//! enum — so a name accepted by `timeseries/aggregate_args`, by the PromQL
//! lowering and by this executor is the same value all the way down.
//!
//! ## Two layers, one vocabulary
//!
//! * **Per series, per window.** `sum`, `avg`, `min`, `max`, `count`, `stddev`,
//!   `stdvar`, `quantile`, `median`, `any`, `sum2`, `geomean`, `group` and the
//!   non-`AggFn` `last` fold the samples of *one series* in one window into one
//!   value. A window with no samples emits nothing — never a zero.
//! * **Across series, per window.** When `group_by` is set, the per-series values
//!   of a group are folded again with the same kernel; `topk`/`bottomk`/`limitk`
//!   select series, `count_values` fans out into one series per distinct value,
//!   and `zscore` normalises across the group's series at each window.
//!
//! ## Window alignment (`021` R25)
//!
//! A window starts at `ts - ts.rem_euclid(window_ms)`: the grid is anchored to the
//! Unix epoch. Because partitions are epoch-aligned too, an epoch-aligned window
//! that divides the partition interval starts exactly on a partition start and
//! never straddles a boundary; any other window still has a well-defined start
//! instead of drifting with the query's `from`.
//!
//! ## Selection is deterministic
//!
//! `topk`/`bottomk` order by value, then by the series' canonical label key, so
//! equal values cannot make the result depend on hash or insertion order.
//! `limitk` takes the first `k` series in canonical-key order.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use spacestorage_query::AggFn;

use crate::RangeSeries;
use crate::error::TimeseriesError;
use crate::model::sample::Sample;
use crate::model::series::Labels;

/// A per-window function: one `AggFn` variant, or the `last` window function
/// that is not an aggregation in the `18`-name fence (`021` contracts §2).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum WindowFn {
    Agg(AggFn),
    Last,
}

impl WindowFn {
    /// The `aggregate_args` `fn` name.
    pub fn name(&self) -> &'static str {
        match self {
            Self::Agg(function) => function.canonical_name(),
            Self::Last => "last",
        }
    }

    /// Whether this function needs more than one value to be meaningful.
    pub fn is_scalar(&self) -> bool {
        match self {
            Self::Last => true,
            Self::Agg(function) => is_scalar_aggregate(function),
        }
    }
}

/// Whether the variant folds a value list into one number by itself.
///
/// `topk`/`bottomk`/`limitk` select series (they need identity and ordering),
/// `count_values` fans out, and `zscore` is defined across the group, so none of
/// them is a scalar kernel.
pub fn is_scalar_aggregate(function: &AggFn) -> bool {
    matches!(
        function,
        AggFn::Count
            | AggFn::Sum
            | AggFn::Min
            | AggFn::Max
            | AggFn::Avg
            | AggFn::Stddev
            | AggFn::Stdvar
            | AggFn::Group
            | AggFn::Median
            | AggFn::Any
            | AggFn::Sum2
            | AggFn::Geomean
            | AggFn::Quantile { .. }
    )
}

/// The epoch-aligned window a timestamp belongs to (`021` R25).
pub fn window_start(ts: i64, window_ms: i64) -> i64 {
    ts - ts.rem_euclid(window_ms)
}

/// Validate a window: it must be positive and it must not be shorter than 1 ms.
pub fn validate_window(window_ms: i64) -> Result<(), TimeseriesError> {
    if window_ms <= 0 {
        return Err(TimeseriesError::UnsupportedWindow {
            window: format!("{window_ms}ms"),
            supported: "window > 0".into(),
        });
    }
    Ok(())
}

/// Validate a quantile: `q ∈ 0..=1`, `NaN` refused (`021` FR-061).
pub fn validate_quantile(q: f64) -> Result<(), TimeseriesError> {
    if q.is_nan() || !(0.0..=1.0).contains(&q) {
        return Err(TimeseriesError::UnsupportedWindow {
            window: format!("quantile={q}"),
            supported: "0 <= quantile <= 1".into(),
        });
    }
    Ok(())
}

/// Validate an aggregation function against its required parameter.
///
/// The parameter values themselves live in the `AggFn` variants; this refuses a
/// `quantile` outside `0..=1` and a `k` of zero, which the enum can still hold.
pub fn validate_function(function: &AggFn) -> Result<(), TimeseriesError> {
    match function {
        AggFn::Quantile { q } => validate_quantile(*q),
        AggFn::TopK { k } | AggFn::BottomK { k } | AggFn::LimitK { k } if *k == 0 => {
            Err(TimeseriesError::UnsupportedWindow {
                window: format!("{}={k}", function.canonical_name()),
                supported: "k >= 1".into(),
            })
        }
        _ => Ok(()),
    }
}

/// Fold one series' window values with `func`; `None` means "emit nothing".
///
/// This is the kernel the reference evaluator uses for the same names, so the
/// engine and the ground truth compute the same arithmetic: the variance is the
/// population variance divided by `n`, and the quantile is linearly interpolated
/// over the sorted values.
pub fn scalar_aggregate(function: &AggFn, values: &[f64]) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    let n = values.len() as f64;
    let sum: f64 = values.iter().sum();
    Some(match function {
        AggFn::Count => n,
        AggFn::Sum => sum,
        AggFn::Avg => sum / n,
        AggFn::Min => values.iter().copied().fold(f64::INFINITY, f64::min),
        AggFn::Max => values.iter().copied().fold(f64::NEG_INFINITY, f64::max),
        AggFn::Stddev => variance(values).sqrt(),
        AggFn::Stdvar => variance(values),
        AggFn::Quantile { q } => quantile(*q, values),
        AggFn::Median => quantile(0.5, values),
        // `any` is the first sample in time order, exactly as the reference.
        AggFn::Any => values[0],
        AggFn::Sum2 => values.iter().map(|value| value * value).sum(),
        AggFn::Geomean => {
            // A non-positive value has no geometric mean; the reference refuses
            // the window rather than emitting a NaN (`021` FR-062).
            if values.iter().any(|value| *value <= 0.0) {
                return None;
            }
            (values.iter().map(|value| value.ln()).sum::<f64>() / n).exp()
        }
        AggFn::Group => 1.0,
        // Selection/fan-out/group-relative functions are not scalar kernels.
        AggFn::TopK { .. }
        | AggFn::BottomK { .. }
        | AggFn::LimitK { .. }
        | AggFn::CountValues { .. }
        | AggFn::ZScore
        // `026` document-store accumulators are not timeseries kernels either.
        | AggFn::First
        | AggFn::Last
        | AggFn::Push
        | AggFn::AddToSet => return None,
    })
}

/// Fold one series' window values with a [`WindowFn`] (`last` included).
pub fn window_aggregate(function: &WindowFn, values: &[f64]) -> Option<f64> {
    match function {
        WindowFn::Last => values.last().copied(),
        WindowFn::Agg(function) => scalar_aggregate(function, values),
    }
}

/// Bucket one series' samples into epoch-aligned windows (`021` R25).
///
/// Returns `window start → values in time order`; stale markers never appear and
/// a window with no samples has no entry at all.
pub fn window_buckets(samples: &[Sample], window_ms: i64) -> BTreeMap<i64, Vec<f64>> {
    let mut buckets: BTreeMap<i64, Vec<f64>> = BTreeMap::new();
    for sample in samples {
        if sample.is_stale() {
            continue;
        }
        let Some(value) = sample.as_f64() else {
            continue;
        };
        buckets
            .entry(window_start(sample.ts, window_ms))
            .or_default()
            .push(value);
    }
    buckets
}

/// How series are grouped for the cross-series fold (`021` contracts §2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Grouping {
    /// No cross-series fold: one output series per input series.
    None,
    /// Keep only these labels as the group identity.
    By(Vec<String>),
    /// Keep every label except these.
    Without(Vec<String>),
}

impl Grouping {
    /// The group label set for one series.
    pub fn group_labels(&self, labels: &Labels) -> Labels {
        match self {
            Self::None => labels.clone(),
            Self::By(names) => Labels::new(names.iter().filter_map(|name| {
                labels
                    .get(name)
                    .map(|value| (name.clone(), value.to_string()))
            }))
            .expect("a subset of a valid label set is valid"),
            Self::Without(names) => Labels::new(
                labels
                    .iter()
                    .filter(|(name, _)| !names.iter().any(|drop| drop == name))
                    .map(|(name, value)| (name.to_string(), value.to_string())),
            )
            .expect("a subset of a valid label set is valid"),
        }
    }

    /// Whether the grouping folds series together at all.
    pub fn folds_across_series(&self) -> bool {
        !matches!(self, Self::None)
    }
}

/// One `(series, value)` entry of a group's window, ordered deterministically.
#[derive(Debug, Clone, PartialEq)]
pub struct GroupEntry {
    pub labels: Labels,
    pub value: f64,
}

impl GroupEntry {
    fn key(&self) -> String {
        self.labels.canonical_key()
    }
}

/// Stable ordering for `topk`/`bottomk`: by value, then by canonical label key.
fn compare_entries(ascending: bool) -> impl Fn(&GroupEntry, &GroupEntry) -> std::cmp::Ordering {
    move |left, right| {
        let by_value = left
            .value
            .partial_cmp(&right.value)
            .unwrap_or(std::cmp::Ordering::Equal);
        let by_value = if ascending {
            by_value
        } else {
            by_value.reverse()
        };
        by_value.then_with(|| left.key().cmp(&right.key()))
    }
}

/// `topk`/`bottomk`/`limitk` over one group's window (`021` FR-061).
///
/// `topk` and `bottomk` order by value and break ties by canonical label key;
/// `limitk` keeps the first `k` series in canonical-key order, which is the
/// deterministic reading of "declaration order" for a set built from parts.
pub fn select_k(
    entries: &[GroupEntry],
    k: u64,
    ascending: bool,
    by_value: bool,
) -> Vec<GroupEntry> {
    let mut ordered = entries.to_vec();
    if by_value {
        ordered.sort_by(compare_entries(ascending));
    } else {
        ordered.sort_by(|left, right| left.key().cmp(&right.key()));
    }
    ordered.truncate(usize::try_from(k).unwrap_or(usize::MAX));
    ordered
}

/// `count_values`: one entry per distinct rendered value (`021` FR-061).
pub fn count_values(entries: &[GroupEntry], label: &str) -> Vec<(Labels, f64)> {
    let mut counts: BTreeMap<String, (usize, Labels)> = BTreeMap::new();
    for entry in entries {
        let rendered = render_value(entry.value);
        let slot = counts
            .entry(rendered)
            .or_insert_with(|| (0, entry.labels.clone()));
        slot.0 += 1;
    }
    counts
        .into_iter()
        .filter_map(|(rendered, (count, labels))| {
            labels
                .with_label(label.to_string(), rendered)
                .ok()
                .map(|labels| (labels, count as f64))
        })
        .collect()
}

/// `zscore`: `(value - mean) / stddev` across the group at one window, with an
/// all-equal group mapping to `0` instead of dividing by zero (`021` FR-062).
pub fn zscore(entries: &[GroupEntry]) -> Vec<GroupEntry> {
    if entries.is_empty() {
        return Vec::new();
    }
    let values: Vec<f64> = entries.iter().map(|entry| entry.value).collect();
    let mean = values.iter().sum::<f64>() / values.len() as f64;
    let sd = variance(&values).sqrt();
    entries
        .iter()
        .map(|entry| GroupEntry {
            labels: entry.labels.clone(),
            value: if sd == 0.0 {
                0.0
            } else {
                (entry.value - mean) / sd
            },
        })
        .collect()
}

/// Render a value the way `count_values` names its output label.
pub fn render_value(value: f64) -> String {
    if value == value.trunc() && value.abs() < 1e15 {
        format!("{}", value as i64)
    } else {
        format!("{value}")
    }
}

fn variance(values: &[f64]) -> f64 {
    let mean = values.iter().sum::<f64>() / values.len() as f64;
    values
        .iter()
        .map(|value| (value - mean) * (value - mean))
        .sum::<f64>()
        / values.len() as f64
}

/// Fold selected series into `(group, window)` output — the two-layer executor
/// shared by `aggregate_window` (`021` T083) and the PromQL `WindowAggregate`
/// plan (`021` T085).
///
/// Layer 1 folds one series' samples in one epoch-aligned window. Layer 2 —
/// only when the grouping folds across series — folds the per-series values of a
/// group again. With [`Grouping::None`] layer 1 already is the answer, so the
/// cross-series fold is skipped and `count` keeps its per-sample meaning.
pub fn fold_series(
    selection: &[RangeSeries],
    window_ms: i64,
    func: &WindowFn,
    grouping: &Grouping,
) -> Vec<RangeSeries> {
    // Layer 1: per series, per window.
    let mut windowed: Vec<(Labels, BTreeMap<i64, f64>)> = Vec::new();
    for series in selection {
        let mut windows = BTreeMap::new();
        for (start, values) in window_buckets(&series.samples, window_ms) {
            if let Some(value) = window_aggregate(func, &values) {
                windows.insert(start, value);
            }
        }
        if !windows.is_empty() {
            windowed.push((series.labels.clone(), windows));
        }
    }

    if !grouping.folds_across_series() {
        let mut series: Vec<RangeSeries> = windowed
            .into_iter()
            .map(|(labels, windows)| RangeSeries {
                labels,
                samples: windows
                    .into_iter()
                    .map(|(ts, value)| {
                        Sample::new(ts, crate::model::sample::SampleValue::F64(value))
                    })
                    .collect(),
            })
            .collect();
        series.sort_by_key(|entry| entry.labels.canonical_key());
        return series;
    }

    // Layer 2: group identity × window.
    let mut grouped: BTreeMap<(String, i64), (Labels, Vec<GroupEntry>)> = BTreeMap::new();
    for (labels, windows) in &windowed {
        let group_labels = grouping.group_labels(labels);
        let key = group_labels.canonical_key();
        for (start, value) in windows {
            grouped
                .entry((key.clone(), *start))
                .or_insert_with(|| (group_labels.clone(), Vec::new()))
                .1
                .push(GroupEntry {
                    labels: labels.clone(),
                    value: *value,
                });
        }
    }

    let mut output: BTreeMap<String, (Labels, BTreeMap<i64, f64>)> = BTreeMap::new();
    for ((_, start), (group_labels, entries)) in grouped {
        for (labels, value) in fold_group(func, &group_labels, &entries) {
            output
                .entry(labels.canonical_key())
                .or_insert_with(|| (labels, BTreeMap::new()))
                .1
                .insert(start, value);
        }
    }

    let mut series: Vec<RangeSeries> = output
        .into_values()
        .map(|(labels, windows)| RangeSeries {
            labels,
            samples: windows
                .into_iter()
                .map(|(ts, value)| Sample::new(ts, crate::model::sample::SampleValue::F64(value)))
                .collect(),
        })
        .collect();
    series.sort_by_key(|entry| entry.labels.canonical_key());
    series
}

/// Fold one group's per-series values with `func` (`021` contracts §2).
///
/// `topk`/`bottomk`/`limitk` emit the selected input series' own labels,
/// `count_values` fans out into one series per distinct rendered value, and
/// `zscore` normalises in place; the rest collapse to one `group_labels` value.
fn fold_group(
    func: &WindowFn,
    group_labels: &Labels,
    entries: &[GroupEntry],
) -> Vec<(Labels, f64)> {
    match func {
        WindowFn::Agg(AggFn::TopK { k }) => select_k(entries, *k, false, true)
            .into_iter()
            .map(|entry| (entry.labels, entry.value))
            .collect(),
        WindowFn::Agg(AggFn::BottomK { k }) => select_k(entries, *k, true, true)
            .into_iter()
            .map(|entry| (entry.labels, entry.value))
            .collect(),
        WindowFn::Agg(AggFn::LimitK { k }) => select_k(entries, *k, true, false)
            .into_iter()
            .map(|entry| (entry.labels, entry.value))
            .collect(),
        WindowFn::Agg(AggFn::CountValues { label }) => count_values(entries, label),
        WindowFn::Agg(AggFn::ZScore) => zscore(entries)
            .into_iter()
            .map(|entry| (entry.labels, entry.value))
            .collect(),
        WindowFn::Agg(function) => {
            let values: Vec<f64> = entries.iter().map(|entry| entry.value).collect();
            scalar_aggregate(function, &values)
                .map(|value| vec![(group_labels.clone(), value)])
                .unwrap_or_default()
        }
        WindowFn::Last => {
            // The group's values in canonical label order; `last` takes the
            // final one.
            let mut ordered = entries.to_vec();
            ordered.sort_by(|left, right| left.key().cmp(&right.key()));
            ordered
                .last()
                .map(|entry| vec![(group_labels.clone(), entry.value)])
                .unwrap_or_default()
        }
    }
}

/// Fold an *instant* vector — `(labels, value)` points — into the aggregation
/// output (`021` T085; PromQL `sum`/`topk`/… over an instant child).
///
/// Grouping is applied exactly as in [`fold_series`]: no grouping keeps the
/// series identity, `By([])` folds the whole vector into one group. An empty
/// vector emits nothing.
pub fn instant_aggregate(
    func: &AggFn,
    grouping: &Grouping,
    points: &[(Labels, f64)],
) -> Vec<(Labels, f64)> {
    let mut grouped: BTreeMap<String, (Labels, Vec<GroupEntry>)> = BTreeMap::new();
    for (labels, value) in points {
        let group_labels = grouping.group_labels(labels);
        grouped
            .entry(group_labels.canonical_key())
            .or_insert_with(|| (group_labels, Vec::new()))
            .1
            .push(GroupEntry {
                labels: labels.clone(),
                value: *value,
            });
    }

    let mut out = Vec::new();
    for (_, (group_labels, entries)) in grouped {
        out.extend(fold_group(
            &WindowFn::Agg(func.clone()),
            &group_labels,
            &entries,
        ));
    }
    out.sort_by(|left, right| left.0.canonical_key().cmp(&right.0.canonical_key()));
    out
}

/// Linear-interpolated quantile over the sorted values (`021` FR-061; the same
/// definition as `quantile_over_time`).
pub fn quantile(q: f64, values: &[f64]) -> f64 {
    let mut sorted = values.to_vec();
    sorted.sort_by(|left, right| left.partial_cmp(right).unwrap_or(std::cmp::Ordering::Equal));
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::sample::SampleValue;

    fn labels(pairs: &[(&str, &str)]) -> Labels {
        Labels::new(
            pairs
                .iter()
                .map(|(name, value)| ((*name).to_string(), (*value).to_string())),
        )
        .unwrap()
    }

    fn samples(pairs: &[(i64, f64)]) -> Vec<Sample> {
        pairs
            .iter()
            .map(|(ts, value)| Sample::new(*ts, SampleValue::F64(*value)))
            .collect()
    }

    /// T060 (FR-060/FR-061; R25; contracts §2): every scalar kernel matches the
    /// reference arithmetic, an empty window emits nothing, grouping is
    /// well-defined, windows are epoch-aligned, and the refusals are named.
    #[test]
    fn t060_scalar_kernels_grouping_alignment_and_refusals() {
        let values = [3.0, 1.0, 4.0, 1.5];
        // sum/avg/min/max/count/stddev/stdvar/quantile/last against the
        // reference evaluator's arithmetic.
        assert_eq!(scalar_aggregate(&AggFn::Sum, &values), Some(9.5));
        assert_eq!(scalar_aggregate(&AggFn::Avg, &values), Some(2.375));
        assert_eq!(scalar_aggregate(&AggFn::Min, &values), Some(1.0));
        assert_eq!(scalar_aggregate(&AggFn::Max, &values), Some(4.0));
        assert_eq!(scalar_aggregate(&AggFn::Count, &values), Some(4.0));
        let mean = 9.5 / 4.0;
        let variance = values
            .iter()
            .map(|value| (value - mean) * (value - mean))
            .sum::<f64>()
            / 4.0;
        assert_eq!(scalar_aggregate(&AggFn::Stdvar, &values), Some(variance));
        assert_eq!(
            scalar_aggregate(&AggFn::Stddev, &values),
            Some(variance.sqrt())
        );
        // q=0.5 over [1.0, 1.5, 3.0, 4.0] is the midpoint of 1.5 and 3.0.
        assert_eq!(scalar_aggregate(&AggFn::Median, &values), Some(2.25));
        assert_eq!(
            scalar_aggregate(&AggFn::Quantile { q: 0.0 }, &values),
            Some(1.0)
        );
        assert_eq!(
            scalar_aggregate(&AggFn::Quantile { q: 1.0 }, &values),
            Some(4.0)
        );
        // `last` is a window function, not an `AggFn` variant.
        assert_eq!(window_aggregate(&WindowFn::Last, &values), Some(1.5));
        assert_eq!(WindowFn::Last.name(), "last");
        assert_eq!(WindowFn::Agg(AggFn::Sum).name(), "sum");

        // An empty window emits nothing — never a zero.
        for function in [
            AggFn::Sum,
            AggFn::Avg,
            AggFn::Count,
            AggFn::Min,
            AggFn::Max,
            AggFn::Stddev,
            AggFn::Group,
            AggFn::Median,
            AggFn::Geomean,
            AggFn::Quantile { q: 0.5 },
        ] {
            assert_eq!(scalar_aggregate(&function, &[]), None, "{function}");
        }
        assert_eq!(window_aggregate(&WindowFn::Last, &[]), None);

        // The additive six.
        assert_eq!(scalar_aggregate(&AggFn::Sum2, &[1.0, 2.0, 3.0]), Some(14.0));
        assert_eq!(scalar_aggregate(&AggFn::Any, &[5.0, 1.0]), Some(5.0));
        assert_eq!(scalar_aggregate(&AggFn::Geomean, &[1.0, 4.0]), Some(2.0));
        assert_eq!(scalar_aggregate(&AggFn::Group, &[7.0]), Some(1.0));
        assert_eq!(scalar_aggregate(&AggFn::Geomean, &[1.0, 0.0]), None);
        // Selection and fan-out variants are not scalar kernels.
        for function in [
            AggFn::TopK { k: 1 },
            AggFn::BottomK { k: 1 },
            AggFn::LimitK { k: 1 },
            AggFn::CountValues { label: "v".into() },
            AggFn::ZScore,
        ] {
            assert_eq!(scalar_aggregate(&function, &values), None);
            assert!(!is_scalar_aggregate(&function));
        }

        // `group_by`: by keeps only the listed labels, without drops them, and
        // no grouping keeps the series identity.
        let series = labels(&[
            ("__name__", "m"),
            ("host", "h1"),
            ("job", "api"),
            ("zone", "z"),
        ]);
        let by = Grouping::By(vec!["job".into()]).group_labels(&series);
        assert_eq!(by.to_string(), "{job=\"api\"}");
        let without = Grouping::Without(vec!["host".into(), "zone".into()]).group_labels(&series);
        assert_eq!(without.to_string(), "m{job=\"api\"}");
        assert_eq!(Grouping::None.group_labels(&series), series);
        assert!(!Grouping::None.folds_across_series());
        assert!(Grouping::By(vec!["job".into()]).folds_across_series());
        assert!(Grouping::By(vec![]).group_labels(&series).is_empty());

        // Window alignment: epoch-anchored, not `from`-anchored (R25). A window
        // that divides the partition interval coincides with the partition grid.
        assert_eq!(window_start(0, 1_000), 0);
        assert_eq!(window_start(1_234, 1_000), 1_000);
        assert_eq!(window_start(-1, 1_000), -1_000);
        assert_eq!(window_start(86_399_999, 86_400_000), 0);
        assert_eq!(window_start(86_400_000, 86_400_000), 86_400_000);
        // The pinned fixture start is itself grid-aligned, which is why the
        // from-anchored and epoch-anchored grids agree on it.
        const PERF_START: i64 = 1_704_067_200_000;
        assert_eq!(window_start(PERF_START, 10_000), PERF_START);
        assert_eq!(window_start(PERF_START, 3_600_000), PERF_START);
        // A non-dividing window still has one deterministic start per timestamp.
        assert_eq!(window_start(PERF_START + 700, 1_000), PERF_START);

        // Buckets skip stale markers and keep time order inside a window.
        let mut input = samples(&[(1_000, 1.0), (1_500, 2.0), (2_000, 3.0)]);
        input[1].value = SampleValue::Stale;
        let buckets = window_buckets(&input, 1_000);
        assert_eq!(buckets.len(), 2);
        assert_eq!(buckets.get(&1_000), Some(&vec![1.0]));
        assert_eq!(buckets.get(&2_000), Some(&vec![3.0]));
        assert_eq!(window_buckets(&[], 1_000).len(), 0);

        // The refusals are named, and name the offending window/parameter.
        let bad_window = validate_window(0).unwrap_err();
        assert!(matches!(
            &bad_window,
            TimeseriesError::UnsupportedWindow { window, .. } if window == "0ms"
        ));
        assert!(validate_window(-5).is_err());
        assert!(validate_window(1).is_ok());
        assert!(matches!(
            validate_quantile(1.5).unwrap_err(),
            TimeseriesError::UnsupportedWindow { window, .. } if window == "quantile=1.5"
        ));
        assert!(validate_quantile(f64::NAN).is_err());
        assert!(validate_quantile(0.0).is_ok());
        assert!(validate_quantile(1.0).is_ok());
        assert!(validate_function(&AggFn::Quantile { q: 2.0 }).is_err());
        assert!(validate_function(&AggFn::TopK { k: 0 }).is_err());
        assert!(validate_function(&AggFn::TopK { k: 1 }).is_ok());
        assert!(validate_function(&AggFn::Sum).is_ok());
    }

    /// T076 (FR-061/FR-062): the parameterised and additive variants at the
    /// cross-series layer, with deterministic tie-breaking.
    #[test]
    fn t076_selection_fan_out_and_group_relative_variants_are_deterministic() {
        let entries = vec![
            GroupEntry {
                labels: labels(&[("__name__", "m"), ("host", "h1")]),
                value: 4.0,
            },
            GroupEntry {
                labels: labels(&[("__name__", "m"), ("host", "h2")]),
                value: 2.0,
            },
            GroupEntry {
                labels: labels(&[("__name__", "m"), ("host", "h3")]),
                value: 4.0,
            },
        ];
        // topk orders by value, and equal values by canonical label key.
        let top = select_k(&entries, 2, false, true);
        let hosts: Vec<&str> = top
            .iter()
            .map(|entry| entry.labels.get("host").unwrap())
            .collect();
        assert_eq!(hosts, vec!["h1", "h3"]);
        let bottom = select_k(&entries, 1, true, true);
        assert_eq!(bottom[0].labels.get("host"), Some("h2"));
        // limitk is canonical-key order, not value order.
        let limited = select_k(&entries, 2, true, false);
        let hosts: Vec<&str> = limited
            .iter()
            .map(|entry| entry.labels.get("host").unwrap())
            .collect();
        assert_eq!(hosts, vec!["h1", "h2"]);

        // count_values fans out with the counted value in the declared label.
        let counts = count_values(&entries, "value");
        assert_eq!(counts.len(), 2);
        let four = counts
            .iter()
            .find(|(labels, _)| labels.get("value") == Some("4"))
            .expect("4.0 counted");
        assert_eq!(four.1, 2.0);
        let two = counts
            .iter()
            .find(|(labels, _)| labels.get("value") == Some("2"))
            .expect("2.0 counted");
        assert_eq!(two.1, 1.0);

        // zscore normalises across the group, and an all-equal group maps to 0.
        let z = zscore(&entries);
        assert_eq!(z.len(), 3);
        assert!(
            (z[0].value - z[2].value).abs() < 1e-12,
            "equal values, equal z"
        );
        assert!(z[0].value > 0.0 && z[1].value < 0.0);
        let flat = zscore(&entries[..1]);
        assert_eq!(flat[0].value, 0.0);

        // Values keep the reference rendering.
        assert_eq!(render_value(4.0), "4");
        assert_eq!(render_value(1.5), "1.5");
    }

    /// T063 (FR-061/FR-062): the whole pinned aggregation set runs through the
    /// executor arm — the four parameterised baseline variants, the six additive
    /// ones, the whole-group fold, `k <= 0` refused, and a name outside the 18
    /// refused naming it.
    #[test]
    fn t063_the_pinned_aggregation_set_is_executable() {
        use crate::promql::lower;
        use std::str::FromStr;

        // Exactly the 18 fence aggregations, each one canonical and each one
        // parseable back from its own name (`topk(2)` style for a parameter).
        let fence = [
            "sum",
            "avg",
            "min",
            "max",
            "count",
            "stddev",
            "stdvar",
            "topk(2)",
            "bottomk(1)",
            "quantile(0.5)",
            "count_values(\"value\")",
            "group",
            "median",
            "any",
            "limitk(2)",
            "sum2",
            "geomean",
            "zscore",
        ];
        assert_eq!(fence.len(), 18);
        for text in fence {
            let function: AggFn = text
                .parse()
                .unwrap_or_else(|error| panic!("{text}: {error}"));
            assert_eq!(function.to_string(), text);
            assert_eq!(
                AggFn::from_str(function.canonical_name()).is_err(),
                !matches!(
                    function,
                    AggFn::Count
                        | AggFn::Sum
                        | AggFn::Min
                        | AggFn::Max
                        | AggFn::Avg
                        | AggFn::Stddev
                        | AggFn::Stdvar
                        | AggFn::Group
                        | AggFn::Median
                        | AggFn::Any
                        | AggFn::Sum2
                        | AggFn::Geomean
                        | AggFn::ZScore
                ),
                "{text}"
            );
        }

        let points = vec![
            (labels(&[("__name__", "m"), ("host", "h1")]), 1.0),
            (labels(&[("__name__", "m"), ("host", "h2")]), 2.0),
            (labels(&[("__name__", "m"), ("host", "h3")]), 2.0),
            (labels(&[("__name__", "m"), ("host", "h4")]), 5.0),
        ];
        let whole = Grouping::By(Vec::new());

        // The whole-vector fold for each one-value kernel.
        let sum = instant_aggregate(&AggFn::Sum, &whole, &points);
        assert_eq!(sum.len(), 1);
        assert_eq!(sum[0].1, 10.0);
        assert_eq!(sum[0].0.to_string(), "{}");
        assert_eq!(instant_aggregate(&AggFn::Avg, &whole, &points)[0].1, 2.5);
        assert_eq!(instant_aggregate(&AggFn::Min, &whole, &points)[0].1, 1.0);
        assert_eq!(instant_aggregate(&AggFn::Max, &whole, &points)[0].1, 5.0);
        assert_eq!(instant_aggregate(&AggFn::Count, &whole, &points)[0].1, 4.0);
        assert_eq!(instant_aggregate(&AggFn::Group, &whole, &points)[0].1, 1.0);
        let mean: f64 = 2.5;
        let variance = ((1.0 - mean).powi(2)
            + (2.0 - mean).powi(2)
            + (2.0 - mean).powi(2)
            + (5.0 - mean).powi(2))
            / 4.0;
        let stdvar = instant_aggregate(&AggFn::Stdvar, &whole, &points)[0].1;
        assert!((stdvar - variance).abs() < 1e-12);
        let stddev = instant_aggregate(&AggFn::Stddev, &whole, &points)[0].1;
        assert!((stddev - variance.sqrt()).abs() < 1e-12);
        // q=0.5 over [1,2,2,5] interpolates between 2 and 2.
        assert_eq!(
            instant_aggregate(&AggFn::Quantile { q: 0.5 }, &whole, &points)[0].1,
            2.0
        );

        // topk/bottomk select series and keep their own labels; ties break by
        // canonical label key so equal values never depend on input order.
        let top = instant_aggregate(&AggFn::TopK { k: 2 }, &whole, &points);
        let mut top_pairs: Vec<(String, f64)> = top
            .iter()
            .map(|(labels, value)| (labels.get("host").unwrap().to_string(), *value))
            .collect();
        top_pairs.sort_by(|left, right| left.0.cmp(&right.0));
        assert_eq!(
            top_pairs,
            vec![("h2".to_string(), 2.0), ("h4".to_string(), 5.0)]
        );
        let bottom = instant_aggregate(&AggFn::BottomK { k: 1 }, &whole, &points);
        assert_eq!(bottom[0].0.get("host"), Some("h1"));
        let limited = instant_aggregate(&AggFn::LimitK { k: 2 }, &whole, &points);
        let mut hosts: Vec<&str> = limited
            .iter()
            .map(|(labels, _)| labels.get("host").unwrap())
            .collect();
        hosts.sort();
        assert_eq!(hosts, vec!["h1", "h2"]);

        // count_values: one series per distinct value, the aggregation's label
        // argument carrying the counted value.
        let counts = instant_aggregate(
            &AggFn::CountValues {
                label: "value".into(),
            },
            &whole,
            &points,
        );
        assert_eq!(counts.len(), 3);
        let two = counts
            .iter()
            .find(|(labels, _)| labels.get("value") == Some("2"))
            .expect("2.0 counted twice");
        assert_eq!(two.1, 2.0);
        let five = counts
            .iter()
            .find(|(labels, _)| labels.get("value") == Some("5"))
            .expect("5.0 counted once");
        assert_eq!(five.1, 1.0);

        // The six additive aggregations.
        assert_eq!(instant_aggregate(&AggFn::Median, &whole, &points)[0].1, 2.0);
        // `any` is the first series in canonical label order.
        assert_eq!(instant_aggregate(&AggFn::Any, &whole, &points)[0].1, 1.0);
        assert_eq!(
            instant_aggregate(&AggFn::Sum2, &whole, &points)[0].1,
            1.0 + 4.0 + 4.0 + 25.0
        );
        let geomean = instant_aggregate(&AggFn::Geomean, &whole, &points)[0].1;
        assert!((geomean - 20.0f64.powf(0.25)).abs() < 1e-12);
        // zscore = (v - mean) / population stddev, all-equal → 0.
        let z = instant_aggregate(&AggFn::ZScore, &whole, &points);
        assert_eq!(z.len(), 4);
        let mut zs: Vec<f64> = z.iter().map(|(_, value)| *value).collect();
        zs.sort_by(|left, right| left.partial_cmp(right).unwrap());
        for (actual, expected) in zs.iter().zip([-1.0, -1.0 / 3.0, -1.0 / 3.0, 5.0 / 3.0]) {
            assert!((actual - expected).abs() < 1e-12, "{zs:?}");
        }
        let flat = instant_aggregate(&AggFn::ZScore, &whole, &points[..1]);
        assert_eq!(flat[0].1, 0.0);

        // `by`/`without` still apply, and no clause folds the whole vector.
        let grouped = instant_aggregate(
            &AggFn::Sum,
            &Grouping::By(vec!["job".into()]),
            &[
                (labels(&[("job", "api"), ("host", "h1")]), 1.0),
                (labels(&[("job", "api"), ("host", "h2")]), 2.0),
                (labels(&[("job", "web"), ("host", "h3")]), 4.0),
            ],
        );
        assert_eq!(grouped.len(), 2);
        assert_eq!(
            grouped
                .iter()
                .find(|(labels, _)| labels.get("job") == Some("api"))
                .expect("api group")
                .1,
            3.0
        );

        // An empty vector emits nothing for every name.
        for function in [
            AggFn::Sum,
            AggFn::TopK { k: 2 },
            AggFn::CountValues {
                label: "value".into(),
            },
            AggFn::ZScore,
            AggFn::Group,
        ] {
            assert!(
                instant_aggregate(&function, &whole, &[]).is_empty(),
                "{function}"
            );
        }

        // `k <= 0` is refused, not clamped, at both the parser and the validator.
        assert!("topk(0)".parse::<AggFn>().is_err());
        assert_eq!("topk(0)".parse::<AggFn>().unwrap_err().input, "topk(0)");
        assert!(validate_function(&AggFn::BottomK { k: 0 }).is_err());
        assert!(validate_function(&AggFn::LimitK { k: 0 }).is_err());
        // An aggregation name outside the pinned 18 is refused naming it.
        let error = lower::aggregation("max_over_time", None).unwrap_err();
        assert!(
            matches!(
                error,
                TimeseriesError::UnimplementedConstruct { ref construct, .. }
                    if construct == "max_over_time"
            ),
            "{error}"
        );
        assert!("count_distinct".parse::<AggFn>().is_err());
        assert_eq!(
            "count_distinct".parse::<AggFn>().unwrap_err().input,
            "count_distinct"
        );
    }
}
