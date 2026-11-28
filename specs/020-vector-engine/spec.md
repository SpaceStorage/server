# Feature Specification: Vector Engine (Qdrant-Class Vector Search)

**Feature Branch**: `020-vector-engine`

**Created**: 2026-11-28

**Status**: Approved (review-spec passed; maximal v1 scope confirmed — see Clarifications)

**Input**: Production vector-search engine at functional parity with Qdrant, delivered on top of the type system that spec `003` already names but does not implement. Today `vector` is an opaque byte array, `kd_tree` / `hnsw` / `scann` are generic key-value maps with no operations, `vector_collection` (L2) and `vector_search` (L3) are absent from the catalog, `ValueDomain` has no `Vector` variant, and any `knn`-style op is refused as `NotSupported`. This feature **implements what `003` names**, **extends the type inventory** through the `003` extension path (FR-045–FR-049), and adds the Qdrant parity surface: dense/sparse/multi-dense/named vectors, distance metrics, datatypes and quantization, ANN indexes, payload field indexes and the full filter model, the Query API, collection management, point lifecycle with versions, distributed sharding/replication, durable persistence, and vector observability. **Complete-product** feature (like `019-s3-protocol`), **not** in the first binary (`016`).

## Clarifications

Record of specification decisions encoded during this expansion (no open `[NEEDS CLARIFICATION]` markers).

| Topic | Decision |
| --- | --- |
| Relationship to `003` | **"Implement what `003` names + extend the inventory."** `Vector` (L0), `KD-tree`, `HNSW`, `ScaNN` (L0), `Vector collection` (L2) and `Vector Search` (L3) stop being inert names and gain real behaviour and operation sets. Every new type, datatype, distance metric, quantization mode, payload-index kind, and query operation is registered through the `003` extension path (FR-045–FR-049); no parallel type hierarchy is introduced (constitution, Architectural Contracts). |
| Baseline preservation | Extension MUST NOT alter baseline type descriptors or the baseline count (`003` FR-046); `020` adds items and parameters, it does not rename or drop `003` inventory names. |
| First binary | **Not** in the first binary. `016` is unchanged; first-binary PostgreSQL/Redis obligations and the Redis dialect of `017` MUST NOT regress. |
| Distance-metric vocabulary | `003` FR-024a fixes the minimum metric set (`l2`, `cosine`, `inner_product`); this feature adds `euclid`/`manhattan`/L1 and the Qdrant aliases (`euclid` ≡ `l2`, `dot` ≡ `inner_product`) as registered metric items — an additive param extension, not a redefinition. |
| Score order | Ordering is a property of the metric: **larger-is-better** for `cosine`, `dot`/`inner_product`; **smaller-is-better** for `euclid`/`l2` and `manhattan`/L1. The catalog and every search result expose the order so clients never guess. |
| Cosine preprocessing | Optional per named-vector normalization (`cosine` preprocessing) is declarable; normalizing an already-normalized vector is a no-op, and stored vectors keep their declared `datatype` after any preprocessing. |
| Dimension / metric change | Stays **refused in place** per `003` FR-017b; changing a vector's dimension or metric is a **transform** (`010`), not an edit. Refusal names the field and points to the transform mechanism. |
| ANN naming | `hnsw`, `scann`, `kd_tree` become **first-class ANN index primitives** with their own descriptors and operations, not opaque key-value maps. **Plain / brute-force** exact search is the always-available fallback the ANN indexes degrade to and is required for `exact=true` and `full_scan_threshold` behaviour. |
| Default v1 subset | **Everything Supported — no Preview tier.** Every capability row in the vector capability table is **Supported** and is a v1 compatibility promise: dense/named/batch/sparse/multivector vectors; all datatypes incl. packed; all distance metrics; plain/HNSW/sparse/on-disk/KD-tree/ScaNN indexes; every quantization mode (scalar/PQ/binary/packed); the full filter model; all Query-API operations; collection management, strict mode, aliases, optimizers, and snapshots; point lifecycle/versions/write-ordering; sharding/replication/read-consistency/shard-transfer/resharding; durability/mmap; observability. See the capability table. |
| Protocol priority | Elasticsearch `_knn_search` / `_search {"knn": …}` is the **primary mandatory** vector surface; the Redis `SS.*` vector family is **mandatory** (the current stub becomes real); generic `TypeOp` emission from S3/WebDAV/Cassandra/ClickHouse is **mandatory**; a native pgvector-style PostgreSQL surface is **mandatory in v1** (see FR-131). |
| Consistency vocabulary | `write_ordering` (`weak` / `medium` / `strong`) and point versions follow `013` durability and `012` internode ordering; quorum vocabulary follows `004`/`008`. This feature implements the vector-facing knobs; it does not redefine quorum semantics. |
| Conformance gate | `cargo test -p spacestorage-conformance --features <profile>` is the merge gate; mandatory vector cases MUST NOT be mock-only, and a descriptor that overstates a vector capability is a conformance failure (`003` FR-049). |

### Session 2026-11-28

- Q: Which vector capabilities are the v1 Supported promise versus Preview? → A: No Preview tier — every capability is Supported in v1 (maximal scope).
- Q: Which advanced Query-API operations are a v1 compatibility promise? → A: All Query-API operations (recommend, discover, context, fusion RRF/DBSF, sample, order_by, formula, MMR, feedback, text/BM25, search-matrix, grouped, batch) are Supported in v1.
- Q: Must v1 add a native pgvector-style PostgreSQL surface? → A: Yes — the native pgvector-style PostgreSQL surface is mandatory in v1.

## User Scenarios & Testing *(mandatory)*

The vector engine is verified by a **vector conformance suite** that exercises every **Supported** capability against a live server with positive, negative, boundary, and recall cases, plus protocol-surface tests through the stock client dialects of `002`.

### User Story 1 — Create a vector collection and run nearest-neighbour search (Priority: P1)

A search engineer creates a collection with one or more named vectors (dimension, distance metric, datatype), upserts points with payloads and vectors, and runs nearest-neighbour search returning top-k points with scores, ids, payloads, and optional vectors. Dimensions and metrics are validated on write and search, and an out-of-range vector is refused before anything is stored.

**Why this priority**: Nearest search over a dense vector collection is the irreducible product promise; nothing else in the parity target is reachable without it.

**Independent Test**: On a single node, create a collection with a dense `cosine` vector, upsert a fixture set, run top-k nearest search, and compare returned ids/order against a brute-force ground truth computed by the test.

**Acceptance Scenarios**:

