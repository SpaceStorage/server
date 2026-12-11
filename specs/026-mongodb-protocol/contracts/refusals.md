# Contract: refusal catalog

**Feature**: `026-mongodb-protocol` | FR-MDB-012, FR-MDB-021, FR-MDB-024, FR-MDB-044, FR-MDB-054, FR-MDB-062, FR-MDB-073, FR-MDB-090 … FR-MDB-103

Every refusal is `{ok: 0, errmsg, code, codeName}` or a write error with the same `code` and `errmsg`. `errmsg` always contains the refused name. Nothing is written. A silent `{ok: 1}` for a name in this catalog is a defect.

`errmsg` shapes:

| Situation | `errmsg` |
| --- | --- |
| Command, stage, operator, index option, mechanism, opcode, flag | `not_supported:<name>` |
| Authorization | `unauthorized:<database>` |
| Authentication | `authentication_failed` or `not_supported:<mechanism>` |
| Limit | `limit_exceeded:<kind>` with `kind` one of `key`, `value`, `query_text`, `result`, `connections_entrypoint`, `connections_principal` |
| Duplicate unique key | `duplicate_key:<index name>` |
| Quorum | `quorum_unsatisfiable:<w or concern>` |
| Timeout | `max_time_ms_expired` |
| Wrong protocol bytes | `protocol_mismatch` |

## Codes

| Code | `codeName` | When |
| --- | --- | --- |
| 13 | `Unauthorized` | Command database the principal may not use. No data access. |
| 17 | `ProtocolError` | Legacy opcode, `OP_COMPRESSED`, bad flag bit, checksum, `moreToCome`, protocol mismatch. |
| 18 | `AuthenticationFailed` | Bad proof, unknown login, disabled principal, or no namespace binding. |
| 26 | `NamespaceNotFound` | Collection missing on a command that requires it (`find` on a missing collection is an empty cursor, not 26; `drop` of a missing collection is `ok: 1` with `nIndexesWas` omitted — MongoDB `drop` of a missing name succeeds). `aggregate` of a missing collection is an empty result. |
| 50 | `MaxTimeMSExpired` | `maxTimeMS` or the server default timeout. |
| 59 | `CommandNotFound` | Used only when the body has no command element. A known-but-refused command uses 115, not 59, so probes can tell "we refuse this" from "we did not parse a command". |
| 71 | `TooManyConnections` | `limit_exceeded:connections_entrypoint` or `limit_exceeded:connections_principal`. The handler writes the document and closes. Tests match `errmsg`. |
| 100 | `UnsatisfiableWriteConcern` | Explicit `w`, or `j: true`, that the deployment cannot satisfy. `errmsg` is `quorum_unsatisfiable:<w or j>`. |
| 115 | `CommandNotSupported` | Refused command, including replica-set, sharding, transaction, change-stream, user/role, and view commands. Also `not_supported:linearizable` and `not_supported:snapshot`. |
| 229 | `ShutdownInProgress` | The node is draining. Not a limit error. |
| 334 | `MechanismUnavailable` | SCRAM-SHA-1, MONGODB-X509, PLAIN, GSSAPI, and any other mechanism. `errmsg` is `not_supported:<mechanism>`. |
| 11000 | `DuplicateKey` | Unique index conflict. Document absent. |
| 10334 | `BSONObjectTooLarge` | `limit_exceeded:value`, `limit_exceeded:key`, or `limit_exceeded:query_text`. `errmsg` still carries the kind. |
| 10335 | `ResultTooLarge` | `limit_exceeded:result`. The `errmsg` is the contract; the code distinguishes a result cap from a document cap. |
| 40324 | `Location40324` | An operator or stage name that is not in [`operators.md`](operators.md), and a refused modifier (`$slice`, `preserveNullAndEmptyArrays`, `$lookup` `pipeline`). |

## Commands refused by name (code 115)

Replica set and oplog: `replSetInitiate`, `replSetReconfig`, `replSetGetStatus`, `replSetStepDown`, `replSetFreeze`, `isMaster` is **not** in this list (it is the standalone handshake). `replSetGetConfig`. Oplog commands: `getLog` is allowed to return an empty `log: []` only for the name `startupWarnings`; any other `getLog` name is `not_supported:getLog`. Direct reads of `local.oplog.rs` are `not_supported:oplog`.

Sharding and mongos: `addShard`, `removeShard`, `enableSharding`, `shardCollection`, `split`, `moveChunk`, `mergeChunks`, `refineCollectionShardKey`, `balancerStart`, `balancerStop`, `flushRouterConfig`, `listShards`.

Transactions and retryable writes: `startTransaction`, `commitTransaction`, `abortTransaction`. A body that contains `txnNumber` or `lsid` on an otherwise legal write is `not_supported:txnNumber` or `not_supported:lsid` and the write does not run. Ordinary writes without those fields succeed.

Change streams and tailable cursors: `watch` is not a command; a `find` or `aggregate` with `tailable`, `awaitData`, or a `$changeStream` stage is `not_supported` naming that field or stage.

Server-side JavaScript: `$where`, `mapReduce`, `$function`, `$accumulator`, `eval`.

Views and MongoDB-native create options (distinct from the documented `type` string — see FR-MDB-032): `create` with `viewOn`, `pipeline` as a view, `capped`, `timeseries` (object), `clusteredIndex`, `validator`, `validationLevel`, or `validationAction` is refused by name before create. `collMod` of those options. A create whose `type` names an `L3Model` that requires a schema but supplies no schema fails with `schema_required` and creates nothing. GridFS has no extra commands; `fs.files` as an ordinary collection is allowed.

Users and roles: `createUser`, `updateUser`, `dropUser`, `dropAllUsersFromDatabase`, `grantRolesToUser`, `revokeRolesFromUser`, `usersInfo`, `createRole`, `updateRole`, `dropRole`, `dropAllRolesFromDatabase`, `grantPrivilegesToRole`, `grantRolesToRole`, `rolesInfo`.

Index kinds: any `createIndexes` key that is not `1` or `-1`, and the options named in [`data-model.md`](../data-model.md) section 4 (`2dsphere`, `text`, `hashed`, `wildcard`, partial, `collation`).

## Read concern refused by name (code 115)

`linearizable`, `snapshot`. Checked before the scan.

## What is not a refusal

`find` on a missing collection: `{ok: 1, cursor: {id: 0, ns, firstBatch: []}}`.

`drop` of a missing collection: `{ok: 1}`.

`killCursors` of an unknown id: `{ok: 1}` and the id is not in `cursorsKilled`.
