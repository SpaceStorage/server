//! The neutral commit contract (030).
//!
//! Every acknowledged persistent or hybrid write, and every level-bearing point
//! read, goes through [`CommitService`]. A protocol adapter translates its wire
//! operation into a [`CommitRequest`] and waits for the result: it does not
//! decide durability and it does not compute a level.
//!
//! The crate holds DTOs and an object-safe trait only. It depends on
//! `types`, `clocks` and `placement` — never on `spacestorage-replication`,
//! `spacestorage-storage` or `spacestorage-node`. `NodeCommit` converts the
//! replication `VersionedValue`/`ReplicaTarget` into [`CommittedVersion`] and
//! [`PinnedReplica`] at the boundary, which is why a handler links this crate
//! and not the internode transport.

pub mod failpoint;
pub mod view;

pub use view::{LevelOutcome, PinnedReplica, ReplicaView};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
// `CommittedVersion::hlc` is part of this crate's public contract, so the stamp
// is re-exported: a consumer rendering or building a commit result should not
// need a second direct dependency just to name the field's type (`030` T020).
pub use spacestorage_clocks::HlcStamp;
pub use spacestorage_placement::QuorumLevel;
use spacestorage_types::{ContainerDefinitionRecord, ContainerId};
use uuid::Uuid;

/// Re-exported so a handler has one import and so `crates/commit` declares no
/// copy of them. They live in `spacestorage-types` because
/// `spacestorage-replication` must carry them in `Put`/`Delete`/
/// `ReplicationFrame` and must not depend on this crate.
pub use spacestorage_types::{ExpectedVersion, IdempotencyToken};

/// The commit unit: the datatype's canonical encoded value, never a wire value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mutation {
    Put(Vec<u8>),
    Delete,
}

/// What a protocol adapter asks for.
///
/// Deliberately absent: `op_id`, HLC, tombstone bit, storage mode,
/// `quorum_domain`, placement generation. The service mints or reads every one
/// of them from committed metadata, because a request that could choose them
/// could claim a durability property it did not obtain (FR-004).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitRequest {
    pub namespace: String,
    pub container: String,
    pub key: Vec<u8>,
    pub mutation: Mutation,
    /// `None` means the product write default over the committed replica view.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub level: Option<QuorumLevel>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idempotency: Option<IdempotencyToken>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected: Option<ExpectedVersion>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub leadership: Option<KeyLeaseTerm>,
}

/// The committed version as this crate sees it. `NodeCommit` builds it from the
/// replication record, so no replication type is named here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommittedVersion {
    pub op_id: Uuid,
    pub hlc: HlcStamp,
    pub tombstone: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<IdempotencyToken>,
}

/// Whether the commit proceeded without a matching key lease.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Interim {
    None,
    LwwInterim,
}

/// The commit result. Every field a handler reports to a client comes from here,
/// never from the handler's own count (FR-005, FR-015).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Committed {
    pub container_id: ContainerId,
    pub key: Vec<u8>,
    pub version: CommittedVersion,
    /// Acknowledgements whose durability contract was met (CC-003).
    pub durable_acks: u32,
    /// The count the applied level demanded.
    pub required: u32,
    /// Acknowledgements that did not meet a durability contract. Never summed
    /// into `durable_acks` (FR-017).
    pub non_durable_acks: u32,
    pub applied_level: QuorumLevel,
    pub crash_durable: bool,
    pub interim: Interim,
    /// `true` when this acknowledges an earlier commit rather than appending.
    /// `version` is then the original version.
    pub idempotent_replay: bool,
    /// 1 or 2. Diagnostics only.
    pub attempts: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadRequest {
    pub namespace: String,
    pub container: String,
    pub key: Vec<u8>,
    /// `None` means the product read default (`ONE`), never `TWO`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub level: Option<QuorumLevel>,
}

/// The point-read sibling of [`Committed`]. `value` is the committed encoded
/// value as the version log stores it; it is `None` when the key has no
/// committed version and for a tombstone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadResult {
    pub container_id: ContainerId,
    pub key: Vec<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<Vec<u8>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<CommittedVersion>,
    pub tombstone: bool,
    pub durable_acks: u32,
    pub required: u32,
    pub non_durable_acks: u32,
    pub applied_level: QuorumLevel,
    pub crash_durable: bool,
}

/// A key-level leadership term for a mutable-type container (FR-026).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyLeaseTerm {
    pub holder: Uuid,
    pub term: u64,
}

