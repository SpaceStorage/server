//! Time-series-facing distribution wiring over `004`/`012` (`021` FR-082,
//! FR-090–FR-092; R18).
//!
//! The engine stays placement-free: [`TimeSeriesEngine`] owns partition-scoped
//! reads/writes ([`TimeSeriesEngine::append_partition`],
//! [`TimeSeriesEngine::range_partition`]) and the ordered merge of per-shard
//! results ([`TimeSeriesEngine::merge_shard_results`]). This module is the thin
//! adapter that hands the **declared** knobs to the crates that own the
//! semantics:
//!
//! - `spacestorage_placement` — partition placement, replica anti-affinity by
//!   label, write/read quorum, leaderless fan-out ([`plan_partition_placement`],
//!   [`append_fanout`], [`read_fanout`]);
//! - `spacestorage_replication` — the durable accept seam that produces a
//!   crash-durable ack only after the source log is fsynced;
//! - `spacestorage_internode` — the fabric gate for a distributed container and
//!   the ACK durability flag the quorum counts.
//!
//! Nothing here redefines quorum, placement or ordering: `TWO` is never clamped
//! to the live replica set, a shard is never chosen by this crate, and the merge
//! never reinterprets a timestamp. A case the in-process/live-TCP multi-node
//! harness cannot express is recorded explicitly by the conformance suite
//! (`crates/conformance/tests/ts_distributed.rs`, T194) instead of being skipped.

use std::sync::Arc;

use parking_lot::Mutex;
use spacestorage_internode::{FabricConfig, local_memory_ack, local_write_ack};
use spacestorage_placement::topology::NodeTopo;
use spacestorage_placement::{
    FanoutAck, FanoutRead, FanoutReadOutcome, FanoutReplica, FanoutWrite, FanoutWriteOutcome,
    PlacementError, PlacementPlan, PlanRequest, fanout_read, fanout_write, in_source_domain,
    plan_replicas,
};
use spacestorage_replication::DurableAccept;

use crate::model::container::{DistributionDeclaration, quorum_name};
use crate::{
    AppendArgs, AppendSeries, EngineError, Partition, RangeResult, Selector, TimeSeriesEngine,
    TimeseriesError,
};

