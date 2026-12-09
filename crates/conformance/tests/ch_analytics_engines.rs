//! `025` T157 gate: the remaining table engines.
//!
//! The engines this wave actually owns are exercised end to end:
//!
//! * `ReplacingMergeTree`, `SummingMergeTree`, `CollapsingMergeTree` and
//!   `VersionedCollapsingMergeTree` fold rows for `FINAL` and for a background
//!   merge through one shared implementation;
//! * `Log`, `TinyLog` and `StripeLog` store rows in insertion order and never
//!   run a background merge;
//! * `Null` accepts inserts and reads as empty;
//! * `AggregatingMergeTree` keeps one row per sort key and `GraphiteMergeTree`
//!   rolls rows up inside a minute bucket, both on `FINAL` and on merge;
//! * `Memory`, `Set`, `Join` and `Buffer` keep rows in memory only, with the
//!   documented dedupe and threshold-forwarding semantics.
//!
//! Engines this wave does not build (`ReplicatedMergeTree`, `Kafka`, …) are
//! refused by name (`48`) rather than aliased to `MergeTree`.

#![cfg(feature = "ch-analytics")]

mod support;

use support::ch;

use std::sync::{Arc, RwLock};

use spacestorage_columnar::engine::{ColumnarEngine, ColumnarEngineConfig};
use spacestorage_handler_clickhouse::{
    execute_sql_async, ClickHouseReply, SessionState, WireException,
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

fn exception(reply: &ClickHouseReply) -> WireException {
    match reply {
        ClickHouseReply::Exception(exception) => exception.clone(),
        other => panic!("expected an exception, got {other:?}"),
    }
}

/// T157: `ReplacingMergeTree` keeps the highest version per sort key.
#[tokio::test]
async fn replacing_merge_tree_deduplicates_by_version_for_final_and_merge() {
    let (engine, _dir) = ch::open_engine().await;
    let mut session = session_for(Arc::clone(&engine));
    ok(
        &mut session,
        "CREATE TABLE r (id UInt64, ver UInt64, name String) \
         ENGINE = ReplacingMergeTree(ver) ORDER BY id",
    )
    .await;
    ok(
        &mut session,
        "INSERT INTO r VALUES (1, 1, 'old'), (1, 2, 'new'), (2, 1, 'b')",
    )
    .await;

    // Without FINAL every stored row is still visible.
    assert_eq!(
        select_rows(&mut session, "SELECT id, name FROM r ORDER BY id, name").await.len(),
        3
    );
    assert_eq!(
        select_rows(&mut session, "SELECT id, name FROM r FINAL ORDER BY id").await,
        vec![
            vec![LiteralValue::UInt(1), LiteralValue::String("new".into())],
            vec![LiteralValue::UInt(2), LiteralValue::String("b".into())],
        ]
    );

    // The background merge applies the same rule, so the raw read is folded too.
    assert!(engine.merge_once("default", "r").await.unwrap());
    assert_eq!(
        select_rows(&mut session, "SELECT id, name FROM r ORDER BY id").await,
        vec![
            vec![LiteralValue::UInt(1), LiteralValue::String("new".into())],
            vec![LiteralValue::UInt(2), LiteralValue::String("b".into())],
        ],
        "ReplacingMergeTree must not alias the plain merge"
    );
}

/// T157: `SummingMergeTree` sums the numeric non-key columns.
#[tokio::test]
async fn summing_merge_tree_sums_numeric_columns_for_final_and_merge() {
    let (engine, _dir) = ch::open_engine().await;
    let mut session = session_for(Arc::clone(&engine));
    ok(
        &mut session,
        "CREATE TABLE s (id UInt64, n UInt64, m Int64, label String) \
         ENGINE = SummingMergeTree() ORDER BY id",
    )
    .await;
    ok(
        &mut session,
        "INSERT INTO s VALUES (1, 10, -1, 'x'), (1, 5, -2, 'y'), (2, 7, 3, 'z')",
    )
    .await;
    assert_eq!(
        select_rows(&mut session, "SELECT id, n, m, label FROM s FINAL ORDER BY id").await,
        vec![
            vec![
                LiteralValue::UInt(1),
                LiteralValue::UInt(15),
                LiteralValue::Int(-3),
                LiteralValue::String("x".into()),
            ],
            vec![
                LiteralValue::UInt(2),
                LiteralValue::UInt(7),
                LiteralValue::Int(3),
                LiteralValue::String("z".into()),
            ],
        ]
    );

    assert!(engine.merge_once("default", "s").await.unwrap());
    assert_eq!(
        select_rows(&mut session, "SELECT id, n, m FROM s ORDER BY id").await,
        vec![
            vec![LiteralValue::UInt(1), LiteralValue::UInt(15), LiteralValue::Int(-3)],
            vec![LiteralValue::UInt(2), LiteralValue::UInt(7), LiteralValue::Int(3)],
        ]
    );
}

/// T157: `CollapsingMergeTree` pairs a `+1` row with a `-1` row and removes
/// the pair. A part whose rows all collapse publishes no output at all.
#[tokio::test]
async fn collapsing_merge_tree_removes_paired_rows() {
    let (engine, _dir) = ch::open_engine().await;
    let mut session = session_for(Arc::clone(&engine));
    ok(
        &mut session,
        "CREATE TABLE c (id UInt64, sign Int8, v Int64) \
         ENGINE = CollapsingMergeTree(sign) ORDER BY id",
    )
    .await;
    ok(&mut session, "INSERT INTO c VALUES (1, 1, 10)").await;
    ok(&mut session, "INSERT INTO c VALUES (2, 1, 20)").await;
    ok(&mut session, "INSERT INTO c VALUES (1, -1, 10)").await;
    ok(&mut session, "INSERT INTO c VALUES (2, -1, 20)").await;

    assert_eq!(
        select_rows(&mut session, "SELECT id, sign, v FROM c FINAL ORDER BY id").await,
        Vec::<Vec<LiteralValue>>::new(),
        "both rows are cancelled"
    );

    // The merge folds every row away: the inputs disappear and no part is
    // written. The table still answers with zero rows.
    assert!(engine.merge_once("default", "c").await.unwrap());
    assert!(select_rows(&mut session, "SELECT id FROM c").await.is_empty());
    assert!(select_rows(&mut session, "SELECT part_name FROM system.parts WHERE table = 'c'")
        .await
        .is_empty());
}

/// T157: `VersionedCollapsingMergeTree` collapses only rows with the same key
/// **and** version; a newer version survives.
#[tokio::test]
async fn versioned_collapsing_merge_tree_keeps_newer_versions() {
    let (engine, _dir) = ch::open_engine().await;
    let mut session = session_for(engine);
    ok(
        &mut session,
        "CREATE TABLE vc (id UInt64, sign Int8, ver UInt64, v Int64) \
         ENGINE = VersionedCollapsingMergeTree(sign, ver) ORDER BY id",
    )
    .await;
    ok(
        &mut session,
        "INSERT INTO vc VALUES (1, 1, 1, 10), (1, -1, 1, 10), (1, 1, 2, 20), (2, 1, 1, 30)",
    )
    .await;
    assert_eq!(
        select_rows(&mut session, "SELECT id, sign, ver, v FROM vc FINAL ORDER BY id").await,
        vec![
            vec![
                LiteralValue::UInt(1),
                LiteralValue::Int(1),
                LiteralValue::UInt(2),
                LiteralValue::Int(20),
            ],
            vec![
                LiteralValue::UInt(2),
                LiteralValue::Int(1),
                LiteralValue::UInt(1),
                LiteralValue::Int(30),
            ],
        ]
    );
}

/// T157: the log family stores rows, keeps insertion order and never merges.
#[tokio::test]
async fn log_engines_store_rows_without_a_sort_key_or_background_merge() {
    let (engine, _dir) = ch::open_engine().await;
    let mut session = session_for(Arc::clone(&engine));
    for engine_name in ["Log", "TinyLog", "StripeLog"] {
        let table = format!("l_{}", engine_name.to_ascii_lowercase());
        ok(
            &mut session,
            &format!("CREATE TABLE {table} (id UInt64, s String) ENGINE = {engine_name}"),
        )
        .await;
        ok(
            &mut session,
            &format!("INSERT INTO {table} VALUES (3, 'c'), (1, 'a'), (2, 'b')"),
        )
        .await;
        assert_eq!(
            select_rows(
                &mut session,
                &format!("SELECT id, s FROM {table} ORDER BY id"),
            )
            .await,
            vec![
                vec![LiteralValue::UInt(1), LiteralValue::String("a".into())],
                vec![LiteralValue::UInt(2), LiteralValue::String("b".into())],
                vec![LiteralValue::UInt(3), LiteralValue::String("c".into())],
            ],
            "{engine_name} must read its rows"
        );
        assert!(
            !engine.merge_once("default", &table).await.unwrap(),
            "{engine_name} must not run a background merge"
        );
    }
}

/// T157: `Null` accepts the batch and stores nothing.
#[tokio::test]
async fn null_engine_discards_inserts_and_reads_empty() {
    let (engine, _dir) = ch::open_engine().await;
    let mut session = session_for(engine);
    ok(&mut session, "CREATE TABLE n (id UInt64) ENGINE = Null").await;
    ok(&mut session, "INSERT INTO n VALUES (1), (2), (3)").await;
    assert_eq!(
        select_rows(&mut session, "SELECT count() FROM n").await[0][0],
        LiteralValue::UInt(0)
    );
    assert!(select_rows(&mut session, "SELECT part_name FROM system.parts WHERE table = 'n'")
        .await
        .is_empty());
}

/// T157: `AggregatingMergeTree` keeps one row per `ORDER BY` key; `FINAL` and a
/// background merge produce the same folded set.
#[tokio::test]
async fn aggregating_merge_tree_keeps_one_row_per_key_on_final_and_merge() {
    let (engine, _dir) = ch::open_engine().await;
    let mut session = session_for(Arc::clone(&engine));
    ok(
        &mut session,
        "CREATE TABLE ag (id UInt64, v UInt64) \
         ENGINE = AggregatingMergeTree() ORDER BY id",
    )
    .await;
    ok(
        &mut session,
        "INSERT INTO ag VALUES (1, 10), (1, 20), (2, 30)",
    )
    .await;

    assert_eq!(
        select_rows(&mut session, "SELECT id, v FROM ag ORDER BY id, v").await.len(),
        3,
        "rows are stored verbatim until the final state is requested"
    );
    assert_eq!(
        select_rows(&mut session, "SELECT id, v FROM ag FINAL ORDER BY id").await,
        vec![
            vec![LiteralValue::UInt(1), LiteralValue::UInt(10)],
            vec![LiteralValue::UInt(2), LiteralValue::UInt(30)],
        ],
        "AggregatingMergeTree keeps the first row per key"
    );

    assert!(engine.merge_once("default", "ag").await.unwrap());
    assert_eq!(
        select_rows(&mut session, "SELECT id, v FROM ag ORDER BY id").await,
        vec![
            vec![LiteralValue::UInt(1), LiteralValue::UInt(10)],
            vec![LiteralValue::UInt(2), LiteralValue::UInt(30)],
        ],
        "the merge applies the same per-key fold"
    );
}

/// T157: `GraphiteMergeTree` rolls rows of one series up inside a 60-second
/// bucket, summing numeric non-key columns.
#[tokio::test]
async fn graphite_merge_tree_rolls_up_within_a_minute_bucket() {
    let (engine, _dir) = ch::open_engine().await;
    let mut session = session_for(Arc::clone(&engine));
    ok(
        &mut session,
        "CREATE TABLE gr (time DateTime, series String, value UInt64) \
         ENGINE = GraphiteMergeTree('default') ORDER BY (series, time)",
    )
    .await;
    ok(
        &mut session,
        "INSERT INTO gr VALUES \
         ('2026-01-02 03:04:05', 'a', 1), \
         ('2026-01-02 03:04:10', 'a', 2), \
         ('2026-01-02 03:05:05', 'a', 5)",
    )
    .await;

    assert_eq!(
        select_rows(&mut session, "SELECT time, series, value FROM gr FINAL ORDER BY time").await,
        vec![
            vec![
                LiteralValue::DateTime(1_767_323_045),
                LiteralValue::String("a".into()),
                LiteralValue::UInt(3),
            ],
            vec![
                LiteralValue::DateTime(1_767_323_105),
                LiteralValue::String("a".into()),
                LiteralValue::UInt(5),
            ],
        ],
        "two rows in the same minute sum; the next minute stays separate"
    );

    assert!(engine.merge_once("default", "gr").await.unwrap());
    assert_eq!(
        select_rows(&mut session, "SELECT time, series, value FROM gr ORDER BY time").await,
        vec![
            vec![
                LiteralValue::DateTime(1_767_323_045),
                LiteralValue::String("a".into()),
                LiteralValue::UInt(3),
            ],
            vec![
                LiteralValue::DateTime(1_767_323_105),
                LiteralValue::String("a".into()),
                LiteralValue::UInt(5),
            ],
        ],
        "the merge applies the same minute roll-up"
    );
}

/// T157: `Memory` serves its rows while the process lives, owns no parts, and
/// loses everything on restart (the documented in-memory contract).
#[tokio::test]
async fn memory_engine_serves_rows_until_restart() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().to_path_buf();
    let engine = ColumnarEngine::open(path.clone(), ColumnarEngineConfig::default())
        .await
        .unwrap();
    {
        let mut session = session_for(Arc::clone(&engine));
        ok(&mut session, "CREATE TABLE me (id UInt64, s String) ENGINE = Memory()").await;
        ok(
            &mut session,
            "INSERT INTO me VALUES (2, 'b'), (1, 'a'), (3, 'c')",
        )
        .await;
        assert_eq!(
            select_rows(&mut session, "SELECT id, s FROM me ORDER BY id").await,
            vec![
                vec![LiteralValue::UInt(1), LiteralValue::String("a".into())],
                vec![LiteralValue::UInt(2), LiteralValue::String("b".into())],
                vec![LiteralValue::UInt(3), LiteralValue::String("c".into())],
            ]
        );
        assert!(select_rows(&mut session, "SELECT part_name FROM system.parts WHERE table = 'me'")
            .await
            .is_empty());
        assert!(!engine.merge_once("default", "me").await.unwrap());
    }
    drop(engine);

    let reopened = ColumnarEngine::open(path, ColumnarEngineConfig::default())
        .await
        .unwrap();
    let mut session = session_for(reopened);
    assert_eq!(
        select_rows(&mut session, "SELECT count() FROM me").await[0][0],
        LiteralValue::UInt(0),
        "in-memory rows do not survive a restart"
    );
}

