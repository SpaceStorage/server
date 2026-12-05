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
use spacestorage_types::ValueDomain;

use crate::error::ColumnarError;

/// One encoded column of one block.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlockColumn {
    pub column_id: u16,
    pub domain: ValueDomain,
    /// The plain encoding of every row in the block.
    pub plain: Vec<u8>,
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
    match domain {
        ValueDomain::Uint8 => "UInt8".into(),
        ValueDomain::Uint16 => "UInt16".into(),
        ValueDomain::Uint32 => "UInt32".into(),
        ValueDomain::Uint64 => "UInt64".into(),
        ValueDomain::Int8 => "Int8".into(),
        ValueDomain::Int16 => "Int16".into(),
        ValueDomain::Int32 => "Int32".into(),
        ValueDomain::Int64 => "Int64".into(),
        ValueDomain::Float64 => "Float64".into(),
        ValueDomain::Utf8 => "String".into(),
        ValueDomain::FixedString { len } => format!("FixedString({len})"),
        ValueDomain::Date => "Date".into(),
        ValueDomain::DateTime => "DateTime".into(),
        other => other.report_name().into(),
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
        encode_value(domain, value, &mut out)?;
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
        _ => return Err(mismatch(domain, value)),
    }
    Ok(())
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
        out.push(decode_value(domain, plain, &mut cursor)?);
    }
    if cursor != plain.len() {
        return Err(ColumnarError::Format {
            what: "plain_column".into(),
            detail: format!(
                "domain={} rows={} consumed={} len={}",
                domain.report_name(),
                rows,
                cursor,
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
        _ => {
            return Err(ColumnarError::type_mismatch(
                "column_domain",
                format!("domain={}", domain.report_name()),
            ));
        }
    })
}

/// The encoded row width for a fixed-width domain, or `None` for `String`.
pub fn fixed_row_width(domain: ValueDomain) -> Option<usize> {
    Some(match domain {
        ValueDomain::Uint8 | ValueDomain::Int8 => 1,
        ValueDomain::Uint16 | ValueDomain::Int16 | ValueDomain::Date => 2,
        ValueDomain::Uint32 | ValueDomain::Int32 | ValueDomain::DateTime => 4,
        ValueDomain::Uint64 | ValueDomain::Int64 | ValueDomain::Float64 => 8,
        ValueDomain::FixedString { len } => len as usize,
        ValueDomain::Utf8 => return None,
        _ => return None,
    })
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
            let values = domain_values(domain);
            let encoded = encode_column(domain, &values).unwrap();
            let decoded = decode_column(domain, &encoded, values.len()).unwrap();
            // A short FixedString is zero-padded on write.
            if let ValueDomain::FixedString { len } = domain {
                for value in &decoded {
                    if let LiteralValue::FixedString(bytes) = value {
                        assert_eq!(bytes.len(), len as usize);
                    }
                }
            } else {
                assert_eq!(decoded, values, "{domain:?}");
            }
            assert_eq!(domain_from_tag(domain_tag(domain).unwrap(), fixed_width(domain)), Some(domain));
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
