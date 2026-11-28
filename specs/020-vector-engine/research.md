# Research: Vector Engine (020)

Phase 0 decisions for `specs/020-vector-engine`. Every Technical Context item is resolved below; no `NEEDS CLARIFICATION` remains. Spec clarifications (maximal v1 scope, no Preview tier, pgvector mandatory) are taken as given, and `specs/003-type-system/research.md` (especially **R20**) is taken as a binding prior for ANN strategy.

The external `Qdrant` project is used as **design inspiration only** (R28): it is not a dependency, is not vendored, and no source is copied.

---

## R1 — Where the vector engine lives in the workspace

- **Decision**: One new library crate `crates/vector` (`spacestorage-vector`) holds the engine, assembled behind the existing `003` abstract datatype interface. All type-inventory growth stays inside `crates/types`; all capability dispatch changes stay inside `crates/query`; the four dialect surfaces are added in their existing handler crates.
- **Rationale**: `003` R1 already places engine crates **below** `types` (`codec`, `crypto`, `storage`, `placement`); `vector` is the same kind of engine crate and must not become a second type system. Keeping registration in `crates/types` makes FR-046/FR-154 ("registration changes nothing existing") a single-file, compile-time-visible property. Handlers stay thin adapters (constitution, Arch. Contracts).
- **Alternatives considered**: a `vector-types` + `vector-engine` pair (rejected: two crates where the type inventory must remain the single owner); putting the engine inside `crates/query` (rejected: `query` is the protocol-agnostic planner/executor, not a datatype owner, and every dialect would then diverge from the abstract interface); a crate per index (rejected: six crates of boilerplate with a shared segment/lock model).

## R2 — Registering the vector inventory through the `003` extension path

- **Decision**: Register `vector_collection` (L2 abstraction) and `vector_search` (L3 storage model) in `TypeCatalog` through the `003` FR-045–FR-049 builder; give `hnsw`/`scann`/`kd_tree` (already L0 creatable names) real operation sets and ANN descriptors instead of empty ops; register datatypes, distance metrics, quantization modes, payload-index kinds, query operations, and optimizer knobs as catalog items. The baseline descriptor set and the baseline type count are unchanged (`003` FR-046).
- **Rationale**: FR-001/FR-002/FR-007/FR-008/FR-010 all route through the extension path; the existing `hyperloglog` registration (`017`) is the precedent for "add items + operations, change no baseline descriptor". A registry-driven catalog also lets the planner and conformance harness discover vector capabilities from metadata without reading data (FR-006).
- **Alternatives considered**: adding a `Kind::Vector` level or a parallel `VectorTypeCatalog` (rejected: a parallel hierarchy — constitution, Arch. Contracts); mutating the L0 descriptors in place and bumping their version (rejected: FR-046 forbids altering baseline descriptors — additions must be new items/params); hard-coding the inventory in the engine (rejected: FR-006 requires descriptor-driven discovery).

## R3 — `ValueDomain::Vector` shape and dimension/metric immutability

- **Decision**: Extend `crates/types/src/schema.rs` with an additive `ValueDomain::Vector { dims: u32, metric: VectorMetric, datatype: VectorDatatype, cosine_preprocessing: bool }`. Dimension is `1..=65536`; the metric set is `cosine | euclid | l2 | dot | inner_product | manhattan | l1` with aliases normalised to canonical items; `datatype ∈ {Float32, Float16, Uint8}` (packed is an index representation, R12/R32). Changing `dims` or `metric` stays **refused in place** (`003` FR-017b) with an error naming the field and pointing at the `010` transform. The `widens_to` lattice is unchanged (dimension is never a widening).
- **Rationale**: FR-003/FR-004 + `003` FR-024a/FR-043. `ValueDomain` is the driver-facing vocabulary (`003` R14) and already has a `vector(f32, dims)` intent; making it a first-class variant with metric + datatype is the additive extension the spec asks for. Refusing dimension/metric change in place is the decision the spec's Assumptions and clarification table fix.
- **Alternatives considered**: a free-form `VectorOption` string bag (rejected: no validation, drivers cannot render a typed column); storing metric outside the domain on the collection only (rejected: a per-field domain must be self-describing so a driver can render it and a read can validate it); permitting in-place dimension change with a background re-index (rejected: FR-017b/FR-004 make it a `010` transform).

