# Phase 1 — Data model: MongoDB wire protocol

**Feature**: `specs/026-mongodb-protocol` | **Date**: 2026-12-11

Entities are the spec's key entities, pinned to the catalog types that already exist. Field names below are the logical model. On disk, a document is one catalog row and an index entry is one `kv_store` row.

## 1. MongoDB session

One connection. Not a catalog row. Not a transaction.

| Field | Meaning |
| --- | --- |
| `principal` | `PrincipalId` after SCRAM succeeds. Empty before that. |
| `login` | Login name from the client-first message. |
| `bound_namespace` | The namespace `admit_tenant_login` accepted when the principal is bound to one or more namespaces. A credential with **no** namespace binding — including the product `admin` principal — is refused at authentication and never receives an authenticated session. A principal allowed on one or more namespaces authenticates and may use **only** those namespaces (per-command database name). |
| `conversation` | SCRAM server state (`client_nonce`, `server_nonce`, `auth_message`) until `saslContinue` finishes, then dropped. |
| `cursors` | Map from cursor id (`i64`, nonzero) to a cursor (section 6). |
| `request_ids` | Last seen OP_MSG `requestID`, echoed as `responseTo`. |

**Transitions**:

1. `peek_signature` accepts the header → `connected`.
2. `saslStart` → `authenticating`. A second `saslStart` replaces the conversation.
3. Successful final `saslContinue` and `admit_tenant_login` → `authenticated`.
4. Failed proof, unknown user, disabled principal, or no namespace binding → stay unauthenticated. No catalog call has been made.
5. Disconnect or `killCursors` of all ids → cursors dropped. Durable data is unchanged.

`hello`, `isMaster`, `buildInfo`, and `ping` are legal in `connected` and `authenticated`. Every other command requires `authenticated`.

## 2. Collection container

One `Container` in the command's namespace (`crates/types` `Container`: `id`, `name`, `namespace`, `model`, `mode`, `schema`).

| Rule | Value |
| --- | --- |
| Default `create` | `L3Model::DocumentStore`, `StorageModeChoice::Persistent`, no schema |
| `type` option | Documented create field `type`: a `L3Model` machine name (`kv_store`, `relational_table`, `document_store`, `object_collection`, `vector_collection`, `timeseries`, `search_index`, `cassandra_table`, `columnar_table`), including the strings `timeseries` and `search_index` as product models. This is not the MongoDB native option keys `timeseries` (object), `capped`, `viewOn`, `clusteredIndex`, `validator`, `validationLevel`, or `validationAction` — those keys are refused by name before create. If the chosen model requires a schema and the command supplies none, create fails with `schema_required` and creates nothing. Otherwise the create goes through `ContainerCatalog::create`. |
| Name | The MongoDB collection name. Names starting with `__mdb.` are reserved and `create` fails naming the prefix. `.` and `$` are otherwise accepted because `ContainerName` stores the string as given. |
| Sibling | For a `document_store` collection `C`, the index container is `__mdb.idx.C`, model `kv_store`, same namespace, same storage mode. Created on the first `createIndexes`, dropped and renamed with `C`. |

`listCollections` lists containers in the namespace except names starting with `__mdb.`. `renameCollection` uses `ContainerCatalog::rename_container` and renames the sibling when it exists. Cross-namespace rename is refused. `drop` / `dropDatabase` use `drop_container` and drop the sibling. `dropDatabase` drops every container in that namespace the principal may use, including sidecars.

Non-document models created with `type` have no sidecar. Their read/write shape is [`contracts/canonical-fallback.md`](contracts/canonical-fallback.md).

## 3. Document record

One row of a `document_store` container.

| Part | Representation |
| --- | --- |
| Key | Catalog `String` from the canonical `_id` rule below. |
| Value | BSON document bytes, including `_id`. No length prefix, no version word, no index footer. |
| Durability | `put` calls the existing `durable_put` hook before the map insert. `delete_row` calls the new durable-delete hook (`WalRecordType::Delete`) before the map remove. Both hooks no-op for `Memory`. |

### Canonical `_id` key

Let `raw` be the BSON value of `_id` (type byte + payload, no element name).

1. If `raw` is a BSON string, the UTF-8 contains no U+0000, and the text does not start with `mdb1:`, the catalog key is that text.
2. Otherwise the catalog key is `mdb1:` + lowercase hex of `raw`.

Encoding and decoding are the same function, so `get` by `_id` does not scan. A string that starts with `mdb1:` takes rule 2, which is why it cannot collide with an encoded key.

An insert with no `_id` sets `_id` to a new `ObjectId` (12 bytes: timestamp, random, counter) and then applies the rule. The acknowledgement returns that `_id` as `insertedId`.

### Size

Before `put`: `Limits::check_key` on the catalog key, `Limits::check_value` on the BSON bytes. Failure writes nothing.

## 4. Index definition

A row in the sibling `kv_store`. Not a new catalog type.

| Field | Meaning |
| --- | --- |
| Catalog key | `__def/` + the index name |
| Value | BSON document: `name`, `key` (ordered field list, each `1` or `-1`), `unique` (bool), `expireAfterSeconds` (int or absent) |
| Identity | `index id` is the catalog key of this definition, stable for the life of the index |

`__def/` sorts before `k/` because `_` < `k`, so a full `keys()` walk can split definitions from entries without a second container.

Refused at `createIndexes`, before any `__def/` row is written: `2dsphere`, `2d`, `geoHaystack`, `text`, `hashed`, `wildcard`, partial filter expressions, `collation`, `expireAfterSeconds` combined with a compound key, and any key direction other than `1` or `-1`. TTL is a single-field index on a date. The refusal names the option.

