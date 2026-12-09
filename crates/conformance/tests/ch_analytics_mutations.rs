//! `025` T155 gate: durable, resumable, idempotent mutations.
//!
//! A command is durable before a part is touched, each part completion is a
//! durable record, and the manifest publishes the full replacement set once.
//! Reopening the same root replays the command; a target that is no longer in
//! the manifest is already done, so a restart never applies a mutation twice.

#![cfg(feature = "ch-analytics")]

mod support;

use support::ch;

use std::path::Path;
use std::sync::{Arc, RwLock};

use spacestorage_columnar::engine::{ColumnarEngine, ColumnarEngineConfig};
use spacestorage_handler_clickhouse::{
    execute_sql_async, ClickHouseReply, SessionState,
};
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
    let reply = execute_sql_async(session, sql).await;
    rows(&reply)
}

async fn open_at(root: &Path) -> Arc<ColumnarEngine> {
    ColumnarEngine::open(root.to_path_buf(), ColumnarEngineConfig::default())
        .await
        .unwrap_or_else(|error| panic!("reopen {}: {error}", root.display()))
}

/// T155: `UPDATE` and `DELETE` are durable and survive a restart exactly once.
/// The reopened root replays the command against the live manifest, finds no
/// original target and never applies the expression a second time.
#[tokio::test]
async fn update_and_delete_are_durable_and_never_double_applied() {
    let (engine, dir) = ch::open_engine().await;
    let mut session = session_for(Arc::clone(&engine));
    ok(&mut session, "CREATE TABLE t (id UInt64, v Int64) ENGINE = MergeTree() ORDER BY id").await;
    ok(&mut session, "INSERT INTO t VALUES (1, 10), (2, 20), (3, 30)").await;

    ok(&mut session, "ALTER TABLE t UPDATE v = v + 5 WHERE id >= 2").await;
    assert_eq!(
        select_rows(&mut session, "SELECT id, v FROM t ORDER BY id").await,
        vec![
            vec![LiteralValue::UInt(1), LiteralValue::Int(10)],
            vec![LiteralValue::UInt(2), LiteralValue::Int(25)],
            vec![LiteralValue::UInt(3), LiteralValue::Int(35)],
        ]
    );

    ok(&mut session, "ALTER TABLE t DELETE WHERE id = 3").await;
    assert_eq!(
        select_rows(&mut session, "SELECT id, v FROM t ORDER BY id").await,
        vec![
            vec![LiteralValue::UInt(1), LiteralValue::Int(10)],
            vec![LiteralValue::UInt(2), LiteralValue::Int(25)],
        ]
    );

    // The live `system.mutations` rows are real: every recorded command is done
    // and has no target left.
    let mutations = select_rows(
        &mut session,
        "SELECT is_done, parts_to_do, command FROM system.mutations WHERE table = 't' \
         ORDER BY create_time",
    )
    .await;
    assert_eq!(mutations.len(), 2, "{mutations:?}");
    for row in &mutations {
        assert_eq!(row[0], LiteralValue::UInt(1), "mutation not done: {row:?}");
        assert_eq!(row[1], LiteralValue::UInt(0), "parts_to_do: {row:?}");
    }
    assert!(matches!(&mutations[0][2], LiteralValue::String(text) if text.contains("UPDATE")));
    assert!(matches!(&mutations[1][2], LiteralValue::String(text) if text.contains("DELETE")));

    // Restart: `open` replays both commands. The inputs are already gone from
    // the manifest, so the expressions are not evaluated again.
    drop(session);
    drop(engine);
    let engine = open_at(dir.path()).await;
    let mut session = session_for(engine);
    assert_eq!(
        select_rows(&mut session, "SELECT id, v FROM t ORDER BY id").await,
        vec![
            vec![LiteralValue::UInt(1), LiteralValue::Int(10)],
            vec![LiteralValue::UInt(2), LiteralValue::Int(25)],
        ],
        "recovery must not apply the mutations a second time"
    );
    let mutations = select_rows(
        &mut session,
        "SELECT is_done, parts_to_do FROM system.mutations WHERE table = 't' \
         ORDER BY create_time",
    )
    .await;
    assert_eq!(mutations.len(), 2, "{mutations:?}");
    for row in &mutations {
        assert_eq!(row[0], LiteralValue::UInt(1), "{row:?}");
        assert_eq!(row[1], LiteralValue::UInt(0), "{row:?}");
    }
}

/// T155: `IN PARTITION` targets only the named partition and every untouched
/// row keeps its original value.
#[tokio::test]
async fn partition_scoped_update_touches_only_that_partition() {
    let (engine, _dir) = ch::open_engine().await;
    let mut session = session_for(engine);
    ok(
        &mut session,
        "CREATE TABLE p (d Date, id UInt64, v Int64) ENGINE = MergeTree() \
         PARTITION BY toYYYYMM(d) ORDER BY id",
    )
    .await;
    ok(
        &mut session,
        "INSERT INTO p VALUES ('2026-01-15', 1, 10), ('2026-02-15', 2, 20)",
    )
    .await;
    ok(
        &mut session,
        "ALTER TABLE p UPDATE v = 99 IN PARTITION 202601 WHERE id = 1",
    )
    .await;
    assert_eq!(
        select_rows(&mut session, "SELECT id, v FROM p ORDER BY id").await,
        vec![
            vec![LiteralValue::UInt(1), LiteralValue::Int(99)],
            vec![LiteralValue::UInt(2), LiteralValue::Int(20)],
        ],
        "the February partition must not be rewritten"
    );
}

/// T155: an all-rows-deleted input is a real completion. The mutation finishes
/// with zero rows and the table still answers.
#[tokio::test]
async fn delete_every_row_leaves_a_live_empty_table() {
    let (engine, _dir) = ch::open_engine().await;
    let mut session = session_for(engine);
    ok(&mut session, "CREATE TABLE t (id UInt64) ENGINE = MergeTree() ORDER BY id").await;
    ok(&mut session, "INSERT INTO t VALUES (1), (2), (3)").await;
    ok(&mut session, "ALTER TABLE t DELETE WHERE id > 0").await;
    assert!(select_rows(&mut session, "SELECT id FROM t").await.is_empty());
    let count = select_rows(&mut session, "SELECT count() FROM t").await;
    assert_eq!(count[0][0], LiteralValue::UInt(0), "{count:?}");
}
