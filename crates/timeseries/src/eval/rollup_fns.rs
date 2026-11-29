//! Additive per-step `rollup*` kernels (`021` T081/T068; FR-062).
//!
//! A `rollup*` function reads one range vector and reports, at **every** input
//! timestamp, the minimum, the average and the maximum of a transformed window
//! ending at that timestamp. Three series come out of every input series,
//! distinguished by the `rollup` label (`rollup="min"|"avg"|"max"`), and each
//! keeps the input labels. That is why the fence needs one construct per
//! transform instead of one per fold: the fold is carried in the label.
//!
//! The transforms:
//!
//! | function | window value |
//! |---|---|
//! | `rollup` | the sample value |
//! | `rollup_delta` | the difference to the previous sample |
//! | `rollup_rate` | that difference per second |
//! | `rollup_increase` | `max(0, delta)` |
//!
//! The window is `(t - window, t]`, the same half-open interval every Prometheus
//! range selector uses, so a gap larger than the window simply leaves the
//! window with fewer values; it never bridges and never invents a point. A
//! single sample has no delta, so the three delta-derived transforms emit
//! nothing while `rollup` emits its own value at `min = avg = max`.

use crate::RangeSeries;
use crate::model::sample::Sample;
use crate::promql::lower::CallFn;

/// The label the three folded series carry.
pub const ROLLUP_LABEL: &str = "rollup";

/// The three folds, in emission order.
pub const ROLLUP_FOLDS: [&str; 3] = ["min", "avg", "max"];

/// Apply a `rollup*` kernel to every input series.
pub fn apply(func: CallFn, input: &[RangeSeries], window_ms: i64) -> Vec<RangeSeries> {
    if window_ms <= 0 {
        return Vec::new();
    }
    let mut out = Vec::new();
    for series in input {
        let transformed = transform(func, &series.samples);
        if transformed.is_empty() {
            continue;
        }
        for fold in ROLLUP_FOLDS {
            let samples = per_step(fold, &transformed, window_ms);
            if samples.is_empty() {
                continue;
            }
            out.push(RangeSeries {
                labels: series
                    .labels
                    .with_label(ROLLUP_LABEL, fold)
                    .expect("the reserved rollup label is valid"),
                samples,
            });
        }
    }
    out
}

/// One input series' `(ts, value)` transform, in time order.
///
/// A sample that cannot be transformed (the first sample has no predecessor, a
/// stale marker never carries a value) contributes nothing and is never given a
/// synthetic value.
fn transform(func: CallFn, samples: &[Sample]) -> Vec<(i64, f64)> {
    let mut out = Vec::with_capacity(samples.len());
    let mut previous: Option<(i64, f64)> = None;
    for sample in samples {
        let Some(value) = sample.as_f64() else {
            continue;
        };
        if func == CallFn::Rollup {
            out.push((sample.ts, value));
            previous = Some((sample.ts, value));
            continue;
        }
        let Some((prev_ts, prev_value)) = previous else {
            previous = Some((sample.ts, value));
            continue;
        };
        let delta = value - prev_value;
        let transformed = match func {
            CallFn::RollupDelta => delta,
            CallFn::RollupIncrease => delta.max(0.0),
            CallFn::RollupRate => {
                let seconds = (sample.ts - prev_ts) as f64 / 1000.0;
                if seconds <= 0.0 {
                    previous = Some((sample.ts, value));
                    continue;
                }
                delta / seconds
            }
            _ => delta,
        };
        out.push((sample.ts, transformed));
        previous = Some((sample.ts, value));
    }
    out
}

