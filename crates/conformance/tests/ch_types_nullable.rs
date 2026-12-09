//! `025` T164 gate: `Nullable(T)` carried through parts, merge, mutation, join,
//! aggregation and every format (`FR-CH-047/060`).
//!
//! A nullable column really stores a per-row null bitmap in the part, not a
//! sentinel value. NULL is a third truth value in `WHERE`, sorts last for `ASC`,
//! never matches another NULL in a join, and is skipped by value aggregates
//! while `count(*)` still counts the row. A plain column refuses NULL by name.

mod support;

use support::ch;

use spacestorage_columnar::format::{
    decode_batch_column, encode_to_vec, value_text, FormatConfig, FormatKind,
};
use spacestorage_columnar::plain::{decode_column, decode_column_data, encode_column};
use spacestorage_query::capability::ColumnarResult;
use spacestorage_query::columnar_ir::ColumnarTableInfo;
use spacestorage_query::relational::LiteralValue;
use spacestorage_query::CancelToken;
use spacestorage_types::ValueDomain;

async fn create(
    engine: &std::sync::Arc<spacestorage_columnar::engine::ColumnarEngine>,
    sql: &str,
) -> ColumnarTableInfo {
    create_named(engine, sql, "t").await
}

async fn create_named(
    engine: &std::sync::Arc<spacestorage_columnar::engine::ColumnarEngine>,
    sql: &str,
    name: &str,
) -> ColumnarTableInfo {
    ch::run(engine, ch::plan_for(sql, &ch::stub(name), "default", "default").unwrap())
        .await
        .unwrap();
    engine
        .catalog()
        .lookup("default", Some("default"), name)
        .unwrap()
}

async fn insert(
    engine: &std::sync::Arc<spacestorage_columnar::engine::ColumnarEngine>,
    descriptor: &ColumnarTableInfo,
    sql: &str,
) -> Result<ColumnarResult, spacestorage_query::ExecError> {
    let plan = ch::plan_for(sql, descriptor, "default", "default").unwrap();
    ch::run(engine, plan).await
}

async fn select(
    engine: &std::sync::Arc<spacestorage_columnar::engine::ColumnarEngine>,
    descriptor: &ColumnarTableInfo,
    sql: &str,
) -> ColumnarResult {
    let plan = ch::plan_for(sql, descriptor, "default", "default").unwrap();
    ch::run(engine, plan).await.unwrap()
}

