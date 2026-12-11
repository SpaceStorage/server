---
speckit_command: specify
suggested_slug: clickhouse-analytics
source: operator-request-2026-12-03
read_after: 00-constitution.md
---

# Feature: Native ClickHouse-compatible analytical database

Implement ClickHouse-level analytical functionality **natively** in the existing
single-process product. The reference is the official ClickHouse documentation
(<https://clickhouse.com/docs/reference/home>) read as a *capability map*, not as
an implementation blueprint: no ClickHouse binary, no second daemon, no second
storage engine product, no ClickHouse-native replication or Keeper.

This supersedes the narrow ClickHouse row of `.specify/intent/15` (CREATE/INSERT/
SELECT only, dictionaries and materialized views MUST NOT). The compatibility
ceiling is amended by the resulting spec; the **constitution is not amended**.
Two of the old MUST-NOTs stay MUST-NOT with a product-native replacement:

- **ClickHouse-native replication** (ClickHouse ZooKeeper/Keeper coordination) —
  forbidden. Replicated table semantics MUST ride the product's existing
  `controlplane` + `replication` + `internode` + quorum path (`11`/`12`/`04`).
- **ClickHouse-native materialized views as a second engine** — forbidden; the
  view object is an ordinary product object whose refresh/insert trigger runs
  through the shared planner, not a side channel.

## Non-negotiable invariants (from the constitution and the operator brief)

1. **Fault tolerance.** Process crash, node failure, restart, network partition,
   disk/memory exhaustion MUST NOT lose acknowledged data or leave unrecoverable
   storage. Durability is `13` (WAL + blocking pool). An ack never counts a
   memory write alone.
2. **Replication and cluster.** No parallel consensus. Schema, parts, merges and
   mutations are coordinated through `controlplane`/`replication`/`internode`;
   local persistence, replication, write acknowledgement and read visibility are
   four distinct, documented states.
3. **Billing and resources.** Every query, background merge, mutation, index
   build, cache and inter-node transfer is admitted and accounted through the
   existing `07` quotas / `08` metrics / `05` admission path. No bypass.
4. **Isolation and security.** Tenant namespace isolation, RBAC/ACL from `14`,
   no SQL authorization bypass, no file/URL/table-function access to product
   internals, resource limits enforced, authorization context propagated to
   shards.
5. **Object lifecycle.** Create/alter/drop/rename/move/replicate/recover/export
   of databases, tables, views, dictionaries and parts all use the common
   catalog + durability path (`03`, `06`, `13`). No side-door persistence.
6. **No mocks, no silent downgrade.** Unsupported syntax/engine/format/function
   returns the ClickHouse-shaped named error. A fabricated `system.*` row or an
   empty success is a defect. Every implemented capability states its status.

## Scope (minimum capability map; the spec expands it into a matrix)

- SQL pipeline: lexer → parser → AST → semantic analysis/type check → name
  resolution → logical plan in the **one `005` IR** → optimizer → executor.
  Statements: SELECT/INSERT/CREATE/ALTER/DROP/TRUNCATE/RENAME/DESCRIBE/SHOW/
  EXPLAIN/WITH/UNION/subquery/CTE/GROUP BY/HAVING/ORDER BY/LIMIT/OFFSET/
  DISTINCT/window/JOIN (at least INNER/LEFT, hash join).
- Types: integer widths incl. 128/256, Float32/64, Decimal, String, FixedString,
  Bool, UUID, Date/Date32/DateTime/DateTime64, Enum, Nullable, LowCardinality,
  Array, Tuple, Map, Nested, JSON/Variant/Dynamic (bounded, documented), IPv4/
  IPv6, AggregateFunction/SimpleAggregateFunction states, geo types.
- Engines: MergeTree family (MergeTree, Replacing, Summing, Aggregating,
  Collapsing, VersionedCollapsing, Graphite) incl. ORDER BY/PARTITION BY/
  PRIMARY KEY/SAMPLE BY/TTL/settings, immutable parts, sparse primary index,
  granules, data skipping indexes (minmax/set/bloom/tokenbf/ngrambf), projections;
  Log/TinyLog/StripeLog/Memory/Null/Set/Join/File/URL/Dictionary/Distributed/
  View/MaterializedView/Buffer semantics.
- Backend: hash/parallel/two-stage/external aggregation, external sort, spilling,
  predicate/partition/index pruning, constant folding, join reorder (practical).
- Distributed: shard-aware execution, remote reads/inserts, result merge,
  cancellation, retry without double-executing non-idempotent work, partial
  failure semantics.
- Replication: replica discovery/sync/part transfer/recovery/queue/lag/
  dedup/replicated DDL/health — all through product membership.
- Views/dictionaries: ordinary, materialized (incremental + refreshable),
  dictionaries with sources/layouts/refresh/`dictGet`.
- Functions: the documented families (aggregate + combinators, quantile/stat,
  array, string, date/time, JSON, math, conditional, encoding/hash, bitwise,
  IP, geo, window, table, dictionary, information).
- Formats: Native, RowBinary(+WithNames[AndTypes]), CSV, TSV, JSON, JSONEachRow,
  JSONCompact(EachRow), XML, Parquet/ORC/Arrow/Avro/Protobuf/MsgPack (bounded,
  documented), streaming with backpressure and cancellation.
- Protocols: existing `clickhouse` native + `clickhouse-http` handlers extended;
  compression (LZ4/ZSTD), auth, TLS, streaming, prepared statements.
- System tables: real state from the product (`tables`, `columns`, `databases`,
  `parts`, `parts_columns`, `merges`, `mutations`, `replicas`,
  `replication_queue`, `distributed_ddl_queue`, `processes`, `query_log`,
  `part_log`, `metrics`, `events`, `asynchronous_metrics`, `settings`,
  `clusters`, `dictionaries`, `functions`, `data_skipping_indices`).
- Web UI: database/table/schema/column inspection, SQL editor (highlight,
  completion, schema discovery), query history/plan/profile, data browse with
  paging/filter/sort/insert/export, parts/partitions/indexes, views,
  dictionaries, cluster topology/shards/replica health/replication status,
  merges, mutations, resources, system tables, permissions, settings — inside
  the existing `admin-ui`, same routing/auth/lifecycle.

## Reuse map (do not duplicate)

| Need | Existing primitive |
|------|--------------------|
| Types / inventory / extension path | `crates/types` (`003`), additive inventory only |
| Planner, IR, admission, spill, cancel, distributed shuffle | `crates/query` (`005`) |
| WAL, durability, blocking pool | `crates/storage`, `crates/query::spill`, `013` |
| Codecs/compression (LZ4, ZSTD, Snappy) | `crates/codec` (`021`) |
| Immutable part format + merges + part pruning | `crates/timeseries` part/merge (generalize, do not fork) |
| Cluster metadata/DDL | `crates/controlplane` (`06`) |
| Quorum/replication/internode | `crates/replication`, `crates/internode`, `crates/membership` (`04`/`11`/`12`) |
| Authn/authz/quotas | `crates/authz` (`14`), `crates/tenancy` (`07`) |
| Metrics/logs/tracing | `crates/observability` (`08`) |
| Admin HTTP + UI | `crates/admin-ui` (`018`) |
| ClickHouse wire | `crates/handler-clickhouse` (`002`) |
| Conformance gate | `crates/conformance` (`016`) |

A new crate is justified only for the generic columnar model (parts, granules,
sparse index, merge scheduling) if `crates/timeseries` cannot be generalized
without breaking `021`. That decision belongs in `plan.md` with an explicit
trade-off, and the new crate MUST be a product-level primitive usable by other
columnar models.

## Required artifacts (persistent tracker in the repo)

1. Architecture audit (existing primitives, gaps, conflicts).
2. ClickHouse functional feature matrix (one row per documented feature).
3. Existing-primitive mapping.
4. Architecture design (components, APIs, data structures, storage/query/cluster
   models, recovery, accounting, config, public interfaces, UI).
5. Implementation roadmap (waves/slices).
6. Compatibility matrix (implemented / partial-with-deviation / unsupported /
   not-applicable), machine-checkable.
7. Testing strategy (unit, integration, fault injection, differential against a
   real ClickHouse where available, performance).
8. Known limitations.
9. Performance results.

Statuses per feature: NOT INVESTIGATED, INVESTIGATED, DESIGNED, IMPLEMENTED,
UNIT TESTED, INTEGRATION TESTED, FAULT TESTED, COMPATIBILITY VERIFIED, COMPLETE.
`COMPLETE` requires evidence on every preceding rung, not the existence of an
interface.

## Delivery rule

This is a staged program, not one uncontrolled change. The spec MUST define
independently verifiable waves whose conformance is green before the next wave
starts, and it MUST NOT mark a wave complete because its types compile. The
existing product (`017`–`024`, first binary, handler-absent and regression
fences) MUST stay green.
