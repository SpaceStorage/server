//! `FORMAT MsgPack` (`025` T173, `FR-CH-189/195`).
//!
//! Each row is a MessagePack map of column name → value. The writer covers the
//! scalar value set, `Array`, `Tuple`, `Map`, `Nullable`, `LowCardinality`,
//! `Json`, dates/times and the wide integers (lowered to decimal strings).
//! `AggregateFunction` state, `Variant`/`Dynamic` and the geo domains are a
//! documented refusal, named before a row is emitted.
//!
//! The codec is RFC 8949, implemented here without a new dependency: fixint,
//! uint8/16/32/64, int8/16/32/64, float32/64, fixstr/str8/16/32, bin8/16/32,
//! fixarray/array16/32, fixmap/map16/32, `nil`, `true`, `false`.

use spacestorage_query::relational::LiteralValue;
use spacestorage_types::ValueDomain;

use crate::error::ColumnarError;

use super::BufferedSink;

pub(crate) fn supports(domain: &ValueDomain) -> bool {
    !matches!(
        domain,
        ValueDomain::AggregateFunction { .. }
            | ValueDomain::Variant { .. }
            | ValueDomain::Dynamic { .. }
            | ValueDomain::Point
            | ValueDomain::Ring
            | ValueDomain::Polygon
            | ValueDomain::MultiPolygon
    )
}

pub(crate) fn encode_rows<F>(
    schema: &[spacestorage_query::capability::ColumnMeta],
    rows: &[Vec<LiteralValue>],
    sink: &mut BufferedSink<'_, F>,
) -> Result<(), ColumnarError>
where
    F: FnMut(&[u8]) -> Result<(), ColumnarError>,
{
    let mut scratch = Vec::new();
    for row in rows {
        scratch.clear();
        write_map_header(&mut scratch, schema.len());
        for (meta, value) in schema.iter().zip(row.iter()) {
            write_str(&mut scratch, &meta.name);
            write_value(&mut scratch, meta.domain.clone(), value)?;
        }
        sink.push(&scratch)?;
    }
    Ok(())
}

pub(crate) fn decode(
    payload: &[u8],
    columns: &[spacestorage_query::capability::ColumnMeta],
    block_rows: usize,
) -> super::DecodedInsert {
    let mut cursor = 0usize;
    let mut blocks: Vec<Vec<Vec<LiteralValue>>> = Vec::new();
    let mut current: Vec<Vec<LiteralValue>> = Vec::new();
    let block_rows = block_rows.max(1);
    let mut row_index = 0usize;
    while cursor < payload.len() {
        let row = row_index + 1;
        let failure = |column: &str, message: String| super::InsertFormatFailure {
            block: row_index / block_rows + 1,
            row,
            column: column.to_string(),
            message,
        };
        let count = match read_map_header(payload, &mut cursor) {
            Ok(count) => count,
            Err(error) => {
                return super::DecodedInsert {
                    blocks,
                    failure: Some(failure("", format!("row {row}: {error}"))),
                }
            }
        };
        let mut fields: std::collections::BTreeMap<String, &[u8]> =
            std::collections::BTreeMap::new();
        let mut row_failure: Option<super::InsertFormatFailure> = None;
        for _ in 0..count {
            let name = match read_str(payload, &mut cursor) {
                Ok(name) => name,
                Err(error) => {
                    row_failure = Some(failure("", format!("row {row}: {error}")));
                    break;
                }
            };
            let start = cursor;
            if let Err(error) = skip_value(payload, &mut cursor) {
                row_failure = Some(failure(&name, format!("row {row}: {error}")));
                break;
            }
            fields.insert(name, &payload[start..cursor]);
        }
        if let Some(failure) = row_failure {
            return super::DecodedInsert {
                blocks,
                failure: Some(failure),
            };
        }
        let mut values = Vec::with_capacity(columns.len());
        for column in columns {
            let Some(bytes) = fields.get(&column.name) else {
                return super::DecodedInsert {
                    blocks,
                    failure: Some(failure(
                        &column.name,
                        format!("row {row} has no field for column {}", column.name),
                    )),
                };
            };
            let mut field_cursor = 0usize;
            match read_value(column.domain.clone(), bytes, &mut field_cursor) {
                Ok(value) => values.push(value),
                Err(error) => {
                    return super::DecodedInsert {
                        blocks,
                        failure: Some(failure(&column.name, format!("row {row}: {error}"))),
                    }
                }
            }
        }
        current.push(values);
        if current.len() >= block_rows {
            blocks.push(std::mem::take(&mut current));
        }
        row_index += 1;
    }
    if !current.is_empty() {
        blocks.push(current);
    }
    super::DecodedInsert {
        blocks,
        failure: None,
    }
}

