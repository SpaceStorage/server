# Feature Specification: Cassandra CQL Native Protocol Fidelity

**Feature Branch**: `024-cassandra-native-protocol`

**Created**: 2026-12-02

**Status**: Draft

**Input**: Complete the client-facing CQL native protocol surface of the existing `cassandra` handler so unmodified Cassandra drivers can use protocol **v5** — frame segmentation with CRC24/CRC32, compression negotiation, `TRACING`, `WARNINGS`, custom-payload parsing, `EVENT` pushes, and the v5 message differences (keyspace, byte-budgeted paging, default timestamp, serial consistency, result-metadata id) — on top of the engine that `002`/`005` already serve over v4. This is a **protocol-fidelity** feature, not a new engine: no second storage, no second query executor, no new egress transport, and **no fabricated protocol responses**. Anything this build cannot honour MUST be refused with the protocol's own named error instead of being silently ignored, silently downgraded, or answered with plausible-looking data. It is part of the complete product, **not** the first binary (`016`), and it MUST NOT regress v4, the classification-gated dialect, or the existing conformance gate.

## Clarifications

Record of specification decisions encoded during authoring (no open `[NEEDS CLARIFICATION]` markers). The byte-level fact base is Cassandra 4.1 — `doc/native_protocol_v4.spec`, `doc/native_protocol_v5.spec`, and the Java sources named per decision — never memory or a blog post.

