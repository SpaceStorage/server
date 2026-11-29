# Data Model: Time Series Engine (021)

Entities for the complete-product time-series engine. Wire shapes and op args/results: [contracts/timeseries-operations.md](contracts/timeseries-operations.md). Type registration and canonical payloads: [contracts/type-registration.md](contracts/type-registration.md). On-disk format and merge/retention rules: [contracts/storage-layout.md](contracts/storage-layout.md). Capability statuses: [contracts/capability-table.md](contracts/capability-table.md).

Everything is expressed through the `003` type system (no parallel hierarchy). A **Time Series Container** is a container of type `timeseries` (L3 storage model) or `timeseries_segment` (L2 abstraction) whose content is the same engine; distribution is the L1 capability layer. The `mergetree` layout is a policy over the shared primitives (MemTable + WAL + immutable parts + label index), not a second engine.

---

## 1. Time Series Container

The unit of lifecycle, retention, snapshots, and distribution.

| Field | Type | Notes |
|-------|------|-------|
| `container_id` | ContainerId (uuid v7) | immutable identity (`003` R6) |
| `namespace` | NamespaceName | exactly one tenant |
| `name` | ContainerName | unique per namespace |
| `type_name` | `timeseries \| timeseries_segment` | both resolve to `L3Model::TimeSeries` (R2) |
| `mode` | `memory \| persistent \| hybrid` | `003` modes; hybrid uses `Recent { window }` (FR-036) |
| `schema` | `ContainerSchema` | ts field + ≥ 1 value field; required (FR-023). Baseline `ContainerSchema` carries **fields only** and is built from an explicit field list — the `key`/`params` shown by the `l3-timeseries.def` fixture are **documentation of the container shape, not a parsed loader**; those values live in `options`, not in the baseline struct. |
| `options` | `TimeSeriesOptions` | engine-owned; NOT a `ContainerDefinition` field (R3) |
| `distribution` | `DistributionDecl` | L1: sharding/replication/partitioning/consistency (R18) |
| `stats` | `ContainerStats` | series/parts/memtable/WAL/index/compaction/retention, per `008` |
| `snapshot_capable` | bool | true for `timeseries` (FR-121) |

**Validation**: schema required with a timestamp field and at least one value field; every value field has an applicable encoding (`EncodingNotApplicable { encoding, data_kind, applicable }` otherwise); partition interval > 0; retention ≥ one partition; the rollup `resolution_label` name must not collide with a schema field/label name (refused at definition time), and an incoming series carrying that reserved label is refused naming the label on **every write surface** with nothing stored (FR-118/SC-014); a write whose ts/value violates the domain is refused naming the constraint with nothing stored (FR-023); a timestamp outside the accepted range is refused the same way (FR-120), where the past bound is the oldest retained partition and, when the container has no parts yet (fresh or memory mode), `now - retention`. Descriptor completeness is validated at registration (`003` FR-045) and registration must not alter baseline descriptors or the baseline count (FR-114).

**State transitions**: `absent → created → (configured*) → (snapshotting) → (distributing) → dropped`. Mode and layout are immutable after non-empty writes (in-place rewrite refused, `003`; `010` transform pointer). Type is immutable for life.

### 1.1 TimeSeriesOptions

