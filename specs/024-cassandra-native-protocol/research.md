# Research: Cassandra CQL Native Protocol Fidelity

**Feature**: `specs/024-cassandra-native-protocol` | **Phase**: 0 (research) | **Date**: 2026-12-02

This feature is **retro-documented**: the wire surface already ships in
`crates/handler-cassandra`. Research therefore had two jobs: (1) record why each
wire decision was made and where it lives, and (2) **re-verify every byte-level
claim against an authority that is not this codebase**, because the spec's own
evidence gap (FR-CNP-081) warns that hand-encoded tests can encode the same
misreading as the server. Both jobs produced findings; two of them are defects
that planning must carry as work items rather than paper over.

## Method

Every constant, layout, and test name cited below was re-read in this session
from the source file named. Byte-level claims were checked against the sources
in the next section. Nothing in this file is from memory or from a blog post.
Decisions marked "verified" were verified by **reading** Cassandra's and
`python-driver`'s source, or by the build's own tests; no third-party driver was
run (FR-CNP-081).

## Authoritative sources consulted

| Source | What it verified |
| --- | --- |
| Apache Cassandra `cassandra-4.1` branch, `doc/native_protocol_v5.spec` | v5 frame layout, CRC24/CRC32, compressed header, handshake framing, QUERY/BATCH flags (through `0x0100`), result metadata flags and order, PREPARED layout, EVENT layout, type-option table, consistency codes, error codes |
| Apache Cassandra `cassandra-4.1` branch, `doc/native_protocol_v4.spec` | v4 compressed body layout, v4 option encoding, type-option table (identical to v5) |
| Apache Cassandra `cassandra-5.0` branch, `doc/native_protocol_v5.spec` | Cross-check that the published v5 flag table still ends at `0x0100 now_in_seconds` and the type table still skips `0x000A` |
| DataStax `python-driver` `master`, `cassandra/protocol.py` | A real driver's decode order for reply body prefixes (trace id → warnings → custom payload), header flags `0x02/0x04/0x08`, ROWS metadata flags `0x0001/0x0002/0x0004/0x0008`, and the failure mode of an unknown type id (`NotSupportedError: Unknown data type code 0x%04x`, entire result set skipped) |
| Java names in the 024 clarifications (`Crc`, `FrameEncoder/Decoder`, `InitialConnectionHandler`, `QueryOptions`, …) | Cited by the spec as the compatibility-claim basis; treated as already accepted by review |

Code sources re-read this session: `crates/handler-cassandra/src/{framing.rs,
native.rs, handler.rs, frame.rs, system.rs, trace.rs, events.rs, engine.rs,
exec.rs}`, `crates/handler-cassandra/tests/native_protocol.rs`,
`crates/conformance/tests/compat_wire_handlers_complete.rs`, and the workspace
`Cargo.toml` (edition 2024, rust-version 1.88).

## Decision log

