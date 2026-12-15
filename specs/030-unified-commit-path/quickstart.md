# Quickstart: verifying the unified commit path

**Feature**: `specs/030-unified-commit-path` | **Working directory**: `server/` (the Cargo workspace root)

Everything here runs against real processes on loopback. No Docker, no external service, no network egress. The process tests are `#![cfg(unix)]`, allocate ephemeral ports, and serialize on a process-wide mutex, so `--test-threads` can stay at the default.

Run every command from `server/`. `CARGO_BIN_EXE_spacestoraged` is set by Cargo for the `spacestoraged` test target, so the cluster harness spawns the freshly built daemon without a manual `PATH` step.

---

## 0. Build once

```bash
cargo build -p spacestoraged -p spacestorage
```

A debug build is what the tests spawn. Do this before the first process test: the harness fails loudly on a missing binary, but a stale binary is the classic cause of "the fix is not in".

---

## 1. Contract and unit loop (phase 0–2)

Fast, no processes. This is the loop to run while editing the trait, the catalog, and `NodeCommit`.

```bash
cargo test -p spacestorage-commit
cargo test -p spacestorage-types catalog
cargo test -p spacestorage-node commit
cargo test -p spacestorage-observability catalog
```

Expected:

| Check | Passes when |
| --- | --- |
| `spacestorage-commit` | the DTOs round-trip through `serde` and the stub `CommitService` compiles against the trait — no `NodeCommit` in this crate |
| `spacestorage-types` `catalog` | a `production` catalog refuses `put`/`put_mirrored`/`delete_row` with `commit_requires_async` and leaves `rows` unchanged; `put_committed` inserts; `replace_rows` demands the `RowMaterialization` marker; the refused-put atomic went 0 → 1 |
| `spacestorage-node` `commit` | one `op_id` per call reused across both replica attempts; `QuorumMiss` carries the misses; `PlacementUnsatisfiable` dials nothing; one duration observation per call |
| `spacestorage-observability` `catalog` | `COMMIT_FAMILIES` is exactly the three declared names with their kinds; nothing collides with a frozen family |

---

## 2. One-surface acceptance: Redis, three processes

The smallest end-to-end proof that a client success reply follows a real quorum and a survivor does not resurrect a local-only write.

```bash
cargo test -p spacestoraged --test operational_cluster_commit -- --nocapture
```

In phase 4 this file holds only the Redis test; phases 5–9 append one test per surface. The Redis test must, in this order — the shape of spec US1/SC-001:

1. boot three daemons (`Cluster::spawn_all`, `wait_ready` on each),
2. `SET probe one` on node **A**, the accepting process, with the daemon's `query_defaults.write_quorum` set to `TWO` by the harness config (`support::cluster.rs:716` writes `query_defaults`) → `+OK`. The level is the client's requested level, not an implicit `ONE`.
3. `Cluster::sigkill` **A — the process that accepted the write**, leaving B and C alive,
4. `GET probe` on **B** at `QUORUM` (`support::redis::get_with_consistency(addr, "probe", "quorum")`, the same protocol, a different survivor) → the exact bytes. Two of three are alive and both hold the committed version, so this must succeed; it is the read that proves the write was replicated before the ack, not fsynced locally on A,
5. `GET` of a key that was **refused** on A while it was alone (issue the `SET` with two dead first, or use a separate key) at a level above what remains → a **named quorum error** carrying level, counted acks, and the silent peers, never the local bytes,
6. `Cluster::restart` A, `wait_ready`, then `GET probe` on A at `ONE` → the same bytes, and the refused key → absent.

Steps 3–4 are the acceptance pair: killing the acceptor and reading the key from a survivor is SC-001, and it fails on today's code because `SET` acknowledges a local WAL append and no replica holds the value. Step 5 is the negative half: a write that never reached quorum is never readable as if it had.

Failure signatures and what they mean:

| Symptom | Likely cause |
| --- | --- |
| test hangs in `wait_ready`, `panic_with_logs` prints the daemon log | the daemon did not boot; usually a config field the harness writes and the daemon no longer accepts |
| `SET` returns `+OK` while two of three are dead | the level resolution still uses a local/in-process replica count, or `store_entry` was converted without the coordinator |
| `GET` on B after killing A returns `nil` or stale bytes | the write was local-only on A — check the `store_entry`/`delete_entry` single encode point and that the ack waited for the commit |
| quorum error has no `level`/`acks`/`misses` | the error is rendered from a constant instead of the counted result (FR-015/FR-016) |
| a survivor returns a key that was never acknowledged | the restore or the survivor read is replaying a local append as committed (SC-006) |

