//! `025` T109: the five W1 output formats.
//!
//! Every format is exercised through the real encoder in
//! `spacestorage_columnar::format`; the decoders here are written from the
//! documented contract (`contracts/wire-refusals.md` §4–§5) rather than from
//! the encoder's helpers.

use spacestorage_columnar::error::ColumnarError;
use spacestorage_columnar::format::{encode, encode_to_vec, FormatConfig, FormatKind};
use spacestorage_query::capability::{ColumnBatch, ColumnMeta, ColumnarResult, EncodedColumn};
use spacestorage_query::relational::LiteralValue;
use spacestorage_query::CancelToken;
use spacestorage_types::ValueDomain;

const DOMAINS: [ValueDomain; 13] = [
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

fn sample(domain: ValueDomain) -> Vec<LiteralValue> {
    match domain {
        ValueDomain::Uint8 => vec![
            LiteralValue::UInt(1),
            LiteralValue::UInt(200),
            LiteralValue::UInt(255),
        ],
        ValueDomain::Uint16 => vec![
            LiteralValue::UInt(2),
            LiteralValue::UInt(4096),
            LiteralValue::UInt(65_535),
        ],
        ValueDomain::Uint32 => vec![
            LiteralValue::UInt(3),
            LiteralValue::UInt(100_000),
            LiteralValue::UInt(u32::MAX as u64),
        ],
        ValueDomain::Uint64 => vec![
            LiteralValue::UInt(4),
            LiteralValue::UInt(123_456_789_012),
            LiteralValue::UInt(u64::MAX),
        ],
        ValueDomain::Int8 => vec![
            LiteralValue::Int(-128),
            LiteralValue::Int(-1),
            LiteralValue::Int(127),
        ],
        ValueDomain::Int16 => vec![
            LiteralValue::Int(-32_768),
            LiteralValue::Int(-1),
            LiteralValue::Int(32_767),
        ],
        ValueDomain::Int32 => vec![
            LiteralValue::Int(i32::MIN as i64),
            LiteralValue::Int(-1),
            LiteralValue::Int(i32::MAX as i64),
        ],
        ValueDomain::Int64 => vec![
            LiteralValue::Int(i64::MIN),
            LiteralValue::Int(-1),
            LiteralValue::Int(i64::MAX),
        ],
        ValueDomain::Float64 => vec![
            LiteralValue::Float(0.5),
            LiteralValue::Float(-1.25),
            LiteralValue::Float(1.0e300),
        ],
        ValueDomain::Utf8 => vec![
            LiteralValue::String(String::new()),
            LiteralValue::String("plain".into()),
            LiteralValue::String("comma,\ttab\nnl \"q\" \\ ю".into()),
        ],
        ValueDomain::FixedString { .. } => vec![
            LiteralValue::FixedString(b"abcd".to_vec()),
            LiteralValue::FixedString(b"wxyz".to_vec()),
            LiteralValue::FixedString(b"0000".to_vec()),
        ],
        ValueDomain::Date => vec![
            LiteralValue::Date(0),
            LiteralValue::Date(19_723),
            LiteralValue::Date(20_000),
        ],
        ValueDomain::DateTime => vec![
            LiteralValue::DateTime(0),
            LiteralValue::DateTime(1_700_000_000),
            LiteralValue::DateTime(86_400),
        ],
        other => panic!("no sample for {}", other.report_name()),
    }
}

/// A 13-column, 3-row result in projection order with the descriptor names.
fn all_types() -> (ColumnarResult, Vec<Vec<LiteralValue>>) {
    let mut columns = Vec::new();
    let mut schema = Vec::new();
    let mut expected = Vec::new();
    for (ordinal, domain) in DOMAINS.iter().cloned().enumerate() {
        let values = sample(domain.clone());
        expected.push(values.clone());
        columns.push(EncodedColumn {
            ordinal: ordinal as u16,
            domain: domain.clone(),
            plain: spacestorage_columnar::plain::encode_column(domain.clone(), &values).unwrap(),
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
        batches: vec![ColumnBatch { rows: 3, columns }],
        tag: "select".into(),
        rows: 3,
        counters: Default::default(),
    };
    (result, expected)
}

fn encode_format(result: &ColumnarResult, kind: FormatKind) -> Vec<u8> {
    encode_to_vec(result, kind, &FormatConfig::default(), &CancelToken::new()).unwrap()
}

// -- independent decoders ---------------------------------------------------

struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, at: 0 }
    }

    fn byte(&mut self) -> u8 {
        let byte = self.bytes[self.at];
        self.at += 1;
        byte
    }

    fn take(&mut self, len: usize) -> &'a [u8] {
        let slice = &self.bytes[self.at..self.at + len];
        self.at += len;
        slice
    }

    fn array<const N: usize>(&mut self) -> [u8; N] {
        let mut out = [0u8; N];
        out.copy_from_slice(self.take(N));
        out
    }

    fn varint(&mut self) -> u64 {
        let mut value = 0u64;
        let mut shift = 0;
        loop {
            let byte = self.byte();
            value |= u64::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return value;
            }
            shift += 7;
        }
    }

    fn string(&mut self) -> String {
        let len = self.varint() as usize;
        String::from_utf8(self.take(len).to_vec()).unwrap()
    }
}

