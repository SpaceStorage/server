# Contract: per-protocol mapping

**Feature**: `specs/030-unified-commit-path` | **Plan phases**: 4–8, 9

One table per surface: the wire construct a client sends, the `CommitRequest` fields it becomes, the fields the reply is rendered from, and the refusals that stay refusals. Ports, MUST verbs, and the seven documented refusals are unchanged (CC-005).

Two rules hold on every surface:

- A client success reply is emitted only after `commit` returned `Ok` (FR-001). No surface retains a private durable hook, fan-out, or in-process replica set (FR-018).
- Any level, count, or durability flag in a reply is rendered from `Committed`/`ReadResult`, never from the parsed option and never from a constant (FR-015).

---

## 1. Redis

| Wire construct | `CommitRequest` | Reply rendered from | Refusals |
| --- | --- | --- | --- |
| `SET` | `Put(lower::encode_entry(entry))`, level from session defaults | `Committed.version` for the value projection | none new |
| `SET … NX` | `Put(…)`, `expected = Absent` | `Ok` → `+OK`; `ExpectedVersionMismatch` → nil | `expected_version_mismatch` |
| `SET … XX` | `Put(…)`, `expected = AnyPresent` | as above | `expected_version_mismatch` |
| `SET … EX/PX/EXAT/PXAT` | `Put(…)` with the TTL inside the encoded entry | as `SET` | none |
| `SET … GET` | `Put(…)`, then the read result from the same commit's prior value | `Committed` | none |
| `GET` | `read_point(level = session read quorum)` | `ReadResult.version`, decoded from the entry | `quorum_unsatisfiable`/`quorum_miss` when a level above `ONE` cannot be met |
| `GET` at `ONE`/`LOCAL_ONE` | local `load_entry` only | the projection | none |
| `DEL key …` | one `Delete` per existing key | per-key `Committed`; the integer is the count that committed | `quorum_*` on the first failing key |
| `LPUSH`/`RPUSH`/`LPOP`/`RPOP`/`LREM`/`LSET` | `Put(encode_entry(list))` | `Committed.version`; the reply's integer is the decoded list length | `not_leader` / `LwwInterim` |
| `HSET`/`HDEL`/`HINCRBY` | `Put(encode_entry(hash))` | as above | `not_leader` / `LwwInterim` |
| `SADD`/`SREM` | `Put(encode_entry(set))` | as above | `not_leader` / `LwwInterim` |
| `ZADD`/`ZREM`/`ZINCRBY` | `Put(encode_entry(zset))` | as above | `not_leader` / `LwwInterim` |
| `XADD`/`XTRIM` | `Put(encode_entry(stream))` | the entry id from the encoded entry | `not_leader` / `LwwInterim` |
| `SETBIT`/`BITFIELD` | `Put(encode_entry(bitmap))` | the bit result | `not_leader` / `LwwInterim` |
| `PFADD`/`PFCOUNT` | `Put(encode_entry(hll))` | the cardinality result | `not_leader` / `LwwInterim` |
| `EXPIRE`/`PEXPIRE`/`PERSIST` | `Put(encode_entry(entry with/without expire_at))` | `Committed`; the integer is 1 | none |
| `SCAN`, `KEYS`, `HSCAN`, `SSCAN`, `ZSCAN` | none — local | the projection, no level | none. **Documented as possibly stale (FR-014)** |
| `WATCH`/`MULTI`/`EXEC` | unchanged local transaction semantics; the final `EXEC` commits the buffered entries | the transaction reply | none |
| `IDEMPOTENCY` (session-local, phase 9) | sets the token for subsequent writes on that connection, per FR-008 | none (returns `+OK`) | malformed token → `ERR idempotency_token` |

**The single encode point.** Every write row above lands in `SessionState::store_entry` or `SessionState::delete_entry` (`crates/handler-redis/src/commands/mod.rs:345`, `:367`). Converting those two functions converts all 23 `store_entry` and 9 `delete_entry` call sites at once, so there is no surface left with a local-only acknowledgement. This is why the spec's "all encoded-entry writers, not only `SET`/`DEL`" is satisfiable with one edit rather than 32.

**Why the token is a session command, not a `SET` option.** FR-008 names the carrier: a session-local `IDEMPOTENCY` command that sets the token for subsequent writes on that connection, leaving every MUST verb's grammar unchanged. Adding a keyword to `SET` would put it inside the MUST verb set and change a MUST verb's grammar. The session command satisfies the spec, is expressible from `redis-cli` before the write, and supersedes the `SET k v IDEM <key>` sketch in `docs/unified-commit-path-plan.md` §2.4; see the plan's [Deviations](plan.md#deviations-from-docsunified-commit-path-planmd) table.

