---
description: "Task list for MongoDB wire protocol (complete product)"
---

# Tasks: MongoDB Wire Protocol (Complete Product)

**Input**: Design documents from `/specs/026-mongodb-protocol/`

**Prerequisites**: [plan.md](plan.md), [spec.md](spec.md), [research.md](research.md), [data-model.md](data-model.md), [contracts/](contracts/), [quickstart.md](quickstart.md)

**Tests**: Mandatory (FR-MDB-110, FR-MDB-111, FR-MDB-112, Definition of Done). Test tasks come **first** in each user-story phase and are expected to fail until the implementation tasks in that phase land.

**Task count**: 105 tasks (T001–T104, T105)

**Organization**: Setup → Foundational (blocks all stories) → User Stories US1–US9 in spec priority order → Polish.

## Format: `[ID] [P?] [Story] Description`

- **[P]**: Different file, no dependency on an incomplete task in the same phase
- **[Story]**: `[US1]`–`[US9]` on user-story phase tasks only; Setup, Foundational, and Polish have no story label
- Every task names at least one concrete file path

## Path Conventions

Workspace root is `server/`. Paths match [plan.md](plan.md) Project Structure:

- Handler: `crates/handler-mongodb/src/{lib,handler,wire,auth,command,lower,update,cursor,error}.rs`
- Query scan: `crates/query/src/document_scan.rs` (+ `engine.rs`, `planner.rs`, `relational.rs`, `request.rs`)
- Durability: `crates/types/src/catalog.rs`, `crates/storage/src/lib.rs`
- Protocol peek: `crates/protocol-core/src/{signature,errors}.rs`
- Auth SCRAM fields: `crates/authz/src/principal.rs`
- Node wiring: `crates/node/src/{lib.rs,handler/mongodb.rs}`
- Profiles: `crates/release-profile/src/handlers.rs`, `crates/compat/src/profile.rs`
- Conformance: `crates/conformance/tests/mongodb_*.rs`, harness `crates/conformance/tests/support/mongodb_live.rs`
- Driver interop (manual / CI optional): `tests/mongodb-interop/`
- Capability evidence: `specs/026-mongodb-protocol/contracts/mongodb-capability-table.json`

**Constitution**: Tokio async; durable put/delete hooks use `storage::run_blocking` before in-memory catalog mutation; handler lowers to `RelationalPlan` only — `PlannerEngine` + `document_scan` execute document collections, not a second planner.

---

## Phase 1: Setup (Shared Infrastructure)

**Purpose**: Workspace crate, shared harness, and empty conformance binaries named in [`contracts/capability-matrix.md`](contracts/capability-matrix.md).

- [ ] T001 Add workspace member `crates/handler-mongodb/Cargo.toml` (depends on workspace `bson` 3.1, **not** the `mongodb` driver crate) and `crates/handler-mongodb/src/lib.rs`; register the crate in the root `Cargo.toml`
- [ ] T002 [P] Add the `bson` crate to the workspace `Cargo.toml` `[workspace.dependencies]` and wire it only through `handler-mongodb` (no new protocol Cargo feature)
- [ ] T003 [P] Create module stubs and `pub mod` declarations in `crates/handler-mongodb/src/` for `handler.rs`, `wire.rs`, `auth.rs`, `command.rs`, `lower.rs`, `update.rs`, `cursor.rs`, `error.rs` per plan.md
- [ ] T004 [P] Add `crates/handler-mongodb/README.md` documenting the complete-product-only handler, `cargo test -p spacestorage-handler-mongodb`, and the `entrypoint_unknown_handler` first-binary fence
- [ ] T005 [P] Add shared live harness `crates/conformance/tests/support/mongodb_live.rs` (boot loopback MongoDB entrypoint over a shared `ContainerCatalog`, SCRAM principal with namespace binding, OP_MSG request helpers) and register `pub mod mongodb_live;` in `crates/conformance/tests/support/mod.rs`
- [ ] T006 [P] Scaffold compiling conformance binaries with `#[ignore]` placeholders: `crates/conformance/tests/mongodb_wire.rs`, `mongodb_profile.rs`, `mongodb_handshake.rs`, `mongodb_auth.rs`, `mongodb_crud.rs`, `mongodb_cursor.rs`, `mongodb_index.rs`, `mongodb_agg.rs`, `mongodb_catalog.rs`, `mongodb_concern.rs`, `mongodb_cross.rs`, `mongodb_refuse.rs`, `mongodb_limits.rs`
- [ ] T007 [P] Scaffold `tests/mongodb-interop/{README.md,docker-compose.yml,harness/}` for FR-MDB-112 (mongosh + one official driver against a live `spacestoraged`; images must not build the server binary)

**Checkpoint**: `cargo check -p spacestorage-handler-mongodb` and `cargo check -p spacestorage-conformance` succeed with ignored tests only.

---

