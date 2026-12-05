# Tasks: Native ClickHouse-Compatible Analytical Database

**Input**: Design documents from `/specs/025-clickhouse-analytics/`

**Prerequisites**: [plan.md](plan.md), [spec.md](spec.md), [research.md](research.md),
[data-model.md](data-model.md), [contracts/](contracts/), [quickstart.md](quickstart.md),
[`.specify/memory/constitution.md`](../../.specify/memory/constitution.md)

**Scope of this file.** W0 and W1 are decomposed to file + test granularity and are executable as
written. W2–W7 appear as ordered wave sections with one task per coherent deliverable, each naming
its scope, gate and the rule *“decompose to file granularity when the previous wave gate is green”* —
the design deliberately does not fix W3+ file detail (plan.md §“Implementation Strategy by Wave”).

**Tests are mandatory.** This repository's rule (and spec FR-CH-267/SC-CH-002/SC-CH-011) is that a
test precedes the behaviour it guards and that no task is `[X]` on “it compiles”. Test tasks come
first in every layer and are expected to fail (or assert a refusal that does not exist yet).

**Count**: 142 tasks in W0+W1 (T001–T142: W0 = 42, W1 = 100), then 87 wave tasks (T143–T222 plus
T158a–T158g: W2 = 24, W3 = 16, W4 = 16, W5 = 12, W6 = 9, W7 = 10). Total 229. Suffix IDs
(`T158a`…) were added by the analyze gate without renumbering T001–T222.

**Waves**: W0 foundation/refusal, W1 single-node write/read, W2 SQL breadth, W3 types/functions/
formats, W4 distributed/replicated, W5 views/dictionaries/system, W6 admin UI, W7 hardening.

## Format: `[ID] [P?] [Wave|Story] Description`

- **[P]**: genuinely parallel — different files, no dependency on an incomplete task
- **[USn]**: user-story phases (Phases 4, 5, 6, 9–12) carry the spec's story id
- **[Wn]**: wave-scoped phases carry the wave tag in the story slot
- Every task names the file(s) it touches and, for a test, the exact test name and binary

## Path Conventions

Workspace root is `server/`. All paths below are relative to it.

- `crates/chsql/src/*` — new front end (lexer, parser, AST, sema, lower, refusal)
- `crates/columnar/src/*` — new analytical storage core
- `crates/query/src/*`, `crates/types/src/*` — additive changes to existing crates
- `crates/handler-clickhouse/src/*` — wire framing only, no parsing/execution
- `crates/conformance/tests/ch_*.rs` — the W0/W1 gate binaries
- `crates/conformance/tests/support/ch.rs` — shared refusal/wire helpers

**Constitution constraints that order this list** (`.specify/memory/constitution.md`):

1. No blocking work on Tokio workers — every fsync/encode/decode/rename/sort task names the
   blocking-pool seam it uses (`crates/storage/src/blocking.rs`).
2. Durability before ack, W1 contract is **per block** (Q4): one WAL record per parsed block, await
   group-commit `fdatasync`, then ack. A task that acks earlier is wrong.
3. One planner, one IR, one executor, one catalog, one durability path, one replication path.
4. No new runtime dependency, no C toolchain, no ClickHouse binary, no Keeper client in any gate.
5. With `ch-*` off, `017`–`024`, the first binary and `handlers_absent` are byte-identical.

**Failpoint seam vocabulary** (from `contracts/manifest-and-recovery.md` §6): S0 parse, S1 append,
S2 partial flush, S3 after flush before durable, S4 after ack before memtable, S5 part write,
S6 part fsync before manifest, S7 manifest write/rename, S8 manifest swap before memtable drop,
S9 merge output write, S10 merge output fsync before commit, S11 after commit before publish,
S12 after publish before input delete, S13 CREATE after WAL before catalog, S14 DROP after WAL
before catalog.

---

## Phase 1: W0 Setup — refusal table and harness (first)

**Purpose**: fix the ClickHouse error vocabulary before any other code can raise an error, and give
every later layer one assertion helper. Nothing here parses or stores.

- [X] T001 Create the `crates/chsql` crate skeleton (`Cargo.toml`, `src/lib.rs` with
  `pub mod refusal;`) and `crates/chsql/src/refusal.rs`: `ClickHouseError { code, name, message,
  span, nested }` plus the code/name table from `contracts/wire-refusals.md` §2 (36, 46, 47, 48, 53,
  57, 60, 62, 81, 159, 201, 202, 241, 243, 497, 1000). Write the unit test
  `error_codes_match_the_wire_table` **first**: it asserts every numeric code maps to exactly the
  documented name and that two different codes never share a name
- [X] T002 Add `crates/conformance/tests/support/ch.rs` and `pub mod ch;` in
  `crates/conformance/tests/support/mod.rs`: `assert_refusal(sql, code, needle)` (code + symbolic
  name + identifier present + no full SQL text + no secrets), `refusal_of(sql) -> ClickHouseError`,
  and `native_exception_frame(code, name, msg) -> Vec<u8>` golden encoder for hand-encoded packet
  tests
- [X] T003 Write `crates/conformance/tests/ch_w0_refusals.rs`, test
  `wave0_refusal_matrix_names_every_surface`: one row per `contracts/wire-refusals.md` §8 surface
  (statement, select clause, subquery, function, operator, type, table key, engine, DDL clause,
  insert form, format, system, multi-statement, native compression, read consistency, admission,
  quota, RBAC, memory), asserting code **and** identifier. This task also owns the gate rule: the
  `wave0` run must match at least four `wave0_` tests (T003/T004/T033/T040), and a zero/short run
  (filter typo, harness abort, skipped binary) is a gate failure, never a pass. Expected to fail
  until T006–T041
- [X] T004 In `crates/conformance/tests/ch_w0_refusals.rs`,
  `wave0_explain_refuses_like_execution`: every statement that execution
  refuses must be refused by `EXPLAIN` with the same code and identifier, never a printed plan
  (spec edge case; FR-CH-024/266)

**Checkpoint**: the error vocabulary exists, and one binary enumerates every W1 refusal before any
of them is implemented.

---

## Phase 2: W0 Foundational — the SQL front end (lexer → AST → parser)

**Purpose**: replace string classification with a real front end. `crates/handler-clickhouse/src/
sql.rs:220-235` must stop classifying ClickHouse statements (FR-CH-002).

### Tests first (expected to FAIL until T008–T012)

- [X] T005 Add in-file tests to `crates/chsql/src/lexer.rs`: `lexer_covers_every_token_kind`
  (identifiers, backtick and double-quote quoting, integers, hex integers, floats, strings with
  `''` and backslash escapes, all comparison operators, `/ % + - *`, punctuation),
  `unterminated_string_is_62_at_opening_span`,
  `comments_hash_dash_and_block_are_skipped_without_nesting`, and
  `span_offsets_are_byte_offsets_in_utf8` (a multi-byte identifier)
- [X] T006 Write `crates/chsql/tests/parse_matrix.rs` with `w1_clause_matrix`: a table-driven test
  asserting every row of `contracts/chsql-ast.md` §3.1 — accepted forms parse, every refused form
  returns its exact code and the identifier/clause it must name. Includes the multi-statement `48`
  (“multi-statement batches”), `t.*` `48`, `IS NULL` `48`, `f(...)` `46`, and `FixedString(0)` /
  `FixedString(65536)` `36`

### Implementation

- [X] T007 [P] `crates/chsql/src/token.rs`: `Token`, `TokenKind`, `Keyword`, `Span` exactly as
  `contracts/chsql-ast.md` §2.1 — byte offsets, no allocation on the hot path beyond the token text
- [X] T008 `crates/chsql/src/lexer.rs`: the lexer behind T005; a character the lexer cannot produce
  is `62` with the byte span, never a panic or a dropped token
- [X] T009 `crates/chsql/src/ast.rs`: every type in `contracts/chsql-ast.md` §4, `Statement<T>`
  with `Span` on every node, and the in-file test `every_ast_node_carries_its_span` (construct one
  of each statement and assert `span.start < span.end`)
- [X] T010 `crates/chsql/src/parser/mod.rs`: recursive-descent entry, top-level `;` split, stop
  rules that always name the clause, and `parse()` returning `Statement<StatementKind>`
- [X] T011 `crates/chsql/src/parser/stmt.rs`: `CREATE TABLE` / `DROP TABLE` / `INSERT` /
  `SELECT` for the W1 grammar; every other statement verb returns `48` naming the verb. W1 DDL
  accepts only the `index_granularity` SETTINGS key; every other key is `36 BAD_ARGUMENTS` naming
  the key (M10)
- [X] T012 `crates/chsql/src/parser/expr.rs`: Pratt parser for `or/and/not/predicate/additive/
  multiplicative/unary/primary`, `BETWEEN`, `IN`, parentheses, and qualified names (3-part names
  `48`); `crates/chsql/src/parser/types.rs`: the 13 W1 `type-name` productions and the verbatim
  `48` refusals for every excluded type. The typed SETTINGS parser accepts only
  `index_granularity`; any other key is `36 BAD_ARGUMENTS` naming the key (M10)

**Checkpoint**: `cargo test -p spacestorage-chsql` is green; `parse_matrix` proves the accept/refuse
table, not a sample of it.

---

## Phase 3: W0 Foundational — semantic analysis and lowering

**Purpose**: resolve names and types against a `ColumnarTableInfo` and lower into the one IR. This
crate never reads storage (FR-CH-027); the caller supplies the descriptor.

### Tests first

- [X] T013 Write `crates/chsql/tests/sema_matrix.rs`: `sema_matrix` asserts unknown column `47`,
  unknown table `60`, unknown database `81`, incompatible comparison `53`, every integer-domain
  overflow `36` at `MIN-1`/`MAX+1`, `FixedString(N)` pad and overflow `36`, `Float64` in
  `ORDER BY`/`PRIMARY KEY` `36`, `PARTITION BY` on a non-date column `53`, duplicate column `36`,
  omitted non-defaulted `INSERT` column `36`, duplicate `INSERT` column `36`, `OFFSET` without
  `LIMIT` `36`, unknown setting `36`, and `spacestorage_read_consistency` outside
  `local|quorum|current_replica` `36`
- [X] T014 Write `crates/chsql/tests/lower_matrix.rs`: one case per row of
  `contracts/ir-lowering.md` §2, asserting the **exact node tree** (not a rendered string),
  including `ORDER BY` on a non-projected column producing `Limit → Sort → Project` with the sort
  key added to `Scan.projection`, and `INSERT … SELECT` lowering to `Insert{ input: Project{ Scan } }`

### Implementation

- [X] T015 `crates/chsql/src/sema.rs`: `bind(statement, descriptor, namespace, database) ->
  BoundStatement`; emits `BoundKind`/`BoundExpr`, `referenced_columns` sorted and deduped, and
  converts `Literal` to a typed value that already fits the target domain; no `unwrap` on user input
- [X] T016 `crates/chsql/src/lower.rs`: `lower(BoundStatement) -> RelationalPlan`; `BETWEEN`/`IN`
  expand to `Binary` nodes as the contract's table says; `Ddl` carries `ColumnarTableInfo`;
  the five declared-but-unimplemented nodes are refused `48` naming the construct
- [X] T042 (moved from Phase 7) `crates/chsql/src/lib.rs`: freeze the public API to `parse`,
  `sema::bind`, `lower::lower`, `ClickHouseError` and `refusal` constants, now that the front end
  is complete; in-file test `public_api_is_only_parse_bind_lower_and_error` (a doc-comment compile
  fence plus a `pub use` inventory assertion)

**Checkpoint**: `cargo test -p spacestorage-chsql` green; every lowering case asserts structure.

---

## Phase 4: W0 Foundational — the one IR in `crates/query` (US9 boundary)

**Purpose**: the additive surface that makes the front end executable without a second planner.
Nothing here changes an existing variant's meaning or adds a dependency edge into `chsql`/`columnar`.

- [X] T017 `crates/query/src/columnar_ir.rs`: `ColumnarTableInfo`, `ColumnDef`,
  `PartitionSpec`, `TableSource`, `SystemTable`, `ReadConsistency`, `ColumnarPrune`,
  `PredicateRange`, `Bound`, `OutputFormat`, and `analyze(&RelationalPlan, &ColumnarTableInfo)`.
  In-file tests: `analyze_produces_partition_and_key_ranges` (table `ORDER BY (d, id)`,
  `WHERE d >= '2026-01-01'`), `partition_pruned_false_is_not_the_same_as_all_pruned`, and
  `prune_read_columns_is_the_union_of_referenced_ordinals`
- [X] T018 [P] `crates/query/src/relational.rs`: `IR_VERSION = 1`, `RelationalPlan`, all 13
  `RelationalNode`s, `Expr`, `ColumnRef`, `LiteralValue`, `Projection`, `SortKey`, `TableTarget`.
  In-file test `relational_plan_is_pure_data_and_round_trips` (serde JSON round-trip; a compile-time
  `Send + Sync + 'static` assertion; no field holds a handle)
- [X] T019 `crates/query/src/request.rs`: add `LogicalRequest::Relational(Box<RelationalPlan>)` and
  explicit arms for `request_datatype` (`Some("columnar_table")`), `request_usage` (projected rows
  for a read, literal bytes for an insert) and `consumes_ops` (`true`). In-file test
  `relational_request_reports_columnar_datatype_and_usage`
- [X] T020 `crates/query/src/planner.rs`: `EngineKind::{ColumnarScan, ColumnarInsert, ColumnarDdl}`,
  `PhysicalPlan.columnar: Option<ColumnarPrune>` with `#[serde(default)]`,
  `plan()` calling `columnar_prune` once, and `plan_is_spillable == false` for `ColumnarScan`.
  In-file tests `columnar_task_selection_follows_the_root_node` and
  `old_serialized_physical_plan_without_columnar_field_parses`
- [X] T021 `crates/query/src/capability.rs`: `ColumnarCatalog`, `ColumnarCapability`,
  `ColumnarOps`, `SharedColumnarOps`, `ColumnarExec`, `ColumnarOp`, `ColumnarResult`, `ColumnMeta`,
  `ColumnBatch`, `EncodedColumn`. In-file test
  `capability_absent_is_not_supported_by_type` (`ExecError::NotSupportedByType { ty:
  "columnar_table" }`, never a silent empty result)
- [X] T022 `crates/query/src/engine.rs`: `PlannerEngine::{columnar, with_columnar_capability,
  with_shared_admission, execute_relational, execute_relational_typed}`, and the extracted private
  `prepare`/`finish` so the relational path reuses plan → datatype/authz → quota → schedule →
  deadline exactly once. In-file tests `prepare_runs_once_per_relational_statement` and
  `relational_path_shares_the_admission_controller`
- [X] T023 `crates/query/src/local.rs`: `LocalEngine::execute` returns
  `NotSupported("relational:execute_async")` for `LogicalRequest::Relational`; in-file test
  `relational_on_the_sync_executor_is_a_wiring_bug`
- [X] T024 [P] `crates/types/src/schema.rs`: additive `ValueDomain::{Int8, Int16, Uint8, Uint16,
  Uint32, Date, DateTime, FixedString { len: u32 }}`; in-file test
  `columnar_domains_have_stable_report_names` pins every new domain's report spelling. No `_ =>`
  arm anywhere
- [X] T025 `crates/types/src/lib.rs`: `L3Model::ColumnarTable` with `machine_name() ==
  "columnar_table"`, `display_name() == "Columnar Table"`, reversible `parse`,
  `schema_required()`, `snapshot_capable()`, and **not** in `first_binary_creatable()`. In-file test
  `columnar_l3_model_names_round_trip_and_is_not_first_binary`
- [X] T026 `crates/types/src/columnar_inventory.rs` + `ContainerCatalog::register_columnar_extension`
  in `crates/types/src/catalog.rs`, reusing the `mergetree` L0 descriptor. In-file test
  `register_columnar_extension_is_additive` (baseline descriptor count and
  `TypeCatalog::first_binary()` byte-identical to before)
- [X] T027 `crates/timeseries/src/model/sample.rs`: add the eight explicit `domain_name` arms
  (`Int8`, `Int16`, `Uint8`, `Uint16`, `Uint32`, `Date`, `DateTime`, `FixedString`), no wildcard;
  in-file test `domain_name_covers_every_columnar_domain`

**Checkpoint**: `cargo test -p spacestorage-query -p spacestorage-types -p spacestorage-timeseries`
green; `crates/query` still has no dependency on `chsql`/`columnar`.

---

## Phase 5: W0 Foundational — columnar type skeleton and key encoding

**Purpose**: fix the on-disk vocabulary at W0 (types + pure byte logic, no I/O) so W1 adds no
format rename. Owner: `contracts/part-format.md` §5–§9.

- [X] T028 [P] `crates/columnar/Cargo.toml` + `crates/columnar/src/lib.rs` (module skeleton) and
  `crates/columnar/src/part/mod.rs` types `PartMeta`, `GranuleMeta`, `Mark`, `ColumnSummary`,
  `PartState`. In-file test `part_states_form_the_documented_transition_graph`
  (`Writing → Durable → Obsolete`, no other transition legal)
- [X] T029 `crates/columnar/src/index/key.rs`: order-preserving key encoding/decoding for every
  W1 domain (big-endian integers, sign-bit flip, string `0x00 → 0x00 0xFF` terminator,
  `FixedString(N)` fixed width, no `Float64`). In-file tests
  `key_encoding_is_order_preserving_for_every_w1_domain` and
  `string_key_with_embedded_nul_sorts_and_round_trips`
