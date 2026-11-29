//! The single write choke point: bounds, reserved label, out-of-order, WAL,
//! MemTable, ack (`021` FR-120/FR-118; R13/R14).
//!
//! Every write surface calls the gate in exactly this order:
//!
//! ```text
//! bounds → reserved label → out-of-order → WAL append → MemTable insert → ack(lsn)
//! ```
//!
//! The gate is one function ([`WriteGate::validate`]) so a new surface cannot
//! invent a different order or skip a refusal. A refusal stores nothing: the
//! engine validates the whole batch before the first WAL append.

use crate::error::TimeseriesError;
use crate::model::options::OutOfOrderPolicy;
use crate::model::series::Labels;

/// A clock the write gate reads (`021` FR-120). Tests pin a [`FixedClock`] so a
/// fixture does not drift out of the retention window.
pub trait TimeSource: Send + Sync {
    /// UTC milliseconds.
    fn now_ms(&self) -> i64;
}

/// The wall clock, read through the `crates/clocks` wall seam (`021` T122).
#[derive(Debug, Clone, Copy, Default)]
pub struct WallClock;

impl TimeSource for WallClock {
    fn now_ms(&self) -> i64 {
        spacestorage_clocks::wall::now_ms()
    }
}

/// A pinned clock for deterministic tests and replay.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FixedClock {
    pub now_ms: i64,
}

impl FixedClock {
    pub fn new(now_ms: i64) -> Self {
        Self { now_ms }
    }
}

impl TimeSource for FixedClock {
    fn now_ms(&self) -> i64 {
        self.now_ms
    }
}

/// The accepted timestamp window of a container (`021` FR-120; R14).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WriteBounds {
    /// Inclusive oldest accepted timestamp.
    pub oldest: i64,
    /// Inclusive newest accepted timestamp.
    pub newest: i64,
    /// The absent partition window (`oldest = now - retention`).
    pub retention_ms: i64,
    pub max_future_skew_ms: i64,
}

impl WriteBounds {
    /// Compute the bounds from the clock and the container state.
    ///
    /// The past bound is the oldest retained partition when one exists; a fresh
    /// or memory-mode container has no parts yet, so the bound is
    /// `now - retention` (`021` contracts/timeseries-operations §2).
    pub fn compute(
        now: i64,
        retention_ms: i64,
        max_future_skew_ms: i64,
        oldest_retained_partition: Option<i64>,
    ) -> Self {
        Self {
            oldest: crate::partition::past_bound(now, retention_ms, oldest_retained_partition),
            newest: now.saturating_add(max_future_skew_ms),
            retention_ms,
            max_future_skew_ms,
        }
    }

    /// Refuse a timestamp outside the closed `[oldest, newest]` window.
    pub fn check_timestamp(&self, ts: i64) -> Result<(), TimeseriesError> {
        if self.oldest <= ts && ts <= self.newest {
            Ok(())
        } else {
            Err(TimeseriesError::TimestampOutOfRange {
                ts,
                oldest: self.oldest,
                newest: self.newest,
            })
        }
    }
}

/// Refuse an incoming series that carries the container's reserved rollup label
/// (`021` FR-118/SC-014).
pub fn check_reserved_label(
    labels: &Labels,
    resolution_label: &str,
) -> Result<(), TimeseriesError> {
    if labels.contains(resolution_label) {
        Err(TimeseriesError::ReservedLabel {
            label: resolution_label.to_string(),
        })
    } else {
        Ok(())
    }
}