| Topic | Decision |
| --- | --- |
| Scope | Protocol surface only. The engine, schema, storage, cluster, and admin JSON API that `002`/`005` deliver are unchanged; this feature changes how requests and replies are framed, tracked, and reported to the client. |
| Wire versions | **v4 and v5** are served. v5 is negotiated through `STARTUP` but the **handshake itself is unframed** (v4 envelopes on the socket), exactly like Cassandra's `InitialConnectionHandler`; framing and compression begin with the client's next message after the `READY`/`AUTHENTICATE` response — so the client's `AUTH_RESPONSE` and the server's `AUTH_SUCCESS` are already framed. v3 and v6 are **refused** with a protocol error naming `4/v4, 5/v5`. |
| v5 framing | 3-byte little-endian header (17-bit payload length, self-contained bit) + 3-byte CRC24 over the header (seed `0x875060`, polynomial `0x1974F0B`, per `Crc.java`), payload (one or more envelopes, possibly partial), then a 4-byte CRC32 trailer over the payload with seed `FA 2D 55 CA`. Frames are reassembled across reads; a frame with a bad checksum or an impossible length is a protocol error, never "best effort". |
| v5 compressed framing | 8-byte little-endian header (17-bit compressed length, 17-bit uncompressed length, self-contained bit, CRC24) and the same CRC32 trailer. The payload is a **raw LZ4 block**; `uncompressed length == 0` means the payload is stored as-is. No size prefix inside the payload. |
| v4 compression | v4 keeps its own layout: bodies carry a big-endian `[int]` uncompressed length followed by a **raw** LZ4 block, with the `0x01` header flag set. |
| Compression names | **LZ4 only.** `SUPPORTED` advertises `COMPRESSION: lz4`; a `STARTUP` naming `snappy` or anything else is refused with a protocol error. Advertising a codec that cannot be honoured is forbidden. |
| Header flags | `TRACING` (`0x02`) and `CUSTOM_PAYLOAD` (`0x04`) are parsed on requests; `WARNING` (`0x08`) is reply-only. Replies set `TRACING`/`WARNING` and prefix the body in the protocol's order (`[uuid]` trace id, then `[string list]` warnings). |
| Custom payloads | Parsed as a real `[bytes map]` on `QUERY`/`PREPARE`/`EXECUTE`/`BATCH` so the message stays in sync, then **dropped**: this build has no custom-payload hook and MUST NOT echo them back. The drop is a documented limitation, not an implementation accident. |
| Tracing store | `system_traces.sessions` / `system_traces.events` are real virtual tables fed by an **in-memory, bounded** store. Traces do not survive restart; the accept loop does not carry the peer address, so `client` is recorded as `0.0.0.0`. Both facts are documented; neither is presented as a full tracing subsystem. |
| Events | `REGISTER` accepts exactly `SCHEMA_CHANGE`, `TOPOLOGY_CHANGE`, `STATUS_CHANGE` (case-insensitive; anything else is a protocol error). `SCHEMA_CHANGE` is pushed for every DDL that returns a schema change; `NEW_NODE`/`UP` are pushed from in-process `attach_peer`. There is **no gossip**, so no cross-process `DOWN`/`REMOVED_NODE` is claimed. A reader that cannot keep up has the missed events **dropped** and keeps its connection: this deviates from Cassandra's per-channel backpressure and is documented, because an unbounded per-connection queue turns one stalled driver into a memory leak while events are advisory and drivers refresh schema on their own schedule. |
| Query options | v5 `keyspace` is honoured per statement; `Default_timestamp` supplies the write timestamp only when the statement has no `USING TIMESTAMP`; `Serial_consistency` is validated (`SERIAL`/`LOCAL_SERIAL` only) and documented as behaviour-neutral because LWT reads are linearizable per coordinator. `Page_size_in_bytes` (`0x400`) is a **Cassandra 6.0 extension carried inside v5 framing**, not core v5: clients may use it only after seeing `BYTES` in the `SUPPORTED` `PAGE_UNIT` capability, so the server MUST advertise that capability to offer byte paging at all, and MUST refuse a byte budget on an aggregation query by name. |
| `now_in_seconds` | **Refused** with a protocol error. The executor has no injectable clock; silently ignoring a client-supplied timestamp would change TTL/tombstone liveness behind the client's back. |
| Page size | `0` is refused ("The page size cannot be 0") and a negative size is refused, matching Cassandra's `QueryOptions` decoding. Paging is disabled by omitting the flag, never by sending a sentinel. |
| Result-metadata id | v5 `PREPARED` carries a `[bytes]` result-metadata id; `EXECUTE` echoes the client's cached id and a **stale or null** id forces full metadata plus `METADATA_CHANGED` and a new `[short bytes]` id after the paging state. The id is opaque to drivers; this build derives it from a truncated SHA-256 of the encoded metadata block and says so. LWT results always carry metadata and never set the flag (CASSANDRA-13992). |
| Metadata correctness | The id MUST be derived from the columns actually returned, and `PREPARE` MUST name result columns with the table's keyspace — otherwise a fully qualified statement looks permanently stale to a driver. Column `[option]` type ids MUST come from the protocol table (`0x0000`–`0x0009`, `0x000B` Timestamp … `0x0015` Duration, `0x0020`/`0x0021`/`0x0022`, `0x0030`/`0x0031`); `0x000A` is a legacy text alias a client may send, not an id this build emits. |
| Refusal rule | Every unimplemented or dishonest surface — unknown compression, unknown event type, `now_in_seconds`, unsupported version, malformed frame, non-positive page size — MUST produce the protocol's error form naming the offending value. A silent no-op, an empty success, or a fabricated value is a defect of this feature. |
| Legacy dialect | The classification-gated dialect (`CassandraHandler` without an engine) keeps serving unframed v4 with `SUPPORTED` advertising `4/v4` only; it must not advertise v5 framing or compression it cannot serve. It still accepts a **v5 envelope sent unframed** for the existing compatibility smoke test, which is a documented quirk of the no-engine path and not a v5 capability claim. |
| Compatibility claim basis | Byte layouts and constants are verified against the Cassandra 4.1 spec and Java sources (`Crc`, `FrameEncoder/Decoder`, `InitialConnectionHandler`, `QueryOptions`, `PageSize`, `ResultSet`, `Message`, `ExecuteMessage`, `QueryMessage`). **No live third-party driver is run in CI**; hand-encoded wire tests can encode the same misunderstanding as the server, and that evidence gap is stated rather than papered over. |

### Session 2026-12-02

| # | Question | Answer |
| --- | --- | --- |
| Q1 | Should a live third-party driver run against this server be part of this feature's Definition of Done? | **No — documented gap.** Hand-encoded wire evidence stays the bar; SC-CNP-001 is worded as protocol conformance rather than "an unmodified driver", the capability profile records that no live driver has been run, and a dockerized driver harness is a separate follow-up. The merge gate has no network/Docker guarantee, and a harness that cannot run in CI would be a permanently skipped test pretending to be evidence. |
| Q2 | When a registered client cannot keep up with `EVENT` pushes, drop the missed events or close the connection? | **Drop and keep the connection.** The event bus is a bounded broadcast; a lagging reader loses the events it could not consume and stays usable. Closing the connection was rejected because it punishes a slow but healthy client with a lost session, and an unbounded per-connection queue was rejected because one stalled reader must not grow memory without limit. The deviation from Cassandra's per-channel backpressure is documented and covered by a test that a stalled reader does not delay other connections. |

## User Scenarios & Testing *(mandatory)*

### User Story 1 — A stock driver speaks v5 and gets real rows (Priority: P1)

A client opens a connection, sends `OPTIONS`, receives `SUPPORTED` listing `4/v4` and `5/v5`, sends `STARTUP` with `CQL_VERSION` at v5, authenticates, and from then on exchanges CRC-framed v5 envelopes: `QUERY`, `PREPARE`, `EXECUTE`, `BATCH`, `REGISTER`. Every reply is framed, checksummed, and demultiplexed by stream id.