/// Fold `transform` over `(ts - window, ts]` at every transformed timestamp.
fn per_step(fold: &str, transformed: &[(i64, f64)], window_ms: i64) -> Vec<Sample> {
    let mut out = Vec::with_capacity(transformed.len());
    for (ts, _) in transformed {
        let from = ts.saturating_sub(window_ms) + 1;
        let values: Vec<f64> = transformed
            .iter()
            .filter(|(other, _)| *other >= from && *other <= *ts)
            .map(|(_, value)| *value)
            .collect();
        if values.is_empty() {
            continue;
        }
        let value = match fold {
            "min" => values.iter().copied().fold(f64::INFINITY, f64::min),
            "max" => values.iter().copied().fold(f64::NEG_INFINITY, f64::max),
            _ => values.iter().sum::<f64>() / values.len() as f64,
        };
        out.push(Sample::float(*ts, value));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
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

    fn values(series: &RangeSeries) -> Vec<(i64, f64)> {
        series
            .samples
            .iter()
            .map(|sample| (sample.ts, sample.as_f64().unwrap()))
            .collect()
    }

    /// The reference evaluator, written as a plain loop over the raw samples so
    /// it cannot share the kernel's structure.
    fn reference(
        func: CallFn,
        samples: &[(i64, f64)],
        window_ms: i64,
        fold: &str,
    ) -> Vec<(i64, f64)> {
        let mut transformed: Vec<(i64, f64)> = Vec::new();
        for (index, (ts, value)) in samples.iter().enumerate() {
            match func {
                CallFn::Rollup => transformed.push((*ts, *value)),
                _ => {
                    if index == 0 {
                        continue;
                    }
                    let (prev_ts, prev_value) = samples[index - 1];
                    let delta = value - prev_value;
                    let value = match func {
                        CallFn::RollupDelta => delta,
                        CallFn::RollupIncrease => {
                            if delta > 0.0 {
                                delta
                            } else {
                                0.0
                            }
                        }
                        CallFn::RollupRate => delta / ((*ts - prev_ts) as f64 / 1000.0),
                        _ => delta,
                    };
                    transformed.push((*ts, value));
                }
            }
        }
        let mut out = Vec::new();
        for &(ts, _) in &transformed {
            let from = ts - window_ms;
            let window: Vec<f64> = transformed
                .iter()
                .filter(|(other, _)| *other > from && *other <= ts)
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
            out.push((ts, value));
        }
        out
    }

    /// T068 (FR-062): the four `rollup*` functions emit per-step min/avg/max
    /// over the requested window and match the reference.
    #[test]
    fn t068_rollup_family_matches_the_reference() {
        let samples = [(0, 0.0), (10_000, 2.0), (20_000, 6.0), (30_000, 6.0)];
        for func in [
            CallFn::Rollup,
            CallFn::RollupRate,
            CallFn::RollupDelta,
            CallFn::RollupIncrease,
        ] {
            let input = [series("h1", &samples)];
            for window in [10_000, 20_000, 60_000] {
                let out = apply(func, &input, window);
                assert_eq!(out.len(), 3, "{func:?} @ {window}");
                for (index, fold) in ROLLUP_FOLDS.iter().enumerate() {
                    let emitted = &out[index];
                    assert_eq!(emitted.labels.get(ROLLUP_LABEL), Some(*fold));
                    assert_eq!(emitted.labels.get("host"), Some("h1"));
                    assert_eq!(emitted.labels.get("__name__"), Some("m"));
                    let expected = reference(func, &samples, window, fold);
                    assert_eq!(values(emitted), expected, "{func:?} {fold} @ {window}");
                }
            }
        }

        // Concrete arithmetic for the plain `rollup`: at 20s with a 20s window
        // the three folds see `2, 6` and report min 2, avg 4, max 6.
        let out = apply(CallFn::Rollup, &[series("h1", &samples)], 20_000);
        let at = |series: &RangeSeries| {
            series
                .samples
                .iter()
                .find(|sample| sample.ts == 20_000)
                .and_then(|sample| sample.as_f64())
        };
        assert_eq!(at(&out[0]), Some(2.0), "min");
        assert_eq!(at(&out[1]), Some(4.0), "avg");
        assert_eq!(at(&out[2]), Some(6.0), "max");
    }

    /// T068: a single sample, a gap wider than the window, and a stale marker.
    #[test]
    fn t068_rollup_handles_gaps_and_single_samples() {
        // One sample: `rollup` reports it, the delta-derived transforms have no
        // predecessor and emit nothing.
        let single = [series("h1", &[(0, 5.0)])];
        let raw = apply(CallFn::Rollup, &single, 10_000);
        assert_eq!(raw.len(), 3);
        for series in &raw {
            assert_eq!(values(series), vec![(0, 5.0)]);
        }
        for func in [
            CallFn::RollupRate,
            CallFn::RollupDelta,
            CallFn::RollupIncrease,
        ] {
            assert!(
                apply(func, &single, 10_000).is_empty(),
                "{func:?} needs two samples"
            );
        }

        // A gap of 60s with a 10s window: no window ever contains two samples,
        // so every fold equals the single transformed value in it.
        let gapped = [series("h1", &[(0, 1.0), (60_000, 4.0)])];
        let out = apply(CallFn::RollupDelta, &gapped, 10_000);
        assert_eq!(out.len(), 3);
        for series in &out {
            assert_eq!(values(series), vec![(60_000, 3.0)]);
        }
        // Widen the window and the delta is folded with nothing else, still 3.
        let out = apply(CallFn::RollupDelta, &gapped, 120_000);
        assert_eq!(values(&out[0]), vec![(60_000, 3.0)]);
        assert_eq!(values(&out[2]), vec![(60_000, 3.0)]);

        // An increase never goes negative.
        let dropped = [series("h1", &[(0, 5.0), (10_000, 2.0)])];
        let out = apply(CallFn::RollupIncrease, &dropped, 10_000);
        assert_eq!(values(&out[0]), vec![(10_000, 0.0)]);
        let out = apply(CallFn::RollupDelta, &dropped, 10_000);
        assert_eq!(values(&out[0]), vec![(10_000, -3.0)]);

        // A stale marker is skipped: it neither anchors a delta nor emits.
        let stale = [RangeSeries {
            labels: Labels::new([("__name__".to_string(), "m".to_string())]).unwrap(),
            samples: vec![
                Sample::float(0, 1.0),
                Sample::new(10_000, crate::model::sample::SampleValue::stale_marker()),
                Sample::float(20_000, 3.0),
            ],
        }];
        let out = apply(CallFn::RollupDelta, &stale, 30_000);
        // The delta is taken against the last real sample, 0 → 20s.
        assert_eq!(values(&out[0]), vec![(20_000, 2.0)]);
    }

    /// T068: each input series yields its own three series and a zero window is
    /// refused (no sample is ever silently widened).
    #[test]
    fn t068_rollup_emits_three_series_per_input() {
        let out = apply(
            CallFn::Rollup,
            &[
                series("h1", &[(0, 1.0), (10_000, 3.0)]),
                series("h2", &[(0, 4.0), (10_000, 6.0)]),
            ],
            10_000,
        );
        assert_eq!(out.len(), 6);
        assert!(apply(CallFn::Rollup, &[series("h1", &[(0, 1.0)])], 0).is_empty());
        assert!(apply(CallFn::Rollup, &[], 10_000).is_empty());
    }
}
