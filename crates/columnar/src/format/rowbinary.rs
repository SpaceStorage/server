//! RowBinary: concatenated row-major values, no names, types or counts
//! (`contracts/wire-refusals.md` §5.3).

use spacestorage_query::capability::ColumnarResult;
use spacestorage_query::CancelToken;

use crate::error::ColumnarError;

use super::{decode_batch_column, encode_wire_value, BufferedSink};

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
        let mut scratch = Vec::new();
        for row in 0..batch.rows as usize {
            if cancel.is_cancelled() {
                return Err(ColumnarError::Cancelled);
            }
            for (position, column) in batch.columns.iter().enumerate() {
                scratch.clear();
                encode_wire_value(column.domain.clone(), &decoded[position][row], &mut scratch)?;
                out.push(&scratch)?;
            }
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

    /// T112: RowBinary is row-major, with every W1 type round-tripping through
    /// the documented §4 value encoding.
    #[test]
    fn rowbinary_round_trips_all_13_types_row_major() {
        let domains = [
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
        let mut columns = Vec::new();
        let mut schema = Vec::new();
        let mut expected = Vec::new();
        for (ordinal, domain) in domains.iter().cloned().enumerate() {
            let values = sample(domain.clone());
            expected.push(values.clone());
            columns.push(EncodedColumn {
                ordinal: ordinal as u16,
                domain: domain.clone(),
                plain: crate::plain::encode_column(domain.clone(), &values).unwrap(),
                nulls: None,
            });
            schema.push(ColumnMeta {
                name: format!("c{ordinal}"),
                domain: domain.clone(),
                nullable: false,
            });
        }
        let result = ColumnarResult {
            schema,
            batches: vec![ColumnBatch { rows: 2, columns }],
            tag: "select".into(),
            rows: 2,
            counters: Default::default(),
        };
        let cancel = CancelToken::new();
        let bytes = encode_to_vec(&result, FormatKind::RowBinary, &FormatConfig::default(), &cancel)
            .unwrap();

        // Decode row-major with an independent cursor.
        let mut cursor = 0usize;
        for row in 0..2 {
            for (ordinal, domain) in domains.iter().cloned().enumerate() {
                let value = read_value(&bytes, &mut cursor, domain);
                assert_eq!(&value, &expected[ordinal][row], "row {row} ordinal {ordinal}");
            }
        }
        assert_eq!(cursor, bytes.len(), "no trailing bytes and no counts");
    }

    fn sample(domain: ValueDomain) -> Vec<LiteralValue> {
        match domain {
            ValueDomain::Uint8 | ValueDomain::Uint16 | ValueDomain::Uint32 | ValueDomain::Uint64 => {
                vec![LiteralValue::UInt(1), LiteralValue::UInt(2)]
            }
            ValueDomain::Int8 | ValueDomain::Int16 | ValueDomain::Int32 | ValueDomain::Int64 => {
                vec![LiteralValue::Int(-1), LiteralValue::Int(2)]
            }
            ValueDomain::Float64 => vec![LiteralValue::Float(1.25), LiteralValue::Float(-2.5)],
            ValueDomain::Utf8 => vec![
                LiteralValue::String("héllo".into()),
                LiteralValue::String("".into()),
            ],
            ValueDomain::FixedString { .. } => vec![
                LiteralValue::FixedString(b"abcd".to_vec()),
                LiteralValue::FixedString(b"wxyz".to_vec()),
            ],
            ValueDomain::Date => vec![LiteralValue::Date(0), LiteralValue::Date(19_000)],
            ValueDomain::DateTime => vec![
                LiteralValue::DateTime(1_700_000_000),
                LiteralValue::DateTime(1_700_000_001),
            ],
            _ => unreachable!(),
        }
    }

    fn read_value(bytes: &[u8], cursor: &mut usize, domain: ValueDomain) -> LiteralValue {
        match domain {
            ValueDomain::Uint8 => {
                let v = bytes[*cursor];
                *cursor += 1;
                LiteralValue::UInt(v as u64)
            }
            ValueDomain::Uint16 => {
                let v = u16::from_le_bytes(bytes[*cursor..*cursor + 2].try_into().unwrap());
                *cursor += 2;
                LiteralValue::UInt(v as u64)
            }
            ValueDomain::Uint32 => {
                let v = u32::from_le_bytes(bytes[*cursor..*cursor + 4].try_into().unwrap());
                *cursor += 4;
                LiteralValue::UInt(v as u64)
            }
            ValueDomain::Uint64 => {
                let v = u64::from_le_bytes(bytes[*cursor..*cursor + 8].try_into().unwrap());
                *cursor += 8;
                LiteralValue::UInt(v)
            }
            ValueDomain::Int8 => {
                let v = bytes[*cursor] as i8;
                *cursor += 1;
                LiteralValue::Int(v as i64)
            }
            ValueDomain::Int16 => {
                let v = i16::from_le_bytes(bytes[*cursor..*cursor + 2].try_into().unwrap());
                *cursor += 2;
                LiteralValue::Int(v as i64)
            }
            ValueDomain::Int32 => {
                let v = i32::from_le_bytes(bytes[*cursor..*cursor + 4].try_into().unwrap());
                *cursor += 4;
                LiteralValue::Int(v as i64)
            }
            ValueDomain::Int64 => {
                let v = i64::from_le_bytes(bytes[*cursor..*cursor + 8].try_into().unwrap());
                *cursor += 8;
                LiteralValue::Int(v)
            }
            ValueDomain::Float64 => {
                let v = f64::from_le_bytes(bytes[*cursor..*cursor + 8].try_into().unwrap());
                *cursor += 8;
                LiteralValue::Float(v)
            }
            ValueDomain::Utf8 => {
                let mut len = 0u64;
                let mut shift = 0u32;
                loop {
                    let b = bytes[*cursor];
                    *cursor += 1;
                    len |= ((b & 0x7f) as u64) << shift;
                    if b & 0x80 == 0 {
                        break;
                    }
                    shift += 7;
                }
                let raw = bytes[*cursor..*cursor + len as usize].to_vec();
                *cursor += len as usize;
                LiteralValue::String(String::from_utf8(raw).unwrap())
            }
            ValueDomain::FixedString { len } => {
                let raw = bytes[*cursor..*cursor + len as usize].to_vec();
                *cursor += len as usize;
                LiteralValue::FixedString(raw)
            }
            ValueDomain::Date => {
                let v = u16::from_le_bytes(bytes[*cursor..*cursor + 2].try_into().unwrap());
                *cursor += 2;
                LiteralValue::Date(v as i32)
            }
            ValueDomain::DateTime => {
                let v = u32::from_le_bytes(bytes[*cursor..*cursor + 4].try_into().unwrap());
                *cursor += 4;
                LiteralValue::DateTime(v as i64)
            }
            _ => unreachable!(),
        }
    }
}
