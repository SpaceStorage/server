# Contract — Cargo features, conformance profiles, and W1 gates

**Feature**: `specs/025-clickhouse-analytics` | **W0/W1** | **Date**: 2026-12-03
**Normative for**: FR-CH-001/024/025, FR-CH-260–268 (refusal honesty), FR-CH-273–275 (non-regression), SC-CH-001/002/006/010/011/012/013, Q2.

## 1. Feature graph

```text
release-profile:
  ch-core       = ["spacestorage-config/ch-core"]
  ch-analytics  = ["ch-core"]
  ch-types      = ["ch-analytics"]
  ch-cluster    = ["ch-types"]
  ch-surface    = ["ch-cluster"]
  ch-ui         = ["ch-surface"]
  ch-complete   = ["ch-ui"]

config:
  ch-core = []            # parses/validates the `clickhouse { }` block; no engine linkage
  … one feature per wave, each including the previous …

handler-clickhouse:
  clickhouse = ["dep:spacestorage-chsql", "dep:spacestorage-columnar"]
  ch-failpoints = ["spacestorage-columnar/ch-failpoints"]

node:
  clickhouse = ["spacestorage-handler-clickhouse/clickhouse"]
  ch-failpoints = ["spacestorage-handler-clickhouse/ch-failpoints"]

spacestoraged:                       # binary feature so `--features clickhouse` works
  clickhouse = ["spacestorage-node/clickhouse"]
  ch-failpoints = ["spacestorage-node/ch-failpoints"]

columnar:
  ch-core = []            # the crate is always built; this gates the conformance-facing helpers
  ch-failpoints = []      # see §6
```

`crates/chsql` and `crates/columnar` are **workspace members** and **not** `default-members`, exactly
like `crates/timeseries` and `crates/search` (`Cargo.toml:41-58`). Their unit tests therefore run in
`cargo test --workspace`, but `cargo build -p spacestorage-node` without `clickhouse` does not link
them.

The conformance crate keeps **non-optional dev-dependencies** on both crates and forwards each
`ch-*` feature to the handler and node:

```toml
[features]
ch-core = [
  "spacestorage-release-profile/ch-core",
  "spacestorage-handler-clickhouse/clickhouse",
  "spacestorage-node/clickhouse",
]
ch-analytics = ["ch-core", "spacestorage-release-profile/ch-analytics"]
# … ch-types, ch-cluster, ch-surface, ch-ui, ch-complete follow the same shape
```

This is the one deviation from Q2's "test binaries only" wording, recorded in `plan.md` Complexity
Tracking: a test binary cannot drive a handler that was compiled without the front end, and
SC-CH-001/002 require the real handlers.

## 2. Link isolation

| Build | Must link `chsql`/`columnar` | Assertion |
|---|---|---|
| `cargo build -p spacestorage-node` (default features) | no | `scripts/check-ch-isolation.sh` greps `cargo tree -p spacestorage-node -e normal` |
| `cargo build -p spacestorage-node --features clickhouse` | yes | same script, positive case |
| `cargo test -p spacestorage-conformance` (no `ch-*`) | dev-deps only | the crate graph of the **node** binary is asserted, not the test crate |
| `cargo test -p spacestorage-conformance --features ch-core` | yes | positive case |

`scripts/check-ch-isolation.sh` is new (W0) and runs in CI; it fails if `spacestorage-chsql` or
`spacestorage-columnar` appears in the default node graph, or if `spacestorage-query` depends on
either.

With `ch-*` off:

- `spacestorage_node::HANDLER_NAMES` still lists `clickhouse`/`clickhouse-http` (they are `002`
  handlers and must remain bindable), but a ClickHouse statement takes the legacy `022` path in
  `crates/handler-clickhouse/src/sql.rs:790-820`;
- `first_binary` and `handlers_absent` behave exactly as before;
- `crates/query` has no new required dependency and every existing dialect profile is green.

## 3. Test binaries

All live in `crates/conformance/tests/`.

### 3.1 W0 (refusal and wiring; gate `--features ch-core -- wave0_`)

| Binary | Asserts |
|---|---|
| `ch_w0_refusals.rs` | every row of `contracts/wire-refusals.md` §8 returns the named code and identifier through `chsql` (no socket); `EXPLAIN` of an unexecutable statement refuses with the same code |
| `ch_w0_wiring.rs` | `release-profile`/`config`/`node`/`handler` features exist and forward; `Cargo.toml` membership is right; the `clickhouse` feature is optional; `ch-core` off ⇒ the legacy classifier is used (unit-level); `classify_timeseries` returns `None` for non-`021` statements, so `chsql` is never reached by `starts_with`/`contains` |
| `ch_w0_matrix.rs` | every `feature-matrix.json` row is valid (id, wave, status from the vocabulary, reference present); every W1 row names a test binary that exists |

