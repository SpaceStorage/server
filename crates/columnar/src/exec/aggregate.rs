//! Hash aggregation (`025` T143/T144/T145, FR-CH-009/107/108/109/110).
//!
//! One group table is built over the input rows, then the declared outputs,
//! `HAVING` and `GROUP BY … ROLLUP/CUBE/TOTALS` produce the result rows. The
//! accumulators are mergeable: input is accumulated in bounded chunks whose
//! partial states merge into the running table, and when the table crosses the
//! declared memory budget the partial states spill to disk and are merged back
//! on finish. Every spill file is removed on success, error and cancellation.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};

use spacestorage_query::capability::ColumnMeta;
use spacestorage_query::columnar_ir::ColumnarTableInfo;
use spacestorage_query::relational::{
    AggregateCall, AggregateNode, BinaryOp, Expr, GroupSets, LiteralValue, UnaryOp,
};
use spacestorage_types::ValueDomain;

use crate::error::ColumnarError;

use super::{filter, DataSet, ReadContext};

/// Rows accumulated per partial batch before their states merge into the
/// running table (`T144`: two-stage partial-state merge).
const PARTIAL_BATCH_ROWS: usize = 4096;

/// Below this many rows the scoped-thread setup costs more than it saves, so
/// the statement accumulates on the calling (already blocking-pool) thread.
const PARALLEL_MIN_ROWS: usize = PARTIAL_BATCH_ROWS * 2;

/// Ceiling on the number of input partitions. The count is a function of the
/// row count alone, so the merge order (and therefore the result) does not
/// depend on how many CPUs happen to run the statement.
const MAX_AGG_PARTITIONS: usize = 8;

/// `T144`/FR-CH-108: how many contiguous input partitions this statement is
/// split into. One partial table per partition, merged in partition order, so
/// `any`/`anyLast` and the `argMin`/`argMax` tie rule stay identical to the
/// sequential result regardless of how many workers run.
fn partition_count(rows: usize) -> usize {
    if rows < PARALLEL_MIN_ROWS {
        return 1;
    }
    rows.div_ceil(PARTIAL_BATCH_ROWS).min(MAX_AGG_PARTITIONS)
}

/// Worker threads are capped by the machine and by the partition count, never
/// more than one per partition. A worker that owns several partitions produces
/// them in partition order, so the coordinator's merge order is fixed.
fn worker_count(partitions: usize) -> usize {
    let available = std::thread::available_parallelism()
        .map(|value| value.get())
        .unwrap_or(1);
    available.min(partitions).max(1)
}

/// A composite group-key literal. `LiteralValue` itself is only `PartialEq`
/// (floats), so equality and hashing go through [`LiteralValue::canonical_key`].
#[derive(Debug, Clone)]
struct CompositeKey(LiteralValue);

impl PartialEq for CompositeKey {
    fn eq(&self, other: &Self) -> bool {
        self.0.canonical_key() == other.0.canonical_key()
    }
}

impl Eq for CompositeKey {}

impl std::hash::Hash for CompositeKey {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.0.canonical_key().hash(state);
    }
}

/// A group key as a hashable value. Floating-point keys compare by bit pattern
/// so `NaN` is deterministic instead of silently equal to everything.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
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
    /// A composite (`Array`/`Tuple`/`Map`) group key, wrapped so its equality
    /// and hash follow the canonical key while the original literal survives for
    /// output (`T166`).
    Composite(CompositeKey),
    /// A SQL NULL group key: all NULLs share one group (`FR-CH-047`).
    Null,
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
            // `026`: a document literal is opaque; the canonical key is the
            // only correct identity, so it shares the composite bucket.
            | LiteralValue::Bson(_)
            | LiteralValue::AggregateState { .. } => {
                Self::Composite(CompositeKey(value.clone()))
            }
            LiteralValue::Null => Self::Null,
        }
    }

    fn to_value(&self) -> LiteralValue {
        match self {
            Self::UInt(value) => LiteralValue::UInt(*value),
            Self::Int(value) => LiteralValue::Int(*value),
            Self::Float(bits) => LiteralValue::Float(f64::from_bits(*bits)),
            Self::Str(value) => LiteralValue::String(value.clone()),
            Self::Fixed(value) => LiteralValue::FixedString(value.clone()),
            Self::Date(value) => LiteralValue::Date(*value),
            Self::DateTime(value) => LiteralValue::DateTime(*value),
            Self::UInt128(value) => LiteralValue::UInt128(*value),
            Self::Int128(value) => LiteralValue::Int128(*value),
            Self::UInt256(value) => LiteralValue::UInt256(*value),
            Self::Int256(value) => LiteralValue::Int256(*value),
            Self::Float32(bits) => LiteralValue::Float32(f32::from_bits(*bits)),
            Self::Bool(value) => LiteralValue::Bool(*value),
            Self::Uuid(value) => LiteralValue::Uuid(*value),
            Self::Ipv4(value) => LiteralValue::Ipv4(*value),
            Self::Ipv6(value) => LiteralValue::Ipv6(*value),
            Self::Date32(value) => LiteralValue::Date32(*value),
            Self::DateTime64(ticks, precision) => LiteralValue::DateTime64 {
                ticks: *ticks,
                precision: *precision,
            },
            Self::Decimal(value) => LiteralValue::Decimal(*value),
            Self::Enum(value, name) => LiteralValue::Enum {
                value: *value,
                name: name.clone(),
            },
            Self::Geo(bytes) => LiteralValue::FixedString(bytes.clone()),
            Self::Composite(key) => key.0.clone(),
            Self::Null => LiteralValue::Null,
        }
    }

    fn bytes(&self) -> u64 {
        match self {
            Self::Str(value) => 24 + value.len() as u64,
            Self::Fixed(value) => 24 + value.len() as u64,
            _ => 24,
        }
    }
}

#[derive(Debug, Clone)]
enum Numeric {
    UInt(u128),
    Int(i128),
    Float(f64),
}

impl Numeric {
    fn add(&mut self, value: &LiteralValue) -> Result<(), ColumnarError> {
        match (&*self, value) {
            (Self::UInt(0), LiteralValue::Int(value)) => {
                *self = Self::Int(i128::from(*value));
                return Ok(());
            }
            (Self::Int(0), LiteralValue::UInt(value)) => {
                *self = Self::Int(i128::from(*value));
                return Ok(());
            }
            _ => {}
        }
        match (self, value) {
            (Self::UInt(total), LiteralValue::UInt(value)) => {
                *total += u128::from(*value);
                Ok(())
            }
            (Self::Int(total), LiteralValue::Int(value)) => {
                *total += i128::from(*value);
                Ok(())
            }
            (Self::Float(total), LiteralValue::Float(value)) => {
                *total += *value;
                Ok(())
            }
            (_, LiteralValue::Int(_)) => Err(ColumnarError::type_mismatch(
                "aggregate_sum",
                "sum() does not mix signed and unsigned values",
            )),
            (_, LiteralValue::UInt(_)) => Err(ColumnarError::type_mismatch(
                "aggregate_sum",
                "sum() does not mix signed and unsigned values",
            )),
            (_, other) => Err(ColumnarError::type_mismatch(
                "aggregate_sum",
                format!("sum() cannot add {other:?}"),
            )),
        }
    }

    fn value(&self) -> LiteralValue {
        match self {
            Self::UInt(total) => match u64::try_from(*total) {
                Ok(value) => LiteralValue::UInt(value),
                Err(_) => LiteralValue::Float(*total as f64),
            },
            Self::Int(total) => match i64::try_from(*total) {
                Ok(value) => LiteralValue::Int(value),
                Err(_) => LiteralValue::Float(*total as f64),
            },
            Self::Float(total) => LiteralValue::Float(*total),
        }
    }
}

fn numeric_of(value: &LiteralValue) -> Option<Numeric> {
    match value {
        LiteralValue::UInt(value) => Some(Numeric::UInt(u128::from(*value))),
        LiteralValue::Int(value) => Some(Numeric::Int(i128::from(*value))),
        LiteralValue::Float(value) => Some(Numeric::Float(*value)),
        _ => None,
    }
}

#[derive(Debug, Clone)]
enum Acc {
    Count(u64),
    Sum(Numeric),
    Avg { sum: f64, count: u64 },
    Extreme { value: Option<LiteralValue>, max: bool },
    Any { value: Option<LiteralValue>, last: bool },
    Uniq(HashSet<KeyVal>),
    Arg {
        best: Option<LiteralValue>,
        value: Option<LiteralValue>,
        max: bool,
    },
    Quantile {
        level: f64,
        values: Vec<f64>,
    },
    Moments {
        n: f64,
        mean: f64,
        m2: f64,
        /// `varSamp`/`stddevSamp` divide by `n - 1`.
        sample: bool,
    },
    /// `covarPop`/`covarSamp`/`corr` over two numeric arguments.
    Covariance {
        n: f64,
        mean_x: f64,
        mean_y: f64,
        m2_x: f64,
        m2_y: f64,
        c_xy: f64,
        sample: bool,
        corr: bool,
    },
    /// `groupArray([N])(x)` (`T143`): the collected values, in input order,
    /// capped at the optional parameter.
    GroupArray {
        values: Vec<LiteralValue>,
        limit: Option<usize>,
    },
    /// `groupUniqArray(x)`: collected distinct values in first-seen order.
    GroupUniqArray {
        values: Vec<LiteralValue>,
        seen: HashSet<KeyVal>,
    },
}

#[derive(Debug, Clone)]
struct AggState {
    acc: Acc,
    /// Canonical base function (`count`, `sum`, …) used to label a produced
    /// state and to reject a mismatched input state by name.
    base: String,
    /// `DISTINCT` arguments already fed into this group's accumulator.
    seen: Option<HashSet<KeyVal>>,
    /// `-Merge` / `finalizeAggregation`: each input argument is an aggregate
    /// state (or a `SimpleAggregateFunction` value) to merge, not a raw value.
    merge: bool,
    /// `T180`: emit this accumulator's state literal instead of the finished
    /// value. The distributed coordinator sets it on every shard-side aggregate
    /// so the two-stage merge ships states, not already-lost values.
    output_state: bool,
}

impl AggState {
    fn new(function: &str, call: &AggregateCall) -> Result<Self, ColumnarError> {
        let (base, _, _, _, merge) = split_combinator(function);
        let acc = match base {
            "count" => Acc::Count(0),
            "sum" => Acc::Sum(Numeric::UInt(0)),
            "avg" => Acc::Avg { sum: 0.0, count: 0 },
            "min" => Acc::Extreme {
                value: None,
                max: false,
            },
            "max" => Acc::Extreme {
                value: None,
                max: true,
            },
            "any" => Acc::Any {
                value: None,
                last: false,
            },
            "anyLast" => Acc::Any {
                value: None,
                last: true,
            },
            "uniq" | "uniqExact" => Acc::Uniq(HashSet::new()),
            "argMin" => Acc::Arg {
                best: None,
                value: None,
                max: false,
            },
            "argMax" => Acc::Arg {
                best: None,
                value: None,
                max: true,
            },
            "quantile" | "quantileExact" | "quantileExactLow" | "quantileExactHigh" => Acc::Quantile {
                level: 0.5,
                values: Vec::new(),
            },
            "median" => Acc::Quantile {
                level: 0.5,
                values: Vec::new(),
            },
            "stddevPop" | "varPop" | "stddevSamp" | "varSamp" => Acc::Moments {
                n: 0.0,
                mean: 0.0,
                m2: 0.0,
                sample: matches!(base, "stddevSamp" | "varSamp"),
            },
            "covarPop" | "covarSamp" | "corr" => Acc::Covariance {
                n: 0.0,
                mean_x: 0.0,
                mean_y: 0.0,
                m2_x: 0.0,
                m2_y: 0.0,
                c_xy: 0.0,
                sample: matches!(base, "covarSamp"),
                corr: matches!(base, "corr"),
            },
            "groupArray" => Acc::GroupArray {
                values: Vec::new(),
                limit: call.limit.map(|limit| limit as usize),
            },
            "groupUniqArray" => Acc::GroupUniqArray {
                values: Vec::new(),
                seen: HashSet::new(),
            },
            other => {
                return Err(ColumnarError::refused(
                    48,
                    "aggregate",
                    format!("aggregate function {other} is not implemented"),
                ))
            }
        };
        Ok(Self {
            acc,
            base: base.to_string(),
            seen: if call.distinct {
                Some(HashSet::new())
            } else {
                None
            },
            merge,
            output_state: call.output_state,
        })
    }

