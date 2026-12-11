# Implementation Plan: MongoDB Wire Protocol (Complete Product)

**Branch**: `026-mongodb-protocol` | **Date**: 2026-12-11 | **Spec**: [`spec.md`](spec.md)

**Input**: Feature specification from `specs/026-mongodb-protocol/spec.md`, including the 2026-12-11 reopened-spec resolutions that are binding: ordered `bulkWrite`, generated ObjectId, BSON type ordering, per-command database name, TTL visibility, request-field tolerance with no `lsid` refusal, implicit `_id_` uniqueness, the single message cap plus derived `maxBsonObjectSize`, catalog existence codes, and the GridFS-ordinary-collections rule.

## Summary

Add one more protocol entrypoint, handler name `mongodb`, on the existing single process. The handler speaks OP_MSG, authenticates with SCRAM-SHA-256 against the product principal store, and translates commands into the containers and the relational IR the product already has. It does not grow a second storage engine, a second planner, or a replica-set.

A database name is a namespace. A collection is one container: `create` without a type makes `document_store`; a documented `type` makes any other `L3Model`. A document is one catalog row. The key is the canonical `_id` in the existing string key slot. The value is the BSON document in the existing blob slot, with no private wrapper. Secondary indexes are a sibling `kv_store` maintained in the same logical write. `find` and aggregation lower into the existing `RelationalPlan` nodes. The missing piece is a **document executor** inside `crates/query`: the handler only lowers, and `document_scan` walks `Filter` / `Project` / `Sort` / `Limit` / `Aggregate` / `Join` / `ArrayJoin` over `document_store` rows with BSON comparison order. `search_index` is not used.

Writes wait on the existing WAL. `j: true` is that durability ack. Write concern `w` and read concern `local` / `majority` map onto the product quorum fields. Closure is the **named** refusal lists: anything on them is refused by name before a write, and any request field that is not on them is accepted and ignored (FR-MDB-006).

## Technical Context

**Language/Version**: Rust edition 2024, `rust-version = 1.88` (workspace `Cargo.toml`).

**Primary Dependencies**: existing workspace crates — `spacestorage-types`, `spacestorage-query`, `spacestorage-storage`, `spacestorage-authz`, `spacestorage-tenancy`, `spacestorage-compat`, `spacestorage-protocol-core`, `spacestorage-config`, `spacestorage-node`, `spacestorage-release-profile`. Tokio, `bytes`, `serde`, `hmac`, `sha2`, `pbkdf2`, `uuid`, `regex` are already workspace dependencies. **One new direct dependency**: the `bson` crate (pure Rust on server targets; see [`research.md`](research.md) R1). Not the `mongodb` driver crate.

**Storage**: existing `ContainerCatalog` rows (`put` / `get` / `delete_row` / `keys` / `scan`) plus the existing drive WAL (`WalRecordType::Put` and `WalRecordType::Delete`). Document collections are `L3Model::DocumentStore`. Index entries are `L3Model::KvStore`. No new L3 model. No `search_index`.

**Testing**: `cargo test -p spacestorage-conformance` is the merge gate (one suite; see R7). Handler unit tests live in `crates/handler-mongodb`. Driver interop (mongosh plus one official driver) lives in `tests/mongodb-interop/` and is not part of the Cargo build. No new Cargo feature selects this protocol.

**Target Platform**: the same server platforms as `spacestoraged` (Linux primary, macOS for development).

**Project Type**: one new handler library crate in the Cargo workspace, wired into the existing `node` process the same way `webdav` and `prometheus` are wired.

**Performance Goals**: no throughput number is claimed. Bounds that are claimed: wrong-protocol refusal within 1 second; TTL documents absent from `find` and aggregation as soon as the expiry instant is past; physical TTL delete within 60 seconds; no silent truncation at the existing size caps.

**Constraints**:

- Tokio async. Catalog durability hooks already move fsync off the worker via `storage::run_blocking`. The TTL pass is a node task, not work on the accept loop.
- A durable ack is the WAL hook returning, not the in-memory `HashMap` insert.
- The handler classifies and lowers. `PlannerEngine` is the only planner. Document-store plans do not call `ColumnarOps`.
- Closed command, operator, stage, and mechanism lists. A name outside a list is an error that includes that name.
- Tolerance is the default: a request field, command argument, or handshake metadata field that is **not** on a named refusal list is accepted and ignored (FR-MDB-006). A bare `lsid` is in that ignored set; only `txnNumber` and the transaction fields refuse.
- One message cap (`limits.max_query_text`) and one advertised document cap (`min(limits.max_value, limits.max_query_text)`). No 16 MiB advertising claim survives from the MongoDB constants.
- First-binary and handlers-complete inventories do not gain this handler. The complete-product inventory does. No compile-time feature flag (R7).

**Scale/Scope**: one port, one handler crate, one additive scan path in `crates/query`, one durable-delete hook beside the existing durable-put hook, one driver-interop harness under `tests/mongodb-interop/`, the closed MUST surface in the spec. Not a mongod.

## Constitution Check

*GATE: evaluated before Phase 0. Re-checked after Phase 1. The pre-design table is the gate that allowed research to start. The post-design table is the gate that allows this plan to finish.*

### Pre-design (before research)

Evaluated against the constitution and the approved spec, before choosing a codec or a scan shape.

| Principle / contract | Check at the gate | Verdict |
| --- | --- | --- |
| I. Rust-only | The server stays Rust. A BSON codec is allowed only if it is Rust, including its non-optional dependencies, on the server target. A C codec or the official C driver is a stop. | **PASS** (conditional on R1; R1 confirms) |
| II. Async Tokio; durability before ack | The spec's `j: true` wait is the existing WAL ack. Fsync stays on the blocking path the storage engine already uses. | **PASS** |
| III. One process | The spec adds an entrypoint, not a daemon. | **PASS** |
| IV. Types, not a second engine | Collections are existing L3 models. Indexes are `kv_store`. `search_index` is out. A field scan has to be an operation on `document_store`. | **PASS** |
| V. Extra protocol on its own port | Principle V allows a protocol beyond the original seven. This handler is not one of the eight `HandlersComplete` protocols. | **PASS** |
| VI. Any node coordinates | The port is served by every complete-product node. No mongos role. | **PASS** |
| VII. Placement labels | This feature does not choose replicas or shards. Sharding commands are refused. | **PASS** |
| VIII. One quorum model | `w` and `local` / `majority` lower to the existing quorum levels. `linearizable` and `snapshot` are refused. Default write ack stays the product default (`TWO`), clamped and reported. | **PASS** |
| IX. Namespace is the tenant | The command database name is the namespace; `listDatabases` filters by authorization, `renameCollection` authorizes both sides, and `admin` gets no binding exemption. | **PASS** |
| X. Observability | Additive series only, Prometheus names, no rename of required labels. | **PASS** |
| XI. Documented configuration | The entrypoint block already exists. No new required config language. | **PASS** |
| XII. Raft owns metadata; data path is leaderless | No replica-set election and no second consensus. Catalog create/drop uses the existing catalog. | **PASS** |
| XIII. Roles live in the controller | SCRAM uses `PrincipalStore`. MongoDB `users` / `roles` commands are refused. | **PASS** |
| Limits contract (intent 15) | Both advertised caps derive from live `limits` (`max_query_text`, and `min(max_value, max_query_text)`), not from MongoDB's 16 MiB / 48 MiB constants. Larger-than-MongoDB honesty is not claimed. | **PASS** |
| Adapter is not a second type system or planner | The handler must lower into `RelationalPlan` and must not own execution. | **PASS** (the scan design is the post-design proof) |

No pre-design row failed. Research proceeded. Complexity Tracking stays empty.

## Design

Decisions and rejected alternatives are in [`research.md`](research.md). This section is the shape implementers build.

### Process, port, and the handler fence

