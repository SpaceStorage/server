//! One place for ClickHouse-compatible implicit conversion and explicit
//! `CAST`/`::` semantics (`025` FR-CH-056/057, `T170`).
//!
//! Two rules are deliberately separate:
//!
//! * **Implicit** conversion (`implicit_unify`, `implicit_value`) only widens
//!   within a numeric family, aligns `Decimal` scales, crosses the date/time
//!   family by instant, and propagates `Nullable`/`LowCardinality`. A string is
//!   never implicitly parsed into a number, date, UUID or IP — that needs an
//!   explicit `CAST`.
//! * **Explicit** conversion (`cast_value`) is what `CAST(x AS T)`, `x::T`,
//!   `accurateCast` and the `toXxx` helpers use. It parses text, re-tags enums,
//!   rebuilds composite elements and never wraps on overflow: a value that does
//!   not fit is a named error, never a silent truncation.
//!
//! The same functions feed `chsql::sema` (constant folding, literal typing),
//! `crates/columnar` (per-row execution, `UNION` alignment, `MODIFY COLUMN`
//! rewrites) and the coercion tests, so there is no second copy of the rules.

use std::cmp::Ordering;

use spacestorage_types::{DecimalValue, EnumMapping, Int256, Uint256, ValueDomain};

use crate::relational::LiteralValue;

/// ClickHouse `ARGUMENT_OUT_OF_BOUND` (`T170`): a numeric value does not fit
/// the target type. Never a silent wrap.
pub const ARGUMENT_OUT_OF_BOUND: u32 = 69;
/// `BAD_ARGUMENTS`: a value cannot be parsed or a type has no such value.
pub const BAD_ARGUMENTS: u32 = 36;
/// `TYPE_MISMATCH`: the two domains have no documented conversion.
pub const TYPE_MISMATCH: u32 = 53;

/// A conversion failure carrying the ClickHouse code the wire reports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CastError {
    pub code: u32,
    pub name: &'static str,
    pub message: String,
}

impl CastError {
    pub fn overflow(target: &ValueDomain, value: impl std::fmt::Display) -> Self {
        Self {
            code: ARGUMENT_OUT_OF_BOUND,
            name: "ARGUMENT_OUT_OF_BOUND",
            message: format!(
                "cannot convert {value} to {}: value is out of range",
                target.clickhouse_type_name()
            ),
        }
    }

    pub fn bad_value(target: &ValueDomain, value: impl std::fmt::Display) -> Self {
        Self {
            code: BAD_ARGUMENTS,
            name: "BAD_ARGUMENTS",
            message: format!(
                "cannot parse {value} as {}",
                target.clickhouse_type_name()
            ),
        }
    }

    pub fn mismatch(from: &ValueDomain, to: &ValueDomain) -> Self {
        Self {
            code: TYPE_MISMATCH,
            name: "TYPE_MISMATCH",
            message: format!(
                "cannot convert {} to {}",
                from.report_name(),
                to.report_name()
            ),
        }
    }
}

impl std::fmt::Display for CastError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}: {}", self.name, self.message)
    }
}

// -- implicit rules ---------------------------------------------------------

/// The common type of two operands for comparison, arithmetic, `UNION`, `IN`
/// and function arguments, or `None` when ClickHouse has no implicit rule.
///
/// The rules, in order:
///
/// 1. identical domains unify to themselves;
/// 2. `Nullable(T)`/`LowCardinality(T)` propagate (`Nullable(T)` vs `T` yields
///    `Nullable(T)`; `LowCardinality` survives only when both sides have it);
/// 3. integers widen within their own family and across signs to the next
///    signed width (`Int32` + `UInt32` = `Int64`; `Int64` + `UInt64` =
///    `Int128`; `Int256` + `UInt256` has no wider signed type and is refused);
/// 4. integer + float yields `Float64`, except a `Float32` with an integer no
///    wider than 16 bits, which stays `Float32` (ClickHouse);
/// 5. two `Decimal`s align on the larger scale and a precision that still
///    covers every digit (`(p, s)` with `p = max(p1-s1, p2-s2) + s`);
/// 6. `Date`/`Date32`/`DateTime`/`DateTime64` unify by instant: `Date32` beats
///    `Date`, `DateTime` beats both dates, `DateTime64(p)` keeps the larger
///    precision and the declared time zone;
/// 7. `String`/`FixedString` unify to `String`; `Enum`s unify only on the same
///    mapping and underlying value; `UUID`/IP/geo unify only with themselves;
/// 8. arrays, tuples and maps unify element-wise with the same arity.
pub fn implicit_unify(left: &ValueDomain, right: &ValueDomain) -> Option<ValueDomain> {
    if left == right {
        return Some(left.clone());
    }

    match (left, right) {
        (ValueDomain::Nullable { inner: a }, ValueDomain::Nullable { inner: b }) => {
            return Some(ValueDomain::wrap_nullable(implicit_unify(a, b)?));
        }
        (ValueDomain::Nullable { inner }, other) => {
            return Some(ValueDomain::wrap_nullable(implicit_unify(inner, other)?));
        }
        (other, ValueDomain::Nullable { inner }) => {
            return Some(ValueDomain::wrap_nullable(implicit_unify(other, inner)?));
        }
        (
            ValueDomain::LowCardinality {
                inner: a,
                max_dictionary: al,
            },
            ValueDomain::LowCardinality {
                inner: b,
                max_dictionary: bl,
            },
        ) => {
            return Some(ValueDomain::LowCardinality {
                inner: Box::new(implicit_unify(a, b)?),
                max_dictionary: (*al).max(*bl),
            });
        }
        (ValueDomain::LowCardinality { inner, .. }, other) => {
            return implicit_unify(inner, other);
        }
        (other, ValueDomain::LowCardinality { inner, .. }) => {
            return implicit_unify(other, inner);
        }
        _ => {}
    }

    if let Some(numeric) = numeric_unify(left, right) {
        return Some(numeric);
    }
    if let Some(decimal) = decimal_unify(left, right) {
        return Some(decimal);
    }
    if let Some(temporal) = temporal_unify(left, right) {
        return Some(temporal);
    }
    if matches!(left, ValueDomain::Utf8 | ValueDomain::Bytes | ValueDomain::FixedString { .. })
        && matches!(right, ValueDomain::Utf8 | ValueDomain::Bytes | ValueDomain::FixedString { .. })
    {
        return Some(ValueDomain::Utf8);
    }
    match (left, right) {
        (
            ValueDomain::Enum8 { mapping: a } | ValueDomain::Enum16 { mapping: a },
            ValueDomain::Enum8 { mapping: b } | ValueDomain::Enum16 { mapping: b },
        ) if a == b => Some(left.clone()),
        (
            ValueDomain::Array { inner: a, depth },
            ValueDomain::Array { inner: b, .. },
        ) => Some(ValueDomain::Array {
            inner: Box::new(implicit_unify(a, b)?),
            depth: *depth,
        }),
        (
            ValueDomain::Tuple {
                fields: a,
                names,
                depth,
                nested,
            },
            ValueDomain::Tuple { fields: b, .. },
        ) => {
            if a.len() != b.len() {
                return None;
            }
            let mut fields = Vec::with_capacity(a.len());
            for (left, right) in a.iter().zip(b) {
                fields.push(implicit_unify(left, right)?);
            }
            Some(ValueDomain::Tuple {
                fields,
                names: names.clone(),
                depth: *depth,
                nested: *nested,
            })
        }
        (
            ValueDomain::Map {
                key: ak,
                value: av,
                depth,
            },
            ValueDomain::Map {
                key: bk, value: bv, ..
            },
        ) => Some(ValueDomain::Map {
            key: Box::new(implicit_unify(ak, bk)?),
            value: Box::new(implicit_unify(av, bv)?),
            depth: *depth,
        }),
        // A scalar and a one-element wrapper unify through the wrapper when the
        // wrapper has the same value representation (Variant/Dynamic are
        // explicitly bounded and never guessed here).
        _ => None,
    }
}