1. **Given** a namespace with no collections, **When** a collection is created with a named dense vector of dimension `d` and metric `cosine`, **Then** the collection exists, its description reports the vector name, dimension, metric, datatype, and index defaults, and the catalog entry for `Vector collection`/`Vector Search` reflects the same.
2. **Given** a collection with dimension `d`, **When** a point with a `d`-dimensional vector is upserted, **Then** the point is stored and read back unchanged; **When** a point with dimension `d±1` (or a non-numeric element) is upserted, **Then** it is refused naming the dimension constraint and nothing is stored.
3. **Given** a populated collection, **When** nearest search runs with `limit=k`, **Then** exactly `k` (or fewer if the collection is smaller) results are returned with ids, scores, and payloads, ordered larger-better for `cosine`.
4. **Given** the same collection, **When** nearest search runs with `exact=true`, **Then** the brute-force result is returned and matches the test's ground truth exactly.
5. **Given** a collection with two named vectors of different dimensions and metrics, **When** a point supplies both, **Then** each vector is validated against its own parameters; **When** a search targets one named vector, **Then** only that vector's index is consulted.
6. **Given** `with_payload=false` and `with_vector=false`, **When** nearest search runs, **Then** results carry ids and scores only.

---

### User Story 2 — Filtered search by payload (Priority: P1)

A user narrows nearest search with a full payload filter — `must` / `should` / `must_not` / `min_should`, match (value/text/text-any/phrase/prefix/substring/any/except), range, geo bounding-box/radius/polygon, `values_count`, `is_empty`/`is_null`, `has_id`, `has_vector`, `nested`, and `slice` — over indexed payload fields (keyword, integer, float, geo, datetime, full-text/BM25, bool, uuid, null, facet). Filtering MAY be pushed into the HNSW traversal (filtered-HNSW) or applied post-search; the chosen strategy is reportable.

**Why this priority**: Real retrieval is always filtered retrieval; parity without the filter model is not parity.

**Independent Test**: Create a collection with one payload index per kind, upsert points with structured payloads, and assert every filter operator returns exactly the ground-truth id set computed by the test in memory.

**Acceptance Scenarios**:

1. **Given** a payload index on `genre` (keyword), **When** search runs with `must: match(value=…)`, **Then** only matching points are returned and the pre-filter/post-filter count is observable.
2. **Given** integer and float payload fields, **When** a `range` filter (`gt/gte/lt/lte`) is applied, **Then** only points inside the range are returned.
3. **Given** geo points, **When** `geo_bounding_box`, `geo_radius`, and `geo_polygon` filters are applied, **Then** only points inside the geometry are returned.
4. **Given** `must_not` combined with `should` and `min_should`, **When** search runs, **Then** the returned set equals the boolean ground truth for the same predicate.
5. **Given** nested objects and `nested` filters, **When** the filter applies, **Then** nested conditions match within a single nested object, not across separate objects.
6. **Given** `has_id`, `has_vector`, `is_empty`, `is_null`, `values_count`, and `slice` filters, **When** each is applied, **Then** the result set equals the test's ground truth.
7. **Given** a filter over a field with no payload index, **When** search runs, **Then** results are still correct (fallback path) and the response indicates the index was not used.

---

### User Story 3 — Collection management, optimizers, aliases, and snapshots (Priority: P2)

An operator configures per-collection vector parameters, HNSW config, optimizer config, WAL config, quantization, strict mode, and sparse-vectors config; manages aliases that address a collection under a stable name and can be atomically repointed; takes collection snapshots and full-storage snapshots; and relies on optimizers (indexing threshold, memmap threshold, deleted threshold, segment count/size, vacuum) to keep the collection healthy.

**Why this priority**: Operability (config, aliases, snapshots, optimisation) is what makes the collection usable beyond a demo, and it depends on User Story 1 having a collection.

**Independent Test**: Create a collection, change every documented config group, repoint an alias from collection A to B while a reader keeps using the alias, take and restore a collection snapshot, and force an optimizer pass — asserting observable state changes.

**Acceptance Scenarios**:

1. **Given** a collection, **When** vector params, HNSW config, optimizer config, WAL config, quantization, and strict mode are updated, **Then** the description reports the new values and marks defaults versus explicit values.
2. **Given** strict mode enabled, **When** an upsert or search violates a declared constraint (unknown vector name, wrong dimension, unindexed field where strict), **Then** it is refused naming the constraint; **When** strict mode is disabled, **Then** the documented permissive behaviour applies.
3. **Given** alias `products` → collection A, **When** `products` is atomically repointed to collection B, **Then** subsequent readers through the alias resolve to B with no window where the alias is missing.
4. **Given** a populated collection, **When** a collection snapshot is taken and restored under a new name, **Then** the restored collection matches the source (point count, ids, vectors, payloads, config).
5. **Given** a full-storage snapshot, **When** it is taken and restored, **Then** every collection and alias present at snapshot time is restored.
6. **Given** a collection with unindexed/deleted surplus, **When** optimizers run at the configured thresholds, **Then** segments are indexed/merged/vacuumed and the observable segment/point-indexed state reflects the pass.

---

### User Story 4 — Point lifecycle, versions, and write consistency (Priority: P2)

A client manages points: upsert, delete by id / by filter / by vector, update vectors, update payload (set / delete / overwrite / clear), and batch all of these; each mutation is durably logged, carries a point version for optimistic concurrency, and honours a declared write ordering (`weak` / `medium` / `strong`).

**Why this priority**: Lifecycle and durability are what turn a search index into a database; they depend on Stories 1–2 but are otherwise independent.

**Independent Test**: Mutate points through every lifecycle operation, read back with `retrieve`/scroll, assert version numbers advance, assert a stale-version write is refused, and restart the node to confirm durable recovery through `013`.

**Acceptance Scenarios**:

1. **Given** a point, **When** `update payload set/delete/overwrite/clear` is applied, **Then** the payload reflects exactly the requested transform and the point version advances.
2. **Given** points matching a filter, **When** `delete by filter` (and `by id`, and `by vector`) runs, **Then** exactly the intended points are removed and a subsequent count/scroll reflects the deletion.
3. **Given** a point at version `v`, **When** a write supplies `v` as the expected version, **Then** it succeeds and the version advances; **When** it supplies a stale version, **Then** it is refused as a conflict and nothing is stored.
4. **Given** `write_ordering=strong`, **When** a write acknowledges, **Then** it has met the durability contract of `013`; **Given** `weak`, **Then** the documented weaker acknowledgement applies and the difference is observable.
5. **Given** a batch of mixed upserts/updates/deletes, **When** the batch runs, **Then** each operation's effect is applied per its own contract and the batch result reports per-operation outcomes.
6. **Given** a node restart after acknowledged writes, **When** the node returns, **Then** all durably acknowledged point mutations are recovered (WAL replay) with versions intact.

---

### User Story 5 — Vector protocols (Elasticsearch kNN, Redis `SS.*`, generic `TypeOp`, pgvector-style PostgreSQL) (Priority: P2)

Clients reach the engine through existing wire dialects: Elasticsearch `_knn_search` and `_search {"knn": …}`, the Redis `SS.*` vector command family, generic `TypeOp` emission from S3/WebDAV/Cassandra/ClickHouse, and a native pgvector-style PostgreSQL surface. The same collection and the same points are visible through every dialect without a second store.

