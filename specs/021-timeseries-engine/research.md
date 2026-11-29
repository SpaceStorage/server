# Research: Time Series Engine (021)

Phase 0 decisions for `specs/021-timeseries-engine`. Every Technical Context item is resolved below; no `NEEDS CLARIFICATION` remains. The clarified FR-117–FR-121 are taken as given, and `specs/003-type-system` (inventory, extension path, codecs, storage layout), `specs/013-durability-and-recovery`, `specs/004-distribution-placement`, `specs/012-internode-and-time`, `specs/005-query-execution` and `specs/008-observability` are binding priors.

The Prometheus project is used as **wire/feature reference only**: its protobuf and HTTP API define compatibility, no source is vendored, and no third-party parser or TSDB is linked.

---

## R1 — Where the engine lives in the workspace

- **Decision**: Three new library crates: `crates/timeseries` (`spacestorage-timeseries`, the engine), `crates/codec` (`spacestorage-codec`, the encoding/compression registries that `003` `contracts/codecs.md` already names), and `crates/handler-prometheus` (`spacestorage-handler-prometheus`, the own-port adapter). All are linked into `spacestoraged`; there is no new binary or sidecar.
- **Rationale**: `003` R1 already places engine crates **below** `types`; the time-series engine is the same kind of crate and must not become a second type system. `003` assigns the codec registries to `crates/codec`, and `crates/codec` does not exist yet, so the owner named by the type system is created here rather than duplicated inside the engine. The handler is a separate crate for the same reason `crates/vector` is separate from `crates/handler-elasticsearch`: the wire adapter must not be a second engine.
- **Alternatives considered**: one mega-crate (`timeseries` + codecs + HTTP) — rejected: codecs are shared with every future type and `003` names the owner; putting the engine inside `crates/storage` — rejected: `storage` owns primitives and durability, not one type's semantics; adding Prometheus to an existing handler crate — rejected by protocol-per-port (constitution V).

## R2 — Registering the time-series inventory through the `003` extension path

- **Decision**: Add `crates/types/src/timeseries_inventory.rs` and `TypeCatalog::register_timeseries_extension()`. It inserts three descriptors: `timeseries` (L3 `StorageModel`, `schema_required = true`, `snapshot_capable = true`, operations `append|range|aggregate_window|downsample|retention_apply|last`), `timeseries_segment` (L2 `Abstraction`, `schema_required = true`, `snapshot_capable = false`, operations `append|range|downsample|last|compact`), and `mergetree` (L0 `StorageLayout`, no operations, not creatable by `Kind::StorageLayout.creatable() == false`). Add `L3Model::TimeSeries`; `L3Model::parse` maps **both** `"timeseries"` and `"timeseries_segment"` to it, because `validate_definition` resolves the container model through `L3Model::parse(desc.name)` and both descriptors are creatable kinds. `L0_CREATABLE`, `L0_NOT_CREATABLE` and every baseline descriptor stay untouched.
- **Rationale**: FR-001/FR-002/FR-114. Today `crates/types` contains no `timeseries` or `timeseries_segment` name at all — `003` names them in its contracts but the code catalog never registered them — so both must be new descriptors, not "inert names made real". `mergetree` cannot be added to `L0_NOT_CREATABLE` without changing `creatable_count_is_16` / the `L0_NOT_CREATABLE.len() == 5` assertion, so it is inserted as an extension descriptor with `Kind::StorageLayout`, which is already non-creatable. Mapping `timeseries_segment` to `L3Model::TimeSeries` keeps one model and one engine while making the L2 create path resolvable instead of failing with `UnknownType`.
- **Alternatives considered**: a second `L3Model::TimeSeriesSegment` variant — rejected: two model variants for one engine, and the segment container is the same model restricted to one partition group; mutating `lsm_tree` into `mergetree` — rejected by FR-114; storing the layout on `ContainerDefinition` — rejected: the baseline struct has only `type_name`, `mode`, `multi_active`, `schema`, `encryption`, and the plan forbids widening it (layout is an engine option, R3).
- **Known code touch**: `TypeCatalog::complete_product()` becomes base + vector + timeseries, and the existing 020 assertion `cat.len() == complete_product_base().len() + 2` becomes `+ 5`. The **baseline** count and the byte-for-byte descriptor comparison used by `ts_extension_isolation` are taken against `complete_product_base()` and are unchanged.

## R3 — LSM vs MergeTree coexistence and layout selection

