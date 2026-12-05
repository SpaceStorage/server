# Phase 0 Research — Native ClickHouse-Compatible Analytical Database

**Feature**: `specs/025-clickhouse-analytics` | **Date**: 2026-12-03

**Method**: every decision below was checked against the working tree, not against memory. Each
entry names the real files and line ranges that support it, the alternative that was rejected, and
the consequence for the W0/W1 file-level design in [`plan.md`](plan.md). Where the spec's
clarifications (Q1–Q5) already decide a point, the entry records the implementation shape rather
than re-litigating it.

**Scope of this research**: only what W0/W1 needs. W2–W7 are allowed to change algorithms inside
the seams fixed here (merge policy, operator implementations, extra IR nodes), but not the seams
themselves: one planner/IR, one durability source, one blocking seam, one wire mapping.

## Decision summary

| # | Decision | Blocks | Confidence |
|---|---|---|---|
| R1 | New `crates/columnar`; do **not** generalize `crates/timeseries` | W1 | High (spec §"Generic columnar crate") |
| R2 | Part = `CLP1` container of per-granule, per-column `SSB1` blocks + marks + sparse key index + footer | W1 | High |
| R3 | Sparse primary index is a footer array of `(key_tuple, mark_offset)`, binary-searched per part | W1 | High |
| R4 | W1 merge is size-tiered L0→L1 + levelled L1+, no dedup, write-then-swap | W1 | High |
| R5 | WAL payload is a `CCP1` envelope inside `WalRecordType::Put`; one record per block | W1 | High (Q3/Q4) |
| R6 | Group commit uses `append_pending`/`flush_pending`/`await_durable`, never per-record fsync | W1 | High |
| R7 | Blocking seam moves to `crates/storage/src/blocking.rs`; `timeseries` re-exports | W1 | High |
| R8 | IR: one `LogicalRequest::Relational`, 13 additive `RelationalNode`s, `Expr`, `ColumnarTableInfo` | W0/W1 | High |
| R9 | `PlannerEngine` gets an **async** relational entry that reuses the existing admit/record sequence | W1 | High |
| R10 | `ColumnarPrune` is computed in `planner::analyze`, not by the executor | W1 | High |
| R11 | Format encode/decode lives in `columnar::format`; handlers only choose it | W1 | High |
| R12 | `system.*` are synthetic descriptors over live state (no synthetic rows) inside the relational plan | W1 | High |
| R13 | Refusals map through one `chsql::refusal` table; native `Exception(69)`, HTTP `X-ClickHouse-Exception-Code` | W0/W1 | High |
| R14 | Feature wiring: `handler-clickhouse/clickhouse`, `node/clickhouse`, `ch-*` forwards | W0 | High (Q2) |
| R15 | Conformance: one `ch_core_*` binary per surface + one `ch_core_gate` non-regression binary | W1 | High |

---

## R1 — A new `crates/columnar`, not a generalized `crates/timeseries`

**Decision**: create `crates/columnar` as a sibling of `crates/timeseries`; keep `021` untouched
except for a re-export in `blocking`. `columnar` depends on `query`, `storage`, `codec`, `types`,
`observability`, `tenancy`, `authz`, `config` — never the reverse.

**Why the time-series part cannot be generalized**:

- The `021` part is series-keyed and fixed-width by construction: one block per series with exactly
  four columns (`crates/timeseries/src/part/writer.rs:1-39`), and the payload layout hard-codes
  timestamps/ordinals/expires/values (`crates/timeseries/src/part/writer.rs:20-31`).
- Its index maps one `u64` series id to one block offset
  (`crates/timeseries/src/part/mod.rs:41-44,156-158`). An analytical table needs a tuple key
  (`ORDER BY (a, b, c)`) and a mark per granule per column.
- Its memtable is a `BTreeMap<(series_id, ts), MemEntry>` whose merge dedups on `(series, ts)`
  (`crates/timeseries/src/memtable.rs:4`, `crates/timeseries/src/merge.rs:134-166`). Plain
  `MergeTree` must **not** dedup (FR-CH-077).
- The `PartMeta`/manifest shape carries `epoch`/`interval_ms`/`series_min`/`series_max`
  (`crates/timeseries/src/part/mod.rs:76-138`), none of which mean anything for a generic table.

**Rejected alternative**: add an optional "generic columns" mode to `timeseries`. It would either
change the meaning of existing `SSB1` payloads (breaking `021` readers and T133's
codec/encoding-switch test) or produce a branching reader with two incompatible footers, which is a
parallel storage hierarchy by another name.

