//! `025` T192 gate: `VIEW` stored query expanding through the one planner with
//! a declared and enforced definer/invoker model (`FR-CH-102/155`).
//!
//! Every view is created by the real front end (parse → bind → lower) and read
//! back through the real engine. Expansion re-parses the stored `SELECT` and
//! binds it against live descriptors — there is no string substitution, no
//! second executor and never a parse-and-ignore of the view name.

#![cfg(feature = "ch-surface")]

mod support;

use support::ch;

use std::sync::Arc;

use spacestorage_columnar::engine::ColumnarEngine;
use spacestorage_columnar::system;
use spacestorage_query::capability::ColumnarResult;
use spacestorage_query::columnar_ir::{
    ColumnDef, ColumnarTableInfo, SystemTable, ViewSecurity, MATERIALIZED_VIEW_ENGINE,
    VIEW_DEFINER_KEY, VIEW_ENGINE, VIEW_QUERY_KEY, VIEW_SECURITY_KEY,
};
use spacestorage_query::relational::LiteralValue;
use spacestorage_types::ValueDomain;

fn id_column() -> ColumnDef {
    ColumnDef {
        name: "id".into(),
        ordinal: 0,
        domain: ValueDomain::Uint64,
        nullable: false,
        default: None,
        comment: None,
        codec: None,
    }
}

/// A hand-built view descriptor, used only for the nesting/cycle binds where
/// creating the chain through `CREATE VIEW` would need 37 live descriptors.
fn view_stub(name: &str, query: &str) -> ColumnarTableInfo {
    let mut info = ch::stub(name);
    info.engine = VIEW_ENGINE.into();
    info.columns = vec![id_column()];
    info.order_by.clear();
    info.primary_key.clear();
    info.settings.clear();
    info.settings
        .insert(VIEW_QUERY_KEY.into(), query.to_string());
    info.settings
        .insert(VIEW_SECURITY_KEY.into(), "invoker".into());
    info.create_query = format!("CREATE VIEW default.{name} SQL SECURITY INVOKER AS {query}");
    info
}

async fn create_table(
    engine: &Arc<ColumnarEngine>,
    sql: &str,
    name: &str,
) -> ColumnarTableInfo {
    let plan = ch::plan_for(sql, &ch::stub(name), "default", "default").unwrap();
    ch::run(engine, plan).await.unwrap();
    engine
        .catalog()
        .lookup("default", Some("default"), name)
        .unwrap()
}

async fn insert(engine: &Arc<ColumnarEngine>, descriptor: &ColumnarTableInfo, sql: &str) {
    let plan = ch::plan_for(sql, descriptor, "default", "default").unwrap();
    ch::run(engine, plan).await.unwrap();
}

/// Bind and run a single-table `SELECT` against the live catalog.
async fn select_catalog(engine: &Arc<ColumnarEngine>, sql: &str) -> ColumnarResult {
    let tables = ch::catalog_tables(engine, "default");
    let resolver = ch::MapResolver::new(&tables);
    let plan = ch::plan_with_resolver(sql, &resolver, "default", "default").unwrap();
    ch::run(engine, plan).await.unwrap()
}

async fn create_view(engine: &Arc<ColumnarEngine>, sql: &str) {
    let tables = ch::catalog_tables(engine, "default");
    let resolver = ch::MapResolver::new(&tables);
    let plan = ch::plan_with_resolver(sql, &resolver, "default", "default").unwrap();
    ch::run(engine, plan).await.unwrap();
}

fn text(row: &[LiteralValue], position: usize) -> &str {
    match row.get(position) {
        Some(LiteralValue::String(value)) => value,
        other => panic!("cell {position} is not a String: {other:?}"),
    }
}

async fn fixture() -> (Arc<ColumnarEngine>, tempfile::TempDir, ColumnarTableInfo) {
    let (engine, dir) = ch::open_engine().await;
    let table = create_table(
        &engine,
        "CREATE TABLE t (id UInt64, s String) ENGINE = MergeTree() ORDER BY id",
        "t",
    )
    .await;
    insert(
        &engine,
        &table,
        "INSERT INTO t VALUES (1, 'a'), (2, 'b'), (3, 'c')",
    )
    .await;
    create_view(&engine, "CREATE VIEW v AS SELECT id, s FROM t WHERE id > 1").await;
    (engine, dir, table)
}