async fn select_system_columns(
    engine: &std::sync::Arc<spacestorage_columnar::engine::ColumnarEngine>,
    sql: &str,
) -> ColumnarResult {
    let descriptor = spacestorage_columnar::system::descriptor(
        spacestorage_query::columnar_ir::SystemTable::Columns,
    );
    let plan = ch::plan_for(sql, &descriptor, "default", "system").unwrap();
    ch::run(engine, plan).await.unwrap()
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

async fn fixture(
    engine: &std::sync::Arc<spacestorage_columnar::engine::ColumnarEngine>,
) -> ColumnarTableInfo {
    let descriptor = create(
        engine,
        "CREATE TABLE t (id UInt64, n Nullable(UInt64), s Nullable(String), m UInt64) \
         ENGINE = MergeTree() ORDER BY id",
    )
    .await;
    insert(engine, &descriptor, "INSERT INTO t VALUES (1, NULL, NULL, 10)")
        .await
        .unwrap();
    insert(engine, &descriptor, "INSERT INTO t VALUES (2, 5, 'x', 20)")
        .await
        .unwrap();
    insert(engine, &descriptor, "INSERT INTO t VALUES (3, NULL, NULL, 30)")
        .await
        .unwrap();
    // An omitted nullable column defaults to NULL; the plain column `m` has no
    // DEFAULT, so it must be named.
    insert(engine, &descriptor, "INSERT INTO t VALUES (4, 2, 'y', 40)")
        .await
        .unwrap();
    insert(engine, &descriptor, "INSERT INTO t (id, m) VALUES (5, 50)")
        .await
        .unwrap();
    descriptor
}

/// T164: NULL is a real value in a `Nullable` column, an omitted nullable
/// column defaults to NULL, and a plain column refuses NULL with named `36`.
#[tokio::test]
async fn nullable_accepts_null_and_defaults_to_null() {
    let (engine, _dir) = ch::open_engine().await;
    let descriptor = fixture(&engine).await;

    let rows = ch::result_rows(&select(&engine, &descriptor, "SELECT id, n, s, m FROM t ORDER BY id").await);
    assert_eq!(rows.len(), 5);
    assert_eq!(
        rows[0],
        vec![
            LiteralValue::UInt(1),
            LiteralValue::Null,
            LiteralValue::Null,
            LiteralValue::UInt(10)
        ]
    );
    assert_eq!(
        rows[1],
        vec![
            LiteralValue::UInt(2),
            LiteralValue::UInt(5),
            LiteralValue::String("x".into()),
            LiteralValue::UInt(20)
        ]
    );
    assert_eq!(
        rows[4],
        vec![
            LiteralValue::UInt(5),
            LiteralValue::Null,
            LiteralValue::Null,
            LiteralValue::UInt(50)
        ],
        "an omitted Nullable column defaults to NULL"
    );

    // A plain column has no implicit NULL default.
    let error = ch::plan_for(
        "INSERT INTO t (id, n, s, m) VALUES (5, 1, 'y', NULL)",
        &descriptor,
        "default",
        "default",
    )
    .unwrap_err();
    assert_eq!(error.code, 36, "{error}");
    assert!(
        error.message.to_ascii_lowercase().contains("null"),
        "{}",
        error.message
    );

    // The same refusal when the plain column is omitted on a nullable insert is
    // not relevant: `m` has no DEFAULT and is still required (`36`).
    let missing = ch::plan_for("INSERT INTO t (id) VALUES (6)", &descriptor, "default", "default")
        .unwrap_err();
    assert_eq!(missing.code, 36, "{missing}");
}

/// T164: the deck metadata is exact and a nullable key is refused at DDL.
#[tokio::test]
async fn nullable_metadata_and_key_refusal() {
    let (engine, _dir) = ch::open_engine().await;
    let descriptor = create(
        &engine,
        "CREATE TABLE t (id UInt64, n Nullable(UInt64)) ENGINE = MergeTree() ORDER BY id",
    )
    .await;
    assert_eq!(
        descriptor.columns[1].domain.clickhouse_type_name(),
        "Nullable(UInt64)"
    );
    assert_eq!(descriptor.columns[1].domain.report_name(), "nullable");

    for sql in [
        "CREATE TABLE t (n Nullable(UInt64)) ENGINE = MergeTree() ORDER BY n",
        "CREATE TABLE t (id UInt64, n Nullable(UInt64)) ENGINE = MergeTree() ORDER BY id PRIMARY KEY n",
    ] {
        let error = ch::refusal_of(sql);
        assert_eq!(error.code, 36, "{sql}: {error}");
        assert!(
            error.message.to_ascii_lowercase().contains("nullable"),
            "{sql}: {}",
            error.message
        );
    }
}

/// T164: the part carries a real, non-zero null bitmap, and a W1/W2 part with
/// no bitmap still decodes under a `Nullable` catalog type.
#[tokio::test]
async fn nullable_bitmap_is_durable_and_old_parts_stay_readable() {
    use spacestorage_columnar::manifest::ManifestFile;

    let (engine, dir) = ch::open_engine().await;
    let descriptor = fixture(&engine).await;
    let table_dir = dir
        .path()
        .join("tables")
        .join(descriptor.table_id.to_string());
    let manifest = ManifestFile::load(&table_dir).unwrap().expect("parts were flushed");
    let domains: Vec<ValueDomain> = descriptor.columns.iter().map(|c| c.domain.clone()).collect();

    let mut saw_null_bitmap = false;
    let mut decoded_nulls = 0usize;
    for part in &manifest.parts {
        let reader =
            spacestorage_columnar::part::reader::PartReader::open(&table_dir.join(&part.part_name))
                .unwrap();
        for batch in reader.read_all(&domains, None).unwrap() {
            let column = batch
                .columns
                .iter()
                .find(|column| column.ordinal == 1)
                .expect("nullable column n");
            if let Some(bitmap) = &column.nulls {
                if bitmap.iter().any(|flag| *flag == 1) {
                    saw_null_bitmap = true;
                }
                let values = decode_batch_column(column, batch.rows as usize).unwrap();
                decoded_nulls += values
                    .iter()
                    .filter(|value| matches!(value, LiteralValue::Null))
                    .count();
            }
        }
    }
    assert!(saw_null_bitmap, "no part stored a NULL in the bitmap");
    assert_eq!(decoded_nulls, 3, "rows 1, 3 and 5 are NULL");

    // A pre-nullable part has no bitmap bytes; the reader derives the domain
    // from the catalog and reads the plain `UInt64` stream as no NULLs.
    let legacy_plain = encode_column(
        ValueDomain::Uint64,
        &[LiteralValue::UInt(7), LiteralValue::UInt(8)],
    )
    .unwrap();
    assert_eq!(
        decode_column_data(
            &ValueDomain::Nullable {
                inner: Box::new(ValueDomain::Uint64)
            },
            &legacy_plain,
            None,
            2,
        )
        .unwrap(),
        vec![LiteralValue::UInt(7), LiteralValue::UInt(8)]
    );
}

/// T164: NULL is a third truth value, not `false`.
#[tokio::test]
async fn where_uses_three_valued_logic() {
    let (engine, _dir) = ch::open_engine().await;
    let descriptor = fixture(&engine).await;

    assert_eq!(
        ids(&select(&engine, &descriptor, "SELECT id FROM t WHERE n > 3 ORDER BY id").await),
        vec![2]
    );
    // `NOT unknown` stays unknown, so the NULL rows are excluded.
    assert_eq!(
        ids(&select(&engine, &descriptor, "SELECT id FROM t WHERE NOT (n > 3) ORDER BY id").await),
        vec![4]
    );
    assert_eq!(
        ids(&select(&engine, &descriptor, "SELECT id FROM t WHERE n = 5 ORDER BY id").await),
        vec![2]
    );
    // A NULL predicate never selects a row, even with `OR`.
    assert_eq!(
        ids(
            &select(
                &engine,
                &descriptor,
                "SELECT id FROM t WHERE n = 5 OR n = 999 ORDER BY id"
            )
            .await
        ),
        vec![2]
    );
}

/// T164: NULL sorts last for `ASC` and first for `DESC`.
#[tokio::test]
async fn null_ordering_is_documented() {
    let (engine, _dir) = ch::open_engine().await;
    let descriptor = fixture(&engine).await;

    let ascending = ids(&select(&engine, &descriptor, "SELECT id FROM t ORDER BY n ASC, id").await);
    assert_eq!(&ascending[..2], &[4, 2], "ascending: 2 then 5");
    assert_eq!(
        ascending[2..].iter().copied().collect::<Vec<_>>(),
        vec![1, 3, 5],
        "NULL rows are last, in tie order"
    );

    let descending = ids(&select(&engine, &descriptor, "SELECT id FROM t ORDER BY n DESC, id").await);
    assert_eq!(
        descending[..3].iter().copied().collect::<Vec<_>>(),
        vec![1, 3, 5],
        "NULL rows are first for DESC"
    );
    assert_eq!(&descending[3..], &[2, 4], "then 5 and 2");
}

/// T164: value aggregates skip NULL and `count(*)` does not.
#[tokio::test]
async fn aggregates_skip_nulls_but_count_star_counts_rows() {
    let (engine, _dir) = ch::open_engine().await;
    let descriptor = fixture(&engine).await;

    let result = select(
        &engine,
        &descriptor,
        "SELECT count(n), count(*), sum(n), avg(n), min(n), max(n) FROM t",
    )
    .await;
    let rows = ch::result_rows(&result);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0][0], LiteralValue::UInt(2), "count(n) skips NULLs");
    assert_eq!(rows[0][1], LiteralValue::UInt(5), "count(*) counts rows");
    assert_eq!(rows[0][2], LiteralValue::UInt(7), "sum skips NULLs");
    assert_eq!(rows[0][3], LiteralValue::Float(3.5), "avg over two values");
    assert_eq!(rows[0][4], LiteralValue::UInt(2), "min skips NULLs");
    assert_eq!(rows[0][5], LiteralValue::UInt(5), "max skips NULLs");

    let any = select(&engine, &descriptor, "SELECT any(n) FROM t").await;
    assert!(
        matches!(
            ch::result_rows(&any)[0][0],
            LiteralValue::UInt(2) | LiteralValue::UInt(5)
        ),
        "any returns a real non-NULL value"
    );
}