**Legacy values.** A value written by the old local-only path is a raw blob. `load_entry` (`commands/mod.rs:313`) decodes it into a `Bytes` payload, which is the FR-021 read-time interpretation. No rewrite.

---

## 2. PostgreSQL (document rows)

| Wire construct | `CommitRequest` | Reply rendered from | Refusals |
| --- | --- | --- | --- |
| `INSERT INTO … VALUES (…)` | one `Put(row_bytes)` per row | `INSERT 0 n` where `n` committed | `0A000` only where already refused |
| multi-row `INSERT` | one commit per row, acknowledged after all | `INSERT 0 n`; on row *N* a partial result plus a named error | `quorum_*` on row *N*; no cross-row atomicity is claimed |
| `UPDATE …` | `Put(row_bytes)` per affected row | `UPDATE n` | idem |
| `DELETE FROM …` | `Delete` per affected row | `DELETE n` | idem |
| `SELECT … WHERE pk = $1` | `read_point(level from `spacestorage.read_consistency`)` | the row from `ReadResult` | `quorum_*` when the level cannot be met |
| `SELECT` without a pk equality | none — local scan | rows; no level | **possibly stale (FR-014)** |
| `SET LOCAL spacestorage.read_consistency = 'quorum'` | sets the read level for the session | `SET` | an unknown value is refused by name |
| `SET LOCAL spacestorage.idempotency_key = '…'` | sets `idempotency` for the next write | `SET` | malformed → refused by name |
| `CREATE TABLE` / `DROP TABLE` | `create_container` / `drop_container` (cluster metadata) | `CREATE TABLE` / `DROP TABLE` | `container_id_mismatch`, `type_too_new` |
| `BEGIN … SERIALIZABLE` | none | — | **stays refused** (`0A000`) |
| `COPY`, transactions with snapshot isolation, cursors | unchanged local semantics | unchanged | unchanged |

**Synchronous entry point.** `execute_sql_cancel_tenancy` (`crates/handler-postgresql/src/sql.rs:391`) keeps its signature for unit tests. In production it carries no commit service, and a persistent write through it returns `commit_requires_async` (FR-003). The production serve loop awaits the async path.

---

## 3. Cassandra

| Wire construct | `CommitRequest` | Reply rendered from | Refusals |
| --- | --- | --- | --- |
| `INSERT INTO ks.t (pk, …) VALUES (…)` | `Put(encoded_row)` with `key = serialized_primary_key` | `void` result; `[applied]` only for LWT | none |
| `UPDATE ks.t SET … WHERE pk = …` | `Put(encoded_row)` | `void` | none |
| `DELETE FROM ks.t WHERE pk = …` | `Delete` | `void` | none |
| `BATCH` | one commit per mutation, acknowledged after all | `void`; a failure on mutation *N* is a named error | `quorum_*` on *N*; no batch atomicity is claimed |
| `SELECT … WHERE pk = …` | `read_point(level = consistency)` | rows from `ReadResult` | `quorum_*` |
| `SELECT …` without a partition-key equality | none — local scan | rows; no level | **possibly stale (FR-014)** |
| `INSERT … IF NOT EXISTS` | `Put(…)`, `expected = Absent` | `[applied] true/false` from `Committed`/`ExpectedVersionMismatch` | `expected_version_mismatch` renders as `[applied] false` |
| `UPDATE … IF col = …` | `Put(…)`, `expected = Exact { op_id, hlc }` resolved from the read that the LWT performs | `[applied]` | as above |
| `CONSISTENCY ONE/TWO/QUORUM/ALL/LOCAL_QUORUM` | the `level` on the commit or read | the consistency actually applied, from `applied_level` | `EACH_QUORUM` on an asynchronous remote **stays refused** |
| `CREATE KEYSPACE`/`CREATE TABLE` | `create_container` (cluster metadata) | schema-change result | `container_id_mismatch`, `type_too_new` |
| `CREATE MATERIALIZED VIEW`, `TRUNCATE`, `GRANT` | unchanged | unchanged | unchanged |

