# Data Model: Replica Drain, Rebalance, and Five-Process Proof

**Feature**: `specs/029-replica-drain-rebalance` | **Date**: 2026-12-13

Raft metadata on `GroupId::Cluster`. Client bytes stay in `VersionLog` / DriveWal on each replica. Identifiers are the member `Uuid` and the catalog container id from `container_id_for(namespace, name)`.

## ContainerPlacement

One row per container that has been written with a durable quorum.

| Field | Type | Rules |
| --- | --- | --- |
| `container_id` | `Uuid` | Primary key. Matches the catalog row. |
| `namespace` | string | Catalog namespace. Admin ops resolve the name before the id. |
| `container` | string | Catalog container name. |
| `quorum_domain` | string | Source domain for HLC and for which members are eligible. |
| `replication_factor` | `u32` | `1` when the initial eligible set has one member. `3` when it has at least three. Unchanged by voter changes and by drain. |
| `generation` | `u64` | `1` on the first commit. Increases by 1 on each committed list change. |
| `replicas` | `BTreeSet<Uuid>` | The pin for `QuorumLevel`. Length equals `replication_factor`, except while a rebalance superset is committed (length RF+entering). |

Relationships: members referenced here are admitted rows already on `ClusterState`. The Raft voter set is a different set. A member may be a replica and a learner, or a replica and a voter.

Validation:

- Every id is an admitted member in `quorum_domain` with a durable storage mode.
- Initial selection sorts eligible `Ready` members by `node_id` and takes `replication_factor` of them.
- A replica in `replica_phase` `copying` or `complete` on this container must not be chosen for another container’s initial list or as a rebalance destination. It stays in this container’s pin until `CommitRemoval`.
- `SetVoters` does not modify this row.

## ContainerPlan

At most one row per `container_id`. Absent means no drain and no rebalance.

### Drain

| Field | Type | Rules |
| --- | --- | --- |
| `kind` | `drain` | |
| `member_id` | `Uuid` | Must be in `ContainerPlacement.replicas` when the plan is created. |
| `replica_phase` | `copying` \| `complete` | `complete` is committed only after a clean FR-003 pass. |
| `keys_total` | `u64` | Advisory count from the last pass. |
| `keys_copied` | `u64` | Advisory. Resume re-scans `VersionLog`, not this counter. |

### Rebalance

| Field | Type | Rules |
| --- | --- | --- |
| `kind` | `rebalance` | |
| `target` | `BTreeSet<Uuid>` | Size equals `replication_factor`. Symmetric difference with the current replica list is exactly one leaver and one entering member. Any other difference is `PlacementUnsatisfiable`. The proof is `{A,B,C}`→`{A,B,D}`. |
| `replica_phase` | `copying` \| `joined` | `copying`: entering members are not in `replicas` yet. `joined`: the superset is committed and the leaver is being retired inside this plan. |
| `leaver` | `Uuid` or absent | Set when `current \ target` is the member being retired. The proof has one leaver. |
| `keys_total` | `u64` | Advisory. |
| `keys_copied` | `u64` | Advisory. |

A `Drain` row and a `Rebalance` row are never both present. An operator start of `replica_drain`, `replica_rebalance`, or `replica_drain_member` while any plan row exists for that container returns `placement_plan_conflict` and writes nothing. A second operator start of the same kind is the same conflict. A same-kind `UpsertPlan` from the copy worker that only advances `replica_phase` or advisory key counts is legal (`copying`→`complete`, `copying`→`joined`).

## Drain completion

For a draining `member_id` and remainder `R = replicas \ {member_id}`:

- Take every durable `VersionLog` row for `container_id` on `member_id`.
- Each of those rows is durable on every member of `R` at the same `op_id` and body, or at an HLC that compares greater in the same domain.
- A pass that finds a missing or older row copies the stored record and does not count as complete.
- A pass that finds nothing to copy commits `replica_phase = complete`.

Keys that are not on the draining replica are not part of this predicate. Tombstones count as rows.

## Copy record

Not a Raft entity. The worker forwards the stored version:

| Field | Source |
| --- | --- |
| `op_id`, HLC, value or tombstone, storage mode, domain, `placement_generation` | The `VersionLog` row or the `QUORUM` read winner. Unchanged. |
| Destination | Entering member, or each member of the post-removal set. |

`apply_record` outcomes stay `Applied`, `Duplicate`, `StaleNoop`, `RejectedConflict`. The worker treats `Duplicate` and `StaleNoop` as the destination already holding a sufficient version. `RejectedConflict` fails the pass; it does not allocate a replacement `op_id`.

## Retired copy

After the removal op commits, the removed member is absent from `replicas`. Its local rows for that container may be deleted only when a read of the committed list shows the same or a greater version. Failed checks leave the local row in place. The delete is local to that process.