    fn bytes(&self) -> u64 {
        let payload = match &self.acc {
            Acc::Count(_) => 8,
            Acc::Sum(_) | Acc::Avg { .. } => 16,
            Acc::Extreme { value, .. } | Acc::Any { value, .. } => value
                .as_ref()
                .map(super::literal_bytes)
                .unwrap_or(0),
            Acc::Uniq(values) => values.iter().map(KeyVal::bytes).sum(),
            Acc::Arg { best, value, .. } => {
                best.as_ref().map(super::literal_bytes).unwrap_or(0)
                    + value.as_ref().map(super::literal_bytes).unwrap_or(0)
            }
            Acc::Quantile { values, .. } => (values.len() as u64) * 8,
            Acc::Moments { .. } | Acc::Covariance { .. } => 48,
            Acc::GroupArray { values, .. } | Acc::GroupUniqArray { values, .. } => {
                values.iter().map(super::literal_bytes).sum()
            }
        };
        payload + self.seen.as_ref().map(|set| set.len() as u64 * 24).unwrap_or(0)
    }

    /// Feed one row. `args` are the evaluated value arguments and `condition`
    /// the optional `-If` predicate.
    fn feed(
        &mut self,
        args: &[LiteralValue],
        condition: Option<&LiteralValue>,
    ) -> Result<(), ColumnarError> {
        if let Some(condition) = condition {
            if !truthy(condition)? {
                return Ok(());
            }
        }
        // SQL aggregate semantics (`FR-CH-047/060`): `count(*)`/`count()`
        // count every row, but `count(col)` and every value aggregate skip a
        // NULL argument instead of inventing a zero.
        if args.iter().any(|value| matches!(value, LiteralValue::Null)) {
            let counts_rows = matches!(self.acc, Acc::Count(_)) && args.is_empty();
            if !counts_rows {
                return Ok(());
            }
        }
        // `-Merge`/`finalizeAggregation` (`T168`): the argument is a stored
        // state. Decode it with the base function and merge it; a state of a
        // different function is refused by name.
        if self.merge {
            let state = args.first().ok_or_else(|| {
                ColumnarError::bad_argument(
                    "aggregate_merge",
                    format!("{}Merge needs an aggregate-state argument", self.base),
                )
            })?;
            self.merge_state_literal(state)?;
            return Ok(());
        }
        if let Some(seen) = self.seen.as_mut() {
            let key = args.first().map(KeyVal::of);
            if let Some(key) = key {
                if !seen.insert(key) {
                    return Ok(());
                }
            }
        }
        match &mut self.acc {
            Acc::Count(total) => *total = total.saturating_add(1),
            Acc::Sum(total) => {
                let value = args.first().ok_or_else(|| {
                    ColumnarError::bad_argument("aggregate_sum", "sum() needs one argument")
                })?;
                total.add(value)?;
            }
            Acc::Avg { sum, count } => {
                let value = args.first().ok_or_else(|| {
                    ColumnarError::bad_argument("aggregate_avg", "avg() needs one argument")
                })?;
                *sum += numeric_float(value, "avg")?;
                *count += 1;
            }
            Acc::Extreme { value, max } => {
                let candidate = args.first().ok_or_else(|| {
                    ColumnarError::bad_argument("aggregate_extreme", "min/max() need one argument")
                })?;
                let replace = match value {
                    None => true,
                    Some(current) => {
                        let ordering = compare_numbers(candidate, current)?;
                        if *max {
                            ordering == std::cmp::Ordering::Greater
                        } else {
                            ordering == std::cmp::Ordering::Less
                        }
                    }
                };
                if replace {
                    *value = Some(candidate.clone());
                }
            }
            Acc::Any { value, last } => {
                let candidate = args.first().ok_or_else(|| {
                    ColumnarError::bad_argument("aggregate_any", "any() needs one argument")
                })?;
                if value.is_none() || *last {
                    *value = Some(candidate.clone());
                }
            }
            Acc::Uniq(values) => {
                let value = args.first().ok_or_else(|| {
                    ColumnarError::bad_argument("aggregate_uniq", "uniq() needs one argument")
                })?;
                values.insert(KeyVal::of(value));
            }
            Acc::Arg { best, value, max } => {
                if args.len() != 2 {
                    return Err(ColumnarError::bad_argument(
                        "aggregate_arg",
                        "argMin/argMax() need two arguments",
                    ));
                }
                let replace = match best {
                    None => true,
                    Some(current) => {
                        let ordering = compare_numbers(&args[1], current)?;
                        if *max {
                            ordering != std::cmp::Ordering::Less
                        } else {
                            ordering == std::cmp::Ordering::Less
                        }
                    }
                };
                if replace {
                    *best = Some(args[1].clone());
                    *value = Some(args[0].clone());
                }
            }
            Acc::Quantile { values, .. } => {
                let value = args.first().ok_or_else(|| {
                    ColumnarError::bad_argument("aggregate_quantile", "quantile() needs one argument")
                })?;
                values.push(numeric_float(value, "quantile")?);
            }
            Acc::Moments { n, mean, m2, .. } => {
                let value = args.first().ok_or_else(|| {
                    ColumnarError::bad_argument("aggregate_moments", "varPop() needs one argument")
                })?;
                let value = numeric_float(value, "varPop")?;
                *n += 1.0;
                let delta = value - *mean;
                *mean += delta / *n;
                *m2 += delta * (value - *mean);
            }
            Acc::Covariance {
                n,
                mean_x,
                mean_y,
                m2_x,
                m2_y,
                c_xy,
                ..
            } => {
                if args.len() != 2 {
                    return Err(ColumnarError::bad_argument(
                        "aggregate_covariance",
                        "covar/corr need two arguments",
                    ));
                }
                let x = numeric_float(&args[0], "covar")?;
                let y = numeric_float(&args[1], "covar")?;
                *n += 1.0;
                let dx = x - *mean_x;
                *mean_x += dx / *n;
                let dy = y - *mean_y;
                *mean_y += dy / *n;
                *m2_x += dx * (x - *mean_x);
                *m2_y += dy * (y - *mean_y);
                *c_xy += dx * (y - *mean_y);
            }
            Acc::GroupArray { values, limit } => {
                if limit.map(|limit| values.len() >= limit).unwrap_or(false) {
                    return Ok(());
                }
                let value = args.first().ok_or_else(|| {
                    ColumnarError::bad_argument(
                        "aggregate_group_array",
                        "groupArray() needs one argument",
                    )
                })?;
                values.push(value.clone());
            }
            Acc::GroupUniqArray { values, seen } => {
                let value = args.first().ok_or_else(|| {
                    ColumnarError::bad_argument(
                        "aggregate_group_uniq_array",
                        "groupUniqArray() needs one argument",
                    )
                })?;
                if seen.insert(KeyVal::of(value)) {
                    values.push(value.clone());
                }
            }
        }
        Ok(())
    }

    /// Feed one array argument for an `-Array` combinator (`T143`). `count`
    /// counts elements; every other family feeds each element through the
    /// ordinary scalar path.
    fn feed_array(
        &mut self,
        items: &[LiteralValue],
        condition: Option<&LiteralValue>,
    ) -> Result<(), ColumnarError> {
        if let Some(condition) = condition {
            if !truthy(condition)? {
                return Ok(());
            }
        }
        if let Acc::Count(total) = &mut self.acc {
            *total = total.saturating_add(items.len() as u64);
            return Ok(());
        }
        for item in items {
            self.feed(std::slice::from_ref(item), None)?;
        }
        Ok(())
    }

    /// Merge a partial state produced elsewhere (two-stage / spilled).
    fn merge(&mut self, other: &AggState) -> Result<(), ColumnarError> {
        if let (Some(seen), Some(other_seen)) = (self.seen.as_mut(), other.seen.as_ref()) {
            for key in other_seen {
                seen.insert(key.clone());
            }
        }
        match (&mut self.acc, &other.acc) {
            (Acc::Count(total), Acc::Count(other)) => *total = total.saturating_add(*other),
            (Acc::Sum(total), Acc::Sum(other)) => {
                // The first partial state replaces an empty accumulator; assigning
                // it must not then add the same value a second time (`T168`).
                if let (Numeric::UInt(0), Numeric::Int(right)) = (&*total, other) {
                    *total = Numeric::Int(*right);
                } else if let (Numeric::UInt(0), Numeric::Float(right)) = (&*total, other) {
                    *total = Numeric::Float(*right);
                } else {
                    match (total, other) {
                        (Numeric::UInt(left), Numeric::UInt(right)) => *left += right,
                        (Numeric::Int(left), Numeric::Int(right)) => *left += right,
                        (Numeric::Float(left), Numeric::Float(right)) => *left += right,
                        (Numeric::Int(left), Numeric::UInt(right)) if *left == 0 => {
                            *left += i128::try_from(*right).unwrap_or(i128::MAX);
                        }
                        (Numeric::Int(_), Numeric::UInt(0)) => {}
                        _ => {
                            return Err(ColumnarError::type_mismatch(
                                "aggregate_sum",
                                "partial sum states have different domains",
                            ))
                        }
                    }
                }
            }
            (
                Acc::Avg { sum, count },
                Acc::Avg {
                    sum: other_sum,
                    count: other_count,
                },
            ) => {
                *sum += other_sum;
                *count = count.saturating_add(*other_count);
            }
            (Acc::Extreme { value, max }, Acc::Extreme { value: other, .. }) => {
                if let Some(candidate) = other {
                    let replace = match value {
                        None => true,
                        Some(current) => {
                            let ordering = compare_values(candidate, current)?;
                            if *max {
                                ordering == std::cmp::Ordering::Greater
                            } else {
                                ordering == std::cmp::Ordering::Less
                            }
                        }
                    };
                    if replace {
                        *value = Some(candidate.clone());
                    }
                }
            }
            (Acc::Any { value, last }, Acc::Any { value: other, .. }) => {
                if let Some(candidate) = other {
                    if value.is_none() || *last {
                        *value = Some(candidate.clone());
                    }
                }
            }
            (Acc::Uniq(values), Acc::Uniq(other)) => {
                for value in other {
                    values.insert(value.clone());
                }
            }
            (Acc::Arg { best, value, max }, Acc::Arg { best: other_best, value: other_value, .. }) => {
                if let Some(candidate) = other_best {
                    let replace = match best {
                        None => true,
                        Some(current) => {
                            let ordering = compare_values(candidate, current)?;
                            if *max {
                                ordering != std::cmp::Ordering::Less
                            } else {
                                ordering == std::cmp::Ordering::Less
                            }
                        }
                    };
                    if replace {
                        *best = Some(candidate.clone());
                        *value = other_value.clone();
                    }
                }
            }
            (
                Acc::Quantile { values, .. },
                Acc::Quantile {
                    values: other_values, ..
                },
            ) => values.extend_from_slice(other_values),
            (
                Acc::Moments { n, mean, m2, sample },
                Acc::Moments {
                    n: other_n,
                    mean: other_mean,
                    m2: other_m2,
                    ..
                },
            ) => {
                if *other_n == 0.0 {
                } else if *n == 0.0 {
                    *n = *other_n;
                    *mean = *other_mean;
                    *m2 = *other_m2;
                } else {
                    let total = *n + *other_n;
                    let delta = *other_mean - *mean;
                    *mean += delta * (*other_n / total);
                    *m2 += *other_m2 + delta * delta * (*n * *other_n / total);
                    *n = total;
                }
            }
            (
                Acc::GroupArray { values, limit },
                Acc::GroupArray {
                    values: other_values,
                    ..
                },
            ) => {
                for value in other_values {
                    if limit.map(|limit| values.len() >= limit).unwrap_or(false) {
                        break;
                    }
                    values.push(value.clone());
                }
            }
            (
                Acc::GroupUniqArray { values, seen },
                Acc::GroupUniqArray {
                    values: other_values,
                    ..
                },
            ) => {
                for value in other_values {
                    if seen.insert(KeyVal::of(value)) {
                        values.push(value.clone());
                    }
                }
            }
            (
                Acc::Covariance {
                    n,
                    mean_x,
                    mean_y,
                    m2_x,
                    m2_y,
                    c_xy,
                    ..
                },
                Acc::Covariance {
                    n: other_n,
                    mean_x: other_mean_x,
                    mean_y: other_mean_y,
                    m2_x: other_m2_x,
                    m2_y: other_m2_y,
                    c_xy: other_c_xy,
                    ..
                },
            ) => {
                if *other_n != 0.0 {
                    if *n == 0.0 {
                        *n = *other_n;
                        *mean_x = *other_mean_x;
                        *mean_y = *other_mean_y;
                        *m2_x = *other_m2_x;
                        *m2_y = *other_m2_y;
                        *c_xy = *other_c_xy;
                    } else {
                        let total = *n + *other_n;
                        let delta_x = *other_mean_x - *mean_x;
                        let delta_y = *other_mean_y - *mean_y;
                        let scale = *n * *other_n / total;
                        *mean_x += delta_x * (*other_n / total);
                        *mean_y += delta_y * (*other_n / total);
                        *m2_x += *other_m2_x + delta_x * delta_x * scale;
                        *m2_y += *other_m2_y + delta_y * delta_y * scale;
                        *c_xy += *other_c_xy + delta_x * delta_y * scale;
                        *n = total;
                    }
                }
            }
            _ => {
                return Err(ColumnarError::bad_argument(
                    "aggregate_merge",
                    "partial states have different aggregate functions",
                ))
            }
        }
        Ok(())
    }

