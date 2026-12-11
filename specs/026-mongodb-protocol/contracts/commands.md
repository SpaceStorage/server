# Contract: commands

**Feature**: `026-mongodb-protocol` | FR-MDB-020 … FR-MDB-081, FR-MDB-050

The command is the first element of the OP_MSG body. `$db` is the namespace for that command, except where noted below (`saslStart`/`saslContinue` use `authSource`; `listDatabases` is cluster-scoped; `renameCollection` is `admin`-scoped and authorizes both sides). Authentication and the closed lists are checked before any catalog write. Operators and stages are in [`operators.md`](operators.md). Refused names are in [`refusals.md`](refusals.md).

Fields and arguments outside the documented refusal lists are accepted and ignored, including a bare `lsid` (FR-MDB-006). `txnNumber` and the transaction fields still refuse.

`maxWriteBatchSize` advertised in `hello` is 1000. A larger `insert` / `update` / `delete` / `bulkWrite` batch is `limit_exceeded:batch` (naming `maxWriteBatchSize` in `errmsg`), or `limit_exceeded:query_text` when the bytes also exceed the message cap. Nothing from that batch is written.

Catalog existence is closed (FR-MDB-035): `create` on an existing collection → `NamespaceExists` (48); `createIndexes`, `listIndexes`, and `collStats` on a missing collection → `NamespaceNotFound` (26); `dbStats` addressed at a missing collection → `NamespaceNotFound` (26), while `dbStats` on an existing database with no visible collections is `{ok: 1}` with zero counters; `update` / `delete` on a missing collection → success with zero affected documents; `drop` of a missing collection → no-op success. A name under `__mdb.` → `InvalidNamespace` (73).

## Handshake (no user database, no authorization)

| Command | Success |
| --- | --- |
| `hello` | [`wire.md`](wire.md) standalone document |
| `isMaster` | same document |
| `buildInfo` | `ok: 1`, no replica or shard fields |
| `ping` | `{ok: 1}` |

## Authentication

| Command | Behaviour |
| --- | --- |
| `saslStart` | Mechanism must be `SCRAM-SHA-256`. Payload is the client-first SCRAM message. Reply: `conversationId`, `done: false`, server-first payload (`r=`, `s=`, `i=` from `ScramVerifier`). Authorization is resolved against the URI `authSource` string. |
| `saslContinue` | Client-final proof. On success `done: true` and the server signature. Then `admit_tenant_login`, then the handler's own namespace-resolution check. No binding resolved — **including for `admin`**, which `admit_tenant_login` alone would accept — → `AuthenticationFailed` (18) at authentication time, session stays unauthorized. A namespace that fails only later, per command, is `Unauthorized` (13). |

`saslSupportedMechs` on `hello` returns only `SCRAM-SHA-256`. A refused mechanism names the string the client sent (`PLAIN`, `MONGODB-X509`, `SCRAM-SHA-1`).

## CRUD

| Command | Behaviour |
| --- | --- |
| `insert` | Each document in `documents`. Missing `_id` gets an ObjectId, stored and returned in `insertedIds`. An `_id` that already exists is `DuplicateKey` (11000) and nothing is written for that document (implicit `_id_` index). `ordered: true` (default) stops at the first error and keeps earlier inserts. `ordered: false` continues. |
| `find` | Filter, `sort`, `skip`, `limit`, `projection`, `batchSize`. First batch plus `cursor.id`. `_id` equality alone is `get`. Anything else is a `RelationalPlan` on `document_scan`. |
| `update` | `updates[]` of `{q, u, upsert, multi}`. `u` is either a replacement document or update operators. `multi` updates every match. `upsert` inserts the filter equalities plus the update when nothing matches; an inserting `upsert` whose `_id` already exists is `DuplicateKey` and writes nothing. |
| `delete` | `deletes[]` of `{q, limit}`. `limit: 1` deletes one. `limit: 0` deletes every match. On a missing collection: success with zero affected. |
| `getMore` | Next batch of a live cursor. Unknown or killed id → `CursorNotFound` (43) naming the id. |
| `killCursors` | Drops the named ids that belong to this connection. Unknown ids are `{ok: 1}` and omitted from `cursorsKilled`. |
| `bulkWrite` | Only `insertOne`, `updateOne`, `updateMany`, `deleteOne`, `deleteMany`. `ordered` follows the spec clarification: `true` stops and keeps earlier successes; `false` runs the rest and reports every error. |

`n`, `nModified`, and write errors follow the usual command reply. A write error includes `index` and the code from [`refusals.md`](refusals.md).

## Indexes

| Command | Behaviour |
| --- | --- |
| `createIndexes` | Single-field, compound, `unique`, multikey (detected from array values, not from a flag), TTL (`expireAfterSeconds` on one date field). Missing collection → `NamespaceNotFound` (26). |
| `listIndexes` | The `__def/` rows for that collection, plus the synthesized implicit `_id_` unique index. A missing collection is `NamespaceNotFound` (26). |
| `dropIndexes` | One name, a list, or `*`. Removes definitions and `k/` entries. The implicit `_id_` cannot be dropped. |

`explain` on `find` or `aggregate` returns `ok: 1` and a `queryPlanner` with `namespace`, `indexFilterSet: false`, and a winning plan whose `stage` is `IXSCAN` (with `indexName`) or `COLLSCAN`. It does not include `shardName` or replica-set fields. The stage matches the access path the scan actually used.

## Aggregation

`aggregate` with `pipeline` of the stages in [`operators.md`](operators.md), `cursor` (required; `explain` may omit a client cursor). `$lookup` `from` is a collection in the same `$db`. A `from` that names another database, or a pipeline-style `$lookup`, is refused before execution.

## Catalog

| Command | Behaviour |
| --- | --- |
| `listDatabases` | `databases[]` of `{name, empty}` for namespaces this principal may use. Cluster-scoped: authorization derives from the command arguments, not `$db`. Not the full cluster list. `nameOnly` is honored. |
| `listCollections` | Containers in `$db` whose names do not start with `__mdb.`. `nameOnly` honored. |
| `create` | No `type` → `document_store`, persistent. `type: "<L3 machine name>"` → that model. Existing name → `NamespaceExists` (48). Reserved `__mdb.` prefix → `InvalidNamespace` (73). |
| `drop` | Drops the collection and its `__mdb.idx.*` sibling. Missing name → no-op success. |
| `dropDatabase` | Drops only the containers in `$db` the principal is authorized for, plus their `__mdb.idx.*` sidecars. Unauthorized containers stay, and `dropped` lists only what was dropped. |
| `renameCollection` | `admin`-scoped; source and target must both authorize. Same namespace only. Renames the sibling. `dropTarget: true` drops the target first. Cross-database is refused. |
| `collStats` | `count`, `size` (sum of value bytes), `storageSize` (same logical size; this product does not invent a compressed size), `nindexes`. No shard or capped fields. A missing collection → `NamespaceNotFound` (26). |
| `dbStats` | Sum of `collStats` over the namespace's visible collections, plus `collections`. Addressed at a missing collection → `NamespaceNotFound` (26); on an existing database with no visible collections → `{ok: 1}` with zero counters. |
| `explain` | See indexes above. `explain` of a command other than `find` and `aggregate` is `not_supported:explain`. |

## Write and read concern

Accepted on the commands above when the command takes a write or a read. Mapping: [`concerns.md`](concerns.md).
