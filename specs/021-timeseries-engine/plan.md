# Implementation Plan: Time Series Engine (LSM/MergeTree + Prometheus-Compatible Ingestion and Query)

**Branch**: `021-timeseries-engine` | **Date**: 2026-11-29 | **Spec**: [spec.md](spec.md)

**Input**: Feature specification from `specs/021-timeseries-engine/spec.md` (clarified 2026-11-29, session C1–C5 + derived D1/D2; no open `[NEEDS CLARIFICATION]`). FR-001–FR-121, the three-status capability profile, and Definition of Done items 1–18 are authoritative. `specs/003-type-system` owns the type inventory and the extension path (`FR-045–FR-049`); this feature implements the time-series names `003` already declares and extends the inventory additively. **Complete-product** feature, **not** in the first binary (`016` unchanged).

## Summary

Turn the inert time-series names of `003` — `timeseries` (L3), `timeseries_segment` (L2), the `lsm_tree` layout, the `memtable`/`sstable`/`wal`/`append_segment` primitives, and the `timeseries`/`timeseries_segment` canonical payloads — into a **working time-series engine**: an in-memory MemTable, a durable WAL, immutable time-partitioned parts, a mergeset-like label inverted index, background merge/compaction, partition-drop retention, deduplication, out-of-order windows, and materialized rollups. A new L0 layout `mergetree` (time-partitioned, `ORDER BY (series, ts)`, per-partition drop) is registered through the `003` extension path and becomes the **default** layout for the time-series types; the baseline `lsm_tree` layout becomes real and stays selectable. Baseline descriptors and the baseline type count are untouched (FR-002, FR-114).

It is delivered as a new engine crate `crates/timeseries`, assembled **behind** the existing `003` abstract datatype interface (no parallel type hierarchy), plus the shared codec crate `crates/codec` that `003`'s `codecs.md` already names as the owner of the encoding/compression registries. Every query language surface is lowered into the shared `005` planner/executor: the engine only supplies native operations (registered as capability descriptors), never a protocol-private execution path (FR-064).

Four protocol surfaces reach the same engine and the same container: a mandatory **Prometheus** handler on its own port (remote write/read over prompb + snappy, the HTTP query API, the admin TSDB API, and declared label-selector container routing), a **Cassandra CQL** mapping surface, a **ClickHouse MergeTree SQL** mapping surface, and generic **`TypeOp`** from S3/WebDAV/Cassandra/ClickHouse. `crates/query` answers capability questions from the registered operation set for types that have one (time-series included); the `TypeOp → NotSupported` fallback stays for types without a registered op set (`017` Redis, Elasticsearch, PostgreSQL) and remains asserted by the regression fence.

Correctness is measured, not asserted: a **time-series conformance suite** in `crates/conformance` compares `range`, `aggregate_window`, `downsample`, and PromQL results to reference evaluations and to an in-memory ground-truth model, and proves retention, dedup, out-of-order, staleness, write bounds, routing, rollups, admin lifecycle, cross-dialect identity, extension isolation, and restart durability.

## Technical Context

**Language/Version**: Rust edition 2024, `rust-version` 1.88 (workspace `Cargo.toml`). Same Cargo workspace as `001`–`022`. Tokio async/await throughout.