fn write_value(
    out: &mut Vec<u8>,
    domain: ValueDomain,
    value: &LiteralValue,
) -> Result<(), ColumnarError> {
    if matches!(domain, ValueDomain::Nullable { .. }) || matches!(value, LiteralValue::Null) {
        let inner = match domain {
            ValueDomain::Nullable { inner } => (*inner).clone(),
            other => other.clone(),
        };
        if matches!(value, LiteralValue::Null) {
            out.push(0xc0);
            return Ok(());
        }
        return write_value(out, inner, value);
    }
    match (domain, value) {
        (ValueDomain::LowCardinality { inner, .. }, value) => {
            write_value(out, (*inner).clone(), value)
        }
        (ValueDomain::SimpleAggregateFunction { arg, .. }, value) => {
            write_value(out, (*arg).clone(), value)
        }
        (ValueDomain::Uint8 | ValueDomain::Uint16 | ValueDomain::Uint32 | ValueDomain::Uint64 | ValueDomain::Bool, LiteralValue::UInt(v)) => {
            write_uint(out, *v)
        }
        (ValueDomain::Uint8 | ValueDomain::Uint16 | ValueDomain::Uint32 | ValueDomain::Uint64, LiteralValue::Bool(v)) => {
            write_uint(out, u64::from(*v))
        }
        (ValueDomain::Bool, LiteralValue::Bool(v)) => {
            out.push(u8::from(*v));
            Ok(())
        }
        (ValueDomain::Int8 | ValueDomain::Int16 | ValueDomain::Int32 | ValueDomain::Int64, LiteralValue::Int(v)) => {
            write_int(out, *v)
        }
        (ValueDomain::Float64, LiteralValue::Float(v)) => {
            out.push(0xcb);
            out.extend_from_slice(&v.to_le_bytes());
            Ok(())
        }
        (ValueDomain::Float32, LiteralValue::Float32(v)) => {
            out.push(0xca);
            out.extend_from_slice(&v.to_le_bytes());
            Ok(())
        }
        (ValueDomain::Float64, LiteralValue::Float32(v)) => {
            out.push(0xcb);
            out.extend_from_slice(&(*v as f64).to_le_bytes());
            Ok(())
        }
        (ValueDomain::Float32, LiteralValue::Float(v)) => {
            out.push(0xca);
            out.extend_from_slice(&(*v as f32).to_le_bytes());
            Ok(())
        }
        (ValueDomain::Utf8, LiteralValue::String(v)) => write_str(out, v),
        (ValueDomain::FixedString { .. }, LiteralValue::FixedString(v)) => write_bin(out, v),
        (ValueDomain::Date, LiteralValue::Date(v)) => write_int(out, i64::from(*v)),
        (ValueDomain::Date32, LiteralValue::Date32(v)) => write_int(out, i64::from(*v)),
        (ValueDomain::DateTime, LiteralValue::DateTime(v)) => write_int(out, *v),
        (ValueDomain::DateTime64 { .. }, LiteralValue::DateTime64 { ticks, .. }) => {
            write_int(out, *ticks)
        }
        (ValueDomain::Uint128, LiteralValue::UInt128(v)) => write_str(out, &v.to_string()),
        (ValueDomain::Int128, LiteralValue::Int128(v)) => write_str(out, &v.to_string()),
        (ValueDomain::Uint256, LiteralValue::UInt256(v)) => write_str(out, &v.to_decimal_string()),
        (ValueDomain::Int256, LiteralValue::Int256(v)) => write_str(out, &v.to_decimal_string()),
        (ValueDomain::Decimal { .. }, LiteralValue::Decimal(v)) => write_str(out, &v.to_text()),
        (ValueDomain::Enum8 { .. } | ValueDomain::Enum16 { .. }, LiteralValue::Enum { name, .. }) => {
            write_str(out, name)
        }
        (ValueDomain::Uuid, LiteralValue::Uuid(v)) => {
            write_str(out, &uuid::Uuid::from_bytes(*v).to_string())
        }
        (ValueDomain::Ipv4, LiteralValue::Ipv4(v)) => write_uint(out, u64::from(*v)),
        (ValueDomain::Ipv6, LiteralValue::Ipv6(v)) => write_bin(out, v),
        (ValueDomain::Json { .. }, LiteralValue::Json(v)) => {
            let text = serde_json::to_string(v).map_err(|error| {
                ColumnarError::bad_argument("msgpack_json", error.to_string())
            })?;
            write_str(out, &text)
        }
        (ValueDomain::Array { inner, .. }, LiteralValue::Array(items)) => {
            write_array_header(out, items.len())?;
            for item in items {
                write_value(out, (*inner).clone(), item)?;
            }
            Ok(())
        }
        (ValueDomain::Tuple { fields, .. }, LiteralValue::Tuple(items)) => {
            write_array_header(out, items.len())?;
            for (field, item) in fields.iter().zip(items.iter()) {
                write_value(out, field.clone(), item)?;
            }
            Ok(())
        }
        (ValueDomain::Map { key, value: val, .. }, LiteralValue::Map(pairs)) => {
            write_map_header(out, pairs.len())?;
            for (k, v) in pairs {
                write_value(out, (*key).clone(), k)?;
                write_value(out, (*val).clone(), v)?;
            }
            Ok(())
        }
        (domain, value) => Err(ColumnarError::bad_argument(
            "msgpack_value",
            format!("{} cannot encode {value:?} as MsgPack", domain.report_name()),
        )),
    }
}

