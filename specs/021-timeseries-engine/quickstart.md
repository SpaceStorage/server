# Quickstart: Time Series Engine (021)

A validation/run guide that proves the engine works end to end. This is **not** implementation guidance — details live in [plan.md](plan.md), [data-model.md](data-model.md), and [contracts/](contracts/README.md). Every step maps to a success criterion.

## Prerequisites

- Build the complete-product profile (the engine and Prometheus handler are **not** in the first binary):
  `cargo build -p spacestorage` (`spacestorage-compat`/`spacestorage-node` already depend on
  `complete-product`; there is no `--features complete-product` flag on the daemon package).
- Start a node with the `prometheus` entrypoint on its own port, plus the Cassandra, ClickHouse and generic-`TypeOp` surfaces.
- One namespace (`acme`) bound to a principal (`014`); the Prometheus session is credential-bound to it.
- The conformance harness available: `cargo test -p spacestorage-conformance --features complete-product`.

## 1. Create a container, append, and range-query (US1 / SC-001, SC-016)

A time-series container is provisioned through the `003` container catalog, not
through a `CREATE timeseries` DDL statement. Register namespace `acme` /
container `app_metrics` with the schema `(ts timestamp, host utf8, value float64)`
and a `TimeSeriesOptions` carrying `layout = MergeTree`,
`partition_interval = 1d`, `retention = 30d`, `hybrid_window = 7d`,
`encoding value = gorilla`, `compression = zstd(3)` (the defaults are exactly
those values; the conformance fixture is
`crates/conformance/tests/support/ts_live.rs::timeseries_schema()` plus
`TsEngineLab::config`). The CQL/ClickHouse surfaces then expose the container as
a table (§5).

- Append a fixture of `(series, ts, value)`; run `range` over a window → exactly the ingested samples, ordered by time.
- Query with `{__name__="cpu", host=~"web-.*"}` → only matching series; `index_used=true`.
- Query a label with no index → correct results, `index_used=false`.
- Append at `now - 31d` → **refused** `TimestampOutOfRange`, nothing stored (SC-016).
- Append at `now + 20m` → **refused** the same way; append at `now + 5m` → accepted.
- Append an out-of-order sample inside the window → accepted; outside the window with policy `reject` → named refusal.
- Restart the node after acknowledged appends → every acknowledged sample returns (SC-003).

## 2. Prometheus surface (US2 / SC-009, SC-002, SC-008)

- Remote-write a real Prometheus `prompb.WriteRequest` (snappy) → acknowledged per `013`.
- Remote-read the same series back → identical labels/samples.
- `GET /api/v1/query?query=rate(cpu[5m])&time=…` and `query_range` → results match the reference evaluation.
- `GET /api/v1/series`, `/labels`, `/label/host/values`, `/metadata` → the expected sets.
- Point an unmodified Grafana Prometheus datasource at the port → dashboards render with no client change.
- Probe an unimplemented construct → `UnimplementedConstruct { dialect: "prometheus", construct }` (SC-008).
- Declare remote-write 2.0 → `UnsupportedWireVersion`, nothing ingested.

## 3. Routing, staleness, and write bounds (FR-117–FR-120 / SC-013, SC-015, SC-016)

```text
protocols {
  prometheus {
    routing {
      default_container "app_metrics";
      rule "infra" { container "infra_metrics"; selector "{job=~\"node|kubelet\"}"; }
    }
  }
}
```
- A series `{job="node"}` lands in `infra_metrics`; a series `{job="app"}` falls to the default.
- A write whose series resolve to different containers → `AmbiguousRoute`; no silent split.
- Remove the default and send an unmatched series → `RouteNotFound { namespace }`.
- Inspect the effective rules and the serving container (description + `spacestorage_timeseries_routing_rules`).
- Append the stale NaN, then query at a later instant → the series stops contributing; a range query never returns the marker; an aggregate never counts it.
- Confirm the default lookback is `5m` and that `lookback`/`002` option precedence changes it.
- Send samples older than the horizon and beyond `now + 10m` through Prometheus, CQL, ClickHouse and `TypeOp` → all four refuse naming the range (SC-016).

## 4. Rollups, dedup, out-of-order, TTL (US3 / SC-014)

- Declare a rollup job
  ```text
  jobs {
    enabled on;
    rollup "five_minute" {
      container "app_metrics";
      selector "{job=\"app\"}";
      interval "5m";
      functions "sum,min";
      resolution "5m";
    }
  }
  ```
- Run the scheduled job over closed windows → rollup series carry `resolution="5m"`; raw series untouched.
- Invoke `downsample` for one window → identical result, idempotent on re-run.
- Assert zero collisions on `(series, ts)` between raw and rollup series.
- Write the same `(series, ts)` twice with `last_write_wins` / `first_write_wins` / `reject_newer` → the declared winner, and a named refusal for `reject_newer`.
- Apply `retention_apply` for `now - 30d` → whole partitions dropped, surviving data intact, `rewritten_surviving_bytes == 0` (SC-004).
- Apply a per-series TTL and confirm expiry stops returning rows while time retention stays partition-granular.

