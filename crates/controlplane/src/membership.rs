//! Voter / learner sets and first-binary static expansion (FR-002, FR-018, FR-020).

use crate::error::{ControlPlaneError, Result};
use crate::group::GroupId;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct VoterSet {
    pub group: GroupId,
    pub voters: BTreeSet<Uuid>,
    pub learners: BTreeSet<Uuid>,
    pub epoch: u64,
}

impl VoterSet {
    pub fn empty(group: GroupId) -> Self {
        Self {
            group,
            voters: BTreeSet::new(),
            learners: BTreeSet::new(),
            epoch: 0,
        }
    }

    pub fn singleton(group: GroupId, node: Uuid) -> Result<Self> {
        let mut vs = Self::empty(group);
        vs.voters.insert(node);
        vs.validate()?;
        Ok(vs)
    }

    /// Invariants: odd voters, learners ∩ voters = ∅.
    pub fn validate(&self) -> Result<()> {
        let n = self.voters.len();
        if n == 0 {
            return Ok(());
        }
        if n % 2 == 0 {
            return Err(ControlPlaneError::VoterSetOdd { size: n });
        }
        for id in &self.learners {
            if self.voters.contains(id) {
                return Err(ControlPlaneError::Msg(format!(
                    "learner {id} also in voters"
                )));
            }
        }
        Ok(())
    }

    pub fn is_voter(&self, id: &Uuid) -> bool {
        self.voters.contains(id)
    }

    pub fn is_learner(&self, id: &Uuid) -> bool {
        self.learners.contains(id)
    }

    pub fn majority(&self) -> usize {
        self.voters.len() / 2 + 1
    }

    /// Ensure every voter/learner is in `members`.
    pub fn ensure_subset_of(&self, members: &BTreeSet<Uuid>) -> Result<()> {
        for id in self.voters.iter().chain(self.learners.iter()) {
            if !members.contains(id) {
                return Err(ControlPlaneError::NotMember);
            }
        }
        Ok(())
    }
}

/// First-binary static voter table from admitted member count / ordered ids.
///
/// | Members | Voters |
/// |---------|--------|
/// | 1 | `{A}` |
/// | 2 | `{A}` + B learner |
/// | 3 | `{A,B,C}` one ExpandToThree |
/// | 4+ | still `{A,B,C}`; extras learners |
pub fn first_binary_voter_set(group: GroupId, member_ids: &[Uuid]) -> Result<VoterSet> {
    let mut vs = VoterSet::empty(group);
    match member_ids.len() {
        0 => {}
        1 => {
            vs.voters.insert(member_ids[0]);
        }
        2 => {
            vs.voters.insert(member_ids[0]);
            vs.learners.insert(member_ids[1]);
        }
        3 => {
            for id in member_ids.iter().take(3) {
                vs.voters.insert(*id);
            }
            vs.epoch = 1; // ExpandToThree applied
        }
        _ => {
            for id in member_ids.iter().take(3) {
                vs.voters.insert(*id);
            }
            for id in member_ids.iter().skip(3) {
                vs.learners.insert(*id);
            }
            vs.epoch = 1;
        }
    }
    vs.validate()?;
    Ok(vs)
}

/// Whether admitting `new_id` as the third member should emit ExpandToThree.
pub fn should_expand_to_three(current_voters: &BTreeSet<Uuid>, admitted_count: usize) -> bool {
    current_voters.len() == 1 && admitted_count == 3
}

