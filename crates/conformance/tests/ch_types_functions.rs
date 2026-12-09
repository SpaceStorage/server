//! `025` W3 T172 gate: the one function registry (`FR-CH-167–183/219`).
//!
//! Every case drives the real front end and executor. The assertions pin the
//! declared result type (never a `String` fallback), the computed value, the
//! named refusal for an unknown name, and `system.functions` parity with the
//! registry.

mod support;

use support::ch;

use spacestorage_columnar::engine::ColumnarEngine;
use spacestorage_columnar::system;
use spacestorage_query::capability::ColumnarResult;
use spacestorage_query::columnar_ir::{ColumnarTableInfo, SystemTable};
use spacestorage_query::relational::LiteralValue;
use spacestorage_types::ValueDomain;

const DDL: &str = "CREATE TABLE t (\
    id UInt64, s String, d Date, f Float64\
) ENGINE = MergeTree() ORDER BY id";

async fn create(engine: &ColumnarEngine) -> ColumnarTableInfo {
    ch::run(
        engine,
        ch::plan_for(DDL, &ch::stub("t"), "default", "default").unwrap(),
    )
    .await
    .unwrap();
    engine
        .catalog()
        .lookup("default", Some("default"), "t")
        .unwrap()
}

async fn run_one(engine: &ColumnarEngine, table: &ColumnarTableInfo, sql: &str) -> ColumnarResult {
    ch::run(
        engine,
        ch::plan_for(sql, table, "default", "default")
            .unwrap_or_else(|error| panic!("{sql}: {error}")),
    )
    .await
    .unwrap_or_else(|error| panic!("{sql}: {error:?}"))
}

async fn scalar(engine: &ColumnarEngine, table: &ColumnarTableInfo, expr: &str) -> (ValueDomain, LiteralValue) {
    let result = run_one(engine, table, &format!("SELECT {expr} FROM t WHERE id = 1")).await;
    let columns = ch::result_columns(&result);
    assert_eq!(columns.len(), 1, "{expr}: one column");
    let (_, domain, values) = &columns[0];
    assert_eq!(values.len(), 1, "{expr}: one row");
    (domain.clone(), values[0].clone())
}

async fn assert_scalar(
    engine: &ColumnarEngine,
    table: &ColumnarTableInfo,
    expr: &str,
    domain: ValueDomain,
    value: LiteralValue,
) {
    let (actual_domain, actual_value) = scalar(engine, table, expr).await;
    assert_eq!(actual_domain, domain, "{expr}: declared type");
    assert_eq!(actual_value, value, "{expr}: value");
}

fn expect_refusal(sql: &str, table: &ColumnarTableInfo, code: u32, needle: &str) {
    let error = ch::plan_for(sql, table, "default", "default").expect_err(sql);
    assert_eq!(error.code, code, "{sql}: {error}");
    assert_eq!(
        Some(error.name),
        spacestorage_chsql::refusal::name_for(code),
        "{sql}: name"
    );
    assert!(
        error.message.to_ascii_lowercase().contains(&needle.to_ascii_lowercase()),
        "{sql}: {:?} does not name {needle:?}",
        error.message
    );
}

