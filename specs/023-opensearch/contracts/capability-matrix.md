# Contract — Capability Matrix and Generator

**Feature**: `specs/023-opensearch` | **Consumers**: `crates/search/src/capability/*`, `bin/os-capability-matrix.rs`, CI, conformance `opensearch_capability` | **Decision**: R19, FR-OS-010/011/1810/1811/1813

The capability matrix is the **release artifact**. Prose cannot override it; a route cannot earn a row; a hand edit is a defect. This contract fixes the row schema, the source table, the generator, and the CI gate.

---

## 1. Statuses

| Token | Meaning | Required evidence | Forbidden |
|---|---|---|---|
| `implemented` | Works end-to-end for the documented inputs, no known gap. | ≥ 1 resolving, passing named test (plus differential/property evidence where FR-OS-1803 applies). | `limitations`, `probe`, `rationale` |
| `partial` | A named, tested subset works; the remainder is refused by name. | ≥ 1 named passing test **and** non-empty `limitations` **and** a `probe` per excluded part. | empty `limitations`; missing `probe` |
| `unsupported` | Not provided; a request is refused naming the capability. | A `probe` asserting the named refusal. | `evidence`, `limitations` |
| `not_applicable` | Structurally impossible in this product; a stated reason. | `rationale` **and** a `probe` asserting the documented no-op/refusal. | `evidence` without `rationale` |

`implemented` requires **all** of the Definition of Implemented (`spec.md` §"Definition of Implemented"): named test, resolving row, tolerance where approximate, durability, authorization, observability, no placeholder. A row is never promoted on the strength of a route, a `200`, an empty body, a constant value or a TODO (FR-OS-011).

---

## 2. Row schema

`artifacts/capability-matrix.json` is an object:

```json
{
  "schema_version": 1,
  "feature": "023-opensearch",
  "band": "3.0.x",
  "generated_from": "crates/search/src/capability/mod.rs",
  "domains": ["D1", "…", "D14"],
  "rows": [ /* §2.1 */ ]
}
```

### 2.1 Row

| Field | Type | Rule |
|---|---|---|
| `feature_id` | string | `OS-<domain>-<n>`, unique, stable; never reused after removal |
| `domain` | string | one of `D1`…`D14` (§3) |
| `capability` | string | the documented feature name a client recognises |
| `doc_ref` | string | anchor in the pinned 3.0 documentation tree; non-empty |
| `status` | enum | `implemented` \| `partial` \| `unsupported` \| `not_applicable` |
| `evidence` | string[] | test names and/or artifact paths; empty only for `unsupported`/`not_applicable` |
| `probe` | string \| null | named refusal test; required for every non-`implemented` row |
| `limitations` | string[] | non-empty for `partial`; absent/empty otherwise |
| `rationale` | string \| null | required for `not_applicable` |
| `since` | string | spec/version in which the status last changed (e.g. `023-inc1`) |
| `notes` | string \| null | boundary reference (`FR-OS-19xx`) or tolerance reference |

Rows are sorted by `(domain numeric, feature_id numeric)`; JSON keys are emitted in the order above; `\n` line endings; no timestamps, no git hashes, no environment data. Two runs are byte-identical.

### 2.2 Domain registry

| Domain | Name | Owning increments |
|---|---|---|
| D1 | HTTP/REST core | 1, 4, 10 |
| D2 | Index & template management | 1, 4 |
| D3 | Documents | 1, 5 |
| D4 | Mappings | 1, 2 |
| D5 | Text analysis | 1, 2 |
| D6 | Search — DSL | 1, 2, 3 |
| D7 | Aggregations | 1, 3 |
| D8 | Vector search | 6 |
| D9 | Time series | 7 |
| D10 | Data streams & lifecycle | 8 |
| D11 | Ingest & pipelines | 9 |
| D12 | SQL & PPL | 9 |
| D13 | Security & cluster ops | 4, 5, 10 |
| D14 | Extensibility | 9, 11 |

---

## 3. Source table

`crates/search/src/capability/mod.rs` owns:

```rust
pub const DOMAINS: &[Domain] = &[ … ];            // D1..D14, names, owner increments
pub const ROWS: &[CapabilityRow] = &[ … ];        // one const per documented feature id
pub struct CapabilityRow {
    pub feature_id: &'static str,
    pub domain: &'static str,
    pub capability: &'static str,
    pub doc_ref: &'static str,
    pub status: Status,
    pub evidence: &'static [&'static str],
    pub probe: Option<&'static str>,
    pub limitations: &'static [&'static str],
    pub rationale: Option<&'static str>,
    pub since: &'static str,
    pub notes: Option<&'static str>,
}
```

The table is compiled into the crate so the generator and the tests share one source. At **M0** every row is seeded `unsupported` with a probe; increments flip rows only by adding a test and changing the const, never by editing JSON.

