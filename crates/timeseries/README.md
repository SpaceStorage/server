# `spacestorage-timeseries` — time-series engine (021)

The engine behind the `003` abstract datatype interface. It makes the inert
time-series inventory names real without adding a second type hierarchy: the
`timeseries` (L3) and `timeseries_segment` (L2) descriptors, the `lsm_tree`
layout and the additive `mergetree` L0 layout all register through
`TypeCatalog::register_timeseries_extension()` in `crates/types`
(`specs/021-timeseries-engine/contracts/type-registration.md`).

Every query language surface (Prometheus, CQL, ClickHouse, generic `TypeOp`)
lowers into the shared `005` planner; this crate supplies native operations as
capability descriptors and never a protocol-private execution path (FR-064).

## Module map

| Module | Role |
|--------|------|
| `model/` | `TimeSeriesContainer`, engine options with provenance, series identity, samples, selectors |
| `series_id.rs` | the frozen 64-bit series id over the shared stable hash |
| `memtable.rs` | sorted in-memory buffer per partition group, flush state machine |
| `wal.rs` | engine-tagged `013` WAL payloads (`TSW1` + op + version) and LSN-ordered replay |
| `part/` | immutable part writer/reader and partition/series/time pruning |
| `index/` | mergeset-like label postings, the merged view and matcher compilation |
| `partition.rs` | UTC `epoch:<n>` time partitions and whole-partition drop |
| `merge.rs` | size-tiered L0 and levelled L1+ merge with dedup |
| `retention.rs` | whole-partition retention and per-series TTL |
| `rollup.rs` | rollup rules, the reserved `resolution` label, watermark scheduling |
| `tombstone.rs` | time-bounded series tombstones and cleanup |
| `snapshot.rs` | the consistent container snapshot artifact |
| `write_bounds.rs` | the single write choke point (`bounds → reserved label → out-of-order → WAL → MemTable → ack`) |
| `promql/` | in-house lexer/parser/AST and lowering into `005` (no evaluation) |
| `prompb/` | in-house protobuf wire codec (no `prost`, no `protoc`) |
| `eval/` | native operator kernels invoked by the executor |
| `canonical.rs` | canonical v1 payloads per type/operation |
| `descriptor.rs` | the six `OperationSpec`s (metadata only, no data read) |
| `capability.rs` | three-status capability table plus the artifact generator |
| `observability.rs` | additive `db_ts_*` and `spacestorage_timeseries_*` series |
| `error.rs` | named refusals (R23) |

## Invariants

**Bounded blocking pool (constitution II / FR-034).** Fsync, flush,
merge/compaction, retention drops, rollup materialization, label-index rebuild,
rollup-watermark persistence and snapshot serialization all run on the bounded
blocking pool. They never run on a Tokio async worker, and a `parking_lot`
critical section is never held across an `.await`. The MemTable insert is a
short critical section; queries pin an `Arc` manifest and read immutable parts
without a global lock.

The seam (`blocking.rs`) records one named `BlockingSeam` per offloaded site, so
"no fsync on an async worker" is measured rather than asserted: `flush`,
`merge`, `retention`, `clean_tombstones`, `downsample_fold`,
`rollup_watermark_save`, `wal_append*`, `index_build`, `snapshot_capture` and
`engine_open` are all named sites, and the unit cases `t142`, `t148`, `t222` and
`t230` assert the contexts of those entries.

**What the blocking-pool invariant covers.** Two paths are deliberately outside
it, and this is the boundary:

- **Engine open** (`TimeSeriesEngine::open_persistent`). The filesystem work that
  can create or delete files — `create_dir_all`, the manifest read and the orphan
  reap — runs on the blocking pool under the `engine_open` site. The remaining
  read-only step, `RollupWatermarks::load`, is a `read_to_string` with no fsync.
  Opening a container is a startup/lifecycle action, not a per-request path.
- **The WAL open** (`DriveWal::open`), which is the `013` crate's own async open.

Neither path performs an fsync on the caller's async thread; everything that
does fsync is a named, recorded seam site.

**No parallel type hierarchy.** `lsm_tree` and `mergetree` are two **layout
policies over one primitive set** (MemTable + WAL + immutable parts + label
index). Neither introduces its own catalogue, its own descriptor family or its
own operation namespace; both are selected per container and both answer the
same six operations.

**One write choke point.** Bounds, reserved-label and out-of-order gates,
together with the WAL append and the durable ack, are reached through
`write_bounds.rs` only, so no protocol surface can bypass a gate (FR-120).

**Complete-product only.** Not linked into `FirstBinary`; `017`, `019` and
`020` must not regress (FR-075).
