# Implementation Plan: Native ClickHouse-Compatible Analytical Database

**Branch**: `025-clickhouse-analytics` | **Date**: 2026-12-03 | **Spec**: [`spec.md`](spec.md)

**Input**: Feature specification from `specs/025-clickhouse-analytics/spec.md`, including the
Session 2026-12-03 clarifications Q1–Q5 (W1 subset, feature wiring, WAL layout, durability point,
read-consistency setting).

**Companion artifacts**: [`artifacts/architecture-audit.md`](artifacts/architecture-audit.md),
[`artifacts/feature-matrix.json`](artifacts/feature-matrix.json).

## Summary

Add a native analytical engine to the existing single-process product: a real ClickHouse SQL front
end (`crates/chsql`) that lexes, parses, type-checks and lowers into **one** additive relational IR
owned by `crates/query` (`005`), and a new generic columnar storage core (`crates/columnar`) that
stores immutable parts of per-column blocks, publishes them through an atomic manifest, and takes
every durability point from `crates/storage` (`013`). There is no second executor, no regex SQL, no
ClickHouse binary, no Keeper and no second consensus.

The program is delivered as eight gated waves W0–W7. **This plan fixes the W0/W1 design at file
granularity** and describes W2–W7 only far enough that `speckit-tasks` can decompose them later:

- **W0** — crate skeletons, additive IR nodes, capability seam, ClickHouse error-code table, feature
  wiring, refusal matrix. Nothing stores rows.
- **W1** — single-node columnar write/read: `CREATE TABLE` / `INSERT VALUES|SELECT` / `SELECT`
  (projection, `WHERE`, `ORDER BY`, `LIMIT`) / `DROP TABLE`; eight integer widths, `Float64`,
  `String`, `FixedString(N)`, `Date`, `DateTime`; per-block WAL group-commit `fdatasync` before ack;
  immutable parts, granules, sparse PK index, per-column min/max, plain `MergeTree` merge; Native /
  RowBinary / CSV / TSV / JSONEachRow read paths; `system.tables|columns|parts|merges`.

## Technical Context

**Language/Version**: Rust 2024 edition, `rust-version = 1.88` (`Cargo.toml` workspace package).

**Primary Dependencies**: existing workspace crates only — `spacestorage-types` (`003`),
`spacestorage-query` (`005`), `spacestorage-storage` (`013`), `spacestorage-codec` (`021`),
`spacestorage-observability` (`008`), `spacestorage-tenancy` (`007`), `spacestorage-authz` (`014`),
`spacestorage-config`, `spacestorage-handler-clickhouse` (`002`), `spacestorage-node`.
`tokio`, `serde`, `serde_json`, `thiserror`, `uuid`, `parking_lot`, `arc-swap`, `crc32fast` — all
already in `[workspace.dependencies]`. **No new runtime dependency is proposed.** No C/C++ build, no
`*-sys` crate, no `protoc` (constitution I).

**Storage**: local drives via `crates/storage` `DriveWal` (per-drive WAL, group commit, CRC, AEAD,
torn-tail quarantine) and `DriveWal::append_pending` / `flush_pending` / `await_durable`
(`crates/storage/src/wal/mod.rs:316-356`). One `DriveWal` with `drive_id = "columnar"`; part and
manifest files under `<data_root>/columnar/<tenant>/<db>/<table>/`. The columnar WAL payload is the
`CCP1` envelope (version, kind, table_id, lsn, body) inside `WalRecordType::Put`. Block framing, encoding ids,
codec ids, CRC32 and the optional AEAD header come from `crates/codec`
(`BlockHeader::assemble`/`parse`, `crates/codec/src/block.rs:143,171,243`).

**Testing**: `cargo test -p spacestorage-conformance --features ch-core` is the W1 gate; every wave
adds a profile (`ch-analytics`, `ch-types`, `ch-cluster`, `ch-surface`, `ch-ui`, `ch-complete`). Fault
injection uses an injectable failpoint in `crates/columnar` (`SPACESTORAGE_TEST_FAILPOINT`) plus
process-kill harnesses in the existing conformance style. `cargo test -p spacestorage-conformance`
without any `ch-*` feature must stay green.

**Target Platform**: the product's supported server platforms (Linux primary, macOS for developer
runs); no WASM, no embedded target.

**Project Type**: Cargo workspace, single-process multithreaded server; new library crates plus one
optional dependency edge into `node`/`spacestoraged`.

**Performance Goals**: no performance number is claimed by this feature (spec “Performance claim”).
W1 fixes only the *measurement seams*: granule size default 8192 rows, per-granule/per-column block
decode, mark-driven reads, and read counters (`parts_read`, `granules_read`, `rows_read`,
`bytes_read`) so W7 can record a reproducible workload.

