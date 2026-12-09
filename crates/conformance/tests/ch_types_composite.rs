//! `025` T166 gate: `Array`, `Tuple`, `Map` and `Nested` as one type tree over
//! `ValueDomain` (`FR-CH-049–052`), carried through DDL, parts, `ARRAY JOIN`
//! and every output format.

mod support;

use support::ch;

use spacestorage_columnar::format::{FormatConfig, FormatKind, encode_to_vec};
use spacestorage_query::CancelToken;
use spacestorage_query::capability::ColumnarResult;
use spacestorage_query::columnar_ir::ColumnarTableInfo;
use spacestorage_query::relational::LiteralValue;
use spacestorage_types::ValueDomain;

async fn create(
    engine: &spacestorage_columnar::engine::ColumnarEngine,
    sql: &str,
) -> ColumnarTableInfo {
    ch::run(
        engine,
        ch::plan_for(sql, &ch::stub("t"), "default", "default").unwrap(),
    )
    .await
    .unwrap();
    engine
        .catalog()
        .lookup("default", Some("default"), "t")
        .unwrap()
}

async fn insert(
    engine: &spacestorage_columnar::engine::ColumnarEngine,
    descriptor: &ColumnarTableInfo,
    sql: &str,
) {
    ch::run(
        engine,
        ch::plan_for(sql, descriptor, "default", "default").unwrap(),
    )
    .await
    .unwrap();
}

async fn select(
    engine: &spacestorage_columnar::engine::ColumnarEngine,
    descriptor: &ColumnarTableInfo,
    sql: &str,
) -> ColumnarResult {
    ch::run(
        engine,
        ch::plan_for(sql, descriptor, "default", "default").unwrap(),
    )
    .await
    .unwrap()
}

async fn select_system_columns(
    engine: &spacestorage_columnar::engine::ColumnarEngine,
    sql: &str,
) -> ColumnarResult {
    let descriptor = spacestorage_columnar::system::descriptor(
        spacestorage_query::columnar_ir::SystemTable::Columns,
    );
    ch::run(
        engine,
        ch::plan_for(sql, &descriptor, "default", "system").unwrap(),
    )
    .await
    .unwrap()
}

async fn select_system_settings(
    engine: &spacestorage_columnar::engine::ColumnarEngine,
    sql: &str,
) -> ColumnarResult {
    let descriptor = spacestorage_columnar::system::descriptor(
        spacestorage_query::columnar_ir::SystemTable::Settings,
    );
    ch::run(
        engine,
        ch::plan_for(sql, &descriptor, "default", "system").unwrap(),
    )
    .await
    .unwrap()
}

fn encode_format(result: &ColumnarResult, kind: FormatKind) -> Vec<u8> {
    encode_to_vec(result, kind, &FormatConfig::default(), &CancelToken::new()).unwrap()
}

const COMPOSITE_DDL: &str = "CREATE TABLE t (\
    id UInt64, \
    a Array(UInt8), \
    aa Array(Array(String)), \
    tup Tuple(UInt8, String), \
    named Tuple(x UInt8, y String), \
    m Map(String, UInt64), \
    n Nested(k UInt8, s String), \
    na Nullable(Array(UInt8))\
) ENGINE = MergeTree() ORDER BY id";

async fn fixture() -> (
    std::sync::Arc<spacestorage_columnar::engine::ColumnarEngine>,
    tempfile::TempDir,
    ColumnarTableInfo,
) {
    let (engine, dir) = ch::open_engine().await;
    let descriptor = create(&engine, COMPOSITE_DDL).await;
    insert(
        &engine,
        &descriptor,
        "INSERT INTO t VALUES \
         (1, [1, 2], [['a', 'b'], []], (7, 'x'), (8, 'y'), \
          map('k', 1, 'z', 2), [(1, 'p'), (2, 'q')], NULL), \
         (2, [], [], (9, 'z'), (10, 'w'), map(), [], [3])",
    )
    .await;
    (engine, dir, descriptor)
}

