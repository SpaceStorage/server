# Contract: Per-Collection Configuration, Strict Mode, Optimizers

Normative for FR-090–FR-094, US3. Each group is reported with its value and whether it is a **default** or **explicitly set**.

## 1. Config groups

| Group | Fields |
|-------|--------|
| **vector params** | per named vector: name, dimension, metric, datatype, index, quantization, cosine preprocessing |
| **HNSW config** | `m`, `ef_construct`, `full_scan_threshold`, `max_indexing_threads`, `on_disk`, `payload_m` |
| **optimizer config** | `indexing_threshold`, `memmap_threshold`, `deleted_threshold`, `max_segment_size`, `max_segment_count`, `vacuum` |
| **WAL config** | `013`-governed knobs (segment size, sync policy) exposed per collection |
| **quantization** | `mode` (scalar_int8/product/binary/packed), `rescore`, `oversampling`, `ignore` |
| **strict mode** | on/off + the constraint set it enforces |
| **sparse-vectors config** | declared sparse fields + optional IDF modifier |

- The description reports each value and marks default vs explicit (US3.1).
- Unknown/rejected config keys are refused naming the key (no silent acceptance).

## 2. Strict mode (FR-091)

| Condition | Strict ON | Strict OFF |
|-----------|-----------|------------|
| upsert naming an undeclared vector | refuse, naming the vector + declared vectors | documented permissive handling |
| wrong dimension | refuse (always, FR-004) | refuse (always, FR-004) |
| strict-filter rule (e.g. query on a field with no index where strict requires one) | refuse naming the constraint | fallback path with `index_used=false` |
| parameter that changes semantics | refuse naming the parameter | same (FR-083; never silently ignored) |

## 3. Aliases (FR-092)

- `alias -> collection` unique per namespace.
- Repoint is **atomic** (`arc-swap`): no reader observes a missing alias.
- An alias pointing at a deleted collection fails resolution with a named error; never silently retargeted.

## 4. Optimizers (FR-094)

- Governed by `indexing_threshold`, `memmap_threshold`, `deleted_threshold`, `max_segment_size`, `max_segment_count`, and `vacuum`.
- A pass indexes/merges/vacuums segments on the **blocking pool**; the observable segment/indexed/deleted state reflects the pass.
- A crash mid-pass returns the collection to a consistent state; no partial index is served as complete (FR-122).

## 5. Validation and reporting

- Every group is validated on set; the description returns default-vs-explicit provenance.
- Optimizer state and segment counts are observable (also exposed as `db_*`/per-collection series per [observability.md](observability.md)).