## R4 — Canonical representation for vector values and vector op payloads

- **Decision**: Keep canonical v1 (`{"$d":…,"$type":"<type>/<kind>","$v":1}`, RFC 8785-style canonicalisation) and extend it (per-type version bump, `003` R19) with vector `$type` kinds: a dense vector value (`datatype`, `dims`, element array), a sparse value (sorted `(index, value)` pairs; duplicate indices summed, R10), a multivector value (token array of dense vectors, R11), and canonical payloads for `vector_collection`, `vector_search`, and the `knn`/`filtered_knn`/`nearest` op results. Earlier accepted versions are read on input; the current version is emitted on output (FR-005).
- **Rationale**: FR-005 and `003` FR-042 require exactly one self-describing, versioned representation per type and acceptance of earlier versions. Reusing the JSON-shaped v1 envelope keeps ES `_source`/Redis/PG translation byte-stable and avoids a binary form (which would need base64 in JSON carriers, `003` R19).
- **Alternatives considered**: a binary canonical form (rejected: `003` R19); storing vectors only as packed quantized bytes (rejected: FR-052 requires full precision recoverable); one representation per protocol (rejected: violates "exactly one" — protocols must translate the single canonical form).

## R5 — ANN implementation strategy (reconciled with `003` R20)

- **Decision**: Implement in-house over our own storage: **HNSW** (a graph over our block pipeline with `m`, `ef_construct`, `full_scan_threshold`, `max_indexing_threads`, `on_disk`, `payload_m`, search-time `hnsw_ef`), **ScaNN** (partitioning + anisotropic quantization + reordering), and a **sparse inverted index**; use `kiddo` for the in-memory **KD-tree** structure with our own serialization. `instant-distance`, `fast-hnsw` (HNSW recall oracles) and `vicinity` (ScaNN oracle) are **dev-dependencies only**. Qdrant is design inspiration only (R28).
- **Rationale**: `003` R20 is binding — L0 primitives must support memory/persistent/hybrid modes and pass through the encode→compress→encrypt pipeline, which ANN crates cannot do (they own their files/serialization). Keeping them as oracles turns "our HNSW is correct" into a measured recall number.
- **Alternatives considered**: runtime `hnsw_rs` (rejected: second storage stack, locking model conflicts with async access); vendoring Qdrant (rejected: not Rust-trait-compatible, own storage, and forbidden); `simsimd` SIMD kernels (rejected: C bindings, Principle I). KD-tree via a hand-rolled structure (rejected in favour of `kiddo`, which `003` R20 already chose).

## R6 — Distance metrics, score order, and cosine preprocessing

- **Decision**: A metric registry with canonical items and aliases: `cosine`, `euclid`≡`l2`, `dot`≡`inner_product`, `manhattan`≡`l1`. Each metric exposes **score order**: larger-is-better for `cosine`/`dot`/`inner_product`; smaller-is-better for `euclid`/`l2` and `manhattan`/`l1`. `score_threshold` and result ordering are interpreted in the metric's native order and the order is reported on every result. `cosine` supports optional per-named-vector **preprocessing/normalization** (idempotent; normalizing the already-normalized is a no-op); a zero-norm vector under `cosine` is refused (or handled by the documented rule) — never NaN.
- **Rationale**: FR-030/FR-031/FR-032 and the spec Clarifications. `003` FR-024a's `l2`/`cosine`/`inner_product` is the floor; `manhattan`/L1 and the `euclid`/`dot` aliases are additive registered items.
- **Alternatives considered**: a single global "distance vs similarity" flag set by the client (rejected: FR-031 requires the metric to carry the order); normalising all `cosine` vectors implicitly with no opt-out (rejected: FR-032 makes preprocessing declarable per named vector and the stored `datatype` must survive preprocessing).

## R7 — Datatypes and dimension limits

- **Decision**: `float32` (`f32`), `float16` (`half::f16`, pure Rust), `uint8`. Dimension range `1..=65536` enforced on write and search with named errors; non-numeric / infinity / NaN (where disallowed) refused naming the offending element. Packed datatypes are **index/search representations** (FR-052), never the canonical stored value.
- **Rationale**: FR-021/FR-025 and `003` FR-043. `half` is the smallest pure-Rust way to get IEEE-754 binary16 with correct rounding.
- **Alternatives considered**: `f16` via a hand-rolled bit-twiddling module (rejected: `half` is audited and pure Rust); storing `float16` as `f32` internally and reporting `float16` (rejected: FR-052 requires a full-precision value recoverable at the declared datatype).

