# Contract: observability

**Feature**: `specs/030-unified-commit-path` | **Plan phase**: 1 (counter), 10 (full set)

Three new series and three reused ones. Nothing is renamed, re-typed, or dropped (CC-007, FR-024). `/metrics` stays the unauthenticated admin scrape; no authentication, label allow-list, or export path changes.

`crates/observability/src/catalog.rs` is the single declaration point. A name that is not declared there has no HELP/TYPE and `help_for` returns `""`, so every series below is declared, and the declaration is pinned by a golden test.

---

## 1. New families

Declared in a new `COMMIT_FAMILIES` const and chained into `all_families()` (`crates/observability/src/catalog.rs:728`). A new const rather than an append to `SYSTEM_FAMILIES` or `REPLICATION_FAMILIES`: the frozen lists are enumerated by exact name in existing golden tests, and appending to one of them would either break that test for an unrelated reason or tempt a rename in place.

```rust
/// Unified commit path (`030`). Phase 1 records the first; phase 10 the other two.
pub const COMMIT_FAMILIES: &[FamilyMeta] = &[
    fam!(
        "spacestorage_catalog_put_uncommitted_total",
        Counter,
        "Catalog puts refused with commit_requires_async in a production process."
    ),
    fam!(
        "spacestorage_quorum_failures_total",
        Counter,
        "Commit and read attempts that failed to reach the requested quorum, by op and level."
    ),
    fam!(
        "spacestorage_commit_duration_seconds",
        Histogram,
        "Commit duration from request to the counted acknowledgement, by level and result."
    ),
];
```

| Name | Kind | Labels | Unit | Owner |
| --- | --- | --- | --- | --- |
| `spacestorage_catalog_put_uncommitted_total` | Counter | none | attempts | `crates/types/src/catalog.rs` |
| `spacestorage_quorum_failures_total` | Counter | `op`, `level` | failures | `crates/node/src/commit.rs` |
| `spacestorage_commit_duration_seconds` | Histogram | `level`, `result` | seconds | `crates/node/src/commit.rs` |

Buckets are `DURATION_BUCKETS` (`catalog.rs:20`) unchanged. No new bucket set: a commit that lands beyond `60.0` is a failure symptom already visible in `_count`/`_sum`, and a private bucket vector would make the three commit series non-comparable with `spacestorage_storage_write_duration_seconds`.

### 1.1 `spacestorage_catalog_put_uncommitted_total`

Incremented at the refusal site in `ContainerCatalog::put` / `put_mirrored` / `delete_row` when `production` is `true` and the call is not a committed insert. Emitted before the `TypeError::CommitRequiresAsync` return, so a refused call is always counted even if the caller discards the error.

No labels. A label would have to name the callsite, and a callsite name is exactly the kind of string that rots after the phase-2 conversion; the error itself carries the caller in its message and in the panic backtrace of a failing test. A single unlabelled series also keeps the acceptance assertion a scalar comparison.

**Absence is zero.** The catalog convention is that a family is absent until recorded, not zero-filled (`catalog.rs:15`). The acceptance assertion is therefore *"the series is absent from the scrape, or present with value `0`"*, and it is only meaningful next to a positive control: the phase-1 and phase-10 tests force one refused put in a production-configured process, assert the counter became `1`, then assert the matrix run leaves it absent-or-zero. Without the positive control, absence would pass vacuously and the assertion would prove nothing (see §5).

### 1.2 `spacestorage_quorum_failures_total`

Emitted from `NodeCommit::commit` and from the read path when the result is a quorum failure — `QuorumMiss`, `QuorumUnsatisfiable`, `PlacementUnsatisfiable`. One increment per failed client operation, not per failed peer: the misses are in the error, the counter counts operations.

Label values are closed sets, stringified in lowercase:

| Label | Allowed values |
| --- | --- |
| `op` | `write`, `read` |
| `level` | `one`, `local_one`, `two`, `quorum`, `all`, `acks_n` |

`QuorumLevel` (`crates/placement/src/quorum.rs:4`) has exactly these six variants, so the `level` label has six fixed values and no others. `Acks(n)` is bucketed to `acks_n` rather than labelled with `n`: `n` is client-supplied and would otherwise be unbounded cardinality, and the bucket is honest because the error message carries the exact count.