fn integer_width(domain: &ValueDomain) -> Option<(u16, bool)> {
    // `(bits, signed)`.
    Some(match domain {
        ValueDomain::Int8 => (8, true),
        ValueDomain::Int16 => (16, true),
        ValueDomain::Int32 => (32, true),
        ValueDomain::Int64 => (64, true),
        ValueDomain::Int128 => (128, true),
        ValueDomain::Int256 => (256, true),
        ValueDomain::Uint8 => (8, false),
        ValueDomain::Uint16 => (16, false),
        ValueDomain::Uint32 => (32, false),
        ValueDomain::Uint64 => (64, false),
        ValueDomain::Uint128 => (128, false),
        ValueDomain::Uint256 => (256, false),
        _ => return None,
    })
}

fn integer_domain(bits: u16, signed: bool) -> Option<ValueDomain> {
    Some(match (bits, signed) {
        (8, true) => ValueDomain::Int8,
        (16, true) => ValueDomain::Int16,
        (32, true) => ValueDomain::Int32,
        (64, true) => ValueDomain::Int64,
        (128, true) => ValueDomain::Int128,
        (256, true) => ValueDomain::Int256,
        (8, false) => ValueDomain::Uint8,
        (16, false) => ValueDomain::Uint16,
        (32, false) => ValueDomain::Uint32,
        (64, false) => ValueDomain::Uint64,
        (128, false) => ValueDomain::Uint128,
        (256, false) => ValueDomain::Uint256,
        _ => return None,
    })
}

fn is_float_domain(domain: &ValueDomain) -> bool {
    matches!(domain, ValueDomain::Float32 | ValueDomain::Float64)
}

fn numeric_unify(left: &ValueDomain, right: &ValueDomain) -> Option<ValueDomain> {
    let left_int = integer_width(left);
    let right_int = integer_width(right);
    let left_float = is_float_domain(left);
    let right_float = is_float_domain(right);
    if !(left_int.is_some() || left_float) || !(right_int.is_some() || right_float) {
        return None;
    }
    // Float wins; `Float32` stays only with a narrow integer (ClickHouse).
    if left_float || right_float {
        let float32 = (matches!(left, ValueDomain::Float32) || left_int.is_some())
            && (matches!(right, ValueDomain::Float32) || right_int.is_some())
            && !matches!(left, ValueDomain::Float64)
            && !matches!(right, ValueDomain::Float64);
        let narrow = |domain: &ValueDomain| {
            integer_width(domain)
                .map(|(bits, _)| bits <= 16)
                .unwrap_or(false)
        };
        let only32 = matches!(left, ValueDomain::Float32) || matches!(right, ValueDomain::Float32);
        let wide_integer = (left_int.is_some() && !narrow(left))
            || (right_int.is_some() && !narrow(right));
        if float32 && only32 && !wide_integer {
            return Some(ValueDomain::Float32);
        }
        return Some(ValueDomain::Float64);
    }

    let (left_bits, left_signed) = left_int?;
    let (right_bits, right_signed) = right_int?;
    if left_signed == right_signed {
        return integer_domain(left_bits.max(right_bits), left_signed);
    }
    // Mixed sign: the result must hold both ranges. A signed type of the same
    // width always covers the unsigned one of the *previous* width.
    let result_bits = left_bits.max(right_bits);
    let signed_bits = left_bits.max(right_bits).saturating_mul(2).min(256);
    if left_bits == right_bits {
        // IntN + UIntN needs the next signed width (Int64 + UInt64 -> Int128).
        return integer_domain(signed_bits, true);
    }
    // The wider side dictates: Int32 + UInt8 -> Int32, Int8 + UInt16 -> Int32.
    let (wider_bits, wider_signed) = if left_bits > right_bits {
        (left_bits, left_signed)
    } else {
        (right_bits, right_signed)
    };
    if wider_signed {
        return integer_domain(wider_bits, true);
    }
    // The unsigned side is wider; the next signed width is needed.
    integer_domain(result_bits.saturating_mul(2).min(256), true)
}

fn decimal_unify(left: &ValueDomain, right: &ValueDomain) -> Option<ValueDomain> {
    let (lp, ls) = match left {
        ValueDomain::Decimal { precision, scale } => (*precision, *scale),
        _ => return None,
    };
    let (rp, rs) = match right {
        ValueDomain::Decimal { precision, scale } => (*precision, *scale),
        _ => return None,
    };
    let scale = ls.max(rs);
    let integer_digits = (u16::from(lp).saturating_sub(u16::from(ls)))
        .max(u16::from(rp).saturating_sub(u16::from(rs)));
    let precision = (integer_digits + u16::from(scale)).min(76) as u8;
    Some(ValueDomain::Decimal { precision, scale })
}

fn temporal_unify(left: &ValueDomain, right: &ValueDomain) -> Option<ValueDomain> {
    use ValueDomain::{Date, Date32, DateTime, DateTime64, Timestamp};
    match (left, right) {
        (Date | Date32 | DateTime | DateTime64 { .. } | Timestamp, Date | Date32 | DateTime | DateTime64 { .. } | Timestamp) => {}
        _ => return None,
    }
    // DateTime64 dominates, keeping the larger precision and the declared zone.
    if let DateTime64 {
        precision,
        timezone,
    } = left
    {
        let (other_precision, other_zone) = match right {
            DateTime64 {
                precision,
                timezone,
            } => (*precision, *timezone),
            _ => (0, None),
        };
        return Some(DateTime64 {
            precision: (*precision).max(other_precision),
            timezone: timezone.or(other_zone),
        });
    }
    if let DateTime64 {
        precision,
        timezone,
    } = right
    {
        return Some(DateTime64 {
            precision: *precision,
            timezone: *timezone,
        });
    }
    if matches!(left, DateTime | Timestamp) || matches!(right, DateTime | Timestamp) {
        return Some(DateTime);
    }
    if matches!(left, Date32) || matches!(right, Date32) {
        return Some(Date32);
    }
    Some(Date)
}

/// `true` when an implicit conversion from `from` to `to` never parses text.
pub fn implicit_compatible(from: &ValueDomain, to: &ValueDomain) -> bool {
    implicit_unify(from, to).is_some()
}