    /// Merge one stored aggregate state into this accumulator (`T168`).
    fn merge_state_literal(&mut self, state: &LiteralValue) -> Result<(), ColumnarError> {
        match state {
            LiteralValue::AggregateState {
                function,
                version,
                values,
            } => {
                if !function.eq_ignore_ascii_case(&self.base) {
                    return Err(ColumnarError::refused(
                        48,
                        "aggregate_merge",
                        format!(
                            "{}Merge cannot read a {function} state",
                            self.base
                        ),
                    ));
                }
                if *version != spacestorage_types::AGGREGATE_STATE_CODEC_VERSION {
                    return Err(ColumnarError::refused(
                        48,
                        "aggregate_merge",
                        format!(
                            "aggregate state {} has unsupported codec version {version}",
                            self.base
                        ),
                    ));
                }
                let call = AggregateCall {
                    function: self.base.clone(),
                    args: Vec::new(),
                    distinct: false,
                    alias: None,
                    limit: None,
                    output_state: false,
                };
                let partial = state_from_literals(&call, values)?;
                self.merge(&partial)
            }
            other => {
                // A `SimpleAggregateFunction` column stores the plain value;
                // feed it through the ordinary accumulator path.
                let merge = self.merge;
                self.merge = false;
                let result = self.feed(std::slice::from_ref(other), None);
                self.merge = merge;
                result
            }
        }
    }

    fn finish(&self) -> Result<LiteralValue, ColumnarError> {
        match &self.acc {
            Acc::Count(total) => Ok(LiteralValue::UInt(*total)),
            Acc::Sum(total) => Ok(total.value()),
            Acc::Avg { sum, count } => {
                if *count == 0 {
                    Ok(LiteralValue::Float(f64::NAN))
                } else {
                    Ok(LiteralValue::Float(*sum / *count as f64))
                }
            }
            Acc::Extreme { value, .. } | Acc::Any { value, .. } => value
                .clone()
                .ok_or_else(|| ColumnarError::bad_argument("aggregate_empty", "no value")),
            Acc::Uniq(values) => Ok(LiteralValue::UInt(values.len() as u64)),
            Acc::Arg { value, .. } => value
                .clone()
                .ok_or_else(|| ColumnarError::bad_argument("aggregate_empty", "no value")),
            Acc::Quantile { level, values } => {
                if values.is_empty() {
                    return Ok(LiteralValue::Float(f64::NAN));
                }
                let mut sorted = values.clone();
                sorted.sort_by(f64::total_cmp);
                let position = (*level).clamp(0.0, 1.0) * (sorted.len() - 1) as f64;
                let low = position.floor() as usize;
                let high = position.ceil() as usize;
                let value = if low == high {
                    sorted[low]
                } else {
                    let weight = position - low as f64;
                    sorted[low] * (1.0 - weight) + sorted[high] * weight
                };
                Ok(LiteralValue::Float(value))
            }
            Acc::Moments { n, m2, sample, .. } => {
                let denominator = if *sample { (*n - 1.0).max(0.0) } else { *n };
                if *n == 0.0 || (denominator == 0.0 && *sample) {
                    Ok(LiteralValue::Float(if *sample { f64::NAN } else { 0.0 }))
                } else {
                    Ok(LiteralValue::Float((m2 / denominator).max(0.0)))
                }
            }
            Acc::Covariance {
                n,
                m2_x,
                m2_y,
                c_xy,
                sample,
                corr,
                ..
            } => {
                if *corr {
                    let denominator = (m2_x * m2_y).sqrt();
                    Ok(LiteralValue::Float(if denominator == 0.0 {
                        f64::NAN
                    } else {
                        c_xy / denominator
                    }))
                } else {
                    let denominator = if *sample { (*n - 1.0).max(0.0) } else { *n };
                    Ok(LiteralValue::Float(if denominator == 0.0 {
                        f64::NAN
                    } else {
                        c_xy / denominator
                    }))
                }
            }
            Acc::GroupArray { values, .. } => Ok(LiteralValue::Array(values.clone())),
            Acc::GroupUniqArray { values, .. } => Ok(LiteralValue::Array(values.clone())),
        }
    }

    /// The variance/standard-deviation finalisers share the `Moments` state; the
    /// function decides the square root. A `-State` call emits the stable
    /// aggregate-state literal instead of the finished value (`T168`).
    fn finish_for(&self, function: &str) -> Result<LiteralValue, ColumnarError> {
        if self.output_state {
            return Ok(self.state_literal());
        }
        let (base, _, _, state, _) = split_combinator(function);
        if state {
            return Ok(self.state_literal());
        }
        let value = self.finish()?;
        if base == "stddevPop" || base == "stddevSamp" {
            match value {
                LiteralValue::Float(value) => Ok(LiteralValue::Float(value.max(0.0).sqrt())),
                other => Ok(other),
            }
        } else {
            Ok(value)
        }
    }

    /// The versioned aggregate-state literal for this accumulator (`T168`).
    fn state_literal(&self) -> LiteralValue {
        LiteralValue::AggregateState {
            function: self.base.clone(),
            version: spacestorage_types::AGGREGATE_STATE_CODEC_VERSION,
            values: state_literals(self),
        }
    }
}

/// Split a canonical aggregate spelling into its base and combinators
/// (`T143`, `T168`). Returns `(base, -Array, -If, -State, -Merge)`.
pub(crate) fn split_combinator(function: &str) -> (&str, bool, bool, bool, bool) {
    let (without_state, state, merge) = if let Some(rest) = function.strip_suffix("State") {
        (rest, true, false)
    } else if let Some(rest) = function.strip_suffix("Merge") {
        (rest, false, true)
    } else {
        (function, false, false)
    };
    let (base, array, conditional) = split_if_array(without_state);
    (base, array, conditional, state, merge)
}

fn split_if_array(function: &str) -> (&str, bool, bool) {
    if let Some(without_if) = function.strip_suffix("If") {
        if without_if == "groupArray" {
            return (without_if, false, true);
        }
        if let Some(base) = without_if.strip_suffix("Array") {
            if is_base_aggregate(base) {
                return (base, true, true);
            }
        }
        if is_base_aggregate(without_if) {
            return (without_if, false, true);
        }
    }
    if let Some(base) = function.strip_suffix("Array") {
        if is_base_aggregate(base) {
            return (base, true, false);
        }
    }
    (function, false, false)
}

fn is_base_aggregate(name: &str) -> bool {
    spacestorage_query::functions::aggregate_base(name).is_some()
}

fn is_comparison(op: BinaryOp) -> bool {
    matches!(
        op,
        BinaryOp::Eq | BinaryOp::NotEq | BinaryOp::Lt | BinaryOp::LtEq | BinaryOp::Gt | BinaryOp::GtEq
    )
}

fn truthy(value: &LiteralValue) -> Result<bool, ColumnarError> {
    match value {
        LiteralValue::UInt(0) => Ok(false),
        LiteralValue::UInt(_) => Ok(true),
        other => Err(ColumnarError::type_mismatch(
            "aggregate_condition",
            format!("{other:?} is not a boolean"),
        )),
    }
}

fn numeric_float(value: &LiteralValue, what: &str) -> Result<f64, ColumnarError> {
    match value {
        LiteralValue::UInt(value) => Ok(*value as f64),
        LiteralValue::Int(value) => Ok(*value as f64),
        LiteralValue::Float(value) => Ok(*value),
        other => Err(ColumnarError::refused(
            53,
            "aggregate",
            format!("{what}: {other:?} is not numeric"),
        )),
    }
}

/// Numeric comparison across signed/unsigned/float values. The aggregate
/// evaluator owns its coercions; the row predicate path keeps refusing them.
fn compare_numbers(left: &LiteralValue, right: &LiteralValue) -> Result<std::cmp::Ordering, ColumnarError> {
    match (left, right) {
        (LiteralValue::Float(_), _) | (_, LiteralValue::Float(_)) => Ok(numeric_float(left, "compare")?
            .total_cmp(&numeric_float(right, "compare")?)),
        (LiteralValue::UInt(left), LiteralValue::UInt(right)) => Ok(left.cmp(right)),
        (LiteralValue::Int(left), LiteralValue::Int(right)) => Ok(left.cmp(right)),
        (LiteralValue::UInt(left), LiteralValue::Int(right)) => {
            if *right < 0 {
                Ok(std::cmp::Ordering::Greater)
            } else {
                Ok(left.cmp(&(*right as u64)))
            }
        }
        (LiteralValue::Int(left), LiteralValue::UInt(right)) => {
            if *left < 0 {
                Ok(std::cmp::Ordering::Less)
            } else {
                Ok((*left as u64).cmp(right))
            }
        }
        _ => compare_values(left, right),
    }
}

fn compare_values(left: &LiteralValue, right: &LiteralValue) -> Result<std::cmp::Ordering, ColumnarError> {
    match compare_numbers(left, right) {
        Ok(ordering) => Ok(ordering),
        Err(_) => filter::compare_values(left, right),
    }
}

/// Evaluate a row-level expression (a group key or an aggregate argument).
fn row_value(data: &DataSet, row: usize, expr: &Expr) -> Result<LiteralValue, ColumnarError> {
    match expr {
        Expr::Literal(value) => Ok(value.clone()),
        Expr::Column(_) => filter::evaluate(data, row, expr),
        Expr::Call { .. } => filter::evaluate(data, row, expr),
        Expr::GroupKey(_) | Expr::AggregateRef(_) | Expr::WindowRef(_) => {
            Err(ColumnarError::bad_argument(
                "aggregate_row_ref",
                "a group or window reference cannot be a group key or argument",
            ))
        }
        Expr::ScalarSubquery(_) | Expr::Exists { .. } => Err(ColumnarError::bad_argument(
            "aggregate_subquery",
            "an uncorrelated subquery must be substituted before execution",
        )),
        Expr::Cast {
            expr,
            domain,
            mode,
        } => {
            let value = row_value(data, row, expr)?;
            filter::apply_cast(value, domain, *mode)
        }
        Expr::Unary { op, expr } => match op {
            UnaryOp::Not => Ok(bool_value(!truthy(&row_value(data, row, expr)?)?)),
            UnaryOp::Neg => match row_value(data, row, expr)? {
                LiteralValue::Int(value) => value
                    .checked_neg()
                    .map(LiteralValue::Int)
                    .ok_or_else(|| ColumnarError::bad_argument("aggregate_neg", "overflow")),
                LiteralValue::Float(value) => Ok(LiteralValue::Float(-value)),
                other => Err(ColumnarError::type_mismatch(
                    "aggregate_neg",
                    format!("{other:?}"),
                )),
            },
        },
        Expr::Binary { op, left, right } => match op {
            BinaryOp::And => Ok(bool_value(
                truthy(&row_value(data, row, left)?)? && truthy(&row_value(data, row, right)?)?,
            )),
            BinaryOp::Or => Ok(bool_value(
                truthy(&row_value(data, row, left)?)? || truthy(&row_value(data, row, right)?)?,
            )),
            _ => {
                let left = row_value(data, row, left)?;
                let right = row_value(data, row, right)?;
                arithmetic(*op, &left, &right)
            }
        },
        Expr::Between {
            expr,
            low,
            high,
            negated,
        } => {
            let value = row_value(data, row, expr)?;
            let low = row_value(data, row, low)?;
            let high = row_value(data, row, high)?;
            let inside = compare_numbers(&value, &low)? != std::cmp::Ordering::Less
                && compare_numbers(&value, &high)? != std::cmp::Ordering::Greater;
            Ok(bool_value(inside != *negated))
        }
        Expr::InList {
            expr,
            list,
            negated,
        } => {
            let value = row_value(data, row, expr)?;
            let mut found = false;
            for candidate in list {
                if compare_numbers(&value, &row_value(data, row, candidate)?)?
                    == std::cmp::Ordering::Equal
                {
                    found = true;
                    break;
                }
            }
            Ok(bool_value(found != *negated))
        }
    }
}

