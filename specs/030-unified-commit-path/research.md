# Phase 0 Research: Unified Durable Commit Path

**Feature**: `specs/030-unified-commit-path` | **Date**: 2026-12-14

Eleven decisions had to be settled before design. Each states what was chosen, why, what was rejected and why, and which requirements it satisfies. Line references were verified against the working tree at the time of planning.

The decisions are ordered so that later ones depend on earlier ones: 1 and 2 fix the concurrency shape, 3 fixes the enforcement mechanism, 4 and 5 fix record identity, 6 and 7 fix coordination and arithmetic, 8 fixes metadata, 9 fixes reads, 10 fixes the guard, and 11 is the per-surface plan.

---

## Decision 1 — Where the async commit service lives and how a handler obtains it

**Decision.** A new crate `crates/commit` (`spacestorage-commit`) holds the DTOs and the `async_trait CommitService`. It depends on `spacestorage-types`, `spacestorage-clocks`, `spacestorage-placement`, `serde`, `async-trait`, `uuid` — and on nothing that dials. **It does not depend on `spacestorage-replication`**: `Committed.version` is the neutral `CommittedVersion { op_id, hlc: HlcStamp, tombstone: bool, token: Option<IdempotencyToken> }`, `ReplicaView.pinned` is `Arc<[PinnedReplica]>` with `PinnedReplica { node_id: Uuid, durable_eligible: bool }`, and `NodeCommit` converts `VersionedValue`/`ReplicaTarget` into those at the boundary. A handler therefore links `types`, `clocks`, `placement`, and `commit` — never the replication transport. The implementation is `NodeCommit` in a new `crates/node/src/commit.rs`, the evolution of `crates/node/src/quorum.rs`.

`IdempotencyToken` and `ExpectedVersion` live in `crates/types`, beside `StorageModeChoice` and the `op_id`/HLC helpers, because `spacestorage-replication` must carry them in `Put`/`Delete`/`ReplicationFrame` and replication must not depend on `spacestorage-commit`. `crates/commit` re-exports both so a handler has one import.

A handler receives `Option<Arc<dyn CommitService>>` through its existing builder, exactly as it already receives `with_write_quorum` (`crates/handler-redis/src/handler.rs:141`) and `with_engine_handle` (`crates/node/src/lib.rs`, Cassandra registration). The node constructs one instance after the control plane opens and before handlers register. There is no global, no `static OnceLock`, no service locator.

**Rationale.** A handler crate must be able to name the trait without linking the internode transport, the storage engine, or openraft. Splitting trait from implementation does that. Constructor injection keeps each handler's dependency visible at its `with_*` call site, which is how every other node-owned capability is already supplied, and it keeps the ~200 handler unit tests compiling with `None`.

**The `spawn_blocking` / `execute_blocking` bridge.** There is none, deliberately. A handler that runs inside `spawn_blocking` or `execute_blocking` is converted to await the service. `tokio::runtime::Handle::block_on` from a worker is forbidden in this feature for two independent reasons: the caller typically holds the catalog `RwLock`, and the commit's own local apply needs the same lock, which is a guaranteed self-deadlock; and `crates/handler-s3/src/dispatch.rs:154`–`:170` already records that bare `Handle::block_on` over a `spawn_blocking` join handle deadlocks the two-worker suite. Where a synchronous façade must keep its signature for unit tests (`execute_sql_cancel_tenancy`, S3 `exec`), it carries **no** commit service and returns `commit_requires_async` for a persistent write; it never blocks on the async service. The only permitted sync→async crossing remains `spacestorage_storage::run_blocking` (`crates/storage/src/lib.rs:481`), which is the fsync path inside `commit_version` and holds no future.

**Alternatives considered.**

