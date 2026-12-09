//! CSV per RFC 4180 (`contracts/wire-refusals.md` §5.3).

use spacestorage_query::capability::ColumnarResult;
use spacestorage_query::relational::LiteralValue;
use spacestorage_query::CancelToken;
use spacestorage_types::ValueDomain;

use crate::error::ColumnarError;

use super::{decode_batch_column, value_text, BufferedSink};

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
        for column in &batch.columns {
            decoded.push(decode_batch_column(column, batch.rows as usize)?);
        }
        for row in 0..batch.rows as usize {
            if cancel.is_cancelled() {
                return Err(ColumnarError::Cancelled);
            }
            for (position, column) in batch.columns.iter().enumerate() {
                if position > 0 {
                    out.push_byte(b',')?;
                }
                let field = field_bytes(column.domain.clone(), &decoded[position][row])?;
                write_field(&field, out)?;
            }
            out.push_byte(b'\n')?;
        }
    }
    Ok(())
}

fn field_bytes(domain: ValueDomain, value: &LiteralValue) -> Result<Vec<u8>, ColumnarError> {
    match value {
        LiteralValue::FixedString(bytes) => Ok(bytes.clone()),
        _ => Ok(value_text(domain, value)?.into_bytes()),
    }
}

/// Quote when the field contains a comma, double quote, CR or LF; double every
/// embedded quote (RFC 4180 §2.6–2.7).
fn write_field<F>(field: &[u8], out: &mut BufferedSink<'_, F>) -> Result<(), ColumnarError>
where
    F: FnMut(&[u8]) -> Result<(), ColumnarError>,
{
    let needs_quotes = field
        .iter()
        .any(|byte| matches!(byte, b',' | b'"' | b'\n' | b'\r'));
    if !needs_quotes {
        return out.push(field);
    }
    out.push_byte(b'"')?;
    for byte in field {
        if *byte == b'"' {
            out.push(b"\"\"")?;
        } else {
            out.push_byte(*byte)?;
        }
    }
    out.push_byte(b'"')
}

#[cfg(test)]
mod tests {
    use super::*;
    use spacestorage_query::capability::{ColumnBatch, ColumnMeta, EncodedColumn};

    use super::super::{encode_to_vec, FormatConfig, FormatKind};

    fn result(domain: ValueDomain, values: Vec<LiteralValue>) -> ColumnarResult {
        let rows = values.len() as u32;
        ColumnarResult {
            schema: vec![ColumnMeta {
                name: "v".into(),
                domain: domain.clone(),
                nullable: false,
            }],
            batches: vec![ColumnBatch {
                rows,
                columns: vec![EncodedColumn {
                    ordinal: 0,
                    domain: domain.clone(),
                    plain: crate::plain::encode_column(domain.clone(), &values).unwrap(),
                    nulls: None,
                }],
            }],
            tag: "select".into(),
            rows: rows as u64,
            counters: Default::default(),
        }
    }

    /// T114: quoting and escaping follow RFC 4180.
    #[test]
    fn csv_quotes_and_escapes_per_rfc4180() {
        let values = vec![
            LiteralValue::String("plain".into()),
            LiteralValue::String("a,b".into()),
            LiteralValue::String("say \"hi\"".into()),
            LiteralValue::String("line\nbreak".into()),
            LiteralValue::String("carriage\rreturn".into()),
        ];
        let result = result(ValueDomain::Utf8, values);
        let cancel = CancelToken::new();
        let bytes = encode_to_vec(&result, FormatKind::Csv, &FormatConfig::default(), &cancel)
            .unwrap();
        let text = String::from_utf8(bytes).unwrap();
        assert_eq!(
            text,
            "plain\n\"a,b\"\n\"say \"\"hi\"\"\"\n\"line\nbreak\"\n\"carriage\rreturn\"\n"
        );
    }

    /// T114: Date and DateTime are text, not integers.
    #[test]
    fn csv_date_and_datetime_are_text() {
        let dates = result(ValueDomain::Date, vec![LiteralValue::Date(0), LiteralValue::Date(1)]);
        let cancel = CancelToken::new();
        let text = String::from_utf8(
            encode_to_vec(&dates, FormatKind::Csv, &FormatConfig::default(), &cancel).unwrap(),
        )
        .unwrap();
        assert_eq!(text, "1970-01-01\n1970-01-02\n");

        let datetimes = result(
            ValueDomain::DateTime,
            vec![LiteralValue::DateTime(0), LiteralValue::DateTime(1_700_000_000)],
        );
        let text = String::from_utf8(
            encode_to_vec(&datetimes, FormatKind::Csv, &FormatConfig::default(), &cancel).unwrap(),
        )
        .unwrap();
        assert_eq!(text, "1970-01-01 00:00:00\n2023-11-14 22:13:20\n");
    }
}
