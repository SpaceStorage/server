//! `025` T163 gate: the W3 scalar inventory and geo types.
//!
//! `Int128/256`, `UInt128/256`, `Float32`, `Bool`, `UUID`, `IPv4`, `IPv6` and the
//! geo types keep one canonical ClickHouse spelling, one canonical text form and
//! one little-endian binary form across SQL, Native, RowBinary and JSON. Wide
//! integers are read from exact decimal text, never through `f64`. Geo values
//! cannot be inserted through SQL until tuple literals land (`T166`), so their
//! codec and formats are exercised directly.

mod support;

use support::ch;

use spacestorage_columnar::exec::filter::compare_values;
use spacestorage_columnar::format::{
    decode_batch_column, encode_to_vec, value_text, FormatConfig, FormatKind,
};
use spacestorage_query::capability::{ColumnBatch, ColumnMeta, ColumnarResult, EncodedColumn};
use spacestorage_query::columnar_ir::ColumnarTableInfo;
use spacestorage_query::relational::LiteralValue;
use spacestorage_query::CancelToken;
use spacestorage_types::{Int256, Uint256, ValueDomain};

const INT128_MIN: &str = "-170141183460469231731687303715884105728";
const INT128_MAX: &str = "170141183460469231731687303715884105727";
const INT256_MIN: &str =
    "-57896044618658097711785492504343953926634992332820282019728792003956564819968";
const INT256_MAX: &str =
    "57896044618658097711785492504343953926634992332820282019728792003956564819967";
const UINT128_MAX: &str = "340282366920938463463374607431768211455";
const UINT256_MAX: &str =
    "115792089237316195423570985008687907853269984665640564039457584007913129639935";

fn int256(text: &str) -> LiteralValue {
    LiteralValue::Int256(Int256::from_decimal_str(text).unwrap())
}

fn uint256(text: &str) -> LiteralValue {
    LiteralValue::UInt256(Uint256::from_decimal_str(text).unwrap())
}

async fn create(
    engine: &std::sync::Arc<spacestorage_columnar::engine::ColumnarEngine>,
    sql: &str,
) -> ColumnarTableInfo {
    ch::run(engine, ch::plan_for(sql, &ch::stub("t"), "default", "default").unwrap())
        .await
        .unwrap();
    engine
        .catalog()
        .lookup("default", Some("default"), "t")
        .unwrap()
}

async fn insert(
    engine: &std::sync::Arc<spacestorage_columnar::engine::ColumnarEngine>,
    descriptor: &ColumnarTableInfo,
    sql: &str,
) -> Result<spacestorage_query::capability::ColumnarResult, spacestorage_query::ExecError> {
    let plan = ch::plan_for(sql, descriptor, "default", "default").unwrap();
    ch::run(engine, plan).await
}

async fn select(
    engine: &std::sync::Arc<spacestorage_columnar::engine::ColumnarEngine>,
    descriptor: &ColumnarTableInfo,
    sql: &str,
) -> spacestorage_query::capability::ColumnarResult {
    let plan = ch::plan_for(sql, descriptor, "default", "default").unwrap();
    ch::run(engine, plan).await.unwrap()
}

async fn scalar_table(
    engine: &std::sync::Arc<spacestorage_columnar::engine::ColumnarEngine>,
) -> ColumnarTableInfo {
    let descriptor = create(
        engine,
        "CREATE TABLE t (id UInt64, i128 Int128, u128 UInt128, i256 Int256, u256 UInt256, \
         f Float32, b Bool, u UUID, v4 IPv4, v6 IPv6, d Date32) \
         ENGINE = MergeTree() ORDER BY id",
    )
    .await;
    insert(
        engine,
        &descriptor,
        &format!(
            "INSERT INTO t VALUES \
             (1, '{INT128_MIN}', '0', '{INT256_MIN}', '{UINT256_MAX}', 1.5, 'true', \
              '550e8400-e29b-41d4-a716-446655440000', '192.168.0.1', '2001:db8::1', '1969-12-31'), \
             (2, '0', '{UINT128_MAX}', '0', '0', -2.5, '0', \
              '00000000-0000-0000-0000-000000000000', '0.0.0.0', '::', '1970-01-01'), \
             (3, '{INT128_MAX}', '1', '{INT256_MAX}', '1', 0.1, '1', \
              'ffffffff-ffff-ffff-ffff-ffffffffffff', '255.255.255.255', \
              'ffff:ffff:ffff:ffff:ffff:ffff:ffff:ffff', '2024-02-29')"
        ),
    )
    .await
    .unwrap();
    descriptor
}