fn arithmetic(
    op: BinaryOp,
    left: &LiteralValue,
    right: &LiteralValue,
) -> Result<LiteralValue, ColumnarError> {
    if matches!(
        left,
        LiteralValue::String(_) | LiteralValue::FixedString(_) | LiteralValue::Date(_) | LiteralValue::DateTime(_)
    ) || matches!(
        right,
        LiteralValue::String(_) | LiteralValue::FixedString(_) | LiteralValue::Date(_) | LiteralValue::DateTime(_)
    ) {
        // Date/time and string comparisons still work; arithmetic does not.
        if is_comparison(op) {
            let ordering = compare_numbers(left, right)?;
            return Ok(bool_value(match op {
                BinaryOp::Eq => ordering == std::cmp::Ordering::Equal,
                BinaryOp::NotEq => ordering != std::cmp::Ordering::Equal,
                BinaryOp::Lt => ordering == std::cmp::Ordering::Less,
                BinaryOp::LtEq => ordering != std::cmp::Ordering::Greater,
                BinaryOp::Gt => ordering == std::cmp::Ordering::Greater,
                BinaryOp::GtEq => ordering != std::cmp::Ordering::Less,
                _ => false,
            }));
        }
        return Err(ColumnarError::type_mismatch(
            "aggregate_arithmetic",
            format!("cannot compute {left:?} {op:?} {right:?}"),
        ));
    }
    if is_comparison(op) {
        let ordering = compare_numbers(left, right)?;
        return Ok(bool_value(match op {
            BinaryOp::Eq => ordering == std::cmp::Ordering::Equal,
            BinaryOp::NotEq => ordering != std::cmp::Ordering::Equal,
            BinaryOp::Lt => ordering == std::cmp::Ordering::Less,
            BinaryOp::LtEq => ordering != std::cmp::Ordering::Greater,
            BinaryOp::Gt => ordering == std::cmp::Ordering::Greater,
            BinaryOp::GtEq => ordering != std::cmp::Ordering::Less,
            _ => unreachable!("comparison"),
        }));
    }
    let float = matches!(left, LiteralValue::Float(_)) || matches!(right, LiteralValue::Float(_));
    if float || op == BinaryOp::Div {
        let left = numeric_float(left, "arithmetic")?;
        let right = numeric_float(right, "arithmetic")?;
        let value = match op {
            BinaryOp::Add => left + right,
            BinaryOp::Sub => left - right,
            BinaryOp::Mul => left * right,
            BinaryOp::Div => {
                if right == 0.0 {
                    return Err(ColumnarError::bad_argument(
                        "aggregate_division",
                        "division by zero",
                    ));
                }
                left / right
            }
            BinaryOp::Mod => {
                if right == 0.0 {
                    return Err(ColumnarError::bad_argument(
                        "aggregate_division",
                        "division by zero",
                    ));
                }
                left % right
            }
            _ => unreachable!("arithmetic"),
        };
        return Ok(LiteralValue::Float(value));
    }
    match (left, right) {
        (LiteralValue::UInt(left), LiteralValue::UInt(right)) => {
            let value = match op {
                BinaryOp::Add => left.checked_add(*right),
                BinaryOp::Sub => left.checked_sub(*right),
                BinaryOp::Mul => left.checked_mul(*right),
                BinaryOp::Mod => {
                    if *right == 0 {
                        None
                    } else {
                        Some(left % right)
                    }
                }
                _ => None,
            }
            .ok_or_else(|| ColumnarError::bad_argument("aggregate_overflow", "integer overflow"))?;
            Ok(LiteralValue::UInt(value))
        }
        (LiteralValue::Int(left), LiteralValue::Int(right)) => {
            let value = match op {
                BinaryOp::Add => left.checked_add(*right),
                BinaryOp::Sub => left.checked_sub(*right),
                BinaryOp::Mul => left.checked_mul(*right),
                BinaryOp::Mod => {
                    if *right == 0 {
                        None
                    } else {
                        Some(left % right)
                    }
                }
                _ => None,
            }
            .ok_or_else(|| ColumnarError::bad_argument("aggregate_overflow", "integer overflow"))?;
            Ok(LiteralValue::Int(value))
        }
        (LiteralValue::Int(left), LiteralValue::UInt(right)) => {
            let right = i64::try_from(*right)
                .map_err(|_| ColumnarError::bad_argument("aggregate_overflow", "integer overflow"))?;
            let value = match op {
                BinaryOp::Add => left.checked_add(right),
                BinaryOp::Sub => left.checked_sub(right),
                BinaryOp::Mul => left.checked_mul(right),
                BinaryOp::Mod => {
                    if right == 0 {
                        None
                    } else {
                        Some(left % right)
                    }
                }
                _ => None,
            }
            .ok_or_else(|| ColumnarError::bad_argument("aggregate_overflow", "integer overflow"))?;
            Ok(LiteralValue::Int(value))
        }
        (LiteralValue::UInt(left), LiteralValue::Int(right)) => {
            let left = i64::try_from(*left)
                .map_err(|_| ColumnarError::bad_argument("aggregate_overflow", "integer overflow"))?;
            let value = match op {
                BinaryOp::Add => left.checked_add(*right),
                BinaryOp::Sub => left.checked_sub(*right),
                BinaryOp::Mul => left.checked_mul(*right),
                BinaryOp::Mod => {
                    if *right == 0 {
                        None
                    } else {
                        Some(left % right)
                    }
                }
                _ => None,
            }
            .ok_or_else(|| ColumnarError::bad_argument("aggregate_overflow", "integer overflow"))?;
            Ok(LiteralValue::Int(value))
        }
        _ => Err(ColumnarError::type_mismatch(
            "aggregate_arithmetic",
            format!("cannot compute {left:?} {op:?} {right:?}"),
        )),
    }
}

fn bool_value(value: bool) -> LiteralValue {
    LiteralValue::UInt(u64::from(value))
}

/// Evaluate an output/HAVING expression against one group's keys and finishes.
fn group_value(
    expr: &Expr,
    keys: &[LiteralValue],
    aggregates: &[LiteralValue],
) -> Result<LiteralValue, ColumnarError> {
    match expr {
        Expr::Literal(value) => Ok(value.clone()),
        Expr::GroupKey(position) => keys
            .get(*position as usize)
            .cloned()
            .ok_or_else(|| ColumnarError::bad_argument("aggregate_group_key", "missing group key")),
        Expr::AggregateRef(position) => aggregates.get(*position as usize).cloned().ok_or_else(
            || ColumnarError::bad_argument("aggregate_ref", "missing aggregate result"),
        ),
        Expr::WindowRef(_) => Err(ColumnarError::bad_argument(
            "aggregate_window_ref",
            "a window result is not an aggregate output",
        )),
        Expr::Call {
            function, args, ..
        } => {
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
                values.push(group_value(arg, keys, aggregates)?);
            }
            super::functions::evaluate(
                implementation,
                &values,
                &super::functions::EvalEnv::default(),
            )
        }
        Expr::Column(column) => Err(ColumnarError::bad_argument(
            "aggregate_output",
            format!("source column {} is not a group key", column.ordinal),
        )),
        Expr::ScalarSubquery(_) | Expr::Exists { .. } => Err(ColumnarError::bad_argument(
            "aggregate_subquery",
            "an uncorrelated subquery must be substituted before execution",
        )),
        Expr::Cast {
            expr,
            domain,
            mode,
        } => {
            let value = group_value(expr, keys, aggregates)?;
            filter::apply_cast(value, domain, *mode)
        }
        Expr::Unary { op, expr } => match op {
            UnaryOp::Not => Ok(bool_value(!truthy(&group_value(expr, keys, aggregates)?)?)),
            UnaryOp::Neg => match group_value(expr, keys, aggregates)? {
                LiteralValue::Int(value) => value
                    .checked_neg()
                    .map(LiteralValue::Int)
                    .ok_or_else(|| ColumnarError::bad_argument("aggregate_neg", "overflow")),
                LiteralValue::Float(value) => Ok(LiteralValue::Float(-value)),
                other => Err(ColumnarError::type_mismatch(
                    "aggregate_neg",
                    format!("{other:?}"),
                )),
            },
        },
        Expr::Binary { op, left, right } => match op {
            BinaryOp::And => Ok(bool_value(
                truthy(&group_value(left, keys, aggregates)?)?
                    && truthy(&group_value(right, keys, aggregates)?)?,
            )),
            BinaryOp::Or => Ok(bool_value(
                truthy(&group_value(left, keys, aggregates)?)?
                    || truthy(&group_value(right, keys, aggregates)?)?,
            )),
            _ => {
                let left = group_value(left, keys, aggregates)?;
                let right = group_value(right, keys, aggregates)?;
                arithmetic(*op, &left, &right)
            }
        },
        Expr::Between {
            expr,
            low,
            high,
            negated,
        } => {
            let value = group_value(expr, keys, aggregates)?;
            let low = group_value(low, keys, aggregates)?;
            let high = group_value(high, keys, aggregates)?;
            let inside = compare_numbers(&value, &low)? != std::cmp::Ordering::Less
                && compare_numbers(&value, &high)? != std::cmp::Ordering::Greater;
            Ok(bool_value(inside != *negated))
        }
        Expr::InList {
            expr,
            list,
            negated,
        } => {
            let value = group_value(expr, keys, aggregates)?;
            let mut found = false;
            for candidate in list {
                if compare_numbers(&value, &group_value(candidate, keys, aggregates)?)?
                    == std::cmp::Ordering::Equal
                {
                    found = true;
                    break;
                }
            }
            Ok(bool_value(found != *negated))
        }
    }
}

fn domain_of(value: &LiteralValue) -> ValueDomain {
    value.domain()
}

fn expr_domain(expr: &Expr, descriptor: &ColumnarTableInfo, keys: &[ValueDomain], aggs: &[ValueDomain]) -> ValueDomain {
    match expr {
        Expr::Literal(value) => domain_of(value),
        Expr::Column(column) => descriptor
            .columns
            .iter()
            .find(|candidate| candidate.ordinal == column.ordinal)
            .map(|column| column.domain.clone())
            .unwrap_or(ValueDomain::Utf8),
        Expr::GroupKey(position) => keys
            .get(*position as usize)
            .cloned()
            .unwrap_or(ValueDomain::Utf8),
        Expr::AggregateRef(position) => aggs
            .get(*position as usize)
            .cloned()
            .unwrap_or(ValueDomain::Utf8),
        Expr::Cast { domain, .. } => domain.clone(),
        Expr::Call { domain, .. } => domain.clone(),
        Expr::Unary { op: UnaryOp::Neg, expr } => expr_domain(expr, descriptor, keys, aggs),
        Expr::Unary { .. } => ValueDomain::Uint64,
        Expr::Binary { op, left, right } => {
            if is_comparison(*op) || matches!(op, BinaryOp::And | BinaryOp::Or) {
                return ValueDomain::Uint64;
            }
            let left = expr_domain(left, descriptor, keys, aggs);
            let right = expr_domain(right, descriptor, keys, aggs);
            if matches!(op, BinaryOp::Div)
                || matches!(left, ValueDomain::Float32 | ValueDomain::Float64)
                || matches!(right, ValueDomain::Float32 | ValueDomain::Float64)
            {
                ValueDomain::Float64
            } else if is_unsigned(&left) && is_unsigned(&right) {
                ValueDomain::Uint64
            } else {
                ValueDomain::Int64
            }
        }
        Expr::Between { .. } | Expr::InList { .. } => ValueDomain::Uint64,
        // `WindowRef` results live in a `WindowNode` output row, never in an
        // aggregate output; the window executor resolves its own domains.
        Expr::WindowRef(_) => ValueDomain::Uint64,
        Expr::ScalarSubquery(_) | Expr::Exists { .. } => ValueDomain::Uint64,
    }
}

fn is_unsigned(domain: &ValueDomain) -> bool {
    matches!(
        *domain.base_domain(),
        ValueDomain::Uint8 | ValueDomain::Uint16 | ValueDomain::Uint32 | ValueDomain::Uint64
    )
}

fn is_float(domain: &ValueDomain) -> bool {
    matches!(
        *domain.base_domain(),
        ValueDomain::Float32 | ValueDomain::Float64
    )
}

fn aggregate_domain(call: &AggregateCall, descriptor: &ColumnarTableInfo) -> ValueDomain {
    let (base, array, _, state, merge) = split_combinator(&call.function);
    let argument = call
        .args
        .first()
        .map(|expr| expr_domain(expr, descriptor, &[], &[]))
        .unwrap_or(ValueDomain::Uint64);
    // `-Merge`/`finalizeAggregation` consume a state and produce the finished
    // value domain; the state's declared function picks the result domain.
    if merge {
        return merged_result_domain(base, argument);
    }
    if base == "groupArray" && !state {
        return ValueDomain::Array {
            depth: argument.composite_depth().saturating_add(1),
            inner: Box::new(argument),
        };
    }
    let argument = if array { array_inner(&argument) } else { argument };
    // `-State` and a distributed shard's `output_state` produce
    // `AggregateFunction(base, …)`; `count` takes none.
    if state || call.output_state {
        let args = if base == "count" {
            Vec::new()
        } else {
            vec![argument]
        };
        return ValueDomain::AggregateFunction {
            function: base.to_string(),
            args,
        };
    }
    aggregate_result_domain(base, argument)
}

/// The finished value domain of a base aggregate over one argument domain.
fn aggregate_result_domain(base: &str, argument: ValueDomain) -> ValueDomain {
    if base == "groupArray" {
        return ValueDomain::Array {
            depth: argument.composite_depth().saturating_add(1),
            inner: Box::new(argument),
        };
    }
    match base {
        "count" | "uniq" | "uniqExact" => ValueDomain::Uint64,
        "sum" => {
            if is_float(&argument) {
                ValueDomain::Float64
            } else if is_unsigned(&argument) {
                ValueDomain::Uint64
            } else {
                ValueDomain::Int64
            }
        }
        "avg" | "quantile" | "median" | "quantileExact" | "quantileExactLow"
        | "quantileExactHigh" | "stddevPop" | "stddevSamp" | "varPop" | "varSamp"
        | "covarPop" | "covarSamp" | "corr" => ValueDomain::Float64,
        "groupUniqArray" => ValueDomain::Array {
            depth: argument.composite_depth().saturating_add(1),
            inner: Box::new(argument),
        },
        _ => argument,
    }
}

