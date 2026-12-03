# Implementation Plan: Cassandra CQL Native Protocol Fidelity

**Branch**: `024-cassandra-native-protocol` | **Date**: 2026-12-02 | **Spec**: [spec.md](spec.md)

**Input**: Feature specification from `/specs/024-cassandra-native-protocol/spec.md`

## Summary

The client-facing CQL native protocol surface (v5 framing with CRC24/CRC32,
LZ4 compression, `TRACING`/`WARNINGS`/custom-payload handling, `EVENT` pushes,
v5 query options, and the result-metadata id) is **already implemented** in
`crates/handler-cassandra` and covered by 13 wire tests over `tokio::io::duplex` plus 10
framing unit tests. This plan therefore does two things:

1. **Retro-documents the shipped design** — [research.md](research.md) records
   the decision log (20 decisions, each re-verified against the Cassandra 4.1
   and 5.0 protocol spec docs and a real driver's decoder),
   [data-model.md](data-model.md) fixes the entities and invariants, and
   [contracts/](contracts/) specify the five wire surfaces byte-precisely.
2. **Defines the remaining work as an evidence-gap closure list** — research
   cross-verification against the Cassandra 6.0-alpha3 spec docs and Java
   sources found three real defects the hand-encoded suite cannot see:
   (a) the type-id table is off by one — `0x000A` is the legacy text id, and
   Timestamp..Duration must be `0x000B..0x0015` (F-1);
   (b) byte paging is never advertised (`SUPPORTED` has no `PAGE_UNIT`), so a
   conforming driver cannot discover `0x400` at all, even though the flag is a
   documented Cassandra 6.0 extension (F-2);
   (c) a byte page size on an aggregation query is silently accepted where
   Cassandra refuses it by name (F-5).
   Plus a convention gap: `system.local.native_protocol_version = "4"` where
   Java reports the highest served version (F-6). Together with the spec
   checklist's FRs-lacking-a-named-test set (FR-CNP-005, 023, 036, 038,
   063/064, 072, 074), these become tasks for `/speckit-tasks` — none is
   silently ticked.

No new engine, storage, executor, auth store, or listener is introduced
(FR-CNP-073). The capability profile's `Partial` / `Unsupported by decision`
rows, the declared no-live-driver evidence gap (FR-CNP-081), and the event-lag
drop policy (FR-CNP-064) stay exactly as the spec records them.

## Technical Context

**Language/Version**: Rust, edition 2024, rust-version 1.88 (workspace `Cargo.toml`).

**Primary Dependencies**: `tokio` (async I/O, `broadcast` for events),
`lz4_flex` via `spacestorage-codec` (raw LZ4 blocks), `crc32fast` (seeded
CRC32), `sha2` (result-metadata id), `uuid`, `bytes` (`BytesMut` frame
reassembly). No new dependencies are added by the remaining work.

**Storage**: N/A for persistence — the feature adds no durable storage. The
only new state is in-memory and bounded: `TraceStore` (1024 sessions,
evict-oldest) and the event broadcast channel (capacity 128).

**Testing**: `cargo test -p spacestorage-handler-cassandra` (unit + the
`native_protocol` wire suite); merge gate `cargo test -p spacestorage-conformance`
(AGENTS.md profile rule applies). Details and per-test claims:
[quickstart.md](quickstart.md).

**Target Platform**: the single-process `spacestoraged` server; the protocol
is served on the existing `cassandra` TCP listener (no new port).

**Project Type**: protocol handler library crate inside the Cargo workspace
(`crates/handler-cassandra`).

**Performance Goals**: structural bounds only — v5 payload ≤ 128 KiB
(`V5_MAX_PAYLOAD`), bounded decompression, bounded event bus. No latency or
throughput targets are added by this feature.

**Constraints**: v4 behaviour must not regress (FR-CNP-071); every unsupported
surface must be refused with the protocol's named error (FR-CNP-070);
`docs/cassandra/native-protocol.md` and `docs/cassandra/limitations.md` move
in the same change as behaviour (FR-CNP-082); wire tests are hand-encoded and
the evidence gap stays declared (FR-CNP-081).

