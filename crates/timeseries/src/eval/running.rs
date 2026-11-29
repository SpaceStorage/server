//! Additive `running_*` kernels (`021` T080/T067; FR-062).
//!
//! A `running_*` function turns a range vector into a range vector with the
//! **same** number of samples: the value at each input timestamp is the
//! aggregate of every sample from the start of that series up to and including
//! that timestamp. That prefix semantics is what makes `running_sum` the
//! inverse of a delta: a counter `0, 1, 3, 6` becomes `0, 1, 4, 10`.
//!
//! State is per series, so a series boundary resets the accumulator; nothing is
//! carried between series and no whole-window aggregate is ever substituted for
//! the prefix. Stale markers neither contribute nor emit a point.

use crate::RangeSeries;
use crate::model::sample::Sample;
use crate::promql::lower::CallFn;

/// Apply a `running_*` kernel to every input series.
///
/// A non-`running_*` function is a lowering bug; it is treated as
/// [`CallFn::RunningSum`] only by never being passed here — the caller matches
/// on the four names first.
pub fn apply(func: CallFn, input: &[RangeSeries]) -> Vec<RangeSeries> {
    input
        .iter()
        .filter_map(|series| {
            let samples = running_samples(func, &series.samples);
            if samples.is_empty() {
                return None;
            }
            Some(RangeSeries {
                labels: series.labels.clone(),
                samples,
            })
        })
        .collect()
}