**What is reused rather than copied**: the `SSB1` block framing/CRC/AEAD header and codec ids come
from `crates/codec` (`crates/codec/src/block.rs:1-30,143,171`), not from `timeseries`. The
publication discipline (write file → fsync → tmp+rename manifest → dir fsync → swap → reap) is
mirrored from `crates/timeseries/src/part/mod.rs:1-16`, with the state machine restated in
[`contracts/manifest-and-recovery.md`](contracts/manifest-and-recovery.md).

**Consequence**: two storage engines coexist deliberately, each owning a different model. The
product's L0 layout `mergetree` is reused from the `003` inventory
(`specs/003-type-system/contracts/type-inventory.md:96`); only the L3 model `columnar_table` is new.

---

## R2 — Part / granule / mark / footer format

**Decision**: one part file is a `CLP1` container:

```text
header      CLP1 | format_version u16 | flags u16 | header_len u32 | table_id[16] | part_name
data        for granule 0..G: for column 0..C: SSB1 block (codec header + payload)
key index   for granule 0..G: first key tuple (encoded) | data offset u64
marks       for each (granule, column): offset u64 | compressed_len u32 | uncompressed_len u32
min/max     for each (granule, column): present u8 | min bytes | max bytes
footer      CLF1 | version u16 | counts | section offsets | footer_crc32 | footer_len u32
```

**Rules fixed at W0 (types only) and implemented at W1**:

1. A **granule** is `index_granularity` rows (default 8192) and is the unit of decode and pruning.
   The last granule is short; the footer records `rows` per granule so a short tail is not inferred
   from block length.
2. A **mark** exists for every `(granule, column)` pair even when the column is not projected; the
   reader uses marks to jump to one column chunk without walking earlier columns. This is the real
   difference from `021`, where a block *is* the row unit.