| Field | Default | Notes |
|-------|---------|-------|
| `partition_key` | `{ kind: partition_clustering, partition: [], clustering: [["ts","asc"]] }` | the `003` key kind; carried here because `ContainerSchema` has only `fields` (R2/§1) |
| `layout` | `mergetree` | `mergetree \| lsm_tree` (R3); change on non-empty container refused |
| `partition_interval` | `1d` | UTC `[start, start+interval)` (R25) |
| `retention` | `30d` | retention horizon; whole-partition drop (FR-031) |
| `encodings` | per field | `delta \| delta1 \| gorilla \| dictionary \| rle \| plain` (FR-040); `delta` keeps the `003` delta-of-delta meaning, `delta1` is the additive first-order id |
| `compression` | `zstd` level 3 | `none \| snappy \| zstd \| lz4` + level (FR-041) |
| `memtable_threshold` | `storage.memtable` share | flush trigger |
| `max_future_skew` | `10m` | future write bound (FR-120) |
| `dedup` | `{ enabled: true, rule: last_write_wins }` | `last_write_wins \| first_write_wins \| reject_newer` (FR-052) |
| `out_of_order` | `{ window: 1h, policy: accept }` | window inside the retained horizon; `accept \| reject` (FR-053) |
| `lookback` | `5m` | instant-query lookback (FR-119), overridable per `002` FR-025 |
| `staleness` | `honor_markers: true` | markers stored, never returned (FR-119) |
| `rollups` | `[]` | declared `RollupRule`s (FR-118) |
| `resolution_label` | `resolution` | label name carrying the rollup level (FR-118) |
| `exemplars` | `false` | opt-in exemplar storage (US7) |

Reporting: the container description lists every option, the layout, the partition interval, both write bounds, and every codec/encoding currently present, with default-vs-explicit provenance.

## 2. Time Series Segment (L2)

A bounded-range container shape over the same engine: `timeseries_segment` (`append | range | downsample | last | compact`). It reuses the append-segment + `delta` (delta-of-delta) and Gorilla framing named by `003` and maps to the same `L3Model::TimeSeries`; it is not a second engine and it does not carry rollup scheduling or admin TSDB endpoints (those are `timeseries`-only). `snapshot_capable = false`; distribution is allowed through the same L1 layer. Both declared names collapse onto one `L3Model::TimeSeries` variant (the 020 `vector_collection` precedent), so `L3Model::parse` cannot round-trip the declared `type_name` — this is intentional and documented, not a loss of information, because `type_name` itself is retained on the container.

## 3. Series

The identity of a stored time series.

| Field | Type | Notes |
|-------|------|-------|
| `series_id` | u64 | frozen MurmurHash64A over canonical labels (R8); storage key |
| `labels` | sorted `[(name, value)]` | includes `__name__`; sorted by name |
| `canonical_bytes` | `name\x00value\xff…` | the exact hash input |
| `resolution` | optional string | **reserved**: present only on materialized rollup series; an incoming series carrying this label name is refused (FR-118/SC-014) |
| `created_at` | timestamp | first write |

**Validation**: metric and label names follow Prometheus rules (FR-025); a label set with an invalid name is refused naming the element; a duplicate label name is refused; a label set carrying the container's reserved rollup label name (`resolution_label`, default `resolution`) is refused as `ReservedLabel { label }` on **every write surface** with nothing stored (FR-118/SC-014). The full label set is stored beside the id; an id observed with a different label set is `SeriesIdCollision { id }` and is refused (R8). Label-set mutation is a new series, never an edit.

## 4. Sample and Value

The atomic unit of append, dedup and out-of-order handling.

| Field | Type | Notes |
|-------|------|-------|
| `ts` | i64 (UTC ms) | primary ordering key within a series (FR-021) |
| `value` | `SampleValue` | see below |
| `ordinal` | u64 (WAL LSN) | deterministic winner rule (R6) |
| `exemplar` | optional `Exemplar` | trace id + labels + ts (US7) |

**SampleValue** variants:

| Variant | Payload | Notes |
|---------|---------|-------|
| `F64` | f64 | default domain (FR-021) |
| `I64` | i64 | schema-declared integer field |
| `Bool` | bool | schema-declared boolean field |
| `Str` | string | schema-declared string field |
| `Histogram` | `{count, sum, schema, zero_threshold, zero_count, positive_spans[], positive_deltas[], negative_spans[], negative_deltas[]}` | native histogram (US7) |
| `Stale` | — | Prometheus stale marker; stored, never returned/aggregated (FR-119) |

**Validation**: the value must match the field's declared `ValueDomain`; a mismatch is refused naming the field and constraint with nothing stored (`003` FR-043). `Stale` is only valid on the float value field and is never produced by a normal write path.