fn read_value(
    domain: ValueDomain,
    bytes: &[u8],
    cursor: &mut usize,
) -> Result<LiteralValue, String> {
    let domain = match domain {
        ValueDomain::Nullable { inner } => {
            if bytes.get(*cursor) == Some(&0xc0) {
                *cursor += 1;
                return Ok(LiteralValue::Null);
            }
            (*inner).clone()
        }
        ValueDomain::LowCardinality { inner, .. } => (*inner).clone(),
        ValueDomain::SimpleAggregateFunction { arg, .. } => (*arg).clone(),
        other => other,
    };
    match domain {
        ValueDomain::Uint8
        | ValueDomain::Uint16
        | ValueDomain::Uint32
        | ValueDomain::Uint64 => Ok(LiteralValue::UInt(read_uint(bytes, cursor)?)),
        ValueDomain::Bool => match read_uint(bytes, cursor)? {
            0 => Ok(LiteralValue::Bool(false)),
            1 => Ok(LiteralValue::Bool(true)),
            other => Err(format!("{other} is not a Bool")),
        },
        ValueDomain::Int8 | ValueDomain::Int16 | ValueDomain::Int32 | ValueDomain::Int64 => {
            Ok(LiteralValue::Int(read_int(bytes, cursor)?))
        }
        ValueDomain::Float64 => Ok(LiteralValue::Float(read_float(bytes, cursor)?)),
        ValueDomain::Float32 => Ok(LiteralValue::Float32(read_float(bytes, cursor)? as f32)),
        ValueDomain::Utf8 => Ok(LiteralValue::String(read_str(bytes, cursor)?)),
        ValueDomain::FixedString { .. } => {
            Ok(LiteralValue::FixedString(read_bin(bytes, cursor)?))
        }
        ValueDomain::Date => Ok(LiteralValue::Date(read_int(bytes, cursor)? as i32)),
        ValueDomain::Date32 => Ok(LiteralValue::Date32(read_int(bytes, cursor)? as i32)),
        ValueDomain::DateTime => Ok(LiteralValue::DateTime(read_int(bytes, cursor)?)),
        ValueDomain::DateTime64 { precision, .. } => Ok(LiteralValue::DateTime64 {
            ticks: read_int(bytes, cursor)?,
            precision,
        }),
        ValueDomain::Uint128 => {
            let text = read_str(bytes, cursor)?;
            let value = text.parse::<u128>().map_err(|_| format!("{text} is not a UInt128"))?;
            Ok(LiteralValue::UInt128(value))
        }
        ValueDomain::Int128 => {
            let text = read_str(bytes, cursor)?;
            let value = text.parse::<i128>().map_err(|_| format!("{text} is not an Int128"))?;
            Ok(LiteralValue::Int128(value))
        }
        ValueDomain::Uint256 => {
            let text = read_str(bytes, cursor)?;
            let value = spacestorage_types::Uint256::from_decimal_str(&text)
                .ok_or_else(|| format!("{text} is not a UInt256"))?;
            Ok(LiteralValue::UInt256(value))
        }
        ValueDomain::Int256 => {
            let text = read_str(bytes, cursor)?;
            let value = spacestorage_types::Int256::from_decimal_str(&text)
                .ok_or_else(|| format!("{text} is not an Int256"))?;
            Ok(LiteralValue::Int256(value))
        }
        ValueDomain::Decimal { precision, scale } => {
            let text = read_str(bytes, cursor)?;
            let value = spacestorage_types::DecimalValue::parse(&text, precision, scale)
                .map_err(|_| format!("{text} is not a Decimal({precision}, {scale})"))?;
            Ok(LiteralValue::Decimal(value))
        }
        ValueDomain::Enum8 { mapping } | ValueDomain::Enum16 { mapping } => {
            let name = read_str(bytes, cursor)?;
            let value = mapping
                .value_for(&name)
                .ok_or_else(|| format!("{name} is not a declared enum name"))?;
            Ok(LiteralValue::Enum { value, name })
        }
        ValueDomain::Uuid => {
            let text = read_str(bytes, cursor)?;
            let value = uuid::Uuid::parse_str(&text)
                .map_err(|_| format!("{text} is not a UUID"))?;
            Ok(LiteralValue::Uuid(*value.as_bytes()))
        }
        ValueDomain::Ipv4 => Ok(LiteralValue::Ipv4(read_uint(bytes, cursor)? as u32)),
        ValueDomain::Ipv6 => {
            let bytes = read_bin(bytes, cursor)?;
            let array: [u8; 16] = bytes
                .as_slice()
                .try_into()
                .map_err(|_| "IPv6 needs 16 bytes".to_string())?;
            Ok(LiteralValue::Ipv6(array))
        }
        ValueDomain::Json { .. } => {
            let text = read_str(bytes, cursor)?;
            let value = serde_json::from_str(&text)
                .map_err(|error| format!("invalid JSON: {error}"))?;
            Ok(LiteralValue::Json(value))
        }
        ValueDomain::Array { inner, .. } => {
            let len = read_array_header(bytes, cursor)?;
            let mut items = Vec::with_capacity(len);
            for _ in 0..len {
                items.push(read_value((*inner).clone(), bytes, cursor)?);
            }
            Ok(LiteralValue::Array(items))
        }
        ValueDomain::Tuple { fields, .. } => {
            let len = read_array_header(bytes, cursor)?;
            if len != fields.len() {
                return Err(format!("tuple needs {} elements, got {len}", fields.len()));
            }
            let mut items = Vec::with_capacity(len);
            for field in &fields {
                items.push(read_value(field.clone(), bytes, cursor)?);
            }
            Ok(LiteralValue::Tuple(items))
        }
        ValueDomain::Map { key, value: val, .. } => {
            let len = read_map_header(bytes, cursor)?;
            let mut pairs = Vec::with_capacity(len);
            for _ in 0..len {
                let k = read_value((*key).clone(), bytes, cursor)?;
                let v = read_value((*val).clone(), bytes, cursor)?;
                pairs.push((k, v));
            }
            Ok(LiteralValue::Map(pairs))
        }
        other => Err(format!("{} is not a supported MsgPack domain", other.report_name())),
    }
}