`spacestoraged` is one binary. `Node::boot` registers every protocol handler it links, and `CLIENT_RELEASE` is `complete-product`. Config validation fails a handler name that is not in the name list passed to `validate` (`entrypoint_unknown_handler`).

Follow the live `prometheus` split, not a new Cargo feature:

- `node::HANDLER_NAMES` gains `mongodb`, and `Node::boot` registers the handler on every boot of this binary. The shipped daemon validates with `built_handler_names()` and `ValidateOptions::complete_product()`, so a complete-product config that names `mongodb` starts.
- `ReleaseProfile::FirstBinary` forbids `mongodb`. `first_binary_handler_names()` does not include it. `parse_validate` with that list and `ValidateOptions::first_binary()` fails `entrypoint_unknown_handler`. That is the same startup fence `release_profile_webdav.rs` and `release_profile_s3.rs` already use.
- `HC_REQUIRED` and `DialectProfile::HandlersComplete::protocol_handlers` stay the existing eight protocol names. `mongodb` is appended only to `CP_ONLY_REQUIRED` and to `DialectProfile::CompleteProduct::protocol_handlers` (after `prometheus`).

There is no `mongodb` feature in `node`, `conformance`, or `release-profile`. Conformance tests of this protocol are part of `cargo test -p spacestorage-conformance`.

The sample port is **27017**, declared by the existing `entrypoint { port; handler mongodb; }` block. The port is configuration, not a constant inside the codec.

### Wire

New `ProtocolFamily::MongoDb`. `peek_signature` uses the existing 1 second deadline (`DEFAULT_HANDSHAKE_TIMEOUT`). A header whose opcode is OP_MSG (`2013`) or a known legacy opcode is this protocol. Anything else is a mismatch. The mismatch body is an OP_MSG document `{ok: 0, code: 17, errmsg: "protocol_mismatch"}` so the peer sees this protocol's form.

Legacy opcodes, `OP_COMPRESSED`, and an OP_MSG `checksumPresent` or `moreToCome` flag are then refused with a protocol error that names the opcode or flag. No compression is advertised in `hello` / `isMaster`. `hello` describes a standalone: `isWritablePrimary: true`, no `setName`, no `hosts`, no `msg: "isdbgrid"`. `minWireVersion` 6, `maxWireVersion` 17.

**Size caps (FR-MDB-100, FR-MDB-104).** One message cap and one advertised document cap, both derived from the live `limits`:

| Bound | Value | Refusal |
| --- | --- | --- |
| Message / command bytes | `limits.max_query_text` | `limit_exceeded:query_text` |
| Advertised `maxMessageSizeBytes` | `limits.max_query_text` | — |
| Advertised `maxBsonObjectSize`, per-document cap | `min(limits.max_value, limits.max_query_text)` | `limit_exceeded:document` |

The MongoDB constants (16 MiB `maxBsonObjectSize`, 48 MiB `maxMessageSizeBytes`) are **not** advertised and do not override the product caps. An over-cap message refuses before any section is decoded and the connection closes; an oversized single document refuses with `limit_exceeded:document` and is not written. Neither path truncates. Because the advertised document cap is never larger than `max_value`, `Limits::check_value` remains only a storage-level backstop.

`saslSupportedMechs` is only `SCRAM-SHA-256`.

### Request-field tolerance

Tolerance is a rule of the command loop, not a parser accident. Decoding accepts any element name. The handler then validates the **named** refusal lists — transaction fields, `$clusterTime` / gossip, MongoDB-native create option keys, refused commands, operators, stages, index options, and mechanisms — and refuses only those. Every other field is ignored: `$readPreference`, `comment`, `client`, `helloOk`, `apiVersion`, `apiStrict`, and a bare `lsid`. Fields the command itself defines (`$db`, `maxTimeMS`, `writeConcern`, `readConcern`) are honored, not ignored. This is what lets unmodified drivers keep working (FR-MDB-006) while closure stays provable against a closed list.

