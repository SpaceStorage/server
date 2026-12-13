# Implementation Plan: Replica Drain, Rebalance, and Five-Process Cluster Proof

**Branch**: `029-replica-drain-rebalance` | **Date**: 2026-12-13 | **Spec**: [`spec.md`](spec.md)

**Input**: Feature specification from `specs/029-replica-drain-rebalance/spec.md`. Clarifications session 2026-12-13 locked replica drain versus member drain, replica undrain, one plan per container, drain completion and quorum, and Redis on five `spacestoraged` processes. Command names are fixed in this plan. Closed ledgers `007` and `009` stay closed.

## Summary

Operators can drain one replica of a container, then drop it from that container's committed replica list, and can rebalance replication factor 3 onto a chosen subset of a larger cluster. Client bytes move through the existing leaderless replication coordinator and internode frames. Raft on `GroupId::Cluster` stores the replica list, the placement generation, and the one active plan. A five-process suite admits two learners, commits a live joint voter change from 3 to 5, rebalances, drains, and removes a host, and checks `QUORUM` reads of acknowledged Redis values.

Milestone 1 is drain then remove on three processes, with an undrained drop still returning `replica_drain_required`. Milestone 2 is rebalance: copy onto the new host, commit a superset, drain the leaver, then drop it. Milestone 3 is the five-process proof, including joint voters 3→5 and `SIGKILL` during that change. Unit predicates from `028` stay as they are. In-process labs are not the acceptance proof.

## Technical Context

**Language/Version**: Rust edition 2024, `rust-version = 1.88` (workspace `Cargo.toml`). Tokio async/await. No new language and no new crate.

**Primary Dependencies**: existing workspace crates only — `spacestorage-controlplane` (`ClusterOp`, `VoterSet`, `validate_joint_voter_proposal`, `Raft::change_membership`), `spacestorage-placement` (`QuorumLevel`, `propose_replica_set_change`), `spacestorage-replication` (`coordinate_write`, `coordinate_read`, `ReplicationFrame`, `apply_record`, `dial_replica`), `spacestorage-storage` (`StorageEngine::commit_version`, `VersionLog`), `spacestorage-clocks` (`HlcStamp`), `spacestorage-membership`, `spacestorage-admin-proto` (`AdminOp`), `spacestorage-node`, `spacestorage-types` (`container_id_for`), `spacestoraged` tests, `spacestorage` CLI. No new dependency.

**Storage**: replica lists, placement generations, and drain/rebalance plans are cluster Raft metadata (`GroupId::Cluster`). Client bytes stay in DriveWal and `VersionLog` on the replicas. Copies reuse `ReplicationFrame::Put` and `ReplicationFrame::Delete` with the stored `op_id` and HLC. `GroupId::Namespace` is not written. No second consensus log.

**Testing**: process tests under `crates/spacestoraged/tests/`, spawned with `CARGO_BIN_EXE_spacestoraged` through the existing `support/cluster.rs` `NodePlan` list. Milestone 1: `cargo test -p spacestoraged --test operational_cluster_drain`. Milestones 2 and 3: `cargo test -p spacestoraged --test operational_cluster_five`. Unit tests of the drain predicate, plan conflict, and generation pin live in `placement`, `replication`, and `controlplane`. The `028` process tests and `028` voter-set unit tests keep their current assertions. The merge gate remains `cargo test -p spacestorage-conformance`.

**Target Platform**: the same `spacestoraged` process as today (Linux primary, macOS for development). One OS process per node. The harness starts three or five processes. Internode Raft and the replication listener stay the ports they already are.

**Project Type**: changes inside the existing monolith. Not a second database and not a supervisor that starts several processes from one command.

**Performance Goals**: no new throughput number. Metadata fan-out stays on the voter set (default 3, optional 5). Data fan-out is the container's committed replica list (proof uses 3; a rebalance superset uses 4 until the leaver is dropped). Per-replica dial timeout stays the coordinator's existing timeout, shorter than the client timeout. One retry per replica with the same `op_id`.

**Constraints**:

- Tokio async. Fsync stays inside `StorageEngine::commit_version` (`spawn_blocking` / the blocking pool). The copy worker dials outside the catalog lock and outside the `VersionLog` lock.
- Persistent acks wait for the `013` durability contract. Memory-mode acks do not count.
- Client bytes are never a Raft payload. Plan records store counts and member ids.
- Quorum is `QuorumLevel` against the pinned committed replica list. `TWO` stays 2 when a replica is down. Drain does not shorten that list.
- Voters stay an odd `BTreeSet`. Admit does not grant a vote. Default voter count stays 3 unless the operator calls `SetVoters` with 5.
- `/metrics` stays unauthenticated. Member drain (`AdminOp::Drain`) stays the `011` operation.
- Deferred rows in `docs/milestones/009-full-product.md` are not checked off. Anti-affinity, repair streams, hinted handoff, tombstone compaction, and client idempotency tokens stay deferred.

**Scale/Scope**: acceptance is five processes, three voters unless a test asks for five, replication factor 3, write `TWO`, read `ONE`, Redis on the shared coordinator. The code accepts any odd voter set the `028` joint check already accepts. A container's operator-facing target has length equal to its replication factor.

## Constitution Check

*GATE: evaluated before design detail. Re-checked after the milestone design below. No Complexity Tracking row.*

### Pre-design

Evaluated against `.specify/memory/constitution.md` (1.3.0) and the spec’s CC-001–CC-007, before the research decisions.

| Principle / constraint | Check at the gate | Verdict |
| --- | --- | --- |
| I. Rust-only | Work stays in existing Rust crates. No new runtime and no new crate. | **PASS** |
| II. Async Tokio; fsync off the worker | Copies and acks use the `013` / `028` durability path. Fsync stays on the blocking pool (CC-002). | **PASS** |
| III. One process | One `spacestoraged` per host. The harness starts five processes. No multi-process supervisor inside the daemon. | **PASS** |
| IV. Types, not a second engine | Drain and rebalance copy through leaderless replication. No second consensus implementation for data (CC-001). | **PASS** |
| V. Protocols on their ports | Acceptance is Redis on its existing port. Other catalog protocols are not the five-process gate (CC-007). | **PASS** |
| VI. Any node coordinates | Any admitted node may accept a Redis write. Quorum uses the container replica list. | **PASS** |
| VII. Placement labels | `quorum_domain` stays the HLC and write domain. `planet` stays a label. Anti-affinity stays the existing planner and is not this feature (CC-003). | **PASS** |
| VIII. Quorum | `QuorumLevel` against the pinned replica list, including the draining replica until removal commits. No silent downgrade (CC-002, CC-003). | **PASS** |
| IX. Namespace is the tenant | Containers stay namespace-scoped catalog rows. No second tenancy store and no invoicing (CC-005). | **PASS** |
| X. Observability contract | `/metrics` stays unauthenticated. New series may be added; names follow the existing catalog (CC-006). | **PASS** |
| XI. Documented configuration | No new required config block. Replication factor 3 and three voters remain the multi-host defaults. | **PASS** |
| XII. Raft metadata, local restore | Membership, the replica list, and plan state are `GroupId::Cluster`. Client bytes restore from DriveWal. Memory-mode content is not promised across restart (CC-001, CC-004). | **PASS** |
| XIII. Roles in the controller | Drain, rebalance, and replica-set changes are cluster-admin operations on the existing admin HTTP entry. No new role store (CC-005). | **PASS** |
| Spec CC-001–CC-007 | Same rows as XII, II, VIII, VI, VII, III, IX, XIII, X, and V. | **PASS** |

No pre-design row failed. Complexity Tracking stays empty.

### Post-design

