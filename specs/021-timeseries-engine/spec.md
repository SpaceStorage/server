# Feature Specification: Time Series Engine — LSM/MergeTree Storage Model with Prometheus-Compatible Ingestion and Query

**Feature Branch**: `021-timeseries-engine`

**Created**: 2026-11-28

**Status**: Draft

**Input**: Production time-series engine over a real **log-structured-merge (LSM) / MergeTree-style** storage model, exposed through protocol surfaces. SpaceStorage's `003` inventory already names a `timeseries` L3 storage model and a `timeseries_segment` L2 abstraction (ops `append`, `range`, `aggregate_window`, `downsample`, `retention_apply`, `last`) plus canonical payloads, but **nothing is implemented** — a repo-wide grep for `timeseries` in `crates/**` returns zero hits, `lsm_tree`/`memtable`/`sstable` are inert layout names, and `crates/storage/src/compaction.rs`, `ttl.rs`, `checkpoint.rs` are stubs. This feature implements the time-series types over a real **LSM / MergeTree** engine, and exposes them through protocol surfaces: a **mandatory Prometheus** surface (remote write/read + HTTP query API, PromQL) and **forward-compatible** Cassandra CQL and ClickHouse MergeTree SQL surfaces, all mapping onto the same engine and same container. It implements what `003` names and extends the inventory through the `003` extension path (FR-045–FR-049); it does not build a parallel type hierarchy. **Complete-product** feature (like `019-s3-protocol` and `020-vector-engine`), **not** in the first binary (`016`).

## Clarifications

Record of specification decisions encoded during authoring and the 2026-11-29 clarification session (no open `[NEEDS CLARIFICATION]` markers).

| Topic | Decision |
| --- | --- |
| Relationship to `003` | **"Implement what `003` names + extend the inventory."** `Timeseries` (L3), `timeseries_segment` (L2), the `lsm_tree` layout, the `memtable`/`sstable`/`wal`/`append_segment` primitives, and the `timeseries`/`timeseries_segment` canonical payloads stop being inert names and gain real behaviour and operation sets. Every new layout, encoding, data kind, and query operation is registered through the `003` extension path (FR-045–FR-049); no parallel type hierarchy is introduced (constitution, Architectural Contracts). |
| Baseline preservation | Extension MUST NOT alter baseline type descriptors or the baseline type count (`003` FR-046); this feature adds items and parameters, it does not rename or drop `003` inventory names. |
| First binary | **Not** in the first binary. `016` is unchanged; first-binary PostgreSQL/Redis obligations and the Redis dialect of `017` MUST NOT regress. |
| LSM vs MergeTree naming | The `003` `lsm_tree` layout (memtable + WAL + SSTable) is made **real**. A MergeTree-specific layout — partitioned-by-time, `ORDER BY (series, ts)`, per-partition drop — is registered as a **new L0 storage layout `mergetree`** through the extension path, and is the **default layout** for `timeseries`/`timeseries_segment`. Both share the same primitives; the `003` baseline layout name is unchanged and the baseline type count is untouched. |
| Series identity | Series identity = metric name (`__name__`) + label set, canonically ordered and hashed to a **stable 64-bit series id**; the series id is the storage key of every per-series block. Label matchers resolve through a label inverted index, never a full scan. |
| Sample model | A sample = timestamp (UTC epoch **milliseconds**) + value. The value field is **f64 by default**; optional typed value fields (int/integer, bool, string, native histogram) are schema-declared per the `003` value-domain rules and carried as additional value columns. |
| Container shape | A `timeseries` container mirrors the `l3-timeseries.def` fixture: ts field + value field(s), `key` = `partition_clustering` (partition by label subset, clustering by ts ascending), `hybrid.window` (default `7d`), per-field encodings, compression, time partition interval (default `1d`), and retention (default `30d`). The ts and value fields are `ContainerSchema` fields; the key, window, encodings, compression, interval, retention, and the other knobs are engine-owned container options mirrored in the description, so the baseline schema record is not widened (FR-022). |
| Time partition + retention | Data is physically partitioned by a time interval (default `1d`). **Retention MUST be implementable as dropping whole partitions**; `retention_apply` never rewrites surviving data for a pure time-retention drop. |
| Native histograms / exemplars | **Supported.** Prometheus remote write/read carries native histograms and exemplars in its protobuf; making them Supported keeps the mandatory Prometheus surface honest. Histograms are a typed value field; exemplars are an optional attachment to samples. See the capability table. |
| Query language baseline | **PromQL is the baseline**; the **MetricsQL-class extension set is an additive layer** (rate/increase/irate, rollups over windows, `@`/offset, subqueries, aggregations, histogram helpers), registered as catalog items. Unimplemented constructs are **refused naming the dialect and the construct** — never silently substituted. |
| Shared query stack | Per `002` FR-035 the language MUST be **lowered into the shared planner/executor** (`005`); no protocol keeps a protocol-private engine. The Prometheus, CQL, ClickHouse, and generic `TypeOp` surfaces all plan onto the same operations. |
| Protocol priority | **Prometheus is mandatory in v1** (its own entrypoint/handler: remote write, remote read, HTTP query API, and the admin TSDB API — see the 2026-11-29 session). **Cassandra CQL** and **ClickHouse MergeTree SQL** are **in scope and forward-compatible** — this feature owns the mapping contract; they map onto the same engine and the same container. Generic `TypeOp` reachability from S3/WebDAV/Cassandra/ClickHouse is mandatory. |
| One engine, many dialects | Cassandra and ClickHouse MUST map onto the same engine and same container; **no dialect keeps its own schema or a second engine**. A dialect that cannot express a construct refuses with a named error identifying the dialect and the element (`002`/`003` FR-041). |
| Consistency vocabulary | Quorum, placement, replication, and ordering follow `004`/`012`; durability/WAL/recovery follows `013`; tenancy/quota/authz follow `007`/`014`; metric names/labels follow `008`. This feature implements the time-series-facing knobs; it does not redefine those semantics. |
| Conformance gate | `cargo test -p spacestorage-conformance --features <profile>` is the merge gate; mandatory time-series cases MUST NOT be mock-only, and a descriptor that overstates a time-series capability is a conformance failure (`003` FR-049). |

### Session 2026-11-28

- Q: Do native histograms and exemplars belong to the v1 Supported promise? → A: Yes — both are Supported, because the mandatory Prometheus remote-write/read protobuf carries them; refusing them would make the Prometheus surface dishonest.
- Q: Are the Cassandra CQL and ClickHouse MergeTree SQL surfaces v1 promises or later? → A: In scope and forward-compatible in v1 at the mapping-contract level (table/partition-key/clustering mapping, TTL, range-by-time, aggregation, `TTL … DELETE`); the mapping contract is owned here, and the two dialects map onto the same engine and container.
- Q: How is retention implemented so it stays cheap? → A: As dropping whole time partitions; `retention_apply` is a partition drop for pure time retention, and per-series TTL is applied within surviving partitions.

### Session 2026-11-29

| # | Question | Answer |
| --- | --- | --- |
| C1 | How is a Prometheus request bound to a `timeseries` container, given that the protocol carries no container selector? | **Declared label-selector routing with a declared default.** The Prometheus entrypoint carries namespace-scoped routing rules; the **first matching rule wins**, an unmatched request falls to the **declared default container**, and with neither a matching rule nor a default the request is **refused naming the namespace and the missing route**. One handler stays bound to one namespace and serves exactly one container per request (FR-117). |
| C2 | Where do downsample/rollup results live, and what triggers a rollup? | **Same container, declared `resolution` label, scheduled plus on demand.** Rollup samples carry a declared `resolution` label so they never collide with raw samples on `(series, ts)`; a **scheduled background job** applies the declared rules, and the `downsample` operation can force one window on demand. Rollups are ordinary series for every dialect (FR-118). |
| C2a (addendum) | What stops a user label that happens to be named like the rollup level from colliding with a rollup sample? | **The rollup level label name is reserved on the write path.** A series that already carries the reserved label name is refused on **every** write surface (nothing stored), a container schema declaring that name is refused at definition time, and the name stays configurable per container with the documented default `resolution` (FR-118). |
| C3 | Must the Prometheus query path implement staleness markers and a lookback window? | **Yes.** Stale markers are stored; instant queries use a default **5m** lookback (configurable); a stale marker ends a series' contribution until a fresh sample arrives; markers are never returned in range results and never contribute to an aggregate (FR-119). |
| C4 | What write-timestamp range is accepted, given that out-of-retention backfill can never be queried? | **Retention horizon in the past, bounded skew in the future.** A sample older than the oldest retained partition is refused naming the range constraint (for a container with no parts yet the bound is `now − retention` from the retention setting); a sample later than now + a configurable maximum skew (**default 10 minutes**) is refused the same way. Nothing is silently stored or silently dropped (FR-120). |
| C5 | Is the Prometheus admin TSDB API in v1 scope? | **In scope, in full** — `/api/v1/admin/tsdb/delete_series`, `/api/v1/admin/tsdb/clean_tombstones`, and `/api/v1/admin/tsdb/snapshot`. Deletion and cleanup use the `013` tombstone/WAL mechanics under `014` authorization; the snapshot artifact is a **consistent point-in-time artifact of the container** (its series and blocks read back by the engine after restore), explicitly **not** a byte-identical Prometheus TSDB snapshot directory and **not** a shippable remote block (FR-121). |
| D1 | *(derived, not a new decision)* How does a Prometheus session select a namespace? | **Credential-bound:** exactly one namespace per session, no namespace in the path or a header, basic auth is the native mechanism (`002` FR-009/FR-009a, `014` FR-001). Derived from the existing handler rule; container routing (C1) happens inside that one namespace. |
| D2 | *(derived, not a new decision)* Where do series-cardinality and capacity limits come from? | **`015`/`007` own the numbers; `005` FR-021 owns the named-rejection behavior.** This feature states no numeric limit and adds no limit requirement. |
| C6 (addendum) | This feature's encoding list redefines `delta`, but `003` already defines `delta` — which id keeps which meaning? | **`003` wins; the new encoding gets a new id.** `delta` keeps the `003` `codecs.md` §2 meaning — **delta-of-delta with zigzag varint** — and stays the encoding used by the `l3-timeseries.def` `ts` field. The first-order delta is registered as the **new id `delta1`** through the `003` extension path, so no existing encoding id changes meaning and the baseline descriptor set and count are untouched (FR-003, FR-040, FR-114). |