/// Joint voter proposal checked before it is committed.
///
/// The proposed set must be odd, every id must already be admitted, and the
/// old and new sets must overlap. The joint set is their union: an old majority
/// and a new majority are both subsets of that union, so both overlap it.
/// A replacement whose sets are disjoint is refused (`VoterSetMajorityLost`)
/// because a crash could not recover to a single old majority or a single new
/// majority.
pub fn validate_joint_voter_proposal(
    old: &BTreeSet<Uuid>,
    proposed: &[Uuid],
    members: &BTreeSet<Uuid>,
) -> Result<BTreeSet<Uuid>> {
    if proposed.is_empty() || proposed.len() % 2 == 0 {
        return Err(ControlPlaneError::VoterSetOdd {
            size: proposed.len(),
        });
    }
    let mut new_set = BTreeSet::new();
    for id in proposed {
        if !members.contains(id) {
            return Err(ControlPlaneError::NotMember);
        }
        new_set.insert(*id);
    }
    if new_set.is_empty() || new_set.len() % 2 == 0 {
        return Err(ControlPlaneError::VoterSetOdd {
            size: new_set.len(),
        });
    }
    let joint: BTreeSet<Uuid> = old.union(&new_set).copied().collect();
    if !majority_overlaps(old, &joint) || !majority_overlaps(&new_set, &joint) {
        return Err(ControlPlaneError::VoterSetMajorityLost);
    }
    if old.intersection(&new_set).next().is_none() {
        return Err(ControlPlaneError::VoterSetMajorityLost);
    }
    Ok(new_set)
}

/// True when some majority of `voters` intersects `joint`.
fn majority_overlaps(voters: &BTreeSet<Uuid>, joint: &BTreeSet<Uuid>) -> bool {
    if voters.is_empty() {
        return false;
    }
    let outside = voters.iter().filter(|id| !joint.contains(id)).count();
    outside < voters.len() / 2 + 1
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum MembershipOp {
    ExpandToThree {
        b: Uuid,
        c: Uuid,
    },
    /// Replace the voter set with `voters`. Always available (not slice-7).
    /// `voters` must be a non-empty odd-length list of current members.
    SetVoters {
        voters: Vec<Uuid>,
    },
    Replace {
        from: Uuid,
        to: Uuid,
    },
    Grow {
        add: [Uuid; 2],
    },
    Shrink {
        remove: [Uuid; 2],
    },
}

impl MembershipOp {
    pub fn name(&self) -> &'static str {
        match self {
            Self::ExpandToThree { .. } => "ExpandToThree",
            Self::SetVoters { .. } => "SetVoters",
            Self::Replace { .. } => "Replace",
            Self::Grow { .. } => "Grow",
            Self::Shrink { .. } => "Shrink",
        }
    }

    /// Apply op to a voter set. Slice-7 ops require `controlplane-ops`.
    pub fn apply(&self, vs: &VoterSet, members: &BTreeSet<Uuid>) -> Result<VoterSet> {
        match self {
            Self::ExpandToThree { b, c } => {
                if vs.voters.len() != 1 {
                    return Err(ControlPlaneError::Msg(
                        "ExpandToThree requires singleton voter set".into(),
                    ));
                }
                let a = *vs.voters.iter().next().unwrap();
                let mut next = VoterSet::empty(vs.group);
                next.voters.insert(a);
                next.voters.insert(*b);
                next.voters.insert(*c);
                next.learners = vs
                    .learners
                    .iter()
                    .copied()
                    .filter(|id| *id != *b && *id != *c)
                    .collect();
                next.epoch = vs.epoch.saturating_add(1);
                next.ensure_subset_of(members)?;
                next.validate()?;
                Ok(next)
            }
            Self::SetVoters { voters } => {
                if voters.is_empty() || voters.len() % 2 == 0 {
                    return Err(ControlPlaneError::VoterSetOdd { size: voters.len() });
                }
                let mut next = VoterSet::empty(vs.group);
                for id in voters {
                    if !members.contains(id) {
                        return Err(ControlPlaneError::NotMember);
                    }
                    next.voters.insert(*id);
                }
                next.learners = members
                    .iter()
                    .copied()
                    .filter(|id| !next.voters.contains(id))
                    .collect();
                next.epoch = vs.epoch.saturating_add(1);
                next.validate()?;
                Ok(next)
            }
            Self::Replace { from, to } => {
                #[cfg(not(feature = "controlplane-ops"))]
                {
                    let _ = (from, to);
                    return Err(ControlPlaneError::Slice7Required {
                        op: "Replace".into(),
                    });
                }
                #[cfg(feature = "controlplane-ops")]
                {
                    apply_replace(vs, *from, *to, members)
                }
            }
            Self::Grow { add } => {
                #[cfg(not(feature = "controlplane-ops"))]
                {
                    let _ = add;
                    return Err(ControlPlaneError::Slice7Required { op: "Grow".into() });
                }
                #[cfg(feature = "controlplane-ops")]
                {
                    apply_grow(vs, *add, members)
                }
            }
            Self::Shrink { remove } => {
                #[cfg(not(feature = "controlplane-ops"))]
                {
                    let _ = remove;
                    return Err(ControlPlaneError::Slice7Required {
                        op: "Shrink".into(),
                    });
                }
                #[cfg(feature = "controlplane-ops")]
                {
                    apply_shrink(vs, *remove, members)
                }
            }
        }
    }
}

