# Feature Specification: Native ClickHouse-Compatible Analytical Database

**Feature Branch**: `025-clickhouse-analytics`

**Created**: 2026-12-03

**Status**: Draft

**Input**: Implement ClickHouse-level analytical capability **natively** inside the existing single-process, multi-threaded product. The ClickHouse documentation (<https://clickhouse.com/docs/reference/home>) is a capability map, never an implementation blueprint: no ClickHouse binary, no second daemon, no second storage-engine product, no ClickHouse-native replication, no Keeper/ZooKeeper, and no second consensus. Every statement goes through a real lexer → parser → AST → semantic analyser/type checker → name resolution → **one `005` logical IR** → optimizer → executor pipeline; it never becomes string matching, regular expressions, or a verb switch. Analytical storage is a generic columnar model (parts, granules, sparse primary index, merge scheduling) built on the product's existing durability (`013`), codec (`021`), catalog (`03`/`06`), replication (`06`/`11`/`12`/`04`), admission/accounting (`05`/`07`/`08`), tenancy/RBAC (`07`/`14`), admin UI (`018`), and ClickHouse wire handler (`002`). Anything this build cannot honour MUST be refused with the ClickHouse-shaped named error for that surface; a fabricated `system.*` row, an empty success, or a silent downgrade is a defect. The feature is delivered as independently gated waves W0–W7 and MUST keep `017`–`024` and the first binary green.

**Companion artifacts**: [`artifacts/architecture-audit.md`](artifacts/architecture-audit.md) records the existing-primitive inventory, capability map, conflicts, gaps, and the `crates/timeseries` vs `crates/columnar` decision. [`artifacts/feature-matrix.md`](artifacts/feature-matrix.md) and [`artifacts/feature-matrix.json`](artifacts/feature-matrix.json) are the documented-feature tracker (385 rows). [`checklists/requirements.md`](checklists/requirements.md) is the specification quality gate.

## Clarifications

Record of specification decisions encoded during authoring. There are no open `[NEEDS CLARIFICATION]` markers. The reference basis is the official ClickHouse documentation plus the repository primitives named per decision — never memory or a blog post.

| Topic | Decision |
| --- | --- |
| Scope of "ClickHouse-compatible" | The product implements ClickHouse's **documented analytical surface** (SQL, types, engines, storage behaviour, functions, formats, protocols, system tables, UI) on its own engine. "Compatible" never means byte-identical internals, on-disk format compatibility with ClickHouse parts, or interoperability with a ClickHouse server. A ClickHouse client that sends documented SQL and reads documented results works; a ClickHouse client that expects ClickHouse's private part files or Keeper does not. |
| SQL front end | A new dedicated front-end module/crate (working name `chsql`) owns lexer, parser, AST, semantic analysis, type check, and name resolution. It lowers into the existing `005` `LogicalRequest`/planner IR. The front end MUST NOT execute, MUST NOT read storage directly, and MUST NOT bypass admission. `handler-clickhouse` keeps only wire framing and delegates parsing; its current `starts_with`/`contains("MERGETREE")` classification (`crates/handler-clickhouse/src/sql.rs:220-235`) is replaced for statements `classify_timeseries` declines, not extended. Precedence: `classify_timeseries` is consulted first and returns `None` for non-`021` statements; `chsql` claims only what it declines; `021` MergeTree statements keep the time-series path. |
| One planner / one IR | `crates/query` remains the only planner and executor owner. The SQL front end emits additive relational IR nodes (`Project`, `Filter`, `Join`, `Aggregate`, `Sort`, `Limit`, `Window`, `SetOp`, `Values`, `Scan`, `Insert`, `Ddl`, `Explain`) into the same plan tree that the vector and time-series engines use. There is no second executor and no per-dialect execution path. `catalog_exec::execute_adhoc_sql`'s `first_verb` dispatch (`crates/query/src/catalog_exec.rs:25-61`) becomes a compatibility shim only for the legacy dialects; ClickHouse statements never reach it. |
| Generic columnar crate | A **new `crates/columnar`** is required; `crates/timeseries` is not generalized. The time-series part is series-keyed: one `SSB1` block per series with exactly four fixed columns (`crates/timeseries/src/part/writer.rs:1-39`), a `(series_id, block_offset)` sparse index only (`crates/timeseries/src/part/mod.rs:79-114,156-158`), and a memtable keyed by `(series_id, ts)` whose merge dedups that pair (`crates/timeseries/src/memtable.rs:4`). A general analytical table has N user columns, per-column min/max, per-granule marks, a primary-key sparse index over an arbitrary tuple, and merge semantics that do not dedup. Forcing both through one part format would either break `021` or produce a lowest-common-denominator format. `crates/columnar` is a product-level primitive, reusable by future columnar models, and owns parts/granules/index/merge scheduling only — not SQL, not a second engine binary. |
| Block framing reuse | `crates/columnar` reuses the `SSB1` header/footer framing, CRC32, optional AEAD, per-column encoding ids, and codec ids from `crates/codec` (`BlockHeader`, `Encoding`, `Codec`, `compress`). It does not reuse the four-column time-series payload. One block per column chunk per granule, so a granule is a row of blocks and a part is a sequence of granules. |
| Durability | Parts, mutations, DDL, and replicated log entries go through `013` (`crates/storage` WAL + dedicated blocking pool). A write is acknowledged only after the durable record exists under the declared durability contract; an in-memory buffer write is never an ack. The W1 default contract is **per block**: one WAL record per parsed block, wait for group-commit `fdatasync`, then ack; rows become visible from the durable record onward and part flush is lazy; `INSERT ... SELECT` acks per produced block. Merge output becomes visible only after its manifest swap is durable. Fsync and equivalent never run on a Tokio worker thread. |
| Replication | Replicated table semantics ride `crates/controlplane` + `crates/replication` + `crates/internode` + the existing quorum path (`06`/`11`/`12`/`04`). There is no Keeper, no ZooKeeper, no Raft-on-the-side, and no second consensus. ClickHouse `ReplicatedMergeTree('/clickhouse/tables/...', 'replica')` syntax is accepted, its path argument is **validated and mapped** to a product replication group, and a path that conflicts with the group's identity is refused by name. |
| Replication states | Four states are distinct and documented: **local persisted**, **replicated to quorum**, **acknowledged to client**, **visible to readers**. A replica that has not caught up reports lag and refuses reads that would violate the requested consistency level rather than serving stale data silently. |
| `Distributed` engine | `Distributed(cluster, db, table[, sharding_key])` maps to the product's L4 `distributed` composition. Cluster topology comes from the control plane, not from a config file duplicated in the SQL layer. `ON CLUSTER` DDL is executed through the control plane's DDL path, not by fan-out string concatenation in the handler. |
| Data-skipping and projections | Minmax, set, bloom_filter, tokenbf_v1, ngrambf_v1 indexes and projections are real part metadata plus real read-path pruning. An index that is parsed but not consulted is a defect; if a surface is not yet consulted it MUST refuse the `CREATE ... INDEX` / `PROJECTION` rather than accept and ignore it. |
| Types ownership | `crates/types` (`003`) owns the type inventory and `ValueDomain`. Today `ValueDomain` is scalar-only (`crates/types/src/schema.rs:5-33`). Additive scalar domains (Int8/16/128/256, UInt8/16/32/128/256, Float32, Decimal, FixedString, Date/Date32/DateTime/DateTime64, Enum, IPv4/IPv6, geo) are added to it. Composite kinds (`Array`, `Tuple`, `Map`, `Nested`, `JSON`/`Variant`/`Dynamic`, `AggregateFunction` state) are `003` **data kinds**, not a parallel type hierarchy and not flattened into `ValueDomain`. |
| `LowCardinality` and `Nullable` | `LowCardinality(T)` is column metadata plus dictionary encoding, not a distinct value domain. `Nullable(T)` is a null-bitmap wrapper over `T`'s domain, not a `ValueDomain` variant. Both are represented in the column type descriptor and preserved through ALTER and format encode/decode. |
| Bounded JSON/Variant/Dynamic | JSON, Variant, and Dynamic are supported in a **bounded** form: a declared maximum path/dynamic-type count, a declared maximum depth, and a documented fallback (spill to a `String` subcolumn or refuse the write) when the bound is exceeded. The bound is a table setting, visible in `system.tables`/`system.settings`, never an unbounded dynamic schema. |
| Refusal shape | Every unsupported syntax, engine, format, function, setting, or access path returns the ClickHouse **exception packet with a numeric code**. Product-specific refusals use `48 NOT_IMPLEMENTED` and name the surface; semantic refusals use the ClickHouse codes verified in W0 (`60 UNKNOWN_TABLE`, `62 SYNTAX_ERROR`, `47 UNKNOWN_IDENTIFIER`, `53 TYPE_MISMATCH`, `36 BAD_ARGUMENTS`, `241 MEMORY_LIMIT_EXCEEDED`, `159 TIMEOUT_EXCEEDED`, `202 TOO_MANY_SIMULTANEOUS_QUERIES`, `201 QUOTA_EXCEEDED`, `497 ACCESS_DENIED`). A refusal carries the offending identifier verbatim. |
| Escape hatches | `File`, `URL`, `S3`, `HDFS`, `JDBC`, `MySQL`, `PostgreSQL`, `SQLite`, `ODBC`, `remote()`, `remoteSecure()`, `url()`, `file()`, `s3()`, `hdfs()`, `jdbc()`, `mysql()`, `postgresql()`, `INTO OUTFILE`, `INTO S3`, and `FORMAT ... INTO` are **refused by name**. No query may read or write a product-internal path, secret, or socket through a table function. Legitimate bulk movement uses the product's ingest/export APIs (`009`/`010`) and S3 protocol (`019`), not SQL file functions. Table functions and output-redirect clauses are refused with `48 NOT_IMPLEMENTED` naming the function/clause; unknown ordinary functions use `46 UNKNOWN_FUNCTION`. `toYYYYMM`/`toYYYYMMDD` are accepted only inside `PARTITION BY`. |
| `system.*` truth | Every `system.*` table exposed is fed from live product state: `tables`, `columns`, `databases`, `parts`, `parts_columns`, `merges`, `mutations`, `replicas`, `replication_queue`, `distributed_ddl_queue`, `processes`, `query_log`, `part_log`, `metrics`, `events`, `asynchronous_metrics`, `settings`, `clusters`, `dictionaries`, `functions`, `data_skipping_indices`. `query_log`/`part_log` are real bounded logs with declared retention and documented loss on restart if in-memory. `system.zookeeper` is refused by name. A table with no real backing state is not exposed at all. |
| Status vocabulary | The only allowed statuses per matrix row are `NOT INVESTIGATED`, `INVESTIGATED`, `DESIGNED`, `IMPLEMENTED`, `UNIT TESTED`, `INTEGRATION TESTED`, `FAULT TESTED`, `COMPATIBILITY VERIFIED`, `COMPLETE`. `COMPLETE` requires evidence on every preceding rung. A row may not skip a rung. "Interface exists" is never evidence for `IMPLEMENTED`. |
| Wave independence | W0–W7 each have a conformance profile and a gate. A wave starts only when the previous wave's gate is green on the committed tree. Types compiling, a route existing, or a `system.*` table returning headers is never a gate pass. |
| First-binary boundary | This feature is **not** the first binary (`016`). It lands after the existing profile and must be additive: with `ch-*` features off, `017`–`024`, the first binary, the handler-absent fence, and the regression fences stay green. |
| `015` amendment | The narrow ClickHouse row in `.specify/intent/15-compatibility-and-limits.md` is superseded by this spec. Dictionaries, materialized views, and replicated-table semantics move from MUST NOT to MUST (product-native). ClickHouse-native replication/Keeper and a second engine remain MUST NOT. The **constitution is not amended**; the `015` file edit is a follow-up implementation task, not part of this specification write. |
| Conformance profiles | `ch-core`, `ch-analytics`, `ch-types`, `ch-cluster`, `ch-surface`, `ch-ui`, `ch-complete`, each run as `cargo test -p spacestorage-conformance --features <profile>`. `ch-complete` implies all previous profiles and the pre-existing gate. |
| Differential testing | Where a real ClickHouse is available in a developer environment, differential tests compare result sets and error codes for the documented subset. CI does not require a ClickHouse container; the absence of live differential coverage in CI is stated, not hidden. Hand-written expected results derived from the documentation remain the merge gate. |
| Performance claim | No performance number is claimed in this spec. W7 defines measurement method and records results; a number without a reproducible workload, hardware description, and query set is not a result. |
| Feature wiring (`ch-*`) | `chsql`/`crates/columnar` are always-built workspace members. `node`/`spacestoraged` depend on them **optionally** behind one `clickhouse` feature; `release-profile`/`config` forwards `ch-core`…`ch-complete`; `conformance` `ch-*` features select test binaries only and keep non-optional dev-dependencies, following the `021`/`023` precedent. With the feature off the first binary does not link them and the crate graph is unchanged. |
| `columnar` durability layout | One `DriveWal` per node with drive id `columnar`; records use the `CCP1` WAL envelope over the existing `WalRecordType::Put` with an in-payload columnar kind discriminator; manifests live at `<data_root>/columnar/<tenant>/<db>/<table>/manifest`. `crates/storage`'s public API is unchanged. |

### Session 2026-12-03

| # | Question | Answer |
| --- | --- | --- |
| Q1 | What is the exact W1 gate subset of statements and types? | W1 = `CREATE` / `INSERT VALUES\|SELECT` / `SELECT` (projection, `WHERE`, `ORDER BY`, `LIMIT`) / `DROP` on a single table; no aggregation, joins, windows, subqueries, or CTEs. Types: `UInt8/16/32/64`, `Int8/16/32/64`, `Float64`, `String`, `FixedString`, `Date`, `DateTime`. `Decimal`, `Enum`, IP, timezone-bearing `DateTime`, `DateTime64`, and every composite are refused by name. US1's `GROUP BY`/`HAVING`/window/`INNER JOIN` set is validated at the W2 gate. |
| Q2 | How are `ch-*` features wired across workspace, daemon, and conformance? | Always-built `chsql`/`columnar` workspace members; optional `clickhouse` dependency from `node`/`spacestoraged`; `release-profile`/`config` forwards `ch-core`…`ch-complete`; conformance `ch-*` features select test binaries only; dev-dependencies stay non-optional. |
| Q3 | Where does `crates/columnar` persist inside the `013` layout? | One `DriveWal` per node, drive id `columnar`; `WalRecordType::Put` with an in-payload kind discriminator; manifests at `<data_root>/columnar/<tenant>/<db>/<table>/manifest`; no `013` public API change. |
| Q4 | What is the W1 `INSERT` durability point and ack semantics? | Per block: one WAL record per parsed block, wait for group-commit `fdatasync`, then ack; rows visible from the durable record onward; part flush lazy; `INSERT ... SELECT` acks per produced block. |
| Q5 | Which SQL setting exposes read consistency and how is an unsatisfiable level refused? | `spacestorage_read_consistency = local\|quorum\|current_replica`; `select_sequential_consistency` is an accepted alias for `quorum`; unsatisfiable → `159 TIMEOUT_EXCEEDED`; unknown value → `36 BAD_ARGUMENTS`. |

### Compatibility ceiling amendment (`015`)

| `015` row | Old ceiling | New ceiling in this feature |
| --- | --- | --- |
| ClickHouse SQL | CREATE/INSERT/SELECT only | Full documented statement surface listed in FR-CH-SQL, through the real pipeline |
| Dictionaries | MUST NOT | MUST: product-native dictionary objects, sources, layouts, refresh, `dictGet` |
| Materialized views | MUST NOT (second engine) | MUST as ordinary product objects with planner-driven refresh/insert trigger; MUST NOT be a second engine |
| Replicated engines | MUST NOT (ClickHouse-native) | MUST for product-native replicated semantics; MUST NOT for Keeper/ZooKeeper/native ClickHouse replication |
| Second storage engine product | MUST NOT | Unchanged MUST NOT |
| File/URL/table-function escape | Not addressed | Explicit MUST NOT, refused by name |
| Escape hatches | Not addressed | MUST NOT, refused by name (`48 NOT_IMPLEMENTED`) |

### Capability status vocabulary

`NOT INVESTIGATED` → `INVESTIGATED` → `DESIGNED` → `IMPLEMENTED` → `UNIT TESTED` → `INTEGRATION TESTED` → `FAULT TESTED` → `COMPATIBILITY VERIFIED` → `COMPLETE`.

Evidence required to advance a rung:

| Rung | Minimum evidence |
| --- | --- |
| `INVESTIGATED` | A documentation reference URL and the repository primitive that would host it, recorded in the feature matrix. |
| `DESIGNED` | The data model, IR/API shape, durability point, and failure behaviour are written in `plan.md`/`data-model.md`/`contracts/`. |
| `IMPLEMENTED` | Code path exists and is reachable through the real front end; no test claim yet. |
| `UNIT TESTED` | Unit tests cover happy path, boundary, and at least one refusal. |
| `INTEGRATION TESTED` | An end-to-end test through the wire handler or conformance harness with durable state. |
| `FAULT TESTED` | Crash/restart/partition/disk-full injection shows no acknowledged-data loss and no unrecoverable state. |
| `COMPATIBILITY VERIFIED` | Result shape, type names, error code, and format bytes match the documented ClickHouse contract for the row's scope. |
| `COMPLETE` | All of the above plus the row's wave gate green and no silent downgrade. |

## User Scenarios & Testing *(mandatory)*

### User Story 1 — An analyst creates a real MergeTree table and queries it correctly (Priority: P1)

An analyst connected through the ClickHouse native or HTTP handler runs `CREATE TABLE events (...) ENGINE = MergeTree ORDER BY (tenant_id, event_date, event_id) PARTITION BY toYYYYMM(event_date)`, inserts rows with `INSERT ... VALUES` and `INSERT ... SELECT`, then runs `SELECT` with `WHERE`, `GROUP BY`, `HAVING`, `ORDER BY`, `LIMIT`, `DISTINCT`, a window function, and an `INNER JOIN`. The statement is lexed, parsed, type-checked, resolved, planned into the one `005` IR, optimised, and executed. Results, column names, and ClickHouse type names match the documented contract.

**Why this priority**: This is the minimum viable analytical product. Without a correct write path and a correct relational read path, every other surface is decoration.

**Independent Test**: Through the conformance harness, create a table, insert a fixture set, run each query form, compare typed rows against hand-computed expected results, and assert the `EXPLAIN` output names the same plan nodes the executor ran. No ClickHouse binary involved. The full US1 query set — `GROUP BY`/`HAVING`, a window function, and `INNER JOIN` — is validated at the **W2** gate; the **W1** gate validates the narrower subset (single-table projection, `WHERE`, `ORDER BY`, `LIMIT`) and refuses the rest by name.

**Acceptance Scenarios**:

1. **Given** an empty database, **When** the analyst creates a partitioned `MergeTree` table, **Then** a real table object exists in the catalog with its columns, primary key, partition key, sorting key, and settings, and `system.tables`/`system.columns` report them.
2. **Given** a created table, **When** the analyst inserts rows and reads them back, **Then** every documented scalar and composite type round-trips exactly, including `Nullable`, `LowCardinality`, `Array`, `Tuple`, and `Map`.
3. **Given** inserted rows, **When** the analyst runs an aggregate query with `GROUP BY`/`HAVING` and a window function, **Then** the result matches the hand-computed expectation and spills rather than OOM when the group set exceeds the memory limit.
4. **Given** a query with a predicate on the sorting key and a partition predicate, **When** it executes, **Then** the plan prunes parts and granules and the read counts reported in `system.query_log` reflect the pruning.

---

### User Story 2 — Acknowledged data survives crash, restart, and merge/mutation (Priority: P1)

An operator inserts rows, receives an acknowledgement, and the process is killed. On restart the rows are present. A background merge and a mutation are running when the process is killed; on restart the merge either completed durably or is retried from durable input, and the mutation is either fully applied once or retried idempotently. No acknowledged row is lost, no part is half-written, and no mutation is applied twice.

**Why this priority**: The constitution makes durability non-negotiable. An analytical database that loses acknowledged inserts is not a product.

**Independent Test**: Fault-injection harness kills the process at each durability seam (after WAL append, after part write before manifest, after manifest swap, during merge, during mutation) and asserts the post-restart invariant for each seam.

**Acceptance Scenarios**:

1. **Given** an insert acknowledged to the client, **When** the process is killed immediately after the ack, **Then** the row is readable after restart.
2. **Given** a merge that has written output parts but not swapped the manifest, **When** the process is killed, **Then** the input parts remain readable, the orphan output is quarantined or garbage-collected, and no duplicate row appears.
3. **Given** a mutation acknowledged as started, **When** the process is killed mid-mutation, **Then** after restart the mutation is present exactly once in `system.mutations`, completes, and does not double-apply a non-idempotent expression.
4. **Given** disk full during a part write, **When** the write fails, **Then** the client receives an error, no partial part is registered, and previously acknowledged data is untouched.

---

### User Story 3 — Tenant isolation, RBAC, and admission are not bypassable through SQL (Priority: P1)

A user in tenant A cannot see, read, write, or infer tenant B's databases, tables, parts, dictionaries, or query text. A user without `SELECT` on a table receives `497 ACCESS_DENIED`, not an empty result. A query that exceeds the tenant's memory, concurrency, or quota limit is refused with the ClickHouse code for that limit, and the refusal is accounted.

**Why this priority**: Analytical SQL is the largest new attack surface in the product. A single bypass invalidates the tenancy and authorization model.

**Independent Test**: Two tenants, two roles, one shared cluster. Attempt cross-tenant `SELECT`, `INSERT`, `DROP`, `RENAME`, `dictGet`, `system.*` queries, `ON CLUSTER` DDL, and `EXPLAIN`; assert named refusals and no metadata leak.

**Acceptance Scenarios**:

1. **Given** a user with no grant on `tenant_b.events`, **When** they run `SELECT * FROM tenant_b.events`, **Then** the reply is `497 ACCESS_DENIED` and reveals no row count, schema, or part metadata.
2. **Given** a tenant memory limit, **When** an aggregation exceeds it, **Then** the query spills per the spill contract or fails with `241 MEMORY_LIMIT_EXCEEDED`, and either way the tenant's accounting records the attempt.
3. **Given** a background merge or mutation, **When** it consumes CPU, memory, or inter-node bandwidth, **Then** the consumption is admitted and accounted through the same `07`/`08` path as a foreground query.
4. **Given** an `ON CLUSTER` DDL statement, **When** the user lacks the privilege on any target shard, **Then** the whole statement is refused before any shard applies it.

---

### User Story 4 — Unsupported surfaces are refused by name, never silently downgraded (Priority: P1)

A user tries `ENGINE = File`, `url('http://...')`, `SELECT ... INTO OUTFILE`, `ReplicatedMergeTree('/clickhouse/tables/x', 'r')` with a path that conflicts with the replication group, an unknown aggregate function, or `system.zookeeper`. Each attempt returns the ClickHouse exception packet with a numeric code and the offending identifier. Nothing executes partially and no empty success is returned.

**Why this priority**: Silent downgrade is worse than absence: it produces plausible wrong answers and destroys trust in every other result.

**Independent Test**: A refusal matrix runs one statement per unsupported surface, asserting the exact code class, the identifier in the message, and that catalog/storage state is unchanged.

**Acceptance Scenarios**:

1. **Given** `CREATE TABLE t (x UInt8) ENGINE = File(CSV, '/etc/passwd')`, **When** executed, **Then** the reply is a named refusal and no file is opened.
2. **Given** an unknown function `frobnicate(x)`, **When** the query is analysed, **Then** the reply is `46 UNKNOWN_FUNCTION` (verified in W0) naming `frobnicate`, and the query is not planned.
3. **Given** a `ReplicatedMergeTree` path that does not match the table's replication group, **When** the table is created, **Then** the reply is `36 BAD_ARGUMENTS` explaining the mismatch, and no replica is registered.
4. **Given** `SELECT * FROM system.zookeeper`, **When** executed, **Then** the reply is `48 NOT_IMPLEMENTED` naming `system.zookeeper`, and no empty table is returned.

---

### User Story 5 — Distributed and replicated reads stay correct under failure (Priority: P2)

A table is replicated across two replicas and queried through a `Distributed` table across two shards. One replica is stopped mid-query. The query either returns a complete, correctly merged result under the requested consistency, or fails with a named partial-shard error; it never returns a silently truncated result. When the replica returns, replication catches up, lag is visible in `system.replicas`/`system.replication_queue`, and the replica refuses reads that would violate the requested consistency until it has caught up.

**Why this priority**: Analytical clusters are the normal deployment. A distributed result that silently drops a shard is a data-correctness bug.

**Independent Test**: Two-node harness with `attach_peer`, stop one node during a remote read, assert error-or-complete-result, then restart and assert queue drain and lag return to zero.

**Acceptance Scenarios**:

1. **Given** a `Distributed` query over two shards, **When** one shard is unreachable, **Then** the query fails with a named error listing the shard, unless the statement explicitly allows partial results, in which case the client sees a warning and a partial-result marker.
2. **Given** a replicated insert acknowledged by quorum, **When** one replica was down, **Then** the returning replica fetches the missing part, `system.replication_queue` drains, and reads see the row.
3. **Given** a retry after a network timeout, **When** the original insert may have applied, **Then** the retry is deduplicated by the replicated insert identity and the row appears once.
4. **Given** `ON CLUSTER`, **When** one shard rejects the DDL, **Then** the control plane reports the per-shard outcome in `system.distributed_ddl_queue` and does not claim cluster-wide success.

---

### User Story 6 — Views and dictionaries are ordinary product objects (Priority: P2)

A user creates a normal view, a materialized view with an insert trigger, a refreshable materialized view, and a dictionary backed by a product table or an external source the product supports. Every refresh and trigger runs through the shared planner; `dictGet` returns real dictionary data; a dictionary that cannot refresh reports its error in `system.dictionaries` rather than returning stale data as fresh.

**Why this priority**: Views and dictionaries are how analytical users model data. Implementing them as a side channel would create a second engine, which the brief forbids.

**Independent Test**: Create each object, mutate the base table, assert trigger/refresh effects, query `system.dictionaries`/`system.tables`, and break the source to assert an honest error status.

**Acceptance Scenarios**:

1. **Given** a materialized view with an insert trigger, **When** rows are inserted into the source, **Then** the view's target receives the transformed rows through the same planner and durability path, and a failed trigger fails the insert atomically.
2. **Given** a refreshable materialized view, **When** its schedule fires, **Then** the refresh is admitted and accounted like any query and its status is visible.
3. **Given** a dictionary whose source is unavailable, **When** `dictGet` is called, **Then** the reply is a named error and `system.dictionaries` shows the failure, never a fabricated value.

---

### User Story 7 — `system.*` tables and the UI tell the operational truth (Priority: P2)

An operator opens the admin UI and sees databases, tables, columns, parts, partitions, indexes, merges, mutations, replicas, replication queue, cluster topology, dictionaries, settings, and running queries. Each value matches what the engine is actually doing at that moment. The SQL editor completes schema names, runs queries, and shows the real plan and profile. Any panel with no real backend is absent, not a placeholder.

**Why this priority**: Operators cannot run an analytical cluster blind, and fabricated operational data is explicitly a defect.

**Independent Test**: Drive a known workload, snapshot `system.*` and the UI API at a known point, and compare against engine-internal counters; then stop a merge/mutation and assert the state changes accordingly.

**Acceptance Scenarios**:

1. **Given** a running merge, **When** the operator reads `system.merges`, **Then** the row shows the real parts, progress, and elapsed time, and disappears when the merge finishes.
2. **Given** a mutation in progress, **When** the operator reads `system.mutations`, **Then** the row shows real `parts_to_do`, `is_done`, and failure reason.
3. **Given** the UI data browser, **When** the operator pages, filters, sorts, inserts, and exports, **Then** every action goes through the same authz and admission path as SQL, and export uses a supported product format.
4. **Given** a `system.*` table whose backing state is not implemented, **When** the operator queries it, **Then** the table is not exposed at all or returns a named refusal — never headers with zero fabricated rows.

---

### User Story 8 — Streaming formats and protocol behave under backpressure and cancellation (Priority: P2)

A client requests a large result as `JSONEachRow` over HTTP with `LZ4`/`ZSTD` compression, reads slowly, then cancels. The server applies backpressure, does not buffer the whole result in memory, stops work promptly on cancel, and releases admission slots. A malformed format name or an unsupported compression codec is refused by name.

**Why this priority**: Analytical result sets are large. A server that buffers or ignores cancellation falls over on the first real export.

**Independent Test**: Stream a result larger than the memory limit to a slow reader, assert bounded memory and backpressure; cancel mid-stream and assert query termination and slot release; request an unsupported format/codec and assert the named error.

**Acceptance Scenarios**:

1. **Given** a result larger than the memory limit, **When** streamed to a slow client, **Then** memory stays bounded and the query respects the client's read rate.
2. **Given** a streaming query, **When** the client disconnects, **Then** execution stops within the cancellation deadline and the admission slot and memory are released.
3. **Given** `FORMAT Parquet` where the build has no Parquet writer, **When** requested, **Then** the reply is `48 NOT_IMPLEMENTED` naming `Parquet`, and no partial file is emitted.

---

### User Story 9 — The existing product stays green (Priority: P1)

After this feature lands, every `017`–`024` conformance profile, the first binary, the handler-absent fence, and the regression fences still pass. Turning the `ch-*` features off yields the previous behaviour exactly.

**Why this priority**: A new engine that breaks the existing product is not shippable, regardless of its own coverage.

**Independent Test**: Run the pre-existing full gate with `ch-*` off and on; diff the public behaviour.

**Acceptance Scenarios**:

1. **Given** the tree with `ch-*` disabled, **When** the pre-existing conformance gate runs, **Then** it is green and byte-for-byte behaviour is unchanged.
2. **Given** the tree with `ch-complete`, **When** the full gate runs, **Then** both the new profiles and the pre-existing profiles are green.

### Edge Cases

- Insert of a row whose value exceeds a declared `LowCardinality` dictionary bound: the write is refused with a named error, not silently promoted to a plain column mid-part.
- `Nullable` inside `LowCardinality` and `LowCardinality(Nullable(T))`: both are represented, and the null bitmap is preserved through encoding, merge, and format output.
- A `Decimal` operation that overflows its declared precision/scale: refused with `53 TYPE_MISMATCH`/`36 BAD_ARGUMENTS` as appropriate; never truncated silently.
- `DateTime64` with a timezone: stored as UTC instant plus declared timezone metadata; format output honours the declared zone; an unknown zone is refused.
- `Array`/`Tuple`/`Map` nesting beyond the declared depth bound: refused at DDL or insert, never partially flattened.
- `JSON`/`Variant`/`Dynamic` exceeding the declared path/type bound: documented fallback or refusal; never unbounded growth.
- `ORDER BY`/`PRIMARY KEY` expression that is non-deterministic or type-unstable: refused at DDL.
- `ALTER` that changes the sorting key or partition key on a non-empty table: refused by name unless a documented rewrite path exists.
- Mutation whose predicate references a column not in the part: handled by the default-value contract or refused; never a panic.
- Merge of parts with different codecs/encodings: supported; the output records every codec used.
- TTL that deletes all rows of a part while a query reads it: the reader sees a consistent snapshot or a retryable error, never a torn part.
- `INSERT ... SELECT` from the same table being mutated: snapshot isolation is stated; no read of uncommitted mutation output.
- Two concurrent `CREATE TABLE IF NOT EXISTS` with different schemas: one wins, the other returns the documented existing-table result; no half-created table.
- `RENAME`/`MOVE` of a table with in-flight merges/mutations: in-flight work is cancelled or retargeted atomically; no part is written under the old identity after the rename is acknowledged.
- Replica receiving a part for a table it does not have: queued or refused per the replication contract, with the reason in `system.replication_queue`.
- Shard returning a result whose schema differs from the coordinator's expectation: refused as a distributed schema mismatch, never coerced.
- Client cancels during `INSERT ... SELECT`: partial insert is either fully rolled back or durably recorded as partial per the declared semantics, and the choice is documented.
- Query with `SETTINGS max_memory_usage=...` above the tenant ceiling: clamped with a warning or refused by name; never silently honoured past the ceiling.
- `EXPLAIN` of a query that would be refused at execution: `EXPLAIN` must refuse for the same reason, not print a plan for an impossible query.
- Disk-full during merge output: inputs remain, output is discarded, merge is retried later, no data loss.
- Clock skew across nodes affecting `DateTime`/TTL: documented behaviour and bounds; no silent negative TTL.

## Requirements *(mandatory)*

Requirement IDs are stable. `FR-CH-*` is the normative behaviour; the feature matrix (`artifacts/feature-matrix.md`/`.json`) maps documented ClickHouse features to these requirements and to a wave. A requirement is satisfied only at the status its matrix rows have earned.

### Functional Requirements — SQL front end and statement surface

- **FR-CH-001**: The build MUST lex ClickHouse SQL with a real lexer that produces tokens with source spans, handling quoted identifiers (backtick and double quote), string and numeric literals, heredoc-style strings, comments (`--`, `#`, `/* */`), and multi-statement input.
- **FR-CH-002**: The build MUST parse the documented ClickHouse grammar into a typed AST. Parsing MUST NOT be implemented with `starts_with`, `contains`, or regular expressions; those existing patterns in `crates/handler-clickhouse/src/sql.rs:220-235` MUST be removed for ClickHouse statements.
- **FR-CH-003**: The AST MUST represent every statement form in FR-CH-007 through FR-CH-020 explicitly, including nested expressions, aliases, `FORMAT`, `SETTINGS`, and `ON CLUSTER`.
- **FR-CH-004**: Semantic analysis MUST type-check expressions, resolve functions and operators, validate aggregate/window context, and reject invalid nesting before planning.
- **FR-CH-005**: Name resolution MUST resolve database, table, column, alias, and dictionary names through the catalog with tenant scoping; ambiguity MUST be a named error, never a first-match guess.
- **FR-CH-006**: Syntax and semantic errors MUST report the ClickHouse exception code and the source position; a parser panic or an internal string is a defect.
- **FR-CH-007**: `SELECT` MUST support projection expressions, `*`, `COLUMNS(...)`/`* EXCEPT`/`* REPLACE` where documented, `FROM` with subquery and join, `WHERE`, `PREWHERE`, `GROUP BY` (including `WITH ROLLUP`/`CUBE`/`TOTALS` where documented), `HAVING`, `ORDER BY` with `ASC`/`DESC`/`NULLS FIRST|LAST`, `LIMIT`/`OFFSET`, `DISTINCT`, `SAMPLE`, `FINAL`, and `FORMAT`.
- **FR-CH-008**: `WITH` CTEs, scalar subqueries, `IN` subqueries, `EXISTS`, and `UNION ALL`/`UNION DISTINCT` MUST parse, plan, and execute through the one IR; recursive CTEs are not part of the documented ClickHouse surface and MUST be refused by name.
- **FR-CH-009**: `GROUP BY` MUST support ordinal, expression, and `ALL` forms where documented, and aggregate combinators MUST compose with grouping correctly.
- **FR-CH-010**: `ORDER BY` MUST support expressions, ordinals, aliases, collation where documented, and a stable tie-break for deterministic output.
- **FR-CH-011**: Window functions MUST support `PARTITION BY`, `ORDER BY`, frame clauses, and the documented window function set, with correct peer/frame semantics.
- **FR-CH-012**: `JOIN` MUST support `INNER`, `LEFT`, `RIGHT`, `FULL`, `CROSS`, `LEFT SEMI`, `LEFT ANTI`, `ASOF`, and `GLOBAL` forms where documented; at minimum `INNER` and `LEFT` MUST use a hash join.
- **FR-CH-013**: `INSERT` MUST support `VALUES`, `SELECT`, and `FORMAT` input, with column lists, `DEFAULT` expressions, and per-block parsing under backpressure.
- **FR-CH-014**: `CREATE` MUST support `DATABASE`, `TABLE`, `VIEW`, `MATERIALIZED VIEW`, `DICTIONARY`, `INDEX`, and `PROJECTION` with the documented clauses (`ENGINE`, `ORDER BY`, `PARTITION BY`, `PRIMARY KEY`, `SAMPLE BY`, `TTL`, `SETTINGS`, `AS SELECT`).
- **FR-CH-015**: `ALTER` MUST support `ADD`/`DROP`/`MODIFY`/`RENAME`/`COMMENT COLUMN`, `ADD`/`DROP INDEX`, `ADD`/`DROP PROJECTION`, `MODIFY SETTING`, `MODIFY TTL`, and partition operations, with an explicit refusal where an operation is not safe on existing data.
- **FR-CH-016**: `DROP`, `TRUNCATE`, `RENAME`, and `EXCHANGE TABLES` MUST be atomic at the catalog level and MUST interact correctly with in-flight merges, mutations, and readers.
- **FR-CH-017**: `DESCRIBE`, `SHOW DATABASES|TABLES|CREATE TABLE|SETTINGS|PROCESSLIST`, and `EXISTS` MUST return live catalog data with ClickHouse-shaped columns.
- **FR-CH-018**: `EXPLAIN` MUST support `AST`, `SYNTAX`, `PLAN`, `PIPELINE`, and `ESTIMATE` where documented; `PLAN` MUST describe the plan actually executed, not a separately generated description.
- **FR-CH-019**: `SET`/`SETTINGS` MUST apply at session and statement scope with documented precedence, be validated by name and range, and be visible in `system.settings` and `system.query_log`.
- **FR-CH-020**: `ON CLUSTER` MUST parse on every supported DDL and route through the control plane (FR-CH-134–136), never through handler-side string concatenation.
- **FR-CH-021**: Parameterized queries (`{name:Type}`) and the HTTP/native parameter binding path MUST be supported or refused by name; a value must never be interpolated into SQL text by the server.
- **FR-CH-022**: Identifier quoting, case sensitivity, reserved words, `CAST`/`::`, array/tuple literals, and interval literals MUST follow the documented ClickHouse rules.
- **FR-CH-023**: Multiple statements in one request MUST execute in order with documented stop-on-error semantics; an unsupported statement anywhere in the batch MUST refuse before partial execution unless the client explicitly requested per-statement results.
- **FR-CH-024**: Any statement form not implemented MUST be refused with `48 NOT_IMPLEMENTED` naming the form, before planning or execution.

### Functional Requirements — one IR, planner, and optimizer

- **FR-CH-025**: Every ClickHouse statement MUST lower into the existing `005` `crates/query` planner and IR. No ClickHouse path may execute SQL directly, and no second executor may exist.
- **FR-CH-026**: The IR MUST gain additive relational nodes — at minimum `Project`, `Filter`, `Join`, `Aggregate`, `Sort`, `Limit`, `Window`, `SetOp`, `Values`, `Scan`, `Insert`, `Ddl`, and `Explain` — without changing the meaning of existing `LogicalRequest` variants.
- **FR-CH-027**: The SQL front end MUST NOT depend on storage, replication, or wire crates; it emits IR and receives catalog metadata through the existing planner interfaces.
- **FR-CH-028**: Logical planning MUST be followed by a physical planning step that chooses scan, join, aggregation, and sort algorithms from declared table properties and resource limits.
- **FR-CH-029**: The optimizer MUST implement constant folding, predicate pushdown, projection pruning, partition pruning, primary-key/granule pruning, limit pushdown, and redundant-sort elimination, each with a test that the plan changes and the result does not.
- **FR-CH-030**: Subquery decorrelation MUST handle correlated scalar and `IN` subqueries where documented; an undecorrelatable subquery MUST be executed by a documented fallback or refused, never silently mis-planned.
- **FR-CH-031**: Join reorder MUST be cost-based for at least three-way inner joins, with a deterministic plan for equal costs and a setting to disable it.
- **FR-CH-032**: A plan cache MAY exist, keyed by normalized SQL plus catalog/schema version; a stale entry MUST be invalidated on DDL, and a cache hit MUST produce the same plan semantics as a miss.
- **FR-CH-033**: `EXPLAIN PLAN` and the query profile MUST be generated from the executed physical plan and its real counters.
- **FR-CH-034**: A distributed query MUST be split into a coordinator fragment and shard fragments in the same IR, serializable for `crates/internode`.
- **FR-CH-035**: Cancellation MUST propagate through every plan node, spill, network read, and background task; a cancelled query MUST release admission, memory, and file handles.
- **FR-CH-036**: Admission MUST occur before the first byte of work, with estimated memory, concurrency, and scan size derived from the plan and catalog statistics.
- **FR-CH-037**: The planner MUST NOT be bypassed by `system.*` queries, dictionary reads, view expansion, or UI actions; each is a plan.
- **FR-CH-038**: Plan serialization for internode transfer MUST be versioned; a version mismatch between nodes MUST be a named error, never a misinterpreted plan.
- **FR-CH-039**: Plan and expression nodes MUST be pure data (no live handles) so they can be logged, explained, cached, and shipped.
- **FR-CH-040**: Legacy dialect classification MAY remain for `017`–`024` compatibility, but no ClickHouse statement may be classified, parsed, or executed by string heuristics.

### Functional Requirements — types, domains, and conversions

- **FR-CH-041**: `crates/types` MUST gain additive scalar domains for `Int8`, `Int16`, `Int32`, `Int64`, `Int128`, `Int256`, `UInt8`, `UInt16`, `UInt32`, `UInt64`, `UInt128`, `UInt256`, `Float32`, `Float64`, `Decimal32/64/128/256`, `FixedString(N)`, `Date`, `Date32`, `DateTime`, `DateTime64(p)`, `Enum8`, `Enum16`, `IPv4`, `IPv6`, and the documented geo types, without changing existing `ValueDomain` semantics.
- **FR-CH-042**: `Decimal(P,S)` MUST enforce precision and scale on write, arithmetic, `CAST`, and format output; overflow MUST be a named error, never a silent truncation or wrap.
- **FR-CH-043**: Date/time types MUST store a UTC instant plus declared timezone metadata where applicable; an unknown timezone MUST be refused at DDL, and format output MUST honour the declared zone.
- **FR-CH-044**: `Enum8`/`Enum16` MUST preserve declared name/value pairs through write, read, `ALTER`, and format output; an unknown name or value MUST be refused.
- **FR-CH-045**: `FixedString(N)` MUST enforce and preserve fixed width, padding rules, and byte semantics distinct from `String`.
- **FR-CH-046**: `Bool`, `UUID`, `IPv4`, `IPv6`, and geo values MUST have canonical text, binary, and comparison representations consistent across SQL, Native, RowBinary, and JSON formats.
- **FR-CH-047**: `Nullable(T)` MUST be a null-bitmap wrapper over `T`'s domain carried through every part block, merge, mutation, join, aggregate, and format, with documented default/null semantics.
- **FR-CH-048**: `LowCardinality(T)` MUST be represented as column metadata plus dictionary encoding, with a declared cardinality bound; exceeding the bound MUST follow a documented promotion-or-refusal rule and MUST NOT corrupt existing parts.
- **FR-CH-049**: `Array(T)` MUST support nesting, empty arrays, `NULL` arrays under `Nullable`, and the documented array functions; reading a subcolumn of an array MUST be consistent.
- **FR-CH-050**: `Tuple(T1, ...)` MUST support named and unnamed elements, element access, and stable binary layout in ordering formats.
- **FR-CH-051**: `Map(K,V)` MUST preserve key uniqueness semantics, support documented map functions, and define ordering/equality behaviour.
- **FR-CH-052**: `Nested(...)` MUST be represented as the documented array-of-structs equivalent, with `ARRAY JOIN` behaviour consistent with that representation.
- **FR-CH-053**: `JSON`, `Variant`, and `Dynamic` MUST be supported in a bounded form with a table-level maximum path/type count and depth, declared in `system.tables`/`system.settings`; exceeding the bound MUST spill to a documented fallback subcolumn or refuse the write.
- **FR-CH-054**: `AggregateFunction(...)` and `SimpleAggregateFunction(...)` state types MUST be storable, mergeable, and readable by the matching aggregate functions; a state type used with the wrong function MUST be refused.
- **FR-CH-055**: Type parsing MUST be shared by DDL, `CAST`, `ARRAY JOIN`, format headers, and native type names, so `Nullable(LowCardinality(String))` means the same thing everywhere.
- **FR-CH-056**: Implicit conversion rules MUST be documented and implemented for comparison, arithmetic, `UNION`, `IN`, and function arguments; a lossy implicit conversion MUST be refused where ClickHouse refuses it.
- **FR-CH-057**: `CAST` MUST support the documented `CAST(x AS T)`, `x::T`, `toTypeName`, and `accurateCast` forms, with the same overflow and parsing errors as the wire contract.
- **FR-CH-058**: Type names reported in result metadata and `system.columns` MUST match ClickHouse's spelling exactly, including parameterisation.
- **FR-CH-059**: Binary serialization of every type in Native and RowBinary MUST be documented and round-trip tested, including null maps, low-cardinality dictionaries, and nested structures.
- **FR-CH-060**: Default values MUST be defined per type and used consistently by `INSERT` omission, `ALTER ADD COLUMN`, mutation, and merge.
- **FR-CH-061**: Type introspection MUST expose type name, default kind/expression, compression codec, `LowCardinality`/`Nullable` flags, and subcolumn structure through `system.columns`.
- **FR-CH-062**: `ALTER ... MODIFY COLUMN` MUST follow explicit compatible-conversion rules; an incompatible conversion on non-empty data MUST require a documented rewrite path or be refused by name.

### Functional Requirements — columnar storage, parts, merges, mutations, indexes

- **FR-CH-063**: A new `crates/columnar` MUST implement the generic part/granule/sparse-index/merge-scheduling model as a product-level primitive. It MUST NOT contain SQL parsing, protocol handling, or a second engine binary.
- **FR-CH-064**: A part MUST be immutable once published. Any change creates a new part; in-place edits are forbidden.
- **FR-CH-065**: A part MUST be composed of granules, and a granule MUST be addressed by a mark (offset, compressed size, uncompressed size) recorded in the part footer.
- **FR-CH-066**: Each granule MUST store one block per column chunk with its own encoding id and codec id, reusing `crates/codec`; the existing four-column `SSB1` payload from `crates/timeseries` MUST NOT be reused.
- **FR-CH-067**: Every column chunk MUST carry per-granule min/max (or type-appropriate summary) metadata for pruning, correctly handling `Nullable`, `NaN`, and non-orderable types.
- **FR-CH-068**: The sparse primary index MUST map primary-key tuples to granules and MUST be usable for range and point pruning without reading data blocks.
- **FR-CH-069**: Part identity and naming MUST be deterministic and collision-free, and MUST NOT embed data values that change on rewrite.
- **FR-CH-070**: Publishing a part MUST be an atomic manifest swap under `013` durability; a reader sees the old manifest or the new one, never a mixture.
- **FR-CH-071**: Inserts MUST be written to the `013` WAL before becoming visible, and WAL truncation MUST only occur behind a durable part that covers the record.
- **FR-CH-072**: A client acknowledgement for an insert MUST NOT be emitted before the durable contract for the table's durability setting is met; an in-memory buffer write alone is never an ack.
- **FR-CH-073**: The write buffer MUST be bounded, accounted, and flushed by size and age; a full buffer MUST apply backpressure, not silently drop or grow without limit.
- **FR-CH-074**: `INSERT` batching MUST preserve per-block atomicity and ordering, and a failed block MUST not leave a partially visible block.
- **FR-CH-075**: Merge scheduling MUST be durable, restart-safe, and admission-controlled; a merge MUST be identifiable and cancellable without corrupting inputs.
- **FR-CH-076**: The merge policy MUST implement the documented level/part-count policy, expose its state, and avoid unbounded write amplification.
- **FR-CH-077**: Plain `MergeTree` merge MUST preserve all rows and order by the sorting key; it MUST NOT deduplicate.
- **FR-CH-078**: `ReplacingMergeTree` merge MUST deduplicate by sorting key with optional version column, keeping the highest version and documenting tie behaviour.
- **FR-CH-079**: `SummingMergeTree` MUST sum declared columns, `AggregatingMergeTree` MUST merge aggregate states, `CollapsingMergeTree` MUST apply sign semantics, and `VersionedCollapsingMergeTree` MUST apply version+sign semantics, all with documented non-summed-column behaviour.
- **FR-CH-080**: Mutations MUST be durable, resumable, idempotent for the declared expression set, and visible in `system.mutations` with real progress and failure reasons.
- **FR-CH-081**: A mutation MUST NOT double-apply a non-idempotent expression after a crash; the mechanism (command identity plus part-level completion record) MUST be documented.
- **FR-CH-082**: TTL MUST support delete, recompress, and move-to-volume/disk actions where documented; expiry MUST be evaluated against the declared time column and timezone.
- **FR-CH-083**: Data-skipping indexes (`minmax`, `set`, `bloom_filter`, `tokenbf_v1`, `ngrambf_v1`) MUST be stored as real part metadata and consulted by the read path; `CREATE INDEX` MUST refuse any index type the read path does not consult.
- **FR-CH-084**: Projections MUST be stored as real part data and selected by the optimizer when beneficial; a projection that is not consulted MUST be refused at creation rather than accepted and ignored.
- **FR-CH-085**: Partition operations (`DETACH`, `ATTACH`, `DROP`, `MOVE`, `REPLACE`, `FETCH`) MUST be atomic at the catalog level and must not expose a detached part to queries.
- **FR-CH-086**: Part transfer between nodes MUST use the part's own framing, verify checksums and encryption, and reject a truncated or mismatched part.
- **FR-CH-087**: Every part MUST carry a checksum over its footer and block CRCs; a mismatch MUST quarantine the part and report it in `system.parts`, never serve corrupt data.
- **FR-CH-088**: Per-column compression codecs (`NONE`, `LZ4`, `ZSTD`, `Snappy`) MUST be selectable in DDL, recorded per block, and honoured on read after a codec change.
- **FR-CH-089**: Encryption at rest MUST use the existing container AEAD seam (`crates/timeseries` cipher pattern) with associated data binding part identity; a wrong key MUST fail closed.
- **FR-CH-090**: Orphan part files, aborted merge outputs, and detached parts MUST be garbage-collected under a documented policy that never deletes a part referenced by the live manifest or an in-flight reader.

### Functional Requirements — table engines

- **FR-CH-091**: `MergeTree` MUST be the full-featured analytical engine: `ORDER BY`, `PARTITION BY`, `PRIMARY KEY`, `SAMPLE BY`, `TTL`, `SETTINGS`, sparse index, granules, skipping indexes, projections, and background merges.
- **FR-CH-092**: `ReplacingMergeTree` MUST support the optional version and `is_deleted` columns and the documented `FINAL`/merge semantics.
- **FR-CH-093**: `SummingMergeTree` and `AggregatingMergeTree` MUST support declared column lists and aggregate-state columns whose merge is performed by the matching functions.
- **FR-CH-094**: `CollapsingMergeTree` and `VersionedCollapsingMergeTree` MUST implement sign/version collapse with documented behaviour for unbalanced rows.
- **FR-CH-095**: `GraphiteMergeTree` MUST implement the documented rollup configuration semantics on the `021` time-series-shaped data path; its config validation MUST be real, and an invalid pattern MUST be refused.
- **FR-CH-096**: `Log`, `TinyLog`, and `StripeLog` MUST be implemented as documented simple engines with their concurrency and index limitations stated; they MUST NOT be aliases of `MergeTree`.
- **FR-CH-097**: `Memory` MUST keep data in an accounted, bounded in-process structure with documented loss on restart.
- **FR-CH-098**: `Null` MUST accept writes and return no rows, and MUST NOT pretend to persist.
- **FR-CH-099**: `Set` MUST enforce the documented uniqueness and return the documented result shape for `IN`.
- **FR-CH-100**: `Join` MUST implement the documented join-table behaviour and allowed join algorithms; an unsupported join type MUST be refused.
- **FR-CH-101**: `Distributed` MUST map to the product `distributed` composition and satisfy FR-CH-125–138; its cluster argument MUST resolve through the control plane.
- **FR-CH-102**: `View` and `MaterializedView` MUST be ordinary catalog objects executing through the shared planner per FR-CH-155–166.
- **FR-CH-103**: `Buffer` MUST implement documented bounded buffering with flush-to-target semantics, and MUST NOT acknowledge durability it does not have.
- **FR-CH-104**: `ReplicatedMergeTree` and its family variants MUST be accepted syntactically and mapped to product-native replication per FR-CH-139–154; the Keeper path and replica name arguments MUST be validated, not ignored.
- **FR-CH-105**: Engine parameters, `SETTINGS`, and engine-specific clauses MUST be validated at DDL; an unknown setting MUST be refused by name.
- **FR-CH-106**: `File`, `URL`, `S3`, `HDFS`, `JDBC`, `MySQL`, `PostgreSQL`, `SQLite`, `ODBC`, and every table-function/engine that reaches outside the product MUST be refused by name with `48 NOT_IMPLEMENTED`, with no attempt to open the target.

### Functional Requirements — query execution

- **FR-CH-107**: Hash aggregation MUST be the baseline, with correct handling of high-cardinality groups, `Nullable` keys, and composite keys.
- **FR-CH-108**: Parallel aggregation MUST partition work across worker threads while preserving deterministic result order where the query declares one.
- **FR-CH-109**: Two-stage and distributed aggregation MUST merge partial states correctly, including `AVG`, `uniq*`, quantile, and `AggregateFunction` states.
- **FR-CH-110**: External aggregation MUST spill to disk under the memory limit and continue correctly; a spill file MUST be cleaned up on success, error, and cancellation.
- **FR-CH-111**: External sort MUST spill runs, merge them, and honour `LIMIT` with top-N behaviour where possible.
- **FR-CH-112**: Join execution MUST implement at least hash join and partial merge join, choose by table size/order, and support `GLOBAL` join semantics across shards.
- **FR-CH-113**: Predicate pushdown MUST push filters to scans and across joins where semantically safe; an unsafe pushdown (e.g. outer join null-extension) MUST be prevented.
- **FR-CH-114**: Partition pruning MUST use the partition key expression and part metadata, and MUST be visible in the query profile.
- **FR-CH-115**: Primary-key/granule and data-skipping index pruning MUST be applied per part and reported in read counters.
- **FR-CH-116**: Constant folding MUST be type-correct and MUST NOT fold expressions with side effects or non-deterministic functions.
- **FR-CH-117**: `LIMIT` MUST allow early termination where the plan permits, and `LIMIT WITH TIES`/`OFFSET` MUST be correct.
- **FR-CH-118**: `SAMPLE BY` MUST use the declared sampling expression and produce a statistically valid, documented sample.
- **FR-CH-119**: `FINAL` MUST apply the engine's final-state semantics correctly for `Replacing`/`Collapsing`/`VersionedCollapsing` without materialising the whole table when avoidable.
- **FR-CH-120**: `PREWHERE` MUST be executed before `WHERE` with correct interaction with aliases, `ARRAY JOIN`, and mutations.
- **FR-CH-121**: `ARRAY JOIN` MUST support the documented forms and preserve row multiplicity and alias scope.
- **FR-CH-122**: Window execution MUST support partitioning, ordering, frames, and the documented functions with bounded memory or documented spill.
- **FR-CH-123**: Scalar and `IN` subqueries MUST execute with correct null/empty semantics and must be decorrelated or explicitly executed per the plan.
- **FR-CH-124**: Result column names, types, and ordering MUST match the documented contract, including alias propagation and `SELECT *` expansion order.

### Functional Requirements — distributed execution

- **FR-CH-125**: A distributed query MUST be planned as a coordinator fragment plus per-shard fragments in the one IR, with the shard set resolved from `crates/controlplane`.
- **FR-CH-126**: Remote reads MUST use `crates/internode` with authentication/authorization context propagated; a shard MUST enforce the same tenant and grants as the coordinator.
- **FR-CH-127**: Remote inserts MUST be acknowledged per the configured insert quorum and MUST NOT report success before the declared durability contract is met.
- **FR-CH-128**: Partial results MUST be merged with correct aggregate-state merging, ordering, limit, and type unification; a schema mismatch MUST be a named error.
- **FR-CH-129**: Cancellation MUST propagate to every shard and release remote resources; a cancelled coordinator MUST not leave shards executing.
- **FR-CH-130**: Retries MUST be idempotent for replicated inserts and MUST NOT double-execute a non-idempotent statement; a retry policy MUST be documented per statement class.
- **FR-CH-131**: Partial-shard failure MUST either fail the whole statement with a named error listing failed shards, or return an explicitly marked partial result with a warning; a silent truncation is a defect.
- **FR-CH-132**: Shard result schema, column count, and type mismatches MUST be detected before merging and refused.
- **FR-CH-133**: `Distributed` sharding-key routing MUST send a row to the documented shard and MUST NOT broadcast an insert unless the engine semantics require it.
- **FR-CH-134**: Cluster topology, shard weights, replica sets, and health MUST come from the control plane and be visible in `system.clusters`.
- **FR-CH-135**: `ON CLUSTER` DDL MUST be coordinated by the control plane, applied idempotently, and reported per shard.
- **FR-CH-136**: `system.distributed_ddl_queue` MUST show real per-shard DDL status, errors, and retries.
- **FR-CH-137**: Inter-shard transfer MUST apply backpressure and admission so one slow shard cannot exhaust the coordinator's memory.
- **FR-CH-138**: Distributed work MUST be admitted and accounted once per participating node without double counting in billing.

### Functional Requirements — replication and cluster state

- **FR-CH-139**: Replicated table semantics MUST use `crates/controlplane` + `crates/replication` + `crates/internode` + the existing quorum path; no parallel consensus algorithm may be introduced.
- **FR-CH-140**: No Keeper, ZooKeeper, or ClickHouse-native replication protocol may be implemented, embedded, or contacted. `system.zookeeper` MUST be refused by name.
- **FR-CH-141**: Replica discovery and membership MUST use the product membership (`04`/`11`); a replica not in the membership MUST NOT receive replication traffic.
- **FR-CH-142**: Part replication MUST transfer immutable parts with checksum/integrity verification and MUST be resumable after a partial transfer.
- **FR-CH-143**: A durable replication queue MUST record pending part/DDL work, survive restart, and expose real entries in `system.replication_queue`.
- **FR-CH-144**: Replica lag MUST be measured and exposed; a replica MUST report its lag rather than claiming to be current.
- **FR-CH-145**: A returning or new replica MUST catch up from durable parts/metadata and MUST NOT serve as current until caught up for the requested consistency.
- **FR-CH-146**: Replicated inserts MUST carry a deduplication identity so a client retry after a timeout produces one row; the identity and its retention window MUST be documented.
- **FR-CH-147**: Replicated DDL MUST be ordered, applied idempotently, and visible in `system.distributed_ddl_queue`/replication state.
- **FR-CH-148**: Read consistency levels MUST be explicit (e.g. local, quorum, current-replica) and a read that cannot satisfy the requested level MUST be refused, not silently downgraded.
- **FR-CH-149**: Replica health (online, lagging, read-only, failed) MUST be real state derived from heartbeats and queue progress, exposed in `system.replicas`.
- **FR-CH-150**: Failover/promotion of a replica MUST follow the product's membership/consensus path, and a split-brain condition MUST be prevented or surfaced, never resolved by last-writer-wins on parts.
- **FR-CH-151**: Concurrent replicated writes to the same key MUST follow the engine's documented version/dedup rule; the conflict resolution MUST be deterministic and tested.
- **FR-CH-152**: Part transfer integrity MUST bind the part identity, checksum, and table identity so a part for another table/partition is rejected.
- **FR-CH-153**: Replication traffic, queue depth, retries, and failures MUST be admitted/accounted and visible in `08` metrics.
- **FR-CH-154**: `ReplicatedMergeTree(path, replica)` arguments MUST be validated: the path maps to a product replication group, a conflicting path is refused with `36 BAD_ARGUMENTS`, and the replica name maps to a membership identity or is refused.

### Functional Requirements — views and dictionaries

- **FR-CH-155**: A normal `VIEW` MUST store its query in the catalog and expand through the planner with the definer/invoker security model declared and enforced.
- **FR-CH-156**: A `MATERIALIZED VIEW` insert trigger MUST run through the shared planner and durability path, and a failed trigger MUST fail the source insert atomically.
- **FR-CH-157**: A refreshable materialized view MUST run on a durable schedule with admission, accounting, and visible status; overlapping refreshes MUST be prevented.
- **FR-CH-158**: Materialized-view target writes MUST be idempotent per source block/refresh so a retry does not duplicate rows.
- **FR-CH-159**: `DICTIONARY` MUST be a catalog object with declared source, layout, key, attributes, lifetime, and invalidate behaviour.
- **FR-CH-160**: Dictionary sources MUST be limited to product-internal tables/queries and explicitly supported external sources; `File`/`URL`/JDBC-style sources are refused by name unless a product-native connector exists.
- **FR-CH-161**: Dictionary layouts (`flat`, `hashed`, `cache`, `direct`, `range_hashed`, `complex_key_*`) MUST be implemented or refused by name; a layout must not be accepted and then behave like another.
- **FR-CH-162**: `dictGet`, `dictHas`, and the documented dictionary functions MUST return real data with correct default-value and hierarchy semantics.
- **FR-CH-163**: Dictionary refresh MUST be durable/atomic, report last-success and last-error in `system.dictionaries`, and MUST NOT serve stale data as fresh when the source is failing.
- **FR-CH-164**: Dictionary access MUST be authorized per dictionary and tenant; a user without the grant receives `497 ACCESS_DENIED`.
- **FR-CH-165**: View and dictionary lifecycle (`CREATE`/`ALTER`/`DROP`/`RENAME`) MUST use the common catalog and durability path, with dependencies handled or refused by name.
- **FR-CH-166**: No view or dictionary may create a side-channel executor, a second cache hierarchy, or an unaccounted background thread pool.

### Functional Requirements — functions

- **FR-CH-167**: The documented aggregate function family MUST exist, including `count`, `sum`, `avg`, `min`, `max`, `any`, `anyLast`, `uniq`, `uniqExact`, `groupArray`, `groupUniqArray`, `argMin`/`argMax`, `sumIf`/`countIf`, and the `-If`/`-Array`/`-State`/`-Merge` combinators.
- **FR-CH-168**: Quantile and statistical functions (`quantile*`, `median*`, `stddev*`, `var*`, `covar*`, `corr`) MUST implement the documented algorithms and produce mergeable states.
- **FR-CH-169**: Array functions MUST include the documented construction, search, transform, sort, and aggregation helpers, with correct empty/null behaviour.
- **FR-CH-170**: String functions MUST include search, replace, split, concat, case, trim, encoding, and regex functions, with documented UTF-8 semantics.
- **FR-CH-171**: Date/time functions MUST include extraction, truncation, interval arithmetic, formatting/parsing, and timezone-aware conversion.
- **FR-CH-172**: JSON functions MUST operate on the bounded JSON representation and MUST refuse a path beyond the declared bound rather than guessing.
- **FR-CH-173**: Math functions MUST include the documented rounding, power, log, trig, and special-value behaviour.
- **FR-CH-174**: Conditional functions (`if`, `multiIf`, `nullIf`, `assumeNotNull`, `coalesce`) MUST be type-correct and lazy where documented.
- **FR-CH-175**: Encoding/hash functions (base64, hex, `cityHash64`, `sipHash`, `MD5`, `SHA*`, `xxHash*`) MUST produce documented byte results.
- **FR-CH-176**: Bitwise functions and operators MUST preserve integer width/sign and refuse invalid shifts/widths by name.
- **FR-CH-177**: IP functions (`IPv4*`, `IPv6*`, `toIPv4`, `toIPv6`, CIDR helpers) MUST use canonical representations.
- **FR-CH-178**: Geo functions MUST use the declared geo types and documented coordinate/geometry semantics; unsupported geometry operations MUST be refused by name.
- **FR-CH-179**: Window functions MUST implement the documented set with correct frame and peer semantics.
- **FR-CH-180**: Table functions MUST be limited to the product-native, safe subset (`numbers`, `numbers_mt`, `values`, `generateRandom` under limits, and product-internal table readers); every external table function is refused per FR-CH-106.
- **FR-CH-181**: Dictionary functions MUST be backed by real dictionaries per FR-CH-162.
- **FR-CH-182**: Information functions (`version`, `currentDatabase`, `currentUser`, `hostName`, `uptime`, `now`, `today`, `timezone`) MUST return real process/tenant values, never constants that hide the truth.
- **FR-CH-183**: An unknown function MUST be refused with the ClickHouse `UNKNOWN_FUNCTION` code and the function name; it MUST NOT be silently treated as a column or a string.

### Functional Requirements — formats

- **FR-CH-184**: `Native` format MUST encode blocks, column types, names, and null maps per the documented protocol and round-trip all supported types.
- **FR-CH-185**: `RowBinary`, `RowBinaryWithNames`, and `RowBinaryWithNamesAndTypes` MUST round-trip all supported types with documented null and composite encoding.
- **FR-CH-186**: `CSV`/`CSVWithNames`/`CSVWithNamesAndTypes` and `TSV`/`TSVWithNames`/`TSVWithNamesAndTypes` MUST implement documented escaping, quoting, null representation, and header rules.
- **FR-CH-187**: `JSON`, `JSONCompact`, `JSONEachRow`, `JSONCompactEachRow`, `JSONStrings`, and the `WithNames`/`WithTypes` variants MUST be valid JSON with documented number/date/binary representations.
- **FR-CH-188**: `XML` MUST be produced/parsed per the documented schema, or refused by name if the build does not implement it.
- **FR-CH-189**: `Parquet`, `ORC`, `Arrow`, `Avro`, `Protobuf`, and `MsgPack` MUST be implemented in a bounded, documented subset or refused by name at `FORMAT` time; a partial writer must not emit a corrupt file.
- **FR-CH-190**: Streaming output MUST apply backpressure and MUST NOT buffer an unbounded result in memory.
- **FR-CH-191**: Cancellation and client disconnect MUST stop format production promptly and clean up partial output.
- **FR-CH-192**: `FORMAT` selection, `FORMAT Null`, and `INTO OUTFILE` semantics MUST be explicit; `INTO OUTFILE` is refused per FR-CH-106.
- **FR-CH-193**: Input formats for `INSERT` MUST parse incrementally with per-block errors that identify row and column, and a malformed row MUST not silently become a default value.
- **FR-CH-194**: An unknown or unimplemented format MUST be refused with `48 NOT_IMPLEMENTED` naming the format before any row is emitted.
- **FR-CH-195**: Escaping, quoting, and type formatting MUST be covered by compatibility tests against documented examples for every implemented format.

### Functional Requirements — protocols

- **FR-CH-196**: The existing `clickhouse` native handler MUST be extended to carry real query execution, progress, profile events, totals/extremes where documented, and exception packets.
- **FR-CH-197**: The `clickhouse-http` handler MUST support the documented query parameters, `FORMAT`, compression, sessions, and streaming response.
- **FR-CH-198**: `LZ4` and `ZSTD` compression MUST be negotiated and implemented per protocol, with an honest refusal for any other codec.
- **FR-CH-199**: Authentication and TLS MUST use the product's existing auth and TLS path; a ClickHouse-specific shadow auth store MUST NOT be created.
- **FR-CH-200**: Streaming MUST interoperate with format backpressure and cancellation (FR-CH-190/191).
- **FR-CH-201**: Prepared/parameterized statements MUST bind values safely and MUST NOT concatenate client values into SQL.
- **FR-CH-202**: Progress and profile packets MUST report real counters consistent with `system.query_log` and `EXPLAIN`/profile output.
- **FR-CH-203**: Session settings, `SET`, and per-query settings MUST survive the protocol round-trip and be reflected in `system.settings`/`system.query_log`.
- **FR-CH-204**: Every server-side failure MUST be encoded as the ClickHouse exception packet with code, name, message, and stack/position where documented; a transport close without an exception is a defect for an application error.
- **FR-CH-205**: Protocol conformance MUST be tested with hand-encoded packets and, where available, a real client; the absence of a live client in CI MUST be stated.

### Functional Requirements — `system.*` surface

- **FR-CH-206**: `system.databases`, `system.tables`, and `system.columns` MUST report live catalog state including engine, keys, settings, comments, and column types/defaults/codecs.
- **FR-CH-207**: `system.parts` and `system.parts_columns` MUST report real part identity, partition, rows, bytes, marks, level, state, min/max, and per-column compression/encoding.
- **FR-CH-208**: `system.merges` MUST report active merges with real parts, progress, elapsed time, and memory, and MUST remove a row when the merge ends.
- **FR-CH-209**: `system.mutations` MUST report real command, target table, parts-to-do, `is_done`, failure reason, and timestamps.
- **FR-CH-210**: `system.replicas` and `system.replication_queue` MUST report real replica identity, health, lag, queue entries, retries, and errors.
- **FR-CH-211**: `system.distributed_ddl_queue` MUST report real per-shard DDL status and errors.
- **FR-CH-212**: `system.processes` MUST report running queries with real user, tenant, elapsed time, memory, and cancellation state.
- **FR-CH-213**: `system.query_log` MUST be a real bounded log with declared retention, columns matching the documented core fields, and documented restart loss if in-memory.
- **FR-CH-214**: `system.part_log` MUST be a real bounded log of part creation/merge/mutation events with declared retention.
- **FR-CH-215**: `system.metrics`, `system.events`, and `system.asynchronous_metrics` MUST expose real counters/gauges from `crates/observability`, never static placeholders.
- **FR-CH-216**: `system.settings` MUST expose real setting names, values, defaults, and descriptions for implemented settings.
- **FR-CH-217**: `system.clusters` MUST expose real cluster/shard/replica topology from the control plane.
- **FR-CH-218**: `system.dictionaries` MUST expose real dictionary status, last success/error, and element counts.
- **FR-CH-219**: `system.functions` MUST expose the functions the build actually implements, with names and basic metadata; an implemented function absent from this table is a defect.
- **FR-CH-220**: `system.data_skipping_indices` MUST expose real index metadata per table/part.
- **FR-CH-221**: `system.zookeeper` MUST be refused by name; any `system.*` table with no real backing state MUST NOT be exposed, and a fabricated row is a defect.

### Functional Requirements — admin UI

- **FR-CH-222**: The admin UI MUST provide database, table, and schema/column inspection with real metadata and type details.
- **FR-CH-223**: The SQL editor MUST provide syntax highlighting, schema-aware completion, and real execution against the same handler/auth path as clients.
- **FR-CH-224**: Query history, plan, and profile views MUST show real recorded data for the current user/tenant, subject to `14` authorization.
- **FR-CH-225**: The data browser MUST support paging, filtering, sorting, and column selection through real SQL, with bounded page sizes.
- **FR-CH-226**: The data browser MUST support insert and export using supported formats and the same admission/accounting path.
- **FR-CH-227**: Parts, partitions, and indexes MUST be inspectable with real state and safe actions (`DETACH`/`ATTACH`/`DROP` where authorized).
- **FR-CH-228**: Views and dictionaries MUST be inspectable and manageable through the UI.
- **FR-CH-229**: Cluster topology, shards, replicas, and replication health/status MUST be visible with live state.
- **FR-CH-230**: Merges, mutations, and resource usage MUST be visible with live state and cancellation where authorized.
- **FR-CH-231**: System tables and settings MUST be browsable, read-only where appropriate, and filtered by tenant.
- **FR-CH-232**: Permissions/grants MUST be visible to authorized administrators.
- **FR-CH-233**: Every UI surface MUST use the existing `admin-ui` routing, auth, and lifecycle; a panel with no real backend MUST be absent, never a placeholder or fabricated data.

### Functional Requirements — isolation, authorization, admission, accounting

- **FR-CH-234**: Every ClickHouse database, table, view, dictionary, part, and log entry MUST be scoped to a tenant namespace; a cross-tenant name MUST resolve to nothing or `497`, never to another tenant's object.
- **FR-CH-235**: `SELECT`/`INSERT`/`ALTER`/`DROP`/`CREATE`/`dictGet`/`system.*`/`ON CLUSTER` MUST enforce `14` RBAC at the object and column level where declared.
- **FR-CH-236**: Row policies and column masks, if exposed, MUST be enforced by the planner/executor, not by the UI or format layer.
- **FR-CH-237**: Authorization context MUST propagate to every shard and replica; a shard MUST NOT execute with broader privilege than the coordinator.
- **FR-CH-238**: Foreground queries, merges, mutations, index/projection builds, dictionary refreshes, view refreshes, cache fills, and inter-node transfers MUST be admitted through `05`/`07`.
- **FR-CH-239**: Background work MUST be admitted and MUST NOT starve foreground work or bypass concurrency/memory limits.
- **FR-CH-240**: Tenant quotas (memory, concurrency, scan bytes, spill, network) MUST be enforced with the ClickHouse code for the violated limit.
- **FR-CH-241**: Every admitted unit MUST be accounted for billing/usage through `07`/`08`, including partial work cancelled by the client.
- **FR-CH-242**: Memory limits MUST account for buffers, hash tables, sort runs, caches, and format buffers; exceeding the limit MUST spill or fail with `241`.
- **FR-CH-243**: Concurrency limits MUST refuse with `202` and MUST release slots on completion, error, cancel, and panic.
- **FR-CH-244**: A quota/cancel event MUST stop work promptly and MUST NOT leave durable half-state.
- **FR-CH-245**: No SQL surface may read/write a product-internal file, socket, secret, or metadata path; the escape list in FR-CH-106 is exhaustive and enforced at parse/plan time.
- **FR-CH-246**: Secrets (credentials, keys, tokens) MUST NOT appear in `system.*`, logs, query text, plans, or error messages.
- **FR-CH-247**: Security-relevant events (DDL, grant changes, refusals, dictionary access) MUST be auditable through the product's audit path.

### Functional Requirements — lifecycle, observability, and operability

- **FR-CH-248**: Create/alter/drop/rename/move/replicate/recover of databases, tables, views, dictionaries, and parts MUST use the common catalog (`03`/`06`) and durability (`13`) path; no side-door persistence file may exist.
- **FR-CH-249**: `RENAME`/`MOVE`/`EXCHANGE` MUST be atomic with respect to in-flight merges, mutations, and readers, and MUST NOT leave a part under the old identity after acknowledgement.
- **FR-CH-250**: Backup/restore of analytical objects MUST use the product backup mechanism or a documented part-level export; a backup that cannot be restored MUST be reported as failed.
- **FR-CH-251**: Metrics, logs, and traces for analytical operations MUST flow through `crates/observability` with query/table/tenant dimensions and bounded cardinality.
- **FR-CH-252**: Configuration MUST be validated at startup and per statement, with unknown settings refused and documented defaults.
- **FR-CH-253**: On-disk part/manifest format MUST carry a version; an incompatible version MUST refuse to open the table with a named error, never silently misread.
- **FR-CH-254**: Health/readiness MUST reflect storage, replication, and background-work state; a node in a degraded state MUST say so.
- **FR-CH-255**: Degraded modes (read-only, replication paused, disk low) MUST be explicit and MUST NOT accept writes they cannot honour.
- **FR-CH-256**: All limits (memory, concurrency, part size, granule size, JSON depth, dictionary size, result size) MUST be documented and visible in `system.settings`.
- **FR-CH-257**: The error taxonomy MUST be documented per surface and mapped to ClickHouse codes; an internal panic must become a named internal error, never a hung connection.
- **FR-CH-258**: Operational runbook hooks (drain, cancel all, pause merges, pause replication) MUST exist and be authorized.
- **FR-CH-259**: No shipped path may depend on a mock, a stub returning plausible data, or a feature flag that silently changes results.

### Functional Requirements — refusal honesty

- **FR-CH-260**: Every refusal MUST use the ClickHouse exception packet with a numeric code, symbolic name, message, and the offending identifier.
- **FR-CH-261**: Unknown database/table/column MUST use `60 UNKNOWN_TABLE` / `47 UNKNOWN_IDENTIFIER` (exact code per surface verified in W0) with the name.
- **FR-CH-262**: Syntax errors MUST use `62 SYNTAX_ERROR` with position; semantic/type errors MUST use `53 TYPE_MISMATCH` or the documented code.
- **FR-CH-263**: Unknown or unimplemented functions, engines, formats, codecs, settings, index types, layouts, and statements MUST use `46`/`48`/`36` as appropriate and name the surface.
- **FR-CH-264**: Limit violations MUST use `241`, `159`, `202`, `201`, and `497` per FR-CH-240/242/243 and must include the limit and observed value where documented.
- **FR-CH-265**: A refusal MUST leave no partially created object, no partially written part, no consumed admission slot, and no half-applied mutation.
- **FR-CH-266**: An empty success MUST NOT be returned for an unimplemented query, an unsupported `system.*` table, or an unsupported format.
- **FR-CH-267**: Refusals MUST be tested one per unsupported surface in W0, with the asserted code class and identifier.
- **FR-CH-268**: A refusal MUST NOT reveal another tenant's object existence, schema, or row count.

### Functional Requirements — waves, evidence, and non-regression

- **FR-CH-269**: The program MUST be delivered as waves W0–W7, each with an independent conformance gate; a wave starts only when the previous gate is green on the committed tree.
- **FR-CH-270**: A wave MUST NOT be declared complete because its types compile, its routes exist, or its tables return headers; `COMPLETE` requires the evidence ladder in the status vocabulary.
- **FR-CH-271**: The feature matrix MUST be machine-checkable and MUST use only the allowed statuses; a status without evidence links MUST fail the gate.
- **FR-CH-272**: Each wave's documentation MUST record implemented, partial-with-deviation, unsupported, and not-applicable surfaces.
- **FR-CH-273**: `017`–`024` conformance profiles MUST stay green with `ch-*` off and on.
- **FR-CH-274**: The first binary (`016`) MUST stay green and MUST NOT gain analytical behavior implicitly.
- **FR-CH-275**: The handler-absent fence and the existing regression fences MUST stay green.
- **FR-CH-276**: Differential tests against a real ClickHouse MAY run where available; their absence in CI MUST be stated in the compatibility matrix, not hidden.
- **FR-CH-277**: W7 MUST define and record a reproducible performance method (workload, hardware, query set, metrics); no unmeasured performance claim is permitted.
- **FR-CH-278**: Known limitations MUST be maintained per wave and per surface, not deferred to the end.
- **FR-CH-279**: The compatibility matrix MUST classify every matrix row as implemented, partial-with-deviation, unsupported, or not-applicable, consistent with the status vocabulary.
- **FR-CH-280**: The `015` amendment MUST be applied as an explicit follow-up task; it MUST NOT be claimed as done by this specification.
- **FR-CH-281**: Feature flags (`ch-core` … `ch-complete`) MUST be additive and MUST NOT change the behaviour of existing profiles when off.
- **FR-CH-282**: No wave may introduce a second SQL parser, executor, catalog, durability path, or consensus path.

## Delivery Waves

Each wave is independently verifiable and has a gate that must be green before the next wave starts. A wave gate is a real conformance run on the committed tree, not a checklist.

| Wave | Scope | Gate (profile / filter) | Exit evidence |
| --- | --- | --- | --- |
| **W0 — Foundation and refusal** | `crates/columnar` skeleton with part/granule/manifest types; `chsql` lexer, parser, AST, semantic skeleton; additive `005` IR nodes; Cargo features `ch-*`; ClickHouse error-code table; feature-matrix scaffold; refusal matrix; catalog registration stub behind the flag. No table can store rows yet. | `cargo test -p spacestorage-conformance --features ch-core -- wave0_`; `cargo run -p spacestorage-clickhouse --bin ch-matrix -- --check`; `scripts/check-ch-isolation.sh`; a run matching fewer than four `wave0_` tests is a gate failure. | Every refusal in FR-CH-260–268 returns the asserted code and identifier; parser/AST/lowering unit tests pass; `EXPLAIN` of an unexecutable query refuses; all pre-existing profiles green. |
| **W1 — Single-node columnar write/read** | Immutable parts, granules, per-column min/max, sparse primary index, WAL-backed insert, bounded memtable, merge scheduling and plain `MergeTree` merge; exactly `CREATE TABLE` / `DROP TABLE` / `INSERT VALUES\|SELECT` / `SELECT` with projection, `WHERE`, `ORDER BY`, `LIMIT` on a single table; `CREATE DATABASE`, `DESCRIBE`/`SHOW`/`EXISTS`, `TRUNCATE`, and flush-by-age are W2, not W1; with no aggregation, joins, windows, subqueries, or CTEs; types `UInt8/16/32/64`, `Int8/16/32/64`, `Float64`, `String`, `FixedString`, `Date`, `DateTime` (`Decimal`, `Enum`, IP, timezone-bearing `DateTime`, `DateTime64`, and composites refused by name); Native/RowBinary/CSV/TSV/JSONEachRow read paths; per-block WAL group-commit `fdatasync` before ack; `system.tables`/`columns`/`parts`/`merges` minimal. | `cargo test -p spacestorage-conformance --features ch-core` | Create → insert → read round-trip for the W1 type set; ack-after-durable per-block fault test; merge correctness; part checksum/quarantine; no acknowledged-data loss at every W1 seam. |
| **W2 — SQL breadth and background work** | Full documented statement surface (FR-CH-007–024) **including US1's `GROUP BY`/`HAVING`, window, and `INNER JOIN` acceptance**, optimizer rules, joins, windows, subqueries, `PREWHERE`, `ARRAY JOIN`, `FINAL`, `SAMPLE`, aggregation/sort/spill, mutations, TTL, `EXPLAIN`, query profile. | `cargo test -p spacestorage-conformance --features ch-analytics` | Relational conformance suite; spill under memory limit; mutation idempotency fault test; pruning counters match expected part/granule counts; `EXPLAIN` matches executed plan. |
| **W3 — Types, functions, formats** | Full type inventory (FR-CH-041–062), `LowCardinality`/`Nullable`/composites/bounded JSON, documented function families, all implemented formats, compression codecs per column, type introspection. | `cargo test -p spacestorage-conformance --features ch-types` | Type round-trip matrix across Native/RowBinary/JSON/CSV; overflow/refusal tests; function-family conformance; format escaping tests; bounded JSON fallback/refusal. |
| **W4 — Distributed and replicated** | `Distributed`, shard-aware planning, remote read/insert, result merge, cancellation, retry/dedup, `Replicated*` mapping to product replication, queue/lag/recovery, `ON CLUSTER` DDL, `system.replicas`/`replication_queue`/`distributed_ddl_queue`/`clusters`. | `cargo test -p spacestorage-conformance --features ch-cluster` | Two-node and two-shard harness; one-node-down read/insert semantics; queue drain; dedup after retry; no double accounting; split-brain surfaced; no Keeper contact. |
| **W5 — Views, dictionaries, system surface** | Normal/materialized/refreshable views, dictionaries and `dictGet`, remaining `system.*` tables, `system.query_log`/`part_log`, `system.functions`/`settings`/`data_skipping_indices`, projections and skipping indexes in the read path. | `cargo test -p spacestorage-conformance --features ch-surface` | Trigger/refresh atomicity; dictionary failure honesty; every `system.*` row matches engine state at snapshot; no fabricated table; skipping index/projection actually consulted. |
| **W6 — Admin UI** | Database/table/schema inspection, SQL editor, history/plan/profile, data browse and export, parts/partitions/indexes, views/dictionaries, cluster/replica health, merges/mutations, system tables, permissions, settings — inside `admin-ui`. | `cargo test -p spacestorage-conformance --features ch-ui` | UI API conformance and authz tests; every panel reads real state; no placeholder panel; export uses a supported format and the same admission path. |
| **W7 — Hardening, performance, compatibility** | Fault injection across all seams, encryption-at-rest enablement through the existing `SharedPartCipher` seam with a wrong-key fail-closed test (FR-CH-089), performance method and recorded results, compatibility sweep, known-limitations closure, documentation, `ch-complete`. | `cargo test -p spacestorage-conformance --features ch-complete` | Full gate green; fault matrix green; performance report recorded with workload/hardware/query set; compatibility matrix consistent; `017`–`024` and first binary green. |

Wave rules:

- W0's refusal evidence is a prerequisite for every later wave: a later wave may not add a surface whose unsupported neighbours are not refused.
- A wave gate is run twice: with `ch-*` features for the wave and with the pre-existing profiles only, to prove additivity.
- The feature matrix status advances with the wave that earns it; a W5 row may not be marked `COMPLETE` while W2 is not green.

## Non-Functional Requirements

- **NFR-CH-001 (Durability)**: No acknowledged write, DDL, merge, or mutation may be lost across crash/restart; the `013` contract is the only durability authority.
- **NFR-CH-002 (No worker blocking)**: Fsync, blocking I/O, and CPU-heavy encode/decode that can block a reactor MUST run on the dedicated blocking pool; a Tokio worker MUST NOT be blocked by storage work.
- **NFR-CH-003 (Bounded memory)**: Every buffer, queue, cache, hash table, sort run, format stream, and replication queue MUST have a declared bound and an accounting path.
- **NFR-CH-004 (Cancellation)**: Every long-running operation MUST be cancellable and MUST release resources within a declared deadline.
- **NFR-CH-005 (Concurrency safety)**: Shared catalog/part/manifest state MUST be updated atomically; a reader MUST see a consistent snapshot under concurrent merge/mutation/DDL.
- **NFR-CH-006 (Recovery)**: Every durable state transition MUST have a documented recovery action; an unrecoverable state MUST be detectable and reported, never silent.
- **NFR-CH-007 (Observability)**: Every query, merge, mutation, replication transfer, dictionary refresh, and refusal MUST emit metrics/logs/traces through `08` with bounded cardinality.
- **NFR-CH-008 (Security)**: Tenant isolation, RBAC, and secret hygiene are mandatory at every layer; a single bypass fails the feature.
- **NFR-CH-009 (Compatibility)**: Public SQL, type names, error codes, formats, and protocol packets follow the documented ClickHouse contract for the implemented subset; deviations are recorded in the compatibility matrix.
- **NFR-CH-010 (Testability)**: Every requirement has a test at the rung it claims; fault-injection seams are explicit.
- **NFR-CH-011 (Maintainability)**: One front end, one planner, one executor, one catalog, one durability path, one replication path; duplication is a design defect.
- **NFR-CH-012 (Performance method)**: Performance is measured with a reproducible workload, documented hardware, and recorded results; no unmeasured claim is accepted.
- **NFR-CH-013 (Dependency hygiene)**: New dependencies MUST be justified; a ClickHouse client library may be used only in tests, never to execute production SQL.
- **NFR-CH-014 (Upgrade)**: On-disk formats and plan serialization carry versions; an incompatible upgrade path refuses safely.

## Capability Profile

The feature is gated by additive Cargo features, each mapping to a wave and a conformance profile:

| Feature | Wave | Meaning |
| --- | --- | --- |
| `ch-core` | W0–W1 | Front end, IR, columnar parts, basic MergeTree read/write, refusal honesty |
| `ch-analytics` | W2 | Relational breadth, optimizer, joins/windows, spill, mutations, TTL |
| `ch-types` | W3 | Full type inventory, functions, formats, codecs |
| `ch-cluster` | W4 | Distributed and replicated execution |
| `ch-surface` | W5 | Views, dictionaries, full `system.*` |
| `ch-ui` | W6 | Admin UI surfaces |
| `ch-complete` | W7 | All of the above plus hardening/performance |

Rules:

- Features are additive; `ch-analytics` implies `ch-core`, and so on. `ch-complete` implies every `ch-*` feature and the pre-existing gate.
- With all `ch-*` features off, the crate graph and behaviour of `017`–`024`, the first binary, and the handler-absent fence are unchanged.
- A capability not compiled in MUST refuse by name at the boundary, not be absent in a way that produces a confusing transport error.

## Definition of Implemented

A surface is **implemented** only when all of the following hold:

1. It is parsed by the real front end and lowered into the one IR (or is a real `system.*`/catalog surface with a documented plan).
2. It executes through `crates/query` and, where it touches storage, through `crates/columnar` and `013` durability.
3. It is authorized, admitted, and accounted through `14`/`05`/`07`/`08`.
4. Its unsupported neighbours refuse by name.
5. It has at least a unit test and an integration test; fault-touching surfaces have a fault test.
6. Its matrix row status is accurate and evidence-linked.

A surface is **not implemented** if any of 1–6 is missing, regardless of whether a route, type, or table header exists.

## Key Entities

| Entity | Meaning | Owner |
| --- | --- | --- |
| Database | Tenant-scoped namespace of tables, views, dictionaries | catalog (`03`/`06`) |
| Table | Analytical object with engine, schema, keys, settings, durability contract | catalog + `crates/columnar` |
| Column / TypeDescriptor | Name, type tree, default, codec, `LowCardinality`/`Nullable` flags, subcolumns | `crates/types` + `crates/columnar` |
| Part | Immutable set of granules with footer, checksums, min/max, PK index, state | `crates/columnar` |
| Granule | Row range within a part, addressed by a mark, one block per column chunk | `crates/columnar` |
| Manifest | Durable table-level list of live parts and schema/version metadata | `crates/columnar` + `013` |
| MergeJob | Durable background job combining parts under a policy | `crates/columnar` |
| Mutation | Durable command transforming parts, with idempotency identity | `crates/columnar` |
| SkippingIndex | Per-part index metadata consulted for pruning | `crates/columnar` |
| Projection | Alternative stored column layout selected by the optimizer | `crates/columnar` |
| View | Stored query expanded through the planner | catalog + `crates/query` |
| MaterializedView | View with insert trigger and/or durable refresh schedule | catalog + `crates/query` |
| Dictionary | Key→attribute object with source, layout, lifetime, status | catalog + dictionary store |
| ReplicaState | Identity, health, lag, queue depth, read consistency capability | `crates/replication` |
| ReplicationQueueEntry | Durable pending part/DDL replication work | `crates/replication` |
| ClusterTopology | Clusters, shards, replicas, weights from the control plane | `crates/controlplane` |
| ShardFragment | Serializable per-shard part of a distributed plan | `crates/query` + `crates/internode` |
| QueryLogEntry / PartLogEntry | Bounded real log rows with declared retention | `crates/observability` |
| SettingDescriptor | Name, type, default, range, scope, description | `crates/query`/`crates/types` |
| Refusal | Code, symbolic name, message, offending identifier | front end / executor |

## Success Criteria *(mandatory)*

### Measurable Outcomes

- **SC-CH-001**: With `ch-core`, a scalar-typed `MergeTree` table round-trips `CREATE`/`INSERT`/`SELECT`/`DROP` through the native and HTTP handlers, with every inserted row readable after restart.
- **SC-CH-002**: Every durability seam in W1/W2 has a fault-injection test, and no test loses an acknowledged row or leaves an unreadable part.
- **SC-CH-003**: The relational suite covers `SELECT` projection, `WHERE`, `PREWHERE`, `GROUP BY`, `HAVING`, `ORDER BY`, `LIMIT`/`OFFSET`, `DISTINCT`, window, `INNER`/`LEFT` join, subquery, CTE, `UNION`, `ARRAY JOIN`, `FINAL`, and `SAMPLE`, with expected result sets.
- **SC-CH-004**: The type suite round-trips every implemented type through Native, RowBinary, JSONEachRow, CSV, and TSV, including `Nullable`, `LowCardinality`, and composites.
- **SC-CH-005**: The function suite covers every implemented family and refuses every unknown function with the documented code and name.
- **SC-CH-006**: The format suite covers every implemented format and refuses every unimplemented format by name before emitting a row.
- **SC-CH-007**: The distributed suite runs a two-shard query and a two-replica replicated table, including one-node-down, retry, queue drain, and split-brain/consistency refusal cases.
- **SC-CH-008**: The `system.*` suite asserts that every exposed table reflects live engine state at a known snapshot, and that `system.zookeeper` and every unimplemented table are refused.
- **SC-CH-009**: The UI suite asserts that every panel/API reads real state and enforces `14` auth; no placeholder panel exists.
- **SC-CH-010**: Cross-tenant attempts across every SQL/UI/dictionary/system path return `497` or resolve to nothing, with zero metadata leaks in the test corpus.
- **SC-CH-011**: Every unsupported surface in the refusal matrix returns the named ClickHouse code; zero silent successes and zero empty successes in the corpus.
- **SC-CH-012**: The matrix contains at least 250 rows, every row has a documentation reference and a wave, and every status is from the allowed vocabulary and consistent with the JSON.
- **SC-CH-013**: Every wave gate is green on the committed tree, and every gate is also run with `ch-*` off to prove `017`–`024`, first binary, and regression fences are unchanged.
- **SC-CH-014**: W7 records a reproducible performance report (workload, hardware, query set, metrics), or states explicitly which measurements were not taken.
- **SC-CH-015**: No `[NEEDS CLARIFICATION]` marker exists in this specification, and every recorded decision is in the Clarifications table.

## Assumptions

- The existing product primitives named in the reuse map are functional at the level this feature depends on: `005` planner/IR, `013` WAL/blocking pool, `021` codec block framing, `06` control plane, `11`/`12`/`04` membership/replication/internode, `07`/`08` admission/observability, `14` authz, `018` admin UI, `002` ClickHouse handler, `016` conformance harness.
- The ClickHouse documentation is the compatibility reference for SQL, types, formats, and error codes; where the documentation is ambiguous, the decision is recorded in Clarifications and the compatibility matrix rather than guessed silently.
- A real ClickHouse instance may not be available in CI; differential tests are opportunistic and their absence is stated.
- The product's existing durability and tenancy contracts are sufficient for analytical objects without amending the constitution.
- The operator accepts a staged rollout where early waves expose a smaller surface that refuses the rest by name.

## Dependencies

- `specs/001` runtime/admin, `003` types, `005` query execution, `006` control plane, `007` tenancy, `008` observability, `011` membership, `012` internode/time, `013` durability, `014` authz, `015` compatibility (to be amended by a follow-up task), `016` conformance, `018` admin UI, `021` codec/time-series primitives, `002` ClickHouse handler.
- The `015` amendment is a follow-up implementation task and a dependency for the final compatibility claim, not for W0–W6 development.

## Out of Scope

| Item | Why |
| --- | --- |
| ClickHouse binary, ClickHouse source, or a second daemon | Explicitly forbidden; this is a native product feature |
| ClickHouse on-disk part compatibility / reading a real ClickHouse data directory | Not required by the capability map and would couple the product to a foreign format |
| Keeper, ZooKeeper, ClickHouse-native replication protocol | Forbidden; product replication is the only path |
| A second consensus algorithm or a second catalog | Forbidden by the constitution and this spec |
| `File`/`URL`/`S3`/`HDFS`/`JDBC`/`MySQL`/`PostgreSQL` table functions and engines, `INTO OUTFILE` | Security escape; refused by name |
| Unbounded `JSON`/`Variant`/`Dynamic` schemas | Bounded form only; unbounded dynamic typing is out of scope |
| Cross-engine query federation to external databases | No external connectors in this feature |
| Exact byte-for-byte ClickHouse wire quirks not documented | Documented protocol contract only |
| Performance parity claims with ClickHouse | W7 measures the product; no parity claim is made |
| Multi-process `spacestoraged` orchestration beyond the existing harness | Existing deferred item, not this feature |
| Billing/invoicing export beyond usage accounting | Existing deferred item |

## Feature Matrix Contract

`artifacts/feature-matrix.json` is the machine-readable source of truth; `artifacts/feature-matrix.md` is rendered from the same rows.

Required fields per row:

| Field | Type | Rule |
| --- | --- | --- |
| `id` | string | `CH-<FAMILY>-<NNN>`, unique, stable |
| `family` | string | One of the documented families (SQL, TYPES, ENGINES, STORAGE, EXEC, DIST, REPL, VIEWS, DICTS, FUNCS, FORMATS, PROTO, SYSTEM, UI, SEC, OPS) |
| `feature` | string | The documented ClickHouse feature name |
| `reference` | URL | Official ClickHouse documentation URL |
| `product_mapping` | string | Existing product primitive or `new: <crate/module>` |
| `wave` | `W0`–`W7` | Delivery wave |
| `status` | enum | One of the nine allowed statuses |
| `notes` | string | Scope, deviation, or refusal reason |

Consistency rules: MD and JSON list the same IDs and statuses; no duplicate ID; every row has a reference and a wave; a `COMPLETE` row links evidence; the total is 250–400 rows.

## Open Questions

These are genuine implementation-time questions, not specification gaps; each has a default recorded here so work can proceed.

1. **Granule size default**: 8192 rows is the ClickHouse default and a reasonable starting point, but the product's memory and page profile may favour a different default. Default for W1: 8192, configurable per table, measured in W7.
2. **`LowCardinality` overflow**: promote the column to plain encoding for new parts or refuse the write? Default: promote new parts with a warning recorded in `system.part_log`, never rewrite existing parts in place.
3. **Bounded JSON fallback**: spill unknown paths to a `String` subcolumn or refuse? Default: spill to `__json_overflow` with the declared bound visible, refuse only when the bound is disabled.
4. **Read consistency vocabulary**: the three named levels are `local`, `quorum`, and `current_replica`, exposed as the SQL setting `spacestorage_read_consistency` and mapped to product quorum semantics in `plan.md`. `select_sequential_consistency` is accepted as an alias for `quorum`. A requested level that cannot be satisfied is refused with `159 TIMEOUT_EXCEEDED`; an unknown value is `36 BAD_ARGUMENTS`.
5. **`ReplicatedMergeTree` path mapping**: whether the Keeper-style path is a free-form group selector or a strict table-identity string. Default: strict identity derived from database/table, with the path accepted only if it matches; otherwise `36 BAD_ARGUMENTS`.
6. **Dictionary external sources**: which product-native connectors count as supported in W5. Default: internal tables/queries only; any external source is refused until a connector exists.
7. **Projection selection**: cost model detail and when a projection is preferred. Default: choose when estimated read bytes are lower and the projection covers the required columns; disable via setting.
8. **Live differential CI**: whether a ClickHouse container can be part of a nightly job. Default: no in the merge gate; nightly if infrastructure permits, with results recorded.
