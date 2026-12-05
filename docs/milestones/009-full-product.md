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

### Track 5 — ClickHouse-compatible analytics (`025`, W0/W1)

**Status: W0 + W1 shipped; W2–W7 not started.** This track is honest about the wave boundary: only
the W0/W1 rows in `specs/025-clickhouse-analytics/artifacts/feature-matrix.{json,md}` are claimed.

| Surface | Mount |
|---|---|
| Front end | `crates/chsql`: lexer → AST → parser → sema → lower into the one `005` IR; 16-code ClickHouse refusal vocabulary |
| Storage | `crates/columnar`: `CLP1`/`CLF1` immutable parts, order-preserving keys, `CLM1` manifest with atomic generation swap, `CCP1` WAL, bounded memtable, plain `MergeTree` merge, WAL replay/repair/quarantine |
| Read/write | projection, typed `WHERE`, `BETWEEN`/`IN`, `ORDER BY` top-N, `LIMIT`/`OFFSET`; `INSERT … VALUES`/`SELECT`; `CREATE`/`DROP`; live `system.tables/columns/parts/merges`; Native/RowBinary/CSV/TSV/JSONEachRow |
| Wire | `clickhouse` native (Hello/Data/Exception/EndOfStream, revision 54460) and `clickhouse-http` (`X-ClickHouse-Exception-Code`, default TSV); one `PlannerEngine` and one admission controller per session |
| Features | `ch-core … ch-complete` implication chain; `clickhouse` off leaves `017`–`024`, the first binary and `handlers_absent` byte-identical |
| Proof | matrix 386 rows: 22 W0 + 38 W1 rows at their earned rung; `ch_*` conformance binaries incl. the S0–S14 crash matrix (`ch_core_durability`) |

W1 gate (run 2026-12-04):

```bash
bash scripts/check-w1-gate.sh --full
cargo test -p spacestorage-conformance --features ch-core,ch-failpoints
cargo test --workspace
```

Stated W1 limitations (`specs/025-clickhouse-analytics/contracts/wire-refusals.md` §7): the native
Query frame is the simplified one (a stock `clickhouse-client` query is W7); native compression is
refused `48` (re-waved to W7); a retry after a lost ack may duplicate rows (replicated-insert dedup
is W4); `system.databases` / `system.parts_columns` refuse `48` (W2); `system.merges` ships early;
native `FORMAT` is `Native` only; HTTP gzip is not implemented (identity is legal); query
parameters (`{name:Type}`) refuse `48` (W2).

**W2–W7 are not started.** No row above W1 is marked complete, and no GROUP BY, join, window,
dictionary, materialized view, replicated engine, or admin-UI row is claimed.

## Deferred (non-goals only)

Honest product non-goals — **not** `still_owed` slices:

- Invoicing / billing export pipelines (intent 16 money formula only)
- Full multi-process `spacestoraged` orchestration beyond in-process / live-TCP harnesses
- **Crash matrix target (`T235`)**: `ch_core_durability` S0–S14 spawns the test
  binary (`current_exe()` → `--exact durability_child_process`), which opens
  `ColumnarEngine` in-process and starts its own `spawn_http`. The S0–S14 properties are
  genuinely exercised (real `kill -9`, real reopen and WAL replay), but the shipped
  daemon's boot path — config load, port bind, recovery-before-ready, `T132`–`T134`
  handler wiring — is **outside** the matrix. Running the same seams against the built
  `spacestoraged --config/--set` child remains residual coverage; it is not claimed as
  proven for the process.
- UI `/ui/*` polish beyond `014` SessionToken login (residual hardening)
- WAL kill→reboot client-content edge cases beyond existing Redis gate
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

- **2026-09-27 Track 1**: live TCP openraft peer RPC default mount + conformance proofs
- **2026-09-27 Track 2**: production mounts for all seven later-not-first surfaces
- **2026-09-27 Track 3**: full-v1 quickstart + this tip milestone
- **2026-10-29**: conformance has no `first-binary`, `handlers-complete`, or `complete-product` features. The gate is `cargo test -p spacestorage-conformance`
- **2026-12-01 `specs/023-opensearch`**: Track 4 — native OpenSearch-compatible search engine, wire surface, ops/security, vector and TSDS projections, search Web UI, generated capability matrix (143 rows). Gate: `cargo test -p spacestorage-conformance --features complete-product` + `os-capability-matrix --check`
