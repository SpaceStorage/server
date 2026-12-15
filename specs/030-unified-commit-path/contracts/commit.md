# Contract: `CommitService` — commit and point read

**Feature**: `specs/030-unified-commit-path` | **Crate**: `spacestorage-commit` | **Implementation**: `spacestorage_node::commit::NodeCommit`

This is the interface every acknowledged persistent write and every level-bearing point read goes through. A protocol adapter translates its wire operation into a `CommitRequest` and waits for the result; it does not decide durability, and it does not compute a level.

Rust signatures below are the contract. Field semantics and validation are in [`../data-model.md`](../data-model.md).

---

## 1. The trait

```rust
#[async_trait]
pub trait CommitService: Send + Sync {
    /// The only production acknowledgement path for a persistent or hybrid write.
    async fn commit(&self, req: CommitRequest) -> Result<Committed, CommitError>;

    /// A point read. `level: None` means the product read default.
    async fn read_point(&self, req: ReadRequest) -> Result<ReadResult, CommitError>;

    /// The committed replica view for a container. Derived, never cached across
    /// a generation change. Protocol adapters use it to report honest levels
    /// without performing a data operation.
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
    async fn drop_container(&self, namespace: &str, container: &str)
        -> Result<(), CommitError>;
}
```

`CommitService` is object-safe and is stored as `Arc<dyn CommitService>`. It has no associated types and no generic methods.

---

## 2. Types

```rust
// Re-exported from `spacestorage_types`, where they live because
// `spacestorage-replication` must carry them and must not depend on this crate.
// `IdempotencyToken` is a newtype over `[u8; 16]`.
// `ExpectedVersion` is `Absent` (`NX`) | `AnyPresent` (`XX`) | `Exact { op_id, hlc }`.
pub use spacestorage_types::{ExpectedVersion, IdempotencyToken};

pub enum Mutation {
    /// The datatype's canonical encoded value. Never a wire value.
    Put(Vec<u8>),
    Delete,
}

pub struct CommitRequest {
    pub namespace: String,
    pub container: String,
    pub key: Vec<u8>,
    pub mutation: Mutation,
    pub level: Option<QuorumLevel>,
    pub idempotency: Option<IdempotencyToken>,
    pub expected: Option<ExpectedVersion>,
    pub leadership: Option<KeyLeaseTerm>,
}

pub struct Committed {
    pub container_id: ContainerId,
    pub key: Vec<u8>,
    pub version: CommittedVersion,
    pub durable_acks: u32,
    pub required: u32,
    pub non_durable_acks: u32,
    pub applied_level: QuorumLevel,
    pub crash_durable: bool,
    pub interim: Interim,
    pub idempotent_replay: bool,
    pub attempts: u32,
}

/// The committed version as this crate sees it. `NodeCommit` converts the
/// replication `VersionedValue` into this at the boundary, so `spacestorage-commit`
/// never names a replication type and a handler never links the transport.
pub struct CommittedVersion {
    pub op_id: Uuid,
    pub hlc: HlcStamp,
    pub tombstone: bool,
    pub token: Option<IdempotencyToken>,
}

pub enum Interim { None, LwwInterim }

pub struct ReadRequest {
    pub namespace: String,
    pub container: String,
    pub key: Vec<u8>,
    pub level: Option<QuorumLevel>,
}

pub struct ReadResult {
    pub container_id: ContainerId,
    pub key: Vec<u8>,
    pub version: Option<CommittedVersion>,
    pub tombstone: bool,
    pub durable_acks: u32,
    pub required: u32,
    pub non_durable_acks: u32,
    pub applied_level: QuorumLevel,
    pub crash_durable: bool,
}

pub struct KeyLeaseTerm { pub holder: Uuid, pub term: u64 }
```

---

## 3. `CommitError`

A closed enum. A handler cannot invent a new error class; it maps one of these onto its wire. `Display` strings are stable and are what adapters match on.

