# Data Model: Vector Engine (020)

Entities for the complete-product vector engine. Wire shapes and op args/results: [contracts/vector-operations.md](contracts/vector-operations.md). Type registration and canonical payloads: [contracts/type-registration.md](contracts/type-registration.md). Capability statuses: [contracts/capability-table.md](contracts/capability-table.md).

Everything here is expressed through the `003` type system (no parallel hierarchy). A **Vector Collection** is a container (`vector_collection` L2) whose content is a **Vector Search** storage model (`vector_search` L3); distribution is the L1 capability layer.

---

## 1. Vector Collection

The container: named vectors, points, indexes, config, aliases, distribution, snapshots. The unit of search, snapshot, aliasing, and distribution.

| Field | Type | Notes |
|-------|------|-------|
| `container_id` | ContainerId (uuid v7) | immutable identity (`003` R6) |
| `namespace` | NamespaceName | exactly one tenant |
| `name` | ContainerName | unique per namespace; mutable binding, stable alias target |
| `type_name` | `vector_collection` | L2 abstraction; content model `vector_search` (L3) |
| `mode` | `memory \| persistent \| hybrid` | `003` storage modes; memory content is volatile (R26) |
| `vectors` | `[NamedVector]` | at least one; several per collection |
| `payload_schema` | optional `ContainerSchema` | optional content owned by the type system (`003` FR-017a) |
| `payload_indexes` | `[PayloadIndex]` | forward-only effect on later writes (FR-060) |
| `hnsw_config` | `HnswConfig` | index defaults + explicit values (default vs explicit reported) |
| `optimizer_config` | `OptimizerConfig` | thresholds + segment limits |
| `wal_config` | `WalConfig` | `013`-governed knobs |
| `quantization` | optional `QuantizationSetting` | index/search representation only (R12/R32) |
| `sparse_config` | optional `SparseConfig` | sparse-vector + IDF modifier |
| `strict_mode` | bool | refuses constraint-violating upserts/queries (FR-091) |
| `distribution` | `DistributionDecl` | L1: shards/replication/consistency (R19) |
| `snapshot_capable` | bool | true for `vector_search` |
| `stats` | `CollectionStats` | access/hit/duration, per `008`/`003` FR-044 |

**Validation**: at least one named vector; dimension `1..=65536`; metric in the registered set; datatype in `{float32,float16,uint8}`; every point vector validated against its NamedVector (FR-024). A dimension/metric change is **refused in place** (FR-004) with a `010` transform pointer. Descriptor completeness is validated at registration (`003` FR-045), and registration MUST NOT alter baseline descriptors or the baseline count (FR-154).

**Relationships**: 1:N NamedVector, 1:N Point, 1:N PayloadIndex, 1:1 DistributionDecl, 1:N Alias (aliases address collections), 1:N Snapshot.

**State transitions**: `absent → created → (configured*) → (snapshotting) → (distributing) → dropped`. Mode is immutable after non-empty writes (in-place codec rewrite refused, `003`). Type is immutable for life.

## 2. Named Vector

One vector field of a collection/point.

| Field | Type | Notes |
|-------|------|-------|
| `name` | string | unique within the collection |
| `dimension` | u16/u32 | 1..=65536; frozen after create |
| `metric` | `MetricId` | cosine / euclid≡l2 / dot≡inner_product / manhattan≡l1 |
| `score_order` | `larger_better \| smaller_better` | derived from metric; reported on every result (FR-031) |
| `datatype` | `float32 \| float16 \| uint8` | write/search validation (FR-021) |
| `index` | `IndexRef` | plain\|hnsw\|sparse\|kdtree\|scann (+ on_disk/mmap) |
| `quantization` | optional `QuantizationSetting` | per named vector (R12) |
| `cosine_preprocessing` | bool | idempotent normalization for `cosine` (FR-032) |

**Validation**: search validates its target vector name; a write naming an undeclared vector is refused naming the declared vectors (FR-024); dimension/metric change refused (FR-004).

## 3. Point

An identified record: optional named vectors, a payload, a version.

| Field | Type | Notes |
|-------|------|-------|
| `id` | PointId | uuid or u64, unique per collection |
| `vectors` | `map<name, VectorValue>` | a point may carry some or all named vectors |
| `payload` | `Payload` | structured attributes |
| `version` | u64 | monotonic; advances on each mutation (FR-101) |
| `shard_key` | optional value | for method `custom` routing (R19) |

**Validation**: each supplied vector validated against its NamedVector (dimension/datatype); payload per the collection schema and payload-index rules; an expected-version write is refused as a conflict on a stale version with nothing stored (FR-101).

**State transitions**: `absent → upserted(v1) → updated(v2) → … → tombstoned → physically removed`. Delete is logical-then-physical (`013` tombstones); a concurrent search sees the point or not, never torn (FR-103). Duplicate-id upsert is last-write-wins per write ordering; version advances and supplied fields are replaced.

## 4. Vector Value (canonical)

The single self-describing, versioned representation of a vector (`003` FR-042 / FR-005).

