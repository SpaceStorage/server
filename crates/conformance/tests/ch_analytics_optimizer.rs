//! `025` T153 gate: the optimizer rules live in one place and each rule proves
//! "plan changed, result identical".
//!
//! Plan-level assertions read the real IR the front end produces; the matching
//! execution assertions show the rewritten plan still returns the SQL result.
//! Partition/PK pruning is not a separate rewrite: the pushed scan predicates
//! are the single input `columnar_ir::analyze` derives the prune from, and the
//! test compares the prune of the pushed plan with the prune of the raw plan.

mod support;

use support::ch;

use std::collections::BTreeMap;
use std::sync::Arc;
#[cfg(feature = "ch-analytics")]
use std::sync::RwLock;

use spacestorage_columnar::engine::ColumnarEngine;
#[cfg(feature = "ch-analytics")]
use spacestorage_handler_clickhouse::{execute_sql_async, ClickHouseReply, SessionState};
use spacestorage_query::columnar_ir::{analyze, ColumnarTableInfo, TableSource};
use spacestorage_query::optimizer::{optimize, Rule, ScanStat};
use spacestorage_query::relational::{
    Expr, LimitNode, LiteralValue, RelationalNode, RelationalPlan, SortNode,
};

fn plan(sql: &str, descriptor: &ColumnarTableInfo) -> RelationalPlan {
    ch::plan_for(sql, descriptor, "default", "default").unwrap()
}

#[cfg(feature = "ch-analytics")]
fn session_for(engine: Arc<ColumnarEngine>) -> SessionState {
    let ops: spacestorage_query::capability::SharedColumnarOps = engine;
    let mut session = SessionState::demo_http(Arc::new(RwLock::new(
        spacestorage_types::ContainerCatalog::new(),
    )))
    .with_columnar(ops);
    session.namespace = "default".into();
    session
}