/// T157: `Set` deduplicates identical rows across batches.
#[tokio::test]
async fn set_engine_deduplicates_identical_rows() {
    let (engine, _dir) = ch::open_engine().await;
    let mut session = session_for(engine);
    ok(&mut session, "CREATE TABLE st (id UInt64, s String) ENGINE = Set()").await;
    ok(
        &mut session,
        "INSERT INTO st VALUES (1, 'a'), (1, 'a'), (2, 'b')",
    )
    .await;
    ok(&mut session, "INSERT INTO st VALUES (2, 'b'), (3, 'c')").await;
    assert_eq!(
        select_rows(&mut session, "SELECT id, s FROM st ORDER BY id").await,
        vec![
            vec![LiteralValue::UInt(1), LiteralValue::String("a".into())],
            vec![LiteralValue::UInt(2), LiteralValue::String("b".into())],
            vec![LiteralValue::UInt(3), LiteralValue::String("c".into())],
        ]
    );
}

/// T157: `Join` deduplicates on its key columns, except strictness `ALL`, which
/// keeps every row.
#[tokio::test]
async fn join_engine_deduplicates_by_key_unless_all() {
    let (engine, _dir) = ch::open_engine().await;
    let mut session = session_for(engine);
    ok(
        &mut session,
        "CREATE TABLE jn (id UInt64, s String) ENGINE = Join(ANY, LEFT, id)",
    )
    .await;
    ok(
        &mut session,
        "INSERT INTO jn VALUES (1, 'a'), (1, 'b'), (2, 'c')",
    )
    .await;
    assert_eq!(
        select_rows(&mut session, "SELECT id, s FROM jn ORDER BY id, s").await,
        vec![
            vec![LiteralValue::UInt(1), LiteralValue::String("a".into())],
            vec![LiteralValue::UInt(2), LiteralValue::String("c".into())],
        ],
        "ANY keeps the first row per key"
    );

    ok(
        &mut session,
        "CREATE TABLE ja (id UInt64, s String) ENGINE = Join(ALL, LEFT, id)",
    )
    .await;
    ok(
        &mut session,
        "INSERT INTO ja VALUES (1, 'a'), (1, 'b'), (2, 'c')",
    )
    .await;
    assert_eq!(
        select_rows(&mut session, "SELECT id, s FROM ja ORDER BY id, s").await.len(),
        3,
        "ALL keeps every row"
    );
}