## User Scenarios & Testing *(mandatory)*

The time-series engine is verified by a **time-series conformance suite** that exercises every **Supported** capability against a live server with positive, negative, boundary, and out-of-order cases, plus protocol-surface tests through the stock client dialects of `002` (Prometheus remote write/read and HTTP query API, Cassandra CQL, ClickHouse MergeTree SQL, and generic `TypeOp`).

### User Story 1 — Create a time-series container, append samples, and run a range query (Priority: P1)

An SRE creates a `timeseries` container with a schema (ts field + value field[s], label fields), appends samples for a set of series, and runs a range query over a time window, returning the matching series and their samples. Series identity, timestamps, and values are validated on write; an append with a bad timestamp or value shape is refused before anything is stored.

**Why this priority**: Append-and-range is the irreducible product promise; nothing else in the engine is reachable without it.

**Independent Test**: On a single node, create a `timeseries` container from the `l3-timeseries.def` shape, append a fixture set of series/samples, run a range query over a window, and compare returned series and samples against the test's in-memory ground truth.

**Acceptance Scenarios**:

1. **Given** a namespace with no containers, **When** a `timeseries` container is created with ts + value field(s) and `key` = `partition_clustering`, **Then** the container exists, its description reports schema, mode, encodings, compression, time partition interval, and retention, and the catalog entry for `timeseries`/`timeseries_segment` reflects the same.
2. **Given** a `timeseries` container, **When** samples for labelled series are appended, **Then** each is stored with a stable series id and read back unchanged; **When** a sample with a malformed timestamp or a value violating the value domain is appended, **Then** it is refused naming the constraint and nothing is stored.
3. **Given** appended samples across several series, **When** a range query runs for a window, **Then** exactly the series whose labels match the selector are returned, each with the samples inside the window ordered by timestamp ascending.
4. **Given** a selector using `=`, `!=`, `=~`, `!~` matchers, **When** the range query runs, **Then** the returned series set equals the test's computed matcher ground truth, and the label index is reported as used.
5. **Given** samples for one series over time, **When** `last` runs, **Then** the most recent sample for that series is returned.
6. **Given** a container with a non-default time partition interval and retention, **When** the description is read, **Then** the effective interval and retention are reported with a defaults marker per option.
7. **Given** a container with a retention of N days and the default future skew, **When** a sample older than the retained horizon or later than the accepted future bound is appended, **Then** it is refused naming the range constraint and nothing is stored (FR-120).

---

### User Story 2 — Ingest and query through the Prometheus surface (remote write/read and HTTP query API) (Priority: P1)

A Prometheus server or Grafana agent points at the new Prometheus handler on its own port. It remote-writes samples (prompb protobuf over snappy), remote-reads back, and issues PromQL through `/api/v1/query`, `/api/v1/query_range`, `/api/v1/series`, `/api/v1/labels`, `/api/v1/label/<name>/values`, and `/api/v1/metadata`; operators also use the admin TSDB API to delete a series, clean tombstones, and take a snapshot. Every request is routed to exactly one container by the entrypoint's declared routing rules (first match wins, then the declared default; FR-117), in the session's credential-bound namespace. A stock Prometheus server completes remote write, remote read, and a dashboard-query sequence against the handler without code changes, and the results match the tests' PromQL reference expectations. Grafana is verified at the datasource wire-contract level: conformance replays the exact request sequence an unmodified Grafana Prometheus datasource issues (committed fixture), not a live Grafana UI run.

**Why this priority**: Prometheus is the mandatory v1 protocol surface; a compatibility claim that does not hold for the stock Prometheus/Grafana wire contracts is not the promise.

**Independent Test**: Remote-write a fixture series set into the handler, then remote-read and run HTTP query API calls whose expected results were computed from a reference PromQL evaluation over the same fixture; assert equality. Declare two routing rules plus a default and assert each write landed in the routed container; send stale markers and assert lookback/staleness semantics; exercise the admin TSDB delete, clean-tombstones, and snapshot endpoints; replay the committed Grafana datasource request sequence and assert every request is accepted and returns the expected series.

**Acceptance Scenarios**:

1. **Given** a running node with the Prometheus handler declared on its own entrypoint, **When** a Prometheus server remote-writes a `WriteRequest` (snappy-compressed prompb) of labelled samples, **Then** the samples are stored and acknowledged per `013`, and the response is a well-formed Prometheus remote-write response.
2. **Given** stored samples, **When** a `ReadRequest` is remote-read for a matcher set and time range, **Then** the returned time series match the stored series, ordered by timestamp ascending.
3. **Given** stored samples, **When** `/api/v1/query_range` runs a PromQL expression (selector, rollup, aggregation), **Then** a Prometheus-shaped matrix result is returned and equals the reference evaluation.
4. **Given** stored series, **When** `/api/v1/series`, `/api/v1/labels`, and `/api/v1/label/<name>/values` are called, **Then** the series and label sets match the fixture.
5. **Given** a PromQL change where the construct is unimplemented, **When** the query runs, **Then** the response is a named error identifying the dialect (Prometheus) and the unsupported construct; no silently different result.
6. **Given** a Prometheus client sending `X-Prometheus-Remote-Write-Version` and protobuf content negotiation, **When** the remote-write/read handshake completes, **Then** the handler accepts the supported version range and refuses unsupported versions with the protocol's error form.
7. **Given** the committed Grafana Prometheus datasource fixture (the exact request sequence an unmodified Grafana datasource issues for a dashboard query), **When** conformance replays that sequence against the handler, **Then** every request is accepted and the series returned equal what the HTTP API returns for the same query; **and** a live Grafana UI run is not part of the gate.
8. **Given** a Prometheus entrypoint with two declared routing rules and a declared default container, **When** remote-write and query requests carry series matching the first rule, the second rule, and neither, **Then** each request is served by the first matching rule's container in declaration order and the rest by the default container; **When** neither a rule matches nor a default is declared, **Then** the request is refused naming the namespace and the missing route and nothing is stored (FR-117).
9. **Given** a series that received a Prometheus stale marker, **When** an instant query runs, **Then** the series contributes nothing from the marker's timestamp until a fresh sample arrives, the default 5m lookback applies (and a configured non-default lookback changes the boundary), and **When** a range query runs over the same data, **Then** no stale marker appears in the returned samples (FR-119).
10. **Given** a stored series set, **When** `/api/v1/admin/tsdb/delete_series` is called for one series, **Then** that series is no longer returned by any Prometheus, Cassandra, ClickHouse, or generic `TypeOp` read while the rest is unaffected; **When** `clean_tombstones` runs, **Then** the deleted data is reclaimed and reported; **When** `snapshot` runs, **Then** a consistent point-in-time artifact of the container is produced and can be read back, described for what it is rather than as a Prometheus TSDB directory; **When** the same endpoints are called by a principal without admin rights on the container, **Then** they are refused naming the operation and the missing right (FR-121).

---

### User Story 3 — Retention, downsampling, deduplication, and out-of-order handling (Priority: P2)

An operator sets retention and downsampling/rollup rules, relies on duplicate-sample deduplication, and backfills out-of-order samples within a bounded window. Retention drops whole time partitions; a scheduled job materializes rollups into the same container under a declared `resolution` label (and `downsample` can force one window); a duplicate `(series, ts)` resolves by the configured dedup rule; an out-of-order sample inside the window is accepted and outside the window is refused (or handled) per the configured policy and reported — and never older than the retained horizon, which is refused unconditionally.

**Why this priority**: Retention and rollups are what make a store operable at scale; they build on Story 1's ingested data.

**Independent Test**: Ingest samples across several days, apply retention and a downsampling rule (scheduled run plus a forced `downsample` window), assert partitions outside retention are gone, the rollup series carry the declared `resolution` label and match the declared aggregate, and dedup/out-of-order outcomes match the configured policy.

**Acceptance Scenarios**:

1. **Given** samples in several day partitions and a retention of N days, **When** `retention_apply` runs, **Then** whole partitions older than the retention are dropped, surviving data is intact, and the drop is observable.
2. **Given** a declared downsampling/rollup rule (interval + aggregate function), **When** the scheduled job runs the rollup (or `downsample` is forced for one window), **Then** a coarser series is produced whose values equal the declared aggregate over each interval (validated against ground truth), the rollup samples carry the declared `resolution` label and coexist with the raw samples without colliding on `(series, ts)`, and the rollup series is returned identically through the Prometheus, Cassandra, ClickHouse, and generic `TypeOp` surfaces.
3. **Given** a duplicate `(series, ts)`, **When** it is appended with dedup enabled, **Then** the configured winner rule (last-writer-wins by default) applies deterministically, and the stored sample is the winner.
4. **Given** a configured out-of-order window, **When** a sample is backfilled inside the window, **Then** it is accepted and queryable; **When** it is older than the window, **Then** it is refused (or rejected per policy) with a named reason and never silently dropped or silently stored; **When** it is older than the retained horizon, **Then** it is refused unconditionally naming the range constraint, regardless of the window (FR-120).
5. **Given** per-row TTL and, on the CQL surface, `USING TTL`, **When** the TTL elapses, **Then** the affected data is no longer returned while pure time retention continues to operate at partition granularity.

