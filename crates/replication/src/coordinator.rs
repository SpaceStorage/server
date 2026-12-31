//! Leaderless durable quorum. The caller pins the replica list and placement
//! generation before the first dial. This type does not run inside the sync
//! catalog hook.

use crate::apply::VersionedValue;
use crate::record::ReplicationFrame;
use serde::{Deserialize, Serialize};
use spacestorage_clocks::HlcStamp;
use spacestorage_internode::{decode_frame, encode_frame, registry};
use spacestorage_placement::QuorumLevel;
use spacestorage_types::StorageModeChoice;
use std::cmp::Ordering;
use std::future::Future;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use uuid::Uuid;

/// One replica the coordinator may contact. `local` is applied in-process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplicaTarget {
    pub node_id: String,
    pub address: String,
    pub local: bool,
    /// Admitted member (pending joins are not targets).
    pub admitted: bool,
    pub domain: String,
    /// In the replica list pinned at the start of this write.
    pub pinned: bool,
    /// Persistent or hybrid. Memory never counts toward a persistent quorum.
    pub durable_eligible: bool,
}

/// Ack returned by a local apply or a replication-port dial.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplicaAck {
    pub ok: bool,
    pub durable: bool,
    pub outcome: String,
    #[serde(default)]
    pub error: Option<String>,
    pub found: bool,
    pub op_id: Option<Uuid>,
    pub hlc: Option<HlcStamp>,
    pub tombstone: bool,
    #[serde(default)]
    pub value: Vec<u8>,
    #[serde(default)]
    pub node_id: String,
    pub storage_mode: Option<StorageModeChoice>,
    pub domain: Option<String>,
    pub placement_generation: Option<u64>,
    pub container_id: Option<Uuid>,
    pub key: Option<Vec<u8>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idempotency: Option<spacestorage_types::IdempotencyToken>,
}

impl ReplicaAck {
    pub fn conflict(node_id: impl Into<String>) -> Self {
        Self {
            ok: false,
            durable: false,
            outcome: "conflict".into(),
            error: Some("op_id_conflict".into()),
            found: false,
            op_id: None,
            hlc: None,
            tombstone: false,
            value: Vec::new(),
            node_id: node_id.into(),
            storage_mode: None,
            domain: None,
            placement_generation: None,
            container_id: None,
            key: None,
            idempotency: None,
        }
    }

    /// Stable replication-apply refusal (`031` safety-fences contract).
    pub fn named_conflict(error: impl Into<String>) -> Self {
        Self {
            ok: false,
            durable: false,
            outcome: "conflict".into(),
            error: Some(error.into()),
            found: false,
            op_id: None,
            hlc: None,
            tombstone: false,
            value: Vec::new(),
            node_id: String::new(),
            storage_mode: None,
            domain: None,
            placement_generation: None,
            container_id: None,
            key: None,
            idempotency: None,
        }
    }

    pub fn is_generation_changed(&self) -> bool {
        self.error.as_deref() == Some("placement_generation_changed")
    }

    pub fn is_conflict(&self) -> bool {
        self.outcome == "conflict"
            || self.error.as_deref() == Some("op_id_conflict")
            || self.error.as_deref() == Some("expected_version_mismatch")
            || (!self.ok && matches!(self.outcome.as_str(), "conflict" | "rejected"))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteReport {
    pub durable_acks: u32,
    /// Acknowledgements that succeeded but did not meet a durability contract
    /// (a memory replica). Never summed into `durable_acks` (`030` FR-017).
    pub non_durable_acks: u32,
    pub required: u32,
    pub attempts: u32,
}

/// A write result: the counted report plus the version this coordinator applied
/// on its own replica.
///
/// `applied` exists because `030`'s commit path projects the committed version
/// into the catalog after the quorum returns; the report alone cannot say what
/// was written. It is `None` when the local replica was not contacted (a
/// non-local coordinator) or returned no version. [`WriteReport`] is unchanged
/// in meaning, so a `029` caller that only reads the report keeps working.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteOutcome {
    pub report: WriteReport,
    pub applied: Option<VersionedValue>,
}

impl WriteOutcome {
    pub fn report(&self) -> &WriteReport {
        &self.report
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadReport {
    pub value: Option<Vec<u8>>,
    pub tombstone: bool,
    pub acks: u32,
    pub required: u32,
    pub attempts: u32,
    pub repairs: u32,
    /// Winner record resent to stale replicas. `None` when every reply missed.
    pub winner_op_id: Option<Uuid>,
    pub winner_hlc: Option<HlcStamp>,
    pub winner_token: Option<spacestorage_types::IdempotencyToken>,
    /// Put/Delete frame for the quorum winner (same payload used for repair dials).
    pub winner_frame: Option<ReplicationFrame>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QuorumError {
    /// Eligible durable replicas cannot meet the level. The level is not lowered.
    Unsatisfiable {
        required: u32,
        eligible: u32,
    },
    /// Two attempts (the original plus one retry of the same op) both missed.
    Miss {
        required: u32,
        durable_acks: u32,
        /// Acks that arrived without a durability contract (`030` FR-017).
        non_durable_acks: u32,
        /// Node ids that did not give the durable ack the level required.
        misses: Vec<String>,
        attempts: u32,
    },
    Conflict,
    /// Pinned placement generation no longer matches the applied cluster row.
    GenerationChanged,
    Failed(String),
}

impl std::fmt::Display for QuorumError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unsatisfiable { required, eligible } => {
                write!(
                    f,
                    "quorum_unsatisfiable required={required} eligible={eligible}"
                )
            }
            Self::Miss {
                required,
                durable_acks,
                attempts,
                ..
            } => write!(
                f,
                "quorum_miss required={required} durable_acks={durable_acks} attempts={attempts}"
            ),
            Self::Conflict => write!(f, "op_id_conflict"),
            Self::GenerationChanged => write!(f, "placement_generation_changed"),
            Self::Failed(msg) => write!(f, "{msg}"),
        }
    }
}

pub struct QuorumCoordinator {
    pub timeout: Duration,
    pub secret: Vec<u8>,
}

impl QuorumCoordinator {
    pub fn new(timeout: Duration, secret: Vec<u8>) -> Self {
        Self { timeout, secret }
    }

