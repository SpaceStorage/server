# Data Model: Cassandra CQL Native Protocol Fidelity

**Feature**: `specs/024-cassandra-native-protocol` | **Phase**: 1 (design) | **Date**: 2026-12-02

This feature adds **no durable storage and no new schema**. Its "data" is
connection-scoped wire state, in-memory advisory state (traces, events), and
metadata derived per statement. Every entity below already exists in
`crates/handler-cassandra`; this document records the fields, invariants, and
transitions the protocol contract depends on, so tasks and tests can target
them by name.

## Entities

### 1. Connection framing state — `framing.rs::WireCodec`

One instance per accepted connection; owns how every subsequent byte is
interpreted.

| Field | Type | Meaning |
| --- | --- | --- |
| `major` | `u8` | Negotiated protocol major (4 or 5). `4` before `STARTUP` (`WireCodec::handshake()`) |
| `compression` | `Option<Compression>` | `None` until negotiated; only `Compression::Lz4` exists |
| `pending_envelopes` | `Vec<u8>` | Carry-over bytes of an envelope that spans v5 frames (a frame may end mid-envelope) |

**Lifecycle**:

```
WireCodec::handshake()          -- major=4, no compression (unframed envelopes)
        │ STARTUP decoded; version validated (4 or 5, else PROTOCOL_ERROR);
        │ compression name validated (lz4 or absent, else PROTOCOL_ERROR)
        ▼
native_reply sets next_codec = Some(WireCodec::new(major, compression))
        │ applied by serve_engine right after the READY/AUTHENTICATE reply
        ▼
steady state: decode() dispatches on major>=5 → v5 frames,
              else compression.is_some() → v4 compressed bodies,
              else unframed v4 envelopes
```

**Invariants**:

- The codec swaps at most once per connection, after the `READY`/`AUTHENTICATE`
  reply (FR-CNP-004). That reply is unframed; `AUTH_SUCCESS` and everything after
  it are framed as negotiated.
- `decode` only yields *complete* envelopes; a partial frame or partial
  envelope stays buffered and is never executed (FR-CNP-012) and never consumed
  twice.
- Any checksum, length, or envelope-structure failure is a `FrameError::Protocol`
  → `PROTOCOL_ERROR` and connection termination, never a partial parse
  (FR-CNP-013).
- The 17-bit length field cannot encode a payload above `V5_MAX_PAYLOAD =
  (1<<17)-1`; the length guard is therefore defensive and the live limit is the
  reassembled envelope body (`MAX_BODY_LEN`). Reserved header bits are masked and
  ignored.
- With compression negotiated, `uncompressed length == 0` in the 8-byte header
  means "stored as-is" (FR-CNP-014/022); decompression is bounded by the
  declared length (`decompress_lz4_block(input, expected)` in
  `spacestorage-codec`, FR-CNP-023).

### 2. Envelope — `frame.rs::Frame` (codec surface `wire::Frame`)

`[version+direction u8][flags u8][stream i16][opcode u8][length i32][body]`,
`length ≤ MAX_BODY_LEN = 256 MiB`. Request header flags parsed:
`TRACING 0x02`, `CUSTOM_PAYLOAD 0x04`, `WARNINGS 0x08`. Reply bodies are
decorated in the order `[uuid] trace id → [string list] warnings` (custom
payload position exists in the order but is never emitted by this build).

### 3. Query options — `native.rs::QueryOptions`

Decoded from `QUERY`/`EXECUTE`/`BATCH` bodies; v4 reads one flag byte, v5 reads
an `[int]` (`QF_VALUES 0x01, QF_SKIP_METADATA 0x02, QF_PAGE_SIZE 0x04,
QF_PAGING_STATE 0x08, QF_SERIAL_CONSISTENCY 0x10, QF_DEFAULT_TIMESTAMP 0x20,
QF_NAMES_FOR_VALUES 0x40, QF_KEYSPACE 0x80, QF_NOW_IN_SECONDS 0x100,
QF_PAGE_SIZE_BYTES 0x400`).

| Field | Rule |
| --- | --- |
| `consistency` | `[short]`, any consistency code accepted here (engine validates) |
| `values` | concatenated `[bytes]` array (or named values with `0x40`) |
| `page_size` | `Some(n)` with `n > 0` or refused ("The page size cannot be 0" / negative refused); absent flag ⇒ unlimited |
| `page_size_bytes` | byte budget; honoured only when `0x404` is set; always returns ≥ 1 row; refused on aggregation (⚠ `PAGE_UNIT` is unadvertised and the refusal is missing — research F-2/F-5, W-9) |
| `paging_state` | opaque `[bytes]` echoed back when more pages remain |
| `serial_consistency` | must be `SERIAL 0x0008` or `LOCAL_SERIAL 0x0009`, else `PROTOCOL_ERROR`; behaviour-neutral, documented |
| `timestamp` | `[long]`; applied only when the statement lacks `USING TIMESTAMP` (`apply_default_timestamp`) |
| `keyspace` | v5 per-statement keyspace `[string]`, honoured for the statement |
| `now_in_seconds` | **refused** with a protocol error naming the option (no injectable clock) |
| `skip_metadata` | drives `META_NO_METADATA` on ROWS replies |
| custom payload | parsed as a real `[bytes map]`, then **dropped**; never echoed |

Validation is centralized in `handler.rs::validate_query_options` and applies
to `QUERY`, `EXECUTE`, and `BATCH` alike (FR-CNP-038).

### 4. Result rows — `RowSet`, `ColumnSpec`, `CqlType`

