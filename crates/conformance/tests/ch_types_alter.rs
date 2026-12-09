//! `025` T171 gate: `ALTER … MODIFY COLUMN` (`FR-CH-062`).
//!
//! A compatible type change is a real, durable rewrite of every part: values
//! are converted with the explicit conversion rules, the new type is visible in
//! `DESCRIBE`/`system.columns` before the statement returns, and a restart keeps
//! both the type and the rows. A value that does not fit refuses by name
//! (`69`) and changes nothing; a pair with no conversion refuses `53` at bind.
//! A crash before the durable record keeps the old schema; a crash after it
//! finishes the rewrite on boot.

// The gate drives the ClickHouse front end through `execute_sql_async`, which
// only exists once the handler's `clickhouse` feature (`ch-core`) is compiled;
// `ch-types` is the profile this task ships in.
#![cfg(feature = "ch-types")]

mod support;

use support::ch;

use std::path::Path;
use std::sync::{Arc, Mutex, RwLock};

use spacestorage_columnar::engine::{ColumnarEngine, ColumnarEngineConfig};
use spacestorage_handler_clickhouse::{
    execute_sql_async, ClickHouseReply, SessionState, WireException,
};
use spacestorage_query::relational::LiteralValue;
use spacestorage_types::ContainerCatalog;

const DDL: &str = "CREATE TABLE t (id UInt64, n UInt32, e Enum8('a' = 1, 'b' = 2)) \
                   ENGINE = MergeTree() ORDER BY id";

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

/// Column name → declared ClickHouse type, exactly as `DESCRIBE` reports it.
async fn described_types(session: &mut SessionState, table: &str) -> Vec<(String, String)> {
    select_rows(session, &format!("DESCRIBE {table}"))
        .await
        .into_iter()
        .map(|row| match (&row[0], &row[1]) {
            (LiteralValue::String(name), LiteralValue::String(ty)) => (name.clone(), ty.clone()),
            other => panic!("unexpected DESCRIBE row {other:?}"),
        })
        .collect()
}

/// Column name → declared ClickHouse type from `system.columns`.
async fn system_column_types(session: &mut SessionState, table: &str) -> Vec<(String, String)> {
    select_rows(
        session,
        &format!(
            "SELECT name, type FROM system.columns WHERE table = '{table}' ORDER BY position"
        ),
    )
    .await
    .into_iter()
    .map(|row| match (&row[0], &row[1]) {
        (LiteralValue::String(name), LiteralValue::String(ty)) => (name.clone(), ty.clone()),
        other => panic!("unexpected system.columns row {other:?}"),
    })
    .collect()
}

/// T171/FR-CH-062: an empty table still rewrites the catalog and every
/// introspection surface reports the new type immediately.
#[tokio::test]
async fn empty_table_rewrites_catalog_immediately() {
    let _guard = serial();
    let (engine, _dir) = ch::open_engine().await;
    let mut session = session_for(engine);
    ok(&mut session, DDL).await;

    ok(&mut session, "ALTER TABLE t MODIFY COLUMN n UInt64").await;

    let described = described_types(&mut session, "t").await;
    assert_eq!(described[1], ("n".into(), "UInt64".into()), "{described:?}");
    let system = system_column_types(&mut session, "t").await;
    assert_eq!(system[1], ("n".into(), "UInt64".into()), "{system:?}");
}

/// T171/FR-CH-062: a compatible change converts every stored value, updates the
/// catalog before returning, and survives a restart with the rows intact.
#[tokio::test]
async fn compatible_change_rewrites_rows_and_survives_restart() {
    let _guard = serial();
    let (engine, dir) = ch::open_engine().await;
    {
        let mut session = session_for(Arc::clone(&engine));
        ok(&mut session, DDL).await;
        ok(
            &mut session,
            "INSERT INTO t VALUES (1, 30, 'a'), (2, 40, 'b')",
        )
        .await;

        ok(&mut session, "ALTER TABLE t MODIFY COLUMN n UInt64").await;
        assert_eq!(
            select_rows(&mut session, "SELECT id, n, e FROM t ORDER BY id").await,
            vec![
                vec![
                    LiteralValue::UInt(1),
                    LiteralValue::UInt(30),
                    LiteralValue::Enum {
                        value: 1,
                        name: "a".into(),
                    },
                ],
                vec![
                    LiteralValue::UInt(2),
                    LiteralValue::UInt(40),
                    LiteralValue::Enum {
                        value: 2,
                        name: "b".into(),
                    },
                ],
            ]
        );
        assert_eq!(
            select_rows(&mut session, "SELECT toTypeName(n) FROM t LIMIT 1").await,
            vec![vec![LiteralValue::String("UInt64".into())]]
        );
        let described = described_types(&mut session, "t").await;
        assert_eq!(described[1], ("n".into(), "UInt64".into()), "{described:?}");
    }

    drop(engine);
    let engine = open_at(dir.path()).await;
    let mut session = session_for(engine);
    assert_eq!(
        select_rows(&mut session, "SELECT id, n FROM t ORDER BY id").await,
        vec![
            vec![LiteralValue::UInt(1), LiteralValue::UInt(30)],
            vec![LiteralValue::UInt(2), LiteralValue::UInt(40)],
        ],
        "the reopened table must serve the rewritten parts under the new type"
    );
    let described = described_types(&mut session, "t").await;
    assert_eq!(described[1], ("n".into(), "UInt64".into()), "{described:?}");
}

