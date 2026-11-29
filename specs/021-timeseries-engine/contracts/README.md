# Contracts: Time Series Engine (021)

Interface contracts for the complete-product time-series engine. Each file is normative for implementation and conformance; where a file disagrees with `spec.md`, `spec.md` wins.

| Contract | Covers |
|----------|--------|
| [type-registration.md](type-registration.md) | `003` extension path, `timeseries`/`timeseries_segment`/`mergetree` descriptors, `L3Model::TimeSeries`, canonical payloads (FR-001–FR-007, FR-114) |
| [timeseries-operations.md](timeseries-operations.md) | `append` / `range` / `aggregate_window` / `downsample` / `retention_apply` / `last` args + results, capability descriptors, catalog-driven dispatch (FR-004–FR-006, FR-060–FR-065) |
| [storage-layout.md](storage-layout.md) | part/block/WAL/tombstone formats, merge policy, dedup, retention, rollups, snapshot artifact (FR-030–FR-036, FR-050–FR-054, FR-118, FR-121, R3–R6, R13, R15, R16) |
| [promql-lowering.md](promql-lowering.md) | PromQL/MetricsQL → `005` planner lowering, accepted matrix, staleness, refusals (FR-061–FR-064, FR-119) |
| [prometheus-http.md](prometheus-http.md) | remote write/read, query API, admin TSDB, routing rules, version negotiation (FR-070, FR-117, FR-120, FR-121) |
| [cql-mapping.md](cql-mapping.md) | Cassandra CQL mapping contract (FR-071, FR-074) |
| [clickhouse-mapping.md](clickhouse-mapping.md) | ClickHouse MergeTree SQL mapping contract (FR-072, FR-074) |
| [capability-table.md](capability-table.md) | Three-status capability table + generated artifacts (FR-007, FR-113) |
| [conformance.md](conformance.md) | The time-series conformance suite contract — the merge gate (FR-110–FR-116) |

## How the surfaces compose

```text
            wire dialects (per port)                       internal
  Prometheus remote write/read + HTTP API  ─┐
  Cassandra CQL                            ─┤   translate to     ┌─ catalog-driven capability
  ClickHouse MergeTree SQL                 ─┼─▶ LogicalRequest ──▶│  dispatch (crates/query)
  generic TypeOp (S3/WebDAV/…)             ─┘   (time-series ops) └─▶ crates/timeseries engine
                                                                        │  same container/samples
                                                                        ▼
                                                          003 abstract datatype interface
                                                          (single canonical representation)
```

- No dialect owns a schema or an execution engine; every dialect translates the canonical value and calls the abstract interface (FR-064/FR-074).
- `crates/query` answers from a type's registered operation set where one exists (time-series included); the `TypeOp → NotSupported` fallback remains for types without a registered op set (`017` Redis, Elasticsearch, PostgreSQL) and stays asserted by the regression fence.
- A dialect that cannot express a construct refuses with a **named error identifying the dialect and the element** — no silent downgrade or substitution (FR-063/FR-074).
- A container created through one dialect is visible, describable and queryable through the others with the same type, schema and rollup series (FR-116/FR-118).
- Rollups are ordinary samples with a declared `resolution` label in the same container, so every dialect sees them with no special code (FR-118).
- The Prometheus handler is a complete-product entrypoint on its own port; first binary and `017`/`019`/`020` MUST NOT regress (FR-075).
