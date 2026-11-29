#![cfg(feature = "complete-product")]
//! US6: partition placement, replica anti-affinity, fan-out and read consistency.
//!
//! ## Phase 12 (T190–T194) — the multi-node gate
//!
//! The existing in-process/live-TCP multi-node harness is a set of **real**
//! [`TimeSeriesEngine`]s, each a node of the cluster: a persistent engine with a
//! `012` durable-accept seam in front of it is a replica whose ACK is
//! crash-durable, a memory engine is a replica that makes no durability claim.
//! Nothing here is mock-only (`contracts/conformance.md` §3/§5): every case
//! drives the real write path, the real `004` placement/quorum code and the real
//! `012` source log.
//!
//! - **T190** a write is acknowledged only once the declared write quorum's worth
//!   of **durable** acks exist in the source `quorum_domain`; a write below the
//!   level is refused `consistency_unmet` rather than acknowledged.
//! - **T191** a partition's replicas are spread by the declared anti-affinity
//!   label, and the plan is the thing that decides where the samples actually go;
//!   a topology that cannot spread is refused `PlacementUnsatisfiable`.
//! - **T192** a range and an aggregate spanning several partitions **and**
//!   several shards fan out and merge into the time-ordered result the single
//!   engine returns; a read whose declared level cannot be met fails instead of
//!   returning the partial answers it did get.
//! - **T193** a live partition transfer keeps queries answering throughout, and
//!   the sample counts are exact on both sides afterwards (no loss, no copy of a
//!   sample outside the transferred partition).
//! - **T194** the one sub-case this harness cannot express is written down with
//!   its explicit reason and the published capability table carries the honest
//!   status — never a silent skip.
//!
//! The engine itself never places or replicates anything: it exposes
//! partition-scoped reads/writes (`append_partition`, `range_partition`) and the
//! ordered merge (`merge_shard_results`, `aggregate_merged`). Everything else is
//! `004`/`012` semantics reused through `spacestorage_timeseries::distribution`.

mod support;

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use spacestorage_placement::topology::NodeTopo;
use spacestorage_placement::{PlacementError, QuorumLevel};
use spacestorage_query::AggFn;
use spacestorage_replication::DurableAccept;
use spacestorage_timeseries::capability::{
    CapabilityStatus, CapabilityTable, DISTRIBUTION_CAPABILITIES, DISTRIBUTION_LIMITATIONS,
};
use spacestorage_timeseries::distribution::{
    DistributionError, TimeSeriesReplica, append_fanout, copy_partition, plan_partition_placement,
    read_fanout,
};
use spacestorage_timeseries::{
    AggregateArgs, AggregateResult, AppendArgs, AppendSeries, DistributionDeclaration,
    EngineConfig, FixedClock, Labels, Matcher, RangeResult, Sample as EngineSample, Selector,
    TimeSeriesEngine, TimeSeriesOptions, TimeseriesError, partition::Partition,
};

use support::ts_live::{GroundTruth, Sample as TruthSample, Series, TsEngineLab, labels_key};

/// The lab clock: far enough past the fixture that nothing is a future sample,
/// and far enough inside the 30-day retention window that nothing is expired.
const NOW: i64 = 300_000;
/// A one-minute partition grid, so a 4-minute fixture spans four partitions.
const INTERVAL_MS: i64 = 60_000;
/// 16 samples per series, one every 15s, in four `60s` partitions.
const SAMPLES_PER_SERIES: usize = 16;
const STEP_MS: i64 = 15_000;
/// 3 series × 16 samples = the fixture's sample count.
const TOTAL_SAMPLES: usize = 3 * SAMPLES_PER_SERIES;
/// The oldest partition `[0, 60s)` holds one sample per 15s per series.
const OLDEST_PARTITION_SAMPLES: usize = 3 * 4;

const CONTAINER: &str = "ts_dist_value";

// ---------------------------------------------------------------------------
// The harness: real engines, real accept seams
// ---------------------------------------------------------------------------

fn options() -> TimeSeriesOptions {
    TimeSeriesOptions::new().with_partition_interval_ms(INTERVAL_MS)
}

fn config() -> EngineConfig {
    TsEngineLab::config(options())
}

async fn memory_engine() -> Arc<TimeSeriesEngine> {
    Arc::new(
        TimeSeriesEngine::open_memory(config(), Arc::new(FixedClock::new(NOW)))
            .await
            .expect("open memory engine"),
    )
}

