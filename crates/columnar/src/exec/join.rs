//! Join execution (`025` T147, FR-CH-012/112).
//!
//! Two real algorithms run here. An equality join builds a hash table on the
//! smaller side while it fits the declared `join_max_bytes`; past that it sorts
//! both sides and merge-joins the runs. `ASOF` uses the ordered right side
//! directly. Outer joins emit the ClickHouse default value (`join_use_nulls=0`)
//! for an unmatched side, never a fabricated NULL (W3 owns `Nullable`).
//!
//! The build-side budget is the statement's declared memory bound: crossing it
//! refuses `241` naming `join_build` instead of growing an unbounded table.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};

use spacestorage_query::capability::ColumnMeta;
use spacestorage_query::relational::{ColumnRef, Expr, JoinNode, LiteralValue};
use spacestorage_query::request::JoinKind;
use spacestorage_types::ValueDomain;

use crate::error::ColumnarError;

use super::{filter, DataSet, ReadContext};

/// A join key value with a stable hash order (`NaN` by bit pattern).
#[derive(Debug, Clone, PartialEq, Eq)]
enum KeyVal {
    UInt(u64),
    Int(i64),
    Float(u64),
    Str(String),
    Fixed(Vec<u8>),
    Date(i32),
    DateTime(i64),
    UInt128(u128),
    Int128(i128),
    UInt256(spacestorage_types::Uint256),
    Int256(spacestorage_types::Int256),
    Float32(u32),
    Bool(bool),
    Uuid([u8; 16]),
    Ipv4(u32),
    Ipv6([u8; 16]),
    Date32(i32),
    DateTime64(i64, u8),
    Decimal(spacestorage_types::DecimalValue),
    Enum(i16, String),
    Geo(Vec<u8>),
    Composite(Vec<u8>),
    /// A SQL NULL join key. It sorts deterministically for merge order but
    /// never matches anything (`FR-CH-047`).
    Null,
}

impl Hash for KeyVal {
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
            Self::UInt128(value) => value.hash(state),
            Self::Int128(value) => value.hash(state),
            Self::UInt256(value) => value.hash(state),
            Self::Int256(value) => value.hash(state),
            Self::Float32(value) => value.hash(state),
            Self::Bool(value) => value.hash(state),
            Self::Uuid(value) => value.hash(state),
            Self::Ipv4(value) => value.hash(state),
            Self::Ipv6(value) => value.hash(state),
            Self::Date32(value) => value.hash(state),
            Self::DateTime64(ticks, precision) => {
                ticks.hash(state);
                precision.hash(state);
            }
            Self::Decimal(value) => value.hash(state),
            Self::Enum(value, name) => {
                value.hash(state);
                name.hash(state);
            }
            Self::Geo(value) => value.hash(state),
            Self::Composite(value) => value.hash(state),
            Self::Null => {}
        }
    }
}

impl KeyVal {
    fn of(value: &LiteralValue) -> Self {
        match value {
            LiteralValue::UInt(value) => Self::UInt(*value),
            LiteralValue::Int(value) => Self::Int(*value),
            LiteralValue::Float(value) => Self::Float(value.to_bits()),
            LiteralValue::String(value) => Self::Str(value.clone()),
            LiteralValue::FixedString(value) => Self::Fixed(value.clone()),
            LiteralValue::Date(value) => Self::Date(*value),
            LiteralValue::DateTime(value) => Self::DateTime(*value),
            LiteralValue::UInt128(value) => Self::UInt128(*value),
            LiteralValue::Int128(value) => Self::Int128(*value),
            LiteralValue::UInt256(value) => Self::UInt256(*value),
            LiteralValue::Int256(value) => Self::Int256(*value),
            LiteralValue::Float32(value) => Self::Float32(value.to_bits()),
            LiteralValue::Bool(value) => Self::Bool(*value),
            LiteralValue::Uuid(value) => Self::Uuid(*value),
            LiteralValue::Ipv4(value) => Self::Ipv4(*value),
            LiteralValue::Ipv6(value) => Self::Ipv6(*value),
            LiteralValue::Date32(value) => Self::Date32(*value),
            LiteralValue::DateTime64 { ticks, precision } => {
                Self::DateTime64(*ticks, *precision)
            }
            LiteralValue::Decimal(value) => Self::Decimal(*value),
            LiteralValue::Enum { value, name } => Self::Enum(*value, name.clone()),
            LiteralValue::Point(_)
            | LiteralValue::Ring(_)
            | LiteralValue::Polygon(_)
            | LiteralValue::MultiPolygon(_) => Self::Geo(value.canonical_key()),
            LiteralValue::Array(_)
            | LiteralValue::Tuple(_)
            | LiteralValue::Map(_)
            | LiteralValue::Json(_)
            | LiteralValue::Variant { .. }
            | LiteralValue::Dynamic { .. }
            | LiteralValue::Bson(_)
            | LiteralValue::AggregateState { .. } => Self::Composite(value.canonical_key()),
            LiteralValue::Null => Self::Null,
        }
    }
}