**Scale/Scope**: 49 FRs, 7 stories, 6 contract surfaces, 46 named tests (42 new,
1 rewrite, 3 extensions), 12 work-list items (W-1..W-12).

## Constitution Check

*GATE: Must pass before Phase 0 research. Re-check after Phase 1 design.*

| Principle | Verdict | Evidence |
| --- | --- | --- |
| I. Rust-only stack, Tokio async/await throughout | **PASS** | All new code is Rust in the existing handler crate; all socket work is `tokio` async; no threads or blocking runtime are introduced |
| II. DB request work must not block worker threads; fsync and equivalents on a dedicated blocking pool; durable-write quorum waits for the durability contract | **PASS** | This feature adds **no database request path, no fsync, and no storage writes**: traces are in-memory, events are broadcast, prepared statements are engine-owned from `002`/`005`. The only synchronous CPU work on the connection task is CRC/LZ4 over payloads structurally bounded by `V5_MAX_PAYLOAD` (128 KiB) and the declared uncompressed length, so there is no durability contract (intent `13`) to honour on this path |
| III. Single-process multithreaded monolith; protocol-per-port | **PASS** | Served on the existing `cassandra` listener; no new listener, port, or process (FR-CNP-073) |

**Post-design re-check (after Phase 1)**: **PASS**. Phase 1 added no storage,
engine surface, or listener; the only designed state is the in-memory advisory
structures above. No violations ⇒ Complexity Tracking stays empty and the plan
proceeds.

## Project Structure

### Documentation (this feature)

```text
specs/024-cassandra-native-protocol/
├── spec.md                        # Source of truth (49 FRs, capability profile)
├── plan.md                        # This file (/speckit-plan output)
├── research.md                    # Phase 0: decision log + cross-verification findings
├── data-model.md                  # Phase 1: entities, invariants, transitions
├── quickstart.md                  # Phase 1: commands + per-test claims
├── contracts/
│   ├── framing-compression.md     # v5 frames, CRC24/CRC32, LZ4, v4 compressed
│   ├── header-flags-query-options.md  # envelope flags, option blocks, validation
│   ├── result-metadata-prepared.md    # ROWS/PREPARED layout, metadata id, type ids
│   ├── tracing.md                 # TRACING flag, TraceStore, system_traces
│   ├── events.md                  # REGISTER, EVENT pushes, drop policy
│   └── 002-reconciliation.md      # recorded delta vs the stale 002 contract
└── tasks.md                       # Phase 2 output (/speckit-tasks — NOT created here)
```

### Source Code (repository root)

```text
crates/handler-cassandra/
├── src/
│   ├── framing.rs     # WireCodec: v5 frame encode/decode, CRC24/CRC32, LZ4, reassembly
│   ├── native.rs      # v5 decoders/encoders, QF_/header flags, metadata_block,
│   │                  #   result_metadata_id, TYPE_* wire ids (W-1 fix site)
│   ├── handler.rs     # serve_engine loop, STARTUP→next_codec swap,
│   │                  #   validate_query_options, decorate_replies, event select!
│   ├── frame.rs       # envelope codec, encode_supported / encode_supported_v4_only
│   ├── engine.rs      # engine state, attach_peer, broadcast::channel(128)
│   ├── trace.rs       # TraceStore (capacity 1024, evict-oldest), TraceCollector
│   ├── events.rs      # ServerEvent vocabulary (schema/topology/status)
│   ├── system.rs      # system.local / system_traces virtual tables, version strings
│   └── exec.rs        # SelectOptions::page_size_bytes byte-budget paging
├── tests/
│   └── native_protocol.rs   # 13 wire tests (W-3..W-9 add cases here, after T001b
│                            #   extends the harness with a second connection)
crates/codec/src/codec/lz4.rs                          # raw LZ4 block primitives
crates/conformance/tests/compat_wire_handlers_complete.rs  # legacy no-engine smoke
docs/cassandra/native-protocol.md                     # honesty docs (move with behaviour)
docs/cassandra/limitations.md
```

**Structure Decision**: everything lives in the existing
`spacestorage-handler-cassandra` crate and its existing collaborators; the
work list only edits constants, tests, and documentation inside this tree. No
new crates, modules, or top-level directories are introduced.

## Evidence-Gap Closure Work List (inputs to `/speckit-tasks`)

