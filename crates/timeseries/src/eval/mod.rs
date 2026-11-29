//! Native evaluation kernels and the lowered-plan executor
//! (`021` T075/T077/T078/T079/T080/T081; FR-061/FR-062).
//!
//! The engine supplies two read primitives through [`SeriesSource`] (`range` and
//! `last`). The executor walks a [`Lowered`] plan over those primitives and
//! calls the native kernels in this module tree: the aggregation kernels in
//! [`aggregate`], the binary/vector-matching kernels in [`binary`] and
//! [`vector_match`], the window family in [`range_fns`], the additive prefix
//! family in [`running`] and the per-step rollups in [`rollup_fns`].
//!
//! No kernel decodes a part and no protocol surface evaluates an expression
//! itself: the PromQL handler lowers, the planner prunes, and this executor runs
//! (`021` FR-064).

pub mod aggregate;
pub mod binary;
pub mod histogram;
pub mod range_fns;
pub mod rollup_fns;
pub mod running;
pub mod vector_match;

use std::collections::BTreeMap;

use crate::error::TimeseriesError;
use crate::eval::binary::BinaryOp;
use crate::eval::vector_match::{Evaluated, InstantPoint};
use crate::model::sample::Sample;
use crate::model::series::Labels;
use crate::promql::ast::{BinOp, MatchSpec};
use crate::promql::lower::{CallFn, Lowered, Plan, Shape};
use crate::{EngineError, RangeSeries};

/// The engine's two read primitives, as seen by the executor.
///
/// `crates/timeseries` implements this for [`crate::TimeSeriesEngine`]; a test
/// can implement it over an in-memory fixture to exercise the kernels without a
/// container.
pub trait SeriesSource {
    /// `range`: samples for one selector leaf over `[from, to)`.
    fn range_series(
        &self,
        matchers: &[MatchSpec],
        from: i64,
        to: i64,
        timeout_ms: i64,
    ) -> Result<Vec<RangeSeries>, EngineError>;

    /// `last`: the newest sample per series in `[at - lookback, at]`, where a
    /// stale marker ends the series' contribution (`021` FR-119).
    fn instant_series(
        &self,
        matchers: &[MatchSpec],
        at: i64,
        lookback_ms: i64,
        timeout_ms: i64,
    ) -> Result<Vec<(Labels, Sample)>, EngineError>;
}

/// The executor's answer.
#[derive(Debug, Clone, PartialEq)]
pub enum EvalOutput {
    Scalar(f64),
    Vector(Vec<InstantPoint>),
    Matrix(Vec<RangeSeries>),
}

impl EvalOutput {
    /// The canonical `timeseries/query_result` payload.
    pub fn to_canonical_json(&self) -> serde_json::Value {
        let data = match self {
            Self::Scalar(value) => serde_json::json!({ "scalar": value }),
            Self::Vector(points) => serde_json::json!({
                "vector": points.iter().map(|point| {
                    let mut entry = serde_json::json!({
                        "labels": point.labels.to_map(),
                        "value": point.value,
                    });
                    if let Some(exemplar) = &point.exemplar {
                        entry["exemplar"] = exemplar.to_json();
                    }
                    entry
                }).collect::<Vec<_>>(),
            }),
            Self::Matrix(series) => serde_json::json!({
                "matrix": series.iter().map(|series| serde_json::json!({
                    "labels": series.labels.to_map(),
                    "samples": series.samples.iter().map(|sample| {
                        let mut entry = serde_json::json!({
                            "ts": sample.ts,
                            "value": sample.as_f64(),
                            "kind": sample.value.kind(),
                        });
                        if let crate::model::sample::SampleValue::Histogram(histogram) = &sample.value {
                            entry["histogram"] = histogram.to_json();
                        }
                        if let Some(exemplar) = &sample.exemplar {
                            entry["exemplar"] = exemplar.to_json();
                        }
                        entry
                    }).collect::<Vec<_>>(),
                })).collect::<Vec<_>>(),
            }),
        };
        serde_json::json!({
            "$type": "timeseries/query_result",
            "$v": 1,
            "$d": data,
        })
    }
}