An ignored field never changes the answer. A message that carries both `comment` and `txnNumber` still refuses `not_supported:txnNumber` and writes nothing.

### Auth

`saslStart` / `saslContinue` run the SCRAM-SHA-256 conversation (RFC 5802 / RFC 7677) against `PrincipalRecord::scram` (`salt`, `iterations`, `stored_key`, `server_key`). `PrincipalRecord::set_password` today fills `BasicVerifier` and leaves those four fields untouched; the implementation fills them in that same method so there is still one store. Other mechanisms are refused by the string the client sent: `SCRAM-SHA-1`, `MONGODB-X509`, and `PLAIN` (what an LDAP-configured client actually negotiates). `users` and `roles` commands are refused.

A successful conversation still calls `admit_tenant_login`. **`admit_tenant_login` is not sufficient on its own**: `crates/tenancy/src/roles.rs` returns `Ok` for login `admin` with no binding, deliberately, because the admin tenant is not a tenant. This protocol's spec does not grant that exemption (FR-MDB-023). So the handler adds an explicit second check after the call — a plan-level mechanism, in `auth.rs`, not an assumption about the tenancy helper:

1. `admit_tenant_login(login, bound)` must return `Ok`; `replication` and an unbound non-admin login fail here.
2. The session then holds a concrete namespace binding — one rule for every principal, `admin` included: no marker, no exemption, no wildcard. Every non-exempt command must resolve to a binding: the command's `$db` (or `authSource` / `admin` for the scoped commands below) must be authorized for the principal.
3. A principal whose namespace does not resolve is refused like any other unbound credential, by the same rule at two moments: at authentication time the absence is `AuthenticationFailed` (code 18), and a per-command absence after authentication is `Unauthorized` (code 13). No catalog call is made on either path. `admin` authenticates only when a namespace binding is resolved.

Exempt commands, which run without a user database: `hello`, `isMaster`, `buildInfo`, `ping`, `saslStart`, `saslContinue`. Everything else — including any `admin`-scoped command — requires a resolved, authorized namespace. The second check lives beside the command classifier so it cannot be skipped by adding a command.

`$db` scope follows the spec exactly:

| Command | Authorization basis |
| --- | --- |
| data commands (`insert`, `find`, `update`, `delete`, `aggregate`, `create`, `drop`, index and stats commands, `getMore`, `killCursors`) | `$db`. A database the principal may not use is `unauthorized:<database>` with no read and no write. |
| `saslStart` / `saslContinue` | the URI `authSource` database string, not `$db` and not a data namespace. |
| `listDatabases` | cluster-scoped: authorization comes from the command arguments, and the reply lists only namespaces the principal may use (FR-MDB-080). |
| `renameCollection` | `admin`-scoped: the command must be sent to `admin`, and **both** the source and the target namespace must authorize before any rename (FR-MDB-081, FR-MDB-022). |

A successful command on one namespace never widens the binding for the next. `getMore` on another database than the cursor's is an authorization failure.

### Documents and indexes

`create` with no `type` creates `document_store`, persistent. The documented `type` field is the `L3Model` machine name (`kv_store`, `relational_table`, and the other names `L3Model::parse` already accepts), including `timeseries` and `search_index` as product models. Unknown `type` is an error that names it. If that model requires a schema and the command supplies none, create fails with `schema_required`. MongoDB-native create option keys `timeseries` (object), `capped`, `viewOn`, `clusteredIndex`, `validator`, `validationLevel`, and `validationAction` are refused by name before create (distinct from the `type` string).

The row value is the BSON document bytes. A missing `_id` becomes an `ObjectId` from the `bson` crate, stored on the document and returned as `insertedId`.

