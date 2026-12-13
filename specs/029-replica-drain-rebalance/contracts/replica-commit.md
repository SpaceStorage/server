# Contract: Replica-list commit on the cluster log

**Feature**: `specs/029-replica-drain-rebalance` | **Date**: 2026-12-13

Metadata only. These ops are `ClusterOp` variants applied by the existing `ClusterState::apply` fold on `GroupId::Cluster`. Followers that already fold the cluster log see the same `placements` and `plans` maps. A crash recovers to the last committed op. There is no mixed plan.

Client key bytes, values, and tombstone payloads are not fields of these ops. Counts and UUIDs are.

## Records

Shapes and transitions are in [`../data-model.md`](../data-model.md). This file is the commit predicate.

### `CommitReplicaList`

Accepted when:

- the container id matches a catalog id the leader resolved, and
- `generation` is 1 and no row exists, or `generation` is `current + 1`, and
- every replica id is an admitted durable member of `quorum_domain`, and
- on an initial commit, the set is the sorted eligible prefix of length `replication_factor`.

A repeat of the current generation and the same set applies as a no-op. Any other generation is rejected before append. The caller then fails the client op with `placement_generation_changed` if the pin it holds is stale.

Initial replication factor: 1 when one eligible member exists; 3 when three or more exist. The eligible set is admitted, `Ready`, in the domain, and durable. A replica in `replica_phase` `copying` or `complete` on a container must not be chosen for another container’s initial list or as a rebalance destination. It stays in this container’s pin until `CommitRemoval`. Two eligible members reject with `PlacementUnsatisfiable` and append nothing.

### `UpsertPlan`

The container must already have a placement.

**Operator start.** `replica_drain`, `replica_rebalance`, and `replica_drain_member`, while any plan row exists for that container, are `placement_plan_conflict` and append nothing. A second operator start of the same kind is the same conflict. A different `kind` is the same conflict. Apply rejects an `UpsertPlan` whose `kind` differs from the row already present. A same-kind duplicate operator start is refused before append; apply does not add a second conflict check for that start.

**Worker upsert.** A same-kind `UpsertPlan` from the copy worker that only advances `replica_phase` or advisory key counts is legal (`copying`→`complete`, `copying`→`joined`). That upsert is not `placement_plan_conflict`. Apply accepts it.

`Drain.member_id` is a member of `replicas` at append time. `Rebalance.target` has length `replication_factor`. Each target id is an admitted durable member of the source `quorum_domain`. For this feature the symmetric difference of the current replica list and `target` is exactly one leaver and one entering member; otherwise `PlacementUnsatisfiable` and nothing is appended. The proof is `{A,B,C}`→`{A,B,D}`. A replica in `replica_phase` `copying` or `complete` on another container is not a legal target id. It stays in that container’s pin until `CommitRemoval`.

Drain `copying`→`complete` is the worker upsert above. The move from `copying` to `joined` is that same legal worker path: one `ClusterOp` that also writes the superset `CommitReplicaList` fields. `replicas` become the previous list plus the entering members, `generation` increases by 1, and `replica_phase` becomes `joined`. A crash cannot commit the superset while leaving the phase at `copying`, or the phase at `joined` without the superset.

### `CommitRemoval`

Accepted when `propose_replica_set_removal` returns `Ok`.

- Standalone drain: every id in `current \ proposed` has drain `replica_phase` `complete` for this container.
- Rebalance in-plan retire: `CommitRemoval` is legal while `replica_phase` is `joined`, `proposed` equals `target`, and the FR-003 scan for the leaver has finished. The completion token is that scan, not a `complete` phase.

A superset does not use this op; it uses `CommitReplicaList`.

Apply sets `replicas` to `proposed`, increments `generation`, and removes the plan.

`propose_replica_set_change` is not this predicate. It still returns `replica_drain_required` for every non-superset, with no completion argument. Existing unit tests call that function and keep expecting that error.

### `ClearPlan`

Removes `plans[container_id]`. Does not change `replicas` or `generation`.

Legal callers:

- `replica_undrain` while `member_id` is still in `replicas`
- `replica_rebalance_cancel` in phase `copying` or `joined`

Undrain when `member_id` is absent from `replicas` does not append. The admin result is `replica_undrain_refused`.

## Voter ops

`SetVoterSet` and `validate_joint_voter_proposal` are unchanged. Apply of `SetVoterSet` must leave `placements` and `plans` byte-equal. Admit still inserts a non-voter member. The five-process proof’s default voter set is three until an admin `set_voters` of five admitted ids.

A crash while `change_membership` is in flight recovers to the previous voter set or the requested voter set. Both are odd. The replica list is whichever `CommitReplicaList` / `CommitRemoval` last committed, which a voter crash does not write.

## Generation pin seen by clients

Every Redis quorum op copies `generation` into its frame at the start. The coordinator’s success path reads the applied generation again. Inequality is `placement_generation_changed` for that op only. The next op pins the new generation.

One client op does not add acks from the new list to acks from the old list.

## Superset window

While a rebalance plan is `joined` and the leaver is still listed:

- pinned length is `replication_factor + entering` (4 in the proof)
- write level `TWO` still requires 2 durable acks
- read level `QUORUM` requires `len/2+1` (3 of 4)
- the entering members are in the pin
- the leaver is in the pin until `CommitRemoval`

After `CommitRemoval`, pinned length equals `replication_factor` and the leaver’s id is not a legal ack.
