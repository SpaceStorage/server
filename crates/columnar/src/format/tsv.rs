//! TSV (`contracts/wire-refusals.md` §5.3): tab-separated, backslash escaped.

use spacestorage_query::capability::ColumnarResult;
use spacestorage_query::CancelToken;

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
                    out.push_byte(b'\t')?;
                }
                let value = &decoded[position][row];
                if matches!(value, spacestorage_query::relational::LiteralValue::Null) {
                    // ClickHouse TSV spells NULL as the literal `\N`, not as an
                    // escaped empty field (`FR-CH-047`).
                    out.push(b"\\N")?;
                } else {
                    let text = value_text(column.domain.clone(), value)?;
                    write_escaped(&text, out)?;
                }
            }
            out.push_byte(b'\n')?;
        }
    }
    Ok(())
}

fn write_escaped<F>(text: &str, out: &mut BufferedSink<'_, F>) -> Result<(), ColumnarError>
where
    F: FnMut(&[u8]) -> Result<(), ColumnarError>,
{
    for byte in text.as_bytes() {
        match byte {
            b'\\' => out.push(b"\\\\")?,
            b'\t' => out.push(b"\\t")?,
            b'\n' => out.push(b"\\n")?,
            b'\r' => out.push(b"\\r")?,
            other => out.push_byte(*other)?,
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use spacestorage_query::capability::{ColumnBatch, ColumnMeta, EncodedColumn};
    use spacestorage_query::relational::LiteralValue;
    use spacestorage_types::ValueDomain;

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

    /// T115: tab, newline and backslash are escaped; a plain field is unchanged.
    #[test]
    fn tsv_escapes_tab_newline_and_backslash() {
        let values = vec![
            LiteralValue::String("a\tb".into()),
            LiteralValue::String("c\nd".into()),
            LiteralValue::String("e\\f".into()),
            LiteralValue::String("plain".into()),
        ];
        let result = result(ValueDomain::Utf8, values);
        let cancel = CancelToken::new();
        let text = String::from_utf8(
            encode_to_vec(&result, FormatKind::Tsv, &FormatConfig::default(), &cancel).unwrap(),
        )
        .unwrap();
        assert_eq!(text, "a\\tb\nc\\nd\ne\\\\f\nplain\n");
    }

    /// T115: floats use the shortest representation that round-trips.
    #[test]
    fn tsv_floats_are_shortest_round_trip() {
        let values = vec![
            LiteralValue::Float(1.0),
            LiteralValue::Float(0.1),
            LiteralValue::Float(-2.5),
        ];
        let result = result(ValueDomain::Float64, values);
        let cancel = CancelToken::new();
        let text = String::from_utf8(
            encode_to_vec(&result, FormatKind::Tsv, &FormatConfig::default(), &cancel).unwrap(),
        )
        .unwrap();
        assert_eq!(text, "1\n0.1\n-2.5\n");
        for line in text.lines() {
            let parsed: f64 = line.parse().unwrap();
            assert!(parsed.is_finite());
        }
    }
}
