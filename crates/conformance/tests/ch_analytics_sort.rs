//! `025` T146 gate: bounded sort, external runs and the LIMIT window.
//!
//! Every case reads through the engine. The last test lowers the sort budget so
//! the rows cannot fit the scratch and the run/merge path executes.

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

async fn select(
    engine: &spacestorage_columnar::engine::ColumnarEngine,
    descriptor: &ColumnarTableInfo,
    sql: &str,
) -> spacestorage_query::capability::ColumnarResult {
    ch::run(engine, plan(sql, descriptor)).await.unwrap()
}

fn ints(values: &[u64]) -> Vec<LiteralValue> {
    values.iter().copied().map(LiteralValue::UInt).collect()
}

fn spill_leftovers(root: &std::path::Path) -> Vec<String> {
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
                    if name.starts_with("sort-spill-") {
                        found.push(path.display().to_string());
                    }
                }
                stack.push(path);
            }
        }
    }
    found
}

/// T146: `ORDER BY … LIMIT … OFFSET` selects the exact window in both
/// directions.
#[tokio::test]
async fn order_by_limit_and_offset_are_exact() {
    let (engine, _dir) = ch::open_engine().await;
    let descriptor = create(
        &engine,
        "CREATE TABLE t (id UInt64) ENGINE = MergeTree() ORDER BY id",
    )
    .await;
    let mut sql = String::from("INSERT INTO t VALUES ");
    for id in 0..40u64 {
        if id > 0 {
            sql.push(',');
        }
        sql.push_str(&format!("({id})"));
    }
    insert(&engine, &descriptor, &sql).await;

    let result = select(&engine, &descriptor, "SELECT id FROM t ORDER BY id LIMIT 5 OFFSET 3").await;
    assert_eq!(ch::result_rows(&result), ints(&[3, 4, 5, 6, 7]).into_iter().map(|v| vec![v]).collect::<Vec<_>>());

    let result = select(
        &engine,
        &descriptor,
        "SELECT id FROM t ORDER BY id DESC LIMIT 3 OFFSET 2",
    )
    .await;
    assert_eq!(
        ch::result_rows(&result),
        vec![
            vec![LiteralValue::UInt(37)],
            vec![LiteralValue::UInt(36)],
            vec![LiteralValue::UInt(35)],
        ]
    );

    let result = select(&engine, &descriptor, "SELECT id FROM t ORDER BY id LIMIT 5 OFFSET 35").await;
    assert_eq!(
        ch::result_rows(&result),
        vec![
            vec![LiteralValue::UInt(35)],
            vec![LiteralValue::UInt(36)],
            vec![LiteralValue::UInt(37)],
            vec![LiteralValue::UInt(38)],
            vec![LiteralValue::UInt(39)],
        ]
    );
}

/// T146: `LIMIT … WITH TIES` keeps every row tied with the last kept key.
#[tokio::test]
async fn limit_with_ties_keeps_peers() {
    let (engine, _dir) = ch::open_engine().await;
    let descriptor = create(
        &engine,
        "CREATE TABLE t (id UInt64, v UInt64) ENGINE = MergeTree() ORDER BY id",
    )
    .await;
    insert(
        &engine,
        &descriptor,
        "INSERT INTO t VALUES (1, 1), (2, 1), (3, 2), (4, 2), (5, 2), (6, 3)",
    )
    .await;

    let result = select(
        &engine,
        &descriptor,
        "SELECT v FROM t ORDER BY v LIMIT 3 WITH TIES",
    )
    .await;
    assert_eq!(
        ch::result_rows(&result),
        vec![
            vec![LiteralValue::UInt(1)],
            vec![LiteralValue::UInt(1)],
            vec![LiteralValue::UInt(2)],
            vec![LiteralValue::UInt(2)],
            vec![LiteralValue::UInt(2)],
        ]
    );

    let result = select(
        &engine,
        &descriptor,
        "SELECT v FROM t ORDER BY v LIMIT 2 WITH TIES",
    )
    .await;
    assert_eq!(
        ch::result_rows(&result),
        vec![vec![LiteralValue::UInt(1)], vec![LiteralValue::UInt(1)]]
    );
}

/// T146: past the scratch budget the sort spills sorted runs and merges them.
#[tokio::test]
async fn external_sort_spills_runs_and_merges() {
    let mut config = ColumnarEngineConfig::default();
    config.sort_max_bytes = 64;
    let (engine, dir) = ch::open_engine_with(config).await;
    let descriptor = create(
        &engine,
        "CREATE TABLE t (id UInt64) ENGINE = MergeTree() ORDER BY id",
    )
    .await;
    let mut sql = String::from("INSERT INTO t VALUES ");
    for id in (0..800u64).rev() {
        if id != 799 {
            sql.push(',');
        }
        sql.push_str(&format!("({id})"));
    }
    insert(&engine, &descriptor, &sql).await;

    let result = select(
        &engine,
        &descriptor,
        "SELECT id FROM t ORDER BY id DESC LIMIT 5",
    )
    .await;
    assert_eq!(
        ch::result_rows(&result),
        vec![
            vec![LiteralValue::UInt(799)],
            vec![LiteralValue::UInt(798)],
            vec![LiteralValue::UInt(797)],
            vec![LiteralValue::UInt(796)],
            vec![LiteralValue::UInt(795)],
        ]
    );
    assert!(
        spill_leftovers(dir.path()).is_empty(),
        "sort spill working set survived"
    );
}

/// T146: `ORDER BY` over an aggregate output uses the output positions, not the
/// source ordinals.
#[tokio::test]
async fn aggregate_output_sorts_by_position() {
    let (engine, _dir) = ch::open_engine().await;
    let descriptor = create(
        &engine,
        "CREATE TABLE t (id UInt64, g String) ENGINE = MergeTree() ORDER BY id",
    )
    .await;
    insert(
        &engine,
        &descriptor,
        "INSERT INTO t VALUES (1, 'a'), (2, 'b'), (3, 'b'), (4, 'a'), (5, 'a')",
    )
    .await;
    let result = select(
        &engine,
        &descriptor,
        "SELECT g, count(*) AS n FROM t GROUP BY g ORDER BY n DESC, g LIMIT 2",
    )
    .await;
    assert_eq!(
        ch::result_rows(&result),
        vec![
            vec![LiteralValue::String("a".into()), LiteralValue::UInt(3)],
            vec![LiteralValue::String("b".into()), LiteralValue::UInt(2)],
        ]
    );
}
