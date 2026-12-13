---
description: "Task list for replica drain, rebalance, and five-process cluster proof (029)"
---

# Tasks: Replica Drain, Rebalance, and Five-Process Cluster Proof

**Input**: Design documents from `specs/029-replica-drain-rebalance/`

**Prerequisites**: `plan.md`, `spec.md`, `research.md`, `data-model.md`, `contracts/`, `quickstart.md`

**Tests**: Independent tests and success criteria SC-001–SC-005 require process tests with `CARGO_BIN_EXE_spacestoraged`. Write process and new unit tests **before** the implementation tasks that make them pass. In-process labs are not acceptance. Do **not** edit `specs/028-operational-cluster/tasks.md` or weaken `028` unit/process assertions. `spec.md` “What stays deferred” is not a task phase.

**Organization**: Sequential milestones **M1 → M2 → M3** (US1 → US2 → US3). Complete each phase checkpoint before starting the next. `[P]` marks independent file work within a phase only.

## Format: `[ID] [P?] [Story] Description`

- **[P]**: Different files, no dependency on incomplete tasks in the same phase
- **[Story]**: `US1`, `US2`, or `US3` on user-story phase tasks only
- Every task names at least one concrete file path

## Path Conventions

- Workspace root: `server/` (this repo)
- Crates: `crates/controlplane/`, `crates/placement/`, `crates/replication/`, `crates/storage/`, `crates/admin-proto/`, `crates/node/`, `crates/observability/`, `crates/spacestorage/`, `crates/spacestoraged/`

---

## Phase 1: Setup

**Purpose**: Pin the feature directory and scope boundaries.

- [X] T001 Set `.specify/feature.json` to `{ "feature_directory": "specs/029-replica-drain-rebalance" }` and treat `specs/029-replica-drain-rebalance/spec.md` plus `plan.md` as the implementation checklist
- [X] T002 Record in the implement log that `docs/milestones/007-complete-product.md` and `docs/milestones/009-full-product.md` stay closed, deferred rows in `009` are not checked off, and `028` predicate unit tests must keep their current assertions unchanged

---

## Phase 2: Foundational — Committed replica list, generation pin, removal predicate (Blocking)

**Purpose**: Per-container `ContainerPlacement` on `GroupId::Cluster`, quorum pin by committed list (not full roster), `placement_generation_changed`, and `propose_replica_set_removal` beside unchanged `propose_replica_set_change`. **Blocks all user stories.**

**Checkpoint criteria**: New unit predicates pass; Redis quorum pins RF-sized lists on a five-member roster; undrained drop still flows through `propose_replica_set_change` only.

### Tests for Foundational (write first — must FAIL until implementation)

> **NOTE: Run these before the implementation tasks below.**

- [X] T003 [P] Add `propose_replica_set_removal` unit tests in `crates/placement/src/replica.rs`: `Ok` when every id in `current \ proposed` is in the `completed` set; `ReplicaDrainRequired` when a removed id is not completed; superset with empty `completed` still `Ok`; leave existing `propose_replica_set_change` / `replica_set_superset_ok_and_drop_requires_drain` assertions untouched
- [X] T004 [P] Add apply-time and pre-append tests for `UpsertPlan` in `crates/controlplane/src/cluster.rs` (or `membership.rs`): a different `kind` on the same `container_id` rejects append (`placement_plan_conflict`); same-kind phase upserts accept at apply (`Drain` `copying`→`complete`; rebalance `copying`→`joined` via the atomic superset op per `contracts/replica-commit.md`); do **not** assert a same-kind duplicate start (e.g. second drain `UpsertPlan` while still `copying`) as apply-time conflict—operator duplicate `replica_drain` stays HTTP 409 in T015
- [X] T005 [P] Add `set_voters_leaves_container_placement_unchanged` in `crates/controlplane/src/membership.rs`: apply `ClusterOp::SetVoterSet` on state that already has `placements` and `plans` entries; assert byte-equal maps after apply
- [X] T006 [P] Add coordinator unit test in `crates/replication/src/coordinator.rs` that `QuorumError::GenerationChanged` formats as `placement_generation_changed` and that success path re-reads applied generation (mock or stub closure)

### Implementation for Foundational

