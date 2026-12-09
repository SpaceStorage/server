//! Native Data block body (`contracts/wire-refusals.md` §3.3/§4).
//!
//! The encoder writes one block per [`ColumnBatch`] (one per granule in W1), in
//! projection order. The packet id `u8 1` is a transport concern and is not
//! written here: the HTTP body is a bare block stream and the TCP handler owns
//! the packet framing.

use spacestorage_query::capability::ColumnarResult;
use spacestorage_query::CancelToken;

use crate::error::ColumnarError;
use crate::plain::decode_column_data;

use super::{encode_wire_value, put_varint, put_wire_string, BufferedSink};

/// The Native wire type. A `LowCardinality(T)` dictionary is a storage detail;
/// the wire block carries `T`'s value stream, so ClickHouse clients that do not
/// know the dictionary extension still read a valid column.
fn wire_domain(domain: &spacestorage_types::ValueDomain) -> spacestorage_types::ValueDomain {
    use spacestorage_types::ValueDomain;
    match domain {
        ValueDomain::LowCardinality { inner, .. } => wire_domain(inner),
        ValueDomain::Nullable { inner } => ValueDomain::Nullable {
            inner: Box::new(wire_domain(inner)),
        },
        other => other.clone(),
    }
}

pub fn encode<F>(
    result: &ColumnarResult,
    cancel: &CancelToken,
    out: &mut BufferedSink<'_, F>,
) -> Result<(), ColumnarError>
where
    F: FnMut(&[u8]) -> Result<(), ColumnarError>,
{
    for batch in &result.batches {
        if cancel.is_cancelled() {
            return Err(ColumnarError::Cancelled);
        }
        let block = encode_block(result, batch)?;
        out.push(&block)?;
    }
    Ok(())
}

fn encode_block(
    result: &ColumnarResult,
    batch: &spacestorage_query::capability::ColumnBatch,
) -> Result<Vec<u8>, ColumnarError> {
    let mut block = Vec::new();
    // table_name: "" for a result set.
    put_wire_string(&mut block, "");
    // BlockInfo: is_overflows(1)=0, bucket_num(2)=-1, num_fields(0).
    put_varint(&mut block, 1);
    block.push(0);
    put_varint(&mut block, 2);
    block.extend_from_slice(&(-1i32).to_le_bytes());
    put_varint(&mut block, 0);

    put_varint(&mut block, batch.columns.len() as u64);
    put_varint(&mut block, batch.rows as u64);
    for (position, column) in batch.columns.iter().enumerate() {
        let meta = result.schema.get(position).ok_or_else(|| {
            ColumnarError::bad_argument(
                "native_schema",
                format!("batch has column {position} but the schema has {}", result.schema.len()),
            )
        })?;
        put_wire_string(&mut block, &meta.name);
        let wire = wire_domain(&meta.domain);
        put_wire_string(&mut block, &wire.clickhouse_type_name());
        block.push(0); // custom_serialization
        let values = decode_column_data(
            &column.domain,
            &column.plain,
            column.nulls.as_deref(),
            batch.rows as usize,
        )?;
        // Native `Nullable(T)` is two columns in one: a per-row null map, then
        // the value stream (`FR-CH-047`). The map is emitted before the values.
        if let spacestorage_types::ValueDomain::Nullable { inner } = &wire {
            for value in &values {
                block.push(u8::from(matches!(value, spacestorage_query::relational::LiteralValue::Null)));
            }
            for value in &values {
                let value = if matches!(value, spacestorage_query::relational::LiteralValue::Null) {
                    crate::plain::placeholder_value(inner)
                } else {
                    value.clone()
                };
                encode_wire_value((**inner).clone(), &value, &mut block)?;
            }
        } else {
            for value in &values {
                encode_wire_value(wire.clone(), value, &mut block)?;
            }
        }
    }
    Ok(block)
}

#[cfg(test)]
mod tests {
    use super::*;
    use spacestorage_query::capability::{ColumnBatch, ColumnMeta, EncodedColumn};
    use spacestorage_query::relational::LiteralValue;
    use spacestorage_types::ValueDomain;

    use super::super::{
        decode_batch_column, encode_offloaded, encode_to_vec, FormatConfig, FormatKind,
        FORMAT_ENCODE_SITE,
    };
    use spacestorage_storage::blocking::SeamLog;