async fn persistent_engine(dir: impl AsRef<Path>) -> Arc<TimeSeriesEngine> {
    Arc::new(
        TimeSeriesEngine::open_persistent(config(), dir, Arc::new(FixedClock::new(NOW)))
            .await
            .expect("open persistent engine"),
    )
}

/// A fixture whose averages are **not** decomposable: `avg` over a window that
/// spans two shards is only right when the samples are merged before the fold.
fn fixture() -> GroundTruth {
    let mut series = Vec::new();
    for (index, host) in ["h1", "h2", "h3"].into_iter().enumerate() {
        let samples = (0..SAMPLES_PER_SERIES)
            .map(|i| TruthSample::new(i as i64 * STEP_MS, (index as f64 + 1.0) * 100.0 + i as f64))
            .collect();
        series.push(Series::new(
            [
                ("__name__".to_string(), CONTAINER.to_string()),
                ("host".to_string(), host.to_string()),
            ],
            samples,
        ));
    }
    GroundTruth::new(series)
}

fn all_series(from: i64, to: i64) -> Selector {
    let matcher = format!("__name__={CONTAINER}");
    Selector::parse([matcher.as_str()], from, to).expect("valid selector")
}

fn fixture_selector() -> Selector {
    all_series(0, SAMPLES_PER_SERIES as i64 * STEP_MS)
}

/// `(series key, [(ts, value)])`, sorted by key: the comparable shape for a
/// range/aggregate result and for the ground truth.
fn engine_triples(result: &RangeResult) -> Vec<(String, Vec<(i64, f64)>)> {
    let mut triples: Vec<(String, Vec<(i64, f64)>)> = result
        .series
        .iter()
        .map(|series| {
            (
                labels_key(&TsEngineLab::map(&series.labels)),
                series
                    .samples
                    .iter()
                    .filter_map(|sample| sample.value.as_f64().map(|value| (sample.ts, value)))
                    .collect(),
            )
        })
        .collect();
    triples.sort_by(|a, b| a.0.cmp(&b.0));
    triples
}

fn aggregate_triples(result: &AggregateResult) -> Vec<(String, Vec<(i64, f64)>)> {
    engine_triples(&RangeResult {
        series: result.series.clone(),
        index_used: result.index_used,
        partitions_read: result.partitions_read.clone(),
        partitions_skipped: result.partitions_skipped,
    })
}

fn truth_triples(truth: &GroundTruth, from: i64, to: i64) -> Vec<(String, Vec<(i64, f64)>)> {
    let matchers =
        vec![support::ts_live::Matcher::parse(&format!("__name__={CONTAINER}")).expect("matcher")];
    let mut triples: Vec<(String, Vec<(i64, f64)>)> = truth
        .range(&matchers, from, to)
        .iter()
        .map(|series| {
            (
                labels_key(&series.labels),
                series
                    .samples
                    .iter()
                    .map(|sample| (sample.ts, sample.value))
                    .collect(),
            )
        })
        .collect();
    triples.sort_by(|a, b| a.0.cmp(&b.0));
    triples
}

/// The samples of one partition, as an appendable batch: what a shard owning
/// that partition may accept, and nothing else.
fn partition_batch(truth: &GroundTruth, partition: &Partition) -> AppendArgs {
    let series = truth
        .series
        .iter()
        .map(|series| {
            let labels = Labels::new(
                series
                    .labels
                    .iter()
                    .map(|(name, value)| (name.clone(), value.clone())),
            )
            .expect("fixture labels are valid");
            let samples = series
                .samples
                .iter()
                .filter(|sample| partition.contains(sample.ts))
                .map(|sample| EngineSample::float(sample.ts, sample.value))
                .collect::<Vec<_>>();
            AppendSeries::new(labels, samples).expect("fixture series has __name__")
        })
        .filter(|series| !series.samples.is_empty())
        .collect::<Vec<_>>();
    AppendArgs::new(series)
}