**Constraints**:

- No blocking work on Tokio workers: all fsync, part encode/decode, sort and manifest work runs on
  the blocking pool or a dedicated blocking thread (constitution II, NFR-CH-002).
- Acknowledgement only after the durable record exists; W1 durability contract is **per block**
  (Q4): one WAL record per parsed block, await group-commit `fdatasync`, then ack.
- Bounded memory everywhere: memtable, sort, format buffers, merge inputs, replication queue
  (NFR-CH-003). No spill in W1; a sort that exceeds the admitted budget fails with `241`.
- One planner/IR/executor; `crates/query` stays the only owner (`005`).
- With `ch-*` / `clickhouse` off, `017`–`024`, the first binary and `handlers_absent` are unchanged.

**Scale/Scope**: 282 functional requirements across 8 waves; 385 feature-matrix rows. W1 is
deliberately narrow: 4 statement forms plus `EXPLAIN` delegation, 13 scalar types, 5 read formats, 4
system tables, one node.

## Constitution Check

*GATE: evaluated before Phase 0 and re-evaluated after Phase 1 design. The table below is the
post-design evaluation; every row is PASS unless listed in Complexity Tracking.*

| Principle / contract | Check | Verdict |
|---|---|---|
| **I. Rust-only stack** | `chsql`, `columnar` and every dependency are Rust. Reuse `codec` (pure-Rust `snap`/`structured-zstd`/`lz4_flex`), `storage`, `query`, `types`. No new external crate is added; no C toolchain, no `zstd-sys`, no `protoc`. | **PASS** |
| **II. Fully async Tokio; no worker blocking; durability before ack** | Writes: handler awaits `ColumnarOps` → `DriveWal::append_pending` → `flush_pending` → `await_durable` → publish to memtable → ack. Fsync never runs on a worker. Part encode/sort/manifest are `spawn_blocking` through a shared `SeamLog` seam (moved from `timeseries` to `storage`). Reads decode via the same seam. | **PASS** |
| **III. Single-process multithreaded monolith** | No new process, daemon or port. The merge scheduler is one bounded, owned task per node with a `CancellationToken`, a fixed interval, admission per job, and a drain hook — not a hidden service. | **PASS** |
| **IV. Type-driven multiparadigm; no parallel hierarchy** | W1 adds `L3Model::ColumnarTable` plus an additive `TypeCatalog` extension (`columnar_inventory`), exactly like `register_timeseries_extension`/`register_search_extension` (`crates/types/src/catalog.rs:96-135`). Column types are `spacestorage_types::ValueDomain` + a nullable flag; composites remain `003` data kinds, not new variants. | **PASS** |
| **V. Protocol compatibility on distinct ports** | The existing `clickhouse` and `clickhouse-http` handlers keep their ports; W1 replaces their SQL classification and packet encoding for ClickHouse statements only. No protocol is renamed, removed or merged. | **PASS** |
| **VI. Every node is a request coordinator** | W1 is node-local; any node with the `clickhouse` feature can create/insert/read. No coordinator-only role, no external proxy. | **PASS** |
| **VII. Label-based planetary placement** | W1 has no shard/replica placement decision to bypass: `Distributed` and `Replicated*` engines are refused by name at DDL, and the table descriptor carries no replica set. Every future placement decision (W4) goes through `crates/placement`; `columnar` never chooses a node. | **PASS** |
| **VIII. Cassandra-style quorum with protocol defaults** | W1 tables are non-replicated, so `ack == 1` is the local durable ack (`AckKind::Durable`) and the requested `spacestorage_read_consistency = quorum` on a single-replica table is satisfied by that one durable replica (documented, not faked). `quorum` on a replicated table is refused at DDL in W1 because no replicated engine exists yet; W4 maps it to `crates/replication` + `crates/internode`. No new quorum model. | **PASS** |
| **IX. Multi-tenant namespaces** | Every table, part, manifest path and system row is keyed by `(tenant namespace, database, table)`; `system.merges`/`system.parts` filter by the session namespace. Cross-tenant resolution returns `60`/`47` or `497`, never another tenant's object. | **PASS** |
| **X. Observability as a product surface** | One canonical set of nine additive series through `crates/observability`: `spacestorage_columnar_wal_append_seconds`, `spacestorage_columnar_wal_bytes_total`, `spacestorage_columnar_part_write_seconds`, `spacestorage_columnar_merge_seconds`, `spacestorage_columnar_merge_parts_total`, `spacestorage_columnar_memtable_bytes`, `spacestorage_columnar_read_parts_total`, `spacestorage_columnar_read_granules_total`, `spacestorage_clickhouse_refusals_total`. Labels are `tenant`, `table`, `op`; `merge_seconds`, `merge_parts_total` and `refusals_total` additionally carry `reason` with the closed enum `error|quota|cancel|lag|corruption`. No query id, no SQL text (bounded cardinality). These are additive; no existing series is renamed. `contracts/manifest-and-recovery.md` §9 publishes exactly this list, not a second one. | **PASS** |
| **XI. Documented, expandable configuration** | New `clickhouse { enabled; wal_path; merge_interval; flush_interval; index_granularity; max_memtable; max_memtable_blocks; durability = per_block|per_statement; read_consistency = local|quorum|current_replica }` block in `crates/config/src/model.rs`, validated at startup, with defaults documented in `quickstart.md` and surfaced in `system.settings` (W5). Unknown keys are refused by the existing validator. | **PASS** |
| **XII. Raft controllers own metadata; local restore** | W1 does not touch Raft. Table DDL updates `ContainerCatalog` (`003`) and is made durable through a `CCP1` WAL record and the existing `definitions.jsonl` hook; on boot the catalog is restored before ready. W4 routes the same descriptor through `crates/controlplane` for replicated/`ON CLUSTER` DDL. No second consensus. | **PASS** |
| **XIII. Security defaults; encryption per container** | Parts are written cleartext in W1 (`flags = 0`), which is the permitted default. The `SSB1` header already carries the AEAD block, so enabling a per-table cipher later is format-compatible and not a rewrite; the part writer takes an `Option<SharedCipher>` seam from day one. Secrets never enter SQL text, plans, errors or system rows; W1 grants are enforced before planning. | **PASS** |
| **Architectural contracts: L0–L4 respected, no parallel type hierarchy** | `columnar_table` is an L3 storage model in the existing `003` inventory (`specs/003-type-system/contracts/type-inventory.md:96`) backed by a new L3 engine crate. No new L0/L1/L2 primitive is invented; `mergetree` (L0 layout) is reused from `timeseries_inventory`. | **PASS** |
| **Architectural contracts: protocol adapter is not a type system** | `handler-clickhouse` never types, plans or executes; it frames bytes, calls `chsql::parse`, then one `PlannerEngine` execution. Quorum (`spacestorage_read_consistency`), timeout and namespace are expressible as statement settings even though the ClickHouse client protocol has no field for them. | **PASS** |
| **Observability contract: no rename/drop of required labels** | All new series are additive; existing `spacestorage_*` series and their required labels are untouched. | **PASS** |
| **Governance: plan contains a constitution check; violations justified** | This section plus Complexity Tracking. | **PASS** |