## Phase 2: Foundational (Blocking Prerequisites)

**Purpose**: Protocol peek, release-profile fence, durable delete seam, query `document_scan` skeleton, node registration, SCRAM verifier fill. **No user-story command surface until this checkpoint.**

**⚠️ CRITICAL**: User story phases depend on this phase.

### Tests for Foundation

> Write these first; they MUST fail until the implementation tasks below land.

- [ ] T008 [P] In `crates/conformance/tests/mongodb_profile.rs`, add `first_binary_unknown_handler`: config with `handler mongodb` fails `parse_validate` with `entrypoint_unknown_handler` when using `first_binary_handler_names()` and `ValidateOptions::first_binary()` (MDB-FB-001)
- [ ] T009 [P] In `crates/conformance/tests/mongodb_profile.rs`, add `complete_product_registers`: `built_handler_names()` contains `mongodb`; `DialectProfile::HandlersComplete::protocol_handlers` does not; `DialectProfile::CompleteProduct::protocol_handlers` does (MDB-FB-002)
- [ ] T010 [P] In `crates/conformance/tests/mongodb_wire.rs`, add `wrong_protocol_one_second`: non-MongoDB first bytes on the entrypoint receive an OP_MSG `{ok:0, errmsg: "protocol_mismatch", code: 17}` within one second (MDB-WIRE-004, FR-MDB-005)
- [ ] T011 [P] In `crates/handler-mongodb/src/lib.rs` `#[cfg(test)]`, add `catalog_key_from_id_round_trip`: UTF-8 string `_id` with no U+0000 and not starting with `mdb1:` maps to the string itself; all other `_id` values map to `mdb1:` + lowercase hex of canonical BSON value per data-model.md §3 (Canonical `_id` key)
- [ ] T012 [P] In `crates/types/src/catalog.rs` `#[cfg(test)]` (or `crates/storage/src/lib.rs`), add `durable_delete_waits_before_map_remove`: `delete_row` on a persistent container does not remove the in-memory row until the durable-delete hook returns (data-model.md §3 Durability)

### Implementation for Foundation

- [ ] T013 [P] Add `ProtocolFamily::MongoDb` and MongoDB header peek (OP_MSG `2013` or known legacy opcode → match; else mismatch) in `crates/protocol-core/src/signature.rs` using `DEFAULT_HANDSHAKE_TIMEOUT`
- [ ] T014 Implement the mismatch response body as OP_MSG `{ok:0, code:17, errmsg:"protocol_mismatch"}` in `crates/protocol-core/src/errors.rs` for `ProtocolFamily::MongoDb`
- [ ] T015 [P] Extend `crates/release-profile/src/handlers.rs`: `mongodb` in `CP_ONLY_REQUIRED` / complete-product name list; `FIRST_BINARY_FORBIDDEN` includes `mongodb`; `first_binary_handler_names()` omits it (FR-MDB-002)
- [ ] T016 [P] Append `mongodb` only to `DialectProfile::CompleteProduct::protocol_handlers` in `crates/compat/src/profile.rs`; leave `HandlersComplete` at eight protocol names (plan.md)
- [ ] T017 Implement `delete_kv_durable_blocking` for `WalRecordType::Delete` in `crates/storage/src/lib.rs` on the same blocking pool as durable put
- [ ] T018 Wire durable delete hook in `crates/types/src/catalog.rs::delete_row` so persistent containers call the hook before map remove; memory mode no-ops (data-model.md §3)
- [ ] T019 [P] Add `LiteralValue::Bson` in `crates/query/src/relational.rs` and document that columnar execution must return `NotSupported` if it sees that variant (plan.md)
- [ ] T020 [P] Add `AggFn::{First, Last, Push, AddToSet}` in `crates/query/src/request.rs` and extend any `match` exhaustiveness sites in `crates/query/src/engine.rs`
- [ ] T021 Add `document_store` operation name `scan` in `crates/query/src/planner.rs` `operations_for_type` beside existing put/get/delete/search
- [ ] T022 Create `crates/query/src/document_scan.rs` with a stub `execute_document_scan` called from `crates/query/src/engine.rs::execute_relational` when all scan sources are `L3Model::DocumentStore`; export the module from `crates/query/src/lib.rs`
- [ ] T023 Extend `PrincipalRecord::set_password` in `crates/authz/src/principal.rs` to populate `ScramVerifier` (`salt`, `iterations`, `stored_key`, `server_key`) alongside the existing basic verifier (plan.md Auth)
- [ ] T024 Add `mongodb` to `crates/node/src/lib.rs` `HANDLER_NAMES`, register `MongoDbPortHandler` in `Node::boot`, and add `crates/node/src/handler/mongodb.rs` mirroring `handler/webdav.rs` shape
- [ ] T025 Implement named refusal helpers and MongoDB error document builders in `crates/handler-mongodb/src/error.rs` (`not_supported:<name>`, `limit_exceeded:*`, `DuplicateKey` code 11000)
- [ ] T026 Implement connection accept loop skeleton, connection cap, and `peek_signature` dispatch in `crates/handler-mongodb/src/handler.rs` (no application commands yet beyond handshake stubs)

