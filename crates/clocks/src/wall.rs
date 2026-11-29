//! The wall-clock seam (`021` T122; FR-118/FR-120).
//!
//! The time-series engine never calls `SystemTime::now()` itself: write bounds,
//! the retention horizon, rollup watermarks and staleness all read the engine's
//! injected `TimeSource`, and the wall implementation of that clock delegates
//! here. Tests inject a pinned clock, so every wall-clock-dependent conformance
//! case is deterministic.
//!
//! The seam lives beside [`DomainClock`](crate::DomainClock) because both answer
//! the same question for a domain: what time is it. The HLC keeps a monotonic
//! hybrid stamp; this module keeps the plain UTC millisecond the retention and
//! staleness windows are expressed in.

use std::time::{SystemTime, UNIX_EPOCH};

/// UTC milliseconds since the Unix epoch from the system wall clock.
pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or(0)
}

/// The wall implementation of a millisecond time source. A zero-sized value so it
/// can be used directly as an injected clock.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WallTime;

impl WallTime {
    /// UTC milliseconds since the Unix epoch.
    pub fn now_ms(&self) -> i64 {
        now_ms()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_wall_seam_is_a_real_utc_millisecond_clock() {
        // After 2020 and before 2100, i.e. a real epoch-millisecond value.
        let now = now_ms();
        assert!(now > 1_577_836_800_000, "{now}");
        assert!(now < 4_102_444_800_000, "{now}");
        assert_eq!(WallTime.now_ms(), now_ms());
        // The two reads are monotonic to the millisecond.
        assert!(WallTime.now_ms() >= now);
    }
}
