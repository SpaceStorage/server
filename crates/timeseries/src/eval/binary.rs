//! Arithmetic, comparison and set operator kernels (`021` T077/T064; FR-061).
//!
//! The kernels operate at *result* level: an instant vector is a list of
//! `(labels, value)` points, a scalar is one number. That keeps binary
//! evaluation inside the shared executor — the PromQL handler never evaluates
//! an expression itself (`021` FR-064) — and lets vector matching
//! ([`crate::eval::vector_match`]) decide which points pair up.
//!
//! Semantics follow the Prometheus reference for the pinned operator set:
//!
//! * arithmetic keeps the left-hand side labels (the metric name is dropped),
//! * a comparison without `bool` is a filter that keeps the left value,
//! * a comparison with `bool` yields `0`/`1` and drops the metric name,
//! * `and`/`or`/`unless` are set operations on the matched label key, never
//!   arithmetic on the values.

use serde::{Deserialize, Serialize};

use crate::error::TimeseriesError;
use crate::eval::vector_match::{self, Evaluated};
use crate::model::series::Labels;
use crate::promql::ast::MatchingSpec;

/// The pinned 19 operators minus the four matchers (which are selector-level).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum BinaryOp {
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    Pow,
    Eq,
    Neq,
    Gt,
    Lt,
    Ge,
    Le,
    And,
    Or,
    Unless,
}

impl BinaryOp {
    pub fn parse(text: &str) -> Option<Self> {
        Some(match text {
            "+" => Self::Add,
            "-" => Self::Sub,
            "*" => Self::Mul,
            "/" => Self::Div,
            "%" => Self::Mod,
            "^" => Self::Pow,
            "==" => Self::Eq,
            "!=" => Self::Neq,
            ">" => Self::Gt,
            "<" => Self::Lt,
            ">=" => Self::Ge,
            "<=" => Self::Le,
            "and" => Self::And,
            "or" => Self::Or,
            "unless" => Self::Unless,
            _ => return None,
        })
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Add => "+",
            Self::Sub => "-",
            Self::Mul => "*",
            Self::Div => "/",
            Self::Mod => "%",
            Self::Pow => "^",
            Self::Eq => "==",
            Self::Neq => "!=",
            Self::Gt => ">",
            Self::Lt => "<",
            Self::Ge => ">=",
            Self::Le => "<=",
            Self::And => "and",
            Self::Or => "or",
            Self::Unless => "unless",
        }
    }

    pub fn is_comparison(self) -> bool {
        matches!(
            self,
            Self::Eq | Self::Neq | Self::Gt | Self::Lt | Self::Ge | Self::Le
        )
    }

    pub fn is_set(self) -> bool {
        matches!(self, Self::And | Self::Or | Self::Unless)
    }

    pub fn is_arithmetic(self) -> bool {
        !self.is_comparison() && !self.is_set()
    }

    /// The scalar kernel. Division/modulo by zero yields the IEEE result
    /// (`±Inf`/`NaN`), exactly as Prometheus' float arithmetic does.
    pub fn apply(self, lhs: f64, rhs: f64) -> Option<f64> {
        Some(match self {
            Self::Add => lhs + rhs,
            Self::Sub => lhs - rhs,
            Self::Mul => lhs * rhs,
            Self::Div => lhs / rhs,
            Self::Mod => lhs % rhs,
            Self::Pow => lhs.powf(rhs),
            _ => return None,
        })
    }

    /// Whether a comparison holds (`NaN` never compares equal).
    pub fn holds(self, lhs: f64, rhs: f64) -> Option<bool> {
        Some(match self {
            Self::Eq => lhs == rhs,
            Self::Neq => lhs != rhs,
            Self::Gt => lhs > rhs,
            Self::Lt => lhs < rhs,
            Self::Ge => lhs >= rhs,
            Self::Le => lhs <= rhs,
            _ => return None,
        })
    }

    /// The comparison as `0.0`/`1.0` (the `bool` modifier).
    pub fn as_zero_one(self, lhs: f64, rhs: f64) -> Option<f64> {
        self.holds(lhs, rhs)
            .map(|holds| if holds { 1.0 } else { 0.0 })
    }
}