## R8 — Index abstraction and the mandatory exact path

- **Decision**: A `VectorIndex` trait with a **plain/brute-force** implementation that is always available and is the guaranteed fallback. `exact=true`, `full_scan_threshold` behaviour, and recall ground truth all use it. An ANN index that is absent, disabled, or unsuitable degrades to exact. Result ordering and filtering guarantees are declared per index in its capability descriptor.
- **Rationale**: FR-040/FR-042 and the spec's Assumption "plain/brute-force exact search is mandatory and cheap to keep"; it is the correctness backbone for SC-002/SC-005.
- **Alternatives considered**: making exact a test-only helper (rejected: FR-040 makes it a product path and the fallback for ANN); an always-on HNSW with no exact mode (rejected: `exact=true` must be exactly brute force).

## R9 — Filtered search: push-down vs post-filter

- **Decision**: Support both a **filtered-HNSW** traversal (filter pushed into the graph walk, using `payload_m` for payload-aware connectivity) and a **post-filter** strategy (search then filter, with `full_scan_threshold` deciding when exact is cheaper). Both must be correct; the chosen strategy is reported in the response. The default selection is a documented heuristic on estimated selectivity vs. `full_scan_threshold`.
- **Rationale**: FR-044 requires both modes correct and the strategy reportable; FR-064 requires a correct fallback and an "index used" indicator.
- **Alternatives considered**: post-filter only (rejected: low-selectivity filtered search then over-fetches badly); push-down only (rejected: some filters have no ANN-friendly form and exact is cheaper below the threshold).

## R10 — Sparse vectors and the sparse inverted index

- **Decision**: A sparse vector is sorted `(index, value)` pairs served by an in-house **sparse inverted index** (term → posting list of point ids with weights) with an optional **IDF modifier**. Duplicate indices are summed per the documented rule; an empty sparse vector is refused. Sparse vectors pair with the sparse index; a collection may declare sparse config.
- **Rationale**: FR-022/FR-043 and the spec edge case "sparse vector with duplicate indices: indices are summed".
- **Alternatives considered**: treating sparse as a dense vector with zeros (rejected: defeats the inverted index and the IDF modifier); reusing the full-text inverted index (rejected: different scoring — sparse is dot-product over weights, BM25 is a lexical model).

## R11 — Multivector / MaxSim

- **Decision**: A point may hold a multivector (a token-level array of dense vectors) compared with the **MaxSim** comparator (for each query token, the max similarity over point tokens, summed/normalised per the documented rule). Unequal token counts between query and point are **not** an error — the comparator handles shape mismatch. This reuses the dense metric per token pair.
- **Rationale**: FR-023 and the spec edge case "Multivector with unequal per-token counts ... the shape mismatch is not an error".
- **Alternatives considered**: averaging tokens into one dense vector (rejected: loses the late-interaction semantics that MaxSim exists for); refusing unequal counts (rejected explicitly by the spec edge case).

## R12 — Quantization

