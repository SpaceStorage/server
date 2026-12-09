//! `UNION`/`INTERSECT`/`EXCEPT` execution (`025` T150, FR-CH-008).
//!
//! Every arm is executed by the same relational path (a `WITH` CTE is inlined
//! before lowering, so it becomes an ordinary arm). Outputs are aligned by
//! position; `UNION` deduplicates full rows, `UNION ALL` keeps them.

use std::cmp::Ordering;
use std::collections::HashSet;
use std::hash::{Hash, Hasher};

use spacestorage_query::capability::ColumnMeta;
use spacestorage_query::relational::{LiteralValue, SetOpKind, SetOpNode};

use crate::error::ColumnarError;

use super::DataSet;

/// A row value with a stable hash/equality. Mirrors the scalar literal set.
#[derive(Debug, Clone, PartialEq, Eq)]
enum RowVal {
    UInt(u64),
    Int(i64),
    Float(u64),
    Str(String),
    Fixed(Vec<u8>),
    Date(i32),
    DateTime(i64),
}

impl Hash for RowVal {
    fn hash<H: Hasher>(&self, state: &mut H) {
        std::mem::discriminant(self).hash(state);
        match self {
            Self::UInt(value) => value.hash(state),
            Self::Int(value) => value.hash(state),
            Self::Float(value) => value.hash(state),
            Self::Str(value) => value.hash(state),
            Self::Fixed(value) => value.hash(state),
            Self::Date(value) => value.hash(state),
            Self::DateTime(value) => value.hash(state),
        }
    }
}

fn row_key(data: &DataSet, keys: &[u16], row: usize) -> Vec<RowVal> {
    keys.iter()
        .filter_map(|key| data.columns.get(key))
        .filter_map(|column| column.get(row))
        .map(|value| match value {
            LiteralValue::UInt(value) => RowVal::UInt(*value),
            LiteralValue::Int(value) => RowVal::Int(*value),
            LiteralValue::Float(value) => RowVal::Float(value.to_bits()),
            LiteralValue::String(value) => RowVal::Str(value.clone()),
            LiteralValue::FixedString(value) => RowVal::Fixed(value.clone()),
            LiteralValue::Date(value) => RowVal::Date(*value),
            LiteralValue::DateTime(value) => RowVal::DateTime(*value),
            other => RowVal::Fixed(other.canonical_key()),
        })
        .collect()
}

/// One aligned arm: data keyed `0..width-1`, schema parallel to those keys.
pub struct Arm {
    pub data: DataSet,
    pub schema: Vec<ColumnMeta>,
}

pub fn apply(
    node: &SetOpNode,
    arms: Vec<Arm>,
) -> Result<(DataSet, Vec<ColumnMeta>), ColumnarError> {
    let mut iter = arms.into_iter();
    let first = iter.next().ok_or_else(|| {
        ColumnarError::bad_argument("setop", "a set operation needs at least one input")
    })?;
    let width = first.schema.len();
    let mut arms = vec![first];
    arms.extend(iter);

    // ClickHouse unifies each output position with the implicit conversion
    // rules (`025` FR-CH-056): `Int32` and `UInt32` become `Int64`, `Date` and
    // `DateTime` become `DateTime`, `Nullable(T)` wins over `T`, and a pair
    // with no documented rule is a named `53` rather than a silent mismatch.
    let mut schema = arms[0].schema.clone();
    for arm in &arms[1..] {
        if arm.schema.len() != width {
            return Err(ColumnarError::type_mismatch(
                "setop",
                format!(
                    "set-operation arms differ in width: {} vs {}",
                    width,
                    arm.schema.len()
                ),
            ));
        }
        for (position, (left, right)) in schema.iter_mut().zip(arm.schema.iter()).enumerate() {
            let unified = spacestorage_query::coerce::implicit_unify(&left.domain, &right.domain)
                .ok_or_else(|| {
                    ColumnarError::type_mismatch(
                        "setop",
                        format!(
                            "set-operation column {position} has {} on one arm and {} on another",
                            left.domain.report_name(),
                            right.domain.report_name()
                        ),
                    )
                })?;
            left.domain = unified;
            left.nullable |= right.nullable;
        }
    }

    let mut aligned = Vec::with_capacity(arms.len());
    for arm in arms {
        aligned.push(align_arm(arm, &schema)?);
    }

    let mut iter = aligned.into_iter();
    let mut data = iter.next().expect("at least one arm");
    let mut seen: HashSet<Vec<RowVal>> = HashSet::new();
    if node.op == SetOpKind::Union {
        for row in 0..data.rows {
            let keys: Vec<u16> = (0..width as u16).collect();
            seen.insert(row_key(&data, &keys, row));
        }
    }

    for mut arm_data in iter {
        match node.op {
            SetOpKind::UnionAll => append(&mut data, &arm_data, width),
            SetOpKind::Union => {
                let keys: Vec<u16> = (0..width as u16).collect();
                let mut keep = Vec::new();
                for row in 0..arm_data.rows {
                    if seen.insert(row_key(&arm_data, &keys, row)) {
                        keep.push(row);
                    }
                }
                arm_data.select_rows(&keep);
                append(&mut data, &arm_data, width);
            }
            SetOpKind::Intersect | SetOpKind::Except => {
                let keys: Vec<u16> = (0..width as u16).collect();
                let right: HashSet<Vec<RowVal>> = (0..arm_data.rows)
                    .map(|row| row_key(&arm_data, &keys, row))
                    .collect();
                let mut keep = Vec::new();
                for row in 0..data.rows {
                    let present = right.contains(&row_key(&data, &keys, row));
                    if present == (node.op == SetOpKind::Intersect) {
                        keep.push(row);
                    }
                }
                // `EXCEPT` removes duplicates; `INTERSECT` is set semantics too.
                let mut unique = HashSet::new();
                keep.retain(|row| unique.insert(row_key(&data, &keys, *row)));
                data.select_rows(&keep);
            }
        }
    }
    Ok((data, schema))
}

