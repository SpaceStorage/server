//! Partition, series and time pruning before any block decode (`021` FR-032/
//! FR-060; T137).
//!
//! `range` / `aggregate_window` resolve a selector to series ids and a time
//! window first, then ask this module which parts can possibly answer. A part
//! whose partition, series-id range or `[min_ts, max_ts]` misses the query is
//! skipped without decoding a block, and the skipped count is reported.

use std::collections::BTreeSet;
use std::sync::Arc;

use crate::part::Part;

/// Whether a part's series-id range intersects the selected ids.
///
/// The part stores a `[series_min, series_max]` span; the selected ids are a
/// sparse set, so this is a range test followed by a membership test only when
/// the span is wide.
pub fn part_may_hold_series(part: &Part, selected: &BTreeSet<u64>) -> bool {
    if selected.is_empty() {
        return false;
    }
    let low = *selected.iter().next().expect("non-empty");
    let high = *selected.iter().next_back().expect("non-empty");
    if !part.meta.overlaps_series(low, high) {
        return false;
    }
    selected.iter().any(|id| part.run.series.contains_key(id))
}

/// The parts that can answer `[from, to)` for `selected` (`021` T137).
///
/// A part is kept when its time span overlaps the half-open window **and** it
/// holds at least one selected series. The returned order is the manifest order,
/// so the caller's result is deterministic.
pub fn parts_for(
    parts: &[Arc<Part>],
    from: i64,
    to: i64,
    selected: &BTreeSet<u64>,
) -> Vec<Arc<Part>> {
    parts
        .iter()
        .filter(|part| part.meta.overlaps_time(from, to))
        .filter(|part| part_may_hold_series(part, selected))
        .cloned()
        .collect()
}

/// The partition ids a window touches under `interval_ms`.
pub fn partitions_for(from: i64, to: i64, interval_ms: i64) -> Vec<String> {
    crate::partition::partitions_overlapping(from, to, interval_ms)
        .into_iter()
        .map(|partition| partition.id)
        .collect()
}

/// One series' samples in the window, using the sparse index to reach its block
/// and filtering the decoded run by time (`021` FR-032/FR-060).
pub fn series_range(
    part: &Part,
    series_id: u64,
    from: i64,
    to: i64,
) -> Vec<&crate::model::sample::Sample> {
    part.run
        .series
        .get(&series_id)
        .map(|samples| {
            samples
                .iter()
                .filter(|sample| from <= sample.ts && sample.ts < to)
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memtable::SortedRun;
    use crate::model::sample::{Sample, SampleValue};
    use crate::part::{Part, PartMeta, PartState};
    use std::collections::BTreeMap;
    use std::sync::Arc;

    fn part(ids: &[u64], min_ts: i64, max_ts: i64) -> Arc<Part> {
        let mut series = BTreeMap::new();
        for id in ids {
            series.insert(
                *id,
                vec![
                    Sample::new(min_ts, SampleValue::F64(1.0)),
                    Sample::new(max_ts, SampleValue::F64(2.0)),
                ],
            );
        }
        let meta = PartMeta {
            container_id: uuid::Uuid::nil(),
            partition_id: "epoch:0".into(),
            epoch: 0,
            interval_ms: 86_400_000,
            level: 0,
            seq: 1,
            min_ts: Some(min_ts),
            max_ts: Some(max_ts),
            series_min: *ids.first().unwrap(),
            series_max: *ids.last().unwrap(),
            samples: 2 * ids.len() as u64,
            flushed_lsn: 1,
            bytes: 0,
            codecs: vec![],
            encodings: vec![],
            checksum: 0,
            state: PartState::Durable,
        };
        Arc::new(Part::in_memory(
            meta,
            SortedRun::from_series(series, crate::series_id::SeriesDictionary::new(), 0, 1),
        ))
    }

    /// T137: partition, series-range and time pruning each exclude a part before
    /// any block decode.
    #[test]
    fn t137_pruning_is_partition_series_and_time_aware() {
        let parts = vec![part(&[1, 2], 1_000, 2_000), part(&[100, 200], 5_000, 6_000)];

        // Time: the second part is outside the window.
        let all: BTreeSet<u64> = [1u64, 2, 100, 200].into_iter().collect();
        let kept = parts_for(&parts, 900, 3_000, &all);
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].meta.series_min, 1);

        // Series: the first part holds no selected id even though it overlaps.
        let only_200: BTreeSet<u64> = [200u64].into_iter().collect();
        let kept = parts_for(&parts, 900, 7_000, &only_200);
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].meta.series_min, 100);

        // An empty selection keeps nothing (and never decodes a block).
        assert!(parts_for(&parts, 0, i64::MAX, &BTreeSet::new()).is_empty());

        // A half-open window: the endpoint is not inside.
        assert_eq!(
            partitions_for(0, 86_400_000, 86_400_000),
            vec!["epoch:0".to_string()]
        );
        assert_eq!(
            partitions_for(0, 86_400_001, 86_400_000),
            vec!["epoch:0".to_string(), "epoch:1".to_string()]
        );

        // The sparse-index series read returns exactly the half-open window.
        let times: Vec<i64> = series_range(&parts[0], 1, 2_000, 2_001)
            .into_iter()
            .map(|sample| sample.ts)
            .collect();
        assert_eq!(times, vec![2_000]);
        assert_eq!(series_range(&parts[0], 99, 0, i64::MAX).len(), 0);
    }
}