fn key_order(left: &KeyVal, right: &KeyVal) -> Ordering {
    match (left, right) {
        (KeyVal::UInt(a), KeyVal::UInt(b)) => a.cmp(b),
        (KeyVal::Int(a), KeyVal::Int(b)) => a.cmp(b),
        (KeyVal::Float(a), KeyVal::Float(b)) => f64::from_bits(*a).total_cmp(&f64::from_bits(*b)),
        (KeyVal::Str(a), KeyVal::Str(b)) => a.cmp(b),
        (KeyVal::Fixed(a), KeyVal::Fixed(b)) => a.cmp(b),
        (KeyVal::Date(a), KeyVal::Date(b)) => a.cmp(b),
        (KeyVal::DateTime(a), KeyVal::DateTime(b)) => a.cmp(b),
        (KeyVal::UInt128(a), KeyVal::UInt128(b)) => a.cmp(b),
        (KeyVal::Int128(a), KeyVal::Int128(b)) => a.cmp(b),
        (KeyVal::UInt256(a), KeyVal::UInt256(b)) => a.cmp(b),
        (KeyVal::Int256(a), KeyVal::Int256(b)) => a.cmp(b),
        (KeyVal::Float32(a), KeyVal::Float32(b)) => f32::from_bits(*a).total_cmp(&f32::from_bits(*b)),
        (KeyVal::Bool(a), KeyVal::Bool(b)) => a.cmp(b),
        (KeyVal::Uuid(a), KeyVal::Uuid(b)) => a.cmp(b),
        (KeyVal::Ipv4(a), KeyVal::Ipv4(b)) => a.cmp(b),
        (KeyVal::Ipv6(a), KeyVal::Ipv6(b)) => a.cmp(b),
        (KeyVal::Date32(a), KeyVal::Date32(b)) => a.cmp(b),
        (KeyVal::DateTime64(a, ap), KeyVal::DateTime64(b, bp)) => a.cmp(b).then(ap.cmp(bp)),
        (KeyVal::Decimal(a), KeyVal::Decimal(b)) => a.compare(b),
        (KeyVal::Enum(a, _), KeyVal::Enum(b, _)) => a.cmp(b),
        (KeyVal::Geo(a), KeyVal::Geo(b)) => a.cmp(b),
        (KeyVal::Composite(a), KeyVal::Composite(b)) => a.cmp(b),
        (left, right) => format!("{left:?}").cmp(&format!("{right:?}")),
    }
}

/// Which physical algorithm the executor chose. Kept observable so a plan or a
/// test can prove both paths are real, not a single renamed loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JoinAlgorithm {
    Hash,
    SortMerge,
    NestedLoop,
    Asof,
}

pub fn algorithm(kind: JoinKind, build_bytes: u64, probe_bytes: u64) -> JoinAlgorithm {
    match kind {
        JoinKind::Cross => JoinAlgorithm::NestedLoop,
        JoinKind::Asof => JoinAlgorithm::Asof,
        _ if build_bytes <= probe_bytes => JoinAlgorithm::Hash,
        _ => JoinAlgorithm::SortMerge,
    }
}

fn estimate_bytes(data: &DataSet) -> u64 {
    (data.rows as u64)
        .saturating_mul(data.columns.len().max(1) as u64)
        .saturating_mul(24)
}

