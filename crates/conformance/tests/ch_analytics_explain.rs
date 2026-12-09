//! `025` T154 gate: `EXPLAIN AST|SYNTAX|PLAN|PIPELINE|ESTIMATE`.
//!
//! `PLAN`/`PIPELINE`/`ESTIMATE` are rendered from the same optimized tree the
//! executor ran plus the real counters; `AST`/`SYNTAX` are the front-end
//! renderings and never execute the inner query. An unexecutable statement
//! refuses before any of them produce text.

mod support;

use support::ch;

use spacestorage_query::capability::ColumnarResult;
use spacestorage_query::columnar_ir::ColumnarTableInfo;
use spacestorage_query::relational::{LiteralValue, RelationalPlan};

fn plan(sql: &str, descriptor: &ColumnarTableInfo) -> RelationalPlan {
    ch::plan_for(sql, descriptor, "default", "default").unwrap()
}

async fn create(
    engine: &std::sync::Arc<spacestorage_columnar::engine::ColumnarEngine>,
    sql: &str,
    name: &str,
) -> ColumnarTableInfo {
    ch::run(engine, plan(sql, &ch::stub(name))).await.unwrap();
    engine
        .catalog()
        .lookup("default", Some("default"), name)
        .unwrap()
}

async fn insert(
    engine: &std::sync::Arc<spacestorage_columnar::engine::ColumnarEngine>,
    descriptor: &ColumnarTableInfo,
    sql: &str,
) {
    ch::run(engine, plan(sql, descriptor)).await.unwrap();
}

async fn explain(
    engine: &std::sync::Arc<spacestorage_columnar::engine::ColumnarEngine>,
    descriptor: &ColumnarTableInfo,
    sql: &str,
) -> (String, ColumnarResult) {
    let result = ch::run(engine, plan(sql, descriptor)).await.unwrap();
    let text = match &ch::result_rows(&result)[0][0] {
        LiteralValue::String(text) => text.clone(),
        other => panic!("EXPLAIN returned {other:?}"),
    };
    (text, result)
}

async fn fixture() -> (
    std::sync::Arc<spacestorage_columnar::engine::ColumnarEngine>,
    tempfile::TempDir,
    ColumnarTableInfo,
) {
    let (engine, dir) = ch::open_engine().await;
    let descriptor = create(
        &engine,
        "CREATE TABLE t (id UInt64, g String, v Int64) ENGINE = MergeTree() ORDER BY id",
        "t",
    )
    .await;
    insert(
        &engine,
        &descriptor,
        "INSERT INTO t VALUES (1, 'a', 10), (2, 'a', 10), (3, 'b', 4)",
    )
    .await;
    (engine, dir, descriptor)
}

/// T154/FR-CH-018/033: `PLAN` describes the executed optimized plan and carries
/// the real profile.
#[tokio::test]
async fn explain_plan_describes_the_executed_plan() {
    let (engine, _dir, descriptor) = fixture().await;
    let (text, _) = explain(
        &engine,
        &descriptor,
        "EXPLAIN PLAN SELECT id FROM t WHERE v > 5 ORDER BY id",
    )
    .await;

    assert!(text.starts_with("EXPLAIN PLAN\n"), "{text}");
    assert!(text.contains("Sort keys=1"), "{text}");
    assert!(text.contains("Scan[default.t]"), "{text}");
    // The optimizer pushed `v > 5` into the scan, so no `Filter` survives.
    assert!(text.contains("predicates=1"), "{text}");
    assert!(!text.contains("Filter\n"), "{text}");
    // Real profile: the filtered query read one part and returned two rows.
    assert!(text.contains("profile: parts=1"), "{text}");
    assert!(text.contains("rows=2"), "{text}");
}

/// T154: a bare `EXPLAIN` is `PLAN`.
#[tokio::test]
async fn bare_explain_is_plan() {
    let (engine, _dir, descriptor) = fixture().await;
    let (text, _) = explain(&engine, &descriptor, "EXPLAIN SELECT id FROM t").await;
    assert!(text.starts_with("EXPLAIN PLAN\n"), "{text}");
}

