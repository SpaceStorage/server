//! `025` T097: per-block durability and the at-least-once ack (S1–S4).
//!
//! The suite drives the real front end into the in-process `ColumnarEngine`.
//! Failpoint tests are compiled only with `--features ch-failpoints`, because
//! the production columnar build compiles the hook to `false`.

mod support;

use std::sync::Mutex;

use support::ch;

/// The failpoint env is process-wide; serialize every test in this binary so a
/// one-shot S3/S4 never fires in another test's insert.
static SERIAL: Mutex<()> = Mutex::new(());

const ALL_13: &str = "id UInt64, d Date, s String, i8 Int8, i16 Int16, i32 Int32, \
                      i64 Int64, u8 UInt8, u16 UInt16, u32 UInt32, f Float64, \
                      dt DateTime, fixed FixedString(4)";

fn plan(sql: &str, descriptor: &spacestorage_query::columnar_ir::ColumnarTableInfo) -> spacestorage_query::relational::RelationalPlan {
    ch::plan_for(sql, descriptor, "default", "default").unwrap()
}

async fn create_all_13(
    engine: &spacestorage_columnar::engine::ColumnarEngine,
) -> spacestorage_query::columnar_ir::ColumnarTableInfo {
    let create = format!(
        "CREATE TABLE t ({ALL_13}) ENGINE = MergeTree() PARTITION BY toYYYYMM(d) ORDER BY (d, id)"
    );
    ch::run(engine, plan(&create, &ch::stub("t")))
        .await
        .unwrap();
    engine
        .catalog()
        .lookup("default", Some("default"), "t")
        .unwrap()
}

/// T097: VALUES and INSERT … SELECT round-trip all 13 types unchanged.
#[tokio::test]
async fn insert_values_and_insert_select_round_trip_all_13_types() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let (engine, _dir) = ch::open_engine().await;
    let descriptor = create_all_13(&engine).await;

    let values = "INSERT INTO t VALUES \
        (1, '2026-01-02', 'hello', -8, -1600, -32000, -64000, 8, 1600, 32000, 1.5, \
         '2026-01-02 03:04:05', 'abcd')";
    ch::run(&engine, plan(values, &descriptor)).await.unwrap();

    let select = "SELECT id, d, s, i8, i16, i32, i64, u8, u16, u32, f, dt, fixed \
                  FROM t ORDER BY id";
    let rows = ch::result_rows(&ch::run(&engine, plan(select, &descriptor)).await.unwrap());
    assert_eq!(rows.len(), 1);
    let expected = vec![
        spacestorage_query::relational::LiteralValue::UInt(1),
        spacestorage_query::relational::LiteralValue::Date(20455),
        spacestorage_query::relational::LiteralValue::String("hello".into()),
        spacestorage_query::relational::LiteralValue::Int(-8),
        spacestorage_query::relational::LiteralValue::Int(-1600),
        spacestorage_query::relational::LiteralValue::Int(-32000),
        spacestorage_query::relational::LiteralValue::Int(-64000),
        spacestorage_query::relational::LiteralValue::UInt(8),
        spacestorage_query::relational::LiteralValue::UInt(1600),
        spacestorage_query::relational::LiteralValue::UInt(32000),
        spacestorage_query::relational::LiteralValue::Float(1.5),
        spacestorage_query::relational::LiteralValue::DateTime(1_767_323_045),
        spacestorage_query::relational::LiteralValue::FixedString(b"abcd".to_vec()),
    ];
    assert_eq!(rows[0], expected);

    // INSERT … SELECT reuses the one scan path and preserves the row.
    ch::run(&engine, plan("INSERT INTO t SELECT * FROM t", &descriptor))
        .await
        .unwrap();
    let rows = ch::result_rows(&ch::run(&engine, plan(select, &descriptor)).await.unwrap());
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0], expected);
    assert_eq!(rows[1], expected);
}

