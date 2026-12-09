//! `025` W4 T188 gate: `ON CLUSTER` DDL coordinated by the control plane
//! (`FR-CH-020/135/136/147`).
//!
//! The handler lowers one relational plan and sets `DdlNode::on_cluster`; it
//! never builds a per-host SQL string loop. The coordinator records one durable
//! task with one entry per target shard in the control-plane cluster log, sends
//! one `MSG_DISTRIBUTED_DDL` frame per target over the real internode fabric,
//! and records each outcome in `system.distributed_ddl_queue`. A shard applies
//! the plan through its ordinary local executor and journals the task id so a
//! replay never executes the same DDL twice.

#![cfg(feature = "ch-cluster")]

mod support;

use support::ch::{plan_for, stub};
use support::ch_cluster::{assert_ok, exception, rows, ClusterLab};

use spacestorage_columnar::distributed_ddl::{applied_tasks, apply_local};
use spacestorage_query::relational::{LiteralValue, RelationalNode};
use uuid::Uuid;

const CREATE_OC: &str =
    "CREATE TABLE oc ON CLUSTER lab (id UInt64, v Int64) ENGINE = MergeTree() ORDER BY id";

fn text(row: &[LiteralValue], position: usize) -> &str {
    match &row[position] {
        LiteralValue::String(text) => text,
        other => panic!("expected a String at {position}, got {other:?}"),
    }
}

fn uint(row: &[LiteralValue], position: usize) -> u64 {
    match &row[position] {
        LiteralValue::UInt(value) => *value,
        other => panic!("expected a UInt at {position}, got {other:?}"),
    }
}

async fn exists(lab: &ClusterLab, index: usize, table: &str) -> bool {
    let reply = lab.exec(index, &format!("EXISTS TABLE {table}")).await;
    match rows(reply).first() {
        Some(row) => uint(row, 0) == 1,
        None => false,
    }
}

/// Every `ON CLUSTER` DDL form reaches every declared shard: CREATE, ALTER,
/// RENAME, TRUNCATE and DROP all run through one control-plane task.
#[tokio::test]
async fn every_on_cluster_ddl_form_applies_on_every_shard() {
    let lab = ClusterLab::boot(2).await;

    assert_ok(lab.exec(0, CREATE_OC).await);
    for index in 0..2 {
        assert!(
            rows(lab.exec(index, "SHOW CREATE TABLE oc").await).len() == 1,
            "CREATE ON CLUSTER must create oc on node {index}"
        );
    }

    // One identical row per shard so the ALTER is observable on both.
    for index in 0..2 {
        assert_ok(
            lab.exec(index, "INSERT INTO oc (id, v) VALUES (1, 10)")
                .await,
        );
    }
    assert_ok(
        lab.exec(
            0,
            "ALTER TABLE oc ON CLUSTER lab UPDATE v = v + 1 WHERE id = 1",
        )
        .await,
    );
    for index in 0..2 {
        let got = rows(lab.exec(index, "SELECT v FROM oc WHERE id = 1").await);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0][0], LiteralValue::Int(11), "node {index}");
    }

    assert_ok(
        lab.exec(0, "RENAME TABLE oc TO oc2 ON CLUSTER lab").await,
    );
    for index in 0..2 {
        assert!(exists(&lab, index, "oc2").await, "node {index} must hold oc2");
        assert!(!exists(&lab, index, "oc").await, "node {index} must not hold oc");
    }

    assert_ok(
        lab.exec(0, "TRUNCATE TABLE oc2 ON CLUSTER lab").await,
    );
    for index in 0..2 {
        assert!(
            rows(lab.exec(index, "SELECT id FROM oc2").await).is_empty(),
            "TRUNCATE ON CLUSTER empties oc2 on node {index}"
        );
    }

    assert_ok(lab.exec(0, "DROP TABLE oc2 ON CLUSTER lab").await);
    for index in 0..2 {
        assert!(!exists(&lab, index, "oc2").await, "node {index} must drop oc2");
    }
}