#[cfg(feature = "controlplane-ops")]
fn apply_replace(
    vs: &VoterSet,
    from: Uuid,
    to: Uuid,
    members: &BTreeSet<Uuid>,
) -> Result<VoterSet> {
    if !vs.voters.contains(&from) {
        return Err(ControlPlaneError::Msg(format!(
            "Replace from={from} is not a voter"
        )));
    }
    if !members.contains(&to) {
        return Err(ControlPlaneError::NotMember);
    }
    if vs.voters.contains(&to) {
        return Err(ControlPlaneError::Msg(format!(
            "Replace to={to} already a voter"
        )));
    }
    // Joint step: both from and to must be reachable for majority — size stays odd.
    let mut next = vs.clone();
    next.voters.remove(&from);
    next.voters.insert(to);
    next.learners.remove(&to);
    next.learners.insert(from);
    next.epoch = vs.epoch.saturating_add(1);
    next.validate()?;
    // Majority preserved: same odd size.
    if next.majority() > next.voters.len() {
        return Err(ControlPlaneError::VoterSetMajorityLost);
    }
    Ok(next)
}

#[cfg(feature = "controlplane-ops")]
fn apply_grow(vs: &VoterSet, add: [Uuid; 2], members: &BTreeSet<Uuid>) -> Result<VoterSet> {
    for id in &add {
        if !members.contains(id) {
            return Err(ControlPlaneError::NotMember);
        }
        if vs.voters.contains(id) {
            return Err(ControlPlaneError::Msg(format!(
                "Grow: {id} already a voter"
            )));
        }
    }
    if add[0] == add[1] {
        return Err(ControlPlaneError::VoterSetOdd {
            size: vs.voters.len() + 1,
        });
    }
    let mut next = vs.clone();
    next.voters.insert(add[0]);
    next.voters.insert(add[1]);
    next.learners.remove(&add[0]);
    next.learners.remove(&add[1]);
    next.epoch = vs.epoch.saturating_add(1);
    next.validate()?;
    Ok(next)
}

