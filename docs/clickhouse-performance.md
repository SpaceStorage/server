# ClickHouse performance method and recorded result

**Feature**: `specs/025-clickhouse-analytics` — T214 (`FR-CH-277`, `SC-CH-014`, `NFR-CH-012`)  
**Gate**: `crates/conformance/tests/ch_complete_perf.rs`  
**Generated**: `spacestorage_conformance::ch_perf::render`; the gate replays the workload twice and compares the metrics to the table below, so the numbers cannot drift from the method  
**Regenerate**: `CH_PERF_WRITE_DOC=1 cargo test -p spacestorage-conformance --features ch-complete --test ch_complete_perf t214`

## 1. Method

One process, one engine root per replay, no background merge and no concurrent client. The gate builds the dataset from a pure generator, runs a fixed query set in a fixed order and records deterministic counters.

### 1.1 Dataset

- Schema: `CREATE TABLE perf (id UInt64, bucket UInt16, label String) ENGINE = MergeTree() ORDER BY id`
- Rows: **36000** in 4 `INSERT ... VALUES` statements of 9000 rows
- Parts: **4** (one per statement; the harness runs no merge)
- Granules: **8** at `index_granularity = 8192`
- Generator: `id = i`, `bucket = i % 1000`, `label = "k" + zero-padded (i % 5000)` for `i` in `0..36000`

### 1.2 Query set

| ID | Statement | Purpose |
| --- | --- | --- |
| P1 | `SELECT count(), sum(id) FROM perf` | full scan: every part and every granule |
| P2 | `SELECT count(), sum(id) FROM perf WHERE id >= 1000 AND id < 2000` | primary-key range: part pruning on a bounded interval |
| P3 | `SELECT bucket, count() FROM perf GROUP BY bucket ORDER BY bucket LIMIT 5` | hash aggregation over the whole dataset, then sort/limit |
| P4 | `SELECT count() FROM perf WHERE id = 7777` | single-row equality on the sort key |
| P5 | `SELECT id FROM perf ORDER BY id DESC LIMIT 3` | descending order with a small limit |
| P6 | `SELECT count() FROM perf WHERE label = 'k0007'` | unindexed string equality: no pruning is possible |

### 1.3 Metrics

| Metric | Meaning |
| --- | --- |
| `rows` | rows the statement returned |
| `parts_read` | parts the scan actually opened (`ColumnarReadCounters`) |
| `granules_read` | granules decoded, after key/index pruning |
| `rows_read` | rows decoded from those granules |
| `bytes_read` | encoded bytes decoded from those granules |
| `fingerprint` | FNV-1a over the canonical result cells (floats by bit pattern) |

Replay determinism is asserted: the gate runs the whole method in two independent engine roots and requires identical counters and fingerprints. The fingerprint makes a result change visible even when the row count does not move.

Reproduce with:

```
cargo test -p spacestorage-conformance --features ch-complete --test ch_complete_perf -- --nocapture
```

## 2. Hardware

Apple M4 Pro, 14 cores, 48 GiB RAM, macOS 27.2.1, rustc 1.98.1 (Homebrew), debug (`cargo test`) build, single process

This is the machine the numbers were recorded on. The counters are build- and platform-independent; the timings in §4 are not, and no other host is claimed.

## 3. Recorded result

| Query | rows | parts_read | granules_read | rows_read | bytes_read | fingerprint | observed ms |
| --- | --- | --- | --- | --- | --- | --- | --- |
| P1 | 1 | 4 | 8 | 36000 | 288256 | `e309d19479085282` | 9.465 |
| P2 | 1 | 1 | 1 | 8192 | 65568 | `b546e16fb054d848` | 4.312 |
| P3 | 5 | 4 | 8 | 36000 | 72256 | `b83bb3a346923470` | 19.239 |
| P4 | 1 | 1 | 1 | 8192 | 65568 | `42be7f1815d9b185` | 2.386 |
| P5 | 3 | 4 | 8 | 36000 | 288256 | `167f463b5e20ce04` | 13.737 |
| P6 | 1 | 4 | 8 | 36000 | 324256 | `9580ee184614f422` | 12.919 |

| Dataset | value |
| --- | --- |
| table | `perf` |
| rows | 36000 |
| parts | 4 |
| granules | 8 |

## 4. Timing observation (not a gate, not a capacity claim)

The `observed ms` column is one observation of the recording host, taken by the gate that produced this table. It is **not** asserted as a threshold and must not be quoted as throughput or latency of the product: the build is unoptimized, the machine is not a server, and there is no load, no concurrency and no warm-up control. A different host or build will differ.

## 5. Not measured

- **Throughput or latency under concurrent clients** — no load generator runs; the gate is single-client.
- **p50/p95/p99 latency** — one observation per query is not a distribution.
- **Memory high-water / peak RSS** — no allocator instrumentation is attached.
- **Disk throughput and fsync cost** — the durability path is exercised functionally by other gates, not timed here.
- **Compression ratio** — the recorded `bytes_read` is the encoded size, not a ratio against a source format.
- **Distributed/multi-shard queries** — the workload is single-node; `ch_cluster_*` gates prove behaviour, not performance.
- **Comparison against a real ClickHouse server** — no ClickHouse binary is run (`CH-OPS-018` stays `NOT INVESTIGATED`). No relative claim is made.

An unmeasured claim is not made anywhere in this document: every number above is either asserted by the gate (counters, fingerprint) or explicitly labelled an observation (§4).
