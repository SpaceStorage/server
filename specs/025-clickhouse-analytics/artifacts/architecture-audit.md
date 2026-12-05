# Architecture Audit — Native ClickHouse-Compatible Analytical Database

**Feature**: `specs/025-clickhouse-analytics`
**Date**: 2026-12-03
**Method**: Read the actual crates in the workspace, not the intent text alone. Every "exists" claim below cites a path; line numbers are from the tree at audit time. "Absent" means no implementation was found in the crate named, not that the concept is impossible.

## 1. Executive Summary

The product already owns most of the *cross-cutting* machinery an analytical database needs: a single query facade with admission/spill/cancel, a WAL and blocking seam, a codec with block framing and LZ4/ZSTD/Snappy, a catalog with tenants, a real Openraft control plane, internode RPC with backpressure, observability, authz, an admin UI, and a ClickHouse wire handler. What it does **not** own is the analytical core:

1. **No real SQL front end.** ClickHouse statements are classified by `starts_with`/`contains` and the generic path dispatches on the first verb.
2. **No relational IR tree.** `LogicalRequest` is a CRUD/opaque-SQL enum; `Aggregate`/`Join` are flat variants, not a composable algebra.
3. **No generic columnar storage.** The only immutable-part implementation is time-series-specific: one `SSB1` block per series, four fixed columns, a `(series_id, block_offset)` index, and merge dedup by `(series, ts)`.
4. **No analytical catalog object.** `columnar_table` exists only in the `003` type inventory; `create_table` in `catalog_exec` registers every table as `RelationalTable` with all columns `Utf8`/nullable in memory.
5. **No live `system.*` surface.** The handler is a smoke path; no `system.tables`/`parts`/`merges` implementation exists.
6. **No part-level replication.** `crates/replication` is a source-domain log + follower apply (`012`), not replicated table parts. The consensus and internode seams exist, but table replication is new work on top of them.
7. **No ClickHouse type breadth.** `ValueDomain` is scalar-only; composites exist as `003` data kinds, not as a column type model with per-type binary layouts.

The decision that shapes the whole plan: **build a new generic `crates/columnar`** and leave `crates/timeseries` alone. Generalizing the time-series part would either break `021`'s series-keyed read path or yield a format that serves neither model well. Section 6 records the evidence and the rejected alternatives.

## 2. Existing Primitive Inventory

| Crate / module | What it actually provides today | Evidence | Fit for ClickHouse |
| --- | --- | --- | --- |
| `crates/query` | One facade, planner, engine, admission, spill, cancel, capability dispatch, catalog DDL/DML compatibility | `request.rs` (532 lines), `engine.rs` (1968), `planner.rs` (613), `catalog_exec.rs` (1316) | **Partial**: the façade and seams are reusable; the IR and SQL path are not |
| `crates/timeseries` | Series-keyed immutable parts, `SSB1` blocks, sparse series index, size-tiered/levelled merge, WAL-backed memtable, retention | `part/writer.rs`, `part/mod.rs`, `memtable.rs`, `merge.rs`, `blocking.rs` | **Partial**: block framing, manifest swap, merge scheduling patterns are reusable; the data model is not |
| `crates/storage` | WAL with group commit, durable ack, replay, checkpoint, compaction, quarantine, retention/legal hold/restore | `storage/src/wal/{mod,record,replay,group_commit}.rs` | **Strong**: the durability authority for parts, DDL, mutations |
| `crates/codec` | `BlockHeader`, encoding ids, codecs (`none/snappy/zstd/lz4`), CRC32, AEAD header | `codec/src/block.rs:68-85` | **Strong**: reuse framing/CRCs/codecs; payload schema is new |
| `crates/types` | Type inventory, `L3Model`, `ValueDomain`, catalog containers, tenancy namespacing | `types/src/schema.rs:5-33`, `types/src/catalog.rs` | **Partial**: additive scalar domains; composites remain data kinds |
| `crates/controlplane` | Real Openraft 0.10 group, cluster state, DDL/ops, membership roster, leases, read index, restore | `controlplane/src/openraft_adapter.rs:1-17`, `lib.rs:355-492` | **Strong**: cluster metadata, `ON CLUSTER` DDL, replicated DDL ordering |
| `crates/membership` | Join/replace/decommission/drain, identity, seed roster, events, secret, token | `membership/src/*` | **Strong**: replica discovery and health input |
| `crates/replication` | Source-domain durable log + follower apply (`012`) | `replication/src/lib.rs:1-10` | **Weak for tables**: not part replication; new queue/transfer layer needed |
| `crates/internode` | Framing, fanout, RPC, backpressure, quota broadcast, heartbeat, Raft wire/client | `internode/src/lib.rs:3-25`, `src/backpressure.rs`, `src/rpc.rs` | **Strong**: remote read/insert transport |
| `crates/placement` | Placement decisions for shards/replicas | `crates/placement` | **Strong**: shard/replica target selection |
| `crates/authz` | Access keys, principals, permissions, sessions, audit, SCRAM | `authz/src/permission.rs`, `src/session.rs` | **Strong**: RBAC and audit |
| `crates/tenancy` | Namespaces, quotas, isolation | `crates/tenancy` | **Strong**: tenant scoping and quotas |
| `crates/observability` | Metrics registry/recorder, query counters | `observability/src/lib.rs:98-157` | **Strong**: `system.metrics/events` source |
| `crates/admin-ui` | Router, authz, console, data management, shards, security, workbench, pages | `admin-ui/src/lib.rs:610-644`; modules `console.rs`, `data_management.rs`, `shards.rs` | **Strong**: host for the analytical UI |
| `crates/handler-clickhouse` | Native + HTTP handlers, session state, dispatch, a time-series-shaped SQL classifier | `handler-clickhouse/src/sql.rs` (1277 lines); `src/native.rs`; `src/http.rs` | **Partial**: wire framing reusable; SQL classification must be replaced |
| `crates/conformance` | Feature-gated suites, fixtures, live harnesses | `conformance/Cargo.toml` features | **Strong**: add `ch-*` profiles |