/// Write every partition of the fixture into `engine` through the
/// partition-scoped write path, exactly as the shard that owns it would.
async fn append_partitioned(engine: &TimeSeriesEngine, truth: &GroundTruth) {
    for epoch in 0..(SAMPLES_PER_SERIES as i64 * STEP_MS / INTERVAL_MS) {
        let partition = Partition::from_epoch(epoch, INTERVAL_MS);
        let batch = partition_batch(truth, &partition);
        if batch.series.is_empty() {
            continue;
        }
        engine
            .append_partition(batch, &partition)
            .await
            .expect("a shard accepts the partition it owns");
    }
}

/// The label set of the quorum case's series.
fn quorum_labels() -> Vec<(String, String)> {
    vec![
        ("__name__".to_string(), "ts_quorum_value".to_string()),
        ("host".to_string(), "h1".to_string()),
    ]
}

fn node(name: &str, az: &str) -> NodeTopo {
    NodeTopo {
        name: name.into(),
        labels: [("az".to_string(), az.to_string())].into_iter().collect(),
        quorum_domain: "lab".into(),
        no_tenant_data: false,
    }
}

// ---------------------------------------------------------------------------
// T190 — a write is acknowledged only at the declared durable quorum
// ---------------------------------------------------------------------------

/// T190 (`021` US6.1; FR-090/FR-082): with `rf=3` and the product write level
/// `TWO`, a write is acknowledged only when two replicas produced a **durable**
/// ACK in the source `quorum_domain`; a write below the level is refused
/// `consistency_unmet` instead of acknowledged.
///
/// The three replicas are real: two persistent engines with a `012` durable
/// accept seam, one memory engine that makes no durability claim. A memory ack
/// never counts toward `TWO`, and a replica whose source log cannot be opened
/// produces a failed ack, so the third case is a genuine shortfall rather than a
/// simulated one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t190_a_write_is_acknowledged_only_at_the_declared_durable_quorum() {
    let root = tempfile::tempdir().expect("tempdir");
    let declaration = DistributionDeclaration::replicated(3, "lab", ["az"]);
    assert_eq!(declaration.write_quorum, QuorumLevel::Two);
    assert_eq!(declaration.required_write_acks(), 2, "TWO is never clamped");

    // Two durable replicas, one volatile replica: the level is met by exactly
    // two durable acks, even though all three append.
    let durable_a = persistent_engine(root.path().join("a")).await;
    let durable_b = persistent_engine(root.path().join("b")).await;
    let volatile = memory_engine().await;
    let replicas = vec![
        TimeSeriesReplica::durable(
            "n1",
            "lab",
            Arc::clone(&durable_a),
            Arc::new(DurableAccept::new(root.path().join("log-a"), 1)),
        ),
        TimeSeriesReplica::durable(
            "n2",
            "lab",
            Arc::clone(&durable_b),
            Arc::new(DurableAccept::new(root.path().join("log-b"), 1)),
        ),
        TimeSeriesReplica::new("n3", "lab", Arc::clone(&volatile)),
    ];

    let batch =
        AppendArgs::new([
            AppendSeries::floats(quorum_labels(), [(1_000, 1.0), (2_000, 2.0)])
                .expect("valid series"),
        ]);
    let outcome = append_fanout(&declaration, "lab", true, &replicas, "metrics", batch)
        .await
        .expect("two durable acks meet TWO");
    assert!(outcome.write.satisfied);
    assert_eq!(outcome.write.required, 2);
    assert_eq!(
        outcome.write.durable_acks, 2,
        "the volatile replica's ack is not durable and does not count"
    );
    assert_eq!(outcome.write.contacted, vec!["n1", "n2", "n3"]);
    assert_eq!(
        outcome.appended,
        vec!["n1", "n2", "n3"],
        "every in-domain replica accepted the batch; only durability is gated"
    );

    // One durable replica (its source log is a regular file, so `012` cannot
    // open it and produces a failed ack) plus one volatile replica: one durable
    // ack is below TWO, so the write is refused rather than acknowledged.
    let broken_log = root.path().join("not-a-directory");
    std::fs::write(&broken_log, b"not a source log").expect("create the file");
    let short = vec![
        TimeSeriesReplica::durable(
            "n1",
            "lab",
            Arc::clone(&durable_a),
            Arc::new(DurableAccept::new(root.path().join("log-a"), 1)),
        ),
        TimeSeriesReplica::durable(
            "n2",
            "lab",
            Arc::clone(&durable_b),
            Arc::new(DurableAccept::new(broken_log, 1)),
        ),
        TimeSeriesReplica::new("n3", "lab", Arc::clone(&volatile)),
    ];
    let refused_batch =
        AppendArgs::new([
            AppendSeries::floats(quorum_labels(), [(3_000, 3.0), (4_000, 4.0)])
                .expect("valid series"),
        ]);
    let error = append_fanout(
        &declaration,
        "lab",
        true,
        &short,
        "metrics",
        refused_batch.clone(),
    )
    .await
    .expect_err("one durable ack is below TWO");
    match error {
        DistributionError::Timeseries(TimeseriesError::ConsistencyUnmet {
            level,
            required,
            achieved,
            domain,
        }) => {
            assert_eq!(
                level, "TWO",
                "the declaration's own level, not a clamped one"
            );
            assert_eq!(required, 2);
            assert_eq!(achieved, 1, "only n1's ack was durable");
            assert_eq!(domain, "lab");
        }
        other => panic!("expected consistency_unmet, got {other:?}"),
    }

    // The refusal is a refusal to *acknowledge*, not a claim that nothing was
    // written: the two replicas that did accept hold the batch, and `012` owns
    // retry/reap of those in-doubt writes. The replica that failed to fsync its
    // source log never appended at all.
    let stored = Selector::parse(["__name__=ts_quorum_value"], 0, 10_000).expect("selector");
    assert_eq!(durable_a.range(&stored).expect("read").sample_count(), 4);
    assert_eq!(volatile.range(&stored).expect("read").sample_count(), 4);
    assert_eq!(durable_b.range(&stored).expect("read").sample_count(), 2);
}

