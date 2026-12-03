# Regression fence — `023` web UI (T214–T222)

Evidence for the Phase 12 console (data management, workbench, Discover,
visualisations, dashboards, cluster operations, security) and the a11y / budget
obligations. It records **what actually ran** and, just as important, what did
**not** run: this workspace has no browser harness, so there is no
headless-Chromium run, no `axe-core` scan and no measured 360 px / 200 % zoom
pass. Those claims are replaced by API contract tests against the real handlers
plus static HTML/CSS assertions; they are not claimed green by observation.

- **Host:** `mac2925` (macOS)
- **Toolchain:** `rustc 1.98.1 (48a229cea 2026-09-01) (Homebrew)`
- **Tree:** working tree on top of `f1dd670` (no commit made by the agent)
- **Date (UTC):** `2026-12-01T11:06:58Z`
- **Profile:** `debug`

## Commands and results

```bash
cargo test -p spacestorage-admin-ui
# 21 suites, 74 passed / 0 failed. Includes ui_a11y (8),
# ui_search_pages (10) and ui_style_guide (5).

cargo test -p spacestorage-conformance --features complete-product --test opensearch_ui
# 10 passed / 0 failed.

cargo test -p spacestorage-conformance --features complete-product \
  --test ui_drain_audit --test ui_overview --test ui_nodes \
  --test ui_session_auth --test ui_monitoring --test ui_guarded_writes \
  --test ui_namespaces --test ui_jobs --test ui_namespace_cluster_forbidden
# 25 passed / 0 failed (5+3+3+3+1+3+3+2+2).

cargo test -p spacestorage-node
# 33 passed / 0 failed.

cargo run -p spacestorage-admin-ui --bin ui-style-guide -- --check
# "style guide and token block are current"
```

## What `opensearch_ui` proves (real handlers only)

| Test | Claim |
|---|---|
| `every_bridged_route_is_a_real_route` | Every allow-listed method/path pair is answered by a route the node serves; `_cluster/reroute` and `_cluster/allocation/explain` are the only honest `404 no route for` probes. |
| `data_management_pages_round_trip` | Template, component template, alias, data stream (generation, rollover, `indices`), ISM policy, ingest pipeline and `_simulate` round-trip through the handler. |
| `search_workbench_and_discover_round_trip` | DSL `_search`, SQL/PPL `_explain`, `_field_caps`, date-field `range` with epoch-millis bounds, aggregation response used by Discover/visualise. |
| `cluster_ops_pages_round_trip` | Health, allocation, tracked `_cluster/settings`, snapshot repository/snapshot/restore, and the server's `409` on a restore over a live index. |
| `security_page_is_read_only_and_backed_by_real_routes` | The seven read-only security routes answer; the lab node's `unsupported_operation` is printed verbatim; no API-key control ships. |
| `bridge_refuses_what_no_page_sends` | Removed pairs (`_bulk`, `_aliases`, `_alias` GET, `_ilm/status`, ISM explain by index, simulate trio, POST `_snapshot/{repo}`) are refused with `ui_bridge_refused`. |
| `bridge_requires_a_cluster_scoped_session` | No cookie → `401`; namespace-scoped session → `403 security_exception`. |
| `every_page_renders_and_the_metrics_exist` | All 13 pages render one `h1`, landmarks, alert surface, freshness slot, local assets; `opensearch_ui_*` series exist; page views are recorded per section. |
| `shipped_assets_are_local_and_never_rebuild_the_dom` | No `innerHTML`, no `https://`, no CDN, no `XMLHttpRequest`; total shipped bytes ≤ 256 KiB; `epochMs`/`timeBound` still present. |
| `no_page_ships_for_an_unbacked_capability` | 13 pages, none owned by a future task, no required row outside `implemented`/`partial`, every `partial` row named in a printed limitation. |

## What `ui_a11y` covers (static, not a browser)

`crates/admin-ui/tests/ui_a11y.rs` renders a real page per section and asserts:

- document landmarks (`lang`, skip link, one `h1`, `main`), a labelled nav;
- every `input`/`select`/`textarea`/`button` is typed, wrapped in a labelled
  field or carries `aria-label`, and is reachable (no `tabindex="-1"`);
- every panel has a freshness stamp and an `role="alert"` surface;
- no rendered `button` is dead (each carries a handler hook or is a submit);
- every chart is named, has a table twin in the same region, and the stylesheet
  honours `prefers-reduced-motion`;