    pub async fn write<L, LF>(
        &self,
        frame: &ReplicationFrame,
        replicas: &[ReplicaTarget],
        level: QuorumLevel,
        source_domain: &str,
        local_apply: L,
    ) -> Result<WriteReport, QuorumError>
    where
        L: Fn(ReplicationFrame) -> LF,
        LF: Future<Output = Result<ReplicaAck, String>>,
    {
        let secret = self.secret.clone();
        let timeout = self.timeout;
        coordinate_write(
            timeout,
            frame,
            replicas,
            level,
            None,
            source_domain,
            local_apply,
            move |target, frame| {
                let secret = secret.clone();
                async move { dial_replica(&target.address, &secret, &frame, timeout).await }
            },
        )
        .await
        .map(|outcome| outcome.report)
    }
}

pub fn eligible_replicas<'a>(
    replicas: &'a [ReplicaTarget],
    source_domain: &str,
) -> Vec<&'a ReplicaTarget> {
    replicas
        .iter()
        .filter(|r| r.admitted && r.pinned && r.domain == source_domain)
        .collect()
}

/// Write quorum. `local_apply` / `dial` are invoked at most twice with the same frame.
/// Re-read the applied generation before dialing and before returning success.
pub async fn coordinate_write_pinned<G, L, LF, D, DF>(
    timeout: Duration,
    frame: &ReplicationFrame,
    replicas: &[ReplicaTarget],
    level: QuorumLevel,
    required: u32,
    source_domain: &str,
    pinned_generation: u64,
    mut read_applied_generation: G,
    local_apply: L,
    dial: D,
) -> Result<WriteOutcome, QuorumError>
where
    G: FnMut() -> u64,
    L: Fn(ReplicationFrame) -> LF,
    LF: Future<Output = Result<ReplicaAck, String>>,
    D: Fn(ReplicaTarget, ReplicationFrame) -> DF,
    DF: Future<Output = Result<ReplicaAck, String>>,
{
    if read_applied_generation() != pinned_generation {
        return Err(QuorumError::GenerationChanged);
    }
    let outcome = coordinate_write(
        timeout,
        frame,
        replicas,
        level,
        Some(required),
        source_domain,
        local_apply,
        dial,
    )
    .await?;
    if read_applied_generation() != pinned_generation {
        return Err(QuorumError::GenerationChanged);
    }
    Ok(outcome)
}

pub async fn coordinate_write<L, LF, D, DF>(
    timeout: Duration,
    frame: &ReplicationFrame,
    replicas: &[ReplicaTarget],
    level: QuorumLevel,
    pinned_required: Option<u32>,
    source_domain: &str,
    local_apply: L,
    dial: D,
) -> Result<WriteOutcome, QuorumError>
where
    L: Fn(ReplicationFrame) -> LF,
    LF: Future<Output = Result<ReplicaAck, String>>,
    D: Fn(ReplicaTarget, ReplicationFrame) -> DF,
    DF: Future<Output = Result<ReplicaAck, String>>,
{
    let eligible = owned_eligible(replicas, source_domain);
    let live = eligible.len() as u32;
    let durable_live = eligible.iter().filter(|r| r.durable_eligible).count() as u32;
    // Full pinned denominator regardless of `admitted`: a missing/unavailable
    // pin counts as unavailable but never leaves the denominator (INV-003).
    let pinned_total = replicas
        .iter()
        .filter(|r| r.pinned && r.domain == source_domain)
        .count() as u32;
    let durable_pinned = replicas
        .iter()
        .filter(|r| r.pinned && r.domain == source_domain && r.durable_eligible)
        .count() as u32;
    let memory = is_memory_frame(frame);
    let conditional = frame_has_expected_compare(frame);
    // A compare must be unanimous on every durable pin (`030` FR-009).
    let required = if conditional && !memory {
        durable_pinned
    } else if let Some(required) = pinned_required {
        required
    } else {
        level.required_acks(pinned_total)
    };
    if required == 0 || live < required || (!memory && durable_live < required) {
        return Err(QuorumError::Unsatisfiable {
            required,
            eligible: if memory { live } else { durable_live },
        });
    }

    let mut last: Option<(u32, u32, Vec<String>)> = None;
    for attempt in 1u32..=2 {
        match attempt_write(
            timeout,
            frame,
            &eligible,
            required,
            memory,
            &local_apply,
            &dial,
        )
        .await?
        {
            Attempt::Conflict => return Err(QuorumError::Conflict),
            Attempt::Acks {
                durable,
                non_durable,
                misses: _,
                applied,
            } if if memory {
                durable.saturating_add(non_durable) >= required
            } else {
                durable >= required
            } =>
            {
                return Ok(WriteOutcome {
                    report: WriteReport {
                        durable_acks: durable,
                        non_durable_acks: non_durable,
                        required,
                        attempts: attempt,
                    },
                    applied,
                });
            }
            Attempt::Acks {
                durable,
                non_durable,
                misses,
                ..
            } => last = Some((durable, non_durable, misses)),
        }
    }
    let (durable_acks, non_durable_acks, misses) = last.unwrap_or_default();
    Err(QuorumError::Miss {
        required,
        durable_acks,
        non_durable_acks,
        misses,
        attempts: 2,
    })
}

enum Attempt {
    Acks {
        durable: u32,
        non_durable: u32,
        /// Eligible replicas that did not give the acknowledgement the level
        /// required: a failed ack, or a persistent level's non-durable ack.
        misses: Vec<String>,
        /// What this coordinator applied locally, if it contacted itself.
        applied: Option<VersionedValue>,
    },
    Conflict,
}

/// A memory container's frame: its level counts every ok ack over its pins as
/// a non-durable acknowledgement (`030` FR-017).
fn is_memory_frame(frame: &ReplicationFrame) -> bool {
    matches!(
        frame,
        ReplicationFrame::Put {
            storage_mode: StorageModeChoice::Memory,
            ..
        } | ReplicationFrame::Delete {
            storage_mode: StorageModeChoice::Memory,
            ..
        }
    )
}

/// Conditional writes compare on every replica; stop early only after the full pin.
fn frame_has_expected_compare(frame: &ReplicationFrame) -> bool {
    matches!(
        frame,
        ReplicationFrame::Put { expected: Some(_), .. }
            | ReplicationFrame::Delete { expected: Some(_), .. }
    )
}