| # | Decision | Where it lives | Authority / rationale |
| --- | --- | --- | --- |
| D-01 | Serve v4 and v5; refuse every other version with `PROTOCOL_ERROR` naming `4/v4, 5/v5` | `handler.rs::supported_versions_message`; `frame.rs::encode_supported` (`PROTOCOL_VERSIONS: 4/v4, 5/v5`) | Spec §2 version negotiation; the refusal rule (FR-CNP-001/070) forbids silently accepting an unserved version |
| D-02 | The v5 **handshake is unframed**: v4-shaped envelopes until the `READY`/`AUTHENTICATE` reply; the codec swaps on that reply, so `AUTH_SUCCESS` is framed (`next_codec`) | `handler.rs::serve_engine` + `native_reply` (`next_codec: Some(WireCodec::new(major, compression))`) | Mirrors Cassandra's `InitialConnectionHandler`: framing cannot begin before the negotiated version and compression are known (FR-CNP-004). Alternative "frame from the first byte" breaks every real driver |
| D-03 | CRC24: 3 bytes over the header, seed `0x875060`, polynomial `0x1974F0B`, MSB-first shift (`crc <<= 1`, test `0x0100_0000`) with each byte XORed into bits 16..23 — the ordering `Crc.java` uses — masked to 24 bits; CRC32: `crc32fast` over the 4 seed bytes `FA 2D 55 CA` then the payload | `framing.rs::crc24` / `framing.rs::crc32` (`CRC32_SEED`) | Constants per `Crc.java` as cited in the 024 clarifications. The in-code comment "bytes are fed least-significant first" describes the header byte order, not the shift, and is misleading — T052 corrects it. Stability is pinned by `crc24_is_stable_and_masked`, but no known-answer vector exists yet (T030b records one from the reference implementation) |
| D-04 | v5 uncompressed frame: 3-byte LE header (17-bit payload length, self-contained bit) + 3-byte CRC24 + payload + 4-byte CRC32; payloads are **envelope streams** (many per frame, or split across frames) reassembled in order | `framing.rs::WireCodec::encode_v5` / `decode_v5`, `split_envelopes`, `pending_envelopes` buffer | Spec §2.3.1 (v5 framing). `v5_splits_large_envelopes_and_reassembles` and `v5_partial_frames_wait_for_more_bytes` pin the reassembly contract (FR-CNP-012) |
| D-05 | v5 compressed frame: 8-byte LE header (17-bit compressed length, 17-bit uncompressed length, self-contained bit, CRC24) + CRC32 trailer; payload is a **raw LZ4 block** with no size prefix; `uncompressed length == 0` ⇒ payload stored as-is | `framing.rs::WireCodec` compressed paths; raw block via `spacestorage-codec` `compress_lz4_block` / `decompress_lz4_block` (`lz4_flex`) | Spec §2.3.2. Raw-block choice follows the protocol; the LZ4 *frame* format would corrupt the stream (FR-CNP-014/022) |
| D-06 | v4 compressed body: big-endian `[int]` uncompressed length + raw LZ4 block, envelope flag `0x01` | `framing.rs::encode_v4_compressed` / `decode_v4_compressed` | Spec v4 §2 (compression); kept distinct from v5 on purpose (FR-CNP-021) |
| D-07 | Frame bound: 17-bit length field caps a payload at `V5_MAX_PAYLOAD = (1<<17)-1`; a longer declared length is `PROTOCOL_ERROR` ("v5 payload over 128KiB") and terminates the connection | `framing.rs::decode_v5` | Bound is structural in the header format; refusing (not clamping) honors FR-CNP-013 |
| D-08 | LZ4 only. `SUPPORTED` advertises `COMPRESSION: lz4`; `STARTUP` naming anything else (e.g. `snappy`) is refused with a protocol error naming the codec | `frame.rs::encode_supported`; `framing.rs::Compression::parse` | No `snappy` dependency exists and adding one for a refused path is pointless (FR-CNP-020; capability row "Unsupported by decision") |
| D-09 | Reply decoration order: `[uuid]` trace id, then `[string list]` warnings, then custom payload position (never emitted by this build) — set only when the matching header flag is set | `handler.rs::decorate_replies` | Cross-checked against `python-driver` `decode_message`, which reads exactly trace-id → warnings → custom-payload (FR-CNP-050/054) |
| D-10 | Request custom payloads are parsed as a real `[bytes map]` on QUERY/PREPARE/EXECUTE/BATCH to keep the stream in sync, then **dropped**; never echoed | `native.rs` decoders; no custom-payload hook exists | Parsing keeps framing honest; echoing would claim a capability the build does not have (FR-CNP-055; documented limitation) |
| D-11 | `now_in_seconds` is **refused** with a protocol error naming the option | `handler.rs::validate_query_options` | The executor has no injectable clock; silently ignoring a client clock changes TTL/tombstone liveness behind the client's back (FR-CNP-035; capability row "Unsupported by decision") |
| D-12 | Event delivery is a bounded `tokio::sync::broadcast` channel (capacity 128); a lagging registered reader gets `RecvError::Lagged` and **misses the events** while keeping its connection | `engine.rs` (`broadcast::channel(128)`), `handler.rs::serve_engine` (`Err(RecvError::Lagged(_)) => {}`) | Spec's clarified decision Q2 (drop-and-keep). Unbounded per-connection queue = memory leak; closing = punishes a healthy slow client. Documented deviation from Cassandra's per-channel backpressure (FR-CNP-063/064) |
| D-13 | Trace store: in-memory, bounded (default capacity 1024 sessions), evicts the oldest; exposed as the virtual tables `system_traces.sessions` / `system_traces.events`; `client` recorded as `0.0.0.0` | `trace.rs::TraceStore` (`new(1024)` default), `system.rs` virtual tables | The constitution forbids a new storage path, and traces are a debugging budget, not an audit surface (FR-CNP-051/052/053) |
| D-14 | `result_metadata_id` = truncated SHA-256 (first 16 bytes) of the encoded metadata block, not the protocol's MD5 | `native.rs::result_metadata_id` | Cassandra's implementation uses MD5; drivers treat the id as opaque and compare only equality (024 assumption), so a collision-resistant digest is behaviour-equivalent while avoiding a new dependency. **Documented deviation**; must stay documented (FR-CNP-041) |
| D-15 | `TOPOLOGY_CHANGE: NEW_NODE` and `STATUS_CHANGE: UP` are emitted only from in-process `attach_peer`; no gossip ⇒ no `DOWN`/`REMOVED_NODE` claims | `engine.rs::attach_peer` + event emission, `events.rs` | Honesty over plausibility: events this build cannot observe are not fabricated (FR-CNP-062; capability row "Partial") |
| D-16 | v5 `Page_size_in_bytes` is honoured as a byte budget that always returns at least one row; `page_size` of 0 or negative is refused; absence of the flag means unlimited | `exec.rs::SelectOptions::page_size_bytes` + `page()`; `handler.rs::validate_query_options` | Matches the 024 clarifications; "always one row" prevents an empty-page livelock (FR-CNP-031/032). ⚠ See finding F-2 on the flag bit itself |
| D-17 | `Default_timestamp` is applied only when the statement has no `USING TIMESTAMP` | `handler.rs::apply_default_timestamp` | Spec wording for the `0x0020` flag ("a timestamp in the query itself will still override this timestamp"), FR-CNP-033 |
| D-18 | Serial consistency is validated to `SERIAL` (0x0008) / `LOCAL_SERIAL` (0x0009) only, and documented behaviour-neutral (LWT reads are linearizable per coordinator) | `handler.rs::validate_query_options`; consistency codes re-verified in the 4.1 spec | FR-CNP-034; capability row "Partial" |
| D-19 | `SUPPORTED` carries `CQL_VERSION: 3.4.6`, `COMPRESSION: lz4`, `PROTOCOL_VERSIONS: 4/v4, 5/v5`; the no-engine dialect's `SUPPORTED` carries only `CQL_VERSION: 3.4.6` and `PROTOCOL_VERSIONS: 4/v4` (no `COMPRESSION` row at all). ⚠ `PAGE_UNIT` is missing on the engine path, which makes byte paging undiscoverable — F-2/W-9 | `frame.rs::encode_supported` / `encode_supported_v4_only` | Truthful advertisement on both paths (FR-CNP-002/072) |
| D-20 | Version strings reported through CQL: `system.local.cql_version = "3.4.6"` and `system.local.native_protocol_version = "4"` | `system.rs` (`CQL_VERSION`, `NATIVE_PROTOCOL_VERSION` constants) | FR-CNP-074 letter. ⚠ See finding F-4: `"4"` is a served version but omits v5, and no test pins the consistency |