**Checkpoint**: T008–T012 fail then pass; `cargo test -p spacestorage-protocol-core --lib signature` and `cargo test -p spacestorage-query --lib document_scan` compile; first-binary fence tests green.

---

## Phase 3: User Story 1 — Handshake, authentication, namespace binding (Priority: P1) 🎯 MVP

**Goal**: Standalone `hello` / `isMaster`, `buildInfo`, `ping`, SCRAM-SHA-256, per-command database namespace authorization, legacy opcode refusal, no compression.

**Independent Test**: `cargo test -p spacestorage-conformance --test mongodb_handshake --test mongodb_auth --test mongodb_wire` (legacy + compression negatives).

### Tests for User Story 1

- [ ] T027 [P] [US1] In `crates/conformance/tests/mongodb_handshake.rs`, add `standalone_hello`: `hello` and `isMaster` return `isWritablePrimary: true`, no `setName`/`hosts`/`msg:"isdbgrid"`, omit `logicalSessionTimeoutMinutes` and `$clusterTime`, wire versions 6–17, `compression: []` (MDB-HS-001, FR-MDB-010/004, `contracts/wire.md`)
- [ ] T028 [P] [US1] In `crates/conformance/tests/mongodb_handshake.rs`, add `build_info_ping`: `buildInfo` and `ping` succeed without a user-database namespace (MDB-HS-002, FR-MDB-011)
- [ ] T029 [P] [US1] In `crates/conformance/tests/mongodb_auth.rs`, add `scram_sha256_ok`: SCRAM-SHA-256 happy path against namespace N, then a command on database N succeeds (MDB-AUTH-001)
- [ ] T030 [P] [US1] In `crates/conformance/tests/mongodb_auth.rs`, add `unbound_principal`: credential with **no namespace binding** fails authentication and no catalog call occurs (MDB-AUTH-002, FR-MDB-023)
- [ ] T031 [P] [US1] In `crates/conformance/tests/mongodb_auth.rs`, add `mechanism_refused`: SCRAM-SHA-1, X.509, and LDAP are **refused by mechanism name**; `saslSupportedMechs` lists only `SCRAM-SHA-256` (MDB-AUTH-003, FR-MDB-021)
- [ ] T032 [P] [US1] In `crates/conformance/tests/mongodb_wire.rs`, add `legacy_opcode_refused`: raw `OP_QUERY` / `OP_INSERT` / `OP_UPDATE` / `OP_DELETE` / `OP_GET_MORE` frames receive a protocol error naming the opcode within one second (MDB-WIRE-002, FR-MDB-003)
- [ ] T033 [P] [US1] In `crates/conformance/tests/mongodb_wire.rs`, add `compression_refused`: `OP_COMPRESSED` refused by name; `hello` does not advertise compression (MDB-WIRE-003)
- [ ] T034 [P] [US1] In `crates/conformance/tests/mongodb_auth.rs`, add `wrong_password_and_wrong_namespace`: bad proof fails; authenticated principal attempting database M ≠ allowed namespace gets authorization failure with no data access (FR-MDB-022)

### Implementation for User Story 1

- [ ] T035 [US1] Implement OP_MSG read/write (kind-0 body, kind-1 document sequences), legacy opcode detection, and refusal documents in `crates/handler-mongodb/src/wire.rs`
- [ ] T036 [US1] Implement `saslStart` / `saslContinue` SCRAM-SHA-256 in `crates/handler-mongodb/src/auth.rs` using `PrincipalRecord::scram` and the principal store; after proof, call `admit_tenant_login` and **refuse the session** when the principal has **no namespace binding** (including admin); refuse `users` / `roles` admin commands by name (FR-MDB-023/024)
- [ ] T037 [US1] Implement `hello`, `isMaster`, `buildInfo`, and `ping` command replies in `crates/handler-mongodb/src/command.rs` per `contracts/wire.md` (standalone fields, live `limits` for `maxBsonObjectSize` / `maxMessageSizeBytes`)
- [ ] T038 [US1] Enforce session states in `crates/handler-mongodb/src/handler.rs`: `hello`, `isMaster`, `buildInfo`, and `ping` without auth; all other commands require an authenticated principal (unbound principals, including admin, never reach this state — authentication fails in T036); each command's database name selects namespace with authorization failure when not allowed (data-model.md §1, FR-MDB-022/023)

**Checkpoint**: US1 Independent Test green; MVP is a authenticated standalone MongoDB port.

---

## Phase 4: User Story 2 — Document CRUD on a document collection (Priority: P1)