fn write_uint(out: &mut Vec<u8>, value: u64) -> Result<(), ColumnarError> {
    if value < 0x80 {
        out.push(value as u8);
    } else if value <= 0xff {
        out.push(0xcc);
        out.push(value as u8);
    } else if value <= 0xffff {
        out.push(0xcd);
        out.extend_from_slice(&(value as u16).to_be_bytes());
    } else if value <= 0xffff_ffff {
        out.push(0xce);
        out.extend_from_slice(&(value as u32).to_be_bytes());
    } else {
        out.push(0xcf);
        out.extend_from_slice(&value.to_be_bytes());
    }
    Ok(())
}

fn write_int(out: &mut Vec<u8>, value: i64) -> Result<(), ColumnarError> {
    if value >= 0 {
        return write_uint(out, value as u64);
    }
    if value >= -32 {
        out.push(value as i8 as u8);
    } else if value >= i8::MIN as i64 {
        out.push(0xd0);
        out.push(value as i8 as u8);
    } else if value >= i16::MIN as i64 {
        out.push(0xd1);
        out.extend_from_slice(&(value as i16).to_be_bytes());
    } else if value >= i32::MIN as i64 {
        out.push(0xd2);
        out.extend_from_slice(&(value as i32).to_be_bytes());
    } else {
        out.push(0xd3);
        out.extend_from_slice(&value.to_be_bytes());
    }
    Ok(())
}

