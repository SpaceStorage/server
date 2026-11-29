//! Whole-partition time retention plus the per-series TTL expiry pass
//! (`021` FR-031/FR-050/FR-054; data-model §9; R25; T139).
//!
//! ## Time retention is a pure drop
//!
//! A partition is dropped **only** when its entire range is out of retention:
//! `partition_end <= now - retention_ms`. A partially expired partition is never
//! dropped and never rewritten, so the drop reports
//! `rewritten_surviving_bytes == 0` — there is nothing to rewrite
//! (`021` SC-004). A partition that is being dropped refuses new writes until it
//! vanishes.
//!
//! ## TTL rewrites the part, not the partition
//!
//! A per-row TTL (`expires_at`) is independent of the partition age. The expiry
//! pass walks the parts of **surviving** partitions and rewrites only a part that
//! actually holds an expired row; rows of unaffected series inside that part are
//! carried unchanged, and no partition is dropped. Read paths also hide a row
//! with `expires_at <= now`, so a row is invisible even before the pass runs.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use crate::blocking::ExecContext;
use crate::memtable::SortedRun;
use crate::model::sample::Sample;
use crate::part::{Part, PartSet};

/// The partition drop decision (`021` FR-031).
#[derive(Debug, Clone, Default)]
pub struct RetentionPlan {
    /// The partition epochs whose entire range is out of retention.
    pub drop_epochs: Vec<i64>,
    /// Every part of a dropped partition.
    pub drop: Vec<Arc<Part>>,
    /// Every part that survives, including a partially expired partition.
    pub keep: Vec<Arc<Part>>,
}

impl RetentionPlan {
    pub fn dropped_bytes(&self) -> u64 {
        self.drop.iter().map(|part| part.meta.bytes).sum()
    }

    pub fn dropped_partitions(&self) -> Vec<String> {
        self.drop_epochs
            .iter()
            .map(|epoch| crate::partition::partition_id(*epoch))
            .collect()
    }
}

/// Decide which partitions a `[now - retention_ms, now]` container drops.
///
/// The partition's own `interval_ms` defines its end, so a part cut with a
/// different interval still compares correctly. Parts are grouped by
/// `(partition_id, epoch)`, and a group drops as a unit.
pub fn plan(set: &PartSet, now: i64, retention_ms: i64) -> RetentionPlan {
    let cutoff = now.saturating_sub(retention_ms);
    let mut groups: BTreeMap<(String, i64), Vec<Arc<Part>>> = BTreeMap::new();
    for part in &set.parts {
        groups
            .entry((part.meta.partition_id.clone(), part.meta.epoch))
            .or_default()
            .push(Arc::clone(part));
    }
    let mut plan = RetentionPlan::default();
    for ((_, epoch), parts) in groups {
        let end = (epoch.saturating_add(1)).saturating_mul(parts[0].meta.interval_ms);
        if end <= cutoff {
            plan.drop_epochs.push(epoch);
            plan.drop.extend(parts);
        } else {
            plan.keep.extend(parts);
        }
    }
    plan.drop_epochs.sort_unstable();
    plan
}

/// Whether one part's partition is wholly out of retention.
pub fn partition_is_expired(part: &Part, now: i64, retention_ms: i64) -> bool {
    part.meta.partition_end() <= now.saturating_sub(retention_ms)
}

/// The TTL expiry result for one part (`021` FR-054; T131).
#[derive(Debug, Clone, Default)]
pub struct TtlOutcome {
    pub run: SortedRun,
    /// Rows removed because `expires_at <= now`.
    pub expired_samples: u64,
    /// Series that lost at least one row — the only series blocks a rewrite
    /// touches.
    pub rewritten_series: Vec<u64>,
}

impl TtlOutcome {
    /// Whether the part actually has to be rewritten.
    pub fn changed(&self) -> bool {
        self.expired_samples > 0
    }
}

/// Remove every expired row from one run (`021` FR-054).
///
/// Rows without a TTL and rows whose `expires_at` is still in the future are
/// kept verbatim. The series id set and the label dictionary are unchanged, so a
/// rewrite cannot make a series disappear from the index merely because its last
/// row expired (the series stays addressable by the container dictionary).
pub fn expire_ttl(run: &SortedRun, now: i64) -> TtlOutcome {
    let mut series: BTreeMap<u64, Vec<Sample>> = BTreeMap::new();
    let mut expired_samples = 0u64;
    let mut rewritten_series = Vec::new();
    for (series_id, samples) in &run.series {
        let mut kept = Vec::with_capacity(samples.len());
        let mut dropped = 0u64;
        for sample in samples {
            if sample.is_expired(now) {
                dropped += 1;
            } else {
                kept.push(sample.clone());
            }
        }
        expired_samples += dropped;
        if dropped > 0 {
            rewritten_series.push(*series_id);
        }
        series.insert(*series_id, kept);
    }
    let kept_run = SortedRun::from_series(series, run.labels.clone(), run.bytes, run.flushed_lsn);
    TtlOutcome {
        run: kept_run,
        expired_samples,
        rewritten_series,
    }
}