### Post-design re-check (Phase 1)

After modelling the part format, manifest state machine and IR lowering, three facts were
re-verified: (a) no durable state is published before its WAL record is durable; (b) no reader can
observe a half-published part because publication is a single manifest generation swap plus a
`flushed_lsn` watermark; (c) no Tokio worker executes `encode`, `decode`, `fsync`, `rename` or sort.
All remain **PASS**.

## Project Structure

### Documentation (this feature)

```text
specs/025-clickhouse-analytics/
├── plan.md                 # this file
├── research.md             # Phase 0
├── data-model.md           # Phase 1
├── contracts/
│   ├── chsql-ast.md
│   ├── ir-lowering.md
│   ├── part-format.md
│   ├── manifest-and-recovery.md
│   ├── wire-refusals.md
│   └── conformance-profiles.md
├── quickstart.md
├── artifacts/              # audit + feature matrix (input)
├── checklists/requirements.md
├── spec.md
└── tasks.md                # /speckit-tasks (not created here)
```

### Source Code (repository root)

```text
crates/
├── types/
│   ├── src/schema.rs                 # + additive ValueDomain variants (Int8/16, Uint8/16/32,
│   │                                 #   Date, DateTime, FixedString{len})
│   ├── src/lib.rs                    # + L3Model::ColumnarTable (machine/display/parse/schema)
│   ├── src/columnar_inventory.rs     # NEW: columnar_table descriptor + op set
│   └── src/catalog.rs                # + register_columnar_extension()
├── storage/
│   └── src/blocking.rs               # NEW home of the blocking-pool seam (moved from timeseries)
├── query/
│   ├── src/relational.rs             # NEW: RelationalPlan, RelationalNode (13 nodes), Expr
│   ├── src/columnar_ir.rs            # NEW: ColumnarTableInfo, ColumnDef, PartitionSpec,
│   │                                 #   ColumnarPrune, PredicateRange, ReadConsistency
│   ├── src/request.rs                # + LogicalRequest::Relational(Box<RelationalPlan>)
│   ├── src/planner.rs                # + 3 EngineKind variants, PhysicalPlan.columnar, prune fn
│   ├── src/capability.rs             # + ColumnarCatalog / ColumnarCapability / ColumnarOps
│   └── src/engine.rs                 # + async relational dispatch, shared admission handle
├── chsql/                            # NEW front end (always-built workspace member)
│   └── src/{lib,token,lexer,ast,parser/{mod,stmt,expr,types},sema,lower,refusal}.rs
├── columnar/                         # NEW analytical storage core (always-built member)
│   └── src/
│       ├── lib.rs
│       ├── engine.rs                 # ColumnarEngine: capacity + ops + admission + scheduler
│       ├── catalog.rs                # table descriptors over TypeCatalog/ContainerCatalog
│       ├── wal.rs                    # CCP1 payload codec over WalRecordType::Put
│       ├── memtable.rs               # bounded blocks + flushed_lsn watermark
│       ├── manifest.rs               # CLM1 manifest, generation, tmp+rename+dir fsync
│       ├── merge.rs                  # policy, plain MergeTree merge, scheduler
│       ├── recovery.rs               # replay, orphan reap, quarantine, watermark repair
│       ├── system.rs                 # system.tables|columns|parts|merges live sources
│       ├── part/{mod,footer,writer,reader}.rs
│       ├── index/{sparse,minmax}.rs
│       ├── exec/{mod,scan,filter,project,sort,limit,insert,ddl}.rs
│       └── format/{mod,native,rowbinary,csv,tsv,jsoneachrow}.rs
├── handler-clickhouse/
│   ├── src/chsql_bridge.rs           # NEW: SessionState ↔ chsql ↔ ColumnarOps, no execution
│   ├── src/sql.rs                    # only statements classify_timeseries declines go to chsql
│   ├── src/native.rs                 # real Data block + Exception packet for CH statements
│   └── src/http.rs                   # real body/headers/exception code for CH statements
├── node/
│   ├── src/lifecycle.rs              # open `columnar` drive, recover before ready
│   └── src/lib.rs                    # build ColumnarEngine, inject into the CH handler
├── config/src/model.rs               # `clickhouse { … }` block + validation
├── release-profile/Cargo.toml        # ch-core … ch-complete forwarding
└── conformance/
    ├── Cargo.toml                    # ch-* features + non-optional dev-deps
    └── tests/ch_core_*.rs            # W1 gate binaries
```