| Variant | Fields | Notes |
|---------|--------|-------|
| Dense | `datatype`, `dims`, `elements[]` | `float32`→f32, `float16`→f16, `uint8`→u8 |
| Sparse | `pairs: [(index,u32, value:f32)]` | sorted; duplicate indices **summed** (FR-022) |
| Multivector | `tokens: [Dense]` | MaxSim token array; unequal counts allowed (FR-023) |

**Quantization (R12/R32)**: `QuantizationSetting { mode: scalar_int8 \| product \| binary \| packed, rescore: bool, oversampling: f32, ignore: bool }`. It is an **index/search representation**: the canonical dense value is stored at full precision, and `with_vector=true` returns it unchanged (FR-052).

## 5. Payload and Payload Index

**Payload**: an ordered/nested value map (JSON-shaped canonical). Writes support `set` / `delete` / `overwrite` / `clear`, including nested paths (FR-065).

**PayloadIndex** (one per kind per field, forward-only — FR-060):

| Field | Type | Notes |
|-------|------|-------|
| `field` | path | nested path allowed |
| `kind` | `keyword \| integer \| float \| geo \| datetime \| fulltext_bm25 \| bool \| uuid \| null \| facet` | semantics per kind |
| `created_at` | version | forward-only effect on later writes |
| `used` | bool (runtime) | reported as index-used/not on a filtered search (FR-064) |

**Validation**: geo requires a geo kind; full-text/BM25 feeds the text query and hybrid fusion; facet feeds facet counts.

## 6. Filter

The boolean predicate tree.

| Field | Type | Notes |
|-------|------|-------|
| `must` | `[Filter]` | AND |
| `should` | `[Filter]` | OR, with `min_should` minimum satisfiable (FR-062) |
| `must_not` | `[Filter]` | NOT |
| `min_should` | optional u32 | minimum `should` clauses |
| `leaf` | `FilterLeaf` | one of: `match(value\|text\|text_any\|phrase\|prefix\|substring\|any\|except)`, `range(gt/gte/lt/lte)`, `geo_bounding_box\|geo_radius\|geo_polygon`, `values_count`, `is_empty`, `is_null`, `has_id`, `has_vector`, `nested(conditions, ...)`, `slice(offset,limit)` |

**Validation**: the returned set MUST equal the boolean ground truth (FR-062); `nested` matches within a single nested object (FR-063); an unindexed-field filter is correct via fallback and the response indicates the index was not used (FR-064).

## 7. Vector Index

An ANN or exact index with its parameters and storage variant.

| Field | Type | Notes |
|-------|------|-------|
| `kind` | `plain \| hnsw \| sparse \| kdtree \| scann` | registered primitives (FR-008/FR-043) |
| `params` | per-kind | HNSW: `m`, `ef_construct`, `full_scan_threshold`, `max_indexing_threads`, `on_disk`, `payload_m` (FR-041) |
| `on_disk` | bool | mmap/chunked variant (FR-042/FR-121) |
| `state` | `absent \| building \| built \| merged \| vacuumed` | a partially built index is never served as complete (FR-122) |
| `capability descriptor` | `OperationSpec` set | ordering/filtering/native/cost, discoverable without reading data (FR-006) |

**Validation**: missing/unsuitable index degrades to exact (FR-042); filtered search strategy (push-down vs post-filter) is reported (FR-044).

**State transitions**: `absent → building → built → (merged)* → vacuumed`; a crash during build returns to `absent`/`building` with no partial index served (FR-122).

## 8. Query

A retrieval request carrying search parameters.

| Field | Type | Notes |
|-------|------|-------|
| `kind` | `nearest \| scroll \| count \| retrieve \| facet \| recommend \| discover \| context \| hybrid \| sample \| order_by \| formula \| mmr \| feedback \| text \| search_matrix \| grouped \| batch` | full Query API (FR-070–FR-075) |
| `target` | named vector (or several for fusion/matrix) | validated (FR-024) |
| `query_vector` | dense/sparse/multivector | optional for non-vector queries |
| `filter` | optional Filter | §6 |
| `limit`/`offset` | u32 | no padding when limit > size (edge case) |
| `with_payload` / `with_vector` | bool | ids+scores-only when both false (US1.6) |
| `score_threshold` | optional f32 | metric-native order (FR-080) |
| `hnsw_ef` / `exact` | optional / bool | `exact` takes precedence (FR-081) |
| `quantization controls` | rescore/oversampling/ignore | reported; `ignore`/`exact` do not change exact result (FR-051) |
| `filter_strategy` | `push_down \| post_filter \| exact` | reported (FR-044) |
| `shard_key` / `lookup_from` | optional | routing / forwarding (FR-082) |
| `read_consistency` | `majority \| quorum \| all` | L1 knob (FR-111) |

**Result**: `{ results: [{ id, score, payload?, vector? }], score_order, filter_strategy, index_used, shards_queried }` (details in contracts). Recommendation/fusion/MMR/search-matrix/grouped semantics are in [contracts/queries.md](contracts/queries.md).

## 9. Alias

A stable name addressing a collection, atomically repointable.

| Field | Type | Notes |
|-------|------|-------|
| `alias` | string | unique per namespace |
| `target` | collection name / ContainerId | atomic repoint (`arc-swap`); no missing-alias window (FR-092) |