#[cfg(feature = "ch-analytics")]
fn reply_rows(reply: &ClickHouseReply) -> Vec<Vec<LiteralValue>> {
    match reply {
        ClickHouseReply::Columnar { result, .. } => ch::result_rows(result),
        other => panic!("expected a columnar result, got {other:?}"),
    }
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

async fn select(
    engine: &std::sync::Arc<spacestorage_columnar::engine::ColumnarEngine>,
    descriptor: &ColumnarTableInfo,
    sql: &str,
) -> spacestorage_query::capability::ColumnarResult {
    ch::run(engine, plan(sql, descriptor)).await.unwrap()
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

fn scan_table_name(scan: &spacestorage_query::relational::ScanNode) -> String {
    match &scan.source {
        TableSource::User { table, .. } => table.clone(),
        TableSource::System(table) => format!("system.{table:?}"),
    }
}

/// The scan sources in plan order (left to right).
fn scan_sources(node: &RelationalNode, out: &mut Vec<String>) {
    match node {
        RelationalNode::Scan(scan) => out.push(scan_table_name(scan)),
        RelationalNode::Values(_) | RelationalNode::Ddl(_) | RelationalNode::Catalog(_) | RelationalNode::Distributed(_) | RelationalNode::TableFunction(_) => {}
        RelationalNode::Filter(filter) => scan_sources(&filter.input, out),
        RelationalNode::ArrayJoin(join) => scan_sources(&join.input, out),
        RelationalNode::Project(project) => scan_sources(&project.input, out),
        RelationalNode::Sort(sort) => scan_sources(&sort.input, out),
        RelationalNode::Limit(limit) => scan_sources(&limit.input, out),
        RelationalNode::Insert(insert) => scan_sources(&insert.input, out),
        RelationalNode::Explain(explain) => scan_sources(&explain.input, out),
        RelationalNode::Join(join) => {
            scan_sources(&join.left, out);
            scan_sources(&join.right, out);
        }
        RelationalNode::Aggregate(aggregate) => scan_sources(&aggregate.input, out),
        RelationalNode::Window(window) => scan_sources(&window.input, out),
        RelationalNode::SetOp(setop) => {
            for input in &setop.inputs {
                scan_sources(input, out);
            }
        }
    }
}

fn count_sorts(node: &RelationalNode) -> usize {
    match node {
        RelationalNode::Sort(sort) => 1 + count_sorts(&sort.input),
        RelationalNode::Project(project) => count_sorts(&project.input),
        RelationalNode::Filter(filter) => count_sorts(&filter.input),
        RelationalNode::ArrayJoin(join) => count_sorts(&join.input),
        RelationalNode::Limit(limit) => count_sorts(&limit.input),
        RelationalNode::Join(join) => count_sorts(&join.left) + count_sorts(&join.right),
        RelationalNode::Aggregate(aggregate) => count_sorts(&aggregate.input),
        RelationalNode::Window(window) => count_sorts(&window.input),
        RelationalNode::SetOp(setop) => setop.inputs.iter().map(count_sorts).sum(),
        RelationalNode::Explain(explain) => count_sorts(&explain.input),
        RelationalNode::Insert(insert) => count_sorts(&insert.input),
        RelationalNode::Scan(_) | RelationalNode::Values(_) | RelationalNode::Ddl(_) | RelationalNode::Catalog(_) | RelationalNode::Distributed(_) | RelationalNode::TableFunction(_) => 0,
    }
}

/// FR-CH-029/116: constant folding changes the plan, and the folded predicate
/// selects exactly the same rows.
#[tokio::test]
async fn constant_folding_changes_the_plan_and_keeps_the_result() {
    let (engine, _dir, descriptor) = fixture().await;

    let mut optimized = plan("SELECT id FROM t WHERE 2 + 3 = 5 AND id = 2", &descriptor);
    let report = optimize(&mut optimized, &[], &BTreeMap::new());
    assert!(report.contains(Rule::ConstantFolding), "{report:?}");
    assert!(report.contains(Rule::PredicatePushdown), "{report:?}");

    let RelationalNode::Project(project) = &optimized.root else {
        panic!("expected Project, got {:?}", optimized.root);
    };
    let RelationalNode::Scan(scan) = project.input.as_ref() else {
        panic!("expected Scan under Project");
    };
    assert!(
        scan.predicates
            .iter()
            .any(|predicate| matches!(predicate, Expr::Literal(LiteralValue::Bool(true)))),
        "the `2 + 3 = 5` conjunct should fold to true: {:?}",
        scan.predicates
    );

    let folded = select(&engine, &descriptor, "SELECT id FROM t WHERE 2 + 3 = 5 AND id = 2").await;
    let reference = select(&engine, &descriptor, "SELECT id FROM t WHERE id = 2").await;
    assert_eq!(
        ch::result_rows(&folded),
        vec![vec![LiteralValue::UInt(2)]]
    );
    assert_eq!(ch::result_rows(&folded), ch::result_rows(&reference));
}

/// FR-CH-029/113/114/115: predicate pushdown moves the filter into the scan, and
/// the pushed form is exactly the input the prune derives its ranges from.
#[tokio::test]
async fn predicate_pushdown_feeds_the_prune() {
    let (engine, _dir, descriptor) = fixture().await;

    let raw = plan("SELECT id FROM t WHERE id = 2", &descriptor);
    let mut optimized = raw.clone();
    let report = optimize(&mut optimized, &[], &BTreeMap::new());
    assert!(report.contains(Rule::PredicatePushdown), "{report:?}");
    assert!(
        !matches!(optimized.root, RelationalNode::Filter(_)),
        "the Filter should be gone: {:?}",
        optimized.root
    );

    let raw_prune = analyze(&raw, &descriptor).unwrap();
    let pushed_prune = analyze(&optimized, &descriptor).unwrap();
    assert_eq!(
        pushed_prune.partitions, raw_prune.partitions,
        "pushed predicates must not change partition pruning"
    );
    assert_eq!(
        pushed_prune.key_ranges, raw_prune.key_ranges,
        "pushed predicates are the same PK/granule input"
    );
    assert!(
        !pushed_prune.key_ranges.is_empty(),
        "`id = 2` must produce a PK range"
    );

    assert_eq!(
        ch::result_rows(&select(&engine, &descriptor, "SELECT id FROM t WHERE id = 2").await),
        vec![vec![LiteralValue::UInt(2)]]
    );
}

/// FR-CH-114: partition pruning is visible on a real partitioned table, and the
/// pushed predicate drives it.
#[tokio::test]
async fn partition_pruning_is_derived_from_the_pushed_predicate() {
    let (engine, _dir) = ch::open_engine().await;
    let descriptor = create(
        &engine,
        "CREATE TABLE p (d Date, v Int64) ENGINE = MergeTree() PARTITION BY toYYYYMM(d) ORDER BY d",
        "p",
    )
    .await;
    insert(
        &engine,
        &descriptor,
        "INSERT INTO p VALUES ('2026-01-15', 1), ('2026-02-20', 2)",
    )
    .await;

    let raw = plan("SELECT v FROM p WHERE d = '2026-01-15'", &descriptor);
    let mut optimized = raw.clone();
    let report = optimize(&mut optimized, &[], &BTreeMap::new());
    assert!(report.contains(Rule::PredicatePushdown), "{report:?}");

    let pushed_prune = analyze(&optimized, &descriptor).unwrap();
    assert!(pushed_prune.partition_pruned, "{pushed_prune:?}");
    assert_eq!(pushed_prune.partitions, vec!["202601".to_string()]);
    assert_eq!(
        pushed_prune.partitions,
        analyze(&raw, &descriptor).unwrap().partitions
    );

    let result = select(&engine, &descriptor, "SELECT v FROM p WHERE d = '2026-01-15'").await;
    assert_eq!(ch::result_rows(&result), vec![vec![LiteralValue::Int(1)]]);
    assert_eq!(result.counters.parts_read, 1, "only one month is read");
}

/// FR-CH-029: projection pruning narrows the scan to the columns the plan uses.
#[tokio::test]
async fn projection_pruning_narrows_the_scan() {
    let (engine, _dir, descriptor) = fixture().await;

    let mut plan = plan("SELECT id FROM t", &descriptor);
    // A plan that reads every column for a projection that needs one: exactly
    // the shape the rule must fix.
    let RelationalNode::Project(project) = &mut plan.root else {
        panic!("expected Project, got {:?}", plan.root);
    };
    let RelationalNode::Scan(scan) = project.input.as_mut() else {
        panic!("expected Scan under Project");
    };
    assert!(!scan.projection.is_empty());
    scan.projection.clear();

    let report = optimize(&mut plan, &[], &BTreeMap::new());
    assert!(report.contains(Rule::ProjectionPruning), "{report:?}");

    let RelationalNode::Project(project) = &plan.root else {
        panic!("expected Project");
    };
    let RelationalNode::Scan(scan) = project.input.as_ref() else {
        panic!("expected Scan");
    };
    assert_eq!(
        scan.projection.iter().map(|c| c.ordinal).collect::<Vec<_>>(),
        vec![0]
    );

    assert_eq!(
        ch::result_rows(&select(&engine, &descriptor, "SELECT id FROM t").await),
        vec![
            vec![LiteralValue::UInt(1)],
            vec![LiteralValue::UInt(2)],
            vec![LiteralValue::UInt(3)],
        ]
    );
}

/// FR-CH-029: limit pushdown folds a `Limit` directly over a `Sort` into the
/// sort's own top-N window.
#[tokio::test]
async fn limit_pushdown_folds_the_limit_into_the_sort() {
    let (engine, _dir, descriptor) = fixture().await;

    let mut plan = plan("SELECT id FROM t ORDER BY id", &descriptor);
    let inner = plan.root;
    plan.root = RelationalNode::Limit(LimitNode {
        input: Box::new(inner),
        limit: 2,
        offset: 0,
    });

    let report = optimize(&mut plan, &[], &BTreeMap::new());
    assert!(report.contains(Rule::LimitPushdown), "{report:?}");
    let RelationalNode::Sort(sort) = &plan.root else {
        panic!("the Limit should fold into the Sort: {:?}", plan.root);
    };
    assert_eq!(sort.limit, Some(2));

    let result = select(&engine, &descriptor, "SELECT id FROM t ORDER BY id LIMIT 2").await;
    assert_eq!(
        ch::result_rows(&result),
        vec![
            vec![LiteralValue::UInt(1)],
            vec![LiteralValue::UInt(2)],
        ]
    );
}

/// FR-CH-029: two adjacent sorts on the same keys collapse to one.
#[tokio::test]
async fn redundant_sort_elimination_keeps_one_sort() {
    let (engine, _dir, descriptor) = fixture().await;

    let mut plan = plan("SELECT id FROM t ORDER BY id", &descriptor);
    let RelationalNode::Sort(sort) = &mut plan.root else {
        panic!("expected Sort, got {:?}", plan.root);
    };
    let input = sort.input.clone();
    sort.input = Box::new(RelationalNode::Sort(SortNode {
        input,
        keys: sort.keys.clone(),
        limit: None,
        offset: 0,
        with_ties: false,
    }));
    assert_eq!(count_sorts(&plan.root), 2);

    let report = optimize(&mut plan, &[], &BTreeMap::new());
    assert!(report.contains(Rule::RedundantSort), "{report:?}");
    assert_eq!(count_sorts(&plan.root), 1);

    assert_eq!(
        ch::result_rows(&select(&engine, &descriptor, "SELECT id FROM t ORDER BY id").await),
        vec![
            vec![LiteralValue::UInt(1)],
            vec![LiteralValue::UInt(2)],
            vec![LiteralValue::UInt(3)],
        ]
    );
}

/// FR-CH-031: the three-way cross join is reordered smallest-first, and the
/// rewritten plan returns exactly the same rows.
#[tokio::test]
async fn join_reorder_picks_the_smallest_source_first() {
    let (engine, _dir) = ch::open_engine().await;
    let ta = create(
        &engine,
        "CREATE TABLE ta (a UInt64) ENGINE = MergeTree() ORDER BY a",
        "ta",
    )
    .await;
    let tb = create(
        &engine,
        "CREATE TABLE tb (b UInt64) ENGINE = MergeTree() ORDER BY b",
        "tb",
    )
    .await;
    let tc = create(
        &engine,
        "CREATE TABLE tc (c UInt64) ENGINE = MergeTree() ORDER BY c",
        "tc",
    )
    .await;
    insert(&engine, &ta, "INSERT INTO ta VALUES (0), (1)").await;
    insert(&engine, &tb, "INSERT INTO tb VALUES (0), (1), (2), (3), (4)").await;
    insert(
        &engine,
        &tc,
        "INSERT INTO tc VALUES (0), (1), (2), (3), (4), (5), (6), (7), (8)",
    )
    .await;

    // Largest source first, so a smallest-first reorder is observable.
    let sql = "SELECT a, b, c FROM tc CROSS JOIN tb CROSS JOIN ta";
    let tables = [ta.clone(), tb.clone(), tc.clone()];
    let mut plan = ch::plan_for_tables(sql, &tables, "default", "default").unwrap();
    let stats = vec![
        ScanStat {
            source: ta.source.clone(),
            rows: 2,
            width: 1,
        },
        ScanStat {
            source: tb.source.clone(),
            rows: 5,
            width: 1,
        },
        ScanStat {
            source: tc.source.clone(),
            rows: 9,
            width: 1,
        },
    ];

    let mut before = Vec::new();
    scan_sources(&plan.root, &mut before);
    assert_eq!(before.first().map(String::as_str), Some("tc"));

    let report = optimize(&mut plan, &stats, &BTreeMap::new());
    assert!(report.contains(Rule::JoinReorder), "{report:?}");
    let mut after = Vec::new();
    scan_sources(&plan.root, &mut after);
    assert_eq!(after.first().map(String::as_str), Some("ta"), "{after:?}");

    // Execute both shapes (the engine optimizes again from the plan settings).
    let reordered = ch::run(&engine, plan).await.unwrap();
    let mut disabled = ch::plan_for_tables(sql, &tables, "default", "default").unwrap();
    disabled
        .settings
        .insert("spacestorage_optimize_join_order".into(), "0".into());
    let plain = ch::run(&engine, disabled).await.unwrap();

    assert_eq!(reordered.rows, 90, "2 × 5 × 9 rows");
    // A cross join has no intrinsic row order, so compare the row sets.
    let as_set = |result: &spacestorage_query::capability::ColumnarResult| {
        ch::result_rows(result)
            .into_iter()
            .map(|row| format!("{row:?}"))
            .collect::<std::collections::BTreeSet<_>>()
    };
    assert_eq!(as_set(&reordered), as_set(&plain));

    // Every `(a, b, c)` triple appears exactly once.
    let mut triples = std::collections::BTreeSet::new();
    for row in ch::result_rows(&reordered) {
        triples.insert(format!("{row:?}"));
    }
    assert_eq!(triples.len(), 90, "the cross join lost or duplicated rows");
}

/// FR-CH-031: the disable setting keeps the declared order and the same rows.
#[tokio::test]
async fn join_reorder_can_be_disabled() {
    let (engine, _dir) = ch::open_engine().await;
    let ta = create(
        &engine,
        "CREATE TABLE ta (a UInt64) ENGINE = MergeTree() ORDER BY a",
        "ta",
    )
    .await;
    let tb = create(
        &engine,
        "CREATE TABLE tb (b UInt64) ENGINE = MergeTree() ORDER BY b",
        "tb",
    )
    .await;
    insert(&engine, &ta, "INSERT INTO ta VALUES (0), (1)").await;
    insert(&engine, &tb, "INSERT INTO tb VALUES (0), (1), (2)").await;

    let sql =
        "SELECT a, b FROM tb CROSS JOIN ta SETTINGS spacestorage_optimize_join_order = 0";
    let tables = [ta.clone(), tb.clone()];
    let mut plan = ch::plan_for_tables(sql, &tables, "default", "default").unwrap();
    let settings = plan.settings.clone();
    assert_eq!(
        settings
            .get("spacestorage_optimize_join_order")
            .map(String::as_str),
        Some("0"),
        "the SQL SETTINGS clause reaches the plan: {settings:?}"
    );
    let stats = vec![
        ScanStat {
            source: ta.source.clone(),
            rows: 2,
            width: 1,
        },
        ScanStat {
            source: tb.source.clone(),
            rows: 3,
            width: 1,
        },
    ];

    let report = optimize(&mut plan, &stats, &settings);
    assert!(!report.contains(Rule::JoinReorder), "{report:?}");

    let mut order = Vec::new();
    scan_sources(&plan.root, &mut order);
    assert_eq!(order.first().map(String::as_str), Some("tb"), "{order:?}");

    let result = ch::run(&engine, plan).await.unwrap();
    assert_eq!(result.rows, 6, "3 × 2 rows");
}

/// T261/FR-CH-031/FR-CH-019: the join-order switch is a real documented setting.
/// `SET` accepts `0`/`1`, `system.settings` exposes it with its type/default, and
/// an unknown value is `36` from either `SET` or `SELECT … SETTINGS`.
///
/// The real handler entry point is compiled only with `ch-analytics` (see
/// `ch_core`/`ch-analytics` in `Cargo.toml`), so this row is gated like the
/// other handler-driven analytics binaries; the plan-level rules above stay
/// runnable without the feature.
#[cfg(feature = "ch-analytics")]
#[tokio::test]
async fn join_order_setting_is_reachable_from_sql_and_system_settings() {
    let (engine, _dir) = ch::open_engine().await;
    let mut session = session_for(Arc::clone(&engine));
    match execute_sql_async(
        &mut session,
        "CREATE TABLE tset (x UInt64) ENGINE = MergeTree() ORDER BY x",
    )
    .await
    {
        ClickHouseReply::Ok => {}
        other => panic!("create: {other:?}"),
    }
    match execute_sql_async(&mut session, "INSERT INTO tset VALUES (1)").await {
        ClickHouseReply::Ok => {}
        other => panic!("insert: {other:?}"),
    }
    match execute_sql_async(&mut session, "SET spacestorage_optimize_join_order = 0").await {
        ClickHouseReply::Ok => {}
        other => panic!("SET must accept 0, got {other:?}"),
    }

    let visible = reply_rows(
        &execute_sql_async(
            &mut session,
            "SELECT name, value, type, default FROM system.settings \
             WHERE name = 'spacestorage_optimize_join_order'",
        )
        .await,
    );
    assert_eq!(visible.len(), 1, "{visible:?}");
    let row = &visible[0];
    assert_eq!(row[0], LiteralValue::String("spacestorage_optimize_join_order".into()));
    assert_eq!(row[1], LiteralValue::String("0".into()), "SET value is visible");
    assert_eq!(row[2], LiteralValue::String("UInt8".into()));
    assert_eq!(row[3], LiteralValue::String("1".into()));

    match execute_sql_async(&mut session, "SET spacestorage_optimize_join_order = 2").await {
        ClickHouseReply::Exception(exception) => {
            assert_eq!(exception.code, 36, "{exception:?}");
            assert!(
                exception.message.contains("spacestorage_optimize_join_order"),
                "{exception:?}"
            );
        }
        other => panic!("SET must refuse 2, got {other:?}"),
    }
    match execute_sql_async(
        &mut session,
        "SELECT x FROM tset SETTINGS spacestorage_optimize_join_order = 2",
    )
    .await
    {
        ClickHouseReply::Exception(exception) => assert_eq!(exception.code, 36, "{exception:?}"),
        other => panic!("SELECT … SETTINGS must refuse 2, got {other:?}"),
    }
}

/// The reorder rule is deterministic for equal costs: the same stats produce the
/// same plan twice.
#[test]
fn join_reorder_is_deterministic_for_equal_costs() {
    let tables = [
        ch::stub("ta"),
        ch::stub("tb"),
        ch::stub("tc"),
    ];
    let sql = "SELECT a, b, c FROM ta CROSS JOIN tb CROSS JOIN tc";
    let tables: Vec<ColumnarTableInfo> = tables
        .into_iter()
        .enumerate()
        .map(|(index, mut descriptor)| {
            descriptor.columns = vec![spacestorage_query::columnar_ir::ColumnDef {
                name: ["a", "b", "c"][index].into(),
                ordinal: 0,
                domain: spacestorage_types::ValueDomain::Uint64,
                nullable: false,
                default: None,
                comment: None,
                codec: None,
            }];
            descriptor.order_by = vec![["a", "b", "c"][index].to_string()];
            descriptor
        })
        .collect();
    let stats = vec![
        ScanStat {
            source: tables[0].source.clone(),
            rows: 4,
            width: 1,
        },
        ScanStat {
            source: tables[1].source.clone(),
            rows: 4,
            width: 1,
        },
        ScanStat {
            source: tables[2].source.clone(),
            rows: 4,
            width: 1,
        },
    ];

    let mut first = ch::plan_for_tables(sql, &tables, "default", "default").unwrap();
    let mut second = first.clone();
    optimize(&mut first, &stats, &BTreeMap::new());
    optimize(&mut second, &stats, &BTreeMap::new());
    assert_eq!(first.root, second.root);
}

/// The rules are idempotent: a second pass over an optimized plan reports no
/// further projection change.
#[test]
fn optimizer_is_idempotent_on_an_optimized_plan() {
    let descriptor = ch::stub("t");
    let mut plan = ch::plan_for("SELECT id FROM t", &descriptor, "default", "default").unwrap();
    optimize(&mut plan, &[], &BTreeMap::new());
    let again = optimize(&mut plan, &[], &BTreeMap::new());
    assert!(!again.contains(Rule::ProjectionPruning), "{again:?}");
}

fn find_scan<'a>(
    node: &'a RelationalNode,
    table: &str,
) -> Option<&'a spacestorage_query::relational::ScanNode> {
    match node {
        RelationalNode::Scan(scan) if scan_table_name(scan) == table => Some(scan),
        RelationalNode::Scan(_)
        | RelationalNode::Values(_)
        | RelationalNode::Ddl(_)
        | RelationalNode::Catalog(_)
        | RelationalNode::Distributed(_)
        | RelationalNode::TableFunction(_) => None,
        RelationalNode::Filter(filter) => find_scan(&filter.input, table),
        RelationalNode::ArrayJoin(join) => find_scan(&join.input, table),
        RelationalNode::Project(project) => find_scan(&project.input, table),
        RelationalNode::Sort(sort) => find_scan(&sort.input, table),
        RelationalNode::Limit(limit) => find_scan(&limit.input, table),
        RelationalNode::Insert(insert) => find_scan(&insert.input, table),
        RelationalNode::Explain(explain) => find_scan(&explain.input, table),
        RelationalNode::Join(join) => {
            find_scan(&join.left, table).or_else(|| find_scan(&join.right, table))
        }
        RelationalNode::Aggregate(aggregate) => find_scan(&aggregate.input, table),
        RelationalNode::Window(window) => find_scan(&window.input, table),
        RelationalNode::SetOp(setop) => setop
            .inputs
            .iter()
            .find_map(|input| find_scan(input, table)),
    }
}

