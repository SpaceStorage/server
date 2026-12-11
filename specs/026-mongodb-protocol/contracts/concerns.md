# Contract: write concern, read concern, timeout

**Feature**: `026-mongodb-protocol` | FR-MDB-040 … FR-MDB-045

The product fields are `QueryOptions.quorum_write` and `QueryOptions.quorum_read` (`crates/query/src/options.rs`). Built-in defaults are write `TWO` and read `ONE`. The live replica count is the count in the container's `quorum_domain`. This protocol does not count replicas itself and does not open a replica-set connection.

## Write concern `w`

| Client | `quorum_write` | Ack count |
| --- | --- | --- |
| omitted | `TWO`, then clamp | 2, clamped down to the live count |
| `w: 1` or `w: "1"` | `ONE` | 1 |
| `w: 2` | `TWO` | 2 |
| `w: "majority"` | `QUORUM` | majority of the live set, at least 1 |
| `w: "all"` or a number equal to the live count | `ALL` | every live replica |

An **explicit** `w` (including explicit `majority` and `all`) whose ack count is greater than the live count is `quorum_unsatisfiable:<w>` (code 100) and nothing is written.

An **omitted** `w` that would need more replicas than are live is clamped to the live count. The success reply includes:

```text
"writeConcern": { "w": <effective number>, "wtimeout": 0, "provenance": "clientSupplied" | "customDefault" }
```

When clamping happened, `writeConcern.w` is the effective number and the reply also contains `writeConcern.clamped: true`. That is the report FR-MDB-041 requires. `provenance` is `customDefault` for an omitted `w` and `clientSupplied` for an explicit `w`.

`w: 0` and the OP_MSG `moreToCome` flag are `not_supported:w0` / `not_supported:moreToCome`. The product does not acknowledge a persistent write before the durability hook.

Other `w` strings (`"tag"`, a replica-set tag) are `not_supported:<w>`.

## `j`

| Client | Wait |
| --- | --- |
| `j` omitted or `j: false` | The write still runs the durable hook for persistent and hybrid containers, because that is what `ContainerCatalog::put` already does. The reply does not claim `j: true`. |
| `j: true` | Success only after `durable_put` or the durable-delete hook returns `Ok`. |
| `j: true` on `StorageModeChoice::Memory` | `quorum_unsatisfiable:j` before the write. There is no durability ack to wait for. |

`j: true` does not add a second fsync. It is the existing hook.

## Read concern

| Client | `quorum_read` |
| --- | --- |
| omitted or `local` | `ONE` |
| `majority` | `QUORUM` |
| `linearizable`, `snapshot`, `available` | `not_supported:<name>` before the scan. `available` is refused so a driver does not treat this process as a replica-set secondary. |

## Timeout

| Client | Deadline |
| --- | --- |
| `maxTimeMS` present | That many milliseconds, from the start of the command. |
| omitted | `QueryOptions.timeout`, built-in 30 seconds. |

Expiry is code 50, `errmsg` `max_time_ms_expired`. A timed-out write that already durable-acked stays durable; the reply is still the timeout error, and `bulkWrite` reports that operation as the error. The handler does not return `ok: 1` for a command that exceeded the deadline.
