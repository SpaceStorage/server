# Contract: Prometheus Handler (remote write/read, query API, admin TSDB, routing)

Normative for FR-070, FR-117, FR-120 and FR-121. One own-port handler, one `timeseries` container per request, one engine.

## 1. Entrypoint

- Handler name `prometheus`; `ProtocolId::Prometheus` and `ProtocolFamily::Prometheus` (HTTP) are added additively.
- Complete-product only: `HANDLER_NAMES` gains the name; `DialectProfile::protocol_handlers()` is split so `HandlersComplete` keeps the current eight and `CompleteProduct` adds `prometheus`; `HandlerBuildSet` uses a `CP_ONLY_REQUIRED` list for `CompleteProduct` because `HC_REQUIRED` is shared with `HandlersComplete`. `FirstBinary` forbids it (FR-075/R22).
- Namespace is **credential-bound**: no namespace in the path, query string or a tenant header (FR-070/`002` FR-009/`014` FR-001).

## 2. Endpoints

| Method + path | Purpose |
|---------------|---------|
| `POST /api/v1/write` | remote write (`prompb.WriteRequest`, snappy block; version `0.1.0` or no version header) |
| `POST /api/v1/read` | remote read (`prompb.ReadRequest` → `ReadResponse`, snappy block; version `0.1.0` or no version header) |
| `GET|POST /api/v1/query` | instant query (`query`, `time`, `timeout`, `lookback?`) |
| `GET|POST /api/v1/query_range` | range query (`query`, `start`, `end`, `step`, `timeout`) |
| `GET|POST /api/v1/series` | series matching (`match[]`, `start`, `end`) |
| `GET|POST /api/v1/labels` | label names (`match[]`, `start`, `end`) |
| `GET /api/v1/label/<name>/values` | label values (`match[]`, `start`, `end`) |
| `GET /api/v1/metadata` | metric metadata (name/type/help/unit when known) |
| `POST /api/v1/admin/tsdb/delete_series` | deletion by `match[]` + optional `start`/`end` |
| `PUT|POST /api/v1/admin/tsdb/clean_tombstones` | reclaim deleted data, report volume |
| `POST /api/v1/admin/tsdb/snapshot` | consistent container snapshot artifact |

`/federate`, alerting/recording rules, Alertmanager, Pushgateway, remote-write 2.0 and OTLP are **refused** naming the capability (FR-112).

## 3. Wire compatibility and versions

- Remote write/read use the Prometheus `prompb` protobuf (implemented in-house) and **snappy block** compression.
- Accepted wire versions: **`0.1.0` and an absent header**, for both `X-Prometheus-Remote-Write-Version` and `X-Prometheus-Remote-Read-Version` — the token stock Prometheus actually sends, so unmodified Prometheus works. A request declaring `2.0.0` (remote-write v2, a different message) or carrying an OTLP payload is refused as `UnsupportedWireVersion { protocol: "prometheus", version }`.
- Request/response content types are the Prometheus ones; a Graphite/OpenMetrics exposition scrape is out of scope (this is a storage API, not an exposition endpoint).
- Response JSON follows the Prometheus API envelope (`status`, `data`, `errorType`, `error`), so unmodified Grafana datasources work (FR-070/SC-009).

## 4. Container routing (FR-117)

Configuration:

```text
protocols {
  prometheus {
    routing {
      default_container = "metrics"
      rule "app" { container = "app_metrics" selector = `{job="app"}` }
      rule "infra" { container = "infra_metrics" selector = `{job=~"node|kubelet"}` }
    }
  }
}
```

- Rules are namespace-scoped, evaluated in declaration order, **first match wins**; otherwise the declared default.
- Remote write is evaluated **per series**; a `WriteRequest` whose series resolve to different containers is refused `AmbiguousRoute { namespace, series }` because one request maps to one container.
- Remote read / query API requests are evaluated against the request's `match[]`; no match and no default is `RouteNotFound { namespace }`.
- Two rules with the same canonical selector but different containers, or any pair whose order is not deterministic, are refused at declaration naming both rules.
- The effective rule set and the container that served a request are inspectable through the entrypoint/container description and `spacestorage_timeseries_routing_rules` (FR-117/SC-013).

## 5. Write bounds (FR-120)

Every remote-write sample passes the single write-bounds gate before WAL/MemTable: past bound = oldest retained partition, else `now - retention` when the container has no parts yet (fresh or memory mode); future bound = `now + max_future_skew` (default `10m`). A violation refuses the request with `TimestampOutOfRange { ts, oldest, newest }` and stores nothing. The same gate refuses an incoming series carrying the container's reserved rollup label as `ReservedLabel { label }` with nothing stored (FR-118/SC-014). The same gate is used by CQL, ClickHouse and generic `TypeOp`.

## 6. Admin TSDB (FR-121)

- All three endpoints require the container admin right via `014`; missing right → `AdminRightMissing { operation, right }`.
- `delete_series` resolves `match[]` to series and applies the `013` tombstone; samples `ts <= through` are hidden on **every** surface, later samples survive.
- `clean_tombstones` reclaims affected data and returns the reclaimed volume; it is WAL-recorded.
- `snapshot` writes the container artifact of [storage-layout.md](storage-layout.md) §10, verified by engine read-back. It is documented as narrower than a Prometheus TSDB snapshot directory and is not a shippable remote block; the capability table says so.
- All three are WAL-recorded (FR-081) and observable as distinct operations (FR-101).

## 7. Errors

Prometheus-shaped JSON errors with a stable `errorType` (`bad_data`, `timeout`, `internal`, `unavailable`, `not_found`) plus the named engine reason. A refusal never returns `200` with an empty success payload; a partially satisfied remote-read response is not sent.
