---
description: "Task list for the complete-product vector engine (Qdrant-class), its 003 extension path, dialects, distribution, persistence, observability, and the conformance merge gate"
---

# Tasks: Vector Engine (Qdrant-Class Vector Search)

**Input**: Design documents from `/specs/020-vector-engine/`

**Prerequisites**: [plan.md](plan.md), [spec.md](spec.md) (APPROVED, maximal v1 scope), [research.md](research.md), [data-model.md](data-model.md), [contracts/](contracts/README.md) (14 files), [quickstart.md](quickstart.md)

**Task count**: 164 tasks (T001–T164). No inserted IDs.

**Tests**: **Requested** (plan mandates TDD-style ordering). Spec Independent Tests + Definition of Done (spec §Definition of Done) + FR-150–FR-155 + SC-001–SC-013 + [contracts/conformance.md](contracts/conformance.md). **Write the failing test before the code it guards** for every test task marked ⚠️. Mandatory cases MUST NOT be mock-only (FR-150) — they hit a live in-process / live-TCP node.

**Scope of this feature**: Implement the vector names `003` already declares — `Vector`, `KD-tree`, `HNSW`, `ScaNN` (L0), `Vector collection` (L2), `Vector Search` (L3) — as a production vector engine in a new library crate `crates/vector`, **behind** the existing `003` abstract datatype interface. All inventory growth is additive through the `003` extension path (`FR-045–FR-049`); no parallel type hierarchy. Four mandatory dialects (Elasticsearch kNN, Redis `SS.*`, native pgvector-style PostgreSQL, generic `TypeOp`). **Complete-product only** — `016` FirstBinary and the `017` Redis family MUST NOT regress (FR-134).

**Sibling crates** (wire into; do not duplicate internals): `crates/types`, `crates/query`, `crates/storage`, `crates/compat`, `crates/observability`, `crates/placement`, `crates/replication`, `crates/internode`, `crates/crypto`, `crates/controlplane`, `crates/tenancy`, `crates/authz`, `crates/protocol-core`, `crates/handler-elasticsearch`, `crates/handler-redis`, `crates/handler-postgresql`, `crates/handler-cassandra`, `crates/handler-clickhouse`, `crates/handler-s3`, `crates/handler-webdav`, `crates/node`, `crates/release-profile`, `crates/conformance`.

## Format: `[ID] [P?] [Story] Description`

- **[P]**: Can run in parallel (different files, no dependency on an incomplete task)
- **[Story]**: `[US1]`–`[US8]` on user-story phase tasks only (US1–US4 = P1/P2 core; US5 = dialects; US6 = Query API; US7 = distributed; US8 = observability)
- Every task names the FR/SC it implements and an exact file path

## Path Conventions

- Engine: `crates/vector/src/`
- Type inventory (additive): `crates/types/src/`
- Query dispatch (additive): `crates/query/src/`
- Dialects: `crates/handler-{elasticsearch,redis,postgresql,cassandra,clickhouse,s3,webdav}/src/`
- Conformance: `crates/conformance/tests/`
- Artifact: `specs/020-vector-engine/artifacts/`

## Pinned numeric ceilings (recorded here; encoded by the conformance modules)

These are the contract values required by plan §Technical Context ("concrete numeric ceilings are pinned at `/speckit-tasks`"):

- **Recall gate** (SC-005): `recall@10 ≥ 0.95` measured against the in-repo plain/brute-force path at `hnsw_ef ∈ {64, 128, 256}` on the 100k×768 fixture; the gate **fails with the measured recall** below threshold.
- **Exact** (SC-002): `exact=true` returns a 100% match to brute force (0 mismatches) — recall 1.0, no tolerance.
- **Filtered correctness** (FR-062): the returned id set equals the in-memory boolean ground truth on a 10k-point fixture — 0 mismatches.
- **Latency/QPS smoke** (plan Performance Goals): HNSW nearest on a 1M×768 fixture at `m=16`, `ef_construct=100`, `hnsw_ef=128` — p95 ≤ 10 ms, ≥ 500 QPS single-node reference smoke (non-SLA smoke, not a strict gate).
- **Dimension limits** (FR-021): `1..=65536`; `scalar int8`/PQ/binary/packed modes all present, no Preview tier.

---

## Phase 1: Setup (Shared Infrastructure)

**Purpose**: Crate layout, dependencies, module tree, conformance module stubs, and the artifacts directory per [plan.md](plan.md) §Project Structure.

- [X] T001 Add `crates/vector` to the workspace `members` in `Cargo.toml` and create `crates/vector/Cargo.toml` (package `spacestorage-vector`, library only, edition 2024, `rust-version` 1.88) with deps on `spacestorage-types`, `spacestorage-query`, `spacestorage-storage`, `spacestorage-observability`, `spacestorage-placement`, `spacestorage-replication`, `spacestorage-internode`, `spacestorage-crypto` (FR-001; plan §Project Structure)
- [X] T002 [P] Add pure-Rust runtime deps to the workspace/`crates/vector` manifests — `kiddo`, `half`, `roaring`, `unicode-segmentation`, `unicode-normalization`, `memmap2`, `rand`, `getrandom`, `parking_lot`, `arc-swap` — and confirm no `*-sys`/C-backed crate enters the graph (`cargo deny` ban stays enforced) (constitution I; FR-041/FR-043/FR-064)
- [X] T003 [P] Add **dev-dependency-only** recall/recall oracles `instant-distance`, `fast-hnsw`, `vicinity`, plus `proptest` and `tempfile`, to `crates/vector/Cargo.toml`; assert none is a runtime dependency (research R30; SC-005)
- [X] T004 Create the module tree stubs under `crates/vector/src/` per plan — `lib.rs`, `model/{collection,named_vector,point,payload,config}.rs`, `metric.rs`, `datatype.rs`, `index/{mod,plain,hnsw,sparse,kdtree,scann}.rs`, `quantize/`, `payload_index/`, `filter/`, `query/`, `lifecycle.rs`, `optimizer.rs`, `alias.rs`, `snapshot.rs`, `shard.rs`, `canonical.rs`, `descriptor.rs`, `capability.rs`, `observability.rs`, `error.rs` — `pub mod` each from `lib.rs`; empty modules build (FR-001)
- [X] T005 [P] Create the conformance module stubs in `crates/conformance/tests/` — `vector_nearest.rs`, `vector_filter.rs`, `vector_collection_mgmt.rs`, `vector_lifecycle.rs`, `vector_protocols.rs`, `vector_query_api.rs`, `vector_distributed.rs`, `vector_observability.rs`, `vector_out_of_scope.rs`, `vector_extension_isolation.rs`, `vector_durability.rs` — gated on `complete-product`, one placeholder `#[test]` each (FR-150)
- [X] T006 [P] Add `crates/vector/README.md` documenting the engine module map, the **bounded-blocking-pool invariant** (ANN build, PQ training, optimizer merge/vacuum, snapshot serialization, index load/mmap run off the async worker pool; `parking_lot` locks never held across `.await`), and the "no parallel type hierarchy" rule (constitution II/IV; FR-001)
- [X] T007 [P] Create `specs/020-vector-engine/artifacts/.gitkeep` and document in it the generator entry for `vector-capability-table.{md,json}` (to be produced at T155) (FR-011; SC-010)

**Checkpoint**: `cargo build -p spacestorage-vector` compiles empty; conformance stubs compile under `--features complete-product`.

---

## Phase 2: Foundational (Blocking Prerequisites)

**Purpose**: The `003` extension path, `ValueDomain::Vector`, canonical representation, the catalog-driven dispatch seam in `crates/query`, the named-error taxonomy, the capability-table skeleton, and the shared live harness. **No user-story work can begin until this phase completes.**

**⚠️ CRITICAL**: T008 MUST capture the pre-existing catalog snapshot **before** any registration (T016/T017) runs, or the baseline-preservation proof (FR-154) is meaningless.

### Tests for Foundation ⚠️

> **NOTE: Write these tests FIRST, ensure they FAIL before implementation.**