## 5. Selector and Matcher

A selection request over series and time.

| Field | Type | Notes |
|-------|------|-------|
| `matchers` | `[Matcher]` | at least one non-empty matcher |
| `matcher.name` | string | label name or `__name__` |
| `matcher.op` | `= \| != \| =~ \| !~` | Prometheus matcher syntax (FR-024) |
| `matcher.value` | string | regex for `=~`/`!~`, fully anchored (R7) |
| `from` / `to` | timestamp | range window |
| `step` | duration | range-query step |
| `lookback` | duration (default `5m`) | instant queries (FR-119) |
| `timeout` | duration | required per FR-065 |
| `quorum` | level | `004`/`012` knob, never redefined (FR-082) |
| `resolution` | optional string | select a rollup level |

**Validation**: a matcher must not be empty; an invalid regex is refused naming the matcher (FR-024/FR-025); `to < from` is refused naming the window. Resolution is applied by the label matcher `resolution="<interval>"`, so a raw query that omits it never mixes rollups into raw results.

## 6. MemTable

The in-memory, sorted write buffer.

| Field | Type | Notes |
|-------|------|-------|
| `entries` | sorted map `(series_id, ts) → Sample` | ordered by series then time |
| `labels` | forward dictionary `series_id → labels` | new series only |
| `index` | in-memory postings | searched together with part indexes |
| `bytes` | u64 | flush trigger |
| `oldest_ts` | timestamp | age-based flush trigger |
| `flushed_lsn` | u64 | WAL prefix truncation watermark |

**State transitions**: `empty → accumulating → flushing (blocking pool) → empty`. A flush writes one L0 part and advances `flushed_lsn`; the WAL prefix is truncated only after the part is durable. A crash before the swap replays the WAL and rebuilds the same MemTable.

## 7. WAL Record

A durable mutation record, replayed on recovery.

| Field | Type | Notes |
|-------|------|-------|
| `lsn` | u64 | assigned by `DriveWal`; doubles as the write ordinal |
| `container_id` | uuid | `013` record header |
| `stamp` | u64 | `013` record header |
| `record_type` | `WalRecordType::Put` | no enum change; engine-tagged payload (R16) |
| `payload` | bytes | `TSW1` magic + `op` + `version` + body |
| `op` | `Append \| Rollup \| Tombstone \| CleanTombstones \| RetentionDrop \| SnapshotMarker` | decoded from the payload |
| `body` | op-specific | append: samples; rollup: rule id + window + samples; tombstone: matchers + time; retention: partition ids |

**Validation**: an unknown magic or version is quarantined, never applied (`003` restore rules); a torn trailing record is skipped. Replay is LSN-ordered and idempotent for dedup and rollups. Memory-mode containers do not claim durability (FR-083).

## 8. Immutable Part (SSTable)

An immutable sorted run for one `(partition, level, seq)`.

| Field | Type | Notes |
|-------|------|-------|
| `partition_id` | `epoch:<n>` | R25 |
| `level` | u8 | 0 = flush; 1+ = merged |
| `seq` | u64 | monotonic per `(partition, level)` |
| `min_ts` / `max_ts` | timestamp | time pruning |
| `series_range` | `(min_id, max_id)` | id pruning |
| `blocks` | `[SeriesBlock]` | per-series column blocks |
| `label_index` | `IndexSection` | postings for this part (R7) |
| `bloom` | optional | series-id bloom |
| `sparse_index` | `[(series_id, block_offset)]` | random read |
| `codecs` | `[codec_id]` | per block; may differ after a change (FR-042) |
| `checksum` | crc32/xxh | footer |
| `state` | `writing \| durable \| obsolete` | a part is visible only when `durable` |

**Validation**: every block passes `encode → assemble → compress → encrypt` in that order (FR-035); AEAD associated data is `container_id ‖ file_id ‖ block_index`. A part is never mutated after it becomes `durable`.

## 9. Partition

