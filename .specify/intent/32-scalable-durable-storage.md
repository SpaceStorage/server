# Intent 32 — Scalable durable storage

**Proposed spec:** `043-scalable-durable-storage`

Do this before `032`, `033`, and `041`. Each of them builds on the durable format this feature is expected to replace.

## Problem

The commit path is correct about fsync, but its storage layout limits a node to small data and low write rates. Measured on 2027-01-01 with a release build on a macOS laptop:

1. **Writes do not scale with clients.** 105 `SET`/s with 1 client, 117 with 8, 119 with 32. One node-wide lock covers the version compare, the WAL fsync of every drive, and a second fsync of the version log. The existing WAL group commit is not used by this path. Absolute numbers depend on the disk; the flat curve is the defect.
2. **Request threads can wait on that lock.** Version lookups on the async request path take the same lock that is held across fsync. Constitution II forbids blocking worker threads on request work.
3. **The whole dataset stays in memory, more than once.** Values live in the version index, the content store, and the catalog projection. 20 MB of values grew resident memory by 79 MB. Nothing is evicted, so the dataset cannot exceed RAM.
4. **Durable data is stored twice and inefficiently.** The same 20 MB produced 66 MB of JSON version log plus 21 MB of WAL. Byte values are written as JSON number arrays.
5. **Startup reads everything.** Boot loads the full version log into memory as text, then rebuilds every copy, so start time and peak memory grow with history, not with live data.

## Outcome

A node holds a persistent dataset several times larger than its memory budget. Write throughput rises with concurrent clients because durable writes share fsyncs. Start time depends on a bounded recovery tail. Every guarantee from `013`, `028`, and `030` is unchanged: no acknowledgement before the durable record is synced, HLC order, `op_id` and idempotency replay, expected-version compare, tombstones, and placement generation.

## In scope

- A documented, versioned durable format for commit-path rows with checksums and a bounded recovery tail
- Shared fsync across concurrent commits; per-key ordering and compare kept
- A configured memory budget for commit-path data, with values read from disk when they are not cached
- Point reads and ordered scans that do not need the full container in memory
- No request-path wait on a lock held across a durability call
- One-way upgrade of an existing data directory, safe to interrupt, with the old data kept until the new format is verified; unknown major versions refused
- Recorded capacity and performance method: dataset size, memory, write and read rates, start time, and the hardware used
- Pure Rust dependencies only (constitution I)

## Out of scope

- When compaction may drop tombstones, and disk-full policy (intent 30). This feature supplies a format in which that reclaim is possible
- Encrypting payloads (intent 22) and snapshot semantics (intent 21). The format must leave room for both
- Storage internals of ClickHouse, OpenSearch, vector, and time-series engines
- Changing quorum levels or weakening fsync to gain speed
- Matching the throughput of the emulated databases