**Goal**: Default `document_store` create, insert/find/update/delete/bulkWrite on the closed operator lists; canonical `_id` keys; generated ObjectId; ordered vs unordered bulk semantics.

**Independent Test**: `cargo test -p spacestorage-conformance --test mongodb_crud`.

### Tests for User Story 2

- [ ] T039 [P] [US2] In `crates/conformance/tests/mongodb_crud.rs`, add `id_round_trip`: insert, `find` by `_id`, update, delete on a new collection; BSON bytes round-trip (MDB-CRUD-001)
- [ ] T040 [P] [US2] In `crates/conformance/tests/mongodb_crud.rs`, add `generated_object_id`: insert omitting `_id` generates **ObjectId**, persists on document, returns `insertedId` (MDB-CRUD-002, FR-MDB-055)
- [ ] T041 [P] [US2] In `crates/conformance/tests/mongodb_crud.rs`, add `filter_matrix`: closed find operators on dotted paths including comparison, logical, element, array, regex; comparisons follow **MongoDB BSON type ordering** (MDB-CRUD-003, FR-MDB-051/056)
- [ ] T042 [P] [US2] In `crates/conformance/tests/mongodb_crud.rs`, add `update_matrix`: replacement and `$set`, `$unset`, `$inc`, `$mul`, `$min`, `$max`, `$rename`, `$push`, `$pull`, `$pop`, `$addToSet` with upsert and multi (MDB-CRUD-004, FR-MDB-053)
- [ ] T043 [P] [US2] In `crates/conformance/tests/mongodb_crud.rs`, add `bulk_ordered_unordered`: **`ordered: true`** stops at first error keeping earlier successes; **`ordered: false`** continues, reports each error, does not roll back earlier successes (MDB-CRUD-005, FR-MDB-057)
- [ ] T044 [P] [US2] In `crates/conformance/tests/mongodb_crud.rs`, add `unsupported_operator_refused`: `$expr` in filter and unsupported update operator refuse by name with document unchanged (FR-MDB-054)

### Implementation for User Story 2

- [ ] T045 [US2] Implement catalog key encode/decode for `_id` in `crates/handler-mongodb/src/command.rs` (UTF-8 string rule vs `mdb1:` + hex per data-model.md §3 Canonical `_id` key)
- [ ] T046 [US2] Implement `insert` with ObjectId generation via the `bson` crate when `_id` omitted; enforce `Limits::check_key` and `Limits::check_value` before `put` (data-model.md §3 Size)
- [ ] T047 [US2] Implement `find` / `update` / `delete` / `bulkWrite` classification and catalog `get`/`put`/`delete_row` paths in `crates/handler-mongodb/src/command.rs`
- [ ] T048 [US2] Lower closed find filters to `RelationalPlan` in `crates/handler-mongodb/src/lower.rs` using `Filter` / `Expr::Call` names `mdb_exists`, `mdb_type`, `mdb_regex`, `mdb_size`, `mdb_elem_match` (one-level `$elemMatch` only)
- [ ] T049 [US2] Implement update operators and replacement documents in `crates/handler-mongodb/src/update.rs`, then durable `put` through the catalog hook
- [ ] T050 [US2] Implement `bulkWrite` batch semantics in `crates/handler-mongodb/src/command.rs`: ordered stops at first error; unordered per-operation errors; unsupported operation type refuses whole batch (FR-MDB-057, spec edge cases)
- [ ] T051 [US2] Implement BSON comparison precedence in `crates/query/src/document_scan.rs` for filters and sorts (numeric cross-type compare; type precedence per data-model.md §8 / FR-MDB-056)

**Checkpoint**: US2 CRUD conformance green.

---

## Phase 5: User Story 3 — Cursors, limits, and server default timeout (Priority: P1)

**Goal**: sort/skip/limit/projection, `getMore` / `killCursors`, default `maxTimeMS` → 30s `QueryOptions.timeout`, result cap without silent truncation.

**Independent Test**: `cargo test -p spacestorage-conformance --test mongodb_cursor`.

### Tests for User Story 3

- [ ] T052 [P] [US3] In `crates/conformance/tests/mongodb_cursor.rs`, add `cursor_walk`: large `find` with sort, skip, limit, inclusion/exclusion projection; walk with `getMore` until exhausted; `killCursors` mid-stream fails further `getMore` (MDB-CUR-001)
- [ ] T053 [P] [US3] In `crates/conformance/tests/mongodb_cursor.rs`, add `default_timeout`: operation without `maxTimeMS` aborts with code **50** (`MaxTimeMSExpired`) after server default (30s); operation with explicit `maxTimeMS` aborts with code **50** when that deadline is exceeded — no silent partial success (MDB-CUR-002, FR-MDB-045)
- [ ] T054 [P] [US3] In `crates/conformance/tests/mongodb_cursor.rs`, add `result_limit_not_truncated`: result exceeding `limits.max_result` fails `find` with `limit_exceeded:result` and does not return a shortened batch plus cursor (data-model.md §6)

