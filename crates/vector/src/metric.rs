//! Distance metrics, aliases, score order, cosine preprocessing (020 T032).
//!
//! No parallel metric hierarchy: the canonical metric vocabulary is
//! [`spacestorage_types::VectorMetric`] (registered through the `003` extension
//! path). This module adds the engine-facing behaviour — the score functions and
//! the idempotent `cosine` normalisation — on top of that single vocabulary
//! (FR-030/FR-031/FR-032).

use crate::error::VectorError;
use spacestorage_types::{ScoreOrder, VECTOR_METRICS};

/// The single canonical metric vocabulary (no parallel list).
pub use spacestorage_types::VectorMetric as Metric;

/// Normalise a metric name/alias to its canonical item (FR-030).
pub fn normalise(name: &str) -> Option<Metric> {
    Metric::parse(name)
}

/// The registered metric vocabulary, answered from the `003` inventory.
pub fn all_metrics() -> &'static [&'static str] {
    VECTOR_METRICS
}

/// Whether the metric's scores are better when larger (FR-031).
pub fn larger_better(metric: Metric) -> bool {
    metric.score_order() == ScoreOrder::LargerBetter
}

fn norm_sq(v: &[f32], n: usize) -> f32 {
    (0..n).map(|i| v[i] * v[i]).sum()
}

/// The metric-native score between two equal-purpose vectors. Infallible: a
/// zero-norm `cosine` comparison yields `0.0`, never `NaN` (FR-032).
pub fn score(metric: Metric, a: &[f32], b: &[f32]) -> f32 {
    let n = a.len().min(b.len());
    match metric {
        Metric::Cosine => {
            let dot: f32 = (0..n).map(|i| a[i] * b[i]).sum();
            let na = norm_sq(a, n).sqrt();
            let nb = norm_sq(b, n).sqrt();
            if na == 0.0 || nb == 0.0 {
                0.0
            } else {
                dot / (na * nb)
            }
        }
        Metric::Dot => (0..n).map(|i| a[i] * b[i]).sum(),
        Metric::Euclid => (0..n).map(|i| (a[i] - b[i]).powi(2)).sum::<f32>().sqrt(),
        Metric::Manhattan => (0..n).map(|i| (a[i] - b[i]).abs()).sum(),
    }
}

/// A **larger-is-better** similarity derived from the metric-native score
/// (FR-030/FR-031). The Query API compositions (recommend/discover/context/MMR/
/// formula) combine similarities, so they must share one orientation: the native
/// score for a larger-better metric (`cosine`/`dot`), its negation for a
/// smaller-better metric (`euclid`/`manhattan`). Symmetric in its operands.
pub fn similarity(metric: Metric, a: &[f32], b: &[f32]) -> f32 {
    let s = score(metric, a, b);
    if larger_better(metric) {
        s
    } else {
        -s
    }
}

/// The metric-native score, refusing a zero-norm `cosine` operand instead of
/// returning a meaningless value (FR-032).
pub fn checked_score(metric: Metric, a: &[f32], b: &[f32]) -> Result<f32, VectorError> {
    if metric == Metric::Cosine {
        for (which, v) in [("a", a), ("b", b)] {
            if v.iter().all(|x| *x == 0.0) {
                return Err(VectorError::ZeroNormCosine {
                    vector_name: which.to_string(),
                });
            }
        }
    }
    Ok(score(metric, a, b))
}