**Why this priority**: v5 is the protocol the current maintenance releases of the mainstream drivers prefer. Without it every client silently falls back to v4 and the feature delivers nothing.

**Independent Test**: A hand-driven session over the handler's `tokio::io::duplex` wire harness performs the unframed handshake, switches to the framed codec, and reads back typed rows from a `CREATE`/`INSERT`/`SELECT` sequence, with the CRC trailer verified by the client. No TCP listener and no third-party driver are involved (FR-CNP-081).

**Acceptance Scenarios**:

1. **Given** a connection at `OPTIONS`, **When** the client reads `SUPPORTED`, **Then** both `4/v4` and `5/v5` are listed and `lz4` is the only compression named.
2. **Given** a v5 `STARTUP` and successful authentication, **When** the client sends its first `QUERY` in a v5 frame, **Then** the reply arrives in a valid v5 frame with a correct CRC24 and CRC32.
3. **Given** a request split across several reads of the duplex transport, **When** the server parses it, **Then** the envelopes are reassembled and answered in order, and a partial frame at the end of a read is buffered rather than rejected.
4. **Given** a frame whose CRC does not match, **When** the server processes it, **Then** the connection is refused with a protocol error and no statement executes.

---

### User Story 2 — Compression is negotiated truthfully (Priority: P1)

A client asks for `COMPRESSION: lz4` in `STARTUP`; the `READY` response is still unframed, and every later frame is LZ4-compressed. A client asking for `snappy` is told no, explicitly.

**Why this priority**: Drivers send `snappy` by default in some configurations; a server that advertises it and then mis-frames the stream corrupts the session in a way that looks like a server crash.

**Independent Test**: Negotiate LZ4, run a query whose payload does not shrink under compression (stored raw) and one that does (compressed), and confirm both decode; then open a second connection asking for `snappy` and assert a protocol error naming the codec.

**Acceptance Scenarios**:

1. **Given** `STARTUP` with `COMPRESSION: lz4`, **When** the client sends a query, **Then** the compressed 8-byte header and CRC32 are valid and the reply decompresses to a well-formed envelope.
2. **Given** a payload that does not compress, **When** the server emits the frame, **Then** it is stored uncompressed with `uncompressed length == 0` and the client still decodes it.
3. **Given** `STARTUP` with `COMPRESSION: snappy`, **When** the server answers, **Then** the client receives a protocol error and no session is established.

---

### User Story 3 — Tracing a statement produces real trace data (Priority: P1)

A client sets the `TRACING` header flag on a `QUERY`. The reply carries a trace id in its header flag and body prefix, and the same id can be used to read `system_traces.sessions` and its `system_traces.events` rows through CQL.

**Why this priority**: Tracing is how a driver user debugs a slow statement; a trace id that resolves to nothing is worse than no tracing at all.

**Independent Test**: Issue a traced statement, then `SELECT * FROM system_traces.sessions WHERE session_id = <id>` and `SELECT * FROM system_traces.events WHERE session_id = <id>` and assert one session row plus at least one event row.

**Acceptance Scenarios**:

1. **Given** a `QUERY` with `TRACING`, **When** the result returns, **Then** the header `TRACING` flag is set and the body begins with a 16-byte UUID that matches the recorded session.
2. **Given** a completed traced statement, **When** the client queries `system_traces.events`, **Then** the events describe the request and its outcome, including the error when the statement failed.
3. **Given** more traced statements than the store retains, **When** the oldest trace is queried, **Then** it is absent rather than fabricated, and the newest traces are intact.

---

### User Story 4 — Registered clients receive events (Priority: P2)

A client sends `REGISTER` for `SCHEMA_CHANGE` (and optionally topology/status) and then changes the schema from another connection; the registered connection receives an `EVENT` on stream `-1` describing the change.

**Why this priority**: Drivers cache schema metadata and rely on these pushes; without them a driver serves stale column lists until it is restarted.

**Independent Test**: Register on one connection, `CREATE TABLE` on another, and assert a `SCHEMA_CHANGE` event with the right keyspace/table/target and no interference with the second connection's own reply.

**Acceptance Scenarios**:

1. **Given** a registered connection, **When** another connection creates, alters, or drops a keyspace or table, **Then** the first connection receives the matching `SCHEMA_CHANGE` event on stream `-1`.
2. **Given** `REGISTER` with an unknown event name, **When** the server answers, **Then** the client receives a protocol error naming the value.
3. **Given** an in-process peer attached to the engine, **When** the peer joins, **Then** registered clients receive `TOPOLOGY_CHANGE: NEW_NODE` and `STATUS_CHANGE: UP`, and no `DOWN` is claimed for a peer that never leaves.