- page source uses tokens, never colour literals;
- a disabled control keeps its reason on screen;
- a destructive action confirms before it runs.

The token/contrast table is generated and measured (`ui_style_guide`: 10 colour
pairs ≥ 4.5:1 in both themes). `ui.css` declares `:focus-visible`, 24 px minimum
targets and `prefers-reduced-motion`; `max-width` breakpoints exist for narrow
viewports.

## What is **not** verified here

- No browser e2e against a live node; the HTTP-level tests drive the same
  endpoints the pages call, not the DOM.
- No `axe-core` (or any automated accessibility engine) scan.
- No measured 360 px layout pass and no measured 200 % zoom pass. The CSS
  breakpoints, the 24 px targets and the token-based sizing are asserted
  statically only.
- Light/dark parity is asserted on the token table and the generated CSS block,
  not on screenshots.
- "Read-only pages work with JavaScript disabled" is not met as live data: the
  console is server-rendered but its data arrives over the bridge, so with the
  script off every page shows the honest `<noscript>` notice (asserted in
  `ui_a11y`). Sign-in, navigation and every panel need the script.
- The `partial` capability rows remain partial: e.g. data-stream and alias
  management are single-object flows, ISM/ILM reporting is read/write on the
  documented subset, and `_plugins/_security/*` needs a wired identity store
  (the lab prints `unsupported_operation`).

## Documented engine limitation

The engine's `range` query parses numbers only; a `range` on a `date` field
matches with **epoch milliseconds**, not date strings. `search-ui.js` therefore
converts every Discover time bound, date-field filter row and dashboard panel
bound through `epochMs()`/`timeBound()`, and shows the emitted DSL.
`opensearch_ui::shipped_assets_are_local_and_never_rebuild_the_dom` fails if
either function disappears, so a silent regression returns here, not as an
empty result grid.

## Style-guide gate

`specs/023-opensearch/artifacts/ui-style-guide.md` is generated from
`crates/admin-ui/src/ui_components.rs`. It is never hand-edited; `--check`
compares the artifact and the `BEGIN GENERATED TOKENS` block in `ui.css`
against the generator and fails on any drift.

## SC-014 regression fence (`T233`)

`crates/conformance/tests/os_regression_fence.rs` fingerprints the test sources
of the floor this feature must not lower — the first binary, `017` Redis, `019`
S3, `020` vector, `021` time series and the Prometheus handler — with an
FNV-1a 64 hash per file. A changed, added or removed file fails naming the
suite. Re-pinning a hash is a deliberate act: it says the suite changed and that
change must be reviewed with the fence.

The commands below are the runnable form the fence derives from those same file
lists. They must stay byte-identical to `command_for(suite)`; the
`os_regression_fence_commands_are_documented` case fails on any drift.

### first-binary

```bash
cargo test -p spacestorage-conformance --features complete-product --test _smoke_boot --test compat_handlers_complete --test compat_wire_handlers_complete --test first_binary
```

### 017-redis

```bash
cargo test -p spacestorage-conformance --features complete-product --test redis_binary_safety --test redis_bitmap_hll --test redis_capability_walk --test redis_collections --test redis_info --test redis_limits --test redis_not_supported --test redis_quickstart --test redis_streams --test redis_txn_pubsub
```

### 019-s3

```bash
cargo test -p spacestorage-conformance --features complete-product --test dialect_s3_auth_foundation --test dialect_s3_isolation --test dialect_s3_limits --test dialect_s3_multipart --test dialect_s3_ops --test dialect_s3_perf --test dialect_s3_query_options --test dialect_s3_semantics --test dialect_s3_sigv4 --test dialect_s3_unsupported --test release_profile_s3 --test s3_matrix_audit
```

### 020-vector

```bash
cargo test -p spacestorage-conformance --features complete-product --test vector_ceilings --test vector_collection_mgmt --test vector_distributed --test vector_durability --test vector_extension_isolation --test vector_filter --test vector_lifecycle --test vector_matrix_audit --test vector_nearest --test vector_observability --test vector_out_of_scope --test vector_protocols --test vector_query_api
```

### 021-time-series

```bash
cargo test -p spacestorage-conformance --features complete-product --test ts_admin_lifecycle --test ts_append_range --test ts_distributed --test ts_durability --test ts_extension_isolation --test ts_histograms_exemplars --test ts_matrix_audit --test ts_observability --test ts_out_of_scope --test ts_prometheus --test ts_protocols --test ts_rollups_dedup_ooo --test ts_routing_staleness_bounds
```