## 5. CQL and ClickHouse (US4/US5 / SC-005)

```sql
-- Cassandra CQL
CREATE TABLE acme.app_metrics (series text, ts timestamp, value double,
  PRIMARY KEY ((series), ts)) WITH CLUSTERING ORDER BY (ts ASC);
INSERT INTO acme.app_metrics (series, ts, value) VALUES ('{"__name__":"cpu","host":"web-1"}', …, 0.5) USING TTL 3600;
SELECT * FROM acme.app_metrics WHERE series = '{"__name__":"cpu","host":"web-1"}' AND ts >= … AND ts < …;
```
```sql
-- ClickHouse MergeTree
CREATE TABLE app_metrics (series String, ts DateTime64(3), value Float64)
  ENGINE = MergeTree() PARTITION BY toYYYYMMDD(ts) ORDER BY (series, ts);
SELECT series, avg(value) FROM app_metrics WHERE ts BETWEEN … AND …
  GROUP BY series, toStartOfInterval(ts, INTERVAL 1 MINUTE);
```
- Both surfaces return the same samples as Prometheus and `TypeOp` for the same query (SC-005).
- `USING TTL` maps to the per-row TTL; consistency levels map to `004`/`012`.
- A `ReplacingMergeTree` or a cross-container `JOIN` → named `DialectUnsupported` refusal.

## 6. Native histograms and exemplars (US7)

- Remote-write a `prompb.Histogram` → store and read it back; `histogram_quantile`/`histogram_count`/`histogram_sum` compute over it.
- Attach an exemplar → readable through the query API and `range`; never aggregated.
- A histogram on a non-histogram field → refused naming the field.

## 7. Admin TSDB lifecycle (FR-121 / SC-017)

- Without the container admin right → `AdminRightMissing` naming operation + right.
- `POST /api/v1/admin/tsdb/delete_series` with `match[]` and a time range → samples `ts <= through` hidden on every surface; later samples survive.
- `PUT /api/v1/admin/tsdb/clean_tombstones` → reclaimed volume reported and observable.
- `POST /api/v1/admin/tsdb/snapshot` → artifact written; open it with the engine and read every series/sample back; zero partially merged parts.
- Confirm the artifact is documented as a container artifact, not a Prometheus TSDB directory and not a remote block.

## 8. Distribution (US6 / SC-011)

- Declare partitions/sharding/replication through the L1 capability layer.
- A `range` spanning several partitions/shards fans out and merges into the correct time-ordered result.
- Replica anti-affinity by label places partition replicas per the declaration.
- Read consistency `all` with one replica down → the read fails per the declared consistency.
- The multi-node gate uses the existing in-process/live-TCP harness; no sample loss, queries keep answering.

## 9. Observability and the capability table (US8 / SC-010, SC-012)

- Run an append/query/compaction workload and scrape:
  ```
  db_ts_series db_ts_parts db_ts_memtable_size_bytes db_ts_wal_size_bytes
  db_ts_compaction_total db_ts_compaction_duration_seconds
  db_ts_label_index_size_bytes db_ts_retention_dropped_partitions_total
  db_ts_retention_dropped_bytes_total db_ts_ingest_samples_total
  db_ts_ingest_duration_seconds db_ts_queries_total db_ts_query_duration_seconds
  ```
  All MUST be present with the `008` label set; no declared-but-silent series (SC-010).
- Access/duration counters are labelled with type name, namespace and container, including the admin operations.
- The published table (`artifacts/timeseries-capability-table.{md,json}`) matches the tests (SC-012).

## 10. Out-of-scope probes and extension isolation (SC-006, SC-007)

- Probe every Out-of-scope row (rule evaluation, Alertmanager, Pushgateway, `/federate`, remote-write 2.0/OTLP, Thanos/remote block, byte-identical TSDB snapshot, tracing/logging, forecasting/ML, parallel hierarchy, dialect-private schema) → each returns an explicit refusal; zero silent successes.
- Register the time-series additions and assert the pre-existing descriptor set and the baseline type count are byte-for-byte unchanged.

## Full-gate run

```bash
cargo test -p spacestorage-conformance --features complete-product
```

Green on every `ts_*` module plus the untouched `017`/`019`/`020`/first-binary suites is the merge gate. Regenerate the capability artifacts with:

```bash
SPACESTORAGE_REGEN_ARTIFACTS=1 cargo test -p spacestorage-conformance \
  --features complete-product --test ts_matrix_audit \
  capability_table_artifacts_match_the_generator
```

The mandatory time-series cases run **live** against the real in-process engine (bounded blocking pool) — never mock-only (FR-110).
