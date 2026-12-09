//! Typed predicate evaluation over a decoded data set (T085/T090).

use std::cmp::Ordering;

use spacestorage_query::relational::{BinaryOp, Expr, LiteralValue, UnaryOp};

use crate::error::ColumnarError;

use super::DataSet;

/// Compare two typed values with the shared ClickHouse implicit conversion
/// rules (`025` FR-CH-056). Numeric families mix by value; temporal families
/// compare by instant; a pair with no documented rule is a `53` rather than a
/// silent text comparison.
pub fn compare_values(left: &LiteralValue, right: &LiteralValue) -> Result<Ordering, ColumnarError> {
    spacestorage_query::coerce::compare_values(left, right).map_err(|error| {
        ColumnarError::refused(
            u16::try_from(error.code).unwrap_or(53),
            error.name,
            error.message,
        )
    })
}

/// Apply an explicit `CAST` / `accurateCast` / `accurateCastOrNull` with the
/// shared conversion rules (`025` FR-CH-057). A value that does not fit is the
/// wire's `69`/`36`/`53`, never a silent wrap; `accurateCastOrNull` yields
/// `NULL` instead.
pub(crate) fn apply_cast(
    value: LiteralValue,
    domain: &spacestorage_types::ValueDomain,
    mode: spacestorage_query::relational::CastMode,
) -> Result<LiteralValue, ColumnarError> {
    if matches!(value, LiteralValue::Null) {
        return Ok(LiteralValue::Null);
    }
    match spacestorage_query::coerce::cast_value(&value, domain) {
        Ok(cast) => Ok(cast),
        Err(_) if mode == spacestorage_query::relational::CastMode::AccurateOrNull => {
            Ok(LiteralValue::Null)
        }
        Err(error) => Err(ColumnarError::refused(
            u16::try_from(error.code).unwrap_or(36),
            error.name,
            error.message,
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

/// Drop the rows for which `predicate` is true (`ALTER … DELETE`), keeping
/// every other row exactly as it was.
pub fn remove(data: &mut DataSet, predicate: &Expr) -> Result<(), ColumnarError> {
    let mut keep = Vec::with_capacity(data.rows);
    for row in 0..data.rows {
        let value = evaluate(data, row, predicate)?;
        if !truthy(&value)? {
            keep.push(row);
        }
    }
    data.select_rows(&keep);
    Ok(())
}

pub(crate) fn truthy(value: &LiteralValue) -> Result<bool, ColumnarError> {
    match value {
        // SQL three-valued logic: only TRUE keeps a row; NULL is not TRUE.
        LiteralValue::Null => Ok(false),
        LiteralValue::Bool(value) => Ok(*value),
        LiteralValue::UInt(0) => Ok(false),
        LiteralValue::UInt(_) => Ok(true),
        other => Err(ColumnarError::type_mismatch(
            "predicate_boolean",
            format!("{other:?} is not a boolean"),
        )),
    }
}

/// Three-valued truth of a predicate value: `None` is SQL UNKNOWN (`NULL`).
fn truth_value(value: &LiteralValue) -> Result<Option<bool>, ColumnarError> {
    match value {
        LiteralValue::Null => Ok(None),
        LiteralValue::Bool(value) => Ok(Some(*value)),
        LiteralValue::UInt(0) => Ok(Some(false)),
        LiteralValue::UInt(_) => Ok(Some(true)),
        other => Err(ColumnarError::type_mismatch(
            "predicate_boolean",
            format!("{other:?} is not a boolean"),
        )),
    }
}

fn from_truth(value: Option<bool>) -> LiteralValue {
    match value {
        Some(value) => bool_value(value),
        None => LiteralValue::Null,
    }
}

pub(crate) fn evaluate(data: &DataSet, row: usize, expr: &Expr) -> Result<LiteralValue, ColumnarError> {
    match expr {
        Expr::Literal(value) => Ok(value.clone()),
        Expr::ScalarSubquery(_) | Expr::Exists { .. } => Err(ColumnarError::bad_argument(
            "predicate_subquery",
            "an uncorrelated subquery must be substituted before execution",
        )),
        Expr::WindowRef(index) => data
            .windows
            .get(index)
            .and_then(|values| values.get(row))
            .cloned()
            .ok_or_else(|| {
                ColumnarError::bad_argument(
                    "predicate_window",
                    format!("window result {index} was not computed"),
                )
            }),
        Expr::GroupKey(_) | Expr::AggregateRef(_) => {
            Err(ColumnarError::bad_argument(
                "predicate_group_ref",
                "a group or aggregate reference is not a row predicate",
            ))
        }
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
            UnaryOp::Not => {
                let value = truth_value(&evaluate(data, row, expr)?)?;
                Ok(from_truth(value.map(|value| !value)))
            }
            UnaryOp::Neg => match evaluate(data, row, expr)? {
                LiteralValue::Null => Ok(LiteralValue::Null),
                LiteralValue::Int(value) => value
                    .checked_neg()
                    .map(LiteralValue::Int)
                    .ok_or_else(|| ColumnarError::bad_argument("predicate_neg", "overflow")),
                LiteralValue::Float(value) => Ok(LiteralValue::Float(-value)),
                other => Err(ColumnarError::type_mismatch("predicate_neg", format!("{other:?}"))),
            },
        },
        Expr::Cast {
            expr,
            domain,
            mode,
        } => {
            let value = evaluate(data, row, expr)?;
            apply_cast(value, domain, *mode)
        }
        Expr::Call {
            function, args, ..
        } => {
            if spacestorage_query::functions::DictionaryFunction::lookup(function).is_some() {
                let mut values = Vec::with_capacity(args.len());
                for arg in args {
                    values.push(evaluate(data, row, arg)?);
                }
                return crate::dictionary::evaluate(
                    function,
                    &values,
                    data.env.dictionaries.as_deref(),
                );
            }
            let implementation = spacestorage_query::functions::lookup(function)
                .map(|def| def.implementation)
                .ok_or_else(|| {
                    ColumnarError::refused(
                        46,
                        "UNKNOWN_FUNCTION",
                        format!("unknown function {function}"),
                    )
                })?;
            let mut values = Vec::with_capacity(args.len());
            for arg in args {
                values.push(evaluate(data, row, arg)?);
            }
            super::functions::evaluate(implementation, &values, &data.env)
        }
        Expr::Binary { op, left, right } => match op {
            BinaryOp::And => {
                let left = truth_value(&evaluate(data, row, left)?)?;
                if left == Some(false) {
                    return Ok(bool_value(false));
                }
                let right = truth_value(&evaluate(data, row, right)?)?;
                Ok(from_truth(match (left, right) {
                    (_, Some(false)) => Some(false),
                    (Some(true), Some(true)) => Some(true),
                    _ => None,
                }))
            }
            BinaryOp::Or => {
                let left = truth_value(&evaluate(data, row, left)?)?;
                if left == Some(true) {
                    return Ok(bool_value(true));
                }
                let right = truth_value(&evaluate(data, row, right)?)?;
                Ok(from_truth(match (left, right) {
                    (_, Some(true)) => Some(true),
                    (Some(false), Some(false)) => Some(false),
                    _ => None,
                }))
            }
            _ => {
                let left = evaluate(data, row, left)?;
                let right = evaluate(data, row, right)?;
                if matches!(left, LiteralValue::Null) || matches!(right, LiteralValue::Null) {
                    return Ok(LiteralValue::Null);
                }
                match op {
                    BinaryOp::Eq
                    | BinaryOp::NotEq
                    | BinaryOp::Lt
                    | BinaryOp::LtEq
                    | BinaryOp::Gt
                    | BinaryOp::GtEq => {
                        let ordering = compare_values(&left, &right)?;
                        let result = match op {
                            BinaryOp::Eq => ordering == Ordering::Equal,
                            BinaryOp::NotEq => ordering != Ordering::Equal,
                            BinaryOp::Lt => ordering == Ordering::Less,
                            BinaryOp::LtEq => ordering != Ordering::Greater,
                            BinaryOp::Gt => ordering == Ordering::Greater,
                            BinaryOp::GtEq => ordering != Ordering::Less,
                            _ => unreachable!(),
                        };
                        Ok(bool_value(result))
                    }
                    BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Div | BinaryOp::Mod => {
                        arithmetic(*op, left, right)
                    }
                    BinaryOp::And | BinaryOp::Or => unreachable!("handled above"),
                }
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
            if matches!(value, LiteralValue::Null)
                || matches!(low, LiteralValue::Null)
                || matches!(high, LiteralValue::Null)
            {
                return Ok(LiteralValue::Null);
            }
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
            if matches!(value, LiteralValue::Null) {
                return Ok(LiteralValue::Null);
            }
            let mut found = false;
            let mut saw_null = false;
            for candidate in list {
                let candidate = evaluate(data, row, candidate)?;
                if matches!(candidate, LiteralValue::Null) {
                    saw_null = true;
                } else if compare_values(&value, &candidate)? == Ordering::Equal {
                    found = true;
                    break;
                }
            }
            if found {
                // `NULL NOT IN (1)` is NULL, but a real hit is TRUE even when
                // the same list also contains NULL.
                Ok(bool_value(!*negated))
            } else if saw_null {
                Ok(LiteralValue::Null)
            } else {
                Ok(bool_value(*negated))
            }
        }
    }
}

fn bool_value(value: bool) -> LiteralValue {
    LiteralValue::Bool(value)
}

/// Type-correct arithmetic for projection/filter expressions (`T152`/`T153`).
/// Signed/unsigned mixing widens to `Int64`; a float operand makes the result
/// `Float64`; `UInt64`/`Int64` overflow is a named `36`, never a silent wrap.
pub(super) fn arithmetic(
    op: BinaryOp,
    left: LiteralValue,
    right: LiteralValue,
) -> Result<LiteralValue, ColumnarError> {
    use LiteralValue::{Float, Int, UInt};
    let float = |value: &LiteralValue| -> Option<f64> {
        match value {
            UInt(value) => Some(*value as f64),
            Int(value) => Some(*value as f64),
            Float(value) => Some(*value),
            LiteralValue::Decimal(value) => value.to_text().parse::<f64>().ok(),
            _ => None,
        }
    };
    if matches!(left, Float(_)) || matches!(right, Float(_)) {
        let (Some(left), Some(right)) = (float(&left), float(&right)) else {
            return Err(ColumnarError::type_mismatch(
                "arithmetic",
                format!("cannot apply {op:?} to {left:?} and {right:?}"),
            ));
        };
        return match op {
            BinaryOp::Add => Ok(Float(left + right)),
            BinaryOp::Sub => Ok(Float(left - right)),
            BinaryOp::Mul => Ok(Float(left * right)),
            BinaryOp::Div => {
                if right == 0.0 {
                    return Err(ColumnarError::bad_argument(
                        "arithmetic_div",
                        "division by zero",
                    ));
                }
                Ok(Float(left / right))
            }
            _ => Err(ColumnarError::type_mismatch(
                "arithmetic",
                format!("{op:?} is not defined for Float64"),
            )),
        };
    }
    if matches!(left, LiteralValue::Decimal(_)) || matches!(right, LiteralValue::Decimal(_)) {
        return decimal_arithmetic(op, &left, &right);
    }
    match (left, right) {
        (UInt(left), UInt(right)) => match op {
            BinaryOp::Add => left
                .checked_add(right)
                .map(UInt)
                .ok_or_else(|| ColumnarError::bad_argument("arithmetic", "UInt64 overflow")),
            BinaryOp::Sub => left
                .checked_sub(right)
                .map(UInt)
                .ok_or_else(|| ColumnarError::bad_argument("arithmetic", "UInt64 underflow")),
            BinaryOp::Mul => left
                .checked_mul(right)
                .map(UInt)
                .ok_or_else(|| ColumnarError::bad_argument("arithmetic", "UInt64 overflow")),
            BinaryOp::Div => {
                if right == 0 {
                    return Err(ColumnarError::bad_argument("arithmetic_div", "division by zero"));
                }
                Ok(Float(left as f64 / right as f64))
            }
            BinaryOp::Mod => {
                if right == 0 {
                    return Err(ColumnarError::bad_argument("arithmetic_mod", "division by zero"));
                }
                Ok(UInt(left % right))
            }
            _ => Err(ColumnarError::type_mismatch("arithmetic", format!("{op:?}"))),
        },
        (Int(left), Int(right)) => match op {
            BinaryOp::Add => left
                .checked_add(right)
                .map(Int)
                .ok_or_else(|| ColumnarError::bad_argument("arithmetic", "Int64 overflow")),
            BinaryOp::Sub => left
                .checked_sub(right)
                .map(Int)
                .ok_or_else(|| ColumnarError::bad_argument("arithmetic", "Int64 overflow")),
            BinaryOp::Mul => left
                .checked_mul(right)
                .map(Int)
                .ok_or_else(|| ColumnarError::bad_argument("arithmetic", "Int64 overflow")),
            BinaryOp::Div => {
                if right == 0 {
                    return Err(ColumnarError::bad_argument("arithmetic_div", "division by zero"));
                }
                Ok(Float(left as f64 / right as f64))
            }
            BinaryOp::Mod => {
                if right == 0 {
                    return Err(ColumnarError::bad_argument("arithmetic_mod", "division by zero"));
                }
                left.checked_rem(right)
                    .map(Int)
                    .ok_or_else(|| ColumnarError::bad_argument("arithmetic", "Int64 overflow"))
            }
            _ => Err(ColumnarError::type_mismatch("arithmetic", format!("{op:?}"))),
        },
        (UInt(left), Int(right)) => signed_arithmetic(op, i128::from(left), i128::from(right)),
        (Int(left), UInt(right)) => signed_arithmetic(op, i128::from(left), i128::from(right)),
        (left, right) => Err(ColumnarError::type_mismatch(
            "arithmetic",
            format!("cannot apply {op:?} to {left:?} and {right:?}"),
        )),
    }
}

fn decimal_arithmetic(
    op: BinaryOp,
    left: &LiteralValue,
    right: &LiteralValue,
) -> Result<LiteralValue, ColumnarError> {
    use spacestorage_types::{DecimalValue, Int256, Uint256};

    if let (LiteralValue::Decimal(a), LiteralValue::Decimal(b)) = (left, right) {
        let result = match op {
            BinaryOp::Add => a.checked_add(*b),
            BinaryOp::Sub => a.checked_sub(*b),
            BinaryOp::Mul => a.checked_mul(*b),
            BinaryOp::Div => a.checked_div(*b),
            BinaryOp::Mod => {
                return Err(ColumnarError::type_mismatch(
                    "arithmetic",
                    "modulo is not defined for Decimal",
                ))
            }
            _ => {
                return Err(ColumnarError::type_mismatch(
                    "arithmetic",
                    format!("{op:?} is not arithmetic"),
                ))
            }
        }
        .map_err(|error| ColumnarError::bad_argument("arithmetic", error.to_string()))?;
        return Ok(LiteralValue::Decimal(result));
    }

    // One side is a decimal, the other a plain integer literal. Keep the
    // decimal's precision and scale: an integer is an exact integer, not a
    // second fixed-scale decimal, so multiplication must not square the scale.
    let (decimal, integer, integer_on_left) = match (left, right) {
        (LiteralValue::Decimal(decimal), LiteralValue::Int(value)) => {
            (*decimal, i128::from(*value), false)
        }
        (LiteralValue::Decimal(decimal), LiteralValue::UInt(value)) => {
            (*decimal, i128::from(*value), false)
        }
        (LiteralValue::Int(value), LiteralValue::Decimal(decimal)) => {
            (*decimal, i128::from(*value), true)
        }
        (LiteralValue::UInt(value), LiteralValue::Decimal(decimal)) => {
            (*decimal, i128::from(*value), true)
        }
        _ => {
            return Err(ColumnarError::type_mismatch(
                "arithmetic",
                format!("cannot apply {op:?} to {left:?} and {right:?}"),
            ))
        }
    };
    let integer = Int256::from_i128(integer);
    let scale = Int256::from_le_bytes(
        Uint256::pow10(u32::from(decimal.scale))
            .ok_or_else(|| ColumnarError::bad_argument("arithmetic", "Decimal scale overflow"))?
            .to_le_bytes(),
    );
    let scaled = integer
        .checked_mul(scale)
        .ok_or_else(|| ColumnarError::bad_argument("arithmetic", "Decimal overflow"))?;
    let coefficient = match op {
        BinaryOp::Add => decimal.coefficient.checked_add(scaled),
        BinaryOp::Sub => {
            if integer_on_left {
                scaled.checked_sub(decimal.coefficient)
            } else {
                decimal.coefficient.checked_sub(scaled)
            }
        }
        BinaryOp::Mul => decimal.coefficient.checked_mul(integer),
        BinaryOp::Div => {
            if integer_on_left {
                scaled.checked_div(decimal.coefficient)
            } else {
                decimal.coefficient.checked_div(integer)
            }
        }
        BinaryOp::Mod => {
            return Err(ColumnarError::type_mismatch(
                "arithmetic",
                "modulo is not defined for Decimal",
            ))
        }
        _ => {
            return Err(ColumnarError::type_mismatch(
                "arithmetic",
                format!("{op:?} is not arithmetic"),
            ))
        }
    }
    .ok_or_else(|| ColumnarError::bad_argument("arithmetic", "Decimal overflow"))?;
    let result = DecimalValue::new(decimal.precision, decimal.scale, coefficient)
        .map_err(|error| ColumnarError::bad_argument("arithmetic", error.to_string()))?;
    Ok(LiteralValue::Decimal(result))
}

fn signed_arithmetic(op: BinaryOp, left: i128, right: i128) -> Result<LiteralValue, ColumnarError> {
    let value = match op {
        BinaryOp::Add => left.checked_add(right),
        BinaryOp::Sub => left.checked_sub(right),
        BinaryOp::Mul => left.checked_mul(right),
        BinaryOp::Div => {
            if right == 0 {
                return Err(ColumnarError::bad_argument("arithmetic_div", "division by zero"));
            }
            return Ok(LiteralValue::Float(left as f64 / right as f64));
        }
        BinaryOp::Mod => {
            if right == 0 {
                return Err(ColumnarError::bad_argument("arithmetic_mod", "division by zero"));
            }
            left.checked_rem(right)
        }
        _ => {
            return Err(ColumnarError::type_mismatch(
                "arithmetic",
                format!("{op:?} is not arithmetic"),
            ))
        }
    };
    let value = value.ok_or_else(|| ColumnarError::bad_argument("arithmetic", "Int64 overflow"))?;
    i64::try_from(value)
        .map(LiteralValue::Int)
        .map_err(|_| ColumnarError::bad_argument("arithmetic", "Int64 overflow"))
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

    /// T085: a comparison with no common type is refused `53`, never coerced.
    ///
    /// T170 added ClickHouse's numeric widening (`UInt` vs `Float` compares as
    /// `Float64`), so the refusal now covers the pair ClickHouse itself
    /// refuses: text against a numeric column (`NO_COMMON_TYPE`).
    #[test]
    fn filter_refuses_a_lossy_comparison_53() {
        let mut data = make_data(&[1]);
        let predicate = Expr::Binary {
            op: BinaryOp::Eq,
            left: Box::new(column("id", 0)),
            right: Box::new(Expr::Literal(LiteralValue::String("1".into()))),
        };
        let error = apply(&mut data, &predicate).unwrap_err();
        assert_eq!(error.code(), 53);
    }

    /// T170: a numeric comparison widens instead of refusing.
    #[test]
    fn filter_widens_numeric_comparisons() {
        let mut data = make_data(&[1, 2]);
        let predicate = Expr::Binary {
            op: BinaryOp::Eq,
            left: Box::new(column("id", 0)),
            right: Box::new(Expr::Literal(LiteralValue::Float(1.0))),
        };
        apply(&mut data, &predicate).unwrap();
        assert_eq!(data.columns[&0], vec![LiteralValue::UInt(1)]);
    }
}