/// T157: `Buffer` accumulates rows and forwards them to its target once
/// `max_rows` is reached, clearing the buffer.
#[tokio::test]
async fn buffer_engine_forwards_to_target_at_threshold() {
    let (engine, _dir) = ch::open_engine().await;
    let mut session = session_for(Arc::clone(&engine));
    ok(
        &mut session,
        "CREATE TABLE bt (id UInt64, s String) ENGINE = MergeTree() ORDER BY id",
    )
    .await;
    ok(
        &mut session,
        "CREATE TABLE bb (id UInt64, s String) \
         ENGINE = Buffer(default, bt, 1, 0, 0, 0, 2, 0, 1048576)",
    )
    .await;

    ok(&mut session, "INSERT INTO bb VALUES (1, 'a')").await;
    // The buffer serves its own rows and the target is still empty.
    assert_eq!(
        select_rows(&mut session, "SELECT count() FROM bb").await[0][0],
        LiteralValue::UInt(1)
    );
    assert_eq!(
        select_rows(&mut session, "SELECT count() FROM bt").await[0][0],
        LiteralValue::UInt(0)
    );

    ok(&mut session, "INSERT INTO bb VALUES (2, 'b')").await;
    // `max_rows = 2` is reached: the buffer flushes into the target and clears.
    assert_eq!(
        select_rows(&mut session, "SELECT id, s FROM bt ORDER BY id").await,
        vec![
            vec![LiteralValue::UInt(1), LiteralValue::String("a".into())],
            vec![LiteralValue::UInt(2), LiteralValue::String("b".into())],
        ]
    );
    assert!(
        !select_rows(&mut session, "SELECT part_name FROM system.parts WHERE table = 'bt'")
            .await
            .is_empty(),
        "a forwarded buffer batch leaves a durable target part"
    );
    assert_eq!(
        select_rows(&mut session, "SELECT count() FROM bb").await[0][0],
        LiteralValue::UInt(2),
        "the buffer reads its target's durable rows after a flush"
    );
}

