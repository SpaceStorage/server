#![cfg(feature = "complete-product")]
//! Distributed vector collection conformance (US7) — 020 T125–T129; FR-110–FR-113;
//! SC-011. Runs on the in-process multi-node harness (`VectorCluster`): each
//! "node" is an independent `VectorEngine`, replica placement/quorum compose
//! `spacestorage-placement` (`plan_replicas` / `fanout_write` / `fanout_read`).

mod support;

use serde_json::json;
use support::vector_live::{brute_force_topk, FixturePoint};
use spacestorage_vector::query::ReadConsistency;
use spacestorage_vector::shard::{
    DistributedCollection, ShardError, ShardSpec, ShardingMethod, VectorCluster,
};
use spacestorage_vector::WriteOrdering;

fn fixture(n: usize) -> Vec<FixturePoint> {
    (0..n)
        .map(|i| {
            FixturePoint::new(
                format!("p{i:02}"),
                vec![(i % 7) as f32, (i % 5) as f32, (i % 3) as f32],
            )
        })
        .collect()
}

/// A three-node in-process cluster in one quorum domain, one AZ per node.
fn cluster() -> VectorCluster {
    let mut c = VectorCluster::new("lab");
    c.add_node_with_az("n1", "a");
    c.add_node_with_az("n2", "b");
    c.add_node_with_az("n3", "c");
    c
}

fn spec(method: ShardingMethod, shards: u32, rf: u32) -> ShardSpec {
    let mut s = ShardSpec::new("vector", "embeddings", "dense", 3, "euclid");
    s.method = method;
    s.shard_number = shards;
    s.replication_factor = rf;
    s.write_consistency = WriteOrdering::Weak;
    s.read_consistency = ReadConsistency::Quorum;
    s.shard_keys = vec!["red".into(), "blue".into()];
    s
}

/// T125 (US7.1; FR-110; SC-011): `shard_number=N` + method `auto` distributes
/// points across all N shards, and a search fans out and merges to the correct
/// global top-k (matching the in-test brute-force ground truth).
#[tokio::test]
async fn auto_sharding_distributes_points_and_fans_out_to_global_topk() {
    let cluster = cluster();
    let coll = DistributedCollection::create(cluster, spec(ShardingMethod::Auto, 3, 1))
        .expect("create distributed collection");
    assert_eq!(coll.shard_number(), 3);

    let fixtures = fixture(30);
    for p in &fixtures {
        coll.upsert(&p.id, p.vector.clone(), None).expect("distributed upsert");
    }

    // Points are spread across all three shards; the total is exact.
    let per_shard: Vec<usize> = (0..3).map(|s| coll.shard_point_count(s)).collect();
    assert!(per_shard.iter().all(|&c| c > 0), "not every shard holds points: {per_shard:?}");
    assert_eq!(per_shard.iter().sum::<usize>(), 30);

    // A search fans out over every shard and merges to the global top-k.
    let query = vec![2.0f32, 1.0, 0.5];
    let res = coll.search(&query, 5, None).expect("distributed search");
    assert_eq!(res.results.len(), 5);
    assert_eq!(res.shards_queried.len(), 3, "search must fan out over all shards");
    let ids: Vec<String> = res.results.iter().map(|r| r.id.clone()).collect();
    let truth = brute_force_topk(&fixtures, &query, "euclid", 5);
    assert_eq!(ids, truth, "global top-k must match brute force across shards");
}

/// T126 (US7.2; FR-110): method `custom` + shard keys routes a point to the shard
/// for its key; a search with that `shard_key` targets only that shard; an absent
/// key routes by the documented consistent default (shard 0).
#[tokio::test]
async fn custom_sharding_routes_by_shard_key_and_targets_it() {
    let cluster = cluster();
    let coll = DistributedCollection::create(cluster, spec(ShardingMethod::Custom, 2, 1))
        .expect("create distributed collection");

    let red_shard = coll.shard_of("r0", Some(&json!("red")));
    let blue_shard = coll.shard_of("b0", Some(&json!("blue")));
    assert_ne!(red_shard, blue_shard, "distinct shard keys map to distinct shards");
    // Documented consistent default: an absent key routes to shard 0.
    assert_eq!(coll.shard_of("nokey", None), 0);

    for i in 0..5 {
        coll.upsert(&format!("r{i}"), vec![1.0, 0.0, 0.0], Some(json!("red")))
            .unwrap();
        coll.upsert(&format!("b{i}"), vec![0.0, 1.0, 0.0], Some(json!("blue")))
            .unwrap();
    }
    coll.upsert("defaulted", vec![0.0, 0.0, 1.0], None).unwrap();

    // `red` maps to shard 0, which is also the documented default shard, so the
    // keyless point lands there too; `blue` maps to shard 1.
    assert_eq!(red_shard, 0);
    assert_eq!(coll.shard_point_count(blue_shard), 5);
    assert_eq!(coll.shard_point_count(red_shard), 5 + 1, "red points plus the defaulted point");

    // A search with `shard_key = red` targets only the red shard; the keyless
    // point also lives there, but the five `red` points rank first (distance 0).
    let res = coll
        .search(&[1.0, 0.0, 0.0], 5, Some(&json!("red")))
        .expect("targeted search");
    assert_eq!(res.shards_queried, vec![format!("s{red_shard}")]);
    let ids: Vec<String> = res.results.iter().map(|r| r.id.clone()).collect();
    assert_eq!(ids.len(), 5);
    assert!(ids.iter().all(|id| id.starts_with('r')), "only red-shard points: {ids:?}");
}

