# Milestone: full-product (v1 tip)

**Profile**: `complete-product`  
**Tag**: `full-product-v1-2026-09-27`  
**Parents**: [`007-complete-product`](007-complete-product.md), [`008-later-not-first`](008-later-not-first.md)

## Definition

**Full v1** = tip 007/008 closed + production mounts for later-not-first surfaces + live multi-node control plane over real internodes. Product **non-goals** stay deferred (not unpaid slices).

## Implemented

### Track 1 — Live multi-node Raft over internodes

- Default peer path: `BasicNode.addr` → TCP dial (`internode::raft_client`) + fabric `RaftPeerHandler` dispatch
- Proofs: 3-node live TCP election + `client_write`; partition heal; follower restart catch-up; snapshot wire install
- In-process registry harness retained for `inproc://` tests
- Helper: `mount_raft_handler_on_fabric`

### Track 2 — Later-not-first production mounts

| # | Surface | Mount |
|---|---------|--------|
| 1 | L0 creatable | Node `later` + `/v1/l0/containers` + CLI `spacestorage l0` + `l0_workflow.rs` |
| 2 | Legal-hold/erase | `/v1/legal/*` + `migrate::erase_with_legal` + CLI `legal` + `legal_hold_erase.rs` |
| 3 | Named CDC | `/v1/cdc/streams` + CLI `cdc` + `named_cdc.rs` |
| 4 | External KMS | `keys { external_kms {…} }` + Vault-style HTTP unwrap + `/v1/kms/status` + `external_kms.rs` |
| 5 | N/N+1 window | `compat_version_window.rs` (accept N+1 / refuse N+2 + membership join) |
| 6 | Planetary L4 | `/v1/compositions` + CLI `composition` + `planetary_composition.rs` |
| 7 | Billing formula | `/v1/billing/estimate` + CLI `billing` + `billing_estimate.rs` (no invoicing) |

### Track 3 — Operator path + merge gate

- Quickstart: `quickstart_full_v1_three_node_raft_and_l0` (3-node + Redis + live Raft TCP + L0)
- Merge gate: `cargo test -p spacestorage-conformance`

### Track 4 — OpenSearch-compatible search subsystem (`023`)

| Surface | Mount |
|---|---|
| Wire protocol | `entrypoint … { handler opensearch; }` → the one `elasticsearch` handler (`023` extends it; no second route tree) |
| Engine | `crates/search`: `SGF1` segments over `SSB1`, WAL-backed shard store, query DSL, aggregations, scroll/PIT, SQL/PPL, ingest, transforms, TSDS, k-NN projection |
| Ops surface | cluster/node/`_cat`/`_tasks`, fs snapshots, reroute, slow logs, audit |
| Web UI | `admin-http` listener `/ui` (13 search pages + the `/v1/ui/os` bridge) |
| Proof | `specs/023-opensearch/`: 256/256 tasks; matrix 143 rows (96 implemented / 11 partial / 33 unsupported / 3 not-applicable); `cargo test -p spacestorage-conformance --features complete-product` → 1255 passed with 3 pre-existing reds; `spacestorage-search` 464 passed; `os-capability-matrix --check` clean |

Honest limits, each recorded on its matrix row: the HTTP create path refuses
`number_of_shards > 1`; `_slm` and the S3 snapshot repository are refused by
name; `nested`/`reverse_nested`, search templates (`_search/template`,
`_render/template`, `_search_template`, `_msearch/template`), `script_score`,
sort by a vector field, `_clone`/`_split`/`_shrink` and `_rank_eval` are refused
by name; `_search/point_in_time` is refused in favour of `_pit`; multi-index
data-stream search is refused by name; language analyzers are a bounded Snowball
subset (`OS-D5-002` partial); CCR to a peer is an idempotent `_id` copy, not a
log follower; differential parity is `unverified` without
`OS_DIFFERENTIAL_ENDPOINT`; the UI gate is API contract plus static
accessibility assertions, not a browser/axe run.

### Track 5 — ClickHouse-compatible analytics (`025`, W0–W7)

**Status: W0–W7 shipped; `ch-complete` is the ClickHouse merge gate.** This track is honest about
the wave boundary: only rows with W0–W7 evidence in
`specs/025-clickhouse-analytics/artifacts/feature-matrix.{json,md}` are claimed. W2 advanced
78 of its 108 rows to `INTEGRATION TESTED`; W3 advanced 73 of its 99; W4 advanced 40 of its 47.
W5 (views, dictionaries, the remaining `system.*`, skipping indexes, `system.*` refusal hygiene)
landed except projections (`T200`), which stay refusal-only — see the W5 section below. W6 landed
the admin console (`T204`–`T212`) and W7 the hardening/compatibility close (`T213`–`T222`) — see
the W6 and W7 sections below.
The rest stay `INVESTIGATED`/`NOT INVESTIGATED` because no test proves them or they belong to a
later wave.

