# Implementation Plan: Unified Durable Commit Path

**Branch**: `030-unified-commit-path` | **Date**: 2026-12-14 | **Spec**: [`spec.md`](spec.md)

**Input**: Feature specification from `specs/030-unified-commit-path/spec.md` (26 FRs, CC-001–CC-008, SC-001–SC-009, Clarifications session 2026-12-14) and the engineering backbone `docs/unified-commit-path-plan.md` (root cause, phases 0–10, §4 open decisions, §5 tests, §6 estimate). Where the spec is stricter than that document the spec wins; the four places it is, and the two places the spec makes a looser assumption than the code allows, are listed under [Deviations from `docs/unified-commit-path-plan.md`](#deviations-from-docsunified-commit-path-planmd).

## Summary

Today the product owns one correct durable primitive — `StorageEngine::commit_version` (`crates/storage/src/lib.rs:406`) driven by `coordinate_write_pinned` (`crates/replication/src/coordinator.rs:199`) — and almost nothing reaches it. The catalog's primary write path (`ContainerCatalog::put`, `crates/types/src/catalog.rs:506`) is synchronous under `std::sync::RwLock` and can only run a local fsync through `DurablePutHook` (`catalog.rs:212` → `put_kv_durable_blocking`, `crates/storage/src/lib.rs:224`). Redis is the only surface with a real quorum, and it replicates raw client bytes for three commands (`crates/handler-redis/src/handler.rs:396`). Container definitions are local (`definitions.jsonl`), placement is fabricated on first write from a hardcoded `demo/redis` identity (`crates/node/src/quorum.rs:265`), and S3/WebDAV/MongoDB report a quorum level derived from a compiled-in constant (`crates/handler-s3/src/dispatch.rs:604`, `crates/handler-mongodb/src/command.rs:361`).

This feature makes one asynchronous commit primitive the only production acknowledgement path for persistent and hybrid writes, moves container definitions and replica lists into `GroupId::Cluster` Raft metadata, makes quorum levels arithmetic over the committed replica view, and adds client idempotency and `expected`-version compare where the wire can carry them.

Delivery is six implementation milestones over eleven phases. Phase 0 lands the neutral contract and the process tests that must fail first. Phases 1–2 turn the catalog into a projection with a loud synchronous refusal, land `NodeCommit`, and convert the non-protocol synchronous writers. Phase 3 makes definitions and placement committed metadata and deletes the `demo/redis` fallback. Phases 4–8 convert the six protocol surfaces, one surface per phase, each gated by a three-process kill/read test; the daemon production flag is armed at the end of phase 8 (T120) once every surface is converted. Phase 9 adds idempotency and the `expected` compare. Phase 10 is the anti-regression gate, the observability contract, and the restore-onto-a-fresh-data-directory proof.

A milestone is done only when its process tests pass. Unit tests of encoding, apply, options parsing, and replica-view arithmetic are necessary and are not substitutes.

## Technical Context

**Language/Version**: Rust edition 2024, `rust-version = 1.88` (workspace `Cargo.toml`). Tokio async/await throughout. No new language. One new crate: `crates/commit` (`spacestorage-commit`).

**Primary Dependencies**: existing workspace crates plus the new one — `spacestorage-types` (`ContainerCatalog`, `ContainerDefinition`, `ContainerDefinitionRecord`, `IdempotencyToken`, `ExpectedVersion`, `container_id_for`, `StorageModeChoice`, `TypeError`, `L3Model`), `spacestorage-clocks` (`DomainClock`, `HlcStamp`, `wall_micros`), `spacestorage-placement` (`QuorumLevel`, `required_acks`, `product_defaults`), `spacestorage-replication` (`ReplicationFrame`, `ReplicationRecord`, `VersionedValue`, `apply_record`, `coordinate_write_pinned`, `coordinate_read_pinned`, `dial_replica`, `ReplicaTarget`, `QuorumError`), `spacestorage-storage` (`StorageEngine::commit_version`, `VersionLog`, `StoredVersion`, `restore_before_ready`), `spacestorage-controlplane` (`ClusterOp`, `ClusterState`, `ContainerPlacement`, `RaftGroup::append_cluster_forward`), `spacestorage-query` (`PlannerEngine`, `LogicalRequest`, `QueryOptions`), `spacestorage-observability` (`FamilyMeta`, `LabelSet`, `help_for`), `spacestorage-node`, the six `handler-*` crates, `spacestoraged` tests. `async-trait`, `serde`, `uuid`, `tokio` only — no new third-party dependency.

**Crate graph rule.** `spacestorage-commit` depends on `types`, `clocks`, and `placement` only — never on `spacestorage-replication`, and never on `storage` or `node`. Its result types are neutral: `CommittedVersion { op_id, hlc: HlcStamp, tombstone, token }` and `PinnedReplica { node_id, durable_eligible }`, converted from `VersionedValue`/`ReplicaTarget` by `NodeCommit` at the boundary. A handler crate therefore depends on `types`, `clocks`, `placement`, and `commit`, never on the replication transport. The reverse direction is also closed: `spacestorage-types` never names a `commit` type, which is why `put_committed` takes primitives.

**Storage**: container definitions and per-container replica lists move to `GroupId::Cluster` (`ClusterState.containers`, `ClusterState.placements`). Client bytes stay in the drive WAL and the per-key version log (`{data_dir}/replication/versions.jsonl`). The version-log line gains one optional field (`token`); the file keeps its format and is read by interpretation, not rewritten. `definitions.jsonl` stays as a fast-start cache and loses authority. No second consensus log, no second client-byte format.

**Testing**: process tests under `crates/spacestoraged/tests/`, spawned through the existing `NodePlan` list in `crates/spacestoraged/tests/support/cluster.rs` (`Cluster::spawn_all`, `sigkill`, `restart`, `wait_ready`, per-node `data_dir` and `redis_addr`). The acceptance matrix is parameterized over six protocol surfaces in one file. Unit tests of the commit request/result types, replica-view arithmetic, the idempotency rule, and the cluster-op apply live beside the code. The merge gate remains `cargo test -p spacestorage-conformance`, plus `--features complete-product`.

**Target Platform**: the same `spacestoraged` process as today (Linux primary, macOS for development). One OS process per node; the harness starts three. Internode Raft, replication, and protocol listeners keep their ports.

**Project Type**: changes inside the existing single Cargo workspace monolith. Not a second database, not a supervisor that starts several processes from one command.

**Performance Goals**: no new throughput number. One commit costs one HLC tick, one `commit_version` per participating replica (its own WAL fsync on the blocking pool), and at most one dial per remote replica. `TWO` on replication factor 3 completes as soon as two durable acknowledgements return; it does not wait for the third. A single-replica `ONE` commit performs one local fsync and zero dials. Level arithmetic and the placement read are lock-free snapshot reads, so per-write metadata cost is one `Arc` clone, not a Raft round trip.

**Constraints**:

- Tokio async end to end on the request path. Fsync stays inside `commit_version` on the blocking pool. No handler calls `Handle::block_on`. No code holds the catalog `RwLock` across an `.await`.
- A durable acknowledgement waits for the `013` durability contract. Memory-mode acknowledgements never count toward a persistent quorum and are never described as crash-durable.
- Client bytes are never a Raft payload. Definitions, replica lists, generations, and key leases are metadata; encoded values are not.
- `QuorumLevel` against the committed replica list and the pinned generation only. Never against process count, voter count, or a compiled constant.
- Voters stay an odd `BTreeSet`; `028` invariants (admit-before-vote, `replica_drain_required`, HLC/tombstone/`op_id` rules, `placement_generation_changed`) are not weakened.
- Protocol ports, MUST verbs, and the seven documented refusals are unchanged.
- `/metrics` stays unauthenticated. `CLIENT_RELEASE` and the first-binary profile do not change.
- Deferred rows in `docs/milestones/007-complete-product.md` and `docs/milestones/009-full-product.md` are not checked off.

**Scale/Scope**: acceptance is three processes, replication factor 3, write `TWO`, read `QUORUM`, six protocol surfaces. The code accepts any odd voter set, any replication factor the eligible set can hold, and a single-replica `ONE` commit with no dials. A five-process proof stays deferred.

## Constitution Check

*GATE: evaluated before design detail against `.specify/memory/constitution.md` (1.3.0) and the spec's CC-001–CC-008. Re-checked after the milestone design below.*

### Pre-design

| Constraint | Principle | Design element that satisfies it | Verdict |
| --- | --- | --- | --- |
| **CC-001** — one asynchronous request path; no persistent write in a synchronous entry point; fsync on the blocking pool | II | New `spacestorage-commit` crate holds the DTOs and an `async_trait` service. `NodeCommit` (`crates/node/src/commit.rs`) awaits the coordinator; handlers await `commit`. `ContainerCatalog` gains a `production` flag: a production `put`/`put_mirrored`/`delete_row` returns `TypeError::CommitRequiresAsync` and performs no fsync. The only synchronous durable code left is `commit_version`'s `spawn_blocking` body. Research decision 1, 2, 3. | **PASS** |
| **CC-002** — Raft commits metadata, data stays leaderless; client bytes are never a Raft payload; any replica may coordinate | XII | `ClusterOp::UpsertContainer`/`DropContainer`/`SetReplicaList` apply into `GroupId::Cluster`. `ReplicationFrame` stays the data plane; no second consensus, no client bytes in `ClusterOp`. Research decision 8. | **PASS** |
| **CC-003** — a counted acknowledgement means the WAL is durable; memory acks never count; no downgrade | II, VIII, `013` | `Committed.durable_acks` counts only `commit_version` returns of `true` (persistent/hybrid). `non_durable_acks` is reported separately. A short quorum returns `QuorumError::Miss`/`Unsatisfiable`; there is no fallback to `ONE`. Research decisions 5, 7. | **PASS** |
| **CC-004** — levels are over the committed replica list and the pinned generation, never process count | VI, VII, VIII | `ReplicaView::level_write`/`level_read` read the applied `ContainerPlacement` (generation + `replicas`), narrow it to pinned-in-domain replicas, and split durable from memory. `placement_generation_changed` is re-checked before dialing and before returning. Research decisions 7, 8. | **PASS** |
| **CC-005** — protocols keep their ports and refusals; the commit unit is the datatype's canonical encoded value | V + architectural contracts | Ports and handlers unchanged. Redis commits `lower::encode_entry`'s blob at the single encode point, not `args[1]`. No adapter gains a value format. Refusals listed in `contracts/protocol-mapping.md` stay refusals. Research decision 11. | **PASS** |
| **CC-006** — namespace scoping and authority | IX, XIII | A commit carries namespace + container and resolves the id from committed metadata. Container create/drop is a cluster-admin operation on the existing admin entry. No tenancy store, no new verb, no billing path. Research decision 8. | **PASS** |
| **CC-007** — observability contract | X | Two new counters and one histogram added; `spacestorage_replication_lag_seconds` is reused, not renamed. `/metrics` stays unauthenticated. `contracts/observability.md`. | **PASS** |
| **CC-008** — restore is part of durability | XII | Definitions and options restore always; durable content restores through WAL replay plus the version log in the single entry `restore_engine_before_ready`; memory-mode content stays volatile. The local-only append path stops being a production writer, so one format is restored. Research decision 5, phase 10. | **PASS** |

No pre-design row failed. One watch item is recorded in [Complexity Tracking](#complexity-tracking) because principle II is the closest call: the row projection stays behind `std::sync::RwLock`.

### Post-design

| Constraint | What the design actually does | Verdict |
| --- | --- | --- |
| **CC-001** | Phase 1 splits the mutation surface and lands the refusal. Phase 2 lands `NodeCommit`, converts `ingest_append`, the syslog adapter, and `job_driver`, and builds the daemon production-catalog flag seam; the flag itself is armed by T120 at the end of phase 8, after the six protocol handlers are converted. `PlannerEngine::execute` becomes the real async path; `execute_blocking` returns `commit_requires_async` for a persistent write whenever a commit service is wired. Fsync is untouched inside `commit_version`. | **PASS** |
| **CC-002** | `UpsertContainer` carries `initial_replicas` and writes the definition and the generation-1 placement in one fold, so a created container always has a committed placement. `CommitReplicaList` keeps `029`'s generation rules. No `ClusterOp` variant will ever carry a value: the type has no field for one. | **PASS** |
| **CC-003** | A counted durable ack is a `ReplicationFrame` ack with `durable: true`, which `apply_on_node` produces only from `commit_version` returning `true`. Memory containers mark `crash_durable: false` on the result and every reporting surface carries that flag. | **PASS** |
| **CC-004** | `pin_replicas` loses its fallback and reads only `ClusterState.placements`; a missing row is `PlacementUnsatisfiable`. Level arithmetic is one function over `ReplicaView`, with `LOCAL_ONE` and a one-replica `QUORUM` satisfied locally with no dial. | **PASS** |
| **CC-005** | Redis converts at `store_entry`/`delete_entry`, so all 32 command call sites move at once and the replicated unit equals the stored unit. PostgreSQL document rows commit per row. Cassandra commits the serialized primary key. S3 and WebDAV share `object_layer`. MongoDB commits document rows. | **PASS** |
| **CC-006** | `CommitRequest.namespace` is mandatory; the container id is resolved from committed metadata, never from a request field. Create/drop keep the `028` cluster-admin gate. | **PASS** |
| **CC-007** | Three additive families; `spacestorage_catalog_put_uncommitted_total` is the anti-regression gate and is asserted zero by a process test. No existing series is renamed or dropped. | **PASS** |
| **CC-008** | `restore_engine_before_ready` stays the single entry. `put_kv_durable_blocking` stops being installed as a put hook and is deleted or reduced to a delegate of `commit_version`'s local apply, so the restored format is the written format. | **PASS** |
| I / III / XI | Work is in existing Rust crates plus one Rust crate; one process per node, three in the proof; defaults stay in code (`product_defaults`), no new required config key. | **PASS** |
| IV | No parallel type hierarchy: the commit unit is the datatype's existing encoded value, carried in the existing version-log record (`StoredVersion`) plus one optional token; Redis reuses its own encoder. | **PASS** |

Post-design gate passes. Complexity Tracking holds one justified watch item, not a violation.

## Design

### What is already true (and stays true)

- `StorageEngine::commit_version` is the only versioned write: it fsyncs every open drive and appends the version log on `spawn_blocking`, then updates content (`crates/storage/src/lib.rs:406`). It returns `bool` — `true` when durable. Nothing in this feature changes that contract; the feature makes handlers reach it.
- `coordinate_write_pinned` re-reads the applied generation before dialing and before returning success (`crates/replication/src/coordinator.rs:217`, `:230`), and `coordinate_write` already refuses when `durable_live < required` (`:255`). Both are reused.
- `apply_record` is a pure function of `(stored, incoming)` (`crates/replication/src/apply.rs`). `028` FR-019/FR-020 rules are reused verbatim; this feature adds one pre-check in front of it, and adds no apply rule.
- `replica_targets_for_placement` (`crates/node/src/quorum.rs:307`) already computes `durable_eligible` from the member's `storage_mode` label. Level arithmetic consumes that field; it does not re-derive it.
- `NodePlan`-driven three-process spawn, `sigkill`, `restart`, and per-node `data_dir` already exist (`crates/spacestoraged/tests/support/cluster.rs`). No new harness type.

### The commit contract (`crates/commit`)

One new crate, `spacestorage-commit`, holds only DTOs and the trait. It depends on `types`, `clocks`, `placement`, `serde`, `async-trait`, `uuid`. It does not link dial code, the storage engine, or the control plane, so a handler crate can depend on it without pulling the replication transport.

```rust
pub trait CommitService: Send + Sync {
    async fn commit(&self, req: CommitRequest) -> Result<Committed, CommitError>;
    async fn read_point(&self, req: ReadRequest) -> Result<ReadResult, CommitError>;
    async fn replica_view(&self, namespace: &str, container: &str) -> Result<ReplicaView, CommitError>;
    async fn create_container(&self, def: ContainerDefinitionRecord) -> Result<ContainerId, CommitError>;
    async fn drop_container(&self, namespace: &str, container: &str) -> Result<(), CommitError>;
}
```

`CommitRequest` carries namespace, container name, byte key, `Mutation::{Put(Vec<u8>), Delete}`, `Option<QuorumLevel>`, `Option<IdempotencyToken>`, `Option<ExpectedVersion>`, and `Option<KeyLeaseTerm>`. It does not carry an `op_id`, an HLC, a tombstone bit, a storage mode, a domain, or a placement generation: those are produced by the service from committed metadata, because a protocol that could choose them could lie about them (FR-004). Field-by-field contract: [`contracts/commit.md`](contracts/commit.md); record layout: [`data-model.md`](data-model.md).

`CommitError` is a closed enum so a handler cannot invent a new class: `PlacementUnsatisfiable`, `ContainerNotCommitted`, `CommitRequiresAsync`, `QuorumUnsatisfiable { required, eligible_durable, eligible_memory }`, `QuorumMiss { level, required, durable_acks, non_durable_acks, misses, attempts }`, `PlacementGenerationChanged`, `IdempotencyConflict`, `ExpectedVersionMismatch`, `NotLeader { holder, term }`, `ContainerNotFound`, `Storage(String)`. `Display` strings are stable and are what the protocol adapters match on; the mapping per surface is [`contracts/protocol-mapping.md`](contracts/protocol-mapping.md).

### Where the service lives and how a handler gets it

Implementation: `NodeCommit` in a new `crates/node/src/commit.rs`. It is the evolution of `crates/node/src/quorum.rs`: it keeps `pin_replicas`, `replica_targets_for_placement`, `tick_hlc`, `apply_on_node`, and `note_catalog` (renamed `project_committed`), and it replaces `RedisWriteQuorum`.

Injection mirrors what the node already does for `with_write_quorum` and `with_engine_handle`: `crates/node/src/lib.rs` and `crates/node/src/handler/*` pass `Arc<dyn CommitService>` into each handler builder. No global, no `static OnceLock`, no service locator. A handler with no service wired (`None`) behaves exactly as it does today and is only reachable in tests, which is what keeps the ~200 handler unit tests compiling.

A handler that today runs inside `spawn_blocking` or `execute_blocking` is converted, not bridged. `Handle::block_on` from a worker is forbidden: the caller would hold the catalog `RwLock` while the commit's own local apply wants the same lock, and `crates/handler-s3/src/dispatch.rs:160` documents that the reverse direction already deadlocks Suite A. Where a synchronous façade must remain for signature stability (`execute_sql_cancel_tenancy`, S3 `exec`), it carries no commit service and returns `CommitRequiresAsync` for a persistent write; it never blocks on the async service. The only permitted sync→async crossing stays `spacestorage_storage::run_blocking`, which is the fsync path inside `commit_version` and holds no future.

### The catalog becomes a projection

`ContainerCatalog` keeps `rows: HashMap<ContainerId, HashMap<String, Vec<u8>>>` and stays behind `Arc<std::sync::RwLock<..>>`. Its mutation surface is split:

| Method | New role |
| --- | --- |
| `put_committed(container_id, key: &[u8], encoded_value: &[u8], tombstone: bool)` (new) | The only production row insert. Inserts into the projection, never runs a hook, never fsyncs — the commit already did. It takes primitives, not `&Committed`: `crates/types` cannot name a type from `crates/commit` without creating a `types → commit → types` cycle (research decision 1). |
| `put` / `put_mirrored` / `delete_row` | Production: return `TypeError::CommitRequiresAsync` and increment `spacestorage_catalog_put_uncommitted_total`. Tests: unchanged. |
| `put_applied` / `delete_applied` | Replica-apply only, called from `apply_on_node` with `update_catalog = true`. Documented as such; not reachable from a client request. |
| `replace_rows` | Hydration and replay only. `#[doc(hidden)]`, documented as non-acknowledging, gated behind a `RowMaterialization` marker argument so a new production caller is visible in review. |
| `get` / `exists` / `keys` / `scan` / `describe` | Unchanged. A `HashMap` probe under a read lock is not blocking work. |

The lock is never held across an `.await`. That is the whole point of the conversion: the durable decision leaves the lock, so no critical section spans the network.

### Level arithmetic over the committed replica view

One rule in `crates/commit`, exposed as `ReplicaView::level_write(requested)` and `ReplicaView::level_read(requested)`, both delegating to one private `level` so a read and a write can never disagree on the arithmetic. `ReplicaView` is built by `NodeCommit` from the applied `ContainerPlacement` and the membership snapshot, reusing `replica_targets_for_placement`, then narrowed at the boundary to `PinnedReplica { node_id, durable_eligible }` — `crates/commit` never names a replication type.

Counts are over the **pinned replicas in the container's source `quorum_domain`** — `pinned_in_domain`, durable plus memory. Nothing else is counted: not process count, not voter count, not a protocol constant.

- `eligible_durable` = pinned-in-domain replicas with `durable_eligible`; `eligible_memory` = the rest of `pinned_in_domain`.
- Defaults: `level_write(None)` is `product_defaults(pinned_in_domain).0`, `level_read(None)` is `product_defaults(pinned_in_domain).1`. A default point read therefore never demands `TWO`, and the write default flips at the replica count it always did.
- For a persistent or hybrid container the required count is `requested.required_acks(pinned_in_domain)`, and the level is satisfiable only when `required <= eligible_durable`. A memory container resolves the same count over `pinned_in_domain` and reports `crash_durable = false` (FR-017).
- The consequence, stated once: with RF 3 and one memory replica, `TWO` and `QUORUM` are satisfiable (`2 <= 2`) and `ALL` is not (`3 > 2`). `ALL` is **not** "everything that is eligible" — it is `required_acks(pinned_in_domain)`, the whole pin including the replica that cannot give a durable ack, which is why it refuses rather than counting 2.
- `LOCAL_ONE`, and `QUORUM`/`ONE` whose required count is 1, are the coordinator's own local apply with no peer dial. `TWO` stays 2 even when one pinned replica is down.
- If `required > eligible_durable` for a persistent or hybrid container the result is `QuorumUnsatisfiable` before any dial; a memory container is instead resolved over its own `pinned_in_domain` and never claims crash durability.

Acknowledgements from a node outside the pin do not count. Acks whose `durable` flag came back `false` land in `non_durable_acks` and never in `durable_acks`. `ONE`/`LOCAL_ONE` complete on the first durable ack, so a `ONE` request over three live replicas reports `applied_level = one` with `durable_acks >= 1`, not a fixed 3; `ALL` and `ACKS(n)` wait for their count. This is the single place a level is computed; `crates/handler-s3/src/dispatch.rs:603`, `crates/handler-mongodb/src/command.rs:361`, and `crates/node/src/quorum.rs:62` all lose their local arithmetic.

### Definitions and placement as committed metadata

`ClusterState` gains `containers: BTreeMap<Uuid, ContainerDefinitionRecord>` beside `placements` (`crates/controlplane/src/cluster.rs:263`). Two new ops and one rename:

- `UpsertContainer { definition, initial_replicas: BTreeSet<Uuid>, replication_factor: u32, quorum_domain: String }` — apply writes the definition **and** the generation-1 `ContainerPlacement` in one fold. Creating a container therefore commits its placement, which is what FR-011 asks for and what makes the first write able to pin a real generation.
- `DropContainer { container_id }` — apply removes the definition and the placement row. Rows are removed by the retiring path, not by this op.
- `SetReplicaList { container_id, replicas, replication_factor }` — the `029` `CommitReplicaList` body under a name that says what it does at creation time. The generation rules (`generation == 1` first, `existing.generation + 1` after, `PlacementGenerationChanged` otherwise) are unchanged, and `is_replica_commit_op` keeps routing it through `apply_replica_commit`.

`ContainerDefinitionRecord` is declared in `crates/types/src/definition.rs` in **phase 0** (it is referenced by the commit and control-plane DTOs) and embeds the existing `ContainerDefinition` rather than restating it: namespace, container name, `ContainerId`, type/model machine name, `definition: ContainerDefinition` (whose `mode`, `multi_active`, `schema`, and `encryption: Option<EncryptionDeclaration>` are kept verbatim), plus the `quorum_domain` label — the fields the spec's Key Entities list names. Phase 3 adds it to `ClusterState.containers`; it does not define it.

Local projection: the existing `sync_from_cluster` path (extended, not replaced) applies committed definitions to the catalog with `restore_container`, and committed placements are read directly from `cluster_snapshot()`. `definitions.jsonl` and `durable_create` stay as the fast-start cache and are explicitly not the authority (FR-012): a definition present only in the cache is not treated as created, and the cache is written from the committed record rather than from the request.

`pin_replicas` loses lines 261–288 of `crates/node/src/quorum.rs` entirely. A missing placement row is `PlacementUnsatisfiable`; no row is fabricated from a namespace or container default.

### Read levels on point reads

`read_point` takes the requested level and calls `coordinate_read_pinned` with `ReplicationFrame::Read`. Counting is over full `ReplicaAck`s: an ack counts when `ok: true`, which is an explicit value or an explicit absence. This delivery adds no digest-only read-repair frame — the read-repair path stays the `028` one, which resends the observed winner with its stored `op_id` and HLC and mints nothing.

Engine entry point: `PlannerEngine::execute` (`crates/query/src/engine.rs:1278`) is the real implementation. It holds `commit: Option<Arc<dyn CommitService>>`; `KeyGet`/`ObjectGet` whose effective `options.quorum_read` is not `ONE`/`LOCAL_ONE` goes to `read_point`, otherwise it reads the local projection. Scans stay local: `object_scan` (`crates/query/src/catalog_exec.rs:848`) and the SQL scan path do not take a level and never report one (FR-014).

`LOCAL_ONE` in a follower domain is served from the local applied replica and may be stale; a stronger level forwards to the source domain per `012`. That case is documented, not changed.

### Mutable collections and key-level leadership

`ClusterState.key_leases: BTreeMap<(Uuid, Vec<u8>), KeyLease>` with `KeyLease { holder: Uuid, term: u64, expires_at_micros: u64 }`, written by `AcquireKeyLease` / `ReleaseKeyLease`. The lease is acquired once per (container, key) via `append_cluster_forward` on first mutation, not per write. `NodeCommit` reads the applied lease from the same `cluster_snapshot()` it already reads for placement — one snapshot read, no Raft round trip on the write path.

The lease lands in two steps, and the gap between them is stated rather than implied. **Phase 3** commits the ops and the state (`ClusterOp::AcquireKeyLease`/`ReleaseKeyLease`, `ClusterState.key_leases`, the apply); nothing reads the lease yet. **Phase 9** adds the enforcement: the `KeyLeaseTerm` field on the request, the commit-path read, the non-leader refusal, and the `LwwInterim` marker. Between them, phases 4–8 commit mutable-value mutations with no lease check at all — that is the interim window, and it is why those phases must not claim key-level leadership in any test or doc.

A commit for a mutable-type container (`list`, `hash`, `set`, `zset`, `stream`, `bitmap`, `hll`) carries `Option<KeyLeaseTerm>`. What ships in this delivery is the committed lease, the commit-path read of it, the non-leader refusal, and the interim marker: if a lease exists and the term does not match, the result is `NotLeader { holder, term }` and the handler **refuses the mutation by name**, naming the holder — it never forwards and never commits locally under that key. Forwarding to the holder's `replication_address` is the deferred half (see [Deferred](#deferred-not-in-this-plans-implementation)). If no lease exists, the commit proceeds under whole-key last-writer-wins and the result carries `interim: LwwInterim`, which every reporting surface renders — so a lost append is never reported as durably committed. That is the spec's Edge Case made mechanical.

### Implementation phases

Each phase below lists its goal, the files it touches, the tests that must exist **before** the code, and its rollback boundary. Phases 0–3 are strictly ordered. Phases 4–8 are ordered by blast radius and are independently revertible once phase 3 is in. Phase 9 depends on 2 and on the protocol phases it wires `expected` into. Phase 10 depends on everything.

Revert boundary convention: each phase is a self-contained set of commits on the feature branch. Reverting phase *N* alone is legal only where the dependency column says so; otherwise the boundary is the whole suffix from *N* to the last landed phase. No phase leaves a task marked `[X]` that is not actually done, and no phase leaves the tree red — `cargo test -p spacestorage-conformance` passes at the end of every phase.

#### Phase 0 — Contract and failing tests first (~1 day)

**Goal.** Land the neutral contract and the tests that define success, so every later phase has a red-to-green target and no phase invents its own DTO.

**Files.**

- `Cargo.toml` — add `crates/commit` to `members`.
- `crates/commit/Cargo.toml`, `crates/commit/src/lib.rs` — `Mutation`, `CommitRequest`, `Committed`, `CommittedVersion`, `ReadRequest`, `ReadResult`, `ReplicaView`, `PinnedReplica`, `LevelOutcome`, `KeyLeaseTerm`, `CommitError`, the `CommitService` trait, plus `pub use spacestorage_types::{IdempotencyToken, ExpectedVersion}` re-exports for handlers.
- `crates/types/src/definition.rs` — `ContainerDefinitionRecord`: namespace, container name, `ContainerId`, type/model machine name, `StorageModeChoice`, optional schema, `multi_active`, and the existing `ContainerDefinition` embedded (`definition: ContainerDefinition`, whose `encryption: Option<EncryptionDeclaration>` is kept verbatim). Declared here, in phase 0, because the commit and control-plane DTOs reference it; phase 3 only puts it into `ClusterState.containers`.
- `crates/types/src/idempotency.rs` — `IdempotencyToken` and `ExpectedVersion`, beside `op_id`/HLC. They live in `spacestorage-types` because `spacestorage-replication` must carry them in `Put`/`Delete`/`ReplicationFrame` and replication must not depend on `spacestorage-commit`; `crates/commit` re-exports them so a handler still has one import.
- `crates/commit/src/view.rs` — `ReplicaView::level_write`/`level_read` over `PinnedReplica { node_id, durable_eligible }`, with unit tests for: RF 1 `QUORUM` = local apply; RF 3 `TWO` = 2; RF 3 `QUORUM` = 2; all-durable RF 3 `ALL` = 3; `ACKS(4)` on 3 = unsatisfiable; a mixed set where one memory replica leaves `eligible_durable` at 2, `TWO`/`QUORUM` still satisfiable and `ALL` unsatisfiable; `level_read(None)` at RF 3 = `ONE`; a memory container where `crash_durable` is false; a `ONE` request over three live replicas completing with `durable_acks >= 1`.
- `crates/conformance/tests/os_regression_fence.rs:114` — repair the `ts_matrix_audit.rs` pin from `0x1e89_a3af_0c4c_9709` to `0xcf63_9b6f_05e2_e9ba` (verified: `fnv1a64` of the committed file bytes is `0xcf639b6f05e2e9ba`). This is the SC-008 gate repair, not a behaviour change.
- `crates/spacestoraged/tests/operational_cluster_commit.rs` — the skeleton of the six-surface matrix with the write/kill/read, lost-ack, memory-mode, and `PlacementUnsatisfiable` cases, each `#[ignore]`d with the phase that un-ignores it in the reason string. Un-ignoring is part of the phase that makes it pass.

**Tests first.** The `crates/commit` unit tests, the fence pin (which is the only test in this phase that goes green immediately), and the ignored process matrix.

**Rollback.** Revert the crate and the pin. Nothing depends on either yet.

#### Phase 1 — Catalog projection split and `commit_requires_async` (~4 days)

**Goal.** Make the synchronous catalog path structurally unable to be a durable write, without yet changing any protocol reply.

**Files.**

- `crates/types/src/catalog.rs` — `production: bool`, `put_committed`, `RowMaterialization` marker on `replace_rows`, `TypeError::CommitRequiresAsync`, the refusal in `put`/`put_mirrored`/`delete_row`, the uncommitted-put counter hook. Rename `note_catalog`'s target to `put_replicated` if the rename is cheap; otherwise keep `put_applied` and document it.
- `crates/types/src/error.rs` — the new `TypeError` variant with `Display` `commit_requires_async`.
- `crates/node/src/lifecycle.rs` — install the put and delete hooks only for a non-production catalog (a production catalog gets the create hook only; the non-production branch is deleted in T120); set `production` from the daemon configuration (stays `false` until T120).
- `crates/storage/src/lib.rs` — `durable_put_hook` and `delete_kv_durable_blocking` become unused in production; mark deprecated with the phase-10 removal as the follow-up.
- `crates/node/src/quorum.rs` — `note_catalog` keeps calling the projection insert (it is a replica apply, not a client write).

**Tests first.** `crates/types/src/catalog.rs` unit tests: a production catalog refuses `put` with `commit_requires_async` and leaves `rows` unchanged; a test catalog keeps the old behaviour; `put_committed` inserts without a hook; a production `put` increments the counter; `replace_rows` requires the marker.

**Green-exit rule.** The production flag stays **`false`** in the daemon for this whole phase. Turning it on before the non-protocol synchronous writers are converted would make `ingest_append::append_log_record` (`crates/node/src/ingest_append.rs:42`) and the syslog adapter (`crates/node/src/handler/syslog.rs:62`, `:187`) return `AppendAck { durable: false }` — a silent durability regression, which is exactly the failure mode the refusal exists to prevent. The flag seam is built in phase 2, but the flag is armed only in T120 at the end of phase 8: the six protocol handlers still write through the synchronous catalog until phases 4–8 convert them, so arming it earlier would turn every protocol write into `commit_requires_async`.

**Rollback.** Revert the phase. No protocol reply changed, so a revert is invisible to clients.

#### Phase 2 — `NodeCommit`, coordinator wiring, and the first conversions (~4 days)

**Goal.** One commit service, wired into the node, and every non-protocol synchronous writer converted. The refusal machinery, the production-catalog shape and the daemon flag seam are built and verified; the flag stays `false` and is armed by T120 at the end of phase 8.

**Files.**

- `crates/node/src/commit.rs` (new) — `NodeCommit` implementing `CommitService`: resolve the container id from committed metadata; `pin_replicas` without the fallback; tick one HLC; allocate one `op_id`; build one frame; call `coordinate_write_pinned`; on success call `project_committed` and return `Committed`.
- `crates/node/src/quorum.rs` — delete `RedisWriteQuorum` and the `WriteQuorum` impl; keep `apply_on_node`, `pin_replicas`, `replica_targets_for_placement`, `tick_hlc`, `install_replication_apply`.
- `crates/node/src/lib.rs` — construct `Arc<dyn CommitService>` after the control plane opens and before handlers register; pass it to every handler builder that gains one in phases 4–8; keep the Redis wiring until phase 4 so the tree stays green.
- `crates/node/src/ingest_append.rs` — `append_log_record` becomes `async` and commits; `append_fn` returns an async append; `AppendAck.durable` reflects the commit result.
- `crates/node/src/handler/syslog.rs` — awaits the async append.
- `crates/node/src/job_driver.rs` — `replace_rows` call sites (`:950`, `:1079`, `:1286`) go through `put_committed` over a version list; `cat.put` at `:993` commits; the dual-write interceptor at `:69` moves the target commit out from under the lock, so the commit precedes the source projection.
- `crates/replication/src/coordinator.rs` — `coordinate_write` returns the applied `VersionedValue` alongside `WriteReport` (today only counts), so `Committed.version` needs no second read.
- `crates/replication/src/record.rs` — `#[serde(default)] idempotency: Option<[u8;16]>` and `#[serde(default)] expected: Option<ExpectedVersion>` on `Put`/`Delete`, and the same two fields on `ReplicationFrame`. Additive; an old frame decodes.
- `crates/node/src/lifecycle.rs` — install the create hook only for a `production` catalog; keep the row-hook branch for the non-production catalog until T120 deletes it.
- `crates/node/src/lib.rs` — `commit_path_production` feeds `with_production`; it returns `false` until T120 arms it at the end of phase 8.

**Tests first.** `crates/node/src/commit.rs` unit tests with a stub apply: one `op_id` per call reused across both attempts; a `QuorumMiss` carries the misses; a `PlacementUnsatisfiable` dials nothing. `crates/conformance/tests/commit_path_guard.rs` skeleton asserting the uncommitted counter is zero after an ingest append and a job-driver materialization.

**Rollback.** Revert the phase. Redis still uses `RedisWriteQuorum` at this point only if phase 4 has not landed; if it has, revert the suffix.

#### Phase 3 — Definitions and placement in Raft (~5 days)

**Goal.** A survivor can describe a container and read its rows after the creating process is killed.

**Files.**

- `crates/controlplane/src/cluster.rs` — `ClusterOp::UpsertContainer`/`DropContainer`/`SetReplicaList`; `ClusterState.containers`; the apply that writes definition and generation-1 placement together; `is_replica_commit_op` and `apply_replica_commit` updated; `initial_replica_list` used by the create apply, not by the commit path. Also here: `ClusterOp::AcquireKeyLease`/`ReleaseKeyLease`, `ClusterState.key_leases`, and the apply fold — the **lease ops** land in this phase, while their enforcement is phase 9.
- `crates/controlplane/src/lib.rs` — `append_cluster_forward` for the create/drop ops; validation before the append (RFC-1123 name, type registered, mode from the definition).
- `crates/types/src/catalog.rs` — `create_from_definition` stops being the production create path; the daemon path uses the committed record. `durable_create` writes the cache from the committed record.
- `crates/query/src/catalog_exec.rs` — `ensure_container` (`:706`) and the `ENSURE` branch at `:755` become async create-or-describe through `create_container`.
- `crates/handler-s3/src/dispatch.rs` — `ensure_bucket` (`:208`) awaits an async create; WebDAV reuses it through `object_layer`.
- `crates/node/src/lifecycle.rs` — `sync_from_cluster` applies committed definitions to the catalog and committed placements to the pin source.
- `crates/node/src/quorum.rs`/`commit.rs` — `pin_replicas` reads only committed placement.

**Tests first.** `crates/spacestoraged/tests/operational_cluster_definitions.rs`: create on A, wait for B to describe it, write, `SIGKILL` A, describe and read the row on B; and a second case where a commit against a container identity with no placement row returns `PlacementUnsatisfiable` and the log shows no fabricated row.

**Rollback.** Revert the phase. `CommitReplicaList` remains the `029` op, so the pin works from whatever placement rows older code wrote; the create path returns to local plus `definitions.jsonl`.

#### Phase 4 — Redis: commit below the dispatcher (~4 days)

**Goal.** Every encoded-entry writer replicates the entry it stores, not raw client bytes, and only `SET`/`DEL` stop being special.

**Files.**

- `crates/handler-redis/src/commands/mod.rs` — `store_entry` (`:345`) and `delete_entry` become `async` and call `commit` with `lower::encode_entry`'s blob; `put_committed` for the projection. `load_entry` (`:313`) stays the decoder, and its raw-blob fallback is the FR-021 read-time migration for the old format.
- All 32 command call sites in `strings.rs`, `list.rs`, `hash.rs`, `set.rs`, `zset.rs`, `stream.rs`, `bitmap.rs`, `hll.rs` — await the new signatures.
- `crates/handler-redis/src/handler.rs` — delete `PersistentMutation` (`:33`), `PersistentRead` (`:41`), `ReadDecision` (`:49`), `WriteQuorum` (`:58`), the `write_quorum` field (`:105`), `with_write_quorum` (`:141`), and the `SET`/`DEL` arms of `quorum_before_dispatch` (`:443`, `:469`). Keep `GET` as `read_point`, which now returns the encoded entry and must be decoded before reply. `set_should_replicate` (`:64`) moves into the commit's `ExpectedVersion` mapping for `NX`/`XX`.
- `crates/node/src/handler/redis.rs`, `crates/node/src/lib.rs` — inject `Arc<dyn CommitService>`; drop `RedisWriteQuorum`.

**Tests first.** `crates/spacestoraged/tests/operational_cluster_commit.rs` gains the un-ignored `redis` case: three processes, RF 3, `SET` at `TWO`, `SIGKILL` the accepting process, `GET` at `QUORUM` on a survivor, restart, `GET` again. Plus `LPUSH`/`HSET`/`ZADD`/`EXPIRE` cases proving the non-`SET` writers replicate. Plus a unit test that a partition's raw legacy blob still decodes as a `Bytes` entry through `load_entry`.

**Rollback.** Revert the phase. Redis returns to `RedisWriteQuorum` and the raw-value path; the `067` dialect suite tells you immediately if the encode/decode split is wrong.

#### Phase 5 — PostgreSQL document rows (~6 days)

**Goal.** A committed `INSERT`/`UPDATE`/`DELETE` on a document row is readable on a survivor through `psql`.

**Files.**

- `crates/handler-postgresql/src/sql.rs` — `execute_sql_cancel_tenancy` (`:391`) gains an `async` sibling that carries the commit service; the synchronous wrapper stays for unit tests and returns `commit_requires_async` for a persistent write when a service is present. `SET LOCAL spacestorage.read_consistency` and `spacestorage.idempotency_key` are parsed into `QueryOptions`.
- `crates/handler-postgresql/src/serve.rs` — awaits the async path; the production loop no longer calls `execute_blocking`.
- `crates/query/src/engine.rs` — `PlannerEngine::execute` (`:1278`) becomes the real implementation for `Mutate`/`Ddl`; `execute_blocking` (`:278`) returns `NotSupported("commit_requires_async")` for a persistent write when a service is wired.
- `crates/query/src/catalog_exec.rs` — `object_put` (`:771`), `object_delete` (`:825`) and the `Mutate` arms go through commit then `put_committed`.
- `crates/node/src/handler/postgresql.rs` — inject the service.

**Tests first.** The `postgresql` case in `operational_cluster_commit.rs`; the multi-row case asserting commit-per-row, ack-after-all, and a partial result plus named error on row *N*; the existing `23000`/`0A000` refusals unchanged.

**Rollback.** Revert the phase. Document rows return to the local `cat.put` path under the phase-1 refusal — once T120 arms the production flag at the end of phase 8, phase 5 is not independently revertible; the revert boundary is phases 5 onward.

#### Phase 6 — Cassandra (~6 days)

**Goal.** A Cassandra row is committed as the serialized primary key plus the encoded row, with no private durable path deciding acknowledgement.

**Files.**

- `crates/handler-cassandra/src/store.rs` — `append_durable` (`:891`) is replaced by a commit at the `TableStore` boundary (shim first, per the engineering plan's §4 decision 4). The private `DriveWal` stays for schema and `system_*` only. `write`/`write_all` (`:903`, `:912`) commit before applying to the memtable.
- `crates/handler-cassandra/src/engine.rs` — remove the `Weak<CassandraEngine>` fan-out (`:227`) as a correctness mechanism; `TokenRing` (`:225`) stays an advisory planner hint; `HintStore` (`:234`) stops being required for correctness because repair comes from `read_point`; LWT leaves `write_gate` (`:232`) and uses `ExpectedVersion`.
- `crates/controlplane/src/cluster.rs` — keyspace and table schema become `ClusterOp` metadata (phase 3's container records), not a local file.
- `crates/node/src/handler/cassandra.rs` — inject the service.

**Tests first.** The `cassandra` case in the matrix; the two-coordinator LWT race asserting exactly one `applied` and one named conflict; a restart case proving the row is recovered from the committed format rather than the private WAL.

**Rollback.** Revert the suffix from phase 6. The private WAL was not deleted, only demoted, so a revert restores the old acknowledgement path without a data migration.

#### Phase 7 — S3 and WebDAV (~4 days)

**Goal.** Object writes commit; `X-SpaceStorage-Applied-Quorum` equals what was counted.

**Files.**

- `crates/handler-s3/src/dispatch.rs` — split `exec` (`:140`) into `exec_async` (writing verbs, multipart, copy, tagging converted here) and `exec` (reads). Delete `session_read_quorum_met` (`:603`) and `LIVE: u32 = 1` (`:604`); `require_read_quorum` (`:627`) asks the commit service for a `ReplicaView` or performs `read_point`. `X-SpaceStorage-Applied-Quorum` is filled from `Committed.durable_acks` / `ReadResult.acks`.
- `crates/handler-webdav/src/handler.rs` — `PUT`/`DELETE`/`MKCOL` through the same `object_layer`; the header at `:874`–`:889` is filled from the same result rather than from `opts.quorum_read`.

**Tests first.** The `s3` and `webdav` cases in the matrix; the honesty case — a `QUORUM` GET with one of three alive returns `QuorumUnsatisfiable` instead of local bytes; the applied-level case — a `ONE` request with three acks reports 3. The existing `wal_kill_reboot_reread_s3_content` and the WebDAV re-read stay green.

**Rollback.** Revert the phase. The route back is the constant, which is exactly the defect — so the revert is a deliberate regression, recorded in the phase report.

#### Phase 8 — MongoDB (~3 days)

**Goal.** `writeConcern` and `readConcern` are computed from the committed replica view.

**Files.**

- `crates/handler-mongodb/src/command.rs` — delete `LIVE_REPLICAS: u64 = 1` (`:361`); `write_concern_report` (`:382`) takes a `ReplicaView`; `majority` → `eligible_durable/2 + 1`; `w:N` above `eligible_durable` → `NotEnoughReplicas`. All 19 document-row write sites (`cat.put`/`delete_row`/`catalog.write`) commit then project. `query_options` (`:967`) already maps `readConcern: majority` to `QUORUM`; it now reaches `read_point`.
- `crates/node/src/handler/mongodb.rs`, `crates/node/src/lib.rs` — inject the service.
- `crates/node/src/lib.rs`, `crates/node/src/lifecycle.rs` — arm the daemon production flag (`commit_path_production` returns `true`) and delete the non-production row-hook branch; the conformance guard asserts the armed refusal.
- `lsid`/`txnNumber` stay refused by name (`026`).

**Tests first.** The `mongodb` case in the matrix; `effective_w: 2` on three processes; `w: 3` → `NotEnoughReplicas`; `w: 2` with two dead → the quorum error; a `readConcern: majority` read with one of three alive → the named error; the armed daemon flag in `commit_path_guard.rs`.

**Rollback.** Revert the phase. `LIVE_REPLICAS` returns and the reported `w` returns to the clamped value.

#### Phase 9 — Idempotency and `expected` version (~4 days)

**Goal.** A retry with the same token and the same bytes replays; different bytes conflict; `NX`/`XX` and Cassandra LWT are a compare, not a local read-modify-write.

**Files.**

- `crates/storage/src/version_log.rs` — `StoredVersion.token: Option<[u8;16]>` with `#[serde(default, skip_serializing_if = "Option::is_none")]`; `format_major: u32` with `#[serde(default = "one")]` and `VersionLog::load` returning `FormatTooNew` for a higher major (the FR-021 refusal, tested by `a_version_log_line_from_a_future_major_is_refused`); `append_fsync` writes both; `load` reads them; the index entry keeps the token. `VersionLog::get` already returns the whole record, so the replay reads one entry.
- `crates/replication/src/apply.rs` — `VersionedValue.token`, `same_body` includes it (two records that differ only by token are different bodies, which is what makes `op_id_conflict` correct rather than silent).
- `crates/node/src/commit.rs` — the pre-check: read `stored_version`; token match + identical encoded bytes + identical tombstone bit → return the stored `op_id`/HLC as the acknowledgement with no append; token match + different bytes → `IdempotencyConflict`; token absent → allocate and proceed. `ExpectedVersion` compare against the stored `(op_id, hlc)` before the append; mismatch → `ExpectedVersionMismatch`.
- Protocol wiring: `X-SpaceStorage-Idempotency-Key` for S3/WebDAV, `SET LOCAL spacestorage.idempotency_key` for PostgreSQL, `X-SS-Idempotency-Key` for Cassandra outside the LWT path, the session-local `IDEMPOTENCY` command for Redis (FR-008), `NX`/`XX` and LWT → `ExpectedVersion`.
- `crates/handler-mongodb/src/command.rs` — `lsid`/`txnNumber` refuse by name; ordinary writes need no token.

**Tests first.** `operational_cluster_commit.rs` retry and conflict cases for at least three surfaces; a version-count assertion that the log did not grow; a supersession case asserting the token is no longer recognized and the retry is a new operation; the two-coordinator LWT race from phase 6 re-run against the compare instead of `write_gate`.

**Rollback.** Revert the phase. The `token` field is `#[serde(default)]`, so newer lines decode on older code with the field dropped; nothing else depends on it.

#### Phase 10 — Anti-regression, observability, restore proof (~4 days)

**Goal.** The refusal and the counter are the gate; the metrics exist; acknowledged data restores onto a fresh data directory.

**Files.**

- `crates/observability/src/catalog.rs` — `spacestorage_catalog_put_uncommitted_total` (Counter), `spacestorage_quorum_failures_total` (Counter, labels `op`, `level`), `spacestorage_commit_duration_seconds` (Histogram, labels `level`, `result`); reuse `spacestorage_replication_lag_seconds` unchanged in name.
- `crates/node/src/stats.rs` / wherever the scrape is assembled — emit the lag gauge as `(greatest_known_hlc.physical_micros − applied_hlc.physical_micros) / 1e6`.
- `crates/conformance/tests/commit_path_guard.rs` — the text scan for `cat.put(`, `.delete_row(`, `put_mirrored(`, `replace_rows(` outside `#[cfg(test)]` in the six handler trees, with a file:line failure message.
- `crates/storage/src/restore.rs` — `restore_engine_before_ready` stays the one entry; `put_kv_durable_blocking` is deleted or reduced to a delegate of `commit_version`'s local apply so no second production writer exists.
- `crates/spacestoraged/tests/operational_cluster_restore.rs` — write at `TWO` through Redis, PostgreSQL, and S3, snapshot, start a **new** process on a **new** empty data directory, restore, read.

**Tests first.** The counter-zero assertion across the matrix; the US5/SC-002 two-of-three-dead `TWO` write producing `spacestorage_quorum_failures_total{op="write",level="two"}` (with the `ALL`-on-a-mixed-set case as a separately named test); `db_wal_fsync_total` growing across a durable commit; the restore test; the guard scan.

**Rollback.** Revert the phase. Metrics are additive, the restore entry is unchanged in signature, and the guard is a test.

## Project Structure

### Documentation (this feature)

```text
specs/030-unified-commit-path/
├── plan.md                    # this file
├── research.md                # Phase 0 — eleven decisions
├── data-model.md              # Phase 1 — records, layout delta, transitions
├── quickstart.md              # Phase 1 — the three-process proofs, exact commands
├── contracts/
│   ├── commit.md              # commit / read trait, errors, level arithmetic
│   ├── cluster-metadata.md    # container, placement, key-lease ops
│   ├── protocol-mapping.md    # wire construct → commit field → reported field → refusal
│   └── observability.md       # metric names, labels, types, definitions
├── spec.md
└── tasks.md                   # /speckit-tasks — not created here
```

### Source Code (repository root)

```text
Cargo.toml                          # add crates/commit to members

crates/commit/                      # NEW — DTOs + CommitService trait + ReplicaView
├── Cargo.toml
└── src/{lib.rs,view.rs}

crates/types/src/
├── catalog.rs                      # production flag, put_committed, refusal, replace_rows marker
├── definition.rs                   # ContainerDefinitionRecord (phase 0, embeds ContainerDefinition)
├── idempotency.rs                  # IdempotencyToken, ExpectedVersion (re-exported by crates/commit)
└── error.rs                        # TypeError::CommitRequiresAsync

crates/storage/src/
├── lib.rs                          # commit_version unchanged; blocking put hook retired
├── version_log.rs                  # StoredVersion.token, format_major + FormatTooNew
└── restore.rs                      # single restore entry

crates/replication/src/
├── record.rs                       # idempotency + expected on Put/Delete/Frame
├── apply.rs                        # token in VersionedValue and same_body
└── coordinator.rs                  # coordinate_write returns the applied version

crates/controlplane/src/
├── cluster.rs                      # UpsertContainer/DropContainer/SetReplicaList, containers map, key leases
└── lib.rs                          # append_cluster_forward for the new ops

crates/node/src/
├── commit.rs                       # NEW — NodeCommit: CommitService impl
├── quorum.rs                       # pin without fallback; RedisWriteQuorum deleted
├── lib.rs                          # construct and inject the service
├── lifecycle.rs                    # production flag seam (armed by T120); sync_from_cluster definitions
├── ingest_append.rs                # async commit append
├── job_driver.rs                   # put_committed + dual-write ordering
└── handler/{redis,postgresql,cassandra,s3,webdav,mongodb,syslog}.rs

crates/query/src/
├── engine.rs                       # execute becomes real; execute_blocking refuses
└── catalog_exec.rs                 # object_put/delete/ensure_container via commit

crates/handler-redis/src/{handler.rs,commands/*.rs}
crates/handler-postgresql/src/{sql.rs,serve.rs}
crates/handler-cassandra/src/{engine.rs,store.rs}
crates/handler-s3/src/dispatch.rs
crates/handler-webdav/src/handler.rs
crates/handler-mongodb/src/command.rs

crates/observability/src/catalog.rs

crates/spacestoraged/tests/
├── operational_cluster_commit.rs   # NEW — six-surface matrix
├── operational_cluster_definitions.rs  # NEW — SC-005
├── operational_cluster_restore.rs      # NEW — SC-006
└── support/cluster.rs              # existing NodePlan harness, unchanged

crates/conformance/tests/
├── os_regression_fence.rs          # pin repair
└── commit_path_guard.rs            # NEW — anti-regression scan
```

**Structure Decision**: this is the existing single Cargo workspace. The feature adds exactly one crate (`spacestorage-commit`, DTOs only) and edits types, storage, replication, control plane, node, query, six handlers, observability, and the two test trees. It does not add a Raft implementation, a second value format, a process supervisor, or a new dependency.

## Risks

1. **`std::sync::RwLock` → async blast radius.** Rejected as a design, but the risk it names is real: if any phase accidentally holds the catalog lock across an `.await`, the deadlock returns. Mitigation: the lock's critical sections only touch `HashMap`s; `cargo clippy` plus a review checklist item on every phase; `replace_rows` hydration stays on the pre-`Ready` startup path. Watch item recorded in Complexity Tracking.
2. **Tests that call `cat.put` synchronously.** Hundreds of unit tests do, and they must keep passing. Mitigation: the refusal is gated on `production`, which is `false` in `ContainerCatalog::new()`. The risk is a test that *wants* the production behaviour and forgets to flip the flag; each such test is listed in the phase that adds it.
3. **The `os_regression_fence` stale pin.** `ts_matrix_audit.rs` is pinned at `0x1e89_a3af_0c4c_9709`; the committed file hashes to `0xcf639b6f05e2e9ba`. Until phase 0 lands the repair, `cargo test -p spacestorage-conformance` is red for a reason unrelated to this feature, and every later phase's "tree green" claim is unverifiable. Phase 0 exists partly for this.
4. **First-binary profile stability.** The new path must not change the first-binary profile or `CLIENT_RELEASE`. Mitigation: the commit service is wired only where the daemon already wires a coordinator; a single-replica `ONE` commit performs one local fsync and zero dials, which is the old cost; `CLIENT_RELEASE` is untouched; the first-binary conformance run is part of every phase's exit.
5. **Interim LWW loss window for mutable collections.** The lease **ops** land in phase 3 and the **enforcement** (commit-path check, non-leader refusal, `LwwInterim`) in phase 9, so phases 4–8 commit mutable-value mutations with no lease check at all: two coordinators can whole-key-last-writer-win and lose one. From phase 9 the residual risk is only the **forwarding gap** — a mutation that lands on a non-holder is refused by name rather than routed, so the client must re-issue it against the holder named in the error. Mitigation: commit-path refusal from phase 9, `interim: LwwInterim` rendered by every reporting surface, and a lost append never reported as durably committed. Documented in `quickstart.md` and in the spec's deferred list.
6. **Turning the production flag on too early.** `ingest_append::append_log_record` and the syslog adapter acknowledged `durable: true` from a synchronous `cat.put`, and the six protocol handlers still write through the synchronous catalog until phases 4–8 convert them. If the flag flipped before those conversions, writes would return `commit_requires_async` (or ingest would silently stop being durable). Mitigation: the flag seam is built in phase 2 with the refusal verified on a production catalog, the flag itself is armed by T120 at the end of phase 8 after the last surface conversion, and phase 10 asserts the counter is zero.
7. **Redis value-format change.** The committed unit becomes the encoded entry. Old raw blobs must still read. Mitigation: `load_entry` (`commands/mod.rs:313`) already degrades a non-canonical blob to a `Bytes` payload — that is the FR-021 read-time interpretation, and it is tested in phase 4 before the phase lands.
8. **Cassandra's second data plane.** Its private WAL, token ring, hints, and in-process fan-out are the largest single conversion. Mitigation: shim at the `TableStore` boundary first, demote the private WAL rather than delete it, and keep `TokenRing` as an advisory hint so a revert needs no data migration.
9. **Phase ordering consumes the cheapest adapter last.** The engineering plan suggested MongoDB first as the cheapest async adapter. This plan lands MongoDB at phase 8 because its reported `w`/`effective w` (SC-004) must be computed from the final `Committed` shape, and computing it twice is wasted work. The cost is that the first end-to-end protocol proof arrives at phase 4 (Redis), not phase 3.
10. **`coordinate_write` returning the applied version** changes a signature used by `029`'s copy worker and by `replica_plan`. Mitigation: return a struct that carries both `WriteReport` and `Option<VersionedValue>`; `029` call sites keep reading only the report.

## Effort estimate

An estimate, not a measurement. Consistent with `docs/unified-commit-path-plan.md` §6 (~35–50 dev days), re-cut along this plan's phases.

| Phase | Content | Estimate (dev days) | Risk |
| --- | --- | --- | --- |
| 0 | Contract crate, replica-view unit tests, fence pin, ignored matrix | 1 | low |
| 1 | Catalog projection split, `commit_requires_async`, counter | 4 | medium — flag discipline |
| 2 | `NodeCommit`, injection, ingest/syslog/job-driver conversion, flag seam (armed by T120) | 4 | high — changes the coordinator return type |
| 3 | Container/placement Raft metadata, `demo/redis` removal | 5 | high — metadata compatibility |
| 4 | Redis at `store_entry`; 32 call sites async; entry not raw bytes | 4 | high — value format and async sweep |
| 5 | PostgreSQL document rows, async executor | 6 | high — synchronous PG executor |
| 6 | Cassandra `TableStore` shim, WAL/ring/hints demoted, LWT compare | 6 | high — second data plane |
| 7 | S3 + WebDAV `exec_async`, applied-level honesty | 4 | medium — sync→async in S3 |
| 8 | MongoDB write/read concern from `ReplicaView`; production flag armed (T120) | 3 | low |
| 9 | Idempotency token, `expected` compare, per-protocol wiring | 4 | medium — one more apply rule |
| 10 | Anti-regression, observability, restore proof | 4 | low |
| **Total** | | **45 (range 38–52)** | |

First useful result — a real quorum behind a non-Redis-`SET` path plus committed definitions — arrives at the end of phase 3, roughly 14 dev days in. The full six-surface matrix is green at the end of phase 8, roughly 37 dev days in.

## Traceability

| FR | Plan element | Phase | Test |
| --- | --- | --- | --- |
| FR-001 | `CommitService::commit` is the only ack path; handlers await it; `quorum_before_dispatch` write arms removed | 1, 2, 4–8 | Six-surface matrix; `commit_path_guard.rs` |
| FR-002 | Commit before projection: `put_committed` only after `Committed` returns | 1, 2 | Matrix; unit test that a failed commit leaves the projection unchanged |
| FR-003 | `production` flag; `TypeError::CommitRequiresAsync`; `execute_blocking` refusal; hooks not installed | 1, 2, 8 (T120) | `catalog.rs` unit tests; `execute_blocking` unit test |
| FR-004 | Commit request carries no `op_id`/HLC/tombstone/mode/domain/generation; the service produces them; Redis commits the encoded entry | 0, 2, 4 | Replica-view/commit unit tests; Redis `LPUSH`/`HSET` matrix cases |
| FR-005 | `Committed { container_id, key, version, durable_acks, non_durable_acks, required, applied_level, crash_durable, interim, idempotent_replay, attempts }`; handlers read it | 0, 2 | Unit test on the result shape; S3/MongoDB reporting tests |
| FR-006 | One `op_id` per `commit()` call, reused for both attempts; `apply_record` rules unchanged | 2 | `commit.rs` reuse test; `apply.rs` existing rules |
| FR-007 | Token on the committed version; replay without append; `IdempotencyConflict` | 9 | Retry/conflict/supersession tests on three surfaces |
| FR-008 | Per-protocol token carriers; MongoDB `lsid` refused by name | 9 | Per-surface token test; MongoDB refusal test |
| FR-009 | `ExpectedVersion` compare in the commit; LWT and `NX`/`XX` wired; other conditionals refused | 9, 6, 4 | Two-coordinator LWT race; `SET NX`/`XX` matrix case |
| FR-010 | `UpsertContainer`/`DropContainer` in `GroupId::Cluster` | 3 | `operational_cluster_definitions.rs` |
| FR-011 | Initial replica list committed at creation; `pin_replicas` has no fallback; `PlacementUnsatisfiable` | 3 | Definition test + `PlacementUnsatisfiable` case |
| FR-012 | `definitions.jsonl` is a cache written from the committed record | 3 | Definition test: cache-only container is not "created" |
| FR-013 | `read_point` with `ReplicaView::level_read`; one-replica `QUORUM` is the local apply | 0, 2, 9 | Replica-view unit tests; one-of-three `QUORUM` read test |
| FR-014 | Scans stay local; documented per surface; no level reported | 5, 7 | `quickstart.md` scan note; scan response has no applied-level header |
| FR-015 | `Applied-Quorum`, `effective w`, Cassandra consistency from `Committed`; `LIVE` constants deleted | 4, 6, 7, 8 | S3/WebDAV applied-level test; MongoDB `effective_w` test |
| FR-016 | `QuorumMiss`/`QuorumUnsatisfiable` name level, counts, and misses; no downgrade | 0, 2 | Two-of-three-dead write test; message assertion |
| FR-017 | Memory containers resolve the required count over `pinned_in_domain`, never wait on a persistent quorum; `crash_durable: false`; separate ack counts | 0, 2 | Replica-view memory test; memory-mode matrix case |
| FR-018 | Six surfaces commit; Redis every encoded-entry writer | 4–8 | Six-surface matrix; Redis non-`SET` cases |
| FR-019 | Ingest, syslog, job driver, dual-write commit; materialization marked non-acknowledging | 2, 10 | Counter-zero test; dual-write ordering test |
| FR-020 | Contract mountable under ClickHouse/OpenSearch/vector/timeseries without shape change | 0 | Trait compiles without engine-specific fields; no adapter added |
| FR-021 | Read-time interpretation: old raw blob decodes as `Bytes`; the version-log line carries `format_major` (`#[serde(default = 1)]`, so every existing line reads as major 1 with no rewrite) and `VersionLog::load` refuses a higher major with `FormatTooNew` | 2, 4, 9 | `load_entry` legacy-blob test; `crates/storage` test `a_version_log_line_from_a_future_major_is_refused`; version-log `#[serde(default)]` decode test |
| FR-022 | One restore entry; the local append path is no longer a production writer | 10 | `operational_cluster_restore.rs` |
| FR-023 | Production refusal active; uncommitted counter zero | 1, 2, 8 (T120), 10 | `commit_path_guard.rs` + counter assertion |
| FR-024 | Uncommitted counter, quorum-failure counter by level, lag as HLC difference, and the existing fsync timing `db_wal_fsync_total` (+ `db_wal_fsync_duration_seconds`), which stays declared in the frozen durability vector and is asserted to increment across a `TWO` commit | 10 | `contracts/observability.md`; scrape assertion in `operational_cluster_commit.rs` (`db_wal_fsync_total` grows by ≥ 1 per durable commit) and in `crates/observability/tests/catalog_golden.rs` |
| FR-025 | Deferred engines keep behaviour and report no applied level | 10 | Statement of record; no code change, verified by the guard's scope |
| FR-026 | Shipped: key lease committed in `ClusterState`, lease read on the commit path, non-leader refusal by name, `LwwInterim` marker. Deferred: forwarding to the lease holder | 9 | Lease unit test; refusal case; concurrent-mutation case asserting `LwwInterim` |

| SC | Covered by |
| --- | --- |
| SC-001 | Phase 4–8 matrix, un-ignored per surface |
| SC-002 | Phase 2 (`QuorumMiss`) + phase 0 matrix skeleton; two-dead write and one-alive `QUORUM` read |
| SC-003 | Phase 9 retry/conflict/supersession |
| SC-004 | Phase 8 `effective_w`, `NotEnoughReplicas`, two-dead; phase 7 `Applied-Quorum` |
| SC-005 | Phase 3 `operational_cluster_definitions.rs` |
| SC-006 | Phase 10 `operational_cluster_restore.rs` |
| SC-007 | Phase 1 refusal unit tests + phase 10 counter assertion |
| SC-008 | Phase 0 fence pin + every phase's `cargo test -p spacestorage-conformance [--features complete-product]` |
| SC-009 | `Deferred` section below; no ledger row is checked off |

## Complexity Tracking

One watch item. It is not a violation; it is recorded because principle II is the closest call at the pre-design gate, and the reason it passes should be reviewable rather than assumed.

| Item | Why this way | Simpler alternative rejected because |
| --- | --- | --- |
| `ContainerCatalog` keeps `std::sync::RwLock` for the row projection | Principle II forbids blocking database *request* work on worker threads. After this feature the lock protects only `HashMap` probes and inserts: the durable decision, the fsync, and every dial happen outside it, and no critical section spans an `.await`. Converting the lock type would not make a local fsync into a quorum — the defect was never the lock's flavour. | `tokio::sync::RwLock` would force every `describe`/`get`/`scan` caller in `catalog_exec`, six handlers, `admin-ui`, and SQL to become async for zero durability gain, and would still permit holding the guard across an `await` — which is the actual hazard, and it is prevented by the split, not by the lock type. An actor with a message queue would serialise every point read behind one task and need a bulk protocol for `replace_rows` hydration. |

## Deferred (not in this plan's implementation)

Do not move these to implemented when `030` goes green. Do not check off deferred rows in `docs/milestones/007-complete-product.md` or `docs/milestones/009-full-product.md`.

- Downgrading a requested level; any "best effort" read that reports the requested level.
- Idempotency token history across supersession. Tombstone compaction, including the HLC retention window.
- Background anti-entropy beyond repair attached to a `QUORUM` read; hinted handoff; cross-domain followers and promote; anti-affinity placement.
- Conditional writes beyond Cassandra LWT and Redis `NX`/`XX`: S3/WebDAV `If-Match`/`If-None-Match`, MongoDB `findAndModify`, PostgreSQL conditional forms stay refused by name.
- Element-granular commit keys for mutable collections. The key lease, its read on the commit path, the non-leader refusal, and the `LwwInterim` marker ship in phase 9; **forwarding** a mutation to the lease holder's address is deferred, and until it ships a non-leader refuses by name rather than forwarding.
- ClickHouse, OpenSearch, vector, and timeseries on the commit primitive. Only the mount point exists after phase 0.
- Stock ClickHouse and OpenSearch parity, native compression, and differential test matrices.
- Multi-process orchestration from one command; auto-bootstrap of `ControlPlane`.
- Billing and invoicing; OTLP/Kafka/syslog export; durable audit log; optional `/metrics` authentication; `/ui` browser coverage.
- MongoDB transactions, change streams, server sessions; PostgreSQL `SERIALIZABLE`; S3 lifecycle; Redis RESP3; ClickHouse `system.grants` and `KILL QUERY`; OpenSearch scripts and multi-shard create.
- A five-process or larger proof.

## Deviations from `docs/unified-commit-path-plan.md`

The spec wins where the two differ. Each row is a deliberate, reviewable difference, not an oversight.

1. **Phase order.** The engineering plan put MongoDB first (its phase 3). This plan puts Redis at phase 4 and MongoDB at phase 8, because MongoDB's reported `w` is the SC-004 acceptance surface and depends on the final `Committed` shape.
2. **`CommitRequest` identity fields.** The engineering plan's §2.1 sketch put `idempotency` and `expected` inside the request but left `op_id`/HLC implicit; this plan states explicitly that the request carries none of them (FR-004) and that the service mints them.
3. **`replace_rows`.** The engineering plan marked it `#[doc(hidden)]`. This plan additionally requires a `RowMaterialization` marker argument so a new production caller is visible at the call site, which is what FR-019's "explicitly marked non-acknowledging" asks for.
4. **Memory levels.** The engineering plan's §2.1 says memory containers give `product_defaults(1)`. This plan says a memory container resolves a requested level over its own memory replicas, which the spec's clarification makes explicit and the plan's shorthand does not.
5. **Redis idempotency carrier.** The engineering plan proposes `SET k v IDEM <key>`, which adds an option to a MUST verb. FR-008 now names the carrier itself — "a session-local `IDEMPOTENCY` command that sets the token for subsequent writes on that connection, leaving every MUST verb's grammar unchanged" — so this plan's session-local command **is** the specified behaviour, and the engineering plan's `SET k v IDEM <key>` sketch is superseded rather than an open question.
6. **Cassandra conversion depth.** The engineering plan's §4 decision 4 says "shim first, delete the private WAL second". This plan keeps the private WAL for schema and `system_*` permanently in this delivery and never deletes it, because FR-020 leaves Cassandra's engine its own until a later slice.