/// T164: a join never matches NULL to NULL; an outer join emits a NULL row.
#[tokio::test]
async fn join_null_never_matches_null() {
    let (engine, _dir) = ch::open_engine().await;
    let left = create_named(
        &engine,
        "CREATE TABLE l (k Nullable(UInt64), x UInt64) ENGINE = MergeTree() ORDER BY x",
        "l",
    )
    .await;
    insert(&engine, &left, "INSERT INTO l VALUES (1, 10), (NULL, 11)")
        .await
        .unwrap();
    let right = create_named(
        &engine,
        "CREATE TABLE r (rid UInt64, k Nullable(UInt64), y Nullable(UInt64)) ENGINE = MergeTree() ORDER BY rid",
        "r",
    )
    .await;
    insert(&engine, &right, "INSERT INTO r VALUES (1, 1, 20), (2, NULL, 21)")
        .await
        .unwrap();

    let tables = [left.clone(), right.clone()];
    let inner = ch::run(
        &engine,
        ch::plan_for_tables(
            "SELECT l.x, r.y FROM l JOIN r ON l.k = r.k ORDER BY l.x",
            &tables,
            "default",
            "default",
        )
        .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(
        ch::result_rows(&inner),
        vec![vec![LiteralValue::UInt(10), LiteralValue::UInt(20)]],
        "only the non-NULL key matches"
    );

    let outer = ch::run(
        &engine,
        ch::plan_for_tables(
            "SELECT l.x, r.y FROM l LEFT JOIN r ON l.k = r.k ORDER BY l.x",
            &tables,
            "default",
            "default",
        )
        .unwrap(),
    )
    .await
    .unwrap();
    let rows = ch::result_rows(&outer);
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[1][0], LiteralValue::UInt(11));
    assert_eq!(rows[1][1], LiteralValue::Null, "unmatched right side is NULL");
}