| Surface | Mount |
|---|---|
| Front end | `crates/chsql`: lexer → AST → parser → sema → lower into the one `005` IR; 16-code ClickHouse refusal vocabulary |
| Storage | `crates/columnar`: `CLP1`/`CLF1` immutable parts, order-preserving keys, `CLM1` manifest with atomic generation swap, `CCP1` WAL, bounded memtable, plain `MergeTree` merge, WAL replay/repair/quarantine |
| Read/write | projection, typed `WHERE`, `BETWEEN`/`IN`, `ORDER BY` top-N, `LIMIT`/`OFFSET`; `INSERT … VALUES`/`SELECT`; `CREATE`/`DROP`; live `system.tables/columns/parts/merges`; Native/RowBinary/CSV/TSV/JSONEachRow |
| W2 SQL | `GROUP BY`/`HAVING`, `ROLLUP`/`CUBE`/`TOTALS`, `DISTINCT`, `SAMPLE BY`, `FINAL`, joins (`INNER`/outer/`CROSS`/`SEMI`/`ANTI`/`ASOF`/`GLOBAL`), windows, subqueries, CTE/`UNION`, `PREWHERE`, `COLUMNS`/`* EXCEPT`/`* REPLACE`, `EXPLAIN` from the executed plan, `SET`, typed parameters, multi-statement batches, `DESCRIBE`/`SHOW`/`EXISTS`, DDL/partition atomicity, TTL, mutations, nine extra engines, `system.query_log`/`part_log`/`processes` |
| W2 execution | hash aggregation with deterministic parallel partitions + two-stage partial-state merge, external aggregation/sort spill, hash and sort-merge joins, decorrelation, window frames, optimizer rules (constant folding, predicate/projection/partition/limit pushdown, sort elimination, cost-based join reorder), result-row cap |
| W3 types | `Decimal32/64/128/256`, `Date32`/`DateTime64(p)` with fixed offsets, `Enum8/16`, `Int128/256`, `UInt128/256`, `Float32`, `Bool`, `UUID`, `IPv4/IPv6`, `Point`/`Ring`/`Polygon`/`MultiPolygon`, `Nullable(T)`, `LowCardinality(T)`, `Array`/`Tuple`/`Map`/`Nested`, bounded `JSON`/`Variant`/`Dynamic`, `AggregateFunction`/`SimpleAggregateFunction` states — one `ValueDomain` tree, never a parallel hierarchy |
| W3 functions | one data-only registry (`crates/query/src/functions.rs`) read by the binder, executor and `system.functions`: aggregate with `-If`/`-Array`/`-State`/`-Merge`, quantile/median/stddev/covar/corr, array/string/date-time/math/conditional/encoding-hash/bitwise/IP/JSON/info, and the safe table functions |
| W3 writer/format | per-column codec chains recorded per block and honoured after `MODIFY COLUMN`, durably rewritten `ALTER … MODIFY [COLUMN]` (S18–S20 seams), `XML`/`MsgPack` read and write, per-block-durable `INSERT … FORMAT` |
| Wire | `clickhouse` native (Hello/Data/Exception/EndOfStream, revision 54460) and `clickhouse-http` (`X-ClickHouse-Exception-Code`, default TSV); one `PlannerEngine` and one admission controller per session |
| Features | `ch-core … ch-complete` implication chain; `clickhouse` off leaves `017`–`024`, the first binary and `handlers_absent` byte-identical |
| Proof | matrix 386 rows: 22 W0 + 38 W1 + 78 W2 + 73 W3 + 40 W4 rows at their earned rung; `ch_*` conformance binaries incl. the S0–S17 crash matrix (`ch_core_durability`), the `ch_types_*` W3 gate and the `ch_cluster_*` W4 gate |

W1 gate (run 2026-12-04):

```bash
bash scripts/check-w1-gate.sh --full
cargo test -p spacestorage-conformance --features ch-core,ch-failpoints
cargo test --workspace
```

Stated W1 limitations (`specs/025-clickhouse-analytics/contracts/wire-refusals.md` §7): the native
Query frame is the simplified one (a stock `clickhouse-client` query is W7); native compression is
refused `48` (re-waved to W7); a retry after a lost ack may duplicate rows (replicated-insert dedup
is W4); `system.databases` / `system.parts_columns` refused `48` at the W1 boundary (both built in
W5 `T198`); `system.merges` ships early;
native `FORMAT` is `Native` only; HTTP gzip is not implemented (identity is legal); query
parameters (`{name:Type}`) refuse `48` (W2).

W2 gate (run 2026-12-05, on and off):

```bash
cargo test -p spacestorage-conformance --features ch-analytics   # 175 binaries green
cargo test -p spacestorage-conformance                           # 175 binaries green
bash scripts/check-w1-gate.sh
cargo run -q -p spacestorage-conformance --bin ch-matrix -- --check
```

W2 limitations and deviations (each is a plane boundary, not a silent fallback):

- **`Array`-returning aggregates and `ARRAY JOIN` are deferred to W3.** `groupArray` and the
  `-Array` combinators (`sumArray`, `uniqArray`, …) need `Array(T)` from `crates/types`
  (W3 `T166`), and `ARRAY JOIN` needs the same type tree. They refuse by name with `48`, never
  a scalar substitute. Both were closed in W3 (`T143`/`T151`; see the W3 section below).
- **T144's `AggregateFunction` state leg landed in W3; the distributed merge in W4.** Local
  parallel partitions, two-stage merging and stored `AggregateFunction` states are implemented
  for `avg`, `uniq*`, quantile, `min`/`max`, `any`/`anyLast` and the moment states. W4 `T180`
  merges per-shard `-State` literals exactly once on the coordinator and refuses, by name,
  `argMin`/`argMax`, rollup/cube/totals and `DISTINCT` aggregate states. `T144` closes in W4 with
  that cross-node leg (see the W4 section below); insert deduplication identity stays a separate
  unbuilt row (`CH-REPL-007`).
- **`Nullable` group keys and `LowCardinality`** are W3 (`T164`/`T165`); composite and string
  keys are covered.
- `AggregatingMergeTree` folds to one row per `ORDER BY` key instead of merging a stored state
  (W3 `T168`); `GraphiteMergeTree` rolls up per 60-second bucket with a validated config.
- `Memory`/`Set`/`Join`/`Buffer` rows and `system.query_log`/`part_log` are lost on restart, as
  documented on their rows.
- `MOVE PARTITION … TO DISK|VOLUME` and external `FETCH PARTITION … FROM '<path>'` refuse `48`;
  the live-source partition forms are implemented.