**Why this priority**: The constitution's promise is unmodified clients on a documented verb set; a vector engine reachable only from an internal API is not parity.

**Independent Test**: Run the same nearest search through each stock dialect (including the native pgvector-style PostgreSQL surface) against one live collection and assert identical id sets and compatible scores; run a native-client negative case per dialect.

**Acceptance Scenarios**:

1. **Given** a collection exposed to the Elasticsearch dialect, **When** the client calls `_knn_search` and `_search {"knn": …}`, **Then** the response shape follows the Elasticsearch mapping of `002` and results match the internal API for the same query.
2. **Given** the Redis dialect, **When** the `SS.*` vector family is exercised, **Then** create/upsert/search/delete round-trip correctly and the stub is replaced by real behaviour.
3. **Given** S3/WebDAV/Cassandra/ClickHouse, **When** a vector `TypeOp` is emitted, **Then** it is dispatched to the engine and the returned result uses the type's canonical representation.
4. **Given** a dialect that cannot express a feature (for example a filter operator with no wire form), **When** it is used, **Then** the documented refusal names the dialect and the unsupported element; no silent downgrade.
5. **Given** a collection created through one dialect, **When** it is listed/described through another, **Then** the type name and config are consistent.
6. **Given** a collection exposed to the native pgvector-style PostgreSQL surface, **When** a client runs a pgvector-style nearest-neighbour query (vector operator and index access method) against the collection, **Then** the PostgreSQL handler routes it to the same points and returns the same nearest id set and compatible ordering as the internal API.

---

### User Story 6 — Advanced Query API (Priority: P3)

A retrieval engineer composes queries beyond plain nearest search: recommend (average-vector / best-score / sum-scores), discover, context, hybrid fusion (RRF and DBSF), sample, order_by, formula, MMR (maximal marginal relevance), relevance feedback, and text/BM25 query; plus scroll, count, retrieve, facet, search-matrix (pairs/offsets), grouped search/query, and batch.

**Why this priority**: These are the differentiators that make the engine useful for real retrieval pipelines, but they build on Stories 1–2 and can ship after the P1 core.

**Independent Test**: For each query kind, assert the documented result shape and ordering on a crafted fixture, including fusion-score monotonicity and MMR diversity properties.

**Acceptance Scenarios**:

1. **Given** a set of positive/negative example ids, **When** `recommend` runs in each strategy, **Then** results follow the documented score combination and exclude the example ids.
2. **Given** a query and candidates, **When** hybrid search fuses rank lists with RRF and with DBSF, **Then** the fused order follows the documented formula.
3. **Given** a candidate pool, **When** MMR runs with a diversity parameter, **Then** successive results trade off relevance against dissimilarity as documented.
4. **Given** `sample`, `order_by`, and `formula`, **When** run, **Then** each returns the documented set/order.
5. **Given** `grouped` search/query, **When** run with a grouping field, **Then** results are grouped with per-group hits and group size/score as documented.
6. **Given** `search-matrix` with pairs and offsets, **When** run, **Then** one result set per requested pair/offset is returned.
7. **Given** a `text`/BM25 query, **When** run against a full-text payload index, **Then** the lexical score is computed and is fusible with vector scores via hybrid.

---

### User Story 7 — Distributed vector collections (Priority: P3)

An operator shards a collection (shard number, method `auto`/`custom`, shard keys), sets a replication factor with write consistency, chooses read consistency (`majority`/`quorum`/`all`), transfers a shard between nodes, and resharding a live collection.

**Why this priority**: Distribution composes L1 capabilities owned by `004`/`012`; it is essential for scale-out parity but must not invent a parallel placement model.

**Independent Test**: With the placement/consistency stubs or a small live cluster, assert shard counts, key routing, consistency gates, and that a shard transfer preserves all points and answers during and after the move.

**Acceptance Scenarios**:

1. **Given** a collection with `shard_number=N` and sharding method `auto`, **When** points are upserted, **Then** points are distributed across `N` shards and a search fans out and merges to a global top-k.
2. **Given** sharding method `custom` with shard keys, **When** a point carries a shard key, **Then** it lands on the shard for that key and search with that `shard_key` targets it.
3. **Given** replication factor `r` and a write consistency, **When** a write acknowledges, **Then** it has met the declared write consistency within the source `quorum_domain` (`008`/`012`).
4. **Given** read consistency `all` and one replica down, **When** a read runs, **Then** it fails per the declared consistency rather than silently returning a perhaps-stale result.
5. **Given** a live collection, **When** a shard transfer runs, **Then** queries continue to answer and point counts are exact after the transfer; **When** resharding runs, **Then** the new shard count is reached with no point loss.

---

### User Story 8 — Vector observability and quality gates (Priority: P3)

An operator observes vector health: HNSW/graph metrics (nodes, edges, search duration, search ef), per-collection counts and latencies, and recall/quality gates; the declared `db_hnsw_*` series actually emit.

**Why this priority**: The constitution makes observability a product surface; declared-but-silent metric names are a defect (`003` FR-049 spirit).

**Independent Test**: Run searches and mutations against a collection, scrape the declared metric names, and assert they are present with the required labels and non-degenerate values; run the recall gate on a fixture.

**Acceptance Scenarios**:

1. **Given** a populated HNSW index, **When** searches run, **Then** the declared `db_hnsw_*` series (at least nodes, edges, search duration, search ef) are emitted with the `008` label set.
2. **Given** a recall gate fixture comparing ANN results to exact search, **When** the gate runs at `ef` values under test, **Then** recall meets the documented threshold or the gate fails with the measured value.
3. **Given** a collection, **When** it is exercised, **Then** access counts, hit/miss where applicable, and operation duration are labelled with type name and namespace (`003` FR-044) and per-collection.

---

### Edge Cases

- Duplicate point id upsert: last write wins per declared write ordering; the point version advances and the older vector/payload is fully replaced for the supplied fields.
- Upsert naming a vector that the collection does not declare: refused naming the vector and the declared vectors.
- Search with `limit` larger than the collection size: returns all points, no padding and no error.
- Empty vector, zero-dimensional vector, or dimension above the 1..65536 limit: refused naming the constraint.
- `cosine` metric on a zero-norm vector: refused (or defined by the documented preprocessing rule); never yields NaN silently.
- `score_threshold` with a smaller-better metric: interpreted in the metric's native order, so a `cosine` threshold and an `euclid` threshold are not interchangeable.
- Sparse vector with duplicate indices: indices are summed per the documented rule; empty sparse vector is refused.
- Multivector with unequal per-token counts between query and point: MaxSim uses the documented comparator; the shape mismatch is not an error.
- Filter references a field whose payload index was added after earlier writes: results remain correct (fallback) and the description shows the index as applied forward.
- `exact=true` combined with `hnsw_ef`/quantization controls: `exact` wins and the other controls are ignored with the documented note.
- Point deleted concurrently with a search: the search either sees or does not see the point, never a torn record.
- Collection snapshot taken during heavy writes: snapshot is point-in-time consistent for the segments committed at that moment; the documented bound is reported.
- Alias pointing at a deleted collection: resolution fails with a named error; the alias is not silently retargeted.
- Shard key absent on a point when method is `custom`: routed by the documented default or refused, consistently, with the choice documented.
- Node restart mid-optimizer pass: recovery returns the collection to a consistent state; no partially built index is served as complete.
- Unknown `TypeOp` reaching the vector engine: refused as not-supported by type naming the type and the operation (`003` FR-041), not silently executed.

