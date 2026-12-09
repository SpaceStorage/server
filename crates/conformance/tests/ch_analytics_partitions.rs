//! `025` T158f gate: partition DDL (`DETACH`, `ATTACH`, `MOVE`, `REPLACE`,
//! `FETCH PARTITION`).
//!
//! Each command is one durable `KIND_PARTITION_OP` record — the commit point —
//! plus a manifest publish, so a restart converges to the committed part set:
//! a detached partition stays under `detached/`, a moved/copied partition is on
//! its destination, and the source keeps exactly what the command left there.
//! A missing partition and an occupied destination are named refusals, never a
//! silent no-op.

#![cfg(feature = "ch-analytics")]

mod support;

use support::ch;

use std::path::Path;
use std::sync::{Arc, RwLock};

use spacestorage_columnar::engine::{ColumnarEngine, ColumnarEngineConfig};
use spacestorage_handler_clickhouse::{execute_sql_async, ClickHouseReply, SessionState, WireException};
use spacestorage_query::relational::LiteralValue;
use spacestorage_types::ContainerCatalog;

const CREATE_P: &str = "CREATE TABLE p (d Date, id UInt64, v Int64) ENGINE = MergeTree() \
                        PARTITION BY toYYYYMM(d) ORDER BY id";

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

async fn partitions(session: &mut SessionState, table: &str) -> Vec<String> {
    select_rows(
        session,
        &format!(
            "SELECT partition_id FROM system.parts WHERE table = '{table}' ORDER BY partition_id"
        ),
    )
    .await
    .into_iter()
    .map(|row| match &row[0] {
        LiteralValue::String(id) => id.clone(),
        other => panic!("partition_id is not a string: {other:?}"),
    })
    .collect()
}

async fn january_and_february(session: &mut SessionState, table: &str) {
    ok(
        session,
        &format!(
            "INSERT INTO {table} VALUES \
             ('2026-01-15', 1, 10), ('2026-01-20', 2, 20), ('2026-02-15', 3, 30)"
        ),
    )
    .await;
}

/// T158f: `DETACH PARTITION` takes the part set out of the live manifest, the
/// detach is durable across a restart, and `ATTACH PARTITION` brings it back.
#[tokio::test]
async fn detach_then_attach_round_trips_a_partition_across_a_restart() {
    let (engine, dir) = ch::open_engine().await;
    let mut session = session_for(Arc::clone(&engine));
    ok(&mut session, CREATE_P).await;
    january_and_february(&mut session, "p").await;
    assert_eq!(partitions(&mut session, "p").await, vec!["202601", "202602"]);

    ok(&mut session, "ALTER TABLE p DETACH PARTITION 202601").await;
    assert_eq!(
        partitions(&mut session, "p").await,
        vec!["202602"],
        "a detached partition leaves the live part set"
    );
    assert_eq!(
        select_rows(&mut session, "SELECT id FROM p ORDER BY id").await,
        vec![vec![LiteralValue::UInt(3)]]
    );

    // Durability: the detach is committed before the manifest publish, so a
    // restart still shows only the live partition.
    drop(session);
    drop(engine);
    let engine = open_at(dir.path()).await;
    let mut session = session_for(Arc::clone(&engine));
    assert_eq!(
        partitions(&mut session, "p").await,
        vec!["202602"],
        "the detach must survive a restart"
    );
    assert_eq!(
        select_rows(&mut session, "SELECT id FROM p ORDER BY id").await,
        vec![vec![LiteralValue::UInt(3)]]
    );

    ok(&mut session, "ALTER TABLE p ATTACH PARTITION 202601").await;
    assert_eq!(
        partitions(&mut session, "p").await,
        vec!["202601", "202602"]
    );
    assert_eq!(
        select_rows(&mut session, "SELECT id FROM p ORDER BY id").await,
        vec![
            vec![LiteralValue::UInt(1)],
            vec![LiteralValue::UInt(2)],
            vec![LiteralValue::UInt(3)],
        ]
    );

    drop(session);
    drop(engine);
    let engine = open_at(dir.path()).await;
    let mut session = session_for(engine);
    assert_eq!(
        partitions(&mut session, "p").await,
        vec!["202601", "202602"],
        "the attach must survive a restart"
    );
}

