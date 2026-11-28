# Contract: Vector Observability

Normative for FR-140–FR-142, SC-004/SC-005, constitution X and the Observability Contract. No intent-`08` label is renamed or dropped; this feature **emits** already-frozen series and adds per-collection series.

## 1. Declared series (already frozen in `crates/observability/src/catalog.rs`)

| Series | Type | Meaning |
|--------|------|---------|
| `db_hnsw_nodes` | Gauge | HNSW node count |
| `db_hnsw_edges` | Gauge | HNSW edge count |
| `db_hnsw_search_duration_seconds` | Histogram | HNSW search duration |
| `db_hnsw_search_ef` | Gauge | search-time `ef` |

These MUST actually emit with the `008` label set while a search workload runs (FR-140 / SC-004). Declared-but-silent series are a defect.

## 2. Per-collection counters (FR-141 / `003` FR-044)

| Signal | Labels |
|--------|--------|
| access count | `type` (= name), `level`, `namespace`, `collection` |
| hit/miss (index/cache where applicable) | same |
| operation duration | same (histogram) |
| segment/indexed/deleted counts | same (optimizer observability, FR-094) |
| recall gate result | `ef`, `collection` |

Container-level series aggregate to type level so a namespace with many collections does not force per-collection scraping (`003` R21 pattern).

## 3. Recall / quality gate (FR-142)

- The gate compares ANN results to **exact** (brute-force) results at defined `ef` values.
- It MUST record the **measured recall** and fail when the threshold is not met (SC-005) — it never passes unmeasured, and never only logs.
- The dev-dependency oracles (`instant-distance`, `fast-hnsw`, `vicinity`) provide an independent second opinion in tests (R30).

## 4. Label discipline

- Labels follow `008` conventions; only additions are made. Renaming or dropping an intent-`08` label requires a constitution amendment (Observability Contract).
- `db_hnsw_*` names stay exactly as frozen.