- **Decision**: One engine, two **layout policies over the same primitives** (MemTable + WAL + immutable parts + label index + tombstones). `lsm_tree` is the size-tiered levelled policy already named by `003`; `mergetree` is the time-partitioned policy (`ORDER BY (series, ts)`, per-partition drop, per-partition merging) and is the **default** for `timeseries`/`timeseries_segment`. The chosen layout is a `TimeSeriesOptions.layout` field (engine-owned, persisted in `meta.json` and in the container description, never in `ContainerDefinition`). Changing layout on a non-empty container is refused in place and points at the `010` transform.
- **Rationale**: FR-002/FR-036/FR-114. Both policies write the same part format and use the same WAL, so "two layouts" is a policy switch, not a second engine. Keeping the layout out of `ContainerDefinition` avoids a baseline schema change and keeps `003`'s create path intact; the description still reports it.
- **Alternatives considered**: replacing `lsm_tree` — rejected by FR-114; separate engines per layout — rejected (parallel hierarchy); a layout field on `ContainerDefinition` — rejected (baseline struct change, R2).

## R4 — Physical part model and the storage key layout

- **Decision**: A **part** is an immutable, self-describing `SSB1` block container for one time partition and one level: per-series column blocks (timestamps; one column per value field; value-kind side streams), a label-index section, an optional bloom filter, a sparse series index, and a footer with offsets + checksum. Path: `<data_dir>/ns/<ns>/<container-id>/ts/<partition>/<level>-<seq>.part`, with `wal/<seq>.wal`, `idx/labels.idx` (the merged index snapshot), and `meta.json`. Part visibility is published through an `arc-swap`ed manifest; readers pin an `Arc` snapshot, so a merge is a manifest swap, never an in-place rewrite.
- **Rationale**: FR-035 and `003` `contracts/storage-layout.md` §2–§3 make `SSB1` + per-block pipeline mandatory; FR-033 requires column-oriented per-series blocks with recorded per-block encodings. One part per `(partition, level, seq)` is what makes retention a directory drop and merge a pure rewrite inside a partition.
- **Alternatives considered**: one file per series — rejected: thousands of files per partition and no per-part label index; a single mutable file per container — rejected: no immutable snapshots or crash-safe swaps; storing blocks only in WAL segments — rejected: no compression/encryption pipeline and no time pruning.

## R5 — Merge / compaction policy

- **Decision**: Size-tiered merge at L0 (merge when ≥ N parts of comparable size) and levelled merge at L1+ **within a partition**. Merges run on the bounded blocking pool, take an `Arc` manifest snapshot, write new parts, fsync them, then swap the manifest and only then delete inputs. A merge is idempotent and commutative for disjoint inputs (`merge(merge(a,b),c) == merge(a,b,c)` on the same sample set). Cross-partition merging is **not** part of pure time retention; a partition that is fully out of retention is dropped by removing its directory and swapping the manifest, never by rewriting survivors.
- **Rationale**: FR-031/FR-034/FR-050; constitution II. Partition-local merges keep the retention guarantee structural. Writing-then-swapping means a crash leaves either the old or the new manifest, never a half-merged state.
- **Alternatives considered**: global merge across partitions — rejected: it fights partition drop and would rewrite survivors; merge-in-place — rejected: no crash safety; merging on the async worker — rejected: stalls Tokio.

## R6 — Timestamp collision, dedup, and out-of-order resolution

- **Decision**: Every stored sample carries a deterministic **write ordinal** (WAL LSN). Within one `(series, ts)` the winner is selected by the configured rule: `last_write_wins` (default, highest LSN), `first_write_wins`, or `reject_newer` (the older sample wins and the newer is refused with a named duplicate reason). Dedup is applied at three places with one rule: MemTable insert, WAL replay (replay order = LSN order), and merge (only equal `(series, ts)` within the same series). Out-of-order samples inside the configured window are accepted into the overlapping part; merge then re-sorts by `(series, ts)` and applies the rule. A rollup sample is a **different series** because it carries `resolution`, so it can never collide with a raw sample on `(series, ts)`.
- **Rationale**: FR-052/FR-053/FR-118. Using the LSN rather than wall-clock arrival makes replay and merge deterministic and makes `last_write_wins` reproducible after a restart.
- **Alternatives considered**: wall-clock arrival order — rejected: not reproducible after replay; dedup only at read time — rejected: storage would grow without bound and merge would be ambiguous; dedup at merge only — rejected: a repeated write would be visible between flushes.

## R7 — Label inverted index (mergeset-like)