/// T192: a view is a catalog object whose query really executes through the one
/// planner, including a view over a view.
#[tokio::test]
async fn view_expands_through_the_planner_and_nests() {
    let (engine, _dir, _table) = fixture().await;

    let view = engine
        .catalog()
        .lookup("default", Some("default"), "v")
        .unwrap();
    assert_eq!(view.engine, VIEW_ENGINE);
    assert_eq!(
        view.columns
            .iter()
            .map(|column| column.name.as_str())
            .collect::<Vec<_>>(),
        vec!["id", "s"],
        "the view descriptor carries the real output columns"
    );
    assert!(
        view.create_query
            .starts_with("CREATE VIEW default.v SQL SECURITY INVOKER AS "),
        "{}",
        view.create_query
    );
    assert!(
        view.settings
            .get(VIEW_QUERY_KEY)
            .is_some_and(|query| query.to_ascii_lowercase().contains("select")),
        "the stored query must be kept for re-binding"
    );

    let result = select_catalog(&engine, "SELECT id, s FROM v ORDER BY id").await;
    assert_eq!(
        ch::result_rows(&result),
        vec![
            vec![LiteralValue::UInt(2), LiteralValue::String("b".into())],
            vec![LiteralValue::UInt(3), LiteralValue::String("c".into())],
        ],
        "the view must return only the rows its stored filter allows"
    );

    create_view(&engine, "CREATE VIEW v2 AS SELECT id FROM v WHERE id = 3").await;
    let nested = select_catalog(&engine, "SELECT id FROM v2").await;
    assert_eq!(ch::result_rows(&nested), vec![vec![LiteralValue::UInt(3)]]);
}

/// T192: `DESCRIBE`, `SHOW CREATE` and `system.tables` report the view's real
/// columns, `engine = View` and the canonical `AS SELECT` text.
#[tokio::test]
async fn describe_show_create_and_system_tables_report_the_view() {
    let (engine, _dir, _table) = fixture().await;
    let view = engine
        .catalog()
        .lookup("default", Some("default"), "v")
        .unwrap();

    let describe = ch::run(
        &engine,
        ch::plan_for("DESCRIBE v", &view, "default", "default").unwrap(),
    )
    .await
    .unwrap();
    let rows = ch::result_rows(&describe);
    assert_eq!(rows.len(), 2);
    assert_eq!(text(&rows[0], 0), "id");
    assert_eq!(text(&rows[0], 1), "UInt64");
    assert_eq!(text(&rows[1], 0), "s");
    assert_eq!(text(&rows[1], 1), "String");

    let show = ch::run(
        &engine,
        ch::plan_for("SHOW CREATE TABLE v", &view, "default", "default").unwrap(),
    )
    .await
    .unwrap();
    let rows = ch::result_rows(&show);
    assert_eq!(rows.len(), 1);
    let statement = text(&rows[0], 0);
    assert_eq!(statement, view.create_query);
    assert!(
        statement.contains("SQL SECURITY INVOKER"),
        "the deployed security model must be visible: {statement}"
    );
    assert!(
        statement.to_ascii_lowercase().contains("as select"),
        "the canonical AS SELECT text must be visible: {statement}"
    );

    let descriptor = system::descriptor(SystemTable::Tables);
    let system_tables = ch::run(
        &engine,
        ch::plan_for(
            "SELECT name, engine, create_table_query FROM system.tables WHERE name = 'v'",
            &descriptor,
            "default",
            "system",
        )
        .unwrap(),
    )
    .await
    .unwrap();
    let rows = ch::result_rows(&system_tables);
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(text(&rows[0], 0), "v");
    assert_eq!(text(&rows[0], 1), VIEW_ENGINE);
    assert_eq!(text(&rows[0], 2), view.create_query);
}