`op` has two values: `write` covers both `Put` and `Delete` (a delete is a put of a tombstone, and splitting them doubles the series for no diagnostic gain), and `read` covers `read_point`. Failure of `not_leader`, `expected_version_mismatch`, and `idempotency_conflict` is **not** counted here — none of them is a quorum failure, and the histogram's `result` label already separates them (§1.3).

The bounded set is therefore 2 × 6 = 12 labeled series, with `acks_n` collapsing any `Acks(n)`. The level label is the *requested* level, because that is what the client asked for and what the error names.

Peers who missed are not labels — a peer `NodeId` label multiplies the series by cluster size forever, and the peer list is already in the named error the client receives (FR-016). A timeout is a `QuorumMiss` with the slow peer in `misses`, not a separate series.

### 1.3 `spacestorage_commit_duration_seconds`

Observed once per `NodeCommit::commit` call, from entry to the point the counted acknowledgement is decided. Timer stops before the reply is rendered.

| Label | Allowed values |
| --- | --- |
| `level` | as §1.2 |
| `result` | `ok`, `quorum_miss`, `quorum_unsatisfiable`, `placement_unsatisfiable`, `expected_version_mismatch`, `idempotency_conflict`, `not_leader`, `commit_requires_async`, `error` |

`error` is the catch-all for an I/O or decode failure; it is last so a new named error is added beside it rather than silently bucketed into `ok`. Bound: 6 levels × 9 results = 54 labelled series, the largest addition in this contract, and acceptable because it is a histogram on the one operation every protocol surface performs and the label pair is what makes the commit latency curve readable per level.

`op_id_conflict` is deliberately **not** a `result` value. FR-006 makes the same `op_id` with the same body a success without an append, so the only producer is a client that reuses one `op_id` for two different bodies — a client bug with a named error, no latency meaning, and no SRE action attached to its rate. It stays visible in the returned error and in the node log; charting it would add a series whose only healthy value is zero.

No `protocol` label. A protocol label multiplies the matrix by six and every surface calls the same `commit`; per-surface attribution is available from `spacestorage_mongodb_command_seconds`, `spacestorage_comm_write_duration_seconds`, and the S3/PostgreSQL handler timings, which already carry their own surface identity.

---

## 2. Reused series (not renamed, not re-typed)

| Name | Kind | What changes | What does not |
| --- | --- | --- | --- |
| `spacestorage_replication_lag_seconds` (`catalog.rs:359`) | Gauge | producer now computes it as the difference between the local applied HLC and the greatest known HLC for the container | the name, kind, and unit |
| `spacestorage_storage_fsync_duration_seconds` (`catalog.rs:151`) | Histogram | becomes the timing for a durability-pool fsync, which is where it always belonged | the name, kind, and unit |
| `db_wal_fsync_total` (`catalog.rs:571` region) | Counter | untouched; still incremented by the engine's group-commit fsync | everything — it is in the frozen durability vector (`crates/observability/src/catalog.rs:806`) |
| `db_wal_fsync_duration_seconds` (`catalog.rs:571`) | Histogram | unchanged; still the engine-side WAL fsync timing | everything — it is in the frozen durability vector (`catalog.rs:806`) |

`spacestorage_replication_lag_seconds` is the FR-024 "replication lag as a difference between the applied HLC and the greatest known HLC". It is a non-negative gauge in seconds, computed from HLC wall-microsecond components, clamped at zero when the local clock reads ahead. It is absent until the node has seen a peer HLC for that container; absence means "not yet known", not "zero lag".

`db_wal_fsync_total`, `db_wal_bytes_total`, and the rest of the durability vector are untouched. The commit path calls the existing engine fsync, so they keep incrementing from the same place; nothing in this feature adds a second WAL or a second fsync site.

---

## 3. Where each series is emitted