fn expected_rows() -> Vec<[LiteralValue; 10]> {
    vec![
        [
            LiteralValue::Int128(INT128_MIN.parse().unwrap()),
            LiteralValue::UInt128(0),
            int256(INT256_MIN),
            uint256(UINT256_MAX),
            LiteralValue::Float32(1.5),
            LiteralValue::Bool(true),
            LiteralValue::Uuid(*uuid::Uuid::parse_str("550e8400-e29b-41d4-a716-446655440000").unwrap().as_bytes()),
            LiteralValue::Ipv4(u32::from_be_bytes([192, 168, 0, 1])),
            LiteralValue::Ipv6("2001:db8::1".parse::<std::net::Ipv6Addr>().unwrap().octets()),
            LiteralValue::Date32(-1),
        ],
        [
            LiteralValue::Int128(0),
            LiteralValue::UInt128(UINT128_MAX.parse().unwrap()),
            int256("0"),
            uint256("0"),
            LiteralValue::Float32(-2.5),
            LiteralValue::Bool(false),
            LiteralValue::Uuid([0; 16]),
            LiteralValue::Ipv4(0),
            LiteralValue::Ipv6([0; 16]),
            LiteralValue::Date32(0),
        ],
        [
            LiteralValue::Int128(INT128_MAX.parse().unwrap()),
            LiteralValue::UInt128(1),
            int256(INT256_MAX),
            uint256("1"),
            LiteralValue::Float32(0.1),
            LiteralValue::Bool(true),
            LiteralValue::Uuid([0xff; 16]),
            LiteralValue::Ipv4(u32::from_be_bytes([255, 255, 255, 255])),
            LiteralValue::Ipv6([0xff; 16]),
            LiteralValue::Date32(19_782),
        ],
    ]
}

fn expected_text_rows() -> Vec<[&'static str; 10]> {
    vec![
        [
            INT128_MIN,
            "0",
            INT256_MIN,
            UINT256_MAX,
            "1.5",
            "true",
            "550e8400-e29b-41d4-a716-446655440000",
            "192.168.0.1",
            "2001:db8::1",
            "1969-12-31",
        ],
        [
            "0",
            UINT128_MAX,
            "0",
            "0",
            "-2.5",
            "false",
            "00000000-0000-0000-0000-000000000000",
            "0.0.0.0",
            "::",
            "1970-01-01",
        ],
        [
            INT128_MAX,
            "1",
            INT256_MAX,
            "1",
            "0.1",
            "true",
            "ffffffff-ffff-ffff-ffff-ffffffffffff",
            "255.255.255.255",
            "ffff:ffff:ffff:ffff:ffff:ffff:ffff:ffff",
            "2024-02-29",
        ],
    ]
}

fn scalar_domains() -> Vec<ValueDomain> {
    vec![
        ValueDomain::Int128,
        ValueDomain::Uint128,
        ValueDomain::Int256,
        ValueDomain::Uint256,
        ValueDomain::Float32,
        ValueDomain::Bool,
        ValueDomain::Uuid,
        ValueDomain::Ipv4,
        ValueDomain::Ipv6,
        ValueDomain::Date32,
    ]
}

fn scalar_columns(result: &ColumnarResult) -> Vec<(String, ValueDomain, Vec<LiteralValue>)> {
    ch::result_columns(result)
}

fn ids(result: &ColumnarResult) -> Vec<u64> {
    ch::result_rows(result)
        .iter()
        .map(|row| match row[0] {
            LiteralValue::UInt(id) => id,
            ref other => panic!("expected UInt id, got {other:?}"),
        })
        .collect()
}

