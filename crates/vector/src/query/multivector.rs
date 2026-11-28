//! Multivector / MaxSim comparator (020 T091; FR-023; research R11).
//!
//! A multivector is a token-level array of dense vectors (a "multi-dense" point).
//! It is compared with **MaxSim**: for each query token, take the best (in the
//! metric's native order) similarity over the point's tokens and sum. Unequal
//! token counts between the query and the point are **not** an error — the
//! comparator handles the shape mismatch. The dense metric is reused per token
//! pair, so no parallel metric model is introduced.

use crate::metric::{larger_better, score};
use spacestorage_types::VectorMetric;

/// A multivector: a token-level array of dense vectors (FR-023).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Multivector {
    /// The per-token dense vectors.
    pub tokens: Vec<Vec<f32>>,
}

impl Multivector {
    /// Wrap a token array.
    pub fn new(tokens: Vec<Vec<f32>>) -> Self {
        Self { tokens }
    }

    /// Number of tokens.
    pub fn len(&self) -> usize {
        self.tokens.len()
    }

    /// Whether the multivector carries no tokens.
    pub fn is_empty(&self) -> bool {
        self.tokens.is_empty()
    }
}

/// The MaxSim score of `query` against `point` under `metric` (FR-023).
///
/// For every query token the best score over the point's tokens is taken — the
/// maximum for a larger-better metric (`cosine`/`dot`), the minimum for a
/// smaller-better metric (`euclid`/`manhattan`) — and the per-token scores are
/// summed, so the result stays in the metric's native order. A missing operand
/// (no tokens on either side) scores `0.0` rather than erroring: unequal token
/// counts are not an error.
pub fn maxsim(metric: VectorMetric, query: &Multivector, point: &Multivector) -> f32 {
    if query.is_empty() || point.is_empty() {
        return 0.0;
    }
    let larger_better = larger_better(metric);
    let mut total = 0.0f32;
    for query_token in &query.tokens {
        let mut best: Option<f32> = None;
        for point_token in &point.tokens {
            let s = score(metric, query_token, point_token);
            best = Some(match best {
                None => s,
                Some(b) if larger_better => b.max(s),
                Some(b) => b.min(s),
            });
        }
        total += best.unwrap_or(0.0);
    }
    total
}

#[cfg(test)]
mod tests {
    use super::*;

    /// T086 (FR-023): MaxSim sums the per-query-token best similarity.
    #[test]
    fn maxsim_sums_each_query_token_best_match() {
        let query = Multivector::new(vec![vec![1.0, 0.0], vec![0.0, 1.0]]);
        let point = Multivector::new(vec![vec![1.0, 0.0], vec![0.0, 1.0]]);
        // Two perfect cosine matches → 2.0.
        assert!((maxsim(VectorMetric::Cosine, &query, &point) - 2.0).abs() < 1e-6);

        // A point whose second token is a worse match lowers the sum.
        let weaker = Multivector::new(vec![vec![1.0, 0.0], vec![1.0, 1.0]]);
        let score = maxsim(VectorMetric::Cosine, &query, &weaker);
        assert!(score < 2.0 && score > 0.0, "{score}");
    }

    /// T086 (FR-023): unequal token counts are **not** an error, in either
    /// direction.
    #[test]
    fn unequal_token_counts_are_not_an_error() {
        let long = Multivector::new(vec![vec![1.0, 0.0], vec![0.0, 1.0], vec![1.0, 1.0]]);
        let short = Multivector::new(vec![vec![1.0, 0.0]]);
        // Query longer than point.
        let a = maxsim(VectorMetric::Cosine, &long, &short);
        // Query shorter than point.
        let b = maxsim(VectorMetric::Cosine, &short, &long);
        assert!(a > 0.0 && b > 0.0);
        // Only one query token in `b`, scored against all three point tokens.
        assert!((b - 1.0).abs() < 1e-6, "{b}");
        // An empty operand scores 0.0, never an error/NaN.
        assert_eq!(maxsim(VectorMetric::Cosine, &Multivector::default(), &short), 0.0);
        assert!(!maxsim(VectorMetric::Cosine, &short, &Multivector::default()).is_nan());
    }

    /// T086 (FR-023/FR-031): the comparator respects the metric's native order.
    #[test]
    fn maxsim_respects_metric_order() {
        let query = Multivector::new(vec![vec![1.0, 0.0]]);
        let near = Multivector::new(vec![vec![1.0, 0.1]]);
        let far = Multivector::new(vec![vec![0.0, 1.0]]);
        // Cosine: near is a better (larger) match.
        assert!(
            maxsim(VectorMetric::Cosine, &query, &near)
                > maxsim(VectorMetric::Cosine, &query, &far)
        );
        // Euclid: near is a better (smaller) distance.
        assert!(
            maxsim(VectorMetric::Euclid, &query, &near)
                < maxsim(VectorMetric::Euclid, &query, &far)
        );
    }
}