/// A closed enum. A handler cannot invent a new error class; it maps one of
/// these onto its wire. The `Display` strings are stable and are what adapters
/// match on.
///
/// There is no `Downgraded`, no `PartialSuccess`, and no variant that means
/// "succeeded at a lower level". That absence is the contract.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommitError {
    /// The container has no committed placement row. No row is fabricated.
    PlacementUnsatisfiable,
    /// The container is absent from committed metadata.
    ContainerNotCommitted,
    /// The namespace or container name does not resolve at all.
    ContainerNotFound,
    /// A persistent write reached a synchronous entry point. Never returned by
    /// `commit` itself.
    CommitRequiresAsync,
    /// The required count over the pin exceeds `eligible_durable`.
    QuorumUnsatisfiable {
        required: u32,
        eligible_durable: u32,
        eligible_memory: u32,
    },
    /// A level was satisfiable in principle but not met.
    QuorumMiss {
        level: QuorumLevel,
        required: u32,
        durable_acks: u32,
        non_durable_acks: u32,
        misses: Vec<Uuid>,
        attempts: u32,
    },
    /// The applied generation moved before dialing or before success.
    PlacementGenerationChanged,
    /// The token matches the current version's token but the bytes differ.
    IdempotencyConflict,
    /// The `expected` compare failed. Nothing appended, no fallback.
    ExpectedVersionMismatch {
        expected: ExpectedVersion,
        actual: Option<Box<CommittedVersion>>,
    },
    /// A mutable-type mutation arrived with a lease term that does not match.
    NotLeader { holder: Uuid, term: u64 },
    /// A durability failure on the local apply. Never reported as success.
    Storage(String),
}

/// Renders a level the way every reporting surface labels it.
pub fn level_label(level: QuorumLevel) -> String {
    match level {
        QuorumLevel::One => "one".to_owned(),
        QuorumLevel::LocalOne => "local_one".to_owned(),
        QuorumLevel::Two => "two".to_owned(),
        QuorumLevel::Quorum => "quorum".to_owned(),
        QuorumLevel::All => "all".to_owned(),
        QuorumLevel::Acks(n) => format!("acks({n})"),
    }
}

/// Wire label for [`Interim`] on reporting surfaces (`030` T106).
pub fn interim_label(interim: Interim) -> &'static str {
    match interim {
        Interim::None => "none",
        Interim::LwwInterim => "lww_interim",
    }
}

/// Renders counted acks plus durability markers for protocol surfaces (`030` FR-015).
pub fn format_surface_report(committed: &Committed) -> String {
    let level = level_label(committed.applied_level);
    let interim = interim_label(committed.interim);
    let crash = if committed.crash_durable {
        "true"
    } else {
        "false"
    };
    if committed.non_durable_acks == 0 {
        format!(
            "{level};durable_acks={};required={};crash_durable={crash};interim={interim}",
            committed.durable_acks, committed.required
        )
    } else {
        format!(
            "{level};durable_acks={};non_durable_acks={};required={};crash_durable={crash};interim={interim}",
            committed.durable_acks, committed.non_durable_acks, committed.required
        )
    }
}

impl std::fmt::Display for CommitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::PlacementUnsatisfiable => f.write_str("placement_unsatisfiable"),
            Self::ContainerNotCommitted => f.write_str("container_not_committed"),
            Self::ContainerNotFound => f.write_str("container_not_found"),
            Self::CommitRequiresAsync => f.write_str("commit_requires_async"),
            Self::QuorumUnsatisfiable {
                required,
                eligible_durable,
                eligible_memory,
            } => write!(
                f,
                "quorum_unsatisfiable{{required:{required},eligible_durable:{eligible_durable},\
                 eligible_memory:{eligible_memory}}}"
            ),
            Self::QuorumMiss {
                level,
                required,
                durable_acks,
                misses,
                ..
            } => write!(
                f,
                "quorum_miss{{level:{},required:{required},durable_acks:{durable_acks},misses:[{}]}}",
                level_label(*level),
                misses
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(",")
            ),
            Self::PlacementGenerationChanged => f.write_str("placement_generation_changed"),
            Self::IdempotencyConflict => f.write_str("idempotency_conflict"),
            Self::ExpectedVersionMismatch { .. } => f.write_str("expected_version_mismatch"),
            Self::NotLeader { holder, term } => {
                write!(f, "not_leader{{holder:{holder},term:{term}}}")
            }
            Self::Storage(msg) => write!(f, "storage:{msg}"),
        }
    }
}

impl std::error::Error for CommitError {}

/// The only production acknowledgement path for a persistent or hybrid write.
///
/// Object-safe on purpose: the node stores it as `Arc<dyn CommitService>`, with
/// no associated type and no generic method, so a handler links the trait and
/// not the implementation.
#[async_trait]
pub trait CommitService: Send + Sync {
    /// Commit one mutation. The returned counts are the whole truth a handler
    /// may report.
    async fn commit(&self, req: CommitRequest) -> Result<Committed, CommitError>;