/// T127 (US7.3; FR-111): replication factor + declared write consistency. An
/// acknowledged write met the declared consistency within the source
/// `quorum_domain`; an under-replicated write below the declared consistency is
/// **refused**, never acknowledged as `strong`.
#[tokio::test]
async fn replication_write_consistency_gate_refuses_below_consistency() {
    let cluster = cluster();
    let coll = DistributedCollection::create(cluster.clone(), spec(ShardingMethod::Auto, 1, 3))
        .expect("create distributed collection");

    // rf=3, every replica up: a strong write meets the declared consistency.
    let ack = coll
        .upsert_with_consistency("k0", vec![1.0, 2.0, 3.0], None, WriteOrdering::Strong)
        .expect("strong write with all replicas up");
    assert_eq!(ack.ordering, WriteOrdering::Strong);
    assert_eq!(ack.domain, "lab", "acks counted within the source quorum_domain");
    assert!(ack.durable_acks >= ack.required && ack.required == 3, "{ack:?}");

    // One replica down: strong is below the declared consistency — refused.
    cluster.set_healthy("n3", false);
    let err = coll
        .upsert_with_consistency("k1", vec![1.0, 2.0, 3.0], None, WriteOrdering::Strong)
        .expect_err("under-replicated strong write must be refused");
    match &err {
        ShardError::ConsistencyUnmet { consistency, .. } => {
            assert_eq!(*consistency, "strong");
        }
        other => panic!("expected a named consistency refusal, got {other:?}"),
    }
    assert!(err.to_string().contains("strong"), "{err}");

    // The refused write is not silently stored anywhere.
    assert_eq!(coll.total_point_count(), 1, "only the acknowledged write persisted");

    // A weaker declared consistency with the same one-replica outage still ack's.
    coll.upsert_with_consistency("k2", vec![3.0, 2.0, 1.0], None, WriteOrdering::Medium)
        .expect("quorum (medium) write with one replica down");
    cluster.set_healthy("n2", false);
    coll.upsert_with_consistency("k3", vec![1.0, 0.0, 0.0], None, WriteOrdering::Weak)
        .expect("single (weak) write with two replicas down");
}

/// T128 (US7.4; FR-111): read consistency `all` with one replica down **fails**
/// per the declared consistency rather than returning a possibly-stale result;
/// `majority`/`quorum` still answer.
#[tokio::test]
async fn read_consistency_all_fails_when_a_replica_is_down() {
    let cluster = cluster();
    let coll = DistributedCollection::create(cluster.clone(), spec(ShardingMethod::Auto, 1, 3))
        .expect("create distributed collection");
    coll.upsert("p0", vec![1.0, 0.0, 0.0], None).unwrap();
    coll.upsert("p1", vec![0.0, 1.0, 0.0], None).unwrap();

    // All replicas up: `all` answers.
    coll.search_with_consistency(&[1.0, 0.0, 0.0], 2, None, ReadConsistency::All)
        .expect("all-consistency read with every replica up");

    // One replica down: `all` cannot be met — a named failure, no stale result.
    cluster.set_healthy("n2", false);
    let err = coll
        .search_with_consistency(&[1.0, 0.0, 0.0], 2, None, ReadConsistency::All)
        .expect_err("read consistency all with a down replica must fail");
    match &err {
        ShardError::ConsistencyUnmet { consistency, .. } => assert_eq!(*consistency, "all"),
        other => panic!("expected a named consistency refusal, got {other:?}"),
    }

    // A weaker read consistency answers from the live replicas.
    let res = coll
        .search_with_consistency(&[1.0, 0.0, 0.0], 2, None, ReadConsistency::Quorum)
        .expect("quorum read with one replica down");
    assert_eq!(res.results.len(), 2);
    let res = coll
        .search_with_consistency(&[1.0, 0.0, 0.0], 2, None, ReadConsistency::Majority)
        .expect("majority read with one replica down");
    assert!(!res.results.is_empty());
}