/// T157: an engine the wave does not build is refused by name, never quietly
/// treated as `MergeTree`.
#[tokio::test]
async fn unknown_engines_are_refused_by_name_not_aliased() {
    let (engine, _dir) = ch::open_engine().await;
    let mut session = session_for(engine);
    let cases = [(
        "CREATE TABLE k1 (id UInt64) ENGINE = Kafka() ORDER BY id",
        "Kafka",
    )];
    // `Distributed` left this list in `025` W4: it is now a real engine
    // (`FR-CH-101`), so its own gates own its refusals. `Replicated*` left it
    // for the same reason (`T183`); this engine-less node cannot resolve a
    // replication group, and that refusal is a named `36`, never an alias.
    let replicated = exception(
        &execute_sql_async(
            &mut session,
            "CREATE TABLE r1 (id UInt64) ENGINE = ReplicatedMergeTree('/p', 'r') ORDER BY id",
        )
        .await,
    );
    assert_eq!(replicated.code, 36, "{replicated:?}");
    assert_eq!(replicated.name, "BAD_ARGUMENTS", "{replicated:?}");
    assert!(
        replicated.message.contains("replication_unavailable"),
        "{replicated:?}"
    );
    for (sql, engine_name) in cases {
        let failure = exception(&execute_sql_async(&mut session, sql).await);
        assert_eq!(failure.code, 48, "{sql}: {failure:?}");
        assert_eq!(failure.name, "NOT_IMPLEMENTED", "{sql}: {failure:?}");
        assert!(
            failure.message.contains(engine_name),
            "{sql}: {:?} must name {engine_name}",
            failure.message
        );
    }
}