/// T166/FR-CH-058: `DESCRIBE` and `system.columns` spell every composite with
/// ClickHouse's own spelling, including `Nested(...)` as the array-of-structs.
#[tokio::test]
async fn describe_and_system_columns_spell_composites_exactly() {
    let (engine, _dir, descriptor) = fixture().await;

    let expected = [
        ("id", "UInt64"),
        ("a", "Array(UInt8)"),
        ("aa", "Array(Array(String))"),
        ("tup", "Tuple(UInt8, String)"),
        ("named", "Tuple(x UInt8, y String)"),
        ("m", "Map(String, UInt64)"),
        ("n", "Nested(k UInt8, s String)"),
        ("na", "Nullable(Array(UInt8))"),
    ];

    let described = select(&engine, &descriptor, "DESCRIBE t").await;
    let rows = ch::result_rows(&described);
    for (position, (name, ty)) in expected.iter().enumerate() {
        assert_eq!(rows[position][0], LiteralValue::String((*name).into()));
        assert_eq!(rows[position][1], LiteralValue::String((*ty).into()));
    }

    let columns = select_system_columns(
        &engine,
        "SELECT name, type FROM system.columns WHERE table = 't' ORDER BY position",
    )
    .await;
    let rows = ch::result_rows(&columns);
    for (position, (name, ty)) in expected.iter().enumerate() {
        assert_eq!(rows[position][0], LiteralValue::String((*name).into()));
        assert_eq!(rows[position][1], LiteralValue::String((*ty).into()));
    }
}

/// T166/FR-CH-049–052: insert stores and select returns real composite values,
/// not strings: empty arrays, nested arrays, named/unnamed tuples, maps and the
/// `Nested` array-of-tuples.
#[tokio::test]
async fn composite_values_round_trip_through_parts() {
    let (engine, _dir, descriptor) = fixture().await;
    let result = select(
        &engine,
        &descriptor,
        "SELECT id, a, aa, tup, named, m, n, na FROM t ORDER BY id",
    )
    .await;
    let rows = ch::result_rows(&result);
    assert_eq!(rows.len(), 2);

    assert_eq!(rows[0][0], LiteralValue::UInt(1));
    assert_eq!(
        rows[0][1],
        LiteralValue::Array(vec![LiteralValue::UInt(1), LiteralValue::UInt(2)])
    );
    assert_eq!(
        rows[0][2],
        LiteralValue::Array(vec![
            LiteralValue::Array(vec![
                LiteralValue::String("a".into()),
                LiteralValue::String("b".into()),
            ]),
            LiteralValue::Array(vec![]),
        ])
    );
    assert_eq!(
        rows[0][3],
        LiteralValue::Tuple(vec![
            LiteralValue::UInt(7),
            LiteralValue::String("x".into()),
        ])
    );
    assert_eq!(
        rows[0][4],
        LiteralValue::Tuple(vec![
            LiteralValue::UInt(8),
            LiteralValue::String("y".into()),
        ])
    );
    assert_eq!(
        rows[0][5],
        LiteralValue::Map(vec![
            (LiteralValue::String("k".into()), LiteralValue::UInt(1),),
            (LiteralValue::String("z".into()), LiteralValue::UInt(2),),
        ])
    );
    assert_eq!(
        rows[0][6],
        LiteralValue::Array(vec![
            LiteralValue::Tuple(vec![
                LiteralValue::UInt(1),
                LiteralValue::String("p".into()),
            ]),
            LiteralValue::Tuple(vec![
                LiteralValue::UInt(2),
                LiteralValue::String("q".into()),
            ]),
        ])
    );
    assert_eq!(rows[0][7], LiteralValue::Null);

    assert_eq!(rows[1][0], LiteralValue::UInt(2));
    assert_eq!(rows[1][1], LiteralValue::Array(vec![]));
    assert_eq!(rows[1][2], LiteralValue::Array(vec![]));
    assert_eq!(rows[1][5], LiteralValue::Map(vec![]));
    assert_eq!(rows[1][6], LiteralValue::Array(vec![]));
    assert_eq!(rows[1][7], LiteralValue::Array(vec![LiteralValue::UInt(3)]));

    // The schema carries the composite domains, not a String fallback.
    let columns = ch::result_columns(&result);
    assert_eq!(
        columns[1].1,
        ValueDomain::Array {
            inner: Box::new(ValueDomain::Uint8),
            depth: 1,
        }
    );
    assert!(matches!(
        columns[6].1,
        ValueDomain::Array { ref inner, .. } if matches!(**inner, ValueDomain::Tuple { nested: true, .. })
    ));
}

