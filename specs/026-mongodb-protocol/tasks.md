---
description: "Task list for MongoDB wire protocol (complete product)"
---

# Tasks: MongoDB Wire Protocol (Complete Product)

**Input**: Design documents from `/specs/026-mongodb-protocol/`

**Prerequisites**: [plan.md](plan.md), [spec.md](spec.md), [research.md](research.md), [data-model.md](data-model.md), [contracts/](contracts/), [quickstart.md](quickstart.md)

**Tests**: Mandatory (FR-MDB-110, FR-MDB-111, FR-MDB-112, Definition of Done). Test tasks come **first** in each user-story phase and are expected to fail until the implementation tasks in that phase land.

**Task count**: 108 tasks (T001–T104 plus T044a, T048a, T054a, T077a)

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

- [X] T001 Add workspace member `crates/handler-mongodb/Cargo.toml` (depends on workspace `bson` 3.1, **not** the `mongodb` driver crate) and `crates/handler-mongodb/src/lib.rs`; register the crate in the root `Cargo.toml`
- [X] T002 [P] Add the `bson` crate to the workspace `Cargo.toml` `[workspace.dependencies]` and wire it only through `handler-mongodb` (no new protocol Cargo feature)
- [X] T003 [P] Create module stubs and `pub mod` declarations in `crates/handler-mongodb/src/` for `handler.rs`, `wire.rs`, `auth.rs`, `command.rs`, `lower.rs`, `update.rs`, `cursor.rs`, `error.rs` per plan.md
- [X] T004 [P] Add `crates/handler-mongodb/README.md` documenting the complete-product-only handler, `cargo test -p spacestorage-handler-mongodb`, and the `entrypoint_unknown_handler` first-binary fence
- [X] T005 [P] Add shared live harness `crates/conformance/tests/support/mongodb_live.rs` (boot loopback MongoDB entrypoint over a shared `ContainerCatalog`, SCRAM principal with namespace binding, OP_MSG request helpers) and register `pub mod mongodb_live;` in `crates/conformance/tests/support/mod.rs`
- [X] T006 [P] Scaffold compiling conformance binaries with `#[ignore]` placeholders: `crates/conformance/tests/mongodb_wire.rs`, `mongodb_profile.rs`, `mongodb_handshake.rs`, `mongodb_auth.rs`, `mongodb_crud.rs`, `mongodb_cursor.rs`, `mongodb_index.rs`, `mongodb_agg.rs`, `mongodb_catalog.rs`, `mongodb_concern.rs`, `mongodb_cross.rs`, `mongodb_refuse.rs`, `mongodb_limits.rs`
- [X] T007 [P] Scaffold `tests/mongodb-interop/{README.md,docker-compose.yml,harness/}` for FR-MDB-112 (mongosh + one official driver against a live `spacestoraged`; images must not build the server binary)

**Checkpoint**: `cargo check -p spacestorage-handler-mongodb` and `cargo check -p spacestorage-conformance` succeed with ignored tests only.

---

## Phase 2: Foundational (Blocking Prerequisites)

**Purpose**: Protocol peek, release-profile fence, durable delete seam, query `document_scan` skeleton, node registration, SCRAM verifier fill. **No user-story command surface until this checkpoint.**

**⚠️ CRITICAL**: User story phases depend on this phase.

### Tests for Foundation

> Write these first; they MUST fail until the implementation tasks below land.

- [X] T008 [P] In `crates/conformance/tests/mongodb_profile.rs`, add `first_binary_unknown_handler`: config with `handler mongodb` fails `parse_validate` with `entrypoint_unknown_handler` when using `first_binary_handler_names()` and `ValidateOptions::first_binary()` (MDB-FB-001)
- [X] T009 [P] In `crates/conformance/tests/mongodb_profile.rs`, add `complete_product_registers`: `built_handler_names()` contains `mongodb`; `DialectProfile::HandlersComplete::protocol_handlers` does not; `DialectProfile::CompleteProduct::protocol_handlers` does (MDB-FB-002)
- [X] T010 [P] In `crates/conformance/tests/mongodb_wire.rs`, add `wrong_protocol_one_second`: non-MongoDB first bytes on the entrypoint receive an OP_MSG `{ok:0, errmsg: "protocol_mismatch", code: 17}` within one second (MDB-WIRE-004, FR-MDB-005, SC-MDB-005)
- [X] T012 [P] In `crates/types/src/catalog.rs` `#[cfg(test)]` (or `crates/storage/src/lib.rs`), add `durable_delete_waits_before_map_remove`: `delete_row` on a persistent container does not remove the in-memory row until the durable-delete hook returns (data-model.md §3 Durability)

> The `_id` catalog-key round-trip test lives in Phase 4 (T011) because the encoding it exercises is implemented by T045.

### Implementation for Foundation

- [X] T013 [P] Add `ProtocolFamily::MongoDb` and MongoDB header peek (OP_MSG `2013` or known legacy opcode → match; else mismatch) in `crates/protocol-core/src/signature.rs` using `DEFAULT_HANDSHAKE_TIMEOUT`
- [X] T014 Implement the mismatch response body as OP_MSG `{ok:0, code:17, errmsg:"protocol_mismatch"}` in `crates/protocol-core/src/errors.rs` for `ProtocolFamily::MongoDb`
- [X] T015 [P] Extend `crates/release-profile/src/handlers.rs`: `mongodb` in `CP_ONLY_REQUIRED` / complete-product name list; `FIRST_BINARY_FORBIDDEN` includes `mongodb`; `first_binary_handler_names()` omits it (FR-MDB-002)
- [X] T016 [P] Append `mongodb` only to `DialectProfile::CompleteProduct::protocol_handlers` in `crates/compat/src/profile.rs`; leave `HandlersComplete` at eight protocol names (plan.md)
- [X] T017 Implement `delete_kv_durable_blocking` for `WalRecordType::Delete` in `crates/storage/src/lib.rs` on the same blocking pool as durable put
- [X] T018 Wire durable delete hook in `crates/types/src/catalog.rs::delete_row` so persistent containers call the hook before map remove; memory mode no-ops (data-model.md §3)
- [X] T019 [P] Add `LiteralValue::Bson` in `crates/query/src/relational.rs` and document that columnar execution must return `NotSupported` if it sees that variant (plan.md)
- [X] T020 [P] Add `AggFn::{First, Last, Push, AddToSet}` in `crates/query/src/request.rs` and extend any `match` exhaustiveness sites in `crates/query/src/engine.rs`
- [X] T021 Add `document_store` operation name `scan` in `crates/query/src/planner.rs` `operations_for_type` beside existing put/get/delete/search
- [X] T022 Create `crates/query/src/document_scan.rs` with a stub `execute_document_scan` called from `crates/query/src/engine.rs::execute_relational` when all scan sources are `L3Model::DocumentStore`; export the module from `crates/query/src/lib.rs`
- [X] T023 Extend `PrincipalRecord::set_password` in `crates/authz/src/principal.rs` to populate `ScramVerifier` (`salt`, `iterations`, `stored_key`, `server_key`) alongside the existing basic verifier (plan.md Auth)
- [X] T024 Add `mongodb` to `crates/node/src/lib.rs` `HANDLER_NAMES`, register `MongoDbPortHandler` in `Node::boot`, and add `crates/node/src/handler/mongodb.rs` mirroring `handler/webdav.rs` shape (FR-MDB-001: dedicated port, not a shared entrypoint)
- [X] T025 Implement named refusal helpers and MongoDB error document builders in `crates/handler-mongodb/src/error.rs` (`not_supported:<name>`, `limit_exceeded:*`, `DuplicateKey` code 11000)
- [X] T026 Implement connection accept loop skeleton, connection cap, and `peek_signature` dispatch in `crates/handler-mongodb/src/handler.rs` (no application commands yet beyond handshake stubs); the command loop decodes every element name and refuses only names on the closed refusal lists — unrecognized request fields are ignored, never a parse error (FR-MDB-006)