/// Evaluate a lowered plan against a source (`021` T075).
pub fn evaluate(lowered: &Lowered, source: &dyn SeriesSource) -> Result<EvalOutput, EngineError> {
    match lowered.plan.shape() {
        Shape::Matrix => Ok(EvalOutput::Matrix(evaluate_matrix(
            &lowered.plan,
            source,
            lowered.to,
            lowered.timeout_ms,
        )?)),
        _ => match evaluate_instant(&lowered.plan, source, lowered.to, lowered.timeout_ms)? {
            Evaluated::Scalar(value) => Ok(EvalOutput::Scalar(value)),
            Evaluated::Vector(points) => Ok(EvalOutput::Vector(points)),
        },
    }
}

/// Evaluate an instant-shaped plan at `at`.
pub fn evaluate_instant(
    plan: &Plan,
    source: &dyn SeriesSource,
    at: i64,
    timeout_ms: i64,
) -> Result<Evaluated, EngineError> {
    match plan {
        Plan::Number { value } => Ok(Evaluated::Scalar(*value)),
        Plan::Pinned { child, at: pinned } => evaluate_instant(child, source, *pinned, timeout_ms),
        Plan::Last {
            matchers,
            offset_ms,
            lookback_ms,
        } => {
            let instant = at.saturating_sub(*offset_ms);
            let series = source.instant_series(matchers, instant, *lookback_ms, timeout_ms)?;
            Ok(Evaluated::Vector(
                series
                    .into_iter()
                    .filter_map(|(labels, sample)| {
                        let value = sample.as_f64()?;
                        Some(InstantPoint {
                            labels,
                            value,
                            exemplar: sample.exemplar.map(|exemplar| *exemplar),
                        })
                    })
                    .collect(),
            ))
        }
        Plan::Aggregate {
            child,
            func,
            grouping,
        } => {
            let Evaluated::Vector(points) = evaluate_instant(child, source, at, timeout_ms)? else {
                return Err(shape_error("an aggregation over an instant expression").into());
            };
            let input: Vec<(Labels, f64)> = points
                .into_iter()
                .map(|point| (point.labels, point.value))
                .collect();
            let output = aggregate::instant_aggregate(func, grouping, &input);
            Ok(Evaluated::Vector(
                output
                    .into_iter()
                    .map(|(labels, value)| InstantPoint::new(labels, value))
                    .collect(),
            ))
        }
        Plan::Call {
            func,
            args,
            params,
            window_ms,
        } => evaluate_call(*func, args, params, *window_ms, source, at, timeout_ms),
        Plan::Binary {
            op,
            bool_modifier,
            matching,
            lhs,
            rhs,
        } => {
            let op = binary_operator(op)?;
            let lhs = evaluate_instant(lhs, source, at, timeout_ms)?;
            let rhs = evaluate_instant(rhs, source, at, timeout_ms)?;
            Ok(binary::evaluate(op, *bool_modifier, matching, &lhs, &rhs)?)
        }
        Plan::Unary { negate, child } => {
            let evaluated = evaluate_instant(child, source, at, timeout_ms)?;
            if !negate {
                return Ok(evaluated);
            }
            Ok(match evaluated {
                Evaluated::Scalar(value) => Evaluated::Scalar(-value),
                Evaluated::Vector(points) => Evaluated::Vector(
                    points
                        .into_iter()
                        .map(|point| InstantPoint::new(point.labels, -point.value))
                        .collect(),
                ),
            })
        }
        Plan::Range { .. } | Plan::Subquery { .. } | Plan::WindowAggregate { .. } => {
            Err(shape_error("an instant expression").into())
        }
    }
}