    /// A point read. `level: None` means the product read default.
    async fn read_point(&self, req: ReadRequest) -> Result<ReadResult, CommitError>;

    /// The committed replica view for a container. Derived, never cached across
    /// a generation change.
    async fn replica_view(
        &self,
        namespace: &str,
        container: &str,
    ) -> Result<ReplicaView, CommitError>;

    /// Commit a container definition plus its generation-1 replica list as one
    /// cluster operation.
    async fn create_container(
        &self,
        def: ContainerDefinitionRecord,
    ) -> Result<ContainerId, CommitError>;

    /// Commit a container drop.
    async fn drop_container(&self, namespace: &str, container: &str) -> Result<(), CommitError>;

    /// Every non-tombstone row visible at quorum for rename/repair inventory (`030` T137).
    async fn inventory_rows(
        &self,
        namespace: &str,
        container: &str,
    ) -> Result<Vec<(Vec<u8>, Vec<u8>)>, CommitError> {
        let _ = (namespace, container);
        Err(CommitError::ContainerNotCommitted)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use spacestorage_clocks::HlcStamp;
    use std::sync::Arc;

    fn stamp() -> HlcStamp {
        HlcStamp {
            domain_id: "lab".into(),
            physical_micros: 1_700_000_000_000_000,
            logical: 0,
            node_id: Uuid::from_u128(7),
        }
    }

    fn token() -> IdempotencyToken {
        IdempotencyToken::from_bytes([9; 16])
    }

    #[test]
    fn commit_request_round_trips_through_serde() {
        let req = CommitRequest {
            namespace: "demo".into(),
            container: "kv".into(),
            key: b"k".to_vec(),
            mutation: Mutation::Put(b"encoded".to_vec()),
            level: Some(QuorumLevel::Two),
            idempotency: Some(token()),
            expected: Some(ExpectedVersion::Exact {
                op_id: Uuid::from_u128(3),
                hlc: stamp(),
            }),
            leadership: Some(KeyLeaseTerm {
                holder: Uuid::from_u128(4),
                term: 2,
            }),
        };
        let json = serde_json::to_string(&req).expect("serialize");
        let back: CommitRequest = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(back, req);
        // The contract's absent fields stay absent at the top level: no `op_id`,
        // HLC, tombstone, storage mode, domain or placement generation. (`op_id`
        // appears only inside the client-supplied `expected` compare.)
        let object = serde_json::to_value(&req)
            .expect("value")
            .as_object()
            .expect("request object")
            .keys()
            .cloned()
            .collect::<Vec<_>>();
        for absent in [
            "op_id",
            "hlc",
            "tombstone",
            "storage_mode",
            "quorum_domain",
            "placement_generation",
        ] {
            assert!(
                !object.contains(&absent.to_owned()),
                "CommitRequest must not carry {absent}"
            );
        }
    }

    #[test]
    fn commit_request_defaults_every_optional_field_when_absent() {
        let req = CommitRequest {
            namespace: "demo".into(),
            container: "kv".into(),
            key: b"k".to_vec(),
            mutation: Mutation::Delete,
            level: None,
            idempotency: None,
            expected: None,
            leadership: None,
        };
        let json = serde_json::to_string(&req).expect("serialize");
        assert!(!json.contains("level"));
        assert!(!json.contains("idempotency"));
        assert!(!json.contains("expected"));
        assert!(!json.contains("leadership"));
        let back: CommitRequest = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(back, req);
    }

    #[test]
    fn committed_round_trips_through_serde() {
        let committed = Committed {
            container_id: Uuid::from_u128(1),
            key: b"k".to_vec(),
            version: CommittedVersion {
                op_id: Uuid::from_u128(2),
                hlc: stamp(),
                tombstone: false,
                token: Some(token()),
            },
            durable_acks: 2,
            required: 2,
            non_durable_acks: 0,
            applied_level: QuorumLevel::Two,
            crash_durable: true,
            interim: Interim::LwwInterim,
            idempotent_replay: false,
            attempts: 1,
        };
        let json = serde_json::to_string(&committed).expect("serialize");
        let back: Committed = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(back, committed);
    }

    #[test]
    fn read_types_round_trip_through_serde() {
        let req = ReadRequest {
            namespace: "demo".into(),
            container: "kv".into(),
            key: b"k".to_vec(),
            level: None,
        };
        let json = serde_json::to_string(&req).expect("serialize");
        let back: ReadRequest = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(back, req);

        let result = ReadResult {
            container_id: Uuid::from_u128(1),
            key: b"k".to_vec(),
            value: Some(b"encoded".to_vec()),
            version: None,
            tombstone: false,
            durable_acks: 1,
            required: 1,
            non_durable_acks: 0,
            applied_level: QuorumLevel::One,
            crash_durable: true,
        };
        let json = serde_json::to_string(&result).expect("serialize");
        let back: ReadResult = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(back, result);
    }

    #[test]
    fn every_commit_error_display_string_is_stable() {
        let cases: Vec<(CommitError, &str)> = vec![
            (
                CommitError::PlacementUnsatisfiable,
                "placement_unsatisfiable",
            ),
            (
                CommitError::ContainerNotCommitted,
                "container_not_committed",
            ),
            (CommitError::ContainerNotFound, "container_not_found"),
            (CommitError::CommitRequiresAsync, "commit_requires_async"),
            (
                CommitError::QuorumUnsatisfiable {
                    required: 2,
                    eligible_durable: 1,
                    eligible_memory: 0,
                },
                "quorum_unsatisfiable{required:2,eligible_durable:1,eligible_memory:0}",
            ),
            (
                CommitError::QuorumMiss {
                    level: QuorumLevel::Two,
                    required: 2,
                    durable_acks: 1,
                    non_durable_acks: 0,
                    misses: vec![Uuid::from_u128(5)],
                    attempts: 2,
                },
                "quorum_miss{level:two,required:2,durable_acks:1,misses:[00000000-0000-0000-0000-000000000005]}",
            ),
            (
                CommitError::PlacementGenerationChanged,
                "placement_generation_changed",
            ),
            (CommitError::IdempotencyConflict, "idempotency_conflict"),
            (
                CommitError::ExpectedVersionMismatch {
                    expected: ExpectedVersion::Absent,
                    actual: None,
                },
                "expected_version_mismatch",
            ),
            (
                CommitError::NotLeader {
                    holder: Uuid::from_u128(8),
                    term: 3,
                },
                "not_leader{holder:00000000-0000-0000-0000-000000000008,term:3}",
            ),
            (
                CommitError::Storage("fsync failed".into()),
                "storage:fsync failed",
            ),
        ];
        assert_eq!(cases.len(), 11, "CommitError has exactly eleven variants");
        for (error, expected) in cases {
            assert_eq!(error.to_string(), expected, "stable Display string");
        }
    }

    #[test]
    fn level_labels_are_the_reporting_vocabulary() {
        assert_eq!(level_label(QuorumLevel::One), "one");
        assert_eq!(level_label(QuorumLevel::LocalOne), "local_one");
        assert_eq!(level_label(QuorumLevel::Two), "two");
        assert_eq!(level_label(QuorumLevel::Quorum), "quorum");
        assert_eq!(level_label(QuorumLevel::All), "all");
        assert_eq!(level_label(QuorumLevel::Acks(4)), "acks(4)");
    }

    /// FR-020's mountability proof: the trait object is bindable with no
    /// associated type and no generic method. The stub names no engine.
    struct StubService;

    #[async_trait]
    impl CommitService for StubService {
        async fn commit(&self, _req: CommitRequest) -> Result<Committed, CommitError> {
            Err(CommitError::ContainerNotFound)
        }

        async fn read_point(&self, _req: ReadRequest) -> Result<ReadResult, CommitError> {
            Err(CommitError::ContainerNotFound)
        }

        async fn replica_view(
            &self,
            _namespace: &str,
            _container: &str,
        ) -> Result<ReplicaView, CommitError> {
            Err(CommitError::ContainerNotFound)
        }

        async fn create_container(
            &self,
            _def: ContainerDefinitionRecord,
        ) -> Result<ContainerId, CommitError> {
            Err(CommitError::ContainerNotFound)
        }

        async fn drop_container(
            &self,
            _namespace: &str,
            _container: &str,
        ) -> Result<(), CommitError> {
            Err(CommitError::ContainerNotFound)
        }
    }

    #[tokio::test]
    async fn the_commit_service_is_object_safe() {
        let service: Arc<dyn CommitService> = Arc::new(StubService);
        let err = service
            .commit(CommitRequest {
                namespace: "demo".into(),
                container: "kv".into(),
                key: b"k".to_vec(),
                mutation: Mutation::Delete,
                level: None,
                idempotency: None,
                expected: None,
                leadership: None,
            })
            .await
            .expect_err("the stub resolves no container");
        assert_eq!(err.to_string(), "container_not_found");
        let _: &(dyn CommitService + Send + Sync) = service.as_ref();
    }
}
