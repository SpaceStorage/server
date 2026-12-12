---
description: "Task list for the operational N-node cluster (028)"
---

# Tasks: Operational N-Node Cluster

**Input**: Design documents from `specs/028-operational-cluster/`

**Prerequisites**: `plan.md`, `spec.md`

**Tests**: Process tests spawn `CARGO_BIN_EXE_spacestoraged`. In-process labs are not acceptance. Milestone 1 process acceptance is already implemented in `crates/spacestoraged/tests/operational_cluster_raft.rs`. Milestone 2 and 3 tests are written first and stay unchecked until those tests pass. Deferred items in `spec.md` are not tasks.

**Organization**: Phases follow milestone order from `spec.md` (US1–US2 architecture and Raft, US3 quorum, US4 CLI). User stories: US1 metadata survival, US2 independent voter and replica sets, US3 durable quorum, US4 CLI and sessions.

## Format: `[ID] [P?] [Story] Description`

- **[P]**: Can run in parallel (different files, no dependencies on incomplete tasks in the same phase)
- **[Story]**: Maps to user stories US1–US4 in `spec.md`
- Every task includes at least one concrete file path

## Path Conventions

- Rust workspace root: `server/` (this repo)
- Crates: `crates/controlplane/`, `crates/membership/`, `crates/placement/`, `crates/replication/`, `crates/storage/`, `crates/clocks/`, `crates/node/`, `crates/spacestorage/`, `crates/spacestoraged/`

---

## Phase 1: Setup

**Purpose**: Pin the feature directory. Do not reopen closed ledgers.

- [X] T001 Confirm `.specify/feature.json` points at `specs/028-operational-cluster` and treat `specs/028-operational-cluster/spec.md` plus `plan.md` as the implementation checklist
- [X] T002 Record that `docs/milestones/007-complete-product` and `docs/milestones/009-full-product` stay closed and that `spec.md` "What stays deferred" is not a task phase

---

## Phase 2: Foundational — N-node sets (Blocking Prerequisites)

**Purpose**: Voter sets and replica lists are independent. Odd-size joint changes and `QuorumLevel` already exist. **Milestone 2 and 3 depend on this phase.**

- [X] T003 [US2] Keep `VoterSet::validate` and `VoterSet::majority` (`voters.len() / 2 + 1`) in `crates/controlplane/src/membership.rs` as an odd-size safety rule with no cap of three
- [X] T004 [US2] Accept voter sets of size 1, 3, and 5 and reject size 4 in `set_voters_odd_sizes_and_rejections` in `crates/controlplane/src/membership.rs`
- [X] T005 [US2] Accept a joint 3-to-5 proposal whose old and new majorities overlap, and reject an even set, a non-member, and a disjoint replacement, in `joint_three_to_five_requires_overlap` in `crates/controlplane/src/membership.rs`
- [X] T006 [US2] Accept a superset replica-set change and return `replica_drain_required` when a member is dropped in `replica_set_drop_returns_replica_drain_required` (`crates/controlplane/src/membership.rs`, `crates/placement/src/replica.rs`)
- [X] T007 [US2] Keep daemon admit from granting a vote: `recompute_voters` in `crates/membership/src/view.rs` preserves voter flags, and `AdmitMember` in `crates/controlplane/src/lib.rs` leaves the voter set unchanged until `MembershipOp::SetVoters`
- [X] T008 [US2] Compute write and read acks with `QuorumLevel::required_acks` in `crates/placement/src/quorum.rs` (defaults: one replica → write `ONE` / read `ONE`; three replicas → write `TWO` / read `ONE`; `QUORUM` of 3 is 2)
- [X] T009 [P] [US2] Take a list of `NodePlan`s in `crates/spacestoraged/tests/support/cluster.rs` so the acceptance suite passes three without a fixed-triple harness

**Checkpoint**: N-node predicates and the process harness are in tree. Five-process boot stays deferred.

---

## Phase 3: User Story 1 — Daemon Raft (Priority: P1)

**Goal**: Peered Raft, openraft log reload, explicit odd voter set, three-process namespace survival.

**Independent Test**: `cargo test -p spacestoraged --test operational_cluster_raft` — `three_process_namespace_survives_leader_sigkill`.

### Tests for User Story 1

- [X] T010 [US1] Three-process acceptance in `crates/spacestoraged/tests/operational_cluster_raft.rs`: bootstrap admits `db-b` and `db-c` without restarting `db-a`; voters stay `{db-a}` after join and after `AdmitMember`; `SetVoters` commits the three ids; `namespace create` commits; `SIGKILL` the leader; a survivor lists the namespace; restart loads the existing raft directory (`opening existing raft directory`, no `openraft persist reload failed`) and serves the namespace with commit index ≥ the create index