/// The reported outcome of one `retention_apply` (`021` US3.1; SC-004).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetentionResult {
    /// The partitions whose whole range was dropped, ascending.
    pub dropped_partitions: Vec<String>,
    /// Durable part files removed by the time-retention drop.
    pub dropped_parts: usize,
    /// Their accounted bytes.
    pub dropped_bytes: u64,
    /// Series still present after the drop.
    pub surviving_series: usize,
    /// Bytes rewritten into a **surviving** part by time retention. A pure
    /// whole-partition drop never rewrites, so this is always `0` (`021`
    /// SC-004).
    pub rewritten_surviving_bytes: u64,
    /// Rows removed by the TTL pass.
    pub ttl_expired_samples: u64,
    /// Parts rewritten because a row expired.
    pub ttl_rewritten_parts: usize,
    /// Where the work ran (assigned by the engine; `OffWorker` in production).
    pub context: ExecContext,
}

impl RetentionResult {
    /// The counters a pure time drop already determines.
    pub fn for_plan(plan: &RetentionPlan, surviving_series: usize) -> Self {
        Self {
            dropped_partitions: plan.dropped_partitions(),
            dropped_parts: plan.drop.len(),
            dropped_bytes: plan.dropped_bytes(),
            surviving_series,
            rewritten_surviving_bytes: 0,
            ttl_expired_samples: 0,
            ttl_rewritten_parts: 0,
            context: ExecContext::OffWorker,
        }
    }
}

