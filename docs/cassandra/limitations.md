# Known limitations

This is the honest gap list for the native Cassandra engine in this build. A
capability not listed as implemented elsewhere is not implied by omission.

## Protocol

- Native protocol **v4 and v5** are served by the engine path. v4 sends
  envelopes directly; v5 wraps them in the CRC24/CRC32 frame format, plain or
  LZ4-compressed. The STARTUP response itself is unframed (as in Cassandra);
  framing and compression start with the next frame. Anything else — v3, v6 —
  is refused with a protocol error that lists the supported versions.
- A frame whose declared length or checksum is wrong is refused with a
  `PROTOCOL_ERROR` in the codec currently in force (framed v5 after
  negotiation, plain v4 before it) and the connection then closes: error frame
  first, then EOF. A v4 compressed body's declared uncompressed length is
  bounded by `MAX_BODY_LEN` before LZ4 runs, so a pre-auth frame cannot request
  a multi-gigabyte allocation. A frame-final partial envelope is buffered, not
  executed, because one envelope may span frames.
- The classification-gated dialect (`CassandraHandler` without an engine) still
  serves unframed v4 only and its `SUPPORTED` advertises just `4/v4`; it does
  not frame, compress or trace.
- Compression is **LZ4 only**. `SUPPORTED` advertises `lz4` for
  `COMPRESSION`; a STARTUP asking for `snappy` (or anything else) is refused
  with a protocol error instead of being silently accepted.
- Tracing (`TRACING` header flag) is implemented. The response carries a trace
  id and the session plus its events are recorded in an **in-memory, bounded**
  store behind `system_traces.sessions` / `system_traces.events`. Traces do not
  survive restart, and the accept loop does not pass the peer address down, so
  the `client` column is recorded as `0.0.0.0`.
- `REGISTER` is honoured: schema changes are pushed as `EVENT` frames on stream
  `-1`. Topology/status events are only emitted by in-process `attach_peer`
  (`NEW_NODE` + `UP`); there is no gossip, so cross-process membership changes
  are not announced and no `DOWN` or `REMOVED_NODE` is ever emitted.
- A registered connection that cannot keep up has the events it missed
  **dropped** and keeps its session. Cassandra instead applies per-channel
  backpressure; the bounded broadcast here trades that fidelity for bounded
  memory, so one stalled reader cannot grow the server. The broadcast bus's
  `Lagged` contract is pinned in `tests/engine_crud.rs`, but the
  connection-level `Lagged` arm in `handler.rs::serve_engine` is not exercised
  by the duplex harness and is not claimed as covered. Events are advisory and
  a driver refreshes schema on its own schedule.
- Warnings (`WARNINGS` header flag) are emitted for an aggregation without a
  partition key and for `ALLOW FILTERING`. Other Cassandra warning conditions
  are not modelled.
- The v5 `now_in_seconds` query option is refused with a protocol error (the
  executor has no injectable clock). v5 byte-budgeted paging (`Page_size_in_bytes`)
  and `Default_timestamp` are honoured. A zero or negative page size is a
  protocol error, as in Cassandra; paging is disabled by omitting the flag.
- The v5 result-metadata id is a truncated SHA-256 over the encoded metadata
  block, not Cassandra's MD5 over `name\0type\0\0` per column. Drivers only
  compare it for equality against what `PREPARE` returned, so the value is
  opaque, but it is not byte-identical to Cassandra's.
- `Serial_consistency` is validated (`SERIAL`/`LOCAL_SERIAL` only) but does not
  change behaviour: LWT reads in this engine are already linearizable per
  coordinator, which is also why cross-node LWT is listed below as not
  implemented.
- Custom payloads (the `0x04` header flag on `QUERY`/`PREPARE`/`EXECUTE`/`BATCH`)
  are parsed and dropped: there is no custom-payload hook, and they are never
  echoed back.
- SASL `PLAIN` is the only mechanism.

## Cluster and transport

- Replication fan-out is **in-process only** (`CassandraEngine::attach_peer`).
  There is no cross-daemon transport, so two independent `spacestoraged`
  processes do not replicate to each other yet.
- Schema is **not replicated**. Each node keeps its own `schema.json`; DDL must
  be applied to every node. There is no schema agreement, gossip or migration.
