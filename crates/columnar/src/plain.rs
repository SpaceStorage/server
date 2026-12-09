//! The W1 plain column codec (`contracts/part-format.md` §4.1).
//!
//! The same bytes are used for a part block's `encoded_rows` and for a WAL
//! `InsertBlock` column (`025` T058: "insert block plain columns are the same
//! codec as part columns"), so recovery and part writing cannot diverge.
//!
//! Integers are little-endian and fixed width, `String` is `u32 len | bytes` per
//! row, `FixedString(N)` is exactly `N` zero-padded bytes. The order-preserving
//! *key* encoding is different and lives once in
//! `spacestorage_query::columnar_ir::encode_key`.

use serde::{Deserialize, Serialize};
use spacestorage_query::relational::LiteralValue;
use spacestorage_types::{DecimalValue, Int256, Uint256, ValueDomain};

use crate::error::ColumnarError;

/// One encoded column of one block.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlockColumn {
    pub column_id: u16,
    pub domain: ValueDomain,
    /// The plain encoding of every row in the block.
    pub plain: Vec<u8>,
    /// Per-row null bitmap (`1` = NULL) for a `Nullable` column, one byte per
    /// row. `None` or a zero-length map means no nulls; that keeps every W1/W2
    /// part readable (`025` T164).
    #[serde(default)]
    pub nulls: Option<Vec<u8>>,
}

/// The output of the plain codec for one column: the value bytes plus the
/// optional null bitmap. `LowCardinality` dictionary bytes live in `plain`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodedColumnData {
    pub plain: Vec<u8>,
    pub nulls: Option<Vec<u8>>,
}

/// Whether the column type is a `LowCardinality` wrapper (possibly under one
/// outer `Nullable`).
pub fn is_low_cardinality(domain: &ValueDomain) -> bool {
    matches!(domain.nullable_inner(), ValueDomain::LowCardinality { .. })
}

/// A zero/default value used as the on-disk placeholder for a NULL row. The
/// bitmap says the value is absent; the placeholder only keeps fixed-width
/// column blocks positionally aligned.
pub fn placeholder_value(domain: &ValueDomain) -> LiteralValue {
    match domain.base_domain() {
        ValueDomain::Uint8
        | ValueDomain::Uint16
        | ValueDomain::Uint32
        | ValueDomain::Uint64 => LiteralValue::UInt(0),
        ValueDomain::Int8
        | ValueDomain::Int16
        | ValueDomain::Int32
        | ValueDomain::Int64
        | ValueDomain::Int128
        | ValueDomain::Int256 => LiteralValue::Int(0),
        ValueDomain::Uint128 => LiteralValue::UInt128(0),
        ValueDomain::Uint256 => LiteralValue::UInt256(spacestorage_types::Uint256::from_u128(0)),
        ValueDomain::Float32 => LiteralValue::Float32(0.0),
        ValueDomain::Float64 => LiteralValue::Float(0.0),
        ValueDomain::Bool => LiteralValue::Bool(false),
        ValueDomain::Uuid => LiteralValue::Uuid([0; 16]),
        ValueDomain::Ipv4 => LiteralValue::Ipv4(0),
        ValueDomain::Ipv6 => LiteralValue::Ipv6([0; 16]),
        ValueDomain::Date => LiteralValue::Date(0),
        ValueDomain::Date32 => LiteralValue::Date32(0),
        ValueDomain::DateTime => LiteralValue::DateTime(0),
        ValueDomain::DateTime64 { precision, .. } => LiteralValue::DateTime64 {
            ticks: 0,
            precision: *precision,
        },
        ValueDomain::Decimal { precision, scale } => {
            LiteralValue::Decimal(spacestorage_types::DecimalValue {
                coefficient: spacestorage_types::Int256::from_i128(0),
                precision: *precision,
                scale: *scale,
            })
        }
        ValueDomain::Enum8 { mapping } | ValueDomain::Enum16 { mapping } => {
            let value = mapping.default_value();
            LiteralValue::Enum {
                value,
                name: mapping.name_for(value).unwrap_or_default().to_string(),
            }
        }
        ValueDomain::FixedString { len } => LiteralValue::FixedString(vec![0; *len as usize]),
        ValueDomain::Utf8 | ValueDomain::Bytes => LiteralValue::String(String::new()),
        ValueDomain::Point => LiteralValue::Point([0.0, 0.0]),
        ValueDomain::Ring => LiteralValue::Ring(Vec::new()),
        ValueDomain::Polygon => LiteralValue::Polygon(Vec::new()),
        ValueDomain::MultiPolygon => LiteralValue::MultiPolygon(Vec::new()),
        ValueDomain::Array { .. } => LiteralValue::Array(Vec::new()),
        ValueDomain::Tuple { fields, .. } => LiteralValue::Tuple(
            fields
                .iter()
                .map(placeholder_value)
                .collect::<Vec<_>>(),
        ),
        ValueDomain::Map { .. } => LiteralValue::Map(Vec::new()),
        ValueDomain::Json { .. } => LiteralValue::Json(serde_json::Value::Object(Default::default())),
        ValueDomain::Variant { types, .. } => LiteralValue::Variant {
            type_name: types
                .first()
                .map(ValueDomain::clickhouse_type_name)
                .unwrap_or_else(|| "String".into()),
            value: Box::new(
                types
                    .first()
                    .map(placeholder_value)
                    .unwrap_or(LiteralValue::Null),
            ),
        },
        ValueDomain::Dynamic { .. } => LiteralValue::Dynamic {
            type_name: "Null".into(),
            value: Box::new(LiteralValue::Null),
        },
        ValueDomain::AggregateFunction { function, .. } => LiteralValue::AggregateState {
            function: function.clone(),
            version: spacestorage_types::AGGREGATE_STATE_CODEC_VERSION,
            values: Vec::new(),
        },
        ValueDomain::SimpleAggregateFunction { arg, .. } => placeholder_value(arg),
        _ => LiteralValue::Null,
    }
}