fn write_str(out: &mut Vec<u8>, text: &str) -> Result<(), ColumnarError> {
    let len = text.len();
    if len < 32 {
        out.push(0xa0 | len as u8);
    } else if len <= 0xff {
        out.push(0xd9);
        out.push(len as u8);
    } else if len <= 0xffff {
        out.push(0xda);
        out.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        out.push(0xdb);
        out.extend_from_slice(&(len as u32).to_be_bytes());
    }
    out.extend_from_slice(text.as_bytes());
    Ok(())
}

fn write_bin(out: &mut Vec<u8>, bytes: &[u8]) -> Result<(), ColumnarError> {
    let len = bytes.len();
    if len <= 0xff {
        out.push(0xc4);
        out.push(len as u8);
    } else if len <= 0xffff {
        out.push(0xc5);
        out.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        out.push(0xc6);
        out.extend_from_slice(&(len as u32).to_be_bytes());
    }
    out.extend_from_slice(bytes);
    Ok(())
}

fn write_array_header(out: &mut Vec<u8>, len: usize) -> Result<(), ColumnarError> {
    if len < 16 {
        out.push(0x90 | len as u8);
    } else if len <= 0xffff {
        out.push(0xdc);
        out.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        out.push(0xdd);
        out.extend_from_slice(&(len as u32).to_be_bytes());
    }
    Ok(())
}

fn write_map_header(out: &mut Vec<u8>, len: usize) -> Result<(), ColumnarError> {
    if len < 16 {
        out.push(0x80 | len as u8);
    } else if len <= 0xffff {
        out.push(0xde);
        out.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        out.push(0xdf);
        out.extend_from_slice(&(len as u32).to_be_bytes());
    }
    Ok(())
}