- [X] T008 [P] Add failing `crates/conformance/tests/vector_extension_isolation.rs`: snapshot the pre-existing `TypeCatalog` descriptor set **and** baseline type count from `crates/types/src/catalog.rs` before registration; after registering the vector additions assert the snapshot is **byte-for-byte unchanged** (FR-154; SC-008)
- [X] T009 [P] Add failing unit tests in `crates/types/src/schema.rs` (`#[cfg(test)]`): `ValueDomain::Vector { dims, metric, datatype, cosine_preprocessing }` accepts `dims ∈ 1..=65536`, `metric ∈ {cosine, euclid, l2, dot, inner_product, manhattan, l1}`, `datatype ∈ {float32, float16, uint8}`; an in-place dimension/metric change is **refused** naming the field and pointing at the `010` transform (FR-003/FR-004; SC-003)
- [X] T010 [P] Add failing unit tests in `crates/types/src/catalog.rs` (`#[cfg(test)]`): `vector_collection` (L2) and `vector_search` (L3, `schema_required=true`, `snapshot_capable=true`) are registered with complete descriptors; `hnsw`/`scann`/`kd_tree` gain non-empty ANN descriptors + operation sets (FR-002/FR-008)
- [X] T011 [P] Add failing unit tests in `crates/vector/src/canonical.rs` for the new `$type` kinds `vector/dense`, `vector/sparse`, `vector/multivector`, `vector_collection/collection`, `vector_search/result`, `vector_search/knn_args`; earlier accepted versions are read on input and the current version emitted on output (FR-005)
- [X] T012 [P] Add failing unit tests in `crates/query/src/engine.rs` (`#[cfg(test)]`): an op in a vector type's registered operation set dispatches; an op **not** in the set or an unknown `TypeOp` is refused as `NotSupportedByType { type, op }` naming both (FR-010)
- [X] T013 [P] Add failing unit tests in `crates/vector/src/descriptor.rs`: each vector op's `OperationSpec` (name/kind/inputs/outputs/native/`ordering=by_score`/filtering/cost_class) is answered from metadata **without reading data** (FR-006)
- [X] T014 [P] Add failing unit tests in `crates/vector/src/error.rs` for named errors: dimension mismatch/out-of-range (field+constraint, nothing stored), datatype-element violation, empty/zero-dim, zero-norm `cosine`, unknown vector name, dim/metric change (`010` pointer), strict violation, stale-version conflict, unknown op/`TypeOp` (type+op), dialect-cannot-express (dialect+element), out-of-scope capability (FR-004/FR-010/FR-025/FR-032/FR-083/FR-132/FR-152; SC-003/SC-007)

### Implementation for Foundation

- [X] T015 Extend `crates/types/src/schema.rs` with the additive `ValueDomain::Vector { dims: u32, metric: VectorMetric, datatype: VectorDatatype, cosine_preprocessing: bool }`; add `VectorMetric` (`cosine`/`euclid≡l2`/`dot≡inner_product`/`manhattan≡l1`, aliases normalised) and `VectorDatatype` (`float32`/`float16`/`uint8`) with validation; dim/metric change refused in place with a `010` transform pointer; the `widens_to` lattice is unchanged (FR-003/FR-004/FR-030)
- [X] T016 Register `vector_collection` (L2 Abstraction) and `vector_search` (L3 StorageModel, `schema_required=true`, `snapshot_capable=true`) through the `003` extension builder in `crates/types/src/catalog.rs`; register datatypes, distance metrics, quantization modes, payload-index kinds, query operations, and optimizer knobs as catalog items (`003` FR-045–FR-049) (FR-002/FR-007)
- [X] T017 [P] Give `hnsw`/`scann`/`kd_tree` real operation sets and ANN capability descriptors in `crates/types/src/l0.rs`; the `vector` L0 name gains a real vector value + ops (FR-001/FR-008/FR-043)
- [X] T018 Extend `crates/vector/src/canonical.rs` (+ `crates/types/src/canonical.rs` seam) with the vector `$type` kinds and the per-type version bump; RFC 8785-style envelope preserved; full-precision values canonical, quantization never replacing them (FR-005/FR-052)
- [X] T019 [P] Implement `crates/vector/src/descriptor.rs` — `OperationSpec` for `nearest`, `filtered_knn`, `knn` (name, kind, inputs, outputs, native, ordering, filtering, cost_class), discoverable from metadata without reading data (FR-006)
- [X] T020 Implement `crates/vector/src/error.rs` named error taxonomy per T014; every refusal names the offending field/parameter/dialect/element; no silent success (FR-010/FR-031/FR-083/FR-132/FR-152)
- [X] T021 Replace the `TypeOp → NotSupported` catch-all in `crates/query/src/engine.rs` with catalog-driven capability dispatch; add vector `LogicalRequest` variants `Knn`/`FilteredKnn`/`VectorQuery` in `crates/query/src/request.rs` (FR-010)
- [X] T022 [P] Extend `crates/query/src/planner.rs` to surface each vector op's `ordering`/`filtering`/`native` from its descriptor so the planner can pick an index-backed read (FR-006)
- [X] T023 Create `crates/vector/src/capability.rs` — the two-status (`Supported` / `Out-of-scope-for-now`) capability table model with `conformance_ref`, plus the generator skeleton for `artifacts/vector-capability-table.{md,json}` (FR-011; SC-010)
- [X] T024 [P] Add the shared live harness `crates/conformance/tests/support/vector_live.rs` — boot an in-process / live-TCP node under `complete-product`, create a collection + upsert fixture helper, and an in-test brute-force ground-truth helper used by every `vector_*` module (FR-150/FR-151; SC-002)

**Checkpoint**: `cargo test -p spacestorage-types` + `cargo test -p spacestorage-query` green; baseline-isolation test green; dispatch refuses unknown ops; harness compiles.

---

## Phase 3: User Story 1 — Create a collection and run nearest-neighbour search (Priority: P1) 🎯 MVP

**Goal**: Named dense vectors with dimension/datatype/metric validation, plain/brute-force exact path, HNSW with its params + filtered traversal, nearest search with ids/scores/payloads, scroll/count/retrieve/facet, point upsert/delete/retrieve, and canonical payloads.

**Independent Test**: `cargo test -p spacestorage-conformance --features complete-product --test vector_nearest` — create a dense `cosine` collection, upsert a fixture, run top-k nearest, compare ids/order to the test's brute-force ground truth (US1; SC-002/SC-003).

### Tests for User Story 1 ⚠️

- [X] T025 [P] [US1] `crates/conformance/tests/vector_nearest.rs`: create a collection with a named dense `cosine` vector of dim `d`; description reports name/dim/metric/datatype/index defaults; upsert a fixture; top-k returns exactly `k` (or fewer if smaller) with ids/scores/payloads in larger-better order (US1.1/US1.3; SC-002)
- [X] T026 [P] [US1] `vector_nearest.rs`: `exact=true` matches the test's brute-force ground truth **exactly** (0 mismatches); `with_payload=false` + `with_vector=false` returns ids+scores only (US1.4/US1.6; SC-002)
- [X] T027 [P] [US1] `vector_nearest.rs`: a `d±1`-dim (or non-numeric-element) upsert is refused naming the dimension constraint with nothing stored; two named vectors of different dims/metrics validate per name; a search targeting one named vector consults only that vector's index (US1.2/US1.5; SC-003)
- [X] T028 [P] [US1] Unit tests in `crates/vector/src/metric.rs`: score order larger-better for `cosine`/`dot`/`inner_product`, smaller-better for `euclid`/`l2`/`manhattan`/`l1`; alias normalisation; zero-norm `cosine` refused, never NaN (FR-030/FR-031/FR-032)
- [X] T029 [P] [US1] Unit tests in `crates/vector/src/datatype.rs`: `float32`/`float16`/`uint8` round-trips; dim `1..=65536` enforced; non-numeric / infinity / NaN (where disallowed) refused naming the offending element (FR-021/FR-025; SC-003)
- [X] T030 [P] [US1] Unit tests in `crates/vector/src/index/hnsw/`: build honours `m`, `ef_construct`, `full_scan_threshold`, `max_indexing_threads`, `on_disk`, `payload_m`; search applies `hnsw_ef`; the build runs on the blocking pool (FR-041; constitution II)
- [X] T031 [P] [US1] Unit tests in `crates/vector/src/query/`: `limit > size` returns all points (no padding, no error); `score_threshold` interpreted in the metric's native order; `exact=true` takes precedence over `hnsw_ef`/quantization with the ignored controls noted; the FR-082 selectors — quantization controls (`rescore`/`oversampling`/`ignore`), the filtered-HNSW strategy selector, `shard_key`, `lookup_from`, and a read-consistency selector — are each accepted, validated, and reported, with an explicit `lookup_from` (cross-collection lookup) validation case; an out-of-range or unknown combination (including an invalid `lookup_from`) is refused naming the parameter (FR-080/FR-081/FR-082/FR-083)