    fn all_13() -> ColumnarResult {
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
        for (ordinal, domain) in domains.iter().cloned().enumerate() {
            let values = sample(domain.clone());
            let meta = ColumnMeta {
                name: format!("c{ordinal}"),
                domain: domain.clone(),
                nullable: false,
            };
            columns.push(EncodedColumn {
                ordinal: ordinal as u16,
                domain: domain.clone(),
                plain: crate::plain::encode_column(domain.clone(), &values).unwrap(),
                nulls: None,
            });
            schema.push(meta);
        }
        ColumnarResult {
            schema,
            batches: vec![ColumnBatch {
                rows: 3,
                columns,
            }],
            tag: "select".into(),
            rows: 3,
            counters: Default::default(),
        }
    }

    fn sample(domain: ValueDomain) -> Vec<LiteralValue> {
        match domain {
            ValueDomain::Uint8 | ValueDomain::Uint16 | ValueDomain::Uint32 | ValueDomain::Uint64 => {
                vec![LiteralValue::UInt(0), LiteralValue::UInt(1), LiteralValue::UInt(2)]
            }
            ValueDomain::Int8 | ValueDomain::Int16 | ValueDomain::Int32 | ValueDomain::Int64 => {
                vec![LiteralValue::Int(-2), LiteralValue::Int(-1), LiteralValue::Int(2)]
            }
            ValueDomain::Float64 => vec![
                LiteralValue::Float(-1.5),
                LiteralValue::Float(0.0),
                LiteralValue::Float(2.25),
            ],
            ValueDomain::Utf8 => vec![
                LiteralValue::String("a".into()),
                LiteralValue::String("héllo".into()),
                LiteralValue::String(String::new()),
            ],
            ValueDomain::FixedString { .. } => vec![
                LiteralValue::FixedString(b"abcd".to_vec()),
                LiteralValue::FixedString(b"wxyz".to_vec()),
                LiteralValue::FixedString(b"\0\0\0\0".to_vec()),
            ],
            ValueDomain::Date => vec![
                LiteralValue::Date(0),
                LiteralValue::Date(1),
                LiteralValue::Date(19_000),
            ],
            ValueDomain::DateTime => vec![
                LiteralValue::DateTime(0),
                LiteralValue::DateTime(1_700_000_000),
                LiteralValue::DateTime(1_700_000_001),
            ],
            _ => unreachable!(),
        }
    }

    /// T110: every W1 type survives the Native encoder and decodes back to the
    /// same values through the same plain codec.
    #[test]
    fn native_block_round_trips_all_13_types() {
        let result = all_13();
        let cancel = CancelToken::new();
        let bytes = encode_to_vec(&result, FormatKind::Native, &FormatConfig::default(), &cancel)
            .unwrap();
        let blocks = IndependentReader::new(&bytes).blocks().unwrap();
        assert_eq!(blocks.len(), 1);
        let block = &blocks[0];
        assert_eq!(block.row_count, 3);
        assert_eq!(block.columns.len(), 13);
        for (position, column) in block.columns.iter().enumerate() {
            let domain = result.schema[position].domain.clone();
            let values = decode_wire_values(domain, &column.data, 3).unwrap();
            let expected = decode_batch_column(&result.batches[0].columns[position], 3).unwrap();
            assert_eq!(values, expected, "type {}", result.schema[position].name);
        }
    }

    /// T110: an independent reader (own varint/field decoder, no encoder helper)
    /// can parse the bytes and name every column/type.
    #[test]
    fn native_bytes_decode_with_an_independent_reader() {
        let result = all_13();
        let cancel = CancelToken::new();
        let bytes = encode_to_vec(&result, FormatKind::Native, &FormatConfig::default(), &cancel)
            .unwrap();
        let reader = IndependentReader::new(&bytes);
        let blocks = reader.blocks().unwrap();
        assert_eq!(blocks[0].table_name, "");
        for (position, column) in blocks[0].columns.iter().enumerate() {
            assert_eq!(column.name, format!("c{position}"));
            assert_eq!(
                column.type_name,
                crate::plain::clickhouse_type_name(result.schema[position].domain.clone())
            );
            assert_eq!(column.custom_serialization, 0);
        }
    }