/// T129 (US7.5; FR-112; SC-011): a shard transfer on a live collection keeps
/// queries answering with exact point counts after the move; resharding reaches
/// the new shard count with no point loss and continued query availability.
#[tokio::test]
async fn shard_transfer_and_reshard_lose_no_points_and_keep_answering() {
    let cluster = cluster();
    let coll = DistributedCollection::create(cluster.clone(), spec(ShardingMethod::Auto, 2, 1))
        .expect("create distributed collection");

    let fixtures = fixture(20);
    for p in &fixtures {
        coll.upsert(&p.id, p.vector.clone(), None).unwrap();
    }
    let before_total = coll.total_point_count();
    assert_eq!(before_total, 20);
    let mut ids_before = coll.point_ids();
    ids_before.sort();

    let query = vec![2.0f32, 1.0, 0.5];

    // --- Shard transfer -----------------------------------------------------
    let shard = 0u32;
    let owner = coll.replica_nodes(shard)[0].clone();
    let dest = ["n1", "n2", "n3"]
        .into_iter()
        .find(|n| *n != owner)
        .expect("another node");

    let mut answered = 0usize;
    coll.transfer_shard(shard, dest, || {
        // Queries keep answering during the move.
        let res = coll.search(&query, 5, None).expect("query during transfer");
        assert_eq!(res.results.len(), 5);
        answered += 1;
    })
    .expect("shard transfer");
    assert!(answered >= 1, "a query ran during the transfer");
    assert!(coll.replica_nodes(shard).iter().any(|n| n == dest));
    assert_eq!(coll.total_point_count(), before_total, "no point lost in transfer");
    let mut ids_after = coll.point_ids();
    ids_after.sort();
    assert_eq!(ids_after, ids_before);
    assert_eq!(
        coll.search(&query, 5, None).unwrap().results.iter().map(|r| r.id.clone()).collect::<Vec<_>>(),
        brute_force_topk(&fixtures, &query, "euclid", 5)
    );

    // --- Resharding ---------------------------------------------------------
    let mut answered = 0usize;
    coll.reshard(3, || {
        let res = coll.search(&query, 5, None).expect("query during reshard");
        assert_eq!(res.results.len(), 5);
        answered += 1;
    })
    .expect("reshard");
    assert!(answered >= 1, "a query ran during the reshard");
    assert_eq!(coll.shard_number(), 3);
    assert_eq!(coll.total_point_count(), before_total, "no point lost in reshard");
    let mut ids_resharded = coll.point_ids();
    ids_resharded.sort();
    assert_eq!(ids_resharded, ids_before);
    assert_eq!(
        coll.search(&query, 5, None).unwrap().results.iter().map(|r| r.id.clone()).collect::<Vec<_>>(),
        brute_force_topk(&fixtures, &query, "euclid", 5)
    );
}

/// T154 (FR-110–FR-113; SC-011): the mandatory multi-node gate runs on the
/// in-process [`VectorCluster`] — each "node" a real independent `VectorEngine`
/// with real `spacestorage-placement` replica/fan-out composition, not a mock.
///
/// A sub-case the current harness **cannot** cover is recorded here with an
/// explicit reason rather than being silently skipped: a live-TCP, multi-process
/// vector cluster (independent `spacestoraged` processes, network partition
/// between them) is **not** covered — it is a Deferred item in the milestone
/// ledger `009-full-product`. The in-process gate still exercises the real
/// sharding/replication/consistency/transfer/reshard composition the criterion is
/// about.
#[test]
fn multi_process_live_tcp_cluster_boundary_is_explicit_not_silently_skipped() {
    const UNCOVERED_SUBCASE_REASON: &str =
        "live-TCP multi-process vector cluster (independent `spacestoraged` processes with a \
         network partition) is not covered by this harness; the covered boundary is the \
         in-process `VectorCluster` with real placement composition (milestone `009` Deferred)";
    assert!(!UNCOVERED_SUBCASE_REASON.is_empty());

    // The in-process harness is real: independent engines behind real replication.
    let cluster = cluster();
    let coll = DistributedCollection::create(cluster.clone(), spec(ShardingMethod::Auto, 3, 2))
        .expect("create distributed collection");
    for p in fixture(12) {
        coll.upsert(&p.id, p.vector, None).expect("distributed upsert");
    }
    // Replicas are genuinely distinct engines, and the replicated data is real.
    let replica_nodes = coll.replica_nodes(0);
    assert!(replica_nodes.len() >= 2, "rf>1 must place distinct replicas: {replica_nodes:?}");
    assert_eq!(coll.total_point_count(), 12, "no points lost across the sharded, replicated set");
    assert!(coll.shard_number() == 3);
}
