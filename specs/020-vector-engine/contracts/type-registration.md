# Contract: Vector Type Registration (`003` extension path)

Normative for FR-001–FR-010, FR-003/FR-004, FR-045–FR-049, FR-154/SC-008. Registration happens in `crates/types` through the existing builder; the engine crate `crates/vector` implements behaviour behind the abstract interface.

## 1. Inventory items registered

| Name | Level | Kind | Change | Notes |
|------|-------|------|--------|-------|
| `vector` | L0 | DataStructure | already present | gains real vector value + ops (FR-001) |
| `kd_tree` | L0 | DataStructure | already present | gains ANN descriptor + ops (FR-008/FR-043) |
| `hnsw` | L0 | DataStructure | already present | gains ANN descriptor + ops (FR-008/FR-041) |
| `scann` | L0 | DataStructure | already present | gains ANN descriptor + ops (FR-008/FR-043) |
| `vector_collection` | L2 | Abstraction | **new** | container of named vectors/points/indexes (FR-002) |
| `vector_search` | L3 | StorageModel | **new** | search storage model; `schema_required = true`, `snapshot_capable = true` |

Additional registered items (all additive, FR-007):

- **datatypes**: `float32`, `float16`, `uint8` (and packed as index representations, R32)
- **distance metrics**: `cosine`, `euclid`≡`l2`, `dot`≡`inner_product`, `manhattan`≡`l1` (+ score order, FR-030/FR-031)
- **quantization modes**: `scalar_int8`, `product`, `binary`, `packed`
- **payload-index kinds**: `keyword`, `integer`, `float`, `geo`, `datetime`, `fulltext_bm25`, `bool`, `uuid`, `null`, `facet`
- **query operations**: the FR-070–FR-075 set
- **optimizer knobs**: indexing/memmap/deleted thresholds, segment size/count, vacuum

## 2. Descriptor completeness and non-mutation

- Every registered item carries a complete `TypeDescriptor` (`003` FR-045): name, display name, level, kind, storage modes, operations, capabilities, canonical version, starter example.
- Registration MUST NOT alter any baseline descriptor or the baseline type count (`003` FR-046). Conformance proves the pre-existing descriptor set and baseline count are **byte-for-byte unchanged** after registration (FR-154 / SC-008).
- `hnsw`/`scann`/`kd_tree` are **first-class ANN primitives** with their own descriptors and operation sets, not opaque key-value maps (FR-008, `003` ANN naming clarification).

## 3. ValueDomain::Vector

Additive variant on `crates/types/src/schema.rs`:

```
ValueDomain::Vector {
    dims: u32,                 // 1..=65536
    metric: VectorMetric,      // cosine | euclid | l2 | dot | inner_product | manhattan | l1
    datatype: VectorDatatype,  // float32 | float16 | uint8
    cosine_preprocessing: bool // optional, idempotent, per named vector
}
```

- The variant is an **additive domain extension**; existing domains are not redefined (FR-003).
- Dimension is validated on every write and search; a mismatch is refused naming the constraint with nothing stored (`003` FR-043, FR-004).
- **Changing dimension or metric in place is refused** (`003` FR-017b); the refusal names the field and directs the requester to the `010` transform mechanism (FR-004). It is not on the widening lattice.
- `cosine` preprocessing is idempotent and stored vectors keep their declared `datatype` after preprocessing (FR-032).

## 4. Canonical representation (FR-005 / `003` FR-042)

Keep canonical v1 (`{"$d":…,"$type":"<type>/<kind>","$v":1}`, RFC 8785-style) and extend with per-type versions. New `$type` kinds:

| `$type` | Payload | Version |
|---------|---------|---------|
| `vector/dense` | `{ datatype, dims, elements[] }` | 1 |
| `vector/sparse` | `{ pairs: [[index,value], …] }` (sorted; duplicates summed) | 1 |
| `vector/multivector` | `{ tokens: [ { datatype, dims, elements[] }, … ] }` | 1 |
| `vector_collection/collection` | `{ vectors: [NamedVector], payload_schema?, payload_indexes[], config{} }` | 1 |
| `vector_search/result` | `{ results: [{id, score, payload?, vector?}], score_order, filter_strategy, index_used, shards_queried }` | 1 |
| `vector_search/knn_args` | the `knn`/`filtered_knn`/`nearest` args (see [vector-operations.md](vector-operations.md)) | 1 |

Rules:
- Exactly one self-describing, versioned representation per type (`003` FR-042).
- Earlier accepted versions are read on input; the current version is emitted on output (FR-005).
- The representation is protocol-neutral: dialects translate it, never define their own (FR-133 / `003` FR-017a).
- Full-precision values are canonical; quantization never replaces them (FR-052).

## 5. Capability descriptors (FR-006)

Each vector operation is published as an `OperationSpec` stating: `name`, `kind` (read/write/admin), `inputs`, `outputs`, `native`, `ordering` (`by_score` for nearest), `filtering` guarantees, `cost_class`. Capability queries are answered from the descriptor **without reading data**. `hnsw`/`scann`/`kd_tree` descriptors state their ANN parameters (FR-008).

## 6. Refusal (FR-010 / `003` FR-041)

An operation not in a vector type's operation set is refused **before touching data**, naming the type and the operation. The previous `TypeOp → NotSupported` catch-all is replaced by catalog-driven capability answers; unknown `TypeOp`s are refused the same way (see [vector-operations.md](vector-operations.md) §4).