fn read_value(reader: &mut Reader<'_>, domain: ValueDomain) -> LiteralValue {
    match domain {
        ValueDomain::Uint8 => LiteralValue::UInt(u64::from(reader.byte())),
        ValueDomain::Uint16 => LiteralValue::UInt(u64::from(u16::from_le_bytes(reader.array()))),
        ValueDomain::Uint32 => LiteralValue::UInt(u64::from(u32::from_le_bytes(reader.array()))),
        ValueDomain::Uint64 => LiteralValue::UInt(u64::from_le_bytes(reader.array())),
        ValueDomain::Int8 => LiteralValue::Int(i64::from(reader.byte() as i8)),
        ValueDomain::Int16 => LiteralValue::Int(i64::from(i16::from_le_bytes(reader.array()))),
        ValueDomain::Int32 => LiteralValue::Int(i64::from(i32::from_le_bytes(reader.array()))),
        ValueDomain::Int64 => LiteralValue::Int(i64::from_le_bytes(reader.array())),
        ValueDomain::Float64 => LiteralValue::Float(f64::from_le_bytes(reader.array())),
        ValueDomain::Utf8 => {
            let len = reader.varint() as usize;
            LiteralValue::String(String::from_utf8(reader.take(len).to_vec()).unwrap())
        }
        ValueDomain::FixedString { len } => {
            LiteralValue::FixedString(reader.take(len as usize).to_vec())
        }
        ValueDomain::Date => {
            LiteralValue::Date(i32::from(u16::from_le_bytes(reader.array())))
        }
        ValueDomain::DateTime => {
            LiteralValue::DateTime(i64::from(u32::from_le_bytes(reader.array())))
        }
        other => panic!("no reader for {}", other.report_name()),
    }
}

struct NativeBlock {
    names: Vec<String>,
    types: Vec<String>,
    rows: usize,
    values: Vec<Vec<LiteralValue>>,
}

/// Decode the §4 Data block body. The HTTP body carries no packet id.
fn decode_native(bytes: &[u8]) -> Vec<NativeBlock> {
    let mut reader = Reader::new(bytes);
    let mut blocks = Vec::new();
    while reader.at < bytes.len() {
        assert_eq!(reader.string(), "", "table_name is empty for a result set");
        // BlockInfo: is_overflows=0, bucket_num=-1, num_fields end marker.
        assert_eq!(reader.varint(), 1);
        assert_eq!(reader.byte(), 0);
        assert_eq!(reader.varint(), 2);
        assert_eq!(i32::from_le_bytes(reader.array()), -1);
        assert_eq!(reader.varint(), 0);

        let columns = reader.varint() as usize;
        let rows = reader.varint() as usize;
        let mut names = Vec::with_capacity(columns);
        let mut types = Vec::with_capacity(columns);
        let mut values = Vec::with_capacity(columns);
        for ordinal in 0..columns {
            names.push(reader.string());
            types.push(reader.string());
            assert_eq!(reader.byte(), 0, "custom_serialization");
            let domain = DOMAINS
                .get(ordinal)
                .cloned()
                .unwrap_or_else(|| panic!("block has more columns than domains"));
            let column: Vec<LiteralValue> =
                (0..rows).map(|_| read_value(&mut reader, domain.clone())).collect();
            values.push(column);
        }
        blocks.push(NativeBlock {
            names,
            types,
            rows,
            values,
        });
    }
    assert_eq!(reader.at, bytes.len(), "no trailing bytes after the blocks");
    blocks
}