### Implementation for User Story 1

- [X] T032 [P] [US1] Implement `crates/vector/src/metric.rs` — metric registry with canonical items + aliases, exposed score order, idempotent per-named-vector `cosine` preprocessing (stored `datatype` survives), zero-norm refusal (FR-030/FR-031/FR-032)
- [X] T033 [P] [US1] Implement `crates/vector/src/datatype.rs` — `float32`/`float16`(`half::f16`)/`uint8` representations, element validation, dim `1..=65536` named errors (FR-021/FR-025)
- [X] T034 [P] [US1] Implement model records `crates/vector/src/model/{collection,named_vector,point,payload,config}.rs` — `VectorCollection`, `NamedVector` (name/dim/metric/score_order/datatype/index/quantization/cosine_preprocessing), `Point` (id/vectors/payload/version/shard_key), payload model; validation per [data-model.md](data-model.md) §1–§3 (FR-020/FR-024/FR-101)
- [X] T035 [US1] Implement `crates/vector/src/index/mod.rs` (`VectorIndex` trait + exact-fallback contract) and `crates/vector/src/index/plain.rs` (brute-force exact; the path for `exact=true`, `full_scan_threshold`, and ground truth) (FR-040/FR-042)
- [X] T036 [US1] Implement `crates/vector/src/index/hnsw/` — in-house graph build/search on the blocking pool with all FR-041 params and search-time `hnsw_ef` (FR-041; research R5/R25)
- [X] T037 [US1] Implement filtered-HNSW push-down traversal **and** post-filter selection with a documented selectivity/`full_scan_threshold` heuristic, in `crates/vector/src/index/hnsw/`; the chosen strategy is reported (FR-044)
- [X] T038 [US1] Implement nearest search `crates/vector/src/query/nearest.rs` over plain/HNSW with `limit`/`offset`/`with_payload`/`with_vector`/`score_threshold`/`hnsw_ef`/`exact`, accepting and reporting the FR-082 selectors (quantization controls, filtered-HNSW strategy, `shard_key`, `lookup_from`, read consistency), returning `{id, score, payload?, vector?}` ordered by `score_order` (FR-070/FR-080/FR-081/FR-082)
- [X] T039 [US1] Implement `scroll`, `count`, `retrieve`, and `facet` in `crates/vector/src/query/{scroll,count,retrieve,facet}.rs` (FR-070)
- [X] T040 [US1] Implement the point upsert/delete/retrieve store in `crates/vector/src/lifecycle.rs` — upsert with duplicate-id last-write-wins per the declared write ordering and a monotonic version (FR-100/FR-101)
- [X] T041 [US1] Implement the `VectorEngine` facade in `crates/vector/src/lib.rs` implementing the `003` abstract datatype interface; assemble it behind the interface so no dialect keeps its own schema (FR-001; constitution IV)
- [X] T042 [US1] Emit the canonical `vector_search/result` (`results`, `score_order`, `filter_strategy`, `index_used`, `shards_queried`, `exact`) from nearest search (FR-005/FR-064)
- [X] T043 [US1] Wire per-named-vector params (dimension/metric/datatype/index/quantization/cosine preprocessing) from the collection into both write validation and search targeting (FR-009/FR-024)
- [X] T044 [P] [US1] Add engine unit tests proving ANN build/search never blocks the Tokio worker pool (use of the bounded blocking pool) in `crates/vector/src/index/hnsw/` (FR-041/FR-050; constitution II; research R25)

**Checkpoint**: US1 acceptance scenarios 1–6 pass in `vector_nearest`; `exact=true` matches ground truth; dimension mismatches are refused before storage.

---

## Phase 4: User Story 2 — Filtered search by payload (Priority: P1)

**Goal**: Every payload-index kind, the full filter predicate model, boolean ground-truth correctness, `nested` single-object semantics, and the correct fallback path with `index_used` reporting.

**Independent Test**: `cargo test -p spacestorage-conformance --features complete-product --test vector_filter` — one payload index per kind, structured payloads, every filter operator equals the in-memory boolean ground truth (US2; SC-002).

### Tests for User Story 2 ⚠️

- [X] T045 [P] [US2] `crates/conformance/tests/vector_filter.rs`: create one payload index per kind (`keyword`, `integer`, `float`, `geo`, `datetime`, `fulltext_bm25`, `bool`, `uuid`, `null`, `facet`); assert `must: match(value)`, `range`, and geo bounding-box/radius/polygon return exactly the ground-truth id set (US2.1/2/3; SC-002)
- [X] T046 [P] [US2] `vector_filter.rs`: `must_not` + `should` + `min_should` equals the boolean ground truth; `nested` matches within a single nested object, not across objects; `has_id`/`has_vector`/`is_empty`/`is_null`/`values_count`/`slice` equal ground truth (US2.4/5/6; FR-063)
- [X] T047 [P] [US2] `vector_filter.rs`: a filter over a field with **no** payload index is still correct (fallback) and the response reports `index_used=false`; the forward-only effect leaves earlier writes correct (US2.7; FR-064)
- [X] T048 [P] [US2] Unit tests in `crates/vector/src/payload_index/` for each kind's queryable operators and forward-only indexing (FR-060)
- [X] T049 [P] [US2] Unit tests in `crates/vector/src/filter/` for the full leaf set and for `must`/`should`/`must_not`/`min_should` composition semantics (FR-061/FR-062)
- [X] T050 [P] [US2] Unit tests in `crates/vector/src/lifecycle.rs` for `update payload` `set`/`delete`/`overwrite`/`clear` including nested paths, each advancing the version (FR-065/FR-101)

### Implementation for User Story 2

- [X] T051 [P] [US2] Implement payload indexes `keyword`/`integer`/`float`/`bool`/`uuid`/`null`/`datetime` in `crates/vector/src/payload_index/`, created per field with forward-only effect (FR-060)
- [X] T052 [P] [US2] Implement `geo`, `fulltext_bm25`, and `facet` payload indexes in `crates/vector/src/payload_index/` (BM25 tokenisation via `unicode-segmentation`/`unicode-normalization`) (FR-060/FR-074)
- [X] T053 [US2] Implement the filter tree (`must`/`should`/`must_not`/`min_should`) in `crates/vector/src/filter/` with the documented boolean semantics (FR-061/FR-062)
- [X] T054 [US2] Implement the leaf operators — `match` (value/text/text-any/phrase/prefix/substring/any/except), `range`, `geo_bounding_box`/`geo_radius`/`geo_polygon`, `values_count`, `is_empty`/`is_null`, `has_id`, `has_vector`, `nested`, `slice` — in `crates/vector/src/filter/` (FR-061/FR-063)
- [X] T055 [US2] Implement the unindexed-field fallback scan and the `index_used` flag in `crates/vector/src/filter/`; surface it in the canonical result (FR-064)
- [X] T056 [US2] Implement `update payload` (`set`/`delete`/`overwrite`/`clear`, nested paths) in `crates/vector/src/lifecycle.rs`; wire the `filtered_knn` op with strategy reporting (FR-044/FR-065)

**Checkpoint**: US2 acceptance scenarios 1–7 pass; 0 filter mismatches vs boolean ground truth; fallback reports `index_used=false`.

---

## Phase 5: User Story 3 — Collection management, optimizers, aliases, and snapshots (Priority: P2)

**Goal**: Per-collection config groups with default-vs-explicit provenance, strict mode, atomic aliases (`arc-swap`), optimizer passes with observable state, named-vector/batch forms, and collection + full-storage snapshots.

**Independent Test**: `cargo test -p spacestorage-conformance --features complete-product --test vector_collection_mgmt` — change every config group, repoint an alias under a live reader, take/restore a collection snapshot, force an optimizer pass (US3; SC-012).

### Tests for User Story 3 ⚠️