**Checkpoint**: T008–T010 and T012 fail then pass; `cargo test -p spacestorage-protocol-core --lib signature` and `cargo test -p spacestorage-query --lib document_scan` compile; first-binary fence tests green.

---

## Phase 3: User Story 1 — Handshake, authentication, namespace binding (Priority: P1) 🎯 MVP

**Goal**: Standalone `hello` / `isMaster`, `buildInfo`, `ping`, SCRAM-SHA-256, per-command database namespace authorization, legacy opcode refusal, no compression.

**Independent Test**: `cargo test -p spacestorage-conformance --test mongodb_handshake --test mongodb_auth --test mongodb_wire` (legacy + compression negatives).

### Tests for User Story 1

- [X] T027 [P] [US1] In `crates/conformance/tests/mongodb_handshake.rs`, add `standalone_hello`: `hello` and `isMaster` return `isWritablePrimary: true` and `ismaster: true`, no `setName`/`hosts`/`passives`/`arbiters`/`msg:"isdbgrid"`, omit `logicalSessionTimeoutMinutes`, `$clusterTime`, and `operationTime`, wire versions 6–17; assert the reply contains **no `compression` field at all** (absence, not `compression: []`); with test limits where `max_value` ≠ `max_query_text`, assert `maxBsonObjectSize == min(limits.max_value, limits.max_query_text)` and `maxMessageSizeBytes == limits.max_query_text`, plus `maxWriteBatchSize == 1000` (MDB-HS-001, FR-MDB-010/004/104, `contracts/wire.md`)
- [X] T028 [P] [US1] In `crates/conformance/tests/mongodb_handshake.rs`, add `build_info_ping`: `buildInfo` and `ping` succeed without a user-database namespace; `buildInfo` returns `ok: 1` and `modules: []` with no fabricated replica/shard fields (`setName` absent, `hosts` absent, no `msg: "isdbgrid"`, no `shardName`); `ping` returns `{ok: 1}` (MDB-HS-002, FR-MDB-011, `contracts/wire.md`)
- [X] T029 [P] [US1] In `crates/conformance/tests/mongodb_auth.rs`, add `scram_sha256_ok`: SCRAM-SHA-256 happy path where the URI `authSource` names a database **different** from the data command's `$db` (both namespaces bound to the principal); after authentication the command on `$db` succeeds, proving authentication resolves against `authSource` and not `$db` (MDB-AUTH-001, FR-MDB-020/022)
- [X] T030 [P] [US1] In `crates/conformance/tests/mongodb_auth.rs`, add `unbound_principal`: a credential with **no namespace binding** fails authentication and no catalog call occurs; add `unbound_admin_refused`: the product `admin` principal with **no** namespace binding also fails authentication (`admit_tenant_login` alone would accept it), `hello` / `isMaster` / `buildInfo` / `ping` / `saslStart` / `saslContinue` still run, and every non-exempt command in `contracts/commands.md` is refused (`authentication_failed`, or `unauthorized:<database>` when it fails per command) with no catalog call (MDB-AUTH-002, FR-MDB-023)
- [X] T031 [P] [US1] In `crates/conformance/tests/mongodb_auth.rs`, add `mechanism_refused`: SCRAM-SHA-1, an X.509 client (`MONGODB-X509`), and an LDAP-configured client (it sends `PLAIN`) are refused, and the authentication error **echoes the exact mechanism string the client sent** — `not_supported:SCRAM-SHA-1`, `not_supported:MONGODB-X509`, `not_supported:PLAIN`, never `LDAP`; `saslSupportedMechs` lists only `SCRAM-SHA-256` (MDB-AUTH-003, FR-MDB-021, `contracts/refusals.md`)
- [X] T032 [P] [US1] In `crates/conformance/tests/mongodb_wire.rs`, add `legacy_opcode_refused`: raw `OP_QUERY` / `OP_INSERT` / `OP_UPDATE` / `OP_DELETE` / `OP_GET_MORE` frames receive a protocol error naming the opcode within one second (MDB-WIRE-002, FR-MDB-003)
- [X] T033 [P] [US1] In `crates/conformance/tests/mongodb_wire.rs`, add `compression_refused`: `OP_COMPRESSED` refused by name; `hello` does not advertise compression (MDB-WIRE-003)
- [X] T034 [P] [US1] In `crates/conformance/tests/mongodb_auth.rs`, add `wrong_password_and_wrong_namespace`: a bad proof fails with `AuthenticationFailed` (18); an authenticated principal whose `authSource` binding differs from `$db` attempting database M ≠ any allowed namespace gets `unauthorized:M` (13) with no data access; and an `authSource` the principal may not use fails authentication (18) even when `$db` is allowed — the `authSource` rule of FR-MDB-022

### Implementation for User Story 1

