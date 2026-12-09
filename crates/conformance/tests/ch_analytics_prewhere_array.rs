//! `025` T151 gate: `PREWHERE` executes before `WHERE`, and `[LEFT] ARRAY JOIN`
//! expands array rows between the two.

mod support;

use support::ch;

use spacestorage_query::columnar_ir::ColumnarTableInfo;
use spacestorage_query::relational::{LiteralValue, RelationalNode, RelationalPlan};
use spacestorage_types::ValueDomain;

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

async fn array_fixture() -> (
    std::sync::Arc<spacestorage_columnar::engine::ColumnarEngine>,
    tempfile::TempDir,
    ColumnarTableInfo,
) {
    let (engine, dir) = ch::open_engine().await;
    let descriptor = create(
        &engine,
        "CREATE TABLE t (id UInt64, a Array(UInt64), b Array(String)) \
         ENGINE = MergeTree() ORDER BY id",
    )
    .await;
    insert(
        &engine,
        &descriptor,
        "INSERT INTO t VALUES (1, [10, 20], ['x', 'y']), (2, [], []), (3, [30], ['z'])",
    )
    .await;
    (engine, dir, descriptor)
}

/// T151: PREWHERE is a separate filter node below WHERE, and both restrict the
/// rows exactly once.
#[tokio::test]
async fn prewhere_runs_before_where() {
    let (engine, _dir) = ch::open_engine().await;
    let descriptor = create(
        &engine,
        "CREATE TABLE t (id UInt64, v UInt64) ENGINE = MergeTree() ORDER BY id",
    )
    .await;
    insert(
        &engine,
        &descriptor,
        "INSERT INTO t VALUES (1, 1), (2, 2), (3, 3), (4, 4), (5, 5)",
    )
    .await;

    let query = "SELECT id FROM t PREWHERE v > 1 WHERE v < 4 ORDER BY id";
    let plan = plan(query, &descriptor);
    let mut filters = 0usize;
    fn count_filters(node: &RelationalNode, filters: &mut usize) {
        match node {
            RelationalNode::Filter(filter) => {
                *filters += 1;
                count_filters(&filter.input, filters);
            }
            RelationalNode::Project(project) => count_filters(&project.input, filters),
            RelationalNode::Sort(sort) => count_filters(&sort.input, filters),
            RelationalNode::Limit(limit) => count_filters(&limit.input, filters),
            RelationalNode::ArrayJoin(join) => count_filters(&join.input, filters),
            _ => {}
        }
    }
    count_filters(&plan.root, &mut filters);
    assert_eq!(filters, 2, "PREWHERE and WHERE are two filters");

    let result = ch::run(&engine, plan).await.unwrap();
    assert_eq!(
        ch::result_rows(&result),
        vec![vec![LiteralValue::UInt(2)], vec![LiteralValue::UInt(3)]]
    );
}

/// T151: PREWHERE alone is accepted and filters the scan.
#[tokio::test]
async fn prewhere_alone_filters() {
    let (engine, _dir) = ch::open_engine().await;
    let descriptor = create(
        &engine,
        "CREATE TABLE t (id UInt64, v UInt64) ENGINE = MergeTree() ORDER BY id",
    )
    .await;
    insert(
        &engine,
        &descriptor,
        "INSERT INTO t VALUES (1, 1), (2, 2), (3, 3)",
    )
    .await;
    let result = ch::run(
        &engine,
        plan("SELECT id FROM t PREWHERE v >= 2", &descriptor),
    )
    .await
    .unwrap();
    assert_eq!(
        ch::result_rows(&result),
        vec![vec![LiteralValue::UInt(2)], vec![LiteralValue::UInt(3)]]
    );
}

/// T151/FR-CH-121: an inner `ARRAY JOIN` emits one row per element and drops
/// rows whose array is empty. The joined column itself becomes the element
/// domain in the output schema.
#[tokio::test]
async fn inner_array_join_expands_each_element() {
    let (engine, _dir, descriptor) = array_fixture().await;
    let result = ch::run(
        &engine,
        plan(
            "SELECT id, a FROM t ARRAY JOIN a ORDER BY id, a",
            &descriptor,
        ),
    )
    .await
    .unwrap();
    assert_eq!(
        ch::result_rows(&result),
        vec![
            vec![LiteralValue::UInt(1), LiteralValue::UInt(10)],
            vec![LiteralValue::UInt(1), LiteralValue::UInt(20)],
            vec![LiteralValue::UInt(3), LiteralValue::UInt(30)],
        ]
    );
    let columns = ch::result_columns(&result);
    assert_eq!(columns[1].1.base_domain(), &ValueDomain::Uint64);
    assert_eq!(columns[1].0, "a");
}