## Vector capability profile *(mandatory for this feature)*

This section is the **vector capability table** owned by FR-011. It fixes what v1 promises (the full compatibility surface below) and what is explicitly refused. Status values:

| Status | Meaning |
| --- | --- |
| **Supported** | MUST work in v1 of this feature as a compatibility promise; the vector conformance suite has dedicated tests; appears in the published capability table. |
| **Out-of-scope-for-now** | MUST be refused with an explicit not-supported/not-implemented answer; the conformance suite probes it; MAY be promoted by a later spec revision. |

Every capability below is **Supported** in v1 — there is no Preview tier and no staged delivery; the whole table is a v1 compatibility promise enforced by the conformance suite.

### Vector kinds

| Capability | Status | Notes |
| --- | --- | --- |
| Dense vector | Supported | Named, dimensioned, metric-typed; 1..65536 dimensions. |
| Named vectors (several per collection/point) | Supported | Per-name dimension, metric, datatype, index, quantization. |
| Batch forms | Supported | Batch upsert/search/delete with per-operation results. |
| Sparse vector (inverted index) | Supported | Sparse index + optional IDF modifier. |
| Multi-dense / multivector (MaxSim) | Supported | Token-level comparison via MaxSim comparator. |

### Distance metrics and datatypes

| Capability | Status | Notes |
| --- | --- | --- |
| `cosine`, `euclid`/`l2`, `dot`/`inner_product`, `manhattan`/`l1` | Supported | Score order exposed per metric. |
| Cosine preprocessing / normalization | Supported | Optional per named vector; idempotent. |
| Datatypes float32, float16, uint8 | Supported | Validation on write and search. |
| Quantized packed datatypes | Supported | Packed scalar/PQ/binary representations. |
| Dimension/size limits 1..65536 | Supported | Enforced with named errors. |

### ANN indexes

| Capability | Status | Notes |
| --- | --- | --- |
| Plain / brute-force exact search | Supported | Always available; `exact=true` path; ground-truth fallback. |
| HNSW (`m`, `ef_construct`, `full_scan_threshold`, `max_indexing_threads`, `on_disk`, `payload_m`) | Supported | Default ANN index. |
| Sparse inverted index | Supported | Paired with sparse vectors. |
| On-disk / mmap / chunked variants | Supported | `on_disk` toggle; mmap segments. |
| `KD-tree` / `ScaNN` as ANN primitives | Supported | Registered as first-class primitives with descriptors; may share the exact/ANN execution path. |

### Quantization

| Capability | Status | Notes |
| --- | --- | --- |
| Scalar int8 | Supported | With rescore/oversampling controls. |
| Product quantization | Supported | With rescore controls. |
| Binary | Supported | With rescore controls. |
| Packed / TurboQuant-style | Supported | Packed mode; search-time ignore/rescore. |
| Search-time `rescore` / `oversampling` / `ignore` | Supported | Applies to every supported quantization mode. |

### Payload indexes

| Capability | Status | Notes |
| --- | --- | --- |
| keyword, integer, float, bool, uuid, null, datetime | Supported | Queryable by the filter model. |
| geo | Supported | Feeds geo filters. |
| full-text / BM25 | Supported | Feeds text/BM25 query and hybrid fusion. |
| facet | Supported | Feeds facet counts. |

### Filter model

| Capability | Status | Notes |
| --- | --- | --- |
| `must` / `should` / `must_not` / `min_should` | Supported | Boolean composition. |
| match (value/text/text-any/phrase/prefix/substring/any/except) | Supported | Per field kind. |
| range, `values_count`, `is_empty`/`is_null`, `has_id`, `has_vector`, `nested`, `slice` | Supported | Full set. |
| geo_bounding_box / radius / polygon | Supported | Requires geo field index. |

### Query operations

| Capability | Status | Notes |
| --- | --- | --- |
| nearest search, scroll, count, retrieve, facet | Supported | Core retrieval. |
| recommend (average-vector / best-score / sum-scores) | Supported | |
| discover, context | Supported | |
| hybrid fusion (RRF, DBSF) | Supported | Fusible with BM25 and multiple vectors. |
| sample, order_by, formula | Supported | |
| MMR, relevance feedback, text/BM25 query | Supported | |
| search-matrix (pairs/offsets) | Supported | |
| grouped search/query, batch | Supported | Grouping over core search. |

### Collection management, lifecycle, distribution, persistence

| Capability | Status | Notes |
| --- | --- | --- |
| Per-collection config (vector/hnsw/optimizer/WAL/quantization/strict/sparse) | Supported | Strict mode supported. |
| Aliases | Supported | Atomic repoint. |
| Optimizers (indexing/memmap/deleted thresholds, segment count/size, vacuum) | Supported | Observable passes. |
| Point lifecycle (upsert/delete/update vectors/payload/batch) | Supported | |
| Point versions + optimistic concurrency | Supported | Conflict refusal. |
| Write ordering weak/medium/strong | Supported | Bound to `013` durability contract. |
| Collection snapshot / full-storage snapshot | Supported | Point-in-time bound documented. |
| Sharding (shard number, method auto/custom, shard keys) | Supported | Composes `004` placement. |
| Replication factor + write consistency | Supported | |
| Read consistency (majority/quorum/all) | Supported | |
| Shard transfer, resharding | Supported | |
| Durable WAL for point/vector mutations + crash recovery | Supported | `013` contract; segmented on-disk storage. |
| mmap option | Supported | Toggle over on-disk storage. |
| HNSW/graph metrics, recall/quality gates | Supported | `db_hnsw_*` emit. |

### Out-of-scope for now (explicitly refused)

These capabilities are deliberately **not** provided by this feature. A request naming one MUST be refused with an explicit not-supported/not-implemented answer that names the capability (`003` FR-041); the conformance suite probes each (FR-152) and the published capability table lists it.

