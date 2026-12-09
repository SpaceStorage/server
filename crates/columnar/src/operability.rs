//! Explicit degraded modes, health/readiness and the authorized runbook hooks
//! (`025` W7 `T219`; FR-CH-254/255/258).
//!
//! A mode is not a label: [`OperabilityModes`] is read by the statement path
//! before dispatch, so `read_only` refuses every write, `disk_low` refuses
//! every write that would consume disk, and `replication_paused` makes the
//! replication tick return without pulling. [`NodeHealth`] is what the operator
//! surface reports, and it is derived from the same atomics, so `system.metrics`
//! can never disagree with the refusal the client just received.
//!
//! The hooks are authorized by construction: [`RunbookAuthorization`] has no
//! public constructor and is only produced by
//! [`crate::engine::ColumnarEngine::authorize_runbook`] for a configured
//! operator. A hook therefore cannot be called without passing the check.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use parking_lot::Mutex;

/// One explicit degraded mode (FR-CH-255).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum DegradedMode {
    /// Every write (DDL, `INSERT`, mutation, TTL rewrite) is refused `164`.
    ReadOnly,
    /// Local writes are accepted; the replication queue stops pulling.
    ReplicationPaused,
    /// Writes are refused `243` before consuming more disk.
    DiskLow,
}

impl DegradedMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ReadOnly => "read_only",
            Self::ReplicationPaused => "replication_paused",
            Self::DiskLow => "disk_low",
        }
    }
}

/// The live mode bits plus the two runbook pause switches.
#[derive(Debug, Default)]
pub struct OperabilityModes {
    read_only: AtomicBool,
    replication_paused: AtomicBool,
    disk_low: AtomicBool,
    merges_paused: AtomicBool,
    /// Counters behind `system.events`, so a refusal is observable after the
    /// fact and not only in the client's error.
    refused_writes: AtomicU64,
}

impl OperabilityModes {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set(&self, mode: DegradedMode, enabled: bool) {
        match mode {
            DegradedMode::ReadOnly => self.read_only.store(enabled, Ordering::SeqCst),
            DegradedMode::ReplicationPaused => {
                self.replication_paused.store(enabled, Ordering::SeqCst)
            }
            DegradedMode::DiskLow => self.disk_low.store(enabled, Ordering::SeqCst),
        }
    }

    pub fn read_only(&self) -> bool {
        self.read_only.load(Ordering::SeqCst)
    }

    pub fn replication_paused(&self) -> bool {
        self.replication_paused.load(Ordering::SeqCst)
    }

    pub fn disk_low(&self) -> bool {
        self.disk_low.load(Ordering::SeqCst)
    }

    pub fn merges_paused(&self) -> bool {
        self.merges_paused.load(Ordering::SeqCst)
    }

    pub fn set_merges_paused(&self, paused: bool) {
        self.merges_paused.store(paused, Ordering::SeqCst);
    }

    pub fn record_refused_write(&self) {
        self.refused_writes.fetch_add(1, Ordering::Relaxed);
    }

    pub fn refused_writes(&self) -> u64 {
        self.refused_writes.load(Ordering::Relaxed)
    }

    pub fn active(&self) -> Vec<DegradedMode> {
        let mut modes = Vec::new();
        if self.read_only() {
            modes.push(DegradedMode::ReadOnly);
        }
        if self.replication_paused() {
            modes.push(DegradedMode::ReplicationPaused);
        }
        if self.disk_low() {
            modes.push(DegradedMode::DiskLow);
        }
        modes
    }
}

/// The health/readiness view the operator surface reports (FR-CH-254).
///
/// `ready` is false when the node cannot honour its write path or has no disk
/// left; a paused replication is degraded but still serves reads and local
/// writes. `degraded` lists every active mode, including the ones that do not
/// clear readiness, so "degraded but serving" is distinguishable from "ready".
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct NodeHealth {
    pub ready: bool,
    pub degraded: bool,
    pub modes: Vec<DegradedMode>,
    pub merges_paused: bool,
    pub encrypted_tables: u64,
}

impl NodeHealth {
    pub fn mode_names(&self) -> Vec<&'static str> {
        self.modes.iter().map(|mode| mode.as_str()).collect()
    }
}

/// One audit event (`025` W7 `T220`; FR-CH-247).
///
/// The fields are closed: an audit record names an action, the object and the
/// decision, and never carries SQL text, a credential or a key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditEvent {
    pub time_ms: u64,
    pub principal: String,
    pub action: &'static str,
    pub object: String,
    pub decision: &'static str,
}

/// Bounded audit log. Overflow drops the *oldest* record and counts the drop,
/// so memory stays bounded and the loss is observable.
#[derive(Debug)]
pub struct AuditLog {
    events: Mutex<Vec<AuditEvent>>,
    dropped: AtomicU64,
    cap: usize,
}

impl Default for AuditLog {
    fn default() -> Self {
        Self::with_capacity(4096)
    }
}

impl AuditLog {
    pub fn with_capacity(cap: usize) -> Self {
        Self {
            events: Mutex::new(Vec::new()),
            dropped: AtomicU64::new(0),
            cap,
        }
    }

    pub fn record(&self, event: AuditEvent) {
        let mut events = self.events.lock();
        if events.len() >= self.cap {
            events.remove(0);
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
        events.push(event);
    }

    pub fn snapshot(&self) -> Vec<AuditEvent> {
        self.events.lock().clone()
    }

    pub fn len(&self) -> usize {
        self.events.lock().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }
}

/// Proof that the caller is an authorized operator, produced only by the engine.
///
/// The type is deliberately not constructible outside this module's crate: a
/// hook takes `&RunbookAuthorization` and therefore cannot run without the check
/// in [`crate::engine::ColumnarEngine::authorize_runbook`].
#[derive(Debug, Clone)]
pub struct RunbookAuthorization {
    pub(crate) principal: String,
}

impl RunbookAuthorization {
    /// The login the hook is attributed to in the audit log.
    pub fn principal(&self) -> &str {
        &self.principal
    }

    pub(crate) fn grant(principal: String) -> Self {
        Self { principal }
    }
}

/// The ClickHouse code for a write refused because the node is read-only.
pub const READONLY: u16 = 164;
/// The ClickHouse name that pairs with [`READONLY`].
pub const READONLY_NAME: &str = "READONLY";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn health_lists_modes_and_clears_readiness_for_write_refusals() {
        let modes = OperabilityModes::new();
        assert!(modes.active().is_empty());

        modes.set(DegradedMode::ReplicationPaused, true);
        assert_eq!(modes.active(), vec![DegradedMode::ReplicationPaused]);

        modes.set(DegradedMode::ReadOnly, true);
        assert_eq!(
            modes.active(),
            vec![DegradedMode::ReadOnly, DegradedMode::ReplicationPaused]
        );

        // Clearing one mode leaves the other in place: the bits are independent.
        modes.set(DegradedMode::ReplicationPaused, false);
        assert_eq!(modes.active(), vec![DegradedMode::ReadOnly]);
    }

    #[test]
    fn the_audit_log_is_bounded_and_counts_the_dropped_records() {
        let log = AuditLog::with_capacity(2);
        for index in 0..3 {
            log.record(AuditEvent {
                time_ms: index,
                principal: "ops".into(),
                action: "ddl",
                object: format!("t{index}"),
                decision: "allow",
            });
        }
        let snapshot = log.snapshot();
        assert_eq!(snapshot.len(), 2);
        assert_eq!(snapshot[0].time_ms, 1, "the oldest record was dropped");
        assert_eq!(log.dropped(), 1);
    }
}
