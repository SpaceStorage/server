//! Vector matching: `on` / `ignoring`, `group_left` / `group_right`, and the
//! named refusals (`021` T078/T065; FR-061).
//!
//! Matching happens at *result* level over `(labels, value)` points, so both the
//! engine's instant results and a reference evaluator can use the same code
//! path. The default match key is the full label set **without** `__name__`,
//! exactly as Prometheus matches; `on(names)` keeps only the named labels and
//! `ignoring(names)` drops the named labels (and still drops `__name__` unless
//! it is named by `on`).
//!
//! A cardinality violation is refused naming the operator and the offending
//! label set; nothing is silently dropped. `bool` cannot be combined with
//! `group_left`/`group_right`, and a set operator accepts only `on`/`ignoring`
//! (`021` FR-061/FR-063).

use std::collections::BTreeMap;

use crate::error::TimeseriesError;
use crate::eval::binary::BinaryOp;
use crate::model::series::{Labels, METRIC_NAME_LABEL};
use crate::promql::ast::{Card, MatchingSpec};

/// One instant vector element.
#[derive(Debug, Clone, PartialEq)]
pub struct InstantPoint {
    pub labels: Labels,
    pub value: f64,
    /// The trace exemplar of the sample this point was read from, when the
    /// container opted in (`021` US7/T184). Arithmetic and aggregation drop it;
    /// a plain selector carries it through so `query_range` can return it.
    pub exemplar: Option<crate::model::sample::Exemplar>,
}

impl InstantPoint {
    /// A point with no exemplar, for every derived (non-selector) value.
    pub fn new(labels: Labels, value: f64) -> Self {
        Self {
            labels,
            value,
            exemplar: None,
        }
    }
}

/// An evaluated operand: a scalar or an instant vector.
#[derive(Debug, Clone, PartialEq)]
pub enum Evaluated {
    Scalar(f64),
    Vector(Vec<InstantPoint>),
}

impl Evaluated {
    pub fn points(&self) -> &[InstantPoint] {
        match self {
            Self::Scalar(_) => &[],
            Self::Vector(points) => points,
        }
    }
}

/// The matching key of a label set under a [`MatchingSpec`].
pub fn matching_key(labels: &Labels, matching: &MatchingSpec) -> String {
    let kept: Vec<(String, String)> = labels
        .iter()
        .filter(|(name, _)| match &matching.on {
            Some(on) => on.iter().any(|wanted| wanted == name),
            None => {
                *name != METRIC_NAME_LABEL && !matching.ignoring.iter().any(|drop| drop == name)
            }
        })
        .map(|(name, value)| (name.to_string(), value.to_string()))
        .collect();
    Labels::new(kept)
        .expect("a subset of a valid label set is valid")
        .canonical_key()
}

/// Refuse the combinations the accepted matrix does not allow, before any
/// pairing work happens.
pub fn validate(
    op: BinaryOp,
    bool_modifier: bool,
    matching: &MatchingSpec,
) -> Result<(), TimeseriesError> {
    if bool_modifier && matching.card != Card::OneToOne {
        return Err(TimeseriesError::VectorMatch {
            op: op.as_str().into(),
            labels: matching_labels(matching),
            reason: "`bool` cannot be combined with group_left/group_right".into(),
        });
    }
    if bool_modifier && op.is_set() {
        return Err(TimeseriesError::VectorMatch {
            op: op.as_str().into(),
            labels: matching_labels(matching),
            reason: "`bool` is not allowed on a set operator".into(),
        });
    }
    if op.is_set() && matching.card != Card::OneToOne {
        return Err(TimeseriesError::VectorMatch {
            op: op.as_str().into(),
            labels: matching_labels(matching),
            reason: "a set operator accepts only on/ignoring, not group_left/group_right".into(),
        });
    }
    Ok(())
}

fn matching_labels(matching: &MatchingSpec) -> String {
    match &matching.on {
        Some(on) => format!("on({})", on.join(",")),
        None if !matching.ignoring.is_empty() => {
            format!("ignoring({})", matching.ignoring.join(","))
        }
        None => "<full label set>".into(),
    }
}