/// T192: an invoker view reads under the caller's grants. A caller that can see
/// the view but not its base table is refused by name, and another caller's
/// grants are never substituted.
#[tokio::test]
async fn invoker_view_uses_the_callers_grants() {
    let (engine, _dir) = ch::open_engine().await;
    let table = create_table(
        &engine,
        "CREATE TABLE t (id UInt64) ENGINE = MergeTree() ORDER BY id",
        "t",
    )
    .await;
    insert(&engine, &table, "INSERT INTO t VALUES (1), (2)").await;

    let tables = ch::catalog_tables(&engine, "default");
    let creator = ch::MapResolver::new(&tables)
        .with_principal("bob")
        .with_identity("bob")
        .grant("bob", "default", "t");
    let plan = ch::plan_with_resolver(
        "CREATE VIEW v AS SELECT id FROM t",
        &creator,
        "default",
        "default",
    )
    .unwrap();
    ch::run(&engine, plan).await.unwrap();

    let tables = ch::catalog_tables(&engine, "default");

    // Carol may read the view itself but holds no grant on `t`.
    let carol = ch::MapResolver::new(&tables)
        .with_principal("carol")
        .with_identity("carol")
        .grant("carol", "default", "v");
    let error =
        ch::plan_with_resolver("SELECT id FROM v", &carol, "default", "default").unwrap_err();
    assert_eq!(error.code, 497, "{error}");
    assert!(
        error.message.contains("default.t"),
        "the refusal must name the base table: {}",
        error.message
    );

    // The creator can read both, and a third caller with its own grants works.
    let bob = ch::MapResolver::new(&tables)
        .with_principal("bob")
        .with_identity("bob")
        .grant("bob", "default", "v")
        .grant("bob", "default", "t");
    let plan = ch::plan_with_resolver("SELECT id FROM v", &bob, "default", "default").unwrap();
    let result = ch::run(&engine, plan).await.unwrap();
    assert_eq!(
        ch::result_rows(&result),
        vec![vec![LiteralValue::UInt(1)], vec![LiteralValue::UInt(2)]]
    );

    let dave = ch::MapResolver::new(&tables)
        .with_principal("dave")
        .with_identity("dave")
        .grant("dave", "default", "v")
        .grant("dave", "default", "t");
    let plan = ch::plan_with_resolver("SELECT id FROM v", &dave, "default", "default").unwrap();
    ch::run(&engine, plan).await.unwrap();
}

/// T192: a definer view reads under the definer's grants, refuses an absent or
/// revoked definer by name, and still requires the caller to see the view.
#[tokio::test]
async fn definer_view_uses_the_definer_grants_and_refuses_a_revoked_definer() {
    let (engine, _dir) = ch::open_engine().await;
    let table = create_table(
        &engine,
        "CREATE TABLE t (id UInt64) ENGINE = MergeTree() ORDER BY id",
        "t",
    )
    .await;
    insert(&engine, &table, "INSERT INTO t VALUES (7), (8)").await;

    let tables = ch::catalog_tables(&engine, "default");
    let creator = ch::MapResolver::new(&tables)
        .with_principal("bob")
        .with_identity("alice")
        .grant("alice", "default", "v")
        .grant("alice", "default", "t");
    let plan = ch::plan_with_resolver(
        "CREATE VIEW v DEFINER = alice SQL SECURITY DEFINER AS SELECT id FROM t",
        &creator,
        "default",
        "default",
    )
    .unwrap();
    ch::run(&engine, plan).await.unwrap();

    let view = engine
        .catalog()
        .lookup("default", Some("default"), "v")
        .unwrap();
    assert_eq!(view.view_security(), Some(ViewSecurity::Definer("alice".into())));
    assert_eq!(
        view.settings.get(VIEW_DEFINER_KEY).map(String::as_str),
        Some("alice")
    );
    assert!(
        view.create_query.contains("DEFINER = alice SQL SECURITY DEFINER"),
        "{}",
        view.create_query
    );

    let tables = ch::catalog_tables(&engine, "default");

    // Carol may only see the view: the inner read uses alice's grant on `t`.
    let carol = ch::MapResolver::new(&tables)
        .with_principal("carol")
        .with_identity("alice")
        .grant("alice", "default", "v")
        .grant("alice", "default", "t")
        .grant("carol", "default", "v");
    let plan = ch::plan_with_resolver("SELECT id FROM v", &carol, "default", "default").unwrap();
    let result = ch::run(&engine, plan).await.unwrap();
    assert_eq!(
        ch::result_rows(&result),
        vec![vec![LiteralValue::UInt(7)], vec![LiteralValue::UInt(8)]]
    );

    // A caller without a grant on the view itself is refused.
    let dave = ch::MapResolver::new(&tables)
        .with_principal("dave")
        .with_identity("alice")
        .grant("alice", "default", "v")
        .grant("alice", "default", "t");
    let error =
        ch::plan_with_resolver("SELECT id FROM v", &dave, "default", "default").unwrap_err();
    assert_eq!(error.code, 497, "{error}");
    assert!(error.message.contains("default.v"), "{}", error.message);

    // The definer no longer holds the inner grant: refused at query time.
    let revoked = ch::MapResolver::new(&tables)
        .with_principal("carol")
        .with_identity("alice")
        .grant("alice", "default", "v")
        .grant("carol", "default", "v");
    let error =
        ch::plan_with_resolver("SELECT id FROM v", &revoked, "default", "default").unwrap_err();
    assert_eq!(error.code, 497, "{error}");
    assert!(error.message.contains("default.t"), "{}", error.message);

    // The definer identity is gone: refused by name, never trusted.
    let gone = ch::MapResolver::new(&tables)
        .with_principal("carol")
        .with_identity("someone-else")
        .grant("alice", "default", "v")
        .grant("alice", "default", "t")
        .grant("carol", "default", "v");
    let error =
        ch::plan_with_resolver("SELECT id FROM v", &gone, "default", "default").unwrap_err();
    assert_eq!(error.code, 497, "{error}");
    assert!(error.message.contains("alice"), "{}", error.message);

    // Creating a definer view for a principal that does not exist is refused.
    let missing = ch::MapResolver::new(&tables)
        .with_principal("bob")
        .with_identity("alice")
        .grant("alice", "default", "t");
    let error = ch::plan_with_resolver(
        "CREATE VIEW ghost DEFINER = nobody SQL SECURITY DEFINER AS SELECT id FROM t",
        &missing,
        "default",
        "default",
    )
    .unwrap_err();
    assert_eq!(error.code, 497, "{error}");
    assert!(error.message.contains("nobody"), "{}", error.message);
}