/// The stable WAL `domain` discriminator. It is separate from the part format's
/// `SSB1` `encoding_id`: that describes a block, this describes a column's type.
pub fn domain_tag(domain: ValueDomain) -> Option<u8> {
    Some(match domain {
        ValueDomain::Uint8 => 1,
        ValueDomain::Uint16 => 2,
        ValueDomain::Uint32 => 3,
        ValueDomain::Uint64 => 4,
        ValueDomain::Int8 => 5,
        ValueDomain::Int16 => 6,
        ValueDomain::Int32 => 7,
        ValueDomain::Int64 => 8,
        ValueDomain::Float64 => 9,
        ValueDomain::Utf8 => 10,
        ValueDomain::FixedString { .. } => 11,
        ValueDomain::Date => 12,
        ValueDomain::DateTime => 13,
        ValueDomain::Int128 => 14,
        ValueDomain::Int256 => 15,
        ValueDomain::Uint128 => 16,
        ValueDomain::Uint256 => 17,
        ValueDomain::Float32 => 18,
        ValueDomain::Bool => 19,
        ValueDomain::Uuid => 20,
        ValueDomain::Ipv4 => 21,
        ValueDomain::Ipv6 => 22,
        ValueDomain::Date32 => 23,
        ValueDomain::DateTime64 { .. } => 24,
        ValueDomain::Decimal { .. } => 25,
        ValueDomain::Enum8 { .. } => 26,
        ValueDomain::Enum16 { .. } => 27,
        ValueDomain::Point => 28,
        ValueDomain::Ring => 29,
        ValueDomain::Polygon => 30,
        ValueDomain::MultiPolygon => 31,
        _ => return None,
    })
}

/// Decode a WAL domain tag plus its `FixedString` width.
pub fn domain_from_tag(tag: u8, fixed_len: u16) -> Option<ValueDomain> {
    Some(match tag {
        1 => ValueDomain::Uint8,
        2 => ValueDomain::Uint16,
        3 => ValueDomain::Uint32,
        4 => ValueDomain::Uint64,
        5 => ValueDomain::Int8,
        6 => ValueDomain::Int16,
        7 => ValueDomain::Int32,
        8 => ValueDomain::Int64,
        9 => ValueDomain::Float64,
        10 => ValueDomain::Utf8,
        11 => ValueDomain::FixedString {
            len: fixed_len as u32,
        },
        12 => ValueDomain::Date,
        13 => ValueDomain::DateTime,
        14 => ValueDomain::Int128,
        15 => ValueDomain::Int256,
        16 => ValueDomain::Uint128,
        17 => ValueDomain::Uint256,
        18 => ValueDomain::Float32,
        19 => ValueDomain::Bool,
        20 => ValueDomain::Uuid,
        21 => ValueDomain::Ipv4,
        22 => ValueDomain::Ipv6,
        23 => ValueDomain::Date32,
        28 => ValueDomain::Point,
        29 => ValueDomain::Ring,
        30 => ValueDomain::Polygon,
        31 => ValueDomain::MultiPolygon,
        _ => return None,
    })
}

/// The `FixedString` width a domain carries, else `0`.
pub fn fixed_width(domain: ValueDomain) -> u16 {
    match domain {
        ValueDomain::FixedString { len } => u16::try_from(len).unwrap_or(u16::MAX),
        _ => 0,
    }
}

/// Whether the domain is one of the 13 W1 column types.
pub fn is_w1_domain(domain: ValueDomain) -> bool {
    domain_tag(domain).is_some()
}

/// The exact ClickHouse type spelling (`contracts/wire-refusals.md` §4).
pub fn clickhouse_type_name(domain: ValueDomain) -> String {
    domain.clickhouse_type_name()
}

/// Bytes ClickHouse uses for `Decimal(P, S)` in memory and on the wire.
pub fn decimal_width(precision: u8) -> usize {
    if precision <= 9 {
        4
    } else if precision <= 18 {
        8
    } else if precision <= 38 {
        16
    } else {
        32
    }
}

/// Encode one column. `rows` must all belong to `domain`; a literal of the wrong
/// variant or a `FixedString` longer than its width is refused (`53`), never
/// coerced.
pub fn encode_column(
    domain: ValueDomain,
    rows: &[LiteralValue],
) -> Result<Vec<u8>, ColumnarError> {
    let mut out = Vec::with_capacity(rows.len() * 8);
    for value in rows {
        encode_value(domain.clone(), value, &mut out)?;
    }
    Ok(out)
}

fn mismatch(domain: ValueDomain, value: &LiteralValue) -> ColumnarError {
    ColumnarError::type_mismatch(
        "column_domain",
        format!(
            "domain={} value={:?}",
            domain.report_name(),
            std::mem::discriminant(value)
        ),
    )
}