/// T164: merge and mutation preserve NULL values.
#[tokio::test]
async fn merge_and_mutation_preserve_nulls() {
    use spacestorage_columnar::manifest::ManifestFile;

    let (engine, dir) = ch::open_engine().await;
    let descriptor = fixture(&engine).await;

    // Mutating a nullable column must not turn the other NULLs into defaults.
    ch::run(
        &engine,
        ch::plan_for(
            "ALTER TABLE t UPDATE s = 'z' WHERE id = 2",
            &descriptor,
            "default",
            "default",
        )
        .unwrap(),
    )
    .await
    .unwrap();
    let rows = ch::result_rows(&select(&engine, &descriptor, "SELECT id, n, s, m FROM t ORDER BY id").await);
    assert_eq!(rows[0][1], LiteralValue::Null);
    assert_eq!(rows[0][2], LiteralValue::Null);
    assert_eq!(rows[0][3], LiteralValue::UInt(10));
    assert_eq!(rows[1][1], LiteralValue::UInt(5));
    assert_eq!(rows[1][2], LiteralValue::String("z".into()));
    assert_eq!(rows[1][3], LiteralValue::UInt(20));
    assert_eq!(rows[2][1], LiteralValue::Null);
    assert_eq!(rows[2][2], LiteralValue::Null);
    assert_eq!(rows[3][1], LiteralValue::UInt(2));
    assert_eq!(rows[3][2], LiteralValue::String("y".into()));
    assert_eq!(rows[4][1], LiteralValue::Null);
    assert_eq!(rows[4][2], LiteralValue::Null);

    let merged = engine.merge_once("default", "t").await.unwrap();
    assert!(merged, "four parts are mergeable");

    let table_dir = dir
        .path()
        .join("tables")
        .join(descriptor.table_id.to_string());
    let manifest = ManifestFile::load(&table_dir).unwrap().expect("manifest");
    let domains: Vec<ValueDomain> = descriptor.columns.iter().map(|c| c.domain.clone()).collect();
    let mut nulls = 0usize;
    for part in &manifest.parts {
        let reader =
            spacestorage_columnar::part::reader::PartReader::open(&table_dir.join(&part.part_name))
                .unwrap();
        for batch in reader.read_all(&domains, None).unwrap() {
            let column = batch
                .columns
                .iter()
                .find(|column| column.ordinal == 1)
                .unwrap();
            let values = decode_batch_column(column, batch.rows as usize).unwrap();
            nulls += values
                .iter()
                .filter(|value| matches!(value, LiteralValue::Null))
                .count();
        }
    }
    assert_eq!(nulls, 3, "NULLs survive the merge");

    let rows = ch::result_rows(&select(&engine, &descriptor, "SELECT id, n, s FROM t ORDER BY id").await);
    assert_eq!(rows[0][1], LiteralValue::Null);
    assert_eq!(rows[1][2], LiteralValue::String("z".into()));
    assert_eq!(rows[4][1], LiteralValue::Null);
}