A time bucket holding parts and the unit of retention.

| Field | Type | Notes |
|-------|------|-------|
| `partition_id` | `epoch:<n>` | `floor(ts / interval)` (R25) |
| `start` / `end` | timestamp | `[start, end)` |
| `parts` | `[PartId]` | L0..Ln inside the partition |
| `series_count` | u64 | reported |
| `bytes` | u64 | reported |
| `state` | `open \| sealed \| dropping \| dropped` | `sealed` when `end < now` |

**Validation**: a sample outside `[start, end)` belongs to another partition; retention drops only a partition whose `end <= now - retention`. A `dropping` partition refuses new writes and disappears atomically via the manifest.

## 10. Series Block

The column-oriented row set for one series inside a part.

| Field | Type | Notes |
|-------|------|-------|
| `series_id` | u64 | key (FR-020) |
| `timestamps` | column | `delta` (delta-of-delta, `003` meaning) / `delta1` (first-order) (FR-040) |
| `values` | one column per value field | `gorilla` for floats, `plain`/`dictionary`/`rle` otherwise |
| `count` | u32 | rows |
| `min_ts` / `max_ts` | timestamp | pruning |
| `encodings` | per column | recorded in the part (FR-033) |

**Validation**: timestamps are ascending within a block; a merge re-sorts and increments the part level. A block decodes to exactly the samples that were written (`decode(encode(x)) == x`, `003` codec obligations).

## 11. Label Inverted Index (Mergeset)

The series-id ↔ label/value structure.

| Field | Type | Notes |
|-------|------|-------|
| `postings` | `(label_name, label_value) → roaring bitmap` | per part + MemTable |
| `dictionary` | `series_id → labels` | forward lookup, collision detection |
| `label_names` | sorted set | `/api/v1/labels` |
| `label_values` | `label_name → sorted set` | `/api/v1/label/<n>/values` |
| `bytes` | u64 | `db_ts_label_index_size_bytes` |
| `index_used` | bool (per query) | reported (FR-032) |

**Validation**: every series in a part appears in its postings and dictionary; a rebuild is byte-identical for the same part set. A matcher over a label with no postings falls back to a scan and reports `index_used = false`.

## 12. Tombstone

A per-series deletion record produced by `delete_series`.

| Field | Type | Notes |
|-------|------|-------|
| `series_matchers` | `[Matcher]` | resolved to series ids at apply time |
| `deleted_through` | timestamp | samples `ts <= deleted_through` are hidden (FR-121) |
| `created_at` | timestamp | |
| `lsn` | u64 | WAL-recorded |
| `cleaned` | bool | after `clean_tombstones` |
| `reclaimed_bytes` | u64 | reported by cleanup (FR-121) |

**Validation**: a tombstone hides samples at or before `deleted_through` on **every** read surface; a later sample for the same series is returned. Cleanup rewrites/removes affected parts and reports the reclaimed volume; it never resurrects a hidden range.

## 13. Rollup Rule and Resolution Level

| Field | Type | Notes |
|-------|------|-------|
| `rule_id` | uuid | stable across restarts |
| `source_matchers` | `[Matcher]` | selects raw series |
| `interval` | duration | rollup window |
| `functions` | `[avg \| sum \| min \| max \| count \| last \| stddev \| stdvar \| quantile]` | declared set (FR-051/FR-062) |
| `resolution` | string | label value, default the interval (`5m`, `1h`) |
| `watermark` | timestamp | last fully processed window (R13) |
| `state` | `idle \| running \| failed` | scheduled job |

**Validation**: a container whose `resolution_label` name already exists in the schema is refused at definition time naming the conflict; on ingest, an incoming series carrying that reserved label name is refused as `ReservedLabel { label }` on **every write surface** with nothing stored (FR-118/SC-014), so a rollup sample is an ordinary sample with the extra label and `(series, ts)` cannot collide with the raw series. Materialization is idempotent at `(series, ts, resolution)`; the job processes only closed windows and advances the watermark after the WAL record is durable.

