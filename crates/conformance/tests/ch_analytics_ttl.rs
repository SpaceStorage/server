//! `025` T156 gate: TTL delete, recompress and move-to-volume against the
//! declared time column and time zone.
//!
//! A pass publishes one new manifest generation and defers unlinking the old
//! parts, so a reader that pinned the previous generation can still finish. The
//! next pass reaps those inputs.

#![cfg(feature = "ch-analytics")]

mod support;

use support::ch;

use std::path::{Path, PathBuf};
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
    rows(&execute_sql_async(session, sql).await)
}

fn table_dir(root: &Path) -> PathBuf {
    let mut dirs: Vec<PathBuf> = std::fs::read_dir(root.join("tables"))
        .unwrap()
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .filter(|path| path.is_dir())
        .collect();
    dirs.sort();
    assert_eq!(dirs.len(), 1, "one table expected: {dirs:?}");
    dirs.pop().unwrap()
}

fn part_files(dir: &Path) -> Vec<PathBuf> {
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, out);
            } else if path
                .file_name()
                .and_then(|name| name.to_str())
                .map(|name| name.ends_with(".part"))
                .unwrap_or(false)
            {
                out.push(path);
            }
        }
    }
    let mut out = Vec::new();
    walk(dir, &mut out);
    out.sort();
    out
}

async fn active_part_name(session: &mut SessionState, table: &str) -> String {
    let rows = select_rows(
        session,
        &format!("SELECT part_name FROM system.parts WHERE table = '{table}'"),
    )
    .await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    match &rows[0][0] {
        LiteralValue::String(name) => name.clone(),
        other => panic!("part_name: {other:?}"),
    }
}

/// T156: `DELETE` removes exactly the expired rows, keeps the rest, and the old
/// part stays readable until the next pass reaps it.
#[tokio::test]
async fn ttl_delete_removes_expired_rows_and_defers_input_unlink() {
    let (engine, dir) = ch::open_engine().await;
    let mut session = session_for(engine);
    ok(
        &mut session,
        "CREATE TABLE ttl_d (d Date, id UInt64) ENGINE = MergeTree() ORDER BY id \
         TTL d + INTERVAL 1 DAY DELETE",
    )
    .await;
    ok(
        &mut session,
        "INSERT INTO ttl_d VALUES ('1970-01-02', 1), ('1970-01-03', 2), ('2100-01-01', 3)",
    )
    .await;
    assert_eq!(select_rows(&mut session, "SELECT count() FROM ttl_d").await[0][0], LiteralValue::UInt(3));

    let table = table_dir(dir.path());
    let before = part_files(&table);
    assert_eq!(before.len(), 1, "{before:?}");

    ok(&mut session, "ALTER TABLE ttl_d MATERIALIZE TTL").await;
    assert_eq!(
        select_rows(&mut session, "SELECT id FROM ttl_d ORDER BY id").await,
        vec![vec![LiteralValue::UInt(3)]],
        "only the unexpired row remains"
    );
    assert_eq!(
        select_rows(&mut session, "SELECT part_name FROM system.parts WHERE table = 'ttl_d'").await.len(),
        1
    );
    let after = part_files(&table);
    assert_eq!(
        after.len(),
        2,
        "the replaced input must be deferred, not unlinked with the publish: {after:?}"
    );

    // The next pass reaps the deferred input before doing anything else.
    ok(&mut session, "ALTER TABLE ttl_d MATERIALIZE TTL").await;
    let reaped = part_files(&table);
    assert_eq!(reaped.len(), 1, "{reaped:?}");
    assert!(!before[0].exists(), "the old input is gone after the next pass");
    assert_eq!(reaped[0], table.join(active_part_name(&mut session, "ttl_d").await));
}