/// T163: every W3 scalar survives write/read through a part with the exact
/// ClickHouse type and its real typed value, not a `String` fallback.
#[tokio::test]
async fn every_w3_scalar_round_trips_with_the_exact_type() {
    let (engine, _dir) = ch::open_engine().await;
    let descriptor = scalar_table(&engine).await;

    let expected_domains = [
        "Int128",
        "UInt128",
        "Int256",
        "UInt256",
        "Float32",
        "Bool",
        "UUID",
        "IPv4",
        "IPv6",
        "Date32",
    ];
    for (position, expected) in expected_domains.iter().enumerate() {
        let domain = &descriptor.columns[position + 1].domain;
        assert_eq!(domain.clickhouse_type_name(), *expected);
        assert_eq!(domain.report_name(), expected.to_ascii_lowercase());
    }

    let result = select(
        &engine,
        &descriptor,
        "SELECT id, i128, u128, i256, u256, f, b, u, v4, v6, d FROM t ORDER BY id",
    )
    .await;
    let columns = scalar_columns(&result);
    assert_eq!(columns.len(), 11);
    let expected = expected_rows();
    let expected_text = expected_text_rows();
    for (column, domain) in columns.iter().skip(1).zip(scalar_domains()) {
        assert_eq!(column.1, domain);
        let values: Vec<LiteralValue> = expected.iter().map(|row| row[column_index(&column.0)].clone()).collect();
        assert_eq!(column.2, values, "column {}", column.0);
        for (value, text) in column.2.iter().zip(expected_text.iter()) {
            assert_eq!(
                value_text(domain.clone(), value).unwrap(),
                text[column_index(&column.0)],
                "canonical text for {}",
                column.0
            );
        }
    }
}

fn column_index(name: &str) -> usize {
    match name {
        "i128" => 0,
        "u128" => 1,
        "i256" => 2,
        "u256" => 3,
        "f" => 4,
        "b" => 5,
        "u" => 6,
        "v4" => 7,
        "v6" => 8,
        "d" => 9,
        other => panic!("unexpected column {other}"),
    }
}

/// T163: comparison has a total order over every W3 scalar family, so `WHERE`
/// and `ORDER BY` never fall back to text.
#[tokio::test]
async fn w3_scalars_compare_and_sort_by_value() {
    let (engine, _dir) = ch::open_engine().await;
    let descriptor = scalar_table(&engine).await;

    for (order_by, expected) in [
        ("i128", vec![1, 2, 3]),
        ("u128 DESC", vec![2, 3, 1]),
        ("i256", vec![1, 2, 3]),
        ("u256", vec![2, 3, 1]),
        ("f DESC", vec![1, 3, 2]),
        ("b, id", vec![2, 1, 3]),
        ("u", vec![2, 1, 3]),
        ("v4", vec![2, 1, 3]),
        ("v6", vec![2, 1, 3]),
        ("d", vec![1, 2, 3]),
    ] {
        let result = select(
            &engine,
            &descriptor,
            &format!("SELECT id FROM t ORDER BY {order_by}"),
        )
        .await;
        assert_eq!(ids(&result), expected, "ORDER BY {order_by}");
    }

    for (predicate, expected) in [
        ("i128 < 0", vec![1]),
        ("u256 = '1'", vec![3]),
        ("b = 1", vec![1, 3]),
        ("u = '550e8400-e29b-41d4-a716-446655440000'", vec![1]),
        ("v4 = '192.168.0.1'", vec![1]),
        ("d < '1970-01-01'", vec![1]),
    ] {
        let result = select(
            &engine,
            &descriptor,
            &format!("SELECT id FROM t WHERE {predicate} ORDER BY id"),
        )
        .await;
        assert_eq!(ids(&result), expected, "WHERE {predicate}");
    }
}

// -- independent Native / RowBinary readers ---------------------------------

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