#[tokio::test]
async fn scalar_families_return_their_declared_type() {
    let (engine, _dir) = ch::open_engine().await;
    let table = create(&engine).await;
    ch::run(
        &engine,
        ch::plan_for(
            "INSERT INTO t VALUES (1, 'abc', toDate('2024-03-15'), -2.5)",
            &table,
            "default",
            "default",
        )
        .unwrap(),
    )
    .await
    .unwrap();

    // Array
    assert_scalar(&engine, &table, "length(s)", ValueDomain::Uint64, LiteralValue::UInt(3)).await;
    assert_scalar(&engine, &table, "empty(s)", ValueDomain::Uint8, LiteralValue::UInt(0)).await;
    assert_scalar(&engine, &table, "notEmpty(s)", ValueDomain::Uint8, LiteralValue::UInt(1)).await;
    assert_scalar(
        &engine,
        &table,
        "arrayConcat([1, 2], [3])",
        ValueDomain::Array {
            depth: 1,
            inner: Box::new(ValueDomain::Int64),
        },
        LiteralValue::Array(vec![
            LiteralValue::Int(1),
            LiteralValue::Int(2),
            LiteralValue::Int(3),
        ]),
    )
    .await;

    // String
    assert_scalar(&engine, &table, "upper(s)", ValueDomain::Utf8, LiteralValue::String("ABC".into())).await;
    assert_scalar(&engine, &table, "ucase(s)", ValueDomain::Utf8, LiteralValue::String("ABC".into())).await;
    assert_scalar(
        &engine,
        &table,
        "substring(s, 2, 1)",
        ValueDomain::Utf8,
        LiteralValue::String("b".into()),
    )
    .await;
    assert_scalar(
        &engine,
        &table,
        "concat(s, '!')",
        ValueDomain::Utf8,
        LiteralValue::String("abc!".into()),
    )
    .await;
    assert_scalar(&engine, &table, "startsWith(s, 'ab')", ValueDomain::Uint8, LiteralValue::UInt(1)).await;
    assert_scalar(&engine, &table, "position(s, 'b')", ValueDomain::Uint64, LiteralValue::UInt(2)).await;

    // Date/time
    assert_scalar(
        &engine,
        &table,
        "toYear(d)",
        ValueDomain::Uint16,
        LiteralValue::UInt(2024),
    )
    .await;
    assert_scalar(
        &engine,
        &table,
        "toYYYYMM(d)",
        ValueDomain::Uint32,
        LiteralValue::UInt(202403),
    )
    .await;
    assert_scalar(
        &engine,
        &table,
        "toDate('2024-01-02')",
        ValueDomain::Date,
        LiteralValue::Date(19724),
    )
    .await;

    // Math
    assert_scalar(&engine, &table, "abs(f)", ValueDomain::Float64, LiteralValue::Float(2.5)).await;
    assert_scalar(&engine, &table, "round(f)", ValueDomain::Float64, LiteralValue::Float(-3.0)).await;
    assert_scalar(&engine, &table, "sign(f)", ValueDomain::Int8, LiteralValue::Int(-1)).await;

    // Conditional
    assert_scalar(
        &engine,
        &table,
        "if(id > 0, 'yes', 'no')",
        ValueDomain::Utf8,
        LiteralValue::String("yes".into()),
    )
    .await;
    assert_scalar(&engine, &table, "isNull(id)", ValueDomain::Uint8, LiteralValue::UInt(0)).await;

    // Encoding / hash
    assert_scalar(&engine, &table, "hex(s)", ValueDomain::Utf8, LiteralValue::String("616263".into())).await;
    assert_scalar(
        &engine,
        &table,
        "MD5(s)",
        ValueDomain::FixedString { len: 16 },
        LiteralValue::FixedString(vec![
            0x90, 0x01, 0x50, 0x98, 0x3c, 0xd2, 0x4f, 0xb0, 0xd6, 0x96, 0x3f, 0x7d, 0x28, 0xe1,
            0x7f, 0x72,
        ]),
    )
    .await;
    assert_scalar(&engine, &table, "crc32(s)", ValueDomain::Uint32, LiteralValue::UInt(891568578)).await;

    // Bitwise
    assert_scalar(&engine, &table, "bitAnd(6, 3)", ValueDomain::Int64, LiteralValue::Int(2)).await;
    assert_scalar(&engine, &table, "bitOr(4, 1)", ValueDomain::Int64, LiteralValue::Int(5)).await;

    // IP
    assert_scalar(
        &engine,
        &table,
        "toIPv4('1.2.3.4')",
        ValueDomain::Ipv4,
        LiteralValue::Ipv4(0x01020304),
    )
    .await;
    assert_scalar(
        &engine,
        &table,
        "IPv4NumToString(16909060)",
        ValueDomain::Utf8,
        LiteralValue::String("1.2.3.4".into()),
    )
    .await;

    // Info
    assert_scalar(
        &engine,
        &table,
        "currentDatabase()",
        ValueDomain::Utf8,
        LiteralValue::String("default".into()),
    )
    .await;
    assert_scalar(
        &engine,
        &table,
        "timezone()",
        ValueDomain::Utf8,
        LiteralValue::String("UTC".into()),
    )
    .await;
}