### Implementation for User Story 1

- [X] T011 [US1] Open daemon Raft with `start_raft_peered_with_secret` in `crates/controlplane/src/lib.rs` and `crates/controlplane/src/openraft_adapter.rs` (`BasicNode.addr` is internode `host:port`; `PeerRaftRegistry` stays the `inproc://` harness)
- [X] T012 [US1] Append production cluster metadata with openraft `client_write` in `RaftGroup::append_cluster` (`crates/controlplane/src/lib.rs`)
- [X] T013 [US1] Load `openraft_log.json` and `openraft_meta.json` in `MemLogStore::with_persist_dir` and fold committed entries through `StateMachineStore::fold_request` into `ApplyEngine` in `crates/controlplane/src/openraft_store.rs`
- [X] T014 [US1] Bootstrap `ControlPlane` only on the first `cluster.bootstrap` path in `crates/node/src/lifecycle.rs` (auto-bootstrap on every start stays deferred)
- [ ] T015 [US1] Assert in `crates/spacestoraged/tests/operational_cluster_raft.rs` that the committed voter set after leader `SIGKILL` is still the three ids committed by `SetVoters`

**Checkpoint**: SC-001 and SC-002 are implemented. SC-003 unit guards are implemented in Phase 2. T015 is the remaining milestone 1 assertion.

---

## Phase 4: User Story 3 — Leaderless durable quorum (Priority: P1)

**Goal**: One coordinator for Redis, PostgreSQL document rows, Cassandra, S3, WebDAV, and MongoDB. HLC order, idempotent apply, tombstones, quorum reads, repair that cannot overwrite a newer version. ClickHouse, OpenSearch, vector, and timeseries stay on their own engines.

**Independent Test**: Three-process Redis `SET` at write `TWO`, `SIGKILL` the coordinator, `QUORUM` `GET` on a survivor. Plus stale `ONE`, lost second ack, overlapping writes, tombstone replay, clock-floor restart, and torn DriveWal tail.

### Tests for User Story 3

> **NOTE: Write these tests FIRST; they must FAIL until the implementation tasks in this phase land.**

- [ ] T016 [P] [US3] Add a three-process Redis test under `crates/spacestoraged/tests/` (harness `tests/support/cluster.rs`): RF 3, write `TWO`, `SET` succeeds, `SIGKILL` the coordinator, `QUORUM` `GET` on a survivor returns the value, restart the coordinator, `QUORUM` `GET` there returns it (SC-004)
- [ ] T017 [P] [US3] Add a one-process test: persistent Redis `SET` at `ONE` fsyncs locally, does not dial, and survives restart; a memory-mode key does not survive (`crates/spacestoraged/tests/` or `crates/conformance/tests/`)
- [ ] T018 [US3] Add the failed-`TWO` case with one process left: `SET` at `TWO` does not ack a new key; a following `SET` at `ONE` does (`crates/spacestoraged/tests/`)
- [ ] T019 [US3] Add a Redis test that forces the second durable ack to fail and expects a protocol error with no silent downgrade to `ONE` (`crates/conformance/tests/` or `crates/replication/`)
- [ ] T020 [US3] Add the stale-read test: write `TWO` acked by A and B, `GET` `ONE` pinned to C returns the previous version, `GET` `QUORUM` returns the new version and repairs C with the winning `op_id` and HLC, a later `ONE` on C returns the new version and the WAL does not gain a second logical version (`crates/spacestoraged/tests/`)
- [ ] T021 [P] [US3] Add unit tests for `tick` with a backwards wall clock and `logical` at `u32::MAX`, for `observe` then `tick`, and for a cross-domain stamp that does not compare, in `crates/clocks/src/`
- [ ] T022 [US3] Add the clock-floor process test: fsync a persistent key, `SIGKILL` after the data fsync, restart with a clock file older than the WAL, next `SET` survives and compares greater than the WAL stamp (`crates/spacestoraged/tests/`)
- [ ] T023 [P] [US3] Add apply-function unit tests in `crates/replication/src/`: same `op_id` twice does not append; `op_id_conflict` on a different body; an older `op_id` after a newer version does not change the catalog, including a log where the older record is the one compaction would drop; repair of v2 after v3 appends nothing
- [ ] T024 [US3] Add the three-process overlapping-`SET` test and the tombstone test (`DELETE` with a higher HLC, restart all three, delayed pre-delete put does not resurrect) in `crates/spacestoraged/tests/`
- [ ] T025 [US3] Add the lost-response test: quorum is reached, the client connection drops, a later `SET` of a different value uses a new `op_id`, and `QUORUM` `GET` returns the new value (`crates/spacestoraged/tests/`)
- [ ] T026 [US3] Add the one-process DriveWal `sync_all` failpoint test: `SIGKILL`, restart, acknowledged prefix readable, torn tail absent (`crates/spacestoraged/tests/` or `crates/storage/`). Multi-drive snapshot edges stay deferred

