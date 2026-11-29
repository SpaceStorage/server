//! Interval and `*_over_time` kernels (`021` T075/T066/T079; FR-061/FR-062).
//!
//! Every kernel takes one series' samples **in time order** for one window and
//! returns the single value Prometheus reports at the evaluation instant, or
//! `None` when the window cannot produce one (an empty window, or a rate that
//! needs two distinct timestamps). The reference evaluator in
//! `conformance/tests/support/ts_live.rs` uses the same arithmetic, so the
//! engine and the ground truth cannot drift.
//!
//! The additive `range_*` family is the same kernel under its MetricsQL name;
//! `median_over_time` is `quantile(0.5)`. Values are floats: `f64` division by
//! zero is IEEE `±Inf`/`NaN`, never an error.

use crate::eval::aggregate::{self, quantile};
use crate::model::sample::Sample;
use crate::promql::lower::CallFn;
use spacestorage_query::AggFn;

/// Evaluate one non-matrix, non-histogram fence function over one series
/// window. `at` is the evaluation instant (`predict_linear`).
pub fn window(
    func: CallFn,
    samples: &[Sample],
    window_ms: i64,
    quantile_arg: Option<f64>,
    at: i64,
) -> Option<f64> {
    let inside: Vec<(i64, f64)> = samples
        .iter()
        .filter(|sample| !sample.is_stale())
        .filter_map(|sample| sample.as_f64().map(|value| (sample.ts, value)))
        .collect();
    if inside.is_empty() {
        return None;
    }
    let values: Vec<f64> = inside.iter().map(|(_, value)| *value).collect();
    let first = inside.first().expect("non-empty");
    let last = inside.last().expect("non-empty");
    let seconds = window_ms as f64 / 1000.0;
    let slope = || slope_per_second(&inside);
    Some(match func {
        CallFn::Rate => (last.1 - first.1) / seconds,
        CallFn::Increase | CallFn::Delta => last.1 - first.1,
        CallFn::Irate => {
            let previous = inside.get(inside.len().saturating_sub(2))?;
            let dt = (last.0 - previous.0) as f64 / 1000.0;
            if dt == 0.0 {
                return None;
            }
            (last.1 - previous.1) / dt
        }
        CallFn::Idelta => {
            let previous = inside.get(inside.len().saturating_sub(2))?;
            last.1 - previous.1
        }
        CallFn::Deriv => slope(),
        CallFn::PredictLinear => {
            // Prometheus anchors the least-squares fit at the evaluation
            // instant and extrapolates the horizon in seconds past it; the
            // second argument is never an absolute timestamp.
            let horizon = quantile_arg?;
            predict_linear(&inside, at, horizon)?
        }
        CallFn::AvgOverTime | CallFn::RangeAvg => values.iter().sum::<f64>() / values.len() as f64,
        CallFn::SumOverTime | CallFn::RangeSum => values.iter().sum(),
        CallFn::MinOverTime | CallFn::RangeMin => {
            values.iter().copied().fold(f64::INFINITY, f64::min)
        }
        CallFn::MaxOverTime | CallFn::RangeMax => {
            values.iter().copied().fold(f64::NEG_INFINITY, f64::max)
        }
        CallFn::CountOverTime => values.len() as f64,
        CallFn::QuantileOverTime | CallFn::RangeQuantile => {
            quantile(quantile_arg.unwrap_or(0.5), &values)
        }
        CallFn::MedianOverTime => quantile(0.5, &values),
        CallFn::LastOverTime => last.1,
        CallFn::FirstOverTime => first.1,
        CallFn::PresentOverTime => 1.0,
        // A series that reaches this kernel has at least one sample.
        CallFn::AbsentOverTime => 0.0,
        CallFn::StddevOverTime | CallFn::RangeStddev => population_variance(&values).sqrt(),
        CallFn::StdvarOverTime | CallFn::RangeStdvar => population_variance(&values),
        // Matrix-returning and native-histogram kernels are handled elsewhere.
        CallFn::RunningSum
        | CallFn::RunningAvg
        | CallFn::RunningMin
        | CallFn::RunningMax
        | CallFn::Rollup
        | CallFn::RollupRate
        | CallFn::RollupDelta
        | CallFn::RollupIncrease
        | CallFn::HistogramQuantile
        | CallFn::HistogramCount
        | CallFn::HistogramSum
        | CallFn::HistogramAvg
        | CallFn::HistogramFraction => return None,
    })
}