| Capability | Status | Notes |
| --- | --- | --- |
| GPU-accelerated ANN build/search | Out-of-scope-for-now | CPU HNSW only; a GPU request is refused, not silently downgraded to CPU without notice. |
| `io_uring` / async-I/O storage backend | Out-of-scope-for-now | Storage I/O follows the existing durability/blocking-pool model (`013`); a backend toggle request is refused. |
| Server-side embedding inference (document/image/object → vector) | Out-of-scope-for-now | Clients supply vectors; the engine does not embed content. |
| Edge / WASM / in-process FFI embedding surface | Out-of-scope-for-now | No embedding API; the engine is reached through the protocol dialects. |
| Telemetry / anonymized analytics endpoint | Out-of-scope-for-now | Not a vector-engine surface. |
| Storage quotas API | Out-of-scope-for-now | Owned by `007`; not a vector feature. |
| gRPC vector API mirroring a foreign product's protobufs | Out-of-scope-for-now | Vector access is via Elasticsearch kNN, Redis `SS.*`, pgvector-style PostgreSQL, and generic `TypeOp`. |
| Byte-for-byte foreign product request/response schema | Out-of-scope-for-now | Parity is feature/semantic, not wire-identical (see Assumptions). |
| A parallel vector type hierarchy / second type system | Out-of-scope-for-now | All additions go through the `003` extension path. |
| In-place dimension/metric change or destructive re-indexing | Out-of-scope-for-now | These are transforms (`010`), not an edit. |

Published **capability table** artifact (human-readable + machine-readable) MUST be generated from this table and the conformance results, and MUST ship with the complete-product vector profile.

## Requirements *(mandatory)*

### Functional Requirements — type inventory and `003` extension path

- **FR-001**: The vector engine MUST **implement the types `003` names** — `Vector` (L0), `KD-tree`, `HNSW`, `ScaNN` (L0 data structures), `Vector collection` (L2), and `Vector Search` (L3) — so that each has real behaviour, an operation set, and canonical payloads instead of being an opaque byte array or a generic key-value map.
- **FR-002**: `vector_collection` (L2) and `vector_search` (L3) MUST be registered in the type catalog with complete descriptors (`003` FR-009) through the **extension path** (`003` FR-045–FR-049); registration MUST NOT alter any baseline descriptor or the baseline type count (`003` FR-046).
- **FR-003**: The schema value domains MUST gain a `Vector` variant carrying at least dimension and distance metric (`003` FR-024a / FR-043), plus the datatypes of FR-021; adding it MUST be an additive domain extension, not a redefinition of existing domains.
- **FR-004**: Dimension MUST be validated on every write and search; a mismatched dimension MUST be refused naming the constraint with nothing stored (`003` FR-043). Changing a collection's vector dimension or metric in place MUST be refused and MUST direct the requester to the transform mechanism (`003` FR-017b, `010`).
- **FR-005**: Every vector-bearing type and operation MUST define the single canonical, self-describing, versioned value representation required by `003` FR-042, covering at least vector values and the canonical payloads of `vector_collection`, `vector_search`, and the `knn` op arguments/result; earlier versions MUST be accepted on input and the current version emitted on output.
- **FR-006**: Every vector operation MUST be published as a capability descriptor (`003` FR-039) stating name, inputs, outputs, ordering/filtering guarantees, and native-execution flag; nearest/filtered-knn/nearest ops MUST be discoverable by the planner and drivers from metadata without reading data.
- **FR-007**: Datatypes, distance metrics, quantization modes, payload-index kinds, query operations, and optimizer knobs added by this feature MUST be registered items in the catalog through the extension path; the catalog additions MUST be visible without changing the abstract type interface (`003` FR-046).
- **FR-008**: `hnsw`, `scann`, and `kd_tree` MUST have descriptors that state their ANN parameters and operations (FR-040–FR-043), so a designer can choose them deliberately rather than receiving a generic map.
- **FR-009**: A vector collection's schema MUST declare its named vectors (name, dimension, metric, datatype, index, quantization, optional cosine preprocessing) as schema-optional content owned by the type system (`003` FR-017a) and reported in the collection description.
- **FR-010**: An operation not in a vector type's operation set MUST be refused before touching data, naming the type and the operation (`003` FR-041); the previous `TypeOp -> NotSupported` catch-all path MUST be replaced by catalog-driven capability answers, and unknown `TypeOp`s MUST be refused the same way.
- **FR-011**: This feature MUST own the **vector capability table** and the published capability artifact (two statuses); where this spec adds vector detail beyond `003`, this spec governs for vector implementation and conformance merge.

### Functional Requirements — vector model and datatypes

- **FR-020**: The engine MUST support **dense** vectors with declared dimension and metric, **named vectors** (several vectors per collection and per point), and **batch** forms of upsert, search, and delete.
- **FR-021**: The engine MUST support datatypes `float32`, `float16`, and `uint8`, and MUST enforce the dimension range **1..65536** with named errors; quantized packed datatypes (FR-050) are additionally supported per the capability table.
- **FR-022**: The engine MUST support **sparse** vectors (index/value pairs) backed by a sparse inverted index with an optional **IDF modifier**, and MUST sum duplicate indices per the documented rule.
- **FR-023**: The engine MUST support **multi-dense / multivector** points compared with the **MaxSim** comparator, and MUST NOT treat unequal token counts as an error.
- **FR-024**: A point MUST be able to carry some or all of the collection's named vectors; a write naming an undeclared vector MUST be refused, and a search MUST validate its target vector name.
- **FR-025**: A vector whose elements violate the declared datatype (non-numeric, infinity/NaN where disallowed) MUST be refused naming the offending element.

### Functional Requirements — distance metrics

- **FR-030**: The engine MUST support metrics `cosine`, `euclid`/`l2`, `dot`/`inner_product`, and `manhattan`/`l1`, registered as catalog items; the metric set of `003` FR-024a is the required minimum and this feature extends it additively.
- **FR-031**: Each metric MUST expose its **score order** (larger-better for `cosine`/`dot`/`inner_product`, smaller-better for `euclid`/`l2` and `manhattan`/`l1`) so that `score_threshold` and result ordering are interpreted in the metric's native order.
- **FR-032**: `cosine` MUST support optional preprocessing/normalization, declarable per named vector; normalizing an already-normalized vector MUST be idempotent, and a zero-norm vector under `cosine` MUST be refused or handled by the documented rule — never silently returning NaN.

### Functional Requirements — ANN indexes

- **FR-040**: The engine MUST provide an always-available **plain / brute-force** exact-search path, used for `exact=true`, `full_scan_threshold` behaviour, and recall ground truth.
- **FR-041**: The engine MUST provide an **HNSW** index with parameters `m`, `ef_construct`, `full_scan_threshold`, `max_indexing_threads`, `on_disk`, and `payload_m`, and MUST apply `hnsw_ef` at search time.
- **FR-042**: The engine MUST support **on-disk / mmap / chunked** storage variants of the index, selectable by config, and MUST fall back to exact search when an ANN index is absent or unsuitable.
- **FR-043**: Sparse vectors MUST be served by a **sparse inverted index**; `KD-tree` and `ScaNN` primitives MUST be reachable as registered ANN primitives per the capability table.
- **FR-044**: Filtered search MUST be able to push the filter into the ANN traversal (filtered-HNSW) or apply it post-search, MUST be correct in both modes, and MUST report the strategy used.