- **Decision**: Per part, an inverted index `label name → label value → roaring bitmap of series ids`, plus a forward dictionary `series id → canonical label set` (needed for collision detection and for `series` responses). The query-time view is the union of the part indexes plus the MemTable index; a matcher is compiled to a bitmap expression: `=` intersect, `!=` complement against the universe of series matching the other matchers, `=~` expand over matching label values then union, `!~` complement of that union. Regexes are **fully anchored** (`^(?:expr)$`), matching Prometheus semantics, and are compiled by the pure-Rust `regex` crate. The result reports `index_used`; when no index section exists for a label the matcher falls back to a scan and reports `index_used = false`.
- **Rationale**: FR-032/FR-024. A bitmap algebra is the mergeset behaviour the spec names, and the forward dictionary is what lets the engine answer `/api/v1/series` and detect a 64-bit id collision honestly. Anchoring is the documented Prometheus matcher rule; an unanchored match would silently change results.
- **Alternatives considered**: SQL-style `LIKE` matching — rejected: wrong semantics for `=~`; a B-tree over `(label,value)` — rejected: posting intersection is the access pattern, not range scans; storing only the hash and not the labels — rejected: no `series` API and no collision detection.

## R8 — Stable series id, canonical labels, and collisions

- **Decision**: Canonicalise a label set by sorting by label name (the label set already contains `__name__`), encoding each pair as `name \x00 value \xff`, and hashing the concatenation with the frozen 64-bit MurmurHash64A already present in `crates/types/src/l0.rs` (`hll_hash64`, seed `0xadc83b19`), exposed as a shared stable hash. The 64-bit id is the storage key of every per-series block. The full label set is stored next to the id; if an id is ever seen with a different label set the write is refused with `SeriesIdCollision { id }` rather than silently merging two series.
- **Rationale**: FR-020. Reusing the existing frozen hash avoids a second hash implementation and keeps determinism across ingest, replay and dialects. Sorting makes the id independent of label order in the request. Storing the label set is the only way to make a 64-bit key defensible.
- **Alternatives considered**: a 128-bit id — rejected: doubles every key and index entry for no measured need; xxhash/siphash — rejected: a second frozen hash to keep stable; hashing only the metric name — rejected: it is the label set that identifies a series.

## R9 — PromQL / MetricsQL lowering into `005`

- **Decision**: An in-house lexer, parser and AST, and a `lower` pass that produces `LogicalRequest::TimeSeriesQuery { container, op, args }` (and the existing `TypeOp` form where a dialect already emits it). Instant selectors become range-then-last with the lookback; range vectors become `range`; rollup/aggregation functions become `aggregate_window` or native eval kernels; `EngineKind::TsRange` / `EngineKind::TsAggregate` are added and `Ordering::ByTime` is the ordering guarantee. The planner prunes partitions from the time bounds and prunes series from the label index before execution. The accepted function/aggregation/operator matrix is fenced: anything outside it is refused as `UnimplementedConstruct { dialect, construct }`.
- **Decision (aggregation representation)**: The fence carries **18 aggregations** — the 12 baseline (`sum`, `avg`, `min`, `max`, `count`, `stddev`, `stdvar`, `topk`, `bottomk`, `quantile`, `count_values`, `group`) and the 6 MetricsQL-class additive ones (`median`, `any`, `limitk`, `sum2`, `geomean`, `zscore`). `crates/query::AggFn` keeps its five existing variants (`Count`, `Sum`, `Min`, `Max`, `Avg`) unchanged and gains `TopK { k }`, `BottomK { k }`, `CountValues { label }`, `Group`, `Stddev`, `Stdvar`, `Quantile { q }`, plus `Median`, `Any`, `LimitK { k }`, `Sum2`, `Geomean`, `ZScore`. `Aggregate { func: AggFn }` keeps its shape: parameters live **inside** the variants, not on the struct. The canonical `timeseries/aggregate_args` record gains optional `k` (selection arity for `topk`/`bottomk`/`limitk`), `limit` (an output-series cap, distinct from `k`), and `label` (the `count_values` label), alongside `fn` and `quantile`; the same `fn` string maps 1:1 onto an `AggFn` variant. This is an **additive** extension of the `005` seam: no existing variant changes meaning, the five current names keep their behaviour, and the six additive variants are reachable only through the additive layer (FR-062) and advertised only with conformance coverage.
- **Rationale**: FR-061–FR-064 and `002` FR-035. The spec forbids a protocol-private execution path, so PromQL must become a plan, not an executor. Fencing the matrix is what makes FR-063's "no silent substitution" testable.
- **Alternatives considered**: evaluating PromQL in the handler — rejected by FR-064; translating PromQL to SQL — rejected: interval functions and staleness do not lower to SQL cleanly, and it would bypass the time-series kernels; a third-party PromQL crate — rejected (R24).

