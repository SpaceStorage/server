//! `025` T158a gate: atomic catalog DDL (`RENAME TABLE`, `EXCHANGE TABLES`).
//!
//! A rename is one durable `KIND_RENAME_TABLES` record plus one catalog write:
//! the tables keep their `table_id`, their parts are never rewritten, and the
//! new names are what a restart restores. A target name that already belongs to
//! another table refuses with `57 TABLE_ALREADY_EXISTS` before anything changes.

#![cfg(feature = "ch-analytics")]

mod support;

use support::ch;

use std::path::Path;
use std::sync::{Arc, RwLock};

use spacestorage_columnar::engine::{ColumnarEngine, ColumnarEngineConfig};
use spacestorage_columnar::logs::PART_TYPE_REMOVE;
use spacestorage_handler_clickhouse::{execute_sql_async, ClickHouseReply, SessionState, WireException};
use spacestorage_query::relational::LiteralValue;
use spacestorage_types::ContainerCatalog;

fn session_for(engine: Arc<ColumnarEngine>) -> SessionState {
    let ops: spacestorage_query::capability::SharedColumnarOps = engine;
    let mut session =
        SessionState::demo_http(Arc::new(RwLock::new(ContainerCatalog::new()))).with_columnar(ops);
    session.namespace = "default".into();
    session
}

async fn ok(session: &mut SessionState, sql: &str) {
    match execute_sql_async(session, sql).await {
        ClickHouseReply::Ok => {}
        other => panic!("{sql}: expected Ok, got {other:?}"),
    }
}

fn rows(reply: &ClickHouseReply) -> Vec<Vec<LiteralValue>> {
    match reply {
        ClickHouseReply::Columnar { result, .. } => ch::result_rows(result),
        other => panic!("expected a columnar result, got {other:?}"),
    }
}

async fn select_rows(session: &mut SessionState, sql: &str) -> Vec<Vec<LiteralValue>> {
    rows(&execute_sql_async(session, sql).await)
}

fn exception(reply: &ClickHouseReply) -> WireException {
    match reply {
        ClickHouseReply::Exception(exception) => exception.clone(),
        other => panic!("expected an exception, got {other:?}"),
    }
}

async fn open_at(root: &Path) -> Arc<ColumnarEngine> {
    ColumnarEngine::open(root.to_path_buf(), ColumnarEngineConfig::default())
        .await
        .unwrap_or_else(|error| panic!("reopen {}: {error}", root.display()))
}

async fn part_names(session: &mut SessionState, table: &str) -> Vec<String> {
    select_rows(
        session,
        &format!("SELECT part_name FROM system.parts WHERE table = '{table}' ORDER BY part_name"),
    )
    .await
    .into_iter()
    .map(|row| match &row[0] {
        LiteralValue::String(name) => name.clone(),
        other => panic!("part_name is not a string: {other:?}"),
    })
    .collect()
}

/// T158a: `RENAME TABLE` moves a live table to a new name in one catalog write,
/// keeps its parts untouched, and the new name is what a restart restores.
#[tokio::test]
async fn rename_table_is_one_catalog_swap_and_survives_restart() {
    let (engine, dir) = ch::open_engine().await;
    let mut session = session_for(Arc::clone(&engine));
    ok(
        &mut session,
        "CREATE TABLE a (id UInt64, v Int64) ENGINE = MergeTree() ORDER BY id",
    )
    .await;
    ok(&mut session, "INSERT INTO a VALUES (1, 10), (2, 20)").await;
    let before = part_names(&mut session, "a").await;
    assert!(!before.is_empty(), "the insert must publish a part");

    ok(&mut session, "RENAME TABLE a TO b").await;

    // The data is reachable only under the new name, with the same part files.
    assert_eq!(
        select_rows(&mut session, "SELECT id, v FROM b ORDER BY id").await,
        vec![
            vec![LiteralValue::UInt(1), LiteralValue::Int(10)],
            vec![LiteralValue::UInt(2), LiteralValue::Int(20)],
        ]
    );
    assert_eq!(
        part_names(&mut session, "b").await,
        before,
        "a rename must not rewrite parts"
    );
    assert!(
        part_names(&mut session, "a").await.is_empty(),
        "the old name has no parts"
    );
    assert_eq!(
        select_rows(&mut session, "SELECT count() FROM system.tables WHERE name = 'a'").await[0][0],
        LiteralValue::UInt(0)
    );

    drop(session);
    drop(engine);
    let engine = open_at(dir.path()).await;
    let mut session = session_for(engine);
    assert_eq!(
        select_rows(&mut session, "SELECT id, v FROM b ORDER BY id").await,
        vec![
            vec![LiteralValue::UInt(1), LiteralValue::Int(10)],
            vec![LiteralValue::UInt(2), LiteralValue::Int(20)],
        ],
        "the durable rename must survive a restart"
    );
    assert_eq!(
        select_rows(&mut session, "SELECT count() FROM system.tables WHERE name = 'a'").await[0][0],
        LiteralValue::UInt(0)
    );
    assert_eq!(
        select_rows(&mut session, "SELECT count() FROM system.tables WHERE name = 'b'").await[0][0],
        LiteralValue::UInt(1)
    );
}