3. Each column chunk is an `SSB1` block whose payload carries **one** encoding id (the block
   header's) and whose payload is `row_count u32 | null_bitmap_len u32 | null_bitmap | encoded
   rows`. W1 has no `Nullable`, so `null_bitmap_len = 0`; the field exists from day one because
   FR-CH-047 later needs it and changing the payload later would be a format break.
4. Encoding ids are from `crates/codec`: `Plain` for W1; `Delta`/`Delta1`/`Gorilla`/`Dictionary`
   remain available per column and are selected only after a measured win (W3). The reader honours
   the id in each block, so a mixed part is valid — same property `021` proved in
   `crates/timeseries/src/part/writer.rs:514` (`t133`).
5. Compression is per block via `crates/codec::Codec`; W1 default is `LZ4`, `NONE` and `ZSTD` are
   accepted and recorded per block (FR-CH-088). `Snappy` is accepted only if
   `crates/codec`'s pure-Rust path already supports it; otherwise DDL refuses it by name rather
   than silently substituting.
6. `min/max` is stored **per granule per column**, not per part only (FR-CH-067). It is encoded in
   the column's order-preserving byte form (see `contracts/part-format.md` §4). `Float64` `NaN`
   makes the summary `present = 0`; a missing summary disables pruning for that granule, it never
   prunes it away.
7. Part name is `<partition_id>/<level>-<seq>.part`, deterministic and free of data values
   (FR-CH-069). `seq` is allocated by the manifest under the table lock.

**Rejected alternatives**: (a) one `SSB1` block per part — cannot prune granules, and a whole-part
decode is exactly the model `021` already outgrew; (b) Parquet/ORC — new dependency, no reuse of
`crates/codec`, and the spec's part framing must be ours (FR-CH-086); (c) JSON footer like `021`'s
`manifest.json` — the footer holds derived offsets and checksums and must be parseable without
float/JSON ambiguity; `CLF1` is fixed-width.

**Consequence**: `data-model.md` and `contracts/part-format.md` are normative for W1; `codec` gains
no new public API.

---

## R3 — Sparse primary key index

**Decision**: each part carries a footer array `key_index: Vec<(KeyTuple, u64)>` with one entry per
granule, sorted by `KeyTuple`; `KeyTuple` is the concatenation of the `ORDER BY` columns encoded in
order-preserving form. Lookup is `binary_search` for the last entry `<= target`, then a scan from
that granule; range pruning uses the same array plus per-granule `min/max` on the key columns.

**Why not a separate index file**: `021` keeps the sparse index **in the footer**
(`crates/timeseries/src/part/mod.rs:41-44,156-158`) precisely so a part is self-describing and a
part transfer is one file (FR-CH-086). W1 follows that shape for the same reason; the index is
small (granules, not rows).

**Why the key tuple is encoded, not typed**: the part writer is generic over the table descriptor
and must not depend on `chsql`; the `ValueDomain` in `ColumnarTableInfo` is the only type source.
Encoding rules per domain are in `contracts/part-format.md` §4. Ordering is bytewise for all W1
domains, including signed integers (sign-bit flip) and strings (raw UTF-8 bytes), which matches
ClickHouse's ordering for those types. `Float64` is a data type only; it is refused as a table
sorting-key or primary-key column with `36` at DDL time, because bytewise encoding of IEEE-754 has no
total order once `NaN`, `-0.0`, and the sign bit are in play, and a wrong sparse index is worse than
a refusal.

**Consequence**: `index/sparse.rs` is a pure encoder/decoder plus binary search; no async, no I/O.
W1 prunes only on the **prefix** of the `ORDER BY` tuple that the `WHERE` constrains with literal
bounds. A non-prefix predicate still works (filter after scan) but does not prune; that is recorded
in the read counters rather than claimed.

---

## R4 — Merge policy and merge durability

**Decision**: W1 implements the `021` policy shape — size-tiered `L0` (`l0_trigger` comparable
parts → one `L1` part) and levelled `L1+` (`level_trigger` parts → next level) — lifted from
`crates/timeseries/src/merge.rs:31-125`, with **dedup disabled**. A merge job is:

```text
select inputs (same partition, comparable levels)
  → write output part to <partition>/<level+1>-<seq>.part.tmp
  → fsync file
  → append CCP1 MergeCommit (durable)
  → publish manifest generation (tmp+rename+dir fsync)
  → arc-swap the in-memory part set
  → delete inputs
```

**Why merge is durable before the swap**: a crash after the output file is fsynced but before the
manifest rename must leave the old manifest authoritative and reap the output as an orphan. That is
already the `021` rule (`crates/timeseries/src/part/mod.rs:10-16`). The `MergeCommit` record is what
lets recovery distinguish "orphan output" from "output that was published but the manifest write was
lost"; without it, recovery would have to trust file existence, which is exactly the ambiguity
FR-CH-090 forbids.

**Why no dedup in W1**: FR-CH-077 explicitly forbids dedup for plain `MergeTree`. `Replacing`/
`Summing`/`Collapsing` semantics are W3 engine work; the merge module keeps a `MergeSemantics`
enum with only `Plain` constructed in W1 so the seam exists without pretending.

**Consequence**: `merge.rs` owns policy + scheduler + job execution; it never mutates a published
part. The scheduler is one bounded task per node, holding an admission token per job, waits on a
`CancellationToken`, and exposes `system.merges` rows (R12).

---

## R5 — WAL layout inside `WalRecordType::Put`

**Decision**: `WalRecordType` is not extended. Every columnar record is `Put` with a `CCP1` payload:

```text
CCP1 | version u16 | kind u8 | flags u16 | table_id[16] | schema_version u64 |
command_id[16] | body_len u32 | body | crc32(body) u32
```

`kind`:

| kind | body | written when |
|---|---|---|
| `1 InsertBlock` | `block_seq u64 | row_count u32 | column_count u16 | per column: column_id u16, domain_tag u8, payload_len u32, plain payload` | once per parsed block, after validation |
| `2 CreateTable` | descriptor JSON (`ColumnarTableInfo`, canonical field order) + `descriptor_crc32` | after catalog validation, before ack |
| `3 DropTable` | `table_id[16] | name` | after readers of the old generation have drained or been cancelled |
| `4 MergeCommit` | `output_part | input_parts | level u8 | rows u64 | min_key | max_key | output_footer_crc32 | flushed_lsn` | after output part fsync, before manifest swap |
| `5 Mutation` | reserved W2; W1 never writes it and recovery refuses it by name | — |

`container_id` is the table UUID (so the existing AEAD AAD binds the record to the table), `stamp`
is the block sequence for inserts and the manifest generation for DDL/merge. Recovery reads
`record.container_id` + `record.payload`; it never needs a new `WalRecordType` and never parses a
`Put` outside `crates/columnar/src/wal.rs`.

**Why not a new record type**: `WalRecordType` is a closed 1/2/3 enum in
`crates/storage/src/wal/record.rs:11-25`; adding a variant changes the on-disk segment format for
every drive and every `013` consumer. The Q3 clarification already chose the in-payload
discriminator, and `021` proved the pattern with `TSW1` inside `Put`
(`crates/timeseries/src/wal.rs:26-28,153-175`).

**Why descriptor JSON for DDL**: DDL frequency is negligible; the catalog already persists
`definitions.jsonl` as JSON (`crates/storage/src/definitions.rs:1-70`), and a canonical
`ColumnarTableInfo` JSON body keeps one descriptor representation between WAL replay and
`03`/`06`. Insert blocks stay binary because they are the hot path and must be byte-stable for
recovery idempotency.

**Consequence**: `columnar::wal` is the only module that knows `CCP1`. A future `013` truncation API
does not change this layout.

---

## R6 — Group commit, ack, and visibility (Q4)

**Decision**: the insert path is async end to end and acks **per block**:

```text
for each parsed block (CPU bounded by max_block_bytes = 64 MiB; heavier work via offload):
  → validate types/limits
  → wal.append_pending(table_id, block_seq, Put, CCP1_insert, key)
  → one wal.flush_pending() covers the whole group        // one fdatasync for N blocks
  → await_durable() per block as the group completes
  → insert that block into the memtable, advance its lsn, ack that block's row count
```

Records are appended **per block**, not per statement. One `flush_pending()` covers the group of
records accumulated so far, and each block is acknowledged individually once the group's
`fdatasync` returns and its own record is durable. There is no all-or-nothing request ack: a later
block that fails to parse, validate, or append does not un-ack blocks whose records are already
durable, and the statement ends with that block's error. The client therefore observes exactly the
blocks that were acknowledged (the successful prefix), never rows from a failed block.

`flush_pending` already offloads `write_and_sync` to `spawn_blocking`
(`crates/storage/src/wal/mod.rs:462-476,573-586`), so the fsync never runs on a Tokio worker
(constitution II). The per-record `append_durable_blocking`
(`crates/storage/src/wal/mod.rs:381-431`) is **not** used: it serialises one fsync per record and
would satisfy Q4 literally while giving up group commit.

Block parsing is bounded by `max_block_bytes` (64 MiB), not by the 256 MiB memtable cap; a block
above the parse threshold is routed through `offload` so decoding/validation never blocks a Tokio
worker. The memtable cap still governs when a flush is triggered.

**Visibility**: a block is visible from the moment its durable record exists. The memtable holds
`(block_seq, lsn, rows)`; `flushed_lsn` is the highest lsn covered by a durable part. Reads see
`parts` + memtable blocks with `lsn > flushed_lsn`. There is no window in which a row is acked but
invisible: a block's ack is emitted after its `await_durable`, and the memtable insert happens before
that ack.

**Failure**: a block's failure returns `243 NOT_ENOUGH_SPACE` for a storage error or `1000` for an
invariant failure. Blocks already durable stay visible and acknowledged; the failed block is not
published. A retry re-sends from the failed block (or the whole statement, which is idempotent only
by `block_seq` within the same writer, not across a client retry). A retry after an ambiguous failure
(durable + ack lost) can duplicate rows in W1; replicated-insert dedup identity is FR-CH-146 (W4),
and W1 states the limitation in `contracts/wire-refusals.md` §7.

**Consequence**: `columnar::engine` owns the only ack decision; `exec/insert.rs` never calls
`fsync`.

---

## R7 — Blocking-pool seam placement

**Decision**: move `SeamLog`/`ExecContext`/`observe_site`/`offload` from
`crates/timeseries/src/blocking.rs` (whole module, 1-220) to `crates/storage/src/blocking.rs`;
`timeseries::blocking` becomes `pub use spacestorage_storage::blocking::*;` so every `021` path and
test compiles unchanged.

**Why**: the trait must be shared by two engines; leaving it in `timeseries` would make `columnar`
depend on `timeseries`, which inverts the dependency and drags the Prometheus model into a generic
storage crate. `storage` already owns durability and is the lowest common crate both engines use.

**One real change**: `offload` currently returns `Result<R, crate::EngineError>`
(`crates/timeseries/src/blocking.rs:136-140`). In `storage` it must return
`Result<R, StorageError>` (or be generic over the error via a mapping closure). The re-export in
`timeseries` maps `StorageError -> EngineError::Storage`, preserving the existing signature at the
call sites. This is a move + adapter, not a redesign.

**Consequence**: `columnar` records `part_write`, `merge`, `manifest`, `decode` sites through one
`SeamLog` injected by the node; conformance asserts `all_off_worker()` for each site.

---

## R8 — AST → `005` IR: named types and additive nodes

**Decision**: the SQL front end emits a **relational plan** into `crates/query`:

```rust
pub enum LogicalRequest {
    // … existing variants unchanged …
    Relational(Box<RelationalPlan>),
}

pub struct RelationalPlan {
    pub ir_version: u16,              // 1
    pub namespace: String,            // tenant namespace, not a SQL database
    pub database: Option<String>,
    pub table: String,
    pub root: RelationalNode,
    pub read_consistency: ReadConsistency,
    pub settings: BTreeMap<String, String>, // validated statement settings only
}
```

`RelationalNode` (13 variants, **all declared at W0**, only 7 constructed in W1):

| Variant | W1 | Purpose |
|---|---|---|
| `Scan` | yes | table or `system.*` source, projection + alias |
| `Values` | yes | `INSERT … VALUES` rows |
| `Filter` | yes | `WHERE` / `PREWHERE` (W2 uses it) |
| `Project` | yes | projection list, `*` expansion done in lowering |
| `Sort` | yes | `ORDER BY` keys, direction, nulls placement |
| `Limit` | yes | `LIMIT`/`OFFSET` |
| `Insert` | yes | target + column list + child (`Values` or `Project(Scan)`) |
| `Ddl` | yes | `CreateTable { info }` / `DropTable { name, if_exists }` |
| `Explain` | declared, refused | `EXPLAIN` (W2) |
| `Join` | declared, refused | FR-CH-012 (W2) |
| `Aggregate` | declared, refused | FR-CH-009 (W2) |
| `Window` | declared, refused | FR-CH-011 (W2) |
| `SetOp` | declared, refused | `UNION` (W2) |

`Expr` is pure data: `Column(ColumnRef)`, `Literal(LiteralValue)`, `Unary`, `Binary`, `Between`,
`InList`. `LiteralValue` is typed (`UInt(u64)`, `Int(i64)`, `Float(f64)`, `String(String)`,
`Date(i32)`, `DateTime(i64)`), so lowering never re-parses a literal string. `ColumnRef` is
`{ relation: Option<String>, name: String, ordinal: u16 }` — the ordinal is resolved by
`chsql::sema` against `ColumnarTableInfo` so the executor does not resolve names.

**Why `Box<RelationalPlan>` in one variant**: `LogicalRequest` is `Clone + PartialEq + Serialize`
(`crates/query/src/request.rs:258`); a boxed plan keeps the enum small and keeps plan serialization
versioned (FR-CH-038). The alternative — 13 new `LogicalRequest` variants — would duplicate the
planner's per-variant logic and make `request_usage`/`request_datatype` a 13-arm match.

**Why `values` rows carry untyped `Expr`**: the target column types are authoritative; `INSERT`
coerces literals to the declared domain in lowering (`sema` already verified each literal fits).
This prevents a client from choosing a narrower type and avoids a second type system.

**Consequence**: `contracts/ir-lowering.md` is the normative mapping table. `crates/query` gains no
dependency on `chsql`/`columnar`; the direction is `chsql -> query` and `columnar -> query`.

---

## R9 — Planner hooks, pruning, and async dispatch

**Decision**:

1. `EngineKind` gains `ColumnarScan`, `ColumnarInsert`, `ColumnarDdl` (additive; existing variants
   untouched, `crates/query/src/planner.rs:11-32`).
2. `PhysicalPlan` gains `pub columnar: Option<ColumnarPrune>` next to `timeseries`
   (`crates/query/src/planner.rs:59-67`), `#[serde(default)]` so old serialized plans still parse.
3. `planner::plan` computes `columnar_prune(&request)` with the same shape as
   `timeseries_prune` (`crates/query/src/planner.rs:169,206`).
4. `planner::analyze` (new, in `columnar_ir.rs`) walks the relational tree once and produces
   `ColumnarPrune`:

```rust
pub struct ColumnarPrune {
    pub table: String,
    pub partitions: Vec<String>,        // surviving partition ids (empty = all)
    pub partition_pruned: bool,
    pub key_ranges: Vec<PredicateRange>,// ORDER BY prefix bounds
    pub projected_columns: Vec<u16>,    // column ordinals to decode
    pub limit_hint: Option<u64>,        // for top-N and early stop
    pub read_columns: u16,
}
```

5. `PlannerEngine` gains `columnar: Option<SharedColumnarOps>` and
   `pub async fn execute_relational(...)`. The sync `execute_blocking` returns
   `ExecError::NotSupported("relational: use execute_async")` for `LogicalRequest::Relational`;
   the same is true for `LocalEngine`.
6. The existing sequence in `execute_blocking` (`crates/query/src/engine.rs:258-420`) is extracted
   into `prepare(namespace, request, options) -> Prepared { rec, pp, token, quota_hold }`, a
   **synchronous** function (tenancy/admission are sync), used by both paths. The async path then
   dispatches through `ColumnarOps` and calls the same `finish(rec, result)` bookkeeping.
7. `ColumnarOps` is an `#[async_trait]` supertrait of a sync `ColumnarCapability` (mirroring
   `TimeseriesOps`, `crates/query/src/capability.rs:49-95`):

```rust
pub trait ColumnarCatalog: Send + Sync {
    fn table_info(&self, namespace: &str, database: Option<&str>, table: &str)
        -> Result<ColumnarTableInfo, ExecError>;
    fn list_tables(&self, namespace: &str)
        -> Result<Vec<ColumnarTableInfo>, ExecError>;
}

pub trait ColumnarCapability: ColumnarCatalog {
    fn supports(&self, op: ColumnarOp) -> bool; // Scan/Insert/Ddl/System
}

#[async_trait]
pub trait ColumnarOps: ColumnarCapability {
    async fn execute(&self, ctx: ColumnarExec<'_>) -> Result<QueryResult, ExecError>;
    fn admission(&self) -> &AdmissionController;
    fn metrics(&self) -> &ColumnarMetrics;
}
```

`ColumnarExec` carries `namespace`, `session`, `protocol`, `&RelationalPlan`,
`Option<&ColumnarPrune>`, `&QueryOptions`, `&CancelToken`, and the already-acquired `AdmissionToken`
is held by the caller.

**Why pruning belongs in the planner**: FR-CH-114/115 require pruning to be visible in the query
profile and applied per part before blocks are decoded. If the executor derived it, `EXPLAIN` and
the profile could disagree with what ran — the failure FR-CH-018/033 prohibit. `ColumnarPrune`
carries only decisions, not part lists (parts change between planning and execution); part-level
filtering happens in the executor against the same ranges.

**Why a shared `AdmissionController`**: `dispatch.rs` constructs a `PlannerEngine` per statement
(`crates/handler-clickhouse/src/dispatch.rs:182-189`), so the current per-engine controller is a
fresh budget per statement. W1 injects one `Arc<AdmissionController>` into every engine the node
builds and into `ColumnarEngine` (for merges), and the node owns it.

**Consequence**: no second executor; the sync handlers keep their path for non-relational requests,
and only ClickHouse statements take the async path.

---

## R10 — Where format encode/decode lives

**Decision**: all five W1 formats are implemented in `crates/columnar/src/format/` over the
`ColumnarTableInfo` + decoded rows, not in the handler:

```text
format::native::{encode_block, decode_block}   // ClickHouse Native column payloads
format::rowbinary::{encode, decode}
format::csv::{encode, decode}
format::tsv::{encode, decode}
format::jsoneachrow::{encode, decode}
```

`QueryResult` (`crates/query/src/catalog_exec.rs:17-23`) is the text-row interchange used by the
existing engine, but W1's format encoders need typed values, so `ColumnarOps::execute` returns
`ColumnarResult { schema: Vec<ColumnMeta>, batches: Vec<ColumnBatch> }` internally; the handler
converts it to `QueryResult` for the legacy surface and asks `columnar::format` for bytes when the
statement names a format. The handler never knows a type's binary layout.

**Why not in the handler**: FR-CH-027 says the SQL front end must not depend on storage or wire, and
the handler is the wire. Putting Native encoding in `handler-clickhouse` would also duplicate it for
future gRPC/Arrow surfaces and make it untestable without a socket.

**Consequence**: `native.rs`/`http.rs` call `format::encode(...)` and write bytes; W1 can unit-test
byte-for-byte packets with no handler.

---

## R11 — `system.*` virtual sources

**Decision**: the four W1 system tables are real relational plans:

- `system.tables`, `system.columns`, `system.parts`, `system.merges` are described by
  `ColumnarCatalog::table_info` with `TableSource::System(SystemTable)`.
- `Scan { database: Some("system"), table: "parts" }` lowers to `ColumnarOp::System(system_table)`
  and executes as a generator in `columnar::system`, producing the same `ColumnBatch` shape.
- The generator reads the live `Manifest` snapshot, the live catalog entries, and the live merge
  scheduler state; it never caches a row set across requests.
- Any `system.*` name in the known-but-unbuilt set (`databases`, `settings`, `functions`,
  `metrics`, `query_log`, `part_log`, `processes`, `replicas`, `replication_queue`,
  `distributed_ddl_queue`, `clusters`, `zookeeper`, `mutations`, `disks`, `storage_policies`)
  refuses with `48 NOT_IMPLEMENTED` naming the table. Any other `system.*` name refuses with
  `60 UNKNOWN_TABLE`.

**Why not materialize system rows in a catalog table**: FR-CH-037 says system queries must not
bypass the planner, and FR-CH-017 requires live catalog data. A generator behind `Scan` is the only
shape that satisfies both without a mutable shadow table.

**W1 column subsets** (documented as a limitation, not a fake): `uuid`/`metadata_modification_time`
are omitted rather than typed as `String`; `min_date`/`max_date` are omitted in favour of
`min_key`/`max_key` because `Nullable(Date)` is not a W1 type. The exact column list is in
`contracts/wire-refusals.md` §6.

**Consequence**: `system.rs` is read-only and cannot be the source of a write. A user table named
`system` is refused at DDL with `36`.

---

## R12 — Refusal/error mapping to native and HTTP

**Decision**: one table in `crates/chsql/src/refusal.rs` maps a typed `ClickHouseError` to a code,
a symbolic name, and a message; both transports render the same object:

| Situation | Code | Symbol |
|---|---|---|
| Unsupported statement form, clause, type, engine, setting, format | 48 | `NOT_IMPLEMENTED` |
| Syntax error with span | 62 | `SYNTAX_ERROR` |
| Unknown table | 60 | `UNKNOWN_TABLE` |
| Unknown database/namespace | 81 | `UNKNOWN_DATABASE` |
| Unknown column/alias/identifier | 47 | `UNKNOWN_IDENTIFIER` |
| Function call (all functions in W1) | 46 | `UNKNOWN_FUNCTION` |
| Expression type mismatch | 53 | `TYPE_MISMATCH` |
| Invalid argument (limit, FixedString N, setting value, column list) | 36 | `BAD_ARGUMENTS` |
| `CREATE` without `IF NOT EXISTS` and exists | 57 | `TABLE_ALREADY_EXISTS` |
| Concurrency admission | 202 | `TOO_MANY_SIMULTANEOUS_QUERIES` |
| Quota | 201 | `QUOTA_EXCEEDED` |
| Sort/memtable budget | 241 | `MEMORY_LIMIT_EXCEEDED` |
| Unsatisfiable read consistency / timeout | 159 | `TIMEOUT_EXCEEDED` |
| RBAC denial | 497 | `ACCESS_DENIED` |
| Storage full | 243 | `NOT_ENOUGH_SPACE` |
| Internal invariant (never a user error) | 1000 | `POCO_EXCEPTION` |

**Native**: replace the fake `Data` packet at
`crates/handler-clickhouse/src/native.rs:300-335` with a real `Data` block (type 2: table name,
block info, column count, row count, then per column name/type/custom-flag/data) and an
`Exception` packet (type 69: `code Int32`, `name String`, `message String`, `stack_trace String`,
`has_nested UInt8 = 0`). `Ok` remains `EndOfStream` (5).

**HTTP**: `render` (`crates/handler-clickhouse/src/http.rs:305-320`) returns `(status, body,
content_type)`; status is 200 for success and 500 for a ClickHouse exception, with
`X-ClickHouse-Exception-Code: <code>` and `X-ClickHouse-Summary` on both. `write_http` changes from
`&str` to `&[u8]` so `Native`/`RowBinary` can be sent. `FORMAT` selects the encoder; an unknown
format refuses `48`.

**Why 500 and not 400**: ClickHouse's HTTP interface returns 500 for server exceptions and the
code lives in the header/body; the current `400` (`http.rs:315`) is one of the compatibility bugs
W1 exists to fix. Client errors (bad request framing, auth) keep their existing 4xx.

**Consequence**: `contracts/wire-refusals.md` is the single matrix; a conformance test asserts one
row per code on both transports.

---

## R13 — Feature wiring (Q2 implementation shape)

**Decision**:

```toml
# crates/handler-clickhouse/Cargo.toml
[features]
clickhouse = ["dep:spacestorage-chsql", "dep:spacestorage-columnar"]

# crates/node/Cargo.toml
[features]
clickhouse = ["spacestorage-handler-clickhouse/clickhouse"]

# crates/release-profile/Cargo.toml
[features]
ch-core = ["spacestorage-config/ch-core"]
ch-analytics = ["ch-core"]
ch-types = ["ch-analytics"]
ch-cluster = ["ch-types"]
ch-surface = ["ch-cluster"]
ch-ui = ["ch-surface"]
ch-complete = ["ch-ui"]
```

`chsql` and `columnar` are **always-built workspace members** (like `timeseries`/`search`, not
`default-members`), so their unit tests run in every `cargo test --workspace`. The handler's
dependency on them is optional; without the feature the crate compiles exactly as today.

**Conformance**: `ch-core` etc. forward to `spacestorage-node/clickhouse` and
`spacestorage-handler-clickhouse/clickhouse` (deviation from Q2's "test binaries only", recorded in
`plan.md` Complexity Tracking), because SC-CH-001/002 require the real handlers. Dev-dependencies
on `columnar`/`chsql` stay non-optional, following the `spacestorage-vector` precedent
(`crates/conformance/Cargo.toml:60-66`).

**Why optional not always-on**: with `clickhouse` off, `handlers_absent` and the first binary must
not link the new crates (FR-CH-027/FR-075 and `017`–`024` non-regression). An always-on dependency
would make the isolation assertion untestable.

**Consequence**: `cargo test -p spacestorage-conformance` (no features) is the non-regression gate;
`--features ch-core` is the W1 gate.

---

## R14 — Conformance harness shape

**Decision**: W1 adds these integration binaries under `crates/conformance/tests/`:

| Binary | What it drives | Gate |
|---|---|---|
| `ch_core_gate.rs` | all W1 rows in `feature-matrix.json`, each asserting the rung it claims | `ch-core` |
| `ch_core_ddl.rs` | `CREATE`/`DROP`, `IF [NOT] EXISTS`, type parsing, refusals | `ch-core` |
| `ch_core_insert.rs` | `VALUES` and `INSERT … SELECT`, per-block ack, duplicate-on-retry limitation | `ch-core` |
| `ch_core_select.rs` | projection/`WHERE`/`ORDER BY`/`LIMIT`, all 13 types, CSV/TSV/JSONEachRow/RowBinary/Native | `ch-core` |
| `ch_core_wire.rs` | live native + HTTP sockets: Data block bytes, Exception code/header, formats | `ch-core` |
| `ch_core_durability.rs` | failpoints at WAL append/flush, part write, manifest swap, merge; kill and reboot | `ch-core` |
| `ch_core_system.rs` | four system tables + known/unbuilt and unknown refusals | `ch-core` |

The existing `first_binary`/`handlers_absent` binaries gain one assertion each: with `ch-*` off,
`spacestorage-chsql`/`spacestorage-columnar` are not linked and `clickhouse` is absent from
`built_handler_names()`? No — the handler name is still built by `002`; only its SQL engine is
absent. The assertion is that the crate graph has no `columnar`, and that a ClickHouse `CREATE
TABLE` still takes the legacy `022` path.

**Why one binary per surface**: the existing suite is organised this way (`os_*`, `ts_*`,
`vector_*`), and a single binary makes a failure's ownership ambiguous. The gate binary reads
`feature-matrix.json` so a row cannot be marked done without a test that names it.

**Fault injection**: `SPACESTORAGE_TEST_FAILPOINT` in `crates/columnar` (a `parking_lot::Mutex`
one-shot registry) plus real `kill -9` in a subprocess for the durability binary, matching the
existing `021`/`023` harnesses.

**Consequence**: `contracts/conformance-profiles.md` lists Cargo features, binaries, and exact
commands.

---

## R15 — Configuration and defaults

**Decision**: add one `clickhouse { … }` block to `crates/config/src/model.rs`, parsed by the same
strict validator (unknown keys refused, `[NEEDS CLARIFICATION]`-free):

| Key (DSL / Rust field) | Default | Meaning |
|---|---|---|
| `enabled` | `true` when the `clickhouse` feature is on | build the engine |
| `wal_path` | `<storage_data_dir>/columnar_wal` | `DriveWal` drive path (WAL at `<path>/wal`) |
| `merge_interval` / `merge_interval_ms` | `5s` / `5000` | scheduler tick |
| `flush_interval` | `1s` | age trigger, owned by the same bounded scheduler |
| `index_granularity` | `8192` | rows per granule |
| `max_memtable` / `max_memtable_bytes` | `256MiB` / `268435456` | per-table buffer cap |
| `max_memtable_blocks` | `64` | flush trigger |
| `durability` / `durability_mode` | `per_block` | `per_block` (Q4) or `per_statement` |
| `read_consistency` | `local` | default for `spacestorage_read_consistency` |

`per_statement` is accepted only as an explicit opt-in and still acks after `flush_pending`;
it changes how many records share one flush, not whether an ack waits for durability.

**Why `columnar_wal` outside `columnar/`**: Q3 puts table data at
`<data_root>/columnar/<tenant>/<db>/<table>/`; `DriveWal::open` appends `/wal`
(`crates/storage/src/wal/mod.rs:123-136`), so putting the drive at `<data_root>/columnar` would
create `<data_root>/columnar/wal`, colliding with a tenant literally named `wal`. A sibling
`<data_root>/columnar_wal/wal` keeps Q3 literal for table data and removes the collision.

**Consequence**: `quickstart.md` documents these defaults; `system.settings` is W5, so W1 exposes
them only in config and logs.

---

## Residual unknowns (none block W1)

1. **ClickHouse Native handshake breadth**: W1 keeps the existing simplified Query packet parser
   and upgrades only the server Data/Exception packets. Full ClientInfo/settings/revision
   negotiation is W7's compatibility sweep; W1's native conformance client speaks the same
   simplified subset. Recorded in `contracts/wire-refusals.md` §7.
2. **`crates/codec` Snappy availability**: if the pure-Rust Snappy path is absent, DDL refuses
   `CODEC(Snappy)` by name. No new dependency is added to satisfy it.
3. **Part-level `Nullable` bitmap**: the field exists in the W1 block payload but W1 writes
   `null_bitmap_len = 0` and refuses `Nullable` at parse; the reader accepts a non-zero bitmap only
   after W3. This keeps the format additive without claiming W3 behaviour.
4. **WAL growth**: W1 has no truncation API in `013` and does not add one (Q3). Replay at boot is
   bounded by the W1 dataset; FR-CH-071's "only behind a durable part" is satisfied vacuously.
   Truncation is a W7 `013` extension, not a W1 task.