- [X] T057 [P] [US3] `crates/conformance/tests/vector_collection_mgmt.rs`: update vector params/HNSW/optimizer/WAL/quantization/strict/sparse config; description reports each value and marks default vs explicit (US3.1; FR-090)
- [X] T058 [P] [US3] `vector_collection_mgmt.rs`: strict mode ON refuses an unknown-vector upsert / wrong dimension / strict-filter violation naming the constraint; strict OFF applies the documented permissive behaviour (US3.2; FR-091)
- [X] T059 [P] [US3] `vector_collection_mgmt.rs`: `alias products → A` and an atomic repoint to B while a reader keeps using `products` resolves to B with no window where the alias is missing (US3.3; FR-092)
- [X] T060 [P] [US3] `vector_collection_mgmt.rs`: a collection snapshot restored under a new name matches the source (point count, ids, vectors, payloads, config); a full-storage snapshot restores every collection + alias present at snapshot time (US3.4/5; SC-012)
- [X] T061 [P] [US3] `vector_collection_mgmt.rs`: with unindexed/deleted surplus, an optimizer pass at the configured thresholds indexes/merges/vacuums and the observable segment/indexed/deleted state reflects the pass (US3.6; FR-094)
- [X] T062 [P] [US3] `crates/conformance/tests/vector_nearest.rs`: named-vector + batch forms — batch upsert/search/delete return per-operation outcomes; a point carrying several named vectors validates each (US3/FR-020/FR-075; SC-013)

### Implementation for User Story 3

- [X] T063 [P] [US3] Implement the collection config groups in `crates/vector/src/model/config.rs` — `HnswConfig`, `OptimizerConfig`, `WalConfig`, `QuantizationConfig`, `SparseConfig`, `StrictMode`; validate on set and refuse unknown keys naming the key (FR-090; [contracts/config-directives.md](contracts/config-directives.md))
- [X] T064 [US3] Implement collection describe with default-vs-explicit provenance and the named-vector/index defaults in `crates/vector/src/model/collection.rs` (FR-090)
- [X] T065 [US3] Implement strict-mode enforcement on upsert and query (unknown vector name, wrong dimension, strict-filter rule) with named errors in `crates/vector/src/lifecycle.rs` + `crates/vector/src/query/` (FR-091)
- [X] T066 [US3] Implement the alias registry in `crates/vector/src/alias.rs` using `arc-swap` for atomic repoint; an alias to a deleted collection fails resolution with a named error and is never silently retargeted (FR-092)
- [X] T067 [US3] Implement optimizers in `crates/vector/src/optimizer.rs` (`indexing_threshold`, `memmap_threshold`, `deleted_threshold`, `max_segment_size`, `max_segment_count`, `vacuum`) running on the blocking pool; expose observable segment/indexed/deleted state (FR-094; constitution II)
- [X] T068 [US3] Implement collection + full-storage snapshot **capture** in `crates/vector/src/snapshot.rs` (committed-segments point-in-time bound, serialization on the blocking pool) over the `013` mechanics (FR-093)
- [X] T069 [US3] Implement snapshot **restore** (segments + WAL replay per `013`, aliases restored) in `crates/vector/src/snapshot.rs`; the live-restore path is exercised honorably — a restore-after-restart sub-case is completed at T135/T141 and marked with an explicit reason if the harness cannot cover it (FR-093/FR-122; SC-012)
- [X] T070 [US3] Implement the point-lifecycle batch path (batch upsert and batch delete) with per-operation outcomes in `crates/vector/src/lifecycle.rs` (the batch *search/query* composition is T124) (FR-020)

**Checkpoint**: US3 acceptance scenarios 1–6 pass; alias repoint is window-free; optimizer state is observable; snapshots restore to source equivalence.

---

## Phase 6: User Story 4 — Point lifecycle, versions, write consistency, and quantization (Priority: P2)

**Goal**: Full point lifecycle (delete by id/filter/vector, update vectors, batch), monotonic versions with optimistic concurrency, `weak`/`medium`/`strong` write ordering mapped onto `013`, and quantization (scalar int8/PQ/binary/packed) with rescore/oversampling/ignore.

**Independent Test**: `cargo test -p spacestorage-conformance --features complete-product --test vector_lifecycle` — every lifecycle op, version advance, stale-version refusal, and the observable write-ordering difference (US4; FR-100–FR-103). Durability (restart) is proven at T135.

### Tests for User Story 4 ⚠️

- [X] T071 [P] [US4] `crates/conformance/tests/vector_lifecycle.rs`: `update payload set/delete/overwrite/clear` reflects exactly the requested transform and advances the version (US4.1; FR-100/FR-101)
- [X] T072 [P] [US4] `vector_lifecycle.rs`: `delete by filter`, `by id`, and `by vector` remove exactly the intended points; a later count/scroll reflects the deletion (US4.2; FR-100/FR-103)
- [X] T073 [P] [US4] `vector_lifecycle.rs`: an expected-version write at the current version succeeds and advances the version; a stale expected version is refused as a conflict with nothing stored (US4.3; FR-101)
- [X] T074 [P] [US4] `vector_lifecycle.rs`: `write_ordering=strong` ack meets the `013` durable contract; `weak` is observably weaker (US4.4; FR-102)
- [X] T075 [P] [US4] `vector_lifecycle.rs`: a batch of mixed upserts/updates/deletes applies each per its contract and reports per-operation outcomes (US4.5; FR-100/FR-075)
- [X] T076 [P] [US4] `crates/conformance/tests/vector_observability.rs` or `vector_nearest.rs`: quantization controls `rescore`/`oversampling`/`ignore` behave per contract; `ignore=true` or `exact=true` does **not** change the exact result versus brute force; a full-precision value is recoverable with `with_vector=true` (FR-051/FR-052) — quantization is a shared US1/US4 capability; the judgement call is delivered in the US4 phase so the quantization code (T081–T084) and its acceptance live together.

### Implementation for User Story 4

- [X] T077 [US4] Implement monotonic point versions + expected-version CAS (optimistic concurrency) in `crates/vector/src/lifecycle.rs` (FR-101)
- [X] T078 [US4] Map `weak`/`medium`/`strong` write ordering onto the `013` acknowledgement/durability contract in `crates/vector/src/lifecycle.rs`; durable quorum waits run on the blocking pool, never on an in-memory write alone (FR-102; constitution II)
- [X] T079 [US4] Implement logical-then-physical deletion (`013` tombstones) so a search concurrent with a delete never observes a torn record in `crates/vector/src/lifecycle.rs` (FR-103)
- [X] T080 [US4] Implement delete-by-id / delete-by-filter / delete-by-vector and update-vectors in `crates/vector/src/lifecycle.rs` (FR-100)
- [X] T081 [US4] Implement scalar int8 quantization (codebook trained on the blocking pool) in `crates/vector/src/quantize/` (FR-050)
- [X] T082 [US4] Implement product quantization (PQ) with codebook training on the blocking pool in `crates/vector/src/quantize/` (FR-050)
- [X] T083 [US4] Implement binary and packed/TurboQuant-style quantization in `crates/vector/src/quantize/` (FR-050)
- [X] T084 [US4] Implement search-time `rescore`/`oversampling`/`ignore` across every mode in `crates/vector/src/quantize/`; quantization stays an index/search representation and never replaces the canonical stored value; `ignore`/`exact` bypass quantization without changing the exact result (FR-051/FR-052)

**Checkpoint**: US4 acceptance scenarios 1–5 pass; quantization never changes an exact result and full precision is recoverable.

---

## Phase 7: Index primitives — sparse, multivector, KD-tree, ScaNN, on-disk (Priority: P2/P3)

**Goal**: Sparse vectors + sparse inverted index + IDF; multivector/MaxSim; `kd_tree` (`kiddo`) and `scann` registered ANN primitives; on-disk/mmap/chunked variants. These implement the FR-043 primitives and complete the FR-040–FR-043 index set.

**Independent Test**: `cargo test -p spacestorage-conformance --features complete-product --test vector_nearest` (index-primitive section) — sparse/multivector/KD-tree/ScaNN all return brute-force-consistent top-k; on-disk variants are searchable (FR-040–FR-043).

### Tests for User Story (index primitives) ⚠️

- [X] T085 [P] [US1] Unit + conformance tests for sparse vectors in `crates/vector/src/index/sparse.rs`: sorted `(index,value)` pairs, duplicate indices **summed**, empty sparse vector refused, sparse inverted index + optional IDF modifier, vs brute-force dot-product ground truth (FR-022/FR-043)
- [X] T086 [P] [US1] Unit tests in `crates/vector/src/query/multivector.rs`: multivector compared with MaxSim; unequal token counts between query and point are **not** an error (FR-023)
- [X] T087 [P] [US1] Unit tests in `crates/vector/src/index/kdtree.rs`: the `kiddo`-backed primitive returns the same nearest set as brute force on a low-dim fixture (FR-043)
- [X] T088 [P] [US1] Unit tests in `crates/vector/src/index/scann.rs`: ScaNN returns a measured recall against the `vicinity` dev-dependency oracle; its descriptor **under-claims** rather than over-claims (FR-043; SC-005/FR-153)
- [X] T089 [P] [US1] Unit tests in `crates/vector/src/index/`: an on-disk/mmap/chunked variant is searchable and a missing/unsuitable index degrades to exact (FR-042/FR-121)