/// The prefix series for one input series.
pub fn running_samples(func: CallFn, samples: &[Sample]) -> Vec<Sample> {
    let mut out = Vec::with_capacity(samples.len());
    let mut count = 0u64;
    let mut sum = 0.0f64;
    let mut min = f64::INFINITY;
    let mut max = f64::NEG_INFINITY;
    for sample in samples {
        let Some(value) = sample.as_f64() else {
            // A stale marker ends nothing: prefix state survives it.
            continue;
        };
        count += 1;
        sum += value;
        min = min.min(value);
        max = max.max(value);
        let value = match func {
            CallFn::RunningAvg => sum / count as f64,
            CallFn::RunningMin => min,
            CallFn::RunningMax => max,
            _ => sum,
        };
        out.push(Sample::float(sample.ts, value));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::sample::SampleValue;
    use crate::model::series::Labels;

    fn series(host: &str, values: &[(i64, f64)]) -> RangeSeries {
        RangeSeries {
            labels: Labels::new([
                ("__name__".to_string(), "m".to_string()),
                ("host".to_string(), host.to_string()),
            ])
            .unwrap(),
            samples: values
                .iter()
                .map(|(ts, value)| Sample::float(*ts, *value))
                .collect(),
        }
    }

    /// The reference evaluator: one pass per series, prefix aggregate, reset at
    /// the series boundary. `steps` is `(output_ts, prefix_values)`.
    fn reference(func: CallFn, values: &[(i64, f64)]) -> Vec<(i64, f64)> {
        let mut out = Vec::new();
        let mut prefix: Vec<f64> = Vec::new();
        for (ts, value) in values {
            prefix.push(*value);
            let folded = match func {
                CallFn::RunningAvg => prefix.iter().sum::<f64>() / prefix.len() as f64,
                CallFn::RunningMin => prefix.iter().copied().fold(f64::INFINITY, f64::min),
                CallFn::RunningMax => prefix.iter().copied().fold(f64::NEG_INFINITY, f64::max),
                _ => prefix.iter().sum(),
            };
            out.push((*ts, folded));
        }
        out
    }

    /// T067 (FR-062): the four running functions accumulate **up to each
    /// evaluation step**, not over the whole window, and match the reference.
    #[test]
    fn t067_running_family_uses_prefix_semantics() {
        let values = [(0, 0.0), (10_000, 1.0), (20_000, 3.0), (30_000, 6.0)];
        let cases = [
            (
                CallFn::RunningSum,
                vec![(0, 0.0), (10_000, 1.0), (20_000, 4.0), (30_000, 10.0)],
            ),
            (
                CallFn::RunningAvg,
                vec![(0, 0.0), (10_000, 0.5), (20_000, 4.0 / 3.0), (30_000, 2.5)],
            ),
            (
                CallFn::RunningMin,
                vec![(0, 0.0), (10_000, 0.0), (20_000, 0.0), (30_000, 0.0)],
            ),
            (
                CallFn::RunningMax,
                vec![(0, 0.0), (10_000, 1.0), (20_000, 3.0), (30_000, 6.0)],
            ),
        ];
        for (func, expected) in cases {
            let out = apply(func, &[series("h1", &values)]);
            assert_eq!(out.len(), 1, "{func:?}");
            let actual: Vec<(i64, f64)> = out[0]
                .samples
                .iter()
                .map(|sample| (sample.ts, sample.as_f64().unwrap()))
                .collect();
            let reference = reference(func, &values);
            assert_eq!(actual.len(), reference.len(), "{func:?}");
            for ((ts, value), (rts, rvalue)) in actual.iter().zip(reference.iter()) {
                assert_eq!(ts, rts, "{func:?}");
                assert!((value - rvalue).abs() < 1e-12, "{func:?} at {ts}");
            }
            assert_eq!(actual, expected, "{func:?}");
        }
    }

    /// T067: the accumulator resets at a series boundary and never leaks a
    /// whole-window value: each output point differs from the total sum unless
    /// it is the last one.
    #[test]
    fn t067_running_state_resets_per_series() {
        let out = apply(
            CallFn::RunningSum,
            &[
                series("h1", &[(0, 5.0), (10_000, 5.0)]),
                series("h2", &[(0, 1.0), (10_000, 2.0)]),
            ],
        );
        assert_eq!(out.len(), 2);
        let h1: Vec<f64> = out[0].samples.iter().map(|s| s.as_f64().unwrap()).collect();
        let h2: Vec<f64> = out[1].samples.iter().map(|s| s.as_f64().unwrap()).collect();
        assert_eq!(h1, vec![5.0, 10.0]);
        assert_eq!(h2, vec![1.0, 3.0]);
        // The first point of each series is the first sample, not the sum of
        // the series' window.
        assert_eq!(out[0].samples[0].as_f64(), Some(5.0));
        assert_eq!(out[1].samples[0].as_f64(), Some(1.0));
    }

    /// T067: one sample is its own prefix, an empty series emits nothing, and a
    /// stale marker is skipped without resetting the accumulator.
    #[test]
    fn t067_running_handles_single_and_stale_samples() {
        let single = apply(CallFn::RunningAvg, &[series("h1", &[(0, 4.0)])]);
        assert_eq!(single[0].samples.len(), 1);
        assert_eq!(single[0].samples[0].as_f64(), Some(4.0));
        assert!(apply(CallFn::RunningSum, &[]).is_empty());

        let with_stale = RangeSeries {
            labels: Labels::new([("__name__".to_string(), "m".to_string())]).unwrap(),
            samples: vec![
                Sample::float(0, 2.0),
                Sample::new(10_000, SampleValue::stale_marker()),
                Sample::float(20_000, 3.0),
            ],
        };
        let out = apply(CallFn::RunningSum, &[with_stale]);
        let values: Vec<(i64, f64)> = out[0]
            .samples
            .iter()
            .map(|sample| (sample.ts, sample.as_f64().unwrap()))
            .collect();
        assert_eq!(values, vec![(0, 2.0), (20_000, 5.0)]);
    }

    /// T067: the kernels only ever see the four names.
    #[test]
    fn t067_running_names_map_to_kernels() {
        for func in [
            CallFn::RunningSum,
            CallFn::RunningAvg,
            CallFn::RunningMin,
            CallFn::RunningMax,
        ] {
            assert!(func.returns_matrix(), "{func:?}");
            assert_eq!(CallFn::parse(func.as_str()), Some(func));
        }
        // The selector has three equality matchers in this fixture, proving the
        // helper's label plumbing is untouched by the kernel.
        let out = apply(
            CallFn::RunningMax,
            &[RangeSeries {
                labels: Labels::new([
                    ("__name__".to_string(), "m".to_string()),
                    ("job".to_string(), "api".to_string()),
                ])
                .unwrap(),
                samples: vec![Sample::float(0, 1.0)],
            }],
        );
        assert_eq!(out[0].labels.get("job"), Some("api"));
    }
}