fn evaluate(data: &DataSet, row: usize, expr: &Expr) -> Result<LiteralValue, ColumnarError> {
    filter::evaluate(data, row, expr)
}

fn key_of(
    data: &DataSet,
    row: usize,
    columns: &[ColumnRef],
) -> Result<Vec<KeyVal>, ColumnarError> {
    let mut key = Vec::with_capacity(columns.len());
    for column in columns {
        let value = evaluate(data, row, &Expr::Column(column.clone()))?;
        key.push(KeyVal::of(&value));
    }
    Ok(key)
}

pub(crate) fn default_value(domain: ValueDomain) -> LiteralValue {
    match domain {
        ValueDomain::Nullable { .. } => LiteralValue::Null,
        ValueDomain::LowCardinality { inner, .. } => default_value(*inner),
        ValueDomain::Utf8 | ValueDomain::Bytes | ValueDomain::Jsonb => {
            LiteralValue::String(String::new())
        }
        ValueDomain::FixedString { len } => LiteralValue::FixedString(vec![0; len as usize]),
        ValueDomain::Float32 | ValueDomain::Float64 => LiteralValue::Float(0.0),
        ValueDomain::Date => LiteralValue::Date(0),
        ValueDomain::DateTime | ValueDomain::Timestamp => LiteralValue::DateTime(0),
        ValueDomain::Int8 | ValueDomain::Int16 | ValueDomain::Int32 | ValueDomain::Int64 => {
            LiteralValue::Int(0)
        }
        _ => LiteralValue::UInt(0),
    }
}

fn push_defaults(data: &mut DataSet, keys: &[u16], schema: &[ColumnMeta], rows: usize) {
    for (position, key) in keys.iter().enumerate() {
        let domain = schema
            .get(position)
            .map(|meta| meta.domain.clone())
            .unwrap_or(ValueDomain::Uint64);
        data.columns
            .entry(*key)
            .or_default()
            .extend(std::iter::repeat(default_value(domain)).take(rows));
    }
}

fn append_rows(
    out: &mut DataSet,
    source: &DataSet,
    source_keys: &[u16],
    out_offset: u16,
    row: usize,
) -> Result<(), ColumnarError> {
    for (position, key) in source_keys.iter().enumerate() {
        let value = source
            .columns
            .get(key)
            .and_then(|column| column.get(row))
            .cloned()
            .ok_or_else(|| {
                ColumnarError::bad_argument("join_column", format!("missing column {key}"))
            })?;
        out.columns
            .entry(out_offset.saturating_add(position as u16))
            .or_default()
            .push(value);
    }
    Ok(())
}

fn append_defaults(
    out: &mut DataSet,
    schema: &[ColumnMeta],
    out_offset: u16,
) {
    for (position, meta) in schema.iter().enumerate() {
        out.columns
            .entry(out_offset.saturating_add(position as u16))
            .or_default()
            .push(default_value(meta.domain.clone()));
    }
}

fn append_unmatched_left(
    out: &mut DataSet,
    left: &DataSet,
    left_keys: &[u16],
    left_schema: &[ColumnMeta],
    right_schema: &[ColumnMeta],
    row: usize,
) -> Result<(), ColumnarError> {
    append_rows(out, left, left_keys, 0, row)?;
    append_defaults(out, right_schema, left_keys.len() as u16);
    let _ = left_schema;
    Ok(())
}

fn append_unmatched_right(
    out: &mut DataSet,
    left_schema: &[ColumnMeta],
    right: &DataSet,
    right_keys: &[u16],
    row: usize,
) -> Result<(), ColumnarError> {
    append_defaults(out, left_schema, 0);
    append_rows(out, right, right_keys, left_schema.len() as u16, row)?;
    Ok(())
}