- `system.part_log.event_type` is surfaced as `UInt8` carrying ClickHouse's documented
  ordinals (`NewPart=1, MergeParts=2, DownloadPart=3, RemovePart=4, MutatePart=5`), not as a
  declared `Enum8`, so numeric ordinals are correct but enum names are not rendered on read.
  Mutation output is recorded as `MutatePart` and each replaced input as `RemovePart`
  (`T260`; `ch_analytics_system_logs`).
- **Declared limit deviation (`T262`)**: `system.settings` lists the limits the engine
  enforces — result rows, node/namespace concurrency, admitted memory and
  `index_granularity`, each defaulting from the constant the enforcing path reads. FR-CH-256
  also names a part-size cap, JSON depth and dictionary size; this build has no part-size cap,
  no `JSON` type and no dictionary type, so those are not advertised as knobs that do nothing
  (`ch_analytics_settings`).
- **W2 fault evidence is real (`T258`, S15–S17).** The mutation path hits
  `S15_MUTATION_BEFORE_COMMIT`, `S16_MUTATION_AFTER_COMMIT_BEFORE_PUBLISH` and
  `S17_MUTATION_AFTER_PUBLISH_BEFORE_INPUT_DELETE`; `ch_core_durability` kills a child at each
  seam and asserts exactly-once `UPDATE v = v + 1`, one done `system.mutations` row and
  `parts_to_do = 0` after recovery. The earlier sentence claiming W2 had no fault-injection
  evidence was stale.
- Matrix rows left below `INTEGRATION TESTED` after W2 are exactly those the JSON records:
  `INVESTIGATED` — `CH-ENGINES-027`, `CH-EXEC-011/024/025`, `CH-OPS-004/008`,
  `CH-PROTO-004/012`, `CH-SEC-006/009/010/011/012/013/014/017`,
  `CH-SQL-024/026/036/043`, `CH-STORAGE-009`, `CH-SYSTEM-001/005/014/015/016`;
  `NOT INVESTIGATED` — `CH-ENGINES-026`, `CH-PROTO-005`, `CH-SEC-003/004`. The rows an earlier
  ledger listed as unfinished (`CH-SQL-033`, `CH-SQL-046`, `CH-OPS-009`) are
  `INTEGRATION TESTED` in the JSON. No W2 row is above `INTEGRATION TESTED`.

W3 gate (run 2026-12-06, on and off):

```bash
cargo test -p spacestorage-conformance --features ch-types   # twice: 583 passed / 0 failed each
cargo test -p spacestorage-conformance                       # 497 passed / 0 failed
bash scripts/check-w1-gate.sh                                # OK (w1): 491 passed / 0 failed across its cargo runs
cargo run -q -p spacestorage-conformance --bin ch-matrix -- --check   # 386 rows, md/json parity
```

W3 limitations and deviations (each is a rung held back, not a silent fallback):

- **Formats are XML + MsgPack only.** `XML` round-trips a bounded flat-element
  document (`<result>`/`<row>`, `<field name=…>` for non-identifier columns);
  `MsgPack` is hand-written RFC 8949. `Parquet`, `ORC`, `Arrow`, `Avro` and
  `Protobuf` are refused `48 NOT_IMPLEMENTED` by name before the first output
  byte and before an input payload is read — the matrix row says exactly that,
  not "all formats". `RowBinaryWithNames*`, `CSVWithNames*`, `TSVWithNames*`,
  `JSON` (block) and `JSONCompact*` are **not in the format table at all**, so
  they are refused before a row; only `Native`, `RowBinary`, `CSV`, `TSV`,
  `JSONEachRow`, `XML` and `MsgPack` are recognised.
- **`INSERT … FORMAT` decodes only XML and MsgPack.** CSV/TSV/RowBinary/Native/
  JSONEachRow input is refused `48` before the payload. The native wire protocol
  refuses `INSERT … FORMAT` outright because it carries blocks, not an
  out-of-band payload. A bad row in a later block is `27` naming block, row and
  column, while every complete earlier block stays durable (tested).
- **`LowCardinality` degrades to the plain wire type in Native.** The dictionary
  is a storage detail (`LCD1` blocks); the wire type is the inner domain.
- **Named IANA timezones are refused (`36`).** Only `UTC`/`Etc/UTC` and fixed
  `±HH:MM` offsets are accepted; a `DateTime64` offset is metadata applied to
  text output over a UTC instant.
- **`numbers_mt` is the same single-process row source as `numbers`.**
  `values`/`generateRandom` accept one column; the table-function row cap is
  `spacestorage_max_table_function_rows` (`241` above it). Every external table
  function (`s3`, `url`, …) is `48` by name; an unknown one is `46`.
- **`quantile` level is not threaded** (fixed 0.5; `median` is that same row).
  Aggregate `-If`/`-Array`/`-State`/`-Merge`, stddev/var and covar/corr are real.
- **`LZ4HC` is refused `48`** rather than aliased to `LZ4`. Codec transforms
  (`Delta`/`DoubleDelta`/`Gorilla`/`T64`) are length-preserving byte wrappers,
  not ClickHouse's bitstream codecs, so compression ratios differ; `T64` needs a
  2–8-byte column.
- **`arrayMap`/`arrayFilter` and all higher-order functions are `46`** (no lambda
  evaluation model). `topK`/`sumMap`, UUID and URL functions are absent from the
  registry and therefore `46`; no row claims them.
- **`T143`/`T151` closed in W3.** `groupArray`/`-Array` and `ARRAY JOIN` now run
  over the real `Array`/`Nested` tree (`CH-SQL-017`, `CH-EXEC-021` at
  `INTEGRATION TESTED`).
- **`T144`'s cross-node leg was W4 and closed there.** Local parallel partitions,
  two-stage partial-state merge and stored `AggregateFunction` states
  (`-State`/`-Merge`) were done in W3; the cross-node partial-state fan-out
  (`CH-EXEC-004`, `CH-DIST-005`) landed in W4 `T180` and closed the task (see
  the W4 section below).