/// `true` when `ALTER … MODIFY COLUMN` may convert `from` to `to` under the
/// documented explicit-conversion rules (`FR-CH-062`).
///
/// The rule is deliberately wider than [`implicit_compatible`]: a declared
/// column type change is an explicit operation, so text may be parsed and
/// enums re-tagged. It is narrower than "anything": a conversion the executor
/// cannot perform (`Map` → `UInt8`, geo → scalar) is refused `53` at bind time
/// rather than failing row by row.
pub fn modify_compatible(from: &ValueDomain, to: &ValueDomain) -> bool {
    use ValueDomain as D;

    if from == to {
        return true;
    }
    // Wrappers convert through their inner domain; `Nullable`/`LowCardinality`
    // never hide an incompatible base.
    match (from, to) {
        (D::Nullable { inner: a }, D::Nullable { inner: b }) => {
            return modify_compatible(a, b);
        }
        (D::Nullable { inner: a }, b) => return modify_compatible(a, b),
        (a, D::Nullable { inner: b }) => return modify_compatible(a, b),
        (D::LowCardinality { inner: a, .. }, D::LowCardinality { inner: b, .. }) => {
            return modify_compatible(a, b);
        }
        (D::LowCardinality { inner: a, .. }, b) => return modify_compatible(a, b),
        (a, D::LowCardinality { inner: b, .. }) => return modify_compatible(a, b),
        (D::SimpleAggregateFunction { arg: a, .. }, b) => return modify_compatible(a, b),
        (a, D::SimpleAggregateFunction { arg: b, .. }) => return modify_compatible(a, b),
        _ => {}
    }
    if implicit_unify(from, to).is_some() {
        return true;
    }
    match (from, to) {
        (D::Array { inner: a, .. }, D::Array { inner: b, .. }) => modify_compatible(a, b),
        (D::Tuple { fields: a, .. }, D::Tuple { fields: b, .. }) => {
            a.len() == b.len()
                && a.iter()
                    .zip(b)
                    .all(|(left, right)| modify_compatible(left, right))
        }
        (D::Map { key: ak, value: av, .. }, D::Map { key: bk, value: bv, .. }) => {
            modify_compatible(ak, bk) && modify_compatible(av, bv)
        }
        (D::Json { .. }, D::Json { .. }) => true,
        (D::Dynamic { .. }, D::Dynamic { .. }) => true,
        (D::Variant { types: a, .. }, D::Variant { types: b, .. }) => {
            a.len() == b.len()
                && a.iter()
                    .zip(b)
                    .all(|(left, right)| modify_compatible(left, right))
        }
        (D::Variant { .. }, _) | (_, D::Variant { .. }) => true,
        (
            D::AggregateFunction {
                function: af,
                args: aa,
            },
            D::AggregateFunction {
                function: bf,
                args: ba,
            },
        ) => af == bf && aa == ba,
        // Every scalar the explicit `CAST` engine can rebuild.
        (a, b) => explicit_scalar(a) && explicit_scalar(b),
    }
}

fn explicit_scalar(domain: &ValueDomain) -> bool {
    use ValueDomain as D;
    matches!(
        domain,
        D::Bool
            | D::Int8
            | D::Int16
            | D::Int32
            | D::Int64
            | D::Int128
            | D::Int256
            | D::Uint8
            | D::Uint16
            | D::Uint32
            | D::Uint64
            | D::Uint128
            | D::Uint256
            | D::Float32
            | D::Float64
            | D::Utf8
            | D::Bytes
            | D::FixedString { .. }
            | D::Date
            | D::Date32
            | D::DateTime
            | D::DateTime64 { .. }
            | D::Decimal { .. }
            | D::Enum8 { .. }
            | D::Enum16 { .. }
            | D::Uuid
            | D::Ipv4
            | D::Ipv6
    )
}

// -- value comparison -------------------------------------------------------

/// Compare two typed values with ClickHouse's implicit comparison rules.
///
/// Cross-family comparisons that have no rule are `TYPE_MISMATCH`; the caller
/// (sema) normally refuses them before execution, so this is the runtime guard.
pub fn compare_values(left: &LiteralValue, right: &LiteralValue) -> Result<Ordering, CastError> {
    use LiteralValue as V;
    if matches!(left, V::Null) || matches!(right, V::Null) {
        return Ok(match (left, right) {
            (V::Null, V::Null) => Ordering::Equal,
            (V::Null, _) => Ordering::Less,
            (_, V::Null) => Ordering::Greater,
            _ => unreachable!("guarded by the Null check above"),
        });
    }
    // Numeric family, including signed/unsigned mixing.
    if is_numeric_value(left) && is_numeric_value(right) {
        return numeric_compare(left, right);
    }
    match (left, right) {
        (V::String(a), V::String(b)) => Ok(a.cmp(b)),
        (V::String(a), V::FixedString(b)) => Ok(a.as_bytes().cmp(b.as_slice())),
        (V::FixedString(a), V::String(b)) => Ok(a.as_slice().cmp(b.as_bytes())),
        (V::FixedString(a), V::FixedString(b)) => Ok(a.cmp(b)),
        (V::Date(a), V::Date(b)) => Ok(a.cmp(b)),
        (V::Date(a), V::Date32(b)) | (V::Date32(b), V::Date(a)) => Ok((*a).cmp(b)),
        (V::Date32(a), V::Date32(b)) => Ok(a.cmp(b)),
        (V::DateTime(a), V::DateTime(b)) => Ok(a.cmp(b)),
        (V::DateTime64 { ticks: a, precision: ap }, V::DateTime64 { ticks: b, precision: bp }) => {
            Ok(compare_datetime64(*a, *ap, *b, *bp))
        }
        (
            V::DateTime(seconds),
            V::DateTime64 {
                ticks,
                precision,
            },
        ) => Ok(compare_datetime64(
            i64::from(*seconds) * 10i64.pow(u32::from(*precision)),
            0,
            *ticks,
            *precision,
        )),
        (
            V::DateTime64 {
                ticks,
                precision,
            },
            V::DateTime(seconds),
        ) => Ok(compare_datetime64(
            *ticks,
            *precision,
            i64::from(*seconds) * 10i64.pow(u32::from(*precision)),
            0,
        )),
        (V::Date(days), V::DateTime(seconds)) => Ok(i64::from(*days).cmp(&(*seconds / 86_400))),
        (V::DateTime(seconds), V::Date(days)) => Ok((*seconds / 86_400).cmp(&i64::from(*days))),
        (V::Date(days), V::DateTime64 { ticks, precision }) => {
            let scale = 10i64.pow(u32::from(*precision));
            Ok(compare_datetime64(
                i64::from(*days) * 86_400 * scale,
                0,
                *ticks,
                *precision,
            ))
        }
        (V::DateTime64 { ticks, precision }, V::Date(days)) => {
            let scale = 10i64.pow(u32::from(*precision));
            Ok(compare_datetime64(
                *ticks,
                *precision,
                i64::from(*days) * 86_400 * scale,
                0,
            ))
        }
        (V::Decimal(a), V::Decimal(b)) => Ok(a.compare(b)),
        (V::Enum { value: a, .. }, V::Enum { value: b, .. }) => Ok(a.cmp(b)),
        (V::Uuid(a), V::Uuid(b)) => Ok(a.cmp(b)),
        (V::Ipv4(a), V::Ipv4(b)) => Ok(a.cmp(b)),
        (V::Ipv6(a), V::Ipv6(b)) => Ok(a.cmp(b)),
        (V::Bool(a), V::Bool(b)) => Ok(a.cmp(b)),
        (V::Array(a), V::Array(b)) => compare_sequences(a, b),
        (V::Tuple(a), V::Tuple(b)) => compare_sequences(a, b),
        (V::Map(a), V::Map(b)) => {
            // A `Map` is `Array(Tuple(K, V))`; equality and ordering use the
            // pair list sorted by key, not the literal insertion order.
            let mut left: Vec<(&LiteralValue, &LiteralValue)> =
                a.iter().map(|(key, value)| (key, value)).collect();
            let mut right: Vec<(&LiteralValue, &LiteralValue)> =
                b.iter().map(|(key, value)| (key, value)).collect();
            let by_key = |x: &(&LiteralValue, &LiteralValue), y: &(&LiteralValue, &LiteralValue)| {
                compare_values(x.0, y.0).unwrap_or(Ordering::Equal)
            };
            left.sort_by(by_key);
            right.sort_by(by_key);
            let left: Vec<LiteralValue> = left
                .into_iter()
                .flat_map(|(key, value)| [key.clone(), value.clone()])
                .collect();
            let right: Vec<LiteralValue> = right
                .into_iter()
                .flat_map(|(key, value)| [key.clone(), value.clone()])
                .collect();
            compare_sequences(&left, &right)
        }
        (
            V::Point(_) | V::Ring(_) | V::Polygon(_) | V::MultiPolygon(_),
            V::Point(_) | V::Ring(_) | V::Polygon(_) | V::MultiPolygon(_),
        ) => Ok(left.canonical_key().cmp(&right.canonical_key())),
        (V::Null, _) | (_, V::Null) => unreachable!("handled above"),
        (left, right) => Err(CastError::mismatch(&left.domain(), &right.domain())),
    }
}

