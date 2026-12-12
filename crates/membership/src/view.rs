//! In-memory membership view (cluster log apply seam until 006 Raft).

use crate::events::MemberStatus;
use crate::token::JoinToken;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MemberRecord {
    pub node_id: Uuid,
    pub node_name: String,
    pub status: MemberStatus,
    pub incarnation: u64,
    pub quorum_domain: String,
    pub voter: bool,
    pub labels: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PendingJoin {
    pub node_id: Uuid,
    pub node_name: String,
    pub labels: BTreeMap<String, String>,
    pub internodes_address: String,
    pub quorum_domain: String,
    pub token_id: Option<Uuid>,
    pub connected: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MembershipView {
    pub cluster_uuid: Uuid,
    pub cluster_name: String,
    pub members: BTreeMap<Uuid, MemberRecord>,
    pub pending: BTreeMap<Uuid, PendingJoin>,
    pub retired: BTreeSet<Uuid>,
    pub tokens: BTreeMap<Uuid, JoinToken>,
    pub secret_epoch: u64,
    pub quorum_domain_default: String,
    /// Registered QuorumDomain names (T074 / FR-005).
    #[serde(default)]
    pub quorum_domains: BTreeSet<String>,
}

impl MembershipView {
    pub fn empty(cluster_uuid: Uuid, cluster_name: impl Into<String>, secret_epoch: u64) -> Self {
        Self {
            cluster_uuid,
            cluster_name: cluster_name.into(),
            members: BTreeMap::new(),
            pending: BTreeMap::new(),
            retired: BTreeSet::new(),
            tokens: BTreeMap::new(),
            secret_epoch,
            quorum_domain_default: "default".into(),
            quorum_domains: BTreeSet::new(),
        }
    }

    pub fn domain_exists(&self, name: &str) -> bool {
        self.quorum_domains.contains(name)
    }

    /// Register a quorum domain (bootstrap / CLUSTER_ADMIN `domain-create`).
    pub fn ensure_domain(&mut self, name: impl Into<String>) {
        self.quorum_domains.insert(name.into());
    }

    pub fn is_member(&self, node_id: &Uuid) -> bool {
        self.members.contains_key(node_id)
    }

    pub fn is_pending(&self, node_id: &Uuid) -> bool {
        self.pending.contains_key(node_id)
    }

    /// Voters / replica targets exclude pending and non-members.
    pub fn replica_targets(&self) -> Vec<&MemberRecord> {
        self.members
            .values()
            .filter(|m| matches!(m.status, MemberStatus::Ready))
            .collect()
    }

    pub fn voting_members(&self) -> Vec<&MemberRecord> {
        self.members.values().filter(|m| m.voter).collect()
    }

    /// Keep existing voter flags. New members stay non-voters until an explicit
    /// SetVoters / controller change (028). Auto-expand-to-three is removed so
    /// membership size is not a hard cap at three Raft voters.
    pub fn recompute_voters(&mut self) {
        let n = self.members.len();
        if n == 0 {
            return;
        }
        // Bootstrap / single-member: ensure exactly one voter (the first id).
        if n == 1 {
            if let Some(m) = self.members.values_mut().next() {
                m.voter = true;
            }
            return;
        }
        // If somehow nobody is marked voter, promote the lexicographically first.
        if !self.members.values().any(|m| m.voter) {
            if let Some((_, m)) = self.members.iter_mut().next() {
                m.voter = true;
            }
        }
    }
}
