# Contract: PromQL / MetricsQL Lowering into `005`

Normative for FR-061–FR-064 and FR-119. The engine owns the language front end; it never executes a protocol-private query path. Every accepted construct lowers to a `LogicalRequest` and the shared planner/executor.

## 1. Pipeline

```text
PromQL text -> lexer -> parser -> AST -> lower -> LogicalRequest::TimeSeriesQuery { container, op, args }
                                                    -> crates/query planner (partition pruning + index pruning)
                                                    -> crates/timeseries kernels (range / aggregate_window / last / downsample)
```

- `EngineKind::TsRange` and `EngineKind::TsAggregate` are the planner kinds; `Ordering::ByTime` is the ordering guarantee.
- `LogicalRequest::TimeSeriesQuery` is additive; the existing `TypeOp` path still serves generic dialects.
- The planner prunes partitions from `from`/`to` and prunes series from the label index before any block is decoded.

## 2. Accepted baseline matrix (Supported)

| Group | Constructs |
|-------|-----------|
| Selectors | instant selector, range selector, matchers `= != =~ !~`, `__name__`, empty matcher `{}` refused |
| Range vectors | `metric[5m]`, subquery `expr[5m:1m]` |
| Modifiers | `@ <ts>`, `@ start()` / `@ end()`, `offset <dur>`, negative offset |
| Rollups | `rate`, `increase`, `irate`, `delta`, `idelta`, `deriv`, `predict_linear`, `*_over_time` (avg, sum, min, max, count, quantile, last, stddev, stdvar, first, present, absent) |
| Aggregations | `sum`, `avg`, `min`, `max`, `count`, `stddev`, `stdvar`, `topk`, `bottomk`, `quantile`, `count_values`, `group`, with `by`/`without` |
| Binary ops | arithmetic, comparison (with `bool`), set ops `and`/`or`/`unless`, vector matching (`on`, `ignoring`, `group_left`, `group_right`) |
| Histograms | `histogram_quantile`, `histogram_count`, `histogram_sum`, `histogram_avg`, `histogram_fraction` over native histogram values |
| Staleness | stale markers + default `5m` lookback (FR-119) |
| Literals | scalar/string literals and scalar-vector arithmetic |

## 3. MetricsQL-class additive layer

Registered as additive items with their own canonical versions (FR-062): extended rollups and window functions (for example `range_avg`, `range_stddev`, `rollup`, `running_sum`, `median_over_time`) and the additive aggregations `median`, `any`, `limitk`, `sum2`, `geomean`, `zscore`, as declared in the published capability table. An item is Supported only when it has conformance coverage; otherwise it is not advertised.

## 4. Lowering rules

| AST | Lowers to |
|-----|-----------|
| instant selector `m{…}` | `last { matchers, at, lookback }` |
| range selector `m{…}[w]` | `range { matchers, from, to }` |
| `rate`/`increase`/`irate`/`delta`/`idelta`/`deriv` | native kernel over `range`, grouped by series |
| `*_over_time` | native kernel over `range`, per series window |
| aggregation `sum by (l)` | executor `Aggregate { func: AggFn }` over the lowered child, or `aggregate_window` when windowed |
| aggregation `topk(5, …)` / `bottomk` / `limitk` | `AggFn::TopK { k }` / `BottomK { k }` / `LimitK { k }`; `k` is selection arity |
| `count_values("label", …)` | `AggFn::CountValues { label }` |
| `quantile(0.9, …)` | `AggFn::Quantile { q }`, `q ∈ 0..=1` |
| `stddev` / `stdvar` / `group` | `AggFn::Stddev` / `Stdvar` / `Group` |
| additive aggregation (`median`, `any`, `sum2`, `geomean`, `zscore`) | its `AggFn` variant, additive layer only |
| subquery | nested `range` plan with the subquery step |
| `@` / `offset` | rewritten `from`/`to`/`at` bounds before planning |
| histogram helpers | native histogram kernel over the lowered child |
| MetricsQL additive item | its registered kernel; otherwise refused |

Aggregation representation (F3): the fence's 18 aggregations are all expressible by `query::AggFn` — the five existing variants (`Count`, `Sum`, `Min`, `Max`, `Avg`) keep their meaning, and the enum gains `TopK { k }`, `BottomK { k }`, `CountValues { label }`, `Group`, `Stddev`, `Stdvar`, `Quantile { q }`, `Median`, `Any`, `LimitK { k }`, `Sum2`, `Geomean`, `ZScore`. `Aggregate { func: AggFn }` keeps its shape (parameters live inside the variants). The canonical `timeseries/aggregate_args` carries `fn` plus optional `k`, `limit`, `label`, `quantile`, mapping 1:1 onto the variant. This is an additive extension of the `005` seam; no existing variant changes meaning, and the six MetricsQL-class variants are reachable only through the additive layer.

No construct is approximated. If a construct has no lowering, the query is refused (§6) rather than silently substituted.

## 5. Staleness and lookback

- Instant evaluation at `t` uses the newest non-stale sample in `[t - lookback, t]`; default lookback `5m`, overridable through the `002` FR-025 precedence.
- A stale marker ends the series' contribution from its timestamp until a fresh sample arrives.
- Range results and every aggregate/rollup skip marker samples; a marker is never returned as a value (FR-119/SC-015).

## 6. Refusal

An unimplemented construct is refused as:

```text
UnimplementedConstruct { dialect: "prometheus", construct: "<text/snippet>" }
```

The refusal names the dialect and the construct; no partial result is returned (FR-063/SC-008). The accepted matrix is published in the capability table and enforced by `ts_prometheus.rs` and the reference-evaluation fixtures.

## 7. Determinism

- Results match the reference evaluation for the declared functions and fixtures (FR-111/SC-002).
- Window boundaries are UTC and align with the partition grid when the window divides the partition interval (R25).
- Series identity follows R8; a label-set change is a new series, never an in-place edit.
