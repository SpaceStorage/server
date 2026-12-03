//! Aggregation shape validation and the bounded bucket plan (`T099`;
//! `FR-OS-714`, `FR-OS-1721`).
//!
//! Parsing already refuses an unknown family, a scripted aggregation and a
//! nesting depth past [`super::registry::MAX_DEPTH`]. This module adds the
//! *upper bound* a hostile request cannot exceed: how many buckets the request
//! could possibly create, and a byte estimate the request breaker reserves
//! before any allocation. The estimate is deliberately an upper bound; it is
//! never used to claim a result, only to refuse early.

use std::collections::BTreeMap;

use crate::error::SearchError;

use super::registry::{Aggregation, MAX_DEPTH};

/// The declared number of buckets the aggregation tree can create.
///
/// A `terms`/`composite` contributes at most its `size`, `range` its range
/// count and `filters` its filter count plus the other bucket; nested
/// sub-aggregations add their own bound. Container aggregations (`filter`,
/// `missing`, `nested`) contribute only their children. Data-dependent
/// aggregations (`histogram`, `date_histogram`) have no declared bound here;
/// execution refuses the bucket past `search.max_buckets` instead.
pub fn plan_buckets(aggs: &BTreeMap<String, Aggregation>) -> usize {
    plan_map(aggs, 0)
}

fn plan_map(aggs: &BTreeMap<String, Aggregation>, depth: usize) -> usize {
    if depth > MAX_DEPTH {
        return 0;
    }
    aggs.values().map(|agg| plan_one(agg, depth)).sum()
}

fn plan_one(agg: &Aggregation, depth: usize) -> usize {
    match agg {
        Aggregation::Terms { size, aggs, .. } => {
            *size as usize + plan_map(aggs, depth + 1)
        }
        Aggregation::DateHistogram { aggs, .. } | Aggregation::Histogram { aggs, .. } => {
            // The bucket count depends on the data, so it cannot be planned;
            // execution refuses the `search.max_buckets + 1` bucket through
            // `ensure_capacity`, which is what makes the request bounded.
            plan_map(aggs, depth + 1)
        }
        Aggregation::Range { ranges, aggs, .. } => {
            ranges.len() + plan_map(aggs, depth + 1)
        }
        Aggregation::Filters { filters, aggs, other_bucket, .. } => {
            filters.len() + usize::from(*other_bucket) + plan_map(aggs, depth + 1)
        }
        Aggregation::Composite { size, aggs, .. } => {
            *size as usize + plan_map(aggs, depth + 1)
        }
        Aggregation::Filter { aggs, .. }
        | Aggregation::Nested { aggs, .. }
        | Aggregation::ReverseNested { aggs, .. }
        | Aggregation::Missing { aggs, .. } => plan_map(aggs, depth + 1),
        Aggregation::Metric { .. } | Aggregation::Pipeline(_) => 0,
    }
}

/// Refuse a planned bucket count above `search.max_buckets` before execution.
pub fn check_plan(planned: usize, max_buckets: usize) -> Result<(), SearchError> {
    if planned > max_buckets {
        return Err(SearchError::TooManyBuckets {
            limit: max_buckets,
            requested: planned,
        });
    }
    Ok(())
}

/// The request-breaker bytes an aggregation holds while it runs.
///
/// One bucket costs a key, a count and its sub-aggregation slots; a bounded
/// sketch adds its declared footprint. `matched` is charged one doc-reference
/// per match because every bucket keeps the matching document set.
pub fn estimate_bytes(aggs: &BTreeMap<String, Aggregation>, matched: usize) -> usize {
    let buckets = plan_buckets(aggs).min(super::registry::DEFAULT_MAX_BUCKETS);
    let per_bucket = 256usize;
    let sketches = aggs.values().filter(|agg| is_approximate(agg)).count() * 64 * 1024;
    buckets
        .saturating_mul(per_bucket)
        .saturating_add(sketches)
        .saturating_add(matched.saturating_mul(16))
        .saturating_add(1024)
}

fn is_approximate(agg: &Aggregation) -> bool {
    match agg {
        Aggregation::Metric { kind, .. } => matches!(
            kind,
            super::registry::MetricKind::Cardinality
                | super::registry::MetricKind::Percentiles
                | super::registry::MetricKind::PercentileRanks
        ),
        Aggregation::Terms { aggs, .. }
        | Aggregation::DateHistogram { aggs, .. }
        | Aggregation::Histogram { aggs, .. }
        | Aggregation::Range { aggs, .. }
        | Aggregation::Filter { aggs, .. }
        | Aggregation::Filters { aggs, .. }
        | Aggregation::Nested { aggs, .. }
        | Aggregation::ReverseNested { aggs, .. }
        | Aggregation::Missing { aggs, .. }
        | Aggregation::Composite { aggs, .. } => aggs.values().any(is_approximate),
        Aggregation::Pipeline(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn parse(body: serde_json::Value) -> BTreeMap<String, Aggregation> {
        super::super::parse_aggregations("", &body).expect("parses")
    }

    #[test]
    fn a_terms_plan_is_bounded_by_size() {
        let aggs = parse(json!({"k": {"terms": {"field": "kind", "size": 7}}}));
        assert_eq!(plan_buckets(&aggs), 7);
    }

    #[test]
    fn nested_bucket_plans_add_up() {
        let aggs = parse(json!({
            "k": {"terms": {"field": "kind", "size": 3}, "aggs": {
                "r": {"range": {"field": "n", "ranges": [{"to": 1}, {"from": 1}]}}
            }}
        }));
        assert_eq!(plan_buckets(&aggs), 5);
    }

    #[test]
    fn a_plan_past_the_limit_is_refused_naming_the_limit() {
        let aggs = parse(json!({"k": {"terms": {"field": "kind", "size": 100}}}));
        let error = check_plan(plan_buckets(&aggs), 10).unwrap_err();
        assert!(matches!(
            error,
            SearchError::TooManyBuckets { limit: 10, requested: 100 }
        ));
        assert_eq!(error.http_status(), 429);
    }

    #[test]
    fn an_approximate_metric_charges_its_sketch_footprint() {
        let plain = parse(json!({"m": {"avg": {"field": "n"}}}));
        let sketch = parse(json!({"m": {"percentiles": {"field": "n"}}}));
        assert!(
            estimate_bytes(&sketch, 10) > estimate_bytes(&plain, 10),
            "a t-digest must reserve more than a scalar metric"
        );
    }
}
