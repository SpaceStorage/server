# Quickstart: Vector Engine (020)

A validation/run guide that proves the vector engine works end-to-end. This is **not** implementation guidance — details live in [plan.md](plan.md), [data-model.md](data-model.md), and [contracts/](contracts/README.md). Every step maps to a success criterion.

## Prerequisites

- Build the complete-product profile (the vector engine is **not** in the first binary):
  `cargo build -p spacestoraged --features complete-product`
- Start a node with the Elasticsearch, Redis, PostgreSQL, and a generic-`TypeOp` entrypoint enabled on distinct ports (`002`/constitution V).
- One namespace (`acme`) bound to a principal (`014`); one namespace-default session.
- The conformance harness available: `cargo test -p spacestorage-conformance --features complete-product`.

## 1. Create a collection and run nearest search (US1 / SC-002, SC-003)

```text
# via the internal API initial state; every dialect below reaches the same collection
CREATE vector_collection acme/products (
  vector "title"   dims=768 metric=cosine datatype=float32 index=hnsw,
  vector "image"   dims=512 metric=euclid datatype=float16 index=hnsw,
  vector "sparse"  sparse=on idf=on
)
```
- Upsert a fixture of points with payloads + vectors; read each back unchanged.
- Upsert a point with `dims=769` → **refused**, naming the dimension constraint; nothing stored (SC-003).
- Run `nearest {vector_name:"title", query:q, limit:10}` → 10 results with ids/scores/payloads, `cosine` larger-better order.
- Run the same with `exact=true` → matches the test's brute-force ground truth exactly (SC-002).
- Run with `with_payload=false, with_vector=false` → ids + scores only.

## 2. Filtered search (US2 / SC-002)

- Create one payload index per kind on `genre` (keyword), `price` (float), `loc` (geo), `body` (fulltext-bm25), `tags` (facet), `active` (bool), `sku` (uuid), `deleted_at` (datetime).
- Run each filter operator (`must`/`should`/`must_not`/`min_should`, `match`, `range`, `geo_*`, `values_count`, `is_empty`/`is_null`, `has_id`, `has_vector`, `nested`, `slice`) and assert the result set equals the in-memory boolean ground truth.
- Filter a field with **no** index → results correct, response has `index_used=false`.
- Observe `filter_strategy` (`push_down`/`post_filter`/`exact`) in the response.

## 3. Collection management, aliases, snapshots, optimizers (US3 / SC-012)

- Change each config group (HNSW, optimizer, WAL, quantization, strict, sparse); describe shows new values with default-vs-explicit provenance.
- Enable strict mode → an upsert naming an unknown vector is refused naming the constraint; a query on a strict-filtered field is refused.
- Create `alias products → A`; repoint to B while a reader keeps using `products`; the reader resolves to B with no missing-alias window.
- Take a collection snapshot, restore under a new name → point count, ids, vectors, payloads, config match (SC-012).
- Take a full-storage snapshot, restore → every collection + alias present at snapshot time returns (SC-012).
- Force an optimizer pass at configured thresholds → segment/indexed/deleted state reflects the pass.

## 4. Point lifecycle, versions, write ordering (US4 / FR-155)

- Apply `update payload set/delete/overwrite/clear`; the payload matches exactly and the version advances.
- `delete by id`, `by filter`, `by vector`; a later count/scroll reflects the deletion.
- Upsert at version `v` with expected version `v` succeeds; with a stale version is refused as a conflict, nothing stored.
- `write_ordering=strong` ack meets the `013` durable contract; `weak` is observably weaker.
- Restart the node after acknowledged writes → all durably acknowledged mutations recovered (WAL replay) with versions intact (SC-006).

## 5. Protocols (US5 / SC-009, FR-134)

Run the **same** nearest search through each dialect against one collection and assert identical id sets:

```bash
# Elasticsearch kNN
curl -s :9200/products/_knn_search -d '{"knn":{"field":"title","query_vector":[…],"k":10}}'
curl -s :9200/products/_search     -d '{"knn":{"field":"title","query_vector":[…],"k":10}}'

# Redis SS.* (real, replacing the stub)
redis-cli -p 6379 SS.CREATE products title 768 COSINE FLOAT32
redis-cli -p 6379 SS.UPSERT products 1 "[…]" '{"genre":"x"}'
redis-cli -p 6379 SS.SEARCH products title "[…]" LIMIT 10

# pgvector-style PostgreSQL (native, mandatory)
psql -p 5432 -c "CREATE TABLE products (id bigint, title vector(768));"
psql -p 5432 -c "CREATE INDEX ON products USING hnsw (title vector_cosine_ops);"
psql -p 5432 -c "SELECT id FROM products ORDER BY title <=> '[…]' LIMIT 10;"

# generic TypeOp from S3/WebDAV/Cassandra/ClickHouse
# emit a vector TypeOp; the result is the canonical vector_search/result payload
```
- A dialect that cannot express a feature (e.g. a filter operator with no wire form) → named refusal identifying the dialect and the element (no silent downgrade).
- `017` Redis commands still work; existing ES/PG behaviours unchanged.
- A collection created in one dialect is listed/described consistently in another.

## 6. Advanced Query API (US6 / SC-013)

- `recommend` (average-vector/best-score/sum-scores) excludes example ids and follows the documented combination.
- `hybrid` fuses lists with RRF and DBSF; fused order follows the formula.
- `mmr` trades relevance vs dissimilarity as `lambda` changes.
- `sample`, `order_by`, `formula` return the documented set/order.
- `grouped` returns per-group hits + group size/score; `search-matrix` returns one result set per pair/offset.
- `text`/BM25 scores against a full-text index and is fusible with vector scores via `hybrid`.

## 7. Distributed collection (US7 / SC-011)

- `shard_number=N`, method `auto` → points distributed; search fans out and merges to a global top-k.
- method `custom` + shard keys → a point lands on the shard for its key; search with `shard_key` targets it.
- replication factor `r` + write consistency → a write ack meets the declared consistency within the source `quorum_domain`.
- read consistency `all` with one replica down → the read **fails** per the declared consistency.
- shard transfer on a live collection → queries keep answering; point counts exact after.
- resharding → new shard count reached with no point loss.

## 8. Observability and recall (US8 / SC-004, SC-005)

- Run a search workload and scrape:
  ```
  db_hnsw_nodes db_hnsw_edges db_hnsw_search_duration_seconds db_hnsw_search_ef
  ```
  All MUST be present with the `008` label set and non-degenerate values (SC-004).
- Run the recall gate at the gated `ef` values → recall meets the threshold, or the gate **fails with the measured recall** (SC-005).
- Confirm access counts / hit-miss / duration are labelled with type name, namespace, and collection.

## 9. Out-of-scope probes (SC-007)

Probe each Out-of-scope row (GPU ANN, `io_uring` backend, embedding inference, edge/FFI, telemetry, quotas, gRPC mirror, foreign wire schema, parallel hierarchy, in-place dim/metric change) through `VectorEngine::probe_capability(...)` → each returns an **explicit** `out_of_scope` refusal naming the capability; zero silent successes. The in-place dimension/metric change row is additionally driven through the real `update_collection_config` frozen-param path, which refuses with a `010` transform pointer (`FieldChangeRefused`).

## 10. Extension-path isolation (SC-008)

Register the vector additions and assert the pre-existing type descriptor set and the baseline type count are **byte-for-byte unchanged** (FR-154).

## Full-gate run

```bash
cargo test -p spacestorage-conformance --features complete-product
```
Green on every `vector_*` module plus the untouched `017`/ES/PG/first-binary suites is the merge gate. The published capability table (`artifacts/vector-capability-table.{md,json}`) MUST match these results (SC-010); regenerate it with:

```bash
SPACESTORAGE_REGEN_ARTIFACTS=1 cargo test -p spacestorage-conformance \
  --features complete-product --test vector_matrix_audit \
  capability_table_artifacts_match_the_generator
```

The mandatory vector cases run **live** against the real in-process `VectorEngine` (bounded blocking pool) — never mock-only (T158). `vector_matrix_audit` also enforces descriptor honesty (FR-153), cross-dialect id-set agreement (SC-009), brute-force ground truth (SC-002), and per-row capability-matrix links (SC-010).