/// T158f: `DETACH`/`ATTACH` of a partition that is not there is a named `36`,
/// never a silent success.
#[tokio::test]
async fn detach_and_attach_of_a_missing_partition_refuse_36() {
    let (engine, _dir) = ch::open_engine().await;
    let mut session = session_for(engine);
    ok(&mut session, CREATE_P).await;
    january_and_february(&mut session, "p").await;

    let detach = exception(&execute_sql_async(&mut session, "ALTER TABLE p DETACH PARTITION 202603").await);
    assert_eq!(detach.code, 36, "{detach:?}");
    assert_eq!(detach.name, "BAD_ARGUMENTS", "{detach:?}");
    assert!(
        detach.message.contains("partition_not_found") && detach.message.contains("202603"),
        "{detach:?}"
    );

    let attach = exception(&execute_sql_async(&mut session, "ALTER TABLE p ATTACH PARTITION 202603").await);
    assert_eq!(attach.code, 36, "{attach:?}");
    assert_eq!(attach.name, "BAD_ARGUMENTS", "{attach:?}");
    assert!(
        attach.message.contains("partition_not_found") && attach.message.contains("202603"),
        "{attach:?}"
    );

    // The failed commands left the table untouched.
    assert_eq!(partitions(&mut session, "p").await, vec!["202601", "202602"]);
}

/// T158f: `MOVE PARTITION … TO TABLE` moves the part set to the destination,
/// removes it from the source, and both survive a restart.
#[tokio::test]
async fn move_partition_between_tables_survives_restart() {
    let (engine, dir) = ch::open_engine().await;
    let mut session = session_for(Arc::clone(&engine));
    ok(&mut session, CREATE_P).await;
    ok(&mut session, &CREATE_P.replace("TABLE p ", "TABLE q ")).await;
    january_and_february(&mut session, "p").await;

    ok(&mut session, "ALTER TABLE p MOVE PARTITION 202601 TO TABLE q").await;
    assert_eq!(partitions(&mut session, "p").await, vec!["202602"]);
    assert_eq!(partitions(&mut session, "q").await, vec!["202601"]);
    assert_eq!(
        select_rows(&mut session, "SELECT id, v FROM q ORDER BY id").await,
        vec![
            vec![LiteralValue::UInt(1), LiteralValue::Int(10)],
            vec![LiteralValue::UInt(2), LiteralValue::Int(20)],
        ]
    );

    drop(session);
    drop(engine);
    let engine = open_at(dir.path()).await;
    let mut session = session_for(engine);
    assert_eq!(
        partitions(&mut session, "p").await,
        vec!["202602"],
        "the source must stay without the moved partition after a restart"
    );
    assert_eq!(
        partitions(&mut session, "q").await,
        vec!["202601"],
        "the destination must keep the moved partition after a restart"
    );
    assert_eq!(
        select_rows(&mut session, "SELECT id, v FROM q ORDER BY id").await,
        vec![
            vec![LiteralValue::UInt(1), LiteralValue::Int(10)],
            vec![LiteralValue::UInt(2), LiteralValue::Int(20)],
        ]
    );
}

/// T158f: `MOVE` names a missing source and an occupied destination; a table
/// with a different structure cannot receive the partition.
#[tokio::test]
async fn move_partition_names_missing_source_and_occupied_destination() {
    let (engine, _dir) = ch::open_engine().await;
    let mut session = session_for(engine);
    ok(&mut session, CREATE_P).await;
    ok(&mut session, &CREATE_P.replace("TABLE p ", "TABLE q ")).await;
    january_and_february(&mut session, "p").await;
    // `q` already owns January.
    ok(&mut session, "INSERT INTO q VALUES ('2026-01-10', 9, 90)").await;

    let occupied = exception(
        &execute_sql_async(&mut session, "ALTER TABLE p MOVE PARTITION 202601 TO TABLE q").await,
    );
    assert_eq!(occupied.code, 36, "{occupied:?}");
    assert_eq!(occupied.name, "BAD_ARGUMENTS", "{occupied:?}");
    assert!(
        occupied.message.contains("partition_already_exists")
            && occupied.message.contains("202601"),
        "{occupied:?}"
    );

    let missing = exception(
        &execute_sql_async(&mut session, "ALTER TABLE p MOVE PARTITION 202603 TO TABLE q").await,
    );
    assert_eq!(missing.code, 36, "{missing:?}");
    assert!(
        missing.message.contains("partition_not_found") && missing.message.contains("202603"),
        "{missing:?}"
    );

    ok(
        &mut session,
        "CREATE TABLE other (d Date, id UInt64, v Int64, extra String) ENGINE = MergeTree() \
         PARTITION BY toYYYYMM(d) ORDER BY id",
    )
    .await;
    let mismatch = exception(
        &execute_sql_async(&mut session, "ALTER TABLE p MOVE PARTITION 202601 TO TABLE other").await,
    );
    assert_eq!(mismatch.code, 53, "{mismatch:?}");
    assert_eq!(mismatch.name, "TYPE_MISMATCH", "{mismatch:?}");
    assert!(mismatch.message.contains("different structures"), "{mismatch:?}");

    // Every refusal left the partitions exactly where they were.
    assert_eq!(partitions(&mut session, "p").await, vec!["202601", "202602"]);
    assert_eq!(partitions(&mut session, "q").await, vec!["202601"]);
}

