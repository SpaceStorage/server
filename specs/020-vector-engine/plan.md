# Implementation Plan: Vector Engine (Qdrant-Class Vector Search)

**Branch**: `020-vector-engine` | **Date**: 2026-11-28 | **Spec**: [spec.md](spec.md)

**Input**: Feature specification from `specs/020-vector-engine/spec.md` (APPROVED, **maximal v1 scope** — every capability in the vector capability table is **Supported**; no Preview tier). Clarifications table, FR-001–FR-155, the capability table, and the Definition of Done are authoritative. `specs/003-type-system` owns the type inventory and the extension path (`FR-045–FR-049`); this feature implements the vector names `003` already declares and extends the inventory additively. **Complete-product** feature, **not** in the first binary (`016` unchanged).

## Summary

Turn the inert vector names of `003` — `Vector`, `KD-tree`, `HNSW`, `ScaNN` (L0), `Vector collection` (L2), `Vector Search` (L3) — into a **production vector-search engine at functional parity with Qdrant**, reached through the existing protocol dialects. The engine owns dense/named/batch/sparse/multivector vectors, all datatypes (float32/float16/uint8 + packed), all distance metrics, plain/HNSW/sparse/on-disk/KD-tree/ScaNN indexes, all quantization modes, the full payload-index + filter model, the whole Query API, collection config/strict/aliases/optimizers/snapshots, point lifecycle/versions/write-ordering, sharding/replication/read-consistency/shard-transfer/resharding, durable WAL + mmap persistence, and `db_hnsw_*` observability.

It is delivered as a new engine crate `crates/vector`, assembled **behind the existing `003` abstract datatype interface** (no parallel type hierarchy), with four mandatory protocol surfaces — Elasticsearch `_knn_search`/`_search {"knn":…}`, Redis `SS.*`, native pgvector-style PostgreSQL, and generic `TypeOp` from S3/WebDAV/Cassandra/ClickHouse — all mapping onto the same collection and the same points. `crates/query` replaces its `TypeOp → NotSupported` catch-all with catalog-driven capability dispatch so a vector operation is answered from descriptors. First-binary behavior and the `017` Redis dialect MUST NOT regress.

Correctness is measured, not asserted: an always-available **plain/brute-force** path underwrites `exact=true`, `full_scan_threshold`, and every recall gate, and the **vector conformance suite** in `crates/conformance` compares ANN and filtered results to brute-force ground truth for every Supported capability, plus per-dialect protocol tests, out-of-scope probes, extension-path isolation, restart durability, and a mandatory multi-node distribution gate.

## Technical Context

**Language/Version**: Rust edition 2024, `rust-version` 1.88 (workspace `Cargo.toml`). Same Cargo workspace as `001`–`019`. Tokio async/await throughout.