- [X] T007 Add `ContainerPlacement` and `ContainerPlan` (`Drain` / `Rebalance` variants, fields per `data-model.md`: `replica_phase` `copying` | `complete` for drain, `copying` | `joined` for rebalance; advisory `keys_total` / `keys_copied`) plus `placements: BTreeMap<Uuid, ContainerPlacement>` and `plans: BTreeMap<Uuid, ContainerPlan>` on `ClusterState` in `crates/controlplane/src/cluster.rs`
- [X] T008 Extend `ClusterOp` in `crates/controlplane/src/cluster.rs` with `CommitReplicaList`, `UpsertPlan`, `ClearPlan`, and `CommitRemoval` per `contracts/replica-commit.md`; implement `ClusterState::apply` rules (generation `1` insert or `current + 1` only; same generation+set no-op; `UpsertPlan` rejects cross-`kind` conflict and allows same-kind phase upserts; rebalance `copying`→`joined` commits superset and phase atomically); `CommitRemoval` for standalone drain requires removed ids in drain `complete`; for rebalance in-plan retire it is legal while plan phase is `joined`, `proposed` equals `target`, and the leader’s FR-003 scan for the leaver finished (that scan is the completion token—not a drain `complete` phase on the rebalance plan)
- [X] T009 Expose placements/plans on `ClusterState` snapshots and fold them through openraft apply in `crates/controlplane/src/openraft_store.rs` / `ApplyEngine` so `ControlPlane::cluster_snapshot()` in `crates/controlplane/src/lib.rs` returns applied rows on every node
- [X] T010 Add `pub fn propose_replica_set_removal(current, proposed, completed: &BTreeSet<...>) -> Result<(), PlacementError>` in `crates/placement/src/replica.rs` and export from `crates/placement/src/lib.rs`; **do not** change `propose_replica_set_change` body or the `028` test `replica_set_drop_returns_replica_drain_required` in `crates/controlplane/src/membership.rs`
- [X] T011 Replace roster-wide `pin_replicas` in `crates/node/src/quorum.rs`: read `ContainerPlacement` for the handler container via `container_id_for` + control-plane snapshot; pin `replicas` and `generation` from that row; if no row, propose deterministic initial `CommitReplicaList` (admitted `Ready`, durable, same `quorum_domain`, sorted `node_id`, RF `1` if one eligible else `3` if ≥3, `PlacementUnsatisfiable` if exactly two eligible) through `append_cluster` then pin; stop using `MembershipView::secret_epoch` as placement generation
- [X] T012 Add `QuorumError::GenerationChanged` to `crates/replication/src/coordinator.rs` with `Display` `placement_generation_changed`; thread pinned `placement_generation` from `crates/node/src/quorum.rs` into write/read coordination; re-read applied generation before first dial and before returning success; do not count acks across generations on one op
- [X] T013 Add leader-side pre-append validation in `crates/controlplane/src/lib.rs` (or the cluster write path): reject `CommitReplicaList` when `expected_generation` ≠ applied generation with client-visible `placement_generation_changed`; initial commit uses openraft `client_write` so non-leader coordinators can still place the first list (Principle VI)

**Checkpoint**: Foundational unit tests green; three- or five-process Redis ops pin a three-member list when RF 3 is committed; `cargo test -p spacestorage-controlplane --lib replica_set_drop_returns_replica_drain_required` still passes unchanged.

---

## Phase 3: User Story 1 — Milestone 1: Drain then remove (Priority: P1) — MVP

**Goal**: Operator `replica_drain` → byte copy → `replica_phase` `complete` → `replica_set_change` drop commits; undrained drop still `replica_drain_required`; `QUORUM` reads survive on three processes.

**Independent Test**: `cargo test -p spacestoraged --test operational_cluster_drain` (SC-001).

### Tests for User Story 1

> **NOTE: Add `crates/spacestoraged/tests/operational_cluster_drain.rs` and register it in `crates/spacestoraged/Cargo.toml` **before** implementation; tests must FAIL first.**

