# Quickstart: Cassandra CQL Native Protocol Fidelity

**Feature**: `specs/024-cassandra-native-protocol` | **Crate**:
`crates/handler-cassandra`

## Prerequisites

- Rust toolchain matching the workspace: **rust-version 1.88, edition 2024**
  (`Cargo.toml`).
- No running server, network, or Docker is needed: every wire test boots an
  in-process node and drives the handler over a `tokio::io::duplex` pipe. There
  is no TCP listener and no third-party driver (FR-CNP-081).

## Commands

```bash
# Everything in the crate: unit tests (framing, native decoders, system,
# trace, …) plus the native_protocol wire suite.
cargo test -p spacestorage-handler-cassandra

# Unit tests only (CRC/LZ4/framing roundtrips, option decoders, type ids…).
cargo test -p spacestorage-handler-cassandra --lib

# The 13 wire tests (duplex harness, no TCP listener).
cargo test -p spacestorage-handler-cassandra --test native_protocol

# One wire test in isolation (useful while iterating):
cargo test -p spacestorage-handler-cassandra --test native_protocol \
    v5_negotiates_framing_and_serves_queries

# The 10 framing unit tests:
cargo test -p spacestorage-handler-cassandra --lib framing

# Legacy no-engine dialect smoke (unframed v5 envelope quirk):
cargo test -p spacestorage-conformance --test compat_wire_handlers_complete \
    wire_cassandra_native_v5_must_smoke

# Merge gate (run before any milestone claim; AGENTS.md):
cargo test -p spacestorage-conformance
```

## What the wire suite proves (tests/native_protocol.rs)

| Test | Proves |
| --- | --- |
| `negotiate_authenticate_and_run_cql` | OPTIONS→SUPPORTED, STARTUP, SASL auth, typed rows over v4 |
| `prepare_execute_and_paging` | PREPARE/EXECUTE, paging state round-trip (v4) |
| `batch_and_lwt_results` | BATCH (logged/unlogged/counter) and LWT `[applied]` results |
| `v5_execute_reports_stale_result_metadata` | metadata id: match → skipped metadata; stale/null → full metadata + `METADATA_CHANGED` + new id (LWT is covered separately by `lwt_result_always_carries_metadata`, task T046b) |
| `v5_page_size_in_bytes_limits_the_page_by_size` | byte-budget paging via the Cassandra 6.0 `0x400` extension; `PAGE_UNIT` advertisement and the aggregation refusal are W-9 |
| `v5_default_timestamp_is_applied_to_writes` | `Default_timestamp` applied only without `USING TIMESTAMP` |
| `v5_now_in_seconds_is_refused_explicitly` | `now_in_seconds` refused with a protocol error naming the option |
| `v5_negotiates_framing_and_serves_queries` | full v5 session: unframed handshake → framed CRC24/CRC32 envelopes, reassembly, stream demux |
| `system_tables_are_queryable_over_the_wire` | `system.local` etc. queryable, `cql_version` visible |
| `v5_with_lz4_negotiates_compression` | `STARTUP COMPRESSION: lz4` → 8-byte compressed frames, stored-raw fallback, valid CRCs |
| `traced_query_records_system_traces_rows` | `TRACING` flag → reply trace id + `system_traces.sessions`/`events` rows |
| `aggregate_without_partition_key_returns_a_warning` | `WARNINGS` reply flag + `[string list]` prefix on an unkeyed aggregation |
| `register_receives_schema_change_events` | REGISTER + `SCHEMA_CHANGE` `EVENT` on stream `-1` for DDL run in the same session |

## What the framing unit tests prove (src/framing.rs)

| Test | Proves |
| --- | --- |
| `crc24_is_stable_and_masked` | CRC24 seed `0x875060` / poly `0x1974F0B`, 24-bit mask |
| `v4_roundtrip_uncompressed` | plain v4 envelopes unchanged |
| `v4_roundtrip_lz4` | v4 compressed body: BE `[int]` length + raw LZ4 block |
| `v5_roundtrip_uncompressed` | 3-byte header + CRC24 + payload + CRC32 |
| `v5_roundtrip_lz4` | 8-byte compressed header, raw block, `uncompressed==0` stored-raw |
| `v5_splits_large_envelopes_and_reassembles` | one envelope spans frames; reassembly in order |
| `v5_byte_flip_fails_crc32` | corrupted payload → protocol error, no execution |
| `v5_header_flip_fails_crc24` | corrupted header → protocol error |
| `v5_partial_frames_wait_for_more_bytes` | partial frame buffered, not rejected |
| `compression_negotiation_parses_names` | only `lz4` parses; `snappy` refuses |

## Expected outcome

All of the above pass today. **Do not treat green as proof of driver
compatibility**: the suite is hand-encoded (FR-CNP-081). Two known blind spots
are already proven by cross-verification (research.md F-1/F-2) and have work
items in the plan — the type-id off-by-one (a green suite today *because* the
tests share the server's wrong table) and the `0x400` flag's missing spec
provenance. After the type-id fix, the added regression test decodes a typed
row using ids taken from the protocol's table, so that class of shared
misreading is caught locally from then on.

## First 60 seconds with a real client (manual)

1. `OPTIONS` → expect `SUPPORTED` with `CQL_VERSION 3.4.6`, `COMPRESSION lz4`,
   `PROTOCOL_VERSIONS 4/v4, 5/v5`, and `PAGE_UNIT` (`ROWS`, plus `BYTES` at v5).
2. `STARTUP {CQL_VERSION: 3.4.6}` → `AUTHENTICATE` → SASL PLAIN →
   `AUTH_SUCCESS` — already framed v5, because framing starts after the
   `AUTHENTICATE` reply — and so is every later message.
3. `STARTUP {COMPRESSION: snappy}` → `PROTOCOL_ERROR` naming snappy — the
   honest refusal, not a silent fallback.