- **Decision**: Quantization modes **scalar int8**, **product quantization (PQ)**, **binary**, and **packed/TurboQuant-style**, each an index/search representation with **rescore**, **oversampling**, and **ignore** controls. Codebooks are trained on the blocking pool; `ignore=true` or `exact=true` bypasses quantization and MUST NOT change the exact result (FR-051). Quantization never replaces the canonical stored value (FR-052).
- **Rationale**: FR-050/FR-051/FR-052 and the capability table; the four modes are all "Supported", so all four must exist.
- **Alternatives considered**: shipping scalar int8 only and marking PQ/binary/packed Preview (rejected: the spec's maximal scope has **no Preview tier**); storing quantized vectors as the canonical value (rejected by FR-052).

## R13 — Payload field indexes

- **Decision**: Payload-index kinds **keyword, integer, float, geo, datetime, full-text/BM25, bool, uuid, null, facet**, creatable per field with **forward-only** effect on later writes (`003` FR-028 spirit). Geo feeds geo filters; full-text/BM25 feeds the text query and hybrid fusion; facet feeds facet counts.
- **Rationale**: FR-060 and the capability table. Forward-only is the `003` precedent for index adds and keeps a late index from silently rewriting history.
- **Alternatives considered**: backfilling indexes on create (rejected: FR-060 says forward-only, and a backfill would rewrite segments); a single generic index kind (rejected: the filter model needs kind-specific semantics — geo geometry, BM25 scoring, facet counting).

## R14 — Filter model and fallback reporting

- **Decision**: The full predicate model — `must`/`should`/`must_not`/`min_should`; `match` (value/text/text-any/phrase/prefix/substring/any/except); `range`; `geo_bounding_box`/`geo_radius`/`geo_polygon`; `values_count`; `is_empty`/`is_null`; `has_id`; `has_vector`; `nested`; `slice`. `must` = AND, `should` = OR with `min_should` minimum, `must_not` = NOT; a `nested` filter matches within **one** nested object. A filter over an unindexed field is still correct via a **fallback scan**, and the response **indicates whether an index was used** (FR-064).
- **Rationale**: FR-061/FR-062/FR-063/FR-064; the returned set must equal the boolean ground truth (SC-002).
- **Alternatives considered**: index-only filtering with an error for unindexed fields (rejected by FR-064); cross-object `nested` matching (rejected by FR-063).

## R15 — Query API composition

- **Decision**: The Query API is implemented as thin compositions over the core nearest + payload-filter paths, in one engine: `nearest`, `scroll`, `count`, `retrieve`, `facet`; `recommend` (average-vector / best-score / sum-scores); `discover`; `context`; `hybrid fusion` (**RRF** and **DBSF**); `sample`; `order_by`; `formula`; `MMR`; `relevance feedback`; `text/BM25`; `search-matrix` (pairs/offsets); `grouped` search/query; `batch`. Every listed operation is a v1 Supported promise (FR-070–FR-075). An operation that cannot be expressed by a rule (e.g. a filter with no wire form) returns an explicit not-supported answer (FR-076).
- **Rationale**: FR-075 makes the whole set v1; the spec Assumption "batch and grouped forms share the core engine". Composition keeps one search path to test.
- **Alternatives considered**: separate engines per query kind (rejected: duplicate search/lifecycle paths, inconsistent scoring); deferring fusion/MMR to Preview (rejected: no Preview tier).

## R16 — Collection config, strict mode, aliases, optimizers

- **Decision**: Per-collection config groups — **vector params**, **HNSW config**, **optimizer config**, **WAL config**, **quantization**, **strict mode**, **sparse-vectors config** — with the description reporting each value and whether it is a default or explicit. **Strict mode** refuses upserts/queries violating declared constraints (unknown vector name, wrong dimension, strict-filter rules) with named errors; permissive behaviour when off. **Aliases** address a collection by a stable name and repoint **atomically** (`arc-swap`: no reader observes a missing alias). **Optimizers** are governed by indexing threshold, memmap threshold, deleted threshold, segment count/size, and vacuum, and expose observable segment/indexed/deleted state (FR-090–FR-094).
- **Rationale**: FR-090–FR-094 and US3. Metadata (collection config, aliases) lives in controller/namespace metadata (`006`/`007`), consistent with `003`.
- **Alternatives considered**: alias repoint via a mutate-then-delete window (rejected: FR-092 forbids a window where the alias is missing); optimizers as no-ops with only counters (rejected: FR-094 requires observable segment/indexed state changes).

## R17 — Snapshots

- **Decision**: **Collection snapshots** and **full-storage snapshots** capture the segments committed at the moment of the snapshot; restore reproduces points, ids, vectors, payloads, config, and aliases (FR-093). The point-in-time bound is **documented** (consistent for committed segments at snapshot time) and reported (spec Assumption). Snapshot/restore reuse the `013` snapshot/PITR mechanics; snapshot serialization runs on the blocking pool.
- **Rationale**: FR-093 and the spec Assumption "snapshot bound is documented, not magical"; `013` owns the mechanics.
- **Alternatives considered**: a global stop-the-world lock for perfect consistency (rejected: unacceptable for a live collection; the documented committed-segment bound is the spec's choice); snapshot the whole data dir file-by-file without segment awareness (rejected: would not be point-in-time consistent across WAL + segments).

## R18 — Point lifecycle, versions, write ordering (over `013`)

- **Decision**: Point operations — upsert, delete (by id / by filter / by vector), update vectors, update payload (**set / delete / overwrite / clear**, nested paths), and batch forms with per-operation outcomes. Every point carries a **version**; a write MAY supply an expected version and is **refused as a conflict** on a stale version with nothing stored (optimistic concurrency). **Write ordering** `weak`/`medium`/`strong` maps onto the `013` durability/acknowledgement contract: `strong` ack means the `013` durable contract is met. Delete is logical-tombstone-then-physical; a search concurrent with a delete never observes a torn record (FR-100–FR-103).
- **Rationale**: FR-100–FR-103 and the constitution II durability rule; the spec Assumption "durability follows `013`".
- **Alternatives considered**: an in-memory version counter with no WAL (rejected: FR-120/FR-155 require restart survival); a per-collection total-order leader for every write (rejected: the data path is leaderless per constitution XII unless a type requests leadership).

## R19 — Distribution (over `004`/`012`/`008`) and the multi-node gate

- **Decision**: Sharding (**shard number**, method `auto`/`custom`, **shard keys**), **replication factor + write consistency**, **read consistency** (`majority`/`quorum`/`all`), **shard transfer**, and **resharding** are expressed as the L1 capability layer over `003` and executed by `004`/`012`; quorum/placement/ordering semantics are **not** redefined. A search fans out over relevant shards and merges to a correct global top-k; a custom-method point without a shard key routes by the documented default (consistently). A **mandatory multi-node conformance gate** (FR-110–FR-113 / SC-011) runs sharding, replication, read consistency, transfer, and resharding on the existing in-process/live-TCP multi-node harness with no point loss and continued query availability.
- **Rationale**: FR-110–FR-113 and the `113` requirement to express distribution as L1; the spec Assumption "distribution composes `004`/`012`" and makes the gate mandatory.
- **Alternatives considered**: a vector-specific placement/consensus model (rejected: parallel hierarchy and redefinition of `004`/`012`); deferring the distributed surface to Preview (rejected: no Preview tier and SC-011 is explicit).

## R20 — The four protocol surfaces and dialect non-regression

- **Decision**: Four mandatory surfaces mapping to the same collection/points without a second store:
  1. **Elasticsearch** — `_knn_search` and `_search {"knn": …}` (route + classifier added to `crates/handler-elasticsearch/src/router.rs`); the response follows the `002` ES mapping.
  2. **Redis** — the `SS.*` vector family becomes real in `crates/handler-redis/src/commands/ss.rs` (create/upsert/search/delete round-trip).
  3. **pgvector-style PostgreSQL** — native vector types, operators, and index access methods in `crates/handler-postgresql`, routing to the same points/ops (FR-131).
  4. **Generic `TypeOp`** — emitted from S3/WebDAV/Cassandra/ClickHouse through `protocol-core` and dispatched to the engine; the result uses the type's canonical representation.
  A dialect that cannot express a feature **refuses with a named error identifying the dialect and the unsupported element** — no silent downgrade (FR-132). A collection created through one dialect is visible/describable/searchable through the others with consistent type name/config (FR-133). The `017` Redis dialect family and existing ES/PG coverage MUST NOT regress (FR-134).
- **Rationale**: FR-130–FR-134; the constitution promises unmodified clients on a documented verb set, and the spec makes the dialect set mandatory.
- **Alternatives considered**: a gRPC/protobuf mirror (rejected: explicitly out-of-scope); a byte-for-byte Qdrant HTTP schema (rejected: parity is feature/semantic — `q.d.` Assumption); making Redis `SS.*` the only surface (rejected: FR-130's four surfaces are mandatory).

## R21 — Internal op contract and catalog-driven capability dispatch

- **Decision**: Define internal vector ops `knn`, `filtered_knn`, and `nearest` with typed **args** (target vector name, query vector/sparse/multivector, limit, offset, filters, search params) and a typed **result** (ids, scores, optional payloads/vectors, strategy, index-used flag, score order). Each is published as a **capability descriptor** (name, inputs, outputs, ordering/filtering guarantees, native flag) discoverable from metadata **without reading data** (FR-006). `crates/query` replaces the `TypeOp → NotSupported` catch-all (`engine.rs`) and the planner's op passthrough with catalog-driven capability answers: an op in the type's set dispatches to the engine; an unknown op or `TypeOp` is refused naming the type and operation (`003` FR-041 / FR-010).
- **Rationale**: FR-006/FR-010 and `003` R18 (metadata-only capability answers). This is the seam that makes the four dialects and the planner share one dispatch.
- **Alternatives considered**: per-dialect op strings with no shared descriptor (rejected: the planner could not choose native range/score ops and the capability table could not be generated); keeping the `NotSupported` catch-all and special-casing vector in each handler (rejected: FR-010 explicitly requires replacing it).

## R22 — Observability and the recall/quality gate

- **Decision**: Emit the declared `db_hnsw_nodes`, `db_hnsw_edges`, `db_hnsw_search_duration_seconds`, `db_hnsw_search_ef` (already frozen in `crates/observability/src/catalog.rs`) with the `008` label set; track access counts, hit/miss where applicable, and operation duration labelled with **type name**, **namespace**, and **collection** (`003` FR-044). Recall/quality gates compare ANN results to exact search at defined `ef` values and **fail with the measured recall** when a threshold is not met. Additive series only; no `008` label renamed.
- **Rationale**: FR-140–FR-142, constitution X and the Observability Contract; declared-but-silent series are a defect (`003` FR-049 spirit).
- **Alternatives considered**: emitting the HNSW series only when an HNSW index exists (rejected: SC-004 requires the declared series during a search workload); a gate that logs a warning instead of failing (rejected: SC-005 requires a failing-with-measurement gate).

## R23 — Conformance strategy (the merge gate)

- **Decision**: The **vector conformance suite** in `crates/conformance` runs under `cargo test -p spacestorage-conformance --features <profile>` and covers, against a **live** server (P1 in-process and/or live-TCP node): every Supported capability (positive/negative/boundary), **brute-force ground-truth** comparison for nearest/filtered/recall, per-dialect protocol tests (FR-130–FR-134), **out-of-scope probes** returning explicit refusals (FR-152), **extension-path isolation** proving pre-existing descriptors and the baseline count are byte-for-byte unchanged (FR-154/SC-008), restart/WAL-replay durability with versions intact (FR-155), and a **multi-node** gate (R19). Mandatory cases MUST NOT be mock-only; a descriptor that overstates a capability fails conformance (FR-153).
- **Rationale**: FR-150–FR-155 and SC-001–SC-013; mirrors the `003` R22 catalog-driven harness and the `019` Suite A live pattern.
- **Alternatives considered**: mock-only unit tests (rejected: FR-150 forbids mock-only mandatory cases); a fixed hand-written matrix (rejected: the catalog should generate the matrix so new registered items acquire tests by existing).

## R24 — Capability-table artifact

- **Decision**: Publish both a **human-readable** and a **machine-readable** capability table (`specs/020-vector-engine/artifacts/vector-capability-table.{md,json}`), generated from the spec's capability table **plus** the conformance results, with exactly two statuses — **Supported** and **Out-of-scope-for-now**. It ships with the complete-product vector profile and matches implementation/test status at release tag (FR-011 / SC-010).
- **Rationale**: FR-011 owns the table; SC-010 requires it to match reality. Generation from test status prevents the table drifting from implementation.
- **Alternatives considered**: a hand-maintained table (rejected: drifts, and an overstated row is a defect); three statuses including Preview (rejected: the spec has no Preview tier).

## R25 — Async / blocking model

- **Decision**: Public APIs (`search`, `query`, `upsert`, `delete`, `update`, `create/drop/describe`, `configure`, `alias`, `snapshot`) are async on the `001` runtime. CPU-bound work — **HNSW/ScaNN build**, **PQ codebook training**, **optimizer merge/vacuum**, **snapshot serialization**, **index load/mmap** — runs on the **bounded blocking pool**. Durable write-quorum waits on the `013` contract. `parking_lot` locks guard only the in-memory critical section and are never held across an `.await`. Per-shard/per-segment parallelism uses Tokio tasks, not worker-thread blocking.
- **Rationale**: constitution II + `003` constraints; DB request work MUST NOT block worker threads, and fsync is scheduled (Principle II).
- **Alternatives considered**: building the graph on the async worker under a lock (rejected: stalls the runtime); a separate thread pool per collection (rejected: unbounded threads; the shared bounded pool is the `003` pattern).

## R26 — Persistence and mmap

- **Decision**: A collection's content is **segmented** — immutable segments carrying canonical vector + payload blocks plus index sidecars (HNSW graph, sparse postings, KV/PQ codebooks, payload indexes, KD-tree/ScaNN structures), an append-only **WAL** of point/vector mutations (`013`), and a segment manifest. Segments and sidecars pass through the `003` encode→compress→encrypt pipeline with an **mmap** read option (`on_disk`). Crash recovery replays the WAL past the last committed segment; **no partially built index is served as complete** (FR-121/FR-122). Memory-mode vector collections follow `003` memory-tier rules (definition survives, content may not); durable retention requires persistent/hybrid + `013` (FR-123).
- **Rationale**: FR-120–FR-123 and the spec Assumptions ("segmented on-disk storage", "durability follows `013`"); reusing `003`/`013` storage keeps one durability path.
- **Alternatives considered**: a single giant index file rewritten per update (rejected: FR-121 requires merge/vacuum-able segments); a second storage engine just for vectors (rejected: Principle I/IV and duplicate WAL).

## R27 — Score threshold, `exact` precedence, and parameter validation

- **Decision**: Search accepts `limit`, `offset`, `with_payload`, `with_vector`, `score_threshold`, `hnsw_ef`, `exact`, quantization controls (`rescore`/`oversampling`/`ignore`), the filtered-HNSW strategy selector, `shard_key`, `lookup_from`, and a read-consistency selector. `score_threshold` is interpreted in the metric's native order (R6). `exact=true` **takes precedence** over ANN/quantization controls and the ignored controls are noted. Unsupported or out-of-range combinations are refused naming the parameter; a search MUST NOT silently ignore a semantics-changing parameter (FR-080–FR-083).
- **Rationale**: FR-080–FR-083; the spec edge case "exact=true combined with hnsw_ef/quantization: exact wins ... with the documented note".
- **Alternatives considered**: a global threshold order (rejected: `cosine` vs `euclid` thresholds are not interchangeable); silently clamping `hnsw_ef` (rejected: FR-083 forbids silent adjustment).

## R28 — Qdrant reference policy

- **Decision**: The `Qdrant` project is used as **design inspiration only** for feature semantics (index names, quantization modes, query operations, config groups). It is **not** a dependency, is **not** vendored, and no source is copied. All parity work is measured against the spec's capability table and the feature/semantic Assumption, not against Qdrant's wire schema.
- **Rationale**: explicit constraint from the feature context and the spec Assumptions ("cross-product feature parity, not identical wire format").
- **Alternatives considered**: vendoring Qdrant's Rust crates (rejected: foreign licence/architecture, non-trait-compatible, and forbidden); copying its HTTP schema (rejected: parity is semantic; foreign wire schema is out-of-scope).

## R29 — Not in the first binary; no first-binary / `017` regression

- **Decision**: `crates/vector` and the four dialect surfaces are gated behind the complete-product feature set; `crates/release-profile`'s `FirstBinary` inventory is unchanged and MUST NOT link the vector engine. The `017` Redis dialect suite and existing ES/PG coverage MUST keep passing (FR-134). Conformance tests are **added**, not substituted.
- **Rationale**: the spec Assumption "complete-product scope ... first binary and `017` unchanged"; constitution V ("shipping all seven handlers is not the first binary").
- **Alternatives considered**: bundling the vector engine into the first binary (rejected: contradicts `016`); replacing the ES/Redis suites with vector ones (rejected: FR-134 forbids regressing them).

## R30 — Dev-dependency oracles and property tests

- **Decision**: Use `instant-distance` + `fast-hnsw` (HNSW) and `vicinity` (ScaNN) strictly as **dev-dependencies** to assert recall within a tolerance of a reference build; use `proptest` for canonical-representation round-trips, quantization round-trips (full-precision recoverable, R32), and metric-order properties. No oracle crate enters the runtime dependency graph.
- **Rationale**: `003` R20 ("correctness is a measured number rather than an assertion") and FR-153 (overstated descriptors fail).
- **Alternatives considered**: asserting recall without an oracle (rejected: unmeasured); promoting an oracle to a runtime dep for the "real" index (rejected: R5 storage/durability reasons).

## R31 — Error taxonomy

- **Decision**: Named, stable errors for: dimension mismatch / out-of-range (naming the field and constraint, nothing stored), datatype-element violation, empty/zero-dimension vector, zero-norm `cosine`, unknown/undeclared vector name, dimension-or-metric change in place (with the `010` transform pointer), strict-mode violation, stale-version conflict, unknown/unsupported op or `TypeOp` (naming type + operation), dialect cannot express a feature (naming dialect + element), and every Out-of-scope-for-now capability (explicit not-supported, `003` FR-041). No silent success for any refusal.
- **Rationale**: FR-004/FR-010/FR-024/FR-025/FR-083/FR-101/FR-132/FR-152, SC-003/SC-007.
- **Alternatives considered**: a single generic `NotSupported`/`Invalid` code (rejected: FR-083/FR-132/FR-152 require the offending parameter/dialect/element named).

## R32 — Packed representation and full-precision recovery

- **Decision**: Quantized/packed forms are index/search representations consumed at search time (with rescore/oversampling/ignore, R12); the canonical stored vector stays at its declared `float32`/`float16`/`uint8` precision, and `with_vector=true` returns the full-precision canonical value. Packed datatypes therefore appear in the datatype vocabulary as **index representations**, not as canonical storage.
- **Rationale**: FR-052 and the spec Assumption "quantization is an index/search representation".
- **Alternatives considered**: storing packed values and reconstructing on read (rejected: lossy, violates FR-052); refusing `with_vector=true` on a quantized collection (rejected: breaks the retrieval contract).

---

## Resolved Technical Context summary

| Item | Resolution |
|---|---|
| Language/Version | Rust 1.88, edition 2024 (workspace `Cargo.toml`) |
| New crate | `crates/vector` (`spacestorage-vector`), library only — R1 |
| Inventory growth | `003` extension path: `vector_collection` (L2), `vector_search` (L3), ANN descriptors, registered datatypes/metrics/quantizations/index+payload-index kinds/query ops — R2 |
| Schema | `ValueDomain::Vector { dims, metric, datatype, cosine_preprocessing }`; dim/metric change refused → `010` — R3 |
| Canonical | canonical v1 extended with vector value + `knn`/`filtered_knn`/`nearest` payload kinds, per-type versions — R4 |
| ANN | in-house HNSW + ScaNN; `kiddo` KD-tree; in-house sparse inverted index; oracles as dev-deps — R5 |
| Metrics | cosine / euclid≡l2 / dot≡inner_product / manhattan≡l1 + score order + idempotent cosine preprocessing — R6 |
| Datatypes | float32 / float16 (`half`) / uint8, dim 1..=65536; packed is index-only — R7, R32 |
| Exact path | plain/brute-force always available; `exact`/`full_scan_threshold`/ground truth — R8 |
| Filtered search | filtered-HNSW push-down **and** post-filter, both correct, strategy reported — R9 |
| Filter model | full boolean + leaf + geo + nested/slice; fallback scan with index-used flag — R14 |
| Query API | all operations, thin compositions over core search — R15 |
| Collection mgmt | config groups, strict mode, atomic aliases (`arc-swap`), optimizers — R16 |
| Snapshots | collection + full-storage, documented committed-segment bound, `013` mechanics — R17 |
| Lifecycle | upsert/delete/update/batch, versions + optimistic concurrency, `weak`/`medium`/`strong` over `013` — R18 |
| Distribution | L1 over `004`/`008`/`012`; mandatory multi-node gate on the existing harness — R19 |
| Protocols | ES kNN, Redis `SS.*`, pgvector-style PG, generic `TypeOp`; named refusals; `017` no-regression — R20 |
| Dispatch | catalog-driven capability answers replace the `TypeOp → NotSupported` catch-all — R21 |
| Observability | declared `db_hnsw_*` emitted with `008` labels; recall/quality gate fails with measured recall — R22 |
| Conformance | live vector suite, ground truth, per-dialect, OOS probes, extension isolation, durability, multi-node gate — R23 |
| Capability table | human + machine readable, two statuses, generated from spec + test status — R24 |
| Concurrency | async APIs; ANN build/PQ train/optimizer/snapshot/index-load on the bounded blocking pool; `013` durability — R25 |
| Storage | segmented + WAL + index sidecars + mmap option through the `003` pipeline — R26 |
| Gating | complete-product only; FirstBinary and `017` unchanged — R29 |
| Qdrant | design inspiration only, never vendored — R28 |
