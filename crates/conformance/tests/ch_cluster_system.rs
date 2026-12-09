//! `025` W4 T189 gate: the four cluster `system.*` tables come from live state
//! and are filtered per session namespace (`FR-CH-210/211/217/231/234/268`).
//!
//! `system.clusters` is cluster-scoped shared metadata: it names hosts and
//! shards, never a tenant object. `system.replicas`, `system.replication_queue`
//! and `system.distributed_ddl_queue` are table-scoped: a tenant that does not
//! own the object sees no row at all, never a redacted-but-present one.
//! `system.zookeeper` stays `48 NOT_IMPLEMENTED`.

#![cfg(feature = "ch-cluster")]

mod support;

use support::ch_cluster::{assert_ok, exception, rows, ClusterLab};

use spacestorage_handler_clickhouse::{execute_sql_async, ClickHouseReply};
use spacestorage_query::relational::LiteralValue;
use spacestorage_types::ValueDomain;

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

/// Run `sql` as an explicit principal in an explicit namespace.
async fn query(lab: &ClusterLab, index: usize, namespace: &str, sql: &str) -> ClickHouseReply {
    let mut session = lab.session_as(index, "alice", namespace);
    execute_sql_async(&mut session, sql).await
}

/// The result schema as `(name, domain)` pairs, even for a zero-row result.
fn schema(reply: ClickHouseReply) -> Vec<(String, ValueDomain)> {
    match reply {
        ClickHouseReply::Columnar { result, .. } => result
            .schema
            .iter()
            .map(|meta| (meta.name.clone(), meta.domain.clone()))
            .collect(),
        other => panic!("expected a columnar result, got {other:?}"),
    }
}

fn col(name: &str, domain: ValueDomain) -> (String, ValueDomain) {
    (name.to_string(), domain)
}

/// One shard with two replicas, so the live replication tables are non-empty.
async fn replicated_lab() -> ClusterLab {
    let lab = ClusterLab::boot(2).await;
    // One shard served by both nodes.
    lab.declare_shards("lab", &[vec![0, 1]]).await;
    for index in 0..2 {
        assert_ok(
            lab.exec(
                index,
                &format!(
                    "CREATE TABLE events (id UInt64, v Int64) \
                     ENGINE = ReplicatedMergeTree('/clickhouse/tables/{{shard}}/events', 'n{index}') \
                     ORDER BY id"
                ),
            )
            .await,
        );
    }
    lab
}

/// `n0` publishes one part and `n1`, with no reachable source, leaves a durable
/// queue entry and real lag.
async fn publish_with_a_pending_queue(lab: &ClusterLab) {
    assert_ok(lab.exec(0, "INSERT INTO events (id, v) VALUES (1, 10)").await);
    lab.nodes[0].engine.flush("default", Some("default"), "events").await.unwrap();
    lab.tick(0).await;
    lab.part_fabric.detach(lab.nodes[0].id);
    let tick = lab.tick(1).await;
    assert_eq!(tick.failed, 1, "n1 has a failed pull to report: {tick:?}");
}

