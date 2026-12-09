//! `025` T162 gate: `Enum8`/`Enum16` name/value preservation.
//!
//! A declared pair is written by name or by value and read back as the same pair;
//! an unknown name or value is refused `36`, never coerced to a default.

mod support;

use support::ch;

use spacestorage_columnar::format::{encode_to_vec, FormatConfig, FormatKind};
use spacestorage_query::columnar_ir::ColumnarTableInfo;
use spacestorage_query::relational::LiteralValue;
use spacestorage_query::CancelToken;
use spacestorage_types::ValueDomain;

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

fn enum_value(value: i16, name: &str) -> LiteralValue {
    LiteralValue::Enum {
        value,
        name: name.into(),
    }
}

/// T162: names and values survive write/read, and the schema reports the exact
/// declared mapping.
#[tokio::test]
async fn enum_round_trips_names_and_values() {
    let (engine, _dir) = ch::open_engine().await;
    let descriptor = create(
        &engine,
        "CREATE TABLE t (id UInt64, e Enum8('a' = 1, 'b' = 2), f Enum16('x' = -300, 'y' = 300)) ENGINE = MergeTree() ORDER BY id",
    )
    .await;
    insert(
        &engine,
        &descriptor,
        "INSERT INTO t VALUES (1, 'b', 'y'), (2, 2, -300), (3, 'a', 300)",
    )
    .await
    .unwrap();

    let result = select(&engine, &descriptor, "SELECT id, e, f FROM t ORDER BY id").await;
    let columns = ch::result_columns(&result);
    assert_eq!(columns[1].1.clickhouse_type_name(), "Enum8('a' = 1, 'b' = 2)");
    assert_eq!(
        columns[2].1.clickhouse_type_name(),
        "Enum16('x' = -300, 'y' = 300)"
    );
    assert_eq!(
        columns[1].2,
        vec![enum_value(2, "b"), enum_value(2, "b"), enum_value(1, "a")]
    );
    assert_eq!(
        columns[2].2,
        vec![enum_value(300, "y"), enum_value(-300, "x"), enum_value(300, "y")]
    );
}

/// T162: text output is the canonical name, consistent with SQL and JSON.
#[tokio::test]
async fn enum_text_and_json_are_the_canonical_name() {
    let (engine, _dir) = ch::open_engine().await;
    let descriptor = create(
        &engine,
        "CREATE TABLE t (id UInt64, e Enum8('a' = 1, 'b' = 2)) ENGINE = MergeTree() ORDER BY id",
    )
    .await;
    insert(&engine, &descriptor, "INSERT INTO t VALUES (1, 'b')")
        .await
        .unwrap();

    let result = select(&engine, &descriptor, "SELECT e FROM t").await;
    let value = &ch::result_columns(&result)[0].2[0];
    assert_eq!(
        spacestorage_columnar::format::value_text(
            ValueDomain::Enum8 {
                mapping: match &descriptor.columns[1].domain {
                    ValueDomain::Enum8 { mapping } => mapping.clone(),
                    other => panic!("expected Enum8, got {other:?}"),
                }
            },
            value
        )
        .unwrap(),
        "b"
    );

    let json = encode_to_vec(
        &result,
        FormatKind::JsonEachRow,
        &FormatConfig::default(),
        &CancelToken::new(),
    )
    .unwrap();
    let text = String::from_utf8(json).unwrap();
    assert!(text.contains("\"e\":\"b\""), "{text}");
}

/// T162: an unknown Enum name or numeric value is refused `36`.
#[tokio::test]
async fn unknown_enum_name_or_value_is_refused() {
    let (engine, _dir) = ch::open_engine().await;
    let descriptor = create(
        &engine,
        "CREATE TABLE t (id UInt64, e Enum8('a' = 1, 'b' = 2)) ENGINE = MergeTree() ORDER BY id",
    )
    .await;

    for literal in ["'c'", "9"] {
        let sql = format!("INSERT INTO t VALUES (1, {literal})");
        let error = ch::plan_for(&sql, &descriptor, "default", "default").unwrap_err();
        assert_eq!(error.code, 36, "{literal}: {error}");
        assert!(
            error.message.to_ascii_lowercase().contains("enum"),
            "{literal}: {error}"
        );
    }
}

/// T162: bare `Enum` names are numbered from `1`, as ClickHouse does.
#[tokio::test]
async fn bare_enum_names_are_numbered_from_one() {
    let (engine, _dir) = ch::open_engine().await;
    let descriptor = create(
        &engine,
        "CREATE TABLE t (id UInt64, e Enum8('low', 'mid', 'high')) ENGINE = MergeTree() ORDER BY id",
    )
    .await;
    assert_eq!(
        descriptor.columns[1].domain.clickhouse_type_name(),
        "Enum8('low' = 1, 'mid' = 2, 'high' = 3)"
    );
    insert(&engine, &descriptor, "INSERT INTO t VALUES (1, 'high')")
        .await
        .unwrap();
    let rows = ch::result_rows(&select(&engine, &descriptor, "SELECT e FROM t").await);
    assert_eq!(rows[0][0], enum_value(3, "high"));
}