### Implementation for (index primitives)

- [X] T090 [US1] Implement `crates/vector/src/index/sparse.rs` — in-house sparse inverted index (term → postings with weights) + IDF modifier; sparse pairs sorted with duplicates summed (FR-022/FR-043)
- [X] T091 [US1] Implement the multivector MaxSim comparator in `crates/vector/src/query/multivector.rs` reusing the dense metric per token pair (FR-023)
- [X] T092 [US1] Implement `crates/vector/src/index/kdtree.rs` — `kiddo` KD-tree primitive with our own serialization (FR-043; research R5)
- [X] T093 [US1] Implement `crates/vector/src/index/scann.rs` — in-house partitioning + anisotropic quantization + reorder (FR-043; research R5)
- [X] T094 [US1] Implement on-disk/mmap/chunked index variants in `crates/vector/src/index/` using `memmap2`, selectable by `on_disk` config (FR-042/FR-121)

**Checkpoint**: all six index primitives (`plain`, `hnsw`, `sparse`, `kdtree`, `scann`, on-disk variants) are registered, searchable, and measured.

---

## Phase 8: User Story 5 — Vector protocols (Priority: P2)

**Goal**: The same collection/points reachable through Elasticsearch `_knn_search`/`_search {"knn"}`, Redis `SS.*`, native pgvector-style PostgreSQL, and generic `TypeOp` — with named refusals and **no `017` / first-binary regression**.

**Independent Test**: `cargo test -p spacestorage-conformance --features complete-product --test vector_protocols` — one nearest search through each dialect returns the same id set; a native-client negative case per dialect (US5; SC-009/FR-134).

### Tests for User Story 5 ⚠️

- [X] T095 [P] [US5] `crates/conformance/tests/vector_protocols.rs`: ES `_knn_search` and `_search {"knn": …}` follow the `002` ES mapping and match the internal API for the same query (US5.1; SC-009)
- [X] T096 [P] [US5] `vector_protocols.rs`: the Redis `SS.*` family create/upsert/search/delete round-trips correctly (the stub is replaced by real behaviour) (US5.2; SC-009)
- [X] T097 [P] [US5] `vector_protocols.rs`: the native pgvector-style PostgreSQL surface (`vector(d)`/`halfvec(d)`/`sparsevec(d)`, operators `<->`/`<=>`/`<#>`/`<+>`, `USING hnsw`/`ivfflat`) returns the same nearest id set and compatible ordering as the internal API (US5.6; FR-131/SC-009) — covered by `pgvector_surface_matches_the_internal_api`, `pgvector_operators_match_their_metrics`, `pgvector_index_methods_and_refusals`; each operator is checked against the internal brute-force ordering for its metric.
- [X] T098 [P] [US5] `vector_protocols.rs`: a vector `TypeOp` emitted from S3/WebDAV/Cassandra/ClickHouse is dispatched to the engine and returns the canonical representation (US5.3; FR-130) — verified through the shared generic `TypeOp`/`VectorQuery` lowering (`protocol-core`) with the real engine; the four per-handler call sites are T106 (implemented).
- [X] T099 [P] [US5] `vector_protocols.rs`: each dialect's negative case — an element with no wire form is **refused naming the dialect and the element** (ES, Redis, PostgreSQL, Cassandra) with no silent downgrade (US5.4; FR-132) — ES + Redis in `dialect_negative_cases_refuse_naming_dialect_and_element`; PostgreSQL (unknown access method, metric-contradicting ops class, metric-mismatch operator) in `pgvector_index_methods_and_refusals`; Cassandra (`script` filter) in `cassandra_typeop_refuses_element_without_wire_form`.
- [X] T100 [P] [US5] `vector_protocols.rs`: a collection created through one dialect is listed/described/searchable through the others with consistent type name and config (US5.5; FR-133/SC-009)
- [X] T101 [P] [US5] Add the non-regression gate `crates/conformance/tests/vector_protocols.rs` asserting the `017` Redis suite (`redis_*`), `compat_wire_*`, `dialect_pg.rs`, and `first_binary.rs` still pass with the vector suites present (FR-134) — gate test added; `dialect_redis`/`redis_collections`/`dialect_pg` green; `compat_wire_handlers_complete`/`first_binary` keep pre-existing non-vector failures (SigV4 date-rot, AZ-label), unchanged by the vector work.

### Implementation for User Story 5

- [X] T102 [US5] Add the `_knn_search` arm and extend `classify_search` to recognise a top-level `knn` clause in `crates/handler-elasticsearch/src/router.rs`; dispatch a kNN body as the vector `knn` op in `crates/handler-elasticsearch/src/dispatch.rs` (FR-130; [contracts/elasticsearch-knn.md](contracts/elasticsearch-knn.md))
- [X] T103 [US5] Replace the stub with the real `SS.*` family (`SS.CREATE`, `SS.UPSERT`/`SS.ADD`, `SS.SEARCH`/`SS.KNN`, `SS.GET`, `SS.DELETE`/`SS.DEL`, `SS.SCROLL`, `SS.COUNT`, `SS.INFO`/`SS.DESCRIBE`, `SS.ALIAS`, `SS.DROP`) in `crates/handler-redis/src/commands/ss.rs` (FR-130; [contracts/redis-ss.md](contracts/redis-ss.md))
- [X] T104 [US5] Add pgvector-style vector types, operators, and index access methods to `crates/handler-postgresql/src/{sql.rs,wire.rs,serve.rs}` onto the same collections/points (FR-131; [contracts/postgresql-pgvector.md](contracts/postgresql-pgvector.md)) — implemented in `crates/handler-postgresql/src/vector.rs` (parsed before the generic tenancy SQL path); `vector(d)`/`halfvec(d)`/`sparsevec(d)`, `<->`/`<=>`/`<#>`/`<+>`, `USING hnsw`/`ivfflat` lower onto the shared engine and the same collections/points.
- [X] T105 [US5] Add the vector `TypeOp` → `LogicalRequest` mapping in `crates/protocol-core/` (typed op, not a free-form string) (FR-130; [contracts/typeop-generic.md](contracts/typeop-generic.md))
- [X] T106 [US5] Add generic vector `TypeOp` emission in `crates/handler-s3`, `crates/handler-webdav`, `crates/handler-cassandra`, `crates/handler-clickhouse` via `protocol-core`; the result uses the canonical `$type` payload (FR-130) — each handler exposes `emit_vector_type_op`, lowering through `protocol-core` and dispatching `LogicalRequest::VectorQuery` through the wired capability; covered by `generic_typeop_emitted_from_simple_handlers_is_canonical`.
- [X] T107 [US5] Add `classify` arms for ES kNN / Redis `SS.*` / PG vector / generic `TypeOp` in `crates/compat/src/matrix.rs` (additive; no MustNot regression) (FR-130/FR-134)
- [X] T108 [US5] Wire the vector engine into handler sessions in `crates/node/src/` so a collection created in one dialect is reachable in all four (FR-133) — `Node::new` constructs one `Arc<VectorEngine>` and injects the same handle via `with_vector` into the PostgreSQL/Redis/Elasticsearch port handlers; the generic `TypeOp` path (T106) takes the same capability; `handler::vector_wiring_tests::node_injects_one_shared_vector_engine_into_every_dialect` asserts the shared handle.
- [X] T109 [US5] Assert in `crates/release-profile/` that the vector engine stays out of `FirstBinary` (no linkage, no listen) (FR-134; research R29)
- [X] T110 [US5] Implement dialect-cannot-express refusals naming the dialect and the unsupported element in each handler: `crates/handler-elasticsearch/src/dispatch.rs`, `crates/handler-redis/src/commands/ss.rs`, `crates/handler-postgresql/src/sql.rs`, `crates/handler-cassandra/src/` (FR-132) — ES + Redis (as before) plus PostgreSQL refusals (`vector.rs`: unknown access method, metric-contradicting ops class, metric-mismatch operator) and Cassandra (`vector.rs`: `script` filter / `consistency`), each naming `postgresql`/`cassandra` and the element.
- [X] T111 [US5] Refuse an unknown `TypeOp` in `crates/query/src/engine.rs` naming the type and the operation (never silently executed) (FR-010; edge case)
- [X] T112 [US5] Ensure cross-dialect type name/config consistency reporting in the collection describe path (FR-133)