### Functional Requirements — quantization

- **FR-050**: The engine MUST support **scalar int8** quantization and MUST support product, binary, and packed/TurboQuant-style modes per the capability table.
- **FR-051**: Search MUST support quantization controls **rescore**, **oversampling**, and **ignore**; when `ignore` or `exact=true` is set, quantization MUST NOT change the returned exact result.
- **FR-052**: Quantization MUST NOT corrupt the canonical stored vector (FR-005): quantization is a search/index representation, and a full-precision value MUST remain recoverable where `with_vector=true` is requested.

### Functional Requirements — payload and filtering

- **FR-060**: The engine MUST support payload field indexes of kinds **keyword, integer, float, geo, datetime, full-text/BM25, bool, uuid, null, and facet**, creatable per field, with forward-only effect on later writes (`003` FR-028 spirit).
- **FR-061**: The engine MUST support the full filter model: `must` / `should` / `must_not` / `min_should`; `match` (value/text/text-any/phrase/prefix/substring/any/except); `range`; `geo_bounding_box` / `geo_radius` / `geo_polygon`; `values_count`; `is_empty` / `is_null`; `has_id`; `has_vector`; `nested`; and `slice`.
- **FR-062**: Filter composition MUST implement the documented boolean semantics (`must` AND, `should` OR with `min_should` minimum, `must_not` NOT); the returned set MUST equal the boolean ground truth for the same predicate.
- **FR-063**: A `nested` filter MUST match its conditions within one nested object, not across separate nested objects of the same point.
- **FR-064**: A filter over a field without a payload index MUST still return correct results via a fallback path, and the response MUST indicate whether an index was used.
- **FR-065**: Payload writes MUST support `set` / `delete` / `overwrite` / `clear` semantics precisely, including nested paths, per the documented rule.

### Functional Requirements — query operations

- **FR-070**: The engine MUST support **nearest search**, **scroll**, **count**, **retrieve**, and **facet** as core retrieval operations.
- **FR-071**: The engine MUST support **recommend** (average-vector / best-score / sum-scores), **discover**, and **context** queries with the documented score combination and example exclusion.
- **FR-072**: The engine MUST support **hybrid fusion** with **RRF** and **DBSF** over rank lists from multiple vectors and/or BM25, with the documented fusion formula.
- **FR-073**: The engine MUST support **sample**, **order_by**, **formula**, **MMR** (maximal marginal relevance), and **relevance feedback** with the documented semantics (MMR trade-off between relevance and dissimilarity).
- **FR-074**: The engine MUST support **text/BM25** query against a full-text payload index, producing a lexical score that is fusible with vector scores.
- **FR-075**: The engine MUST support **search-matrix** (pairs/offsets, one result set per pair/offset), **grouped** search/query (per-group hits and group size/score), and **batch**; together with FR-070–FR-074 these comprise the full Query API, and **every** listed operation is required in v1 as a Supported compatibility promise.
- **FR-076**: Query operations not yet implemented MUST return an explicit not-supported/not-implemented answer and MUST appear in the capability table; they MUST NOT silently degrade to a different operation.

### Functional Requirements — search parameters

- **FR-080**: Nearest search and query MUST accept `limit`, `offset`, `with_payload`, `with_vector`, and `score_threshold`, with `score_threshold` interpreted in the metric's order (FR-031).
- **FR-081**: Search MUST accept `hnsw_ef` and `exact`, and `exact=true` MUST take precedence over ANN/quantization controls with the precedence documented.
- **FR-082**: Search MUST accept quantization controls (`rescore`, `oversampling`, `ignore`), the filtered-HNSW strategy selector, `shard_key`, `lookup_from`, and a read-consistency selector; each MUST be validated and reported.
- **FR-083**: Unsupported or out-of-range parameter combinations MUST be refused naming the parameter; a search MUST NOT silently ignore a parameter that changes semantics.

### Functional Requirements — collection management and optimizers

- **FR-090**: A collection MUST have per-collection config groups: vector params, HNSW config, optimizer config, WAL config, quantization, strict mode, and sparse-vectors config; the description MUST report each value and whether it is a default or explicitly set.
- **FR-091**: **Strict mode** MUST refuse upserts and queries that violate declared constraints (unknown vector name, wrong dimension, strict-filter rules) with named errors; with strict mode off, the documented permissive behaviour applies.
- **FR-092**: The engine MUST support **aliases** that address a collection by a stable name, with **atomic repointing** such that no reader observes a missing alias.
- **FR-093**: The engine MUST support **collection snapshots** and **full-storage snapshots**, with a documented point-in-time bound for a snapshot taken during writes, and restore that reproduces points, vectors, payloads, config, and aliases.
- **FR-094**: The engine MUST support **optimizers** governed by indexing threshold, memmap threshold, deleted threshold, segment count/size, and vacuum, and MUST expose observable segment/indexed/deleted state that reflects optimizer passes.

### Functional Requirements — point lifecycle and consistency

- **FR-100**: The engine MUST support point **upsert**, **delete** (by id, by filter, by vector), **update vectors**, **update payload** (set/delete/overwrite/clear), and **batch** forms, with per-operation outcomes for batches.
- **FR-101**: Every point MUST carry a **version**; a write MAY supply an expected version and MUST be refused as a conflict on a stale version with nothing stored (optimistic concurrency).
- **FR-102**: Writes MUST honour the declared **write ordering** (`weak` / `medium` / `strong`): an acknowledgement under `strong` MUST have met the durability contract of `013`; weaker orderings MUST be documented and observable as weaker.
- **FR-103**: Deletion MUST be logical-then-physical per `013` tombstone rules; a search concurrent with a delete MUST never observe a torn record (it either sees the point or does not).

### Functional Requirements — distributed vector collections

- **FR-110**: The engine MUST support sharding with a **shard number** and a **sharding method** (`auto` / `custom`) with **shard keys**; a search MUST fan out across relevant shards and merge to a correct global top-k.
- **FR-111**: The engine MUST support a **replication factor** and **write consistency**, and **read consistency** (`majority` / `quorum` / `all`), implementing the vector-facing knobs without redefining the quorum/placement semantics owned by `004`/`008`/`012`.
- **FR-112**: The engine MUST support **shard transfer** and **resharding** with no point loss and continued query availability, subject to the declared consistency.
- **FR-113**: Distribution MUST be expressed as the L1 capability layer of `003` (replication/sharding/partitioning/placement/quorum), not as a new type hierarchy; a vector collection's distributed declaration MUST flow through the same declaration/validation path as any container.

The distributed surface (FR-110–FR-113) is **Supported** in v1: the capability table carries it, and v1 owns a **mandatory multi-node conformance gate** for sharding, replication, read consistency, shard transfer, and resharding. The semantics still compose `004`/`012` rather than redefining quorum/placement.

### Functional Requirements — persistence and durability