#[tokio::test]
async fn aggregates_and_quantiles_finish_with_real_values() {
    let (engine, _dir) = ch::open_engine().await;
    let table = create(&engine).await;
    ch::run(
        &engine,
        ch::plan_for(
            "INSERT INTO t VALUES (1, 'a', toDate('2024-01-01'), 1.0), \
                                  (2, 'b', toDate('2024-01-02'), 2.0), \
                                  (2, 'a', toDate('2024-01-03'), 3.0)",
            &table,
            "default",
            "default",
        )
        .unwrap(),
    )
    .await
    .unwrap();

    let result = run_one(
        &engine,
        &table,
        "SELECT count(), sum(id), avg(f), min(f), max(f), uniqExact(s), \
                groupArray(id), groupUniqArray(s), stddevSamp(f), varSamp(f), quantileExact(f) FROM t",
    )
    .await;
    let columns = ch::result_columns(&result);
    let values: Vec<LiteralValue> = columns.iter().map(|(_, _, values)| values[0].clone()).collect();
    assert_eq!(values[0], LiteralValue::UInt(3), "count()");
    assert_eq!(values[1], LiteralValue::UInt(5), "sum(id)");
    assert_eq!(values[2], LiteralValue::Float(2.0), "avg(f)");
    assert_eq!(values[3], LiteralValue::Float(1.0), "min(f)");
    assert_eq!(values[4], LiteralValue::Float(3.0), "max(f)");
    assert_eq!(values[5], LiteralValue::UInt(2), "uniqExact(s)");
    assert_eq!(
        values[6],
        LiteralValue::Array(vec![
            LiteralValue::UInt(1),
            LiteralValue::UInt(2),
            LiteralValue::UInt(2)
        ]),
        "groupArray(id)"
    );
    assert_eq!(
        values[7],
        LiteralValue::Array(vec![
            LiteralValue::String("a".into()),
            LiteralValue::String("b".into())
        ]),
        "groupUniqArray(s)"
    );
    assert_eq!(values[8], LiteralValue::Float(1.0), "stddevSamp(f)");
    assert_eq!(values[9], LiteralValue::Float(1.0), "varSamp(f)");
    assert_eq!(values[10], LiteralValue::Float(2.0), "quantileExact(f)");

    let result = run_one(
        &engine,
        &table,
        "SELECT covarPop(id, f), corr(id, f) FROM t",
    )
    .await;
    let columns = ch::result_columns(&result);
    let covar = match &columns[0].2[0] {
        LiteralValue::Float(value) => *value,
        other => panic!("covarPop returned {other:?}"),
    };
    assert!((covar - 1.0 / 3.0).abs() < 1e-9, "covarPop: {covar}");
    let corr = match &columns[1].2[0] {
        LiteralValue::Float(value) => *value,
        other => panic!("corr returned {other:?}"),
    };
    assert!((corr - 3.0f64.sqrt() / 2.0).abs() < 1e-9, "corr: {corr}");
}

#[tokio::test]
async fn unknown_and_mistyped_calls_are_named_refusals() {
    let (engine, _dir) = ch::open_engine().await;
    let table = create(&engine).await;

    expect_refusal(
        "SELECT definitelyNotAFunction(id) FROM t",
        &table,
        spacestorage_chsql::refusal::UNKNOWN_FUNCTION,
        "definitelyNotAFunction",
    );
    expect_refusal(
        "SELECT length() FROM t",
        &table,
        spacestorage_chsql::refusal::BAD_ARGUMENTS,
        "length",
    );
    expect_refusal(
        "SELECT length(s, s) FROM t",
        &table,
        spacestorage_chsql::refusal::BAD_ARGUMENTS,
        "length",
    );
    expect_refusal(
        "SELECT has(id, 1) FROM t",
        &table,
        spacestorage_chsql::refusal::TYPE_MISMATCH,
        "Array",
    );
    expect_refusal(
        "SELECT url('http://example.invalid') FROM t",
        &table,
        spacestorage_chsql::refusal::UNKNOWN_FUNCTION,
        "url",
    );
}