`_id` is an **implicit unique `_id_` index** in every document collection, with no `createIndexes` call and no sidecar definition row (FR-MDB-055, FR-MDB-101). The guard is a read-before-put: `ContainerCatalog::exists(id, key)` runs immediately before the durable `put`, inside the same coordinating-node catalog critical section that already serializes the unique-index precheck and the put. A hit is `DuplicateKey` 11000 naming the conflicting `_id`, and neither the row nor any index entry is written — `put` is never called, so nothing is overwritten. `listIndexes` synthesizes `_id_` as a unique index in its reply. Replacement and operator updates keep their existing key and do not take this path.

Catalog existence follows the spec's closed semantics (FR-MDB-035): `create` on an existing collection → `NamespaceExists` (48); `update` / `delete` on a missing collection → success with zero affected documents; `drop` on a missing collection → no-op success; `createIndexes` on a missing collection → `NamespaceNotFound` (26). A user `create` whose database or collection name starts with `__mdb.` → `InvalidNamespace` (73); `fs.files` and `fs.chunks` are ordinary user collections with no GridFS command surface.

Catalog keys are strings. The key rule is in [`data-model.md`](data-model.md): a UTF-8 string `_id` that cannot collide with the binary encoding is the string itself; every other `_id` is `mdb1:` plus lowercase hex of the canonical `_id` BSON value. Lookup uses the same rule, so `_id` equality is `get`.

`ContainerCatalog::delete_row` today only edits the in-memory map. Deletes, including TTL deletes, gain a durable delete beside `durable_put`, writing the existing `WalRecordType::Delete` through `run_blocking`, and the memory row disappears only after that hook returns. That is the `j: true` wait for deletes. Puts already wait inside `put`.

The index sidecar is one `kv_store` container per collection, name `__mdb.idx.<collection>`, reachable only through the handler (the `__mdb.` prefix is refused to users as code 73). Entries are `set` / `del` / `scan` on that container. The key is an order-preserving encoding of `(index id, field values, _id)` so the existing sorted `keys()` order matches MongoDB comparison order. Unique, multikey (one entry per array element), compound prefix, and TTL all use that key shape. Definitions live in the same container under a `__def/` prefix, not in `search_index`.

A single insert, update, or delete updates the document and its index entries as one logical write: check the implicit `_id` guard and the unique keys first, then put or delete, then fix index entries. If an index write fails after the document write, compensating deletes run through the same hooks and the command reports failure with the document absent. This is not a transaction. `startTransaction` stays refused. `bulkWrite` still follows the spec: ordered stops at the first error and keeps earlier successes; unordered continues and reports each error.

`dropDatabase` drops only the containers in that namespace the principal is authorized for, including their `__mdb.idx.*` sidecars; containers the principal may not use are left in place and the reply's `dropped` lists only what was dropped.

### Query

CRUD by `_id` equality is `get` / `put` / `delete_row`.

`find` filters, projection, sort, skip, limit, and the closed aggregation stages lower to one `RelationalPlan`:

| Wire | IR |
| --- | --- |
| `$match`, `find` filter | `Filter` |
| projection, `$project`, `$addFields`, `$unset` | `Project` |
| `$sort`, `find` sort | `Sort` |
| `$limit`, `$skip`, `find` limit/skip | `Limit` |
| `$group`, `$count`, `$sortByCount` | `Aggregate` |
| `$unwind` | `ArrayJoin` (empty and null arrays drop the row; `preserveNullAndEmptyArrays` is refused) |
| `$lookup` equi-join, same database | `Join` (`JoinKind::Inner`) |

`$sum`, `$avg`, `$min`, `$max`, and count map to the existing `AggFn` variants. `$first`, `$last`, `$push`, and `$addToSet` are four new variants on that same enum. Comparisons that are already `BinaryOp` or `InList` stay those expressions. `$exists`, `$type`, `$regex`, `$size`, and one-level `$elemMatch` lower to the existing `Expr::Call` with the closed names `mdb_exists`, `mdb_type`, `mdb_regex`, `mdb_size`, `mdb_elem_match`. A BSON literal that is not an existing `LiteralValue` is the additive variant `LiteralValue::Bson`. Columnar execution returns `NotSupported` if it ever sees that variant or those call names.

