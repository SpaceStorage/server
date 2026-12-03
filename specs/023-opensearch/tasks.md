---

description: "Task list for the OpenSearch-compatible search subsystem (crates/search engine + handler-elasticsearch HTTP/1.1 surface), its 003 extension path, config/compat/node wiring, and the opensearch_* conformance gate, ordered as the plan's thirteen increments"
---

# Tasks: OpenSearch-Compatible Search Subsystem

**Input**: Design documents from `/specs/023-opensearch/`

**Prerequisites**: [plan.md](plan.md) (13 increments, pinned Increment 1 to the file level), [spec.md](spec.md) (`FR-OS-001…1912`, 11 user stories, `SC-001…SC-016`, Definition of Implemented), [research.md](research.md) (R1–R20), [data-model.md](data-model.md), [contracts/](contracts/) (`http-surface-increment1.md`, `segment-format-v1.md`, `persistence-v1.md`, `query-ast-v1.md`, `analysis-v1.md`, `capability-matrix.md`), [quickstart.md](quickstart.md)

**Task count**: 246 tasks — 238 numbered `T001–T238` plus 8 lettered insertions (`T030a`, `T030b`, `T053a`, `T053b`, `T062a`, `T063a`, `T063b`, `T112a`) that add a Phase-1 blocker without renumbering the 238 existing tasks. IDs are unique and ordered by file order; every internal `T###` cross-reference in this file was resolved against the final numbering.

**Tests**: **Requested** — the plan mandates TDD-style ordering, and `FR-OS-1802` makes the conformance suite the merge gate. Sources: spec Independent Tests (`[US1]`–`[US11]`), `FR-OS-1801…1815`, `SC-001…SC-016`, `contracts/http-surface-increment1.md` §"Named Inc-1 tests", `contracts/capability-matrix.md`. **Write the failing test before the code it guards** for every test task. Mandatory cases MUST NOT be mock-only (`FR-OS-1802`, `FR-OS-1615`, `FR-OS-1620`) — they hit a live in-process node over loopback TCP, exactly as `tests/support/ts_live.rs` and `redis_live` already do.

**Scope**: One handler (`crates/handler-elasticsearch`), one engine (`crates/search`). No `handler-opensearch`, no parallel route tree, no second block/log/storage format (`FR-OS-003`), no parallel type hierarchy (`FR-OS-006`), no second identity store (`FR-OS-005`). Complete-product only — first binary (`016`), `017` Redis, `019` S3, `020` vector, `021` time series and `handler-prometheus` MUST NOT regress.

**Sibling crates** (wire into; do not duplicate internals): `crates/codec`, `crates/storage`, `crates/types`, `crates/query`, `crates/compat`, `crates/protocol-core`, `crates/observability`, `crates/placement`, `crates/replication`, `crates/internode`, `crates/crypto`, `crates/clocks`, `crates/controlplane`, `crates/tenancy`, `crates/authz`, `crates/vector` (`020`), `crates/timeseries` (`021`), `crates/config`, `crates/node`, `crates/admin-ui`, `crates/release-profile`, `crates/conformance`.

## Format: `[ID] [P?] [Story] Description`

- **[P]**: can run in parallel **with the other `[P]` tasks of its own phase** — it writes a different file from every other `[P]` task there and has no incomplete prerequisite. A file appears under `[P]` at most once per phase; a test and the implementation it guards share a file, so they are never both `[P]` (the test is the prerequisite anyway).
- **[Story]**: `[US1]`–`[US11]` on behaviour tasks only, mapped to the spec's eleven user stories. Pure scaffolding, wiring and artifact tasks carry no story label.
- Every task names at least one `FR-OS-*` / `SC-*` item and an exact file path.
- No task is marked `[X]`. Completion is recorded only after the guarding case is green.

## Path Conventions

- Engine: `crates/search/src/`
- Handler (one surface, many routes): `crates/handler-elasticsearch/src/`
- Type inventory: `crates/types/src/`
- Config: `crates/config/src/` and `crates/config/tests/`
- Classifier: `crates/compat/src/matrix.rs`
- Entrypoint: `crates/node/src/handler/`
- Conformance: `crates/conformance/tests/` and `crates/conformance/tests/support/`
- UI: `crates/admin-ui/src/`
- Artifacts: `specs/023-opensearch/artifacts/`

## Increments → phases

One phase per plan increment, in the plan's dependency order. Phase 1 is the pinned first implementable slice and is expanded to the file level; later phases are 12–16 tasks each and resolve their files concretely.

| Inc | Phase | Content | User stories |
|-----|-------|---------|--------------|
| 1 | 1 | `crates/search` skeleton, mapping/analysis/seg/store/query/aggs/index, HTTP/1.1, core routes, registration, config/compat/node wiring, conformance + crash proof, matrix skeleton | `[US1]` (+`[US3]` versioning) |
| 2 | 2 | Mapping depth (33 datatypes), analysis depth, lexical search, BM25, `_analyze` | `[US2]` |
| 3 | 3 | Aggregations, doc values depth, breakers, `_msearch`/`_count`/`_field_caps` | `[US4]` |
| 4 | 4 | Index management depth: aliases, templates, open/close, stats, forcemerge, health | `[US1]` |
| 5 | 5 | Durability hardening, merge, full crash matrix, snapshots | `[US3]` |
| 6 | 6 | Vector projection over `020`, hybrid search, score projection | `[US5]` |
| 7 | 7 | Time-series projection over `021`, TSDS, `date_nanos` | `[US6]` |
| 8 | 8 | Data streams, ISM/ILM lifecycle, rollover | `[US6]` |
| 9 | 9 | Ingest pipelines, stored scripts, SQL/PPL | `[US7]` |
| 10 | 10 | Cluster/node/cat/task/security | `[US8]` |
| 11 | 11 | Search pipelines, transforms, federation boundaries | `[US9]` |
| 12 | 12 | Web UI: console, explorers, workbench, discover, visualizations, dashboards | `[US10]` |
| 13 | 13 | Capability matrix completion, differential, perf, fuzz, final audit | `[US11]` |

---

## Phase 1: Increment 1 — pinned scope, first implementable slice (T001–T070 + T030a/T030b, T053a/T053b, T062a, T063a/T063b)

**Goal**: a stock client can create an index with a mapping, index/get/delete documents (single and `_bulk`), refresh, flush, search with `match_all`/`term`/`terms`/`ids`/`bool`/`range`/`exists`/`match`/`match_phrase`, read `_cat/indices`, and get a computed `_cluster/health` — against a real segment/WAL engine, with `os_*` conformance and a crash proof.

**Independent test**: `cargo test -p spacestorage-search`, `cargo test -p spacestorage-conformance --features complete-product --test opensearch_core`, and `OS_CRASH_E2E=1 cargo test -p spacestorage-conformance --features complete-product --test os_crash` all green; the matrix regenerates byte-identically.

**FR subset**: `FR-OS-001…006, 009, 012, 101…110, 112, 201…203, 205, 301…312, 317, 401, 501…505, 601, 1301, 1308, 1317, 1707, 1716, 1720, 1801`.

**Type ops (R13, authoritative)**: `search_index` (L3) declares exactly `search|mget|bulk|update_by_query|delete_by_query`; `document_index` (L2) declares exactly `read|write|delete`. No Phase-1 task or test may assume a broader operation list — per-document CRUD lives in the engine/route layer, not in the descriptor ops.

**Authentication posture (Increment 1)**: Basic auth + the existing `tenancy` namespace binding path, unchanged. `demo:demo` survives only as a compatibility fixture; `FR-OS-005` removal is a **Phase-10** exit gate (T187/T194) and **no** Increment-1 capability row may claim security. Increment 1 adds no auth store and no authorization model.

### Step 1 — Workspace and crate skeleton (`plan.md` §Increment 1 step 1)

- [X] T001 Add `crates/search` to `[workspace] members` in `Cargo.toml`, create `crates/search/Cargo.toml` (`spacestorage-search`, library, edition 2024, `rust-version` 1.88) with the dependency set from plan §Technical Context, and add `flate2` to `[workspace.dependencies]` with `default-features = false, features = ["rust_backend"]` — the single new runtime dependency, pure Rust through `miniz_oxide`, no `*-sys` and no C build step (FR-OS-104; FR-OS-1701; constitution I)
- [X] T002 Implement `crates/search/src/lib.rs` — `SearchEngine` handle, `SharedSearchEngine` (`Arc`-shared), `SearchOptions` (index root, defaults, breaker budgets, version band) and the `pub mod` tree over `mapping`, `analysis`, `seg`, `store`, `query`, `aggs`, `index`, `capability`; no engine behaviour yet, every module compiles (FR-OS-001; FR-OS-006)
- [X] T003 [P] Write the failing unit tests in `crates/search/src/error.rs` (`#[cfg(test)]`) covering the Inc-1 taxonomy — `IndexNotFound`, `IndexAlreadyExists`, `MappingConflict{field, existing, requested}`, `UnknownFieldType{ty}`, `UnknownFieldParam{field, param}`, `UnknownQueryType{name}`, `UnknownAggregation{name}`, `SegmentVersionRefused{found, supported}`, `CorruptSegment{section, detail}`, `MappingParseError{pointer, detail}`, `DocumentNotFound{id}`, `VersionConflict{index, id, expected, actual}`, `ShardUnavailable{shard}`, `EngineAbsent` — each naming the offending element, none constructible as a success (FR-OS-006; FR-OS-414; FR-OS-618; FR-OS-714; FR-OS-1711)
- [X] T004 Implement `crates/search/src/error.rs` with the stable names from T003 and `impl std::error::Error`/`Display`; a refusal never formats as a success (FR-OS-006; FR-OS-112)
- [X] T005 [P] Create `crates/search/README.md` documenting the module map, the **bounded-blocking-pool invariant** (segment write, mmap open, fsync, flush, merge and snapshot all off Tokio workers; `parking_lot` guards never held across `.await`), the "`SSB1` is the only block format" rule and the "one engine, one handler" rule (FR-OS-003; FR-OS-1716; constitution II)

**Checkpoint**: `cargo build -p spacestorage-search` succeeds with empty modules; `cargo deny` still forbids `*-sys`.

### Step 2 — `types` registration (`plan.md` §Increment 1 step 2)

- [X] T006 Write the failing test `search_registration_is_additive_over_the_baseline` in `crates/types/src/catalog.rs` (`#[cfg(test)]`): snapshot every descriptor of `complete_product_base()` **and** its length before registration, then assert the snapshot is byte-for-byte unchanged after `register_search_extension()` and that `complete_product().len() == complete_product_base().len() + 7` (base + 2 vector + 3 time-series + 2 search) (FR-OS-002; FR-OS-006; `020`/`021` baseline proof)
- [X] T007 Create `crates/types/src/search_inventory.rs` — `search_descriptors()` returning `search_index` (L3 `StorageModel`, `schema_required = true`, `snapshot_capable = true`, ops exactly `search|mget|bulk|update_by_query|delete_by_query`) and `document_index` (L2 `Abstraction`, `schema_required = false`, `snapshot_capable = true`, ops exactly `read|write|delete`), both `introduced_in = ProductVersion::COMPLETE_PRODUCT` — this is verbatim the split `research.md` **R13** pins, and R13 is authoritative over any broader op list (FR-OS-002; FR-OS-006; R13)
- [X] T008 Add `TypeCatalog::register_search_extension()` and `TypeCatalog::search_registry()` in `crates/types/src/catalog.rs` — insert exactly the two descriptors through the existing `003` extension path; `L0_CREATABLE`, `L0_NOT_CREATABLE` and `creatable_count_is_16` stay untouched (FR-OS-002; FR-OS-006)
- [X] T009 Wire `register_search_extension()` into `complete_product()` **only** in `crates/types/src/catalog.rs` and change the count assertion at the former `catalog.rs:887` from `+ 5` to `+ 7`; `complete_product_base()` and `first_binary()` are not touched, so the first binary still refuses both new names (FR-OS-002; FR-OS-012)
- [X] T010 `crates/conformance/tests/os_extension_isolation.rs` — live assertion that the base catalog dump is unchanged after registration, that `complete_product().len() == complete_product_base().len() + 7`, that the two descriptors carry exactly R13's op sets, and that `first_binary()` refuses `search_index`/`document_index` as `type_too_new` (the `refuse_type_too_new` path in `crates/compat/src/upgrade.rs`, `CompatError::TypeTooNew`) (FR-OS-002; FR-OS-006; `[US1]`)

**Checkpoint**: `cargo test -p spacestorage-types` green; `os_extension_isolation` fails only on the not-yet-written wiring, then passes.

### Step 3 — `config` and entrypoint (`plan.md` §Increment 1 step 3)

- [X] T011 Write the failing test `crates/config/tests/opensearch_protocol.rs` — `protocols.opensearch` and `protocols.elasticsearch` both resolve to the same handler; `entrypoints.<name>.handler: opensearch` aliases to `elasticsearch`; an unknown `protocols.<block>` is refused with `UnknownProtocolBlock { block }` instead of being silently dropped (R14; FR-OS-009; FR-OS-010)
- [X] T012 Add `ProtocolsDecl.opensearch` and the `elasticsearch` alias in `crates/config/src/model.rs`, both deserializing into the same resolved protocol family (FR-OS-009; constitution V)
- [X] T013 Implement the resolve handling and the `UnknownProtocolBlock` error in `crates/config/src/resolve.rs` — an unrecognised protocol block names itself in the error rather than being ignored (FR-OS-009; FR-OS-010; FR-OS-1720)
- [X] T014 Add the `EntrypointDecl.handler` alias `opensearch → elasticsearch` in `crates/config/src/model.rs` and the corresponding resolve path in `crates/config/src/resolve.rs`, so both spellings start the **same** listener and no second route tree exists (FR-OS-009; FR-OS-012)

**Checkpoint**: `cargo test -p spacestorage-config` green; `opensearch_protocol` covers both aliases and the unknown-block refusal.

### Step 4 — `compat` verbs (`plan.md` §Increment 1 step 4)