/// Decode concatenated row-major §4 values.
fn decode_rowbinary(bytes: &[u8], rows: usize) -> Vec<Vec<LiteralValue>> {
    let mut reader = Reader::new(bytes);
    let mut out = vec![Vec::with_capacity(DOMAINS.len()); rows];
    for row in 0..rows {
        for domain in DOMAINS {
            out[row].push(read_value(&mut reader, domain));
        }
    }
    assert_eq!(reader.at, bytes.len(), "no counts and no trailing bytes");
    out
}

/// RFC 4180 reader: quoted fields may contain commas, CR, LF and doubled quotes.
fn parse_csv(text: &str) -> Vec<Vec<String>> {
    let mut rows = Vec::new();
    let mut row = Vec::new();
    let mut field = String::new();
    let mut quoted = false;
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if quoted {
            match ch {
                '"' if chars.peek() == Some(&'"') => {
                    chars.next();
                    field.push('"');
                }
                '"' => quoted = false,
                other => field.push(other),
            }
        } else {
            match ch {
                '"' => quoted = true,
                ',' => row.push(std::mem::take(&mut field)),
                '\r' => {}
                '\n' => {
                    row.push(std::mem::take(&mut field));
                    rows.push(std::mem::take(&mut row));
                }
                other => field.push(other),
            }
        }
    }
    assert!(!quoted, "unterminated quoted CSV field");
    assert!(field.is_empty() && row.is_empty(), "missing final newline");
    rows
}

fn unescape_tsv(field: &str) -> String {
    let mut out = String::new();
    let mut chars = field.chars();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        match chars.next().expect("trailing backslash in TSV") {
            't' => out.push('\t'),
            'n' => out.push('\n'),
            'r' => out.push('\r'),
            '\\' => out.push('\\'),
            other => panic!("unknown TSV escape \\{other}"),
        }
    }
    out
}

fn parse_tsv(text: &str) -> Vec<Vec<String>> {
    assert!(text.is_empty() || text.ends_with('\n'));
    text.split_terminator('\n')
        .map(|line| line.split('\t').map(unescape_tsv).collect())
        .collect()
}

// -- expected text ----------------------------------------------------------

fn expected_text(value: &LiteralValue) -> String {
    match value {
        LiteralValue::UInt(v) => v.to_string(),
        LiteralValue::Int(v) => v.to_string(),
        LiteralValue::Float(v) => format!("{v}"),
        LiteralValue::String(v) => v.clone(),
        LiteralValue::FixedString(bytes) => String::from_utf8(bytes.clone()).unwrap(),
        LiteralValue::Date(days) => match days {
            0 => "1970-01-01",
            19_723 => "2024-01-01",
            20_000 => "2024-10-04",
            other => panic!("no text for Date({other})"),
        }
        .into(),
        LiteralValue::DateTime(seconds) => match seconds {
            0 => "1970-01-01 00:00:00",
            1_700_000_000 => "2023-11-14 22:13:20",
            86_400 => "1970-01-02 00:00:00",
            other => panic!("no text for DateTime({other})"),
        }
        .into(),
        other => panic!("no W1 text for {other:?}"),
    }
}

fn expected_json(value: &LiteralValue) -> serde_json::Value {
    match value {
        LiteralValue::UInt(v) => serde_json::json!(v),
        LiteralValue::Int(v) => serde_json::json!(v),
        LiteralValue::Float(v) => serde_json::json!(v),
        LiteralValue::String(v) => serde_json::json!(v),
        LiteralValue::FixedString(bytes) => {
            serde_json::json!(String::from_utf8(bytes.clone()).unwrap())
        }
        LiteralValue::Date(_) | LiteralValue::DateTime(_) => {
            serde_json::json!(expected_text(value))
        }
        other => panic!("no W1 json for {other:?}"),
    }
}