/// A refused distribution operation (`021` T190–T193).
///
/// A `Placement` error is `004`/`012`'s own refusal passed through unchanged; a
/// `Timeseries` error is the engine's declaration/scope refusal. There is no
/// third, distribution-private quorum vocabulary.
#[derive(Debug, thiserror::Error)]
pub enum DistributionError {
    #[error(transparent)]
    Placement(#[from] PlacementError),
    #[error(transparent)]
    Timeseries(#[from] TimeseriesError),
    #[error("distribution_io: {detail}")]
    Io { detail: String },
}

impl From<EngineError> for DistributionError {
    fn from(error: EngineError) -> Self {
        match error {
            EngineError::Timeseries(error) => Self::Timeseries(error),
            EngineError::Storage(detail) => Self::Io { detail },
        }
    }
}

/// One real replica of a time-series container.
///
/// `accept` is the `012` durable-accept seam. A replica without it makes no
/// durability claim, exactly like a memory-mode container, so its ACK never
/// counts toward a declared write quorum (`004` FR-006 / `013`).
#[derive(Clone)]
pub struct TimeSeriesReplica {
    pub node: String,
    pub quorum_domain: String,
    pub engine: Arc<TimeSeriesEngine>,
    pub accept: Option<Arc<DurableAccept>>,
}

impl TimeSeriesReplica {
    /// A replica that serves reads and writes but claims no durability.
    pub fn new(
        node: impl Into<String>,
        quorum_domain: impl Into<String>,
        engine: Arc<TimeSeriesEngine>,
    ) -> Self {
        Self {
            node: node.into(),
            quorum_domain: quorum_domain.into(),
            engine,
            accept: None,
        }
    }

    /// A replica whose ACK is crash-durable only after `012` fsyncs its source
    /// log under `dir`.
    pub fn durable(
        node: impl Into<String>,
        quorum_domain: impl Into<String>,
        engine: Arc<TimeSeriesEngine>,
        accept: Arc<DurableAccept>,
    ) -> Self {
        Self {
            node: node.into(),
            quorum_domain: quorum_domain.into(),
            engine,
            accept: Some(accept),
        }
    }

    /// The `004` wire shape for this replica.
    pub fn wire(&self) -> FanoutReplica {
        FanoutReplica {
            node: self.node.clone(),
            quorum_domain: self.quorum_domain.clone(),
        }
    }
}

/// The `012`/`016` fabric gate a distributed declaration implies.
///
/// A single-node declaration needs neither internode nor replication; a
/// replicated or sharded one cannot run without both and without a named quorum
/// domain. The check reuses [`FabricConfig::require_always_on`] and converts its
/// refusal into the declaration refusal, so a missing domain is named as the
/// field that is wrong.
pub fn fabric_config(
    declaration: &DistributionDeclaration,
) -> Result<Option<FabricConfig>, TimeseriesError> {
    if !declaration.is_distributed() {
        return Ok(None);
    }
    FabricConfig::require_always_on(true, true, declaration.quorum_domain.clone())
        .map(Some)
        .map_err(|error| TimeseriesError::InvalidDistribution {
            field: "quorum_domain".into(),
            reason: error.to_string(),
        })
}

/// Plan the replicas of a time-partitioned container (`021` T191; `004` FR-020/
/// FR-021).
///
/// The declared anti-affinity labels are passed through untouched. When the
/// declaration names none and the replication factor is at least two, `004`
/// resolves the finest topology ladder key itself — this adapter never invents a
/// placement rule.
pub fn plan_partition_placement(
    declaration: &DistributionDeclaration,
    container: impl Into<String>,
    topology_ladder: &[String],
    candidates: Vec<NodeTopo>,
) -> Result<PlacementPlan, PlacementError> {
    plan_replicas(&PlanRequest {
        container: container.into(),
        replication_factor: declaration.replication_factor,
        anti_affinity_keys: declaration.anti_affinity_labels.clone(),
        topology_ladder: topology_ladder.to_vec(),
        candidates,
    })
}

/// One acknowledged fan-out write (`021` T190).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppendFanoutOutcome {
    /// The `004` outcome: contacted replicas, durable acks, required level.
    pub write: FanoutWriteOutcome,
    /// The replicas whose engine accepted the batch (durable or not).
    pub appended: Vec<String>,
}

/// Fan a sample batch out over the in-domain replicas and acknowledge it only
/// once the **declared** write level is met (`021` T190; FR-090/FR-082).
///
/// The decision is `placement::fanout_write`'s alone. This function contributes
/// two time-series-facing things: the batch payload is the engine's append body,
/// and a replica's ACK is durable only when its `012` durable accept seam
/// succeeded **and** the engine reports the write durable. A write below the
/// declared level returns `consistency_unmet` and no acknowledgement; a partially
/// written replica is `012`'s retry/reap problem, never a client-visible success.
pub async fn append_fanout(
    declaration: &DistributionDeclaration,
    coordinator_domain: &str,
    coordinator_is_member: bool,
    replicas: &[TimeSeriesReplica],
    container_id: impl Into<String>,
    args: AppendArgs,
) -> Result<AppendFanoutOutcome, DistributionError> {
    let container_id = container_id.into();
    let value = encode_append(&args);
    let key = args
        .series
        .first()
        .map(|series| series.labels.canonical_key().into_bytes())
        .unwrap_or_default();
    let write = FanoutWrite {
        container_id,
        key,
        value,
        stamp_physical: 0,
        stamp_logical: 0,
    };
    let wire_replicas: Vec<FanoutReplica> = replicas.iter().map(TimeSeriesReplica::wire).collect();
    let live_in_domain = in_source_domain(&wire_replicas, &declaration.quorum_domain).len() as u32;
    let source_domain = declaration.quorum_domain.clone();
    let write_level = declaration.write_quorum;
    let owned: Vec<TimeSeriesReplica> = replicas.to_vec();
    let args = Arc::new(args);
    let coordinator_domain = coordinator_domain.to_string();
    let handle = tokio::runtime::Handle::try_current().map_err(|error| DistributionError::Io {
        detail: format!("a fan-out write needs a Tokio runtime: {error}"),
    })?;

    // `fanout_write` takes a synchronous send closure because placement owns the
    // decision; the replica write itself is async (source-log fsync + engine
    // append). The blocking pool is the right place to bridge the two, and it is
    // the same pool the engine already uses for durability work (Constitution II).
    let (outcome, appended, durable) = tokio::task::spawn_blocking(move || {
        let appended: Mutex<Vec<String>> = Mutex::new(Vec::new());
        let durable: Mutex<u32> = Mutex::new(0);
        let outcome = fanout_write(
            &coordinator_domain,
            &source_domain,
            coordinator_is_member,
            &wire_replicas,
            &write,
            write_level,
            |wire| {
                let replica = owned
                    .iter()
                    .find(|replica| replica.node == wire.node)
                    .expect("the wire set is built from this replica set");
                let ack = handle.block_on(replica_append(replica, Arc::clone(&args)));
                if ack.ok {
                    appended.lock().push(wire.node.clone());
                }
                if ack.ok && ack.durable {
                    *durable.lock() += 1;
                }
                ack
            },
        );
        (outcome, appended.into_inner(), durable.into_inner())
    })
    .await
    .map_err(|error| DistributionError::Io {
        detail: format!("fan-out task: {error}"),
    })?;

    let write = match outcome {
        Ok(write) => write,
        // A write below the declared level is the engine's `consistency_unmet`,
        // naming the same level the declaration names and the durable acks that
        // were actually achieved. It is never a partial success: every replica
        // that accepted the batch is `012`'s in-doubt write to retry or reap, not
        // a client-visible acknowledgement.
        Err(PlacementError::QuorumUnsatisfiable) => {
            return Err(TimeseriesError::ConsistencyUnmet {
                level: quorum_name(declaration.write_quorum).to_string(),
                required: declaration.write_quorum.required_acks(live_in_domain),
                achieved: durable,
                domain: declaration.quorum_domain.clone(),
            }
            .into());
        }
        Err(error) => return Err(error.into()),
    };

    Ok(AppendFanoutOutcome { write, appended })
}

/// One replica's write with the `012` durable accept seam in front of the engine.
async fn replica_append(replica: &TimeSeriesReplica, args: Arc<AppendArgs>) -> FanoutAck {
    let mut durable_log = false;
    if let Some(accept) = &replica.accept {
        match accept.ack_after_durable(encode_append(&args)).await {
            // `012` only produces a durable ACK after fsync; a failure here is a
            // failed replica, never a success-shaped ACK.
            Ok(_) => durable_log = true,
            Err(_) => {
                return FanoutAck {
                    replica: replica.node.clone(),
                    ok: false,
                    durable: false,
                    value: None,
                    stamp_physical: None,
                    stamp_logical: None,
                };
            }
        }
    }
    match replica.engine.append((*args).clone()).await {
        Ok(ack) => {
            // The durability flag comes from the `012` seam, through the
            // `spacestorage_internode` ACK vocabulary the quorum counts.
            let rpc = if durable_log && ack.durable {
                local_write_ack(true)
            } else {
                local_memory_ack()
            };
            FanoutAck {
                replica: replica.node.clone(),
                ok: true,
                durable: rpc.durable,
                value: None,
                stamp_physical: None,
                stamp_logical: None,
            }
        }
        Err(_) => FanoutAck {
            replica: replica.node.clone(),
            ok: false,
            durable: false,
            value: None,
            stamp_physical: None,
            stamp_logical: None,
        },
    }
}

/// The answer of an acknowledged fan-out read (`021` T192).
#[derive(Debug, Clone, PartialEq)]
pub struct ReadFanoutOutcome {
    /// The `004` outcome: contacted replicas, acks, required level.
    pub read: FanoutReadOutcome,
    /// The ordered merge of every replica that answered.
    pub merged: RangeResult,
    /// The replicas whose range read is part of `merged`.
    pub answered_by: Vec<String>,
}

/// Fan a range read out over the in-domain replicas and merge the answers
/// (`021` T192; FR-092).
///
/// The declared read level is a gate, not an optimisation: when fewer replicas
/// answer than the declaration requires, the read fails with
/// `consistency_unmet` naming the level, the required count and the domain. It
/// never returns the replies it did get, because those could be stale
/// (`004`/`012` consistency, reused unchanged).
///
/// When the gate is met, the per-replica ranges are merged by the engine's
/// ordered merge — grouping is *not* done by placement's LWW pick, because a
/// time-series read is a range of samples, not one key.
pub fn read_fanout(
    declaration: &DistributionDeclaration,
    coordinator_domain: &str,
    coordinator_is_member: bool,
    replicas: &[TimeSeriesReplica],
    container_id: impl Into<String>,
    selector: &Selector,
) -> Result<ReadFanoutOutcome, DistributionError> {
    let wire_replicas: Vec<FanoutReplica> = replicas.iter().map(TimeSeriesReplica::wire).collect();
    let live_in_domain = in_source_domain(&wire_replicas, &declaration.quorum_domain).len() as u32;
    let required = declaration.read_quorum.required_acks(live_in_domain);
    let read = FanoutRead {
        container_id: container_id.into(),
        key: selector_key(selector),
    };
    let mut answers: Vec<(String, RangeResult)> = Vec::new();

    let outcome = fanout_read(
        coordinator_domain,
        &declaration.quorum_domain,
        coordinator_is_member,
        &wire_replicas,
        &read,
        declaration.read_quorum,
        |wire| {
            let replica = replicas
                .iter()
                .find(|replica| replica.node == wire.node)
                .expect("the wire set is built from this replica set");
            match replica.engine.range(selector) {
                Ok(result) => {
                    answers.push((replica.node.clone(), result));
                    FanoutAck {
                        replica: replica.node.clone(),
                        ok: true,
                        durable: false,
                        value: None,
                        stamp_physical: None,
                        stamp_logical: None,
                    }
                }
                Err(_) => FanoutAck {
                    replica: replica.node.clone(),
                    ok: false,
                    durable: false,
                    value: None,
                    stamp_physical: None,
                    stamp_logical: None,
                },
            }
        },
    );

    let read = match outcome {
        Ok(read) => read,
        Err(_) => {
            return Err(TimeseriesError::ConsistencyUnmet {
                level: quorum_name(declaration.read_quorum).to_string(),
                required,
                achieved: answers.len() as u32,
                domain: declaration.quorum_domain.clone(),
            }
            .into());
        }
    };

    let answered_by: Vec<String> = answers.iter().map(|(node, _)| node.clone()).collect();
    let merged =
        TimeSeriesEngine::merge_shard_results(answers.into_iter().map(|(_, result)| result));
    Ok(ReadFanoutOutcome {
        read,
        merged,
        answered_by,
    })
}

/// The remainder of a finished partition copy (`021` T193).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PartitionCopy {
    pub series: usize,
    pub samples: usize,
}