#[tokio::test]
async fn system_functions_lists_exactly_the_registry() {
    let (engine, _dir) = ch::open_engine().await;
    let descriptor: ColumnarTableInfo = system::descriptor(SystemTable::Functions);
    let sql = "SELECT name, is_aggregate, alias_to FROM system.functions";
    let plan = ch::plan_for(sql, &descriptor, "default", "system").unwrap();
    let result = engine
        .execute_relational("default", plan, spacestorage_query::CancelToken::new())
        .await
        .unwrap();
    let rows = ch::result_rows(&result);
    assert!(!rows.is_empty(), "system.functions must not be empty");
    let names: Vec<String> = rows
        .iter()
        .map(|row| match &row[0] {
            LiteralValue::String(name) => name.clone(),
            other => panic!("system.functions.name is {other:?}"),
        })
        .collect();
    for expected in ["length", "sum", "sumIf", "MD5", "numbers", "quantileExact"] {
        assert!(names.iter().any(|name| name == expected), "missing {expected}");
    }
    assert!(!names.iter().any(|name| name == "definitelyNotAFunction"));
    let registered = spacestorage_query::functions::system_rows().len();
    assert_eq!(rows.len(), registered, "system.functions row count");
    let aliases: BTreeMapLike = rows
        .iter()
        .filter_map(|row| match (&row[0], &row[2]) {
            (LiteralValue::String(name), LiteralValue::String(alias)) if !alias.is_empty() => {
                Some((name.clone(), alias.clone()))
            }
            _ => None,
        })
        .collect();
    assert_eq!(aliases.get("ucase").map(String::as_str), Some("upper"));
}

type BTreeMapLike = std::collections::BTreeMap<String, String>;

#[tokio::test]
async fn functions_survive_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let table = {
        let engine = ColumnarEngine::open(dir.path().to_path_buf(), Default::default())
            .await
            .unwrap();
        let table = create(&engine).await;
        ch::run(
            &engine,
            ch::plan_for(
                "INSERT INTO t VALUES (1, 'abc', toDate('2024-03-15'), 1.5)",
                &table,
                "default",
                "default",
            )
            .unwrap(),
        )
        .await
        .unwrap();
        drop(engine);
        table
    };

    let reopened = ColumnarEngine::open(dir.path().to_path_buf(), Default::default())
        .await
        .unwrap();
    let (domain, value) = scalar(&reopened, &table, "upper(s)").await;
    assert_eq!(domain, ValueDomain::Utf8);
    assert_eq!(value, LiteralValue::String("ABC".into()));
}