fn has_filter(node: &RelationalNode) -> bool {
    match node {
        RelationalNode::Filter(_) => true,
        RelationalNode::Project(project) => has_filter(&project.input),
        RelationalNode::Sort(sort) => has_filter(&sort.input),
        RelationalNode::Limit(limit) => has_filter(&limit.input),
        RelationalNode::Insert(insert) => has_filter(&insert.input),
        RelationalNode::Explain(explain) => has_filter(&explain.input),
        RelationalNode::Join(join) => has_filter(&join.left) || has_filter(&join.right),
        _ => false,
    }
}

/// T263/FR-CH-113: a conjunct that references only the left input of an inner
/// join moves into that input's scan with its join-output ordinal unchanged.
#[tokio::test]
async fn inner_join_filter_pushes_into_one_input() {
    let (engine, _dir) = ch::open_engine().await;
    let ta = create(
        &engine,
        "CREATE TABLE ta (a UInt64) ENGINE = MergeTree() ORDER BY a",
        "ta",
    )
    .await;
    let tb = create(
        &engine,
        "CREATE TABLE tb (b UInt64, c Int64) ENGINE = MergeTree() ORDER BY b",
        "tb",
    )
    .await;
    insert(&engine, &ta, "INSERT INTO ta VALUES (0), (1), (2)").await;
    insert(&engine, &tb, "INSERT INTO tb VALUES (0, 10), (1, 20), (2, 30)").await;

    let sql = "SELECT a FROM ta INNER JOIN tb ON ta.a = tb.b WHERE ta.a >= 1";
    let tables = [ta.clone(), tb.clone()];
    let mut plan = ch::plan_for_tables(sql, &tables, "default", "default").unwrap();
    let stats = vec![
        ScanStat {
            source: ta.source.clone(),
            rows: 3,
            width: 1,
        },
        ScanStat {
            source: tb.source.clone(),
            rows: 3,
            width: 2,
        },
    ];
    let report = optimize(&mut plan, &stats, &BTreeMap::new());
    assert!(report.contains(Rule::PredicatePushdown), "{report:?}");

    let scan = find_scan(&plan.root, "ta").expect("ta scan");
    let pushed = scan
        .predicates
        .iter()
        .find(|predicate| {
            matches!(
                predicate,
                Expr::Binary {
                    op: spacestorage_query::relational::BinaryOp::GtEq,
                    left,
                    ..
                } if matches!(left.as_ref(), Expr::Column(column) if column.ordinal == 0)
            )
        })
        .unwrap_or_else(|| panic!("left scan must gain the pushed conjunct: {:?}", scan.predicates));
    let _ = pushed;
    assert!(
        !has_filter(&plan.root),
        "the only conjunct was pushed, so no Filter remains: {:?}",
        plan.root
    );

    let result = ch::run(&engine, plan).await.unwrap();
    let expected = select(&engine, &ta, "SELECT a FROM ta WHERE a >= 1").await;
    assert_eq!(ch::result_rows(&result), ch::result_rows(&expected));
    assert_eq!(ch::result_rows(&result).len(), 2);
}