## 3. Capability Mapping (ClickHouse surface → product primitive)

Legend: **S** = strong reuse, **P** = partial / needs extension, **N** = new work.

| ClickHouse capability | Product primitive today | Readiness | Gap |
| --- | --- | --- | --- |
| Lexer / parser / AST | none (string classification) | **N** | New `chsql` front end |
| Semantic analysis / type check | `query::planner` type catalog only for CRUD | **P/N** | Expression type checker, aggregate/window context |
| Logical relational IR | flat `LogicalRequest` variants (`request.rs:258-390`) | **P/N** | Additive algebra nodes + physical planning |
| Optimizer | `EngineKind` choice, spill flags | **P/N** | Predicate/projection/partition pruning, join reorder, constant folding |
| `MergeTree` parts/granules/sparse index | time-series part only | **N** | New `crates/columnar` |
| Per-column codecs/encodings | `codec` block/codec ids | **S** | New column-chunk payload |
| WAL/ack/blocking pool | `storage::wal`, `timeseries::blocking` | **S** | Wire parts/mutations/DDL to the same seam |
| Merge scheduling | `timeseries::merge` (size-tiered/levelled) | **P** | General policy over arbitrary parts, engine-specific merge |
| Mutations | none for parts | **N** | Durable command, idempotent part rewrite |
| TTL | time-series retention | **P** | Expression/TTL actions per table |
| Skipping indexes / projections | none | **N** | Part metadata + read-path integration |
| Types | scalar `ValueDomain`; composite data kinds | **P/N** | Additive scalar domains; column type tree; binary layouts |
| Aggregate/sort/spill | query spill flag + engine hooks | **P** | Hash/parallel/two-stage/external algorithms |
| Joins | flat `Join` variant, `NestedLoopJoin`/`HashJoin` kinds | **P/N** | Real hash/partial-merge join over arbitrary keys |
| Distributed execution | `internode` fanout/RPC/backpressure | **P** | Shard-aware plan, result merge, retry/dedup, partial-failure contract |
| Replication | controlplane + membership + `replication` source log | **P/N** | Replicated table parts, queue, lag, catch-up, dedup, replicated DDL |
| `ON CLUSTER` | controlplane DDL/ops | **S/P** | SQL parsing + per-shard reporting |
| Views / materialized views | catalog objects, query planner | **P/N** | View expansion, trigger/refresh through the planner |
| Dictionaries | none | **N** | Catalog object, sources/layouts/refresh, `dictGet` |
| Functions | none of the analytical families | **N** | Function registry with documented semantics |
| Formats | some protocol/reply encoding | **P/N** | Native/RowBinary/CSV/TSV/JSON/XML/columnar formats |
| Native/HTTP protocol | framing + smoke dispatch | **P** | Real query execution, progress, exceptions, compression |
| `system.*` | none | **N** | Live views over catalog/parts/merges/replication/observability |
| Admin UI | generic console/data/shards pages | **P** | Analytical schema/query/parts/cluster panels |
| Authz/admission/accounting | `authz`, `tenancy`, `query` admission, `observability` | **S** | Enforce on every new path; authorization propagation to shards |
| Backup/restore | `crates/backup`, `storage::restore` | **P** | Analytical object coverage and verification |