/// Encode a single typed value, appending to `out`.
pub fn encode_value(
    domain: ValueDomain,
    value: &LiteralValue,
    out: &mut Vec<u8>,
) -> Result<(), ColumnarError> {
    let domain_for_error = domain.clone();
    match (domain, value) {
        (ValueDomain::Uint8, LiteralValue::UInt(v)) => out.push(
            u8::try_from(*v)
                .map_err(|_| ColumnarError::bad_argument("uint8_range", v.to_string()))?,
        ),
        (ValueDomain::Uint16, LiteralValue::UInt(v)) => out.extend_from_slice(
            &u16::try_from(*v)
                .map_err(|_| ColumnarError::bad_argument("uint16_range", v.to_string()))?
                .to_le_bytes(),
        ),
        (ValueDomain::Uint32, LiteralValue::UInt(v)) => out.extend_from_slice(
            &u32::try_from(*v)
                .map_err(|_| ColumnarError::bad_argument("uint32_range", v.to_string()))?
                .to_le_bytes(),
        ),
        (ValueDomain::Uint64, LiteralValue::UInt(v)) => out.extend_from_slice(&v.to_le_bytes()),
        (ValueDomain::Int8, LiteralValue::Int(v)) => out.push(
            i8::try_from(*v)
                .map_err(|_| ColumnarError::bad_argument("int8_range", v.to_string()))?
                as u8,
        ),
        (ValueDomain::Int16, LiteralValue::Int(v)) => out.extend_from_slice(
            &i16::try_from(*v)
                .map_err(|_| ColumnarError::bad_argument("int16_range", v.to_string()))?
                .to_le_bytes(),
        ),
        (ValueDomain::Int32, LiteralValue::Int(v)) => out.extend_from_slice(
            &i32::try_from(*v)
                .map_err(|_| ColumnarError::bad_argument("int32_range", v.to_string()))?
                .to_le_bytes(),
        ),
        (ValueDomain::Int64, LiteralValue::Int(v)) => out.extend_from_slice(&v.to_le_bytes()),
        (ValueDomain::Float64, LiteralValue::Float(v)) => {
            out.extend_from_slice(&v.to_le_bytes())
        }
        (ValueDomain::Utf8, LiteralValue::String(v)) => {
            let bytes = v.as_bytes();
            out.extend_from_slice(
                &u32::try_from(bytes.len())
                    .map_err(|_| ColumnarError::bad_argument("string_too_long", "u32"))?
                    .to_le_bytes(),
            );
            out.extend_from_slice(bytes);
        }
        (ValueDomain::FixedString { len }, LiteralValue::FixedString(v)) => {
            let width = len as usize;
            if v.len() > width {
                return Err(ColumnarError::bad_argument(
                    "fixedstring_overlong",
                    format!("len={len} value_len={}", v.len()),
                ));
            }
            out.extend_from_slice(v);
            out.resize(out.len() + (width - v.len()), 0);
        }
        (ValueDomain::Date, LiteralValue::Date(days)) => out.extend_from_slice(
            &u16::try_from(*days)
                .map_err(|_| ColumnarError::bad_argument("date_range", days.to_string()))?
                .to_le_bytes(),
        ),
        (ValueDomain::DateTime, LiteralValue::DateTime(seconds)) => out.extend_from_slice(
            &u32::try_from(*seconds)
                .map_err(|_| ColumnarError::bad_argument("datetime_range", seconds.to_string()))?
                .to_le_bytes(),
        ),
        (ValueDomain::Uint128, LiteralValue::UInt128(v)) => {
            out.extend_from_slice(&v.to_le_bytes())
        }
        (ValueDomain::Int128, LiteralValue::Int128(v)) => {
            out.extend_from_slice(&v.to_le_bytes())
        }
        (ValueDomain::Uint256, LiteralValue::UInt256(v)) => {
            out.extend_from_slice(&v.to_le_bytes())
        }
        (ValueDomain::Int256, LiteralValue::Int256(v)) => {
            out.extend_from_slice(&v.to_le_bytes())
        }
        (ValueDomain::Float32, LiteralValue::Float32(v)) => {
            out.extend_from_slice(&v.to_le_bytes())
        }
        (ValueDomain::Bool, LiteralValue::Bool(v)) => out.push(u8::from(*v)),
        (ValueDomain::Uuid, LiteralValue::Uuid(v)) => out.extend_from_slice(v),
        (ValueDomain::Ipv4, LiteralValue::Ipv4(v)) => out.extend_from_slice(&v.to_le_bytes()),
        (ValueDomain::Ipv6, LiteralValue::Ipv6(v)) => out.extend_from_slice(v),
        (ValueDomain::Date32, LiteralValue::Date32(v)) => {
            out.extend_from_slice(&v.to_le_bytes())
        }
        (ValueDomain::DateTime64 { .. }, LiteralValue::DateTime64 { ticks, .. }) => {
            out.extend_from_slice(&ticks.to_le_bytes())
        }
        (ValueDomain::Decimal { precision, scale }, LiteralValue::Decimal(v)) => {
            if v.precision != precision || v.scale != scale {
                return Err(ColumnarError::bad_argument(
                    "decimal_domain",
                    format!(
                        "value is Decimal({}, {}) but column is Decimal({precision}, {scale})",
                        v.precision, v.scale
                    ),
                ));
            }
            v.check_range().map_err(|error| {
                ColumnarError::bad_argument("decimal_range", error.to_string())
            })?;
            let width = decimal_width(precision);
            out.extend_from_slice(&v.coefficient.to_le_bytes()[..width]);
        }
        (ValueDomain::Enum8 { mapping }, LiteralValue::Enum { value, name }) => {
            check_enum(&mapping, *value, name)?;
            out.push(
                i8::try_from(*value)
                    .map_err(|_| ColumnarError::bad_argument("enum8_range", value.to_string()))?
                    as u8,
            );
        }
        (ValueDomain::Enum16 { mapping }, LiteralValue::Enum { value, name }) => {
            check_enum(&mapping, *value, name)?;
            out.extend_from_slice(&value.to_le_bytes());
        }
        (ValueDomain::Point, LiteralValue::Point(point)) => {
            out.extend_from_slice(&point[0].to_le_bytes());
            out.extend_from_slice(&point[1].to_le_bytes());
        }
        (ValueDomain::Ring, LiteralValue::Ring(points)) => encode_points(points, out),
        (ValueDomain::Polygon, LiteralValue::Polygon(rings)) => {
            out.extend_from_slice(&(rings.len() as u64).to_le_bytes());
            for ring in rings {
                encode_points(ring, out);
            }
        }
        (ValueDomain::MultiPolygon, LiteralValue::MultiPolygon(polygons)) => {
            out.extend_from_slice(&(polygons.len() as u64).to_le_bytes());
            for polygon in polygons {
                out.extend_from_slice(&(polygon.len() as u64).to_le_bytes());
                for ring in polygon {
                    encode_points(ring, out);
                }
            }
        }
        (ValueDomain::Array { inner, .. }, LiteralValue::Array(items)) => {
            out.extend_from_slice(
                &u32::try_from(items.len())
                    .map_err(|_| ColumnarError::bad_argument("array_too_long", "u32"))?
                    .to_le_bytes(),
            );
            for item in items {
                encode_element(inner.as_ref(), item, out)?;
            }
        }
        (ValueDomain::Tuple { fields, .. }, LiteralValue::Tuple(items)) => {
            if fields.len() != items.len() {
                return Err(ColumnarError::bad_argument(
                    "tuple_arity",
                    format!("domain has {} fields, value has {}", fields.len(), items.len()),
                ));
            }
            for (field, item) in fields.iter().zip(items.iter()) {
                encode_element(field, item, out)?;
            }
        }
        (ValueDomain::Map { key, value: val, .. }, LiteralValue::Map(pairs)) => {
            out.extend_from_slice(
                &u32::try_from(pairs.len())
                    .map_err(|_| ColumnarError::bad_argument("map_too_long", "u32"))?
                    .to_le_bytes(),
            );
            for (k, v) in pairs {
                encode_element(key.as_ref(), k, out)?;
                encode_element(val.as_ref(), v, out)?;
            }
        }
        (ValueDomain::Json { .. }, LiteralValue::Json(value)) => {
            let text = serde_json::to_vec(value).map_err(|error| {
                ColumnarError::bad_argument("json_encode", error.to_string())
            })?;
            out.extend_from_slice(
                &u32::try_from(text.len())
                    .map_err(|_| ColumnarError::bad_argument("json_too_long", "u32"))?
                    .to_le_bytes(),
            );
            out.extend_from_slice(&text);
        }
        (ValueDomain::Variant { .. } | ValueDomain::Dynamic { .. }, LiteralValue::Variant { type_name, value })
        | (ValueDomain::Variant { .. } | ValueDomain::Dynamic { .. }, LiteralValue::Dynamic { type_name, value }) => {
            encode_tagged_value(type_name, value, out)?;
        }
        (
            ValueDomain::AggregateFunction { function, .. },
            LiteralValue::AggregateState {
                function: stored,
                version,
                values,
            },
        ) => {
            if !function.eq_ignore_ascii_case(stored) {
                return Err(ColumnarError::bad_argument(
                    "aggregate_state_function",
                    format!("column is {function} but the state is {stored}"),
                ));
            }
            let payload = serde_json::to_vec(&(stored, version, values)).map_err(|error| {
                ColumnarError::bad_argument("aggregate_state_encode", error.to_string())
            })?;
            out.push(*version);
            out.extend_from_slice(
                &u32::try_from(payload.len())
                    .map_err(|_| ColumnarError::bad_argument("aggregate_state_too_long", "u32"))?
                    .to_le_bytes(),
            );
            out.extend_from_slice(&payload);
        }
        (ValueDomain::SimpleAggregateFunction { arg, .. }, value) => {
            encode_value((*arg).clone(), value, out)?;
        }
        _ => return Err(mismatch(domain_for_error, value)),
    }
    Ok(())
}

