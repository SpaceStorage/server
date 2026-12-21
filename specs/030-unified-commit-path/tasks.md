---
description: "Task list for the unified durable commit path (030)"
---

# Tasks: Unified Durable Commit Path

**Input**: Design documents from `specs/030-unified-commit-path/`

**Prerequisites**: `plan.md`, `spec.md`, `research.md`, `data-model.md`, `contracts/`, `quickstart.md`

**Tests**: Every phase writes its failing test tasks **before** the code task they guard, including one failing test task per assertion that used to be folded into a code task. Process acceptance is real `spacestoraged` processes spawned through `crates/spacestoraged/tests/support/cluster.rs` (`NodePlan`, `Cluster::spawn_all`, `sigkill`, `restart`, `wait_ready`). Unit tests of encoding, apply, options parsing, and level arithmetic are necessary and are **not** substitutes. A process case created `#[ignore]`d in phase 0 is un-ignored in the phase that makes it pass; that un-ignore is an explicit task, and its reason string is rewritten to name the phase that owns it.

**Organization**: One phase per implementation phase of `plan.md` (0–10). Phases 0–3 are strictly ordered. Phases 4–8 are one protocol surface each, ordered by blast radius, and are independently revertible once phase 3 has landed. Phase 9 depends on 2 and on the protocol phases it wires `expected` into. Phase 10 depends on everything. `[P]` marks independent files only — two tasks that both edit `crates/spacestoraged/tests/operational_cluster_commit.rs` are never `[P]` together.

## Format: `[ID] [P?] [Story] Description`

- **[P]**: Different files, no dependency on an incomplete task in the same phase
- **[Story]**: `US1` (acknowledged write readable on a survivor, P1), `US2` (honest levels and idempotent retries, P1), `US3` (definitions and placement cluster-wide, P2), `US4` (restore on a fresh data directory, P2), `US5` (observability and the anti-regression gate, P3); `[SETUP]` and `[GATE]` where no story owns the task
- Every task names at least one concrete file path and states its acceptance check

## Path Conventions

- Workspace root: `server/` (this repo)
- Crates touched: `crates/commit/` (new), `crates/types/`, `crates/storage/`, `crates/replication/`, `crates/controlplane/`, `crates/node/`, `crates/query/`, `crates/observability/`, `crates/handler-{redis,postgresql,cassandra,s3,webdav,mongodb}/`, `crates/conformance/`, `crates/spacestoraged/`
- Process test binaries: `crates/spacestoraged/tests/operational_cluster_commit.rs`, `operational_cluster_definitions.rs`, `operational_cluster_restore.rs` (Cargo test auto-discovery; no `[[test]]` entry is needed)

---

## Phase 0 — Contract and failing tests first

**Goal.** Land the neutral contract and the tests that define success, so every later phase has a red-to-green target and no phase invents its own DTO.

**Rollback boundary.** Revert the new crate, the two `types` modules, and the fence pin. Nothing depends on any of them yet.

### Scaffolding

- [X] T001 [SETUP] Add `crates/commit` to the workspace `members` list in `Cargo.toml`, create `crates/commit/Cargo.toml` (`spacestorage-types`, `spacestorage-clocks`, `spacestorage-placement`, `serde`, `async-trait`, `uuid` only — **never** `spacestorage-replication`, `spacestorage-storage`, or `spacestorage-node`) and a placeholder `crates/commit/src/lib.rs`; Check: `cargo build -p spacestorage-commit` succeeds and `cargo tree -p spacestorage-commit` shows no replication, storage, or control-plane dependency
- [X] T002 [SETUP] Write the failing level unit tests in `crates/commit/src/view.rs` (`#[cfg(test)]`) over `PinnedReplica { node_id, durable_eligible }` and `pinned_in_domain`: RF 1 `QUORUM` is the local apply with zero dials; RF 3 `TWO` is 2; RF 3 `QUORUM` is 2; all-durable RF 3 `ALL` is 3; `ACKS(4)` on 3 is `QuorumUnsatisfiable`; a mixed set with one memory replica keeps `eligible_durable = 2` so `TWO`/`QUORUM` are satisfiable and `ALL` (3 > 2) is **unsatisfiable**; `level_read(None)` at RF 3 is `ONE` and `level_write(None)` is the write default; a memory container gives `crash_durable = false` and required 0; a `ONE` request over three live replicas completes with `durable_acks >= 1`; Check: `cargo test -p spacestorage-commit` fails (unimplemented body), and each case is a separate named test
- [X] T003 [GATE] Repair the `021-time-series` fence pin for `ts_matrix_audit.rs` in `crates/conformance/tests/os_regression_fence.rs` from `0x1e89_a3af_0c4c_9709` to the verified `0xcf63_9b6f_05e2_e9ba` (`fnv1a64` of the committed `crates/conformance/tests/ts_matrix_audit.rs` bytes); Check: `cargo test -p spacestorage-conformance --test os_regression_fence` is green and no other pin changes
- [X] T004 [US1] Create `crates/spacestoraged/tests/operational_cluster_commit.rs` as the skeleton of the **nine**-case matrix over `crates/spacestoraged/tests/support/cluster.rs`: six surface cases (`three_process_redis`, `three_process_postgresql`, `three_process_cassandra`, `three_process_s3`, `three_process_webdav`, `three_process_mongodb`), plus `lost_second_ack`, `memory_mode`, and `PlacementUnsatisfiable`; every case `#[ignore = "un-ignored in phase N: <case>"]` naming its owning phase, and every write case asserting the write/`SIGKILL`/`QUORUM`-read-before-restart/read-after-restart shape of `quickstart.md` §2; Check: `cargo test -p spacestoraged --test operational_cluster_commit` compiles and reports all nine cases ignored

### The neutral types and the contract

