//! Window execution (`T149`, `FR-CH-011/122/179`).
//!
//! Each [`WindowCall`] carries its own `PARTITION BY` / `ORDER BY` / frame, so
//! the calls are evaluated independently and only the output projection sees
//! them together. `RANGE` is peer-based; a numeric `RANGE` offset never reaches
//! execution because `sema` refuses it `48`.
//!
//! Memory is bounded by the statement's declared sort budget: the estimate is
//! the ordered index plus one value vector per call, and crossing the budget
//! refuses `241` naming the window stage instead of buffering without a limit.

use std::collections::BTreeMap;

use spacestorage_query::relational::{
    BinaryOp, Expr, FrameBound, FrameKind, LiteralValue, SortKey, WindowCall, WindowNode,
};
use spacestorage_query::CancelToken;
use spacestorage_types::ValueDomain;

use crate::error::ColumnarError;

use super::{filter, DataSet, ReadContext};

/// Evaluate every call, then the output projection over input columns and
/// `WindowRef(i)` values.
pub fn apply(
    ctx: &ReadContext<'_>,
    data: DataSet,
    node: &WindowNode,
    max_bytes: u64,
) -> Result<(DataSet, Vec<spacestorage_query::capability::ColumnMeta>), ColumnarError> {
    let rows = data.rows;
    let keys = node
        .calls
        .iter()
        .map(|call| call.order_by.len())
        .max()
        .unwrap_or(0)
        .max(1);
    let estimate = (rows as u64)
        .saturating_mul((node.calls.len() as u64).saturating_add(1))
        .saturating_mul(24)
        .saturating_add((rows as u64).saturating_mul(keys as u64).saturating_mul(24));
    if max_bytes > 0 && estimate > max_bytes {
        return Err(ColumnarError::quota("window", estimate, max_bytes));
    }

    let mut windows: BTreeMap<u16, Vec<LiteralValue>> = BTreeMap::new();
    for (index, call) in node.calls.iter().enumerate() {
        if ctx.cancel.is_cancelled() {
            return Err(ColumnarError::Cancelled);
        }
        let values = compute_call(&data, call, ctx.cancel)?;
        windows.insert(index as u16, values);
    }

    let mut view = data.clone();
    view.windows = windows.clone();

    let mut out = DataSet {
        rows,
        counters: data.counters,
        windows,
        env: data.env.clone(),
        ..DataSet::default()
    };
    let mut schema = Vec::with_capacity(node.outputs.len());
    for (position, output) in node.outputs.iter().enumerate() {
        let ordinal = u16::try_from(position)
            .map_err(|_| ColumnarError::bad_argument("window_output", "too many outputs"))?;
        let mut values = Vec::with_capacity(rows);
        for row in 0..rows {
            values.push(filter::evaluate(&view, row, &output.expr)?);
        }
        let domain = match values.first() {
            Some(value) => domain_of(value),
            None => static_domain(&output.expr, &data),
        };
        out.columns.insert(ordinal, values);
        out.domains.insert(position, domain.clone());
        let name = output
            .alias
            .clone()
            .or_else(|| output_name(&output.expr, &node.calls))
            .unwrap_or_else(|| "expr".into());
        schema.push(spacestorage_query::capability::ColumnMeta {
            name,
            domain: domain.clone(),
            nullable: false,
        });
    }
    Ok((out, schema))
}

fn output_name(expr: &Expr, calls: &[WindowCall]) -> Option<String> {
    match expr {
        Expr::WindowRef(index) => calls
            .get(*index as usize)
            .map(|call| call.function.clone()),
        _ => None,
    }
}

fn static_domain(expr: &Expr, data: &DataSet) -> ValueDomain {
    match expr {
        Expr::Column(column) => data
            .domains
            .get(&(column.ordinal as usize))
            .cloned()
            .unwrap_or(ValueDomain::Uint64),
        Expr::Literal(value) => domain_of(value),
        Expr::Cast { domain, .. } => domain.clone(),
        Expr::Unary { expr, .. } => static_domain(expr, data),
        Expr::Binary { left, right, .. } => {
            let left = static_domain(left, data);
            let right = static_domain(right, data);
            if is_float(&left) || is_float(&right) {
                ValueDomain::Float64
            } else if is_unsigned(&left) && is_unsigned(&right) {
                ValueDomain::Uint64
            } else {
                ValueDomain::Int64
            }
        }
        _ => ValueDomain::Uint64,
    }
}

fn is_float(domain: &ValueDomain) -> bool {
    matches!(*domain, ValueDomain::Float32 | ValueDomain::Float64)
}

fn is_unsigned(domain: &ValueDomain) -> bool {
    matches!(
        *domain,
        ValueDomain::Uint8 | ValueDomain::Uint16 | ValueDomain::Uint32 | ValueDomain::Uint64
    )
}