- [X] T014 [US1] Implement `operational_cluster_drain.rs` using `crates/spacestoraged/tests/support/cluster.rs` (three `NodePlan`s): `SET` write `TWO` on `demo`/`redis`; `replica_set_change` drop before drain → HTTP 409 `replica_drain_required` and unchanged `replicas`; `replica_drain` → poll `replica_drain_status` until `replica_phase` `complete`; drop commits, `generation` increased, member absent; `GET` consistency `quorum` on survivor returns pre-drain value; superset `replica_set_change` during drain succeeds; `replica_undrain` before drop clears `plan`; after drop `replica_undrain_refused`
- [X] T015 [US1] Add `placement_plan_conflict` case in `operational_cluster_drain.rs`: after drain starts, a second `replica_drain` (or duplicate start) returns 409 `placement_plan_conflict` with `active_plan` in `details` per `contracts/admin-ops.md`

### Implementation for User Story 1

- [X] T016 [US1] Add `VersionLog::inventory_for_container` in `crates/storage/src/version_log.rs` that clones all rows for one `container_id` under the mutex and releases the lock before return (fields needed for `Put`/`Delete` per `contracts/byte-copy.md`)
- [X] T017 [US1] Add `ReplicationFrame::Inventory` request/response in `crates/replication/src/record.rs` and handle it on the replication listener in `crates/node/src/` (same path as existing `Put`/`Delete`/`Read`); respond with `placement_generation_changed` when request generation ≠ applied placement generation
- [X] T018 [US1] Implement leader-only copy worker in `crates/node/src/admin/mod.rs` (or a dedicated `crates/node/src/replica_plan_worker.rs` included from admin): drain path inventories draining member, forwards each stored row with unchanged `op_id`, HLC, body, and `placement_generation` via `dial_replica` / local apply and `StorageEngine::commit_version`; repeat until a full pass applies nothing; then append `UpsertPlan` with `replica_phase` `complete` and advisory key counts; no `DomainClock::tick` on copy path
- [X] T019 [US1] Start/resume worker tasks when the node becomes Raft leader and on `UpsertPlan`/`ClearPlan` apply: one task per container in `copying` or `joined`; phase `complete` has no copier; followers must not start duplicate tasks; check applied plan between keys and exit on `ClearPlan`
- [X] T020 [US1] Add `AdminOp` variants `replica_set`, `replica_drain`, `replica_drain_member`, `replica_undrain`, `replica_set_change`, `replica_drain_status` in `crates/admin-proto/src/ops.rs` per `contracts/admin-ops.md`
- [X] T021 [US1] Implement handlers in `crates/node/src/admin/mod.rs` and register cluster-admin gate matches in `crates/node/src/handler/admin_http.rs`: resolve `namespace`/`container` with `spacestorage_types::container_id_for`; 404 `not_found` for unknown catalog rows; JSON status shape with `replica_phase` (never member `"status":"draining"`); stable 409 codes `replica_drain_required`, `placement_plan_conflict`, `replica_undrain_refused`
- [X] T022 [US1] `replica_drain_member`: start `Drain` plan on every container listing `node_id` or return 409 `placement_plan_conflict` with no partial writes if any container already has a plan (`contracts/admin-ops.md`)
- [X] T023 [US1] `replica_set_change`: superset via `CommitReplicaList` + `propose_replica_set_change`; drop via `propose_replica_set_removal` with completed-drain set from applied plan phase `complete`, then `CommitRemoval` clearing plan and bumping generation
- [X] T024 [US1] After `CommitRemoval`, implement local retired-copy drop helper in `crates/node/src/` per `data-model.md` / `contracts/byte-copy.md`: delete local `VersionLog` row only when a `QUORUM` read on the new pin shows same or greater version; no replicated `Delete` frame
- [X] T025 [US1] Exclude replicas that appear in another container’s drain plan with `replica_phase` `copying` **or** `complete` from initial placement selection and from rebalance target eligibility (field on snapshot used by pin initial commit) in `crates/controlplane/src/cluster.rs` and admin validation for rebalance

**Checkpoint**: `cargo test -p spacestoraged --test operational_cluster_drain` passes (SC-001). Milestone 1 is the MVP.

---

## Phase 4: User Story 2 — Milestone 2: Rebalance on five processes (Priority: P1)

**Goal**: `replica_rebalance` to explicit target of size `replication_factor`; copy onto entering learner; superset commit; in-plan leaver drain; drop to target; interleaved `TWO` writes visible at `QUORUM` during and after move.

**Independent Test**: Rebalance section of `cargo test -p spacestoraged --test operational_cluster_five` (SC-002).

### Tests for User Story 2

