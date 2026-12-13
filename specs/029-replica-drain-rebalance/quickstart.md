# Quickstart: Replica Drain, Rebalance, and Five-Process Proof

**Feature**: `specs/029-replica-drain-rebalance` | **Date**: 2026-12-13

Validation guide for the process proofs and the predicate units. Implementation steps belong in `tasks.md`. Contracts: [`contracts/admin-ops.md`](contracts/admin-ops.md), [`contracts/replica-commit.md`](contracts/replica-commit.md), [`contracts/byte-copy.md`](contracts/byte-copy.md). Fields and phases: [`data-model.md`](data-model.md).

## Prerequisites

- Workspace root is this `server/` directory.
- `cargo test -p spacestoraged` builds `spacestoraged` and the tests use `CARGO_BIN_EXE_spacestoraged`.
- Unix: the proofs `SIGKILL` child processes, same as `operational_cluster_data`.
- No new configuration key. The node config is the one `support/cluster.rs` already writes (starter namespace `demo`, distinct data directories and ports).
- Redis namespace `demo`, container `redis`, unless a node config overrides the handler defaults. Admin calls resolve that pair with `container_id_for`.

In-process labs (`PeerRaftRegistry`, `ClusterLab`) do not count as a pass.

## Unit predicates

From the workspace root:

```bash
cargo test -p spacestorage-controlplane --lib replica_set_drop_returns_replica_drain_required
cargo test -p spacestorage-controlplane --lib set_voters_odd_sizes_and_rejections
cargo test -p spacestorage-controlplane --lib joint_three_to_five_requires_overlap
cargo test -p spacestorage-placement --lib replica_set_superset_ok_and_drop_requires_drain
```

Expected:

- Those four tests pass with their current assertions. An undrained drop is still the string `replica_drain_required`. Odd sizes 1, 3, and 5 are accepted. Even size 4 and a disjoint 3-to-5 proposal are rejected.
- New unit coverage added with the feature (removal allowed only when the removed id is in the completed-drain set, `placement_plan_conflict` when both kinds are proposed, `SetVoterSet` leaves a placement row unchanged, `GenerationChanged` displays `placement_generation_changed`) passes beside them. The old tests are not edited to make the new ones pass.

## Milestone 1 — three processes

```bash
cargo test -p spacestoraged --test operational_cluster_drain
```

Expected:

- The harness spawns three `spacestoraged` processes.
- `SET` at the product write level `TWO` stores a value.
- A replica-set change that drops a member before drain returns `replica_drain_required`, and the committed list is unchanged.
- After `replica_drain` reaches `replica_phase` `complete`, the drop commits. The status `replicas` no longer contain that member. `generation` has increased.
- `GET` with consistency `quorum` on a survivor returns the pre-drain value.
- A superset change during drain is accepted.
- `replica_undrain` before the drop clears `plan`. The same call after the drop is `replica_undrain_refused`.

## Milestones 2 and 3 — five processes

```bash
cargo test -p spacestoraged --test operational_cluster_five
```

Expected:

- The harness spawns five processes with five data directories and port sets. Boot uses the existing `NodePlan` list.
- Two admitted members stay non-voters while three ids are the voter set.
- The container’s committed `replicas` has length 3. The other admitted members are not in that list until rebalance.
- `set_voters` of the five admitted ids commits. The container `replicas` and `generation` are the same as before that call.
- `SIGKILL` of a voter during an in-flight 3→5 `set_voters`, then restart: the survivor’s voter set is the previous three ids or the requested five ids, the size is odd, and the container replica list is still the pre-change list.
- Rebalance to a target that swaps one replica for a learner: status shows `kind` `rebalance` and phase `copying` while the new member is not yet listed; later the committed `replicas` equal the target.
- `SET` at `TWO` during the move is visible to `GET` consistency `quorum` during and after the move, at a version at least that write.
- A second plan op on that container while the first is active returns `placement_plan_conflict`.
- After the drop, a `QUORUM` read does not require the retired process. The retired id is absent from `replicas`.

## Regression

```bash
cargo test -p spacestoraged --test operational_cluster_raft --test operational_cluster_data
cargo test -p spacestorage-conformance
```

Expected: the three-process namespace kill test and the Redis quorum kill test from `028` still pass. The conformance package remains the merge gate. This feature does not add a Cargo feature flag and does not mark `docs/milestones/009-full-product.md` deferred rows done.

## Operator check on a live node

Against the leader’s admin endpoint, with `SPACESTORAGE_TOKEN` set:

```bash
spacestorage replica-set --endpoint "$ENDPOINT" --namespace demo --container redis
spacestorage replica-drain --endpoint "$ENDPOINT" --namespace demo --container redis --node-id "$NODE"
spacestorage replica-drain-status --endpoint "$ENDPOINT" --namespace demo --container redis
```

Expected: status JSON uses `replica_phase` and `replicas`. It does not report member drain’s `"status":"draining"`. A non-leader submit of a mutation may return `catalog_replicate_failed`; retry on the leader. A down endpoint exits non-zero.

`/metrics` on the admin listener stays readable without a credential and may include `spacestorage_placement_copy_keys_total`.