Inc-1 ships the table with the D1/D2/D3/D4/D5/D6/D7 rows that Inc-1 actually covers, plus the `unsupported` rows for the Inc-1-adjacent documented features it refuses. The full inventory is completed in Inc-13.

---

## 4. Generator

```text
cargo run -p spacestorage-search --bin os-capability-matrix -- --check
cargo run -p spacestorage-search --bin os-capability-matrix -- --write
```

Behaviour:

1. **Validate** every row: §2.1 field rules, unique `feature_id`, known `domain`, non-empty `doc_ref`, status/evidence/probe/limitations/rationale consistency.
2. **Resolve evidence**: each `evidence` entry must match a test registered by the conformance crate. The crate exposes a generated `TEST_INDEX: &[TestId]` (name, module, profile) produced by a `build.rs`-free macro at test registration; the generator reads the same table. A missing test, a test filtered out in the active profile, or a duplicate name fails the run naming the row.
3. **Resolve probes**: each `probe` must be a test whose name starts with `os_` and whose body asserts a refusal (`assert_refusal!` helper records the expected `error.type`); a probe that observes success fails.
4. **Emit**: `capability-matrix.json` (§2) and `capability-matrix.md` (one table per domain, status counts, unresolved-evidence section). Markdown is generated from the same rows, never edited.
5. `--check` writes nothing; it compares the regenerated bytes with the committed files and exits non-zero with a row-level diff.
6. `--write` is the only way to update the artifacts, and it is run by CI, not by hand.

Exit codes: `0` clean, `2` validation error, `3` evidence/probe unresolved, `4` byte diff.

---

## 5. CI gate

The gate runs in the `complete-product` profile and fails when:

- `--check` finds any byte difference;
- any `implemented` row's evidence does not resolve or does not pass;
- any non-`implemented` row lacks a probe, or its probe observes success;
- any `partial` row has empty `limitations`;
- any `not_applicable` row lacks `rationale`;
- a `_field_caps` entry, a `_plugins` listing or a `_mapping` capability advertises something with no `implemented` row (claim-vs-implementation audit, FR-OS-1813);
- a documented API in the pinned tree has no row, or a row has no documented API (inventory completeness, checked against the committed inventory manifest in Inc-13).

The gate is part of the merge gate alongside `cargo test -p spacestorage-conformance --features complete-product`.

---

## 6. Markdown artifact

`capability-matrix.md`:

```markdown
# OpenSearch capability matrix — band 3.0.x

Generated from crates/search/src/capability/mod.rs. Do not edit.

| Status | Count |
|---|---|
| implemented | 0 |
| partial | 0 |
| unsupported | 214 |
| not_applicable | 12 |

## D1 — HTTP/REST core

| ID | Capability | Status | Evidence / Probe | Notes |
|---|---|---|---|---|
| OS-D1-001 | Cluster info | unsupported | `os_http_root_info_band` | FR-OS-101 |
…
```

A row's evidence cell names the exact test; a `partial` row lists its limitations; a `not_applicable` row shows its rationale. The markdown is the human-facing artifact; the JSON is the machine gate.

---

## 7. Boundaries that must appear as rows

Every `FR-OS-19xx` boundary is a row with `status = unsupported` (or `partial` when a native seam works) and a probe:

| Boundary | Row shape |
|---|---|
| ML model serving / `_train_model` | `unsupported`, probe refuses naming the capability, `notes` names the native seam (client-supplied vector) |
| `geoip` without a database | `unsupported` (no DB) / `implemented` (DB configured) with `limitations` |
| `enrich` without an enrich index | `unsupported`, probe names the missing index |
| JVM plugin ZIP / classloading | `not_applicable`, rationale: no JVM |
| Lucene index import/export | `not_applicable`, rationale: foreign segment format; native seam `_reindex` |
| Foreign-cluster federation/replication | `unsupported`, probe names the boundary; SpaceStorage peer is `implemented` |
| Dashboards saved objects | `not_applicable`, rationale: native saved objects, foreign format refused |
| Painless full language | `partial`, limitations list the refused constructs; probe names one |
| SQL joins/window functions | `partial`, limitations; probe names the construct |
| Async search / alerting / AD / notifications | `unsupported`, probe refuses naming the plugin |

---

## 8. Anti-patterns (each fails the gate)

1. A row edited in JSON.
2. `implemented` with `evidence: []`.
3. `partial` with no probe.
4. A probe test that asserts a `200`.
5. Evidence pointing at a test that is `#[ignore]`d or filtered out.
6. Two rows for the same documented feature.
7. A row whose `doc_ref` does not resolve in the pinned tree.
8. A `_plugins` entry with no backing route.
9. A `_field_caps.aggregatable: true` with no `DV_*` column.
10. A status change without a `since` bump.