/// T263/FR-CH-113: the right side of a `LEFT JOIN` is null-extended, so a
/// conjunct over it must stay above the join; pushing it would resurrect
/// unmatched left rows and change the result.
#[tokio::test]
async fn outer_join_filter_stays_above_the_null_extending_side() {
    let (engine, _dir) = ch::open_engine().await;
    let ta = create(
        &engine,
        "CREATE TABLE ta (a UInt64) ENGINE = MergeTree() ORDER BY a",
        "ta",
    )
    .await;
    let tb = create(
        &engine,
        "CREATE TABLE tb (b UInt64, c Int64) ENGINE = MergeTree() ORDER BY b",
        "tb",
    )
    .await;
    insert(&engine, &ta, "INSERT INTO ta VALUES (0), (1), (2)").await;
    insert(&engine, &tb, "INSERT INTO tb VALUES (0, 10), (1, -1), (2, 30)").await;

    let sql = "SELECT a, c FROM ta LEFT JOIN tb ON ta.a = tb.b WHERE tb.c > 0";
    let tables = [ta.clone(), tb.clone()];
    let mut plan = ch::plan_for_tables(sql, &tables, "default", "default").unwrap();
    let stats = vec![
        ScanStat {
            source: ta.source.clone(),
            rows: 3,
            width: 1,
        },
        ScanStat {
            source: tb.source.clone(),
            rows: 3,
            width: 2,
        },
    ];
    let _report = optimize(&mut plan, &stats, &BTreeMap::new());

    let right = find_scan(&plan.root, "tb").expect("tb scan");
    assert!(
        right.predicates.is_empty(),
        "a right-side conjunct under LEFT JOIN must not reach the scan: {:?}",
        right.predicates
    );
    assert!(
        has_filter(&plan.root),
        "the null-extension filter stays above the join: {:?}",
        plan.root
    );

    let result = ch::run(&engine, plan).await.unwrap();
    assert_eq!(
        ch::result_rows(&result),
        vec![
            vec![LiteralValue::UInt(0), LiteralValue::Int(10)],
            vec![LiteralValue::UInt(2), LiteralValue::Int(30)],
        ],
        "the filtered outer join must not resurrect the unmatched a = 1 row"
    );
}