- [X] T030 `crates/columnar/src/index/minmax.rs`: the safe-domain predicate
  (`integers, dates, fixed-width, strings` prune; `Float64` and `present = 0` never prune). In-file
  test `minmax_pruning_is_safe_only_for_orderable_domains`
- [X] T031 `crates/columnar/src/manifest.rs` value types only: `Manifest`,
  `ManifestSnapshot`, `PartEntry`, version constants. In-file test
  `manifest_value_orders_parts_by_partition_level_seq`
- [X] T032 `crates/columnar/src/part/footer.rs` type constants (`CLP1`/`CLF1` magics,
  `footer_version`, `format_version`) + in-file test `part_and_footer_magic_bytes_are_frozen`
  (guards against an accidental format rename at W1)

**Checkpoint**: `cargo test -p spacestorage-columnar --lib` green; no I/O exists yet.

---

## Phase 6: W0 Foundational — feature wiring and isolation

**Purpose**: every later gate needs a feature that can be turned off. `Q2` + plan Complexity
Tracking deviation #1 (conformance forwards handler/node, not “test binaries only”).

- [X] T033 Write `crates/conformance/tests/ch_w0_wiring.rs`, test `wave0_feature_graph_is_additive`:
  asserts `release-profile`/`config` define `ch-core … ch-complete` with the documented implication
  chain, `handler-clickhouse/clickhouse` and `node/clickhouse` are optional, `spacestoraged/clickhouse`
  forwards, and `conformance` forwards each `ch-*` to handler+node with non-optional dev-deps.
  Expected to fail until T034–T038
- [X] T034 `crates/release-profile/Cargo.toml` + `crates/config/Cargo.toml`: `ch-core` … `ch-complete`
  means-chains exactly as `contracts/conformance-profiles.md` §1
- [X] T035 `crates/handler-clickhouse/Cargo.toml`: `clickhouse = ["dep:spacestorage-chsql",
  "dep:spacestorage-columnar"]` and `ch-failpoints`; `crates/node/Cargo.toml`:
  `clickhouse = ["spacestorage-handler-clickhouse/clickhouse"]`; `crates/spacestoraged/Cargo.toml`:
  `clickhouse = ["spacestorage-node/clickhouse"]`
- [X] T036 `crates/conformance/Cargo.toml`: `ch-core … ch-complete` features, non-optional
  dev-dependencies on `spacestorage-chsql`/`spacestorage-columnar`, and `ch-failpoints`
- [X] T037 `scripts/check-ch-isolation.sh`: fails if `spacestorage-chsql` or
  `spacestorage-columnar` appears in `cargo tree -p spacestorage-node -e normal` without
  `--features clickhouse`, or if `spacestorage-query` depends on either
- [X] T038 `crates/config/src/model.rs` + validator: the `clickhouse { enabled, wal_path,
  merge_interval, flush_interval (default 1s), index_granularity, max_memtable,
  max_memtable_blocks, durability, read_consistency }` block, defaults per `quickstart.md` §8,
  unknown key refused. In-file tests `clickhouse_defaults_match_quickstart` and
  `unknown_clickhouse_key_is_refused`

**Checkpoint**: `ch_w0_wiring` green; `scripts/check-ch-isolation.sh` green both ways.

---

## Phase 7: W0 Foundational — matrix tooling

**Purpose**: FR-CH-271/SC-CH-012 — the tracker must be machine-checkable before a wave can claim a
row. `ch-matrix` is a bin, not a shell script, so it runs in CI and locally.

- [X] T039 `crates/conformance/src/bin/ch-matrix.rs`: `--check` validates
  `specs/025-clickhouse-analytics/artifacts/feature-matrix.json` — unique `id`,
  `family` in the documented set, `wave` in `W0..W7`, `status` in the nine-value vocabulary,
  `reference` non-empty, `COMPLETE` requires an evidence link, 250–400 rows, and `.md`/`.json`
  parity. Unit tests in the bin: `matrix_rejects_unknown_status_and_missing_reference` and
  `matrix_rejects_duplicate_id_and_md_json_drift` (temporary fixture files)
- [X] T040 `crates/conformance/tests/ch_w0_matrix.rs`, test
  `wave0_matrix_is_consistent_and_rows_are_graded`: the binary's `--check` exits 0, every row has a
  wave, and every W0/W1 row's claimed status names a test binary that exists under
  `crates/conformance/tests/`
- [X] T041 `specs/025-clickhouse-analytics/artifacts/feature-matrix.json` (+ rendered `.md`):
  normalise every existing row to the nine-value vocabulary and fill the missing `reference`/`wave`
  so `ch-matrix --check` is green; **no status is raised** above `INVESTIGATED` in this task

**Checkpoint**: `cargo run -p spacestorage-conformance --bin ch-matrix -- --check` is green.

### W0 gate commands (M8)

Every command below is part of the W0 gate; a short run is a failure, not a pass:

```bash
cargo test -p spacestorage-chsql
cargo test -p spacestorage-columnar --lib
cargo test -p spacestorage-query
cargo test -p spacestorage-conformance --features ch-core -- wave0_
cargo run -p spacestorage-conformance --bin ch-matrix -- --check
scripts/check-ch-isolation.sh
```

---

## Phase 8: W1 — blocking-pool seam and the columnar drive

**Purpose**: fsync and CPU-heavy encode/decode must never run on a Tokio worker (constitution II,
NFR-CH-002). The seam moves to `crates/storage` so `columnar` does not depend on `timeseries`.

- [X] T043 Add `crates/storage/src/blocking.rs` with in-file tests first:
  `offload_runs_on_the_blocking_pool` (asserts a non-worker thread id) and
  `seam_log_records_site_and_duration`; the file exposes `SeamLog`, `offload`, `observe_site`
- [X] T044 Move the seam implementation from `crates/timeseries/src/blocking.rs` to
  `crates/storage/src/blocking.rs`; make the timeseries file a thin `pub use` re-export. Regression
  test `crates/timeseries/tests/blocking_compat.rs::timeseries_blocking_path_is_unchanged`
- [X] T045 `crates/storage/tests/columnar_drive.rs`, test
  `columnar_drive_opens_with_drive_id_and_group_commit`: one `DriveWal` with
  `drive_id = "columnar"`, `append_pending`/`flush_pending`/`await_durable` behaviour unchanged,
  no public `crates/storage` API change (assert the existing function signatures still compile)
- [X] T046 Only if T045 fails: add the narrow accessor the columnar engine needs in
  `crates/storage/src/wal/mod.rs` (open-by-drive-id / durable-hook handle). If T045 passes this task
  is closed with a comment naming the test — no speculative API

**Checkpoint**: seam tests green; `cargo test -p spacestorage-storage -p spacestorage-timeseries`.

---

## Phase 9: W1 — immutable parts (US1)

**Purpose**: `CLP1` part = header + per-granule per-column `SSB1` blocks + granule table + sparse key
index + marks + summaries + `CLF1` footer. Immutable once published (FR-CH-064–070, 087, 089).

### Tests first

- [X] T047 `crates/columnar/src/part/footer.rs` tests:
  `footer_round_trips_and_validates_in_the_documented_order`,
  `corrupt_footer_crc_and_unknown_format_version_quarantine`, and
  `section_offsets_must_be_monotonic_and_inside_the_file`
- [X] T048 `crates/columnar/src/part/writer.rs` tests:
  `part_round_trips_every_w1_domain_at_granule_boundaries` (rows `1`, `G-1`, `G`, `G+1` for all 13
  domains), `golden_two_granule_part_bytes` (hex fixture for header → blocks → marks → footer),
  `writer_refuses_float64_as_a_sorting_key`, `writer_refuses_a_block_over_max_block_bytes`, and
  `writer_zero_pads_fixedstring_and_refuses_an_overlong_value`
- [X] T049 `crates/columnar/src/part/reader.rs` tests:
  `reader_decodes_only_projected_columns_and_reports_counters`,
  `corrupt_block_crc_quarantines_the_part_with_a_reason`,
  `unknown_encoding_id_is_quarantined_never_partially_served`, and
  `mark_offset_and_length_beyond_the_file_are_refused`
- [X] T050 `crates/columnar/src/index/sparse.rs` tests:
  `sparse_index_lookup_exact_low_high_missing_and_duplicate` (duplicate key across granules returns
  the last entry `<= target`) and `key_index_is_strictly_increasing_in_data_offset`
- [X] T051 `crates/columnar/src/index/minmax.rs` test
  `minmax_prunes_only_when_the_range_is_fully_outside_and_the_domain_is_safe` (includes
  `Float64 → present = 0`, `Nullable` absent in W1, and a string key)

### Implementation

- [X] T052 `crates/columnar/src/part/footer.rs`: encode/decode + the seven-step validation order of
  `contracts/part-format.md` §10; any failure returns a quarantine reason, never a best-effort read
- [X] T053 `crates/columnar/src/part/writer.rs`: write path of §12.1 on the blocking seam
  (`crates/storage::blocking::offload`) — build blocks per granule, record marks/summaries, footer
  CRC, `fsync`, `rename .tmp → .part`, `fsync dir`; `PartWriterConfig { cipher:
  Option<SharedPartCipher>, .. }` exists from day one and W1 passes `None`
- [X] T054 `crates/columnar/src/part/reader.rs`: read path of §12.2 — validate, binary-search the key
  index, skip by summary, slice only projected marks, verify `SSB1` CRC, decode to `ColumnBatch`
- [X] T055 `crates/columnar/src/index/sparse.rs`: footer array build + `partition_point` lookup
- [X] T056 `crates/columnar/src/index/minmax.rs`: per-granule summary build + the pruning predicate
- [X] T057 `crates/columnar/src/part/mod.rs`: `Part` handle, `PartState` transitions, and the
  immutability guard (`&mut` never exposed for a `Durable` part); in-file test
  `durable_part_bytes_are_never_rewritten`

**Checkpoint**: `cargo test -p spacestorage-columnar --lib` green; golden bytes are frozen.

---

## Phase 10: W1 — WAL payload and bounded memtable (S0–S4)

**Purpose**: one durable record per parsed block, one bounded buffer per table. Ack only after
`fdatasync` (Q4/A).

- [X] T058 `crates/columnar/src/wal.rs` tests: `ccp1_round_trips_every_record_kind` (InsertBlock,
  CreateTable, DropTable, MergeCommit),
  `ccp1_version_mismatch_quarantines_the_record_and_stops_the_table`, and
  `insert_block_plain_columns_are_the_same_codec_as_part_columns`
- [X] T059 `crates/columnar/src/wal.rs` implementation: `CCP1` envelope over `WalRecordType::Put`
  with an in-payload kind discriminator, `command_id` v7, `block_seq`, `lsn`; no change to the
  `crates/storage` public API
- [X] T060 `crates/columnar/src/memtable.rs` tests:
  `memtable_refuses_over_budget_241_before_the_block_becomes_durable`,
  `flush_drains_only_blocks_at_or_below_target_lsn`,
  `flushed_lsn_never_decreases`, and
  `a_concurrent_insert_during_flush_is_neither_lost_nor_duplicated`
- [X] T061 `crates/columnar/src/memtable.rs` implementation: `BTreeMap<block_seq, MemBlock>`,
  `max_memtable_bytes`/`max_memtable_blocks` from config, accounted **before** WAL append, the
  `Accumulating → Flushing → Accumulating` state machine, and the flush-by-age trigger
  (`flush_interval`, default 1s) owned by the same scheduler task (FR-CH-073, M7)
- [X] T062 `crates/columnar/src/engine.rs` (budget part only): per-table budget admission and the
  refusal path; in-file test `memtable_budget_is_per_table_and_refuses_241_with_observed_and_limit`
- [X] T063 `crates/columnar/src/memtable.rs`: the `TableWriteGuard` discipline — seq allocation
  under the guard, append outside, memtable insert re-takes the guard; no `parking_lot` guard held
  across `.await`. In-file test `guard_is_never_held_across_await` (a debug assertion hook)

**Checkpoint**: a block that does not fit is refused `241` before it is durable (S0 seam).

---

## Phase 11: W1 — `CLM1` manifest and atomic publication (S6–S8)

**Purpose**: the manifest is the only authority on visible parts. One generation swap, no reader
lock (FR-CH-070).

- [X] T064 `crates/columnar/src/manifest.rs` tests:
  `manifest_round_trips_sorted_parts_and_crc`,
  `manifest_rejects_a_lower_flushed_lsn_at_load`,
  `generation_is_current_plus_one_and_never_overwritten`, and
  `part_seq_is_never_reused_after_a_crash`
- [X] T065 `crates/columnar/src/manifest.rs` implementation: `CLM1` encode/decode + §2.1 validation,
  `ArcSwap<ManifestSnapshot>` live state
- [X] T066 `crates/columnar/src/manifest.rs` publication tests:
  `flush_publishes_parts_before_the_manifest_and_swaps_before_dropping_memtable` (asserts ordering
  B/C/D → F → G → H from §3.1) and
  `a_reader_pins_one_generation_for_the_whole_statement`
- [X] T067 `crates/columnar/src/manifest.rs` implementation: tmp write → `fsync` → `rename` →
  `fsync dir` → `ArcSwap::store`; a writer that lost the race re-reads and retries. Every
  write/fsync/rename step runs through `crates/storage/src/blocking.rs` (`offload`/`SeamLog`), never
  a Tokio worker (constitution II)

**Checkpoint**: kill between `manifest.tmp` and `rename` → boot loads the old generation (T072
asserts it).

---

## Phase 12: W1 — failpoints and recovery (US2, S1–S14)