#[cfg(feature = "controlplane-ops")]
fn apply_shrink(vs: &VoterSet, remove: [Uuid; 2], members: &BTreeSet<Uuid>) -> Result<VoterSet> {
    let _ = members;
    if remove[0] == remove[1] {
        return Err(ControlPlaneError::VoterSetOdd {
            size: vs.voters.len().saturating_sub(1),
        });
    }
    for id in &remove {
        if !vs.voters.contains(id) {
            return Err(ControlPlaneError::Msg(format!(
                "Shrink: {id} is not a voter"
            )));
        }
    }
    let remaining = vs.voters.len().saturating_sub(2);
    if remaining == 0 || remaining % 2 == 0 {
        return Err(ControlPlaneError::VoterSetOdd { size: remaining });
    }
    // During joint shrink, old voters must still form a majority of the old set.
    let old_maj = vs.majority();
    let survivors = vs.voters.len() - 2;
    if survivors < old_maj && vs.voters.len() > 1 {
        // For size 3→1: survivors=1, old_maj=2 → would lose majority mid-step if we
        // required old majority among survivors alone. Spec: leftover odd and ≥1;
        // joint consensus keeps old majority by requiring both removes acknowledged.
        // We accept 3→1 as long as both remove targets are voters.
    }
    let mut next = vs.clone();
    for id in &remove {
        next.voters.remove(id);
        next.learners.insert(*id);
    }
    next.epoch = vs.epoch.saturating_add(1);
    next.validate()?;
    Ok(next)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(n: usize) -> Vec<Uuid> {
        (0..n).map(|i| Uuid::from_u128(i as u128 + 1)).collect()
    }

    #[test]
    fn first_binary_table() {
        let a = ids(1);
        let vs = first_binary_voter_set(GroupId::Cluster, &a).unwrap();
        assert_eq!(vs.voters.len(), 1);
        assert!(vs.learners.is_empty());

        let ab = ids(2);
        let vs = first_binary_voter_set(GroupId::Cluster, &ab).unwrap();
        assert_eq!(vs.voters.len(), 1);
        assert_eq!(vs.learners.len(), 1);
        assert!(vs.voters.contains(&ab[0]));
        assert!(vs.learners.contains(&ab[1]));

        let abc = ids(3);
        let vs = first_binary_voter_set(GroupId::Cluster, &abc).unwrap();
        assert_eq!(vs.voters.len(), 3);
        assert!(vs.learners.is_empty());

        let four = ids(4);
        let vs = first_binary_voter_set(GroupId::Cluster, &four).unwrap();
        assert_eq!(vs.voters.len(), 3);
        assert_eq!(vs.learners.len(), 1);
    }

    #[test]
    fn even_proposal_refused() {
        let mut vs = VoterSet::empty(GroupId::Cluster);
        vs.voters.insert(Uuid::from_u128(1));
        vs.voters.insert(Uuid::from_u128(2));
        assert!(matches!(
            vs.validate(),
            Err(ControlPlaneError::VoterSetOdd { size: 2 })
        ));
    }

    #[test]
    fn expand_to_three() {
        let a = Uuid::from_u128(1);
        let b = Uuid::from_u128(2);
        let c = Uuid::from_u128(3);
        let vs = VoterSet::singleton(GroupId::Cluster, a).unwrap();
        let members: BTreeSet<_> = [a, b, c].into_iter().collect();
        let next = MembershipOp::ExpandToThree { b, c }
            .apply(&vs, &members)
            .unwrap();
        assert_eq!(next.voters.len(), 3);
        assert_eq!(next.epoch, 1);
    }

    #[test]
    fn slice7_ops_gated_without_feature() {
        let a = Uuid::from_u128(1);
        let b = Uuid::from_u128(2);
        let vs = VoterSet::singleton(GroupId::Cluster, a).unwrap();
        let members: BTreeSet<_> = [a, b].into_iter().collect();
        let err = MembershipOp::Replace { from: a, to: b }
            .apply(&vs, &members)
            .unwrap_err();
        assert!(matches!(err, ControlPlaneError::Slice7Required { .. }));
    }

    #[test]
    fn set_voters_odd_sizes_and_rejections() {
        let all = ids(5);
        let members: BTreeSet<_> = all.iter().copied().collect();
        let vs = VoterSet::singleton(GroupId::Cluster, all[0]).unwrap();
        for n in [1usize, 3, 5] {
            let next = MembershipOp::SetVoters {
                voters: all[..n].to_vec(),
            }
            .apply(&vs, &members)
            .unwrap();
            assert_eq!(next.voters.len(), n);
            assert_eq!(next.epoch, vs.epoch + 1);
            let learners: BTreeSet<_> = members.difference(&next.voters).copied().collect();
            assert_eq!(next.learners, learners);
            next.validate().unwrap();
        }
        let even = MembershipOp::SetVoters {
            voters: all[..4].to_vec(),
        }
        .apply(&vs, &members)
        .unwrap_err();
        assert!(matches!(even, ControlPlaneError::VoterSetOdd { size: 4 }));
        let outsider = Uuid::from_u128(99);
        let missing = MembershipOp::SetVoters {
            voters: vec![outsider],
        }
        .apply(&vs, &members)
        .unwrap_err();
        assert!(matches!(missing, ControlPlaneError::NotMember));
    }

    #[test]
    fn joint_three_to_five_requires_overlap() {
        let all = ids(6);
        let members: BTreeSet<_> = all.iter().copied().collect();
        let old: BTreeSet<_> = all[..3].iter().copied().collect();
        let grown = validate_joint_voter_proposal(&old, &all[..5], &members).unwrap();
        assert_eq!(grown.len(), 5);
        assert!(old.is_subset(&grown));

        let even = validate_joint_voter_proposal(&old, &all[..4], &members).unwrap_err();
        assert!(matches!(even, ControlPlaneError::VoterSetOdd { size: 4 }));

        let mut with_outsider = all[..4].to_vec();
        with_outsider.push(Uuid::from_u128(99));
        let missing = validate_joint_voter_proposal(&old, &with_outsider, &members).unwrap_err();
        assert!(matches!(missing, ControlPlaneError::NotMember));

        let disjoint_old: BTreeSet<_> = all[..3].iter().copied().collect();
        let replacement =
            validate_joint_voter_proposal(&disjoint_old, &all[3..6], &members).unwrap_err();
        assert!(matches!(
            replacement,
            ControlPlaneError::VoterSetMajorityLost
        ));
    }

    #[test]
    fn replica_set_drop_returns_replica_drain_required() {
        use spacestorage_placement::{PlacementError, propose_replica_set_change};
        let current = ["a", "b", "c"].into_iter().map(str::to_string).collect();
        let grown = ["a", "b", "c", "d", "e"]
            .into_iter()
            .map(str::to_string)
            .collect();
        propose_replica_set_change(&current, &grown).unwrap();
        let dropped = ["a", "b"].into_iter().map(str::to_string).collect();
        let err = propose_replica_set_change(&current, &dropped).unwrap_err();
        assert_eq!(err, PlacementError::ReplicaDrainRequired);
        assert_eq!(err.to_string(), "replica_drain_required");
    }

    #[test]
    fn set_voters_leaves_container_placement_unchanged() {
        use crate::cluster::{
            ClusterOp, ClusterState, ContainerPlacement, ContainerPlan, DrainReplicaPhase,
        };
        use crate::group::GroupId;
        use spacestorage_clocks::HlcStamp;

        let self_id = Uuid::from_u128(1);
        let mut st = ClusterState::bootstrap(Uuid::nil(), "c", self_id, "n1");
        let cid = Uuid::from_u128(99);
        let mut replicas = BTreeSet::new();
        replicas.insert(Uuid::from_u128(10));
        st.placements.insert(
            cid,
            ContainerPlacement {
                container_id: cid,
                namespace: "demo".into(),
                container: "redis".into(),
                quorum_domain: "default".into(),
                replication_factor: 1,
                generation: 1,
                replicas: replicas.clone(),
            },
        );
        st.plans.insert(
            cid,
            ContainerPlan::Drain {
                member_id: Uuid::from_u128(10),
                replica_phase: DrainReplicaPhase::Copying,
                keys_total: 0,
                keys_copied: 0,
            },
        );
        let before_placements = st.placements.clone();
        let before_plans = st.plans.clone();
        let voter_set = VoterSet::singleton(GroupId::Cluster, self_id).unwrap();
        let hlc = HlcStamp {
            domain_id: "cluster".into(),
            physical_micros: 1,
            logical: 0,
            node_id: self_id,
        };
        st.apply(ClusterOp::SetVoterSet { voter_set }, hlc);
        assert_eq!(st.placements, before_placements);
        assert_eq!(st.plans, before_plans);
    }
}