| Series | Emitter | Registry access |
| --- | --- | --- |
| `spacestorage_catalog_put_uncommitted_total` | the refusal in `crates/types/src/catalog.rs` | the catalog holds no registry today, so the counter is a process-local `AtomicU64` on the catalog plus a `note_uncommitted_put` hook that `Node` wires to `registry().inc(..., help_for(...), n)` on the next scrape — the `015` compatibility-ceiling pattern (`COMPAT_FAMILIES`, `catalog.rs:416`) |
| `spacestorage_quorum_failures_total` | `NodeCommit` in `crates/node/src/commit.rs` | `node.metrics.registry().inc(name, labels, help_for(name), 1)` |
| `spacestorage_commit_duration_seconds` | `NodeCommit` in `crates/node/src/commit.rs` | `registry().observe(name, labels, help_for(name), seconds)` |
| `spacestorage_replication_lag_seconds` | the node's peer-HLC tracker, unchanged owner | as today |
| fsync timings | the storage engine durability pool, unchanged owner | as today |

The `registry().inc(...)` / `help_for(...)` call shape is the existing one (`crates/node/src/replica_plan.rs:639` `record_copy_key`). The `LabelSet` is built per call with `insert` and the `let _ =` idiom already used there, so an over-long label value drops the label instead of panicking in a request path.

The catalog counter staying process-local until scrape is deliberate: `ContainerCatalog` must not gain a registry handle or a metrics dependency, because it is constructed in every unit test and in `no_std`-adjacent type tests. The atomic is the whole coupling.

---

## 4. What is deliberately not added

- **No per-peer metric.** Peer misses are error payload and log lines, not series. A `peer` label on a quorum counter is unbounded cardinality that outlives the incident.
- **No `container` or `namespace` label on commit timing.** A per-container histogram at 54 × containers is a billing-grade series, not an SRE one, and `BILLING_FAMILIES` owns that axis.
- **No uncommitted-*write* counter.** The refusal counter measures the bug class the feature exists to remove; a counter of successful uncommitted writes would have no legitimate nonzero value and nothing to assert.
- **No restore counter.** Restore already reports through `db_wal_replay_duration_seconds`, `db_recovery_total`, and the startup log; the new restore test asserts content on a fresh data directory, not a metric.
- **No series dropped, renamed, or re-typed**, including the two aliases `spacestorage_node_ready` / `spacestorage_node_state` (`catalog.rs:83`, `:93`).

---

## 5. Tests that pin this contract

| Test | Location | Asserts |
| --- | --- | --- |
| `the_commit_family_is_the_declared_three` | `crates/observability/src/catalog.rs` (unit) | `COMMIT_FAMILIES` is exactly the three names above, with exactly these `SampleKind`s, in this order — a rename or re-type fails |
| `the_commit_families_are_additive_and_unique` | same | none of the three collides with any frozen family, and `all_families()` has no duplicate |
| `an_uncommitted_put_in_a_production_process_is_counted` | `crates/types/src/catalog.rs` (unit) | positive control: one refused put moves the atomic from 0 to 1 |
| `the_matrix_leaves_no_uncommitted_put` | `crates/conformance/tests/commit_path_guard.rs` | after ingest append, syslog append, job-driver materialization, and a dual-write, the counter is absent-or-zero (FR-023, SC-007) |
| `a_two_of_three_quorum_failure_is_counted_with_its_level` | `crates/spacestoraged/tests/operational_cluster_commit.rs` | the US5/SC-002 scenario: kill two of three, write at `TWO` on the survivor → `spacestorage_quorum_failures_total{op="write",level="two"}` is ≥ 1 and `{level="quorum"}` is absent. The optional `ALL` case is a **separate** test, `an_all_request_on_a_mixed_set_is_counted_as_all` (kill nothing; RF 3 with one memory replica, request `ALL` → `{level="all"}` ≥ 1), so the two never share a name or a counter assertion |
| `a_successful_commit_observes_its_duration_once` | `crates/node/src/commit.rs` (unit) | one observation per call, `result="ok"`, `level` equal to the requested level |
| `the_fsync_timing_still_moves` | `crates/spacestoraged/tests/operational_cluster_commit.rs` | `db_wal_fsync_total` (`crates/storage/src/metrics.rs:35`, labels `node`/`drive`) increases by ≥ 1 across a `TWO` commit, and `db_wal_fsync_duration_seconds` is still declared in the frozen durability vector (`crates/observability/src/catalog.rs:806`) |

The scrape assertion reads the same text `/metrics` prints, so a series that exists in the registry but not in the exposition (a missing HELP/TYPE registration) fails there rather than passing silently.