/// T158a: the pairs of one `RENAME TABLE` apply in order, so a chain moves the
/// right table to each name.
#[tokio::test]
async fn rename_table_chain_applies_each_pair_in_order() {
    let (engine, _dir) = ch::open_engine().await;
    let mut session = session_for(engine);
    ok(
        &mut session,
        "CREATE TABLE a (id UInt64, tag String) ENGINE = MergeTree() ORDER BY id",
    )
    .await;
    ok(
        &mut session,
        "CREATE TABLE b (id UInt64, tag String) ENGINE = MergeTree() ORDER BY id",
    )
    .await;
    ok(&mut session, "INSERT INTO a VALUES (1, 'a')").await;
    ok(&mut session, "INSERT INTO b VALUES (2, 'b')").await;

    ok(&mut session, "RENAME TABLE a TO b, b TO c").await;

    // `a` took `b`'s name; `b` took `c`.
    assert_eq!(
        select_rows(&mut session, "SELECT id, tag FROM b").await,
        vec![
            vec![LiteralValue::UInt(1), LiteralValue::String("a".into())],
        ]
    );
    assert_eq!(
        select_rows(&mut session, "SELECT id, tag FROM c").await,
        vec![
            vec![LiteralValue::UInt(2), LiteralValue::String("b".into())],
        ]
    );
    assert_eq!(
        select_rows(&mut session, "SELECT count() FROM system.tables WHERE name = 'a'").await[0][0],
        LiteralValue::UInt(0)
    );
}

/// T158a: renaming onto a name that belongs to a different table refuses `57`
/// and leaves both tables exactly as they were.
#[tokio::test]
async fn rename_onto_an_occupied_name_refuses_57_and_leaves_both_tables_intact() {
    let (engine, _dir) = ch::open_engine().await;
    let mut session = session_for(engine);
    ok(
        &mut session,
        "CREATE TABLE a (id UInt64) ENGINE = MergeTree() ORDER BY id",
    )
    .await;
    ok(
        &mut session,
        "CREATE TABLE b (id UInt64) ENGINE = MergeTree() ORDER BY id",
    )
    .await;
    ok(&mut session, "INSERT INTO a VALUES (1)").await;
    ok(&mut session, "INSERT INTO b VALUES (2)").await;

    let failure = exception(&execute_sql_async(&mut session, "RENAME TABLE a TO b").await);
    assert_eq!(failure.code, 57, "{failure:?}");
    assert_eq!(failure.name, "TABLE_ALREADY_EXISTS", "{failure:?}");
    assert!(
        failure.message.contains('b'),
        "the refusal must name the occupied table: {:?}",
        failure.message
    );

    // Nothing changed: both names still answer with their own rows.
    assert_eq!(
        select_rows(&mut session, "SELECT id FROM a").await,
        vec![vec![LiteralValue::UInt(1)]]
    );
    assert_eq!(
        select_rows(&mut session, "SELECT id FROM b").await,
        vec![vec![LiteralValue::UInt(2)]]
    );
}