/// Evaluate a matrix-shaped plan.
pub fn evaluate_matrix(
    plan: &Plan,
    source: &dyn SeriesSource,
    at: i64,
    timeout_ms: i64,
) -> Result<Vec<RangeSeries>, EngineError> {
    match plan {
        Plan::Range {
            matchers,
            window_ms,
            offset_ms,
        } => {
            let end = at.saturating_sub(*offset_ms);
            // Prometheus range selectors are `(t-window, t]`; the engine's
            // `range` is `[from, to)` over integer milliseconds.
            let from = end.saturating_sub(*window_ms).saturating_add(1);
            let to = end.saturating_add(1);
            source.range_series(matchers, from, to, timeout_ms)
        }
        Plan::Subquery {
            child,
            window_ms,
            step_ms,
            offset_ms,
        } => {
            let end = at.saturating_sub(*offset_ms);
            let start = end.saturating_sub(*window_ms);
            let step = (*step_ms).max(1);
            let mut by_labels: BTreeMap<String, (Labels, Vec<Sample>)> = BTreeMap::new();
            let mut instant = start;
            while instant <= end {
                if let Evaluated::Vector(points) =
                    evaluate_instant(child, source, instant, timeout_ms)?
                {
                    for point in points {
                        by_labels
                            .entry(point.labels.canonical_key())
                            .or_insert_with(|| (point.labels.clone(), Vec::new()))
                            .1
                            .push(Sample::float(instant, point.value));
                    }
                }
                instant = instant.saturating_add(step);
            }
            Ok(by_labels
                .into_values()
                .map(|(labels, samples)| RangeSeries { labels, samples })
                .collect())
        }
        Plan::Call {
            func,
            args,
            window_ms,
            ..
        } if func.returns_matrix() => {
            let matrix = evaluate_matrix(&args[0], source, at, timeout_ms)?;
            match func {
                CallFn::RunningSum
                | CallFn::RunningAvg
                | CallFn::RunningMin
                | CallFn::RunningMax => Ok(running::apply(*func, &matrix)),
                CallFn::Rollup
                | CallFn::RollupRate
                | CallFn::RollupDelta
                | CallFn::RollupIncrease => Ok(rollup_fns::apply(*func, &matrix, *window_ms)),
                _ => Err(shape_error("a matrix kernel").into()),
            }
        }
        Plan::Pinned { child, at: pinned } => evaluate_matrix(child, source, *pinned, timeout_ms),
        Plan::Unary { negate, child } => {
            let matrix = evaluate_matrix(child, source, at, timeout_ms)?;
            if !negate {
                return Ok(matrix);
            }
            Ok(matrix
                .into_iter()
                .map(|series| RangeSeries {
                    labels: series.labels,
                    samples: series
                        .samples
                        .into_iter()
                        .map(|sample| match sample.as_f64() {
                            Some(value) => Sample::float(sample.ts, -value),
                            None => sample,
                        })
                        .collect(),
                })
                .collect())
        }
        _ => Err(shape_error("a matrix expression").into()),
    }
}

fn evaluate_call(
    func: CallFn,
    args: &[Plan],
    params: &[f64],
    window_ms: i64,
    source: &dyn SeriesSource,
    at: i64,
    timeout_ms: i64,
) -> Result<Evaluated, EngineError> {
    if func.is_histogram() {
        let input = histogram_input(&args[0], source, at, timeout_ms)?;
        let first = params.first().copied().unwrap_or(f64::NAN);
        let second = params.get(1).copied().unwrap_or(f64::NAN);
        let mut out = Vec::new();
        for (labels, sample) in input {
            let crate::model::sample::SampleValue::Histogram(histogram) = &sample.value else {
                // A float sample carries no buckets; it contributes nothing rather
                // than being guessed into a histogram (`021` US7).
                continue;
            };
            let value = match func {
                CallFn::HistogramQuantile => histogram::quantile(first, histogram),
                CallFn::HistogramCount => histogram::count(histogram),
                CallFn::HistogramSum => histogram::sum(histogram),
                CallFn::HistogramAvg => histogram::avg(histogram),
                CallFn::HistogramFraction => histogram::fraction(first, second, histogram),
                _ => unreachable!("is_histogram covers exactly the five kernels"),
            };
            out.push(InstantPoint::new(labels, value));
        }
        return Ok(Evaluated::Vector(out));
    }
    if func.returns_matrix() {
        return Err(shape_error("a matrix-valued function").into());
    }
    let matrix = evaluate_matrix(&args[0], source, at, timeout_ms)?;
    let param = params.first().copied();
    let mut out = Vec::with_capacity(matrix.len());
    for series in matrix {
        if let Some(value) = range_fns::window(func, &series.samples, window_ms, param, at) {
            out.push(InstantPoint::new(series.labels, value));
        }
    }
    if func == CallFn::AbsentOverTime && out.is_empty() {
        out.push(InstantPoint::new(absent_labels(&args[0]), 1.0));
    }
    Ok(Evaluated::Vector(out))
}

