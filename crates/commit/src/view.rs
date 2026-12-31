//! Level arithmetic over the committed replica view.
//!
//! Every count is over `pinned_in_domain`: the pinned replicas of the applied
//! generation in the container's source `quorum_domain`, durable plus memory.
//! A pinned replica that is missing or not admitted stays in the denominator;
//! `admitted` only decides whether the coordinator can dial it (INV-003). The
//! narrowing happens in `NodeCommit` when it builds the view, so a
//! [`ReplicaView`] can only hold in-domain pins. Nothing else is counted — not
//! process count, not voter count, not a protocol constant.

use crate::CommitError;
use serde::{Deserialize, Serialize};
use spacestorage_placement::{QuorumLevel, product_defaults};
use spacestorage_types::StorageModeChoice;
use std::sync::Arc;
use uuid::Uuid;

/// One pinned replica, reduced to what level arithmetic needs. `NodeCommit`
/// converts the replication `ReplicaTarget` into this at the boundary, so this
/// crate never names a replication type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PinnedReplica {
    pub node_id: Uuid,
    /// `true` when the replica can give a crash-durable acknowledgement.
    pub durable_eligible: bool,
}

/// What a requested level resolves to. `applied` equals the requested level when
/// the operation succeeded: there is no downgrade.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LevelOutcome {
    /// The count over `pinned_in_domain` the applied level demands.
    pub required: u32,
    /// The level actually applied.
    pub applied: QuorumLevel,
    /// `false` for a memory container, and for every result such a container
    /// produces (FR-017).
    pub crash_durable: bool,
}

impl LevelOutcome {
    /// A required count of one is the coordinator's own local apply: zero dials.
    pub fn is_local_apply(&self) -> bool {
        self.required == 1
    }
}

/// The committed replica view for one container, derived per operation from the
/// applied placement. It is never stored, so a committed generation change is
/// visible to the next operation without a cache invalidation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplicaView {
    pinned: Arc<[PinnedReplica]>,
    storage_mode: StorageModeChoice,
}

impl ReplicaView {
    pub fn new(pinned: impl Into<Arc<[PinnedReplica]>>, storage_mode: StorageModeChoice) -> Self {
        Self {
            pinned: pinned.into(),
            storage_mode,
        }
    }

    /// The pins of the applied generation in the source domain (admitted or not).
    pub fn pinned(&self) -> &[PinnedReplica] {
        &self.pinned
    }

    pub fn storage_mode(&self) -> StorageModeChoice {
        self.storage_mode
    }

    /// `pinned_in_domain`: the only set a level counts over, durable plus memory.
    pub fn pinned_in_domain(&self) -> u32 {
        self.pinned.len() as u32
    }

    /// Pinned-in-domain replicas that can give a crash-durable acknowledgement.
    pub fn eligible_durable(&self) -> u32 {
        self.pinned
            .iter()
            .filter(|replica| replica.durable_eligible)
            .count() as u32
    }

    /// Pinned-in-domain replicas that cannot. Their acks are `non_durable_acks`.
    pub fn eligible_memory(&self) -> u32 {
        self.pinned_in_domain() - self.eligible_durable()
    }

    /// Resolve the level for a write. `None` uses `product_defaults(..).0`.
    pub fn level_write(&self, requested: Option<QuorumLevel>) -> Result<LevelOutcome, CommitError> {
        let default = product_defaults(self.pinned_in_domain()).0;
        self.level(requested, default)
    }

    /// Resolve the level for a point read. `None` uses `product_defaults(..).1`,
    /// so a default point read is `ONE` and never `TWO`.
    pub fn level_read(&self, requested: Option<QuorumLevel>) -> Result<LevelOutcome, CommitError> {
        let default = product_defaults(self.pinned_in_domain()).1;
        self.level(requested, default)
    }