/// T158f: `MOVE PARTITION … TO DISK|VOLUME` is refused by name: volume
/// relocation is the TTL/retention surface, not this command.
#[tokio::test]
async fn move_partition_to_disk_or_volume_is_refused_48() {
    let (engine, _dir) = ch::open_engine().await;
    let mut session = session_for(engine);
    ok(&mut session, CREATE_P).await;
    january_and_february(&mut session, "p").await;

    for sql in [
        "ALTER TABLE p MOVE PARTITION 202601 TO DISK 'd1'",
        "ALTER TABLE p MOVE PARTITION 202601 TO VOLUME 'v1'",
    ] {
        let failure = exception(&execute_sql_async(&mut session, sql).await);
        assert_eq!(failure.code, 48, "{sql}: {failure:?}");
        assert_eq!(failure.name, "NOT_IMPLEMENTED", "{sql}: {failure:?}");
        assert!(
            failure.message.contains("DISK") || failure.message.contains("VOLUME"),
            "{sql}: {:?}",
            failure.message
        );
    }
}

/// T158f: `REPLACE PARTITION … FROM` copies the source part set over the
/// destination and leaves the source untouched.
#[tokio::test]
async fn replace_partition_copies_source_and_keeps_the_source() {
    let (engine, dir) = ch::open_engine().await;
    let mut session = session_for(Arc::clone(&engine));
    ok(&mut session, CREATE_P).await;
    ok(&mut session, &CREATE_P.replace("TABLE p ", "TABLE src ")).await;
    january_and_february(&mut session, "p").await;
    ok(&mut session, "INSERT INTO src VALUES ('2026-01-05', 7, 70), ('2026-01-06', 8, 80)").await;

    ok(&mut session, "ALTER TABLE p REPLACE PARTITION 202601 FROM src").await;
    assert_eq!(
        select_rows(&mut session, "SELECT id, v FROM p ORDER BY id").await,
        vec![
            vec![LiteralValue::UInt(3), LiteralValue::Int(30)],
            vec![LiteralValue::UInt(7), LiteralValue::Int(70)],
            vec![LiteralValue::UInt(8), LiteralValue::Int(80)],
        ],
        "January is replaced, February stays"
    );
    assert_eq!(
        select_rows(&mut session, "SELECT id, v FROM src ORDER BY id").await,
        vec![
            vec![LiteralValue::UInt(7), LiteralValue::Int(70)],
            vec![LiteralValue::UInt(8), LiteralValue::Int(80)],
        ],
        "REPLACE copies, it does not move"
    );

    drop(session);
    drop(engine);
    let engine = open_at(dir.path()).await;
    let mut session = session_for(engine);
    assert_eq!(
        select_rows(&mut session, "SELECT id, v FROM p ORDER BY id").await,
        vec![
            vec![LiteralValue::UInt(3), LiteralValue::Int(30)],
            vec![LiteralValue::UInt(7), LiteralValue::Int(70)],
            vec![LiteralValue::UInt(8), LiteralValue::Int(80)],
        ],
        "the replacement must survive a restart"
    );
}