fn read_uint(bytes: &[u8], cursor: &mut usize) -> Result<u64, String> {
    let tag = take_byte(bytes, cursor)?;
    Ok(match tag {
        0x00..=0x7f => u64::from(tag),
        0xcc => u64::from(take_byte(bytes, cursor)?),
        0xcd => u64::from(u16::from_be_bytes(take(bytes, cursor, 2)?.try_into().unwrap())),
        0xce => u64::from(u32::from_be_bytes(take(bytes, cursor, 4)?.try_into().unwrap())),
        0xcf => u64::from_be_bytes(take(bytes, cursor, 8)?.try_into().unwrap()),
        0xd0..=0xd3 => read_int(bytes, cursor)? as u64,
        other => return Err(format!("expected an integer, got tag 0x{other:02x}")),
    })
}

fn read_int(bytes: &[u8], cursor: &mut usize) -> Result<i64, String> {
    let tag = take_byte(bytes, cursor)?;
    Ok(match tag {
        0x00..=0x7f => i64::from(tag),
        0xe0..=0xff => i64::from(tag as i8),
        0xcc => i64::from(take_byte(bytes, cursor)?),
        0xcd => i64::from(u16::from_be_bytes(take(bytes, cursor, 2)?.try_into().unwrap())),
        0xce => i64::from(u32::from_be_bytes(take(bytes, cursor, 4)?.try_into().unwrap())),
        0xcf => i64::try_from(u64::from_be_bytes(
            take(bytes, cursor, 8)?.try_into().unwrap(),
        ))
        .map_err(|_| "value does not fit Int64".to_string())?,
        0xd0 => i64::from(take_byte(bytes, cursor)? as i8),
        0xd1 => i64::from(i16::from_be_bytes(take(bytes, cursor, 2)?.try_into().unwrap())),
        0xd2 => i64::from(i32::from_be_bytes(take(bytes, cursor, 4)?.try_into().unwrap())),
        0xd3 => i64::from_be_bytes(take(bytes, cursor, 8)?.try_into().unwrap()),
        other => return Err(format!("expected an integer, got tag 0x{other:02x}")),
    })
}

fn read_float(bytes: &[u8], cursor: &mut usize) -> Result<f64, String> {
    let tag = take_byte(bytes, cursor)?;
    Ok(match tag {
        0xca => f64::from(f32::from_be_bytes(take(bytes, cursor, 4)?.try_into().unwrap())),
        0xcb => f64::from_be_bytes(take(bytes, cursor, 8)?.try_into().unwrap()),
        0x00..=0x7f | 0xcc..=0xcf | 0xd0..=0xd3 | 0xe0..=0xff => {
            *cursor -= 1;
            read_int(bytes, cursor)? as f64
        }
        other => return Err(format!("expected a float, got tag 0x{other:02x}")),
    })
}

fn read_str(bytes: &[u8], cursor: &mut usize) -> Result<String, String> {
    let tag = take_byte(bytes, cursor)?;
    let len = match tag {
        0xa0..=0xbf => usize::from(tag & 0x1f),
        0xd9 => usize::from(take_byte(bytes, cursor)?),
        0xda => usize::from(u16::from_be_bytes(take(bytes, cursor, 2)?.try_into().unwrap())),
        0xdb => u32::from_be_bytes(take(bytes, cursor, 4)?.try_into().unwrap()) as usize,
        other => return Err(format!("expected a string, got tag 0x{other:02x}")),
    };
    let raw = take(bytes, cursor, len)?;
    String::from_utf8(raw.to_vec()).map_err(|error| format!("string is not valid UTF-8: {error}"))
}