/// Every exposed column keeps its exact name and ClickHouse type.
#[tokio::test]
async fn cluster_system_tables_have_exact_columns_and_types() {
    let lab = replicated_lab().await;

    let clusters = schema(query(&lab, 0, "default", "SELECT * FROM system.clusters").await);
    assert_eq!(
        clusters,
        vec![
            col("cluster", ValueDomain::Utf8),
            col("shard_num", ValueDomain::Uint32),
            col("shard_weight", ValueDomain::Uint32),
            col("replica_num", ValueDomain::Uint32),
            col("host_name", ValueDomain::Utf8),
            col("host_address", ValueDomain::Utf8),
            col("port", ValueDomain::Uint16),
            col("is_local", ValueDomain::Uint8),
            col("default_database", ValueDomain::Utf8),
            col("errors_count", ValueDomain::Uint32),
            col("slowdowns_count", ValueDomain::Uint32),
            col("estimated_recovery_time", ValueDomain::Uint32),
        ]
    );

    let replicas = schema(query(&lab, 0, "default", "SELECT * FROM system.replicas").await);
    assert_eq!(
        replicas,
        vec![
            col("database", ValueDomain::Utf8),
            col("table", ValueDomain::Utf8),
            col("engine", ValueDomain::Utf8),
            col("replica_name", ValueDomain::Utf8),
            col("is_leader", ValueDomain::Uint8),
            col("is_readonly", ValueDomain::Uint8),
            col("is_session_expired", ValueDomain::Uint8),
            col("queue_size", ValueDomain::Uint64),
            col("absolute_delay", ValueDomain::Float64),
            col("total_replicas", ValueDomain::Uint64),
            col("active_replicas", ValueDomain::Uint64),
            col("log_max_index", ValueDomain::Uint64),
            col("log_pointer", ValueDomain::Uint64),
            col("insert_quorum", ValueDomain::Uint64),
        ]
    );

    let queue = schema(
        query(&lab, 0, "default", "SELECT * FROM system.replication_queue").await,
    );
    assert_eq!(
        queue,
        vec![
            col("database", ValueDomain::Utf8),
            col("table", ValueDomain::Utf8),
            col("type", ValueDomain::Utf8),
            col("part_name", ValueDomain::Utf8),
            col("source_replica", ValueDomain::Utf8),
            col("num_tries", ValueDomain::Uint64),
            col("last_exception", ValueDomain::Utf8),
            col("postpone_reason", ValueDomain::Utf8),
            col("create_time", ValueDomain::DateTime),
            col("last_attempt_time", ValueDomain::DateTime),
            col("is_currently_executing", ValueDomain::Uint8),
        ]
    );

    let ddl = schema(
        query(
            &lab,
            0,
            "default",
            "SELECT * FROM system.distributed_ddl_queue",
        )
        .await,
    );
    assert_eq!(
        ddl,
        vec![
            col("entry", ValueDomain::Utf8),
            col("entry_version", ValueDomain::Uint64),
            col("initiator_host", ValueDomain::Utf8),
            col("cluster", ValueDomain::Utf8),
            col("query", ValueDomain::Utf8),
            col("query_create_time", ValueDomain::DateTime),
            col("host", ValueDomain::Utf8),
            col("shard", ValueDomain::Uint32),
            col("replica", ValueDomain::Utf8),
            col("status", ValueDomain::Utf8),
            col("exception_code", ValueDomain::Uint32),
            col("exception_text", ValueDomain::Utf8),
            col("query_duration_ms", ValueDomain::Uint64),
        ]
    );
}

/// The rows are the live cluster/replication/DDL state, not a fixture.
#[tokio::test]
async fn cluster_system_tables_report_live_state() {
    let lab = replicated_lab().await;
    publish_with_a_pending_queue(&lab).await;
    assert_ok(
        lab.exec(
            0,
            "CREATE TABLE sysq ON CLUSTER lab (id UInt64) ENGINE = MergeTree() ORDER BY id",
        )
        .await,
    );

    // `system.clusters`: one row per replica of the declared `lab` cluster, and
    // `is_local` reflects the engine that answers.
    let clusters = rows(
        query(
            &lab,
            1,
            "default",
            "SELECT cluster, shard_num, replica_num, host_name, host_address, is_local \
             FROM system.clusters ORDER BY host_name",
        )
        .await,
    );
    assert_eq!(clusters.len(), 2, "{clusters:?}");
    assert_eq!(text(&clusters[0], 0), "lab");
    assert_eq!(text(&clusters[0], 3), "n0");
    assert_eq!(text(&clusters[0], 4), "inproc://n0");
    assert_eq!(uint(&clusters[0], 5), 0, "n0 is not the answering node");
    assert_eq!(text(&clusters[1], 3), "n1");
    assert_eq!(uint(&clusters[1], 5), 1, "n1 answers this query");

    // `system.replicas`: both members of the group, with the behind replica's
    // real lag.
    let replicas = rows(
        query(
            &lab,
            0,
            "default",
            "SELECT replica_name, absolute_delay, is_leader, active_replicas \
             FROM system.replicas ORDER BY replica_name",
        )
        .await,
    );
    assert_eq!(replicas.len(), 2, "{replicas:?}");
    assert_eq!(text(&replicas[0], 0), "n0");
    assert_eq!(uint(&replicas[0], 2), 1, "n0 is the ready leader");
    let behind = &replicas[1];
    assert_eq!(text(behind, 0), "n1");
    match &behind[1] {
        LiteralValue::Float(delay) => assert!(*delay > 0.0, "n1 lags: {behind:?}"),
        other => panic!("expected a Float absolute_delay, got {other:?}"),
    }
    assert_eq!(uint(behind, 3), 2, "both replicas are active");

    // `system.replication_queue`: the real pending part on the replica that has
    // not caught up.
    let queue = rows(
        query(
            &lab,
            1,
            "default",
            "SELECT type, source_replica, num_tries, last_exception \
             FROM system.replication_queue",
        )
        .await,
    );
    assert_eq!(queue.len(), 1, "{queue:?}");
    assert_eq!(text(&queue[0], 0), "GET_PART");
    assert_eq!(text(&queue[0], 1), "n0");
    assert!(uint(&queue[0], 2) >= 1);
    assert!(
        text(&queue[0], 3).contains("part_transfer_source_down"),
        "the entry keeps the real cause: {queue:?}"
    );

    // `system.distributed_ddl_queue`: the durable ON CLUSTER task with its
    // per-shard outcome and the caller's query text.
    let ddl = rows(
        query(
            &lab,
            0,
            "default",
            "SELECT cluster, query, host, shard, status FROM system.distributed_ddl_queue",
        )
        .await,
    );
    assert_eq!(ddl.len(), 1, "one target for a one-shard cluster: {ddl:?}");
    assert_eq!(text(&ddl[0], 0), "lab");
    assert!(
        text(&ddl[0], 1).contains("CREATE TABLE sysq ON CLUSTER lab"),
        "the queue keeps the original statement: {ddl:?}"
    );
    assert_eq!(text(&ddl[0], 2), "n0", "the first ready replica is the target");
    assert_eq!(uint(&ddl[0], 3), 0);
    assert_eq!(text(&ddl[0], 4), "finished");
}