/// T158f: `FETCH PARTITION … FROM` copies into an empty destination, refuses a
/// destination that already has the partition, and survives a restart.
#[tokio::test]
async fn fetch_partition_copies_into_an_empty_destination() {
    let (engine, dir) = ch::open_engine().await;
    let mut session = session_for(Arc::clone(&engine));
    ok(&mut session, CREATE_P).await;
    ok(&mut session, &CREATE_P.replace("TABLE p ", "TABLE q ")).await;
    january_and_february(&mut session, "p").await;

    ok(&mut session, "ALTER TABLE q FETCH PARTITION 202602 FROM p").await;
    assert_eq!(partitions(&mut session, "q").await, vec!["202602"]);
    assert_eq!(
        select_rows(&mut session, "SELECT id, v FROM q ORDER BY id").await,
        vec![vec![LiteralValue::UInt(3), LiteralValue::Int(30)]]
    );
    assert_eq!(
        partitions(&mut session, "p").await,
        vec!["202601", "202602"],
        "FETCH copies, the source keeps its partition"
    );

    let occupied = exception(
        &execute_sql_async(&mut session, "ALTER TABLE q FETCH PARTITION 202602 FROM p").await,
    );
    assert_eq!(occupied.code, 36, "{occupied:?}");
    assert!(
        occupied.message.contains("partition_already_exists"),
        "{occupied:?}"
    );

    let missing = exception(
        &execute_sql_async(&mut session, "ALTER TABLE q FETCH PARTITION 202603 FROM p").await,
    );
    assert_eq!(missing.code, 36, "{missing:?}");
    assert!(
        missing.message.contains("partition_not_found") && missing.message.contains("202603"),
        "{missing:?}"
    );

    drop(session);
    drop(engine);
    let engine = open_at(dir.path()).await;
    let mut session = session_for(engine);
    assert_eq!(
        partitions(&mut session, "q").await,
        vec!["202602"],
        "the fetched partition must survive a restart"
    );
    assert_eq!(
        select_rows(&mut session, "SELECT id, v FROM q ORDER BY id").await,
        vec![vec![LiteralValue::UInt(3), LiteralValue::Int(30)]]
    );
}

/// T259: `DROP PARTITION` removes only the named partition. The other partition
/// keeps its rows and parts, and the command always logs `RemovePart` per part.
#[tokio::test]
async fn drop_partition_removes_only_the_named_partition() {
    let (engine, _dir) = ch::open_engine().await;
    let mut session = session_for(Arc::clone(&engine));
    ok(&mut session, CREATE_P).await;
    january_and_february(&mut session, "p").await;
    assert_eq!(partitions(&mut session, "p").await, vec!["202601", "202602"]);

    let removals_before = engine
        .logs()
        .snapshot()
        .part_log
        .iter()
        .filter(|row| row.kind == spacestorage_columnar::logs::PART_TYPE_REMOVE)
        .count();

    ok(&mut session, "ALTER TABLE p DROP PARTITION 202601").await;

    assert_eq!(
        partitions(&mut session, "p").await,
        vec!["202602"],
        "only the dropped partition leaves the live part set"
    );
    assert_eq!(
        select_rows(&mut session, "SELECT id, v FROM p ORDER BY id").await,
        vec![vec![LiteralValue::UInt(3), LiteralValue::Int(30)]],
        "the untouched February rows stay readable"
    );
    let removals_after = engine
        .logs()
        .snapshot()
        .part_log
        .iter()
        .filter(|row| row.kind == spacestorage_columnar::logs::PART_TYPE_REMOVE)
        .count();
    assert!(
        removals_after > removals_before,
        "drop must record RemovePart for the parts it deleted"
    );
}

/// T259: the durable partition-op record is the commit point, so a dropped
/// partition stays gone after a restart and is never resurrected from an old
/// manifest generation.
#[tokio::test]
async fn drop_partition_survives_restart() {
    let (engine, dir) = ch::open_engine().await;
    let mut session = session_for(Arc::clone(&engine));
    ok(&mut session, CREATE_P).await;
    january_and_february(&mut session, "p").await;

    ok(&mut session, "ALTER TABLE p DROP PARTITION 202601").await;
    assert_eq!(partitions(&mut session, "p").await, vec!["202602"]);

    drop(session);
    drop(engine);
    let engine = open_at(dir.path()).await;
    let mut session = session_for(engine);
    assert_eq!(
        partitions(&mut session, "p").await,
        vec!["202602"],
        "a dropped partition must not return after restart"
    );
    assert_eq!(
        select_rows(&mut session, "SELECT id, v FROM p ORDER BY id").await,
        vec![vec![LiteralValue::UInt(3), LiteralValue::Int(30)]]
    );
}

/// T259/FR-CH-070: a reader sees the manifest generation it pinned or the next
/// one, never an error from a part the drop deleted underneath it.
#[tokio::test]
async fn drop_partition_under_a_live_reader_is_consistent() {
    let (engine, _dir) = ch::open_engine().await;
    let mut session = session_for(Arc::clone(&engine));
    let mut reader = session_for(Arc::clone(&engine));
    ok(&mut session, CREATE_P).await;
    january_and_february(&mut session, "p").await;

    let select = execute_sql_async(&mut reader, "SELECT id FROM p ORDER BY id");
    let drop = execute_sql_async(&mut session, "ALTER TABLE p DROP PARTITION 202601");
    let (read, dropped) = tokio::join!(select, drop);
    match dropped {
        ClickHouseReply::Ok => {}
        other => panic!("concurrent DROP expected Ok, got {other:?}"),
    }
    let ids = rows(&read);
    assert!(
        ids == vec![
            vec![LiteralValue::UInt(1)],
            vec![LiteralValue::UInt(2)],
            vec![LiteralValue::UInt(3)],
        ] || ids == vec![vec![LiteralValue::UInt(3)]],
        "a reader must see the old or the new generation, got {ids:?}"
    );

    assert_eq!(partitions(&mut session, "p").await, vec!["202602"]);
}

