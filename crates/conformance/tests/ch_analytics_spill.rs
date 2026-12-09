//! `025` T145 gate: external aggregation spill under the memory limit.
//!
//! The query runs through the real engine with a deliberately tiny aggregation
//! budget, so the group table crosses the budget and spills; the result must
//! still be exact and no spill working set may survive.

mod support;

use support::ch;

use spacestorage_columnar::engine::ColumnarEngineConfig;
use spacestorage_query::columnar_ir::ColumnarTableInfo;
use spacestorage_query::relational::{LiteralValue, RelationalPlan};

fn plan(sql: &str, descriptor: &ColumnarTableInfo) -> RelationalPlan {
    ch::plan_for(sql, descriptor, "default", "default").unwrap()
}

async fn create(
    engine: &spacestorage_columnar::engine::ColumnarEngine,
    sql: &str,
) -> ColumnarTableInfo {
    ch::run(engine, plan(sql, &ch::stub("t"))).await.unwrap();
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
    ch::run(engine, plan(sql, descriptor)).await.unwrap();
}

fn spill_leftovers(root: &std::path::Path, prefix: &str) -> Vec<String> {
    let mut found = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                if let Some(name) = path.file_name().and_then(|name| name.to_str()) {
                    if name.starts_with(prefix) {
                        found.push(path.display().to_string());
                    }
                }
                stack.push(path);
            }
        }
    }
    found
}

/// T145: a spilled aggregation is exact and leaves no working set.
#[tokio::test]
async fn aggregation_spills_exact_and_cleans_up() {
    let mut config = ColumnarEngineConfig::default();
    config.sort_max_bytes = 2048;
    let (engine, dir) = ch::open_engine_with(config).await;
    let descriptor = create(
        &engine,
        "CREATE TABLE t (id UInt64, g String, v Int64) ENGINE = MergeTree() ORDER BY id",
    )
    .await;

    let mut sql = String::from("INSERT INTO t VALUES ");
    for row in 0..1200u64 {
        if row > 0 {
            sql.push(',');
        }
        sql.push_str(&format!("({row}, 'g{}', {})", row % 600, row % 17));
    }
    insert(&engine, &descriptor, &sql).await;

    let result = ch::run(
        &engine,
        plan(
            "SELECT g, count(*), sum(v), uniqExact(v) FROM t GROUP BY g ORDER BY g",
            &descriptor,
        ),
    )
    .await
    .unwrap();
    let rows = ch::result_rows(&result);
    assert_eq!(rows.len(), 600, "one row per group");
    let mut expected: Vec<String> = (0..600).map(|index| format!("g{index}")).collect();
    expected.sort();
    for (row, name) in rows.iter().zip(expected) {
        assert_eq!(row[0], LiteralValue::String(name));
        assert_eq!(row[1], LiteralValue::UInt(2));
    }
    assert!(
        spill_leftovers(dir.path(), "agg-spill-").is_empty(),
        "aggregation spill working set survived"
    );
}

/// T145: a global aggregation that spills still returns one exact row.
#[tokio::test]
async fn global_aggregation_spills_and_returns_one_row() {
    let mut config = ColumnarEngineConfig::default();
    config.sort_max_bytes = 64;
    let (engine, dir) = ch::open_engine_with(config).await;
    let descriptor = create(
        &engine,
        "CREATE TABLE t (id UInt64, v Int64) ENGINE = MergeTree() ORDER BY id",
    )
    .await;
    let mut sql = String::from("INSERT INTO t VALUES ");
    for row in 0..300u64 {
        if row > 0 {
            sql.push(',');
        }
        sql.push_str(&format!("({row}, 1)"));
    }
    insert(&engine, &descriptor, &sql).await;

    let result = ch::run(
        &engine,
        plan("SELECT count(*), sum(v) FROM t", &descriptor),
    )
    .await
    .unwrap();
    assert_eq!(
        ch::result_rows(&result),
        vec![vec![LiteralValue::UInt(300), LiteralValue::Int(300)]]
    );
    assert!(
        spill_leftovers(dir.path(), "agg-spill-").is_empty(),
        "aggregation spill working set survived"
    );
}

/// T145: a cancelled aggregation stops with `Cancelled` and leaves no spill
/// working set behind. The per-batch cancellation check in `aggregate::apply`
/// returns through `SpillDir`'s `Drop`, which removes the working directory.
#[tokio::test]
async fn cancelled_aggregation_leaves_no_spill() {
    use spacestorage_query::error::ExecError;

    let mut config = ColumnarEngineConfig::default();
    config.sort_max_bytes = 64;
    let (engine, dir) = ch::open_engine_with(config).await;
    let descriptor = create(
        &engine,
        "CREATE TABLE t (id UInt64, g String, v Int64) ENGINE = MergeTree() ORDER BY id",
    )
    .await;
    let mut sql = String::from("INSERT INTO t VALUES ");
    for row in 0..200u64 {
        if row > 0 {
            sql.push(',');
        }
        sql.push_str(&format!("({row}, 'g{row}', 1)"));
    }
    insert(&engine, &descriptor, &sql).await;

    let cancel = spacestorage_query::CancelToken::new();
    cancel.cancel();
    let error = engine
        .execute_relational(
            "default",
            plan("SELECT g, count(*) FROM t GROUP BY g", &descriptor),
            cancel,
        )
        .await
        .expect_err("a cancelled query must not return rows");
    assert_eq!(error, ExecError::Cancelled, "{error}");
    assert!(
        spill_leftovers(dir.path(), "agg-spill-").is_empty(),
        "cancelled aggregation left a spill working set"
    );
}
