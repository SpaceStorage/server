//! Tombstones: a durable `ts <= deleted_through` deletion and the ordering that
//! replay uses (`021` FR-121; data-model §12; T140).
//!
//! A tombstone is a range deletion, never a rewrite. Every read path asks
//! [`Tombstones::hidden`] before it contributes a sample, and the merge applies
//! the same predicate, so a merge can never resurrect a deleted range.
//!
//! ## Ordering
//!
//! A tombstone hides a sample when the sample's timestamp is at or below
//! `deleted_through` **and** the sample was written no later than the tombstone
//! (`sample.ordinal <= tombstone.lsn`). A write that lands after the tombstone
//! and deliberately targets the same old timestamp is a new write and stays
//! visible — the same LSN ordering that makes replay deterministic (`021` R6).
//!
//! The admin surface that records a tombstone is T161; this module is the
//! behaviour it will call.

use std::collections::BTreeMap;

use crate::memtable::SortedRun;
use crate::model::sample::Sample;
use crate::model::selector::Matcher;

/// One range deletion (`021` data-model §12).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tombstone {
    /// The series the deletion applies to; `None` means every series.
    pub series: Option<u64>,
    /// Inclusive upper timestamp bound of the deleted range.
    pub deleted_through: i64,
    /// The write ordinal of the tombstone record.
    pub lsn: u64,
    /// The request matchers that selected this series (`match[]`).
    pub series_matchers: Vec<Matcher>,
    /// When the tombstone was recorded, from the injected clock.
    pub created_at: i64,
    /// Whether `clean_tombstones` has reclaimed the hidden rows.
    pub cleaned: bool,
    /// Bytes reported reclaimed by that cleanup.
    pub reclaimed_bytes: u64,
}

impl Tombstone {
    /// A tombstone with the legacy defaults (no matchers, `created_at = 0`).
    pub fn new(series: Option<u64>, deleted_through: i64, lsn: u64) -> Self {
        Self {
            series,
            deleted_through,
            lsn,
            series_matchers: Vec::new(),
            created_at: 0,
            cleaned: false,
            reclaimed_bytes: 0,
        }
    }

    /// A tombstone as the admin surface records it (`021` data-model §12).
    pub fn recorded(
        series: Option<u64>,
        deleted_through: i64,
        created_at: i64,
        lsn: u64,
        series_matchers: Vec<Matcher>,
    ) -> Self {
        Self {
            series,
            deleted_through,
            lsn,
            series_matchers,
            created_at,
            cleaned: false,
            reclaimed_bytes: 0,
        }
    }

    /// Whether this tombstone covers the series at `ts`, ignoring ordering.
    pub fn covers(&self, series_id: u64, ts: i64) -> bool {
        ts <= self.deleted_through && self.series.is_none_or(|series| series == series_id)
    }

    /// Whether this tombstone hides the sample (`021` FR-121).
    pub fn hides(&self, series_id: u64, ts: i64, ordinal: u64) -> bool {
        self.covers(series_id, ts) && ordinal <= self.lsn
    }

    /// Mark the tombstone cleaned and account the reclaimed bytes.
    pub fn mark_cleaned(&mut self, reclaimed_bytes: u64) {
        self.cleaned = true;
        self.reclaimed_bytes = reclaimed_bytes;
    }
}

/// The tombstones of one container, in replay order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Tombstones {
    entries: Vec<Tombstone>,
}

impl Tombstones {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record a tombstone; replay and live writes both come through here.
    pub fn record(&mut self, tombstone: Tombstone) {
        self.entries.push(tombstone);
    }

