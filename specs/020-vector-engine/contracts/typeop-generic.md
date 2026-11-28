# Contract: Generic `TypeOp` Vector Surface

Normative for FR-130/FR-132/FR-133 and US5.3. Vectors are reachable from S3/WebDAV/Cassandra/ClickHouse by emitting a vector `TypeOp`; the op is dispatched to the engine and the result uses the type's canonical representation.

## 1. Emission path

```
S3 / WebDAV / Cassandra / ClickHouse handler
   -> protocol-core: build LogicalRequest::TypeOp { container, op }
   -> crates/query: catalog-driven capability dispatch (R21)
   -> crates/vector: execute op, return canonical $type payload
```

The dialect handler carries the op name and args; `protocol-core` maps them to the typed internal op ([vector-operations.md](vector-operations.md)) rather than a free-form string.

## 2. Ops

| `TypeOp` | Maps to | Result |
|----------|---------|--------|
| `knn` | `knn` | canonical `vector_search/result` |
| `filtered_knn` | `filtered_knn` | canonical result incl. `filter_strategy`/`index_used` |
| `nearest` | `nearest` | canonical result |
| `vector_upsert` / `vector_delete` / `vector_update` | lifecycle | per-op outcome |
| `vector_describe` | describe | canonical `vector_collection/collection` |

Args carry the canonical args payload (`vector_search/knn_args`); the result is the canonical result payload — no dialect-private encoding (FR-133 / `003` FR-017a).

## 3. Dispatch rule (FR-010)

`crates/query` answers from the type's registered operation set:

```
op in {vector_collection|vector_search}.operations  -> dispatch to engine
op NOT in set (or unknown TypeOp)                   -> NotSupportedByType { type, op }   (003 FR-041)
```

The old `TypeOp → NotSupported("type_op:{op}")` catch-all is removed; `ensure_*`/`drop` keep their existing behaviour.

## 4. Refusals

- A `TypeOp` naming an operation outside the vector type's set is refused naming the type and operation (edge case; FR-010).
- A dialect that cannot express a feature (e.g. a filter operator with no wire form in Cassandra CQL) is refused naming the dialect and the element (FR-132) — never executed as a different op.
- An unknown `TypeOp` is refused identically; it is never silently executed.

## 5. Consistency

A collection created via a `TypeOp` is visible/describable/searchable through the ES, Redis, and PostgreSQL dialects with consistent type name and config (FR-133 / SC-009).