- **`T235` was still deferred at W3.** The crash matrix still spawned the test binary
  (`current_exe()`), not the built `spacestoraged` child; the record under
  *Deferred* below was unchanged then. *(Superseded: the `025` convergence pass closed
  `T235`; see the W7 residual above.)*
- **`CH-STORAGE-028` encryption at rest remains `INVESTIGATED`.** Phase 23 closed
  types/functions/formats/codecs; it carried no encryption task, so the row was
  not advanced.
- No W3 row is above `INTEGRATION TESTED`: the `S18`–`S20` ALTER seams run only
  under `ch-failpoints`, and there is no dedicated W3 fault-injection or
  differential run, so nothing is raised to `FAULT TESTED` or
  `COMPATIBILITY VERIFIED`.

W4 gate (run 2026-12-07, on and off):

```bash
cargo test -p spacestorage-conformance --features ch-cluster   # twice: 678 passed / 0 failed each
cargo test -p spacestorage-conformance                         # 497 passed / 0 failed
bash scripts/check-w1-gate.sh                                  # OK (w1): 496 passed / 0 failed across its cargo runs
cargo run -q -p spacestorage-conformance --bin ch-matrix -- --check   # 386 rows, md/json parity
```

W4 advanced 40 of its 47 rows to `INTEGRATION TESTED` (the 7 held back are listed below) and closed
`T144`'s cross-node leg: two independent shard engines ship aggregate states through the distributed
merge and the coordinator finalizes them once.

| Surface | Mount |
|---|---|
| Distributed | `Distributed(cluster, db, table[, key])` resolved from the live control-plane topology; one versioned IR expanded to one fragment per shard (`ch_cluster_distributed`, `ch_cluster_fragments`) |
| Remote read/write | real internode frames per fragment; principal namespace + `014` grant bits forwarded and never widened; sharding-key routing is FNV-1a-64 over the weighted map; per-shard durable-replica quorum (`ch_cluster_remote_read`, `ch_cluster_remote_write`, `ch_cluster_remote_write_failpoints`) |
| Merge | aggregate-state literals merged then emitted once; `ORDER BY`/`LIMIT` after the merge; widening type unification; a shard schema that cannot unify is `53 distributed_schema` (`ch_cluster_merge`) |
| Failure | one failed shard is a named `159` by default; an opt-in partial result is explicitly marked and logged, never silently truncated; cancel/retry policy per statement class (`ch_cluster_partial`, `ch_cluster_cancel`) |
| Replication | `ReplicatedMergeTree`/`ReplacingMergeTree` identity from live membership; checksummed resumable part transfer; append-only fsynced queue with lag and catch-up; read consistency `local`/`quorum`/`current_replica`; health/failover with named split-brain refusals (`ch_cluster_replicated_ddl`, `ch_cluster_part_transfer`, `ch_cluster_queue`, `ch_cluster_consistency`, `ch_cluster_failover`) |
| DDL | one relational plan carrying `DdlNode::on_cluster`, one `MSG_DISTRIBUTED_DDL` frame per target, durable per-shard status, idempotent replay (`ch_cluster_on_cluster`) |
| System | `system.replicas`, `system.replication_queue`, `system.distributed_ddl_queue`, `system.clusters` from live state, filtered per session namespace on every row (`ch_cluster_system`) |
| Accounting | one billable initial row per statement, fragment rows as detail, bounded in-flight shards per coordinator (`ch_cluster_accounting`) |

W4 limitations and deviations (each is a rung held back, not a silent fallback):

- **The harness is in-process `ClusterLab` over the real internode frames, not multi-process
  `spacestoraged`.** Each node is a real `ColumnarEngine` plus control plane and fabric endpoint in
  the test process; process isolation, port binding and restart of the shipped daemon are outside
  this wave.
- **Replication is driven by explicit `replication_tick` (and `replication_startup` after a
  restart), not a background scheduler.** Lag, catch-up and queue durability are real, but nothing
  ticks on its own.
- **A non-replicated table satisfies `read_consistency=quorum` with its single durable local
  replica.** Quorum is a product-level wait, not a second copy; only a replicated group has more
  than one replica to wait for.
- **`system.replicas` covers the documented live fields** (`is_leader`, `is_readonly`,
  `is_session_expired`, `absolute_delay`, `log_max_index`/`log_pointer`, `active_replicas`), not full
  ClickHouse column parity; the other three cluster `system.*` tables likewise expose the live fields
  the engine owns.
- **Not built in W4 (rows held at `INVESTIGATED`):** `GLOBAL JOIN` (`CH-SQL-016`/`CH-DIST-007` —
  `GLOBAL` parses, binds and lowers to `JoinNode { global }` and a single-node `GLOBAL` join is
  tested to match the plain join, but no shard-aware right-side broadcast exists, and `Join` is
  outside the distributed union/aggregate split, so a distributed `JOIN` refuses `48
  distributed_merge`); cross-node
  `FETCH PARTITION` (`CH-STORAGE-032` — the parser and sema accept the statement and only the
  same-store copy executes); insert deduplication identity (`CH-REPL-007` — queue/transfer
  idempotency is by part identity, never by insert identity, and no retention window exists);
  remote-resource cleanup on cancel beyond stopping the shard (`CH-DIST-017`); a statement-wide
  `ON CLUSTER` privilege check (`CH-SEC-007` — only per-shard grant propagation, `CH-SEC-008`, is
  proven); and an exported replication metrics surface (`CH-REPL-014` — depth and retries live in
  `system.replication_queue`).
- **`insert_quorum` applies to inserts through a `Distributed` table** (per-shard durable replica
  acks); a direct local `INSERT` into a replicated table is durable locally first and replicated by
  the tick.