---

### User Story 4 — Reach the engine through the Cassandra CQL surface (Priority: P2)

A developer using a stock CQL client creates a table over a `timeseries` container whose partition key is the series identity (or a time bucket) and whose clustering column is the time field, writes rows with per-row TTL / `USING TTL`, ranges over clustering time, and receives a Cassandra consistency level that maps onto the quorum model. The same container and samples are visible through Prometheus and ClickHouse.

**Why this priority**: Cassandra CQL is the native idiom for wide, time-clustered rows; supporting it makes time-series data reachable from a second stock dialect without a second store.

**Independent Test**: Create the table through CQL with the mapping contract, write rows, range over the clustering time, and assert the same series/samples are returned through Prometheus remote read.

**Acceptance Scenarios**:

1. **Given** the CQL surface, **When** a table mapping is created for a `timeseries` container (partition key = series identity or time bucket, clustering column = ts), **Then** the mapping is recorded and the container is the same object visible through every other dialect.
2. **Given** a CQL table over a `timeseries` container, **When** rows are inserted, **Then** they are stored as samples with the same series identity and are returned by a Prometheus range query for the same window.
3. **Given** a CQL query with a clustering-time range (`WHERE ts >= … AND ts < …`), **When** it runs, **Then** only rows inside the range are returned in clustering order.
4. **Given** a CQL write with `USING TTL`, **When** the TTL elapses, **Then** the row is no longer returned.
5. **Given** a CQL statement with a consistency level, **When** it executes, **Then** the level maps onto the `004`/`012` quorum model (no new consistency semantics).
6. **Given** a CQL construct the time-series mapping cannot express, **When** it is submitted, **Then** it is refused naming the dialect (Cassandra) and the element; no silent downgrade.

---

### User Story 5 — Reach the engine through the ClickHouse MergeTree SQL surface (Priority: P2)

A ClickHouse user creates a table with `ENGINE = MergeTree() PARTITION BY <time-expr> ORDER BY (series, ts)`, inserts rows, queries with `WHERE` ranges by time, `GROUP BY`, interval / `date_trunc` aggregation, and sets `TTL … DELETE`. The aggregate functions the query surface accepts are available, and the rows are the same samples seen through Prometheus and CQL.

**Why this priority**: ClickHouse expresses this engine natively; mapping `MergeTree` semantics onto the same container proves the "no second engine" contract on a third dialect.

**Independent Test**: Create the MergeTree table mapping, insert rows, run range/`GROUP BY`/`date_trunc` queries and compare against reference aggregates; set `TTL … DELETE` and confirm out-of-retention rows disappear; cross-check one series through Prometheus.

**Acceptance Scenarios**:

1. **Given** the ClickHouse SQL surface, **When** `CREATE TABLE … ENGINE = MergeTree() PARTITION BY <time-expr> ORDER BY (series, ts)` is mapped to a `timeseries` container, **Then** the partition key, ordering, and time expression map onto the container's partitioning/ordering, and the container is the same object other dialects see.
2. **Given** a MergeTree-mapped container, **When** rows are inserted, **Then** they are stored as samples returned identically by a ClickHouse `SELECT` and a Prometheus range query.
3. **Given** a `SELECT … WHERE ts …` time range, **When** it runs, **Then** only rows in range are returned (partition pruning observable).
4. **Given** `GROUP BY` and interval / `date_trunc` aggregation, **When** it runs, **Then** the returned aggregate equals the reference computation for the declared aggregate functions.
5. **Given** `TTL <expr> DELETE` on the MergeTree table, **When** the TTL is applied, **Then** out-of-retention rows are removed consistently with partition-drop retention and no longer returned.
6. **Given** a ClickHouse construct the time-series mapping cannot express, **When** it is submitted, **Then** it is refused naming the dialect (ClickHouse) and the element; no silent downgrade.

---

### User Story 6 — Distribute time-series data across the cluster (Priority: P2/P3)

An operator declares replication and partitioning on a `timeseries` container (replication factor, time-partition placement, replica anti-affinity by label), writes at a quorum level, and reads with a declared consistency. Range and aggregate queries fan out over the relevant partitions/shards and merge into a correct result; a shard or partition transfer preserves samples and keeps queries answering.

**Why this priority**: Distribution composes L1 capabilities owned by `004`/`012`; it is essential for scale-out and must not invent a parallel placement model.

**Independent Test**: With the placement/consistency stubs or a small live cluster, assert replica counts, time-partition routing, consistency gates, and that a partition/shard transfer preserves all samples and answers during and after the move.

**Acceptance Scenarios**:

1. **Given** a `timeseries` container with replication factor `r` and a write quorum, **When** a sample write acknowledges, **Then** it has met the declared quorum in the source `quorum_domain` (`004`/`008`/`012`).
2. **Given** time-partition placement with replica anti-affinity by label, **When** partitions are placed, **Then** replicas are spread per the declared anti-affinity label.
3. **Given** a range query over data spanning several partitions/shards, **When** it runs, **Then** it fans out over the relevant parts and merges to the correct ordered result.
4. **Given** a declared read consistency and a replica down, **When** the query runs, **Then** it either satisfies the consistency or fails per the declared consistency rather than returning a perhaps-stale result silently.
5. **Given** a live container, **When** a partition/shard transfer runs, **Then** queries continue to answer and sample counts are exact after the transfer.

---

### User Story 7 — Native histograms and exemplars (Priority: P3)

A user ingests and queries **native histograms** as a typed value field and **exemplars** attached to samples, including through the Prometheus protobuf (remote write/read) and histogram helpers in the query language.

**Why this priority**: These are the higher-fidelity value types the Prometheus surface carries; they build on the sample model and can ship after the core.

**Independent Test**: Remote-write native histograms and exemplars, read them back via remote read and the query API, compute histogram helpers, and assert values and exemplar trace/label attachments match the fixture.

**Acceptance Scenarios**:

1. **Given** a container with a histogram value field, **When** a native histogram sample is written, **Then** it is stored and read back with its buckets and metadata unchanged.
2. **Given** stored histograms, **When** histogram helper functions run, **Then** results (for example quantile estimation) equal the reference computation.
3. **Given** exemplars attached to samples, **When** they are written and read, **Then** the trace id, labels, and timestamps match.
4. **Given** a container without a histogram field, **When** a histogram sample is written, **Then** it is refused naming the field and the constraint.

---

### User Story 8 — Observability and quality gates (Priority: P3)

An operator observes time-series health: ingest/query rates and durations, series and part counts, memtable/WAL/compaction state, label-index size, retention/drop counts, and query correctness gates against reference evaluations; the declared `ts_*`/`db_ts_*` series actually emit.

**Why this priority**: The constitution makes observability a product surface; declared-but-silent metric names are a defect (`003` FR-049 spirit).

**Independent Test**: Run an append/query/compaction workload, scrape the declared metric names, and assert they are present with the required labels and non-degenerate values; run the query-correctness gate on a fixture.

**Acceptance Scenarios**:

1. **Given** an active container, **When** appends and queries run, **Then** the declared time-series metric series (ingest rate/duration, query rate/duration, series count, part count, memtable/WAL size, compaction counts, retention drops) are emitted with the `008` label set.
2. **Given** access accounting, **When** the container is exercised, **Then** access counts, hits/misses where applicable, and operation duration are labelled with type name and namespace (`003` FR-044).
3. **Given** a query-correctness gate fixture comparing engine results to reference PromQL evaluations, **When** the gate runs, **Then** results match or the gate fails with the measured mismatch.

---

### Edge Cases

