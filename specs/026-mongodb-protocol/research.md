# Phase 0 — Research: MongoDB wire protocol

**Feature**: `specs/026-mongodb-protocol` | **Date**: 2026-12-11

Each item is a decision. Unknowns from the spec are closed here; the plan has no `NEEDS CLARIFICATION`.

## R1 — BSON codec

**Decision**: Depend on the `bson` crate, version 3.1, from crates.io (MIT, repository `mongodb/bson-rust`). Use it for encode/decode of documents and for `ObjectId`, `Decimal128`, `Timestamp`, `Binary`, `MinKey`, `MaxKey`, `DateTime`. Do not enable the optional `chrono` or `jiff` features. Do not depend on the `mongodb` driver crate.

**Rationale**: Constitution I requires Rust dependencies. `bson` 3.1.0 (published 2025-11-20, MSRV 1.81, below the workspace `rust-version` 1.88) is a Rust library. Its non-optional dependencies (`ahash`, `base64`, `bitvec`, `hex`, `indexmap`, `rand`, `serde_bytes`, `simdutf8`, `thiserror`, `time`, `uuid`) are Rust. `js-sys` and the wasm `getrandom` feature are `cfg`'d to `wasm32-unknown-unknown` only, so `spacestoraged` does not compile them. The crate already implements the subtypes this feature must round-trip. `ObjectId::new` is the missing-`_id` generator.

**Alternatives considered**:

- Vendor a codec in `crates/handler-mongodb`. Rejected: `Decimal128` and `ObjectId` layout are easy to get wrong, and the constitution already allows this crate.
- The `mongodb` driver crate. Rejected: it pulls a client, a connection pool, and a topology model. That would be a second database product inside the process (constitution III and IV).
- Use `bson`'s `Ord` for query comparison. Rejected: that order is not MongoDB's cross-type precedence. Comparison is R8, implemented beside the scan, not taken from the crate.

## R2 — OP_MSG framing

**Decision**: Implement OP_MSG in `crates/handler-mongodb` (`wire.rs`). No framing crate.

A message is the standard header (little-endian `messageLength`, `requestID`, `responseTo`, `opCode`) plus, for opcode `2013`, `flagBits` and sections. Section kind `0` is one body document. Section kind `1` is a document sequence (`insert` / `update` / `delete` batches). The handler reads at most `limits.max_query_text` bytes; a longer declared length is `limit_exceeded:query_text` and the connection closes.

`hello` / `isMaster` do not advertise compression. `OP_COMPRESSED` (opcode `2012`) is refused by name. Flag bit `checksumPresent` (bit 0) and `moreToCome` (bit 1) are refused by name before a command runs. `exhaustAllowed` (bit 16) is ignored and the reply is a normal single message.

Legacy opcodes are this protocol at the signature layer and a protocol error at the command layer: `OP_REPLY` (1), `OP_UPDATE` (2001), `OP_INSERT` (2002), `OP_QUERY` (2004), `OP_GET_MORE` (2005), `OP_DELETE` (2006), `OP_KILL_CURSORS` (2007). The reply is one OP_MSG document `{ok: 0, code: 17, codeName: "ProtocolError", errmsg: "not_supported:<OPCODE>"}`, then the connection closes. No command runs.

`hello` and `isMaster` advertise a standalone:

- `isWritablePrimary: true`, `ismaster: true`, `ok: 1`
- no `setName`, `hosts`, `passives`, `arbiters`, `setVersion`, `msg`
- `minWireVersion: 6`, `maxWireVersion: 17` (OP_MSG required; no transaction or retryable-write claim beyond refusing those commands)
- `maxBsonObjectSize` = `min(limits.max_value, limits.max_query_text)` — the effective per-document cap, **not** the MongoDB 16 MiB constant
- `maxMessageSizeBytes` = live `limits.max_query_text` (default 1 MiB) — **not** the MongoDB 48 MiB constant
- `saslSupportedMechs: ["SCRAM-SHA-256"]` when the client asked
- no `compression` field
- no `$clusterTime` and no `operationTime` (the product clock stays the WAL stamp; this process is not a replica set)

**Rationale**: The framing is a few dozen lines and must refuse opcodes the driver crates would accept. Owning it keeps the refusal list in this feature's contract.