---

### User Story 5 — Warnings reach the client (Priority: P2)

A statement that this build answers only approximately — an aggregation without a partition key, or a full scan admitted by `ALLOW FILTERING` — carries a `WARNINGS` reply flag and human-readable warning strings instead of looking like a perfectly efficient query.

**Why this priority**: Warnings are the protocol's only honest channel for "this worked, but not the way you think".

**Independent Test**: Run an unqualified `count(*)` and assert the reply flag and warning text; run an ordinary keyed `SELECT` and assert no warning.

**Acceptance Scenarios**:

1. **Given** an aggregate without a partition key, **When** the reply is encoded, **Then** the `WARNING` flag is set and the body carries the warning list before the result.
2. **Given** a fully keyed read, **When** the reply is encoded, **Then** no warning flag and no warning bytes are present.

---

### User Story 6 — Prepared statements and metadata caching stay correct (Priority: P2)

A driver prepares a statement once, then executes it repeatedly, sending the result-metadata id it cached. It must never be told "metadata unchanged" when the metadata actually changed, and it must never be handed LWT `[applied]` metadata through a cache it was told to trust.

**Why this priority**: A wrong metadata decision produces silently mis-decoded rows — the worst failure mode this protocol has.

**Independent Test**: Prepare a `SELECT`, execute with the returned id (metadata skipped), execute with a mutated id (metadata resent plus `METADATA_CHANGED` and the new id), execute with a null id (same), and execute a prepared LWT (metadata always present, flag never set).

**Acceptance Scenarios**:

1. **Given** a matching metadata id and `SKIP_METADATA`, **When** the statement executes, **Then** the rows carry no metadata block and no `METADATA_CHANGED` flag.
2. **Given** a stale or null id, **When** the statement executes, **Then** the reply sets `METADATA_CHANGED`, includes the new `[short bytes]` id after the paging state, and carries full column metadata.
3. **Given** a prepared `INSERT ... IF NOT EXISTS`, **When** it executes, **Then** the `[applied]` metadata is present and `METADATA_CHANGED` is not set.
4. **Given** a prepared statement on a fully qualified table, **When** the driver re-executes with the id from `PREPARE`, **Then** the id matches and metadata is not resent on every execution.

---

### User Story 7 — The legacy dialect stays honest (Priority: P3)

A deployment without an engine still answers as a compatibility classifier: unframed v4, no compression, no tracing, and `SUPPORTED` that says exactly that.

**Why this priority**: It is the last thing that can silently lie about a capability, and it is cheap to keep truthful.

**Independent Test**: `OPTIONS` against the no-engine handler and assert `PROTOCOL_VERSIONS` contains only `4/v4` and `COMPRESSION` is absent.

**Acceptance Scenarios**:

1. **Given** the classification-gated handler, **When** `OPTIONS` is answered, **Then** only `4/v4` is advertised and no compression is named.

### Edge Cases

- A v5 frame header claims a 17-bit length that the buffer does not yet hold → buffer, do not error, and do not consume the bytes twice.
- A frame arrives with a valid CRC but its first envelope declares a body length beyond the protocol maximum → protocol error; a merely incomplete envelope at the frame boundary is buffered, because envelopes legitimately span frames (FR-CNP-012). The distinction is the declared length, not the frame boundary.
- LZ4 is negotiated and a frame arrives with `uncompressed length == 0` → treat the payload as stored, not as an empty message.
- `STARTUP` names both `COMPRESSION: lz4` and `COMPRESSION: snappy` (map keys are unique per protocol, but a client may repeat) → Cassandra decodes the options into a map, so the **last** occurrence wins and is validated the same way; this build must match that rather than taking the first occurrence, and a test pins it.
- `Page_size_in_bytes` smaller than one row → return exactly one row with a paging state, never an empty page.
- `Page_size_in_bytes` with the `PAGE_SIZE` flag absent → no paging, not "page of zero bytes". The extension adds no fields of its own and Cassandra reads the value only inside `PAGE_SIZE` (`QueryOptions.decode`), so the bit alone carries nothing to honour; the build documents this rather than inventing a second encoding.
- `Page_size_in_bytes` on an aggregation query → `INVALID` (`0x2200`) naming the restriction, matching Cassandra's `InvalidRequestException`; the single aggregate row is not a licence to ignore the budget.
- Prepared statement executed after the server restarted (unknown id) → `UNPREPARED` carrying the id so the driver can re-prepare.
- Traced statement that fails with a syntax error → the trace still exists and records the error text.
- `REGISTER` with mixed case (`schema_change`) → accepted and normalised; unknown value → protocol error.
- Metadata id requested for a statement whose result columns are empty (DDL, plain `INSERT`) → no `METADATA_CHANGED`, no fabricated id.
- A client that never reads its events → the server must not block request handling, must not grow memory without bound, and the events it missed are dropped rather than replayed as if they had arrived.