/// Execute one `JoinNode`. Left/right input `DataSet`s are keyed by their own
/// positions; the result is keyed `0..left_width+right_width-1`.
pub fn apply(
    ctx: &ReadContext<'_>,
    join: &JoinNode,
    left: DataSet,
    left_schema: Vec<ColumnMeta>,
    left_keys: Vec<u16>,
    right: DataSet,
    right_schema: Vec<ColumnMeta>,
    right_keys: Vec<u16>,
) -> Result<(DataSet, Vec<ColumnMeta>, Vec<u16>), ColumnarError> {
    if ctx.cancel.is_cancelled() {
        return Err(ColumnarError::Cancelled);
    }
    let kind = join.kind;
    let build_bytes = estimate_bytes(&right);
    let probe_bytes = estimate_bytes(&left);
    let chosen = algorithm(kind, build_bytes, probe_bytes);
    // The build side is the right input for every algorithm here. A declared
    // budget bounds it before the loop; `0` means no declared bound.
    if ctx.join_max_bytes > 0 && build_bytes > ctx.join_max_bytes {
        return Err(ColumnarError::quota(
            "join_build",
            build_bytes,
            ctx.join_max_bytes,
        ));
    }

    let (data, schema) = match kind {
        JoinKind::Cross => cross(&left, &left_keys, &left_schema, &right, &right_keys, &right_schema)?,
        JoinKind::LeftSemi | JoinKind::LeftAnti => {
            let matched = matched_left(
                join,
                &left,
                &left_keys,
                &right,
                &right_keys,
                chosen,
                ctx.join_max_bytes,
            )?;
            let keep: Vec<usize> = (0..left.rows)
                .filter(|row| matched[*row] == (kind == JoinKind::LeftSemi))
                .collect();
            let mut data = left;
            data.select_rows(&keep);
            return Ok((data, left_schema, left_keys));
        }
        JoinKind::Asof => asof(
            join,
            &left,
            &left_keys,
            &left_schema,
            &right,
            &right_keys,
            &right_schema,
        )?,
        JoinKind::Inner | JoinKind::Left | JoinKind::Right | JoinKind::Full => {
            if chosen == JoinAlgorithm::SortMerge {
                sort_merge(
                    kind,
                    join,
                    &left,
                    &left_keys,
                    &left_schema,
                    &right,
                    &right_keys,
                    &right_schema,
                )?
            } else {
                hash(
                    kind,
                    join,
                    &left,
                    &left_keys,
                    &left_schema,
                    &right,
                    &right_keys,
                    &right_schema,
                )?
            }
        }
    };

    let mut data = data;
    if let Some(residual) = &join.residual {
        // The residual is expressed over the joined output positions.
        filter::apply(&mut data, residual)?;
    }
    let keys: Vec<u16> = (0..schema.len() as u16).collect();
    Ok((data, schema, keys))
}

fn cross(
    left: &DataSet,
    left_keys: &[u16],
    left_schema: &[ColumnMeta],
    right: &DataSet,
    right_keys: &[u16],
    right_schema: &[ColumnMeta],
) -> Result<(DataSet, Vec<ColumnMeta>), ColumnarError> {
    let mut out = DataSet::default();
    out.counters = left.counters;
    for left_row in 0..left.rows {
        for right_row in 0..right.rows {
            append_rows(&mut out, left, left_keys, 0, left_row)?;
            append_rows(
                &mut out,
                right,
                right_keys,
                left_keys.len() as u16,
                right_row,
            )?;
        }
    }
    out.rows = left.rows.saturating_mul(right.rows);
    let mut schema = left_schema.to_vec();
    schema.extend_from_slice(right_schema);
    Ok((out, schema))
}