/// Least-squares slope in units per second (`deriv`).
pub fn slope_per_second(samples: &[(i64, f64)]) -> f64 {
    let n = samples.len() as f64;
    if n < 2.0 {
        return 0.0;
    }
    let mean_t = samples.iter().map(|(ts, _)| *ts as f64).sum::<f64>() / n;
    let mean_v = samples.iter().map(|(_, value)| *value).sum::<f64>() / n;
    let mut numerator = 0.0;
    let mut denominator = 0.0;
    for (ts, value) in samples {
        let dt = *ts as f64 - mean_t;
        numerator += dt * (value - mean_v);
        denominator += dt * dt;
    }
    if denominator == 0.0 {
        0.0
    } else {
        numerator / denominator * 1000.0
    }
}

/// Prometheus `predict_linear`: a least-squares fit over the window with time in
/// seconds measured from the evaluation instant, extrapolated `horizon_seconds`
/// past that instant.
///
/// Anchoring at the evaluation instant — not at the last sample — is what makes
/// a series with a gap before `at` predictable instead of under-extrapolated.
pub fn predict_linear(samples: &[(i64, f64)], at: i64, horizon_seconds: f64) -> Option<f64> {
    let first = samples.first()?;
    let count = samples.len() as f64;
    if count < 2.0 {
        return Some(first.1);
    }
    let mean_x = samples
        .iter()
        .map(|(ts, _)| (*ts - at) as f64 / 1000.0)
        .sum::<f64>()
        / count;
    let mean_v = samples.iter().map(|(_, value)| *value).sum::<f64>() / count;
    let mut numerator = 0.0;
    let mut denominator = 0.0;
    for (ts, value) in samples {
        let x = (*ts - at) as f64 / 1000.0 - mean_x;
        numerator += x * (value - mean_v);
        denominator += x * x;
    }
    let slope = if denominator == 0.0 {
        0.0
    } else {
        numerator / denominator
    };
    let intercept = mean_v - slope * mean_x;
    Some(intercept + slope * horizon_seconds)
}

/// Population variance (`stddev`/`stdvar`, as Prometheus defines them).
pub fn population_variance(values: &[f64]) -> f64 {
    if values.is_empty() {
        return f64::NAN;
    }
    let mean = values.iter().sum::<f64>() / values.len() as f64;
    values
        .iter()
        .map(|value| (value - mean) * (value - mean))
        .sum::<f64>()
        / values.len() as f64
}