/// T151: an alias joins the element under a new name while the original
/// column keeps its own element value.
#[tokio::test]
async fn array_join_alias_is_in_scope() {
    let (engine, _dir, descriptor) = array_fixture().await;
    let result = ch::run(
        &engine,
        plan(
            "SELECT id, a, e FROM t ARRAY JOIN a AS e ORDER BY id, e",
            &descriptor,
        ),
    )
    .await
    .unwrap();
    assert_eq!(
        ch::result_rows(&result),
        vec![
            vec![
                LiteralValue::UInt(1),
                LiteralValue::UInt(10),
                LiteralValue::UInt(10),
            ],
            vec![
                LiteralValue::UInt(1),
                LiteralValue::UInt(20),
                LiteralValue::UInt(20),
            ],
            vec![
                LiteralValue::UInt(3),
                LiteralValue::UInt(30),
                LiteralValue::UInt(30),
            ],
        ]
    );
    let columns = ch::result_columns(&result);
    assert_eq!(columns[2].0, "e");
    assert_eq!(columns[2].1.base_domain(), &ValueDomain::Uint64);
}

/// T151: `LEFT ARRAY JOIN` keeps exactly one row of element defaults for an
/// empty array instead of dropping the row.
#[tokio::test]
async fn left_array_join_keeps_one_default_row() {
    let (engine, _dir, descriptor) = array_fixture().await;
    let result = ch::run(
        &engine,
        plan(
            "SELECT id, a FROM t LEFT ARRAY JOIN a ORDER BY id, a",
            &descriptor,
        ),
    )
    .await
    .unwrap();
    assert_eq!(
        ch::result_rows(&result),
        vec![
            vec![LiteralValue::UInt(1), LiteralValue::UInt(10)],
            vec![LiteralValue::UInt(1), LiteralValue::UInt(20)],
            vec![LiteralValue::UInt(2), LiteralValue::UInt(0)],
            vec![LiteralValue::UInt(3), LiteralValue::UInt(30)],
        ]
    );
}

/// T151: several arrays join in lockstep to the longest array; a shorter array
/// contributes the element default for the extra rows.
#[tokio::test]
async fn multiple_arrays_join_to_the_longest() {
    let (engine, _dir, descriptor) = array_fixture().await;
    insert(
        &engine,
        &descriptor,
        "INSERT INTO t VALUES (4, [40, 41, 42], ['p'])",
    )
    .await;
    let result = ch::run(
        &engine,
        plan(
            "SELECT id, a, b FROM t ARRAY JOIN a, b WHERE id = 4 ORDER BY a",
            &descriptor,
        ),
    )
    .await
    .unwrap();
    assert_eq!(
        ch::result_rows(&result),
        vec![
            vec![
                LiteralValue::UInt(4),
                LiteralValue::UInt(40),
                LiteralValue::String("p".into()),
            ],
            vec![
                LiteralValue::UInt(4),
                LiteralValue::UInt(41),
                LiteralValue::String(String::new()),
            ],
            vec![
                LiteralValue::UInt(4),
                LiteralValue::UInt(42),
                LiteralValue::String(String::new()),
            ],
        ]
    );
}

/// T151: `PREWHERE` runs below `ARRAY JOIN` and `WHERE` above it, so a row
/// removed by `PREWHERE` contributes no elements and `WHERE` sees element
/// values.
#[tokio::test]
async fn prewhere_runs_before_array_join_and_where_after() {
    let (engine, _dir, descriptor) = array_fixture().await;
    let query = "SELECT id, a FROM t ARRAY JOIN a PREWHERE id > 1 WHERE a >= 30 \
                 ORDER BY a";
    let plan = plan(query, &descriptor);

    // The plan shape is Sort -> Project -> Filter(WHERE) -> ArrayJoin ->
    // Filter(PREWHERE) -> Scan.
    let RelationalNode::Sort(sort) = &plan.root else {
        panic!("expected Sort, got {:?}", plan.root);
    };
    let RelationalNode::Project(project) = sort.input.as_ref() else {
        panic!("expected Project, got {:?}", sort.input);
    };
    let RelationalNode::Filter(where_filter) = project.input.as_ref() else {
        panic!(
            "expected WHERE filter above ArrayJoin, got {:?}",
            project.input
        );
    };
    let RelationalNode::ArrayJoin(join) = where_filter.input.as_ref() else {
        panic!(
            "expected ArrayJoin under WHERE, got {:?}",
            where_filter.input
        );
    };
    let RelationalNode::Filter(prewhere) = join.input.as_ref() else {
        panic!("expected PREWHERE under ArrayJoin, got {:?}", join.input);
    };
    let RelationalNode::Scan(_) = prewhere.input.as_ref() else {
        panic!("expected Scan under PREWHERE, got {:?}", prewhere.input);
    };

    let result = ch::run(&engine, plan).await.unwrap();
    assert_eq!(
        ch::result_rows(&result),
        vec![vec![LiteralValue::UInt(3), LiteralValue::UInt(30)]]
    );
}

/// T151: an `ARRAY JOIN` over a non-array expression is refused by name with
/// `36` at bind time, never silently treated as a scalar.
#[test]
fn array_join_needs_an_array() {
    let error = ch::assert_refusal(
        "SELECT id FROM t ARRAY JOIN id",
        36,
        "ARRAY JOIN needs an Array",
    );
    assert_eq!(error.name, "BAD_ARGUMENTS");
}