- [X] T015 Write the failing unit tests in `crates/compat/src/matrix.rs` (`#[cfg(test)]`) for the Inc-1 verb set: every route added in Step 13 classifies `Must` for `DialectProfile::HandlersComplete`, `_plugins/*` Inc-1 routes classify `Must`, and a route that does not exist classifies `MustNot` — the classifier never widens by accident (FR-OS-009; R14)
- [X] T016 Extend `classify_elasticsearch` in `crates/compat/src/matrix.rs` with the Inc-1 verb set (root/HEAD, index CRUD, `_mapping`, `_doc`, `_create`, `_mget`, `_bulk`, `_search`, `_count`, `_refresh`, `_flush`, `_delete_by_query`, `_update_by_query`, `_cat`, `_cat/indices`, `_cluster/health`, `_nodes`, `_plugins`) in the **same increment** as the routes (FR-OS-009; R14)

**Checkpoint**: `cargo test -p spacestorage-compat` green; no Inc-1 route is classified `MustNot`.

### Step 5 — `mapping` module (`plan.md` §Increment 1 step 5)

- [X] T017 Write the failing unit tests in `crates/search/src/mapping/field_type.rs` (`#[cfg(test)]`) — the twelve Inc-1 types (`text`, `keyword`, `long`, `integer`, `double`, `float`, `boolean`, `date`, `ip`, `object`, `nested`, `alias`) resolve to distinct `FieldTypeId`s with the documented capabilities (`doc_values`, `norms`, `index_options`), and an unknown type name is refused as `UnknownFieldType { ty }` naming it (FR-OS-401; FR-OS-414)
- [X] T018 Implement `crates/search/src/mapping/mapper.rs` — `FieldMapper` parsing the Inc-1 parameters `index`, `doc_values`, `store`, `norms`, `ignore_above`, `null_value`, `format`, `dynamic`, with an unknown parameter refused as `UnknownFieldParam { field, param }` (FR-OS-402; FR-OS-414)
- [X] T019 Implement `crates/search/src/mapping/field_type.rs` — `FieldTypeId`, `FieldType` capabilities and `FieldTypeRegistry` populated with the twelve Inc-1 types (FR-OS-401; FR-OS-406)
- [X] T020 Implement `crates/search/src/mapping/merge.rs` — additive update validation: new fields, new multi-fields and new dynamic templates are accepted; a type change or an analyzer change is refused naming the field and the required `010` transform (FR-OS-411)
- [X] T021 Implement `crates/search/src/mapping/dynamic.rs` — `dynamic: true|false|strict` handling, automatic mapper inference for the Inc-1 JSON value kinds, and `strict` refusing an unmapped field by name (FR-OS-403; FR-OS-404)
- [X] T022 Implement `crates/search/src/mapping/object.rs` — `object`/`nested`/`alias` field graphs, dotted-path resolution, `alias` target validation and nested-document isolation on read (FR-OS-405; FR-OS-407)
- [X] T023 Implement `crates/search/src/mapping/mod.rs` — `IndexMapping` aggregate, public re-exports, and JSON round-trip golden fixtures under `crates/search/tests/fixtures/mapping/` (FR-OS-401; FR-OS-416)

**Checkpoint**: `cargo test -p spacestorage-search --lib mapping` green; `decode(encode(x)) == x` for every fixture mapping; no unknown type or parameter is silently accepted.

### Step 6 — `analysis` module (`plan.md` §Increment 1 step 6)