/// Encode one element inside a composite value. A `Nullable` element carries
/// its own 1-byte flag inline so arrays/tuples/maps keep per-element nulls; the
/// placeholder is still written for a null so variable-width framing stays
/// self-describing.
fn encode_element(
    domain: &ValueDomain,
    value: &LiteralValue,
    out: &mut Vec<u8>,
) -> Result<(), ColumnarError> {
    match domain {
        ValueDomain::Nullable { inner } => match value {
            LiteralValue::Null => {
                out.push(1);
                encode_value((**inner).clone(), &placeholder_value(inner), out)
            }
            other => {
                out.push(0);
                encode_value((**inner).clone(), other, out)
            }
        },
        ValueDomain::LowCardinality { inner, .. } => encode_element(inner, value, out),
        _ => encode_value(domain.clone(), value, out),
    }
}

/// Encode a `Variant`/`Dynamic` value: the declared tag, the inner value's
/// exact domain and the value bytes (`025` FR-CH-053). The tag survives a part
/// write/read/merge unchanged; the domain lets the decoder restore the branch.
fn encode_tagged_value(
    type_name: &str,
    value: &LiteralValue,
    out: &mut Vec<u8>,
) -> Result<(), ColumnarError> {
    let tag = type_name.as_bytes();
    out.extend_from_slice(
        &u32::try_from(tag.len())
            .map_err(|_| ColumnarError::bad_argument("variant_tag_too_long", "u32"))?
            .to_le_bytes(),
    );
    out.extend_from_slice(tag);
    let domain = value.domain();
    let domain = serde_json::to_vec(&domain).map_err(|error| {
        ColumnarError::bad_argument("variant_domain", error.to_string())
    })?;
    out.extend_from_slice(
        &u32::try_from(domain.len())
            .map_err(|_| ColumnarError::bad_argument("variant_domain_too_long", "u32"))?
            .to_le_bytes(),
    );
    out.extend_from_slice(&domain);
    encode_value(value.domain(), value, out)
}

/// Decode a tagged `Variant`/`Dynamic` payload (see [`encode_tagged_value`]).
fn decode_tagged_value(
    bytes: &[u8],
    cursor: &mut usize,
    variant: bool,
) -> Result<LiteralValue, ColumnarError> {
    let tag_len = u32::from_le_bytes(take(bytes, cursor, 4)?.try_into().unwrap()) as usize;
    let type_name = String::from_utf8(take(bytes, cursor, tag_len)?.to_vec()).map_err(|_| {
        ColumnarError::Format {
            what: "variant_tag".into(),
            detail: "tag is not UTF-8".into(),
        }
    })?;
    let domain_len = u32::from_le_bytes(take(bytes, cursor, 4)?.try_into().unwrap()) as usize;
    let domain: ValueDomain =
        serde_json::from_slice(take(bytes, cursor, domain_len)?).map_err(|error| {
            ColumnarError::Format {
                what: "variant_domain".into(),
                detail: error.to_string(),
            }
        })?;
    let value = decode_value(domain, bytes, cursor)?;
    Ok(if variant {
        LiteralValue::Variant {
            type_name,
            value: Box::new(value),
        }
    } else {
        LiteralValue::Dynamic {
            type_name,
            value: Box::new(value),
        }
    })
}

/// Decode a whole column of `rows` values.
pub fn decode_column(
    domain: ValueDomain,
    plain: &[u8],
    rows: usize,
) -> Result<Vec<LiteralValue>, ColumnarError> {
    let mut cursor = 0usize;
    let mut out = Vec::with_capacity(rows);
    for _ in 0..rows {
        out.push(decode_value(domain.clone(), plain, &mut cursor)?);
    }
    if cursor != plain.len() {
        return Err(ColumnarError::Format {
            what: "plain_column".into(),
            detail: format!(
                "domain={} rows={} consumed={} len={}",
                domain.clone().report_name(),
                rows,
                cursor,
                plain.len()
            ),
        });
    }
    Ok(out)
}