/// T156: `RECOMPRESS CODEC` rewrites the part with the declared codec and is
/// idempotent: a second pass does not rewrite it again.
#[tokio::test]
async fn ttl_recompress_rewrites_once_with_the_declared_codec() {
    let (engine, dir) = ch::open_engine().await;
    let mut session = session_for(engine);
    ok(
        &mut session,
        "CREATE TABLE ttl_c (d Date, id UInt64) ENGINE = MergeTree() ORDER BY id \
         TTL d + INTERVAL 1 DAY RECOMPRESS CODEC('ZSTD')",
    )
    .await;
    ok(
        &mut session,
        "INSERT INTO ttl_c VALUES ('1970-01-02', 1), ('1970-01-03', 2)",
    )
    .await;
    let table = table_dir(dir.path());
    let before = part_files(&table);
    assert_eq!(before.len(), 1);
    let before_bytes = std::fs::read(&before[0]).unwrap();

    ok(&mut session, "ALTER TABLE ttl_c MATERIALIZE TTL").await;
    assert_eq!(
        select_rows(&mut session, "SELECT id FROM ttl_c ORDER BY id").await,
        vec![vec![LiteralValue::UInt(1)], vec![LiteralValue::UInt(2)]],
        "recompress keeps every row"
    );
    let name = active_part_name(&mut session, "ttl_c").await;
    let compressed = table.join(&name);
    assert!(compressed.exists(), "{compressed:?}");
    let compressed_bytes = std::fs::read(&compressed).unwrap();
    assert_ne!(
        before_bytes, compressed_bytes,
        "the new part must carry the declared codec"
    );

    // A second pass sees the same codec and leaves the part alone.
    ok(&mut session, "ALTER TABLE ttl_c MATERIALIZE TTL").await;
    assert_eq!(
        active_part_name(&mut session, "ttl_c").await,
        name,
        "recompress must not rewrite an already-compressed part"
    );
    assert_eq!(std::fs::read(&compressed).unwrap(), compressed_bytes);
    assert_eq!(part_files(&table).len(), 1, "the input was reaped");
}

/// T156: `TO VOLUME` relocates the part, the manifest keeps the logical
/// partition, reads still resolve the subdirectory and the move is idempotent.
#[tokio::test]
async fn ttl_move_to_volume_relocates_without_losing_rows() {
    let (engine, dir) = ch::open_engine().await;
    let mut session = session_for(Arc::clone(&engine));
    ok(
        &mut session,
        "CREATE TABLE ttl_v (d Date, id UInt64) ENGINE = MergeTree() ORDER BY id \
         TTL d + INTERVAL 1 DAY TO VOLUME 'cold'",
    )
    .await;
    ok(
        &mut session,
        "INSERT INTO ttl_v VALUES ('1970-01-02', 1), ('1970-01-03', 2)",
    )
    .await;
    let table = table_dir(dir.path());

    ok(&mut session, "ALTER TABLE ttl_v MATERIALIZE TTL").await;
    let name = active_part_name(&mut session, "ttl_v").await;
    assert!(
        name.starts_with("volume_cold/"),
        "the part must live under the declared volume: {name}"
    );
    assert!(table.join(&name).exists(), "{name} is not on disk");
    assert_eq!(
        select_rows(&mut session, "SELECT id FROM ttl_v ORDER BY id").await,
        vec![vec![LiteralValue::UInt(1)], vec![LiteralValue::UInt(2)]],
        "relocation must not lose rows"
    );

    ok(&mut session, "ALTER TABLE ttl_v MATERIALIZE TTL").await;
    assert_eq!(
        active_part_name(&mut session, "ttl_v").await,
        name,
        "the second pass must not move the part again"
    );

    // A restart resolves the subdirectory from the manifest.
    drop(session);
    drop(engine);
    let engine = ColumnarEngine::open(dir.path().to_path_buf(), ColumnarEngineConfig::default())
        .await
        .unwrap();
    let mut session = session_for(engine);
    assert_eq!(
        select_rows(&mut session, "SELECT id FROM ttl_v ORDER BY id").await,
        vec![vec![LiteralValue::UInt(1)], vec![LiteralValue::UInt(2)]]
    );
}

/// T156: the time zone is declared by DDL and a calendar unit that needs a true
/// calendar is refused rather than silently treated as 30 days.
#[tokio::test]
async fn ttl_timezone_is_declared_and_month_is_refused() {
    let (engine, _dir) = ch::open_engine().await;
    let catalog = Arc::clone(&engine);
    let mut session = session_for(engine);
    ok(
        &mut session,
        "CREATE TABLE ttl_tz (d Date, id UInt64) ENGINE = MergeTree() ORDER BY id \
         TTL d + INTERVAL 1 DAY DELETE SETTINGS TTL_TIMEZONE = '+03:00'",
    )
    .await;
    let table = catalog
        .catalog()
        .lookup("default", Some("default"), "ttl_tz")
        .unwrap();
    assert_eq!(table.ttl_timezone(), "+03:00");

    let error = ch::plan_for(
        "CREATE TABLE bad_month (d Date, id UInt64) ENGINE = MergeTree() ORDER BY id \
         TTL d + INTERVAL 1 MONTH DELETE",
        &ch::stub("bad_month"),
        "default",
        "default",
    )
    .unwrap_err();
    assert_eq!(error.code, 36, "{error}");
    assert!(
        error.message.to_ascii_lowercase().contains("month"),
        "{error}"
    );
}