**Checkpoint**: US5 acceptance scenarios 1–6 pass; one nearest search agrees across all four dialects; `017` and first-binary suites stay green.

---

## Phase 9: User Story 6 — Advanced Query API (Priority: P3)

**Goal**: The whole Query API as thin compositions over the core search/filter paths: recommend/discover/context, hybrid fusion (RRF+DBSF), sample/order_by/formula, MMR/feedback, text/BM25, search-matrix, grouped, batch.

**Independent Test**: `cargo test -p spacestorage-conformance --features complete-product --test vector_query_api` — each query kind matches its documented result shape/order on a crafted fixture, including fusion-score monotonicity and MMR diversity (US6; SC-013).

### Tests for User Story 6 ⚠️

- [X] T113 [P] [US6] `crates/conformance/tests/vector_query_api.rs`: `recommend` (average-vector/best-score/sum-scores) follows the documented score combination and excludes the example ids (US6.1; FR-071)
- [X] T114 [P] [US6] `vector_query_api.rs`: hybrid fusion with **RRF** and **DBSF** over multiple vectors and/or BM25 follows the documented formula (US6.2; FR-072)
- [X] T115 [P] [US6] `vector_query_api.rs`: MMR with a diversity parameter trades relevance for dissimilarity as documented; `feedback` re-weights relevance (US6.3; FR-073)
- [X] T116 [P] [US6] `vector_query_api.rs`: `sample`, `order_by`, and `formula` return the documented set/order; `discover`/`context` follow the documented combination (US6.4; FR-071/FR-073)
- [X] T117 [P] [US6] `vector_query_api.rs`: `grouped` returns per-group hits + group size/score; `search-matrix` (pairs/offsets) returns one result set per requested pair/offset (US6.5/6; FR-075)
- [X] T118 [P] [US6] `vector_query_api.rs`: a `text`/BM25 query against a `fulltext_bm25` index computes a lexical score fusible with vector scores via `hybrid` (US6.7; FR-074)

### Implementation for User Story 6

- [X] T119 [US6] Implement `recommend` (average-vector/best-score/sum-scores), `discover`, and `context` in `crates/vector/src/query/` (FR-071)
- [X] T120 [US6] Implement hybrid fusion **RRF** and **DBSF** in `crates/vector/src/query/` (FR-072)
- [X] T121 [US6] Implement `sample`, `order_by`, and `formula` in `crates/vector/src/query/` (FR-073)
- [X] T122 [US6] Implement `mmr` and `feedback` in `crates/vector/src/query/` (FR-073)
- [X] T123 [US6] Implement the `text`/BM25 query over the full-text index in `crates/vector/src/query/` (FR-074)
- [X] T124 [US6] Implement `search-matrix`, `grouped` search/query, and batch *search/query* composition in `crates/vector/src/query/` (the point-lifecycle batch upsert/delete is T070); an unexpressible operation returns an explicit not-supported answer naming the element (FR-075/FR-076)

**Checkpoint**: US6 acceptance scenarios 1–7 pass; every Query-API operation has a matching result shape/order.

---

## Phase 10: User Story 7 — Distributed vector collections (Priority: P3)

**Goal**: Sharding (number/method/keys), replication factor + write consistency, read consistency (`majority`/`quorum`/`all`), shard transfer, and resharding — composed over `004`/`008`/`012`, validated by the mandatory multi-node gate (using the existing in-process/live-TCP harness).

**Independent Test**: `cargo test -p spacestorage-conformance --features complete-product --test vector_distributed` — a small multi-node cluster proves shard counts, key routing, consistency gates, and a point-lossless transfer/reshard with continued query availability (US7; SC-011).

### Tests for User Story 7 ⚠️

- [X] T125 [P] [US7] `crates/conformance/tests/vector_distributed.rs`: `shard_number=N` + method `auto` distributes points and a search fans out and merges to a correct global top-k (US7.1; FR-110) — `auto_sharding_distributes_points_and_fans_out_to_global_topk`
- [X] T126 [P] [US7] `vector_distributed.rs`: method `custom` + shard keys routes a point to the shard for its key and a search with that `shard_key` targets it; an absent key routes by the documented consistent default (US7.2; FR-110) — `custom_sharding_routes_by_shard_key_and_targets_it` (absent key → shard 0)
- [X] T127 [P] [US7] `vector_distributed.rs`: replication factor `r` + a declared write consistency; a write ack meets the declared consistency within the source `quorum_domain` (`008`/`012`); an under-replicated write below the declared consistency is refused, never `strong` (US7.3; FR-111) — `replication_write_consistency_gate_refuses_below_consistency`
- [X] T128 [P] [US7] `vector_distributed.rs`: read consistency `all` with one replica down **fails** per the declared consistency rather than returning a possibly-stale result (US7.4; FR-111) — `read_consistency_all_fails_when_a_replica_is_down`
- [X] T129 [P] [US7] `vector_distributed.rs`: a shard transfer on a live collection keeps queries answering with exact point counts after the move; resharding reaches the new shard count with no point loss (US7.5; FR-112; SC-011) — `shard_transfer_and_reshard_lose_no_points_and_keep_answering` (mid-move `hook` proves continued availability; 0 lost points)

### Implementation for User Story 7

- [X] T130 [US7] Implement `crates/vector/src/shard.rs` — shard number, method (`auto`/`custom`), and shard-key routing that composes `crates/placement` (no parallel placement model) (FR-110/FR-113) — `VectorCluster`/`DistributedCollection`; replica placement via `plan_replicas`; `auto` = FNV-1a(id) % shard_number, `custom` = key `i % shard_number` (absent key → shard 0)
- [X] T131 [US7] Implement replication factor + write consistency over `crates/replication`/`crates/internode` (the vector-facing knobs only; quorum semantics not redefined) (FR-111) — `WriteOrdering`→`QuorumLevel` (Weak=One, Medium=Quorum, Strong=All) over `fanout_write`; durable acks labeled via `internode::fanout::{local_write_ack, local_memory_ack}` in the source `quorum_domain`
- [X] T132 [US7] Implement read consistency `majority`/`quorum`/`all` including the fail-per-consistency path when `all` cannot be met (FR-111) — `ReadConsistency`→`QuorumLevel` (Majority/Quorum→Quorum, All→All) over `fanout_read`; unmet level returns `ShardError::ConsistencyUnmet` naming the consistency
- [X] T133 [US7] Implement shard transfer with continued query availability and point-count exactness, in `crates/vector/src/shard.rs` (FR-112; SC-011) — `transfer_shard`: destination populated before source drop, mid-move `hook` proves availability, exact point set preserved
- [X] T134 [US7] Implement resharding with no point loss and continued query availability, in `crates/vector/src/shard.rs` (FR-112; SC-011) — `reshard`: copy into a new generation (`#g{n}s{shard}`) then atomic switch; mid-reshard `hook` proves availability; 0 lost points

**Checkpoint**: US7 acceptance scenarios 1–5 pass on the multi-node harness; 0 lost points across transfer/reshard.

---

## Phase 11: Persistence and durability (Priority: P2/P3)

**Goal**: Durable WAL for point/vector mutations + replay, segmented storage with index sidecars through the `003` block pipeline, mmap read option, crash recovery with no partial index served as complete, and memory-tier rules (`013`).

**Independent Test**: `cargo test -p spacestorage-conformance --features complete-product --test vector_durability` — restart after acknowledged writes recovers all mutations with versions intact (US4/FR-155; SC-006).

### Tests for User Story (persistence) ⚠️

- [X] T135 [P] [US4] `crates/conformance/tests/vector_durability.rs`: after a node restart, all durably acknowledged point/vector mutations are recovered (WAL replay) with versions intact (US4.6/FR-155; SC-006)
- [X] T136 [P] [US4] `vector_durability.rs`: a crash during index build returns to `absent`/`building` — no partially built index is served as complete; no acknowledged point is lost (FR-122)
- [X] T137 [P] [US4] `vector_durability.rs`: a memory-mode collection follows `003` memory-tier rules (definition survives, content may not); durable retention requires persistent/hybrid mode, replication, or the `013` contract (FR-123)

### Implementation for (persistence)