## 14. Snapshot Artifact

A consistent point-in-time artifact of one container (FR-121).

| Field | Type | Notes |
|-------|------|-------|
| `snapshot_id` | string | directory name under `<container>/snapshots/` |
| `manifest` | JSON | parts, WAL high-water LSN, definition, options, label index (R15) |
| `point_in_time` | timestamp + LSN | the consistency bound |
| `contents` | part files + index snapshot | engine read-back |
| `state` | `requested \| serializing \| written \| verified \| failed` | serialization on the blocking pool |

**Validation**: the artifact is opened by the engine and every series/sample is read back; it is explicitly not a Prometheus TSDB directory and not a remote block. A partially merged part can never appear because the manifest references only `durable` parts.

## 15. Container Routing Rule

| Field | Type | Notes |
|-------|------|-------|
| `container` | container name | inside the credential-bound namespace |
| `selector` | label selector | Prometheus matcher syntax |
| `order` | u32 | declaration order; first match wins (FR-117) |
| `default` | bool | the declared default (at most one) |

**Validation**: namespace-scoped only (no namespace in path/header); two rules with the same canonical selector and different containers are refused naming both; a request matching no rule and no default is `RouteNotFound { namespace }`; a remote write whose series resolve to different containers is `AmbiguousRoute`.

## 16. Capability Table Row

| Field | Type | Notes |
|-------|------|-------|
| `capability` | string | data model / encodings / storage / dedup / query / protocol / admin |
| `status` | `supported \| mapped \| out_of_scope_for_now` | three statuses, `mapped` is protocol-only (R20) |
| `conformance_ref` | module/case | Supported/Mapped rows link their test; OOS rows link their probe |
| `notes` | string | refusal form and honest limitations (`zstd` ratio, snapshot bound) |

**Validation**: a descriptor that overstates a capability fails conformance (FR-113); the published table matches implementation and test status (SC-012).

---

## Storage key layout

```text
<storage.data_dir>/
└── ns/<namespace>/<container-id>/
    ├── meta.json                       # definition + engine options (redundant, never authoritative)
    ├── wal/<seq>.wal                    # 013 WAL; engine-tagged Put payloads
    ├── ts/<partition-id>/<level>-<seq>.part
    ├── idx/labels.idx                   # merged label-index snapshot
    └── snapshots/<snapshot-id>/
        ├── manifest.json
        └── parts/…                      # durable parts referenced by the manifest
```

| Key | Width | Notes |
|-----|-------|-------|
| `series_id` | 8 bytes | frozen 64-bit hash (R8) |
| `partition_id` | text `epoch:<n>` | numeric compare after parse (R25) |
| block key inside a part | `(series_id, ts)` | sparse index points at the block offset |
| WAL payload tag | `TSW1` + op + version | distinguishes engine records inside `Put` (R16) |
| codec/encoding ids | u16 | frozen in `crates/codec` (R24) |

## CQL mapping

| CQL concept | Time-series engine |
|-------------|--------------------|
| table | `timeseries` container |
| partition key | series identity (or a declared time bucket) |
| clustering column | `ts` ascending |
| `WHERE pk = … AND ts >= … AND ts < …` | `range` with a series + time window |
| `USING TTL` | per-row TTL (FR-054) |
| `CONSISTENCY ONE/QUORUM/ALL` | `004`/`012` quorum level (FR-082) |
| `SELECT …` aggregate | `aggregate_window` with the declared function |
| anything else | refused naming dialect + element (FR-074) |

## ClickHouse mapping

| ClickHouse concept | Time-series engine |
|--------------------|--------------------|
| `CREATE TABLE … ENGINE = MergeTree()` | `timeseries` container with the `mergetree` layout |
| `PARTITION BY toYYYYMMDD(ts)` | time partition interval (R25) |
| `ORDER BY (series, ts)` | part ordering and sparse index |
| `WHERE ts BETWEEN …` | `range` with time pruning |
| `GROUP BY …` + `date_trunc`/`toStartOfInterval` | `aggregate_window` / `downsample` |
| `TTL ts + INTERVAL … DELETE` | retention + per-series TTL (FR-050/FR-054) |
| `count/sum/avg/min/max/quantile` | the declared aggregate set |
| anything else | refused naming dialect + element (FR-074) |

