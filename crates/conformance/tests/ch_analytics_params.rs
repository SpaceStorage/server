//! `025` T158d gate: `{name:Type}` parameter binding (`FR-CH-021/201`).
//!
//! Values arrive out of band (HTTP `param_<name>`, the native parameter packet)
//! and the front end substitutes a typed literal before name resolution. A
//! missing value is `36 BAD_ARGUMENTS`; a value outside the declared type is
//! `53 TYPE_MISMATCH`. Nothing is guessed or coerced from a different type.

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

fn rows(reply: ClickHouseReply) -> Vec<Vec<LiteralValue>> {
    match reply {
        ClickHouseReply::Columnar { result, .. } => ch::result_rows(&result),
        other => panic!("expected a columnar result, got {other:?}"),
    }
}

fn exception(reply: ClickHouseReply) -> WireException {
    match reply {
        ClickHouseReply::Exception(exception) => exception,
        other => panic!("expected an exception, got {other:?}"),
    }
}

async fn fixture() -> (SessionState, tempfile::TempDir) {
    let (engine, dir) = ch::open_engine().await;
    let mut session = session(engine);
    assert!(matches!(
        execute_sql_async(
            &mut session,
            "CREATE TABLE t (id UInt64, s String) ENGINE = MergeTree() ORDER BY id",
        )
        .await,
        ClickHouseReply::Ok
    ));
    assert!(matches!(
        execute_sql_async(&mut session, "INSERT INTO t VALUES (1, 'a'), (2, 'b')").await,
        ClickHouseReply::Ok
    ));
    (session, dir)
}

/// T158d: one typed `UInt64` and one `String` parameter resolve to the values
/// the transport supplied, and the query returns the matching real row.
#[tokio::test]
async fn typed_parameters_resolve_to_the_supplied_values() {
    let (mut session, _dir) = fixture().await;
    session.parameters.insert("id".into(), "2".into());
    session.parameters.insert("s".into(), "b".into());

    let rows = rows(
        execute_sql_async(
            &mut session,
            "SELECT id, s FROM t WHERE id = {id:UInt64} AND s = {s:String}",
        )
        .await,
    );
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0][0], LiteralValue::UInt(2));
    assert_eq!(rows[0][1], LiteralValue::String("b".into()));
}

/// T158d: a parameter inside `INSERT … VALUES` is bound too, and the stored
/// value is the typed one.
#[tokio::test]
async fn parameters_bind_inside_insert_values() {
    let (mut session, _dir) = fixture().await;
    session.parameters.insert("id".into(), "5".into());
    session.parameters.insert("s".into(), "five".into());
    assert!(matches!(
        execute_sql_async(
            &mut session,
            "INSERT INTO t VALUES ({id:UInt64}, {s:String})",
        )
        .await,
        ClickHouseReply::Ok
    ));

    let rows = rows(execute_sql_async(&mut session, "SELECT s FROM t WHERE id = 5").await);
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0][0], LiteralValue::String("five".into()));
}

/// T158d: a parameter inside a nested SELECT is substituted as well; the
/// resolver walks the whole statement, not only the outer projection.
#[tokio::test]
async fn parameters_bind_inside_a_subquery() {
    let (mut session, _dir) = fixture().await;
    session.parameters.insert("id".into(), "2".into());
    let rows = rows(
        execute_sql_async(
            &mut session,
            "SELECT id FROM t WHERE id IN (SELECT id FROM t WHERE id = {id:UInt64})",
        )
        .await,
    );
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0][0], LiteralValue::UInt(2));
}

/// T158d: a missing value is `36 BAD_ARGUMENTS` and the message names the
/// parameter; the statement does not execute.
#[tokio::test]
async fn missing_parameter_is_36_naming_the_parameter() {
    let (mut session, _dir) = fixture().await;
    let refusal = exception(
        execute_sql_async(
            &mut session,
            "SELECT id FROM t WHERE id = {missing:UInt64}",
        )
        .await,
    );
    assert_eq!(refusal.code, 36, "{refusal:?}");
    assert_eq!(refusal.name, "BAD_ARGUMENTS");
    assert!(
        refusal.message.contains("missing"),
        "the refusal must name the parameter: {refusal:?}"
    );
}

/// T158d: a value that is not the declared type is `53 TYPE_MISMATCH`, never
/// silently parsed as a different type or clamped into range.
#[tokio::test]
async fn value_outside_the_declared_type_is_53() {
    let (mut session, _dir) = fixture().await;
    session.parameters.insert("id".into(), "not-a-number".into());
    let refusal =
        exception(execute_sql_async(&mut session, "SELECT id FROM t WHERE id = {id:UInt64}").await);
    assert_eq!(refusal.code, 53, "{refusal:?}");
    assert_eq!(refusal.name, "TYPE_MISMATCH");
    assert!(
        refusal.message.contains("id"),
        "the refusal must name the parameter: {refusal:?}"
    );

    // An integer outside the declared width is a type failure, not a wrap.
    session.parameters.insert("id".into(), "300".into());
    let refusal =
        exception(execute_sql_async(&mut session, "SELECT id FROM t WHERE id = {id:UInt8}").await);
    assert_eq!(refusal.code, 53, "{refusal:?}");
}

/// T158d/FR-CH-201: parameters are per-request. Clearing the session map makes
/// the same statement refuse `36`; a supplied value cannot leak forward.
#[tokio::test]
async fn parameters_do_not_leak_between_requests() {
    let (mut session, _dir) = fixture().await;
    session.parameters.insert("id".into(), "1".into());
    assert_eq!(
        rows(execute_sql_async(&mut session, "SELECT id FROM t WHERE id = {id:UInt64}").await).len(),
        1
    );
    session.parameters.clear();
    let refusal =
        exception(execute_sql_async(&mut session, "SELECT id FROM t WHERE id = {id:UInt64}").await);
    assert_eq!(refusal.code, 36, "{refusal:?}");
}
