# Tasks: Cassandra CQL Native Protocol Fidelity

**Input**: Design documents from `/specs/024-cassandra-native-protocol/`

**Prerequisites**: [plan.md](plan.md), [spec.md](spec.md), [research.md](research.md),
[data-model.md](data-model.md), [contracts/](contracts/), [quickstart.md](quickstart.md)

**Retro-specified feature — read this first.** The v5 wire surface, LZ4 framing,
tracing, warnings, events and prepared-metadata caching **already ship** in
`crates/handler-cassandra`. Research cross-verification found a small number of
real defects (F-1 type-id off-by-one, F-2 unadvertised `PAGE_UNIT`, F-5
aggregation byte budget, F-4/F-6 version report) plus a set of FRs that are
implemented but lack a **named** test. Most tasks below are therefore
**evidence/closure tasks**: the test is the deliverable, and the code change is
either the defect fix or empty. A task is complete only when its named test
exists and passes; green-on-the-first-run is expected for evidence tasks and is
not a reason to skip the test.

**Tests**: Mandatory. This repository's rule — and FR-CNP-080 — is that every
requirement is covered by a named passing test, and a failing/regression test
precedes each behaviour change. Test tasks are written first in each phase.

**Count**: 73 tasks (T001–T060, the `Txxxa`/`Txxxb` insertions the analyze gate added, `T010b`, and the converge round's T061–T062).

**Organization**: Phases follow dependency order, not the spec's story order
where the two disagree. Phase 2 is the shared wire table that every result
surface depends on (the W-1 defect); the rest are the spec's user stories in
priority order.

## Format: `[ID] [P?] [Story] Description`

- **[P]**: can run in parallel — different files, no dependency on an incomplete task
- **[Story]**: `US1`–`US7` for user-story phases only; Setup, Foundational and Polish carry no story label
- Every task names the file it touches

## Path Conventions

Cargo workspace root is `server/`. All implementation paths are relative to it:

- `crates/handler-cassandra/src/*.rs` — the handler and its modules
- `crates/handler-cassandra/tests/native_protocol.rs` — the wire suite (duplex harness, no TCP listener)
- `crates/handler-cassandra/tests/engine_crud.rs` — engine-level harness (no wire)
- `crates/conformance/tests/compat_wire_handlers_complete.rs` — legacy no-engine dialect
- `docs/cassandra/native-protocol.md`, `docs/cassandra/limitations.md`, `CHANGELOG.md`

**Constitution constraints that shape the order** (`.specify/memory/constitution.md`):
no new engine, storage path, executor, auth store or listener (FR-CNP-073); no
fsync or blocking durability work is introduced, so no blocking-pool task
exists; the only synchronous CPU work stays inside the already-bounded
`V5_MAX_PAYLOAD` (128 KiB) envelope. Any task that needs a new dependency, a new
storage path, or a blocking call is **out of order** and must be re-planned, not
implemented.

---

## Phase 1: Setup (Evidence baseline and shared wire-test helpers)

**Purpose**: establish what the suite proves *today*, and give the later phases
the decode helpers they need. No production code is touched in this phase.

- [X] T001 Record the pre-change baseline by running both commands in `specs/024-cassandra-native-protocol/quickstart.md` (`cargo test -p spacestorage-handler-cassandra`, `cargo test -p spacestorage-handler-cassandra --test native_protocol`) and note the current test counts and names in the working notes — the counts are the "before" side of every later evidence claim
- [X] T002 Extend the `Rows` struct in `crates/handler-cassandra/tests/native_protocol.rs` with `types: Vec<i16>` and populate it in `decode_rows_body` from the value `read_option` already returns (it is currently discarded), so metadata type ids become assertable
- [X] T003 Add a `[string multimap]` reader `decode_supported(body: &[u8]) -> Vec<(String, Vec<String>)>` in `crates/handler-cassandra/tests/native_protocol.rs`, mirroring `frame::write_string_multimap` in `crates/handler-cassandra/src/frame.rs`
- [X] T004 Add an `OPTIONS` probe helper `options_probe(version: u8) -> Frame` in `crates/handler-cassandra/tests/native_protocol.rs` that sends one unframed `OPTIONS` envelope with an arbitrary version byte (so v3/v4/v5/v6 can all be probed) and returns the reply
- [X] T005 Add `assert_protocol_error_naming(frame: &Frame, needles: &[&str])` in `crates/handler-cassandra/tests/native_protocol.rs`: asserts opcode `ERROR`, code `0x000A` (`PROTOCOL_ERROR`) and that the message contains every needle — the shared assertion for the refusal rule (FR-CNP-070)

**Checkpoint**: helpers compile; the existing suite is still green and its counts are recorded.

---

## Phase 2: Foundational (W-1 — the shared wire type-id table)

**Purpose**: `native.rs`'s `TYPE_*` table is wrong from Timestamp through
Duration (research F-1), so **every** `ROWS`/`PREPARED` metadata block on **both
v4 and v5** hands a stock driver an id it rejects (`python-driver`:
`Unknown data type code 0x000A … Have to skip entire result set`). This is
foundational, not a story: every later phase decodes metadata.

**Independent Test**: `cargo test -p spacestorage-handler-cassandra --lib native`
plus the new wire test decode a typed row using ids read from the protocol table
and get rows back.

### Tests first (expected to FAIL before T010)

- [X] T006 Rewrite `type_ids_match_the_protocol_table` in `crates/handler-cassandra/src/native.rs` against the authoritative table: `Int 0x0009`, `Timestamp 0x000B`, `Uuid 0x000C`, `Text 0x000D`, `Varint 0x000E`, `Timeuuid 0x000F`, `Inet 0x0010`, `Date 0x0011`, `Time 0x0012`, `Smallint 0x0013`, `Tinyint 0x0014`, `Duration 0x0015` (today it asserts `Text == 0x000C`, i.e. it shares the server's misreading)
- [X] T007 Add `no_type_maps_to_the_unassigned_0x000A` in `crates/handler-cassandra/src/native.rs`: enumerate every `CqlType` variant through `type_id` and assert none returns `0x000A` (the id is absent from the published wire table and is only Java's legacy text alias; clients never send type ids, so the invariant is emit-side only — FR-CNP-045)
- [X] T008 Add the wire regression test `typed_rows_decode_with_protocol_type_ids` in `crates/handler-cassandra/tests/native_protocol.rs`: `CREATE TABLE` with `timestamp, text, uuid, inet, date, duration` columns, `INSERT`, `SELECT`, then assert `Rows.types == [0x000B, 0x000D, 0x000C, 0x0010, 0x0011, 0x0015]` written as **literals from the protocol table**, never as `native::TYPE_*` constants (sharing the server's table is exactly the blind spot FR-CNP-081 names). Leave `duration` null if binding a duration literal is awkward — the metadata id is what is asserted. Run it on a v5 session and on a v4 session
- [X] T009 Extend `negotiate_authenticate_and_run_cql` in `crates/handler-cassandra/tests/native_protocol.rs` to assert the v4 metadata ids it decodes (at minimum `id` as `0x0009` and `v` as `0x000D`) so FR-CNP-071's v4 blast radius is pinned by an assertion, not by luck

### Implementation

- [X] T010 (FR-CNP-045) Shift `TYPE_TIMESTAMP` … `TYPE_DURATION` to `0x000B` … `0x0015` in `crates/handler-cassandra/src/native.rs`, leave `0x000A` unassigned with a comment naming it the legacy text alias, and keep `0x0000`–`0x0009`, `0x0020`–`0x0022`, `0x0030`/`0x0031` untouched
- [X] T010b (FR-CNP-045) Align the second, dead copy of the same table: `crates/types/src/cql.rs::CqlType::protocol_id` still maps `Text => 0x000A`, omits `0x000D`, and shifts `Uuid`/`Timestamp` the same way. It is unused today, but it is `pub` in a library crate and would resurrect the defect the moment someone calls it. Fix the values to match `native::type_id` and add the unit test `protocol_id_matches_the_wire_table` beside it, asserting `Text == 0x000D` and that no variant yields `0x000A`
- [X] T011 (FR-CNP-021/071) Re-run the v4 suite in `crates/handler-cassandra/tests/native_protocol.rs` (`cargo test -p spacestorage-handler-cassandra --test native_protocol`) and confirm T008/T009/the existing v4 tests are green — no v4 opcode, option encoding, error, prepared statement or paging behaviour changes (FR-CNP-071)

**Checkpoint**: both v4 and v5 typed rows decode with protocol-table ids; `0x000A` is provably never emitted.

---

## Phase 3: User Story 1 — A stock driver speaks v5 and gets real rows (Priority: P1) 🎯 MVP

**Goal**: the unframed handshake, `SUPPORTED` that advertises what is actually
served (including `PAGE_UNIT`), the v5 option block with real validation, and a
byte budget a conforming client can both discover and not misuse.

**Independent Test**: `cargo test -p spacestorage-handler-cassandra --test native_protocol` — a v5 session that reads `SUPPORTED` (v4 and v5 listed, `lz4` only, `PAGE_UNIT: ROWS, BYTES`), starts up with `KEYSPACE`, and runs a paged read.

### Tests for User Story 1 (write first)

- [X] T012 [US1] `startup_truncated_map_is_refused` in `crates/handler-cassandra/tests/native_protocol.rs`: a `STARTUP` body with a short count larger than the entries present, a body cut mid-key, and a count smaller than the pairs present are all refused with `PROTOCOL_ERROR` (FR-CNP-003). Implementation note: `parse_startup` must reject trailing pairs (`off != body.len()`), so a short count is a protocol error, not a silently smaller map
- [X] T001b [Foundational] Extend the `Node`/`Nodes` harness in `crates/handler-cassandra/tests/native_protocol.rs`: store the `Arc<CassandraEngine>` and the shared `Arc<RwLock<ContainerCatalog>>` beside `client`, and add `connect(&self) -> Client` that builds a **second** `CassandraHandler` over the same engine and catalog and drives it over a fresh `tokio::io::duplex`. `CassandraHandler::serve(self, …)` consumes the handler, so a second connection cannot reuse the first instance — build one per connection. T013, T039, T040, T040b and T041 depend on it; do not duplicate the spawn logic per test
- [X] T013 [US1] `startup_keyspace_selects_the_session_keyspace` in `crates/handler-cassandra/tests/native_protocol.rs` (W-3, FR-CNP-005; `KEYSPACE` is a Cassandra extension, so this pins this build's behaviour, not protocol conformance): `STARTUP {CQL_VERSION, DRIVER_NAME, DRIVER_VERSION, KEYSPACE}` → auth → an unqualified `SELECT … FROM <table>` resolves in that keyspace with no `USE`
- [X] T013b [US1] `duplicate_startup_option_uses_the_last_value` in `crates/handler-cassandra/tests/native_protocol.rs` (spec edge case): `STARTUP` with two `COMPRESSION` entries (lz4, then snappy) and with two `KEYSPACE` entries; the repeated key must behave as Cassandra's map decode — the **last** value wins and is validated — so change the `.find(…)` lookups in `handler.rs` to last-occurrence lookups. Until this lands the code takes the first, which the test must show as a failure first
- [X] T014 [US1] `handshake_replies_are_unframed` in `crates/handler-cassandra/tests/native_protocol.rs` (FR-CNP-004): at v5, `AUTHENTICATE` arrives as a plain envelope (no 3-byte frame header, `0x85` version byte); the client's `AUTH_RESPONSE` and the server's `AUTH_SUCCESS`/`READY` are already inside the v5 frame layout (the spec switches after the `AUTHENTICATE` response); the first post-`READY` `QUERY` round-trips through `WireCodec`; a `STARTUP` naming an unserved major (v6) yields an unframed `0x84` `PROTOCOL_ERROR`; and a structurally malformed v5 `STARTUP` body yields an unframed `0x85` `PROTOCOL_ERROR`, because the error reply echoes the request major
- [X] T015 [US1] `custom_payload_is_parsed_then_dropped` in `crates/handler-cassandra/tests/native_protocol.rs` (FR-CNP-055, capability row `Partial`): a `[bytes map]` with two keys on `QUERY`, `PREPARE`, `EXECUTE` and `BATCH` keeps the message in sync (the statement still executes), and the reply carries no custom-payload bytes and no `0x04` reply flag
- [X] T016 [US1] `serial_consistency_is_validated` in `crates/handler-cassandra/tests/native_protocol.rs` (FR-CNP-034, capability row `Partial`): `SERIAL` and `LOCAL_SERIAL` are accepted (result unchanged), any other code is refused with a `PROTOCOL_ERROR` naming the value
- [X] T017 [US1] `non_positive_page_size_is_refused` in `crates/handler-cassandra/tests/native_protocol.rs` (FR-CNP-032): `0` is refused with "The page size cannot be 0" and a negative `[int]` is refused; the flag being absent means no paging
- [X] T018 [US1] `frame_final_partial_envelope_is_buffered_not_executed` in `crates/handler-cassandra/src/framing.rs` (FR-CNP-012/013): pin that `split_envelopes` keeps a short envelope in `pending_envelopes` and that an envelope declaring a body above `MAX_BODY_LEN` is a `FrameError::Protocol`
- [X] T019 [US1] `supported_advertises_page_unit_rows_and_bytes` in `crates/handler-cassandra/tests/native_protocol.rs` (W-9, FR-CNP-002): `OPTIONS` at v5 yields `PAGE_UNIT` containing `ROWS` **and** `BYTES`; `OPTIONS` at v4 yields `ROWS` only (the v4 spec has neither `0x400` nor `PAGE_UNIT`)
- [X] T020 [US1] `byte_budget_on_aggregation_is_refused` in `crates/handler-cassandra/tests/native_protocol.rs` (W-9, FR-CNP-031): `SELECT count(*) FROM ks.t` with `0x404` is refused with `INVALID` and the message "Paging in bytes cannot be specified for aggregation queries"; the single aggregate row is not a licence to ignore the budget
- [X] T021 [US1] `page_size_in_bytes_without_page_size_flag_is_not_byte_paging` in `crates/handler-cassandra/tests/native_protocol.rs` (spec edge case ↔ `contracts/header-flags-query-options.md`): `0x400` without `0x04` must leave paging disabled and must not consume a size — the reply is a full result with no `Has_more_pages`. The field-level decode assertion (`page_size_bytes == None`, `page_size == None`) belongs in a `#[cfg(test)]` unit test inside `crates/handler-cassandra/src/native.rs`, next to `read_query_options` (it is private)
- [X] T022 [US1] `cql_version_and_native_protocol_version_are_consistent` in `crates/handler-cassandra/tests/native_protocol.rs` (W-8, FR-CNP-074): read `system.local`, assert `cql_version == "3.4.6"` **and** equals the `CQL_VERSION` value returned by that same connection's `SUPPORTED`, and assert `native_protocol_version == "5"` (the highest served version, matching Java `ProtocolVersion.CURRENT.asInt()`)

### Implementation for User Story 1

- [X] T023 [US1] (FR-CNP-002) Add `PAGE_UNIT` to `encode_supported` in `crates/handler-cassandra/src/frame.rs`: `ROWS` always, `BYTES` only when the request major is ≥ 5. Do **not** touch `encode_supported_v4_only` (US7 pins its body)
- [X] T024 [US1] Refuse a byte budget on an aggregation query in `crates/handler-cassandra/src/exec.rs::select`, before the `is_aggregate` dispatch into `aggregate()`, with `CassandraError::Invalid("Paging in bytes cannot be specified for aggregation queries")` — the engine path, so every caller inherits the refusal
- [X] T024b [US1] Enforce FR-CNP-001 on the engine path in `crates/handler-cassandra/src/handler.rs::native_reply`: reject every opcode whose `frame.version & 0x7f` is not `VERSION_V4`/`VERSION_V5` (W-12) with `protocol_error(supported_versions_message(major))` before the `match`. Keep the existing v4 fallback for that refusal envelope (`0x84`), because an unknown major gets the layout it can decode; delete only the fall-through that lets an unknown major be *handled*. Leave the legacy no-engine path alone (FR-CNP-072)
- [X] T025 [US1] (FR-CNP-030) In `crates/handler-cassandra/src/native.rs::read_query_options`, add a comment pinning that `QF_PAGE_SIZE_BYTES` is only meaningful together with `QF_PAGE_SIZE` (`0x404`) because the extension adds no fields of its own — no behaviour change, guarded by T021
- [X] T026 [US1] (FR-CNP-074) Set `NATIVE_PROTOCOL_VERSION = "5"` in `crates/handler-cassandra/src/system.rs` and make the CQL version string single-sourced (one `pub const` consumed by both `frame.rs::encode_supported`/`encode_supported_v4_only` and `system.rs`) so the two endpoints cannot drift; the equality is asserted end to end by T022, so do not add a unit test that compares the constant to itself — instead comment both call sites as the single source
- [X] T027 [US1] (FR-CNP-030/031) Extend `v5_page_size_in_bytes_limits_the_page_by_size` in `crates/handler-cassandra/tests/native_protocol.rs` to read `SUPPORTED` first and only send `0x404` when `BYTES` is advertised — the test becomes a conforming client instead of one that knows the extension by heart. Add a second case with a budget smaller than one encoded row (e.g. `10` bytes) and assert exactly one row plus a non-null `paging_state`: FR-CNP-031's "always returns at least one row" is otherwise untested
- [X] T028 [US1] `batch_option_validation_is_shared` in `crates/handler-cassandra/tests/native_protocol.rs` (W-5, FR-CNP-038): `BATCH` with page size `0`, a negative page size, and a bad `Serial_consistency` produces the same named errors as `QUERY`; a logged/unlogged/counter batch with valid options still applies the concatenated value array

**Checkpoint**: US1 alone is a working, discoverable v5 session — handshake, options, versions consistent, byte paging advertised and refused where Cassandra refuses it.

---

## Phase 4: User Story 2 — Compression is negotiated truthfully (Priority: P1)

**Goal**: LZ4 frames whose declared lengths always describe the bytes actually
sent, with decompression bounded by that declaration and a hostile frame refused
rather than trusted.

**Independent Test**: `cargo test -p spacestorage-handler-cassandra --test native_protocol` — negotiate LZ4, verify a stored-raw frame and a compressed frame, then a lying-length frame that must end the connection.

### Tests for User Story 2 (write first)

- [X] T029 [US2] `hostile_uncompressed_length_is_refused` in `crates/handler-cassandra/src/framing.rs` (W-2, FR-CNP-023): two cases. **(a) v5**: build an 8-byte-header frame whose `uncompressed length` exceeds what the LZ4 block can produce, assert `FrameError::Protocol`, and state in a comment that `lz4_flex`'s `expected` parameter is the bound (allocation is not observable from a test). **(b) v4 legacy compressed body**: `decode_v4_compressed` reads a big-endian `[int]` uncompressed length with no upper bound, so a client can ask for up to 2 GiB before decompression runs — build such a frame and assert `FrameError::Protocol` once the T033a guard lands
- [X] T030 [US2] `compressed_header_lengths_describe_the_bytes_sent` in `crates/handler-cassandra/src/framing.rs` (FR-CNP-015/022): for a payload that shrinks, `compressed_len == payload.len()` and `uncompressed_len == original.len()`; for one that does not, `uncompressed_len == 0` and the payload is the original bytes verbatim — no ratio or length claim may disagree with the wire
- [X] T030b [US2] `crc32_matches_the_protocol_known_answer` in `crates/handler-cassandra/src/framing.rs` (W-12, FR-CNP-010/011): pin the CRC32 construction (seed bytes `FA 2D 55 CA` then payload) and the CRC24 header construction against known-answer vectors derived independently of this crate's encoder — compute them with Cassandra's `Crc.java` algorithm or a second implementation, and record the vectors and their derivation in `research.md` as part of this task
- [X] T031 [US2] `v5_hostile_compressed_frame_ends_the_connection` in `crates/handler-cassandra/tests/native_protocol.rs`: after LZ4 negotiation, write a frame with a lying `uncompressed length`, then assert the shape T033b requires — a decodable `PROTOCOL_ERROR` frame followed by EOF, never a silent close — and that no statement executed. Do not use `recv_framed`'s `.expect` path for a reply the server is not obliged to frame
- [X] T032 [US2] (FR-CNP-014) `v5_reply_stored_raw_when_compression_does_not_shrink` in `crates/handler-cassandra/tests/native_protocol.rs`: the stored-raw case is a **reply-side** decision, so it must be pinned on a reply — insert a pseudo-random 4 KiB blob, `SELECT` it back, and assert the reply frame has `uncompressed_len == 0` and carries the envelope verbatim. A request-side incompressible payload proves nothing about how the server framed its answer. Leave `v5_with_lz4_negotiates_compression` alone

### Implementation for User Story 2

- [X] T033 [US2] (FR-CNP-023) If T029 fails, bound the allocation in `Compression::decompress` in `crates/handler-cassandra/src/framing.rs` by the declared uncompressed length and `V5_MAX_PAYLOAD` (no new dependency, no `lz4_flex` configuration change) — W-2 is a proof obligation, so the v5 half is empty when the proof holds
- [X] T033a [US2] (FR-CNP-023) Reject `expected as usize > MAX_BODY_LEN` in `crates/handler-cassandra/src/framing.rs::decode_v4_compressed` **before** calling `decompress`, so a pre-auth v4 compressed body cannot ask `lz4_flex::block::decompress` for a multi-gigabyte `Vec::with_capacity`; this is the v4 half of T029, which does not already hold

- [X] T033b [US2] Fix and pin the reply shape for a frame-integrity failure (FR-CNP-013) in `crates/handler-cassandra/src/handler.rs::serve_engine`: today the decode error is written as a bare `VERSION_V4` envelope in the middle of a framed stream and the connection closes. FR-CNP-013 requires the frame to be **rejected with a protocol error**, so encode `PROTOCOL_ERROR` with the codec currently in force — framed v5 after negotiation, plain v4 before it — then close; a silent close is not an option because it loses the required refusal. Record the chosen order (error frame, then EOF) in `docs/cassandra/limitations.md`; T031 asserts exactly that

**Checkpoint**: no v5 frame can exceed `V5_MAX_PAYLOAD` (128 KiB) and no v4 compressed body can be expanded past `MAX_BODY_LEN` before allocation; no frame is accepted with a length it did not send.

---

## Phase 5: User Story 3 — Tracing a statement produces real trace data (Priority: P1)

**Goal**: every traced statement, including a failing one, is retrievable by its
trace id with at least one event, inside a bounded store that never fabricates
an entry.

**Independent Test**: `cargo test -p spacestorage-handler-cassandra` — traced success and traced failure each yield one session row plus ≥ 1 event row; a store of capacity 2 evicts the oldest and the newest stays intact.

### Tests for User Story 3 (write first)

- [X] T034 [US3] (W-11) `traced_failed_statement_records_the_error` in `crates/handler-cassandra/tests/native_protocol.rs` (FR-CNP-051, spec edge case): a traced statement with a syntax error still returns a trace id, and `system_traces.events` for that id carries the error text; the session row records request text, command, coordinator, start time and duration (there is no separate outcome column — the terminal event carries it)
- [X] T034b [US3] (W-12, FR-CNP-033) `default_timestamp_yields_to_using_timestamp` in `crates/handler-cassandra/tests/native_protocol.rs` (FR-CNP-033): one insert with the `0x20` default timestamp and `USING TIMESTAMP 1000`, then a read that proves the stored write timestamp is 1000, not the option's value
- [X] T035 [P] [US3] `trace_store_evicts_oldest_and_never_fabricates` in `crates/handler-cassandra/src/trace.rs` (W-11, FR-CNP-052, capability row "Persistent traces across restart: Unsupported"): with `TraceStore::new(2)`, insert three sessions, assert the oldest is gone, the two newest are intact, and an unknown id returns nothing rather than a synthesized row
- [X] T036 [US3] `traced_query_records_client_as_zero_address` in `crates/handler-cassandra/tests/native_protocol.rs` (FR-CNP-053): a new test that mirrors `traced_query_records_system_traces_rows` to assert `client == "0.0.0.0"` (the duplex peer has no address) and `coordinator == "127.0.0.1"` (`NodeIdentity::single_node`), with event count ≥ 1 — the documented limitation, pinned instead of assumed

**Checkpoint**: SC-CNP-003 holds for success and failure; eviction is proven, not described.

---

## Phase 6: User Story 4 — Registered clients receive events (Priority: P2)

**Goal**: `REGISTER` validates its values, schema and in-process-peer events reach
only registered connections, and a stalled reader loses events instead of
stalling anyone.

**Independent Test**: `cargo test -p spacestorage-handler-cassandra` — register on one connection, DDL on another, observe the event; a stalled reader does not delay a third connection.

### Tests for User Story 4 (write first)

- [X] T037 [US4] (W-11) `register_rejects_unknown_event_type` in `crates/handler-cassandra/tests/native_protocol.rs` (FR-CNP-060): `schema_change` (mixed case) is accepted and normalised, an unknown value is a `PROTOCOL_ERROR` naming it, and a mixed list with one bad value is refused whole
- [X] T038 [P] [US4] `lagging_event_reader_gets_lagged_and_keeps_receiving` in `crates/handler-cassandra/tests/engine_crud.rs` (W-6, FR-CNP-064): subscribe via `CassandraEngine::subscribe_events`, emit more than the 128-slot capacity, assert the first `recv` is `Err(RecvError::Lagged(_))` and the next succeeds. This pins the bus contract only; it does not claim coverage of the connection-level `Lagged` arm
- [X] T039 [US4] `stalled_event_reader_does_not_delay_other_connections` in `crates/handler-cassandra/tests/native_protocol.rs` (W-6, FR-CNP-063/SC-CNP-004): register on connection A and never read it; run 20 DDL statements on connection B under a bounded timeout; assert B completes in order and A's socket is still writable afterwards. Do not claim `Lagged` coverage here — the connection-level arm stays untested until a harness can force it, and `docs/cassandra/native-protocol.md` must say so
- [X] T040 [US4] `attach_peer_emits_new_node_and_up` in `crates/handler-cassandra/tests/native_protocol.rs` (W-6, FR-CNP-062, capability row `Partial`): after `REGISTER` for `TOPOLOGY_CHANGE`/`STATUS_CHANGE`, attach an in-process peer and assert `NEW_NODE` and `UP` on stream `-1`; assert no `DOWN` or `REMOVED_NODE` is pushed for that peer within the test window
- [X] T040b [US4] `every_schema_change_kind_is_pushed` in `crates/handler-cassandra/tests/native_protocol.rs` (FR-CNP-061): create/alter/drop a keyspace **and** a table on connection B, assert one `SCHEMA_CHANGE` per operation on stream `-1` with the protocol's target vocabulary (`KEYSPACE`/`TABLE`, `CREATED`/`UPDATED`/`DROPPED`)
- [X] T041 [US4] `events_only_go_to_registered_connections` in `crates/handler-cassandra/tests/native_protocol.rs` (SC-CNP-004): a second, unregistered connection sees no `EVENT` while its own request/reply traffic stays in order

**Checkpoint**: event delivery is bounded, targeted and honest about what this build can observe.

---

## Phase 7: User Story 5 — Warnings reach the client (Priority: P2)

**Goal**: warnings appear exactly where the build answers approximately, in the
protocol's order relative to a trace id.

**Independent Test**: `cargo test -p spacestorage-handler-cassandra --test native_protocol` — unkeyed `count(*)` warns, a keyed read does not, `ALLOW FILTERING` warns, and a traced warning puts the uuid first.

### Tests for User Story 5 (write first)

- [X] T042 [US5] (W-11) `keyed_read_carries_no_warning` in `crates/handler-cassandra/tests/native_protocol.rs` (FR-CNP-054, scenario 2): a fully keyed `SELECT` reply has no `0x08` header flag and no warning bytes, so the flag is not always-on noise
- [X] T043 [US5] (W-11) `allow_filtering_carries_a_warning` in `crates/handler-cassandra/tests/native_protocol.rs` (FR-CNP-054): `SELECT … WHERE <non-key> ALLOW FILTERING` sets the flag and carries a warning string; this branch of `statement_warnings` is currently uncovered by name
- [X] T044 [US5] `trace_id_precedes_warnings` in `crates/handler-cassandra/tests/native_protocol.rs` (FR-CNP-050/054, research D-09): a traced unkeyed aggregation reply decodes as `[uuid]` trace id **then** `[string list]` warnings in that order, with both header flags set

**Checkpoint**: the `WARNING` channel is proven in both directions and in the right byte order.

---

## Phase 8: User Story 6 — Prepared statements and metadata caching stay correct (Priority: P2)

**Goal**: the metadata id is stable for an unchanged shape across `PREPARE` and
`EXECUTE` (including fully qualified tables), always resent when stale or null,
and never trusted for LWT.

**Independent Test**: `cargo test -p spacestorage-handler-cassandra --test native_protocol` — prepare/execute with matching, mutated and null ids, a fully qualified table, an unknown id, and a prepared LWT.

### Tests for User Story 6 (write first)

- [X] T045 [US6] `prepare_keyspace_is_honoured` in `crates/handler-cassandra/tests/native_protocol.rs` (W-4, FR-CNP-036): v5 `PREPARE` with flags `0x01` plus a keyspace prepares an unqualified table in that keyspace, and the following `EXECUTE` (no keyspace) succeeds
- [X] T046 [US6] `prepared_fully_qualified_id_matches_at_execute` in `crates/handler-cassandra/tests/native_protocol.rs` (FR-CNP-044, SC-CNP-005): `PREPARE SELECT … FROM ks.t`, decode the id from `PREPARED`, then ten `EXECUTE`s with that id and `SKIP_METADATA`; every reply has `META_NO_METADATA`, sets neither `METADATA_CHANGED` nor a metadata block, and returns identical rows. Then `ALTER TABLE … ADD` a column to a prepared `SELECT *`, re-`EXECUTE` with the **old** id, and assert full metadata plus `METADATA_CHANGED` plus a different `[short bytes]` id (FR-CNP-041, SC-CNP-005: the id must change when the shape changes) — the "permanently stale" failure mode and its inverse
- [X] T046b [US6] (W-12, FR-CNP-043) `lwt_result_always_carries_metadata` in `crates/handler-cassandra/tests/native_protocol.rs` (FR-CNP-043): `PREPARE` an `INSERT … IF NOT EXISTS`, take the id from `PREPARED`, `EXECUTE` twice with that id plus `SKIP_METADATA`; both replies carry full `[applied]` metadata and neither sets `METADATA_CHANGED`. Then `EXECUTE` with a deliberately stale id and assert full metadata **and still no `METADATA_CHANGED`** — FR-CNP-043 and CASSANDRA-13992 forbid caching `[applied]` metadata, and `handler.rs` enforces `!lwt`
- [X] T046c [US6] (W-12, FR-CNP-042) `null_metadata_id_returns_full_metadata` in `crates/handler-cassandra/tests/native_protocol.rs` (FR-CNP-042): an `EXECUTE` whose `[bytes]` metadata id is null (length `-1`) returns full metadata and `METADATA_CHANGED`, independently of the null case in `v5_execute_reports_stale_result_metadata`
- [X] T047 [US6] `unknown_prepared_id_is_unprepared` in `crates/handler-cassandra/tests/native_protocol.rs` (FR-CNP-037): an `EXECUTE` with an id the engine never issued returns `UNPREPARED (0x2500)` carrying that exact id, on v4 and v5
- [X] T048 [US6] `metadata_changed_id_follows_the_paging_state` in `crates/handler-cassandra/tests/native_protocol.rs` (FR-CNP-040): with both `HAS_MORE_PAGES` and `METADATA_CHANGED` set, the new `[short bytes]` id is decoded **after** the paging state and **before** the column specs
- [X] T049 [US6] `statement_without_result_columns_has_no_metadata_id` in `crates/handler-cassandra/tests/native_protocol.rs` (spec edge case): DDL and plain `INSERT` return no `METADATA_CHANGED` and no fabricated id

**Checkpoint**: a driver's cached metadata is never trusted when it should not be, and never invalidated when it should not be.

---

## Phase 9: User Story 7 — The legacy dialect stays honest (Priority: P3)

**Goal**: the classification-gated (no-engine) path advertises exactly the one
capability it serves.

**Independent Test**: `cargo test -p spacestorage-conformance --test compat_wire_handlers_complete` — `OPTIONS` yields `PROTOCOL_VERSIONS: 4/v4` only, no `COMPRESSION`, no `PAGE_UNIT`.

### Tests for User Story 7 (write first)

- [X] T050 [US7] Add `wire_cassandra_legacy_supported_advertises_v4_only` in `crates/conformance/tests/compat_wire_handlers_complete.rs` (W-7, FR-CNP-072): send `OPTIONS` to `CassandraHandler::with_demo` over the duplex pipe, decode the multimap, assert `PROTOCOL_VERSIONS == ["4/v4"]`, **no** `COMPRESSION` key and **no** `PAGE_UNIT` key. Add a local multimap reader rather than changing the shared `cass_handshake` helper (it is used by the two cassandra tests in the same file)
- [X] T051 [US7] (FR-CNP-072) Extend the **existing** `wire_cassandra_native_v5_must_smoke` in `crates/conformance/tests/compat_wire_handlers_complete.rs` (do not add a second test of that name): keep the unframed-v5-envelope quirk working and assert the reply is a plain v4-layout envelope — `0x85` version byte (the reply echoes the request major; `0x84` only if the request were v4), no 3-byte frame header — documenting in the test that this is a compatibility quirk of the no-engine path and not a v5 capability claim (FR-CNP-072)

**Checkpoint**: the one path that could silently lie about v5 is pinned by an assertion on its advertisement body.

---

## Phase 10: Polish & Cross-Cutting Concerns

**Purpose**: the honesty documents that must move **in the same change** as the
behaviour (FR-CNP-082), the refusal probe suite (SC-CNP-006), the constitution
audit (FR-CNP-073), the W-10 follow-up note, and the gates.

- [X] T052 [P] (FR-CNP-082) Update `docs/cassandra/native-protocol.md`: correct the `crc24` comment (MSB-first shift, not "least-significant first") and state that the checksums have a known-answer vector only once T030b lands; describe the wire suite as a duplex harness, not a socket; add `PAGE_UNIT` to the `SUPPORTED` table (`ROWS`, plus `BYTES` on v5) and state that `Page_size_in_bytes` (`0x400`) is a **Cassandra 6.0 extension carried inside v5 framing**, gated on that advertisement; document the corrected type-id table (`0x000A` unassigned, `Timestamp..Duration` = `0x000B..0x0015`); document `native_protocol_version = 5`; document the aggregation refusal and the `0x404` requirement; state that a frame-final partial envelope is buffered because envelopes may span frames (FR-CNP-012)
- [X] T053 [P] (FR-CNP-082) Update `docs/cassandra/limitations.md`: one line per capability-profile row that is not `Implemented` — topology/status events are in-process only (no `DOWN`/`REMOVED_NODE`, no gossip), custom payloads are parsed then dropped, `Serial_consistency` is validated but behaviour-neutral, traces are in-memory and record `client` as `0.0.0.0`, `now_in_seconds` is refused, `snappy` is refused, v3/v6 are refused, the event-lag drop policy deviates from Cassandra's per-channel backpressure, and no live third-party driver is run in CI (FR-CNP-081)
- [X] T054 [P] **Draft** the workflow entry for `CHANGELOG.md` in the final report for the main agent to append — subagents do not touch the changelog (AGENTS.md). It covers the type-id fix, `PAGE_UNIT`, the aggregation refusal, the version-report fix, the new named tests and the docs move, and it **amends** the existing `## 2026-12-02 — specs/024-cassandra-native-protocol` entry rather than adding a second one
- [X] T055 W-10: record the 002 follow-up without editing `specs/002-*`. Verify `specs/024-cassandra-native-protocol/contracts/002-reconciliation.md` still describes the shipped behaviour, add a "superseded by 024" pointer for the two stale 002 rows to `docs/cassandra/limitations.md`, and name the 002-owner follow-up in the T054 changelog entry — this item stays a documentation note, never a code task
- [X] T056 (FR-CNP-020/035/060) `unsupported_capabilities_are_refused_by_name` in `crates/handler-cassandra/tests/native_protocol.rs` (SC-CNP-006, FR-CNP-070): one probe per refusal, each asserting the protocol's error form naming the value and **zero** silent successes — `COMPRESSION: snappy` at `STARTUP`, a v3 `OPTIONS`, a v6 `OPTIONS`, `now_in_seconds`, an unknown `REGISTER` value, page size `0`, and a bad `Serial_consistency`; a byte budget on an aggregation is probed here for a named `INVALID` (`0x2200`) refusal, not for `0x000A`
- [X] T057 Constitution/scope audit (FR-CNP-073): confirm no new dependency in `crates/handler-cassandra/Cargo.toml` or the workspace `Cargo.toml`, no new listener/port, no new engine, executor or auth store, and no fsync/blocking call added on the request path; record the audit result in the T054 changelog entry
- [X] T058 Definition-of-Done evidence sweep (FR-CNP-080): walk every capability-profile row in `spec.md` and confirm each cites a named passing test or a documented-refusal probe from T056. Any row still uncovered is reported as uncovered — do not tick it, and do not add a test that asserts the server's own behaviour as if it were the protocol's. As part of this sweep, update the two rows that today read as a defect (`v5 type ids` → `Implemented` with `typed_rows_decode_with_protocol_type_ids`, and byte paging → `Implemented` with `v5_page_size_in_bytes_limits_the_page_by_size` + the aggregation refusal probe), and only then tick `checklists/requirements.md`'s last box
- [X] T059 (FR-CNP-080) Gate 1: `cargo test -p spacestorage-handler-cassandra` green (lib + `native_protocol` + `engine_crud` + `cluster`); run from the `crates/handler-cassandra` crate (workspace root `Cargo.toml`)
- [X] T060 (FR-CNP-071/080) Gate 2: `cargo test -p spacestorage-conformance` green (the merge gate per AGENTS.md; the `compat_wire_handlers_complete` additions from US7 run here); run from the `crates/conformance` crate (workspace root `Cargo.toml`)

---

## Dependencies & Execution Order

### Phase Dependencies

- **Setup (Phase 1)**: no dependencies; T002–T005 all touch the same file
  (`crates/handler-cassandra/tests/native_protocol.rs`), so they run
  sequentially and none is parallelisable with another
- **Foundational (Phase 2)**: depends on T002 (needs `Rows.types`); **blocks**
  US1, US4, US5, US6 (every assertion that decodes metadata)
- **US1 (Phase 3)**: depends on Phase 2; independent of US2–US7
- **US2 (Phase 4)**: depends on Setup only (framing unit tests need no metadata); can run alongside US1
- **US3 (Phase 5)**: depends on Phase 2 (trace rows carry typed columns)
- **US4 (Phase 6)**: depends on Phase 2 and on US1's `SUPPORTED` only if the
  event test reuses the v5 helper; otherwise independent
- **US5 (Phase 7)**: depends on Phase 2
- **US6 (Phase 8)**: depends on Phase 2
- **US7 (Phase 9)**: depends on nothing but Setup; deliberately runs after US1 so
  T023 has already touched `frame.rs` and T050 proves the v4-only body untouched
- **Polish (Phase 10)**: T052–T055 may start once their behaviour tasks land;
  T056–T058 depend on all phases; T059 then T060 last

### Within Each Story

- Test tasks first and failing before the implementation task they guard:
  T001b precedes T013/T039/T040/T040b/T041; T006/T007/T008/T009 → T010; T019 → T023;
  T020 → T024; T021 → T025; T022 → T026;
  T029/T030 → T033
- Implementation before the re-run/extension that depends on it (T023 before T027;
  T010 before T011)
- Nothing is marked `[X]` on "it already passed" alone — the named test must exist
  and be green

### Parallel Opportunities

- Within Setup nothing is parallel: T002–T005 all edit
  `crates/handler-cassandra/tests/native_protocol.rs`
- T007 (`native.rs` unit) shares the file with T006, so it follows T006; T008
  (`tests/` wire test) is a different file and can be written alongside
- T035 (`src/trace.rs`) and T038 (`tests/engine_crud.rs`) are different files and
  can run in parallel with the `tests/native_protocol.rs` work
- T052, T053, T054 touch three different files and are fully parallel
- US2 can proceed in parallel with US1 after Setup, since it only needs
  `src/framing.rs` and the LZ4 helper

---

## Parallel Example: Phase 10 documentation

```text
Task: "Update docs/cassandra/native-protocol.md with PAGE_UNIT, type ids, version report"
Task: "Update docs/cassandra/limitations.md with every Partial/Unsupported row"
Task: "Draft the specs/024 workflow entry for the final report" (the main agent appends `CHANGELOG.md`)
```

## Parallel Example: tracing evidence

```text
Task: "trace_store_evicts_oldest_and_never_fabricates in crates/handler-cassandra/src/trace.rs"
Task: "traced_failed_statement_records_the_error in crates/handler-cassandra/tests/native_protocol.rs"
```

---

## Implementation Strategy

### MVP first (Phase 1 → 2 → 3)

Phase 1 gives the decode helpers, Phase 2 fixes the defect that makes every row
undecodable by a stock driver, Phase 3 makes v5 discoverable (including the byte
budget) and internally consistent. That sequence alone turns "the suite is green
but no driver could read a timestamp" into "the protocol table is honoured and
advertised". Stop and validate at the Phase 3 checkpoint.

### Evidence, then closure

Phases 4–9 add named tests to behaviour that already ships; if a test fails, it
has found a real defect — fix it inside that phase, do not relax the assertion.
Behaviour-changing tasks: T010 (type ids), T012 (`parse_startup` trailing-pair
check), T013b (duplicate `STARTUP` option last-wins), T023 (`PAGE_UNIT`), T024
(aggregation refusal), T024b (engine-path version guard), T026
(`native_protocol_version`), T033 (v5 allocation, only if T029(a) fails), T033a (v4 allocation bound) and T033b
(frame-integrity reply shape). T025 and T027 are comment/test-only. Everything else in Phases 4–9 adds
named evidence for behaviour that already ships.

### Honesty before completeness

Phase 10 is not optional and not "after the work": FR-CNP-082 requires the docs to
move with the behaviour, T056 requires every refusal to be probed, and T058 is
allowed to report an uncovered row. Marking a `Partial` row `Implemented` without
a test or a refusal probe is the exact failure this feature exists to prevent.

---

## Notes

- **W-10 has no code task by design** — the 002 tree is out of edit scope; T055
  records the follow-up and T053 points readers at the reconciliation note.
- **FR-CNP-045 is emit-side only**: nothing decodes a `[option]` type id from a
  client (column types are only *emitted*), so the requirement states the
  emit-side invariant and T007 pins it. The spec was corrected to drop the
  untestable "accepted on input" clause rather than ship a test that asserts
  nothing.
- **Requirement count**: 49 FRs (001–005, 010–015, 020–023, 030–038, 040–045,
  050–055, 060–064, 070–074, 080–082). `spec.md` and `plan.md` both say 49; do
  not "fix" coverage by deleting a requirement.
- Do not commit, tag or push anything from these tasks; the human applies the
  commit message and the `CHANGELOG.md` entry.

---

## Phase 11: Convergence

**Purpose**: two behaviours the artifacts already state but the shipped code does
not yet honour. Everything else checked against the spec, plan and capability
profile matches the code; the documented deviations (truncated metadata id,
`client = 0.0.0.0`, dropped late events, LZ4-only, in-memory traces, no live
driver, 002 untouched) stay non-gaps.

- [X] T061 (FR-CNP-032) Make an absent page-size flag mean **unlimited** paging instead of substituting the engine default: `handler.rs::run_native_statement` currently passes `options.page_size.or(Some(engine.config().page_size))`, so a flag-less `EXECUTE`/`QUERY` on a table larger than `EngineConfig::page_size` (5000) is silently truncated and returns a paging state — `spec.md` FR-CNP-032, `data-model.md`, `research.md` D-16 and `docs/cassandra/limitations.md` all say absence is unlimited. Pass `options.page_size` through unchanged (keeping the `page()` `unwrap_or(usize::MAX)` path), and pin it with a test that pages a table with more rows than a deliberately small configured `page_size` while sending no `Page_size` flag and asserts the whole result set arrives with no paging state (partial)
- [X] T062 (FR-CNP-010/014) Emit the v5 self-contained bit truthfully: `framing.rs::encode_v5` sets `self_contained = index == last`, so the final chunk of an envelope split across frames advertises itself as self-contained even though it is a fragment — per the v5 framing definition only a frame carrying one or more **complete** envelopes is self-contained, so every frame of a split envelope must clear the bit (both the 6-byte uncompressed and 8-byte LZ4 paths). Change it to `chunks.len() == 1`, state the flag's meaning in `contracts/framing-compression.md` and `docs/cassandra/native-protocol.md`, and add a test asserting the bit is `1` for a frame holding whole envelopes and `0` on every frame of an envelope larger than `V5_MAX_PAYLOAD` on both compression paths (contradicts)

**Checkpoint**: a client that trusts the flag never processes a fragment, and a
client that sends no page size never gets a truncated page.