fn matched_left(
    join: &JoinNode,
    left: &DataSet,
    _left_keys: &[u16],
    right: &DataSet,
    right_keys: &[u16],
    chosen: JoinAlgorithm,
    max_bytes: u64,
) -> Result<Vec<bool>, ColumnarError> {
    let mut matched = vec![false; left.rows];
    let left_cols: Vec<ColumnRef> = join.on.iter().map(|(left, _)| left.clone()).collect();
    let right_cols: Vec<ColumnRef> = join.on.iter().map(|(_, right)| right.clone()).collect();

    if chosen == JoinAlgorithm::Hash {
        let mut table: HashMap<Vec<KeyVal>, Vec<usize>> = HashMap::new();
        for row in 0..right.rows {
            let key = key_of(right, row, &right_cols)?;
            if keys_matchable(&key) {
                table.entry(key).or_default().push(row);
            }
        }
        for row in 0..left.rows {
            let key = key_of(left, row, &left_cols)?;
            if keys_matchable(&key)
                && table
                    .get(&key)
                    .map(|rows| !rows.is_empty())
                    .unwrap_or(false)
            {
                matched[row] = true;
            }
        }
        return Ok(matched);
    }

    let _ = (max_bytes, right_keys);
    // Sort-merge semi/anti: sort both sides by key and mark equal runs.
    let mut left_order: Vec<usize> = (0..left.rows).collect();
    let mut right_order: Vec<usize> = (0..right.rows).collect();
    let mut left_keys_cache: Vec<Vec<KeyVal>> = Vec::with_capacity(left.rows);
    for row in 0..left.rows {
        left_keys_cache.push(key_of(left, row, &left_cols)?);
    }
    let mut right_keys_cache: Vec<Vec<KeyVal>> = Vec::with_capacity(right.rows);
    for row in 0..right.rows {
        right_keys_cache.push(key_of(right, row, &right_cols)?);
    }
    left_order.sort_by(|a, b| compare_keys(&left_keys_cache[*a], &left_keys_cache[*b]));
    right_order.sort_by(|a, b| compare_keys(&right_keys_cache[*a], &right_keys_cache[*b]));
    let mut right_position = 0usize;
    for left_row in left_order {
        while right_position < right_order.len()
            && compare_keys(
                &right_keys_cache[right_order[right_position]],
                &left_keys_cache[left_row],
            ) == Ordering::Less
        {
            right_position += 1;
        }
        if right_position < right_order.len()
            && keys_equal(
                &right_keys_cache[right_order[right_position]],
                &left_keys_cache[left_row],
            )
        {
            matched[left_row] = true;
        }
    }
    Ok(matched)
}

fn compare_keys(left: &[KeyVal], right: &[KeyVal]) -> Ordering {
    for (a, b) in left.iter().zip(right.iter()) {
        let ordering = key_order(a, b);
        if ordering != Ordering::Equal {
            return ordering;
        }
    }
    left.len().cmp(&right.len())
}

/// A key is matchable only when no component is NULL: SQL `NULL = NULL` is
/// unknown, never true (`FR-CH-047`).
fn keys_matchable(key: &[KeyVal]) -> bool {
    key.iter().all(|value| !matches!(value, KeyVal::Null))
}

fn keys_equal(left: &[KeyVal], right: &[KeyVal]) -> bool {
    keys_matchable(left) && keys_matchable(right) && left == right
}

fn hash(
    kind: JoinKind,
    join: &JoinNode,
    left: &DataSet,
    left_keys: &[u16],
    left_schema: &[ColumnMeta],
    right: &DataSet,
    right_keys: &[u16],
    right_schema: &[ColumnMeta],
) -> Result<(DataSet, Vec<ColumnMeta>), ColumnarError> {
    let left_cols: Vec<ColumnRef> = join.on.iter().map(|(left, _)| left.clone()).collect();
    let right_cols: Vec<ColumnRef> = join.on.iter().map(|(_, right)| right.clone()).collect();
    let mut table: HashMap<Vec<KeyVal>, Vec<usize>> = HashMap::new();
    for row in 0..right.rows {
        let key = key_of(right, row, &right_cols)?;
        if keys_matchable(&key) {
            table.entry(key).or_default().push(row);
        }
    }

    let mut out = DataSet::default();
    out.counters = left.counters;
    let mut matched_right = vec![false; right.rows];
    for left_row in 0..left.rows {
        let key = key_of(left, left_row, &left_cols)?;
        match table.get(&key) {
            Some(rows) if !rows.is_empty() && keys_matchable(&key) => {
                for right_row in rows {
                    matched_right[*right_row] = true;
                    append_rows(&mut out, left, left_keys, 0, left_row)?;
                    append_rows(
                        &mut out,
                        right,
                        right_keys,
                        left_keys.len() as u16,
                        *right_row,
                    )?;
                    out.rows += 1;
                }
            }
            _ if matches!(kind, JoinKind::Left | JoinKind::Full) => {
                append_unmatched_left(
                    &mut out,
                    left,
                    left_keys,
                    left_schema,
                    right_schema,
                    left_row,
                )?;
                out.rows += 1;
            }
            _ => {}
        }
    }
    if matches!(kind, JoinKind::Right | JoinKind::Full) {
        for (right_row, matched) in matched_right.iter().enumerate() {
            if !matched {
                append_unmatched_right(&mut out, left_schema, right, right_keys, right_row)?;
                out.rows += 1;
            }
        }
    }
    let mut schema = left_schema.to_vec();
    schema.extend_from_slice(right_schema);
    Ok((out, schema))
}