/// T259: a missing partition is a named `36 BAD_ARGUMENTS`
/// (`partition_not_found`), the same choice `DETACH`/`REPLACE` make; it is never
/// a silent no-op.
#[tokio::test]
async fn drop_partition_of_a_missing_partition_refuses_36() {
    let (engine, _dir) = ch::open_engine().await;
    let mut session = session_for(engine);
    ok(&mut session, CREATE_P).await;
    january_and_february(&mut session, "p").await;

    let failure = exception(
        &execute_sql_async(&mut session, "ALTER TABLE p DROP PARTITION 202603").await,
    );
    assert_eq!(failure.code, 36, "{failure:?}");
    assert_eq!(failure.name, "BAD_ARGUMENTS", "{failure:?}");
    assert!(
        failure.message.contains("partition_not_found") && failure.message.contains("202603"),
        "{failure:?}"
    );
    assert_eq!(
        partitions(&mut session, "p").await,
        vec!["202601", "202602"],
        "a refused drop leaves the table untouched"
    );
}

const CREATE_PLAIN: &str =
    "CREATE TABLE plain (id UInt64, v Int64) ENGINE = MergeTree() ORDER BY id";

/// T264: a table with no `PARTITION BY` has no partition to name, so every
/// partition command is refused `36` before any manifest or file work. Acting
/// on the whole table — the pre-fix behaviour — would delete every part as a
/// silent downgrade (`FR-CH-085`, `FR-CH-263`, `NFR-CH-009`).
#[tokio::test]
async fn partition_commands_on_a_non_partitioned_table_refuse_and_keep_every_part() {
    let (engine, dir) = ch::open_engine().await;
    let mut session = session_for(Arc::clone(&engine));
    ok(&mut session, CREATE_PLAIN).await;
    ok(&mut session, "INSERT INTO plain VALUES (1, 10), (2, 20)").await;
    ok(&mut session, &CREATE_PLAIN.replace("TABLE plain ", "TABLE other ")).await;
    ok(&mut session, "INSERT INTO other VALUES (9, 90)").await;

    let commands = [
        "ALTER TABLE plain MOVE PARTITION 202601 TO TABLE other",
        "ALTER TABLE plain DETACH PARTITION 202601",
        "ALTER TABLE plain DROP PARTITION 202601",
        "ALTER TABLE plain ATTACH PARTITION 202601",
        "ALTER TABLE plain REPLACE PARTITION 202601 FROM other",
        "ALTER TABLE plain FETCH PARTITION 202601 FROM other",
        "ALTER TABLE plain UPDATE v = 0 IN PARTITION 202601",
    ];
    for sql in commands {
        let failure = exception(&execute_sql_async(&mut session, sql).await);
        assert_eq!(failure.code, 36, "{sql}: {failure:?}");
        assert_eq!(failure.name, "BAD_ARGUMENTS", "{sql}: {failure:?}");
        assert!(
            failure.message.contains("not partitioned"),
            "{sql}: {failure:?}"
        );
    }

    // Not one row or part moved, changed or disappeared.
    let expected = vec![
        vec![LiteralValue::UInt(1), LiteralValue::Int(10)],
        vec![LiteralValue::UInt(2), LiteralValue::Int(20)],
    ];
    assert_eq!(
        select_rows(&mut session, "SELECT id, v FROM plain ORDER BY id").await,
        expected
    );
    assert_eq!(
        select_rows(&mut session, "SELECT id, v FROM other ORDER BY id").await,
        vec![vec![LiteralValue::UInt(9), LiteralValue::Int(90)]]
    );
    assert!(!partitions(&mut session, "plain").await.is_empty());

    // The refusal is durable in the sense that nothing was committed: a restart
    // shows the same rows and parts.
    drop(session);
    drop(engine);
    let engine = open_at(dir.path()).await;
    let mut session = session_for(engine);
    assert_eq!(
        select_rows(&mut session, "SELECT id, v FROM plain ORDER BY id").await,
        expected
    );
    assert!(!partitions(&mut session, "plain").await.is_empty());
}