## 4. Conflicts With Existing Design

1. **"Generalize the time-series part" vs `021` correctness.** The time-series part is not a general column store. `part/writer.rs:1-4` states "One `SSB1` block per series" and the payload has exactly four columns (`writer.rs:17-21`: timestamps, ordinals, expires_at, values). `PartMeta` (`part/mod.rs:79-114`) carries `series_min`/`series_max`, `epoch`, `interval_ms`, and `samples`, not a column set or per-column stats. The sparse index is `Vec<(u64, u64)>` of `(series_id, block_offset)` (`part/mod.rs:156-158`). Generalizing this would require either a union type inside every block or a second format behind the same module, and the series-keyed fast path would pay for generality it does not need. **Conflict is real; the audit rejects generalization.**
2. **"Reuse `LogicalRequest` as the ClickHouse IR" vs composability.** `LogicalRequest` has `Scan { filter: Option<String> }`, `Mutate { op, sql }`, `AdHocSql { sql }`, and flat `Aggregate`/`Join` variants (`request.rs:258-390`). A filter as a SQL string cannot be optimised, pushed down, or type-checked as a tree. Keeping this as the analytical IR would force the optimizer to re-parse strings, which is exactly the forbidden design. **Additive relational nodes are required.**
3. **"Extend the handler's classifier" vs real parsing.** `classify_timeseries` returns `None` for most SQL and uses `upper.starts_with("CREATE TABLE") && upper.contains("MERGETREE")` (`handler-clickhouse/src/sql.rs:220-235`). Extending this to the documented ClickHouse grammar would produce an unmaintainable, incorrect classifier and cannot produce an AST. **The classifier is replaced for ClickHouse statements, not extended.**
4. **"`catalog_exec` is the DDL path" vs analytical DDL.** `create_table` ignores the declared types and engine: it builds a `ContainerSchema` with every field `ValueDomain::Utf8`, `nullable: true`, and creates `L3Model::RelationalTable` with `StorageModeChoice::Memory` (`catalog_exec.rs:155-198`). Analytical DDL needs a different object kind and real type/engine metadata. The legacy function remains for legacy dialects; ClickHouse DDL goes through the planner and catalog with a new descriptor.
5. **"`replication` already does replication" vs table parts.** `crates/replication` is the `012` source-domain log and follower apply (`replication/src/lib.rs:1-10`). It has no part transfer, replica queue, lag, or table identity. Reusing it as-is would mislabel log replication as table replication. **Table replication is new work on `controlplane`/`membership`/`internode`, not a rename.**
6. **"Add composites to `ValueDomain`" vs `003`.** `ValueDomain` is a flat scalar enum (`types/schema.rs:5-33`). Adding `Array`/`Tuple`/`Map`/`Nested` as variants would flatten a recursive type into a scalar domain and break the `003` data-kind model. **Composites stay data kinds with a column type tree; only missing scalars are added.**
7. **"ClickHouse-native replication for compatibility" vs the constitution.** The brief and `.specify/memory/constitution.md` forbid a second consensus/Keeper. `controlplane` already owns Openraft (`openraft_adapter.rs:1-17`). Adding Keeper would be a second consensus path. **Refused; `Replicated*` maps to product replication.**
8. **"Compile the interface and call it done" vs the delivery rule.** Existing conformance rewards feature flags and interface presence; the ClickHouse program explicitly forbids that. **Wave gates and the status ladder are stricter than the existing habit.**

## 5. Gaps (Ordered by Wave)