/// T097: a statement splits blocks at `index_granularity`; the durable part has
/// exactly that many granules.
#[tokio::test]
async fn block_split_at_index_granularity() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let (engine, dir) = ch::open_engine().await;
    let create = "CREATE TABLE t (id UInt64) ENGINE = MergeTree() ORDER BY id \
                  SETTINGS index_granularity = 2";
    ch::run(&engine, plan(create, &ch::stub("t"))).await.unwrap();
    let descriptor = engine
        .catalog()
        .lookup("default", Some("default"), "t")
        .unwrap();
    assert_eq!(descriptor.index_granularity, 2);

    let values = "INSERT INTO t VALUES (1), (2), (3), (4), (5)";
    ch::run(&engine, plan(values, &descriptor)).await.unwrap();

    let table_dir = dir
        .path()
        .join("tables")
        .join(descriptor.table_id.to_string());
    let manifest = spacestorage_columnar::manifest::ManifestFile::load(&table_dir)
        .unwrap()
        .expect("the insert flushed a manifest");
    assert_eq!(manifest.parts.len(), 1);
    let part = spacestorage_columnar::part::reader::PartReader::open(
        &table_dir.join(&manifest.parts[0].part_name),
    )
    .unwrap();
    assert_eq!(part.row_count(), 5);
    assert_eq!(part.granule_count(), 3, "five rows at granularity two");
}

/// T097: a column list applies DEFAULTs; a width mismatch is `62` and a missing
/// non-default column is `36`.
#[tokio::test]
async fn column_list_defaults_and_width_mismatch() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let (engine, _dir) = ch::open_engine().await;
    let create = "CREATE TABLE t (id UInt64, s String DEFAULT 'x', n UInt64) \
                  ENGINE = MergeTree() ORDER BY id";
    ch::run(&engine, plan(create, &ch::stub("t"))).await.unwrap();
    let descriptor = engine
        .catalog()
        .lookup("default", Some("default"), "t")
        .unwrap();

    // `n` has no DEFAULT: refused `36` by bind, before anything is durable.
    let error = ch::plan_for("INSERT INTO t (id) VALUES (1)", &descriptor, "default", "default")
        .unwrap_err();
    assert_eq!(error.code, 36, "{error}");

    // Too few VALUES for the named columns is `62`.
    let error = ch::plan_for(
        "INSERT INTO t (id, s, n) VALUES (1, 'a')",
        &descriptor,
        "default",
        "default",
    )
    .unwrap_err();
    assert_eq!(error.code, 62, "{error}");

    ch::run(&engine, plan("INSERT INTO t (id, n) VALUES (1, 2)", &descriptor))
        .await
        .unwrap();
    let rows = ch::result_rows(
        &ch::run(&engine, plan("SELECT id, s, n FROM t", &descriptor))
            .await
            .unwrap(),
    );
    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0][1],
        spacestorage_query::relational::LiteralValue::String("x".into())
    );
}

/// T097: with S3 armed, no ack means no visible row.
#[cfg(feature = "ch-failpoints")]
#[tokio::test]
async fn ack_happens_only_after_group_commit_fdatasync() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let (engine, _dir) = ch::open_engine().await;
    let create = "CREATE TABLE t (id UInt64) ENGINE = MergeTree() ORDER BY id";
    ch::run(&engine, plan(create, &ch::stub("t"))).await.unwrap();
    let descriptor = engine
        .catalog()
        .lookup("default", Some("default"), "t")
        .unwrap();

    // SAFETY: the binary serializes environment access with `SERIAL`.
    unsafe { std::env::set_var("SPACESTORAGE_TEST_FAILPOINT", "s3_after_flush_before_durable") };
    let error = ch::run(&engine, plan("INSERT INTO t VALUES (1)", &descriptor))
        .await
        .unwrap_err();
    unsafe { std::env::remove_var("SPACESTORAGE_TEST_FAILPOINT") };
    assert!(
        format!("{error:?}").to_ascii_lowercase().contains("cancel")
            || format!("{error:?}").contains("clickhouse_code=1000"),
        "{error:?}"
    );

    let rows = ch::result_rows(&ch::run(&engine, plan("SELECT id FROM t", &descriptor)).await.unwrap());
    assert_eq!(rows.len(), 0, "a block that never became durable is invisible");
}