Ordered by severity. Each item names its verification command (see
[quickstart.md](quickstart.md)). These are tasks, not silent ticks: the spec's
checklist records the gap deliberately, and `/speckit-tasks` turns each row
into a task with a named test.

| # | Item | FRs | Verification |
| --- | --- | --- | --- |
| W-1 | **Fix the type-id off-by-one defect** (research F-1): shift `TYPE_TIMESTAMP..TYPE_DURATION` to `0x000B..0x0015` (`0x000A` unassigned), fix the unit test `type_ids_match_the_protocol_table` (`Text == 0x000D`), add a wire regression test that decodes a typed row (timestamp/text/uuid at minimum) using ids from the protocol table, prove v4 non-regression, update `docs/cassandra/*` | FR-CNP-080/081 (+ v4 surface FR-CNP-071) | `cargo test -p spacestorage-handler-cassandra` |
| W-2 | Hostile-length LZ4 test: a declared uncompressed length that disagrees with the block content is refused; allocation stays bounded by the declared length | FR-CNP-023 | `--lib framing` + wire suite |
| W-3 | STARTUP `KEYSPACE` honoured end to end over the wire | FR-CNP-005 | `--test native_protocol` |
| W-4 | v5 `PREPARE` flags + optional keyspace over the wire | FR-CNP-036 | `--test native_protocol` |
| W-5 | `BATCH` option validation over the wire (non-positive page size, bad serial consistency → named protocol errors) | FR-CNP-038 | `--test native_protocol` |
| W-6 | Slow event reader: a stalled registered reader does not delay other connections, misses events via the `Lagged` path, and keeps a usable connection; also pin `attach_peer` `NEW_NODE`/`UP` | FR-CNP-062/063/064 | `--test native_protocol` |
| W-7 | Legacy no-engine dialect: assert the `SUPPORTED` body (`4/v4` only, no `COMPRESSION` key) | FR-CNP-072 | conformance smoke + new assertion |
| W-8 | Version-report consistency: report `native_protocol_version = "5"` (the highest served version, matching Java `ProtocolVersion.CURRENT.asInt()`), pin `system.local.cql_version == SUPPORTED CQL_VERSION` (`3.4.6`), and pin both in a test | FR-CNP-074 | `--test native_protocol` |
| W-9 | Byte paging made real: advertise `PAGE_UNIT: ROWS` (plus `BYTES` on v5) in the engine `SUPPORTED`; refuse a byte budget on an aggregation query with Cassandra's named error; document `0x400` as a Cassandra 6.0 extension carried inside v5 framing; update the capability row and `docs/cassandra/*` | FR-CNP-002/030/031 | `--test native_protocol` + docs review |
| W-10 | 002 contract reconciliation is **recorded** in `contracts/002-reconciliation.md` (done in this plan); amending the 002 tree is a follow-up for its owners — track as a note, not a code task | checklist note | n/a (documentation) |
| W-11 | Give every `Partial` capability row a named test, not only the FRs the checklist listed: custom payloads parsed-then-dropped, `Serial_consistency` validated, trace-store eviction, a failed statement's trace text, the `ALLOW FILTERING` warning, and an unknown `REGISTER` value | FR-CNP-052/054/055/060, capability profile | `--test native_protocol` + `--lib` |
| W-12 | Close the requirements `/speckit-analyze` found uncovered or wrongly claimed: engine-path refusal of every non-v4/v5 opcode (FR-CNP-001), LWT metadata test (FR-CNP-043), `USING TIMESTAMP` precedence (FR-CNP-033), table-level schema-change events (FR-CNP-061), duplicate `STARTUP` option last-wins (edge case), a decodable frame-integrity error (FR-CNP-013), and a CRC known-answer vector (FR-CNP-011) | FR-CNP-001/011/013/033/043/061 | `--test native_protocol` + `--lib` |

DoD for the list: every capability-profile row cites a named passing test or a
documented refusal with a probe (spec DoD #2), and the docs move in the same
change as behaviour (FR-CNP-082).

## Complexity Tracking

> **Fill ONLY if Constitution Check has violations that must be justified**

No violations were found in either the pre-research or the post-design check —
no rows.