`cargo test -p spacestorage-conformance --features ch-core -- wave0_` selects them by test-name
prefix. Every W0 test function is named with that prefix; the canonical names are
`wave0_refusal_matrix_names_every_surface`, `wave0_explain_refuses_like_execution`,
`wave0_feature_graph_is_additive`, and `wave0_matrix_is_consistent_and_rows_are_graded`. The first two
live in `ch_w0_refusals.rs`, the third in `ch_w0_wiring.rs`, and the fourth in `ch_w0_matrix.rs`. The
W0 binary MUST report at least four matched tests, one per canonical name; a zero-test (or short) run
is a **gate failure**, because a filter that matches nothing would otherwise look green. `--features
ch-core` alone runs everything, including W1.

### 3.2 W1 (gate `--features ch-core`)

| Binary | Surface | Key cases |
|---|---|---|
| `ch_core_ddl.rs` | DDL | create/drop, `IF [NOT] EXISTS`, every type accepted, every non-W1 type/engine/clause refused, duplicate column, bad `FixedString(N)`, `ORDER BY` prefix rules, recreate-after-drop gets a new `table_id` |
| `ch_core_insert.rs` | write | `VALUES` and `INSERT … SELECT`, block split at granularity, column-list defaults, width mismatch, all 13 types round-trip, duplicate-on-retry documented, memtable budget `241` |
| `ch_core_select.rs` | read | projection order/aliases, `WHERE` comparisons/`AND`/`OR`/`NOT`/`BETWEEN`/`IN`, `ORDER BY` asc/desc (no NULLs in W1), `LIMIT`/`OFFSET`, `*`, empty result, filter on non-key column, type coercion refusals |
| `ch_core_formats.rs` | formats | Native/RowBinary/CSV/TSV/JSONEachRow for all 13 types, escaping (`\t`, `\n`, `,`, `"`, `\\`), empty result, unknown format `48` |
| `ch_core_wire.rs` | live sockets | native Hello/Data/Exception/EndOfStream ids and bytes; HTTP status/headers/body; the same statement over both transports returns the same rows; auth and tenant errors |
| `ch_core_durability.rs` | crash | one case per seam S0–S14 from `contracts/manifest-and-recovery.md` §6, using `SPACESTORAGE_TEST_FAILPOINT` + `kill -9` in a child process; restart must serve every acked row exactly once |
| `ch_core_system.rs` | system | `system.tables/columns/parts/merges` reflect create/insert/flush/merge; unbacked and unknown names refuse; cross-tenant returns nothing |
| `ch_core_gate.rs` | ledger | reads `feature-matrix.json`, asserts each W1 row's claimed status has the corresponding test; asserts re-waved rows stay `INVESTIGATED` |

`ch_core_gate` is the only binary allowed to read the matrix; the others assert behaviour.

The W1 gate also asserts the `ts_*` regression: with `ch-core` on, every `021` time-series
`MergeTree` statement is still claimed by the time-series classifier and the `ts_*` binaries stay
green. `chsql` is never reached via `starts_with`/`contains`; it only sees statements that
`classify_timeseries` declines (see `plan.md` W0 step 3 / W1 step 13).

### 3.3 Non-regression (always)

| Binary | Asserts |
|---|---|
| `first_binary.rs` (existing) | with `ch-*` off, the first-binary creatable set is unchanged and `columnar_table` is absent |
| `handlers_absent.rs` (existing) | the handler/wire surface with `ch-*` off is unchanged |
| `ch_default_auth_gate.rs` (`025` T254, no `ch-*`) | the default build keeps the pre-`025` credential-less `021` Hello working, while both ClickHouse adapters stay registered (FR-CH-273 / SC-CH-013) |
| `compat_wire_handlers_complete.rs` (existing, `015`) | the HandlersComplete wire suite stays green; the ClickHouse HTTP path returns the documented no-data shape (`200`, empty body, `X-ClickHouse-Summary`) and a MUST verb never answers `compat_must_not` (T223/T225) |
| every `dialect_*`, `ts_*`, `vector_*`, `os_*`, `redis_*` binary | unchanged; they never enable `ch-*` |

## 4. Exact commands

```bash
# W0
cargo test -p spacestorage-chsql
cargo test -p spacestorage-columnar --lib
cargo test -p spacestorage-query
cargo test -p spacestorage-conformance --features ch-core -- wave0_
# T039: the matrix consistency/grade check is one of the four wave0_ tests
cargo test -p spacestorage-conformance --features ch-core -- wave0_matrix
# T037: feature isolation (also part of the W0 gate, not an optional extra)
scripts/check-ch-isolation.sh

# W1 gate (must be green on the committed tree)
cargo test -p spacestorage-conformance --features ch-core

# Non-regression (must stay green; no ch-* feature)
cargo test -p spacestorage-conformance --test compat_wire_handlers_complete
# T256: the default-build credential-less 021 Hello guard runs in the routine W1 gate
cargo test -p spacestorage-conformance --test ch_default_auth_gate
cargo test -p spacestorage-conformance
cargo test -p spacestorage-conformance --features complete-product

# Whole workspace (unit tests for the two new crates included)
cargo test --workspace
```

A wave gate is "green" only when the exact command exits 0 on a clean checkout of the branch with
the committed `Cargo.lock`; a local `--offline` run with a dirty lock does not count.

