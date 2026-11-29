# Contract: Time-Series Operations (`append`, `range`, `aggregate_window`, `downsample`, `retention_apply`, `last`)

Normative for FR-004–FR-006, FR-060–FR-065, FR-120. These are the ops every dialect translates to and the planner dispatches. Capability descriptors make them discoverable from metadata without reading data.

## 1. Operations

| Op | Kind | Ordering | Purpose |
|----|------|----------|---------|
| `append` | write | None | write one or more series' samples; dedup + out-of-order + write bounds applied |
| `range` | read | ByTime | samples for a selector over `[from, to)` with matcher pruning |
| `aggregate_window` | read | ByTime | per-window aggregate over a selector (declared `fn` set in §2, including parameterised `topk`/`bottomk`/`count_values` and `last`) |
| `downsample` | `Write` | ByTime | materialize one rollup window on demand under the `resolution` label |
| `retention_apply` | admin | None | drop whole time partitions (pure time retention) and/or expire per-series TTL |
| `last` | read | ByTime | newest non-stale sample per series at `at` within `lookback` (instant selector) |

`timeseries_segment` additionally exposes `compact` (an admin merge of the segment's parts). `timeseries` exposes the same physical merge through the background job, not as a client op.

## 2. Args

### `append` (`$type: timeseries/append_args`)

| Field | Type | Required | Notes |
|-------|------|----------|-------|
| `series[]` | `{ labels, samples[] }` | yes | at least one series; labels include `__name__` |
| `labels` | `{name: value}` | yes | validated by Prometheus name rules (FR-025) |
| `samples[]` | `{ ts, value, kind? }` | yes | ts is UTC ms; kind defaults to the schema field domain |
| `dedup` | `last_write_wins \| first_write_wins \| reject_newer` | no | defaults to the container option (FR-052) |
| `exemplars[]` | `{ labels, ts, value, trace_id? }` | no | only when exemplars are enabled |

Rules: every sample passes the **write-bounds gate first** (R14) — past bound = oldest retained partition, else `now - retention` when the container has no parts yet (fresh or memory mode); future bound = `now + max_future_skew` (default `10m`); a violation is `TimestampOutOfRange { ts, oldest, newest }` with nothing stored. The same single choke point refuses an incoming series carrying the container's reserved rollup label name (`resolution_label`, default `resolution`) as `ReservedLabel { label }` with nothing stored on every write surface (FR-118/SC-014). Then the out-of-order gate (inside the horizon only); a violation is `RejectedOutOfOrder` (policy `reject`) with nothing stored. The durable ack returns the WAL LSN, which is the write ordinal.

### `range` (`$type: timeseries/range_args`)

| Field | Type | Required | Notes |
|-------|------|----------|-------|
| `matchers[]` | `{name, op, value}` | yes | `= != =~ !~`, anchored regex (FR-024) |
| `from` / `to` | timestamp | yes | `[from, to)`; `to < from` refused |
| `resolution` | string | no | selects a rollup level via the `resolution` label |
| `limit` | u32 | no | series limit |
| `timeout` | duration | yes | per FR-065 |
| `quorum` | level | no | `004`/`012` knob |

Result (`$type: timeseries/range_result`): `{ series: [{ labels, samples: [{ ts, value }] }], index_used: bool, shards_queried? }`. Stale markers never appear (FR-119). A matcher resolved by the index reports `index_used = true`; a fallback scan reports `false` (FR-032).

### `aggregate_window` (`$type: timeseries/aggregate_args`)

| Field | Type | Required | Notes |
|-------|------|----------|-------|
| `matchers[]` | as `range` | yes | |
| `from` / `to` | timestamp | yes | |
| `window` | duration | yes | e.g. `1m`, `5m`, `1h`; must divide or align to the partition grid (R25) |
| `fn` | `avg \| sum \| min \| max \| count \| stddev \| stdvar \| quantile \| topk \| bottomk \| count_values \| group \| last`, plus the additive `median \| any \| limitk \| sum2 \| geomean \| zscore` | yes | declared set (FR-061/FR-062); every aggregation name maps 1:1 to a `query::AggFn` variant. The six additive names are accepted only when the additive layer is enabled and advertised |
| `quantile` | f64 | when `fn=quantile` | `0..=1`, else refused |
| `k` | u32 | when `fn ∈ {topk, bottomk, limitk}` | selection arity (how many input series enter the aggregate), `≥ 1` |
| `limit` | u32 | no | output-series cap applied after aggregation, distinct from `k`; must not silently drop a group (an over-cap result is refused) |
| `label` | string | when `fn=count_values` | the label that receives the counted value, validated by Prometheus label-name rules |
| `group_by` | `[label]` | no | aggregation grouping |
| `resolution` | string | no | rollup level |

Result: one sample per `(group, window start)`; a window with no samples produces no output (not a zero). Stale markers never contribute (FR-119). Values match the reference evaluation bit-for-bit for the declared functions (FR-111/SC-002). The args record maps onto the executor's `Aggregate { func: AggFn }` without changing that struct's shape: `k`/`label`/`quantile` are carried by the matching `AggFn` variant, and `limit` is applied by the executor after the aggregate.

### `downsample` (`$type: timeseries/downsample_args`)

| Field | Type | Required | Notes |
|-------|------|----------|-------|
| `matchers[]` | as `range` | yes | raw series to summarize |
| `from` / `to` | timestamp | yes | exactly one window or a closed range |
| `interval` | duration | yes | rollup window |
| `fns[]` | aggregate set | yes | one output series per function |
| `resolution` | string | yes | label value; must equal the declared rule's value when a rule exists; the raw input must not already carry the reserved label (refused) |

Result: the materialized rollup samples (`resolution` label present) and the WAL LSN. Idempotent at `(series, ts, resolution)`.

### `retention_apply` (`$type: timeseries/retention_args`)

| Field | Type | Required | Notes |
|-------|------|----------|-------|
| `before` | timestamp | no | drop partitions whose `end <= before` (default: `now - retention`) |
| `partitions[]` | `epoch:<n>` | no | explicit whole-partition drop |
| `expire_ttl` | bool | no (true) | also expire per-series TTL inside surviving partitions |

Result: `{ dropped_partitions: [id], dropped_bytes: u64, surviving_series: u64, rewritten_surviving_bytes: 0 }`. For pure time retention `rewritten_surviving_bytes` MUST be `0` (FR-031/SC-004); a non-zero value is a conformance failure.

### `last` (`$type: timeseries/last_args`)

| Field | Type | Required | Notes |
|-------|------|----------|-------|
| `matchers[]` | as `range` | yes | |
| `at` | timestamp | no (now) | evaluation instant |
| `lookback` | duration | no (`5m`) | per `002` FR-025 precedence (FR-119) |
| `resolution` | string | no | rollup level |

Result: one `{labels, ts, value}` per series whose newest non-stale sample is in `[at - lookback, at]`; a series whose newest sample is a stale marker produces no entry (FR-119).

## 3. Capability descriptors and dispatch

Each op is an `OperationSpec` (`003` R18) answered from the descriptor **without reading data** (FR-005). In `crates/query` the `TypeOp → NotSupported` catch-all is replaced by catalog-driven capability answers **for types with a registered op set**; the fallback stays for types without one (`017` Redis, Elasticsearch, PostgreSQL) and must remain asserted by the regression fence:

```text
op in container type's registered operation set
    -> TimeseriesCapability::dispatch(namespace, container, type, op, args)
op NOT in set (or unknown TypeOp)
    -> ExecError::NotSupportedByType { ty, op }        (003 FR-041 / FR-006)
```

The planner exposes `ordering`/`filtering`/`native`/`cost_class` so it can choose an index-backed `range` and a partition-pruned `aggregate_window`. `Ordering::ByTime` is the additive variant beside `ByScore`.

## 4. Error taxonomy (the op subset)

| Error | Trigger |
|-------|---------|
| `TimestampOutOfRange { ts, oldest, newest }` | past/future write bound (FR-120) |
| `RejectedOutOfOrder { ts, window }` | OOO policy `reject` (FR-053) |
| `DuplicateSample { series, ts }` | dedup rule `reject_newer` (FR-052) |
| `InvalidMatcher { matcher }` | empty matcher or invalid regex (FR-024) |
| `UnsupportedWindow { window }` | window does not align and is not accepted (R25) |
| `RollupResolutionConflict { field }` | `resolution_label` name collides with a schema field/label at definition time (FR-118) |
| `ReservedLabel { label }` | an incoming series carries the container's reserved rollup label on any write surface (FR-118/SC-014) |
| `NotSupportedByType { ty, op }` | op not registered / unknown `TypeOp` (FR-006) |
| `EncodingNotApplicable { encoding, data_kind, applicable }` | encoding does not cover the kind (`003` codecs) |

No refusal returns a success or a partial result.