/// T192: a view defined in another namespace never leaks into this one, even
/// when the resolver can name it.
#[tokio::test]
async fn view_namespace_boundary_is_refused() {
    let (engine, _dir, _table) = fixture().await;
    let mut tables = ch::catalog_tables(&engine, "default");
    for table in &mut tables {
        if table.name == "v" {
            table.namespace = "other".into();
        }
    }
    let resolver = ch::MapResolver::new(&tables)
        .with_principal("bob")
        .with_identity("bob")
        .grant("bob", "default", "v")
        .grant("bob", "default", "t");
    let error =
        ch::plan_with_resolver("SELECT id FROM v", &resolver, "default", "default").unwrap_err();
    assert_eq!(error.code, 497, "{error}");
    assert!(
        error.message.to_ascii_lowercase().contains("namespace"),
        "{}",
        error.message
    );
}

/// T192: expansion is bounded by `MAX_VIEW_DEPTH` and a cycle is refused by
/// name, never by stack overflow or silent truncation.
#[test]
fn view_nesting_bound_and_cycle_are_refused_by_name() {
    // The recursive binder carries a large per-level frame; the declared
    // maximum depth needs more stack than the test harness's default thread.
    // This does not relax the bound — it gives the bound enough room to be
    // observed, and the refusal path is exercised exactly as in production.
    std::thread::Builder::new()
        .stack_size(32 * 1024 * 1024)
        .spawn(nesting_bound_and_cycle)
        .unwrap()
        .join()
        .unwrap();
}

fn nesting_bound_and_cycle() {
    let name = |prefix: &str, index: usize| format!("{prefix}{index}");
    let chain = |prefix: &str, count: usize| {
        let mut tables = vec![ch::descriptor()];
        for index in 0..count {
            let query = if index + 1 == count {
                "SELECT id FROM default.t".to_string()
            } else {
                format!("SELECT id FROM default.{}", name(prefix, index + 1))
            };
            tables.push(view_stub(&name(prefix, index), &query));
        }
        tables
    };

    // 36 nested expansions are allowed.
    let allowed = chain("ok", spacestorage_chsql::sema::MAX_VIEW_DEPTH);
    let resolver = ch::MapResolver::new(&allowed);
    ch::plan_with_resolver("SELECT id FROM default.ok0", &resolver, "default", "default")
        .expect("36 expanded views must bind");

    // One more level is refused, naming the view that would exceed the bound.
    let denied = chain("deep", spacestorage_chsql::sema::MAX_VIEW_DEPTH + 1);
    let resolver = ch::MapResolver::new(&denied);
    let last = name("deep", spacestorage_chsql::sema::MAX_VIEW_DEPTH);
    let error = ch::plan_with_resolver(
        "SELECT id FROM default.deep0",
        &resolver,
        "default",
        "default",
    )
    .unwrap_err();
    assert_eq!(error.code, 48, "{error}");
    assert!(
        error.message.contains(&last),
        "the refusal must name {last}: {}",
        error.message
    );
    assert!(
        error.message.contains(&spacestorage_chsql::sema::MAX_VIEW_DEPTH.to_string()),
        "the refusal must name the maximum: {}",
        error.message
    );

    // A two-view cycle names both sides instead of recursing.
    let tables = vec![
        ch::descriptor(),
        view_stub("c1", "SELECT id FROM default.c2"),
        view_stub("c2", "SELECT id FROM default.c1"),
    ];
    let resolver = ch::MapResolver::new(&tables);
    let error =
        ch::plan_with_resolver("SELECT id FROM default.c1", &resolver, "default", "default")
            .unwrap_err();
    assert_eq!(error.code, 48, "{error}");
    assert!(
        error.message.contains("default.c1") && error.message.contains("default.c2"),
        "the cycle refusal must name both views: {}",
        error.message
    );
}