/// Encode one column, honouring the `Nullable` / `LowCardinality` wrappers.
///
/// * `Nullable(T)` produces a per-row bitmap (`1` = NULL) and encodes a
///   zero/default placeholder for NULL rows so fixed-width domains stay
///   positionally aligned (`FR-CH-047`).
/// * `LowCardinality(T)` produces a per-block dictionary plus `u32` indices; a
///   dictionary larger than the declared bound is refused by name rather than
///   silently promoting the column (`FR-CH-048`).
/// * A plain domain is exactly [`encode_column`] with `nulls = None`.
pub fn encode_column_data(
    domain: &ValueDomain,
    rows: &[LiteralValue],
) -> Result<EncodedColumnData, ColumnarError> {
    match domain {
        ValueDomain::Nullable { inner } => {
            let mut nulls = vec![0u8; rows.len()];
            let mut values = Vec::with_capacity(rows.len());
            for (index, row) in rows.iter().enumerate() {
                if matches!(row, LiteralValue::Null) {
                    nulls[index] = 1;
                    values.push(placeholder_value(inner));
                } else {
                    values.push(row.clone());
                }
            }
            let encoded = encode_column_data(inner, &values)?;
            Ok(EncodedColumnData {
                plain: encoded.plain,
                nulls: Some(nulls),
            })
        }
        ValueDomain::LowCardinality {
            inner,
            max_dictionary,
        } => encode_low_cardinality(inner, *max_dictionary, rows),
        plain => Ok(EncodedColumnData {
            plain: encode_column(plain.clone(), rows)?,
            nulls: None,
        }),
    }
}

/// Magic prefix that marks a dictionary-encoded `LowCardinality(T)` column.
///
/// A part written before the column was declared `LowCardinality` holds the
/// plain `T` stream. The decoder treats a block without this magic as a plain
/// stream, so an old part stays readable under the new catalog type instead of
/// being misread as a huge dictionary (`025` T165).
const LOW_CARDINALITY_MAGIC: [u8; 4] = *b"LCD1";

fn encode_low_cardinality(
    inner: &ValueDomain,
    max_dictionary: u32,
    rows: &[LiteralValue],
) -> Result<EncodedColumnData, ColumnarError> {
    let mut dictionary: Vec<LiteralValue> = Vec::new();
    let mut indices: Vec<u32> = Vec::with_capacity(rows.len());
    for row in rows {
        let position = match dictionary.iter().position(|existing| existing == row) {
            Some(position) => position,
            None => {
                if dictionary.len() as u64 >= u64::from(max_dictionary) {
                    return Err(ColumnarError::bad_argument(
                        "low_cardinality_bound",
                        format!(
                            "domain={} max_dictionary={max_dictionary}",
                            inner.clickhouse_type_name()
                        ),
                    ));
                }
                dictionary.push(row.clone());
                dictionary.len() - 1
            }
        };
        indices.push(u32::try_from(position).map_err(|_| {
            ColumnarError::bad_argument("low_cardinality_bound", "dictionary index overflow")
        })?);
    }
    let dictionary_plain = encode_column(inner.clone(), &dictionary)?;
    let mut plain = Vec::with_capacity(8 + dictionary_plain.len() + indices.len() * 4);
    plain.extend_from_slice(&LOW_CARDINALITY_MAGIC);
    plain.extend_from_slice(&(dictionary.len() as u32).to_le_bytes());
    plain.extend_from_slice(&dictionary_plain);
    for index in indices {
        plain.extend_from_slice(&index.to_le_bytes());
    }
    Ok(EncodedColumnData {
        plain,
        nulls: None,
    })
}

/// Decode one column encoded by [`encode_column_data`].
pub fn decode_column_data(
    domain: &ValueDomain,
    plain: &[u8],
    nulls: Option<&[u8]>,
    rows: usize,
) -> Result<Vec<LiteralValue>, ColumnarError> {
    match domain {
        ValueDomain::Nullable { inner } => {
            let mut values = decode_column_data(inner, plain, None, rows)?;
            if let Some(bitmap) = nulls {
                if bitmap.len() != rows {
                    return Err(ColumnarError::Format {
                        what: "null_bitmap".into(),
                        detail: format!("rows={rows} bitmap={}", bitmap.len()),
                    });
                }
                for (index, flag) in bitmap.iter().enumerate() {
                    match flag {
                        0 => {}
                        1 => values[index] = LiteralValue::Null,
                        other => {
                            return Err(ColumnarError::Format {
                                what: "null_bitmap".into(),
                                detail: format!("row={index} flag={other} is not 0/1"),
                            })
                        }
                    }
                }
            }
            Ok(values)
        }
        ValueDomain::LowCardinality { inner, .. } => decode_low_cardinality(inner, plain, rows),
        plain_domain => decode_column(plain_domain.clone(), plain, rows),
    }
}

fn decode_low_cardinality(
    inner: &ValueDomain,
    plain: &[u8],
    rows: usize,
) -> Result<Vec<LiteralValue>, ColumnarError> {
    // A part from before the column became `LowCardinality` is a plain `T`
    // stream; read it as such instead of failing the whole table (`T165`).
    if !plain.starts_with(&LOW_CARDINALITY_MAGIC) {
        return decode_column_data(inner, plain, None, rows);
    }
    let mut cursor = LOW_CARDINALITY_MAGIC.len();
    let dictionary_len =
        u32::from_le_bytes(take(plain, &mut cursor, 4)?.try_into().unwrap()) as usize;
    let mut dictionary = Vec::with_capacity(dictionary_len);
    for _ in 0..dictionary_len {
        dictionary.push(decode_value(inner.clone(), plain, &mut cursor)?);
    }
    let mut out = Vec::with_capacity(rows);
    for row in 0..rows {
        let index = u32::from_le_bytes(take(plain, &mut cursor, 4)?.try_into().unwrap());
        let value = dictionary
            .get(index as usize)
            .ok_or_else(|| ColumnarError::Format {
                what: "low_cardinality_index".into(),
                detail: format!("row={row} index={index} dictionary={dictionary_len}"),
            })?;
        out.push(value.clone());
    }
    if cursor != plain.len() {
        return Err(ColumnarError::Format {
            what: "low_cardinality_column".into(),
            detail: format!(
                "domain={} rows={rows} consumed={cursor} len={}",
                inner.report_name(),
                plain.len()
            ),
        });
    }
    Ok(out)
}