fn compare_sequences(left: &[LiteralValue], right: &[LiteralValue]) -> Result<Ordering, CastError> {
    for (a, b) in left.iter().zip(right) {
        let ordering = compare_values(a, b)?;
        if ordering != Ordering::Equal {
            return Ok(ordering);
        }
    }
    Ok(left.len().cmp(&right.len()))
}

fn is_numeric_value(value: &LiteralValue) -> bool {
    matches!(
        value,
        LiteralValue::UInt(_)
            | LiteralValue::Int(_)
            | LiteralValue::Float(_)
            | LiteralValue::Float32(_)
            | LiteralValue::UInt128(_)
            | LiteralValue::Int128(_)
            | LiteralValue::UInt256(_)
            | LiteralValue::Int256(_)
            | LiteralValue::Decimal(_)
            | LiteralValue::Bool(_)
    )
}

fn numeric_compare(left: &LiteralValue, right: &LiteralValue) -> Result<Ordering, CastError> {
    use LiteralValue as V;
    if let (V::Decimal(a), V::Decimal(b)) = (left, right) {
        return Ok(a.compare(b));
    }
    // Floats compare through `f64` unless both sides are exact integers, where
    // the integer comparison is exact.
    let float = numeric_f64(left).zip(numeric_f64(right));
    if matches!(
        left,
        V::Float(_) | V::Float32(_) | V::Decimal(_)
    ) || matches!(right, V::Float(_) | V::Float32(_) | V::Decimal(_))
    {
        let Some((a, b)) = float else {
            return Err(CastError::mismatch(&left.domain(), &right.domain()));
        };
        return Ok(a.total_cmp(&b));
    }
    // Exact integer compare through `Int256` when the value fits.
    match (exact_integer(left), exact_integer(right)) {
        (Some(a), Some(b)) => Ok(a.cmp(&b)),
        _ => {
            let Some((a, b)) = float else {
                return Err(CastError::mismatch(&left.domain(), &right.domain()));
            };
            Ok(a.total_cmp(&b))
        }
    }
}

fn numeric_f64(value: &LiteralValue) -> Option<f64> {
    use LiteralValue as V;
    Some(match value {
        V::UInt(v) => *v as f64,
        V::Int(v) => *v as f64,
        V::Float(v) => *v,
        V::Float32(v) => f64::from(*v),
        V::UInt128(v) => *v as f64,
        V::Int128(v) => *v as f64,
        V::UInt256(v) => v.to_decimal_string().parse().ok()?,
        V::Int256(v) => v.to_decimal_string().parse().ok()?,
        V::Decimal(v) => v.to_text().parse().ok()?,
        V::Bool(v) => u8::from(*v) as f64,
        _ => return None,
    })
}

/// An exact integer as `Int256`, when the variant is an integer and fits.
fn exact_integer(value: &LiteralValue) -> Option<Int256> {
    use LiteralValue as V;
    Some(match value {
        V::UInt(v) => Int256::from_i128(i128::from(*v)),
        V::Int(v) => Int256::from_i128(i128::from(*v)),
        V::UInt128(v) => {
            let text = v.to_string();
            Int256::from_decimal_str(&text)?
        }
        V::Int128(v) => Int256::from_i128(*v),
        V::UInt256(v) => Int256::from_decimal_str(&v.to_decimal_string())?,
        V::Int256(v) => *v,
        V::Bool(v) => Int256::from_i128(i128::from(u8::from(*v))),
        _ => return None,
    })
}

fn compare_datetime64(a: i64, ap: u8, b: i64, bp: u8) -> Ordering {
    if ap == bp {
        return a.cmp(&b);
    }
    let common = ap.max(bp) as u32;
    let align = |value: i64, precision: u8| -> Option<i128> {
        let factor = 10i128.checked_pow(common - u32::from(precision))?;
        i128::from(value).checked_mul(factor)
    };
    match (align(a, ap), align(b, bp)) {
        (Some(a), Some(b)) => a.cmp(&b),
        _ => a.cmp(&b),
    }
}

// -- explicit cast ----------------------------------------------------------