- [X] T035 [US1] Implement OP_MSG read/write (kind-0 body, kind-1 document sequences), legacy opcode detection, and refusal documents in `crates/handler-mongodb/src/wire.rs`; framing accepts any element name and any unlisted request field, refusing only the named list (legacy opcodes, `OP_COMPRESSED`, `checksumPresent`, `moreToCome`, unknown flag bits, `txnNumber` / transaction fields, `$clusterTime` / gossip) — a bare `lsid` and driver metadata are ignored (FR-MDB-003/004/006, `contracts/wire.md`)
- [X] T036 [US1] Implement `saslStart` / `saslContinue` SCRAM-SHA-256 in `crates/handler-mongodb/src/auth.rs` using `PrincipalRecord::scram` and the principal store; authorization for both commands resolves the URI **`authSource`** database string, not `$db` and not a data namespace; after proof, call `admit_tenant_login` and **refuse the session** with `AuthenticationFailed` (18) when the principal has **no namespace binding** (including admin), while a per-command binding miss is `Unauthorized` (13); refuse `users` / `roles` admin commands by name (FR-MDB-020/022/023/024). Refuse other mechanisms with `not_supported:<mechanism as the client sent>` (`SCRAM-SHA-1`, `MONGODB-X509`, `PLAIN`; never synthesize `LDAP`), and keep the post-admission namespace-resolution check beside the command classifier so a new command cannot skip it (plan.md Auth)
- [X] T037 [US1] Implement `hello`, `isMaster`, `buildInfo`, and `ping` command replies in `crates/handler-mongodb/src/command.rs` per `contracts/wire.md` (standalone fields, live `limits` for `maxBsonObjectSize` / `maxMessageSizeBytes`)
- [X] T038 [US1] Enforce session states in `crates/handler-mongodb/src/handler.rs`: `hello`, `isMaster`, `buildInfo`, and `ping` without auth; all other commands require an authenticated principal (unbound principals, including admin, never reach this state — authentication fails in T036); each command's database name selects namespace with authorization failure when not allowed (data-model.md §1, FR-MDB-022/023)

**Checkpoint**: US1 Independent Test green; MVP is a authenticated standalone MongoDB port.

---

## Phase 4: User Story 2 — Document CRUD on a document collection (Priority: P1)

**Goal**: Default `document_store` create, insert/find/update/delete/bulkWrite on the closed operator lists; canonical `_id` keys; generated ObjectId; ordered vs unordered bulk semantics; plus the `document_scan` executor in `crates/query` that evaluates the lowered `RelationalPlan` with BSON ordering.

**Independent Test**: `cargo test -p spacestorage-conformance --test mongodb_crud`.

### Tests for User Story 2

- [X] T039 [P] [US2] In `crates/conformance/tests/mongodb_crud.rs`, add `id_round_trip`: insert, `find` by `_id`, update, delete on a new collection; BSON bytes round-trip (MDB-CRUD-001)
- [X] T040 [P] [US2] In `crates/conformance/tests/mongodb_crud.rs`, add `generated_object_id`: insert omitting `_id` generates **ObjectId**, persists on document, returns `insertedId` (MDB-CRUD-002, FR-MDB-055)
- [X] T041 [P] [US2] In `crates/conformance/tests/mongodb_crud.rs`, add `filter_matrix`: closed find operators on dotted paths including comparison, logical, element, array, regex; comparisons follow **MongoDB BSON type ordering** (MDB-CRUD-003, FR-MDB-051/056)
- [X] T042 [P] [US2] In `crates/conformance/tests/mongodb_crud.rs`, add `update_matrix`: replacement and `$set`, `$unset`, `$inc`, `$mul`, `$min`, `$max`, `$rename`, `$push`, `$pull`, `$pop`, `$addToSet` with upsert and multi (MDB-CRUD-004, FR-MDB-053)
- [X] T043 [P] [US2] In `crates/conformance/tests/mongodb_crud.rs`, add `bulk_ordered_unordered`: **`ordered: true`** stops at first error keeping earlier successes; **`ordered: false`** continues, reports each error, does not roll back earlier successes (MDB-CRUD-005, FR-MDB-057)
- [X] T044 [P] [US2] In `crates/conformance/tests/mongodb_crud.rs`, add `unsupported_operator_refused`: `$expr` in filter and unsupported update operator refuse by name with document unchanged (FR-MDB-054); in the same binary add `fs_collections_ordinary`: `fs.files` and `fs.chunks` `insert` / `find` / `update` / `delete` succeed as ordinary user collections with no GridFS command set (MDB-CRUD-006, FR-MDB-095)
- [X] T044a [P] [US2] In `crates/conformance/tests/mongodb_crud.rs`, add `implicit_id_unique`: a duplicate `_id` on `insert`, on `bulkWrite` (`insertOne`), and on an inserting `upsert` fails with `DuplicateKey` (code 11000, `errmsg` names `_id_` and `keyValue._id`); the previously stored document and its index entries are unchanged and no row is overwritten (MDB-CRUD-007, FR-MDB-055/101, data-model.md §3)
- [X] T011 [P] [US2] In `crates/handler-mongodb/src/lib.rs` `#[cfg(test)]`, add `catalog_key_from_id_round_trip`: UTF-8 string `_id` with no U+0000 and not starting with `mdb1:` maps to the string itself; all other `_id` values map to `mdb1:` + lowercase hex of canonical BSON value per data-model.md §3 (Canonical `_id` key); decode is the inverse (moved from Phase 2 — T045 implements the rule it exercises)

### Implementation for User Story 2

- [X] T045 [US2] Implement catalog key encode/decode for `_id` in `crates/handler-mongodb/src/command.rs` (UTF-8 string rule vs `mdb1:` + hex per data-model.md §3 Canonical `_id` key)
- [X] T046 [US2] Implement `insert` with ObjectId generation via the `bson` crate when `_id` omitted; enforce `Limits::check_key` on the catalog key and the effective document cap `min(limits.max_value, limits.max_query_text)` on the BSON bytes (`limit_exceeded:document`) before `put`; run the implicit `_id_` guard `ContainerCatalog::exists(id, key)` immediately before the durable `put` inside the coordinating-node catalog critical section — a hit is `DuplicateKey` (11000) naming the conflicting `_id` and nothing is written (data-model.md §3 Size / Implicit `_id_` uniqueness)
- [X] T047 [US2] Implement `find` / `update` / `delete` / `bulkWrite` classification and catalog `get`/`put`/`delete_row` paths in `crates/handler-mongodb/src/command.rs` (FR-MDB-050)
- [X] T048 [US2] Lower closed find filters to `RelationalPlan` in `crates/handler-mongodb/src/lower.rs` using `Filter` / `Expr::Call` names `mdb_exists`, `mdb_type`, `mdb_regex`, `mdb_size`, `mdb_elem_match` (one-level `$elemMatch` only)
- [X] T048a [US2] Implement the document executor in `crates/query/src/document_scan.rs`: evaluate the whole `RelationalPlan` node tree over decoded `document_store` rows — `Filter` (including the `mdb_*` calls, `Expr::InList`, and `Expr::Unary(Not)`), `Project`, `Sort`, `Limit`, `Aggregate`, `Join`, and `ArrayJoin` — with the MongoDB BSON ordering of T051; `crates/query/src/engine.rs::execute_relational` dispatches here (and never to `ColumnarOps`) when every `Scan` source is `document_store`; the handler only lowers and holds no predicate, comparator, or aggregation loop (plan.md Query, research R5/R8). Implement T051's comparator first; add `#[cfg(test)]` unit tests in the same file for filter/sort/limit/projection
- [X] T049 [US2] Implement update operators and replacement documents in `crates/handler-mongodb/src/update.rs`, then durable `put` through the catalog hook; an inserting `upsert` whose computed `_id` already exists fails `DuplicateKey` (11000) and writes nothing (FR-MDB-055, data-model.md §3)
- [X] T050 [US2] Implement `bulkWrite` batch semantics in `crates/handler-mongodb/src/command.rs`: ordered stops at first error; unordered per-operation errors; unsupported operation type refuses whole batch (FR-MDB-057, spec edge cases)
- [X] T051 [US2] Implement BSON comparison precedence in `crates/query/src/document_scan.rs` for filters and sorts (numeric cross-type compare; type precedence per data-model.md §8 / FR-MDB-056). This is the comparator T048a calls, so implement it before T048a

