# `spacestorage-codec` — shared codecs and the `SSB1` block format (021)

`003` `contracts/codecs.md` names `crates/codec` as the owner of the encoding and
compression registries; this crate is that owner. It is also the **single**
owner of the `snappy`/`zstd`/`lz4`/`none` codecs — `crates/handler-prometheus`
and `crates/timeseries` consume `spacestorage-codec` and never depend on `snap`,
`structured-zstd` or `lz4_flex` themselves.

## Dependency approval (021 T002)

| Crate | Licence | Pure Rust | Used for |
|-------|---------|-----------|----------|
| `snap` | BSD-3-Clause | yes — no build script, no C | `snappy` block format (codec registry and Prometheus remote write/read) |
| `lz4_flex` | MIT | yes — no build script, no C | `lz4` block codec |
| `structured-zstd` | Apache-2.0 | yes — no FFI, no cmake, no system zstd | `zstd` frames, levels 1..=11, default 3 |
| `crc32fast` | MIT/Apache-2.0 | yes | `SSB1` header CRC32 over the pre-encryption payload |
| `ruzstd` (**dev-only**) | MIT | yes | independent zstd decoder that cross-checks `structured-zstd` frames in both directions |

- **No `*-sys` crate in the graph**: no `zstd-sys`, no `snappy-sys`, no C
  toolchain and no `protoc` are required (constitution I).
- `ruzstd` is a plain `[dev-dependencies]` entry of this crate. It is never a
  workspace runtime dependency and is never feature-gated — the `020`
  `instant-distance`/`vicinity` precedent.
- A consequence recorded honestly: `structured-zstd` 0.4 declares
  `rust-version = 1.92`, above the workspace's declared `1.88`. The build
  toolchain here is newer, and no C dependency is introduced; the MSRV bump is a
  fact of this dependency, not a design choice of the feature.

## Frozen ids

Encoding and codec ids are `u16` and **frozen** — headers written today stay
readable across releases (`021` FR-042):

| Encoding | id | Meaning |
|----------|----|---------|
| `plain` | 0 | fixed-width / length-prefixed |
| `delta` | 1 | delta-of-delta + zigzag varint (`003` meaning, unchanged) |
| `delta1` | 2 | first-order delta + zigzag varint (additive, `021` FR-003) |
| `gorilla` (`xor`) | 3 | XOR bitstream |
| `dictionary` | 4 | per-block dictionary, overflow falls back to `plain` |
| `rle` | 5 | run-length over the symbol stream |

| Codec | id | Levels |
|-------|----|--------|
| `none` | 0 | — |
| `snappy` | 1 | — |
| `zstd` | 2 | 1..=11, default 3 |
| `lz4` | 3 | — |

`delta` keeps its `003` delta-of-delta meaning; there is no `delta-of-delta` id
of its own and no baseline id changed meaning. `delta1` is the one new id.