async fn attempt_write<L, LF, D, DF>(
    timeout: Duration,
    frame: &ReplicationFrame,
    eligible: &[ReplicaTarget],
    required: u32,
    memory: bool,
    local_apply: &L,
    dial: &D,
) -> Result<Attempt, QuorumError>
where
    L: Fn(ReplicationFrame) -> LF,
    LF: Future<Output = Result<ReplicaAck, String>>,
    D: Fn(ReplicaTarget, ReplicationFrame) -> DF,
    DF: Future<Output = Result<ReplicaAck, String>>,
{
    let mut ordered = eligible.to_vec();
    let conditional = frame_has_expected_compare(frame);
    // Compare-and-swap dials every remote pin before the coordinator's local
    // replica so two coordinators cannot each win only at home (`030` T104).
    if conditional {
        ordered.sort_by(|a, b| a.local.cmp(&b.local).then(a.node_id.cmp(&b.node_id)));
    } else {
        ordered.sort_by(|a, b| b.local.cmp(&a.local).then(a.node_id.cmp(&b.node_id)));
    }
    let mut durable = 0u32;
    let mut non_durable = 0u32;
    let mut misses: Vec<String> = Vec::new();
    let mut applied: Option<VersionedValue> = None;
    for target in ordered {
        // Quorum is already met; do not keep dialing unless a compare must reach
        // every pin (`030` FR-009 two-coordinator LWT race).
        let met = if memory {
            durable.saturating_add(non_durable) >= required
        } else {
            durable >= required
        };
        if met && !target.local && !conditional {
            break;
        }
        let ack = contact(timeout, frame, &target, local_apply, dial).await?;
        if ack.is_generation_changed() {
            return Err(QuorumError::GenerationChanged);
        }
        if ack.is_conflict() {
            return Ok(Attempt::Conflict);
        }
        if conditional && ack.ok {
            let want = frame.record().map(|record| record.op_id());
            let applied_this_op = ack.outcome == "applied" && ack.op_id == want;
            if !applied_this_op {
                return Ok(Attempt::Conflict);
            }
        }
        if memory {
            // Memory acknowledgements never satisfy a durable count; every ok
            // ack is counted as non-durable and a failed ack is a miss.
            if ack.ok {
                non_durable = non_durable.saturating_add(1);
            } else {
                misses.push(target.node_id.clone());
            }
        } else if ack.ok && ack.durable && target.durable_eligible {
            durable = durable.saturating_add(1);
        } else {
            // An ack that arrived without a durability contract is counted, but
            // never as a durable one (`030` FR-017), and its replica is named a
            // miss.
            if ack.ok {
                non_durable = non_durable.saturating_add(1);
            }
            misses.push(target.node_id.clone());
        }
        if target.local && applied.is_none() {
            applied = ack_version(&ack);
        }
    }
    Ok(Attempt::Acks {
        durable,
        non_durable,
        misses,
        applied,
    })
}

/// The version an ack reports, as the version log stores it. `None` when the
/// replica returned no version (not found, a timeout, or a read ack).
fn ack_version(ack: &ReplicaAck) -> Option<VersionedValue> {
    if !ack.found || !ack.ok {
        return None;
    }
    Some(VersionedValue {
        op_id: ack.op_id?,
        container_id: ack.container_id?,
        key: ack.key.clone()?,
        value: ack.value.clone(),
        tombstone: ack.tombstone,
        hlc: ack.hlc.clone()?,
        storage_mode: ack.storage_mode?,
        domain: ack.domain.clone()?,
        placement_generation: ack.placement_generation?,
        idempotency: ack.idempotency,
    })
}

async fn contact<L, LF, D, DF>(
    timeout: Duration,
    frame: &ReplicationFrame,
    target: &ReplicaTarget,
    local_apply: &L,
    dial: &D,
) -> Result<ReplicaAck, QuorumError>
where
    L: Fn(ReplicationFrame) -> LF,
    LF: Future<Output = Result<ReplicaAck, String>>,
    D: Fn(ReplicaTarget, ReplicationFrame) -> DF,
    DF: Future<Output = Result<ReplicaAck, String>>,
{
    let frame = frame.clone();
    let target = target.clone();
    let pending = async {
        if target.local {
            local_apply(frame).await
        } else {
            dial(target, frame).await
        }
    };
    match tokio::time::timeout(timeout, pending).await {
        Ok(Ok(ack)) => Ok(ack),
        Ok(Err(err)) => Ok(ReplicaAck {
            ok: false,
            durable: false,
            outcome: "error".into(),
            error: Some(err),
            found: false,
            op_id: None,
            hlc: None,
            tombstone: false,
            value: Vec::new(),
            node_id: String::new(),
            storage_mode: None,
            domain: None,
            placement_generation: None,
            container_id: None,
            key: None,
            idempotency: None,
        }),
        Err(_) => Ok(ReplicaAck {
            ok: false,
            durable: false,
            outcome: "timeout".into(),
            error: Some("timeout".into()),
            found: false,
            op_id: None,
            hlc: None,
            tombstone: false,
            value: Vec::new(),
            node_id: String::new(),
            storage_mode: None,
            domain: None,
            placement_generation: None,
            container_id: None,
            key: None,
            idempotency: None,
        }),
    }
}

/// Read ONE contacts one replica. Read QUORUM waits for a majority and keeps the
/// greatest version. Stale contacted replicas are repaired with that version's
/// `op_id` and HLC — no new tick.
pub async fn coordinate_read_pinned<G, L, LF, D, DF>(
    timeout: Duration,
    frame: &ReplicationFrame,
    replicas: &[ReplicaTarget],
    level: QuorumLevel,
    required: u32,
    source_domain: &str,
    pinned_generation: u64,
    mut read_applied_generation: G,
    local_apply: L,
    dial: D,
) -> Result<ReadReport, QuorumError>
where
    G: FnMut() -> u64,
    L: Fn(ReplicationFrame) -> LF,
    LF: Future<Output = Result<ReplicaAck, String>>,
    D: Fn(ReplicaTarget, ReplicationFrame) -> DF,
    DF: Future<Output = Result<ReplicaAck, String>>,
{
    if read_applied_generation() != pinned_generation {
        return Err(QuorumError::GenerationChanged);
    }
    let report = coordinate_read(
        timeout,
        frame,
        replicas,
        level,
        Some(required),
        source_domain,
        local_apply,
        dial,
    )
    .await?;
    if read_applied_generation() != pinned_generation {
        return Err(QuorumError::GenerationChanged);
    }
    Ok(report)
}