/// T171/FR-CH-062: `Enum` conversion keeps existing pairs and accepts a new
/// value; existing rows stay readable and a later insert by name works.
#[tokio::test]
async fn enum_change_keeps_pairs_and_accepts_new_value() {
    let _guard = serial();
    let (engine, _dir) = ch::open_engine().await;
    let mut session = session_for(engine);
    ok(&mut session, DDL).await;
    ok(&mut session, "INSERT INTO t VALUES (1, 1, 'a')").await;

    ok(
        &mut session,
        "ALTER TABLE t MODIFY COLUMN e Enum8('a' = 1, 'b' = 2, 'c' = 3)",
    )
    .await;

    let described = described_types(&mut session, "t").await;
    assert_eq!(
        described[2],
        ("e".into(), "Enum8('a' = 1, 'b' = 2, 'c' = 3)".into()),
        "{described:?}"
    );
    assert_eq!(
        select_rows(&mut session, "SELECT e FROM t ORDER BY id").await,
        vec![vec![LiteralValue::Enum {
            value: 1,
            name: "a".into(),
        }]]
    );

    ok(&mut session, "INSERT INTO t VALUES (2, 2, 'c')").await;
    assert_eq!(
        select_rows(&mut session, "SELECT e FROM t ORDER BY id").await,
        vec![
            vec![LiteralValue::Enum {
                value: 1,
                name: "a".into(),
            }],
            vec![LiteralValue::Enum {
                value: 3,
                name: "c".into(),
            }],
        ]
    );
}

/// T171/FR-CH-062: a value that does not fit the new type is a named `69`, and
/// the table keeps its old type and rows (no half-published schema).
#[tokio::test]
async fn out_of_range_value_refuses_and_changes_nothing() {
    let _guard = serial();
    let (engine, dir) = ch::open_engine().await;
    {
        let mut session = session_for(Arc::clone(&engine));
        ok(&mut session, DDL).await;
        ok(&mut session, "INSERT INTO t VALUES (1, 300, 'a')").await;

        let reply = execute_sql_async(&mut session, "ALTER TABLE t MODIFY COLUMN n UInt8").await;
        let error = exception(&reply);
        assert_eq!(error.code, 69, "{error:?}");
        assert_eq!(error.name, "ARGUMENT_OUT_OF_BOUND");

        let described = described_types(&mut session, "t").await;
        assert_eq!(described[1], ("n".into(), "UInt32".into()), "{described:?}");
        assert_eq!(
            select_rows(&mut session, "SELECT n FROM t").await,
            vec![vec![LiteralValue::UInt(300)]]
        );
    }

    // The failed attempt must not leave a durable record that poisons recovery.
    drop(engine);
    let engine = open_at(dir.path()).await;
    let mut session = session_for(engine);
    let described = described_types(&mut session, "t").await;
    assert_eq!(described[1], ("n".into(), "UInt32".into()), "{described:?}");
    assert_eq!(
        select_rows(&mut session, "SELECT n FROM t").await,
        vec![vec![LiteralValue::UInt(300)]]
    );
}

/// T171/FR-CH-062: a pair with no documented conversion is `53` at bind.
#[tokio::test]
async fn incompatible_change_is_refused_by_name() {
    let _guard = serial();
    let (engine, _dir) = ch::open_engine().await;
    let mut session = session_for(engine);
    ok(&mut session, DDL).await;

    let reply = execute_sql_async(&mut session, "ALTER TABLE t MODIFY COLUMN n Array(UInt8)").await;
    let error = exception(&reply);
    assert_eq!(error.code, 53, "{error:?}");
    assert_eq!(error.name, "TYPE_MISMATCH");

    let described = described_types(&mut session, "t").await;
    assert_eq!(described[1], ("n".into(), "UInt32".into()), "{described:?}");
}

/// Serialises tests that observe the process-wide failpoint environment.
/// The crash legs arm `SPACESTORAGE_TEST_FAILPOINT`, which every ALTER in this
/// binary reads, so even the non-crash legs take the lock.
static FAILPOINT: Mutex<()> = Mutex::new(());

fn serial() -> std::sync::MutexGuard<'static, ()> {
    FAILPOINT.lock().unwrap_or_else(|error| error.into_inner())
}

