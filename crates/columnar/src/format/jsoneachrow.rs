//! JSONEachRow: one JSON object per row, keys in projection order
//! (`contracts/wire-refusals.md` §5.3). Invalid UTF-8 is refused, never replaced.

use spacestorage_query::capability::ColumnarResult;
use spacestorage_query::relational::LiteralValue;
use spacestorage_query::CancelToken;

use crate::error::ColumnarError;

use super::{date_text, datetime_text, decode_batch_column, BufferedSink};

pub fn encode<F>(
    result: &ColumnarResult,
    cancel: &CancelToken,
    out: &mut BufferedSink<'_, F>,
) -> Result<(), ColumnarError>
where
    F: FnMut(&[u8]) -> Result<(), ColumnarError>,
{
    for batch in &result.batches {
        let mut decoded = Vec::with_capacity(batch.columns.len());
        for (position, column) in batch.columns.iter().enumerate() {
            let meta = result.schema.get(position).ok_or_else(|| {
                ColumnarError::bad_argument(
                    "json_schema",
                    format!("column {position} has no schema entry"),
                )
            })?;
            decoded.push((meta.name.clone(), meta.domain.clone(), decode_batch_column(column, batch.rows as usize)?));
        }
        for row in 0..batch.rows as usize {
            if cancel.is_cancelled() {
                return Err(ColumnarError::Cancelled);
            }
            out.push_byte(b'{')?;
            for (position, (name, domain, values)) in decoded.iter().enumerate() {
                if position > 0 {
                    out.push_byte(b',')?;
                }
                let key = serde_json::to_string(name).map_err(|error| ColumnarError::Format {
                    what: "json_key".into(),
                    detail: error.to_string(),
                })?;
                out.push(key.as_bytes())?;
                out.push_byte(b':')?;
                write_value(domain, &values[row], out)?;
            }
            out.push(b"}\n")?;
        }
    }
    Ok(())
}

