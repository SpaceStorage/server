# Regression fence — `021` time-series engine (T211 / T226)

Result of the `021` regression fence: the pre-existing `017` (Redis), `019`
(S3), `020` (vector), first-binary, handlers-absent, compat-wire and PostgreSQL
suites are unchanged by this feature. Pre-existing failures are named with their
baseline status; nothing here is claimed green.

- **Host:** `mac2925` (macOS, 48 GiB RAM)
- **Toolchain:** `rustc 1.98.1 (48a229cea 2026-09-01) (Homebrew)`
- **Tree:** working tree of commit `5e36c49` (no commit made by the agent)
- **Date (UTC):** `2026-11-29T19:22:24Z`
- **Profile:** `debug` (workspace `[profile.dev]` with `incremental = false`,
  `debug = 1`); the T217 release measurement below uses `cargo test --release`.

## Commands

```bash
# Fence, complete-product profile (017 Redis compiles to zero cases here)
cargo test -p spacestorage-conformance --features complete-product \
  --test compat_wire_handlers_complete --test dialect_pg --test dialect_redis \
  --test dialect_s3_auth_foundation --test dialect_s3_isolation \
  --test dialect_s3_limits --test dialect_s3_multipart --test dialect_s3_ops \
  --test dialect_s3_perf --test dialect_s3_query_options \
  --test dialect_s3_semantics --test dialect_s3_sigv4 \
  --test dialect_s3_unsupported --test first_binary --test handlers_absent \
  --test redis_binary_safety --test redis_bitmap_hll \
  --test redis_capability_walk --test redis_collections --test redis_info \
  --test redis_limits --test redis_not_supported --test redis_quickstart \
  --test redis_streams --test redis_txn_pubsub --test vector_ceilings \
  --test vector_collection_mgmt --test vector_distributed \
  --test vector_durability --test vector_extension_isolation \
  --test vector_filter --test vector_lifecycle --test vector_matrix_audit \
  --test vector_nearest --test vector_observability \
  --test vector_out_of_scope --test vector_protocols --test vector_query_api \
  --no-fail-fast

# 017 Redis cases are `redis-dialect`-gated (the feature implies complete-product)
cargo test -p spacestorage-conformance --features redis-dialect \
  --test dialect_redis --test redis_binary_safety --test redis_bitmap_hll \
  --test redis_capability_walk --test redis_collections --test redis_info \
  --test redis_limits --test redis_not_supported --test redis_quickstart \
  --test redis_streams --test redis_txn_pubsub --no-fail-fast

# The `021` quality gate under both build profiles (T225)
cargo test -p spacestorage-conformance --features complete-product \
  --test ts_observability -- --exact t217_the_pinned_numeric_ceilings_hold --nocapture
cargo test -p spacestorage-conformance --features complete-product --release \
  --test ts_observability -- --exact t217_the_pinned_numeric_ceilings_hold --nocapture

# Merge gate (T220)
cargo test -p spacestorage-conformance --features complete-product --no-fail-fast
```

Both fence runs still exit `1` only because of the pre-existing failures below;
the Redis run exits `0`.

## Results

### `020` vector (`vector_*`) — unchanged, 163 passed / 0 failed

| Module | Passed |
|--------|--------|
| `vector_ceilings` | 11 |
| `vector_collection_mgmt` | 14 |
| `vector_distributed` | 14 |
| `vector_durability` | 3 |
| `vector_extension_isolation` | 2 |
| `vector_filter` | 12 |
| `vector_lifecycle` | 15 |
| `vector_matrix_audit` | 14 |
| `vector_nearest` | 18 |
| `vector_observability` | 13 |
| `vector_out_of_scope` | 10 |
| `vector_protocols` | 21 |
| `vector_query_api` | 16 |

### `019` S3 (`dialect_s3_*`) — unchanged, 134 passed / 0 failed

| Module | Passed |
|--------|--------|
| `dialect_s3_auth_foundation` | 11 |
| `dialect_s3_isolation` | 11 |
| `dialect_s3_limits` | 11 |
| `dialect_s3_multipart` | 17 |
| `dialect_s3_ops` | 22 |
| `dialect_s3_perf` | 11 |
| `dialect_s3_query_options` | 10 |
| `dialect_s3_semantics` | 13 |
| `dialect_s3_sigv4` | 19 |
| `dialect_s3_unsupported` | 9 |

### `017` Redis (`dialect_redis`, `redis_*`) — unchanged, 158 passed / 0 failed

`--features complete-product` compiles these modules to zero cases
(`#![cfg(feature = "redis-dialect")]`); the numbers below are the
`--features redis-dialect` run.

| Module | Passed |
|--------|--------|
| `dialect_redis` | 3 |
| `redis_binary_safety` | 10 |
| `redis_bitmap_hll` | 18 |
| `redis_capability_walk` | 10 |
| `redis_collections` | 16 |
| `redis_info` | 17 |
| `redis_limits` | 15 |
| `redis_not_supported` | 11 |
| `redis_quickstart` | 20 |
| `redis_streams` | 22 |
| `redis_txn_pubsub` | 16 |

### `021` time-series (`ts_*`) — 190 passed / 0 failed