    /// T111: the Data block body is encoded on the blocking pool, one block per
    /// batch (granule), and the seam never records an async worker.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn native_block_body_is_encoded_off_the_worker() {
        let mut result = all_13();
        // Two granules: the seam records one encode per block.
        result.batches.push(result.batches[0].clone());
        result.rows *= 2;
        let log = SeamLog::new();
        let cancel = CancelToken::new();
        let mut chunks: Vec<Vec<u8>> = Vec::new();
        let written = encode_offloaded(
            &result,
            FormatKind::Native,
            &FormatConfig::default(),
            &cancel,
            &log,
            &mut |chunk| {
                chunks.push(chunk.to_vec());
                Ok(())
            },
        )
        .await
        .unwrap();

        assert_eq!(log.site(FORMAT_ENCODE_SITE).len(), 2);
        assert!(log.all_off_worker(), "encode ran on an async worker");
        assert_eq!(written, chunks.iter().map(Vec::len).sum::<usize>() as u64);

        // The stream is exactly two valid Native blocks in projection order.
        let bytes: Vec<u8> = chunks.concat();
        let blocks = IndependentReader::new(&bytes).blocks().unwrap();
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0].columns.len(), 13);
        assert_eq!(blocks[1].row_count, 3);
    }

    /// Minimal, deliberately independent decoder: it implements the varint and
    /// the §3.3 block layout itself and never calls the encoder's helpers.
    struct IndependentReader<'a> {
        bytes: &'a [u8],
        cursor: usize,
    }

    struct IBlock {
        table_name: String,
        row_count: u64,
        columns: Vec<IColumn>,
    }

    struct IColumn {
        name: String,
        type_name: String,
        custom_serialization: u8,
        data: Vec<u8>,
    }

    impl<'a> IndependentReader<'a> {
        fn new(bytes: &'a [u8]) -> Self {
            Self { bytes, cursor: 0 }
        }

        fn varint(&mut self) -> u64 {
            let mut result = 0u64;
            let mut shift = 0u32;
            loop {
                let byte = self.bytes[self.cursor];
                self.cursor += 1;
                result |= ((byte & 0x7f) as u64) << shift;
                if byte & 0x80 == 0 {
                    return result;
                }
                shift += 7;
            }
        }

        fn string(&mut self) -> String {
            let len = self.varint() as usize;
            let out = String::from_utf8(self.bytes[self.cursor..self.cursor + len].to_vec()).unwrap();
            self.cursor += len;
            out
        }

        fn take(&mut self, len: usize) -> Vec<u8> {
            let out = self.bytes[self.cursor..self.cursor + len].to_vec();
            self.cursor += len;
            out
        }

        fn blocks(&self) -> Result<Vec<IBlock>, ColumnarError> {
            let mut reader = IndependentReader {
                bytes: self.bytes,
                cursor: 0,
            };
            let mut blocks = Vec::new();
            while reader.cursor < reader.bytes.len() {
                let table_name = reader.string();
                // BlockInfo: three fields.
                let field = reader.varint();
                assert_eq!(field, 1);
                reader.take(1);
                let field = reader.varint();
                assert_eq!(field, 2);
                reader.take(4);
                let field = reader.varint();
                assert_eq!(field, 0);
                let column_count = reader.varint();
                let row_count = reader.varint();
                let mut columns = Vec::new();
                for _ in 0..column_count {
                    let name = reader.string();
                    let type_name = reader.string();
                    let custom_serialization = reader.take(1)[0];
                    let data = decode_typed(reader.bytes, &mut reader.cursor, &type_name, row_count);
                    columns.push(IColumn {
                        name,
                        type_name,
                        custom_serialization,
                        data,
                    });
                }
                blocks.push(IBlock {
                    table_name,
                    row_count,
                    columns,
                });
            }
            Ok(blocks)
        }
    }

    /// Independent wire-value decoder: it reads the §4 little-endian / varint
    /// encoding itself and never calls the encoder helpers.
    fn decode_wire_values(
        domain: ValueDomain,
        bytes: &[u8],
        rows: usize,
    ) -> Result<Vec<LiteralValue>, ColumnarError> {
        let mut cursor = 0usize;
        let mut out = Vec::with_capacity(rows);
        for _ in 0..rows {
            let value = match domain {
                ValueDomain::Uint8 => {
                    let v = bytes[cursor];
                    cursor += 1;
                    LiteralValue::UInt(v as u64)
                }
                ValueDomain::Uint16 => {
                    let v = u16::from_le_bytes(bytes[cursor..cursor + 2].try_into().unwrap());
                    cursor += 2;
                    LiteralValue::UInt(v as u64)
                }
                ValueDomain::Uint32 => {
                    let v = u32::from_le_bytes(bytes[cursor..cursor + 4].try_into().unwrap());
                    cursor += 4;
                    LiteralValue::UInt(v as u64)
                }
                ValueDomain::Uint64 => {
                    let v = u64::from_le_bytes(bytes[cursor..cursor + 8].try_into().unwrap());
                    cursor += 8;
                    LiteralValue::UInt(v)
                }
                ValueDomain::Int8 => {
                    let v = bytes[cursor] as i8;
                    cursor += 1;
                    LiteralValue::Int(v as i64)
                }
                ValueDomain::Int16 => {
                    let v = i16::from_le_bytes(bytes[cursor..cursor + 2].try_into().unwrap());
                    cursor += 2;
                    LiteralValue::Int(v as i64)
                }
                ValueDomain::Int32 => {
                    let v = i32::from_le_bytes(bytes[cursor..cursor + 4].try_into().unwrap());
                    cursor += 4;
                    LiteralValue::Int(v as i64)
                }
                ValueDomain::Int64 => {
                    let v = i64::from_le_bytes(bytes[cursor..cursor + 8].try_into().unwrap());
                    cursor += 8;
                    LiteralValue::Int(v)
                }
                ValueDomain::Float64 => {
                    let v = f64::from_le_bytes(bytes[cursor..cursor + 8].try_into().unwrap());
                    cursor += 8;
                    LiteralValue::Float(v)
                }
                ValueDomain::Utf8 => {
                    let mut shift = 0u32;
                    let mut len = 0u64;
                    loop {
                        let byte = bytes[cursor];
                        cursor += 1;
                        len |= ((byte & 0x7f) as u64) << shift;
                        if byte & 0x80 == 0 {
                            break;
                        }
                        shift += 7;
                    }
                    let end = cursor + len as usize;
                    let v = String::from_utf8(bytes[cursor..end].to_vec()).unwrap();
                    cursor = end;
                    LiteralValue::String(v)
                }
                ValueDomain::FixedString { len } => {
                    let end = cursor + len as usize;
                    let v = bytes[cursor..end].to_vec();
                    cursor = end;
                    LiteralValue::FixedString(v)
                }
                ValueDomain::Date => {
                    let v = u16::from_le_bytes(bytes[cursor..cursor + 2].try_into().unwrap());
                    cursor += 2;
                    LiteralValue::Date(v as i32)
                }
                ValueDomain::DateTime => {
                    let v = u32::from_le_bytes(bytes[cursor..cursor + 4].try_into().unwrap());
                    cursor += 4;
                    LiteralValue::DateTime(v as i64)
                }
                other => {
                    return Err(ColumnarError::not_implemented(
                        "native_test_decode",
                        other.report_name(),
                    ))
                }
            };
            out.push(value);
        }
        Ok(out)
    }

    fn decode_typed(bytes: &[u8], cursor: &mut usize, type_name: &str, rows: u64) -> Vec<u8> {
        let start = *cursor;
        match type_name {
            "String" => {
                for _ in 0..rows {
                    let mut shift = 0u32;
                    let mut len = 0u64;
                    loop {
                        let byte = bytes[*cursor];
                        *cursor += 1;
                        len |= ((byte & 0x7f) as u64) << shift;
                        if byte & 0x80 == 0 {
                            break;
                        }
                        shift += 7;
                    }
                    *cursor += len as usize;
                }
            }
            other if other.starts_with("FixedString(") => {
                let len: usize = other
                    .trim_start_matches("FixedString(")
                    .trim_end_matches(')')
                    .parse()
                    .unwrap();
                *cursor += len * rows as usize;
            }
            "UInt8" | "Int8" => *cursor += rows as usize,
            "UInt16" | "Int16" | "Date" => *cursor += 2 * rows as usize,
            "UInt32" | "Int32" | "DateTime" => *cursor += 4 * rows as usize,
            "UInt64" | "Int64" | "Float64" => *cursor += 8 * rows as usize,
            other => panic!("independent reader does not know {other}"),
        }
        bytes[start..*cursor].to_vec()
    }
}
