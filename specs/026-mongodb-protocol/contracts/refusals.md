# Contract: refusal catalog

**Feature**: `026-mongodb-protocol` | FR-MDB-006, FR-MDB-012, FR-MDB-021, FR-MDB-024, FR-MDB-034, FR-MDB-035, FR-MDB-044, FR-MDB-054, FR-MDB-055, FR-MDB-058, FR-MDB-062, FR-MDB-073, FR-MDB-090 … FR-MDB-103

Every refusal is `{ok: 0, errmsg, code, codeName}` or a write error with the same `code` and `errmsg`. `errmsg` always contains the refused name. Nothing is written. A silent `{ok: 1}` for a name in this catalog is a defect.

This catalog is the whole closure rule: a request field or argument that is **not** listed here is accepted and ignored (FR-MDB-006). Tolerance never suppresses a listed refusal.

`errmsg` shapes:

| Situation | `errmsg` |
| --- | --- |
| Command, stage, operator, index option, mechanism, opcode, flag | `not_supported:<name>` |
| Authorization | `unauthorized:<database>` |
| Authentication | `authentication_failed` or `not_supported:<mechanism>` |
| Limit | `limit_exceeded:<kind>` with `kind` one of `key`, `value`, `query_text`, `document`, `result`, `batch`, `connections_entrypoint`, `connections_principal` |
| Duplicate unique key | `duplicate_key:<index name>`; for the implicit index the name is `_id_` and the conflicting value follows in `keyValue: {_id: <value>}` |
| Quorum | `quorum_unsatisfiable:<w or concern>` |
| Timeout | `max_time_ms_expired` |
| Cursor | `cursor_not_found:<id>` (code 43) |
| Reserved name | `invalid_namespace:<name>` (code 73) |
| Wrong protocol bytes | `protocol_mismatch` |

A **mechanism** refusal echoes the exact string the client sent: an LDAP client negotiates `PLAIN`, so the error is `not_supported:PLAIN`; an X.509 client sends `MONGODB-X509`, so the error is `not_supported:MONGODB-X509`; SCRAM-SHA-1 is `not_supported:SCRAM-SHA-1`. The product never rewrites `PLAIN` into `LDAP`.

## Codes