fn expected_type(domain: ValueDomain) -> String {
    match domain {
        ValueDomain::Uint8 => "UInt8",
        ValueDomain::Uint16 => "UInt16",
        ValueDomain::Uint32 => "UInt32",
        ValueDomain::Uint64 => "UInt64",
        ValueDomain::Int8 => "Int8",
        ValueDomain::Int16 => "Int16",
        ValueDomain::Int32 => "Int32",
        ValueDomain::Int64 => "Int64",
        ValueDomain::Float64 => "Float64",
        ValueDomain::Utf8 => "String",
        ValueDomain::Date => "Date",
        ValueDomain::DateTime => "DateTime",
        ValueDomain::FixedString { len } => return format!("FixedString({len})"),
        other => panic!("no ClickHouse type for {}", other.report_name()),
    }
    .into()
}

// -- T109 tests -------------------------------------------------------------

/// T109: every W1 type survives every W1 format. Native/RowBinary are compared
/// as typed values; CSV/TSV as contract text; JSONEachRow as parsed JSON.
#[test]
fn all_five_formats_round_trip_all_13_types() {
    let (result, expected) = all_types();

    let native = decode_native(&encode_format(&result, FormatKind::Native));
    assert_eq!(native.len(), 1, "one block for one batch");
    let block = &native[0];
    assert_eq!(block.rows, 3);
    assert_eq!(block.names.len(), DOMAINS.len());
    for (ordinal, domain) in DOMAINS.iter().cloned().enumerate() {
        assert_eq!(block.names[ordinal], format!("c{ordinal}"));
        assert_eq!(block.types[ordinal], expected_type(domain));
        assert_eq!(block.values[ordinal], expected[ordinal], "native column {ordinal}");
    }

    let rowbinary = decode_rowbinary(&encode_format(&result, FormatKind::RowBinary), 3);
    for (row, values) in rowbinary.iter().enumerate() {
        for (ordinal, domain) in DOMAINS.iter().cloned().enumerate() {
            assert_eq!(
                values[ordinal], expected[ordinal][row],
                "rowbinary row {row} column {ordinal} ({})",
                domain.report_name()
            );
        }
    }

    for kind in [FormatKind::Csv, FormatKind::Tsv] {
        let text = String::from_utf8(encode_format(&result, kind)).unwrap();
        let rows = match kind {
            FormatKind::Csv => parse_csv(&text),
            _ => parse_tsv(&text),
        };
        assert_eq!(rows.len(), 3, "{}", kind.as_str());
        for (row, cells) in rows.iter().enumerate() {
            assert_eq!(cells.len(), DOMAINS.len(), "{}", kind.as_str());
            for (ordinal, value) in expected.iter().enumerate() {
                assert_eq!(
                    cells[ordinal],
                    expected_text(&value[row]),
                    "{} row {row} column {ordinal}",
                    kind.as_str()
                );
            }
        }
    }

    let json = String::from_utf8(encode_format(&result, FormatKind::JsonEachRow)).unwrap();
    let lines: Vec<&str> = json.split_terminator('\n').collect();
    assert_eq!(lines.len(), 3);
    for (row, line) in lines.iter().enumerate() {
        let object: serde_json::Value = serde_json::from_str(line).unwrap();
        let object = object.as_object().unwrap();
        assert_eq!(object.len(), DOMAINS.len());
        // serde_json's map may sort keys, so check the raw line keeps the
        // projection order (the contract requires the encoder's order).
        let mut previous = 0usize;
        for ordinal in 0..DOMAINS.len() {
            let needle = format!("\"c{ordinal}\":");
            let at = line.find(&needle).unwrap_or_else(|| panic!("{needle} missing"));
            assert!(at >= previous, "key {needle} out of projection order");
            previous = at + needle.len();
        }
        for (ordinal, value) in expected.iter().enumerate() {
            assert_eq!(
                object[&format!("c{ordinal}")],
                expected_json(&value[row]),
                "jsoneachrow row {row} column {ordinal}"
            );
        }
    }
}