**Checkpoint**: US2 CRUD conformance green, including `implicit_id_unique` and the `document_scan` executor unit tests.

---

## Phase 5: User Story 3 — Cursors, limits, and server default timeout (Priority: P1)

**Goal**: sort/skip/limit/projection, `getMore` / `killCursors`, default `maxTimeMS` → 30s `QueryOptions.timeout`, result cap without silent truncation.

**Independent Test**: `cargo test -p spacestorage-conformance --test mongodb_cursor`.

### Tests for User Story 3

- [X] T052 [P] [US3] In `crates/conformance/tests/mongodb_cursor.rs`, add `cursor_walk`: large `find` with sort, skip, limit, inclusion/exclusion projection; walk with `getMore` until exhausted; `killCursors` mid-stream fails further `getMore`; an unknown id and a killed id both fail `getMore` with `CursorNotFound` (code 43) naming the cursor id, while `killCursors` of an unknown id is `{ok: 1}` (MDB-CUR-001, FR-MDB-058)
- [X] T053 [P] [US3] In `crates/conformance/tests/mongodb_cursor.rs`, add `default_timeout`: operation without `maxTimeMS` aborts with code **50** (`MaxTimeMSExpired`) after server default (30s); operation with explicit `maxTimeMS` aborts with code **50** when that deadline is exceeded — no silent partial success (MDB-CUR-002, FR-MDB-045)
- [X] T054 [P] [US3] In `crates/conformance/tests/mongodb_cursor.rs`, add `result_limit_not_truncated`: result exceeding `limits.max_result` fails `find` with `limit_exceeded:result` and does not return a shortened batch plus cursor (data-model.md §6)

### Implementation for User Story 3

- [X] T054a [US3] Lower find `sort`, `skip`, `limit`, and inclusion/exclusion **projection** to `RelationalPlan` (`Sort`, `Limit`, `Project`) in `crates/handler-mongodb/src/lower.rs` before cursor materialization; the nodes are evaluated by the T048a document executor, not by the handler (FR-MDB-052)
- [X] T055 [US3] Materialize find/aggregate results under `Limits::check_result` and connection-local cursor map in `crates/handler-mongodb/src/cursor.rs` (same shape as `CursorPortal`)
- [X] T056 [US3] Implement `getMore` and `killCursors` in `crates/handler-mongodb/src/command.rs`; `getMore` on another database is authorization failure (data-model.md §6 `namespace`)
- [X] T057 [US3] Map client `maxTimeMS` to `QueryOptions.timeout` as the command deadline (code **50** on expiry); when `maxTimeMS` is omitted, apply built-in **30s** default in `crates/handler-mongodb/src/command.rs` and propagate through `PlannerEngine::execute_relational` (FR-MDB-045, `contracts/concerns.md`)

**Checkpoint**: US3 cursor and timeout tests green.

---

## Phase 6: User Story 4 — Indexes and query planning (Priority: P1)

**Goal**: Index sidecar `__mdb.idx.<collection>`, single/compound/unique/multikey/TTL indexes, prefix `IXSCAN`, TTL visibility and background delete, refused index kinds.

**Independent Test**: `cargo test -p spacestorage-conformance --test mongodb_index`.

### Tests for User Story 4

- [X] T058 [P] [US4] In `crates/conformance/tests/mongodb_index.rs`, add `index_kinds`: create single-field, compound, unique, multikey, and TTL indexes; `listIndexes` reports them plus the synthesized unique `_id_` index that exists without any `createIndexes` call (MDB-IDX-001, FR-MDB-060, FR-MDB-055/101)
- [X] T059 [P] [US4] In `crates/conformance/tests/mongodb_index.rs`, add `duplicate_key`: unique violation returns duplicate-key error 11000 and **no document is written** for that operation, with the conflicting document absent in 100% of trials (MDB-IDX-002, FR-MDB-101, SC-MDB-004)
- [X] T060 [P] [US4] In `crates/conformance/tests/mongodb_index.rs`, add `explain_prefix`: `explain` on `find` reports `IXSCAN` when predicate matches compound **prefix** (MDB-IDX-003, FR-MDB-061)
- [X] T061 [P] [US4] In `crates/conformance/tests/mongodb_index.rs`, add `ttl_visibility`: documents whose TTL instant is past are **excluded immediately** from `find` and `aggregation`, and an `_id` `get` of a TTL-expired document returns no document rather than a stale value; physical deletion within **60 seconds** using indexed date + `expireAfterSeconds` (MDB-IDX-004, FR-MDB-102, SC-MDB-006, data-model.md §9)
- [X] T062 [P] [US4] In `crates/conformance/tests/mongodb_index.rs`, add `index_kind_refused`: geospatial, text, hashed, partial, wildcard, collation refused **by name** at `createIndexes` (MDB-IDX-005, FR-MDB-062)
- [X] T063 [P] [US4] In `crates/conformance/tests/mongodb_index.rs`, add `drop_indexes_updates_catalog`: `dropIndexes` removes definition and entries and cannot drop `_id_`; `createIndexes` on a missing collection → `NamespaceNotFound` (26); a user `create` whose **collection or database** name starts with `__mdb.` → `InvalidNamespace` (73) (data-model.md §2 Name / §4, FR-MDB-034/035)

### Implementation for User Story 4