/// `CAST(value AS target)` / `::` / `toXxx`.
///
/// The value is always a real typed `LiteralValue`; text is parsed only here,
/// never by an implicit rule.
pub fn cast_value(value: &LiteralValue, target: &ValueDomain) -> Result<LiteralValue, CastError> {
    use LiteralValue as V;
    use ValueDomain as D;

    // A NULL cast stays NULL only for a Nullable target.
    if matches!(value, V::Null) {
        return match target {
            D::Nullable { .. } | D::Null => Ok(V::Null),
            other => Err(CastError {
                code: BAD_ARGUMENTS,
                name: "BAD_ARGUMENTS",
                message: format!(
                    "cannot cast NULL to non-Nullable type {}",
                    other.clickhouse_type_name()
                ),
            }),
        };
    }

    match target {
        D::Nullable { inner } => return cast_value(value, inner),
        D::LowCardinality { inner, .. } => return cast_value(value, inner),
        D::SimpleAggregateFunction { arg, .. } => return cast_value(value, arg),
        _ => {}
    }

    // Same representation: no work, no re-tag (except DateTime64 precision and
    // Decimal precision/scale, which change the stored ticks/coefficient).
    if value.domain() == *target {
        return Ok(value.clone());
    }

    match target {
        D::Bool => cast_bool(value, target),
        D::Int8 | D::Int16 | D::Int32 | D::Int64 | D::Int128 | D::Int256
        | D::Uint8 | D::Uint16 | D::Uint32 | D::Uint64 | D::Uint128 | D::Uint256 => {
            cast_integer(value, target)
        }
        D::Float32 => match numeric_f64(value) {
            Some(number) => Ok(V::Float32(number as f32)),
            None => match string_value(value) {
                Some(text) => text
                    .trim()
                    .parse::<f32>()
                    .map(V::Float32)
                    .map_err(|_| CastError::bad_value(target, format!("{text:?}"))),
                None => Err(CastError::mismatch(&value.domain(), target)),
            },
        },
        D::Float64 => match numeric_f64(value) {
            Some(number) => Ok(V::Float(number)),
            None => match string_value(value) {
                Some(text) => text
                    .trim()
                    .parse::<f64>()
                    .map(V::Float)
                    .map_err(|_| CastError::bad_value(target, format!("{text:?}"))),
                None => Err(CastError::mismatch(&value.domain(), target)),
            },
        },
        D::Utf8 | D::Bytes => match value_text(value) {
            Some(text) => Ok(V::String(text)),
            None => Err(CastError::mismatch(&value.domain(), target)),
        },
        D::FixedString { len } => {
            let text = value_text(value).ok_or_else(|| CastError::mismatch(&value.domain(), target))?;
            if text.len() > *len as usize {
                return Err(CastError {
                    code: BAD_ARGUMENTS,
                    name: "BAD_ARGUMENTS",
                    message: format!(
                        "value {text:?} is longer than FixedString({len})"
                    ),
                });
            }
            let mut bytes = vec![0u8; *len as usize];
            bytes[..text.len()].copy_from_slice(text.as_bytes());
            Ok(V::FixedString(bytes))
        }
        D::Uuid => match value {
            V::Uuid(bytes) => Ok(V::Uuid(*bytes)),
            _ => {
                let text = value_text(value)
                    .ok_or_else(|| CastError::mismatch(&value.domain(), target))?;
                uuid::Uuid::parse_str(text.trim())
                    .map(|uuid| V::Uuid(*uuid.as_bytes()))
                    .map_err(|_| CastError::bad_value(target, format!("{text:?}")))
            }
        },
        D::Ipv4 => match value {
            V::Ipv4(address) => Ok(V::Ipv4(*address)),
            _ => {
                let text = value_text(value)
                    .ok_or_else(|| CastError::mismatch(&value.domain(), target))?;
                text.trim()
                    .parse::<std::net::Ipv4Addr>()
                    .map(|address| V::Ipv4(u32::from_be_bytes(address.octets())))
                    .map_err(|_| CastError::bad_value(target, format!("{text:?}")))
            }
        },
        D::Ipv6 => match value {
            V::Ipv6(address) => Ok(V::Ipv6(*address)),
            _ => {
                let text = value_text(value)
                    .ok_or_else(|| CastError::mismatch(&value.domain(), target))?;
                text.trim()
                    .parse::<std::net::Ipv6Addr>()
                    .map(|address| V::Ipv6(address.octets()))
                    .map_err(|_| CastError::bad_value(target, format!("{text:?}")))
            }
        },
        D::Date => cast_date(value, target, false),
        D::Date32 => cast_date(value, target, true),
        D::DateTime => cast_datetime(value, target),
        D::DateTime64 { precision, timezone } => {
            cast_datetime64(value, *precision, *timezone, target)
        }
        D::Decimal { precision, scale } => cast_decimal(value, *precision, *scale, target),
        D::Enum8 { mapping } | D::Enum16 { mapping } => cast_enum(value, mapping, target),
        D::Array { inner, .. } => match value {
            V::Array(items) => {
                let mut out = Vec::with_capacity(items.len());
                for item in items {
                    out.push(cast_value(item, inner)?);
                }
                Ok(V::Array(out))
            }
            _ => Err(CastError::mismatch(&value.domain(), target)),
        },
        D::Tuple { fields, .. } => match value {
            V::Tuple(items) => {
                if items.len() != fields.len() {
                    return Err(CastError::mismatch(&value.domain(), target));
                }
                let mut out = Vec::with_capacity(items.len());
                for (item, field) in items.iter().zip(fields) {
                    out.push(cast_value(item, field)?);
                }
                Ok(V::Tuple(out))
            }
            _ => Err(CastError::mismatch(&value.domain(), target)),
        },
        D::Map { key, value: val, .. } => match value {
            V::Map(pairs) => {
                let mut out = Vec::with_capacity(pairs.len());
                for (k, v) in pairs {
                    out.push((cast_value(k, key)?, cast_value(v, val)?));
                }
                Ok(V::Map(out))
            }
            _ => Err(CastError::mismatch(&value.domain(), target)),
        },
        D::Json { .. } => match value {
            V::Json(document) => Ok(V::Json(document.clone())),
            V::String(text) => serde_json::from_str(text)
                .map(V::Json)
                .map_err(|_| CastError::bad_value(target, format!("{text:?}"))),
            _ => Err(CastError::mismatch(&value.domain(), target)),
        },
        D::Variant { .. } | D::Dynamic { .. } => match value {
            V::Variant { .. } | V::Dynamic { .. } => Ok(value.clone()),
            _ => Ok(V::Variant {
                type_name: value.domain().clickhouse_type_name(),
                value: Box::new(value.clone()),
            }),
        },
        D::AggregateFunction { .. } => match value {
            V::AggregateState { .. } => Ok(value.clone()),
            _ => Err(CastError::mismatch(&value.domain(), target)),
        },
        // Geo shapes and product-only domains have no documented cast; they
        // keep their exact value only when the domain already matched.
        other => Err(CastError::mismatch(&value.domain(), other)),
    }
}

fn string_value(value: &LiteralValue) -> Option<String> {
    match value {
        LiteralValue::String(text) => Some(text.clone()),
        LiteralValue::FixedString(bytes) => {
            let end = bytes.iter().position(|byte| *byte == 0).unwrap_or(bytes.len());
            String::from_utf8(bytes[..end].to_vec()).ok()
        }
        _ => None,
    }
}

/// ClickHouse text form of a value, used by `CAST(x AS String)` and formats.
pub fn value_text(value: &LiteralValue) -> Option<String> {
    use LiteralValue as V;
    Some(match value {
        V::String(text) => text.clone(),
        V::FixedString(bytes) => {
            let end = bytes.iter().position(|byte| *byte == 0).unwrap_or(bytes.len());
            String::from_utf8(bytes[..end].to_vec()).ok()?
        }
        V::UInt(v) => v.to_string(),
        V::Int(v) => v.to_string(),
        V::Float(v) => v.to_string(),
        V::Float32(v) => v.to_string(),
        V::UInt128(v) => v.to_string(),
        V::Int128(v) => v.to_string(),
        V::UInt256(v) => v.to_decimal_string(),
        V::Int256(v) => v.to_decimal_string(),
        V::Bool(v) => (if *v { "true" } else { "false" }).into(),
        V::Date(days) => format_date(*days),
        V::Date32(days) => format_date(*days),
        V::DateTime(seconds) => format_datetime(*seconds),
        V::DateTime64 { ticks, precision } => format_datetime64(*ticks, *precision),
        V::Decimal(v) => v.to_text(),
        V::Enum { name, .. } => name.clone(),
        V::Uuid(bytes) => uuid::Uuid::from_bytes(*bytes).hyphenated().to_string(),
        V::Ipv4(address) => std::net::Ipv4Addr::from(*address).to_string(),
        V::Ipv6(bytes) => std::net::Ipv6Addr::from(*bytes).to_string(),
        V::Null => return None,
        _ => return None,
    })
}

