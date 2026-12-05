//! Typed predicate evaluation over a decoded data set (T085/T090).

use std::cmp::Ordering;

use spacestorage_query::relational::{BinaryOp, Expr, LiteralValue, UnaryOp};

use crate::error::ColumnarError;

use super::DataSet;

/// Compare two values of the same domain family without coercing.
///
/// Cross-family comparisons are a lossy `53`; `Float64` uses a total order so
/// `NaN` is deterministic and never silently equal.
pub fn compare_values(left: &LiteralValue, right: &LiteralValue) -> Result<Ordering, ColumnarError> {
    match (left, right) {
        (LiteralValue::UInt(a), LiteralValue::UInt(b)) => Ok(a.cmp(b)),
        (LiteralValue::Int(a), LiteralValue::Int(b)) => Ok(a.cmp(b)),
        (LiteralValue::Float(a), LiteralValue::Float(b)) => Ok(a.total_cmp(b)),
        (LiteralValue::String(a), LiteralValue::String(b)) => Ok(a.cmp(b)),
        (LiteralValue::FixedString(a), LiteralValue::FixedString(b)) => Ok(a.cmp(b)),
        (LiteralValue::Date(a), LiteralValue::Date(b)) => Ok(a.cmp(b)),
        (LiteralValue::DateTime(a), LiteralValue::DateTime(b)) => Ok(a.cmp(b)),
        (left, right) => Err(ColumnarError::type_mismatch(
            "predicate_comparison",
            format!("cannot compare {left:?} with {right:?} without coercion"),
        )),
    }
}

/// Keep the rows for which `predicate` is true.
pub fn apply(data: &mut DataSet, predicate: &Expr) -> Result<(), ColumnarError> {
    let mut keep = Vec::with_capacity(data.rows);
    for row in 0..data.rows {
        let value = evaluate(data, row, predicate)?;
        if truthy(&value)? {
            keep.push(row);
        }
    }
    data.select_rows(&keep);
    Ok(())
}

fn truthy(value: &LiteralValue) -> Result<bool, ColumnarError> {
    match value {
        LiteralValue::UInt(0) => Ok(false),
        LiteralValue::UInt(_) => Ok(true),
        other => Err(ColumnarError::type_mismatch(
            "predicate_boolean",
            format!("{other:?} is not a boolean"),
        )),
    }
}

pub(super) fn evaluate(data: &DataSet, row: usize, expr: &Expr) -> Result<LiteralValue, ColumnarError> {
    match expr {
        Expr::Literal(value) => Ok(value.clone()),
        Expr::Column(column) => data
            .columns
            .get(&column.ordinal)
            .and_then(|values| values.get(row))
            .cloned()
            .ok_or_else(|| {
                ColumnarError::bad_argument(
                    "predicate_column",
                    format!("ordinal {} was not read", column.ordinal),
                )
            }),
        Expr::Unary { op, expr } => match op {
            UnaryOp::Not => Ok(bool_value(!truthy(&evaluate(data, row, expr)?)?)),
            UnaryOp::Neg => match evaluate(data, row, expr)? {
                LiteralValue::Int(value) => value
                    .checked_neg()
                    .map(LiteralValue::Int)
                    .ok_or_else(|| ColumnarError::bad_argument("predicate_neg", "overflow")),
                LiteralValue::Float(value) => Ok(LiteralValue::Float(-value)),
                other => Err(ColumnarError::type_mismatch("predicate_neg", format!("{other:?}"))),
            },
        },
        Expr::Binary { op, left, right } => match op {
            BinaryOp::And => Ok(bool_value(
                truthy(&evaluate(data, row, left)?)? && truthy(&evaluate(data, row, right)?)?,
            )),
            BinaryOp::Or => Ok(bool_value(
                truthy(&evaluate(data, row, left)?)? || truthy(&evaluate(data, row, right)?)?,
            )),
            _ => {
                let left = evaluate(data, row, left)?;
                let right = evaluate(data, row, right)?;
                let ordering = compare_values(&left, &right)?;
                let result = match op {
                    BinaryOp::Eq => ordering == Ordering::Equal,
                    BinaryOp::NotEq => ordering != Ordering::Equal,
                    BinaryOp::Lt => ordering == Ordering::Less,
                    BinaryOp::LtEq => ordering != Ordering::Greater,
                    BinaryOp::Gt => ordering == Ordering::Greater,
                    BinaryOp::GtEq => ordering != Ordering::Less,
                    _ => {
                        return Err(ColumnarError::type_mismatch(
                            "predicate_arithmetic",
                            "arithmetic is not a W1 predicate",
                        ))
                    }
                };
                Ok(bool_value(result))
            }
        },
        Expr::Between {
            expr,
            low,
            high,
            negated,
        } => {
            let value = evaluate(data, row, expr)?;
            let low = evaluate(data, row, low)?;
            let high = evaluate(data, row, high)?;
            let inside = compare_values(&value, &low)? != Ordering::Less
                && compare_values(&value, &high)? != Ordering::Greater;
            Ok(bool_value(inside != *negated))
        }
        Expr::InList {
            expr,
            list,
            negated,
        } => {
            let value = evaluate(data, row, expr)?;
            let mut found = false;
            for candidate in list {
                let candidate = evaluate(data, row, candidate)?;
                if compare_values(&value, &candidate)? == Ordering::Equal {
                    found = true;
                    break;
                }
            }
            Ok(bool_value(found != *negated))
        }
    }
}