**Primary Dependencies** (all pure Rust; no `*-sys`, no C-backed crate, no `protoc` — constitution I):
- New runtime deps: `snap` (snappy block format, used by Prometheus remote write/read and by the `snappy` codec), `lz4_flex` (block LZ4 for the `lz4` codec — added by this feature's dependency task; it is not currently in any `Cargo.toml`), `structured-zstd` (pure-Rust zstd frames, the codec `003` `contracts/codecs.md` already names, levels 1–11, default 3), and `regex` (pure Rust, anchored `=~`/`!~` label matching — Prometheus matcher semantics, R24). Reused workspace deps: `roaring` (posting lists), `parking_lot` (in-memory critical sections), `arc-swap` (atomic part-manifest swap), `serde`/`serde_json`, `bytes`, `uuid`, `rand`/`getrandom`, `crc32fast`.
- **In-house, no dependency**: the prompb protobuf wire codec (varint/wire-type reader+writer over `bytes::Bytes`, no codegen), the PromQL/MetricsQL lexer+parser+AST, the Gorilla / `delta` (delta-of-delta) / `delta1` (first-order) / dictionary / RLE encoders, and the mergetree part format. Rejected: `prost`/`prost-build` (build-time `protoc` binary), `prometheus-*`/`promql-parser`/`metricsql` crates (they carry their own TSDB or fork evaluation semantics we must own), `zstd`/`zstd-sys` (C).
- Existing crates reused at the seam: `spacestorage-types` (`TypeDescriptor`, `OperationSpec`, `TypeCatalog`, `ContainerCatalog`, `ValueDomain`, canonical registry), `spacestorage-storage` (`DriveWal`, `WalRecord`, `DurableAck`, `SyncMode`, `ContentStore`, `definitions`), `spacestorage-query` (`PlannerEngine`, `LogicalRequest`, `QueryOptions`, capability seam), `spacestorage-compat` (`ProtocolId`, `ProtocolFamily`, `DialectProfile`, classify matrix), `spacestorage-protocol-core` (HTTP request-line helpers, signature peek, namespace binding, option bag), `spacestorage-observability` (`Registry`, `SeriesSnapshot`, label set, frozen metric families), `spacestorage-placement`/`spacestorage-replication`/`spacestorage-internode` (partition placement, anti-affinity, quorum, fan-out), `spacestorage-crypto` (`aes_gcm`/`chacha` AEAD, `KeyAuthority`), `spacestorage-clocks` (`DomainClock`, HLC), `spacestorage-tenancy`/`spacestorage-authz` (namespace quotas, admin rights), `spacestorage-controlplane` (container metadata), `spacestorage-migrate` (010 transforms for re-encoding/layout change). `spacestorage-codec` is **new**, not reused; it is created here because `003` `contracts/codecs.md` already names `crates/codec` as the registry owner.

**Storage**: Time-series content lives on the shared `003`/`013` storage path, under the existing on-disk arrangement (`<storage.data_dir>/ns/<namespace>/<container-id>/`): `wal/<seq>.wal`, and for this engine `ts/<partition-id>/<level>-<seq>.part` plus `idx/labels.idx` and `meta.json`. A part is a self-describing `SSB1`-headed block container (per `003` `contracts/storage-layout.md` §2): per-series column blocks (timestamps, values, kind/tombstone side streams), the part's label-index section, an optional bloom filter, a sparse series index, and a footer. The fixed pipeline `encode(per field) → assemble → compress(per block) → encrypt(per block, AEAD) → store` is mandatory (FR-035). Durability is `013`'s: WAL records tagged by the engine, fsync and durable-ack waits on the dedicated blocking pool, replay on boot, `content` for memory-mode. Container metadata (schema, options, routing-independent) lives in controller storage (`006`/`007`); the Prometheus entrypoint's routing rules are entrypoint configuration, not container metadata.

**Testing**: `cargo test -p spacestorage-conformance --features complete-product` is the merge gate (FR-110). New modules: live in-process/live-TCP time-series capabilities (positive/negative/boundary/out-of-order), in-memory ground truth for `range`/`aggregate_window`/`downsample`, reference PromQL evaluation fixtures, per-dialect protocol tests (Prometheus, CQL, ClickHouse, generic `TypeOp`), routing/staleness/write-bound/admin-lifecycle cases (FR-117–FR-121), extension-path isolation proving pre-existing descriptors and the baseline count are byte-for-byte unchanged (FR-114), restart/WAL-replay durability (FR-115), cross-protocol identity (FR-116), out-of-scope probes (FR-112), capability-table audit (FR-113). Unit tests per crate module (`crates/timeseries`, `crates/codec`, `crates/handler-prometheus`), plus codec golden vectors and `decode(encode(x)) == x` property tests.

**Target Platform**: Linux x86_64/aarch64 servers (primary), macOS for development.

**Project Type**: Cargo workspace extension — three new crates (`crates/timeseries` engine, `crates/codec` shared codecs, `crates/handler-prometheus` protocol adapter), plus additive surfaces in `types`, `query`, `compat`, `protocol-core`, `observability`, `handler-cassandra`, `handler-clickhouse`, `handler-s3`, `handler-webdav`, `node`, `release-profile`, `config`, `conformance`. No new daemon binary; one new entrypoint handler name.

**Performance Goals**: ingest and query throughput are bounded by MemTable/WAL group commit and by part-level pruning; compaction, rollup materialization, snapshot serialization and label-index rebuild run on the bounded blocking pool so Tokio workers never stall (constitution II, FR-034/FR-118). Interval functions evaluate over blocks in time order with a single pass per series window. Concrete numeric ceilings (ingest samples/s, p95 query latency on the conformance fixture, compaction bytes/s, memory-mode overhead) are **pinned at `/speckit-tasks`** and recorded in `tasks.md`, not invented here.

**Constraints**: DB request work MUST NOT block Tokio worker threads; fsync and durable-quorum waits use the `013` blocking pool and the `013` contract, never an in-memory write alone (FR-080). Retention MUST be a whole-partition drop for pure time retention — no surviving-data rewrite (FR-031/FR-050). Rollups live in the **same container** under a declared `resolution` label (FR-118) and never collide with raw samples on `(series, ts)`. Staleness markers are stored but never returned in range results and never aggregated (FR-119); `honor_markers` is an engine-owned option (FR-022). Write timestamps are bounded by the retained horizon — oldest retained partition, or `now - retention` when the container has no parts yet — and `now + max_future_skew` (default 10m) on **every** write surface (FR-120). Every query carries a timeout and a quorum level (`005` FR-023/FR-024, `004`); Prometheus supplies them via session/server defaults. Every new inventory item registers additively through the `003` extension path; unknown operations are refused naming type + operation before data is touched (FR-006). First binary, `017` Redis, `019` S3 and `020` vector MUST NOT regress (FR-075).

**Scale/Scope**: 6 operations (`append`, `range`, `aggregate_window`, `downsample`, `retention_apply`, `last`), 6 encodings including `plain` (`delta` = `003` delta-of-delta, `delta1` = first-order, `gorilla`, `dictionary`, `rle`, `plain`), 4 codecs, 2 layouts over one primitive set, 1 label index, PromQL baseline + MetricsQL-class additive set, 4 protocol surfaces, rollup scheduling, retention/TTL, dedup/out-of-order policies, admin lifecycle (delete/clean/snapshot), distribution knobs, `db_ts_*` observability, and the capability artifacts. Roughly 20–35k net new lines across `crates/timeseries` (~15–25k), `crates/codec` (~2–4k), `crates/handler-prometheus` (~2–4k), and the additive surfaces plus conformance modules.

## Constitution Check

*GATE: Must pass before Phase 0 research. Re-check after Phase 1 design.*

| # | Principle | Gate for this feature | Status |
|---|-----------|------------------------|--------|
| I | Rust-Only Stack | Server, CLI and all runtime deps stay Rust-only. New runtime deps are pure Rust (`snap`, `lz4_flex`, `structured-zstd`). prompb protobuf, PromQL parsing and all encodings are in-house — no `prost`/`protoc`, no `zstd-sys`, no C. `cargo-deny` keeps the `*-sys` ban. | PASS |
| II | Fully Asynchronous Tokio Runtime | Append/query/rollup/admin APIs are async. MemTable insert is a short `parking_lot` critical section never held across `.await`; **fsync, compaction/merge, rollup materialization, retention drops, label-index rebuild and snapshot serialization run on the bounded blocking pool** (`013` durability pool / `spawn_blocking`), and label-index rebuild and rollup materialization carry their **own** blocking-pool assertions in conformance, not only the fsync/merge path. A durable write ack counts toward quorum only after the `013` durable contract is met for persistent/hybrid content (FR-080, FR-081). | PASS |
| III | Single-Process Multithreaded Monolith | `crates/timeseries` and `crates/codec` are libraries linked into `spacestoraged`; the Prometheus handler is one more entrypoint in the same process. No sidecar, no second binary. | PASS |
| IV | Type-Driven Multiparadigm | The feature **implements** `003`'s named time-series types and registers every addition (the `mergetree` L0 layout, encodings, the histogram data kind, operations, canonical kinds) through the extension path. No parallel hierarchy; the L0–L4 stack is respected. | PASS |
| V | Protocol Compatibility on Distinct Ports | Prometheus is an **additional** protocol on its own entrypoint (`MAY add extra protocols`), and CQL/ClickHouse/`TypeOp` remain translations on their existing ports. Every adapter translates wire → abstract interface and none owns a schema. The new handler name is additive in the handler inventory. | PASS |
| VI | Every Node Is a Request Coordinator | Any node with a `prometheus` entrypoint serves remote write/read and the query API, routing to a container inside the credential-bound namespace and fanning out through `004`/`012`. | PASS |
| VII | Label-Based Planetary Placement | No new farness keys. Time-partition placement and replica anti-affinity reuse the container's existing placement labels; `planet` stays a label, never a quorum/HLC domain (FR-091). | PASS (N/A) |
| VIII | Cassandra-Style Quorum with Protocol Defaults | Write/read quorum is the `004`/`012` knob; CQL consistency levels map onto it, Prometheus uses session/server defaults (`002` FR-023/FR-024). "Write TWO/QUORUM" counts durable replicas in the source `quorum_domain` via the existing `placement::count_durable_acks`. No semantics redefined (FR-082). | PASS |
| IX | Multi-Tenant Namespaces | Every container belongs to exactly one namespace; the Prometheus session is **credential-bound** to one namespace (no path/header namespace). Cardinality/quota numbers stay owned by `015`/`007` and are enforced as named rejections (`005` FR-021). | PASS |
| X | Observability as a Product Surface | Time-series-specific series are added additively as `db_ts_*` (`series`, `parts`, `memtable_size_bytes`, `wal_size_bytes`, `compaction_total`, `compaction_duration_seconds`, `label_index_size_bytes`, `retention_dropped_partitions_total`, `retention_dropped_bytes_total`, `ingest_samples_total`, `ingest_duration_seconds`, `queries_total`, `query_duration_seconds`) plus `spacestorage_timeseries_*` per-container access/hit/miss/duration, so ingest and query each expose **rate and duration** (FR-100); LSM-generic counters keep using the existing `db_lsm_*` names (singular `db_lsm_compaction_total`), and the `db_ts_*` family mirrors that style. No `008` label renamed or dropped. | PASS |
| XI | Documented, Expandable Configuration | Container options (partition interval, retention, encodings, compression, write bounds, dedup, out-of-order, lookback, rollup rules, resolution label, staleness policy) are documented with starter examples in `contracts/`; the capability table ships human- and machine-readable; encodings/codecs/data kinds/operations are open registries. | PASS |
| XII | Raft Controller Elections and Local Restore | Container definitions and options live in controller storage (`006`); content restores from media through `013` WAL replay + parts at boot, memory-mode content is reported volatile. No time-series-specific Raft; the data path stays leaderless (FR-083). | PASS |
| XIII. Security Defaults for Data and Roles | Parts, index sections and snapshot manifests pass through the per-container AEAD pipeline (`003` §2, `crates/crypto`); keys resolve through the `014` `KeyAuthority` and never appear in a descriptor, log or response. Admin TSDB operations require the container admin right (`014`, FR-121). | PASS |
| Arch. Contracts | L0–L4 respected; inventories expandable; no parallel hierarchy. `mergetree` is a new L0 StorageLayout; `timeseries` is L3 StorageModel; `timeseries_segment` stays L2 Abstraction; distribution is the L1 capability layer, not a type family. | PASS |
| Observability Contract | No intent-`08` label renamed or dropped | New `db_ts_*`/`spacestorage_timeseries_*` series are additions alongside the frozen families; `db_lsm_*` semantics unchanged. | PASS |

**Gate result (pre-research)**: **PASS.** No principle is waived. Six tensions are recorded in Complexity Tracking (Prometheus as a protocol beyond constitution V's enumerated seven; three new crates plus in-house prompb/PromQL work; `mergetree` coexisting with baseline `lsm_tree`; the deliberately narrower snapshot artifact; the multi-node gate against the deferred multi-process orchestration; `zstd` through a pure-Rust codec whose ratio is not promised). They are design tensions resolved inside the constitution, not violations.

## Project Structure

### Documentation (this feature)

```text
specs/021-timeseries-engine/
├── plan.md                 # This file
├── research.md             # Phase 0 (R1–R25)
├── data-model.md           # Phase 1 entities, storage keys, dialect mappings, state machines
├── quickstart.md           # Phase 1 run/validation guide
├── contracts/
│   ├── README.md                # Contract index + how the surfaces compose
│   ├── type-registration.md     # 003 extension path, descriptors, canonical payloads
│   ├── timeseries-operations.md # append|range|aggregate_window|downsample|retention_apply|last
│   ├── storage-layout.md        # part/block/WAL/tombstone formats, merge policy, retention, snapshot artifact
│   ├── promql-lowering.md       # PromQL/MetricsQL → 005 planner lowering, accepted set, refusals
│   ├── prometheus-http.md       # remote write/read, query API, admin TSDB, routing rules, version negotiation
│   ├── cql-mapping.md           # Cassandra CQL mapping contract
│   ├── clickhouse-mapping.md    # ClickHouse MergeTree SQL mapping contract
│   ├── capability-table.md      # Supported / Mapped / Out-of-scope schema, human + machine
│   └── conformance.md           # Time-series conformance suite contract (the merge gate)
├── checklists/requirements.md
└── tasks.md                # Phase 2 (/speckit-tasks — NOT created here)
```

### Source Code (repository root)

```text
Cargo.toml                                   # workspace adds crates/codec, crates/timeseries, crates/handler-prometheus
crates/
├── codec/                                   # NEW — spacestorage-codec (003 contracts/codecs.md owner)
│   └── src/
│       ├── lib.rs                           # registries: data kinds, encodings, codecs; ids frozen
│       ├── encoding/
│       │   ├── plain.rs                     # fixed-width / length-prefixed
│       │   ├── delta.rs                     # delta-of-delta + zigzag varint (003 meaning, timestamps)
│       │   ├── delta1.rs                    # first-order delta + zigzag varint (strictly increasing timestamps)
│       │   ├── gorilla.rs                   # XOR float bitstream
│       │   ├── dictionary.rs                # per-block dictionary + overflow fallback flag
│       │   └── rle.rs                       # run-length over symbols
│       ├── codec/
│       │   ├── none.rs
│       │   ├── snappy.rs                    # snap
│       │   ├── zstd.rs                      # structured-zstd, levels 1..=11
│       │   └── lz4.rs                       # lz4_flex block
│       └── block.rs                         # SSB1 header assembly/parse (003 storage-layout §2)
│
├── timeseries/                              # NEW — spacestorage-timeseries (the engine)
│   └── src/
│       ├── lib.rs                           # TimeSeriesEngine facade + capability impl
│       ├── model/
│       │   ├── mod.rs                       # re-exports for the model module
│       │   ├── container.rs                 # TimeSeriesContainer: schema, options, layout, stats
│       │   ├── options.rs                   # partition interval, retention, bounds, dedup, OOO, lookback, rollups
│       │   ├── series.rs                    # Series identity/labels + canonical label encoding
│       │   ├── sample.rs                    # Sample, typed values, histogram, exemplar, stale marker
│       │   └── selector.rs                  # matchers =/!=/=~/!~ + validation
│       ├── series_id.rs                     # frozen 64-bit hash over canonical labels (shared stable hash)
│       ├── memtable.rs                      # sorted in-memory buffer per partition group
│       ├── wal.rs                           # tagged 013 WAL records + replay (Put-tagged engine payloads)
│       ├── part/
│       │   ├── mod.rs                       # Part metadata, level, manifest, atomic swap
│       │   ├── writer.rs                    # MemTable → part (encode→compress→encrypt→store)
│       │   ├── reader.rs                    # sparse index, block decode, columnar reads
│       │   └── prune.rs                     # partition/series/time pruning
│       ├── index/
│       │   ├── mod.rs                       # re-exports for the index module
│       │   ├── postings.rs                  # label → value → roaring posting lists (per part)
│       │   ├── merged.rs                    # merged view over parts + memtable
│       │   └── matcher.rs                   # matcher → posting intersection + index_used
│       ├── partition.rs                     # time bucket × label partition group; retention drop
│       ├── merge.rs                         # size-tiered L0 + levelled L1+ merge, dedup at merge
│       ├── retention.rs                     # partition drop + per-series TTL
│       ├── rollup.rs                        # rules, resolution label, watermark, scheduled + on-demand
│       ├── tombstone.rs                     # delete_series tombstones, time-bounded visibility
│       ├── snapshot.rs                      # consistent container artifact (layout + read-back)
│       ├── write_bounds.rs                  # horizon / now+skew gate (single choke point)
│       ├── promql/                          # PromQL/MetricsQL front end (lowering only)
│       │   ├── mod.rs                       # re-exports for the promql module
│       │   ├── lexer.rs
│       │   ├── parser.rs
│       │   ├── ast.rs
│       │   └── lower.rs                     # AST → 005 LogicalRequest
│       ├── prompb/                          # prompb protobuf wire codec (in-house)
│       │   ├── mod.rs                       # re-exports for the prompb module
│       │   ├── wire.rs
│       │   ├── write.rs                     # WriteRequest/TimeSeries/Sample/Histogram/Exemplar
│       │   └── read.rs                      # ReadRequest/ReadResponse
│       ├── eval/                            # native operator kernels invoked by the executor
│       │   ├── mod.rs                       # re-exports for the eval module
│       │   ├── aggregate.rs                 # window aggregate kernels invoked by the executor
│       │   ├── binary.rs                    # arithmetic/comparison/set operators
│       │   ├── vector_match.rs              # on/ignoring + group_left/group_right matching
│       │   ├── range_fns.rs                 # rate/increase/irate/delta/… over range vectors
│       │   ├── running.rs                   # running_* additive kernels
│       │   └── rollup_fns.rs                # *_over_time and rollup additive kernels
│       ├── canonical.rs                     # canonical v1 payloads for time-series types/ops
│       ├── descriptor.rs                    # OperationSpec set (append/range/aggregate_window/…)
│       ├── capability.rs                    # three-status capability table + artifact generator
│       ├── observability.rs                 # db_ts_* + per-container counters
│       └── error.rs                         # named errors (bounds, dialect, stale, route, authz, unsupported)
│
├── handler-prometheus/                      # NEW — spacestorage-handler-prometheus
│   └── src/
│       ├── lib.rs                           # HANDLER_NAME = "prometheus"; WIRE_VERSION
│       ├── handler.rs                       # HTTP/1.1 serve loop (protocol-core http helpers)
│       ├── remote.rs                        # /api/v1/write, /api/v1/read (snappy + version negotiation)
│       ├── query_api.rs                     # /api/v1/query|query_range|series|labels|label/<n>/values|metadata
│       ├── admin.rs                         # /api/v1/admin/tsdb/{delete_series,clean_tombstones,snapshot}
│       ├── routing.rs                       # namespace-scoped label-selector rules + declared default
│       └── errors.rs                        # Prometheus error JSON forms
│
├── types/                                   # ADDITIVE (003 extension path)
│   └── src/
│       ├── timeseries_inventory.rs          # NEW: descriptors, registries, OperationSpec set
│       ├── catalog.rs                       # + register_timeseries_extension()
│       ├── descriptor.rs                    # + Ordering::ByTime (additive)
│       ├── lib.rs                           # + L3Model::TimeSeries (additive)
│       ├── canonical.rs                     # + time-series canonical kinds (versioned)
│       └── l0.rs                            # expose the frozen stable hash used for series ids
│
├── query/                                   # ADDITIVE (005)
│   └── src/
│       ├── capability.rs                    # + TimeseriesCapability trait seam
│       ├── request.rs                       # + TimeSeriesQuery { container, op, args }
│       ├── planner.rs                       # + EngineKind::TsRange/TsAggregate + time-partition pruning
│       └── engine.rs                        # catalog-driven dispatch for time-series types
│
├── compat/src/{wire.rs,profile.rs,matrix.rs} # + ProtocolId::Prometheus, classify arms
├── protocol-core/src/{signature.rs,namespace.rs} # + ProtocolFamily::Prometheus (HTTP)
├── observability/src/catalog.rs             # + db_ts_* families (additive)
├── handler-cassandra/src/{cql.rs,dispatch.rs}       # + time-series table mapping
├── handler-clickhouse/src/{sql.rs,http.rs,dispatch.rs} # + MergeTree mapping
├── handler-s3|webdav|cassandra|clickhouse              # generic TypeOp emission for time-series types
├── node/src/
│   ├── handler/prometheus.rs                # NEW node adapter (credential-bound namespace)
│   ├── handler/mod.rs                       # register the handler
│   ├── lib.rs                               # HANDLER_NAMES + "prometheus"
│   └── job_driver.rs                        # scheduled rollup + retention jobs
├── config/src/{model.rs,resolve.rs,validate.rs} # `protocols.prometheus { routing … }` + `jobs` rollup declarations
├── release-profile/src/handlers.rs          # + CP_ONLY_REQUIRED prometheus (complete product only; first binary unchanged)
│
crates/conformance/
├── Cargo.toml                               # + spacestorage-timeseries / -codec / -handler-prometheus dev-deps
├── tests/
│   ├── ts_append_range.rs                   # US1: container/append/range/last/matchers/bounds
│   ├── ts_prometheus.rs                     # US2: remote write/read, query API, versions, Grafana smoke
│   ├── ts_routing_staleness_bounds.rs       # FR-117/FR-119/FR-120 live cases
│   ├── ts_rollups_dedup_ooo.rs              # US3: rollups, dedup, out-of-order, TTL
│   ├── ts_admin_lifecycle.rs                # FR-121: delete/clean/snapshot + authz refusals
│   ├── ts_protocols.rs                      # US4/US5/FR-073/FR-116 cross-dialect identity
│   ├── ts_distributed.rs                    # US6: partition placement, anti-affinity, fan-out
│   ├── ts_histograms_exemplars.rs           # US7
│   ├── ts_observability.rs                  # US8: db_ts_* emitted, quality gate
│   ├── ts_out_of_scope.rs                   # FR-112 probes
│   ├── ts_extension_isolation.rs            # FR-114 baseline-unchanged
│   ├── ts_durability.rs                     # FR-115 restart/WAL replay
│   ├── ts_matrix_audit.rs                   # FR-113 capability-table vs implementation
│   └── support/ts_live.rs                   # shared live harness helpers + ground-truth model
│
specs/021-timeseries-engine/artifacts/       # generated at implement
└── timeseries-capability-table.{md,json}    # FR-007 / FR-113
```

**Structure Decision**: One engine crate (`crates/timeseries`) behind the existing `003` abstract datatype interface, one shared codec crate that `003` already assigns (`crates/codec`), one protocol crate for the new own-port surface (`crates/handler-prometheus`) — three new crates in total. Type-inventory growth stays inside `crates/types` (single-file, compile-time-visible additive registration), capability dispatch stays inside `crates/query`, and the dialects stay thin adapters in their existing handler crates. The engine is never linked into the first-binary profile. `timeseries` and `timeseries_segment` both map onto the single `L3Model::TimeSeries` variant (020 `vector_collection` precedent), so `L3Model::parse` cannot round-trip the declared name — intentional and documented, with the declared `type_name` retained on the container.

## Complexity Tracking

| Violation / tension | Why Needed | Simpler Alternative Rejected Because |
|---------------------|------------|--------------------------------------|
| **Prometheus added as a protocol surface** beyond constitution V's enumerated seven | FR-070 makes the Prometheus handler mandatory in v1 and the spec's whole interop promise is "unmodified Prometheus/Grafana work" | Refusing it violates FR-070/SC-009; folding Prometheus into an existing port violates protocol-per-port; constitution V explicitly allows adding extra protocols, and the handler is a translation adapter over the shared type interface, not a second type system. |
| **Three new crates + in-house prompb and PromQL** (`crates/timeseries`, `crates/codec`, `crates/handler-prometheus`; no third-party parser/protobuf runtime) | `003` `contracts/codecs.md` already names `crates/codec` as the codec-registry owner; prompb and PromQL semantics must be ours (refusal naming dialect + construct, FR-063) and `prost-build` needs `protoc` | `prost`/`prost-build` introduces build-time binaries; `prometheus-*` crates ship a foreign TSDB; parser crates fork evaluation semantics we are required to own and to refuse by name. The effort is larger; the architecture stays one stack. |
| **`mergetree` coexisting with baseline `lsm_tree`** | FR-002/FR-114 require both: the `003` layout name becomes real and `mergetree` is the default, with zero baseline descriptor/count change | Replacing `lsm_tree` violates FR-114; a second engine violates Arch. Contracts. Both layouts are *policies* over one primitives set (MemTable + WAL + parts + label index); the baseline `L0_NOT_CREATABLE` list is left untouched and `mergetree` is registered as an extension descriptor. |
| **Admin snapshot is a container artifact, not a Prometheus TSDB directory** | FR-121 requires a consistent point-in-time artifact the engine reads back, and the spec explicitly forbids claiming byte-identity | Emitting upstream's on-disk layout byte-for-byte is listed Out-of-scope-for-now and would overstate the capability; a shippable remote block is Thanos semantics, also out of scope. |
| **Mandatory distributed conformance gate** while multi-process `spacestoraged` orchestration remains a documented deferred item | US6/FR-090–FR-092 and SC targets make partition placement, anti-affinity, fan-out and read consistency v1-Supported | Inventing placement/quorum here redefines `004`/`012`; the gate uses the **existing** in-process/live-TCP multi-node harness, so no new orchestration is required. |
| **`zstd` codec through a pure-Rust implementation** (`structured-zstd`) | FR-041/`003` `codecs.md` make `zstd` with levels Supported; constitution I forbids the C `zstd-sys` binding | Dropping `zstd` under-claims a Supported row; using `zstd-sys` violates Principle I. The price is no ratio parity with libzstd — recorded honestly in the capability notes, with round-trip + `ruzstd` cross-decode as the contract. |

No principle is waived. There is no parallel type hierarchy; every addition flows through the `003` extension path.

## Phase 0 — Research

See [research.md](research.md), R1–R25. All Technical Context items are resolved; no `NEEDS CLARIFICATION` remains. Key outcomes: crate layout and the `003` extension path with an untouched baseline (R1, R2); LSM vs MergeTree coexistence and the physical part model (R3, R4); merge/compaction policy and dedup at merge (R5, R6); the mergeset-like label index (R7); the stable 64-bit series id and collision handling (R8); PromQL/MetricsQL lowering into the `005` planner (R9); prompb wire compatibility and the accepted version range (R10); staleness/lookback (R11); declared routing rules (R12); rollup materialization and scheduling (R13); write-bound enforcement (R14); the narrowed admin snapshot definition (R15); durability over `013` (R16); the concurrency model (R17); distribution over `004`/`012` (R18); the CQL and ClickHouse mapping surfaces (R19); observability + capability artifacts (R20); conformance strategy (R21); not-in-first-binary gating (R22); error taxonomy (R23); dependency and codec choices (R24); time-partition semantics (R25).

## Phase 1 — Design

- [data-model.md](data-model.md): the spec's entities as concrete records (TimeSeriesContainer, Series/SeriesId, Sample and value variants, LabelIndex postings, Part, Partition, MemTable, WAL record, Tombstone, SnapshotArtifact, RollupRule/ResolutionLevel, RoutingRule, Selector), the **storage key layout** (`series id` = 64-bit, part/partition paths, block-internal keys), the CQL and ClickHouse mapping tables, and the state machines (append, dedup, out-of-order, merge, retention drop, rollup, tombstone/snapshot, restore).
- [contracts/](contracts/README.md): the `003` extension-path registration contract, the `TypeOp` operation contract for `append|range|aggregate_window|downsample|retention_apply|last`, the part/WAL/tombstone/snapshot storage-layout contract, the PromQL lowering contract, the Prometheus handler contract (remote write/read, query API, admin TSDB, routing, versions), the CQL and ClickHouse mapping contracts, the three-status capability-table schema (human + machine), and the conformance-suite contract.
- [quickstart.md](quickstart.md): a live walkthrough that creates a container, appends and queries, remote-writes a real Prometheus, proves routing and staleness, forces and schedules rollups, applies retention, exercises the admin API, checks observability, restarts for durability, and distributes across nodes — mapped to every success criterion.

## Constitution Check (post-design)

Re-evaluated after Phase 1: **PASS**, no new violations. The design keeps the engine a library behind the `003` abstract interface (no parallel hierarchy); all inventory growth is additive with baseline descriptors and the baseline count proven unchanged (FR-114); fsync, merge, retention, rollup, index rebuild and snapshot work is on the bounded blocking pool and durable quorum waits on `013` (Principle II); the Prometheus handler is a translation adapter on its own port with the namespace bound to the credential (Principles V, IX); CQL levels and Prometheus defaults compose `004`/`012` without redefining quorum (Principle VIII); metadata lives in controller storage and content restores from media (Principle XII); parts, index sections and snapshots use the per-container AEAD pipeline with the `014` key seam (Principle XIII); `db_ts_*` are additive series alongside the frozen `008` families (Principle X, Observability Contract). The six Complexity Tracking tensions stand as design choices, not waivers. **Gate result: PASS.**

## Risks and sequencing notes

- **Scope is the schedule.** Suggested waves for `/speckit-tasks`: (1) `crates/codec` + `types` extension path + `L3Model::TimeSeries` + canonical kinds + capability table skeleton + conformance skeleton and ground-truth model; (2) container options/schema validation + series identity + MemTable + WAL + `append`/`range`/`last` + partition pruning (US1); (3) label index + matchers + `aggregate_window`/`downsample` + `query` planner lowering (US1/US3); (4) prompb + Prometheus handler + remote write/read + query API + routing (US2); (5) staleness/lookback + write bounds + version negotiation; (6) merge/compaction + retention drop + TTL + dedup/out-of-order; (7) rollup scheduling + `resolution` label + on-demand downsample; (8) admin lifecycle (delete/clean/snapshot) under `014`; (9) CQL + ClickHouse mapping surfaces + generic `TypeOp`; (10) histograms/exemplars; (11) distribution + multi-node gate; (12) observability, capability artifacts, docs.
- **PromQL breadth is the largest correctness risk.** The accepted function/aggregation/operator matrix is the fence: anything outside it is refused naming dialect + construct (FR-063). Reference-evaluation fixtures (not a live foreign Prometheus) are the oracle, so the matrix must be pinned by `/speckit-tasks` before implementation.
- **Merge correctness under dedup + out-of-order + tombstones** is the second risk. Merge must be idempotent (`merge(merge(a,b),c) == merge(a,b,c)`), deterministic for the winner rule, and must never resurrect a tombstoned time range. The `resolution` label is reserved on ingest at the shared write choke point (R13/R23), so a rollup cannot be made to collide with a raw series on `(series, ts)`. 
- **Cardinality growth** is a product risk owned by `015`/`007`/`005`; the engine must surface the named rejection path and expose series/label-index counts so the limit is observable rather than silent.
- **Wall-clock dependence** (write bounds, rollup watermarks, retention horizon, staleness) must go through the `clocks` seam and an injectable time source so conformance is deterministic.
- **`003` interface growth must stay additive.** New `OperationSpec`/`Ordering` variants get defaults where possible; unknown `TypeOp`s are refused naming type + operation, never silently executed.
- **The regression fence** is first binary + `017` + `019` + `020`. The Prometheus handler is registered for the complete-product profile only; `CP_ONLY_REQUIRED` gains `prometheus` while the shared `HC_REQUIRED` stays unchanged, and `HANDLER_NAMES` gains the name additively. The `TypeOp → NotSupported` fallback stays for types without a registered op set and is asserted by this fence.
- **`zstd` ratio and histogram/exemplar wire fidelity** are the two honest under-promises; both are recorded in the capability notes and probed by conformance rather than asserted.

## Next Step

Run `/speckit-tasks` to generate `tasks.md` from this plan and the Phase 1 artifacts.