- **No Keeper/ZooKeeper client is linked or contacted.** `system.zookeeper` is a named `48`, a grep
  for `zookeeper` across `crates/` returns only the `system.zookeeper` name/refusal and test
  assertions, and `Cargo.toml`/`Cargo.lock` carry no ZooKeeper crate.
- **Claim narrowed to the `ch-cluster` profile.** No W4 row is above `INTEGRATION TESTED`; there is
  no dedicated W4 fault-injection promotion (`ch_cluster_remote_write_failpoints` is evidence for
  `CH-DIST-004`, not a `FAULT TESTED` claim) and no differential ClickHouse run.

W5 gate (run 2026-12-08, twice):

```bash
cargo test -p spacestorage-conformance --features ch-surface   # twice: 740 passed / 0 failed each
bash scripts/check-w1-gate.sh                                 # OK (w1)
cargo run -q -p spacestorage-conformance --bin ch-matrix -- --check   # 386 rows, md/json parity
```

W5 landed views and dictionaries (`T192`–`T197`), the remaining `system.*` tables (`T198`), the
five consulted data-skipping index types (`T199`), view/dictionary `ALTER`/`DROP`/`RENAME` and
dependency refusal (`T201`), and the refusal hygiene that keeps every unbacked `system.*` name a
`48` (`T202`). The wave-close set advanced 16 rows to `INTEGRATION TESTED` and left the three
projection rows at `INVESTIGATED` with the refusal they actually prove.
*(Corrected 2026-12-11: the views/dictionary rows `CH-VIEWS-001/002/003/004/005/007/009`,
`CH-DICTS-001/002/004/010/011/012`, `CH-SQL-028/029/030`, `CH-ENGINES-016/017/025` and
`CH-SYSTEM-019` were left at `INVESTIGATED` at that close even though `T192`–`T197` were green;
the matrix bookkeeping pass advanced them to `INTEGRATION TESTED` against the same
`ch_surface_view`/`ch_surface_mv_*`/`ch_surface_dictionary_ddl`/`ch_surface_dictget`/
`ch_surface_dict_refresh` gates. `CH-VIEWS-010` stays `INVESTIGATED` as a design constraint, and
the `HASHED`/`CACHE`/`DIRECT`/`RANGE_HASHED`/complex-key layouts stay below `INTEGRATION TESTED`
because only the non-`FLAT` refusal is proven.)*

| Surface | Mount |
|---|---|
| System | `system.settings`/`functions` from the registries; `system.metrics`/`events`/`asynchronous_metrics` live per-tenant counters; `system.databases`/`parts_columns` from the live catalog and parts; `system.dictionaries` and `system.data_skipping_indices` from declared state; every row filtered by session namespace |
| Skipping indexes | `minmax`, `set`, `bloom_filter`, `tokenbf_v1`, `ngrambf_v1` declared per table, stored in a per-part `.sidx` sidecar (`CLX1`), and consulted by the scan prune for equality probes on indexed columns; an unconsulted type is `48` naming the type and declares nothing |
| Views/dictionaries | `DROP`/`RENAME` for `TABLE`/`VIEW`/`DICTIONARY`, `ALTER TABLE view MODIFY QUERY` (one catalog write, security model preserved), wrong-kind `48` by name, MV/dictionary source dependency refused `48` naming the dependent |
| Budget | skip-index builds are bounded by the one part-write path and admission controller (`T082`); no new thread pool |

W5 limitations and deviations:

- **Projections (`T200`) are refused, not built.** There is no projection part format and no
  optimizer that would select one, so `CREATE TABLE … PROJECTION` and every
  `ALTER TABLE … [ADD|DROP|MATERIALIZE|CLEAR] PROJECTION` are `48` naming `PROJECTION`, the
  refusal leaves no table or declaration behind, and `system.projections` refuses `48` instead of
  reporting an empty set. Matrix rows `CH-SQL-032`, `CH-SQL-034` and `CH-STORAGE-020` stay
  `INVESTIGATED` for that reason; the remainder is a real part format plus cost-based selection.
- **A skip index is a sidecar, not part footer metadata.** Each part carries `.sidx` bytes
  (`CLX1`); a missing or unreadable sidecar means "no prune", never a false negative, and a
  sidecar failure after the part publish is non-fatal. The declaration itself lives in the table
  settings (`spacestorage.index.*`) so `SHOW CREATE`/`system.data_skipping_indices` read one
  source.
- **Consultation is equality-only.** The prune adds probes for equality conjuncts on declared
  index columns outside the `ORDER BY` prefix; range conjuncts still rely on `minmax`/order-key
  pruning, so a `tokenbf_v1`/`ngrambf_v1` index claims substring matching only through those
  equality probes.
- **Text indexes only on string columns.** `tokenbf_v1`/`ngrambf_v1` on a non-`Utf8`/`Bytes`
  column are refused `48` naming the restriction, never silently built.
- **Normal views are handled at read time, not refused at drop time.** A materialized view or
  dictionary that sources a table refuses `DROP`/`RENAME` of that source by name; a normal view
  re-resolves its stored query and the next read reports the missing source as the ordinary `60`,
  matching ClickHouse. `ALTER DICTIONARY` has no product form and is `48` by name.
- **No W5 row is above `INTEGRATION TESTED`.** There is no W5 fault-injection promotion and no
  differential ClickHouse run; `CH-SYSTEM-022` stays `INVESTIGATED` because it proves a refusal.
- `T235` (crash matrix against the shipped daemon) was unchanged at W5; W6 landed this wave (see the W6
  section below) and W7 remains unstarted. *(Superseded: W7 and the `025` convergence pass closed
  `T235`; see the W7 residual above.)*

W6 gate (run 2026-12-08, twice: `ch-ui` on and the default feature set off):