fn take<'a>(
    bytes: &'a [u8],
    cursor: &mut usize,
    len: usize,
) -> Result<&'a [u8], ColumnarError> {
    let end = cursor
        .checked_add(len)
        .ok_or_else(|| ColumnarError::Format {
            what: "plain_column".into(),
            detail: "offset overflow".into(),
        })?;
    if end > bytes.len() {
        return Err(ColumnarError::Format {
            what: "plain_column".into(),
            detail: format!("short read at {cursor}: need {len}, have {}", bytes.len()),
        });
    }
    let slice = &bytes[*cursor..end];
    *cursor = end;
    Ok(slice)
}

/// Decode a single typed value.
pub fn decode_value(
    domain: ValueDomain,
    bytes: &[u8],
    cursor: &mut usize,
) -> Result<LiteralValue, ColumnarError> {
    Ok(match domain {
        ValueDomain::Uint8 => LiteralValue::UInt(take(bytes, cursor, 1)?[0] as u64),
        ValueDomain::Uint16 => LiteralValue::UInt(u16::from_le_bytes(
            take(bytes, cursor, 2)?.try_into().unwrap(),
        ) as u64),
        ValueDomain::Uint32 => LiteralValue::UInt(u32::from_le_bytes(
            take(bytes, cursor, 4)?.try_into().unwrap(),
        ) as u64),
        ValueDomain::Uint64 => LiteralValue::UInt(u64::from_le_bytes(
            take(bytes, cursor, 8)?.try_into().unwrap(),
        )),
        ValueDomain::Int8 => LiteralValue::Int(i8::from_le_bytes(
            take(bytes, cursor, 1)?.try_into().unwrap(),
        ) as i64),
        ValueDomain::Int16 => LiteralValue::Int(i16::from_le_bytes(
            take(bytes, cursor, 2)?.try_into().unwrap(),
        ) as i64),
        ValueDomain::Int32 => LiteralValue::Int(i32::from_le_bytes(
            take(bytes, cursor, 4)?.try_into().unwrap(),
        ) as i64),
        ValueDomain::Int64 => LiteralValue::Int(i64::from_le_bytes(
            take(bytes, cursor, 8)?.try_into().unwrap(),
        )),
        ValueDomain::Float64 => LiteralValue::Float(f64::from_le_bytes(
            take(bytes, cursor, 8)?.try_into().unwrap(),
        )),
        ValueDomain::Utf8 => {
            let len = u32::from_le_bytes(take(bytes, cursor, 4)?.try_into().unwrap()) as usize;
            let raw = take(bytes, cursor, len)?;
            LiteralValue::String(
                std::str::from_utf8(raw)
                    .map_err(|error| ColumnarError::Format {
                        what: "plain_column".into(),
                        detail: format!("utf8: {error}"),
                    })?
                    .to_string(),
            )
        }
        ValueDomain::FixedString { len } => {
            LiteralValue::FixedString(take(bytes, cursor, len as usize)?.to_vec())
        }
        ValueDomain::Date => LiteralValue::Date(
            i32::from(u16::from_le_bytes(take(bytes, cursor, 2)?.try_into().unwrap())),
        ),
        ValueDomain::DateTime => LiteralValue::DateTime(
            i64::from(u32::from_le_bytes(take(bytes, cursor, 4)?.try_into().unwrap())),
        ),
        ValueDomain::Uint128 => LiteralValue::UInt128(u128::from_le_bytes(
            take(bytes, cursor, 16)?.try_into().unwrap(),
        )),
        ValueDomain::Int128 => LiteralValue::Int128(i128::from_le_bytes(
            take(bytes, cursor, 16)?.try_into().unwrap(),
        )),
        ValueDomain::Uint256 => LiteralValue::UInt256(Uint256::from_le_bytes(
            take(bytes, cursor, 32)?.try_into().unwrap(),
        )),
        ValueDomain::Int256 => LiteralValue::Int256(Int256::from_le_bytes(
            take(bytes, cursor, 32)?.try_into().unwrap(),
        )),
        ValueDomain::Float32 => LiteralValue::Float32(f32::from_le_bytes(
            take(bytes, cursor, 4)?.try_into().unwrap(),
        )),
        ValueDomain::Bool => LiteralValue::Bool(match take(bytes, cursor, 1)?[0] {
            0 => false,
            1 => true,
            other => {
                return Err(ColumnarError::Format {
                    what: "plain_column".into(),
                    detail: format!("Bool byte {other} is not 0/1"),
                })
            }
        }),
        ValueDomain::Uuid => LiteralValue::Uuid(take(bytes, cursor, 16)?.try_into().unwrap()),
        ValueDomain::Ipv4 => LiteralValue::Ipv4(u32::from_le_bytes(
            take(bytes, cursor, 4)?.try_into().unwrap(),
        )),
        ValueDomain::Ipv6 => LiteralValue::Ipv6(take(bytes, cursor, 16)?.try_into().unwrap()),
        ValueDomain::Date32 => LiteralValue::Date32(i32::from_le_bytes(
            take(bytes, cursor, 4)?.try_into().unwrap(),
        )),
        ValueDomain::DateTime64 { precision, .. } => LiteralValue::DateTime64 {
            ticks: i64::from_le_bytes(take(bytes, cursor, 8)?.try_into().unwrap()),
            precision,
        },
        ValueDomain::Decimal { precision, scale } => {
            let width = decimal_width(precision);
            let raw = take(bytes, cursor, width)?;
            let mut full = [if raw.last().is_some_and(|byte| byte & 0x80 != 0) {
                0xFF
            } else {
                0
            }; 32];
            full[..width].copy_from_slice(raw);
            LiteralValue::Decimal(DecimalValue {
                coefficient: Int256::from_le_bytes(full),
                precision,
                scale,
            })
        }
        ValueDomain::Enum8 { mapping } => {
            let value = i16::from(take(bytes, cursor, 1)?[0] as i8);
            LiteralValue::Enum {
                value,
                name: mapping
                    .name_for(value)
                    .ok_or_else(|| ColumnarError::Format {
                        what: "enum_value".into(),
                        detail: format!("Enum8 value {value} is not declared"),
                    })?
                    .to_string(),
            }
        }
        ValueDomain::Enum16 { mapping } => {
            let value = i16::from_le_bytes(take(bytes, cursor, 2)?.try_into().unwrap());
            LiteralValue::Enum {
                value,
                name: mapping
                    .name_for(value)
                    .ok_or_else(|| ColumnarError::Format {
                        what: "enum_value".into(),
                        detail: format!("Enum16 value {value} is not declared"),
                    })?
                    .to_string(),
            }
        }
        ValueDomain::Point => LiteralValue::Point([
            f64::from_le_bytes(take(bytes, cursor, 8)?.try_into().unwrap()),
            f64::from_le_bytes(take(bytes, cursor, 8)?.try_into().unwrap()),
        ]),
        ValueDomain::Ring => LiteralValue::Ring(decode_points(bytes, cursor)?),
        ValueDomain::Polygon => {
            let count = u64::from_le_bytes(take(bytes, cursor, 8)?.try_into().unwrap());
            let mut rings = Vec::with_capacity(count as usize);
            for _ in 0..count {
                rings.push(decode_points(bytes, cursor)?);
            }
            LiteralValue::Polygon(rings)
        }
        ValueDomain::MultiPolygon => {
            let count = u64::from_le_bytes(take(bytes, cursor, 8)?.try_into().unwrap());
            let mut polygons = Vec::with_capacity(count as usize);
            for _ in 0..count {
                let rings = u64::from_le_bytes(take(bytes, cursor, 8)?.try_into().unwrap());
                let mut polygon = Vec::with_capacity(rings as usize);
                for _ in 0..rings {
                    polygon.push(decode_points(bytes, cursor)?);
                }
                polygons.push(polygon);
            }
            LiteralValue::MultiPolygon(polygons)
        }
        ValueDomain::Array { inner, .. } => {
            let count = u32::from_le_bytes(take(bytes, cursor, 4)?.try_into().unwrap()) as usize;
            let mut items = Vec::with_capacity(count.min(1 << 20));
            for _ in 0..count {
                items.push(decode_element(inner.as_ref(), bytes, cursor)?);
            }
            LiteralValue::Array(items)
        }
        ValueDomain::Tuple { fields, .. } => {
            let mut items = Vec::with_capacity(fields.len());
            for field in &fields {
                items.push(decode_element(field, bytes, cursor)?);
            }
            LiteralValue::Tuple(items)
        }
        ValueDomain::Map { key, value, .. } => {
            let count = u32::from_le_bytes(take(bytes, cursor, 4)?.try_into().unwrap()) as usize;
            let mut pairs = Vec::with_capacity(count.min(1 << 20));
            for _ in 0..count {
                let k = decode_element(key.as_ref(), bytes, cursor)?;
                let v = decode_element(value.as_ref(), bytes, cursor)?;
                pairs.push((k, v));
            }
            LiteralValue::Map(pairs)
        }
        ValueDomain::Json { .. } => {
            let len = u32::from_le_bytes(take(bytes, cursor, 4)?.try_into().unwrap()) as usize;
            let raw = take(bytes, cursor, len)?;
            LiteralValue::Json(serde_json::from_slice(raw).map_err(|error| {
                ColumnarError::Format {
                    what: "json_value".into(),
                    detail: error.to_string(),
                }
            })?)
        }
        ValueDomain::Variant { .. } => decode_tagged_value(bytes, cursor, true)?,
        ValueDomain::Dynamic { .. } => decode_tagged_value(bytes, cursor, false)?,
        ValueDomain::AggregateFunction { function, .. } => {
            let version = take(bytes, cursor, 1)?[0];
            let len = u32::from_le_bytes(take(bytes, cursor, 4)?.try_into().unwrap()) as usize;
            let raw = take(bytes, cursor, len)?;
            let (stored, payload_version, values): (String, u8, Vec<LiteralValue>) =
                serde_json::from_slice(raw).map_err(|error| ColumnarError::Format {
                    what: "aggregate_state".into(),
                    detail: error.to_string(),
                })?;
            if !stored.eq_ignore_ascii_case(&function) || payload_version != version {
                return Err(ColumnarError::Format {
                    what: "aggregate_state".into(),
                    detail: format!(
                        "column is {function} v{} but the state is {stored} v{payload_version}",
                        version
                    ),
                });
            }
            LiteralValue::AggregateState {
                function: stored,
                version,
                values,
            }
        }
        ValueDomain::SimpleAggregateFunction { arg, .. } => {
            decode_value((*arg).clone(), bytes, cursor)?
        }
        _ => {
            return Err(ColumnarError::type_mismatch(
                "column_domain",
                format!("domain={}", domain.report_name()),
            ));
        }
    })
}