/// T166/FR-CH-059: Native and RowBinary encode the declared composite domains
/// and an independent reader gets the same values back.
#[tokio::test]
async fn native_and_rowbinary_round_trip_composites() {
    let (engine, _dir, descriptor) = fixture().await;
    let result = select(
        &engine,
        &descriptor,
        "SELECT a, tup, m, n FROM t ORDER BY id",
    )
    .await;
    let domains = vec![
        ValueDomain::Array {
            inner: Box::new(ValueDomain::Uint8),
            depth: 1,
        },
        ValueDomain::Tuple {
            fields: vec![ValueDomain::Uint8, ValueDomain::Utf8],
            names: vec![None, None],
            depth: 1,
            nested: false,
        },
        ValueDomain::Map {
            key: Box::new(ValueDomain::Utf8),
            value: Box::new(ValueDomain::Uint64),
            depth: 1,
        },
        ValueDomain::Array {
            inner: Box::new(ValueDomain::Tuple {
                fields: vec![ValueDomain::Uint8, ValueDomain::Utf8],
                names: vec![Some("k".into()), Some("s".into())],
                depth: 2,
                nested: true,
            }),
            depth: 1,
        },
    ];

    let native = encode_format(&result, FormatKind::Native);
    let blocks = decode_native(&native, &domains);
    assert_eq!(blocks.len(), 1);
    assert_eq!(
        blocks[0].types,
        vec![
            "Array(UInt8)",
            "Tuple(UInt8, String)",
            "Map(String, UInt64)",
            "Nested(k UInt8, s String)",
        ]
    );
    assert_eq!(blocks[0].values[0][0], composite_row()[0]);
    assert_eq!(blocks[0].values[1][0], composite_row()[1]);
    assert_eq!(blocks[0].values[2][0], composite_row()[2]);
    assert_eq!(blocks[0].values[3][0], composite_row()[3]);

    let rowbinary = encode_format(&result, FormatKind::RowBinary);
    let rows = decode_rowbinary(&rowbinary, &domains, 2);
    assert_eq!(rows[0], composite_row());
    assert_eq!(rows[1][0], LiteralValue::Array(vec![]));
    assert_eq!(rows[1][2], LiteralValue::Map(vec![]));
}

fn composite_row() -> Vec<LiteralValue> {
    vec![
        LiteralValue::Array(vec![LiteralValue::UInt(1), LiteralValue::UInt(2)]),
        LiteralValue::Tuple(vec![
            LiteralValue::UInt(7),
            LiteralValue::String("x".into()),
        ]),
        LiteralValue::Map(vec![
            (LiteralValue::String("k".into()), LiteralValue::UInt(1)),
            (LiteralValue::String("z".into()), LiteralValue::UInt(2)),
        ]),
        LiteralValue::Array(vec![
            LiteralValue::Tuple(vec![
                LiteralValue::UInt(1),
                LiteralValue::String("p".into()),
            ]),
            LiteralValue::Tuple(vec![
                LiteralValue::UInt(2),
                LiteralValue::String("q".into()),
            ]),
        ]),
    ]
}

/// T166/FR-CH-049/059: text formats use ClickHouse syntax — `[1,2]`,
/// `(7,'x')`, `{'k':1}` — with escaping, and JSON renders the same tree.
#[tokio::test]
async fn text_and_json_formats_spell_composites() {
    let (engine, _dir, descriptor) = fixture().await;
    let result = select(
        &engine,
        &descriptor,
        "SELECT a, tup, m, n FROM t WHERE id = 1",
    )
    .await;

    let tsv = String::from_utf8(encode_format(&result, FormatKind::Tsv)).unwrap();
    assert_eq!(tsv, "[1,2]\t(7,'x')\t{'k':1,'z':2}\t[(1,'p'),(2,'q')]\n");

    let csv = String::from_utf8(encode_format(&result, FormatKind::Csv)).unwrap();
    assert_eq!(
        csv,
        "\"[1,2]\"\t\"(7,'x')\"\t\"{'k':1,'z':2}\"\t\"[(1,'p'),(2,'q')]\"\n".replace('\t', ",")
    );

    let json = String::from_utf8(encode_format(&result, FormatKind::JsonEachRow)).unwrap();
    let row: serde_json::Value = serde_json::from_str(json.trim_end()).unwrap();
    assert_eq!(row["a"], serde_json::json!([1, 2]));
    assert_eq!(row["tup"], serde_json::json!([7, "x"]));
    assert_eq!(row["m"], serde_json::json!({"k": 1, "z": 2}));
    assert_eq!(row["n"], serde_json::json!([[1, "p"], [2, "q"]]));
}

