//! `025` T193 gate: `MATERIALIZED VIEW … TO target AS SELECT …` triggers on
//! `INSERT`, executes through the shared planner, and makes the source block and
//! every derived target block one durable transaction (`FR-CH-156/158`).
//!
//! The latch that matters here is atomicity: a failed trigger leaves the source
//! insert with nothing durable, and replaying the same source block never writes
//! the derived row twice.

#![cfg(feature = "ch-surface")]

mod support;

use support::ch;

use std::collections::BTreeMap;
use std::sync::Arc;

use spacestorage_columnar::engine::{ColumnarEngine, ColumnarEngineConfig};
use spacestorage_columnar::plain::{encode_column, BlockColumn};
use spacestorage_columnar::recovery::replay;
use spacestorage_columnar::wal::{
    Ccp1Body, Ccp1Record, DerivedInsert, InsertBlock, InsertTransaction,
};
use spacestorage_query::capability::ColumnarResult;
use spacestorage_query::columnar_ir::{
    ColumnarTableInfo, MATERIALIZED_VIEW_ENGINE, MV_PLAN_KEY, MV_SELECT_KEY, MV_SOURCE_KEY,
    MV_TARGET_KEY, VIEW_ENGINE,
};
use spacestorage_query::relational::LiteralValue;
use spacestorage_types::ValueDomain;
use uuid::Uuid;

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

async fn select(
    engine: &Arc<ColumnarEngine>,
    descriptor: &ColumnarTableInfo,
    sql: &str,
) -> ColumnarResult {
    let plan = ch::plan_for(sql, descriptor, "default", "default").unwrap();
    ch::run(engine, plan).await.unwrap()
}

async fn create_view(engine: &Arc<ColumnarEngine>, sql: &str) {
    let tables = ch::catalog_tables(engine, "default");
    let resolver = ch::MapResolver::new(&tables);
    let plan = ch::plan_with_resolver(sql, &resolver, "default", "default").unwrap();
    ch::run(engine, plan).await.unwrap();
}

async fn create_mv(engine: &Arc<ColumnarEngine>, sql: &str) {
    let tables = ch::catalog_tables(engine, "default");
    let resolver = ch::MapResolver::new(&tables);
    let plan = ch::plan_with_resolver(sql, &resolver, "default", "default").unwrap();
    ch::run(engine, plan).await.unwrap();
}

fn ids(result: &ColumnarResult) -> Vec<u64> {
    ch::result_rows(result)
        .iter()
        .map(|row| match &row[0] {
            LiteralValue::UInt(value) => *value,
            other => panic!("not a UInt: {other:?}"),
        })
        .collect()
}

/// One `UInt64` WAL block, used only by the replay-twice unit check.
fn block(block_seq: u64, values: &[u64]) -> InsertBlock {
    let rows: Vec<LiteralValue> = values.iter().map(|value| LiteralValue::UInt(*value)).collect();
    InsertBlock {
        block_seq,
        schema_version: 1,
        partition_id: "p".into(),
        row_count: values.len() as u32,
        columns: BTreeMap::from([(
            0u16,
            BlockColumn {
                column_id: 0,
                domain: ValueDomain::Uint64,
                plain: encode_column(ValueDomain::Uint64, &rows).unwrap(),
                nulls: None,
            },
        )]),
        min_ts: None,
        max_ts: None,
    }
}

async fn fixture() -> (
    Arc<ColumnarEngine>,
    tempfile::TempDir,
    ColumnarTableInfo,
    ColumnarTableInfo,
) {
    let (engine, dir) = ch::open_engine().await;
    let source = create_table(
        &engine,
        "CREATE TABLE src (id UInt64, s String) ENGINE = MergeTree() ORDER BY id",
        "src",
    )
    .await;
    let target = create_table(
        &engine,
        "CREATE TABLE dst (id UInt64) ENGINE = MergeTree() ORDER BY id",
        "dst",
    )
    .await;
    create_mv(
        &engine,
        "CREATE MATERIALIZED VIEW mv TO dst AS SELECT id FROM src",
    )
    .await;
    (engine, dir, source, target)
}

