# `spacestorage-vector` — vector engine (020)

A complete-product, Qdrant-class vector search engine delivered **behind** the
existing `003` abstract datatype interface. It implements the vector names `003`
already declares — `Vector` (L0), `KD-tree` / `HNSW` / `ScaNN` (L0), `Vector
collection` (L2), `Vector Search` (L3) — with real behaviour, operation sets, and
canonical payloads instead of opaque byte arrays or generic key-value maps.

This crate is **complete-product only**. It is **not** linked into the first
binary (`016`), and the `017` Redis dialect family MUST NOT regress.

## "No parallel type hierarchy" rule

Every addition to the inventory — datatypes, metrics, quantization modes,
payload-index kinds, query operations, optimizer knobs — registers through the
`003` extension path (`crates/types`, FR-045–FR-049). There is **no** second type
system, and no dialect keeps its own schema. Registration is purely additive: it
never mutates a baseline descriptor and never changes the baseline type count
(FR-154 / SC-008). `vector` / `kd_tree` / `hnsw` / `scann` carry their ANN
capability in an additive `AnnDescriptor`, leaving their baseline top-level
`operations` untouched.

## Bounded-blocking-pool invariant (constitution II)

Database request work MUST NOT block Tokio worker threads. The following CPU-bound
or blocking work runs on the **bounded blocking pool** (never on the async worker
pool):

- ANN graph **build** (HNSW / ScaNN / KD-tree / sparse)
- PQ / scalar **codebook training**
- optimizer **merge / vacuum** passes
- **snapshot** serialization / restore
- index **load / mmap**

`parking_lot` locks are never held across an `.await`.

## Module map

| Module | Responsibility |
|---|---|
| `canonical` | RFC 8785-style `$type` envelopes: encode/decode, per-type versions. |
| `descriptor` | `OperationSpec` for `nearest` / `filtered_knn` / `knn` (metadata-only). |
| `capability` | Two-status capability table (`Supported` / `Out-of-scope-for-now`) + artifact generator. |
| `error` | Named refusal taxonomy (dimension, metric-change → `010`, strict, dialect, out-of-scope). |
| `metric` | Distance metrics, aliases, score order, cosine preprocessing. |
| `datatype` | `float32` / `float16` / `uint8` representations + element validation. |
| `model/` | `VectorCollection`, `NamedVector`, `Point`, payload, config groups. |
| `index/` | `VectorIndex` trait + `plain` (exact), `hnsw`, `sparse`, `kdtree`, `scann`. |
| `quantize/` | Scalar int8 / PQ / binary / packed + search-time `rescore`/`oversampling`/`ignore`. |
| `payload_index/` | Per-field payload indexes (forward-only). |
| `filter/` | Filter tree + leaf operators + unindexed fallback. |
| `query/` | nearest / scroll / count / retrieve / facet + Query-API compositions. |
| `lifecycle` | Point upsert/delete/update, versions, write ordering, durable WAL. |
| `optimizer` | Indexing/memmap/deleted thresholds, segment size/count, vacuum. |
| `alias` | Atomic alias registry (`arc-swap`). |
| `snapshot` | Collection + full-storage snapshot capture/restore. |
| `shard` | Sharding, routing, transfer, resharding (composes `004`). |
| `observability` | `db_hnsw_*` series, per-collection counters, recall/quality gate. |

## Capability artifact

`capability.rs` renders a human-readable and machine-readable capability table.
The generated artifacts live at:

```
specs/020-vector-engine/artifacts/vector-capability-table.md
specs/020-vector-engine/artifacts/vector-capability-table.json
```