`PlannerEngine::execute_relational` looks at the scan sources. A plan whose scans are all `document_store` containers runs the new `document_scan` path in `crates/query`.

**Design decision (the gap tasks must own):** the handler **only lowers**. It builds `RelationalPlan` and calls the planner; it contains no predicate evaluation, no sort comparator, and no aggregation loop. `document_scan` is the missing executor: it reads catalog rows (directly or through an index prefix), decodes BSON, and evaluates the node tree itself — `Filter` (including the `mdb_*` calls), `Project`, `Sort`, `Limit`, `Aggregate` (including `First` / `Last` / `Push` / `AddToSet`), `Join`, and `ArrayJoin` — with the MongoDB BSON comparison from R8. It does not call `ColumnarOps`. A plan that is not a document collection keeps today's columnar dispatch. `$lookup` of a non-document collection, or of another database, is refused before planning.

Consequence for task breakdown: "evaluate a `RelationalNode` tree over decoded BSON with BSON ordering" is its own owned deliverable in `crates/query`, not a hidden part of the handler or of `PlannerEngine`.

An index prefix (a leading equality chain on a compound index, or the whole key of a single-field index) is an access path inside that scan: the sidecar `scan` yields `_id`s, then `get` loads documents. `explain` names the index or `COLLSCAN`. Geospatial, text, hashed, partial, wildcard, and collation indexes are refused at `createIndexes` before any sidecar write.

TTL: the scan drops a document whose indexed date plus `expireAfterSeconds` is already past, before it can enter a filter or an aggregation result. A node-owned task, cancelled with the node, runs at least every 30 seconds, finds those keys in the TTL index, and deletes them through the durable delete hook. The pass does not run on the connection task. Deletion finishes within 60 seconds of expiry because the period is 30 seconds and each delete waits for the WAL.

### Concerns, limits, cursors

| Client | Product |
| --- | --- |
| omitted `w` | `QueryOptions.quorum_write` default `TWO`, clamped to live replicas, `quorum_clamped` reported in the write-concern reply |
| `w: 1`, `w: 2`, `w: "majority"`, `w: "all"` | `ONE`, `TWO`, `QUORUM`, `ALL` |
| explicit `w` whose ack count exceeds live replicas in the quorum domain | `ExecError::QuorumUnsatisfiable` before any put |
| `w: 0`, `moreToCome` | `not_supported:w0` / `not_supported:moreToCome` (the product does not ack a persistent write before the durability hook) |
| `j: true` | success only after the durable put or durable delete hook returns |
| `j: true` on a memory-mode container | refused (`quorum_unsatisfiable`: no durability ack exists) |
| read concern `local` | `quorum_read` `ONE` |
| read concern `majority` | `quorum_read` `QUORUM` |
| `linearizable`, `snapshot` | refused by name before execution |
| omitted `maxTimeMS` | `QueryOptions.timeout` (built-in 30 seconds) |

Cursors live on the connection, the same idea as `CursorPortal`: an id, the column names, the remaining rows, and a position. `getMore` advances the position. `killCursors` and disconnect drop it; `killCursors` of an id that never existed is `{ok: 1}` and that id is absent from `cursorsKilled`. `getMore` on an unknown or killed id is `CursorNotFound` (code 43) naming the cursor id (FR-MDB-058).

The batch is capped by `Limits::check_result`; over the cap is `limit_exceeded:result`, not a shorter batch. Sizes come from the caps table above: a message is bounded by `limits.max_query_text` (`limit_exceeded:query_text`), a single document by `min(limits.max_value, limits.max_query_text)` (`limit_exceeded:document`), a catalog key by `check_key`, and connections by the existing entrypoint and principal caps.

### Canonical fallback

Non-document containers are read and written as one BSON document `{ "_id": <catalog key>, "value": BinData(blob) }`. Field predicates other than `_id` equality are refused on those types. Details: [`contracts/canonical-fallback.md`](contracts/canonical-fallback.md).

### Observability