// ---------------------------------------------------------------------------
// T191 — replica anti-affinity by the declared label
// ---------------------------------------------------------------------------

/// T191 (`021` US6.2; FR-091): a partition's replicas are spread per the
/// declared anti-affinity label, and the plan — not chance — decides which
/// engines hold the samples.
///
/// The three planned nodes are real engines. Writing the partition through the
/// fan-out to exactly the planned replicas, then reading each engine's
/// partition scope, shows that the samples landed where the planner said and
/// nowhere else. A topology with a single zone cannot satisfy `rf=3` and is
/// refused, so the spread is enforced by the label rather than being incidental.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t191_partition_replicas_are_spread_by_the_declared_label() {
    let root = tempfile::tempdir().expect("tempdir");
    let candidates = vec![
        node("n1", "a"),
        node("n2", "b"),
        node("n3", "c"),
        node("n4", "a"),
    ];
    let declaration =
        DistributionDeclaration::replicated(3, "lab", ["az"]).with_time_partition_ms(INTERVAL_MS);

    let plan = plan_partition_placement(
        &declaration,
        "metrics",
        &["az".to_string()],
        candidates.clone(),
    )
    .expect("three zones satisfy rf=3");
    assert_eq!(plan.anti_affinity_keys, vec!["az"]);
    assert_eq!(plan.targets.len(), 3, "one replica per node");
    let zones: Vec<&str> = plan
        .targets
        .iter()
        .map(|target| {
            candidates
                .iter()
                .find(|candidate| candidate.name == *target)
                .and_then(|candidate| candidate.labels.get("az").map(String::as_str))
                .expect("a planned node has its zone")
        })
        .collect();
    let mut distinct = zones.clone();
    distinct.sort_unstable();
    distinct.dedup();
    assert_eq!(
        distinct.len(),
        3,
        "three replicas, three zones: {zones:?} is not spread"
    );

    // The planned replicas are real engines; the extra in-zone node stays empty.
    let mut replicas = Vec::new();
    for (index, target) in plan.targets.iter().enumerate() {
        let engine = persistent_engine(root.path().join(format!("node-{index}"))).await;
        replicas.push(TimeSeriesReplica::durable(
            target.clone(),
            "lab",
            engine,
            Arc::new(DurableAccept::new(
                root.path().join(format!("log-{index}")),
                1,
            )),
        ));
    }
    let spare = memory_engine().await;

    let truth = fixture();
    let oldest = Partition::from_epoch(0, INTERVAL_MS);
    let written = append_fanout(
        &declaration,
        "lab",
        true,
        &replicas,
        "metrics",
        partition_batch(&truth, &oldest),
    )
    .await
    .expect("the planned replicas meet TWO");
    assert_eq!(written.write.required, 2);
    assert_eq!(written.appended.len(), 3);

    let scoped = all_series(oldest.start, oldest.end);
    for replica in &replicas {
        let result = replica
            .engine
            .range_partition(&scoped, &oldest)
            .expect("read the planned replica");
        assert_eq!(
            result.sample_count(),
            OLDEST_PARTITION_SAMPLES,
            "{} was planned and holds the partition",
            replica.node
        );
    }
    assert_eq!(
        spare
            .range_partition(&scoped, &oldest)
            .expect("read the unplanned node")
            .sample_count(),
        0,
        "an unplanned node never receives the partition"
    );

    // The same anti-affinity key on a topology that cannot spread: refused by
    // `004`, never silently collapsed into a co-located plan.
    let refused = plan_partition_placement(
        &declaration,
        "metrics",
        &["az".to_string()],
        vec![node("n1", "a"), node("n2", "a"), node("n3", "a")],
    )
    .expect_err("one zone cannot host three anti-affine replicas");
    assert!(matches!(
        refused,
        PlacementError::PlacementUnsatisfiable { .. }
    ));
}

