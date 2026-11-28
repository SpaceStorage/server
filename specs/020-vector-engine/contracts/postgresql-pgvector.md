# Contract: Native pgvector-style PostgreSQL Surface

Normative for FR-131/FR-132/FR-133 and US5.6/SC-009. Mandatory in v1. Added to `crates/handler-postgresql` (SQL lowering in `src/sql.rs`, wire in `src/wire.rs`/`src/serve.rs`); it maps onto the same collections/points/ops as the other dialects — no second store.

## 1. Vector types

| Postgres type | Maps to |
|---------------|---------|
| `vector(d)` | dense vector, `dims = d` |
| `halfvec(d)` | dense vector, `datatype = float16` |
| `sparsevec(d)` | sparse vector (index/value pairs) |
| `vector`/`halfvec` column on a `vector_collection` | the named vector of the collection |

A `CREATE TABLE … (embedding vector(768))` maps to a `vector_collection` with a named vector `embedding` (dimension 768), unless a metric/datatype option is supplied. The PostgreSQL handler already renders typed columns from the abstract interface; the vector types join that vocabulary.

## 2. Operators

| Operator | Meaning | Metric |
|----------|---------|--------|
| `<->` | Euclidean (L2) distance | `euclid`/`l2` (smaller better) |
| `<=>` | cosine distance | `cosine` (smaller better) |
| `<#>` | negative inner product | `dot`/`inner_product` (larger better) |
| `<+>` | L1 / Manhattan distance | `manhattan`/`l1` (smaller better) |

Score order is preserved: a `ORDER BY embedding <-> $1 LIMIT k` returns the k nearest in the operator's native order.

## 3. Index access methods

| DDL | Maps to |
|-----|---------|
| `CREATE INDEX … USING hnsw (embedding vector_l2_ops)` | HNSW index, metric `l2` |
| `… USING hnsw (embedding vector_cosine_ops)` | HNSW, `cosine` |
| `… USING ivfflat (embedding vector_ip_ops)` | registered ANN primitive (KP/ScaNN path) over `dot` |
| optional `WITH (m=…, ef_construction=…)` | HNSW params (`m`, `ef_construct`) |

A query naming an access method with no vector wire form is refused naming the dialect and the element (FR-132). `hnsw_ef` is settable per session/statement where the dialect supports it.

## 4. Mapping and result

- A pgvector-style query lowers to the internal `knn`/`filtered_knn` op and returns the same nearest id set and compatible ordering as the internal API (US5.6 / SC-009).
- Filters expressed in `WHERE` lower to the payload filter model ([filter-model.md](filter-model.md)) where expressible; otherwise the dialect refuses naming the element.
- The option-less default is `vector(…)` with the query operator choosing the metric.

## 5. Refusals and non-regression

- Unsupported operators/indexes/filters/params are refused naming dialect + element (FR-132); no silent downgrade.
- Existing PostgreSQL behaviour (catalog DDL, scans, document store, COPY) is unchanged (FR-134).
- Collections created through `CREATE TABLE … vector(d)` are visible/describable/searchable through the ES, Redis, and `TypeOp` dialects with consistent type name/config (FR-133 / SC-009).