/// The distinct series ids across a set of parts.
pub fn surviving_series(parts: &[Arc<Part>]) -> BTreeSet<u64> {
    let mut ids = BTreeSet::new();
    for part in parts {
        ids.extend(part.run.series.keys().copied());
    }
    ids
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::sample::{Sample, SampleValue};
    use crate::part::{Part, PartMeta, PartState};
    use crate::series_id::SeriesDictionary;

    const DAY: i64 = 86_400_000;

    fn part(epoch: i64, seq: u64, samples: &[(i64, Option<i64>)]) -> Arc<Part> {
        let mut dictionary = SeriesDictionary::new();
        let labels =
            crate::model::series::Labels::new([("__name__".to_string(), "m".to_string())]).unwrap();
        let id = dictionary.intern(&labels).unwrap();
        let mut series = BTreeMap::new();
        series.insert(
            id,
            samples
                .iter()
                .map(|(ts, expires_at)| {
                    let mut sample = Sample::new(*ts, SampleValue::F64(1.0));
                    sample.set_expires_at(*expires_at);
                    sample
                })
                .collect::<Vec<_>>(),
        );
        let run = SortedRun::from_series(series, dictionary, 0, 1);
        let meta = PartMeta {
            container_id: uuid::Uuid::nil(),
            partition_id: crate::partition::partition_id(epoch),
            epoch,
            interval_ms: DAY,
            level: 0,
            seq,
            min_ts: run.min_ts,
            max_ts: run.max_ts,
            series_min: id,
            series_max: id,
            samples: run.samples() as u64,
            flushed_lsn: 1,
            bytes: 4_096,
            codecs: vec![],
            encodings: vec![],
            checksum: 0,
            state: PartState::Durable,
        };
        Arc::new(Part::in_memory(meta, run))
    }

    /// T129: only a partition whose whole range is `end <= now - retention`
    /// drops, with `rewritten_surviving_bytes == 0`.
    #[test]
    fn t129_only_a_wholly_expired_partition_drops_and_nothing_is_rewritten() {
        let now = 10 * DAY;
        // Retain 3 days: partitions 0..=6 are wholly out (their end <= 7d);
        // partition 7 is [7d, 8d) and only partially expired; partition 9 is
        // current.
        let set = PartSet::new(
            vec![
                part(0, 1, &[(0, None)]),
                part(6, 1, &[(6 * DAY, None)]),
                part(7, 1, &[(7 * DAY, None)]),
                part(9, 1, &[(9 * DAY, None)]),
            ],
            1,
        );
        let plan = plan(&set, now, 3 * DAY);
        assert_eq!(plan.drop_epochs, vec![0, 6]);
        assert_eq!(plan.keep.len(), 2);
        assert!(plan.keep.iter().any(|part| part.meta.epoch == 7));
        assert!(
            plan.keep.iter().any(|part| part.meta.epoch == 9),
            "the current partition never drops"
        );

        let result = RetentionResult::for_plan(&plan, surviving_series(&plan.keep).len());
        assert_eq!(
            result.dropped_partitions,
            vec!["epoch:0".to_string(), "epoch:6".to_string()]
        );
        assert_eq!(result.dropped_parts, 2);
        assert_eq!(result.dropped_bytes, 8_192);
        assert_eq!(result.surviving_series, 1);
        assert_eq!(
            result.rewritten_surviving_bytes, 0,
            "whole-partition drop never rewrites a survivor"
        );
        assert_eq!(result.context, ExecContext::OffWorker);
    }

    /// T129: a partition that is `dropping` refuses writes until it is gone.
    #[test]
    fn t129_a_dropping_partition_refuses_new_writes() {
        let now = 10 * DAY;
        let set = PartSet::new(vec![part(0, 1, &[(0, None)])], 1);
        let plan = plan(&set, now, 3 * DAY);
        assert_eq!(plan.drop_epochs, vec![0]);

        let mut partition = crate::partition::Partition::from_epoch(0, DAY);
        assert!(partition.begin_drop());
        let refused = partition.accept_write(1).unwrap_err();
        assert!(refused.to_string().contains("dropping"), "{refused}");
        partition.finish_drop();
        assert!(!partition.state.accepts_writes());
    }

    /// T131: TTL expiry inside a surviving partition rewrites only the affected
    /// series and stops returning expired rows, while time retention stays
    /// partition-granular.
    #[test]
    fn t131_ttl_rewrites_only_the_affected_series_inside_a_surviving_partition() {
        let now = 100;
        let mut dictionary = SeriesDictionary::new();
        let mut series = BTreeMap::new();
        let affected = dictionary
            .intern(
                &crate::model::series::Labels::new([(
                    "__name__".to_string(),
                    "affected".to_string(),
                )])
                .unwrap(),
            )
            .unwrap();
        let untouched = dictionary
            .intern(
                &crate::model::series::Labels::new([(
                    "__name__".to_string(),
                    "untouched".to_string(),
                )])
                .unwrap(),
            )
            .unwrap();
        let mut row = |ts: i64, expires_at: Option<i64>| {
            let mut sample = Sample::new(ts, SampleValue::F64(ts as f64));
            sample.set_expires_at(expires_at);
            sample
        };
        series.insert(
            affected,
            vec![row(10, Some(50)), row(20, Some(500)), row(30, None)],
        );
        series.insert(untouched, vec![row(10, None), row(20, None)]);
        let run = SortedRun::from_series(series, dictionary, 0, 7);

        let outcome = expire_ttl(&run, now);
        assert_eq!(outcome.expired_samples, 1);
        assert_eq!(outcome.rewritten_series, vec![affected]);
        let times: Vec<i64> = outcome.run.series[&affected]
            .iter()
            .map(|sample| sample.ts)
            .collect();
        assert_eq!(times, vec![20, 30], "the expired row is gone");
        assert_eq!(
            outcome.run.series[&untouched].len(),
            2,
            "untouched series is intact"
        );
        assert!(outcome.changed());

        // A run with nothing expired is not rewritten at all.
        let clean = expire_ttl(&run, 1);
        assert!(!clean.changed());
        assert_eq!(clean.rewritten_series, Vec::<u64>::new());
        assert_eq!(clean.run.series, run.series);

        // Time retention remains partition-granular: the same partition is kept
        // even though a row inside it is expired.
        let set = PartSet::new(vec![part(0, 1, &[(0, Some(50))])], 1);
        let plan = plan(&set, now, DAY);
        assert!(
            plan.drop.is_empty(),
            "a TTL expiry never drops the partition"
        );
    }

    /// T131: `retention_apply { expire_ttl: true }` runs both passes and reports
    /// them separately.
    #[test]
    fn t131_the_result_reports_the_two_passes_separately() {
        let now = 10 * DAY;
        let set = PartSet::new(
            vec![
                part(0, 1, &[(0, None)]),
                part(9, 1, &[(9 * DAY, Some(now - 1))]),
            ],
            1,
        );
        let plan = plan(&set, now, 3 * DAY);
        let mut result = RetentionResult::for_plan(&plan, surviving_series(&plan.keep).len());
        let mut rewritten = 0;
        for part in &plan.keep {
            let outcome = expire_ttl(&part.run, now);
            if outcome.changed() {
                rewritten += 1;
                result.ttl_expired_samples += outcome.expired_samples;
            }
        }
        result.ttl_rewritten_parts = rewritten;
        assert_eq!(result.dropped_partitions, vec!["epoch:0".to_string()]);
        assert_eq!(result.ttl_expired_samples, 1);
        assert_eq!(result.ttl_rewritten_parts, 1);
        assert_eq!(result.rewritten_surviving_bytes, 0);
    }
}