// ---------------------------------------------------------------------------
// T192 — fan-out merge and the read-consistency gate
// ---------------------------------------------------------------------------

/// T192 (`021` US6.3/US6.4; FR-092): a range and an aggregate that span several
/// partitions **and** several shards fan out and merge into exactly the result
/// the single engine returns; a read that cannot meet its declared level fails
/// instead of returning the partial answers it did get.
///
/// Sharding is by partition — shard A owns the even partitions, shard B the odd
/// ones — so every `120s` window spans both shards. `avg` is deliberately not
/// decomposable: averaging two per-shard averages would be wrong, and this case
/// proves the samples are merged before the fold.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t192_fanout_merges_partitions_and_shards_and_the_read_gate_fails_closed() {
    let truth = fixture();

    // Ground truth: one engine holding the whole fixture.
    let single = memory_engine().await;
    append_partitioned(&single, &truth).await;
    let selector = fixture_selector();
    let expected_range = single.range(&selector).expect("single-engine range");
    assert_eq!(expected_range.sample_count(), TOTAL_SAMPLES);
    assert_eq!(
        engine_triples(&expected_range),
        truth_triples(&truth, selector.from, selector.to)
    );

    let avg = AggregateArgs::new(selector.clone(), 2 * INTERVAL_MS, AggFn::Avg)
        .expect("valid aggregate args");
    let expected_avg = single
        .aggregate_window(&avg)
        .expect("single-engine aggregate");
    assert_eq!(expected_avg.series.len(), 3);
    assert_eq!(expected_avg.series[0].samples.len(), 2, "two 120s windows");

    // Two shards, four partitions, interleaved so each window spans both.
    let shard_a = memory_engine().await;
    let shard_b = memory_engine().await;
    for epoch in 0..4 {
        let partition = Partition::from_epoch(epoch, INTERVAL_MS);
        let batch = partition_batch(&truth, &partition);
        let owner = if epoch % 2 == 0 { &shard_a } else { &shard_b };
        owner
            .append_partition(batch, &partition)
            .await
            .expect("the owning shard accepts its partition");
    }
    // The partition scope is real: a shard does not hold the partitions it does
    // not own.
    let even_partitions = [0i64, 2];
    for epoch in [1i64, 3] {
        let partition = Partition::from_epoch(epoch, INTERVAL_MS);
        assert_eq!(
            shard_a
                .range_partition(&selector, &partition)
                .expect("read")
                .sample_count(),
            0,
            "shard A does not own epoch:{epoch}"
        );
    }
    for epoch in even_partitions {
        let partition = Partition::from_epoch(epoch, INTERVAL_MS);
        assert_eq!(
            shard_b
                .range_partition(&selector, &partition)
                .expect("read")
                .sample_count(),
            0,
            "shard B does not own epoch:{epoch}"
        );
    }

    let sharded = DistributionDeclaration::replicated(1, "lab", Vec::<&str>::new())
        .with_sharding(2, ["host"]);
    let shards = vec![
        TimeSeriesReplica::new("shard-a", "lab", Arc::clone(&shard_a)),
        TimeSeriesReplica::new("shard-b", "lab", Arc::clone(&shard_b)),
    ];
    let fanout = read_fanout(&sharded, "lab", true, &shards, "metrics", &selector)
        .expect("the declared read level is met");
    assert_eq!(
        engine_triples(&fanout.merged),
        engine_triples(&expected_range),
        "the fan-out range is the single-engine range"
    );
    assert_eq!(fanout.read.required, 1);
    assert_eq!(fanout.answered_by, vec!["shard-a", "shard-b"]);
    assert_eq!(
        fanout.merged.partitions_read.len(),
        4,
        "the merge reports the union of the partitions both shards read"
    );

    let merged_avg =
        TimeSeriesEngine::aggregate_merged(&avg, fanout.merged).expect("fold the merged range");
    assert_eq!(
        aggregate_triples(&merged_avg),
        aggregate_triples(&expected_avg),
        "a non-decomposable avg is folded after the merge, not averaged twice"
    );

    // Replicated, not sharded: two replicas hold the same samples and the merge
    // dedupes them by `(series, ts)` instead of doubling the answer.
    let replica_two = memory_engine().await;
    append_partitioned(&replica_two, &truth).await;
    let replicated = DistributionDeclaration::replicated(2, "lab", ["az"]);
    let copies = vec![
        TimeSeriesReplica::new("n1", "lab", Arc::clone(&single)),
        TimeSeriesReplica::new("n2", "lab", Arc::clone(&replica_two)),
    ];
    let doubled = read_fanout(&replicated, "lab", true, &copies, "metrics", &selector)
        .expect("two replicas answer");
    assert_eq!(doubled.merged.sample_count(), TOTAL_SAMPLES);
    assert_eq!(
        engine_triples(&doubled.merged),
        engine_triples(&expected_range)
    );

    // A read that cannot meet its declared level fails closed. The declaration
    // names an absolute `ACKS(3)`; one of the three replicas is down (absent
    // from the live set), and the two that remain disagree — one is missing the
    // last partition. Returning them would be a silently stale answer, so the
    // declaration refuses instead. `ACKS(3)` is absolute, like `TWO`: it is never
    // clamped to the live set.
    let fresh = memory_engine().await;
    append_partitioned(&fresh, &truth).await;
    let stale = memory_engine().await;
    for epoch in 0..3 {
        let partition = Partition::from_epoch(epoch, INTERVAL_MS);
        stale
            .append_partition(partition_batch(&truth, &partition), &partition)
            .await
            .expect("the stale replica accepts three partitions");
    }
    assert_eq!(
        stale.range(&selector).expect("read").sample_count(),
        3 * 3 * 4,
        "the stale replica is genuinely behind"
    );
    let all_level = DistributionDeclaration::replicated(3, "lab", ["az"])
        .with_read_quorum(QuorumLevel::Acks(3));
    let live = vec![
        TimeSeriesReplica::new("n1", "lab", Arc::clone(&fresh)),
        TimeSeriesReplica::new("n2", "lab", Arc::clone(&stale)),
    ];
    let error = read_fanout(&all_level, "lab", true, &live, "metrics", &selector)
        .expect_err("two live replicas cannot satisfy ACKS(3)");
    match error {
        DistributionError::Timeseries(TimeseriesError::ConsistencyUnmet {
            level,
            required,
            achieved,
            domain,
        }) => {
            assert_eq!(level, "ACKS");
            assert_eq!(
                required, 3,
                "ACKS(3) is absolute, never clamped to the live set"
            );
            assert_eq!(
                achieved, 0,
                "placement reports no acks when the live set cannot form the level"
            );
            assert_eq!(domain, "lab");
        }
        other => panic!("expected consistency_unmet, got {other:?}"),
    }

    // The gate is the only difference: the same two live replicas under a level
    // they can meet answer normally.
    let two =
        DistributionDeclaration::replicated(3, "lab", ["az"]).with_read_quorum(QuorumLevel::Two);
    let met =
        read_fanout(&two, "lab", true, &live, "metrics", &selector).expect("two acks meet TWO");
    assert_eq!(
        met.merged.sample_count(),
        TOTAL_SAMPLES,
        "the fresh replica's full answer is merged, not the stale one"
    );
}