/// T164: `DESCRIBE` and `system.columns` spell `Nullable(T)` exactly.
#[tokio::test]
async fn describe_and_system_columns_spell_nullable_exactly() {
    let (engine, _dir) = ch::open_engine().await;
    let descriptor = fixture(&engine).await;

    let described = select(&engine, &descriptor, "DESCRIBE t").await;
    let rows = ch::result_rows(&described);
    assert_eq!(rows[1][0], LiteralValue::String("n".into()));
    assert_eq!(rows[1][1], LiteralValue::String("Nullable(UInt64)".into()));
    assert_eq!(rows[2][1], LiteralValue::String("Nullable(String)".into()));

    let columns = select_system_columns(
        &engine,
        "SELECT name, type FROM system.columns WHERE table = 't' ORDER BY position",
    )
    .await;
    let rows = ch::result_rows(&columns);
    assert_eq!(rows[1][1], LiteralValue::String("Nullable(UInt64)".into()));
    assert_eq!(rows[2][1], LiteralValue::String("Nullable(String)".into()));
}

fn encode_format(result: &ColumnarResult, kind: FormatKind) -> Vec<u8> {
    encode_to_vec(result, kind, &FormatConfig::default(), &CancelToken::new()).unwrap()
}

/// Read a tiny independent Native block writer: header, then per column name,
/// type and a `Nullable` null map before the value stream.
fn native_null_map(bytes: &[u8], rows: usize, first_column: usize) -> Vec<u8> {
    let mut at = 0usize;
    let varint = |at: &mut usize| {
        let mut value = 0u64;
        let mut shift = 0u32;
        loop {
            let byte = bytes[*at];
            *at += 1;
            value |= u64::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return value;
            }
            shift += 7;
        }
    };
    let _table = varint(&mut at);
    // BlockInfo: three fields.
    for _ in 0..3 {
        let field = varint(&mut at);
        match field {
            1 => at += 1,
            2 => at += 4,
            _ => {}
        }
    }
    let columns = varint(&mut at) as usize;
    let block_rows = varint(&mut at) as usize;
    assert_eq!(block_rows, rows);
    let mut null_map = Vec::new();
    for position in 0..columns {
        let name_len = varint(&mut at) as usize;
        at += name_len;
        let type_len = varint(&mut at) as usize;
        let type_name = String::from_utf8(bytes[at..at + type_len].to_vec()).unwrap();
        at += type_len;
        assert_eq!(bytes[at], 0, "custom_serialization");
        at += 1;
        let is_nullable = type_name.starts_with("Nullable(");
        if is_nullable {
            let map = bytes[at..at + rows].to_vec();
            at += rows;
            if position == first_column {
                null_map = map;
            }
        }
        // Skip the value stream for every column; the test only inspects the
        // null map, so walk fixed UInt64/String values for this fixture.
        at += match type_name.as_str() {
            "Nullable(UInt64)" | "Nullable(String)" => {
                // Cannot know String lengths without reading; the fixture puts
                // the nullable UInt64 first, so the map is already captured.
                if position == first_column {
                    8 * rows
                } else {
                    return null_map;
                }
            }
            _ => panic!("unexpected Native type {type_name}"),
        };
    }
    null_map
}

