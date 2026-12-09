//! `025` W4 T180 gate: distributed result merge (`FR-CH-128/132`).
//!
//! A distributed read ships the same group-by to every shard with each
//! accumulator forced to emit its aggregate-state literal; the coordinator
//! merges those states and runs the one local `emit`. Sorting and limiting are
//! never pushed below the merge, and a shard schema this node cannot unify is a
//! named refusal, never a silent cast.

#![cfg(feature = "ch-cluster")]

mod support;

use support::ch_cluster::{assert_ok, exception, rows, ClusterLab};

use spacestorage_query::capability::ColumnarCatalog;
use spacestorage_query::relational::LiteralValue;

const CREATE_EVENTS: &str =
    "CREATE TABLE events (id UInt64, v Int64) ENGINE = MergeTree() ORDER BY id";
const CREATE_DIST: &str = "CREATE TABLE dist (id UInt64, v Int64) \
     ENGINE = Distributed('lab', 'default', 'events')";

async fn two_shards() -> ClusterLab {
    let lab = ClusterLab::boot(2).await;
    lab.create_on_all(CREATE_EVENTS).await;
    assert_ok(lab.exec(0, "INSERT INTO events VALUES (1, 10), (2, 20)").await);
    assert_ok(lab.exec(1, "INSERT INTO events VALUES (3, 30), (4, 40), (5, 50)").await);
    assert_ok(lab.exec(0, CREATE_DIST).await);
    lab
}

fn uint(row: &[LiteralValue], position: usize) -> u64 {
    match row.get(position) {
        Some(LiteralValue::UInt(value)) => *value,
        other => panic!("expected UInt at {position}, got {other:?}"),
    }
}

fn int(row: &[LiteralValue], position: usize) -> i64 {
    match row.get(position) {
        Some(LiteralValue::Int(value)) => *value,
        other => panic!("expected Int at {position}, got {other:?}"),
    }
}

/// Every shard ships aggregate states and the coordinator finalizes them once:
/// `count`, `sum`, `min`, `max` see all five rows across both shards.
#[tokio::test]
async fn global_aggregates_merge_shard_states() {
    let lab = two_shards().await;
    let got = rows(
        lab.exec(
            0,
            "SELECT count(), sum(v), min(v), max(v) FROM dist",
        )
        .await,
    );
    assert_eq!(got.len(), 1, "{got:?}");
    assert_eq!(uint(&got[0], 0), 5, "count sees both shards");
    assert_eq!(int(&got[0], 1), 150, "sum is not a per-shard max");
    assert_eq!(int(&got[0], 2), 10, "min is global");
    assert_eq!(int(&got[0], 3), 50, "max is global");
}

/// A group key is merged by value, not by shard: both shards contribute to the
/// same group and the coordinator sums the partial counts.
#[tokio::test]
async fn group_by_merges_partial_groups() {
    let lab = ClusterLab::boot(2).await;
    lab.create_on_all(CREATE_EVENTS).await;
    // Both shards own rows with `v` in {10, 20}, so the group is partial on each
    // shard and must be merged by value.
    assert_ok(lab.exec(0, "INSERT INTO events VALUES (1, 10), (2, 20)").await);
    assert_ok(
        lab.exec(1, "INSERT INTO events VALUES (3, 10), (4, 20), (5, 10)")
            .await,
    );
    assert_ok(lab.exec(0, CREATE_DIST).await);

    let mut got = rows(
        lab.exec(0, "SELECT v, count(), sum(id) FROM dist GROUP BY v ORDER BY v")
            .await,
    );
    got.sort_by_key(|row| int(row, 0));
    assert_eq!(got.len(), 2, "{got:?}");
    assert_eq!(int(&got[0], 0), 10);
    assert_eq!(uint(&got[0], 1), 3, "ids 1, 3 and 5");
    assert_eq!(uint(&got[0], 2), 9);
    assert_eq!(int(&got[1], 0), 20);
    assert_eq!(uint(&got[1], 1), 2, "ids 2 and 4");
    assert_eq!(uint(&got[1], 2), 6);
}

/// `ORDER BY … LIMIT` is applied after the merge, so a shard's local top-N never
/// hides a global row.
#[tokio::test]
async fn order_and_limit_are_applied_after_the_merge() {
    let lab = two_shards().await;
    let got = rows(
        lab.exec(0, "SELECT id FROM dist ORDER BY id DESC LIMIT 3")
            .await,
    );
    let ids: Vec<u64> = got.iter().map(|row| uint(row, 0)).collect();
    assert_eq!(ids, vec![5, 4, 3], "global top three, not per-shard");
}