## Cross-verification findings

These are the outcomes the evidence gap (FR-CNP-081) predicted: claims that the
hand-encoded test suite cannot catch because it shares the server's table.

### F-1 (defect): the wire type-id table is off by one

`native.rs` assigns:

```
TYPE_TIMESTAMP = 0x000A, TYPE_UUID = 0x000B, TYPE_VARCHAR = 0x000C,
TYPE_VARINT = 0x000D, TYPE_TIMEUUID = 0x000E, TYPE_INET = 0x000F,
TYPE_DATE = 0x0010, TYPE_TIME = 0x0011, TYPE_SMALLINT = 0x0012,
TYPE_TINYINT = 0x0013, TYPE_DURATION = 0x0014
```

The authoritative type-option table — identical in the Cassandra 4.1 v4 spec,
the 4.1 v5 spec, and the 5.0 v5 spec — is:

```
0x0009 Int, 0x000A (unassigned), 0x000B Timestamp, 0x000C Uuid,
0x000D Varchar, 0x000E Varint, 0x000F Timeuuid, 0x0010 Inet,
0x0011 Date, 0x0012 Time, 0x0013 Smallint, 0x0014 Tinyint,
0x0015 Duration
```

**`0x000A` is not a type id in the real protocol.** Every id from Timestamp
through Duration in this build is one lower than the spec. The unit test
`type_ids_match_the_protocol_table` (`native.rs`) asserts the same wrong table
(`assert_eq!(type_id(&CqlType::Text), 0x000C)`; the real value is `0x000D`), and
no wire test asserts type ids at all (`tests/native_protocol.rs::read_option`
only *skips* type encodings), which is why the suite is green.

Consequence, read in a real driver's **source** (nothing was executed):
`python-driver`'s `ResultMessage.read_type` looks the id up and raises
`NotSupportedError("Unknown data type code 0x%04x. Have to skip entire result
set.")` — a driver receiving `0x000A` for a timestamp column discards the whole
result set. Rows from `SELECT` on any table with a timestamp/uuid/text/varint/
timeuuid/inet/date/time/smallint/tinyint/duration column are undecodable by
stock drivers today, on **both v4 and v5**.