- [X] T064 [US4] Implement sibling index container `__mdb.idx.<collection>` (`kv_store`, same namespace/mode) with `__def/` definitions and `k/<index id>/…` entries in `crates/handler-mongodb/src/command.rs` (data-model.md §4–§5); at `createIndexes`, refuse **by name** before any `__def/` write: `2dsphere`, `2d`, `geoHaystack`, `text`, `hashed`, `wildcard`, partial filter expressions, `collation`, any key direction other than `1`/`-1`, and `expireAfterSeconds` on a compound key; `createIndexes` on a missing collection is `NamespaceNotFound` (26) (FR-MDB-062, data-model.md §4)
- [X] T065 [US4] Implement order-preserving index key encoding and comparison segments in `crates/handler-mongodb/src/command.rs` per data-model.md §8; descending field inverts segment bytes
- [X] T066 [US4] On insert/update/delete, maintain index entries in one logical write with unique pre-check and durable put under the coordinating node's **catalog lock** in `crates/handler-mongodb/src/command.rs` (`crates/types/src/catalog.rs` critical section), plus compensating durable delete on index failure (data-model.md §5 Maintenance; no Raft leadership or cluster-wide conditional quorum in this feature)
- [X] T067 [US4] Implement prefix index access path inside `crates/query/src/document_scan.rs` (`scan` sidecar → `get` documents); `explain` returns `IXSCAN` or `COLLSCAN`
- [X] T068 [US4] Drop expired documents from scan results before `Filter`; hide expired on `_id` `get` in `crates/handler-mongodb/src/command.rs` (data-model.md §9)
- [X] T069 [US4] Add node TTL background task in `crates/node/src/lib.rs` (every **30** seconds, cancelled with node) calling durable delete for expired keys — not on the accept loop (plan.md TTL, FR-MDB-102)

**Checkpoint**: US4 index and TTL tests green.

---

## Phase 7: User Story 5 — Closed aggregation pipeline (Priority: P1)

**Goal**: Closed stages and accumulators; same-database `$lookup` equi-join; foreign-database and unsupported stages refused.

**Independent Test**: `cargo test -p spacestorage-conformance --test mongodb_agg`.

### Tests for User Story 5

- [X] T070 [P] [US5] In `crates/conformance/tests/mongodb_agg.rs`, add `pipeline_fixtures`: each allowed stage `$match`, `$project`, `$addFields`, `$unset`, `$group` (allowed accumulators), `$sort`, `$limit`, `$skip`, `$unwind`, `$lookup`, `$count`, `$sortByCount` (MDB-AGG-001, FR-MDB-070/071)
- [X] T071 [P] [US5] In `crates/conformance/tests/mongodb_agg.rs`, add `stage_refused`: `$facet`, `$graphLookup`, `$out`, `$merge`, and `$lookup` with foreign `from` in another database or a **non-`document_store`** collection return **not-supported** naming the stage and execute nothing (MDB-AGG-002, FR-MDB-072/073)

### Implementation for User Story 5

- [X] T072 [US5] Lower closed aggregation stages to `RelationalPlan` nodes (`Filter`, `Project`, `Sort`, `Limit`, `Aggregate`, `ArrayJoin`, `Join`) in `crates/handler-mongodb/src/lower.rs` per plan.md table
- [X] T073 [US5] Implement `$group` accumulators `$first`, `$last`, `$push`, `$addToSet` on the `Aggregate` node evaluation delivered by the T048a document executor in `crates/query/src/document_scan.rs`, alongside the existing `AggFn` variants; the handler keeps no aggregation loop of its own (MDB-AGG-001, FR-MDB-071)
- [X] T074 [US5] Implement `$lookup` as `JoinKind::Inner`, evaluated as the `Join` node by the T048a document executor over same-database **`document_store`** collections only; refuse a foreign database or non-document `from` before planning (FR-MDB-072)
- [X] T075 [US5] Refuse `preserveNullAndEmptyArrays`, `includeArrayIndex`, the `$push` modifiers `$slice`, `$position`, `$sort`, and unsupported stages by name in `crates/handler-mongodb/src/command.rs` before execution, with nothing written or returned (COV-2, `contracts/operators.md`, `contracts/refusals.md` code 40324)

**Checkpoint**: US5 aggregation tests green.

---

## Phase 8: User Story 6 — Catalog, stats, and explain (Priority: P1)

**Goal**: Scoped `listDatabases`, collection lifecycle, honest stats/explain without shard/replica fabrication.

**Independent Test**: `cargo test -p spacestorage-conformance --test mongodb_catalog`.

### Tests for User Story 6

- [X] T076 [P] [US6] In `crates/conformance/tests/mongodb_catalog.rs`, add `list_databases_scoped`: two principals see only namespaces they may use (MDB-CAT-001, FR-MDB-080)
- [X] T077 [P] [US6] In `crates/conformance/tests/mongodb_catalog.rs`, add `lifecycle`: `listCollections`, `create` (default `document_store`), `drop`, `dropDatabase`, `renameCollection` within authorization; `listCollections` hides `__mdb.*` (MDB-CAT-002, FR-MDB-030/031)
- [X] T077a [P] [US6] In `crates/conformance/tests/mongodb_catalog.rs`, add `existence_semantics`: `create` on an existing collection → `NamespaceExists` (48) with nothing replaced; `update` and `delete` on a missing collection → `ok: 1` with `n: 0` / `nModified: 0` and no container created; `drop` of a missing collection → `{ok: 1}` no-op success; `find` and `aggregate` on a missing collection → empty success (`firstBatch: []`), never a namespace error; `listIndexes` on a missing collection → `NamespaceNotFound` (26); `collStats` on a missing collection → `NamespaceNotFound` (26); `dbStats` addressed at a missing collection → `NamespaceNotFound` (26), while `dbStats` on an existing database with no visible collections returns `{ok: 1}` with zero counters (MDB-CAT-004, FR-MDB-035, data-model.md §2)
- [X] T078 [P] [US6] In `crates/conformance/tests/mongodb_catalog.rs`, add `stats_honest`: `collStats`, `dbStats`, and `explain` on find/aggregate are structurally valid, reflect real stats/plan, no fabricated replica/shard fields (MDB-CAT-003, FR-MDB-081)

### Implementation for User Story 6