    /// The single rule both entry points delegate to, so a read and a write can
    /// never disagree on the arithmetic.
    ///
    /// Rules, in order (contracts/commit.md §4):
    /// 1. the default comes from `product_defaults(pinned_in_domain)`;
    /// 2. `required` is `requested.required_acks(pinned_in_domain)`;
    /// 3. a required count of one is the coordinator's own local apply;
    /// 4. `TWO` stays 2 even when a pinned replica is down;
    /// 5. `ALL` is the whole pin, `ACKS(n)` above the pin is unsatisfiable;
    /// 6. memory replicas never make a persistent level satisfiable;
    /// 7. unsatisfiable is decided before dialing;
    /// 8. early stop for `ONE`/`LOCAL_ONE` is the caller's read of `required`.
    fn level(
        &self,
        requested: Option<QuorumLevel>,
        default: QuorumLevel,
    ) -> Result<LevelOutcome, CommitError> {
        let pinned_in_domain = self.pinned_in_domain();
        let eligible_durable = self.eligible_durable();
        let eligible_memory = self.eligible_memory();

        let applied = requested.unwrap_or(default);
        let required = applied.required_acks(pinned_in_domain);
        // A memory container is never crash-durable and resolves its count over
        // its own pins, its own memory replicas included (FR-017).
        let crash_durable = self.storage_mode != StorageModeChoice::Memory;

        // Rule 5/7: a count above the whole pin can never be satisfied, in
        // either storage mode, so it is refused before any dial.
        if required > pinned_in_domain {
            return Err(CommitError::QuorumUnsatisfiable {
                required,
                eligible_durable,
                eligible_memory,
            });
        }

        // Rule 6/7: a persistent or hybrid container needs its count in durable
        // acknowledgements; a memory replica inside the pin can never grant one.
        if crash_durable && required > eligible_durable {
            return Err(CommitError::QuorumUnsatisfiable {
                required,
                eligible_durable,
                eligible_memory,
            });
        }

        Ok(LevelOutcome {
            required,
            applied,
            crash_durable,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn replica(id: u128, durable_eligible: bool) -> PinnedReplica {
        PinnedReplica {
            node_id: Uuid::from_u128(id),
            durable_eligible,
        }
    }

    /// Replication factor `n`, every replica durable.
    fn all_durable(n: u128) -> ReplicaView {
        let pinned: Vec<PinnedReplica> = (1..=n).map(|id| replica(id, true)).collect();
        ReplicaView::new(pinned, StorageModeChoice::Persistent)
    }

    /// Persistent container, replication factor 3, two durable plus one memory.
    fn mixed_set() -> ReplicaView {
        ReplicaView::new(
            vec![replica(1, true), replica(2, true), replica(3, false)],
            StorageModeChoice::Persistent,
        )
    }

    #[test]
    fn rf1_quorum_is_the_local_apply() {
        let view = all_durable(1);
        let outcome = view
            .level_write(Some(QuorumLevel::Quorum))
            .expect("QUORUM over one pin is satisfiable");
        assert_eq!(outcome.required, 1, "QUORUM over one pin is one");
        assert_eq!(outcome.applied, QuorumLevel::Quorum);
        assert!(outcome.crash_durable);
        assert!(
            outcome.is_local_apply(),
            "a required count of one is the coordinator's own local apply, zero dials"
        );
    }

    #[test]
    fn rf3_two_is_two() {
        let outcome = all_durable(3)
            .level_write(Some(QuorumLevel::Two))
            .expect("TWO over three durable pins is satisfiable");
        assert_eq!(outcome.required, 2);
        assert_eq!(outcome.applied, QuorumLevel::Two);
        assert!(outcome.crash_durable);
        assert!(!outcome.is_local_apply());
    }

    #[test]
    fn rf3_quorum_is_two() {
        let outcome = all_durable(3)
            .level_write(Some(QuorumLevel::Quorum))
            .expect("QUORUM over three durable pins is satisfiable");
        assert_eq!(outcome.required, 2);
        assert_eq!(outcome.applied, QuorumLevel::Quorum);
    }

    #[test]
    fn all_durable_rf3_all_is_three() {
        let outcome = all_durable(3)
            .level_write(Some(QuorumLevel::All))
            .expect("ALL over three durable pins is satisfiable");
        assert_eq!(outcome.required, 3);
        assert_eq!(outcome.applied, QuorumLevel::All);
    }

    #[test]
    fn acks_four_on_three_is_quorum_unsatisfiable() {
        let error = all_durable(3)
            .level_write(Some(QuorumLevel::Acks(4)))
            .expect_err("ACKS(4) over three pins can never be satisfied");
        assert_eq!(
            error,
            CommitError::QuorumUnsatisfiable {
                required: 4,
                eligible_durable: 3,
                eligible_memory: 0,
            }
        );
        assert_eq!(
            error.to_string(),
            "quorum_unsatisfiable{required:4,eligible_durable:3,eligible_memory:0}"
        );
    }

    #[test]
    fn mixed_set_keeps_two_and_quorum_satisfiable_but_refuses_all() {
        let view = mixed_set();
        assert_eq!(view.pinned_in_domain(), 3);
        assert_eq!(view.eligible_durable(), 2);
        assert_eq!(view.eligible_memory(), 1);

        for level in [QuorumLevel::Two, QuorumLevel::Quorum] {
            let outcome = view
                .level_write(Some(level))
                .unwrap_or_else(|e| panic!("{level:?} must be satisfiable by 2 durable pins: {e}"));
            assert_eq!(outcome.required, 2);
            assert_eq!(outcome.applied, level);
            assert!(outcome.crash_durable);
        }

        // `ALL` counts the whole pin, including the replica that cannot give a
        // durable ack, so it refuses rather than counting 2.
        let error = view
            .level_write(Some(QuorumLevel::All))
            .expect_err("ALL over 3 pins with 2 durable is unsatisfiable");
        assert_eq!(
            error,
            CommitError::QuorumUnsatisfiable {
                required: 3,
                eligible_durable: 2,
                eligible_memory: 1,
            }
        );
    }

    #[test]
    fn memory_container_is_never_crash_durable() {
        let view = ReplicaView::new(
            vec![replica(1, false), replica(2, false), replica(3, false)],
            StorageModeChoice::Memory,
        );
        let outcome = view
            .level_write(Some(QuorumLevel::Two))
            .expect("a memory container resolves its count over its own pins");
        assert_eq!(outcome.required, 2);
        assert!(!outcome.crash_durable);
        // The durable half of the pin is empty: memory never grants a persistent
        // quorum, which is why this is reported separately and not as durable.
        assert_eq!(view.eligible_durable(), 0);
        assert_eq!(view.eligible_memory(), 3);
    }

    #[test]
    fn read_default_is_one_and_write_default_is_two() {
        let view = all_durable(3);
        let read = view.level_read(None).expect("default read");
        assert_eq!(read.applied, QuorumLevel::One);
        assert_eq!(read.required, 1);
        let write = view.level_write(None).expect("default write");
        assert_eq!(write.applied, QuorumLevel::Two);
        assert_eq!(write.required, 2);
    }

    #[test]
    fn one_request_over_three_replicas_needs_one_durable_ack() {
        let view = all_durable(3);
        let outcome = view
            .level_write(Some(QuorumLevel::One))
            .expect("ONE is always satisfiable over a non-empty pin");
        assert_eq!(outcome.applied, QuorumLevel::One);
        assert_eq!(
            outcome.required, 1,
            "ONE completes on the first durable ack, so durable_acks >= 1 and not a fixed 3"
        );
        assert!(outcome.is_local_apply());
    }
}