### Implementation for User Story 3

- [ ] T027 [US3] Define `ReplicationPut` and `ReplicationDelete` (`op_id`, container id, key, value or tombstone, HLC, storage mode, domain, placement generation) and the pure apply function in `crates/replication/src/`
- [ ] T028 [US3] Apply on the local path in `crates/storage/src/` and `crates/replication/src/`: DriveWal fsync on the blocking pool, then catalog and content update, then the durable ack. The sync hook is that local apply only
- [ ] T029 [US3] Route the coordinator in `crates/replication/src/coordinator.rs`: pin replica list and generation, dial eligible replicas, apply locally with no TCP hop to self, one retry with the same `op_id`, count each replica once, fail with `placement_generation_changed` when generation moves, return level plus acks plus misses, no silent downgrade
- [ ] T030 [US3] Filter eligible acks in the coordinator using the existing domain and crash-durable filter plus membership of the pinned list (`crates/placement/src/lib.rs` `count_durable_acks` behavior, extended in the coordinator). Memory-mode acks do not count for a persistent container. Single-node `ONE` does not dial
- [ ] T031 [US3] Raise `DomainClock` to `max(clock file, WAL max HLC)` and fsync `{data_dir}/clocks/<domain>.json` before ready in `crates/clocks/src/` and node startup. Keep `tick` / `observe` / `max_stamp_skew` as health, not a reorder
- [ ] T032 [US3] Implement `QUORUM` read (majority, greatest HLC, fail with named misses) and post-response repair that reuses the winner's `op_id` and HLC and does not call `tick`, in `crates/replication/src/coordinator.rs`. A failed repair does not fail the read
- [ ] T033 [US3] Send persistent catalog writes from Redis, PostgreSQL document rows, Cassandra, S3, WebDAV, and MongoDB through the coordinator in `crates/node/src/handler/`. Handlers return client success only after coordinator success. They do not call `fanout_write`. Leave ClickHouse, OpenSearch, vector, and timeseries on their engines
- [ ] T034 [P] [US3] Add a unit scan that those six handlers have no private ack path, next to the forced second-ack Redis test from T019

**Checkpoint**: SC-004–SC-007 process tests pass. Tombstone compaction, protocol idempotency tokens, and background anti-entropy stay deferred.

---

## Phase 5: User Story 4 — CLI and admin sessions (Priority: P2)

**Goal**: The listed CLI commands call the node. L0, legal hold, CDC, and composition survive leader loss. A session minted on the leader validates on a survivor. Billing stays a calculator. Replica removal stays `replica_drain_required`.

**Independent Test**: Each command against a closed port (non-zero) and a live daemon (HTTP). L0 or legal-hold create, `SIGKILL` the leader, read from a survivor. Session minted on the leader authorizes a survivor.

### Tests for User Story 4

> **NOTE: Write these tests FIRST; they must FAIL until the implementation tasks in this phase land.**

- [ ] T035 [P] [US4] Add tests that `raft-status`, `controllers`, `l0`, `legal`, `cdc`, `composition`, `billing`, and `kms` exit non-zero against a closed port and perform the HTTP call against a live daemon (`crates/spacestorage/` and `crates/spacestoraged/tests/`)
- [ ] T036 [US4] Extend the three-process suite so an L0 or legal-hold record created through the CLI survives leader `SIGKILL` and is readable from a survivor (`crates/spacestoraged/tests/`). Cover CDC and composition with the same Raft read on a survivor
- [ ] T037 [US4] Add a process test that a session minted on the leader still authorizes a survivor after the leader is killed (`crates/spacestoraged/tests/`)
- [ ] T038 [P] [US4] Assert replica-set removal returns `replica_drain_required` on the admin path used by operators (`crates/controlplane/src/membership.rs` already has the predicate; add the admin-op assertion if the HTTP path does not yet return it)

### Implementation for User Story 4