---

## 3. Six-surface matrix (phase 4–8)

Same file, one test per surface, so a failure names the surface:

```bash
cargo test -p spacestoraged --test operational_cluster_commit -- --nocapture three_process_redis
cargo test -p spacestoraged --test operational_cluster_commit -- --nocapture three_process_postgresql
cargo test -p spacestoraged --test operational_cluster_commit -- --nocapture three_process_cassandra
cargo test -p spacestoraged --test operational_cluster_commit -- --nocapture three_process_s3
cargo test -p spacestoraged --test operational_cluster_commit -- --nocapture three_process_webdav
cargo test -p spacestoraged --test operational_cluster_commit -- --nocapture three_process_mongodb
```

Each surface test repeats the §2 shape with that surface's own wire construct and its own reported-level field:

| Surface | Write on A at `TWO` | Replication proof (kill A, read on B at `QUORUM`) | Level reported |
| --- | --- | --- | --- |
| PostgreSQL | `INSERT INTO demo.t VALUES (…)` | `SELECT` on B under `spacestorage.read_consistency='quorum'` | row present; `INSERT 0 1` only after commit |
| Cassandra | `INSERT …` at `CONSISTENCY TWO` | `SELECT` on B at `QUORUM` | row present; `void` / `[applied]` |
| S3 | `PUT` with `X-SpaceStorage-Quorum: TWO` | `GET` on B with `X-SpaceStorage-Quorum: QUORUM` | `X-SpaceStorage-Applied-Quorum` |
| WebDAV | `PUT` + `X-SpaceStorage-Quorum: TWO` | `GET` on B with `X-SpaceStorage-Quorum: QUORUM` | `X-SpaceStorage-Applied-Quorum` |
| MongoDB | `insert` with `writeConcern: {w:2}` | `find` on B with `readConcern: {level:"majority"}` | `effective w` in the reply, no `writeConcernError` |

The kill target is the **accepting process A** on every row, not "the two replicas": SC-001 is that a survivor serves what A acknowledged. Each row then repeats §2's negative half — a write attempted while A is alone with two dead must be refused, and must not be readable afterwards.

`three_process_s3` and `three_process_webdav` share `object_layer`, so a failure in one usually reproduces in the other; run both anyway, because the header is rendered in two places.

---

## 4. Definitions and placement (phase 3)

```bash
cargo test -p spacestoraged --test operational_cluster_definitions -- --nocapture
```

Proves: a container definition and its generation-1 placement arrive in one `UpsertContainer` fold; a container with no placement row is `PlacementUnsatisfiable` rather than falling back to `demo/redis`; a restart re-reads both from the cluster log.

The last one is the point. `pin_replicas` still has a `demo/redis` fallback in `crates/node/src/quorum.rs:230` today; after phase 3 the fallback (`:261`–`:288`) is deleted, and the only way to pass is a committed placement.

---

## 5. Restore onto a fresh data directory (phase 10)

```bash
cargo test -p spacestoraged --test operational_cluster_restore -- --nocapture
```

Writes acknowledged content on one cluster, tears it down, then restores into a **new empty** data directory from the durable media and WAL. Asserts the acknowledged keys are present with their exact bytes and that a memory-mode container is empty. A restore that "succeeds" by reading the old data directory in place fails this test by construction — the harness points the restored node at a `tempfile::tempdir()` it created.

---

## 6. Conformance gate

```bash
cargo test -p spacestorage-conformance --features complete-product
cargo test -p spacestorage-conformance --test commit_path_guard
```

`complete-product` is the merge gate for the active profile; it must be green before any milestone claim. `commit_path_guard` is the anti-regression test this feature adds:

- after an ingest append, a syslog append, a job-driver materialization, and a dual-write, `spacestorage_catalog_put_uncommitted_total` is absent-or-zero (FR-023, SC-007);
- the positive control (§1) proved that counter can move, so absence is meaningful;
- a grep-level assertion that no handler still owns a private durable hook, fan-out, or in-process replica set (FR-018) — the named symbols are `DurablePutHook`, `WriteQuorum`, `LIVE_REPLICAS`, `LIVE: u32 = 1`, and `session_read_quorum_met`, none of which may remain on a converted path.

