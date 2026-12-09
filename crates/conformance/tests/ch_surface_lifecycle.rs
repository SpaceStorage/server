//! `025` T201 gate: view/dictionary lifecycle on the common catalog and
//! durability path.
//!
//! `DROP VIEW`/`DROP DICTIONARY` validate the live engine, `RENAME VIEW`/
//! `RENAME DICTIONARY` move the same object, and `ALTER TABLE view MODIFY QUERY`
//! replaces the stored query (keeping the security model) as one durable catalog
//! write. Every change survives a restart. A wrong-kind statement is `48` naming
//! what the object actually is; a live materialized view or dictionary that
//! sources a table makes dropping or renaming that table a `48` naming the
//! dependent object instead of leaving it stale.
//!
//! `FR-CH-165/166`.

#![cfg(feature = "ch-surface")]

mod support;

use support::ch;

use std::sync::Arc;

use spacestorage_columnar::engine::ColumnarEngine;
use spacestorage_query::capability::ColumnarResult;
use spacestorage_query::columnar_ir::{
    ColumnarTableInfo, VIEW_DEFINER_KEY, VIEW_SECURITY_KEY,
};
use spacestorage_query::relational::LiteralValue;
use spacestorage_query::ExecError;

async fn create_table(engine: &Arc<ColumnarEngine>, sql: &str, name: &str) -> ColumnarTableInfo {
    let plan = ch::plan_for(sql, &ch::stub(name), "default", "default").unwrap();
    ch::run(engine, plan).await.unwrap();
    live(engine, name)
}

fn live(engine: &Arc<ColumnarEngine>, table: &str) -> ColumnarTableInfo {
    engine
        .catalog()
        .lookup("default", Some("default"), table)
        .unwrap()
}

fn missing_code(engine: &Arc<ColumnarEngine>, table: &str) -> Option<u16> {
    engine
        .catalog()
        .lookup("default", Some("default"), table)
        .err()
        .map(|error| error.code())
}

async fn insert(engine: &Arc<ColumnarEngine>, table: &str, sql: &str) {
    let descriptor = live(engine, table);
    let plan = ch::plan_for(sql, &descriptor, "default", "default").unwrap();
    ch::run(engine, plan).await.unwrap();
}

/// Run a statement with every live catalog entry resolvable, exactly as the
/// handler does for a multi-source/lifecycle statement.
async fn run_all(engine: &Arc<ColumnarEngine>, sql: &str) -> Result<ColumnarResult, ExecError> {
    let tables = ch::catalog_tables(engine, "default");
    let resolver = ch::MapResolver::new(&tables);
    let plan = ch::plan_with_resolver(sql, &resolver, "default", "default").unwrap();
    ch::run(engine, plan).await
}

async fn select_rows(engine: &Arc<ColumnarEngine>, _table: &str, sql: &str) -> Vec<Vec<LiteralValue>> {
    // A view expands at bind time through the resolver, so a `SELECT` from a
    // view must be bound against the live catalog, not against the view
    // descriptor alone.
    let tables = ch::catalog_tables(engine, "default");
    let resolver = ch::MapResolver::new(&tables);
    let plan = ch::plan_with_resolver(sql, &resolver, "default", "default").unwrap();
    ch::result_rows(&ch::run(engine, plan).await.unwrap())
}

fn text(row: &[LiteralValue], position: usize) -> &str {
    match row.get(position) {
        Some(LiteralValue::String(value)) => value,
        other => panic!("cell {position} is not a String: {other:?}"),
    }
}

fn number(row: &[LiteralValue], position: usize) -> u64 {
    match row.get(position) {
        Some(LiteralValue::UInt(value)) => *value,
        other => panic!("cell {position} is not a UInt: {other:?}"),
    }
}