| Principle / constraint | What the design actually does | Verdict |
| --- | --- | --- |
| I. Rust-only | Edits in `controlplane`, `placement`, `replication`, `storage`, `admin-proto`, `node`, `observability`, the `spacestorage` CLI, and `spacestoraged` tests. | **PASS** |
| II. Async; CC-002 | The copy worker clones a `VersionLog` inventory, releases the lock, then dials. Destination apply is `commit_version`, which `sync_all`s on `spawn_blocking`. | **PASS** |
| III / IV | Five OS processes in the proof. One Raft group for metadata. `ReplicationFrame::Inventory` is a read on that same frame enum. `PeerRaftRegistry` stays the in-process harness. | **PASS** |
| V / VI / VII | Redis port unchanged. Any node may pin the committed list and coordinate a write. Operator targets are explicit member ids in the source `quorum_domain`. `plan_replicas` is not on this path. | **PASS** |
| VIII | `required_acks` uses the pinned list length. The draining replica stays in the list until the removal op commits. A temporary superset of 4 raises `QUORUM` to 3 and leaves `TWO` at 2. | **PASS** |
| IX / XIII | Placement rows are cluster metadata keyed by the catalog container id. New admin ops use the existing cluster-admin gate. | **PASS** |
| X | `/metrics` stays open. One low-cardinality counter records copy results. Per-container progress is the admin status payload. | **PASS** |
| XI | Defaults stay in code: RF 3 when at least three durable members are admitted, RF 1 on a single member. No new conf key. | **PASS** |
| XII | `CommitReplicaList` and plan ops are `ClusterOp` values applied through the existing fold. `SetVoters` does not write the placement map. Restart resumes a plan from the applied log. | **PASS** |
| Architectural contract | The CLI is a client of `POST /v1/admin`. It does not grow a second metadata store. | **PASS** |
| CC-004 | Live 3→5 calls the existing `change_membership` path after `validate_joint_voter_proposal`. Admit still adds a learner. The five-process default before that call is three voters. | **PASS** |

Post-design gate passes. No Complexity Tracking row.

## Design

### What is already true

`028` shipped three-process Raft, Redis `coordinate_write` / `coordinate_read`, and `replica_drain_required` on any non-superset. The pieces this feature extends:

- `crates/placement/src/replica.rs` `propose_replica_set_change` returns `PlacementError::ReplicaDrainRequired` (`Display` `replica_drain_required`) unless `proposed` contains every current member. `crates/controlplane/src/membership.rs` `replica_set_drop_returns_replica_drain_required` locks that predicate. Those call sites stay unchanged (SC-005).
- `crates/controlplane/src/lib.rs` `voter_op` admits learners, then `Raft::change_membership`, then `ClusterOp::SetVoterSet`. `validate_joint_voter_proposal` is the overlap check.
- `crates/node/src/quorum.rs` `pin_replicas` currently appends every admitted Ready or member-draining roster entry and sets generation from `MembershipView::secret_epoch`. On five admitted members that pin is five long, so quorum would follow process count. This feature replaces that pin with the committed per-container list.
- `QuorumError` has no `placement_generation_changed` variant. `028` requires that code when the pinned generation moves. This feature adds it, because drain and rebalance are what bump the generation.
- `AdminOp::Drain` / `Undrain` are member drain (`011`): no new tenant connections and no new placements cluster-wide. Replica drain is a different op and a different status field.
- `crates/spacestoraged/tests/support/cluster.rs` already spawns a `NodePlan` list of any length, with distinct data directories and ports. Five plans use that harness. No new harness type.

`plan_replicas` keeps anti-affinity for its current callers. Drain and rebalance do not call it. Placement anti-affinity, repair streams, hinted handoff, and cross-domain source-log apply stay deferred.

### Committed replica list

One Raft map on `ClusterState`, `placements: BTreeMap<Uuid, ContainerPlacement>`, keyed by catalog container id. `container_id_for(namespace, name)` is the id the catalog already uses for a named container. The Redis proof's namespace and container are the handler's session values (config starter namespace `demo`, default container `redis` in `handler-redis`). Admin ops take namespace and container name, resolve the catalog id, and refuse a mismatch.

`ContainerPlacement` holds `container_id`, namespace, container name, `quorum_domain`, `replication_factor`, `generation` (`u64`, first commit is 1), and `replicas: BTreeSet<Uuid>`.

`pin_replicas` for a container:

1. Read the applied placement. The follower fold already exposes it on every node that has the log.
2. If a row exists, the pinned slice is exactly those members, including a draining member and including members whose dial later fails. Unreachable members stay in the slice so `required_acks` does not shrink.
3. If no row exists, commit an initial list, then pin that list. Eligible members are admitted, `Ready`, in the container's source `quorum_domain`, and durable (not memory-mode). A replica in `replica_phase` `copying` or `complete` on another container is not eligible for this list and is not a rebalance destination. That replica stays in the container that holds the phase until `CommitRemoval`. Sort by `node_id`. If one member is eligible, replication factor is 1. If at least three are eligible, replication factor is 3 and the list is the first three ids. Two eligible members is `PlacementUnsatisfiable` (the multi-host default is 3; this feature does not invent RF 2). The commit is deterministic, so two coordinators propose the same set.
4. Generation in the frame is `ContainerPlacement.generation`, not `secret_epoch`.

The initial commit uses the existing openraft `client_write` path so a Redis coordinator that is not the Raft leader can still place the list (Principle VI). Admin plan mutations may keep the existing non-leader `catalog_replicate_failed` when the node cannot submit; process tests send those ops to the current leader.

A committed generation change is the only writer of `generation`. It increases by 1. Apply of the same container, same generation, and same set is a no-op. A proposal whose expected generation is not the current generation is rejected before append.

`SetVoterSet` does not read or write `placements`. A unit test applies a voter change on a state that already has a placement and asserts the replica set and generation are unchanged.

### Quorum pin and generation

`coordinate_write` and `coordinate_read` gain `QuorumError::GenerationChanged`, `Display` `placement_generation_changed`.

The caller passes the generation it pinned and a closure that re-reads the applied generation. Before the first attempt, and before a successful return, a mismatch is `GenerationChanged`. Counted acks from the old pin are not returned as success and are not mixed with a later generation. Durable applies that already fsynced stay on those replicas. A Redis client retry is a new `op_id` and a newer HLC, as in `028`. The copy worker retries the same `op_id`, HLC, and body.

`required_acks` is `QuorumLevel::required_acks(pinned_list.len())`. `TWO` is 2 even when one pinned replica is down. `QUORUM` is `len/2+1` of that list. Acks whose `node_id` is outside the pin do not count. The existing early-stop once `durable >= required` stays: the draining replica is eligible, and a write does not need that replica's ack specifically when two other pinned replicas already acked.

Write `TWO` with fewer than two live durable replicas still fails closed (`quorum_unsatisfiable` / `quorum_miss`). Drain does not lower the level and does not pause the cluster.

### One plan per container

`ClusterState.plans: BTreeMap<Uuid, ContainerPlan>` holds at most one plan. Kinds are `Drain` and `Rebalance`. An operator start of `replica_drain`, `replica_rebalance`, or `replica_drain_member` while any plan row exists for that container fails with `placement_plan_conflict` and appends nothing. A second operator start of the same kind is the same conflict. A same-kind `UpsertPlan` from the copy worker that only advances `replica_phase` or advisory key counts is legal (`copying`→`complete`, `copying`→`joined`). Client Redis ops do not take this error; they take quorum errors or `placement_generation_changed`.

The worker runs on the current Raft leader. On apply of a plan in `copying` or `joined`, and again when leadership is gained, the leader starts one task per container if it is not already running. Phase `complete` waits for the operator drop and does not keep a copier. Followers do not start a second task. A crash resumes from the applied phase: the scan is repeated, and `apply_record` turns a repeated `op_id` into `Duplicate` or `StaleNoop`. Progress counters are advisory and are written once per scan pass, not once per key.

Cancel or replica-undrain clears the plan in one `ClusterOp`. The worker checks the applied plan between keys and stops. Applies already fsynced remain.

### Byte copy

The worker never puts key bytes in a `ClusterOp`.

`VersionLog` gains an inventory method that, under the mutex, clones the current rows for one container and then drops the lock. `ReplicationFrame::Inventory` is a read sibling of `ReplicationFrame::Read`: container id, domain, and pinned generation. The replica answers with those rows (`op_id`, HLC, tombstone, value, storage mode). No fsync on the inventory itself.

For each row the worker sends the stored record as `ReplicationFrame::Put` or `ReplicationFrame::Delete` through the existing dial / local apply. The frame keeps the stored `op_id`, HLC, body, and the record's original `placement_generation`. The worker does not call `DomainClock::tick` and does not allocate a new `op_id`. `apply_record` then matches `028`: same `op_id` and same body is success without a second append; a greater HLC appends; an older HLC is a no-op. Destination durability is `commit_version` (DriveWal `sync_all` on the blocking pool, then the version log).