| Variant | `Display` | Raised when |
| --- | --- | --- |
| `PlacementUnsatisfiable` | `placement_unsatisfiable` | The container has no committed placement row. No row is fabricated (FR-011). |
| `ContainerNotCommitted` | `container_not_committed` | The container is absent from committed metadata; a cache-only definition does not count (FR-012). |
| `ContainerNotFound` | `container_not_found` | The namespace or container name does not resolve at all. |
| `CommitRequiresAsync` | `commit_requires_async` | A persistent write reached a synchronous entry point. Never returned by `commit` itself (FR-003). |
| `QuorumUnsatisfiable { required, eligible_durable, eligible_memory }` | `quorum_unsatisfiable{required,eligible_durable,eligible_memory}` | A persistent or hybrid container's required count over `pinned_in_domain` exceeds `eligible_durable`. Nothing was dialed (FR-013, FR-016, FR-017). |
| `QuorumMiss { level, required, durable_acks, non_durable_acks, misses, attempts }` | `quorum_miss{level,required,durable_acks,misses}` | A level was satisfiable in principle but not met. `misses` names the peers that did not answer (FR-016). |
| `PlacementGenerationChanged` | `placement_generation_changed` | The applied generation moved before dialing or before success. Acks from two generations are never mixed (FR-011, `029`). |
| `IdempotencyConflict` | `idempotency_conflict` | The token matches the current version's token but the bytes differ. Stored bytes unchanged, nothing appended (FR-007). |
| `ExpectedVersionMismatch { expected, actual }` | `expected_version_mismatch` | The `expected` compare failed. Nothing appended, no fallback to an unconditional write (FR-009). |
| `NotLeader { holder, term }` | `not_leader{holder,term}` | A mutable-type mutation arrived with a lease term that does not match the applied lease (FR-026). |
| `Storage(String)` | `storage:{msg}` | A durability failure on the local apply. Never reported as success (CC-003). |

There is no `Downgraded`, no `PartialSuccess`, and no variant that means "succeeded at a lower level". That absence is the contract.

---

## 4. Level arithmetic

`ReplicaView::level_write(requested)` and `ReplicaView::level_read(requested)`, both delegating to one private rule. They differ only in the default they read from `product_defaults(pinned_in_domain)`.

```rust
pub struct LevelOutcome {
    pub required: u32,
    pub applied: QuorumLevel,
    pub crash_durable: bool,
}
```

Every count below is over `pinned_in_domain`: the pinned replicas of the applied generation that are admitted and in the container's source `quorum_domain`, durable plus memory. `eligible_durable` and `eligible_memory` partition it. Nothing else is counted — not process count, not voter count, not a protocol constant.

Rules, in order:

1. **Default.** `level_write(None)` uses `product_defaults(pinned_in_domain).0`; `level_read(None)` uses `product_defaults(pinned_in_domain).1`. A default point read is therefore `ONE`, never `TWO`.
2. **Required count.** For a persistent or hybrid container `required = applied.required_acks(pinned_in_domain)` and `crash_durable = true`. For a memory container the same `required` count is resolved over `pinned_in_domain` and `crash_durable = false` (FR-017).
3. **No dial when the requirement is one.** `LOCAL_ONE`, and any level whose `required` is 1, are satisfied by the coordinator's own local apply. `QUORUM`/`ONE` against one pinned replica is one, so it is the local apply and is reported as the applied level (FR-013).
4. **`TWO` does not shrink.** `TWO` is 2 even when one pinned replica is down at the moment of the write.
5. **`ALL` is the pin, not the eligible set.** `ALL` is `required_acks(pinned_in_domain)` — the whole pin, including a memory replica that cannot give a durable ack. With RF 3 and one memory replica, `TWO` and `QUORUM` are satisfiable (`2 <= 2`) and `ALL` is not (`3 > 2`). `ACKS(n)` above `pinned_in_domain` is `QuorumUnsatisfiable`.
6. **Memory never grants quorum.** `eligible_durable` excludes every memory replica, so a memory replica inside a persistent container can never make a level satisfiable. Its acknowledgement exists only in `non_durable_acks` (FR-017).
7. **Unsatisfiable before dialing.** For a persistent or hybrid container, `required > eligible_durable` is `QuorumUnsatisfiable { required, eligible_durable, eligible_memory }`, and no peer is contacted. For a memory container the same test is against `pinned_in_domain`, which its own memory replicas satisfy: the commit succeeds with `crash_durable = false` and the acks in `non_durable_acks`, and is never described as crash-durable (FR-017).
8. **Early stop.** `ONE`/`LOCAL_ONE` complete as soon as one durable ack exists: a `ONE` request over three live replicas reports `applied_level = one` and `durable_acks >= 1` (three only if all three answered before completion), never a fixed 3. `ALL` and `ACKS(n)` wait for their count.

`required_acks` is the existing `QuorumLevel::required_acks(len)` in `spacestorage-placement`; this contract does not redefine it, it only fixes which `len` is passed.

---

## 5. Obligations of the implementation