/// T192: writing to a view is refused by name; it is never parsed and ignored.
#[tokio::test]
async fn writes_to_a_view_are_refused_by_name() {
    let (engine, _dir, _table) = fixture().await;
    let tables = ch::catalog_tables(&engine, "default");
    let resolver = ch::MapResolver::new(&tables);

    for sql in ["INSERT INTO v VALUES (4, 'd')", "TRUNCATE TABLE v"] {
        let error = ch::plan_with_resolver(sql, &resolver, "default", "default").unwrap_err();
        assert_eq!(error.code, 48, "{sql}: {error}");
        assert!(
            error.message.to_ascii_lowercase().contains("view"),
            "{sql}: {}",
            error.message
        );
        assert!(error.message.contains('v'), "{sql}: {}", error.message);
    }
}

/// T192: `OR REPLACE` keeps the durable identity and swaps the definition;
/// replacing a non-virtual object is refused by name.
#[tokio::test]
async fn create_or_replace_view_reuses_identity_and_swaps_the_definition() {
    let (engine, _dir, _table) = fixture().await;
    let first = engine
        .catalog()
        .lookup("default", Some("default"), "v")
        .unwrap();

    create_view(&engine, "CREATE OR REPLACE VIEW v AS SELECT id FROM t WHERE id > 2").await;
    let second = engine
        .catalog()
        .lookup("default", Some("default"), "v")
        .unwrap();
    assert_eq!(second.table_id, first.table_id, "OR REPLACE keeps the identity");
    assert_eq!(
        second.schema_version,
        first.schema_version + 1,
        "the new definition is a new durable version"
    );
    assert!(
        second.create_query.contains("OR REPLACE VIEW default.v"),
        "{}",
        second.create_query
    );

    let result = select_catalog(&engine, "SELECT id FROM v").await;
    assert_eq!(ch::result_rows(&result), vec![vec![LiteralValue::UInt(3)]]);

    // A plain CREATE over the live view is `57`, not a silent replacement.
    let tables = ch::catalog_tables(&engine, "default");
    let resolver = ch::MapResolver::new(&tables);
    let plan = ch::plan_with_resolver(
        "CREATE VIEW v AS SELECT id FROM t",
        &resolver,
        "default",
        "default",
    )
    .unwrap();
    let error = ch::run(&engine, plan).await.unwrap_err();
    assert!(
        format!("{error:?}").contains("clickhouse_code=57"),
        "{error:?}"
    );

    // OR REPLACE over a normal table is refused by name, never applied.
    let tables = ch::catalog_tables(&engine, "default");
    let resolver = ch::MapResolver::new(&tables);
    let plan = ch::plan_with_resolver(
        "CREATE OR REPLACE VIEW t AS SELECT id FROM t",
        &resolver,
        "default",
        "default",
    )
    .unwrap();
    let error = ch::run(&engine, plan).await.unwrap_err();
    let message = format!("{error:?}").to_ascii_lowercase();
    assert!(message.contains("clickhouse_code=48"), "{error:?}");
    assert!(message.contains("mergetree"), "{error:?}");
}

/// Keep the materialized-view engine constant imported: the view gate proves
/// the two virtual engines stay distinct in the catalog.
#[test]
fn view_and_materialized_view_engines_are_distinct() {
    assert!(!VIEW_ENGINE.eq_ignore_ascii_case(MATERIALIZED_VIEW_ENGINE));
}