/// `DROP VIEW`/`RENAME VIEW` move the same object and survive a restart.
#[tokio::test]
async fn a_view_drops_and_renames_durably() {
    let dir = tempfile::tempdir().unwrap();
    let engine =
        ColumnarEngine::open(dir.path().to_path_buf(), Default::default())
            .await
            .unwrap();
    create_table(
        &engine,
        "CREATE TABLE base (id UInt64, s String) ENGINE = MergeTree() ORDER BY id",
        "base",
    )
    .await;
    insert(&engine, "base", "INSERT INTO base VALUES (1, 'a'), (2, 'b')").await;
    run_all(&engine, "CREATE VIEW v AS SELECT id FROM base").await.unwrap();
    assert_eq!(
        select_rows(&engine, "v", "SELECT id FROM v ORDER BY id").await,
        vec![vec![LiteralValue::UInt(1)], vec![LiteralValue::UInt(2)]]
    );

    // `RENAME VIEW` moves the object; the old name is gone.
    run_all(&engine, "RENAME VIEW v TO v2").await.unwrap();
    assert_eq!(missing_code(&engine, "v"), Some(60), "the old name is gone");
    assert_eq!(
        select_rows(&engine, "v2", "SELECT id FROM v2 ORDER BY id").await.len(),
        2
    );

    // `DROP VIEW` removes it; `DROP TABLE` still works on a view too.
    run_all(&engine, "RENAME VIEW v2 TO v").await.unwrap();
    run_all(&engine, "DROP VIEW v").await.unwrap();
    assert_eq!(missing_code(&engine, "v"), Some(60));
    // `IF EXISTS` on a missing view succeeds.
    run_all(&engine, "DROP VIEW IF EXISTS v").await.unwrap();

    drop(engine);
    let engine =
        ColumnarEngine::open(dir.path().to_path_buf(), Default::default())
            .await
            .unwrap();
    assert_eq!(missing_code(&engine, "v"), Some(60), "the drop survives a restart");
    assert_eq!(missing_code(&engine, "v2"), Some(60));
    assert!(live(&engine, "base").name == "base", "the base table stays live");
}

/// `DROP DICTIONARY`/`RENAME DICTIONARY` use the same catalog path.
#[tokio::test]
async fn a_dictionary_drops_and_renames_durably() {
    let dir = tempfile::tempdir().unwrap();
    let engine =
        ColumnarEngine::open(dir.path().to_path_buf(), Default::default())
            .await
            .unwrap();
    create_table(
        &engine,
        "CREATE TABLE dsrc (id UInt64, name String) ENGINE = MergeTree() ORDER BY id",
        "dsrc",
    )
    .await;
    insert(&engine, "dsrc", "INSERT INTO dsrc VALUES (1, 'one')").await;
    run_all(
        &engine,
        "CREATE DICTIONARY d (id UInt64, name String DEFAULT 'unknown') \
         PRIMARY KEY id SOURCE(CLICKHOUSE(TABLE 'default.dsrc')) \
         LAYOUT(FLAT()) LIFETIME(1)",
    )
    .await
    .unwrap();
    assert_eq!(live(&engine, "d").engine, "Dictionary");

    // A live dictionary is a hard dependency of its source: dropping or
    // renaming the source names the dictionary instead of leaving it stale.
    for sql in ["DROP TABLE dsrc", "RENAME TABLE dsrc TO dsrc2"] {
        let error = run_all(&engine, sql).await.unwrap_err();
        let message = format!("{error}");
        assert!(
            message.contains("clickhouse_code=48"),
            "{sql} must refuse a dictionary source: {message}"
        );
        assert!(
            message.contains("default.d") && message.contains("Dictionary"),
            "{sql} names the dependent dictionary: {message}"
        );
    }
    assert!(live(&engine, "dsrc").name == "dsrc", "the source is untouched");

    run_all(&engine, "RENAME DICTIONARY d TO d2").await.unwrap();
    assert_eq!(missing_code(&engine, "d"), Some(60));
    assert_eq!(live(&engine, "d2").engine, "Dictionary");

    run_all(&engine, "DROP DICTIONARY d2").await.unwrap();
    assert_eq!(missing_code(&engine, "d2"), Some(60));

    drop(engine);
    let engine =
        ColumnarEngine::open(dir.path().to_path_buf(), Default::default())
            .await
            .unwrap();
    assert_eq!(
        missing_code(&engine, "d2"),
        Some(60),
        "the dictionary drop survives a restart"
    );
}

