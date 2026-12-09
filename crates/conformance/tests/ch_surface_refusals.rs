//! `025` T202 gate: after the wave additions, every `system.*` table with no
//! backing state still refuses by name.
//!
//! `system.zookeeper` never gains a synthesized ZooKeeper view, an unimplemented
//! table is `48 system_table` naming itself, and an unknown name is `60`. A
//! table that lost its backing state (the table was dropped) contributes no row
//! instead of a placeholder.
//!
//! `FR-CH-140/221`.

#![cfg(feature = "ch-surface")]

mod support;

use support::ch;

use std::collections::BTreeSet;
use std::sync::Arc;

use spacestorage_columnar::engine::ColumnarEngine;
use spacestorage_columnar::system;
use spacestorage_query::columnar_ir::ColumnarTableInfo;

/// Every `system.*` name this wave deliberately does not build. None of them has
/// backing state, so none may resolve to an empty success.
const REFUSED_BY_NAME: [&str; 15] = [
    "zookeeper",
    "disks",
    "storage_policies",
    "users",
    "roles",
    "grants",
    "quotas",
    "quota_usage",
    "settings_profiles",
    "row_policies",
    "errors",
    "stack_trace",
    "text_log",
    "trace_log",
    "filesystem_cache",
];

#[test]
fn every_table_with_no_backing_state_refuses_by_name() {
    for name in REFUSED_BY_NAME {
        let error = system::resolve(name)
            .err()
            .unwrap_or_else(|| panic!("system.{name} must not resolve"));
        assert_eq!(error.code(), 48, "system.{name}: {error}");
        let text = format!("{error}");
        assert!(
            text.contains(&format!("system.{name}")),
            "system.{name} refusal does not name the table: {text}"
        );
        assert!(
            !text.contains("synthes"),
            "system.{name} must refuse, never synthesize: {text}"
        );
    }
}

#[test]
fn an_unknown_system_name_is_60_not_an_empty_success() {
    let error = system::resolve("no_such_system_table").unwrap_err();
    assert_eq!(error.code(), 60, "{error}");
    assert!(format!("{error}").contains("system.no_such_system_table"));
}

/// The tables the wave built are the only ones that resolve, and each descriptor
/// is the one `system_name` reports. A name that resolves must have real content
/// builders; there is no path that returns an empty descriptor.
#[test]
fn every_built_system_table_has_a_descriptor_and_no_duplicates() {
    let built = [
        "tables",
        "columns",
        "parts",
        "merges",
        "settings",
        "query_log",
        "part_log",
        "processes",
        "mutations",
        "functions",
        "replicas",
        "replication_queue",
        "clusters",
        "distributed_ddl_queue",
        "dictionaries",
        "view_refreshes",
        "databases",
        "parts_columns",
        "data_skipping_indices",
        "metrics",
        "events",
        "asynchronous_metrics",
        "projections",
    ];
    let mut seen = BTreeSet::new();
    for name in built {
        let table = system::resolve(name).unwrap_or_else(|error| panic!("system.{name}: {error}"));
        assert_eq!(system::system_name(table), name, "descriptor/name mismatch");
        assert!(
            seen.insert(name),
            "system.{name} is reachable through two names"
        );
        let descriptor: ColumnarTableInfo = system::descriptor(table);
        assert_eq!(descriptor.database, "system");
        assert_eq!(descriptor.name, name);
        assert!(
            !descriptor.columns.is_empty(),
            "system.{name} has no columns"
        );
        assert_eq!(
            descriptor.source,
            spacestorage_query::columnar_ir::TableSource::System(table),
            "system.{name} is not a System source"
        );
    }
    // The refused set and the built set are disjoint: a name cannot be both.
    for name in REFUSED_BY_NAME {
        assert!(
            !seen.contains(name),
            "system.{name} is both built and refused"
        );
    }
}

/// A direct `SELECT` on a refused system table fails with the documented code
/// through the engine, not only through the resolver helper.
#[tokio::test]
async fn a_refused_system_table_fails_the_real_statement_path() {
    for name in ["zookeeper", "disks", "storage_policies"] {
        let error = engine_lookup(name).await.unwrap_err();
        let text = format!("{error}");
        assert!(
            text.contains("clickhouse_code=48"),
            "system.{name} must be 48: {text}"
        );
        assert!(
            text.contains(&format!("system.{name}")),
            "system.{name} must be named: {text}"
        );
    }
    let error = engine_lookup("no_such_system_table").await.unwrap_err();
    assert!(
        format!("{error}").contains("clickhouse_code=60"),
        "an unknown system table is 60: {error}"
    );
}

/// A dropped table leaves no `system.parts_columns`, `system.tables` or
/// `system.databases` row behind: state, not a placeholder, drives the surface.
#[tokio::test]
async fn a_table_with_no_backing_state_has_no_row() {
    let (engine, _dir) = ch::open_engine().await;
    create(
        &engine,
        "CREATE TABLE gone (id UInt64) ENGINE = MergeTree() ORDER BY id",
        "gone",
    )
    .await;
    insert(&engine, "gone", "INSERT INTO gone VALUES (1)").await;
    assert_eq!(count_rows(&engine, "SELECT column FROM system.parts_columns").await, 1);

    let drop = ch::plan_for("DROP TABLE gone", &ch::stub("gone"), "default", "default").unwrap();
    ch::run(&engine, drop).await.unwrap();

    assert_eq!(count_rows(&engine, "SELECT name FROM system.tables").await, 0);
    assert_eq!(
        count_rows(&engine, "SELECT column FROM system.parts_columns").await,
        0,
        "a dropped table leaves no column row"
    );
    assert_eq!(
        count_rows(&engine, "SELECT name FROM system.databases").await,
        0,
        "no table, no database row"
    );
}

async fn engine_lookup(name: &str) -> Result<ColumnarTableInfo, spacestorage_query::ExecError> {
    use spacestorage_query::capability::ColumnarCatalog;
    let (engine, _dir) = ch::open_engine().await;
    let engine: Arc<ColumnarEngine> = engine;
    engine.table_info("default", Some("system"), name)
}

async fn create(engine: &Arc<ColumnarEngine>, sql: &str, name: &str) {
    let plan = ch::plan_for(sql, &ch::stub(name), "default", "default").unwrap();
    ch::run(engine, plan).await.unwrap();
}

async fn insert(engine: &Arc<ColumnarEngine>, table: &str, sql: &str) {
    let descriptor = engine
        .catalog()
        .lookup("default", Some("default"), table)
        .unwrap();
    let plan = ch::plan_for(sql, &descriptor, "default", "default").unwrap();
    ch::run(engine, plan).await.unwrap();
}

async fn count_rows(engine: &Arc<ColumnarEngine>, sql: &str) -> usize {
    let table = match sql.split("system.").nth(1) {
        Some(name) => system::resolve(name.trim()).unwrap(),
        None => panic!("not a system query: {sql}"),
    };
    let descriptor = system::descriptor(table);
    let plan = ch::plan_for(sql, &descriptor, "default", "system").unwrap();
    let result = ch::run(engine, plan).await.unwrap();
    ch::result_rows(&result).len()
}

/// A built table's row set is produced by `build`, so a resolve that had no
/// builder would panic here rather than return an empty `RowSet`.
#[test]
fn every_built_table_has_a_real_row_set() {
    for name in [
        "databases",
        "parts_columns",
        "data_skipping_indices",
        "metrics",
        "events",
        "asynchronous_metrics",
    ] {
        let table = system::resolve(name).unwrap();
        let rows = system::build(&system::SystemInput::default(), table);
        let _ = rows.rows;
    }
}