| Module | Passed |
|--------|--------|
| `ts_admin_lifecycle` | 13 |
| `ts_append_range` | 16 |
| `ts_distributed` | 13 |
| `ts_durability` | 12 |
| `ts_extension_isolation` | 3 |
| `ts_histograms_exemplars` | 11 |
| `ts_matrix_audit` | 13 |
| `ts_observability` | 12 (includes T217, green in both profiles) |
| `ts_out_of_scope` | 19 |
| `ts_prometheus` | 23 |
| `ts_protocols` | 18 |
| `ts_rollups_dedup_ooo` | 19 |
| `ts_routing_staleness_bounds` | 18 |

### First binary, handlers absent, compat wire, PostgreSQL

| Module | Result | Note |
|--------|--------|------|
| `first_binary` | 5 passed / **1 failed** | pre-existing `g2_three_node_join_write_quorum_two`, see below |
| `handlers_absent` | 2 passed / 0 failed | |
| `compat_wire_handlers_complete` | 10 passed / **1 failed** | pre-existing `wire_s3_sigv4_must_put_get_versioning_must_not`, see below |
| `dialect_pg` | 2 passed / 0 failed | |

## Pre-existing failures (baseline, not `021`)

None is in a time-series assertion, and none mentions a `021` type, name or code
path. All three were already failing before this phase's work and are recorded,
not fixed, here.

1. `first_binary::g2_three_node_join_write_quorum_two` — panics at
   `crates/conformance/tests/first_binary.rs:85`:

   ```text
   assertion `left == right` failed
     left: ["b", "c"]
    right: ["a", "b", "c"]
   ```

2. `_smoke_boot::smoke_boot_three` — panics at
   `crates/conformance/tests/_smoke_boot.rs:42`:

   ```text
   members a=["db-a", "db-b", "db-c"] b=["db-a", "db-b", "db-c"] c=["db-a", "db-b", "db-c"]
   az=["b", "c"]
   assertion `left == right` failed
     left: ["b", "c"]
    right: ["a", "b", "c"]
   ```

3. `compat_wire_handlers_complete::wire_s3_sigv4_must_put_get_versioning_must_not`
   — panics at `crates/conformance/tests/compat_wire_handlers_complete.rs:894`:

   ```text
   GET / MUST ListBuckets, not GetObject: HTTP/1.1 403 Forbidden
   x-amz-request-id: 0000000000000001
   ...
   ```

Baseline status: **failing before this feature and still failing**. The fence
does not claim these suites green; it claims no *new* failure and no time-series
behaviour leakage into them.

## Excluded from this fence

- `cargo check --workspace --all-targets` has a pre-existing
  `spacestorage-tenancy` test-import error (`TenancyError` not in scope); the
  fence uses `cargo test`, not that command.

## Full merge gate (T220/T226)

```bash
cargo test -p spacestorage-conformance --features complete-product --no-fail-fast
```

- **112 test binaries, 776 passed, 3 failed, 0 ignored.** Exit `101`.
- **All three failures are the pre-existing reds named above**
  (`g2_three_node_join_write_quorum_two`, `smoke_boot_three`,
  `wire_s3_sigv4_must_put_get_versioning_must_not`); no `ts_*` case failed and
  no new failure appeared.
- **`ts_observability::t217_the_pinned_numeric_ceilings_hold` is green** in this
  run. Measured on `mac2925`, printed by the gate:

  ```text
  profile=dev
  ingest=301234 samples/s      (ceiling >= 50,000)   PASS
  range_p95=20.9 ms            (ceiling <= 250 ms)   PASS
  aggregate_p95=426.5 ms       (ceiling <= 500 ms dev) PASS
  compaction=25.4 MB/s         (ceiling >= 20 MB/s)  PASS
  worker_stall=3 ms            (ceiling <= 50 ms)    PASS
  fixture_rss=16 MiB           (subtracted apparatus)
  memory_rss=302 MiB           (ceiling <= 320 MiB)  PASS
  persistent_rss=290 MiB
  memory/persistent=1.04x      (ceiling <= 1.15x)    PASS
  ```

  Optimized run (same fixture, `cargo test --release`):

  ```text
  profile=release
  ingest=501832 samples/s      (ceiling >= 50,000)   PASS
  range_p95=2.2 ms             (ceiling <= 250 ms)   PASS
  aggregate_p95=33.7 ms        (ceiling <= 400 ms)   PASS
  compaction=235.5 MB/s        (ceiling >= 20 MB/s)  PASS
  worker_stall=2 ms            (ceiling <= 50 ms)    PASS
  fixture_rss=15 MiB
  memory_rss=301 MiB           (ceiling <= 320 MiB)  PASS
  persistent_rss=308 MiB
  memory/persistent=0.98x      (ceiling <= 1.15x)    PASS
  ```

  The ceilings and their derivation are recorded in
  `specs/021-timeseries-engine/tasks.md` §Pinned numeric ceilings and in the
  capability table's honest notes (T224/T225).

The merge-gate checkpoint ("every `ts_*` module runs live and green") is
therefore **met**: all thirteen `ts_*` modules run live and green, including the
T217 performance gate in both build profiles. The only reds are the three
pre-existing non-time-series failures recorded above.
