# Contract: ClickHouse MergeTree SQL Mapping

Normative for FR-072 and FR-074. The ClickHouse surface is a thin adapter in `crates/handler-clickhouse`; it lowers into the same operations and the same plan.

## 1. Table mapping

```sql
CREATE TABLE metrics (
  series  String,
  ts      DateTime64(3),
  value   Float64
) ENGINE = MergeTree()
PARTITION BY toYYYYMMDD(ts)
ORDER BY (series, ts)
TTL ts + INTERVAL 30 DAY DELETE;
```

| ClickHouse | Engine |
|------------|--------|
| `ENGINE = MergeTree()` | `timeseries` container with the `mergetree` layout |
| `PARTITION BY <time expr>` | time partition interval (R25); an unsupported expression is refused |
| `ORDER BY (series, ts)` | part ordering and sparse index; any other order is refused |
| `TTL … DELETE` | retention / per-series TTL |
| columns | the container's schema (ts + value fields) |

An insert whose series already carries the container's reserved rollup label is refused naming the reserved label with nothing stored (FR-118/SC-014).

## 2. Queries mapped

| Query | Engine op |
|-------|-----------|
| `SELECT … WHERE ts BETWEEN ? AND ?` | `range` with time pruning |
| `SELECT … WHERE series = ?` | `range` with a series matcher |
| `GROUP BY series, toStartOfInterval(ts, INTERVAL 1 MINUTE)` | `aggregate_window` |
| `date_trunc('hour', ts)` | `aggregate_window` with an aligned window |
| `count/sum/avg/min/max/quantile/stddevPop/stddevSamp` | the declared aggregate set |
| `ORDER BY ts` | `Ordering::ByTime` |
| `LIMIT n` | series/sample limit |

## 3. Refusals (FR-074)

`DialectUnsupported { dialect: "clickhouse", element }` for:

- `ReplacingMergeTree`/`SummingMergeTree`/`AggregatingMergeTree`/`CollapsingMergeTree` (only plain `MergeTree()` is mapped),
- `JOIN` across containers,
- window functions beyond the declared aggregate set,
- `ARRAY JOIN`, dictionaries, `FINAL` (the engine's dedup is the declared policy, not `FINAL`),
- `ALTER … UPDATE/DELETE` mutation syntax (use the admin tombstone path),
- `SAMPLE` and `PREWHERE` semantics that cannot be expressed.

A refusal names the dialect and the element; no clause is silently dropped.

## 4. Native vs HTTP

The same mapping serves `ProtocolId::ClickHouse` (native) and `ProtocolId::ClickHouseHttp`; both share the adapter. The existing `022`/ClickHouse behaviour for non-time-series containers is unchanged (FR-075).

## 5. Verification

`ts_protocols.rs` creates/queries the same container through ClickHouse SQL and through Prometheus, CQL and generic `TypeOp`; the sample sets and aggregate results must be identical on the Supported feature set (FR-116/SC-005). An out-of-range insert through ClickHouse is refused by the same write-bounds gate as every other surface (FR-120/SC-016).