- Duplicate `(series, ts)` append with dedup enabled: the configured winner rule applies deterministically; the stored sample is the winner, and with dedup disabled the configured duplicate-handling policy applies (never an arbitrary silent winner).
- Out-of-order sample inside the configured window: accepted and queryable; outside the window: refused or rejected per the configured policy, with the reason reported — never silently dropped or silently stored.
- Sample timestamp older than the retained horizon or later than now + the configured future skew: refused naming the range constraint, with nothing stored (FR-120).
- Series with an empty label set or a metric name that is not a valid Prometheus metric/label name on the Prometheus surface: refused naming the offending element.
- Label matcher with an invalid regex: refused naming the matcher; an empty-match regex (`=~".*"`) is a valid matcher, not an error.
- Range query with `start > end` or a window larger than the retention: returns the documented bounded result (empty or clamped) with the bound reported; not an error unless the dialect requires one.
- Retention apply concurrent with an append into a partition being dropped: the append either lands in a surviving partition or is refused; no torn partition.
- Compaction concurrent with a query: the query sees a consistent view (either the input parts or the merged part, never a partially merged part).
- Query that references a series with no data in the window: returns an empty result for that series set, not an error.
- PromQL/MetricsQL construct that is recognized but unimplemented: refused naming the dialect and the construct; never a silently different result.
- CQL table mapping whose partition key or clustering column conflicts with the container's declared key: refused naming the conflict.
- ClickHouse `ORDER BY` not matching the container's clustering: refused naming the mismatch; no silent re-sort that changes storage.
- `TTL … DELETE` on the ClickHouse surface vs time retention: both resolve to the same partition-drop/TTL semantics; no divergent second retention path.
- Historic block written by an older encoding/compression version: still readable after an encoding/compression change (forward-only effect, `003` FR-028).
- Node restart after an acknowledged append: durable samples recovered by WAL replay (`013`); no acknowledged append lost.
- Unknown `TypeOp` reaching the time-series engine from S3/WebDAV/Cassandra/ClickHouse: refused as not-supported by type naming the type and the operation (`003` FR-041).
- Memory-mode `timeseries` container: definition and options restored, content volatile and reported as such (`003`/`013`).
- Remote-write or query with no matching routing rule and no declared default container: refused naming the namespace and the missing route; nothing is stored (FR-117).
- Two routing rules that both match a series: declaration order decides, the winning rule is reported, and the rule set is listed in the container description so the routing is inspectable (FR-117).
- Prometheus stale marker inside a remote-write batch: accepted and stored as a marker for that series; never returned in range results and never counted by an aggregate (FR-119).
- Container schema declaring a field/label with the reserved rollup level name (default `resolution`), or an incoming series already carrying that label name on any write surface: refused naming the reserved label; raw series identity is never silently overwritten and no rollup/raw collision on `(series, ts)` is possible (FR-118).
- `delete_series` followed by a re-ingest at a later timestamp: the new samples are returned, while samples at or before the deletion time stay hidden until they leave the retention horizon or `clean_tombstones` runs (FR-121).
- `snapshot` requested while compaction or an append is in flight: the artifact is the consistent pre- or post-mutation state, never a partially merged part (FR-121).
- Admin TSDB endpoint called by a principal without admin rights on the container: refused naming the operation and the missing right; no tombstone, cleanup, or snapshot is produced (FR-121, `014`).

## Time-series capability profile *(mandatory for this feature)*

This section is the **time-series capability table** owned by FR-007. It fixes what v1 promises and what is explicitly refused. Status values:

| Status | Meaning |
| --- | --- |
| **Supported** | MUST work in v1 of this feature as a compatibility promise; the time-series conformance suite has dedicated tests; appears in the published capability table. |
| **Out-of-scope-for-now** | MUST be refused with an explicit not-supported/not-implemented answer; the conformance suite probes it; MAY be promoted by a later spec revision. |

Protocol surfaces carry a third status:

| Status | Meaning |
| --- | --- |
| **Mapped** | The dialect maps onto the same engine and container; the mapping contract is owned here and exercised by the conformance suite; the dialect MUST refuse a construct it cannot express, naming dialect and element. |

### Data model

| Capability | Status | Notes |
| --- | --- | --- |
| Metric name + label set → stable series id | Supported | `__name__` plus labels, canonically ordered and hashed. |
| Sample = timestamp (UTC ms) + value | Supported | Timestamp is the primary ordering key within a series. |
| f64 value field (core) | Supported | Default value domain. |
| Typed value fields (integer / bool / string) | Supported | Schema-declared additional value columns per `003` value domains. |
| Native histogram value field | Supported | See Histograms & exemplars. |
| Container shape (ts + value fields, `partition_clustering` key, `hybrid.window`, encodings, compression, partition interval, retention) | Supported | Mirrors the `l3-timeseries.def` fixture. |
| `partition_clustering` key (partition by label subset, clustering by ts asc) | Supported | `003` key kinds. |
| Label matchers `=`, `!=`, `=~`, `!~` | Supported | Prometheus matcher syntax; resolved via the label index. |
| Accepted write timestamp range (oldest retained partition, or `now − retention` when no parts exist; … now + configured skew, default `10m`) | Supported | Samples outside the range are refused naming the range constraint; none silently stored (FR-120). |

### Encodings and compression

| Capability | Status | Notes |
| --- | --- | --- |
| `delta` (timestamp / integer) | Supported | Baseline `003` id, **unchanged meaning**: delta-of-delta with zigzag varint (`003` `codecs.md` §2); the `l3-timeseries.def` `ts` field uses it. |
| `delta1` (timestamp) | Supported | **New** id registered through the extension path: first-order delta for strictly increasing timestamps that do not benefit from second-order differencing. |
| `xor` / Gorilla (float value) | Supported | Registered encoding item (`gorilla`). |
| `dictionary` (label / string) | Supported | Registered encoding item. |
| `rle` (run-length) | Supported | Registered encoding item. |
| `plain` / default encoding | Supported | Fallback for any data kind. |
| Compression `none` / `snappy` / `zstd` / `lz4` with level | Supported | Per `003` compression contract. |
| Per-block encoding selection | Supported | The engine selects an encoding per block and records it. |

### Storage, merge, and retention

| Capability | Status | Notes |
| --- | --- | --- |
| MemTable (in-memory write buffer) | Supported | Sized by `storage.memtable`; flushed to an immutable part on threshold/age. |
| Durable WAL for sample mutations | Supported | `013` contract; fsync on the dedicated blocking pool; covers sample, rollup, tombstone/deletion, and retention mutations (FR-081). |
| Immutable sorted parts (SSTable) | Supported | Column-oriented per-series blocks + label index + optional bloom. |
| Time partitioning (default `1d`) with partition drop retention | Supported | `retention_apply` is a partition drop for pure time retention. |
| Background merge / compaction (levelled, MergeTree) | Supported | Runs on the bounded blocking pool; constitution Principle II. |
| Label inverted index (mergeset-like) | Supported | series-id ↔ label/value postings; matchers resolve without a full scan. |
| Column-oriented per-series block rows (ts + values) | Supported | Per-block encoding selection. |
| Hybrid mode `Recent { window }` | Supported | `003` HybridPolicy for `timeseries`. |
| Per-series TTL within surviving partitions | Supported | Complements partition-drop retention. |
| Forward-compatible encoding/compression change | Supported | Old blocks readable after a change (`003` FR-028). |

### Dedup, out-of-order, and downsampling

| Capability | Status | Notes |
| --- | --- | --- |
| Deduplication on `(series, ts)` | Supported | Last-writer-wins by default; configurable. |
| Out-of-order / backfill within a bounded window | Supported | Configurable window; outside window refused/rejected per policy and reported. |
| Downsampling / rollups at declared intervals | Supported | Declared aggregate functions; ground-truth validated; materialized into the same container under a declared `resolution` label so rollups never collide with raw samples; the label name is reserved on every write path and configurable per container (FR-118). |
| Scheduled rollup application and on-demand `downsample` | Supported | The scheduled background job applies the declared rules; `downsample` forces one window on demand. |
| Continuous / streaming materialization beyond rollups | Out-of-scope-for-now | Only discrete rollup rules are provided. |

### Query operations and language

| Capability | Status | Notes |
| --- | --- | --- |
| `append`, `range`, `aggregate_window`, `downsample`, `retention_apply`, `last` | Supported | The `003` operation set, made real. |
| PromQL instant/range selectors, matchers, range vectors | Supported | Baseline language. |
| Rollups: `rate`, `increase`, `irate`, `delta`, `idelta`, `deriv`, `predict_linear`, `*_over_time` (avg/sum/min/max/count/quantile/last/stddev/stdvar/…) | Supported | Baseline. |
| Aggregations: `sum`, `avg`, `min`, `max`, `count`, `stddev`, `stdvar`, `topk`, `bottomk`, `quantile`, `count_values`, `group` | Supported | Baseline. Histogram-aware variants where relevant. |
| `@` modifier, `offset`, subqueries, binary ops + vector matching | Supported | Baseline PromQL semantics. |
| Histogram helpers (`histogram_quantile`, `histogram_count`, `histogram_sum`, …) | Supported | Histogram-aware rollups/aggregations. |
| Staleness markers and lookback window | Supported | Default `5m` lookback (configurable); a marker ends a series' contribution until a fresh sample; markers are never returned in range results and never counted by an aggregate (FR-119). |
| MetricsQL-class additive layer (extended rollups/aggregations, further window functions) | Supported | Registered as additive items; the accepted set is published. |
| Unimplemented PromQL/MetricsQL construct | Supported (refusal) | Refused naming dialect (Prometheus) + construct; no silent substitution. |

### Protocol surfaces

| Surface | Status | Notes |
| --- | --- | --- |
| Prometheus remote write (prompb protobuf + snappy) | Supported | Own handler/entrypoint; acknowledged per `013`. |
| Prometheus remote read (prompb protobuf + snappy) | Supported | Matcher + time-range read. |
| Prometheus HTTP query API (`/api/v1/query`, `query_range`, `series`, `labels`, `label/<name>/values`, `metadata`) | Supported | Stock Prometheus remote-write/read and query-API wire contracts are accepted without client changes; the unmodified Grafana Prometheus datasource request sequence is replayed from a committed fixture by conformance (no live UI run). |
| Prometheus container routing (declared label-selector rules + declared default) | Supported | First matching rule wins in declaration order; unmatched requests fall to the default; no match and no default is refused naming the namespace and the missing route (FR-117). |
| Prometheus admin TSDB API (`/api/v1/admin/tsdb/delete_series`, `/clean_tombstones`, `/snapshot`) | Supported | Deletion and cleanup use the `013` tombstone/WAL mechanics under `014` authorization. The snapshot is a **consistent point-in-time artifact of the container** that the engine reads back — explicitly **not** a byte-identical Prometheus TSDB snapshot directory, and not a shippable remote block (FR-121). |
| Prometheus remote-write/read version negotiation | Supported | Supported version range declared; unsupported refused. |
| Native histograms + exemplars over the Prometheus protobuf | Supported | Carried by remote write/read and the query API. |
| Cassandra CQL surface | Mapped | Partition key = series identity (or time bucket); clustering column = ts; range by clustering time; `USING TTL`; consistency → quorum. |
| ClickHouse MergeTree SQL surface | Mapped | `ENGINE = MergeTree() PARTITION BY … ORDER BY (series, ts)`; `WHERE` by time; `GROUP BY`; interval/`date_trunc`; `TTL … DELETE`. |
| Generic `TypeOp` reachability from S3/WebDAV/Cassandra/ClickHouse | Supported | Dispatched to the engine; canonical representation on return. |
| One engine, one container across all dialects | Supported | No dialect keeps its own schema or a second engine. |
| Dialect refusal for an inexpressible construct | Supported | Named error identifying dialect + element. |