/// The `_over_time` kernel of a scalar `AggFn`, for the additive layer.
///
/// Kept so a caller can reuse the same arithmetic without duplicating it.
pub fn over_time(function: &AggFn, values: &[f64]) -> Option<f64> {
    aggregate::scalar_aggregate(function, values)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn samples(values: &[(i64, f64)]) -> Vec<Sample> {
        values
            .iter()
            .map(|(ts, value)| Sample::float(*ts, *value))
            .collect()
    }

    /// T066 (FR-062): the eight additive window functions over a range vector,
    /// including empty-window, single-sample and quantile-out-of-range cases,
    /// each against the reference arithmetic in `support/ts_live.rs`.
    #[test]
    fn t066_additive_window_family_matches_the_reference() {
        let window_samples = samples(&[(0, 1.0), (10_000, 2.0), (20_000, 3.0), (30_000, 4.0)]);
        let cases = [
            (CallFn::RangeAvg, None, 2.5),
            (CallFn::RangeSum, None, 10.0),
            (CallFn::RangeMin, None, 1.0),
            (CallFn::RangeMax, None, 4.0),
            (CallFn::RangeStdvar, None, 1.25),
            (CallFn::RangeStddev, None, 1.25f64.sqrt()),
            (CallFn::RangeQuantile, Some(0.5), 2.5),
            (CallFn::MedianOverTime, None, 2.5),
        ];
        for (func, q, expected) in cases {
            let value = window(func, &window_samples, 40_000, q, 30_000).expect("value");
            assert!((value - expected).abs() < 1e-12, "{func:?}");
        }

        // Empty window emits nothing.
        assert_eq!(window(CallFn::RangeAvg, &[], 40_000, None, 0), None);
        // Single sample is its own average/sum/min/max/median.
        let single = samples(&[(0, 7.0)]);
        assert_eq!(
            window(CallFn::RangeAvg, &single, 10_000, None, 0),
            Some(7.0)
        );
        assert_eq!(
            window(CallFn::RangeSum, &single, 10_000, None, 0),
            Some(7.0)
        );
        assert_eq!(
            window(CallFn::RangeQuantile, &single, 10_000, Some(0.5), 0),
            Some(7.0)
        );
        // A quantile outside 0..=1 is clamped by the shared quantile kernel, and
        // the aggregation-layer refusal is asserted in `eval/aggregate.rs`.
        assert_eq!(
            window(
                CallFn::RangeQuantile,
                &window_samples,
                40_000,
                Some(-1.0),
                30_000
            ),
            Some(1.0)
        );
        assert_eq!(
            window(
                CallFn::RangeQuantile,
                &window_samples,
                40_000,
                Some(2.0),
                30_000
            ),
            Some(4.0)
        );
    }

    /// T075: the baseline `*_over_time` kernels and the rate family against the
    /// same reference arithmetic.
    #[test]
    fn t075_baseline_over_time_and_rate_family() {
        let window_samples = samples(&[(0, 0.0), (10_000, 5.0), (20_000, 10.0)]);
        assert_eq!(
            window(CallFn::Rate, &window_samples, 30_000, None, 20_000),
            Some(10.0 / 30.0)
        );
        assert_eq!(
            window(CallFn::Increase, &window_samples, 30_000, None, 20_000),
            Some(10.0)
        );
        assert_eq!(
            window(CallFn::Delta, &window_samples, 30_000, None, 20_000),
            Some(10.0)
        );
        assert_eq!(
            window(CallFn::Irate, &window_samples, 30_000, None, 20_000),
            Some(0.5)
        );
        assert_eq!(
            window(CallFn::Idelta, &window_samples, 30_000, None, 20_000),
            Some(5.0)
        );
        assert_eq!(
            window(CallFn::Deriv, &window_samples, 30_000, None, 20_000),
            Some(0.5)
        );
        assert_eq!(
            window(
                CallFn::PredictLinear,
                &window_samples,
                30_000,
                Some(10.0),
                20_000
            ),
            Some(15.0)
        );
        // The fit is anchored at the evaluation instant, not the last sample: a
        // gap from 10s to the 20s instant still predicts 15, not 10.
        let gapped = samples(&[(0, 0.0), (10_000, 5.0)]);
        assert_eq!(
            window(CallFn::PredictLinear, &gapped, 30_000, Some(10.0), 20_000),
            Some(15.0)
        );
        assert_eq!(
            window(CallFn::AvgOverTime, &window_samples, 30_000, None, 0),
            Some(5.0)
        );
        assert_eq!(
            window(CallFn::CountOverTime, &window_samples, 30_000, None, 0),
            Some(3.0)
        );
        assert_eq!(
            window(CallFn::FirstOverTime, &window_samples, 30_000, None, 0),
            Some(0.0)
        );
        assert_eq!(
            window(CallFn::LastOverTime, &window_samples, 30_000, None, 0),
            Some(10.0)
        );
        assert_eq!(
            window(CallFn::PresentOverTime, &window_samples, 30_000, None, 0),
            Some(1.0)
        );
        assert_eq!(
            window(CallFn::AbsentOverTime, &window_samples, 30_000, None, 0),
            Some(0.0)
        );
        // A single sample cannot produce an instant rate.
        let single = samples(&[(0, 1.0)]);
        assert_eq!(window(CallFn::Irate, &single, 10_000, None, 0), None);
    }
}