/// The value domain a `-Merge`/`finalizeAggregation` call produces, reading the
/// consumed state's declared function and argument (`T168`).
fn merged_result_domain(base: &str, argument: ValueDomain) -> ValueDomain {
    match argument {
        ValueDomain::AggregateFunction { function, args } => {
            let argument = if function.eq_ignore_ascii_case("count") {
                ValueDomain::Uint64
            } else {
                args.into_iter().next().unwrap_or(ValueDomain::Uint64)
            };
            aggregate_result_domain(&function, argument)
        }
        ValueDomain::SimpleAggregateFunction { function, arg } => {
            aggregate_result_domain(&function, *arg)
        }
        other => aggregate_result_domain(base, other),
    }
}


fn array_inner(domain: &ValueDomain) -> ValueDomain {
    match domain.base_domain() {
        ValueDomain::Array { inner, .. } => (**inner).clone(),
        other => other.clone(),
    }
}

fn output_name(node: &AggregateNode, expr: &Expr, alias: Option<&str>, position: usize) -> String {
    if let Some(alias) = alias {
        return alias.to_string();
    }
    match expr {
        Expr::GroupKey(index) => match node.group_by.get(*index as usize) {
            Some(Expr::Column(column)) if !column.name.is_empty() => column.name.clone(),
            _ => format!("group{index}"),
        },
        Expr::AggregateRef(index) => match node.aggregates.get(*index as usize) {
            Some(call) => call
                .alias
                .clone()
                .unwrap_or_else(|| call.function.clone()),
            None => format!("aggregate{index}"),
        },
        Expr::Column(column) if !column.name.is_empty() => column.name.clone(),
        _ => format!("column{position}"),
    }
}

/// A spill file record: group keys plus each aggregate's partial state as
/// literals. The format is an internal working set, never a wire format.
#[derive(serde::Serialize, serde::Deserialize)]
struct SpillRecord {
    keys: Vec<LiteralValue>,
    states: Vec<SpillState>,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct SpillState {
    values: Vec<LiteralValue>,
    seen: Vec<LiteralValue>,
}

/// Removes the spill working directory on every return path.
struct SpillDir {
    path: PathBuf,
    files: Vec<PathBuf>,
}

impl SpillDir {
    fn new(base: &Path) -> Result<Self, ColumnarError> {
        let path = base.join(format!("agg-spill-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&path).map_err(|error| {
            ColumnarError::Io(format!("aggregate_spill: spill directory: {error}"))
        })?;
        Ok(Self {
            path,
            files: Vec::new(),
        })
    }

    fn file(&mut self, index: usize) -> PathBuf {
        let file = self.path.join(format!("run-{index}.jsonl"));
        self.files.push(file.clone());
        file
    }
}

impl Drop for SpillDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn state_literals(state: &AggState) -> Vec<LiteralValue> {
    match &state.acc {
        Acc::Count(total) => vec![LiteralValue::UInt(*total)],
        Acc::Sum(value) => vec![value.value()],
        Acc::Avg { sum, count } => vec![
            LiteralValue::Float(*sum),
            LiteralValue::UInt(*count),
        ],
        Acc::Extreme { value, .. } | Acc::Any { value, .. } | Acc::Arg { value, .. } => value
            .clone()
            .map(|value| vec![value])
            .unwrap_or_default(),
        Acc::Uniq(values) => values.iter().map(KeyVal::to_value).collect(),
        Acc::Quantile { level, values } => {
            let mut out = vec![LiteralValue::Float(*level)];
            out.extend(values.iter().copied().map(LiteralValue::Float));
            out
        }
        Acc::Moments { n, mean, m2, .. } => vec![
            LiteralValue::Float(*n),
            LiteralValue::Float(*mean),
            LiteralValue::Float(*m2),
        ],
        Acc::Covariance {
            n,
            mean_x,
            mean_y,
            m2_x,
            m2_y,
            c_xy,
            ..
        } => vec![
            LiteralValue::Float(*n),
            LiteralValue::Float(*mean_x),
            LiteralValue::Float(*mean_y),
            LiteralValue::Float(*m2_x),
            LiteralValue::Float(*m2_y),
            LiteralValue::Float(*c_xy),
        ],
        Acc::GroupArray { values, .. } | Acc::GroupUniqArray { values, .. } => values.clone(),
    }
}

fn state_from_literals(call: &AggregateCall, literals: &[LiteralValue]) -> Result<AggState, ColumnarError> {
    let (base, _, _, _, _) = split_combinator(&call.function);
    let acc = match base {
        "count" => Acc::Count(match literals.first() {
            Some(LiteralValue::UInt(value)) => *value,
            _ => 0,
        }),
        "sum" => {
            let value = literals.first().cloned().unwrap_or(LiteralValue::UInt(0));
            Acc::Sum(numeric_of(&value).unwrap_or(Numeric::UInt(0)))
        }
        "avg" => Acc::Avg {
            sum: match literals.first() {
                Some(LiteralValue::Float(value)) => *value,
                _ => 0.0,
            },
            count: match literals.get(1) {
                Some(LiteralValue::UInt(value)) => *value,
                _ => 0,
            },
        },
        "min" | "max" => Acc::Extreme {
            value: literals.first().cloned(),
            max: base == "max",
        },
        "any" | "anyLast" => Acc::Any {
            value: literals.first().cloned(),
            last: base == "anyLast",
        },
        "uniq" | "uniqExact" => Acc::Uniq(literals.iter().map(KeyVal::of).collect()),
        "argMin" | "argMax" => Acc::Arg {
            best: literals.get(1).cloned(),
            value: literals.first().cloned(),
            max: base == "argMax",
        },
        "quantile" | "median" | "quantileExact" | "quantileExactLow" | "quantileExactHigh" => Acc::Quantile {
            level: match literals.first() {
                Some(LiteralValue::Float(value)) => *value,
                _ => 0.5,
            },
            values: literals
                .iter()
                .skip(1)
                .filter_map(|value| match value {
                    LiteralValue::Float(value) => Some(*value),
                    LiteralValue::UInt(value) => Some(*value as f64),
                    LiteralValue::Int(value) => Some(*value as f64),
                    _ => None,
                })
                .collect(),
        },
        "stddevPop" | "varPop" | "stddevSamp" | "varSamp" => Acc::Moments {
            n: float_at(literals, 0),
            mean: float_at(literals, 1),
            m2: float_at(literals, 2),
            sample: matches!(base, "stddevSamp" | "varSamp"),
        },
        "covarPop" | "covarSamp" | "corr" => Acc::Covariance {
            n: float_at(literals, 0),
            mean_x: float_at(literals, 1),
            mean_y: float_at(literals, 2),
            m2_x: float_at(literals, 3),
            m2_y: float_at(literals, 4),
            c_xy: float_at(literals, 5),
            sample: matches!(base, "covarSamp"),
            corr: matches!(base, "corr"),
        },
        "groupArray" => Acc::GroupArray {
            values: literals.to_vec(),
            limit: call.limit.map(|limit| limit as usize),
        },
        "groupUniqArray" => {
            let mut seen = HashSet::new();
            let values: Vec<_> = literals
                .iter()
                .filter(|value| seen.insert(KeyVal::of(value)))
                .cloned()
                .collect();
            Acc::GroupUniqArray { values, seen }
        }
        other => {
            return Err(ColumnarError::refused(
                48,
                "aggregate",
                format!("aggregate function {other} is not implemented"),
            ))
        }
    };
    Ok(AggState {
        acc,
        base: base.to_string(),
        seen: None,
        merge: false,
        output_state: false,
    })
}

/// Merge a column's stored values under `function` for `AggregatingMergeTree`
/// (`T168`). An `AggregateFunction` column holds versioned state literals and
/// keeps a state; a `SimpleAggregateFunction` column holds plain values and
/// produces the finished value. The argument is never reinterpreted: a state of
/// another function is refused by name.
pub(crate) fn merge_state_values(
    function: &str,
    values: &[&LiteralValue],
    keep_state: bool,
) -> Result<LiteralValue, ColumnarError> {
    let call = AggregateCall {
        function: function.to_string(),
        args: Vec::new(),
        distinct: false,
        alias: None,
        limit: None,
        output_state: false,
    };
    let mut state = AggState::new(function, &call)?;
    state.merge = true;
    for value in values {
        state.feed(std::slice::from_ref(*value), None)?;
    }
    if keep_state {
        Ok(state.state_literal())
    } else {
        state.finish_for(function)
    }
}

fn float_at(values: &[LiteralValue], index: usize) -> f64 {
    match values.get(index) {
        Some(LiteralValue::Float(value)) => *value,
        Some(LiteralValue::UInt(value)) => *value as f64,
        Some(LiteralValue::Int(value)) => *value as f64,
        _ => 0.0,
    }
}

fn estimate_group_bytes(keys: &[LiteralValue], states: &[AggState]) -> u64 {
    keys.iter().map(super::literal_bytes).sum::<u64>()
        + states.iter().map(AggState::bytes).sum::<u64>()
        + 48
}

/// The running group table. `bytes` is the accounted working set; crossing
/// `max_bytes` spills a run and clears the table.
struct Groups {
    map: HashMap<Vec<KeyVal>, Vec<AggState>>,
    bytes: u64,
}

impl Groups {
    fn new() -> Self {
        Self {
            map: HashMap::new(),
            bytes: 0,
        }
    }

    fn merge_row(
        &mut self,
        key: &[LiteralValue],
        states: Vec<AggState>,
    ) -> Result<(), ColumnarError> {
        let hashed: Vec<KeyVal> = key.iter().map(KeyVal::of).collect();
        match self.map.get_mut(&hashed) {
            Some(existing) => {
                for (left, right) in existing.iter_mut().zip(states.iter()) {
                    left.merge(right)?;
                }
            }
            None => {
                self.bytes += estimate_group_bytes(key, &states);
                self.map.insert(hashed, states);
            }
        }
        Ok(())
    }

