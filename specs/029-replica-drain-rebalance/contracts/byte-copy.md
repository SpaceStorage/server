# Contract: Byte copy and quorum during drain and rebalance

**Feature**: `specs/029-replica-drain-rebalance` | **Date**: 2026-12-13

Leaderless replication, same coordinator and dial path as Redis quorum in `028`. The worker runs on the Raft leader. Followers apply metadata only. A new leader resumes from the applied plan phase.

## Frames

Existing variants stay. Copies use `Put` and `Delete` with the stored fields:

- `op_id`, `hlc`, `value` or tombstone, `storage_mode`, `domain`
- `placement_generation` copied from the stored row, not rewritten to the current generation
- `container_id`, `key`

No call to `DomainClock::tick` on the copy path. No new `op_id`.

`ReplicationFrame::Inventory` is a read:

| Request | `container_id`, `domain`, `placement_generation` |
| Response | The replica’s current `VersionLog` rows for that container, each with the fields a `Put` or `Delete` needs |

The replica clones those rows under the version-log lock and releases the lock before it answers. Inventory does not fsync. If the applied generation no longer matches the request, the replica returns `placement_generation_changed` and the worker restarts the pass against the new pin.

`ReplicationFrame::Read` stays the per-key read used by `coordinate_read`.

## Apply and durability

Destination handling is `apply_record` then, on `Applied`, `StorageEngine::commit_version`. That function fsyncs every open local drive and the version log on the blocking pool (`spawn_blocking`). `Duplicate` and `StaleNoop` do not append. `RejectedConflict` is `op_id_conflict` and fails the pass.

The worker does not hold the catalog lock while it dials. Local apply of a copy uses the same node function as a normal replication frame, including the local short-circuit with no TCP hop to self.

Dial timeout and the single retry with the same frame are the coordinator’s existing values. One replica counts once.

## What is copied

**Drain.** Inventory the draining member. For each row, `Put` or `Delete` that same record to every member of `replicas \ {draining}`. Repeat until a full pass applies nothing. Then commit `replica_phase` `complete`.

**Rebalance copy (phase `copying`).** Union the inventories of the current `replicas`. For each key, `coordinate_read` at `QUORUM` on that pin. Apply the winner’s stored record onto each entering member (members in `target` that are not yet in `replicas`). Repeat until every winner is durable on every entering member. Entering members are not in the pin during this phase.

**Rebalance retire (phase `joined`).** Same scan as drain for the leaver, against the post-removal set (the operator target). Then `CommitRemoval`.

A `QUORUM` read during either phase uses the committed pin at read time and returns the greatest version among a majority, or fails with `quorum_miss` / `quorum_unsatisfiable`. It does not return a single stale reply as success. Read repair stays the `028` repair: resend the observed winner’s `op_id` and HLC, no new tick. Repair targets are the committed pin, which includes the draining member until removal and excludes a member after removal.

## Quorum errors

`Display` text, unchanged for the existing variants:

| Variant | Text |
| --- | --- |
| `Unsatisfiable` | `quorum_unsatisfiable required={n} eligible={n}` |
| `Miss` | `quorum_miss required={n} durable_acks={n} attempts={n}` |
| `Conflict` | `op_id_conflict` |
| `GenerationChanged` | `placement_generation_changed` |

Redis keeps prefixing `ERR quorum `. Required counts use the pinned list length. A down replica is a miss, not a shorter list. `TWO` with one live replica fails. Drain does not switch the container to `ONE`.

## Resume

On leader start, each plan in `copying` or `joined` has at most one local task. Phase `complete` has no copier; it waits for the operator’s `replica_set_change`. The task re-reads the applied phase between keys and exits when the phase is `complete` or the plan is gone. `ClearPlan` makes the task exit. A repeated `Put` of an already durable `op_id` is `Duplicate`.

`SIGKILL` during copy leaves the last fsynced prefix readable at `QUORUM` of the pin that acknowledged it. Resume does not delete that prefix.

## Local drop after removal

After `CommitRemoval` is in the applied log, the removed member may delete a local version only if a read against the new pin shows that version or a greater one. The delete does not emit `ReplicationFrame::Delete`. A failed read leaves the local row. Membership in the pin ends at `CommitRemoval`, whether or not the local drop has run.

## Out of this contract

Anti-affinity selection, hinted handoff, cross-domain source-log apply, tombstone compaction, client idempotency tokens, and a second protocol’s quorum hook. `fanout_write` is not used.
