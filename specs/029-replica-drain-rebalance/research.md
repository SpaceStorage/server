# Research: Replica Drain, Rebalance, and Five-Process Proof

**Feature**: `specs/029-replica-drain-rebalance` | **Date**: 2026-12-13

Clarify session 2026-12-13 locked the product rules. The items below are the code facts and the command names the spec left to planning. None remain open. No Technical Context line stays at NEEDS CLARIFICATION.

## R1. Committed replica list versus the live roster

**Decision**: Quorum pins a per-container replica list stored on `GroupId::Cluster`. The list length is the replication factor (3 when at least three durable members are admitted, 1 on a single member). `pin_replicas` stops treating every admitted member as a replica.

**Rationale**: `crates/node/src/quorum.rs` `pin_replicas` currently pushes every admitted Ready or member-draining roster entry and uses `MembershipView::secret_epoch` as the generation. On the five-process cluster that pin would be five long, so `QUORUM` would be 3 of 5 and the container would silently leave RF 3. CC-003 and FR-014 require quorum against the container list, with extra hosts as learners until rebalance places a replica. A Raft row is metadata (Constitution XII). The first commit is deterministic (sorted `node_id`, first RF eligible members) so two coordinators propose the same set. Generation starts at 1 and increments only when that row changes.

**Alternatives considered**:

- Keep pinning the full roster and teach `QuorumLevel` to ignore members above RF. Rejected: acks from an unpinned sixth host would still be hard to exclude, and the eligible length would still follow process count.
- Store the list only in process memory. Rejected: a restart would re-pin whoever is alive and could drop a member without drain.

## R2. `placement_generation_changed`

**Decision**: Add `QuorumError::GenerationChanged` with `Display` text `placement_generation_changed`. The coordinator re-reads the applied generation before the first attempt and before success. A mismatch fails the op. Already-fsynced replica applies stay.

**Rationale**: `028` FR-017 and this spec’s FR-015 name that code. `QuorumError` in `crates/replication/src/coordinator.rs` has `Unsatisfiable`, `Miss`, `Conflict` (`op_id_conflict`), and `Failed` only. Drain and rebalance are the operations that bump the generation, so the check lands in this feature. Redis already surfaces the `Display` as `ERR quorum {err}`.

**Alternatives considered**:

- Fail the op only inside the admin handler. Rejected: an in-flight Redis `SET` must not mix acks from two generations (US2 scenario 5).
- Roll back fsynced applies when the generation moves. Rejected: `028` keeps a fsynced version and treats a client retry as a newer write.

## R3. Where bytes move

**Decision**: The leader-side worker inventories `VersionLog`, then sends the stored row as the existing `ReplicationFrame::Put` or `Delete` with the same `op_id`, HLC, body, and original `placement_generation`. Destination durability is `StorageEngine::commit_version`. A new `ReplicationFrame::Inventory` variant is the read that lists rows. Client bytes are not fields of `ClusterOp`.

**Rationale**: CC-001 forbids a second consensus path for data. `apply_record` is already the idempotent LWW function, and `commit_version` already `sync_all`s on `spawn_blocking`. `VersionLog` has no list API today (`get` by container and key only), so the worker cannot discover keys through `ReplicationFrame::Read` alone. Inventory is a read on the same frame enum. `same_body` compares `placement_generation`, so a copy that minted a new generation or a new `op_id` would be `op_id_conflict` or a second logical version (FR-009).

**Alternatives considered**:

- Put key payloads in the Raft log and let followers apply them. Rejected: CC-001.
- Run `plan_replicas` and `fanout_write` as the copy engine. Rejected: `fanout_write` is the path `028` removed from handlers, and `plan_replicas` pulls anti-affinity into this milestone.
- Tick a new HLC for each copied key. Rejected: that creates a second version for one client write.

## R4. Drain completion and the old predicate

**Decision**: Leave `propose_replica_set_change` as the undrained refusal. Add `propose_replica_set_removal(current, proposed, completed)` which returns `Ok` when every removed id is in `completed`. Production removal calls the new function. The `028` unit test keeps calling the old function.

**Rationale**: SC-005 says the `028` SC-003 predicates pass without a change to their assertions. `replica_set_drop_returns_replica_drain_required` expects `replica_drain_required` from `propose_replica_set_change`. Completion means every durable key on the draining replica is durable on each member that remains after the drop (FR-003), which is stronger than a quorum of the remainder. The scan repeats so writes that land on the draining replica during the copy are included. The member stays in the pinned list until the removal `ClusterOp` commits (FR-002).

**Alternatives considered**:

- Change `propose_replica_set_change` to accept a completion flag. Rejected: the existing test would have to pass a new argument or would start allowing drops.
- Treat “quorum of the remainder holds the key” as completion. Rejected: the spec says each remaining replica.

## R5. Rebalance shape

**Decision**: One operator call stores a `Rebalance` plan. Order: copy the `QUORUM` winner of each key onto entering members while they are outside the list; commit the superset; drain the leaver inside that same plan; commit the target and clear the plan. Cancel before the superset leaves the list unchanged. Cancel after the superset clears the plan and leaves the larger list committed.

**Rationale**: US2 requires the new host to hold the latest acknowledged versions before it joins the committed list, and requires retirement only after the target can serve `QUORUM`. A superset is already legal under `028`. On a 4-member list, `QUORUM` is 3 and `TWO` is 2, so the window does not lower quorum. The leaver’s drain uses FR-003 against the post-removal set, which forces keys that reached the leaver onto every target member before the drop. A write that reached `TWO` on the target and never touched the leaver is already readable at `QUORUM` of the target.