## R10 — prompb wire compatibility and the accepted version range

- **Decision**: Implement the prompb wire types by hand over `bytes::Bytes` (varint, zigzag, length-delimited, fixed64/fixed32; no codegen). Support the wire version stock Prometheus actually sends — **`0.1.0`** on `X-Prometheus-Remote-Write-Version` (`prompb.WriteRequest` with labels, samples, exemplars and native histograms) and **`0.1.0`** on `X-Prometheus-Remote-Read-Version` (`prompb.ReadRequest` / `prompb.ReadResponse` carrying `QueryResult`) — both with snappy **block** compression. The accepted set is **`0.1.0` and an absent header**; a request declaring `2.0.0` (remote-write v2, a different message) or carrying an OTLP payload is refused as `UnsupportedWireVersion { protocol, version }`. Content types are the Prometheus ones (`application/x-protobuf`, `snappy`).
- **Rationale**: FR-070 and the capability table. `prost`/`prost-build` would introduce a build-time `protoc` binary (constitution I), and the message set is small and stable. Accepting exactly `0.1.0` plus the headerless case is what makes "unmodified Prometheus works" true; `2.0.0` is remote-write v2 and is explicitly out of scope.
- **Alternatives considered**: `prost` — rejected (build-time binary); a JSON mirror — rejected: not the Prometheus wire format; accepting any version and best-effort decoding — rejected: it would silently accept 2.0 garbage.

## R11 — Staleness markers and lookback

- **Decision**: Store Prometheus' stale NaN (`0x7ff0000000000002`) as a first-class sample kind `Stale` rather than as an ordinary value. An instant query at `t` selects the newest non-stale sample in `[t - lookback, t]` (default `5m`, configurable through the `002` FR-025 option precedence). A stale marker ends the series' contribution from its timestamp until a fresh sample arrives. Range results and every aggregate/rollup skip marker samples. A marker is still WAL-recorded and still counts for retention.
- **Rationale**: FR-119/FR-061. A distinct kind prevents a stale marker from ever being formatted as a huge negative number or summed. The lookback window is per query, so the same stored data answers a 5m and a 10m lookback correctly.
- **Alternatives considered**: dropping markers on ingest — rejected: the series must stop contributing at the marker time, and the marker is the only signal; encoding staleness as `NaN` only — rejected: indistinguishable from a real NaN value and easy to leak into results.

## R12 — Prometheus container routing

