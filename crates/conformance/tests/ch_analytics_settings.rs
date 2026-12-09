//! `025` T158c gate: `SET` plus session- and statement-level SETTINGS
//! precedence, unknown keys and refused values (`FR-CH-019`).
//!
//! Everything runs through the real handler entry point and the real columnar
//! engine: `SET` mutates the session, a statement `SETTINGS` value wins over the
//! session, an unknown key or out-of-range value is `36` and leaves the session
//! untouched, and the effective setting is visible in `system.settings`.

#![cfg(feature = "ch-analytics")]

mod support;

use support::ch;

use std::sync::{Arc, RwLock};

use spacestorage_handler_clickhouse::{
    execute_sql_async, ClickHouseReply, SessionState, WireException,
};
use spacestorage_query::clickhouse_settings::{
    INDEX_GRANULARITY, MAX_CONCURRENT_QUERIES, MAX_CONCURRENT_QUERIES_PER_NAMESPACE,
    MAX_MEMORY_BYTES, MAX_RESULT_ROWS, READ_CONSISTENCY,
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

fn assert_ok(reply: ClickHouseReply) {
    match reply {
        ClickHouseReply::Ok => {}
        other => panic!("expected OK, got {other:?}"),
    }
}

/// T158c: a session `SET` applies to later statements; a statement `SETTINGS`
/// value overrides the session in both directions.
#[tokio::test]
async fn session_set_applies_and_statement_settings_win() {
    let (engine, _dir) = ch::open_engine().await;
    let mut session = session(engine);
    let create = "CREATE TABLE t (id UInt64) ENGINE = MergeTree() ORDER BY id";
    assert_ok(execute_sql_async(&mut session, create).await);
    assert_ok(execute_sql_async(&mut session, "INSERT INTO t VALUES (1), (2), (3), (4), (5)").await);

    // Baseline: five rows under the documented default.
    assert_eq!(
        rows(execute_sql_async(&mut session, "SELECT id FROM t ORDER BY id").await).len(),
        5
    );

    // Session scope: `SET` lowers the cap; the next plain SELECT is refused.
    assert_ok(execute_sql_async(&mut session, "SET spacestorage_max_result_rows = 2").await);
    let refusal = exception(execute_sql_async(&mut session, "SELECT id FROM t").await);
    assert_eq!(refusal.code, 241, "{refusal:?}");
    assert_eq!(refusal.name, "MEMORY_LIMIT_EXCEEDED", "{refusal:?}");
    assert!(
        refusal.message.contains("max_result_rows"),
        "the refusal must name the limit: {refusal:?}"
    );

    // Statement scope wins when looser...
    let result = execute_sql_async(
        &mut session,
        "SELECT id FROM t SETTINGS spacestorage_max_result_rows = 10",
    )
    .await;
    assert_eq!(rows(result).len(), 5);

    // ...and when tighter.
    let refusal = exception(
        execute_sql_async(
            &mut session,
            "SELECT id FROM t SETTINGS spacestorage_max_result_rows = 1",
        )
        .await,
    );
    assert_eq!(refusal.code, 241, "{refusal:?}");

    // Changing the session cap is honoured by the next plain statement.
    assert_ok(execute_sql_async(&mut session, "SET spacestorage_max_result_rows = 100").await);
    assert_eq!(
        rows(execute_sql_async(&mut session, "SELECT id FROM t").await).len(),
        5
    );
}

/// T158c: an unknown key is `36` naming it, and a `SET` list with one bad value
/// applies none of its entries.
#[tokio::test]
async fn unknown_set_key_is_36_and_sets_nothing() {
    let (engine, _dir) = ch::open_engine().await;
    let mut session = session(engine);
    assert_ok(
        execute_sql_async(
            &mut session,
            "CREATE TABLE t (id UInt64) ENGINE = MergeTree() ORDER BY id",
        )
        .await,
    );
    assert_ok(execute_sql_async(&mut session, "INSERT INTO t VALUES (1), (2)").await);

    let refusal = exception(execute_sql_async(&mut session, "SET not_a_setting = 1").await);
    assert_eq!(refusal.code, 36, "{refusal:?}");
    assert!(
        refusal.message.to_ascii_lowercase().contains("not_a_setting"),
        "{refusal:?}"
    );

    // A multi-setting SET is atomic: the valid first entry must not stick when
    // the second is refused.
    let refusal = exception(
        execute_sql_async(
            &mut session,
            "SET spacestorage_max_result_rows = 1, spacestorage_read_consistency = 'eventual'",
        )
        .await,
    );
    assert_eq!(refusal.code, 36, "{refusal:?}");
    assert_eq!(
        rows(execute_sql_async(&mut session, "SELECT id FROM t").await).len(),
        2,
        "the refused SET must not persist its valid half"
    );
}

/// T158c: a value out of range or outside the documented vocabulary is `36` and
/// is never silently clamped to a working value.
#[tokio::test]
async fn refused_values_are_36_and_never_clamped() {
    let (engine, _dir) = ch::open_engine().await;
    let mut session = session(engine);
    assert_ok(
        execute_sql_async(
            &mut session,
            "CREATE TABLE t (id UInt64) ENGINE = MergeTree() ORDER BY id",
        )
        .await,
    );
    assert_ok(execute_sql_async(&mut session, "INSERT INTO t VALUES (1), (2), (3), (4), (5)").await);

    for (sql, needle) in [
        (
            "SET spacestorage_max_result_rows = -1",
            "spacestorage_max_result_rows",
        ),
        (
            "SET spacestorage_read_consistency = 'eventual'",
            "eventual",
        ),
    ] {
        let refusal = exception(execute_sql_async(&mut session, sql).await);
        assert_eq!(refusal.code, 36, "{sql}: {refusal:?}");
        assert!(
            refusal.message.to_ascii_lowercase().contains(needle),
            "{sql}: {refusal:?}"
        );
    }

    // Nothing was clamped into an effective cap: the five rows still return.
    assert_eq!(
        rows(execute_sql_async(&mut session, "SELECT id FROM t").await).len(),
        5
    );
}

/// T158c: the effective session value and the changed flag are visible in
/// `system.settings`, and `SHOW SETTINGS` is the same live scan.
#[tokio::test]
async fn system_settings_show_the_session_value() {
    let (engine, _dir) = ch::open_engine().await;
    let mut session = session(engine);
    assert_ok(
        execute_sql_async(
            &mut session,
            "CREATE TABLE t (id UInt64) ENGINE = MergeTree() ORDER BY id",
        )
        .await,
    );

    let sql = "SELECT name, value, changed, min, max, type FROM system.settings";

    // Before any SET: the documented default, not changed.
    let before = rows(execute_sql_async(&mut session, sql).await);
    let find = |rows: &[Vec<LiteralValue>], setting: &str| {
        rows.iter()
            .find(|row| matches!(&row[0], LiteralValue::String(name) if name == setting))
            .cloned()
            .unwrap_or_else(|| panic!("system.settings has no {setting} row: {rows:?}"))
    };
    let text = |row: &[LiteralValue], position: usize| match &row[position] {
        LiteralValue::String(value) => value.clone(),
        other => panic!("cell {position} is not a String: {other:?}"),
    };
    let row = find(&before, MAX_RESULT_ROWS);
    assert_eq!(text(&row, 1), "1000000");
    assert_eq!(row[2], LiteralValue::UInt(0));
    // The connection always carries the effective consistency; keeping the
    // default must not report it as changed.
    let row = find(&before, READ_CONSISTENCY);
    assert_eq!(text(&row, 1), "local");
    assert_eq!(row[2], LiteralValue::UInt(0));

    // After SET: the session value is visible and marked changed. The cap now
    // applies to `system.settings` itself, so a full scan correctly refuses
    // `241`; read the one row under a filter.
    assert_ok(execute_sql_async(&mut session, "SET spacestorage_max_result_rows = 2").await);
    let refusal = exception(execute_sql_async(&mut session, sql).await);
    assert_eq!(refusal.code, 241, "{refusal:?}");
    let after = rows(
        execute_sql_async(
            &mut session,
            "SELECT name, value, changed, min, max, type FROM system.settings \
             WHERE name = 'spacestorage_max_result_rows'",
        )
        .await,
    );
    let row = find(&after, MAX_RESULT_ROWS);
    assert_eq!(text(&row, 1), "2");
    assert_eq!(row[2], LiteralValue::UInt(1));
    assert_eq!(text(&row, 3), "0");
    assert_eq!(text(&row, 4), "18446744073709551615");
    assert_eq!(text(&row, 5), "UInt64");

    // `SHOW SETTINGS` is the same live `system.settings` scan, nine columns wide.
    // The session cap must exceed the documented setting count or the scan
    // correctly refuses itself with `241`.
    assert_ok(execute_sql_async(&mut session, "SET spacestorage_max_result_rows = 100").await);
    let show = execute_sql_async(&mut session, "SHOW SETTINGS").await;
    let (schema, rows) = match show {
        ClickHouseReply::Columnar { result, .. } => (
            result.schema.iter().map(|meta| meta.name.clone()).collect::<Vec<_>>(),
            ch::result_rows(&result),
        ),
        other => panic!("expected SHOW SETTINGS rows, got {other:?}"),
    };
    assert_eq!(
        schema,
        vec![
            "name",
            "value",
            "changed",
            "description",
            "min",
            "max",
            "readonly",
            "type",
            "default",
        ]
    );
    let row = find(&rows, MAX_RESULT_ROWS);
    assert_eq!(text(&row, 1), "100");
    assert_eq!(row[2], LiteralValue::UInt(1));
}

/// T262/FR-CH-256: every limit the engine actually enforces is a documented
/// setting with its enforced default/type/range, and changing it changes the
/// enforcement path (`241` for memory, `202` for concurrency).
#[tokio::test]
async fn enforced_admission_limits_are_documented_and_observable() {
    use spacestorage_query::admission::{
        DEFAULT_MAX_CONCURRENT_PER_NODE, DEFAULT_MAX_CONCURRENT_PER_NAMESPACE, DEFAULT_MAX_MEMORY,
    };

    let (engine, _dir) = ch::open_engine().await;
    let mut session = session(engine);
    assert_ok(
        execute_sql_async(
            &mut session,
            "CREATE TABLE t (id UInt64) ENGINE = MergeTree() ORDER BY id",
        )
        .await,
    );
    assert_ok(execute_sql_async(&mut session, "INSERT INTO t VALUES (1), (2), (3)").await);

    let visible = rows(
        execute_sql_async(
            &mut session,
            "SELECT name, value, type, min, max FROM system.settings \
             WHERE name IN ('index_granularity', 'spacestorage_max_concurrent_queries', \
             'spacestorage_max_concurrent_queries_per_namespace', \
             'spacestorage_max_memory_bytes') ORDER BY name",
        )
        .await,
    );
    assert_eq!(visible.len(), 4, "{visible:?}");
    let text = |row: &[LiteralValue], position: usize| match &row[position] {
        LiteralValue::String(value) => value.clone(),
        other => panic!("cell {position} is not a String: {other:?}"),
    };
    let granularity = &visible[0];
    assert_eq!(text(granularity, 0), INDEX_GRANULARITY);
    assert_eq!(text(granularity, 1), "8192");
    assert_eq!(text(granularity, 2), "UInt64");
    assert_eq!(text(granularity, 3), "1");
    assert_eq!(text(granularity, 4), "1048576");
    let node = &visible[1];
    assert_eq!(text(node, 0), MAX_CONCURRENT_QUERIES);
    assert_eq!(text(node, 1), DEFAULT_MAX_CONCURRENT_PER_NODE.to_string());
    assert_eq!(text(node, 2), "UInt64");
    assert_eq!(text(node, 3), "0");
    assert_eq!(text(node, 4), "4294967295");
    let namespace = &visible[2];
    assert_eq!(text(namespace, 0), MAX_CONCURRENT_QUERIES_PER_NAMESPACE);
    assert_eq!(
        text(namespace, 1),
        DEFAULT_MAX_CONCURRENT_PER_NAMESPACE.to_string()
    );
    assert_eq!(text(namespace, 2), "UInt64");
    let memory = &visible[3];
    assert_eq!(text(memory, 0), MAX_MEMORY_BYTES);
    assert_eq!(text(memory, 1), DEFAULT_MAX_MEMORY.to_string());
    assert_eq!(text(memory, 2), "UInt64");

    // Memory: the session value is what the admission controller enforces.
    assert_ok(execute_sql_async(&mut session, "SET spacestorage_max_memory_bytes = 1").await);
    let refusal = exception(execute_sql_async(&mut session, "SELECT id FROM t").await);
    assert_eq!(refusal.code, 241, "{refusal:?}");
    assert_eq!(refusal.name, "MEMORY_LIMIT_EXCEEDED", "{refusal:?}");
    assert!(
        refusal.message.contains("query_memory"),
        "the refusal must name the admission limit: {refusal:?}"
    );
    assert_ok(
        execute_sql_async(
            &mut session,
            &format!("SET spacestorage_max_memory_bytes = {DEFAULT_MAX_MEMORY}"),
        )
        .await,
    );

    // Concurrency: zero admits nothing, through the same shared controller.
    assert_ok(execute_sql_async(&mut session, "SET spacestorage_max_concurrent_queries = 0").await);
    let refusal = exception(execute_sql_async(&mut session, "SELECT id FROM t").await);
    assert_eq!(refusal.code, 202, "{refusal:?}");
    assert_eq!(refusal.name, "TOO_MANY_SIMULTANEOUS_QUERIES", "{refusal:?}");
    assert!(
        refusal.message.contains("concurrent_queries_node"),
        "the refusal must name the admission limit: {refusal:?}"
    );
}