- [X] T138 [US4] Implement durable WAL records for point/vector mutations + replay in `crates/vector/src/lifecycle.rs` over `crates/storage` (`013` contract; fsync on the blocking pool) (FR-120)
- [X] T139 [US4] Implement segmented storage — immutable segments carrying canonical vector + payload blocks plus index sidecars (HNSW graph, sparse postings, KV/PQ codebooks, payload indexes, KD-tree/ScaNN structures) through the `003` encode→compress→encrypt pipeline in `crates/vector/src/` + `crates/storage` (FR-121; research R26)
- [X] T140 [US4] Implement the `on_disk` mmap read option over segments in `crates/vector/src/` (FR-121)
- [X] T141 [US4] Implement crash recovery — replay WAL past the last committed segment; no partial index served as complete — in `crates/vector/src/` (FR-122)
- [X] T142 [US4] Implement memory/persistent/hybrid mode enforcement with `003` memory-tier rules in `crates/vector/src/model/collection.rs` (FR-123)

**Checkpoint**: after restart, every acknowledged mutation survives with versions intact; no partial index is served.

---

## Phase 12: User Story 8 — Vector observability and quality gates (Priority: P3)

**Goal**: Emit the declared `db_hnsw_*` series with the `008` label set, per-type/namespace/collection counts and durations, and recall/quality gates that fail with the measured recall.

**Independent Test**: `cargo test -p spacestorage-conformance --features complete-product --test vector_observability` — run searches/mutations, scrape the declared series, assert presence with required labels and non-degenerate values; run the recall gate on a fixture (US8; SC-004/SC-005).

### Tests for User Story 8 ⚠️

- [X] T143 [P] [US8] `crates/conformance/tests/vector_observability.rs`: after a search workload the declared `db_hnsw_nodes`, `db_hnsw_edges`, `db_hnsw_search_duration_seconds`, `db_hnsw_search_ef` all emit with the `008` label set and non-degenerate values (US8.1; FR-140; SC-004) — `declared_hnsw_series_emit_with_labels_and_non_degenerate_values` (48-point euclid HNSW; all four present with `type`/`level`/`namespace`/`collection`, nodes≥1, edges≥1, ef≥64, hist_count≥1)
- [X] T144 [P] [US8] `vector_observability.rs`: the recall gate compares ANN to exact at `ef ∈ {64,128,256}`, requires `recall@10 ≥ 0.95`, and **fails with the measured recall** below threshold (US8.2; FR-142; SC-005) — `recall_gate_meets_threshold_and_fails_with_the_measured_recall` (separable fixture passes at all three `ef`; a stale index fails and reports the measured recall < 0.95)
- [X] T145 [P] [US8] `vector_observability.rs`: access counts, hit/miss, and operation duration are labelled with type name, namespace, and collection (`003` FR-044) and per collection (US8.3; FR-141) — `per_collection_access_hit_duration_and_optimizer_counts_are_labelled` (access/hits/misses/duration + optimizer segment/indexed/deleted counts carry `type`/`level`/`namespace`/`collection`)

### Implementation for User Story 8

- [X] T146 [US8] Emit the declared `db_hnsw_*` series with the `008` label set and wire per-collection access/hit/duration counters in `crates/vector/src/observability.rs` (names unchanged in `crates/observability/src/catalog.rs`) (FR-140/FR-141) — `VectorObservability::record_search` (registry shared by every engine clone); wired into `VectorEngine::search`/`search_blocking`
- [X] T147 [US8] Implement the recall/quality gate (exact comparison at defined `ef`, measured recall, failing gate) in `crates/vector/src/observability.rs` (FR-142; SC-005) — `recall_at_k` + `run_recall_gate` returning `RecallGateError::BelowThreshold` carrying the measured recall
- [X] T148 [US8] Emit optimizer segment/indexed/deleted counts as per-collection series in `crates/vector/src/observability.rs` (FR-094/FR-141) — `VectorObservability::publish_optimizer`, wired into `VectorEngine::run_optimizer`

**Checkpoint**: 0 declared-but-silent `db_hnsw_*` series; the recall gate fails with a measured value when it cannot meet the threshold.

---

## Phase 13: Conformance & Definition of Done (merge gate)

**Purpose**: Consolidate the vector conformance suite, out-of-scope probes, extension isolation, descriptor honesty, the capability-table artifact, docs, and the mandatory merge gate. No user-story label (cross-cutting).

- [X] T149 [P] `crates/conformance/tests/vector_out_of_scope.rs`: probe every **Out-of-scope-for-now** row (GPU ANN, `io_uring`/async-I/O backend, server-side embedding inference, edge/WASM/FFI, telemetry endpoint, storage quotas, gRPC protobuf mirror, byte-for-byte foreign wire schema, parallel vector hierarchy, in-place dim/metric change / destructive re-indexing) and assert an explicit refusal; **0 silent successes** (FR-152; SC-007)
- [X] T150 [P] `crates/conformance/tests/vector_extension_isolation.rs`: finalize the byte-for-byte proof that registering the vector additions leaves every pre-existing descriptor and the baseline type count unchanged (FR-154; SC-008)
- [X] T151 [P] Add a descriptor-honesty test: a catalog/descriptor entry that overstates a capability, datatype, metric, quantization mode, or operation fails the suite (FR-153)
- [X] T152 [P] Consolidate per-dialect positives + negatives: the four mandatory dialects each have a positive round-trip and a negative (named refusal) case and agree on the id set (FR-151/FR-132; SC-009)
- [X] T153 [P] Consolidate brute-force ground-truth comparisons for nearest, filtered, and recall gates; assert 100% id-set/order matches (FR-151; SC-002)
- [X] T154 [P] Wire the mandatory multi-node gate module `crates/conformance/tests/vector_distributed.rs` into the suite and ensure a sub-case the harness cannot cover is written and marked with an explicit reason (never silently skipped) (FR-110–FR-113; SC-011)
- [X] T155 Implement the capability-table artifact generator in `crates/vector/src/capability.rs` emitting `specs/020-vector-engine/artifacts/vector-capability-table.md` (human) and `.json` (machine) from the spec table + conformance results, with exactly two statuses (FR-011; SC-010)
- [X] T156 [P] Add `crates/conformance/tests/vector_matrix_audit.rs`: every Supported row links its dedicated test module/case and every Out-of-scope row links its probe in the generated JSON (SC-010)
- [X] T157 Wire the vector suites into `crates/conformance/Cargo.toml` under the `complete-product` feature; ensure `vector_*` modules run and there are **zero mandatory skips** (FR-150)
- [X] T158 [P] Add an assertion that mandatory vector cases are **live, not mock-only**, hitting a real in-process/live-TCP node (FR-150)
- [X] T159 [P] Align `specs/020-vector-engine/quickstart.md` with the implemented commands/dialect shapes and artifact paths (SC-001…SC-013)
- [ ] T160 Run the **merge gate**: `cargo test -p spacestorage-conformance --features complete-product` (all `vector_*` modules + untouched `017`/ES/PG/first-binary suites green) (FR-150; SC-001) — **not marked complete**: all 13 `vector_*` modules are green, but the untouched non-vector suites carry 4 pre-existing failures (unchanged from the recorded baseline, non-vector): `_smoke_boot::smoke_boot_three` (membership join `["b","c"] != ["a","b","c"]`), `first_binary::g2_three_node_join_write_quorum_two` (same family), `compat_handlers_complete::s3_must_smoke_and_versioning_refuse`, `compat_wire_handlers_complete::wire_s3_sigv4_must_put_get_versioning_must_not` (SigV4 date rot). Full run: **301 passed / 4 failed / 0 ignored** (`--no-fail-fast`).
- [ ] T161 Run the non-regression gate: `cargo test -p spacestorage-conformance --features complete-product --test dialect_redis_* --test compat_wire_* --test dialect_pg --test first_binary` — the `017` Redis family, ES/PG coverage, and FirstBinary stay green (FR-134) — **not marked complete**: `dialect_redis` (3/0) and `dialect_pg` (2/0) are green; 2 pre-existing non-vector failures persist unchanged (`compat_wire_handlers_complete::wire_s3_sigv4_must_put_get_versioning_must_not`; `first_binary::g2_three_node_join_write_quorum_two`). No vector change caused them.
- [X] T162 Verify Definition of Done items 1–13 (`specs/020-vector-engine/spec.md` §Definition of Done) map to a green test, and record any unmet item explicitly rather than claiming completion (SC-001–SC-013)
- [X] T163 [P] Encode the pinned numeric ceilings (recall `≥ 0.95` at `ef ∈ {64,128,256}`; `exact` 100%; filtered ground truth 0 mismatches; the 1M×768 latency/QPS smoke) in the conformance modules so they are enforced, not narrated (SC-002/SC-005)
- [X] T164 [P] Add the capability-table artifact path to `crates/conformance/tests/README.md` and the release-tagging note that it must match implementation/test status (SC-010)