- [X] T079 [US6] Implement `listDatabases`, `listCollections`, `create`, `drop`, `dropDatabase`, `renameCollection` via `ContainerCatalog` in `crates/handler-mongodb/src/command.rs`; cross-namespace rename refused; sibling index rename/drop with collection; enforce the closed existence codes — `create` on an existing collection is `NamespaceExists` (48), `update`/`delete` on a missing collection succeed with zero affected documents and create nothing, `drop` of a missing collection is a no-op success (data-model.md §2, FR-MDB-035)
- [X] T080 [US6] Implement documented `type` on `create` through `L3Model::parse` (including `timeseries` and `search_index` machine names); refuse MongoDB-native keys `timeseries` (object), `capped`, `viewOn`, `clusteredIndex`, `validator`, `validationLevel`, and `validationAction` by name before create; refuse a user `create` whose database or collection name starts with `__mdb.` with `InvalidNamespace` (73) before any catalog call; fail with `schema_required` when the model requires a schema and the command supplies none (FR-MDB-032/034, `contracts/refusals.md`)
- [X] T081 [US6] Implement `collStats`, `dbStats`, and command-level `explain` wiring to planner output in `crates/handler-mongodb/src/command.rs`; `listIndexes` / `collStats` / `dbStats` on a missing collection are `NamespaceNotFound` (26), and `dbStats` on an existing empty database returns zero counters (UND-1, `contracts/commands.md`)

**Checkpoint**: US6 catalog tests green.

---

## Phase 9: User Story 7 — Write/read concern and cross-protocol visibility (Priority: P1)

**Goal**: Quorum mapping, journaled durability ack, read concern local/majority; cross-protocol read of BSON documents.

**Independent Test**: `cargo test -p spacestorage-conformance --test mongodb_concern --test mongodb_cross`.

### Tests for User Story 7

- [X] T082 [P] [US7] In `crates/conformance/tests/mongodb_concern.rs`, add `write_concern`: explicit unsatisfiable `w` rejected before put; default `w` clamped and reported in ack (MDB-CON-001, FR-MDB-040/041)
- [X] T083 [P] [US7] In `crates/conformance/tests/mongodb_concern.rs`, add `journaled`: `j: true` succeeds only after durable put/delete hook returns (MDB-CON-002, FR-MDB-042)
- [X] T084 [P] [US7] In `crates/conformance/tests/mongodb_concern.rs`, add `read_concern`: `local` / `majority` map to read quorum; `linearizable` and `snapshot` **refused by name** (MDB-CON-003, FR-MDB-043/044)
- [X] T085 [P] [US7] In `crates/conformance/tests/mongodb_cross.rs`, add `redis_get_bson`: document inserted via MongoDB read back through Redis `GET` as the same BSON blob on the same namespace/container (MDB-X-001, SC-MDB-003)
- [X] T086 [P] [US7] In `crates/conformance/tests/mongodb_cross.rs`, add `kv_fallback`: non-document `type` collection reads/writes `{ "_id": "<catalog key>", "value": BinData(0, …) }` per data-model.md §7 Canonical fallback (MDB-X-002, FR-MDB-033)

### Implementation for User Story 7

- [X] T087 [US7] Map write concern `w` and read concern to `QueryOptions.quorum_write` / `quorum_read` in `crates/handler-mongodb/src/command.rs`; refuse `w:0` with `not_supported:w0`; refuse memory-mode `j: true` with `quorum_unsatisfiable:j`; explicit unsatisfiable `w` **greater than zero** stays `quorum_unsatisfiable` (plan.md concerns table, `contracts/concerns.md`)
- [X] T088 [US7] Report clamped default write concern in the `writeConcern` field of command replies in `crates/handler-mongodb/src/command.rs` where the protocol exposes acknowledgment details (FR-MDB-041)
- [X] T089 [US7] Implement canonical fallback read/write for non-`document_store` containers in `crates/handler-mongodb/src/command.rs`; refuse non-`_id` predicates on those models (contracts/canonical-fallback.md)

**Checkpoint**: US7 concern and cross-protocol tests green.

---

## Phase 10: User Story 8 — Honest refusals for out-of-scope MongoDB features (Priority: P1)

**Goal**: Named not-supported for replica set, sharding, transactions, change streams, JS operators, admin user commands — zero side effects.

**Independent Test**: `cargo test -p spacestorage-conformance --test mongodb_refuse`.

### Tests for User Story 8

- [X] T090 [P] [US8] In `crates/conformance/tests/mongodb_refuse.rs`, add `topology_and_txn`: `rs.initiate`, sharding/chunk commands, `startTransaction` / `commitTransaction` / `abortTransaction`, `watch` / tailable cursor each assert `not_supported:<name>` and unchanged catalog. Add `request_fields`: a bare `lsid` is **accepted and ignored** (the command succeeds — never `not_supported:lsid`), while `txnNumber`, `autocommit`, `startTransaction`, `commitTransaction`, `abortTransaction`, `$clusterTime`, and gossip fields each refuse **by name** (`not_supported:<field>`) and write nothing; `$readPreference`, `comment`, `client`, `helloOk`, `apiVersion`, and `apiStrict` are ignored and the command still runs (MDB-NO-001/002, FR-MDB-012/090/092/093/006)
- [X] T091 [P] [US8] In `crates/conformance/tests/mongodb_refuse.rs`, add `admin_and_js`: `$where`, `mapReduce`, `$function`, `$accumulator`, `eval`, `createUser`, `updateUser`, `rolesInfo`, and a geospatial `createIndexes` refuse by name with no data change. There are **no GridFS command refusals**: `fs.files` and `fs.chunks` `insert` / `find` / `update` / `delete` succeed as ordinary user collections (MDB-NO-002, FR-MDB-091/094/095, FR-MDB-034)

### Implementation for User Story 8

- [X] T092 [US8] Implement classify-before-execute closed command list and topology refusal table in `crates/handler-mongodb/src/command.rs` per `contracts/refusals.md` — replica set, oplog, sharding, transactions, change streams, JS, users/roles, views, and capped collections all refuse; no fabricated replica-set metadata (MDB-NO-001/002, FR-MDB-012/103). Decoding accepts any element name; only names on the closed refusal lists refuse, and every other request field is accepted and ignored (FR-MDB-006). An ignored field in the same message never suppresses a named refusal
- [X] T093 [US8] Ensure refused commands do not call `ContainerCatalog` mutators in `crates/handler-mongodb/src/handler.rs` (data-model.md §10 State transitions)

**Checkpoint**: US8 refusal probes green; SC-MDB-002 satisfied for named probes.

---

## Phase 11: User Story 9 — Size limits and wrong-protocol guard (Priority: P2)

**Goal**: Named limit errors for document/command/result/connection caps; wrong-protocol guard already partially in US1 — complete limits surface.

**Independent Test**: `cargo test -p spacestorage-conformance --test mongodb_limits --test mongodb_wire`.

### Tests for User Story 9