**Structure Decision**: new sibling crates `crates/chsql` and `crates/columnar` at the existing
workspace level, with `crates/query` unchanged as the only planner/executor. `columnar` depends on
`query` (for `QueryResult`/`ExecError`/the capability trait), never the reverse — the same direction
as `vector` and `timeseries`.

## Complexity Tracking

These entries are **deviations from the literal wording of `spec.md`, not from the constitution**.
Every constitution principle above is PASS.

| Deviation | Why needed | Simpler alternative rejected because |
|---|---|---|
| `conformance`'s `ch-*` features enable `spacestorage-handler-clickhouse/clickhouse` and `spacestorage-node/clickhouse`, not “test binaries only” (Q2 wording). | SC-CH-001/SC-CH-002 require `CREATE`/`INSERT`/`SELECT`/`DROP` **through the native and HTTP handlers** with durable state. A test binary cannot drive a handler that was compiled without the front end. Dev-dependencies stay non-optional; the handler/node edges stay optional features. | Testing only `ColumnarEngine` directly would leave the wire surface (packets, formats, refusal codes) unverified — exactly the “interface exists is not evidence” failure the spec forbids. |
| `crates/types`' additive `ValueDomain` variants break one exhaustive `match` in `021` (`crates/timeseries/src/model/sample.rs:274-293` `domain_name`). | `003` owns the type inventory; `columnar_table` columns must report real ClickHouse scalar types (`Uint8`…`FixedString(N)`). Adding them is the sanctioned extension path. | A separate `columnar` type enum would be a parallel type hierarchy (constitution architectural contract), and a string-typed column would make pruning and format encoding untyped. |
| W1's own matrix rows include `system.databases`, `system.parts_columns`, `CREATE DATABASE`, `TRUNCATE`/`DESCRIBE`/`SHOW`, the full flush policy, `Memory`, `Null`, `Nullable`, `UUID` (`CH-SYSTEM-001`/`002`, `CH-SQL-026`/`036`/`038`, `CH-STORAGE-009`, `CH-ENGINES-011/012`, `CH-TYPES-010/016`), which Q1's W1 subset excludes. Conversely `system.merges` is a matrix W2 row that W1 needs. | Q1 is the later, explicit clarification and it fixes the *gate*. The matrix is an evidence tracker whose wave column is a first estimate. | Widening W1 to match the matrix would smuggle W2/W3 scope into one implementation wave and make the gate dishonest. The plan re-waves those rows — `CH-SYSTEM-001`/`002` and `CH-SQL-026`/`036` (DROP stays W1; TRUNCATE split as its own W2 row)/`038`, `CH-STORAGE-009` W1→W2; `CH-ENGINES-011/012` and `CH-TYPES-010/016` W1→W3/W5 — and promotes `system.merges` W2→W1. `CH-ENGINES-001`'s note becomes the honest split: W1 has `ORDER BY`/`PARTITION BY`/`PRIMARY KEY`, granules, sparse index and plain merge; `SAMPLE BY`/`TTL` are W2 and skipping indexes/projections W5. Each correction is recorded as a W1 task (see Risks #5). |