/// `EXCHANGE TABLES … ON CLUSTER` swaps the two catalogs on every shard, not
/// only on the coordinator.
#[tokio::test]
async fn exchange_tables_on_cluster_swaps_on_every_shard() {
    let lab = ClusterLab::boot(2).await;
    for table in ["a", "b"] {
        assert_ok(
            lab.exec(
                0,
                &format!(
                    "CREATE TABLE {table} ON CLUSTER lab (id UInt64, v Int64) \
                     ENGINE = MergeTree() ORDER BY id"
                ),
            )
            .await,
        );
    }
    for index in 0..2 {
        assert_ok(
            lab.exec(index, &format!("INSERT INTO a (id, v) VALUES ({index}, 10)"))
                .await,
        );
        assert_ok(
            lab.exec(index, &format!("INSERT INTO b (id, v) VALUES ({index}, 20)"))
                .await,
        );
    }

    assert_ok(
        lab.exec(0, "EXCHANGE TABLES a AND b ON CLUSTER lab").await,
    );

    for index in 0..2 {
        let a = rows(lab.exec(index, "SELECT id, v FROM a").await);
        let b = rows(lab.exec(index, "SELECT id, v FROM b").await);
        assert_eq!(a.len(), 1, "node {index} a has one row: {a:?}");
        assert_eq!(a[0][0], LiteralValue::UInt(index as u64));
        assert_eq!(a[0][1], LiteralValue::Int(20), "node {index} a is old b");
        assert_eq!(b.len(), 1, "node {index} b has one row: {b:?}");
        assert_eq!(b[0][0], LiteralValue::UInt(index as u64));
        assert_eq!(b[0][1], LiteralValue::Int(10), "node {index} b is old a");
    }
}

/// An undeclared cluster is `36 BAD_ARGUMENTS` naming the cluster before any
/// queue row or shard contact.
#[tokio::test]
async fn unknown_cluster_is_refused_36_before_any_shard_contact() {
    let lab = ClusterLab::boot(2).await;
    let error = exception(
        lab.exec(
            0,
            "CREATE TABLE ghost ON CLUSTER missing (id UInt64) \
             ENGINE = MergeTree() ORDER BY id",
        )
        .await,
    );
    assert_eq!(error.code, 36, "{error:?}");
    assert!(
        error.message.contains("unknown_cluster") && error.message.contains("missing"),
        "the refusal names the cluster: {error:?}"
    );
    assert_eq!(
        lab.total_executions(),
        0,
        "no shard was contacted for an undeclared cluster"
    );
}

/// A statement the front end does not own is refused by name, even when it
/// carries `ON CLUSTER`; the directive never silently falls back to a local run.
#[tokio::test]
async fn unsupported_statement_with_on_cluster_is_refused_by_name() {
    let lab = ClusterLab::boot(2).await;
    let error = exception(lab.exec(0, "OPTIMIZE TABLE oc ON CLUSTER lab").await);
    assert_eq!(error.code, 48, "{error:?}");
    assert!(
        error.message.contains("OPTIMIZE"),
        "the refusal names the statement: {error:?}"
    );
}

/// One task, one durable row per target shard, and the caller's exact query
/// text; every row ends `finished`.
#[tokio::test]
async fn queue_records_one_finished_row_per_shard() {
    let lab = ClusterLab::boot(2).await;
    assert_ok(lab.exec(0, CREATE_OC).await);

    let state = lab.control.cluster_snapshot();
    assert_eq!(
        state.distributed_ddl.len(),
        1,
        "one durable task for one statement"
    );
    let task = state.distributed_ddl.values().next().unwrap();
    assert_eq!(task.cluster, "lab");
    assert_eq!(task.namespace, "default");
    assert_eq!(task.query, CREATE_OC);
    assert_eq!(task.shards.len(), 2, "one entry per shard");

    let queue = rows(
        lab.exec(
            0,
            "SELECT entry, host, shard, replica, status, query, exception_code \
             FROM system.distributed_ddl_queue",
        )
        .await,
    );
    assert_eq!(queue.len(), 2, "{queue:?}");
    let mut shards: Vec<u64> = queue.iter().map(|row| uint(row, 2)).collect();
    shards.sort_unstable();
    assert_eq!(shards, vec![0, 1]);
    for row in &queue {
        assert_eq!(text(row, 4), "finished", "every shard finished: {row:?}");
        assert_eq!(uint(row, 6), 0, "a finished row carries no exception code");
        assert!(
            text(row, 5).contains("CREATE TABLE oc"),
            "the row keeps the caller's query: {row:?}"
        );
    }
    let entries: Vec<&str> = queue.iter().map(|row| text(row, 0)).collect();
    assert_ne!(entries[0], entries[1], "each shard row has its own entry id");
}

