//! Size-tiered L0 and levelled L1+ merge **inside** a partition (`021` FR-034;
//! R5; storage-layout §4; T138).
//!
//! Merging is per partition: a pure time-retention container never merges across
//! a partition boundary, because retention drops whole partitions and a
//! cross-partition part would make that drop impossible.
//!
//! ## Write-then-swap
//!
//! A merge is a pure function over the input runs ([`merge_runs`]) followed by a
//! publication that is exactly the manifest sequence `pin inputs → merge → write
//! new part(s) → fsync → swap manifest → delete inputs`. A crash before the swap
//! leaves the old manifest authoritative and the new part files are reaped as
//! orphans on boot (see [`crate::part::PartManifest::open`]); a reader pins one
//! `Arc<PartSet>`, so it observes either the inputs or the merged part, never a
//! partial one (`021` T126).
//!
//! The winner of a duplicate `(series, ts)` is the shared [`memtable::resolve`]
//! decision, so insert, WAL replay and merge cannot disagree (`021` T127).

use std::collections::BTreeMap;
use std::sync::Arc;

use crate::memtable::{self, DedupOptions, DedupOutcome, SortedRun};
use crate::model::options::DedupRule;
use crate::model::sample::Sample;
use crate::part::{Part, PartSet};
use crate::series_id::SeriesDictionary;
use crate::tombstone::Tombstones;

/// When a level is merged (`021` R5): `l0_trigger` comparable L0 parts, and
/// `level_trigger` parts at L1+.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MergePolicy {
    pub l0_trigger: usize,
    pub level_trigger: usize,
}

impl Default for MergePolicy {
    fn default() -> Self {
        Self {
            l0_trigger: 4,
            level_trigger: 4,
        }
    }
}

/// One merge: the inputs and the level the output lands at.
#[derive(Debug, Clone)]
pub struct MergeJob {
    pub epoch: i64,
    pub interval_ms: i64,
    pub input_level: u8,
    pub output_level: u8,
    pub inputs: Vec<Arc<Part>>,
}

impl MergeJob {
    /// The partition id of the job.
    pub fn partition_id(&self) -> String {
        self.inputs
            .first()
            .map(|part| part.meta.partition_id.clone())
            .unwrap_or_else(|| crate::partition::partition_id(self.epoch))
    }

    /// Samples in the inputs.
    pub fn samples(&self) -> usize {
        self.inputs.iter().map(|part| part.run.samples()).sum()
    }
}

/// Plan the merges the current part set asks for (`021` T138).
///
/// Per partition: an L0 group of at least `l0_trigger` parts merges into L1;
/// otherwise the first level at L1+ with at least `level_trigger` parts merges
/// into the next level. At most one job per partition per call, so the manifest
/// swap stays small and deterministic.
pub fn plan(set: &PartSet, policy: &MergePolicy) -> Vec<MergeJob> {
    let mut by_epoch: BTreeMap<i64, Vec<Arc<Part>>> = BTreeMap::new();
    for part in &set.parts {
        by_epoch
            .entry(part.meta.epoch)
            .or_default()
            .push(Arc::clone(part));
    }
    let mut jobs = Vec::new();
    for (epoch, mut parts) in by_epoch {
        parts.sort_by_key(|part| (part.meta.level, part.meta.seq));
        let l0: Vec<Arc<Part>> = parts
            .iter()
            .filter(|part| part.meta.level == 0)
            .cloned()
            .collect();
        if l0.len() >= policy.l0_trigger {
            jobs.push(MergeJob {
                epoch,
                interval_ms: l0[0].meta.interval_ms,
                input_level: 0,
                output_level: 1,
                inputs: l0,
            });
            continue;
        }
        let mut levels: BTreeMap<u8, Vec<Arc<Part>>> = BTreeMap::new();
        for part in parts.iter().filter(|part| part.meta.level >= 1) {
            levels
                .entry(part.meta.level)
                .or_default()
                .push(Arc::clone(part));
        }
        if let Some((level, group)) = levels
            .into_iter()
            .find(|(_, group)| group.len() >= policy.level_trigger)
        {
            jobs.push(MergeJob {
                epoch,
                interval_ms: group[0].meta.interval_ms,
                input_level: level,
                output_level: level.saturating_add(1),
                inputs: group,
            });
        }
    }
    jobs
}