fn domain_of(value: &LiteralValue) -> ValueDomain {
    value.domain()
}

fn compute_call(
    data: &DataSet,
    call: &WindowCall,
    cancel: &CancelToken,
) -> Result<Vec<LiteralValue>, ColumnarError> {
    let mut values = vec![LiteralValue::UInt(0); data.rows];
    let partitions = partition_rows(data, &call.partition_by)?;
    for partition in partitions {
        if cancel.is_cancelled() {
            return Err(ColumnarError::Cancelled);
        }
        let ordered = order_partition(data, &partition, &call.order_by)?;
        let peers = peer_groups(data, &ordered, &call.order_by)?;
        for (position, row) in ordered.iter().enumerate() {
            values[*row] = evaluate_call(data, call, &ordered, &peers, position)?;
        }
    }
    Ok(values)
}

fn partition_rows(
    data: &DataSet,
    keys: &[Expr],
) -> Result<Vec<Vec<usize>>, ColumnarError> {
    let mut partitions: Vec<(Vec<LiteralValue>, Vec<usize>)> = Vec::new();
    for row in 0..data.rows {
        let mut key = Vec::with_capacity(keys.len());
        for expr in keys {
            key.push(filter::evaluate(data, row, expr)?);
        }
        let mut found = None;
        for (position, (candidate, _)) in partitions.iter().enumerate() {
            if same_key(candidate, &key)? {
                found = Some(position);
                break;
            }
        }
        match found {
            Some(position) => partitions[position].1.push(row),
            None => partitions.push((key, vec![row])),
        }
    }
    Ok(partitions.into_iter().map(|(_, rows)| rows).collect())
}

fn same_key(left: &[LiteralValue], right: &[LiteralValue]) -> Result<bool, ColumnarError> {
    for (left, right) in left.iter().zip(right) {
        if filter::compare_values(left, right)? != std::cmp::Ordering::Equal {
            return Ok(false);
        }
    }
    Ok(true)
}

fn order_partition(
    data: &DataSet,
    rows: &[usize],
    keys: &[SortKey],
) -> Result<Vec<usize>, ColumnarError> {
    let mut rows = rows.to_vec();
    if keys.is_empty() {
        return Ok(rows);
    }
    let mut keyed: Vec<(Vec<LiteralValue>, usize)> = Vec::with_capacity(rows.len());
    for row in rows.drain(..) {
        let mut values = Vec::with_capacity(keys.len());
        for key in keys {
            values.push(filter::evaluate(data, row, &key.expr)?);
        }
        keyed.push((values, row));
    }
    keyed.sort_by(|left, right| {
        for (position, key) in keys.iter().enumerate() {
            let ordering =
                filter::compare_values(&left.0[position], &right.0[position]).unwrap_or(std::cmp::Ordering::Equal);
            let ordering = if key.descending {
                ordering.reverse()
            } else {
                ordering
            };
            if ordering != std::cmp::Ordering::Equal {
                return ordering;
            }
        }
        left.1.cmp(&right.1)
    });
    Ok(keyed.into_iter().map(|(_, row)| row).collect())
}

/// For each ordered position, the inclusive peer-group bounds. With no
/// `ORDER BY`, every row in the partition is a peer.
fn peer_groups(
    data: &DataSet,
    ordered: &[usize],
    keys: &[SortKey],
) -> Result<Vec<(usize, usize)>, ColumnarError> {
    let len = ordered.len();
    if len == 0 {
        return Ok(Vec::new());
    }
    let mut keyed: Vec<Vec<LiteralValue>> = Vec::with_capacity(len);
    for row in ordered {
        let mut values = Vec::with_capacity(keys.len());
        for key in keys {
            values.push(filter::evaluate(data, *row, &key.expr)?);
        }
        keyed.push(values);
    }
    let mut groups = vec![(0usize, 0usize); len];
    let mut start = 0;
    while start < len {
        let mut end = start;
        while end + 1 < len && same_key(&keyed[start], &keyed[end + 1])? {
            end += 1;
        }
        for slot in groups.iter_mut().take(end + 1).skip(start) {
            *slot = (start, end);
        }
        start = end + 1;
    }
    Ok(groups)
}