**Alternatives considered**: A third-party OP_MSG crate. Rejected: the ones in general use sit next to the driver and advertise compression and sessions. The signature path has to stay in `protocol-core`, which those crates do not know about.

## R3 — How `document_store` rows are keyed today

**Decision**: Keep `ContainerCatalog::put` / `get` / `keys`. Do not add a byte-key API. Encode `_id` into the existing `String` key with the rule in `data-model.md`.

What the code does:

- Rows are `HashMap<ContainerId, HashMap<String, Vec<u8>>>` (`crates/types/src/catalog.rs`).
- `put(id, key: &str, value: Vec<u8>)` (line 491) writes the blob. For persistent and hybrid modes it calls `durable_put` **before** the map insert. The hook is `StorageEngine::durable_put_hook`, which runs `put_kv_durable_blocking` inside `storage::run_blocking` (`crates/storage/src/lib.rs`).
- `get` returns the blob bytes. There is no version header and no field index.
- `operations_for_type("document_store")` is `put`, `get`, `delete`, `search` (`crates/query/src/planner.rs`). Nothing in that list evaluates a field predicate.
- Conformance `g11_document_store_blob_crud` stores the Redis key `doc1` and the raw value bytes, and reads them back with `GET`. The PostgreSQL path uses the same pair as `INSERT` / `SELECT` columns `id` and `value` (`crates/conformance/tests/document_store.rs`).
- `L3Model::DocumentStore` is snapshot-capable (`crates/types/src/lib.rs`). `KvStore` is not. The index sidecar therefore cannot be asked for a snapshot read; document reads can.

The value this feature stores is the BSON document and nothing else, so a Redis `GET` or a PostgreSQL blob read returns that document. The key is the `_id` string when that string is a safe catalog key, and `mdb1:` + hex otherwise, so ObjectId and the other non-string types fit the `String` slot.

**Rationale**: A new key type would fork the catalog. The G11 blob contract is the cross-protocol proof the spec asks for.

**Alternatives considered**: Store a private envelope (version, indexes, expiry) in front of the BSON. Rejected: other protocols would see the envelope, not the document. Expiry and indexes live in the sidecar.

## R4 — `kv_store` scan order

**Decision**: Index entry keys are lowercase hex of an order-preserving binary encoding. `keys()` sort order is then MongoDB comparison order.

What the code does:

- `ContainerCatalog::keys` collects the map keys and `sort`s them (`catalog.rs` line 575). Rust `String` sort is byte order of the UTF-8, which for an ASCII hex string is lexicographic order of the hex.
- `scan(id, cursor, count, match_pat)` walks that sorted vector from `cursor` and applies a `*` / `?` glob (`catalog.rs` line 583). The cursor is an index into the sorted vector, not a key. A prefix scan is a glob `prefix*`.
- The planner op set for `kv_store` is `get`, `set`, `del`, `exists`, `scan`. Those four mutations plus `scan` are the whole index API this feature uses. `set` is `put`.

Hex is mandatory because the catalog key is a `String`: a raw BSON byte string is not always valid UTF-8, and a `0x00` cannot appear in a `String`.

**Rationale**: Reusing `scan` avoids a new ordered index type. The encoding is specified so that `1` (int) and `1.0` (double) share a numeric prefix and a unique index treats them as one key, which is MongoDB's rule.

**Alternatives considered**: `search_index` (`L3Model::SearchIndex`, OpenSearch segments). Rejected by the design review: that engine stores analyzed text, not ordered BSON keys. A later text command could project into it. This feature does not create one.

## R5 — How a handler invokes the relational IR

**Decision**: The MongoDB handler lowers `find` and aggregation to `spacestorage_query::relational::RelationalPlan` and calls `PlannerEngine::execute_relational`. It does not evaluate predicates itself.

What the code does today:

- The IR nodes are `Scan`, `Filter`, `Project`, `Sort`, `Limit`, `Aggregate`, `Join`, `ArrayJoin`, plus others the MongoDB lowerer does not emit (`crates/query/src/relational.rs`). `JoinNode.on` is a list of equi-join column pairs. `AggregateCall.function` is a string. `AggFn` in `request.rs` is `Count`, `Sum`, `Min`, `Max`, `Avg`, and the later time-series variants. There is no `First`, `Last`, `Push`, or `AddToSet`.
- `BinaryOp` covers `Eq`, `NotEq`, `Lt`, `LtEq`, `Gt`, `GtEq`, `And`, `Or`. `Expr::InList` and `Expr::Unary(Not)` exist. `Expr::Call` exists for scalar functions. There is no regex, `$type`, or `$elemMatch` node.
- `PlannerEngine::execute_relational_typed` (`crates/query/src/engine.rs` line 539) classifies the root as a `ColumnarOp` and calls `ColumnarOps::execute`. If no columnar capability is wired it returns `NotSupportedByType { ty: "columnar_table", .. }`. The walk of `Filter` / `Project` / `Sort` / `Aggregate` that exists today is `crates/columnar/src/exec/mod.rs`, and it scans columnar parts.
- ClickHouse gets there from `handler-clickhouse`: `chsql` lowers SQL to `RelationalPlan`, and `dispatch.rs` calls the planner. The handler does not walk the tree. PostgreSQL's simple blob path does not use this IR; `catalog_exec.rs` `select_rows` only filters `WHERE id =` / `WHERE key =` on document and kv containers.
- `CursorPortal` (`crates/query/src/txn.rs`) is `{name, columns, rows, pos}` on a transaction. MongoDB cursors copy that shape onto the connection. They are not transaction portals. Transactions stay refused.

**Decision for the gap**: Add `crates/query/src/document_scan.rs`. `execute_relational` checks the catalog model of every `Scan`. If every scan is `document_store` in the plan's namespace, it runs `document_scan` and does not call `ColumnarOps`. The scan reads `keys` + `get`, or an index prefix via the sidecar, decodes BSON, and evaluates the node tree: `Filter` (with the `mdb_*` calls), `Project`, `Sort`, `Limit`, `Aggregate`, `Join`, `ArrayJoin`. Comparison uses R8, not the columnar comparator.

The handler **only lowers**: it produces the plan and calls `PlannerEngine::execute_relational`. It contains no predicate evaluation, sort comparator, or aggregation loop. Executing the tree is `document_scan`'s job and is recorded here as a decision so `/speckit-tasks` owns it as a deliverable in `crates/query`, not as an implicit property of `PlannerEngine`.

`operations_for_type("document_store")` gains `scan`. That is the additive catalog operation. No new `L3Model`.

BSON literals that are not already a `LiteralValue` become `LiteralValue::Bson(Vec<u8>)` (one BSON value). `$exists`, `$type`, `$regex`, `$size`, and one-level `$elemMatch` become `Expr::Call` with names `mdb_exists`, `mdb_type`, `mdb_regex`, `mdb_size`, `mdb_elem_match`. `$regex` uses the workspace `regex` crate. Four accumulators are added to `AggFn`: `First`, `Last`, `Push`, `AddToSet`. Columnar code that matches these exhaustively refuses the new literal, the `mdb_*` calls, and the four accumulators by name. The MongoDB lowerer is the only producer.

**Rationale**: The constitution forbids the handler becoming a planner, and it forbids a second type hierarchy. The columnar executor cannot read `document_store` rows and its sort is not BSON order, so pretending `ColumnarOps` already scans documents would be false. The new code is a scan leaf plus evaluation of the existing tree, owned by `crates/query`.

**Alternatives considered**:

- Run documents through `columnar` by converting each document into a part. Rejected: that is a second copy of the data and the wrong comparison order.
- Evaluate the filter in the handler and call `get` only for `_id`. Rejected: the handler would be an executor, and aggregation would not share the IR.
- Add a `DocumentScan` node type beside `Scan`. Rejected: `Scan` already names a source. The source's `L3Model` selects the leaf.

## R6 — Durability, delete, quorum, HLC

**Decision**: Puts keep using `durable_put`. Deletes grow a sibling hook that appends `WalRecordType::Delete` (already defined in `crates/storage/src/wal/record.rs` and applied in `restore.rs`) via a `delete_kv_durable_blocking` next to `put_kv_durable_blocking`. `delete_row` removes the memory row only after the hook returns. `j: true` is that wait. Memory-mode containers have no hook; `j: true` on them is `quorum_unsatisfiable`.

