# Contract: Time-Series Type Registration (`003` extension path)

Normative for FR-001–FR-007 and FR-114. Registration happens in `crates/types` through `TypeCatalog::register_timeseries_extension()`; `crates/timeseries` implements behaviour behind the abstract interface.

## 1. Inventory items registered

| Name | Level | Kind | Change | Operations |
|------|-------|------|--------|------------|
| `timeseries` | L3 | StorageModel | **new** | `append, range, aggregate_window, downsample, retention_apply, last` |
| `timeseries_segment` | L2 | Abstraction | **new** | `append, range, downsample, last, compact` |
| `mergetree` | L0 | StorageLayout | **new** | none (a layout, not an op owner) |
| `lsm_tree` | L0 | StorageLayout | already present | unchanged (still selectable, non-creatable) |
| `memtable` / `sstable` / `wal` / `append_segment` | L0 | StoragePrimitive | already present | unchanged |

Additional registered items (all additive, FR-003/FR-040/FR-041):

- **encodings**: `delta` (unchanged `003` delta-of-delta with zigzag varint, used by the `.def` `ts` field), the **new** `delta1` (first-order delta for strictly increasing timestamps), `gorilla` (= `xor`), `dictionary`, `rle`, `plain`
- **codecs**: `none`, `snappy`, `zstd` (levels 1–11, default 3), `lz4`
- **data kinds**: the existing `003` kinds plus `histogram` (native histogram value field)
- **operations**: the six `timeseries` ops and five `timeseries_segment` ops above
- **options**: partition key (`partition_clustering`), partition interval, retention, write bounds, dedup rule, out-of-order window/policy, lookback, rollup rules, `resolution` label, staleness policy (`honor_markers`)

Because the baseline `ContainerSchema` carries only `fields`, the container's schema is built from an **explicit field list**, and the `key`, `window`, encodings, compression, interval, retention, bounds, dedup, out-of-order, lookback, rollup, resolution and staleness values are engine-owned options (FR-022). The `l3-timeseries.def` fixture is **documentation of the container shape, not a parsed loader** — no `.def` parser is implied.

## 2. `L3Model::TimeSeries` and the create path

`validate_definition` resolves the container model with `L3Model::parse(desc.name)`, so the model enum gains one additive variant:

```rust
L3Model::TimeSeries   // machine_name "timeseries"; snapshot_capable() == true
```

`L3Model::parse` maps **both** `"timeseries"` and `"timeseries_segment"` to `TimeSeries`. The two containers share one engine; the segment shape is the same model restricted to a bounded range and without rollup scheduling or admin TSDB endpoints. One variant for two declared names means `parse` cannot round-trip the declared name (020 `vector_collection` precedent); this is intentional and documented — the declared `type_name` remains on the container, so the distinction is not lost. `TimeSeries` is not in `first_binary_creatable()`.

## 3. Descriptors

| Field | `timeseries` | `timeseries_segment` | `mergetree` |
|-------|--------------|----------------------|-------------|
| `level` | L3 | L2 | L0 |
| `kind` | StorageModel | Abstraction | StorageLayout |
| `schema_required` | true | true | false |
| `snapshot_capable` | true | false | false |
| `introduced_in` | complete product | complete product | complete product |
| `operations` | the six ops | the five ops | empty |
| `canonical_version` | 1 | 1 | 1 |
| `ann` | `None` | `None` | `None` |

`mergetree` is **not creatable** because `Kind::StorageLayout.creatable() == false`; it is never added to `L0_CREATABLE` or `L0_NOT_CREATABLE`, so `creatable_count_is_16` and the `L0_NOT_CREATABLE.len() == 5` assertion are untouched.

## 4. Non-mutation proof (FR-114 / SC-007)

- `TypeCatalog::complete_product_base()` is the baseline set and is **not** modified.
- `register_timeseries_extension()` only inserts the three descriptors above.
- `ts_extension_isolation.rs` snapshots the baseline descriptor set and count before/after registration and asserts byte-for-byte equality.
- `TypeCatalog::complete_product()` grows from base + vector (`+2`) to base + vector + timeseries (`+5`); the 020 length assertion is updated arithmetically while the **baseline** comparison stays unchanged.

