# Contract: v5 framing, integrity, and compression

**Feature**: `specs/024-cassandra-native-protocol` | **Surface**: bytes between
envelopes and the socket | **Code**: `crates/handler-cassandra/src/framing.rs`
(LZ4 primitives via `spacestorage-codec` `compress_lz4_block` /
`decompress_lz4_block`, `lz4_flex`)

## Version and negotiation

- `OPTIONS` → `SUPPORTED` (`frame.rs::encode_supported`) multimap:
  `CQL_VERSION = [3.4.6]`, `COMPRESSION = [lz4]`,
  `PROTOCOL_VERSIONS = [4/v4, 5/v5]`.
- A `STARTUP` naming any version other than 4 or 5 is refused with
  `ERROR PROTOCOL_ERROR` whose message names `4/v4, 5/v5`
  (`handler.rs::supported_versions_message`) — FR-CNP-001.
- **The handshake is unframed until the `STARTUP` reply.** `OPTIONS`/`SUPPORTED`
  before `STARTUP` and the `READY`/`AUTHENTICATE` reply travel in the plain v4
  layout; the codec swaps right after that reply, so the client's
  `AUTH_RESPONSE` and the server's `AUTH_SUCCESS` are already framed — FR-CNP-004.
- An unserved major version is refused with a `PROTOCOL_ERROR` envelope encoded
  in the v4 layout (`0x84`), as Cassandra answers an unknown version with the
  highest layout it can guarantee the client decodes.

## v5 uncompressed frame

```
[3-byte LE header][3-byte CRC24][payload (envelope stream)][4-byte CRC32]
```

- Header: 17-bit payload length + self-contained bit, little-endian
  (`put_u24`/`read_u24`).
- The self-contained bit means the payload holds one or more **whole**
  envelopes, so the peer may process it immediately. Every frame of an envelope
  that spans frames clears it — the tail included, since the tail is the end of
  an envelope, not an envelope of its own. `WireCodec::encode_v5` sets the bit
  only when the whole envelope fits in one frame (`chunks.len() == 1`) —
  FR-CNP-012.
- CRC24: over the 3 header bytes only, seed `0x875060`, polynomial
  `0x1974F0B`, MSB-first shift (`crc <<= 1`, test `0x0100_0000`), masked to 24
  bits — FR-CNP-010.
- CRC32: `crc32fast` over the four seed bytes `FA 2D 55 CA` followed by the
  payload (no header bytes) — FR-CNP-011.
- Payload length is capped by the 17-bit field itself (`V5_MAX_PAYLOAD =
  (1<<17)-1`), so a larger value cannot be encoded: the `> V5_MAX_PAYLOAD` check
  is defensive, and the live guard is the reassembled envelope body
  (`MAX_BODY_LEN`). Reserved header bits are masked and ignored.

## v5 compressed frame (LZ4 negotiated)

```
[8-byte LE header (17-bit compressed len, 17-bit uncompressed len,
 self-contained bit, CRC24)][compressed payload][4-byte CRC32]
```

The self-contained bit sits at bit 34 here and carries the same meaning as in
the uncompressed frame; it is set only for a frame that holds the entire
envelope.

- Payload is a **raw LZ4 block** — no size prefix inside the payload
  (FR-CNP-014).
- `uncompressed length == 0` ⇒ the payload is stored as-is, still
  CRC-protected (FR-CNP-022): a payload that does not shrink under LZ4 is sent
  stored, never larger-than-original silently.
- Decompression is bounded by the declared uncompressed length
  (`decompress_lz4_block(input, expected)` errors on mismatch) — FR-CNP-023.

## v4 compressed body (unchanged from 002)

Envelope body = big-endian `[int]` uncompressed length + raw LZ4 block, with
envelope header flag `0x01` set — FR-CNP-021. v5 never uses this layout.

## Envelope streams and reassembly

A v5 payload is a stream of envelopes: several envelopes may share a frame, and
one envelope may span frames. `WireCodec::pending_envelopes` carries partial
bytes across reads; envelopes are executed in arrival order and a partial
envelope is never executed or double-consumed — FR-CNP-012.

## Failure handling

Any CRC24 mismatch, CRC32 mismatch, impossible length, or an envelope whose
declared body length exceeds `MAX_BODY_LEN` is `ERROR PROTOCOL_ERROR` followed by
connection termination — never best-effort parsing, never a desynchronised
stream — FR-CNP-013. An envelope that is merely **incomplete at a frame
boundary** is a different case: it stays buffered and is never executed, because
envelopes are allowed to span frames (FR-CNP-012). Only an envelope that can
never complete is fatal. `SC-CNP-002`: 100% of
corrupted frames in the negative test set are rejected and zero statements
execute from them.

## Compression negotiation

`STARTUP` `COMPRESSION` accepts only `lz4` (case-insensitive). Any other value
(`snappy`, …) is `PROTOCOL_ERROR` naming the codec; `SUPPORTED` never
advertises a codec the build cannot serve — FR-CNP-020. No compression ratio
claim or `uncompressed length` that disagrees with the bytes sent is ever
emitted — FR-CNP-015.

## Evidence

| Claim | Test (`crates/handler-cassandra`) |
| --- | --- |
| CRC24 stability/masking | `crc24_is_stable_and_masked` (unit, framing) |
| v4 uncompressed roundtrip | `v4_roundtrip_uncompressed` (unit) |
| v4 compressed body layout | `v4_roundtrip_lz4` (unit) |
| v5 uncompressed framing | `v5_roundtrip_uncompressed` (unit) |
| v5 LZ4 framing incl. stored-raw | `v5_roundtrip_lz4` (unit) |
| Envelope splitting/reassembly | `v5_splits_large_envelopes_and_reassembles` (unit) |
| Self-contained bit (1 whole, 0 on every split frame) | `v5_self_contained_bit_is_clear_on_every_split_frame` (unit, 3-byte and 8-byte headers) |
| CRC32 rejection | `v5_byte_flip_fails_crc32` (unit) |
| Checksum construction vs the protocol | `crc32_matches_the_protocol_known_answer` (unit) |
| CRC24 rejection | `v5_header_flip_fails_crc24` (unit) |
| Hostile `uncompressed length` refused | `hostile_uncompressed_length_is_refused` (unit) |
| Partial frames buffered | `v5_partial_frames_wait_for_more_bytes` (unit) |
| Compression name parsing | `compression_negotiation_parses_names` (unit) |
| End-to-end framed session | `v5_negotiates_framing_and_serves_queries`, `v5_with_lz4_negotiates_compression` (wire) |

FR-CNP-023 is covered by `hostile_uncompressed_length_is_refused`: a declared
`uncompressed length` that disagrees with the LZ4 block content is refused, not
merely coded.

## Deviations and open items

- None on this surface's layouts or constants — verified against the 4.1 and
  5.0 spec docs this cycle.
- The legacy no-engine dialect still answers an *unframed* v5 envelope for the
  compatibility smoke test (`wire_cassandra_native_v5_must_smoke` in
  `crates/conformance/tests/compat_wire_handlers_complete.rs`); this is a
  documented quirk of that path, not a v5 capability claim (FR-CNP-072).