## Requirements *(mandatory)*

### Functional Requirements — versions and handshake

- **FR-CNP-001**: The handler MUST serve protocol v4 and v5. On the engine path it MUST refuse **every opcode** whose major version is neither, with a protocol error naming the versions it serves, and MUST NOT coerce an unknown major to v4. The classification-gated no-engine path serves v4 only (FR-CNP-072).
- **FR-CNP-002**: `OPTIONS` MUST return a `SUPPORTED` multimap containing `CQL_VERSION`, `COMPRESSION: lz4`, `PROTOCOL_VERSIONS` listing exactly `4/v4` and `5/v5`, and `PAGE_UNIT` naming the page-size units the connection can actually use (`ROWS`, plus `BYTES` for v5, which is the only version that may carry a byte budget).
- **FR-CNP-003**: `STARTUP` MUST parse a real `[string map]` (short count, then key/value string pairs) and MUST reject a truncated or count-mismatched body.
- **FR-CNP-004**: The pre-negotiation exchanges MUST be unframed: `OPTIONS`/`SUPPORTED` before `STARTUP`, the `READY` or `AUTHENTICATE` response to `STARTUP`, and any protocol error raised while handling `STARTUP` are sent in the plain envelope format. Per the v5 specification (§2.3.1) the switch happens **after** that response is sent, so the client's `AUTH_RESPONSE` and the server's `AUTH_SUCCESS`/`READY` are already framed and compressed as negotiated — a server that leaves `AUTH_SUCCESS` unframed desynchronises an authenticated v5 session.
- **FR-CNP-005**: `STARTUP` options the handler acts on (`COMPRESSION`, plus the Cassandra-extension `KEYSPACE`, which is not a core v4/v5 `STARTUP` option) MUST be honoured; `CQL_VERSION` and the driver name/version MUST be accepted as declared metadata (this build serves one CQL version and does not negotiate it per session); options it does not know MUST be ignored as the protocol allows.

### Functional Requirements — v5 framing and integrity

- **FR-CNP-010**: Every v5 request and reply MUST be carried in a frame whose header is a 3-byte little-endian value encoding the 17-bit payload length and the self-contained flag, followed by a 3-byte CRC24 over those header bytes with seed `0x875060` and polynomial `0x1974F0B`.
- **FR-CNP-011**: Every v5 frame MUST end with a 4-byte little-endian CRC32 computed over the four seed bytes `FA 2D 55 CA` followed by the payload (no header bytes), using the standard reflected CRC-32 polynomial. The construction MUST be pinned by a known-answer vector that does not come from this crate's own encoder.
- **FR-CNP-012**: A v5 payload MUST be treated as a stream of envelopes, so that several envelopes may share a frame and one envelope may span frames; reassembly MUST preserve order and MUST NOT execute a partial envelope.
- **FR-CNP-013**: A frame whose checksum, header length, or envelope content is invalid MUST be rejected with a protocol error and MUST terminate the connection rather than leaving a desynchronised stream.
- **FR-CNP-014**: With LZ4 negotiated, a v5 frame MUST use the 8-byte header (compressed length, uncompressed length, self-contained bit, CRC24) and MUST interpret `uncompressed length == 0` as an uncompressed payload.
- **FR-CNP-015**: The server MUST NOT emit a compression ratio claim or an `uncompressed length` that disagrees with the bytes actually sent.

### Functional Requirements — compression

- **FR-CNP-020**: `COMPRESSION` negotiation MUST accept only `lz4` and MUST refuse any other value with a protocol error naming it.
- **FR-CNP-021**: v4 compressed bodies MUST be a big-endian `[int]` uncompressed length followed by a raw LZ4 block, flagged `0x01` in the envelope header.
- **FR-CNP-022**: A payload that does not become smaller under LZ4 MUST be sent uncompressed in the v5 frame (`uncompressed length == 0`) and MUST NOT be sent larger-than-original without the client being able to detect it.
- **FR-CNP-023**: Decompression MUST be bounded by the declared uncompressed length so a hostile frame cannot force unbounded allocation.

### Functional Requirements — request semantics