/// T166: escaping inside composite text follows ClickHouse (`\\`, `\'`, `\n`).
#[tokio::test]
async fn composite_text_escapes_strings() {
    let (engine, _dir) = ch::open_engine().await;
    let descriptor = create(
        &engine,
        "CREATE TABLE t (id UInt64, s Array(String)) ENGINE = MergeTree() ORDER BY id",
    )
    .await;
    insert(
        &engine,
        &descriptor,
        "INSERT INTO t VALUES (1, ['a,b', 'it\\'s', 'x\\\\y'])",
    )
    .await;
    let result = select(&engine, &descriptor, "SELECT s FROM t").await;
    let tsv = String::from_utf8(encode_format(&result, FormatKind::Tsv)).unwrap();
    // TSV escapes the backslashes that composite text already uses for the
    // quoted strings, so `\'` becomes `\\'` and `\\` becomes `\\\\`.
    assert_eq!(tsv, concat!(r"['a,b','it\\'s','x\\\\y']", "\n"));

    let csv = String::from_utf8(encode_format(&result, FormatKind::Csv)).unwrap();
    assert_eq!(csv, concat!(r#""['a,b','it\'s','x\\y']""#, "\n"));
}

/// T166/FR-CH-256: the declared depth bound refuses a type one level too deep
/// with `36` naming `Array` and the bound; sixteen levels stay legal.
#[test]
fn nesting_deeper_than_the_declared_bound_is_refused() {
    let deep = format!("{}UInt8{}", "Array(".repeat(17), ")".repeat(17));
    let error = ch::assert_refusal(
        &format!("CREATE TABLE t (c {deep}) ENGINE = MergeTree() ORDER BY c"),
        36,
        "Array",
    );
    assert!(error.message.contains("16"), "{}", error.message);
    assert_eq!(error.name, "BAD_ARGUMENTS");

    let deepest = format!("{}UInt8{}", "Array(".repeat(16), ")".repeat(16));
    let parsed = spacestorage_chsql::parse(&format!(
        "CREATE TABLE t (c {deepest}) ENGINE = MergeTree() ORDER BY c"
    ))
    .unwrap();
    spacestorage_chsql::sema::bind(&parsed, &ch::stub("t"), "default", "default").unwrap();
}

/// T166/FR-CH-051: map equality/ordering is the key-sorted pair list, not the
/// insertion order, so `map('z',2,'k',1)` equals `map('k',1,'z',2)`.
#[tokio::test]
async fn map_equality_uses_key_sorted_pairs() {
    let (engine, _dir) = ch::open_engine().await;
    let descriptor = create(
        &engine,
        "CREATE TABLE t (id UInt64, m Map(String, UInt64)) ENGINE = MergeTree() ORDER BY id",
    )
    .await;
    insert(
        &engine,
        &descriptor,
        "INSERT INTO t VALUES (1, map('z', 2, 'k', 1)), (2, map('a', 3))",
    )
    .await;
    let result = select(
        &engine,
        &descriptor,
        "SELECT id FROM t WHERE m = map('k', 1, 'z', 2) ORDER BY id",
    )
    .await;
    assert_eq!(ch::result_rows(&result), vec![vec![LiteralValue::UInt(1)]]);
}

/// T166/FR-CH-256: the declared composite depth bound is visible in
/// `system.settings` with the same value the DDL check reads.
#[tokio::test]
async fn composite_depth_bound_is_visible_in_system_settings() {
    let (engine, _dir) = ch::open_engine().await;
    let result = select_system_settings(
        &engine,
        "SELECT name, value, readonly FROM system.settings \
         WHERE name = 'spacestorage_max_composite_type_depth'",
    )
    .await;
    assert_eq!(
        ch::result_rows(&result),
        vec![vec![
            LiteralValue::String("spacestorage_max_composite_type_depth".into()),
            LiteralValue::String("16".into()),
            LiteralValue::UInt(1),
        ]]
    );
}

/// T166: a `Nested` column is an array of tuples, so `ARRAY JOIN` expands it
/// element by element exactly like the equivalent `Array(Tuple(...))`.
#[tokio::test]
async fn array_join_matches_the_nested_representation() {
    let (engine, _dir, descriptor) = fixture().await;
    let result = select(
        &engine,
        &descriptor,
        "SELECT id, x FROM t ARRAY JOIN n AS x WHERE id = 1 ORDER BY x",
    )
    .await;
    assert_eq!(
        ch::result_rows(&result),
        vec![
            vec![
                LiteralValue::UInt(1),
                LiteralValue::Tuple(vec![
                    LiteralValue::UInt(1),
                    LiteralValue::String("p".into()),
                ]),
            ],
            vec![
                LiteralValue::UInt(1),
                LiteralValue::Tuple(vec![
                    LiteralValue::UInt(2),
                    LiteralValue::String("q".into()),
                ]),
            ],
        ]
    );
}

/// T166: composite parts are described by the catalog, so a reopened engine
/// reads them back with the same domains and values after a merge.
#[tokio::test]
async fn reopened_engine_reads_composite_parts() {
    let (engine, dir, descriptor) = fixture().await;
    let _ = engine.merge_once("default", "t").await.unwrap();

    let root = dir.path().to_path_buf();
    drop(engine);
    let reopened = spacestorage_columnar::engine::ColumnarEngine::open(
        root,
        spacestorage_columnar::engine::ColumnarEngineConfig::default(),
    )
    .await
    .unwrap();
    let reopened_descriptor = reopened
        .catalog()
        .lookup("default", Some("default"), "t")
        .unwrap();
    assert_eq!(reopened_descriptor.columns, descriptor.columns);

    let result = select(
        &reopened,
        &reopened_descriptor,
        "SELECT id, a, tup, n FROM t ORDER BY id",
    )
    .await;
    let rows = ch::result_rows(&result);
    assert_eq!(rows.len(), 2);
    assert_eq!(
        rows[0][1],
        LiteralValue::Array(vec![LiteralValue::UInt(1), LiteralValue::UInt(2)])
    );
    assert_eq!(
        rows[0][2],
        LiteralValue::Tuple(vec![
            LiteralValue::UInt(7),
            LiteralValue::String("x".into()),
        ])
    );
    assert_eq!(rows[1][1], LiteralValue::Array(vec![]));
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

struct NativeBlock {
    types: Vec<String>,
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
        let mut types = Vec::with_capacity(columns);
        let mut values = Vec::with_capacity(columns);
        for domain in domains {
            let _name = reader.string();
            types.push(reader.string());
            assert_eq!(reader.byte(), 0);
            values.push(
                (0..rows)
                    .map(|_| read_wire_value(&mut reader, domain))
                    .collect::<Vec<_>>(),
            );
        }
        blocks.push(NativeBlock { types, values });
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

fn read_wire_value(reader: &mut Reader<'_>, domain: &ValueDomain) -> LiteralValue {
    match domain {
        ValueDomain::Uint8 => LiteralValue::UInt(u64::from(reader.byte())),
        ValueDomain::Uint64 => LiteralValue::UInt(u64::from_le_bytes(reader.array())),
        ValueDomain::Utf8 => LiteralValue::String(reader.string()),
        ValueDomain::Array { inner, .. } => {
            let count = reader.varint() as usize;
            LiteralValue::Array((0..count).map(|_| read_wire_value(reader, inner)).collect())
        }
        ValueDomain::Tuple { fields, .. } => LiteralValue::Tuple(
            fields
                .iter()
                .map(|field| read_wire_value(reader, field))
                .collect(),
        ),
        ValueDomain::Map { key, value, .. } => {
            let count = reader.varint() as usize;
            LiteralValue::Map(
                (0..count)
                    .map(|_| (read_wire_value(reader, key), read_wire_value(reader, value)))
                    .collect(),
            )
        }
        other => panic!("no composite wire reader for {}", other.report_name()),
    }
}
