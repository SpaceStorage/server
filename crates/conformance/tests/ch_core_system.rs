//! `025` T107: live `system.*` tables — no fabricated row, no leak.
//!
//! A system query travels the same front end and the same scan/counter path as
//! a user table; the rows come from the live catalog/manifest/merge registry.

mod support;

use support::ch;

use spacestorage_columnar::system::{self, MergeView};
use spacestorage_query::columnar_ir::{ColumnarTableInfo, SystemTable};
use uuid::Uuid;

fn system_plan(
    sql: &str,
    table: SystemTable,
    namespace: &str,
) -> spacestorage_query::relational::RelationalPlan {
    let descriptor: ColumnarTableInfo = system::descriptor(table);
    ch::plan_for(sql, &descriptor, namespace, "system").unwrap()
}

async fn rows_for(
    engine: &spacestorage_columnar::engine::ColumnarEngine,
    sql: &str,
    table: SystemTable,
    namespace: &str,
) -> Vec<Vec<spacestorage_query::relational::LiteralValue>> {
    let plan = system_plan(sql, table, namespace);
    let result = engine
        .execute_relational(namespace, plan, spacestorage_query::CancelToken::new())
        .await
        .unwrap();
    ch::result_rows(&result)
}

/// T107: create → insert/flush → merge is visible in `system.*` in that order.
#[tokio::test]
async fn system_tables_reflect_create_insert_flush_merge_in_order() {
    let (engine, _dir) = ch::open_engine().await;
    let select = "SELECT name, parts, active_parts, total_rows FROM system.tables";

    let before = rows_for(&engine, select, SystemTable::Tables, "default").await;
    assert_eq!(before.len(), 0);

    let create = "CREATE TABLE t (id UInt64) ENGINE = MergeTree() ORDER BY id";
    ch::run(
        &engine,
        ch::plan_for(create, &ch::stub("t"), "default", "default").unwrap(),
    )
    .await
    .unwrap();

    let after_create = rows_for(&engine, select, SystemTable::Tables, "default").await;
    assert_eq!(after_create.len(), 1);
    assert_eq!(
        after_create[0][0],
        spacestorage_query::relational::LiteralValue::String("t".into())
    );
    assert_eq!(after_create[0][1], spacestorage_query::relational::LiteralValue::UInt(0));
    assert_eq!(after_create[0][3], spacestorage_query::relational::LiteralValue::UInt(0));

    let descriptor = engine
        .catalog()
        .lookup("default", Some("default"), "t")
        .unwrap();
    ch::run(
        &engine,
        ch::plan_for("INSERT INTO t VALUES (1), (2)", &descriptor, "default", "default").unwrap(),
    )
    .await
    .unwrap();

    let after_insert = rows_for(&engine, select, SystemTable::Tables, "default").await;
    assert_eq!(after_insert[0][1], spacestorage_query::relational::LiteralValue::UInt(1));
    assert_eq!(after_insert[0][2], spacestorage_query::relational::LiteralValue::UInt(1));
    assert_eq!(after_insert[0][3], spacestorage_query::relational::LiteralValue::UInt(2));

    // A live merge row exists only while the scheduler holds the job.
    let job = Uuid::now_v7();
    let merge_select = "SELECT result_part_name FROM system.merges";
    engine.merge_started(
        job,
        MergeView {
            job_id: job,
            database: "default".into(),
            table: "t".into(),
            elapsed: 0.0,
            progress: 0.5,
            num_parts: 2,
            source_part_names: vec!["a".into(), "b".into()],
            result_part_name: "c".into(),
            memory_usage: 0,
        },
    );
    assert_eq!(
        rows_for(&engine, merge_select, SystemTable::Merges, "default")
            .await
            .len(),
        1
    );
    engine.merge_finished(job);
    assert_eq!(
        rows_for(&engine, merge_select, SystemTable::Merges, "default")
            .await
            .len(),
        0
    );
}

/// T107/T158/T198: every still-known-but-unbuilt system name is `48` and names
/// itself; an unknown name is `60`. The log tables `T158` built and the W5 tables
/// (`databases`, `parts_columns`, `metrics`, `events`, `asynchronous_metrics`)
/// now resolve to their real sources and are no longer refusals.
#[test]
fn system_zookeeper_and_every_unbuilt_w4_w5_name_refuse_by_name() {
    for name in ["zookeeper", "disks", "storage_policies"] {
        let error = system::resolve(name).unwrap_err();
        assert_eq!(error.code(), 48, "{name}");
        assert!(
            format!("{error}").contains(&format!("system.{name}")),
            "{error} does not name system.{name}"
        );
    }
    assert_eq!(system::resolve("databases").unwrap(), SystemTable::Databases);
    assert_eq!(
        system::resolve("parts_columns").unwrap(),
        SystemTable::PartsColumns
    );
    assert_eq!(system::resolve("metrics").unwrap(), SystemTable::Metrics);
    assert_eq!(system::resolve("events").unwrap(), SystemTable::Events);
    assert_eq!(
        system::resolve("asynchronous_metrics").unwrap(),
        SystemTable::AsynchronousMetrics
    );
    assert_eq!(
        system::resolve("query_log").unwrap(),
        SystemTable::QueryLog
    );
    assert_eq!(system::resolve("part_log").unwrap(), SystemTable::PartLog);
    assert_eq!(system::resolve("replicas").unwrap(), SystemTable::Replicas);
    assert_eq!(
        system::resolve("replication_queue").unwrap(),
        SystemTable::ReplicationQueue
    );
    assert_eq!(system::resolve("processes").unwrap(), SystemTable::Processes);
    let error = system::resolve("nonsense").unwrap_err();
    assert_eq!(error.code(), 60);
    assert!(format!("{error}").contains("system.nonsense"));
}

/// T107: a query in one tenant sees no row for another tenant's table.
#[tokio::test]
async fn cross_tenant_system_query_returns_nothing() {
    let (engine, _dir) = ch::open_engine().await;
    let create = "CREATE TABLE t (id UInt64) ENGINE = MergeTree() ORDER BY id";
    ch::run(
        &engine,
        ch::plan_for(create, &ch::stub("t"), "default", "default").unwrap(),
    )
    .await
    .unwrap();

    let select = "SELECT name FROM system.tables";
    assert_eq!(
        rows_for(&engine, select, SystemTable::Tables, "default")
            .await
            .len(),
        1
    );
    assert_eq!(
        rows_for(&engine, select, SystemTable::Tables, "other")
            .await
            .len(),
        0
    );
}