/// T158a: `EXCHANGE TABLES` swaps both names in one write and keeps each
/// table's identity, so a restart restores the swapped names.
#[tokio::test]
async fn exchange_tables_swaps_names_and_survives_restart() {
    let (engine, dir) = ch::open_engine().await;
    let mut session = session_for(Arc::clone(&engine));
    ok(
        &mut session,
        "CREATE TABLE a (id UInt64, tag String) ENGINE = MergeTree() ORDER BY id",
    )
    .await;
    ok(
        &mut session,
        "CREATE TABLE b (id UInt64, tag String) ENGINE = MergeTree() ORDER BY id",
    )
    .await;
    ok(&mut session, "INSERT INTO a VALUES (1, 'a'), (3, 'a')").await;
    ok(&mut session, "INSERT INTO b VALUES (2, 'b')").await;
    let parts_a = part_names(&mut session, "a").await;

    ok(&mut session, "EXCHANGE TABLES a AND b").await;

    assert_eq!(
        select_rows(&mut session, "SELECT id, tag FROM a ORDER BY id").await,
        vec![vec![LiteralValue::UInt(2), LiteralValue::String("b".into())]]
    );
    assert_eq!(
        select_rows(&mut session, "SELECT id, tag FROM b ORDER BY id").await,
        vec![
            vec![LiteralValue::UInt(1), LiteralValue::String("a".into())],
            vec![LiteralValue::UInt(3), LiteralValue::String("a".into())],
        ]
    );
    assert_eq!(
        part_names(&mut session, "b").await,
        parts_a,
        "an exchange must not rewrite the parts it swaps"
    );

    drop(session);
    drop(engine);
    let engine = open_at(dir.path()).await;
    let mut session = session_for(engine);
    assert_eq!(
        select_rows(&mut session, "SELECT id, tag FROM a ORDER BY id").await,
        vec![vec![LiteralValue::UInt(2), LiteralValue::String("b".into())]],
        "the swap must survive a restart"
    );
    assert_eq!(
        select_rows(&mut session, "SELECT id, tag FROM b ORDER BY id").await,
        vec![
            vec![LiteralValue::UInt(1), LiteralValue::String("a".into())],
            vec![LiteralValue::UInt(3), LiteralValue::String("a".into())],
        ]
    );
}

/// T257: `TRUNCATE TABLE` removes every acknowledged row from a live table in
/// one durable generation, records a `RemovePart` row per removed part, and the
/// empties table is what a restart restores. The table itself stays live.
#[tokio::test]
async fn truncate_table_empties_rows_parts_and_survives_restart() {
    let (engine, dir) = ch::open_engine().await;
    let mut session = session_for(Arc::clone(&engine));
    ok(
        &mut session,
        "CREATE TABLE t (id UInt64, v Int64) ENGINE = MergeTree() ORDER BY id",
    )
    .await;
    ok(&mut session, "INSERT INTO t VALUES (1, 10), (2, 20)").await;
    ok(&mut session, "INSERT INTO t VALUES (3, 30)").await;
    let before = part_names(&mut session, "t").await;
    assert!(!before.is_empty(), "the insert must publish a part");
    let removals_before = engine
        .logs()
        .snapshot()
        .part_log
        .iter()
        .filter(|row| row.kind == PART_TYPE_REMOVE)
        .count();

    ok(&mut session, "TRUNCATE TABLE t").await;

    assert_eq!(
        select_rows(&mut session, "SELECT count() FROM t").await[0][0],
        LiteralValue::UInt(0),
        "truncate must remove every row"
    );
    assert!(
        part_names(&mut session, "t").await.is_empty(),
        "truncate must publish a generation with zero parts"
    );
    assert_eq!(
        select_rows(&mut session, "SELECT count() FROM system.tables WHERE name = 't'").await[0][0],
        LiteralValue::UInt(1),
        "truncate leaves the table live"
    );
    let removals_after = engine
        .logs()
        .snapshot()
        .part_log
        .iter()
        .filter(|row| row.kind == PART_TYPE_REMOVE)
        .count();
    assert_eq!(
        removals_after - removals_before,
        before.len(),
        "truncate must log one RemovePart row per removed part"
    );

    drop(session);
    drop(engine);
    let engine = open_at(dir.path()).await;
    let mut session = session_for(engine);
    assert_eq!(
        select_rows(&mut session, "SELECT count() FROM t").await[0][0],
        LiteralValue::UInt(0),
        "the durable truncate must survive a restart"
    );
    assert!(
        part_names(&mut session, "t").await.is_empty(),
        "a restart must not resurrect the truncated parts"
    );
    assert_eq!(
        select_rows(&mut session, "SELECT count() FROM system.tables WHERE name = 't'").await[0][0],
        LiteralValue::UInt(1)
    );
}