/// `ALTER TABLE view MODIFY QUERY` replaces the stored query in one catalog
/// write and keeps the view's security model.
#[tokio::test]
async fn alter_view_modify_query_replaces_and_keeps_security() {
    let (engine, _dir) = ch::open_engine().await;
    create_table(
        &engine,
        "CREATE TABLE b (id UInt64, s String) ENGINE = MergeTree() ORDER BY id",
        "b",
    )
    .await;
    insert(&engine, "b", "INSERT INTO b VALUES (1, 'one'), (2, 'two')").await;

    let tables = ch::catalog_tables(&engine, "default");
    let resolver = ch::MapResolver::new(&tables)
        .with_principal("alice")
        .with_identity("alice")
        .grant("alice", "default", "v")
        .grant("alice", "default", "b");
    let plan = ch::plan_with_resolver(
        "CREATE VIEW v DEFINER = alice SQL SECURITY DEFINER AS SELECT id FROM b",
        &resolver,
        "default",
        "default",
    )
    .unwrap();
    ch::run(&engine, plan).await.unwrap();

    let view = live(&engine, "v");
    assert_eq!(
        view.settings.get(VIEW_SECURITY_KEY).map(String::as_str),
        Some("definer")
    );
    assert_eq!(
        view.settings.get(VIEW_DEFINER_KEY).map(String::as_str),
        Some("alice")
    );

    let tables = ch::catalog_tables(&engine, "default");
    let resolver = ch::MapResolver::new(&tables)
        .with_principal("alice")
        .with_identity("alice")
        .grant("alice", "default", "v")
        .grant("alice", "default", "b");
    let plan = ch::plan_with_resolver(
        "ALTER TABLE v MODIFY QUERY SELECT id, s FROM b",
        &resolver,
        "default",
        "default",
    )
    .unwrap();
    ch::run(&engine, plan).await.unwrap();

    let rows = select_rows(&engine, "v", "SELECT id, s FROM v ORDER BY id").await;
    assert_eq!(rows.len(), 2);
    assert_eq!(number(&rows[0], 0), 1);
    assert_eq!(text(&rows[0], 1), "one");
    let view = live(&engine, "v");
    assert_eq!(
        view.settings.get(VIEW_SECURITY_KEY).map(String::as_str),
        Some("definer"),
        "the security model is preserved, not reset to invoker"
    );
    assert_eq!(
        view.settings.get(VIEW_DEFINER_KEY).map(String::as_str),
        Some("alice")
    );
    assert!(view.schema_version > 1, "the replacement is a new version");
}

/// A wrong-kind lifecycle statement is `48` naming the object, and a plain
/// table cannot be altered as a view.
#[tokio::test]
async fn wrong_kind_statements_are_refused_by_name() {
    let (engine, _dir) = ch::open_engine().await;
    create_table(
        &engine,
        "CREATE TABLE plain (id UInt64) ENGINE = MergeTree() ORDER BY id",
        "plain",
    )
    .await;
    run_all(&engine, "CREATE VIEW v AS SELECT id FROM plain").await.unwrap();

    let tables = ch::catalog_tables(&engine, "default");
    let resolver = ch::MapResolver::new(&tables);

    for sql in ["DROP VIEW plain", "RENAME VIEW plain TO plain2"] {
        let error = ch::plan_with_resolver(sql, &resolver, "default", "default").unwrap_err();
        assert_eq!(error.code, 48, "{sql}: {error}");
        assert!(
            error.message.contains("not a view"),
            "{sql} must name the correct kind: {}",
            error.message
        );
    }
    let error =
        ch::plan_with_resolver("DROP DICTIONARY v", &resolver, "default", "default").unwrap_err();
    assert_eq!(error.code, 48, "{error}");
    assert!(error.message.contains("not a dictionary"), "{}", error.message);

    let error = ch::plan_with_resolver(
        "ALTER TABLE plain MODIFY QUERY SELECT id FROM plain",
        &resolver,
        "default",
        "default",
    )
    .unwrap_err();
    assert_eq!(error.code, 48, "{error}");
    assert!(
        error.message.contains("MODIFY QUERY"),
        "{}",
        error.message
    );

    let error = spacestorage_chsql::parse("ALTER DICTIONARY d UPDATE id = 1").unwrap_err();
    assert_eq!(error.code, 48, "{error}");
    assert!(error.message.contains("ALTER DICTIONARY"), "{}", error.message);

    // Nothing above changed the live objects.
    assert!(live(&engine, "plain").name == "plain");
    assert_eq!(missing_code(&engine, "v"), None);
}