/// Merge the input runs into one sorted run (`021` T138).
///
/// Idempotent and, for disjoint inputs, commutative: every input sample is
/// either kept once or superseded by the shared dedup decision, and tombstoned
/// samples are dropped here — so `merge(merge(a,b),c) == merge(a,b,c)` and a
/// merge never resurrects a deleted range.
pub fn merge_runs(inputs: &[Arc<Part>], dedup: DedupOptions, tombstones: &Tombstones) -> SortedRun {
    // The inputs are applied in a stable order so the result does not depend on
    // the caller's vector order for duplicate keys.
    let mut ordered: Vec<&Arc<Part>> = inputs.iter().collect();
    ordered.sort_by_key(|part| (part.meta.level, part.meta.seq));

    let mut labels = SeriesDictionary::new();
    let mut series: BTreeMap<u64, Vec<Sample>> = BTreeMap::new();
    let mut flushed_lsn = 0u64;

    for part in ordered {
        let _ = labels.merge(&part.run.labels);
        flushed_lsn = flushed_lsn.max(part.run.flushed_lsn);
        for (series_id, samples) in &part.run.series {
            let incoming: Vec<Sample> = samples
                .iter()
                .filter(|sample| !tombstones.hidden(*series_id, sample.ts, sample.ordinal))
                .cloned()
                .collect();
            let target = series.entry(*series_id).or_default();
            let existing = std::mem::take(target);
            *target = merge_two_sorted(&existing, &incoming, dedup);
        }
    }
    series.retain(|_, samples| !samples.is_empty());
    let bytes = series.values().flat_map(|samples| samples.iter()).count() as u64 * 32;
    SortedRun::from_series(series, labels, bytes, flushed_lsn)
}

/// Merge two ascending sample vectors, resolving equal timestamps with the
/// shared dedup decision. `existing` order wins on an equal-ordinal tie, which
/// keeps a repeated merge byte-identical.
fn merge_two_sorted(existing: &[Sample], incoming: &[Sample], dedup: DedupOptions) -> Vec<Sample> {
    let mut out = Vec::with_capacity(existing.len() + incoming.len());
    let (mut left, mut right) = (0usize, 0usize);
    while left < existing.len() && right < incoming.len() {
        match existing[left].ts.cmp(&incoming[right].ts) {
            std::cmp::Ordering::Less => {
                out.push(existing[left].clone());
                left += 1;
            }
            std::cmp::Ordering::Greater => {
                out.push(incoming[right].clone());
                right += 1;
            }
            std::cmp::Ordering::Equal => {
                let outcome = if dedup.enabled {
                    memtable::resolve(dedup.rule, existing[left].ordinal, incoming[right].ordinal)
                } else {
                    DedupOutcome::TakeIncoming
                };
                let winner = if matches!(outcome, DedupOutcome::TakeIncoming) {
                    incoming[right].clone()
                } else {
                    existing[left].clone()
                };
                out.push(winner);
                left += 1;
                right += 1;
            }
        }
    }
    out.extend_from_slice(&existing[left..]);
    out.extend_from_slice(&incoming[right..]);
    out
}

