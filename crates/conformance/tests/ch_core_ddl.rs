//! `025` T096: catalog-atomic `CREATE`/`DROP` (S13/S14).
//!
//! Each test drives the real front end (parse → bind → lower) into the one
//! in-process `ColumnarEngine`; there is no second catalog or DDL path.

mod support;

use support::ch;

fn create_sql(table: &str, columns: &str) -> String {
    format!("CREATE TABLE {table} ({columns}) ENGINE = MergeTree() ORDER BY id")
}

fn plan(sql: &str, name: &str) -> spacestorage_query::relational::RelationalPlan {
    ch::plan_for(sql, &ch::stub(name), "default", "default").unwrap()
}

/// T096: the full create/drop/if-exists matrix.
#[tokio::test]
async fn create_drop_and_if_exists_matrix() {
    let (engine, _dir) = ch::open_engine().await;

    ch::run(&engine, plan(&create_sql("t", "id UInt64"), "t"))
        .await
        .unwrap();

    // A second plain CREATE is `57`.
    let error = ch::run(&engine, plan(&create_sql("t", "id UInt64"), "t"))
        .await
        .unwrap_err();
    assert!(
        format!("{error:?}").contains("clickhouse_code=57"),
        "{error:?}"
    );

    // IF NOT EXISTS is a no-op success.
    let sql = format!(
        "CREATE TABLE IF NOT EXISTS t (id UInt64) ENGINE = MergeTree() ORDER BY id"
    );
    ch::run(&engine, plan(&sql, "t")).await.unwrap();

    // DROP removes it; a second DROP is `60`; IF EXISTS is a no-op.
    ch::run(&engine, plan("DROP TABLE t", "t")).await.unwrap();
    let error = ch::run(&engine, plan("DROP TABLE t", "t"))
        .await
        .unwrap_err();
    assert!(
        format!("{error:?}").contains("clickhouse_code=60"),
        "{error:?}"
    );
    ch::run(&engine, plan("DROP TABLE IF EXISTS t", "t"))
        .await
        .unwrap();
}

/// T096: all 13 W1 types are accepted; anything else is refused by name.
#[tokio::test]
async fn w1_and_w3_types_accepted_and_unimplemented_types_refused_by_name() {
    let (engine, _dir) = ch::open_engine().await;
    let columns = "id UInt64, d Date, s String, i8 Int8, i16 Int16, i32 Int32, \
                   i64 Int64, u8 UInt8, u16 UInt16, u32 UInt32, f Float64, \
                   dt DateTime, fixed FixedString(4)";
    ch::run(&engine, plan(&create_sql("t", columns), "t"))
        .await
        .unwrap();

    // W3 (`025` T169) adds the wider scalars and parameterised types; they are
    // accepted by the same parser instead of being refused as non-W1.
    for sql in [
        "CREATE TABLE t2 (id UInt128) ENGINE = MergeTree() ORDER BY id",
        "CREATE TABLE t2 (id Decimal(10, 2)) ENGINE = MergeTree() ORDER BY id",
        "CREATE TABLE t2 (id Bool) ENGINE = MergeTree() ORDER BY id",
        "CREATE TABLE t2 (id UUID) ENGINE = MergeTree() ORDER BY id",
    ] {
        spacestorage_chsql::parse(sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    }

    // Even a hand-built descriptor cannot smuggle a domain outside the
    // implemented inventory past the engine validator.
    let mut bad = ch::stub("t2");
    bad.columns[0].domain = spacestorage_types::ValueDomain::Jsonb;
    let error = spacestorage_columnar::exec::ddl::validate_create(&bad).unwrap_err();
    assert_eq!(error.code(), 48);
    assert!(format!("{error}").to_ascii_lowercase().contains("jsonb"), "{error}");
}

/// T096: duplicate columns and `FixedString(0)` are refused `36`.
#[test]
fn duplicate_column_and_bad_fixedstring_length_refused() {
    let duplicate = "CREATE TABLE t (id UInt64, id UInt64) ENGINE = MergeTree() ORDER BY id";
    let error = ch::bind(duplicate).unwrap_err();
    assert_eq!(error.code, 36, "{error}");
    assert!(error.message.to_ascii_lowercase().contains("duplicate"));

    let zero = "CREATE TABLE t (s FixedString(0)) ENGINE = MergeTree() ORDER BY s";
    let error = ch::bind(zero).unwrap_err();
    assert_eq!(error.code, 36, "{error}");
    assert!(error.message.to_ascii_lowercase().contains("fixedstring"));

    let mut bad = ch::stub("t");
    bad.columns[0].domain = spacestorage_types::ValueDomain::FixedString { len: 0 };
    let error = spacestorage_columnar::exec::ddl::validate_create(&bad).unwrap_err();
    assert_eq!(error.code(), 36);
}

/// T096: ORDER BY rules and a PRIMARY KEY that is not a prefix are `36`.
#[test]
fn order_by_prefix_rules_and_primary_key_not_a_prefix_36() {
    let not_prefix = "CREATE TABLE t (a UInt64, b UInt64) ENGINE = MergeTree() \
                      ORDER BY (a, b) PRIMARY KEY b";
    let error = ch::bind(not_prefix).unwrap_err();
    assert_eq!(error.code, 36, "{error}");
    assert!(error.message.to_ascii_lowercase().contains("prefix"));

    let float_key = "CREATE TABLE t (f Float64) ENGINE = MergeTree() ORDER BY f";
    let error = ch::bind(float_key).unwrap_err();
    assert_eq!(error.code, 36, "{error}");
}

/// T096: recreating after DROP allocates a fresh table id.
#[tokio::test]
async fn recreate_after_drop_gets_a_new_table_id() {
    let (engine, _dir) = ch::open_engine().await;
    ch::run(&engine, plan(&create_sql("t", "id UInt64"), "t"))
        .await
        .unwrap();
    let first = engine
        .catalog()
        .lookup("default", Some("default"), "t")
        .unwrap()
        .table_id;

    ch::run(&engine, plan("DROP TABLE t", "t")).await.unwrap();
    ch::run(&engine, plan(&create_sql("t", "id UInt64"), "t"))
        .await
        .unwrap();
    let second = engine
        .catalog()
        .lookup("default", Some("default"), "t")
        .unwrap()
        .table_id;
    assert_ne!(first, second);
}

/// T096: `IF NOT EXISTS` keeps the first schema, never replaces it.
#[tokio::test]
async fn create_if_not_exists_keeps_the_first_schema() {
    let (engine, _dir) = ch::open_engine().await;
    ch::run(&engine, plan(&create_sql("t", "id UInt64"), "t"))
        .await
        .unwrap();
    let second = "CREATE TABLE IF NOT EXISTS t (other String) ENGINE = MergeTree() ORDER BY other";
    ch::run(&engine, plan(second, "t")).await.unwrap();

    let info = engine
        .catalog()
        .lookup("default", Some("default"), "t")
        .unwrap();
    assert_eq!(info.columns.len(), 1);
    assert_eq!(info.columns[0].name, "id");
}