### Out-of-scope for now (explicitly refused)

These capabilities are deliberately **not** provided by this feature. A request naming one MUST be refused with an explicit not-supported/not-implemented answer that names the capability (`003` FR-041); the conformance suite probes each and the published capability table lists it.

| Capability | Status | Notes |
| --- | --- | --- |
| Prometheus alerting/recording **rule evaluation** and Alertmanager semantics | Out-of-scope-for-now | Prometheus evaluates rules and sends alerts; this engine stores and queries series, it does not run the rule engine. |
| Prometheus **Pushgateway** protocol | Out-of-scope-for-now | Push-based short-lived jobs are out of scope; remote write/read is the ingress surface. |
| Prometheus **federation** endpoint (`/federate`) | Out-of-scope-for-now | A federation read surface is refused naming it. |
| **Remote-write v2** / **OTLP** ingestion | Out-of-scope-for-now | Only the supported remote-write/read version range and its protobuf are accepted; OTLP is refused. |
| **Thanos / remote block** upload and query-frontend semantics | Out-of-scope-for-now | Block shipping and long-term object-store federation are a different product surface; the admin snapshot (FR-121) is a local consistent artifact and is not a shippable remote block. |
| Byte-identical **Prometheus TSDB snapshot directory** layout | Out-of-scope-for-now | The snapshot endpoint is Supported (FR-121) as a consistent point-in-time artifact of the container; reproducing upstream's on-disk directory layout byte-for-byte is not promised. |
| Distributed **tracing** and **logging** stores (Tempo/Loki-class) | Out-of-scope-for-now | This engine stores numeric time series, not traces or log lines. |
| **Forecasting/ML** and anomaly detection | Out-of-scope-for-now | Queries compute rollups/aggregations, not models. |
| A **parallel** time-series type hierarchy or a second engine | Out-of-scope-for-now | All additions go through the `003` extension path; one engine serves every dialect. |
| A dialect-private schema or a dialect-private execution engine | Out-of-scope-for-now | Every dialect maps onto the shared engine and container; refusal names dialect + element. |

Published **capability table** artifact (human-readable + machine-readable) MUST be generated from this table and the conformance results, and MUST ship with the complete-product time-series profile.

## Requirements *(mandatory)*

### Functional Requirements — type inventory and `003` extension path

- **FR-001**: The engine MUST **implement the types `003` names** — `timeseries` (L3 storage model), `timeseries_segment` (L2 abstraction), the `lsm_tree` layout, the `memtable`/`sstable`/`wal`/`append_segment` primitives, and the `timeseries`/`timeseries_segment` canonical payloads — so that each has real behaviour, an operation set, and canonical payloads instead of inert names.
- **FR-002**: A **MergeTree** storage layout MUST be registered as a **new L0 storage layout** through the `003` extension path (`003` FR-045–FR-049) and MUST be the **default layout** for `timeseries`/`timeseries_segment`; registration MUST NOT alter any baseline descriptor or the baseline type count (`003` FR-046).
- **FR-003**: The engine MUST register the encodings `delta` (**unchanged `003` meaning** — delta-of-delta with zigzag varint), the **new id `delta1`** (first-order delta for timestamps), `gorilla`/`xor`, `dictionary`, and `rle`, plus the histogram data kind and any value-domain additions, as catalog items through the extension path; additions MUST be additive, MUST NOT redefine an existing encoding or domain, and MUST NOT change the baseline descriptor set or the baseline type count (`003` FR-046, FR-114).
- **FR-004**: Every time-series value and operation MUST define the single canonical, self-describing, versioned representation required by `003` FR-042 — covering at least the series id, a sample, and the `op-args`/`op-result` of `append`, `range`, `aggregate_window`, `downsample`, `retention_apply`, and `last` — with earlier versions accepted on input and the current version emitted on output.
- **FR-005**: Every time-series operation MUST be published as a capability descriptor (`003` FR-039) stating name, inputs, outputs, ordering/filtering guarantees, and native-execution flag; the operations MUST be discoverable by the planner and drivers from metadata without reading data.
- **FR-006**: An operation not in a time-series type's operation set MUST be refused before touching data, naming the type and the operation (`003` FR-041); the previous `TypeOp -> NotSupported` catch-all path MUST be replaced by catalog-driven capability answers, and unknown `TypeOp`s MUST be refused the same way.
- **FR-007**: This feature MUST own the **time-series capability table** and the published capability artifact (Supported / Mapped / Out-of-scope-for-now); where this spec adds time-series detail beyond `003`, this spec governs for time-series implementation and conformance merge.

### Functional Requirements — data model and series identity

- **FR-020**: A **series** MUST be identified by its metric name (`__name__`) plus its label set, canonically ordered and hashed to a **stable series id**; the series id MUST be the storage key of every per-series block, and MUST be deterministic across re-ingest of the same labels.
- **FR-021**: A **sample** MUST be a timestamp (UTC epoch **milliseconds**) plus a value; the value field MUST be **f64 by default**, with optional typed value fields (integer, bool, string, native histogram) declared per the `003` value-domain rules.
- **FR-022**: A `timeseries` container MUST carry a ts field plus value field(s) **as schema fields**, and the baseline `ContainerSchema` record MUST NOT be widened to hold the rest (`003` FR-046). The following MUST be carried as **engine-owned container options/capability parameters mirroring the `l3-timeseries.def` container description**: a `key` of kind `partition_clustering` (partition by a label subset, clustering by ts ascending), a `hybrid.window` (default `7d`), per-field encodings, a compression codec, a time partition interval (default `1d`), retention (default `30d`), the accepted write bounds (FR-120), the dedup rule (FR-052), the out-of-order window/policy (FR-053), the rollup rules and resolution label name (FR-118), the lookback (FR-119), and the staleness policy (whether markers are honored, per FR-119). The container description MUST report every one of them.
- **FR-023**: The container schema MUST be required for the ts field and at least one value field; a write whose timestamp or value violates the declared domain MUST be refused naming the constraint with nothing stored (`003` FR-043), and a timestamp outside the accepted write range MUST be refused the same way (FR-120).
- **FR-024**: Label matchers `=`, `!=`, `=~`, `!~` MUST be supported and MUST resolve through the label index; an invalid regex MUST be refused naming the matcher.
- **FR-025**: Metric and label names on the Prometheus surface MUST follow Prometheus name rules; a series carrying an invalid name MUST be refused naming the offending element.

### Functional Requirements — storage engine (LSM / MergeTree)

- **FR-030**: The engine MUST implement an **LSM/MergeTree** storage model: an in-memory **memtable** write buffer, a **durable WAL**, immutable sorted **parts (SSTable)**, and background **merge/compaction**.
- **FR-031**: Data MUST be physically **partitioned by time interval** (default `1d`), and `retention_apply` MUST be implementable as **dropping whole partitions**; a pure time-retention drop MUST NOT rewrite surviving data.
- **FR-032**: The engine MUST maintain a **label inverted index** (mergeset-like) mapping series id ↔ label/value postings so that label matchers resolve without a full scan; the index MUST be reportable as used/unused per query.
- **FR-033**: Per-series blocks MUST be **column-oriented** (timestamps + values as separate columns) with **per-block encoding selection** recorded in the part.
- **FR-034**: Merge/compaction MUST merge parts within a partition and across partitions per the `mergetree`/`lsm_tree` rules and MUST run on the bounded blocking pool so Tokio workers never stall (constitution Principle II).
- **FR-035**: Every block MUST pass the fixed pipeline `encode(per field/data kind) → assemble block → compress(per block) → encrypt(per block, AEAD) → store`, per the `003` storage-layout contract.
- **FR-036**: The engine MUST support `memory`, `persistent`, and `hybrid` modes; `hybrid` for `timeseries` MUST use the `Recent { window }` policy, and the description MUST state which portion is where.

### Functional Requirements — encodings and compression

- **FR-040**: The engine MUST support per-field encodings `delta` (delta-of-delta with zigzag varint per `003` `codecs.md` §2 — the encoding the `l3-timeseries.def` `ts` field uses), `delta1` (first-order delta for strictly increasing timestamps), `gorilla`/xor, `dictionary`, and `rle` for the appropriate data kinds (timestamps, float values, label strings), plus `plain` as the fallback, all registered through the `003` extension path; `delta` MUST keep its baseline meaning and `delta1` MUST be additive only.
- **FR-041**: The engine MUST support compression `none`, `snappy`, `zstd`, and `lz4` with level, per the `003` compression contract, and MUST report the codecs present.
- **FR-042**: An encoding or compression change MUST apply forward-only: previously written blocks MUST remain readable and both configurations MUST be reported (`003` FR-028).

### Functional Requirements — retention, downsampling, deduplication, out-of-order

