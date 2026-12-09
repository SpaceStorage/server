//! `025` T170 gate: implicit conversion rules and the explicit `CAST` family
//! (`FR-CH-056/057`).
//!
//! Implicit conversion widens within a numeric family, aligns decimals and
//! crosses the date/time family, but never parses text. `CAST`, `::`,
//! `accurateCast` and `accurateCastOrNull` are explicit and may parse text; an
//! out-of-range value is `69 ARGUMENT_OUT_OF_BOUND`, an unparsable one `36
//! BAD_ARGUMENTS`, and a type with no conversion `53 TYPE_MISMATCH`.

mod support;

use support::ch;

use spacestorage_query::capability::ColumnarResult;
use spacestorage_query::columnar_ir::ColumnarTableInfo;
use spacestorage_query::relational::LiteralValue;
use spacestorage_types::ValueDomain;

const DDL: &str = "CREATE TABLE t (id UInt64, s String, i Int64, f Float64) \
                   ENGINE = MergeTree() ORDER BY id";

async fn setup() -> (
    std::sync::Arc<spacestorage_columnar::engine::ColumnarEngine>,
    ColumnarTableInfo,
    tempfile::TempDir,
) {
    let (engine, dir) = ch::open_engine().await;
    ch::run(
        &engine,
        ch::plan_for(DDL, &ch::stub("t"), "default", "default").unwrap(),
    )
    .await
    .unwrap();
    let table = engine
        .catalog()
        .lookup("default", Some("default"), "t")
        .unwrap();
    ch::run(
        &engine,
        ch::plan_for(
            "INSERT INTO t VALUES (1, '42', -7, 1.5)",
            &table,
            "default",
            "default",
        )
        .unwrap(),
    )
    .await
    .unwrap();
    (engine, table, dir)
}

async fn select(
    engine: &std::sync::Arc<spacestorage_columnar::engine::ColumnarEngine>,
    table: &ColumnarTableInfo,
    sql: &str,
) -> ColumnarResult {
    ch::run(engine, ch::plan_for(sql, table, "default", "default").unwrap())
        .await
        .unwrap()
}

fn bind_error(
    table: &ColumnarTableInfo,
    sql: &str,
) -> spacestorage_chsql::ClickHouseError {
    match ch::plan_for(sql, table, "default", "default") {
        Ok(_) => panic!("{sql} bound but must refuse"),
        Err(error) => error,
    }
}

/// T170/FR-CH-057: every explicit cast spelling produces the declared domain,
/// including a column cast and `toTypeName`.
#[tokio::test]
async fn cast_spellings_and_to_type_name() {
    let (engine, table, _dir) = setup().await;
    let result = select(
        &engine,
        &table,
        "SELECT CAST('42' AS Int64) AS a, '300'::UInt16 AS b, \
         CAST(s AS Int64) AS c, CAST(i AS String) AS d, \
         toTypeName(CAST(i AS UInt8)) AS e, toTypeName(f) AS f \
         FROM t",
    )
    .await;
    let columns = ch::result_columns(&result);
    assert_eq!(columns[0].1, ValueDomain::Int64);
    assert_eq!(columns[0].2, vec![LiteralValue::Int(42)]);
    assert_eq!(columns[1].1, ValueDomain::Uint16);
    assert_eq!(columns[1].2, vec![LiteralValue::UInt(300)]);
    assert_eq!(columns[2].1, ValueDomain::Int64);
    assert_eq!(columns[2].2, vec![LiteralValue::Int(42)]);
    assert_eq!(columns[3].1, ValueDomain::Utf8);
    assert_eq!(
        columns[3].2,
        vec![LiteralValue::String("-7".into())]
    );
    assert_eq!(
        columns[4].2,
        vec![LiteralValue::String("UInt8".into())]
    );
    assert_eq!(
        columns[5].2,
        vec![LiteralValue::String("Float64".into())]
    );
}

/// T170/FR-CH-057: overflow, parse failure and an unsupported conversion keep
/// their distinct ClickHouse codes; `accurateCastOrNull` is the NULL variant.
#[tokio::test]
async fn cast_errors_keep_their_wire_codes() {
    let (_engine, table, _dir) = setup().await;

    let overflow = bind_error(&table, "SELECT CAST('300' AS UInt8) FROM t");
    assert_eq!(overflow.code, 69, "{overflow}");
    assert_eq!(overflow.name, "ARGUMENT_OUT_OF_BOUND");

    let parse = bind_error(&table, "SELECT CAST('abc' AS Int64) FROM t");
    assert_eq!(parse.code, 36, "{parse}");
    assert_eq!(parse.name, "BAD_ARGUMENTS");

    let mismatch = bind_error(&table, "SELECT CAST('x' AS Map(String, UInt8)) FROM t");
    assert_eq!(mismatch.code, 53, "{mismatch}");
    assert_eq!(mismatch.name, "TYPE_MISMATCH");

    let accurate = bind_error(&table, "SELECT accurateCast('abc', 'Int64') FROM t");
    assert_eq!(accurate.code, 36, "{accurate}");

    let result = select(
        &_engine,
        &table,
        "SELECT accurateCastOrNull('abc', 'Int64') AS a, \
         accurateCast('42', 'Int64') AS b FROM t",
    )
    .await;
    let columns = ch::result_columns(&result);
    assert_eq!(
        columns[0].1,
        ValueDomain::Nullable {
            inner: Box::new(ValueDomain::Int64)
        }
    );
    assert_eq!(columns[0].2, vec![LiteralValue::Null]);
    assert_eq!(columns[1].2, vec![LiteralValue::Int(42)]);
}

/// T170/FR-CH-056: implicit rules widen numbers and cross the date/time family,
/// align a `UNION`, and resolve `IN`; a string is never implicitly parsed.
#[tokio::test]
async fn implicit_rules_for_comparison_in_and_union() {
    let (engine, table, _dir) = setup().await;

    // Integer + float widens to Float64; the comparison is numeric.
    let result = select(
        &engine,
        &table,
        "SELECT 1 = 1.0 AS a, 3 IN (1, 2, 3.0) AS b, i + 0.5 AS c FROM t",
    )
    .await;
    let columns = ch::result_columns(&result);
    assert_eq!(columns[0].1, ValueDomain::Bool);
    assert_eq!(columns[0].2, vec![LiteralValue::Bool(true)]);
    assert_eq!(columns[1].2, vec![LiteralValue::Bool(true)]);
    assert_eq!(columns[2].1, ValueDomain::Float64);
    assert_eq!(columns[2].2, vec![LiteralValue::Float(-6.5)]);

    // A string never becomes a number without an explicit cast.
    let mismatch = bind_error(&table, "SELECT '1' = 1 FROM t");
    assert_eq!(mismatch.code, 53, "{mismatch}");
    assert_eq!(mismatch.name, "TYPE_MISMATCH");

    // `UNION` unifies each arm to one common domain and casts the values. The
    // multi-table binder owns set operations; the single-descriptor entry does
    // not, so this leg uses `plan_for_tables`.
    let union = ch::run(
        &engine,
        ch::plan_for_tables(
            "SELECT 1 AS x FROM t UNION ALL SELECT 2.5 AS x FROM t",
            std::slice::from_ref(&table),
            "default",
            "default",
        )
        .unwrap(),
    )
    .await
    .unwrap();
    let columns = ch::result_columns(&union);
    assert_eq!(columns[0].1, ValueDomain::Float64);
    assert_eq!(
        columns[0].2,
        vec![LiteralValue::Float(1.0), LiteralValue::Float(2.5)]
    );
}