// ---------------------------------------------------------------------------
// T193 — live partition transfer
// ---------------------------------------------------------------------------

/// T193 (`021` US6.5; FR-092/SC-011): transferring a partition between engines
/// keeps queries answering throughout, and afterwards the sample counts are
/// exact on both sides — every sample of the transferred partition arrived
/// exactly once and no sample outside it moved.
///
/// The copy runs through the partition-scoped API only, so the target refuses
/// anything that does not belong to the partition. It yields between batches,
/// which is what lets the query task in the same `join!` keep reading while the
/// transfer is in flight.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t193_a_live_partition_transfer_keeps_answering_and_loses_no_sample() {
    let truth = fixture();
    let source = memory_engine().await;
    append_partitioned(&source, &truth).await;
    let target = memory_engine().await;

    let selector = fixture_selector();
    assert_eq!(
        source.range(&selector).expect("read").sample_count(),
        TOTAL_SAMPLES
    );

    let oldest = Partition::from_epoch(0, INTERVAL_MS);
    let done = Arc::new(AtomicBool::new(false));
    let copy_done = Arc::clone(&done);
    let transfer_source = Arc::clone(&source);
    let transfer_target = Arc::clone(&target);
    let transfer_partition = oldest.clone();
    let query_source = Arc::clone(&source);
    let query_target = Arc::clone(&target);
    let query_selector = selector.clone();

    let transfer = async move {
        let copied =
            copy_partition(&transfer_source, &transfer_target, &transfer_partition, 3).await;
        copy_done.store(true, Ordering::SeqCst);
        copied
    };
    let queries = async move {
        let mut rounds = 0usize;
        let mut last_transferred = 0usize;
        while !done.load(Ordering::SeqCst) {
            // Availability: the source keeps answering its whole answer, and the
            // target keeps answering, throughout the transfer.
            let source_count = query_source
                .range(&query_selector)
                .expect("the source answers during a transfer")
                .sample_count();
            assert_eq!(
                source_count, TOTAL_SAMPLES,
                "a transfer never hides a source sample mid-flight"
            );
            let target_count = query_target
                .range(&query_selector)
                .expect("the target answers during a transfer")
                .sample_count();
            assert!(
                target_count >= last_transferred,
                "transferred samples only accumulate ({last_transferred} -> {target_count})"
            );
            assert!(
                target_count <= OLDEST_PARTITION_SAMPLES,
                "the target never holds a sample outside the transferred partition"
            );
            last_transferred = target_count;
            rounds += 1;
            tokio::task::yield_now().await;
        }
        (rounds, last_transferred)
    };

    let (copied, (rounds, last_transferred)) = tokio::join!(transfer, queries);
    let copied = copied.expect("the partition copy succeeds");
    assert_eq!(copied.series, 3);
    assert_eq!(copied.samples, OLDEST_PARTITION_SAMPLES);
    assert!(
        rounds >= 2,
        "the queries ran while the transfer was in flight (only {rounds} round(s))"
    );
    assert!(
        last_transferred > 0,
        "a query observed a transferred sample"
    );

    // Exact counts on both sides: the target holds exactly the oldest partition.
    let target_all = target.range(&selector).expect("read");
    assert_eq!(target_all.sample_count(), OLDEST_PARTITION_SAMPLES);
    assert_eq!(
        engine_triples(&target_all),
        truth_triples(&truth, oldest.start, oldest.end - 1)
    );
    for epoch in 1..4 {
        let partition = Partition::from_epoch(epoch, INTERVAL_MS);
        assert_eq!(
            target
                .range_partition(&selector, &partition)
                .expect("read")
                .sample_count(),
            0,
            "epoch:{epoch} was not transferred"
        );
    }

    // The source keeps the surviving partitions and drops the retired one.
    let matcher = Matcher::parse(&format!("__name__={CONTAINER}")).expect("matcher");
    source
        .delete_series(vec![matcher], Some(oldest.end - 1))
        .await
        .expect("retire the transferred partition from the source");
    let source_after = source.range(&selector).expect("read");
    assert_eq!(
        source_after.sample_count(),
        TOTAL_SAMPLES - OLDEST_PARTITION_SAMPLES
    );
    assert_eq!(
        engine_triples(&source_after),
        truth_triples(&truth, oldest.end, SAMPLES_PER_SERIES as i64 * STEP_MS),
        "the source keeps exactly the partitions it still owns"
    );

    // The two engines together hold the whole fixture exactly once.
    let merged = TimeSeriesEngine::merge_shard_results([
        source_after,
        target.range(&selector).expect("read"),
    ]);
    assert_eq!(merged.sample_count(), TOTAL_SAMPLES);
    assert_eq!(
        engine_triples(&merged),
        truth_triples(&truth, 0, SAMPLES_PER_SERIES as i64 * STEP_MS),
        "no sample was lost and none was duplicated by the transfer"
    );
}

