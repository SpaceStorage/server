# Feature Specification: Native OpenSearch-Compatible Search Subsystem and Cluster Console

**Feature Branch**: `023-opensearch`

**Created**: 2026-11-30

**Status**: Draft

**Input**: Implement a complete native OpenSearch-compatible server as a subsystem of SpaceStorage — the full documented OpenSearch REST surface (HTTP core, index management, documents, mappings, analysis, search DSL, aggregations, vector search, time series, data streams, ILM/ISM, ingest, SQL/PPL, cluster/node/cat/task/script/snapshot APIs, security, search pipelines, transforms, cross-cluster boundaries) built by reusing the native primitives the product already owns (`codec` blocks, `storage` WAL, `placement`/`internode`, the `020` vector engine, the `021` time-series engine, `types` catalogs, `tenancy`/`authz`, `observability`), plus a Cerebro/Dashboards-class Web UI on the existing `admin-ui` shell. This is a **complete-product** feature (like `019-s3-protocol`, `020-vector-engine`, `021-timeseries-engine`), **not** part of the first binary (`016`), and MUST NOT regress first-binary behavior or the existing complete-product conformance gates. It introduces no second storage engine, no second document store, no second auth store, and no second frontend stack.

## Clarifications

Record of specification decisions encoded during authoring (no open `[NEEDS CLARIFICATION]` markers). The authoritative fact base for the reuse matrix, gap analysis, proposed architecture, and risks is [`discovery/audit.md`](discovery/audit.md); this spec cites it rather than restating discovery as design.

| Topic | Decision |
| --- | --- |
| Relationship to `002` Elasticsearch handler | **One handler, one surface.** `crates/handler-elasticsearch` IS the OpenSearch-compatible handler: the existing route table, classifier, and `dispatch` verb set grow into the full documented surface. There is **no** `handler-opensearch` crate, no parallel route tree, and no second protocol implementation. OpenSearch-only routes (`_plugins/_sql`, `_plugins/_ppl`, `_plugins/_ism`, `_plugins/_security`, `_plugins/_transform`, `_plugins/_replication`) live in the same crate behind the same HTTP layer (audit §4). |
| Reuse of `020` vector engine | **Reuse, never fork.** `knn_vector` fields, `_knn_search`, and `knn`-in-`_search` are a projection layer over `vector::VectorEngine` (HNSW/ScaNN/KD-tree/plain, quantization, filters, shards, WAL). The engine's internals and its metric-native score order are unchanged; the OpenSearch score projection happens in a thin adapter (FR-OS-807). A second ANN implementation is a constitution violation (Principles IV, Architectural Contracts). |
| Reuse of `021` time-series engine | **Reuse, never fork.** Data streams with `index.mode: time_series` are a projection over `timeseries::Engine` (memtable, WAL, parts, label index, retention, rollup). Time-series indexes and TSDS share the same container and the same storage path as `021`; no second TSDB and no second Prometheus path. `021`'s Prometheus handler MUST remain unregressed (FR-OS-909). |
| Segment and log storage | **No new storage engine.** Segments are `codec` `SSB1` blocks (crc32 over plaintext, optional AEAD, per-block encodings, snappy/zstd/lz4) plus a segment footer/sparse index following the `timeseries` part shape; the translog is `storage::wal` records (`Put`, `Delete`, `Commit`) with the existing group-commit and fsync-on-blocking-pool contract (`013`). Nothing in this feature writes its own log format or its own block framing. |
| Metadata location | **`ContainerCatalog` + control plane only.** Index settings, mappings, aliases, component/index templates, data-stream and ILM state, pipelines, stored scripts, and repository definitions are metadata rows/records in `ContainerCatalog` (durable hooks) and the Raft control plane (`006`). `ContainerCatalog`'s JSON-blob row store is **not** used as a search index (audit §2, §4). |
| Identity, tenancy, authorization | **`tenancy` + `authz` only.** Basic/bearer/API-key authentication resolves through the identity store; there is no second user store. The hardcoded `demo:demo` credential is removed. Roles, privileges, document-level and field-level security map onto `014` roles/permissions; namespaces are the tenant boundary (`007`). |
| Status vocabulary | The capability matrix uses exactly four statuses — `Implemented`, `Partial`, `Unsupported`, `NotApplicable` (FR-OS-010). This is **this feature's** schema and does not rewrite the two-status `020` table or the three-status `021` table; a mapping note is recorded so a reader can compare the three tables. `Partial` is not a synonym for "in progress": it means a named, tested subset works and the remainder is refused by name. |
| Compatibility target | **Documented OpenSearch REST API + official OpenSearch clients.** The surface is pinned to the OpenSearch documentation tree for the declared compatibility band (default reported `version.number` `3.0.0`, `version.distribution` `opensearch`, configurable), with graceful acceptance of 2.x-only request fields. Root/info responses report the OpenSearch identity (not Elasticsearch), and every response carries the client-compatibility header set the pinned official clients require (including `X-elastic-product: Elasticsearch` as a documented shim). Compatibility is judged by unmodified official clients and by differential tests, never by a route existing. |
| What "implemented" means | A capability is `Implemented` only when (a) a **named, passing** conformance test exists for it, (b) the capability-matrix row cites that test, and (c) the differential/property evidence required by FR-OS-1803 holds or the row is downgraded to `Partial` with the missing evidence named. Route existence, a 200 status, a stub body, a hardcoded metric, or a TODO is **not** evidence. |
| External-dependency boundaries | ML model serving, geoip databases, plugin binary compatibility, and federation with a *real* remote OpenSearch cluster are **documented native integration boundaries** with a named refusal and a capability row — never fakes, never partially-simulated responses (FR-OS-1503–1507, FR-OS-1910). |
| First binary | **Not** in the first binary. `016` is unchanged; first-binary PostgreSQL/Redis obligations, the `017` Redis dialect, `019` S3, `020` vector, and `021` time series MUST NOT regress. |
| Segment format change | Segment footers are versioned; an older/newer unknown segment version MUST be refused to open with a named error and a documented recovery path (reindex from translog or restore). Silent reinterpretation is forbidden (audit R3). |
| Config and compatibility matrix wiring | The `protocols.opensearch` (alias `protocols.elasticsearch`) config block, listener, and `compat` matrix classification entries land in the **same increment** as the first route that needs them; a silently-dropped config block or a 400 from a stale verb matrix is treated as a release blocker (audit R4, R5). |
| Filtered ANN strategy | Filtered k-NN uses the engine's exact path until filtered-HNSW push-down is proven by a recall/parity gate; a filtered query MUST NOT under-return (audit R6, FR-OS-805). |
| Nanosecond timestamps | `date_nanos` is added **additively** (a nanosecond-capable timestamp representation) while the existing millisecond path stays byte-identical for Prometheus and `021` (audit R7, FR-OS-903). |
| Segment memory model | Segments are mmap'd and read through a block-level sparse index from the first implementation; a per-request full-segment decode or `read_to_end` of a segment is forbidden (audit R8, FR-OS-1707). |
| HTTP completeness | HTTP/1.1 is completed (chunked request/response, HEAD, keep-alive, gzip, correct reason phrases, `root_cause`) **before** feature breadth is claimed, because partial HTTP makes every client claim untrustworthy (audit R9, FR-OS-105–107). |
| UI rendering model | A keyed render primitive is introduced **before** new pages: no whole-view `innerHTML` replacement; focus, selection, and scroll survive a refresh (audit R10, FR-OS-1622). |
| Reference server | Differential tests run only when a reference endpoint is configured; without it, a compatibility row's evidence stays `unverified` and the row cannot be `Implemented` on differential grounds alone (audit R12, FR-OS-1803). |
| Plugin binary compatibility | **Out of scope as binary load compatibility.** No JVM plugin loading, no plugin ZIP contract, no plugin security manager. Each documented plugin *feature* is implemented natively or refused by name; the plugin *packaging* surface is a boundary. |
| Lucene index format | **Out of scope.** No Lucene segment import/export, no Lucene codec compatibility. Segments are native `SSB1` blocks; an imported Lucene directory is refused naming the format. |
| Painless scripting | **A bounded native script expression language**, documented and versioned, covering the documented contexts this spec requires (script fields, script_score incl. vector functions, runtime fields, ingest scripts, `_update` scripts, bucket_script/bucket_selector). The full Painless language surface (arbitrary classes, reflection, whitelists) is a boundary with a named refusal; unknown constructs are `Partial`/`Unsupported` rows, never silently interpreted. |
| Documentation pin | The capability inventory is keyed by the OpenSearch documentation tree at the pinned compatibility band. Where 2.x-only and 3.x-only forms differ, both request forms are accepted and the response follows the reported band; a form that cannot be served is a named `Unsupported` row. |
| Dashboards tenancy | OpenSearch Dashboards multi-tenancy maps onto **namespaces** (`007`); there is no second tenant object. If a Dashboards-specific tenant object cannot be expressed, it is a boundary row, not a shadow store. |
| UI ownership | The Web UI extends `crates/admin-ui` (maud + vanilla JS + existing `ui.css` tokens) and the `/v1/ui/*` JSON contract. No second frontend stack, no bundler, no JS framework (FR-OS-1601). |
| Aggregate correctness | Approximate aggregations (cardinality, percentiles) carry **declared tolerances** measured against exact computation on fixtures; `doc_count` semantics are exact and are a correctness requirement, not an approximation (audit §1 D7 "wrong `doc_count` semantics"). |

### Session 2026-11-30

C1–C8 were authoring-time questions. R1–R4 are clarify-session resolutions recorded **without asking**, because each answer is derivable from the constitution, the audit's evidence, the feature brief, or the decisions above; they are written down so the plan cannot re-litigate them.

| # | Question | Answer |
| --- | --- | --- |
| C1 | Does this feature replace the `002` Elasticsearch handler with a new OpenSearch handler? | No. One handler serves the Elasticsearch/OpenSearch dialect family; the OpenSearch surface is added to `handler-elasticsearch`. A rename/refactor of the crate is a separate change, not a protocol duplicate. |
| C2 | Are `020` and `021` engines extended in place, or adapted? | Adapted. Projection/adapter layers only; engine internals, metric order, and existing tests stay untouched. Required additive engine changes (nanosecond timestamps, block pruning wired into reads, filtered-ANN push-down) are named separately and gated by their own tests. |
| C3 | Is a second document store allowed for OpenSearch indexes? | No. `search` owns its segments on `codec`/`storage`. `ContainerCatalog` holds metadata rows only. |
| C4 | Which statuses does the capability matrix use, and how is "done" proven? | `Implemented`/`Partial`/`Unsupported`/`NotApplicable`, each row citing a named passing test or a named refusal probe; the artifact is generated, never hand-edited. |
| C5 | How is `_score` produced for k-NN, given the engine is metric-native? | A documented per-`space_type` projection into a larger-better `_score` in `[0,1]` (FR-OS-807), validated by differential/order tests; the engine's internal ordering is never changed. |
| C6 | What happens to OpenSearch plugin APIs we do not implement? | Named refusal with the capability name, plus a capability row and a probe test. No empty `{}` success, no `acknowledged: true` lie. |
| C7 | Is the Web UI in the same feature? | Yes — the UI is a first-class deliverable of `023` (FR-OS-1601–1626), because a search subsystem without a Cerebro/Dashboards-class console is not operable, and because the UI is how operators verify the honest state of the cluster. |
| C8 | Are Dashboards *saved objects* (`.kibana`-style index) reproduced? | No. Saved searches, visualizations, and dashboards are stored as native metadata records exposed through `admin-ui` endpoints; the Dashboards saved-objects index format is a boundary row. |
| R1 | Does the OpenSearch identity in `GET /` break the existing Elasticsearch handler's info assertions (`version.number` `8.15.0`, `cluster_uuid` `"demo"` in `crates/handler-elasticsearch/src/router.rs`, asserted at `handler.rs:384`)? | Re-point, not weaken. FR-OS-101/102 require the info body to be derived from real process/cluster state, so the constant `8.15.0` and the literal `"demo"` UUID are replaced by the configured compatibility band and the control-plane cluster UUID; the existing assertion is re-pointed to those values (a stronger assertion, not a deleted one), satisfying FR-OS-1808. `protocols.elasticsearch` stays a config alias of the same listener, so no `002` route contract changes. |
| R2 | `_cat/master`, `_cat/nodes?h=master`, and `master_timeout` assume an elected master; which mechanism serves that vocabulary? | A vocabulary shim over the Raft leader: `master` means the `controlplane` leader (`ControlPlane.leader`), `master_timeout` is the control-plane operation deadline, and `_cat/master` renders exactly one row (none before election). No second election mechanism and no ES-style `master`/`data` node roles; this matches the single-coordinator `role: "master"` convention already used in `crates/protocol-core/src/info.rs`, and `_nodes/*` keeps reporting real roles/labels. |
| R3 | Which clock governs `@timestamp` bounds, rollover `max_age`, and lifecycle `min_age`? | The injected wall-clock seam that `021` already owns (`TimeSource`/`WallTime`, `crates/clocks/src/wall.rs`): age and retention arithmetic is UTC wall time with a pinned clock in tests, so every age-based conformance case is deterministic. HLC (`DomainClock`) remains the ordering source for `_seq_no` and write stamps and MUST NOT be used for ages; the search/lifecycle path MUST NOT call `SystemTime::now()` directly. |
| R4 | How do `number_of_shards` and `number_of_replicas` map onto placement without a second allocation model? | `number_of_shards` is fixed at creation and equals the number of shard engine instances; `number_of_replicas` is dynamic and becomes `placement`'s `replication_factor - 1`, with anti-affinity keys taken from the cluster's declared topology ladder. `_cat/shards`, `_cluster/health`, and `_cat/allocation` counts are derived from real placement assignments, so `green`/`yellow`/`red` reflect actual copy states and no allocation model of our own is introduced. |

## User Scenarios & Testing *(mandatory)*

The subsystem is verified by an **OpenSearch conformance suite** that exercises every `Implemented` capability against a live server with positive, negative, boundary, and crash cases, plus protocol-surface tests with unmodified official clients, plus a differential harness against a reference OpenSearch endpoint when one is configured.

### User Story 1 — A stock client talks to the cluster and manages indexes and documents (Priority: P1)

An application engineer points an unmodified official OpenSearch client at the OpenSearch port, reads the cluster info, creates an index with settings/mappings/aliases, indexes documents (single and bulk), gets and deletes them, and receives OpenSearch-shaped responses and OpenSearch-shaped errors — including `root_cause`, correct reason phrases, `HEAD`, chunked bodies, and gzip.

**Why this priority**: Every other capability is unreachable if the HTTP/REST contract and document lifecycle are not exact.

**Independent Test**: With no reference server, drive `PUT /{index}`, `PUT /{index}/_doc/{id}`, `GET`, `_bulk`, `_mget`, `DELETE`, `HEAD /{index}`, `GET _cluster/health`, and a malformed request from a stock client, asserting response codes, envelopes, and headers byte-shaped per the documented API.

**Acceptance Scenarios**:

1. **Given** a fresh node with the OpenSearch port open, **When** `GET /` is called, **Then** the body reports `version.distribution: "opensearch"`, a `version.number` inside the configured band, the build fields, and the OpenSearch tagline; `HEAD /` returns the same headers with no body.
2. **Given** no index, **When** `PUT /docs` is called with settings, mappings, and aliases, **Then** the index exists, `GET /docs` reports exactly those settings/mappings/aliases, and `GET _cat/indices` lists it.
3. **Given** an existing index, **When** a document is indexed with `POST /docs/_doc/{id}` and `?refresh=true`, **Then** a subsequent `GET /docs/_doc/{id}` returns the `_source`, `_seq_no`, `_primary_term`, `_version`, and `found: true`.
4. **Given** a `_bulk` NDJSON body of mixed index/create/update/delete actions, **When** it is submitted, **Then** each item reports its own status/result and the request is not rolled back as a whole; a malformed line yields the documented per-item or whole-request error without corrupting other items.
5. **Given** an unknown route, **When** it is requested, **Then** the response is `404` with `error.type`, `error.reason`, `error.root_cause[]`, and the status line reason phrase is the documented one (not `Error`).
6. **Given** a client that sends `Accept-Encoding: gzip` and a chunked request body, **When** the request is served, **Then** the response is gzip-encoded with `Content-Encoding: gzip` and the body is fully framed, and the connection supports keep-alive reuse.
7. **Given** a request body larger than the configured limit, **When** it is sent, **Then** the response is `413` with a named error type and the connection is not wedged.

---

### User Story 2 — Mappings, analysis, and relevant search (Priority: P1)

A search engineer defines a mapping with text/keyword/numeric/date/geo/nested fields, multi-fields, and a custom analyzer with synonyms; indexes a corpus; runs `match`, `term`, `bool`, `range`, `prefix`, `wildcard`, `nested`, and `geo_*` queries with sorting and pagination; and gets OpenSearch-compatible hits, BM25 scores, `_source` filtering, and highlighting.