/// T193: `INSERT` into the single source executes the stored trigger over the
/// source block and writes only the projected/filtered rows to the target.
#[tokio::test]
async fn insert_triggers_the_shared_planner_and_writes_the_target() {
    let (engine, _dir, source, target) = fixture().await;

    insert(
        &engine,
        &source,
        "INSERT INTO src VALUES (1, 'a'), (2, 'b'), (3, 'c')",
    )
    .await;
    assert_eq!(ids(&select(&engine, &target, "SELECT id FROM dst ORDER BY id").await), vec![1, 2, 3]);

    insert(&engine, &source, "INSERT INTO src VALUES (4, 'd')").await;
    assert_eq!(
        ids(&select(&engine, &target, "SELECT id FROM dst ORDER BY id").await),
        vec![1, 2, 3, 4]
    );

    // A second view over the same source with its own filter projects only what
    // its stored query allows; both targets stay independent.
    let extra = create_table(
        &engine,
        "CREATE TABLE dst2 (id UInt64) ENGINE = MergeTree() ORDER BY id",
        "dst2",
    )
    .await;
    create_mv(
        &engine,
        "CREATE MATERIALIZED VIEW mv2 TO dst2 AS SELECT id FROM src WHERE id >= 3",
    )
    .await;
    insert(&engine, &source, "INSERT INTO src VALUES (5, 'e')").await;
    assert_eq!(
        ids(&select(&engine, &extra, "SELECT id FROM dst2 ORDER BY id").await),
        vec![5],
        "mv2 triggers only on inserts after it was created; it does not backfill"
    );
}

/// T193: the descriptor carries the source, target, canonical query and lowered
/// plan; `SELECT` from the view and writes to it are refused by name.
#[tokio::test]
async fn catalog_metadata_and_refusals_name_the_materialized_view() {
    let (engine, _dir, _source, _target) = fixture().await;
    let view = engine
        .catalog()
        .lookup("default", Some("default"), "mv")
        .unwrap();

    assert_eq!(view.engine, MATERIALIZED_VIEW_ENGINE);
    assert_eq!(view.mv_source(), Some("default.src"));
    assert_eq!(view.mv_target(), Some("default.dst"));
    assert_eq!(
        view.settings.get(MV_SOURCE_KEY).map(String::as_str),
        Some("default.src")
    );
    assert_eq!(
        view.settings.get(MV_TARGET_KEY).map(String::as_str),
        Some("default.dst")
    );
    assert!(view
        .settings
        .get(MV_SELECT_KEY)
        .is_some_and(|query| query.to_ascii_lowercase().contains("select")));
    let plan = view.settings.get(MV_PLAN_KEY).expect("lowered trigger plan");
    serde_json::from_str::<spacestorage_query::relational::RelationalNode>(plan)
        .expect("the stored trigger plan must be a real lowered plan");
    assert!(
        view.create_query
            .starts_with("CREATE MATERIALIZED VIEW default.mv TO default.dst AS "),
        "{}",
        view.create_query
    );

    let tables = ch::catalog_tables(&engine, "default");
    let resolver = ch::MapResolver::new(&tables);

    let error = ch::plan_with_resolver("SELECT id FROM mv", &resolver, "default", "default")
        .unwrap_err();
    assert_eq!(error.code, 48, "{error}");
    assert!(
        error.message.contains("MaterializedView"),
        "{}",
        error.message
    );

    for sql in [
        "INSERT INTO mv VALUES (9)",
        "TRUNCATE TABLE mv",
    ] {
        let error = ch::plan_with_resolver(sql, &resolver, "default", "default").unwrap_err();
        assert_eq!(error.code, 48, "{sql}: {error}");
        assert!(
            error.message.contains("MaterializedView"),
            "{sql}: {}",
            error.message
        );
    }
}

