# Contract: Placement, quorum, and leadership fences

**Feature**: `031-cluster-safety-limits` | **Satisfies**: FR-001–FR-005, INV-001–INV-003, SC-001–SC-003

## Error names (stable `Display` / wire)

| Name | When | Consumer surfaces |
| --- | --- | --- |
| `placement_generation_changed` | Applied generation ≠ pinned generation on commit/read, or stale generation on replication apply | `CommitError`, Redis/S3/Mongo protocol mapping (`030` contracts), replication ack JSON |
| `quorum_miss` | `durable_acks < required` after attempts; `required` from full `pinned_in_domain` | Commit handlers, Redis `write_quorum_error`, S3 `X-SpaceStorage-*` headers |
| `quorum_unsatisfiable` | `required > eligible_durable` or `required > pinned_in_domain` before dial | Same as `030` `CommitError::QuorumUnsatisfiable` |
| `not_leader` | Metadata / cluster op on non-leader | Admin HTTP 409 + JSON `{ "code": "not_leader" }` |

## Coordinator contract

1. **Pin** once per operation: `pinned_in_domain`, `generation`, `required_acks` from `ReplicaView`.
2. **Dial** only eligible live replicas; count acks toward `required_acks`.
3. **Never** recompute `required_acks` as `level.required_acks(live)` when `live < pinned_in_domain` (INV-003).
4. **Re-read** generation before dial and before success return (`coordinate_write_pinned`).

## Apply contract

Before `apply_record` with catalog update:

```text
if record.placement_generation < applied_generation(container):
    return conflict("placement_generation_changed")
```

## Leadership contract

- `GET /v1/cluster/leadership` reflects openraft **at request time**.
- `POST` paths that append `ClusterOp` check `is_leader()`; followers return `not_leader`.

## Regression tests (process)

| ID | Test name (planned) | Profile |
| --- | --- | --- |
| INV-003 / SC-001 | `pinned_quorum_all_level_fails_when_one_pin_killed` | lab + `commit_path_production`; RF3; write `ALL`; SIGKILL one pin |
| INV-003 supplement | `pinned_quorum_two_succeeds_with_denominator_three` | same cluster; write `TWO`; two acks |
| INV-001 / SC-002 | `stale_generation_apply_and_inflight_fence` | generation bump mid-commit |
| INV-002 / SC-003 | `leadership_matches_raft_after_leader_sigkill` | `production_profile` optional; admin leadership GET |