| Gap | Needed by | Notes |
| --- | --- | --- |
| `crates/columnar` skeleton (part/granule/manifest/mark) | W0 | New crate; no SQL |
| `chsql` lexer/parser/AST/semantic skeleton | W0 | New front end; error spans and codes |
| Additive `005` IR nodes + lowering | W0 | No behavior change to existing variants |
| Refusal code table + packet mapping | W0 | Verify exact codes against docs in W0 |
| Feature flags and conformance profile scaffolding | W0 | Additive to `conformance/Cargo.toml` |
| Column-chunk block format + per-column min/max | W1 | Reuse `codec::BlockHeader`; new payload |
| WAL-backed insert + ack-after-durable | W1 | `storage::wal` + blocking seam |
| Sparse primary index and granule marks | W1 | Arbitrary PK tuple, not series id |
| Plain `MergeTree` merge + manifest swap | W1 | General policy, no dedup |
| Basic SELECT/INSERT/CREATE/DROP execution | W1 | Through the one IR |
| Optimizer rules and relational breadth | W2 | Joins, windows, subqueries, `PREWHERE`, `FINAL` |
| Aggregation/sort/spill algorithms | W2 | Reuse spill accounting |
| Mutations + TTL | W2 | Durable, idempotent |
| Full type inventory + binary layouts | W3 | `types` additive + `columnar` encodings |
| Function registry | W3 | Documented families |
| Formats and compression | W3 | Streaming, bounded |
| Distributed planning/execution | W4 | `internode` + control plane |
| Replicated parts/queue/lag/dedup/DDL | W4 | New table-replication layer |
| Views/dictionaries | W5 | Catalog + planner |
| Live `system.*` | W5 | Observability + engine introspection |
| Admin UI panels | W6 | `admin-ui` |
| Fault matrix, performance, compatibility | W7 | Evidence, not code volume |

## 6. Decision: Generalize `crates/timeseries` or Create `crates/columnar`?

### Decision

**Create `crates/columnar` as a new product-level primitive. Do not generalize `crates/timeseries`.**

### Evidence

| Fact | Time-series implementation | General analytical requirement | Consequence |
| --- | --- | --- | --- |
| Block payload | One `SSB1` block per series; exactly four columns: timestamps, ordinals, expires_at, values (`part/writer.rs:1-39`) | N user columns, each with its own type/encoding/codec | The payload is not a subset; it is a different schema |
| Part metadata | `series_min`/`series_max`, `epoch`, `interval_ms`, `samples`, `min_ts`/`max_ts` (`part/mod.rs:79-114`) | Column set, per-column stats, partition tuple, PK tuple, row count, marks | `PartMeta` would need a second, mostly-empty mode |
| Sparse index | `Vec<(u64, u64)>` of `(series_id, block_offset)` (`part/mod.rs:156-158`) | Arbitrary PK tuple → granule; per-column min/max | The index key type and pruning predicate differ |
| Memtable key | `BTreeMap<(series_id, ts), MemEntry>` (`memtable.rs:4`) | Rows keyed by insertion order/block, sorted on flush by PK | The ordered structure is a different abstraction |
| Merge semantics | Winner of duplicate `(series, ts)` is a shared `resolve` decision (`merge.rs:18-19`); size-tiered/levelled per partition (`merge.rs:1-16`) | Plain merge preserves all rows; `Replacing` dedups by PK/version; `Summing`/`Aggregating` transform | Merge is engine-specific and not a single `resolve` |
| Partitioning | Time interval (`epoch`/`interval_ms`) | Arbitrary partition expression/tuple (`toYYYYMM(date)`, `tenant_id`) | Retention-by-time is a special case |
| Read path | Decode a series range from a pinned `SortedRun` (`part/mod.rs:146-152`) | Scan/project/filter over column chunks, vectorised | Different access pattern |
| Retention | Time-based retention drops whole partitions | TTL actions per row/part, recompress/move | Overlapping but not identical |

### Why not generalize

- A union payload would put a branch in every time-series block read and force the series path to carry column-set metadata it never uses. That is a permanent tax on `021` for a feature `021` does not need.
- A second format inside `crates/timeseries` would make the crate own two unrelated storage models while its public API (`Part`, `PartSet`, `SortedRun`, `SeriesDictionary`) stays series-shaped. That is a de facto new crate with worse boundaries.
- The time-series merge is semantically wrong for analytical tables: dedup by `(series, ts)` is a time-series rule, while `MergeTree` must preserve rows and `ReplacingMergeTree` dedups by a declared key/version. Sharing the merge function would either break `021` or make `MergeTree` incorrect.
- The conformance isolation test already treats `timeseries` as an optional engine (`conformance/Cargo.toml` dev-dependency comment); a new crate follows the same precedent and keeps first-binary isolation.

