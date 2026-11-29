//! The five native-histogram kernels (`021` T183/T187; FR-061).
//!
//! Every kernel consumes one stored [`Histogram`] and answers a scalar. The
//! histogram is first projected onto the ascending cumulative `(upper_bound,
//! count)` view (`Histogram::cumulative_buckets`), so the same interpolation the
//! classic `histogram_quantile` uses applies here and there is exactly one
//! bucket grid: `2^(index / 2^schema)`.
//!
//! Two refusals are deliberate and named at the call site, not here: a helper
//! over a non-histogram argument is refused before a kernel runs, and a classic
//! `le`-bucket float series is never synthesised into a histogram — a float
//! sample contributes nothing (`021` US7).

use crate::model::sample::Histogram;

/// The cumulative count at `value`, linearly interpolated inside the bucket that
/// contains it (the reference `histogram_fraction` step).
pub fn cumulative_at(value: f64, buckets: &[(f64, f64)]) -> f64 {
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

/// `histogram_quantile(q, h)`: the `q`-quantile of the stored observations.
pub fn quantile(q: f64, histogram: &Histogram) -> f64 {
    let buckets = histogram.cumulative_buckets();
    if buckets.is_empty() {
        return f64::NAN;
    }
    let total = buckets.last().map(|(_, count)| *count).unwrap_or(0.0);
    let rank = q.clamp(0.0, 1.0) * total;
    let mut previous_bound = 0.0;
    let mut previous_count = 0.0;
    for (bound, count) in &buckets {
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
    buckets.last().map(|(bound, _)| *bound).unwrap_or(f64::NAN)
}

/// `histogram_count(h)`: the observation count.
pub fn count(histogram: &Histogram) -> f64 {
    histogram.observations()
}

/// `histogram_sum(h)`: the observation sum.
pub fn sum(histogram: &Histogram) -> f64 {
    histogram.sum
}

/// `histogram_avg(h)`: `sum / count`; `NaN` for an empty histogram.
pub fn avg(histogram: &Histogram) -> f64 {
    let count = count(histogram);
    if count == 0.0 {
        f64::NAN
    } else {
        histogram.sum / count
    }
}

/// `histogram_fraction(lower, upper, h)`: the fraction of observations inside
/// `[lower, upper]`; `NaN` for an empty histogram.
pub fn fraction(lower: f64, upper: f64, histogram: &Histogram) -> f64 {
    let buckets = histogram.cumulative_buckets();
    let total = count(histogram);
    if total == 0.0 {
        return f64::NAN;
    }
    (cumulative_at(upper, &buckets) - cumulative_at(lower, &buckets)) / total
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `schema = 0` buckets are `(1, 2]`, `(2, 4]`, `(4, 8]` with counts 2, 4, 2.
    fn histogram() -> Histogram {
        Histogram {
            count: 8,
            sum: 24.0,
            schema: 0,
            zero_threshold: 0.0,
            zero_count: 0,
            positive_spans: vec![(0, 3)],
            positive_deltas: vec![2, 2, -2],
            negative_spans: Vec::new(),
            negative_deltas: Vec::new(),
        }
    }

    #[test]
    fn the_bucket_grid_is_exponential() {
        assert_eq!(Histogram::bound(0, 0), 1.0);
        assert_eq!(Histogram::bound(1, 0), 2.0);
        assert_eq!(Histogram::bound(-1, 0), 0.5);
        assert!((Histogram::bound(1, 1) - 2f64.sqrt()).abs() < 1e-12);
    }

    #[test]
    fn the_five_kernels_read_the_cumulative_view() {
        let histogram = histogram();
        let buckets = histogram.cumulative_buckets();
        assert_eq!(
            buckets.iter().map(|(_, count)| *count).collect::<Vec<_>>(),
            vec![2.0, 6.0, 8.0]
        );

        assert_eq!(count(&histogram), 8.0);
        assert_eq!(sum(&histogram), 24.0);
        assert_eq!(avg(&histogram), 3.0);

        // Rank 4 (q=0.5) interpolates inside (2, 4]: offset (4-2)/(6-2)=0.5.
        assert_eq!(quantile(0.5, &histogram), 3.0);
        // Rank 6 (q=0.75) sits exactly on the second bucket's upper bound.
        assert_eq!(quantile(0.75, &histogram), 4.0);
        // Rank 3 interpolates linearly inside (2, 4] at (3-2)/(6-2)=0.25.
        assert!((quantile(0.375, &histogram) - 2.5).abs() < 1e-12);
        // Rank 8 is the last bound.
        assert_eq!(quantile(1.0, &histogram), 8.0);

        // The half of the observations at or below 2 is 2/8.
        assert!((fraction(0.0, 2.0, &histogram) - 0.25).abs() < 1e-12);
        assert!((fraction(0.0, 8.0, &histogram) - 1.0).abs() < 1e-12);
    }

    #[test]
    fn an_empty_histogram_yields_nan_not_zero() {
        let empty = Histogram::new(0, 0.0);
        assert!(quantile(0.5, &empty).is_nan());
        assert!(avg(&empty).is_nan());
        assert!(fraction(0.0, 1.0, &empty).is_nan());
        assert_eq!(count(&empty), 0.0);
        assert_eq!(sum(&empty), 0.0);
    }
}