## Phase 0 — Outline & Research (output: `research.md`)

Research resolved every unknown in the Technical Context against the real tree, not memory. The
decision log covers: `crates/columnar` vs generalizing `timeseries`; part/granule/mark/manifest
format; sparse PK index; merge policy; WAL record layout inside `WalRecordType::Put`; blocking-pool
seam placement; AST→IR lowering with named types and the additive node set; partitioning/pruning
hooks in `PlannerEngine`; format encode/decode placement; system-table virtual sources; refusal/error
mapping to native/HTTP packets; feature wiring; and the conformance harness shape. Each entry cites a
file and line range.

## Phase 1 — Design & Contracts (outputs)

- `data-model.md` — table / column / part / granule / mark / manifest / merge / mutation / insert
  batch entities, invariants, state machines, on-disk layout, durability points, recovery actions,
  versioning.
- `contracts/chsql-ast.md` — the W1 grammar subset and AST/expression types.
- `contracts/ir-lowering.md` — AST→`005` IR mapping, the 13 additive nodes, the exact Rust type
  names, planner/capability functions, and where instance dispatch happens.
- `contracts/part-format.md` — byte layout of the part header, column chunk, marks, footer, checksums,
  min/max, encoding/codec ids, AEAD position.
- `contracts/manifest-and-recovery.md` — manifest state machine, `flushed_lsn` watermark, crash seams
  and the recovery action for each.
- `contracts/wire-refusals.md` — ClickHouse code table, native Exception packet layout, HTTP
  headers/body, and the W1 refusal matrix (one row per unsupported surface).
- `contracts/conformance-profiles.md` — Cargo features, test binaries, gate commands, and the
  `ch-*`-off non-regression run.
- `quickstart.md` — end-to-end W1 demo through the real handlers plus exact developer commands.

## Implementation Strategy by Wave

Waves are gated by conformance, never by compilation. Each wave is additive; a later wave may not
loosen an earlier refusal.

**Statement-claim precedence (binding).** `handler-clickhouse`'s `classify_timeseries` is consulted
first and returns `None` for every non-`021` statement; `chsql` claims only what that classifier
declines. `021` `MergeTree` time-series statements keep going to the time-series path even with
`ch-core` on. `chsql` is never reached via `starts_with`/`contains`; the fallback is a negative
classifier result, not a substring test. The W1 gate asserts this with the `ts_*` binaries.

### W0 — Foundation and refusal (gate: `--features ch-core -- wave0_`)

1. Add `L3Model::ColumnarTable`, `columnar_inventory.rs`, `register_columnar_extension()`, and the
   additive `ValueDomain` scalars; keep `first_binary_creatable()` and `TypeCatalog::first_binary()`
   byte-identical.
2. Create `crates/chsql` with token/lexer/AST/parser skeleton for the W1 grammar and a parser that
   refuses every other statement with `48`; create `crates/columnar` with part/granule/mark/manifest
   *types* only (no I/O).
3. Add the additive `005` IR: `relational.rs`, `columnar_ir.rs`, the `LogicalRequest::Relational`
   variant, `EngineKind::Columnar{Scan,Insert,Ddl}`, `PhysicalPlan.columnar`, and the
   `ColumnarCatalog`/`ColumnarCapability`/`ColumnarOps` traits. `crates/query` gains no dependency on
   `columnar` or `chsql`. The handler's `classify_timeseries` is consulted first and must return
   `None` for non-`021` statements; the W0 wiring test records that precedence so the W1 bridge
   cannot bypass it.
4. Add the ClickHouse error table (`crates/chsql/src/refusal.rs`) and the native/HTTP encoding of it,
   replacing the string `code` field where ClickHouse statements are involved.
5. Wire features: `chsql`/`columnar` are workspace members; `handler-clickhouse/clickhouse` is
   optional; `node/clickhouse` forwards it; `release-profile`/`config` forward `ch-core`…`ch-complete`;
   conformance adds `ch-*` + non-optional dev-deps.