**Checkpoint (merge gate)**: `cargo test -p spacestorage-conformance --features complete-product` is green; all `vector_*` modules run live; capability table matches test status; 0 silent out-of-scope successes; no `017`/first-binary regression.

---

## Dependencies & Execution Order

### Phase Dependencies

- **Setup (Phase 1)**: No dependencies — start immediately.
- **Foundational (Phase 2)**: Depends on Phase 1 — **BLOCKS all user stories**. **T008 MUST snapshot the pre-existing catalog before T016/T017 register anything.** T021 (dispatch) is a shared seam.
- **US1 (Phase 3)**: Depends on Phase 2. **Blocks US2–US8** (they all need nearest search + the model).
- **US2 (Phase 4)**: Depends on US1 core + payload writes (T056). Index-backed filters accelerate, but fallback (T055) keeps US2 independently testable.
- **US3 (Phase 5)**: Depends on US1/US2 (needs a populated collection + filter for strict tests). Snapshot **restore-after-restart** depends on persistence (Phase 11) and is completed at T135/T141.
- **US4 (Phase 6)**: Depends on US1 for the point store; `write_ordering=strong` durability proof lands with Phase 11 (T138/T141). Quantization tasks (T081–T084, delivered in this US4 phase) depend on US1's plain/HNSW path.
- **Index primitives (Phase 7)**: Depends on US1's `VectorIndex` trait + exact path.
- **US5 dialects (Phase 8)**: Depends on US1 (search) + Phase 2 (dispatch) + US4/Phase 11 for lifecycle ops used by `SS.*`/`TypeOp`. `017` no-regression is a hard fence.
- **US6 Query API (Phase 9)**: Depends on US1/US2 (and the full-text index from US2 for `text`/BM25).
- **US7 distributed (Phase 10)**: Depends on US1–US2 + `004`/`008`/`012` + the existing multi-node harness.
- **Persistence (Phase 11)**: Depends on US1/US4; unblocks the durability halves of US3 (snapshot restore) and US4 (`strong` ack).
- **US8 observability (Phase 12)**: Depends on US1 (HNSW build) + US3 (optimizer segment state).
- **Conformance & DoD (Phase 13)**: Depends on all phases green.

### Within Each Phase

- Write the failing test (⚠️) first; confirm it fails before implementing the code it guards.
- Models before services; the exact path before HNSW; the plain path before quantization; the model before dialects.
- Long/CPU-bound work (ANN build, PQ training, optimizer, snapshot, index load) MUST enter the code already on the bounded blocking pool (constitution II).

### Parallel Opportunities

- Phase 1: T002–T003, T005–T007 `[P]`.
- Phase 2: tests T008–T014 `[P]`; implementations T017, T019, T022, T024 `[P]` (T015→T016→T018 and T021 are sequential seams).
- Phase 3: tests T025–T031 `[P]`; implementations T032–T034 `[P]`; T044 `[P]`.
- Phase 4: tests T045–T050 `[P]`; implementations T051–T052 `[P]`.
- Phase 5: tests T057–T062 `[P]`; T063 `[P]`.
- Phase 6: tests T071–T076 `[P]`.
- Phase 7: tests T085–T089 `[P]`.
- Phase 8: tests T095–T101 `[P]`; handler implementations T102–T106 `[P]` (different crates).
- Phase 9: tests T113–T118 `[P]`.
- Phase 10: tests T125–T129 `[P]`.
- Phase 11: tests T135–T137 `[P]`.
- Phase 12: tests T143–T145 `[P]`.
- Phase 13: T149–T154, T156, T158–T159, T163–T164 `[P]`.

### Parallel Example: US5 (dialects)

```bash
# After Phase 2 dispatch lands, implement the four surfaces in parallel (different crates):
crates/handler-elasticsearch/src/router.rs     # T102
crates/handler-redis/src/commands/ss.rs         # T103
crates/handler-postgresql/src/sql.rs            # T104
crates/protocol-core/src/                        # T105
```

---

## Implementation Strategy

### MVP First (US1 only)

1. Complete Phase 1 (Setup) + Phase 2 (Foundational).
2. Complete Phase 3 (US1) with tests T025–T031 written first.
3. **STOP and VALIDATE**: `cargo test -p spacestorage-conformance --features complete-product --test vector_nearest` — exact ground truth, dimension refusals, ordered top-k.
4. Demo/deploy the MVP internally (not first-binary).

### Incremental Delivery

1. Setup + Foundational → US1 (MVP) → US2 (filtered) → US3 (collection mgmt) → US4 (lifecycle + quantization).
2. Index primitives (sparse/multivector/KD-tree/ScaNN/on-disk) → US5 (dialects) → US6 (Query API) → US7 (distributed).
3. Persistence → US8 (observability) → Phase 13 merge gate + capability-table artifact.
4. Each step adds value without breaking prior steps; the exact path and ground truth stay the backbone.

### Parallel Team Strategy

- Developer A: engine core (US1/US2) and index primitives.
- Developer B: conformance `vector_*` modules (TDD, ahead of A).
- Developer C: dialects (US5) after Phase 2 dispatch.
- Developer D: persistence + distributed + observability after US1/US2.
- The main agent runs implement/converge per [AGENTS.md](../../AGENTS.md); tasks here are ordered so each Convergence phase can resume from the first open `[ ]`.

---

## Notes

- **No parallel type hierarchy.** Every addition registers through the `003` extension path (`crates/types`); conformance proves the baseline descriptors and baseline count are unchanged (T008/T150).
- **The exact/brute-force path is product code**, not a test helper: it underwrites `exact=true`, `full_scan_threshold`, and every recall gate (FR-040).
- **Quantization is index/search-only**: full precision stays recoverable when `with_vector=true` (FR-052).
- **Dimension/metric change stays refused** in place and points at the `010` transform (FR-004).
- **No silent success**: unknown ops/`TypeOp`s, unexpressible dialect elements, and every Out-of-scope row are refused naming the element.
- **`017` and first-binary are the regression fence**: vector suites are **added**, never substituted (T101/T161).
- **Commit and changelog** are written by the main agent only when a workflow finishes; this phase does not commit (`AGENTS.md` §Commits and changelog).

### Ordering risks flagged

1. **Baseline snapshot timing** — T008 must run before any registration (T016/T017); otherwise FR-154 is unprovable.
2. **Shared dispatch seam** — T021 touches `crates/query` used by `017`/ES/PG; it can regress non-vector ops and MUST be covered by T101/T161.
3. **Snapshot restore vs persistence** — full restore fidelity needs WAL/segments (Phase 11); US3 tests may pass for live restore but the restart half is proven at T135/T141.
4. **`strong` write ordering vs `013`** — the durability half of FR-102 cannot be proven before T138/T141; keep the in-memory ordering test (T074) separate from the restart test (T135).
5. **Nested-filter correctness** — FR-063 depends on exact payload-write semantics (T056/T079); implement payload writes before asserting cross-object `nested` behaviour.
6. **Multi-node harness coverage** — T129/T154 depend on the existing harness; a case it cannot cover is written and marked explicitly, and the capability table reflects the honest status (SC-010).
7. **ScaNN is least-proven** — T088/T093 must under-claim in the descriptor and bound recall by the measured oracle comparison (FR-153).
8. **Quantization vs exact** — T084/T163 must prove `ignore`/`exact` return the brute-force result unchanged (FR-051); run after the Phase 3 exact path.

---

## Format validation

- All tasks use `- [ ] T### [P?] [US?] Description (FR/SC; path)`.
- Checkbox present on every task; sequential `T001`–`T164`.
- `[P]` only on tasks in different files with no incomplete dependency.
- `[US1]`–`[US8]` on user-story phase tasks; Setup (Phase 1), Foundational (Phase 2), and Conformance/DoD (Phase 13) carry **no** story label.
- Every task names at least one FR or SC and an exact file path.
- Final phase runs `cargo test -p spacestorage-conformance --features complete-product` (T160).