/// The instant series a histogram helper reads.
///
/// The five helpers take an instant vector; the only instant leaf the engine can
/// answer with buckets is a selector (`Plan::Last`, optionally pinned with `@`).
/// Anything else is refused by name instead of silently returning nothing.
fn histogram_input(
    plan: &Plan,
    source: &dyn SeriesSource,
    at: i64,
    timeout_ms: i64,
) -> Result<Vec<(Labels, Sample)>, EngineError> {
    match plan {
        Plan::Last {
            matchers,
            offset_ms,
            lookback_ms,
        } => Ok(source.instant_series(
            matchers,
            at.saturating_sub(*offset_ms),
            *lookback_ms,
            timeout_ms,
        )?),
        Plan::Pinned { child, at: pinned } => histogram_input(child, source, *pinned, timeout_ms),
        _ => Err(TimeseriesError::UnimplementedConstruct {
            dialect: "prometheus".into(),
            construct: "a histogram helper over a non-selector argument".into(),
        }
        .into()),
    }
}

/// The labels Prometheus attaches to an `absent_over_time` result: the
/// equality matchers except `__name__`.
fn absent_labels(plan: &Plan) -> Labels {
    let mut matchers = Vec::new();
    collect_equality_matchers(plan, &mut matchers);
    Labels::new(
        matchers
            .into_iter()
            .filter(|matcher| matcher.name != crate::model::series::METRIC_NAME_LABEL)
            .map(|matcher| (matcher.name, matcher.value)),
    )
    .expect("equality matcher labels are valid")
}

fn collect_equality_matchers(plan: &Plan, out: &mut Vec<MatchSpec>) {
    match plan {
        Plan::Last { matchers, .. } | Plan::Range { matchers, .. } => {
            out.extend(matchers.iter().filter(|matcher| matcher.op == "=").cloned())
        }
        Plan::Pinned { child, .. } | Plan::Unary { child, .. } => {
            collect_equality_matchers(child, out)
        }
        Plan::Subquery { child, .. } | Plan::Aggregate { child, .. } => {
            collect_equality_matchers(child, out)
        }
        Plan::WindowAggregate { child, .. } => collect_equality_matchers(child, out),
        Plan::Call { args, .. } => {
            for arg in args {
                collect_equality_matchers(arg, out);
            }
        }
        Plan::Binary { lhs, rhs, .. } => {
            collect_equality_matchers(lhs, out);
            collect_equality_matchers(rhs, out);
        }
        Plan::Number { .. } => {}
    }
}

fn binary_operator(op: &BinOp) -> Result<BinaryOp, EngineError> {
    BinaryOp::parse(op.as_str()).ok_or_else(|| {
        TimeseriesError::UnimplementedConstruct {
            dialect: "prometheus".into(),
            construct: op.as_str().to_string(),
        }
        .into()
    })
}

