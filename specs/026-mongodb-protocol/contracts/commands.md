# Contract: commands

**Feature**: `026-mongodb-protocol` | FR-MDB-020 … FR-MDB-081, FR-MDB-050

The command is the first element of the OP_MSG body. `$db` is the namespace for that command. Authentication and the closed lists are checked before any catalog write. Operators and stages are in [`operators.md`](operators.md). Refused names are in [`refusals.md`](refusals.md).

`maxWriteBatchSize` advertised in `hello` is 1000. A larger `insert` / `update` / `delete` / `bulkWrite` batch is `limit_exceeded:query_text` if the bytes exceed the cap, otherwise a command error naming `maxWriteBatchSize`. Nothing from that batch is written.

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
| `saslStart` | Mechanism must be `SCRAM-SHA-256`. Payload is the client-first SCRAM message. Reply: `conversationId`, `done: false`, server-first payload (`r=`, `s=`, `i=` from `ScramVerifier`). |
| `saslContinue` | Client-final proof. On success `done: true` and the server signature. Then `admit_tenant_login`. No namespace binding → authentication failure, session stays unauthorized. |

`saslSupportedMechs` on `hello` returns only `SCRAM-SHA-256`.

## CRUD

| Command | Behaviour |
| --- | --- |
| `insert` | Each document in `documents`. Missing `_id` gets an ObjectId, stored and returned in `insertedIds`. `ordered: true` (default) stops at the first error and keeps earlier inserts. `ordered: false` continues. |
| `find` | Filter, `sort`, `skip`, `limit`, `projection`, `batchSize`. First batch plus `cursor.id`. `_id` equality alone is `get`. Anything else is a `RelationalPlan` on `document_scan`. |
| `update` | `updates[]` of `{q, u, upsert, multi}`. `u` is either a replacement document or update operators. `multi` updates every match. `upsert` inserts the filter equalities plus the update when nothing matches. |
| `delete` | `deletes[]` of `{q, limit}`. `limit: 1` deletes one. `limit: 0` deletes every match. |
| `getMore` | Next batch of a live cursor. `batchSize` optional. |
| `killCursors` | Drops the named ids that belong to this connection. |
| `bulkWrite` | Only `insertOne`, `updateOne`, `updateMany`, `deleteOne`, `deleteMany`. `ordered` follows the spec clarification: `true` stops and keeps earlier successes; `false` runs the rest and reports every error. |

`n`, `nModified`, and write errors follow the usual command reply. A write error includes `index` and the code from [`refusals.md`](refusals.md).

## Indexes

| Command | Behaviour |
| --- | --- |
| `createIndexes` | Single-field, compound, `unique`, multikey (detected from array values, not from a flag), TTL (`expireAfterSeconds` on one date field). |
| `listIndexes` | The `__def/` rows for that collection. |
| `dropIndexes` | One name, a list, or `*`. Removes definitions and `k/` entries. |

`explain` on `find` or `aggregate` returns `ok: 1` and a `queryPlanner` with `namespace`, `indexFilterSet: false`, and a winning plan whose `stage` is `IXSCAN` (with `indexName`) or `COLLSCAN`. It does not include `shardName` or replica-set fields. The stage matches the access path the scan actually used.

## Aggregation

`aggregate` with `pipeline` of the stages in [`operators.md`](operators.md), `cursor` (required; `explain` may omit a client cursor). `$lookup` `from` is a collection in the same `$db`. A `from` that names another database, or a pipeline-style `$lookup`, is refused before execution.

## Catalog

| Command | Behaviour |
| --- | --- |
| `listDatabases` | `databases[]` of `{name, empty}` for namespaces this principal may use. Not the full cluster list. `nameOnly` is honored. |
| `listCollections` | Containers in `$db` whose names do not start with `__mdb.`. `nameOnly` honored. |
| `create` | No `type` → `document_store`, persistent. `type: "<L3 machine name>"` → that model. |
| `drop` | Drops the collection and its `__mdb.idx.*` sibling. |
| `dropDatabase` | Drops every container in `$db`. |
| `renameCollection` | Same namespace only. Renames the sibling. `dropTarget: true` drops the target first. Cross-database is refused. |
| `collStats` | `count`, `size` (sum of value bytes), `storageSize` (same logical size; this product does not invent a compressed size), `nindexes`. No shard or capped fields. |
| `dbStats` | Sum of `collStats` over the namespace's visible collections, plus `collections`. |
| `explain` | See indexes above. `explain` of a command other than `find` and `aggregate` is `not_supported:explain`. |

## Write and read concern

Accepted on the commands above when the command takes a write or a read. Mapping: [`concerns.md`](concerns.md).