#[tokio::test]
async fn json_functions_read_the_bounded_document() {
    let (engine, _dir) = ch::open_engine().await;
    ch::run(
        &engine,
        ch::plan_for(
            "CREATE TABLE t (id UInt64, doc JSON(max_dynamic_paths=16, \
             max_dynamic_types=8, max_dynamic_depth=4)) ENGINE = MergeTree() ORDER BY id",
            &ch::stub("t"),
            "default",
            "default",
        )
        .unwrap(),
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
            "INSERT INTO t VALUES (1, '{\"a\": 7, \"b\": [10, 20, 30], \"c\": \"hi\"}')",
            &table,
            "default",
            "default",
        )
        .unwrap(),
    )
    .await
    .unwrap();

    assert_scalar(&engine, &table, "JSONHas(doc, 'a')", ValueDomain::Uint8, LiteralValue::UInt(1)).await;
    assert_scalar(&engine, &table, "JSONHas(doc, 'z')", ValueDomain::Uint8, LiteralValue::UInt(0)).await;
    assert_scalar(
        &engine,
        &table,
        "JSONType(doc, 'a')",
        ValueDomain::Utf8,
        LiteralValue::String("Int64".into()),
    )
    .await;
    assert_scalar(
        &engine,
        &table,
        "JSONExtractInt(doc, 'a')",
        ValueDomain::Int64,
        LiteralValue::Int(7),
    )
    .await;
    assert_scalar(
        &engine,
        &table,
        "JSONExtractString(doc, 'c')",
        ValueDomain::Utf8,
        LiteralValue::String("hi".into()),
    )
    .await;
    assert_scalar(
        &engine,
        &table,
        "JSONLength(doc, 'b')",
        ValueDomain::Uint64,
        LiteralValue::UInt(3),
    )
    .await;
    assert_scalar(
        &engine,
        &table,
        "JSONExtractKeys(doc)",
        ValueDomain::Array {
            depth: 1,
            inner: Box::new(ValueDomain::Utf8),
        },
        LiteralValue::Array(vec![
            LiteralValue::String("a".into()),
            LiteralValue::String("b".into()),
            LiteralValue::String("c".into()),
        ]),
    )
    .await;
    assert_scalar(
        &engine,
        &table,
        "JSONExtractArrayRaw(doc, 'b')",
        ValueDomain::Array {
            depth: 1,
            inner: Box::new(ValueDomain::Utf8),
        },
        LiteralValue::Array(vec![
            LiteralValue::String("10".into()),
            LiteralValue::String("20".into()),
            LiteralValue::String("30".into()),
        ]),
    )
    .await;
    assert_scalar(
        &engine,
        &table,
        "JSONExtractRaw(doc, 'c')",
        ValueDomain::Utf8,
        LiteralValue::String("\"hi\"".into()),
    )
    .await;

    // A path deeper than the column's declared `max_dynamic_depth` is refused
    // `36` naming the bound, never guessed.
    expect_refusal(
        "SELECT JSONType(doc, 'a', 'b', 'c', 'd', 'e') FROM t",
        &table,
        spacestorage_chsql::refusal::BAD_ARGUMENTS,
        "depth",
    );
}

/// Parse → bind → run a source-less statement (a table function in `FROM`).
async fn run_sql(engine: &ColumnarEngine, sql: &str) -> Result<ColumnarResult, String> {
    let descriptor = ch::stub("t");
    let plan = ch::plan_for(sql, &descriptor, "default", "default")
        .map_err(|error| format!("{sql}: {error}"))?;
    ch::run(engine, plan)
        .await
        .map_err(|error| format!("{sql}: {error:?}"))
}

fn single_column(result: &ColumnarResult) -> (ValueDomain, Vec<LiteralValue>) {
    let columns = ch::result_columns(result);
    assert_eq!(columns.len(), 1, "one column");
    let (_, domain, values) = &columns[0];
    (domain.clone(), values.clone())
}