fn read_points(reader: &mut Reader<'_>) -> Vec<[f64; 2]> {
    let count = reader.varint() as usize;
    (0..count)
        .map(|_| [f64::from_le_bytes(reader.array()), f64::from_le_bytes(reader.array())])
        .collect()
}

/// Read one §4 wire value from the bytes, independently of the encoder.
fn read_wire_value(reader: &mut Reader<'_>, domain: &ValueDomain) -> LiteralValue {
    match domain {
        ValueDomain::Int128 => LiteralValue::Int128(i128::from_le_bytes(reader.array())),
        ValueDomain::Uint128 => LiteralValue::UInt128(u128::from_le_bytes(reader.array())),
        ValueDomain::Int256 => LiteralValue::Int256(Int256::from_le_bytes(reader.array())),
        ValueDomain::Uint256 => LiteralValue::UInt256(Uint256::from_le_bytes(reader.array())),
        ValueDomain::Float32 => LiteralValue::Float32(f32::from_le_bytes(reader.array())),
        ValueDomain::Bool => LiteralValue::Bool(match reader.byte() {
            0 => false,
            1 => true,
            other => panic!("Bool byte {other} is not 0/1"),
        }),
        ValueDomain::Uuid => LiteralValue::Uuid(reader.array()),
        ValueDomain::Ipv4 => LiteralValue::Ipv4(u32::from_le_bytes(reader.array())),
        ValueDomain::Ipv6 => LiteralValue::Ipv6(reader.array()),
        ValueDomain::Date32 => LiteralValue::Date32(i32::from_le_bytes(reader.array())),
        ValueDomain::Point => {
            LiteralValue::Point([f64::from_le_bytes(reader.array()), f64::from_le_bytes(reader.array())])
        }
        ValueDomain::Ring => LiteralValue::Ring(read_points(reader)),
        ValueDomain::Polygon => {
            let rings = reader.varint() as usize;
            LiteralValue::Polygon((0..rings).map(|_| read_points(reader)).collect())
        }
        ValueDomain::MultiPolygon => {
            let polygons = reader.varint() as usize;
            LiteralValue::MultiPolygon(
                (0..polygons)
                    .map(|_| {
                        let rings = reader.varint() as usize;
                        (0..rings).map(|_| read_points(reader)).collect()
                    })
                    .collect(),
            )
        }
        other => panic!("no W3 wire reader for {}", other.report_name()),
    }
}

struct NativeBlock {
    names: Vec<String>,
    types: Vec<String>,
    rows: usize,
    values: Vec<Vec<LiteralValue>>,
}

fn decode_native(bytes: &[u8], domains: &[ValueDomain]) -> Vec<NativeBlock> {
    let mut reader = Reader::new(bytes);
    let mut blocks = Vec::new();
    while reader.at < bytes.len() {
        assert_eq!(reader.string(), "");
        assert_eq!(reader.varint(), 1);
        assert_eq!(reader.byte(), 0);
        assert_eq!(reader.varint(), 2);
        assert_eq!(i32::from_le_bytes(reader.array()), -1);
        assert_eq!(reader.varint(), 0);

        let columns = reader.varint() as usize;
        let rows = reader.varint() as usize;
        assert_eq!(columns, domains.len());
        let mut names = Vec::with_capacity(columns);
        let mut types = Vec::with_capacity(columns);
        let mut values = Vec::with_capacity(columns);
        for domain in domains {
            names.push(reader.string());
            types.push(reader.string());
            assert_eq!(reader.byte(), 0);
            values.push((0..rows).map(|_| read_wire_value(&mut reader, domain)).collect());
        }
        blocks.push(NativeBlock {
            names,
            types,
            rows,
            values,
        });
    }
    assert_eq!(reader.at, bytes.len());
    blocks
}

fn decode_rowbinary(bytes: &[u8], domains: &[ValueDomain], rows: usize) -> Vec<Vec<LiteralValue>> {
    let mut reader = Reader::new(bytes);
    let mut out = vec![Vec::with_capacity(domains.len()); rows];
    for row in out.iter_mut() {
        for domain in domains {
            row.push(read_wire_value(&mut reader, domain));
        }
    }
    assert_eq!(reader.at, bytes.len());
    out
}