- [X] T005 [SETUP] Declare `IdempotencyToken([u8; 16])` and `ExpectedVersion { Absent, AnyPresent, Exact { op_id: Uuid, hlc: HlcStamp } }` in `crates/types/src/idempotency.rs` with serde and the validating constructor/`Display` the contract needs, re-exported from `crates/types/src/lib.rs`; they live in `types` because `spacestorage-replication` must carry them in `Put`/`Delete`/`ReplicationFrame` and must not depend on `spacestorage-commit`; Check: a serde round-trip test covers both types, a malformed token length is refused, and `cargo build -p spacestorage-types -p spacestorage-replication` succeeds without a new dependency
- [X] T006 [SETUP] Add `ContainerDefinitionRecord` to the existing `crates/types/src/definition.rs` beside `ContainerDefinition` per `plan.md` (namespace, container name, `ContainerId`, type/model machine name, `StorageModeChoice`, optional schema, `multi_active`, `definition: ContainerDefinition` embedded verbatim, `quorum_domain`) and re-export it from `crates/types/src/lib.rs`; Check: a serde round-trip test covers it, the record embeds `ContainerDefinition` rather than restating `mode`/`schema`/`encryption`, and `ContainerDefinition`'s own encoding is unchanged
- [X] T007 [SETUP] Declare the DTOs in `crates/commit/src/lib.rs` exactly per `contracts/commit.md` §2 and `data-model.md` §1–§2: `Mutation`, `CommitRequest` (no `op_id`/HLC/tombstone/mode/domain/generation field — their absence is the contract), `Committed` whose `version: CommittedVersion { op_id, hlc: HlcStamp, tombstone, token: Option<IdempotencyToken> }`, `Interim`, `ReadRequest`, `ReadResult`, `KeyLeaseTerm`, `ReplicaView { pinned: Arc<[PinnedReplica]>, .. }` with the neutral `PinnedReplica { node_id: Uuid, durable_eligible: bool }`, `LevelOutcome`, and the closed `CommitError` enum with the eleven variants of `contracts/commit.md` §3 and their exact stable `Display` strings; `pub use spacestorage_types::{ExpectedVersion, IdempotencyToken}` and declare no copy of them here; Check: `cargo test -p spacestorage-commit` compiles, a serde round-trip test covers `CommitRequest`/`Committed`, a test asserts every `CommitError` `Display` string, and no replication type is named
- [X] T008 [SETUP] Declare the object-safe `CommitService` trait (`commit`, `read_point`, `replica_view`, `create_container`, `drop_container`) with `#[async_trait]` in `crates/commit/src/lib.rs`, re-exported so `Arc<dyn CommitService>` type-checks with no associated type and no generic method; Check: a unit test in `crates/commit/src/lib.rs` binds `let _: Arc<dyn CommitService>` and the crate still has no field or method naming any engine (FR-020's mountability proof)
- [X] T009 [SETUP] Implement `ReplicaView::level_write(requested)` and `level_read(requested)` in `crates/commit/src/view.rs`, both delegating to one private `level` per `contracts/commit.md` §4 rules 1–8 in order, counting only `pinned_in_domain`, splitting `eligible_durable`/`eligible_memory`, taking defaults from `product_defaults(pinned_in_domain).0` for writes and `.1` for reads, and using the existing `QuorumLevel::required_acks` from `crates/placement/src/quorum.rs`; Check: all T002 tests green, including the mixed-set `ALL` refusal and `level_read(None)` = `ONE`, and `cargo test -p spacestorage-commit` is green

**Exit criteria**: `cargo test -p spacestorage-commit` green (DTO round-trip, error strings, `level_write`/`level_read` arithmetic); `cargo test -p spacestorage-conformance --test os_regression_fence` green against the repaired `0xcf639b6f05e2e9ba` pin; `cargo test -p spacestorage-conformance` green (SC-008 gate repair landed); the **nine** matrix cases exist and are all `#[ignore]`d; no task marked `[X]` that is not actually done.

---

## Phase 1 — Catalog projection split and `commit_requires_async`

**Goal.** Make the synchronous catalog path structurally unable to be a durable write, without changing any protocol reply.

**Rollback boundary.** Revert the phase. No protocol reply changed, so a revert is invisible to clients.

The production flag stays **`false`** in the daemon for this whole phase (T015 sets it from configuration but keeps it `false`; only T120 flips it at the end of phase 8). Flipping it before phase 2's conversions would make `ingest_append` and syslog acknowledge `durable: false`; flipping it before phases 4–8 would turn every protocol handler's still-synchronous write into `commit_requires_async`.

### Tests first

- [X] T010 [US1] Write the failing catalog unit tests in `crates/types/src/catalog.rs`: a `production` catalog refuses `put`, `put_mirrored`, and `delete_row` with `commit_requires_async` and leaves `rows` byte-identical; a non-production catalog keeps today's behaviour; `put_committed` inserts a row and runs no durable hook; `replace_rows` does not compile without the `RowMaterialization` marker; Check: each assertion is a separate named test and the suite fails against the current code
- [X] T011 [US5] Write the failing positive-control test `an_uncommitted_put_in_a_production_process_is_counted` in `crates/types/src/catalog.rs`: one refused `put` moves the catalog's process-local counter from 0 to 1; Check: test fails (no counter exists yet) and names the counter accessor it expects

### Implementation

- [X] T012 [US1] Add `TypeError::CommitRequiresAsync` with `Display` `commit_requires_async` in `crates/types/src/error.rs`; Check: the `Display` string is asserted by a unit test and no other variant's string changes
- [X] T013 [US1] Split the catalog mutation surface in `crates/types/src/catalog.rs`: `production: bool` (`false` in `ContainerCatalog::new()`), the `CommitRequiresAsync` return in `put`/`put_mirrored`/`delete_row`, `put_committed(container_id, key: &[u8], encoded_value: &[u8], tombstone: bool)` taking those four primitives and never a `&Committed` (so `types` gains no dependency on `spacestorage-commit`), the `RowMaterialization` marker argument gated on `replace_rows` (`#[doc(hidden)]`, documented non-acknowledging), and doc comments marking `put_applied`/`delete_applied` as replica-apply only; Check: T010 green, `rows` unchanged after a refusal, and `put_committed` performs no hook and no fsync
- [X] T014 [US5] Add the process-local `AtomicU64` uncommitted-put counter with a `note_uncommitted_put` increment at the refusal site and a read accessor, in `crates/types/src/catalog.rs`, with no registry or metrics dependency; Check: T011 green and a refused call is counted even when the caller discards the error
- [X] T015 [US1] In `install_daemon_durable_hooks` (`crates/node/src/lifecycle.rs`) give a `production` catalog the create hook only and keep the row hooks on the non-production catalog (deleted by T120), and set `production` from the daemon configuration, keeping it `false` for this phase; Check: `cargo test -p spacestorage-node` green and a daemon-path unit test asserts a production catalog has no put hook installed
- [X] T016 [US1] Mark `durable_put_hook` and `delete_kv_durable_blocking` in `crates/storage/src/lib.rs` `#[deprecated]` with the phase-10 removal as the note, and document `note_catalog` in `crates/node/src/quorum.rs` as a replica-apply projection insert (keep `put_applied`; rename to `put_replicated` only if the rename stays inside the phase); Check: `cargo build -p spacestorage-storage -p spacestorage-node` emits the deprecation only at the non-production call sites

**Exit criteria**: `cargo test -p spacestorage-types catalog` green (refusal, `put_committed`, marker, counter 0→1); `cargo test -p spacestorage-node` green; `cargo test -p spacestorage-conformance` green with the daemon's production flag still `false`; process behaviour unchanged (no protocol reply diff); no task marked `[X]` that is not actually done.

---

## Phase 2 — `NodeCommit`, coordinator wiring, and the first conversions

**Goal.** One commit service, wired into the node, and every non-protocol synchronous writer converted. The refusal machinery, the production-catalog shape and the daemon flag seam are built and verified here; the daemon flag stays `false` until T120 at the end of phase 8, because the six protocol handlers still write through the synchronous catalog until phases 4–8 convert them.

**Rollback boundary.** Revert the phase. If phase 4 has already landed, revert the suffix from phase 2 onward, because the temporary Redis adapter is shared.

### Tests first

- [X] T017 [US1] Un-ignore `lost_second_ack` in `crates/spacestoraged/tests/operational_cluster_commit.rs` and give it its body: RF 3, `TWO`, the second durable acknowledgement is lost after the commit returns (one acking replica is `SIGKILL`ed before the reply is rendered), the committed value is still readable at `QUORUM` on the survivor, and no rollback occurs; the same-token replay half is completed where the token exists (T091); the accepting surface is Redis through the temporary `CommitWriteQuorum` adapter over `NodeCommit`; Check: the case fails before T024 and is green afterwards
- [X] T018 [US1] Write the failing `NodeCommit` unit tests in `crates/node/src/commit.rs` against a stub apply: one `op_id` and one HLC are allocated per `commit()` call and both replica attempts resend the same frame; a `QuorumMiss` carries the misses, level, required, and the counted acks; `PlacementUnsatisfiable` performs zero dials; `durable_acks >= required` and `durable_acks + non_durable_acks <= pinned` hold on every `Ok`; `ONE`/`LOCAL_ONE` completes on the first durable ack instead of waiting for the last replica, while `ALL`/`ACKS(n)` wait for their count; a request that names no level resolves through `level_write(None)` for a write and `level_read(None)` for a point read, so a default read is never `TWO`; Check: tests fail against the stub and each property is its own named test
- [X] T019 [P] [US1] Write the failing dual-write ordering test in `crates/node/src/job_driver.rs`: the interceptor commits the target before it writes the source projection, asserted by call order against a recording stub service; Check: test fails on the current dual-write path
- [X] T020 [P] [US5] Write the failing `the_matrix_leaves_no_uncommitted_put` skeleton in `crates/conformance/tests/commit_path_guard.rs`: a positive control (in the daemon's production configuration, one deliberately attempted synchronous persistent put moves the uncommitted counter from 0 to 1) followed by the assertion that after an ingest append, a syslog append, and a job-driver materialization the counter is absent-or-zero; the positive control is what stops absence passing vacuously; Check: the skeleton fails before T027–T029 (the converted paths still write through the catalog), and the positive control runs on a production catalog so it moves the counter from 0 to 1
- [X] T021 [P] [US2] Write the failing decode test for the frame extension in `crates/replication/src/record.rs`: a frame and a `Put`/`Delete` written without `idempotency` and `expected` decode with both `None`, and a frame carrying both round-trips; Check: test fails until the fields exist, and the old-frame case is asserted from a literal pre-change JSON line

### Implementation

- [X] T022 [US1] Change `coordinate_write` in `crates/replication/src/coordinator.rs` to return the applied `VersionedValue` alongside `WriteReport` (`Option<VersionedValue>` in a result struct, so `029` call sites in `crates/node/src/replica_plan.rs` keep reading only the report); Check: `cargo test -p spacestorage-replication` green and the `029` copy-worker tests compile unchanged
- [X] T023 [US2] Add `#[serde(default)] idempotency: Option<IdempotencyToken>` and `#[serde(default)] expected: Option<ExpectedVersion>` (both imported from `spacestorage_types::idempotency`) to `Put`/`Delete` and to `ReplicationFrame` in `crates/replication/src/record.rs` (additive only; semantics land in phase 9); Check: T021 green and `crates/replication` gains no dependency on `spacestorage-commit`
- [X] T024 [US1] Implement `NodeCommit` in `crates/node/src/commit.rs` as `CommitService`: resolve the container id from committed metadata, `pin_replicas` without the fallback, tick one HLC, allocate one `op_id`, resolve the requested level through `level_write` for a commit and `level_read` for a point read on the `ReplicaView` rather than a default constant, build one frame, call `coordinate_write_pinned`, convert the replication `VersionedValue`/`ReplicaTarget` into `CommittedVersion`/`PinnedReplica` at the boundary, re-read the applied generation before dialing and before returning, call `project_committed` only after success, and return `Committed`; also implement `read_point` over `coordinate_read_pinned` and `replica_view` over the applied placement plus `replica_targets_for_placement`; `create_container`/`drop_container` return `ContainerNotCommitted` until T039; Check: T018 green, `cargo test -p spacestorage-node commit` green, and `crates/commit` still has no replication dependency
- [X] T025 [US1] Construct `Arc<dyn CommitService>` in `crates/node/src/lib.rs` after the control plane opens and before handlers register, using the same injection shape as `with_engine_handle` with no global and no `OnceLock`, and pass it to the handlers that gain one in phases 4–8; Check: a node-level test asserts the service is present when the control plane opened and `None` in the first-binary profile
- [X] T026 [US1] Delete `RedisWriteQuorum` and its `WriteQuorum` implementation from `crates/node/src/quorum.rs`, keeping `apply_on_node`, `pin_replicas`, `replica_targets_for_placement`, `tick_hlc`, and `install_replication_apply`, and replace it with a temporary `CommitWriteQuorum` adapter over `CommitService` marked `#[deprecated(note = "030 phase 4 deletes it")]` so the Redis handler's `WriteQuorum` trait still has an implementation until T053; Check: `cargo test -p spacestorage-node` and the Redis handler tests are green, and no `RedisWriteQuorum` symbol remains
- [X] T027 [US1] Convert `crates/node/src/ingest_append.rs`: `append_log_record` becomes `async` and commits through the service, `append_fn` returns an async append future, and `AppendAck.durable` is the commit result rather than a local append; Check: `cargo test -p spacestorage-node ingest` green and an ingest append returns `durable: true` only when the commit returned `Ok`
- [X] T028 [P] [US1] Await the async append in `crates/node/src/handler/syslog.rs` at both call sites (`:62`, `:187`) with no `block_on` and no catalog lock held across the await; Check: `cargo test -p spacestorage-node syslog` green
- [X] T029 [US1] Convert `crates/node/src/job_driver.rs`: the `replace_rows` sites (`:950`, `:1079`, `:1286`) go through `put_committed` over a version list, `cat.put` at `:993` commits first, and the dual-write interceptor at `:69` moves the target commit out from under the lock so the commit precedes the source projection; Check: T019 green and no `replace_rows` call site remains reachable from a client request
- [X] T030 [US1] Build the daemon's production-catalog seam at the end of the phase, only after T027–T029 are green: `commit_path_production` in `crates/node/src/lib.rs` feeds `with_production`, `install_daemon_durable_hooks` in `crates/node/src/lifecycle.rs` installs the create hook only for a `production` catalog and keeps the row hooks for the non-production catalog; the returned flag stays **`false`** until T120; Check: a production catalog refuses a raw `put` with `commit_requires_async` and increments the counter, and T020's counter assertion is green

**Exit criteria**: `cargo test -p spacestorage-node commit` and `cargo test -p spacestorage-conformance --test commit_path_guard` green with the refusal verified on a production catalog and the daemon production flag still `false` (armed by T120); `cargo test -p spacestoraged --test operational_cluster_commit lost_second_ack` green; `cargo test -p spacestorage-conformance` green; the ingest/syslog/job-driver paths acknowledge only after a commit returns `Ok`; the Redis surface still passes its pre-existing tests through the temporary adapter; no task marked `[X]` that is not actually done.

---
## Phase 3 — Definitions and placement in Raft

**Goal.** A survivor can describe a container and read its rows after the creating process is killed.

**Rollback boundary.** Revert the phase. `CommitReplicaList` remains the `029` op, so the pin works from whatever placement rows older code wrote; the create path returns to local plus `definitions.jsonl`.

The key-lease **ops and their apply** land here (T033, T036). Enforcement on the commit path, the non-leader refusal, and the `LwwInterim` marker land in phase 9 (T095, T099, T106). Phases 4–8 therefore commit mutable-collection mutations with **no** lease check — that window is named in [Dependencies & Ordering](#dependencies--ordering) and closed in phase 9; no phase-4–8 task may claim FR-026.

### Tests first

- [X] T031 [US3] Write the failing `crates/spacestoraged/tests/operational_cluster_definitions.rs` case 1 (SC-005): three processes; create a container on A and poll until B describes the committed definition; write a row through it; `SIGKILL` A; B describes the container and returns the row; restart A and read again on both; Check: the test fails before T035–T045 and uses only `support/cluster.rs` helpers
- [X] T032 [US3] Write the failing case 2 in the same file: a commit against a container identity with no committed placement returns `PlacementUnsatisfiable` and the Raft log contains no `SetReplicaList` for that id; and a definition present only in `definitions.jsonl` is not created, with a write to it returning `container_not_committed` (FR-012); Check: both assertions fail before T038–T045
- [X] T033 [US3] Write the failing apply unit tests in `crates/controlplane/src/cluster.rs`: `UpsertContainer` writes the definition and the generation-1 placement in one fold; a second upsert with an identical replica set is a no-op and a differing set does not change the placement; `DropContainer` removes definition, placement, and every key lease for that id; `SetReplicaList` keeps the `029` generation rules and `is_replica_commit_op` routing; `AcquireKeyLease` accepts a same-holder renewal with `term >= existing`, a holder change only with `term == existing + 1`, and rejects a stale or skipping term; `ReleaseKeyLease` with a mismatched holder is a no-op; Check: tests fail against the current `ClusterOp` set and `029`'s `set_voters_leaves_container_placement_unchanged` is left untouched
- [X] T034 [US3] Write the failing pre-append validation tests in `crates/controlplane/src/lib.rs`: `container_id_mismatch`, `type_too_new`, `EncryptionScopeInvalid`, and `key_lease_conflict` each refuse before any log append; Check: each refusal is a separate named test and every one fails before T038

### Implementation

- [X] T035 [US3] Add `#[serde(default)] containers: BTreeMap<Uuid, ContainerDefinitionRecord>` beside `placements` plus `#[serde(default)] key_leases: BTreeMap<(Uuid, Vec<u8>), KeyLease>` (`holder`, `term`, `expires_at_micros`) to `ClusterState` in `crates/controlplane/src/cluster.rs`; the record itself is declared in `crates/types/src/definition.rs` (T006) and is only referenced here — this task does **not** define it; Check: an old serialized `ClusterState` without either map decodes into empty maps
- [X] T036 [US3] Add `ClusterOp::{UpsertContainer, DropContainer, SetReplicaList, AcquireKeyLease, ReleaseKeyLease}` and their apply semantics in `crates/controlplane/src/cluster.rs` per `contracts/cluster-metadata.md` §1–§3, keep `CommitReplicaList` as a serde alias for one release, keep the variant incapable of carrying a value, and rename every in-tree `ClusterOp::CommitReplicaList` constructor (`crates/node/src/admin/mod.rs`, `crates/node/src/replica_plan.rs`) to `SetReplicaList`; Check: T033 green and `cargo test -p spacestorage-controlplane` green, including the unchanged `028`/`029` predicate tests
- [X] T037 [US3] Fold the new `ClusterState` maps through the openraft apply in `crates/controlplane/src/openraft_store.rs` / `ApplyEngine` so `ControlPlane::cluster_snapshot()` in `crates/controlplane/src/lib.rs` returns `containers`, `placements`, and `key_leases` on every node after reload; Check: a reload test folds a log containing all three maps and the snapshot is byte-equal
- [X] T038 [US3] Add pre-append validation and `append_cluster_forward` submission for create/drop in `crates/controlplane/src/lib.rs`: `container_id_mismatch` when `definition.container_id != container_id_for(namespace, name)`, `type_too_new` (existing `015` gate), `EncryptionScopeInvalid` for `Drives` on `Memory`, and `key_lease_conflict` for a stale or skipping lease term; Check: T034 green, each refusal appends nothing, and no validation runs after the append
- [X] T039 [US3] Implement `NodeCommit::{create_container, drop_container}` in `crates/node/src/commit.rs` over the validated forward append, and rebuild `replica_view` from the committed placement after a create; Check: creating a container twice is idempotent and the second call returns the same `ContainerId`
- [X] T040 [US3] Make `create_from_definition` stop being the production create path in `crates/types/src/catalog.rs` and write the `definitions.jsonl` cache from the committed record through `durable_create`; Check: a unit test shows the cache is written from the committed record and a cache-only definition does not create a container
- [X] T041 [P] [US3] Convert `ensure_container` (`:706`) and the `ENSURE` branch (`:755`) to async create-or-describe through `create_container` in `crates/query/src/catalog_exec.rs`, with the guard discipline of CC-001: read what the request needs, **drop the `catalog.write()` guard**, then await `create_container`, and re-acquire the guard only to install the projection; Check: `cargo test -p spacestorage-query` green, no catalog guard is held across the await, and the synchronous create path is no longer reachable from a request
- [X] T042 [P] [US3] Convert `ensure_bucket` (`:208`) to await the async create in `crates/handler-s3/src/dispatch.rs`, so WebDAV inherits it through `object_layer`; Check: `cargo test -p spacestorage-handler-s3` green
- [X] T043 [US3] Extend `sync_from_cluster` in `crates/node/src/lifecycle.rs` to apply committed definitions to the catalog with `restore_container` and to make committed placements the only pin source; Check: a restart re-reads definition and placement from the cluster log (the third proof of `quickstart.md` §4)
- [X] T044 [US3] Delete the `demo/redis` fabrication branch of `pin_replicas` in `crates/node/src/quorum.rs` (`:261`–`:288`): a missing placement row is `PlacementUnsatisfiable`, with no starter-namespace default, no container-name default, and no append; Check: `grep`-level review shows the fabrication gone and the pin reads only `ClusterState.placements`
- [X] T045 [US3] Un-ignore the `PlacementUnsatisfiable` case in `crates/spacestoraged/tests/operational_cluster_commit.rs` (reason string updated to name phase 3) and assert no fallback row is written; Check: that case is green and the other cases stay ignored

**Exit criteria**: `cargo test -p spacestoraged --test operational_cluster_definitions` green (SC-005: create on A, describe and read on B after A is `SIGKILL`ed; `PlacementUnsatisfiable` with no fabricated row; cache-only definition is not created); `cargo test -p spacestorage-controlplane` green with the `028`/`029` predicate tests unchanged; `cargo test -p spacestorage-conformance` and `--features complete-product` green; no task marked `[X]` that is not actually done.

---

## Phase 4 — Redis: commit below the dispatcher

**Goal.** Every encoded-entry writer replicates the entry it stores, not raw client bytes, and only `SET`/`DEL` stop being special.

**Rollback boundary.** Revert the phase. Redis returns to the temporary adapter of T026 and the raw-value path; the `067` dialect suite says immediately whether the encode/decode split is wrong.

### Tests first

- [X] T046 [US1] Un-ignore `three_process_redis` in `crates/spacestoraged/tests/operational_cluster_commit.rs` (reason string updated to phase 4) and extend it to the full `quickstart.md` §2 sequence: three processes, RF 3, `SET` at `TWO`, `SIGKILL` the accepting process, `QUORUM` `GET` on a survivor, restart, `GET` again; Check: the case fails before T048–T053 and is green afterwards
- [X] T047 [US1] Un-ignore the phase-0 `memory_mode` case in `crates/spacestoraged/tests/operational_cluster_commit.rs` (reason string updated to phase 4) — it is not a new case — and add `LPUSH`/`HSET`/`ZADD`/`EXPIRE` cases to the same matrix file proving the non-`SET` writers replicate the encoded entry; the memory-mode case asserts acknowledged without a persistent quorum, absent after restart unless repopulated, and never reported crash-durable; Check: each case fails before T048 and names the surface and the command
- [X] T048 [US1] Add the legacy-value unit test in `crates/handler-redis/src/commands/mod.rs`: a raw blob written by the old path still decodes as a `Bytes` entry through `load_entry` (FR-021); Check: test green before the conversion and still green after it

### Implementation

- [X] T049 [US1] Make `store_entry` (`:345`) and `delete_entry` (`:367`) in `crates/handler-redis/src/commands/mod.rs` `async` and commit `lower::encode_entry`'s blob through the service, then `put_committed` for the projection; keep `load_entry` (`:313`) as the decoder with its raw-blob fallback; Check: the committed byte string equals the projected byte string in a unit test (FR-004)
- [X] T050 [US1] Await the new `store_entry`/`delete_entry` signatures at all 32 call sites across `strings.rs`, `list.rs`, `hash.rs`, `set.rs`, `zset.rs`, `stream.rs`, `bitmap.rs`, `hll.rs` in `crates/handler-redis/src/commands/`, with no catalog lock held across an await; Check: `cargo test -p spacestorage-handler-redis` green and `cargo clippy -p spacestorage-handler-redis` clean
- [X] T051 [US1] Delete `PersistentMutation` (`:33`), `PersistentRead` (`:41`), `ReadDecision` (`:49`), `WriteQuorum` (`:58`), the `write_quorum` field (`:105`), `with_write_quorum` (`:141`), and the `SET`/`DEL` arms of `quorum_before_dispatch` (`:443`, `:469`) in `crates/handler-redis/src/handler.rs`; `GET` becomes `read_point` and decodes the entry before replying; Check: no private ack path remains in the handler and `GET` at `ONE`/`LOCAL_ONE` still reads the local projection
- [X] T052 [US2] Convert `set_should_replicate` (`:64`) into the `NX`/`XX` → `ExpectedVersion::{Absent, AnyPresent}` mapping in `crates/handler-redis/src/handler.rs`, so the request the handler builds carries the compare; Check: a unit test with a recording stub service asserts `SET … NX` builds `ExpectedVersion::Absent` and `SET … XX` builds `AnyPresent`; the nil-on-mismatch reply is proven in T104 once the compare of T098 exists
- [X] T053 [US1] Inject `Arc<dyn CommitService>` through `crates/node/src/handler/redis.rs`, add `spacestorage-commit` to `crates/handler-redis/Cargo.toml`, drop the temporary `CommitWriteQuorum` adapter from `crates/node/src/lib.rs` and `crates/node/src/quorum.rs`, and mark the `RedisWriteQuorum` removal complete; Check: T046 and T047 green; `cargo test -p spacestorage-node --features complete-product` green

**Exit criteria**: `cargo test -p spacestoraged --test operational_cluster_commit three_process_redis` green (SC-001 for Redis) and the non-`SET` and `memory_mode` cases green (FR-018, FR-017); `cargo test -p spacestorage-handler-redis` green including the legacy-blob test (FR-021); `cargo test -p spacestorage-conformance` and `--features complete-product` green; no task marked `[X]` that is not actually done.

---

## Phase 5 — PostgreSQL document rows

**Goal.** A committed `INSERT`/`UPDATE`/`DELETE` on a document row is readable on a survivor through `psql`.

**Rollback boundary.** Revert the suffix from phase 5 onward: document rows return to the local `cat.put` path; while the daemon production flag stays `false` until T120, phase 5 remains independently revertible — once T120 has armed production, reverting phase 5 alone is no longer safe because synchronous persistent writes would hit `commit_requires_async`.

### Tests first

- [X] T054 [US1] Un-ignore `three_process_postgresql` in `crates/spacestoraged/tests/operational_cluster_commit.rs` (reason string updated to phase 5) and assert `INSERT 0 1` is emitted only after the commit, with a `SELECT` under `spacestorage.read_consistency = 'quorum'` on a survivor returning the row after the accepting process is killed; Check: fails before T058–T063
- [X] T055 [US1] Add the multi-row case to the same file: a multi-row `INSERT`/`UPDATE` commits per row, acknowledges after all rows, and a failure on row *N* returns the partial result plus a named error with no cross-row atomicity claimed; Check: fails before T058–T063 and asserts the per-row commit count
- [X] T056 [US2] Add the read-level case to the same file: a point `SELECT` requesting `QUORUM` with one of three alive returns a named quorum error instead of local bytes (SC-002's read half), and the existing `23000`/`0A000` refusals are unchanged; Check: fails before T061 and leaves `SERIALIZABLE` refused
- [X] T057 [US1] Write the failing `a_persistent_write_through_the_blocking_executor_is_refused` unit test in `crates/query/src/engine.rs`: with a commit service wired, `execute_blocking` on a persistent `Mutate` returns `NotSupported("commit_requires_async")` and runs no durable hook; Check: fails before T058

### Implementation

- [X] T058 [US1] Make `PlannerEngine::execute` (`:1278`) the real implementation for `Mutate`/`Ddl` and make `execute_blocking` (`:278`) return `NotSupported("commit_requires_async")` for a persistent write whenever a commit service is wired, in `crates/query/src/engine.rs`; Check: T057 green and the refusal string is the one the synchronous catalog path returns
- [X] T059 [US1] Route `object_put` (`:771`), `object_delete` (`:825`), and the `Mutate` arms through commit then `put_committed` in `crates/query/src/catalog_exec.rs`, and route a `KeyGet`/`ObjectGet` whose effective `options.quorum_read` is not `ONE`/`LOCAL_ONE` to `read_point`; Check: `cargo test -p spacestorage-query` green and a failed commit leaves the projection unchanged
- [X] T060 [US1] Write the failing SQL-options and sync-wrapper tests in `crates/handler-postgresql/src/sql.rs`: `SET LOCAL spacestorage.read_consistency` and `spacestorage.idempotency_key` land in `QueryOptions`, an unknown consistency value is refused by name, and the synchronous wrapper returns `commit_requires_async` for a persistent write when a service is present; Check: fails before T061
- [X] T061 [US1] Add an async sibling of `execute_sql_cancel_tenancy` (`:391`) that carries the commit service in `crates/handler-postgresql/src/sql.rs`, keep the synchronous wrapper for unit tests only (it returns `commit_requires_async` for a persistent write when a service is present), and parse `SET LOCAL spacestorage.read_consistency` and `spacestorage.idempotency_key` into `QueryOptions`; Check: T060 green and T056's read-level case green
- [X] T062 [US1] Await the async path in `crates/handler-postgresql/src/serve.rs` so the production loop no longer calls `execute_blocking`; Check: `cargo test -p spacestorage-handler-postgresql` green and no `block_on` remains on the write path
- [X] T063 [US1] Inject the service in `crates/node/src/handler/postgresql.rs` (add `spacestorage-commit` to `crates/handler-postgresql/Cargo.toml`); Check: T054 and T055 green

**Exit criteria**: `cargo test -p spacestoraged --test operational_cluster_commit three_process_postgresql` green (SC-001, SC-002); the multi-row and read-level cases green; `cargo test -p spacestorage-handler-postgresql` and `cargo test -p spacestorage-query` green; `cargo test -p spacestorage-conformance` and `--features complete-product` green; no task marked `[X]` that is not actually done.

---

## Phase 6 — Cassandra

**Goal.** A Cassandra row is committed as the serialized primary key plus the encoded row, with no private durable path deciding acknowledgement.

**Rollback boundary.** Revert the suffix from phase 6. The private WAL was demoted, not deleted, so a revert restores the old acknowledgement path with no data migration.

### Tests first

- [X] T064 [US1] Un-ignore `three_process_cassandra` in `crates/spacestoraged/tests/operational_cluster_commit.rs` (reason string updated to phase 6) with `INSERT` at `CONSISTENCY QUORUM`, kill, `SELECT` at `QUORUM` on a survivor, restart, read again; Check: fails before T067–T072
- [X] T065 [US2] Add the two-coordinator LWT race to the same file: concurrent `INSERT … IF NOT EXISTS` for one key from two coordinators yields exactly one `[applied] true`, one `[applied] false` with a named conflict, and no dependence on a local read-modify-write gate; **Interim (phase 6):** this case asserts handler wiring from `write_gate` onto `ExpectedVersion` at the Cassandra boundary only — **FR-009 / US2 scenario 6 is not satisfied until T098 enforces the compare in `NodeCommit` and T104 re-runs this race** (phase 9); Check: fails before T070, and may go green after T070 without claiming commit-path `ExpectedVersion` enforcement
- [X] T066 [US1] Add the restart-recovery case to the same file: the row is recovered from the committed format rather than from the private `DriveWal` (asserted by starting from a data directory whose private WAL has no data row while the version log does); Check: fails before T068

### Implementation

- [X] T067 [US1] Replace `append_durable` (`:891`) with a commit at the `TableStore` boundary in `crates/handler-cassandra/src/store.rs`: key is the serialized primary key, value is today's encoded row, and `write`/`write_all` (`:903`, `:912`) commit before applying to the memtable; Check: T064 green and no `TableStore` write acknowledges before the commit returns `Ok`
- [X] T068 [US1] Demote — do not delete — the private `DriveWal` in `crates/handler-cassandra/src/store.rs` to schema and `system_*` only, documented as no longer the acknowledgement path; Check: T066 green, and a `system_*` write still uses it
- [X] T069 [US1] Remove the `Weak<CassandraEngine>` fan-out (`:227`) as a correctness mechanism, keep `TokenRing` (`:225`) as an advisory planner hint that never decides a quorum, and stop requiring `HintStore` (`:234`) for correctness because repair comes from `read_point`, in `crates/handler-cassandra/src/engine.rs`; Check: `cargo test -p spacestorage-handler-cassandra` green and a comment-to-test mapping names each demotion
- [X] T070 [US2] Move LWT off `write_gate` (`:232`) onto `ExpectedVersion` (`Absent` for `IF NOT EXISTS`, `Exact { op_id, hlc }` resolved from the LWT read for `IF col = …`) in `crates/handler-cassandra/src/engine.rs`; wiring the commit request is required here — **FR-009 / US2 scenario 6 is not satisfied until T098+T104** (phase 9); Check: T065 green (handler wiring only; commit-path compare lands in T098)
- [X] T071 [US3] Source keyspace and table schema from the committed container records of phase 3 rather than a local file in `crates/handler-cassandra/` and, if a schema field is missing, `crates/controlplane/src/cluster.rs`; Check: a restart with an empty local schema file still resolves the keyspace and table from committed metadata
- [X] T072 [US1] Inject the service in `crates/node/src/handler/cassandra.rs` (add `spacestorage-commit` to `crates/handler-cassandra/Cargo.toml`); Check: T064–T066 green

**Exit criteria**: `cargo test -p spacestoraged --test operational_cluster_commit three_process_cassandra` green (SC-001), the restart case green, and the LWT race may pass as a phase-6 wiring test (T065 after T070) without satisfying FR-009 — **FR-009 / US2 scenario 6 acceptance is phase 9 (T104 after T098)**; `cargo test -p spacestorage-handler-cassandra` green; the private WAL still exists and serves schema/`system_*`; `cargo test -p spacestorage-conformance` and `--features complete-product` green; no task marked `[X]` that is not actually done.

---

## Phase 7 — S3 and WebDAV

**Goal.** Object writes commit, and `X-SpaceStorage-Applied-Quorum` equals what was counted.

**Rollback boundary.** Revert the phase. The route back is the deleted constant, which is exactly the defect — the revert is a deliberate regression and must be recorded in the phase report.

### Tests first

- [X] T073 [US1] Un-ignore `three_process_s3` and `three_process_webdav` in `crates/spacestoraged/tests/operational_cluster_commit.rs` (reason strings updated to phase 7) with `PUT` plus `X-SpaceStorage-Quorum`, kill, `GET` at `QUORUM` on a survivor, restart, `GET` again; Check: both fail before T076–T080
- [X] T074 [US2] Add the honesty case to the same file: a `QUORUM` `GET` with one of three alive returns a named quorum error instead of local bytes, and `X-SpaceStorage-Applied-Quorum` is absent on the error; Check: fails before T077
- [X] T075 [US2] Add the applied-level case to the same file: a `ONE` request answered by three durable acknowledgements reports `applied_level = one` together with the counted acknowledgements (`durable_acks >= 1`, not `= 3`) and never merely the parsed option; Check: fails before T077 and asserts the header value, not the option

### Implementation

- [X] T076 [US1] Split `exec` (`:140`) in `crates/handler-s3/src/dispatch.rs` into `exec_async` (writing verbs, multipart, copy, tagging) and `exec` (reads), with the synchronous façade carrying no commit service and refusing a persistent write; Check: every writing verb reaches `exec_async` in a unit test and `cargo test -p spacestorage-handler-s3` green
- [X] T077 [US2] Delete `session_read_quorum_met` (`:603`) and `LIVE: u32 = 1` (`:604`) in `crates/handler-s3/src/dispatch.rs`; `require_read_quorum` (`:627`) asks the service for a `ReplicaView` or performs `read_point`; `X-SpaceStorage-Applied-Quorum` is filled from `Committed.durable_acks` / `ReadResult.durable_acks` and the applied level; Check: T074 and T075 green and no compiled constant decides a reported level
- [X] T078 [US1] Route WebDAV `PUT`/`DELETE`/`MKCOL` through the same `object_layer` and fill the header at `crates/handler-webdav/src/handler.rs:874`–`:889` (and `:816`) from the same result instead of `opts.quorum_read`; Check: the `three_process_webdav` case green and the header equals the counted acks
- [X] T079 [GATE] Keep the existing `wal_kill_reboot_reread_s3_content` and the WebDAV re-read tests green after the `exec`/`exec_async` split; Check: both named tests pass and none of their assertions is weakened
- [X] T080 [US1] Inject the service in `crates/node/src/handler/s3.rs` and `crates/node/src/handler/webdav.rs` (add `spacestorage-commit` to both handler crates' `Cargo.toml`); Check: T073–T075 green

**Exit criteria**: `cargo test -p spacestoraged --test operational_cluster_commit three_process_s3` and `three_process_webdav` green (SC-001, SC-004's `Applied-Quorum` half, SC-002's read half); `cargo test -p spacestorage-handler-s3` and `-p spacestorage-handler-webdav` green including the pre-existing kill/reboot re-read tests; `cargo test -p spacestorage-conformance` and `--features complete-product` green; no task marked `[X]` that is not actually done.

---

## Phase 8 — MongoDB

**Goal.** `writeConcern` and `readConcern` are computed from the committed replica view.

**Rollback boundary.** Revert the phase. `LIVE_REPLICAS` returns and the reported `w` returns to the clamped value.

### Tests first

- [X] T081 [US1] Un-ignore `three_process_mongodb` in `crates/spacestoraged/tests/operational_cluster_commit.rs` (reason string updated to phase 8) with `insert` at `writeConcern: {w:"majority"}`, kill, `find` on a survivor, restart, read again; Check: fails before T085–T090
- [X] T082 [US2] Add the write-concern cases to the same file: `effective_w: 2` on three processes with RF 3; `w: 3` returns `NotEnoughReplicas`; `w: 2` with two replicas dead returns the named quorum error; the `effective w` field is reported only on a successful write and is absent from every named-error reply; Check: fails before T085 and asserts the reported `effective w` field, not the request option
- [X] T083 [US2] Add the read-concern case to the same file: `readConcern: {level: "majority"}` with one of three alive returns the named error instead of local documents; Check: fails before T087
- [X] T084 [US2] Write the failing `write_concern_report` unit test in `crates/handler-mongodb/src/command.rs` against a stub `ReplicaView`: `majority` is `eligible_durable / 2 + 1`; `w: N` with `N > eligible_durable` is `NotEnoughReplicas` carrying no reported `w`; a request that fails for any other named reason also reports no `w`; Check: fails before T085 and asserts the struct the report returns, not the handler output

### Implementation

- [X] T085 [US1] Delete `LIVE_REPLICAS: u64 = 1` (`:361`) in `crates/handler-mongodb/src/command.rs` and change `write_concern_report` (`:382`) to take a `ReplicaView`, with `majority` → `eligible_durable / 2 + 1`, `w: N` above `eligible_durable` → `NotEnoughReplicas` with no reported `w`, and no `effective w` on any failure path; Check: T084 green and T082 green and no constant decides a reported `w`
- [X] T086 [US1] Convert all 19 document-row write sites (`cat.put` / `delete_row` / `catalog.write`) in `crates/handler-mongodb/src/command.rs` to commit then project, including the `aggregate` `$out`/`$merge` writes, with `bulkWrite` acknowledged after all operations and a failure on operation *N* returning a named error; Check: no `cat.put(` call site remains outside `#[cfg(test)]` in the crate
- [X] T087 [US2] Route `query_options` (`:967`) `readConcern: majority` to `read_point` while `local`/absent stays on the projection, in `crates/handler-mongodb/src/command.rs`; Check: T083 green
- [X] T088 [US2] Write the failing `lsid`/`txnNumber` refusal unit test in `crates/handler-mongodb/src/command.rs`: a command carrying either field is refused by name on a read and on a write, an ordinary write without a session field is accepted, and no token value is silently ignored (FR-008); Check: fails before T089
- [X] T089 [US2] Keep `lsid`/`txnNumber` refused by name (`026` behaviour) in `crates/handler-mongodb/src/command.rs` and make the refusal reachable from every command that accepts a session field, so no token is silently accepted and no ordinary write is refused for lack of one (FR-008); Check: T088 green
- [X] T090 [US1] Inject the service in `crates/node/src/handler/mongodb.rs` and `crates/node/src/lib.rs` (add `spacestorage-commit` to `Cargo.toml`); Check: T081–T083 green
- [X] T120 [US1] Arm the production flag now that all six protocol surfaces are converted: return `true` from `commit_path_production` in `crates/node/src/lib.rs`, delete the non-production row-hook branch from `install_daemon_durable_hooks` in `crates/node/src/lifecycle.rs` so a daemon catalog always installs the create hook only, and update `the_daemon_configuration_arms_the_refusal` in `crates/conformance/tests/commit_path_guard.rs` to assert the daemon configuration builds a production catalog; Check: `cargo test -p spacestorage-conformance --test commit_path_guard` green with the flag `true`, `cargo test -p spacestorage-conformance` green, and T017 stays green

**Exit criteria**: `cargo test -p spacestoraged --test operational_cluster_commit three_process_mongodb` green (SC-001, SC-004) and the full six-surface matrix green for the first time; `cargo test -p spacestorage-handler-mongodb` green; the daemon production flag is `true` (T120) and `cargo test -p spacestorage-conformance` green; no task marked `[X]` that is not actually done.

---
## Phase 9 — Idempotency and `expected` version

**Goal.** A retry with the same token and the same bytes replays; different bytes conflict; `NX`/`XX` and Cassandra LWT are a compare, not a local read-modify-write.

**Rollback boundary.** Revert the phase. `token` is `#[serde(default)]`, so newer version-log lines decode on older code with the field dropped, and nothing else depends on it.

**Lease split.** The `AcquireKeyLease`/`ReleaseKeyLease` ops and their apply shipped in phase 3 (T033, T036). Enforcement on the commit path, the non-leader refusal, the mutable-type `leadership` requirement, and the `LwwInterim` marker ship here (T095, T099, T106). The phases-4–8 window, in which mutable mutations commit with no lease check, is closed by T099 and by no earlier task.

### Tests first

- [X] T091 [US2] Write the failing retry and conflict cases in `crates/spacestoraged/tests/operational_cluster_commit.rs` for at least three surfaces (Redis, S3, PostgreSQL): a same-token/same-bytes commit returns the original `op_id` and the version-log line count for the key does not grow; a same-token/different-bytes commit returns `idempotency_conflict` and leaves the stored bytes unchanged; Check: both assertions fail before T096–T104
- [X] T092 [US2] Write the failing supersession case in the same file: after an intervening committed write, the old token is a new operation with a new `op_id` and a newer HLC, and a second version is appended; Check: fails before T098
- [X] T093 [P] [US2] Write the failing version-log decode tests in `crates/storage/src/version_log.rs`: an old line without `token` loads with `None`; a line with `token` round-trips; the index keeps the token; torn-tail skipping is unchanged; and `a_version_log_line_from_a_future_major_is_refused` — a line whose `format_major` is above the supported major is refused with `FormatTooNew` rather than decoded (FR-021); Check: fails before T096
- [X] T094 [P] [US2] Write the failing apply tests in `crates/replication/src/apply.rs`: same token with identical bytes and tombstone is `duplicate` with the stored `op_id`/HLC; same token with different bytes is `idempotency_conflict`; two records differing only by token are different bodies, so the `op_id_conflict` rule stays correct; Check: fails before T097
- [X] T095 [P] [US2] Write the failing lease unit tests in `crates/node/src/commit.rs`: a stale term is `NotLeader { holder, term }` with nothing written and no local commit under that key, a mutable-type container with no `leadership` field is refused by name, and no lease present yields `Ok` with `interim = LwwInterim`; Check: fails before T099 and leaves the `AcquireKeyLease`/`ReleaseKeyLease` apply cases to T033

### Implementation

- [X] T096 [US2] Add `token: Option<IdempotencyToken>` with `#[serde(default, skip_serializing_if = "Option::is_none")]` and `format_major: u32` with `#[serde(default = "one")]` to `StoredVersion` in `crates/storage/src/version_log.rs`, write both in `append_fsync`, read both in `load`, keep the token in the index entry, and make `load` return `FormatTooNew` for a higher major; Check: T093 green, including the future-major refusal
- [X] T097 [US2] Add `token` to `VersionedValue` and include it in `same_body` in `crates/replication/src/apply.rs`, with no new apply rule beyond the token comparison; Check: T094 green and the `028` FR-019/FR-020 rules are unchanged
- [X] T098 [US2] Add the pre-append pre-check to `NodeCommit::commit` in `crates/node/src/commit.rs`: read the stored version; token match with identical encoded bytes and tombstone bit returns the stored `op_id`/HLC as the acknowledgement with no append and `idempotent_replay = true`; token match with different bytes returns `IdempotencyConflict`; token absent allocates and proceeds; and the `ExpectedVersion` compare runs against the stored `(op_id, hlc)` before the append with a mismatch returning `ExpectedVersionMismatch` and no fallback; Check: T091 and T092 green, and the compare is asserted to run before the append with no fallback
- [X] T099 [US2] Implement the mutable-collection lease on the commit path in `crates/node/src/commit.rs`: read the applied lease from the same `cluster_snapshot()`, refuse a mismatched term with `NotLeader { holder, term }` without forwarding and without committing locally, require `leadership` for a mutable-type container, and acquire the lease once per `(container, key)` on the first mutation through `append_cluster_forward`; with no lease, commit under whole-key last-writer-wins and set `interim = LwwInterim`; Check: the lease half of T095 green and one snapshot read per commit (no Raft round trip on the write path)
- [X] T100 [P] [US2] Wire `X-SpaceStorage-Idempotency-Key` in `crates/handler-s3/src/dispatch.rs` and `crates/handler-webdav/src/handler.rs`, rendering `idempotency_conflict` by name; Check: the S3 retry case in T091 is green and a WebDAV `PUT` retry replays the original ETag in a handler unit test
- [X] T101 [P] [US2] Wire `SET LOCAL spacestorage.idempotency_key` into `QueryOptions` in `crates/handler-postgresql/src/sql.rs` and refuse a malformed token by name; Check: the PostgreSQL retry case in T091 is green
- [X] T102 [P] [US2] Wire `X-SS-Idempotency-Key` outside the LWT path in `crates/handler-cassandra/`; Check: a handler unit test shows a non-LWT retry replays and an LWT request carrying a token is refused by name
- [X] T103 [US2] Add the session-local `IDEMPOTENCY` command in `crates/handler-redis/src/handler.rs` that sets the token for subsequent writes on that connection, leaving every MUST verb's grammar unchanged, returning `+OK` and `ERR idempotency_token` for a malformed token; Check: `provides` output is unchanged for every MUST verb and the Redis retry case in T091 is green
- [X] T104 [US2] Re-run the two-coordinator LWT race of T065 against the `NodeCommit` `ExpectedVersion` compare enforced by T098 (not handler-local `write_gate`), add the `SET … NX`/`XX` case, in `crates/spacestoraged/tests/operational_cluster_commit.rs`; this task is **FR-009 / US2 scenario 6** acceptance after T098; Check: exactly one `[applied] true`, one named conflict, and `NX` on an existing key appends nothing
- [X] T105 [US2] Write the failing interim-and-crash-durable rendering test in `crates/spacestoraged/tests/operational_cluster_commit.rs`: every converted reporting surface renders `interim` and `crash_durable` from the result — the Redis reply path, the S3/WebDAV applied-level header, the MongoDB write-concern report, and Cassandra's `[applied]` — where a result committed under whole-key last-writer-wins shows `LwwInterim` and a memory container shows `crash_durable = false`; Check: fails before T106 and names each surface
- [X] T106 [US2] Render `interim` and `crash_durable` on every converted reporting surface — the Redis reply path, the S3/WebDAV applied-level header, the MongoDB write-concern report, and Cassandra's `[applied]` — and add the concurrent-mutation case to `crates/spacestoraged/tests/operational_cluster_commit.rs` where two appends to one mutable key keep one value, the survivor reports `LwwInterim`, and neither result is described as two durable acknowledgements; Check: T105 green and a lost append is never reported as durably committed (FR-026)

**Exit criteria**: `cargo test -p spacestoraged --test operational_cluster_commit` green including the retry/conflict/supersession cases on three surfaces (SC-003), the LWT race re-run against the compare, and the `LwwInterim` marker case; `cargo test -p spacestorage-storage`, `cargo test -p spacestorage-replication`, and `cargo test -p spacestorage-node commit` green including the future-major `FormatTooNew` case; `cargo test -p spacestorage-conformance` and `--features complete-product` green; no task marked `[X]` that is not actually done.

---

## Phase 10 — Anti-regression, observability, restore proof

**Goal.** The refusal and the counter are the gate, the metrics exist, and acknowledged data restores onto a fresh data directory.

**Rollback boundary.** Revert the phase. Metrics are additive, the restore entry keeps its signature, and the guard is a test.

### Tests first

- [X] T107 [P] [US5] Write the failing observability unit tests `the_commit_family_is_the_declared_three` and `the_commit_families_are_additive_and_unique` in `crates/observability/src/catalog.rs`: `COMMIT_FAMILIES` is exactly the three names with exactly their `SampleKind`s in order, nothing collides with a frozen family, and `all_families()` has no duplicate; Check: both fail before T112
- [X] T108 [P] [US5] Write the failing `a_successful_commit_observes_its_duration_once` unit test in `crates/node/src/commit.rs`: one observation per call, `result = "ok"`, and `level` equal to the requested level rendered as one of `one`, `local_one`, `two`, `quorum`, `all`, `acks_n`; Check: fails before T114
- [X] T109 [US5] Write the failing `a_two_of_three_quorum_failure_is_counted_with_its_level` case in `crates/spacestoraged/tests/operational_cluster_commit.rs`: kill two of three, write at `TWO` on the survivor, and assert `spacestorage_quorum_failures_total{op="write",level="two"}` is ≥ 1 while `{level="quorum"}` is absent, and the failure names the misses; the optional mixed-set case `an_all_request_on_a_mixed_set_is_counted_as_all` is a **separate** test (RF 3 with one memory replica, request `ALL` → `{level="all"}` ≥ 1) with its own name and counter assertion; Check: both fail before T114 and read the same text `/metrics` prints
- [X] T110 [P] [US4] Write the failing `crates/spacestoraged/tests/operational_cluster_restore.rs` (SC-006): write at `TWO` through Redis, PostgreSQL, and S3, snapshot, start a **new** process on a **new** empty `tempfile::tempdir()` data directory, restore, and read every acknowledged value with its exact bytes, with no unacknowledged value claimed and a memory-mode container empty; Check: fails before T117, and the harness points the restored node at a directory it created so an in-place read cannot pass
- [X] T111 [P] [US5] Extend `crates/conformance/tests/commit_path_guard.rs` to the full anti-regression gate: the text scan for `cat.put(`, `.delete_row(`, `put_mirrored(`, `replace_rows(` outside `#[cfg(test)]` in `crates/handler-{redis,postgresql,cassandra,s3,webdav,mongodb}/src` with a `file:line` failure message, plus the named-symbol scan for `DurablePutHook`, `WriteQuorum`, `LIVE_REPLICAS`, `LIVE: u32 = 1`, and `session_read_quorum_met` on converted paths (FR-018, FR-025 scope); Check: the scan passes on the converted tree and fails if any pattern is reintroduced in a fixture

### Implementation

- [X] T112 [US5] Add the `COMMIT_FAMILIES` const with `spacestorage_catalog_put_uncommitted_total` (Counter, no labels), `spacestorage_quorum_failures_total` (Counter, labels `op`, `level`), and `spacestorage_commit_duration_seconds` (Histogram, labels `level`, `result`) in `crates/observability/src/catalog.rs`, chained into `all_families()` with `DURATION_BUCKETS` unchanged; Check: T107 green
- [X] T113 [US5] Emit `spacestorage_catalog_put_uncommitted_total` from the catalog's process-local counter: wire `note_uncommitted_put` in the node so the atomic is read on the next scrape through `registry().inc(name, labels, help_for(name), n)`, keeping `ContainerCatalog` registry-free; Check: the positive control of T020 is green and the counter is absent-or-zero after the matrix run (SC-007, FR-023)
- [X] T114 [US5] Emit `spacestorage_quorum_failures_total` (one increment per failed client operation, `op` ∈ `write`/`read`, `level` the requested level rendered as `one`/`local_one`/`two`/`quorum`/`all`/`acks_n`, and no increment for `not_leader`, `expected_version_mismatch`, or `idempotency_conflict`) and `spacestorage_commit_duration_seconds` (one observation per commit call, timer stopped before the reply) from `NodeCommit` in `crates/node/src/commit.rs`, and hook `NodeCommit` into the existing `Node::metrics` registry with the `let _ =` label idiom; keep `db_wal_fsync_total` and `db_wal_fsync_duration_seconds` declared by name with the frozen durability vector unchanged, and add `the_fsync_timing_still_moves` to `crates/spacestoraged/tests/operational_cluster_commit.rs` asserting both series survive; Check: T108 and T109 green and the fsync series are still present and named (FR-024)
- [X] T115 [US5] Write the failing `lag_is_clamped_and_absent_until_a_peer_hlc_is_known` unit test in `crates/node/src/stats.rs`: a peer HLC behind the applied HLC clamps to zero, an absent peer HLC yields no series, and the first known peer HLC produces the series; Check: fails before T116
- [X] T116 [US5] Emit `spacestorage_replication_lag_seconds` as `(greatest_known_hlc.physical_micros − applied_hlc.physical_micros) / 1e6`, clamped at zero and absent until a peer HLC is known, in `crates/node/src/stats.rs` (name, kind, and unit unchanged); Check: T115 green and the scrape shows the series only after the first peer HLC
- [X] T117 [US4] Keep `restore_engine_before_ready` as the single restore entry in `crates/storage/src/restore.rs` and delete `put_kv_durable_blocking`, or reduce it to a delegate of `commit_version`'s local apply, in `crates/storage/src/lib.rs`, so no second production writer exists (FR-022); Check: T110 green and the deprecated hooks of T016 are gone
- [X] T118 [US2] Document scan staleness per surface — `SCAN`/`KEYS`/`HSCAN`/`SSCAN`/`ZSCAN` in `docs/redis-dialect.md`, `LIST` in `docs/s3-compatibility-matrix.md`, `PROPFIND Depth: infinity` in `docs/webdav-capability-table.md`, and the SQL/`SELECT`-without-pk, Cassandra, and MongoDB scan cases in `docs/guide/using.md` — each stating that scans may be stale and claim no level (FR-014); Check: every row marked "possibly stale (FR-014)" in `contracts/protocol-mapping.md` has a matching sentence in the named file
- [X] T119 [GATE] Record that ClickHouse, OpenSearch, vector, and timeseries keep their own engines, report no applied level, and stay outside T111's converted set (FR-020, FR-025), that `docs/milestones/007-complete-product.md` and `009-full-product.md` deferred rows are untouched, and run the full gate: `cargo test -p spacestorage-conformance`, `--features complete-product`, and the three process binaries; Check: the gate commands are green, `git diff` shows no ledger change, and no task is marked `[X]` that is not actually done except the phase's own completed tasks

**Exit criteria**: `cargo test -p spacestorage-conformance` and `cargo test -p spacestorage-conformance --features complete-product` green (SC-008); `cargo test -p spacestorage-conformance --test commit_path_guard` green with the counter absent-or-zero and the symbol scan clean (SC-007); `cargo test -p spacestoraged --test operational_cluster_commit` fully green including the quorum-failure counter cases (SC-001, SC-002, SC-004); `cargo test -p spacestoraged --test operational_cluster_definitions` and `--test operational_cluster_restore` green (SC-005, SC-006); the fsync series still named and incrementing across a `TWO` commit (FR-024); the first-binary profile and `CLIENT_RELEASE` unchanged; no task marked `[X]` that is not actually done.

---
## Dependencies & Ordering

### Strictly ordered — 0 → 1 → 2 → 3

| Phase | Depends on | Why the order cannot be relaxed |
| --- | --- | --- |
| 0 | — | The DTOs, the two `types` modules, and the ignored matrix are the red target for every later phase |
| 1 | 0 | The projection split needs `Committed`/`CommitError` to exist; the flag must stay `false` |
| 2 | 1 | `NodeCommit` inserts through `put_committed`; the refusal machinery and daemon flag seam land here, the flag itself flips at T120 after all six protocol surfaces are converted |
| 3 | 2 | Create/drop are committed through the same service and resolve ids from committed metadata; `pin_replicas` loses its fallback only once the placement row is guaranteed |

### Independently revertible — 4 → 8, once 3 has landed

| Phase | Surface | Revert cost |
| --- | --- | --- |
| 4 | Redis | Clean revert to the temporary adapter of T026; the `067` dialect suite is the tripwire |
| 5 | PostgreSQL | **Not** independently revertible once phase 1's flag is on — the boundary is 5 onward |
| 6 | Cassandra | Clean: the private WAL was demoted, not deleted, so no data migration |
| 7 | S3 + WebDAV | Deliberate regression back to the `LIVE` constant, recorded in the phase report |
| 8 | MongoDB | Clean: `LIVE_REPLICAS` returns and `w` returns to the clamped value |

### 9 and 10

- **Phase 9** depends on phase 2 (the frame fields of T023 and `coordinate_write`'s applied version of T022), on phase 4 (`NX`/`XX`, T052), on phase 6 (LWT, T070), and on the surfaces whose token carriers it wires (4, 5, 6, 7). It must not start before the matrix is green at phase 8.
- **Lease window.** The key-lease ops and apply land in phase 3 (T033, T036); enforcement lands only in T099. Phases 4–8 therefore commit mutable mutations with no lease check and no `LwwInterim` marker. That window is a known, named gap in this feature and is closed by phase 9; no phase-4–8 exit criterion may claim FR-026.
- **Phase 10** depends on everything: the counter assertion needs the production flag (2) and the conversions (4–8); the guard scan needs all six handler conversions; the restore proof needs the single write format (2, 4–8); the fsync retention assertion needs the untouched durability vector.

### Per-phase estimate (an estimate, not a measurement)

| Phase | Content | Task range | Tasks | Estimate (dev days) |
| --- | --- | --- | --- | --- |
| 0 | Contract crate, `types` idempotency/definition modules, level unit tests, fence pin, nine-case ignored matrix | T001–T009 | 9 | 1 |
| 1 | Catalog projection split, `commit_requires_async`, counter | T010–T016 | 7 | 4 |
| 2 | `NodeCommit`, injection, ingest/syslog/job-driver, flag seam (flag armed by T120) | T017–T030 | 14 | 4 |
| 3 | Container/placement Raft metadata, `demo/redis` removal | T031–T045 | 15 | 5 |
| 4 | Redis `store_entry`/`delete_entry`, 32 call sites, entry not raw bytes | T046–T053 | 8 | 4 |
| 5 | PostgreSQL document rows, async executor | T054–T063 | 10 | 6 |
| 6 | Cassandra `TableStore` shim, WAL/ring/hints demoted, LWT compare | T064–T072 | 9 | 6 |
| 7 | S3 + WebDAV `exec_async`, applied-level honesty | T073–T080 | 8 | 4 |
| 8 | MongoDB write/read concern from `ReplicaView`; production flag armed (T120) | T081–T090, T120 | 11 | 3 |
| 9 | Idempotency token, `expected` compare, per-protocol carriers, key lease | T091–T106 | 16 | 4 |
| 10 | Anti-regression, observability, restore proof | T107–T119 | 13 | 4 |
| **Total** | | **T001–T119, T120** | **120** | **45 (range 38–52)** |

The first useful result — a real quorum behind a non-Redis-`SET` path plus committed definitions — is available at the end of phase 3 (~14 dev days). The full six-surface matrix is green at the end of phase 8 (~37 dev days). The milestone claim additionally needs phase 9 and phase 10.

### Within each phase

1. The failing test task first, then the code task it guards; a code task that no test guards is a defect in this list. The seven assertions that used to sit inside a code task now each have their own preceding failing-test task (T034→T038, T057→T058, T060→T061, T084→T085, T088→T089, T105→T106, T115→T116).
2. An un-ignore task is the first test task of the phase that makes the case pass, so the case is genuinely red before the conversion.
3. Data-model and apply order: record type → apply → forward append → service method → surface conversion.
4. No task holds the catalog `RwLock` across an `.await`, and no task introduces `Handle::block_on` on a request path.

### Parallel opportunities (within a phase only)

- T012/T014 (`types/src/error.rs` vs `types/src/catalog.rs`) — different files; the counter and the new error variant do not touch each other.
- T018/T019/T020/T021 (node commit, job driver, guard, frame decode) — four different files.
- T041/T042 (`query/catalog_exec.rs` vs `handler-s3/dispatch.rs`).
- T093/T094/T095 (version log, apply, lease tests) — three different files.
- T100/T101/T102 (S3+WebDAV, PostgreSQL, Cassandra carriers) — different crates.
- T107/T108/T110/T111 (observability unit, duration unit, restore process, guard scan) — four different files.
- Never parallelise two tasks that edit `crates/spacestoraged/tests/operational_cluster_commit.rs`; each surface phase owns that file sequentially.

---

## Deferred (not tasks in this feature)

Copied from `plan.md` [Deferred](plan.md#deferred-not-in-this-plans-implementation) and `spec.md` [What stays deferred](spec.md#what-stays-deferred). Do not create tasks for these, and do not check off deferred rows in `docs/milestones/007-complete-product.md` or `docs/milestones/009-full-product.md` when `030` goes green.

- Downgrading a requested level; any "best effort" read that reports the requested level.
- Forwarding a mutation to a key-lease holder's `replication_address`. The committed lease, the commit-path check, the non-leader refusal, and the `LwwInterim` marker ship here (T095, T099, T106); routing does not, and a non-leader refuses by name until it does.
- Element-granular commit keys for mutable collections (per list element, per hash field).
- Idempotency token history across supersession; tombstone compaction, including the HLC retention window.
- Conditional writes beyond Cassandra LWT and Redis `NX`/`XX`: S3/WebDAV `If-Match`/`If-None-Match`, MongoDB `findAndModify`, and PostgreSQL conditional forms stay refused by name.
- ClickHouse, OpenSearch, vector, and timeseries on the commit primitive: only the mount point exists after phase 0, and they remain outside the converted set of T111.
- Background anti-entropy beyond repair attached to a `QUORUM` read; hinted handoff; cross-domain followers and promote; anti-affinity placement.
- Multi-process orchestration from one command; auto-bootstrap of `ControlPlane` on every membership start.
- Billing and invoicing; OTLP/Kafka/syslog export; durable audit log on the local WAL; optional `/metrics` authentication; `/ui` browser coverage.
- MongoDB transactions, change streams, server sessions; PostgreSQL `SERIALIZABLE`; S3 lifecycle; Redis RESP3; ClickHouse `system.grants` and `KILL QUERY`; OpenSearch scripts and multi-shard create; `EACH_QUORUM` on an asynchronous remote.
- Stock ClickHouse and OpenSearch parity, native compression, and differential test matrices.
- A five-process or larger proof. Three-process proofs are the acceptance size for this feature.

---

## Traceability

### Functional requirements → tasks

| FR | Requirement (short) | Tasks |
| --- | --- | --- |
| FR-001 | One shared commit primitive is the only ack path for persistent/hybrid writes | T024, T026, T046–T053, T054–T063, T064–T072, T073–T080, T081–T090, T111 |
| FR-002 | Commit precedes the local projection; ack only after `Ok` | T013, T024, T049, T059, T067, T086 |
| FR-003 | Async end to end; synchronous persistent write returns `commit_requires_async` | T010, T012, T013, T015, T016, T030, T058, T061, T120 |
| FR-004 | Commit unit is the canonical encoded value; request carries no identity fields | T007, T024, T049, T050, T067 |
| FR-005 | `Committed` carries identity, version, counts; handlers report from it | T007, T018, T024, T077, T085, T106 |
| FR-006 | One `op_id` and HLC per call, reused across replica attempts | T018, T022, T024 |
| FR-007 | Optional token: replay, conflict, supersession as a new operation | T023, T091, T092, T096, T098 |
| FR-008 | Per-protocol token carriers; MongoDB `lsid`/`txnNumber` refused by name | T089, T100, T101, T102, T103 |
| FR-009 | Optional `expected` version compare; only LWT and `NX`/`XX` wired | T023, T052, T070, T098, T104 |
| FR-010 | Create/drop/replica list are committed cluster metadata | T031, T036, T037, T038, T039, T043, T071 |
| FR-011 | Initial replica list committed at creation; no fabricated placement | T033, T036, T039, T044, T045 |
| FR-012 | Local definition cache is not the authority | T032, T040, T043 |
| FR-013 | Requested read level met by real acks or refused | T002, T009, T024, T056, T074, T083 |
| FR-014 | Scans local and documented per surface, claiming no level | T118 |
| FR-015 | Reported level equals what was counted; `Applied-Quorum`, `effective w` | T075, T077, T082, T085, T106 |
| FR-016 | Quorum failure is a named error with level, acks, misses; no downgrade | T018, T024, T074, T082, T109 |
| FR-017 | Memory containers: no persistent quorum, not crash-durable, acks counted separately | T002, T009, T024, T047, T106 |
| FR-018 | Six surfaces commit; Redis routes every encoded-entry writer | T047, T049, T050, T058, T067, T076, T085, T111 |
| FR-019 | Background writers commit; materialization marked non-acknowledging; dual-write order | T019, T027, T028, T029, T111, T113 |
| FR-020 | Contract mountable under the four deferred engines without a shape change | T007, T008, T119 |
| FR-021 | Old values readable by interpretation; format version retained and a future major refused | T048, T093, T096 |
| FR-022 | Restore consumes the written format onto a fresh data directory | T110, T117 |
| FR-023 | Production refusal active; uncommitted counter observable and zero | T010, T013, T015, T020, T030, T111, T113, T120 |
| FR-024 | Uncommitted counter, quorum-failure counter, lag as HLC difference, fsync timing kept | T107, T112, T113, T114, T115, T116 |
| FR-025 | Unconverted surfaces keep behaviour and report no applied level | T111, T119 |
| FR-026 | Key lease committed, checked on the commit path, non-leader refusal, `LwwInterim` | T033, T036, T095, T099, T106 |

No FR is without a task.

### Success criteria → proving tasks

| SC | Proving tasks |
| --- | --- |
| SC-001 | T046–T053 (Redis), T054–T063 (PostgreSQL), T064–T072 (Cassandra), T073–T080 (S3/WebDAV), T081–T090 (MongoDB) — one un-ignored matrix case per surface |
| SC-002 | T018, T024 (named miss, no downgrade), T074 (one-of-three `QUORUM` read), T082 (two-of-three-dead write), T109 (named failure while failing) |
| SC-003 | T091 (replay and conflict on three surfaces, version count unchanged), T092 (supersession is a new operation), T098, T104 (LWT race against the compare) |
| SC-004 | T075 and T077 (`Applied-Quorum` equals counted acks), T081–T082 (`effective w: 2`, `w: 3` → `NotEnoughReplicas`, `w: 2` with two dead), T084, T085 |
| SC-005 | T031 (create, describe and read on a survivor after `SIGKILL`), T032 and T045 (`PlacementUnsatisfiable`, no fallback row) |
| SC-006 | T110 (three surfaces restored onto a new empty data directory), T117 (single restore entry, no second production writer) |
| SC-007 | T010 (refusal unit tests), T011 and T014 (counter 0→1), T020 and T113 (counter zero across the matrix, positive control), T111 |
| SC-008 | T003 (fence pin repaired to `0xcf639b6f05e2e9ba`) plus every phase's exit-criteria run of `cargo test -p spacestorage-conformance` and `--features complete-product` |
| SC-009 | This section's Deferred list plus T119 (ledgers untouched, deferred engines recorded) |

---

## Phase 11: Convergence

- [X] T121 [US1] [GATE] Finish T120 production arming: return `true` from `commit_path_production` in `crates/node/src/lib.rs` so `Node::new` builds a production catalog via `with_production(commit_path_production(&cfg))`, replace `a_production_catalog_refuses_synchronous_put` with `the_daemon_configuration_arms_the_refusal` in `crates/conformance/tests/commit_path_guard.rs` that builds `node_config(tempdir)` and asserts `commit_path_production(&cfg)` is `true` and a catalog shaped like the daemon refuses a synchronous persistent `put` with `commit_requires_async`; drop or rewrite the stale lifecycle comment that row hooks stay installed until T120 now that `install_daemon_durable_hooks` installs create-only hooks; Check: `cargo test -p spacestorage-conformance --test commit_path_guard` green, `cargo test -p spacestoraged --test operational_cluster_commit lost_second_ack` green (FR-003, FR-023, SC-007, T120 partial)

## Phase 12: Convergence

- [X] T122 CRITICAL Await the async object commit path on every remaining S3 and WebDAV write: S3 HTTP `PUTOBJECT`, COPY, streamed PUT, and multipart complete in `crates/handler-s3/src/handler.rs` / `dispatch.rs` must call `put_object_with_meta_async` (or equivalent) instead of sync `put_object_with_meta` → `exec_async` → `run_query` → `block_in_place` + `Handle::block_on`; WebDAV `dispatch_async` must likewise await writes for PROPPATCH, LOCK, COPY/MOVE, and MKCOL markers instead of falling through to the sync put. Check: no S3/WebDAV request-path write calls `Handle::block_on`, `cargo test -p spacestorage-handler-s3` and `cargo test -p spacestorage-handler-webdav` green, and `cargo test -p spacestoraged --test operational_cluster_commit` S3/WebDAV cases green (Constitution II, plan: async request path, CC-001) (contradicts)
- [X] T123 Convert MongoDB index sidecar writes to the commit path in `crates/handler-mongodb/src/command.rs`: `createIndexes` definition and backfill puts, insert/update/delete index maintenance (`write_index_entries` / `remove_index_entries`), `dropIndexes` deletes, and the TTL sweep in `crates/query/src/document_scan.rs` (`sweep_expired_by_namespace` via `crates/node/src/job_driver.rs`) must commit then `put_committed` / `delete_applied`, never production `catalog.put` / `delete_row`. Remove the MongoDB `ALLOWED_SYNC_LINES` entries from `crates/conformance/tests/commit_path_guard.rs`. Add a daemon or production-catalog test that `createIndexes` and an indexed insert succeed and `spacestorage_catalog_put_uncommitted_total` stays zero. Check: no `cat.put(` / `catalog.put(` / `.delete_row(` remains outside `#[cfg(test)]` in `crates/handler-mongodb`, the T111 scan passes without the MongoDB allowlist, and the new production test is green (FR-001, FR-003, FR-018, FR-019, FR-023, SC-007, US5/AC2, T086, T111) (partial)
- [X] T124 Route MongoDB `create`, `drop`, `dropDatabase`, sidecar create, and insert auto-create in `crates/handler-mongodb/src/command.rs` through `CommitService::create_container` / `drop_container` so a MongoDB-created collection is committed cluster metadata with a replica list before the first write. Check: `create` of a new collection followed by `insert` succeeds on the daemon (no `namespace_not_found:container`), a survivor can describe that collection after the creating process is killed, and a local-only definition is not treated as created (FR-010, FR-011, FR-012, US3) (partial)
- [X] T125 Route Cassandra user-row `INSERT`/`UPDATE`/`DELETE` for every keyspace through `RowDurability::Commit` in `crates/handler-cassandra/src/engine.rs`; keep `RowDurability::PrivateWal` for schema and `system_*` only, matching T068. Check: an `INSERT` into a non-`demo` keyspace commits through `CommitService` rather than `append_durable`, `cargo test -p spacestorage-handler-cassandra` green, and `three_process_cassandra` stays green (FR-001, FR-018, T068) (partial)
- [X] T126 Commit native CQL `CREATE KEYSPACE` / `CREATE TABLE` / `DROP` as cluster metadata through `create_container` / `drop_container` from `CassandraEngine::run_ddl` in `crates/handler-cassandra/src/engine.rs`, so a table created on the CQL port is visible as committed metadata before the first row write. Check: `CREATE TABLE` on a three-process cluster without a prior admin create, then `INSERT`, succeeds and a survivor can describe the table after the creating process is killed (FR-010, FR-012, US3) (partial)

## Phase 13: Convergence

- [X] T127 CRITICAL Await remaining S3 and WebDAV HTTP request-path reads so no converted object read calls `Handle::block_on`: WebDAV `dispatch_async` in `crates/handler-webdav/src/dispatch.rs` must await GET/HEAD/PROPFIND instead of falling through `_ => dispatch` to sync `get_resource` → `s3_dispatch` GETOBJECT, `stored_object_stat`, and `list_keys`; S3 `dispatch_async` in `crates/handler-s3/src/dispatch.rs` must await LIST and the other remaining read verbs instead of `_ => dispatch`; stop `require_read_quorum` → `block_commit(commit.replica_view)` and `run_query` → `block_in_place` + `Handle::block_on` on those HTTP paths when the requested read level is above `ONE`. HTTP S3 `UPLOADPARTCOPY` / `SSEKMS` stay named refusals. Check: no S3/WebDAV HTTP request-path read calls `Handle::block_on`, `three_process_webdav` and `webdav_quorum_read_honesty_with_one_alive` stay green, and `cargo test -p spacestorage-handler-s3` and `cargo test -p spacestorage-handler-webdav` green (Constitution II, plan: async request path, CC-001, SC-001, FR-013) (contradicts)
- [X] T128 Route CQL `DROP TABLE` / `DROP KEYSPACE` through `CommitService::drop_container` using the committed container identity (`container_for` / `committed_container_name`) in `crates/handler-cassandra/src/engine.rs`, not the bare table name. Check: `DROP TABLE analytics.events` removes committed metadata `analytics` / `analytics.events`, and a survivor no longer describes that table (FR-010, T126) (partial)
- [X] T129 Restore non-demo CQL tables from committed cluster metadata under the same namespace and container identity as writes: `merge_committed_containers` in `crates/handler-cassandra/src/committed_schema.rs` must not skip `record.namespace != product_namespace`, and `recover_from_catalog` in `crates/handler-cassandra/src/engine.rs` must resolve `container_id_for` with the table keyspace rather than `product_namespace`. Check: after `CREATE TABLE analytics.events` and `INSERT`, `SIGKILL` of the creating process leaves a survivor able to describe `analytics.events` and read the row (FR-010, FR-012, T125, T126, US3) (partial)
- [X] T130 Use the table keyspace as `ReadRequest.namespace` in `commit_warm_partition_read` and `lwt_expected` in `crates/handler-cassandra/src/engine.rs`, and stop returning `Ok(None)` from `lwt_expected` for a non-`demo` keyspace. Check: a `QUORUM` `SELECT` of a non-demo committed row reads the committed namespace, and `INSERT ... IF col =` on a non-demo table compares the committed version instead of treating the row as absent (FR-009, FR-013, T125) (partial)
- [X] T131 Route MongoDB `renameCollection` in `crates/handler-mongodb/src/command.rs` through committed create/drop cluster metadata so the new collection name is committed before it is treated as created, including the `__mdb.idx.*` sidecar and `dropTarget`. Check: rename on the daemon does not leave the new name only in the local catalog, and a survivor describes the renamed collection after the renaming process is killed (FR-010, FR-012, US3) (partial)

## Phase 14: Convergence

- [X] T132 Commit MongoDB `renameCollection` cluster metadata before the new name is treated as created: in `crates/handler-mongodb/src/command.rs`, do not `rename_container` the source (or `__mdb.idx.*` sidecar) in the local catalog first; `create_committed_container` in `crates/handler-mongodb/src/commit_path.rs` currently returns on local `describe` and skips `CommitService::create_container`, and `rename_container` keeps the old container id. Commit the target collection and sidecar (and the `dropTarget` replacement) under `container_id_for` of the new name, then project locally. Check: rename on the daemon does not leave the new name only in the local catalog, cluster metadata holds the new collection and sidecar, and a survivor describes the renamed collection after the renaming process is killed (FR-010, FR-012, US3, T131) (partial)
- [X] T133 Project committed container drops onto every node's local catalog and CQL schema: `sync_from_cluster` in `crates/node/src/lifecycle.rs` and `merge_committed_containers` in `crates/handler-cassandra/src/committed_schema.rs` currently only install remaining records, and `tenancy_namespace_describe` lists the local catalog, so a survivor still describes a dropped container. Remove local projections whose committed definition is gone. Check: `DROP TABLE analytics.events` removes committed metadata `analytics` / `analytics.events`, and a survivor no longer describes that table (FR-010, FR-012, US3, T128) (partial)
- [X] T134 Commit CQL `CREATE TABLE` / `DROP TABLE` / `DROP KEYSPACE` cluster metadata before treating the local schema change as authoritative in `CassandraEngine::run_ddl` (`crates/handler-cassandra/src/engine.rs`): `exec::apply_ddl` currently mutates local schema first, then awaits `create_container` / `drop_container`. If the commit fails, restore the previous local schema. Check: a failed committed create does not leave the table describable from local schema alone, and a successful create is committed cluster metadata before the first row write (FR-010, FR-012, T126) (partial)
- [X] T135 Add a three-process proof that non-demo CQL tables survive creator kill under the committed identity: `CREATE TABLE analytics.events`, `INSERT`, `SIGKILL` of the creating process, then a survivor describes `analytics.events` and reads the row. Check: the new `crates/spacestoraged/tests/operational_cluster_commit.rs` case is green (FR-010, FR-012, US3, SC-005, T129) (partial)

## Phase 15: Convergence

- [X] T136 Commit MongoDB `renameCollection` document and sidecar rows under the new container identity before the success reply: `rename_collection` in `crates/handler-mongodb/src/command.rs` drops and recreates committed collection/sidecar metadata, then `project_rows` in `crates/handler-mongodb/src/commit_path.rs` only `put_committed`s the snapshot. Re-commit every snapshotted document and `__mdb.idx.*` row through `CommitService::commit` under `container_id_for` of the new name, then project. Check: on a three-process daemon, rename after insert, a majority `find` of that document succeeds on the writer, `SIGKILL` of the renaming process leaves a survivor able to describe the new collection and read the document, and the new `crates/spacestoraged/tests/operational_cluster_commit.rs` case is green (FR-001, FR-002, FR-010, FR-012, US3, T132) (partial)

## Phase 16: Convergence

- [X] T137 Inventory every acknowledged MongoDB document and `__mdb.idx.*` sidecar row before `renameCollection` drops the source: `snapshot_catalog_rows` in `crates/handler-mongodb/src/commit_path.rs` currently reads only the coordinating node's local catalog keys, and `rename_collection` in `crates/handler-mongodb/src/command.rs` then drops the source cluster-wide. After a `TWO` insert, a live replica that missed the third copy may still coordinate the rename (Constitution VI) and recommit only the rows it holds locally. Collect the committed row set through quorum point reads or an equivalent replica-visible inventory, then `recommit_and_project_rows` every acknowledged document and sidecar row under `container_id_for` of the new name. Check: insert at `w: 2` on writer A, `renameCollection` on a different live process B, majority `find` of that document on the new name succeeds, and `SIGKILL` of B leaves a survivor able to describe the new collection and read the document; the new `crates/spacestoraged/tests/operational_cluster_commit.rs` case is green per FR-001, FR-010, US1/AC1, US3/AC1, Constitution VI (partial)
- [X] T138 Keep previously acknowledged MongoDB rows reachable until `renameCollection` has committed them under the new container identity: `rename_collection` in `crates/handler-mongodb/src/command.rs` currently `drop_committed_container`s the source collection and `__mdb.idx.*` sidecar before `recommit_and_project_rows`. A failed or interrupted recommit after that drop makes previously acknowledged documents unreachable even when the rename does not return `ok: 1`. Create the target, recommit every inventoried row under the new identity, and drop the source only after those commits return success. Check: a rename whose recommit fails does not return success and a majority `find` of the previously inserted document on the source name still succeeds; the new `crates/spacestoraged/tests/operational_cluster_commit.rs` case is green per FR-001, FR-010, US1/AC2, T136 (partial)
- [X] T139 Fail the MongoDB `drop` / `dropDatabase` reply when committed container drop does not succeed: `drop_collection` and `drop_database` in `crates/handler-mongodb/src/command.rs` currently ignore `drop_committed_container` errors with `let _ =` and still return `ok: 1`. Propagate the named drop error and do not report success unless every targeted collection and sidecar drop committed. Check: a `drop` whose `CommitService::drop_container` fails returns `ok: 0` with the named error, and a successful drop leaves a survivor unable to describe the collection after `SIGKILL`; the new or extended `crates/spacestoraged/tests/operational_cluster_commit.rs` case is green per FR-001, FR-010, FR-012, US3 (partial)
- [X] T140 Do not project a MongoDB index or TTL delete unless the delete commit returned success: `remove_index_entries_async` and `drop_indexes` in `crates/handler-mongodb/src/command.rs`, and `sweep_expired_committed` in `crates/query/src/document_scan.rs`, currently ignore `commit_delete` / `commit` errors with `let _ =` and then `delete_applied`. If `write_index_entries_async` fails after a document commit, `commit_document_async` also `delete_applied`s the document locally without committing that delete. Propagate the commit error, leave the local projection unchanged on failure, and commit a compensating document delete before removing that projection. Check: a failed index or TTL delete commit does not `delete_applied`, a failed index write after insert does not hide the committed document from a majority `find`, and `spacestorage_catalog_put_uncommitted_total` stays zero per FR-001, FR-002, FR-019, SC-007 (contradicts)
