# Contract: Distribution and Snapshots

Normative for FR-093, FR-110–FR-113, SC-011/SC-012. Distribution is the L1 capability layer over `003`; quorum/placement/ordering semantics are owned by `004`/`008`/`012` and are **not** redefined here. Snapshots reuse the `013` mechanics.

## 1. Sharding (FR-110)

| Field | Values | Notes |
|-------|--------|-------|
| `shard_number` | u32 | `auto` computes; `custom` uses shard keys |
| `sharding_method` | `auto \| custom` | |
| `shard_key` | per point | for `custom`; absent key routes by the documented default (consistently) |

- Points are distributed across shards; a search fans out and merges to a correct global top-k.
- A search with `shard_key` targets the corresponding shard.
- Routing composes `004` placement; no parallel placement model (`003` FR-113).

## 2. Replication and consistency (FR-111)

| Field | Values | Notes |
|-------|--------|-------|
| `replication_factor` | u32 | L1 replication |
| `write_consistency` | the vector-facing write-ordering knob; `strong` maps to the `013` durable ack | |
| `read_consistency` | `majority \| quorum \| all` | `all` + one replica down → the read **fails** per the declared consistency, no silent stale result (US7.4) |
| `quorum_domain` | from `008`/`012` | not redefined |

Write `TWO`/`QUORUM` counts only durable replicas in the container's source `quorum_domain` (constitution VIII).

## 3. Shard transfer and resharding (FR-112)

- A **shard transfer** preserves all points and keeps queries answering during and after the move; point counts are exact after the transfer.
- **Resharding** reaches the new shard count with no point loss and continued query availability.
- Both are validated by the **mandatory multi-node gate** (FR-110–FR-113 / SC-011) on the existing in-process/live-TCP multi-node harness — not a new process orchestration.

## 4. Snapshots (FR-093)

| Scope | Captures |
|-------|----------|
| Collection snapshot | points, ids, vectors, payloads, config, (named vectors/indexes) of one collection |
| Full-storage snapshot | every collection and alias present at snapshot time |

- A snapshot during writes is consistent for the **committed segments at that moment**; the documented bound is reported (spec Assumption).
- Restore reproduces points, ids, vectors, payloads, config, and aliases (SC-012).
- Snapshot serialization runs on the blocking pool; restore hydrates segments + WAL replay per `013`.
- A snapshot taken through one dialect is restorable and visible through the others (FR-133).

## 5. Refusals

- A read consistency that cannot be met fails per the declared consistency rather than returning a possibly-stale result (US7.4).
- An under-replicated write below the declared write consistency is refused, never acknowledged as `strong`.