**Why this priority**: Relevance is the product. Mapping and analysis are the two blocking gaps the audit identifies (audit §3.1 items 1–5).

**Independent Test**: Index an analyzer fixture corpus into an index whose mapping uses a custom analyzer with synonyms; assert `_analyze` token streams, expected hit sets per query family, BM25 score ordering against a hand-computed reference, and `_source`/highlight output.

**Acceptance Scenarios**:

1. **Given** an index mapping declaring `text` with a custom analyzer, `keyword`, `integer`, `double`, `date`, `ip`, `geo_point`, `object`, and `nested` fields, **When** the mapping is read back, **Then** every field type, analyzer name, and parameter is reported as declared.
2. **Given** the custom analyzer, **When** `_analyze` runs with text, **Then** the token list, positions, offsets, and types match the documented chain output; **When** `analyzer` is replaced by explicit `char_filter`/`tokenizer`/`filter` overrides, **Then** the override chain is used and reported.
3. **Given** the corpus, **When** each documented query family is executed, **Then** the returned hit set equals the ground truth computed by the test, and `hits.total.relation` is `eq` or `gte` as appropriate.
4. **Given** two documents with different term frequencies and field lengths, **When** a `match` query runs, **Then** the higher-scoring document is first and `_explain` reproduces the BM25 contributions (tf, idf, norm, boost) that produce that score.
5. **Given** `sort` by a numeric field with `missing: "_last"` and by `_score`, **When** executed, **Then** ordering and tie-breaking follow the documented rules and `_score` is `null` where the sort does not use it.
6. **Given** `from`/`size`, `search_after`, `scroll`, and PIT pagination, **When** each is used, **Then** pages are disjoint and complete, and exceeding `index.max_result_window` is refused with the documented exception.
7. **Given** an unknown query type or an unknown field type in a mapping, **When** submitted, **Then** the request is refused with a `parsing_exception`/`mapper_parsing_exception` naming the offending element and nothing is indexed.

---

### User Story 3 — Durability, versioning, and update-by-query (Priority: P1)

An operator relies on acknowledged writes surviving `kill -9`, on optimistic concurrency via `if_seq_no`/`if_primary_term` and external versioning, and on `_update_by_query`/`_delete_by_query` to correct a corpus at scale.

**Why this priority**: Without the translog/refresh/flush/merge lifecycle and the version contract, the subsystem is a cache, not a database (audit §3.1 item 4).

**Independent Test**: Index N documents with acknowledgements, `kill -9` the process, restart, and assert every acknowledged document is retrievable; then exercise stale-version writes, `_update_by_query` with `conflicts=proceed`, and `_delete_by_query` with `slices`.

**Acceptance Scenarios**:

1. **Given** acknowledged document writes, **When** the process is killed with `SIGKILL` and restarted, **Then** every acknowledged document is present with its `_seq_no` and `_version`, and no unacknowledged write is exposed as acknowledged.
2. **Given** a document at `_seq_no`/`_primary_term` `(s, t)`, **When** a write supplies `if_seq_no=s&if_primary_term=t`, **Then** it succeeds and advances the sequence; **When** it supplies a stale pair, **Then** it is refused with `version_conflict_engine_exception` and nothing is stored.
3. **Given** `version_type=external` (and `external_gte`), **When** a lower external version is supplied, **Then** it is refused with the documented conflict; an equal version under `external_gte` is accepted per the documented rule.
4. **Given** a query matching K documents, **When** `_update_by_query` runs with a script, **Then** exactly the matching documents are updated, the response reports `updated`/`version_conflicts`/`failures`, and a conflicting document is handled per `conflicts`.
5. **Given** `refresh=true|wait_for|false` and a configured `refresh_interval`, **When** a write is acknowledged, **Then** visibility follows the documented refresh contract, and `_refresh` makes it visible immediately.
6. **Given** a `_forcemerge`/`_flush`/`_refresh` request, **When** it completes, **Then** segment and translog state reported by `_stats`/`_segments` reflects the operation and searches stay available throughout.

---

### User Story 4 — Aggregations and analytics (Priority: P2)

An analyst builds terms/date_histogram/composite/nested/filters bucket aggregations with metric and pipeline sub-aggregations, gets exact `doc_count` semantics, correct calendar/timezone bucketing, and declared tolerances for cardinality and percentiles.

**Why this priority**: Aggregations are how search becomes analytics; the audit records today's 6 closed aggregations and wrong `doc_count` semantics (audit §1 D7).

**Independent Test**: Run each documented aggregation family over a fixture with a hand-computed expected result; assert exact equality for exact aggs, tolerance-bounded equality for approximate aggs, and refusal for unsupported agg types.

**Acceptance Scenarios**:

1. **Given** a fixture, **When** every documented bucket aggregation family is executed (including `nested`, `reverse_nested`, `composite`, `filters`, `date_histogram` with `calendar_interval` and `time_zone`, `multi_terms`, `geotile_grid`), **Then** bucket keys, ordering, and `doc_count` match the computed ground truth.
2. **Given** metric aggregations (`stats`, `extended_stats`, `value_count`, `cardinality`, `percentiles`, `percentile_ranks`, `top_hits`, `scripted_metric`, geo bounds/centroid), **When** executed, **Then** values match within the declared tolerance and exact aggs match exactly.
3. **Given** pipeline aggregations (`derivative`, `cumulative_sum`, `moving_fn`, `bucket_script`, `bucket_selector`, `bucket_sort`, `*_bucket`), **When** executed over a bucket path, **Then** results follow the documented formula.
4. **Given** a `date_histogram` across a DST transition and across month boundaries, **When** it runs with a `time_zone`, **Then** bucket boundaries and `key_as_string` follow the calendar/timezone rule, not fixed 24h arithmetic.
5. **Given** a query with `size: 0` and aggregations only, **When** executed, **Then** no hits are returned, `hits.total` is still reported, and aggregations are complete.
6. **Given** a request exceeding `search.max_buckets`, **When** executed, **Then** it is refused with `too_many_buckets_exception` naming the limit; **When** an unsupported aggregation type is requested, **Then** it is refused naming the type.
7. **Given** a cardinality aggregation with `precision_threshold` below the distinct count, **When** executed, **Then** the relative error stays within the declared tolerance on the fixture.

---

### User Story 5 — Vector and hybrid search through the OpenSearch surface (Priority: P2)

A retrieval engineer declares a `knn_vector` field, bulk-indexes vectors, and runs `_knn_search`, single- and multi-clause `knn` in `_search`, radial search, filtered k-NN, `script_score` with vector functions, and hybrid lexical+vector queries — with OpenSearch `_score` orientation.

**Why this priority**: The `020` engine exists but its score orientation, filters, and multi-clause semantics do not match OpenSearch (audit §3.2). This story is the adapter contract that makes the engine usable from OpenSearch clients.

**Independent Test**: Index a vector fixture, run each k-NN form, and compare id sets against brute-force ground truth and `_score` against the declared projection formula; run filtered k-NN and assert no under-return.

**Acceptance Scenarios**:

1. **Given** a mapping with a `knn_vector` field (dimension, method, space type, engine, parameters), **When** documents are indexed, **Then** the field is searchable via k-NN and the mapping reports the effective method/engine/parameters back.
2. **Given** a populated index, **When** `_knn_search` runs with `field`, `vector`, `k`, and `_source` filters, **Then** exactly `k` (or fewer) hits are returned ordered by descending `_score`.
3. **Given** a `knn` clause in `_search` with a `filter`, **When** executed, **Then** only matching documents are candidates and the result set equals the filtered brute-force ground truth (no under-return).
4. **Given** two `knn` clauses with different `boost`, **When** executed, **Then** scores are combined per the documented rule and the ordering is stable and explainable.
5. **Given** `min_score`/`max_distance`/`radius` radial search, **When** executed, **Then** only hits inside the radius/threshold are returned, ordered correctly.
6. **Given** `script_score` with `knn_score`/`cosineSimilarity`/`dotProduct`/`l1norm`/`l2norm`, **When** executed, **Then** the documented function semantics apply and an unknown function is refused by name.
7. **Given** the same corpus, **When** k-NN results are compared across `euclid`, `cosine`, and `inner_product` space types, **Then** `_score` is larger-better in `[0,1]` and monotone in the underlying distance, per FR-OS-807.

---

### User Story 6 — Time-series data streams and lifecycle (Priority: P2)

An SRE creates a data stream with time-series index mode, ingests `@timestamp` documents, rolls over by age/size, queries across backing indices, attaches an ISM/ILM policy with retention, and observes the lifecycle state — on top of the `021` engine.

**Why this priority**: Time series is where OpenSearch and SpaceStorage's TSDB meet; without the data-stream/ILM layer the `021` engine is not reachable from this protocol (audit §3.2).

**Independent Test**: Create a TSDS data stream, ingest a fixture, force rollover, query across generations with `_msearch`, attach a delete-phase policy and assert retention drops the oldest backing index, and confirm the Prometheus path still answers.

**Acceptance Scenarios**:

1. **Given** no data stream, **When** `PUT _data_stream/logs-app` is called with a matching composable template declaring `data_stream` and `index.mode: time_series`, **Then** the stream exists with generation `1` and one hidden backing index `.ds-logs-app-*`.
2. **Given** a data stream, **When** documents with `@timestamp` are indexed, **Then** they land in the write index with a deterministic `_id`/routing derived from the TSDS dimension set, and a document without `@timestamp` is refused naming the field.
3. **Given** a data stream at the rollover threshold, **When** `POST _data_stream/logs-app/_rollover` (or the policy's rollover action) runs, **Then** generation advances, the old index becomes read-only, and queries span both generations.
4. **Given** an ISM/ILM policy with a delete phase after `min_age`, **When** the policy advances, **Then** the affected backing indices are removed, `_ilm/explain` reports the new state/step, and surviving data is intact.
5. **Given** a `date_nanos` field, **When** documents with nanosecond timestamps are indexed and sorted, **Then** ordering respects nanosecond precision and a `date` field still truncates to milliseconds as documented.
6. **Given** a TSDS index, **When** `_msearch` runs across the stream, **Then** results are merged in the documented order with no duplicate hits from backing indices.
7. **Given** the `021` Prometheus handler, **When** the same container is queried through Prometheus remote read, **Then** the time-series data is identical and `021` conformance still passes.

---

### User Story 7 — Ingest pipelines, SQL, and PPL (Priority: P2)

A data engineer defines an ingest pipeline (set/rename/date/grok/dissect/script/foreach/on_failure), simulates it, applies it on index/bulk, and queries the same data through SQL and PPL — with both languages lowering to the same query AST as the DSL.

**Why this priority**: Ingest and the two query languages are the documented ways data arrives and is consumed; a second executor would violate the shared-planner contract (`002` FR-035, `005`).

**Independent Test**: Create a pipeline, `_simulate` it against sample docs, apply it on a bulk, then run an equivalent SQL query, PPL query, and DSL query and assert identical result sets and identical `_explain` plans.

**Acceptance Scenarios**:

1. **Given** a pipeline definition, **When** it is created, **Then** `GET _ingest/pipeline/{id}` returns it with version/`_meta`, and `GET _nodes/ingest` lists it as available.
2. **Given** a pipeline, **When** `_simulate` runs with sample documents, **Then** each processor's output is reported in order, including failures with the processor tag.
3. **Given** a pipeline applied via `?pipeline=` on a bulk, **When** documents are indexed, **Then** the stored `_source` reflects the processor transformations and a failing document is handled per `on_failure`.
4. **Given** a Grok pattern with named captures and a custom pattern definition, **When** applied, **Then** captured fields match the fixture and an unmatched document is handled per `ignore_failure`/`on_failure`.
5. **Given** an equivalent SQL, PPL, and DSL query, **When** all three run, **Then** the returned rows/hits are identical and `_explain` shows the same lowered plan shape.
6. **Given** an unsupported SQL/PPL construct, **When** submitted, **Then** the response is the documented language error naming the construct; no silent rewrite.
7. **Given** a cursor-based SQL query with `fetch_size`, **When** pages are fetched and the cursor is closed, **Then** pagination is complete exactly once and a closed/expired cursor is refused by name.

---

### User Story 8 — Cluster operations, snapshots, and security (Priority: P3)

An operator inspects `_cluster/health`, `_cluster/state`, `_nodes/*`, the complete `_cat/*` set, pending tasks, allocation explain, and recovery; reroutes shards with a dry run; registers a repository, takes and restores a snapshot; and manages users/roles/API keys through the security API — all reflecting real cluster state and the real authz store.

**Why this priority**: Operability and authorization are what make the subsystem deployable; they depend on real shard/placement state, which exists.

**Independent Test**: On a live node, assert `_cluster/health` transitions with real shard states, `_cat/*` renders real rows, allocation explain names a real unassigned reason, reroute dry-run reports the plan, snapshot/restore round-trips an index, and a role without `read` gets a `403` with a named security error.

**Acceptance Scenarios**:

1. **Given** a healthy node, **When** `_cluster/health` and `_cat/indices` are read, **Then** status, shard counts, and per-index docs/size match the real engine state, and `?level=shards` adds real per-shard rows.
2. **Given** an index with an unassigned shard, **When** `_cluster/allocation/explain` runs, **Then** the response names the real deciders/reasons from `placement`, not a canned string.
3. **Given** a reroute request, **When** `dry_run=true`, **Then** the planned moves are reported and nothing changes; **When** applied, **Then** shard state converges and the move is observable.
4. **Given** a registered repository, **When** a snapshot is taken, **Then** `_snapshot/{repo}/{snap}` reports success with real index/shard counts; **When** restored under a renamed index, **Then** documents, mappings, and settings match.
5. **Given** a principal without `read` on an index, **When** a search runs, **Then** it is refused with `security_exception` and the missing privilege named; **Given** document-level security, **Then** only permitted documents are returned and `hits.total` reflects the filter.
6. **Given** `_tasks` with a long-running search, **When** cancellation is requested, **Then** the task stops and reports `cancelled`, and cluster state is consistent.
7. **Given** a stored script, **When** it is created and used by id, **Then** it executes; **When** an unknown script id is referenced, **Then** the request is refused naming the id.

---

### User Story 9 — Search pipelines, transforms, and cross-cluster boundaries (Priority: P3)

A platform engineer configures a search pipeline (query filter, field rename, script, normalization/combination), defines an index transform that materializes a summary index and survives restart, and attempts cross-cluster search/replication — succeeding when the peer is a SpaceStorage cluster and receiving a named boundary refusal when the peer is a foreign OpenSearch cluster.

**Why this priority**: These are the composition surfaces that distinguish a search platform from an index; they must be native where the product's `internode`/`placement` can express them and honest where it cannot.

**Independent Test**: Attach a search pipeline with a filter and normalization, assert the response reflects both; create a continuous transform and restart mid-run, asserting no duplicate/lost output; run CCS against a SpaceStorage peer and against a configured foreign endpoint.

**Acceptance Scenarios**:

1. **Given** a search pipeline with `filter_query`, `rename_field`, and a normalization processor, **When** applied via `?search_pipeline=`, **Then** the response reflects the filter, renamed fields, and combined hybrid scores per the documented technique.
2. **Given** a continuous transform, **When** it runs and the node restarts, **Then** it resumes from its checkpoint with no duplicate destination documents and no lost source documents.
3. **Given** a SpaceStorage peer cluster, **When** a `cluster:index` expression is searched, **Then** results are merged from the peer and `_clusters` metadata reports both clusters.
4. **Given** a foreign OpenSearch cluster endpoint, **When** CCS/CCR is attempted, **Then** the request is refused with a boundary error naming the unsupported federation, and the capability row is `Unsupported`.
5. **Given** an `_plugins/_ml`, `_plugins/_alerting`, `_plugins/_anomaly_detection`, or `_plugins/_notifications` route, **When** called, **Then** the documented boundary response names the capability; no fake success.

---

### User Story 10 — The Web UI: cluster console, index management, search workbench, discover, dashboards (Priority: P2)

An operator opens the console and sees the real cluster: topology, node detail, index and shard explorers, cluster operations (allocation explain, reroute with dry run, settings), data management (templates, aliases, data streams, ISM/ILM, ingest simulate), a search workbench (Query DSL + SQL + PPL, explain/profile), Discover with field facets and a time histogram, visualizations, and dashboards — every control backed by a real endpoint, with keyboard navigation, dark/light themes, and responsive layouts.

**Why this priority**: Operability is a product surface (constitution X) and the UI is where the honest capability state is visible; Cerebro/Dashboards-class tooling is the expected operator experience.

**Independent Test**: Run the UI against a live node with a fixture cluster, drive each page through a browser, assert every displayed number equals the corresponding API response, and run the accessibility and focus-retention suites.

**Acceptance Scenarios**:

1. **Given** a live node, **When** the overview loads, **Then** cluster health, node count, index/shard counts, capacity, and a topology graph are rendered from real endpoints, and the page states the data timestamp.
2. **Given** the index explorer, **When** an operator creates an index from the form (settings/mappings/aliases), **Then** the form submits a real `PUT` and the new index appears without a full page reload.
3. **Given** the shard explorer, **When** an operator requests a reroute, **Then** a dry-run result is shown first and applying it requires explicit confirmation.
4. **Given** the search workbench, **When** a Query DSL body is executed, **Then** hits, aggregations, `_explain`, and `profile` render from the real response; a syntax error renders the server's `error.type`/`reason`.
5. **Given** the Discover page, **When** a field filter and time range are set, **Then** the generated DSL is visible and the histogram/table come from a real `_search` with `date_histogram`.
6. **Given** a dashboard, **When** panels load, **Then** each panel's data is fetched from its backing endpoint and the global time range/filters apply to every panel.
7. **Given** a keyboard-only user at 360 px width with dark mode, **When** navigating the primary flows, **Then** focus is visible and retained across polls, there is no horizontal scrolling of primary content, and contrast meets WCAG 2.2 AA.

---

### User Story 11 — Honest capability reporting and differential verification (Priority: P3)

A reviewer opens `specs/023-opensearch/artifacts/capability-matrix.json`, sees one row per documented OpenSearch feature with a status and a named test or refusal probe, and can reproduce every `Implemented` claim; when a reference endpoint is configured, the differential harness reports score/result deltas against it.

**Why this priority**: The audit's first risk is a multi-year scope producing dishonest status (audit R1); the matrix is the mechanism that prevents it.

**Independent Test**: Regenerate the matrix from the source table, diff against the committed artifact (must be empty), verify each `Implemented` row's cited test exists and passes, and run the differential harness with and without a reference endpoint.

**Acceptance Scenarios**:

1. **Given** the capability source table, **When** the generator runs, **Then** it emits `capability-matrix.json` and `capability-matrix.md` and a second run produces a byte-identical result.
2. **Given** a row marked `Implemented`, **When** the evidence test is deleted, renamed, or failing, **Then** the matrix validation fails the build and names the row.
3. **Given** no reference endpoint, **When** differential tests run, **Then** they skip with a recorded `unverified` reason and no row gains `Implemented` from them.
4. **Given** a reference endpoint, **When** the differential suite runs, **Then** every score/aggregation delta is reported against the declared tolerance and an out-of-tolerance delta fails.

---

### Edge Cases

- Index expression matching `*` across zero indices with `allow_no_indices=false`: `404 index_not_found_exception`; with `allow_no_indices=true`: empty result, not an error.
- `PUT /{index}` for an existing index: `resource_already_exists_exception` (400), never a silent overwrite of settings or mappings.
- Mapping type conflict on a new document (`dynamic: "strict"` or an incompatible type): refused with `strict_dynamic_mapping_exception`/`mapper_parsing_exception` naming field and type; the document is not partially indexed.
- `_bulk` containing a valid item before an invalid one: valid items are applied, the invalid item reports its own error, and the response order matches the request order.
- `_update_by_query` with `conflicts=proceed` and a concurrently updated document: the conflict is counted and the document is left at its newer version; `failures` is empty for conflicts.
- Delete of a document that does not exist: `result: "not_found"` with the documented status, not an error.
- `_reindex` into an existing destination without `op_type=create`: overwrite semantics per `version_type`; a mapping conflict fails the task and is reported in `failures`.
- `_split`/`_shrink`/`_clone` preconditions violated (index not read-only, not green, incompatible settings): refused with the documented exception naming the unmet precondition.
- `_rollover` with no conditions met and `dry_run=false`: no rollover, `rolled_over: false`, conditions reported individually.
- Alias and data stream name collision, or a write alias pointing at a data stream's backing index: refused naming the conflict.
- `search_after` without a total ordering tie-breaker: the documented refusal or the documented `_shard_doc` tie-breaker is used, and the choice is reported.
- A scroll or PIT context after its `keep_alive` expires: `search_context_missing_exception`, never silently restarted from scratch.
- `terms` aggregation with `size` larger than the number of terms and `min_doc_count: 0`: documented zero-count bucket behaviour, with `sum_other_doc_count` reported.
- `cardinality` inside a `nested` aggregation: counts nested documents per the documented scope, not parent documents.
- `date_histogram` on a `date_nanos` field with a fixed interval not divisible by the precision: documented bucket boundary rule; no silent precision loss.
- Timezone-less date string indexed into a `date` field with a `format` not including a timezone: parsed per the documented default, or refused with a named parse error.
- `knn` with `k` larger than the shard's document count: all documents returned, no padding, no error.
- `knn_vector` dimension mismatch or `null` vector on a field declared non-null: refused naming the field and the expected dimension.
- Filtered k-NN where the filter matches fewer than `k` documents: the actual matching count is returned, and the response does not pad with non-matching documents.
- ANN graph stale after restart or after a bulk that exceeded the indexing threshold: the graph is rebuilt or the exact path is used, and the strategy is reported.
- Data stream write with `@timestamp` older than the write index's range and outside the accepted bounds: refused naming the range, consistent with `021` FR-120 semantics.
- ISM/ILM policy attached to a non-data-stream index with a rollover action: refused naming the incompatible action/target.
- Ingest processor referencing a field that does not exist, with `ignore_missing: false`: the document fails per `on_failure` and the failure names the processor tag.
- Grok pattern that cannot compile: pipeline creation is refused naming the pattern; a pattern that compiles but does not match is a per-document failure, not a pipeline error.
- SQL/PPL query referencing an unknown index or field: the documented language error, with no fallback to a different index.
- Snapshot restore into an existing open index with the same name: refused naming the conflict unless `rename_pattern`/`rename_replacement` is supplied.
- Stored script referencing an undefined parameter: refused at execution naming the parameter; no silent `null`.
- Authorization denied after authentication succeeded: `403` with `security_exception` naming the missing privilege; never `404` masking a permission problem unless the documented hiding rule applies.
- UI poll returns `401`/`403` mid-session: the shell surfaces the auth error and stops polling; it does not render stale data as live.
- `kill -9` during a merge or snapshot: recovery leaves the index queryable, no partially merged segment is served, and the snapshot is either complete or absent.

## Architecture and reuse contract *(binding for the plan phase)*

This section condenses the audit's reuse matrix (audit §2), proposed architecture (audit §4), and new/extended primitive list (audit §5) into normative constraints. The plan phase MUST map every storage, placement, auth, and observability need onto one of these rows or justify the deviation in Complexity Tracking (constitution, Architectural Contracts).

| OpenSearch concern | Native mechanism (must be reused) | Binding rule |
| --- | --- | --- |
| Cluster, membership | `membership` + `controlplane` (Raft metadata) | Cluster metadata is control-plane state; no local-only cluster registry. |
| Node | The server process; entrypoints, labels, roles, metrics | `_nodes/*` renders real process/entrypoint/role/label state; no invented node list. |
| Index | `search` index metadata + N shard engines | Index creation writes a metadata record and N engine instances; no index registry outside the catalog. |
| Shard / replica | `placement` assignment; one engine per shard copy | Shard vocabulary maps onto placement; no parallel allocation model. |
| Primary / replica | Quorum writes (`004`/`008`), reads from any healthy replica | Write acknowledgement follows the durability contract; no "primary-only" shortcut. |
| `_seq_no` / `_primary_term` | Per-shard write sequence + control-plane term | Monotone per shard, durable, and reported in every write/read response that documents it. |
| Translog | `storage::wal` with `Put`/`Delete`/`Commit` records | No second log format; group commit and fsync-on-blocking-pool come from `storage`. |
| Segment | `codec` `SSB1` blocks + footer + sparse index | No second block format; versioned footer; refuse unknown versions. |
| Refresh | Publish a new `ArcSwap<SegmentSet>` generation | Searches never block on refresh; refresh never invalidates a live searcher mid-request. |
| Flush | Fsync segment files, advance translog checkpoint | Fsync on the blocking pool; checkpoint recorded durably. |
| Merge | Compaction policy over segments (TSDB merge shape) | Bounded background work; live searchers keep serving the pre-merge view. |
| Doc values | Per-field columnar sections (dictionary/RLE/delta/gorilla) | Columnar from day one; no per-request reparse of `_source` to compute aggs or sorts. |
| `_source` | Stored-field block, compressed | `_source` filtering is applied on read; disabling `_source` is supported and reported. |
| `knn` field | `vector::NamedVector` on the same document id | One document id space; no shadow vector collection per index. |
| Time-series index / data stream | `timeseries::Engine` container projected as documents | One TSDB; no second time-series path; Prometheus stays unregressed. |
| ILM / ISM / data stream | Control-plane metadata state machine; rollover swaps write index | Durable, restart-safe, single-owner via leadership; no in-memory-only lifecycle. |
| Security | `tenancy` + `authz` (roles, permissions, keys) | No second identity store; no hardcoded credential. |
| Snapshots | `backup` + segment/WAL capture (same shape as TSDB snapshots) | Repository definitions are metadata; snapshot content is a consistent artifact, not a byte copy of a foreign format. |
| Metrics | `observability` catalog with `opensearch_*` series | Existing series are never renamed or dropped; new series are additive. |
| UI | `admin-ui` maud shell + vanilla JS + tokens + `/v1/ui/*` | One frontend; no framework, bundler, or second design system. |

Two rules follow from the table and are absolute:

1. **One engine, two handlers is a prohibited reading.** The correct statement is *one handler, one search engine*: `handler-elasticsearch` grows the OpenSearch surface, and `search` owns the segments. There is no `handler-opensearch` duplicate and no second document store (audit §4).
2. **No parallel type hierarchy.** `document_index` (L2), `search_index` (L3), and the OpenSearch field datatypes are registered through the `003` extension path (`register_descriptor`, additive, baseline count unchanged), exactly as `020` and `021` did.

## Capability matrix *(mandatory for this feature)*

This section defines the **machine-checkable capability table** owned by FR-OS-010. It is the mechanism that keeps status honest across a multi-year surface (audit R1) and the artifact a reviewer reads instead of trusting prose.

### Statuses

| Status | Meaning | Required evidence |
| --- | --- | --- |
| **Implemented** | Works end-to-end through the documented API for the documented inputs, with no known gap in the documented behaviour. | At least one named passing conformance test (and a differential/property test where FR-OS-1803 applies). |
| **Partial** | A named, tested subset works; the remainder is refused by name. | A named passing test for the subset **and** a `limitations` list **and** a probe test asserting the named refusal for each excluded part. |
| **Unsupported** | Not provided. A request exercising it is refused with an explicit not-supported answer naming the capability. | A probe test asserting the named refusal. |
| **NotApplicable** | The documented feature cannot exist in this product for a stated structural reason (for example a JVM-only setting, a plugin-packaging concern, or a Lucene-format concern). | A `rationale` string and a probe test asserting the documented no-op or refusal. |

### Row schema (artifact contract)

Each row of `specs/023-opensearch/artifacts/capability-matrix.json` MUST carry:

| Field | Type | Rule |
| --- | --- | --- |
| `feature_id` | string | Stable `OS-<domain>-<n>` identifier from the audit's domain decomposition; unique across the file. |
| `domain` | string | One of `D1`…`D14` from audit §1. |
| `capability` | string | The documented feature name as a client would recognize it. |
| `doc_ref` | string | The documentation anchor for the pinned band. |
| `status` | enum | `implemented` \| `partial` \| `unsupported` \| `not_applicable` (machine tokens for the four statuses). |
| `evidence` | array of strings | Test names (conformance) and/or artifact paths; empty only for `unsupported` / `not_applicable`, which instead require `probe`. |
| `probe` | string \| null | The named refusal probe for `unsupported` / `partial` / `not_applicable`. |
| `limitations` | array of strings | Required and non-empty for `partial`; forbidden for `implemented`. |
| `rationale` | string \| null | Required for `not_applicable`. |
| `since` | string | Spec/version in which the status last changed. |
| `notes` | string \| null | Boundary reference (`FR-OS-19xx`) or tolerance reference where relevant. |

### Generation and gating rules

- **One row per documented feature ID.** The inventory is the documented API tree for the pinned band, decomposed into the audit's 14 domains. A documented API with no row is a defect; a row with no documented API is a defect.
- **Seeded at `Unsupported`.** At specification time every row is `Unsupported`. M0 delivers the seeded artifact plus the generator; no row may be hand-edited afterwards.
- **Generated, never hand-written.** A generator owned by this feature reads the source table (the same table conformance consumes) and emits both the JSON and a human-readable `capability-matrix.md`; a second run MUST be byte-identical, and CI MUST fail on a diff between committed and regenerated output.
- **Evidence must resolve.** For every `implemented` row, the cited evidence must exist and pass in the active profile; a missing, renamed, or failing test fails the gate and names the row (FR-OS-1801, FR-OS-1813).
- **No status without a probe or a test.** A row may not be `partial` without a refusal probe for the excluded part, and may not be `implemented` on the strength of a route existing.
- **The matrix is the release artifact.** The final report of this feature MUST be the generated matrix plus the differential report; a prose claim that contradicts the matrix is a defect.

### Relationship to the `020` and `021` tables

`020` owns a two-status vector table and `021` owns a three-status time-series table, both already implemented in code (`crates/vector/src/capability.rs`, `crates/timeseries/src/capability.rs`). This feature does **not** rewrite them. The OpenSearch matrix uses four statuses because it must distinguish "works on a subset" (`Partial`) from "deliberately absent" (`Unsupported`) from "structurally inapplicable" (`NotApplicable`). Where an OpenSearch row's capability is owned by `020` or `021`, the row cites that owner's test as additional evidence rather than duplicating its semantics.

## Requirements *(mandatory)*

Requirement IDs are stable and grouped by domain: `0xx` feature identity and governance, `1xx` HTTP/REST core, `2xx` index management, `3xx` documents, `4xx` mapping and field types, `5xx` analysis, `6xx` search, `7xx` aggregations, `8xx` vector search, `9xx` time series, `10xx` data streams and lifecycle, `11xx` ingest, `12xx` SQL/PPL, `13xx` cluster/node/cat/task/script/snapshot, `14xx` security, `15xx` search pipelines/transforms/federation, `16xx` Web UI, `17xx` non-functional, `18xx` testing and conformance, `19xx` external dependencies and documented boundaries.

### Functional Requirements — feature identity, reuse, and governance (`FR-OS-0xx`)

- **FR-OS-001**: This feature MUST deliver a complete-product OpenSearch-compatible subsystem, not a first-binary slice; `016` MUST remain unchanged and first-binary PostgreSQL/Redis obligations MUST NOT regress.
- **FR-OS-002**: The OpenSearch surface MUST be served by the existing `handler-elasticsearch` HTTP handler; no second handler crate, no second route tree, and no second protocol implementation MUST be introduced.
- **FR-OS-003**: Segment persistence MUST use `codec` `SSB1` blocks with a versioned footer and sparse index; the translog MUST use `storage::wal`. No second block format, log format, or storage engine MUST be introduced.
- **FR-OS-004**: Index metadata (settings, mappings, aliases, templates, data streams, lifecycle policies, pipelines, stored scripts, repositories) MUST live in `ContainerCatalog` rows and control-plane state; `ContainerCatalog`'s row store MUST NOT be used as the search index.
- **FR-OS-005**: Authentication, tenants, and authorization MUST resolve through `tenancy`/`authz`; no second identity store MUST exist, and the hardcoded `demo:demo` credential MUST be removed before any authenticated surface is claimed.
- **FR-OS-006**: `document_index` (L2), `search_index` (L3), the OpenSearch field datatypes, analyzers, aggregation kinds, and query kinds MUST be registered through the `003` extension path (`register_descriptor`/`register_search_extension`), and the baseline descriptor set and type count MUST remain byte-for-byte unchanged.
- **FR-OS-007**: Vector capabilities MUST be a projection over `vector::VectorEngine`; the engine's internals, metric order, and existing tests MUST NOT be forked or duplicated.
- **FR-OS-008**: Time-series capabilities MUST be a projection over `timeseries::Engine`; the `021` engine, container model, and Prometheus handler MUST NOT be forked or duplicated.
- **FR-OS-009**: The `protocols.opensearch` config block (accepting `protocols.elasticsearch` as an alias), its validation, its listener wiring, and the `compat` classification entries for every new verb MUST land in the same increment as the first route that depends on them.
- **FR-OS-010**: This feature MUST own the four-status capability matrix, its generator, and the artifacts `specs/023-opensearch/artifacts/capability-matrix.json` and `capability-matrix.md`; the matrix MUST be generated, and hand-editing a generated artifact MUST be a defect.
- **FR-OS-011**: Every capability claim MUST be backed by a named passing test or a named refusal probe; route existence, HTTP 200, an empty JSON body, a hardcoded metric, or a TODO MUST NOT be accepted as evidence.
- **FR-OS-012**: Root and info responses MUST report `version.distribution: "opensearch"` and a configurable `version.number` inside the declared compatibility band, and every response MUST carry the client-compatibility header set the pinned official clients require, documented as a compatibility shim.
- **FR-OS-013**: A differential harness against a reference OpenSearch endpoint MUST exist and be opt-in; without a configured reference, differential evidence MUST be recorded as `unverified` and MUST NOT be used to justify `Implemented`.
- **FR-OS-014**: The subsystem MUST emit `opensearch_*` metric series through the `observability` catalog and MUST NOT rename or drop existing series.

### Functional Requirements — HTTP/REST core and error semantics (`FR-OS-1xx`)

- **FR-OS-101**: `GET /` and `HEAD /` MUST return the documented cluster-info document (name, cluster name, cluster UUID, version block, tagline) derived from real process/cluster state.
- **FR-OS-102**: Every error response MUST use the documented envelope with `error.type`, `error.reason`, `error.root_cause[]`, `error.stack_trace` where the band includes it, and the top-level `status`, and MUST use the documented HTTP reason phrase (not a generic `Error`).
- **FR-OS-103**: The server MUST accept `application/json`, `application/x-ndjson`, and the documented vendor media types with their `compatible-with` parameters, and MUST refuse an unsupported media type with `406`/`415` naming the accepted set.
- **FR-OS-104**: Request bodies MUST be accepted with `Content-Encoding: gzip` (and the other documented encodings), and responses MUST be compressed when the client advertises `Accept-Encoding`; compression MUST be toggleable by a documented setting.
- **FR-OS-105**: `HEAD` MUST be supported on every documented `GET` route, returning identical status and headers with an empty body.
- **FR-OS-106**: Chunked request and response bodies MUST be supported, including NDJSON bodies for `_bulk` and `_msearch`; a truncated chunk MUST be refused without hanging the connection.
- **FR-OS-107**: HTTP/1.1 keep-alive, pipelining, `Connection: close`, and `Expect: 100-continue` MUST behave per the HTTP specification; a request MUST NOT leave the connection in an unparseable state.
- **FR-OS-108**: The documented URL parameters MUST be parsed and honoured: `pretty`, `human`, `filter_path`, `error_trace`, `flat_settings`, `typed_keys`, `refresh`, `routing`, `timeout`, `master_timeout`, `ignore_unavailable`, `allow_no_indices`, `expand_wildcards`, `wait_for_completion`, `dry_run`, `scroll`, `size`, `from`.
- **FR-OS-109**: Index expressions MUST support comma lists, wildcards, exclusions, `_all`, hidden indices, and date-math names, and MUST resolve consistently across every route that accepts them.
- **FR-OS-110**: `404`, `405`, `406`, `409`, `413`, `415`, `429`, and `503` MUST be used for their documented conditions, `405` MUST carry an `Allow` header, and no condition MUST be reported as a generic `400`.
- **FR-OS-111**: Search and write requests MUST honour `?timeout`; a search that exceeds it MUST return partial results with `timed_out: true` rather than an error, while a write that cannot start MUST be refused with `429`.
- **FR-OS-112**: `_plugins` and `_nodes/plugins` MUST report the native subsystems that exist under documented plugin names, and MUST NOT list a plugin whose routes are absent.
- **FR-OS-113**: A client disconnect MUST cancel the in-flight request's work, and large responses MUST be streamed rather than fully buffered where the documented API allows it.
- **FR-OS-114**: Request-body and header size limits, per-request concurrency limits, and `429` responses with `Retry-After` MUST be enforced and configurable.

### Functional Requirements — index management (`FR-OS-2xx`)

- **FR-OS-201**: `PUT /{index}` MUST create an index from the request body's `settings`, `mappings`, and `aliases`, validate every setting and mapping, and refuse an existing index with `resource_already_exists_exception`.
- **FR-OS-202**: `GET /{index}` MUST return settings, mappings, and aliases, honour `flat_settings`, and resolve wildcards, `_all`, hidden indices, and `expand_wildcards` consistently.
- **FR-OS-203**: `DELETE /{index}` MUST delete the index and its data, honour `ignore_unavailable` and `expand_wildcards`, and refuse an open-index pattern that matches nothing with the documented `404`.
- **FR-OS-204**: `GET`/`PUT /{index}/_settings` MUST read and update dynamic settings, MUST refuse a static-setting change on an open index with the documented exception (requiring close), and MUST report defaults versus explicit values.
- **FR-OS-205**: `GET`/`PUT /{index}/_mapping` MUST read and merge field mappings additively, MUST refuse an incompatible type change naming the field, and MUST report `_meta` and mapping parameters.
- **FR-OS-206**: `_alias`, `_aliases`, and `/{index}/_alias/{name}` MUST support atomic multi-action add/remove/remove_index, `filter`, `routing`, and `is_write_index`, with all-or-nothing semantics per request.
- **FR-OS-207**: Component templates (`_component_template`) MUST support create/get/delete, versions, `_meta`, and composition into index templates.
- **FR-OS-208**: Index templates (`_index_template`) MUST support create/get/delete, `index_patterns`, `priority`, `composed_of`, `template`, and `_meta`, and MUST compose component templates deterministically by priority.
- **FR-OS-209**: `POST /_index_template/_simulate` (and the `/{name}` form) MUST return the resolved settings/mappings/aliases for a would-be index, including component-template composition and overrides.
- **FR-OS-210**: `_reindex` MUST support source query, `max_docs`, `slices`, `script`, `op_type`, `version_type`, destination pipeline, and `conflicts`, reporting per-run counts and `failures`; a remote source is a documented boundary (FR-OS-1910).
- **FR-OS-211**: `_clone`, `_split`, and `_shrink` MUST enforce their documented preconditions (read-only source, green health, routing requirement where applicable, compatible settings) and MUST refuse naming the unmet precondition.
- **FR-OS-212**: `_open` and `_close` MUST change index state, MUST block reads/writes on a closed index while keeping metadata readable, and MUST be restart-durable.
- **FR-OS-213**: `_rollover` MUST support `max_docs`, `max_age`, `max_primary_shard_size`, `max_size`, and `min_*` conditions, `dry_run`, alias-based and data-stream-based rollover, and MUST report each condition's current value.
- **FR-OS-214**: `_field_caps` MUST report per-field `searchable`/`aggregatable`/type metadata for the requested fields and indices, consistent with the mapping and the query/aggregation support that actually exists.
- **FR-OS-215**: `_resolve/index` MUST resolve names, aliases, and data streams with their attributes (`open`, `closed`, `hidden`, `frozen`, backing indices).
- **FR-OS-216**: Index blocks (`index.blocks.read_only`, `read_only_allow_delete`, `read`, `write`, `metadata`) MUST be enforced on every read/write path and reported in settings.
- **FR-OS-217**: `/{index}/_stats`, `/_stats`, `/{index}/_segments`, `/{index}/_recovery`, and `/{index}/_shard_stores` MUST report real per-index/per-shard counters, segment lists, and recovery state, with `level=indices|shards`.
- **FR-OS-218**: Hidden indices, system-index flags, and date-math index names MUST be honoured on create, resolve, and delete, and MUST be reported by `_cat` and `_resolve`.
- **FR-OS-219**: `_refresh`, `_flush`, `_forcemerge`, and `_cache/clear` MUST be available per index and cluster-wide, MUST report real affected shard counts, and MUST NOT make searches unavailable.

### Functional Requirements — documents (`FR-OS-3xx`)

- **FR-OS-301**: `POST /{index}/_doc` MUST index with a generated id and `PUT|POST /{index}/_doc/{id}` with the supplied id, supporting `?refresh`, `?routing`, `?timeout`, `?version`/`version_type`, `?if_seq_no`/`?if_primary_term`, and `?pipeline`.
- **FR-OS-302**: `PUT|POST /{index}/_create/{id}` MUST create only, returning `409 version_conflict_engine_exception` (or `document_already_exists_exception` for the documented band) when the id exists.
- **FR-OS-303**: `GET /{index}/_doc/{id}` MUST return `_source` (honouring `_source`, `_source_includes`, `_source_excludes`), `_seq_no`, `_primary_term`, `_version`, `_routing`, and `found`, and MUST distinguish "index missing" from "document missing".
- **FR-OS-304**: `DELETE /{index}/_doc/{id}` MUST honour `?refresh`, `?routing`, versioning, and `if_seq_no`/`if_primary_term`, returning `result: "deleted"` or `"not_found"` with the documented status.
- **FR-OS-305**: `POST /{index}/_update/{id}` MUST support partial `doc`, `script`, `upsert`, `doc_as_upsert`, `detect_noop`, `retry_on_conflict`, and `_source` selection, and MUST merge nested objects per the documented rule.
- **FR-OS-306**: `_bulk` MUST execute a stream of `index`/`create`/`update`/`delete` actions, return one result per action in request order with per-item `status`/`error`, MUST NOT roll back successful items on a later failure, and MUST honour `?refresh` and `?pipeline`.
- **FR-OS-307**: `_mget` and `/{index}/_mget` MUST fetch by id list or document list, support `_source` filtering and `routing`, and return per-document `found`/`error` entries.
- **FR-OS-308**: `_update_by_query` MUST update exactly the documents matching the query, support `script`, `max_docs`, `slices`, `conflicts`, `?refresh`, and a pipeline, and MUST report `updated`, `version_conflicts`, `noops`, `failures`, and `timed_out` truthfully.
- **FR-OS-309**: `_delete_by_query` MUST delete exactly the matching documents with the same parameter/response contract as FR-OS-308, and MUST report `deleted` and `failures` truthfully.
- **FR-OS-310**: Refresh visibility MUST follow `refresh=true`, `false`, and `wait_for` plus `index.refresh_interval`, and `_refresh` MUST make acknowledged writes visible before returning.
- **FR-OS-311**: Internal, external, and `external_gte` versioning MUST be enforced per document, with a version conflict returning `409` and no mutation.
- **FR-OS-312**: `_seq_no` and `_primary_term` MUST be assigned per shard, returned on write/read, accepted for optimistic concurrency, and MUST survive restart with the same values.
- **FR-OS-313**: `_source` filtering MUST support includes/excludes, wildcards, nested paths, and `_source: false`; a stored `_source` disabled at mapping time MUST be reported and `GET` MUST omit it rather than reconstruct it.
- **FR-OS-314**: Indexing MUST apply a named ingest pipeline from `?pipeline=` or the index's `index.default_pipeline`/`index.final_pipeline`, and a failing pipeline MUST follow its `on_failure` contract (FR-OS-1104).
- **FR-OS-315**: Bulk and index requests MUST enforce bounded queues and reject with `429` plus `Retry-After` rather than growing memory without bound; a rejected item MUST report its own status in the bulk response.
- **FR-OS-316**: Id generation for auto-id documents MUST be unique per shard and routing-consistent, and `_id` uniqueness MUST hold per index; a duplicate id MUST be an update/conflict per `op_type`, never a silent duplicate document.
- **FR-OS-317**: A document write MUST be durable per the `013` contract before an acknowledgement that counts for write quorum; an in-memory-only acknowledgement MUST be reported as weaker where the API exposes it.
- **FR-OS-318**: Document writes MUST reject a document whose field violates `ignore_malformed: false`/`dynamic: "strict"` with the documented exception naming the field, and MUST NOT partially index it.

### Functional Requirements — mapping and field types (`FR-OS-4xx`)

- **FR-OS-401**: The engine MUST support the documented field type families: `text`, `keyword`, numeric (`long`, `integer`, `short`, `byte`, `double`, `float`, `half_float`, `scaled_float`, `unsigned_long`), `date`, `date_nanos`, `boolean`, `ip`, `binary`, `geo_point`, `geo_shape`, `object`, `nested`, `join`, `rank_feature`, `rank_features`, `completion`, `token_count`, `percolator`, `flat_object`, `alias`, `knn_vector`, and `derived`, each with its documented mapping parameters.
- **FR-OS-402**: Multi-fields (`fields`) and the `fields` search parameter MUST be supported so one source value can be indexed several ways and queried/retrieved by any of its names.
- **FR-OS-403**: Dynamic mapping MUST support `dynamic: true|false|strict|runtime`, dynamic templates (`match_mapping_type`, `match`, `unmatch`, `path_match`, `path_unmatch`, `mapping`), date detection, and numeric detection, with the applied rules reportable.
- **FR-OS-404**: Date formats MUST support the documented named formats and custom patterns, per-field `format`, `date_nanos`, `epoch_millis`, and the documented strict/lenient forms, and MUST reject an unparseable value naming the field and format.
- **FR-OS-405**: `ignore_malformed`, `null_value`, `coerce`, `ignore_above`, `index`, `doc_values`, `store`, `enabled`, `index_options`, `norms`, `similarity`, and `term_vector` MUST be honoured per field and reported in the mapping.
- **FR-OS-406**: `copy_to` MUST copy values into the target field(s) for indexing and query, without appearing in `_source`.
- **FR-OS-407**: Runtime fields MUST be definable in the mapping and per request, MUST be queryable, sortable, aggregatable, and usable in `fields`, and MUST execute in the bounded native script language (FR-OS-1909) rather than the full Painless surface.
- **FR-OS-408**: `object`, `nested`, and `join` (parent/child) MUST be supported; a `nested` query/aggregation MUST respect nested boundaries, and a child document write without the required `routing` MUST be refused naming the requirement.
- **FR-OS-409**: `rank_feature`, `rank_features`, `completion`, `token_count`, `flat_object`, and the `alias` field type MUST be supported with their documented query/suggest behaviour; `percolator` MUST index percolator queries and answer the `percolate` query for the documented subset, with the remainder a named `Partial` limitation.
- **FR-OS-410**: `derived` fields MUST be computable at query time from the documented `derived` mapping form and MUST be reported in `_field_caps` as non-indexed, non-stored.
- **FR-OS-411**: Mapping updates MUST be additive (new fields, new multi-fields, new dynamic templates); a type change, an analyzer change, or a change requiring reindex MUST be refused naming the field and the required transform (`010`).
- **FR-OS-412**: `GET /{index}/_mapping` and `GET /{index}/_mapping/field/{field}` MUST report the effective mapping, including `include_defaults` where requested, and MUST agree with `_field_caps`.
- **FR-OS-413**: Mapping explosion protection (`index.mapping.total_fields.limit`, depth limit, `index.mapping.nested_fields.limit`, `nested_objects.limit`) MUST be enforced with the documented exceptions.
- **FR-OS-414**: An unknown field type, an unknown mapping parameter, or a conflicting multi-field definition MUST be refused with `mapper_parsing_exception` naming the element; no index is created and no mapping is partially applied.
- **FR-OS-415**: Every field type's `searchable`/`aggregatable`/`sortable` capabilities MUST be reported consistently by `_field_caps` and enforced by the query/aggregation layer; advertising a capability the engine does not have is a conformance failure.
- **FR-OS-416**: `knn_vector` and the time-series fields (`date_nanos`, dimensions/metrics metadata) MUST be declared and validated through the same mapping path as any other field, with their dedicated rules in FR-OS-801 and FR-OS-902.

### Functional Requirements — analysis (`FR-OS-5xx`)

- **FR-OS-501**: Character filters MUST include the documented set (`html_strip`, `mapping`, `pattern_replace`) with their parameters, applied before tokenization.
- **FR-OS-502**: Tokenizers MUST include the documented set (at minimum `standard`, `whitespace`, `keyword`, `letter`, `lowercase`, `ngram`, `edge_ngram`, `pattern`, `path_hierarchy`, `classic`, `uax_url_email`, `char_group`, `simple_pattern`), each with its documented parameters.
- **FR-OS-503**: Token filters MUST include the documented set (at minimum `lowercase`, `uppercase`, `asciifolding`, `stop`, `stemmer`, `snowball`, `porter_stem`, `keyword_marker`, `synonym`/`synonym_graph`, `ngram`, `edge_ngram`, `shingle`, `word_delimiter`/`word_delimiter_graph`, `length`, `truncate`, `unique`, `pattern_replace`, `elision`, `decimal_digit`, `reverse`, `trim`, `apostrophe`, `cjk_width`/`cjk_bigram`, `fingerprint`), each with its documented parameters and position-increment semantics.
- **FR-OS-504**: Normalizers MUST support the documented keyword-level filters (for example `lowercase`, `asciifolding`) and MUST refuse a char filter or tokenizer inside a normalizer naming the offending element.
- **FR-OS-505**: Built-in analyzers MUST include `standard`, `simple`, `whitespace`, `stop`, `keyword`, `pattern`, `fingerprint`, and the documented language analyzers with their stemmer sets; an unknown analyzer name MUST be refused naming it.
- **FR-OS-506**: Custom analyzers and normalizers MUST be declarable per index and at cluster level, MUST be validated at declaration, and MUST be reported by `_settings`/`_analyze`.
- **FR-OS-507**: Synonyms MUST be supported inline and from files, in `synonym` and `synonym_graph` form, with multi-word expansions and `updateable` reload through the documented reload endpoint.
- **FR-OS-508**: `_analyze` MUST accept `text`/`text[]`, `analyzer`, `field`, `char_filter`, `tokenizer`, `filter`, `explain`, `attributes`, and `normalizer`, on both `POST /_analyze` and `POST /{index}/_analyze`, and MUST return tokens with `position`, `start_offset`, `end_offset`, and `type`.
- **FR-OS-509**: `_termvectors` and `_mtermvectors` MUST return terms, `terms` statistics, `field_statistics`, `positions`, `offsets`, `payloads`, and support artificial documents and requested field lists.
- **FR-OS-510**: Analysis output MUST be deterministic for a pinned version and configuration; changing a field's analyzer MUST NOT silently reinterpret existing indexed terms and MUST require reindex (FR-OS-411).
- **FR-OS-511**: Positions and offsets produced by analysis MUST feed phrase queries and highlighting correctly; a filter that changes positions (for example `stop` with `ignore_case` or `synonym_graph` multi-word) MUST be handled per the documented position rules.

### Functional Requirements — search (`FR-OS-6xx`)

- **FR-OS-601**: The query DSL MUST support the documented query families: `match`, `match_bool_prefix`, `match_phrase`, `match_phrase_prefix`, `multi_match` (all documented types), `term`, `terms`, `terms_set`, `ids`, `exists`, `prefix`, `wildcard`, `regexp`, `fuzzy`, `range`, `bool` (with `minimum_should_match`), `constant_score`, `dis_max`, `function_score` (all documented functions and `score_mode`/`boost_mode`/`max_boost`), `boosting`, `script`/`script_score`, `nested`, `has_child`/`has_parent`/`parent_id`, `geo_distance`/`geo_bounding_box`/`geo_polygon`/`geo_shape`/`geo_distance_feature`, the `span_*` family, `intervals`, `more_like_this`, `rank_feature`, `pinned`, `distance_feature`, `wrapper`, `percolate` (documented subset), and `knn` (FR-OS-804).
- **FR-OS-602**: BM25 scoring MUST implement the documented `k1`/`b` parameters (per-field `similarity` settings), with norms, boosts, and coordination behaviour producing documented scores; score order MUST be larger-better.
- **FR-OS-603**: Sorting MUST support field sort with `order`, `mode` (`min`, `max`, `sum`, `avg`, `median`), `missing` (`_last`, `_first`, or a value), `unmapped_type`, `_score`, `_doc`, `_shard_doc`, nested sort paths, geo distance sort, and script sort.
- **FR-OS-604**: Pagination MUST support `from`/`size` bounded by `index.max_result_window`, `search_after` with a required total-ordering tie-breaker, `scroll` with context creation/expiry/clear, and point-in-time (`_pit`) open/close with `keep_alive` plus `search_after` and aggregations over a PIT.
- **FR-OS-605**: `_msearch` MUST execute NDJSON header/body pairs, honour per-request `index`, return per-response results or per-response errors, and enforce `max_concurrent_searches`.
- **FR-OS-606**: `_count` MUST return the document count for a query (and support `terminate_after`), and MUST agree with `hits.total` for the same query.
- **FR-OS-607**: `rescore` MUST support `window_size`, `query_weight`, `rescore_query_weight`, and `score_mode`, and MUST NOT change the result set outside the window; a rescore above the window size MUST be refused naming the limit.
- **FR-OS-608**: Highlighting MUST support the documented highlighters for the declared subset (at minimum `unified` and `plain`), with `fields`, `pre_tags`/`post_tags`, `fragment_size`, `number_of_fragments`, `require_field_match`, and `no_match_size`; an unsupported highlighter MUST be refused by name.
- **FR-OS-609**: `explain` MUST return a per-hit `_explanation` tree with `value`, `description`, and `details` that arithmetically reproduces the hit score, including idf/tf/norm/boost components.
- **FR-OS-610**: `profile` MUST return a shard-level timing tree for query and aggregation phases that reflects real executed work; a profile that reports fabricated or constant timings MUST fail conformance.
- **FR-OS-611**: `collapse` MUST support `field`, `inner_hits`, and `max_concurrent_group_searches`, returning one hit per group with inner hits, and MUST refuse a collapse field that is not a keyword/numeric with `doc_values`.
- **FR-OS-612**: Search templates MUST support inline and stored (`id`) templates with parameters and the documented escaping, and MUST refuse an unknown template id or missing required parameter naming it.
- **FR-OS-613**: `_validate/query` MUST report `valid`, `error`, and `explanations` for a query without executing it, and MUST agree with the result of actually executing the same query.
- **FR-OS-614**: `_rank_eval` MUST be available as a documented boundary that either evaluates the documented request form against real results or refuses naming the unsupported rating/metric; it MUST NOT return fabricated metrics.
- **FR-OS-615**: `_search_shards` MUST report the real shard set a search would target, including node/shard indices that match the routing and preference.
- **FR-OS-616**: Search MUST honour `terminate_after`, `track_total_hits`, `min_score`, `post_filter`, `_source`, `stored_fields`, `docvalue_fields`, `script_fields`, `seq_no_primary_term`, `version`, `preference`, `routing`, `search_type`, and `request_cache`, and MUST report `_shards` totals/failures truthfully.
- **FR-OS-617**: Search MUST work across index lists, wildcards, aliases, and data streams, honouring `ignore_unavailable`, `allow_no_indices`, and `expand_wildcards`; a search matching no index MUST follow the documented error/empty behaviour.
- **FR-OS-618**: An unknown query type, an unknown parameter for a known query, or a query on an unmapped field where the DSL requires mapping MUST be refused with `parsing_exception`/`query_shard_exception` naming the element; no query clause may be silently ignored.
- **FR-OS-619**: `search_pipeline` (FR-OS-1501) and `slice`/`preference`/`routing` MUST be accepted and reported; `slice` MUST partition results completely and disjointly for the requested id/max.
- **FR-OS-620**: Date math in range/term boundaries and the `timezone` parameter MUST be applied per the documented rule, with a malformed date-math expression refused naming it.
- **FR-OS-621**: `search_after` and PIT semantics across refreshes MUST be documented and stable: a PIT pins a consistent searcher generation, and a `search_after` without a PIT documents its consistency bound.
- **FR-OS-622**: Search MUST enforce `search.max_buckets`, `index.max_result_window`, `search.max_open_scroll_context`, and per-request memory limits with the documented exceptions, never an OOM kill.

### Functional Requirements — aggregations (`FR-OS-7xx`)

- **FR-OS-701**: Bucket aggregations MUST include the documented set: `terms` (with `size`, `shard_size`, `min_doc_count`, `missing`, ordering by key/count/sub-aggregation, `include`/`exclude`), `rare_terms`, `significant_terms`, `significant_text`, `sampler`, `diversified_sampler`, `date_histogram` (`calendar_interval`/`fixed_interval`, `time_zone`, `offset`, `format`, `min_doc_count`, `extended_bounds`, `hard_bounds`, `keyed`), `auto_date_histogram`, `histogram`, `range`, `date_range`, `ip_range`, `filters`, `global`, `missing`, `nested`, `reverse_nested`, `children`, `parent`, `composite` (terms/histogram/date_histogram/geotile_grid sources with `after`), `multi_terms`, `adjacency_matrix`, `geohash_grid`, `geotile_grid`, and `geo_distance`.
- **FR-OS-702**: Metric aggregations MUST include `avg`, `sum`, `min`, `max`, `stats`, `extended_stats`, `value_count`, `cardinality`, `percentiles`, `percentile_ranks`, `median_absolute_deviation`, `weighted_avg`, `top_hits`, `scripted_metric`, `geo_bounds`, `geo_centroid`, `matrix_stats`, `string_stats`, `rate`, and `boxplot` where the documented band includes it.
- **FR-OS-703**: Pipeline aggregations MUST include `avg_bucket`, `sum_bucket`, `min_bucket`, `max_bucket`, `stats_bucket`, `extended_stats_bucket`, `percentiles_bucket`, `derivative`, `cumulative_sum`, `moving_fn`, `moving_avg` (where the band includes it), `bucket_script`, `bucket_selector`, `bucket_sort`, and `serial_diff`.
- **FR-OS-704**: `nested` and `reverse_nested` aggregations MUST respect nested document boundaries, and a `reverse_nested` MUST return to the correct parent scope with a correct `doc_count`.
- **FR-OS-705**: `doc_count` MUST equal the number of documents matching the bucket's scope and filters; a bucket's `doc_count` MUST NOT be derived from a single-field count when the scope is wider.
- **FR-OS-706**: Sub-aggregations MUST compose to arbitrary depth within `search.max_buckets`, and `_search`/`_msearch` MUST return identical aggregation results for identical requests.
- **FR-OS-707**: Bucket ordering MUST follow the documented rules (`_count`, `_key`, `_term`, sub-aggregation path, `order: asc|desc`), including `sum_other_doc_count` and `doc_count_error_upper_bound` reporting for distributed terms aggregations.
- **FR-OS-708**: Approximate aggregations MUST declare and meet tolerances: `cardinality` relative error within the documented bound at a given `precision_threshold`, and `percentiles`/`percentile_ranks` within the documented rank error at the configured `compression`; the fixture evidence MUST compare against exact computation.
- **FR-OS-709**: An aggregation-only request (`size: 0`) MUST omit hits, still report `hits.total`, and MUST compute complete aggregations.
- **FR-OS-710**: `search.max_buckets` MUST be enforced with `too_many_buckets_exception` naming the limit and the requested bucket count, and aggregation memory MUST be bounded by a circuit breaker that refuses rather than OOMs.
- **FR-OS-711**: Calendar and timezone bucketing MUST be correct across DST transitions and month/quarter/year boundaries, with `key` and `key_as_string` consistent and `format` applied.
- **FR-OS-712**: Aggregations MUST work over runtime fields and scripted values within the bounded script language, and MUST report a script error naming the expression rather than returning a wrong value.
- **FR-OS-713**: `global`, `filter`, and `filters` MUST have their documented scoping relative to the query and to sibling aggregations, and `post_filter` MUST apply to hits only, not to aggregations.
- **FR-OS-714**: An unsupported aggregation type or an unsupported parameter MUST be refused with `parsing_exception`/`aggregation_execution_exception` naming it; no aggregation may silently degrade to a different computation.

### Functional Requirements — vector search integration with `020` (`FR-OS-8xx`)

- **FR-OS-801**: `knn_vector` mapping MUST support `dimension`, `method.name`/`method.engine`/`method.space_type`/`method.parameters` (`m`, `ef_construction`, `ef_search`, `encoder`), `data_type` (`float`, `byte`, `binary`), `mode` (`in_memory`, `on_disk`), and `compression`, MUST support several k-NN fields per index, and MUST validate dimension/space type on write and search.
- **FR-OS-802**: The documented `method` vocabulary MUST map onto native indexes through a declared table: `lucene`/`faiss` + `hnsw` → native HNSW; `faiss` + `ivf`/`pq`/`disk` → native equivalent where an equivalent exists, otherwise a named `Partial` limitation; an unknown combination MUST be refused naming it. The applied mapping MUST be reported in the mapping and in `_field_caps`.
- **FR-OS-803**: `POST|GET /{index}/_knn_search` MUST accept `field`, `vector`, `k`, `filter`, and `_source` selection, return `hits.hits[]` with `_id`, `_score`, `_source`, and `_index`, and MUST validate the vector against the field's dimension and space type.
- **FR-OS-804**: `knn` inside `_search` MUST support a single clause and multiple clauses (with `boost`), `k`, `min_score`, `max_distance`, `radius`, and `filter`, and MUST combine clause scores per the documented rule while preserving global `from`/`size` semantics.
- **FR-OS-805**: A `filter` on a k-NN clause MUST be translated from Query DSL into the native filter model, MUST return exactly the filtered ground-truth set (no under-return), and MUST report whether exact or ANN execution was used.
- **FR-OS-806**: `exact` semantics MUST be honoured: where the API exposes exact search (or where no ANN index is usable), brute-force results MUST be returned; ANN recall MUST be gated against exact ground truth on fixtures.
- **FR-OS-807**: k-NN `_score` MUST be projected into a larger-better value in `[0,1]` with a declared, documented formula per space type (`l2`/`euclid`: `1/(1+d)`; `inner_product`: `(1+dot)/2`; `cosine`: `(1+cos)/2`), MUST be monotone in the underlying distance/similarity, and MUST NOT change the `020` engine's internal ordering.
- **FR-OS-808**: Radial search (`radius`/`max_distance`) MUST return all documents inside the bound ordered by `_score`, MUST compose with `k` per the documented rule, and MUST NOT return documents outside the bound to fill `k`.
- **FR-OS-809**: `script_score` MUST support the documented vector functions (`knn_score`, `cosineSimilarity`, `dotProduct`, `l1norm`, `l2norm`) in the bounded script language, and MUST refuse an unknown function or an incompatible vector type naming it.
- **FR-OS-810**: Hybrid search (a `knn` clause plus a lexical query clause, and multi-clause k-NN) MUST be supported with documented score combination; normalization/combination through a search pipeline (FR-OS-1501) MUST produce the documented arithmetic/geometric result.
- **FR-OS-811**: `rescore` MUST be applicable to k-NN results within the documented window, and MUST NOT change membership outside the window.
- **FR-OS-812**: Neural/`_train_model`-dependent search MUST be a documented boundary: no model serving is provided, the ML route refuses naming the capability, and any model-dependent query form is refused rather than approximating an embedding.
- **FR-OS-813**: k-NN indexes MUST persist and rebuild: after restart the index is either usable as persisted or rebuilt from documents, a stale graph MUST NOT serve results, and the rebuild is observable.
- **FR-OS-814**: k-NN writes MUST be covered by the translog/durability contract (FR-OS-317) so an acknowledged vector document is never lost.
- **FR-OS-815**: A `knn_vector` write with a wrong dimension, a `null` value where not allowed, or a NaN/infinite element MUST be refused naming the field and the constraint, with nothing stored.
- **FR-OS-816**: Filter translation MUST NOT silently drop an unsupported filter operator: an operator with no native translation MUST be refused naming the operator, or executed by the exact path with the operator applied correctly.

### Functional Requirements — time-series integration with `021` (`FR-OS-9xx`)

- **FR-OS-901**: A data stream with `index.mode: time_series` MUST be creatable with the documented TSDS settings (`index.time_series.start_time`/`end_time`, `routing_path`, lookback/`index.time_series.*` settings), MUST validate them at creation, and MUST report them in settings.
- **FR-OS-902**: TSDS dimension fields MUST be limited to the documented types (keyword/ip/numeric/date variants), metric fields MUST be numeric (or a documented aggregate type), and a mapping violating either rule MUST be refused naming the field.
- **FR-OS-903**: `date_nanos` MUST store and order nanosecond timestamps without truncation, mixed `date`/`date_nanos` comparisons MUST follow the documented promotion rule, and the existing millisecond path used by `021`/Prometheus MUST stay unchanged.
- **FR-OS-904**: TSDS routing and id generation MUST derive from the dimension set (`_tsid`/document id determinism) so identical dimension values route to the same shard, and the derived fields MUST be queryable and reported by `_field_caps`.
- **FR-OS-905**: Retention and downsampling for TSDS MUST map onto `021` retention (partition/backing-index drop) and `021` rollup, with the rollup output carrying the declared resolution marker; the mapping MUST be documented and MUST NOT create a second retention mechanism.
- **FR-OS-906**: `_msearch` and `_search` across a data stream MUST query every backing index generation, merge results in the documented order, and MUST NOT return duplicate documents from overlapping generations.
- **FR-OS-907**: A document written to a data stream MUST require `@timestamp`, MUST land in the current write index, and MUST be refused naming the field when the timestamp is missing or outside the accepted bounds.
- **FR-OS-908**: Time-series queries (range, `date_histogram`, `cardinality`, `rate`) MUST return the same values as the equivalent `021` PromQL evaluation on the same fixture, within the declared tolerance.
- **FR-OS-909**: The `021` Prometheus handler and its conformance MUST remain unregressed; a TSDS index and a Prometheus container MUST be views of the same engine data where they describe the same series.
- **FR-OS-910**: TSDS metadata fields (`_tsid`, `_ts_routing_hash`, dimension/metric designation) MUST be visible through `_field_caps`, `_mapping`, and `_cat`, and MUST NOT be silently writable by clients where the documented API forbids it.
- **FR-OS-911**: Data-stream downsampling/rollup index naming and generation MUST follow the documented convention, and an attempt to write directly to a backing index MUST be refused naming the data stream.
- **FR-OS-912**: A `date` field MUST continue to truncate to milliseconds per the documented behaviour while `date_nanos` preserves nanoseconds; the difference MUST be observable in a test and MUST NOT be described as nanosecond support for `date`.

### Functional Requirements — data streams and lifecycle (`FR-OS-10xx`)

- **FR-OS-1001**: `PUT|POST /_data_stream/{name}`, `GET /_data_stream`, `GET /_data_stream/{name}`, `DELETE /_data_stream/{name}`, and `GET /_data_stream/{name}/_stats` MUST be supported with the documented response shape.
- **FR-OS-1002**: A data stream MUST have generation-numbered hidden backing indices with the documented naming, a single write index, and `_data_stream/{name}/_rollover` advancing the generation.
- **FR-OS-1003**: Creating a data stream MUST require a matching composable index template declaring `data_stream`; a missing or ambiguous template MUST be refused naming the reason, and template changes MUST apply to future backing indices only.
- **FR-OS-1004**: Rollover MUST support the documented conditions (`max_age`, `max_docs`, `max_primary_shard_size`, `max_size`, `min_docs`, `min_primary_shard_size`), `dry_run`, and automatic rollover driven by the lifecycle policy.
- **FR-OS-1005**: Lifecycle policies MUST be manageable through the documented ISM API (`_plugins/_ism/policies` CRUD, attach/detach, `_explain`, `_retry`, `_remove`) and the `_ilm` compatibility routes where the band includes them, with `_ilm/status`, `_ilm/start`, and `_ilm/stop`; changing an attached policy and moving an index to a named state/step MUST be supported and MUST report the resulting state.
- **FR-OS-1006**: Lifecycle states/actions MUST cover the documented set this product can express (rollover, read-only, force-merge, shrink, replica count change, snapshot, allocation change, delete) and MUST refuse an action it cannot express naming it.
- **FR-OS-1007**: `_ilm/explain` (and the ISM explain form) MUST report the real policy, state, step, `step_time`, and any error for each managed index.
- **FR-OS-1008**: A delete phase MUST remove whole backing indices/partitions at the documented `min_age`, MUST NOT rewrite surviving data for a pure time-based deletion, and MUST be observable in counts and metrics.
- **FR-OS-1009**: Lifecycle execution MUST be a durable, idempotent, restart-safe state machine owned by the control plane with a single executor per policy (leadership), and MUST NOT double-apply an action after restart.
- **FR-OS-1010**: `_data_stream` stats MUST report real backing-index counts, store size, and lifecycle state, and MUST agree with `_cat/indices` for the same indices.
- **FR-OS-1011**: Name collisions between an index, an alias, and a data stream MUST be refused naming both objects; a write alias pointing at a data stream's backing index MUST be refused.
- **FR-OS-1012**: `expand_wildcards` and hidden-index handling MUST include `.ds-*` backing indices only when hidden expansion is requested, and `_cat` output MUST mark them hidden.

### Functional Requirements — ingest pipelines (`FR-OS-11xx`)

- **FR-OS-1101**: `PUT|GET|DELETE /_ingest/pipeline/{id}` MUST support pipeline CRUD with `description`, `version`, `_meta`, `processors`, and `on_failure`, and `POST /_ingest/pipeline/_simulate` (and `/{id}/_simulate`) MUST simulate without touching data.
- **FR-OS-1102**: The processor set MUST include the documented processors this product can execute natively: `set`, `remove`, `rename`, `convert`, `date`, `date_index_name`, `grok`, `dissect`, `kv`, `json`, `csv`, `lowercase`, `uppercase`, `trim`, `split`, `join`, `gsub`, `append`, `foreach`, `dot_expander`, `user_agent`, `pipeline`, `fail`, `drop`, `sort`, `community_id`, `fingerprint`, `html_strip`, `url_decode`, `urldecode`, `bytes`, and `script`; `geoip` and `enrich` are documented boundaries (FR-OS-1910) unless their data source is natively available.
- **FR-OS-1103**: `grok` MUST support the documented pattern library, custom `pattern_definitions`, `match` against several fields, `break_on_match`, `ignore_missing`, and `ignore_failure`, and MUST refuse an uncompilable pattern at pipeline creation naming it.
- **FR-OS-1104**: Conditional execution (`if`/`else` with the documented expression subset), `ignore_failure`, `tag`, `on_failure` at processor and pipeline level, and `drop`/`fail` MUST follow the documented semantics, and a failure MUST name the processor tag.
- **FR-OS-1105**: `GET /_nodes/ingest` MUST report the available pipelines and processor types for the node, derived from the registered processor set.
- **FR-OS-1106**: A pipeline MUST be applicable from `?pipeline=` on index/bulk, from `index.default_pipeline`, and from `index.final_pipeline`, with the documented precedence and per-index reporting.
- **FR-OS-1107**: `_simulate` MUST report the transformed document and the per-processor trace for `verbose: true`, and MUST produce the same result as a real ingest for the same input.
- **FR-OS-1108**: Ingest MUST be asynchronous on the request path, MUST NOT perform blocking I/O on worker threads, and MUST refuse a pipeline whose processor requires an unavailable external data source naming the processor.
- **FR-OS-1109**: An unknown processor type, an invalid processor parameter, or a circular pipeline reference MUST be refused at creation with the documented exception naming the element.
- **FR-OS-1110**: Ingest MUST emit `opensearch_ingest_*` metrics (documents processed/failed, processor duration, pipeline errors) with the `008` label set.

### Functional Requirements — SQL and PPL (`FR-OS-12xx`)

- **FR-OS-1201**: `POST /_plugins/_sql` MUST accept the documented request form (query, `fetch_size`, `filter`/`parameters` where applicable), execute against real indices, and return `schema`, `datarows`, `total`, `size`, and `status`; `POST /_plugins/_sql/_explain` and the `close` cursor endpoint MUST be supported.
- **FR-OS-1202**: The SQL dialect MUST support the documented subset this feature pins: `SELECT` with field expressions and aliases, `FROM` with index expressions, `WHERE`, `GROUP BY`, `HAVING`, `ORDER BY`, `LIMIT`/`OFFSET`, scalar functions, aggregate functions, and subqueries in the pinned subset; joins and window functions are `Partial` boundaries declared in the capability matrix.
- **FR-OS-1203**: Cursor pagination MUST honour `fetch_size`, return a `cursor`, accept the cursor on subsequent calls, expire per the documented TTL, and refuse a closed/expired cursor naming it.
- **FR-OS-1204**: SQL, PPL, and the query DSL MUST lower into the same logical query plan and execute on the same engine; an equivalent query in the three surfaces MUST return identical rows/hits (differential test).
- **FR-OS-1205**: `POST /_plugins/_ppl` and `POST /_plugins/_ppl/_explain` MUST support the documented subset: `source`, `where`, `fields`, `stats` (with `by`), `sort`, `head`, `eval`, `rename`, `dedup`, `top`, `rare`, and `parse`; unsupported commands are `Partial`/`Unsupported` rows.
- **FR-OS-1206**: An unsupported construct MUST be refused with the documented language error (`SyntaxCheckException`/`SemanticCheckException` form) naming the construct and position; no silent rewrite and no fallback to a different query.
- **FR-OS-1207**: `_explain` and `_translate` for SQL/PPL MUST return the lowered plan / equivalent query DSL body (the same shape the DSL would produce) rather than a source-text echo, so a reviewer can verify there is no second executor.
- **FR-OS-1208**: SQL/PPL MUST enforce the same authorization as the DSL for the referenced indices and fields, including document- and field-level security, and MUST NOT allow privilege escalation through translation (for example an aggregation over a forbidden field).
- **FR-OS-1209**: Asynchronous search (`_plugins/_asynchronous_search`) MUST be a documented boundary row; a request MUST be refused naming the capability rather than returning an incomplete synchronous result.

### Functional Requirements — cluster, node, cat, task, script, and snapshot APIs (`FR-OS-13xx`)

- **FR-OS-1301**: `GET /_cluster/health` MUST compute `green`/`yellow`/`red` from real shard states, report index/shard counts, `relocating_shards`, `initializing_shards`, `unassigned_shards`, and support `?level=indices|shards`, `wait_for_status`, and `timeout`.
- **FR-OS-1302**: `GET /_cluster/state` MUST render metadata/routing table/node state from the control plane, honour `?filter_path`-style component selection, and MUST agree with `_cluster/health`.
- **FR-OS-1303**: `GET /_cluster/stats` and `GET /_nodes/stats` MUST report real counters for indices, process, threads, and OS; a JVM section MUST NOT be fabricated — it is either absent or reported as a documented `NotApplicable` boundary.
- **FR-OS-1304**: `GET|PUT /_cluster/settings` MUST support persistent and transient scopes, `flat_settings`, reset via `null`, and validation of dynamic settings, with unknown settings refused naming them.
- **FR-OS-1305**: `GET|POST /_cluster/allocation/explain` MUST derive its answer from real `placement` decisions and report the actual deciders/reasons for an unassigned shard.
- **FR-OS-1306**: `POST /_cluster/reroute` MUST support `move`, `allocate_replica`, `allocate_empty_primary`, and `cancel`, honour `dry_run` and `explain`, and MUST refuse an impossible command naming the reason.
- **FR-OS-1307**: `GET /_cluster/pending_tasks`, `GET /_tasks`, `GET /_tasks/{id}`, and `POST /_tasks/{id}/_cancel` MUST reflect real control-plane and search tasks; `_nodes/hot_threads` MUST report the real runtime's thread state or a documented boundary, never a fabricated dump.
- **FR-OS-1308**: The `_cat` API MUST implement the documented set (at minimum `aliases`, `allocation`, `count`, `fielddata`, `health`, `indices`, `master`, `nodeattrs`, `nodes`, `pending_tasks`, `plugins`, `recovery`, `repositories`, `segments`, `shards`, `snapshots`, `templates`, `thread_pool`), with `?format=json|yaml|text`, `?h=`, `?v`, and `?help`, and each row MUST come from real state.
- **FR-OS-1309**: `GET /_nodes`, `GET /_nodes/{id}`, and `GET /_nodes/{id}/stats` MUST report node identity, roles, labels/attributes, and metrics mapped from real process state; `_remote/info` is a documented boundary.
- **FR-OS-1310**: `PUT|GET|DELETE /_scripts/{id}` MUST store scripts with `lang`, `source`/`id`, `params`, and `_meta`, and any script-consuming API MUST resolve by id with the documented error for an unknown id.
- **FR-OS-1311**: `_snapshot` MUST support repository registration/verification, snapshot create/get/status/delete, and restore with `indices`, `rename_pattern`/`rename_replacement`, `include_global_state`, `partial`, and `wait_for_completion`, with real shard/file counts.
- **FR-OS-1312**: `GET /{index}/_recovery` MUST report real per-shard recovery stages and byte/file progress during and after a restore or shard move.
- **FR-OS-1313**: Voting-configuration and membership-changing routes MUST map onto Raft membership (`006`/`011`) or be a documented boundary; no route may claim to change membership while changing nothing.
- **FR-OS-1314**: `_flush`, `_refresh`, and `_forcemerge` at cluster scope MUST report real affected shard counts and MUST NOT stall the runtime.
- **FR-OS-1315**: Cluster-level limits (`search.max_buckets`, `index.max_result_window` default, scroll limits, bulk size/queue) MUST be settable and enforced consistently with FR-OS-622 and FR-OS-315.
- **FR-OS-1316**: `_plugins/_security` routes MUST follow FR-OS-14xx; a security route with no native backing MUST be a boundary row with a named refusal, not an empty success.
- **FR-OS-1317**: `GET /_cluster/health` and every status-bearing route MUST NOT hardcode a status; a conformance test MUST force each state (green/yellow/red) and assert the computed value.

### Functional Requirements — security (`FR-OS-14xx`)

- **FR-OS-1401**: Authentication MUST accept the documented mechanisms (HTTP Basic, bearer token, API key) and resolve them through the `tenancy` identity store; no credentials MUST be hardcoded in the binary.
- **FR-OS-1402**: Authorization MUST enforce index privileges (read/write/create/delete/manage and the documented `indices:*` set), cluster privileges (`cluster:monitor/*`, `cluster:admin/*`), document-level security (as a query filter), and field-level security (as `_source`/field filtering), and MUST report the resolved privileges through the documented auth-info route.
- **FR-OS-1403**: User, role, and role-mapping management through `_plugins/_security/api/*` MUST be a mapping onto the native `authz` store, and MUST refuse (naming the capability) any documented endpoint whose semantics cannot be expressed there; no shadow user store may be created.
- **FR-OS-1404**: API keys MUST be created, listed, and revoked through the documented API mapped onto `014` keys, with the key's role set and expiry enforced.
- **FR-OS-1405**: Audit events (authentication success/failure, authorization denial, admin action, security-config change) MUST be produced through the native audit path and MUST be queryable through the documented audit API mapped onto it.
- **FR-OS-1406**: Dashboards-style tenant objects MUST map onto namespaces; a tenant operation that cannot be expressed MUST be a boundary row naming it, with no parallel tenant store.
- **FR-OS-1407**: TLS for the OpenSearch listener MUST be configured by the protocol/transport layer, and the security plugin's TLS settings MUST be reported as a documented boundary rather than silently ignored.
- **FR-OS-1408**: Roles and permissions MUST be stored in control-plane storage (constitution XIII) and MUST survive restart; a node-local role cache MUST NOT become the source of truth.
- **FR-OS-1409**: Authorization MUST be enforced identically for DSL search, SQL/PPL, bulk, snapshots, the UI endpoints, and every `_cat`/`_cluster` route; no route may bypass it.
- **FR-OS-1410**: An authorization denial MUST return `403` with `security_exception` naming the missing privilege and the resource; it MUST NOT be reported as `404` except where the documented hiding rule applies, and that rule MUST be declared.
- **FR-OS-1411**: Per-namespace quotas and capacity limits MUST be enforced from `007` and reported with named rejections (`005` FR-021), not as generic `429`s without a reason.

### Functional Requirements — search pipelines, transforms, and federation (`FR-OS-15xx`)

- **FR-OS-1501**: Search pipelines MUST support CRUD at `/_search/pipeline/{id}` and application via `?search_pipeline=`, with the documented processors this product can execute natively: `filter_query`, `rename_field`, `script`, `oversample`, `collapse`, and `normalization-processor` (min-max/L2 normalization with arithmetic/geometric/harmonic combination); a processor with no native implementation MUST be refused naming it.
- **FR-OS-1502**: Search-pipeline normalization MUST produce the documented combined score for hybrid queries, and the same pipeline MUST produce the same result through `_search` and `_msearch`.
- **FR-OS-1503**: Index transforms (`_plugins/_transform` create/get/start/stop/explain/stats) MUST be implemented natively where the native query and bulk path can express them, supporting batch and continuous modes, a destination index, and a source query.
- **FR-OS-1504**: A continuous transform MUST checkpoint durably, resume after restart without duplicating or losing destination documents, and report real `status`/`stats` (documents processed, checkpoint, failures).
- **FR-OS-1505**: Cross-cluster search MUST be supported when the remote is a SpaceStorage cluster reachable through `internode` — with `cluster:index` expressions and `_clusters` metadata — and MUST be a named boundary when the remote is a foreign OpenSearch cluster, because no peer protocol is emulated.
- **FR-OS-1506**: Cross-cluster replication MUST map onto native log-follower replication (`012`) for a SpaceStorage peer, and MUST be a named boundary for a foreign peer; a configured foreign remote MUST produce the documented boundary error, not a half-replicated state.
- **FR-OS-1507**: `_plugins/_ml`, `_plugins/_alerting`, `_plugins/_anomaly_detection`, `_plugins/_notifications`, and `_plugins/_asynchronous_search` MUST each be a capability row with a named refusal and a probe test; no route may return a fabricated success body.
- **FR-OS-1508**: Every federation/transform boundary MUST name its native integration seam (the endpoint or subsystem a real deployment would use) in the row's `notes`, so the boundary is a documented product decision rather than a missing feature.

### Functional Requirements — Web UI (`FR-OS-16xx`)

- **FR-OS-1601**: The UI MUST be built in `crates/admin-ui` with maud server-rendered markup, vanilla JS, and the existing `ui.css` tokens; no JS framework, bundler, or second design system MUST be introduced.
- **FR-OS-1602**: The design system MUST be extended with documented tokens (color, spacing, type scale, elevation, radius, focus ring, motion) and reusable components (density-aware table, status pill, key/value panel, tabs, drawer, dialog, toast, form controls, JSON/code editor, chart primitives), published as a UI style-guide artifact.
- **FR-OS-1603**: A cluster overview MUST show real health, node and index/shard counts, capacity, and a topology view derived from `placement`/membership data, with the data timestamp and a manual refresh.
- **FR-OS-1604**: A node explorer MUST list nodes with roles/labels/resources and a detail view with hosted shards, real metrics, and thread/task state.
- **FR-OS-1605**: An index explorer MUST list indices with health/docs/size/shards, and a detail view with settings, mappings, aliases, stats, and segments, plus create/delete/close/open/refresh/flush/force-merge actions that call the real endpoints.
- **FR-OS-1606**: A shard explorer MUST list shards with state/size/docs/node, show the allocation explanation for unassigned shards, and offer a reroute flow with a dry-run preview before applying.
- **FR-OS-1607**: Cluster operations MUST include health history, allocation explain, reroute, persistent/transient settings editing with validation, and snapshot repository/snapshot/restore management.
- **FR-OS-1608**: Data management MUST cover index and component templates, aliases, data streams with generations, ISM/ILM policies with a state/step view, rollover, retention, and ingest pipelines with a simulate editor.
- **FR-OS-1609**: A search workbench MUST provide Query DSL, SQL, and PPL editors with validation, run against a selected index/alias/data stream, and render hits, aggregations, `_explain`, and `profile`, with history, saved queries, and copy-as-curl.
- **FR-OS-1610**: A Discover view MUST build its field list from `_field_caps`/mapping, provide a filter bar that emits real Query DSL, a time range and `date_histogram`, a results table with expandable `_source`, and saved searches.
- **FR-OS-1611**: Visualizations MUST support at least bar/line/area/pie/table/metric/gauge over real aggregation responses, with a bucket/metric builder that emits the `_search` it will run.
- **FR-OS-1612**: Dashboards MUST support a grid layout, panels bound to saved visualizations/searches, a global time range and filters, a refresh interval, and view/edit modes, persisted through real endpoints.
- **FR-OS-1613**: Security pages MUST cover users, roles, role mappings, API keys, and an audit viewer **only** for capabilities that have a real endpoint; a page for an unbacked capability MUST NOT ship.
- **FR-OS-1614**: Navigation MUST be a single shell with stable, deep-linkable URLs for Overview, Nodes, Indices, Shards, Data streams, Ingest, Search, Discover, Visualize, Dashboards, Snapshots, Security, and Settings, with breadcrumbs and preserved filter/time state in the URL.
- **FR-OS-1615**: Every control MUST be backed by a real endpoint: no hardcoded rows, no fabricated metrics, no client-side aggregation that the server did not compute, and no `innerHTML` placeholder data.
- **FR-OS-1616**: UX states MUST be honest and complete: loading skeletons, empty states, error surfaces that show the server's `error.type`/`reason`, destructive confirmation, disabled-with-reason only where the reason is itself from the server, and no silent failure.
- **FR-OS-1617**: The UI MUST meet WCAG 2.2 AA for the primary flows: semantic landmarks, visible focus, contrast at least 4.5:1 for text, full keyboard operability, ARIA for tables/tabs/dialogs, reduced-motion support, and accessible names for icon-only controls.
- **FR-OS-1618**: The UI MUST be responsive down to 360 px width, converting wide tables to stacked cards without horizontal scrolling of primary content, and MUST remain usable at 200% zoom.
- **FR-OS-1619**: Light and dark themes MUST be token-driven (`prefers-color-scheme` plus an explicit persisted toggle), with no hardcoded colors in page code.
- **FR-OS-1620**: UI testing MUST include component/unit tests (maud markup and JS behavior), API contract tests against the real handlers, end-to-end browser tests against a live node with **no mocked data**, and automated accessibility checks; a page whose data is mocked MUST NOT pass.
- **FR-OS-1621**: The UI MUST use a keyed render primitive for polling updates so focus, text selection, and scroll position survive a refresh; a whole-view `innerHTML` replacement is forbidden.
- **FR-OS-1622**: Polling MUST be bounded: conditional requests or ETags where available, backoff on error, pause when the tab is hidden, and no busy loop; a `401`/`403` MUST stop polling and surface the auth error.
- **FR-OS-1623**: UI authorization MUST reflect the caller's privileges (hidden or read-only controls) while the server remains the only enforcement point; the UI MUST NOT be the sole gate for any action.
- **FR-OS-1624**: The UI MUST emit its own `opensearch_ui_*` metrics (page views, request latency, errors) through `observability`, and MUST NOT scrape the OpenSearch endpoint from the browser for data the server can serve directly.
- **FR-OS-1625**: Total added JavaScript MUST stay within a declared budget (documented in the style guide) with no runtime dependency download; the console MUST work with JavaScript disabled for read-only pages where the documented shell supports it.
- **FR-OS-1626**: Every UI page MUST state the freshness of its data (last refresh time) and MUST NOT display stale data as live after a failed refresh.

### Non-functional requirements (`FR-OS-17xx`)

Targets below are **contracts with evidence**, expressed against a declared reference hardware profile and corpus; a target without a committed benchmark artifact is not met (FR-OS-1714).

- **FR-OS-1701**: Bulk indexing MUST sustain a declared documents-per-second rate at a declared bulk size and document shape, measured per allocated vCPU on the reference profile, with the achieved number and profile committed as a benchmark artifact.
- **FR-OS-1702**: Search latency MUST meet declared p50 and p99 bounds for declared query shapes (single `term`, `match`, multi-clause `bool`, filtered aggregation) at a declared corpus size and shard count, measured over a sustained run rather than a warm single request.
- **FR-OS-1703**: Aggregation memory MUST be bounded: per-request and per-shard aggregation memory MUST be accounted and refused via a circuit breaker (`429`/`too_many_buckets_exception`) before the process is at risk, and a hostile aggregation request MUST NOT OOM the node.
- **FR-OS-1704**: Recovery time MUST be bounded: reopening an index of a declared document/segment count MUST reach searchable state within a declared time, and a restart with an existing translog MUST recover the acknowledged tail within a declared time.
- **FR-OS-1705**: Vector search MUST meet declared throughput (queries per second at a declared `k`/`ef_search`) and recall (`recall@k` against exact search) on the reference fixture; a recall shortfall fails the gate with the measured value.
- **FR-OS-1706**: Time-series ingestion and query MUST meet declared sample-per-second and range-query latency bounds on the reference fixture, without regressing `021`'s own numbers.
- **FR-OS-1707**: Segments MUST be mmap'd and accessed through a block-level sparse index; a request MUST NOT decode a whole segment, MUST NOT `read_to_end` a segment file, and MUST NOT materialize an entire field's doc values to answer a single-document lookup. Zero-copy reads are required for stored fields and doc values where the block format permits.
- **FR-OS-1708**: Backpressure MUST be explicit: bounded bulk/ingest queues, bounded search concurrency, `429` with `Retry-After`, and rejection **before** memory exhaustion; the node MUST remain responsive under overload and MUST report the rejection reason.
- **FR-OS-1709**: Concurrency MUST be shard-level: searches across shards MUST run in parallel up to a configured limit, a refresh MUST NOT block in-flight searches (searcher generations via `ArcSwap`), and a single slow query MUST NOT serialize all others.
- **FR-OS-1710**: Memory MUST be accounted per index/shard and per request, with configurable budgets; exceeding a budget MUST produce a named refusal, and the accounting MUST be exposed as metrics.
- **FR-OS-1711**: Crash recovery MUST be tested with `SIGKILL` after acknowledgement at each lifecycle stage (translog append, refresh, flush, merge, snapshot, transform checkpoint, lifecycle step) and MUST leave every index queryable with no acknowledged document lost and no partially merged segment served.
- **FR-OS-1712**: Fuzzing MUST cover the parsers and readers that face untrusted input: HTTP request parsing, NDJSON body splitting, Query DSL JSON, aggregation JSON, date/date-math parsing, SQL/PPL parsing, analyzer configuration, Grok patterns, and segment/footer readers against corrupted bytes. A crash, hang, or unbounded allocation found by fuzzing is a defect.
- **FR-OS-1713**: Compatibility tolerances MUST be declared and enforced: `_score` comparison tolerance, aggregation float tolerance, tie-breaking order for equal scores, and the `cardinality`/`percentiles` error bounds. A tolerance MUST NOT be widened to make a failing test pass without a spec amendment.
- **FR-OS-1714**: Every performance claim MUST be reproducible: the benchmark harness, the hardware profile, the corpus generator seed, and the raw results MUST be committed as artifacts; a number without an artifact is not evidence.
- **FR-OS-1715**: Resource isolation MUST be enforced: search, write, refresh, merge, and durability work MUST use separate bounded pools, merges and fsync MUST run off the async worker pool (constitution II), and a merge storm MUST NOT starve searches.
- **FR-OS-1716**: No database request work MUST block a Tokio worker thread; any blocking operation (fsync, large file IO, compression of a large block) MUST be dispatched to the dedicated blocking pool.
- **FR-OS-1717**: Startup and shard-open time MUST be bounded and measured: a node with a declared number of shards MUST be ready within a declared time, and shard opening MUST be concurrent rather than serial across all shards.
- **FR-OS-1718**: Disk amplification MUST be bounded: segments plus translog MUST stay within a declared factor of the logical document size, and the merge policy MUST reclaim deleted documents within a declared bound.
- **FR-OS-1719**: Large-scale behaviour MUST be demonstrated on a declared envelope (documents, shards, indices, fields) with a repeatable harness; behaviour outside the envelope MUST be documented as unverified rather than implied.
- **FR-OS-1720**: Index and segment ceilings (`index.mapping.total_fields.limit`, max shards per node, max segment count per shard, max doc count per segment) MUST be enforced with named errors and reported in `_cluster/stats`/`_nodes/stats`.
- **FR-OS-1721**: Slow logs MUST be supported for search and indexing with configurable thresholds per level (`warn`, `info`, `debug`, `trace`), MUST record the real query/write, took time, and target index/shard, and MUST be configurable at index and cluster scope; a slow-log entry MUST NOT be synthesized for a request that did not execute.

### Testing and conformance requirements (`FR-OS-18xx`)

- **FR-OS-1801**: Test names MUST follow a stable scheme `os_<domain>_<capability>_<case>` (for example `os_search_match_phrase_positions`, `os_index_rollover_conditions`, `os_ui_shard_reroute_dry_run`), so a capability row can cite an exact test.
- **FR-OS-1802**: Tests MUST exist at three levels: crate-level **unit** tests for parsers, segment readers/writers, analysis chains, and scoring math; **integration** tests for the handler and engine together; and **conformance** tests gated per profile (at minimum a core profile for HTTP/index/document/search/aggregation and a complete profile that adds vector, time series, lifecycle, ingest, SQL/PPL, cluster ops, security, transforms, and UI), runnable as `cargo test -p spacestorage-conformance --features <profile>`.
- **FR-OS-1803**: A differential harness MUST compare results, ordering, and scores against a reference OpenSearch endpoint when one is configured, MUST report per-case deltas against the declared tolerances, and MUST record `unverified` (not `pass`) when no endpoint is configured.
- **FR-OS-1804**: Property-based tests MUST cover round-trips and invariants: mapping→document→`_source`, analysis→positions/offsets, query AST→JSON→AST, aggregation bucket partition (buckets disjoint and covering), pagination disjointness, and score monotonicity for the k-NN projection.
- **FR-OS-1805**: Restart and crash tests MUST cover the recovery matrix of FR-OS-1711, including `SIGKILL` immediately after an acknowledged bulk and during a merge.
- **FR-OS-1806**: Concurrency tests MUST cover concurrent index/delete/search on the same document, concurrent rollover with writes, concurrent lifecycle steps, and concurrent transform runs, asserting no torn state and no duplicate acknowledgement.
- **FR-OS-1807**: Large-scale tests MUST be runnable (not necessarily in every CI run) with a declared envelope and MUST produce a benchmark artifact rather than a pass/fail only.
- **FR-OS-1808**: Existing tests MUST NOT be weakened to accommodate this feature: no deletion, no `#[ignore]` on a previously passing case, no tolerance widening, no assertion removal. A test change that lowers coverage MUST be justified in the plan's Complexity Tracking.
- **FR-OS-1809**: Mandatory conformance cases MUST NOT be mock-only; each `Implemented` row's evidence MUST execute against a live server and, where relevant, a live multi-node cluster.
- **FR-OS-1810**: The capability matrix generator MUST run in CI, MUST fail on a diff against the committed artifact, and MUST fail when a row's evidence cannot be resolved.
- **FR-OS-1811**: Every `Unsupported`, `Partial`, and `NotApplicable` row MUST have a probe test that asserts the named refusal or documented no-op; a probe that receives a success is a conformance failure.
- **FR-OS-1812**: Protocol-surface tests MUST use unmodified official clients (not a hand-written HTTP shim) for at least the documented operation set per client, and MUST assert client-visible behaviour (retries, error decoding, `HEAD`, compression).
- **FR-OS-1813**: A claim-vs-implementation audit MUST run as a gate: a descriptor, `_field_caps` entry, capability row, or `_plugins` listing that advertises something not implemented MUST fail.
- **FR-OS-1814**: The UI suite MUST include a no-mock rule: an e2e case that renders a page against a live node MUST fail if any request is intercepted or any fixture data is injected.
- **FR-OS-1815**: Cross-feature regression MUST be part of the gate: `017` Redis dialect, `019` S3, `020` vector, `021` time series (including Prometheus), and first-binary profiles MUST continue to pass in the same run.

### Functional Requirements — external dependencies and documented boundaries (`FR-OS-19xx`)

- **FR-OS-1901**: Every external dependency named in this spec MUST be a capability-matrix row with a status, a named refusal probe, and the native integration seam a real deployment would use; a boundary MUST NOT exist only as prose.
- **FR-OS-1902**: ML model serving, model training, and embedding generation MUST be refused naming the capability; a client-supplied vector is the only way a vector reaches the engine (FR-OS-812).
- **FR-OS-1903**: GeoIP enrichment MUST require an operator-provided database; with none configured, the `geoip` processor MUST be refused naming the missing data source, and no bundled, downloaded, or synthesized geo data MUST be used.
- **FR-OS-1904**: The `enrich` processor MUST require a configured enrich index maintained by the native enrich path; without one it MUST be refused naming the missing index, and no ad-hoc lookup MUST be substituted.
- **FR-OS-1905**: JVM plugin packaging, plugin ZIP installation, and plugin classloading MUST be refused naming the packaging model; the native subsystems that replace plugin features MUST be listed by `_plugins` under their documented names.
- **FR-OS-1906**: Lucene index import/export MUST be refused naming the on-disk format; migration from a foreign index is served by `_reindex` from a reachable source, not by reading foreign segment files.
- **FR-OS-1907**: Federation and replication to a foreign OpenSearch cluster MUST be refused naming the unsupported federation, while a SpaceStorage peer over `internode` MUST work (FR-OS-1505, FR-OS-1506); a partially applied replication MUST NOT be left in place.
- **FR-OS-1908**: Dashboards-class saved objects and plugin-private APIs that are not mapped onto native metadata MUST be refused naming the format or the plugin surface.
- **FR-OS-1909**: The bounded native script language MUST be documented (constructs, contexts, limits, error forms), MUST reject unknown constructs at parse time naming them, MUST execute with a bounded step/time budget, and MUST NOT expose reflection, filesystem, network, or process access.
- **FR-OS-1910**: Any boundary that depends on external data or an external endpoint (remote `_reindex` source, geoip database, enrich index, snapshot repository backend that is not natively available) MUST fail with a documented error naming the missing dependency and how to configure it, and MUST NOT silently degrade to a different data source.
- **FR-OS-1911**: A boundary refusal MUST use the documented error envelope with a machine-readable type and the capability name; returning an empty success body, `acknowledged: true`, or a fabricated object for a boundary is a conformance failure.
- **FR-OS-1912**: Boundary documentation MUST state, per row, what is not provided, why (structural reason or product decision), what the native seam is, and what a caller should do instead.

### Definition of Implemented *(binding)*

A capability is **implemented** only when all of the following hold; anything less is `Partial`, `Unsupported`, or `NotApplicable`:

1. The documented request and response contract is honoured for the documented inputs, including error cases, and the behaviour is exercised by a **named passing test** in the conformance suite.
2. The capability row in `specs/023-opensearch/artifacts/capability-matrix.json` cites that test, and the generator resolves it.
3. Where the capability is score-, ranking-, or aggregation-approximate, the differential or exact-ground-truth evidence exists and is within the declared tolerance.
4. Durability applies: an acknowledged mutation is recovered after `SIGKILL` (FR-OS-1711).
5. Authorization applies: the capability is enforced through `tenancy`/`authz` with a denial test.
6. Observability applies: the declared `opensearch_*` series emit for the capability (FR-OS-1714, FR-OS-014).
7. No placeholder, stub response, hardcoded value, fabricated metric, or TODO remains on the code path that serves the capability.

The following are explicitly **not** implementation and MUST NOT be reported as such: a route that matches and returns `200`; a handler that returns `{"acknowledged": true}` without performing the action; a constant cluster status or node list; a metric that is declared but never incremented; a capability row edited by hand to `Implemented`; a test that asserts only the HTTP status; a UI page rendering fixture data.

### Key Entities *(include if feature involves data)*

The entities below are sufficient for the plan phase to derive the data model; the OpenSearch→native mapping is the audit's table (audit §4) and is normative via the Architecture and reuse contract above.

- **Index**: The unit of mapping, settings, aliases, and search; a metadata record in `ContainerCatalog` plus N shard engines. Holds a mapping, settings, aliases, templates provenance, and — for a time-series index — the data-stream generation it belongs to.
- **Index Metadata Record**: The durable metadata row (`settings`, `mappings`, `aliases`, `_meta`, templates applied, lifecycle policy reference, creation version) that must be restorable after restart.
- **Mapping**: The field tree (field name → type + parameters), multi-fields, dynamic templates, runtime fields, and mapping limits; the contract between documents and the index structures.
- **Field Type**: A registered datatype item (text, keyword, numeric, date/date_nanos, boolean, ip, binary, geo, object/nested/join, rank, completion, token_count, percolator, flat_object, alias, knn_vector, derived) with its parameters, capabilities (searchable/aggregatable/sortable), and doc-value/stored representation.
- **Document**: An identified JSON `_source` plus derived indexed values, a `_version`, `_seq_no`, `_primary_term`, optional `_routing`, and an optional k-NN vector attachment on the same id.
- **Segment**: An immutable `SSB1`-framed unit holding a term dictionary, postings (doc ids, frequencies, positions), norms, doc values, stored fields, and a live bitmap, with a versioned footer and sparse index.
- **Segment Set / Searcher Generation**: The immutable, atomically published view of segments that a search executes against; refresh publishes a new generation, merge replaces inputs, and a live search keeps its generation.
- **Shard**: One engine instance holding a segment set and translog; the unit of `_seq_no` allocation, recovery, and placement.
- **Replica / Placement Assignment**: The `placement` decision binding a shard copy to a node, with the label anti-affinity rules and quorum domain that govern it.
- **Translog (WAL) Record**: A durable `storage::wal` record (`Put`, `Delete`, `Commit`) carrying the document mutation and its sequence, replayed on recovery.
- **Analyzer / Analysis Chain**: A named char-filter → tokenizer → token-filter chain (or a normalizer for keyword fields), with its parameters, synonym sets, and versioned output contract.
- **Query AST**: The typed query/composition tree (leaf queries, bool, nested, geo, script, k-NN, function score) that every language (DSL, SQL, PPL, search template) lowers into; the single execution input.
- **Scorer / Collector**: The BM25/boolean/constant/function scoring pipeline and the top-k, aggregation, sort, collapse, and highlight collectors that consume scores and doc values.
- **Aggregation**: A bucket, metric, or pipeline computation over doc values with its scope (query, filter, nested), ordering, and declared tolerance for approximate kinds.
- **Alias**: A stable name addressing one or more indices, with optional `filter`, `routing`, and `is_write_index`; the unit of atomic repointing.
- **Index Template / Component Template**: A reusable settings/mappings/aliases fragment and the priority-ordered composition that produces an index's effective configuration, including the `data_stream` declaration.
- **Data Stream**: A write-once logical stream over generation-numbered hidden backing indices with one write index, a rollover policy, and (for TSDS) dimension/metric metadata.
- **Lifecycle Policy (ILM/ISM)**: A declared set of states/actions (rollover, read-only, force-merge, shrink, snapshot, delete) with `min_age` transitions, attached to indices/data streams and executed by a durable single-owner state machine.
- **Ingest Pipeline**: An ordered processor list with conditionals and failure handling, applied to documents before indexing, with a simulate contract identical to real execution.
- **Search Pipeline**: An ordered response/query processor list (filter, rename, script, oversample, collapse, normalization) applied to a search request/response.
- **Stored Script**: A named, versioned script (`lang`, source, params, `_meta`) resolvable by id from query, ingest, update, and transform contexts.
- **Snapshot / Repository**: A repository definition (metadata) plus a consistent point-in-time capture of index segments and metadata, restorable with renames and partial selection.
- **Task**: A cancellable unit of cluster or search work with an id, type, start time, and progress, exposed through `_tasks`.
- **Capability Row**: The matrix record (`feature_id`, domain, status, evidence, probe, limitations, rationale) that is the authoritative statement of what works.
- **UI View Model**: The server-rendered read model for a console page (overview, node, index, shard, lifecycle, workbench result), always derived from a live endpoint response.
- **Saved Search / Visualization / Dashboard**: Native metadata records describing a Discover query, a visualization definition, and a dashboard layout; not a foreign saved-objects format.

## Success Criteria *(mandatory)*

### Measurable Outcomes

- **SC-001**: **100%** of `Implemented` rows in the capability matrix have a resolving, passing evidence test in the active profile; **0** unresolved or hand-edited rows.
- **SC-002**: **100%** of `Unsupported`, `Partial`, and `NotApplicable` rows have a probe test that observes the named refusal or documented no-op; **0** probes that receive a success.
- **SC-003**: An unmodified official OpenSearch client completes the documented smoke set (info, index create, index/get/delete, bulk, search, aggregation, `_cat`, scroll) with **0** client-side changes, and **100%** of protocol-surface cases pass.
- **SC-004**: **100%** of acknowledged document writes survive `SIGKILL` and restart with `_seq_no`/`_version` intact; **0** lost acknowledged writes.
- **SC-005**: **100%** of search, sorting, pagination, and k-NN ordering cases match the computed ground truth (and the reference endpoint when configured) within the declared tolerance; **0** out-of-tolerance ranking deltas on the gated set.
- **SC-006**: **100%** of exact aggregations match the computed ground truth exactly, and **100%** of approximate aggregations stay inside the declared tolerance; **0** wrong `doc_count` cases.
- **SC-007**: **100%** of mapping/analysis cases match the documented token streams and mapping round-trips; **0** silently coerced or silently truncated values on `date_nanos`.
- **SC-008**: **100%** of errors use the documented envelope with `root_cause` and the correct reason phrase; **0** generic `Error` status lines and **0** success responses for refused features.
- **SC-009**: **100%** of API responses are shaped per the documented band, verified by official clients and by schema assertions; **0** responses that require a client workaround.
- **SC-010**: **100%** of `opensearch_*` series declared by this feature emit with the `008` label set during their workload; **0** declared-but-silent series.
- **SC-011**: **100%** of declared performance targets (FR-OS-1701–1706) are met on the reference profile with a committed benchmark artifact; **0** claims without an artifact.
- **SC-012**: **0** per-request full-segment decodes and **0** OOM kills under the hostile-aggregation and overload suites; **100%** of circuit-breaker cases refuse with a named error.
- **SC-013**: **100%** of UI pages render data that equals the corresponding live API response; **0** mocked or hardcoded values in e2e; **100%** of primary flows pass keyboard and screen-reader checks and **0** critical accessibility violations.
- **SC-014**: **0** regressions in `017`, `019`, `020`, `021` (including Prometheus), or any first-binary profile.
- **SC-015**: **100%** of lifecycle steps, transform checkpoints, and snapshot operations are idempotent across restart; **0** duplicate lifecycle actions and **0** duplicate transform destinations.
- **SC-016**: **100%** of authorization denials return `403` with the missing privilege named, and **0** routes bypass authorization.
- **SC-017**: **100%** of boundary routes (ML, geoip, plugin packaging, foreign CCS/CCR, Lucene import, full Painless) refuse with the named capability; **0** fabricated successes.

## Out of Scope and Documented Boundaries

Each boundary below is **not** a missing endpoint: it is a documented product decision with a named native integration seam, a capability row, and a probe test. A boundary MUST NOT be implemented as a fake.

| Boundary | Status in the matrix | Named native seam | Rule |
| --- | --- | --- | --- |
| JVM plugin binary compatibility (plugin ZIP loading, security manager, `plugin-descriptor.properties`) | `NotApplicable` | Native subsystem registration (`_plugins` lists native subsystems) | A plugin install request is refused naming the packaging model; no classloader is emulated. |
| Lucene index format import/export | `Unsupported` | Reindex through `_reindex` from a source endpoint or file-based bulk | An imported Lucene directory is refused naming the format; segments are `SSB1` only. |
| Real remote OpenSearch cluster federation (CCS/CCR to a foreign cluster) | `Unsupported` | SpaceStorage peer via `internode` (`cluster:index` resolves to a peer) | A configured foreign remote produces the boundary error; no peer protocol emulation and no partial replication. |
| External ML model hosting / `_train_model` / neural search embeddings | `Unsupported` | Client-supplied vectors via `knn_vector`; an external inference endpoint is the integrator's responsibility | No model is trained or served; a model-dependent query is refused naming the capability. |
| GeoIP database distribution and updates | `Partial` | Operator-provided MaxMind-format database on disk, used by the `geoip` processor when present | With no database configured, the processor is refused naming the missing data source; no bundled or synthesized geo data. |
| Enrich processor with an external enrich index | `Partial` | A native enrich index maintained by a native policy/execute route | Without a configured enrich index, the processor is refused naming it. |
| Full Painless language (arbitrary classes, reflection, whitelists, plugin-defined functions) | `Partial` | Bounded native script expression language (FR-OS-1909) | Unsupported constructs are refused at parse time naming the construct; no silent interpretation. |
| OpenSearch Dashboards saved-objects index format (`.kibana*`) and Dashboards plugin API | `Unsupported` | Native saved-search/visualization/dashboard metadata + `admin-ui` endpoints | Importing a foreign saved-objects export is refused naming the format. |
| Alerting, anomaly detection, notifications, asynchronous search plugins | `Unsupported` | `observability` alert rules + `opensearch_*` series; native job scheduling | Routes refuse naming the capability; no fabricated alert state. |
| SQL joins, window functions, and the full SQL surface | `Partial` | Shared query AST (`005`); `_plugins/_sql` subset | Unsupported constructs refused by name with position; no rewrite to a different query. |
| Multi-process `spacestoraged` orchestration and non-Rust dependencies | `NotApplicable` | Constitution Principles I–III | Forbidden by the constitution; a proposal to add a non-Rust dependency is out of scope for this feature. |
| Invoicing/billing export, storage-quota product surface | `NotApplicable` | Owned by `007`/product billing | Not a search-subsystem surface; quota enforcement is consumed, not defined. |

Additional out-of-scope statements:

- A **parallel search engine or document store** is forbidden (constitution IV, Architectural Contracts); every storage need maps onto `codec`/`storage` or is justified in Complexity Tracking.
- A **second identity store, role store, or frontend stack** is forbidden.
- Redefining quorum, placement, replication, durability, or observability semantics owned by `004`/`008`/`012`/`013` is out of scope; this feature consumes them.
- Byte-for-byte reproduction of another product's internal segment format, snapshot layout, or JVM behaviour is out of scope; compatibility is at the documented REST/API and client-behaviour level.

## Assumptions

- **Complete-product scope.** The subsystem is not in the first binary (`016`); first-binary PostgreSQL/Redis obligations, `017`, `019`, `020`, and `021` are unchanged and must stay green.
- **One handler.** `handler-elasticsearch` is the OpenSearch-compatible handler; the crate name stays as-is for this feature, and OpenSearch-only routes live inside it.
- **`003` owns the inventory.** `document_index`, `search_index`, field datatypes, analyzers, query kinds, and aggregation kinds are registered through the `003` extension path; no parallel hierarchy is introduced.
- **`codec` and `storage` own the bytes.** Segment framing, compression, encryption, WAL framing, group commit, and fsync scheduling are not re-implemented. The search layer owns segment *layout* (term dict, postings, norms, doc values, stored fields, live bitmap), not the block/record format.
- **`placement`/`internode`/`controlplane` own distribution.** Shard allocation, replicas, quorum, and HLC ordering are consumed, not redefined; `_seq_no`/`_primary_term` are the search-facing projection of durable per-shard sequence and control-plane term.
- **`020` and `021` own their engines.** k-NN and time series are projections with adapters; engine internals and their tests are not modified, except for named additive changes (nanosecond timestamps, block-pruning wiring, filtered-ANN push-down) each carrying its own gate.
- **The reported version is a declared compatibility band.** `version.distribution` is `opensearch`; `version.number` defaults to `3.0.0` and is configurable; the documented surface is pinned to that band's documentation tree, with 2.x-only request forms accepted where they are unambiguous.
- **The compatibility header is a shim.** Emitting the client-compatibility header set (including `X-elastic-product`) is required for official clients and is documented as a shim, not as a claim of implementing Elasticsearch.
- **Painless is bounded.** The "Painless" name in the documented API is served by a bounded native script language; the language surface is published and unknown constructs are refused.
- **Aggregations are exact unless declared approximate.** `cardinality` and `percentiles` are approximate with declared tolerances; every other aggregation in the `Implemented` set is exact, including `doc_count`.
- **k-NN score projection is ours to define.** The engine is metric-native; the OpenSearch adapter maps to a larger-better `[0,1]` score with a documented formula (FR-OS-807). This is a product decision, validated by monotonicity and differential tests, not a claim of bit-identical Lucene scores.
- **Durability follows `013`.** An acknowledgement that counts for write quorum waits for the durability contract; weaker modes are documented and observable.
- **Observability follows `008`.** Metric names, labels, and the Four Golden Signals follow the observability feature; this feature guarantees `opensearch_*` and `opensearch_ui_*` series exist with the required labels.
- **Metadata is control-plane state.** Index/lifecycle/pipeline/security metadata is durable through `ContainerCatalog` hooks and the Raft control plane; a node-local cache is never the source of truth.
- **The UI is not a second client library.** It uses the documented REST surface and the `/v1/ui/*` read models; it does not reach into engine internals and does not compute metrics client-side.
- **Capacity numbers are not fixed here.** Field/shard/document limits stay owned by `015`/`007` and are enforced as named rejections; this feature states the mechanisms, not the business numbers, except where a documented API requires a default that is then configurable.
- **Differential evidence is conditional.** Without a configured reference endpoint, the affected rows cannot be `Implemented` on differential grounds; they may still be `Implemented` on exact-ground-truth evidence where the test computes truth independently.
- **Segment format evolution is versioned and refusing.** An unknown segment version is refused with a named error and a documented recovery path; silent reinterpretation is forbidden.
- **`date_nanos` is additive.** The millisecond path stays byte-identical for `021` and Prometheus; nanosecond support is a new representation, not a migration of existing data.

## Dependencies

- Multiparadigm type system, catalogs, descriptors, canonical representation, extension path (`specs/003-type-system`).
- Protocol drivers, dialect mappings, `TypeOp` emission, expandable handler inventory, one-protocol-per-port (`specs/002-protocol-drivers`).
- Query execution planner/executor, capability dispatch, timeout/quorum on every query, shared execution stack (`specs/005-query-execution`).
- Distribution/placement, shard allocation, replication, anti-affinity, quorum (`specs/004-distribution-placement`).
- Control plane, membership, Raft metadata, leadership (`specs/006-control-plane`, `specs/011-identity-membership`).
- Internode fabric, clocks (HLC), quorum domain, ordering (`specs/012-internode-and-time`).
- Durability, WAL, fsync-on-blocking-pool, recovery, tombstones, snapshots/checkpoints, compaction (`specs/013-durability-and-recovery`).
- Tenancy, quota, authz, roles, API keys, audit (`specs/007-tenancy-security`, `specs/014-authz-keys`).
- Observability metric catalog, labels, Four Golden Signals (`specs/008-observability`).
- Migration and transforms for reindex-on-mapping-change, dimension change, and layout change (`specs/010-migration-transforms`).
- Compatibility ceiling and limits (`specs/015-compatibility-and-limits`).
- MVP sequencing (`specs/016-mvp-and-nongoals`) — the subsystem is not in the first binary.
- Redis dialect coverage (`specs/017-redis-dialect-coverage`) — MUST NOT regress.
- Admin UI shell, design tokens, `/v1/ui/*` read models (`specs/009-admin-ui-ingest`, `specs/018-admin-ui-modernization`).
- S3 protocol (`specs/019-s3-protocol`) — MUST NOT regress; S3 may be a snapshot repository backend through the native backup path.
- Vector engine (`specs/020-vector-engine`) — reused, MUST NOT regress.
- Time-series engine (`specs/021-timeseries-engine`) — reused, MUST NOT regress, including the Prometheus handler.
- WebDAV protocol (`specs/022-webdav-protocol`) — MUST NOT regress.
- Runtime/CLI/admin surface (`specs/001-runtime-cli-api`).
- Block codec and compression/encryption (`crates/codec`), WAL and group commit (`crates/storage`), placement/internode/membership crates.

## Open Questions for the Plan Phase *(not specification clarifications)*

These are implementation-shaping decisions the plan must settle and record in `research.md`; they do not change any requirement above.

1. The exact pinned documentation version number inside the compatibility band, and the per-client minimum versions tested.
2. The segment footer schema (section table, field→section map, live bitmap placement) and the sparse-index block granularity.
3. The term-dictionary representation (FST versus sorted block + prefix index) and the postings encoding choices per field type.
4. The doc-values encoding map per field type, and which aggregations require which encoding.
5. The merge policy parameters (segment count/size tiers, deleted-document reclamation bound) and their settings names.
6. The circuit-breaker accounting units and default budgets per breaker (request, aggregation, field data, segment memory).
7. The reference hardware profile and corpus generator seed for FR-OS-1701–1706 and FR-OS-1719.
8. The native script language grammar boundary and its published construct list.
9. Which UniFFI-free crates are acceptable for t-digest/HLL (constitution I requires Rust-only dependencies).
10. The UI chart primitive choice (inline SVG versus a Rust-rendered chart) under the no-JS-framework constraint.