## 5. Canonical representation (FR-004 / `003` FR-042)

Keep canonical v1 (`{"$d":…,"$type":"<type>/<kind>","$v":1}`, RFC 8785-style) and extend with per-type versions:

| `$type` | `$d` | Version |
|---------|------|---------|
| `timeseries/item` | `{"ts":{"$t":…},"key":{label:value…},"values":{field:number}}` (baseline shape preserved) | 1 |
| `timeseries/sample` | `{"ts":{"$t":…},"value":…,"kind":"f64\|i64\|bool\|str\|histogram\|stale"}` | 1 |
| `timeseries/append_args` | `{"series":[{"labels":{…},"samples":[Sample…]}],"dedup":…}` | 1 |
| `timeseries/range_result` | `{"series":[{"labels":{…},"samples":[{"ts":{"$t":…},"value":…}]}],"index_used":bool}` | 1 |
| `timeseries/aggregate_args` | `{"from":{"$t":…},"to":{"$t":…},"window":"1m","fn":"avg\|sum\|min\|max\|count\|stddev\|stdvar\|quantile\|topk\|bottomk\|count_values\|group\|last" (+ additive `median\|any\|limitk\|sum2\|geomean\|zscore`),"quantile":0.9?,"k":5?,"limit":1000?,"label":"value"?,"matchers":[…]}` | 1 |
| `timeseries/downsample_args` | `{"from","to","interval","fns":[…],"resolution":"5m","matchers":[…]}` | 1 |
| `timeseries/retention_args` | `{"before":{"$t":…}\|"partitions":["epoch:…"]}` | 1 |
| `timeseries/last_args` | `{"matchers":[…],"at":{"$t":…}?,"lookback":"5m"?}` | 1 |
| `timeseries_segment/segment` | `{"start":{"$t":…},"end":{"$t":…},"points":[{"ts":{"$t":…},"values":{field:number}}]}` (baseline shape preserved) | 1 |
| `timeseries/rollup_rule` | `{"id","source_matchers","interval","functions","resolution"}` | 1 |

Rules:
- Exactly one self-describing, versioned representation per type (`003` FR-042).
- Earlier accepted versions are read on input; the current version is emitted on output (FR-004).
- The representation is protocol-neutral: Prometheus/CQL/ClickHouse/generic `TypeOp` translate it (FR-074/FR-116).
- The baseline `timeseries/item` and `timeseries_segment/segment` shapes from `003` are preserved; new kinds are additions.
- `timeseries/aggregate_args` covers the fence's 18 aggregations: the 12 baseline names are always accepted, the six additive names only when the additive layer is enabled and advertised. `quantile`/`k`/`limit`/`label` map onto the matching `query::AggFn` variant, so `Aggregate { func: AggFn }` keeps its shape (parameters live inside the variants).

## 6. Capability descriptors (FR-005)

Each operation carries an `OperationSpec` with `name`, `kind`, `inputs`, `outputs`, `native`, `ordering`, `filtering`, `cost_class`. `range`/`aggregate_window`/`last`/`downsample` declare `Ordering::ByTime` (the additive variant next to `ByScore`); `append`/`retention_apply` have `Ordering::None`. Capability queries are answered from metadata without reading data.

## 7. Refusal (FR-006 / `003` FR-041)

An operation not in a type's registered set — or an unknown `TypeOp` — is refused **before touching data** as `NotSupportedByType { type, op }`. In `crates/query` the `TypeOp → NotSupported` catch-all is replaced by catalog-driven capability answers **for types with a registered op set**; the fallback stays for types without one (`017` Redis, Elasticsearch, PostgreSQL) and must remain asserted by the regression fence. An encoding that does not cover a field's data kind is refused as `EncodingNotApplicable { encoding, data_kind, applicable }`.