fn cast_bool(value: &LiteralValue, target: &ValueDomain) -> Result<LiteralValue, CastError> {
    use LiteralValue as V;
    match value {
        V::Bool(v) => Ok(V::Bool(*v)),
        V::UInt(0) | V::Int(0) | V::UInt128(0) | V::Int128(0) => Ok(V::Bool(false)),
        V::UInt(1) | V::Int(1) | V::UInt128(1) | V::Int128(1) => Ok(V::Bool(true)),
        V::String(text) => match text.trim().to_ascii_lowercase().as_str() {
            "0" | "false" => Ok(V::Bool(false)),
            "1" | "true" => Ok(V::Bool(true)),
            _ => Err(CastError::bad_value(target, format!("{text:?}"))),
        },
        V::UInt(_) | V::Int(_) | V::UInt128(_) | V::Int128(_) | V::UInt256(_) | V::Int256(_) => {
            Err(CastError::overflow(target, format!("{value:?}")))
        }
        _ => Err(CastError::mismatch(&value.domain(), target)),
    }
}

fn cast_integer(value: &LiteralValue, target: &ValueDomain) -> Result<LiteralValue, CastError> {
    use LiteralValue as V;
    use ValueDomain as D;
    // A decimal source is exact: `CAST(Decimal(9,2)'12.34' AS Int64)` truncates.
    if let V::Decimal(decimal) = value {
        let text = decimal.to_text();
        let integer = text.split('.').next().unwrap_or("0");
        return integer_to_target(
            Int256::from_decimal_str(integer).ok_or_else(|| CastError::overflow(target, &text))?,
            target,
        );
    }
    let float_value = match value {
        V::Float(number) => Some(*number),
        V::Float32(number) => Some(f64::from(*number)),
        _ => None,
    };
    if let Some(number) = float_value {
        if !number.is_finite() {
            return Err(CastError::overflow(target, number));
        }
        let truncated = number.trunc();
        let text = format!("{truncated:.0}");
        let integer = Int256::from_decimal_str(&text)
            .ok_or_else(|| CastError::overflow(target, number))?;
        return integer_to_target(integer, target);
    }
    if let Some(text) = string_value(value) {
        let text = text.trim();
        let integer = match target {
            D::Uint8 | D::Uint16 | D::Uint32 | D::Uint64 | D::Uint128 | D::Uint256 => {
                Uint256::from_decimal_str(text)
                    .map(|magnitude| {
                        Int256::from_decimal_str(&magnitude.to_decimal_string())
                            .unwrap_or(Int256::ZERO)
                    })
                    .ok_or_else(|| CastError::bad_value(target, format!("{text:?}")))?
            }
            _ => Int256::from_decimal_str(text)
                .ok_or_else(|| CastError::bad_value(target, format!("{text:?}")))?,
        };
        return integer_to_target(integer, target);
    }
    if let Some(integer) = exact_integer(value) {
        return integer_to_target(integer, target);
    }
    Err(CastError::mismatch(&value.domain(), target))
}

fn integer_to_target(integer: Int256, target: &ValueDomain) -> Result<LiteralValue, CastError> {
    use LiteralValue as V;
    use ValueDomain as D;
    let in_range = match target {
        D::Int8 => integer.to_i128().is_some_and(|v| i8::try_from(v).is_ok()),
        D::Int16 => integer.to_i128().is_some_and(|v| i16::try_from(v).is_ok()),
        D::Int32 => integer.to_i128().is_some_and(|v| i32::try_from(v).is_ok()),
        D::Int64 => integer.to_i128().is_some_and(|v| i64::try_from(v).is_ok()),
        D::Int128 => integer.to_i128().is_some(),
        D::Int256 => true,
        D::Uint8 => unsigned_of(&integer).is_some_and(|v| u8::try_from(v).is_ok()),
        D::Uint16 => unsigned_of(&integer).is_some_and(|v| u16::try_from(v).is_ok()),
        D::Uint32 => unsigned_of(&integer).is_some_and(|v| u32::try_from(v).is_ok()),
        D::Uint64 => unsigned_of(&integer).is_some_and(|v| u64::try_from(v).is_ok()),
        D::Uint128 => unsigned_of(&integer).is_some(),
        D::Uint256 => !integer.is_negative(),
        other => return Err(CastError::mismatch(&D::Int64, other)),
    };
    if !in_range {
        return Err(CastError::overflow(target, integer.to_decimal_string()));
    }
    Ok(match target {
        D::Int8 => V::Int(i64::from(integer.to_i128().unwrap() as i8)),
        D::Int16 => V::Int(i64::from(integer.to_i128().unwrap() as i16)),
        D::Int32 => V::Int(i64::from(integer.to_i128().unwrap() as i32)),
        D::Int64 => V::Int(integer.to_i128().unwrap() as i64),
        D::Int128 => V::Int128(integer.to_i128().unwrap()),
        D::Int256 => V::Int256(integer),
        D::Uint8 => V::UInt(u64::from(unsigned_of(&integer).unwrap() as u8)),
        D::Uint16 => V::UInt(u64::from(unsigned_of(&integer).unwrap() as u16)),
        D::Uint32 => V::UInt(u64::from(unsigned_of(&integer).unwrap() as u32)),
        D::Uint64 => V::UInt(unsigned_of(&integer).unwrap() as u64),
        D::Uint128 => V::UInt128(unsigned_of(&integer).unwrap()),
        D::Uint256 => V::UInt256(Uint256::from_decimal_str(&integer.to_decimal_string()).unwrap()),
        other => return Err(CastError::mismatch(&D::Int64, other)),
    })
}

fn unsigned_of(integer: &Int256) -> Option<u128> {
    if integer.is_negative() {
        return None;
    }
    Uint256::from_decimal_str(&integer.to_decimal_string())?.to_u128()
}

fn cast_date(
    value: &LiteralValue,
    target: &ValueDomain,
    date32: bool,
) -> Result<LiteralValue, CastError> {
    use LiteralValue as V;
    let days: i64 = match value {
        V::Date(days) => i64::from(*days),
        V::Date32(days) => i64::from(*days),
        V::DateTime(seconds) => *seconds / 86_400,
        V::DateTime64 { ticks, precision } => {
            let scale = 10i64.pow(u32::from(*precision));
            *ticks / (86_400 * scale)
        }
        V::Int(value) => *value,
        V::UInt(value) => i64::try_from(*value).map_err(|_| CastError::overflow(target, value))?,
        V::String(text) => i64::from(parse_date_days(text).map_err(|_| CastError::bad_value(target, format!("{text:?}")))?),
        _ => return Err(CastError::mismatch(&value.domain(), target)),
    };
    if date32 {
        if i32::try_from(days).is_err() {
            return Err(CastError::overflow(target, days));
        }
        Ok(V::Date32(days as i32))
    } else {
        // `Date` is the 1970-01-01..=2149-06-06 range.
        if !(0..=65_535).contains(&days) {
            return Err(CastError::overflow(target, days));
        }
        Ok(V::Date(days as i32))
    }
}