Decision: this is a defect to fix, not a documented deviation. It enters the
plan's work list as the first item (fix constants, fix the unit test, add a
regression test that decodes a typed row with ids taken from the spec table,
re-run v4 and v5 suites — FR-CNP-071 makes the v4 blast radius explicit).

### F-2 (capability not advertised): byte paging is unreachable for conforming clients

Correction to an earlier reading of this document: bit `0x400` **is** assigned.
The v5 spec in the reference tree (6.0-alpha3, `doc/native_protocol_v5.spec`
§4.1.4) assigns `0x00000400: Page_size_in_bytes` and calls it an **extension
introduced in Cassandra 6.0**; the Java `cql3/QueryOptions.Flag` enum defines
it as `1 << 10`, matching `0x400`. The v4 spec has neither the bit nor
`PAGE_UNIT` (0 matches). So the constant is correct; two other things are not:

1. **The extension is gated on an advertisement we do not send.** The same spec
   section says "Clients must first check that the server advertises `BYTES` in
   `PAGE_UNIT`", and §4.2.4 defines `PAGE_UNIT` as the list of page-size units
   (Cassandra 6.0 advertises `ROWS` and `BYTES`). Java 6.0-dev's
   `OptionsMessage` puts `PageSize.PageUnit.values()` into `SUPPORTED`. Our
   `frame.rs::encode_supported` emits only `CQL_VERSION`, `COMPRESSION`,
   `PROTOCOL_VERSIONS` — so a conforming driver never sets `0x400`, and the
   byte-paging code plus `v5_page_size_in_bytes_limits_the_page_by_size` are
   unreachable from the wire. The feature is real but undiscoverable, which is
   the same as not offered.
2. **Aggregation is not refused (F-5 below).** The spec says "Explicit byte
   page sizes are not supported for aggregation queries"; Java throws
   `InvalidRequestException("Paging in bytes cannot be specified for
   aggregation queries")`.

Decision: advertise `PAGE_UNIT: ROWS` (and `BYTES` for v5 sessions) in the
engine path's `SUPPORTED`, document the flag as a Cassandra 6.0 extension
carried inside v5 framing, mark the capability row accordingly, and refuse a
byte budget on an aggregation query by name. The legacy no-engine dialect keeps
advertising neither.

### F-5 (defect): a byte page size on an aggregation query is silently accepted

`exec.rs` applies `page_size_bytes` to any `SELECT`, so an aggregation with
`0x404` returns its single row with no error. Cassandra refuses it
(`SelectStatement`: `if (query.limits().isGroupByLimit() && pageSize … BYTES)
throw new InvalidRequestException("Paging in bytes cannot be specified for
aggregation queries")`). Accepting a budget that is then ignored is exactly the
silent no-op FR-CNP-070 forbids. Work item W-9 covers the refusal and its test.

### F-6 (convention): `native_protocol_version = "4"` names the wrong version

Java reports `ProtocolVersion.CURRENT.asInt()` in
`db/virtual/LocalTable.java` — the highest version the build serves (5 in 4.0,
6 in 6.0). Our `system.rs` constant is `"4"`, which names a served version but
not the highest, so a client that reads `system.local` is told the node speaks
v4 while `SUPPORTED` advertises v5. Decision: report `"5"` and pin it (W-8).

### F-3 (documentation): two stale claims in the 002 contract

`specs/002-protocol-drivers/contracts/protocols/cassandra.md` (not edited by
this feature; see `contracts/002-reconciliation.md`):

1. *Options row*: "custom payload keys `spacestorage.quorum`,
   `spacestorage.timeout` … honoured" — the shipped 024 behaviour parses
   `[bytes map]` custom payloads and **drops** them (D-10). No keys are
   honoured.
2. *Statements row*: "`TOPOLOGY_CHANGE/STATUS_CHANGE` never in v1" — the
   shipped behaviour emits `NEW_NODE`/`UP` from in-process `attach_peer`
   (D-15).

Decision: record the reconciliation in this feature's contracts (the 002 tree
is out of edit scope for `/speckit-plan`); amending 002 is a follow-up change
owned by the 002 maintainers. The `docs/cassandra/*` honesty files already
describe the shipped behaviour.

### F-4 (consistency gap): `native_protocol_version` says `"4"` while v5 is served