/// Evaluate one binary operation over two evaluated operands.
pub fn evaluate(
    op: BinaryOp,
    bool_modifier: bool,
    matching: &MatchingSpec,
    lhs: &Evaluated,
    rhs: &Evaluated,
) -> Result<Evaluated, TimeseriesError> {
    vector_match::validate(op, bool_modifier, matching)?;

    if op.is_set() {
        let (Evaluated::Vector(lhs), Evaluated::Vector(rhs)) = (lhs, rhs) else {
            return Err(refuse_label_shape(op, lhs, rhs));
        };
        let points = vector_match::set_operation(op, matching, lhs, rhs);
        return Ok(Evaluated::Vector(points));
    }

    match (lhs, rhs) {
        (Evaluated::Scalar(lhs), Evaluated::Scalar(rhs)) => {
            Ok(scalar_scalar(op, bool_modifier, *lhs, *rhs))
        }
        (Evaluated::Vector(points), Evaluated::Scalar(scalar)) => Ok(Evaluated::Vector(
            vector_scalar(op, bool_modifier, points, *scalar, false),
        )),
        (Evaluated::Scalar(scalar), Evaluated::Vector(points)) => Ok(Evaluated::Vector(
            vector_scalar(op, bool_modifier, points, *scalar, true),
        )),
        (Evaluated::Vector(lhs), Evaluated::Vector(rhs)) => {
            let pairs = vector_match::pair_indices(lhs, rhs, matching, op)?;
            let mut out = Vec::with_capacity(pairs.len());
            for (left, right) in pairs {
                let lhs_point = &lhs[left];
                let rhs_point = &rhs[right];
                let labels = vector_match::result_labels(
                    &lhs_point.labels,
                    &rhs_point.labels,
                    matching,
                    bool_modifier,
                    op,
                );
                if let Some(value) =
                    combine(op, bool_modifier, lhs_point.value, rhs_point.value, false)
                {
                    out.push(vector_match::InstantPoint::new(labels, value));
                }
            }
            Ok(Evaluated::Vector(out))
        }
    }
}

fn scalar_scalar(op: BinaryOp, bool_modifier: bool, lhs: f64, rhs: f64) -> Evaluated {
    if op.is_comparison() {
        if bool_modifier {
            return Evaluated::Scalar(op.as_zero_one(lhs, rhs).expect("comparison operator"));
        }
        return match op.holds(lhs, rhs).expect("comparison operator") {
            true => Evaluated::Scalar(lhs),
            // A filtered scalar comparison has no vector elements.
            false => Evaluated::Vector(Vec::new()),
        };
    }
    Evaluated::Scalar(op.apply(lhs, rhs).expect("arithmetic operator"))
}

/// `vector <op> scalar` (`flipped = false`) or `scalar <op> vector`
/// (`flipped = true`).
fn vector_scalar(
    op: BinaryOp,
    bool_modifier: bool,
    points: &[vector_match::InstantPoint],
    scalar: f64,
    flipped: bool,
) -> Vec<vector_match::InstantPoint> {
    let mut out = Vec::with_capacity(points.len());
    for point in points {
        let (lhs, rhs) = if flipped {
            (scalar, point.value)
        } else {
            (point.value, scalar)
        };
        if op.is_comparison() {
            if bool_modifier {
                let value = op.as_zero_one(lhs, rhs).expect("comparison operator");
                out.push(vector_match::InstantPoint::new(
                    drop_metric_name(&point.labels),
                    value,
                ));
            } else if op.holds(lhs, rhs).expect("comparison operator") {
                // The vector side's value and labels are kept.
                out.push(point.clone());
            }
            continue;
        }
        if let Some(value) = op.apply(lhs, rhs) {
            out.push(vector_match::InstantPoint::new(
                drop_metric_name(&point.labels),
                value,
            ));
        }
    }
    out
}