`same_body` includes `placement_generation`. A copy that rewrote the generation would be `op_id_conflict`. Copies forward the stored record unchanged.

Tombstones are `ReplicationFrame::Delete` with the stored stamp. Absence of a key is not version zero. Tombstone compaction stays deferred.

Retired-copy deletion, after removal has committed, is a local drop of that container's rows on the removed member. It is not a replicated delete. The member deletes a key only after a read shows the committed list holds that version. If the check fails, the local row stays. Quorum exclusion happens when the list commits, not when the local drop finishes. `fanout_write` stays off this path.

Low-cardinality counter `spacestorage_placement_copy_keys_total`, labels `op` (`drain` or `rebalance`) and `result` (`applied` or `duplicate`), registered in the existing observability catalog. No `container_id` label. `/metrics` gains no authentication.

### Milestone 1 — Drain, then remove

Operator `replica_drain` names one member of one container. The member must be in the committed list. The plan phase is `copying`. A replica in `replica_phase` `copying` or `complete` on this container must not be chosen for another container’s initial list or as a rebalance destination. It stays in this container’s pin until `CommitRemoval`, so writes and reads still include it.

In-flight tenant work finishes under the request timeout `001` / `011` already own. Replica drain does not set member `draining` and does not refuse new connections on other containers.

Completion (FR-003): every key that has a durable version on the draining replica is durable on each member of `committed \ {draining}`. The worker inventories the draining replica, copies, and repeats until one pass copies nothing new. It then commits phase `complete` with the key counts. Until that commit, `replica_set_change` that drops the member still returns `replica_drain_required`.

The production check is a new function, `propose_replica_set_removal`, beside the old one. `propose_replica_set_change` is untouched, so the `028` unit test still sees `replica_drain_required` for a drop with no completion set. `propose_replica_set_removal` returns `Ok` for a standalone drain only when every id in `current \ proposed` is in the completed-drain set. For the rebalance in-plan retire it returns `Ok` while `replica_phase` is `joined`, `proposed` equals `target`, and the FR-003 scan has finished. That scan is the completion token. A superset still returns `Ok` with an empty completion set. A one-shot replace needs a completed drain for each missing id. The operator-facing sequence is still two commits (superset, then drop) inside rebalance, so a one-shot replace is not the rebalance path.

After `complete`, `replica_set_change` to the list without that member commits one `ClusterOp`: new replica set, generation + 1, plan cleared. Later `QUORUM` reads pin only the new list. A `QUORUM` read of a key acknowledged at write quorum before drain began returns a version at least that new (HLC / tombstone order from `028`).

Replica-undrain (`replica_undrain`) clears a `Drain` plan only while the member is still in the committed list. After the drop commits, the same call returns `replica_undrain_refused`. Re-adding the member is a superset `replica_set_change`. Undrain of a member that is in the list and not draining is a no-op success. CLI and JSON use `replica_undrain` and `replica_phase`. They do not reuse `Undrain` or `"status":"draining"`.

`replica_drain_member` starts one `Drain` plan per container that lists that member. If any of those containers already has a plan row of either kind, including an existing drain, the op appends nothing and returns `placement_plan_conflict`.

Three-process test `operational_cluster_drain`: write `TWO`, drain one replica, wait for `complete`, drop it, `QUORUM` `GET` the value on a survivor. A second case proposes the drop with no drain and expects `replica_drain_required`. A superset proposed during drain is accepted.

### Milestone 2 — Rebalance

Operator `replica_rebalance` names a target set whose size equals the container's `replication_factor`. Every id is an admitted durable member of the source `quorum_domain`, and none is in `replica_phase` `copying` or `complete` on another container. The op stores one `Rebalance` plan in phase `copying` and appends no replica-list change yet.

Let `entering` be `target \ current` and `leaving` be `current \ target`. For this feature that symmetric difference must be exactly one leaver and one entering member; otherwise the result is `PlacementUnsatisfiable` and nothing is appended. The proof stays `{A,B,C}`→`{A,B,D}`.