/// A shard that cannot be reached is a failed row, not a hidden one: the
/// statement reports `159` and the queue keeps the honest per-shard outcome.
#[tokio::test]
async fn an_unreachable_shard_leaves_a_failed_row_and_fails_the_statement() {
    let lab = ClusterLab::boot(2).await;
    // Detach shard 1 from the internode fabric: the frame has nowhere to go.
    lab.fabric.detach(lab.nodes[1].id);

    let error = exception(
        lab.exec(
            0,
            "CREATE TABLE partial ON CLUSTER lab (id UInt64) \
             ENGINE = MergeTree() ORDER BY id",
        )
        .await,
    );
    assert_eq!(error.code, 159, "{error:?}");
    assert!(
        error.message.contains("distributed_ddl_failed") && error.message.contains("n1"),
        "the statement names the failed host: {error:?}"
    );

    let queue = rows(
        lab.exec(
            0,
            "SELECT host, shard, status, exception_text FROM system.distributed_ddl_queue",
        )
        .await,
    );
    assert_eq!(queue.len(), 2, "{queue:?}");
    let failed = queue
        .iter()
        .find(|row| text(row, 2) == "failed")
        .expect("the unreachable shard has a failed row");
    assert_eq!(text(failed, 0), "n1");
    assert_eq!(uint(failed, 1), 1);
    assert!(
        text(failed, 3).contains("shard_unavailable")
            || text(failed, 3).contains("not reachable"),
        "the row names the cause: {failed:?}"
    );
    let finished = queue
        .iter()
        .find(|row| text(row, 2) == "finished")
        .expect("the reachable shard finished");
    assert_eq!(text(finished, 0), "n0");
}

/// The durable queue and the shard's applied-task journal survive a node
/// restart; the table and its queue record are still there afterwards.
#[tokio::test]
async fn queue_and_applied_journal_survive_a_restart() {
    let mut lab = ClusterLab::boot(2).await;
    assert_ok(lab.exec(0, CREATE_OC).await);

    let applied_before = applied_tasks(&lab.nodes[1].engine).await.unwrap();
    assert_eq!(applied_before.len(), 1, "n1 journaled exactly one task");
    let task_id = *applied_before.iter().next().unwrap();

    lab.restart_node(1).await;

    let applied_after = applied_tasks(&lab.nodes[1].engine).await.unwrap();
    assert_eq!(
        applied_after, applied_before,
        "the durable journal is replayed unchanged"
    );
    assert!(applied_after.contains(&task_id));
    assert!(
        rows(lab.exec(1, "SHOW CREATE TABLE oc").await).len() == 1,
        "the table survives the restart"
    );
    let queue = rows(
        lab.exec(1, "SELECT status FROM system.distributed_ddl_queue")
            .await,
    );
    assert_eq!(queue.len(), 2, "the control-plane queue survives: {queue:?}");
    assert!(queue.iter().all(|row| text(row, 0) == "finished"));
}

/// Replaying the same task id on a shard is a no-op, so a coordinator retry or
/// a redelivered frame never executes the DDL twice.
#[tokio::test]
async fn replaying_a_task_id_does_not_execute_again() {
    let lab = ClusterLab::boot(2).await;
    assert_ok(lab.exec(0, CREATE_OC).await);
    let task_id = *applied_tasks(&lab.nodes[1].engine)
        .await
        .unwrap()
        .iter()
        .next()
        .expect("n1 applied the task");

    // A different plan under the same task id must not run: the journal wins.
    let mut descriptor = stub("should_not_exist");
    descriptor.namespace = "default".into();
    let plan = plan_for(
        "CREATE TABLE should_not_exist (id UInt64) ENGINE = MergeTree() ORDER BY id",
        &descriptor,
        "default",
        "default",
    )
    .unwrap();
    assert!(matches!(plan.root, RelationalNode::Ddl(_)));

    apply_local(&lab.nodes[1].engine, task_id, &plan)
        .await
        .expect("a replay of an applied task is Ok");
    assert!(
        !exists(&lab, 1, "should_not_exist").await,
        "the replayed plan did not execute"
    );
    assert_eq!(
        applied_tasks(&lab.nodes[1].engine).await.unwrap().len(),
        1,
        "the journal did not grow"
    );
}

/// `apply_local` clears `ON CLUSTER` before executing, so a shard never
/// re-fans the statement out: it applies once, locally.
#[tokio::test]
async fn a_shard_clears_on_cluster_instead_of_refanning_out() {
    let lab = ClusterLab::boot(2).await;
    let mut descriptor = stub("direct");
    descriptor.namespace = "default".into();
    let plan = plan_for(
        "CREATE TABLE direct ON CLUSTER lab (id UInt64) ENGINE = MergeTree() ORDER BY id",
        &descriptor,
        "default",
        "default",
    )
    .unwrap();

    apply_local(&lab.nodes[0].engine, Uuid::now_v7(), &plan)
        .await
        .expect("the shard applies the lowered plan");
    assert!(exists(&lab, 0, "direct").await, "the shard created the table");
    assert!(
        !exists(&lab, 1, "direct").await,
        "a direct shard apply never reaches another shard"
    );
}