/// Decode one element inside a composite value, honouring an inline
/// `Nullable` flag written by [`encode_element`].
fn decode_element(
    domain: &ValueDomain,
    bytes: &[u8],
    cursor: &mut usize,
) -> Result<LiteralValue, ColumnarError> {
    match domain {
        ValueDomain::Nullable { inner } => {
            let flag = take(bytes, cursor, 1)?[0];
            let value = decode_value((**inner).clone(), bytes, cursor)?;
            match flag {
                0 => Ok(value),
                1 => Ok(LiteralValue::Null),
                other => Err(ColumnarError::Format {
                    what: "plain_column".into(),
                    detail: format!("composite Nullable flag {other} is not 0/1"),
                }),
            }
        }
        ValueDomain::LowCardinality { inner, .. } => decode_element(inner, bytes, cursor),
        _ => decode_value(domain.clone(), bytes, cursor),
    }
}

/// The encoded row width for a fixed-width domain, or `None` for `String`.
pub fn fixed_row_width(domain: ValueDomain) -> Option<usize> {
    Some(match domain {
        ValueDomain::Uint8 | ValueDomain::Int8 => 1,
        ValueDomain::Uint16 | ValueDomain::Int16 | ValueDomain::Date => 2,
        ValueDomain::Uint32 | ValueDomain::Int32 | ValueDomain::DateTime => 4,
        ValueDomain::Uint64 | ValueDomain::Int64 | ValueDomain::Float64 => 8,
        ValueDomain::FixedString { len } => len as usize,
        ValueDomain::Int128 | ValueDomain::Uint128 => 16,
        ValueDomain::Int256 | ValueDomain::Uint256 => 32,
        ValueDomain::Float32 | ValueDomain::Date32 | ValueDomain::Ipv4 => 4,
        ValueDomain::Bool => 1,
        ValueDomain::Uuid | ValueDomain::Ipv6 | ValueDomain::Point => 16,
        ValueDomain::DateTime64 { .. } => 8,
        ValueDomain::Decimal { precision, .. } => decimal_width(precision),
        ValueDomain::Enum8 { .. } => 1,
        ValueDomain::Enum16 { .. } => 2,
        ValueDomain::Utf8
        | ValueDomain::Ring
        | ValueDomain::Polygon
        | ValueDomain::MultiPolygon => return None,
        /// A NULL row still stores the inner placeholder, so the bitmap does not
        /// change the fixed row width.
        ValueDomain::Nullable { inner } => return fixed_row_width((*inner).clone()),
        /// Dictionary + indices is variable width, never a fixed row.
        ValueDomain::LowCardinality { .. } => return None,
        // Bounded JSON / tagged Variant/Dynamic / aggregate states are
        // variable-width.
        ValueDomain::Json { .. }
        | ValueDomain::Variant { .. }
        | ValueDomain::Dynamic { .. }
        | ValueDomain::AggregateFunction { .. } => return None,
        ValueDomain::SimpleAggregateFunction { arg, .. } => {
            return fixed_row_width((*arg).clone())
        }
        _ => return None,
    })
}