### Implementation for User Story 3

- [ ] T105 [US3] Lower find `sort`, `skip`, `limit`, and inclusion/exclusion **projection** to `RelationalPlan` in `crates/handler-mongodb/src/lower.rs` before cursor materialization (FR-MDB-052)
- [ ] T055 [US3] Materialize find/aggregate results under `Limits::check_result` and connection-local cursor map in `crates/handler-mongodb/src/cursor.rs` (same shape as `CursorPortal`)
- [ ] T056 [US3] Implement `getMore` and `killCursors` in `crates/handler-mongodb/src/command.rs`; `getMore` on another database is authorization failure (data-model.md §6 `namespace`)
- [ ] T057 [US3] Map client `maxTimeMS` to `QueryOptions.timeout` as the command deadline (code **50** on expiry); when `maxTimeMS` is omitted, apply built-in **30s** default in `crates/handler-mongodb/src/command.rs` and propagate through `PlannerEngine::execute_relational` (FR-MDB-045, `contracts/concerns.md`)

**Checkpoint**: US3 cursor and timeout tests green.

---

## Phase 6: User Story 4 — Indexes and query planning (Priority: P1)

**Goal**: Index sidecar `__mdb.idx.<collection>`, single/compound/unique/multikey/TTL indexes, prefix `IXSCAN`, TTL visibility and background delete, refused index kinds.

**Independent Test**: `cargo test -p spacestorage-conformance --test mongodb_index`.

### Tests for User Story 4

- [ ] T058 [P] [US4] In `crates/conformance/tests/mongodb_index.rs`, add `index_kinds`: create single-field, compound, unique, multikey, and TTL indexes; `listIndexes` reports them (MDB-IDX-001, FR-MDB-060)
- [ ] T059 [P] [US4] In `crates/conformance/tests/mongodb_index.rs`, add `duplicate_key`: unique violation returns duplicate-key error 11000 and **no document is written** for that operation (MDB-IDX-002, FR-MDB-101)
- [ ] T060 [P] [US4] In `crates/conformance/tests/mongodb_index.rs`, add `explain_prefix`: `explain` on `find` reports `IXSCAN` when predicate matches compound **prefix** (MDB-IDX-003, FR-MDB-061)
- [ ] T061 [P] [US4] In `crates/conformance/tests/mongodb_index.rs`, add `ttl_visibility`: documents whose TTL instant is past are **excluded immediately** from `find` and `aggregation`; physical deletion within **60 seconds** using indexed date + `expireAfterSeconds` (MDB-IDX-004, FR-MDB-102, data-model.md §9)
- [ ] T062 [P] [US4] In `crates/conformance/tests/mongodb_index.rs`, add `index_kind_refused`: geospatial, text, hashed, partial, wildcard, collation refused **by name** at `createIndexes` (MDB-IDX-005, FR-MDB-062)
- [ ] T063 [P] [US4] In `crates/conformance/tests/mongodb_index.rs`, add `drop_indexes_updates_catalog`: `dropIndexes` removes definition and entries; `create` refuses collection names starting with `__mdb.` (data-model.md §2 Name / §4)

### Implementation for User Story 4

- [ ] T064 [US4] Implement sibling index container `__mdb.idx.<collection>` (`kv_store`, same namespace/mode) with `__def/` definitions and `k/<index id>/…` entries in `crates/handler-mongodb/src/command.rs` (data-model.md §4–§5)
- [ ] T065 [US4] Implement order-preserving index key encoding and comparison segments in `crates/handler-mongodb/src/command.rs` per data-model.md §8; descending field inverts segment bytes
- [ ] T066 [US4] On insert/update/delete, maintain index entries in one logical write with unique pre-check and durable put under the coordinating node's **catalog lock**, plus compensating durable delete on index failure (data-model.md §5 Maintenance; no Raft leadership or cluster-wide conditional quorum in this feature)
- [ ] T067 [US4] Implement prefix index access path inside `crates/query/src/document_scan.rs` (`scan` sidecar → `get` documents); `explain` returns `IXSCAN` or `COLLSCAN`
- [ ] T068 [US4] Drop expired documents from scan results before `Filter`; hide expired on `_id` `get` in `crates/handler-mongodb/src/command.rs` (data-model.md §9)
- [ ] T069 [US4] Add node TTL background task in `crates/node/src/lib.rs` (every **30** seconds, cancelled with node) calling durable delete for expired keys — not on the accept loop (plan.md TTL, FR-MDB-102)

**Checkpoint**: US4 index and TTL tests green.

---

## Phase 7: User Story 5 — Closed aggregation pipeline (Priority: P1)

**Goal**: Closed stages and accumulators; same-database `$lookup` equi-join; foreign-database and unsupported stages refused.

**Independent Test**: `cargo test -p spacestorage-conformance --test mongodb_agg`.

