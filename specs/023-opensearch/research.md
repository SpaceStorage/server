# Phase 0 Research — OpenSearch-Compatible Search Subsystem

**Feature**: `specs/023-opensearch` | **Date**: 2026-11-30 | **Plan**: [plan.md](plan.md)

This file settles the ten *Open Questions for the Plan Phase* (`spec.md` §"Open Questions for the Plan Phase") and the byte-level, wiring and test decisions the implementation cannot defer. Every decision is grounded in code that exists in this workspace; where a crate is absent, the absence is stated and the in-house alternative is named.

Format per entry: **Decision**, **Rationale (grounded)**, **Alternatives rejected**.

---

## R1 — Pinned documentation band and client minimums (OQ 1)

**Decision**: The compatibility band is **OpenSearch 3.0.x**, `version.number` default **`3.0.0`**, `version.distribution` **`opensearch`**. `version.number` is a configurable string validated against `^3\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$`; a value outside the band is refused at config load naming the declared band. The pinned documentation tree is the `3.0` branch of the OpenSearch documentation, recorded per capability row as `doc_ref`.

Client minimums exercised by FR-OS-1812:

| Client | Minimum version | Operations asserted |
|---|---|---|
| `opensearch-py` | 2.4.0 | root/info, index CRUD, index/get/delete doc, `_bulk`, `_search`, `_cat/indices`, error decoding, `HEAD`, gzip request body |
| `opensearch-js` | 2.4.0 | same set plus `_msearch` |
| `curl` + documented REST | n/a | every route in the Inc-1 contract table |

2.x-only request forms are accepted where unambiguous (`_doc` type in the path, `include_type_name`); a 2.x form that conflicts with 3.0 semantics is refused naming the band. `X-Elastic-Product: Elasticsearch` and `X-Opaque-Id` echo remain, documented as a **compatibility shim** (spec Assumption "The compatibility header is a shim").

**Rationale**: FR-OS-012 requires a declared band, not a floating "latest". 3.0.x is the band whose trailing behaviour (`_doc`-only, `rest_total_hits_as_int`, ISM-first lifecycle) matches the routes this feature owns. The band is a string in one place (`crates/search/src/compat.rs`), consumed by root info, `_plugins`, `_field_caps` and the matrix generator, so a version claim cannot drift between routes.

**Alternatives rejected**: pinning 2.11 (would force type-in-path semantics the spec marks as legacy); an unversioned "current" (violates FR-OS-012 and makes `doc_ref` unresolvable); per-route version strings (the hardcoded `8.15.0` at `crates/handler-elasticsearch/src/router.rs:75` is exactly the defect this replaces).

---

## R2 — Segment footer schema, section table, and sparse-index granularity (OQ 2)

**Decision**: A search segment is a **`SGF1` footer over a sequence of `SSB1` blocks**. No new block format: every byte of payload is framed by `spacestorage_codec::block::BlockHeader` (`MAGIC = "SSB1"`, `FORMAT_VERSION = 1`, 24-byte base header, optional 18-byte AEAD header, `crc32` over the pre-encryption payload). The search layer owns *layout*, `codec` owns framing.

Image layout:

```text
[ SSB1 block ][ SSB1 block ] ... [ SSB1 block ] [ chunk-index blocks ] [ SGF1 footer ]
```

Footer, little-endian, `SGF1` magic **first** (so a reader can also scan backwards):

```text
magic                    [4]   "SGF1"
version                  u16   = 1                       (refuse != 1)
segment_id               [16]  uuid v4
index_uuid               [16]  uuid v4
shard_id                 u32
doc_count                u32   live documents
max_doc                  u32   doc ids are 0..max_doc
created_lsn              u64
field_count              u16
field[field_count]:
    field_id             u16   1..=field_count (0 reserved)
    type_id              u8    FieldTypeId (see contracts/segment-format-v1.md)
    flags                u16   INDEXED|DOC_VALUES|STORED|NORMS|FREQS|POSITIONS|OFFSETS
    name_len             u16
    name                 [name_len] UTF-8
section_count            u16
section[section_count]:
    section_id           u16   TERMS=1 POSTINGS=2 POSITIONS=3 NORMS=4
                               DV_ORD=5 DV_NUM=6 DV_SORTED=7 STORED=8
                               LIVE=9 CHUNK_INDEX=10 FIELD_STATS=11
    field_id             u16   0xFFFF = segment-wide
    codec_id             u16   0..=3 (codec registry, frozen)
    encoding_id          u16   0..=5 (encoding registry, frozen)
    first_block_off      u64
    block_count          u32
    item_count           u64
    uncompressed_bytes   u64
chunk_index_off          u64
chunk_index_len          u32
crc32                    u32   over footer bytes before this field
footer_len               u32   whole footer, so the reader seeks to EOF-4
```

The `section[]` array *is* the field→section map: `(field_id, section_id)` is unique, `field_id = 0xFFFF` marks segment-wide sections (`LIVE`, `FIELD_STATS`). A section may appear once per field; a field with no section for a capability simply lacks it, and `_field_caps` is derived from the same flags, so advertising and layout cannot diverge (FR-OS-415, FR-OS-1813).

Sparse-index granularity (pinned, all configurable only by a segment-format version bump, not by a setting):

| Section | Block directory entry | Block payload limit |
|---|---|---|
| `POSTINGS` | first doc id → block offset | 4 096 doc ids |
| `POSITIONS` | first doc id → block offset | 4 096 docs |
| `DV_ORD` / `DV_NUM` / `DV_SORTED` | first value index (or first value for sorted) → offset | 8 192 values |
| `STORED` | first doc id → offset | 256 docs or 64 KiB, whichever first |
| `TERMS` | first term (front-coded) → offset | 128 terms or 4 KiB of term bytes |
| `NORMS` | first doc id → offset | 8 192 docs |
| `LIVE` | single block | one `roaring` bitmap |