### handler-prometheus

```bash
cargo test -p spacestorage-conformance --features complete-product --test ts_prometheus
```

## Merge gate (`T237`/`T238`, measured `2026-12-01`)

- **Host:** `mac2925` · `Darwin 27.2.0 arm64` · 14 vCPU
- **Toolchain:** `rustc 1.98.1 (48a229cea 2026-09-01) (Homebrew)`
- **Profile:** `debug` (except the benchmark, which is `release`)

```bash
cargo test -p spacestorage-search
# 464 passed / 0 failed / 0 ignored (442 lib + 22 integration; includes the two
# new `_bulk` flush guards).

cargo test -p spacestorage-conformance --features complete-product --no-fail-fast
# 1255 passed / 3 failed across 139 suites. The three reds are the pre-existing
# ones below (`smoke_boot_three`, `wire_s3_sigv4_must_put_get_versioning_must_not`,
# `g2_three_node_join_write_quorum_two`); no 023 suite is among them.

cargo test -p spacestorage-config -p spacestorage-compat -p spacestorage-types -p spacestorage-node
# 181 passed / 0 failed / 1 ignored.

OS_CRASH_E2E=1 cargo test -p spacestorage-conformance --features complete-product --test os_crash
# 22 passed / 0 failed.

cargo test -p spacestorage-conformance --features complete-product \
  --test os_blocking_audit --test os_sc_audit --test os_regression_fence \
  --test os_nonfunctional --test os_boundaries --test os_concurrency
# 11 + 5 + 3 + 14 + 13 + 12 passed / 0 failed.

cargo run -q -p spacestorage-search --bin os-capability-matrix -- --check
# "capability matrix: 143 rows, 14 domains, artifacts current"

cargo run -q -p spacestorage-admin-ui --bin ui-style-guide -- --check
# "style guide and token block are current"
```

### Pre-existing reds (not introduced by `023`, not fixed here)

| Suite | Case | Observed |
|---|---|---|
| `_smoke_boot` | `smoke_boot_three` | `az = ["b", "c"]`, expected `["a", "b", "c"]` (third AZ missing). |
| `first_binary` | `g2_three_node_join_write_quorum_two` | Same third-AZ assertion: `["b", "c"]` vs `["a", "b", "c"]`. |
| `compat_wire_handlers_complete` | `wire_s3_sigv4_must_put_get_versioning_must_not` | SigV4 `GET /` returns `403 RequestTimeTooSkewed` on this host; the case expects `200`. |

### Benchmark (`SC-011`) — all eight ceilings pass

`OS_PERF=1 OS_PERF_WRITE=1 … --release --test os_perf` measured the artifact in
`os-perf-v1.json` at the scale stated in `os_perf.rs` (smaller than the committed
`os_perf_v1` profile; the artifact records that). **8 of 8 ceilings pass**:
bulk 31 237.338 docs/s per vCPU, `term` p50 1.692 ms / p99 1.772 ms, 3-clause
`bool` p50 3.044 / p99 3.108 ms, filtered agg p50 28.85 / p99 33.113 ms,
restart 1.487 s. `result: "pass"`, `failures[]` empty.

The bulk number was **134.252 docs/s** before the write path was fixed. The cause
was measured, not guessed: `DriveWal::append_durable` enqueued one record and
immediately called `flush_group`, and `_bulk` awaited each item before issuing the
next, so the group-commit queue never held more than one record — 20 sequential
appends measured 20 fsyncs at 6.46 ms each on this host.

A `_bulk` now stages every writable item into its shard's WAL
(`DriveWal::append_pending`, additive: LSN + encryption + queueing, no flush) and
then pays **one group-commit flush for the whole request, per shard that receives
writes** (`DriveWal::flush_pending` / `IndexEngine::commit_staged`) — the same
trade as `index.translog.durability: request`. `SyncMode::Fdatasync` is
unchanged, and every item is still answered only after its own record's flush
handle returns `Ok`, so an ack still means durable. A failed flush fails every
item it carried; an item rejected during staging contributes no WAL record and no
longer poisons its neighbours. Guarded by
`a_bulk_request_pays_one_durability_flush` (1 000 documents, exactly one fsync),
`a_bulk_request_keeps_items_independent_and_flushes_once`,
`a_pending_batch_pays_one_fsync_and_acks_every_record` (storage) and the
unchanged `OS_CRASH_E2E=1 … --test os_crash` matrix (22/22), which still kills the
process after a bulk ack.