fn write_value<F>(
    domain: &spacestorage_types::ValueDomain,
    value: &LiteralValue,
    out: &mut BufferedSink<'_, F>,
) -> Result<(), ColumnarError>
where
    F: FnMut(&[u8]) -> Result<(), ColumnarError>,
{
    match value {
        LiteralValue::Null => out.push(b"null"),
        LiteralValue::UInt(v) => out.push(v.to_string().as_bytes()),
        LiteralValue::Int(v) => out.push(v.to_string().as_bytes()),
        LiteralValue::Float(v) => {
            if !v.is_finite() {
                return Err(ColumnarError::Format {
                    what: "json_number".into(),
                    detail: format!("{v} is not representable in JSON"),
                });
            }
            out.push(format!("{v}").as_bytes())
        }
        LiteralValue::String(v) => {
            let text = serde_json::to_string(v).map_err(|error| ColumnarError::Format {
                what: "json_string".into(),
                detail: error.to_string(),
            })?;
            out.push(text.as_bytes())
        }
        LiteralValue::FixedString(bytes) => {
            let value = std::str::from_utf8(bytes).map_err(|_| ColumnarError::Format {
                what: "json_utf8".into(),
                detail: "FixedString column is not valid UTF-8".into(),
            })?;
            let text = serde_json::to_string(value).map_err(|error| ColumnarError::Format {
                what: "json_string".into(),
                detail: error.to_string(),
            })?;
            out.push(text.as_bytes())
        }
        LiteralValue::Date(days) => {
            let text = serde_json::to_string(&date_text(*days)).unwrap_or_default();
            out.push(text.as_bytes())
        }
        LiteralValue::DateTime(seconds) => {
            let text = serde_json::to_string(&datetime_text(*seconds)).unwrap_or_default();
            out.push(text.as_bytes())
        }
        LiteralValue::UInt128(v) => out.push(v.to_string().as_bytes()),
        LiteralValue::Int128(v) => out.push(v.to_string().as_bytes()),
        LiteralValue::UInt256(v) => out.push(v.to_decimal_string().as_bytes()),
        LiteralValue::Int256(v) => out.push(v.to_decimal_string().as_bytes()),
        LiteralValue::Float32(v) => {
            if !v.is_finite() {
                return Err(ColumnarError::Format {
                    what: "json_number".into(),
                    detail: format!("{v} is not representable in JSON"),
                });
            }
            out.push(format!("{v}").as_bytes())
        }
        LiteralValue::Bool(v) => out.push(if *v { b"true" } else { b"false" }),
        LiteralValue::Uuid(_)
        | LiteralValue::Ipv4(_)
        | LiteralValue::Ipv6(_)
        | LiteralValue::Date32(_)
        | LiteralValue::DateTime64 { .. }
        | LiteralValue::Decimal(_)
        | LiteralValue::Enum { .. }
        | LiteralValue::Point(_)
        | LiteralValue::Ring(_)
        | LiteralValue::Polygon(_)
        | LiteralValue::MultiPolygon(_) => {
            let text = super::value_text(domain.clone(), value)?;
            let json = serde_json::to_string(&text).map_err(|error| ColumnarError::Format {
                what: "json_string".into(),
                detail: error.to_string(),
            })?;
            out.push(json.as_bytes())
        }
        LiteralValue::Array(items) => {
            write_composite_sequence(domain, items, b'[', b']', out)
        }
        LiteralValue::Json(value) => {
            let text = serde_json::to_vec(value).map_err(|error| ColumnarError::Format {
                what: "json_value".into(),
                detail: error.to_string(),
            })?;
            out.push(&text)
        }
        LiteralValue::Variant { value, .. } | LiteralValue::Dynamic { value, .. } => {
            write_value(&value.domain(), value, out)
        }
        LiteralValue::Bson(_) => {
            return Err(ColumnarError::Format {
                what: "document_literal".into(),
                detail: "a BSON document literal has no columnar JSON form".into(),
            });
        }
        LiteralValue::AggregateState { .. } => {
            let text = super::value_text(domain.clone(), value)?;
            let json = serde_json::to_string(&text).map_err(|error| ColumnarError::Format {
                what: "json_string".into(),
                detail: error.to_string(),
            })?;
            out.push(json.as_bytes())
        }
        LiteralValue::Tuple(items) => {
            write_composite_sequence(domain, items, b'[', b']', out)
        }
        LiteralValue::Map(pairs) => {
            out.push_byte(b'{')?;
            let (key_domain, value_domain) = match domain {
                spacestorage_types::ValueDomain::Map { key, value, .. } => (key.as_ref(), value.as_ref()),
                _ => (domain, domain),
            };
            for (index, (key, value)) in pairs.iter().enumerate() {
                if index > 0 {
                    out.push_byte(b',')?;
                }
                let key_text = super::value_text(key_domain.clone(), key)?;
                let json = serde_json::to_string(&key_text).map_err(|error| {
                    ColumnarError::Format {
                        what: "json_string".into(),
                        detail: error.to_string(),
                    }
                })?;
                out.push(json.as_bytes())?;
                out.push_byte(b':')?;
                write_value(value_domain, value, out)?;
            }
            out.push_byte(b'}')
        }
    }
}

fn write_composite_sequence<F>(
    domain: &spacestorage_types::ValueDomain,
    items: &[LiteralValue],
    open: u8,
    close: u8,
    out: &mut BufferedSink<'_, F>,
) -> Result<(), ColumnarError>
where
    F: FnMut(&[u8]) -> Result<(), ColumnarError>,
{
    let element = match domain {
        spacestorage_types::ValueDomain::Array { inner, .. } => inner.as_ref(),
        spacestorage_types::ValueDomain::Tuple { fields, .. } => {
            return write_tuple_sequence(fields, items, out);
        }
        other => other,
    };
    out.push_byte(open)?;
    for (index, item) in items.iter().enumerate() {
        if index > 0 {
            out.push_byte(b',')?;
        }
        write_value(element, item, out)?;
    }
    out.push_byte(close)
}