fn encode_format(result: &ColumnarResult, kind: FormatKind) -> Vec<u8> {
    encode_to_vec(result, kind, &FormatConfig::default(), &CancelToken::new()).unwrap()
}

/// Build a three-row result over the W3 scalars, in the same order as the
/// SQL table's payload columns.
fn scalar_result() -> (ColumnarResult, Vec<ValueDomain>, Vec<Vec<LiteralValue>>) {
    let domains = scalar_domains();
    let rows = expected_rows();
    let mut columns = Vec::with_capacity(domains.len());
    let mut schema = Vec::with_capacity(domains.len());
    let mut expected = Vec::with_capacity(domains.len());
    for (ordinal, domain) in domains.iter().cloned().enumerate() {
        let values: Vec<LiteralValue> = rows.iter().map(|row| row[ordinal].clone()).collect();
        expected.push(values.clone());
        columns.push(EncodedColumn {
            ordinal: ordinal as u16,
            domain: domain.clone(),
            plain: spacestorage_columnar::plain::encode_column(domain.clone(), &values).unwrap(),
            nulls: None,
        });
        schema.push(ColumnMeta {
            name: format!("c{ordinal}"),
            domain,
            nullable: false,
        });
    }
    let result = ColumnarResult {
        schema,
        batches: vec![ColumnBatch {
            rows: 3,
            columns,
        }],
        tag: "select".into(),
        rows: 3,
        counters: Default::default(),
    };
    (result, domains, expected)
}

/// T163: Native and RowBinary carry the exact typed value for every W3 scalar,
/// and the Native header reports the canonical ClickHouse spelling.
#[test]
fn w3_scalars_round_trip_native_and_rowbinary() {
    let (result, domains, expected) = scalar_result();

    let native = decode_native(&encode_format(&result, FormatKind::Native), &domains);
    assert_eq!(native.len(), 1);
    let block = &native[0];
    assert_eq!(block.rows, 3);
    for (ordinal, domain) in domains.iter().enumerate() {
        assert_eq!(block.names[ordinal], format!("c{ordinal}"));
        assert_eq!(block.types[ordinal], domain.clickhouse_type_name());
        assert_eq!(block.values[ordinal], expected[ordinal], "native {domain:?}");
    }

    let rowbinary = decode_rowbinary(
        &encode_format(&result, FormatKind::RowBinary),
        &domains,
        3,
    );
    for (row, values) in rowbinary.iter().enumerate() {
        for (ordinal, domain) in domains.iter().enumerate() {
            assert_eq!(
                values[ordinal], expected[ordinal][row],
                "rowbinary row {row} column {domain:?}"
            );
        }
    }
}

/// T163: JSON keeps wide integers as exact decimal digits and emits UUID, IP,
/// date and geo text as strings, never through an `f64`.
#[test]
fn w3_scalar_json_is_exact_and_typed() {
    let (result, _domains, _expected) = scalar_result();
    let text = String::from_utf8(encode_format(&result, FormatKind::JsonEachRow)).unwrap();
    let lines: Vec<&str> = text.split_terminator('\n').collect();
    assert_eq!(lines.len(), 3);

    for (row, line) in lines.iter().enumerate() {
        let object: serde_json::Value = serde_json::from_str(line).unwrap();
        let object = object.as_object().unwrap();
        assert_eq!(object.len(), 10);

        let row_text = &expected_text_rows()[row];
        // Wide integers must appear as the full decimal text, not `1e+38`.
        for (ordinal, expected) in row_text.iter().enumerate().take(4) {
            let needle = format!("\"c{ordinal}\":{expected}");
            assert!(line.contains(&needle), "{needle} missing from {line}");
        }

        assert_eq!(
            object["c4"],
            serde_json::json!([1.5, -2.5, 0.1][row]),
            "row {row}: {line}"
        );
        assert_eq!(
            object["c5"],
            serde_json::json!([true, false, true][row]),
            "row {row}: {line}"
        );
        assert_eq!(object["c6"], serde_json::json!(row_text[6]));
        assert_eq!(object["c7"], serde_json::json!(row_text[7]));
        assert_eq!(object["c8"], serde_json::json!(row_text[8]));
        assert_eq!(object["c9"], serde_json::json!(row_text[9]));
    }
    assert!(lines[1].contains("\"c4\":-2.5"), "{}", lines[1]);
    assert!(lines[1].contains("\"c5\":false"), "{}", lines[1]);
    assert!(lines[2].contains("\"c4\":0.1"), "{}", lines[2]);
}

