//! `025` T165 gate: `LowCardinality(T)` metadata, dictionary encoding, the
//! declared bound and the promote-or-refuse rule (`FR-CH-048`).
//!
//! The dictionary is a per-block detail of the plain column codec. A block is
//! refused by name when it would exceed the declared dictionary size, the
//! failure never rewrites an existing part, and an older plain block stays
//! readable under an `LowCardinality` catalog type.

mod support;

use support::ch;

use std::collections::BTreeMap;

use spacestorage_columnar::part::reader::PartReader;
use spacestorage_columnar::part::writer::{write_part, PartWriteRequest};
use spacestorage_columnar::plain::{
    decode_column_data, encode_column, encode_column_data, BlockColumn,
};
use spacestorage_columnar::error::ColumnarError;
use spacestorage_query::columnar_ir::ColumnarTableInfo;
use spacestorage_query::relational::LiteralValue;
use spacestorage_types::{ValueDomain, DEFAULT_LOW_CARDINALITY_MAX_DICTIONARY};

fn low_cardinality(inner: ValueDomain, max_dictionary: u32) -> ValueDomain {
    ValueDomain::LowCardinality {
        inner: Box::new(inner),
        max_dictionary,
    }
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
) {
    ch::run(
        engine,
        ch::plan_for(sql, descriptor, "default", "default").unwrap(),
    )
    .await
    .unwrap();
}

async fn select(
    engine: &std::sync::Arc<spacestorage_columnar::engine::ColumnarEngine>,
    descriptor: &ColumnarTableInfo,
    sql: &str,
) -> spacestorage_query::capability::ColumnarResult {
    ch::run(
        engine,
        ch::plan_for(sql, descriptor, "default", "default").unwrap(),
    )
    .await
    .unwrap()
}