fn evaluate_call(
    data: &DataSet,
    call: &WindowCall,
    ordered: &[usize],
    peers: &[(usize, usize)],
    position: usize,
) -> Result<LiteralValue, ColumnarError> {
    let len = ordered.len();
    let (peer_start, peer_end) = peers[position];
    let function = call.function.as_str();
    match function {
        "row_number" => Ok(LiteralValue::UInt((position + 1) as u64)),
        "rank" => Ok(LiteralValue::UInt((peer_start + 1) as u64)),
        "dense_rank" => {
            let mut dense = 0u64;
            let mut seen = 0usize;
            while seen <= position {
                dense += 1;
                seen = peers[seen].1 + 1;
            }
            Ok(LiteralValue::UInt(dense))
        }
        "percent_rank" => {
            let rank = peer_start as f64;
            let denominator = if len > 1 { (len - 1) as f64 } else { 1.0 };
            Ok(LiteralValue::Float(if len > 1 {
                rank / denominator
            } else {
                0.0
            }))
        }
        "cume_dist" => Ok(LiteralValue::Float((peer_end + 1) as f64 / len as f64)),
        "ntile" => {
            let buckets = match call.args.first() {
                Some(expr) => match filter::evaluate(data, ordered[position], expr)? {
                    LiteralValue::UInt(value) => value,
                    LiteralValue::Int(value) if value > 0 => value as u64,
                    other => {
                        return Err(ColumnarError::bad_argument(
                            "window_ntile",
                            format!("ntile requires a positive integer, got {other:?}"),
                        ))
                    }
                },
                None => {
                    return Err(ColumnarError::bad_argument(
                        "window_ntile",
                        "ntile requires one argument",
                    ))
                }
            };
            if buckets == 0 {
                return Err(ColumnarError::bad_argument(
                    "window_ntile",
                    "ntile requires a positive bucket count",
                ));
            }
            let bucket = ((position as u64) * buckets / (len as u64)).saturating_add(1);
            Ok(LiteralValue::UInt(bucket.min(buckets)))
        }
        "lag" | "lead" => {
            let offset = match call.args.get(1) {
                Some(expr) => match filter::evaluate(data, ordered[position], expr)? {
                    LiteralValue::UInt(value) => value as i128,
                    LiteralValue::Int(value) => i128::from(value),
                    other => {
                        return Err(ColumnarError::bad_argument(
                            "window_offset",
                            format!("{function} offset must be an integer, got {other:?}"),
                        ))
                    }
                },
                None => 1,
            };
            let target = if function == "lag" {
                position as i128 - offset
            } else {
                position as i128 + offset
            };
            if target < 0 || target >= len as i128 {
                return match call.args.get(2) {
                    Some(expr) => filter::evaluate(data, ordered[position], expr),
                    None => Ok(LiteralValue::UInt(0)),
                };
            }
            filter::evaluate(data, ordered[target as usize], &call.args[0])
        }
        "first_value" | "last_value" | "nth_value" => {
            let (start, end) = frame(data, call, ordered, peers, position)?;
            let target = match function {
                "first_value" => Some(start),
                "last_value" => Some(end),
                _ => {
                    let nth = match call.args.get(1) {
                        Some(expr) => match filter::evaluate(data, ordered[position], expr)? {
                            LiteralValue::UInt(value) => value as usize,
                            LiteralValue::Int(value) if value > 0 => value as usize,
                            other => {
                                return Err(ColumnarError::bad_argument(
                                    "window_nth",
                                    format!("nth_value requires a positive integer, got {other:?}"),
                                ))
                            }
                        },
                        None => 1,
                    };
                    if nth == 0 {
                        None
                    } else {
                        let candidate = start.saturating_add(nth - 1);
                        (candidate <= end).then_some(candidate)
                    }
                }
            };
            match target {
                Some(target) => filter::evaluate(
                    data,
                    ordered[target.min(len - 1)],
                    &call.args[0],
                ),
                None => Ok(LiteralValue::UInt(0)),
            }
        }
        "count" if call.args.is_empty() => {
            let (start, end) = frame(data, call, ordered, peers, position)?;
            Ok(LiteralValue::UInt((end - start + 1) as u64))
        }
        "sum" | "avg" | "count" | "min" | "max" | "any" | "anyLast" => {
            let (start, end) = frame(data, call, ordered, peers, position)?;
            let mut values = Vec::with_capacity(end - start + 1);
            for index in start..=end {
                values.push(filter::evaluate(data, ordered[index], &call.args[0])?);
            }
            aggregate(function, &values)
        }
        other => Err(ColumnarError::not_implemented(
            "window_function",
            format!("window function {other} is not implemented"),
        )),
    }
}