/// A readable rendering of a label set for a refusal message (`{host="h1"}`).
fn describe(labels: &Labels) -> String {
    let mut out = String::from("{");
    let mut first = true;
    for (name, value) in labels.iter() {
        if !first {
            out.push(',');
        }
        first = false;
        out.push_str(name);
        out.push_str("=\"");
        out.push_str(value);
        out.push('"');
    }
    out.push('}');
    out
}

/// Pair indices for an arithmetic/comparison vector-to-vector operation.
pub fn pair_indices(
    lhs: &[InstantPoint],
    rhs: &[InstantPoint],
    matching: &MatchingSpec,
    op: BinaryOp,
) -> Result<Vec<(usize, usize)>, TimeseriesError> {
    let mut left_groups: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (index, point) in lhs.iter().enumerate() {
        left_groups
            .entry(matching_key(&point.labels, matching))
            .or_default()
            .push(index);
    }
    let mut right_groups: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (index, point) in rhs.iter().enumerate() {
        right_groups
            .entry(matching_key(&point.labels, matching))
            .or_default()
            .push(index);
    }

    let mut pairs = Vec::new();
    for (key, left) in &left_groups {
        let Some(right) = right_groups.get(key) else {
            continue;
        };
        match matching.card {
            Card::OneToOne => {
                if left.len() > 1 || right.len() > 1 {
                    return Err(TimeseriesError::VectorMatch {
                        op: op.as_str().into(),
                        labels: describe(&lhs[left[0]].labels),
                        reason:
                            "many-to-many matching: each label set must be unique on both sides"
                                .into(),
                    });
                }
                pairs.push((left[0], right[0]));
            }
            Card::ManyToOne => {
                // `group_left`: the right side must be the "one" side.
                if right.len() > 1 {
                    return Err(TimeseriesError::VectorMatch {
                        op: op.as_str().into(),
                        labels: describe(&rhs[right[0]].labels),
                        reason: "group_left requires exactly one series on the right side".into(),
                    });
                }
                for left_index in left {
                    pairs.push((*left_index, right[0]));
                }
            }
            Card::OneToMany => {
                // `group_right`: the left side must be the "one" side.
                if left.len() > 1 {
                    return Err(TimeseriesError::VectorMatch {
                        op: op.as_str().into(),
                        labels: describe(&lhs[left[0]].labels),
                        reason: "group_right requires exactly one series on the left side".into(),
                    });
                }
                for right_index in right {
                    pairs.push((left[0], *right_index));
                }
            }
        }
    }
    Ok(pairs)
}

/// The result labels for one matched pair.
///
/// * `group_left` keeps the left (many) identity and copies the include labels
///   from the right side; `group_right` is the mirror image.
/// * a one-to-one `on(...)` keeps only the matching labels.
/// * otherwise the left labels are kept, with `__name__` dropped for arithmetic
///   and `bool` comparisons and kept for a filtering comparison.
pub fn result_labels(
    lhs: &Labels,
    rhs: &Labels,
    matching: &MatchingSpec,
    bool_modifier: bool,
    op: BinaryOp,
) -> Labels {
    let (base, include_from) = match matching.card {
        Card::ManyToOne => (lhs, Some(rhs)),
        Card::OneToMany => (rhs, Some(lhs)),
        Card::OneToOne => (lhs, None),
    };
    let mut entries: Vec<(String, String)> = match (&matching.on, matching.card) {
        (Some(on), Card::OneToOne) => base
            .iter()
            .filter(|(name, _)| on.iter().any(|wanted| wanted == name))
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect(),
        _ => {
            let keep_metric_name = op.is_comparison() && !bool_modifier;
            base.iter()
                .filter(|(name, _)| keep_metric_name || *name != METRIC_NAME_LABEL)
                .map(|(name, value)| (name.to_string(), value.to_string()))
                .collect()
        }
    };
    if let Some(source) = include_from {
        for name in &matching.include {
            if let Some(value) = source.get(name) {
                entries.retain(|(existing, _)| existing != name);
                entries.push((name.clone(), value.to_string()));
            }
        }
    }
    Labels::new(entries).expect("a filtered label set is valid")
}