/// Idempotent per-named-vector `cosine` preprocessing: scale a vector to unit
/// norm. A zero-norm vector is refused naming the vector (FR-032).
pub fn cosine_normalise(vector_name: &str, vector: &[f32]) -> Result<Vec<f32>, VectorError> {
    let norm = vector.iter().map(|x| x * x).sum::<f32>().sqrt();
    if norm == 0.0 {
        return Err(VectorError::ZeroNormCosine {
            vector_name: vector_name.to_string(),
        });
    }
    Ok(vector.iter().map(|x| x / norm).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::VectorError;
    use spacestorage_types::ScoreOrder;

    #[test]
    fn score_order_is_a_property_of_the_metric() {
        assert_eq!(Metric::Cosine.score_order(), ScoreOrder::LargerBetter);
        assert_eq!(Metric::Dot.score_order(), ScoreOrder::LargerBetter);
        assert_eq!(Metric::Euclid.score_order(), ScoreOrder::SmallerBetter);
        assert_eq!(Metric::Manhattan.score_order(), ScoreOrder::SmallerBetter);
    }

    #[test]
    fn aliases_normalise_to_canonical_items() {
        assert_eq!(normalise("cosine"), Some(Metric::Cosine));
        assert_eq!(normalise("l2"), Some(Metric::Euclid));
        assert_eq!(normalise("inner_product"), Some(Metric::Dot));
        assert_eq!(normalise("l1"), Some(Metric::Manhattan));
        assert_eq!(normalise("  L2 "), Some(Metric::Euclid));
        assert_eq!(normalise("hamming"), None);
        // The registered metric vocabulary is the types inventory (no parallel list).
        assert_eq!(all_metrics(), spacestorage_types::VECTOR_METRICS);
    }

    #[test]
    fn cosine_and_dot_are_larger_better_euclid_and_manhattan_smaller_better() {
        let a = [1.0_f32, 0.0];
        let b = [0.9_f32, 0.1];
        assert!(score(Metric::Cosine, &a, &a) > score(Metric::Cosine, &a, &b));
        assert!(score(Metric::Dot, &a, &a) > score(Metric::Dot, &a, &b));
        assert!(score(Metric::Euclid, &a, &a) < score(Metric::Euclid, &a, &b));
        assert!(score(Metric::Manhattan, &a, &a) < score(Metric::Manhattan, &a, &b));
        assert!((score(Metric::Dot, &a, &a) - 1.0).abs() < 1e-6);
        assert!((score(Metric::Manhattan, &a, &a)).abs() < 1e-6);
    }

    #[test]
    fn similarity_is_larger_better_for_every_metric() {
        let a = [1.0_f32, 0.0];
        let near = [0.9_f32, 0.1];
        let far = [0.0_f32, 1.0];
        for metric in [Metric::Cosine, Metric::Dot, Metric::Euclid, Metric::Manhattan] {
            assert!(
                similarity(metric, &a, &near) > similarity(metric, &a, &far),
                "{metric:?} similarity is not larger-better"
            );
        }
        // For a smaller-better metric the similarity is the negated distance.
        assert_eq!(similarity(Metric::Euclid, &a, &a), -score(Metric::Euclid, &a, &a));
    }

    #[test]
    fn zero_norm_cosine_is_refused_and_never_nan() {
        let zero = [0.0_f32, 0.0];
        let q = [1.0_f32, 0.0];
        let err = checked_score(Metric::Cosine, &zero, &q).unwrap_err();
        assert!(matches!(err, VectorError::ZeroNormCosine { .. }), "{err:?}");
        let err = checked_score(Metric::Cosine, &q, &zero).unwrap_err();
        assert!(matches!(err, VectorError::ZeroNormCosine { .. }), "{err:?}");
        // The infallible index path documents the rule as 0.0 — never NaN.
        assert!(!score(Metric::Cosine, &zero, &q).is_nan());
    }

    #[test]
    fn cosine_preprocessing_is_idempotent_and_refuses_zero_norm() {
        let v = [3.0_f32, 4.0];
        let n1 = cosine_normalise("dense", &v).unwrap();
        assert!((n1[0] - 0.6).abs() < 1e-6 && (n1[1] - 0.8).abs() < 1e-6);
        let n2 = cosine_normalise("dense", &n1).unwrap();
        assert!((n2[0] - n1[0]).abs() < 1e-6 && (n2[1] - n1[1]).abs() < 1e-6);
        let err = cosine_normalise("dense", &[0.0, 0.0]).unwrap_err();
        assert!(matches!(err, VectorError::ZeroNormCosine { .. }), "{err:?}");
    }
}