/// T154/FR-CH-018: `AST` and `SYNTAX` render the front end and read no data.
#[tokio::test]
async fn explain_ast_and_syntax_do_not_execute() {
    let (engine, _dir, descriptor) = fixture().await;

    let (ast, ast_result) = explain(
        &engine,
        &descriptor,
        "EXPLAIN AST SELECT id FROM t WHERE v > 5",
    )
    .await;
    // The AST text is the front-end tree of the inner statement, not a plan.
    assert!(ast.contains("Select"), "{ast}");
    assert!(ast.contains("Projection"), "{ast}");
    assert!(ast.contains("Where"), "{ast}");
    assert!(!ast.contains("profile:"), "AST must not carry a profile: {ast}");
    assert_eq!(ast_result.counters.parts_read, 0, "AST executes nothing");

    let (syntax, syntax_result) = explain(
        &engine,
        &descriptor,
        "EXPLAIN SYNTAX SELECT id FROM t WHERE v > 5 ORDER BY id",
    )
    .await;
    // The SYNTAX text is the canonical re-rendering of the inner statement.
    assert!(
        syntax.contains("SELECT id FROM t WHERE (v > 5) ORDER BY id"),
        "{syntax}"
    );
    assert_eq!(syntax_result.counters.parts_read, 0);
}

/// T154/FR-CH-033: `PIPELINE` lists the executed stages with the real profile.
#[tokio::test]
async fn explain_pipeline_lists_the_stages() {
    let (engine, _dir, descriptor) = fixture().await;
    let (text, _) = explain(
        &engine,
        &descriptor,
        "EXPLAIN PIPELINE SELECT id FROM t WHERE v > 5 ORDER BY id",
    )
    .await;

    assert!(text.starts_with("EXPLAIN PIPELINE\n"), "{text}");
    assert!(text.contains("Sort"), "{text}");
    assert!(text.contains("Project"), "{text}");
    assert!(text.contains("Read"), "{text}");
    assert!(text.contains("profile: parts=1"), "{text}");
    assert!(text.contains("rows=2"), "{text}");
}

/// T154: `ESTIMATE` reports the executed cardinality and read counters.
#[tokio::test]
async fn explain_estimate_reports_the_executed_counters() {
    let (engine, _dir, descriptor) = fixture().await;
    let (text, _) = explain(
        &engine,
        &descriptor,
        "EXPLAIN ESTIMATE SELECT id FROM t WHERE v > 5",
    )
    .await;

    assert!(text.starts_with("EXPLAIN ESTIMATE\n"), "{text}");
    assert!(text.contains("rows=2"), "{text}");
    assert!(text.contains("parts=1"), "{text}");
    assert!(text.contains("granules="), "{text}");
    assert!(text.contains("bytes="), "{text}");
}

/// T154: an unexecutable statement refuses exactly like the plain statement, so
/// `EXPLAIN` cannot leak a half-built plan.
#[test]
fn explain_refuses_an_unexecutable_statement_the_same_way() {
    let explain = ch::plan_for(
        "EXPLAIN PLAN SELECT missing FROM t",
        &ch::stub("t"),
        "default",
        "default",
    )
    .expect_err("a missing column must refuse");
    let plain = ch::plan_for("SELECT missing FROM t", &ch::stub("t"), "default", "default")
        .expect_err("a missing column must refuse");

    assert_eq!(explain.code, plain.code);
    assert_eq!(explain.name, plain.name);
    assert_eq!(explain.code, spacestorage_chsql::refusal::UNKNOWN_IDENTIFIER);
}

/// T154: `EXPLAIN PLAN` of a DDL describes the plan without executing it, so a
/// table is never created as a side effect.
#[tokio::test]
async fn explain_ddl_does_not_execute() {
    let (engine, _dir) = ch::open_engine().await;
    let descriptor = ch::stub("t2");
    let sql = "EXPLAIN PLAN CREATE TABLE t2 (id UInt64) ENGINE = MergeTree() ORDER BY id";
    let (text, result) = explain(&engine, &descriptor, sql).await;

    assert!(text.starts_with("EXPLAIN PLAN\n"), "{text}");
    assert!(text.contains("Ddl Create"), "{text}");
    assert!(
        text.contains("profile: parts=0 granules=0 rows=0"),
        "{text}"
    );
    assert!(
        !engine
            .catalog()
            .contains("default", Some("default"), "t2"),
        "EXPLAIN must not create the table"
    );
    assert_eq!(result.counters.parts_read, 0);
}