- **FR-120**: Vector and point mutations MUST be recorded in a **durable write-ahead log** and replayed on recovery so that durably acknowledged mutations survive a node restart (`013`).
- **FR-121**: Vector data and indexes MUST be stored in **segmented** form that can be flushed, merged, and vacuumed (FR-094), with an **mmap** option per the capability table.
- **FR-122**: Crash recovery MUST leave every collection consistent: no partially built index is served as complete, and no acknowledged point is lost.
- **FR-123**: A memory-mode vector collection MUST follow `003` memory-tier rules (definition survives, content may not); durable vector retention MUST require persistent/hybrid mode, replication, or the `013` contract.

### Functional Requirements — protocol surface

- **FR-130**: The engine MUST be reachable through the **Elasticsearch dialect** as `_knn_search` and `_search {"knn": …}`, through the **Redis dialect** `SS.*` vector family, through generic **`TypeOp`** emission from S3/WebDAV/Cassandra/ClickHouse, and through a native **pgvector-style PostgreSQL** surface, all mapping to the same collection/points without a second store.
- **FR-131**: The engine MUST expose a native **pgvector-style PostgreSQL** surface as a mandatory v1 dialect — PostgreSQL vector types, operators, and index access methods mapping onto the same collections, points, and query operations — and the PostgreSQL handler of `002` MUST provide this vector surface alongside the Elasticsearch, Redis, and generic `TypeOp` dialects.
- **FR-132**: A dialect that cannot express a feature MUST refuse with a named error identifying the dialect and the unsupported element; it MUST NOT silently downgrade or substitute another operation (`003` FR-041).
- **FR-133**: A collection created through one dialect MUST be visible, describable, and searchable through the others, with the type name and config consistent across dialects.
- **FR-134**: This feature MUST NOT regress first-binary behavior: existing Elasticsearch/Redis coverage, the `017` Redis dialect family, and the `002` handler mappings MUST continue to pass.

### Functional Requirements — observability

- **FR-140**: The engine MUST emit the declared `db_hnsw_*` series — at least HNSW nodes, edges, search duration, and search ef — with the `008` label set; declared-but-unemitted series are a defect.
- **FR-141**: The engine MUST track access counts, hit/miss where applicable, and operation duration labelled with type name and namespace (`003` FR-044) and per collection.
- **FR-142**: The engine MUST provide **recall/quality gates** that compare ANN results to exact search at defined `ef` values and fail with the measured recall when a threshold is not met.

### Functional Requirements — conformance and Definition of Done

- **FR-150**: A **vector conformance suite** MUST test every **Supported** capability with positive, negative, boundary, and recall cases against a live server; mandatory cases MUST NOT be mock-only; it MUST run under `cargo test -p spacestorage-conformance --features <profile>`.
- **FR-151**: The suite MUST include brute-force **ground-truth comparison** for nearest search, filtered search, and recall gates, plus per-dialect protocol tests for FR-130–FR-134.
- **FR-152**: **Probes** for every **Out-of-scope-for-now** row MUST return explicit not-supported/not-implemented answers; silent success is a conformance failure.
- **FR-153**: A catalog/descriptor entry that overstates a vector capability, datatype, metric, quantization mode, or operation MUST fail conformance (`003` FR-049); the published capability table MUST match implementation and test status.
- **FR-154**: Extension-path tests MUST prove that registering the vector additions leaves every pre-existing type descriptor and baseline count byte-for-byte unchanged (`003` FR-046 / SC-010).
- **FR-155**: The suite MUST cover **durability**: acknowledged writes recovered after restart (WAL replay) with versions intact (FR-103, FR-120, FR-122).

### Definition of Done (feature complete)

Feature work on the vector engine for the complete-product profile is **done** only when all of the following hold:

1. Every **Supported** row in the vector capability table has dedicated conformance coverage (positive, negative, boundary).
2. `vector_collection` and `vector_search` are registered through the `003` extension path with complete descriptors, and every pre-existing descriptor is unchanged (FR-154).
3. `ValueDomain` carries a `Vector(dimension, metric, datatype)` variant with validation, and dimension/metric change stays refused with a transform pointer (FR-003, FR-004).
4. Nearest search, filtered search, and recall gates are validated against brute-force ground truth.
5. Every acknowledged durable mutation survives a restart with versions intact (FR-155).
6. Every **Out-of-scope-for-now** probe returns an explicit refusal; zero silent successes.
7. All four mandatory protocol dialects (Elasticsearch kNN, Redis `SS.*`, generic `TypeOp`, native pgvector-style PostgreSQL) pass for the Supported feature set, with consistent type names and config across dialects.
8. The declared `db_hnsw_*` series emit with `008` labels, and recall gates pass at the documented thresholds.
9. The published capability table accurately reflects implementation and test status.
10. No mandatory vector test relies exclusively on mocks and no first-binary behavior regressed.
11. A multi-node conformance gate proves sharding, replication factor + write consistency, read consistency, shard transfer, and resharding with no point loss and continued query availability (FR-110–FR-113).
12. Collection and full-storage snapshots restore to a state identical to the source (point count, ids, vectors, payloads, config, aliases) (FR-093).
13. Every Query-API operation (FR-070–FR-075) has conformance coverage and matches its documented result shape and ordering.

### Key Entities *(include if feature involves data)*

- **Vector Collection**: A container of type `Vector collection` (L2) / `Vector Search` (L3) holding named vectors, payloads, points, indexes, and config; the unit of search, snapshots, aliasing, and distribution.
- **Named Vector**: One vector field of a collection/point (name, dimension, metric, datatype, index, quantization, cosine preprocessing).
- **Point**: An identified record with optional named vectors, a payload, and a version; the unit of lifecycle and optimistic concurrency.
- **Payload**: Structured attributes of a point, queried through payload field indexes and the filter model.
- **Vector Index**: An ANN or exact index (plain/brute-force, HNSW, sparse inverted, KD-tree, ScaNN) with its parameters and storage variant.
- **Quantization Setting**: A search/index representation (scalar int8, PQ, binary, packed) with rescore/oversampling/ignore controls; never the canonical stored value.
- **Filter**: The boolean predicate tree (`must`/`should`/`must_not`/`min_should` and leaf operators) over payloads and ids.
- **Query**: A retrieval request (nearest, recommend, discover, context, hybrid, sample, order_by, formula, MMR, feedback, text/BM25, search-matrix, grouped, batch) with search parameters.
- **Alias**: A stable name addressing a collection, atomically repointable.
- **Snapshot**: A point-in-time capture of a collection or the full storage, restorable.
- **Optimizer**: The background pass governed by thresholds that indexes, merges, and vacuums segments.
- **Shard / Replica / Consistency Setting**: The distribution declaration of a collection, expressed as the L1 capability layer (`004`/`012`).
- **Canonical Vector Value**: The single versioned, self-describing representation of vector values and vector operation payloads (`003` FR-042).
- **Capability Table**: The authoritative two-status list of v1 vector capabilities; owned by this feature; consumed by implementation, docs, and conformance.