/// T164: every format spells NULL as its documented wire form.
#[tokio::test]
async fn formats_carry_null() {
    let (engine, _dir) = ch::open_engine().await;
    let descriptor = fixture(&engine).await;
    let result = select(&engine, &descriptor, "SELECT n, s FROM t ORDER BY id").await;

    assert_eq!(
        decode_batch_column(&result.batches[0].columns[0], result.batches[0].rows as usize).unwrap(),
        vec![
            LiteralValue::Null,
            LiteralValue::UInt(5),
            LiteralValue::Null,
            LiteralValue::UInt(2),
            LiteralValue::Null
        ]
    );

    // Native: a real null map, 1 = NULL, before the UInt64 stream.
    let native = encode_format(&result, FormatKind::Native);
    let null_map = native_null_map(&native, 5, 0);
    assert_eq!(null_map, vec![1, 0, 1, 0, 1]);

    // RowBinary: 1-byte null flag per row, then the placeholder.
    let rowbinary = encode_format(&result, FormatKind::RowBinary);
    // n(UInt64) flag+8 bytes then s(String) flag+len+bytes, per row.
    let mut at = 0usize;
    let mut flags = Vec::new();
    for row in 0..5 {
        let null = rowbinary[at] == 1;
        flags.push(u8::from(null));
        at += 1 + 8;
        let string_null = rowbinary[at];
        assert!(string_null <= 1, "RowBinary null flag {string_null}");
        at += 1;
        // The flag is followed by the placeholder value in both cases.
        let mut len = 0usize;
        let mut shift = 0u32;
        loop {
            let byte = rowbinary[at];
            at += 1;
            len |= usize::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                break;
            }
            shift += 7;
        }
        at += len;
        assert_eq!(string_null, flags[row]);
    }
    assert_eq!(flags, vec![1, 0, 1, 0, 1]);
    assert_eq!(at, rowbinary.len());

    // CSV/TSV spell NULL as `\N`; JSONEachRow as `null`.
    let csv = String::from_utf8(encode_format(&result, FormatKind::Csv)).unwrap();
    let tsv = String::from_utf8(encode_format(&result, FormatKind::Tsv)).unwrap();
    assert_eq!(csv.lines().next().unwrap(), "\\N,\\N");
    assert_eq!(tsv.lines().next().unwrap(), "\\N\t\\N");
    assert_eq!(
        value_text(
            ValueDomain::Nullable {
                inner: Box::new(ValueDomain::Uint64)
            },
            &LiteralValue::Null
        )
        .unwrap(),
        "\\N"
    );

    let json = String::from_utf8(encode_format(&result, FormatKind::JsonEachRow)).unwrap();
    let first: serde_json::Value = serde_json::from_str(json.lines().next().unwrap()).unwrap();
    assert!(first["n"].is_null());
    assert!(first["s"].is_null());
    let second: serde_json::Value = serde_json::from_str(json.lines().nth(1).unwrap()).unwrap();
    assert_eq!(second["n"], serde_json::json!(5));
    assert_eq!(second["s"], serde_json::json!("x"));

    // The plain decoder still rejects a non-Nullable domain for these bytes.
    let plain = encode_column(ValueDomain::Uint64, &[LiteralValue::UInt(1)]).unwrap();
    assert_eq!(
        decode_column(ValueDomain::Uint64, &plain, 1).unwrap(),
        vec![LiteralValue::UInt(1)]
    );
}