### Tests for User Story 5

- [ ] T070 [P] [US5] In `crates/conformance/tests/mongodb_agg.rs`, add `pipeline_fixtures`: each allowed stage `$match`, `$project`, `$addFields`, `$unset`, `$group` (allowed accumulators), `$sort`, `$limit`, `$skip`, `$unwind`, `$lookup`, `$count`, `$sortByCount` (MDB-AGG-001, FR-MDB-070/071)
- [ ] T071 [P] [US5] In `crates/conformance/tests/mongodb_agg.rs`, add `stage_refused`: `$facet`, `$graphLookup`, `$out`, `$merge`, and `$lookup` with foreign `from` in another database or a **non-`document_store`** collection return **not-supported** naming the stage and execute nothing (MDB-AGG-002, FR-MDB-072/073)

### Implementation for User Story 5

- [ ] T072 [US5] Lower closed aggregation stages to `RelationalPlan` nodes (`Filter`, `Project`, `Sort`, `Limit`, `Aggregate`, `ArrayJoin`, `Join`) in `crates/handler-mongodb/src/lower.rs` per plan.md table
- [ ] T073 [US5] Implement `$group` accumulators `$first`, `$last`, `$push`, `$addToSet` in `crates/query/src/document_scan.rs` alongside existing `AggFn` variants
- [ ] T074 [US5] Implement `$lookup` as `JoinKind::Inner` on same-database document collections only; refuse non-document foreign collections before planning
- [ ] T075 [US5] Refuse `preserveNullAndEmptyArrays` and unsupported stages by name in `crates/handler-mongodb/src/command.rs` before execution

**Checkpoint**: US5 aggregation tests green.

---

## Phase 8: User Story 6 — Catalog, stats, and explain (Priority: P1)

**Goal**: Scoped `listDatabases`, collection lifecycle, honest stats/explain without shard/replica fabrication.

**Independent Test**: `cargo test -p spacestorage-conformance --test mongodb_catalog`.

### Tests for User Story 6

- [ ] T076 [P] [US6] In `crates/conformance/tests/mongodb_catalog.rs`, add `list_databases_scoped`: two principals see only namespaces they may use (MDB-CAT-001, FR-MDB-080)
- [ ] T077 [P] [US6] In `crates/conformance/tests/mongodb_catalog.rs`, add `lifecycle`: `listCollections`, `create` (default `document_store`), `drop`, `dropDatabase`, `renameCollection` within authorization; `listCollections` hides `__mdb.*` (MDB-CAT-002, FR-MDB-030/031)
- [ ] T078 [P] [US6] In `crates/conformance/tests/mongodb_catalog.rs`, add `stats_honest`: `collStats`, `dbStats`, and `explain` on find/aggregate are structurally valid, reflect real stats/plan, no fabricated replica/shard fields (MDB-CAT-003, FR-MDB-081)

### Implementation for User Story 6

- [ ] T079 [US6] Implement `listDatabases`, `listCollections`, `create`, `drop`, `dropDatabase`, `renameCollection` via `ContainerCatalog` in `crates/handler-mongodb/src/command.rs`; cross-namespace rename refused; sibling index rename/drop with collection (data-model.md §2)
- [ ] T080 [US6] Implement documented `type` on `create` through `L3Model::parse` (including `timeseries` and `search_index` machine names); refuse MongoDB-native keys `timeseries` (object), `capped`, `viewOn`, `clusteredIndex`, `validator`, `validationLevel`, and `validationAction` by name before create; fail with `schema_required` when the model requires a schema and the command supplies none (FR-MDB-032, `contracts/refusals.md`)
- [ ] T081 [US6] Implement `collStats`, `dbStats`, and command-level `explain` wiring to planner output in `crates/handler-mongodb/src/command.rs`

**Checkpoint**: US6 catalog tests green.

---

## Phase 9: User Story 7 — Write/read concern and cross-protocol visibility (Priority: P1)

**Goal**: Quorum mapping, journaled durability ack, read concern local/majority; cross-protocol read of BSON documents.

**Independent Test**: `cargo test -p spacestorage-conformance --test mongodb_concern --test mongodb_cross`.

### Tests for User Story 7

- [ ] T082 [P] [US7] In `crates/conformance/tests/mongodb_concern.rs`, add `write_concern`: explicit unsatisfiable `w` rejected before put; default `w` clamped and reported in ack (MDB-CON-001, FR-MDB-040/041)
- [ ] T083 [P] [US7] In `crates/conformance/tests/mongodb_concern.rs`, add `journaled`: `j: true` succeeds only after durable put/delete hook returns (MDB-CON-002, FR-MDB-042)
- [ ] T084 [P] [US7] In `crates/conformance/tests/mongodb_concern.rs`, add `read_concern`: `local` / `majority` map to read quorum; `linearizable` and `snapshot` **refused by name** (MDB-CON-003, FR-MDB-043/044)
- [ ] T085 [P] [US7] In `crates/conformance/tests/mongodb_cross.rs`, add `redis_get_bson`: document inserted via MongoDB read back through Redis `GET` as the same BSON blob on the same namespace/container (MDB-X-001, SC-MDB-003)
- [ ] T086 [P] [US7] In `crates/conformance/tests/mongodb_cross.rs`, add `kv_fallback`: non-document `type` collection reads/writes `{ "_id": "<catalog key>", "value": BinData(0, …) }` per data-model.md §7 Canonical fallback (MDB-X-002)