fn write_tuple_sequence<F>(
    fields: &[spacestorage_types::ValueDomain],
    items: &[LiteralValue],
    out: &mut BufferedSink<'_, F>,
) -> Result<(), ColumnarError>
where
    F: FnMut(&[u8]) -> Result<(), ColumnarError>,
{
    out.push_byte(b'[')?;
    for (index, (field, item)) in fields.iter().zip(items.iter()).enumerate() {
        if index > 0 {
            out.push_byte(b',')?;
        }
        write_value(field, item, out)?;
    }
    out.push_byte(b']')
}

#[cfg(test)]
mod tests {
    use super::*;
    use spacestorage_query::capability::{ColumnBatch, ColumnMeta, EncodedColumn};
    use spacestorage_types::ValueDomain;

    use super::super::{encode_to_vec, FormatConfig, FormatKind};

    fn result() -> ColumnarResult {
        let domains = [
            ValueDomain::Uint64,
            ValueDomain::Float64,
            ValueDomain::Date,
            ValueDomain::DateTime,
            ValueDomain::Utf8,
        ];
        let values: Vec<Vec<LiteralValue>> = vec![
            vec![LiteralValue::UInt(7)],
            vec![LiteralValue::Float(1.5)],
            vec![LiteralValue::Date(0)],
            vec![LiteralValue::DateTime(0)],
            vec![LiteralValue::String("hé\"llo".into())],
        ];
        let names = ["b", "f", "d", "dt", "s"];
        let mut columns = Vec::new();
        let mut schema = Vec::new();
        for (ordinal, domain) in domains.iter().cloned().enumerate() {
            columns.push(EncodedColumn {
                ordinal: ordinal as u16,
                domain: domain.clone(),
                plain: crate::plain::encode_column(domain.clone(), &values[ordinal]).unwrap(),
                nulls: None,
            });
            schema.push(ColumnMeta {
                name: names[ordinal].into(),
                domain: domain.clone(),
                nullable: false,
            });
        }
        ColumnarResult {
            schema,
            batches: vec![ColumnBatch { rows: 1, columns }],
            tag: "select".into(),
            rows: 1,
            counters: Default::default(),
        }
    }

    /// T116: numbers are numbers, dates are strings, and key order is the
    /// projection order.
    #[test]
    fn jsoneachrow_numbers_dates_and_projection_order() {
        let cancel = CancelToken::new();
        let text = String::from_utf8(
            encode_to_vec(&result(), FormatKind::JsonEachRow, &FormatConfig::default(), &cancel)
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            text,
            "{\"b\":7,\"f\":1.5,\"d\":\"1970-01-01\",\"dt\":\"1970-01-01 00:00:00\",\"s\":\"hé\\\"llo\"}\n"
        );
        let value: serde_json::Value = serde_json::from_str(text.trim()).unwrap();
        assert_eq!(value["b"], serde_json::json!(7));
        assert_eq!(value["f"], serde_json::json!(1.5));
    }

    /// T116: invalid UTF-8 is refused rather than replaced.
    #[test]
    fn jsoneachrow_refuses_invalid_utf8_rather_than_lossy_replacement() {
        let result = ColumnarResult {
            schema: vec![ColumnMeta {
                name: "f".into(),
                domain: ValueDomain::FixedString { len: 2 },
                nullable: false,
            }],
            batches: vec![ColumnBatch {
                rows: 1,
                columns: vec![EncodedColumn {
                    ordinal: 0,
                    domain: ValueDomain::FixedString { len: 2 },
                    plain: crate::plain::encode_column(
                        ValueDomain::FixedString { len: 2 },
                        &[LiteralValue::FixedString(vec![0xff, 0xfe])],
                    )
                    .unwrap(),
                    nulls: None,
                }],
            }],
            tag: "select".into(),
            rows: 1,
            counters: Default::default(),
        };
        let cancel = CancelToken::new();
        let error = encode_to_vec(&result, FormatKind::JsonEachRow, &FormatConfig::default(), &cancel)
            .unwrap_err();
        assert!(format!("{error}").contains("json_utf8"));
    }
}
