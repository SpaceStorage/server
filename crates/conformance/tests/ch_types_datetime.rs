//! `025` T161 gate: `Date32`, `DateTime64(p)` and timezone metadata.
//!
//! A date/time stores a UTC instant; the declared offset is metadata applied only
//! to text output. An unsupported named zone is refused at DDL (`36`), never
//! silently treated as UTC.

mod support;

use support::ch;

use spacestorage_columnar::format::value_text;
use spacestorage_query::columnar_ir::ColumnarTableInfo;
use spacestorage_query::relational::LiteralValue;
use spacestorage_types::{FixedTimeZone, ValueDomain};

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
    let plan = ch::plan_for(sql, descriptor, "default", "default").unwrap();
    ch::run(engine, plan).await.unwrap();
}

async fn select(
    engine: &std::sync::Arc<spacestorage_columnar::engine::ColumnarEngine>,
    descriptor: &ColumnarTableInfo,
    sql: &str,
) -> spacestorage_query::capability::ColumnarResult {
    let plan = ch::plan_for(sql, descriptor, "default", "default").unwrap();
    ch::run(engine, plan).await.unwrap()
}

/// T161: `Date32` stores a signed day count and round-trips through a part.
#[tokio::test]
async fn date32_round_trips_signed_days() {
    let (engine, _dir) = ch::open_engine().await;
    let descriptor = create(
        &engine,
        "CREATE TABLE t (id UInt64, d Date32) ENGINE = MergeTree() ORDER BY id",
    )
    .await;
    insert(
        &engine,
        &descriptor,
        "INSERT INTO t VALUES (1, '1969-12-31'), (2, '1970-01-01'), (3, '2024-02-29')",
    )
    .await;

    let result = select(&engine, &descriptor, "SELECT id, d FROM t ORDER BY id").await;
    let columns = ch::result_columns(&result);
    assert_eq!(columns[1].1.clickhouse_type_name(), "Date32");
    assert_eq!(
        columns[1].2,
        vec![
            LiteralValue::Date32(-1),
            LiteralValue::Date32(0),
            LiteralValue::Date32(19_782),
        ]
    );
    assert_eq!(
        value_text(ValueDomain::Date32, &LiteralValue::Date32(-1)).unwrap(),
        "1969-12-31"
    );
}

/// T161: `DateTime64(p)` keeps fixed fractional precision and carries the
/// declared timezone through storage; text output honours it.
#[tokio::test]
async fn datetime64_keeps_precision_and_timezone() {
    let (engine, _dir) = ch::open_engine().await;
    let descriptor = create(
        &engine,
        "CREATE TABLE t (id UInt64, dt DateTime64(3), z DateTime64(3, '+03:00')) ENGINE = MergeTree() ORDER BY id",
    )
    .await;
    insert(
        &engine,
        &descriptor,
        "INSERT INTO t VALUES (1, '2024-01-01 00:00:00.123', '2024-01-01 00:00:00.123')",
    )
    .await;

    let result = select(&engine, &descriptor, "SELECT id, dt, z FROM t").await;
    let columns = ch::result_columns(&result);
    assert_eq!(columns[1].1.clickhouse_type_name(), "DateTime64(3)");
    assert_eq!(
        columns[2].1.clickhouse_type_name(),
        "DateTime64(3, '+03:00')"
    );

    let ticks = 1_704_067_200_000 + 123;
    assert_eq!(
        columns[1].2,
        vec![LiteralValue::DateTime64 {
            ticks,
            precision: 3
        }]
    );
    assert_eq!(
        value_text(
            ValueDomain::DateTime64 {
                precision: 3,
                timezone: None
            },
            &LiteralValue::DateTime64 {
                ticks,
                precision: 3
            }
        )
        .unwrap(),
        "2024-01-01 00:00:00.123"
    );
    assert_eq!(
        value_text(
            ValueDomain::DateTime64 {
                precision: 3,
                timezone: Some(FixedTimeZone::parse("+03:00").unwrap())
            },
            &LiteralValue::DateTime64 {
                ticks,
                precision: 3
            }
        )
        .unwrap(),
        "2024-01-01 03:00:00.123"
    );
}

/// T161: the fraction is scaled by the declared precision, and every precision
/// `0..=9` round-trips.
#[tokio::test]
async fn every_datetime64_precision_round_trips() {
    for precision in 0..=9u8 {
        let (engine, _dir) = ch::open_engine().await;
        let descriptor = create(
            &engine,
            &format!("CREATE TABLE t (id UInt64, dt DateTime64({precision})) ENGINE = MergeTree() ORDER BY id"),
        )
        .await;
        let fraction = if precision == 0 {
            String::new()
        } else {
            format!(".{}", "1".repeat(precision as usize))
        };
        insert(
            &engine,
            &descriptor,
            &format!("INSERT INTO t VALUES (1, '2024-01-01 00:00:00{fraction}')"),
        )
        .await;
        let rows = ch::result_rows(&select(&engine, &descriptor, "SELECT dt FROM t").await);
        let expected_ticks = 1_704_067_200i64 * 10i64.pow(u32::from(precision))
            + if precision == 0 {
                0
            } else {
                "1".repeat(precision as usize).parse::<i64>().unwrap()
            };
        assert_eq!(
            rows[0][0],
            LiteralValue::DateTime64 {
                ticks: expected_ticks,
                precision
            },
            "DateTime64({precision})"
        );
    }
}

/// T161: more fractional digits than the declared precision is a named `36`.
#[tokio::test]
async fn excess_fraction_digits_are_refused_not_rounded() {
    let (engine, _dir) = ch::open_engine().await;
    let descriptor = create(
        &engine,
        "CREATE TABLE t (id UInt64, dt DateTime64(3)) ENGINE = MergeTree() ORDER BY id",
    )
    .await;
    let error = ch::plan_for(
        "INSERT INTO t VALUES (1, '2024-01-01 00:00:00.1234')",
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

/// T161: a named IANA zone is refused at DDL by name; `UTC` and a fixed offset are
/// accepted.
#[test]
fn unknown_timezone_is_refused_and_fixed_offsets_accepted() {
    for zone in ["Europe/Moscow", "America/New_York", "MSK"] {
        let sql = format!(
            "CREATE TABLE t (id UInt64, dt DateTime64(3, '{zone}')) ENGINE = MergeTree() ORDER BY id"
        );
        let error = ch::refusal_of(&sql);
        assert_eq!(error.code, 36, "{zone}: {error}");
        assert!(
            error.message.contains(zone),
            "{zone}: {:?} does not name the zone",
            error.message
        );
    }
    for zone in ["UTC", "+00:00", "-05:30", "+14:00"] {
        let sql = format!(
            "CREATE TABLE t (id UInt64, dt DateTime64(3, '{zone}')) ENGINE = MergeTree() ORDER BY id"
        );
        let parsed = spacestorage_chsql::parse(&sql).unwrap();
        spacestorage_chsql::sema::bind(&parsed, &ch::stub("t"), "default", "default")
            .unwrap_or_else(|error| panic!("{zone}: {error}"));
    }
}