/// T257: `TRUNCATE TABLE IF EXISTS` on a missing table is a no-op; the plain
/// spelling refuses `60 UNKNOWN_TABLE` and changes nothing.
#[tokio::test]
async fn truncate_if_exists_missing_is_a_noop_and_plain_missing_refuses() {
    let (engine, _dir) = ch::open_engine().await;
    let mut session = session_for(engine);

    ok(&mut session, "TRUNCATE TABLE IF EXISTS nope").await;

    let failure = exception(&execute_sql_async(&mut session, "TRUNCATE TABLE nope").await);
    assert_eq!(failure.code, 60, "{failure:?}");
    assert_eq!(failure.name, "UNKNOWN_TABLE", "{failure:?}");
    assert!(
        failure.message.contains("nope"),
        "the refusal must name the table: {:?}",
        failure.message
    );
}

/// T257: a truncate racing a merge serializes on the DDL lock. Whichever order
/// wins, the table ends empty and the empty state is durable, never half-merged.
#[tokio::test]
async fn truncate_under_concurrent_merge_is_empty_and_durable() {
    let (engine, dir) = ch::open_engine().await;
    let mut session = session_for(Arc::clone(&engine));
    ok(
        &mut session,
        "CREATE TABLE t (id UInt64) ENGINE = MergeTree() ORDER BY id",
    )
    .await;
    for value in 1..=3 {
        ok(&mut session, &format!("INSERT INTO t VALUES ({value})")).await;
    }
    assert!(part_names(&mut session, "t").await.len() >= 2);

    let merge = engine.merge_once("default", "t");
    let truncate = execute_sql_async(&mut session, "TRUNCATE TABLE t");
    let (merged, reply) = tokio::join!(merge, truncate);
    assert!(merged.is_ok(), "concurrent merge failed: {merged:?}");
    match reply {
        ClickHouseReply::Ok => {}
        other => panic!("concurrent TRUNCATE expected Ok, got {other:?}"),
    }
    assert_eq!(
        select_rows(&mut session, "SELECT count() FROM t").await[0][0],
        LiteralValue::UInt(0)
    );
    assert!(part_names(&mut session, "t").await.is_empty());

    drop(session);
    drop(engine);
    let engine = open_at(dir.path()).await;
    let mut session = session_for(engine);
    assert_eq!(
        select_rows(&mut session, "SELECT count() FROM t").await[0][0],
        LiteralValue::UInt(0),
        "a truncate that raced a merge must stay empty after restart"
    );
    assert!(part_names(&mut session, "t").await.is_empty());
}

/// T257: a truncate racing a mutation serializes on the table flush lock. The
/// table ends empty either way and never keeps a part the mutation half-wrote.
#[tokio::test]
async fn truncate_under_concurrent_mutation_is_empty_and_durable() {
    let (engine, dir) = ch::open_engine().await;
    let mut session = session_for(Arc::clone(&engine));
    ok(
        &mut session,
        "CREATE TABLE t (id UInt64, v Int64) ENGINE = MergeTree() ORDER BY id",
    )
    .await;
    ok(&mut session, "INSERT INTO t VALUES (1, 10), (2, 20)").await;
    let mut other = session_for(Arc::clone(&engine));

    let mutation = execute_sql_async(&mut other, "ALTER TABLE t UPDATE v = v + 1");
    let truncate = execute_sql_async(&mut session, "TRUNCATE TABLE t");
    let (mutation, truncate) = tokio::join!(mutation, truncate);
    match mutation {
        ClickHouseReply::Ok => {}
        // Serialized after the truncate, the mutation still completes cleanly
        // over the now-empty manifest.
        other => panic!("concurrent mutation expected Ok, got {other:?}"),
    }
    match truncate {
        ClickHouseReply::Ok => {}
        other => panic!("concurrent TRUNCATE expected Ok, got {other:?}"),
    }
    assert_eq!(
        select_rows(&mut session, "SELECT count() FROM t").await[0][0],
        LiteralValue::UInt(0)
    );
    assert!(part_names(&mut session, "t").await.is_empty());

    drop(other);
    drop(session);
    drop(engine);
    let engine = open_at(dir.path()).await;
    let mut session = session_for(engine);
    assert_eq!(
        select_rows(&mut session, "SELECT count() FROM t").await[0][0],
        LiteralValue::UInt(0),
        "a truncate that raced a mutation must stay empty after restart"
    );
    assert!(part_names(&mut session, "t").await.is_empty());
}


