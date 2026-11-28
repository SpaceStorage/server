# Contract: Query API

Normative for FR-070–FR-076, SC-013. Every operation below is a v1 **Supported** promise. All are thin compositions over the core `nearest`/`filtered_knn` path ([vector-operations.md](vector-operations.md)) and the payload filter model ([filter-model.md](filter-model.md)); none is a separate engine.

## 1. Core retrieval

| Op | Args (beyond common) | Result | Notes |
|----|----------------------|--------|-------|
| `nearest` | `vector_name`, `query`, `limit`, `offset`, search params | ordered `{id,score,payload?,vector?}` | FR-070 |
| `scroll` | `filter?`, `limit`, `offset`/cursor, `with_*` | paged points by id | no scoring |
| `count` | `filter?` | `{count}` | exact set size |
| `retrieve` | `ids[]` or `filter` | points by id | |
| `facet` | `field`, `filter?`, `limit` | `{value,count}` list | requires a `facet` payload index |

## 2. Recommendation and discovery

| Op | Strategy | Semantics |
|----|----------|-----------|
| `recommend` | `average_vector` | search with the averaged example vectors |
| | `best_score` | combine per-candidate best of positive/negative scores |
| | `sum_scores` | sum positive-example similarities minus negative |
| `discover` | positive + negative context | rank by the documented discover combination |
| `context` | ordered context pairs | pairwise ordering constraints folded into the score |

Example ids are excluded from results (US6.1). Score combination order is documented and tested.

## 3. Fusion and hybrid

| Op | Fusion | Formula |
|----|--------|---------|
| `hybrid` | `rrf` | `Σ 1/(k + rank_i)` across rank lists (multiple vectors and/or BM25) |
| `hybrid` | `dbsf` | score-normalised distribution-based fusion across lists |

`text`/BM25 (FR-074) produces a lexical score against a `fulltext_bm25` payload index; BM25 lists are fusible with vector lists via `hybrid`. Fused order follows the documented formula (US6.2).

## 4. Reshaping

| Op | Args | Result |
|----|------|--------|
| `sample` | `limit`, `filter?` | random sample (documented generator) |
| `order_by` | `key` (field or datetime/geo), `direction` | ordered set, no vector scoring |
| `formula` | scoring formula over fields/vectors | computed score and order |
| `mmr` | `lambda` (diversity) | successive results trade relevance vs dissimilarity (US6.3) |
| `feedback` | relevant/irrelevant example ids | relevance feedback re-weighting |

## 5. Batch, matrix, grouped

| Op | Args | Result |
|----|------|--------|
| `search-matrix` | `pairs[]`, `offsets[]` | one result set per requested pair/offset (US6.6) |
| `grouped` search/query | `group_by` field, `group_size`, `limit` | per-group hits + group size/score (US6.5) |
| `batch` | `[operation]` | per-operation outcomes, each per its own contract (FR-075) |

## 6. Common search parameters

`limit`, `offset`, `with_payload`, `with_vector`, `score_threshold`, `hnsw_ef`, `exact`, quantization controls (`rescore`/`oversampling`/`ignore`), `filter_strategy`, `shard_key`, `lookup_from`, `read_consistency`. Precedence and validation: [vector-operations.md](vector-operations.md) §2–§3, FR-080–FR-083.

## 7. Refusals

- An operation or parameter that cannot be expressed returns an explicit not-supported/not-implemented answer naming the element; it MUST NOT silently degrade to a different operation (FR-076/FR-132).
- Every Query-API operation has conformance coverage matching its documented result shape and ordering (SC-013).