- **FR-CNP-030**: `QUERY` MUST decode the version-appropriate option block: v4's one-byte flags and v5's `[int]` flags with `keyspace`, `page_size`, `page_size_in_bytes`, `paging_state`, `serial_consistency`, `timestamp`, `skip_metadata`, and custom payload.
- **FR-CNP-031**: `Page_size_in_bytes` MUST be honoured as a byte budget over encoded rows that always returns at least one row, and MUST set a paging state when rows remain. A byte budget on an aggregation query MUST be refused with `INVALID` (`0x2200`) naming the restriction ("Paging in bytes cannot be specified for aggregation queries"), never accepted and ignored.
- **FR-CNP-032**: A zero or negative page size MUST be refused with a protocol error; absence of the flag MUST mean unlimited paging.
- **FR-CNP-033**: `Default_timestamp` MUST set the write timestamp only when the statement carries no `USING TIMESTAMP`, for inserts, updates, deletes, and batches.
- **FR-CNP-034**: `Serial_consistency` MUST be validated to `SERIAL` or `LOCAL_SERIAL` and MUST be documented as behaviour-neutral in this engine; any other value MUST be a protocol error.
- **FR-CNP-035**: `now_in_seconds` MUST be refused with a protocol error naming the option, because the executor cannot honour a client-supplied clock.
- **FR-CNP-036**: `PREPARE` MUST parse the v5 flags block and optional keyspace, and MUST return a `PREPARED` result with statement id, bind metadata, result metadata, and (v5) a result-metadata id.
- **FR-CNP-037**: `EXECUTE` MUST parse the v5 metadata id and options, and an unknown statement id MUST return `UNPREPARED` carrying that id.
- **FR-CNP-038**: `BATCH` MUST accept logged, unlogged, and counter batches with the protocol's concatenated value array, and MUST apply the same option validation as `QUERY`.

### Functional Requirements — result metadata

- **FR-CNP-040**: The `ROWS` metadata block MUST be emitted in the protocol's order: flags, column count, paging state (when present), new metadata id (when `METADATA_CHANGED`), global table spec (when applicable), column specs, and only then the row count and values.
- **FR-CNP-041**: The v5 result-metadata id MUST be derived from the columns actually returned, MUST be stable for an unchanged result shape, and MUST change when the columns change.
- **FR-CNP-042**: A `EXECUTE` whose client metadata id differs from the current id, or is null, MUST return full metadata with `METADATA_CHANGED` and the new id.
- **FR-CNP-043**: A lightweight-transaction result MUST always carry metadata and MUST never set `METADATA_CHANGED`.
- **FR-CNP-044**: `PREPARE` metadata MUST identify each result column by the table's keyspace so that a fully qualified statement's id matches the id computed at execution time.
- **FR-CNP-045**: Every column `[option]` type id emitted in result or bind metadata MUST match the protocol table, and MUST NOT be shifted by one or reuse another type's id: Ascii..Int are `0x0001..0x0009`, Timestamp..Duration are `0x000B..0x0015`, collections `0x0020..0x0022`, UDT/Tuple `0x0030..0x0031`. `0x000A` is the legacy text alias in Java's table, is absent from the published wire table, and MUST NOT be emitted. (Clients never send type ids in this protocol — only values and statement ids — so there is no accept-side rule to test.)

### Functional Requirements — tracing, warnings, custom payloads

- **FR-CNP-050**: A request with the `TRACING` flag MUST produce a `TRACING` reply flag and a `[uuid]` body prefix, and MUST record a session in the trace store keyed by that id.
- **FR-CNP-051**: The trace store MUST be queryable as `system_traces.sessions` and `system_traces.events` and MUST record at least the request text, the command, the coordinator, the start time and duration, and a terminal event carrying the outcome — including the error text when the statement failed. There is no separate `outcome` column; the outcome lives in the terminal event.
- **FR-CNP-052**: The trace store MUST be bounded and MUST evict the oldest entries rather than grow without limit or fabricate entries that were never recorded.
- **FR-CNP-053**: The build MUST document that traces are in-memory, do not survive restart, and record `client` as `0.0.0.0` because the peer address is not available to the accept loop.
- **FR-CNP-054**: Reply warnings MUST be delivered through the `WARNING` header flag and the `[string list]` prefix, and MUST be emitted at least for an aggregation without a partition key and for `ALLOW FILTERING`.
- **FR-CNP-055**: Custom payloads MUST be parsed as a `[bytes map]` on `QUERY`, `PREPARE`, `EXECUTE`, and `BATCH`; the build MUST NOT echo them and MUST document that they are dropped.

### Functional Requirements — events