**What happens to the private machinery.** `TableStore::append_durable` (`crates/handler-cassandra/src/store.rs:891`) stops being the acknowledgement path: it is replaced by a commit at the `TableStore` boundary, with today's encoded row as the value and the serialized primary key as the key. The private `DriveWal` stays for schema and `system_*` only and is not deleted. The `Weak<CassandraEngine>` fan-out (`crates/handler-cassandra/src/engine.rs:227`) stops being a correctness mechanism. `TokenRing` (`:225`) stays an advisory planner hint — it is not a replica set and never decides a quorum. `HintStore` (`:234`) stops being required, because repair comes from `read_point`. LWT leaves `write_gate` (`:232`) and becomes `ExpectedVersion`, which is what makes the two-coordinator race honest.

---

## 4. S3

| Wire construct | `CommitRequest` | Reply rendered from | Refusals |
| --- | --- | --- | --- |
| `PUT /bucket/key` | `Put(object_bytes)` | `ETag`, `X-SpaceStorage-Applied-Quorum` | `QuorumUnsatisfiable`, `PlacementUnsatisfiable` |
| `PUT` with `X-SpaceStorage-Quorum` | `level` from the header | `X-SpaceStorage-Applied-Quorum` = `durable_acks` and the applied level | idem |
| `PUT` with `X-SpaceStorage-Idempotency-Key` | `idempotency` | as above; a replay returns the original ETag | `idempotency_conflict` |
| `COPY` | one `Put` of the source bytes (or a server-side reference) | `ETag` | idem |
| multipart `CreateMultipartUpload` / `UploadPart` / `CompleteMultipartUpload` | one `Put` per part; the manifest `Put` commits before the reply | `CompleteMultipartUploadResult` from the committed manifest | idem |
| `DELETE /bucket/key` | `Delete` | `204` | idem |
| `GET /bucket/key` | `read_point(level from the header)` for a level above `ONE`; local otherwise | body + `X-SpaceStorage-Applied-Quorum` | `QuorumUnsatisfiable` when the level cannot be met — **never local bytes** |
| `HEAD` | same as `GET` | headers only | idem |
| `LIST` (`list-type=2`, `v1`) | none — local | keys; no level | **possibly stale (FR-014)** |
| `PUT /bucket` (`CreateBucket`) | `create_container` | `200` | `container_id_mismatch` |
| `DELETE /bucket` (`DeleteBucket`) | `drop_container` (empty check first) | `204` | `BucketNotEmpty` |
| `PutBucketPolicy`, `PutBucketTagging`, object tagging | `Put` of the metadata object | `200` | idem |
| `PUT` with `If-Match`/`If-None-Match` | current behaviour; no compare | as today | a compare that would be needed is refused by name |
| `PutBucketLifecycle` | none | — | **stays refused** |

`X-SpaceStorage-Applied-Quorum` is filled from `ReadResult.durable_acks` / `Committed.durable_acks`. `session_read_quorum_met` and `LIVE: u32 = 1` (`crates/handler-s3/src/dispatch.rs:603`, `:604`) are deleted in phase 7.

---

## 5. WebDAV

| Wire construct | `CommitRequest` | Reply rendered from | Refusals |
| --- | --- | --- | --- |
| `PUT /path` | `Put(bytes)` | `201`/`204` + `X-SpaceStorage-Applied-Quorum` | `QuorumUnsatisfiable` |
| `PUT` with `X-SpaceStorage-Idempotency-Key` | `idempotency` | as above | `idempotency_conflict` |
| `DELETE /path` | `Delete` | `204` | idem |
| `MKCOL /path` | `create_container` | `201` | `container_id_mismatch` |
| `GET /path` | `read_point(level from `X-SpaceStorage-Quorum`)` for a level above `ONE` | body + `X-SpaceStorage-Applied-Quorum` (`crates/handler-webdav/src/handler.rs:884`) | `QuorumUnsatisfiable` |
| `PROPFIND`, `PROPPATCH`, `LOCK`, `UNLOCK`, `COPY`, `MOVE` | unchanged `object_layer` semantics; writes commit through the same path | unchanged | unchanged |
| `PROPFIND Depth: infinity` | none — local walk | properties; no level | **possibly stale (FR-014)** |

WebDAV reuses the S3 `object_layer`, so phases 7's `exec`/`exec_async` split covers both. The applied-quorum header is filled from the same result instead of from `opts.quorum_read` (`crates/handler-webdav/src/handler.rs:816`).

---

## 6. MongoDB

