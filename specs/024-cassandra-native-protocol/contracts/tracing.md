# Contract: tracing

**Feature**: `specs/024-cassandra-native-protocol` | **Surface**: `TRACING`
request flag, reply decoration, `system_traces` virtual tables | **Code**:
`crates/handler-cassandra/src/trace.rs`, `handler.rs` (`decorate_replies`,
`run_native_statement`), `system.rs`

## Request → reply — FR-CNP-050

1. A request arrives with header flag `TRACING 0x02`.
2. A trace id (uuid) is generated; the statement executes (success **or**
   failure — a syntax error still records a trace carrying the error text,
   per the spec's edge cases).
3. The reply sets header flag `0x02` and prefixes its body with the 16-byte
   `[uuid]` — first prefix, before warnings (`decorate_replies`).

## Store — FR-CNP-051/052/053

`TraceStore` (in `trace.rs`) holds sessions and their events in memory:

- Default capacity **1024** sessions (`TraceStore::new(1024)` via `default()`);
  when full, the **oldest** session is evicted. The store never grows without
  limit and never fabricates entries: an evicted trace is absent, the newest
  traces stay intact.
- Session records: `session_id`, `client`, `command`, `request`,
  `coordinator`, `started_at_ms`, `duration_us`, `parameters`. There is no
  `outcome` column; the terminal event carries the result.
- Event records: `session_id`, `event_id`, `activity`, `source`,
  `source_elapsed`, `thread` — the error text rides the terminal `activity`
  value (`"Request failed: …"`). The stored `TraceEvent` has no `source`
  field: `system_traces.events` derives the `source` column from
  `session.coordinator` when the table is built (`system.rs`).
- Exposed as the virtual tables `system_traces.sessions` and
  `system_traces.events`, queryable by `session_id` through ordinary CQL.

**Documented limitations (FR-CNP-053, all stated in
`docs/cassandra/limitations.md`):**

- Traces are in-memory and **do not survive restart**.
- The accept loop does not carry the peer address, so `client` is recorded as
  `0.0.0.0`.
- Neither fact is presented as a full tracing subsystem.

## Invariants

- Every traced statement — including failures — is retrievable by its trace id
  with at least one event row (SC-CNP-003).
- Trace recording must not alter the reply's other bytes: decoration is
  prefix-only, and warnings still follow the trace id in the protocol's order.
- Nothing about the store is durable, so no code path may imply durability
  (no WAL, no fsync — the constitution's storage rules are untouched by this
  feature).

## Evidence

| Claim | Test |
| --- | --- |
| Traced statement records session + event rows | `traced_query_records_system_traces_rows` |
| system tables queryable over the wire | `system_tables_are_queryable_over_the_wire` |

**Gaps carried to the work list**: no test yet pins (a) the bounded-eviction
behaviour (oldest absent, newest intact — the store's `capacity.max(1)`
eviction path), or (b) a *failed* traced statement recording its error text.
Both are cheap additions to the traced-query test.