- [X] T094 [P] [US9] In `crates/conformance/tests/mongodb_limits.rs`, add `named_caps`: an `insert` / `update` carrying a single document larger than the advertised `maxBsonObjectSize` → `limit_exceeded:document` (code 10334) and nothing stored; a message whose declared length exceeds `limits.max_query_text` → `limit_exceeded:query_text` and the connection closes before any section is decoded; connection cap → `limit_exceeded:connections_entrypoint` / `limit_exceeded:connections_principal` (MDB-LIM-001, FR-MDB-100/104)
- [X] T095 [P] [US9] In `crates/conformance/tests/mongodb_wire.rs`, add `op_msg_round_trip`: kind-0 and kind-1 OP_MSG framing round-trip for a trivial command (MDB-WIRE-001)

### Implementation for User Story 9

- [X] T096 [US9] Enforce `Limits::check_key`, the effective document cap `min(limits.max_value, limits.max_query_text)` (`limit_exceeded:document`, code 10334), `check_query_text`, `check_result`, and entrypoint connection caps at the handler boundary in `crates/handler-mongodb/src/handler.rs` and `command.rs` without silent truncation; reject `insert` / `update` / `delete` / `bulkWrite` batches larger than advertised `maxWriteBatchSize` (**1000**) with the named limit error `limit_exceeded:batch` (code 10334, `errmsg` names `maxWriteBatchSize`) and **write nothing** from that batch (UND-2, `contracts/commands.md`, `contracts/refusals.md`)

**Checkpoint**: US9 limits tests green.

---

## Phase 12: Polish & Cross-Cutting Concerns

**Purpose**: Capability matrix evidence (FR-MDB-110), driver interop (FR-MDB-112), observability, merge gate, documentation sync.

- [X] T097 [P] Update row `status` and keep `evidence` paths accurate in `specs/026-mongodb-protocol/contracts/mongodb-capability-table.json` and `contracts/capability-matrix.md` when each named conformance test passes (FR-MDB-110)
- [X] T098 [P] Add Prometheus counters/histograms `spacestorage_mongodb_commands_total`, `spacestorage_mongodb_command_seconds`, `spacestorage_mongodb_refusals_total`, `spacestorage_mongodb_ttl_deletes_total` with labels `namespace`, `op`, and `reason` on refusals in `crates/handler-mongodb/src/handler.rs`
- [X] T099 Add handler-crate unit tests in `crates/handler-mongodb/src/wire.rs` and `crates/handler-mongodb/src/auth.rs` for OP_MSG section parsing and SCRAM message formatting (supplement to conformance)
- [X] T100 Implement `tests/mongodb-interop/harness/run.sh` documenting mongosh + one official driver flow from `quickstart.md` §3 (authenticate → create → insert → find → update → delete → unique index → closed aggregation) for FR-MDB-112 / SC-MDB-001
- [X] T101 [P] Add refusal probe script or README steps in `tests/mongodb-interop/README.md` for `replSetInitiate` and `commitTransaction` naming the command (Definition of Done item 4)
- [X] T102 Run `cargo test -p spacestorage-conformance` and fix any regressions in existing profiles; MongoDB suites must pass with no new Cargo feature (Definition of Done item 6)
- [X] T103 Run `cargo test -p spacestorage-handler-mongodb` and `cargo test -p spacestorage-query --lib document_scan` per `quickstart.md` merge gate list
- [X] T104 [P] Document cross-protocol TTL and wrong-protocol checks in `specs/026-mongodb-protocol/quickstart.md` validation notes only if harness flags differ from conformance (no spec/plan edits)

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
- Foundational tests T008–T010 and T012, with implementation T013–T016 and T019–T020, can proceed in parallel where marked
- After Foundational, US6/US8/US9 can start once US1 lands; US2 blocks US3–US5 and US7
- US2 delivers the `document_scan` executor (T048a plus the T051 comparator) that US3 uses for `Project`/`Sort`/`Limit` and US5 uses for `Aggregate`/`Join`/`ArrayJoin`
- Within each story, tests marked `[P]` are parallel; implementation tasks on the same file are sequential

### Parallel Example: User Story 2