`w` and read concern set `QueryOptions.quorum_write` and `quorum_read` (`crates/query/src/options.rs`). The built-in write default is `TWO`, the built-in read default is `ONE`, which is constitution VIII. An explicit level whose ack count is greater than the live replicas in the container's `quorum_domain` is `ExecError::QuorumUnsatisfiable` before `put`. An omitted `w` that the deployment cannot satisfy is clamped, `quorum_clamped` is set, and the reply reports the effective `w`. Mapping table: [`contracts/concerns.md`](contracts/concerns.md).

The WAL stamp stays the stamp `put_kv_durable` already writes. This protocol does not add a cluster time, an oplog, or an HLC of its own.

**Rationale**: `delete_row` (`catalog.rs` line 564) currently only edits the `HashMap`. A TTL delete or a client delete that returned before a `Delete` record existed would come back after restart. The record type is already on disk. The hook shape matches `durable_put`, including `run_blocking`, so fsync stays off the worker.

**Alternatives considered**: A MongoDB oplog as the durability log. Rejected: constitution II points at intent 13, and replica-set replication is refused by name.

## R7 — First-binary handler fence, as it exists today

**Decision**: Do not add a Cargo feature. Extend the inventories the way `prometheus` was extended.

What the code does today (read 2026-12-11):

- `crates/node/src/lib.rs` `HANDLER_NAMES` is a static list (admin, admin-http, internode, replication, postgresql, redis, echo, cassandra, elasticsearch, clickhouse, clickhouse-http, s3, webdav, syslog, prometheus). `built_handler_names()` returns that list. `Node::boot` registers those handlers in one block. `CLIENT_RELEASE` is `"complete-product"`.
- `crates/spacestoraged/src/main.rs` calls `load_file` with `built_handler_names()` and `ValidateOptions::complete_product()`. A name absent from that list fails with `entrypoint_unknown_handler` (`crates/config/src/validate.rs`).
- `crates/release-profile/src/handlers.rs`: `HC_REQUIRED` is the shared twelve (four non-protocol plus eight protocol names). `CP_ONLY_REQUIRED` is `["prometheus"]`. `FIRST_BINARY_FORBIDDEN` lists cassandra, elasticsearch, clickhouse, clickhouse-http, s3, webdav, prometheus. `HandlersComplete` does not include `prometheus`. Comments in that file say a new complete-product-only handler goes on `CP_ONLY_REQUIRED` so `HandlersComplete` stays at twelve.
- `crates/compat/src/profile.rs`: `FirstBinary` protocol handlers are `postgresql` and `redis`. `HandlersComplete` is the eight. `CompleteProduct` is those eight plus `prometheus`. `allows_handler` is that list. The unit test `complete_product_adds_prometheus_to_the_eight_protocol_handlers` pins the length at 9 and index 8 at `prometheus`.
- `crates/conformance/src/lib.rs` `first_binary_handler_names()` and `handlers_complete_handler_names()` are the narrower lists the profile tests pass to `parse_validate`. `handlers_absent.rs` asserts unknown names fail against the full `HANDLER_NAMES`. There is no compile flag that removes cassandra or webdav from the daemon.
- `crates/conformance/Cargo.toml` still declares feature names. `handlers-complete = []` and `opensearch = []` are empty. `complete-product` only turns those empty flags on. `ch-core` through `ch-complete` are real and gate ClickHouse. The 2026-10-29 note in `docs/milestones/009-full-product.md` says the gate is `cargo test -p spacestorage-conformance` and that the old profile features are gone. That note is stale about the feature *names* (they are still declared) and right about the daemon: one build, and the empty flags do not select handlers. `AGENTS.md` states the same merge gate.
- `decide_search_engine` consults `HandlerBuildSet::is_forbidden("elasticsearch")` and refuses to build a search engine. That is specific to search. Protocol handlers are still registered.

So "the first binary fails startup when `mongodb` is configured" means: `parse_validate` with `first_binary_handler_names()` and `ValidateOptions::first_binary()` returns `entrypoint_unknown_handler`, the same assertion `crates/conformance/tests/release_profile_webdav.rs` makes for `webdav`. The shipped daemon's name list includes `mongodb`, so the complete product serves it. `HandlersComplete`'s eight names do not gain `mongodb`.

**Rationale**: A `mongodb` feature that compiled the handler out would contradict the live node, which links every current protocol into one binary, and would contradict the instruction not to invent a flag the 2026-10-29 gate does not have.