6. Land the refusal matrix test and a feature-matrix status/JSON consistency check. `EXPLAIN` of an
   unexecutable statement must refuse with the same code as execution would.

Exit evidence: every W0 refusal returns the asserted code and identifier; parser/AST/lowering unit
tests pass; all pre-existing profiles are green with `ch-*` off and on.

### W1 — Single-node columnar write/read (gate: `--features ch-core`)

W1 is one implementation wave. File-level order (each step compiles and is independently testable):

1. `crates/types` — **verify, do not reopen**: the W0 scalar domains, `L3Model::ColumnarTable`,
   `columnar_inventory.rs` descriptor/op set, extension registration, and the
   `timeseries::model::sample::domain_name` arms already compile into W1 (W0 owns T024–T027). W1
   consumes them and adds no duplicate type/inventory work.
2. `crates/storage/src/blocking.rs` — move `SeamLog`/`offload`/`observe_site` here; make
   `crates/timeseries/src/blocking.rs` a thin `pub use` re-export so `021` paths and tests are
   unchanged. Add `StorageEngine::durable_put_hook` style accessors if the columnar drive needs them.
3. `crates/query/src/relational.rs`, `columnar_ir.rs` — pure-data IR, `serde`, `ir_version`.
4. `crates/query/src/request.rs`, `planner.rs`, `capability.rs`, `local.rs`, `engine.rs` — new variant,
   tree walk in `analyze`, `ColumnarPrune` from `Filter`, `ColumnarOps` traits, shared
   `AdmissionController` injection, and an **async** relational dispatch that reuses the existing
   plan→tenancy→admission→record sequence (`engine.rs:258-420`) instead of duplicating it.
5. `crates/chsql/src/{token,lexer,ast,parser/*,types}.rs` — W1 grammar; `sema.rs` type-checks against
   `ColumnarTableInfo`; ambiguous/unknown names refuse with `47`/`60`; unsupported type names refuse
   with `48` and the verbatim identifier.
6. `crates/chsql/src/lower.rs` — `BoundStatement` → `RelationalPlan` (see `contracts/ir-lowering.md`).
7. `crates/columnar/src/{catalog,wal,memtable}.rs` — descriptor registry, `CCP1` codec over
   `WalRecordType::Put`, bounded block buffer with `flushed_lsn`.
8. `crates/columnar/src/part/{footer,mod,writer,reader}.rs` + `index/{sparse,minmax}.rs` — encode a
   granule as one `SSB1` block per column; footer with marks, per-granule PK tuples and per-column
   min/max; CRC and format version; quarantine on mismatch.
9. `crates/columnar/src/{manifest,merge,recovery}.rs` — `CLM1` manifest with generation, tmp+rename+
   dir fsync, orphan reap, plain merge (no dedup), L0→L1 policy, the size/age flush trigger
   (`flush_interval`, default 1s) on the same bounded scheduler, durable merge records, and the
   recovery actions in `contracts/manifest-and-recovery.md`.
10. `crates/columnar/src/exec/{scan,filter,project,sort,limit}.rs` — mark-driven scan with partition,
    PK-range and min/max pruning; typed predicate evaluation; projection by column id; bounded sort
    with top-N for `ORDER BY … LIMIT`; `LIMIT/OFFSET`.
11. `crates/columnar/src/exec/{insert,ddl}.rs` — per-block WAL ack path, `INSERT … SELECT` block loop,
    `CREATE`/`DROP` with descriptor persistence; refusal when a column list omits a non-defaulted
    column.
12. `crates/columnar/src/{system,format/*,engine}.rs` — four live system sources; Native/RowBinary/
    CSV/TSV/JSONEachRow encoders; `ColumnarEngine` implementing both traits, exposing the shared
    admission controller, metrics and the merge scheduler handle.
13. `crates/handler-clickhouse/src/{chsql_bridge,native,http,sql,dispatch}.rs` — route only the
    statements `classify_timeseries` declines to `chsql`; real Data blocks and Exception packets;
    HTTP body/status/exception header; session carries `Option<SharedColumnarOps>` and the
    `spacestorage_read_consistency` setting.
14. `crates/node/src/{lifecycle,lib}.rs`, `crates/config/src/model.rs`, `crates/release-profile/
    Cargo.toml`, `crates/conformance/Cargo.toml` + `tests/ch_core_*.rs` — open/recover the `columnar`
    drive before ready, inject the engine, validate config, define the gate.