/// Refuse an out-of-order sample outside the configured window, or anywhere
/// behind the newest timestamp under the `reject` policy (`021` FR-053).
///
/// `newest` is the newest timestamp already stored for the series, and `window`
/// is the container's out-of-order window. The window is a **separate** gate
/// nested inside the retained horizon: it can only narrow what the bounds allow,
/// never widen it.
///
/// * `ts >= newest` — in order, accepted.
/// * `newest - window <= ts < newest` — out of order but inside the window: the
///   policy decides (`accept` keeps it, `reject` refuses it).
/// * `ts < newest - window` — older than the window: refused under both policies,
///   because dedup cannot guarantee a deterministic winner that far back.
pub fn check_out_of_order(
    ts: i64,
    newest: Option<i64>,
    window_ms: i64,
    policy: OutOfOrderPolicy,
) -> Result<(), TimeseriesError> {
    let Some(newest) = newest else {
        return Ok(());
    };
    if ts >= newest {
        return Ok(());
    }
    let inside_window = window_ms > 0 && ts >= newest.saturating_sub(window_ms);
    match (inside_window, policy) {
        (true, OutOfOrderPolicy::Accept) => Ok(()),
        _ => Err(TimeseriesError::RejectedOutOfOrder { ts, newest }),
    }
}

/// The whole gate for one sample: bounds, reserved label, out-of-order.
///
/// The engine calls this for every sample of a batch before it appends anything,
/// so a refused batch stores nothing and no partial WAL record is written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteGate {
    pub bounds: WriteBounds,
    pub resolution_label: String,
    pub out_of_order_window_ms: i64,
    pub out_of_order_policy: OutOfOrderPolicy,
}

impl WriteGate {
    pub fn new(
        bounds: WriteBounds,
        resolution_label: impl Into<String>,
        out_of_order_window_ms: i64,
        out_of_order_policy: OutOfOrderPolicy,
    ) -> Self {
        Self {
            bounds,
            resolution_label: resolution_label.into(),
            out_of_order_window_ms,
            out_of_order_policy,
        }
    }

    /// The fixed-order validation for one sample (`021` R13).
    pub fn validate(
        &self,
        labels: &Labels,
        ts: i64,
        newest: Option<i64>,
    ) -> Result<(), TimeseriesError> {
        self.bounds.check_timestamp(ts)?;
        check_reserved_label(labels, &self.resolution_label)?;
        check_out_of_order(
            ts,
            newest,
            self.out_of_order_window_ms,
            self.out_of_order_policy,
        )
    }