fn frame(
    data: &DataSet,
    call: &WindowCall,
    ordered: &[usize],
    peers: &[(usize, usize)],
    position: usize,
) -> Result<(usize, usize), ColumnarError> {
    let len = ordered.len();
    let _ = data;
    let start = match call.frame.start {
        FrameBound::UnboundedPreceding => 0,
        FrameBound::CurrentRow => match call.frame.kind {
            FrameKind::Rows => position,
            FrameKind::Range => peers[position].0,
        },
        FrameBound::Preceding(offset) => {
            if call.frame.kind == FrameKind::Range {
                return Err(ColumnarError::not_implemented(
                    "range_offset",
                    "a numeric RANGE offset is refused before execution",
                ));
            }
            position.saturating_sub(offset as usize)
        }
        FrameBound::Following(offset) => {
            if call.frame.kind == FrameKind::Range {
                return Err(ColumnarError::not_implemented(
                    "range_offset",
                    "a numeric RANGE offset is refused before execution",
                ));
            }
            (position + offset as usize).min(len - 1)
        }
        FrameBound::UnboundedFollowing => len - 1,
    };
    let end = match call.frame.end {
        FrameBound::UnboundedPreceding => 0,
        FrameBound::CurrentRow => match call.frame.kind {
            FrameKind::Rows => position,
            FrameKind::Range => peers[position].1,
        },
        FrameBound::Preceding(offset) => {
            if call.frame.kind == FrameKind::Range {
                return Err(ColumnarError::not_implemented(
                    "range_offset",
                    "a numeric RANGE offset is refused before execution",
                ));
            }
            position.saturating_sub(offset as usize)
        }
        FrameBound::Following(offset) => {
            if call.frame.kind == FrameKind::Range {
                return Err(ColumnarError::not_implemented(
                    "range_offset",
                    "a numeric RANGE offset is refused before execution",
                ));
            }
            (position + offset as usize).min(len - 1)
        }
        FrameBound::UnboundedFollowing => len - 1,
    };
    Ok((start.min(len - 1), end.min(len - 1)))
}

fn aggregate(function: &str, values: &[LiteralValue]) -> Result<LiteralValue, ColumnarError> {
    if function == "count" {
        return Ok(LiteralValue::UInt(values.len() as u64));
    }
    let Some(first) = values.first() else {
        return Ok(LiteralValue::UInt(0));
    };
    match function {
        "min" | "max" => {
            let mut best = first.clone();
            for value in &values[1..] {
                let ordering = filter::compare_values(value, &best)?;
                let replace = if function == "min" {
                    ordering == std::cmp::Ordering::Less
                } else {
                    ordering == std::cmp::Ordering::Greater
                };
                if replace {
                    best = value.clone();
                }
            }
            Ok(best)
        }
        "any" => Ok(first.clone()),
        "anyLast" => Ok(values.last().cloned().unwrap_or_else(|| first.clone())),
        "sum" | "avg" => match sum(values)? {
            Sum::Float(total) => Ok(LiteralValue::Float(if function == "avg" {
                total / values.len() as f64
            } else {
                total
            })),
            Sum::Int(total) => {
                if function == "avg" {
                    Ok(LiteralValue::Float(total as f64 / values.len() as f64))
                } else {
                    i64::try_from(total).map(LiteralValue::Int).map_err(|_| {
                        ColumnarError::bad_argument("window_sum", "Int64 overflow")
                    })
                }
            }
            Sum::UInt(total) => {
                if function == "avg" {
                    Ok(LiteralValue::Float(total as f64 / values.len() as f64))
                } else {
                    Ok(LiteralValue::UInt(total))
                }
            }
        },
        other => Err(ColumnarError::not_implemented(
            "window_aggregate",
            format!("{other} is not a window aggregate"),
        )),
    }
}

enum Sum {
    UInt(u64),
    Int(i128),
    Float(f64),
}

fn sum(values: &[LiteralValue]) -> Result<Sum, ColumnarError> {
    let mut float_total = 0.0f64;
    let mut int_total: i128 = 0;
    let mut uint_total: u64 = 0;
    let mut has_float = false;
    let mut has_signed = false;
    for value in values {
        match value {
            LiteralValue::UInt(value) => {
                uint_total = uint_total.saturating_add(*value);
                int_total += i128::from(*value);
                float_total += *value as f64;
            }
            LiteralValue::Int(value) => {
                has_signed = true;
                int_total += i128::from(*value);
                float_total += *value as f64;
            }
            LiteralValue::Float(value) => {
                has_float = true;
                float_total += *value;
            }
            other => {
                return Err(ColumnarError::type_mismatch(
                    "window_sum",
                    format!("cannot sum {other:?}"),
                ))
            }
        }
    }
    if has_float {
        Ok(Sum::Float(float_total))
    } else if has_signed {
        Ok(Sum::Int(int_total))
    } else {
        Ok(Sum::UInt(uint_total))
    }
}

/// Expose arithmetic for tests that build an expression by hand.
pub(crate) fn add(left: LiteralValue, right: LiteralValue) -> Result<LiteralValue, ColumnarError> {
    filter::arithmetic(BinaryOp::Add, left, right)
}