**Primary Dependencies** (all pure Rust; `*-sys`/C-backed crates prohibited — constitution I, `003` R10/R20):
- New runtime deps: `kiddo` (KD-tree, matching `003` R20), `half` (IEEE-754 binary16 for `float16`, pure Rust), `roaring` (bitmap field index / deletion bitmaps), `unicode-segmentation` + `unicode-normalization` (BM25 tokenisation, shared with `003`'s full-text primitive), `memmap2` (mmap index segments), `rand`/`getrandom` (HNSW level assignment, PQ training seeds), `parking_lot` (per-collection locks), `arc-swap` (atomic alias repoint), `serde`/`serde_json`/`bytes` (already in workspace).
- Existing crates reused at the seam: `spacestorage-types` (`Descriptor`, `ValueDomain`, `TypeCatalog`, `ContainerCatalog`, canonical), `spacestorage-query` (`QueryEngine`, `LogicalRequest`, `QueryResult`, `QueryOptions`, planner), `spacestorage-storage` (block pipeline / WAL / segments / mmap reads), `spacestorage-compat` (classify matrix, `DialectProfile`), `spacestorage-observability` (`db_hnsw_*`, label set), `spacestorage-placement` + `spacestorage-replication` + `spacestorage-internode` (sharding/replication/read-consistency), `spacestorage-crypto` (at-rest encryption of index/segment blocks), `spacestorage-controlplane`/`tenancy`/`authz` (metadata, quotas, keys).
- **Dev-dependency recall/recall oracles only** (never runtime deps, `003` R20): `instant-distance`, `fast-hnsw` (HNSW recall oracles); `vicinity` (ScaNN-style oracle); `proptest` (canonical + quantization round-trip properties); `tempfile`.
- Explicitly rejected: `hnsw_rs`/`hnswlib-rs` at runtime (own serialization + file layout, conflicts with our block pipeline), `simsimd`/`faiss`/any C or SIMD-FFI kernel, `qdrant`/`qdrant-client` (design inspiration only — see R28).

**Storage**: Vector data and indexes live on the shared `003`/`013` storage path. A collection is a container (`vector_collection` L2) whose content is **segmented**: durable WAL records for point/vector mutations (`013`), append-only immutable segments carrying the canonical vector + payload blocks, and index sidecars (HNSW graph, sparse postings, KV/PQ codebooks, payload indexes, KD-tree/ScaNN structures) serialized through the block pipeline (`encode → compress → encrypt`, `003` R9) with an **mmap** read option. Fsync and durable write-quorum waits run on the dedicated blocking pool (`013`); a `weak`/`medium`/`strong` write ordering maps onto the `013` acknowledgement contract. Collection metadata, aliases, shard/replica declarations, and snapshot manifests live in controller/namespace metadata (`006`/`007`), not in the engine.

**Testing**: `cargo test -p spacestorage-conformance --features <profile>` is the merge gate (FR-150). New modules: live-server vector capabilities (positive/negative/boundary), brute-force **ground-truth** comparison for nearest/filtered/recall (FR-151), per-dialect protocol tests (FR-130–FR-134), out-of-scope probes (FR-152), extension-path isolation proving pre-existing descriptors and the baseline count are byte-for-byte unchanged (FR-154), restart/WAL-replay durability with versions intact (FR-155), and a **multi-node** gate for sharding/replication/read-consistency/shard-transfer/resharding (FR-110–FR-113, SC-011) using the existing in-process/live-TCP multi-node harness. Unit tests per `crates/vector` module, plus recall benchmarks against the dev-dependency oracles.

**Target Platform**: Linux x86_64/aarch64 servers (primary), macOS for development. No GPU, no `io_uring` (both explicitly refused per the capability table).

**Project Type**: Cargo workspace extension — one new engine crate (`crates/vector`) plus additive surfaces in existing crates (`types`, `query`, `compat`, `observability`, `handler-elasticsearch`, `handler-redis`, `handler-postgresql`, `handler-cassandra`, `handler-clickhouse`, `handler-s3`, `handler-webdav`, `protocol-core`, `conformance`). No new daemon binary.

**Performance Goals**: nearest search on HNSW ≥ documented QPS/latency target on a 1M×`d` fixture at default `m`/`ef_construct`, with `hnsw_ef` the search-time knob; exact/brute-force used for `exact=true` and ground truth; recall gate ≥ documented threshold (SC-005) at gated `ef` values, measured against brute force; index build and PQ training on the blocking pool without stalling the async worker pool (constitution II); a 10k-point filtered search returns the exact boolean ground truth (FR-062). Concrete numeric ceilings are pinned at `/speckit-tasks` and recorded in `tasks.md` §Pinned numeric ceilings, not invented here.

**Constraints**: DB request work MUST NOT block Tokio worker threads — ANN graph construction, PQ training, segment merge/optimizer passes, snapshot serialization, and index load all run on the bounded blocking pool (constitution II, `003` constraints). Dimension/metric change stays **refused in place** (`003` FR-017b) and points to the `010` transform. Every new type/datatype/metric/quantization/index kind/payload-index kind/query op registers through the `003` extension path; baseline descriptors and the baseline count are unchanged (FR-006/FR-007/FR-154). Quantization is an **index/search representation**, never the canonical stored value — a full-precision vector MUST remain recoverable when `with_vector=true` (FR-052). The `TypeOp → NotSupported` catch-all is replaced by catalog-driven capability answers; unknown ops/`TypeOp`s are refused naming the type and operation (`003` FR-041). 4 mandatory dialects with no silent downgrade (FR-132). First-binary inventory in `crates/release-profile` is unchanged; the `017` Redis dialect family MUST keep passing (FR-134).

**Scale/Scope**: 5 vector-kinds × 4 metrics × 3 datatypes (+packed), 6 index primitives, 4 quantization modes, 10 payload-index kinds, the full filter model, ~20 Query-API operations, collection config/strict/aliases/optimizers/snapshots, point lifecycle + versions + 3 write orderings, sharding/replication/read-consistency/transfer/resharding, durable segmented storage + mmap, `db_hnsw_*`, and 4 protocol surfaces. Roughly 25–40k net new lines across `crates/vector` (~20–30k) and the additive surfaces, plus conformance modules.

## Constitution Check

*GATE: Must pass before Phase 0 research. Re-check after Phase 1 design.*

| # | Principle | Gate for this feature | Status |
|---|-----------|------------------------|--------|
| I | Rust-Only Stack | Server and CLI stay Rust-only. All new runtime deps are pure Rust (`kiddo`, `half`, `roaring`, `unicode-segmentation`, `unicode-normalization`, `memmap2`); no `*-sys`, no FAISS/`simsimd`, no vendored Qdrant. ANN recall oracles (`instant-distance`, `fast-hnsw`, `vicinity`) are **dev-dependencies** only. `cargo-deny` ban on `*-sys` enforced in CI. | PASS |
| II | Fully Asynchronous Tokio Runtime | Search/upsert/delete/config APIs are async on the `001` runtime. Index build, PQ training, segment merge/optimizer, snapshot, and mmap load run on the **bounded blocking pool**; durable write-quorum for persistent/hybrid collections waits on the `013` contract, never an in-memory write alone. Per-collection locks are `parking_lot` held only for the in-memory critical section, never across an await. | PASS |
| III | Single-Process Multithreaded Monolith | `crates/vector` is a library linked into `spacestoraged`; no sidecar, no second binary, no in-process microservice. | PASS |
| IV | Type-Driven Multiparadigm | The feature **implements** `003`'s named vector types and registers every addition through the extension path (`FR-045–FR-049`); no parallel vector hierarchy. `vector_collection` (L2) / `vector_search` (L3) become real containers; `hnsw`/`scann`/`kd_tree` become first-class ANN primitives. | PASS |
| V | Protocol Compatibility on Distinct Ports | ES kNN on the ES port, Redis `SS.*` on the Redis port, pgvector-style surface on the PostgreSQL port, generic `TypeOp` from S3/WebDAV/Cassandra/ClickHouse on their own ports. Each adapter translates wire → abstract interface; none owns a schema. | PASS |
| VI | Every Node Is a Request Coordinator | Any node with the relevant entrypoint serves the dialect and fans out to shards/replicas through `004`/`012`. | PASS |
| VII | Label-Based Planetary Placement | No new farness keys. Collection `node_placement`/`persistent_placement` labels and disk selection reuse `003`/`004`; `planet` stays a label. | PASS (N/A) |
| VIII | Cassandra-Style Quorum with Protocol Defaults | Write consistency / read consistency (`majority`/`quorum`/`all`) are the vector-facing knobs over `004`/`008`/`012`; semantics are **not** redefined here. Protocols without a quorum field use the session/server defaults (`X-SpaceStorage-Quorum` pattern already used by S3). | PASS |
| IX | Multi-Tenant Namespaces | Every collection belongs to one namespace; collections/points/aliases/snapshots are namespace-scoped; per-collection counters carry `namespace` for `007` quotas and `008` series. | PASS |
| X | Observability as a Product Surface | The declared `db_hnsw_nodes`/`db_hnsw_edges`/`db_hnsw_search_duration_seconds`/`db_hnsw_search_ef` (already frozen in `crates/observability/src/catalog.rs`) MUST emit with the `008` label set; access/hit/duration labelled with type name + namespace + collection. Additive series only; no `008` label renamed or dropped. | PASS |
| XI | Documented, Expandable Configuration | Per-collection config groups (vector/hnsw/optimizer/WAL/quantization/strict/sparse) documented in `contracts/config-directives.md`; the capability table ships human- + machine-readable; the metric/datatype/quantization/payload-index/query-op registries are open through the extension path. | PASS |
| XII | Raft Controller Elections and Local Restore | Collection metadata, aliases, and snapshot manifests live in controller storage (`006`); content restores from media via `013` WAL replay + segments at boot with no partially built index served as complete (FR-122). No vector-specific Raft. | PASS |
| XIII. Security Defaults for Data and Roles | Index segments and vector/payload blocks pass through the `003` per-container encryption pipeline; key material resolves through the `014` `KeyAuthority`, never in a descriptor/log/response. Authz/quotas are enforced by `007`/`014` before the engine is reached. | PASS |
| Arch. Contracts | L0–L4 stack respected; inventories expandable; no parallel hierarchy. | `Vector`/`KD-tree`/`HNSW`/`ScaNN` stay L0; `vector_collection` L2 registers as an abstraction; `vector_search` L3 as a storage model; distribution is the L1 capability layer (`003` FR-008/FR-113), not a new type family. | PASS |
| Observability Contract | No intent-`08` label renamed or dropped | `db_hnsw_*` names are already frozen; this feature only **emits** them and adds per-collection series alongside the existing label set. | PASS |

**Gate result (pre-research)**: **PASS.** No principle is waived. Four tensions are recorded in Complexity Tracking (pgvector-style surface as a fourth wire dialect; in-house HNSW/ScaNN + packed quantization effort; mandatory multi-node gate vs. the deferred multi-process `spacestoraged` item; packed datatype as index-only representation). They are design tensions resolved inside the constitution, not violations.

## Project Structure

### Documentation (this feature)

```text
specs/020-vector-engine/
├── plan.md                 # This file
├── research.md             # Phase 0 (R1–R32)
├── data-model.md           # Phase 1 entities + state machines
├── quickstart.md           # Phase 1 validation/run guide
├── contracts/
│   ├── README.md               # Contract index + how the surfaces compose
│   ├── type-registration.md    # 003 extension path, descriptors, ValueDomain::Vector, canonical
│   ├── vector-operations.md    # Internal op contract: knn / filtered_knn / nearest args+result
│   ├── queries.md              # Query-API operations + search parameters
│   ├── filter-model.md         # Payload-index kinds + full filter predicate model
│   ├── elasticsearch-knn.md    # Elasticsearch kNN dialect surface
│   ├── redis-ss.md             # Redis `SS.*` vector family
│   ├── postgresql-pgvector.md  # Native pgvector-style PostgreSQL surface
│   ├── typeop-generic.md       # Generic `TypeOp` from S3/WebDAV/Cassandra/ClickHouse
│   ├── capability-table.md     # Two-status capability table (Supported / Out-of-scope-for-now)
│   ├── observability.md        # db_hnsw_* + labels + recall/quality gate
│   ├── config-directives.md    # Per-collection config groups, strict mode, optimizers
│   ├── distribution-snapshots.md # Shards/replication/read-consistency/transfer/resharding + snapshots
│   └── conformance.md          # Vector conformance suite contract (the merge gate)
├── checklists/requirements.md
└── tasks.md                # Phase 2 (/speckit-tasks — NOT created here)
```

### Source Code (repository root)

```text
Cargo.toml                                  # workspace adds crates/vector
crates/
├── vector/                                 # NEW — spacestorage-vector (the engine)
│   └── src/
│       ├── lib.rs                          # VectorEngine facade + abstract-interface impl
│       ├── model/
│       │   ├── collection.rs               # VectorCollection: named vectors, config, stats
│       │   ├── named_vector.rs             # name, dim, metric, datatype, index, quantization, cosine preprocessing
│       │   ├── point.rs                    # Point: id, named vectors, payload, version
│       │   ├── payload.rs                  # canonical payload value model
│       │   └── config.rs                   # HnswConfig, OptimizerConfig, WalConfig, QuantizationConfig, SparseConfig, StrictMode
│       ├── metric.rs                       # cosine/euclid|l2/dot|inner_product/manhattan|l1 + score order + aliases
│       ├── datatype.rs                     # float32/float16/uint8 + packed (index-only) representations
│       ├── index/
│       │   ├── mod.rs                      # VectorIndex trait; exact fallback contract
│       │   ├── plain.rs                    # brute-force exact (exact=true, full_scan_threshold, ground truth)
│       │   ├── hnsw/                       # in-house graph: build, search, filtered traversal, on_disk/mmap
│       │   ├── sparse.rs                   # sparse inverted index + IDF modifier
│       │   ├── kdtree.rs                   # kiddo-backed KD-tree primitive
│       │   └── scann.rs                    # in-house partitioning + anisotropic quant + reorder
│       ├── quantize/                       # scalar int8, PQ, binary, packed + rescore/oversampling/ignore
│       ├── payload_index/                  # keyword/int/float/geo/datetime/fulltext-bm25/bool/uuid/null/facet
│       ├── filter/                         # must/should/must_not/min_should + leaf ops + nested/slice
│       ├── query/                          # nearest, recommend, discover, context, fusion, sample, order_by,
│       │                                   # formula, mmr, feedback, text/bm25, search-matrix, grouped, batch,
│       │                                   # scroll, count, retrieve, facet
│       ├── lifecycle.rs                    # upsert/delete(by id|filter|vector)/update vectors/payload/batch, versions
│       ├── optimizer.rs                    # indexing/memmap/deleted thresholds, segments, vacuum
│       ├── alias.rs                        # atomic-repoint alias registry (arc-swap)
│       ├── snapshot.rs                     # collection + full-storage snapshot/restore (013 mechanics)
│       ├── shard.rs                        # shard keys/method, replication, read consistency, transfer, reshard facade
│       ├── canonical.rs                    # canonical v1 payloads for vector values + vector types/ops
│       ├── descriptor.rs                   # capability descriptors for knn/filtered_knn/nearest + ANN primitives
│       ├── capability.rs                   # two-status vector capability table + human/machine generator
│       ├── observability.rs                # db_hnsw_* emission + per-collection counters
│       └── error.rs                        # named vector errors (dimension, metric-change, strict, dialect, unsupported)
│
├── types/                                  # ADDITIVE (003 extension path)
│   └── src/
│       ├── schema.rs                       # + ValueDomain::Vector { dims, metric, datatype, cosine_preprocessing }
│       ├── l0.rs                           # hnsw/scann/kd_tree gain real operations/descriptors
│       ├── catalog.rs                      # register vector_collection (L2) / vector_search (L3)
│       └── canonical.rs                    # (new/extended) vector $type payload kinds; accepted/current versions
│
├── query/                                  # ADDITIVE (005)
│   └── src/
│       ├── request.rs                      # + vector LogicalRequest variants (Knn/FilteredKnn/VectorQuery)
│       ├── planner.rs                      # plan vector requests; expose ordering/filtering from descriptors
│       └── engine.rs                       # replace TypeOp catch-all with catalog-driven capability dispatch
│
├── compat/src/matrix.rs                    # ADDITIVE classify arms for ES kNN / Redis SS.* / PG vector / TypeOp
├── observability/src/catalog.rs            # unchanged names; emission wiring only
│
├── handler-elasticsearch/src/router.rs     # + `_knn_search` and `_search {"knn":…}` routes/classifier
├── handler-redis/src/commands/ss.rs        # stub → real `SS.*` family
├── handler-postgresql/src/                 # + pgvector-style vector operators / index access methods
├── handler-cassandra | clickhouse | s3 | webdav  # generic vector TypeOp emission via protocol-core
├── protocol-core/                          # + vector TypeOp → LogicalRequest mapping
├── node/src/                               # wire the vector engine into handler sessions
└── release-profile/                        # unchanged: vector engine NOT in FirstBinary

crates/conformance/
├── Cargo.toml                              # + `vector-engine` / `complete-product` feature gate
└── tests/
    ├── vector_nearest.rs                   # US1: nearest + exact ground truth
    ├── vector_filter.rs                    # US2: full filter model vs boolean ground truth
    ├── vector_collection_mgmt.rs           # US3: config/strict/aliases/optimizers/snapshots
    ├── vector_lifecycle.rs                 # US4: lifecycle/versions/write-ordering
    ├── vector_protocols.rs                 # US5: ES/Redis/PG/TypeOp cross-dialect consistency
    ├── vector_query_api.rs                 # US6: Query-API operations
    ├── vector_distributed.rs               # US7: multi-node sharding/replication/transfer/resharding
    ├── vector_observability.rs             # US8: db_hnsw_* + recall gate
    ├── vector_out_of_scope.rs              # FR-152 probes
    ├── vector_extension_isolation.rs       # FR-154 baseline-unchanged
    ├── vector_durability.rs                # FR-155 restart / WAL replay
    ├── vector_matrix_audit.rs              # SC-010 capability-table vs implementation audit
    └── support/vector_live.rs              # shared live in-process/live-TCP vector harness helpers

specs/020-vector-engine/artifacts/           # generated at implement
└── vector-capability-table.{md,json}        # FR-011 / SC-010
```

**Structure Decision**: One new engine crate `crates/vector` (mirrors how `crates/storage`/`crates/placement` are engine crates under `types`), assembled behind the existing `003` abstract datatype interface so the four handlers keep a thin adapter role. All type-inventory growth happens **inside `crates/types`** through the extension path, and all capability dispatch moves into `crates/query` — this is what keeps the architecture a compile-time property and prevents a parallel hierarchy. Protocol surfaces are added in their existing handler crates; the vector engine is never linked into the first-binary profile.

## Complexity Tracking

| Violation / tension | Why Needed | Simpler Alternative Rejected Because |
|---------------------|------------|--------------------------------------|
| **Fourth wire dialect: native pgvector-style PostgreSQL** added to `handler-postgresql` | FR-131 makes it a mandatory v1 surface; the constitution requires the PostgreSQL handler to expose all datatypes over an abstract interface | A gRPC/protobuf mirror is explicitly out-of-scope (capability table); omitting it violates FR-131/SC-009. It is a **translation adapter** onto the same collection/points, not a second type system — the very case the Architectural Contracts allow. |
| **In-house HNSW + ScaNN + packed/TurboQuant quantization** rather than an existing ANN crate | L0 primitives must support memory/persistent/hybrid modes and the `003` encode→compress→encrypt block pipeline; ANN crates own their serialization and file I/O | Depending on `hnsw_rs`/`qdrant` at runtime would put two storage stacks in one product and make `003` FR-021/FR-024 + `013` durability unimplementable for these types. Crates stay as **dev-dependency recall oracles** so correctness is measured, not asserted (`003` R20). Packed/TurboQuant is "Supported" by the spec, so it must exist rather than be deferred. |
| **Mandatory multi-node conformance gate** (FR-110–FR-113 / SC-011) while multi-process `spacestoraged` orchestration is a documented deferred item (`docs/milestones/009-full-product`) | The spec makes the distributed surface a v1 Supported promise with a mandatory multi-node gate | Inventing a second placement/quorum model is forbidden (Arch. Contracts) and would redefine `004`/`008`/`012`. The gate uses the **existing** in-process / live-TCP multi-node harness the repo already ships; it exercises shard routing, replication, read consistency, transfer, and resharding through the L1 layer without new process orchestration. |
| **Packed datatype is an index/search representation**, not a new stored canonical type | FR-050/FR-052 need packed/TurboQuant quantization while full precision must remain recoverable via `with_vector=true` | Storing packed-only values would corrupt the canonical representation and break FR-052; refusing packed would violate the capability table's "Supported" status. Modelled as a `QuantizationSetting` over the canonical float32/float16/uint8 value. |

No principle is waived. There is no parallel type hierarchy; every addition flows through the `003` extension path.

## Phase 0 — Research

See [research.md](research.md), R1–R32. All Technical Context items are resolved; no `NEEDS CLARIFICATION` remains. Key outcomes: crate layout and the `003` extension path (R1, R2); `ValueDomain::Vector` shape and canonical representation (R3, R4); ANN implementation strategy reconciled with `003` R20 (R5); metrics, datatypes, cosine preprocessing (R6, R7); exact fallback and index abstraction (R8); filtered-HNSW strategy (R9); sparse, multivector/MaxSim (R10, R11); quantization (R12); payload indexes + filter model + fallback reporting (R13, R14); Query-API composition (R15); collection config/strict/aliases/optimizers (R16); snapshots (R17); lifecycle/versions/write-ordering over `013` (R18); distribution over `004`/`012`/`008` and the multi-node gate (R19); the four protocol surfaces and non-regression of `017` (R20); internal op contract and catalog-driven capability dispatch (R21); observability/recall gate (R22); conformance strategy (R23); capability-table artifact (R24); async/blocking model (R25); persistence/mmap (R26); score-threshold/precedence semantics (R27); Qdrant-reference policy (R28); not-in-first-binary gating (R29); dev-dependency oracles + property tests (R30); error taxonomy (R31); packed-representation recovery (R32).

## Phase 1 — Design

- [data-model.md](data-model.md): the spec's entities as concrete records (VectorCollection, NamedVector, Point, Payload, VectorIndex, QuantizationSetting, Filter, Query, Alias, Snapshot, Optimizer, Shard/Replica/ConsistencySetting, CanonicalVectorValue, CapabilityTable), the `ValueDomain::Vector` shape, canonical payloads, and the state machines (point version/lifecycle, collection lifecycle, alias repoint, optimizer pass, snapshot/restore, shard transfer/resharding, index build/recovery).
- [contracts/](contracts/README.md): the `003` extension-path registration + descriptor contract, the internal `knn`/`filtered_knn`/`nearest` op contract with args/result and capability descriptors, the Query-API and filter-model contracts, the four protocol surfaces (Elasticsearch kNN, Redis `SS.*`, pgvector-style PostgreSQL, generic `TypeOp`), the two-status capability table, observability (`db_hnsw_*` + recall gate), per-collection config/strict/optimizers, distribution + snapshots, and the conformance-suite contract.
- [quickstart.md](quickstart.md): a live walkthrough that creates a collection, upserts points, runs nearest/filtered/exact/advanced queries, configures strict/aliases/optimizers/snapshots, exercises all four dialects, scrapes `db_hnsw_*`, runs the recall gate, restarts for durability, and distributes a collection across nodes — mapped to every success criterion.

## Constitution Check (post-design)

Re-evaluated after Phase 1: **PASS**, no new violations. The design keeps `crates/vector` as a library behind the `003` abstract interface (no parallel hierarchy); all inventory growth is additive through the extension path with baseline descriptors and the baseline count proven unchanged (FR-154); long/CPU-bound work (ANN build, PQ training, optimizer, snapshot, index load) is on the bounded blocking pool and durable quorum waits on `013` (Principle II); the four dialects are translation adapters on their own ports (Principle V); distribution composes `004`/`008`/`012` without redefining quorum/placement (Principle VIII, Arch. Contracts); metadata/aliases/snapshots live in controller storage and content restores from media (Principle XII); index/vector blocks use the per-container encryption pipeline with the `014` key seam (Principle XIII); `db_hnsw_*` emit with the frozen `008` labels (Principle X, Observability Contract). The four Complexity Tracking tensions stand as design choices, not waivers. **Gate result: PASS.**

## Risks and sequencing notes

- **Scope is the schedule.** Suggested waves for `/speckit-tasks`: (1) `types` extension path + `ValueDomain::Vector` + canonical + capability table + conformance skeleton (so every later wave arrives verified); (2) `crates/vector` model + metrics + datatypes + **plain/exact** path (the ground-truth foundation); (3) HNSW + filtered-HNSW + quantization + observability; (4) payload indexes + filter model; (5) point lifecycle/versions/WAL/segments/mmap; (6) collection config/strict/aliases/optimizers/snapshots; (7) sparse + multivector + KD-tree + ScaNN; (8) the Query API; (9) the four protocol surfaces + `query` capability dispatch; (10) distributed surface + multi-node gate; (11) recall gates, docs, capability-table artifact.
- **`003` interface growth must stay additive.** Any new trait method on `Datatype`/`Container` gets a default body; unknown `TypeOp`s are refused naming type + op, never silently executed.
- **First binary and `017` are the regression fence.** The vector engine is feature-gated out of `FirstBinary`; the `017` Redis dialect suite and existing ES/PG coverage MUST stay green (`vector_*` tests are added, not swapped in).
- **Recall is measured, not claimed.** Every gate compares against the in-repo brute-force path with the dev-dependency oracles as a second opinion; a descriptor that overstates a capability fails conformance (FR-153).
- **ScaNN is the least-proven item.** It ships only with its descriptor under-claiming rather than over-claiming, and its recall is bounded by a measured oracle comparison (`003` R20 precedent).
- **Multi-node gate depends on the existing harness.** If the live multi-node harness cannot cover a transfer/reshard sub-case, that case is written and marked with an explicit reason rather than silently skipped — and the capability table reflects the honest status (SC-010).

## Next Step

Run `/speckit-tasks` to generate `tasks.md` from this plan and the Phase 1 artifacts.