/// Arm one seam. The caller holds [`FAILPOINT`], so no other test is reading or
/// mutating the process environment concurrently.
#[cfg(feature = "ch-failpoints")]
fn arm_site(site: &str) {
    // SAFETY: the `FAILPOINT` mutex serialises every environment mutation in
    // this test binary.
    unsafe { std::env::set_var("SPACESTORAGE_TEST_FAILPOINT", site) };
}

#[cfg(feature = "ch-failpoints")]
fn disarm_site() {
    // SAFETY: see [`arm_site`]; the caller still holds the mutex.
    unsafe { std::env::remove_var("SPACESTORAGE_TEST_FAILPOINT") };
}

/// T171/FR-CH-062: a crash before the durable record keeps the old schema.
#[cfg(feature = "ch-failpoints")]
#[tokio::test]
async fn crash_before_record_keeps_old_schema() {
    let _guard = serial();
    let (engine, dir) = ch::open_engine().await;
    {
        let mut session = session_for(Arc::clone(&engine));
        ok(&mut session, DDL).await;
        ok(&mut session, "INSERT INTO t VALUES (1, 30, 'a')").await;

        arm_site(spacestorage_columnar::failpoint::site::S19_SCHEMA_BEFORE_PUBLISH);
        let reply = execute_sql_async(&mut session, "ALTER TABLE t MODIFY COLUMN n UInt64").await;
        disarm_site();
        assert!(
            matches!(reply, ClickHouseReply::Exception(_)),
            "the armed seam must abort the statement: {reply:?}"
        );
    }
    drop(engine);

    // No `AlterSchema` record exists, so boot keeps the old generation and
    // reaps the orphan parts the aborted statement wrote.
    let engine = open_at(dir.path()).await;
    let mut session = session_for(engine);
    let described = described_types(&mut session, "t").await;
    assert_eq!(described[1], ("n".into(), "UInt32".into()), "{described:?}");
    assert_eq!(
        select_rows(&mut session, "SELECT n FROM t").await,
        vec![vec![LiteralValue::UInt(30)]]
    );
}

/// T171/FR-CH-062: a crash after the durable record but before the part-set
/// publish is finished on boot from the recorded schema change.
#[cfg(feature = "ch-failpoints")]
#[tokio::test]
async fn crash_after_record_finishes_rewrite_on_boot() {
    let _guard = serial();
    let (engine, dir) = ch::open_engine().await;
    {
        let mut session = session_for(Arc::clone(&engine));
        ok(&mut session, DDL).await;
        ok(&mut session, "INSERT INTO t VALUES (1, 30, 'a')").await;

        arm_site(
            spacestorage_columnar::failpoint::site::S18_SCHEMA_AFTER_RECORD_BEFORE_REWRITE,
        );
        let reply = execute_sql_async(&mut session, "ALTER TABLE t MODIFY COLUMN n UInt64").await;
        disarm_site();
        assert!(
            matches!(reply, ClickHouseReply::Exception(_)),
            "the armed seam must abort the statement: {reply:?}"
        );
    }
    drop(engine);

    let engine = open_at(dir.path()).await;
    let mut session = session_for(engine);
    let described = described_types(&mut session, "t").await;
    assert_eq!(described[1], ("n".into(), "UInt64".into()), "{described:?}");
    assert_eq!(
        select_rows(&mut session, "SELECT n FROM t").await,
        vec![vec![LiteralValue::UInt(30)]]
    );
}

/// T171/FR-CH-062: a crash after the publish but before the catalog swap keeps
/// the new schema on boot (the record and the manifest agree).
#[cfg(feature = "ch-failpoints")]
#[tokio::test]
async fn crash_after_publish_keeps_new_schema() {
    let _guard = serial();
    let (engine, dir) = ch::open_engine().await;
    {
        let mut session = session_for(Arc::clone(&engine));
        ok(&mut session, DDL).await;
        ok(&mut session, "INSERT INTO t VALUES (1, 30, 'a')").await;

        arm_site(
            spacestorage_columnar::failpoint::site::S20_SCHEMA_AFTER_PUBLISH_BEFORE_CATALOG,
        );
        let reply = execute_sql_async(&mut session, "ALTER TABLE t MODIFY COLUMN n UInt64").await;
        disarm_site();
        assert!(
            matches!(reply, ClickHouseReply::Exception(_)),
            "the armed seam must abort the statement: {reply:?}"
        );
    }
    drop(engine);

    let engine = open_at(dir.path()).await;
    let mut session = session_for(engine);
    let described = described_types(&mut session, "t").await;
    assert_eq!(described[1], ("n".into(), "UInt64".into()), "{described:?}");
    assert_eq!(
        select_rows(&mut session, "SELECT n FROM t").await,
        vec![vec![LiteralValue::UInt(30)]]
    );
}
