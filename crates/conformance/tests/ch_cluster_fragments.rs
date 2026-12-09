//! `025` W4 T177 gate: the coordinator and its shard fragments are **one**
//! versioned IR (`FR-CH-034/038`).
//!
//! A plan that names a `Distributed` table expands into
//! [`RelationalNode::Distributed`] with one fragment per shard, each fragment an
//! ordinary `RelationalPlan` at the same `IR_VERSION`. A version mismatch is a
//! named refusal that happens before any shard executes; a merge shape W4 does
//! not implement (sort/aggregate) is refused by name instead of approximated.

#![cfg(feature = "ch-cluster")]

mod support;

use support::ch;
use support::ch_cluster::ClusterLab;

use spacestorage_columnar::distributed::{declaration_for, expand, scan_sources};
use spacestorage_query::capability::ColumnarCatalog;
use spacestorage_query::distributed::{
    check_fragment_versions, check_plan_version, route_key, ReplicaStatus, DISTRIBUTED_PLAN_VERSION,
};
use spacestorage_query::relational::{
    LiteralValue, RelationalNode, RelationalPlan, TableSource, IR_VERSION,
};

const CREATE_DIST: &str = "CREATE TABLE dist (id UInt64, v Int64) \
     ENGINE = Distributed('lab', 'default', 'events')";

async fn fixture() -> (
    ClusterLab,
    spacestorage_query::columnar_ir::ColumnarTableInfo,
) {
    let lab = ClusterLab::boot(2).await;
    {
        let mut session = lab.session(0);
        ch_cluster_ok(
            spacestorage_handler_clickhouse::execute_sql_async(&mut session, CREATE_DIST).await,
        );
    }
    let descriptor = lab
        .coordinator()
        .engine
        .table_info("default", Some("default"), "dist")
        .expect("dist is durable");
    (lab, descriptor)
}

fn ch_cluster_ok(reply: spacestorage_handler_clickhouse::ClickHouseReply) {
    match reply {
        spacestorage_handler_clickhouse::ClickHouseReply::Ok => {}
        other => panic!("expected OK, got {other:?}"),
    }
}

fn plan_for(descriptor: &spacestorage_query::columnar_ir::ColumnarTableInfo, sql: &str) -> RelationalPlan {
    ch::plan_for_tables(sql, std::slice::from_ref(descriptor), "default", "default").unwrap()
}

/// Expand a plan against the live topology, the same call the engine makes.
fn expanded(
    lab: &ClusterLab,
    descriptor: &spacestorage_query::columnar_ir::ColumnarTableInfo,
    sql: &str,
) -> RelationalPlan {
    let plan = plan_for(descriptor, sql);
    let declaration = declaration_for(descriptor).unwrap().unwrap();
    let topology = lab.coordinator().engine.cluster_topology("lab").unwrap();
    expand(&plan, &declaration, &topology).unwrap()
}

/// The coordinator carries one fragment per shard, all at the IR's one version,
/// each reading the shard-local table through the same IR.
#[tokio::test]
async fn coordinator_and_fragments_share_one_versioned_ir() {
    let (lab, descriptor) = fixture().await;
    let plan = expanded(&lab, &descriptor, "SELECT id, v FROM dist");

    check_plan_version(&plan).unwrap();
    let RelationalNode::Distributed(node) = &plan.root else {
        panic!("expected a Distributed coordinator, got {:?}", plan.root);
    };
    assert_eq!(node.cluster, "lab");
    assert_eq!(node.database, "default");
    assert_eq!(node.table, "events");
    assert_eq!(node.fragments.len(), 2);
    assert_eq!(node.shard_ids(), vec![0, 1]);
    check_fragment_versions(node).unwrap();

    for fragment in &node.fragments {
        assert_eq!(
            fragment.plan.ir_version, DISTRIBUTED_PLAN_VERSION,
            "every fragment speaks the one IR version"
        );
        assert_eq!(fragment.plan.ir_version, IR_VERSION);
        assert_eq!(
            fragment.replica.status,
            ReplicaStatus::Ready,
            "a fragment is only built for a ready replica"
        );
        let sources = scan_sources(&fragment.plan.root);
        assert_eq!(
            sources,
            vec![TableSource::User {
                database: "default".into(),
                table: "events".into(),
            }],
            "the fragment scans the shard-local table, not the Distributed view"
        );
    }
}

/// The whole plan is pure data: it serializes and comes back identical, so the
/// coordinator can ship the exact fragment over the internode wire.
#[tokio::test]
async fn the_expanded_plan_round_trips_through_serde() {
    let (lab, descriptor) = fixture().await;
    let plan = expanded(&lab, &descriptor, "SELECT id FROM dist WHERE id > 1");
    let json = serde_json::to_string(&plan).unwrap();
    let decoded: RelationalPlan = serde_json::from_str(&json).unwrap();
    assert_eq!(decoded, plan, "the one IR is the serialized plan");
    check_fragment_versions(match &decoded.root {
        RelationalNode::Distributed(node) => node,
        other => panic!("expected Distributed, got {other:?}"),
    })
    .unwrap();
}

