# Agent context graph — SpaceStorage server

Durable map for humans and agents working in `server/`. Machine outline: [`agent-context-graph.json`](agent-context-graph.json). Not an MCP install.

## Where truth lives

```mermaid
flowchart TB
  constitution[".specify/memory/constitution.md"]
  intent[".specify/intent/01–16"]
  start["../start (vision dump)"]
  specs["specs/001–016"]
  tasks["specs/*/tasks.md"]
  milestones["docs/milestones/"]
  crates["crates/*"]
  conf["spacestorage-conformance"]

  start -.->|split into| intent
  constitution -->|supersedes conflicts| specs
  intent -->|specify / plan / tasks| specs
  specs --> tasks
  tasks -->|implement marks X| crates
  tasks -->|converge appends| tasks
  crates --> conf
  conf -->|green required for| milestones
```

| Layer | Path | Role |
|-------|------|------|
| Constitution | `.specify/memory/constitution.md` | Non-negotiable principles |
| Intent | `.specify/intent/` | Speckit input; wins over `start` per domain |
| Specs | `specs/001`–`025` | Spec, plan, contracts, `tasks.md` (17–25 below) |
| Milestones | `docs/milestones/` | Slice ledger `007-complete-product` (slices 1–11 closed). Product tip `009-full-product` |
| Code | `crates/` | Implementation |
| Gate | `cargo test -p spacestorage-conformance` | One-server merge gate |

## Slice ladder → specs

Implementation slices (not specify order). First binary = slices 1–5.

```mermaid
flowchart LR
  S1["1 Runtime"] --> S2["2 Types+durability"]
  S2 --> S3["3 PostgreSQL"]
  S3 --> S4["4 Redis"]
  S4 --> S5["5 Membership+quorum"]
  S5 -.-> S6["6 Remaining handlers"]
  S6 -.-> S7["7 Raft/tenancy/authz"]
  S7 -.-> S8["8 Query beyond CRUD"]
  S8 -.-> S9["9 Observability catalog"]
  S9 -.-> S10["10 Migration/PITR"]
  S10 -.-> S11["11 UIs/ingest"]
```

| Slice | Specs | First binary |
|------:|-------|:------------:|
| 1 | `001` | yes |
| 2 | `003`, `013`, `014` (master-key) | yes |
| 3 | `002` (postgresql dialect) | yes |
| 4 | `002` (redis) + `015` K/V MUST | yes |
| 5 | `011` → `012` → `004` | yes |
| 6 | remaining `002` handlers at `015` MUST | milestoned (`002-handlers-complete`) |
| 7 | `006`, `007`, `014` full | milestoned (`003-control-plane-tenancy-authz`) |
| 8 | `005` | milestoned (`004-query-beyond-crud`) |
| 9 | `008` | milestoned (`005-observability-catalog`) |
| 10 | `010`, `013` snapshot/PITR | milestoned (`006-migration-backup`) |
| 11 | `009` | milestoned (`007-complete-product`) |

Slice 11 closed on `007-complete-product`. The product tip is [`009-full-product`](milestones/009-full-product.md) (live Raft TCP and the later-not-first mounts). Its Deferred section is the current residual list.

`016` selects and proves the 1–5 subset (release profile, ledger, starters, conformance). It does not own protocol/type/WAL/membership behavior.

## Protocol and engine features (017–023)

Post-v1 protocol work extends the same process and the same type hierarchy; none
of it adds a second daemon, a second handler name or a second block format.

| Spec | Surface | Seam |
|------|---------|------|
| `017` | Redis dialect coverage | `handler-redis` |
| `018` | Admin UI modernization | `admin-ui` |
| `019` | S3 protocol | `handler-s3` |
| `020` | Vector engine | `vector` |
| `021` | Time-series engine | `timeseries` |
| `022` | WebDAV protocol | `handler-webdav` |
| `023` | OpenSearch-compatible search (`opensearch` is an input alias for the one `elasticsearch` handler) | `crates/search` engine behind `handler-elasticsearch` |

`023` is the search subsystem: `crates/search` owns mapping, analysis, segments,
shard persistence, query, aggregations, SQL/PPL, ingest, transforms, vector and
time-series projections, cluster/security services and the capability table.
Entry points: [`specs/023-opensearch/quickstart.md`](../specs/023-opensearch/quickstart.md),
matrix [`specs/023-opensearch/artifacts/capability-matrix.json`](../specs/023-opensearch/artifacts/capability-matrix.json)
(generate/verify with `cargo run -p spacestorage-search --bin os-capability-matrix -- --check`),
ledger [`009-full-product`](milestones/009-full-product.md) Track 4.

## ClickHouse analytics (025, W0–W7)

`025` adds a ClickHouse-compatible surface to the same process and the same type
hierarchy. `handler-clickhouse` keeps only wire framing; the new front end lowers into
the existing `005` IR and the shared planner executes.

| Node | Crate | Role |
|------|-------|------|
| `chsql` | `crates/chsql` | Front end: lexer, parser, AST, semantic/type check, name resolution; emits `005` IR and never stores or executes |
| `columnar` | `crates/columnar` | Columnar engine: parts, keys, manifest, merge, scans; reached only through the shared planner |
| `handler-clickhouse` | `crates/handler-clickhouse` | Native + HTTP wire; delegates parsing, no execution path of its own |