- **FR-050**: The engine MUST support **retention** with `retention_apply` dropping whole time partitions for pure time retention, plus **per-series TTL** within surviving partitions; a retention drop MUST be observable (counts and bytes).
- **FR-051**: The engine MUST support **downsampling / rollup rules** with a declared interval and declared aggregate function(s), producing coarser series whose values equal the declared aggregate over each interval (ground-truth validated); rollup materialization, identity, and scheduling MUST follow FR-118.
- **FR-052**: The engine MUST support **deduplication on `(series, ts)`** with a configurable rule (last-writer-wins by default) applied deterministically; with dedup disabled the configured duplicate-handling policy MUST apply and be reported.
- **FR-053**: The engine MUST support **out-of-order/backfill** within a configurable bounded window; a sample inside the window MUST be accepted and queryable, and a sample outside the window MUST be refused or rejected per the configured policy with a named reason — never silently dropped or silently stored. The window governs only data inside the retained horizon: a sample older than the horizon is refused unconditionally (FR-120).
- **FR-054**: The engine MUST support per-row TTL and, on the CQL surface, `USING TTL`; TTL expiry MUST stop returning the affected data while time retention continues at partition granularity.

### Functional Requirements — query surface

- **FR-060**: The engine MUST implement the operation set `append`, `range`, `aggregate_window`, `downsample`, `retention_apply`, and `last`, each with the canonical payloads of FR-004 and the capability descriptors of FR-005.
- **FR-061**: The query language baseline MUST be **Prometheus-compatible (PromQL)**: instant and range selectors with matchers, range vectors, rollup functions (`rate`, `increase`, `irate`, `delta`, `idelta`, `deriv`, `predict_linear`, and the `*_over_time` family), aggregations (`sum`, `avg`, `min`, `max`, `count`, `stddev`, `stdvar`, `topk`, `bottomk`, `quantile`, `count_values`, `group`), the `@` modifier, `offset`, subqueries, and binary operations with vector matching, plus Prometheus **staleness markers and lookback** semantics (FR-119).
- **FR-062**: The engine MUST support a **MetricsQL-class additive layer** — extended rollups/aggregations and further window functions — registered as additive catalog items; the accepted rollup/aggregation set MUST be published in the capability table.
- **FR-063**: The engine MUST define the **accepted rollup/aggregation set** and MUST refuse an unimplemented construct with a named error identifying the dialect (Prometheus/ClickHouse/Cassandra/generic) and the construct; it MUST NOT silently substitute or return a partial result.
- **FR-064**: Per `002` FR-035, every query language surface MUST be **lowered into the shared planner/executor** (`005`); no protocol surface MUST execute data operations through a protocol-private engine.
- **FR-065**: Every query MUST carry a **timeout** and a **quorum** level, supplied by the client where the dialect allows and by administrator-set defaults otherwise (`002` FR-023/FR-024, `004`).

### Functional Requirements — protocol surfaces

- **FR-070**: The engine MUST expose a **Prometheus handler** on its own entrypoint implementing **remote write** and **remote read** (prompb protobuf over snappy), the **Prometheus HTTP query API** (`/api/v1/query`, `/api/v1/query_range`, `/api/v1/series`, `/api/v1/labels`, `/api/v1/label/<name>/values`, `/api/v1/metadata`), and the **admin TSDB API** (FR-121), such that stock Prometheus and Grafana clients work unchanged at the wire-contract level (the unmodified Grafana datasource request sequence is replayed by conformance; a live UI run is not part of the gate); every request is routed to exactly one container by FR-117 inside the session's credential-bound namespace (`002` FR-009/FR-009a, `014` FR-001); all map onto the same engine.
- **FR-071**: The engine MUST expose a **time-series Cassandra CQL surface** over the same engine: a table whose **partition key is the series identity (or a time bucket)** and whose **clustering column is the time field**, range queries by clustering time, per-row TTL and `USING TTL`, and a **Cassandra consistency level mapped onto the `004`/`012` quorum model** — with a mapping contract that makes a `timeseries` container reachable and servable through CQL without a second store.
- **FR-072**: The engine MUST expose a **ClickHouse MergeTree SQL surface** over the same engine: `CREATE TABLE … ENGINE = MergeTree() PARTITION BY <time> ORDER BY (series, ts)`, `WHERE`/range by time, `GROUP BY`, interval / `date_trunc` aggregation, `TTL … DELETE`, and the aggregate functions the query surface accepts — mapping onto the same container.
- **FR-073**: Generic **`TypeOp`** emission from S3/WebDAV/Cassandra/ClickHouse MUST be dispatched to the time-series engine, and the returned result MUST use the type's canonical representation.
- **FR-074**: Cassandra and ClickHouse MUST map onto the **same engine and the same container**; **no dialect MUST keep its own schema or a second engine**. A dialect that cannot express a construct MUST refuse with a named error identifying the dialect and the unsupported element; silent downgrade or substitution is prohibited (`003` FR-041).
- **FR-075**: This feature MUST NOT regress `017` (Redis dialect), `019` (S3 protocol), or `020` (vector engine), nor any `002` handler mapping or first-binary behavior.

### Functional Requirements — consistency and durability

- **FR-080**: The append path MUST be asynchronous and MUST NOT block worker threads; **fsync MUST run on the dedicated blocking pool**, and an acknowledgement that counts toward write quorum for persistent/hybrid data MUST wait for the durability contract of `013`, not an in-memory write alone.
- **FR-081**: Sample, deletion/tombstone, rollup materialization, and retention/downsampling mutations MUST be recorded in a **durable WAL** and replayed on recovery so that durably acknowledged mutations survive a node restart (`013`).
- **FR-082**: Distribution, quorum, and ordering semantics MUST compose `004`/`012`; this feature implements the time-series-facing knobs and MUST NOT redefine quorum/placement/ordering.
- **FR-083**: A memory-mode `timeseries` container MUST follow the `003` memory-tier rule (definition survives, content may not) and MUST NOT claim crash-durability (`013`).

### Functional Requirements — distribution

- **FR-090**: A `timeseries` container MUST express sharding, replication, time partitioning, placement, and quorum through the **L1 capability layer** of `003`, not as a new type hierarchy; the declaration MUST flow through the same declaration/validation path as any container.
- **FR-091**: Time-partition placement and replica **anti-affinity by label** MUST be supported (`004`); a partition's replicas MUST be spread per the declared anti-affinity label.
- **FR-092**: Range and aggregate queries spanning several partitions/shards MUST fan out over the relevant parts and merge into the correct ordered result, subject to the declared read consistency.

### Functional Requirements — observability

- **FR-100**: The engine MUST emit the declared time-series metric series — at least ingest rate/duration, query rate/duration, series count, part count, memtable/WAL size, compaction counts, label-index size, and retention/drop counts — with the `008` label set; declared-but-unemitted series are a defect.
- **FR-101**: The engine MUST track access counts, hits/misses where applicable, and operation duration labelled with type name and namespace (`003` FR-044) and per container, including the admin TSDB operations (delete, tombstone cleanup, snapshot) as distinct operations.

### Functional Requirements — conformance and Definition of Done

- **FR-110**: A **time-series conformance suite** MUST test every **Supported** capability with positive, negative, boundary, and out-of-order cases against a live server; mandatory cases MUST NOT be mock-only; it MUST run under `cargo test -p spacestorage-conformance --features <profile>`.
- **FR-111**: The suite MUST include **reference evaluation** for `range`, `aggregate_window`, `downsample`, and PromQL/MetricsQL queries (results compared against a reference PromQL evaluation over the same fixture), plus per-dialect protocol tests for FR-070–FR-074 and Prometheus routing, staleness, write-bound, and admin-lifecycle cases for FR-117–FR-121.
- **FR-112**: **Probes** for every **Out-of-scope-for-now** row MUST return explicit not-supported/not-implemented answers; silent success is a conformance failure.
- **FR-113**: A catalog/descriptor entry that overstates a time-series capability, encoding, data kind, or operation MUST fail conformance (`003` FR-049); the published capability table MUST match implementation and test status.
- **FR-114**: Extension-path tests MUST prove that registering the time-series additions (the `mergetree` layout, encodings, data kinds) leaves every pre-existing type descriptor and the baseline type count byte-for-byte unchanged (`003` FR-046).
- **FR-115**: The suite MUST cover **durability**: acknowledged appends are recovered after restart (WAL replay) (FR-080, FR-081).
- **FR-116**: The suite MUST cover **cross-protocol consistency**: the same series/samples are returned by the Prometheus, CQL, ClickHouse, and generic `TypeOp` surfaces for the same query.

### Functional Requirements — Prometheus routing, rollups, staleness, write-time bounds, and admin lifecycle