15. `specs/025-clickhouse-analytics/artifacts/feature-matrix.json` — set W1 row statuses to the rung
    actually earned; re-wave `system.databases`/`system.parts_columns` (W1→W2), `CH-SQL-026`,
    `CH-SQL-036` (TRUNCATE split as its own W2 row), `CH-SQL-038`, `CH-STORAGE-009` (W1→W2), and the
    engine/type rows Q1 excludes (W1→W3/W5); promote `system.merges` (W2→W1); rewrite
    `CH-ENGINES-001`'s note to W1 key/granule/sparse-index/plain-merge vs W2 `SAMPLE BY`/TTL and W5
    skipping indexes/projections. Record every change with a note so the gate and the tracker agree.

Exit evidence: create→insert→select→drop round-trip for all 13 types through native and HTTP;
ack-after-durable fault test at every W1 seam; merge correctness; part checksum/quarantine; refusal
matrix still green; `cargo test -p spacestorage-conformance` (no features) green.

### W2 — SQL breadth and background work (gate: `ch-analytics`)

Add the remaining statement surface and the relational operators as *executed* nodes: aggregation
(hash, composite keys, `Nullable`), joins (hash/partial merge), windows, subqueries/CTEs/`UNION`,
`PREWHERE`/`ARRAY JOIN`/`FINAL`/`SAMPLE`, external sort/aggregation spill, mutations (durable,
idempotent via command id + part completion record), TTL, `EXPLAIN PLAN/PIPELINE` from the executed
plan, `system.query_log`/`part_log`/`processes`. Operator ownership is single-homed:
`crates/query::relational` owns node definitions and physical-plan selection;
`crates/columnar::exec` owns operator execution kernels. Neither crate grows a second executor.
Files: `chsql/src/{parser,sema}` (breadth), `query/src/relational.rs` (node/physical-plan selection),
`columnar/src/exec/*`, `columnar/src/{mutation,ttl}.rs`.

### W3 — Types, functions, formats (gate: `ch-types`)

Full scalar inventory (`Decimal*`, `Enum*`, `IPv4/6`, geo, `Date32`, `DateTime64` + timezone),
`Nullable` null bitmaps, `LowCardinality` dictionaries with a declared bound, bounded
`JSON/Variant/Dynamic`, composites as `003` data kinds with a column type *tree* (an additive
`ColumnKind` wrapper around `ValueDomain`, still not a parallel hierarchy), function registry,
remaining formats, per-column codecs, type introspection, `ALTER … MODIFY COLUMN` rewrite/refuse.

### W4 — Distributed and replicated (gate: `ch-cluster`)

`Distributed` → L4 composition; coordinator/shard fragments in the same IR; remote read/insert over
`crates/internode` with authz propagation; result merge and per-shard failure contract; replicated
parts as immutable-part transfer with checksum + idempotent apply on `crates/replication`; durable
replication queue, lag, catch-up, dedup identity; `ReplicatedMergeTree(path, replica)` validation;
`ON CLUSTER` via `crates/controlplane`; `system.replicas|replication_queue|distributed_ddl_queue|clusters`.

### W5 — Views, dictionaries, system surface (gate: `ch-surface`)

`VIEW` expansion through the planner with definer/invoker rules; `MATERIALIZED VIEW` insert trigger
and refreshable schedule as ordinary catalog objects; dictionaries (sources/layouts/refresh/`dictGet`)
with honest failure state; remaining `system.*`; projections and skipping indexes in the read path
(refuse at `CREATE` until consulted).

### W6 — Admin UI (gate: `ch-ui`)

Panels inside `crates/admin-ui` for databases/tables/columns, SQL editor, history/plan/profile,
data browse/insert/export, parts/partitions/indexes, views/dictionaries, cluster/replica health,
merges/mutations, settings, permissions. Every panel reads the same engine state and uses the same
authz/admission path; a panel without a backend is absent.

### W7 — Hardening, performance, compatibility (gate: `ch-complete`)

Full fault matrix across all seams, reproducible performance workload/hardware/query set with recorded
results, compatibility sweep, known-limitations closure, `015` amendment follow-up, `ch-complete`.
FR-CH-089 encryption at rest lands here: enable the existing `SharedPartCipher` seam per table
(`flags.encrypted = 1`, AEAD header over every block, associated data bound to `table_id` +
`part_name`), make a wrong key fail closed (quarantine/refuse, never partial plaintext), and test
correct-key round-trip plus wrong-key refusal. W1 remains seam-only (`flags.encrypted = 0`).

## W1 — what is deliberately NOT built

- No aggregation (`GROUP BY`/`HAVING`/`count`/`sum`), no joins, no windows, no subqueries/CTEs, no
  `UNION`, no `PREWHERE`, no `ARRAY JOIN`, no `FINAL`, no `SAMPLE`, no `DISTINCT`, no `INSERT …
  FORMAT`, no multi-statement batches.