### What is reused instead

- `crates/codec`: `BlockHeader`, encoding/codec ids, CRC32, AEAD header (`codec/src/block.rs:68-85`).
- The **write-then-swap manifest pattern** from `timeseries::merge` (`merge.rs:10-16`): pin inputs → write output → fsync → swap manifest → delete inputs; crash before swap leaves old manifest authoritative.
- The **blocking seam** (`timeseries/src/blocking.rs`) and `storage::wal` group commit/durable ack.
- The **capability dispatch pattern** (`query/src/capability.rs:29-60`; `engine.rs:80-86`): `crates/query` must not depend on `crates/columnar` (which depends on `query`), so add a `ColumnarCapability` trait and wire it like `VectorCapability`/`TimeseriesCapability`.
- The **catalog/capability registration** model: a `columnar_table` descriptor in `crates/types` (inventory row exists at `specs/003-type-system/contracts/type-inventory.md:96`), with real ops (`insert_batch`, `scan`, `aggregate`, `project`, `delete_where`).

### New crate boundary

`crates/columnar` owns:

- column type descriptors and column-chunk encode/decode (delegating codecs to `crates/codec`);
- part writer/reader, granule/mark, footer, checksums, quarantine;
- manifest and atomic publication;
- sparse primary index and per-column min/max;
- merge policy/scheduler and engine-specific merge functions;
- mutation execution primitives and TTL evaluation hooks;
- skipping-index and projection storage/pruning primitives.

It does **not** own SQL, protocol, catalog policy, admission, authz, replication consensus, or a binary. Those stay with `chsql`, `handler-clickhouse`, `query`, `controlplane`, `authz`.

## 7. Seams to Add (Contracts)

| Seam | Direction | Contract |
| --- | --- | --- |
| `ColumnarCapability` | `query` → `columnar` | `supports(type, op)` + `dispatch(...)`; a missing capability refuses, never succeeds |
| Catalog descriptor | `types`/`query` → `columnar` | Table descriptor with columns, engine, keys, settings, durability, storage mode |
| Part durability | `columnar` → `storage::wal` | Append record → durable ack → publish manifest; no ack before durable |
| Part transfer | `columnar` → `internode` | Frame with table/part identity, checksum, resumable chunks |
| Replication queue | `columnar`/`replication` → `controlplane` | Durable queue entries, idempotent apply, lag reporting |
| DDL fan-out | `chsql` → `controlplane` | Parsed DDL → control-plane op → per-shard result |
| `system.*` source | `columnar`/`replication`/`observability` → `query` | Live snapshots, no fabricated rows |
| UI API | `admin-ui` → `query`/`columnar` | Same auth/admission path as SQL |
| Conformance | `conformance` → all | `ch-core`…`ch-complete` features and wave filters |

## 8. Risks and Unknowns

| Risk | Impact | Mitigation |
| --- | --- | --- |
| Scope is program-sized (282 FRs, 250–400 matrix rows) | Partial delivery mistaken for complete | Wave gates + status ladder; no `COMPLETE` without evidence |
| Part-level replication is genuinely new | W4 slip | Build on existing controlplane/internode/quorum; no new consensus; fault tests first |
| ClickHouse type/format surface is large | W3 breadth | Implement documented subset, refuse the rest by name; matrix records status |
| Error-code exactness | Client compatibility | W0 verifies codes against docs; refusal tests assert code + name |
| Live ClickHouse absent in CI | Compatibility blind spots | Hand-derived expected results; nightly differential if available; gap stated |
| Optimizer correctness | Wrong results | Result-equivalence tests per rule; disable switch |
| Memory/cancellation under streaming | OOM/hung queries | Bounded buffers, backpressure, cancel tests in W2/W3 |
| UI scope creep | W6 slip | Read-only first; every action via existing auth path; no placeholder panels |
| `015` amendment forgotten | Contradictory docs | Explicit follow-up task, tracked outside this spec |

## 9. Audit Conclusion

The product has the right **seams** and the wrong **core** for this feature. Reusing the seams is mandatory; reusing the time-series core is not possible without damaging `021`. The implementation should proceed as: new `chsql` front end → additive `005` IR → new `crates/columnar` storage core → existing durability/catalog/cluster/security/observability/UI seams → wave gates that refuse everything not yet earned.