The directory is itself stored as `CHUNK_INDEX` blocks (encoding `delta1`, codec `snappy`) and memory-mapped lazily; a lookup is a binary search over a fixed-width entry array, then one block decode. This satisfies FR-OS-1707 (no `read_to_end`, no whole-field materialization) and mirrors the `PFT1` sparse `(series_id, block_offset)` index already proven in `crates/timeseries/src/part/writer.rs`.

**Rationale**: `crates/codec/src/block.rs` already freezes the block header, the encoding ids `0..=5`, the codec ids `0..=3`, and the `crc32`-over-pre-encryption rule; reusing them means encryption, compression and checksum are inherited rather than re-derived. `PFT1` (`crates/timeseries/src/part/mod.rs:46`) proves the footer pattern — CRC, trailing `footer_len`, refuse-on-version-mismatch — works with the existing durability and mmap code. A footer *after* the blocks (rather than a header) lets a writer stream blocks without knowing sizes first, which is what a bulk-index path needs.

**Alternatives rejected**: a bespoke segment header (duplicates `SSB1` and breaks the "one block format" contract in FR-OS-003); a footer without a leading magic (cannot distinguish "old segment" from "truncated segment" when the last four bytes are garbage); per-request parsing of `_source` for aggs (violates FR-OS-1707 and the Architecture table's doc-values row).

---

## R3 — Term dictionary and postings encoding (OQ 3)

**Decision**: **Sorted term blocks + a front-coded sparse prefix index**, no FST.

- Terms are written in byte-lexicographic order. Within a `TERMS` block each term is front-coded against its predecessor (`shared_prefix_len u8 | suffix_len u8 | suffix bytes | term_ord u32 | postings_off u64 | doc_freq u32`).
- The `CHUNK_INDEX` for `TERMS` stores `(first_term_prefix[16], block_off)`; a lookup binary-searches the block directory on the first term, then scans at most 128 terms. A prefix query becomes a range scan from `prefix` to `prefix + 0xFF…`; a wildcard/regexp query enumerates the same sorted range and applies the matcher per term, bounded by `search.max_expand_terms` (default 1 024, refused with `too_many_clauses` beyond it).
- Per-term postings are `doc_id` deltas with zigzag varints (`encoding_id = DELTA1 = 2`); frequencies are varints when `FREQS` is set; positions are delta-coded per doc (`POSITIONS`, `DELTA1`), offsets are delta-coded pairs.

Postings encoding per field family:

| Field family | Term source | Postings payload | Notes |
|---|---|---|---|
| `keyword`, `constant_keyword`, `wildcard`, `ip`, `boolean`, `flat_object` | analysed value, one term | doc ids + optional freq | `index_options: docs` drops freq |
| `text`, `match_only_text` | analysed tokens | doc ids + freq + positions (+offsets) | `index_options` selects the three levels; `norms` toggles `NORMS` |
| integer family, `date`, `date_nanos`, `scaled_float`, `unsigned_long` | not term-indexed in v1 | `DV_SORTED` `(value, doc_id)` | range/term queries binary-search values then build a doc set (R17) |
| `float`, `half_float`, `double` | not term-indexed | `DV_SORTED` f64/f32 bits | NaN/±Inf refused at mapping write per FR-OS-815 analogue |
| `geo_point` | morton cell prefix (precision 1..=12) | doc ids per cell | distance queries refine from `DV_NUM` lat/lon |
| `binary`, `geo_shape`, `knn_vector` | not term-indexed | none in-segment | `binary` stored only; geo_shape stored + query-time; k-NN in `vector` (R14) |

Term ordinals are the join key between `TERMS` and `DV_ORD` (dictionary-encoded keyword doc values), so a terms aggregation and a term query share one dictionary.

**Rationale**: `fst` is not in `Cargo.lock` and adding it brings a large in-memory automaton whose serialization we would then have to version alongside `SGF1`. A sorted block + prefix directory gives the same asymptotic lookup for the operations the spec requires (exact term, prefix, range, wildcard enumeration) with code we own, and it reuses the frozen `DELTA1` encoding and `snappy` codec. The 128-term/4 KiB block is small enough that one block decode is cheap and large enough that the directory stays tiny (a 1 M-term field gets ~8 k directory entries).

**Alternatives rejected**: FST (new crate + new serialized format + versioning burden); a hash map of terms (cannot serve prefix/range, unbounded memory); per-document term lists (no doc-at-a-time pruning, violates FR-OS-1707).

---

## R4 — Doc-values encoding map (OQ 4)

**Decision**: Doc values are **columnar from day one**, one section per field, encoding chosen by type; nothing is computed by re-parsing `_source`.

| Field type | Section(s) | Encoding | Required by |
|---|---|---|---|
| `keyword`, `constant_keyword`, `wildcard`, `ip` (as term), `boolean` | `DV_ORD` + reuse `TERMS` | dictionary ordinals, `DELTA1` (or `RLE` when `cardinality/documents < 0.05`) | `terms`, `rare_terms`, `significant_terms`, `composite`, sort, collapse |
| `text` with `doc_values: true` | `DV_ORD` | `DELTA1` ordinals | `significant_text`, scripted access |
| integer family, `date`, `date_nanos`, `scaled_float`, `unsigned_long`, `boolean` (numeric form) | `DV_NUM` (doc order) + `DV_SORTED` (value order) | `PLAIN` fixed width / `DELTA1` for monotone dates | `histogram`, `range`, `date_histogram`, `auto_date_histogram`, `stats`, `extended_stats`, `percentiles`, `rate` |
| `float`, `half_float`, `double` | `DV_NUM` + `DV_SORTED` | `PLAIN` IEEE bits (`GORILLA` only for `DV_NUM` when a column is monotone-enough; writer decides per block and records `encoding_id`) | metric aggs, `boxplot`, `matrix_stats`, `weighted_avg` |
| `ip` | `DV_SORTED` 16-byte | `PLAIN` | `ip_range`, `rare_terms`, sort |
| `geo_point` | `DV_NUM` (lat, lon pairs) + morton cells | `PLAIN` f64 | `geo_distance`, `geohash_grid`, `geotile_grid`, `geo_bounds`, `geo_centroid` |
| `binary`, `geo_shape` | `STORED` only | n/a | retrieval; `geo_shape` queries read stored geometry |
| `knn_vector` | none | n/a | `vector` engine owns the graph (R14) |
| `completion`, `percolator`, `rank_feature(s)`, `derived`, `alias` | type-specific: `COMPLETION` FST-free prefix map, `PERCOLATOR` term→query-id postings, `DV_NUM` for rank features | inherits primitive encodings | per FR-OS-409/410 |

Aggregation → encoding requirement is recorded in `contracts/segment-format-v1.md` §"Aggregation dependencies" so a capability row cannot claim an aggregation whose column is absent; `_field_caps.aggregatable` is computed from the same table (FR-OS-415).

**Rationale**: The frozen `Encoding` registry already has exactly the four columnar shapes needed (`plain`, `delta1`, `gorilla`, `dictionary`, `rle`), so doc values add **no** encoding id. Keeping a doc-order column *and* a value-order column is what makes both random access (fetch, sort) and range (binary search) block-local; a single column would force a full scan for one of them (FR-OS-1707).

**Alternatives rejected**: re-parsing `_source` per aggregation (explicitly forbidden by the Architecture table); one mega doc-values blob per field (no sparse index, no block pruning); storing doc values only in value order (breaks O(1) fetch by doc id).

---

## R5 — Stored fields, norms, live bitmap, and the delete delta

**Decision**:

- **Stored fields / `_source`**: one `STORED` section, per-doc `[doc_id][len u32][msgpack-or-json bytes]`, compressed with the segment's codec (default `Zstd`), `_source` filtering applied **on read** from the stored bytes (FR-OS-313). `_source: false` at mapping time writes no entry and `GET` omits `_source` — it is never reconstructed.
- **Norms**: `NORMS` stores the exact per-doc **token count** as `u32` `DELTA1`, not a lossy byte. BM25 computes `norm = 1/sqrt(field_len)`; scores therefore differ from Lucene in the last bits but are exact and monotone, which is what FR-OS-1713 declares as tolerance.
- **Live bitmap**: `LIVE` holds the base `roaring` bitmap written at segment creation (all docs live). Deletes never rewrite a segment: a shard-level `deletes/<segment-uuid>.del` file holds a `roaring` bitmap of docs deleted since; the effective view is `base AND NOT delta`. `_forcemerge`/merge bakes the delta and drops the file. A segment with `delta.count / doc_count > 0.33` is merge-eligible (R6).

**Rationale**: Rewriting a segment to flip one bit would copy every stored field and invalidate mmaps for every live searcher; the Lucene `.liv`/`.del` split is the only shape that keeps `ArcSwap` generations cheap. Exact `u32` lengths avoid the classic 256-entry norm table, which is a lossy compression with no compatibility value here because scores are ours to define (spec Assumption "k-NN score projection is ours to define" extends to BM25 tolerance).

**Alternatives rejected**: in-place bitmap rewrite (torn file on crash, breaks immutability); lossy byte norms (borrowed Lucene encoding, no benefit); storing `_source` as a re-serialized document (loses key order and unknown fields).

---

## R6 — Merge policy parameters (OQ 5)

**Decision**: Tiered merge policy, settings under the documented `index.merge.policy.*` namespace, defaults pinned:

| Setting | Default | Meaning |
|---|---|---|
| `index.merge.policy.type` | `tiered` | only value in v1; `log_byte_size` refused naming it |
| `index.merge.policy.segments_per_tier` | `8` | merge when a tier has ≥ N segments |
| `index.merge.policy.max_merge_at_once` | `8` | cap per merge |
| `index.merge.policy.max_merged_segment` | `4gb` | never merge beyond |
| `index.merge.policy.floor_segment` | `16mb` | smallest tier |
| `index.merge.policy.expunge_deletes_allowed` | `10%` | `_forcemerge?only_expunge_deletes` eligibility |
| `index.merge.policy.deletes_pct_allowed` | `33%` | a segment above this is merge-eligible even alone |
| `index.merge.scheduler.max_thread_count` | `max(1, vcpu/2)` | bounded blocking-pool workers |

Tiers are multiplicative by 4: 16 MiB, 64 MiB, 256 MiB, 1 GiB, 4 GiB. A merge is admitted only when the projected output ≤ `max_merged_segment` and the shard's merge budget allows; otherwise it waits (no refusal, no failure). Deleted-document reclamation bound: a shard's dead fraction returns to < `deletes_pct_allowed` within `max(1h, 2 × merge backlog estimate)` under sustained write load; the bound is asserted on the `os_perf_v1` fixture, not promised as a wall-clock guarantee for an idle shard.

**Rationale**: These are the documented Lucene/OpenSearch defaults modulo `segments_per_tier`, which is lowered to 8 so the conformance fixture reaches steady state with fewer segments. Every parameter is already an index setting in the pinned band, so no new vocabulary is invented. Merge runs on the `013`/`spawn_blocking` pool and never holds a live searcher's generation (FR-OS-1715).

**Alternatives rejected**: size-tiered-only (no bound on segment count for large shards); a fixed segment count (amplifies write cost); merge-on-read (defeats FR-OS-1707).

---

## R7 — Circuit breakers, accounting units, defaults (OQ 6)

**Decision**: Breakers account **bytes of live heap attributable to the request/field**, reserved *before* allocation, using `AtomicU64` counters with a `compare_exchange` reservation loop. Unit is bytes; every reservation carries a `&'static str` label for the metrics. Defaults are percentages of `opensearch.memory.budget` (default: 70% of the process's declared `--memory-budget`, else 1 GiB floor):

| Breaker | Setting | Default | Refusal |
|---|---|---|---|
| parent | `indices.breaker.total.limit` | `70%` | `circuit_breaking_exception` |
| request | `indices.breaker.request.limit` | `60%` | `circuit_breaking_exception` |
| field data | `indices.breaker.fielddata.limit` | `40%` | `circuit_breaking_exception` |
| aggregation | `opensearch.breaker.aggregation.limit` | `50%` | `too_many_buckets_exception` if buckets, else `circuit_breaking_exception` |
| segment memory | `opensearch.breaker.segment.limit` | `20%` | search returns `503` with `Retry-After`; indexing continues |
| in-flight requests | `opensearch.breaker.in_flight.limit` | `10%` | `429` + `Retry-After` |
| accounting | `indices.breaker.accounting.limit` | `100%` | tripwire that logs and refuses |

Buckets are additionally capped by `search.max_buckets` (default `65_536`), refused with `too_many_buckets_exception` naming limit and requested count (FR-OS-710). All refusals are `429` except segment-memory `503`; every refusal carries `Retry-After` and a `reason` naming the breaker.

**Rationale**: The names `indices.breaker.*` and `search.max_buckets` are the documented band's settings, so an operator's existing config is meaningful. Accounting bytes (not object counts) is the only unit that bounds a hostile `terms` aggregation with large keys, and reservation-before-allocation is the only order that prevents the OOM FR-OS-1703 forbids.

**Alternatives rejected**: a single global breaker (one hostile request starves all); counting buckets only (keys can be 32 KiB each); RSS sampling (too slow, too late).

---

## R8 — Reference hardware profile and corpus (OQ 7)

**Decision**: `os_perf_v1`, committed as `specs/023-opensearch/artifacts/perf-profile.json`:

- **Hardware**: 8 vCPU (x86_64, AVX2), 32 GiB RAM, 500 GiB NVMe (≥ 500 k IOPS 4 KiB), Linux 6.x, `--memory-budget 24GiB`, release build `rustc 1.88`.
- **Corpus seed**: `20261130`, generator `os-corpus-gen v1` (in `crates/search/tests/support/corpus.rs`), deterministic xorshift128+.
- **Corpus**: 5 000 000 docs over 2 indices × 5 shards × 1 replica; fields `@timestamp` (date, uniform over 90 days), `message` (text, 8–40 tokens from a 20 k-word Zipf vocabulary), `level` (keyword, 8 values), `service` (keyword, 200 values), `status` (long, 12 values), `latency_ms` (double, log-normal), `host.ip` (ip), `trace_id` (keyword, UUID), `payload` (object, 3 nested leaves); 500 000 docs additionally carry `embedding` (`knn_vector`, 384-d).
- **Query shapes**: single `term` (keyword), `match` (text, 2 tokens), 3-clause `bool` (must term + should match + filter range), filtered `date_histogram` + `terms` sub-agg.
- **TSDS fixture**: 2 000 000 samples, 10 000 series, 5 s interval, 30 days.
- **Auxiliary seeds**: `os_analysis_v1 = 7` for analysis golden vectors, `os_fuzz_v1 = 11` for corpus-driven fuzz inputs.

**Rationale**: FR-OS-1701–1706, 1719 require a declared profile, seed and committed raw results; without them a number is not evidence (FR-OS-1714). 8 vCPU / 32 GiB is the smallest node the placement feature treats as a full participant, so per-vCPU numbers are meaningful and reproducible on CI-class hardware.

**Alternatives rejected**: cloud-instance SKUs (drift and cost); a random seed per run (non-reproducible); a synthetic 1 M-doc corpus (too small to expose segment/merge behaviour).

---

## R9 — Native script language grammar boundary (OQ 8)

**Decision**: A **bounded expression language**, no statements. Implemented in `crates/search/src/script/` (lexer, Pratt parser, typed AST, evaluator), compiled once per request and cached by source hash.

Published construct list (`contracts/query-ast-v1.md` §Script):

- Literals: integer, float, string (single/double quoted, `\u` escapes), `true`, `false`, `null`.
- Paths: `params.<ident>`, `doc['<field>'].value`, `_source.<path>`, `_score`, `_now` (millis).
- Operators: `+ - * / %`, `== != < <= > >=`, `&& || !`, ternary `?:`, `??`, unary `-`.
- Collections: list literal `[ … ]`, index `[i]`, `.size()`, `.contains(x)`, `.get(k, default)` on maps supplied as `params`.
- Calls (closed whitelist): math (`abs ceil floor round sqrt log exp pow min max)`), string (`substring toLowerCase toUpperCase trim split join replace length`), date (`toEpochMilli`, `dateFormat`), vector (`knn_score cosineSimilarity dotProduct l1norm l2norm`), and `doc[...]` accessors.
- Contexts: `query` (filter/score), `ingest` (field transform), `update` (`ctx._source`), `sort`, `aggregation`. Each context publishes its allowed paths; an out-of-context path is refused at parse time naming the context.

Hard limits: 1 024 AST nodes, 4 096 evaluations per document, 1 ms CPU per document, 50 ms per request; exceeding returns `script_exception` with `script_stack` naming the node and byte offset. Refused at parse time, naming the construct: `def`, `for`, `while`, `do`, `class`, `new`, `import`, `try`, method definitions, assignments to anything but `ctx._source.*` in the update context, and any call not on the whitelist.

**Rationale**: Painless-proper needs a JVM-class runtime that Constitution I forbids; a bounded expression language is enough for the documented uses (runtime fields, `script_score`, ingest `script`, `bucket_script`, search-pipeline normalization) and is fuzzable (FR-OS-1712). Parse-time refusal with a position is what FR-OS-1909 demands, and it prevents "silently ignored" script bodies.

**Alternatives rejected**: embedding a JS engine (new runtime, non-Rust); a Rhai dependency (unbounded surface, reflection-adjacent, large grammar to secure); interpreting raw JSONPath only (cannot express `bucket_script` arithmetic).

---

## R10 — HLL and t-digest without new dependencies (OQ 9)

**Decision**:

- **Cardinality**: reuse `spacestorage_types::l0::HyperLogLog` (`HLL_DEFAULT_PRECISION = 14`, `add`, `count`, `merge`, `registers`/`from_registers`, `hll_hash64`). It is already the `017` Redis-dialect sketch, already mergeable across shards, and already serializable by register vector — so `cardinality` needs **no** new crate and no second estimator. Relative error at p=14 is ≈ 0.81% (`standard_error()`), inside the documented 5% at `precision_threshold: 3000`.
- **Percentiles**: implement `search::aggs::tdigest::TDigest` in-crate — the MergingDigest variant of the k1 scale function, `compression: f64` default `100`, bounded centroids (`ceil(2 * compression)`), `merge()` for shard reduction, `quantile()`/`cdf()` with linear interpolation between centroids, deterministic tie-break by mean then weight. Serialized to the internode payload as `u32 centroid_count | (mean f64, weight f64)*` (16 bytes/centroid, ≤ 8 KiB at compression 100). No new crate.

**Rationale**: Constitution I allows only Rust-only dependencies, and `fst`-class gaps are avoided the same way. There is **no t-digest crate in `Cargo.lock`** and adding one (`tdigest`) would bring an unmaintained f64 implementation whose merge order we could not control — the merge order is exactly what makes cross-shard percentiles deterministic. HLL already exists in-tree with a stable hash, so re-implementing it would be a second estimator (forbidden by the reuse contract).

**Alternatives rejected**: `tdigest` crate (uncontrolled merge order, new dependency); a fixed-bucket histogram for percentiles (error blows up in the tails, fails FR-OS-708); exact percentiles over all values (unbounded memory, fails FR-OS-1703).

---

## R11 — UI chart primitive (OQ 10)

**Decision**: **Rust-rendered inline SVG** in `crates/admin-ui/src/charts.rs`, emitted by maud from a `ChartSpec { kind, series, axes, tokens }`. Kinds in v1: bar, line, area, pie, table, metric, gauge. Each chart emits `<svg role="img" aria-labelledby>` with a `<title>`/`<desc>`, a `<table class="sr-only">` data twin, and `data-os-chart` attributes for the keyed polling primitive. No client chart library, no canvas, no JS framework; the only JS is the existing vanilla shell (FR-OS-1601, FR-OS-1625). With JS disabled the table twin is the rendered view.

**Rationale**: FR-OS-1602 names "chart primitives" as design-system components, and FR-OS-1617/1620 require accessibility and no mocked data. Server-side SVG is the only option that keeps the chart a *server-rendered read model* (FR-OS-1615) and needs no runtime download; it also inherits the CSS tokens (`currentColor`, `--chart-*`) for light/dark without page-level colors.

**Alternatives rejected**: Chart.js/ECharts (runtime download, second design system, JS-off failure); a Rust plotting crate (`plotters` renders PNG, not accessible, new dependency); client-side SVG built by JS from JSON (fails the no-framework and no-client-computation rules).

---

## R12 — HTTP/1.1 completion, gzip, and media types

**Decision**: `handler-elasticsearch` grows a complete HTTP/1.1 server layer in `src/http/` rather than relying on a web framework (the handler is a raw `AsyncRead`/`AsyncWrite` loop today).

- **Framing**: `Content-Length` and `Transfer-Encoding: chunked` (request and response), trailers ignored, `Expect: 100-continue` answered before body read, `Connection: keep-alive|close`, HTTP/1.1 pipelining (requests processed in order, responses in order), HEAD served by running the GET path and discarding the body while keeping `Content-Length`.
- **Body size**: header limit 16 KiB, request body limit 2 MiB default (`opensearch.http.max_content_length`, configurable), refusal `413` with the documented envelope.
- **Media types**: accept `application/json`, `application/x-ndjson`, `application/vnd.opensearch+json;compatible-with=3`, `application/vnd.elasticsearch+json;compatible-with=8`; unsupported → `415` naming the accepted set; `Accept` mismatch → `406`.
- **Compression**: `Content-Encoding: gzip` and `deflate` accepted; responses gzip-compressed when `Accept-Encoding` includes gzip and the body exceeds 1 KiB; toggle `opensearch.http.compression` (default `true`). **Dependency**: add `flate2` with `default-features = false, features = ["rust_backend"]` — pure Rust via `miniz_oxide`, no `*-sys`, no C. `flate2`/`miniz_oxide` are **not** in `Cargo.lock` today; this is the only new runtime dependency of the feature and is justified in `plan.md` Technical Context + Complexity Tracking.
- **Reason phrases**: replace `status_text()`'s `_ => "Error"` (`crates/handler-elasticsearch/src/handler.rs:269`) with the full documented table (`400/401/403/404/405/406/408/409/411/413/415/429/500/501/503`), and `405` carries `Allow`.
- **Error envelope**: `{"error":{"type","reason","root_cause":[…],"stack_trace"?},"status"}` everywhere, including `401` (`security_exception`) and `413` (`content_too_long`).

**Rationale**: FR-OS-102–107 require these behaviours, and the current handler cannot express them: `HttpRequest::parse` takes `Content-Length` only, `EsReply` is a single JSON value, and `status_text` collapses every unmapped code to `"Error"`. Building the layer in-crate keeps the handler free of a framework and keeps the async runtime contract (no blocking in the parse path). `flate2` with `rust_backend` is the minimal pure-Rust way to satisfy FR-OS-104; writing DEFLATE by hand would add a large, security-sensitive surface for no product gain.

**Alternatives rejected**: `hyper`/`axum` (a second server stack inside the handler, plus tower/hyper-util); `libflate` (pure Rust but a second, less-maintained inflate); skipping request gzip (FR-OS-104 is MUST); buffering whole responses to compress (violates FR-OS-113 streaming).

---

## R13 — Type registration and the baseline-count assertion

**Decision**: `TypeCatalog::register_search_extension()` registers exactly **two** descriptors and publishes four registries:

- `search_index` — L3 StorageModel, `schema_required = true`, operations `["search", "mget", "bulk", "update_by_query", "delete_by_query"]`.
- `document_index` — L2 Abstraction, `schema_required = false`, operations `["read", "write", "delete"]`.

**Authority**: this operation split is the single authoritative source for the descriptor ops. `tasks.md` T007 and T010 cite it verbatim; per-document CRUD and `_count`/`_refresh`/`_flush` are engine and route operations and must **not** be added to either descriptor's op list (a broader op list is a spec deviation, not an implementation detail).
- Registries (not descriptors): `FieldTypeRegistry` (33 datatypes), `AnalyzerRegistry`, `QueryKindRegistry`, `AggregationKindRegistry`; exposed by `TypeCatalog::search_registry()` mirroring `vector_registry()`.

`complete_product()` gains one call, so the existing assertion at `crates/types/src/catalog.rs:887` moves from `+5` to `+7`. This is a **re-point, not a weakening**: the baseline proof (`complete_product_base()`) is untouched, and a new test `search_registration_is_additive_over_the_baseline` asserts the base name set and length are byte-identical before/after registration, plus the exact `+2` delta and the exact descriptor fields of the two new types. Per FR-OS-1808 the change is declared here and in `plan.md` Complexity Tracking.

**Rationale**: FR-OS-006 forbids a parallel hierarchy and requires the baseline to stay unchanged. Adding `inverted_index` to `L0_CREATABLE` would mutate `complete_product_base()` itself (that const feeds it), which is precisely the failure mode the baseline proof detects — so the L0 vocabulary is *not* extended. Field datatypes are registries, not `TypeDescriptor`s, because 33 descriptors would dwarf the container taxonomy and because `_field_caps` needs parameters, not type levels.

**Alternatives rejected**: registering every field datatype as a descriptor (inflates the type catalog, changes the baseline-adjacent count by ~30); adding an L0 `inverted_index` (mutates the base set); a separate `SearchCatalog` (parallel hierarchy, forbidden).

---

## R14 — Config, entrypoint, compat, and the silently-dropped protocol block

**Decision**:

- `ProtocolsDecl` gains `opensearch: OpenSearchProtocolDecl` with `#[serde(default)]`, plus an `elasticsearch` alias field resolved into the same struct. `resolve.rs`'s `protocols` block handles both names and **errors on any other unknown protocol block** (today the `_ => {}` arm at `crates/config/src/resolve.rs` drops it silently — the R4 risk in `discovery/audit.md` is live). The new behaviour is a `ConfigError` with code `UnknownProtocolBlock`, naming the block and the accepted set. A regression test asserts `protocols { opensearch { … } }` and `protocols { elasticsearch { … } }` both populate the same struct and that `protocols { nginx { … } }` is refused.
- Handler name in `EntrypointDecl.handler`: `"opensearch"` and `"elasticsearch"` both resolve to the canonical `"elasticsearch"` handler, so `HANDLER_NAMES`, `HC_REQUIRED`, `CP_ONLY_REQUIRED` and `FIRST_BINARY_FORBIDDEN` in `crates/release-profile/src/handlers.rs` are **unchanged**. The alias is a config-resolution concern, not a new handler (FR-OS-002).
- `node` wiring: `ElasticsearchPortHandler::with_search(SharedSearchEngine)` alongside the existing `.with_tenancy(...)` / `.with_vector(...)`; `SessionState.search: Option<SharedSearchEngine>` so the first binary (no search engine) refuses search routes naming the dialect rather than silently falling back.
- `compat::classify_elasticsearch` gains the new verbs **in the same increment as the route** (FR-OS-009). Inc-1 additions: `INFO`, `GET_INDEX`, `CREATE_DOC`, `MGET`, `UPDATE`, `BULK`, `COUNT`, `REFRESH`, `FLUSH`, `SEARCH_MATCH_ALL`, `SEARCH_IDS`, `SEARCH_BOOL`, `SEARCH_SORT`, `MAPPING_GET`, `MAPPING_PUT`, `CLUSTER_HEALTH`, `CAT_INDICES`, `HEAD_INDEX`, `DELETE_BY_QUERY`, `UPDATE_BY_QUERY`, `NODES_INFO`, `PLUGINS`. `SCRIPT`, `SIGNIFICANT_TERMS`, `COMPOSITE`, `DATE_HISTOGRAM` move from blanket `MustNot` to profile-gated `Must` only when the owning increment lands — until then the `MustNot` stays and the probe test asserts the refusal (the matrix row is `Unsupported`).

**Rationale**: FR-OS-009 makes config, listener and classification one atomic change; splitting them creates a route that classifies as `MustNot` or a config block that silently does nothing. The alias must not create a second handler name, because `release-profile` enumerates handler names as the product's protocol inventory.

**Alternatives rejected**: a new `handler-opensearch` crate (explicitly forbidden); leaving `_ => {}` (a configured listener that never starts, with no error); adding a new handler name for the alias (changes the release profile inventory).

---

## R15 — Shard, `_seq_no`, `_primary_term`, and translog mapping

**Decision**: A search **index** owns `number_of_shards` shard engines (default 1, max from `015`). Each shard:

- allocates `_seq_no` from a durable `u64` in the shard manifest, monotone and never reused;
- carries `_primary_term` projected from the `controlplane` term at allocation time; a shard that changes primary takes the new term and the manifest records the transition;
- appends every mutation to `storage::wal` as a `WalRecordType::Put` whose payload is a search-owned `SearchTxn` encoding (`op=Index|Delete|Update`, `doc_id`, `routing`, `version`, `seq_no`, `primary_term`, `source_len | source`, `fields_hash`); deletes use `WalRecordType::Delete` with the same envelope minus source; a refresh checkpoint is `WalRecordType::TxnMarker` with `marker = Refresh | Flush | Merge | Rollover`.
- waits for the `013` durable contract before a write ack counts toward quorum: `append_durable` / `append_durable_blocking`, `SyncMode` from the container, group commit inherited (2 ms / 1 MiB default). No search-specific fsync, no search-specific WAL.

`_seq_no`/`_primary_term` are returned on every write and on `GET`/`_doc`, accepted for `if_seq_no`/`if_primary_term` (mismatch → `409 version_conflict_engine_exception`, no mutation), and survive restart because they are read from the manifest + WAL replay, not from memory.

`?version_type=` accepts `internal` (default), `external` and `external_gte` in Increment 1: the client-supplied version is compared against the durable `version_field` in the WAL/manifest, so the comparison survives restart exactly as `_seq_no` does; a lower (`external`) or lower-or-equal (`external_gte`) version returns `409` with no mutation (FR-OS-311).

**Rationale**: FR-OS-003/312/317 and the Architecture table require the translog to *be* `storage::wal` and the sequence to be the search-facing projection of durable per-shard state. The WAL record layout is already frozen (`len|crc|fmt|type|lsn|container|stamp|payload_len|payload`), so the envelope goes in `payload` and the framing is untouched. `TxnMarker` already exists (`WalRecordType::TxnMarker = 3`), so no new record type is needed.

**Alternatives rejected**: a search-private log (forbidden by FR-OS-003); `_seq_no` from a Raft log index (couples write throughput to consensus and does not survive shard moves); in-memory sequence with periodic checkpoint (loses the acknowledged tail on `SIGKILL`).

---

## R16 — Query AST and the one-executor boundary

**Decision**: One typed `QueryAst` tree in `crates/search/src/query/ast.rs`, lowered from three front-ends (DSL JSON, SQL, PPL) and executed only by `crates/search/src/query/exec.rs` over a `SegmentReader` + `ArcSwap` searcher generation. The AST carries `QueryNode` (leaf/composite), `Sort`, `Aggregation`, `Highlight`, `Rescore`, `SearchAfter`, `Pit`, and a `SourceFilter`. Leaf nodes: `MatchAll`, `Term`, `Terms`, `Ids`, `Range`, `Exists`, `Prefix`, `Wildcard`, `Regexp`, `Fuzzy`, `Match`, `MatchPhrase`, `MatchBoolPrefix`, `MultiMatch`, `Bool`, `ConstantScore`, `DisMax`, `Boosting`, `FunctionScore`, `Script`, `Nested`, `HasChild`, `HasParent`, `ParentId`, `GeoDistance`, `GeoBoundingBox`, `GeoPolygon`, `GeoShape`, `Span*`, `Intervals`, `MoreLikeThis`, `RankFeature`, `Pinned`, `DistanceFeature`, `Wrapper`, `Percolate`, `Knn`. An unknown node or parameter is a `parsing_exception` naming the JSON pointer — no clause is ever ignored (FR-OS-618).

`_plugins/_sql/_explain`, `_plugins/_ppl/_explain` and `_plugins/_sql/_translate` return the lowered `QueryAst` rendered as the DSL body the same request would produce (FR-OS-1207), so "one executor" is mechanically checkable.

**Rationale**: FR-OS-1204/1207 require SQL, PPL and DSL to produce identical rows/hits and to be verifiable as one plan; a single AST is the only structure that makes that a type-level fact rather than a test-time hope. The AST is also the fuzz target FR-OS-1712 names.

**Alternatives rejected**: per-language executors (three semantics to keep aligned); lowering SQL to DSL *text* and re-parsing (round-trip loss, untestable `_explain`); a generic JSON walker (no validation, silently ignores unknown clauses).

---

## R17 — Numeric and date range strategy

**Decision**: Numeric/date term and range queries read `DV_SORTED`, binary-search the value bounds, and decode only the blocks covering the matching values, producing a doc-id set that is intersected with the query's other clauses. `DV_SORTED` is `(value, doc_id)` in value order, one SSB1 block per 8 192 values, with a `CHUNK_INDEX` entry per block. No BKD/points tree in v1.

**Rationale**: FR-OS-1707 forbids decoding a whole field to answer one lookup; a value-ordered column with a block directory gives `O(log n)` bound search and `O(matches/8192)` block decodes for exact results. A BKD tree is a second index structure with its own writer/reader/merge code and its own correctness surface; the sorted column is exact, simpler, and reuses the doc-values writer. Sorts on numeric fields use the same column.

**Alternatives rejected**: BKD/points tree (large new structure, no functional gain for the declared envelope); scanning `DV_NUM` in doc order (linear in shard size); term-indexing every numeric value (one term per distinct value, blows up the dictionary).

---

## R18 — Aggregation exactness and declared tolerances

**Decision**: Every aggregation in the `Implemented` set is **exact** except `cardinality` (HLL, p=14, declared relative error ≈ 0.81%, gate ≤ 5% at `precision_threshold ≥ 3000`) and `percentiles`/`percentile_ranks` (t-digest, compression 100, declared rank error ≤ 1% at the 1st/99th percentile on the fixture, ≤ 0.1% at the median). `doc_count` is always the scoped document count, never a single-field count (FR-OS-705). `terms` reports `doc_count_error_upper_bound = 0` and `sum_other_doc_count` computed from the real remainder; a distributed `terms` uses shard_size and reports the real bound, with `0` only when the coordinator saw every term.

Tolerances are declared constants in `crates/search/src/aggs/tolerance.rs` and consumed by the differential harness; widening one requires a spec amendment (FR-OS-1713).

**Rationale**: FR-OS-708 and Assumption "Aggregations are exact unless declared approximate". Pinning the two approximate families and their bounds makes the matrix honest and gives the differential harness a numeric gate instead of a vibe.

**Alternatives rejected**: sampling-based `terms` (silently wrong counts); exact `cardinality` via a hash set (unbounded memory); t-digest with an undeclared compression (tolerance drifts with payload size).

---

## R19 — Capability matrix generation and evidence resolution

**Decision**: `crates/search/src/capability/` owns the source table (Rust `const` rows, one per documented feature id, `feature_id = OS-<domain>-<n>`), and a generator binary `cargo run -p spacestorage-search --bin os-capability-matrix -- --check` emits `artifacts/capability-matrix.json` and `capability-matrix.md`. The generator:

1. rejects a duplicate `feature_id`, a `domain` outside `D1`–`D14`, a `partial` row without `limitations`, an `implemented` row with `limitations`, and a `not_applicable` row without `rationale`;
2. resolves every `evidence` entry against the conformance test registry (a generated `#[test]` name index) and fails naming the row when a test is missing or filtered out in the active profile;
3. requires a `probe` for every non-`implemented` row;
4. writes deterministically (sorted by `domain`, then `feature_id`, `\n` endings, no timestamps);
5. `--check` compares bytes and exits non-zero on a diff (FR-OS-1810).

Increment 1 delivers the schema and the generator skeleton with the Inc-1 rows only; the full inventory lands in the final increment, seeded `unsupported` at M0 per FR-OS-010.

**Rationale**: FR-OS-010/011/1810/1813 make the matrix the release artifact and forbid hand-editing. A Rust `const` source table compiled into the same crate as the tests lets `--check` resolve evidence without a second manifest, and byte-determinism makes the CI diff meaningful.

**Alternatives rejected**: YAML/JSON hand-maintained table (drifts, hand-editable); generating from doc scraping (unstable, no evidence link); a build script writing the artifact (build side effects, no `--check`).

---

## R20 — Crash-test strategy for Increment 1

**Decision**: Two layers, both from Increment 1:

1. **Always-on**: `crates/search/tests/wal_replay.rs` drives the shard engine through `index → ack → drop without flush → reopen`, asserting every acknowledged doc is present with the same `_seq_no`; and a second case truncates the last WAL record and asserts the replay stops at the last complete CRC-valid record with a named `recovered_truncated_tail` warning, never a panic. This runs in `cargo test -p spacestorage-search`.
2. **Opt-in end-to-end**: `crates/conformance/tests/os_crash.rs` spawns the real `spacestoraged` with a temp data dir and an OpenSearch entrypoint, performs an acknowledged bulk, `SIGKILL`s the child, restarts it, and asserts searchability and zero acknowledged-doc loss. It is gated by the environment variable `OS_CRASH_E2E=1` (not `#[ignore]`, so it is visible and runnable) and is part of the release gate, not the per-PR gate.

Documented limitation recorded in `contracts/persistence-v1.md` and the matrix row `OS-D3-crash`: the per-PR gate proves WAL replay at the record boundary; the `SIGKILL` matrix across **every** lifecycle stage (merge, snapshot, transform checkpoint) is completed in the durability increment, and until then those stages are `partial` with the stages already covered listed.

**Rationale**: FR-OS-1711 requires `SIGKILL` coverage; spawning the daemon from a unit test is not possible without a running node, and making it unconditional would make `cargo test` depend on process control and ports. The two-layer split gives a real always-on proof of the durable contract and an honest, runnable end-to-end proof without pretending the matrix is complete before the merge path exists.

**Alternatives rejected**: only the subprocess test (not runnable in the default gate, so the contract is effectively untested); only the unit test (does not prove the daemon path); `#[ignore]` (hidden and easy to rot, and FR-OS-1808 forbids ignoring passing cases).