| Code | `codeName` | When |
| --- | --- | --- |
| 13 | `Unauthorized` | Command database the principal may not use, including a per-command namespace that does not resolve. No data access. Code 18 is used when the same absence appears at authentication time. |
| 17 | `ProtocolError` | Legacy opcode, `OP_COMPRESSED`, bad flag bit, checksum, `moreToCome`, protocol mismatch. |
| 18 | `AuthenticationFailed` | Bad proof, unknown login, disabled principal, or no namespace binding resolved at authentication time (including `admin` with no resolvable namespace). |
| 26 | `NamespaceNotFound` | `createIndexes`, `listIndexes`, `collStats`, or `dbStats` on a missing collection. Not used for `find`, `aggregate`, `update`, `delete`, or `drop` — see [What is not a refusal](#what-is-not-a-refusal). |
| 43 | `CursorNotFound` | `getMore` on an unknown or killed cursor. `errmsg` names the cursor id. |
| 48 | `NamespaceExists` | `create` on a collection that already exists, in the same or a different shape. Nothing is replaced. |
| 50 | `MaxTimeMSExpired` | `maxTimeMS` or the server default timeout. |
| 59 | `CommandNotFound` | Used only when the body has no command element. A known-but-refused command uses 115, not 59, so probes can tell "we refuse this" from "we did not parse a command". |
| 71 | `TooManyConnections` | `limit_exceeded:connections_entrypoint` or `limit_exceeded:connections_principal`. The handler writes the document and closes. Tests match `errmsg`. |
| 73 | `InvalidNamespace` | A user `create` whose database or collection name carries the reserved `__mdb.` prefix. Server-internal names are not user names. |
| 100 | `UnsatisfiableWriteConcern` | Explicit `w`, or `j: true`, that the deployment cannot satisfy. `errmsg` is `quorum_unsatisfiable:<w or j>`. |
| 115 | `CommandNotSupported` | Refused command, including replica-set, sharding, transaction, change-stream, user/role, and view commands. Also `not_supported:linearizable` and `not_supported:snapshot`. |
| 229 | `ShutdownInProgress` | The node is draining. Not a limit error. |
| 334 | `MechanismUnavailable` | SCRAM-SHA-1, MONGODB-X509, PLAIN, GSSAPI, and any other mechanism. `errmsg` is `not_supported:<mechanism as sent>`. |
| 11000 | `DuplicateKey` | Duplicate `_id` (implicit `_id_` index) or a unique secondary index conflict. The document is absent and no row is overwritten; `keyValue` carries the conflicting key. |
| 10334 | `BSONObjectTooLarge` | `limit_exceeded:document`, `limit_exceeded:value`, `limit_exceeded:key`, `limit_exceeded:query_text`, or `limit_exceeded:batch` (a batch over the advertised `maxWriteBatchSize`). `errmsg` still carries the kind. |
| 10335 | `ResultTooLarge` | `limit_exceeded:result`. The `errmsg` is the contract; the code distinguishes a result cap from a document cap. |
| 40324 | `Location40324` | An operator or stage name that is not in [`operators.md`](operators.md), and a refused modifier (`$slice`, `$position`, `$sort`, `includeArrayIndex`, `preserveNullAndEmptyArrays`, `$lookup` `pipeline`). |

## Commands refused by name (code 115)

Replica set and oplog: `replSetInitiate`, `replSetReconfig`, `replSetGetStatus`, `replSetStepDown`, `replSetFreeze`, `isMaster` is **not** in this list (it is the standalone handshake). `replSetGetConfig`. Oplog commands: `getLog` is allowed to return an empty `log: []` only for the name `startupWarnings`; any other `getLog` name is `not_supported:getLog`. Direct reads of `local.oplog.rs` are `not_supported:oplog`.

Sharding and mongos: `addShard`, `removeShard`, `enableSharding`, `shardCollection`, `split`, `moveChunk`, `mergeChunks`, `refineCollectionShardKey`, `balancerStart`, `balancerStop`, `flushRouterConfig`, `listShards`.

Transactions and retryable writes: `startTransaction`, `commitTransaction`, `abortTransaction`. A body that contains `txnNumber` or the transaction fields (`autocommit`, `startTransaction`, `commitTransaction`, `abortTransaction`) or `$clusterTime` / gossip fields is `not_supported:<field>` and the write does not run. A bare `lsid` is **accepted and ignored** — it is not in this list. Ordinary writes without transaction fields succeed (FR-MDB-093).

Change streams and tailable cursors: `watch` is not a command; a `find` or `aggregate` with `tailable`, `awaitData`, or a `$changeStream` stage is `not_supported` naming that field or stage.

Server-side JavaScript: `$where`, `mapReduce`, `$function`, `$accumulator`, `eval`.

Views and MongoDB-native create options (distinct from the documented `type` string — see FR-MDB-032): `create` with `viewOn`, `pipeline` as a view, `capped`, `timeseries` (object), `clusteredIndex`, `validator`, `validationLevel`, or `validationAction` is refused by name before create. `collMod` of those options. A create whose `type` names an `L3Model` that requires a schema but supplies no schema fails with `schema_required` and creates nothing. GridFS has no extra commands; `fs.files` as an ordinary collection is allowed.

Users and roles: `createUser`, `updateUser`, `dropUser`, `dropAllUsersFromDatabase`, `grantRolesToUser`, `revokeRolesFromUser`, `usersInfo`, `createRole`, `updateRole`, `dropRole`, `dropAllRolesFromDatabase`, `grantPrivilegesToRole`, `grantRolesToRole`, `rolesInfo`.

Index kinds: any `createIndexes` key that is not `1` or `-1`, and the options named in [`data-model.md`](../data-model.md) section 4 (`2dsphere`, `text`, `hashed`, `wildcard`, partial, `collation`).

## Read concern refused by name (code 115)

`linearizable`, `snapshot`, `available`. Checked before the scan.

## What is not a refusal

| Situation | Reply |
| --- | --- |
| `find` / `aggregate` on a missing collection | `{ok: 1, cursor: {id: 0, ns, firstBatch: []}}` / empty result |
| `update` / `delete` on a missing collection | `ok: 1` with `n: 0` (`nModified: 0`); no container is created |
| `drop` of a missing collection | `{ok: 1}` (no-op success) |
| `dbStats` on an existing database with no visible collections | `{ok: 1}` with zero counters (`collections: 0`, zero sizes) |
| `killCursors` of an unknown id | `{ok: 1}` and the id is not in `cursorsKilled` |
| `fs.files` / `fs.chunks` CRUD | ordinary collection success; there is no GridFS command set (FR-MDB-095) |
| a bare `lsid`, `$readPreference`, `comment`, `client`, `helloOk`, `apiVersion`, `apiStrict` | accepted and ignored; the command runs normally (FR-MDB-006) |