fn read_bin(bytes: &[u8], cursor: &mut usize) -> Result<Vec<u8>, String> {
    let tag = take_byte(bytes, cursor)?;
    let len = match tag {
        0xc4 => usize::from(take_byte(bytes, cursor)?),
        0xc5 => usize::from(u16::from_be_bytes(take(bytes, cursor, 2)?.try_into().unwrap())),
        0xc6 => u32::from_be_bytes(take(bytes, cursor, 4)?.try_into().unwrap()) as usize,
        0xa0..=0xbf => usize::from(tag & 0x1f),
        0xd9 => usize::from(take_byte(bytes, cursor)?),
        0xda => usize::from(u16::from_be_bytes(take(bytes, cursor, 2)?.try_into().unwrap())),
        other => return Err(format!("expected binary, got tag 0x{other:02x}")),
    };
    Ok(take(bytes, cursor, len)?.to_vec())
}

fn read_array_header(bytes: &[u8], cursor: &mut usize) -> Result<usize, String> {
    let tag = take_byte(bytes, cursor)?;
    match tag {
        0x90..=0x9f => Ok(usize::from(tag & 0x0f)),
        0xdc => Ok(usize::from(u16::from_be_bytes(
            take(bytes, cursor, 2)?.try_into().unwrap(),
        ))),
        0xdd => Ok(u32::from_be_bytes(take(bytes, cursor, 4)?.try_into().unwrap()) as usize),
        other => Err(format!("expected an array, got tag 0x{other:02x}")),
    }
}

fn read_map_header(bytes: &[u8], cursor: &mut usize) -> Result<usize, String> {
    let tag = take_byte(bytes, cursor)?;
    match tag {
        0x80..=0x8f => Ok(usize::from(tag & 0x0f)),
        0xde => Ok(usize::from(u16::from_be_bytes(
            take(bytes, cursor, 2)?.try_into().unwrap(),
        ))),
        0xdf => Ok(u32::from_be_bytes(take(bytes, cursor, 4)?.try_into().unwrap()) as usize),
        other => Err(format!("expected a map, got tag 0x{other:02x}")),
    }
}

fn take_byte(bytes: &[u8], cursor: &mut usize) -> Result<u8, String> {
    let byte = *bytes
        .get(*cursor)
        .ok_or_else(|| "unexpected end of MsgPack payload".to_string())?;
    *cursor += 1;
    Ok(byte)
}

fn take<'a>(bytes: &'a [u8], cursor: &mut usize, len: usize) -> Result<&'a [u8], String> {
    let end = cursor
        .checked_add(len)
        .ok_or_else(|| "MsgPack length overflow".to_string())?;
    let slice = bytes
        .get(*cursor..end)
        .ok_or_else(|| "unexpected end of MsgPack payload".to_string())?;
    *cursor = end;
    Ok(slice)
}