/// Cast one arm's values to the unified schema. Widening a value never parses
/// text; an impossible cast is a named `53`/`69`/`36`, never a truncation.
fn align_arm(mut arm: Arm, schema: &[ColumnMeta]) -> Result<DataSet, ColumnarError> {
    for (position, meta) in schema.iter().enumerate() {
        let key = u16::try_from(position).unwrap_or(u16::MAX);
        if let Some(values) = arm.data.columns.get_mut(&key) {
            let source = arm
                .schema
                .get(position)
                .map(|column| column.domain.clone());
            if source.as_ref() != Some(&meta.domain) {
                for value in values.iter_mut() {
                    *value =
                        spacestorage_query::coerce::cast_value(value, &meta.domain).map_err(
                            |error| {
                                ColumnarError::refused(
                                    u16::try_from(error.code).unwrap_or(53),
                                    error.name,
                                    error.message,
                                )
                            },
                        )?;
                }
            }
        }
        arm.data.domains.insert(position, meta.domain.clone());
    }
    Ok(arm.data)
}

fn append(out: &mut DataSet, arm: &DataSet, width: usize) {
    for position in 0..width as u16 {
        if let Some(values) = arm.columns.get(&position) {
            out.columns
                .entry(position)
                .or_default()
                .extend(values.iter().cloned());
        }
    }
    out.rows += arm.rows;
    out.counters.parts_read += arm.counters.parts_read;
    out.counters.granules_read += arm.counters.granules_read;
    out.counters.rows_read += arm.counters.rows_read;
    out.counters.bytes_read += arm.counters.bytes_read;
}

/// Compare two rows for the deterministic ordering a merge-style consumer may
/// want. Exposed for tests that assert `UNION` output is a set, not a parse.
#[allow(dead_code)]
pub fn compare_rows(left: &[LiteralValue], right: &[LiteralValue]) -> Ordering {
    for (a, b) in left.iter().zip(right.iter()) {
        let ordering = match (a, b) {
            (LiteralValue::UInt(a), LiteralValue::UInt(b)) => a.cmp(b),
            (LiteralValue::Int(a), LiteralValue::Int(b)) => a.cmp(b),
            (LiteralValue::Float(a), LiteralValue::Float(b)) => a.total_cmp(b),
            (LiteralValue::String(a), LiteralValue::String(b)) => a.cmp(b),
            _ => Ordering::Equal,
        };
        if ordering != Ordering::Equal {
            return ordering;
        }
    }
    left.len().cmp(&right.len())
}

// Keep the helper module referenced so a future streaming set-op shares the
// row equality; no correctness dependency today.
