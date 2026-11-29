# Contract: Time-Series Conformance Suite (the merge gate)

Normative for FR-110–FR-116 and SC-001–SC-017. Runs under `cargo test -p spacestorage-conformance --features <profile>`. Mandatory cases MUST NOT be mock-only; they exercise a live server (in-process and/or live-TCP node).

## 1. Feature gating

- The time-series suites run under the existing `complete-product` feature; module names start with `ts_`.
- `FirstBinary` MUST NOT link or run them (R22).
- `017` Redis, `019` S3, `020` vector and every existing handler suite MUST keep passing (FR-075/SC-011).

## 2. Modules and coverage

| Module | Covers | Success criterion |
|--------|--------|-------------------|
| `ts_append_range.rs` | US1: create/append/range/last, matchers, bounds, negative/boundary cases | SC-001/SC-016 |
| `ts_prometheus.rs` | US2: remote write/read, query API, versions, Grafana smoke, accepted PromQL matrix, refusals | SC-002/SC-008/SC-009 |
| `ts_routing_staleness_bounds.rs` | FR-117/FR-119/FR-120 live cases (first match, default, no route, ambiguous write; stale markers; both write bounds on every surface) | SC-013/SC-015/SC-016 |
| `ts_rollups_dedup_ooo.rs` | US3: rollups, scheduled + on-demand, `resolution` label, dedup rules, out-of-order window, TTL | SC-014 |
| `ts_admin_lifecycle.rs` | FR-121: delete/clean/snapshot + authz refusals + read-back verification | SC-017 |
| `ts_protocols.rs` | US4/US5/FR-073/FR-116: CQL, ClickHouse, generic `TypeOp`, cross-dialect identity | SC-005 |
| `ts_distributed.rs` | US6: partition placement, anti-affinity, fan-out, read consistency | SC-005/SC-011 |
| `ts_histograms_exemplars.rs` | US7: native histograms + exemplars over prompb and query API | SC-001 |
| `ts_observability.rs` | US8: `db_ts_*` emitted with labels; per-container access/duration; no declared-but-silent series | SC-010 |
| `ts_out_of_scope.rs` | FR-112: every Out-of-scope row probe returns an explicit refusal | SC-006 |
| `ts_extension_isolation.rs` | FR-114: pre-existing descriptors + baseline count byte-for-byte unchanged | SC-007 |
| `ts_durability.rs` | FR-115: acknowledged appends recovered after restart | SC-003 |
| `ts_matrix_audit.rs` | FR-113: capability table vs implementation; descriptor honesty; accepted-set fence | SC-012/SC-008 |
| `support/ts_live.rs` | shared live harness + in-memory ground-truth model | — |

## 3. Mandatory properties

- **Ground truth**: `range`, `aggregate_window`, `downsample` and PromQL results compare to the in-memory model / reference evaluation; 100% match required (SC-002).
- **Live, not mock-only**: mandatory cases hit a real engine/node (FR-110).
- **Per-dialect**: each of Prometheus, CQL, ClickHouse and generic `TypeOp` has a positive round-trip and a negative (refusal) case; cross-dialect sample sets agree (SC-005).
- **Retention**: a pure time drop leaves `rewritten_surviving_bytes == 0` and surviving data intact (SC-004).
- **Durability**: kill/restart after durable acks; every acknowledged append is recovered (SC-003).
- **Routing**: first match, default, no-route refusal and ambiguous-write refusal are each asserted against the declared rules (SC-013).
- **Rollups**: every rollup sample carries `resolution`; zero collisions with raw `(series, ts)`; identical through all four surfaces (SC-014).
- **Staleness**: default `5m` lookback; markers never in range results or aggregates (SC-015).
- **Write bounds**: every surface refuses out-of-range samples naming the range; zero silent stores/drops (SC-016).
- **Admin**: all three ops succeed with the right and are refused without it; deletion visible everywhere; cleanup reports volume; snapshot read-back has zero partially merged parts (SC-017).
- **Extension isolation**: snapshot the baseline catalog before/after registration and compare (SC-007).
- **No silent success**: every Out-of-scope probe observes an explicit refusal (SC-006).
- **Descriptor honesty**: a descriptor/catalog entry overstating a capability fails the suite (FR-113).

## 4. Non-regression

- The existing `017` Redis suite, `019` S3 suite, `020` `vector_*` suites, `dialect_pg.rs`, `compat_wire_*` and first-binary tests MUST keep passing (FR-075/SC-011).
- Time-series suites are **added**; no existing module is replaced or deleted.
- The only arithmetic change to an existing test is the `complete_product()` type-count assertion (`+2` → `+5`); the baseline count itself is unchanged.

## 5. Multi-node gate

- Uses the existing in-process / live-TCP multi-node harness; exercises time-partition placement, replica anti-affinity, range fan-out and read consistency.
- Asserts no sample loss and continued query availability.
- A sub-case the harness cannot cover is written and marked with an explicit reason (never silently skipped), and the capability table reflects the honest status.

## 6. Full gate

```bash
cargo test -p spacestorage-conformance --features complete-product
```

Green on every `ts_*` module plus the untouched `017`/`019`/`020`/first-binary suites is the merge gate. Regenerate the capability artifacts with:

```bash
SPACESTORAGE_REGEN_ARTIFACTS=1 cargo test -p spacestorage-conformance \
  --features complete-product --test ts_matrix_audit \
  capability_table_artifacts_match_the_generator
```