/// Combine two values for a one-to-one or `group_*` match.
fn combine(op: BinaryOp, bool_modifier: bool, lhs: f64, rhs: f64, _flipped: bool) -> Option<f64> {
    if op.is_comparison() {
        return if bool_modifier {
            op.as_zero_one(lhs, rhs)
        } else {
            // A false filter yields no element at all: `Option<bool>::and`
            // would keep the left value even when the comparison is false.
            op.holds(lhs, rhs).filter(|holds| *holds).map(|_| lhs)
        };
    }
    op.apply(lhs, rhs)
}

/// Arithmetic and `bool` comparisons drop the metric name, as Prometheus does.
pub(crate) fn drop_metric_name(labels: &Labels) -> Labels {
    if labels.metric_name().is_none() {
        return labels.clone();
    }
    Labels::new(
        labels
            .iter()
            .filter(|(name, _)| *name != crate::model::series::METRIC_NAME_LABEL)
            .map(|(name, value)| (name.to_string(), value.to_string())),
    )
    .expect("dropping a label keeps a valid set")
}

fn refuse_label_shape(op: BinaryOp, lhs: &Evaluated, rhs: &Evaluated) -> TimeseriesError {
    let side = match (lhs, rhs) {
        (Evaluated::Scalar(_), _) => "left",
        (_, Evaluated::Scalar(_)) => "right",
        _ => "both",
    };
    TimeseriesError::VectorMatch {
        op: op.as_str().to_string(),
        labels: format!("{side}: scalar"),
        reason: "a set operator requires instant vectors on both sides".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::promql::ast::Card;

    fn labels(pairs: &[(&str, &str)]) -> Labels {
        Labels::new(
            pairs
                .iter()
                .map(|(name, value)| ((*name).to_string(), (*value).to_string())),
        )
        .unwrap()
    }

    fn point(pairs: &[(&str, &str)], value: f64) -> vector_match::InstantPoint {
        vector_match::InstantPoint::new(labels(pairs), value)
    }

    /// T064 (FR-061): arithmetic (including `^` right-associativity, `/0` and
    /// NaN), comparisons with and without `bool`, the set operators, both
    /// scalar/vector directions and LHS label/`__name__` propagation — each
    /// against the reference operator arithmetic in `support/ts_live.rs`.
    #[test]
    fn t064_operator_kernels_match_the_reference_semantics() {
        let matching = MatchingSpec::default();

        // Arithmetic scalars: the reference `apply_arithmetic`.
        for (op, lhs, rhs, expected) in [
            (BinaryOp::Add, 2.0, 3.0, 5.0),
            (BinaryOp::Sub, 2.0, 3.0, -1.0),
            (BinaryOp::Mul, 2.0, 3.0, 6.0),
            (BinaryOp::Div, 3.0, 2.0, 1.5),
            (BinaryOp::Mod, 7.0, 3.0, 1.0),
            (BinaryOp::Pow, 2.0, 10.0, 1024.0),
        ] {
            let out = evaluate(
                op,
                false,
                &matching,
                &Evaluated::Scalar(lhs),
                &Evaluated::Scalar(rhs),
            )
            .unwrap();
            assert_eq!(out, Evaluated::Scalar(expected), "{op:?}");
        }
        // `2 ^ 3 ^ 2` is `2 ^ (3 ^ 2)` = 512 (the parser owns associativity; the
        // kernel just applies the operator to the nested result).
        let inner = evaluate(
            BinaryOp::Pow,
            false,
            &matching,
            &Evaluated::Scalar(3.0),
            &Evaluated::Scalar(2.0),
        )
        .unwrap();
        let outer = evaluate(
            BinaryOp::Pow,
            false,
            &matching,
            &Evaluated::Scalar(2.0),
            &inner,
        )
        .unwrap();
        assert_eq!(outer, Evaluated::Scalar(512.0));

        // Division by zero is IEEE, not an error.
        let out = evaluate(
            BinaryOp::Div,
            false,
            &matching,
            &Evaluated::Scalar(1.0),
            &Evaluated::Scalar(0.0),
        )
        .unwrap();
        assert_eq!(out, Evaluated::Scalar(f64::INFINITY));
        let out = evaluate(
            BinaryOp::Div,
            false,
            &matching,
            &Evaluated::Scalar(0.0),
            &Evaluated::Scalar(0.0),
        )
        .unwrap();
        assert!(matches!(out, Evaluated::Scalar(value) if value.is_nan()));
        // NaN propagates through arithmetic.
        let out = evaluate(
            BinaryOp::Add,
            false,
            &matching,
            &Evaluated::Scalar(f64::NAN),
            &Evaluated::Scalar(1.0),
        )
        .unwrap();
        assert!(matches!(out, Evaluated::Scalar(value) if value.is_nan()));

        // Comparison scalars: filter vs `bool`.
        let out = evaluate(
            BinaryOp::Gt,
            false,
            &matching,
            &Evaluated::Scalar(2.0),
            &Evaluated::Scalar(1.0),
        )
        .unwrap();
        assert_eq!(out, Evaluated::Scalar(2.0));
        let out = evaluate(
            BinaryOp::Gt,
            false,
            &matching,
            &Evaluated::Scalar(1.0),
            &Evaluated::Scalar(2.0),
        )
        .unwrap();
        assert_eq!(out, Evaluated::Vector(Vec::new()));
        let out = evaluate(
            BinaryOp::Gt,
            true,
            &matching,
            &Evaluated::Scalar(1.0),
            &Evaluated::Scalar(2.0),
        )
        .unwrap();
        assert_eq!(out, Evaluated::Scalar(0.0));
        let out = evaluate(
            BinaryOp::Le,
            true,
            &matching,
            &Evaluated::Scalar(1.0),
            &Evaluated::Scalar(2.0),
        )
        .unwrap();
        assert_eq!(out, Evaluated::Scalar(1.0));

        // vector <op> scalar keeps the vector labels, dropping `__name__` for
        // arithmetic and `bool` comparisons, and keeps it for a filter.
        let vector = Evaluated::Vector(vec![point(&[("__name__", "m"), ("host", "h1")], 4.0)]);
        let out = evaluate(
            BinaryOp::Mul,
            false,
            &matching,
            &vector,
            &Evaluated::Scalar(2.0),
        )
        .unwrap();
        let Evaluated::Vector(points) = out else {
            panic!("vector")
        };
        assert_eq!(points[0].value, 8.0);
        assert_eq!(points[0].labels.metric_name(), None);
        assert_eq!(points[0].labels.get("host"), Some("h1"));
        let out = evaluate(
            BinaryOp::Gt,
            false,
            &matching,
            &vector,
            &Evaluated::Scalar(2.0),
        )
        .unwrap();
        let Evaluated::Vector(points) = out else {
            panic!("vector")
        };
        assert_eq!(points[0].value, 4.0);
        assert_eq!(points[0].labels.metric_name(), Some("m"));
        let out = evaluate(
            BinaryOp::Gt,
            false,
            &matching,
            &vector,
            &Evaluated::Scalar(9.0),
        )
        .unwrap();
        assert_eq!(out, Evaluated::Vector(Vec::new()));
        let out = evaluate(
            BinaryOp::Gt,
            true,
            &matching,
            &vector,
            &Evaluated::Scalar(9.0),
        )
        .unwrap();
        let Evaluated::Vector(points) = out else {
            panic!("vector")
        };
        assert_eq!(points[0].value, 0.0);

        // scalar <op> vector: the vector's identity is kept and the scalar is on
        // the left of the arithmetic.
        let out = evaluate(
            BinaryOp::Sub,
            false,
            &matching,
            &Evaluated::Scalar(10.0),
            &vector,
        )
        .unwrap();
        let Evaluated::Vector(points) = out else {
            panic!("vector")
        };
        assert_eq!(points[0].value, 6.0);
        assert_eq!(points[0].labels.get("host"), Some("h1"));

        // vector <op> vector: one-to-one on the full label set (metric name
        // excluded) — the LHS labels are the result identity.
        let lhs = Evaluated::Vector(vec![
            point(&[("__name__", "a"), ("host", "h1")], 6.0),
            point(&[("__name__", "a"), ("host", "h2")], 2.0),
        ]);
        let rhs = Evaluated::Vector(vec![
            point(&[("__name__", "b"), ("host", "h1")], 3.0),
            point(&[("__name__", "b"), ("host", "h3")], 9.0),
        ]);
        let out = evaluate(BinaryOp::Div, false, &matching, &lhs, &rhs).unwrap();
        let Evaluated::Vector(points) = out else {
            panic!("vector")
        };
        assert_eq!(points.len(), 1);
        assert_eq!(points[0].value, 2.0);
        assert_eq!(points[0].labels.get("host"), Some("h1"));
        assert_eq!(points[0].labels.metric_name(), None);

        // A vector-to-vector comparison without `bool` is a filter: the pair
        // `h1` (6) does not equal `h1` on the right (3), so `==` yields nothing
        // while `!=` keeps the left value. This pins T215/FR-061.
        let out = evaluate(BinaryOp::Eq, false, &matching, &lhs, &rhs).unwrap();
        assert_eq!(out, Evaluated::Vector(Vec::new()));
        let out = evaluate(BinaryOp::Neq, false, &matching, &lhs, &rhs).unwrap();
        let Evaluated::Vector(points) = out else {
            panic!("vector")
        };
        assert_eq!(points.len(), 1);
        assert_eq!(points[0].value, 6.0);
        assert_eq!(points[0].labels.get("host"), Some("h1"));
        let out = evaluate(BinaryOp::Gt, true, &matching, &lhs, &rhs).unwrap();
        let Evaluated::Vector(points) = out else {
            panic!("vector")
        };
        assert_eq!(points.len(), 1);
        assert_eq!(points[0].value, 1.0);

        // Set operators: and / or / unless over the matched key.
        let out = evaluate(BinaryOp::And, false, &matching, &lhs, &rhs).unwrap();
        let Evaluated::Vector(points) = out else {
            panic!("vector")
        };
        assert_eq!(points.len(), 1);
        assert_eq!(points[0].labels.metric_name(), Some("a"));
        let out = evaluate(BinaryOp::Or, false, &matching, &lhs, &rhs).unwrap();
        let Evaluated::Vector(points) = out else {
            panic!("vector")
        };
        assert_eq!(points.len(), 3);
        let out = evaluate(BinaryOp::Unless, false, &matching, &lhs, &rhs).unwrap();
        let Evaluated::Vector(points) = out else {
            panic!("vector")
        };
        assert_eq!(points.len(), 1);
        assert_eq!(points[0].labels.get("host"), Some("h2"));

        // A set operator with a scalar is refused, not approximated.
        let error = evaluate(
            BinaryOp::And,
            false,
            &matching,
            &lhs,
            &Evaluated::Scalar(1.0),
        )
        .unwrap_err();
        assert!(matches!(
            error,
            TimeseriesError::VectorMatch { ref op, .. } if op == "and"
        ));

        // `bool` + `group_left` is refused before any pairing.
        let grouped = MatchingSpec {
            card: Card::ManyToOne,
            ..Default::default()
        };
        let error = evaluate(BinaryOp::Gt, true, &grouped, &lhs, &rhs).unwrap_err();
        assert!(matches!(
            error,
            TimeseriesError::VectorMatch { ref op, .. } if op == ">"
        ));
    }
}
