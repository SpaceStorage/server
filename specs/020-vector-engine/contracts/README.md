# Contracts: Vector Engine (020)

Interface contracts for the complete-product vector engine. Each file is normative for implementation and conformance; where a file disagrees with `spec.md`, `spec.md` wins.

| Contract | Covers |
|----------|--------|
| [type-registration.md](type-registration.md) | `003` extension path, `vector_collection`/`vector_search` descriptors, `hnsw`/`scann`/`kd_tree` ops, `ValueDomain::Vector`, canonical vector payloads (FR-001–FR-010) |
| [vector-operations.md](vector-operations.md) | Internal `knn` / `filtered_knn` / `nearest` op args + result, capability descriptors, catalog-driven dispatch (FR-006, FR-010, FR-080–FR-083, R21) |
| [queries.md](queries.md) | The Query API operations and their result shapes/orderings (FR-070–FR-076) |
| [filter-model.md](filter-model.md) | Payload-index kinds and the full filter predicate model (FR-060–FR-065) |
| [elasticsearch-knn.md](elasticsearch-knn.md) | Elasticsearch `_knn_search` and `_search {"knn":…}` surface (FR-130, US5.1) |
| [redis-ss.md](redis-ss.md) | Redis `SS.*` vector family (FR-130, US5.2) |
| [postgresql-pgvector.md](postgresql-pgvector.md) | Native pgvector-style PostgreSQL surface (FR-131, US5.6) |
| [typeop-generic.md](typeop-generic.md) | Generic `TypeOp` from S3/WebDAV/Cassandra/ClickHouse (FR-130, US5.3) |
| [capability-table.md](capability-table.md) | Two-status capability table + generated artifact (FR-011, FR-150–FR-153, SC-010) |
| [observability.md](observability.md) | `db_hnsw_*` emission, labels, recall/quality gate (FR-140–FR-142) |
| [config-directives.md](config-directives.md) | Per-collection config groups, strict mode, optimizers, WAL, sparse, quantization (FR-090–FR-094) |
| [distribution-snapshots.md](distribution-snapshots.md) | Sharding/replication/read-consistency/transfer/resharding + collection/full-storage snapshots (FR-093, FR-110–FR-113) |
| [conformance.md](conformance.md) | The vector conformance suite contract — the merge gate (FR-150–FR-155) |

## How the surfaces compose

```
             wire dialects (per port)                         internal
  ES _knn_search / _search{"knn"}  ─┐
  Redis SS.*                       ─┤   translate to        ┌─ catalog-driven capability
  pgvector-style PostgreSQL        ─┼─▶ LogicalRequest  ──▶ │  dispatch (crates/query)
  generic TypeOp (S3/WebDAV/…)     ─┘   (vector ops)        └─▶ crates/vector engine
                                                                    │  same collection/points
                                                                    ▼
                                                   003 abstract datatype interface
                                                   (single canonical representation)
```

- No dialect owns a schema; every dialect translates the canonical value and calls the abstract interface.
- A dialect that cannot express a feature refuses with a **named error identifying the dialect and the unsupported element** (FR-132) — no silent downgrade.
- A collection created through one dialect is visible/describable/searchable through the others with consistent type name and config (FR-133).
- First-binary and the `017` Redis dialect MUST NOT regress (FR-134).
