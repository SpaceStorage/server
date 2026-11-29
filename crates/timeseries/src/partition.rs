//! UTC time partitions and whole-partition drop (`021` FR-031; data-model §9;
//! R25).
//!
//! A partition is a half-open UTC interval `[start, end)` identified as
//! `epoch:<n>` where `n = floor_div(ts, interval)`. Timestamps are UTC
//! milliseconds, so partitions are DST-free by construction: there is no local
//! calendar and no daylight-saving step.
//!
//! Retention drops **whole partitions**. A partition in `dropping` refuses new
//! writes and disappears atomically through the manifest (`021` data-model §9).

use crate::error::TimeseriesError;
use crate::model::options::DEFAULT_PARTITION_INTERVAL_MS;

/// The lifecycle state of a partition (`021` data-model §9).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PartitionState {
    /// Writes are accepted; the partition still receives samples.
    Open,
    /// `end < now`; writes are still accepted (late samples inside the bounds).
    Sealed,
    /// Retention selected the partition; writes are refused until it vanishes.
    Dropping,
    /// The partition is gone; a write naming it is out of bounds.
    Dropped,
}

impl PartitionState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Sealed => "sealed",
            Self::Dropping => "dropping",
            Self::Dropped => "dropped",
        }
    }

    /// Whether the state accepts a new write.
    pub fn accepts_writes(self) -> bool {
        matches!(self, Self::Open | Self::Sealed)
    }
}

/// One UTC partition (`021` data-model §9).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Partition {
    /// `epoch:<n>`.
    pub id: String,
    /// `floor_div(first_ts, interval)`.
    pub epoch: i64,
    /// Inclusive start (`epoch * interval`).
    pub start: i64,
    /// Exclusive end (`start + interval`).
    pub end: i64,
    /// The interval this partition was cut with.
    pub interval_ms: i64,
    pub state: PartitionState,
}

impl Partition {
    /// The partition an epoch names.
    pub fn from_epoch(epoch: i64, interval_ms: i64) -> Self {
        let start = epoch.saturating_mul(interval_ms);
        let end = start.saturating_add(interval_ms);
        Self {
            id: partition_id(epoch),
            epoch,
            start,
            end,
            interval_ms,
            state: PartitionState::Open,
        }
    }

    /// The partition a timestamp belongs to.
    pub fn for_timestamp(ts: i64, interval_ms: i64) -> Self {
        Self::from_epoch(epoch_of(ts, interval_ms), interval_ms)
    }

    /// Mark the partition sealed when it lies entirely in the past.
    pub fn seal_if_past(&mut self, now: i64) {
        if self.state == PartitionState::Open && self.end < now {
            self.state = PartitionState::Sealed;
        }
    }

    /// Move to `dropping`; only a live partition can be dropped.
    pub fn begin_drop(&mut self) -> bool {
        if self.state.accepts_writes() {
            self.state = PartitionState::Dropping;
            true
        } else {
            false
        }
    }

    /// Finish a drop.
    pub fn finish_drop(&mut self) {
        self.state = PartitionState::Dropped;
    }

    /// Whether a timestamp is inside `[start, end)`.
    pub fn contains(&self, ts: i64) -> bool {
        self.start <= ts && ts < self.end
    }

    /// Refuse a write into a partition that is going away (`021` data-model §9).
    pub fn accept_write(&self, _ts: i64) -> Result<(), TimeseriesError> {
        if self.state.accepts_writes() {
            Ok(())
        } else {
            Err(TimeseriesError::UnsupportedWindow {
                window: format!("{}:{}", self.id, self.state.as_str()),
                supported: format!("write into {} in state open|sealed", self.id),
            })
        }
    }

    /// The duration this partition covers.
    pub fn len_ms(&self) -> i64 {
        self.end - self.start
    }
}

/// `epoch:<n>` (`021` R25).
pub fn partition_id(epoch: i64) -> String {
    format!("epoch:{epoch}")
}

/// `floor_div(ts, interval)` without the truncating-remainder trap of `/` for
/// negative timestamps.
pub fn epoch_of(ts: i64, interval_ms: i64) -> i64 {
    debug_assert!(interval_ms > 0, "partition interval must be positive");
    ts.div_euclid(interval_ms)
}