/// The merge policy a container's dedup rule feeds (the rule itself is not a
/// policy knob, only the winner decision is shared).
pub fn dedup_options(rule: DedupRule) -> DedupOptions {
    DedupOptions {
        enabled: true,
        rule,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::sample::SampleValue;
    use crate::part::{PartMeta, PartState};

    fn part(seq: u64, level: u8, samples: &[(u64, i64, f64, u64)]) -> Arc<Part> {
        let mut dictionary = SeriesDictionary::new();
        let mut series: BTreeMap<u64, Vec<Sample>> = BTreeMap::new();
        for (id, ts, value, ordinal) in samples {
            let labels =
                crate::model::series::Labels::new([("__name__".to_string(), format!("m{id}"))])
                    .unwrap();
            dictionary.intern(&labels).unwrap();
            series
                .entry(*id)
                .or_default()
                .push(Sample::new(*ts, SampleValue::F64(*value)).with_ordinal(*ordinal));
        }
        let run = SortedRun::from_series(series, dictionary, 0, 1);
        let meta = PartMeta {
            container_id: uuid::Uuid::nil(),
            partition_id: "epoch:0".into(),
            epoch: 0,
            interval_ms: 86_400_000,
            level,
            seq,
            min_ts: run.min_ts,
            max_ts: run.max_ts,
            series_min: 0,
            series_max: 0,
            samples: run.samples() as u64,
            flushed_lsn: run.flushed_lsn,
            bytes: 0,
            codecs: vec![],
            encodings: vec![],
            checksum: 0,
            state: PartState::Durable,
        };
        Arc::new(Part::in_memory(meta, run))
    }

    fn dedup() -> DedupOptions {
        dedup_options(DedupRule::LastWriteWins)
    }

    /// T125: L0 merges at the size trigger, L1+ merges level by level, and a
    /// pure time-retention container never merges across a partition.
    #[test]
    fn t125_size_tiered_l0_and_levelled_l1_plan_inside_one_partition() {
        let policy = MergePolicy {
            l0_trigger: 3,
            level_trigger: 2,
        };
        let set = PartSet::new(
            vec![
                part(1, 0, &[(1, 10, 1.0, 1)]),
                part(2, 0, &[(1, 20, 2.0, 2)]),
                part(3, 0, &[(1, 30, 3.0, 3)]),
            ],
            1,
        );
        let jobs = plan(&set, &policy);
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].input_level, 0);
        assert_eq!(jobs[0].output_level, 1);
        assert_eq!(jobs[0].inputs.len(), 3);
        assert_eq!(jobs[0].samples(), 3);

        // Below the trigger: no job.
        let small = PartSet::new(
            vec![
                part(1, 0, &[(1, 10, 1.0, 1)]),
                part(2, 0, &[(1, 20, 2.0, 2)]),
            ],
            1,
        );
        assert!(plan(&small, &policy).is_empty());

        // Levelled: three L1 parts at trigger 2 merge into L2, and the L0 group
        // that is below its own trigger does not block it.
        let levelled = PartSet::new(
            vec![
                part(1, 0, &[(1, 10, 1.0, 1)]),
                part(2, 1, &[(1, 20, 2.0, 2)]),
                part(3, 1, &[(1, 30, 3.0, 3)]),
            ],
            1,
        );
        let jobs = plan(&levelled, &policy);
        assert_eq!(jobs.len(), 1);
        assert_eq!((jobs[0].input_level, jobs[0].output_level), (1, 2));

        // Two partitions never merge together.
        let mut across = PartSet::new(vec![part(1, 0, &[(1, 10, 1.0, 1)])], 1);
        let mut other = part(2, 0, &[(1, 20, 2.0, 2)]);
        // Give the second part another partition by rewriting its metadata.
        let mut meta = other.meta.clone();
        meta.epoch = 1;
        meta.partition_id = "epoch:1".into();
        other = Arc::new(Part::in_memory(meta, other.run.clone()));
        across.parts.push(other);
        across
            .parts
            .sort_by_key(|part| (part.meta.epoch, part.meta.level, part.meta.seq));
        assert!(plan(&across, &policy).is_empty());
    }

    /// T125: `merge(merge(a,b),c) == merge(a,b,c)` for disjoint inputs, and a
    /// duplicate resolves to the same deterministic winner at every step.
    #[test]
    fn t125_merge_is_idempotent_commutative_and_deterministic_for_disjoint_inputs() {
        let a = part(1, 0, &[(1, 10, 1.0, 1)]);
        let b = part(2, 0, &[(2, 20, 2.0, 2)]);
        let c = part(3, 0, &[(3, 30, 3.0, 3)]);
        let tombstones = Tombstones::new();

        let all = merge_runs(&[a.clone(), b.clone(), c.clone()], dedup(), &tombstones);
        let left_assoc = {
            let ab = merge_runs(&[a.clone(), b.clone()], dedup(), &tombstones);
            let ab_part = part_from_run(10, 1, ab);
            merge_runs(&[ab_part, c.clone()], dedup(), &tombstones)
        };
        assert_eq!(left_assoc, all, "associativity over disjoint inputs");
        assert_eq!(all.samples(), 3);

        // Idempotent: merging the merged run with itself keeps the data.
        let merged_part = part_from_run(11, 1, all.clone());
        let twice = merge_runs(&[merged_part.clone(), merged_part], dedup(), &tombstones);
        assert_eq!(twice.series, all.series);

        // Deterministic winner: the higher ordinal wins under last_write_wins ...
        let low = part(1, 0, &[(1, 10, 1.0, 5)]);
        let high = part(2, 0, &[(1, 10, 2.0, 9)]);
        let winner = merge_runs(&[low.clone(), high.clone()], dedup(), &tombstones);
        assert_eq!(winner.series[&1][0].as_f64(), Some(2.0));
        let reversed = merge_runs(&[high, low.clone()], dedup(), &tombstones);
        assert_eq!(
            reversed.series, winner.series,
            "input order does not decide"
        );

        // ... and the lowest under first_write_wins.
        let first = merge_runs(
            &[low, part(2, 0, &[(1, 10, 2.0, 9)])],
            dedup_options(DedupRule::FirstWriteWins),
            &tombstones,
        );
        assert_eq!(first.series[&1][0].as_f64(), Some(1.0));
    }

    /// T125: a merge never resurrects a tombstoned range.
    #[test]
    fn t125_a_merge_drops_a_tombstoned_range_and_keeps_newer_writes() {
        let old = part(1, 0, &[(1, 10, 1.0, 1), (1, 20, 2.0, 2)]);
        let newer = part(2, 0, &[(1, 15, 9.0, 7)]);
        let mut tombstones = Tombstones::new();
        tombstones.record(crate::tombstone::Tombstone::new(Some(1), 20, 5));

        let merged = merge_runs(&[old, newer], dedup(), &tombstones);
        // ts 10 and 20 were written before the tombstone and are gone; ts 15 was
        // rewritten after it and stays.
        let times: Vec<i64> = merged.series[&1].iter().map(|sample| sample.ts).collect();
        assert_eq!(times, vec![15]);
        assert_eq!(merged.series[&1][0].as_f64(), Some(9.0));
    }

    /// T126: a crash before the manifest swap leaves the old set authoritative
    /// and the new part is reaped on boot; a reader sees one version, never a
    /// partial one.
    #[tokio::test]
    async fn t126_a_crash_before_the_swap_reaps_the_new_part() {
        use crate::part::writer::{PartId, PartWriterConfig, write_part};
        use crate::part::{PARTS_DIR, PartManifest};

        let dir = tempfile::tempdir().unwrap();
        let manifest = PartManifest::open(dir.path()).unwrap().manifest;
        let input_path = dir.path().join(PARTS_DIR).join("epoch:0").join("0-1.part");
        write_part(
            &input_path,
            &part(1, 0, &[(1, 10, 1.0, 1)]).run,
            &PartId {
                container_id: uuid::Uuid::nil(),
                partition_id: "epoch:0".into(),
                epoch: 0,
                interval_ms: 86_400_000,
                level: 0,
                seq: 1,
            },
            &PartWriterConfig::default(),
        )
        .unwrap();
        let a = Arc::new(crate::part::reader::read_part(&input_path, Some(dir.path())).unwrap());
        manifest.publish(vec![a.clone()]).unwrap();
        let pinned_before = manifest.pin();
        assert_eq!(pinned_before.parts.len(), 1);

        // The merge writes its output but "crashes" before the manifest rename.
        let merged = merge_runs(&[a.clone()], dedup(), &Tombstones::new());
        let path = dir.path().join(PARTS_DIR).join("epoch:0").join("1-1.part");
        write_part(
            &path,
            &merged,
            &PartId {
                container_id: uuid::Uuid::nil(),
                partition_id: "epoch:0".into(),
                epoch: 0,
                interval_ms: 86_400_000,
                level: 1,
                seq: 1,
            },
            &PartWriterConfig::default(),
        )
        .unwrap();
        assert!(path.exists());

        // The pinned snapshot is unchanged, so a query still sees the input part.
        assert_eq!(pinned_before.parts.len(), 1);

        // Boot reaps the unlisted part and keeps the published input.
        let reopened = PartManifest::open(dir.path()).unwrap();
        assert_eq!(reopened.reaped, vec!["epoch:0/1-1.part".to_string()]);
        assert!(!path.exists());
        assert_eq!(reopened.manifest.pin().parts.len(), 1);
        assert_eq!(reopened.manifest.pin().parts[0].meta.level, 0);
    }

    fn part_from_run(seq: u64, level: u8, run: SortedRun) -> Arc<Part> {
        let meta = PartMeta {
            container_id: uuid::Uuid::nil(),
            partition_id: "epoch:0".into(),
            epoch: 0,
            interval_ms: 86_400_000,
            level,
            seq,
            min_ts: run.min_ts,
            max_ts: run.max_ts,
            series_min: run.series.keys().next().copied().unwrap_or(0),
            series_max: run.series.keys().next_back().copied().unwrap_or(0),
            samples: run.samples() as u64,
            flushed_lsn: run.flushed_lsn,
            bytes: 0,
            codecs: vec![],
            encodings: vec![],
            checksum: 0,
            state: PartState::Durable,
        };
        Arc::new(Part::in_memory(meta, run))
    }
}