- **Decision**: Entrypoint configuration `protocols.prometheus.routing { default_container, rules[] }`, where each rule is `{ container, selector }` and `selector` is a Prometheus label selector. Routes are **namespace-scoped** (the session's credential binds the namespace; no namespace in path or header). Remote write is evaluated **per series**; a `WriteRequest` whose series resolve to different containers is refused as `AmbiguousRoute { namespace, series }` because FR-117 requires exactly one container per request. Remote read and query API requests are evaluated against the request's selectors; first matching rule in declaration order wins, otherwise the declared default; no match and no default is `RouteNotFound { namespace }`. Two rules with the same canonical selector but different containers, or any pair whose declaration order the engine cannot resolve deterministically, are refused at declaration naming both rules. The effective rule set and the serving container are exposed in the container/entrypoint description and in `spacestorage_timeseries_routing_rules`.
- **Rationale**: FR-117/SC-013. The Prometheus protocol carries no container selector, so routing is the only honest binding mechanism; "first match wins" is deterministic and inspectable. Refusing an ambiguous write is safer than splitting a request across containers, which would break the one-container promise.
- **Alternatives considered**: a header or path namespace — rejected by `002`/`014` and the spec Assumption; last-match-wins — rejected: declaration order is the documented rule; silently picking the first series' container — rejected: that is a silent unintended route.

## R13 — Rollup materialization and scheduling

- **Decision**: A `RollupRule { source_matchers, interval, functions[], resolution }` produces ordinary samples in the **same container** whose label set is the source labels plus `resolution = <interval>` (the declared label name, default `resolution`). Because the label set differs, the series id differs, so a rollup sample never collides with a raw sample on `(series, ts)`. The scheduled job runs on the `job_driver` tick, processes only closed windows up to a per-rule watermark, and is idempotent at `(series, ts, resolution)`. `downsample { from, to, interval, fns, resolution }` forces one window on demand through the same path. The `resolution_label` name is **reserved on the time-series write path for every write surface**: a container whose schema declares a field/label with that name is refused at definition time naming the conflict, and an incoming series that already carries that label name is refused as `ReservedLabel { label }` with nothing stored. The ingest check sits at the **same single write choke point as FR-120's bounds gate**, so no surface can bypass it and a rollup can never be made to collide with a raw series on `(series, ts)`.
- **Rationale**: FR-118/FR-051/SC-014. Reusing the ordinary sample path means every dialect sees rollups without special code, and retention/TTL/dedup apply uniformly. A watermark makes a re-run safe and a crash recoverable.
- **Alternatives considered**: a separate rollup container — rejected by FR-118 and the spec Assumption; rewriting raw samples to coarser ones — rejected: destroys raw reads; a rule that overwrites the metric name only — rejected: a `__name__` change would still collide on `(series, ts)` if the rest of the labels matched.

## R14 — Write-bound enforcement

- **Decision**: One choke point `write_bounds.rs` called by **every** write surface (generic `TypeOp`, Prometheus remote write, CQL, ClickHouse) before anything reaches the MemTable or WAL. Past bound = start of the oldest retained partition, or `now - retention` when the container has no parts yet (fresh or memory-mode container); future bound = `now + max_future_skew` (default `10m`). Time comes from the `clocks` seam with an injectable source so conformance is deterministic. An out-of-range sample is refused with `TimestampOutOfRange { ts, oldest, newest }` and nothing is stored. The reserved-rollup-label refusal (R13) is checked at this **same** choke point, so bounds and label reservation are one gate, not two. The out-of-order window is a **separate** gate inside the retained horizon; it never widens the retained horizon.
- **Rationale**: FR-120/FR-053/SC-016. A single choke point is the only way to prove "uniformly by every write surface". Separating the two gates prevents an OOO window from resurrecting expired data.
- **Alternatives considered**: per-surface checks — rejected: a new surface would silently escape; clamping the timestamp — rejected by "never silently stored"; dropping the sample — rejected by "never silently dropped".

## R15 — Admin snapshot artifact

- **Decision**: `POST /api/v1/admin/tsdb/snapshot` produces a **container snapshot artifact**: a manifest (`snapshot/<id>/manifest.json`) listing the live parts, the WAL high-water LSN, the container definition and engine options, and the label-index snapshot, plus the referenced part files (hard-linked or copied) in the snapshot directory. The point-in-time bound is the manifest swap plus WAL replay to the recorded LSN. The engine can open the artifact and read every series/sample back. It is explicitly **not** a Prometheus TSDB directory and **not** a remote block; the description and the capability table say so. Serialization runs on the blocking pool.
- **Rationale**: FR-121/SC-017 and the spec Assumption. A manifest over immutable parts is consistent without stopping writes, and it is restorable by the engine. Claiming byte-identity with upstream would be false.
- **Alternatives considered**: copying the live directory file-by-file — rejected: WAL and manifest can disagree mid-copy; a stop-the-world lock — rejected: unacceptable for a live container; emitting a Prometheus block — rejected: out of scope.

## R16 — Durability over `013`

- **Decision**: Mutations are appended with `DriveWal::append_durable(container_id, stamp, WalRecordType::Put, payload, data_key)`; the payload is engine-tagged (`TSW1` magic + op + version + body) and parsed by the engine. There is **no** `WalRecordType` enum change (precedent: `crates/vector/src/persistence.rs` logs engine operations as `Put`). Sample, rollup, tombstone and retention mutations all produce records. The durable ack's LSN is the write ordinal used by dedup. Replay reads records in LSN order, applies them to the MemTable, flushes, then truncates the covered prefix. Memory-mode containers make no durability claim.
- **Rationale**: FR-080/FR-081/FR-083/FR-115 and constitution II. Using the existing enum and the existing `append_durable` keeps one durability contract; tagging the payload keeps the engine's records distinguishable without a storage-crate change. LSN-as-ordinal makes replay and merge agree.
- **Alternatives considered**: a new `WalRecordType::TimeSeries` — rejected: a storage-enum change for no semantic gain; JSON-only WAL payloads without a magic — rejected: replay could not tell engine records from other types' `Put`s; fsync on the async worker — rejected by constitution II.

## R17 — Async / blocking model and in-memory concurrency

- **Decision**: Public operations are async. MemTable insert is a short `parking_lot` critical section never held across `.await`; writes to one partition group are serialized by a per-group writer lock so the WAL order and the MemTable order agree. Queries pin an `Arc` manifest and read immutable parts without locks. Merge, retention drop, rollup materialization, label-index rebuild, snapshot serialization and fsync run on the bounded blocking pool, and each carries its own blocking-pool assertion in conformance (not only the fsync/merge/retention/snapshot path). Manifests swap with `arc-swap`.
- **Rationale**: Constitution II and FR-034/FR-118. A pinned manifest is what makes a query see either the pre-merge or the post-merge world, never a partial one. Serializing one partition group keeps dedup deterministic without a global lock.
- **Alternatives considered**: a global `RwLock` over all data — rejected: readers would block merges; lock-free multi-writer per group — rejected: dedup would need a CAS loop over a sorted structure; `tokio::spawn_blocking` per sample — rejected: unbounded task churn.

## R18 — Distribution over `004` / `012`

- **Decision**: Time partitioning, partition placement, replica anti-affinity by label, write/read quorum and fan-out are expressed through the L1 capability layer and executed by `004`/`012`. The engine exposes partition-scoped reads/writes and a merge of ordered per-shard results; it does not define placement or quorum. The multi-node conformance gate uses the existing in-process/live-TCP harness.
- **Rationale**: FR-090–FR-092/FR-082 and constitution VII/VIII/XII. Re-implementing placement here would redefine `004`/`012` and break the single-stack property.
- **Alternatives considered**: a time-series-specific shard map — rejected: a parallel placement model; a single-node-only gate — rejected by US6/SC targets.

## R19 — CQL and ClickHouse mapping surfaces

- **Decision**: Both dialects are thin adapters in their existing crates. CQL: a table per container, partition key = series identity or a declared time bucket, clustering column = `ts`, range by clustering time, `USING TTL` maps to the per-row TTL, consistency levels map to `004`/`012`. ClickHouse: `ENGINE = MergeTree() PARTITION BY <time expression> ORDER BY (series, ts)`, `WHERE ts BETWEEN …`, `GROUP BY`, `date_trunc`/interval aggregation, `TTL … DELETE`. Both lower into the same operations and the same plan; an inexpressible construct is refused naming dialect + element.
- **Rationale**: FR-071–FR-074/FR-116. The mapping is the contract; the storage stays one engine. Refusal by name is required because a silent downgrade would make cross-dialect identity unprovable.
- **Alternatives considered**: implementing CQL/ClickHouse semantics natively — rejected: a second engine per dialect; accepting every construct and approximating — rejected by FR-074.

## R20 — Observability and the capability artifacts

- **Decision**: Add `db_ts_*` series (`series`, `parts`, `memtable_size_bytes`, `wal_size_bytes`, `compaction_total`, `compaction_duration_seconds`, `label_index_size_bytes`, `retention_dropped_partitions_total`, `retention_dropped_bytes_total`, `ingest_samples_total`, `ingest_duration_seconds`, `queries_total`, `query_duration_seconds`) and `spacestorage_timeseries_*` per-container access/hit/miss/duration series, additively, with the `008` label set. Ingest and query therefore each expose both a rate and a duration histogram (FR-100). LSM-generic counters keep using the existing `db_lsm_*` names (`db_lsm_compaction_total` is singular), so the new family mirrors that style rather than inventing a plural. `crates/query` answers catalog-driven capability questions for types that register an op set; the `NotSupported` fallback stays for types without one (`017` Redis, PostgreSQL, Elasticsearch) and remains asserted by the regression fence. The capability table has the spec's three statuses (**Supported / Mapped / Out-of-scope-for-now**) and ships as `artifacts/timeseries-capability-table.{md,json}` generated from the spec table plus conformance results.
- **Rationale**: FR-100/FR-101/FR-007/FR-113/SC-010/SC-012 and constitution X. `Mapped` is a protocol-surface status, not a weaker `Supported`, so it must be a distinct value rather than reusing 020's two-status schema. Generation from test status prevents drift.
- **Alternatives considered**: reusing 020's two statuses — rejected: the spec defines `Mapped` for dialects and it is load-bearing; hand-maintaining the table — rejected: it drifts and an overstated row is a defect.

## R21 — Conformance strategy (the merge gate)

- **Decision**: A live time-series suite in `crates/conformance` (`ts_*` modules) under `cargo test -p spacestorage-conformance --features complete-product`: every Supported row positive/negative/boundary/out-of-order; an in-memory ground-truth model for `range`/`aggregate_window`/`downsample`; reference PromQL evaluation fixtures; per-dialect protocol tests and cross-dialect identity; routing/staleness/write-bound/admin lifecycle; retention/dedup/OOO/rollup; restart/WAL replay; Out-of-scope probes; extension-path isolation; capability-matrix audit; multi-node distribution. Mandatory cases are not mock-only.
- **Rationale**: FR-110–FR-116/SC-001–SC-017 and `003` R22. The reference fixtures are our oracle, so the accepted-function matrix must be pinned before implementation.
- **Alternatives considered**: mock-only tests — rejected by FR-110; a fixed hand-written case list — rejected: the catalog should generate the matrix.

## R22 — Complete-product gating and non-regression

- **Decision**: The engine, the codec crate and the Prometheus handler are complete-product only. `HANDLER_NAMES` gains `"prometheus"`; `DialectProfile::protocol_handlers()` is **split** so `HandlersComplete` keeps the current eight and `CompleteProduct` adds `prometheus`; `HandlerBuildSet` gets a `CP_ONLY_REQUIRED` slice for `CompleteProduct` because `HC_REQUIRED` is shared with `HandlersComplete`. `FirstBinary` forbids the new handler. `017`, `019`, `020` and every existing handler test stay untouched.
- **Rationale**: FR-075 and the spec Assumption. Sharing `HC_REQUIRED` between `HandlersComplete` and `CompleteProduct` means adding Prometheus there would silently change `HandlersComplete`; splitting is the only correct additive change.
- **Alternatives considered**: adding Prometheus to `HC_REQUIRED` — rejected: it changes the `HandlersComplete` profile; gating by a runtime flag — rejected: the profile is compiled into the binary, and a hidden handler would be a capability overstatement.

## R23 — Error taxonomy

- **Decision**: Named, stable errors for: timestamp out of range (naming the bound), invalid metric/label name (naming the element), invalid regex (naming the matcher), unknown/unsupported operation or `TypeOp` (naming type + operation), unimplemented PromQL/MetricsQL construct (naming dialect + construct), dialect cannot express a construct (naming dialect + element), ambiguous/absent route (naming namespace and conflict/route), rollup `resolution` conflict (naming the schema field at definition time, or the reserved label on ingest on any write surface), duplicate policy rejection, series-id collision, an encoding that does not cover a field's data kind (`EncodingNotApplicable { encoding, data_kind, applicable }`, mirroring `003` `codecs.md` and listing the alternatives), admin right missing (naming operation + right), unsupported remote-write/read version, and every Out-of-scope-for-now capability. No refusal returns success.
- **Rationale**: FR-006/FR-024/FR-063/FR-074/FR-117/FR-118/FR-120/FR-121/FR-112 and SC-006/SC-008/SC-016. Each refusal must identify the offending element so conformance can assert it.
- **Alternatives considered**: one generic `Invalid`/`NotSupported` — rejected: it cannot satisfy the named-refusal criteria.

## R24 — Dependency and codec choices

- **Decision**: Add pure-Rust `snap` (snappy block), `lz4_flex` (block LZ4) and `structured-zstd` (zstd frames, levels 1–11, default 3; the codec `003` already names), plus `regex` for anchored `=~`/`!~` matching. Everything else is in-house: prompb wire codec, PromQL/MetricsQL lexer/parser/AST, Gorilla/`delta`/`delta1`/dictionary/RLE encoders, the part format, and the label index. `crates/codec` freezes encoding and codec ids, owns the `SSB1` header assembly, and carries the golden-vector and `decode(encode(x)) == x` property obligations from `003`.
- **Rationale**: Constitution I (pure Rust only) and FR-040/FR-041. `regex` is pure Rust with no `-sys` dependency, and hand-rolling RE2 syntax is a correctness risk that would leak into matcher semantics. `003` fixes the codec names and levels, so they are not re-litigated here.
- **Alternatives considered**: `zstd`/`zstd-sys` — rejected (C); `prost`/`prost-build` — rejected (`protoc`); third-party PromQL/TSDB crates — rejected (foreign evaluation semantics we must own); an in-house regex engine — rejected: disproportionate risk for matcher compatibility.
- **Note on encodings**: `003` fixes `delta` as **delta-of-delta with zigzag varint**, and that id keeps its meaning unchanged — it is the encoding the `l3-timeseries.def` `ts` field uses. 021 adds **one new id**, `delta1` (first-order zigzag varint differences for strictly increasing timestamps that do not benefit from second-order differencing), through the `003` extension path. Both are Supported and round-trip-lossless. There is no `delta-of-delta` id of its own and no baseline id changes meaning; the baseline descriptor set and count stay untouched (FR-003/FR-040/FR-114).

## R25 — Time-partition semantics

- **Decision**: A partition id is `floor(ts / interval)` in UTC (rendered as `epoch:<n>` on disk, with a `YYYY-MM-DD` alias for `1d`), interval default `1d`, configurable per container. A partition covers `[start, start + interval)`; boundaries are UTC and DST-free. A late sample inside the retained horizon but in an already-dropped partition is out of range (FR-120); a late sample inside the out-of-order window may open a new part in its partition. Rollup windows align to the partition grid when the interval divides the partition interval, otherwise to the Unix epoch. Retention drops a partition only when its entire range is older than the retention horizon.
- **Rationale**: FR-022/FR-031/FR-050/FR-118. A numeric epoch id is unambiguous and cheap to compare; the date alias is only for human inspection. Dropping only fully expired partitions is what makes "no surviving-data rewrite" true.
- **Alternatives considered**: month-based partitions — rejected: variable length and ambiguous boundaries; local-time partitions — rejected: DST would make the grid non-monotonic; dropping partially expired partitions — rejected: it would delete retained data.

---

## Resolved Technical Context summary

| Item | Resolution |
|---|---|
| Language/Version | Rust 1.88, edition 2024 (workspace `Cargo.toml`) |
| New crates | `crates/timeseries`, `crates/codec`, `crates/handler-prometheus` — R1 |
| Inventory growth | new `timeseries` (L3), `timeseries_segment` (L2), `mergetree` (L0 layout); baseline untouched — R2 |
| Layouts | `lsm_tree` (size-tiered) and `mergetree` (time-partitioned, default) over one primitive set — R3 |
| Part format | `SSB1` per `(partition, level, seq)`, per-series column blocks, label index, bloom, sparse index, footer — R4 |
| Merge | size-tiered L0 + levelled L1+ inside a partition, write-then-swap, blocking pool — R5 |
| Dedup / OOO | deterministic write ordinal (LSN); `last_write_wins` default; three-rule dedup at insert/replay/merge — R6 |
| Label index | per-part roaring postings + forward label dictionary; anchored regex; `index_used` — R7 |
| Series id | frozen 64-bit MurmurHash64A over canonical ordered labels, label set stored for collisions — R8 |
| PromQL | in-house lexer/parser/AST → `LogicalRequest::TimeSeriesQuery`, `EngineKind::TsRange/TsAggregate`, `Ordering::ByTime` — R9 |
| prompb | in-house wire codec; remote write/read `0.1.0` (or absent header) + snappy block; `2.0.0`/OTLP refused — R10 |
| Staleness | stale-NaN sample kind + default `5m` lookback, never returned/aggregated — R11 |
| Routing | namespace-scoped ordered selector rules + declared default; ambiguity refused — R12 |
| Rollups | same container, `resolution` label, watermark job + on-demand `downsample` — R13 |
| Write bounds | single choke point shared with the reserved-label check: oldest retained partition (else `now - retention`) … `now + 10m` skew, injectable clock — R14 |
| Snapshot | consistent container artifact (manifest + parts + LSN), engine read-back, not a TSDB dir — R15 |
| Durability | `DriveWal::append_durable` with `WalRecordType::Put` + engine-tagged payload, LSN as ordinal — R16 |
| Concurrency | short MemTable lock, per-group writer, `Arc` manifest + `arc-swap`, blocking pool for IO/merge/rollup/index-rebuild/snapshot — R17 |
| Distribution | L1 knobs over `004`/`012`, existing multi-node harness — R18 |
| Dialects | CQL and ClickHouse MergeTree adapters into the same ops/plan, named refusals — R19 |
| Observability | additive `db_ts_*` (ingest/query rate **and** duration) + `spacestorage_timeseries_*`; three-status artifact — R20 |
| Conformance | live `ts_*` suite, ground truth, per-dialect, OOS, isolation, durability, multi-node — R21 |
| Gating | complete-product only; `HANDLER_NAMES` + split profile lists; no first-binary/`017`/`019`/`020` regression — R22 |
| Errors | named refusals for every gate — R23 |
| Deps / codecs | `snap`, `lz4_flex`, `structured-zstd`, `regex`; in-house prompb/PromQL/encoders; frozen codec ids — R24 |
| Partitions | UTC `floor(ts/interval)`, `[start,end)`, whole-partition drop only — R25 |