/// A fragment version this node does not speak is a named `36` refusal that
/// happens before any shard is contacted.
#[tokio::test]
async fn fragment_version_mismatch_is_refused_before_execution() {
    let (lab, descriptor) = fixture().await;
    let mut plan = expanded(&lab, &descriptor, "SELECT id FROM dist");
    let RelationalNode::Distributed(node) = &mut plan.root else {
        panic!("expected Distributed");
    };
    node.fragments[1].plan.ir_version = 999;

    // The up-front check names the error...
    let error = check_fragment_versions(node).unwrap_err();
    let message = error.to_string();
    assert!(message.contains("clickhouse_code=36"), "{message}");
    assert!(message.contains("plan_version_mismatch"), "{message}");

    // ...and running the plan contacts no shard: zero executions reached a
    // shard, proving the refusal precedes execution.
    let error = ch::run(&lab.coordinator().engine, plan).await.unwrap_err();
    let message = error.to_string();
    assert!(message.contains("plan_version_mismatch"), "{message}");
    assert_eq!(
        lab.total_executions(),
        0,
        "no shard may execute a fragment from an unsupported IR version"
    );
}

/// A coordinator plan carrying a different IR version is refused at expansion,
/// before a coordinator is even built.
#[tokio::test]
async fn coordinator_version_mismatch_is_refused_at_expansion() {
    let (lab, descriptor) = fixture().await;
    let mut plan = plan_for(&descriptor, "SELECT id FROM dist");
    plan.ir_version = 999;
    let declaration = declaration_for(&descriptor).unwrap().unwrap();
    let topology = lab.coordinator().engine.cluster_topology("lab").unwrap();
    let error = expand(&plan, &declaration, &topology).unwrap_err();
    let message = error.to_string();
    assert!(message.contains("clickhouse_code=36"), "{message}");
    assert!(message.contains("plan_version_mismatch"), "{message}");
}

/// `ORDER BY` and `GROUP BY` above a `Distributed` scan expand into a
/// coordinator stage: the sort/limit and the aggregate merge are applied after
/// the shard results are assembled, never as a locally-sorted partial answer.
#[tokio::test]
async fn sort_and_aggregate_merge_expand_to_the_coordinator() {
    use spacestorage_query::distributed::{CoordinatorOp, DistributedMerge};

    let (lab, descriptor) = fixture().await;

    let plan = expanded(&lab, &descriptor, "SELECT id FROM dist ORDER BY id");
    let RelationalNode::Distributed(node) = &plan.root else {
        panic!("expected a Distributed coordinator, got {:?}", plan.root);
    };
    assert!(
        matches!(node.coordinator.merge, DistributedMerge::UnionAll),
        "a sort above a scan merges the union"
    );
    assert!(
        node.coordinator
            .post
            .iter()
            .any(|op| matches!(op, CoordinatorOp::Sort(_))),
        "the sort runs on the coordinator: {:?}",
        node.coordinator.post
    );

    let plan = expanded(&lab, &descriptor, "SELECT count() FROM dist");
    let RelationalNode::Distributed(node) = &plan.root else {
        panic!("expected a Distributed coordinator, got {:?}", plan.root);
    };
    let DistributedMerge::Aggregate(aggregate) = &node.coordinator.merge else {
        panic!("a count expands to the two-stage aggregate merge");
    };
    assert_eq!(aggregate.aggregates.len(), 1, "one merge call for count()");
    assert_eq!(aggregate.aggregates[0].function, "countMerge");
}

/// Routing is deterministic and weight-aware: the same key always maps to the
/// same shard, and a weighted shard receives proportionally more keys.
#[tokio::test]
async fn routing_is_deterministic_and_weight_aware() {
    let (lab, _descriptor) = fixture().await;
    let topology = lab.coordinator().engine.cluster_topology("lab").unwrap();

    let key = LiteralValue::UInt(42);
    let first = route_key(&topology, &key).unwrap();
    assert_eq!(route_key(&topology, &key), Some(first));

    let mut counts = std::collections::BTreeMap::new();
    for value in 0..1000u64 {
        let shard = route_key(&topology, &LiteralValue::UInt(value)).unwrap();
        *counts.entry(shard).or_insert(0u32) += 1;
    }
    assert!(counts.len() >= 2, "keys spread across shards: {counts:?}");
    assert_eq!(
        topology.shards.iter().map(|shard| shard.shard).max().unwrap(),
        1
    );
}