#[tokio::test]
async fn table_functions_are_real_row_sources() {
    let (engine, _dir) = ch::open_engine().await;

    // `numbers(count)`
    let result = run_sql(&engine, "SELECT * FROM numbers(5)").await.unwrap();
    let (domain, values) = single_column(&result);
    assert_eq!(domain, ValueDomain::Uint64, "numbers: declared type");
    assert_eq!(
        values,
        (0..5).map(LiteralValue::UInt).collect::<Vec<_>>(),
        "numbers(5)"
    );

    // `numbers(start, count)`
    let result = run_sql(&engine, "SELECT * FROM numbers(2, 3)").await.unwrap();
    let (_, values) = single_column(&result);
    assert_eq!(
        values,
        vec![LiteralValue::UInt(2), LiteralValue::UInt(3), LiteralValue::UInt(4)],
        "numbers(2, 3)"
    );

    // `numbers_mt` is the same row source in this single-process build.
    let result = run_sql(&engine, "SELECT * FROM numbers_mt(3)").await.unwrap();
    let (_, values) = single_column(&result);
    assert_eq!(
        values,
        vec![LiteralValue::UInt(0), LiteralValue::UInt(1), LiteralValue::UInt(2)],
        "numbers_mt(3)"
    );

    // `values('name Type', …)`
    let result = run_sql(&engine, "SELECT * FROM values('x UInt64', 1, 2)")
        .await
        .unwrap();
    let (domain, values) = single_column(&result);
    assert_eq!(domain, ValueDomain::Uint64, "values: declared type");
    assert_eq!(values, vec![LiteralValue::UInt(1), LiteralValue::UInt(2)], "values rows");

    // `generateRandom('name Type', count)` produces exactly `count` rows of the
    // declared type (values are pseudo-random and not asserted).
    let result = run_sql(&engine, "SELECT * FROM generateRandom('x UInt8', 3)")
        .await
        .unwrap();
    let (domain, values) = single_column(&result);
    assert_eq!(domain, ValueDomain::Uint8, "generateRandom: declared type");
    assert_eq!(values.len(), 3, "generateRandom row count");
    assert!(
        values
            .iter()
            .all(|value| matches!(value, LiteralValue::UInt(n) if *n <= 0xff)),
        "generateRandom UInt8 range: {values:?}"
    );
}

#[tokio::test]
async fn table_function_refusals_are_named() {
    let (engine, _dir) = ch::open_engine().await;

    // An external table function is refused `48` by name before any row exists.
    expect_refusal(
        "SELECT * FROM s3('http://example.invalid/bucket')",
        &ch::stub("t"),
        spacestorage_chsql::refusal::NOT_IMPLEMENTED,
        "s3",
    );
    expect_refusal(
        "SELECT * FROM url('http://example.invalid/data.csv')",
        &ch::stub("t"),
        spacestorage_chsql::refusal::NOT_IMPLEMENTED,
        "url",
    );

    // An unknown table function is `46` naming it.
    expect_refusal(
        "SELECT * FROM definitelyNotATableFunction(1)",
        &ch::stub("t"),
        spacestorage_chsql::refusal::UNKNOWN_FUNCTION,
        "definitelyNotATableFunction",
    );

    // A zero step is a documented bad argument, never a panic.
    expect_refusal(
        "SELECT * FROM numbers(0, 3, 0)",
        &ch::stub("t"),
        spacestorage_chsql::refusal::BAD_ARGUMENTS,
        "step",
    );

    // The row cap is enforced at execution against
    // `spacestorage_max_table_function_rows`; a hand-built plan lowers the cap.
    let mut plan = ch::plan_for(
        "SELECT * FROM numbers(5)",
        &ch::stub("t"),
        "default",
        "default",
    )
    .unwrap();
    plan.settings.insert(
        spacestorage_query::clickhouse_settings::MAX_TABLE_FUNCTION_ROWS.into(),
        "2".into(),
    );
    let error = ch::run(&engine, plan).await.expect_err("capped numbers(5)");
    let message = format!("{error:?}");
    assert!(message.contains("clickhouse_code=241"), "{message}");
    assert!(message.contains("table_function_rows"), "{message}");
}

#[tokio::test]
async fn system_settings_documents_the_table_function_cap() {
    let (engine, _dir) = ch::open_engine().await;
    let descriptor: ColumnarTableInfo = system::descriptor(SystemTable::Settings);
    let plan = ch::plan_for(
        "SELECT name, value FROM system.settings WHERE name = 'spacestorage_max_table_function_rows'",
        &descriptor,
        "default",
        "system",
    )
    .unwrap();
    let result = engine
        .execute_relational("default", plan, spacestorage_query::CancelToken::new())
        .await
        .unwrap();
    let rows = ch::result_rows(&result);
    assert_eq!(rows.len(), 1, "one documented table-function cap");
    assert_eq!(
        rows[0][0],
        LiteralValue::String("spacestorage_max_table_function_rows".into())
    );
    assert_eq!(rows[0][1], LiteralValue::String("10000000".into()));
}