```bash
cargo test -p spacestorage-conformance --features ch-ui   # 779 passed / 0 failed
cargo test -p spacestorage-conformance                    # 497 passed / 0 failed
bash scripts/check-w1-gate.sh                             # OK (w1)
cargo run -q -p spacestorage-conformance --bin ch-matrix -- --check   # 386 rows, md/json parity
```

W6 landed the ClickHouse admin console (`T204`–`T212`): catalog/table/column inspection, the SQL
editor with schema-aware completion and the real `EXPLAIN` plan, history and profile from
`system.query_log`, the data browser with insert/export, parts/partitions with authorized
`DETACH`/`ATTACH`/`DROP`, views and dictionaries with authorized `DROP`/`RELOAD`, the
cluster/replica panels, live merges/mutations/processes/metrics with authorized cancellation,
system-table browsing and a permissions panel that shows the caller's own `014` session and tenancy
role. The wave advanced 20 `CH-UI-*` rows to `INTEGRATION TESTED`; none is above that rung.

| Surface | Mount |
|---|---|
| Console shell | `crates/admin-ui` (`src/clickhouse/pages.rs`, `assets/ch-ui.js`, `ch-ui` feature); every panel API under `/v1/ch/*` |
| Panels | `crates/node/src/handler/clickhouse_ui/` over `execute_sql_async` on the caller's `SessionState` |
| Operations | `/v1/ch/operations/{cluster,activity,cancel}`, `/v1/ch/system`, `/v1/ch/permissions`; cancellation resolves the live `system.processes` row and flips its token (no `KILL QUERY`, which this build does not implement) |
| Bounds | `CH_UI_MAX_SYSTEM_ROWS` 1000 (default 200), `CH_UI_MAX_ACTIVITY_ROWS` 500 (default 200), refused by name |

W6 limitations and deviations:

- **Panels live in the node, not `admin-ui`.** The console shell is `crates/admin-ui`, but the panel
  services and routes are `crates/node/src/handler/clickhouse_ui/`. Declaring the engine
  (`columnar`/`chsql`/`handler-clickhouse`) dependencies in `spacestorage-admin-ui` broke the
  first-binary dependency walker, so `admin-ui` keeps only the `ch-ui`-gated section markup and the
  assets; the node owns the handlers and the `ch-ui` feature chain.
- **Cancellation this build can do.** `cancel_process` flips the statement's token through
  `SystemLogs::cancel`; `KILL QUERY` does not exist, so the panel offers only “cancel” on a live row.
  A cluster admin may cancel any row visible in the namespace, a tenant only its own login; an absent
  or already-finished id is a named `not_found`.
- **Permissions are not a grant table.** `system.grants|users|roles` are not built and answer `48` by
  name; the panel shows the caller's real `014` session bits and tenancy role and says so
  (`grant_source`/`grant_note`) instead of inventing grant rows.
- **Views/dictionaries are managed by their documented SQL.** The panel composes `DROP VIEW`,
  `DROP DICTIONARY` and `SYSTEM RELOAD DICTIONARY` through the SQL gate; creation stays in the editor.
  Indexes (`system.data_skipping_indices`) are inspect-only because the engine has no index DDL.
- **Virtual-`system` authorization fixed.** Before this wave a tenant session's `system.*` read was a
  blanket `497`, because the bridge authorized the literal database name `system`. `system` is
  assembled from and filtered by the session namespace (`FR-CH-231/234`), so the bridge and the sema
  read check now authorize that namespace. The history gate proves tenant/login isolation through the
  filters instead of the old blanket refusal (its `T206` assertion was updated accordingly).
- **`ColumnarEngine::flush` carries its database.** The former `database = None` lookup (the
  `T208` known limitation) is fixed: `flush(namespace, database, table)` is used by every caller and a
  `PARTITION BY` table outside `default` keeps its detach across a restart (`ch_ui_parts`).
  `system.merges`/`system.mutations` now follow the same `own_tables` namespace filter as `part_log`,
  which also required registering the real table in two live-registry tests.
- **No W6 row is above `INTEGRATION TESTED`.** There is no W6 fault-injection promotion or
  differential run against ClickHouse; the panels prove integration, not fault or compatibility.

### W7 — hardening, performance, compatibility (`ch-complete`)

**Status: W7 shipped.** The wave closed the full fault matrix (`T213`), recorded a reproducible
performance method and result (`T214`), completed the compatibility sweep (`T215`), resolved the
stock-client compression gap as a stated refusal (`T216`), versioned every durable artifact and
refused an incompatible upgrade (`T217`), added verified part-level backup/restore (`T218`),
health/degraded modes/authorized runbook hooks/encryption at rest (`T219`), the
error-taxonomy, secrets and audit sweep (`T220`), and the known-limitations ledger (`T221`/`T222`).

W7 gate (run 2026-12-09, twice):

The W7 evidence lives in four `ch-complete` binaries — `ch_complete_backup`, `ch_complete_operability`,
`ch_complete_errors` and `ch_complete_gate` — plus the wave gates carried forward from `T213`–`T217`.

```bash
cargo test -p spacestorage-conformance --features ch-complete   # 2476 passed / 0 failed, twice
bash scripts/check-w1-gate.sh                                   # OK (w1)
cargo test --workspace                                          # 2713 passed / 0 failed / 1 ignored
cargo run -q -p spacestorage-conformance --bin ch-matrix -- --check   # 386 rows, md/json/report parity
```