/// T193: a trigger that fails after the source block was built leaves the source
/// insert with nothing durable. The target is recreated with an incompatible
/// column so the trigger's own encoding step is what fails.
#[tokio::test]
async fn a_failed_trigger_leaves_the_source_insert_undurable() {
    let (engine, dir, source, target) = fixture().await;
    insert(&engine, &source, "INSERT INTO src VALUES (1, 'a')").await;

    // Drop and recreate the target with a `String` column: the trigger still
    // resolves a live target, but its `UInt64` output cannot be encoded into it.
    let plan = ch::plan_for("DROP TABLE dst", &target, "default", "default").unwrap();
    ch::run(&engine, plan).await.unwrap();
    let broken = create_table(
        &engine,
        "CREATE TABLE dst (s String) ENGINE = MergeTree() ORDER BY s",
        "dst",
    )
    .await;

    let plan = ch::plan_for("INSERT INTO src VALUES (2, 'b')", &source, "default", "default")
        .unwrap();
    let error = ch::run(&engine, plan).await.unwrap_err();
    let message = format!("{error:?}").to_ascii_lowercase();
    assert!(
        message.contains("materialized") || message.contains("mismatch") || message.contains("domain"),
        "the failure must name the trigger path, not vanish: {error:?}"
    );

    // The source row is not visible: the failed statement never appended.
    assert_eq!(
        ids(&select(&engine, &source, "SELECT id FROM src ORDER BY id").await),
        vec![1]
    );
    assert_eq!(
        ch::result_rows(&select(&engine, &broken, "SELECT s FROM dst").await).len(),
        0,
        "no derived row may survive a failed trigger"
    );

    // A clean restart proves nothing reached the WAL.
    drop(engine);
    let reopened = ColumnarEngine::open(dir.path().to_path_buf(), ColumnarEngineConfig::default())
        .await
        .unwrap();
    let recovered = reopened
        .catalog()
        .lookup("default", Some("default"), "src")
        .unwrap();
    assert_eq!(
        ids(&select(&reopened, &recovered, "SELECT id FROM src ORDER BY id").await),
        vec![1],
        "the failed source block must not be durable"
    );
}

/// T193: replaying the same source block — across restarts and in a direct
/// re-replay — writes each derived target block once per `block_seq`.
#[tokio::test]
async fn replaying_the_same_source_block_does_not_duplicate_target_rows() {
    let (engine, dir, source, target) = fixture().await;
    insert(
        &engine,
        &source,
        "INSERT INTO src VALUES (1, 'a'), (2, 'b')",
    )
    .await;
    assert_eq!(
        ids(&select(&engine, &target, "SELECT id FROM dst ORDER BY id").await),
        vec![1, 2]
    );

    drop(engine);
    let engine = ColumnarEngine::open(dir.path().to_path_buf(), ColumnarEngineConfig::default())
        .await
        .unwrap();
    let source = engine
        .catalog()
        .lookup("default", Some("default"), "src")
        .unwrap();
    let target = engine
        .catalog()
        .lookup("default", Some("default"), "dst")
        .unwrap();
    assert_eq!(
        ids(&select(&engine, &source, "SELECT id FROM src ORDER BY id").await),
        vec![1, 2]
    );
    assert_eq!(
        ids(&select(&engine, &target, "SELECT id FROM dst ORDER BY id").await),
        vec![1, 2],
        "the first restart replays the transaction once"
    );

    drop(engine);
    let engine = ColumnarEngine::open(dir.path().to_path_buf(), ColumnarEngineConfig::default())
        .await
        .unwrap();
    let target = engine
        .catalog()
        .lookup("default", Some("default"), "dst")
        .unwrap();
    assert_eq!(
        ids(&select(&engine, &target, "SELECT id FROM dst ORDER BY id").await),
        vec![1, 2],
        "a second restart must not duplicate the derived block"
    );
}