Additive series only, labels `namespace` and `op` (and `reason` on the refusal counter):

- `spacestorage_mongodb_commands_total`
- `spacestorage_mongodb_command_seconds`
- `spacestorage_mongodb_refusals_total`
- `spacestorage_mongodb_ttl_deletes_total`

No existing series is renamed. Command text and document bodies are not labels.

## Constitution Check (post-design)

Re-evaluated after the data model and contracts. Every row remains **PASS**.

| Principle / contract | What the design actually does | Verdict |
| --- | --- | --- |
| I. Rust-only | Handler, scan, and hooks are Rust. Direct dependency `bson` 3.1 is Rust; `js-sys` is wasm-only and is not compiled for this server. No `mongodb` driver, no C library. | **PASS** |
| II. Async; no worker fsync; durability before ack | Puts use the existing `durable_put` hook (`run_blocking` → `put_kv_durable_blocking`). Deletes use a new hook of the same shape over `WalRecordType::Delete`. The in-memory map changes only after the hook returns. The TTL task calls that hook; it is not the accept loop. | **PASS** |
| III. One process, one port for this protocol | `MongoDbPortHandler` is registered in `Node::boot`. No new binary. | **PASS** |
| IV. No parallel type hierarchy | No new `L3Model`. `document_store` gains the `scan` operation name beside `put`/`get`/`delete`/`search`. The index container is `kv_store`, and the implicit `_id_` index is synthesized in the reply, not stored as a definition row. `LiteralValue::Bson` and four `AggFn` variants extend existing enums the way `025` already extended them. | **PASS** |
| V. Protocol on its own port; adapter is not the type system | Handler name `mongodb`. Drivers see containers through the catalog. The handler does not invent collection metadata that other protocols cannot see. | **PASS** |
| VI. Coordinator | Any complete-product node accepts the connection. Standalone advertisement matches the leaderless data path. | **PASS** |
| VII. Placement | No shard key, no chunk move. Those commands are refused before a write. | **PASS** |
| VIII. Quorum | Mapped through `QueryOptions.quorum_write` / `quorum_read` and `ExecError::QuorumUnsatisfiable`. No MongoDB replica-set ack protocol. | **PASS** |
| IX. Namespaces | Command `$db` selects the namespace for data commands; `saslStart`/`saslContinue` authorize against `authSource`; `listDatabases` is cluster-scoped and returns only authorized namespaces; `renameCollection` is `admin`-scoped and authorizes both namespaces; `dropDatabase` drops only authorized containers. A principal with no resolvable namespace — including `admin` — gets no command. | **PASS** |
| X. Observability | Four additive series. Required labels elsewhere are unchanged. | **PASS** |
| XI. Configuration | Existing entrypoint and `limits` / query timeout. Starter example in [`quickstart.md`](quickstart.md). | **PASS** |
| XII. Control plane vs data path | Catalog create/drop/rename stay on `ContainerCatalog`. No Raft change. No oplog. | **PASS** |
| XIII. Security | One `PrincipalStore`. `set_password` starts filling the existing `ScramVerifier` fields. Role commands stay refused. The `admin` no-binding case is closed by an explicit post-admission namespace check in the handler, not by trusting `admit_tenant_login`. | **PASS** |
| Limits contract | Message cap `max_query_text`; advertised `maxBsonObjectSize = min(max_value, max_query_text)`; `limit_exceeded:query_text` / `limit_exceeded:document`. No 16 MiB advertising claim. | **PASS** |
| Closed lists plus tolerance (spec FR-MDB-006) | Closure is enforced against named refusal lists. Unlisted request fields are accepted and ignored; a bare `lsid` is ignored, `txnNumber` and transaction fields refuse. Nothing is refused merely for being unrecognized. | **PASS** |
| Adapter is not a planner or a second executor | The handler builds a `RelationalPlan` and calls `PlannerEngine`; it evaluates nothing. `document_scan` is the executor for `document_store` sources and is named as its own deliverable: it walks `Filter`, `Project`, `Sort`, `Limit`, `Aggregate`, `Join`, and `ArrayJoin` with BSON comparison. `ColumnarOps` remains the executor for columnar plans. | **PASS** |
| Observability contract | No rename or drop of required labels. | **PASS** |