- No `CREATE DATABASE`, `TRUNCATE`, `RENAME`, `EXCHANGE`, `OPTIMIZE`, or `DESCRIBE`/`SHOW`; each is
  a named refusal. `CH-SQL-026`/`038` and the `TRUNCATE` half of `CH-SQL-036` are re-waved to W2;
  `DROP TABLE` stays W1.
- No `Nullable`, `LowCardinality`, `Decimal`, `Enum`, IP, geo, `Date32`, `DateTime64`, timezone-bearing
  `DateTime`, or any composite. Each refuses by name with `48` and the identifier.
- No replicated/distributed engine, no `ON CLUSTER`, no `system.replicas`/`replication_queue`/
  `distributed_ddl_queue`/`clusters`/`zookeeper`.
- No mutations, no TTL, no `ALTER`, no projections, no skipping indexes, no `system.query_log`/
  `part_log`/`processes`/`settings`/`functions`/`metrics`.
- No spill: a sort that exceeds the admitted memory budget fails with `241`, it does not degrade.
- `Float64` is supported as a data column (and in a query's `ORDER BY`), but refused as a table
  sorting-key (`ORDER BY` in `CREATE TABLE`) or primary-key column with `36`: W1 has no total order
  for NaN/`-0.0` in a sparse key index, and a wrong index is worse than a refusal.
- No admin UI surface; `columnar_table` is not in the first-binary creatable set.
- No encryption declaration on W1 tables (the format seam exists; enabling it is W7 work).
- No differential ClickHouse test in CI (absent by design; stated in the compatibility matrix).

## Risks

| # | Risk | Impact | Mitigation |
|---|---|---|---|
| 1 | Native/HTTP fidelity is under-scoped: today `native.rs:300-335` emits a fake Data block and the HTTP error path emits `400` with a string code (`http.rs:315`). W1 must implement a real block + Exception packet. | Clients reject or misread W1 results; compatibility claim impossible. | Treat wire work as its own W0/W1 task with hand-encoded packet tests; keep the block encoder in `columnar::format::native` and unit-test bytes independently of the handler. |
| 2 | Admission is per-`PlannerEngine` instance and `dispatch.rs` builds one per statement (`handler-clickhouse/src/dispatch.rs:180-190`), so a naive wiring would give each statement its own concurrency budget and leave merges unaccounted. | Quota bypass (constitution II/IX, FR-CH-238/239/243). | Inject one shared `AdmissionController` into every `PlannerEngine` and into `ColumnarEngine`; add a conformance test that N+1 concurrent statements hit `202` and that a merge holds a slot. |
| 3 | Recovery across four crash seams (WAL append, part write, manifest swap, merge) is where data loss hides. | Acknowledged-row loss = spec failure. | Failpoint-driven tests at each seam; the `flushed_lsn` watermark makes parts a cache of the WAL, so recovery can always rebuild; merge is write-then-swap with orphan reap. |
| 4 | Additive `ValueDomain` variants touch 126 use sites and one exhaustive match in `021`; a careless `_ =>` could silently accept an unsupported type. | Silent acceptance of an unsupported type = silent downgrade. | Add variants with explicit arms everywhere, add a `domain_name` test, and make `chsql`'s type parser the only producer of W1 column types; the part writer refuses a domain it cannot encode. |
| 5 | Matrix/spec divergence in both directions: W1 rows include surfaces Q1 excludes (`system.databases`, `system.parts_columns`, `CREATE DATABASE`, `TRUNCATE`/`DESCRIBE`/`SHOW`, the full flush policy, `Memory`, `Null`, `Nullable`, `UUID`), and `system.merges` is a matrix W2 row that W1 implements. | A dishonest gate (“W1 done” while rows are claimed) or a merge scheduler with no observable. | Step 15 re-waves `CH-SYSTEM-001`/`002`, `CH-SQL-026`/`036` (DROP stays W1; TRUNCATE split as its own W2 row)/`038`, and `CH-STORAGE-009` (full size/age policy surface; W1 keeps bounded triggers) to W2, `CH-ENGINES-011/012` and `CH-TYPES-010/016` to W3/W5, and promotes `system.merges` W2→W1, each with a note. It also rewrites `CH-ENGINES-001`'s note to the honest split: W1 has `ORDER BY`/`PARTITION BY`/`PRIMARY KEY`, granules, sparse index and plain merge; `SAMPLE BY`/`TTL` W2; skipping indexes/projections W5. The gate asserts only Q1's subset plus the promoted merges row, and that excluded rows keep `INVESTIGATED`. |
| 6 | Bounded sort without spill can refuse legitimate W1 queries. | Poor UX, but honest. | Document the budget; top-N path for `ORDER BY … LIMIT`; `241` with the observed and limit values. |