```bash
# Run all US2 tests together (different files, same binary):
cargo test -p spacestorage-conformance --test mongodb_crud filter_matrix
cargo test -p spacestorage-conformance --test mongodb_crud update_matrix
cargo test -p spacestorage-conformance --test mongodb_crud bulk_ordered_unordered
cargo test -p spacestorage-conformance --test mongodb_crud implicit_id_unique
cargo test -p spacestorage-query --lib document_scan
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
- Developer C: US4 + US5 (reusing the T048a executor)
- Developer D: US6 + US7 + cross-protocol

---

## Notes

- Do not add a `mongodb` Cargo feature on `node` or `conformance` (plan.md, research R7)
- Do not use `search_index` for MongoDB indexes — sidecar `__mdb.idx.<collection>` only (data-model.md §2 Sibling)
- The handler **only lowers**: `crates/query/src/document_scan.rs` (T048a) evaluates `Filter` / `Project` / `Sort` / `Limit` / `Aggregate` / `Join` / `ArrayJoin` with BSON ordering — no predicate, comparator, or aggregation loop lives in `handler-mongodb` (plan.md Query, research R5)
- Tolerance rule, in `wire.rs` / `command.rs` / `handler.rs` tasks: an unrecognized request field is **accepted and ignored**; only the named refusal lists refuse, and a named refusal in the same message still fires (FR-MDB-006)
- `bulkWrite`, TTL, and `_id` rules are quoted from spec clarifications and data-model.md in the task text — do not reinterpret at implement time
- Mark tasks `[X]` only when the named test passes or the file behavior is proven; Do not mass-check historical rows

---

## Phase 13: Convergence

**Purpose**: Close the gaps found by auditing the implemented code against `spec.md`, `plan.md`, and `contracts/`. Conformance is green (46 MongoDB conformance tests, 40 handler unit tests, 9 `document_scan` tests) and `cargo check --workspace --all-targets` succeeds, but a live `mongosh 2.7.0` against a complete-product node proves the documented driver path does not work. Append-only: tasks below add work, they do not rewrite earlier phases.

- [X] T105 [US1] Fix the SCRAM server-final message: `crates/handler-mongodb/src/auth.rs` (`sasl_continue` → `ScramProof::server_signature`) and `crates/handler-mongodb/src/handler.rs` currently put the bare base64 HMAC in the `saslContinue` `payload`, but RFC 5802 / MongoDB SCRAM require `v=<base64 Hmac(ServerKey, AuthMessage)>`; stock drivers fail authentication with a client-side `TypeError` after the exchange succeeds. Also strengthen `crates/conformance/tests/support/mongodb_live.rs::authenticate` to parse the `v=` attribute and verify the HMAC against the derived `ServerKey`, and assert the form in `crates/conformance/tests/mongodb_auth.rs`, so the lab cannot pass a malformed server-final again per FR-MDB-020, FR-MDB-022, SC-MDB-001, DoD item 1 (partial, CRITICAL)
- [X] T106 [US1] Make the interop harness use the OP_MSG handshake this feature requires: pass `--apiVersion 1` to every `mongosh` invocation in `tests/mongodb-interop/harness/run.sh` and the `tests/mongodb-interop/README.md` examples, and construct the Node client with `serverApi: { version: "1" }` in `tests/mongodb-interop/harness/driver.js`; without it stock clients open with the legacy `OP_QUERY isMaster` that FR-MDB-003 refuses (`not_supported:OP_QUERY`), so none of the documented flows can connect per FR-MDB-112, SC-MDB-001, DoD item 1 (partial, HIGH)
- [X] T107 [US1] Point the interop lab at the namespace the shipped daemon actually binds: use `authSource=demo` in the default `MONGO_URI` and README examples, and database `demo` instead of the unbound `interop` in `tests/mongodb-interop/harness/mongosh.js`, `harness/driver.js`, and `harness/refusals.js`; `crates/node/src/handler/mongodb.rs::bootstrap_mongodb_auth()` binds `demo` to `demo` only, so `authSource=admin` fails SASL and `interop` commands return `unauthorized:interop` per FR-MDB-112, SC-MDB-001, DoD item 1 (partial, HIGH)
- [X] T108 [US3] Make the interop cursor walk actually cross batches: request `batchSize: 5` (`mongosh` `.batchSize(5)`, driver `.batchSize(5)`) in `tests/mongodb-interop/harness/mongosh.js` and `harness/driver.js`, or drop the "more than one batch" / `getMore` claim from both scripts and `tests/mongodb-interop/README.md`; with `limit(30)` and the 101-document default batch the walk never issues `getMore` per FR-MDB-112 (partial, LOW)

**Checkpoint**: `saslContinue` carries `v=<signature>`; the documented `mongosh --apiVersion 1` and Node `serverApi` flows authenticate as `demo`, run create → insert → find → update → delete → unique index → aggregation in `demo`, and the refusal probes name `replSetInitiate` / `commitTransaction`; a live transcript (or an explicit "clients unavailable" note) is recorded; conformance stays green.

---

## Phase 14: Convergence

**Purpose**: Close the contract-level refusals and lab defects found by re-auditing `contracts/` after Phase 13. Phase 13 itself is verified: SCRAM server-final is `v=<base64 Hmac(ServerKey, AuthMessage)>` and the lab recomputes the HMAC, a live `mongosh 2.7.0 --apiVersion 1` and the Node `mongodb@6` driver both complete the documented flow with `authSource=demo` / database `demo`, `batchSize: 5` really produces five `getMore` commands, all 13 `mongodb_*` binaries pass, and `cargo check --workspace --all-targets` is clean. Three documented behaviours still do not match the code, and one containerised lab path cannot run. Append-only: tasks below add work, they do not rewrite earlier phases.

- [X] T109 [US8] Implement the documented `getLog` exception: `contracts/refusals.md` allows `getLog` to return an empty `log: []` for the name `startupWarnings` and refuses any other name with `not_supported:getLog`, but `crates/handler-mongodb/src/command.rs` keeps `getLog` in the blanket `REFUSED_COMMANDS` list, so `crates/handler-mongodb/src/handler.rs::dispatch_inner` refuses every name — a live `db.adminCommand({getLog:"startupWarnings"})` returns `not_supported:getLog`. Move `getLog` out of the blanket list into an `admin`-scoped branch: `startupWarnings` → `{ok: 1, log: []}` (nothing fabricated, no catalog access), any other name → `not_supported:getLog`, and an unauthenticated session keeps `unauthorized:admin`. Extend `crates/conformance/tests/mongodb_refuse.rs` (`admin_and_js`) with both cases and assert the command leaves the catalog unchanged per FR-MDB-012/103, MDB-NO-001
- [X] T110 [US8] Refuse direct `local.oplog.rs` reads by name: `contracts/refusals.md` requires `not_supported:oplog`, and no code path checks it today (`find`/`aggregate` on `local.oplog.rs` only fail with `unauthorized:local` when the principal is not bound to `local`). With a principal bound to `local`, the same read is an ordinary missing-collection success — a silent empty success on an oplog surface, against FR-MDB-090/103. Add the refusal after the namespace-authorization check in `crates/handler-mongodb/src/handler.rs::data_command` (or beside the classifier, matching the existing named-refusal style) for `$db == "local"` and collection `oplog.rs` on `find`, `aggregate`, and their `explain`; leave other `local` collections and the `demo` principal's existing `unauthorized:local` unchanged. Cover it in `crates/conformance/tests/mongodb_refuse.rs` with `MongoDbAuth::bootstrap("localuser", "pw", &["local"])`: `errmsg` is `not_supported:oplog`, no `firstBatch`, and the catalog snapshot is unchanged
- [X] T111 [P] Fix the containerised driver leg of the interop lab: `tests/mongodb-interop/docker-compose.yml` runs the `driver` service with `working_dir: /harness` while `./harness` is mounted `:ro`, and then executes `npm install ... && node driver.js`; `npm install` needs a writable working directory, so the "containerised equivalent" path in `tests/mongodb-interop/README.md` cannot start. Install into a writable directory (for example `working_dir: /app`, `npm install --prefix /app --no-audit --no-fund mongodb@6`, `NODE_PATH=/app/node_modules node /harness/driver.js`) and keep `/harness` read-only so the images still contain no server code and no harness writes; update the README command block to match. Evidence: `docker compose -f tests/mongodb-interop/docker-compose.yml config` succeeds and the `driver` service completes against a live `spacestoraged` when Docker is available, otherwise the limitation is stated per FR-MDB-112, T100
- [X] T112 [P] Align the three read-concern refusal contracts: `contracts/concerns.md` and `crates/handler-mongodb/src/command.rs` (`read_options`) refuse `available` alongside `linearizable` and `snapshot` (asserted by `crates/conformance/tests/mongodb_concern.rs::read_concern`, FR-MDB-044), while `contracts/refusals.md` ("Read concern refused by name") and `contracts/capability-matrix.md` row MDB-CON-003 list only the first two. Add `available` to both lists so a reviewer reads one rule; no code or test change is expected, and the capability row keeps its `implemented` status with the same evidence

**Checkpoint**: `getLog` and `local.oplog.rs` behave exactly as `contracts/refusals.md` states with passing evidence, the compose `driver` service can install its client in a writable path, and all three read-concern contracts name the same refused levels.