- [ ] T039 [US4] Replace print-and-exit-0 for `l0`, `legal`, `cdc`, `composition`, `billing`, `kms`, `controllers`, and `raft-status` in `crates/spacestorage/src/main.rs` with `admin_client::run_admin_op` (`crates/spacestorage/src/admin_client.rs`). Non-zero exit when the node is down or returns an error
- [ ] T040 [US4] Submit an odd-sized voter-set change from `controllers` through the existing `SetVoters` admin op (`crates/spacestorage/src/later_client.rs`, `crates/admin-proto/src/ops.rs`). The three-process proof uses size 3
- [ ] T041 [US4] Store L0, legal hold, CDC, and composition catalogs on `GroupId::Cluster` instead of process-local maps (`crates/controlplane/src/`, `crates/node/src/handler/admin_http.rs`)
- [ ] T042 [US4] POST `/v1/billing/estimate` from `billing` and print the node's JSON. Leave it a calculator over caller-supplied numbers. GET `/v1/kms/status` from `kms` with no Vault client (`crates/spacestorage/src/`)
- [ ] T043 [US4] Sign admin sessions as HMAC tokens with the on-disk master key in `crates/node/src/handler/session_auth.rs` (or `crates/authz/`), keeping the existing expiry and cluster-admin versus namespace-scoped checks. Any living process validates the token. Leave the audit log in memory
- [ ] T044 [US4] Leave `GET /metrics` unauthenticated on the admin listener in `crates/node/src/handler/admin_http.rs`

**Checkpoint**: SC-008 passes. `/metrics` authentication, durable audit, invoicing, and browser `/ui` coverage stay deferred.

---

## Dependencies & Execution Order

### Phase Dependencies

- **Setup (Phase 1)**: No dependencies — done
- **Foundational (Phase 2)**: Done — blocks milestone 2 and 3
- **User Story 1 (Phase 3)**: Process proof and Raft wiring are done. T015 is the remaining assertion and does not block milestone 2
- **User Story 3 (Phase 4)**: Depends on Phase 2. Tests T016–T026 before implementation T027–T034
- **User Story 4 (Phase 5)**: Depends on Phase 3 Raft log for catalog survival. Tests T035–T038 before implementation T039–T044

### User Story Dependencies

- **US1 (P1)**: Implemented except T015
- **US2 (P1)**: Implemented in Phase 2. Live 3-to-5 and rebalance are deferred, not tasks
- **US3 (P1)**: After Phase 2. Does not require T015
- **US4 (P2)**: After the cluster Raft log can commit and survive leader loss (Phase 3)

### Within Each User Story

- Tests before implementation in Phases 4 and 5
- Do not mark a task `[X]` until the guarded test passes
- Do not mark deferred roadmap items `[X]` when a milestone goes green

### Parallel Opportunities

- Phase 4 tests T016, T017, T021, and T023 touch different files and can start together
- T019 and T034 share the handler-scan guard; T034 follows T033
- Phase 5: T035 and T038 can start in parallel; T036 and T037 share the three-process harness and should land in one file without overlapping edits

---

## Parallel Example: User Story 3

```bash
# Tests first (fail until implementation lands):
# T016 three-process Redis quorum kill in crates/spacestoraged/tests/
# T021 clock unit tests in crates/clocks/src/
# T023 apply-function unit tests in crates/replication/src/

# Then coordinator and handlers:
# T029 crates/replication/src/coordinator.rs
# T033 crates/node/src/handler/
```

---

## Implementation Strategy

### MVP First (Milestone 1)

1. Phase 1 and Phase 2 are done
2. Phase 3 process proof is done (`operational_cluster_raft.rs`)
3. Finish T015 (voter set unchanged by kill) when touching that test
4. **STOP and VALIDATE**: `cargo test -p spacestoraged --test operational_cluster_raft`

### Incremental Delivery

1. Milestone 1 Raft proof — done aside from T015
2. Milestone 2 coordinator, HLC, idempotency, tombstones, quorum read, torn WAL
3. Milestone 3 CLI, Raft catalogs for L0 / legal / CDC / composition, session HMAC
4. Leave the deferred list in `spec.md` deferred

---

## Notes

- Task IDs are sequential T001–T044; do not renumber when marking complete
- Milestone 1 acceptance that the three-process test already encodes is `[X]`. T015 is the acceptance bullet that test does not yet assert
- Agents do not commit. Do not edit `docs/milestones/009-full-product.md` deferred rows as part of this feature
- Deferred, not tasks: five-process CI boot, rebalance, replica drain beyond the `replica_drain_required` refusal, live 3-to-5, protocol idempotency tokens, tombstone compaction, `GroupId::Namespace` writes, background anti-entropy, invoicing, ClickHouse and OpenSearch across processes, vector and timeseries fan-out, backup restore, multi-drive snapshots, OTLP and log sinks, durable audit, `/metrics` auth, `/ui` browser coverage, cross-domain followers, auto-bootstrap on every start, one command that starts several processes