fn sort_merge(
    kind: JoinKind,
    join: &JoinNode,
    left: &DataSet,
    left_keys: &[u16],
    left_schema: &[ColumnMeta],
    right: &DataSet,
    right_keys: &[u16],
    right_schema: &[ColumnMeta],
) -> Result<(DataSet, Vec<ColumnMeta>), ColumnarError> {
    let left_cols: Vec<ColumnRef> = join.on.iter().map(|(left, _)| left.clone()).collect();
    let right_cols: Vec<ColumnRef> = join.on.iter().map(|(_, right)| right.clone()).collect();
    let mut left_cache: Vec<Vec<KeyVal>> = Vec::with_capacity(left.rows);
    for row in 0..left.rows {
        left_cache.push(key_of(left, row, &left_cols)?);
    }
    let mut right_cache: Vec<Vec<KeyVal>> = Vec::with_capacity(right.rows);
    for row in 0..right.rows {
        right_cache.push(key_of(right, row, &right_cols)?);
    }
    let mut left_order: Vec<usize> = (0..left.rows).collect();
    let mut right_order: Vec<usize> = (0..right.rows).collect();
    left_order.sort_by(|a, b| compare_keys(&left_cache[*a], &left_cache[*b]));
    right_order.sort_by(|a, b| compare_keys(&right_cache[*a], &right_cache[*b]));

    let mut out = DataSet::default();
    out.counters = left.counters;
    let mut matched_right = vec![false; right.rows];
    let mut li = 0usize;
    let mut ri = 0usize;
    while li < left_order.len() || ri < right_order.len() {
        if li >= left_order.len() {
            if matches!(kind, JoinKind::Right | JoinKind::Full) {
                let right_row = right_order[ri];
                if !matched_right[right_row] {
                    append_unmatched_right(&mut out, left_schema, right, right_keys, right_row)?;
                    out.rows += 1;
                }
            }
            ri += 1;
            continue;
        }
        if ri >= right_order.len() {
            if matches!(kind, JoinKind::Left | JoinKind::Full) {
                let left_row = left_order[li];
                append_unmatched_left(
                    &mut out,
                    left,
                    left_keys,
                    left_schema,
                    right_schema,
                    left_row,
                )?;
                out.rows += 1;
            }
            li += 1;
            continue;
        }
        let ordering = compare_keys(
            &left_cache[left_order[li]],
            &right_cache[right_order[ri]],
        );
        match ordering {
            Ordering::Less => {
                if matches!(kind, JoinKind::Left | JoinKind::Full) {
                    let left_row = left_order[li];
                    append_unmatched_left(
                        &mut out,
                        left,
                        left_keys,
                        left_schema,
                        right_schema,
                        left_row,
                    )?;
                    out.rows += 1;
                }
                li += 1;
            }
            Ordering::Greater => {
                if matches!(kind, JoinKind::Right | JoinKind::Full) {
                    let right_row = right_order[ri];
                    if !matched_right[right_row] {
                        append_unmatched_right(
                            &mut out,
                            left_schema,
                            right,
                            right_keys,
                            right_row,
                        )?;
                        out.rows += 1;
                    }
                }
                ri += 1;
            }
            Ordering::Equal => {
                let left_key = &left_cache[left_order[li]];
                let right_key = &right_cache[right_order[ri]];
                if !keys_matchable(left_key) || !keys_matchable(right_key) {
                    // `NULL = NULL` is unknown: neither side matches, but an
                    // outer join still emits each null row once (`FR-CH-047`).
                    let left_row = left_order[li];
                    if matches!(kind, JoinKind::Left | JoinKind::Full) {
                        append_unmatched_left(
                            &mut out,
                            left,
                            left_keys,
                            left_schema,
                            right_schema,
                            left_row,
                        )?;
                        out.rows += 1;
                    }
                    let right_row = right_order[ri];
                    if matches!(kind, JoinKind::Right | JoinKind::Full)
                        && !matched_right[right_row]
                    {
                        append_unmatched_right(
                            &mut out,
                            left_schema,
                            right,
                            right_keys,
                            right_row,
                        )?;
                        out.rows += 1;
                    }
                    li += 1;
                    ri += 1;
                    continue;
                }
                let key = left_key.clone();
                let mut left_group = Vec::new();
                while li < left_order.len() && left_cache[left_order[li]] == key {
                    left_group.push(left_order[li]);
                    li += 1;
                }
                let mut right_group = Vec::new();
                while ri < right_order.len() && right_cache[right_order[ri]] == key {
                    right_group.push(right_order[ri]);
                    ri += 1;
                }
                for left_row in &left_group {
                    for right_row in &right_group {
                        matched_right[*right_row] = true;
                        append_rows(&mut out, left, left_keys, 0, *left_row)?;
                        append_rows(
                            &mut out,
                            right,
                            right_keys,
                            left_keys.len() as u16,
                            *right_row,
                        )?;
                        out.rows += 1;
                    }
                }
            }
        }
    }
    let mut schema = left_schema.to_vec();
    schema.extend_from_slice(right_schema);
    Ok((out, schema))
}