/// Advance past one complete MsgPack value without interpreting it.
fn skip_value(bytes: &[u8], cursor: &mut usize) -> Result<(), String> {
    let tag = take_byte(bytes, cursor)?;
    match tag {
        0x00..=0x7f | 0xe0..=0xff | 0xc0 | 0xc2 | 0xc3 => Ok(()),
        0xcc | 0xd0 => take(bytes, cursor, 1).map(|_| ()),
        0xcd | 0xd1 => take(bytes, cursor, 2).map(|_| ()),
        0xce | 0xd2 | 0xca => take(bytes, cursor, 4).map(|_| ()),
        0xcf | 0xd3 | 0xcb => take(bytes, cursor, 8).map(|_| ()),
        0xa0..=0xbf => take(bytes, cursor, usize::from(tag & 0x1f)).map(|_| ()),
        0x90..=0x9f => {
            for _ in 0..(tag & 0x0f) {
                skip_value(bytes, cursor)?;
            }
            Ok(())
        }
        0x80..=0x8f => {
            for _ in 0..(tag & 0x0f) {
                skip_value(bytes, cursor)?;
                skip_value(bytes, cursor)?;
            }
            Ok(())
        }
        0xd9 | 0xc4 => {
            let len = usize::from(take_byte(bytes, cursor)?);
            take(bytes, cursor, len).map(|_| ())
        }
        0xda | 0xc5 => {
            let len = usize::from(u16::from_be_bytes(take(bytes, cursor, 2)?.try_into().unwrap()));
            take(bytes, cursor, len).map(|_| ())
        }
        0xdb | 0xc6 => {
            let len = u32::from_be_bytes(take(bytes, cursor, 4)?.try_into().unwrap()) as usize;
            take(bytes, cursor, len).map(|_| ())
        }
        0xdc => {
            let len = usize::from(u16::from_be_bytes(take(bytes, cursor, 2)?.try_into().unwrap()));
            for _ in 0..len {
                skip_value(bytes, cursor)?;
            }
            Ok(())
        }
        0xdd => {
            let len = u32::from_be_bytes(take(bytes, cursor, 4)?.try_into().unwrap()) as usize;
            for _ in 0..len {
                skip_value(bytes, cursor)?;
            }
            Ok(())
        }
        0xde => {
            let len = usize::from(u16::from_be_bytes(take(bytes, cursor, 2)?.try_into().unwrap()));
            for _ in 0..len {
                skip_value(bytes, cursor)?;
                skip_value(bytes, cursor)?;
            }
            Ok(())
        }
        0xdf => {
            let len = u32::from_be_bytes(take(bytes, cursor, 4)?.try_into().unwrap()) as usize;
            for _ in 0..len {
                skip_value(bytes, cursor)?;
                skip_value(bytes, cursor)?;
            }
            Ok(())
        }
        other => Err(format!("unknown MsgPack tag 0x{other:02x}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use spacestorage_query::capability::ColumnMeta;

    fn meta(name: &str, domain: ValueDomain) -> ColumnMeta {
        ColumnMeta {
            name: name.into(),
            domain,
            nullable: false,
        }
    }

    #[test]
    fn scalar_array_and_map_round_trip() {
        let schema = vec![
            meta("id", ValueDomain::Uint64),
            meta("name", ValueDomain::Utf8),
            meta(
                "tags",
                ValueDomain::Array {
                    inner: Box::new(ValueDomain::Uint32),
                    depth: 1,
                },
            ),
            meta(
                "scores",
                ValueDomain::Map {
                    key: Box::new(ValueDomain::Utf8),
                    value: Box::new(ValueDomain::Int64),
                    depth: 1,
                },
            ),
        ];
        let rows = vec![vec![
            LiteralValue::UInt(42),
            LiteralValue::String("hi".into()),
            LiteralValue::Array(vec![LiteralValue::UInt(1), LiteralValue::UInt(2)]),
            LiteralValue::Map(vec![(
                LiteralValue::String("a".into()),
                LiteralValue::Int(-5),
            )]),
        ]];
        let mut out = Vec::new();
        {
            let mut write = |chunk: &[u8]| {
                out.extend_from_slice(chunk);
                Ok(())
            };
            let mut sink = BufferedSink::new(1024, &mut write);
            encode_rows(&schema, &rows, &mut sink).unwrap();
            sink.finish().unwrap();
        }
        let decoded = decode(&out, &schema, 8192);
        assert!(decoded.failure.is_none());
        assert_eq!(decoded.blocks, vec![rows]);
    }

    #[test]
    fn nil_is_a_nullable_value() {
        let schema = vec![meta(
            "v",
            ValueDomain::Nullable {
                inner: Box::new(ValueDomain::Uint64),
            },
        )];
        let rows = vec![vec![LiteralValue::Null]];
        let mut out = Vec::new();
        {
            let mut write = |chunk: &[u8]| {
                out.extend_from_slice(chunk);
                Ok(())
            };
            let mut sink = BufferedSink::new(1024, &mut write);
            encode_rows(&schema, &rows, &mut sink).unwrap();
            sink.finish().unwrap();
        }
        assert_eq!(decode(&out, &schema, 8192).blocks, vec![rows]);
    }
}