/// T193: the transaction carries the derived block's own `block_seq`; replaying
/// the identical record twice keeps one target block and quarantines nothing.
#[test]
fn the_same_insert_transaction_replayed_twice_keeps_one_target_block() {
    let source_id = Uuid::from_u128(0x51);
    let target_id = Uuid::from_u128(0x52);
    let record = Ccp1Record {
        table_id: source_id,
        command_id: Uuid::from_u128(1),
        lsn: 7,
        body: Ccp1Body::InsertTransaction(InsertTransaction {
            source: block(1, &[1, 2]),
            derived: vec![DerivedInsert {
                table_id: target_id,
                block: block(1, &[10, 20]),
            }],
        }),
    };

    let outcome = replay(target_id, None, &[record.clone(), record.clone()]);
    assert_eq!(outcome.blocks.len(), 1, "one target block for one block_seq");
    assert_eq!(outcome.blocks[0].block_seq, 1);
    assert_eq!(outcome.blocks[0].row_count, 2);
    assert!(
        outcome.quarantined.is_empty(),
        "the same record replayed twice is idempotent, not a conflict"
    );

    let source = replay(source_id, None, &[record.clone(), record.clone()]);
    assert_eq!(source.blocks.len(), 1);
    assert_eq!(source.blocks[0].block_seq, 1);
}

/// T193: unsupported materialized-view forms are refused by name at the layer
/// that owns them, never accepted and ignored.
#[tokio::test]
async fn unsupported_materialized_view_forms_are_refused_by_name() {
    let (engine, _dir, _source, _target) = fixture().await;
    create_view(&engine, "CREATE VIEW v AS SELECT id FROM src").await;
    let tables = ch::catalog_tables(&engine, "default");

    for (sql, needle) in [
        (
            "CREATE MATERIALIZED VIEW bad ENGINE = MergeTree() ORDER BY id AS SELECT id FROM src",
            "engine",
        ),
        (
            "CREATE MATERIALIZED VIEW bad AS SELECT id FROM src",
            "to target",
        ),
        (
            "CREATE OR REPLACE MATERIALIZED VIEW bad TO dst AS SELECT id FROM src",
            "or replace",
        ),
    ] {
        let error = spacestorage_chsql::parse(sql).unwrap_err();
        assert_eq!(error.code, 48, "{sql}: {error}");
        assert!(
            error.message.to_ascii_lowercase().contains(needle),
            "{sql}: {}",
            error.message
        );
    }

    let resolver = ch::MapResolver::new(&tables);
    for (sql, needle) in [
        (
            "CREATE MATERIALIZED VIEW bad TO src AS SELECT id FROM src",
            "differ",
        ),
        (
            "CREATE MATERIALIZED VIEW bad TO v AS SELECT id FROM src",
            "target",
        ),
        (
            "CREATE MATERIALIZED VIEW bad TO dst AS SELECT id FROM v",
            "source",
        ),
        (
            "CREATE MATERIALIZED VIEW bad TO dst AS SELECT a.id FROM src AS a JOIN src AS b ON a.id = b.id",
            "one source table",
        ),
    ] {
        let error = ch::plan_with_resolver(sql, &resolver, "default", "default").unwrap_err();
        assert_eq!(error.code, 48, "{sql}: {error}");
        assert!(
            error.message.to_ascii_lowercase().contains(needle),
            "{sql}: {}",
            error.message
        );
    }

    // The fixture view and refusals did not disturb the live metadata.
    let view = engine
        .catalog()
        .lookup("default", Some("default"), "mv")
        .unwrap();
    assert_eq!(view.engine, MATERIALIZED_VIEW_ENGINE);
    assert_eq!(view.mv_source(), Some("default.src"));
    assert_eq!(
        engine
            .catalog()
            .lookup("default", Some("default"), "v")
            .unwrap()
            .engine,
        VIEW_ENGINE
    );
}