/// Table-scoped system rows vanish for a tenant that owns nothing; the shared
/// cluster metadata is still visible because it contains no tenant object name.
#[tokio::test]
async fn rows_are_filtered_per_session_namespace_for_two_tenants() {
    let lab = replicated_lab().await;
    publish_with_a_pending_queue(&lab).await;
    assert_ok(
        lab.exec(
            0,
            "CREATE TABLE sysq ON CLUSTER lab (id UInt64) ENGINE = MergeTree() ORDER BY id",
        )
        .await,
    );

    // The owner sees its live rows.
    assert_eq!(
        rows(query(&lab, 1, "default", "SELECT replica_name FROM system.replicas").await).len(),
        2
    );
    assert_eq!(
        rows(query(&lab, 1, "default", "SELECT part_name FROM system.replication_queue").await)
            .len(),
        1
    );
    assert_eq!(
        rows(query(&lab, 0, "default", "SELECT status FROM system.distributed_ddl_queue").await)
            .len(),
        1
    );

    // Another tenant sees nothing table-scoped, never a redacted row.
    assert!(
        rows(query(&lab, 1, "other", "SELECT replica_name FROM system.replicas").await).is_empty(),
        "another tenant owns no replicated table"
    );
    assert!(
        rows(query(&lab, 1, "other", "SELECT part_name FROM system.replication_queue").await)
            .is_empty(),
        "another tenant sees no replication queue entry"
    );
    assert!(
        rows(query(&lab, 0, "other", "SELECT status FROM system.distributed_ddl_queue").await)
            .is_empty(),
        "another tenant sees no distributed DDL row"
    );
    assert!(
        rows(
            query(
                &lab,
                1,
                "other",
                "SELECT name FROM system.tables WHERE name = 'events'",
            )
            .await
        )
        .is_empty(),
        "a cross-tenant table name resolves to nothing"
    );

    // Cluster metadata is shared: both tenants see the same hosts because it
    // names no tenant-owned object.
    let owner = rows(
        query(&lab, 1, "default", "SELECT host_name FROM system.clusters ORDER BY host_name")
            .await,
    );
    let other = rows(
        query(&lab, 1, "other", "SELECT host_name FROM system.clusters ORDER BY host_name")
            .await,
    );
    assert_eq!(
        other, owner,
        "system.clusters is cluster-scoped and identical for both tenants"
    );
    assert_eq!(other.len(), 2);
}

/// `system.zookeeper` has no backing state, so it stays a named `48` for every
/// tenant rather than an empty table.
#[tokio::test]
async fn system_zookeeper_stays_not_implemented_48() {
    let lab = replicated_lab().await;
    let refusal = exception(query(&lab, 0, "default", "SELECT * FROM system.zookeeper").await);
    assert_eq!(refusal.code, 48, "{refusal:?}");
    assert!(
        refusal.message.contains("zookeeper") || refusal.message.contains("system.zookeeper"),
        "the refusal names the table: {refusal:?}"
    );
}