    fn take(&mut self) -> Vec<(Vec<KeyVal>, Vec<AggState>)> {
        self.bytes = 0;
        std::mem::take(&mut self.map).into_iter().collect()
    }
}

/// Execute one aggregate node over `data`.
pub fn apply(
    ctx: &ReadContext<'_>,
    data: DataSet,
    node: &AggregateNode,
    max_bytes: u64,
) -> Result<(DataSet, Vec<ColumnMeta>), ColumnarError> {
    apply_with_descriptor(ctx, data, node, ctx.descriptor, max_bytes)
}

/// Aggregate over a joined/set-operated input whose column positions are
/// `0..N-1`. A synthetic descriptor maps each input schema column to the
/// position the executor keys it by, so domain inference and output naming keep
/// working without pretending the input is one table.
pub fn apply_with_schema(
    ctx: &ReadContext<'_>,
    data: DataSet,
    node: &AggregateNode,
    schema: &[ColumnMeta],
    max_bytes: u64,
) -> Result<(DataSet, Vec<ColumnMeta>), ColumnarError> {
    let descriptor = synthetic_descriptor(
        schema
            .iter()
            .map(|meta| (meta.name.clone(), meta.domain.clone()))
            .collect::<Vec<_>>()
            .as_slice(),
    );
    apply_with_descriptor(ctx, data, node, &descriptor, max_bytes)
}

/// A synthetic descriptor for an input whose columns are `0..N-1`. A joined or
/// distributed input has no single table descriptor; this maps each column to
/// the position the executor keys it by, so domain inference and output naming
/// keep working without pretending the input is one table.
fn synthetic_descriptor(schema: &[(String, ValueDomain)]) -> ColumnarTableInfo {
    let columns = schema
        .iter()
        .enumerate()
        .map(|(position, (name, domain))| spacestorage_query::columnar_ir::ColumnDef {
            name: name.clone(),
            ordinal: position as u16,
            domain: domain.clone(),
            nullable: false,
            default: None,
            comment: None,
            codec: None,
        })
        .collect();
    ColumnarTableInfo {
        table_id: uuid::Uuid::nil(),
        namespace: String::new(),
        database: String::new(),
        name: String::new(),
        engine: "MergeTree".into(),
        columns,
        order_by: Vec::new(),
        primary_key: Vec::new(),
        partition_by: spacestorage_query::columnar_ir::PartitionSpec::None,
        schema_version: 1,
        index_granularity: 1,
        settings: BTreeMap::new(),
        create_query: String::new(),
        sample_by: None,
        source: spacestorage_query::columnar_ir::TableSource::User {
            database: String::new(),
            table: String::new(),
        },
    }
}

/// One input partition's partial state (`T144`).
///
/// The two-stage protocol is the same whether the partition ran on this thread
/// or another one: a partition table whose spill runs are read back, in order,
/// before its in-memory remainder merges into the running table. A distributed
/// coordinator would send the same partial states; `crates/internode` has no
/// query fan-out RPC yet, so the cross-node leg stays deferred (see `tasks.md`
/// T144 remainder).
struct Partition {
    groups: Groups,
    spill: Option<SpillDir>,
    spill_runs: Vec<PathBuf>,
}

impl Partition {
    fn new() -> Self {
        Self {
            groups: Groups::new(),
            spill: None,
            spill_runs: Vec::new(),
        }
    }
    /// Spill this partition's running table when its declared slice of the
    /// budget is crossed. Files stay alive until the partition is merged.
    fn spill_if_needed(
        &mut self,
        budget: u64,
        node: &AggregateNode,
        spill_base: Option<&Path>,
    ) -> Result<(), ColumnarError> {
        if budget == 0 || self.groups.bytes <= budget {
            return Ok(());
        }
        if self.spill.is_none() {
            let base = spill_base.unwrap_or_else(|| Path::new("/tmp"));
            self.spill = Some(SpillDir::new(base)?);
        }
        let index = self.spill_runs.len();
        let file = self
            .spill
            .as_mut()
            .ok_or_else(|| ColumnarError::quota("aggregate", self.groups.bytes, budget))?
            .file(index);
        write_spill(&file, &mut self.groups, node)?;
        self.spill_runs.push(file);
        Ok(())
    }
}

/// Stage one: accumulate one contiguous row range into its own partial table.
fn accumulate_partition(
    data: &DataSet,
    node: &AggregateNode,
    cancel: &spacestorage_query::CancelToken,
    start: usize,
    end: usize,
    budget: u64,
    spill_base: Option<&Path>,
) -> Result<Partition, ColumnarError> {
    let mut partition = Partition::new();
    let mut row = start;
    while row < end {
        if cancel.is_cancelled() {
            return Err(ColumnarError::Cancelled);
        }
        let batch_end = (row + PARTIAL_BATCH_ROWS).min(end);
        let mut partial = Groups::new();
        for index in row..batch_end {
            let key = group_key(data, index, &node.group_by)?;
            let states = feed_row(data, index, node)?;
            partial.merge_row(&key, states)?;
        }
        for (key, states) in partial.take() {
            let key: Vec<LiteralValue> = key.iter().map(KeyVal::to_value).collect();
            partition.groups.merge_row(&key, states)?;
        }
        row = batch_end;
        partition.spill_if_needed(budget, node, spill_base)?;
    }
    Ok(partition)
}

/// Stage two: merge one partition's earlier spill runs, then its in-memory
/// remainder, into the running table. Order is preserved per partition, and
/// partitions are merged in input order, so order-sensitive accumulators keep
/// their sequential result.
fn merge_partition(
    groups: &mut Groups,
    mut partition: Partition,
    node: &AggregateNode,
) -> Result<(), ColumnarError> {
    for file in &partition.spill_runs {
        read_spill(file, groups, node)?;
    }
    for (key, states) in partition.groups.take() {
        let key: Vec<LiteralValue> = key.iter().map(KeyVal::to_value).collect();
        groups.merge_row(&key, states)?;
    }
    Ok(())
}

fn apply_with_descriptor(
    ctx: &ReadContext<'_>,
    data: DataSet,
    node: &AggregateNode,
    descriptor: &ColumnarTableInfo,
    max_bytes: u64,
) -> Result<(DataSet, Vec<ColumnMeta>), ColumnarError> {
    let mut spill_base: Option<PathBuf> = None;
    if !ctx.snapshot.dir.as_os_str().is_empty() {
        spill_base = Some(ctx.snapshot.dir.join("tmp"));
    }
    let spill_base = spill_base.as_deref();

    let partitions_n = partition_count(data.rows);
    // Each partition owns an equal slice of the running-table budget so the
    // whole stage-one fan-out stays inside the declared memory limit.
    let partition_budget = if max_bytes == 0 {
        0
    } else {
        (max_bytes / partitions_n as u64).max(1)
    };

    let partitions: Vec<Partition> = if partitions_n <= 1 {
        vec![accumulate_partition(
            &data,
            node,
            ctx.cancel,
            0,
            data.rows,
            partition_budget,
            spill_base,
        )?]
    } else {
        let chunk = data.rows.div_ceil(partitions_n);
        let ranges: Vec<(usize, usize)> = (0..partitions_n)
            .map(|partition| {
                let start = partition * chunk;
                (start, (start + chunk).min(data.rows))
            })
            .filter(|(start, end)| start < end)
            .collect();
        let workers = worker_count(ranges.len());
        let per_worker = ranges.len().div_ceil(workers);
        // The outer read path already owns a blocking-pool slot; scoped threads
        // give one aggregate node a bounded fan-out without a second pool. Each
        // worker returns its partitions in order, so the flattened vector is
        // the deterministic partition order regardless of thread scheduling.
        std::thread::scope(|scope| {
            let mut handles = Vec::with_capacity(workers);
            for group in ranges.chunks(per_worker) {
                let data = &data;
                let cancel = ctx.cancel;
                handles.push(scope.spawn(move || {
                    let mut partitions = Vec::with_capacity(group.len());
                    for &(start, end) in group {
                        partitions.push(accumulate_partition(
                            data,
                            node,
                            cancel,
                            start,
                            end,
                            partition_budget,
                            spill_base,
                        )?);
                    }
                    Ok::<_, ColumnarError>(partitions)
                }));
            }
            let mut partitions = Vec::with_capacity(ranges.len());
            for handle in handles {
                let owned = handle
                    .join()
                    .map_err(|_| ColumnarError::Io("aggregate worker panicked".into()))??;
                partitions.extend(owned);
            }
            Ok::<_, ColumnarError>(partitions)
        })?
    };

    let mut groups = Groups::new();
    let mut merge_spill: Option<SpillDir> = None;
    let mut merge_runs: Vec<PathBuf> = Vec::new();
    for partition in partitions {
        merge_partition(&mut groups, partition, node)?;
        if max_bytes > 0 && groups.bytes > max_bytes {
            if merge_spill.is_none() {
                let base = spill_base.unwrap_or_else(|| Path::new("/tmp"));
                merge_spill = Some(SpillDir::new(base)?);
            }
            let index = merge_runs.len();
            let file = merge_spill
                .as_mut()
                .ok_or_else(|| ColumnarError::quota("aggregate", groups.bytes, max_bytes))?
                .file(index);
            write_spill(&file, &mut groups, node)?;
            merge_runs.push(file);
        }
    }

    // Merge spilled runs back into the table before finalising.
    if !merge_runs.is_empty() {
        let mut merged = Groups::new();
        for file in &merge_runs {
            read_spill(file, &mut merged, node)?;
        }
        for (key, states) in groups.take() {
            let key: Vec<LiteralValue> = key.iter().map(KeyVal::to_value).collect();
            merged.merge_row(&key, states)?;
        }
        groups = merged;
    }

    emit(data, node, descriptor, &groups, ctx.cancel)
}

fn group_key(data: &DataSet, row: usize, exprs: &[Expr]) -> Result<Vec<LiteralValue>, ColumnarError> {
    exprs
        .iter()
        .map(|expr| row_value(data, row, expr))
        .collect()
}

fn feed_row(data: &DataSet, row: usize, node: &AggregateNode) -> Result<Vec<AggState>, ColumnarError> {
    let mut states = Vec::with_capacity(node.aggregates.len());
    for call in &node.aggregates {
        let (_, array, conditional, _, _) = split_combinator(&call.function);
        let (value_args, condition) = if conditional {
            let (condition, values) = call.args.split_last().ok_or_else(|| {
                ColumnarError::bad_argument("aggregate_if", "-If needs a condition argument")
            })?;
            let mut evaluated = Vec::with_capacity(values.len());
            for arg in values {
                evaluated.push(row_value(data, row, arg)?);
            }
            (evaluated, Some(row_value(data, row, condition)?))
        } else {
            let mut evaluated = Vec::with_capacity(call.args.len());
            for arg in &call.args {
                evaluated.push(row_value(data, row, arg)?);
            }
            (evaluated, None)
        };
        let mut state = AggState::new(&call.function, call)?;
        if array {
            let items = array_items(value_args.first(), &call.function)?;
            state.feed_array(&items, condition.as_ref())?;
        } else {
            state.feed(&value_args, condition.as_ref())?;
        }
        states.push(state);
    }
    Ok(states)
}

/// The element list of an `-Array` combinator argument. A SQL NULL is an empty
/// array; a non-array value is a named type error, never a scalar fallback.
fn array_items<'a>(
    value: Option<&'a LiteralValue>,
    function: &str,
) -> Result<&'a [LiteralValue], ColumnarError> {
    match value {
        Some(LiteralValue::Array(items)) => Ok(items),
        Some(LiteralValue::Null) | None => Ok(&[]),
        Some(other) => Err(ColumnarError::type_mismatch(
            "aggregate_array",
            format!("{function} needs an Array argument, got {other:?}"),
        )),
    }
}

fn write_spill(
    file: &Path,
    groups: &mut Groups,
    node: &AggregateNode,
) -> Result<(), ColumnarError> {
    use std::io::Write;
    let mut writer = std::fs::File::create(file)
        .map_err(|error| ColumnarError::Io(format!("aggregate_spill: {error}")))?;
    for (key, states) in groups.take() {
        let record = SpillRecord {
            keys: key.iter().map(KeyVal::to_value).collect(),
            states: states
                .iter()
                .map(|state| SpillState {
                    values: state_literals(state),
                    seen: state
                        .seen
                        .as_ref()
                        .map(|seen| seen.iter().map(KeyVal::to_value).collect())
                        .unwrap_or_default(),
                })
                .collect(),
        };
        serde_json::to_writer(&mut writer, &record)
            .map_err(|error| ColumnarError::Io(format!("aggregate_spill: {error}")))?;
        writer
            .write_all(b"\n")
            .map_err(|error| ColumnarError::Io(format!("aggregate_spill: {error}")))?;
    }
    let _ = node;
    Ok(())
}

fn read_spill(
    file: &Path,
    groups: &mut Groups,
    node: &AggregateNode,
) -> Result<(), ColumnarError> {
    use std::io::Read;
    let mut text = String::new();
    std::fs::File::open(file)
        .and_then(|mut handle| handle.read_to_string(&mut text))
        .map_err(|error| ColumnarError::Io(format!("aggregate_spill: {error}")))?;
    for line in text.lines() {
        if line.is_empty() {
            continue;
        }
        let record: SpillRecord = serde_json::from_str(line)
            .map_err(|error| ColumnarError::Io(format!("aggregate_spill: {error}")))?;
        let mut states = Vec::with_capacity(node.aggregates.len());
        for (call, spill_state) in node.aggregates.iter().zip(&record.states) {
            let mut state = state_from_literals(call, &spill_state.values)?;
            if !spill_state.seen.is_empty() {
                state.seen = Some(spill_state.seen.iter().map(KeyVal::of).collect());
            }
            states.push(state);
        }
        groups.merge_row(&record.keys, states)?;
    }
    Ok(())
}