pub async fn coordinate_read<L, LF, D, DF>(
    timeout: Duration,
    frame: &ReplicationFrame,
    replicas: &[ReplicaTarget],
    level: QuorumLevel,
    pinned_required: Option<u32>,
    source_domain: &str,
    local_apply: L,
    dial: D,
) -> Result<ReadReport, QuorumError>
where
    L: Fn(ReplicationFrame) -> LF,
    LF: Future<Output = Result<ReplicaAck, String>>,
    D: Fn(ReplicaTarget, ReplicationFrame) -> DF,
    DF: Future<Output = Result<ReplicaAck, String>>,
{
    let eligible = owned_eligible(replicas, source_domain);
    let live = eligible.len() as u32;
    let pinned_total = replicas
        .iter()
        .filter(|r| r.pinned && r.domain == source_domain)
        .count() as u32;
    let required = pinned_required.unwrap_or_else(|| level.required_acks(pinned_total));
    if required == 0 || live < required {
        return Err(QuorumError::Unsatisfiable {
            required,
            eligible: live,
        });
    }

    let contact_all = !matches!(level, QuorumLevel::One | QuorumLevel::LocalOne);
    let mut last = Vec::new();
    for attempt in 1u32..=2 {
        let acks =
            attempt_read(timeout, frame, &eligible, contact_all, &local_apply, &dial).await?;
        let ok = acks.iter().filter(|(_, ack)| ack.ok).count() as u32;
        if ok >= required {
            return finish_read(timeout, &acks, required, attempt, &local_apply, &dial).await;
        }
        last = acks;
    }
    let ok = last.iter().filter(|(_, ack)| ack.ok).count() as u32;
    let non_durable_acks = last
        .iter()
        .filter(|(_, ack)| ack.ok && !ack.durable)
        .count() as u32;
    let misses = last
        .iter()
        .filter(|(_, ack)| !ack.ok)
        .map(|(target, _)| target.node_id.clone())
        .collect();
    Err(QuorumError::Miss {
        required,
        durable_acks: ok,
        non_durable_acks,
        misses,
        attempts: 2,
    })
}

async fn attempt_read<L, LF, D, DF>(
    timeout: Duration,
    frame: &ReplicationFrame,
    eligible: &[ReplicaTarget],
    contact_all: bool,
    local_apply: &L,
    dial: &D,
) -> Result<Vec<(ReplicaTarget, ReplicaAck)>, QuorumError>
where
    L: Fn(ReplicationFrame) -> LF,
    LF: Future<Output = Result<ReplicaAck, String>>,
    D: Fn(ReplicaTarget, ReplicationFrame) -> DF,
    DF: Future<Output = Result<ReplicaAck, String>>,
{
    let mut ordered = eligible.to_vec();
    ordered.sort_by(|a, b| b.local.cmp(&a.local).then(a.node_id.cmp(&b.node_id)));
    // ONE returns the first successful replica. QUORUM contacts the pinned set
    // and then keeps the greatest version among the replies.
    let mut out = Vec::new();
    for target in ordered {
        let ack = contact(timeout, frame, &target, local_apply, dial).await?;
        let ok = ack.ok;
        out.push((target, ack));
        if !contact_all && ok {
            break;
        }
    }
    Ok(out)
}

fn ack_rank(ack: &ReplicaAck) -> Option<(u64, u32, Uuid, Uuid)> {
    if !ack.found {
        return None;
    }
    let hlc = ack.hlc.as_ref()?;
    let op = ack.op_id?;
    Some((hlc.physical_micros, hlc.logical, hlc.node_id, op))
}

async fn finish_read<L, LF, D, DF>(
    timeout: Duration,
    acks: &[(ReplicaTarget, ReplicaAck)],
    required: u32,
    attempts: u32,
    local_apply: &L,
    dial: &D,
) -> Result<ReadReport, QuorumError>
where
    L: Fn(ReplicationFrame) -> LF,
    LF: Future<Output = Result<ReplicaAck, String>>,
    D: Fn(ReplicaTarget, ReplicationFrame) -> DF,
    DF: Future<Output = Result<ReplicaAck, String>>,
{
    let ok = acks.iter().filter(|(_, ack)| ack.ok).count() as u32;
    let winner = acks
        .iter()
        .filter(|(_, ack)| ack.ok)
        .max_by(|(_, a), (_, b)| match (ack_rank(a), ack_rank(b)) {
            (None, None) => Ordering::Equal,
            (None, Some(_)) => Ordering::Less,
            (Some(_), None) => Ordering::Greater,
            (Some(a), Some(b)) => a.cmp(&b),
        });
    let Some((_, win)) = winner else {
        return Ok(ReadReport {
            value: None,
            tombstone: false,
            acks: ok,
            required,
            attempts,
            repairs: 0,
            winner_op_id: None,
            winner_hlc: None,
            winner_token: None,
            winner_frame: None,
        });
    };
    if !win.found {
        return Ok(ReadReport {
            value: None,
            tombstone: false,
            acks: ok,
            required,
            attempts,
            repairs: 0,
            winner_op_id: None,
            winner_hlc: None,
            winner_token: None,
            winner_frame: None,
        });
    }
    let repair_frame = winner_frame(win);
    let mut repairs = 0u32;
    if let Some(frame) = repair_frame.clone() {
        let win_rank = ack_rank(win);
        for (target, ack) in acks {
            if target.node_id == win.node_id && !win.node_id.is_empty() {
                continue;
            }
            let stale = match (ack_rank(ack), win_rank) {
                (None, Some(_)) => ack.ok || ack.outcome == "timeout" || !ack.found,
                (Some(have), Some(best)) => have < best,
                _ => false,
            };
            // Repair only replicas we actually reached with a version, plus
            // reached replicas that have no version. Timeouts are not repaired
            // here; the next read will.
            if !ack.ok || !stale {
                continue;
            }
            let repaired = contact(timeout, &frame, target, local_apply, dial).await?;
            if repaired.ok && !repaired.is_conflict() {
                repairs = repairs.saturating_add(1);
            }
        }
    }
    Ok(ReadReport {
        value: if win.tombstone {
            None
        } else {
            Some(win.value.clone())
        },
        tombstone: win.tombstone,
        acks: ok,
        required,
        attempts,
        repairs,
        winner_op_id: win.op_id,
        winner_hlc: win.hlc.clone(),
        winner_token: win.idempotency,
        winner_frame: repair_frame,
    })
}

fn winner_frame(ack: &ReplicaAck) -> Option<ReplicationFrame> {
    let op_id = ack.op_id?;
    let hlc = ack.hlc.clone()?;
    let container_id = ack.container_id?;
    let key = ack.key.clone()?;
    let storage_mode = ack.storage_mode?;
    let domain = ack.domain.clone()?;
    let placement_generation = ack.placement_generation?;
    if ack.tombstone {
        Some(ReplicationFrame::Delete {
            op_id,
            container_id,
            key,
            hlc,
            storage_mode,
            domain,
            placement_generation,
            idempotency: ack.idempotency,
            expected: None,
        })
    } else {
        Some(ReplicationFrame::Put {
            op_id,
            container_id,
            key,
            value: ack.value.clone(),
            hlc,
            storage_mode,
            domain,
            placement_generation,
            idempotency: ack.idempotency,
            expected: None,
        })
    }
}

fn owned_eligible(replicas: &[ReplicaTarget], source_domain: &str) -> Vec<ReplicaTarget> {
    eligible_replicas(replicas, source_domain)
        .into_iter()
        .cloned()
        .collect()
}