> **NOTE: Create the five-process test file before rebalance implementation.**

- [X] T026 [US2] Add `crates/spacestoraged/tests/operational_cluster_five.rs` and `[[test]]` in `crates/spacestoraged/Cargo.toml`; bootstrap five `NodePlan`s, admit joiners, keep three voters until test calls `SetVoters`; RF 3 container on hosts `{A,B,C}`; start `replica_rebalance` target `{A,B,D}` with `D` a learner; assert `plan.kind` `rebalance` and phases; interleave `SET` `TWO` and `GET` `quorum` during move; final `replicas` equal target; `placement_plan_conflict` if a second plan op runs while first active; `SIGKILL` leader during copy then restart and assert resume without duplicate logical versions (SC-002, FR-009)

### Implementation for User Story 2

- [X] T027 [US2] Add `AdminOp::ReplicaRebalance` and `AdminOp::ReplicaRebalanceCancel` in `crates/admin-proto/src/ops.rs` and handlers in `crates/node/src/admin/mod.rs` per `contracts/admin-ops.md` (`target.len()` must equal `replication_factor`; eligible durable members in container `quorum_domain`; 400 `PlacementUnsatisfiable` on violation)
- [X] T028 [US2] Starting `replica_rebalance`: reject with `PlacementUnsatisfiable` when symmetric difference of `current` and `target` is not exactly one leaver and one entering member (proof swap stays `{A,B,C}`→`{A,B,D}`); else append `UpsertPlan` `kind` `rebalance`, `replica_phase` `copying`, record `target` and `leaver`; starting `replica_drain` while any plan exists returns `placement_plan_conflict` (both directions, FR-020)
- [X] T029 [US2] Worker rebalance **copying** phase in `crates/node/src/admin/mod.rs`: union inventories of current `replicas`; per key `coordinate_read` at `QUORUM` on current pin; apply winner’s stored record onto each **entering** member (`target \ replicas`) with unchanged `op_id`/HLC/generation; entering members not in client pin until superset commits
- [X] T030 [US2] When copying finishes, append one `ClusterOp` that sets `replicas` to superset `current ∪ target`, `generation + 1`, and `replica_phase` `joined` atomically (`contracts/replica-commit.md`); client ops pinned to old generation fail with `placement_generation_changed`
- [X] T031 [US2] Worker **joined** phase: run FR-003 drain-style scan for `leaver` against post-removal set (= `target`); on a clean pass append `CommitRemoval` with `proposed` = `target` while plan phase remains `joined` (completion token is that scan, not a drain `complete` phase upsert), then `generation + 1` and clear plan per `contracts/replica-commit.md` / T008
- [X] T032 [US2] `replica_rebalance_cancel`: in `copying`, `ClearPlan` only; in `joined`, `ClearPlan` leaving superset committed (no drop) per `data-model.md` transitions
- [X] T033 [US2] On leader resume after crash, rebalance worker continues from applied `replica_phase` (`copying` or `joined`) using idempotent `apply_record` outcomes `Duplicate`/`StaleNoop` (`contracts/byte-copy.md`)

**Checkpoint**: Five-process rebalance test passes (SC-002). Do not start Phase 5 until green.

---

## Phase 5: User Story 3 — Milestone 3: Five-process learners, 3→5 voters, coordinated proof (Priority: P1)

**Goal**: Admit-two-learners with three voters; live joint `SetVoters` to five; `SIGKILL` during joint step; coordinated rebalance + drain + remove with `QUORUM` read safety; `028` SC-003 unit predicates still pass.

**Independent Test**: Full `cargo test -p spacestoraged --test operational_cluster_five` (SC-003, SC-004).

### Tests for User Story 3

> **NOTE: Extend the same test binary; write scenarios before any test-only gaps are fixed.**