**Alternatives considered**:

- One `ClusterOp` that swaps C for D. Rejected: D would join before the copy finishes, or C would leave before the target could serve `QUORUM`.
- A second `Drain` plan for the leaver. Rejected: FR-020 forbids two plans on one container. The retire phase is a field of the rebalance plan.
- Refuse cancel after the superset. Rejected: the spec says the operator can cancel the blocking plan. Dropping D on cancel would remove a member without drain.

## R6. One plan, undrain, member drain

**Decision**: An operator start of `replica_drain`, `replica_rebalance`, or `replica_drain_member` while any plan row exists for that container is `placement_plan_conflict` and appends nothing, including a second start of the same kind. A same-kind `UpsertPlan` from the copy worker that only advances `replica_phase` or advisory key counts is legal (`copying`→`complete`, `copying`→`joined`). `replica_undrain` clears a drain plan only while that member is still in the committed list; otherwise `replica_undrain_refused`. `AdminOp::Drain` / `Undrain` stay the `011` member operations. Replica status uses `replica_phase`. Host-scoped `replica_drain_member` starts one drain per container or appends none.

**Rationale**: The clarify session kept the two drains separate, allowed replica undrain only before removal commits, and required a named conflict with no interleaving. The worker upsert advances the one plan row. It is not a second operator start. Sharing `AdminOp::Drain` would merge the operator concepts the spec forbids. All-or-nothing host drain avoids a partial set of plans when one container is busy.

**Alternatives considered**:

- Interleave by key range. Rejected: the spec forbids two plans on one container.
- Treat a same-kind worker phase upsert as `placement_plan_conflict`. Rejected: `copying`→`complete` and `copying`→`joined` update the one plan row.
- Allow undrain after drop by re-inserting the member. Rejected: re-add is a superset replica-set change.

## R7. Resume, retirement, and the worker

**Decision**: The Raft leader runs one task per active plan. Leadership change scans applied plans and resumes. Resume repeats the inventory and relies on `op_id` idempotence. After removal commits, the retired member may drop its local rows for that container only when a read shows the new list holds the version. That drop is not a replicated delete.

**Rationale**: FR-009 requires crash resume without a second logical version and without losing an acknowledged prefix. FR-017 forbids deleting the only durable copy. A replicated `DEL` would remove the key from the surviving replicas. Quorum exclusion is the list commit; local cleanup can lag.

**Alternatives considered**:

- Every replica runs the worker. Rejected: duplicate dials are safe but the plan state machine should have one writer of phase transitions.
- Block removal until the retired process deletes its bytes. Rejected: a dead process would stall the list commit. The pin changes at commit time.

## R8. Five-process proof and voter change

**Decision**: New tests `operational_cluster_drain` (three `NodePlan`s) and `operational_cluster_five` (five). Both use `crates/spacestoraged/tests/support/cluster.rs`. Live 3→5 is `AdminOp::SetVoters` on the existing `change_membership` path. `SIGKILL` during that admin call must leave either the old odd set or the new odd set, and must leave the replica list unchanged. Default voters stay 3 until that call.

**Rationale**: The harness already documents that node count is the plan-list length. `voter_op` already adds learners and calls `change_membership`. The joint overlap unit test already exists. The process proof is the crash and the unchanged replica list. In-process `PeerRaftRegistry` is not acceptance.

**Alternatives considered**:

- A new supervisor binary that boots five daemons. Rejected: Principle III and the spec’s non-goal on one-command orchestration.
- Require the kill to land inside a specific openraft callback. Rejected: `028` acceptance is process `SIGKILL`. Either committed configuration is the `028` FR-009 recovery rule.

## R9. Operator names

**Decision**: `POST /v1/admin` ops `replica_set`, `replica_drain`, `replica_drain_member`, `replica_undrain`, `replica_set_change`, `replica_rebalance`, `replica_rebalance_cancel`, `replica_drain_status`. CLI commands use the same words with hyphens (`replica-drain`, `rebalance`, …). Status for both drain and rebalance is `replica_drain_status`.

**Rationale**: The spec defers command names to this plan. One admin route already carries `AdminOp`. A second HTTP surface would be a second control plane. `replica_drain_status` is one payload so operators see `replica_phase` per container without reading member `status`.

**Alternatives considered**:

- Overload `Drain` with a container field. Rejected: R6.
- New routes under `/v1/placement`. Rejected: CLI and tests already speak `/v1/admin`.

## R10. Metrics and scope of the byte path

**Decision**: Add `spacestorage_placement_copy_keys_total{op,result}` only. Redis is the only protocol in the process tests. No new conf key. No edits to milestone ledgers `007` or `009`.

**Rationale**: CC-006 allows progress counters and forbids locking `/metrics`. A series per container would be unbounded. CC-007 makes Redis the five-process gate. Other catalog handlers still do not call `coordinate_write`; putting them on the coordinator is outside this spec.

**Alternatives considered**:

- A per-container gauge. Rejected: cardinality, and the admin status payload already reports `keys_total` / `keys_copied`.
- A thin Cassandra assertion in the five-process test. Rejected: the spec makes a second protocol optional and this plan does not take it on.