// -- geo types --------------------------------------------------------------

fn geo_values() -> Vec<(ValueDomain, LiteralValue)> {
    let ring = vec![[0.0, 0.0], [1.5, 2.5], [3.0, 4.0]];
    let ring2 = vec![[10.0, 10.0], [11.0, 10.0], [11.0, 11.0]];
    let ring3 = vec![[20.0, 20.0], [21.0, 20.0], [21.0, 21.0]];
    vec![
        (ValueDomain::Point, LiteralValue::Point([1.5, -2.25])),
        (ValueDomain::Ring, LiteralValue::Ring(ring.clone())),
        (
            ValueDomain::Polygon,
            LiteralValue::Polygon(vec![ring.clone(), ring2.clone()]),
        ),
        (
            ValueDomain::MultiPolygon,
            LiteralValue::MultiPolygon(vec![vec![ring, ring2], vec![ring3]]),
        ),
    ]
}

fn geo_result() -> (ColumnarResult, Vec<ValueDomain>, Vec<Vec<LiteralValue>>) {
    let values = geo_values();
    let domains: Vec<ValueDomain> = values.iter().map(|(domain, _)| domain.clone()).collect();
    let mut columns = Vec::new();
    let mut schema = Vec::new();
    let mut expected = Vec::new();
    for (ordinal, (domain, value)) in values.into_iter().enumerate() {
        let column = vec![value];
        expected.push(column.clone());
        columns.push(EncodedColumn {
            ordinal: ordinal as u16,
            domain: domain.clone(),
            plain: spacestorage_columnar::plain::encode_column(domain.clone(), &column).unwrap(),
            nulls: None,
        });
        schema.push(ColumnMeta {
            name: format!("g{ordinal}"),
            domain,
            nullable: false,
        });
    }
    let result = ColumnarResult {
        schema,
        batches: vec![ColumnBatch {
            rows: 1,
            columns,
        }],
        tag: "select".into(),
        rows: 1,
        counters: Default::default(),
    };
    (result, domains, expected)
}

const GEO_TEXT: [&str; 4] = [
    "(1.5,-2.25)",
    "[(0,0),(1.5,2.5),(3,4)]",
    "[[(0,0),(1.5,2.5),(3,4)],[(10,10),(11,10),(11,11)]]",
    "[[[(0,0),(1.5,2.5),(3,4)],[(10,10),(11,10),(11,11)]],[[(20,20),(21,20),(21,21)]]]",
];

/// T163: geo DDL reports the exact spelling even though rows cannot be inserted
/// until tuple literals exist.
#[tokio::test]
async fn geo_ddl_reports_the_exact_spelling() {
    let (engine, _dir) = ch::open_engine().await;
    let descriptor = create(
        &engine,
        "CREATE TABLE t (id UInt64, p Point, r Ring, pg Polygon, mp MultiPolygon) \
         ENGINE = MergeTree() ORDER BY id",
    )
    .await;
    for (position, expected) in ["Point", "Ring", "Polygon", "MultiPolygon"]
        .iter()
        .enumerate()
    {
        assert_eq!(descriptor.columns[position + 1].domain.clickhouse_type_name(), *expected);
    }

    let result = select(
        &engine,
        &descriptor,
        "SELECT id, p, r, pg, mp FROM t",
    )
    .await;
    let columns = ch::result_columns(&result);
    assert_eq!(columns.len(), 5);
    for (column, expected) in columns.iter().skip(1).zip(["Point", "Ring", "Polygon", "MultiPolygon"]) {
        assert_eq!(column.1.clickhouse_type_name(), expected);
        assert!(column.2.is_empty());
    }
}