| Wire construct | `CommitRequest` | Reply rendered from | Refusals |
| --- | --- | --- | --- |
| `insert` | `Put(document_bytes)` | `ok: 1`, `n` from committed count; on success `writeConcern` includes `effective w`, `crashDurable`, `interim`, and `spacestorageReport` from the last committed row | `NotEnoughReplicas`, named quorum error |
| `update` / `replace` | `Put(document_bytes)` | `nModified`; on success `writeConcern` carries the counted `effective w` only (no `crashDurable` / `spacestorageReport` until wired) | idem |
| `delete` | `Delete` | `n`; on success `writeConcern` carries `effective w` only | idem |
| `bulkWrite` | one commit per operation, acknowledged after all | per-operation results | a failure on operation *N* is a named error |
| `find` / `findOne` | `read_point(level from `readConcern`)` when the level is above `local` | documents | `quorum_*` |
| `find` with no `readConcern` | `local` — the projection | documents | none |
| `readConcern: { level: "local" }` | `level = One` | documents | none |
| `readConcern: { level: "majority" }` | `level = Quorum` | documents | `quorum_unsatisfiable` with one of three alive |
| `writeConcern: { w: "majority" }` | default write level; on success the reply carries `effective w = eligible_durable / 2 + 1`, which is the count actually demanded and counted | `writeConcernError` absent, `effective w` in the reply | `NotEnoughReplicas` when that count exceeds `eligible_durable`; no `w` is reported |
| `writeConcern: { w: N }` | `level = ACKS(N)`; on success `effective w = N` — the count actually applied, never a clamp | as above | `N > eligible_durable` → `NotEnoughReplicas`, **no** `w` field and no `min(N, …)` substitution |
| `writeConcern: { w: 2 }` with two of three dead | — | — | the named quorum error |
| `writeConcern: { j: true }` | already implied: a counted ack is an fsync | `effective w` | none |
| `findAndModify` | current behaviour; no compare | as today | a compare that would be needed is **refused by name** |
| `aggregate` with `$out`/`$merge` | `Put` per written document | `ok: 1` | idem |
| `lsid` / `txnNumber` | none | — | **refused by name**: idempotent retry is unavailable on this surface (FR-008) |
| `startTransaction`, `commitTransaction`, change streams, server sessions | none | — | **stay refused** |

`LIVE_REPLICAS: u64 = 1` (`crates/handler-mongodb/src/command.rs:361`) is deleted in phase 8; `write_concern_report` (`:382`) takes a `ReplicaView`. `query_options` (`:967`) already maps `readConcern` and now feeds `read_point`.

---

## 7. Surfaces not converted in this delivery (FR-025)

These keep their current acknowledgement behaviour, and none of them reports a quorum level it did not apply. They are **not** acceptance surfaces.

| Surface | Behaviour after this feature | Level reporting |
| --- | --- | --- |
| ClickHouse | own engine, own WAL, own fan-out | reports no applied quorum |
| OpenSearch | own engine, own shards | reports no applied quorum |
| vector | own shard fan-out (`crates/vector/src/shard.rs`) | reports no applied quorum |
| timeseries | own container fan-out | reports no applied quorum |

The commit contract is mountable under each without changing its request or result shape: none of them needs a field the trait does not have. Mounting one is a later slice; after phase 0 it is a wiring change, not a contract change.

---

## 8. Refusals that stay refusals

Unchanged, converted by nothing in this feature:

PostgreSQL `SERIALIZABLE`; MongoDB transactions, change streams, and server sessions; S3 lifecycle; Redis RESP3; ClickHouse `system.grants` and `KILL QUERY`; OpenSearch scripts and multi-shard create; `EACH_QUORUM` on an asynchronous remote; `COPY` and PostgreSQL cursors keep their current semantics.

Additionally refused by name because a compare would be required and is not wired: S3/WebDAV `If-Match`/`If-None-Match`, MongoDB `findAndModify`, and PostgreSQL conditional forms (FR-009, deferred list).

---

## 9. Cross-surface invariants

1. **Same bytes in, same bytes out.** A `GET`/`SELECT`/`GET`-object the surface wrote returns the encoded unit it committed. Cross-protocol reads are promised only where the container's type defines one encoding (spec US1 case 5); a protocol is not required to decode another protocol's private envelope.
2. **No applied level above what was counted.** Every header, `effective w`, and `[applied]` is a rendering of a counted number.
3. **No retry at a lower level.** A failed `TWO` does not silently become `ONE`.
4. **No unacknowledged value claimed.** A restore or a survivor read never presents a local-only write as quorum-acknowledged (SC-006).
5. **Scans declare themselves.** Every scan/range row above that says "possibly stale (FR-014)" is documented in the product's per-protocol limitation section, not only in this table.