## Success Criteria *(mandatory)*

### Measurable Outcomes

- **SC-001**: **100%** of **Supported** capabilities have conformance coverage, and **100%** of their acceptance scenarios pass against a live reference deployment; **0** mandatory failures.
- **SC-002**: **100%** of nearest-search and filtered-search mandatory cases match the brute-force ground-truth id set and ordering; **0** mismatches.
- **SC-003**: **100%** of dimension-mismatch and out-of-range writes are refused before storage with a named constraint; **0** silently stored invalid vectors.
- **SC-004**: **100%** of declared ANN `db_hnsw_*` series are emitted with required labels during a search workload; **0** declared-but-silent series.
- **SC-005**: Recall gates meet their documented threshold for **100%** of gated `ef` values, or fail with the measured recall; **0** unmeasured gate results.
- **SC-006**: **100%** of durably acknowledged point mutations are recovered after restart with versions intact; **0** lost acknowledged writes.
- **SC-007**: **100%** of **Out-of-scope-for-now** probes return explicit refusals; **0** silent successes.
- **SC-008**: Registering the vector additions leaves **100%** of pre-existing type descriptors and the baseline type count unchanged; **0** descriptor regressions.
- **SC-009**: The same query through **100%** of the mandatory dialects (Elasticsearch kNN, Redis `SS.*`, generic `TypeOp`, native pgvector-style PostgreSQL) returns a consistent id set; **0** cross-dialect divergence on the Supported feature set.
- **SC-010**: The published capability table matches implementation and test status for **100%** of listed capabilities at release tag.
- **SC-011**: A multi-node gate confirms sharding, replication, read consistency, shard transfer, and resharding preserve **100%** of points and keep queries answering during the move; **0** lost points.
- **SC-012**: Collection and full-storage snapshot restore reproduces **100%** of source points, ids, vectors, payloads, config, and aliases; **0** restore mismatches.
- **SC-013**: **100%** of Query-API operations (FR-070–FR-075) match their documented result shape and ordering on fixtures; **0** declared-but-unimplemented operations.

## Assumptions

- **Complete-product scope.** The vector engine is not in the first binary (`016`); PostgreSQL/Redis first-binary obligations and the `017` Redis dialect are unchanged.
- **`003` is the inventory owner.** This feature implements `003`'s named vector types and extends the inventory through the `003` extension path; it does not introduce a parallel hierarchy (constitution).
- **Dimension/metric change is a transform.** `003` FR-017b already refuses in-place dimension/metric change; this feature keeps that behaviour and points to `010`, rather than adding a re-dimensioning edit. Re-embedding/re-dimensioning is a transform.
- **Metric set is additive.** `l2`, `cosine`, `inner_product` from `003` FR-024a are the floor; `manhattan`/L1 and the `euclid`/`dot` aliases are additive registered items.
- **Score order is a product decision.** Larger-better for `cosine`/`dot`/`inner_product`; smaller-better for `euclid`/`l2` and `manhattan`/`l1`; exposed on every result.
- **Cross-product feature parity, not identical wire format.** "Parity with Qdrant" means the *feature set and semantics* are covered; exact request/response field names follow the SpaceStorage type system, the `002` dialect mappings, and this spec, not a byte-for-byte copy of another product's HTTP schema.
- **Quantization is an index/search representation.** Full-precision values remain the canonical stored values; quantization never replaces them (FR-052).
- **Plain/brute-force exact search is mandatory and cheap to keep.** It underwrites `exact=true`, `full_scan_threshold`, ground truth, and recall gates.
- **Distribution composes `004`/`012`.** Sharding/replication/consistency reuse the L1 capability layer; semantics of placement, quorum, and ordering are owned by `004`/`008`/`012` and are not redefined here. The distributed surface (shard keys, replication factor, shard transfer, resharding) is **mandatory in v1** and carries a mandatory multi-node vector conformance gate.
- **Durability follows `013`.** WAL, fsync-on-blocking-pool, tombstone retention, and crash recovery follow the durability contract; this feature adds the vector/point mutation records.
- **Observability follows `008`.** Metric names, labels, and Four Golden Signals follow the observability feature; this feature guarantees the vector series and counts exist with the required labels.
- **Protocols follow `002`.** New dialects map onto the abstract type interface; a dialect never keeps a schema of its own (`003` FR-017a).
- **Allocator/metadata follow `006`/`007`.** Collection metadata and snapshots live in controller storage; per-namespace quotas and authz are enforced by `007`/`014`.
- **Batch and grouped forms share the core engine.** They are thin compositions over the core search and lifecycle paths, not separate engines.
- **Snapshot bound is documented, not magical.** A snapshot during writes is consistent for the committed segments at that moment; the exact bound is a planning decision recorded in the capability table.

## Dependencies

- Multiparadigm type system, catalogs, descriptors, canonical representation, extension path (`specs/003-type-system`).
- Protocol drivers, dialect mappings, `TypeOp` emission (`specs/002-protocol-drivers`).
- Query execution planner/executor and capability dispatch (`specs/005-query-execution`).
- Redis dialect coverage (`specs/017-redis-dialect-coverage`) — the `SS.*` vector family is made real here; `017` MUST NOT regress.
- Distribution/placement, quorum, consistency (`specs/004-distribution-placement`, `specs/012-internode-and-time`, `specs/008-observability` as referenced).
- Durability, WAL, recovery (`specs/013-durability-and-recovery`).
- Control plane, membership, metadata storage (`specs/006-control-plane`, `specs/011-identity-membership`).
- Tenancy, authz, keys (`specs/007-tenancy-security`, `specs/014-authz-keys`).
- Observability metrics and labels (`specs/008-observability`).
- Migration and transforms for dimension/metric change and re-indexing (`specs/010-migration-transforms`).
- Compatibility ceiling and limits (`specs/015-compatibility-and-limits`).
- MVP sequencing (`specs/016-mvp-and-nongoals`) — vector engine is not in the first binary.
- Runtime/CLI/admin surface (`specs/001-runtime-cli-api`), admin UI (`specs/018`/`019` context).

## Out of Scope

- First-binary delivery of any vector engine slice (`016` unchanged).
- A **parallel** vector type hierarchy or a second type system; all additions go through the `003` extension path.
- Byte-for-byte compatibility with another product's HTTP request/response schema; parity is at the feature/semantics level.
- Redefining quorum, placement, replication, or ordering semantics owned by `004`/`008`/`012`.
- Redefining WAL/fsync/ack contract, tombstone retention, or snapshot/PITR mechanics owned by `013` (this feature adds vector/point mutation records and uses those mechanics).
- Metric series naming policy owned by `008` (this feature guarantees the vector series exist with the required labels).
- In-place dimension/metric change or destructive re-indexing; those are transforms (`010`).
- Non-vector protocol work, invoicing/billing export, and multi-process `spacestoraged` orchestration beyond existing runtime specs.