/// T163: every geo type has a real plain codec, a canonical text form and a
/// canonical JSON string; the binary wire form is the independent reader's.
#[test]
fn geo_types_round_trip_plain_text_native_rowbinary_and_json() {
    let (result, domains, expected) = geo_result();

    for (ordinal, (domain, _)) in geo_values().into_iter().enumerate() {
        let decoded = decode_batch_column(&result.batches[0].columns[ordinal], 1).unwrap();
        assert_eq!(decoded, expected[ordinal], "plain {domain:?}");
        assert_eq!(
            value_text(domain.clone(), &decoded[0]).unwrap(),
            GEO_TEXT[ordinal],
            "text {domain:?}"
        );
    }

    let native = decode_native(&encode_format(&result, FormatKind::Native), &domains);
    assert_eq!(native.len(), 1);
    for (ordinal, (domain, _)) in geo_values().into_iter().enumerate() {
        assert_eq!(native[0].types[ordinal], domain.clickhouse_type_name());
        assert_eq!(native[0].values[ordinal], expected[ordinal], "native {domain:?}");
    }

    let rowbinary = decode_rowbinary(&encode_format(&result, FormatKind::RowBinary), &domains, 1);
    for (ordinal, (domain, _)) in geo_values().into_iter().enumerate() {
        assert_eq!(
            rowbinary[0][ordinal], expected[ordinal][0],
            "rowbinary {domain:?}"
        );
    }

    let json = String::from_utf8(encode_format(&result, FormatKind::JsonEachRow)).unwrap();
    let object: serde_json::Value = serde_json::from_str(json.trim_end()).unwrap();
    for (ordinal, expected) in GEO_TEXT.iter().enumerate() {
        assert_eq!(object[&format!("g{ordinal}")], serde_json::json!(expected));
    }
}

/// T163: geo comparisons order by geometry through the canonical key, without
/// coercing to text at the predicate layer.
#[test]
fn geo_values_compare_by_geometry() {
    let point = |x: f64, y: f64| LiteralValue::Point([x, y]);
    assert_eq!(compare_values(&point(1.0, 2.0), &point(1.0, 3.0)).unwrap(), std::cmp::Ordering::Less);
    assert_eq!(compare_values(&point(2.0, 0.0), &point(1.0, 3.0)).unwrap(), std::cmp::Ordering::Greater);

    let ring_a = LiteralValue::Ring(vec![[0.0, 0.0], [1.0, 1.0]]);
    let ring_b = LiteralValue::Ring(vec![[0.0, 0.0], [1.0, 2.0]]);
    assert_eq!(compare_values(&ring_a, &ring_b).unwrap(), std::cmp::Ordering::Less);
    let ring_c = LiteralValue::Ring(vec![[0.0, 0.0]]);
    assert_eq!(compare_values(&ring_c, &ring_a).unwrap(), std::cmp::Ordering::Less);

    let polygon_a = LiteralValue::Polygon(vec![vec![[0.0, 0.0], [1.0, 1.0]]]);
    let polygon_b = LiteralValue::Polygon(vec![vec![[0.0, 0.0], [1.0, 2.0]]]);
    assert_eq!(compare_values(&polygon_a, &polygon_b).unwrap(), std::cmp::Ordering::Less);

    let multi_a = LiteralValue::MultiPolygon(vec![vec![vec![[0.0, 0.0], [1.0, 1.0]]]]);
    let multi_b = LiteralValue::MultiPolygon(vec![vec![vec![[0.0, 0.0], [1.0, 2.0]]]]);
    assert_eq!(compare_values(&multi_a, &multi_b).unwrap(), std::cmp::Ordering::Less);
    assert_eq!(compare_values(&multi_a, &multi_a).unwrap(), std::cmp::Ordering::Equal);
}