`listIndexes` reads `__def/*`. `dropIndexes` deletes the definition and every `k/<index id>/` entry.

## 5. Index entry

A row in the same sibling.

| Part | Meaning |
| --- | --- |
| Catalog key | `k/` + hex index id + `/` + order key + `/` + hex of the document catalog key |
| Value | Empty blob. The key is the record. |
| Order key | Lowercase hex of the comparison encoding in section 8, one segment per indexed field, in index order. A descending field (`-1`) inverts its segment's bytes (`0xff - b`) so `keys()` sort matches the direction. |

Multikey: one entry per array element. The document's catalog key is the last segment, so two elements of one document are two rows, and two documents are never one row.

Unique: before the document `put`, `scan` the prefix `k/<index id>/<order key>/*`. If a row exists whose last segment is a different document key, the command fails `DuplicateKey` (code 11000) and neither the document nor any of its index rows for this operation are written. `1` and `1.0` share an order key, so they conflict.

Compound prefix: a filter that equality-constrains a leading run of the index fields (`a`, or `a` then `b`, for an index on `a, b, c`) may `scan` that prefix and then `get` those documents. A predicate that skips a leading field, or that is only an inequality on a non-last constrained field in a way that is not a prefix, is a `COLLSCAN`. `explain` says which.

Maintenance is part of the logical write (insert, replacement, update operators, delete). The unique pre-check and the durable document `put` (or `delete`) run under the **coordinating node's catalog lock**; this feature does not add Raft leadership or a cluster-wide conditional quorum.

1. Unique check, if the index is unique.
2. Document `put` or durable `delete`.
3. `del` of the document's previous index rows and `set` of the new ones.
4. If step 3 fails, durable-delete the document (and any index rows already written) and return the error. The document is absent. This is compensation inside one command, not a transaction, and not a rollback of an earlier `bulkWrite` operation.

## 6. Cursor

Connection-local. Same idea as `CursorPortal` (`name` / `columns` / `rows` / `pos`): the result is materialized once, under `Limits::check_result`, and `getMore` copies the next slice.

| Field | Meaning |
| --- | --- |
| `id` | Nonzero `i64`. `0` in a reply means the cursor is exhausted and already dropped. |
| `namespace` | Database + collection the command used. `getMore` on another database is an authorization failure. |
| `rows` | BSON documents still to send, including the first batch that was not sent yet. |
| `pos` | Next row. |
| `batch_size` | From `batchSize` / `getMore`. The bytes of a batch still have to pass `check_result`. |

`killCursors` drops the ids it names. Unknown ids are ignored, matching driver practice, and reported in `cursorsKilled` only when they existed. `getMore` on a killed or unknown id is an error that names the id. Disconnect drops the map. Cursors are not written to the catalog and do not survive restart.

A result that would exceed `max_result` fails the original `find` or `aggregate` with `limit_exceeded:result`. The handler does not return a partial page and a cursor as a way to dodge the cap.

## 7. Canonical fallback

For every container whose model is not `document_store`, the MongoDB read and write shape is one document:

```text
{ "_id": "<catalog key>", "value": BinData(subtype 0, <raw blob>) }
```

`_id` equality is `get` / `put` / `delete`. Any other filter, sort, aggregation, or index command on that container is `not_supported` naming the operator and the model. The blob written is the `value` binary, so another protocol sees the same bytes it would have written itself. Full rules: [`contracts/canonical-fallback.md`](contracts/canonical-fallback.md).

## 8. Comparison encoding (index order key, before hex)

Used only inside index keys. Query comparison uses the same precedence on decoded BSON (research R8).

| Class byte | Payload |
| --- | --- |
| `0x01` MinKey | empty |
| `0x02` Null | empty |
| `0x03` Number | one total-order encoding of the numeric value (sign, then magnitude) shared by int32, int64, double, and decimal128. NaN is a distinguished payload that sorts before every other number. |
| `0x04` String | UTF-8 plus a `0x00` terminator so a prefix string sorts first |
| `0x05` Object | field count, then (string segment, value segment) in stored field order |
| `0x06` Array | element count, then one value segment per element |
| `0x07` BinData | subtype byte, then raw bytes |
| `0x08` ObjectId | 12 raw bytes |
| `0x09` Boolean | `0x00` or `0x01` |
| `0x0a` Date | int64 milliseconds, big-endian, sign-biased so order matches numeric order |
| `0x0b` Timestamp | `i` then `t`, each as a sign-biased int32 (MongoDB timestamp compares `i` first only when `t` ties; the segment orders by `t` then `i`, matching the server comparison) |
| `0x0c` Regex | pattern string segment, then options string segment |
| `0x0d` MaxKey | empty |

Descending index fields invert every byte of that field's segment, including the class byte.

## 9. TTL

A TTL index definition stores `expireAfterSeconds`. The indexed field is a BSON date (or a timestamp; an array uses the earliest element, multikey). Expiry instant = field instant + `expireAfterSeconds`.

The document scan, before `Filter`, drops a document whose expiry instant is `< now`. Aggregation uses the same scan, so the document is absent there too. The background pass (research R11) durable-deletes those documents and their index rows. Until the pass runs, `get` by `_id` also hides the document: `_id` `get` applies the same expiry check and returns not-found. The row may still be in the map for up to one pass interval (30 seconds; the spec ceiling is 60).

## 10. State transitions that must not happen

- A refused command (unknown name, refused operator, refused index option, refused concern, failed authz) leaves containers, rows, and index entries as they were.
- `bulkWrite` ordered: operations before the first error stay. The failing operation and those after it do not run.
- `bulkWrite` unordered: each operation commits or reports its own error. No operation is rolled back because a later one failed.
- Unique failure: the failing operation's document is absent.