| Surface | Mount |
|---|---|
| Backup/restore | `crates/columnar/src/backup.rs`: `CBAK` v1 export/verify/restore with trailer written last, body CRC32, per-artifact size+CRC32, a footer manifest carrying the descriptor, and a staged install renamed whole; `part/rewrite.rs` re-binds a restored part's identity (header/footer + sealed blocks + sealed `.sidx`) when the target table id differs |
| Operability | `operability.rs`: `DegradedMode` (`ReadOnly`/`ReplicationPaused`/`DiskLow`), `NodeHealth`, a bounded `AuditLog` with closed fields, and a non-forgeable `RunbookAuthorization`; writes refuse `164`/`243` before acknowledgement, and a paused merge/replication scheduler really stops |
| Encryption at rest | `part/crypto.rs`: AES-256-GCM per `SSB1` block, AAD = `table_id ‖ len(part_name) ‖ part_name ‖ granule u32 ‖ column u16`, `FLAG_ENCRYPTED` in the part header, sealed `.sidx`; opt-in through `CREATE … SETTINGS SPACESTORAGE_ENCRYPTED = 1`; a missing cipher refuses the definition as `48 part_encryption` and a keyless read as `1000 decryption_unavailable`, a wrong key is `decryption_failed`, and neither yields plaintext or silently re-seals. The sealed unit is the block payload and the sidecar; the part's navigation metadata (per-granule min/max summaries, sorting-key index) stays cleartext — `contracts/part-format.md` §11 seals blocks only and W7 takes no format bump (`ch_complete_backup::an_encrypted_part_seals_the_block_payload_and_the_sidecar` pins that boundary) |
| Errors/secrets/audit | code+name taxonomy asserted from the executed path (`164`, `243`, `497`, `48`, `57`, `1000`), `logs::redact_query_text` scrubs credentials before `system.query_log`/`system.processes`, and DDL allow/deny, refusals and dictionary access leave one closed-field audit record |
| Ledger | `docs/milestones/009-full-product.md`, `docs/agent-context-graph.{md,json}`, `feature-matrix.{json,md}` and `compatibility-report.md` agree; every W7 row names a `ch_complete_*` gate or its boundary |

The W7 close advanced ten rows to `INTEGRATION TESTED` (encryption, audit, backup/restore,
degraded modes, operational controls, error taxonomy, performance method, and the three
non-regression rows); the compatibility report is now **297 implemented / 70
partial-with-deviation / 12 unsupported / 7 not-applicable** over 386 rows. *(The 277/90 split
recorded before the 2026-12-11 matrix bookkeeping pass under-claimed the views/dictionaries
surface; no row moved above `INTEGRATION TESTED`.)*

W7 deviations and residuals:

- **Stock-client compression stays a refusal.** `T216` did not implement LZ4/ZSTD; a non-zero
  `Query.compression` is `48` by name and a full stock-client Query frame is refused `62` at
  `client_info` with the byte offset. `CH-PROTO-007/008` stay `W7 / INVESTIGATED`.
- **Projections stay refusal-only** (`T200`): no projection part format or optimizer selection
  exists, so `CREATE PROJECTION` and every `ALTER … PROJECTION` are `48` by name.
- **No grant tables.** `system.grants/users/roles` are not built; audit records who/what/decision
  and dictionary reads stay at the tenancy boundary, not per-dictionary grants (`CH-SEC-005`).
- **The audit log is in-memory and bounded.** It survives a run, not a restart; a durable audit
  sink is not claimed.
- **Encryption seals block payloads, not part metadata.** Because `contracts/part-format.md` §11
  seals the `SSB1` payload and the `.sidx` sidecar and W7 adds no format bump, the per-granule
  min/max summaries and the sorting-key index still rest in cleartext. A value that is also a
  sorting key or the sole granule's min/max is therefore visible in the part file without the key.
  Closing that needs a sealed metadata region and a format version, which is not claimed here.
- **Backup scope is one analytical table.** `CBAK` v1 exports parts + `.sidx` for a single table;
  there is no cluster-wide or catalog backup, and encryption keys are supplied by the node config
  or `014` `KeyAuthority`, never stored in the backup.
- **The `T235` crash matrix runs against the built `spacestoraged` for all 18 seams it can
  reach, merge seams included.** `crates/spacestoraged/tests/ch_real_daemon_crash.rs` spawns
  `CARGO_BIN_EXE_spacestoraged --config …` (real config load, port bind, recovery-before-ready,
  `T132`–`T134` handler wiring), acknowledges rows over the ClickHouse HTTP port and delivers a
  `SIGKILL` inside the armed seam. S0–S8, S13/S14 and S15–S17 fire from a statement; S9–S12 fire
  from the `T082` scheduler's own `merge_once_in` tick (`T266`), armed only after four level-0
  parts exist so the crash lands inside a product merge. Each case restarts, waits for
  `/v1/health/ready`, asserts the boot order from the daemon's log, and reads: every
  acknowledged row exactly once, no invented rows, and a part set that covers exactly the
  acknowledged rows (the merged output *or* the inputs, never both). S12 additionally proves
  the publish precedes the input delete: the live part is the level-1 output and the four
  input files are gone from disk (boot reaps unreferenced parts with a zero grace), while a
  crash that deleted an input before publishing would have failed the row assertion. S11's
  durable-but-unpublished output is likewise not replayed at boot (no boot path consumes
  `ReplayOutcome::pending_merges`); the still-live inputs win and the output is reaped, which
  is safe and what the matrix asserts.
  `T069`'s in-process `ch_core_durability` matrix (S0–S17, `current_exe()`) is unchanged.
- **Differential parity is optional and unrun** (`CH-OPS-018` stays `NOT INVESTIGATED`): no
  ClickHouse binary exists in CI, so no parity or throughput number is claimed.

## Deferred (non-goals only)

Honest product non-goals — **not** `still_owed` slices:

- Invoicing / billing export pipelines (intent 16 money formula only)
- Full multi-process `spacestoraged` orchestration beyond in-process / live-TCP harnesses
- UI `/ui/*` polish beyond `014` SessionToken login (residual hardening)
- WAL kill→reboot **true `SIGKILL` mid-fsync / multi-drive snapshot** edges (client-content re-read beyond Redis is closed: PG Document Store, Cassandra, S3, WebDAV, MongoDB + Redis memory/multi-key edges via `wal_kill_reboot*` — clean shutdown + disk reopen, matching the Redis residual pattern; CH/OS/vector/ts keep their dedicated durability suites)
- Inventing new slice DoD debt
- Per-node `ControlPlane` auto-bootstrap on every membership start (mount helper + TCP proofs shipped; operator wiring may follow)

## Gates

```bash
cargo test -p spacestorage-conformance
# `023` search surface (the `os_*` suites are feature-gated):
cargo test -p spacestorage-conformance --features complete-product
cargo run -p spacestorage-search --bin os-capability-matrix -- --check
```

## Changelog

- **2026-12-12**: WAL kill→reboot client-content gates beyond Redis — `wal_kill_reboot{,_pg,_cassandra,_s3,_webdav,_mongodb}` plus Redis memory-mode non-survival and multi-key acked survival; shared `support/wal_reboot` helper. Residual narrowed to SIGKILL mid-fsync / multi-drive.
- **2026-09-27 Track 1**: live TCP openraft peer RPC default mount + conformance proofs
- **2026-09-27 Track 2**: production mounts for all seven later-not-first surfaces
- **2026-09-27 Track 3**: full-v1 quickstart + this tip milestone
- **2026-10-29**: conformance has no `first-binary`, `handlers-complete`, or `complete-product` features. The gate is `cargo test -p spacestorage-conformance`
- **2026-12-01 `specs/023-opensearch`**: Track 4 — native OpenSearch-compatible search engine, wire surface, ops/security, vector and TSDS projections, search Web UI, generated capability matrix (143 rows). Gate: `cargo test -p spacestorage-conformance --features complete-product` + `os-capability-matrix --check`
- **2026-12-05 `specs/025-clickhouse-analytics` (W2)**: Track 5 — SQL breadth, aggregation (deterministic parallel partitions + two-stage partial-state merge), joins, windows, subqueries, CTE/UNION, PREWHERE, optimizer/EXPLAIN, TTL, mutations, extra engines, system logs, DDL/partition atomicity, settings/params/batches, result cap. Gate: `cargo test -p spacestorage-conformance --features ch-analytics` run on and off + `ch-matrix --check`; 71 of 108 W2 rows advanced to `INTEGRATION TESTED`. `T143`/`T151` and the `AggregateFunction`/cross-node leg of `T144` deferred to W3/W4; no row above `INTEGRATION TESTED`.
- **2026-12-06 `specs/025-clickhouse-analytics` (W3)**: Track 5 — full type inventory (`Decimal*`, `Date32`/`DateTime64`, `Enum`, wide ints, `Float32`, `Bool`, `UUID`, IP, geo, `Nullable`, `LowCardinality`, `Array`/`Tuple`/`Map`/`Nested`, bounded `JSON`/`Variant`/`Dynamic`, aggregate states), one function registry, `XML`/`MsgPack` formats with named `48` refusal for the binary formats, per-column codecs, durable `ALTER … MODIFY COLUMN`. Gate: `cargo test -p spacestorage-conformance --features ch-types` twice (583 passed / 0 failed each), default (497 passed / 0 failed), `check-w1-gate.sh` OK, `ch-matrix --check` clean; 73 of 99 W3 rows advanced to `INTEGRATION TESTED`. `T143`/`T151` closed; `T144` cross-node leg stays W4; `T235` and `CH-STORAGE-028` stay deferred/`INVESTIGATED`; no row above `INTEGRATION TESTED`.
- **2026-12-07 `specs/025-clickhouse-analytics` (W4)**: Track 5 — live distributed planning and execution (`Distributed` from control-plane topology, one versioned IR expanded per shard, remote read/write with grant propagation, aggregate-state merge, partial failure, cancel/retry), product-native replication (`Replicated*` identity, checksummed resumable part transfer, durable queue with lag/catch-up, read consistency levels, health/failover with named split-brain refusals), `ON CLUSTER` DDL through the control plane, four live cluster `system.*` tables filtered per namespace, and once-per-node accounting with per-shard backpressure. Gate: `cargo test -p spacestorage-conformance --features ch-cluster` twice (678 passed / 0 failed each), default (497 passed / 0 failed), `check-w1-gate.sh` OK (w1, 496 passed / 0 failed), `ch-matrix --check` clean; 40 of 47 W4 rows advanced to `INTEGRATION TESTED`, 7 held at `INVESTIGATED` with the reason recorded. `T144` cross-node leg closed; in-process `ClusterLab` and tick-driven replication remain stated limitations; no row above `INTEGRATION TESTED`.
- **2026-12-08 `specs/025-clickhouse-analytics` (W5)**: Track 5 — views and dictionaries (`T192`–`T197`), remaining `system.*` tables with live per-tenant rows (`T198`), five consulted data-skipping index types in per-part sidecars with equality-probe pruning (`T199`), view/dictionary `ALTER`/`DROP`/`RENAME` with dependency refusal and durable catalog writes (`T201`), and unbacked `system.*` refusal hygiene (`T202`). Projections (`T200`) are refusal-only: no part format or optimizer selection exists, so creation and every `ALTER … PROJECTION` are `48` by name and `system.projections` refuses. Gate: `cargo test -p spacestorage-conformance --features ch-surface` twice (740 passed / 0 failed each), `check-w1-gate.sh` OK (w1), `ch-matrix --check` clean; 16 rows advanced to `INTEGRATION TESTED`, the three projection rows held at `INVESTIGATED`; no row above `INTEGRATION TESTED`. *(Corrected 2026-12-11: the views/dictionary rows were also held at `INVESTIGATED` at this close and were advanced later — see the W5 section.)*