    /// The recorded tombstones, in record order.
    pub fn entries(&self) -> &[Tombstone] {
        &self.entries
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Whether any tombstone hides this `(series, ts, ordinal)`.
    pub fn hidden(&self, series_id: u64, ts: i64, ordinal: u64) -> bool {
        self.entries
            .iter()
            .any(|tombstone| tombstone.hides(series_id, ts, ordinal))
    }

    /// Whether any tombstone hides this decoded sample.
    pub fn hidden_sample(&self, series_id: u64, sample: &Sample) -> bool {
        self.hidden(series_id, sample.ts, sample.ordinal)
    }

    /// Forget the tombstones wholly below `ts`, once no retained sample can be
    /// inside their range (`021` FR-121 cleanup).
    pub fn forget_below(&mut self, ts: i64) {
        self.entries
            .retain(|tombstone| tombstone.deleted_through >= ts);
    }

    /// Mark every tombstone cleaned and account the same reclaim volume on the
    /// ones that were not already cleaned (`021` T162).
    pub fn mark_cleaned(&mut self, reclaimed_bytes: u64) {
        for tombstone in &mut self.entries {
            if !tombstone.cleaned {
                tombstone.mark_cleaned(reclaimed_bytes);
            }
        }
    }

    /// Mark tombstones with `lsn <= clean_lsn` cleaned during WAL replay.
    pub fn replay_clean(&mut self, clean_lsn: u64, reclaimed_bytes: u64) {
        for tombstone in &mut self.entries {
            if tombstone.lsn <= clean_lsn {
                tombstone.mark_cleaned(reclaimed_bytes);
            }
        }
    }
}

/// The outcome of reclaiming one run (`021` T162).
#[derive(Debug, Clone, PartialEq)]
pub struct ReclaimOutcome {
    /// The run with every hidden sample removed.
    pub run: SortedRun,
    /// Hidden samples removed.
    pub hidden_samples: u64,
    /// Whether the part has to be rewritten.
    pub changed: bool,
}

/// Remove every sample a tombstone hides from one run.
///
/// The label dictionary and the series ids are kept, so a series whose last row
/// was deleted is still addressable by the container dictionary. A merge applies
/// the same predicate, so cleanup can never make a deleted range visible again.
pub fn reclaim_run(run: &SortedRun, tombstones: &Tombstones) -> ReclaimOutcome {
    let mut series: BTreeMap<u64, Vec<Sample>> = BTreeMap::new();
    let mut hidden_samples = 0u64;
    for (series_id, samples) in &run.series {
        let mut kept = Vec::with_capacity(samples.len());
        for sample in samples {
            if tombstones.hidden_sample(*series_id, sample) {
                hidden_samples += 1;
            } else {
                kept.push(sample.clone());
            }
        }
        series.insert(*series_id, kept);
    }
    let changed = hidden_samples > 0;
    ReclaimOutcome {
        run: SortedRun::from_series(series, run.labels.clone(), run.bytes, run.flushed_lsn),
        hidden_samples,
        changed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::sample::SampleValue;

    fn sample(ts: i64, ordinal: u64) -> Sample {
        Sample::new(ts, SampleValue::F64(1.0)).with_ordinal(ordinal)
    }

    /// T140: read-time hiding is `ts <= deleted_through`, and a write after the
    /// tombstone to the same old timestamp is visible again.
    #[test]
    fn t140_a_tombstone_hides_only_what_was_written_before_it() {
        let mut tombstones = Tombstones::new();
        assert!(!tombstones.hidden(1, 10, 1));

        tombstones.record(Tombstone::new(Some(1), 20, 5));
        assert!(
            tombstones.hidden_sample(1, &sample(15, 3)),
            "older sample hidden"
        );
        assert!(tombstones.hidden(1, 20, 5), "the bound is inclusive");
        assert!(!tombstones.hidden(1, 21, 3), "above the bound stays");
        assert!(!tombstones.hidden(2, 15, 3), "another series stays");
        assert!(
            !tombstones.hidden(1, 15, 9),
            "a write after the tombstone resurrects the timestamp"
        );
    }

    /// A container-wide tombstone applies to every series, and cleanup only
    /// forgets tombstones wholly below the retained horizon.
    #[test]
    fn a_global_tombstone_covers_every_series_and_cleanup_is_safe() {
        let mut tombstones = Tombstones::new();
        tombstones.record(Tombstone::new(None, 20, 5));
        assert!(tombstones.hidden(7, 19, 1));
        assert!(tombstones.hidden(8, 20, 5));
        tombstones.record(Tombstone::new(Some(7), 40, 9));
        assert_eq!(tombstones.len(), 2);

        tombstones.forget_below(30);
        assert_eq!(tombstones.len(), 1);
        assert_eq!(tombstones.entries()[0].deleted_through, 40);
        // The forgotten global tombstone no longer hides its old range; the
        // surviving per-series one still hides its own.
        assert!(!tombstones.hidden(8, 20, 5));
        assert!(tombstones.hidden(7, 40, 5));
        assert!(!tombstones.hidden(8, 40, 5));
    }

    /// The WAL body round-trips both a per-series and a global tombstone.
    #[test]
    fn a_tombstone_body_round_trips() {
        for series in [Some(42u64), None] {
            let body = crate::wal::encode_tombstone_body(series, 1_234);
            assert_eq!(
                crate::wal::decode_tombstone_body(&body).unwrap(),
                (series, 1_234)
            );
        }
        assert!(crate::wal::decode_tombstone_body(&[1, 2]).is_err());
    }

    /// T160: every data-model field survives the record → cleanup lifecycle.
    #[test]
    fn t160_a_tombstone_record_round_trips_every_field() {
        let matchers = vec![crate::Matcher::parse("job=app").unwrap()];
        let mut tombstone = Tombstone::recorded(Some(7), 1_500, 1_700, 42, matchers.clone());
        assert_eq!(tombstone.series, Some(7));
        assert_eq!(tombstone.deleted_through, 1_500);
        assert_eq!(tombstone.created_at, 1_700);
        assert_eq!(tombstone.lsn, 42);
        assert_eq!(tombstone.series_matchers, matchers);
        assert!(!tombstone.cleaned);
        assert_eq!(tombstone.reclaimed_bytes, 0);

        let mut tombstones = Tombstones::new();
        tombstones.record(tombstone.clone());
        assert_eq!(tombstones.entries()[0], tombstone);

        tombstone.mark_cleaned(2_048);
        assert!(tombstone.cleaned);
        assert_eq!(tombstone.reclaimed_bytes, 2_048);

        tombstones.mark_cleaned(2_048);
        assert!(tombstones.entries()[0].cleaned);
        assert_eq!(tombstones.entries()[0].reclaimed_bytes, 2_048);

        // Replay of a clean record marks only the tombstones it covers.
        let mut replayed = Tombstones::new();
        replayed.record(Tombstone::new(Some(1), 10, 5));
        replayed.record(Tombstone::new(Some(2), 10, 9));
        replayed.replay_clean(5, 128);
        assert!(replayed.entries()[0].cleaned);
        assert!(!replayed.entries()[1].cleaned);
    }

    /// T160/T162: cleanup rewrites only the affected run and reports what it
    /// removed; a later sample survives the same tombstone.
    #[test]
    fn t160_reclaim_removes_only_the_hidden_run_rows() {
        use crate::memtable::SortedRun;
        use crate::series_id::SeriesDictionary;

        let mut dictionary = SeriesDictionary::new();
        let labels = crate::Labels::new([
            ("__name__".to_string(), "m".to_string()),
            ("job".to_string(), "app".to_string()),
        ])
        .unwrap();
        let id = dictionary.intern(&labels).unwrap();
        let mut series = BTreeMap::new();
        series.insert(
            id,
            vec![
                Sample::new(10, SampleValue::F64(1.0)).with_ordinal(1),
                Sample::new(20, SampleValue::F64(2.0)).with_ordinal(2),
                Sample::new(30, SampleValue::F64(3.0)).with_ordinal(3),
            ],
        );
        let run = SortedRun::from_series(series, dictionary, 4_096, 3);

        let mut tombstones = Tombstones::new();
        tombstones.record(Tombstone::new(Some(id), 20, 9));
        let outcome = reclaim_run(&run, &tombstones);
        assert!(outcome.changed);
        assert_eq!(outcome.hidden_samples, 2);
        let kept: Vec<i64> = outcome.run.series[&id]
            .iter()
            .map(|sample| sample.ts)
            .collect();
        assert_eq!(kept, vec![30], "only the later sample survives");
    }
}
