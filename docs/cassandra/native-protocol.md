# Native protocol

Implementation: `crates/handler-cassandra/src/framing.rs` (v5 frames, CRC24/32,
LZ4), `src/native.rs` (message codec) and `src/handler.rs` (connection loop,
auth, tracing, events). Frame opcodes and the v4 envelope helpers live in
`src/frame.rs`.

## Versions

Both **v4 and v5** are served. A v4 connection carries envelopes directly on the
socket. A v5 connection starts with an unframed envelope, exactly like Cassandra:
the STARTUP response is sent in the handshake format, and v5 framing begins with
the next frame. An unknown version gets Cassandra's `PROTOCOL_ERROR` naming the
versions actually supported.

The engine path answers `SUPPORTED` with:

| Option | Values |
|--------|--------|
| `CQL_VERSION` | `3.4.6` |
| `COMPRESSION` | `lz4` |
| `PROTOCOL_VERSIONS` | `4/v4`, `5/v5` |
| `PAGE_UNIT` | `ROWS` on v4 and v5; `ROWS`, `BYTES` on v5 |

`PAGE_UNIT: BYTES` is what allows a client to use the Cassandra 6.0
`Page_size_in_bytes` extension (see below); it is never advertised on v4.

`system.local.native_protocol_version` reports `5`, the highest version this
build serves (matching Java's `ProtocolVersion.CURRENT.asInt()`).

The classification-gated dialect (no engine) advertises `CQL_VERSION` and
`PROTOCOL_VERSIONS: 4/v4` only, because it neither frames nor compresses.

## Envelope header

Every message, framed or not, is one envelope with a 9-byte header:

| Field | Bytes | Notes |
|-------|-------|-------|
| version | 1 | request `0x04`/`0x05`, response `0x84`/`0x85` |
| flags | 1 | `0x01` compressed (v4), `0x02` tracing, `0x04` custom payload, `0x08` warnings |
| stream | 2 | signed, echoed in the response; events use `-1` |
| opcode | 1 | see below |
| length | 4 | body length |

### v5 frames

Envelopes are wrapped in frames of at most 128 KiB:

- **plain**: 3-byte little-endian header (17-bit payload length, bit 17
  self-contained) + 3-byte CRC24 of those bytes, payload, 4-byte CRC32 trailer.
- **LZ4**: 8-byte little-endian header (17-bit compressed length, 17-bit
  uncompressed length, bit 34 self-contained, CRC24 in bits 40..63), payload,
  4-byte CRC32 trailer. An uncompressed length of `0` means the payload is
  stored as-is.

The self-contained bit means the payload holds one or more **whole** envelopes,
so the peer may process it immediately. Every frame of an envelope that spans
frames clears it — the tail included — and it is set only when the whole
envelope fits in a single frame.

CRCs match Cassandra's `org.apache.cassandra.utils.Crc`: CRC24 is seeded with
`0x875060` and uses polynomial `0x1974F0B`, fed **most-significant bit first**
(each byte is XORed into the top 8 bits and the register is shifted left); the
CRC32 trailer is seeded with the bytes `FA 2D 55 CA`. Both checksums have
known-answer vectors in `src/framing.rs` (T030b), derived from a second
implementation of Cassandra's `Crc`, so the encoder is not checked against
itself. Envelopes may be split across frames and frames may end mid-envelope;
the decoder reassembles them, and a frame-final partial envelope is buffered
until the rest arrives rather than executed or rejected.

A frame that fails the length or checksum check is rejected with a
`PROTOCOL_ERROR` encoded by the codec currently in force — framed v5 after
negotiation, a plain v4 envelope before it — and then the connection closes.
The order is error frame first, then EOF; a silent close is never used because
it would lose the required refusal.

### v4 compression

With `COMPRESSION=lz4` negotiated, a compressed body is a big-endian `[int]`
uncompressed length followed by a raw LZ4 block, and the envelope's `0x01` flag
is set. The declared length is checked against `MAX_BODY_LEN` **before** LZ4
runs, so a pre-auth v4 body cannot ask for a multi-gigabyte allocation. Bodies
below 64 bytes are sent uncompressed.

`snappy` is deliberately not offered or accepted.

## Opcodes

Handled: `ERROR 0x00`, `STARTUP 0x01`, `READY 0x02`, `AUTHENTICATE 0x03`,
`OPTIONS 0x05`, `SUPPORTED 0x06`, `QUERY 0x07`, `RESULT 0x08`, `PREPARE 0x09`,
`EXECUTE 0x0A`, `REGISTER 0x0B`, `EVENT 0x0C`, `BATCH 0x0D`, `AUTH_CHALLENGE
0x0E`, `AUTH_RESPONSE 0x0F`, `AUTH_SUCCESS 0x10`.

`STARTUP` is a `[string map]`. A protocol-version-5 STARTUP may also carry a
`COMPRESSION` option; the negotiated codec takes over after the response.
`REGISTER` subscribes the connection to `EVENT` notifications.

## Tracing, warnings and custom payloads

- A request with the `TRACING` flag gets a `[uuid]` prefix before the normal
  response body and the same flag in the response header. The session and its
  events are stored in memory and answerable through `system_traces.sessions`
  and `system_traces.events`.
- Warnings are a `[string list]` prefix after the trace id, with the `WARNINGS`
  flag set. The engine warns on aggregations without a partition key and on
  `ALLOW FILTERING`.
- A `CUSTOM_PAYLOAD` request (`QUERY`/`PREPARE`/`EXECUTE`/`BATCH`) has its
  `[bytes map]` parsed and carried on the decoded options; the engine has no
  custom-payload hook, so it is ignored and never echoed back.

## Statements

- `QUERY` decodes `{query, query_parameters}`. v4 stores the parameter flags in
  one byte; v5 uses an `[int]` and adds `keyspace`, `now_in_seconds` and
  byte-budgeted paging.
- `Page_size_in_bytes` (`0x400`) is a **Cassandra 6.0 extension carried inside
  v5 framing**, not core v5. A client may use it only after seeing `BYTES` in
  the `SUPPORTED` `PAGE_UNIT` capability, and it is only meaningful together
  with the ordinary page-size flag (`0x404`): the extension adds no fields of
  its own, it retypes the single size. The page stops after the last whole row
  that fits the byte budget (always at least one row), and a truncated page
  still carries a paging state. A byte budget on an aggregation query is
  refused with `INVALID` ("Paging in bytes cannot be specified for aggregation
  queries") rather than ignored, and a byte size without the page-size flag
  leaves paging disabled.
- `Default_timestamp` sets the write timestamp when the statement has no
  `USING TIMESTAMP`.
- `Serial_consistency` is validated (`SERIAL`/`LOCAL_SERIAL` only); LWT reads in
  this engine are linearizable, so it does not change behaviour.
- `Now_in_seconds` is **refused** with a protocol error: the executor has no
  injectable server clock, and silently ignoring a client-supplied timestamp
  would be wrong.
- `PREPARE` returns a `PREPARED` result with the statement id, bind metadata and
  result metadata. v5 adds a `[bytes]` result-set metadata id; the driver echoes
  it in `EXECUTE`, and a mismatch (including a null id) forces the next `ROWS`
  result to resend metadata with the `METADATA_CHANGED` flag, including the new
  `[short bytes]` metadata id after the paging state. LWT results always carry
  metadata and never set the flag (CASSANDRA-13992), so a driver does not cache
  `[applied]` metadata.
- `EXECUTE` looks the id up; an unknown id returns `UNPREPARED` with the id so a
  driver can re-prepare.
- `BATCH` supports logged/unlogged/counter batches and per-statement value
  arrays. Values are concatenated by the protocol, so the handler shifts each
  statement's bind-marker numbering before execution.
- `USE` changes the session keyspace and returns `SET_KEYSPACE`.

## Results

`RESULT` kinds: `VOID`, `ROWS`, `SET_KEYSPACE`, `PREPARED`, `SCHEMA_CHANGE`.

`ROWS` metadata order matches Cassandra: flags, column count, paging state
(when `HAS_MORE_PAGES` is set), new metadata id (when `METADATA_CHANGED` is
set), global table spec (when `GLOBAL_TABLES_SPEC`), column specs, row count,
then `[bytes]` values. `SKIP_METADATA` omits the
metadata block. In v5, stale cached metadata is invalidated with
`METADATA_CHANGED`.

Column types are encoded as `[option]` ids for every primitive plus `list`,
`set`, `map`, `tuple` and UDT. The primitive ids follow the published wire
table: `ascii 0x0001` … `int 0x0009`, then `timestamp 0x000B`,
`uuid 0x000C`, `text/varchar 0x000D`, `varint 0x000E`, `timeuuid 0x000F`,
`inet 0x0010`, `date 0x0011`, `time 0x0012`, `smallint 0x0013`,
`tinyint 0x0014`, `duration 0x0015`; collections are `list 0x0020`,
`map 0x0021`, `set 0x0022`, `UDT 0x0030`, `tuple 0x0031`. **`0x000A` is
unassigned**: it is only Java's legacy text alias and this build never emits it.

The same table lives once on the wire path (`native::type_id`) and once as the
public `CqlType::protocol_id` helper in `crates/types`; a unit test keeps the two
in agreement.

## Events

`REGISTER` types are `TOPOLOGY_CHANGE`, `STATUS_CHANGE` and `SCHEMA_CHANGE`.
Events are sent on stream `-1` with the connection's response version and are
framed/compressed like any other message. DDL executed on the node is
broadcast; `attach_peer` emits `NEW_NODE` + `UP`. There is no gossip, so events
reflect this process only.

## Paging

The engine returns an opaque `paging_state` when a page is truncated. The
native codec round-trips it; the same bytes are exposed as hexadecimal by the
admin workbench so an operator can page through results there too.

A request **without** the `Page_size` flag is unlimited — the engine's
`page_size` setting is not a cap, and the reply carries no paging state. Only
the client's flag creates a page.

## Errors

Typed error payloads are emitted for `UNAVAILABLE` (consistency, required,
alive), `WRITE_TIMEOUT` (consistency, received, block-for, write type),
`READ_TIMEOUT` (consistency, received, block-for, data-present),
`UNPREPARED` (id) and `ALREADY_EXISTS`/`INVALID` (keyspace/table).

## Testing

The wire suite is a **duplex harness, not a socket**:
`crates/handler-cassandra/tests/native_protocol.rs` drives the codec over a
`tokio::io::duplex` pipe — no TCP listener is opened — covering v4/v5
handshakes, v5 LZ4 framing, tracing, warnings, schema/topology events, prepared
execute and metadata ids, paging and batch marker shifting.
`src/framing.rs` has unit tests for CRC24/CRC32 known answers, frame
splitting/reassembly and the v4/v5 compression paths, and the refusal probes
live with the wire tests. The broadcast bus's `Lagged` contract is pinned in
`tests/engine_crud.rs`; the connection-level `Lagged` arm in
`handler.rs::serve_engine` is **not** exercised, because a duplex harness
cannot force the bus to stall behind a reader, and it is not claimed as covered.
No live third-party driver is run in CI; the wire tests use the documented
framing directly.