## State transitions

### Drain (operator-driven removal)

```text
(no plan) -- replica_drain --> copying
copying -- worker UpsertPlan after a clean FR-003 pass (replica_phase or advisory key counts only) --> complete
copying or complete -- replica_drain (operator start, same kind) --> placement_plan_conflict
copying -- replica_undrain (member still listed) --> (no plan)
complete -- replica_undrain (member still listed) --> (no plan)
complete -- replica_set_change dropping that member --> (no plan), generation + 1, member not in replicas
complete -- replica_undrain after drop --> replica_undrain_refused
copying or complete -- replica_rebalance --> placement_plan_conflict
```

`replica_set_change` that drops a member while phase is `copying` or while no plan exists returns `replica_drain_required`. A superset `replica_set_change` is allowed in any drain phase and bumps `generation`.

### Rebalance

```text
(no plan) -- replica_rebalance --> copying
copying -- worker UpsertPlan (copying→joined; superset committed, generation + 1) --> joined
copying or joined -- replica_rebalance (operator start, same kind) --> placement_plan_conflict
copying -- replica_rebalance_cancel --> (no plan), replicas unchanged
joined -- FR-003 scan finished, phase joined, proposed = target --> CommitRemoval (no plan), replicas = target, generation + 1
joined -- replica_rebalance_cancel --> (no plan), superset stays committed
joined or copying -- replica_drain --> placement_plan_conflict
```

For this feature `target` and the current list must have symmetric difference of exactly one leaver and one entering member; otherwise `PlacementUnsatisfiable`. The proof stays `{A,B,C}`→`{A,B,D}`.

Rebalance `CommitRemoval` is legal while `replica_phase` is `joined`, `proposed` equals `target`, and the FR-003 scan has finished. The completion token is that scan, not a `complete` phase.

Voter changes have no edge into this machine.

### Initial placement

```text
(no ContainerPlacement) -- first durable write --> replicas = first RF eligible ids, generation = 1
```

Two eligible members fail the write with `PlacementUnsatisfiable` and do not write a shorter list.

## Quorum pin

For one client op or one copy pass:

| Input | Rule |
| --- | --- |
| Replica ids | `ContainerPlacement.replicas` at pin time, including a draining member. |
| Generation | `ContainerPlacement.generation` at pin time. |
| Required acks | `QuorumLevel::required_acks(replicas.len())`. |
| Success | Counted durable acks from that id set, and the applied generation is still the pinned generation. |
| Generation moved | `placement_generation_changed`. No success. |
| Second plan | Not a client error. An operator start while any plan row exists returns `placement_plan_conflict`, including a second start of the same kind. A worker phase or key-count upsert is not this error. |

`TWO` on a list of 3 or 4 is 2. `QUORUM` on 3 is 2. `QUORUM` on a superset of 4 is 3. After the drop, the pin length is the replication factor again.

## Raft ops

Applied in order on every node through the existing cluster fold. Payloads are ids, phases, and counts.

| Op | Effect |
| --- | --- |
| `CommitReplicaList` | Insert or replace `ContainerPlacement` when `generation` is 1 (insert) or `current + 1`. Same generation and same set is a no-op. |
| `UpsertPlan` | Insert the single plan when none exists, or apply a same-kind worker update of `replica_phase` or advisory key counts (`copying`→`complete`, `copying`→`joined`). Apply rejects a different `kind`. An operator start while any plan row exists, including a second start of the same kind, is `placement_plan_conflict` and is not appended. |
| `ClearPlan` | Remove the plan. Used by undrain, cancel, and as part of the removal op. |
| `CommitRemoval` | Set `replicas` to the proposed set, `generation + 1`, clear the plan. The leader appends this only after `propose_replica_set_removal` returns `Ok`: standalone drain requires `replica_phase` `complete` for each removed id; rebalance requires phase `joined`, `proposed` equal to `target`, and a finished FR-003 scan. |

The transition from rebalance `copying` to `joined` is a single apply: the superset list, `generation + 1`, and `replica_phase = joined` commit together.

`SetVoterSet` remains the voter op. Its apply function does not touch `placements` or `plans`.

## Observability row

| Series | Labels | Meaning |
| --- | --- | --- |
| `spacestorage_placement_copy_keys_total` | `op` = `drain` \| `rebalance`, `result` = `applied` \| `duplicate` | Keys forwarded by the worker. |

Per-container `keys_total` and `keys_copied` are fields on the admin status payload, not label values.

## What is not a field

- Client key bytes, tombstone payloads, and WAL records on `ClusterOp`.
- Member `status: draining` (`011`). That flag stays on the membership row.
- Anti-affinity keys, repair cursors, idempotency tokens, and a namespace Raft group.
