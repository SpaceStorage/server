# Contract: Admin replica operations

**Feature**: `specs/029-replica-drain-rebalance` | **Date**: 2026-12-13

Cluster-admin calls on the existing admin listener. Body is one `AdminOp` JSON object, `POST /v1/admin`, the same entry as `set_voters` and `drain`. Authorization is the existing cluster-admin gate (`Authorization: Bearer` of the node admin token, or a cluster-admin session). A namespace-scoped session receives the existing forbidden response and no placement payload.

Member drain stays a different op.

| Op | Meaning |
| --- | --- |
| `drain` / `undrain` | `011` member drain. Response field `status` = `draining` or the undrain result. No `container`. |
| `replica_drain` and the other ops in this file | One container’s replica list and byte copy. Response field `replica_phase`. |

## Identify the container

Ops that name a container take:

```json
{ "namespace": "demo", "container": "redis" }
```

The node resolves the catalog id with `container_id_for`. Unknown namespace or container is HTTP 404, code `not_found`, empty placement details. The Redis process tests use the handler’s configured namespace and default container (`demo` / `redis` unless that node’s config overrides them).

`node_id` and target ids are member UUIDs from the admitted roster, not node names.

## `replica_set` and `replica_drain_status`

Both return HTTP 200 and the same object. `replica_drain_status` is what `replica-drain-status` and `rebalance-status` send.

```json
{
  "namespace": "demo",
  "container": "redis",
  "container_id": "uuid",
  "quorum_domain": "default",
  "replication_factor": 3,
  "generation": 1,
  "replicas": ["uuid-a", "uuid-b", "uuid-c"],
  "plan": null
}
```

`plan` is `null` or one of:

```json
{
  "kind": "drain",
  "member_id": "uuid",
  "replica_phase": "copying",
  "keys_total": 10,
  "keys_copied": 4
}
```

```json
{
  "kind": "rebalance",
  "target": ["uuid-a", "uuid-b", "uuid-d"],
  "replica_phase": "copying",
  "leaver": "uuid-c",
  "keys_total": 10,
  "keys_copied": 4
}
```

`replica_phase` for rebalance is `copying` or `joined`. `leaver` is present once the plan has chosen the member that will leave. This object does not include a member-drain `status` field.

## `replica_drain`

```json
{
  "op": "replica_drain",
  "namespace": "demo",
  "container": "redis",
  "node_id": "uuid"
}
```

HTTP 200 with the status object, `plan.kind` = `drain`, `replica_phase` = `copying`. The member must already be in `replicas`. If any plan row already exists for that container, HTTP 409 `placement_plan_conflict` and nothing is appended. A second `replica_drain` is that same conflict. The copy worker’s later same-kind phase upsert is not this response.

## `replica_drain_member`

```json
{ "op": "replica_drain_member", "node_id": "uuid" }
```

HTTP 200:

```json
{ "node_id": "uuid", "containers": [ /* status objects, one per started drain */ ] }
```

If any container that lists the member already has a plan of either kind, including an existing drain, HTTP 409 `placement_plan_conflict` and no plan is written.

## `replica_undrain`

```json
{
  "op": "replica_undrain",
  "namespace": "demo",
  "container": "redis",
  "node_id": "uuid"
}
```

HTTP 200 and `plan` `null` when the member is still in `replicas`. If the member was not draining, the call is still 200 and the list is unchanged. If the member is not in `replicas`, HTTP 409 `replica_undrain_refused`.

## `replica_set_change`

```json
{
  "op": "replica_set_change",
  "namespace": "demo",
  "container": "redis",
  "replicas": ["uuid-a", "uuid-b"]
}
```

HTTP 200 with the new status object when the proposed set is a superset, or when every removed member has `replica_phase` `complete` for this container. Success bumps `generation` by 1 and, on a drop, clears the plan.

HTTP 409 `replica_drain_required` when a removed member lacks a completed drain. The list and generation are unchanged.

## `replica_rebalance`

