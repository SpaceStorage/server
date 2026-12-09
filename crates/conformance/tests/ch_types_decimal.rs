//! `025` T160 gate: `Decimal32/64/128/256`.
//!
//! Precision and scale are enforced on write and arithmetic; overflow is a named
//! `36`, never a truncation or wrap. The canonical text keeps the declared scale.

mod support;

use support::ch;

use spacestorage_query::columnar_ir::ColumnarTableInfo;
use spacestorage_query::relational::LiteralValue;
use spacestorage_types::DecimalValue;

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

fn decimal(text: &str, precision: u8, scale: u8) -> LiteralValue {
    LiteralValue::Decimal(DecimalValue::parse(text, precision, scale).unwrap())
}

/// T160: a decimal value round-trips through a part with its declared precision
/// and scale, and the result metadata is the exact ClickHouse type.
#[tokio::test]
async fn decimal_round_trips_with_scale_and_the_exact_type() {
    let (engine, _dir) = ch::open_engine().await;
    let descriptor = create(
        &engine,
        "CREATE TABLE t (id UInt64, d Decimal(18, 4)) ENGINE = MergeTree() ORDER BY id",
    )
    .await;
    insert(
        &engine,
        &descriptor,
        "INSERT INTO t VALUES (1, '1.25'), (2, '2.5000'), (3, 3)",
    )
    .await
    .unwrap();

    let result = select(&engine, &descriptor, "SELECT id, d FROM t ORDER BY id").await;
    let columns = ch::result_columns(&result);
    assert_eq!(columns[1].0, "d");
    assert_eq!(columns[1].1.clickhouse_type_name(), "Decimal(18, 4)");
    assert_eq!(
        columns[1].2,
        vec![
            decimal("1.2500", 18, 4),
            decimal("2.5000", 18, 4),
            decimal("3.0000", 18, 4),
        ]
    );

    let text = select(&engine, &descriptor, "SELECT d FROM t ORDER BY id").await;
    for (value, expected) in ch::result_rows(&text)
        .iter()
        .zip(["1.2500", "2.5000", "3.0000"])
    {
        assert_eq!(
            spacestorage_columnar::format::value_text(
                spacestorage_types::ValueDomain::Decimal {
                    precision: 18,
                    scale: 4
                },
                &value[0]
            )
            .unwrap(),
            expected
        );
    }
}

/// T160: arithmetic keeps exact decimal semantics and the declared scale.
#[tokio::test]
async fn decimal_arithmetic_is_exact() {
    let (engine, _dir) = ch::open_engine().await;
    let descriptor = create(
        &engine,
        "CREATE TABLE t (id UInt64, d Decimal(10, 2)) ENGINE = MergeTree() ORDER BY id",
    )
    .await;
    insert(
        &engine,
        &descriptor,
        "INSERT INTO t VALUES (1, '1.20'), (2, '2.30')",
    )
    .await
    .unwrap();

    let rows = ch::result_rows(&select(&engine, &descriptor, "SELECT d + d FROM t ORDER BY id").await);
    assert_eq!(rows[0][0], decimal("2.40", 10, 2));
    assert_eq!(rows[1][0], decimal("4.60", 10, 2));

    let rows = ch::result_rows(&select(&engine, &descriptor, "SELECT d * 2 FROM t ORDER BY id").await);
    assert_eq!(rows[0][0], decimal("2.40", 10, 2));
    assert_eq!(rows[1][0], decimal("4.60", 10, 2));

    let rows = ch::result_rows(&select(&engine, &descriptor, "SELECT d - 1 FROM t ORDER BY id").await);
    assert_eq!(rows[0][0], decimal("0.20", 10, 2));
}

/// T160: a value that does not fit the declared precision is refused `36` on
/// write, with no truncation or wrap.
#[tokio::test]
async fn decimal_precision_overflow_is_a_named_error() {
    let (engine, _dir) = ch::open_engine().await;
    let descriptor = create(
        &engine,
        "CREATE TABLE t (id UInt64, d Decimal(18, 4)) ENGINE = MergeTree() ORDER BY id",
    )
    .await;

    // 15 integer digits does not fit Decimal(18, 4) (14 integer digits).
    let error = ch::plan_for(
        "INSERT INTO t VALUES (1, '100000000000000')",
        &descriptor,
        "default",
        "default",
    )
    .unwrap_err();
    assert_eq!(error.code, 36, "{error}");
    assert!(error.message.to_ascii_lowercase().contains("overflow"), "{error}");

    // More fractional digits than the declared scale is refused, never rounded.
    let error = ch::plan_for(
        "INSERT INTO t VALUES (1, '1.23456')",
        &descriptor,
        "default",
        "default",
    )
    .unwrap_err();
    assert_eq!(error.code, 36, "{error}");
    assert!(
        error.message.to_ascii_lowercase().contains("fractional"),
        "{error}"
    );
}

/// T160: the same source text is accepted at the exact boundary and refused one
/// unit past it, for every `Decimal32/64/128/256` width.
#[tokio::test]
async fn every_decimal_width_enforces_its_boundary() {
    for (type_text, precision) in [
        ("Decimal32(0)", 9),
        ("Decimal64(0)", 18),
        ("Decimal128(0)", 38),
        ("Decimal256(0)", 76),
    ] {
        let (engine, _dir) = ch::open_engine().await;
        let descriptor = create(
            &engine,
            &format!("CREATE TABLE t (id UInt64, d {type_text}) ENGINE = MergeTree() ORDER BY id"),
        )
        .await;
        let max = "9".repeat(precision as usize);
        insert(
            &engine,
            &descriptor,
            &format!("INSERT INTO t VALUES (1, '{max}')"),
        )
        .await
        .unwrap();
        let rows = ch::result_rows(&select(&engine, &descriptor, "SELECT d FROM t").await);
        assert_eq!(
            rows[0][0],
            decimal(&max, precision, 0),
            "{type_text} stores its maximum"
        );

        let overflow = format!("1{}", "0".repeat(precision as usize));
        let error = ch::plan_for(
            &format!("INSERT INTO t VALUES (2, '{overflow}')"),
            &descriptor,
            "default",
            "default",
        )
        .unwrap_err();
        assert_eq!(error.code, 36, "{type_text}: {error}");
    }
}