fn cast_datetime(value: &LiteralValue, target: &ValueDomain) -> Result<LiteralValue, CastError> {
    use LiteralValue as V;
    let seconds: i64 = match value {
        V::DateTime(seconds) => *seconds,
        V::Date(days) => i64::from(*days) * 86_400,
        V::Date32(days) => i64::from(*days) * 86_400,
        V::DateTime64 { ticks, precision } => {
            let scale = 10i64.pow(u32::from(*precision));
            *ticks / scale
        }
        V::Int(value) => *value,
        V::UInt(value) => i64::try_from(*value).map_err(|_| CastError::overflow(target, value))?,
        V::String(text) => parse_datetime_seconds(text)
            .ok_or_else(|| CastError::bad_value(target, format!("{text:?}")))?,
        _ => return Err(CastError::mismatch(&value.domain(), target)),
    };
    if !(0..=4_294_967_295).contains(&seconds) {
        return Err(CastError::overflow(target, seconds));
    }
    Ok(V::DateTime(seconds))
}

fn cast_datetime64(
    value: &LiteralValue,
    precision: u8,
    timezone: Option<spacestorage_types::FixedTimeZone>,
    target: &ValueDomain,
) -> Result<LiteralValue, CastError> {
    use LiteralValue as V;
    let scale = 10i64.pow(u32::from(precision));
    let ticks: i64 = match value {
        V::DateTime64 { ticks, precision: source } => {
            if *source <= precision {
                ticks
                    .checked_mul(10i64.pow(u32::from(precision - source)))
                    .ok_or_else(|| CastError::overflow(target, *ticks))?
            } else {
                ticks / 10i64.pow(u32::from(source - precision))
            }
        }
        V::DateTime(seconds) => i64::from(*seconds)
            .checked_mul(scale)
            .ok_or_else(|| CastError::overflow(target, *seconds))?,
        V::Date(days) => i64::from(*days)
            .checked_mul(86_400)
            .and_then(|value| value.checked_mul(scale))
            .ok_or_else(|| CastError::overflow(target, *days))?,
        V::Date32(days) => i64::from(*days)
            .checked_mul(86_400)
            .and_then(|value| value.checked_mul(scale))
            .ok_or_else(|| CastError::overflow(target, *days))?,
        V::Int(value) => *value,
        V::UInt(value) => i64::try_from(*value).map_err(|_| CastError::overflow(target, value))?,
        V::String(text) => parse_datetime64_ticks(text, precision)
            .ok_or_else(|| CastError::bad_value(target, format!("{text:?}")))?,
        _ => return Err(CastError::mismatch(&value.domain(), target)),
    };
    let _ = timezone;
    Ok(V::DateTime64 { ticks, precision })
}

fn cast_decimal(
    value: &LiteralValue,
    precision: u8,
    scale: u8,
    target: &ValueDomain,
) -> Result<LiteralValue, CastError> {
    use LiteralValue as V;
    let decimal = match value {
        V::Decimal(source) => {
            if source.scale == scale {
                source.rescale(0).ok().map(|_| *source)
            } else if source.scale < scale {
                source.rescale(scale).ok()
            } else {
                // A narrower scale discards digits only when they are zeros;
                // `DecimalValue::rescale` truncates by integer division, so the
                // exact check compares the text's dropped fraction first.
                let text = source.to_text();
                let dropped = text.split('.').nth(1).unwrap_or("");
                let keep = scale as usize;
                if dropped.len() > keep && dropped[keep..].bytes().any(|byte| byte != b'0') {
                    return Err(CastError::overflow(target, text));
                }
                source.rescale(scale).ok()
            }
        }
        V::String(text) => DecimalValue::parse(text, precision, scale).ok(),
        V::Int(_) | V::UInt(_) | V::Int128(_) | V::UInt128(_) | V::Int256(_) | V::UInt256(_) => {
            let text = value_text(value).unwrap_or_default();
            DecimalValue::parse(&text, precision, scale).ok()
        }
        V::Float(number) => DecimalValue::parse(&format!("{number}"), precision, scale).ok(),
        V::Float32(number) => DecimalValue::parse(&format!("{}", f64::from(*number)), precision, scale).ok(),
        _ => return Err(CastError::mismatch(&value.domain(), target)),
    };
    let decimal = decimal.ok_or_else(|| CastError::overflow(target, format!("{value:?}")))?;
    DecimalValue::new(precision, scale, decimal.coefficient)
        .map(V::Decimal)
        .map_err(|_| CastError::overflow(target, format!("{value:?}")))
}

fn cast_enum(
    value: &LiteralValue,
    mapping: &EnumMapping,
    target: &ValueDomain,
) -> Result<LiteralValue, CastError> {
    use LiteralValue as V;
    let (value, name) = match value {
        V::Enum { value, name } => (*value, name.clone()),
        V::String(name) => {
            let value = mapping
                .value_for(name)
                .ok_or_else(|| CastError::bad_value(target, format!("{name:?}")))?;
            (value, name.clone())
        }
        V::Int(value) => {
            let value = i16::try_from(*value).map_err(|_| CastError::overflow(target, value))?;
            let name = mapping
                .name_for(value)
                .ok_or_else(|| CastError::bad_value(target, format!("{value}")))?
                .to_string();
            (value, name)
        }
        V::UInt(value) => {
            let value = i16::try_from(*value).map_err(|_| CastError::overflow(target, value))?;
            let name = mapping
                .name_for(value)
                .ok_or_else(|| CastError::bad_value(target, format!("{value}")))?
                .to_string();
            (value, name)
        }
        V::Int128(value) => {
            let value = i16::try_from(*value).map_err(|_| CastError::overflow(target, value))?;
            let name = mapping
                .name_for(value)
                .ok_or_else(|| CastError::bad_value(target, format!("{value}")))?
                .to_string();
            (value, name)
        }
        V::UInt128(value) => {
            let value = i16::try_from(*value).map_err(|_| CastError::overflow(target, value))?;
            let name = mapping
                .name_for(value)
                .ok_or_else(|| CastError::bad_value(target, format!("{value}")))?
                .to_string();
            (value, name)
        }
        _ => return Err(CastError::mismatch(&value.domain(), target)),
    };
    // The name must still exist in the target mapping; otherwise the cast is a
    // named refusal rather than a silent re-label.
    let name = mapping
        .value_for(&name)
        .map(|_| name)
        .or_else(|| mapping.name_for(value).map(str::to_string))
        .ok_or_else(|| CastError::bad_value(target, format!("{value}")))?;
    Ok(V::Enum { value, name })
}

// -- date/time helpers ------------------------------------------------------