/// Dial a replication port: auth frame, then one JSON [`ReplicationFrame`].
pub async fn dial_replica(
    addr: &str,
    secret: &[u8],
    frame: &ReplicationFrame,
    timeout: Duration,
) -> Result<ReplicaAck, String> {
    let addr = addr.trim();
    if addr.is_empty() || addr.starts_with("inproc://") {
        return Err(format!("not a tcp replication addr: {addr}"));
    }
    let payload = serde_json::to_vec(frame).map_err(|e| e.to_string())?;
    let mut stream =
        spacestorage_internode::connect::connect_peer(addr, timeout).await?;
    write_framed(&mut stream, 0, secret, timeout).await?;
    let auth = read_framed(&mut stream, timeout).await?;
    if auth.0 != registry::MSG_ACK {
        return Err(format!("auth msg {}", auth.0));
    }
    write_framed(&mut stream, registry::MSG_FANOUT_WRITE, &payload, timeout).await?;
    let (msg, body) = read_framed(&mut stream, timeout).await?;
    if msg != registry::MSG_ACK {
        return Err(format!("ack msg {msg}"));
    }
    serde_json::from_slice(&body).map_err(|e| e.to_string())
}

/// Same transport as [`dial_replica`], returning the raw ACK JSON body.
pub async fn dial_replica_raw(
    addr: &str,
    secret: &[u8],
    frame: &ReplicationFrame,
    timeout: Duration,
) -> Result<Vec<u8>, String> {
    let addr = addr.trim();
    if addr.is_empty() || addr.starts_with("inproc://") {
        return Err(format!("not a tcp replication addr: {addr}"));
    }
    let payload = serde_json::to_vec(frame).map_err(|e| e.to_string())?;
    let mut stream =
        spacestorage_internode::connect::connect_peer(addr, timeout).await?;
    write_framed(&mut stream, 0, secret, timeout).await?;
    let auth = read_framed(&mut stream, timeout).await?;
    if auth.0 != registry::MSG_ACK {
        return Err(format!("auth msg {}", auth.0));
    }
    write_framed(&mut stream, registry::MSG_FANOUT_WRITE, &payload, timeout).await?;
    let (msg, body) = read_framed(&mut stream, timeout).await?;
    if msg != registry::MSG_ACK {
        return Err(format!("ack msg {msg}"));
    }
    Ok(body)
}

async fn write_framed(
    stream: &mut dyn spacestorage_internode::connect::AsyncReadWrite,
    msg_type: u16,
    payload: &[u8],
    timeout: Duration,
) -> Result<(), String> {
    let bytes = encode_frame(msg_type, payload);
    tokio::time::timeout(timeout, stream.write_all(&bytes))
        .await
        .map_err(|_| "write_timeout".to_string())?
        .map_err(|e| e.to_string())
}

