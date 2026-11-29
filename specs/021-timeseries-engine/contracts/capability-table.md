# Contract: Time-Series Capability Table

Normative for FR-007, FR-113 and SC-012. This feature **owns** the time-series capability table and the published capability artifact.

## 1. Statuses (three)

| Status | Meaning |
|--------|---------|
| **Supported** | MUST work in v1 as a compatibility promise; dedicated conformance coverage; appears in the published table. |
| **Mapped** | Protocol-surface status: the dialect maps onto the same engine and container; the mapping contract is owned here; the dialect refuses a construct it cannot express naming dialect + element. |
| **Out-of-scope-for-now** | MUST be refused with an explicit not-supported/not-implemented answer naming the capability; conformance probes it; MAY be promoted later. |

`Mapped` is not a weaker `Supported`: a Supported row is a capability promise, a Mapped row is a dialect translation promise. There is no Preview tier.

## 2. Rows (from `spec.md`)

**Supported**: series identity; ms timestamp; f64 + typed value fields; native histograms; container shape (`l3-timeseries.def`); `partition_clustering`; matchers `= != =~ !~`; write bounds; all six encodings; `none/snappy/zstd/lz4` with level; per-block encoding; MemTable; durable WAL; immutable parts; time partitioning + partition drop; merge/compaction; label inverted index; column-oriented blocks; hybrid `Recent`; per-series TTL; forward-compatible codec change; dedup; out-of-order; downsampling/rollups; scheduled + on-demand downsample; `append/range/aggregate_window/downsample/retention_apply/last`; PromQL baseline; rollups and aggregations; `@`/`offset`/subqueries/vector matching; histogram helpers; staleness/lookback; MetricsQL-class layer; named refusal of unimplemented constructs; Prometheus remote write/read; query API; routing; admin TSDB; version negotiation; histograms/exemplars over prompb; generic `TypeOp`; one engine/container; dialect refusal; `db_ts_*` metrics.

**Mapped**: Cassandra CQL; ClickHouse MergeTree SQL. Their constructs are Supported only to the extent listed in [cql-mapping.md](cql-mapping.md) / [clickhouse-mapping.md](clickhouse-mapping.md); the dialect refuses the rest.

**Out-of-scope-for-now**: Prometheus rule evaluation / Alertmanager; Pushgateway; `/federate`; remote-write 2.0 / OTLP; Thanos / remote block; byte-identical Prometheus TSDB snapshot directory; tracing/logging stores; forecasting/ML and anomaly detection; a parallel time-series hierarchy or second engine; a dialect-private schema/engine.

## 3. Artifact

- Produced at implement: `specs/021-timeseries-engine/artifacts/timeseries-capability-table.md` (human) and `.json` (machine).
- Generated from the spec table **plus** conformance results: every Supported/Mapped row links its test module/case; every Out-of-scope row links its probe.
- The table MUST match implementation and test status at release tag (SC-012); a mismatch is a defect.

## 4. Rules

- A descriptor/catalog entry that overstates a capability, encoding, codec, data kind or operation fails conformance (FR-113 / `003` FR-049).
- Silent success for any Out-of-scope row is a conformance failure (FR-112 / SC-006).
- Adding a capability means adding a Supported row with coverage; removing one means demoting to Out-of-scope with a probe — never a silent drop.
- Honest limitations stay in `notes`: `zstd` through `structured-zstd` does not promise libzstd ratio parity; the admin snapshot is a container artifact, not a Prometheus TSDB directory.