fn parse_date_days(text: &str) -> Result<i32, ()> {
    let mut parts = text.trim().split('-');
    let year: i32 = parts.next().ok_or(())?.parse().map_err(|_| ())?;
    let month: u32 = parts.next().ok_or(())?.parse().map_err(|_| ())?;
    let day: u32 = parts.next().ok_or(())?.parse().map_err(|_| ())?;
    if parts.next().is_some() || !(1..=12).contains(&month) || day == 0 || day > days_in_month(year, month) {
        return Err(());
    }
    Ok(days_from_civil(year, month, day) as i32)
}

fn parse_datetime_seconds(text: &str) -> Option<i64> {
    let (date, time) = text.trim().split_once(' ')?;
    let days = i64::from(parse_date_days(date).ok()?);
    let mut parts = time.split(':');
    let hour: i64 = parts.next()?.parse().ok()?;
    let minute: i64 = parts.next()?.parse().ok()?;
    let second: i64 = parts.next()?.parse().ok()?;
    if parts.next().is_some() || hour > 23 || minute > 59 || second > 59 {
        return None;
    }
    Some(days * 86_400 + hour * 3600 + minute * 60 + second)
}

fn parse_datetime64_ticks(text: &str, precision: u8) -> Option<i64> {
    let (date, time) = text.trim().split_once(' ')?;
    let days = i64::from(parse_date_days(date).ok()?);
    let (time, fraction) = match time.split_once('.') {
        Some((time, fraction)) => (time, fraction),
        None => (time, ""),
    };
    let mut parts = time.split(':');
    let hour: i64 = parts.next()?.parse().ok()?;
    let minute: i64 = parts.next()?.parse().ok()?;
    let second: i64 = parts.next()?.parse().ok()?;
    if parts.next().is_some() || hour > 23 || minute > 59 || second > 59 {
        return None;
    }
    if fraction.len() > precision as usize
        || !fraction.bytes().all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    let mut ticks = days
        .checked_mul(86_400)?
        .checked_add(hour * 3600 + minute * 60 + second)?
        .checked_mul(10i64.pow(u32::from(precision)))?;
    if !fraction.is_empty() {
        let mut padded = fraction.to_string();
        while padded.len() < precision as usize {
            padded.push('0');
        }
        ticks = ticks.checked_add(padded.parse::<i64>().ok()?)?;
    }
    Some(ticks)
}

fn format_date(days: i32) -> String {
    let (year, month, day) = civil_from_days(i64::from(days));
    format!("{year:04}-{month:02}-{day:02}")
}

fn format_datetime(seconds: i64) -> String {
    let days = seconds.div_euclid(86_400);
    let rest = seconds.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02}:{:02}",
        rest / 3600,
        (rest % 3600) / 60,
        rest % 60
    )
}

fn format_datetime64(ticks: i64, precision: u8) -> String {
    let scale = 10i64.pow(u32::from(precision));
    let seconds = ticks.div_euclid(scale);
    let fraction = ticks.rem_euclid(scale);
    let text = format_datetime(seconds);
    if precision == 0 {
        text
    } else {
        format!("{text}.{fraction:0width$}", width = precision as usize)
    }
}

fn is_leap(year: i32) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

fn days_in_month(year: i32, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap(year) => 29,
        2 => 28,
        _ => 0,
    }
}

/// Days since 1970-01-01 from a proleptic Gregorian date (Howard Hinnant).
fn days_from_civil(year: i32, month: u32, day: u32) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let year_of_era = year - era * 400;
    let month = month as i64;
    let day_of_year = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day as i64 - 1;
    let day_of_era = year_of_era as i64 * 365 + year_of_era as i64 / 4 - year_of_era as i64 / 100 + day_of_year;
    i64::from(era) * 146_097 + day_of_era - 719_468
}

fn civil_from_days(days: i64) -> (i32, u32, u32) {
    let days = days + 719_468;
    let era = if days >= 0 { days } else { days - 146_096 } / 146_097;
    let day_of_era = days - era * 146_097;
    let year_of_era = (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let mp = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * mp + 2) / 5 + 1;
    let month = mp + if mp < 10 { 3 } else { -9 };
    let year = year + i64::from(month <= 2);
    (year as i32, month as u32, day as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn int_target(ty: &ValueDomain, value: i128) -> Result<LiteralValue, CastError> {
        cast_value(&LiteralValue::Int128(value), ty)
    }

    #[test]
    fn mixed_sign_widening_matches_clickhouse() {
        assert_eq!(
            implicit_unify(&ValueDomain::Int32, &ValueDomain::Uint32),
            Some(ValueDomain::Int64)
        );
        assert_eq!(
            implicit_unify(&ValueDomain::Int64, &ValueDomain::Uint64),
            Some(ValueDomain::Int128)
        );
        assert_eq!(
            implicit_unify(&ValueDomain::Uint8, &ValueDomain::Uint64),
            Some(ValueDomain::Uint64)
        );
        assert_eq!(
            implicit_unify(&ValueDomain::Float32, &ValueDomain::Int16),
            Some(ValueDomain::Float32)
        );
        assert_eq!(
            implicit_unify(&ValueDomain::Float32, &ValueDomain::Int64),
            Some(ValueDomain::Float64)
        );
    }

    #[test]
    fn nullable_propagates() {
        assert_eq!(
            implicit_unify(
                &ValueDomain::wrap_nullable(ValueDomain::Uint8),
                &ValueDomain::Uint16
            ),
            Some(ValueDomain::wrap_nullable(ValueDomain::Uint16))
        );
    }

    #[test]
    fn narrowing_overflow_is_named() {
        let error = int_target(&ValueDomain::Int8, 300).unwrap_err();
        assert_eq!(error.code, ARGUMENT_OUT_OF_BOUND);
        let error = cast_value(&LiteralValue::String("abc".into()), &ValueDomain::Uint64)
            .unwrap_err();
        assert_eq!(error.code, BAD_ARGUMENTS);
    }

    #[test]
    fn decimals_align_by_scale() {
        assert_eq!(
            implicit_unify(
                &ValueDomain::Decimal {
                    precision: 4,
                    scale: 2
                },
                &ValueDomain::Decimal {
                    precision: 5,
                    scale: 3
                }
            ),
            Some(ValueDomain::Decimal {
                precision: 5,
                scale: 3
            })
        );
    }

    #[test]
    fn datetime64_keeps_precision_and_zone() {
        let zone = spacestorage_types::FixedTimeZone::parse("+03:00").unwrap();
        assert_eq!(
            implicit_unify(
                &ValueDomain::DateTime,
                &ValueDomain::DateTime64 {
                    precision: 6,
                    timezone: Some(zone)
                }
            ),
            Some(ValueDomain::DateTime64 {
                precision: 6,
                timezone: Some(zone)
            })
        );
    }

    #[test]
    fn arrays_compare_element_wise() {
        let left = LiteralValue::Array(vec![LiteralValue::UInt(1), LiteralValue::UInt(2)]);
        let right = LiteralValue::Array(vec![
            LiteralValue::UInt(1),
            LiteralValue::UInt(2),
            LiteralValue::UInt(0),
        ]);
        assert_eq!(compare_values(&left, &right).unwrap(), Ordering::Less);
    }
}