- **FR-117**: A Prometheus entrypoint MUST route every remote-write, remote-read, and query-API request to exactly one `timeseries` container through **declared, namespace-scoped routing rules** — one label-selector rule per container, evaluated in declaration order with **first match wins** — plus a **declared default container**. An unmatched request with no declared default MUST be refused naming the namespace and the missing route. The effective rule set and the container that served a request MUST be inspectable, and routing MUST NOT introduce a second schema or a second engine (FR-074). Rules that cannot be ordered unambiguously MUST be refused at declaration naming the conflicting rules.
- **FR-118**: Rollup/downsample output MUST be materialized **inside the same container** as ordinary samples carrying a **declared `resolution` label**, so a rollup sample never collides with a raw sample on `(series, ts)` and both stay independently readable. Declared rules MUST be applied by a **scheduled background job** running off the async worker pool (constitution Principle II) and MUST also be invocable **on demand** through `downsample` for one window. The resolution label name MUST be **reserved on the time-series write path for every write surface**: a container whose schema declares a field/label with that name MUST be refused at definition time, and an incoming series that already carries that label name MUST be refused naming the reserved label with nothing stored — so a rollup can never be made to collide with a raw series on `(series, ts)`. The label name MUST be configurable per container with a documented default (`resolution`). Rollup series MUST be visible identically through the Prometheus, Cassandra, ClickHouse, and generic `TypeOp` surfaces.
- **FR-119**: The engine MUST store Prometheus **stale markers** and honor Prometheus staleness semantics: an instant query uses a **default `5m` lookback** (configurable through the `002` FR-025 option precedence); a stale marker ends a series' contribution from its timestamp until a fresh sample arrives; markers MUST NOT appear in range-query results and MUST NOT contribute to any rollup or aggregation. A container without an explicit policy MUST use these defaults rather than silently ignoring markers.
- **FR-120**: The engine MUST enforce an accepted write timestamp range: the past bound is the **oldest retained partition**, and for a container with **no parts yet** (a fresh container, or memory mode) the bound is **`now − retention`** computed from the container's retention setting; a sample older than that bound is refused naming the range constraint. The future bound is **now + a configurable maximum skew, default `10m`**; a sample beyond it is refused the same way. Both bounds MUST be reported in the container description and applied uniformly by every write surface (generic `TypeOp`, Prometheus, Cassandra, ClickHouse). An out-of-range sample MUST NOT be silently stored or silently dropped.
- **FR-121**: The engine MUST expose the Prometheus **admin TSDB API** — `POST /api/v1/admin/tsdb/delete_series` (matchers plus optional time range), `PUT|POST /api/v1/admin/tsdb/clean_tombstones`, and `POST /api/v1/admin/tsdb/snapshot` — under `014` authorization, refused naming the operation and the missing right. Deletion MUST use the `013` tombstone mechanics (samples at or before the deletion time are hidden from every read surface; later samples for the same series are returned). Cleanup MUST reclaim deleted data and report the reclaimed volume. The snapshot MUST be a **consistent point-in-time artifact of the container** (its series and blocks readable back by the engine) with a documented layout; it MUST NOT be described or conformance-tested as a byte-identical Prometheus TSDB snapshot directory, and it MUST NOT be a shippable remote block (see Out-of-scope-for-now). All three operations MUST be WAL-recorded per FR-081 and observable per FR-101.

### Definition of Done (feature complete)

Feature work on the time-series engine for the complete-product profile is **done** only when all of the following hold:

1. Every **Supported** row in the time-series capability table has dedicated conformance coverage (positive, negative, boundary).
2. `timeseries`/`timeseries_segment` and the `mergetree` layout are registered through the `003` extension path with complete descriptors, and every pre-existing descriptor and the baseline type count are unchanged (FR-002, FR-114).
3. Append → range query returns exactly the ingested series/samples for a window, matching the test's ground truth, with label matchers resolved through the label inverted index (FR-020, FR-032).
4. Retention drops whole time partitions for pure time retention, with surviving data intact and the drop observable (FR-031, FR-050).
5. Downsampling/rollups, deduplication, and out-of-order handling each match their declared policy on fixtures (FR-051, FR-052, FR-053).
6. The **Prometheus** surface (remote write, remote read, HTTP query API) satisfies the wire contracts a stock Prometheus server and a stock Grafana Prometheus datasource use: a stock Prometheus completes remote write, remote read, and a dashboard-query sequence, the committed Grafana datasource request sequence is replayed successfully, and results match reference PromQL evaluations; a live Grafana UI run is not part of the gate (FR-070, FR-111).
7. The **Cassandra CQL** and **ClickHouse MergeTree SQL** surfaces map onto the same container, return the same samples, and refuse an inexpressible construct naming dialect + element (FR-071, FR-072, FR-074).
8. Generic `TypeOp` reachability from S3/WebDAV/Cassandra/ClickHouse is proven (FR-073).
9. Every acknowledged durable append survives a restart with WAL replay (FR-115).
10. Every **Out-of-scope-for-now** probe returns an explicit refusal; zero silent successes (FR-112).
11. Declared time-series metric series emit with `008` labels, and access accounting is labelled with type name and namespace (FR-100, FR-101).
12. No mandatory time-series test relies exclusively on mocks and no first-binary behavior, `017`, `019`, or `020` regressed (FR-075).
13. The published capability table accurately reflects implementation and test status (FR-113).
14. Container routing is deterministic: each remote-write/query is served by the first matching rule or the declared default, and a request with neither is refused naming the route; the rule set is inspectable (FR-117).
15. Rollups are materialized in the same container under the declared `resolution` label by the scheduled job and on demand, never collide with raw samples on `(series, ts)`, and are returned identically through every dialect (FR-118).
16. Stale markers are stored and honored: default `5m` lookback, staleness ends a series' contribution until a fresh sample, and no marker appears in a range result or an aggregate (FR-119).
17. Write-time bounds hold on every surface: samples older than the retained horizon or beyond the configured future skew are refused naming the range constraint, with zero silently stored (FR-120).
18. The admin TSDB API works under `014` authorization: deletion hides the series on every surface, cleanup reclaims and reports the volume, and the snapshot is a consistent point-in-time artifact verified by engine read-back — documented as narrower than a Prometheus TSDB snapshot directory (FR-121).

### Key Entities *(include if feature involves data)*

- **Time Series Container**: A container of type `timeseries` (L3) — the unit of lifecycle, retention, snapshots, and distribution; holds a schema (ts + value field[s]), a `partition_clustering` key, encodings, compression, a time partition interval, and retention.
- **Time Series Segment**: The `timeseries_segment` (L2) abstraction over an append segment plus `delta` (delta-of-delta) and `gorilla` encodings, holding samples for a bounded time range.
- **Series**: The identity (metric name + label set) hashed to a stable series id; the storage key of every per-series block.
- **Sample**: A timestamp (UTC ms) + value; the atomic unit of append, dedup, and out-of-order handling.
- **Series Block**: The column-oriented per-series row set (timestamps + values) with its selected encodings; the unit of encoding and random read.
- **Time Partition**: The physical, time-interval-bounded partition (default `1d`); the unit of retention drop and compaction input.
- **MemTable**: The in-memory, sorted write buffer; flushed to an immutable part on threshold/age.
- **WAL Record**: A durable log record for a sample, rollup materialization, deletion/tombstone, or retention/downsampling mutation, replayed on recovery.
- **Immutable Part (SSTable)**: An immutable sorted run holding series blocks, a label-index portion, an optional bloom, and a sparse index.
- **Label Inverted Index (Mergeset)**: The series-id ↔ label/value postings structure that resolves label matchers without a full scan.
- **Merge / Compaction Job**: A background merge of parts within/across partitions, run on the blocking pool.
- **Rollup / Downsample Rule**: A declared interval + aggregate function producing a coarser series.
- **Retention Policy**: The time-retention (partition-drop) and per-series TTL declaration.
- **Selector / Query**: A time-series selection and evaluation request (matchers, window, rollups, aggregations) in the baseline PromQL or an additive language form.
- **Value Encoding**: A registered per-field encoding (`delta` = delta-of-delta with zigzag varint, `delta1` = first-order delta, `gorilla`/xor, `dictionary`, `rle`, `plain`) with its data-kind applicability; `delta` keeps its `003` meaning and `delta1` is additive.
- **Native Histogram / Exemplar**: A typed histogram value field and an optional sample attachment carrying trace id, labels, and timestamps.
- **Prometheus Handler**: The own-port protocol handler implementing remote write/read and the HTTP query API.
- **CQL / MergeTree Mapping**: The dialect-specific mapping contract (partition key, clustering column, ordering, TTL, aggregation) onto the same container and engine.
- **Capability Table**: The authoritative three-status list of v1 time-series capabilities; owned by this feature; consumed by implementation, docs, and conformance.
- **Container Routing Rule**: A namespace-scoped label-selector rule bound to one container on the Prometheus entrypoint, evaluated in declaration order with first match wins, backed by a declared default container.
- **Resolution Level (rollup layer)**: The declared `resolution` label (configurable name, default `resolution`, reserved on every time-series write path) that distinguishes a materialized rollup series from the raw series in the same container, so both coexist without collision on `(series, ts)`.
- **Stale Marker**: A stored Prometheus staleness signal for a series that ends its contribution to instant queries until a fresh sample arrives; never returned in range results and never aggregated.
- **Deletion Tombstone / Snapshot Artifact**: The admin lifecycle objects: a per-series tombstone with a deletion time (hidden from reads, reclaimed by cleanup) and a consistent point-in-time artifact of the container used for snapshot and restore.

## Success Criteria *(mandatory)*

### Measurable Outcomes