- `Handle::block_on` from the handler worker — rejected: deadlock, as above.
- A channel plus a dedicated writer thread, so a synchronous handler posts a request and waits on a `std::sync::mpsc` reply — rejected: same deadlock (the commit's local apply needs the catalog lock the caller holds), plus an unbounded queue, no cancellation, no timeout propagation, and a second scheduling model alongside Tokio.
- A process-global `OnceLock<Arc<dyn CommitService>>` — rejected: untestable without global state, hides the dependency, breaks the first-binary profile where no service exists, and makes it impossible for a unit test to install a stub.
- Putting the service in `crates/replication` — rejected: a handler would then link dial code (`dial_replica`, `ReplicationFrame` transport) purely to call a trait, which is the coupling CC-005 warns about.

**Satisfies.** FR-001, FR-003, FR-005, FR-018, FR-020.

---

## Decision 2 — Making the catalog write path async while `Catalog` is behind `std::sync::RwLock`

**Decision.** The lock stays `std::sync::RwLock`, and the **mutation surface is split** so no production write enters it.

- `put_committed(container_id: ContainerId, key: &[u8], encoded_value: &[u8], tombstone: bool)` is added and becomes the only production row insert. It inserts into `rows`, runs no hook, and performs no fsync — the commit already did. It takes primitives rather than `&Committed` because `crates/types` must not name a type from `crates/commit`: `commit` already depends on `types`, so a `&Committed` parameter would close a `types → commit → types` cycle.
- `put` (`crates/types/src/catalog.rs:506`), `put_mirrored` (`:549`), and `delete_row` (`:600`) return `TypeError::CommitRequiresAsync` in a production catalog and increment the uncommitted-put counter.
- `put_applied` (`:578`) and `delete_applied` (`:584`) stay as the replica-apply insert used by `apply_on_node`, documented as not reachable from a client request.
- `replace_rows` (`:397`) stays for hydration and replay only: `#[doc(hidden)]` plus a `RowMaterialization` marker argument, so a new production caller is visible at the call site.
- Read methods (`get` `:591`, `exists` `:620`, `keys` `:626`, `scan` `:634`, `describe` `:465`) are unchanged.

**Rationale.** The defect was never the lock's flavour. It was that the durable decision sat *inside* the critical section, where it could not await a dial and therefore could only fsync locally. Moving the decision out makes the critical section a pure `HashMap` operation, so the lock is never held across an `.await` and principle II is satisfied by construction rather than by discipline. A `HashMap` probe is not "database request work that blocks a worker thread" in the sense of principle II — that clause is about fsync, dials, and peer waits, all of which now live outside the lock.

**Effect on the named callers.**

- `replace_rows`: unchanged in behaviour, but now explicitly a hydration gate. It is called from `crates/node/src/lifecycle.rs:258` (pre-`Ready` hydration) and from `crates/node/src/job_driver.rs:950`, `:1079`, `:1286` (row materialization), and those job-driver sites move to `put_committed` over a version list in phase 2.
- `put_applied`: unchanged in behaviour; `note_catalog` (`crates/node/src/quorum.rs:511`) keeps calling it, because a replica apply is not a client write.
- scan/iterator callers: completely unaffected. They are read-lock probes into a `HashMap` and never awaited.

**Alternatives considered.**

- `tokio::sync::RwLock` — rejected: it forces every `describe`/`get`/`scan` caller (catalog_exec, six handlers, admin-ui, SQL, ingest, job driver) to become `async` for zero durability gain, and it still permits holding the guard across an `await`, which is the real hazard.
- A single writer actor task with channels — rejected: every point read becomes a message round trip, so read latency and ordering become a function of one task's queue depth; `replace_rows` bulk hydration would need a bulk protocol; and the actor reintroduces exactly the serialisation the leaderless data path exists to avoid.
- Immutable snapshot plus atomic pointer swap — rejected: every write clones the container's row map, making a write O(rows) in the container; it also makes `replace_rows` a full copy instead of an insert.

**Satisfies.** FR-002, FR-003, FR-023; supports FR-019.

---

## Decision 3 — How `commit_requires_async` is enforced

**Decision.** Unconditional at runtime in a production process; a constructor parameter, not a build feature and not a config key.

`ContainerCatalog` gains `production: bool`. It is `false` in `ContainerCatalog::new()` so unit tests keep today's synchronous behaviour, and `true` when the daemon builds the catalog in `crates/node/src/lifecycle.rs`. In the same change, the daemon stops installing the put and delete hooks: the `set_durable_hooks` call at `crates/node/src/lifecycle.rs:226` keeps the **create** hook only. So a production `put` has no hook and still refuses — it does not silently succeed with a missing hook.

The definition-cache path stays synchronous and is not a durable write of client bytes. `create_from_definition` (`catalog.rs:312`) may keep running the `DurableCreateHook` (which appends to `definitions.jsonl` via `append_definition_blocking`), because after phase 3 that file is a fast-start cache written from the committed record, and a container's existence is decided by `ClusterOp::UpsertContainer`, not by the cache. That is what makes the synchronous path legitimate for definitions and illegitimate for data.

**Rationale.** The spec's clarification says the refusal is "the loud detection mechanism for a missed call site". A mechanism that an operator can switch off, or that only exists in one build configuration, is not a detection mechanism. Making it a constructor parameter gives three properties at once: production is always armed, tests are unchanged, and a test that wants the production behaviour can opt into it locally.

**Alternatives considered.**

- A build feature (`--features commit-path`) — rejected: it produces two binaries, the first-binary profile would never exercise the refusal, and a missed call site would be invisible until the flag-permitted build is the production one.
- A config key (`storage.allow_uncommitted_put`) — rejected: an operator knob that silently re-opens a local acknowledgement path, which is precisely the regression the feature exists to prevent; and CC-001 makes the refusal mandatory in a production process, not advisory.
- Always refusing, including in tests — rejected: it would require rewriting hundreds of unit tests for no additional safety, and it would remove the ability to test the projection in isolation.

**Timing hazard, recorded because it is a real ordering constraint.** Turning the flag on before the non-protocol synchronous writers are converted makes `ingest_append::append_log_record` (`crates/node/src/ingest_append.rs:42`) and the syslog adapter (`crates/node/src/handler/syslog.rs:62`, `:187`) return `AppendAck { durable: false }` — a silent durability regression dressed as a false negative. The flag therefore stays `false` until T120 at the end of phase 8: phase 2 converts the non-protocol writers and builds the flag seam, and phases 4–8 convert the six protocol handlers that still write through the synchronous catalog until then. Arming it earlier would turn every protocol write into `commit_requires_async`.

**Satisfies.** FR-003, FR-012, FR-023.

---

## Decision 4 — `op_id` allocation and dedup

**Decision.** `NodeCommit::commit` allocates one `Uuid::now_v7()` and one HLC per **call**, not per replica attempt. The HLC comes from the existing `tick_hlc` (`crates/node/src/quorum.rs:365`) against `DomainClock`; the frame is built once. Both attempts of `attempt_write` (`crates/replication/src/coordinator.rs:288`) resend that frame byte for byte.

Dedup is `replication::apply_record` unchanged — the `028` FR-019/FR-020 rules, reused verbatim:

- same `op_id` and same body → `ApplyOutcome::Duplicate`, no append;
- same `op_id`, different type/key/body → `ApplyOutcome::RejectedConflict` → `op_id_conflict`, no append;
- incoming version ≤ stored with a different `op_id` → `StaleNoop`, no append;
- incoming version > stored → append, fsync, replace.

No new dedup cache, no new table. A client idempotency token (decision 5) is a **different** mechanism layered in front of this one; it does not replace `op_id`.

**Rationale.** `028` already proved this rule survives restart, WAL replay, and the loss of superseded records, because the surviving record *is* the current version of the key. Adding a second identity for the same purpose would be the parallel structure the constitution forbids. Allocating once per call rather than per attempt is what makes a lost replica acknowledgement safe to retry.

**Alternatives considered.**

- Allocating a fresh `op_id` per replica attempt — rejected: the second attempt would look like a concurrent write to the replica that already applied, producing two versions of one client operation.
- A dedicated `op_id` dedup table with a TTL — rejected: a second durable structure needing its own fsync, its own recovery, and its own retention story, for a property the version log already provides.
- Deriving `op_id` from the client request hash — rejected: two identical legitimate writes would collide into one, and a client that legitimately writes the same bytes twice must get two versions.

**Satisfies.** FR-005, FR-006.

---

## Decision 5 — Where the idempotency record lives

**Decision.** On the committed version, as one optional column: `StoredVersion.token: Option<[u8; 16]>` in `crates/storage/src/version_log.rs:13`, serialized with `#[serde(default, skip_serializing_if = "Option::is_none")]`. It lands in the same `versions.jsonl` line and the same `VersionLog` index entry as the value it acknowledged.

The replay is evaluated by the replica in `apply_on_node` **before** `apply_record`:

- token present in the frame and equal to the stored version's token, with identical encoded bytes and identical tombstone bit → return the stored `op_id` and HLC as the acknowledgement (`outcome: "duplicate"`, `durable: true`), append nothing;
- token equal, bytes differ → `idempotency_conflict`, append nothing, stored bytes untouched;
- token present but the stored version carries a different token (or none) → ordinary commit.

**Rationale.** The spec is explicit that the record "is the current committed version's token" and that "this delivery adds no token-history store". Storing it on the version is the only placement that makes supersession automatic: when a newer version replaces the key, the old token disappears with it, which produces exactly the documented loss window (a retry after an intervening write is a new operation). One structure, one fsync, one recovery path, no consistency problem between a token store and the value store.

The acknowledgement must return the **original** `op_id` and HLC, which is only possible if they are still reachable at the moment of replay. They are: they are the current version's fields.

**Compaction.** Tombstone compaction and any version pruning are deferred. When they land, pruning a version drops its token with it — which is the correct, if lossy, semantic: a token for a version that no longer exists cannot be honoured without the history store this delivery forbids. The record cannot be corrupted by compaction because it is not a second structure that could fall out of sync; the worst case is that a token stops being recognized earlier than an ideal history would allow, which is the documented behaviour.

**Alternatives considered.**

- A side `idempotency: BTreeMap<(ContainerId, Vec<u8>, Token), Ack>` on the node or on `ClusterState` — rejected: a second store with its own fsync, its own bound, its own compaction, and a window where the ack row exists but the version does not (or the reverse). It is also a token history, which the spec forbids.
- Putting the token in the WAL `kv_put` record instead of the version log — rejected: the WAL record has no `op_id` and is not the LWW authority; replay and `stored_version` read the version log.
- Encoding the token into the value prefix — rejected: it mutates the datatype's canonical encoded value (FR-004 / CC-005) and every handler would have to know about it.

**Satisfies.** FR-006, FR-007; constrains FR-009.

---

## Decision 6 — Key-level leadership for mutable collection values

**Decision.** The leadership term is committed cluster metadata, read from the applied `ClusterState` snapshot on the write path, acquired once per (container, key) rather than per write.

It lands in two phases: the **ops** (`AcquireKeyLease`/`ReleaseKeyLease`, `ClusterState.key_leases`, apply) in phase 3, and the **enforcement** (request field, commit-path check, non-leader refusal, `LwwInterim`) in phase 9. Phases 4–8 therefore commit mutable-value mutations with no lease check — the documented interim window.

New state: `ClusterState.key_leases: BTreeMap<(Uuid, Vec<u8>), KeyLease>` with `KeyLease { holder: Uuid, term: u64, expires_at_micros: u64 }`, written by `ClusterOp::AcquireKeyLease` and `ClusterOp::ReleaseKeyLease`. The lease is acquired on the first mutation of a mutable key and renewed on a cadence, through `append_cluster_forward` — the same path `pin_replicas` already uses to commit an initial replica list (`crates/node/src/quorum.rs:283`).

`CommitRequest` carries `Option<KeyLeaseTerm>`. `NodeCommit` reads the applied lease from the same `cluster_snapshot()` it already reads for placement — one snapshot read per commit, no Raft round trip per client write. `applied_placement_generation` (`crates/node/src/quorum.rs:213`) is the existing precedent for exactly this read.

A non-leader's behaviour in this delivery: if a lease exists and the term does not match, the commit is `CommitError::NotLeader { holder, term }` and the handler refuses by name (`not_leader`), naming the holder — it never forwards the mutation and never commits locally under the same key. Forwarding to the holder's `replication_address` is the deferred half (see the plan's [Deferred](plan.md#deferred-not-in-this-plans-implementation) list).

If **no** lease exists, the commit proceeds under whole-key last-writer-wins and the result carries `interim: LwwInterim`. Every reporting surface renders that flag, so two concurrent mutations are never both reported as durably committed when only one survived.

**Rationale.** The constitution (XII) says a datatype needing a single writer must request leadership from the control plane and must not assume a datatype-level primary serialises writes. Making the lease cluster metadata rather than a per-replica opinion is the only way a non-leader can *know* it is a non-leader without asking. Reading the applied snapshot rather than doing a Raft read per write keeps the write path free of a consensus hop, which CC-002 and principle II both require.

**Alternatives considered.**

- Element-granular commit keys (per list element, per hash field) — rejected for this delivery: it changes the commit unit and the Redis entry encoding, which is a larger blast radius than the feature grants, and it is explicitly deferred in the spec.
- A per-key lease acquisition via a Raft write on every mutation — rejected: one consensus round trip per client write, which contradicts "any node may coordinate" in practice and makes write latency a function of Raft liveness.
- A per-replica "I think I'm the leader" flag — rejected: that is a per-replica opinion, which the spec says leadership is not.
- Refusing all mutable-collection writes until routing is live — rejected: it would break `LPUSH`, `HSET`, `ZADD`, `XADD`, and the bitmap/HLL commands for the whole delivery, which the spec does not ask for.

**Satisfies.** FR-026.

---

## Decision 7 — Level arithmetic over the committed replica view

**Decision.** One rule, exposed as `ReplicaView::level_write(requested: Option<QuorumLevel>) -> LevelOutcome` and `ReplicaView::level_read(requested: Option<QuorumLevel>) -> LevelOutcome`, both delegating to one private `level(requested, default)`, in `crates/commit/src/view.rs`. `ReplicaView` is built by `NodeCommit` from the applied `ContainerPlacement` and the membership snapshot, reusing `replica_targets_for_placement` (`crates/node/src/quorum.rs:307`), which already computes `durable_eligible` from the member's `storage_mode` label, and narrowed to `PinnedReplica { node_id, durable_eligible }`.

Definitions:

- `pinned_in_domain` — the pinned replicas of the applied generation that are `admitted` and in the container's source `quorum_domain`. All counting is over this set, durable plus memory. Nothing else is counted.
- `eligible_durable` — the durable-eligible members of `pinned_in_domain`.
- `eligible_memory` — `pinned_in_domain` minus `eligible_durable`.
- defaults — `level_write(None)` = `product_defaults(pinned_in_domain).0`; `level_read(None)` = `product_defaults(pinned_in_domain).1` (`crates/placement/src/quorum.rs:44` returns `(write, read)`). A default point read is therefore `ONE`, never `TWO`.
- persistent/hybrid container — `required = requested.required_acks(pinned_in_domain)`, satisfiable only when `required <= eligible_durable`; `crash_durable = true`.
- memory container — the same `required` count over `pinned_in_domain`; `crash_durable = false`.
- `LOCAL_ONE`, and any level whose required count is 1, are satisfied by the coordinator's own local apply with **no peer dial**. `QUORUM`/`ONE` on one pinned replica is therefore the local apply and is reported as the applied level.
- `TWO` stays 2 even when a pinned replica is down. `ALL` is `required_acks(pinned_in_domain)` — the whole pin, **not** "everything that is eligible". With RF 3 and one memory replica, `TWO` and `QUORUM` are satisfiable (`2 <= 2`) and `ALL` is not (`3 > 2`). `ACKS(n)` above `pinned_in_domain` is `QuorumUnsatisfiable` before any dial.
- if `required > eligible_durable` for a persistent or hybrid container → `QuorumUnsatisfiable { required, eligible_durable, eligible_memory }`, and nothing is dialed. A memory container is resolved over its own `pinned_in_domain` instead, with `crash_durable = false`.

Acknowledgement accounting: only acks whose `durable` flag is `true` enter `durable_acks`; the rest enter `non_durable_acks`. Acks from a node outside the pin are discarded. A node counts once even if it answers twice. `ONE`/`LOCAL_ONE` complete on the first durable ack — a `ONE` request over three live replicas reports `applied_level = one` and `durable_acks >= 1`, never a fixed 3 — while `ALL` and `ACKS(n)` wait for their count.

**Rationale.** Every displaced implementation computed a level from something other than the committed replica list: `crates/handler-s3/src/dispatch.rs:604` from `LIVE: u32 = 1`, `crates/handler-mongodb/src/command.rs:361` from `LIVE_REPLICAS: u64 = 1`, and `crates/node/src/quorum.rs:62` from `product_defaults(pin.len())`, which counts memory replicas as if they could satisfy a durable quorum. One function removes all three and makes `CC-004` and `CC-003` checkable in one unit test. The memory split is what FR-017 asks for literally: a memory replica in a persistent container counts zero toward `required`, and its ack is reported separately rather than silently dropped.

**Alternatives considered.**

- Keep `coordinate_write`'s internal `required_acks(live)` where `live` is the pin length including memory — rejected: `coordinate_write` already refuses when `durable_live < required` (`coordinator.rs:255`), but it refuses with `Unsatisfiable` and loses the durable/non-durable split the spec requires a response to carry.
- Count the Raft voter set or the process count — rejected: `CC-004` names both explicitly.
- Compute the level in each handler — rejected: that is the current defect, and it is why three constants exist.

**Satisfies.** FR-013, FR-015, FR-017; constrains FR-005, FR-016.

---

## Decision 8 — Container definitions and placement as Raft metadata

**Decision.** Three ops on `GroupId::Cluster`, applied by the existing fold in `crates/controlplane/src/cluster.rs`:

- `UpsertContainer { definition: ContainerDefinitionRecord, initial_replicas: BTreeSet<Uuid>, replication_factor: u32, quorum_domain: String }` — apply writes the definition into `ClusterState.containers` **and** the generation-1 `ContainerPlacement` into `ClusterState.placements` in one fold. A created container therefore always has a committed placement before any data write.
- `DropContainer { container_id }` — apply removes the definition and the placement row. Row removal is the retiring path's job, not this op's.
- `SetReplicaList { container_id, replicas, replication_factor }` — the `029` `CommitReplicaList` body (`crates/controlplane/src/cluster.rs:544`) under a name that says what it does. Its generation rules are unchanged: first commit must be generation 1, a change must be `existing.generation + 1`, anything else is `PlacementGenerationChanged`; `is_replica_commit_op` (`:573`) keeps routing it through `apply_replica_commit` (`:601`).

New state: `ClusterState.containers: BTreeMap<Uuid, ContainerDefinitionRecord>` beside `placements` (`:263`). `ContainerDefinitionRecord` is declared in `crates/types/src/definition.rs` in **phase 0** — the commit and control-plane DTOs reference it — and embeds the existing `ContainerDefinition` (`:39`) rather than restating its fields: namespace, container name, `ContainerId`, type/model machine name, `definition: ContainerDefinition` (so `mode`, `multi_active`, `schema`, and `encryption: Option<EncryptionDeclaration>` keep their exact types), and the `quorum_domain` label. Phase 3 only adds it to `ClusterState.containers`.

Local projection: the existing `sync_from_cluster` path applies committed definitions into `ContainerCatalog` with `restore_container` (`catalog.rs:366`); placements are read straight out of `cluster_snapshot()`. `definitions.jsonl` and `durable_create` remain as a fast-start cache, written *from* the committed record, and are explicitly not the authority: a definition present only in the cache is not treated as created (FR-012).

`pin_replicas` (`crates/node/src/quorum.rs:230`) loses lines 261–288 — the whole "placement is missing, commit one with `container_id_for("demo","redis")`" branch. A missing placement row is `commit_requires_async`'s sibling: `PlacementUnsatisfiable`. No row is fabricated from a starter namespace or a container default.

**Rationale.** The audit's finding is exactly that a survivor can hold replicated bytes and not the definition, so `describe()` returns `NotFound` and the durability promise is unreachable. Committing the definition is necessary; committing the placement **in the same op** is what makes FR-011 achievable, because otherwise the first write still races the placement. Putting both in one fold means there is no interval where a container exists without a placement. Using the cluster group rather than a namespace group keeps one consensus log, which is what the current code has and what the constitution permits ("controllers own metadata").

**Alternatives considered.**

- Keep local creation and commit the placement lazily on first write — rejected: that is the current defect. It also means the first write cannot pin a real generation, which breaks FR-011 and the `placement_generation_changed` guarantee.
- Put definitions on `GroupId::Namespace` — rejected in this delivery: the namespace group is not written anywhere in the codebase, so introducing it here would add a second Raft group and a migration for no gain. The type exists for a later split.
- Carry the definition through the replication frames — rejected: a definition is metadata, and CC-002 forbids client bytes as Raft payload while this would put metadata on the data plane; it would also make every replica a writer of definitions.
- A separate `CreateContainer` and `SetReplicaList` as two ops — rejected: two appends mean an interval with a container and no placement, which is the race the feature removes.

**Satisfies.** FR-010, FR-011, FR-012.

---

## Decision 9 — Read levels on point reads

**Decision.** `CommitService::read_point(ReadRequest { namespace, container, key, level: Option<QuorumLevel> }) -> Result<ReadResult, CommitError>`. `NodeCommit` calls the existing `coordinate_read_pinned` with `ReplicationFrame::Read`, then reports `ReadResult { value, tombstone, durable_acks, required, non_durable_acks, applied_level, version }`.

Counting: a replica's `ReplicaAck` counts when `ok: true`, which is either an explicit value or an explicit absence — full-value acks already on the wire. This delivery adds **no** digest-only repair frame; read-repair stays the `028` path, which resends the observed winner with its stored `op_id` and HLC and mints nothing.

Engine entry point: `PlannerEngine::execute` (`crates/query/src/engine.rs:1278`) is the real implementation and holds `commit: Option<Arc<dyn CommitService>>`. A `KeyGet`/`ObjectGet` whose effective `options.quorum_read` is not `ONE`/`LOCAL_ONE` goes to `read_point`; otherwise it reads the local projection. `catalog_exec::object_get` (`crates/query/src/catalog_exec.rs:792`) remains the local read.

Scans stay local. `object_scan` (`catalog_exec.rs:848`) and the SQL scan path take no level and never report one (FR-014). `LOCAL_ONE` in a follower domain is served from the local applied replica and may be stale; a stronger level forwards to the source domain per `012`.

**Rationale.** The spec's rule is "a requested level must be satisfied by real acknowledgements or fail". A `QUORUM` read that returns local bytes while reporting `QUORUM` is worse than a failure, and that is what `crates/handler-s3/src/dispatch.rs:627` does today. Routing only the non-trivial levels keeps the product default (`ONE`) on the cheap path — which is also what keeps the single-node no-dial rule and the `LOCAL_ONE` follower case intact.

**Alternatives considered.**

- Digest / XOR read-repair so a `QUORUM` read transfers one digest per replica instead of a value — deferred: a new frame, a new correctness surface, and the spec only requires counted acknowledgements. Recorded as a later optimisation, not a gap.
- Route every `GET` through the coordinator, including at `ONE` — rejected: a single-replica `ONE` read is the local projection; dialing it would add a network hop to the default read and would break the `028` single-node "no dial" behaviour and the `LOCAL_ONE` follower-domain read.
- Trust the local projection for scans but report the requested level — rejected explicitly by FR-014 and FR-016.

**Satisfies.** FR-013, FR-014, FR-015.

---

## Decision 10 — The anti-regression mechanism

**Decision.** Two mechanisms at different strengths.

**Runtime (hard).** With `production == true`, `put`/`put_mirrored`/`delete_row` return `TypeError::CommitRequiresAsync` and increment `spacestorage_catalog_put_uncommitted_total{op}`. A process test asserts the counter is zero across the six-surface matrix (SC-007).

**Source scan (soft, compile-adjacent).** `crates/conformance/tests/commit_path_guard.rs` walks `crates/handler-{redis,postgresql,cassandra,s3,webdav,mongodb}/src` and fails, listing `file:line`, when it finds `cat.put(`, `.delete_row(`, `put_mirrored(`, or `replace_rows(` outside a `#[cfg(test)]` block. It is a text scan, not a custom lint, and it catches the case a runtime counter misses: a call site on a path no process test exercises.

**Rationale.** FR-023 asks for a *live* refusal plus an observable counter; SC-007 asks the counter be zero. Those two are served by the runtime mechanism. FR-019 and the "dual-write target before source" rule are about ordering on paths that may not be exercised by a process test, which the scan covers. Neither mechanism alone is sufficient, and both are cheap.

**Alternatives considered.**

- `clippy.toml` `disallowed-methods` for `ContainerCatalog::put` — rejected: it fires in the hundreds of legitimate unit tests, cannot be scoped to production paths, and sees only the method name, not the catalog's production flag.
- Making `put` `pub(crate)` — rejected: handlers live in other crates and legitimately call it under `#[cfg(test)]`; the visibility change would force a test-only re-export, which is the same compromise with more ceremony.
- A custom rustc lint or a proc-macro attribute — rejected: a compiler plugin is not justified for four call patterns in six crates, and it would add a build dependency.

**Satisfies.** FR-019, FR-023, FR-024; SC-007.

---

## Decision 11 — Conversion order and per-protocol specifics

**Decision.** Phases 4–8 convert one surface each, in this order and with these specifics. The order is by blast radius and by which surface proves the primitive fastest; each phase is gated by an un-ignored case in `crates/spacestoraged/tests/operational_cluster_commit.rs`.

**Redis (phase 4).** Convert at `SessionState::store_entry` (`crates/handler-redis/src/commands/mod.rs:345`) and `SessionState::delete_entry`, the single encode point all 23 `store_entry` and 9 `delete_entry` call sites pass through. The committed unit becomes `lower::encode_entry`'s blob, which is what makes FR-004's "the encoded entry is the unit, not the client string" true and removes the recorded divergence where the coordinator stored an entry and the replica stored a raw value (`crates/handler-redis/src/handler.rs:461` sends `args[1]`). `quorum_before_dispatch` (`:432`) loses its `SET` and `DEL` arms; `GET` stays and reads through `read_point`, decoding the entry before reply. `set_should_replicate` (`:64`) becomes the `NX`/`XX` → `ExpectedVersion` mapping, and the idempotency token arrives through the session-local `IDEMPOTENCY` command that FR-008 specifies (superseding the engineering plan's `SET … IDEM` sketch). `WriteQuorum`, `PersistentMutation`, `PersistentRead`, `ReadDecision`, and `RedisWriteQuorum` are deleted. Because `store_entry` and `delete_entry` are currently synchronous and every command calls them synchronously, they become `async` — 32 call sites across `strings.rs`, `list.rs`, `hash.rs`, `set.rs`, `zset.rs`, `stream.rs`, `bitmap.rs`, `hll.rs` are awaited. That is the single largest mechanical diff in the feature and it is why Redis is phase 4 rather than phase 8.

**PostgreSQL document rows (phase 5).** `execute_sql_cancel_tenancy` (`crates/handler-postgresql/src/sql.rs:391`) gains an `async` sibling carrying the service; the synchronous wrapper stays for unit tests and refuses a persistent write. `serve.rs` awaits. `Mutate`/`Ddl` from the planner commit, then `put_committed`. Multi-row `INSERT`/`UPDATE` commits per row and acknowledges after all rows; a failure on row *N* returns the partial result plus a named error and adds no cross-row atomicity. `SET LOCAL spacestorage.read_consistency` and `spacestorage.idempotency_key` map into `QueryOptions`.

**Cassandra (phase 6).** Shim at the `TableStore` boundary first: `append_durable` (`crates/handler-cassandra/src/store.rs:891`) is replaced by a commit whose key is the serialized primary key and whose value is today's encoded row. The private `DriveWal` stays for schema and `system_*` — it is not deleted, only demoted from the acknowledgement path. The `Weak<CassandraEngine>` in-process fan-out (`crates/handler-cassandra/src/engine.rs:227`) stops being a correctness mechanism; `TokenRing` (`:225`) stays an advisory planner hint; `HintStore` (`:234`) stops being required because repair comes from `read_point`; LWT leaves `write_gate` (`:232`) and becomes `ExpectedVersion`. Keyspace and table schema become container metadata (phase 3).

**S3 and WebDAV (phase 7).** `exec` (`crates/handler-s3/src/dispatch.rs:140`) splits into `exec_async` for writing verbs and `exec` for reads; multipart, copy, and tagging move to `exec_async` in this phase. `session_read_quorum_met` (`:603`) and `LIVE: u32 = 1` (`:604`) are deleted; `require_read_quorum` (`:627`) either reads the `ReplicaView` or performs `read_point`. `X-SpaceStorage-Applied-Quorum` is filled from the counted acks. WebDAV shares `object_layer`, so its `PUT`/`DELETE`/`MKCOL` follow automatically and the header at `crates/handler-webdav/src/handler.rs:874`–`:889` is filled from the same result instead of from `opts.quorum_read`.

**MongoDB (phase 8).** `LIVE_REPLICAS: u64 = 1` (`crates/handler-mongodb/src/command.rs:361`) is deleted; `write_concern_report` (`:382`) takes a `ReplicaView`; `majority` → `eligible_durable / 2 + 1`; `w: N` above `eligible_durable` → `NotEnoughReplicas`. All 19 document-row write sites commit, then project. `query_options` (`:967`) already maps `readConcern: majority` to `QUORUM`; it now reaches `read_point`. `lsid`/`txnNumber` stay refused by name.

**Rationale for the order.** Redis first because it has the widest call-site count and the format divergence, so it must land while the primitive is fresh. PostgreSQL next because its synchronously-designed executor is the second-largest blast radius and it is the acceptance surface most clients use. Cassandra third because it is a genuine second data plane and benefits from two completed conversions. S3/WebDAV fourth because the `exec`/`exec_async` split is mechanical once `PlannerEngine::execute` is real (phase 5). MongoDB last because its reported `w` is SC-004's acceptance surface and must be computed from the final `Committed` shape. This differs from `docs/unified-commit-path-plan.md` §3, which put MongoDB first; the difference and its reason are recorded in the plan's [Deviations](plan.md#deviations-from-docsunified-commit-path-planmd) table.

**Alternatives considered.**

- Convert all six at once behind one flag — rejected: no phase would be independently verifiable and a failure in, say, the Cassandra shim would block five finished surfaces.
- Convert Redis only at the five verbs the spec names (`SET`, `DEL`, `GET`, `LPUSH`, `HSET`) — rejected: the other 27 call sites would keep a private acknowledgement path, which is the defect FR-018 names.
- Leave Cassandra's private WAL as its durable record and add a coordinator on top — rejected: two durable records per write, two restore formats, and FR-022's "a second, purely local append format must not remain as a production writer".

**Satisfies.** FR-004, FR-005, FR-008 (Redis carrier), FR-015, FR-016, FR-018, FR-019, FR-021, FR-025.

---

## Decision 12 — Key-lease Raft forwarding when the CQL/Redis coordinator is not the cluster Raft leader

**Decision.** Mutable-key coordination (`LPUSH`, Cassandra LWT, Redis `NX`/`XX` with leadership) acquires a per-key lease through `NodeCommit::ensure_key_lease_inner` (`crates/node/src/commit.rs`). The coordinator polls `cluster_snapshot()` for an existing lease, then calls `append_cluster_forward(AcquireKeyLease)` when it needs to win the lease. When forward fails because this process is not the cluster Raft leader, the loop **does not** treat that as immediate failure: it sleeps 5 ms, re-reads the snapshot, and returns `Ok` if a peer's lease entry now satisfies the holder/term fence. The outer `ensure_key_lease` wraps the inner future in `tokio::time::timeout(KEY_LEASE_ACQUIRE_TIMEOUT)` where `KEY_LEASE_ACQUIRE_TIMEOUT` is **750 ms**.

**Bounded failure behaviour.**

- **`key_lease_conflict`** on forward → immediate `CommitError::NotLeader { holder, term }` (another holder won the race).
- **Snapshot fast-path** → return when the holder/term matches without appending.
- **Forward `Ok`** → wait for apply, then `assert_active_key_lease`.
- **Forward error (not leader / transient)** → poll snapshot until deadline; on timeout return `CommitError::Storage("key_lease_acquire_timeout")` or the last forward error string.
- **Outer timeout** → `key_lease_acquire_timeout` even if the inner loop is still polling.

This is a **workaround** for openraft apply visibility across processes: a non-leader coordinator cannot append the lease op itself, but it may still coordinate once cluster metadata shows the lease. Replacing polling with a subscription hook is **out of scope** unless an operational test demonstrates lease loss or liveness failure under this loop.

**Satisfies.** FR-026 (mutable-key leadership), Cassandra LWT / Redis conditional paths in phase 9.

---

## Resolved unknowns from Technical Context

No `NEEDS CLARIFICATION` remains. The four items the spec explicitly left to `/speckit-plan` are:

| Open item | Resolved as |
| --- | --- |
| Exact test names | `operational_cluster_commit.rs` (six-surface matrix), `operational_cluster_definitions.rs` (SC-005), `operational_cluster_restore.rs` (SC-006), `crates/conformance/tests/commit_path_guard.rs` (SC-007). |
| The commit crate's module layout | `crates/commit/src/lib.rs` (DTOs, `CommitService`, `CommitError`) and `crates/commit/src/view.rs` (`ReplicaView`, `LevelOutcome`, level arithmetic). |
| CLI or admin command names | None added. Container create/drop keeps the existing admin surface; the new `ClusterOp` variants are reached through the existing `append_cluster_forward`, not a new CLI verb. |
| Where key-level leadership is stored | `ClusterState.key_leases`, read from the applied snapshot on the commit path (decision 6). |