**Alternatives considered**: `cfg(feature = "mongodb")` on the register call, copied from `clickhouse`. Rejected: that feature exists because the columnar engine is optional. Protocol handlers are not gated that way. Copying it would make `cargo test -p spacestorage-conformance` miss the suite unless a new flag were turned on.

## R8 — BSON comparison order

**Decision**: One comparator, used by `document_scan` sort and filter and by the index key encoder.

Precedence, low to high, matching MongoDB's comparison/sort order:

1. MinKey
2. Null
3. Numbers (int32, int64, double, decimal128), compared by numeric value
4. String (and Symbol, if one appears, in the same class)
5. Object (document), field by field
6. Array, element by element
7. BinData
8. ObjectId
9. Boolean
10. Date
11. Timestamp
12. Regular expression
13. MaxKey

Numbers of different BSON types compare as numbers, so `{a: 1}` matches `{a: 1.0}` and sorts in the same place. NaN is less than every other number, and NaN equals NaN for a filter. Two values of different classes order by the class, not by their payload.

The index encoding writes the class byte, then a payload that sorts in this order. All numbers share one class byte and one numeric payload, so a unique index collides `1` and `1.0`.

**Rationale**: Session 2026-12-11 made this the comparison rule. The columnar comparator does not implement it (R5).

**Alternatives considered**: `bson::Bson`'s `Ord`. Rejected in R1.

## R9 — Authentication conversation

**Decision**: New code is the conversation only. The verifier is `PrincipalRecord::scram`.

What the code does:

- `ScramVerifier` is `{salt, iterations, stored_key, server_key}` (`crates/authz/src/principal.rs`).
- `PrincipalRecord::set_password` derives `BasicVerifier` and Digest HA1 and does not write `stored_key` or `server_key`. `PrincipalStore::authenticate` checks `verify_basic`.
- PostgreSQL `begin_scram` (`crates/handler-postgresql/src/auth.rs`) derives a salted password from a plaintext `UserStore`, not from `ScramVerifier`.
- ClickHouse auth (`crates/handler-clickhouse/src/auth.rs`) uses `PrincipalStore` and a login→namespace map, and verifies with `authenticate` (the basic verifier). Namespace admission for tenant protocols is `admit_tenant_login` (`crates/tenancy/src/roles.rs`): `admin` may omit a namespace, any other login needs a non-empty binding, `replication` is refused.

The MongoDB conversation is `saslStart` / `saslContinue` with mechanism `SCRAM-SHA-256`: client-first, server-first (`r`, `s`, `i` from the stored verifier), client-final proof checked against `stored_key`, server signature from `server_key`. `set_password` also derives `stored_key` and `server_key` with the same salt and iteration count it already stores for Basic, using the workspace `pbkdf2`, `hmac`, and `sha2` crates. Existing basic and digest fields stay. Callers that left dummy `stored_key` bytes and then called `set_password` start getting real keys; callers that never set a password are unchanged.

After the proof checks, `admit_tenant_login` runs. Failure is an authentication error and the connection stays unauthorized. The binding source is the same login→namespace map the node already passes into other protocol handlers, not a MongoDB user collection.

**Important correction**: `admit_tenant_login` (`crates/tenancy/src/roles.rs`) returns `Ok` for login `admin` with `bound = None`, by design for the product admin tenant. This protocol's spec does **not** inherit that exemption (FR-MDB-023: "including the product admin principal"). The handler therefore adds its own post-admission check: after `Ok`, the session must hold a resolvable namespace for the command about to run; `admin` resolves like any other login, and every non-exempt command without one is refused. The check lives in the handler's auth/command path (plan, Auth), not in a change to the tenancy helper shared with other protocols.

**Rationale**: A second credential file would violate constitution XIII. The PostgreSQL conversation cannot be reused as-is because it needs the plaintext password, which the product store does not keep. Trusting `admit_tenant_login` alone would authenticate an unbound `admin`, which the amended spec forbids.

**Alternatives considered**: Verify SCRAM by asking `authenticate` for the plaintext. Rejected: the store does not have the plaintext, and Basic's PBKDF2 output is not a SCRAM `stored_key`.

## R10 — Wrong protocol, classify-before-execute, not-supported rendering

**Decision**: Copy the shape of `handler-cassandra` and `handler-webdav`, not their codecs.