- **FR-CNP-060**: `REGISTER` MUST accept `SCHEMA_CHANGE`, `TOPOLOGY_CHANGE`, and `STATUS_CHANGE` case-insensitively and MUST refuse any other value with a protocol error naming it.
- **FR-CNP-061**: A registered connection MUST receive `SCHEMA_CHANGE` events on stream `-1` for keyspace and table create/alter/drop, with the protocol's target vocabulary.
- **FR-CNP-062**: A registered connection MUST receive `TOPOLOGY_CHANGE: NEW_NODE` and `STATUS_CHANGE: UP` when an in-process peer is attached, and MUST NOT receive events for memberships this build cannot observe.
- **FR-CNP-063**: Event delivery MUST NOT block request handling; a slow or vanished reader MUST NOT stall other connections.
- **FR-CNP-064**: A registered connection that falls behind MUST have the missed events dropped and MUST keep a usable connection; the server MUST NOT grow an unbounded per-connection event queue, and the deviation from Cassandra's per-channel backpressure MUST be documented.

### Functional Requirements — honesty and non-regression

- **FR-CNP-070**: An unsupported capability MUST produce the protocol's error form naming the capability or value; a fabricated success, an empty result, or a silent no-op is a defect.
- **FR-CNP-071**: v4 sessions MUST behave as before: same opcodes, same option encoding, same errors, same prepared statements and paging.
- **FR-CNP-072**: The classification-gated dialect MUST keep serving unframed v4 and MUST advertise only the capabilities it serves (`4/v4`, no compression), even though it tolerates an unframed v5 envelope for the existing compatibility smoke test.
- **FR-CNP-073**: No new storage engine, query executor, authentication store, or network listener MAY be introduced by this feature.
- **FR-CNP-074**: Version reporting MUST be internally consistent: `system.local.cql_version` MUST equal the `CQL_VERSION` advertised in `SUPPORTED`, and `system.local.native_protocol_version` MUST name the **highest** native protocol version this build serves (`5`), as Cassandra reports its `CURRENT` version. A driver MUST NOT be told two different versions by two endpoints.

### Functional Requirements — evidence

- **FR-CNP-080**: Each requirement above MUST be covered by a named, passing test; the wire tests MUST verify checksums, flags, and byte order rather than only "a reply arrived".
- **FR-CNP-081**: The feature MUST document its evidence gap: the wire tests are hand-encoded, no live third-party driver is exercised in CI, and a shared misreading of the specification would not be caught by them.
- **FR-CNP-082**: The feature MUST update `docs/cassandra/native-protocol.md` and `docs/cassandra/limitations.md` in the same change as the behaviour, so the honesty list never lags the code.

### Capability profile *(mandatory for this feature)*

| Capability | Status | Evidence |
| --- | --- | --- |
| Protocol v4 messages (all opcodes served today) | Implemented | Existing v4 suite + `native_protocol.rs` |
| Protocol v5 negotiation and framing | Implemented | `v5_roundtrip_uncompressed`, `v5_splits_large_envelopes_and_reassembles`, `v5_negotiates_framing_and_serves_queries` |
| v5 LZ4 framing (raw blocks, stored-raw fallback) | Implemented | `v5_roundtrip_lz4`, `v5_with_lz4_negotiates_compression` |
| v4 compressed body layout | Implemented | `v4_roundtrip_lz4` (big-endian length + raw block) |
| Frame integrity (CRC24/CRC32, partial frames) | Implemented | `v5_byte_flip_fails_crc32`, `v5_header_flip_fails_crc24`, `v5_partial_frames_wait_for_more_bytes` |
| `TRACING` and `system_traces` | Implemented | `traced_query_records_system_traces_rows` |
| `WARNINGS` | Implemented | `aggregate_without_partition_key_returns_a_warning` |
| `EVENT` schema pushes | Implemented | `register_receives_schema_change_events` |
| `EVENT` topology/status (in-process peers) | Partial | `attach_peer_emits_new_node_and_up` (`attach_peer` only; no gossip, no `DOWN`/`REMOVED_NODE`) |
| Custom payloads | Partial | `custom_payload_is_parsed_then_dropped`; parsed, validated, dropped; documented |
| Byte-budget paging (`Page_size_in_bytes` `0x400`, Cassandra 6.0 extension over v5) | Implemented | `v5_page_size_in_bytes_limits_the_page_by_size`; `SUPPORTED` advertises `PAGE_UNIT: BYTES` on v5, and `byte_budget_on_aggregation_is_refused` + `unsupported_capabilities_are_refused_by_name` pin the aggregation refusal |
| Column `[option]` type ids | Implemented | `typed_rows_decode_with_protocol_type_ids` (v4 and v5), `no_type_maps_to_the_unassigned_0x000A`, `protocol_id_matches_the_wire_table` |
| v5 `Default_timestamp` | Implemented | `v5_default_timestamp_is_applied_to_writes` |
| v5 result-metadata id | Implemented | `v5_execute_reports_stale_result_metadata` (match, stale, null); LWT is a separate test, `lwt_result_always_carries_metadata` (task T046b) |
| v5 `Serial_consistency` semantics | Partial | `unsupported_capabilities_are_refused_by_name` (a non-serial level is a protocol error); accepted levels are behaviour-neutral, documented |
| v5 `now_in_seconds` | Unsupported by decision | refused with a protocol error; `v5_now_in_seconds_is_refused_explicitly` |
| `snappy` compression | Unsupported by decision | `unsupported_capabilities_are_refused_by_name` (refused at `STARTUP` by name); never advertised |
| Protocol v3 / v6 | Unsupported by decision | `unsupported_capabilities_are_refused_by_name` (protocol error naming the supported versions) |
| Persistent traces across restart | Unsupported | in-memory store; documented |
| Cross-process event delivery / gossip | Unsupported | no internode event transport |
| Live third-party driver verification | Deferred by decision | hand-encoded tests only (FR-CNP-081); a driver interop harness is a separate follow-up |