fn check_enum(
    mapping: &spacestorage_types::EnumMapping,
    value: i16,
    name: &str,
) -> Result<(), ColumnarError> {
    if mapping.name_for(value) == Some(name) {
        Ok(())
    } else {
        Err(ColumnarError::bad_argument(
            "enum_value",
            format!("Enum value {value} is not declared as {name:?}"),
        ))
    }
}

fn encode_points(points: &[[f64; 2]], out: &mut Vec<u8>) {
    out.extend_from_slice(&(points.len() as u64).to_le_bytes());
    for point in points {
        out.extend_from_slice(&point[0].to_le_bytes());
        out.extend_from_slice(&point[1].to_le_bytes());
    }
}

fn decode_points(bytes: &[u8], cursor: &mut usize) -> Result<Vec<[f64; 2]>, ColumnarError> {
    let count = u64::from_le_bytes(take(bytes, cursor, 8)?.try_into().unwrap());
    let mut points = Vec::with_capacity(count as usize);
    for _ in 0..count {
        points.push([
            f64::from_le_bytes(take(bytes, cursor, 8)?.try_into().unwrap()),
            f64::from_le_bytes(take(bytes, cursor, 8)?.try_into().unwrap()),
        ]);
    }
    Ok(points)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn domain_values(domain: ValueDomain) -> Vec<LiteralValue> {
        match domain {
            ValueDomain::Uint8 => vec![LiteralValue::UInt(0), LiteralValue::UInt(255)],
            ValueDomain::Uint16 => vec![LiteralValue::UInt(0), LiteralValue::UInt(65_535)],
            ValueDomain::Uint32 => vec![LiteralValue::UInt(0), LiteralValue::UInt(4_000_000_000)],
            ValueDomain::Uint64 => vec![LiteralValue::UInt(0), LiteralValue::UInt(u64::MAX)],
            ValueDomain::Int8 => vec![LiteralValue::Int(-128), LiteralValue::Int(127)],
            ValueDomain::Int16 => vec![LiteralValue::Int(-32_768), LiteralValue::Int(32_767)],
            ValueDomain::Int32 => vec![LiteralValue::Int(-2_000_000_000), LiteralValue::Int(2_000_000_000)],
            ValueDomain::Int64 => vec![LiteralValue::Int(i64::MIN), LiteralValue::Int(i64::MAX)],
            ValueDomain::Float64 => vec![LiteralValue::Float(-1.5), LiteralValue::Float(2.25)],
            ValueDomain::Utf8 => vec![
                LiteralValue::String(String::new()),
                LiteralValue::String("hello".into()),
            ],
            ValueDomain::FixedString { len: 4 } => vec![
                LiteralValue::FixedString(vec![b'a']),
                LiteralValue::FixedString(vec![b'a', b'b', b'c', b'd']),
            ],
            ValueDomain::Date => vec![LiteralValue::Date(0), LiteralValue::Date(20_454)],
            ValueDomain::DateTime => {
                vec![LiteralValue::DateTime(0), LiteralValue::DateTime(1_800_000_000)]
            }
            _ => unreachable!(),
        }
    }

    const W1_DOMAINS: [ValueDomain; 13] = [
        ValueDomain::Uint8,
        ValueDomain::Uint16,
        ValueDomain::Uint32,
        ValueDomain::Uint64,
        ValueDomain::Int8,
        ValueDomain::Int16,
        ValueDomain::Int32,
        ValueDomain::Int64,
        ValueDomain::Float64,
        ValueDomain::Utf8,
        ValueDomain::FixedString { len: 4 },
        ValueDomain::Date,
        ValueDomain::DateTime,
    ];

    /// Every W1 domain round-trips through the shared plain codec.
    #[test]
    fn plain_codec_round_trips_every_w1_domain() {
        for domain in W1_DOMAINS {
            let values = domain_values(domain.clone());
            let encoded = encode_column(domain.clone(), &values).unwrap();
            let decoded = decode_column(domain.clone(), &encoded, values.len()).unwrap();
            // A short FixedString is zero-padded on write.
            if let ValueDomain::FixedString { len } = &domain {
                for value in &decoded {
                    if let LiteralValue::FixedString(bytes) = value {
                        assert_eq!(bytes.len(), *len as usize);
                    }
                }
            } else {
                assert_eq!(decoded, values, "{domain:?}");
            }
            assert_eq!(domain_from_tag(domain_tag(domain.clone()).unwrap(), fixed_width(domain.clone())), Some(domain.clone()));
        }
    }

    #[test]
    fn overlong_fixedstring_is_refused() {
        let error = encode_column(
            ValueDomain::FixedString { len: 2 },
            &[LiteralValue::FixedString(vec![b'a', b'b', b'c'])],
        )
        .unwrap_err();
        assert_eq!(error.code(), 36);
    }

    #[test]
    fn short_plain_column_is_a_format_error() {
        let encoded = encode_column(ValueDomain::Uint32, &[LiteralValue::UInt(7)]).unwrap();
        let error = decode_column(ValueDomain::Uint32, &encoded[..3], 1).unwrap_err();
        assert!(matches!(error, ColumnarError::Format { .. }));
    }
}