async fn select_system_columns(
    engine: &std::sync::Arc<spacestorage_columnar::engine::ColumnarEngine>,
    sql: &str,
) -> spacestorage_query::capability::ColumnarResult {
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

fn strings(result: &spacestorage_query::capability::ColumnarResult, ordinal: usize) -> Vec<LiteralValue> {
    ch::result_rows(result)
        .iter()
        .map(|row| row[ordinal].clone())
        .collect()
}

fn dictionary_len(plain: &[u8]) -> usize {
    assert!(plain.starts_with(b"LCD1"), "missing LowCardinality magic");
    u32::from_le_bytes(plain[4..8].try_into().unwrap()) as usize
}

/// T165: the wrapper has exact metadata and the declared default bound.
#[test]
fn low_cardinality_metadata_and_declared_bound() {
    let domain = low_cardinality(ValueDomain::Utf8, DEFAULT_LOW_CARDINALITY_MAX_DICTIONARY);
    assert_eq!(domain.clickhouse_type_name(), "LowCardinality(String)");
    assert_eq!(domain.report_name(), "low_cardinality");
    assert_eq!(
        domain.dictionary_bound(),
        Some(DEFAULT_LOW_CARDINALITY_MAX_DICTIONARY)
    );
    assert_eq!(
        spacestorage_columnar::plain::is_low_cardinality(&domain),
        true
    );
    // `LowCardinality(Nullable(T))` keeps `Nullable` outermost.
    assert_eq!(
        ValueDomain::Nullable {
            inner: Box::new(low_cardinality(ValueDomain::Utf8, 8))
        }
        .normalize()
        .clickhouse_type_name(),
        "Nullable(LowCardinality(String))"
    );
}

/// T165: the part stores a real dictionary plus indices; the same values decode
/// back through the catalog domain.
#[tokio::test]
async fn dictionary_is_durable_and_round_trips() {
    use spacestorage_columnar::manifest::ManifestFile;

    let (engine, dir) = ch::open_engine().await;
    let descriptor = create(
        &engine,
        "CREATE TABLE t (id UInt64, c LowCardinality(String)) ENGINE = MergeTree() ORDER BY id",
    )
    .await;
    insert(
        &engine,
        &descriptor,
        "INSERT INTO t VALUES (1, 'a'), (2, 'b'), (3, 'a'), (4, 'c'), (5, 'a')",
    )
    .await;

    assert_eq!(
        descriptor.columns[1].domain,
        low_cardinality(ValueDomain::Utf8, DEFAULT_LOW_CARDINALITY_MAX_DICTIONARY)
    );
    assert_eq!(
        strings(&select(&engine, &descriptor, "SELECT c FROM t ORDER BY id").await, 0),
        vec![
            LiteralValue::String("a".into()),
            LiteralValue::String("b".into()),
            LiteralValue::String("a".into()),
            LiteralValue::String("c".into()),
            LiteralValue::String("a".into()),
        ]
    );

    let table_dir = dir
        .path()
        .join("tables")
        .join(descriptor.table_id.to_string());
    let manifest = ManifestFile::load(&table_dir).unwrap().expect("part");
    let domains: Vec<ValueDomain> = descriptor.columns.iter().map(|c| c.domain.clone()).collect();
    let part = PartReader::open(&table_dir.join(&manifest.parts[0].part_name)).unwrap();
    let batches = part.read_all(&domains, None).unwrap();
    let column = batches[0]
        .columns
        .iter()
        .find(|column| column.ordinal == 1)
        .unwrap();
    assert_eq!(dictionary_len(&column.plain), 3, "a, b, c");
    assert_eq!(
        decode_column_data(
            &column.domain,
            &column.plain,
            column.nulls.as_deref(),
            batches[0].rows as usize
        )
        .unwrap(),
        vec![
            LiteralValue::String("a".into()),
            LiteralValue::String("b".into()),
            LiteralValue::String("a".into()),
            LiteralValue::String("c".into()),
            LiteralValue::String("a".into()),
        ]
    );
}

/// T165: a block over the declared bound is refused by name, and the same
/// refusal on the part-write path leaves an existing good part readable.
#[tokio::test]
async fn over_bound_is_refused_without_corrupting_a_part() {
    let bounded = low_cardinality(ValueDomain::Utf8, 2);
    let values = [
        LiteralValue::String("a".into()),
        LiteralValue::String("b".into()),
        LiteralValue::String("c".into()),
    ];

    let error = encode_column_data(&bounded, &values).unwrap_err();
    assert!(
        matches!(
            error,
            ColumnarError::Refused {
                code: 36,
                name: "low_cardinality_bound",
                ..
            }
        ),
        "{error}"
    );

    let dir = tempfile::tempdir().unwrap();
    let table_id = uuid::Uuid::nil();
    let key = |values: &[u64]| BlockColumn {
        column_id: 0,
        domain: ValueDomain::Uint64,
        plain: encode_column(
            ValueDomain::Uint64,
            &values
                .iter()
                .copied()
                .map(LiteralValue::UInt)
                .collect::<Vec<_>>(),
        )
        .unwrap(),
        nulls: None,
    };
    let low_cardinality_column = |values: &[&str]| {
        let literals: Vec<LiteralValue> = values
            .iter()
            .map(|value| LiteralValue::String((*value).into()))
            .collect();
        // The writer decodes the incoming block first: feed it the plain `T`
        // stream (an old part), which the compatibility path accepts.
        BlockColumn {
            column_id: 1,
            domain: bounded.clone(),
            plain: encode_column(ValueDomain::Utf8, &literals).unwrap(),
            nulls: None,
        }
    };
    let request = |name: &str, keys: &[u64], values: &[&str]| {
        let mut columns = BTreeMap::new();
        columns.insert(0u16, key(keys));
        columns.insert(1u16, low_cardinality_column(values));
        PartWriteRequest {
            table_id,
            part_name: name.into(),
            partition_id: "all".into(),
            level: 0,
            seq: 1,
            schema_version: 1,
            flushed_lsn: 1,
            index_granularity: 8192,
            key_columns: vec![0],
            row_count: keys.len() as u32,
            columns,
            column_codecs: vec![],
            min_ts: None,
            max_ts: None,
        }
    };

    let good_path = dir.path().join("good.part");
    write_part(&good_path, &request("good.part", &[1, 2], &["a", "b"])).unwrap();

    let bad_path = dir.path().join("bad.part");
    let error = write_part(&bad_path, &request("bad.part", &[3, 4, 5], &["a", "b", "c"]))
        .unwrap_err();
    assert!(
        matches!(
            error,
            ColumnarError::Refused {
                code: 36,
                name: "low_cardinality_bound",
                ..
            }
        ),
        "{error}"
    );
    assert!(!bad_path.exists(), "a refused part is never published");

    // The existing part still opens, names its dictionary and decodes.
    let reader = PartReader::open(&good_path).unwrap();
    assert_eq!(reader.row_count(), 2);
    let batches = reader
        .read_all(
            &[ValueDomain::Uint64, bounded.clone()],
            None,
        )
        .unwrap();
    let column = batches[0]
        .columns
        .iter()
        .find(|column| column.ordinal == 1)
        .unwrap();
    assert_eq!(dictionary_len(&column.plain), 2);
    assert_eq!(
        decode_column_data(&bounded, &column.plain, None, 2).unwrap(),
        vec![
            LiteralValue::String("a".into()),
            LiteralValue::String("b".into())
        ]
    );
}

/// T165: a plain block written before the column became `LowCardinality` stays
/// readable; the decoder falls back to the plain `T` stream.
#[test]
fn plain_old_block_stays_readable_under_low_cardinality() {
    let plain = encode_column(
        ValueDomain::Utf8,
        &[
            LiteralValue::String("old".into()),
            LiteralValue::String("part".into()),
        ],
    )
    .unwrap();
    let decoded = decode_column_data(
        &low_cardinality(ValueDomain::Utf8, DEFAULT_LOW_CARDINALITY_MAX_DICTIONARY),
        &plain,
        None,
        2,
    )
    .unwrap();
    assert_eq!(
        decoded,
        vec![
            LiteralValue::String("old".into()),
            LiteralValue::String("part".into())
        ]
    );
}

/// T165: `Nullable(LowCardinality(T))` keeps the null bitmap outermost, and the
/// dictionary is rebuilt on merge and mutation without losing values.
#[tokio::test]
async fn low_cardinality_nullable_and_merge() {
    use spacestorage_columnar::manifest::ManifestFile;

    let (engine, dir) = ch::open_engine().await;
    let descriptor = create(
        &engine,
        "CREATE TABLE t (id UInt64, c LowCardinality(Nullable(String))) \
         ENGINE = MergeTree() ORDER BY id",
    )
    .await;
    assert_eq!(
        descriptor.columns[1].domain.clickhouse_type_name(),
        "Nullable(LowCardinality(String))"
    );
    insert(&engine, &descriptor, "INSERT INTO t VALUES (1, 'a'), (2, NULL)")
        .await;
    insert(&engine, &descriptor, "INSERT INTO t VALUES (3, 'b'), (4, 'a')")
        .await;
    insert(&engine, &descriptor, "INSERT INTO t VALUES (5, 'a')")
        .await;
    insert(&engine, &descriptor, "INSERT INTO t VALUES (6, NULL)")
        .await;

    let merged = engine.merge_once("default", "t").await.unwrap();
    assert!(merged);

    let table_dir = dir
        .path()
        .join("tables")
        .join(descriptor.table_id.to_string());
    let manifest = ManifestFile::load(&table_dir).unwrap().expect("manifest");
    let domains: Vec<ValueDomain> = descriptor.columns.iter().map(|c| c.domain.clone()).collect();
    let part = PartReader::open(&table_dir.join(&manifest.parts[0].part_name)).unwrap();
    let batches = part.read_all(&domains, None).unwrap();
    let column = batches[0]
        .columns
        .iter()
        .find(|column| column.ordinal == 1)
        .unwrap();
    assert!(column.nulls.is_some(), "the outer null bitmap survives");
    // The merged block's dictionary is rebuilt from the distinct non-NULL
    // values plus the NULL placeholder; it is not the concatenation of the two
    // input dictionaries.
    let dictionary = dictionary_len(&column.plain);
    assert!(
        dictionary <= 3,
        "rebuilt dictionary has {dictionary} entries for a, b and the NULL placeholder"
    );
    assert_eq!(
        decode_column_data(
            &column.domain,
            &column.plain,
            column.nulls.as_deref(),
            batches[0].rows as usize
        )
        .unwrap()
        .iter()
        .filter(|value| matches!(value, LiteralValue::Null))
        .count(),
        2
    );

    let rows = ch::result_rows(&select(&engine, &descriptor, "SELECT id, c FROM t ORDER BY id").await);
    assert_eq!(rows.len(), 6);
    assert_eq!(rows[0][1], LiteralValue::String("a".into()));
    assert_eq!(rows[1][1], LiteralValue::Null);
    assert_eq!(rows[2][1], LiteralValue::String("b".into()));
    assert_eq!(rows[3][1], LiteralValue::String("a".into()));
    assert_eq!(rows[4][1], LiteralValue::String("a".into()));
    assert_eq!(rows[5][1], LiteralValue::Null);
}

/// T165: `DESCRIBE` and `system.columns` spell `LowCardinality(T)` exactly.
#[tokio::test]
async fn describe_and_system_columns_spell_low_cardinality_exactly() {
    let (engine, _dir) = ch::open_engine().await;
    let descriptor = create(
        &engine,
        "CREATE TABLE t (id UInt64, c LowCardinality(String)) ENGINE = MergeTree() ORDER BY id",
    )
    .await;

    let described = select(&engine, &descriptor, "DESCRIBE t").await;
    let rows = ch::result_rows(&described);
    assert_eq!(rows[1][0], LiteralValue::String("c".into()));
    assert_eq!(
        rows[1][1],
        LiteralValue::String("LowCardinality(String)".into())
    );

    let columns = select_system_columns(
        &engine,
        "SELECT name, type FROM system.columns WHERE table = 't' ORDER BY position",
    )
    .await;
    let rows = ch::result_rows(&columns);
    assert_eq!(
        rows[1][1],
        LiteralValue::String("LowCardinality(String)".into())
    );
}