// ---------------------------------------------------------------------------
// T194 — the sub-case the harness cannot express, with its explicit reason
// ---------------------------------------------------------------------------

/// T194 (`021` contracts/conformance §5; FR-113): the one distribution sub-case
/// this harness cannot express is written down with its explicit reason, and the
/// published capability table carries the honest status for every distribution
/// row — never a silent skip.
///
/// The harness is a set of real engines in one process, not a cluster of
/// `spacestoraged` processes. Live **multiprocess** orchestration (three real
/// daemons joining a membership roster and serving a sharded, replicated
/// container over the wire) cannot be expressed here: the three-node membership
/// join is a known pre-existing red (`first_binary::g2_three_node_join_write_
/// quorum_two`, `_smoke_boot::smoke_boot_three`) and `ControlPlane`
/// auto-bootstrap is deferred. The **semantics** those daemons would exercise —
/// durable quorum acks, anti-affinity spread, fan-out merge and read
/// consistency — are what T190–T193 prove over real engines, so the rows that
/// claim them are `Supported` and the one row that would claim multiprocess
/// orchestration is `OutOfScopeForNow` with the reason attached.
#[test]
fn t194_the_harness_limitation_is_named_and_the_distribution_rows_are_honest() {
    // The sub-case this file cannot exercise, and why — named, not skipped.
    let unable = "live multiprocess cluster orchestration";
    let reason = "the harness runs real engines in one process; a three-daemon \
                  membership join is a known pre-existing red and ControlPlane \
                  bootstrap is deferred, so the same semantics are proven \
                  in-process by T190-T193";
    assert!(reason.contains("T190-T193"));

    // Every claimed distribution row is proven by a case in *this* binary.
    let proven = [
        "ts_distributed::t190_a_write_is_acknowledged_only_at_the_declared_durable_quorum",
        "ts_distributed::t191_partition_replicas_are_spread_by_the_declared_label",
        "ts_distributed::t192_fanout_merges_partitions_and_shards_and_the_read_gate_fails_closed",
        "ts_distributed::t193_a_live_partition_transfer_keeps_answering_and_loses_no_sample",
    ];
    let table = CapabilityTable::canonical();
    for construct in DISTRIBUTION_CAPABILITIES {
        let row = table
            .rows()
            .iter()
            .find(|row| row.construct == *construct)
            .unwrap_or_else(|| panic!("{construct} is not in the published table"));
        assert_eq!(row.status, CapabilityStatus::Supported, "{construct}");
        assert_eq!(row.group, "distribution", "{construct}");
        assert!(
            proven.contains(&row.conformance_ref.as_str()),
            "{construct} names {}, which is not a case in this binary",
            row.conformance_ref
        );
    }

    // The limitation is advertised as refused, carries the reason, and is not
    // claimed as supported anywhere.
    for (construct, published_reason) in DISTRIBUTION_LIMITATIONS {
        let row = table
            .rows()
            .iter()
            .find(|row| row.construct == *construct)
            .unwrap_or_else(|| panic!("{construct} is not in the published table"));
        assert_eq!(
            row.status,
            CapabilityStatus::OutOfScopeForNow,
            "{construct}"
        );
        assert_eq!(
            row.conformance_ref,
            "ts_distributed::t194_the_harness_limitation_is_named_and_the_distribution_rows_are_honest",
            "{construct}"
        );
        let note = row
            .note
            .as_deref()
            .unwrap_or_else(|| panic!("{construct} carries no reason"));
        assert!(
            note.contains("harness") && note.contains("T190"),
            "{construct}'s reason must name the harness limit and the in-process \
             coverage, got: {note}"
        );
        assert_eq!(*published_reason, note, "{construct}'s reason is published");
        assert!(
            !DISTRIBUTION_CAPABILITIES.contains(construct),
            "{construct} cannot be both refused and supported"
        );
    }
    assert!(
        table.status_count(CapabilityStatus::OutOfScopeForNow) > 0,
        "the refused status is actually used"
    );
    assert!(!unable.is_empty());
}