### Implementation for User Story 7

- [ ] T087 [US7] Map write concern `w` and read concern to `QueryOptions.quorum_write` / `quorum_read` in `crates/handler-mongodb/src/command.rs`; refuse `w:0` with `not_supported:w0`; refuse memory-mode `j: true` with `quorum_unsatisfiable:j`; explicit unsatisfiable `w` **greater than zero** stays `quorum_unsatisfiable` (plan.md concerns table, `contracts/concerns.md`)
- [ ] T088 [US7] Report clamped default write concern in command replies where the protocol exposes acknowledgment details (FR-MDB-041)
- [ ] T089 [US7] Implement canonical fallback read/write for non-`document_store` containers in `crates/handler-mongodb/src/command.rs`; refuse non-`_id` predicates on those models (contracts/canonical-fallback.md)

**Checkpoint**: US7 concern and cross-protocol tests green.

---

## Phase 10: User Story 8 — Honest refusals for out-of-scope MongoDB features (Priority: P1)

**Goal**: Named not-supported for replica set, sharding, transactions, change streams, JS operators, admin user commands — zero side effects.

**Independent Test**: `cargo test -p spacestorage-conformance --test mongodb_refuse`.

### Tests for User Story 8

- [ ] T090 [P] [US8] In `crates/conformance/tests/mongodb_refuse.rs`, add `topology_and_txn`: `rs.initiate`, sharding/chunk commands, `startTransaction` / `commitTransaction` / `abortTransaction`, `watch` / tailable cursor each assert `not_supported:<name>` and unchanged catalog (MDB-NO-001/002, FR-MDB-090/093/092)
- [ ] T091 [P] [US8] In `crates/conformance/tests/mongodb_refuse.rs`, add `admin_and_js`: `$where`, `createUser`, geospatial index create, GridFS commands refuse by name with no data change (FR-MDB-091/094/095)

### Implementation for User Story 8

- [ ] T092 [US8] Implement classify-before-execute closed command list and topology refusal table in `crates/handler-mongodb/src/command.rs` per `contracts/refusals.md` — no fabricated replica-set metadata (FR-MDB-103)
- [ ] T093 [US8] Ensure refused commands do not call `ContainerCatalog` mutators in `crates/handler-mongodb/src/handler.rs` (data-model.md §10 State transitions)

**Checkpoint**: US8 refusal probes green; SC-MDB-002 satisfied for named probes.

---

## Phase 11: User Story 9 — Size limits and wrong-protocol guard (Priority: P2)

**Goal**: Named limit errors for document/command/result/connection caps; wrong-protocol guard already partially in US1 — complete limits surface.

**Independent Test**: `cargo test -p spacestorage-conformance --test mongodb_limits --test mongodb_wire`.

### Tests for User Story 9

- [ ] T094 [P] [US9] In `crates/conformance/tests/mongodb_limits.rs`, add `named_caps`: oversized document insert → `limit_exceeded:value` and no store; oversized command → `limit_exceeded:query_text`; connection cap → named limit error (MDB-LIM-001, FR-MDB-100)
- [ ] T095 [P] [US9] In `crates/conformance/tests/mongodb_wire.rs`, add `op_msg_round_trip`: kind-0 and kind-1 OP_MSG framing round-trip for a trivial command (MDB-WIRE-001)

### Implementation for User Story 9

- [ ] T096 [US9] Enforce `Limits::check_key`, `check_value`, `check_query_text`, `check_result`, and entrypoint connection caps at the handler boundary in `crates/handler-mongodb/src/handler.rs` and `command.rs` without silent truncation; reject `insert` / `update` / `delete` / `bulkWrite` batches larger than advertised `maxWriteBatchSize` (**1000**) with a named limit error and **write nothing** from that batch (`contracts/commands.md`)

**Checkpoint**: US9 limits tests green.

---

## Phase 12: Polish & Cross-Cutting Concerns

**Purpose**: Capability matrix evidence (FR-MDB-110), driver interop (FR-MDB-112), observability, merge gate, documentation sync.