- LWT atomicity is per coordinator (`write_gate`). Two coordinators can race on
  the same `IF` condition; cross-node linearizable LWT is not implemented.
- `repair` is a targeted partition push/digest comparison, not full anti-entropy
  with Merkle trees. `system_distributed` repair tables are empty.

## Consistency

- Read consistency is enforced on **point reads** in
  `TableAccess::on_partition_read`. A full scan (`SELECT * FROM t`) does not
  enforce a read consistency level.
- Write consistency counts the coordinator plus *reachable* replicas. A replica
  that is reachable but slow is not modelled, so the engine does not currently
  emit `WRITE_TIMEOUT` or `READ_TIMEOUT`; `UNAVAILABLE` carries the real
  required/alive numbers.
- Hinted handoff is a JSON-lines queue with explicit replay; it is not a
  bounded, time-expiring hint store with per-endpoint segments.

## Query surface

- Secondary indexes exist in the schema and relax the `ALLOW FILTERING`
  requirement, but they are not a lookup path: the executor still scans the
  candidate partitions. There is no index-only read.
- Materialized views are **read mappings**: a `SELECT` on a view is rewritten
  onto the base table with the view's filter. A view whose partition key differs
  from the base table is refused with `Unsupported`. There is no background view
  maintenance and `CREATE MATERIALIZED VIEW` does not backfill differently.
- Collection element updates are per-element for `set`/`map`; `list`, `tuple`
  and UDT updates rewrite the whole value.
- Range deletes are applied as per-row tombstones over rows that exist at
  execution time, and whole-partition deletes use a partition tombstone.
- `system_distributed.*` and `system_views.*` return empty result sets with the
  right shape. `system_traces.sessions` / `system_traces.events` return the
  real (in-memory) traces described under Protocol.

## Security

- Authentication is SASL `PLAIN` against the engine's `AuthStore`. Roles,
  `GRANT`/`REVOKE` and `system_auth` tables exist and role statements are
  permission-checked, but **data-plane reads and writes are not
  permission-checked per table**: any authenticated principal can read or write
  any table. Per-table authorization on `SELECT`/`INSERT` is not implemented.

## Admin surface

- `/v1/cassandra/*` is cluster-scoped and requires a cluster session; there is
  no per-tenant Cassandra view in the console.
- `snapshot_table` copies SSTables into a caller-supplied directory; there is no
  engine-wide snapshot manifest or restore workflow in the admin API.
- The console is a client-side SPA served from the admin HTTP port. It has no
  offline mode and depends on the shared shell session.

## Compatibility matrix nuance

The product compatibility matrix (`crates/compat/src/matrix.rs`) still classifies
`LWT` and `CREATE_MATERIALIZED_VIEW` as `must_not` for `ProtocolId::Cassandra`.
That classification describes the **legacy classification-gated dialect**
(`CassandraHandler` without an engine), which remains intact and still refuses
those statements. The engine path (`CassandraHandler::with_engine`) supports LWT
and read-mapped views and does not consult the matrix. The matrix was not
weakened to make this page pass; the seam is documented here instead.

## Superseded 002 claims

Two rows of `specs/002-protocol-drivers/contracts/protocols/cassandra.md` no
longer describe the shipped build and are **superseded by 024**; 002 is
historical and its owners should amend those rows (recorded in
`specs/024-cassandra-native-protocol/contracts/002-reconciliation.md`):

- **Options row — custom payload keys.** `spacestorage.quorum` and
  `spacestorage.timeout` are *not* honoured: payloads are parsed and dropped,
  as stated under Protocol above.
- **Statements row — topology/status events "never in v1".** An in-process
  `attach_peer` does emit `TOPOLOGY_CHANGE: NEW_NODE` and `STATUS_CHANGE: UP`
  to registered connections (capability row "Partial"; no `DOWN`/`REMOVED_NODE`).

## Not run in CI

- No live third-party Cassandra driver (Java/Python/Go) is executed in CI. Wire
  behaviour is tested against the documented v4/v5 framing with hand-rolled
  clients in `crates/handler-cassandra/tests/native_protocol.rs` and
  `crates/conformance/tests/cassandra_admin.rs`. In particular the v5 LZ4 frame
  format and CRC24/CRC32 checksums are verified by those tests, not by a stock
  driver.
- No multi-process cluster test. The multi-node tests create two engines in one
  process and attach them directly.