fn bool_value(value: bool) -> LiteralValue {
    LiteralValue::UInt(u64::from(value))
}

#[cfg(test)]
mod tests {
    use super::*;
    use spacestorage_types::ValueDomain;

    fn make_data(ids: &[u64]) -> DataSet {
        let mut data = DataSet::default();
        data.rows = ids.len();
        data.columns.insert(
            0,
            ids.iter().copied().map(LiteralValue::UInt).collect(),
        );
        data.domains.insert(0, ValueDomain::Uint64);
        data
    }

    fn column(name: &str, ordinal: u16) -> Expr {
        Expr::Column(spacestorage_query::relational::ColumnRef {
            relation: None,
            name: name.into(),
            ordinal,
        })
    }

    /// T085: comparisons, AND/OR, BETWEEN and IN evaluate with no coercion.
    #[test]
    fn filter_evaluates_typed_predicates_without_coercing() {
        let mut data = make_data(&[1, 2, 3, 4]);
        let predicate = Expr::Binary {
            op: BinaryOp::And,
            left: Box::new(Expr::Binary {
                op: BinaryOp::Gt,
                left: Box::new(column("id", 0)),
                right: Box::new(Expr::Literal(LiteralValue::UInt(1))),
            }),
            right: Box::new(Expr::InList {
                expr: Box::new(column("id", 0)),
                list: vec![Expr::Literal(LiteralValue::UInt(2)), Expr::Literal(LiteralValue::UInt(3))],
                negated: false,
            }),
        };
        apply(&mut data, &predicate).unwrap();
        assert_eq!(
            data.columns[&0],
            vec![LiteralValue::UInt(2), LiteralValue::UInt(3)]
        );

        let mut between = make_data(&[1, 2, 3, 4]);
        let predicate = Expr::Between {
            expr: Box::new(column("id", 0)),
            low: Box::new(Expr::Literal(LiteralValue::UInt(2))),
            high: Box::new(Expr::Literal(LiteralValue::UInt(3))),
            negated: false,
        };
        apply(&mut between, &predicate).unwrap();
        assert_eq!(between.rows, 2);
    }

    /// T085: a cross-family comparison is refused `53`, never coerced.
    #[test]
    fn filter_refuses_a_lossy_comparison_53() {
        let mut data = make_data(&[1]);
        let predicate = Expr::Binary {
            op: BinaryOp::Eq,
            left: Box::new(column("id", 0)),
            right: Box::new(Expr::Literal(LiteralValue::Float(1.0))),
        };
        let error = apply(&mut data, &predicate).unwrap_err();
        assert_eq!(error.code(), 53);
    }
}