- [ ] T097 [P] Update row `status` and keep `evidence` paths accurate in `specs/026-mongodb-protocol/contracts/mongodb-capability-table.json` and `contracts/capability-matrix.md` when each named conformance test passes (FR-MDB-110)
- [ ] T098 [P] Add Prometheus counters/histograms `spacestorage_mongodb_commands_total`, `spacestorage_mongodb_command_seconds`, `spacestorage_mongodb_refusals_total`, `spacestorage_mongodb_ttl_deletes_total` with labels `namespace`, `op`, and `reason` on refusals in `crates/handler-mongodb/src/handler.rs`
- [ ] T099 Add handler-crate unit tests in `crates/handler-mongodb/src/wire.rs` and `crates/handler-mongodb/src/auth.rs` for OP_MSG section parsing and SCRAM message formatting (supplement to conformance)
- [ ] T100 Implement `tests/mongodb-interop/harness/run.sh` documenting mongosh + one official driver flow from `quickstart.md` §3 (authenticate → create → insert → find → update → delete → unique index → closed aggregation) for FR-MDB-112 / SC-MDB-001
- [ ] T101 [P] Add refusal probe script or README steps in `tests/mongodb-interop/README.md` for `replSetInitiate` and `commitTransaction` naming the command (Definition of Done item 4)
- [ ] T102 Run `cargo test -p spacestorage-conformance` and fix any regressions in existing profiles; MongoDB suites must pass with no new Cargo feature (Definition of Done item 6)
- [ ] T103 Run `cargo test -p spacestorage-handler-mongodb` and `cargo test -p spacestorage-query --lib document_scan` per `quickstart.md` merge gate list
- [ ] T104 [P] Document cross-protocol TTL and wrong-protocol checks in `specs/026-mongodb-protocol/quickstart.md` validation notes only if harness flags differ from conformance (no spec/plan edits)

**Checkpoint**: Full merge gate green; capability table rows `implemented` or `unsupported` with passing evidence; interop README documents live driver path.

---

## Dependencies & Execution Order

### Phase Dependencies

- **Setup (Phase 1)**: No dependencies — start immediately
- **Foundational (Phase 2)**: Depends on Setup — **blocks all user stories**
- **User Stories (Phases 3–11)**: Depend on Foundational; recommended order US1 → US2 → … → US9 (later stories assume earlier command/wire pieces)
- **Polish (Phase 12)**: Depends on all desired user stories complete

### User Story Dependencies

| Story | Depends on | Independent test binary |
| --- | --- | --- |
| US1 | Foundational | `mongodb_handshake`, `mongodb_auth`, `mongodb_wire` |
| US2 | US1 (auth) | `mongodb_crud` |
| US3 | US2 (find) | `mongodb_cursor` |
| US4 | US2 | `mongodb_index` |
| US5 | US2, US4 (explain optional) | `mongodb_agg` |
| US6 | US1 | `mongodb_catalog` |
| US7 | US2 | `mongodb_concern`, `mongodb_cross` |
| US8 | US1 | `mongodb_refuse` |
| US9 | US1 | `mongodb_limits` |

### Parallel Opportunities

- Setup tasks T002–T007 marked `[P]` touch different files
- Foundational tests T008–T012 and implementation T013–T016, T019–T020 can proceed in parallel where marked
- After Foundational, US6/US8/US9 can start once US1 lands; US2 blocks US3–US5 and US7
- Within each story, tests marked `[P]` are parallel; implementation tasks on the same file are sequential

### Parallel Example: User Story 2

```bash
# Run all US2 tests together (different files, same binary):
cargo test -p spacestorage-conformance --test mongodb_crud filter_matrix
cargo test -p spacestorage-conformance --test mongodb_crud update_matrix
cargo test -p spacestorage-conformance --test mongodb_crud bulk_ordered_unordered
```

---

## Implementation Strategy

### MVP First (User Story 1 Only)

1. Complete Phase 1 Setup
2. Complete Phase 2 Foundational
3. Complete Phase 3 User Story 1
4. **STOP and VALIDATE**: handshake + SCRAM + legacy opcode refusals on a live loopback port

### Incremental Delivery

1. US1 → US2 (CRUD) → US3 (cursors) delivers driver-shaped read/write
2. US4 + US5 add indexes and aggregation required by SC-MDB-001
3. US6–US9 + Polish close catalog, concerns, refusals, limits, matrix, and merge gate

### Parallel Team Strategy

- Developer A: Foundational + US1 + US8
- Developer B: US2 + US3 + US9
- Developer C: US4 + US5 + query `document_scan`
- Developer D: US6 + US7 + cross-protocol

---

## Notes

- Do not add a `mongodb` Cargo feature on `node` or `conformance` (plan.md, research R7)
- Do not use `search_index` for MongoDB indexes — sidecar `__mdb.idx.<collection>` only (data-model.md §2 Sibling)
- `bulkWrite`, TTL, and `_id` rules are quoted from spec clarifications and data-model.md in the task text — do not reinterpret at implement time
- Mark tasks `[X]` only when the named test passes or the file behavior is proven; Do not mass-check historical rows