- **SC-001**: **100%** of **Supported** capabilities have conformance coverage, and **100%** of their acceptance scenarios pass against a live reference deployment; **0** mandatory failures.
- **SC-002**: **100%** of `range`, `aggregate_window`, `downsample`, and PromQL/MetricsQL mandatory cases match their reference evaluation; **0** mismatches.
- **SC-003**: **100%** of durably acknowledged appends are recovered after restart via WAL replay; **0** lost acknowledged writes.
- **SC-004**: `retention_apply` drops **100%** of out-of-retention partitions for pure time retention while leaving surviving data intact; **0** surviving-data rewrites for a pure time drop.
- **SC-005**: The same series/samples are returned by **100%** of the mandatory surfaces (Prometheus, Cassandra CQL, ClickHouse MergeTree SQL, generic `TypeOp`) for the same query; **0** cross-dialect divergences on the Supported feature set.
- **SC-006**: **100%** of **Out-of-scope-for-now** probes return explicit refusals; **0** silent successes.
- **SC-007**: Registering the time-series additions leaves **100%** of pre-existing type descriptors and the baseline type count unchanged; **0** descriptor regressions.
- **SC-008**: The accepted rollup/aggregation set matches the documented set for **100%** of constructs; **100%** of unimplemented constructs are refused naming the dialect and the construct; **0** silent substitutions.
- **SC-009**: The Prometheus surface satisfies the wire contracts used by unmodified clients for the Supported feature set: **100%** of stock Prometheus remote-write/read and HTTP query API cases pass with **0** client-side changes, and **100%** of the committed Grafana Prometheus datasource request sequence replays successfully; a live Grafana UI run is **not** part of the gate.
- **SC-010**: **100%** of declared time-series metric series are emitted with required labels during an append/query/compaction workload; **0** declared-but-silent series.
- **SC-011**: **0** regressions in the `017` Redis dialect, the `019` S3 protocol, the `020` vector engine, or first-binary behavior.
- **SC-012**: The published capability table matches implementation and test status for **100%** of listed capabilities at release tag.
- **SC-013**: **100%** of Prometheus requests are served by the first matching routing rule or the declared default container, and **100%** of requests with neither are refused naming the route; **0** requests land silently in an unintended container.
- **SC-014**: **100%** of rollup samples carry the declared `resolution` label, **0** rollup/raw collisions exist on `(series, ts)`, **100%** of writes carrying the reserved label name are refused naming it, and **100%** of rollup series are identical across the four mandatory surfaces.
- **SC-015**: **100%** of staleness/lookback cases match a reference Prometheus evaluation with the default `5m` lookback, and **0** stale markers appear in range results or in aggregates.
- **SC-016**: **100%** of out-of-range samples (older than the retained horizon, later than now + skew) are refused naming the range constraint; **0** are silently stored or silently dropped.
- **SC-017**: **100%** of admin TSDB operations succeed under `014` authorization and are refused without it; deletion is visible on every surface, cleanup reports the reclaimed volume, and **100%** of snapshots are consistent point-in-time artifacts verified by engine read-back with **0** partially merged parts.

## Assumptions

- **Complete-product scope.** The time-series engine is not in the first binary (`016`); PostgreSQL/Redis first-binary obligations and the `017` Redis dialect are unchanged.
- **`003` is the inventory owner.** This feature implements `003`'s named time-series types and extends the inventory through the `003` extension path; it does not introduce a parallel hierarchy (constitution).
- **PromQL is the baseline semantics.** Prometheus-compatible behavior means the PromQL feature set and semantics are covered; exact wire/field names follow the Prometheus protobuf and HTTP API and the `002` dialect mappings, not an arbitrary different schema. The MetricsQL-class layer is additive.
- **Timestamps are UTC epoch milliseconds.** The container's ts field and every sample timestamp are milliseconds; sub-millisecond precision is out of scope for v1.
- **Series identity is name + labels, canonically hashed.** The series id is stable for identical label sets; label-set mutation is a new series, not an edit.
- **The `mergetree` layout is additive.** The `003` `lsm_tree` layout name and the baseline type count are preserved; `mergetree` is registered through the extension path and is the default layout for the time-series types.
- **Retention is partition-drop by construction.** The physical time partitioning is chosen so pure time retention is always a whole-partition drop.
- **Container options stay engine-owned.** `ContainerSchema` keeps its baseline `fields`-only shape; the `key`, partition interval, retention, write bounds, dedup rule, out-of-order window/policy, rollup rules, resolution label name, and lookback live in the engine's container options and are mirrored in the container description, never as new baseline descriptor fields (`003` FR-046).
- **Native histograms and exemplars are Supported** because the mandatory Prometheus protobuf carries them; a container opts into a histogram value field in its schema.
- **Distribution composes `004`/`012`.** Sharding/replication/partitioning/consistency reuse the L1 capability layer; placement, quorum, and ordering semantics are owned by `004`/`008`/`012` and are not redefined here.
- **Durability follows `013`.** WAL, fsync-on-blocking-pool, tombstone/TTL retention, and crash recovery follow the durability contract; this feature adds the time-series mutation records.
- **Observability follows `008`.** Metric names, labels, and the Four Golden Signals follow the observability feature; this feature guarantees the time-series series and counts exist with the required labels.
- **Protocols follow `002`.** New surfaces (a Prometheus handler) map onto the abstract type interface; a dialect never keeps a schema of its own (`003` FR-017a). The Prometheus handler is a new, own-port handler added through the expandable handler inventory (`002` FR-006).
- **Prometheus container binding is explicit and derived from `002`.** Because the Prometheus protocol carries no container selector, the "protocol's own container concept names a container inside the namespace" rule is satisfied by declared label-selector routing plus a declared default (FR-117); the alternative — a hidden implicit container — is rejected because it is untestable.
- **Namespace binding is credential-bound (derived, not a new decision).** A Prometheus session addresses exactly one namespace through its credential (`002` FR-009/FR-009a, `014` FR-001); no namespace appears in the request path or a tenant header, and reaching another namespace requires a different credential.
- **Rollups live in the container they summarize.** The declared `resolution` label is the rollup layer; a separate rollup container is not required, and the label keeps dedup, retention, and dialect visibility on the ordinary series path (FR-118).
- **The admin snapshot is narrower than upstream Prometheus.** It is a consistent point-in-time artifact of the container that the engine reads back, with a documented layout; byte-identical Prometheus TSDB snapshot directories and snapshot shipping as remote blocks are out of scope (FR-121).
- **Capacity limits are not fixed here.** Series-cardinality and capacity numbers stay owned by `015`/`007` and are enforced as named rejections per `005` FR-021; this feature states no numeric limit.
- **Cassandra and ClickHouse are mapping surfaces, not new engines.** They lower into the same operations and plan onto the shared executor (`005`); this feature owns their time-series mapping contract.
- **Allocator/metadata/tenancy follow `006`/`007`/`014`.** Container metadata lives in controller storage; per-namespace quotas and authz are enforced by `007`/`014`.
- **Encoding/compression changes are forward-only.** Historic blocks remain readable after a change (`003` FR-028); no background rewrite is required for correctness.
- **Cross-product feature parity, not identical wire format.** Parity for Prometheus is at the feature/semantics level token set, not a byte-for-byte copy of a foreign server's internals beyond the documented protobuf and HTTP API.

## Dependencies

- Multiparadigm type system, catalogs, descriptors, canonical representation, extension path (`specs/003-type-system`).
- Protocol drivers, dialect mappings, `TypeOp` emission, expandable handler inventory, one-protocol-per-port (`specs/002-protocol-drivers`).
- Query execution planner/executor, capability dispatch, timeout/quorum on every query, shared execution stack (`specs/005-query-execution`).
- Distribution/placement, partitioning, replication, anti-affinity, quorum (`specs/004-distribution-placement`).
- Internode fabric, clocks (HLC), quorum domain, ordering (`specs/012-internode-and-time`).
- Durability, WAL, fsync-on-blocking-pool, recovery, tombstones, snapshots/checkpoints, TTL, compaction (`specs/013-durability-and-recovery`).
- Control plane, membership, metadata storage (`specs/006-control-plane`, `specs/011-identity-membership`).
- Tenancy, authz, keys (`specs/007-tenancy-security`, `specs/014-authz-keys`).
- Observability metrics and labels (`specs/008-observability`).
- Migration and transforms for layout/mode change and re-encoding (`specs/010-migration-transforms`).
- Compatibility ceiling and limits (`specs/015-compatibility-and-limits`).
- MVP sequencing (`specs/016-mvp-and-nongoals`) — the time-series engine is not in the first binary.
- Redis dialect coverage (`specs/017-redis-dialect-coverage`) — MUST NOT regress.
- S3 protocol (`specs/019-s3-protocol`) — MUST NOT regress.
- Vector engine (`specs/020-vector-engine`) — MUST NOT regress.
- Runtime/CLI/admin surface (`specs/001-runtime-cli-api`).
- Migration and admin UI context (`specs/010`/`018`).

## Out of Scope

- First-binary delivery of any time-series engine slice (`016` unchanged).
- A **parallel** time-series type hierarchy or a second engine; all additions go through the `003` extension path; one engine serves every dialect.
- A dialect-private schema or a dialect-private execution engine; every dialect maps onto the same container and the shared executor (`005`).
- Prometheus alerting/recording **rule evaluation**, Alertmanager, Pushgateway, federation, remote-write v2 / OTLP ingestion, and Thanos/remote-block semantics (see Out-of-scope-for-now).
- Distributed tracing and logging stores (Tempo/Loki-class), forecasting/ML, and anomaly detection.
- Sub-millisecond timestamp precision.
- Redefining quorum, placement, replication, partitioning, or ordering semantics owned by `004`/`008`/`012`.
- Redefining WAL/fsync/ack contract, tombstone/TTL retention, or snapshot/PITR mechanics owned by `013` (this feature adds time-series mutation records and uses those mechanics).
- Metric series naming policy owned by `008` (this feature guarantees the time-series series exist with the required labels).
- Non-time-series protocol work, invoicing/billing export, and multi-process `spacestoraged` orchestration beyond existing runtime specs.
- Byte-identical compatibility with Prometheus's on-disk TSDB snapshot directory, and shipping a snapshot as a remote block; the snapshot artifact (FR-121) is a local, consistent point-in-time artifact of the container.
