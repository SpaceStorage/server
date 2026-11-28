# Contract: Internal Vector Operations (`knn`, `filtered_knn`, `nearest`)

Normative for FR-006, FR-010, FR-070, FR-080–FR-083. These are the ops the four dialects translate to and the planner dispatches. Capability descriptors make them discoverable from metadata without reading data.

## 1. Operations

| Op | Kind | Purpose |
|----|------|---------|
| `nearest` | read | top-k nearest search over one named vector (the primitive; plain/HNSW/sparse/kdtree/scann) |
| `filtered_knn` | read | nearest search with a payload filter; strategy (`push_down`/`post_filter`/`exact`) chosen and reported |
| `knn` | read | clause form used by wire dialects that carry a kNN clause inside a larger search/query (fusion, matrix, grouped); superset of `filtered_knn` args |

`nearest` ≡ `knn` with no filter; `filtered_knn` ≡ `knn` with a filter. They are distinct descriptors so the planner and capability table can express exactly which ordering/filtering guarantee each carries.

## 2. Args (canonical `$type: vector_search/knn_args`)

| Field | Type | Required | Notes |
|-------|------|----------|-------|
| `vector_name` | string | yes | validated against the collection's named vectors (FR-024) |
| `query` | VectorValue (dense/sparse/multivector) | yes | validated against dim/datatype (FR-021/FR-025) |
| `limit` | u32 | yes | limit > size returns all, no padding (edge case) |
| `offset` | u32 | no (0) | |
| `filter` | Filter | no | [filter-model.md](filter-model.md) |
| `with_payload` | bool | no (true) | |
| `with_vector` | bool | no (false) | full-precision canonical value (FR-052) |
| `score_threshold` | f32 | no | interpreted in metric order (FR-031/FR-080) |
| `hnsw_ef` | u32 | no | search-time ANN knob (FR-081) |
| `exact` | bool | no (false) | takes precedence over ANN/quantization (FR-081) |
| `rescore` / `oversampling` / `ignore` | bool / f32 / bool | no | quantization controls (FR-051) |
| `filter_strategy` | `auto\|push_down\|post_filter` | no (auto) | reported in result |
| `shard_key` | value | no | routing (FR-082) |
| `lookup_from` | shard/ref | no | forwarding (FR-082) |
| `read_consistency` | `majority\|quorum\|all` | no | L1 knob (FR-111) |

## 3. Result (canonical `$type: vector_search/result`)

| Field | Type | Notes |
|-------|------|-------|
| `results` | `[{ id, score, payload?, vector? }]` | ordered by `score_order` |
| `score_order` | `larger_better \| smaller_better` | derived from metric; clients never guess (FR-031) |
| `filter_strategy` | `push_down \| post_filter \| exact` | reported (FR-044) |
| `index_used` | bool | false when a filter fell back to a scan (FR-064) |
| `shards_queried` | [shard] | for distributed fan-out (FR-110) |
| `exact` | bool | true when the exact path answered |

Rules:
- `exact=true` or `ignore=true` MUST NOT change the exact result versus brute force (FR-051/FR-040); ignored ANN/quantization controls are noted (FR-083/edge case).
- A `score_threshold` is applied in the metric's native order (R6); a `cosine` and an `euclid` threshold are not interchangeable (edge case).
- No parameter that changes semantics is silently ignored; unsupported/out-of-range combinations are refused naming the parameter (FR-083).

## 4. Capability descriptors and dispatch

Each op is registered as an `OperationSpec` (`003` R18) and answered from the descriptor **without reading data** (FR-006). `crates/query` replaces the `TypeOp → NotSupported` catch-all in `engine.rs` with:

```
op in type's registered operation set  -> dispatch to crates/vector engine
op NOT in set (or unknown TypeOp)      -> TypeError::NotSupportedByType { type, op }  (003 FR-041 / FR-010)
```

- The planner exposes each op's `ordering`/`filtering`/`native` so it can choose an index-backed read.
- An unknown `TypeOp` reaching the vector engine is refused naming the type and the operation (edge case; FR-010).

## 5. Exact path and ANN fallback

- `plain`/brute-force is always available and is the ground truth for `exact=true`, `full_scan_threshold`, and recall gates (FR-040).
- A missing/unsuitable ANN index falls back to exact (FR-042); the result marks `exact=true`.
- Filtered search is correct in both push-down and post-filter modes and reports the strategy (FR-044).