- [X] T034 [US3] Extend `operational_cluster_five.rs`: after admitting four joiners, assert exactly three `voter: true` and two learners non-voters until `SetVoters` with five ids (FR-011, US3 scenario 1)
- [X] T035 [US3] Record container `replicas` and `generation` after baseline writes; call `SetVoters` to all five admitted ids; assert `replicas` and `generation` unchanged (US3 scenario 2, FR-012)
- [X] T036 [US3] Start `SetVoters` 3→5 and `SIGKILL` one voter mid-admin-call; restart process; assert survivor voter set is either the previous three-id set or requested five-id set, size odd, and container replica list still the step-2 list (US3 scenario 3, `028` FR-009)
- [X] T037 [US3] Coordinated scenario in `operational_cluster_five.rs`: drive **one** `replica_rebalance` only (in-plan leaver retire—do **not** call `replica_drain` while the rebalance plan is active, FR-020); after copy finishes, after superset/`joined` commit, and after in-plan drop (`CommitRemoval`), each time poll `QUORUM` `GET` and assert the value is never older than the latest acknowledged write at read time; final three-member set matches intended hosts (US3 scenario 4, FR-013, SC-004)

### Implementation for User Story 3

- [X] T038 [US3] Fix any gaps found by T034–T037 only (harness helpers in `crates/spacestoraged/tests/support/cluster.rs`, membership labels, or admin polling); do not weaken assertions; do not change `028` voter unit tests in `crates/controlplane/src/membership.rs`
- [X] T039 [US3] Run the four `quickstart.md` unit predicate commands from the workspace root as separate invocations (SC-005): `cargo test -p spacestorage-controlplane --lib replica_set_drop_returns_replica_drain_required`; `cargo test -p spacestorage-controlplane --lib set_voters_odd_sizes_and_rejections`; `cargo test -p spacestorage-controlplane --lib joint_three_to_five_requires_overlap`; `cargo test -p spacestorage-placement --lib replica_set_superset_ok_and_drop_requires_drain` — do not spawn nested `cargo test` from inside a process test; do not edit `028` test bodies

**Checkpoint**: `operational_cluster_five` fully green (SC-003, SC-004). Unit predicates SC-005 verified.

---

## Phase 6: Polish and cross-cutting

**Purpose**: Operator CLI, metrics, `028` regression, merge gate.

- [X] T040 [P] Register `spacestorage_placement_copy_keys_total` with labels `op` (`drain`|`rebalance`) and `result` (`applied`|`duplicate`) in `crates/observability/src/catalog.rs` (no `container_id` label per CC-006)
- [X] T041 Wire copy-worker increments in `crates/node/src/admin/mod.rs` (or worker module) to that counter on each applied/duplicate key forward
- [X] T042 [P] Add CLI subcommands in `crates/spacestorage/src/args.rs` and dispatch in `crates/spacestorage/src/main.rs` (and helpers in `crates/spacestorage/src/later_client.rs` or `admin_client.rs`): `replica-set`, `replica-drain`, `replica-drain-member`, `replica-undrain`, `replica-drain-status`, `replica-set-change`, `rebalance`, `rebalance-cancel`, `rebalance-status` → matching `AdminOp` values per `contracts/admin-ops.md`; flags `--endpoint`, `--namespace`, `--container`, `--node-id`, `--target`
- [X] T043 Run `028` process regression: `cargo test -p spacestoraged --test operational_cluster_raft --test operational_cluster_data` per `quickstart.md`; fix only regressions caused by `029` without weakening assertions
- [X] T044 Run merge gate `cargo test -p spacestorage-conformance` and full `quickstart.md` unit predicate commands; document any intentional skips in the feature report only (do not check off `009` deferred rows)

---

## Dependencies and execution order

### Phase dependencies

| Phase | Depends on | Delivers |
| --- | --- | --- |
| 1 Setup | — | Pinned feature scope |
| 2 Foundational | Phase 1 | Committed replica list, generation pin, removal predicate |
| 3 US1 / M1 | Phase 2 | Drain + three-process proof (**MVP**) |
| 4 US2 / M2 | Phase 3 checkpoint | Rebalance + five-process rebalance proof |
| 5 US3 / M3 | Phase 4 checkpoint | Full five-process coordinated proof |
| 6 Polish | Phase 5 checkpoint | CLI, metrics, regression |

### User story order (strict)

Implement **US1 → US2 → US3** only. Do not start rebalance (US2) until `operational_cluster_drain` passes. Do not extend the five-process voter/coordinated tests (US3) until the rebalance portion of `operational_cluster_five` passes.

### Within each phase

1. Unit/process tests listed under “Tests for …” first (expect red).
2. Models and Raft apply before admin surfaces that append ops.
3. Admin read (`replica_set` / status) before mutating ops.
4. Copy worker after `Inventory` and `VersionLog` inventory exist.
5. Process test checkpoint before the next phase.