```json
{
  "op": "replica_rebalance",
  "namespace": "demo",
  "container": "redis",
  "target": ["uuid-a", "uuid-b", "uuid-d"]
}
```

HTTP 200, `plan.kind` = `rebalance`, `replica_phase` = `copying`, when no plan row exists for that container. `target.len()` must equal `replication_factor`. Each id is an admitted durable member of the container’s `quorum_domain`, and none is in `replica_phase` `copying` or `complete` on another container. For this feature the symmetric difference of the current list and `target` must be exactly one leaver and one entering member; otherwise HTTP 400 `PlacementUnsatisfiable` and nothing is appended. The proof stays `{A,B,C}`→`{A,B,D}`. If any plan row already exists, HTTP 409 `placement_plan_conflict` and nothing is appended, including a second `replica_rebalance`. The copy worker’s later same-kind phase upsert is not that 409. The list does not change in this response.

The leader then copies, commits the superset (`replica_phase` `joined`, `generation` increased), retires the leaver, and commits the target (`plan` `null`, `replicas` = `target`). Clients observe those commits by polling `replica_drain_status`.

## `replica_rebalance_cancel`

```json
{
  "op": "replica_rebalance_cancel",
  "namespace": "demo",
  "container": "redis"
}
```

HTTP 200. If `replica_phase` is `copying`, `plan` becomes `null` and `replicas` stay as they were. If `replica_phase` is `joined`, `plan` becomes `null` and the superset stays. There is no drop on cancel.

## Errors

Envelope matches the existing admin error body: `code`, `message`, `details`. `code` and `message` are the stable string. `details` carries `container_id` and, for a conflict, `active_plan` (`drain` or `rebalance`).

| HTTP | `code` | When |
| --- | --- | --- |
| 409 | `replica_drain_required` | Drop or replace without a completed drain. |
| 409 | `placement_plan_conflict` | Operator start of `replica_drain`, `replica_rebalance`, or `replica_drain_member` while any plan row exists for that container: the other kind, or a second operator start of the same kind. A copy-worker `UpsertPlan` that only advances `replica_phase` or advisory key counts is not HTTP 409. |
| 409 | `replica_undrain_refused` | Undrain of a member that is not in the committed list. |
| 400 | `PlacementUnsatisfiable` | Target size is not the replication factor, the symmetric difference of the current list and `target` is not exactly one leaver and one entering member, an id is not an eligible member (including a replica in `replica_phase` `copying` or `complete` on another container), or a two-member cluster cannot take the default RF 3. The rebalance proof stays `{A,B,C}`→`{A,B,D}`. |
| 404 | `not_found` | Namespace or container is unknown. |
| 503 | `catalog_replicate_failed` | This node cannot submit the metadata op (existing non-leader failure). |
| 403 | existing forbidden code | Caller is not cluster-admin. |

Redis writes do not return `placement_plan_conflict`. They return the quorum strings in [`byte-copy.md`](byte-copy.md).

## CLI

The `spacestorage` binary sends these ops to `--endpoint` (default `http://127.0.0.1:8080`) with `SPACESTORAGE_TOKEN`, the same client pattern as `controllers` / `membership`. Exit 0 prints the JSON body. A refused HTTP status or a connection failure exits non-zero.

| Command | Op |
| --- | --- |
| `replica-set` | `replica_set` |
| `replica-drain` | `replica_drain` |
| `replica-drain-member` | `replica_drain_member` |
| `replica-undrain` | `replica_undrain` |
| `replica-drain-status` | `replica_drain_status` |
| `replica-set-change` | `replica_set_change` |
| `rebalance` | `replica_rebalance` |
| `rebalance-cancel` | `replica_rebalance_cancel` |
| `rebalance-status` | `replica_drain_status` |

Flags: `--endpoint`, `--namespace`, `--container`, `--node-id`, `--target` (comma-separated UUIDs on `rebalance` and `replica-set-change`). `replica-drain-member` takes `--node-id` only.

`drain` / `undrain` as member operations are unchanged if a CLI already exposes them. These commands do not call those ops.