`system.rs::NATIVE_PROTOCOL_VERSION = "4"` names a *served* version (FR-CNP-074
letter is satisfied), but omits v5, and no test pins
`system.local.cql_version == SUPPORTED CQL_VERSION` (both are `3.4.6` today,
reconciled by hand). The plan carries a task to decide the reported value
(`"5"` vs `"4"` vs a driver-facing decision) and to pin both values with a
test.

## Alternatives considered and rejected

| Alternative | Rejected because |
| --- | --- |
| Frame the v5 handshake (v5 frames from byte one) | No real driver does this; Cassandra itself switches codecs only after `STARTUP` is answered (D-02) |
| LZ4 frame format instead of raw blocks | The protocol's compressed payload is a raw block with the length out of band; the framed format would desynchronise the stream |
| Accept `snappy` by transcoding | Adds a dependency to serve a codec the build would rather refuse; the truthful refusal is cheaper (FR-CNP-020) |
| Per-connection unbounded event queue | One stalled reader grows memory without limit (explicitly rejected in clarification Q2) |
| Close the connection when a reader lags | Punishes a slow-but-healthy client with a lost session; events are advisory (Q2, FR-CNP-064) |
| Durable trace store | New storage path — constitutionally out of scope for a protocol-fidelity feature; traces are a debugging budget (D-13) |
| MD5 for `result_metadata_id` | New dependency for a value drivers treat as opaque; truncated SHA-256 is collision-resistant for the same purpose (D-14) |
| Silently ignore `now_in_seconds` | Changes TTL/tombstone liveness behind the client's back; the refusal rule (FR-CNP-070) forbids silent no-ops (D-11) |
| Emit `DOWN`/`REMOVED_NODE` events synthesized from timeouts | Would fabricate membership facts this build cannot observe (D-15) |

## Outcome for planning

Research confirms the 024 spec's designs are the right ones and that the code
implements them where it claims to — with five exceptions that become work
items, not silent ticks (the spec's checklist records the same evidence gap
deliberately):

1. **F-1 type-id off-by-one** — a real wire defect on both v4 and v5; fix plus
   regression test plus v4 non-regression check.
2. **F-2 `PAGE_UNIT` advertisement** — advertise `ROWS`/`BYTES` or the byte
   paging surface is undiscoverable, and record the Cassandra 6.0 provenance.
3. **F-5 aggregation byte paging** — refuse it by name instead of ignoring the
   budget.
4. **F-6/F-4 version-report consistency** — report the highest served version
   (`native_protocol_version = "5"`) and pin `cql_version == SUPPORTED`.
5. The checklist's evidence-gap FR set — FR-CNP-023, 005, 036, 038, 063/064,
   072, 074 — each already implemented in code but lacking a named passing
   test; each becomes a task in `/speckit-tasks`.

The capability profile's `Partial` / `Unsupported by decision` rows, the
declared evidence gap (no live third-party driver in CI), and the event-lag
drop policy stay as written in the spec; this plan does not narrow or widen
them.

## CRC known-answer vectors (T030b)

`framing.rs` implements Cassandra's `org.apache.cassandra.utils.Crc`:
CRC32 is seeded with the bytes `FA 2D 55 CA` and then consumes the payload;
CRC24 starts at `0x875060`, uses polynomial `0x1974F0B`, shifts left and tests
bit `0x01000000`, and is masked to 24 bits. Both are written little-endian.

The vectors below were derived **independently of the Rust encoder**: CRC32
with Python's `zlib.crc32(seed || payload)` (standard reflected IEEE CRC32,
which is what `crc32fast` computes), CRC24 with a second, direct Python port of
the shift/XOR loop above. They are asserted in
`framing::tests::crc32_matches_the_protocol_known_answer`.

| Function | Input (hex) | Expected (hex) |
|----------|-------------|----------------|
| CRC32 over seed + payload | `''` (empty payload) | `44777ED3` |
| CRC32 over seed + payload | `313233343536373839` (`"123456789"`) | `E2A261A7` |
| CRC32 over seed + payload | `7061796C6F6164` (`"payload"`) | `B6ABECC9` |
| CRC24 over header bytes | `05 00 02` (`len=5`, self-contained) | `9A9919` |
| CRC24 over header bytes | `01 00 00` (`len=1`, not self-contained) | `15876F` |
| CRC24 over header bytes | `00 00 00` (empty, not self-contained) | `7DE777` |

The empty-payload CRC32 is a direct check of the seed folding; the `"123456789"`
vector is the classic CRC32 check value, but with Cassandra's seed prefix
applied, so it differs from the textbook `CBF43926`.