### Parallel opportunities (within a phase only)

- T003–T006 (foundational unit tests) may run together once Phase 1 is done.
- T040 and T042 (metrics catalog vs CLI args) may run together after Phase 5.
- Do **not** parallelize user stories across developers for this feature; milestone order is the delivery contract.

---

## Implementation strategy

### MVP first (Milestone 1 only)

1. Complete Phase 1–2 (setup + foundational).
2. Complete Phase 3 (US1): drain, removal, `operational_cluster_drain`.
3. **Stop and validate**: `cargo test -p spacestoraged --test operational_cluster_drain` and foundational unit tests.

### Incremental delivery

1. Phases 1–2 → quorum pins committed RF lists.
2. Phase 3 → operators can drain and drop replicas without losing `QUORUM` reads (three processes).
3. Phase 4 → rebalance onto a fifth host with byte copy.
4. Phase 5 → five-process membership growth and coordinated scenario.
5. Phase 6 → CLI, metrics, `028` regression, conformance gate.

---

## Notes

- Member drain remains `AdminOp::Drain` / `Undrain` (`011`); replica ops use `replica_phase` only.
- `propose_replica_set_change` stays the `028` undrained-refusal API; production drops use `propose_replica_set_removal`.
- One active plan per container; conflict code `placement_plan_conflict`.
- Redis acceptance path only for byte-quorum process proofs; other protocols are out of scope.
- Fsync stays inside `StorageEngine::commit_version` on the blocking pool; the copy worker does not hold catalog or `VersionLog` locks across dials.

---

## Phase 7: Convergence

- [X] T045 Pin quorum to the committed replica list only: in `crates/node/src/quorum.rs` `replica_targets_for_placement`, stop appending the local coordinator when its id is absent from `placement.replicas`. A learner or a retired host must not be `pinned` or count toward `required_acks`. After `CommitRemoval`, pinned length equals the committed list and the leaver’s id is not a legal ack. Do not change the pin when the local id is already in the list (028 three-node RF 3). per FR-005, plan: committed replica list pin, contracts/replica-commit.md generation pin, edge: stale copy on retired host (contradicts)
- [X] T046 Treat a copy pass as finished only when every destination confirms the key is durable. In `crates/node/src/replica_plan.rs`, a dial error, apply error, or missing replication address must fail the pass and must not advance drain `complete`, rebalance `joined`, or `CommitRemoval`. Count `applied`, `duplicate`, and `stale` as durable for that member; require that outcome on every remainder or entering member. `rebalance_retire_pass` must not turn a failed inventory (`unwrap_or_default` / `unwrap_or(0)`) into a clean FR-003 scan. per FR-003, FR-007, contracts/byte-copy.md drain and rebalance copy (partial)
- [X] T047 Delete a retired local version only when a QUORUM read of the new pin shows that version or a greater one. In `scrub_container_if_retired`, compare the quorum winner HLC to the local row; `Ok(None)`, a read error, or a winner older than the local row must leave the row. Do not emit `ReplicationFrame::Delete`. per FR-017, contracts/byte-copy.md local drop after removal (contradicts)

## Phase 8: Convergence

- [X] T048 Return the QUORUM winner record from the read used for rebalance copy and retired-copy scrub. In `crates/node/src/replica_plan.rs` `quorum_read_frame`, `coordinate_read_pinned` already yields a winner, but the function discards it and builds the `Put` or `Delete` from this node's local `VersionLog` (`stored_version`). On the scrub path the caller is outside `placement.replicas`, so that frame's HLC is the local row and the T047 comparison is local ≥ local: a successful read of an older pin version still deletes a newer local-only copy. Build the frame from the winning ack (the same fields as `winner_frame`: `op_id`, HLC, value or tombstone, `storage_mode`, domain, `placement_generation`), including when this node has no local row. `rebalance_copy_pass` must forward that winner onto each entering member. `scrub_container_if_retired` must delete a local row only when that winner HLC is ≥ the local row; a winner older than the local row, `Ok(None)`, or a read error must leave the row. Do not emit `ReplicationFrame::Delete`. per FR-007, FR-017, contracts/byte-copy.md rebalance copy and local drop (partial)