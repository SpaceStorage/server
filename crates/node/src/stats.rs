use parking_lot::Mutex;
use spacestorage_clocks::HlcStamp;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use uuid::Uuid;

/// In-memory gauges/counters with Prometheus-conformant reserved names (feature 08).
pub struct Stats {
    worker_threads: AtomicU32,
    /// Approximate busy workers via in-flight handler tasks (T035 / T080 fallback).
    worker_threads_busy: AtomicU32,
    drain_timed_out: AtomicBool,
    inflight: AtomicU32,
    replication_lag: ReplicationLagTracker,
}

#[derive(Debug, Default)]
struct ReplicationLagState {
    applied_physical_micros: u64,
    greatest_peer_physical_micros: Option<u64>,
}

/// Peer-HLC tracker for `spacestorage_replication_lag_seconds` (`030` T116).
#[derive(Debug)]
pub struct ReplicationLagTracker {
    local_node_id: Mutex<Option<Uuid>>,
    inner: Mutex<ReplicationLagState>,
}

impl ReplicationLagTracker {
    pub fn new() -> Self {
        Self {
            local_node_id: Mutex::new(None),
            inner: Mutex::new(ReplicationLagState::default()),
        }
    }

    pub fn set_local_node_id(&self, node_id: Uuid) {
        *self.local_node_id.lock() = Some(node_id);
    }

    pub fn observe_hlc(&self, hlc: &HlcStamp) {
        let local_id = self.local_node_id.lock();
        let Some(local_id) = *local_id else {
            return;
        };
        let mut inner = self.inner.lock();
        if hlc.node_id == local_id {
            inner.applied_physical_micros = hlc.physical_micros;
        } else {
            inner.greatest_peer_physical_micros = Some(match inner.greatest_peer_physical_micros {
                None => hlc.physical_micros,
                Some(prev) => prev.max(hlc.physical_micros),
            });
        }
    }

    /// Seconds behind the greatest known peer HLC; absent until a peer HLC is known.
    pub fn lag_seconds(&self) -> Option<f64> {
        let inner = self.inner.lock();
        let peer = inner.greatest_peer_physical_micros?;
        let delta = peer as i64 - inner.applied_physical_micros as i64;
        Some(if delta <= 0 {
            0.0
        } else {
            delta as f64 / 1e6
        })
    }
}

impl Stats {
    pub fn new(workers: u32) -> Self {
        Self {
            worker_threads: AtomicU32::new(workers),
            worker_threads_busy: AtomicU32::new(0),
            drain_timed_out: AtomicBool::new(false),
            inflight: AtomicU32::new(0),
            replication_lag: ReplicationLagTracker::new(),
        }
    }

    pub fn replication_lag(&self) -> &ReplicationLagTracker {
        &self.replication_lag
    }

    pub fn busy(&self) -> u32 {
        self.worker_threads_busy.load(Ordering::Relaxed)
    }

    pub fn set_busy(&self, n: u32) {
        self.worker_threads_busy.store(n, Ordering::Relaxed);
    }

    pub fn inc_inflight(&self) {
        let n = self.inflight.fetch_add(1, Ordering::Relaxed) + 1;
        let workers = self.worker_threads.load(Ordering::Relaxed).max(1);
        self.worker_threads_busy
            .store(n.min(workers), Ordering::Relaxed);
    }

    pub fn dec_inflight(&self) {
        let prev = self.inflight.load(Ordering::Relaxed);
        let n = if prev == 0 {
            0
        } else {
            self.inflight.fetch_sub(1, Ordering::Relaxed) - 1
        };
        let workers = self.worker_threads.load(Ordering::Relaxed).max(1);
        self.worker_threads_busy
            .store(n.min(workers), Ordering::Relaxed);
    }

    pub fn inflight(&self) -> u32 {
        self.inflight.load(Ordering::Relaxed)
    }

    pub fn mark_drain_timed_out(&self) {
        self.drain_timed_out.store(true, Ordering::SeqCst);
    }

    pub fn drain_timed_out(&self) -> bool {
        self.drain_timed_out.load(Ordering::SeqCst)
    }

    pub fn workers(&self) -> u32 {
        self.worker_threads.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stamp(physical: u64, node: u128) -> HlcStamp {
        HlcStamp {
            domain_id: "lab".into(),
            physical_micros: physical,
            logical: 0,
            node_id: Uuid::from_u128(node),
        }
    }

    #[test]
    fn lag_is_clamped_and_absent_until_a_peer_hlc_is_known() {
        let tracker = ReplicationLagTracker::new();
        tracker.set_local_node_id(Uuid::from_u128(1));

        assert_eq!(tracker.lag_seconds(), None);

        tracker.observe_hlc(&stamp(200, 1));
        assert_eq!(tracker.lag_seconds(), None);

        tracker.observe_hlc(&stamp(100, 2));
        assert_eq!(tracker.lag_seconds(), Some(0.0));

        tracker.observe_hlc(&stamp(100, 1));
        tracker.observe_hlc(&stamp(250, 2));
        assert_eq!(tracker.lag_seconds(), Some(150.0 / 1e6));
    }
}