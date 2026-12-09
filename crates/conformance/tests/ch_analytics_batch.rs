//! `025` T158e gate: multi-statement batches (`FR-CH-023`).
//!
//! The splitter is the `chsql` lexer's token stream, so a `;` inside a string
//! never splits a statement and each result is sliced from its own statement
//! text. Execution is sequential, every statement is parsed before the first
//! runs, and a failure stops the batch without leaking text into another
//! `system.query_log` row.

#![cfg(feature = "ch-analytics")]

mod support;

use support::ch;

use std::sync::{Arc, RwLock};

use spacestorage_handler_clickhouse::{
    execute_sql_async, ClickHouseReply, SessionState, WireException,
};
use spacestorage_query::relational::LiteralValue;
use spacestorage_types::ContainerCatalog;

fn session(
    engine: std::sync::Arc<spacestorage_columnar::engine::ColumnarEngine>,
) -> SessionState {
    let ops: spacestorage_query::capability::SharedColumnarOps = engine;
    let mut session =
        SessionState::demo_http(Arc::new(RwLock::new(ContainerCatalog::new()))).with_columnar(ops);
    session.namespace = "default".into();
    session
}

fn batch(reply: ClickHouseReply) -> Vec<ClickHouseReply> {
    match reply {
        ClickHouseReply::Batch(replies) => replies,
        other => panic!("expected a batch, got {other:?}"),
    }
}

fn rows(reply: &ClickHouseReply) -> Vec<Vec<LiteralValue>> {
    match reply {
        ClickHouseReply::Columnar { result, .. } => ch::result_rows(result),
        other => panic!("expected a columnar result, got {other:?}"),
    }
}

fn exception(reply: &ClickHouseReply) -> WireException {
    match reply {
        ClickHouseReply::Exception(exception) => exception.clone(),
        other => panic!("expected an exception, got {other:?}"),
    }
}

async fn create_and_insert(session: &mut SessionState) {
    assert!(matches!(
        execute_sql_async(
            session,
            "CREATE TABLE t (id UInt64, s String) ENGINE = MergeTree() ORDER BY id",
        )
        .await,
        ClickHouseReply::Ok
    ));
    assert!(matches!(
        execute_sql_async(session, "INSERT INTO t VALUES (1, 'a'), (2, 'b')").await,
        ClickHouseReply::Ok
    ));
}

/// T158e: the splitter protects a `;` in a string, drops comment-only segments
/// and returns exactly that statement's source text.
#[test]
fn splitter_protects_strings_and_returns_each_statement_text() {
    let sql = "SELECT id FROM t; INSERT INTO t VALUES (';'); -- tail only\n";
    let statements = spacestorage_chsql::split_statements(sql).unwrap();
    assert_eq!(
        statements,
        vec!["SELECT id FROM t", "INSERT INTO t VALUES (';')"],
        "a quoted `;` must not split and a comment-only segment is not a statement"
    );

    // All statements parse before execution, so a bad trailing statement is a
    // refusal with no partial execution.
    let error = spacestorage_chsql::parse_batch("SELECT id FROM t; SELECT FROM").unwrap_err();
    assert_eq!(error.code, 62, "{error}");
    assert_eq!(error.name, "SYNTAX_ERROR");
}

/// T158e: three statements execute in order and each produces its own reply:
/// DDL and INSERT are `Ok`, the SELECT carries the rows.
#[tokio::test]
async fn batch_executes_in_order_with_one_reply_per_statement() {
    let (engine, _dir) = ch::open_engine().await;
    let mut session = session(engine);
    let replies = batch(
        execute_sql_async(
            &mut session,
            "CREATE TABLE t (id UInt64) ENGINE = MergeTree() ORDER BY id; \
             INSERT INTO t VALUES (2), (1); \
             SELECT id FROM t ORDER BY id",
        )
        .await,
    );
    assert_eq!(replies.len(), 3, "{replies:?}");
    assert!(matches!(replies[0], ClickHouseReply::Ok));
    assert!(matches!(replies[1], ClickHouseReply::Ok));
    let rows = rows(&replies[2]);
    assert_eq!(rows.len(), 2, "the select sees the inserted rows");
    assert_eq!(rows[0][0], LiteralValue::UInt(1));
    assert_eq!(rows[1][0], LiteralValue::UInt(2));
    assert!(matches!(
        execute_sql_async(&mut session, "SELECT count() FROM t").await,
        ClickHouseReply::Columnar { .. }
    ));
}

/// T158e: execution stops at the first failure. The failed reply is the last
/// element and the statement after it never runs.
#[tokio::test]
async fn failure_stops_the_batch_and_skips_later_statements() {
    let (engine, _dir) = ch::open_engine().await;
    let mut session = session(engine);
    create_and_insert(&mut session).await;

    let replies = batch(
        execute_sql_async(
            &mut session,
            "SELECT id FROM missing; INSERT INTO t VALUES (9, 'late')",
        )
        .await,
    );
    assert_eq!(replies.len(), 1, "one failed reply, nothing after it");
    let refusal = exception(&replies[0]);
    assert_eq!(refusal.code, 60, "{refusal:?}");
    assert_eq!(refusal.name, "UNKNOWN_TABLE");

    // The late INSERT did not run.
    let check = execute_sql_async(&mut session, "SELECT id FROM t ORDER BY id").await;
    assert_eq!(
        rows(&check).len(),
        2,
        "the statement after the failure must not execute"
    );
}

/// T158e: a syntax error in the last statement refuses the whole batch before
/// the first statement's side effect — parse-all-before-execute.
#[tokio::test]
async fn a_late_syntax_error_refuses_before_any_statement_runs() {
    let (engine, _dir) = ch::open_engine().await;
    let mut session = session(engine);
    create_and_insert(&mut session).await;

    let replies = batch(
        execute_sql_async(&mut session, "INSERT INTO t VALUES (7, 'x'); SELECT FROM").await,
    );
    assert_eq!(replies.len(), 1, "{replies:?}");
    let refusal = exception(&replies[0]);
    assert_eq!(refusal.code, 62, "{refusal:?}");

    let check = execute_sql_async(&mut session, "SELECT id FROM t").await;
    assert_eq!(rows(&check).len(), 2, "the first INSERT must not have run");
}

/// T158e: every statement reaches `system.query_log` with its own text; the
/// script text never leaks into a single row.
#[tokio::test]
async fn query_log_keeps_one_row_per_statement_text() {
    let (engine, _dir) = ch::open_engine().await;
    let ops: spacestorage_query::capability::SharedColumnarOps = engine.clone();
    let mut session = session(engine.clone());
    create_and_insert(&mut session).await;
    // `create_and_insert` used one session; keep the same engine for the batch.
    let _ = ops;

    let first = "SELECT id FROM t WHERE id = 1";
    let second = "SELECT id FROM t WHERE id = 2";
    let replies = batch(
        execute_sql_async(&mut session, &format!("{first}; {second}")).await,
    );
    assert_eq!(replies.len(), 2, "{replies:?}");

    let log = engine.logs().snapshot().query_log;
    for statement in [first, second] {
        assert_eq!(
            log.iter().filter(|row| row.query == statement).count(),
            1,
            "{statement:?} must have exactly one row"
        );
    }
    assert!(
        log.iter().all(|row| !row.query.contains(';')),
        "a batch script text leaked into a statement row: {log:?}"
    );
}