### Definition of Done (feature complete)

1. Every P1 story passes end to end over the handler's duplex wire harness (`tokio::io::duplex`), with checksums verified by the test client; no live TCP listener or third-party driver is exercised (FR-CNP-081).
2. Every row in the capability profile either cites a named passing test or is a documented refusal with a probe, and no `Defect`/`Partial` row remains without its closure work item (W-1, W-9).
3. `cargo test -p spacestorage-handler-cassandra` and the full `spacestorage-conformance` gate are green, and v4 behaviour is unchanged.
4. `docs/cassandra/native-protocol.md` and `docs/cassandra/limitations.md` describe the shipped behaviour, including every `Partial`/`Unsupported` row above, the event-lag drop policy, and the fact that no live driver has been run.

### Key Entities *(include if feature involves data)*

- **Connection framing state**: the negotiated version, compression, and frame reassembly buffer for one session; determines how every subsequent byte is interpreted.
- **Trace session**: one recorded statement execution — trace id, request text, command, coordinator, started/finished times, duration, parameters, and outcome.
- **Trace event**: one timestamped step inside a trace session, with a thread/activity name and a message, including the error for a failed statement.
- **Server event**: a `SCHEMA_CHANGE`, `TOPOLOGY_CHANGE`, or `STATUS_CHANGE` fact published to registered connections, with its target vocabulary and payload.
- **Prepared statement metadata**: statement id, bind metadata, result metadata, and the result-metadata id a driver caches between executions.

## Success Criteria *(mandatory)*

### Measurable Outcomes

- **SC-CNP-001**: A client exchanging v5 wire messages completes handshake, authentication, a prepared query, and a paged read without falling back to v4 — verified step by step by the framed test client (no live driver is run; that is the declared evidence gap, not an implicit claim).
- **SC-CNP-002**: One hundred percent of corrupted frames in the negative test set are rejected with a protocol error, and zero statements execute from a rejected frame.
- **SC-CNP-003**: Every traced statement is retrievable by its trace id, and the recorded event count is at least one, in one hundred percent of traced cases including failures.
- **SC-CNP-004**: Every registered connection observes a schema change made by another connection within the same test step, with no event delivered to a connection that did not register.
- **SC-CNP-005**: A driver that re-executes a prepared statement one hundred times receives metadata exactly once when the result shape is unchanged, and metadata plus `METADATA_CHANGED` on every execution after the shape changes.
- **SC-CNP-006**: Every unsupported capability in the profile produces a protocol error naming it; a probe suite that exercises each one finds zero silent successes.
- **SC-CNP-007**: The existing v4 suite and the full conformance gate pass unchanged, in the same run that proves v5.

## Assumptions

- The engine's statement semantics (schema, storage, replication, consistency, LWT) are owned by `002`/`005` and are not re-specified here; this feature only changes how they are carried, tracked, and reported.
- Drivers treat the result-metadata id as opaque and compare it only for equality; the exact digest function is therefore an implementation choice that must be documented, not a compatibility requirement.
- Trace retention is a bounded in-memory budget sized for debugging, not for audit; operators needing durable traces use the product's observability surface instead.
- Topology/status events are meaningful only where membership is observable in-process; a deployment expecting gossip-driven events is out of scope and must be told so.
- `snappy` is out of scope by decision (no dependency is added for it); a client requiring it is a documented incompatibility, not a defect to paper over.
- The classification-gated dialect remains a first-binary compatibility surface; it will not grow v5, tracing, or compression as part of this feature.