/// `OFFSET` is part of the coordinator limit and is applied to the merged rows.
#[tokio::test]
async fn limit_offset_walks_the_merged_order() {
    let lab = two_shards().await;
    let got = rows(
        lab.exec(0, "SELECT id FROM dist ORDER BY id LIMIT 2 OFFSET 2")
            .await,
    );
    let ids: Vec<u64> = got.iter().map(|row| uint(row, 0)).collect();
    assert_eq!(ids, vec![3, 4]);
}

/// `FR-CH-132`: two shard schemas that only differ in integer width unify to the
/// wider domain and every returned value is that domain.
#[tokio::test]
async fn widening_type_unification_is_applied_to_shard_rows() {
    let lab = ClusterLab::boot(2).await;
    // Shard 0 stores a narrow id, shard 1 a wide one; the coordinator unifies.
    assert_ok(
        lab.exec(
            0,
            "CREATE TABLE events (id UInt32, v Int64) ENGINE = MergeTree() ORDER BY id",
        )
        .await,
    );
    assert_ok(
        lab.exec(
            1,
            "CREATE TABLE events (id UInt64, v Int64) ENGINE = MergeTree() ORDER BY id",
        )
        .await,
    );
    assert_ok(lab.exec(0, "INSERT INTO events VALUES (1, 10)").await);
    assert_ok(lab.exec(1, "INSERT INTO events VALUES (2, 20)").await);
    assert_ok(lab.exec(0, CREATE_DIST).await);

    let got = rows(lab.exec(0, "SELECT id FROM dist").await);
    let mut ids: Vec<u64> = got.iter().map(|row| uint(row, 0)).collect();
    ids.sort_unstable();
    assert_eq!(ids, vec![1, 2]);
}

/// `FR-CH-132`: a shard column whose type cannot be unified is a named `53
/// TYPE_MISMATCH` naming `distributed_schema`, before any rows are merged.
#[tokio::test]
async fn ununifiable_shard_schema_is_a_named_refusal() {
    let lab = ClusterLab::boot(2).await;
    assert_ok(
        lab.exec(
            0,
            "CREATE TABLE events (id UInt64, v Int64) ENGINE = MergeTree() ORDER BY id",
        )
        .await,
    );
    assert_ok(
        lab.exec(
            1,
            "CREATE TABLE events (id UInt64, v String) ENGINE = MergeTree() ORDER BY id",
        )
        .await,
    );
    assert_ok(lab.exec(0, "INSERT INTO events VALUES (1, 10)").await);
    assert_ok(lab.exec(1, "INSERT INTO events VALUES (2, 'x')").await);
    assert_ok(lab.exec(0, CREATE_DIST).await);

    let refusal = exception(lab.exec(0, "SELECT v FROM dist").await);
    assert_eq!(refusal.code, 53, "{refusal:?}");
    assert!(
        refusal.message.contains("distributed_schema"),
        "the refusal is named: {:?}",
        refusal.message
    );
    assert!(
        refusal.message.contains("UInt64") || refusal.message.contains("String"),
        "the refusal names the conflicting types: {:?}",
        refusal.message
    );
}

/// A merge shape with no correct partial-state protocol is refused by name `48`
/// instead of returning a wrong aggregate.
#[tokio::test]
async fn unsupported_aggregate_merge_is_refused_by_name() {
    use spacestorage_columnar::distributed::{declaration_for, expand};

    let lab = two_shards().await;
    let descriptor = lab
        .coordinator()
        .engine
        .table_info("default", Some("default"), "dist")
        .unwrap();
    let declaration = declaration_for(&descriptor).unwrap().unwrap();
    let topology = lab.coordinator().engine.cluster_topology("lab").unwrap();

    for (sql, needle) in [
        ("SELECT argMin(id, v) FROM dist", "argMin"),
        ("SELECT count(DISTINCT id) FROM dist", "DISTINCT"),
        ("SELECT count() FROM dist GROUP BY id WITH ROLLUP", "ROLLUP"),
    ] {
        let plan = support::ch::plan_for_tables(
            sql,
            std::slice::from_ref(&descriptor),
            "default",
            "default",
        )
        .unwrap();
        let message = expand(&plan, &declaration, &topology)
            .unwrap_err()
            .to_string();
        assert!(message.contains("clickhouse_code=48"), "{sql}: {message}");
        assert!(
            message.contains("distributed_merge"),
            "{sql}: the refusal is named: {message}"
        );
        assert!(
            message.to_lowercase().contains(&needle.to_lowercase()),
            "{sql}: the refusal names the construct: {message}"
        );
    }
}