/// T109: CSV doubles quotes and quotes commas/CR/LF; TSV backslash-escapes tab,
/// newline, CR and backslash. Both remain reversible.
#[test]
fn csv_tsv_escaping_matrix() {
    let values = vec![
        LiteralValue::String("plain".into()),
        LiteralValue::String("a,b".into()),
        LiteralValue::String("a\"b".into()),
        LiteralValue::String("a\nb".into()),
        LiteralValue::String("a\rb".into()),
        LiteralValue::String("a\\b".into()),
        LiteralValue::String(String::new()),
    ];
    let originals: Vec<String> = values
        .iter()
        .map(|value| match value {
            LiteralValue::String(text) => text.clone(),
            _ => unreachable!(),
        })
        .collect();
    let result = one_column(ValueDomain::Utf8, values);

    let csv = String::from_utf8(encode_format(&result, FormatKind::Csv)).unwrap();
    assert_eq!(
        csv,
        "plain\n\"a,b\"\n\"a\"\"b\"\n\"a\nb\"\n\"a\rb\"\na\\b\n\n"
    );
    let parsed = parse_csv(&csv);
    assert_eq!(parsed.len(), originals.len());
    for (row, cells) in parsed.iter().enumerate() {
        assert_eq!(cells, &vec![originals[row].clone()], "csv row {row}");
    }

    let tsv = String::from_utf8(encode_format(&result, FormatKind::Tsv)).unwrap();
    assert_eq!(
        tsv,
        "plain\na,b\na\"b\na\\nb\na\\rb\na\\\\b\n\n"
    );
    let parsed = parse_tsv(&tsv);
    assert_eq!(parsed.len(), originals.len());
    for (row, cells) in parsed.iter().enumerate() {
        assert_eq!(cells, &vec![originals[row].clone()], "tsv row {row}");
    }
}

/// T109: JSON numbers stay numbers, dates are strings, UTF-8 is emitted as
/// UTF-8 (no `\u` escaping of `é`), and keys follow projection order.
#[test]
fn jsoneachrow_number_date_and_utf8_representation() {
    let domains = [
        ValueDomain::Uint64,
        ValueDomain::Float64,
        ValueDomain::Date,
        ValueDomain::DateTime,
        ValueDomain::Utf8,
    ];
    let values = vec![
        vec![LiteralValue::UInt(7)],
        vec![LiteralValue::Float(1.5)],
        vec![LiteralValue::Date(0)],
        vec![LiteralValue::DateTime(0)],
        vec![LiteralValue::String("hé\"llo\n".into())],
    ];
    let names = ["n", "f", "d", "dt", "s"];
    let mut columns = Vec::new();
    let mut schema = Vec::new();
    for (ordinal, domain) in domains.iter().cloned().enumerate() {
        columns.push(EncodedColumn {
            ordinal: ordinal as u16,
            domain: domain.clone(),
            plain: spacestorage_columnar::plain::encode_column(domain.clone(), &values[ordinal]).unwrap(),
            nulls: None,
        });
        schema.push(ColumnMeta {
            name: names[ordinal].into(),
            domain: domain.clone(),
            nullable: false,
        });
    }
    let result = ColumnarResult {
        schema,
        batches: vec![ColumnBatch { rows: 1, columns }],
        tag: "select".into(),
        rows: 1,
        counters: Default::default(),
    };

    let text = String::from_utf8(encode_format(&result, FormatKind::JsonEachRow)).unwrap();
    assert_eq!(
        text,
        "{\"n\":7,\"f\":1.5,\"d\":\"1970-01-01\",\"dt\":\"1970-01-01 00:00:00\",\"s\":\"hé\\\"llo\\n\"}\n"
    );

    let object: serde_json::Value = serde_json::from_str(text.trim_end()).unwrap();
    assert!(object["n"].is_u64(), "integers are JSON numbers");
    assert!(object["f"].is_f64(), "floats are JSON numbers");
    assert!(object["d"].is_string(), "dates are JSON strings");
    assert!(object["dt"].is_string(), "datetimes are JSON strings");
    assert_eq!(object["s"], serde_json::json!("hé\"llo\n"));
}

