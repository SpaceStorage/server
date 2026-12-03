# `spacestorage-search`

The engine behind the one `handler-elasticsearch` surface (`023`, Increment 1).
It is a library inside the single `spacestoraged` process: no second binary, no
second handler name and no second block format (`FR-OS-002`/`003`).

## Module map

| Module | Owns |
|---|---|
| `mapping` | field types, mappers, `dynamic`, additive update validation, object/alias graphs |
| `analysis` | tokens, char filters, tokenizers, token filters, analyzer registry, chain |
| `seg` | `SGF1` footer over `SSB1` blocks; terms, postings, doc values, stored, norms, live |
| `store` | shard layout, `manifest.json`, WAL payloads, recovery, the blocking seam |
| `query` | the one typed `QueryAst`, its executor, BM25 scoring, collection, `_source` filtering |
| `aggs` | aggregation registry, bucket/metric/pipeline analysis |
| `index` | index/shard lifecycle, document CRUD, bulk, refresh, flush, stats |
| `capability` | the compiled capability-matrix source table |
| `compat` | the advertised version band, headers and vendor media types |

## Invariants

### Bounded blocking pool

No database request work blocks a Tokio worker (constitution II; `FR-OS-1716`).
Segment writes, mmap opens, fsyncs, flushes, merges and snapshots all enter
through the single seam in `store::blocking` (`run_blocking`, `ExecContext`,
`SeamLog`), matching `spacestorage-storage`'s `run_blocking` and
`spacestorage-timeseries`'s `offload`. No module calls `std::fs` directly.
`parking_lot` guards are never held across an `.await`; the seam returns owned
data, never a guard. `crates/search/tests/off_worker.rs` proves every observation
is `ExecContext::OffWorker` and fails an inline `std::fs` call on the request
path by name.

### One block format

`SSB1` (`spacestorage-codec`) is the only block format. A segment is an `SGF1`
footer over `SSB1` blocks; compression, AEAD, CRC and refuse-on-version are
inherited, not re-implemented. A segment whose version is not `1` is refused with
`SegmentVersionRefused`; it is never reinterpreted.

### One engine, one handler

`handler-elasticsearch` translates HTTP into engine calls. It has no storage of
its own, no route tree of its own beyond the one route table, and no parallel type
hierarchy. Types are registered through the `003` extension path
(`search_index` L3, `document_index` L2) and index metadata is `ContainerCatalog`
state — never a search index (`FR-OS-004`).

### Refusals are named

Unknown field types, unknown field parameters, unknown query types and unknown
aggregations are refused naming the offending element (`FR-OS-414`/`618`/`714`).
`SearchError::code()` is the wire error type; there is no success constructor.