- Cassandra `serve` calls `peek_signature(..., ProtocolFamily::Cassandra, default_timeout())` before reading a frame (`crates/handler-cassandra/src/handler.rs`). `default_timeout()` is `Duration::from_secs(1)`.
- WebDAV has one `classify_gate` (`crates/handler-webdav/src/router.rs`). `dispatch` returns a `501` with `X-SpaceStorage-Error: not_supported` and the verb name when the class is `MustNot`, before any handler body runs (`dispatch.rs`).
- ClickHouse maps `ExecError::NotSupported` to a wire exception that names the cause (`handler-clickhouse/src/dispatch.rs`).

The MongoDB handler peeks with `ProtocolFamily::MongoDb`, then classifies the command name against the closed list, then classifies operators and stages, and only then touches the catalog. The wire form is `{ok: 0, errmsg: "not_supported:<name>", code, codeName}` from [`contracts/refusals.md`](contracts/refusals.md). A mismatch uses the same document shape with `errmsg: "protocol_mismatch"` so a non-MongoDB client still gets this protocol's bytes within the 1 second peek.

**Alternatives considered**: A generic TCP reset on mismatch. Rejected: FR-MDB-005 requires an error in MongoDB form.

## R11 — TTL and background work

**Decision**: Visibility is a predicate on the document scan (a document whose indexed date + `expireAfterSeconds` is `< now` is not a row). Physical delete is one task started from `Node::boot`, cancelled by the node's `CancellationToken`, interval 30 seconds. Each delete uses the durable delete hook from R6. The task is not spawned per connection and does not run on the accept loop.

**Rationale**: The spec requires immediate absence from `find` and aggregation, and deletion within 60 seconds. A 30 second period leaves a full pass of slack. `run_blocking` inside the hook is the existing way fsync leaves the worker; the task calls that hook rather than calling `fsync` itself.

**Alternatives considered**: Delete lazily on the next `find` only. Rejected: the spec requires a background pass within 60 seconds even if nobody reads. A sweep on a Tokio worker that calls `fsync` directly. Rejected: constitution II.

## R12 — Limits

**Decision**: Two caps, both from the live `Limits`, plus the existing per-key, per-result, and connection caps.

| Bound | Value | Kind reported |
| --- | --- | --- |
| OP_MSG `messageLength` | `limits.max_query_text` (default 1 MiB) | `limit_exceeded:query_text` |
| Advertised `maxMessageSizeBytes` | `limits.max_query_text` | — |
| Advertised `maxBsonObjectSize` | `min(limits.max_value, limits.max_query_text)` (default 1 MiB, because query text is 1 MiB) | — |
| One document on a write | `min(limits.max_value, limits.max_query_text)` | `limit_exceeded:document` |
| Catalog key | `check_key`, 1 KiB | `limit_exceeded:key` |
| Materialized result | `check_result`, 64 MiB | `limit_exceeded:result` |
| Connections | 10_000 per entrypoint, 1_000 per principal | `limit_exceeded:connections_*` |

`limit_exceeded:document` is the protocol-level kind `FR-MDB-100` names; it is mapped to code 10334 in [`contracts/refusals.md`](contracts/refusals.md). The handler does not clip a document, a batch, or a cursor page. `Limits::check_value` stays as the storage backstop and cannot fire for a document that already passed the effective document cap.

**Rationale**: FR-MDB-100 / FR-MDB-104 define one message cap and an advertised document cap derived from the product limits. Advertising the MongoDB 16 MiB / 48 MiB constants would promise a message size the entrypoint refuses. A driver that reads `maxBsonObjectSize` must get a value that actually stores.

**Alternatives considered**: Advertise `max_value` (16 MiB) and accept messages up to it. Rejected: the message cap is `max_query_text`, so the promise would be false. Advertise the constants and truncate. Rejected by the no-silent-truncation rule.

## R13 — Request-field tolerance and the named refusals

**Decision**: Reject only names, never unrecognized keys (FR-MDB-006). Decoding accepts every element. After decoding, the handler evaluates the closed **named** lists and refuses entries from them; every other field is ignored.