/// A live materialized view or dictionary that sources a table refuses a drop
/// or rename of that table by name; dropping the dependent first unblocks it.
#[tokio::test]
async fn a_dependent_object_refuses_drop_and_rename_of_its_source() {
    let (engine, _dir) = ch::open_engine().await;
    create_table(
        &engine,
        "CREATE TABLE src (id UInt64, s String) ENGINE = MergeTree() ORDER BY id",
        "src",
    )
    .await;
    create_table(
        &engine,
        "CREATE TABLE dst (id UInt64) ENGINE = MergeTree() ORDER BY id",
        "dst",
    )
    .await;
    insert(&engine, "src", "INSERT INTO src VALUES (1, 'a')").await;
    run_all(
        &engine,
        "CREATE MATERIALIZED VIEW mv TO dst AS SELECT id FROM src",
    )
    .await
    .unwrap();

    for sql in ["DROP TABLE src", "RENAME TABLE src TO src2"] {
        let error = run_all(&engine, sql).await.unwrap_err();
        let message = format!("{error}");
        assert!(
            message.contains("clickhouse_code=48"),
            "{sql} must refuse a dependent source: {message}"
        );
        assert!(message.contains("mv"), "{sql} names the dependent: {message}");
    }
    assert!(live(&engine, "src").name == "src", "the source is untouched");

    run_all(&engine, "DROP TABLE mv").await.unwrap();
    run_all(&engine, "DROP TABLE src").await.unwrap();
    assert_eq!(missing_code(&engine, "src"), Some(60));
}

/// A normal view stores its query and re-resolves it at read time, so dropping
/// its source is allowed and the next read reports the missing source by name
/// (`60`) instead of serving a stale snapshot. The broken view still drops
/// cleanly, and neither object returns after a restart.
#[tokio::test]
async fn a_view_over_a_dropped_table_is_refused_at_read_time() {
    let dir = tempfile::tempdir().unwrap();
    let engine = ColumnarEngine::open(dir.path().to_path_buf(), Default::default())
        .await
        .unwrap();
    create_table(
        &engine,
        "CREATE TABLE base (id UInt64) ENGINE = MergeTree() ORDER BY id",
        "base",
    )
    .await;
    insert(&engine, "base", "INSERT INTO base VALUES (1)").await;
    run_all(&engine, "CREATE VIEW v AS SELECT id FROM base").await.unwrap();

    run_all(&engine, "DROP TABLE base").await.unwrap();
    assert_eq!(missing_code(&engine, "base"), Some(60));
    assert_eq!(missing_code(&engine, "v"), None, "the view is still catalogued");

    let tables = ch::catalog_tables(&engine, "default");
    let resolver = ch::MapResolver::new(&tables);
    let error = ch::plan_with_resolver("SELECT id FROM v", &resolver, "default", "default")
        .unwrap_err();
    assert_eq!(
        error.code, 60,
        "a view over a dropped table is the ordinary unknown-table error: {error}"
    );
    assert!(
        error.message.contains("base"),
        "the read names the missing source: {error}"
    );

    run_all(&engine, "DROP VIEW v").await.unwrap();
    assert_eq!(missing_code(&engine, "v"), Some(60));

    drop(engine);
    let engine = ColumnarEngine::open(dir.path().to_path_buf(), Default::default())
        .await
        .unwrap();
    assert_eq!(missing_code(&engine, "base"), Some(60));
    assert_eq!(missing_code(&engine, "v"), Some(60));
}