    /// Validate an **internally produced** rollup sample (`021` T088/FR-118).
    ///
    /// The materializer is the one writer allowed to stamp the reserved
    /// `resolution` label, so the user-facing reservation gate does not apply. The
    /// timestamp bounds still do. Out-of-order is not refused either: a re-run of
    /// a downsample must be able to rewrite the same `(series, ts, resolution)`
    /// key, and last-write-wins makes that idempotent rather than a refusal.
    ///
    /// The user reservation gate and the rollup scheduler are T150/T151; they
    /// will call this entry point instead of duplicating the order.
    pub fn validate_rollup(&self, ts: i64) -> Result<(), TimeseriesError> {
        self.bounds.check_timestamp(ts)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn labels(pairs: &[(&str, &str)]) -> Labels {
        Labels::new(
            pairs
                .iter()
                .map(|(name, value)| ((*name).to_string(), (*value).to_string())),
        )
        .unwrap()
    }

    #[test]
    fn the_bounds_are_closed_and_use_retention_when_there_are_no_parts() {
        let bounds = WriteBounds::compute(1_000_000, 100_000, 600_000, None);
        assert_eq!(bounds.oldest, 900_000);
        assert_eq!(bounds.newest, 1_600_000);
        assert!(bounds.check_timestamp(900_000).is_ok());
        assert!(bounds.check_timestamp(1_600_000).is_ok());
        assert!(!bounds.check_timestamp(899_999).is_ok());
        let past = bounds.check_timestamp(1).unwrap_err();
        assert!(matches!(
            past,
            TimeseriesError::TimestampOutOfRange {
                ts: 1,
                oldest: 900_000,
                newest: 1_600_000
            }
        ));
        let future = bounds.check_timestamp(1_600_001).unwrap_err();
        assert!(future.to_string().contains("timestamp_out_of_range"));
    }

    #[test]
    fn the_oldest_retained_partition_replaces_the_retention_bound() {
        let bounds = WriteBounds::compute(1_000_000, 100_000, 10_000, Some(950_000));
        assert_eq!(bounds.oldest, 950_000);
        assert!(bounds.check_timestamp(950_000).is_ok());
        assert!(bounds.check_timestamp(949_999).is_err());
    }

    #[test]
    fn a_reserved_rollup_label_is_refused_on_the_write_path() {
        let set = labels(&[("__name__", "m"), ("resolution", "5m")]);
        let error = check_reserved_label(&set, "resolution").unwrap_err();
        assert!(matches!(
            &error,
            TimeseriesError::ReservedLabel { label } if label == "resolution"
        ));
        assert!(check_reserved_label(&labels(&[("__name__", "m")]), "resolution").is_ok());
        // The container's configured label name is the one that is reserved.
        assert!(check_reserved_label(&set, "level").is_ok());
    }

    #[test]
    fn the_out_of_order_policy_decides_the_refusal() {
        assert!(check_out_of_order(10, Some(10), 3_600_000, OutOfOrderPolicy::Reject).is_ok());
        assert!(check_out_of_order(11, Some(10), 3_600_000, OutOfOrderPolicy::Reject).is_ok());
        let refused =
            check_out_of_order(9, Some(10), 3_600_000, OutOfOrderPolicy::Reject).unwrap_err();
        assert!(matches!(
            refused,
            TimeseriesError::RejectedOutOfOrder { ts: 9, newest: 10 }
        ));
        assert!(check_out_of_order(9, Some(10), 3_600_000, OutOfOrderPolicy::Accept).is_ok());
        // A first sample has no order constraint.
        assert!(check_out_of_order(0, None, 3_600_000, OutOfOrderPolicy::Reject).is_ok());
    }

    /// T127/T130 (FR-053): the out-of-order window bounds how far back an
    /// accepted sample may reach; past it, both policies refuse.
    #[test]
    fn the_out_of_order_window_is_hard_under_either_policy() {
        // Inside the window: policy decides.
        assert!(check_out_of_order(900, Some(1_000), 100, OutOfOrderPolicy::Accept).is_ok());
        assert!(matches!(
            check_out_of_order(900, Some(1_000), 100, OutOfOrderPolicy::Reject).unwrap_err(),
            TimeseriesError::RejectedOutOfOrder {
                ts: 900,
                newest: 1_000
            }
        ));
        // The window edge is inclusive.
        assert!(check_out_of_order(900, Some(1_000), 100, OutOfOrderPolicy::Accept).is_ok());
        // One tick older than the window is refused even under `accept`.
        assert!(matches!(
            check_out_of_order(899, Some(1_000), 100, OutOfOrderPolicy::Accept).unwrap_err(),
            TimeseriesError::RejectedOutOfOrder {
                ts: 899,
                newest: 1_000
            }
        ));
        // A zero window tolerates no out-of-order sample at all.
        assert!(check_out_of_order(999, Some(1_000), 0, OutOfOrderPolicy::Accept).is_err());
        // A sample at or after the newest timestamp is never out of order.
        assert!(check_out_of_order(1_000, Some(1_000), 0, OutOfOrderPolicy::Reject).is_ok());
    }

    #[test]
    fn the_gate_applies_its_gates_in_the_documented_order() {
        let gate = WriteGate::new(
            WriteBounds::compute(1_000, 500, 100, Some(100)),
            "resolution",
            3_600_000,
            OutOfOrderPolicy::Reject,
        );
        // Bounds first: an out-of-bounds sample that also carries the reserved
        // label reports the bounds refusal, not the reserved label.
        let out_of_bounds = labels(&[("__name__", "m"), ("resolution", "5m")]);
        assert!(matches!(
            gate.validate(&out_of_bounds, 1, None).unwrap_err(),
            TimeseriesError::TimestampOutOfRange { .. }
        ));
        // Then the reserved label.
        assert!(matches!(
            gate.validate(&out_of_bounds, 500, None).unwrap_err(),
            TimeseriesError::ReservedLabel { .. }
        ));
        // Then out-of-order.
        let clean = labels(&[("__name__", "m")]);
        assert!(matches!(
            gate.validate(&clean, 400, Some(500)).unwrap_err(),
            TimeseriesError::RejectedOutOfOrder { .. }
        ));
        assert!(gate.validate(&clean, 500, Some(500)).is_ok());
    }

    #[test]
    fn a_rollup_write_accepts_the_reserved_label_and_an_idempotent_rewrite() {
        let gate = WriteGate::new(
            WriteBounds::compute(1_000_000, 100_000, 10_000, None),
            "resolution",
            3_600_000,
            OutOfOrderPolicy::Reject,
        );
        // The bounds still apply.
        assert!(matches!(
            gate.validate_rollup(1).unwrap_err(),
            TimeseriesError::TimestampOutOfRange { .. }
        ));
        // An in-bounds rollup window is accepted, and so is rewriting the same
        // window — that is what makes a re-run idempotent.
        assert!(gate.validate_rollup(950_000).is_ok());
        assert!(gate.validate_rollup(950_000).is_ok());
        assert!(gate.validate_rollup(1_009_999).is_ok());
    }

    #[test]
    fn the_fixed_clock_is_a_time_source() {
        let clock = FixedClock::new(42);
        assert_eq!(clock.now_ms(), 42);
        let dynamic: &dyn TimeSource = &clock;
        assert_eq!(dynamic.now_ms(), 42);
        // A wall clock is after 2020 and before 2100, i.e. it is real, and it
        // reads through the `crates/clocks` wall seam.
        let wall = WallClock.now_ms();
        assert!(wall > 1_577_836_800_000);
        assert_eq!(wall, spacestorage_clocks::wall::now_ms());
    }

    /// T116 (FR-120/FR-053; R14): the container defaults are the documented
    /// `30d` retention and `10m` future skew, the out-of-order window is a
    /// **separate** gate that never widens the retained horizon, and the clock is
    /// injectable so both bounds are deterministic.
    #[test]
    fn the_default_skew_and_the_separate_out_of_order_window_never_widen_the_bound() {
        use crate::model::options::TimeSeriesOptions;

        let options = TimeSeriesOptions::new();
        assert_eq!(options.max_future_skew_ms, 600_000, "10m");
        assert_eq!(options.retention_ms, 2_592_000_000, "30d");
        assert_eq!(options.out_of_order.window_ms, 3_600_000, "1h");

        let now = 1_700_000_000_000;
        let bounds =
            WriteBounds::compute(now, options.retention_ms, options.max_future_skew_ms, None);
        assert_eq!(bounds.newest, now + 600_000, "now + the default 10m skew");
        assert_eq!(bounds.oldest, now - options.retention_ms);

        // An out-of-order window far wider than retention changes neither bound:
        // the retained horizon is the hard past bound and out-of-order is asked
        // separately by the gate.
        let gate = WriteGate::new(
            bounds,
            "resolution",
            options.retention_ms * 4,
            OutOfOrderPolicy::Accept,
        );
        assert_eq!(gate.bounds.oldest, now - options.retention_ms);
        assert_eq!(gate.bounds.newest, now + 600_000);
        // Accepting out-of-order samples does not reach outside the bounds.
        assert!(matches!(
            gate.validate(
                &labels(&[("__name__", "m")]),
                now - options.retention_ms - 1,
                Some(now)
            )
            .unwrap_err(),
            TimeseriesError::TimestampOutOfRange { .. }
        ));

        // Both bounds move with the injected clock and nothing else.
        let earlier = FixedClock::new(now - 86_400_000);
        let later = FixedClock::new(now + 86_400_000);
        // Both bounds move with the injected clock and nothing else: the two
        // clocks are two days apart, so each bound moves by exactly two days.
        let at_earlier = WriteBounds::compute(
            earlier.now_ms(),
            options.retention_ms,
            options.max_future_skew_ms,
            None,
        );
        let at_later = WriteBounds::compute(
            later.now_ms(),
            options.retention_ms,
            options.max_future_skew_ms,
            None,
        );
        assert_eq!(at_later.oldest - at_earlier.oldest, 172_800_000);
        assert_eq!(at_later.newest - at_earlier.newest, 172_800_000);
        assert_eq!(at_earlier.newest, earlier.now_ms() + 600_000);
    }
}