`RowSet { columns: Vec<ColumnSpec>, rows, paging_state: Option<Vec<u8>> }`.
The metadata block (`native.rs::metadata_block`) emits, **in order**: flags
`[int]`, column count `[int]`, paging state (`[bytes]` when
`META_HAS_MORE_PAGES 0x0002`), new metadata id (`[short bytes]` when
`META_METADATA_CHANGED 0x0008`), global table spec (when
`META_GLOBAL_TABLES_SPEC 0x0001`), column specs, then row count and values.
`META_NO_METADATA 0x0004` suppresses column specs.

- **`result_metadata_id`** (`native.rs::result_metadata_id`): SHA-256 of the
  metadata block, truncated to the first 16 bytes. Stable for an unchanged
  result shape, changes with the columns (FR-CNP-041). Cassandra's own implementation uses
  MD5; this build uses SHA-256 — documented deviation, opaque to drivers.
- **Column type ids**: `type_id(&CqlType)` maps to wire ids. ⚠ The
  Timestamp..Duration block is **off by one vs the protocol table** (research
  F-1) — data-model consequence: the `CqlType` enum is correct, the *wire
  encoding* of it is not; fixing it is a constants + regression-test change
  with no structural impact.
- **LWT results** always carry metadata and never set `META_METADATA_CHANGED`
  (CASSANDRA-13992, FR-CNP-043).

### 5. Prepared statement — `native.rs` `Prepared` (via `exec.rs`)

`id` (statement id), `query`, `bind_columns`, `result_columns`, keyspace.
`encode_prepared` emits: `RESULT_PREPARED 0x0004`, `[short bytes] id`, then
(v5) `[bytes] result_metadata_id`, bind metadata (flags, count, `pk_indexes`,
specs), then result metadata. `PREPARE` names result columns with the table's
keyspace so a fully qualified statement's id matches at execution time
(FR-CNP-044). An `EXECUTE` with an unknown id returns `UNPREPARED (0x2500)`
carrying that id.

### 6. Tracing — `trace.rs`

| Entity | Fields / behaviour |
| --- | --- |
| `TraceCollector` | one per traced statement: start time, accumulated events |
| Trace session | `session_id` (uuid, also the reply's `[uuid]` prefix), `client` (`0.0.0.0`, peer address not available to the accept loop), `command`, `request`, `coordinator`, `started_at_ms`, `duration_us`, `parameters`; there is no `outcome` column — the terminal event carries it |
| Trace event | `session_id`, `event_id`, `activity`, `source_elapsed`, `thread`; the `source` **column** is derived from the session's coordinator when `system_traces.events` is built, there is no stored `source` field — the error text rides the terminal `activity` value (`"Request failed: …"`); there is no separate `message` or `timestamp` column |
| `TraceStore` | in-memory; default capacity **1024** sessions (`TraceStore::new(1024)`); evicts the **oldest** when full; never fabricates entries |

**Lifecycle**: request arrives with header `TRACING 0x02` → collector created →
statement executes (success or failure — a syntax error still records a trace
with the error) → session + events stored under the trace id → reply decorated
with the id → queryable via the `system_traces.sessions` /
`system_traces.events` virtual tables (`system.rs`) until evicted.

**Invariants**: bounded (FR-CNP-052), not durable across restart, `client`
fixed to `0.0.0.0` (FR-CNP-053) — all three documented, none hidden.

### 7. Server events — `events.rs` + `engine.rs`

`ServerEvent` = `SCHEMA_CHANGE` (with change type, target, keyspace, name) |
`TOPOLOGY_CHANGE` (`NEW_NODE`/`REMOVED_NODE` + inet) | `STATUS_CHANGE`
(`UP`/`DOWN` + inet). Published on a `tokio::sync::broadcast` channel of
capacity **128** (`engine.rs`). Registered connections hold a `Receiver`; each
`EVENT` is emitted on stream `-1`.

**Emission sites**: every DDL that returns a schema change (`SCHEMA_CHANGE`);
in-process `attach_peer` (`TOPOLOGY_CHANGE: NEW_NODE` + `STATUS_CHANGE: UP`).
No gossip ⇒ no `DOWN`/`REMOVED_NODE` is ever synthesized (FR-CNP-062).

**Delivery invariant (documented deviation, FR-CNP-064)**: when a reader falls
more than 128 events behind, `recv` yields `RecvError::Lagged` and the missed
events are **dropped** — the connection stays usable, request handling is never
blocked, and no per-connection queue grows without bound.

**Registration invariant (FR-CNP-060)**: `REGISTER` accepts exactly
`SCHEMA_CHANGE`, `TOPOLOGY_CHANGE`, `STATUS_CHANGE` case-insensitively;
anything else is a `PROTOCOL_ERROR` naming the value.

### 8. Static version facts — `system.rs`, `frame.rs`

`system.local.cql_version = "3.4.6"` and `SUPPORTED`'s `CQL_VERSION = "3.4.6"`
must stay equal (FR-CNP-074). `system.local.native_protocol_version = "4"`
names a served version but omits v5 (research F-4 — decision + pinning task).
`SUPPORTED` on the engine path: `CQL_VERSION 3.4.6`, `COMPRESSION lz4`,
`PROTOCOL_VERSIONS 4/v4, 5/v5`; on the no-engine path (`encode_supported_v4_only`):
`CQL_VERSION 3.4.6`, `PROTOCOL_VERSIONS 4/v4` only, no `COMPRESSION` row.

## State that does not exist (and must not be invented)

- No persistent trace store, no trace write-ahead log, no fsync — traces are
  RAM-only by design (constitution: no new storage path).
- No per-connection event queue — bounded broadcast only.
- No custom-payload store or echo path.
- No second engine, executor, auth store, or listener (FR-CNP-073).