fn emit(
    data: DataSet,
    node: &AggregateNode,
    descriptor: &ColumnarTableInfo,
    groups: &Groups,
    cancel: &spacestorage_query::CancelToken,
) -> Result<(DataSet, Vec<ColumnMeta>), ColumnarError> {
    let group_domains: Vec<ValueDomain> = node
        .group_by
        .iter()
        .map(|expr| expr_domain(expr, descriptor, &[], &[]))
        .collect();
    let aggregate_domains: Vec<ValueDomain> = node
        .aggregates
        .iter()
        .map(|call| aggregate_domain(call, descriptor))
        .collect();

    let base: Vec<(Vec<KeyVal>, Vec<AggState>)> = groups
        .map
        .iter()
        .map(|(key, states)| (key.clone(), states.clone()))
        .collect();
    let defaults: Vec<LiteralValue> = group_domains.iter().map(default_value).collect();
    let sets = grouping_sets(node)?;

    let mut rows: Vec<(Vec<LiteralValue>, Vec<LiteralValue>)> = Vec::new();
    for subset in &sets {
        if cancel.is_cancelled() {
            return Err(ColumnarError::Cancelled);
        }
        let mut merged: HashMap<Vec<KeyVal>, Vec<AggState>> = HashMap::new();
        for (key, states) in &base {
            let sub: Vec<KeyVal> = subset.iter().map(|position| key[*position].clone()).collect();
            match merged.get_mut(&sub) {
                Some(existing) => {
                    for (left, right) in existing.iter_mut().zip(states.iter()) {
                        left.merge(right)?;
                    }
                }
                None => {
                    merged.insert(sub, states.clone());
                }
            }
        }
        let mut entries: Vec<(Vec<KeyVal>, Vec<AggState>)> = merged.into_iter().collect();
        entries.sort_by(|left, right| {
            for (a, b) in left.0.iter().zip(right.0.iter()) {
                let ordering = compare_key(a, b);
                if ordering != std::cmp::Ordering::Equal {
                    return ordering;
                }
            }
            std::cmp::Ordering::Equal
        });
        for (sub, states) in entries {
            let mut keys = defaults.clone();
            for (position, index) in subset.iter().enumerate() {
                keys[*index] = sub[position].to_value();
            }
            let values = finish_states(&states, &node.aggregates)?;
            if let Some(having) = &node.having {
                if !truthy(&group_value(having, &keys, &values)?)? {
                    continue;
                }
            }
            rows.push((keys, values));
        }
    }

    if node.distinct {
        let mut seen = HashSet::new();
        rows.retain(|(keys, values)| {
            let mut key: Vec<KeyVal> = keys.iter().map(KeyVal::of).collect();
            key.extend(values.iter().map(KeyVal::of));
            seen.insert(key)
        });
    }

    // An aggregate without `GROUP BY` always answers one row, even over an
    // empty input (`SELECT count() FROM t` after every row is deleted is `0`,
    // not zero rows). ClickHouse has no group to enumerate here, so the
    // no-input case needs the already-initialised accumulator state. This must
    // not fire when a `HAVING` removed an existing group.
    if rows.is_empty() && node.group_by.is_empty() && data.rows == 0 {
        let mut states = Vec::with_capacity(node.aggregates.len());
        for call in &node.aggregates {
            states.push(AggState::new(&call.function, call)?);
        }
        let keys = defaults.clone();
        // An aggregate with no defined empty value (`min`/`max`/`any` over no
        // rows) keeps the zero-row answer rather than inventing one.
        if let Ok(values) = finish_states(&states, &node.aggregates) {
            let keep = match &node.having {
                Some(having) => truthy(&group_value(having, &keys, &values)?)?,
                None => true,
            };
            if keep {
                rows.push((keys, values));
            }
        }
    }

    let mut out = DataSet {
        rows: rows.len(),
        counters: data.counters,
        env: data.env.clone(),
        ..DataSet::default()
    };
    let mut schema = Vec::with_capacity(node.outputs.len());
    for (position, output) in node.outputs.iter().enumerate() {
        let ordinal = u16::try_from(position)
            .map_err(|_| ColumnarError::bad_argument("aggregate_output", "too many outputs"))?;
        let mut values = Vec::with_capacity(rows.len());
        for (keys, aggregates) in &rows {
            values.push(group_value(&output.expr, keys, aggregates)?);
        }
        let domain = expr_domain(
            &output.expr,
            descriptor,
            &group_domains,
            &aggregate_domains,
        );
        let name = output_name(node, &output.expr, output.alias.as_deref(), position);
        out.columns.insert(ordinal, values);
        out.domains.insert(position, domain.clone());
        schema.push(ColumnMeta {
            name,
            domain: domain.clone(),
            nullable: false,
        });
    }
    Ok((out, schema))
}

fn finish_states(
    states: &[AggState],
    calls: &[AggregateCall],
) -> Result<Vec<LiteralValue>, ColumnarError> {
    states
        .iter()
        .zip(calls)
        .map(|(state, call)| state.finish_for(&call.function))
        .collect()
}

/// `T180`: finalize the coordinator's merged shard states.
///
/// Every shard shipped rows of `group keys …` followed by one aggregate-state
/// literal per merge call. This folds those rows into the same running group
/// table a local aggregate uses and runs the one [`emit`] implementation, so
/// `HAVING`, `DISTINCT`, the output projection and the empty-input rule behave
/// exactly as they do on one node.
pub(crate) fn distributed_finalize(
    node: &AggregateNode,
    schema: &[(String, ValueDomain)],
    rows: Vec<Vec<LiteralValue>>,
    counters: spacestorage_query::capability::ColumnarReadCounters,
    cancel: &spacestorage_query::CancelToken,
) -> Result<(DataSet, Vec<ColumnMeta>), ColumnarError> {
    let keys = node.group_by.len();
    let width = keys + node.aggregates.len();
    let mut groups = Groups::new();
    let input_rows = rows.len();
    for (index, row) in rows.iter().enumerate() {
        if row.len() != width {
            return Err(ColumnarError::type_mismatch(
                "distributed_row",
                format!(
                    "merged row {index} has {} values, the coordinator expects {width}",
                    row.len()
                ),
            ));
        }
        let mut states = Vec::with_capacity(node.aggregates.len());
        for (call, value) in node.aggregates.iter().zip(&row[keys..]) {
            let mut state = AggState::new(&call.function, call)?;
            state.feed(std::slice::from_ref(value), None)?;
            states.push(state);
        }
        groups.merge_row(&row[..keys], states)?;
    }
    let descriptor = synthetic_descriptor(schema);
    let data = DataSet {
        rows: input_rows,
        counters: crate::exec::ScanCounters {
            parts_read: counters.parts_read,
            granules_read: counters.granules_read,
            rows_read: counters.rows_read,
            bytes_read: counters.bytes_read,
        },
        ..DataSet::default()
    };
    emit(data, node, &descriptor, &groups, cancel)
}

/// The grouping sets to emit, as key-position subsets. `ROLLUP` is the prefix
/// chain; `CUBE` is every subset; `WITH TOTALS` adds the empty set.
fn grouping_sets(node: &AggregateNode) -> Result<Vec<Vec<usize>>, ColumnarError> {
    let width = node.group_by.len();
    let mut sets: Vec<Vec<usize>> = match node.sets {
        GroupSets::None => vec![(0..width).collect()],
        GroupSets::Rollup => (0..=width).rev().map(|end| (0..end).collect()).collect(),
        GroupSets::Cube => {
            if width > 16 {
                return Err(ColumnarError::bad_argument(
                    "aggregate_cube",
                    "CUBE supports at most 16 group keys",
                ));
            }
            let mut sets = Vec::with_capacity(1usize << width);
            for mask in 0..(1usize << width) {
                let subset: Vec<usize> = (0..width).filter(|index| mask & (1 << index) != 0).collect();
                sets.push(subset);
            }
            sets.sort_by(|left, right| right.len().cmp(&left.len()).then(left.cmp(right)));
            sets
        }
    };
    if node.with_totals && !sets.iter().any(|set| set.is_empty()) {
        sets.push(Vec::new());
    }
    Ok(sets)
}

fn default_value(domain: &ValueDomain) -> LiteralValue {
    match domain {
        ValueDomain::Uint8
        | ValueDomain::Uint16
        | ValueDomain::Uint32
        | ValueDomain::Uint64 => LiteralValue::UInt(0),
        ValueDomain::Int8
        | ValueDomain::Int16
        | ValueDomain::Int32
        | ValueDomain::Int64 => LiteralValue::Int(0),
        ValueDomain::Float32 | ValueDomain::Float64 => LiteralValue::Float(0.0),
        ValueDomain::Bytes => LiteralValue::FixedString(Vec::new()),
        ValueDomain::Date => LiteralValue::Date(0),
        ValueDomain::DateTime | ValueDomain::Timestamp => LiteralValue::DateTime(0),
        _ => LiteralValue::String(String::new()),
    }
}

fn compare_key(left: &KeyVal, right: &KeyVal) -> std::cmp::Ordering {
    match (left, right) {
        (KeyVal::UInt(a), KeyVal::UInt(b)) => a.cmp(b),
        (KeyVal::Int(a), KeyVal::Int(b)) => a.cmp(b),
        (KeyVal::Float(a), KeyVal::Float(b)) => f64::from_bits(*a).total_cmp(&f64::from_bits(*b)),
        (KeyVal::Str(a), KeyVal::Str(b)) => a.cmp(b),
        (KeyVal::Fixed(a), KeyVal::Fixed(b)) => a.cmp(b),
        (KeyVal::Date(a), KeyVal::Date(b)) => a.cmp(b),
        (KeyVal::DateTime(a), KeyVal::DateTime(b)) => a.cmp(b),
        (KeyVal::DateTime64(a, ap), KeyVal::DateTime64(b, bp)) => {
            a.cmp(b).then(ap.cmp(bp))
        }
        (KeyVal::Composite(a), KeyVal::Composite(b)) => {
            a.0.canonical_key().cmp(&b.0.canonical_key())
        }
        _ => std::cmp::Ordering::Equal,
    }
}

