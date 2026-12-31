use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum AdminOp {
    Status,
    Config,
    Threads,
    Buffers,
    Reload,
    Stop { #[serde(default)] wait: bool },
    /// 006: describe cluster + namespace controllers.
    Controllers,
    /// 006: raft status for `cluster` or namespace uuid string.
    RaftStatus {
        #[serde(default)]
        group: Option<String>,
    },
    /// 006: leadership leases in a namespace.
    Leases { namespace: Uuid },
    NamespaceList,
    NamespaceCreate { name: String },
    NamespaceRename { name: String, new_name: String },
    NamespaceDelete {
        name: String,
        #[serde(default)]
        cascade: bool,
    },
    NamespaceDescribe { name: String },
    QuotaReplace {
        name: String,
        quotas: Vec<QuotaInput>,
    },
    RoleList,
    RoleBindingList {
        #[serde(default)]
        namespace: Option<String>,
    },
    /// Slice-7 voter migrate (else Slice7Required).
    VoterReplace {
        group: String,
        from: Uuid,
        to: Uuid,
    },
    VoterGrow {
        group: String,
        add: Vec<Uuid>,
    },
    VoterShrink {
        group: String,
        remove: Vec<Uuid>,
    },
    /// 028: replace the Raft voter set with an odd-sized list of admitted members.
    SetVoters {
        voters: Vec<Uuid>,
    },
    /// 028: admit a joined member into the control-plane roster (with dial address).
    AdmitMember {
        node_id: Uuid,
        node_name: String,
        #[serde(default)]
        internodes_address: String,
        /// Replication port `host:port` for leaderless durable quorum dials.
        #[serde(default)]
        replication_address: String,
        #[serde(default)]
        quorum_domain: String,
        /// Optional member labels (for example `storage_mode` on a memory replica).
        #[serde(default)]
        labels: std::collections::BTreeMap<String, String>,
    },
    /// 011: one-time join token bound to `node_name` (unattended admit).
    JoinTokenMint {
        node_name: String,
        #[serde(default)]
        node_id: Option<Uuid>,
        /// TTL in seconds; default 12h. Must be in [3600, 72h].
        #[serde(default)]
        ttl_secs: Option<u64>,
    },
    /// 011: membership roster (members + pending).
    Membership,
    /// 018: paginated audit read (014 AuditEntry).
    AuditList {
        #[serde(default)]
        cursor: Option<String>,
        #[serde(default)]
        limit: Option<u32>,
        #[serde(default)]
        namespace: Option<String>,
    },
    /// `031` INV-005: one page of replication version-log lines from disk.
    VersionLogPage {
        #[serde(default)]
        after_line: Option<u64>,
        #[serde(default)]
        limit: Option<u32>,
    },
    /// `031` FR-008: delete a durable cluster principal and its access keys.
    PrincipalDelete {
        #[serde(default)]
        id: Option<Uuid>,
        #[serde(default)]
        login: Option<String>,
    },
    /// `031` FR-012: create a durable protocol access key.
    AccessKeyCreate {
        login: String,
        #[serde(default)]
        namespace: Option<String>,
        #[serde(default)]
        grants: Option<u16>,
        #[serde(default)]
        access_key_id: Option<String>,
        #[serde(default)]
        secret: Option<String>,
        #[serde(default)]
        session_token: Option<String>,
    },
    /// `031` FR-012: rotate a durable protocol access key secret.
    AccessKeyRotate {
        access_key_id: String,
        #[serde(default)]
        secret: Option<String>,
    },
    /// `031` FR-012: revoke a durable protocol access key.
    AccessKeyRevoke { access_key_id: String },
    /// `031` FR-012: delete a durable protocol access key.
    AccessKeyDelete { access_key_id: String },
    /// `031` FR-012: list projected protocol access keys (secrets omitted).
    AccessKeyList,
    /// 018: mark member draining (011).
    Drain { node_id: Uuid },
    /// 018: return member to ready (011).
    Undrain { node_id: Uuid },
    /// 029: committed replica list + plan status for one container.
    ReplicaSet {
        namespace: String,
        container: String,
    },
    ReplicaDrainStatus {
        namespace: String,
        container: String,
    },
    ReplicaDrain {
        namespace: String,
        container: String,
        node_id: Uuid,
    },
    ReplicaDrainMember { node_id: Uuid },
    ReplicaUndrain {
        namespace: String,
        container: String,
        node_id: Uuid,
    },
    ReplicaSetChange {
        namespace: String,
        container: String,
        replicas: Vec<Uuid>,
    },
    ReplicaRebalance {
        namespace: String,
        container: String,
        target: Vec<Uuid>,
    },
    ReplicaRebalanceCancel {
        namespace: String,
        container: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QuotaInput {
    pub unit: String,
    pub limit: u64,
    #[serde(default)]
    pub datatype: Option<String>,
}