---

## 7. Metrics spot-check

```bash
curl -s http://127.0.0.1:<admin-http-port>/metrics | grep -E 'spacestorage_(catalog_put_uncommitted_total|quorum_failures_total|commit_duration_seconds|replication_lag_seconds)'
```

Expected on a healthy three-node cluster after §2:

- `spacestorage_catalog_put_uncommitted_total` **absent** (the catalog convention is absent-until-recorded, so a `0` scrape line is not required);
- `spacestorage_quorum_failures_total{op="write",level="two"}` **present and ≥ 1** after the deliberate two-of-three kill at `TWO`, and `{level="quorum"}` **absent** for that scenario;
- `spacestorage_commit_duration_seconds_count{level="two",result="ok"}` present and ≥ 1 (the histogram observes commits, and §2 commits at `TWO`);
- `spacestorage_replication_lag_seconds` present after the first peer HLC is seen, absent before.

A series that appears in Prometheus but has no `# HELP`/`# TYPE` line means the name is missing from `crates/observability/src/catalog.rs` — `help_for` returned `""`.

---

## 8. Manual kill/read recipe

For debugging a failing process test without editing it. Run the Redis test with `--nocapture` so the harness prints each node's data directory and ports, then work against the live cluster in a second shell:

```bash
# A's Redis port as printed by the harness, e.g. 127.0.0.1:52344
redis-cli -h 127.0.0.1 -p <port-A> SET probe one

# kill A, the process that accepted the write
pgrep -fl 'spacestoraged --config'
kill -9 <pid-A>

# SC-001: a survivor must serve the acknowledged key at QUORUM
redis-cli -h 127.0.0.1 -p <port-B> CONFIG SET read_quorum quorum
redis-cli -h 127.0.0.1 -p <port-B> GET probe
```

`GET probe` on B must return `one` — that is the replication proof. For the negative half, keep A alive and kill **B and C** instead, then repeat `SET` on A: it must return a `-ERR`-shaped named quorum error, and a later `GET probe` must not return the refused value. `redis-cli` displays the error text verbatim, which is the quickest way to check that the level, counted acks, and silent peers are all in the message rather than a generic failure.

To bring a killed node back by hand, start the same config path with the same data directory:

```bash
<target/debug/spacestoraged> --config <node-config-path>
```

That is exactly what `Cluster::restart` does, including the short wait for the killed listener to release its port.

---

## 9. Full pass before claiming a milestone

```bash
cargo build -p spacestoraged -p spacestorage
cargo test -p spacestorage-commit -p spacestorage-types -p spacestorage-node -p spacestorage-observability
cargo test -p spacestoraged --test operational_cluster_commit
cargo test -p spacestoraged --test operational_cluster_definitions
cargo test -p spacestoraged --test operational_cluster_restore
cargo test -p spacestorage-conformance --test commit_path_guard
cargo test -p spacestorage-conformance --features complete-product
```

The first useful result is available at the end of phase 3 (one surface converted, definitions and placement committed). The full matrix is green only at the end of phase 8, and the milestone claim additionally needs phase 9 (idempotency, `expected`) and phase 10 (guard, metrics, restore).

---

## 10. Known limitations this quickstart does not remove

- **Scans can be stale.** `SCAN`, `KEYS`, `HSCAN`, `SSCAN`, `ZSCAN`, `LIST`, `PROPFIND Depth: infinity`, and any `SELECT` without a primary-key equality read local state. They report no level. This is FR-014 and is documented per protocol, not fixed here.
- **Whole-key last-writer-wins is the interim for mutable collections.** Two concurrent appends to the same list/hash/set/stream key can lose one. Key-level leadership is committed metadata and a non-leader refuses by name, but routing is not live in this delivery, so the result is reported as `LwwInterim` and never as two durable acknowledgements (FR-026).
- **Four engines report no quorum at all** — ClickHouse, OpenSearch, vector, timeseries — by design (FR-020/FR-025). They are not acceptance surfaces and must not be used to demonstrate the feature.
- **MongoDB has no idempotent retry.** `lsid`/`txnNumber` are refused by name; a retried `insert` can therefore duplicate. That is FR-008's documented gap on that surface.
- **`TWO` is not `ONE`.** A failed two-replica commit is a named error; nothing in this feature retries at a lower level, so a test that "passes" after a downgrade is a bug in the test.