/// T109: a zero-row result keeps the Native schema and produces no row bytes in
/// the row formats; a result with no batch produces no Native block at all.
#[test]
fn empty_result_has_the_right_shape() {
    let cancel = CancelToken::new();
    let config = FormatConfig::default();

    // A zero-row batch: Native still carries the column names/types.
    let mut columns = Vec::new();
    let mut schema = Vec::new();
    for (ordinal, domain) in [ValueDomain::Uint64, ValueDomain::Utf8]
        .iter()
        .cloned()
        .enumerate()
    {
        columns.push(EncodedColumn {
            ordinal: ordinal as u16,
            domain: domain.clone(),
            plain: spacestorage_columnar::plain::encode_column(domain.clone(), &[]).unwrap(),
            nulls: None,
        });
        schema.push(ColumnMeta {
            name: format!("c{ordinal}"),
            domain: domain.clone(),
            nullable: false,
        });
    }
    let empty = ColumnarResult {
        schema,
        batches: vec![ColumnBatch { rows: 0, columns }],
        tag: "select".into(),
        rows: 0,
        counters: Default::default(),
    };

    let native = decode_native(&encode_format(&empty, FormatKind::Native));
    assert_eq!(native.len(), 1);
    assert_eq!(native[0].rows, 0);
    assert_eq!(native[0].names, vec!["c0".to_string(), "c1".to_string()]);
    assert_eq!(native[0].types, vec!["UInt64".to_string(), "String".to_string()]);
    assert!(native[0].values.iter().all(Vec::is_empty));

    for kind in [
        FormatKind::RowBinary,
        FormatKind::Csv,
        FormatKind::Tsv,
        FormatKind::JsonEachRow,
    ] {
        assert!(
            encode_to_vec(&empty, kind, &config, &cancel).unwrap().is_empty(),
            "{} must emit no row bytes",
            kind.as_str()
        );
    }

    // T239: a result with no batch but a schema still carries one zero-row
    // Native block with the column names and types, never a 0-column block.
    let mut no_batches = empty.clone();
    no_batches.batches.clear();
    let native = decode_native(&encode_format(&no_batches, FormatKind::Native));
    assert_eq!(native.len(), 1);
    assert_eq!(native[0].rows, 0);
    assert_eq!(native[0].names, vec!["c0".to_string(), "c1".to_string()]);
    assert_eq!(native[0].types, vec!["UInt64".to_string(), "String".to_string()]);
    assert!(native[0].values.iter().all(Vec::is_empty));
    for kind in [
        FormatKind::RowBinary,
        FormatKind::Csv,
        FormatKind::Tsv,
        FormatKind::JsonEachRow,
    ] {
        assert!(
            encode_to_vec(&no_batches, kind, &config, &cancel)
                .unwrap()
                .is_empty(),
            "{} must emit no row bytes for a zero-row result",
            kind.as_str()
        );
    }

    // A result with neither a batch nor a schema produces no block at all.
    let empty_schema = ColumnarResult::default();
    assert!(
        encode_to_vec(&empty_schema, FormatKind::Native, &config, &cancel)
            .unwrap()
            .is_empty(),
        "a no-batch, no-schema result is not a fake 0-column block"
    );
}

/// T109: an unknown format is `48` at name resolution, so no sink call and no
/// first row can happen.
#[test]
fn unknown_format_refuses_48_before_the_first_row() {
    let (result, _) = all_types();
    for name in ["Parquet", "ORC", "Avro", "TSVWithNames", ""] {
        let error = FormatKind::from_name(name).unwrap_err();
        assert_eq!(error.code(), 48, "{name}");
        if !name.is_empty() {
            assert!(
                format!("{error}").to_lowercase().contains(&name.to_lowercase()),
                "{error} does not name {name}"
            );
        }
    }

    // A resolved kind is the only way into `encode`; the refusal above returns
    // before any sink can observe a byte.
    let mut calls = 0usize;
    let mut sink = |chunk: &[u8]| -> Result<(), ColumnarError> {
        calls += 1;
        assert!(!chunk.is_empty());
        Ok(())
    };
    let kind = FormatKind::from_name("TSV").unwrap();
    let bytes = encode(
        &result,
        kind,
        &FormatConfig::default(),
        &CancelToken::new(),
        &mut sink,
    )
    .unwrap();
    assert!(bytes > 0);
    assert!(calls > 0);
}

fn one_column(domain: ValueDomain, values: Vec<LiteralValue>) -> ColumnarResult {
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
                plain: spacestorage_columnar::plain::encode_column(domain.clone(), &values).unwrap(),
                nulls: None,
            }],
        }],
        tag: "select".into(),
        rows: u64::from(rows),
        counters: Default::default(),
    }
}