```mermaid
flowchart LR
  hch["handler-clickhouse"] --> chsql
  chsql --> query["query (005 planner/IR)"]
  query --> columnar
  columnar --> storage["storage + codec + types"]
  node["node"] -.->|feature clickhouse| hch
  daemon["spacestoraged"] -.->|feature clickhouse| node
```

The `clickhouse` feature is a chain: `spacestoraged/clickhouse` →
`node/clickhouse` → `handler-clickhouse/clickhouse` → optional `chsql` + `columnar`.
Neither front end nor engine is linked in a default build, so the legacy classifier
still answers; `ch-core` selects the W0/W1 core, `ch-analytics` the W2+ breadth,
`ch-surface` the W5 surface and `ch-complete` the W7 hardening/compatibility merge gate.

**One planner (invariant for every later wave).** `crates/query` stays the only planner
and executor. `chsql` emits additive relational IR (`Project`, `Filter`, `Join`,
`Aggregate`, `Sort`, `Limit`, `Window`, `SetOp`, `Values`, `Scan`, `Insert`, `Ddl`,
`Explain`) into the same plan tree the vector and time-series engines use. W2–W7 extend
the front end and `columnar`; they must not add a second executor, a per-dialect
execution path, or a `system.*`/dictionary bypass (FR-CH-025–037, NFR-CH-011).

W1 gate: `bash scripts/check-w1-gate.sh --full` (the literal §4 command set in
`specs/025-clickhouse-analytics/contracts/conformance-profiles.md`).

W7 gate: `cargo test -p spacestorage-conformance --features ch-complete`, run twice at the wave
close, plus `check-w1-gate.sh`, `cargo test --workspace` and `ch-matrix --check`. Evidence lives in
the gate binaries, not in prose:

| Gate | Proves |
|------|--------|
| `ch_complete_faults.rs` | 24 crash seams (`S0`–`S23`) with no acknowledged-data loss |
| `ch_complete_perf.rs` | reproducible method/result in [`clickhouse-performance.md`](clickhouse-performance.md) |
| `ch_complete_matrix.rs` | compatibility classification + rendered report parity |
| `ch_complete_native.rs` | native LZ4/ZSTD is a stated refusal (`CH-PROTO-007/008` stay `INVESTIGATED`) |
| `ch_complete_upgrade.rs` | every durable artifact version refuses an incompatible upgrade by name |
| `ch_complete_backup.rs` | `CBAK` v1 part+sidecar backup/verify/restore incl. wrong-key failure and new-table identity rebind |
| `ch_complete_operability.rs` | degraded modes/health/runbook authorization, real scheduler pause, encryption at rest |
| `ch_complete_errors.rs` | code+name taxonomy, credential redaction, DDL/refusal/dictionary audit |
| `ch_complete_gate.rs` | ledger/context-graph/matrix agree; residuals keep their scope |

Residual boundaries are recorded in the ledger's W7 section (`T235`, projections refusal-only,
native compression refusal, no grant tables, in-memory audit, single-table backup, optional
differential parity) — none of them is an unpaid slice.

## First-binary implement waves

```mermaid
flowchart TB
  W1["Wave 1: 001"]
  W2["Wave 2: 003 + 013 + 014 master-key"]
  W3["Wave 3: 002 + 015 FB dialect"]
  W4["Wave 4: 011 → 012 → 004"]
  W1 --> W2 --> W3 --> W4
```

One feature at a time via `.specify/feature.json` or `SPECIFY_FEATURE_DIRECTORY`. Converge is append-only on `tasks.md`; implement marks `[X]`.

## First-binary crates map

```mermaid
flowchart TB
  daemon["spacestoraged"]
  cli["spacestorage"]
  node["node"]
  config["config"]
  admin["admin-proto"]
  types["types"]
  wal["wal"]
  identity["identity"]
  internode["internode"]
  placement["placement"]
  hpg["handler-postgresql"]
  hre["handler-redis"]
  authz["authz"]
  compat["compat"]
  query["query"]
  obs["observability"]
  profile["release-profile"]
  conf["conformance"]

  daemon --> node
  daemon --> config
  cli --> admin
  node --> config
  node --> admin
  node --> types
  node --> wal
  node --> identity
  node --> internode
  node --> placement
  node --> hpg
  node --> hre
  node --> authz
  hpg --> types
  hre --> types
  conf --> profile
  profile -.->|ledger| milestones["docs/milestones"]
```

Workspace members also include `query`, `compat`, `observability` for later slices; first-binary default features enable PostgreSQL + Redis only.

## Dependency / implement edges (summary)

```mermaid
flowchart LR
  config --> node
  admin --> node
  types --> wal
  types --> hpg
  types --> hre
  wal --> node
  identity --> internode
  internode --> placement
  placement --> node
  release["release-profile"] --> conf["conformance"]
```

## Agent rules (pointer)

Full instructions: [`../AGENTS.md`](../AGENTS.md). Human overview: [`../README.md`](../README.md).
