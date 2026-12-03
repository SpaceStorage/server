# Phase 1 — Discovery and Architectural Audit: Native OpenSearch

**Status**: complete for the pre-specification gate.
**Scope**: `server/` workspace, 2026-11-30.
**Method**: full read of the constitution, `001`–`022` specs, and the code of
`vector`, `timeseries`, `storage`, `codec`, `types`, `query`, `ingest`,
`handler-elasticsearch`, `node`, `config`, `compat`, `conformance`, `admin-ui`.
Every claim below is anchored to a file a reviewer can open.

This document is input to `spec.md` (Phase 2). It does not implement anything
and it does not claim any OpenSearch feature as supported.

---

## 1. OpenSearch functional inventory

The functional specification is the official documentation tree
(<https://docs.opensearch.org/latest/>). It is decomposed into 14 domains. Each
domain becomes a chapter of `spec.md`, where every documented API and behaviour
gets a stable ID (`OS-<domain>-<n>`), a documentation reference, and a status.

| # | Domain | Documented surface (non-exhaustive) | Today |
|---|--------|--------------------------------------|-------|
| D1 | HTTP/REST core | `_cluster/*`, `_nodes/*`, `_cat/*`, `_tasks`, `_scripts`, `_snapshot/*`, `_plugins`, info/version, error envelope, content types, compression | 3 real routes, 4 stubs, no `root_cause`, no HEAD |
| D2 | Index & template management | create/get/delete index, `_mapping`, `_settings`, `_alias`, `_aliases`, component/index templates, `_reindex`, `_clone`, `_split`, `_shrink`, `_open`/`_close`, `_rollover` | `PUT /{index}` only, body ignored |
| D3 | Documents | index/get/delete/update, `_bulk`, `_mget`, `_create`, `_update_by_query`, `_delete_by_query`, `?refresh`, `?routing`, versioning, `_seq_no`/`_primary_term`, `_source` filtering | CRUD only, no bulk/update/versioning |
| D4 | Mappings | field types (all families), multi-fields, dynamic mappings/templates, `date` formats, `ignore_malformed`, `copy_to`, `fields`, runtime fields | none |
| D5 | Text analysis | analyzers, char filters, tokenizers, token filters, normalizers, language analyzers, synonyms, analysis API, built-in + custom analyzer registry | none (no tokenizer anywhere) |
| D6 | Search — DSL | full query family (match/term/range/bool/prefix/wildcard/regexp/fuzzy/query_string/nested/parent-child/geo/script), sorting, `_source`, highlighting, `explain`, `profile`, `search_after`, scroll, PIT, `_msearch`, `_count`, `_field_caps`, rescore, search templates | 5 hand-parsed clauses + single-field aggs; everything else → `SCRIPT` refusal |
| D7 | Aggregations | bucket/metric/pipeline/nested/reverse_nested, composite, filters, date_histogram, histogram, terms, significant_terms, cardinality, percentiles, scripted, runtime-field aggs | 6 closed aggregations, wrong `doc_count` semantics |
| D8 | Vector search | `knn` field, `_knn_search`, `knn` in `_search`, filters, `method`/`parameters`, exact/ANN, radial search, script scoring, hybrid, rescore, `_train_model`-backed neural search | engine exists (020) but score orientation, filters and multi-clause semantics do not match OpenSearch |
| D9 | Time series | data streams, TSDS (`index.time_series.*`), dimensions/metrics, `date_nanos`, ILM, downsampling, rollup, `_msearch` over data streams | LSM TSDB exists (021) with ms precision and no data-stream/ILM layer |
| D10 | Data streams & lifecycle | `_data_stream/*`, backing indices, generation/rollover, ILM policies & explain, templates composition | none |
| D11 | Ingest & pipelines | `_ingest/pipeline/*`, `_simulate`, all documented processors, Grok, enrich, geoip, script processor, `_nodes/ingest` | refusal stub; `crates/ingest` has Kafka/syslog ingestion, unrelated model |
| D12 | SQL & PPL | `_plugins/_sql`, `_plugins/_ppl`, cursor, `_explain`, translate, async | none |
| D13 | Security & cluster ops | security plugin (roles, users, tenants, API keys, audit), cluster settings, allocation explain, reroute, recovery, `_nodes/stats`/hot_threads, snapshots/restore, ISM, notifications, alerting, anomaly detection, ML | Basic auth with a hardcoded `demo:demo`; ILM/ML/CCR are refusals |
| D14 | Extensibility | stored scripts, search pipelines, index transforms, cross-cluster search/replication boundary, plugins/extensions boundary | none |

D1–D7 are the irreducible core. D8–D9 must integrate the 020 and 021 engines.
D10–D14 are real subsystems, not endpoints; each either gets a native
implementation or an explicit documented boundary.

---

## 2. Existing primitive reuse matrix

| OpenSearch concern | Native primitive today | Reuse verdict |
|---|---|---|
| Durability of writes | `crates/storage`: WAL segments `{drive}/wal/{seq:016}.wal`, record `len|crc|fmt|type|lsn|container|stamp|payload`, `Fdatasync/Fsync/None`, group commit 2 ms / 1 MiB (`storage/src/wal/{mod,record,group_commit}.rs`) | **Reuse directly** as the translog. Proven by `vector/src/persistence.rs:203`. |
| Block framing / compression / encryption | `crates/codec`: `SSB1` header + crc32 over plaintext + optional AEAD (AAD = container‖file‖block), encodings plain/delta/delta1/gorilla/dictionary/RLE, codecs none/snappy/zstd/lz4 (`codec/src/block.rs`, `codec/src/lib.rs`) | **Reuse** for postings, doc values, stored fields, norms. |
| Segment layout | `timeseries` part: one `SSB1` block per series, per-column encoding id, footer `meta json | labels json | sparse (id,offset) | crc`, tmp→fsync→rename→manifest→arc-swap (`timeseries/src/part/{mod,writer,reader}.rs`) | **Reuse the pattern**, not the code: documents need their own footer and per-field sections. |
| Inverted index | `LabelIndex`: `BTreeMap<name, BTreeMap<value, RoaringBitmap>>` of part-local ordinals, `TSIDX1` encoding, exact-value only (`timeseries/src/index/postings.rs`) | **Shape reuse only.** No analysis, positions, norms, df, scoring. |
| Type registration | `TypeCatalog` additive `register_descriptor`; `TypeDescriptor{level,kind,operations,schema_required,canonical_version,ann}` (`types/src/descriptor.rs:142`, `types/src/catalog.rs:57,85,100,146`); additivity asserted by count (`catalog.rs:887`) | **Reuse** — OpenSearch types register through the same path (`003` FR-045..049). |
| Container metadata & rows | `ContainerCatalog` `containers` + `rows: HashMap<ContainerId, HashMap<String,Vec<u8>>>` with durable hooks (`types/src/catalog.rs:153-577`) | **Reuse for metadata only.** Its row store is a JSON-blob KV; it is not a search index. |
| Query dispatch seam | `LogicalRequest` + `QueryEngine` capability traits, `EngineKind`, `NotSupportedByType` (`query/src/{request,engine,capability,error}.rs`) | **Extend** with document/search requests, or route at the handler; must keep `NotSupported` honest. |
| Vector search | `VectorEngine` collections, HNSW/ScaNN/KD/sparse/plain, filters, quantization, shards, WAL persistence (`vector/src/lib.rs`, `vector/src/index/*`) | **Reuse the engine**; adapt score/orientation and DSL translation in a projection layer. Do not fork it. |
| Time series | `timeseries::Engine` LSM parts, label index, eval kernels, retention, rollup, WAL, snapshots (`timeseries/src/lib.rs`) | **Reuse** as the storage tier behind time-series indexes/data streams. Do not fork it. |
| Placement / replication | `placement::plan_replicas`, `VectorCluster`/`DistributedCollection` fanout+quorum, `internode` HLC, membership (`vector/src/shard.rs`, `placement`, `internode`) | **Reuse** for shard allocation and writes; OpenSearch shard vocabulary maps onto it. |
| Auth / tenancy | `spacestorage_tenancy` session binding, quotas; Basic parsing in the ES handler | **Reuse**; replace hardcoded credential with the tenancy/identity store. |
| Observability | frozen metric catalog + per-subsystem series (`observability/src/catalog.rs`), `app_*`/`db_*` conventions | **Extend** with `opensearch_*` series; never rename existing ones. |
| Admin UI | `maud` server-rendered shell, vanilla JS poller, `ui.css` tokens, `/v1/ui/*` JSON, admin-proto write contract (`crates/admin-ui`, `crates/node/src/handler/admin_http.rs`) | **Reuse and extend**; no second frontend stack. |

---

## 3. Architectural gap analysis

### 3.1 Blocking gaps (nothing can be correct without these)

1. **No text analysis at all.** There is no tokenizer, char filter, token filter,
   normalizer, stemmer, or synonym set in the workspace (`grep` over `crates/`
   finds none). `fulltext_bm25` exists only as a registry string
   (`types/src/vector_inventory.rs:33`).
2. **No inverted index for documents.** `LabelIndex` indexes exact label values
   per series id; it has no terms, positions, frequencies, norms, or doc ids.
3. **No document model.** `Jsonb` is nominal: DDL assigns `ValueDomain::Utf8` to
   every column and rows are opaque JSON blobs re-parsed per access
   (`query/src/catalog_exec.rs:170,343`). There is no mapping, field tree,
   dynamic mapping, multi-field, or doc-value column.
4. **No segment/commit/refresh lifecycle for documents.** `storage::compaction`
   is a doc comment; `ContentStore` has no immutability, delete bitmap, or
   generation. OpenSearch's refresh/translog/flush/merge semantics cannot be
   expressed on it.
5. **No scoring engine.** No BM25, no `explain`, no collector, no
   top-k/aggregation pipeline over scores (`query/src/rank.rs` ranks *placement*).
6. **No query AST for search.** `LogicalRequest.filter` is a single-equality SQL
   string; there are no term/phrase/bool/nested/geo/script nodes.
7. **Handler is a route stub, not a server.** `router.rs:111-148` has 10 real
   routes; `GET /` and `_cat*` return constants; there is no `HEAD`, `_bulk`,
   `_mget`, `_update`, `_mapping`, `_settings`, `_alias`, `_cluster`,
   `_nodes`, `_count`, `_msearch`, `_refresh`, `_snapshot`. Error replies lack
   `root_cause`; status lines for 403/413/429 render as `HTTP/1.1 403 Error`
   (`handler.rs:269-278`).
8. **No `date_nanos`.** The whole time-series path is i64 milliseconds
   (`timeseries/src/model/sample.rs:351`); OpenSearch's ns precision and mixed
   precision ordering are not expressible.

### 3.2 Semantic gaps in the engines we must reuse

- Vector: engine scores are metric-native (`smaller_better` for L2/Manhattan,
  raw cosine in `[-1,1]`), while OpenSearch reports a larger-better `_score`
  (`vector/src/metric.rs:44-97`; ES renderer ignores the order,
  `handler-elasticsearch/src/dispatch.rs:410`). Only one `knn` clause, no radial
  search, no `script_score`, Qdrant-shaped filters, post-filter can under-return.
- Time series: no data streams/rollover, no ILM phases, no TSDS dimension/metric
  distinction, no ns precision, no block-level min/max or bloom pruning, pruning
  not even wired into scans (`timeseries/src/part/prune.rs` used only by tests).
- Storage: no compaction, checkpoint is a stub, `scan` sorts every key.

### 3.3 Non-gaps (do not rebuild)

Cluster membership, Raft control plane, quorum/placement, WAL framing +
group commit + encryption, codec block format, vector ANN algorithms, TSDB
compaction/rollup/retention, admin session auth, tenancy quotas already exist
and are conformance-gated. A parallel implementation of any of these is a
constitution violation (Principles IV and the Architectural Contracts).

---

## 4. Proposed native architecture

```
handler-elasticsearch (wired)          // one handler, OpenSearch-compatible surface
        │  HTTP/1.1 (extend: chunked, HEAD, gzip, root_cause, vendor media types)
        ▼
search::api  ── request parsing/validation, REST resource model
        │
        ▼
search::index  ── IndexService: mapping, settings, aliases, templates, data streams
        │            one shard = one engine instance; routing delegated to placement
        ▼
search::shard  ── Shard: translog → in-memory buffer → refresh(segment) → flush → merge
        │           writer lock, searcher generation (ArcSwap), refresh interval
        ▼
search::seg    ── immutable segment: term dict + postings + positions + norms
        │          doc values (columnar) + stored fields + live bitmap
        ▼
search::query  ── Query AST → scorer (BM25/boolean/const/function) → collector
        │          aggs builder, sort, highlight, collapse, PIT
        ▼
codec::block (SSB1)      storage::wal (translog)      vector::VectorEngine (knn field)
                                                      timeseries::Engine (time-series indexes)
```

Mapping of OpenSearch concepts to native concepts:

| OpenSearch | Native |
|---|---|
| cluster | `membership` + `controlplane` (metadata lives in Raft) |
| node | process; `_nodes/*` renders entrypoints/roles/metrics |
| index | `search::index::IndexMetadata` + N shard engines |
| shard / replica | `placement` assignment; one engine per shard copy |
| primary/replica | quorum writes (`004`/`008`), reads from any healthy replica |
| `_seq_no`/`_primary_term` | per-shard write sequence + term from the control plane |
| translog | `storage::wal` with `WalRecordType::Put` payloads |
| Lucene segment | `search::seg::Segment` in `SSB1` blocks + footer/sparse index |
| refresh | publish a new `ArcSwap<SegmentSet>` generation (in-memory segment) |
| flush | fsync segment files + advance the translog checkpoint |
| merge | compaction policy over segments (reuse the TSDB merge shape) |
| doc values | per-field columnar sections (dictionary/RLE/delta/gorilla) |
| `_source` | stored-field block, compressed |
| knn field | `vector::NamedVector` on the same doc id |
| time-series index | `timeseries::Engine` container projected as documents |
| ILM / data stream | metadata state machine in the control plane; rollover swaps write index |
| security | `tenancy` + `authz` (roles/permissions), no second auth store |
| snapshots | `backup` + segment/WAL capture (same shape as TSDB snapshots) |

**One engine, two handlers.** `handler-elasticsearch` grows the OpenSearch
surface; there is no `handler-opensearch` duplicate. OpenSearch-only routes
(`_plugins/_sql` etc.) live in the same crate behind the same HTTP layer.

**No second document store.** `search` owns its segments. `ContainerCatalog`
stores only metadata rows (`index → settings/mappings/aliases/templates`), which
is exactly the durable hook path that already exists.

---

## 5. Required new or extended primitives

New crate `crates/search` (proposed `L2` abstraction `document_index` and `L3`
model `search_index`):

1. `mapping`: field-type registry, dynamic mapping, multi-fields, date formats,
   `doc_values`/`index`/`store` flags, runtime fields. Registered as `003`
   datatype items where they are value-level.
2. `analysis`: `AnalyzerRegistry` (char filter → tokenizer → token filter
   chain), built-in analyzers/normalizers, language stemmers, synonyms;
   `_analyze` API backed by it.
3. `seg`: `SegmentWriter`/`SegmentReader` — term dictionary (FST or sorted
   block + prefix index), postings (doc id delta + freq + positions), norms,
   doc values, stored fields, live bitmap, `SegmentMetadata` footer.
4. `store`: translog wrapper over `storage::wal`, commit point, refresh/flush
   generations, merge policy, `ArcSwap` searcher.
5. `query`: typed AST, parser from OpenSearch JSON, scorer (`BM25Similarity`),
   boolean/phrase/span/nested/geo/script evaluation, sort, collapse, PIT,
   highlighting, `explain`/`profile`.
6. `aggs`: bucket/metric/pipeline builders over doc values; cardinality (HLL,
   reuse `codec`), percentiles (t-digest), composite, nested.
7. `index`: `IndexService` — create/update/delete, settings validation,
   aliases, templates, data streams, rollover, `_reindex`/`_clone`.
8. `dsl`: SQL/PPL front ends lowering to the same AST (no second executor).
9. `ingest`: pipeline model and processors reusing `crates/ingest` buffer/gate.
10. `text_analysis` is a shared primitive, not an OpenSearch-private module: the
    vector engine's `fulltext_bm25` payload index and the TSDB label matcher
    SHOULD adopt it.

Extended existing primitives:

- `types`: register `document_index` / `search_index` and OpenSearch field
  datatypes through `register_descriptor`; additivity assertion stays.
- `query`: document/search `LogicalRequest` variants and an `EngineKind` for
  search; `filter` stops being "one SQL equality".
- `vector`: OpenSearch score adapter (larger-better projection), radial search,
  multi-clause `knn`, DSL filter translation. Engine internals unchanged.
- `timeseries`: ns-capable sample timestamps (additive), data-stream/ILM
  metadata binding, block-level pruning wired into reads.
- `handler-elasticsearch`: full route table, HTTP/1.1 completion, error
  envelope, auth via tenancy.
- `observability`: `opensearch_*` series (search latency, refresh, merge,
  translog, docs, segments, query cache, shard states).
- `admin-ui`: cluster/index/shard explorer, search workbench, aggregation
  charts, dashboards — on the existing `maud` + vanilla-JS shell.

---

## 6. Dependency graph

```
codec ──> seg ──> store ──> index ──> api ──> handler
storage::wal ──> store
types(catalog) ──> index
analysis ──> seg, query
mapping ──> seg (doc values), index
query(AST/scorer) ──> api
aggs ──> api
vector ──> query(knn scorer) ──> api
timeseries ──> index(time-series indexes) ──> api
placement/internode/membership ──> index(shards)
authz/tenancy ──> handler
observability ──> every layer
search ──> admin-ui (read models)
```

Implementation order (dependency-correct):

`P0` HTTP completeness + error envelope → `P1` mapping/analysis/segments/doc CRUD
→ `P2` query AST + BM25 + sort/pagination → `P3` insert/refresh/flush/merge +
translog recovery → `P4` aggregations → `P5` aliases/templates/data streams →
`P6` knn integration → `P7` time-series integration → `P8` ingest/SQL/PPL →
`P9` ILM/ISM/security/cluster ops → `P10` UI.

---

## 7. Risk analysis

| # | Risk | Impact | Mitigation |
|---|---|---|---|
| R1 | Scope is a multi-year product; "done" is not reachable in one pass | Dishonest status claims | Status per feature is data, generated from the capability table; a feature is `implemented` only with a passing conformance test name. |
| R2 | Score/ordering mismatch with OpenSearch clients | Silent wrong ranking | Explicit tolerance + differential tests against a reference server; projection test for every metric. |
| R3 | Segment format churn invalidates on-disk data | Data loss on upgrade | Versioned footer (`canonical_version`), refuse-to-open with a named error, never silently reinterpret. |
| R4 | Config `protocols.opensearch` block is silently dropped by `resolve.rs` | Feature unreachable in production | Add the block + validation test in the same increment as the listener. |
| R5 | Compat matrix gates every verb (`compat/src/matrix.rs:1593`) | New routes 400 before executing | Extend `classify_elasticsearch` and the profile sets in the same commit as the route. |
| R6 | Post-filter ANN under-returns; stale graphs after restart | Wrong `k` results | Reuse the engine's `Exact` strategy for filtered queries until push-down is proven; rebuild on open. |
| R7 | TSDB ms-only timestamps | `date_nanos` incompatibility | Additive ns field; keep ms path unchanged for Prometheus. |
| R8 | Memory (whole segments decoded) | OOM on large indexes | mmap + block-level sparse index from day one; no `read_to_end` of segments. |
| R9 | Hand-rolled HTTP/1.1 | Client hangs on chunked/gzip | Complete HTTP/1.1 in `P0`; fuzz the parser. |
| R10 | UI polling replaces `innerHTML` | Focus/scroll loss, unusable console | Introduce a keyed render primitive before adding pages. |
| R11 | Duplicate engine temptation (write "simpler" search store) | Constitution violation | Architecture gate in plan: every storage need maps to `codec`/`storage` or is justified in Complexity Tracking. |
| R12 | No reference OpenSearch server in CI | Untested compatibility claims | Differential harness runs only when a reference endpoint is configured; otherwise the claim stays `unverified`. |

---

## 8. Implementation roadmap

| Milestone | Content | Exit criterion |
|---|---|---|
| M0 | Spec + capability matrix + conformance skeleton | Every documented API has an ID and an honest status; matrix artifact generated from the table. |
| M1 | HTTP core + index metadata + doc CRUD + `_bulk` | Stock client can create an index, index/get/delete/bulk docs; errors match the envelope; restart preserves docs. |
| M2 | Mapping + analysis + segments + BM25 | `match`/`term`/`bool`/`range`/`prefix` return correct hits and scores on the analyzer fixtures; `_analyze` matches reference token streams. |
| M3 | Refresh/flush/merge + translog recovery | Kill -9 after ack → every acknowledged doc is found after restart; refresh visibility semantics tested. |
| M4 | Aggregations | Bucket/metric/pipeline fixtures equal reference results within declared tolerance. |
| M5 | Aliases/templates/data streams/rollover | Data stream write→rollover→search-old-generations workflow passes. |
| M6 | k-NN over `vector` | `_knn_search` and `knn` in `_search` match brute force; score orientation equal to OpenSearch. |
| M7 | Time-series indexes over `timeseries` | TSDS create/ingest/query/retention passes; Prometheus path unregressed. |
| M8 | Ingest/SQL/PPL | Pipelines mutate docs; SQL/PPL lower to the same AST and agree with DSL. |
| M9 | Cluster ops/ILM/security | `_cluster/health`, `_cat/*`, allocation explain, reroute, ILM explain on live state. |
| M10 | Web UI | Cerebro-class explorer + Dashboards-class workbench, backed only by real endpoints. |

Each milestone is one `speckit` implement increment with its own tests. No
milestone may mark a feature `implemented` without a named passing test.

---

## 9. Audit conclusions

1. The product already owns the hard infrastructure OpenSearch needs:
   durability, block codec, placement, quorum, vector ANN, TSDB LSM, control
   plane, tenancy, observability, and a server-rendered UI shell.
2. The product owns **none** of the search core: analysis, inverted index,
   document mapping, scoring, aggregation, or the REST surface beyond ten routes.
3. Therefore the feature is additive: one new engine crate plus extensions to
   `types`, `query`, `vector`, `timeseries`, `handler-elasticsearch`,
   `observability`, `config`, `compat`, and `admin-ui` — and no new storage
   engine, no second auth store, no second frontend.
4. The honest status of every OpenSearch feature today is **unimplemented**.
   `spec.md` must encode that and must never derive "supported" from a route
   existing.