## 5. Fault injection

`crates/columnar` exposes a one-shot registry:

```rust
pub fn set_failpoint(name: &str);   // SPACESTORAGE_TEST_FAILPOINT when set at process start
// names: "wal_after_append", "wal_before_flush", "part_before_fsync", "part_after_fsync",
//        "manifest_before_rename", "manifest_after_rename", "merge_after_commit",
//        "drop_after_wal", "create_after_wal", "before_ack"
```

`set_failpoint` is compiled in always (small, no `cfg(test)`) but only fires when the environment
variable names it, so an integration binary in another crate can use it. The durability binary
spawns a child `spacestoraged` with the variable set and `kill -9`s it at the named point; the
parent then restarts and queries.

The production path never checks a failpoint outside `#[cfg(any(test, feature = "ch-failpoints"))]`
— the `columnar` crate has a `ch-failpoints` feature enabled only by conformance, so a release
binary has no hook at all.

## 6. Coverage map

| Requirement / criterion | Binary |
|---|---|
| FR-CH-001–006 (lexer/parser/sema errors) | `ch_w0_refusals`, `crates/chsql` unit tests |
| FR-CH-024 (unsupported by name) | `ch_w0_refusals`, `ch_core_gate` |
| FR-CH-025–039 (one IR, plan pure data) | `crates/query` unit tests, `ch_core_select` |
| FR-CH-041/045/055/058 (types, FixedString, reporting) | `ch_core_ddl`, `ch_core_formats`, `ch_core_wire` |
| FR-CH-064–070 (immutable parts, marks, key index, manifest) | `ch_core_durability`, `crates/columnar` unit tests |
| FR-CH-071–075 (durability/ack/merge) | `ch_core_durability` |
| FR-CH-087/090 (checksum/quarantine/orphans) | `ch_core_durability` |
| FR-CH-107/113/115/117/124 (W1 scan/filter/prune/limit/result) | `ch_core_select`, counters asserted |
| FR-CH-260–268 (refusal honesty), FR-CH-273–275 (non-regression) | `ch_w0_refusals`, `first_binary`, `handlers_absent` |
| SC-CH-001 | `ch_core_wire`, `ch_core_durability` |
| SC-CH-002 | `ch_core_durability` |
| SC-CH-006 | `ch_core_formats` |
| SC-CH-010 | `ch_core_system`, `ch_core_wire` |
| SC-CH-011 | `ch_w0_refusals`, `ch_core_gate` |
| SC-CH-012 | `ch_w0_matrix` |
| SC-CH-013 | `ch_default_auth_gate`, the no-feature commands in §4 |

Rows not in this table belong to W2–W7 and must not be claimed by a W1 status.

## 7. Wave gates (forward contract)

| Wave | Feature | Additional binaries |
|---|---|---|
| W2 | `ch-analytics` | `ch_analytics_*`: aggregation/join/window/subquery, spill, mutations, TTL, `EXPLAIN PLAN`, `system.query_log` |
| W3 | `ch-types` | `ch_types_*`: Nullable/LowCardinality/Decimal/Enum/IP/geo/Date32/DateTime64, composites, function registry, per-column codecs |
| W4 | `ch-cluster` | `ch_cluster_*`: two-shard/two-replica, retry dedup, queue drain, `ON CLUSTER` |
| W5 | `ch-surface` | `ch_surface_*`: views/dictionaries/projections/skipping indexes, remaining `system.*` |
| W6 | `ch-ui` | `ch_ui_*`: panels read real state and enforce `014` |
| W7 | `ch-complete` | `ch_complete_*`: full fault matrix, performance report, compatibility sweep, known-limitations closure |

A later wave may add tests but may not weaken or delete an earlier wave's assertions; `ch_core_gate`
asserts the earlier binaries still exist.

## 8. W1 exit checklist

- [ ] `cargo test -p spacestorage-conformance --features ch-core` green.
- [ ] `cargo test -p spacestorage-conformance` green (no features).
- [ ] `scripts/check-ch-isolation.sh` green both ways.
- [ ] `ch_core_durability` passes every seam on macOS and Linux.
- [ ] `ch_core_wire` passes against a fresh process on both ports.
- [ ] `feature-matrix.json`: W1 rows at the earned status. Wave corrections are recorded with a
      direction: `system.databases` and `system.parts_columns` matrix-W1 → W2; `system.merges`
      matrix-W2 → W1; native compression matrix-W1 → W7.
- [ ] no `[NEEDS CLARIFICATION]`, no `TODO` in a contract, no fabricated `system.*` row.
- [ ] `CHANGELOG.md` entry and commit message drafted by the main agent (not committed).

## 9. What W1 does not test (and does not claim)

- Stock-client interoperability (W7).
- Native LZ4/ZSTD compression (W7; re-waved).
- Aggregation/join/window correctness (W2).
- `Nullable`/`LowCardinality`/composites (W3).
- Replication/sharding (W4).
- A performance number (no claim; W7 records one or states it was not taken).