fn shape_error(expected: &str) -> TimeseriesError {
    TimeseriesError::UnsupportedWindow {
        window: "plan-shape".into(),
        supported: expected.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::promql::lower::{LowerContext, lower};

    struct Fixture {
        series: Vec<RangeSeries>,
    }

    impl Fixture {
        fn new(series: Vec<RangeSeries>) -> Self {
            Self { series }
        }
    }

    impl SeriesSource for Fixture {
        fn range_series(
            &self,
            matchers: &[MatchSpec],
            from: i64,
            to: i64,
            _timeout_ms: i64,
        ) -> Result<Vec<RangeSeries>, EngineError> {
            Ok(self
                .series
                .iter()
                .filter(|series| {
                    matchers.iter().all(|matcher| {
                        series.labels.get(&matcher.name) == Some(matcher.value.as_str())
                    })
                })
                .map(|series| RangeSeries {
                    labels: series.labels.clone(),
                    samples: series
                        .samples
                        .iter()
                        .filter(|sample| sample.ts >= from && sample.ts < to)
                        .cloned()
                        .collect(),
                })
                .filter(|series| !series.samples.is_empty())
                .collect())
        }

        fn instant_series(
            &self,
            matchers: &[MatchSpec],
            at: i64,
            lookback_ms: i64,
            _timeout_ms: i64,
        ) -> Result<Vec<(Labels, Sample)>, EngineError> {
            let from = at.saturating_sub(lookback_ms);
            Ok(self
                .series
                .iter()
                .filter(|series| {
                    matchers.iter().all(|matcher| {
                        series.labels.get(&matcher.name) == Some(matcher.value.as_str())
                    })
                })
                .filter_map(|series| {
                    series
                        .samples
                        .iter()
                        .filter(|sample| sample.ts >= from && sample.ts <= at)
                        .next_back()
                        .map(|sample| (series.labels.clone(), sample.clone()))
                })
                .collect())
        }
    }

    fn labels(pairs: &[(&str, &str)]) -> Labels {
        Labels::new(
            pairs
                .iter()
                .map(|(name, value)| ((*name).to_string(), (*value).to_string())),
        )
        .unwrap()
    }

    fn series(host: &str, values: &[(i64, f64)]) -> RangeSeries {
        RangeSeries {
            labels: labels(&[("__name__", "m"), ("host", host)]),
            samples: values
                .iter()
                .map(|(ts, value)| Sample::float(*ts, *value))
                .collect(),
        }
    }

    fn context() -> LowerContext {
        LowerContext::new("metrics", 0, 100_000).with_step_ms(10_000)
    }

    /// T075 (FR-061): `rate`/`increase`/`irate`/`delta`/`deriv`/`predict_linear`
    /// over a range selector, evaluated by the shared executor.
    #[test]
    fn t075_rate_family_kernels_run_through_the_executor() {
        let fixture = Fixture::new(vec![series(
            "h1",
            &[(0, 0.0), (10_000, 5.0), (20_000, 10.0)],
        )]);
        let lowered = lower(
            "rate(m[30s])",
            &LowerContext {
                to: 20_000,
                ..context()
            },
        )
        .unwrap();
        match evaluate(&lowered, &fixture).unwrap() {
            EvalOutput::Vector(points) => {
                assert_eq!(points.len(), 1);
                // (10 - 0) / 30s
                assert!((points[0].value - 10.0 / 30.0).abs() < 1e-12);
            }
            other => panic!("expected vector, got {other:?}"),
        }
        let lowered = lower(
            "increase(m[30s])",
            &LowerContext {
                to: 20_000,
                ..context()
            },
        )
        .unwrap();
        match evaluate(&lowered, &fixture).unwrap() {
            EvalOutput::Vector(points) => assert_eq!(points[0].value, 10.0),
            other => panic!("expected vector, got {other:?}"),
        }
        let lowered = lower(
            "predict_linear(m[30s], 10)",
            &LowerContext {
                to: 20_000,
                ..context()
            },
        )
        .unwrap();
        match evaluate(&lowered, &fixture).unwrap() {
            EvalOutput::Vector(points) => {
                // slope 0.5/s over 10s from the last sample.
                assert!((points[0].value - 15.0).abs() < 1e-9);
            }
            other => panic!("expected vector, got {other:?}"),
        }
    }

    /// T075: the twelve `*_over_time` kernels and the additive window family.
    #[test]
    fn t075_over_time_kernels_match_the_reference() {
        let fixture = Fixture::new(vec![series(
            "h1",
            &[(0, 1.0), (10_000, 2.0), (20_000, 3.0)],
        )]);
        for (text, expected) in [
            ("avg_over_time(m[30s])", 2.0),
            ("sum_over_time(m[30s])", 6.0),
            ("min_over_time(m[30s])", 1.0),
            ("max_over_time(m[30s])", 3.0),
            ("count_over_time(m[30s])", 3.0),
            ("last_over_time(m[30s])", 3.0),
            ("first_over_time(m[30s])", 1.0),
            ("present_over_time(m[30s])", 1.0),
            ("median_over_time(m[30s])", 2.0),
            ("quantile_over_time(0.5, m[30s])", 2.0),
            ("range_avg(m[30s])", 2.0),
            ("range_sum(m[30s])", 6.0),
            ("range_min(m[30s])", 1.0),
            ("range_max(m[30s])", 3.0),
        ] {
            let lowered = lower(
                text,
                &LowerContext {
                    to: 20_000,
                    ..context()
                },
            )
            .unwrap();
            match evaluate(&lowered, &fixture).unwrap() {
                EvalOutput::Vector(points) => {
                    assert_eq!(points.len(), 1, "{text}");
                    assert!((points[0].value - expected).abs() < 1e-9, "{text}");
                }
                other => panic!("{text}: expected vector, got {other:?}"),
            }
        }
        // stddev/stdvar: population variance of 1,2,3 is 2/3.
        for (text, expected) in [
            ("stdvar_over_time(m[30s])", 2.0 / 3.0),
            ("stddev_over_time(m[30s])", (2.0f64 / 3.0).sqrt()),
            ("range_stdvar(m[30s])", 2.0 / 3.0),
            ("range_stddev(m[30s])", (2.0f64 / 3.0).sqrt()),
        ] {
            let lowered = lower(
                text,
                &LowerContext {
                    to: 20_000,
                    ..context()
                },
            )
            .unwrap();
            match evaluate(&lowered, &fixture).unwrap() {
                EvalOutput::Vector(points) => {
                    assert!((points[0].value - expected).abs() < 1e-9, "{text}")
                }
                other => panic!("{text}: expected vector, got {other:?}"),
            }
        }
    }

    /// T075: `absent_over_time` emits a `1` with the selector's equality labels
    /// when the window is empty.
    #[test]
    fn t075_absent_over_time_emits_one_when_empty() {
        let fixture = Fixture::new(Vec::new());
        let lowered = lower(
            "absent_over_time(m{job=\"api\"}[30s])",
            &LowerContext {
                to: 20_000,
                ..context()
            },
        )
        .unwrap();
        match evaluate(&lowered, &fixture).unwrap() {
            EvalOutput::Vector(points) => {
                assert_eq!(points.len(), 1);
                assert_eq!(points[0].value, 1.0);
                assert_eq!(points[0].labels.get("job"), Some("api"));
            }
            other => panic!("expected vector, got {other:?}"),
        }
    }

    /// T075/T085: a subquery re-evaluates its child at every step.
    #[test]
    fn t075_subquery_reevaluates_its_child_per_step() {
        let fixture = Fixture::new(vec![series(
            "h1",
            &[(0, 0.0), (10_000, 1.0), (20_000, 2.0), (30_000, 3.0)],
        )]);
        let lowered = lower(
            "last_over_time(m[10s])[30s:10s]",
            &LowerContext {
                to: 30_000,
                ..context()
            },
        )
        .unwrap();
        match evaluate(&lowered, &fixture).unwrap() {
            EvalOutput::Matrix(series) => {
                assert_eq!(series.len(), 1);
                assert_eq!(series[0].samples.len(), 4);
                assert_eq!(series[0].samples[0].as_f64(), Some(0.0));
                assert_eq!(series[0].samples[3].as_f64(), Some(3.0));
            }
            other => panic!("expected matrix, got {other:?}"),
        }
    }
}