#[allow(dead_code)]
fn hash_of(value: &LiteralValue) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    KeyVal::of(value).hash(&mut hasher);
    hasher.finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    use spacestorage_query::cancel::CancelToken;
    use spacestorage_query::columnar_ir::{ColumnDef, ColumnarPrune, PartitionSpec, TableSource};
    use spacestorage_query::relational::{
        AggregateCall, AggregateNode, ColumnRef, Projection,
    };
    use std::collections::BTreeMap;
    use uuid::Uuid;

    use crate::exec::{ReadSnapshot, ResultBudget};

    fn descriptor() -> ColumnarTableInfo {
        ColumnarTableInfo {
            table_id: Uuid::from_u128(1),
            namespace: "n".into(),
            database: "db".into(),
            name: "t".into(),
            engine: "MergeTree".into(),
            columns: vec![
                ColumnDef {
                    name: "id".into(),
                    ordinal: 0,
                    domain: ValueDomain::Uint64,
                    nullable: false,
                    default: None,
                    comment: None,
                    codec: None,
                },
                ColumnDef {
                    name: "g".into(),
                    ordinal: 1,
                    domain: ValueDomain::Utf8,
                    nullable: false,
                    default: None,
                    comment: None,
                    codec: None,
                },
            ],
            order_by: vec!["id".into()],
            primary_key: vec!["id".into()],
            partition_by: PartitionSpec::None,
            schema_version: 1,
            index_granularity: 2,
            settings: BTreeMap::new(),
            create_query: String::new(),
            sample_by: None,
            source: TableSource::User {
                database: "db".into(),
                table: "t".into(),
            },
        }
    }

    fn data(groups: usize, rows_per_group: usize) -> DataSet {
        let mut data = DataSet::default();
        let total = groups * rows_per_group;
        data.rows = total;
        let mut ids = Vec::with_capacity(total);
        let mut names = Vec::with_capacity(total);
        for row in 0..total {
            ids.push(LiteralValue::UInt(row as u64));
            names.push(LiteralValue::String(format!("g{}", row % groups)));
        }
        data.columns.insert(0, ids);
        data.columns.insert(1, names);
        data.domains.insert(0, ValueDomain::Uint64);
        data.domains.insert(1, ValueDomain::Utf8);
        data
    }

    fn node() -> AggregateNode {
        AggregateNode {
            input: Box::new(spacestorage_query::relational::RelationalNode::Scan(
                spacestorage_query::relational::ScanNode {
                    source: TableSource::User {
                        database: "db".into(),
                        table: "t".into(),
                    },
                    projection: vec![
                        ColumnRef { relation: None, name: "id".into(), ordinal: 0 },
                        ColumnRef { relation: None, name: "g".into(), ordinal: 1 },
                    ],
                    alias: None,
                    final_state: false,
                    predicates: Vec::new(),
                    sample: None,
                },
            )),
            group_by: vec![Expr::Column(ColumnRef {
                relation: None,
                name: "g".into(),
                ordinal: 1,
            })],
            aggregates: vec![
                AggregateCall {
                    function: "count".into(),
                    args: Vec::new(),
                    distinct: false,
                    alias: None,
                    limit: None,
                    output_state: false,
                },
                AggregateCall {
                    function: "sum".into(),
                    args: vec![Expr::Column(ColumnRef {
                        relation: None,
                        name: "id".into(),
                        ordinal: 0,
                    })],
                    distinct: false,
                    alias: None,
                    limit: None,
                    output_state: false,
                },
            ],
            outputs: vec![
                Projection { expr: Expr::GroupKey(0), alias: None },
                Projection { expr: Expr::AggregateRef(0), alias: None },
                Projection { expr: Expr::AggregateRef(1), alias: None },
            ],
            having: None,
            sets: GroupSets::None,
            with_totals: false,
            distinct: false,
        }
    }

    fn context<'a>(
        snapshot: &'a ReadSnapshot,
        descriptor: &'a ColumnarTableInfo,
        prune: &'a ColumnarPrune,
        cancel: &'a CancelToken,
    ) -> ReadContext<'a> {
        ReadContext {
            snapshot,
            descriptor,
            prune,
            cancel,
            system: None,
            sources: &[],
            join_max_bytes: 0,
            progress: None,
            inline: None,
            dictionaries: None,
            settings: None,
        }
    }

    fn snapshot(dir: &Path) -> ReadSnapshot {
        ReadSnapshot {
            manifest: std::sync::Arc::new(crate::manifest::ManifestFile {
                version: crate::manifest::MANIFEST_VERSION,
                generation: 1,
                table_id: Uuid::from_u128(1),
                schema_version: 1,
                next_part_seq: 1,
                next_block_seq: 1,
                flushed_lsn: 0,
                parts: Vec::new(),
            }),
            dir: dir.to_path_buf(),
            cipher: None,
        }
    }

    fn prune() -> ColumnarPrune {
        ColumnarPrune {
            table: "t".into(),
            partitions: Vec::new(),
            partition_pruned: false,
            key_ranges: Vec::new(),
            skip_probes: Vec::new(),
            filter_ranges: Vec::new(),
            projected_columns: vec![0, 1],
            limit_hint: None,
            read_columns: 2,
            projection: None,
            source: TableSource::User {
                database: "db".into(),
                table: "t".into(),
            },
        }
    }

    /// T145: crossing the budget spills a run, merges it back, and leaves no
    /// working directory behind.
    #[test]
    fn aggregate_spills_under_budget_and_cleans_up() {
        let dir = tempfile::tempdir().unwrap();
        let snapshot = snapshot(dir.path());
        let descriptor = descriptor();
        let prune = prune();
        let cancel = CancelToken::new();
        let ctx = context(&snapshot, &descriptor, &prune, &cancel);
        let input = data(200, 3);
        let (out, schema) = apply(&ctx, input, &node(), 128).unwrap();
        assert_eq!(schema.len(), 3);
        assert_eq!(out.rows, 200);
        let totals = out.columns[&1].clone();
        for value in totals {
            assert_eq!(value, LiteralValue::UInt(3));
        }
        let tmp = dir.path().join("tmp");
        if tmp.exists() {
            let leftovers: Vec<_> = std::fs::read_dir(&tmp)
                .unwrap()
                .filter_map(|entry| entry.ok())
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .filter(|name| name.starts_with("agg-spill-"))
                .collect();
            assert!(leftovers.is_empty(), "spill working set left: {leftovers:?}");
        }
    }

    /// T145: a cancelled statement stops before finishing and creates nothing on
    /// disk that survives the call.
    #[test]
    fn cancelled_aggregate_stops_and_cleans_up() {
        let dir = tempfile::tempdir().unwrap();
        let snapshot = snapshot(dir.path());
        let descriptor = descriptor();
        let prune = prune();
        let cancel = CancelToken::new();
        cancel.cancel();
        let ctx = context(&snapshot, &descriptor, &prune, &cancel);
        let error = apply(&ctx, data(10, 2), &node(), 64).unwrap_err();
        assert_eq!(error, ColumnarError::Cancelled);
        let tmp = dir.path().join("tmp");
        assert!(!tmp.read_dir().map(|mut entries| entries.next().is_some()).unwrap_or(false));
    }

    /// The spill working directory removes itself even when no finish path runs.
    #[test]
    fn spill_directory_removes_itself_on_drop() {
        let dir = tempfile::tempdir().unwrap();
        let path;
        {
            let mut spill = SpillDir::new(dir.path()).unwrap();
            path = spill.path.clone();
            let _ = spill.file(0);
            assert!(path.exists());
        }
        assert!(!path.exists());
    }

    /// `sumIf` partial states from batches that never matched still merge.
    #[test]
    fn partial_sum_states_with_empty_batches_merge() {
        let mut left = AggState::new("sumIf", &AggregateCall {
            function: "sumIf".into(),
            args: Vec::new(),
            distinct: false,
            alias: None,
            limit: None,
            output_state: false,
        })
        .unwrap();
        left.feed(&[LiteralValue::Int(4)], None).unwrap();
        let mut right = AggState::new("sumIf", &AggregateCall {
            function: "sumIf".into(),
            args: Vec::new(),
            distinct: false,
            alias: None,
            limit: None,
            output_state: false,
        })
        .unwrap();
        left.merge(&right).unwrap();
        assert_eq!(left.finish_for("sumIf").unwrap(), LiteralValue::Int(4));
        right.feed(&[LiteralValue::Int(6)], None).unwrap();
        left.merge(&right).unwrap();
        assert_eq!(left.finish_for("sumIf").unwrap(), LiteralValue::Int(10));
    }

    /// `T144`/FR-CH-108/109: three explicit input partitions accumulate their
    /// own partial states and merge to exactly the same rows as one contiguous
    /// pass, for every mergeable accumulator W2 carries (`avg`, `uniq*`,
    /// quantile, `min`/`max`, `any`/`anyLast`, `argMin`/`argMax`, moments).
    #[test]
    fn partial_partitions_merge_to_the_same_rows() {
        let dir = tempfile::tempdir().unwrap();
        let snapshot = snapshot(dir.path());
        let descriptor = descriptor();
        let prune = prune();
        let cancel = CancelToken::new();
        let ctx = context(&snapshot, &descriptor, &prune, &cancel);
        let input = t144_data(12_000);
        let node = t144_node();

        let (whole, _) = apply(&ctx, input.clone(), &node, 0).unwrap();
        let whole_rows = rows_of(&whole);

        let mut merged = Groups::new();
        for (start, end) in [(0, 4_000), (4_000, 8_000), (8_000, 12_000)] {
            let partition =
                accumulate_partition(&input, &node, &cancel, start, end, 0, None).unwrap();
            merge_partition(&mut merged, partition, &node).unwrap();
        }
        let (partitioned, _) = emit(
            input.clone(),
            &node,
            &descriptor,
            &merged,
            &cancel,
        )
        .unwrap();

        assert_eq!(whole_rows, rows_of(&partitioned));
        let oracle = t144_oracle(&input);
        assert_eq!(whole_rows.len(), oracle.len());
        for (row, expected) in whole_rows.iter().zip(&oracle) {
            assert_eq!(&row[..13], &expected[..13]);
            // Welford and the two-pass oracle differ only in floating-point
            // rounding; every other column is compared exactly.
            for position in 13..15 {
                let LiteralValue::Float(actual) = row[position] else {
                    panic!("moments are floats");
                };
                let LiteralValue::Float(expected) = expected[position] else {
                    panic!("moments are floats");
                };
                let tolerance = expected.abs().max(1.0) * 1e-9;
                assert!(
                    (actual - expected).abs() <= tolerance,
                    "column {position}: {actual} vs {expected}"
                );
            }
        }
    }

    /// `T144`: the partition count is bounded and depends only on the row count;
    /// worker threads are capped by the machine and never exceed it.
    #[test]
    fn partitions_are_bounded_and_deterministic() {
        assert_eq!(partition_count(0), 1);
        assert_eq!(partition_count(PARALLEL_MIN_ROWS - 1), 1);
        assert_eq!(partition_count(PARALLEL_MIN_ROWS), 2);
        assert_eq!(partition_count(MAX_AGG_PARTITIONS * PARTIAL_BATCH_ROWS), MAX_AGG_PARTITIONS);
        assert_eq!(partition_count(usize::MAX / 2), MAX_AGG_PARTITIONS);
        assert_eq!(worker_count(1), 1);
        assert!(worker_count(MAX_AGG_PARTITIONS) <= MAX_AGG_PARTITIONS);
    }

    fn rows_of(data: &DataSet) -> Vec<Vec<LiteralValue>> {
        (0..data.rows)
            .map(|row| {
                (0..data.columns.len())
                    .map(|position| data.columns[&(position as u16)][row].clone())
                    .collect()
            })
            .collect()
    }

    fn t144_data(rows: usize) -> DataSet {
        let mut data = DataSet::default();
        data.rows = rows;
        let mut ids = Vec::with_capacity(rows);
        let mut groups = Vec::with_capacity(rows);
        let mut values = Vec::with_capacity(rows);
        for row in 0..rows {
            ids.push(LiteralValue::UInt(row as u64));
            groups.push(LiteralValue::String(format!("g{}", row % 3)));
            values.push(LiteralValue::Int((row % 100) as i64));
        }
        data.columns.insert(0, ids);
        data.columns.insert(1, groups);
        data.columns.insert(2, values);
        data.domains.insert(0, ValueDomain::Uint64);
        data.domains.insert(1, ValueDomain::Utf8);
        data.domains.insert(2, ValueDomain::Int64);
        data
    }

    fn t144_node() -> AggregateNode {
        let column = |ordinal: u16, name: &str| Expr::Column(ColumnRef {
            relation: None,
            name: name.into(),
            ordinal,
        });
        let call = |function: &str, args: Vec<Expr>| AggregateCall {
            function: function.into(),
            args,
            distinct: false,
            alias: None,
            limit: None,
            output_state: false,
        };
        let aggregates = vec![
            call("count", Vec::new()),
            call("sum", vec![column(2, "v")]),
            call("avg", vec![column(2, "v")]),
            call("min", vec![column(2, "v")]),
            call("max", vec![column(2, "v")]),
            call("any", vec![column(2, "v")]),
            call("anyLast", vec![column(2, "v")]),
            call("uniq", vec![column(2, "v")]),
            call("uniqExact", vec![column(2, "v")]),
            call("argMin", vec![column(0, "id"), column(2, "v")]),
            call("argMax", vec![column(0, "id"), column(2, "v")]),
            call("quantile", vec![column(2, "v")]),
            call("stddevPop", vec![column(2, "v")]),
            call("varPop", vec![column(2, "v")]),
        ];
        let mut outputs = vec![Projection {
            expr: Expr::GroupKey(0),
            alias: None,
        }];
        for position in 0..aggregates.len() {
            outputs.push(Projection {
                expr: Expr::AggregateRef(position as u16),
                alias: None,
            });
        }
        AggregateNode {
            input: Box::new(spacestorage_query::relational::RelationalNode::Scan(
                spacestorage_query::relational::ScanNode {
                    source: TableSource::User {
                        database: "db".into(),
                        table: "t".into(),
                    },
                    projection: vec![
                        ColumnRef { relation: None, name: "id".into(), ordinal: 0 },
                        ColumnRef { relation: None, name: "g".into(), ordinal: 1 },
                        ColumnRef { relation: None, name: "v".into(), ordinal: 2 },
                    ],
                    alias: None,
                    final_state: false,
                    predicates: Vec::new(),
                    sample: None,
                },
            )),
            group_by: vec![column(1, "g")],
            aggregates,
            outputs,
            having: None,
            sets: GroupSets::None,
            with_totals: false,
            distinct: false,
        }
    }

    /// A direct oracle over the input rows, independent of the accumulator.
    fn t144_oracle(data: &DataSet) -> Vec<Vec<LiteralValue>> {
        let mut groups: std::collections::BTreeMap<String, Vec<(u64, i64)>> =
            std::collections::BTreeMap::new();
        for row in 0..data.rows {
            let LiteralValue::String(group) = &data.columns[&1][row] else {
                panic!("group is a string");
            };
            let LiteralValue::UInt(id) = data.columns[&0][row] else {
                panic!("id is unsigned");
            };
            let LiteralValue::Int(value) = data.columns[&2][row] else {
                panic!("v is signed");
            };
            groups.entry(group.clone()).or_default().push((id, value));
        }
        groups
            .into_iter()
            .map(|(group, rows)| {
                let count = rows.len() as u64;
                let sum: i64 = rows.iter().map(|(_, value)| *value).sum();
                let min = rows.iter().map(|(_, value)| *value).min().unwrap();
                let max = rows.iter().map(|(_, value)| *value).max().unwrap();
                let any = rows[0].1;
                let any_last = rows[rows.len() - 1].1;
                let distinct = rows
                    .iter()
                    .map(|(_, value)| *value)
                    .collect::<std::collections::BTreeSet<_>>()
                    .len() as u64;
                // argMin keeps the first row on ties; argMax keeps the last.
                let arg_min_id = rows.iter().find(|(_, value)| *value == min).unwrap().0;
                let arg_max_id = rows.iter().rev().find(|(_, value)| *value == max).unwrap().0;
                let avg = sum as f64 / count as f64;
                let mut values: Vec<f64> =
                    rows.iter().map(|(_, value)| *value as f64).collect();
                values.sort_by(f64::total_cmp);
                // `quantile(0.5)`: linear interpolation between the two nearest
                // ranks, exactly as the accumulator finalises it.
                let position = 0.5 * (values.len() - 1) as f64;
                let low = position.floor() as usize;
                let high = position.ceil() as usize;
                let quantile = if low == high {
                    values[low]
                } else {
                    let weight = position - low as f64;
                    values[low] * (1.0 - weight) + values[high] * weight
                };
                let mean = values.iter().sum::<f64>() / values.len() as f64;
                let variance = values
                    .iter()
                    .map(|value| (value - mean) * (value - mean))
                    .sum::<f64>()
                    / values.len() as f64;
                vec![
                    LiteralValue::String(group),
                    LiteralValue::UInt(count),
                    LiteralValue::Int(sum),
                    LiteralValue::Float(avg),
                    LiteralValue::Int(min),
                    LiteralValue::Int(max),
                    LiteralValue::Int(any),
                    LiteralValue::Int(any_last),
                    LiteralValue::UInt(distinct),
                    LiteralValue::UInt(distinct),
                    LiteralValue::UInt(arg_min_id),
                    LiteralValue::UInt(arg_max_id),
                    LiteralValue::Float(quantile),
                    LiteralValue::Float(variance.sqrt()),
                    LiteralValue::Float(variance),
                ]
            })
            .collect()
    }

    #[allow(dead_code)]
    fn budget() -> ResultBudget {
        ResultBudget::unbounded()
    }
}
