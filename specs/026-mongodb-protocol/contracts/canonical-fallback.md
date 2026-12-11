# Contract: canonical fallback for non-document types

**Feature**: `026-mongodb-protocol` | FR-MDB-032, FR-MDB-033

One shape for every container whose `L3Model` is not `DocumentStore`. Document collections store the BSON document itself ([`data-model.md`](../data-model.md) section 3) and do not use this shape.

## Document

```text
{
  "_id": "<catalog key>",
  "value": { "$binary": { "base64": "<raw blob>", "subType": "00" } }
}
```

On the wire that is a BSON string `_id` and a BSON binary `value` (subtype 0). The catalog key is the existing row key. The catalog value is the raw blob, not this wrapper. The wrapper exists only in the MongoDB reply and in the MongoDB write body.

## Writes

`insert` of one document with `_id` and `value` binary replaces the blob (`put`). Extra fields besides `_id` and `value` are `not_supported:field` and nothing is written.

`update` with `$set` of `value` to a binary is a `put` of those bytes. Any other operator or path is `not_supported` naming it.

`delete` with `{_id: <key>}` is a durable delete of that key. A filter that is not `_id` equality is `not_supported`.

## Reads

`find` with `{_id: <key>}` or no filter:

- no filter returns one fallback document per catalog key, subject to `limit` / `skip` / `_id` sort only
- `{_id: <key>}` is `get`

`sort` on `_id`, `skip`, `limit`, and projection of `_id` and `value` only. Any other path, operator, or aggregation stage is `not_supported` naming it and the model (`not_supported:$gt:kv_store`).

`createIndexes` on a non-document collection is `not_supported:createIndexes`.

## Why one shape

Callers (mongosh, another language driver, a test) all see the same two fields. A relational row, an object, a columnar part handle, or a search document is not projected field-by-field through this protocol. Field-level access stays on the protocol that owns that model. Cross-protocol equality is the blob: bytes written through the fallback are the bytes another protocol's blob read returns, and bytes another protocol stored are the `value` binary a MongoDB `find` returns.