async fn read_framed(
    stream: &mut dyn spacestorage_internode::connect::AsyncReadWrite,
    timeout: Duration,
) -> Result<(u16, Vec<u8>), String> {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    loop {
        if let Ok((frame, consumed)) = decode_frame(&buf) {
            buf.drain(..consumed);
            return Ok((frame.msg_type, frame.payload));
        }
        let n = tokio::time::timeout(timeout, stream.read(&mut tmp))
            .await
            .map_err(|_| "read_timeout".to_string())?
            .map_err(|e| e.to_string())?;
        if n == 0 {
            return Err("eof".into());
        }
        buf.extend_from_slice(&tmp[..n]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::apply::{ApplyOutcome, VersionedValue, apply_record};
    use crate::record::ReplicationRecord;
    use spacestorage_placement::QuorumLevel;
    use spacestorage_types::StorageModeChoice;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicU32, Ordering as AtomicOrdering};
    use std::sync::{Arc, Mutex};

    fn stamp(physical: u64) -> HlcStamp {
        HlcStamp {
            domain_id: "lab".into(),
            physical_micros: physical,
            logical: 0,
            node_id: Uuid::from_u128(1),
        }
    }

    fn put(op: u128, physical: u64, value: &[u8]) -> ReplicationFrame {
        ReplicationFrame::Put {
            op_id: Uuid::from_u128(op),
            container_id: Uuid::from_u128(9),
            key: b"k".to_vec(),
            value: value.to_vec(),
            hlc: stamp(physical),
            storage_mode: StorageModeChoice::Persistent,
            domain: "lab".into(),
            placement_generation: 3,
            idempotency: None,
            expected: None,
        }
    }

    fn target(id: &str, local: bool, durable: bool) -> ReplicaTarget {
        ReplicaTarget {
            node_id: id.into(),
            address: format!("127.0.0.1:{id}"),
            local,
            admitted: true,
            domain: "lab".into(),
            pinned: true,
            durable_eligible: durable,
        }
    }

    type Store = Arc<Mutex<HashMap<String, VersionedValue>>>;

    fn apply_store(
        store: &Store,
        node: &str,
        record: &ReplicationRecord,
        durable: bool,
    ) -> ReplicaAck {
        let mut guard = store.lock().unwrap();
        let key = format!("{node}:{}", String::from_utf8_lossy(record.key()));
        let stored = guard.get(&key).cloned();
        match apply_record(stored.as_ref(), record).unwrap() {
            ApplyOutcome::Applied(v) => {
                let ack = ack_from(&v, "applied", durable);
                guard.insert(key, v);
                ack
            }
            ApplyOutcome::Duplicate => {
                let v = guard.get(&key).unwrap();
                ack_from(v, "duplicate", durable)
            }
            ApplyOutcome::StaleNoop => {
                let v = guard.get(&key).unwrap();
                ack_from(v, "stale", durable)
            }
            ApplyOutcome::RejectedConflict => ReplicaAck::conflict(node),
            ApplyOutcome::IdempotencyConflict => ReplicaAck::conflict("idempotency_conflict"),
        }
    }

    fn ack_from(v: &VersionedValue, outcome: &str, durable: bool) -> ReplicaAck {
        ReplicaAck {
            ok: true,
            durable,
            outcome: outcome.into(),
            error: None,
            found: true,
            op_id: Some(v.op_id),
            hlc: Some(v.hlc.clone()),
            tombstone: v.tombstone,
            value: v.value.clone(),
            node_id: "stored".into(),
            storage_mode: Some(v.storage_mode),
            domain: Some(v.domain.clone()),
            placement_generation: Some(v.placement_generation),
            container_id: Some(v.container_id),
            key: Some(v.key.clone()),
            idempotency: v.idempotency,
        }
    }

    fn read_store(store: &Store, node: &str, frame: &ReplicationFrame) -> ReplicaAck {
        let ReplicationFrame::Read {
            container_id,
            key,
            domain,
            placement_generation,
        } = frame
        else {
            return ReplicaAck::conflict(node);
        };
        let guard = store.lock().unwrap();
        let map_key = format!("{node}:{}", String::from_utf8_lossy(key));
        match guard.get(&map_key) {
            None => ReplicaAck {
                ok: true,
                durable: true,
                outcome: "read".into(),
                error: None,
                found: false,
                op_id: None,
                hlc: None,
                tombstone: false,
                value: Vec::new(),
                node_id: node.into(),
                storage_mode: Some(StorageModeChoice::Persistent),
                domain: Some(domain.clone()),
                placement_generation: Some(*placement_generation),
                container_id: Some(*container_id),
                key: Some(key.clone()),
                idempotency: None,
            },
            Some(v) => {
                let mut ack = ack_from(v, "read", true);
                ack.node_id = node.into();
                ack
            }
        }
    }

    #[tokio::test]
    async fn write_one_on_single_node_is_local_only() {
        let store = Store::default();
        let dials = Arc::new(AtomicU32::new(0));
        let dials2 = Arc::clone(&dials);
        let store_l = Arc::clone(&store);
        let WriteOutcome { report, .. } = coordinate_write(
            Duration::from_millis(50),
            &put(1, 10, b"v"),
            &[target("local", true, true)],
            QuorumLevel::One,
            None,
            "lab",
            move |frame| {
                let store = Arc::clone(&store_l);
                async move {
                    let record = frame.record().unwrap();
                    Ok(apply_store(&store, "local", &record, true))
                }
            },
            move |_target, _frame| {
                dials2.fetch_add(1, AtomicOrdering::SeqCst);
                async { Err("dialed".into()) }
            },
        )
        .await
        .unwrap();
        assert_eq!(report.durable_acks, 1);
        assert_eq!(report.required, 1);
        assert_eq!(report.attempts, 1);
        assert_eq!(dials.load(AtomicOrdering::SeqCst), 0);
        assert_eq!(store.lock().unwrap().get("local:k").unwrap().value, b"v");
    }

    #[tokio::test]
    async fn timeout_retries_once_with_the_same_op_and_stays_a_miss() {
        let seen = Arc::new(Mutex::new(Vec::<Uuid>::new()));
        let seen2 = Arc::clone(&seen);
        let err = coordinate_write(
            Duration::from_millis(20),
            &put(7, 10, b"v"),
            &[target("local", true, true), target("peer", false, true)],
            QuorumLevel::Two,
            None,
            "lab",
            |_frame| async {
                Ok(ReplicaAck {
                    ok: true,
                    durable: true,
                    outcome: "applied".into(),
                    error: None,
                    found: true,
                    op_id: Some(Uuid::from_u128(7)),
                    hlc: Some(stamp(10)),
                    tombstone: false,
                    value: b"v".to_vec(),
                    node_id: "local".into(),
                    storage_mode: Some(StorageModeChoice::Persistent),
                    domain: Some("lab".into()),
                    placement_generation: Some(3),
                    container_id: Some(Uuid::from_u128(9)),
                    key: Some(b"k".to_vec()),
                    idempotency: None,
                })
            },
            move |_target, frame| {
                let seen = Arc::clone(&seen2);
                async move {
                    if let Some(record) = frame.record() {
                        seen.lock().unwrap().push(record.op_id());
                    }
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    Err("late".into())
                }
            },
        )
        .await
        .unwrap_err();
        match err {
            QuorumError::Miss {
                required,
                durable_acks,
                non_durable_acks,
                misses,
                attempts,
            } => {
                assert_eq!(required, 2);
                assert_eq!(durable_acks, 1);
                assert_eq!(non_durable_acks, 0);
                assert_eq!(misses, vec!["peer".to_string()], "the silent replica is named");
                assert_eq!(attempts, 2);
            }
            other => panic!("{other:?}"),
        }
        let ops = seen.lock().unwrap().clone();
        assert_eq!(ops.len(), 2);
        assert_eq!(ops[0], ops[1]);
        assert_eq!(ops[0], Uuid::from_u128(7));
    }

    #[tokio::test]
    async fn two_is_not_downgraded_when_only_one_replica_is_durable() {
        let err = coordinate_write(
            Duration::from_millis(20),
            &put(1, 10, b"v"),
            &[target("local", true, true), target("mem", false, false)],
            QuorumLevel::Two,
            None,
            "lab",
            |_frame| async { Err("should not apply".into()) },
            |_t, _f| async { Err("should not dial".into()) },
        )
        .await
        .unwrap_err();
        assert!(matches!(
            err,
            QuorumError::Unsatisfiable {
                required: 2,
                eligible: 1
            }
        ));
    }

    #[tokio::test]
    async fn memory_ack_does_not_count_and_quorum_of_three_needs_two_durable() {
        let store = Store::default();
        let store_l = Arc::clone(&store);
        let store_d = Arc::clone(&store);
        let WriteOutcome { report, .. } = coordinate_write(
            Duration::from_millis(50),
            &put(1, 10, b"v"),
            &[
                target("local", true, true),
                target("b", false, true),
                target("mem", false, false),
            ],
            QuorumLevel::Quorum,
            None,
            "lab",
            move |frame| {
                let store = Arc::clone(&store_l);
                async move {
                    let record = frame.record().unwrap();
                    Ok(apply_store(&store, "local", &record, true))
                }
            },
            move |target, frame| {
                let store = Arc::clone(&store_d);
                async move {
                    let record = frame.record().unwrap();
                    let durable = target.durable_eligible;
                    Ok(apply_store(&store, &target.node_id, &record, durable))
                }
            },
        )
        .await
        .unwrap();
        assert_eq!(report.required, 2);
        assert!(report.durable_acks >= 2);
        assert!(store.lock().unwrap().contains_key("local:k"));
        assert!(store.lock().unwrap().contains_key("b:k"));
    }

    #[tokio::test]
    async fn read_quorum_picks_greatest_and_repairs_with_winner_hlc() {
        let store = Store::default();
        {
            let mut guard = store.lock().unwrap();
            let older = put(1, 10, b"old").record().unwrap();
            let newer = put(2, 40, b"new").record().unwrap();
            guard.insert("a:k".into(), VersionedValue::from_record(&older));
            guard.insert("b:k".into(), VersionedValue::from_record(&newer));
        }
        let store_l = Arc::clone(&store);
        let store_d = Arc::clone(&store);
        let read = ReplicationFrame::Read {
            container_id: Uuid::from_u128(9),
            key: b"k".to_vec(),
            domain: "lab".into(),
            placement_generation: 3,
        };
        let report = coordinate_read(
            Duration::from_millis(50),
            &read,
            &[target("a", false, true), target("b", true, true)],
            QuorumLevel::Quorum,
            None,
            "lab",
            move |frame| {
                let store = Arc::clone(&store_l);
                async move {
                    if let Some(record) = frame.record() {
                        Ok(apply_store(&store, "b", &record, true))
                    } else {
                        Ok(read_store(&store, "b", &frame))
                    }
                }
            },
            move |target, frame| {
                let store = Arc::clone(&store_d);
                async move {
                    if let Some(record) = frame.record() {
                        Ok(apply_store(
                            &store,
                            &target.node_id,
                            &record,
                            target.durable_eligible,
                        ))
                    } else {
                        Ok(read_store(&store, &target.node_id, &frame))
                    }
                }
            },
        )
        .await
        .unwrap();
        assert_eq!(report.value.as_deref(), Some(b"new".as_slice()));
        assert_eq!(report.winner_op_id, Some(Uuid::from_u128(2)));
        assert_eq!(report.winner_hlc.unwrap().physical_micros, 40);
        assert!(report.repairs >= 1);
        let guard = store.lock().unwrap();
        assert_eq!(guard.get("a:k").unwrap().value, b"new");
        assert_eq!(guard.get("a:k").unwrap().op_id, Uuid::from_u128(2));
        assert_eq!(guard.get("a:k").unwrap().hlc.physical_micros, 40);
    }

    #[tokio::test]
    async fn read_one_can_return_stale_while_quorum_sees_winner() {
        let store = Store::default();
        {
            let mut guard = store.lock().unwrap();
            let older = put(1, 10, b"old").record().unwrap();
            let newer = put(2, 40, b"new").record().unwrap();
            // C holds only the previous version; A/B hold the write-TWO winner.
            guard.insert("c:k".into(), VersionedValue::from_record(&older));
            guard.insert("a:k".into(), VersionedValue::from_record(&newer));
            guard.insert("b:k".into(), VersionedValue::from_record(&newer));
        }
        let read = ReplicationFrame::Read {
            container_id: Uuid::from_u128(9),
            key: b"k".to_vec(),
            domain: "lab".into(),
            placement_generation: 3,
        };
        let store_one = Arc::clone(&store);
        let one = coordinate_read(
            Duration::from_millis(50),
            &read,
            &[
                target("c", true, true),
                target("a", false, true),
                target("b", false, true),
            ],
            QuorumLevel::One,
            None,
            "lab",
            move |frame| {
                let store = Arc::clone(&store_one);
                async move { Ok(read_store(&store, "c", &frame)) }
            },
            move |_t, _f| async { Err("one must not dial".into()) },
        )
        .await
        .unwrap();
        assert_eq!(
            one.value.as_deref(),
            Some(b"old".as_slice()),
            "ONE prefers the local stale replica"
        );

        let store_q = Arc::clone(&store);
        let store_qd = Arc::clone(&store);
        let quorum = coordinate_read(
            Duration::from_millis(50),
            &read,
            &[
                target("c", true, true),
                target("a", false, true),
                target("b", false, true),
            ],
            QuorumLevel::Quorum,
            None,
            "lab",
            move |frame| {
                let store = Arc::clone(&store_q);
                async move {
                    if let Some(record) = frame.record() {
                        Ok(apply_store(&store, "c", &record, true))
                    } else {
                        Ok(read_store(&store, "c", &frame))
                    }
                }
            },
            move |target, frame| {
                let store = Arc::clone(&store_qd);
                async move {
                    if let Some(record) = frame.record() {
                        Ok(apply_store(
                            &store,
                            &target.node_id,
                            &record,
                            target.durable_eligible,
                        ))
                    } else {
                        Ok(read_store(&store, &target.node_id, &frame))
                    }
                }
            },
        )
        .await
        .unwrap();
        assert_eq!(quorum.value.as_deref(), Some(b"new".as_slice()));
        assert_eq!(quorum.winner_op_id, Some(Uuid::from_u128(2)));
        assert!(quorum.repairs >= 1);
        assert_eq!(store.lock().unwrap().get("c:k").unwrap().value, b"new");
    }

    #[tokio::test]
    async fn follower_domain_is_not_contacted() {
        let dials = Arc::new(AtomicU32::new(0));
        let dials2 = Arc::clone(&dials);
        let mut other = target("other", false, true);
        other.domain = "other".into();
        let WriteOutcome { report, .. } = coordinate_write(
            Duration::from_millis(30),
            &put(1, 5, b"v"),
            &[target("local", true, true), other],
            QuorumLevel::One,
            None,
            "lab",
            |_frame| async {
                Ok(ReplicaAck {
                    ok: true,
                    durable: true,
                    outcome: "applied".into(),
                    error: None,
                    found: true,
                    op_id: Some(Uuid::from_u128(1)),
                    hlc: Some(stamp(5)),
                    tombstone: false,
                    value: b"v".to_vec(),
                    node_id: "local".into(),
                    storage_mode: Some(StorageModeChoice::Persistent),
                    domain: Some("lab".into()),
                    placement_generation: Some(3),
                    container_id: Some(Uuid::from_u128(9)),
                    key: Some(b"k".to_vec()),
                    idempotency: None,
                })
            },
            move |_t, _f| {
                dials2.fetch_add(1, AtomicOrdering::SeqCst);
                async { Err("no".into()) }
            },
        )
        .await
        .unwrap();
        assert_eq!(report.required, 1);
        assert_eq!(dials.load(AtomicOrdering::SeqCst), 0);
    }

    #[test]
    fn generation_changed_display() {
        assert_eq!(
            QuorumError::GenerationChanged.to_string(),
            "placement_generation_changed"
        );
    }

    /// `031` INV-003: pinned `required` must not shrink when `live < pinned_in_domain`.
    #[tokio::test]
    async fn pinned_required_all_does_not_use_live_denominator() {
        let err = coordinate_write(
            Duration::from_millis(30),
            &put(1, 10, b"v"),
            &[target("a", true, true), target("b", true, true)],
            QuorumLevel::All,
            Some(3),
            "lab",
            |_frame| async {
                Ok(ReplicaAck {
                    ok: true,
                    durable: true,
                    outcome: "applied".into(),
                    error: None,
                    found: true,
                    op_id: Some(Uuid::from_u128(1)),
                    hlc: Some(stamp(10)),
                    tombstone: false,
                    value: b"v".to_vec(),
                    node_id: "a".into(),
                    storage_mode: Some(StorageModeChoice::Persistent),
                    domain: Some("lab".into()),
                    placement_generation: Some(3),
                    container_id: Some(Uuid::from_u128(9)),
                    key: Some(b"k".to_vec()),
                    idempotency: None,
                })
            },
            move |_t, _f| async { Err("no dial".into()) },
        )
        .await
        .unwrap_err();
        match err {
            QuorumError::Unsatisfiable { required, .. } => assert_eq!(required, 3),
            other => panic!("expected unsatisfiable with required 3, got {other:?}"),
        }
    }

    /// `031` INV-003: the denominator is every pinned replica in the source
    /// domain even when a pin is not admitted (missing member / killed). An
    /// `ALL` write over three pins with only two admitted is unsatisfiable with
    /// `required = 3`, not `required = 2`.
    #[tokio::test]
    async fn non_admitted_pin_stays_in_denominator_without_pinned_required() {
        let mut dead = target("c", false, true);
        dead.admitted = false;
        let err = coordinate_write(
            Duration::from_millis(30),
            &put(1, 10, b"v"),
            &[target("a", true, true), target("b", true, true), dead],
            QuorumLevel::All,
            None,
            "lab",
            |_frame| async { Err("local must not be dialed".into()) },
            move |_t, _f| async { Err("no dial".into()) },
        )
        .await
        .unwrap_err();
        match err {
            QuorumError::Unsatisfiable { required, eligible } => {
                assert_eq!(required, 3, "ALL denominator must be full pin");
                assert_eq!(eligible, 2, "only admitted pins are live");
            }
            other => panic!("expected unsatisfiable required 3, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn coordinate_write_pinned_rereads_generation() {
        use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
        let store = Store::default();
        let generation = Arc::new(AtomicU64::new(3));
        let gen_before = Arc::clone(&generation);
        let gen_after = Arc::clone(&generation);
        let store_l = Arc::clone(&store);
        let WriteOutcome { report, .. } = coordinate_write_pinned(
            Duration::from_millis(50),
            &put(1, 10, b"v"),
            &[target("local", true, true)],
            QuorumLevel::One,
            1,
            "lab",
            3,
            move || gen_before.load(AtomicOrdering::SeqCst),
            move |frame| {
                let store = Arc::clone(&store_l);
                async move {
                    let record = frame.record().unwrap();
                    Ok(apply_store(&store, "local", &record, true))
                }
            },
            move |_t, _f| async { Err("no dial".into()) },
        )
        .await
        .unwrap();
        assert_eq!(report.durable_acks, 1);
        gen_after.store(4, AtomicOrdering::SeqCst);
        let gen_check = Arc::clone(&generation);
        let store_l = Arc::clone(&store);
        let err = coordinate_write_pinned(
            Duration::from_millis(50),
            &put(2, 11, b"v2"),
            &[target("local", true, true)],
            QuorumLevel::One,
            1,
            "lab",
            3,
            move || gen_check.load(AtomicOrdering::SeqCst),
            move |frame| {
                let store = Arc::clone(&store_l);
                async move {
                    let record = frame.record().unwrap();
                    Ok(apply_store(&store, "local", &record, true))
                }
            },
            move |_t, _f| async { Err("no dial".into()) },
        )
        .await
        .unwrap_err();
        assert_eq!(err, QuorumError::GenerationChanged);
    }

    fn delete(op: u128, physical: u64) -> ReplicationFrame {
        ReplicationFrame::Delete {
            op_id: Uuid::from_u128(op),
            container_id: Uuid::from_u128(9),
            key: b"k".to_vec(),
            hlc: stamp(physical),
            storage_mode: StorageModeChoice::Persistent,
            domain: "lab".into(),
            placement_generation: 3,
            idempotency: None,
            expected: None,
        }
    }

    /// `031` INV-001: a generation change while a Delete write is in flight
    /// fails the request even though the pinned generation matched at start.
    #[tokio::test]
    async fn coordinate_write_pinned_rejects_midflight_generation_change_for_delete() {
        use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
        let store = Store::default();
        let generation = Arc::new(AtomicU64::new(3));
        let read_gen = Arc::clone(&generation);
        let apply_gen = Arc::clone(&generation);
        let store_l = Arc::clone(&store);
        let err = coordinate_write_pinned(
            Duration::from_millis(50),
            &delete(5, 20),
            &[target("local", true, true)],
            QuorumLevel::One,
            1,
            "lab",
            3,
            move || read_gen.load(AtomicOrdering::SeqCst),
            move |frame| {
                let store = Arc::clone(&store_l);
                let gen_state = Arc::clone(&apply_gen);
                async move {
                    let record = frame.record().unwrap();
                    let ack = apply_store(&store, "local", &record, true);
                    // Placement generation advances while the write is in
                    // flight (the post-apply re-read must catch it).
                    gen_state.store(4, AtomicOrdering::SeqCst);
                    Ok(ack)
                }
            },
            move |_t, _f| async { Err("no dial".into()) },
        )
        .await
        .unwrap_err();
        assert_eq!(err, QuorumError::GenerationChanged);
        assert!(
            store.lock().unwrap().get("local:k").is_some(),
            "local apply occurred, but the caller must still see a failed fence"
        );
    }

    /// `031` INV-001: a generation change while a read is in flight fails the
    /// pinned read and returns no value.
    #[tokio::test]
    async fn coordinate_read_pinned_rejects_midflight_generation_change() {
        use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
        let store = Store::default();
        {
            let mut guard = store.lock().unwrap();
            let deleted = delete(6, 21).record().unwrap();
            guard.insert("local:k".into(), VersionedValue::from_record(&deleted));
        }
        let generation = Arc::new(AtomicU64::new(3));
        let read_gen = Arc::clone(&generation);
        let read_frame = ReplicationFrame::Read {
            container_id: Uuid::from_u128(9),
            key: b"k".to_vec(),
            domain: "lab".into(),
            placement_generation: 3,
        };
        let store_l = Arc::clone(&store);
        let gen_apply = Arc::clone(&generation);
        let err = coordinate_read_pinned(
            Duration::from_millis(50),
            &read_frame,
            &[target("local", true, true)],
            QuorumLevel::One,
            1,
            "lab",
            3,
            move || read_gen.load(AtomicOrdering::SeqCst),
            move |frame| {
                let store = Arc::clone(&store_l);
                let gen_state = Arc::clone(&gen_apply);
                async move {
                    let ack = read_store(&store, "local", &frame);
                    gen_state.store(4, AtomicOrdering::SeqCst);
                    Ok(ack)
                }
            },
            move |_t, _f| async { Err("no dial".into()) },
        )
        .await
        .unwrap_err();
        assert_eq!(err, QuorumError::GenerationChanged);
    }
}