| Field / class | Behaviour |
| --- | --- |
| `$readPreference`, `comment`, `client`, `helloOk`, `apiVersion`, `apiStrict` | accepted; driver metadata ignored |
| `$db`, `maxTimeMS`, `writeConcern`, `readConcern` | honored by the command that defines them |
| bare `lsid` | **accepted and ignored** — a no-op, not a refusal |
| `txnNumber`, `autocommit`, `startTransaction`, `commitTransaction`, `abortTransaction` | refused by name (`not_supported:<field>`) |
| `$clusterTime` and cluster gossip fields (metadata that exists only for replica-set cluster time) | refused by name |
| MongoDB-native create option keys (`timeseries` object, `capped`, `viewOn`, `clusteredIndex`, `validator`, `validationLevel`, `validationAction`) | refused by name before create |
| commands, operators, stages, index options, mechanisms outside the closed lists | refused by name |

**Rationale**: Unmodified drivers attach metadata the product does not model. Rejecting unknown keys would make the compatibility promise untestable and would refuse `lsid`, which every modern driver sends. Closure is provable because the refusal lists are finite and every entry is enumerated in [`contracts/refusals.md`](contracts/refusals.md).

**Alternatives considered**: Strict whitelist parsing. Rejected: it refuses the very clients the spec requires. Treat `lsid` as a transaction. Rejected by the spec clarification: only `txnNumber` and the transaction fields refuse.

## R14 — Implicit `_id_` uniqueness and the duplicate-key guard

**Decision**: Every `document_store` collection has an implicit unique index named `_id_`. It has **no** `__def/` row and no index entries: the catalog row key *is* the `_id`, so uniqueness is row-key uniqueness. The guard is a read-before-put.

What the code does today: `ContainerCatalog::put` (`crates/types/src/catalog.rs`) hooks the WAL, then `map.insert(key, value)` — an existing row is silently replaced. `exists(id, key)` is available and cheap.

Therefore the write path is:

1. Compute the canonical key (section 3 of [`data-model.md`](data-model.md)).
2. `exists(id, key)` → on a hit, `DuplicateKey` 11000 naming the conflicting `_id`; **no** `put`, no index rows.
3. Otherwise the unique secondary precheck (section 5), then `put`, then index rows.

Steps 1–3 run in the same coordinating-node catalog critical section that already serializes the unique precheck and the durable put, so the check cannot race. A replacement or operator update addresses an existing row and does not take this path. `listIndexes` synthesizes `_id_` so `mongosh` sees it.

**Rationale**: FR-MDB-055 and FR-MDB-101 make `_id` a unique index and make a collision an error rather than an overwrite. A read-before-put keeps `put`'s signature, the WAL hook, and the L3 model unchanged.

**Alternatives considered**: Change `put` to `put_if_absent` and teach every caller. Rejected: a cross-cutting signature change for one protocol, and it would still need the secondary-index precheck. An `_id_` entry in the sidecar. Rejected: duplicate storage of a fact the row key already encodes.

## R15 — Error-code vocabulary, catalog existence, and GridFS

**Decision**: Use MongoDB's documented codes in [`contracts/refusals.md`](contracts/refusals.md): 43 `CursorNotFound`, 26 `NamespaceNotFound`, 48 `NamespaceExists`, 73 `InvalidNamespace`, 11000 `DuplicateKey`, alongside the existing 13/17/18/50/59/71/100/115/229/334/10334/10335/40324.

Catalog existence is closed, not incidental: `create` on an existing collection → 48; `createIndexes` on a missing collection → 26; `update` / `delete` on a missing collection → success, zero affected; `drop` of a missing collection → no-op success; `getMore` on an unknown or killed cursor → 43 naming the id. `fs.files` and `fs.chunks` are **ordinary user collections**: there is no GridFS command set, and CRUD on those names succeeds.

Mechanism refusal echoes the string the client sent. LDAP clients send `PLAIN`, so the error names `PLAIN`; X.509 clients send `MONGODB-X509`. The name `LDAP` is never synthesized from the product's intent.

**Rationale**: FR-MDB-034, FR-MDB-035, FR-MDB-058, and the GridFS clarification are all about honest, checkable failure modes. A driver branches on `code`, and mongosh prints `codeName`; approximating both with 115 or with a generic error would hide the real condition.

**Alternatives considered**: Return 115 for every negative case. Rejected: the spec distinguishes duplicate key, namespace, and cursor conditions. Special-case GridFS. Rejected explicitly by FR-MDB-095.