1. **Copy before join.** For every key in the union of inventories of the current list, `coordinate_read` at `QUORUM` yields the winner. The worker applies that winner's stored record onto each entering member. Repeat until one pass finds every winner already durable on each entering member. Entering members are not in the pin during this phase.
2. **Superset.** One `ClusterOp` sets the list to `current ∪ target`, generation + 1, phase `joined`. In-flight client ops pinned to the old generation fail with `placement_generation_changed`. `QUORUM` on a list of 4 is 3. `TWO` stays 2. The pin is those four members, not the five processes.
3. **Retire.** The leaver is drained inside this same plan (not a second `ContainerPlan`). Completion uses FR-003 against `list \ {leaver}` (the target, once the leaver is the only extra member). Keys written onto the leaver during the drain are included, because the scan repeats. A write that never landed on the leaver and already has `TWO` on the target needs no extra copy.
4. **Drop.** One `ClusterOp` sets the list to the target, generation + 1, and clears the plan. `QUORUM` reads do not dial the retired member. Local drop of the retired copy follows the rule above.

`replica_rebalance_cancel` before the superset clears the plan and leaves the list as it was. After the superset, cancel clears the plan and leaves the superset committed. It does not drop a member. The operator later drains to return to RF. That is one plan ending, not a second plan interleaving.

A `SIGKILL` of the leader during copy or retire resumes on the new leader from the applied phase. Acknowledged prefixes stay. The same `op_id` is not stored twice.

Five-process rebalance test: RF 3 list on three of five members, target swaps one host for a learner, `SET` at `TWO` during the move, `QUORUM` `GET` returns that value during and after, and the final describe matches the target.

### Milestone 3 — Five-process live proof

`operational_cluster_five` boots five `NodePlan`s. The suite:

1. Admits the four joiners on the `011` path. Voters stay the three the test names until `SetVoters`. The other two admitted members are data members and Raft learners (`voter` false, present in the roster).
2. Writes Redis at `TWO` on an RF 3 container. Records the replica list.
3. `SetVoters` to the five admitted ids. The call is the existing joint path (`validate_joint_voter_proposal`, learner catch-up, `change_membership`, `SetVoterSet`). The replica list and generation are unchanged by that call.
4. A crash case starts `SetVoters` from 3 to 5 and `SIGKILL`s a voter while the admin call is in flight, then restarts that process. After the cluster answers, the voter set on a survivor is the previous three-id set or the requested five-id set, the size is odd, and the container replica list is the list from step 2. Either outcome passes. The test does not inject a crash inside openraft.
5. Rebalance onto a target that adds a learner and removes one current replica, observe the plan, and `QUORUM`-read after copy, after the superset, and after the drop. Every read returns the latest acknowledged version. The final list is the target of three members.

`028` tests `operational_cluster_raft` and `operational_cluster_data` stay in the quickstart regression set. Their assertions are not weakened so this suite can pass.

### Milestone boundaries

- Milestone 1 is the drain plan, the removal predicate that honors a completed drain, the generation pin, the committed list used by Redis quorum, and the three-process drain test. It includes replica-undrain and `placement_plan_conflict`.
- Milestone 2 is the rebalance plan through copy, superset, in-plan retire, and drop, plus the five-process rebalance test with interleaved writes.
- Milestone 3 is admit-before-vote on five processes, live joint 3→5, `SIGKILL` during that joint change, and the coordinated rebalance/drain/remove read checks. Voter-set unit tests from `028` are run, not rewritten.

A milestone is done only when its process tests pass. Unit tests of predicates, apply, and the generation pin are necessary and are not substitutes.

### Operator surface

All mutations and reads are `POST /v1/admin` `AdminOp` values, cluster-admin, same router as `SetVoters`. Names:

| CLI | `op` | Role |
| --- | --- | --- |
| `replica-set` | `replica_set` | Describe list, generation, RF, and the plan if any. |
| `replica-drain` | `replica_drain` | Start per-container drain. |
| `replica-drain-member` | `replica_drain_member` | Start drain on every container that lists the member, or append nothing. |
| `replica-undrain` | `replica_undrain` | Clear replica drain while the member is still listed. |
| `replica-set-change` | `replica_set_change` | Superset, or drop once drain is `complete`. |
| `rebalance` | `replica_rebalance` | Start rebalance to an explicit target. |
| `rebalance-cancel` | `replica_rebalance_cancel` | Clear the rebalance plan. |
| `rebalance-status` | `replica_drain_status` | Same describe payload as `replica_set` (one status shape). |

`replica_drain_status` is the status op both CLI status commands send. The JSON field for replica progress is `replica_phase` (`copying`, `complete`, `joined`). Member drain remains `AdminOp::Drain` and `"status":"draining"`.

Stable error strings, in the existing admin error envelope and, for the generation pin, in the Redis quorum error text: `replica_drain_required`, `placement_generation_changed`, `placement_plan_conflict`, `replica_undrain_refused`, `op_id_conflict`, `quorum_unsatisfiable`, `quorum_miss`. HTTP mapping is in [`contracts/admin-ops.md`](contracts/admin-ops.md).

## Project Structure

### Documentation (this feature)

```text
specs/029-replica-drain-rebalance/
├── plan.md                 # this file
├── research.md             # Phase 0 decisions
├── data-model.md           # entities, fields, transitions
├── quickstart.md           # process-test and unit commands
├── contracts/
│   ├── admin-ops.md        # CLI and POST /v1/admin
│   ├── replica-commit.md   # Raft metadata and predicates
│   └── byte-copy.md        # frames, quorum pin, resume
├── spec.md
└── tasks.md                # /speckit-tasks — not created here
```

### Source Code (repository root)

```text
crates/controlplane/src/
├── cluster.rs               # ClusterOp placement + plan apply; placements map
├── lib.rs                   # client_write of those ops; SetVoters unchanged in effect
└── membership.rs            # existing joint and replica_drain_required tests stay

crates/placement/src/replica.rs    # propose_replica_set_removal; old propose_replica_set_change stays
crates/placement/src/quorum.rs     # required_acks already correct; callers pass the full pin
crates/replication/src/
├── record.rs                # ReplicationFrame::Inventory
├── coordinator.rs           # GenerationChanged
└── apply.rs                 # unchanged LWW; copies reuse it
crates/storage/src/version_log.rs  # inventory clone for one container
crates/admin-proto/src/ops.rs      # new AdminOp variants
crates/node/src/quorum.rs          # pin the committed list and generation
crates/node/src/admin/             # plan worker start, status, cluster-admin gate
crates/observability/src/catalog.rs
crates/spacestorage/src/           # CLI subcommands calling /v1/admin
crates/spacestoraged/tests/
├── support/cluster.rs             # existing NodePlan list; no new harness
├── operational_cluster_drain.rs   # milestone 1, three processes
└── operational_cluster_five.rs    # milestones 2 and 3, five processes
```

**Structure Decision**: this is the existing single Cargo workspace. The feature edits the control plane, placement, replication, storage, admin protocol, node, observability catalog, and the CLI. It does not add a crate, a Raft implementation, or a process supervisor.

## Complexity Tracking

No constitution violations. This section is intentionally empty.

## Deferred (not in this plan's implementation)

Do not move these to implemented when `029` goes green. Do not check off deferred rows in `docs/milestones/007-complete-product.md` or `docs/milestones/009-full-product.md`.

- Placement anti-affinity, repair streams, hinted handoff, cross-domain source-log apply (`004` / `012`).
- Client idempotency tokens. Tombstone compaction that retains HLC for maximum replica lag. Background anti-entropy beyond the `028` `QUORUM` read repair.
- `GroupId::Namespace` writes. ClickHouse and OpenSearch across processes. Vector and timeseries on the write coordinator. Backup / `CBAK` restore onto a fresh daemon.
- Billing, invoicing, OTLP, durable audit, `/metrics` authentication, one-command multi-daemon orchestration, ControlPlane auto-bootstrap on every membership start.
- Protocol refusals recorded in `028` and `016`. Wiring PostgreSQL, Cassandra, S3, WebDAV, or MongoDB through the coordinator is not a gate for this feature. Redis remains the five-process byte path.