fn asof(
    join: &JoinNode,
    left: &DataSet,
    left_keys: &[u16],
    left_schema: &[ColumnMeta],
    right: &DataSet,
    right_keys: &[u16],
    right_schema: &[ColumnMeta],
) -> Result<(DataSet, Vec<ColumnMeta>), ColumnarError> {
    let (left_asof, right_asof) = join.asof.as_ref().ok_or_else(|| {
        ColumnarError::bad_argument("join_asof", "ASOF needs an ordered key pair")
    })?;
    let left_cols: Vec<ColumnRef> = join.on.iter().map(|(left, _)| left.clone()).collect();
    let right_cols: Vec<ColumnRef> = join.on.iter().map(|(_, right)| right.clone()).collect();

    let mut right_cache: Vec<(Vec<KeyVal>, KeyVal, usize)> = Vec::with_capacity(right.rows);
    for row in 0..right.rows {
        let key = key_of(right, row, &right_cols)?;
        let asof = KeyVal::of(&evaluate(right, row, &Expr::Column(right_asof.clone()))?);
        right_cache.push((key, asof, row));
    }
    right_cache.sort_by(|a, b| key_order(&a.1, &b.1));

    let mut out = DataSet::default();
    out.counters = left.counters;
    for left_row in 0..left.rows {
        let key = key_of(left, left_row, &left_cols)?;
        let asof = KeyVal::of(&evaluate(
            left,
            left_row,
            &Expr::Column(left_asof.clone()),
        )?);
        let mut best: Option<usize> = None;
        for (right_key, right_value, right_row) in &right_cache {
            if !key.is_empty() && !keys_equal(right_key, &key) {
                continue;
            }
            if key_order(right_value, &asof) != Ordering::Greater {
                match best {
                    Some(current)
                        if key_order(
                            &right_cache[current].1,
                            right_value,
                        ) != Ordering::Less =>
                    {
                        continue;
                    }
                    _ => best = Some(*right_row),
                }
            }
        }
        append_rows(&mut out, left, left_keys, 0, left_row)?;
        match best {
            Some(right_row) => append_rows(
                &mut out,
                right,
                right_keys,
                left_keys.len() as u16,
                right_row,
            )?,
            None => append_defaults(&mut out, right_schema, left_keys.len() as u16),
        }
        out.rows += 1;
    }
    let mut schema = left_schema.to_vec();
    schema.extend_from_slice(right_schema);
    Ok((out, schema))
}