## Entity relationships

```text
Namespace
 └── TimeSeriesContainer (timeseries L3 / timeseries_segment L2)
      ├── TimeSeriesOptions (layout, partition, retention, dedup, OOO, lookback, rollups, bounds)
      ├── Series (series_id + labels) ── SeriesBlock (per part)
      ├── Sample (ts + typed value + ordinal + exemplar)
      ├── Partition (1..N) ── Part (L0..Ln) ── SeriesBlock + IndexSection + Bloom + SparseIndex
      ├── MemTable ── LabelIndex (postings + dictionary)
      ├── RollupRule (0..N) ── ResolutionLevel (`resolution` label)
      ├── Tombstone (0..N) ── CleanTombstones
      ├── SnapshotArtifact (0..N)
      ├── DistributionDecl (shards/replication/consistency)
      └── ContainerStats (db_ts_* + per-container counters)
 RoutingRule (namespace-scoped) ──> TimeSeriesContainer
 CapabilityTable ──> conformance results
```

## State machines

**Append / dedup / out-of-order** (`S = (series, ts)`):
```text
new S            -> bounds gate (past = oldest retained partition, else now - retention; future = now + skew) + shared reserved-label check -> OOO gate -> WAL append_durable -> MemTable insert -> ack(lsn)
existing S       -> dedup rule (last_write_wins | first_write_wins | reject_newer)
out of horizon   -> TimestampOutOfRange (refused, nothing stored)
outside OOO window and policy=reject -> RejectedOutOfOrder (named, nothing stored)
series-id collision -> SeriesIdCollision (refused, nothing stored)
```

**WAL replay**:
```text
open part manifest -> read wal/<seq>.wal in LSN order -> decode TSW1 -> apply to MemTable
  -> tombstone/retention/rollup re-applied in ordinal order -> flush if threshold -> truncate covered prefix
  -> torn trailing record skipped; unknown magic/version quarantined, never applied
```

**Merge**:
```text
parts(L0) --threshold--> merge(blocking) -> write new part(s) -> fsync -> manifest swap -> delete inputs
crash before swap  -> old manifest is authoritative; new parts are orphans, reaped on boot
merge is idempotent: merge(merge(a,b),c) == merge(a,b,c) for disjoint inputs
```

**Retention drop**:
```text
partition.end <= now - retention -> state=dropping -> refuse new writes
  -> WAL RetentionDrop -> remove directory -> manifest swap -> dropped (counts/bytes reported)
surviving partitions: untouched (no rewrite)
```

**Rollup**:
```text
idle --tick--> running(blocking) -> for each closed window up to watermark:
  read raw -> aggregate -> upsert samples with resolution label -> WAL Rollup -> advance watermark
on demand: downsample(from,to,interval,fns,resolution) -> same path for one window
crash -> replay re-applies idempotently at (series, ts, resolution)
```

**Tombstone / cleanup**:
```text
delete_series(matchers, through) -> resolve series -> WAL Tombstone -> hidden at read (ts <= through)
clean_tombstones -> rewrite/remove affected parts (blocking) -> WAL CleanTombstones
  -> reclaimed volume reported; later samples survive; hidden range never resurrects
```

**Snapshot / restore**:
```text
requested -> serializing(blocking: manifest + parts + LSN + options) -> written -> verified(engine read-back)
restore -> open manifest -> load durable parts -> replay WAL past high-water LSN -> ready
```

**Container lifecycle**:
```text
absent --create--> created --configure--> configured --snapshot--> created
configured --declare-distribution--> distributing --reshard/transfer--> distributing
* --drop--> absent   (type immutable; mode/layout change on non-empty content refused -> 010)
```
