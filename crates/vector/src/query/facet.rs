//! `facet` — value counts for a payload field (020 T039; FR-070/FR-074).
//!
//! v1 requires a `facet` payload index; the count computation is a thin
//! composition over the payload field (contracts/queries.md §1).

use crate::model::payload::resolve_path;
use crate::model::point::Point;
use serde_json::Value;
use std::collections::BTreeMap;

/// The `(value, count)` facet list for `field`, most frequent first, tie-broken
/// by value so the result is deterministic (FR-070).
pub fn facet(points: &[Point], field: &str, limit: usize) -> Vec<(Value, usize)> {
    let mut counts: BTreeMap<String, (Value, usize)> = BTreeMap::new();
    for point in points {
        let Some(payload) = &point.payload else {
            continue;
        };
        let Some(value) = resolve_path(payload, field) else {
            continue;
        };
        let key = value.to_string();
        counts
            .entry(key)
            .and_modify(|(_, count)| *count += 1)
            .or_insert_with(|| (value.clone(), 1));
    }
    let mut out: Vec<(Value, usize)> = counts.into_values().collect();
    out.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.to_string().cmp(&b.0.to_string())));
    out.truncate(limit);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn facet_counts_values_most_frequent_first() {
        let mut pts = Vec::new();
        for (i, group) in ["a", "a", "b"].iter().enumerate() {
            let mut p = Point::new(format!("p{i}"));
            p.payload = Some(serde_json::json!({ "g": group }));
            pts.push(p);
        }
        let counts = facet(&pts, "g", 10);
        assert_eq!(counts.len(), 2);
        assert_eq!(counts[0], (serde_json::json!("a"), 2));
        assert_eq!(counts[1], (serde_json::json!("b"), 1));
    }
}