/// Every partition overlapping the half-open window `[from, to)`, in ascending
/// epoch order. An empty or inverted window yields no partition.
pub fn partitions_overlapping(from: i64, to: i64, interval_ms: i64) -> Vec<Partition> {
    if to <= from {
        return Vec::new();
    }
    let first = epoch_of(from, interval_ms);
    // `to - 1` is the last covered millisecond; `to == from` was handled above.
    let last = epoch_of(to - 1, interval_ms);
    (first..=last)
        .map(|epoch| Partition::from_epoch(epoch, interval_ms))
        .collect()
}

/// The past write bound of a container, honouring the oldest retained partition
/// (`021` FR-120). With no parts yet the bound is `now - retention`.
pub fn past_bound(now: i64, retention_ms: i64, oldest_retained_partition: Option<i64>) -> i64 {
    match oldest_retained_partition {
        Some(start) => start,
        None => now.saturating_sub(retention_ms),
    }
}

/// The default partition interval, re-exported for callers that build a
/// container without options.
pub const DEFAULT_INTERVAL_MS: i64 = DEFAULT_PARTITION_INTERVAL_MS;

#[cfg(test)]
mod tests {
    use super::*;

    const HOUR: i64 = 3_600_000;
    const DAY: i64 = 86_400_000;

    #[test]
    fn the_epoch_is_the_floor_division_of_the_timestamp() {
        assert_eq!(epoch_of(0, DAY), 0);
        assert_eq!(epoch_of(DAY - 1, DAY), 0);
        assert_eq!(epoch_of(DAY, DAY), 1);
        assert_eq!(epoch_of(-1, DAY), -1);
        assert_eq!(epoch_of(-DAY, DAY), -1);
        assert_eq!(epoch_of(-DAY - 1, DAY), -2);
        assert_eq!(partition_id(7), "epoch:7");
    }

    #[test]
    fn bounds_are_half_open_and_dst_free() {
        // 2024-01-01T00:00:00Z is an exact day boundary.
        let start = 1_704_067_200_000;
        let partition = Partition::for_timestamp(start, DAY);
        assert_eq!(partition.id, "epoch:19723");
        assert_eq!(partition.start, start);
        assert_eq!(partition.end, start + DAY);
        assert!(partition.contains(start));
        assert!(partition.contains(start + DAY - 1));
        assert!(!partition.contains(start + DAY));
        assert_eq!(partition.len_ms(), DAY);
        // UTC: the same epoch on a local DST switch day still has 24h.
        let dst = 1_712_800_000_000; // 2024-04-14T00:00:00Z, a European DST day.
        assert_eq!(Partition::for_timestamp(dst, DAY).len_ms(), DAY);
    }

    #[test]
    fn overlapping_partitions_cover_the_window_exactly() {
        let start = 1_704_067_200_000;
        let parts = partitions_overlapping(start - 1, start + 1, DAY);
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[0].end, start);
        assert_eq!(parts[1].start, start);
        // An empty/inverted window reads nothing.
        assert!(partitions_overlapping(start, start, DAY).is_empty());
        assert!(partitions_overlapping(start + 1, start, DAY).is_empty());
        // A one-millisecond window over a boundary reads two partitions.
        assert_eq!(
            partitions_overlapping(start + DAY - 1, start + DAY + 1, DAY).len(),
            2
        );
        // A window strictly inside one partition reads one.
        assert_eq!(
            partitions_overlapping(start + 1, start + HOUR, DAY).len(),
            1
        );
    }

    #[test]
    fn a_dropping_partition_refuses_writes_until_it_is_gone() {
        let mut partition = Partition::for_timestamp(1_000, HOUR);
        assert!(partition.accept_write(1_000).is_ok());
        partition.seal_if_past(4_000_000);
        assert_eq!(partition.state, PartitionState::Sealed);
        assert!(
            partition.accept_write(1_500).is_ok(),
            "sealed still accepts late data"
        );

        assert!(partition.begin_drop());
        assert_eq!(partition.state, PartitionState::Dropping);
        let refused = partition.accept_write(1_500).unwrap_err();
        assert!(
            refused.to_string().contains("epoch:0:dropping"),
            "{refused}"
        );
        assert!(
            !partition.begin_drop(),
            "a dropping partition is not re-selected"
        );

        partition.finish_drop();
        assert_eq!(partition.state, PartitionState::Dropped);
        assert!(!partition.state.accepts_writes());
    }

    #[test]
    fn the_past_bound_uses_the_oldest_partition_when_there_is_one() {
        let now = 10 * DAY;
        assert_eq!(past_bound(now, 3 * DAY, None), 7 * DAY);
        assert_eq!(past_bound(now, 3 * DAY, Some(9 * DAY)), 9 * DAY);
    }
}