- [X] T024 Write the failing unit tests in `crates/search/src/analysis/token.rs` (`#[cfg(test)]`) — the `Token` model carries `term`, `position`, `start_offset`, `end_offset` and `position_increment`, and offsets are byte offsets into the original text (FR-OS-501; `contracts/analysis-v1.md` §2)
- [X] T025 Implement `crates/search/src/analysis/char_filter.rs` — `html_strip`, `mapping`, `pattern_replace`, each preserving byte-offset accounting (FR-OS-502)
- [X] T026 Implement `crates/search/src/analysis/tokenizer.rs` — `standard` (UAX #29 via `unicode-segmentation`), `whitespace`, `keyword`, `letter`, `pattern`, with golden position/offset vectors (FR-OS-503; `contracts/analysis-v1.md` §3)
- [X] T027 Implement `crates/search/src/analysis/token_filter.rs` — `lowercase`, `asciifolding` (via `unicode-normalization`), `stop`, `trim`, `length`, `truncate`, `unique`, including the documented stack-order effects (FR-OS-504)
- [X] T028 Implement `crates/search/src/analysis/registry.rs` — `AnalyzerRegistry` with the named built-in analyzers and normalizers (`standard`, `simple`, `whitespace`, `keyword`, `stop`, `english`, `lowercase` normalizer) plus custom-name validation (FR-OS-505; FR-OS-506)
- [X] T029 Implement `crates/search/src/analysis/chain.rs` — `AnalysisChain` composition (char filters → tokenizer → token filters), the determinism guarantee, and the `position_increment` rules for `stop` (FR-OS-501; FR-OS-509)
- [X] T030 Implement `crates/search/src/analysis/mod.rs` with the golden corpus test from `contracts/analysis-v1.md` §3 — the same text analysed twice yields byte-identical tokens, and every chain reports its offsets (FR-OS-501; FR-OS-511)

**Checkpoint**: analysis golden corpus green; every Inc-1 chain is deterministic and offset-accurate.

### Step 7 — Blocking-pool seam and `seg` module (`plan.md` §Increment 1 step 7)

- [X] T030a Write the failing test `crates/search/tests/off_worker.rs` — on a multi-thread runtime worker the seam observes `ExecContext::AsyncWorker`, and every seam call site (segment write, mmap open, fsync, flush, merge, snapshot) records `ExecContext::OffWorker` with a distinct thread id; a deliberately inline `std::fs` call placed on the request path is caught by name. The test is the Phase-1 proof that no blocking call runs on a Tokio worker, and T231 extends it to the whole product (FR-OS-1716; FR-OS-003; constitution II)
- [X] T030b Implement `crates/search/src/store/blocking.rs` — `run_blocking`, `ExecContext { AsyncWorker, OffWorker }`, `observe_site` and `SeamLog`, matching `crates/storage`'s `run_blocking` (`crates/storage/src/lib.rs:273`) and `crates/timeseries`'s `blocking.rs` (`offload`). Every segment write, mmap open, fsync, flush, merge and snapshot in `crates/search` enters through this one seam; no module opens a file directly before it exists (FR-OS-1716; FR-OS-003; constitution II; `contracts/persistence-v1.md` §5)
- [X] T031 Write the failing unit tests in `crates/search/src/seg/footer.rs` (`#[cfg(test)]`) — `SGF1` magic, section table (ids 1–14), type ids 1–33, `crc32fast` checksum, a footer whose version is not `1` refused as `SegmentVersionRefused { found, supported }`, a truncated footer refused as `CorruptSegment`, and a corrupted checksum refused (FR-OS-003; `contracts/segment-format-v1.md` §2/§5; FR-OS-1707)
- [X] T032 Implement `crates/search/src/seg/footer.rs` — `SGF1` constants, `Footer::encode`/`Footer::parse`, the section/type id tables and the version-respecting refusal (FR-OS-003; FR-OS-1707)
- [X] T033 Implement `crates/search/src/seg/section.rs` — `SectionWriter`/`SectionReader` over `codec`'s `BlockHeader`/`BlockFlags`/`crc32` and the fixed `encode → assemble → compress → encrypt → store` pipeline; no second block format (FR-OS-003; FR-OS-1707)
- [X] T034 Implement `crates/search/src/seg/terms.rs` — the term dictionary as front-coded 128-term / 4 KiB blocks with the sparse `CHUNK_INDEX` section, plus `max_expand_terms` (FR-OS-003; R3; FR-OS-1707)
- [X] T035 Implement `crates/search/src/seg/postings.rs` — postings with doc-id delta encoding, term frequency and positions, and the `roaring` dense-filter form (FR-OS-003; FR-OS-1721)
- [X] T036 Implement `crates/search/src/seg/docvalues.rs` — `DV_ORD` (keyword ordinals + ord dictionary), `DV_NUM` (sorted numeric), `DV_SORTED` (date/numeric range) with `decode(encode(x)) == x` for each (FR-OS-003; FR-OS-605; FR-OS-607)
- [X] T037 Implement `crates/search/src/seg/stored.rs`, `crates/search/src/seg/norms.rs` and `crates/search/src/seg/live.rs` — compressed `_source` stored fields, per-field norm lengths, and the live bitmap including the delete delta (FR-OS-003; FR-OS-313; FR-OS-317)
- [X] T038 Implement `crates/search/src/seg/mod.rs` — `SegmentWriter` and `SegmentReader` over `memmap2` (every segment write and mmap open enters through T030b's seam), section assembly in the contract's order, and unit round-trip/corrupted-input tests for every section (FR-OS-003; FR-OS-1707; FR-OS-1716)

**Checkpoint**: `cargo test -p spacestorage-search --lib seg` and `cargo test -p spacestorage-search --test off_worker` green; `decode(encode(x)) == x` for sections 1–14; version `2` is refused, never reinterpreted; no seam observation is `AsyncWorker`.

### Step 8 — `store` module (`plan.md` §Increment 1 step 8)

- [X] T039 Write the failing unit tests in `crates/search/src/store/recovery.rs` (`#[cfg(test)]`) — replay of `Put`/`Delete`/`TxnMarker` records rebuilds the same live set, a truncated tail record is discarded without losing earlier acked records, and an unknown record type is refused by name (FR-OS-317; FR-OS-1711; `contracts/persistence-v1.md` §4)
- [X] T040 Implement `crates/search/src/store/manifest.rs` — `manifest.json` with generation, `seq_no` watermark, `primary_term`, the segment set and the delete-file list, written atomically through a temp-file rename (FR-OS-317; `contracts/persistence-v1.md` §2)
- [X] T041 Implement `crates/search/src/store/shard.rs` — `IndexStore`/`ShardStore`, the `<storage.data_dir>/ns/<namespace>/<container>/search/<index-uuid>/<shard>/` layout, and the `ArcSwap<SegmentSet>` searcher generation swap on refresh (FR-OS-003; FR-OS-317; R5)
- [X] T042 Implement `crates/search/src/store/txn.rs` — `SearchTxn` and `SearchMarker` payloads over `storage::wal`'s `DriveWal`/`WalRecord`/`WalRecordType`, using `append_durable*` and `SyncMode` (FR-OS-317; FR-OS-1716)
- [X] T043 Implement `crates/search/src/store/recovery.rs` and `crates/search/src/store/flush.rs` — replay order (manifest → segments → delete deltas → WAL tail), orphan segment reaping, `refresh` generation bump, `flush` with commit point and delete-delta materialisation (FR-OS-317; FR-OS-1711)

**Checkpoint**: `cargo test -p spacestorage-search --lib store` green; a written-then-reopened shard returns the same documents.

### Step 9 — `query` module (`plan.md` §Increment 1 step 9)

- [X] T044 Write the failing unit tests in `crates/search/src/query/ast.rs` (`#[cfg(test)]`) — the Inc-1 node set (`match_all`, `term`, `terms`, `ids`, `range`, `exists`, `match`, `match_phrase`, `bool`, `constant_score`) round-trips through JSON, and an unlisted node name is refused as `UnknownQueryType { name }` (FR-OS-601; FR-OS-618; `contracts/query-ast-v1.md` §2)
- [X] T045 Implement `crates/search/src/query/parser.rs` — the DSL parser with JSON-pointer error paths (`MappingParseError`-style pointers), the Inc-1 refusal fence, and no silently ignored clause (FR-OS-618; FR-OS-601)
- [X] T046 Implement `crates/search/src/query/exec.rs` — executors for the Inc-1 nodes over `postings`/`docvalues`/`live`, with `bool` `must`/`filter`/`should`/`must_not` and `minimum_should_match` (FR-OS-601; FR-OS-604)
- [X] T047 Implement `crates/search/src/query/score.rs` — BM25 over `NORMS` with the declared integer-length tolerance, and the `explain` arithmetic breakdown (FR-OS-602; FR-OS-622; R18)
- [X] T048 Implement `crates/search/src/query/collect.rs` — top-k collection, `from`/`size`, `sort` by `_doc`, keyword and numeric/date fields with `missing` handling, and `_score` as the default order (FR-OS-603; FR-OS-604)
- [X] T049 Implement `crates/search/src/query/source.rs` — `_source` filtering (`includes`/`excludes`, `_source: false`, nested paths) applied on read, never reconstructing a document (FR-OS-313)
- [X] T050 Implement `crates/search/src/query/mod.rs` — the `search` entry returning `Hits`, `total`, `max_score`, `_shards` and `took`, with `?timeout` producing `timed_out: true` and partial results (FR-OS-111; FR-OS-601)

**Checkpoint**: `cargo test -p spacestorage-search --lib query` green; `explain` output reproduces the returned score.

### Step 10 — `aggs` module, minimal (`plan.md` §Increment 1 step 10)

- [X] T051 Write the failing unit tests in `crates/search/src/aggs/registry.rs` (`#[cfg(test)]`) — `value_count` and `terms` over `DV_ORD` return the documented envelope (`buckets`, `doc_count_error_upper_bound`, `sum_other_doc_count`), and an unknown aggregation name is refused as `UnknownAggregation { name }` (FR-OS-701; FR-OS-714)
- [X] T052 Implement `crates/search/src/aggs/mod.rs`, `crates/search/src/aggs/terms.rs` and `crates/search/src/aggs/metric.rs` — `AggregationRegistry`, `value_count`, `terms`, and the `aggregations` block of the `_search` response (FR-OS-701; FR-OS-702)

**Checkpoint**: the `_search` envelope carries a real `aggregations` block; the full set lands in Phase 3.

### Step 11 — `index` module (`plan.md` §Increment 1 step 11)

- [X] T053 Implement `crates/search/src/index/mod.rs` and `crates/search/src/index/create.rs` — create/get/delete index with settings and mapping validation, `IndexAlreadyExists`/`IndexNotFound`, and one shard per index in Increment 1: `number_of_shards > 1` is refused with `illegal_argument_exception` naming the setting, the requested value and the Increment-1 limit; `number_of_replicas > 0` is accepted and yields `yellow` until replica allocation lands (FR-OS-201; FR-OS-202; FR-OS-203; `contracts/http-surface-increment1.md` §2.1)
- [X] T053a Implement `crates/search/src/index/metadata.rs` — index metadata (`settings`, `mappings`, `aliases`) is written to `ContainerCatalog` rows through the existing durable hooks (`ContainerCatalog::set_durable_hooks`, `crates/types/src/catalog.rs:220`) on create, mapping/settings update and alias change, and on delete the row is removed; the catalog remains the source of truth and `meta.json` stays a recovery aid only. Never a search index, never `_source`-adjacent content (FR-OS-004; FR-OS-203; FR-OS-205; `contracts/persistence-v1.md` §1.1)
- [X] T053b Write the failing restart round-trip test `crates/search/tests/index_metadata_restart.rs` — create an index with settings, a mapping and an alias, drop the engine, reopen it against the same data dir and the same catalog, and assert `GET /{index}` returns byte-identical `settings`/`mappings`/`aliases`; a catalog row whose mapping generation disagrees with `meta.json` resolves in favour of the catalog and marks the shard `needs_reindex` rather than serving stale metadata (FR-OS-004; FR-OS-205; `contracts/persistence-v1.md` §1.1/§6)
- [X] T054 Implement `crates/search/src/index/document.rs` — index/get/delete/update with `_version`, `_seq_no` and `_primary_term`, optimistic concurrency via `if_seq_no`/`if_primary_term`, `version_type` internal (default), `external` and `external_gte` enforced per document with `VersionConflict` on mismatch and no mutation, and `?wait_for_active_shards` accepted and validated against the single active local shard (an unsatisfiable value is refused naming it) (FR-OS-301; FR-OS-302; FR-OS-303; FR-OS-311; FR-OS-317; constitution VIII)
- [X] T055 Implement `crates/search/src/index/bulk.rs`, `crates/search/src/index/refresh.rs`, `crates/search/src/index/flush.rs` and `crates/search/src/index/stats.rs` — NDJSON `_bulk` with per-item status/error, `refresh` and `flush` entry points, and the minimal doc/segment counters (FR-OS-306; FR-OS-310; FR-OS-219)

**Checkpoint**: `cargo test -p spacestorage-search --lib index` green; `_bulk` reports per-item errors without aborting the batch.

### Step 12 — HTTP/1.1 layer (`plan.md` §Increment 1 step 12)

- [X] T056 [P] Implement `crates/handler-elasticsearch/src/http/request.rs` — request-line and header parsing, `Content-Length` and chunked request decoding, header-size limits, and parser unit/fuzz tests (FR-OS-101; FR-OS-102; FR-OS-110)
- [X] T057 [P] Implement `crates/handler-elasticsearch/src/http/response.rs` — the status/reason-phrase table (no `status_text` fallthrough to `"Error"`), `HEAD` with headers-but-no-body, keep-alive and pipelining framing (FR-OS-102; FR-OS-105; FR-OS-1720)
- [X] T058 [P] Implement `crates/handler-elasticsearch/src/http/compression.rs` — gzip via `flate2` `rust_backend`, `Accept-Encoding` negotiation, `Content-Encoding: gzip` on responses and gzip request bodies (FR-OS-104)
- [X] T059 Implement `crates/handler-elasticsearch/src/http/errors.rs` — the `{"error":{"root_cause":[…],"type","reason"},"status"}` envelope, `X-Elastic-Product`, `X-Opaque-Id` echo, `405` with `Allow`, and `406`/`413`/`415`/`429` (FR-OS-102; FR-OS-106; FR-OS-108; FR-OS-112)
- [X] T060 Implement `crates/handler-elasticsearch/src/router.rs` and `crates/handler-elasticsearch/src/handler.rs` — prefix-tree routing, `Expect: 100-continue`, the version band, vendor media types (`application/vnd.opensearch+json`) and the keep-alive lifecycle (FR-OS-101; FR-OS-107; FR-OS-109)

**Checkpoint**: HTTP/1.1 unit tests green; a `HEAD` returns headers only and a chunked body is decoded correctly.

### Step 13 — Routes (`plan.md` §Increment 1 step 13)

- [X] T061 Implement `crates/handler-elasticsearch/src/routes/root.rs`, `crates/handler-elasticsearch/src/routes/cat.rs` and `crates/handler-elasticsearch/src/routes/cluster.rs` — `GET|HEAD /`, `_cat`, `_cat/indices`, `_cluster/health`, `_nodes` and `_plugins`. Root/info reports `version.distribution`/`version.number` from the configured band per FR-OS-012 and a cluster UUID derived from the real node/cluster identity — no hardcoded `8.15.0`, no `"demo"` UUID and no invented `lucene_version`. `_cluster/health` is computed from a real `ShardState` accessor over the single local shard: `status` is green/yellow/red from the actual shard open/assigned flags and `docs.count` from the engine, with no fabricated shard row or constant; multi-shard/multi-node health replaces it in Phase 4 (T112a) (FR-OS-012; FR-OS-101; FR-OS-1301; FR-OS-1308; FR-OS-1317; `[US1]`)
- [X] T062 Implement `crates/handler-elasticsearch/src/routes/index.rs` — index create/get/delete plus `HEAD`, `_mapping` get and put (basic), all resolving through the existing `tenancy` namespace binding path (FR-OS-201; FR-OS-205; FR-OS-401; `[US1]`)
- [X] T062a Implement the `/{index}/_mapping/field/{field}` route in `crates/handler-elasticsearch/src/routes/index.rs` — one field's effective mapping (type, parameters, multi-fields) for a single index, `404` for an unknown index and `404` naming the field for an unmapped path; registered in the same increment as its config/compat verb `MAPPING_GET` (FR-OS-401; FR-OS-414; `contracts/http-surface-increment1.md` §2; `[US1]`)
- [X] T063 Implement `crates/handler-elasticsearch/src/routes/document.rs` — document CRUD, auto-generated ids, `_update` (doc form only), `_bulk`, `_search` (Inc-1 subset), `_count`, `_refresh`, `_flush`, `_delete_by_query` and `_update_by_query` (Inc-1 query subset, no script) (FR-OS-301; FR-OS-306; FR-OS-601; `[US1]`; `[US3]`)
- [X] T063a Implement the `PUT|POST /{index}/_create/{id}` route in `crates/handler-elasticsearch/src/routes/document.rs` — create-only semantics (`409 version_conflict_engine_exception`, no mutation of the existing document), `?refresh`/`?routing`/`?wait_for_active_shards` honoured, verb `CREATE_DOC` (FR-OS-302; FR-OS-316; `contracts/http-surface-increment1.md` §2; `[US1]`)
- [X] T063b Implement the `GET|POST /_mget` and `/{index}/_mget` routes in `crates/handler-elasticsearch/src/routes/document.rs` — fetch by id list or document list, per-document `found`/`error` entries in request order, `_source` filtering and `routing`; verb `MGET` classified in the same increment (FR-OS-307; FR-OS-303; `contracts/http-surface-increment1.md` §2; `[US1]`)

**Checkpoint**: the Inc-1 route table in `contracts/http-surface-increment1.md` §2 is fully registered and every route has a handler.

### Step 14 — `node` wiring (`plan.md` §Increment 1 step 14)

- [X] T064 Add `ElasticsearchPortHandler::with_search(...)` and `SessionState.search` in `crates/node/src/handler/elasticsearch.rs`, including the `#[cfg(test)]` module already present in that file (FR-OS-012; FR-OS-1720)
- [X] T065 Wire the engine injection in `crates/node/src/handler/mod.rs` and add the first-binary refusal when no search engine is present, plus the wiring test in the same file (FR-OS-012; FR-OS-1720)

**Checkpoint**: a node started with an OpenSearch entrypoint serves the route tree; a first-binary build refuses to serve it.

### Step 15 — Conformance (`plan.md` §Increment 1 step 15)

- [X] T066 Add the `opensearch` feature and `spacestorage-search` dev-dependency to `crates/conformance/Cargo.toml` (folded into `complete-product`) and create `crates/conformance/tests/support/os_live.rs` — an in-process engine behind a loopback TCP listener plus a real HTTP client, the `ts_live.rs` pattern (FR-OS-1801; FR-OS-1802; `[US1]`)
- [X] T067 Create `crates/conformance/tests/opensearch_core.rs` with one named `os_<domain>_<capability>_<case>` test per Inc-1 route and per refusal probe in `contracts/http-surface-increment1.md` §"Named Inc-1 tests" — index CRUD, `_mapping/field/{field}`, index metadata restart, doc CRUD, `_create/{id}`, `_mget`, `version_type` conflict, `_bulk`, `_search` for every Inc-1 query (including `match_phrase` and `constant_score`), `_cat/indices`, `_cluster/health`, mapping refusal, `number_of_shards` refusal, by-query parameter refusals, unknown query/agg refusal (FR-OS-1801; FR-OS-1802; FR-OS-1813; `[US1]`; `[US3]`)
- [X] T068 Create `crates/conformance/tests/os_crash.rs` gated `OS_CRASH_E2E=1` — `SIGKILL` between acked write and refresh, between refresh and flush, and during flush, asserting every acked document is still queryable after restart **and** that its `_seq_no`, `_version` and `_primary_term` are exactly the pre-kill values (not merely monotone); `external`/`external_gte` writes remain replayable with their recorded version (FR-OS-011; FR-OS-1711; FR-OS-311; FR-OS-312; `[US3]`)

**Checkpoint**: `opensearch_core` green over live TCP; `OS_CRASH_E2E=1` passes locally.

### Step 16 — Capability matrix skeleton (`plan.md` §Increment 1 step 16)

- [X] T069 Implement `crates/search/src/capability/mod.rs` — the four-status row model from `contracts/capability-matrix.md` §2 (`implemented`/`partial`/`unsupported`/`not_applicable`) with the full row schema (`feature_id`, `domain`, `capability`, `doc_ref`, `status`, `evidence`, `probe`, `limitations`, `rationale`, `since`, `notes`), the Inc-1 row set and its `evidence` entries resolving to real `os_*` case names (FR-OS-011; FR-OS-013; `contracts/capability-matrix.md` §2)
- [X] T070 Implement `crates/search/src/bin/os-capability-matrix.rs` with `--check` and `--write`, seed `specs/023-opensearch/artifacts/capability-matrix.json` with the Inc-1 domains, every row seeded `unsupported` with a named probe, and add the `--check` byte-diff gate to the CI job described in `specs/023-opensearch/quickstart.md` (FR-OS-010; FR-OS-013; FR-OS-1813). *Note*: this repository carries no CI definition file, so the gate is recorded in `quickstart.md` §5.4 rather than added to a pipeline file; the generator emits `capability-matrix.json` and `capability-matrix.md` and exits `0/2/3/4` as the contract specifies.

**Checkpoint**: **Definition of Phase-1 done** (see §"Definition of Phase-1 done") holds; the matrix regenerates byte-identically.

---

## Phase 2: Increment 2 — Mapping depth, analysis depth, lexical search, BM25 (T071–T086)

**Goal**: all 33 field datatypes, the full parameter set, custom analyzers from index settings, the `_analyze` API, and the full lexical query family with BM25 scoring. **Independent test**: `cargo test -p spacestorage-conformance --features complete-product --test opensearch_mapping --test opensearch_analysis --test opensearch_search`. **FR subset**: `FR-OS-401…416`, `501…511`, `601…622` (lexical), `1707`. **Story**: `[US2]`.

- [X] T071 Write the failing unit tests in `crates/search/src/mapping/datatype.rs` (`#[cfg(test)]`) — all 33 datatypes resolve, each declares its `doc_values`/`index`/`sortable`/`aggregatable` capabilities, and an unknown type is refused naming it (FR-OS-401; FR-OS-406; `[US2]`)
- [X] T072 Implement `crates/search/src/mapping/datatype.rs` — the remaining datatypes (`half_float`, `scaled_float`, `unsigned_long`, `short`, `byte`, `date_nanos`, `geo_point`, `geo_shape`, `ip_range`, `completion`, `token_count`, `search_as_you_type`, `rank_feature`, `rank_features`, `flattened`, `join`, `histogram`, `wildcard`, `constant_keyword`, `dense_vector`, `knn_vector`, `percolator` as a named refusal) (FR-OS-401; FR-OS-406; FR-OS-408)
- [X] T073 Implement `crates/search/src/mapping/parameters.rs` — the full parameter set (`fields`, `copy_to`, `analyzer`, `search_analyzer`, `search_quote_analyzer`, `normalizer`, `index_options`, `term_vector`, `coerce`, `scaling_factor`, `ignore_malformed`, `time_series_dimension`, `time_series_metric`, `eager_global_ordinals`, `meta`) with unknown-parameter refusal (FR-OS-402; FR-OS-414)
- [X] T074 Extend `crates/search/src/mapping/merge.rs` for the full parameter set — additive-only acceptance, analyzer change refused with the required `010` transform, and `_meta` merged rather than replaced (FR-OS-411; FR-OS-412)
- [X] T075 Implement `crates/search/src/mapping/validate.rs` — mapping-level validation: `date` `format` lists, `ignore_above` on keyword/text only, `null_value` type compatibility, `nested` under `nested` allowed, and per-field error naming (FR-OS-404; FR-OS-413; FR-OS-415)
- [X] T076 Implement `crates/search/src/analysis/custom.rs` — custom analyzer, tokenizer, char-filter and token-filter definitions from index settings, reference validation and `position_increment_gap` (FR-OS-506; FR-OS-507; `[US2]`)
- [X] T077 Extend `crates/search/src/analysis/char_filter.rs` and `crates/search/src/analysis/token_filter.rs` — `html_strip` `escaped_tags`, `pattern_replace` capture-group rewrites, `stemmer`/`porter_stem`/`snowball`, `keyword_marker`, `nGram`, `edge_ngram`, `word_delimiter_graph`, `shingle`, `synonym_graph` (FR-OS-502; FR-OS-504; FR-OS-508)
- [X] T078 Extend `crates/search/src/analysis/registry.rs` to the thirteen named analyzers plus the `_analyze` resolution path (per-index analyzer, per-field analyzer, inline chain) (FR-OS-505; FR-OS-510)
- [X] T079 Implement `crates/handler-elasticsearch/src/routes/analyze.rs` — `_analyze` and `{index}/_analyze` returning tokens with positions and offsets, and refusing an unknown analyzer by name (FR-OS-510; FR-OS-511; `[US2]`)
- [X] T080 Extend `crates/search/src/query/ast.rs` with `multi_match`, `query_string`, `simple_query_string`, `match_bool_prefix`, `wildcard`, `regexp`, `fuzzy`, `dis_max`, `boosting`, `nested`, `has_child`/`has_parent` as named refusals (FR-OS-602; FR-OS-603; FR-OS-613)
- [X] T081 Extend `crates/search/src/query/parser.rs` — parse the new nodes, refuse `script`, `percolate`, `more_like_this`, `geo_*` outside Inc-6/10 by name, and keep JSON-pointer error paths (FR-OS-614; FR-OS-618)
- [X] T082 Extend `crates/search/src/query/exec.rs` — executors for the new lexical nodes over the term dictionary, including `minimum_should_match`, `boost`, `fuzziness` (Levenshtein automaton over the term dict) and anchored `regexp` (FR-OS-603; FR-OS-611; FR-OS-620)
- [X] T083 Extend `crates/search/src/query/score.rs` — `boost`, `tie_breaker`, `_explain` for `multi_match`/`dis_max`/`boosting`, and the documented BM25 tolerance assertion (FR-OS-607; FR-OS-610; FR-OS-622)
- [X] T084 Extend `crates/search/src/query/collect.rs` — `search_after`, `sort` on `_score`/`_doc`/date/numeric with `order`/`missing`/`mode`, `track_total_hits` and `terminate_after` (FR-OS-608; FR-OS-612)
- [X] T085 Extend `crates/handler-elasticsearch/src/routes/document.rs` and `crates/handler-elasticsearch/src/routes/search.rs` — `_update_by_query` with the full Inc-2 query set and a named script refusal, `?search_pipeline=` accepted and reported (FR-OS-619; FR-OS-318; `[US3]`)
- [X] T086 Create `crates/conformance/tests/opensearch_mapping.rs`, `crates/conformance/tests/opensearch_analysis.rs` and `crates/conformance/tests/opensearch_search.rs` — all 33 types, custom analyzers, `_analyze` offsets, property tests for analysis offsets and AST round-trip, BM25 monotonicity, and mismatch/refusal probes for unknown types/params (FR-OS-1801; FR-OS-1803; FR-OS-1804; `[US2]`)

**Checkpoint**: mapping/analysis/search modules green; the `020`/`021` suites are unchanged.

---

## Phase 3: Increment 3 — Aggregations, doc values depth, breakers, `_msearch`/`_count`/`_field_caps` (T087–T100)

**Goal**: exact bucket and metric aggregations over real doc values, pipeline aggregations, in-house t-digest/HLL for the declared approximations, breakers that trip instead of OOM, and the multi-search family. **Independent test**: `cargo test -p spacestorage-conformance --features complete-product --test opensearch_aggs`. **FR subset**: `FR-OS-701…714`, `605`, `607`, `622`, `1703`. **Story**: `[US4]`.

- [X] T087 Write the failing unit tests in `crates/search/src/aggs/bucket.rs` (`#[cfg(test)]`) — `terms` (with `size`/`shard_size`/`order`/`min_doc_count`), `date_histogram` (`fixed_interval`/`calendar_interval`/`time_zone`), `range`, `histogram`, `filter`, `filters`, `nested`, `reverse_nested`, `missing`, `composite` with `after_key` (FR-OS-702; FR-OS-703; `[US4]`)
- [X] T088 Implement `crates/search/src/aggs/bucket.rs` to pass T087, with every bucket aggregation reading `DV_ORD`/`DV_SORTED` rather than re-parsing `_source` (FR-OS-702; FR-OS-605; FR-OS-1707)
- [X] T089 Implement `crates/search/src/aggs/metric.rs` — `min`, `max`, `sum`, `avg`, `stats`, `extended_stats`, `value_count`, `cardinality` (HLL), `percentiles`, `percentile_ranks`, `geo_bounds` (Inc-6), `top_hits`, `scripted_metric` as a named refusal (FR-OS-704; FR-OS-705; FR-OS-708)
- [X] T090 Implement `crates/search/src/aggs/pipeline.rs` — `avg_bucket`, `sum_bucket`, `max_bucket`, `min_bucket`, `stats_bucket`, `derivative`, `cumulative_sum`, `moving_fn`, `bucket_script`, `bucket_selector`, with a refusal for an unexpressible `buckets_path` (FR-OS-706; FR-OS-707)
- [X] T091 Implement `crates/search/src/aggs/tdigest.rs` — the in-house bounded t-digest for `percentiles`/`percentile_ranks` with the declared tolerance, and the HLL wiring used by `cardinality` (FR-OS-708; R18; FR-OS-1703)
- [X] T092 Implement `crates/search/src/aggs/registry.rs` — the full registry, `UnknownAggregation` refusal naming the aggregation, `meta` passthrough, sub-aggregation nesting and the response envelope (FR-OS-701; FR-OS-714)
- [X] T093 Extend `crates/search/src/seg/docvalues.rs` — the sorted numeric column and global ordinals needed by `date_histogram` and `terms` at scale, with `eager_global_ordinals` honoured (FR-OS-605; FR-OS-607; FR-OS-1703)
- [X] T094 Implement `crates/search/src/breaker.rs` — field-data, request and in-flight-request breakers with configurable budgets, tripping as `429` with the breaker named rather than OOM (FR-OS-709; FR-OS-1721)
- [X] T095 Implement `crates/handler-elasticsearch/src/routes/msearch.rs` — `_msearch` NDJSON (header + body pairs), per-response `status`, and `?search_pipeline=` reported (FR-OS-710; FR-OS-619)
- [X] T096 Implement `crates/handler-elasticsearch/src/routes/count.rs` — `_count` and `{index}/_count` sharing the query parser refusal fence (FR-OS-711; FR-OS-618)
- [X] T097 Implement `crates/handler-elasticsearch/src/routes/field_caps.rs` — `_field_caps` returning per-field searchable/aggregatable and the union across the resolved indices (FR-OS-712; FR-OS-713)
- [X] T098 Extract the search route from `crates/handler-elasticsearch/src/routes/document.rs` into `crates/handler-elasticsearch/src/routes/search.rs` and complete it — `_search` with aggregations, `search_after`, `track_total_hits`, `profile` as a named refusal (FR-OS-601; FR-OS-608; FR-OS-622)
- [X] T099 Implement `crates/search/src/aggs/validate.rs` — nesting-depth limits, a refusal for a scripted aggregation or scripted metric, and a bounded bucket count so a hostile aggregation cannot allocate unboundedly (FR-OS-714; FR-OS-1721)
- [X] T100 Create `crates/conformance/tests/opensearch_aggs.rs` — exact-vs-ground-truth for every bucket/metric aggregation, t-digest/HLL tolerance, the hostile-aggregation breaker test asserting no OOM, and `_msearch`/`_count`/`_field_caps` consistency against `_search` (FR-OS-701; FR-OS-708; FR-OS-1804; `[US4]`)

**Checkpoint**: `opensearch_aggs` green; a breaker trip returns `429`, not a crash.

---

## Phase 4: Increment 4 — Index management depth, aliases, templates, health (T101–T114 + T112a)

**Goal**: aliases with atomic multi-action, templates with simulation, open/close, forcemerge, stats/segments/recovery counters, index-expression resolution and a computed tri-state health. **Independent test**: `cargo test -p spacestorage-conformance --features complete-product --test opensearch_index`. **FR subset**: `FR-OS-206…219`, `102…114`, `1301`, `1317`. **Story**: `[US1]`.

- [X] T101 Write the failing unit tests in `crates/search/src/index/settings.rs` (`#[cfg(test)]`) — static vs dynamic settings, `number_of_shards`/`number_of_replicas` validation, `refresh_interval`, `analysis` blocks, and a refusal naming an unknown setting (FR-OS-206; FR-OS-207; `[US1]`)
- [X] T102 Implement `crates/search/src/index/settings.rs` to pass T101, with settings persisted in `ContainerCatalog` rows and never as a search index (FR-OS-004; FR-OS-206)
- [X] T103 Implement `crates/search/src/index/alias.rs` — alias create/delete/get, `filter` and `routing` on an alias, and atomic `_aliases` multi-action with all-or-nothing application (FR-OS-208; FR-OS-209)
- [X] T104 Implement `crates/search/src/index/template.rs` — index templates, component templates, `priority`/`index_patterns`, `_simulate` resolving the effective settings/mappings/aliases (FR-OS-210; FR-OS-211)
- [X] T105 Implement `crates/search/src/index/open_close.rs` — close/open with read refusal while closed and reopen restoring the searcher generation (FR-OS-212; FR-OS-213)
- [X] T106 Implement `crates/search/src/index/stats.rs` — `_stats`, `_segments`, `_recovery` with real doc counts, store sizes and recovery counters (FR-OS-214; FR-OS-215)
- [X] T107 Implement `crates/search/src/index/forcemerge.rs` — `_forcemerge` with `max_num_segments` and `only_expunge_deletes`, running on the blocking pool (FR-OS-216; FR-OS-1716)
- [X] T108 Implement `crates/search/src/index/resolve.rs` — index expressions (wildcards, aliases, `_all`, `-` exclusions, `expand_wildcards`), refusing a cross-namespace expression by name (FR-OS-217; FR-OS-005; constitution IX)
- [X] T109 Implement `crates/handler-elasticsearch/src/routes/index_admin.rs` — `_aliases`, `_alias`, `_settings`, `_open`, `_close`, `_forcemerge`, `_stats`, `_segments`, `_recovery`, `_resolve/index` (FR-OS-206; FR-OS-217)
- [X] T110 Implement `crates/handler-elasticsearch/src/routes/template.rs` — `_index_template`, `_component_template`, `_index_template/_simulate` and `_simulate_index` (FR-OS-210; FR-OS-211)
- [X] T111 Implement `crates/search/src/index/health.rs` — green/yellow/red computed from real shard state (unassigned replica → yellow, unassigned primary → red) with `wait_for_status` (FR-OS-1301; FR-OS-1317)
- [X] T112 Extend `crates/handler-elasticsearch/src/routes/cluster.rs` — `_cluster/health` with `level=cluster|indices|shards`, `wait_for_status`, `timeout`, and `_cluster/state` as a named refusal until Phase 10 (FR-OS-1301; FR-OS-1317)
- [X] T112a Replace the Phase-1 single-shard health accessor (T061) with multi-shard/multi-node health: `crates/search/src/index/health.rs` reads the real shard table from `placement`/shard manifests, reports per-shard `state` and `unassigned_reason` at `level=shards`, derives `green`/`yellow`/`red` from actual assignment, and the Inc-1 unit test that forced the tri-state on one local shard is extended (not deleted) to force it across a multi-shard index and an unassigned replica (FR-OS-1301; FR-OS-1302; FR-OS-1317; `contracts/http-surface-increment1.md` §5)
- [X] T113 Extend `crates/search/src/capability/mod.rs` with the Inc-4 rows and regenerate the matrix artifact (FR-OS-011; FR-OS-013)
- [X] T114 Create `crates/conformance/tests/opensearch_index.rs` — forced green/yellow/red, alias atomicity under a mid-action failure, template simulation equality, stats/segments/recovery counters, and a closed-index read refusal (FR-OS-1801; FR-OS-1804; `[US1]`)

**Checkpoint**: `opensearch_index` green; the matrix artifact regenerates byte-identically.

---

## Phase 5: Increment 5 — Durability hardening, merge, full crash matrix, snapshots (T115–T128)

**Goal**: real merge with a reclaim bound, group-commit durability through the `013` contract, the full `SIGKILL` matrix at every lifecycle stage, and snapshot/restore. **Independent test**: `cargo test -p spacestorage-conformance --features complete-product --test opensearch_durability` plus `OS_CRASH_E2E=1`. **FR subset**: `FR-OS-1711`, `1704`, `1718`, `1311`, `1314`. **Story**: `[US3]`.

- [X] T115 Write the failing unit tests in `crates/search/src/store/merge.rs` (`#[cfg(test)]`) — the tiered merge policy selects segments, applies the delete delta, rewrites live docs only, and the reclaimed-byte bound holds on the `os_perf_v1` fixture (FR-OS-1704; FR-OS-1311; `[US3]`)
- [X] T116 Implement `crates/search/src/store/merge.rs` to pass T115, running entirely on the blocking pool with a searcher-generation swap only after the new segment set is durable (FR-OS-1704; FR-OS-1716)
- [X] T117 Extend and harden the Phase-1 blocking seam `crates/search/src/store/blocking.rs` (T030a/T030b) — bounded `max_thread_count`, per-site labelling for merge/flush/snapshot, back-pressure when the pool is saturated, and the `ExecContext::OffWorker` assertions widened to every durability entry point; this extends the seam **that already exists**, it does not introduce it (FR-OS-1716; constitution II)
- [X] T118 Extend `crates/search/src/store/txn.rs` — group commit, `append_durable` acknowledgement counting toward quorum only after the `013` durable contract, and the weaker modes reported honestly (FR-OS-317; FR-OS-1720)
- [X] T119 Extend `crates/search/src/store/recovery.rs` — the full crash-point matrix (ack, translog append, refresh, flush, merge, snapshot) with idempotent replay and no partially merged segment served (FR-OS-1711)
- [X] T120 Extend `crates/search/src/store/recovery.rs` and `crates/search/src/store/flush.rs` — translog retention and trimming after flush, and delete-delta materialisation that survives a restart (FR-OS-1711; FR-OS-1311)
- [X] T121 Implement `crates/search/src/store/snapshot.rs` — snapshot create/get/delete/restore with a consistent container artifact verified by engine read-back (FR-OS-1314; FR-OS-1718)
- [X] T122 Implement `crates/search/src/store/repository.rs` — the filesystem repository and the S3 repository through the `019` seam, with a named refusal for an unsupported repository type (FR-OS-1314; FR-OS-1909)
- [X] T123 Implement `crates/handler-elasticsearch/src/routes/snapshot.rs` — `_snapshot/{repo}`, `_snapshot/{repo}/{snap}`, `_snapshot/{repo}/_restore` (FR-OS-1314; `[US3]`)
- [X] T124 Extend `crates/conformance/tests/support/os_live.rs` with the kill/restart harness (spawn, ack, `SIGKILL`, restart, reconnect) used by the crash modules (FR-OS-1711; FR-OS-1802)
- [X] T125 Extend `crates/conformance/tests/os_crash.rs` to the full `OS_CRASH_E2E=1` matrix over every lifecycle stage including merge and snapshot (FR-OS-011; FR-OS-1711; `[US3]`)
- [X] T126 Create `crates/conformance/tests/opensearch_durability.rs` — acknowledged writes recovered, merge reclaim bound on `os_perf_v1`, snapshot restore read-back, and the documented pre-durability limitation removed (FR-OS-1704; FR-OS-1717; `[US3]`)
- [X] T127 Implement `crates/search/src/bin/os_perf_corpus.rs` — the deterministic `os_perf_v1` generator (5 M docs × 2 indices × 5 shards) consumed by T115/T126/T238 (FR-OS-1701; R8)
- [X] T128 Extend `crates/search/src/capability/mod.rs` with the Inc-5 rows and regenerate the matrix artifact (FR-OS-011; FR-OS-013)

**Checkpoint**: `opensearch_durability` green; `OS_CRASH_E2E=1` is a CI release-gate job.

---

## Phase 6: Increment 6 — Vector projection over `020`, hybrid search, score projection (T129–T140)

**Goal**: `dense_vector`/`knn_vector` mapping, k-NN search as a projection over `crates/vector`, hybrid scoring and the documented score projection, with the `020` suite unchanged. **Independent test**: `cargo test -p spacestorage-conformance --features complete-product --test opensearch_vector`. **FR subset**: `FR-OS-801…816`, `807`, `1705`. **Story**: `[US5]`.

- [X] T129 Write the failing unit tests in `crates/search/src/vector/field.rs` (`#[cfg(test)]`) — `dense_vector` and `knn_vector` mapping (`dims`, `similarity`, `index`, `method`), and a `dims` mismatch refused naming the field (FR-OS-801; FR-OS-802; `[US5]`)
- [X] T130 Implement `crates/search/src/vector/field.rs` to pass T129, storing vectors as a segment section rather than inside `_source` (FR-OS-801; FR-OS-1707)
- [X] T131 Implement `crates/search/src/vector/index.rs` — the index projection over `crates/vector` (HNSW build/query handles), never a second ANN implementation (FR-OS-803; FR-OS-1705; R14)
- [X] T132 Implement `crates/search/src/vector/query.rs` — the `knn` query node (`field`, `vector`, `k`, `filter`), `script_score` refused by name (FR-OS-804; FR-OS-805)
- [X] T133 Implement `crates/search/src/vector/filter.rs` — filtered ANN producing the exact set for a selective filter, with the pre-filter/post-filter strategy documented (FR-OS-806; FR-OS-807)
- [X] T134 Implement `crates/search/src/vector/hybrid.rs` — hybrid lexical + k-NN scoring and multi-clause k-NN with the documented combination (FR-OS-810; FR-OS-811)
- [X] T135 Implement `crates/search/src/vector/score.rs` — the score projection from distance to `_score`, asserted monotonic per similarity function (FR-OS-808; FR-OS-809)
- [X] T136 Extend `crates/search/src/query/exec.rs` and `crates/search/src/query/collect.rs` to accept `knn` leaves and merge them with lexical hits under one top-k (FR-OS-804; FR-OS-812)
- [X] T137 Extend `crates/handler-elasticsearch/src/routes/search.rs` — `knn` in the `_search` body and `_search` with a vector `sort` (FR-OS-805; FR-OS-813)
- [X] T138 Extend `crates/search/src/capability/mod.rs` with the Inc-6 rows, including `Unsupported` for an unsupported space type, and regenerate the matrix (FR-OS-011; FR-OS-816)
- [X] T139 Extend `crates/conformance/tests/support/os_live.rs` with deterministic vector fixtures and a brute-force ground-truth k-NN evaluator (FR-OS-1802; FR-OS-807)
- [X] T140 Create `crates/conformance/tests/opensearch_vector.rs` — filtered-ANN exact set, score monotonicity, hybrid arithmetic, `dims` mismatch refusal, and an assertion that the `020` suite is unchanged (FR-OS-1801; FR-OS-1804; `[US5]`)

**Checkpoint**: `opensearch_vector` green; `cargo test -p spacestorage-vector` unchanged.

---

## Phase 7: Increment 7 — Time-series projection over `021`, TSDS, `date_nanos` (T141–T152)

**Goal**: `date_nanos`, time-series dimension/metric mapping, a DSL projection over `crates/timeseries`, and millisecond-path equality with `021`, with the `021` suite unchanged. **Independent test**: `cargo test -p spacestorage-conformance --features complete-product --test opensearch_timeseries`. **FR subset**: `FR-OS-901…912`, `908`. **Story**: `[US6]`.

- [X] T141 Write the failing unit tests in `crates/search/src/timeseries/field.rs` (`#[cfg(test)]`) — `date_nanos` precision/round-trip, `time_series_dimension` and `time_series_metric` parameters, and an invalid dimension refused by name (FR-OS-901; FR-OS-902; `[US6]`)
- [X] T142 Implement `crates/search/src/timeseries/field.rs` to pass T141, with the nanosecond value carried without lossy conversion (FR-OS-901; FR-OS-908)
- [X] T143 Extend `crates/search/src/seg/docvalues.rs` with the `date_nanos` sorted column and the millisecond path kept byte-identical (FR-OS-908; FR-OS-605)
- [X] T144 Implement `crates/search/src/timeseries/projection.rs` — the projection over `crates/timeseries`, mapping an index onto a native time-series container without a second storage engine (FR-OS-903; FR-OS-905; R21)
- [X] T145 Implement `crates/search/src/timeseries/dsl.rs` — DSL `date_histogram` + metric aggregations lowered onto the native evaluation, with a refusal for an unexpressible construct (FR-OS-904; FR-OS-906)
- [X] T146 Implement `crates/search/src/timeseries/tsds.rs` — time-series data stream creation (`index.mode: time_series`), dimension/metric validation and the generated backing index (FR-OS-902; FR-OS-907)
- [X] T147 Extend `crates/handler-elasticsearch/src/routes/search.rs` — a `_search` against a TSDS index returning the documented `date_histogram` envelope (FR-OS-904; FR-OS-909)
- [X] T148 Implement `crates/search/src/timeseries/validate.rs` — the refusal taxonomy for a dimension change, a metric-type change and a non-TSDS index in TSDS mode (FR-OS-910; FR-OS-912)
- [X] T149 Extend `crates/search/src/capability/mod.rs` with the Inc-7 rows and regenerate the matrix (FR-OS-011; FR-OS-013)
- [X] T150 Extend `crates/conformance/tests/support/os_live.rs` with time-series fixtures and a DSL-vs-native ground-truth evaluator (FR-OS-1802; FR-OS-904)
- [X] T151 Create `crates/conformance/tests/opensearch_timeseries.rs` — DSL vs native equality on the fixture, millisecond path byte-identical, `date_nanos` round-trip, and an assertion that the `021` suite is unchanged (FR-OS-1801; FR-OS-1804; `[US6]`)
- [X] T152 Extend `crates/search/src/store/manifest.rs` with the TSDS generation marker so a reopen resolves the same backing index (FR-OS-907; FR-OS-1711)

**Checkpoint**: `opensearch_timeseries` green; `cargo test -p spacestorage-timeseries` unchanged.

---

## Phase 8: Increment 8 — Data streams, ISM/ILM lifecycle, rollover (T153–T164)

**Goal**: data streams with generations and a write index, rollover conditions, ISM and ILM policies with a single executor per policy via control-plane leadership, and honest hidden-index expansion. **Independent test**: `cargo test -p spacestorage-conformance --features complete-product --test opensearch_lifecycle`. **FR subset**: `FR-OS-1001…1012`, `213`, `1004`. **Story**: `[US6]`.

- [X] T153 Write the failing unit tests in `crates/search/src/lifecycle/datastream.rs` (`#[cfg(test)]`) — create/get/delete a data stream, backing-index generation increments, the write index is unique, and a write to a non-write backing index is refused (FR-OS-1001; FR-OS-1002; `[US6]`)
- [X] T154 Implement `crates/search/src/lifecycle/datastream.rs` to pass T153, persisting the data-stream definition in control-plane state (FR-OS-1001; FR-OS-1002)
- [X] T155 Implement `crates/search/src/lifecycle/rollover.rs` — `max_age`, `max_docs`, `max_size`, `max_primary_shard_size`, `max_primary_shard_docs` conditions and the `_rollover` alias/data-stream action (FR-OS-1003; FR-OS-213)
- [X] T156 Implement `crates/search/src/lifecycle/ism.rs` — ISM policy CRUD, states/transitions/actions, and `_plugins/_ism/explain` reporting the real state (FR-OS-1005; FR-OS-1006)
- [X] T157 Implement `crates/search/src/lifecycle/ilm.rs` — ILM policy CRUD and phase/action parity with ISM, refusing an action with no native implementation by name (FR-OS-1007; FR-OS-1008)
- [X] T158 Implement `crates/search/src/lifecycle/executor.rs` — a single executor per policy selected by control-plane leadership, with an idempotent step application recorded durably (FR-OS-1009; FR-OS-1011; constitution XII)
- [X] T159 Implement `crates/search/src/lifecycle/hidden.rs` — hidden-index handling and `expand_wildcards` (`open`/`closed`/`hidden`/`none`/`all`) in index resolution (FR-OS-1010; FR-OS-213)
- [X] T160 Implement `crates/handler-elasticsearch/src/routes/lifecycle.rs` — `_data_stream/*`, `_ilm/*`, `_plugins/_ism/*`, `_rollover/*` (FR-OS-1001; FR-OS-1005; FR-OS-1007)
- [X] T161 Implement `crates/search/src/lifecycle/validate.rs` — write-index and rollover-alias invariants, and a refusal for a policy action that would delete the write index (FR-OS-1012; FR-OS-1004)
- [X] T162 Extend `crates/search/src/capability/mod.rs` with the Inc-8 rows and regenerate the matrix (FR-OS-011; FR-OS-013)
- [X] T163 Extend `crates/conformance/tests/support/os_live.rs` with lifecycle fixtures and a restart-and-resume helper (FR-OS-1802; FR-OS-1009)
- [X] T164 Create `crates/conformance/tests/opensearch_lifecycle.rs` — rollover conditions, a single executor after restart, hidden-index expansion, and zero duplicate lifecycle actions across restart (FR-OS-1801; SC-015; `[US6]`)

**Checkpoint**: `opensearch_lifecycle` green; SC-015's zero-duplicate claim is evidenced.

---

## Phase 9: Increment 9 — Ingest pipelines, stored scripts, SQL/PPL (T165–T180)

**Goal**: an ingest processor set with `_simulate` equality, stored scripts with position-named refusals, and SQL/PPL lowering onto the same query AST as the DSL. **Independent test**: `cargo test -p spacestorage-conformance --features complete-product --test opensearch_ingest --test opensearch_sql`. **FR subset**: `FR-OS-1101…1110`, `1909`, `1201…1209`. **Story**: `[US7]`.

- [X] T165 Write the failing unit tests in `crates/search/src/ingest/processor.rs` (`#[cfg(test)]`) — `set`, `remove`, `rename`, `convert`, `gsub`, `date`, `date_index_name`, `grok`, `json`, `kv`, `split`, `trim`, `lowercase`, `uppercase`, `append`, `join`, `script` (refusal), with per-processor trace output (FR-OS-1101; FR-OS-1102; `[US7]`)
- [X] T166 Implement `crates/search/src/ingest/processor.rs` to pass T165, preserving the documented `on_failure` semantics (FR-OS-1101; FR-OS-1106)
- [X] T167 Implement `crates/search/src/ingest/pipeline.rs` — pipeline CRUD, `_meta`, `description`, `processors` validation and a refusal naming an unknown processor (FR-OS-1103; FR-OS-1104)
- [X] T168 Implement `crates/search/src/ingest/run.rs` — run a pipeline on index, `_bulk` and `_reindex`, with the `?pipeline=` parameter honoured (FR-OS-1105; FR-OS-1108)
- [X] T169 Implement `crates/search/src/ingest/simulate.rs` — `_simulate` with `verbose: true` producing the per-processor trace, and an equality assertion against a real ingest (FR-OS-1107; SC-004)
- [X] T170 Implement `crates/handler-elasticsearch/src/routes/ingest.rs` — `_ingest/pipeline/*` and `_ingest/pipeline/_simulate` (FR-OS-1103; FR-OS-1107)
- [X] T171 Implement `crates/search/src/script/parser.rs` — the bounded script grammar (score and aggregation contexts) with a refusal carrying the source position (FR-OS-1209; FR-OS-1909)
- [X] T172 Implement `crates/search/src/script/mod.rs` — script compilation, `params` binding, and the enforcement that no unbounded loop or IO is expressible (FR-OS-1909; FR-OS-1721)
- [X] T173 Implement `crates/handler-elasticsearch/src/routes/script.rs` — `_scripts/{id}` CRUD and `_scripts/painless/_execute` refused by name (FR-OS-1208; FR-OS-1909)
- [X] T174 Implement `crates/search/src/sql/parser.rs` — SQL `SELECT`/`WHERE`/`GROUP BY`/`ORDER BY`/`LIMIT` with a position-carrying parse error (FR-OS-1201; FR-OS-1202)
- [X] T175 Implement `crates/search/src/sql/planner.rs` — SQL → the same `QueryAst` + aggregation plan as the DSL, plus `_explain` output (FR-OS-1203; FR-OS-1205)
- [X] T176 Implement `crates/search/src/sql/ppl.rs` — the PPL `source`/`where`/`fields`/`stats`/`sort`/`head` subset lowering onto the same plan (FR-OS-1204; FR-OS-1206)
- [X] T177 Implement `crates/handler-elasticsearch/src/routes/sql.rs` — `_plugins/_sql`, `_plugins/_sql/_explain`, `_plugins/_ppl`, `_plugins/_ppl/_explain`, `_sql/close` (FR-OS-1201; FR-OS-1204)
- [X] T178 Implement `crates/search/src/sql/compat.rs` — the SQL/PPL response envelope (`schema`/`datarows`/`total`/`size`) and the celebration of an unsupported SQL construct as a named refusal (FR-OS-1207; FR-OS-1209)
- [X] T179 Extend `crates/search/src/capability/mod.rs` with the Inc-9 rows and regenerate the matrix (FR-OS-011; FR-OS-013)
- [X] T180 Create `crates/conformance/tests/opensearch_ingest.rs` and `crates/conformance/tests/opensearch_sql.rs` — simulate == real, SQL/PPL/DSL identical rows, script refusal positions, and `on_failure` behaviour (FR-OS-1801; FR-OS-1804; `[US7]`)

**Checkpoint**: ingest and SQL/PPL green; the same query through DSL, SQL and PPL returns identical rows.

---

## Phase 10: Increment 10 — Cluster, node, cat, task, security (T181–T194)

**Goal**: the full cluster/node/cat/task surface computed from real state, and security wired through `tenancy`/`authz` with a tested denial on every route class and a fourteen-domain audit trail. **Independent test**: `cargo test -p spacestorage-conformance --features complete-product --test opensearch_cluster --test opensearch_security`. **FR subset**: `FR-OS-1301…1317`, `1401…1411`. **Story**: `[US8]`.

- [X] T181 Write the failing unit tests in `crates/search/src/cluster/health.rs` (`#[cfg(test)]`) — health derives from the shard table, `wait_for_status` polls with a deadline, and no status text is hardcoded (FR-OS-1301; FR-OS-1302; `[US8]`)
- [X] T182 Implement `crates/search/src/cluster/health.rs` to pass T181, including `level=indices|shards` and per-index `active_shards_percent_as_number` (FR-OS-1301; FR-OS-1317)
- [X] T183 Implement `crates/search/src/cluster/nodes.rs` — `_nodes`, `_nodes/stats`, `_nodes/{id}/stats`, with `_nodes/hot_threads` a named refusal (FR-OS-1303; FR-OS-1304)
- [X] T184 Implement `crates/search/src/cluster/state.rs` — `_cluster/state`, `_cluster/stats` and `_cluster/settings` (persistent/transient) with validation (FR-OS-1305; FR-OS-1306)
- [X] T185 Implement `crates/search/src/cluster/cat.rs` — `_cat/indices`, `_cat/shards`, `_cat/nodes`, `_cat/health`, `_cat/aliases`, `_cat/templates`, `_cat/count`, `_cat/segments` with `?format=json|yaml|text` and `?h=`/`?v=` (FR-OS-1308; FR-OS-1309)
- [X] T186 Implement `crates/search/src/cluster/tasks.rs` — `_tasks`, `_tasks/{id}`, `_tasks/{id}/_cancel` over real in-flight work (FR-OS-1315; FR-OS-1316)
- [X] T187 Implement `crates/search/src/security/mod.rs` — request authentication and authorization through `tenancy`/`authz` on every route class, with no hardcoded credential and no `demo:demo` on an authenticated surface (FR-OS-005; FR-OS-1401; `[US8]`)
- [X] T188 Implement `crates/search/src/security/roles.rs` — role/role-mapping/permission evaluation, index-pattern scoping and the denial taxonomy naming the missing privilege (FR-OS-1402; FR-OS-1403; FR-OS-1405)
- [X] T189 Implement `crates/search/src/security/audit.rs` — the fourteen audit domains, with an event for authentication, authorization denial, index/document mutation and settings change (FR-OS-1404; FR-OS-1407)
- [X] T190 Implement `crates/handler-elasticsearch/src/routes/cluster.rs` and `crates/handler-elasticsearch/src/routes/task.rs` — the full cluster and task routes (FR-OS-1301; FR-OS-1315)
- [X] T191 Implement `crates/handler-elasticsearch/src/routes/security.rs` — the read-only `_plugins/_security/*` subset backed by real endpoints, refusing any unbacked page by name (FR-OS-1406; FR-OS-1613)
- [X] T192 Extend `crates/search/src/capability/mod.rs` with the Inc-10 rows and regenerate the matrix (FR-OS-011; FR-OS-013)
- [X] T193 Create `crates/conformance/tests/opensearch_cluster.rs` — computed health, cat format parity, task listing and cancellation, and no hardcoded status text anywhere (FR-OS-1801; FR-OS-1805; `[US8]`)
- [X] T194 Create `crates/conformance/tests/opensearch_security.rs` — a denial test on every route class, an audit event assertion per domain, and a probe that no authenticated route accepts a hardcoded credential (FR-OS-1401; FR-OS-1411; `[US8]`)

**Checkpoint**: cluster and security green; every route class has a denial test.

---

## Phase 11: Increment 11 — Search pipelines, transforms, federation boundaries (T195–T206)

**Goal**: search pipelines with documented processors and normalization, index transforms with durable checkpoints, and named federation boundaries for a foreign peer with working CCS/CCR against a SpaceStorage peer. **Independent test**: `cargo test -p spacestorage-conformance --features complete-product --test opensearch_pipeline`. **FR subset**: `FR-OS-1501…1508`, `1907`. **Story**: `[US9]`.

- [X] T195 Write the failing unit tests in `crates/search/src/pipeline/search.rs` (`#[cfg(test)]`) — `filter_query`, `rename_field`, `script`, `oversample`, `collapse` and `normalization-processor` (min-max/L2 with arithmetic/geometric/harmonic combination), with an unknown processor refused by name (FR-OS-1501; `[US9]`)
- [X] T196 Implement `crates/search/src/pipeline/search.rs` to pass T195, applying request processors before execution and response processors after (FR-OS-1501; FR-OS-1502)
- [X] T197 Implement `crates/search/src/pipeline/normalize.rs` — the documented combined score for hybrid queries and the same result through `_search` and `_msearch` (FR-OS-1502; FR-OS-810)
- [X] T198 Implement `crates/search/src/transform/mod.rs` — `_plugins/_transform` create/get/start/stop/explain/stats, batch and continuous modes, destination index and source query (FR-OS-1503)
- [X] T199 Implement `crates/search/src/transform/state.rs` — durable checkpointing, resume after restart with no duplicate and no lost destination document, and real `status`/`stats` (FR-OS-1504; SC-015)
- [X] T200 Implement `crates/search/src/federation/mod.rs` — `cluster:index` expressions over `internode` for a SpaceStorage peer with `_clusters` metadata, and a named boundary refusal for a foreign OpenSearch endpoint (FR-OS-1505; FR-OS-1506; FR-OS-1907)
- [X] T201 Implement `crates/handler-elasticsearch/src/routes/pipeline.rs` — `_search/pipeline/{id}` CRUD and `_plugins/_transform/*` (FR-OS-1501; FR-OS-1503)
- [X] T202 Implement `crates/search/src/federation/boundary.rs` — the `_plugins/_ml`, `_plugins/_alerting`, `_plugins/_anomaly_detection`, `_plugins/_notifications`, `_plugins/_asynchronous_search` and `_plugins/_replication` rows with a named refusal and no fabricated success body (FR-OS-1507; FR-OS-1508)
- [X] T203 Implement `crates/search/src/transform/validate.rs` — the refusal taxonomy for an unexpressible transform, a transform checkpoint conflict and a destination that aliases its source (FR-OS-1503; FR-OS-1504)
- [X] T204 Extend `crates/search/src/capability/mod.rs` with the Inc-11 rows, each naming its native integration seam in `notes`, and regenerate the matrix (FR-OS-1508; FR-OS-011)
- [X] T205 Extend `crates/conformance/tests/support/os_live.rs` with a two-node SpaceStorage peer harness for CCS/CCR and a configured foreign endpoint stub (FR-OS-1505; FR-OS-1802)
- [X] T206 Create `crates/conformance/tests/opensearch_pipeline.rs` — normalization matches `_search`/`_msearch`, a continuous transform resumes after restart, CCS against a peer works, and a foreign endpoint yields the boundary error with no partial replication (FR-OS-1502; FR-OS-1504; FR-OS-1907; `[US9]`)

**Checkpoint**: `opensearch_pipeline` green; every federation boundary row cites its probe.

---

## Phase 12: Increment 12 — Web UI (T207–T222)

**Goal**: a Cerebro/Dashboards-class console in `crates/admin-ui` (maud + vanilla JS + existing tokens), every control backed by a real endpoint, keyed rendering, honest UX states, WCAG 2.2 AA and 360 px/200% zoom. **Independent test**: `cargo test -p spacestorage-conformance --features complete-product --test opensearch_ui` plus the a11y/e2e jobs. **FR subset**: `FR-OS-1601…1626`. **Story**: `[US10]`.

- [X] T207 Implement the design-system extension in `crates/admin-ui/src/assets/ui.css` and `crates/admin-ui/src/ui_components.rs` — tokens (color, spacing, type scale, elevation, radius, focus ring, motion) and the reusable components (density-aware table, status pill, key/value panel, tabs, drawer, dialog, toast, form controls, JSON/code editor, chart primitives), plus the published style-guide artifact `specs/023-opensearch/artifacts/ui-style-guide.md` (FR-OS-1602; FR-OS-1601; `[US10]`)
- [X] T208 Implement the keyed render primitive and bounded polling in `crates/admin-ui/src/assets/keyed.js` and `crates/admin-ui/src/shell.rs` — focus/selection/scroll survive a refresh, `innerHTML` whole-view replacement is forbidden, ETag/conditional requests, backoff, pause on hidden tab, stop on 401/403 (FR-OS-1621; FR-OS-1622)
- [X] T209 Implement the navigation shell in `crates/admin-ui/src/shell.rs` — one shell with deep-linkable URLs for Overview, Nodes, Indices, Shards, Data streams, Ingest, Search, Discover, Visualize, Dashboards, Snapshots, Security and Settings, breadcrumbs, and filter/time state preserved in the URL (FR-OS-1614)
- [X] T210 Implement the cluster overview in `crates/admin-ui/src/overview.rs` — real health, node/index/shard counts, capacity, topology from placement/membership, data timestamp and manual refresh (FR-OS-1603)
- [X] T211 Implement the node explorer in `crates/admin-ui/src/nodes.rs` — node list with roles/labels/resources and a detail view with hosted shards, real metrics and thread/task state (FR-OS-1604)
- [X] T212 Implement the index explorer in `crates/admin-ui/src/search_index.rs` — list with health/docs/size/shards, detail with settings/mappings/aliases/stats/segments, and create/delete/close/open/refresh/flush/forcemerge calling the real endpoints (FR-OS-1605)
- [X] T213 Implement the shard explorer in `crates/admin-ui/src/shards.rs` — state/size/docs/node, allocation explanation for unassigned shards, and a reroute flow with a dry-run preview (FR-OS-1606)
- [X] T214 Implement the data-management pages in `crates/admin-ui/src/data_management.rs` — index/component templates, aliases, data streams with generations, ISM/ILM policies with a state/step view, rollover, retention, and ingest pipelines with a simulate editor (FR-OS-1608)
- [X] T215 Implement the search workbench in `crates/admin-ui/src/workbench.rs` — DSL, SQL and PPL editors with validation, run against a selected index/alias/data stream, render hits/aggregations/`_explain`/`profile`, history, saved queries and copy-as-curl (FR-OS-1609)
- [X] T216 Implement the Discover view in `crates/admin-ui/src/discover.rs` — field list from `_field_caps`/mapping, a filter bar emitting real Query DSL, time range + `date_histogram`, results table with expandable `_source`, saved searches (FR-OS-1610)
- [X] T217 Implement visualizations in `crates/admin-ui/src/visualize.rs` — bar/line/area/pie/table/metric/gauge over real aggregation responses, a bucket/metric builder that emits the `_search` it will run, and a table twin for every chart (FR-OS-1611)
- [X] T218 Implement dashboards in `crates/admin-ui/src/dashboards.rs` — grid layout, panels bound to saved visualizations/searches, global time range and filters, refresh interval, view/edit modes persisted through real endpoints (FR-OS-1612)
- [X] T219 Implement cluster-operations and security pages in `crates/admin-ui/src/cluster_ops.rs` and `crates/admin-ui/src/security.rs` — health history, allocation explain, reroute, persistent/transient settings with validation, snapshot repository/snapshot/restore, and users/roles/role-mappings/API keys/audit viewer **only** for capabilities with a real endpoint (FR-OS-1607; FR-OS-1613)
- [X] T220 Implement honest UX states across `crates/admin-ui/src/pages.rs` — loading skeletons, empty states, error surfaces showing the server's `error.type`/`reason`, destructive confirmation, disabled-with-reason only from the server, no silent failure, and a freshness timestamp on every page (FR-OS-1616; FR-OS-1626)
- [X] T221 Implement the observability and budget obligations — `opensearch_ui_*` metrics (page views, request latency, errors) through `crates/admin-ui/src/lib.rs`, the declared JS byte budget with no runtime dependency download, and read-only pages working with JavaScript disabled (FR-OS-1624; FR-OS-1625)
- [X] T222 Create `crates/conformance/tests/opensearch_ui.rs` and `crates/admin-ui/tests/ui_a11y.rs` — API contract tests against the real handlers, browser e2e against a live node with **no mocked data**, axe checks, 360 px and 200% zoom, light/dark token parity, chart table twins, and an assertion that no page ships for an unbacked capability (FR-OS-1620; FR-OS-1615; FR-OS-1617; FR-OS-1618; FR-OS-1619; `[US10]`)

**Checkpoint**: `opensearch_ui` green; a page whose data is mocked cannot pass.

---

## Phase 13: Increment 13 — Capability matrix completion, differential, perf, fuzz, final audit (T223–T238)

**Goal**: every capability row's evidence resolves, differential evidence recorded honestly (`unverified` without an endpoint), the declared performance numbers measured, the fuzz corpus clean, and `SC-001…SC-016` evidenced. **Independent test**: `cargo test -p spacestorage-conformance --features complete-product` plus the release-gate jobs. **FR subset**: `FR-OS-010`, `011`, `013`, `1801…1815`, `1701…1706`, `1712…1719`, `1901…1912`. **Story**: `[US11]`.

- [X] T223 Implement the complete row set in `crates/search/src/capability/mod.rs` — every domain (`0xx`–`19xx`), the four statuses, `conformance_ref`, `native_seam` and `notes` fields, with no row claiming a status its test cannot prove (FR-OS-011; FR-OS-1813; `[US11]`)
- [X] T224 Implement evidence resolution in `crates/conformance/tests/opensearch_capability.rs` — every `implemented` row resolves to an existing compiled `os_*` case with non-empty `evidence` and no `limitations`, every `partial` row carries a non-empty `limitations` list plus a probe, and every `unsupported`/`not_applicable` row has a `probe` (and `rationale` where `not_applicable`) (FR-OS-1813; FR-OS-1814)
- [X] T225 Implement the `--check` byte-diff gate end to end in `crates/search/src/bin/os-capability-matrix.rs` — the generated artifact must equal the committed `specs/023-opensearch/artifacts/capability-matrix.json` and its generated `capability-matrix.md` twin, exiting non-zero with a row-level diff (FR-OS-013; FR-OS-1815)
- [X] T226 Implement the differential harness in `crates/conformance/tests/support/os_differential.rs` — `OS_DIFFERENTIAL_ENDPOINT` opt-in, with differential evidence recorded as `unverified` in the row's `notes` when no endpoint is configured, never silently `implemented` (FR-OS-013; FR-OS-1803)
- [X] T227 Implement the HTTP/1.1 fuzz corpus in `crates/handler-elasticsearch/src/http/fuzz.rs` and `crates/handler-elasticsearch/tests/http_fuzz.rs` — request line, headers, chunked framing, gzip bodies and the error envelope, with a corpus committed under `crates/handler-elasticsearch/tests/fixtures/fuzz/` (FR-OS-110; FR-OS-1712)
- [X] T228 Implement the segment corrupted-input fuzz in `crates/search/src/seg/fuzz.rs` and `crates/search/tests/segment_fuzz.rs` — mutated footers, section offsets, term blocks, postings and doc values must be refused as `CorruptSegment` or `SegmentVersionRefused`, never produce out-of-bounds reads (FR-OS-011; FR-OS-1711)
- [X] T229 Implement the benchmark harness in `crates/conformance/tests/os_perf.rs` — bulk throughput ≥ 8 000 docs/s per vCPU at 1 000-doc bulk, `term` p50 ≤ 4 ms / p99 ≤ 25 ms, 3-clause `bool` p50 ≤ 9 ms / p99 ≤ 60 ms, filtered `date_histogram`+`terms` p50 ≤ 40 ms / p99 ≤ 250 ms, and restart-to-searchable ≤ 30 s for 50 shards, each failing with the measured value and the host (FR-OS-1701; FR-OS-1702; FR-OS-1704)
- [X] T230 Commit the measured benchmark artifact `specs/023-opensearch/artifacts/os-perf-v1.json` with host, toolchain, build profile, fixture size and the derivation of each number beside the ceiling (FR-OS-1701; FR-OS-1706)
- [X] T231 Implement the blocking-pool audit in `crates/conformance/tests/os_blocking_audit.rs` — every fsync/mmap/merge/snapshot entry point records `ExecContext::OffWorker`, and a test fails when a new inline `std::fs` write appears on the request path (FR-OS-1716; constitution II)
- [X] T232 Implement the `SC-001…SC-016` traceability table in `crates/conformance/tests/os_sc_audit.rs` — each criterion cites the complete set of proving cases, and a criterion with a single weak citation fails (FR-OS-1805; SC-012)
- [X] T233 Implement the regression fence in `crates/conformance/tests/os_regression_fence.rs` — first binary, `017` Redis, `019` S3, `020` vector, `021` time series and `handler-prometheus` suites run unchanged, and a change to any of them fails by name (FR-OS-006; FR-OS-012)
- [X] T234 Implement the non-functional assertions in `crates/conformance/tests/os_nonfunctional.rs` — no hardcoded `8.15.0`, no `"demo"` cluster UUID, no `demo:demo` on an authenticated surface, no `status_text` fallthrough to `"Error"`, and every query carrying a timeout and a quorum level (FR-OS-1720; FR-OS-005; FR-OS-1719)
- [X] T235 Implement the documented-boundary rows and probes in `crates/conformance/tests/os_boundaries.rs` — ML model serving, geoip databases, plugin binary compatibility and foreign-cluster federation each refused by name with a capability row (FR-OS-1901; FR-OS-1905; FR-OS-1910; FR-OS-1912)
- [X] T236 Implement the concurrency suite in `crates/conformance/tests/os_concurrency.rs` — concurrent index/delete/search on the same document, concurrent rollover with writes, concurrent lifecycle steps and concurrent transform runs, asserting no torn state and no duplicate acknowledgement (FR-OS-1806)
- [X] T237 Regenerate the capability matrix and the UI style guide from the final code, update `specs/023-opensearch/quickstart.md` if any documented command drifted, and record the honest merge-gate status in `specs/023-opensearch/artifacts/regression-fence.md` (FR-OS-013; FR-OS-1815)
- [X] T238 Run the full gate — `cargo test -p spacestorage-search`, `cargo test -p spacestorage-conformance --features complete-product --no-fail-fast`, `cargo test -p spacestorage-config -p spacestorage-compat -p spacestorage-types -p spacestorage-node`, and `OS_CRASH_E2E=1` — recording the measured outcome of each suite in `specs/023-opensearch/artifacts/regression-fence.md` without claiming an unrun or failing suite green (FR-OS-1802; FR-OS-1815; `[US11]`)

**Checkpoint**: the merge gate is green or its reds are named and recorded; the matrix artifact regenerates byte-identically.

---

## Dependencies & Execution Order

### Phase dependencies

- **Phase 1 (Inc-1)**: no dependencies — start immediately. It blocks every later phase: there is no route tree, no engine and no conformance harness before it.
- **Phase 2 (Inc-2)**: depends on Phase 1 (mapping/analysis/query modules and the live harness). Blocks Phases 3, 9 and 11.
- **Phase 3 (Inc-3)**: depends on Phase 2 (the query AST and `_search`). Blocks Phase 11 (search pipelines normalize search responses).
- **Phase 4 (Inc-4)**: depends on Phase 2 (index settings, `DV_ORD` from Phase 1). Blocks Phases 5, 8, 10 and 11.
- **Phase 5 (Inc-5)**: depends on Phase 4 (`forcemerge` shares the merge policy) and Phase 1's `store`. Blocks Phase 13's crash/fence claims.
- **Phase 6 (Inc-6)**: depends on Phase 2 (query AST, doc values) and consumes `crates/vector` unchanged. Blocks Phase 11 (`normalization-processor` combines hybrid scores).
- **Phase 7 (Inc-7)**: depends on Phase 3 (`date_histogram`) and consumes `crates/timeseries` unchanged. Blocks Phase 8 (TSDS backing index).
- **Phase 8 (Inc-8)**: depends on Phase 4 (templates, open/close) and Phase 7 (TSDS). Blocks Phase 11 (transform destination lifecycle).
- **Phase 9 (Inc-9)**: depends on Phases 2 and 4. Blocks Phase 11 (`transform` runs through the ingest/query path).
- **Phase 10 (Inc-10)**: depends on Phases 4 and 5 (real shard state and recovery counters). Blocks Phase 12 (the UI reads cluster endpoints).
- **Phase 11 (Inc-11)**: depends on Phases 3, 6, 8 and 9. Blocks Phase 12 (normalization and transforms are UI-visible).
- **Phase 12 (Inc-12)**: depends on Phases 10 and 11 — every control calls a real endpoint, so no page ships before its endpoint does.
- **Phase 13 (Inc-13)**: depends on every prior phase; it is the honesty gate and cannot pass by inspection alone.

### Within each phase

- Write the failing test first and confirm it fails before implementing the code it guards.
- Tests → models → services → routes → integration, in that order.
- Every fsync, mmap, merge, snapshot and compression of a large block enters the code **already** on the blocking pool (constitution II).
- No phase may close by weakening an earlier phase's assertion; widening the accepted set is a spec revision, not an implementation choice.

### Parallel opportunities

Those are the **only** `[P]` tasks in this file:

- Phase 1: T003, T005, T056, T057, T058.

Phases 2–13 deliberately carry **no** `[P]` tasks: every task there either edits the same module as the test that guards it, or consumes a type, executor or router entry point introduced by an earlier task of the same phase. Claiming parallelism inside a phase whose second task builds on the first would be a false `[P]`, and the plan's ordering ("each step compiles and its own tests pass before the next") is a real prerequisite chain.

Within Phase 1, `[P]` is relative to the phase's base setup: T001 and T002 must be done first (the crate and its module tree), after which T003/T005 (error taxonomy, crate README) and T056–T058 (`http/request.rs`, `http/response.rs`, `http/compression.rs`) can proceed together. Each of those five writes a distinct file, and none consumes a type or route introduced by another unfinished Phase-1 task. Test tasks and the implementation tasks they guard share a file and are therefore never both `[P]`.

---

## Definition of Phase-1 done

The plan's Increment-1 exit gate (`plan.md` §"Increment-1 exit gate"), as a checklist:

- [ ] `cargo test -p spacestorage-search` green — `SGF1` footer refusal, segment round-trip, analysis golden, WAL replay, and `decode(encode(x)) == x` for every Inc-1 section (T031–T043).
- [ ] `cargo test -p spacestorage-search --test off_worker` green — every segment write, mmap open, fsync, flush, merge and snapshot observation is `ExecContext::OffWorker`, and an inline `std::fs` call on the request path fails by name (T030a, T030b).
- [ ] `cargo test -p spacestorage-search --test index_metadata_restart` green — `settings`/`mappings`/`aliases` round-trip through `ContainerCatalog` rows and are identical after a restart; the catalog wins over `meta.json` (T053a, T053b).
- [ ] `cargo test -p spacestorage-conformance --features complete-product` green, including `opensearch_core` over a **live TCP** client and the `os_*` naming scheme (T066–T067).
- [ ] `cargo test -p spacestorage-config`, `-p spacestorage-compat`, `-p spacestorage-types`, `-p spacestorage-node` green; the first-binary, `017`, `019`, `020`, `021` suites unchanged (T010, T011, T015, T065).
- [ ] Every Inc-1 capability row resolves to an existing named test; every `partial`/`unsupported` row has a probe that observes the refusal (T069–T070).
- [ ] No hardcoded `8.15.0`, no `"demo"` cluster UUID, no invented `lucene_version`, and no `status_text` fallthrough to `"Error"`; `demo:demo` is unchanged as a compatibility fixture and **no** Inc-1 row claims security (T057, T060, T061).
- [ ] `OS_CRASH_E2E=1` passes locally, every acked document returns its pre-kill `_seq_no`/`_version`, and the job is recorded in CI as a release gate (T068).
- [ ] The capability matrix regenerates byte-identically through `--check` (T070).

**Phase-1 execution order** (each step compiles and its own tests pass before the next):

1. Skeleton + registration + config/compat + build config — T001–T016 (`crates/search` compiles, two descriptors registered with R13's op split, `protocols.opensearch`/`elasticsearch` resolve, verbs classify).
2. Mapping + analysis — T017–T030 (types, params, merge, dynamic, chains, determinism).
3. Blocking seam + segment write/read — T030a, T030b, T031–T038 (off-worker seam first, then `SGF1`, sections, term dict, postings, doc values, stored, norms, live).
4. Store, WAL and recovery — T039–T043 (manifest, `ArcSwap` generation, `SearchTxn`, replay, orphan reaping).
5. Query and aggregations — T044–T052 (AST, parser, exec, BM25, collect, `_source`, `value_count`).
6. Index service, metadata durability + HTTP/1.1 + routes + node wiring — T053, T053a, T053b, T054–T065 (including T062a, T063a, T063b).
7. Conformance, crash proof and matrix skeleton — T066–T070.

---

## Implementation Strategy

### MVP first (Phase 1 only)

1. Phase 1 in the seven-step order above, writing each step's tests first.
2. **STOP and VALIDATE**: `cargo test -p spacestorage-search`, then `cargo test -p spacestorage-conformance --features complete-product --test opensearch_core`, then `OS_CRASH_E2E=1`.
3. Only then start Phase 2. A stock client must be able to create, index, refresh, search and `_cat/indices` before any depth work begins.

### Incremental delivery

1. Core (Phases 1–2): engine, HTTP, documents, mapping, analysis, lexical search.
2. Analytics (Phase 3): aggregations and the multi-search family.
3. Operability (Phases 4–5): index management, durability, merge, snapshots.
4. Reach (Phases 6–9): vector, time series, lifecycle, ingest, SQL/PPL.
5. Distribution and honesty (Phases 10–13): cluster/security, pipelines/transforms/federation, UI, matrix completion.
6. Each phase leaves the previous phase's conformance green; a phase never replaces a test, only adds.

### Parallel team strategy

- Engineer A: `crates/search` segment + store + merge (Phases 1 S3/S4, 5).
- Engineer B: mapping + analysis + query + aggs (Phases 1 S2/S5/S6/S9/S10, 2, 3).
- Engineer C: `handler-elasticsearch` HTTP + routes + node wiring (Phases 1 S7/S8, 4, 10).
- Engineer D: vector + time series + lifecycle (Phases 6, 7, 8).
- Engineer E: conformance modules written **ahead** of A–D, then ingest/SQL/pipelines and the matrix (Phases 9, 11, 13).
- Engineer F: `admin-ui` (Phase 12) after Phases 10–11.
- The main agent runs implement/converge per [`AGENTS.md`](../../AGENTS.md); tasks are ordered so each Convergence phase resumes at the first open `[ ]`.

---

## Notes

- **No parallel type hierarchy.** `search_index` (L3) and `document_index` (L2) register through the `003` extension path; T006/T010 prove the baseline descriptor set and the baseline count are byte-for-byte unchanged.
- **No second storage format.** Segments are `SSB1` blocks with an `SGF1` footer; the translog is `storage::wal`. `FR-OS-003` is the fence, and T033/T038 are where a violation would first show.
- **The blocking seam comes before the IO it guards.** `crates/search/src/store/blocking.rs` (T030a/T030b) is a Phase-1 task placed ahead of the segment/store tasks, so no later task can acquire an inline `std::fs` habit that only T231 would catch; Phase 5's T117 hardens it and never introduces it.
- **Index metadata is catalog state, not a search index.** `settings`/`mappings`/`aliases` are `ContainerCatalog` rows written through the existing durable hooks on create/update/delete and read back at startup (T053a/T053b, `FR-OS-004`); `meta.json` is a recovery aid only.
- **Increment 1 has no authorization claim.** Basic auth + the existing `tenancy` namespace binding stay exactly as they are; `demo:demo` is a documented compatibility fixture and its removal (`FR-OS-005`) is a Phase-10 exit gate. No Inc-1 capability row may claim security (T187/T194 own the claim).
- **`_source` is stored, never reconstructed** (`FR-OS-313`); `_source: false` is reported as such.
- **`protocols.opensearch` and `protocols.elasticsearch` are aliases for one handler** (`FR-OS-009`); config, entrypoint and `compat` verbs land in the same increment as their routes, or a listener would start with a route that classifies `MustNot`.
- **Durability is a matrix, not a case.** T068 proves the WAL boundary; T125 proves every lifecycle stage. The documented limitation is removed only when T125 is green.
- **The matrix is the release artifact, not documentation.** An `implemented` row with no resolving case fails T224; a route existing is never evidence (`FR-OS-1813`).
- **The UI is not a mock.** `FR-OS-1615` forbids hardcoded rows, fabricated metrics and client-side aggregation; T222 fails on a mocked page.
- **`020`/`021`/`019`/`017`/first binary are the regression fence** (T233, and T140/T151 for their own crates).
- **Commit and changelog** are written by the main agent only when a workflow reaches a clean converge; these tasks write neither.

### Ordering risks flagged

1. **Baseline snapshot timing** — T006 must run before T008/T009 register anything, or `FR-OS-002`/`FR-OS-006` is unprovable.
2. **Section order before reader** — T038's reader must be written against the contract's section order, not against the writer's emission order, or a round-trip passes while a real segment fails.
3. **Footer before store** — T032 must land before T040 (manifest names segments) and T043 (replay validates them).
4. **`ArcSwap` swap after durability** — T041's generation swap must follow the durable segment set, or a searched-but-lost document is possible.
5. **BM25 tolerance before `explain`** — T047 pins the tolerance first; a later `explain` test that "fixes" the arithmetic by changing the score is a regression.
6. **Config + compat + route in one step** — T012–T016 and T061–T063 must stay together (`FR-OS-009`).
7. **`_source` filter on read** — T049 must not become a write-time projection; `FR-OS-313` forbids it.
8. **Breakers before hostile tests** — T094 must land before T100's hostile aggregation test, or the test proves an OOM instead of a refusal.
9. **Crash harness before the matrix** — T124's kill/restart harness is a prerequisite for T125's full matrix; an inline `SIGKILL` in each test duplicates the harness and hides the stage under test.
10. **UI after endpoints** — Phase 12 starts only when every endpoint a page calls exists, or `FR-OS-1615` is violated by construction.
11. **Seam before segment IO** — T030a/T030b must land before T031/T038; a segment writer written first would need a retrofit across every call site, and T117 would then have to introduce the seam it is only allowed to harden.

---

## Format validation

- Every task uses `- [ ] T### [P?] [US?] Description (FR/SC; path)`.
- Checkbox present on all 246 tasks; IDs unique and ordered by file order — `T001`–`T238` contiguous, plus the 8 lettered Phase-1 inserts `T030a`, `T030b`, `T053a`, `T053b`, `T062a`, `T063a`, `T063b` and the Phase-4 insert `T112a`; no reused IDs.
- Per-phase counts: Phase 1 = 77 (T001–T070 + `T030a`, `T030b`, `T053a`, `T053b`, `T062a`, `T063a`, `T063b`), Phase 2 = 16 (T071–T086), Phase 3 = 14 (T087–T100), Phase 4 = 15 (T101–T114 + `T112a`), Phase 5 = 14 (T115–T128), Phase 6 = 12 (T129–T140), Phase 7 = 12 (T141–T152), Phase 8 = 12 (T153–T164), Phase 9 = 16 (T165–T180), Phase 10 = 14 (T181–T194), Phase 11 = 12 (T195–T206), Phase 12 = 16 (T207–T222), Phase 13 = 16 (T223–T238). Total = 246.
- `[P]` only where the task writes a file no other `[P]` task of that phase writes and has no incomplete prerequisite; the exact list is `T003`, `T005`, `T056`–`T058` (Phase 1 only) and was checked mechanically. Phases 2–13 are sequential within the phase by construction.
- `[US1]`–`[US11]` appear on behaviour tasks only; scaffolding, wiring, artifact and cross-cutting tasks carry none.
- Every task names at least one `FR-OS-*`/`SC-*` item and an exact file path.
- No task is marked `[X]`; the file is written before implementation.

---

## Phase 14: Convergence (T239–T248)

**Goal**: close the gaps found by the converge audit of the implemented tree against `spec.md`: requirements whose route is absent and unrecorded, refusal rows that cite an `implemented` row, and `implemented` rows whose own notes admit a missing documented behaviour. **Independent test**: the matrix gate (`os-capability-matrix -- --check`), the evidence-resolution suite, and the new probes named below. **FR subset**: `FR-OS-010`, `011`, `210`, `211`, `219`, `305`, `308`, `505`, `604`, `606`, `612`–`615`, `1001`, `1002`, `1005`, `1010`, `1305`–`1308`, `1311`, `1615`, `1721`, `1811`, `1813`, `1911`, `1912`; `SC-002`, `SC-003`.

**Convergence findings applied**: every task below names only work that is absent from the code today (verified in the route trie, the engine and the matrix source), not a re-statement of an existing Phase 1–13 task.

- [X] T239 Implement `_search/scroll` (context create/consume/expire/clear) and `_pit` open/close with `keep_alive` plus `search_after` and aggregations over a PIT in `crates/search/src/query/` and `crates/handler-elasticsearch/src/routes/search.rs`, bound the open contexts by `search.max_open_scroll_context`, and flip `OS-D6-012` off `unsupported` with a real case in `crates/conformance/tests/opensearch_search.rs` and scroll/PIT citations added to `SC-003` in `crates/conformance/tests/os_sc_audit.rs` (FR-OS-604; FR-OS-622; FR-OS-310; SC-003; SC-009)
- [X] T240 Serve `POST /_cluster/reroute` (`move`/`allocate_replica`/`allocate_empty_primary`/`cancel`, `dry_run`, `explain`) and `GET|POST /_cluster/allocation/explain` from real `placement` decisions in `crates/handler-elasticsearch/src/routes/cluster.rs` and the route trie in `crates/handler-elasticsearch/src/router.rs`, with matrix rows in `crates/search/src/capability/mod.rs` and cases in `crates/conformance/tests/opensearch_cluster.rs`; today both paths return an unnamed `404 "no route for [...]"` while `crates/admin-ui/src/shards.rs` and `crates/admin-ui/src/cluster_ops.rs` ship controls for them (FR-OS-1305; FR-OS-1306; FR-OS-1606; FR-OS-1607; FR-OS-1615)
- [X] T241 Add `POST /_data_stream/{name}/_rollover` and `GET /_data_stream/{name}/_stats` (real backing-index count, store size, generation, lifecycle state, agreeing with `_cat/indices`) in `crates/handler-elasticsearch/src/router.rs` and `crates/handler-elasticsearch/src/routes/lifecycle.rs`, extend `OS-D10-001` evidence in `crates/conformance/tests/opensearch_lifecycle.rs`, and make `/_data_stream` list/stats agree for the same stream (FR-OS-1001; FR-OS-1002; FR-OS-1010)
- [X] T242 Add `POST /_ilm/start`, `POST /_ilm/stop` and `POST /_plugins/_ism/_retry` (a real retry of the failed step for a managed index) beside the existing ISM/ILM routes in `crates/handler-elasticsearch/src/routes/lifecycle.rs` and the trie in `crates/handler-elasticsearch/src/router.rs`, with the state change observable through `_ilm/status`/`_plugins/_ism/explain` and a probe in `crates/conformance/tests/opensearch_lifecycle.rs` (FR-OS-1005; FR-OS-1007; FR-OS-1009)
- [X] T243 Implement the refused parts of the document-mutation FRs and give them rows: `script` and `upsert` in `_update` (`crates/search/src/index/document.rs:647` currently refuses `script` and requires `doc`) and `script`/`slices`/`version_type` in `_reindex` (`crates/search/src/index/reindex.rs:34`), then add the missing `_update` (`FR-OS-305`) and `_reindex` (`FR-OS-210`) rows plus `_refresh`/`_flush` (`FR-OS-219`) and `_count` (`FR-OS-606`) rows in `crates/search/src/capability/mod.rs`, each with a probe for whatever remains refused and an `implemented` row only when the cited case asserts it (FR-OS-210; FR-OS-219; FR-OS-305; FR-OS-308; FR-OS-606; FR-OS-011)
- [X] T244 Register a matrix row and either a real route or a named refusal probe for every documented endpoint that today falls through to the generic `404 "no route for [...]"` in `crates/handler-elasticsearch/src/router.rs`: `_search_shards`, `_validate/query`, `_rank_eval`, `_cache/clear`, `_clone`/`_split`/`_shrink`, `_search/template`/`_render/template`, `_nodes/plugins`, `GET /_snapshot` and `_snapshot/{repository}/_verify`, `_cluster/pending_tasks`; a refusal MUST name the capability and its row (FR-OS-010; FR-OS-011; FR-OS-112; FR-OS-211; FR-OS-219; FR-OS-612; FR-OS-613; FR-OS-614; FR-OS-615; FR-OS-1307; FR-OS-1311; FR-OS-1911)
- [X] T245 Fix the refusal-row citations in `crates/handler-elasticsearch/src/router.rs` — `_search_template`/`_msearch_template` currently cite `OS-D6-011`, which is an `implemented` `_msearch` row, and `_search/template` is caught by the `first == "_search"` branch and cites `OS-D6-012` (PIT/scroll) — give search templates their own row and assert the citation in `crates/conformance/tests/opensearch_core.rs` so no refusal can point at an `implemented` row (FR-OS-612; FR-OS-1813; FR-OS-1911)
- [X] T246 Close the language-analyzer gap that `OS-D5-002` currently hides in `notes` ("the five non-English language analyzers are stop-word chains"): implement the documented stemmer sets (or publish the bounded subset as an explicit `partial` with a `limitations` entry and a `stemmer`-language refusal probe) in `crates/search/src/analysis/registry.rs:121` and `crates/search/src/analysis/token_filter.rs:271`, then set the row status the evidence can prove (FR-OS-503; FR-OS-505)
- [X] T247 Implement slow logs (`index.search.slowlog.threshold.{warn,info,debug,trace}`, `index.indexing.slowlog.*` at index and cluster scope, recording the real query/write, took time, index and shard, emitting `opensearch_slowlog_*`), or — if that is the product decision — a `NotApplicable`/`Unsupported` row with a named refusal probe; today `crates/search` and `crates/config` contain no slowlog path at all and the matrix has no row (FR-OS-1721; FR-OS-1714; FR-OS-010)
- [X] T248 Serve the `_cat` set `FR-OS-1308` names as its minimum (today 8 of 19 are served) or enumerate every refused table in `OS-D1-014` with a probe each, in `crates/handler-elasticsearch/src/routes/cat.rs` and `crates/search/src/capability/mod.rs`; also reconcile `OS-D13-009` ("eight tables") with `OS-D1-014` ("the nine served") so the two rows agree (FR-OS-1308; FR-OS-1912; FR-OS-010)

**Checkpoint**: `cargo run -q -p spacestorage-search --bin os-capability-matrix -- --check` is byte-identical, no documented endpoint returns an unnamed `404`, no refusal cites an `implemented` row, no `implemented` row carries a known gap in `notes`, and the complete-product gate is green with the new cases included.

---

## Phase 15: Convergence (T249–T250)

**Goal**: close the two gaps the second converge audit found in the *closing* of Phase 14 — a conformance expectation that T240 invalidated (the gate is red only there) and a `limitations` entry that names a stemmer gap the code no longer has. **Independent test**: `cargo test -p spacestorage-conformance --features complete-product --test opensearch_ui --test opensearch_analysis` plus the matrix gate. **FR subset**: `FR-OS-305`, `503`, `505`, `1305`, `1306`, `1606`, `1607`, `1615`, `1911`; `SC-002`.

**Convergence findings applied**: T239–T248 are implemented and their probes pass (verified: scroll materializes one pinned generation and PIT pins `handle.generation()`; reroute mutates only on a non-`dry_run` accepted command and every refusal names its action; `_ilm` mode is a durable row observed by `_ilm/status`; slow logs are off at the `-1` default; `CatKind::ALL.len() == 18` matches both rows). The two tasks below name the regressions that closing introduced, not new slices.

- [X] T249 Update `crates/conformance/tests/opensearch_ui.rs:154` (`every_bridged_route_is_a_real_route`), which still asserts that `POST /_cluster/reroute` and `GET /_cluster/allocation/explain?index=orders` answer `404` with a `no route for` reason — T240 made both real routes, so the complete-product gate is red (`test result: FAILED. 9 passed; 1 failed`; the bridge now returns `400 illegal_argument_exception` naming `commands`). Move both pairs into the served loop that forbids a `no route for` answer, drop the stale "the two documented probes … the server's own 404" comment, and assert the real answers instead: a `{"dry_run": true}` reroute with no `commands` is the named `400`, and a `dry_run` reroute of an `allocate_empty_primary` returns the planner decision while `_cluster/health` still reports the pre-reroute status (the no-mutation half T240 already proves in `opensearch_cluster`); leave `bridge_refuses_what_no_page_sends` as the refusal probe so a path the pages never send is still refused (FR-OS-1305; FR-OS-1306; FR-OS-1606; FR-OS-1607; FR-OS-1615; FR-OS-1911; SC-002)
- [X] T250 Correct the `OS-D5-002` `limitations` in `crates/search/src/capability/mod.rs:1062`, which claims "the Spanish/Italian/French step 1 set" and that "the derivational steps (for example Spanish `-amiento`, French verb-form groups 2 and 3) are not applied", while `crates/search/src/analysis/stem.rs` really applies Spanish 1a–1d (`-amiento` at `stem.rs:243`), 2a (`-amente`/`-mente`) and 3 (`-idad`/`-ivo`), Italian step 1 plus the step-2 final vowel, French step 1 plus a bounded verb-ending group and German steps 1–3; state the bounded set each language really runs (or narrow the code to the published text), add an `-amiento` term to `os_analyze_language_stemmers` in `crates/conformance/tests/opensearch_analysis.rs:435` so the retained suffix is asserted rather than described, and regenerate `artifacts/capability-matrix.{source.,}json`/`.md` so `os-capability-matrix -- --check` stays byte-identical; `partial` and the `swedish` refusal probe stay (FR-OS-503; FR-OS-505)

**Checkpoint**: the complete-product gate is green across all eighteen OpenSearch suite binaries (the three pre-existing reds — `_smoke_boot::smoke_boot_three`, `first_binary::g2_three_node_join_write_quorum_two`, `compat_wire_handlers_complete::wire_s3_sigv4_must_put_get_versioning_must_not` — stay the only full-gate reds), `os-capability-matrix -- --check` is byte-identical, and `OS-D5-002`'s `limitations` describe exactly what `stem.rs` implements.