**Validation**: an alias pointing at a deleted collection fails resolution with a named error; it is not silently retargeted (edge case). Aliases are restored by full-storage snapshot (FR-093).

## 10. Snapshot

A point-in-time capture, restorable.

| Field | Type | Notes |
|-------|------|-------|
| `scope` | `collection \| full_storage` | FR-093 |
| `created_at` | timestamp | |
| `consistency_bound` | documented | consistent for **committed segments at snapshot time**; reported (Assumption) |
| `contents` | segments + manifest + config + aliases | restore reproduces points/ids/vectors/payloads/config/aliases |

**State transitions**: `requested → serializing (blocking pool) → written → restorable`; restore `→ hydrating → ready` with WAL replay per `013`.

## 11. Optimizer

The background pass governed by thresholds.

| Field | Type | Notes |
|-------|------|-------|
| `indexing_threshold` | count/bytes | when a segment becomes indexed |
| `memmap_threshold` | count/bytes | when a segment is mmapped |
| `deleted_threshold` | fraction | when deleted points trigger merge |
| `max_segment_size` / `max_segment_count` | | segment limits |
| `vacuum` | policy | tombstone reclamation |
| `state` | observable | segment count / indexed / deleted counts reflect a pass (FR-094) |

**State transitions**: `idle → running (blocking pool) → idle`; a crash mid-pass returns to a consistent state with no partial index served (edge case / FR-122).

## 12. Shard / Replica / Consistency Setting

The distribution declaration, expressed as the L1 capability layer over `003`.

| Field | Type | Notes |
|-------|------|-------|
| `shard_number` | u32 | `auto` computes; `custom` + shard keys (FR-110) |
| `sharding_method` | `auto \| custom` | custom routes by shard key; absent key → documented default |
| `shard_key` | per point | routing key for `custom` |
| `replication_factor` | u32 | L1 replication (FR-111) |
| `write_consistency` | `weak \| medium \| strong` | maps to `013` ack (FR-102) |
| `read_consistency` | `majority \| quorum \| all` | `all` + a down replica → fails, no stale silent result (US7.4) |
| `quorum_domain` | from `008`/`012` | not redefined here |

**Operations**: shard transfer and resharding preserve all points with continued query availability (FR-112 / SC-011), validated by the multi-node gate.

## 13. Capability Table row

The authoritative two-status list.

| Field | Type | Notes |
|-------|------|-------|
| `capability` | string | dense/named/batch/sparse/multivector; metrics/datatypes; indexes; quantization; payload indexes; filter ops; query ops; collection/lifecycle/distribution/persistence/observability |
| `status` | `supported \| out_of_scope_for_now` | exactly two (no Preview tier) |
| `conformance_ref` | module/case | links the Supported row to its dedicated test; OOS rows link their probe |
| `notes` | string | refusal form for OOS rows |

**Validation**: a catalog/descriptor entry that overstates a capability fails conformance (FR-153); the published table matches implementation/test status (SC-010).

---

## Entity relationships

```
Namespace
 └── VectorCollection (vector_collection L2 / vector_search L3)
      ├── NamedVector (1..N) ── IndexRef (1) ── QuantizationSetting (0..1)
      ├── Point (0..N) ── VectorValue per name + Payload + version
      ├── PayloadIndex (0..N, forward-only)
      ├── DistributionDecl (shards/replication/read-consistency)
      ├── CollectionStats (db_hnsw_* + per-collection counters)
      └── Snapshot (collection)
 Alias (namespace-scoped) ──> VectorCollection
 FullStorageSnapshot ──> { collections + aliases }
 CapabilityTable ──> conformance results
```

## State machines

**Point lifecycle / version** (`S=(absent)`; `U=upsert`, `P=payload-update`, `V=vector-update`, `D=delete`):
```
(absent) --U--> v_n --U/P/V--> v_{n+1} --D--> tombstone --physical--> (gone)
expected-version write with stale v  --> refused (conflict), no state change
```

**Collection lifecycle**:
```
(absent) --create--> created --configure--> configured --snapshot--> (created)
configured --declare-distribution--> distributing --reshard/transfer--> distributing
* --drop--> (absent)   (type immutable; dim/metric change refused → 010 transform)
```

**Alias repoint** (atomic):
```
alias -> A  --repoint(B)--> alias -> B   (single arc-swap; no intermediate missing state)
```

**Optimizer pass**:
```
idle --threshold reached--> running(spawn_blocking) --index/merge/vacuum--> idle
crash during running --> consistent collection; no partial index served as complete
```

**Snapshot / restore**:
```
requested --serialize(blocking)--> written --restore--> hydrating(WAL replay + segments) --> ready
```

**Shard transfer / resharding**:
```
collection(shard_number=N) --transfer(shard s)--> queryable throughout; point counts exact after
collection --reshard(N')--> point-count preserved; queries continue answering
```

**Index build / recovery**:
```
absent --build(spawn_blocking)--> built   (--on_disk--> mmap-resident)
crash during build --> absent/building (never served as complete)
```