/// T097: a crash between durable and ack replays the row once; retrying the
/// statement duplicates it (the documented at-least-once ack rule).
#[cfg(feature = "ch-failpoints")]
#[tokio::test]
async fn retry_after_a_lost_ack_may_duplicate_and_is_documented() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let config = spacestorage_columnar::engine::ColumnarEngineConfig::default();
    let engine = spacestorage_columnar::engine::ColumnarEngine::open(
        dir.path().to_path_buf(),
        config.clone(),
    )
    .await
    .unwrap();
    let create = "CREATE TABLE t (id UInt64) ENGINE = MergeTree() ORDER BY id";
    ch::run(&engine, plan(create, &ch::stub("t"))).await.unwrap();
    let descriptor = engine
        .catalog()
        .lookup("default", Some("default"), "t")
        .unwrap();

    // SAFETY: the binary serializes environment access with `SERIAL`.
    unsafe { std::env::set_var("SPACESTORAGE_TEST_FAILPOINT", "s4_after_ack_before_memtable") };
    let error = ch::run(&engine, plan("INSERT INTO t VALUES (1)", &descriptor))
        .await
        .unwrap_err();
    unsafe { std::env::remove_var("SPACESTORAGE_TEST_FAILPOINT") };
    assert!(format!("{error:?}").to_ascii_lowercase().contains("cancel") || format!("{error:?}").contains("clickhouse_code=1000"), "{error:?}");

    // Restart: the durable block is replayed into the memtable, then flushed.
    drop(engine);
    let engine = spacestorage_columnar::engine::ColumnarEngine::open(
        dir.path().to_path_buf(),
        config,
    )
    .await
    .unwrap();
    engine.flush("default", Some("default"), "t").await.unwrap();
    let descriptor = engine
        .catalog()
        .lookup("default", Some("default"), "t")
        .unwrap();
    let rows = ch::result_rows(&ch::run(&engine, plan("SELECT id FROM t", &descriptor)).await.unwrap());
    assert_eq!(rows.len(), 1);

    // The client did not see the ack, so it retries; at-least-once permits two.
    ch::run(&engine, plan("INSERT INTO t VALUES (1)", &descriptor))
        .await
        .unwrap();
    let rows = ch::result_rows(&ch::run(&engine, plan("SELECT id FROM t", &descriptor)).await.unwrap());
    assert_eq!(rows.len(), 2, "retry after a lost ack may duplicate");
}

/// T097: the per-table budget refuses `241` before durability; the already
/// acknowledged block is still flushed.
#[tokio::test]
async fn memtable_budget_refuses_241_before_durability() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let mut config = spacestorage_columnar::engine::ColumnarEngineConfig::default();
    config.memtable.max_memtable_blocks = 1;
    let (engine, _dir) = ch::open_engine_with(config).await;
    let create = "CREATE TABLE t (id UInt64) ENGINE = MergeTree() ORDER BY id \
                  SETTINGS index_granularity = 1";
    ch::run(&engine, plan(create, &ch::stub("t"))).await.unwrap();
    let descriptor = engine
        .catalog()
        .lookup("default", Some("default"), "t")
        .unwrap();

    let error = ch::run(&engine, plan("INSERT INTO t VALUES (1), (2)", &descriptor))
        .await
        .unwrap_err();
    assert!(
        format!("{error:?}").contains("clickhouse_code=241"),
        "{error:?}"
    );

    let rows = ch::result_rows(&ch::run(&engine, plan("SELECT id FROM t", &descriptor)).await.unwrap());
    assert_eq!(rows.len(), 1, "only the admitted block is visible");
}