/// The three set operators over instant vectors (`and`, `or`, `unless`).
pub fn set_operation(
    op: BinaryOp,
    matching: &MatchingSpec,
    lhs: &[InstantPoint],
    rhs: &[InstantPoint],
) -> Vec<InstantPoint> {
    let right_keys: Vec<String> = rhs
        .iter()
        .map(|point| matching_key(&point.labels, matching))
        .collect();
    match op {
        BinaryOp::And => lhs
            .iter()
            .filter(|point| right_keys.contains(&matching_key(&point.labels, matching)))
            .cloned()
            .collect(),
        BinaryOp::Unless => lhs
            .iter()
            .filter(|point| !right_keys.contains(&matching_key(&point.labels, matching)))
            .cloned()
            .collect(),
        BinaryOp::Or => {
            let mut out = lhs.to_vec();
            for point in rhs {
                let key = matching_key(&point.labels, matching);
                if !lhs
                    .iter()
                    .any(|existing| matching_key(&existing.labels, matching) == key)
                {
                    out.push(point.clone());
                }
            }
            out
        }
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn labels(pairs: &[(&str, &str)]) -> Labels {
        Labels::new(
            pairs
                .iter()
                .map(|(name, value)| ((*name).to_string(), (*value).to_string())),
        )
        .unwrap()
    }

    fn point(pairs: &[(&str, &str)], value: f64) -> InstantPoint {
        InstantPoint::new(labels(pairs), value)
    }

    /// T065 (FR-061): one-to-one, `on`/`ignoring`, both `group_*` directions
    /// with include lists, the named cardinality refusals, `bool`+`group_*`
    /// refused and set operators accepting only `on`/`ignoring`.
    #[test]
    fn t065_matching_cardinality_and_refusals() {
        let default = MatchingSpec::default();
        // One-to-one on the full label set; the metric name never participates.
        let lhs = vec![
            point(&[("__name__", "a"), ("host", "h1")], 1.0),
            point(&[("__name__", "a"), ("host", "h2")], 2.0),
        ];
        let rhs = vec![
            point(&[("__name__", "b"), ("host", "h1")], 10.0),
            point(&[("__name__", "b"), ("host", "h3")], 30.0),
        ];
        let pairs = pair_indices(&lhs, &rhs, &default, BinaryOp::Add).unwrap();
        assert_eq!(pairs, vec![(0, 0)]);
        assert_eq!(
            matching_key(&lhs[0].labels, &default),
            matching_key(&rhs[0].labels, &default)
        );

        // `on(host)` matches the same pair even when the other labels differ.
        let on = MatchingSpec {
            on: Some(vec!["host".to_string()]),
            ..Default::default()
        };
        let rhs_extra = vec![point(
            &[("__name__", "b"), ("host", "h1"), ("zone", "z")],
            10.0,
        )];
        assert_eq!(
            pair_indices(&lhs, &rhs_extra, &on, BinaryOp::Add).unwrap(),
            vec![(0, 0)]
        );
        // `ignoring(zone)` sees through the extra label too.
        let ignoring = MatchingSpec {
            ignoring: vec!["zone".into()],
            ..Default::default()
        };
        assert_eq!(
            pair_indices(&lhs, &rhs_extra, &ignoring, BinaryOp::Add).unwrap(),
            vec![(0, 0)]
        );

        // group_left: many left series share one right series; the include label
        // is copied from the "one" side.
        let many_left = vec![
            point(&[("__name__", "up"), ("host", "h1"), ("job", "api")], 1.0),
            point(&[("__name__", "up"), ("host", "h2"), ("job", "api")], 2.0),
        ];
        let one_right = vec![point(
            &[("__name__", "limit"), ("job", "api"), ("team", "sre")],
            4.0,
        )];
        let group_left = MatchingSpec {
            on: Some(vec!["job".into()]),
            card: Card::ManyToOne,
            include: vec!["team".into()],
            ..Default::default()
        };
        let pairs = pair_indices(&many_left, &one_right, &group_left, BinaryOp::Div).unwrap();
        assert_eq!(pairs, vec![(0, 0), (1, 0)]);
        let labels = result_labels(
            &many_left[0].labels,
            &one_right[0].labels,
            &group_left,
            false,
            BinaryOp::Div,
        );
        assert_eq!(labels.get("host"), Some("h1"));
        assert_eq!(labels.get("team"), Some("sre"));
        assert_eq!(labels.metric_name(), None);

        // group_right is the mirror image: the result takes the right identity.
        let group_right = MatchingSpec {
            on: Some(vec!["job".into()]),
            card: Card::OneToMany,
            include: vec!["host".to_string()],
            ..Default::default()
        };
        let pairs = pair_indices(&one_right, &many_left, &group_right, BinaryOp::Div).unwrap();
        assert_eq!(pairs.len(), 2);
        let labels = result_labels(
            &one_right[0].labels,
            &many_left[1].labels,
            &group_right,
            false,
            BinaryOp::Div,
        );
        assert_eq!(labels.get("host"), Some("h2"));

        // A cardinality violation names the operator and the label set.
        let duplicate_right = vec![
            point(&[("__name__", "b"), ("host", "h1")], 10.0),
            point(&[("__name__", "b"), ("host", "h1")], 11.0),
        ];
        let error = pair_indices(&lhs, &duplicate_right, &default, BinaryOp::Add).unwrap_err();
        assert!(matches!(
            error,
            TimeseriesError::VectorMatch { ref op, ref labels, .. }
                if op == "+" && labels.contains("host=\"h1\"")
        ));
        assert!(error.to_string().starts_with("vector_match: op=+"));
        let duplicate_one = vec![
            point(&[("__name__", "b"), ("job", "api"), ("host", "h1")], 10.0),
            point(&[("__name__", "b"), ("job", "api"), ("host", "h2")], 11.0),
        ];
        let error =
            pair_indices(&many_left, &duplicate_one, &group_left, BinaryOp::Div).unwrap_err();
        assert!(matches!(
            error,
            TimeseriesError::VectorMatch { ref op, ref reason, .. }
                if op == "/" && reason.contains("group_left")
        ));
        let error = pair_indices(&many_left, &one_right, &group_right, BinaryOp::Div).unwrap_err();
        assert!(matches!(
            error,
            TimeseriesError::VectorMatch { ref reason, .. } if reason.contains("group_right")
        ));

        // `bool` + `group_*` and set + `group_*` are refused up front.
        assert!(validate(BinaryOp::Gt, true, &group_left).is_err());
        assert!(validate(BinaryOp::And, false, &group_left).is_err());
        assert!(validate(BinaryOp::And, false, &on).is_ok());
        assert!(validate(BinaryOp::Gt, true, &default).is_ok());

        // Set operations: `and`, `or`, `unless` over the matched key.
        let set_lhs = vec![
            point(&[("__name__", "a"), ("host", "h1")], 1.0),
            point(&[("__name__", "a"), ("host", "h2")], 2.0),
        ];
        let set_rhs = vec![
            point(&[("__name__", "b"), ("host", "h2")], 20.0),
            point(&[("__name__", "b"), ("host", "h3")], 30.0),
        ];
        let and = set_operation(BinaryOp::And, &default, &set_lhs, &set_rhs);
        assert_eq!(and.len(), 1);
        assert_eq!(and[0].labels.get("host"), Some("h2"));
        let unless = set_operation(BinaryOp::Unless, &default, &set_lhs, &set_rhs);
        assert_eq!(unless.len(), 1);
        assert_eq!(unless[0].labels.get("host"), Some("h1"));
        let or = set_operation(BinaryOp::Or, &default, &set_lhs, &set_rhs);
        assert_eq!(or.len(), 3);
        // `or` keeps the RHS element (with its labels) only when unmatched.
        assert!(
            or.iter()
                .any(|point| point.labels.metric_name() == Some("b")
                    && point.labels.get("host") == Some("h3"))
        );
    }
}