1. **Mint identity.** One `op_id` (`Uuid::now_v7`) and one HLC (one `DomainClock::tick`) per `commit` call. Both attempts of the coordinator resend that frame byte for byte (FR-006).
2. **Never choose the commit unit.** `Mutation::Put` is used verbatim. No prefix, no re-encoding, no protocol knowledge (FR-004).
3. **Commit before projection.** Call `ContainerCatalog::put_committed` only after the coordinator returns success. The projection is never updated from a request (FR-002).
4. **Read the generation twice.** Re-read the applied placement generation before dialing and before returning success. A change is `PlacementGenerationChanged` (FR-011).
5. **Durability decides the count.** A counted acknowledgement is a replica ack whose `durable` flag is `true`, which `apply_on_node` produces only from `StorageEngine::commit_version` returning `true` (CC-003).
6. **Report what was counted.** `durable_acks`, `required`, `non_durable_acks`, `applied_level`, and `crash_durable` come from this result and from nowhere else (FR-015).
7. **Idempotency before apply.** Evaluate the token against the current committed version before `apply_record`, so a replayed commit appends nothing and returns the original `op_id` (FR-007).
8. **Expected before append.** Evaluate `expected` against the current committed version; a mismatch appends nothing and does not fall back (FR-009).
9. **Lease before mutation.** For a mutable-type container, match `leadership` against the applied lease; a mismatch is `NotLeader`. With no lease present, proceed under LWW and set `interim = LwwInterim` (FR-026).
10. **No level-bearing scan.** `commit` and `read_point` are the only level-bearing operations. Scans are not part of this trait (FR-014).

---

## 6. Obligations of a protocol adapter

1. Translate, do not decide. An adapter builds a `CommitRequest` and maps the result; it holds no replica list, no level arithmetic, and no durable hook (FR-001, FR-018).
2. The commit unit is the stored unit. Whatever the adapter writes into the projection must be the same byte string it put in `Mutation::Put`. A divergence is a defect (FR-004).
3. Success only after `Ok`. No client success reply, and no write to the projection, before `commit` returns `Ok` (FR-002).
4. Report from the result. Any applied-level header, `effective w`, or `[applied]` flag is rendered from `Committed`/`ReadResult`, never from the parsed option (FR-015).
5. Refuse, do not retry. On a quorum error, surface a named protocol error stating the level, the counted acknowledgements, and the peers that did not answer. No retry at a lower level, no stale-bytes success (FR-016).
6. Carry a token only where the wire can. `lsid`/`txnNumber` are refused by name rather than silently ignored; an ordinary write needs no token (FR-008).
7. Do not block a worker. Await the service. Never `Handle::block_on` it, and never call it while holding the catalog lock.

---

## 7. Conformance cases this contract implies

| Case | Expected |
| --- | --- |
| RF 3, `TWO`, all three alive | `Ok`, `durable_acks >= 2`, `applied_level = Two`, `crash_durable = true` |
| RF 3, `TWO`, one alive | `QuorumMiss` naming the two misses (`required` 2 ≤ `eligible_durable` 3, so the level is satisfiable in principle); `QuorumUnsatisfiable` only when the count itself is short. Never `Ok` |
| RF 3, `QUORUM` read, one alive | `QuorumUnsatisfiable`/`QuorumMiss`; local bytes are not returned as success |
| RF 1, `QUORUM` | `Ok` at one durable ack, zero dials, `applied_level` reported as the applied level |
| RF 3, `ONE` request, three live replicas | `Ok`, `applied_level = one`, `durable_acks >= 1` (exactly 3 only if all three answered before completion) |
| Persistent container, one memory replica in the pin (RF 3), `TWO` | `eligible_durable = 2`, so `TWO`/`QUORUM` are satisfiable (`2 <= 2`) from durable replicas; the memory ack appears in `non_durable_acks` and never in `durable_acks` |
| Same mixed set, `ALL` | `QuorumUnsatisfiable` (required 3 over the pin, `eligible_durable` 2) — `ALL` counts the whole pin, never only the durable-eligible subset |
| Memory container | `crash_durable = false`, required count resolved over `pinned_in_domain` |
| Same token, same bytes, version still current | `Ok`, `idempotent_replay = true`, `version.op_id` is the original, version-log line count unchanged |
| Same token, different bytes | `IdempotencyConflict`, version log unchanged |
| Token after an intervening committed write | Recognized as a new operation: new `op_id`, newer HLC, a second version appended |
| Container with no committed placement | `PlacementUnsatisfiable`, no placement row written |
| Mutable key, no lease | `Ok`, `interim = LwwInterim` |
| Mutable key, stale lease term | `NotLeader { holder, term }`, nothing written |
