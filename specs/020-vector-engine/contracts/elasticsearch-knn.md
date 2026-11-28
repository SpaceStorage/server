# Contract: Elasticsearch kNN Dialect Surface

Normative for FR-130/FR-133/FR-134 and US5.1/SC-009. Added to `crates/handler-elasticsearch` (routes in `src/router.rs`, dispatch in `src/dispatch.rs`); it is the **primary mandatory** vector surface.

## 1. Routes

| Method | Path | Maps to |
|--------|------|---------|
| `POST` | `/{index}/_knn_search` | `knn` (pure kNN) |
| `POST`/`GET` | `/{index}/_search` with a `"knn"` clause | `knn` (clause inside search) |

The router adds a `_knn_search` arm and extends `classify_search` to recognise a top-level `knn` clause (currently unrecognised → `SCRIPT`/MustNot). A kNN body is dispatched as the vector `knn` op; a non-kNN body keeps the existing ES behaviour unchanged (no regression).

## 2. Request mapping

| ES field | Vector op arg |
|----------|---------------|
| `knn.field` | `vector_name` |
| `knn.query_vector` | `query` (dense) |
| `knn.k` / `size` | `limit` |
| `knn.num_candidates` | `hnsw_ef` (search-time candidates) |
| `knn.filter` | `filter` |
| `_source` / `fields` | `with_payload` / `with_vector` |
| `knn.similarity` / threshold | `score_threshold` (metric order) |
| quorum/timeout headers | `QueryOptions` (constitution VIII) |

## 3. Response mapping

The response follows the `002` Elasticsearch mapping: `hits.hits[]` with `_id`, `_score`, `_source` (payload), and the returned vector when requested. `_score` ordering follows the named vector's `score_order`. The internal result's `filter_strategy`, `index_used`, and `exact` MAY be surfaced as documented extension fields; core ES clients see the standard shape.

## 4. Refusals

- A kNN element with no ES wire form (e.g. an unsupported filter operator) is refused naming the dialect and the element (FR-132) — never a silent downgrade or empty success.
- An unsupported ANN/quantization control is refused naming the parameter (FR-083).
- Non-kNN search/aggregation behaviour is unchanged; the existing `dialect_*`/compat ES suites MUST keep passing (FR-134).

## 5. Consistency

A collection created here is describable via `GET /_cat/indices` and searchable through the internal API and the other three dialects with the same type name and config (FR-133 / SC-009).