The document scan is not a second type system: it is the read path `document_store` did not have (`operations_for_type` lists `search` and the catalog has no field predicate). Putting that path in `crates/query`, selected by `L3Model`, is how the adapter stays an adapter. Because the handler only lowers, the executor cannot drift into a second planner.

## Project Structure

### Documentation (this feature)

```text
specs/026-mongodb-protocol/
├── plan.md
├── research.md
├── data-model.md
├── quickstart.md
├── contracts/
│   ├── wire.md
│   ├── commands.md
│   ├── operators.md
│   ├── refusals.md
│   ├── concerns.md
│   ├── canonical-fallback.md
│   ├── capability-matrix.md
│   └── mongodb-capability-table.json
├── spec.md                      # unchanged by this plan
├── checklists/requirements.md   # unchanged
└── tasks.md                     # /speckit-tasks — not created here
```

### Source Code (repository root)

```text
crates/handler-mongodb/                 # NEW workspace member, always linked from node
├── Cargo.toml                          # depends on bson, not on the mongodb driver
└── src/
    ├── lib.rs
    ├── handler.rs                      # peek_signature, serve loop, connection cap
    ├── wire.rs                         # OP_MSG header, sections, legacy-opcode refusal
    ├── auth.rs                         # saslStart / saslContinue, ScramVerifier, post-admission bind check
    ├── command.rs                      # classify-before-execute, tolerance, catalog commands
    ├── lower.rs                        # find / aggregate → RelationalPlan
    ├── update.rs                       # replacement and update operators, then put
    ├── cursor.rs                       # connection-local cursor map
    └── error.rs                        # named refusal documents

crates/query/src/document_scan.rs       # NEW: evaluate RelationalPlan over document_store (BSON order)
crates/query/src/engine.rs              # execute_relational branches on L3 model
crates/query/src/planner.rs             # document_store ops gain "scan"
crates/query/src/relational.rs          # LiteralValue::Bson
crates/query/src/request.rs             # AggFn First, Last, Push, AddToSet

crates/types/src/catalog.rs             # durable delete hook; delete_row waits for it
crates/storage/src/lib.rs               # delete_kv_durable_blocking (WalRecordType::Delete)

crates/protocol-core/src/signature.rs   # ProtocolFamily::MongoDb
crates/protocol-core/src/errors.rs      # mismatch body is an OP_MSG error

crates/authz/src/principal.rs           # set_password also fills ScramVerifier

crates/node/src/lib.rs                  # HANDLER_NAMES + register; TTL task
crates/node/src/handler/mongodb.rs      # port adapter, same shape as webdav.rs

crates/release-profile/src/handlers.rs  # FIRST_BINARY_FORBIDDEN + CP_ONLY_REQUIRED
crates/compat/src/profile.rs            # CompleteProduct protocol_handlers only

crates/conformance/tests/mongodb_*.rs   # default suite, no new feature
tests/mongodb-interop/                  # driver interop harness (T007, T100, T101)
├── README.md                           # mongosh + one official driver flow, refusal steps
├── docker-compose.yml                  # client containers only; must not build the server
└── harness/                            # run.sh driving the quickstart §3 path
```

**Structure Decision**: a sibling `handler-*` crate, registered unconditionally from `node`, with the scan and the durable delete living in `query`, `types`, and `storage`. Driver interop lives outside the crate tree in `tests/mongodb-interop/` so it can hold client images and scripts without entering the workspace build. `node` does not gain a `mongodb` Cargo feature. `HC_REQUIRED` is not widened.

## Complexity Tracking

No constitution violation. This section is empty on purpose.

| Violation | Why Needed | Simpler Alternative Rejected Because |
| --- | --- | --- |
| — | — | — |