**Purpose**: every acknowledged row is either in a durable WAL record or in a durable part; every
readable part is in a durable manifest. This phase is where data loss hides (plan Risk #3).

### Tests first

- [X] T068 `crates/columnar/src/failpoint.rs` tests: `failpoint_is_inert_without_the_env_variable`,
  `failpoint_fires_once_at_the_named_site`, and
  `release_build_without_ch_failpoints_has_no_hook` (cfg assertion)
- [X] T069 `crates/conformance/tests/ch_core_durability.rs`: one case per seam **S0–S14**, spawning
  a child `spacestoraged` with `SPACESTORAGE_TEST_FAILPOINT`, `kill -9`, restart, then asserting:
  no acked row lost, no row visible twice, and the table serves only after recovery. Test names
  `seam_s0_parse`, `seam_s1_append`, `seam_s2_partial_flush`, `seam_s3_after_flush_before_durable`,
  `seam_s4_after_ack_before_memtable`, `seam_s5_part_write`,
  `seam_s6_part_fsync_before_manifest`, `seam_s7_manifest_rename`,
  `seam_s8_manifest_swap_before_memtable_drop`, `seam_s9_merge_output_write`,
  `seam_s10_merge_fsync_before_commit`, `seam_s11_after_commit_before_publish`,
  `seam_s12_after_publish_before_input_delete`, `seam_s13_create_before_catalog`,
  `seam_s14_drop_before_catalog`
- [X] T070 `crates/columnar/src/recovery.rs` replay tests:
  `replay_inserts_only_blocks_above_effective_watermark`,
  `replay_is_idempotent_across_ten_restarts`,
  `duplicate_block_seq_keeps_the_lower_lsn_and_quarantines_the_higher`,
  `create_table_record_without_a_catalog_entry_recreates_the_descriptor`, and
  `drop_tombstone_wins_over_later_inserts_for_the_old_table_id`
- [X] T071 `crates/columnar/src/recovery.rs` merge-recovery tests:
  `merge_commit_with_valid_output_publishes_exactly_once` and
  `merge_commit_with_missing_or_crc_mismatched_output_is_discarded_and_replanned`
- [X] T072 `crates/columnar/src/recovery.rs` repair tests:
  `orphan_part_is_reaped_and_a_referenced_part_is_kept`,
  `bad_footer_part_moves_to_quarantine_and_the_rest_of_the_table_reads`,
  `manifest_crc_mismatch_falls_back_to_wal_and_publishes_a_repaired_generation`, and
  `watermark_above_max_part_lsn_reinserts_blocks_instead_of_losing_them`

### Implementation

- [X] T073 `crates/columnar/src/failpoint.rs`: the one-shot registry, compiled in always but firing
  only when `SPACESTORAGE_TEST_FAILPOINT` names the site; production path checks nothing outside
  `#[cfg(any(test, feature = "ch-failpoints"))]`
- [X] T074 `crates/columnar/src/recovery.rs`: WAL replay (§5) — lsn order, watermark, `block_seq`
  idempotency, `CreateTable`/`DropTable`, per-table `Degraded` state on a version mismatch
- [X] T075 `crates/columnar/src/recovery.rs`: boot sequence (§7) — validate every listed part,
  quarantine bad ones, publish a repaired generation **before ready**, reap orphans after the grace
  period, apply pending `MergeCommit`s
- [X] T076 `crates/columnar/src/recovery.rs`: watermark repair (§7.1) in both directions + the
  metrics/log line naming the reason; quarantine is a move, never a copy
- [X] T077 `crates/columnar/src/recovery.rs`: directory-name escaping (`%2F`, `%00`, `%2E%2E`) and
  the assertion that a hostile tenant/database/table name cannot escape the data root; in-file test
  `escaped_paths_are_reversible_and_cannot_escape_the_root`
- [X] T078 `crates/columnar/src/observability.rs` (or the `columnar` metric group): the six metrics
  of `contracts/manifest-and-recovery.md` §9 through `crates/observability::Registry`; in-file test
  `columnar_metric_names_and_labels_are_bounded` (tenant/table only, no query id, no SQL text)

**Checkpoint**: `ch_core_durability` green on macOS and Linux; a second restart is a no-op.

---

## Phase 13: W1 — plain `MergeTree` merge and scheduler (S9–S12)

- [X] T079 `crates/columnar/src/merge.rs` tests:
  `plain_merge_preserves_every_row_and_sorts_by_key_without_dedup`,
  `merge_policy_respects_level_and_part_count_without_unbounded_write_amplification`,
  `merge_cancel_deletes_partial_output_and_leaves_inputs_untouched`, and
  `merge_is_admission_controlled_and_visible_while_running`
- [X] T080 `crates/columnar/src/merge.rs`: plan/commit/publication per §3.2 — output `.tmp` →
  fsync → rename → dir fsync → durable `MergeCommit` (S10/S11) → new generation → swap → delete
  inputs (S12). Every write/fsync/rename/sort runs on `crates/storage/src/blocking.rs`
  (`offload`/`SeamLog`)
- [X] T081 `crates/columnar/src/merge.rs`: durable job record + idempotent re-plan from active
  inputs after a crash; in-file test `a_crash_after_commit_replans_from_inputs_not_from_scratch`
- [X] T082 `crates/columnar/src/merge.rs`: the one bounded scheduler task per node — fixed interval
  from config, `CancellationToken`, admission per job, drain hook; in-file test
  `scheduler_drains_within_the_deadline_on_shutdown`

**Checkpoint**: merge correctness for all 13 domains; no duplicate rows after restart.

---

## Phase 14: W1 — relational read path (US1)

**Purpose**: mark-driven scan with partition/primary-key/minmax pruning, typed predicates,
projection, bounded sort (top-N), `LIMIT/OFFSET`. No aggregation, joins or windows.

### Tests first

- [X] T083 `crates/conformance/tests/ch_core_select.rs`: `select_projection_order_and_aliases`,
  `where_comparisons_and_boolean_and_between_and_in`,
  `order_by_asc_desc_and_float64_total_cmp`, `limit_offset_and_empty_result`,
  `filter_on_a_non_key_column_does_not_prune`, and
  `result_type_names_match_clickhouse_spelling`
- [X] T084 `crates/columnar/src/exec/scan.rs` tests:
  `scan_prunes_partitions_granules_and_minmax_and_reports_counters` (asserts
  `parts_read`/`granules_read`/`rows_read`/`bytes_read`) and
  `scan_decodes_only_projected_columns`
- [X] T085 `crates/columnar/src/exec/filter.rs` tests:
  `filter_evaluates_typed_predicates_without_coercing` and
  `filter_refuses_a_lossy_comparison_53`
- [X] T086 `crates/columnar/src/exec/project.rs` test
  `project_preserves_projection_order_aliases_and_duplicate_columns`
- [X] T087 `crates/columnar/src/exec/sort.rs` tests:
  `sort_topn_honours_order_by_limit_with_bounded_memory`,
  `sort_over_the_admitted_budget_refuses_241_with_observed_and_limit`, and
  `sort_is_deterministic_for_equal_keys`
- [X] T088 `crates/columnar/src/exec/mod.rs` tests:
  `exec_refuses_a_declared_but_unimplemented_node_48` and
  `cancel_stops_a_scan_within_the_deadline_and_releases_the_slot`

### Implementation

- [X] T089 `crates/columnar/src/exec/scan.rs`: `ReadSnapshot` pin, partition → key-range → summary
  pruning, mark-driven decode, counters
- [X] T090 `crates/columnar/src/exec/filter.rs`: typed predicate evaluation over `ColumnBatch`;
  comparison widening only where `sema` allowed it
- [X] T091 `crates/columnar/src/exec/project.rs`: projection by ordinal, alias names on
  `ColumnMeta`
- [X] T092 `crates/columnar/src/exec/sort.rs`: bounded in-memory sort + top-N for
  `ORDER BY … LIMIT`; over-budget `241` (no spill in W1)
- [X] T093 `crates/columnar/src/exec/limit.rs`: `LIMIT`/`OFFSET`, early termination only when the
  plan permits; in-file test `limit_stops_the_scan_before_the_last_granule`
- [X] T094 `crates/columnar/src/exec/mod.rs`: operator dispatch, cancellation propagation, snapshot
  lifetime, and the `${parts,granules,rows,bytes}_read` counters on `ColumnarResult`
- [X] T095 `crates/query/src/columnar_ir.rs`: make `analyze` the only producer of
  `ColumnarPrune` (executor never re-derives it); in-file test
  `executor_uses_the_prune_from_the_physical_plan`

**Checkpoint**: `ch_core_select` green; counters prove pruning, not comments.

---

## Phase 15: W1 — insert and DDL (US1, US2)

**Purpose**: the per-block durability contract (Q4) and catalog-atomic DDL (S13/S14).

### Tests first

- [X] T096 `crates/conformance/tests/ch_core_ddl.rs`: `create_drop_and_if_exists_matrix`,
  `every_w1_type_accepted_and_every_other_type_refused_by_name`,
  `duplicate_column_and_bad_fixedstring_length_refused`,
  `order_by_prefix_rules_and_primary_key_not_a_prefix_36`,
  `recreate_after_drop_gets_a_new_table_id`, and
  `create_if_not_exists_keeps_the_first_schema`
- [X] T097 `crates/conformance/tests/ch_core_insert.rs`:
  `insert_values_and_insert_select_round_trip_all_13_types`,
  `block_split_at_index_granularity`, `column_list_defaults_and_width_mismatch`,
  `ack_happens_only_after_group_commit_fdatasync` (S3 failpoint),
  `retry_after_a_lost_ack_may_duplicate_and_is_documented`, and
  `memtable_budget_refuses_241_before_durability`
- [X] T098 `crates/columnar/src/exec/insert.rs` tests:
  `insert_values_splits_blocks_at_granularity`,
  `insert_width_mismatch_is_62_and_missing_non_default_column_is_36`, and
  `insert_default_literal_is_applied`
- [X] T099 `crates/columnar/src/exec/insert.rs` `INSERT … SELECT` tests:
  `insert_select_acks_per_produced_block_and_preserves_order` and
  `a_failed_block_leaves_no_partially_visible_block`

### Implementation

- [X] T100 `crates/columnar/src/exec/insert.rs` (`VALUES`): allocate `block_seq` under the guard →
  memory admission → `append_pending` → `flush_pending` → `await_durable` (S1–S3) → memtable insert
  (S4) → ack. Never fsync on a worker
- [X] T101 `crates/columnar/src/exec/insert.rs` (`INSERT … SELECT`): pull blocks from the plan,
  ack per produced block, whole-statement cancel leaves durable complete blocks only
- [X] T102 `crates/columnar/src/exec/ddl.rs`: `CREATE` = validate → `CCP1 CreateTable` durable (S13)
  → catalog create → `append_definition` → ack; `DROP` = tombstone (S14) → catalog drop →
  best-effort directory removal → ack
- [X] T103 `crates/columnar/src/catalog.rs`: descriptor registry over `TypeCatalog`/
  `ContainerCatalog`, tenant-scoped lookup where a foreign descriptor is indistinguishable from
  “not found” `60`; in-file test `cross_tenant_descriptor_is_unknown_not_forbidden`

**Checkpoint**: `ch_core_ddl` + `ch_core_insert` green; acknowledged rows survive `kill -9`.

---

## Phase 16: W1 — live `system.tables|columns|parts|merges` (US7)

- [X] T104 `crates/columnar/src/system.rs` tests:
  `system_tables_and_columns_reflect_live_catalog`,
  `system_parts_reflects_the_manifest_not_the_directory`,
  `system_parts_reports_a_quarantined_row`,
  `system_merges_removes_the_row_when_the_merge_ends`, and
  `unbacked_and_unknown_system_tables_refuse_48_60_never_an_empty_success`
- [X] T105 `crates/columnar/src/system.rs`: the four synthetic `ColumnarTableInfo` descriptors over
  live state (no synthetic rows) with the exact columns of `contracts/wire-refusals.md` §6.1 (L6)
- [X] T106 `crates/columnar/src/exec/scan.rs`: `TableSource::System` path through the same scan and
  counters; in-file test `system_scan_uses_the_same_prune_and_counter_path`; decode runs on
  `crates/storage/src/blocking.rs` (`offload`/`SeamLog`)
- [X] T107 `crates/conformance/tests/ch_core_system.rs`:
  `system_tables_reflect_create_insert_flush_merge_in_order`,
  `system_zookeeper_and_every_w4_w5_name_refuse_by_name`, and
  `cross_tenant_system_query_returns_nothing`
- [X] T108 `crates/columnar/src/system.rs`: tenant filtering on every row and no row for a table
  with no manifest (`parts = 0`, never a fabricated part)

**Checkpoint**: `ch_core_system` green; no fabricated row exists.

---

## Phase 17: W1 — output formats (US8 subset)

**Purpose**: Native / RowBinary / CSV / TSV / JSONEachRow with bounded streaming. Format code lives
in `columnar::format`; handlers only choose it (R11).

- [X] T109 `crates/conformance/tests/ch_core_formats.rs`:
  `all_five_formats_round_trip_all_13_types`, `csv_tsv_escaping_matrix`,
  `jsoneachrow_number_date_and_utf8_representation`, `empty_result_has_the_right_shape`, and
  `unknown_format_refuses_48_before_the_first_row`
- [X] T110 `crates/columnar/src/format/native.rs` tests:
  `native_block_round_trips_all_13_types` and
  `native_bytes_decode_with_an_independent_reader` (the test implements its own varint/reader; it
  must not call the encoder's helpers)
- [X] T111 `crates/columnar/src/format/native.rs`: Data block body per
  `contracts/wire-refusals.md` §4, one block per granule, projection order; encoding runs through
  `crates/storage/src/blocking.rs` (`offload`/`SeamLog`)
- [X] T112 `crates/columnar/src/format/rowbinary.rs` tests:
  `rowbinary_round_trips_all_13_types_row_major`
- [X] T113 `crates/columnar/src/format/rowbinary.rs`: concatenated row-major values, no counts
- [X] T114 `crates/columnar/src/format/csv.rs` tests:
  `csv_quotes_and_escapes_per_rfc4180` and `csv_date_and_datetime_are_text`
- [X] T115 `crates/columnar/src/format/tsv.rs` tests:
  `tsv_escapes_tab_newline_and_backslash` and `tsv_floats_are_shortest_round_trip`
- [X] T116 `crates/columnar/src/format/jsoneachrow.rs` tests:
  `jsoneachrow_numbers_dates_and_projection_order` and
  `jsoneachrow_refuses_invalid_utf8_rather_than_lossy_replacement`
- [X] T117 `crates/columnar/src/format/{csv,tsv,jsoneachrow}.rs`: the three streaming row encoders
  with a bounded `max_format_buffer_bytes` (default 1 MiB), flushing when full; CPU-heavy encoding
  runs on `crates/storage/src/blocking.rs` (`offload`/`SeamLog`)
- [X] T118 `crates/columnar/src/format/mod.rs` tests:
  `format_buffer_is_bounded_and_flushes_at_the_limit` and
  `cancel_and_client_disconnect_stop_format_production_promptly`

**Checkpoint**: `ch_core_formats` green; format bytes match the documented contract.

---

## Phase 18: W1 — wire: native and HTTP (US1 on the wire)

**Purpose**: kill the two existing wire defects — the extra varint in Hello
(`crates/handler-clickhouse/src/native.rs:270-280`) and the off-by-one Data/Progress packet ids
(`native.rs:300-335`) — and make the HTTP error path carry `X-ClickHouse-Exception-Code`
(`http.rs:305-320`). Handler frames bytes only; it never types, plans or executes.

- [X] T119 `crates/conformance/tests/ch_core_wire.rs` (live sockets):
  `hello_bytes_match_the_documented_field_order` (golden hex, revision 54460),
  `native_data_exception_endofstream_packet_ids_are_1_2_5`,
  `same_statement_over_native_and_http_returns_the_same_rows`,
  `auth_and_tenant_errors_are_clickhouse_packets`, and
  `http_exception_code_header_matches_the_native_code`
- [X] T120 `crates/handler-clickhouse/src/chsql_bridge.rs` in-file tests:
  `bridge_parses_binds_lowers_and_plans_exactly_once` (a counting fake `ColumnarOps`) and
  `bridge_never_executes_and_never_reads_storage`
- [X] T121 `crates/handler-clickhouse/src/chsql_bridge.rs`: `SessionState ↔ chsql ↔ ColumnarOps`;
  one `PlannerEngine` per session with the shared admission controller (replaces per-statement
  construction at `dispatch.rs:180-190`)
- [X] T122 `crates/handler-clickhouse/src/native.rs` in-file tests:
  `hello_has_no_extra_varint_and_the_documented_field_order`,
  `data_packet_id_is_1_and_exception_is_2`, and
  `exception_packet_has_code_name_and_an_empty_stack_trace`
- [X] T123 `crates/handler-clickhouse/src/native.rs`: fix Hello/revision, packet ids, server-side
  `Data`/`Exception`/`EndOfStream`, `Ping → Pong`, `Cancel` before execution, and the named `48`
  refusal for non-zero native compression
- [X] T124 `crates/handler-clickhouse/src/http.rs` in-file tests:
  `http_success_status_headers_and_body_per_format`,
  `http_error_sets_status_500_and_the_exception_code_header`,
  `http_default_format_is_tsv_and_unknown_format_is_48`, and
  `http_native_and_rowbinary_bodies_are_byte_identical_to_the_encoder`
- [X] T125 `crates/handler-clickhouse/src/http.rs`: `write_http(&[u8], content_type)`,
  `default_format`, `query`/body precedence, `X-ClickHouse-Summary`, and the `INSERT`/`CREATE`
  empty-body success
- [X] T126 `crates/handler-clickhouse/src/sql.rs` in-file test
  `clickhouse_statements_never_reach_the_starts_with_classifier`: a property test over the W1
  grammar plus every refusal row, asserting `chsql` is never reached via `starts_with`/`contains`;
  `classify_timeseries` is consulted **first** and returns `None` for every non-`021` statement,
  so `021` time-series `MergeTree` statements are still claimed by `021` and never enter the
  ClickHouse path; the `starts_with`/`contains("MERGETREE")` block at `sql.rs:220-235` is removed
  for ClickHouse statements (C4)
- [X] T127 `crates/handler-clickhouse/src/dispatch.rs` in-file test
  `one_planner_engine_per_session_and_shared_admission`: N+1 concurrent statements hit `202`, and a
  merge holds a slot (plan Risk #2)
- [X] T128 `crates/handler-clickhouse/src/http.rs`: statement-scoped
  `spacestorage_read_consistency` + `select_sequential_consistency` alias validation (`36` unknown,
  `159` unsatisfiable), never a silent downgrade; in-file test
  `read_consistency_setting_is_validated_and_quorum_on_one_replica_succeeds`

**Checkpoint**: `ch_core_wire` green on both ports against a fresh process.

---

## Phase 19: W1 — engine, node and config

- [X] T129 `crates/columnar/src/engine.rs` tests:
  `engine_implements_columnar_catalog_and_ops`,
  `engine_shares_the_node_admission_controller_with_every_statement`, and
  `engine_exposes_the_merge_scheduler_handle_and_metrics`
- [X] T130 `crates/columnar/src/engine.rs`: `ColumnarEngine` wiring both capability traits, budget,
  metrics, scheduler handle, and `SharedColumnarOps`
- [X] T131 `crates/node/src/lifecycle.rs` tests:
  `columnar_recovery_completes_before_node_ready` and
  `a_degraded_table_is_not_served_and_says_so`
- [X] T132 `crates/node/src/lifecycle.rs`: open the `columnar` drive, run recovery in
  `restore_storage` before `NodeState::Ready`, inject the engine; failure is a named refusal, never
  a panic
- [X] T133 `crates/node/src/lib.rs` in-file test:
  `handler_receives_the_shared_columnar_ops_and_admission_controller`
- [X] T134 `crates/node/src/lib.rs` + `crates/spacestoraged/src/main.rs`: build the engine once and
  pass it to both ClickHouse handlers; with the feature off, no engine is built
- [X] T135 `crates/config/src/model.rs` in-file test `per_statement_durability_still_acks_only_after_
  fdatasync` (a config-only change; the ack contract is not weakened)

**Checkpoint**: `cargo run -p spacestoraged --features clickhouse` serves `quickstart.md` §4.

---

## Phase 20: W1 — matrix corrections, gate and non-regression (US9)

**Purpose**: make the gate and the tracker agree, and prove additivity. A wave gate is run **twice**
— with the wave's `ch-*` feature and with the pre-existing profiles only — on the committed tree.

- [X] T136 `specs/025-clickhouse-analytics/artifacts/feature-matrix.{json,md}`: apply the wave
  corrections named in plan.md Complexity Tracking risk #5 — `CH-SYSTEM-001` `system.databases`
  W1→W2, `CH-SYSTEM-005` `system.parts_columns` W1→W2, `CH-SYSTEM-006` `system.merges` W2→W1,
  `CH-ENGINES-011` `Memory` W1→W3, `CH-ENGINES-012` `Null` W1→W3, `CH-TYPES-010` `UUID` W1→W3,
  `CH-TYPES-016` `Nullable` W1→W3, `CH-PROTO-007`/`008` native LZ4/ZSTD W1→W7 —
  **plus** `CH-SQL-026` W1→W2, `CH-SQL-036` W1→W2 with `TRUNCATE` split into its own W2 row,
  `CH-SQL-038` W1→W2, and `CH-STORAGE-009` W1→W2 (full size/age policy surface; W1 keeps the
  bounded size/age triggers). `CH-ENGINES-001`'s note becomes the explicit W1/W2/W5 split. Each row
  gets a note and a direction; raise only rows whose named test now exists (C5)
- [X] T137 `crates/conformance/tests/ch_core_gate.rs`, test
  `w1_rows_are_at_the_earned_status_and_rewaved_rows_stay_investigated`: every W1 row names an
  existing test binary; every re-waved row (the expanded C5 set, including `CH-SQL-026/036/038` and
  `CH-STORAGE-009`) is `INVESTIGATED`; `system.databases`/`system.parts_columns` refuse `48` in a
  live query; `system.merges` returns a real row during a merge
- [X] T138 `scripts/check-w1-gate.sh` + `crates/conformance/tests/ch_core_gate.rs`, test
  `w1_gate_runs_on_and_off`: the script records the exact commands from
  `contracts/conformance-profiles.md` §4 and runs them from the shell only. It sets
  `SPACESTORAGE_GATE_CHILD=1` for its child `cargo test`; the Rust test returns early as passed when
  that variable is set, so the child run never shells back out and the test never invokes
  `cargo test` itself. The Rust test shells out to the script, asserts exit 0 and that the script
  exists, then asserts `first_binary` still excludes `columnar_table`, `handlers_absent` is
  unchanged, the `017`–`024` binaries ran, and a `ts_*`/`021` regression case still passes
  (`classify_timeseries` precedence, C4). This task is the W1 gate: it is closed only on a clean
  checkout with the committed `Cargo.lock` (H3)

**Checkpoint**: W1 gate green twice; no row claims more than it earned.

---

## Phase 21: W0/W1 governance and ledger (no `CHANGELOG.md` task — main agent owns it)

- [X] T139 Amend `.specify/intent/15-compatibility-and-limits.md`: replace the ClickHouse row
  (`CREATE TABLE / INSERT / SELECT with WHERE and GROUP BY` / “Dictionaries, ClickHouse-native
  replication, ClickHouse materialized views” in MUST NOT) with the ceiling in `spec.md`
  §“Compatibility ceiling amendment (`015`)”: full documented SQL surface, product-native
  dictionaries and materialized views MUST, ClickHouse-native replication/Keeper and a second engine
  still MUST NOT, file/URL/table-function escape explicitly MUST NOT. The constitution is **not**
  amended
- [X] T140 Amend `specs/015-compatibility-and-limits/spec.md`: the same ClickHouse row and the
  MUST/MUST NOT lists in FR-001/FR-002 and the acceptance scenario at line 46, so `015` and
  `025` cannot disagree. No other protocol row changes
- [X] T141 `docs/milestones/009-full-product.md`: add an honest “ClickHouse analytics” section —
  W0/W1 status with the gate command and date, the earned matrix rows, the stated W1 limitations
  (`contracts/wire-refusals.md` §7), and W2–W7 as **not started**. Do not mark any W2+ row complete
- [X] T142 `docs/agent-context-graph.md` (+ `.json`): add the `chsql`/`columnar` nodes, the
  `clickhouse` feature edge, the W1 gate command, and the “one planner” invariant that constrains
  future waves

**Checkpoint**: `015` and `025` agree; the ledger says exactly what shipped.

---

## Phase 22: W2 — SQL breadth and background work (gate `ch-analytics`)

**Purpose**: everything `contracts/chsql-ast.md` §3.1 refuses today becomes a real plan node, with
aggregation, joins and windows executed by `crates/query` + `columnar`. US1's `GROUP BY`/`HAVING`,
window and `INNER JOIN` acceptance lands here.

**Gate**: `cargo test -p spacestorage-conformance --features ch-analytics`, run **twice** (on and
off). *Decompose to file granularity when the W1 gate is green.*

- [ ] T143 [W2] Hash aggregation baseline — count/sum/avg/min/max/any/anyLast/uniq/groupArray/
  argMin/argMax and the `-If`/`-Array` combinator skeleton; `Nullable` and composite group keys;
  `Columnar` side `crates/columnar/src/exec/aggregate.rs`. Scope: FR-CH-009/107. Gate test in
  `ch_analytics_aggregate.rs`
- [ ] T144 [W2] Parallel + two-stage/distributed aggregation merging partial states (`AVG`, `uniq*`,
  quantile, `AggregateFunction` states). Scope: FR-CH-108/109. Gate `ch_analytics_aggregate`
- [ ] T145 [W2] External aggregation spill under the memory limit with cleanup on success, error and
  cancellation. Scope: FR-CH-110/242/244. Gate `ch_analytics_spill.rs`
- [ ] T146 [W2] External sort: spill runs, merge, top-N, `LIMIT WITH TIES`/`OFFSET`. Scope:
  FR-CH-111/117. Gate `ch_analytics_sort.rs`
- [ ] T147 [W2] Join execution: hash + partial merge, algorithm choice by size/order, `INNER`/
  `LEFT`/`RIGHT`/`FULL`/`CROSS`/`SEMI`/`ANTI`/`ASOF`, `GLOBAL` semantics. Scope: FR-CH-012/112.
  Gate `ch_analytics_join.rs`
- [ ] T148 [W2] Subquery decorrelation (scalar + `IN`), `EXISTS`, and the documented fallback for an
  undecorrelatable subquery. Scope: FR-CH-030/123. Gate `ch_analytics_subquery.rs`
- [ ] T149 [W2] Window execution: `PARTITION BY`/`ORDER BY`/frames and the documented function set
  with peer/frame semantics and bounded memory. Scope: FR-CH-011/122/179. Gate
  `ch_analytics_window.rs`
- [ ] T150 [W2] `WITH` CTEs, `UNION ALL|DISTINCT`, `SetOp` execution, and recursive CTE refused by
  name. Scope: FR-CH-008. Gate `ch_analytics_setop.rs`
- [ ] T151 [W2] `PREWHERE` before `WHERE` and `ARRAY JOIN` with correct multiplicity and alias
  scope. Scope: FR-CH-120/121. Gate `ch_analytics_prewhere_array.rs`
- [ ] T152 [W2] `FINAL`, `SAMPLE BY`, `DISTINCT`, `GROUP BY ROLLUP/CUBE/TOTALS`, `COLUMNS(...)`/
  `* EXCEPT`/`* REPLACE`, and the remaining `SELECT`/`ORDER BY` forms. Scope: FR-CH-007/010/118/119.
  Gate `ch_analytics_select.rs`
- [ ] T153 [W2] Optimizer rules in one place — constant folding, predicate/projection/partition/PK/
  granule/limit pushdown, redundant-sort elimination — each with a “plan changed, result identical”
  test; cost-based 3-way join reorder with a disable setting. Scope: FR-CH-029/031/113/114/115/116.
  Gate `ch_analytics_optimizer.rs`
- [ ] T154 [W2] `EXPLAIN AST|SYNTAX|PLAN|PIPELINE|ESTIMATE` from the **executed** physical plan plus
  the real query profile; an unexecutable query refuses the same way. Scope: FR-CH-018/033/037.
  Gate `ch_analytics_explain.rs`
- [ ] T155 [W2] Durable, resumable, idempotent mutations (command id + part-level completion record)
  and real `is_done`/`parts_to_do`/failure reason. Scope: FR-CH-080/081. Gate
  `ch_analytics_mutations.rs`; seams S9–S12 reused
- [ ] T156 [W2] TTL delete/recompress/move-to-volume against the declared time column and timezone,
  with a consistent snapshot for a concurrent reader. Scope: FR-CH-082. Gate `ch_analytics_ttl.rs`
- [ ] T157 [W2] Remaining engines: `Replacing`/`Summing`/`Aggregating`/`Collapsing`/
  `VersionedCollapsing`/`Graphite`/`Log`/`TinyLog`/`StripeLog`/`Memory`/`Null`/`Set`/`Join`/
  `Buffer`, each with its own merge/read semantics and no aliasing to `MergeTree`. Scope:
  FR-CH-092–100/103/105. Gate `ch_analytics_engines.rs`; background work reuses the one bounded
  scheduler and admission from T082 — no new thread pool (M6)
- [ ] T158 [W2] `system.query_log`, `system.part_log`, `system.processes` as real bounded logs with
  declared retention and stated restart loss. Scope: FR-CH-212/213/214. Gate
  `ch_analytics_system_logs.rs`
- [ ] T158a [W2] `RENAME TABLE` / `EXCHANGE TABLES` / `MOVE PARTITION` atomicity on the common
  catalog and durability path; a partial swap is impossible and a name collision is a named error.
  Scope: FR-CH-016/249. Gate `ch_analytics_ddl_atomic.rs`
- [ ] T158b [W2] `DESCRIBE TABLE` / `SHOW CREATE|TABLES|DATABASES|COLUMNS` / `EXISTS` over real
  catalog state, with exact ClickHouse column shapes and no fabricated rows. Scope: FR-CH-017.
  Gate `ch_analytics_describe.rs`
- [ ] T158c [W2] `SET` plus session- and statement-level SETTINGS precedence, unknown key `36`,
  and a value that is refused rather than silently clamped. Scope: FR-CH-019. Gate
  `ch_analytics_settings.rs`
- [ ] T158d [W2] Parameter binding (`{name:Type}`) through parse → bind → plan, with type
  validation and the native/HTTP bindings carrying the same values. Scope: FR-CH-021/201. Gate
  `ch_analytics_params.rs`
- [ ] T158e [W2] Multi-statement batches: split, sequential execution, per-statement result/error
  framing, and the documented stop-on-error rule; no statement text leaks across results. Scope:
  FR-CH-023. Gate `ch_analytics_batch.rs`
- [ ] T158f [W2] Partition `DETACH`/`ATTACH`/`REPLACE PARTITION`/`FETCH PARTITION` with real
  manifest and durability semantics; a missing or conflicting partition is a named error. Scope:
  FR-CH-085. Gate `ch_analytics_partitions.rs`
- [ ] T158g [W2] `spacestorage_max_result_rows` enforcement at the executor/format boundary:
  bounded memory, a named refusal (not silent truncation), admission/accounting recorded, and the
  limit visible in `system.settings`. Scope: FR-CH-240/241/256. Gate
  `ch_analytics_result_limit.rs`
- [ ] T159 [W2] Wave close: run the gate twice, advance matrix rows in
  `specs/025-clickhouse-analytics/artifacts/feature-matrix.{json,md}` to the earned rung, record
  W2 limitations and deviations in `docs/milestones/009-full-product.md`. No row above
  `COMPATIBILITY VERIFIED` without fault evidence

**Checkpoint**: US1's full query set passes; spill and mutation seams are fault-tested.

---

## Phase 23: W3 — types, functions, formats (gate `ch-types`)

**Purpose**: the full type inventory and function/format surface, with the column type *tree* as an
additive `ColumnKind` over `ValueDomain` — never a parallel hierarchy.

**Gate**: `cargo test -p spacestorage-conformance --features ch-types`, twice.
*Decompose to file granularity when the W2 gate is green.*

- [ ] T160 [W3] `Decimal32/64/128/256`: precision/scale enforcement on write, arithmetic, `CAST`,
  format; overflow is a named error, never truncation. Scope: FR-CH-042. Gate `ch_types_decimal.rs`
- [ ] T161 [W3] `Date32`, `DateTime64(p)`, timezone metadata, UTC instant storage, unknown-zone
  refusal. Scope: FR-CH-043/171. Gate `ch_types_datetime.rs`
- [ ] T162 [W3] `Enum8`/`Enum16` name/value preservation through write/read/`ALTER`/format. Scope:
  FR-CH-044. Gate `ch_types_enum.rs`
- [ ] T163 [W3] `Int128`/`Int256`, `UInt128`/`UInt256`, `Float32`, `Bool`, `UUID`, `IPv4`, `IPv6`
  and geo types: canonical text/binary/comparison across SQL, Native, RowBinary and JSON, with
  exact ClickHouse spelling. Scope: FR-CH-041/046/177/178. Gate `ch_types_scalar.rs`
- [ ] T164 [W3] `Nullable(T)` null bitmap carried through parts, merge, mutation, join, aggregate and
  every format; documented default/null semantics. Scope: FR-CH-047/060. Gate
  `ch_types_nullable.rs`; part format's `null_len` becomes non-zero (S5–S8 re-run)
- [ ] T165 [W3] `LowCardinality(T)` column metadata + dictionary encoding, declared bound and the
  promote-or-refuse rule without corrupting existing parts. Scope: FR-CH-048. Gate
  `ch_types_lowcardinality.rs`; seams S5–S8
- [ ] T166 [W3] `Array`, `Tuple`, `Map`, `Nested` as `003` data kinds with a column type tree,
  nesting depth bound, `ARRAY JOIN` consistency. Scope: FR-CH-049–052. Gate `ch_types_composite.rs`
- [ ] T167 [W3] Bounded `JSON`/`Variant`/`Dynamic`: declared max paths/types/depth, fallback
  subcolumn or refusal, visible in `system.tables`/`system.settings`. Scope: FR-CH-053/172. Gate
  `ch_types_json.rs`
- [ ] T168 [W3] `AggregateFunction`/`SimpleAggregateFunction` states storable/mergeable/readable by
  the matching function; wrong-function use refused. Scope: FR-CH-054. Gate `ch_types_aggstate.rs`
- [ ] T169 [W3] One shared type parser for DDL, `CAST`, `ARRAY JOIN`, format headers and native type
  names; exact ClickHouse spelling in results and `system.columns`. Scope: FR-CH-055/058/061. Gate
  `ch_types_parser.rs`
- [ ] T170 [W3] Implicit conversion rules for comparison, arithmetic, `UNION`, `IN`, function args;
  `CAST`/`::`/`toTypeName`/`accurateCast` with the wire's overflow errors. Scope: FR-CH-056/057.
  Gate `ch_types_cast.rs`
- [ ] T171 [W3] `ALTER … MODIFY COLUMN` compatible conversions + a documented rewrite path or a
  named refusal on non-empty data. Scope: FR-CH-062. Gate `ch_types_alter.rs`
- [ ] T172 [W3] Function registry: aggregate/quantile/statistical, array, string, date/time, math,
  conditional, encoding/hash, bitwise, IP, geo, info functions; the safe table functions
  `numbers`/`numbers_mt`/`values`/`generateRandom` under declared limits; every external table
  function refused per FR-CH-106; unknown function `46` with the name; `system.functions` lists
  exactly what exists. Scope: FR-CH-167–176/180–183/219. Gate `ch_types_functions.rs`
- [ ] T173 [W3] Remaining formats (`XML`, `Parquet`, `ORC`, `Arrow`, `Avro`, `Protobuf`, `MsgPack`)
  in a bounded documented subset or refused by name before a row is emitted; incremental `INSERT …
  FORMAT` with per-block row/column errors. Scope: FR-CH-188–195. Gate `ch_types_formats.rs`
- [ ] T174 [W3] Per-column compression codecs in DDL, recorded per block, honoured after a change;
  type introspection in `system.columns`. Scope: FR-CH-088. Gate `ch_types_codecs.rs`
- [ ] T175 [W3] Wave close: gate twice, advance
  `specs/025-clickhouse-analytics/artifacts/feature-matrix.{json,md}`, record limitations in
  `docs/milestones/009-full-product.md`

---

## Phase 24: W4 — distributed and replicated (gate `ch-cluster`)

**Purpose**: `Distributed` and `Replicated*` over the existing control plane, replication and
internode paths. No Keeper, no second consensus, no second quorum model.

**Gate**: `cargo test -p spacestorage-conformance --features ch-cluster`, twice.
*Decompose to file granularity when the W3 gate is green.*

- [ ] T176 [W4] `Distributed(cluster, db, table[, key])` → L4 composition with cluster topology
  resolved from the control plane. Scope: FR-CH-101/134. Gate `ch_cluster_distributed.rs`
- [ ] T177 [W4] Coordinator + per-shard fragments in the same IR, serializable and versioned; a
  version mismatch is a named error. Scope: FR-CH-034/038/125. Gate `ch_cluster_fragments.rs`
- [ ] T178 [W4] Remote read over `crates/internode` with tenant and grant propagation; a shard never
  executes with broader privilege. Scope: FR-CH-126/237. Gate `ch_cluster_remote_read.rs`
- [ ] T179 [W4] Remote insert per the configured insert quorum, never acking before the declared
  durability contract. Scope: FR-CH-127. Gate `ch_cluster_remote_write.rs`; seams S1–S4 per shard
- [ ] T180 [W4] Result merge: aggregate states, ordering, limit, type unification; shard schema
  mismatch refused before merging. Scope: FR-CH-128/132. Gate `ch_cluster_merge.rs`
- [ ] T181 [W4] Cancellation to every shard, retry policy per statement class, idempotent retries
  only for replicated inserts. Scope: FR-CH-129/130. Gate `ch_cluster_cancel.rs`
- [ ] T182 [W4] Partial-shard failure: fail with a named error listing shards, or an explicitly
  marked partial result; never silent truncation. Scope: FR-CH-131. Gate `ch_cluster_partial.rs`
- [ ] T183 [W4] `ReplicatedMergeTree(path, replica)` validation — path maps to a replication group,
  strict identity, conflict `36`, replica name maps to membership. Scope: FR-CH-104/154. Gate
  `ch_cluster_replicated_ddl.rs`
- [ ] T184 [W4] Immutable part transfer with checksum/integrity binding, resumable after a partial
  transfer, identity/table mismatch rejected. Scope: FR-CH-086/142/152. Gate
  `ch_cluster_part_transfer.rs`
- [ ] T185 [W4] Durable replication queue surviving restart, real `system.replication_queue`
  entries, lag measurement and catch-up. Scope: FR-CH-143/144/145/210. Gate
  `ch_cluster_queue.rs`; seam re-run
- [ ] T186 [W4] Read consistency levels `local|quorum|current_replica` mapped to product quorum;
  unsatisfiable is `159`, never a downgrade. Scope: FR-CH-148. Gate `ch_cluster_consistency.rs`
- [ ] T187 [W4] Replica health and failover through membership/consensus; split-brain surfaced,
  never last-writer-wins on parts. Scope: FR-CH-149/150/151. Gate `ch_cluster_failover.rs`
- [ ] T188 [W4] `ON CLUSTER` DDL coordinated by the control plane, idempotent, per-shard outcome in
  `system.distributed_ddl_queue`; no handler string fan-out. Scope: FR-CH-020/135/136/147. Gate
  `ch_cluster_on_cluster.rs`
- [ ] T189 [W4] `system.replicas`/`system.replication_queue`/`system.distributed_ddl_queue`/
  `system.clusters` from live state, filtered per session namespace on every row (FR-CH-231/234/268);
  a cross-tenant row resolves to nothing or `497`, never a redacted-but-present row. Scope:
  FR-CH-210/211/217. Gate `ch_cluster_system.rs`
- [ ] T190 [W4] Distributed/replication admission and accounting once per node, no double billing;
  backpressure so one slow shard cannot exhaust the coordinator. Scope: FR-CH-137/138/153. Gate
  `ch_cluster_accounting.rs`
- [ ] T191 [W4] Wave close: gate twice, advance
  `specs/025-clickhouse-analytics/artifacts/feature-matrix.{json,md}`, record limitations in
  `docs/milestones/009-full-product.md`; assert no Keeper/ZooKeeper client is linked or contacted

---

## Phase 25: W5 — views, dictionaries, system surface (gate `ch-surface`)

**Purpose**: views and dictionaries as ordinary catalog objects through the shared planner; the
remaining `system.*`; skipping indexes and projections only once the read path consults them.

**Gate**: `cargo test -p spacestorage-conformance --features ch-surface`, twice.
*Decompose to file granularity when the W4 gate is green.*

- [ ] T192 [W5] `VIEW` stored query expanding through the planner with a declared and enforced
  definer/invoker model. Scope: FR-CH-102/155. Gate `ch_surface_view.rs`
- [ ] T193 [W5] `MATERIALIZED VIEW` insert trigger through the shared planner and durability path;
  a failed trigger fails the source insert atomically; target writes idempotent per source block.
  Scope: FR-CH-156/158. Gate `ch_surface_mv_trigger.rs`; seam re-run
- [ ] T194 [W5] Refreshable materialized view on a durable schedule with admission, accounting,
  visible status and no overlapping refresh; the refresh job reuses the one bounded scheduler and
  admission from T082 — no new thread pool. Scope: FR-CH-157. Gate `ch_surface_mv_refresh.rs`
- [ ] T195 [W5] `DICTIONARY` object: source/layout/key/attributes/lifetime validated at DDL;
  unsupported sources and layouts refused by name; no silent layout substitution. Scope:
  FR-CH-159/160/161. Gate `ch_surface_dictionary_ddl.rs`
- [ ] T196 [W5] `dictGet`/`dictHas` with real data, correct defaults and hierarchy semantics; access
  authorized per dictionary/tenant (`497`). Scope: FR-CH-162/164/181. Gate
  `ch_surface_dictget.rs`
- [ ] T197 [W5] Dictionary refresh durable/atomic, last success/error in `system.dictionaries`, no
  stale-as-fresh serving. Scope: FR-CH-163/218. Gate `ch_surface_dict_refresh.rs`
- [ ] T198 [W5] Remaining `system.*`: `settings`, `functions`, `metrics`, `events`,
  `asynchronous_metrics`, `databases`, `parts_columns`, `data_skipping_indices`, `dictionaries`,
  filtered per session namespace on every row (FR-CH-231/234/268); a cross-tenant row resolves to
  nothing or `497`. Scope: FR-CH-206/215/216/219/220/221. Gate `ch_surface_system.rs`
- [ ] T199 [W5] Data-skipping indexes (`minmax`, `set`, `bloom_filter`, `tokenbf_v1`,
  `ngrambf_v1`) stored as part metadata and **consulted**; `CREATE INDEX` refuses any type the read
  path does not consult. Index builds are admitted per FR-CH-238, accounted per FR-CH-241, and
  reuse the one bounded scheduler and admission from T082 — no new thread pool (M4/M6). Scope:
  FR-CH-083. Gate `ch_surface_skipping.rs`; seams S5–S12
- [ ] T200 [W5] Projections stored as real part data and selected by the optimizer; creation
  refused until consulted. Projection builds are admitted per FR-CH-238, accounted per FR-CH-241,
  and reuse the one bounded scheduler and admission from T082 — no new thread pool (M4/M6). Scope:
  FR-CH-084. Gate `ch_surface_projection.rs`
- [ ] T201 [W5] View/dictionary lifecycle (`CREATE`/`ALTER`/`DROP`/`RENAME`) on the common catalog
  and durability path, dependencies handled or refused. Scope: FR-CH-165/166. Gate
  `ch_surface_lifecycle.rs`
- [ ] T202 [W5] `system.zookeeper` and every table with no backing state remains refused after the
  additions (no regression on the W1 refusal set). Scope: FR-CH-140/221. Gate
  `ch_surface_refusals.rs`
- [ ] T203 [W5] Wave close: gate twice, advance
  `specs/025-clickhouse-analytics/artifacts/feature-matrix.{json,md}`, record limitations in
  `docs/milestones/009-full-product.md`

---

## Phase 26: W6 — admin UI (gate `ch-ui`)

**Purpose**: every panel uses the existing `admin-ui` routing, auth and lifecycle, reads real engine
state, and is absent rather than a placeholder when there is no backend.

**Gate**: `cargo test -p spacestorage-conformance --features ch-ui`, twice.
*Decompose to file granularity when the W5 gate is green.*

- [ ] T204 [W6] Database/table/column inspection with real metadata and type details. Scope:
  FR-CH-222. Gate `ch_ui_catalog.rs`
- [ ] T205 [W6] SQL editor: highlighting, schema-aware completion, execution through the same
  handler/auth path. Scope: FR-CH-223. Gate `ch_ui_editor.rs`
- [ ] T206 [W6] Query history, plan and profile for the current user/tenant under `14` authz.
  Scope: FR-CH-224. Gate `ch_ui_history.rs`
- [ ] T207 [W6] Data browser paging/filtering/sorting/column selection through real SQL with bounded
  page sizes; insert and export through the same admission/accounting path and a supported format.
  Scope: FR-CH-225/226. Gate `ch_ui_browse.rs`
- [ ] T208 [W6] Parts, partitions and indexes inspectable with real state and authorized
  `DETACH`/`ATTACH`/`DROP`. Scope: FR-CH-227. Gate `ch_ui_parts.rs`
- [ ] T209 [W6] Views and dictionaries inspectable and manageable. Scope: FR-CH-228. Gate
  `ch_ui_views_dicts.rs`
- [ ] T210 [W6] Cluster/replica health, merges/mutations/resource usage with live state and
  authorized cancellation; system tables/settings/permissions browsable and tenant-filtered.
  Scope: FR-CH-229/230/231/232. Gate `ch_ui_operations.rs`
- [ ] T211 [W6] Parity gate: every UI action goes through the same authz/admission path as SQL; a
  panel with no backend is absent; cross-tenant UI access is `497`. Scope: FR-CH-233/235/236. Gate
  `ch_ui_authz.rs`
- [ ] T212 [W6] Wave close: gate twice, advance
  `specs/025-clickhouse-analytics/artifacts/feature-matrix.{json,md}`, record limitations in
  `docs/milestones/009-full-product.md`

---

## Phase 27: W7 — hardening, performance, compatibility (gate `ch-complete`)

**Purpose**: close the fault matrix, record a reproducible performance method and result, finish the
compatibility sweep, and keep the pre-existing product green.

**Gate**: `cargo test -p spacestorage-conformance --features ch-complete`, twice.
*Decompose to file granularity when the W6 gate is green.*

- [ ] T213 [W7] Full fault matrix across every wave's seams (S0–S14 plus W2 mutation/TTL, W3
  composite blocks, W4 transfers, W5 dictionary refresh) with no acknowledged-data loss and no
  unrecoverable state. Scope: NFR-CH-001/006, FR-CH-270. Gate `ch_complete_faults.rs`
- [ ] T214 [W7] Reproducible performance method and recorded result: workload, hardware, query set,
  metrics, or an explicit statement of what was not measured. Scope: FR-CH-277, SC-CH-014,
  NFR-CH-012. Gate `ch_complete_perf.rs`
- [ ] T215 [W7] Compatibility sweep: matrix classified implemented / partial-with-deviation /
  unsupported / not-applicable, every deviation named, `015` final consistency check. Scope:
  FR-CH-272/276/279, SC-CH-012. Gate `ch_complete_matrix.rs`
- [ ] T216 [W7] Stock-client gaps: native LZ4/ZSTD compression and the full Query frame, or a stated
  refusal with the matrix row at the honest wave. Scope: FR-CH-198, CH-PROTO-007/008. Gate
  `ch_complete_native.rs`
- [ ] T217 [W7] Cross-version upgrade: every durable artifact carries a version and refuses an
  incompatible upgrade with a named error. Scope: FR-CH-253, NFR-CH-014. Gate
  `ch_complete_upgrade.rs`
- [ ] T218 [W7] Backup/restore of analytical objects through the product mechanism or a documented
  part-level export; an unrestorable backup is a failure. Scope: FR-CH-250. Gate
  `ch_complete_backup.rs`
- [ ] T219 [W7] Health/readiness/degraded modes (read-only, replication paused, disk low), the
  authorized runbook hooks (drain, cancel all, pause merges/replication), and encryption-at-rest
  enablement with a wrong-key-fails-closed test (no plaintext fallback, no silent key rotation).
  Scope: FR-CH-089/254/255/258. Gate `ch_complete_operability.rs`
- [ ] T220 [W7] Error-taxonomy and secrets sweep: every surface maps to a code, no secret in
  `system.*`/logs/plans/errors, audit events for DDL/grants/refusals/dictionary access. Scope:
  FR-CH-246/247/257/260–268. Gate `ch_complete_errors.rs`
- [ ] T221 [W7] Known-limitations closure and final ledger: every wave's limitations resolved or
  recorded; `docs/milestones/009-full-product.md` and the context graph updated with `ch-complete`
  status. Scope: FR-CH-278. Gate `ch_complete_gate.rs`
- [ ] T222 [W7] Final gate twice: `ch-complete` green and the pre-existing `017`–`024` + first binary
  + `handlers_absent` green with `ch-*` off; advance
  `specs/025-clickhouse-analytics/artifacts/feature-matrix.{json,md}`, update
  `docs/milestones/009-full-product.md`; `CHANGELOG.md`/commit message drafted by the main agent,
  not by these tasks

---

## Dependencies & Execution Order

### Phase dependencies

- **Phase 1 (T001–T004)** — no dependency; T001 must be first so every later error names a code.
- **Phases 2–3 (T005–T016, T042)** — depend on T001; T013/T014 depend on the `query` IR types
  (T017–T018) for `BoundStatement` construction only, so `chsql` can compile against them once T017
  lands; the front end still has no storage dependency. T042 (API freeze) moved here from Phase 7.
- **Phase 4 (T017–T027)** — depends on Phase 1 only; blocks every later layer.
- **Phases 5–7 (T028–T041)** — depend on Phase 4 for `ValueDomain`/`L3Model`; Phase 6's isolation
  script depends on T028 creating the crate.
- **Phase 8 (T043–T046)** — depends on Phase 6 (crates exist) and Phase 4 (types).
- **Phases 9–13 (T047–T082)** — strictly ordered: part → WAL → manifest → recovery → merge. A later
  layer's test cannot be written meaningfully without the earlier types.
- **Phase 14 (T083–T095)** — depends on parts (Phase 9) and the manifest snapshot (Phase 11).
- **Phase 15 (T096–T103)** — depends on Phase 10 (memtable) and Phase 11 (publish).
- **Phases 16–18 (T104–T128)** — depend on Phase 14/15; the three can run in parallel across files.
- **Phase 19 (T129–T135)** — depends on Phases 14–18.
- **Phases 20–22 (T136–T142)** — Phase 20 depends on every W1 layer; Phases 21–22 depend on the W1
  gate being green.
- **W2–W7 (T143–T222 plus T158a–T158g)** — each wave starts only when the previous wave's gate is
  green on the committed tree, and each wave gate is run twice (on and off).

### Within each layer

Tests precede implementation in the same file (T005→T008, T047→T052, T060→T061, T064→T065,
T070→T074, T079→T080, T084→T089, T096/T097→T100–T102, T104→T105, T109/T110→T111, T119→T121/T123,
T129→T130, T131→T132). No task is `[X]` because it compiled.

### Parallel opportunities

- T002 (harness) depends on T001's error type; T004 depends on T003's binary. Neither carries `[P]`.
- T007 (tokens) is independent; T009 (AST) depends on T007; T011/T012 depend on T010's parser entry.
- T018 (IR data types) is independent; T017's `analyze` consumes `RelationalPlan`, so T017 follows T018.
- T024 (domains) comes first; T025 (`L3Model`) and T027 (`domain_name` arms) consume those domains.
- T028 creates the crate; T029–T031 (key, minmax, manifest) are three files that follow it. T032
  shares `part/mod.rs` with T028.
- T043 and T045 are different files; T044 depends on T043.
- T047–T051 (five test files) can be written in parallel; their implementations T052–T056 follow in
  dependency order.
- T083/T096/T097/T104/T109/T119 are six different conformance binaries and can be written in
  parallel once their public APIs exist.
- Phases 16, 17 and 18 touch different files and can be staffed in parallel after Phase 15.
- `ch-matrix --check` (T039) and the isolation script (T037) are independent.

---

## Parallel Example: W1 read-path tests

```text
Task: "ch_core_select projection/where/order/limit in crates/conformance/tests/ch_core_select.rs"
Task: "scan pruning counters in crates/columnar/src/exec/scan.rs"
Task: "filter typed predicates in crates/columnar/src/exec/filter.rs"
Task: "sort top-N and 241 in crates/columnar/src/exec/sort.rs"
```

## Parallel Example: W1 wire tests

```text
Task: "hello/packet-id/exception golden bytes in crates/handler-clickhouse/src/native.rs"
Task: "HTTP status/headers/body per format in crates/handler-clickhouse/src/http.rs"
Task: "live native+HTTP equality in crates/conformance/tests/ch_core_wire.rs"
```

---

## Implementation Strategy

### MVP = W0 → W1

W0 alone is not shippable (it stores nothing) but it is a real increment: every unsupported surface
refuses with the right code and the feature graph is off by default. W1 is the analytical MVP:
`CREATE` / `INSERT VALUES|SELECT` / `SELECT` (projection, `WHERE`, `ORDER BY`, `LIMIT`) / `DROP` on
one `MergeTree` table for 13 scalar types, durable per block, readable in five formats through both
handlers.

### Waves are gates, not milestones

A wave is done when its gate command exits 0 on a clean checkout with the committed `Cargo.lock`,
run **twice** (with the wave feature and with the pre-existing profiles only). Types compiling, a
route existing or a `system.*` table returning headers is never a pass (FR-CH-219/270).

### Honesty before completeness

- A row advances only with the evidence rung it earned (spec §“Capability status vocabulary”).
- A surface that is parsed but not consulted (skipping index, projection) is refused at creation —
  never accepted and ignored.
- W1 limitations are stated in `contracts/wire-refusals.md` §7 and repeated in the ledger; they are
  not “fixed” by widening an assertion.
- Differential ClickHouse tests are **optional/nightly** (T215 and a nightly job, never a merge
  gate). No gate may require a ClickHouse binary or container (NFR-CH-013, spec §“Differential
  testing”).

---

## Notes

- **No task creates a commit, tag or push.** The main agent drafts the commit message and appends
  `CHANGELOG.md`; W1–W7 tasks do neither.
- **No C dependency, no second executor, no Keeper client, no second catalog** in any task above.
  A task that needs one is out of order and must be re-planned.
- **Every durability task names its seam**: T060/T100 (S0–S4), T064–T067 (S6–S8), T068–T077
  (S1–S14), T080–T081 (S9–S12), T102 (S13/S14).
- **`[X]` discipline**: a task is closed by its named test passing, not by review or by “it already
  worked”.
- **Analyze findings are resolved in the owning artifacts** (2026-12-03): (a) the refusal-honesty
  citations are `FR-CH-260–268`, not `FR-CH-178/179`, across contracts; (b) the additive
  `ValueDomain`/`L3Model` changes are owned once by W0 (T024–T027) and W1 verifies rather than
  re-opens them; (c) `FR-CH-091` is earned across W1+W2+W5, and `CH-ENGINES-001` records that split
  rather than claiming W1 completeness.

---

## Requirements Coverage Matrix

`FR-CH-*` → the task or wave that owns it. A requirement is satisfied only at the status its matrix
rows have earned; a row here is placement, not evidence.

| FR range | Owner |
|---|---|
| FR-CH-001–006 (lexer, parser, AST, sema, name resolution, syntax errors) | T005–T016 |
| FR-CH-007–023 (statement surface breadth, CTEs, grouping, ordering, windows, joins, insert forms, DDL/ALTER/DROP/SHOW/EXPLAIN/SET, parameters, batching) | W2: T143–T158; **FR-CH-017 → T158b (DESCRIBE/SHOW/EXISTS)**; **FR-CH-019 → T158c (SET + SETTINGS precedence)**; **FR-CH-021 → T158d (parameter binding)**; **FR-CH-023 → T158e (multi-statement)**; FR-CH-018/019 partially W0 (T004) and W1 (parse refusal) |
| FR-CH-016/249 (RENAME/EXCHANGE/MOVE atomicity) | W2: T158a |
| FR-CH-024 (unimplemented form refused by name) | T003, T006, T011, T012, T016 |
| FR-CH-025–027 (one IR, additive nodes, no storage dependency in the front end) | T017–T019, T021, T042 |
| FR-CH-028 (physical planning) | T020, T095 |
| FR-CH-029, FR-CH-031, FR-CH-032, FR-CH-116 (optimizer rules, join reorder, plan cache, constant folding) | W2: T153 |
| FR-CH-030, FR-CH-123 (decorrelation, scalar/IN subqueries) | W2: T148 |
| FR-CH-033, FR-CH-037 (EXPLAIN/profile from the executed plan, no planner bypass) | W2: T154; FR-CH-037 also T106 (system scans are plans) |
| FR-CH-034, FR-CH-038 (shard fragments, versioned plan) | W4: T177 |
| FR-CH-035 (cancellation through every node) | T088, T094, T118; W2: T145/T146; W4: T181 |
| FR-CH-036 (admission before work) | T022, T062, T127, T129 |
| FR-CH-039 (plan nodes are pure data) | T018 |
| FR-CH-040 (legacy classifier may remain for 017–024) | T126 |
| FR-CH-041 (additive scalar domains incl. `Int128/256`, `UInt128/256`, `Float32`) | T024 (W1 subset); W3: **T163** for the rest |
| FR-CH-042–046 (Decimal, date/time+tz, Enum, FixedString, Bool/UUID/IP/geo) | W3: T160–T163; FR-CH-045 also T048/T053 |
| FR-CH-047–054 (Nullable, LowCardinality, Array/Tuple/Map/Nested, bounded JSON, agg states) | W3: T164–T168 |
| FR-CH-055–061 (shared type parser, conversions, CAST, names, binary round-trip, defaults, introspection) | T024/T027, T169–T170; FR-CH-059 also T110/T112; FR-CH-061 also T104 |
| FR-CH-062 (ALTER MODIFY COLUMN) | W3: T171 |
| FR-CH-063–070 (new columnar crate, immutability, granules/marks, per-column blocks, min/max, sparse index, naming, atomic manifest) | T028–T032, T047–T057, T064–T067 |
| FR-CH-071–075 (WAL before visibility, per-block ack, bounded buffer, batching atomicity, durable merge) | T058–T063, T079–T082, T100–T101; **FR-CH-073 size/age trigger → T038 (`flush_interval`, default 1s) + T061 (age trigger on the same scheduler)** |
| FR-CH-076–082 (merge policy, plain/Replacing/Summing/Aggregating/Collapsing merges, mutations, TTL) | T079–T081; W2: T155–T157 |
| FR-CH-083, FR-CH-084 (skipping indexes, projections consulted or refused) | W5: T199–T200 |
| FR-CH-085 (partition operations) | W2: **T158f** (DETACH/ATTACH/REPLACE/FETCH); T156/T157 cover TTL/engine neighbours |
| FR-CH-086, FR-CH-087, FR-CH-089, FR-CH-090 (part transfer framing, checksum/quarantine, encryption seam, GC) | T047–T056, T068–T077; W4: T184; W1 encryption seam only at T053; **FR-CH-089 encryption-at-rest → W7: T219 (wrong-key-fails-closed)** |
| FR-CH-088 (per-column codecs) | W3: T174 |
| FR-CH-091 (full MergeTree) | T047–T057 + T079–T082 (W1 core); W2: T152/T156; W5: T199–T200 (split — see Note c) |
| FR-CH-092, FR-CH-093, FR-CH-094, FR-CH-095, FR-CH-096, FR-CH-097, FR-CH-098, FR-CH-099, FR-CH-100, FR-CH-103, FR-CH-105 (table engines) | W2: T157; FR-CH-105 also T038, T102 |
| FR-CH-101, FR-CH-104 (Distributed, Replicated engines) | W4: T176, T183 |
| FR-CH-102 (View/MaterializedView engine) | W5: T192–T194 |
| FR-CH-106 (escape hatches refused by name) | T003, T006, T011/T012, T016 |
| FR-CH-107–112 (aggregation, parallelism, two-stage, spill, external sort, joins) | W2: T143–T147 |
| FR-CH-113–117 (pushdown, pruning, folding, LIMIT) | T084–T095; W2: T153 |
| FR-CH-118–122 (SAMPLE, FINAL, PREWHERE, ARRAY JOIN, windows) | W2: T149, T151, T152 |
| FR-CH-123/124 (subquery semantics, result shape) | W2: T148; FR-CH-124 also T083/T091 |
| FR-CH-125–138 (distributed execution) | W4: T176–T190 |
| FR-CH-139–154 (replication and cluster state) | W4: T183–T191 |
| FR-CH-155–166 (views and dictionaries) | W5: T192–T201 |
| FR-CH-167–183 (function families, unknown function) | W3: T172; **FR-CH-180 → T172 (`numbers`/`numbers_mt`/`values`/`generateRandom` under limits)**; FR-CH-183 also T003/T006 (W1 refuses all functions `46`) |
| FR-CH-184–195 (formats) | T109–T118 (five W1 formats); W3: T173 (the rest) |
| FR-CH-196–205 (protocols) | T119–T128; **FR-CH-201 parameter-binding transport → T158d**; W7: T216 (compression, stock client) |
| FR-CH-206–221 (`system.*`) | T104–T108 (tables/columns/parts/merges, `zookeeper` refusal); W2: T158; W4: T189; W5: T198/T202 |
| FR-CH-222–233 (admin UI) | W6: T204–T212 |
| **result-size limit** (`spacestorage_max_result_rows`, FR-CH-240/241/256) | W2: **T158g** |
| FR-CH-234–247 (isolation, RBAC, admission, accounting, secrets) | T021/T022 (authz+quota path), T062, T103, T107/T108, T127; W2: T158g; W5: T196/T199/T200; W7: T220 |
| FR-CH-248–259 (lifecycle, observability, operability) | T073–T078, T102, T129–T134; W2: T158a; W7: T217–T221 |
| FR-CH-260–268 (refusal honesty) | T001–T004, T016, T083; every wave's refusal tests |
| FR-CH-269–282 (waves, evidence, non-regression) | T039–T042, T136–T142, T138; each W2–W7 close task |

**Coverage note**: every FR-CH-001…282 maps to at least one concrete task or to a named W2–W7 phase
task; no FR is left to “the wave in general”.

### Non-functional requirements (NFR-CH) coverage

| NFR | Owner task(s) |
|---|---|
| NFR-CH-001 | T100, T102 |
| NFR-CH-002 | T053, T074, T111, T117 |
| NFR-CH-003 | T060, T087, T117 |
| NFR-CH-004 | T088, T094, T118 |
| NFR-CH-005 | T064–T067 |
| NFR-CH-006 | T075 |
| NFR-CH-007 | T078, T094, T130 |
| NFR-CH-008 | T107, T108, T127, T211, T220 |
| NFR-CH-009 | T215 |
| NFR-CH-010 | every test task (test-first rule) |
| NFR-CH-011 | T037, T042, T153 |
| NFR-CH-012 | T217–T221 |
| NFR-CH-013 | T215 (no ClickHouse binary in any gate) |
| NFR-CH-014 | T042 |

---

## Phase 28: Convergence

**Purpose**: close the executable `015`/compatibility and full-gate gaps found after the W1
implementation. The open W1 tasks (`T069`, `T111`, `T117`, `T119`–`T135`) and the `T136`–`T142`
governance tasks stay exactly as written; nothing below repeats them.

- [X] T223 Reconcile the `015` ClickHouse HTTP wire contract with `025` T125: in
  `crates/conformance/tests/compat_wire_handlers_complete.rs`, test
  `wire_clickhouse_http_must_and_dictionary_must_not` (assertions at lines 713 and 727), accept the
  documented no-data response shape for `CREATE TABLE`/`INSERT` — `200` with an empty body and the
  `X-ClickHouse-Summary` header — instead of the legacy `"Ok."` text, while still asserting no
  `compat_must_not`/exception for a MUST verb. Evidence: `crates/handler-clickhouse/src/http.rs:437`
  renders `ClickHouseReply::Ok` as an empty 200, so both `cargo test -p spacestorage-conformance`
  and `cargo test -p spacestorage-conformance --features ch-core` are red on this test alone.
  Traces to FR-CH-197/204/266, SC-CH-013 (`contradicts`)

- [X] T224 Take ClickHouse `DICTIONARY`, `MATERIALIZED_VIEW` and product-native `REPLICATION` out
  of the `015` MUST-NOT set in the **executable** compat matrix: `crates/compat/src/matrix.rs:1768`
  (`classify_clickhouse`), with the matching assertions in
  `crates/conformance/tests/compat_wire_handlers_complete.rs:642,690` and
  `crates/conformance/tests/compat_handlers_complete.rs:137`. ClickHouse-native/Keeper replication
  stays a named refusal; a wave that has not built the surface yet must refuse with
  `48 NOT_IMPLEMENTED` naming it, not `compat_must_not`. Traces to the `015` ceiling amendment in
  `spec.md` §“Compatibility ceiling amendment”, FR-CH-102/104/139/154/159. `T139`/`T140` amend only
  the prose and `T183`/`T192`/`T193` only the features — neither owns the classifier (`contradicts`)
  _Note (2026-12-04): the classifier split is `DICTIONARY | MATERIALIZED_VIEW => Must` and
  `REPLICATION => MustNot` — `spec.md:62` keeps ClickHouse-native/Keeper replication out of the
  ceiling. Dictionaries and materialized views refuse at the handler with `48 NOT_IMPLEMENTED`
  naming the construct; `ReplicatedMergeTree` still answers `compat_must_not` on native and HTTP.
  All of `compat`, `compat_wire`, `compat_handlers` and the handler unit tests pass._

- [X] T225 After T223, put the `015` wire binary into the W1 non-regression gate: add
  `--test compat_wire_handlers_complete` to `scripts/check-w1-gate.sh` (the `w1_gate`
  non-regression block starting at line 70), add the binary to
  `specs/025-clickhouse-analytics/contracts/conformance-profiles.md` §3.3 (line 130) and §4, and
  assert a `GATE-COVERED: 015-compat` marker plus the recorded command in
  `crates/conformance/tests/ch_core_gate.rs::w1_gate_runs_on_and_off` (marker list at lines
  279–289). The current set stops at `017`–`024`, so the T223 failure was invisible to the W1 gate
  while the default merge gate was red. Traces to FR-CH-273/275, SC-CH-013. This is not T138’s
  `017`–`024` list (`missing`)

- [X] T226 Make `cargo test --workspace` (`contracts/conformance-profiles.md` §4 line 153, run by
  `scripts/check-w1-gate.sh --full`) compile and pass: `crates/tenancy/src/policy.rs:4` imports
  `TenancyError` only under `#[cfg(not(feature = "tenancy-quotas"))]`, while test
  `configure_cannot_replace_policy` (lines 59–66) uses it and asserts `Slice7Required`; with
  `tenancy-quotas` unified on (forced by the `crates/handler-clickhouse/Cargo.toml:41`
  dev-dependency) the test target fails with E0433 and the full gate can never be green. Gate the
  import and the `Slice7Required` expectation on `not(feature = "tenancy-quotas")` (or add the
  feature-on case), then verify
  `cargo test -p spacestorage-tenancy --features tenancy-quotas --all-targets` and
  `cargo test --workspace`. Traces to FR-CH-273, SC-CH-013, contracts §4 (`missing`)
  _Note (2026-12-04): the E0433 is fixed and `--features tenancy-quotas --all-targets` plus
  `cargo check --workspace --all-targets` are green. `cargo test --workspace` now compiles and 296
  targets pass, but `spacestorage-vector`'s `capability::tests::descriptor_honesty_…` still fails
  on the pre-existing `cassandra_keyspace` descriptor overstatement — not caused by Phase 28, left
  open and reported rather than silently skipped._

- [X] T227 Make the `ch-complete` profile actually include the pre-existing gate, as
  `spec.md:651` requires (“`ch-complete` implies every `ch-*` feature and the pre-existing gate”):
  `crates/conformance/Cargo.toml:60` defines
  `ch-complete = ["ch-ui", "spacestorage-release-profile/ch-complete"]` without `complete-product`,
  so `cargo test -p spacestorage-conformance --features ch-complete` compiles
  `crates/conformance/tests/vector_protocols.rs:1`, `ts_protocols.rs:1` and the `os_*` set to zero
  tests instead of running them. Add `complete-product` to `ch-complete` (or record the deviation
  explicitly in `contracts/conformance-profiles.md` and the ledger), then verify the `020`/`021`/`023`
  binaries report non-zero tests under `--features ch-complete`. Traces to FR-CH-273/281, SC-CH-013,
  spec §Capability Profile (`contradicts`)
  _Note (2026-12-04): `ch-complete` now carries `complete-product`. Under `--features ch-complete`
  `vector_protocols` runs 21 tests, `ts_protocols` 18, `os_sc_audit` 5, `os_boundaries` 13 and
  `os_concurrency` 12 (all green). `os_extension_isolation` (3) and `os_regression_fence` (3) also
  run non-zero but are red on the pre-existing Cassandra `complete_product` +2 baseline/fence
  drift, which this phase did not introduce._

## Phase 29: Convergence

**Purpose**: second audit after Phase 28. `T223`–`T225` and `T227` are verified green (12 wire
tests, 3+3 isolation tests, gate markers, matching fence hashes). One executable contradiction
remains that `T224` resolved in the wrong direction: the `ReplicatedMergeTree` **engine statement**
is still routed through the synthetic `REPLICATION` verb and therefore answers `compat_must_not`,
even though the amended ceiling makes product-native replicated engines MUST. The open W1 tasks
(`T069`, `T111`, `T117`, `T119`–`T135`) and `T139`/`T140`/`T183` do not own this routing.

- [X] T228 Decouple the `ReplicatedMergeTree` engine statement from the synthetic `REPLICATION`
  verb in the W1/demo handler path. `crates/handler-clickhouse/src/sql.rs:967-969` sends any
  statement containing `REPLICATED` to `dispatch(session, "REPLICATION", …)`, and
  `crates/handler-clickhouse/src/dispatch.rs:449` (`other => refuse`) answers `compat_must_not`.
  That contradicts `spec.md:62` (“Replicated engines … MUST for product-native replicated
  semantics; MUST NOT for Keeper/ZooKeeper/native ClickHouse replication”) and FR-CH-104
  (`spec.md:378`: “`ReplicatedMergeTree` and its family variants MUST be accepted syntactically and
  mapped to product-native replication per FR-CH-139–154”), while
  `crates/chsql/src/parser/stmt.rs:56-60` already returns `48 NOT_IMPLEMENTED` naming the engine.
  Keep the `REPLICATION` verb itself `MustNot` (native/Keeper protocol, FR-CH-140, and the matrix
  test at `crates/compat/src/matrix.rs:1963-1990`), but stop mapping the engine statement to it:
  route `CREATE TABLE … ENGINE = ReplicatedMergeTree(…)` to `48 NOT_IMPLEMENTED` naming
  `ReplicatedMergeTree`, exactly as `T224` now does for dictionaries and materialized views
  (`crates/handler-clickhouse/src/dispatch.rs:432-447`). Update the in-file test at
  `crates/handler-clickhouse/src/sql.rs:1320-1335` and the routing expectation at `:1377`, and both
  wire assertions at `crates/conformance/tests/compat_wire_handlers_complete.rs:772-778` (native)
  and `:855-869` (HTTP) to `assert_*_clickhouse_not_implemented(…, "ReplicatedMergeTree")`. Add a
  positive test that the synthetic `REPLICATION` verb remains `MustNot`. Full path/replica
  validation and the product-native mapping stay in W4 `T183`; this task only makes the current W1
  refusal honest. Traces to FR-CH-104/139/140/154, SC-CH-013, spec §Compatibility ceiling
  amendment (`contradicts`)
  _Note (2026-12-04): `execute_sql` now answers a `REPLICATED` engine statement with
  `48 NOT_IMPLEMENTED` naming `ReplicatedMergeTree`; the synthetic `REPLICATION` verb is untouched
  and still `compat_must_not` (new positive test). Native and HTTP wire assertions, the in-file
  handler test and the `compat_wire_handlers_complete.rs` FNV pin were updated. Verified:
  `spacestorage-handler-clickhouse` 32 passed, `spacestorage-compat` 45+8 passed,
  `compat_wire_handlers_complete` 12 + `compat_handlers_complete` 9, full conformance 309 passed /
  0 failed, `--features complete-product --test os_extension_isolation` 3 passed, and
  `--features opensearch --test os_regression_fence` 3 passed._

**Observation (no task, no ID)**: the `T227` note above says `os_extension_isolation` and
`os_regression_fence` are red; both now pass (verified `3 passed` each), so that sentence is stale.
Separately, `crates/conformance/tests/os_extension_isolation.rs:82-84` attributes the `+2` over the
pre-`023` baseline to “2 columnar (`columnar_table`, `mergetree`)”. The count is correct, but the
cause is wrong: `TypeCatalog::complete_product()` (`crates/types/src/catalog.rs:46-53`) does not call
`register_columnar_extension()`, and `mergetree` is an L0 descriptor already in the baseline; the
`+2` is the Cassandra extension. This is a comment defect only (the assertion passes) and does not
block the loop.
_Corrected (2026-12-04): the comment now reads “2 vector + 3 time-series + 2 search + 2 Cassandra”;
`baseline_count + 9` is unchanged and the isolation test stays green._

## Phase 30: Convergence

**Purpose**: third audit, over the newly ticked W1 surface (`T069`, `T111`, `T117`, `T119`–`T142`,
`T226`). Seven gaps stand, two of them constitution-level. `T136`–`T142` governance and every
W2–W7 task (`T143`+) are not repeated.

- [X] T229 Run the W1 read and insert data path on the blocking seam instead of a Tokio worker.
  `crates/columnar/src/engine.rs:881` (`async fn execute_scan`) calls the synchronous
  `crate::exec::execute_plan` at `:939`; that executor (`crates/columnar/src/exec/mod.rs:75`) opens
  every part with `PartReader::open` (`crates/columnar/src/exec/scan.rs`) → `std::fs::read`
  (`crates/columnar/src/part/reader.rs:92-93`), then decodes granules, sorts and builds the result
  with no `offload`/`spawn_blocking` anywhere under `crates/columnar/src/exec/`. The INSERT side is
  the same: `build_blocks` runs inline in the async `execute`
  (`crates/columnar/src/exec/insert.rs:52`). This is the asymmetric half of the seam — the writer
  "never touches the async worker" by its own contract (`crates/columnar/src/part/writer.rs:4`),
  `engine.rs:685` offloads the part write, `manifest.rs:404` and `merge.rs:244` offload theirs, and
  `crates/columnar/src/format/mod.rs:148-177` provides `encode_offloaded`, but the read never does.
  Contradicts constitution II (`.specify/memory/constitution.md:24-39`: "Database request work MUST
  be asynchronous and MUST NOT block worker threads"), `plan.md:71-72` and the Constitution Check
  row that says "Reads decode via the same seam. | **PASS**" (`plan.md:92`), and NFR-CH-002
  (`spec.md:621`). Route scan+decode+sort and the insert row/block build through
  `spacestorage_storage::blocking::offload` with the statement `CancelToken` and a `SeamLog` site,
  and assert off-worker execution in a test (the `SeamLog` precedent is `format/mod.rs:500`).
  (`contradicts`)

- [X] T230 Stream the wire body through `encode_offloaded` instead of buffering one whole-result
  block. `crates/handler-clickhouse/src/http.rs:495-505` and
  `crates/handler-clickhouse/src/native.rs:511-517` call `spacestorage_columnar::format::encode_to_vec`
  with a fresh `spacestorage_query::CancelToken::new()`, so the entire result is serialized into one
  `Vec<u8>` on the request task and a client disconnect can never stop encoding (FR-CH-191). The
  executor makes it worse: it collapses every granule into a single batch
  (`crates/columnar/src/exec/mod.rs:148-155`, `batches: vec![batch]`), so `FORMAT Native` writes one
  block for the whole `SELECT` although `crates/columnar/src/part/reader.rs:239` already yields one
  `ColumnBatch` per granule. `contracts/wire-refusals.md:230-231` requires "one block per granule
  for `Native`" and a bounded 1 MiB streaming buffer for the row formats; FR-CH-190/191/200
  (`spec.md:482-484`, `:495`) and NFR-CH-003/004 make both MUSTs. `T111`'s claim ("encoding runs
  through `crates/storage/src/blocking.rs`") holds only for the unit test at `format/mod.rs:500`;
  production bypasses it. Emit per-batch blocks, write through `encode_offloaded` with the session
  token and the transport writer on both ports, and assert bounded buffers plus a cancelled/dropped
  client stopping production. (`contradicts`)

- [X] T231 Make every §8 refusal answer its documented ClickHouse code instead of
  `1000 POCO_EXCEPTION`. `refuse_inexpressible` (`crates/handler-clickhouse/src/sql.rs:147-201`)
  runs first inside `classify_timeseries` (`:221`), and `route_statement` sends every `Err` to
  `StatementRoute::Timeseries` (`:808-809`); `crate::timeseries::refusal_reply`
  (`crates/handler-clickhouse/src/timeseries.rs:23-28`) then produces
  `ClickHouseReply::Error { code: "dialect_unsupported" }`, which both transports render through
  `legacy_error` (`crates/handler-clickhouse/src/dispatch.rs:62-73`) as numeric `1000`,
  `POCO_EXCEPTION`. So `JOIN`, `PREWHERE`, `FINAL`, `SAMPLE`, `ARRAY JOIN`, window functions,
  `ALTER … UPDATE/DELETE` and **every non-`MergeTree` engine** (`Memory`, `Log`, `File`, `Null`, …)
  answer `1000`, while `contracts/wire-refusals.md:306-334` requires `48 NOT_IMPLEMENTED` naming the
  construct/engine and FR-CH-024 (`spec.md:286`) / FR-CH-106 (`spec.md:380`) make that a MUST, "before
  planning or execution". The gate cannot see it: `crates/conformance/tests/ts_protocols.rs:737-746`
  asserts the internal string `"dialect_unsupported"`, never the wire code, and the matrix claim
  "exercised on both transports" (`wire-refusals.md:334-339`) is thus unproven for these rows. Keep
  `dialect_unsupported` for the `021` timeseries dialect, but return
  `WireException::new(48, "NOT_IMPLEMENTED", …)` naming the construct for the ClickHouse refusal,
  and assert the numeric code on native and HTTP. Related: `T126`'s contract line
  "`classify_timeseries` returns `None` for every non-`021` statement" (`tasks.md:730-731`) is not
  what `sql.rs:221` does for these eight constructs. (`contradicts`)

- [X] T232 Refuse ClickHouse settings that arrive as HTTP query parameters instead of silently
  ignoring them. `requested_format` (`crates/handler-clickhouse/src/http.rs:411-433`) skips every
  key other than `default_format`/`format`, and `resolve_sql` (`:329-338`) only reads `query=`, so
  `?max_result_rows=10`, `?max_execution_time=…`, `?select_sequential_consistency=1` and every
  other setting are dropped and the statement runs unbounded — a client that asked for a row cap
  gets none. `contracts/wire-refusals.md:200-201` says these settings are "refused by name `48` in
  W1 rather than ignored", `:239-242` fixes `36` for an unknown `SETTINGS` key, and `:244-245`
  forbids any silent read-consistency downgrade (Q5, `spec.md:53` and `:768`). Neither
  `max_result_rows` nor `max_execution_time` occurs anywhere in `crates/`. Parse the query string
  once: accept `query`, `database`, `default_format`, map the alias, and refuse every other key with
  the code §8/§5.4 documents, naming it — with one test per key on the HTTP port. (FR-CH-190/191,
  NFR-CH-003) (`contradicts`)

- [X] T233 Fix memtable budget accounting drift. `crates/columnar/src/engine.rs:534` charges the
  block before the WAL append, but every error return after that charge leaks it:
  `append_pending`'s `?` (`:543-546`), the `S3`/`S2` failpoints (`:549-555`), `flush_pending` /
  `await_durable` (`:556-557`) and `S4` (`:571-574`) all return without releasing, and
  `crates/columnar/src/memtable.rs:165-180` has no `release` at all — the bytes stay charged with no
  block that a later drain could remove. The opposite drift is in `flush_table`: `drain_at_or_below`
  subtracts `accounted_bytes` (`memtable.rs:201-221`), then a failed `write_and_publish` re-inserts
  the same blocks with `insert_admitted` (`engine.rs:609-615`), which does not re-charge, so the
  memtable permanently undercounts. Both contradict FR-CH-073 ("bounded, accounted … backpressure,
  not silently drop", `spec.md:344`) and NFR-CH-003. Make admission a
  `reserve` → `commit`/`abort` pair (or a `Drop` guard) so every post-reserve error releases, re-charge
  on flush rollback, and test that a refused/failed insert leaves `memtable.bytes()` unchanged and a
  failed flush restores it. (`contradicts`)

- [X] T234 Accept `select_sequential_consistency` as the `quorum` alias on both transports.
  `crates/chsql/src/sema.rs:1001-1038` matches only `INDEX_GRANULARITY` and
  `SPACESTORAGE_READ_CONSISTENCY`, so `SETTINGS select_sequential_consistency = 1` answers
  `36 BAD_ARGUMENTS` ("setting SELECT_SEQUENTIAL_CONSISTENCY is not supported");
  `validate_read_consistency` (`crates/handler-clickhouse/src/chsql_bridge.rs:209-222`) only looks
  up `spacestorage_read_consistency`, and the alias name does not occur anywhere under `crates/`.
  `spec.md:53` and `:768` (Q5) plus `contracts/wire-refusals.md:244-245` make it an accepted alias
  for `quorum`, and `T128` (`tasks.md:737-740`) is ticked claiming exactly that. Accept the key
  (numeric/boolean and string forms), map it to `spacestorage_read_consistency=quorum`, keep `36`
  for an unknown value and `159` for an unmeetable level, and extend the
  `crates/handler-clickhouse/src/http.rs:856` test. (`contradicts`)

- [ ] T235 Run the crash matrix against the real `spacestoraged` child. `T069`
  (`tasks.md:468-469`) says "spawning a child `spacestoraged`", but
  `crates/conformance/tests/ch_core_durability.rs:237-246` spawns `std::env::current_exe()` with
  `--exact durability_child_process` — the test binary, which opens `ColumnarEngine` in-process and
  starts its own `spawn_http` (`:172-176`). The S0–S14 properties are genuinely exercised (real
  `kill -9` at `:229`, real reopen and replay), but the daemon's own boot path — config load, port
  bind, recovery-before-ready, the `T132`–`T134` handler wiring — is outside the matrix, so
  NFR-CH-001's "no acknowledged write … lost across crash/restart" (`spec.md:620`) is proven for the
  library, not for the shipped process (US2, `spec.md:103`). Spawn the built `spacestoraged` binary
  with a temp root and the same seams (locate it through `CARGO_BIN_EXE_<name>` in the daemon's own
  test crate, or `CARGO_TARGET_DIR`), or record the substitution and the residual coverage in the
  ledger. (`partial`)
  _Recorded (2026-12-04): the substitution is explicit in
  `docs/milestones/009-full-product.md` → Deferred. The matrix still crashes the test
  binary, not `spacestoraged`; daemon boot/recovery-before-ready remains residual
  coverage and is not claimed. No `[X]` is claimed for the real-child variant._

**Observation (no task, no ID)**: the W1 gate is green over all of `T229`–`T234` because each gap is
either untested at the wire (`T231` asserts the internal code, `T232`/`T234` have no test at all) or
covered only by a unit test that bypasses the production path (`T230`'s `encode_offloaded`). A gate
assertion on the emitted numeric code and on `memtable.bytes()` after a failed insert would have
caught four of the seven.

## Phase 31: Convergence

**Purpose**: fourth audit, over the `T229`–`T235` W1 wire and streaming surface. Seven gaps stand,
one constitution-level. `T235` (crash matrix) is recorded in `docs/milestones/009-full-product.md`
and is not repeated; W2–W7 (`T143`+) are not re-audited.

- [X] T236 **CRITICAL** — Run startup recovery's blocking work off the Tokio worker, per Constitution II (`contradicts`).
  `crates/columnar/src/engine.rs:393-401` calls `crate::recovery::boot_table` synchronously from the
  async `recover`; `crates/columnar/src/recovery.rs:325` opens and reads every part
  (`PartReader::open`), `:365` removes orphan files, `:468` renames quarantined files, and `:390`
  calls `ManifestFile::write_atomic`, which fsyncs the file and directory
  (`crates/columnar/src/manifest.rs:310-321`). This is the same I/O the plan promises never runs on
  a worker (`plan.md:71-72`, `:92`), and constitution II forbids it. Offload `boot_table` (per table
  or the whole boot) through `spacestorage_storage::blocking::offload`, record the site, and add a
  seam test asserting `OffWorker`.

- [X] T237 Bound read-result memory instead of materializing every row, per FR-CH-190 / NFR-CH-003 (`contradicts`).
  `crates/columnar/src/exec/scan.rs:34-105` appends every matching row of every granule into one
  `DataSet`; `crates/columnar/src/exec/mod.rs:133-162` then builds every result batch, and
  `crates/columnar/src/format/mod.rs:238-247` clones the full batch vector. The read's admission
  charge is `try_acquire(namespace, 0)` (`crates/columnar/src/exec/mod.rs:83`), so `memory_reserved`
  never covers the result. A `SELECT` without `LIMIT`, or with any `WHERE`, has no row or byte bound,
  contradicting FR-CH-190 ("MUST NOT buffer an unbounded result in memory"), NFR-CH-003 and
  `plan.md:75`. Stream granules to the format writer as they are scanned, or enforce a declared
  result budget charged through admission and refuse `241` before the buffer grows without bound;
  add a test over more rows than the budget.

- [X] T238 Emit a real exception when encoding fails after response bytes start, per FR-CH-204 / FR-CH-191 (`contradicts`).
  `crates/handler-clickhouse/src/http.rs:643-654` writes the `200 OK` head before
  `encode_offloaded_stream` runs and maps any encoder error to `io::Error`, so a mid-stream format
  failure (for example the non-finite float and invalid UTF-8 arms in
  `crates/columnar/src/format/jsoneachrow.rs:60-84`) leaves a `200` with a truncated,
  close-delimited body and no `X-ClickHouse-Exception-Code`; the native path returns `Err` from
  `crates/handler-clickhouse/src/native.rs:544-569` without an Exception packet. FR-CH-204 calls a
  transport close without an exception a defect. Encode the first block before committing the head
  (keeping the `500`/exception path available), and on a later failure write the exception body or
  packets the protocol allows; test a failing encoder on both transports.

- [X] T239 Preserve the result schema in a zero-row Native response, per FR-CH-184 / FR-CH-124 (`partial`).
  `crates/columnar/src/exec/mod.rs:138-162` returns `batches: []` when `data.rows == 0`, and
  `crates/columnar/src/format/mod.rs:238-248` substitutes `ColumnBatch::default()` — zero columns —
  so `crates/columnar/src/format/native.rs:48` writes a 0-column block instead of a header block
  with names and types. `crates/conformance/tests/ch_core_formats.rs:573-633` only tests a synthetic
  zero-row batch and asserts that a no-batch result emits nothing, which no longer matches the
  production streaming path. Emit one zero-row batch carrying the schema columns (or synthesize it
  from `result.schema` in the empty-granule helper), and add a wire test for an empty `SELECT` over
  native and HTTP.

- [X] T240 Refuse `query` plus a non-empty body as `36`, per `contracts/wire-refusals.md` §5.1 (`contradicts`).
  `crates/handler-clickhouse/src/http.rs:231-233` takes `http_query.sql.unwrap_or_else(|| body)`, so
  a request that carries both silently drops the body, while §5.1 (`:194-195`) requires `36`.
  Detect the combination before execution and return the `36 BAD_ARGUMENTS` exception; extend
  `crates/conformance/tests/ch_core_wire.rs:487` `http_query_settings_are_refused_by_name` with the
  case.

- [X] T241 Report real counters in the streaming `X-ClickHouse-Summary`, per FR-CH-202 / `contracts/wire-refusals.md` §5.2 (`partial`).
  `crates/handler-clickhouse/src/http.rs:643-647` sends `summary(result.rows, 0, 0)`, so `read_bytes`
  and `written_rows` are always zero even though `ColumnarResult.counters`
  (`crates/columnar/src/exec/mod.rs:168-173`) carries `rows_read` and `bytes_read`. Populate
  `read_rows`/`read_bytes` from those counters and the rows actually written, and assert the header
  on a filtered `SELECT`.

- [X] T242 Test the production streaming writer's bytes, not only `render`, per T230 (`partial`).
  `http_native_and_rowbinary_bodies_are_byte_identical_to_the_encoder`
  (`crates/handler-clickhouse/src/http.rs:962`) drives `render`/`encode_to_vec`, so the
  `write_reply`/`write_columnar_response` path added by T230 is never compared for
  RowBinary/CSV/TSV/JSONEachRow. Add a test that drives the streaming writer (or
  `encode_offloaded_stream` with `packet_id: None`) and compares the assembled body byte-for-byte
  with the in-memory encoder.

## Phase 32: Convergence

- [X] T243 Move the flush-path encode/decode and part-directory creation onto the blocking seam, per `.specify/memory/constitution.md` Principle II / NFR-CH-002 / `plan.md:92` (`contradicts`).
  `TableEngine::write_and_publish` (`crates/columnar/src/engine.rs:641-726`) runs `decode_column`,
  `encode_column`, `default_value`, `order_by_ordinals`, and `std::fs::create_dir_all` inline on the
  Tokio worker; only `write_part_with` sits inside `blocking::offload`. The plan states "Part
  encode/sort/manifest are `spawn_blocking`", and Principle II forbids blocking work on worker
  threads. Move the column assembly and `create_dir_all` into the existing offload closure (or a
  preceding offload) and assert via the seam test that no encode runs on the async thread. The same
  audit applies to `crates/columnar/src/exec/ddl.rs:109` / `:148`
  (`create_dir_all`/`remove_dir_all`) and the merge-input unlink at `crates/columnar/src/engine.rs:869-871`.

- [X] T244 Emit a native `Progress` packet with real rows/bytes counters, per FR-CH-196 / FR-CH-202 / `contracts/wire-refusals.md:88` (`missing`).
  §3.1 marks `Progress` (id `3`, rows/bytes only) as part of the W1 native surface, and FR-CH-196/202
  require real progress counters, but `crates/handler-clickhouse/src/native.rs` only writes
  Hello/Data/Exception/EndOfStream/Pong (the sole `progress` hit under `crates/handler-clickhouse/src`
  is the unrelated HTTP `send_progress_in_http_headers` setting name). Emit at least one `Progress`
  packet per query from the result counters (`rows_read`, `bytes_read`, rows written) and cover it in
  `crates/conformance/tests/ch_core_wire.rs`.

- [X] T245 Expose and document the scan/sort and read-result budgets in `ClickhouseDecl`, per FR-CH-256 / plan Constitution Check XI (`partial`).
  `crates/columnar/src/engine.rs:89-111` hardcodes `sort_max_bytes` and `read_result_max_bytes` at
  64 MiB, but neither key exists in `ClickhouseDecl` (`crates/config/src/model.rs:664-716`) nor in
  `quickstart.md` §8, and §9 (`:336`) tells operators to raise `max_memtable` for `Code: 241`, which
  does not affect the read/result budget. Add both keys with these defaults to the declarative config
  and the quickstart table, and fix the `241` guidance to name the key that actually governs it.

- [X] T246 Document the partial-`INSERT` durability choice in the contracts, per `spec.md:251` / FR-CH-074 / FR-CH-035 (`partial`).
  The decision to keep already-durable blocks after a mid-stream failure and return the error only
  for the failed remainder is recorded solely as a code comment
  (`crates/columnar/src/exec/insert.rs:84-85`), while the spec edge case requires the choice to be
  documented. Add it to `contracts/` (insert/durability section) and the relevant `data-model.md`
  note, including what `system.query_log`/summary reports for such a statement.

## Phase 33: Convergence

**Purpose**: fifth audit, over the `T243`–`T246` W1 flush, native-progress, budget and
documentation delta. Two gaps stand, neither constitution-level. `T235` (crash matrix) stays
recorded in `docs/milestones/009-full-product.md`; W2–W7 (`T143`+) are not re-audited.

- [X] T247 Carry the drained flush blocks into the offload closure instead of deep-cloning them on the Tokio worker, per NFR-CH-002 / NFR-CH-003 / T243 (`partial`).
  `TableEngine::write_and_publish` (`crates/columnar/src/engine.rs:681`) builds
  `owned_group: Vec<MemBlock>` with `group.iter().map(|block| (**block).clone())` on the async
  worker, before `blocking::offload`; `flush_table` is awaited inline from the insert path
  (`crates/columnar/src/exec/insert.rs:87`), so an `INSERT` that trips a flush copies the whole
  memtable — up to `max_memtable` (256 MiB default) — on the request's Tokio worker and peaks at
  twice the accounted buffer with no accounting path. `flush_table` already owns the blocks from
  `drain_at_or_below` (`crates/columnar/src/engine.rs:610`), so wrap them in `Arc<MemBlock>` (or
  move them into the closure and hand the unconsumed ones back on error) and drop the clone. Keep
  the `insert_restored` restore path and add a test that a failure after the first partition
  restores every block without losing or duplicating a row.

- [X] T248 Reconcile the partial-`INSERT` retry guidance with the W1 dedup stance, per `spec.md:251` / T246 (`contradicts`).
  `contracts/manifest-and-recovery.md:120` tells the caller to "use an idempotency key", but W1
  has no insert dedup identity: `contracts/wire-refusals.md:316-318` §7.3 states that a retry
  inserts the rows again and that replicated-insert dedup identity is W4 (FR-CH-146). Reword
  §3.1.1 to say W1 has no idempotency key, so a retry can duplicate the durable prefix — inspect
  the table or retry only the failed remainder — and keep the two contracts consistent.

## Phase 34: Convergence

**Purpose**: sixth audit, over the W1 authentication, error-code mapping and developer-command
surface left after `T247`–`T248`. Three gaps stand, one of them security-critical. `T235` (real
`spacestoraged` crash child) stays recorded in `docs/milestones/009-full-product.md`; W2–W7
(`T143`+) are not re-audited.

- [X] T249 **CRITICAL** — Authenticate ClickHouse sessions through the product `014` path and enforce tenant/grant authorization, per FR-CH-199 / FR-CH-234 / FR-CH-235 / `plan.md:103` (`contradicts`).
  The ClickHouse HTTP handler does not consult the product credential store: `authenticate`
  (`crates/handler-clickhouse/src/http.rs:296-313`) accepts exactly the hardcoded `demo`/`demo`
  Basic pair and returns `"demo"` for every request with no `Authorization`, with its own comment
  calling it "demo smoke". The native handler unconditionally assigns
  `session.principal = Some("demo")` (`crates/handler-clickhouse/src/native.rs:194`) and
  `consume_client_hello` (`:316-347`) discards the Hello user/password. Namespace selection is
  checked only for existence (`try_registry_accept_presented_database`,
  `crates/handler-clickhouse/src/dispatch.rs:244-280`), so an unauthenticated caller can present
  another tenant's `?database=`; the planner authorizes only when a role record happens to exist
  (`crates/query/src/engine.rs:364-383`), and its `AccessDenied` is wrapped in `ExecError::Msg`,
  which `crates/handler-clickhouse/src/chsql_bridge.rs:261-276` renders as `1000 POCO_EXCEPTION`,
  not `497 ACCESS_DENIED`. The sole W1 auth test
  (`crates/conformance/tests/ch_core_wire.rs:890` `auth_and_tenant_errors_are_clickhouse_packets`)
  asserts the hardcoded `demo:demo`/403 behaviour and a namespace with no table, so it proves
  neither the product auth path nor a denied cross-tenant grant. This contradicts FR-CH-199
  ("MUST use the product's existing auth path; a ClickHouse-specific shadow auth store MUST NOT be
  created"), FR-CH-234/235, `plan.md:103` ("W1 grants are enforced before planning") and the W1
  matrix rows CH-PROTO-013 / CH-SEC-001 / CH-SEC-002, which claim INTEGRATION TESTED. Parse the
  product Basic / `X-ClickHouse-User` and native Hello credentials through `crates/authz`
  (`PrincipalRecord::verify_basic`), bind the principal to the namespace, apply
  `authorize_consuming` deny-by-default, map a denial to `497`, and add a two-tenant wire test on
  both ports: tenant B's table exists, tenant A's principal gets `497`, and no row/schema is
  revealed. (`contradicts`)

- [X] T250 **HIGH** — Return `243 NOT_ENOUGH_SPACE` for a full drive or WAL write failure, per `contracts/wire-refusals.md` §2 and CH-STORAGE-034 (`contradicts`).
  `StorageError::DiskFull` (`crates/storage/src/error.rs:11-12`, emitted by the WAL at
  `crates/storage/src/wal/mod.rs:508`) is flattened by
  `impl From<spacestorage_storage::StorageError> for ColumnarError`
  (`crates/columnar/src/error.rs:169-172`) into `ColumnarError::Storage(String)`; `Storage` and
  `Io` both map to code `1000` (`crates/columnar/src/error.rs:136`), which the handler renders as
  `1000 POCO_EXCEPTION`. A part write returning `std::io::ErrorKind::StorageFull` takes the same
  `Io` arm. `contracts/wire-refusals.md:63` maps "drive full / WAL write failure" to `243
  NOT_ENOUGH_SPACE`, quickstart.md:341 promises `Code: 243`, and CH-STORAGE-034 claims a
  disk-full test at `ch_core_insert`, but no `243`/disk-full assertion exists. Preserve the
  storage error kind (a dedicated `ColumnarError` variant or `Refused(243, "not_enough_space")`),
  map both the WAL `DiskFull` and part-write `StorageFull` arms to `243`, and add an injected
  write-failure test that asserts the numeric code on both transports. (`contradicts`)

- [X] T251 Use a real S0–S14 seam name in the quickstart crash demo, per `contracts/manifest-and-recovery.md` §6 (`contradicts`).
  `quickstart.md:267` tells the operator to run with
  `SPACESTORAGE_TEST_FAILPOINT=part_after_fsync`, but `crates/columnar/src/failpoint.rs:15-30`
  defines only `s0_parse` through `s14_drop_before_catalog`, and `part_after_fsync` occurs nowhere
  under `crates/`. The documented command therefore arms no seam, the server never crashes, and
  §6.2 demonstrates nothing. Replace it with a real name (for example `s6_part_fsync_before_manifest`
  for the part-fsync case) and state that the accepted values are the S0–S14 vocabulary. (`contradicts`)

## Phase 35: Convergence

**Purpose**: seventh audit, over the `T249`–`T251` W1 authentication, `243` and quickstart delta.
Two gaps stand, neither constitution-level. `T235` (real `spacestoraged` crash child) stays
recorded in `docs/milestones/009-full-product.md`; W2–W7 (`T143`+) are not re-audited.

- [X] T252 Wire the product `014` identity store into the shipped ClickHouse handlers, per FR-CH-199 / FR-CH-234 / FR-CH-235 / `plan.md:103` (`partial`).
  `T249` built and tested the authentication path, but only inside the handler: the node adapters
  (`crates/node/src/handler/clickhouse.rs:20-63` native, `:128-168` HTTP) expose no `with_auth`, and
  `crates/node/src/lib.rs:411-429` registers both handlers without one, so `session.auth` is `None`
  in the daemon (`crates/handler-clickhouse/src/native.rs:62`,
  `crates/handler-clickhouse/src/http.rs:64`). `SessionState::authorize_columnar`
  (`crates/handler-clickhouse/src/dispatch.rs:347-350`) then returns `Ok(())` on the missing store,
  HTTP `authenticate` returns `"demo"` for a request with no `Authorization`
  (`crates/handler-clickhouse/src/http.rs:347-360`), and the native Hello discards the Hello
  user/password and assigns `"demo"` (`crates/handler-clickhouse/src/native.rs:182-207`). The
  shipped process therefore accepts every caller as the hardcoded `demo`/`demo` pair — the
  ClickHouse-specific shadow credential path FR-CH-199 forbids — and never applies
  `authorize_consuming`, while matrix rows CH-PROTO-013 / CH-SEC-001 / CH-SEC-002 claim
  `INTEGRATION TESTED` ("No shadow auth store"). `T249`'s evidence
  (`crates/conformance/tests/ch_core_wire.rs:1082` `product_auth_denies_cross_tenant_on_both_transports`)
  wires `ClickHouseAuth` directly into the handlers, so the daemon path is unproven. Add `with_auth`
  to both node adapters, build one `ClickHouseAuth` in `Node::build` over a shared
  `spacestorage_authz::PrincipalStore` with a bootstrap principal bound to its namespace (mirroring
  `UserStore::demo()` at `crates/node/src/handler/postgresql.rs:35`), pass it to both handlers, and
  update `quickstart.md` §4/§5 to send those credentials (`-u demo:demo`). Add a conformance test
  that constructs the node/handlers through the adapter and asserts `516` with no credentials, a
  `497` on a foreign `?database=`, and no row/schema leak — so the product path, not a direct
  handler wiring, is what the gate proves.

- [X] T253 Point the `CH-STORAGE-034` evidence at the binary that proves it, per FR-CH-271 / SC-CH-012 / T250 (`partial`).
  `specs/025-clickhouse-analytics/artifacts/feature-matrix.json` and the rendered `.md` record
  "Disk-full named error | test: `ch_core_insert`", but
  `crates/conformance/tests/ch_core_insert.rs` has no `243`/disk-full case; the assertion `T250`
  added is `disk_full_is_243_on_both_transports` in
  `crates/conformance/tests/ch_core_wire.rs:1223-1278`. The W1 ledger gate only checks that the
  named binary file exists (`crates/conformance/tests/ch_core_gate.rs`), so the stale pointer passes
  unseen and the row's evidence does not name its proof. Change the note to `ch_core_wire` in both
  the `.json` and the rendered `.md` (keeping `.md`/`.json` parity for `ch-matrix --check`); the
  status stays `INTEGRATION TESTED` because that test now exists.

## Phase 36: Convergence

**Purpose**: eighth audit, over the `T252`–`T253` W1 node auth-wiring and matrix-evidence delta.
One gap stands: the product `014` wiring is applied to every build, so the `clickhouse`-off
non-regression contract is no longer true for the ClickHouse ports. `T235` (real `spacestoraged`
crash child) stays recorded in `docs/milestones/009-full-product.md`; W2–W7 (`T143`+) are not
re-audited.

- [X] T254 Gate the ClickHouse `014` auth wiring to the `clickhouse` feature so a build without it
  keeps the `021` handshake unchanged, per FR-CH-273 / SC-CH-013 / `plan.md:78` (`contradicts`).
  `Node::boot` now constructs `bootstrap_clickhouse_auth()` and chains `.with_auth(...)` on both
  ClickHouse adapters unconditionally (`crates/node/src/lib.rs:411-433`), while the matching demo
  role is created only behind `#[cfg(feature = "clickhouse")]`
  (`crates/node/src/lifecycle.rs:779-824`). The default `spacestoraged` build
  (`crates/spacestoraged/Cargo.toml:11-13`, `default = []`) still registers and serves the
  ClickHouse ports, and with `session.auth` set the native Hello refuses a credential-less
  handshake with `516` (`crates/handler-clickhouse/src/native.rs:182-190`) and HTTP refuses with
  `403`/`516` (`crates/handler-clickhouse/src/http.rs:338-345`) — a behaviour change for the
  pre-`025` `021` ClickHouse path. `plan.md:78` and `spec.md:652` require `017`–`024` behaviour to be
  unchanged with `ch-*`/`clickhouse` off, and `T138`'s on/off gate
  (`crates/conformance/tests/ch_core_gate.rs`, `scripts/check-w1-gate.sh`) builds the `021` handler
  with `with_demo` directly, so it cannot see the node wiring. Put the
  `bootstrap_clickhouse_auth()` construction and both `.with_auth` calls behind
  `#[cfg(feature = "clickhouse")]` (leaving the handler registration itself unconditional), and add
  a default-feature regression test that boots the node adapter/process and completes a
  credential-less `021` Hello as before; if the product-wide auth change is intended instead,
  record an explicit `spec.md`/`plan.md` amendment rather than leaving the non-regression clause
  false. (`contradicts`)

## Phase 37: Convergence

**Purpose**: ninth audit, over the `T254` W1 auth-gating and default-build regression delta. Two
gaps stand, neither constitution-level: the feature-on node wiring has no boot-level assertion, and
the new default-build guard is outside the documented W1 gate and its contract. `T235` (real
`spacestoraged` crash child) stays recorded in `docs/milestones/009-full-product.md`; W2–W7
(`T143`+) are not re-audited.

- [X] T255 Assert that `Node::boot` applies the `014` auth wiring when the `clickhouse` feature is
  on, per FR-CH-199 / FR-CH-273 / SC-CH-013 / `plan.md:103` (`partial`).
  `T254` gated both `.with_auth` calls behind `#[cfg(feature = "clickhouse")]`
  (`crates/node/src/lib.rs:414-438`), but only the feature-off branch is tested:
  `crates/conformance/tests/ch_default_auth_gate.rs:12` is
  `#![cfg(not(feature = "ch-core"))]` and proves the credential-less `021` Hello, while
  `node_wiring_rejects_bad_credentials_and_binds_tenant`
  (`crates/conformance/tests/ch_core_wire.rs:1354`) wires
  `ClickHousePortHandler ... .with_auth(bootstrap_clickhouse_auth())` by hand in
  `spawn_node_native`/`spawn_node_http` (`:209-260`). Deleting the feature-on `.with_auth` lines
  from `Node::boot` therefore leaves every gate green while the shipped daemon silently reverts to
  the anonymous `demo` fallback — the exact failure `T252` was filed for. Add a
  `#[cfg(feature = "ch-core")]`-gated test that boots `Node::boot`, takes the registered
  `clickhouse`/`clickhouse-http` adapters, and asserts a credential-less native Hello answers `516`
  and an unauthenticated HTTP request answers `403` with exception code `516`, so both branches of
  the `T254` gate are proven. (`partial`)

- [X] T256 Run the default-build `021` Hello guard inside the documented W1 gate and contract, per
  SC-CH-013 / FR-CH-273 / `contracts/conformance-profiles.md` §3.3 (`partial`).
  `crates/conformance/tests/ch_default_auth_gate.rs` is referenced nowhere: `w1_gate()`
  (`scripts/check-w1-gate.sh:54-110`) runs `compat_wire_handlers_complete` and `ts_protocols` for
  `015`/`021` and never this binary — only `--full` (or a bare
  `cargo test -p spacestorage-conformance`) would pick it up, and `ch_core_gate` only asserts that
  the §4 command text exists, not that it runs. `contracts/conformance-profiles.md` §3.3
  (`:124-131`) lists the always-on non-regression binaries and omits it, although that section is
  normative for FR-CH-273–275. Add
  `cargo test -p spacestorage-conformance --test ch_default_auth_gate` (no `ch-*` feature) to
  `w1_gate()`, print a `GATE-COVERED:` marker, extend the marker list in
  `crates/conformance/tests/ch_core_gate.rs:279-292`, and list the binary in §3.3 (and §4 if the
  command becomes normative), so the routine W1 gate actually executes the regression `T254`
  introduced. Keep the existing `GATE-COMMAND` list green. (`partial`)