/// Copy one partition from `source` into `target` in bounded batches
/// (`021` T193; FR-092).
///
/// The copy is expressed entirely through the engine's partition-scoped
/// API: `range_partition` on the source and `append_partition` on the target, so
/// the target refuses a sample that does not belong to the partition (a copy can
/// never smuggle an extra sample into the target's other partitions). Between
/// batches the task yields, which is what keeps queries answering during a live
/// transfer.
pub async fn copy_partition(
    source: &TimeSeriesEngine,
    target: &TimeSeriesEngine,
    partition: &Partition,
    batch_samples: usize,
) -> Result<PartitionCopy, DistributionError> {
    let selector = all_series_selector(partition.start, partition.end)?;
    let read = source.range_partition(&selector, partition)?;
    let mut samples = 0usize;
    let mut series_count = 0usize;
    for series in read.series {
        series_count += 1;
        for chunk in series.samples.chunks(batch_samples.max(1)) {
            let args = AppendArgs::new([AppendSeries::new(series.labels.clone(), chunk.to_vec())?]);
            target.append_partition(args, partition).await?;
            samples += chunk.len();
            tokio::task::yield_now().await;
        }
    }
    Ok(PartitionCopy {
        series: series_count,
        samples,
    })
}

/// A selector that matches every series in a window. `__name__` is mandatory on
/// every stored series (`021` FR-025), so `.+` selects the whole container.
pub fn all_series_selector(from: i64, to: i64) -> Result<Selector, TimeseriesError> {
    Selector::parse([r#"__name__=~".+""#], from, to)
}

/// The deterministic read key reported to `012`: matchers then window.
fn selector_key(selector: &Selector) -> Vec<u8> {
    let mut text = String::new();
    for matcher in &selector.matchers {
        text.push_str(&matcher.name);
        text.push_str(matcher.op.as_str());
        text.push_str(&matcher.value);
        text.push('\u{0}');
    }
    text.push_str(&format!("[{}..{})", selector.from, selector.to));
    text.into_bytes()
}

/// The append body handed to `012` as the replicated payload.
fn encode_append(args: &AppendArgs) -> Vec<u8> {
    let series: Vec<serde_json::Value> = args
        .series
        .iter()
        .map(|series| {
            serde_json::json!({
                "labels": series.labels.to_map(),
                "samples": series.samples.iter().map(|sample| {
                    let mut entry = serde_json::json!({
                        "ts": sample.ts,
                        "kind": sample.value.kind(),
                    });
                    if let Some(value) = sample.value.as_f64() {
                        entry["value"] = serde_json::json!(value);
                    }
                    if let crate::SampleValue::Histogram(histogram) = &sample.value {
                        entry["histogram"] = histogram.to_json();
                    }
                    if let Some(exemplar) = &sample.exemplar {
                        entry["exemplar"] = exemplar.to_json();
                    }
                    entry
                }).collect::<Vec<_>>(),
            })
        })
        .collect();
    serde_json::to_vec(&serde_json::json!({ "series": series }))
        .expect("append payload is encodable")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::container::DistributionDeclaration;
    use std::collections::BTreeMap;

    fn node(name: &str, az: &str) -> NodeTopo {
        NodeTopo {
            name: name.into(),
            labels: BTreeMap::from([("az".into(), az.into())]),
            quorum_domain: "lab".into(),
            no_tenant_data: false,
        }
    }

    /// T197 (`021` FR-091): the declared anti-affinity label is the only knob the
    /// adapter passes to `004`, and the planner is the one that spreads replicas.
    #[test]
    fn t197_the_declared_label_is_the_anti_affinity_key() {
        let declaration = DistributionDeclaration::replicated(3, "lab", ["az"]);
        let plan = plan_partition_placement(
            &declaration,
            "metrics",
            &["az".to_string()],
            vec![node("n1", "a"), node("n2", "b"), node("n3", "c")],
        )
        .expect("three zones satisfy RF=3");
        assert_eq!(plan.anti_affinity_keys, vec!["az"]);
        assert_eq!(plan.targets, vec!["n1", "n2", "n3"]);

        let refused = plan_partition_placement(
            &declaration,
            "metrics",
            &["az".to_string()],
            vec![node("n1", "a"), node("n2", "a"), node("n3", "a")],
        )
        .unwrap_err();
        assert!(matches!(
            refused,
            PlacementError::PlacementUnsatisfiable { .. }
        ));
    }

    /// An empty declaration with RF>=2 is resolved by `004` from the ladder — the
    /// adapter does not invent it.
    #[test]
    fn t197_an_empty_declaration_defers_to_the_planner_default() {
        let declaration = DistributionDeclaration::replicated(2, "lab", Vec::<&str>::new());
        let plan = plan_partition_placement(
            &declaration,
            "metrics",
            &["rack".to_string(), "az".to_string()],
            vec![
                NodeTopo {
                    name: "n1".into(),
                    labels: BTreeMap::from([
                        ("rack".into(), "r1".into()),
                        ("az".into(), "a".into()),
                    ]),
                    quorum_domain: "lab".into(),
                    no_tenant_data: false,
                },
                NodeTopo {
                    name: "n2".into(),
                    labels: BTreeMap::from([
                        ("rack".into(), "r2".into()),
                        ("az".into(), "a".into()),
                    ]),
                    quorum_domain: "lab".into(),
                    no_tenant_data: false,
                },
            ],
        )
        .expect("two racks satisfy RF=2");
        assert_eq!(plan.anti_affinity_keys, vec!["rack"]);
    }

    /// The fabric gate: single node needs nothing, a distributed declaration
    /// needs internode + replication + a domain.
    #[test]
    fn t197_a_distributed_declaration_requires_the_fabric() {
        assert!(
            fabric_config(&DistributionDeclaration::single_node())
                .unwrap()
                .is_none()
        );

        let config = fabric_config(&DistributionDeclaration::replicated(2, "lab", ["az"]))
            .unwrap()
            .expect("replicated containers are distributed");
        assert!(config.internode_bound);
        assert!(config.replication_bound);
        assert_eq!(config.quorum_domain, "lab");

        let empty_domain = DistributionDeclaration::replicated(2, "", ["az"]);
        let error = fabric_config(&empty_domain).unwrap_err();
        assert!(matches!(
            error,
            TimeseriesError::InvalidDistribution { ref field, .. } if field == "quorum_domain"
        ));
    }
}
