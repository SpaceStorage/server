# Implementation Plan: OpenSearch-Compatible Search Subsystem

**Branch**: `023-opensearch` | **Date**: 2026-11-30 | **Spec**: [spec.md](spec.md)

**Input**: Feature specification from `specs/023-opensearch/spec.md` (297 FRs `FR-OS-001…1912`, 11 user stories, a four-status capability matrix, and ten plan-phase open questions). Clarifications are closed (spec §Clarifications, 2026-11-30). Research: [research.md](research.md) (R1–R20). This plan writes **no implementation code** and touches **no existing spec or source file**.

## Summary

Turn `handler-elasticsearch` into a real OpenSearch-compatible subsystem by building the missing engine underneath it: a new `crates/search` that owns **segment layout** (term dictionary, postings, norms, doc values, stored fields, live bitmap), **analysis** (char filters → tokenizers → token filters), a **typed query AST** with one executor, **aggregations**, **index/shard lifecycle**, and a **persistence projection** onto the existing `SSB1` block format and `storage::wal`. The handler keeps its name and grows a complete HTTP/1.1 layer plus the OpenSearch route tree; `types` registers `document_index` (L2) and `search_index` (L3) through the `003` extension path with the baseline descriptor set untouched; `config` learns `protocols.opensearch` (with `protocols.elasticsearch` as an alias) and stops silently dropping unknown protocol blocks; `compat` classifies every new verb in the same increment as its route; `node` injects the engine into the existing port handler.

Nothing is borrowed twice. Bytes are `codec` + `storage`; distribution is `004`/`012`; identity is `tenancy`/`authz`; lifecycle leadership is `006`; metrics are `008`; k-NN is a projection over `020`; time series is a projection over `021`. The feature is **complete-product only** (`016` unchanged; first binary, `017` Redis, `019` S3, `020` vector, `021` time series and the Prometheus handler must stay green).

Correctness is the deliverable: every capability row resolves to a named `os_*` conformance test or a named refusal probe, and the generated capability matrix is the release artifact.

**Increment 1 is fixed** as the first implementable slice: the `crates/search` skeleton with `mapping`/`analysis`/`seg`/`store`/`query`/`aggs`/`index`, HTTP/1.1 completion and a real core route table in `handler-elasticsearch`, `document_index`/`search_index` registration, config/entrypoint/compat/node wiring, an `opensearch_core` conformance module with a live-TCP harness, and a two-layer crash proof. It is specified to the file level in §"Increment 1".

## Technical Context

**Language/Version**: Rust edition 2024, `rust-version` 1.88 (workspace `Cargo.toml`). Same Cargo workspace as `001`–`022`. Tokio async/await throughout; no blocking work on Tokio workers.

**Primary Dependencies**:

- **New runtime dependency (one)**: `flate2` with `default-features = false, features = ["rust_backend"]` — pure Rust through `miniz_oxide`, no `*-sys`, no C build step. Required by FR-OS-104 (`Content-Encoding: gzip`, `Accept-Encoding` responses). Justified in Complexity Tracking. It is the **only** new crate this feature adds.
- **New dev-dependency**: none beyond the workspace's existing `tokio`, `serde_json`, `tempfile`-class test tools already used by `crates/conformance`.
- **Reused workspace dependencies** (already in `Cargo.toml`/`Cargo.lock`): `serde`/`serde_json` (DSL, metadata, matrix), `bytes`, `uuid`, `crc32fast` (via `codec`), `memmap2` (segment mmap), `roaring` (postings for dense filters, live bitmap, delete delta), `arc-swap` (searcher generation), `parking_lot` (short critical sections), `unicode-segmentation` (UAX #29 `standard` tokenizer), `unicode-normalization` (ASCII folding), `regex` (pattern tokenizer, grok, `regexp` query), `snap`/`lz4_flex`/`structured-zstd` (block codecs), `rand`/`getrandom`, `tracing`/`metrics` through `observability`.
- **In-house, no dependency**: the query AST and executor, the analysis chain, the segment writer/reader, the term dictionary and postings codecs, the doc-values codecs, the t-digest, the bounded script language, the SQL and PPL parsers, the ingest processor set, the capability-matrix generator, the HTTP/1.1 framing layer, and the benchmark corpus generator.
- **Existing crates reused at the seam**: `spacestorage-codec` (`SSB1` `BlockHeader`/`BlockFlags`/`crc32`, `Encoding`, `Codec`, `compress`), `spacestorage-storage` (`DriveWal`, `WalRecord`, `WalRecordType`, `SyncMode`, group commit, `append_durable*`), `spacestorage-types` (`TypeDescriptor`, `TypeCatalog`, `ContainerCatalog`, `ValueDomain`, `HyperLogLog`), `spacestorage-query` (`PlannerEngine`, `LogicalRequest`, `QueryOptions`, capability seam), `spacestorage-compat` (`ProtocolId`, `DialectProfile`, classify matrix), `spacestorage-protocol-core` (request-line/target helpers), `spacestorage-observability` (`Registry`, frozen families), `spacestorage-placement`/`-replication`/`-internode`, `spacestorage-crypto`, `spacestorage-clocks`, `spacestorage-tenancy`/`-authz`, `spacestorage-controlplane`, `spacestorage-backup`, `spacestorage-admin-ui`.
- **Consumed, not modified**: `crates/vector` (R14/R15 of `020`), `crates/timeseries` (R21 of `021`), `crates/handler-prometheus`.

**Storage**: Search content lives under the existing per-container path `<storage.data_dir>/ns/<namespace>/<container>/`:

```text
search/<index-uuid>/<shard>/
├── manifest.json          # generation, seq_no watermark, primary_term, segment set, delete files
├── seg/<segment-uuid>.seg # SSB1 blocks + SGF1 footer (contracts/segment-format-v1.md)
├── deletes/<segment-uuid>.del  # roaring bitmap delta (R5)
└── wal/<lsn>.wal          # storage::wal, SearchTxn payloads (contracts/persistence-v1.md)
```

Index metadata (`settings`, `mappings`, `aliases`, templates, data streams, ISM policies, pipelines, scripts, repositories) lives in `ContainerCatalog` rows + control-plane state — **never** as a search index (FR-OS-004). Segment blocks pass through `codec`'s fixed pipeline `encode → assemble → compress → encrypt → store`; `_source`, doc values and postings are never re-derived per request (FR-OS-1707).

**Testing**: `cargo test -p spacestorage-conformance --features complete-product` is the merge gate (FR-OS-1802). New modules: `opensearch_core` (Increment 1), `opensearch_mapping`, `opensearch_analysis`, `opensearch_search`, `opensearch_aggs`, `opensearch_index`, `opensearch_durability`, `opensearch_vector`, `opensearch_timeseries`, `opensearch_lifecycle`, `opensearch_ingest`, `opensearch_sql`, `opensearch_cluster`, `opensearch_security`, `opensearch_pipeline`, `opensearch_ui`, `opensearch_capability`; test names follow `os_<domain>_<capability>_<case>` (FR-OS-1801). Unit tests per `crates/search` module. Level 3 is a **live** server over loopback TCP (`tests/support/os_live.rs`), the pattern already used by `tests/support/ts_live.rs` and `redis_live`. Differential evidence is opt-in (`OS_DIFFERENTIAL_ENDPOINT`), recorded `unverified` without it (FR-OS-013/1803).

**Target Platform**: Linux x86_64/aarch64 servers; macOS for development.

**Project Type**: Cargo workspace extension — one new library crate (`crates/search`), additive surfaces in `handler-elasticsearch`, `types`, `config`, `compat`, `node`, `conformance` (+ `observability`, `admin-ui`, `release-profile` later). No new binary; no new handler name (R14).

**Performance Goals** (declared, evidence-backed per FR-OS-1701–1706 and R8): bulk ≥ 8 000 docs/s per vCPU at 1 000-doc bulk on `os_perf_v1`; `term` p50 ≤ 4 ms / p99 ≤ 25 ms; 3-clause `bool` p50 ≤ 9 ms / p99 ≤ 60 ms; filtered `date_histogram` + `terms` p50 ≤ 40 ms / p99 ≤ 250 ms on 5 M docs × 2 indices × 5 shards; restart-to-searchable ≤ 30 s for 50 shards; merge/refresh/fsync never on Tokio workers. Numbers are gated by the committed benchmark artifact, not asserted here.

**Constraints**:

- No database request work blocks a Tokio worker; fsync, large block IO, mmap, merge, snapshot and compression of large blocks run on the dedicated blocking pool through the single `crates/search/src/store/blocking.rs` seam (constitution II, FR-OS-1716).
- Write acknowledgement counts toward quorum only after the `013` durable contract (FR-OS-317); weaker modes are reported.
- No second block/log/storage format (FR-OS-003); no parallel type hierarchy (FR-OS-006); no second identity store (FR-OS-005).
- Every query carries a timeout and a quorum level (`005` FR-023/024); a search past `?timeout` returns partial results with `timed_out: true` (FR-OS-111).
- A segment version other than `1` is refused with a named error; silent reinterpretation is forbidden (spec Assumption "Segment format evolution is versioned and refusing").
- `_source` filtering is applied on read; `_source: false` is reported, never reconstructed (FR-OS-313).
- Aggregations are exact except declared approximate `cardinality` and `percentiles` (R18, FR-OS-708).
- Unknown query types/parameters, unknown field types, and unknown aggregation types are refused naming the element; no clause is silently ignored (FR-OS-414/618/714).

**Scale/Scope**: 33 field datatypes, 13 named analyzers + custom chains, ~40 query families, ~30 bucket/metric/pipeline aggregations, 5 protocol-adjacent surfaces (DSL, SQL, PPL, ingest, search pipelines), 14 audit domains, 4 statuses, 1 handler, 1 engine; roughly **45–70 k net new lines** across `crates/search` (~35–55 k), `handler-elasticsearch` (~4–6 k), `types`/`config`/`compat`/`node` (~1–2 k), `conformance` (~6–10 k), `admin-ui` (~3–5 k in the UI increment).

## Constitution Check

*GATE: must pass before Phase 0 research. Re-checked after Phase 1 design.*

### Pre-research gate

| # | Principle | Gate for this feature | Status |
|---|-----------|------------------------|--------|
| I | Rust-Only Stack | One new runtime dep (`flate2`, `rust_backend` = pure Rust). Everything else reuses the workspace. No `*-sys`, no C, no `protoc`, no JVM. Segment/query/analysis/script engines are in-house. | PASS |
| II | Fully Asynchronous Tokio Runtime | HTTP, search, bulk and index paths are `async`. Segment writes, fsync, mmap, merge and snapshot go to `spawn_blocking`/the `013` pool; durable ack waits on the `013` contract. No `std::fs` on a worker. | PASS |
| III | Single-Process Multithreaded Monolith | `crates/search` is a library in `spacestoraged`; the handler is one more entrypoint in the same process. No sidecar, no second binary. | PASS |
| IV | Type-Driven Multiparadigm | Implements `types` names through the extension path: `search_index` (L3), `document_index` (L2), plus field/analyzer/query/agg registries. No parallel hierarchy; no `L0_CREATABLE` mutation (R13). | PASS |
| V | Protocol Compatibility on Distinct Ports | The OpenSearch surface is an additional protocol on its own entrypoint (`MAY add extra protocols`). `opensearch`/`elasticsearch` are config aliases for the same handler; no second route tree. | PASS |
| VI | Every Node Is a Request Coordinator | Any node with an OpenSearch entrypoint serves the route tree and fans out shard work through `004`/`012`, with scatter/gather and per-shard `_shards` reporting. | PASS |
| VII | Label-Based Planetary Placement | No new farness keys. Index/shard placement and replica anti-affinity reuse the container's existing labels; `planet` stays a label, never a quorum/HLC domain. | PASS (N/A) |
| VIII | Cassandra-Style Quorum with Protocol Defaults | Write/read quorum is the `004`/`012` knob; the handler consumes session/server defaults. `wait_for_active_shards` maps onto the existing quorum domain; no semantics redefined. | PASS |
| IX | Multi-Tenant Namespaces | Every index belongs to exactly one namespace; the authenticated principal is bound to one namespace; quotas stay owned by `007`/`015` and are enforced as named rejections. | PASS |
| X | Observability as a Product Surface | Adds `opensearch_*` and `opensearch_ui_*` families additively; no existing `008` label renamed or dropped. Rate and duration are emitted for search, index, merge, refresh, flush and breaker trips. | PASS |
| XI | Documented, Expandable Configuration | `protocols.opensearch`, index settings, breaker budgets, merge tiers, HTTP limits and the version band are documented with starter examples; field types, analyzers, query and aggregation kinds are open registries; the matrix ships in two formats. | PASS |
| XII | Raft Controller Elections and Local Restore | Index/lifecycle/metadata writes go through `controlplane`; lifecycle has a single executor per policy via leadership; content restores from WAL replay + segments at boot. No search-specific Raft. | PASS |
| XIII | Security Defaults for Data and Roles | Segment blocks and `_source` pass through the per-container AEAD pipeline; keys resolve through `014` `KeyAuthority`; `demo:demo` is removed before any authenticated surface is claimed (FR-OS-005); every route resolves through `tenancy`/`authz`. | PASS |
| Arch. Contracts | One engine, one handler; no parallel type hierarchy; every storage need maps onto `codec`/`storage`; one frontend. | PASS |
| Observability Contract | No intent-`08` label renamed or dropped; new series are additive. | PASS |

**Gate result (pre-research)**: **PASS.** No principle is waived. Seven design tensions are recorded in Complexity Tracking: one new pure-Rust dependency (`flate2`), an in-house t-digest, a new crate (`search`) that is a library rather than a second engine, the `+5 → +7` type-count re-point, the numeric-range strategy (sorted doc values instead of a BKD tree), the two-layer crash proof with a documented limitation until the durability increment, and `_source` stored as compressed JSON rather than a re-encoded document.

### Post-design re-check

| # | Principle | What design changed | Status |
|---|-----------|---------------------|--------|
| I | Rust-Only | Only `flate2`/`miniz_oxide` added, pure Rust. t-digest and script language implemented in-crate. | PASS |
| II | Async Tokio | Segment writer and reader are synchronous by design and every call site goes through the `crates/search/src/store/blocking.rs` seam (Phase-1 T030a/T030b, `spawn_blocking`/`block_in_place`); mmap is opened on the blocking pool; the search executor is CPU-bound and runs on a bounded compute pool, never a Tokio worker for long queries (R2/R6). | PASS |
| III | Monolith | No new process; benchmark/corpus binaries are `[[bin]]` test utilities in the same crate, not a service. | PASS |
| IV | Type-Driven | Two descriptors, four registries, additive; `complete_product_base()` unchanged (R13). | PASS |
| V | Distinct Ports | `protocols.opensearch` + alias; one handler; `compat` verbs land with routes (R14). | PASS |
| VI | Coordinator | Scatter/gather over shards with per-shard errors; no coordinator-local shard state. | PASS |
| VII | Placement | No new labels; index/shard assignment consumed from `004`. | PASS (N/A) |
| VIII | Quorum | `wait_for_active_shards`, `?timeout`, `?refresh` map onto `004`/`013` without redefinition (R15). | PASS |
| IX | Namespaces | Index names resolve inside the principal's namespace; cross-namespace index expressions are refused. | PASS |
| X | Observability | `opensearch_index_*`, `opensearch_search_*`, `opensearch_merge_*`, `opensearch_breaker_*`, `opensearch_http_*`, `opensearch_ui_*` added; existing families untouched. | PASS |
| XI | Config | All knobs documented in `contracts/` and `quickstart.md`; unknown protocol blocks now error (R14). | PASS |
| XII | Raft | Metadata and lifecycle via control plane; local restore from WAL + segments (R15). | PASS |
| XIII | Security | AEAD for blocks, `authz` for routes, no hardcoded credential; TLS from the transport layer. | PASS |
| Arch. Contracts | `search` is the engine, `handler-elasticsearch` is the handler; segment layout is `SSB1`; the UI is `admin-ui` maud + tokens. | PASS |
| Observability Contract | Additive only. | PASS |

**Gate result (post-design)**: **PASS.** The Complexity Tracking entries are justified tensions, not violations.

## Project Structure

### Documentation (this feature)

```text
specs/023-opensearch/
├── plan.md                       # this file
├── research.md                   # R1–R20 (Phase 0)
├── data-model.md                 # entities, invariants, state machines, persistence ownership (Phase 1)
├── quickstart.md                 # build/run/validate guide (Phase 1)
├── contracts/
│   ├── segment-format-v1.md      # SGF1 footer, SSB1 sections, encodings, block sizes, live bitmap
│   ├── http-surface-increment1.md# HTTP/1.1 behaviour, Inc-1 route table, envelope, params
│   ├── query-ast-v1.md           # typed AST, DSL lowering, Inc-1 clauses, script grammar
│   ├── analysis-v1.md            # analysis chain, Inc-1 components, determinism, offsets
│   ├── persistence-v1.md         # on-disk layout, SearchTxn WAL payload, recovery, crash points
│   └── capability-matrix.md      # matrix schema, generator contract, CI gate, statuses
├── artifacts/
│   ├── README.md                 # what is generated vs hand-written, M0 seeding
│   ├── capability-matrix.source.json  # generator input skeleton (domains, schema, no rows yet)
│   ├── perf-profile.json         # os_perf_v1 hardware + corpus seed (R8)
│   └── differential.example.yml  # opt-in reference endpoint shape (no secrets)
├── discovery/audit.md            # existing
├── checklists/requirements.md    # existing
└── tasks.md                      # /speckit-tasks — NOT created here
```

### Source Code (repository root)

```text
Cargo.toml                                   # + crates/search member; + flate2 (rust_backend)
crates/
├── search/                                  # NEW — spacestorage-search
│   ├── Cargo.toml
│   ├── src/
│   │   ├── lib.rs                           # SearchEngine facade, SharedSearchEngine, capability impl
│   │   ├── error.rs                         # SearchError → documented error types
│   │   ├── compat.rs                        # version band, header set, media types
│   │   ├── mapping/
│   │   │   ├── mod.rs
│   │   │   ├── datatype.rs                  # FieldTypeId + 33 datatypes + capabilities
│   │   │   ├── field.rs                     # FieldMapper, multi-fields, parameters
│   │   │   ├── dynamic.rs                   # dynamic templates, date/numeric detection
│   │   │   ├── registry.rs                  # FieldTypeRegistry (additive)
│   │   │   └── validate.rs                  # additive updates, limits, unknown-type refusal
│   │   ├── analysis/
│   │   │   ├── mod.rs                       # AnalysisChain, AnalyzerRegistry
│   │   │   ├── char_filter.rs               # html_strip, mapping, pattern_replace
│   │   │   ├── tokenizer.rs                 # standard/whitespace/keyword/…/uax_url_email
│   │   │   ├── token_filter.rs              # lowercase/asciifolding/stop/stemmer/synonym/…
│   │   │   ├── normalizer.rs
│   │   │   └── token.rs                     # Token {term, position, start, end, kind}
│   │   ├── seg/
│   │   │   ├── mod.rs                       # SegmentId, SGF1 constants, refuse-on-version
│   │   │   ├── footer.rs                    # footer encode/parse (R2)
│   │   │   ├── writer.rs                    # SectionWriter, block assembly via codec
│   │   │   ├── reader.rs                    # mmap reader, chunk-index lookup
│   │   │   ├── terms.rs                     # front-coded sorted term blocks (R3)
│   │   │   ├── postings.rs                  # delta1 doc ids, freqs, positions
│   │   │   ├── docvalues.rs                 # DV_ORD / DV_NUM / DV_SORTED (R4)
│   │   │   ├── stored.rs                    # _source block, read-side filtering
│   │   │   ├── norms.rs                     # u32 field length, delta1
│   │   │   ├── live.rs                      # base roaring bitmap + delete delta
│   │   │   └── merge.rs                     # k-way merge, delete baking, tiered policy
│   │   ├── store/
│   │   │   ├── mod.rs                       # IndexStore, ShardStore
│   │   │   ├── blocking.rs                  # blocking-pool seam: run_blocking, ExecContext, SeamLog
│   │   │   ├── manifest.rs                  # generation, seq_no, primary_term, segment set
│   │   │   ├── searcher.rs                  # ArcSwap<SegmentSet> generation
│   │   │   ├── wal.rs                       # SearchTxn encode/decode over storage::wal
│   │   │   ├── recovery.rs                  # replay, truncated tail, orphan reaping
│   │   │   └── lifecycle.rs                 # open/close, refresh interval, flush checkpoint
│   │   ├── query/
│   │   │   ├── mod.rs
│   │   │   ├── ast.rs                       # QueryAst, Sort, SourceFilter, SearchAfter
│   │   │   ├── parse.rs                     # DSL JSON → AST, pointer-accurate errors
│   │   │   ├── exec.rs                      # the single executor
│   │   │   ├── score.rs                     # BM25, constant, function, dis_max, boost
│   │   │   ├── collect.rs                   # top-k, sort, collapse, pagination
│   │   │   └── script.rs                    # bounded expression language (R9)
│   │   ├── aggs/
│   │   │   ├── mod.rs                       # AggregationRegistry
│   │   │   ├── bucket.rs                    # terms/date_histogram/histogram/range/…
│   │   │   ├── metric.rs                    # avg/sum/stats/extended_stats/…
│   │   │   ├── pipeline.rs                  # bucket_script/derivative/cumulative_sum/…
│   │   │   ├── tdigest.rs                   # in-crate MergingDigest (R10)
│   │   │   └── tolerance.rs                 # declared tolerances (R18)
│   │   ├── index/
│   │   │   ├── mod.rs                       # IndexHandle, ShardHandle
│   │   │   ├── crud.rs                      # create/get/delete, settings, mapping update
│   │   │   ├── metadata.rs                  # settings/mappings/aliases → ContainerCatalog rows
│   │   │   ├── document.rs                  # index/get/delete/update, versioning, seq_no
│   │   │   ├── bulk.rs                      # NDJSON action stream, per-item result
│   │   │   ├── refresh.rs                   # memtable → segment, ArcSwap publish
│   │   │   ├── flush.rs                     # fsync + translog checkpoint
│   │   │   └── stats.rs                     # _stats/_segments/_recovery real counters
│   │   ├── breaker/
│   │   │   ├── mod.rs                       # reservation accounting (R7)
│   │   │   └── metrics.rs
│   │   ├── capability/
│   │   │   ├── mod.rs                       # const source table (feature_id rows)
│   │   │   └── generate.rs                  # JSON + MD emitter, --check
│   │   ├── metrics.rs                       # opensearch_* families
│   │   └── bin/{os-capability-matrix.rs, os-seginfo.rs, os-bench.rs}
│   └── tests/
│       ├── seg_roundtrip.rs
│       ├── footer_refusal.rs
│       ├── analysis_golden.rs
│       ├── off_worker.rs                    # blocking-seam proof (T030a)
│       ├── index_metadata_restart.rs        # catalog metadata round-trip (T053b)
│       ├── query_ast_fuzz.rs
│       ├── wal_replay.rs                    # always-on crash proof (R20)
│       └── support/{mod.rs, corpus.rs, ground_truth.rs}
│
├── handler-elasticsearch/                   # EXTEND (name unchanged — FR-OS-002)
│   └── src/
│       ├── http/{mod.rs, request.rs, response.rs, chunked.rs, compression.rs, errors.rs}
│       ├── router.rs                        # real route table (prefix tree, not a match arm list)
│       ├── dispatch.rs                      # classify-gated verbs → search engine
│       ├── handler.rs                       # accept loop, auth, limits, headers, reason phrases
│       └── routes/{index.rs, document.rs, search.rs, cat.rs, cluster.rs}
│
├── types/                                   # EXTEND
│   └── src/{search_inventory.rs (NEW), catalog.rs, lib.rs}
│
├── config/                                  # EXTEND
│   └── src/{model.rs, resolve.rs, tests}
│
├── compat/                                  # EXTEND
│   └── src/matrix.rs                        # classify_elasticsearch verbs (same increment)
│
├── node/                                    # EXTEND
│   └── src/{lib.rs, handler/mod.rs, handler/elasticsearch.rs}
│
├── conformance/                             # EXTEND
│   ├── Cargo.toml                           # feature `opensearch` folded into complete-product
│   └── tests/
│       ├── opensearch_core.rs
│       ├── os_crash.rs                      # OS_CRASH_E2E=1
│       └── support/os_live.rs
│
└── admin-ui/                                # EXTEND (UI increment only)
    └── src/{charts.rs, pages/opensearch/*}
```

**Structure Decision**: One new library crate (`crates/search`) plus additive edits in six existing crates and the conformance suite. The crate boundary is deliberate: the segment/query/analysis engines are unit-testable without a socket, while `handler-elasticsearch` stays a protocol adapter that translates HTTP into `search` calls. No `handler-opensearch`, no `searchd` binary, no `search-core`/`search-api` split — the spec forbids a parallel hierarchy and the constitution forbids a second process.

## Architecture decisions

| # | Decision | Rationale | Rejected |
|---|---|---|---|
| AD-1 | Segment = `SGF1` footer over `SSB1` blocks; search owns layout, `codec` owns framing | Inherits compression, AEAD, CRC and refuse-on-version; one block format (FR-OS-003) | bespoke segment header; per-field blobs |
| AD-2 | Front-coded sorted term dictionary + sparse prefix directory; no FST | No new crate; exact prefix/range/wildcard; reuses `DELTA1`/`snappy` | `fst`; hash map; per-doc term lists |
| AD-3 | Doc values columnar from day one; `DV_ORD` (dictionary) + `DV_NUM` (doc order) + `DV_SORTED` (value order) | Random fetch and range both block-local; aggs never reparse `_source` | `_source` reparse; single column |
| AD-4 | Numeric/date queries binary-search `DV_SORTED`; no BKD tree | Exact, one structure, block pruning; simpler than points | BKD; linear scan; term-per-value |
| AD-5 | Base live bitmap in the segment + per-shard `.del` delta; merge bakes | Deletes never rewrite a segment; `ArcSwap` generations stay cheap | in-place bitmap; copy-on-write |
| AD-6 | Norms = exact `u32` field length (not a lossy byte) | Exact BM25 with a declared tolerance; no borrowed encoding | Lucene 256-entry norm table |
| AD-7 | One typed `QueryAst`, one executor; SQL/PPL/DSL all lower into it | Makes "one executor" checkable via `_explain`/`_translate` (FR-OS-1207) | per-language executors |
| AD-8 | Bounded expression script language, parse-time refusal with position | Constitution I; fuzzable; honest refusal (FR-OS-1909) | JVM Painless; Rhai; JS engine |
| AD-9 | HLL from `types::l0`; t-digest in-crate MergingDigest | No new dep; deterministic merge order; serializable centroids | `tdigest` crate; fixed histograms |
| AD-10 | Tiered merge policy (16 MiB → 4 GiB, 8 per tier, 33% deletes) | Documented defaults; bounded background work; reclaims deletes | size-tiered only; fixed count |
| AD-11 | Breakers reserve bytes before allocation; documented `indices.breaker.*` names | Prevents OOM; operator config is meaningful | bucket counting; RSS sampling |
| AD-12 | `flate2` with `rust_backend` is the only new crate | FR-OS-104 needs gzip; pure Rust, no C | `hyper`; `libflate`; hand-written DEFLATE |
| AD-13 | `protocols.opensearch` + `elasticsearch` alias; unknown protocol blocks error | FR-OS-009; fixes the live silent-drop bug | new handler name; `_ => {}` |
| AD-14 | Two descriptors (`search_index` L3, `document_index` L2); datatypes are registries | Additive; baseline untouched; `_field_caps` needs parameters | 33 descriptors; L0 mutation |
| AD-15 | `SearchTxn` in `storage::wal` `Put`/`Delete` + `TxnMarker` checkpoints | No second log; group commit, fsync pool, replay inherited | search-private log; Raft-index seq_no |
| AD-16 | Server-rendered inline SVG charts in `admin-ui` | Accessible, no runtime download, no framework | Chart.js; `plotters`; client SVG |
| AD-17 | Capability matrix from a compiled `const` table, `--check` byte-diff | Evidence resolves against the same crate; no hand edits | hand-maintained YAML; doc scraping |
| AD-18 | Inc-1 crash proof = always-on WAL replay + opt-in `OS_CRASH_E2E` | Real durable proof in the default gate; honest limitation | subprocess-only; `#[ignore]` |

## Complexity Tracking

> Justified tensions, not constitution violations. Each row names the simpler alternative that was rejected.

| Tension | Why needed | Simpler alternative rejected because |
|---|---|---|
| One new runtime dependency (`flate2` + `miniz_oxide`, `rust_backend`) | FR-OS-104 requires gzip request/response; responses must be compressed without buffering the whole body | Hand-written DEFLATE is a large security-sensitive surface (FR-OS-1712); `libflate` is a second inflate; skipping gzip violates a MUST |
| In-house t-digest | No t-digest crate in `Cargo.lock`; cross-shard percentiles need a deterministic, mergeable, bounded representation | The `tdigest` crate's merge order is not ours to fix, so percentile results could differ per shard order; fixed histograms fail FR-OS-708 |
| New crate `crates/search` (~35–55 k lines) | The engine is a distinct concern from protocol translation and must be unit-testable without a socket; the spec forbids a second handler/process but not a library | Putting 55 k lines in `handler-elasticsearch` couples HTTP framing to segment IO and makes fuzzing impossible; a second *process* is forbidden by constitution III |
| `complete_product()` count assertion moves `+5 → +7` | Two new additive descriptors must be registered (FR-OS-006); the assertion sums all extensions | Loosening the assertion to `>=` would hide a regression; leaving it at `+5` would fail; not registering the types would violate the spec. The baseline proof is unchanged and a new exact-delta test is added (FR-OS-1808 declared change) |
| Numeric range via `DV_SORTED` instead of a BKD tree | Exact results with one structure and block pruning; no second writer/reader/merge surface | A BKD tree adds a large new index structure with its own correctness and merge semantics for no gain on the declared envelope; a linear scan violates FR-OS-1707 |
| Inc-1 crash coverage is two-layer with a documented limitation | `SIGKILL` across every lifecycle stage is only meaningful once merge/snapshot/transform exist; the durable contract is provable now at the WAL boundary | Waiting for the durability increment leaves the core untested; claiming full `SIGKILL` coverage now would be false (FR-OS-011/1711) |
| `_source` stored as compressed JSON, not a re-encoded document | Preserves unknown fields and key order; filtering is on read (FR-OS-313) | Re-serializing loses fields and makes `_source: false` indistinguishable from data loss |

## Increment plan

Dependency order is strict for the first five increments and then forks; every increment ends at a **green conformance profile** and a **regenerated capability matrix** whose changed rows cite the new tests.

```text
Inc-1  core segment + HTTP + document CRUD + registration + wiring + crash proof
  └─ Inc-2  mapping depth + analysis + lexical search (term/match/bool/range) + BM25
       └─ Inc-3  aggregations + doc values + breakers + _msearch/_count/_field_caps
            ├─ Inc-4  index management depth (aliases, templates, stats, open/close, forcemerge)
            │    └─ Inc-5  durability hardening + merge + full crash matrix + snapshot
            ├─ Inc-6  vector projection (020) + hybrid + score projection
            └─ Inc-7  time-series projection (021) + TSDS + date_nanos
                 └─ Inc-8  data streams + lifecycle (ISM/ILM) + rollover
  Inc-9  ingest pipelines + stored scripts + SQL/PPL      (needs Inc-2, Inc-4)
  Inc-10 cluster/node/cat/task/security                   (needs Inc-4, Inc-5)
  Inc-11 search pipelines + transforms + federation       (needs Inc-3, Inc-6, Inc-8, Inc-9)
  Inc-12 Web UI                                          (needs Inc-10, Inc-11)
  Inc-13 capability matrix completion + differential + perf + fuzz + final audit (needs all)
```

| Inc | Scope (FR groups) | Exit gate |
|---|---|---|
| **1** | `FR-OS-001…006, 009, 012, 101…110, 112 (subset), 201…203, 205 (basic), 301…312, 317, 401 (registry), 501…505 (Inc-1 component subset), 601 (match_all/term/terms/ids/bool/range/exists/match/match_phrase/constant_score), 1301, 1308, 1309, 1317, 1707, 1716, 1720, 1801` | `cargo test -p spacestorage-conformance --features complete-product` with `opensearch_core` green; `cargo test -p spacestorage-search`; `cargo test -p spacestorage-config`; matrix regenerates byte-identically; existing first-binary/`017`/`019`/`020`/`021` suites unchanged |
| **2** | `FR-OS-401…416, 501…511, 601…622 (lexical), 1707` | `opensearch_mapping`, `opensearch_analysis`, `opensearch_search` green; property tests for analysis offsets and AST round-trip; mismatch/refusal probes for unknown types/params |
| **3** | `FR-OS-701…714, 605, 607, 622, 1703` | `opensearch_aggs` green incl. exact-vs-ground-truth, t-digest/HLL tolerance, hostile-aggregation breaker test (no OOM), `_msearch`/`_count`/`_field_caps` consistency |
| **4** | `FR-OS-206…219, 102…114, 1301 (health), 1317` | `opensearch_index` green; forced green/yellow/red; alias atomicity; template simulation; stats/segments/recovery counters |
| **5** | `FR-OS-1711, 1704, 1718, 1311, 1314` | `opensearch_durability` green; `OS_CRASH_E2E=1` matrix; merge reclaim bound on `os_perf_v1`; snapshot restore |
| **6** | `FR-OS-801…816, 807, 1705` | `opensearch_vector` green; filtered-ANN exact set; score monotonicity; `020` suite unchanged |
| **7** | `FR-OS-901…912, 908` | `opensearch_timeseries` green; DSL vs PromQL equality on fixture; millisecond path byte-identical; `021` unchanged |
| **8** | `FR-OS-1001…1012, 213, 1004` | `opensearch_lifecycle` green; rollover conditions; single executor after restart; hidden-index expansion |
| **9** | `FR-OS-1101…1110, 1909, 1201…1209` | `opensearch_ingest`, `opensearch_sql` green; simulate == real; SQL/PPL/DSL identical rows; script refusal positions |
| **10** | `FR-OS-1301…1317, 1401…1411` | `opensearch_cluster`, `opensearch_security` green; no hardcoded status; denial tests on every route class; audit events |
| **11** | `FR-OS-1501…1508, 1907` | `opensearch_pipeline` green; normalization matches `_search`/`_msearch`; foreign-cluster refusal probe |
| **12** | `FR-OS-1601…1626` | `opensearch_ui` green with the no-mock rule, axe checks, 360 px / 200% zoom, chart table twin |
| **13** | `FR-OS-010, 011, 013, 1801…1815, 1701…1706, 1712…1719, 1901…1912` | Full matrix generated with every row's evidence resolving; differential report; fuzz corpus clean; `SC-001…SC-012` evidenced |

### Increment 1 — pinned scope (the first implementable slice)

**Goal**: a stock client can create an index with a mapping, index/get/delete documents (single and `_bulk`), refresh, flush, search with `match_all`/`term`/`terms`/`ids`/`bool`/`range`/`exists`/`match`/`match_phrase`, read `_cat/indices`, and get a computed `_cluster/health` — against a real segment/WAL engine, with `os_*` conformance and a crash proof. No aggregations beyond `value_count`, no lifecycle, no vector/TSDS, no UI.

**Steps, in order** (each step compiles and its own tests pass before the next):

1. **Workspace + crate skeleton.** Add `crates/search` to workspace members; `flate2` workspace dep with `rust_backend`; `crates/search/Cargo.toml`, `src/lib.rs` (`SearchEngine`, `SharedSearchEngine`, `SearchOptions`), `src/error.rs`.
2. **`types` registration.** `src/search_inventory.rs` with `search_index`/`document_index` descriptors and `search_descriptors()`; `TypeCatalog::register_search_extension()`; `TypeCatalog::search_registry()`; `complete_product()` call; update `catalog.rs:887` to `+7`; add `search_registration_is_additive_over_the_baseline`.
3. **`config` + entrypoint.** `ProtocolsDecl.opensearch` + `elasticsearch` alias; `resolve.rs` handling and `UnknownProtocolBlock` error; `EntrypointDecl.handler` alias `opensearch → elasticsearch`; config tests for both aliases and the unknown-block refusal.
4. **`compat` verbs.** Extend `classify_elasticsearch` with the Inc-1 verb set (R14); unit tests for `Must`/`MustNot`/profile gating.
5. **`mapping` module.** `FieldTypeId`, `FieldMapper`, `FieldTypeRegistry` for the Inc-1 subset (`text`, `keyword`, `long`, `integer`, `double`, `float`, `boolean`, `date`, `ip`, `object`, `nested`, `alias`), parameters (`index`, `doc_values`, `store`, `norms`, `ignore_above`, `null_value`, `format`, `dynamic`), additive update validation, unknown-type/param refusal.
6. **`analysis` module.** `Token`, `AnalysisChain`, `AnalyzerRegistry`; Inc-1 components: char filters `html_strip`/`mapping`/`pattern_replace`; tokenizers `standard`/`whitespace`/`keyword`/`letter`/`pattern`; filters `lowercase`/`asciifolding`/`stop`/`trim`/`length`/`truncate`/`unique`; built-in analyzers + normalizers; determinism + offset golden tests (`contracts/analysis-v1.md` §3).
7. **Blocking seam + `seg` module.** `store/blocking.rs` first — the `run_blocking`/`ExecContext`/`SeamLog` seam matching `crates/storage` and `crates/timeseries`, with a test that proves no blocking call runs on a Tokio worker, so every later segment/store/merge call site has one off-worker entry point. Then `SGF1` footer constants and encode/parse; `SectionWriter`/`SegmentWriter` over `codec`; `SegmentReader` over `memmap2`; `terms`, `postings`, `docvalues` (`DV_ORD`/`DV_NUM`/`DV_SORTED`), `stored`, `norms`, `live`; `CHUNK_INDEX`; refuse-on-version; unit round-trips and corrupted-footer tests.
8. **`store` module.** `IndexStore`/`ShardStore`, `manifest.json`, `ArcSwap<SegmentSet>`, `SearchTxn` over `storage::wal` (`Put`/`Delete`/`TxnMarker`), `recovery.rs` (replay, truncated tail), orphan reaping, `refresh`/`flush`.
9. **`query` module.** `QueryAst` for the Inc-1 subset (match_all/term/terms/ids/range/exists/match/match_phrase/bool/constant_score), DSL parser with JSON-pointer errors, `exec.rs`, BM25 `score.rs` over `NORMS`, `collect.rs` top-k + `from/size` + sort by `_doc`/keyword/numeric, `_source` filtering.
10. **`aggs` module (minimal).** `AggregationRegistry` + `value_count` and `terms` over `DV_ORD` (enough to prove the doc-values seam and the `_search` aggregation envelope); the full set lands in Inc-3.
11. **`index` module.** `create/get/delete` index with settings/mapping validation and `number_of_shards > 1` refused as `illegal_argument_exception`; `metadata.rs` persisting `settings`/`mappings`/`aliases` as `ContainerCatalog` rows through the durable hooks with a restart round-trip test; `document.rs` index/get/delete/update with `_version`/`_seq_no`/`_primary_term`, `version_type` internal/external/external_gte and `wait_for_active_shards`; `bulk.rs` NDJSON; `refresh.rs`; `flush.rs`; `stats.rs` minimal counters.
12. **HTTP/1.1 layer.** `src/http/{request,response,chunked,compression,errors}.rs`; `router.rs` prefix tree; `handler.rs` reason-phrase table, `Content-Encoding: gzip`, `Expect: 100-continue`, keep-alive/pipelining, 405 + `Allow`, 406/413/415/429, error envelope; `X-Elastic-Product`, `X-Opaque-Id`, version band.
13. **Routes.** `GET|HEAD /` (real cluster identity, configured band, no invented `lucene_version`), index CRUD + `HEAD`, `_mapping` get/put (basic) + `_mapping/field/{field}`, doc CRUD + `_create/{id}` + auto-id + `_update` (doc only), `_mget` (`/_mget`, `/{index}/_mget`), `_bulk`, `_search` (Inc-1 subset), `_count`, `_refresh`, `_flush`, `_delete_by_query`/`_update_by_query` (Inc-1 query/no-script subset), `_cat/indices`, `_cat`, `_cluster/health` (computed from a real `ShardState` accessor over the single local shard), `_nodes`, `_plugins`.
14. **`node` wiring.** `ElasticsearchPortHandler::with_search(...)`, `SessionState.search`, first-binary refusal when absent; wiring test in `handler/mod.rs`.
15. **Conformance.** `crates/conformance/tests/support/os_live.rs` (in-process engine over a loopback TCP listener + real HTTP client), `tests/opensearch_core.rs` with named `os_*` tests for every Inc-1 route and every refusal probe, `tests/os_crash.rs` gated `OS_CRASH_E2E=1`.
16. **Matrix skeleton.** `capability/mod.rs` with the Inc-1 rows, `bin/os-capability-matrix.rs`, `artifacts/capability-matrix.source.json` domains, `--check` in CI.

**Increment-1 exit gate (must all be true)**:

- `cargo test -p spacestorage-search` green (footer refusal, segment round-trip, analysis golden, WAL replay, `decode(encode(x)) == x` for every Inc-1 section).
- `crates/search/tests/off_worker.rs` green — every segment/mmap/fsync/flush/merge/snapshot observation is `ExecContext::OffWorker`; no blocking call runs on a Tokio worker.
- `crates/search/tests/index_metadata_restart.rs` green — `settings`/`mappings`/`aliases` round-trip through `ContainerCatalog` rows and are identical after restart.
- `cargo test -p spacestorage-conformance --features complete-product` green, including `opensearch_core` with a live TCP client and the `os_*` naming scheme.
- `cargo test -p spacestorage-config`, `-p spacestorage-compat`, `-p spacestorage-types`, `-p spacestorage-node` green; first-binary, `017`, `019`, `020`, `021` suites unchanged.
- Every Inc-1 capability row resolves to an existing named test; every `unsupported`/`partial` row has a probe that observes the refusal.
- No hardcoded `8.15.0`, no `"demo"` cluster UUID, no invented `lucene_version`, no `status_text` fallthrough to `"Error"`. `demo:demo` is unchanged as a compatibility fixture, `FR-OS-005` removal is a Phase-10 exit gate, and no Inc-1 row claims security.
- `OS_CRASH_E2E=1` passes locally, every acked document returns its pre-kill `_seq_no`/`_version`, and the job is recorded in CI as a release gate.

## Risks for the implement phase

1. **Segment-format correctness under merge** — a footer/offset bug only appears after a merge or a crash; mitigate with round-trip + corrupted-input fuzz in Inc-1 and the merge matrix in Inc-5.
2. **Term-dictionary memory pressure** — a 1 M-term field's directory and front-coded blocks can dominate heap; mitigate with the 128-term/4 KiB block, `max_expand_terms`, and a field-data breaker from Inc-3.
3. **Duplicate scoring semantics** — BM25 with exact `u32` lengths will not match Lucene bit-for-bit; mitigate with the declared tolerance (R18), `explain` arithmetic tests, and differential evidence marked `unverified` when no endpoint is configured.
4. **Config/alias drift** — `protocols.opensearch` vs `protocols.elasticsearch`, and `compat` verbs landing after their routes, would create a listener that never starts or a route that classifies `MustNot`; mitigate by landing config + entrypoint + compat + route in the same step (FR-OS-009) and by the alias/unknown-block tests.
5. **Conformance honesty** — the four-status matrix is easy to over-claim; mitigate with `--check` byte-diff, evidence resolution against the compiled test registry, and a rule that a route existing is never evidence (FR-OS-011/1813).
